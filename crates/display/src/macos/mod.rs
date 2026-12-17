//! macOS backend: CoreGraphics display configuration
//! (`CGGetOnlineDisplayList`, `CGBeginDisplayConfiguration`,
//! `CGConfigureDisplayMirrorOfDisplay`, `CGConfigureDisplayOrigin`,
//! `CGCompleteDisplayConfiguration`).
//!
//! FFI module: `unsafe` is allowed here only, and every block has a SAFETY
//! comment. The ~20 CoreGraphics functions are declared by hand (signatures
//! cross-checked against the `core-graphics` 0.23 / `objc2-core-graphics` 0.3
//! bindings), so no new crate is needed. Planning lives in `macplan`.
//!
//! What macOS can't do through public API: turn a display off. `disable` is
//! refused (no private SPI is used at all). Changes are committed with
//! `kCGConfigureForSession`: they last until logout, and macOS' own saved
//! arrangement is untouched (the analogue of Mutter "temporary" / Windows
//! without `SDC_SAVE_TO_DATABASE`).
#![allow(unsafe_code)]

use std::time::{Duration, Instant};

use jankykvm_core::display::{Display, Mode, assign_keys, layout_matches, summarize};
use jankykvm_core::profile::Target;

use crate::macplan::{self, MacOut};
use crate::winplan::Place;
use crate::{ApplyMode, ApplyReport, DisplayBackend, DisplayError, RestoreReport, Snapshot};

const CONFIRM_TIMEOUT: Duration = Duration::from_secs(5);
/// Entering/leaving a mirror set re-trains links and can take seconds.
const CONFIRM_TIMEOUT_MIRROR: Duration = Duration::from_secs(12);
const POLL: Duration = Duration::from_millis(250);
const MAX_DISPLAYS: u32 = 32;

mod ffi {
    use std::ffi::c_void;

    pub type CGDirectDisplayID = u32;
    pub type CGError = i32;
    pub type CGDisplayConfigRef = *mut c_void;
    pub type CGDisplayModeRef = *mut c_void;
    /// `boolean_t`: `int` on arm64, `unsigned int` on x86_64; both 32-bit and
    /// only ever compared with 0 here.
    pub type BooleanT = u32;

    pub const K_CG_ERROR_SUCCESS: CGError = 0;
    /// `kCGConfigureForSession`: lasts until logout, not saved.
    pub const K_CG_CONFIGURE_FOR_SESSION: u32 = 1;
    pub const K_CG_NULL_DIRECT_DISPLAY: CGDirectDisplayID = 0;

    #[repr(C)]
    #[derive(Clone, Copy, Debug, Default)]
    pub struct CGPoint {
        pub x: f64,
        pub y: f64,
    }
    #[repr(C)]
    #[derive(Clone, Copy, Debug, Default)]
    pub struct CGSize {
        pub width: f64,
        pub height: f64,
    }
    #[repr(C)]
    #[derive(Clone, Copy, Debug, Default)]
    pub struct CGRect {
        pub origin: CGPoint,
        pub size: CGSize,
    }

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        pub fn CGGetOnlineDisplayList(
            max: u32,
            displays: *mut CGDirectDisplayID,
            count: *mut u32,
        ) -> CGError;
        pub fn CGDisplayIsBuiltin(d: CGDirectDisplayID) -> BooleanT;
        pub fn CGDisplayIsMain(d: CGDirectDisplayID) -> BooleanT;
        pub fn CGDisplayIsAsleep(d: CGDirectDisplayID) -> BooleanT;
        pub fn CGDisplayMirrorsDisplay(d: CGDirectDisplayID) -> CGDirectDisplayID;
        pub fn CGDisplayBounds(d: CGDirectDisplayID) -> CGRect;
        pub fn CGDisplayVendorNumber(d: CGDirectDisplayID) -> u32;
        pub fn CGDisplayModelNumber(d: CGDirectDisplayID) -> u32;
        pub fn CGDisplaySerialNumber(d: CGDirectDisplayID) -> u32;
        pub fn CGDisplayUnitNumber(d: CGDirectDisplayID) -> u32;
        pub fn CGDisplayCopyDisplayMode(d: CGDirectDisplayID) -> CGDisplayModeRef;
        pub fn CGDisplayModeGetWidth(m: CGDisplayModeRef) -> usize;
        pub fn CGDisplayModeGetPixelWidth(m: CGDisplayModeRef) -> usize;
        pub fn CGDisplayModeGetPixelHeight(m: CGDisplayModeRef) -> usize;
        pub fn CGDisplayModeGetRefreshRate(m: CGDisplayModeRef) -> f64;
        pub fn CGDisplayModeRelease(m: CGDisplayModeRef);
        pub fn CGBeginDisplayConfiguration(cfg: *mut CGDisplayConfigRef) -> CGError;
        pub fn CGConfigureDisplayOrigin(
            cfg: CGDisplayConfigRef,
            d: CGDirectDisplayID,
            x: i32,
            y: i32,
        ) -> CGError;
        pub fn CGConfigureDisplayMirrorOfDisplay(
            cfg: CGDisplayConfigRef,
            d: CGDirectDisplayID,
            master: CGDirectDisplayID,
        ) -> CGError;
        pub fn CGCompleteDisplayConfiguration(cfg: CGDisplayConfigRef, option: u32) -> CGError;
        pub fn CGCancelDisplayConfiguration(cfg: CGDisplayConfigRef) -> CGError;
    }
}

