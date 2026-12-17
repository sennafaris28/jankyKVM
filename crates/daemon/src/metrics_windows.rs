//! Self-metrics on Windows: working set (RSS), handle count
//! (`GetProcessHandleCount`, the spec's FD equivalent), threads and child
//! processes from a ToolHelp snapshot, CPU from `GetProcessTimes`.
//! Windows has no zombies (a process object is freed when its last handle
//! closes), so `zombies` is always 0. `children` counts live processes whose
//! parent pid is ours; pid reuse can over-count, never under-count.
#![allow(unsafe_code)]

use super::ProcSample;
use crate::win::Handle;
use windows_sys::Win32::Foundation::FILETIME;
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
    TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
};
use windows_sys::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentProcessId, GetProcessHandleCount, GetProcessTimes,
};

fn ft(t: FILETIME) -> u64 {
    (u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime)
}

pub fn sample() -> Result<ProcSample, String> {
    // SAFETY: pseudo-handle / pid of the current process; no cleanup needed.
    let (me, pid) = unsafe { (GetCurrentProcess(), GetCurrentProcessId()) };

    let mut pmc = PROCESS_MEMORY_COUNTERS {
        cb: size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
        ..Default::default()
    };
    // SAFETY: `pmc` is a correctly sized, writable struct; `cb` says so.
    if unsafe { K32GetProcessMemoryInfo(me, &mut pmc, pmc.cb) } == 0 {
        return Err(crate::win::last_error("GetProcessMemoryInfo"));
    }
    let mut handles = 0u32;
    // SAFETY: `handles` is a local out-param.
    if unsafe { GetProcessHandleCount(me, &mut handles) } == 0 {
        return Err(crate::win::last_error("GetProcessHandleCount"));
    }
    let (mut c, mut e, mut k, mut u) = (
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
    );
    // SAFETY: four local FILETIME out-params.
    if unsafe { GetProcessTimes(me, &mut c, &mut e, &mut k, &mut u) } == 0 {
        return Err(crate::win::last_error("GetProcessTimes"));
    }
    // 100 ns units → ticks of 1/USER_HZ s (10 ms), same unit as Linux.
    let cpu_ticks = (ft(k) + ft(u)) / (10_000_000 / super::USER_HZ);

    // SAFETY: snapshot of all threads; the handle is checked and closed by Handle.
    let snap = Handle::new(unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) })?;
    let mut te = THREADENTRY32 {
        dwSize: size_of::<THREADENTRY32>() as u32,
        ..Default::default()
    };
    let mut threads = 0u64;
    // SAFETY: `te` is sized via dwSize as the API requires; snapshot is valid.
    let mut more = unsafe { Thread32First(snap.0, &mut te) } != 0;
    while more {
        if te.th32OwnerProcessID == pid {
            threads += 1;
        }
        // SAFETY: as above.
        more = unsafe { Thread32Next(snap.0, &mut te) } != 0;
    }

    // SAFETY: as above, for processes.
    let snap = Handle::new(unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) })?;
    let mut pe = PROCESSENTRY32W {
        dwSize: size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    let mut children = 0u64;
    // SAFETY: `pe` is sized via dwSize; snapshot is valid.
    let mut more = unsafe { Process32FirstW(snap.0, &mut pe) } != 0;
    while more {
        if pe.th32ParentProcessID == pid && pe.th32ProcessID != pid {
            children += 1;
        }
        // SAFETY: as above.
        more = unsafe { Process32NextW(snap.0, &mut pe) } != 0;
    }

    Ok(ProcSample {
        rss_kb: pmc.WorkingSetSize as u64 / 1024,
        fds: u64::from(handles),
        threads,
        cpu_ticks,
        children,
        zombies: 0,
    })
}
