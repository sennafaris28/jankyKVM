//! Unix transport: `$XDG_RUNTIME_DIR/jankykvm/` (macOS: `$TMPDIR/jankykvm/`;
//! 0700, must be ours) holds
//! - `daemon.lock`: an exclusive `flock` (std `File::try_lock`); a second
//!   `jankykvm run` exits instead of fighting the first;
//! - `ipc.sock`: a Unix socket (0600).
//!
//! Peer credentials aren't checked (`UnixStream::peer_cred` is unstable in
//! std); access control is the 0700 directory owned by us, inside the 0700
//! runtime dir.

use super::{IO_TIMEOUT, MAX_REPLY, MAX_REQUEST, RELOAD_TIMEOUT, Request, answer};
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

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
    Ok(runtime_dir()?.join("ipc.sock"))
}

/// Take the single-instance lock. Keep the returned file alive for the
/// daemon's lifetime; the kernel releases the lock when the process exits.
pub fn single_instance(dir: &Path) -> Result<File, String> {
    let path = dir.join("daemon.lock");
    let f = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(&path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    match f.try_lock() {
        Ok(()) => Ok(f),
        Err(std::fs::TryLockError::WouldBlock) => Err(format!(
            "another `jankykvm run` is already running (lock held on {})",
            path.display()
        )),
        Err(std::fs::TryLockError::Error(e)) => Err(format!("locking {}: {e}", path.display())),
    }
}

/// Bind the socket (we hold the instance lock, so a leftover socket file is
/// stale) and answer requests on a background thread.
/// `stats` is answered from the shared snapshot without touching the loop, so
/// it works even while an apply is in progress.
pub fn serve(
    dir: &Path,
    stats: Arc<Mutex<String>>,
    to_loop: impl Fn(Request) -> bool + Send + 'static,
) -> Result<PathBuf, String> {
    let path = dir.join("ipc.sock");
    match std::fs::remove_file(&path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("removing stale {}: {e}", path.display())),
    }
    let listener = UnixListener::bind(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
        .map_err(|e| format!("chmod {}: {e}", path.display()))?;
    std::thread::Builder::new()
        .name("ipc".into())
        .spawn(move || {
            for conn in listener.incoming() {
                let Ok(s) = conn else { continue };
                let _ = handle(s, &stats, &to_loop);
            }
        })
        .map_err(|e| format!("spawning IPC thread: {e}"))?;
    Ok(path)
}

fn handle(
    s: UnixStream,
    stats: &Mutex<String>,
    to_loop: &impl Fn(Request) -> bool,
) -> std::io::Result<()> {
    s.set_read_timeout(Some(IO_TIMEOUT))?;
    s.set_write_timeout(Some(IO_TIMEOUT))?;
    let mut line = String::new();
    BufReader::new((&s).take(MAX_REQUEST)).read_line(&mut line)?;
    let reply = answer(&line, stats, to_loop);
    let mut w = &s;
    w.write_all(reply.as_bytes())?;
    w.write_all(b"\n")
}

/// Client side: send one command, return the reply line.
pub fn request(cmd: &str) -> Result<String, String> {
    let path = socket_path()?;
    let s = UnixStream::connect(&path).map_err(|e| {
        if matches!(
            e.kind(),
            std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
        ) {
            format!(
                "the daemon isn't running (nothing listening on {})",
                path.display()
            )
        } else {
            format!("{}: {e}", path.display())
        }
    })?;
    s.set_write_timeout(Some(IO_TIMEOUT))
        .map_err(|e| e.to_string())?;
    s.set_read_timeout(Some(if cmd == "reload" {
        RELOAD_TIMEOUT + IO_TIMEOUT
    } else {
        IO_TIMEOUT
    }))
    .map_err(|e| e.to_string())?;
    (&s).write_all(format!("{cmd}\n").as_bytes())
        .map_err(|e| e.to_string())?;
    let mut out = String::new();
    BufReader::new((&s).take(MAX_REPLY))
        .read_line(&mut out)
        .map_err(|e| format!("reading reply: {e}"))?;
    if out.is_empty() {
        return Err("the daemon closed the connection without answering".into());
    }
    Ok(out.trim_end().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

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

        let lock = single_instance(&base).unwrap();
        assert!(
            single_instance(&base)
                .unwrap_err()
                .contains("already running")
        );
        drop(lock);
        let _lock = single_instance(&base).unwrap();

        let stats = Arc::new(Mutex::new("{\"ok\":true}".to_owned()));
        let reloads = Arc::new(Mutex::new(0));
        let r2 = reloads.clone();
        let sock = serve(&base, stats, move |Request::Reload(tx)| {
            *r2.lock().unwrap() += 1;
            tx.send("{\"ok\":true,\"reloaded\":true}".into()).is_ok()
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
        assert_eq!(*reloads.lock().unwrap(), 1);
        std::fs::remove_dir_all(&base).unwrap();
    }
}