use ffi::*;

fn cg_err(what: &str, e: CGError) -> DisplayError {
    DisplayError(format!("{what} failed (CGError {e})"))
}

/// What one read of CoreGraphics gives us.
struct State {
    outs: Vec<MacOut>,
    displays: Vec<Display>,
}

fn online_ids() -> Result<Vec<u32>, DisplayError> {
    let mut ids = [0u32; MAX_DISPLAYS as usize];
    let mut n = 0u32;
    // SAFETY: `ids` holds MAX_DISPLAYS entries and that's the max we pass;
    // `n` is a local out-param.
    let e = unsafe { CGGetOnlineDisplayList(MAX_DISPLAYS, ids.as_mut_ptr(), &mut n) };
    if e != K_CG_ERROR_SUCCESS {
        return Err(cg_err("CGGetOnlineDisplayList", e));
    }
    Ok(ids[..(n.min(MAX_DISPLAYS)) as usize].to_vec())
}

/// (pixel mode, scale = pixels per point), `None` if CoreGraphics has none.
fn mode_of(id: u32) -> Option<(Mode, f64)> {
    // SAFETY: plain query on a display id; returns a +1 reference or null.
    let m = unsafe { CGDisplayCopyDisplayMode(id) };
    if m.is_null() {
        return None;
    }
    // SAFETY: `m` is a valid mode ref until the release below.
    let (pw, ph, w, hz) = unsafe {
        (
            CGDisplayModeGetPixelWidth(m),
            CGDisplayModeGetPixelHeight(m),
            CGDisplayModeGetWidth(m),
            CGDisplayModeGetRefreshRate(m),
        )
    };
    // SAFETY: balances the Copy above; `m` isn't used afterwards.
    unsafe { CGDisplayModeRelease(m) };
    let scale = if w > 0 { pw as f64 / w as f64 } else { 1.0 };
    Some((
        Mode {
            width: u32::try_from(pw).unwrap_or(0),
            height: u32::try_from(ph).unwrap_or(0),
            refresh_hz: hz,
        },
        scale,
    ))
}

