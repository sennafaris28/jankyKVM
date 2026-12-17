//! The display worker: one thread owns the display backend, so the GUI never
//! blocks on D-Bus and two applies can't overlap. Same safety path as the CLI:
//! snapshot → apply (backend confirms, rolls back on failure) → the UI asks
//! "keep?" → keep, or restore the snapshot.

use jankykvm_core::config::{Config, Event};
use jankykvm_core::display::{Display, summarize};
use jankykvm_core::placement::{self, Placements};
use jankykvm_daemon::applog::AppLog;
use jankykvm_display::{ApplyMode, Snapshot};
use std::sync::mpsc::{Receiver, Sender};

pub enum Job {
    List,
    Test(Box<Config>, Event),
    Keep,
    Revert,
    /// Revert if a test is pending, then reply `Done`.
    Shutdown,
}

pub enum Reply {
    Displays(Result<Vec<Display>, String>),
    Backend(String),
    /// `Ok(true)`: applied, waiting for keep/revert. `Ok(false)`: nothing to do.
    Tested(Result<bool, String>),
    Kept,
    Reverted(Result<String, String>),
    Done,
}

pub fn spawn(on_reply: impl Fn(Reply) + Send + 'static) -> Sender<Job> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("display-worker".into())
        .spawn(move || run(&rx, &on_reply))
        .expect("spawning display worker");
    tx
}

fn run(rx: &Receiver<Job>, reply: &dyn Fn(Reply)) {
    let backend = match jankykvm_display::detect() {
        Ok(b) => b,
        Err(e) => {
            reply(Reply::Backend(format!("none ({e})")));
            for job in rx {
                match job {
                    Job::Shutdown => reply(Reply::Done),
                    Job::List => reply(Reply::Displays(Err(e.to_string()))),
                    Job::Test(..) => reply(Reply::Tested(Err(e.to_string()))),
                    _ => {}
                }
            }
            return;
        }
    };
    reply(Reply::Backend(backend.name().to_owned()));
    let list = || backend.list().map_err(|e| e.to_string());
    let mut pending: Option<Snapshot> = None;
    let remember = || {
        if let (Ok(ds), Some(p)) = (backend.list(), Placements::default_path()) {
            let _ = Placements::record_to_disk(&p, &ds);
        }
    };
    let revert = |pending: &mut Option<Snapshot>, log: &mut AppLog| -> Result<String, String> {
        let Some(snap) = pending.take() else {
            return Ok("nothing to revert".into());
        };
        log.line(&format!(
            "gui revert: restoring {}",
            summarize(&snap.displays)
        ));
        match backend.restore(&snap) {
            Ok(r) => {
                log.line("gui revert: done");
                Ok(if r.noop {
                    "layout was already the previous one".into()
                } else {
                    "restored the previous layout".into()
                })
            }
            Err(e) => {
                log.line(&format!("gui revert FAILED: {e}"));
                Err(e.to_string())
            }
        }
    };
    for job in rx {
        let mut log = AppLog::open();
        match job {
            Job::List => reply(Reply::Displays(list())),
            Job::Test(cfg, ev) => {
                if pending.is_some() {
                    reply(Reply::Tested(Err(
                        "a test is already waiting for keep/revert".into(),
                    )));
                    continue;
                }
                let res = (|| -> Result<bool, String> {
                    let current = backend.list().map_err(|e| e.to_string())?;
                    let mut target = jankykvm_core::profile::resolve(&cfg, ev, &current)
                        .map_err(|e| e.to_string())?;
                    let store = match Placements::default_path() {
                        Some(p) => {
                            let _ = Placements::record_to_disk(&p, &current);
                            Placements::load(&p).0
                        }
                        None => Placements::default(),
                    };
                    placement::attach(&mut target, &store);
                    if target.is_satisfied_by(&current) {
                        return Ok(false);
                    }
                    let snap = backend.snapshot().map_err(|e| e.to_string())?;
                    log.line(&format!(
                        "gui test start: profile={} (unsaved GUI config)",
                        ev.name()
                    ));
                    log.line(&format!("  before: {}", summarize(&current)));
                    match backend.apply(&target, ApplyMode::Real) {
                        Ok(r) if r.noop => Ok(false),
                        Ok(_) => {
                            log.line("gui test: sent and confirmed; waiting for keep/revert");
                            pending = Some(snap);
                            Ok(true)
                        }
                        Err(e) => {
                            log.line(&format!("gui test FAILED: {e}"));
                            Err(e.to_string())
                        }
                    }
                })();
                reply(Reply::Tested(res));
                reply(Reply::Displays(list()));
            }
            Job::Keep => {
                if pending.take().is_some() {
                    log.line("gui keep: confirmed by user");
                    remember();
                }
                reply(Reply::Kept);
                reply(Reply::Displays(list()));
            }
            Job::Revert => {
                reply(Reply::Reverted(revert(&mut pending, &mut log)));
                reply(Reply::Displays(list()));
            }
            Job::Shutdown => {
                if pending.is_some() {
                    let _ = revert(&mut pending, &mut log);
                }
                reply(Reply::Done);
            }
        }
    }
}
