//! Windows transport: a named pipe `\\.\pipe\jankykvm-<your SID>`.
//!
//! Access control and anti-squatting:
//! - DACL `D:P(A;;GA;;;<your SID>)`: protected, only your account can open
//!   the pipe or create more instances of it. No SYSTEM/Administrators entry.
//! - One instance (`nMaxInstances = 1`) created with
//!   `FILE_FLAG_FIRST_PIPE_INSTANCE`: if anyone already owns the name (a
//!   squatter, or another daemon), `jankykvm run` fails at startup instead of
//!   sharing it. `PIPE_REJECT_REMOTE_CLIENTS`: local only.
//! - Clients open the pipe at `SECURITY_IDENTIFICATION` QoS, so even a fake
//!   server can't impersonate them, and refuse to talk unless the server
//!   process runs as the same user (`GetNamedPipeServerProcessId` → token SID).
//! - All I/O is overlapped with timeouts, so a stuck peer can't hang either side.
//!
//! The single-instance lock is `daemon.lock` in `%LOCALAPPDATA%\jankykvm\data`
//! (std `File::try_lock` = `LockFileEx`). The settings app uses the same
//! scheme with `gui.lock` and `\\.\pipe\jankykvm-gui-<your SID>`.
#![allow(unsafe_code)]

use super::{Endpoint, IO_TIMEOUT, MAX_REPLY, MAX_REQUEST};
use crate::win::{Handle, last_error, my_sid, process_user_sid, wide};
use std::fs::File;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{
    ERROR_BROKEN_PIPE, ERROR_IO_PENDING, ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED, GetLastError,
    HANDLE, HLOCAL, INVALID_HANDLE_VALUE, LocalFree, WAIT_OBJECT_0,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows_sys::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, FlushFileBuffers, PIPE_ACCESS_DUPLEX,
    ReadFile, SECURITY_IDENTIFICATION, WriteFile,
};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, GetNamedPipeServerProcessId,
    PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT,
};
use windows_sys::Win32::System::Threading::{
    CreateEventW, INFINITE, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, WaitForSingleObject,
};

fn pipe_name(ep: Endpoint) -> Result<String, String> {
    Ok(format!(
        r"\\.\pipe\jankykvm{}-{}",
        ep.pipe_infix(),
        my_sid()?
    ))
}

/// `%LOCALAPPDATA%\jankykvm\data`, created if missing. Per-user profile dirs
/// inherit an ACL that only grants you, SYSTEM and Administrators.
pub fn runtime_dir() -> Result<PathBuf, String> {
    let d = jankykvm_core::config::state_dir().ok_or("can't find %LOCALAPPDATA%")?;
    std::fs::create_dir_all(&d).map_err(|e| format!("{}: {e}", d.display()))?;
    Ok(d)
}

/// Try to take an exclusive lock on `dir\<name>`. `Ok(None)`: another
/// process holds it. Keep the returned file alive.
pub fn try_lock(dir: &Path, name: &str) -> Result<Option<File>, String> {
    let path = dir.join(name);
    let f = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    match f.try_lock() {
        Ok(()) => Ok(Some(f)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(e)) => Err(format!("locking {}: {e}", path.display())),
    }
}

/// Wait for an overlapped operation started on `h` with `ov`. On timeout the
/// I/O is cancelled *and waited for*, so `ov` and the buffer are never used
/// by the kernel after we return. `Err(code)`: Win32 error, `Err(0)`: timeout.
fn finish(
    h: HANDLE,
    ov: &mut OVERLAPPED,
    started: i32,
    timeout: Option<Duration>,
) -> Result<u32, u32> {
    if started == 0 {
        // SAFETY: reads this thread's last error.
        let e = unsafe { GetLastError() };
        if e == ERROR_PIPE_CONNECTED {
            return Ok(0);
        }
        if e != ERROR_IO_PENDING {
            return Err(e);
        }
    }
    let ms = timeout.map_or(INFINITE, |t| {
        t.as_millis().min(u128::from(u32::MAX - 1)) as u32
    });
    // SAFETY: `ov.hEvent` is the live event we created for this operation.
    let w = unsafe { WaitForSingleObject(ov.hEvent, ms) };
    let mut n = 0u32;
    if w != WAIT_OBJECT_0 {
        // SAFETY: cancels only this operation; then block until the kernel is
        // done with `ov` and the buffer (bWait = TRUE).
        unsafe {
            CancelIoEx(h, ov);
            GetOverlappedResult(h, ov, &mut n, 1);
        }
        return Err(0);
    }
    // SAFETY: the operation completed (event signalled); just collect the result.
    if unsafe { GetOverlappedResult(h, ov, &mut n, 0) } == 0 {
        // SAFETY: reads this thread's last error.
        return Err(unsafe { GetLastError() });
    }
    Ok(n)
}