fn read_state() -> Result<State, DisplayError> {
    struct Raw {
        id: u32,
        builtin: bool,
        main: bool,
        mirrors: Option<u32>,
        bounds: CGRect,
        vendor: u32,
        model: u32,
        serial: u32,
        unit: u32,
        asleep: bool,
    }
    let raws: Vec<Raw> = online_ids()?
        .into_iter()
        .map(|id| {
            // SAFETY: read-only queries on an id CoreGraphics just listed; an
            // id that went away in between yields zeros, not UB.
            unsafe {
                let m = CGDisplayMirrorsDisplay(id);
                Raw {
                    id,
                    builtin: CGDisplayIsBuiltin(id) != 0,
                    main: CGDisplayIsMain(id) != 0,
                    mirrors: (m != K_CG_NULL_DIRECT_DISPLAY).then_some(m),
                    bounds: CGDisplayBounds(id),
                    vendor: CGDisplayVendorNumber(id),
                    model: CGDisplayModelNumber(id),
                    serial: CGDisplaySerialNumber(id),
                    unit: CGDisplayUnitNumber(id),
                    asleep: CGDisplayIsAsleep(id) != 0,
                }
            }
        })
        .collect();

    let mut displays: Vec<Display> = raws
        .iter()
        .map(|r| {
            let (vendor, model, serial) = macplan::edid_parts(r.vendor, r.model, r.serial);
            let mode = mode_of(r.id);
            Display {
                key: String::new(),
                connector: macplan::connector_name(r.builtin, r.unit),
                name: if r.builtin {
                    "Built-in display".into()
                } else {
                    format!("{vendor} {model}").trim().to_owned()
                },
                vendor,
                model,
                serial,
                builtin: r.builtin,
                // No public way to turn one off: every online display is on
                // (a sleeping one is still part of the arrangement).
                enabled: true,
                primary: r.main,
                current_mode: mode.as_ref().map(|m| m.0.clone()),
                preferred_mode: None,
                position: Some((r.bounds.origin.x as i32, r.bounds.origin.y as i32)),
                scale: mode.map(|m| m.1),
                mirrored_with: vec![],
            }
        })
        .collect();
    assign_keys(&mut displays);

    let outs: Vec<MacOut> = raws
        .iter()
        .zip(&displays)
        .map(|(r, d)| MacOut {
            key: d.key.clone(),
            connector: d.connector.clone(),
            id: r.id,
            mirrors: r.mirrors,
            pos: (r.bounds.origin.x as i32, r.bounds.origin.y as i32),
            size: (
                r.bounds.size.width.max(0.0) as u32,
                r.bounds.size.height.max(0.0) as u32,
            ),
        })
        .collect();
    // Mirror partners (same set = same master after following the chain) and
    // the shared primary flag, as Mutter reports a mirrored logical monitor.
    let groups: Vec<u32> = macplan::as_outs(&outs)
        .iter()
        .map(|o| o.source.unwrap_or(o.target))
        .collect();
    let main_group = raws.iter().zip(&groups).find(|(r, _)| r.main).map(|g| *g.1);
    for i in 0..displays.len() {
        let partners: Vec<String> = (0..displays.len())
            .filter(|&j| j != i && groups[j] == groups[i])
            .map(|j| displays[j].key.clone())
            .collect();
        displays[i].mirrored_with = partners;
        displays[i].primary |= main_group == Some(groups[i]);
    }
    if raws.iter().any(|r| r.asleep) {
        // Kept as on; noted so `display list` isn't misleading.
        for (d, r) in displays.iter_mut().zip(&raws) {
            if r.asleep {
                d.name += " (asleep)";
            }
        }
    }
    Ok(State { outs, displays })
}

/// One `CGBeginDisplayConfiguration` … `Complete`/`Cancel` transaction.
struct Txn(CGDisplayConfigRef);

impl Txn {
    fn begin() -> Result<Self, DisplayError> {
        let mut c: CGDisplayConfigRef = std::ptr::null_mut();
        // SAFETY: `c` is a local out-param.
        let e = unsafe { CGBeginDisplayConfiguration(&mut c) };
        if e != K_CG_ERROR_SUCCESS || c.is_null() {
            return Err(cg_err("CGBeginDisplayConfiguration", e));
        }
        Ok(Self(c))
    }

    fn mirror(&self, d: u32, master: u32) -> Result<(), DisplayError> {
        // SAFETY: `self.0` is an open configuration (not yet completed or
        // cancelled: both consume `self`).
        let e = unsafe { CGConfigureDisplayMirrorOfDisplay(self.0, d, master) };
        if e != K_CG_ERROR_SUCCESS {
            return Err(cg_err(
                &format!("CGConfigureDisplayMirrorOfDisplay({d}, {master})"),
                e,
            ));
        }
        Ok(())
    }

    fn origin(&self, d: u32, x: i32, y: i32) -> Result<(), DisplayError> {
        // SAFETY: as in `mirror`.
        let e = unsafe { CGConfigureDisplayOrigin(self.0, d, x, y) };
        if e != K_CG_ERROR_SUCCESS {
            return Err(cg_err(
                &format!("CGConfigureDisplayOrigin({d}, {x}, {y})"),
                e,
            ));
        }
        Ok(())
    }

    fn complete(self) -> Result<(), DisplayError> {
        let c = self.0;
        std::mem::forget(self);
        // SAFETY: `c` is open; Complete consumes it (also on error).
        let e = unsafe { CGCompleteDisplayConfiguration(c, K_CG_CONFIGURE_FOR_SESSION) };
        if e != K_CG_ERROR_SUCCESS {
            return Err(cg_err("CGCompleteDisplayConfiguration", e));
        }
        Ok(())
    }
}

impl Drop for Txn {
    /// Not completed → cancelled, so an early `?` never leaves a
    /// configuration open.
    fn drop(&mut self) {
        // SAFETY: `self.0` is open (complete() forgets self before consuming).
        unsafe { CGCancelDisplayConfiguration(self.0) };
    }
}

