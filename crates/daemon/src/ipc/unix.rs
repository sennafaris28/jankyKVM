//! Unix transport: `$XDG_RUNTIME_DIR/jankykvm/` (macOS: `$TMPDIR/jankykvm/`;
//! 0700, must be ours) holds
//! - `daemon.lock`: an exclusive `flock` (std `File::try_lock`); a second
//!   `jankykvm run` exits instead of fighting the first;
//! - `ipc.sock`: a Unix socket (0600);
//! - `gui.lock` + `gui.sock`: the same pair for the settings app, so a second
//!   `jankykvm-gui` asks the first to show its window instead of starting.
//!
//! Peer credentials aren't checked (`UnixStream::peer_cred` is unstable in
//! std); access control is the 0700 directory owned by us, inside the 0700
//! runtime dir.

use super::{Endpoint, IO_TIMEOUT, MAX_REPLY, MAX_REQUEST};
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Our uid, without libc: the owner of `/proc/self` (Linux) or `$HOME`.
fn my_uid() -> Result<u32, String> {
    let p = if Path::new("/proc/self").exists() {
        PathBuf::from("/proc/self")
    } else {
        PathBuf::from(std::env::var_os("HOME").ok_or("HOME not set")?)
    };
    std::fs::metadata(&p)
        .map(|m| m.uid())
        .map_err(|e| format!("{}: {e}", p.display()))
}

fn check_private_dir(p: &Path, uid: u32) -> Result<(), String> {
    let m = std::fs::symlink_metadata(p).map_err(|e| format!("{}: {e}", p.display()))?;
    if !m.is_dir() {
        return Err(format!("{} is not a directory (symlink?)", p.display()));
    }
    if m.uid() != uid {
        return Err(format!(
            "{} is owned by uid {}, not us ({uid})",
            p.display(),
            m.uid()
        ));
    }
    if m.mode() & 0o077 != 0 {
        return Err(format!(
            "{} has mode {:o}; must not be accessible by group/others",
            p.display(),
            m.mode() & 0o777
        ));
    }
    Ok(())
}

/// The per-user base directory. Linux: `$XDG_RUNTIME_DIR` only. macOS has
/// no XDG runtime dir, so there it falls back to `$TMPDIR`, which launchd
/// sets per user (`/var/folders/…/T/`, owned by us, 0700). Either way the
/// directory must pass [`check_private_dir`]; never shared `/tmp`.
fn runtime_base() -> Result<PathBuf, String> {
    let abs = |v: &str| {
        std::env::var_os(v)
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
    };
    if let Some(p) = abs("XDG_RUNTIME_DIR") {
        return Ok(p);
    }
    if cfg!(target_os = "macos")
        && let Some(p) = abs("TMPDIR")
    {
        return Ok(p);
    }
    Err(if cfg!(target_os = "macos") {
        "neither XDG_RUNTIME_DIR nor TMPDIR is set (or absolute); refusing to fall back to /tmp"
    } else {
        "XDG_RUNTIME_DIR is not set (or not absolute); refusing to fall back to /tmp"
    }
    .into())
}

/// `<runtime base>/jankykvm`, created 0700 if missing, checked either way.
pub fn runtime_dir() -> Result<PathBuf, String> {
    let base = runtime_base()?;
    let uid = my_uid()?;
    check_private_dir(&base, uid)?;
    let dir = base.join("jankykvm");
    match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(format!("{}: {e}", dir.display())),
    }
    check_private_dir(&dir, uid)?;
    Ok(dir)
}

pub fn socket_path() -> Result<PathBuf, String> {
    Ok(runtime_dir()?.join(Endpoint::Daemon.socket_name()))
}

