//! Per-user control channel and single-instance lock.
//!
//! Exactly two commands, no payload: `stats` (read-only) and `reload`
//! (re-read the config file from disk). Nothing else is accepted, so nothing
//! over IPC can carry a profile, a path or a command line. One request line,
//! one JSON reply line.
//!
//! Transports:
//! - Unix ([`unix`]): socket in a 0700 directory under `$XDG_RUNTIME_DIR`.
//! - Windows ([`windows`]): named pipe with a user-only DACL, plus checks
//!   against pipe squatting/impersonation (see that module).

use std::sync::Mutex;
use std::sync::mpsc;
use std::time::Duration;

#[cfg(unix)]
mod unix;
#[cfg(unix)]
pub use unix::{request, runtime_dir, serve, single_instance, socket_path};
#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::{request, runtime_dir, serve, single_instance};

const MAX_REQUEST: u64 = 64;
const MAX_REPLY: u64 = 256 * 1024;
const IO_TIMEOUT: Duration = Duration::from_secs(2);
/// `reload` waits for the event loop, which may be mid-apply (up to ~25 s
/// with a waking monitor and a rollback).
const RELOAD_TIMEOUT: Duration = Duration::from_secs(40);

/// What the server asks the event loop to do.
pub enum Request {
    Reload(mpsc::SyncSender<String>),
}

/// The reply to one request line. `stats` is answered from the shared
/// snapshot without touching the loop, so it works even mid-apply.
fn answer(line: &str, stats: &Mutex<String>, to_loop: &impl Fn(Request) -> bool) -> String {
    match line.trim() {
        "stats" => with_live_process(&stats.lock().unwrap_or_else(|p| p.into_inner())),
        "reload" => {
            let (tx, rx) = mpsc::sync_channel(1);
            if to_loop(Request::Reload(tx)) {
                rx.recv_timeout(RELOAD_TIMEOUT).unwrap_or_else(|_| {
                    err_json("the daemon didn't answer in time (busy applying?)")
                })
            } else {
                err_json("the daemon's event loop has stopped")
            }
        }
        _ => err_json("unknown command; only `stats` and `reload` exist"),
    }
}

/// The loop's last snapshot plus a fresh `/proc` sample, so RSS/FD/thread
/// numbers are current even if the loop has been idle for hours.
fn with_live_process(snapshot: &str) -> String {
    let Ok(mut v) = serde_json::from_str::<serde_json::Value>(snapshot) else {
        return snapshot.to_owned();
    };
    if let (Some(o), Ok(s)) = (v.as_object_mut(), crate::metrics::sample()) {
        o.insert(
            "process".into(),
            serde_json::to_value(s).unwrap_or_default(),
        );
    }
    v.to_string()
}

pub fn err_json(msg: &str) -> String {
    serde_json::json!({ "ok": false, "error": msg }).to_string()
}
