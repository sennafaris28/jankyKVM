//! Windows backend: the CCD API (`QueryDisplayConfig` / `SetDisplayConfig`).
//!
//! FFI module: `unsafe` is allowed here only, and every block has a SAFETY
//! comment (enforced by clippy `undocumented_unsafe_blocks`). Planning lives
//! in the pure `winplan` module; this file only reads and writes CCD structs.
//!
//! Changes are sent **without** `SDC_SAVE_TO_DATABASE`, the Windows analogue
//! of Mutter's "temporary" method: Windows' saved layout for this monitor set
//! is untouched, so a reboot or re-plug of a *monitor* brings it back.
//! `DisplaySwitch.exe /internal|/external|/extend|/clone` stays a documented
//! manual fallback only (it can't target one specific monitor).
#![allow(unsafe_code)]

mod icons;

use std::time::{Duration, Instant};

use jankykvm_core::display::{
    Display, Mode, assign_keys, is_meaningful_serial, layout_matches, summarize,
};
use jankykvm_core::profile::Target;
use windows_sys::Win32::Devices::Display::{
    DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME, DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
    DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_PREFERRED_MODE, DISPLAYCONFIG_MODE_INFO,
    DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE, DISPLAYCONFIG_MODE_INFO_TYPE_TARGET,
    DISPLAYCONFIG_PATH_INFO, DISPLAYCONFIG_RATIONAL, DISPLAYCONFIG_SOURCE_DEVICE_NAME,
    DISPLAYCONFIG_TARGET_DEVICE_NAME, DISPLAYCONFIG_TARGET_PREFERRED_MODE,
    DisplayConfigGetDeviceInfo, GetDisplayConfigBufferSizes, QDC_ALL_PATHS, QDC_ONLY_ACTIVE_PATHS,
    QUERY_DISPLAY_CONFIG_FLAGS, QueryDisplayConfig, SDC_ALLOW_CHANGES, SDC_APPLY,
    SDC_USE_SUPPLIED_DISPLAY_CONFIG, SDC_VALIDATE, SET_DISPLAY_CONFIG_FLAGS, SetDisplayConfig,
};
use windows_sys::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, ERROR_SUCCESS, LUID, POINTL};
use windows_sys::Win32::Graphics::Gdi::{
    CDS_TEST, ChangeDisplaySettingsExW, DEVMODEW, DISP_CHANGE_SUCCESSFUL,
    DISPLAYCONFIG_PATH_ACTIVE, DISPLAYCONFIG_PATH_MODE_IDX_INVALID, DM_DISPLAYFREQUENCY,
    DM_PELSHEIGHT, DM_PELSWIDTH, EnumDisplaySettingsW,
};
use windows_sys::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_BINARY, RegGetValueW};

use crate::winplan::{self, Adapter, Assign, Out, Place};
use crate::{ApplyMode, ApplyReport, DisplayBackend, DisplayError, RestoreReport, Snapshot};

const CONFIRM_TIMEOUT: Duration = Duration::from_secs(3);
/// A monitor going from off to on may take seconds to wake and train its link.
const CONFIRM_TIMEOUT_WAKE: Duration = Duration::from_secs(12);
const POLL: Duration = Duration::from_millis(250);

#[derive(Clone)]
struct Raw {
    paths: Vec<DISPLAYCONFIG_PATH_INFO>,
    modes: Vec<DISPLAYCONFIG_MODE_INFO>,
}

fn win_err(what: &str, code: u32) -> DisplayError {
    DisplayError(format!(
        "{what}: {} (code {code})",
        std::io::Error::from_raw_os_error(code as i32)
    ))
}

fn adapter(l: LUID) -> Adapter {
    (l.LowPart, l.HighPart)
}