fn describe_mirrors(st: &State, plan: &[(u32, u32)]) -> String {
    let name = |id: u32| {
        st.outs
            .iter()
            .find(|o| o.id == id)
            .map_or_else(|| id.to_string(), |o| o.connector.clone())
    };
    let mut s = String::from("CoreGraphics (kCGConfigureForSession):");
    for (d, m) in plan {
        if *m == K_CG_NULL_DIRECT_DISPLAY {
            s += &format!("\n  CGConfigureDisplayMirrorOfDisplay({}, none)", name(*d));
        } else {
            s += &format!(
                "\n  CGConfigureDisplayMirrorOfDisplay({}, {})",
                name(*d),
                name(*m)
            );
        }
    }
    s
}

fn describe_layout(st: &State, pl: &[Place]) -> String {
    let mut s = String::from("CoreGraphics (kCGConfigureForSession):");
    for p in pl {
        let n = st
            .outs
            .iter()
            .find(|o| o.id == p.source)
            .map_or_else(|| p.source.to_string(), |o| o.connector.clone());
        s += &format!(
            "\n  CGConfigureDisplayOrigin({n}, {}, {})",
            p.pos.0, p.pos.1
        );
    }
    s
}

/// The mirror/origin state to put back on rollback/restore.
#[derive(Clone)]
struct Saved(Vec<MacOut>);

fn put_back(saved: &Saved) -> Result<(), DisplayError> {
    let now = read_state()?;
    let txn = Txn::begin()?;
    for o in &saved.0 {
        if now.outs.iter().any(|n| n.id == o.id) {
            txn.mirror(o.id, o.mirrors.unwrap_or(K_CG_NULL_DIRECT_DISPLAY))?;
        }
    }
    txn.complete()?;
    let txn = Txn::begin()?;
    for o in saved.0.iter().filter(|o| o.mirrors.is_none()) {
        if now.outs.iter().any(|n| n.id == o.id) {
            txn.origin(o.id, o.pos.0, o.pos.1)?;
        }
    }
    txn.complete()
}

pub struct CoreGraphics;

impl CoreGraphics {
    fn wait(
        &self,
        timeout: Duration,
        sent: Instant,
        timeline: &mut Vec<(u128, String)>,
        ok: impl Fn(&[Display]) -> bool,
    ) -> Result<bool, DisplayError> {
        loop {
            let ds = read_state()?.displays;
            let s = summarize(&ds);
            if timeline.last().is_none_or(|(_, l)| *l != s) {
                timeline.push((sent.elapsed().as_millis(), s));
            }
            if ok(&ds) {
                return Ok(true);
            }
            if sent.elapsed() >= timeout {
                return Ok(false);
            }
            std::thread::sleep(POLL);
        }
    }

    fn rollback(&self, saved: &Saved, why: String) -> DisplayError {
        match put_back(saved) {
            Ok(()) => DisplayError(format!("{why}; rolled back to the previous layout")),
            Err(e) => DisplayError(format!(
                "{why}; ROLLBACK FAILED too ({e}); see README 'screen went black'"
            )),
        }
    }
}

/// Mirror part of `Target::is_satisfied_by`, ignoring the primary.
fn mirrors_ok(target: &Target, ds: &[Display]) -> bool {
    target.displays.iter().filter(|t| t.enabled).all(|t| {
        ds.iter()
            .find(|d| d.key == t.key)
            .is_some_and(|d| match &t.mirror_of {
                Some(src) => d.mirrored_with.contains(src),
                None => true,
            })
    })
}

