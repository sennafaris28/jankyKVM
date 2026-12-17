//! `jankykvmd`: the daemon (`jankykvm run`) without a console window, for the
//! Windows at-logon task (`jankykvm service install`). A console-subsystem
//! `jankykvm.exe` started by Task Scheduler would open a console window that
//! closing would kill; this one is built for the Windows GUI subsystem, so
//! there's no window, and it logs to `<state dir>\daemon.log` instead of
//! stderr. On Linux/macOS it behaves like `jankykvm run --log-file …`, but the
//! installers there use `jankykvm run` (journald / launchd capture stderr).
#![cfg_attr(windows, windows_subsystem = "windows")]

use std::path::PathBuf;
use std::process::ExitCode;

fn main() -> ExitCode {
    let mut args = std::env::args_os().skip(1);
    let mut config: Option<PathBuf> = None;
    while let Some(a) = args.next() {
        match a.to_str() {
            Some("--config") => config = args.next().map(PathBuf::from),
            _ => return ExitCode::from(2),
        }
    }
    let Some(log) = jankykvm_core::config::state_dir().map(|d| d.join("daemon.log")) else {
        return ExitCode::FAILURE;
    };
    if jankykvm_daemon::log_to_file(&log).is_err() {
        return ExitCode::FAILURE;
    }
    let path = match config.or_else(jankykvm_core::config::default_path) {
        Some(p) => p,
        None => return ExitCode::FAILURE,
    };
    // Panics would otherwise vanish with no console: put them in the log.
    let log_for_panic = log.clone();
    std::panic::set_hook(Box::new(move |info| {
        use std::io::Write;
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .append(true)
            .open(&log_for_panic)
        {
            let _ = writeln!(f, "jankykvmd PANIC: {info}");
        }
    }));
    match jankykvm_daemon::run(path) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            use std::io::Write;
            if let Ok(mut f) = std::fs::OpenOptions::new().append(true).open(&log) {
                let _ = writeln!(f, "jankykvmd: exiting: {e}");
            }
            ExitCode::FAILURE
        }
    }
}
