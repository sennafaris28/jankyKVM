//! macOS session gates:
//! - lock state: `CGSessionCopyCurrentDictionary()`, read on every check.
//!   Locked when `CGSSessionScreenIsLocked` is true (a long-standing but
//!   undocumented key; absent = unlocked) or when our session isn't on the
//!   console (`kCGSSessionOnConsoleKey` false: fast user switching). No
//!   dictionary at all (e.g. no window-server session) = can't tell → error,
//!   which the gate treats as locked.
//! - sleep/resume: IOKit `IORegisterForSystemPower` (Apple's documented C API
//!   for sleep/wake notifications, QA1340) on its own thread with a CFRunLoop,
//!   instead of `NSWorkspace` notifications: same events, no Objective-C
//!   runtime or AppKit dependency.
#![allow(unsafe_code)]

use std::ffi::c_void;

use core_foundation_sys::base::{CFGetTypeID, CFRelease, CFTypeRef};
use core_foundation_sys::dictionary::{CFDictionaryGetValue, CFDictionaryRef};
use core_foundation_sys::number::{CFBooleanGetTypeID, CFBooleanGetValue, CFBooleanRef};
use core_foundation_sys::runloop::{
    CFRunLoopAddSource, CFRunLoopGetCurrent, CFRunLoopRun, kCFRunLoopDefaultMode,
};
use core_foundation_sys::string::{CFStringCreateWithBytes, kCFStringEncodingUTF8};
use io_kit_sys::types::{io_connect_t, io_object_t, io_service_t};
use io_kit_sys::{IONotificationPortGetRunLoopSource, IONotificationPortRef};

use crate::pipeline::SessionProbe;

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGSessionCopyCurrentDictionary() -> CFDictionaryRef;
}

// <IOKit/pwr_mgt/IOPMLib.h>; io-kit-sys 0.5 doesn't bind these two.
#[link(name = "IOKit", kind = "framework")]
unsafe extern "C" {
    fn IORegisterForSystemPower(
        refcon: *mut c_void,
        port: *mut IONotificationPortRef,
        callback: unsafe extern "C" fn(*mut c_void, io_service_t, u32, *mut c_void),
        notifier: *mut io_object_t,
    ) -> io_connect_t;
    fn IOAllowPowerChange(kernel_port: io_connect_t, notification_id: isize) -> i32;
}

// <IOKit/IOMessage.h>: iokit_common_msg(x) = sys_iokit (0x38 << 26) | x.
const K_IO_MESSAGE_CAN_SYSTEM_SLEEP: u32 = 0xe000_0270;
const K_IO_MESSAGE_SYSTEM_WILL_SLEEP: u32 = 0xe000_0280;
const K_IO_MESSAGE_SYSTEM_HAS_POWERED_ON: u32 = 0xe000_0300;

/// Owned CF reference, released on drop.
struct Cf(CFTypeRef);

impl Drop for Cf {
    fn drop(&mut self) {
        // SAFETY: `self.0` is a non-null +1 reference we own (checked at
        // construction) and it's released exactly once.
        unsafe { CFRelease(self.0) };
    }
}

fn cf_str(s: &str) -> Option<Cf> {
    // SAFETY: `s` is valid UTF-8 for `s.len()` bytes; null allocator =
    // default. Returns a +1 reference or null.
    let r = unsafe {
        CFStringCreateWithBytes(
            std::ptr::null(),
            s.as_ptr(),
            s.len() as isize,
            kCFStringEncodingUTF8,
            0,
        )
    };
    (!r.is_null()).then(|| Cf(r.cast()))
}

/// `Some(bool)` if `key` holds a CFBoolean, `None` if absent or another type.
fn dict_bool(dict: CFDictionaryRef, key: &str) -> Option<bool> {
    let k = cf_str(key)?;
    // SAFETY: `dict` is a live dictionary (owned by the caller); Get follows
    // the "get rule": the value isn't retained, so we don't release it.
    let v = unsafe { CFDictionaryGetValue(dict, k.0) };
    if v.is_null() {
        return None;
    }
    // SAFETY: `v` is a live CF object from the dictionary; checking its type
    // before reading it as a CFBoolean.
    unsafe {
        (CFGetTypeID(v) == CFBooleanGetTypeID()).then(|| CFBooleanGetValue(v as CFBooleanRef))
    }
}

pub struct CgSession;