fn io_err(code: u32) -> String {
    if code == 0 {
        "pipe I/O timed out".into()
    } else {
        format!(
            "pipe I/O: {}",
            std::io::Error::from_raw_os_error(code as i32)
        )
    }
}

fn event() -> Result<Handle, String> {
    // SAFETY: anonymous manual-reset event, default security, no name.
    Handle::new(unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) })
}

fn ov(ev: &Handle) -> OVERLAPPED {
    OVERLAPPED {
        hEvent: ev.0,
        ..Default::default()
    }
}

/// Read until `\n`, EOF, `max` bytes or the deadline.
fn read_line(h: HANDLE, max: u64, timeout: Duration) -> Result<String, String> {
    let ev = event()?;
    let deadline = Instant::now() + timeout;
    let mut out: Vec<u8> = Vec::new();
    let mut buf = [0u8; 512];
    while (out.len() as u64) < max && !out.contains(&b'\n') {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err("pipe read timed out".into());
        }
        let mut o = ov(&ev);
        let want = buf.len().min((max - out.len() as u64) as usize) as u32;
        // SAFETY: `buf` has `want` writable bytes and, like `o`, outlives the
        // operation (`finish` waits for completion or cancellation).
        let started = unsafe { ReadFile(h, buf.as_mut_ptr(), want, std::ptr::null_mut(), &mut o) };
        match finish(h, &mut o, started, Some(left)) {
            Ok(0) | Err(ERROR_BROKEN_PIPE) => break, // EOF: peer closed
            Ok(n) => out.extend_from_slice(&buf[..n as usize]),
            Err(e) => return Err(io_err(e)),
        }
    }
    let end = out.iter().position(|&b| b == b'\n').unwrap_or(out.len());
    Ok(String::from_utf8_lossy(&out[..end]).into_owned())
}

fn write_all(h: HANDLE, data: &[u8], timeout: Duration) -> Result<(), String> {
    let ev = event()?;
    let mut done = 0;
    let deadline = Instant::now() + timeout;
    while done < data.len() {
        let mut o = ov(&ev);
        let chunk = &data[done..];
        // SAFETY: `chunk` and `o` outlive the operation (see `finish`).
        let started = unsafe {
            WriteFile(
                h,
                chunk.as_ptr(),
                chunk.len() as u32,
                std::ptr::null_mut(),
                &mut o,
            )
        };
        let n = finish(
            h,
            &mut o,
            started,
            Some(deadline.saturating_duration_since(Instant::now())),
        )
        .map_err(io_err)?;
        if n == 0 {
            return Err("pipe write made no progress".into());
        }
        done += n as usize;
    }
    Ok(())
}

