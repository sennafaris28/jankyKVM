//! Per-user control channel and single-instance lock.
//!
//! Exactly three commands, no payload: `stats` (read-only), `reload`
//! (re-read the config file from disk) and `quit` (stop the daemon cleanly;
//! used by the tray's Quit and `jankykvm stop`). Nothing else is accepted, so
//! nothing over IPC can carry a profile, a path or a command line. One request line,
//! one JSON reply line.
//!
//! The settings app (`jankykvm-gui`) has its own, separate endpoint with two
//! commands: `show` (a second launch raises the running window instead of
//! starting a duplicate) and `quit` (exit the GUI only, so `service install`
//! can replace an older tray). See [`gui_instance`].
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
use unix::{request_at, serve_lines, try_lock};
#[cfg(unix)]
pub use unix::{runtime_dir, socket_path};
#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::runtime_dir;
#[cfg(windows)]
use windows::{request_at, serve_lines, try_lock};

const MAX_REQUEST: u64 = 64;
const MAX_REPLY: u64 = 256 * 1024;
const IO_TIMEOUT: Duration = Duration::from_secs(2);
/// `reload` waits for the event loop, which may be mid-apply (up to ~25 s
/// with a waking monitor and a rollback).
const RELOAD_TIMEOUT: Duration = Duration::from_secs(40);

/// Which per-user channel: the daemon's (`stats`/`reload`) or the settings
/// app's (`show`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Endpoint {
    Daemon,
    Gui,
}

impl Endpoint {
    #[cfg_attr(windows, allow(dead_code))]
    fn socket_name(self) -> &'static str {
        match self {
            Self::Daemon => "ipc.sock",
            Self::Gui => "gui.sock",
        }
    }
    #[cfg_attr(unix, allow(dead_code))]
    fn pipe_infix(self) -> &'static str {
        match self {
            Self::Daemon => "",
            Self::Gui => "-gui",
        }
    }
    fn lock_name(self) -> &'static str {
        match self {
            Self::Daemon => "daemon.lock",
            Self::Gui => "gui.lock",
        }
    }
    fn thread_name(self) -> &'static str {
        match self {
            Self::Daemon => "ipc",
            Self::Gui => "gui-ipc",
        }
    }
    fn not_running(self) -> &'static str {
        match self {
            Self::Daemon => "the daemon isn't running",
            Self::Gui => "the settings app isn't running",
        }
    }
    fn peer(self) -> &'static str {
        match self {
            Self::Daemon => "the daemon",
            Self::Gui => "the settings app",
        }
    }
}

/// Take the daemon's single-instance lock. Keep the returned file alive for
/// the daemon's lifetime.
pub fn single_instance(dir: &std::path::Path) -> Result<std::fs::File, String> {
    try_lock(dir, Endpoint::Daemon.lock_name())?.ok_or_else(|| {
        format!(
            "another `jankykvm run` is already running (lock held on {})",
            dir.join(Endpoint::Daemon.lock_name()).display()
        )
    })
}