impl CgSession {
    pub fn new() -> Result<Self, String> {
        Ok(Self)
    }
}

impl SessionProbe for CgSession {
    fn locked(&self) -> Result<bool, String> {
        // SAFETY: no arguments; returns a +1 dictionary or null.
        let d = unsafe { CGSessionCopyCurrentDictionary() };
        if d.is_null() {
            return Err("CGSessionCopyCurrentDictionary returned nothing (no GUI session?)".into());
        }
        let owned = Cf(d.cast());
        let on_console = dict_bool(d, "kCGSSessionOnConsoleKey");
        let locked = dict_bool(d, "CGSSessionScreenIsLocked");
        drop(owned);
        Ok(on_console == Some(false) || locked == Some(true))
    }
}

type SleepFn = Box<dyn Fn(bool) + Send + Sync>;

/// What the power callback needs: the handler and the root port for
/// `IOAllowPowerChange`. Leaked: lives as long as the process.
struct PowerCtx {
    f: SleepFn,
    root: std::sync::OnceLock<io_connect_t>,
}

unsafe extern "C" fn on_power(refcon: *mut c_void, _s: io_service_t, msg: u32, arg: *mut c_void) {
    // SAFETY: `refcon` is the leaked `PowerCtx` from `watch_sleep`; it lives
    // for the rest of the process and is only ever read.
    let ctx = unsafe { &*refcon.cast::<PowerCtx>() };
    let allow = || {
        if let Some(&root) = ctx.root.get() {
            // SAFETY: `root` is the port IORegisterForSystemPower returned;
            // `arg` is the notification id IOKit passed for this message.
            unsafe { IOAllowPowerChange(root, arg as isize) };
        }
    };
    match msg {
        // Idle sleep request: we never veto it.
        K_IO_MESSAGE_CAN_SYSTEM_SLEEP => allow(),
        K_IO_MESSAGE_SYSTEM_WILL_SLEEP => {
            (ctx.f)(true);
            // Must be acknowledged, or sleep is delayed by 30 s.
            allow();
        }
        K_IO_MESSAGE_SYSTEM_HAS_POWERED_ON => (ctx.f)(false),
        _ => {}
    }
}

/// `on_signal(true)` before sleep, `on_signal(false)` after wake. Same
/// contract as the Linux `PrepareForSleep` watcher. Runs a dedicated thread
/// parked in `CFRunLoopRun` (no polling); the registration lives for the
/// daemon's lifetime.
pub fn watch_sleep(on_signal: impl Fn(bool) + Send + Sync + 'static) -> Result<(), String> {
    let ctx: &'static PowerCtx = Box::leak(Box::new(PowerCtx {
        f: Box::new(on_signal),
        root: std::sync::OnceLock::new(),
    }));
    let (tx, rx) = std::sync::mpsc::channel::<Result<(), String>>();
    // Raw pointers aren't Send; the address is (the context is 'static).
    let addr = ctx as *const PowerCtx as usize;
    std::thread::Builder::new()
        .name("jankykvm-power".into())
        .spawn(move || {
            let ctx = addr as *const PowerCtx;
            let mut port: IONotificationPortRef = std::ptr::null_mut();
            let mut notifier: io_object_t = 0;
            // SAFETY: refcon is the 'static context; out-params are locals.
            let root = unsafe {
                IORegisterForSystemPower(ctx.cast_mut().cast(), &mut port, on_power, &mut notifier)
            };
            if root == 0 || port.is_null() {
                let _ = tx.send(Err("IORegisterForSystemPower failed".into()));
                return;
            }
            // SAFETY: `ctx` is the leaked context (valid forever).
            let _ = unsafe { &*ctx }.root.set(root);
            // SAFETY: `port` is the live notification port from above; its
            // run-loop source is added to this thread's run loop, which then
            // runs forever (it never returns while the source is attached).
            unsafe {
                let src = IONotificationPortGetRunLoopSource(port);
                CFRunLoopAddSource(CFRunLoopGetCurrent(), src, kCFRunLoopDefaultMode);
            }
            let _ = tx.send(Ok(()));
            // SAFETY: runs this thread's run loop; callbacks arrive here.
            unsafe { CFRunLoopRun() };
        })
        .map_err(|e| format!("spawning power thread: {e}"))?;
    rx.recv()
        .map_err(|_| "power thread exited during setup".to_string())?
}