fn query(flags: QUERY_DISPLAY_CONFIG_FLAGS) -> Result<Raw, DisplayError> {
    // The configuration can change between the size query and the read
    // (hotplug); the API then says ERROR_INSUFFICIENT_BUFFER and we retry.
    for _ in 0..5 {
        let (mut np, mut nm) = (0u32, 0u32);
        // SAFETY: both arguments point to live local u32s the call writes to.
        let r = unsafe { GetDisplayConfigBufferSizes(flags, &mut np, &mut nm) };
        if r != ERROR_SUCCESS {
            return Err(win_err("GetDisplayConfigBufferSizes", r));
        }
        let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); np as usize];
        let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); nm as usize];
        // SAFETY: the buffers hold exactly `np` / `nm` elements, which is what
        // we tell the API; it writes at most that many and updates the counts.
        // The topology-id pointer may be null unless QDC_DATABASE_CURRENT is set.
        let r = unsafe {
            QueryDisplayConfig(
                flags,
                &mut np,
                paths.as_mut_ptr(),
                &mut nm,
                modes.as_mut_ptr(),
                std::ptr::null_mut(),
            )
        };
        if r == ERROR_INSUFFICIENT_BUFFER {
            continue;
        }
        if r != ERROR_SUCCESS {
            return Err(win_err("QueryDisplayConfig", r));
        }
        paths.truncate(np as usize);
        modes.truncate(nm as usize);
        return Ok(Raw { paths, modes });
    }
    Err(DisplayError(
        "QueryDisplayConfig: the configuration kept changing while reading it".into(),
    ))
}

fn set(raw: &Raw, flags: SET_DISPLAY_CONFIG_FLAGS) -> Result<(), DisplayError> {
    // SAFETY: pointers and lengths come from live Vecs; the API only reads them.
    let r = unsafe {
        SetDisplayConfig(
            raw.paths.len() as u32,
            raw.paths.as_ptr(),
            raw.modes.len() as u32,
            raw.modes.as_ptr(),
            flags,
        )
    };
    if r == 0 {
        Ok(())
    } else {
        Err(win_err("SetDisplayConfig", r as u32))
    }
}

fn source_idx(p: &DISPLAYCONFIG_PATH_INFO) -> u32 {
    // SAFETY: we never pass QDC_VIRTUAL_MODE_AWARE, so the union holds the
    // plain `modeInfoIdx` (any u32 bit pattern is valid).
    unsafe { p.sourceInfo.Anonymous.modeInfoIdx }
}

fn target_idx(p: &DISPLAYCONFIG_PATH_INFO) -> u32 {
    // SAFETY: as in `source_idx`.
    unsafe { p.targetInfo.Anonymous.modeInfoIdx }
}

/// (width, height, position) of a source mode entry.
fn source_mode(m: &DISPLAYCONFIG_MODE_INFO) -> Option<(u32, u32, POINTL)> {
    if m.infoType != DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE {
        return None;
    }
    // SAFETY: infoType SOURCE means the union holds `sourceMode` (plain data).
    let sm = unsafe { m.Anonymous.sourceMode };
    Some((sm.width, sm.height, sm.position))
}