/// Create the (only) pipe instance now, so squatting/duplicates fail at
/// startup, then answer clients one at a time on a background thread.
pub fn serve_lines(
    _dir: &Path,
    ep: Endpoint,
    handler: impl Fn(&str) -> String + Send + 'static,
) -> Result<PathBuf, String> {
    let sid = my_sid()?;
    let name = pipe_name(ep)?;
    let sddl = wide(&format!("D:P(A;;GA;;;{sid})"));
    let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    // SAFETY: `sddl` is NUL-terminated; `sd` receives a LocalAlloc'd
    // descriptor that we free after CreateNamedPipeW has copied it.
    if unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            SDDL_REVISION_1,
            &mut sd,
            std::ptr::null_mut(),
        )
    } == 0
    {
        return Err(last_error("building the pipe's security descriptor"));
    }
    let sa = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: sd,
        bInheritHandle: 0,
    };
    let wname = wide(&name);
    // SAFETY: `wname` is NUL-terminated and `sa`/`sd` are alive for the call.
    let create = || unsafe {
        CreateNamedPipeW(
            wname.as_ptr(),
            PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED | FILE_FLAG_FIRST_PIPE_INSTANCE,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            1,
            4096,
            4096,
            0,
            &sa,
        )
    };
    // The caller holds the single-instance lock, so a taken name is normally
    // the previous instance: it lets go of the lock a moment before its pipe
    // (seen live 28/12/2026). Give it that moment; a squatter still fails.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let mut h = create();
    while h == INVALID_HANDLE_VALUE && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
        h = create();
    }
    let created = Handle::new(h).map_err(|_| {
        last_error(&format!(
            "creating {name} (already taken by another process? another instance, or a squatter)"
        ))
    });
    // SAFETY: `sd` came from ConvertStringSecurityDescriptorToSecurityDescriptorW.
    unsafe { LocalFree(sd as HLOCAL) };
    let pipe = created?;
    std::thread::Builder::new()
        .name(ep.thread_name().into())
        .spawn(move || {
            loop {
                if let Err(e) = serve_one(&pipe, &handler) {
                    eprintln!("jankykvm: ipc: {e}");
                }
                // SAFETY: our pipe handle; ends the client's session so the
                // instance can accept the next one.
                unsafe { DisconnectNamedPipe(pipe.0) };
            }
        })
        .map_err(|e| format!("spawning IPC thread: {e}"))?;
    Ok(PathBuf::from(name))
}

fn serve_one(pipe: &Handle, handler: &impl Fn(&str) -> String) -> Result<(), String> {
    let ev = event()?;
    let mut o = ov(&ev);
    // SAFETY: `o` outlives the operation (`finish` with no timeout waits for it).
    let started = unsafe { ConnectNamedPipe(pipe.0, &mut o) };
    finish(pipe.0, &mut o, started, None).map_err(io_err)?;
    let line = read_line(pipe.0, MAX_REQUEST, IO_TIMEOUT)?;
    let mut reply = handler(&line);
    reply.push('\n');
    write_all(pipe.0, reply.as_bytes(), IO_TIMEOUT)?;
    // SAFETY: our pipe handle; waits until the client has read the reply.
    unsafe { FlushFileBuffers(pipe.0) };
    Ok(())
}

/// Client side: send one command to `ep`, return the reply line.
pub fn request_at(ep: Endpoint, cmd: &str, timeout: Duration) -> Result<String, String> {
    let name = pipe_name(ep)?;
    let deadline = Instant::now() + IO_TIMEOUT;
    let f = loop {
        match std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(FILE_FLAG_OVERLAPPED)
            .security_qos_flags(SECURITY_IDENTIFICATION)
            .open(&name)
        {
            Ok(f) => break f,
            Err(e)
                if e.raw_os_error() == Some(ERROR_PIPE_BUSY as i32)
                    && Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(format!(
                    "{} (nothing listening on {name})",
                    ep.not_running()
                ));
            }
            Err(e) => return Err(format!("{name}: {e}")),
        }
    };
    let h = f.as_raw_handle() as HANDLE;
    verify_server(h)?;
    write_all(h, format!("{cmd}\n").as_bytes(), IO_TIMEOUT)?;
    let out = read_line(h, MAX_REPLY, timeout).map_err(|e| format!("reading reply: {e}"))?;
    if out.is_empty() {
        return Err(format!(
            "{} closed the connection without answering",
            ep.peer()
        ));
    }
    Ok(out.trim_end().to_owned())
}

/// Refuse to talk to a pipe server that isn't running as us.
fn verify_server(h: HANDLE) -> Result<(), String> {
    let mut pid = 0u32;
    // SAFETY: `h` is our open pipe handle; `pid` is a local out-param.
    if unsafe { GetNamedPipeServerProcessId(h, &mut pid) } == 0 {
        return Err(last_error("GetNamedPipeServerProcessId"));
    }
    // SAFETY: plain open by pid with the least access right that allows
    // reading the token; the result is checked by Handle::new.
    let proc_ = Handle::new(unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) })
        .map_err(|_| last_error("opening the pipe server process"))?;
    let theirs = process_user_sid(proc_.0)?;
    if theirs != my_sid()? {
        return Err(format!(
            "refusing: the process serving the jankykvm pipe (pid {pid}) runs as another user ({theirs}); possible pipe squatting"
        ));
    }
    Ok(())
}
