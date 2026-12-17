//! Windows session gates:
//! - lock state: `WTSQuerySessionInformationW(WTSSessionInfoEx)` →
//!   `SessionFlags` (`WTS_SESSIONSTATE_LOCK` / `_UNLOCK`) for our own session,
//!   read on every check. Microsoft documents these two values as swapped on
//!   Windows 7 / Server 2008 R2; jankykvm targets Windows 10/11.
//! - sleep/resume: `PowerRegisterSuspendResumeNotification` with a callback,
//!   the windowless form of `WM_POWERBROADCAST` (same `PBT_APMSUSPEND` /
//!   `PBT_APMRESUMEAUTOMATIC` events, no hidden window or message loop).
#![allow(unsafe_code)]

use crate::pipeline::SessionProbe;
use crate::win::last_error;
use windows_sys::Win32::System::Power::{
    DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS, PowerRegisterSuspendResumeNotification,
};
use windows_sys::Win32::System::RemoteDesktop::{
    WTS_CURRENT_SERVER_HANDLE, WTS_CURRENT_SESSION, WTS_SESSIONSTATE_LOCK, WTS_SESSIONSTATE_UNLOCK,
    WTSFreeMemory, WTSINFOEXW, WTSQuerySessionInformationW, WTSSessionInfoEx,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    DEVICE_NOTIFY_CALLBACK, PBT_APMRESUMEAUTOMATIC, PBT_APMSUSPEND,
};

pub struct Wts;

impl Wts {
    pub fn new() -> Result<Self, String> {
        Ok(Self)
    }
}

impl SessionProbe for Wts {
    fn locked(&self) -> Result<bool, String> {
        let mut buf: *mut u16 = std::ptr::null_mut();
        let mut n = 0u32;
        // SAFETY: out-params are locals; on success `buf` is a WTS allocation
        // that we free below.
        let ok = unsafe {
            WTSQuerySessionInformationW(
                WTS_CURRENT_SERVER_HANDLE,
                WTS_CURRENT_SESSION,
                WTSSessionInfoEx,
                &mut buf,
                &mut n,
            )
        };
        if ok == 0 || buf.is_null() {
            return Err(last_error("WTSQuerySessionInformationW(WTSSessionInfoEx)"));
        }
        let res = if (n as usize) < size_of::<WTSINFOEXW>() {
            Err(format!("WTSSessionInfoEx: short buffer ({n} bytes)"))
        } else {
            // SAFETY: the buffer holds at least one WTSINFOEXW (size checked);
            // read_unaligned makes no alignment assumption.
            let info = unsafe { std::ptr::read_unaligned(buf.cast::<WTSINFOEXW>()) };
            if info.Level != 1 {
                Err(format!("WTSSessionInfoEx: unexpected level {}", info.Level))
            } else {
                // SAFETY: Level 1 means the union holds WTSInfoExLevel1.
                match unsafe { info.Data.WTSInfoExLevel1.SessionFlags } as u32 {
                    WTS_SESSIONSTATE_LOCK => Ok(true),
                    WTS_SESSIONSTATE_UNLOCK => Ok(false),
                    other => Err(format!("session lock state unknown (SessionFlags {other})")),
                }
            }
        };
        // SAFETY: `buf` was allocated by WTSQuerySessionInformationW.
        unsafe { WTSFreeMemory(buf.cast()) };
        res
    }
}

type SleepFn = Box<dyn Fn(bool) + Send + Sync>;

unsafe extern "system" fn on_power(
    ctx: *const core::ffi::c_void,
    kind: u32,
    _setting: *const core::ffi::c_void,
) -> u32 {
    // SAFETY: `ctx` is the leaked `SleepFn` registered in `watch_sleep`; it
    // lives for the rest of the process and is only ever read.
    let f = unsafe { &*ctx.cast::<SleepFn>() };
    match kind {
        PBT_APMSUSPEND => f(true),
        // Always sent on resume (RESUMESUSPEND only if a user is present), so
        // using just this one avoids a double "resumed".
        PBT_APMRESUMEAUTOMATIC => f(false),
        _ => {}
    }
    0
}

/// `on_signal(true)` before sleep, `on_signal(false)` after resume. Same
/// contract as the Linux `PrepareForSleep` watcher. The registration lives for
/// the daemon's lifetime (deliberately leaked, like the callback).
pub fn watch_sleep(on_signal: impl Fn(bool) + Send + Sync + 'static) -> Result<(), String> {
    let ctx: &'static SleepFn = Box::leak(Box::new(Box::new(on_signal) as SleepFn));
    let params: &'static mut DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS =
        Box::leak(Box::new(DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS {
            Callback: Some(on_power),
            Context: (ctx as *const SleepFn).cast_mut().cast(),
        }));
    let mut reg: *mut core::ffi::c_void = std::ptr::null_mut();
    // SAFETY: with DEVICE_NOTIFY_CALLBACK the recipient is a pointer to the
    // subscribe parameters, which (like the context) live forever.
    let r = unsafe {
        PowerRegisterSuspendResumeNotification(
            DEVICE_NOTIFY_CALLBACK,
            (params as *mut DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS).cast(),
            &mut reg,
        )
    };
    if r != 0 {
        return Err(format!(
            "PowerRegisterSuspendResumeNotification: {}",
            std::io::Error::from_raw_os_error(r as i32)
        ));
    }
    Ok(())
}