fn hz(r: DISPLAYCONFIG_RATIONAL) -> f64 {
    if r.Denominator == 0 {
        0.0
    } else {
        f64::from(r.Numerator) / f64::from(r.Denominator)
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn from_wide(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

fn target_name(l: LUID, id: u32) -> Option<DISPLAYCONFIG_TARGET_DEVICE_NAME> {
    let mut n = DISPLAYCONFIG_TARGET_DEVICE_NAME::default();
    n.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME;
    n.header.size = size_of::<DISPLAYCONFIG_TARGET_DEVICE_NAME>() as u32;
    n.header.adapterId = l;
    n.header.id = id;
    // SAFETY: `header` is the first field of a correctly typed and sized
    // request packet (type + size set above), as the API requires.
    let r = unsafe { DisplayConfigGetDeviceInfo(&mut n.header) };
    (r == 0).then_some(n)
}

/// GDI device name (`\\.\DISPLAY1`) of an active source, for the
/// mode-list APIs.
fn source_gdi_name(l: LUID, source: u32) -> Option<Vec<u16>> {
    let mut n = DISPLAYCONFIG_SOURCE_DEVICE_NAME::default();
    n.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME;
    n.header.size = size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32;
    n.header.adapterId = l;
    n.header.id = source;
    // SAFETY: as in `target_name`.
    let r = unsafe { DisplayConfigGetDeviceInfo(&mut n.header) };
    if r != 0 {
        return None;
    }
    let end = n.viewGdiDeviceName.iter().position(|&c| c == 0)?;
    let mut v = n.viewGdiDeviceName[..end].to_vec();
    v.push(0);
    Some(v)
}

/// Switch a source to `width`x`height` at the refresh rate closest to `hz`
/// (within 1 Hz) from the driver's own mode list, without saving it
/// (`ChangeDisplaySettingsExW` flags 0 = dynamic, like our CCD calls without
/// SDC_SAVE_TO_DATABASE). CCD can't do this: a target mode needs the full
/// signal timing, which "2560x1440@240" doesn't give. Only size and
/// frequency are sent, so the position is left alone.
fn set_gdi_mode(dev: &[u16], width: u32, height: u32, hz: f64) -> Result<u32, String> {
    let want = hz.round() as i64;
    let mut best: Option<DEVMODEW> = None;
    for i in 0..4096u32 {
        let mut dm = DEVMODEW {
            dmSize: size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        // SAFETY: `dev` is a NUL-terminated device name; `dm` is a correctly
        // sized out-parameter (dmSize set) that lives across the call.
        if unsafe { EnumDisplaySettingsW(dev.as_ptr(), i, &mut dm) } == 0 {
            break;
        }
        if dm.dmPelsWidth != width || dm.dmPelsHeight != height {
            continue;
        }
        let d = (i64::from(dm.dmDisplayFrequency) - want).abs();
        if d <= 1 && best.is_none_or(|b| d < (i64::from(b.dmDisplayFrequency) - want).abs()) {
            best = Some(dm);
        }
    }
    let mut dm = best.ok_or_else(|| format!("no {width}x{height} mode near {want} Hz"))?;
    dm.dmFields = DM_PELSWIDTH | DM_PELSHEIGHT | DM_DISPLAYFREQUENCY;
    for flags in [CDS_TEST, 0] {
        // SAFETY: `dev` is NUL-terminated, `dm` a filled DEVMODEW from the
        // driver's list; null HWND and lParam are what the API expects here.
        let r = unsafe {
            ChangeDisplaySettingsExW(
                dev.as_ptr(),
                &dm,
                std::ptr::null_mut(),
                flags,
                std::ptr::null(),
            )
        };
        if r != DISP_CHANGE_SUCCESSFUL {
            return Err(format!(
                "ChangeDisplaySettingsExW{} returned {r}",
                if flags == CDS_TEST { " (test)" } else { "" }
            ));
        }
    }
    Ok(dm.dmDisplayFrequency)
}

/// After phase 1: displays that were just turned on come back in whatever
/// mode Windows picks (usually the monitor's 60 Hz preferred timing, seen
/// live 21/12/2026), not the one they had. Put back the remembered mode.
/// Failures are notes, not errors: the layout is still applied.
fn restore_modes(target: &Target, before: &State, now: &State) -> Vec<String> {
    let mut notes = vec![];
    for t in target.displays.iter().filter(|t| t.enabled) {
        let was_off = before.displays.iter().any(|d| d.key == t.key && !d.enabled);
        let (Some(want), true) = (t.remembered.as_ref(), was_off) else {
            continue;
        };
        let Some(d) = now.displays.iter().find(|d| d.key == t.key) else {
            continue;
        };
        let same = d.current_mode.as_ref().is_some_and(|m| {
            m.width == want.width
                && m.height == want.height
                && (m.refresh_hz - want.refresh_hz).abs() < 0.5
        });
        if same {
            continue;
        }
        let Some(o) = now.outs.iter().find(|o| o.key == t.key) else {
            continue;
        };
        let Some(source) = o.source else { continue };
        let luid = LUID {
            LowPart: o.adapter.0,
            HighPart: o.adapter.1,
        };
        let got = d
            .current_mode
            .as_ref()
            .map_or("?".into(), |m| m.to_string());
        match source_gdi_name(luid, source)
            .ok_or_else(|| "no GDI device name for its source".to_string())
            .and_then(|dev| set_gdi_mode(&dev, want.width, want.height, want.refresh_hz))
        {
            Ok(f) => notes.push(format!(
                "{}: Windows turned it on at {got}; restored the remembered {}x{} @ {f} Hz",
                t.connector, want.width, want.height
            )),
            Err(e) => notes.push(format!(
                "{}: couldn't restore the remembered {}x{} @ {:.0} Hz (left at {got}): {e}",
                t.connector, want.width, want.height, want.refresh_hz
            )),
        }
    }
    notes
}

fn preferred_mode(l: LUID, id: u32) -> Option<Mode> {
    let mut n = DISPLAYCONFIG_TARGET_PREFERRED_MODE::default();
    n.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_PREFERRED_MODE;
    n.header.size = size_of::<DISPLAYCONFIG_TARGET_PREFERRED_MODE>() as u32;
    n.header.adapterId = l;
    n.header.id = id;
    // SAFETY: as in `target_name`.
    let r = unsafe { DisplayConfigGetDeviceInfo(&mut n.header) };
    (r == 0 && n.width > 0).then(|| Mode {
        width: n.width,
        height: n.height,
        refresh_hz: hz(n.targetMode.targetVideoSignalInfo.vSyncFreq),
    })
}

/// The monitor's EDID as cached by Windows (readable by standard users).
fn read_edid(device_path: &str) -> Option<Vec<u8>> {
    let key = wide(&winplan::edid_registry_key(device_path)?);
    let value = wide("EDID");
    let mut buf = vec![0u8; 1024];
    let mut len = buf.len() as u32;
    // SAFETY: key/value are NUL-terminated UTF-16 buffers that outlive the
    // call; `buf` has `len` writable bytes and the API never writes more
    // (it returns ERROR_MORE_DATA instead).
    let r = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            key.as_ptr(),
            value.as_ptr(),
            RRF_RT_REG_BINARY,
            std::ptr::null_mut(),
            buf.as_mut_ptr().cast(),
            &mut len,
        )
    };
    (r == ERROR_SUCCESS).then(|| {
        buf.truncate(len as usize);
        buf
    })
}

struct State {
    raw: Raw,
    outs: Vec<Out>,
    displays: Vec<Display>,
}

fn read_state() -> Result<State, DisplayError> {
    let raw = query(QDC_ALL_PATHS)?;
    let mut outs: Vec<Out> = Vec::new();
    let mut luids: Vec<LUID> = Vec::new();
    let mut refresh: Vec<Option<f64>> = Vec::new();
    for p in &raw.paths {
        let t = &p.targetInfo;
        if t.targetAvailable == 0 {
            continue;
        }
        let ad = adapter(t.adapterId);
        let i = match outs
            .iter()
            .position(|o| o.adapter == ad && o.target == t.id)
        {
            Some(i) => i,
            None => {
                outs.push(Out {
                    key: String::new(),
                    connector: String::new(),
                    adapter: ad,
                    target: t.id,
                    source: None,
                    pos: None,
                    size: None,
                    sources: vec![],
                });
                luids.push(t.adapterId);
                refresh.push(None);
                outs.len() - 1
            }
        };
        if !outs[i].sources.contains(&p.sourceInfo.id) {
            outs[i].sources.push(p.sourceInfo.id);
        }
        if p.flags & DISPLAYCONFIG_PATH_ACTIVE != 0 {
            outs[i].source = Some(p.sourceInfo.id);
            if let Some((w, h, pos)) = raw.modes.get(source_idx(p) as usize).and_then(source_mode) {
                outs[i].size = Some((w, h));
                outs[i].pos = Some((pos.x, pos.y));
            }
            refresh[i] = Some(hz(t.refreshRate));
        }
    }
    let mut displays: Vec<Display> = Vec::with_capacity(outs.len());
    for (i, o) in outs.iter_mut().enumerate() {
        let name = target_name(luids[i], o.target);
        let (connector, builtin) = name
            .as_ref()
            .map(|n| winplan::connector_name(n.outputTechnology, n.connectorInstance))
            .unwrap_or_else(|| (format!("target-{}", o.target), false));
        let friendly = name
            .as_ref()
            .map(|n| from_wide(&n.monitorFriendlyDeviceName))
            .unwrap_or_default();
        let path = name
            .as_ref()
            .map(|n| from_wide(&n.monitorDevicePath))
            .unwrap_or_default();
        let id = read_edid(&path).and_then(|e| jankykvm_core::edid::parse(&e));
        let (vendor, model, serial) = match (id, name.as_ref()) {
            (Some(id), _) => (id.vendor, id.product, Some(id.serial)),
            // SAFETY: plain u32 view of the flags bitfield union.
            (None, Some(n)) if unsafe { n.flags.Anonymous.value } & 0x4 != 0 => (
                jankykvm_core::edid::pnp_id(n.edidManufactureId.swap_bytes()).unwrap_or_default(),
                format!("0x{:04x}", n.edidProductCodeId),
                None,
            ),
            _ => (String::new(), String::new(), None),
        };
        o.connector = connector.clone();
        let enabled = o.source.is_some();
        displays.push(Display {
            key: String::new(),
            connector,
            vendor,
            model,
            serial: serial.filter(|s| is_meaningful_serial(s)),
            name: friendly,
            builtin,
            enabled,
            primary: enabled && o.pos == Some((0, 0)),
            current_mode: match (o.size, refresh[i]) {
                (Some((w, h)), Some(r)) => Some(Mode {
                    width: w,
                    height: h,
                    refresh_hz: r,
                }),
                _ => None,
            },
            preferred_mode: preferred_mode(luids[i], o.target),
            position: o.pos,
            scale: None,
            mirrored_with: vec![],
        });
    }
    // Two GPUs can both have an "HDMI-1": make connector names unique.
    let conns: Vec<String> = displays.iter().map(|d| d.connector.clone()).collect();
    for (i, d) in displays.iter_mut().enumerate() {
        if conns.iter().filter(|c| **c == d.connector).count() > 1 {
            let gpu = luids
                .iter()
                .take(i + 1)
                .filter(|l| adapter(**l) != outs[i].adapter)
                .count();
            d.connector = format!("{}@gpu{gpu}", d.connector);
            outs[i].connector = d.connector.clone();
        }
    }
    assign_keys(&mut displays);
    for (o, d) in outs.iter_mut().zip(&displays) {
        o.key = d.key.clone();
    }
    for i in 0..displays.len() {
        let m: Vec<String> = (0..outs.len())
            .filter(|&j| {
                j != i
                    && outs[j].source.is_some()
                    && outs[j].source == outs[i].source
                    && outs[j].adapter == outs[i].adapter
            })
            .map(|j| displays[j].key.clone())
            .collect();
        displays[i].mirrored_with = m;
    }
    Ok(State {
        raw,
        outs,
        displays,
    })
}

/// Phase-1 config: one active path per assignment. Kept paths keep their
/// modes, with source positions moved by `offset` so some source sits at
/// (0, 0) (see [`winplan::phase1_offset`]); the rest get INVALID indexes so
/// Windows chooses (SDC_ALLOW_CHANGES).
fn build_topology(st: &State, plan: &[Assign], offset: (i32, i32)) -> Result<Raw, DisplayError> {
    let mut out = Raw {
        paths: vec![],
        modes: vec![],
    };
    let mut source_modes: Vec<((Adapter, u32), u32)> = vec![];
    for a in plan {
        let o = &st.outs[a.out];
        let matches = |p: &&DISPLAYCONFIG_PATH_INFO| {
            adapter(p.targetInfo.adapterId) == o.adapter
                && p.targetInfo.id == o.target
                && p.sourceInfo.id == a.source
        };
        let p = st
            .raw
            .paths
            .iter()
            .filter(matches)
            .max_by_key(|p| p.flags & DISPLAYCONFIG_PATH_ACTIVE)
            .ok_or_else(|| {
                DisplayError(format!("{}: no path to source {}", o.connector, a.source))
            })?;
        let mut np = *p;
        np.flags = DISPLAYCONFIG_PATH_ACTIVE;
        let kept = a.keep_mode && p.flags & DISPLAYCONFIG_PATH_ACTIVE != 0;
        let sm = st
            .raw
            .modes
            .get(source_idx(p) as usize)
            .filter(|m| m.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE);
        let tm = st
            .raw
            .modes
            .get(target_idx(p) as usize)
            .filter(|m| m.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_TARGET);
        match (kept, sm, tm) {
            (true, Some(sm), Some(tm)) => {
                let key = (o.adapter, a.source);
                let si = match source_modes.iter().find(|(k, _)| *k == key) {
                    Some((_, i)) => *i,
                    None => {
                        out.modes.push(*sm);
                        let i = out.modes.len() as u32 - 1;
                        source_modes.push((key, i));
                        i
                    }
                };
                out.modes.push(*tm);
                np.sourceInfo.Anonymous.modeInfoIdx = si;
                np.targetInfo.Anonymous.modeInfoIdx = out.modes.len() as u32 - 1;
            }
            _ => {
                np.sourceInfo.Anonymous.modeInfoIdx = DISPLAYCONFIG_PATH_MODE_IDX_INVALID;
                np.targetInfo.Anonymous.modeInfoIdx = DISPLAYCONFIG_PATH_MODE_IDX_INVALID;
            }
        }
        out.paths.push(np);
    }
    if offset != (0, 0) {
        for (_, i) in &source_modes {
            let m = &mut out.modes[*i as usize];
            if source_mode(m).is_none() {
                continue;
            }
            // SAFETY: `source_mode` returned Some, so the union holds sourceMode.
            let mut sm = unsafe { m.Anonymous.sourceMode };
            sm.position = POINTL {
                x: sm.position.x + offset.0,
                y: sm.position.y + offset.1,
            };
            m.Anonymous.sourceMode = sm;
        }
    }
    Ok(out)
}

/// Phase-2 config: the current active config with new source positions.
fn build_layout(active: &Raw, places: &[Place]) -> Raw {
    let mut out = active.clone();
    for m in &mut out.modes {
        let Some((w, h, _)) = source_mode(m) else {
            continue;
        };
        if let Some(p) = places
            .iter()
            .find(|p| p.adapter == adapter(m.adapterId) && p.source == m.id)
        {
            // SAFETY: `source_mode` returned Some, so the union holds sourceMode.
            let mut sm = unsafe { m.Anonymous.sourceMode };
            debug_assert_eq!((sm.width, sm.height), (w, h));
            sm.position = POINTL {
                x: p.pos.0,
                y: p.pos.1,
            };
            m.Anonymous.sourceMode = sm;
        }
    }
    out
}

fn describe_topology(st: &State, plan: &[Assign], offset: (i32, i32)) -> String {
    let parts: Vec<String> = plan
        .iter()
        .map(|a| {
            let o = &st.outs[a.out];
            format!(
                "{}←source {}{}",
                o.connector,
                a.source,
                if a.keep_mode {
                    " (keep mode)"
                } else {
                    " (Windows picks mode)"
                }
            )
        })
        .collect();
    let off: Vec<&str> = st
        .outs
        .iter()
        .enumerate()
        .filter(|(i, _)| !plan.iter().any(|a| a.out == *i))
        .map(|(_, o)| o.connector.as_str())
        .collect();
    format!(
        "SetDisplayConfig(active paths [{}]{}{}, SDC_APPLY|SDC_USE_SUPPLIED_DISPLAY_CONFIG|SDC_ALLOW_CHANGES)",
        parts.join(", "),
        if off.is_empty() {
            String::new()
        } else {
            format!("; off: {}", off.join(", "))
        },
        if offset == (0, 0) {
            String::new()
        } else {
            format!(
                "; kept displays shifted by ({},{}) so one sits at (0,0)",
                offset.0, offset.1
            )
        }
    )
}

fn describe_layout(st: &State, places: &[Place]) -> String {
    let parts: Vec<String> = places
        .iter()
        .map(|p| {
            let names: Vec<&str> = st
                .outs
                .iter()
                .filter(|o| o.adapter == p.adapter && o.source == Some(p.source))
                .map(|o| o.connector.as_str())
                .collect();
            format!("{}@{},{}", names.join("+"), p.pos.0, p.pos.1)
        })
        .collect();
    format!(
        "SetDisplayConfig(source positions [{}], SDC_APPLY|SDC_USE_SUPPLIED_DISPLAY_CONFIG)",
        parts.join(", ")
    )
}

/// Topology part of `Target::is_satisfied_by` (on/off and mirroring), ignoring
/// which display is primary.
fn topology_ok(target: &Target, ds: &[Display]) -> bool {
    target.displays.iter().all(|t| {
        ds.iter().find(|d| d.key == t.key).is_some_and(|d| {
            d.enabled == t.enabled
                && (!t.enabled
                    || match &t.mirror_of {
                        Some(src) => d.mirrored_with.contains(src),
                        None => true,
                    })
        })
    })
}

pub struct Ccd;

impl Ccd {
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

    fn rollback(&self, snap: &Raw, why: String) -> DisplayError {
        match set(
            snap,
            SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_ALLOW_CHANGES,
        ) {
            Ok(()) => DisplayError(format!("{why}; rolled back to the previous layout")),
            Err(e) => DisplayError(format!(
                "{why}; ROLLBACK FAILED too ({e}); see README 'screen went black'"
            )),
        }
    }
}

impl DisplayBackend for Ccd {
    fn name(&self) -> &'static str {
        "Windows CCD (SetDisplayConfig)"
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
        if target.is_satisfied_by(&st.displays) {
            report.noop = true;
            return Ok(report);
        }
        let plan = winplan::topology(&st.outs, target).map_err(DisplayError)?;
        let topo_needed = !winplan::topology_unchanged(&st.outs, &plan);
        let offset = winplan::phase1_offset(&st.outs, &plan, target);
        // Phase 2 can only be planned up front when the topology stays.
        let layout_now = if topo_needed {
            None
        } else {
            winplan::layout(&st.outs, target).map_err(DisplayError)?
        };
        let mut calls = vec![];
        if topo_needed {
            calls.push(describe_topology(&st, &plan, offset));
            calls.push("then: put back the remembered mode (size + refresh) of displays turned on, via ChangeDisplaySettingsExW (not saved)".into());
            calls.push("then: move the primary's source to (0,0), keeping the arrangement (or the remembered one)".into());
        } else if let Some(pl) = &layout_now {
            calls.push(describe_layout(&st, pl));
        }
        report.call = Some(calls.join("\n"));
        if mode == ApplyMode::DryRun {
            return Ok(report);
        }
        let first = if topo_needed {
            build_topology(&st, &plan, offset)?
        } else {
            build_layout(
                &query(QDC_ONLY_ACTIVE_PATHS)?,
                layout_now.as_deref().unwrap_or_default(),
            )
        };
        let flags = if topo_needed { SDC_ALLOW_CHANGES } else { 0 };
        if mode == ApplyMode::Verify {
            set(
                &first,
                SDC_VALIDATE | SDC_USE_SUPPLIED_DISPLAY_CONFIG | flags,
            )?;
            report.verified_by_backend = true;
            if topo_needed {
                report.notes.push("verify covered the topology change; the primary/position step is planned after it applies".into());
            }
            return Ok(report);
        }

        let snap = query(QDC_ONLY_ACTIVE_PATHS)?;
        if target.restore_icons {
            icons::save(&st.displays, &mut report.notes);
        }
        let waking = target
            .displays
            .iter()
            .any(|t| t.enabled && st.displays.iter().any(|d| d.key == t.key && !d.enabled));
        let timeout = if waking {
            CONFIRM_TIMEOUT_WAKE
        } else {
            CONFIRM_TIMEOUT
        };
        let sent = Instant::now();
        set(&first, SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG | flags)
            .map_err(|e| self.rollback(&snap, e.0))?;
        if topo_needed {
            if !self.wait(timeout, sent, &mut report.confirm_timeline, |ds| {
                topology_ok(target, ds)
            })? {
                return Err(self.rollback(
                    &snap,
                    "displays didn't reach the requested on/off/mirror state".into(),
                ));
            }
            let mut now = read_state()?;
            let mode_notes = restore_modes(target, &st, &now);
            if !mode_notes.is_empty() {
                report.notes.extend(mode_notes);
                // Let the mode change land before planning positions (sizes
                // may have changed).
                std::thread::sleep(Duration::from_millis(500));
                now = read_state()?;
            }
            if let Some(pl) =
                winplan::layout(&now.outs, target).map_err(|e| self.rollback(&snap, e))?
            {
                let second = build_layout(&query(QDC_ONLY_ACTIVE_PATHS)?, &pl);
                // Exact positions first; if Windows rejects them, let it adjust.
                set(&second, SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG)
                    .or_else(|_| {
                        set(
                            &second,
                            SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_ALLOW_CHANGES,
                        )
                    })
                    .map_err(|e| self.rollback(&snap, e.0))?;
                report.call = Some(format!(
                    "{}\n{}",
                    describe_topology(&st, &plan, offset),
                    describe_layout(&now, &pl)
                ));
            }
        }
        if !self.wait(timeout, sent, &mut report.confirm_timeline, |ds| {
            target.is_satisfied_by(ds)
        })? {
            return Err(self.rollback(&snap, "displays didn't reach the requested layout".into()));
        }
        report.applied = true;
        if target.restore_icons
            && let Ok(after) = read_state()
        {
            icons::restore(&after.displays, &mut report.notes);
        }
        Ok(report)
    }

    fn snapshot(&self) -> Result<Snapshot, DisplayError> {
        let displays = read_state()?.displays;
        Ok(Snapshot::new(displays, query(QDC_ONLY_ACTIVE_PATHS)?))
    }

    fn restore(&self, snap: &Snapshot) -> Result<RestoreReport, DisplayError> {
        let raw = snap
            .inner::<Raw>()
            .ok_or_else(|| DisplayError("snapshot is from another backend".into()))?;
        if layout_matches(&snap.displays, &read_state()?.displays) {
            return Ok(RestoreReport {
                noop: true,
                notes: vec![],
            });
        }
        set(
            raw,
            SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_ALLOW_CHANGES,
        )?;
        let start = Instant::now();
        let mut tl = vec![];
        let ok = self.wait(CONFIRM_TIMEOUT_WAKE, start, &mut tl, |ds| {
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
    query(QDC_ONLY_ACTIVE_PATHS)?;
    Ok(Box::new(Ccd))
}
