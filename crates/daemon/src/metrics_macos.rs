//! Self-metrics on macOS via libproc, as the spec suggests:
//! - RSS and thread count: `proc_pidinfo(PROC_PIDTASKINFO)`;
//! - open FDs: `proc_pidinfo(PROC_PIDLISTFDS)`, counting the entries the
//!   kernel actually filled (a size-only query returns the table size, which
//!   includes empty slots);
//! - CPU time: `getrusage(RUSAGE_SELF)` (user + system, in µs), converted to
//!   the same 10 ms ticks as Linux. Not `pti_total_user`: on Apple Silicon
//!   that's in Mach absolute-time units, not nanoseconds.
//! - children/zombies: always 0. The macOS backend is pure CoreGraphics and
//!   the daemon spawns no processes there.
#![allow(unsafe_code)]

use super::{ProcSample, USER_HZ};

fn os_err(what: &str) -> String {
    format!("{what}: {}", std::io::Error::last_os_error())
}

pub fn sample() -> Result<ProcSample, String> {
    // SAFETY: no arguments, can't fail.
    let pid = unsafe { libc::getpid() };

    // SAFETY: proc_taskinfo is plain old data; all-zero is a valid value.
    let mut ti: libc::proc_taskinfo = unsafe { std::mem::zeroed() };
    let size = size_of::<libc::proc_taskinfo>() as libc::c_int;
    // SAFETY: `ti` is a writable buffer of exactly `size` bytes.
    let n = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTASKINFO,
            0,
            (&mut ti as *mut libc::proc_taskinfo).cast(),
            size,
        )
    };
    if n != size {
        return Err(os_err("proc_pidinfo(PROC_PIDTASKINFO)"));
    }

    // SAFETY: null buffer + 0 size = size query only.
    let need =
        unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, std::ptr::null_mut(), 0) };
    if need < 0 {
        return Err(os_err("proc_pidinfo(PROC_PIDLISTFDS) size"));
    }
    let entry = size_of::<libc::proc_fdinfo>();
    // Headroom for FDs opened between the two calls.
    let cap = need as usize / entry + 16;
    // SAFETY: proc_fdinfo is plain old data; all-zero is a valid value.
    let mut fds: Vec<libc::proc_fdinfo> = vec![unsafe { std::mem::zeroed() }; cap];
    let bytes = (cap * entry) as libc::c_int;
    // SAFETY: `fds` is a writable buffer of `bytes` bytes.
    let got = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDLISTFDS,
            0,
            fds.as_mut_ptr().cast(),
            bytes,
        )
    };
    if got < 0 {
        return Err(os_err("proc_pidinfo(PROC_PIDLISTFDS)"));
    }

    // SAFETY: rusage is plain old data; all-zero is a valid value.
    let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
    // SAFETY: `ru` is a writable rusage.
    if unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut ru) } != 0 {
        return Err(os_err("getrusage"));
    }
    let us = |t: libc::timeval| t.tv_sec.max(0) as u64 * 1_000_000 + t.tv_usec.max(0) as u64;
    let cpu_us = us(ru.ru_utime) + us(ru.ru_stime);

    Ok(ProcSample {
        rss_kb: ti.pti_resident_size / 1024,
        fds: got as u64 / entry as u64,
        threads: ti.pti_threadnum.max(0) as u64,
        cpu_ticks: cpu_us / (1_000_000 / USER_HZ),
        children: 0,
        zombies: 0,
    })
}