/// Wait until no daemon holds the lock. False if one still does at `timeout`.
/// A stopped daemon can keep it for a moment after its process was told to
/// end; a new one started in that gap would exit (seen live on Windows,
/// 28/12/2026: an install left no daemon running).
pub fn wait_for_no_daemon(dir: &std::path::Path, timeout: std::time::Duration) -> bool {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        // Taken and dropped again right away.
        if single_instance(dir).is_ok() {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

/// Serve the daemon's channel (`stats`/`reload` only) on a background thread.
pub fn serve(
    dir: &std::path::Path,
    stats: std::sync::Arc<Mutex<String>>,
    to_loop: impl Fn(Request) -> bool + Send + 'static,
) -> Result<std::path::PathBuf, String> {
    serve_lines(dir, Endpoint::Daemon, move |line| {
        answer(line, &stats, &to_loop)
    })
}

/// Client side: send one command to the daemon, return the reply line.
pub fn request(cmd: &str) -> Result<String, String> {
    let timeout = if cmd == "reload" {
        RELOAD_TIMEOUT + IO_TIMEOUT
    } else {
        IO_TIMEOUT
    };
    request_at(Endpoint::Daemon, cmd, timeout)
}

/// Single instance for the settings app.
pub mod gui_instance {
    use super::{Endpoint, IO_TIMEOUT, err_json, request_at, serve_lines, try_lock};
    use std::time::{Duration, Instant};

    /// How long a second launch keeps trying to reach a first instance that
    /// holds the lock but hasn't opened its channel yet (still starting up).
    const PING_FOR: Duration = Duration::from_secs(3);

    pub enum Start {
        /// We're the only one. Keep the lock alive, then call [`Self::serve`]
        /// once the UI can handle a `show`.
        First(Primary),
        /// Another instance is running (and was asked to show itself unless
        /// `--hidden`). Exit.
        AlreadyRunning,
    }

    pub struct Primary {
        _lock: Option<std::fs::File>,
        dir: Option<std::path::PathBuf>,
    }

    impl Primary {
        /// Answer `show` / `quit` by calling the callbacks (from the IPC thread).
        pub fn serve(
            &self,
            on_show: impl Fn() + Send + 'static,
            on_quit: impl Fn() + Send + 'static,
        ) -> Result<(), String> {
            let Some(dir) = &self.dir else { return Ok(()) };
            serve_lines(dir, Endpoint::Gui, move |line| {
                answer(line, &on_show, &on_quit)
            })
            .map(|_| ())
        }
    }

    /// The reply to one request line on the GUI channel.
    pub(super) fn answer(line: &str, on_show: &impl Fn(), on_quit: &impl Fn()) -> String {
        match line.trim() {
            "show" => on_show(),
            "quit" => on_quit(),
            _ => return err_json("unknown command; only `show` and `quit` exist"),
        }
        serde_json::json!({ "ok": true }).to_string()
    }

    /// Ask a running settings app to exit (GUI only; the daemon is not
    /// touched) and wait until it has released its lock. `Ok(false)`: none
    /// was running. A tray from before 0.1.6 doesn't know `quit` and is left
    /// running (it's replaced at the next login).
    pub fn ask_quit() -> Result<bool, String> {
        let dir = super::runtime_dir()?;
        if try_lock(&dir, Endpoint::Gui.lock_name())?.is_some() {
            return Ok(false);
        }
        let r = request_at(Endpoint::Gui, "quit", IO_TIMEOUT)?;
        if !r.contains("\"ok\":true") {
            return Err(
                "the running tray is older than 0.1.6 and can't be asked to quit; it's replaced at next login (or Quit it from the tray)".into(),
            );
        }
        // Quitting reverts a pending Test first, which can take a few seconds.
        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline {
            if try_lock(&dir, Endpoint::Gui.lock_name())?.is_some() {
                return Ok(true);
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        Err("the running tray accepted `quit` but is still running after 15 s".into())
    }

    /// Take the GUI lock or hand over to the running instance. `show`: ask it
    /// to open its window (a normal launch); `false` for `--hidden`. If the
    /// per-user runtime dir is unusable, run without single-instance rather
    /// than not at all (the caller gets the reason to log).
    pub fn start(show: bool) -> (Start, Option<String>) {
        let dir = match super::runtime_dir() {
            Ok(d) => d,
            Err(e) => {
                return (
                    Start::First(Primary {
                        _lock: None,
                        dir: None,
                    }),
                    Some(format!("single-instance check skipped: {e}")),
                );
            }
        };
        match try_lock(&dir, Endpoint::Gui.lock_name()) {
            Ok(Some(f)) => (
                Start::First(Primary {
                    _lock: Some(f),
                    dir: Some(dir),
                }),
                None,
            ),
            Ok(None) if !show => (Start::AlreadyRunning, None),
            Ok(None) => {
                let deadline = Instant::now() + PING_FOR;
                let mut last = String::new();
                while Instant::now() < deadline {
                    match request_at(Endpoint::Gui, "show", IO_TIMEOUT) {
                        Ok(r) if r.contains("\"ok\":true") => return (Start::AlreadyRunning, None),
                        Ok(r) => last = r,
                        Err(e) => last = e,
                    }
                    std::thread::sleep(Duration::from_millis(150));
                }
                (
                    Start::AlreadyRunning,
                    Some(format!(
                        "another settings app holds the lock but didn't answer `show`: {last}"
                    )),
                )
            }
            Err(e) => (
                Start::First(Primary {
                    _lock: None,
                    dir: None,
                }),
                Some(format!("single-instance check skipped: {e}")),
            ),
        }
    }
}

/// What the server asks the event loop to do.
pub enum Request {
    Reload(mpsc::SyncSender<String>),
    /// Stop after the current step. Queued behind anything already in the
    /// loop, so it never interrupts an apply.
    Quit,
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
        // Answered as soon as it's queued (the loop may be mid-apply for up
        // to ~25 s); the daemon exits with status 0 once the loop gets to it,
        // so systemd/launchd/Task Scheduler don't restart it.
        "quit" => {
            if to_loop(Request::Quit) {
                serde_json::json!({ "ok": true, "stopping": true }).to_string()
            } else {
                err_json("the daemon's event loop has stopped")
            }
        }
        _ => err_json("unknown command; only `stats`, `reload` and `quit` exist"),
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    #[test]
    fn gui_channel_only_knows_show_and_quit() {
        let shown = AtomicU32::new(0);
        let quit = AtomicU32::new(0);
        let on_show = || {
            shown.fetch_add(1, Ordering::Relaxed);
        };
        let on_quit = || {
            quit.fetch_add(1, Ordering::Relaxed);
        };
        assert!(gui_instance::answer("show\n", &on_show, &on_quit).contains("\"ok\":true"));
        assert!(gui_instance::answer("quit\n", &on_show, &on_quit).contains("\"ok\":true"));
        for bad in ["stats", "reload", "show now", "", "quit now"] {
            assert!(gui_instance::answer(bad, &on_show, &on_quit).contains("unknown command"));
        }
        assert_eq!(shown.load(Ordering::Relaxed), 1);
        assert_eq!(quit.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn endpoints_are_distinct() {
        let (d, g) = (Endpoint::Daemon, Endpoint::Gui);
        assert_ne!(d.socket_name(), g.socket_name());
        assert_ne!(d.lock_name(), g.lock_name());
        assert_ne!(d.pipe_infix(), g.pipe_infix());
        // The daemon's names must not change: installed clients rely on them.
        assert_eq!(
            (d.socket_name(), d.lock_name(), d.pipe_infix()),
            ("ipc.sock", "daemon.lock", "")
        );
    }
}
