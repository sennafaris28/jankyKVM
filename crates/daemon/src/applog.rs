//! Append-only log of real applies: what was wanted, what Mutter showed, what
//! the keep/revert prompt received, and every restore. Lets a "it reverted on
//! me" report be explained after the fact.
//!
//! `~/.local/state/jankykvm/apply.log`, created 0600, rotated to `.1` at 1 MiB.
//! Contains display keys and layouts only. Lines are terminal-sanitised.
//! Logging never fails an apply: on any I/O error it silently disables itself.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_BYTES: u64 = 1024 * 1024;

pub struct AppLog {
    file: Option<File>,
    pub path: Option<std::path::PathBuf>,
}

impl AppLog {
    pub fn open() -> Self {
        let Some(dir) = jankykvm_core::config::state_dir() else {
            return Self {
                file: None,
                path: None,
            };
        };
        let path = dir.join("apply.log");
        let open = || -> std::io::Result<File> {
            std::fs::create_dir_all(&dir)?;
            if std::fs::metadata(&path).is_ok_and(|m| m.len() > MAX_BYTES) {
                std::fs::rename(&path, dir.join("apply.log.1"))?;
            }
            let mut o = OpenOptions::new();
            o.create(true).append(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                o.mode(0o600);
            }
            o.open(&path)
        };
        Self {
            file: open().ok(),
            path: Some(path),
        }
    }

    /// A log that writes nothing (tests, soak).
    pub fn disabled() -> Self {
        Self {
            file: None,
            path: None,
        }
    }

    /// One line: `<unix ms> <pid> <message>`.
    pub fn line(&mut self, msg: &str) {
        let Some(f) = self.file.as_mut() else { return };
        let ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        // Multi-line messages (error timelines) stay readable: indent continuations.
        let clean: String = msg
            .lines()
            .map(|l| jankykvm_core::usb::sanitize_for_terminal(l, 600))
            .collect::<Vec<_>>()
            .join("\n        ");
        if writeln!(f, "{ms} {} {clean}", std::process::id()).is_err() {
            self.file = None;
        }
    }
}