/// Try to take an exclusive lock on `dir/<name>` (0600). `Ok(None)`: another
/// process holds it. Keep the returned file alive; the kernel releases the
/// lock when the process exits.
pub fn try_lock(dir: &Path, name: &str) -> Result<Option<File>, String> {
    let path = dir.join(name);
    let f = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(&path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    match f.try_lock() {
        Ok(()) => Ok(Some(f)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(e)) => Err(format!("locking {}: {e}", path.display())),
    }
}

/// Bind `ep`'s socket (the caller holds the matching instance lock, so a
/// leftover socket file is stale) and answer one line per connection on a
/// background thread with `handler`.
pub fn serve_lines(
    dir: &Path,
    ep: Endpoint,
    handler: impl Fn(&str) -> String + Send + 'static,
) -> Result<PathBuf, String> {
    let path = dir.join(ep.socket_name());
    match std::fs::remove_file(&path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("removing stale {}: {e}", path.display())),
    }
    let listener = UnixListener::bind(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
        .map_err(|e| format!("chmod {}: {e}", path.display()))?;
    std::thread::Builder::new()
        .name(ep.thread_name().into())
        .spawn(move || {
            for conn in listener.incoming() {
                let Ok(s) = conn else { continue };
                let _ = handle(s, &handler);
            }
        })
        .map_err(|e| format!("spawning IPC thread: {e}"))?;
    Ok(path)
}

fn handle(s: UnixStream, handler: &impl Fn(&str) -> String) -> std::io::Result<()> {
    s.set_read_timeout(Some(IO_TIMEOUT))?;
    s.set_write_timeout(Some(IO_TIMEOUT))?;
    let mut line = String::new();
    BufReader::new((&s).take(MAX_REQUEST)).read_line(&mut line)?;
    let reply = handler(&line);
    let mut w = &s;
    w.write_all(reply.as_bytes())?;
    w.write_all(b"\n")
}

/// Client side: send one command to `ep`, return the reply line.
pub fn request_at(ep: Endpoint, cmd: &str, timeout: Duration) -> Result<String, String> {
    let path = runtime_dir()?.join(ep.socket_name());
    let s = UnixStream::connect(&path).map_err(|e| {
        if matches!(
            e.kind(),
            std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
        ) {
            format!(
                "{} (nothing listening on {})",
                ep.not_running(),
                path.display()
            )
        } else {
            format!("{}: {e}", path.display())
        }
    })?;
    s.set_write_timeout(Some(IO_TIMEOUT))
        .map_err(|e| e.to_string())?;
    s.set_read_timeout(Some(timeout))
        .map_err(|e| e.to_string())?;
    (&s).write_all(format!("{cmd}\n").as_bytes())
        .map_err(|e| e.to_string())?;
    let mut out = String::new();
    BufReader::new((&s).take(MAX_REPLY))
        .read_line(&mut out)
        .map_err(|e| format!("reading reply: {e}"))?;
    if out.is_empty() {
        return Err(format!(
            "{} closed the connection without answering",
            ep.peer()
        ));
    }
    Ok(out.trim_end().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[test]
    fn rejects_shared_dir_and_unknown_commands() {
        let uid = my_uid().unwrap();
        let base = std::env::temp_dir().join(format!("jankykvm-ipc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::DirBuilder::new()
            .mode(0o755)
            .create(&base)
            .unwrap();
        assert!(
            check_private_dir(&base, uid)
                .unwrap_err()
                .contains("mode 755")
        );
        std::fs::set_permissions(&base, std::fs::Permissions::from_mode(0o700)).unwrap();
        check_private_dir(&base, uid).unwrap();

        let lock = try_lock(&base, "daemon.lock").unwrap().unwrap();
        assert!(try_lock(&base, "daemon.lock").unwrap().is_none());
        // A different lock name is independent (daemon vs GUI).
        assert!(try_lock(&base, "gui.lock").unwrap().is_some());
        drop(lock);
        let _lock = try_lock(&base, "daemon.lock").unwrap().unwrap();

        let stats = Arc::new(Mutex::new("{\"ok\":true}".to_owned()));
        let reloads = Arc::new(Mutex::new(0));
        let r2 = reloads.clone();
        let quits = Arc::new(Mutex::new(0));
        let q2 = quits.clone();
        let sock = serve_lines(&base, Endpoint::Daemon, move |line| {
            super::super::answer(line, &stats, &|r| match r {
                super::super::Request::Reload(tx) => {
                    *r2.lock().unwrap() += 1;
                    tx.send("{\"ok\":true,\"reloaded\":true}".into()).is_ok()
                }
                super::super::Request::Quit => {
                    *q2.lock().unwrap() += 1;
                    true
                }
            })
        })
        .unwrap();
        assert_eq!(std::fs::metadata(&sock).unwrap().mode() & 0o777, 0o600);
        let ask = |cmd: &str| {
            let s = UnixStream::connect(&sock).unwrap();
            (&s).write_all(format!("{cmd}\n").as_bytes()).unwrap();
            let mut out = String::new();
            BufReader::new(&s).read_line(&mut out).unwrap();
            out
        };
        assert!(ask("stats").contains("\"ok\":true"));
        assert!(ask("reload").contains("reloaded"));
        assert!(ask("apply on_connect").contains("unknown command"));
        assert!(ask(&"x".repeat(500)).contains("unknown command"));
        assert!(ask("quit").contains("\"stopping\":true"));
        assert_eq!(*reloads.lock().unwrap(), 1);
        assert_eq!(*quits.lock().unwrap(), 1);
        std::fs::remove_dir_all(&base).unwrap();
    }
}