impl DisplayBackend for CoreGraphics {
    fn name(&self) -> &'static str {
        "macOS CoreGraphics"
    }

    fn list(&self) -> Result<Vec<Display>, DisplayError> {
        Ok(read_state()?.displays)
    }

    fn apply(&self, target: &Target, mode: ApplyMode) -> Result<ApplyReport, DisplayError> {
        let st = read_state()?;
        let mut report = ApplyReport {
            noop: false,
            call: None,
            notes: target.notes.clone(),
            verified_by_backend: false,
            applied: false,
            confirm_timeline: vec![],
        };
        macplan::refuse_disable(&st.outs, target).map_err(DisplayError)?;
        if target.is_satisfied_by(&st.displays) {
            report.noop = true;
            return Ok(report);
        }
        let plan = macplan::mirrors(&st.outs, target).map_err(DisplayError)?;
        let layout_now = if plan.is_empty() {
            macplan::layout(&st.outs, target).map_err(DisplayError)?
        } else {
            None
        };
        let mut calls = vec![];
        if !plan.is_empty() {
            calls.push(describe_mirrors(&st, &plan));
            calls.push(
                "then: move the primary to (0,0), keeping the arrangement (or the remembered one)"
                    .into(),
            );
        } else if let Some(pl) = &layout_now {
            calls.push(describe_layout(&st, pl));
        }
        report.call = Some(calls.join("\n"));
        if mode == ApplyMode::DryRun {
            return Ok(report);
        }
        if mode == ApplyMode::Verify {
            // CoreGraphics has no validate-only mode. The closest thing: open a
            // transaction, stage every call (each checks its arguments), then
            // cancel it. Nothing reaches the window server.
            let txn = Txn::begin()?;
            for (d, m) in &plan {
                txn.mirror(*d, *m)?;
            }
            for p in layout_now.iter().flatten() {
                txn.origin(p.source, p.pos.0, p.pos.1)?;
            }
            drop(txn); // cancels
            report.verified_by_backend = true;
            report.notes.push(
                "CoreGraphics has no full validate mode: the calls were staged and cancelled, which only checks their arguments".into(),
            );
            return Ok(report);
        }

        let saved = Saved(st.outs.clone());
        let timeout = if plan.is_empty() {
            CONFIRM_TIMEOUT
        } else {
            CONFIRM_TIMEOUT_MIRROR
        };
        let sent = Instant::now();
        if !plan.is_empty() {
            let txn = Txn::begin()?;
            for (d, m) in &plan {
                txn.mirror(*d, *m)?;
            }
            txn.complete().map_err(|e| self.rollback(&saved, e.0))?;
            if !self.wait(timeout, sent, &mut report.confirm_timeline, |ds| {
                mirrors_ok(target, ds)
            })? {
                return Err(self.rollback(
                    &saved,
                    "displays didn't reach the requested mirror state".into(),
                ));
            }
        }
        let now = if plan.is_empty() { st } else { read_state()? };
        let pl = if plan.is_empty() {
            layout_now
        } else {
            macplan::layout(&now.outs, target).map_err(|e| self.rollback(&saved, e))?
        };
        if let Some(pl) = &pl {
            // Phase 1 may already have changed things: every failure rolls back.
            let staged = || -> Result<(), DisplayError> {
                let txn = Txn::begin()?;
                for p in pl {
                    txn.origin(p.source, p.pos.0, p.pos.1)?;
                }
                txn.complete()
            };
            staged().map_err(|e| self.rollback(&saved, e.0))?;
            let mut call = vec![];
            if !plan.is_empty() {
                call.push(describe_mirrors(&now, &plan));
            }
            call.push(describe_layout(&now, pl));
            report.call = Some(call.join("\n"));
        }
        // Positions aren't part of the check: macOS may nudge displays so they
        // stay edge-adjacent. On/mirror/primary are.
        if !self.wait(timeout, sent, &mut report.confirm_timeline, |ds| {
            target.is_satisfied_by(ds)
        })? {
            return Err(self.rollback(&saved, "displays didn't reach the requested layout".into()));
        }
        report.applied = true;
        Ok(report)
    }

    fn snapshot(&self) -> Result<Snapshot, DisplayError> {
        let st = read_state()?;
        Ok(Snapshot::new(st.displays, Saved(st.outs)))
    }

    fn restore(&self, snap: &Snapshot) -> Result<RestoreReport, DisplayError> {
        let saved = snap
            .inner::<Saved>()
            .ok_or_else(|| DisplayError("snapshot is from another backend".into()))?;
        if layout_matches(&snap.displays, &read_state()?.displays) {
            return Ok(RestoreReport {
                noop: true,
                notes: vec![],
            });
        }
        put_back(saved)?;
        let start = Instant::now();
        let mut tl = vec![];
        let ok = self.wait(CONFIRM_TIMEOUT_MIRROR, start, &mut tl, |ds| {
            layout_matches(&snap.displays, ds)
        })?;
        Ok(RestoreReport {
            noop: false,
            notes: if ok {
                vec![]
            } else {
                vec![format!(
                    "restore sent, but the layout reads back as: {}",
                    tl.last().map(|t| t.1.as_str()).unwrap_or("?")
                )]
            },
        })
    }
}

pub fn detect() -> Result<Box<dyn DisplayBackend>, DisplayError> {
    online_ids()?;
    Ok(Box::new(CoreGraphics))
}
