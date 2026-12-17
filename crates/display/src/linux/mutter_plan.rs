//! Turn a backend-neutral `Target` into a Mutter `ApplyMonitorsConfig` call.
//!
//! Pure. Encodes the rules Mutter 50.1 enforces (read from its source:
//! `meta-monitor-config-utils.c`, `meta-monitor-config-manager.c`, 16/12/2026):
//! * at least one logical monitor, exactly one primary;
//! * no overlaps; every logical monitor reachable from every other through
//!   shared edges (corners don't count);
//! * min x and min y must both be 0 (no offset), no negative positions;
//! * mirrored monitors (same logical monitor) must use the same resolution;
//! * logical layout mode: size = mode / scale and must be integral; physical
//!   mode: integer scales only; 90°/270° transforms swap width/height.

use std::fmt::Write as _;

use jankykvm_core::display::Display;
use jankykvm_core::profile::{Target, TargetDisplay};

use super::mutter::{RawLogical, RawMode, RawMonitor, RawState};
use crate::DisplayError;

const LAYOUT_LOGICAL: u32 = 1;

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum PropVal {
    B(bool),
    U(u32),
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct PlannedMonitor {
    pub connector: String,
    pub mode_id: String,
    pub props: Vec<(&'static str, PropVal)>,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct PlannedLogical {
    pub x: i32,
    pub y: i32,
    pub scale: f64,
    pub transform: u32,
    pub primary: bool,
    pub monitors: Vec<PlannedMonitor>,
    /// Layout-space size (after scale/rotation), for placement and display.
    pub w: i32,
    pub h: i32,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Plan {
    pub serial: u32,
    /// Sent only when Mutter reports it can change layout mode; then we pass the
    /// *current* mode so nothing changes. Omitting it means "Mutter's default".
    pub layout_mode: Option<u32>,
    pub logical: Vec<PlannedLogical>,
    pub notes: Vec<String>,
}

fn err(msg: impl Into<String>) -> DisplayError {
    DisplayError(msg.into())
}

/// Mode to use for a monitor on its own: current, else preferred, else first fixed-rate.
fn default_mode(m: &RawMonitor) -> Option<&RawMode> {
    m.modes
        .iter()
        .find(|x| x.current)
        .or_else(|| m.modes.iter().find(|x| x.preferred))
        .or_else(|| m.modes.iter().find(|x| !x.variable))
        .or_else(|| m.modes.first())
}

/// Best mode at a given resolution: current, preferred, then highest fixed refresh.
fn mode_at(m: &RawMonitor, w: i32, h: i32) -> Option<&RawMode> {
    let at = || {
        m.modes
            .iter()
            .filter(move |x| x.width == w && x.height == h)
    };
    at().find(|x| x.current)
        .or_else(|| at().find(|x| x.preferred))
        .or_else(|| {
            at().filter(|x| !x.variable)
                .max_by(|a, b| a.refresh.total_cmp(&b.refresh))
        })
        .or_else(|| at().max_by(|a, b| a.refresh.total_cmp(&b.refresh)))
}

fn supports(mode: &RawMode, scale: f64) -> bool {
    mode.supported_scales
        .iter()
        .any(|s| (s - scale).abs() < 1e-4)
}

/// Layout size for a mode at a scale, or `None` if Mutter would reject it
/// (fractional logical size / non-integer scale in physical mode).
fn layout_size(w: i32, h: i32, scale: f64, logical: bool) -> Option<(i32, i32)> {
    if logical {
        // Mutter computes this in f32; mirror that so rounding agrees.
        #[allow(clippy::cast_possible_truncation)]
        let (sw, sh) = (w as f32 / scale as f32, h as f32 / scale as f32);
        if sw.floor() != sw || sh.floor() != sh {
            return None;
        }
        #[allow(clippy::cast_possible_truncation)]
        Some((sw as i32, sh as i32))
    } else {
        if (scale - scale.round()).abs() > f64::EPSILON {
            return None;
        }
        Some((w, h))
    }
}

fn rotated(transform: u32) -> bool {
    transform % 2 == 1
}

fn props_of(m: &RawMonitor) -> Vec<(&'static str, PropVal)> {
    let mut p = Vec::new();
    if let Some(b) = m.underscanning {
        p.push(("underscanning", PropVal::B(b)));
    }
    if let Some(u) = m.color_mode {
        p.push(("color-mode", PropVal::U(u)));
    }
    if let Some(u) = m.rgb_range {
        p.push(("rgb-range", PropVal::U(u)));
    }
    p
}

/// One logical monitor to be: a head display plus any mirrors of it.
struct Group<'a> {
    head: &'a TargetDisplay,
    members: Vec<&'a RawMonitor>,
    primary: bool,
    existing: Option<&'a RawLogical>,
}

pub(crate) fn plan(
    state: &RawState,
    current: &[Display],
    target: &Target,
) -> Result<Plan, DisplayError> {
    let logical_layout = state.layout_mode.unwrap_or(LAYOUT_LOGICAL) == LAYOUT_LOGICAL;
    let mut notes = Vec::new();
    let mon = |conn: &str| {
        state
            .monitor(conn)
            .ok_or_else(|| err(format!("{conn} disappeared from Mutter's state")))
    };

    // 1. Groups.
    let mut groups: Vec<Group<'_>> = Vec::new();
    for t in target
        .displays
        .iter()
        .filter(|t| t.enabled && t.mirror_of.is_none())
    {
        let was_on = current.iter().any(|d| d.key == t.key && d.enabled);
        let mut members = vec![mon(&t.connector)?];
        let mut primary = t.primary;
        for m in target
            .displays
            .iter()
            .filter(|m| m.enabled && m.mirror_of.as_deref() == Some(t.key.as_str()))
        {
            members.push(mon(&m.connector)?);
            primary |= m.primary;
        }
        groups.push(Group {
            head: t,
            members,
            primary,
            existing: if was_on {
                state.logical_of(&t.connector)
            } else {
                None
            },
        });
    }
    if groups.is_empty() {
        return Err(err("refusing: plan has no enabled display"));
    }
    if groups.iter().filter(|g| g.primary).count() != 1 {
        return Err(err("internal: plan must have exactly one primary"));
    }

    // 2. Modes, scale, size per group.
    let mut out: Vec<PlannedLogical> = Vec::new();
    for g in &groups {
        let head = g.members[0];
        let head_mode = default_mode(head)
            .ok_or_else(|| err(format!("{} reports no modes", head.connector)))?;
        // A display being turned on: its remembered resolution, if every member
        // still supports it.
        let remembered = g
            .existing
            .is_none()
            .then_some(())
            .and(g.head.remembered.as_ref());
        let remembered_res = remembered.and_then(|r| {
            let (w, h) = (i32::try_from(r.width).ok()?, i32::try_from(r.height).ok()?);
            g.members
                .iter()
                .all(|m| mode_at(m, w, h).is_some())
                .then_some((w, h))
        });
        // Head's own resolution if every member (trivially, a lone head) has it.
        let (rw, rh) = if let Some(r) = remembered_res {
            r
        } else if g
            .members
            .iter()
            .all(|m| mode_at(m, head_mode.width, head_mode.height).is_some())
        {
            (head_mode.width, head_mode.height)
        } else {
            // Largest resolution every member supports.
            let mut common: Vec<(i32, i32)> = head
                .modes
                .iter()
                .map(|x| (x.width, x.height))
                .filter(|(w, h)| g.members.iter().all(|m| mode_at(m, *w, *h).is_some()))
                .collect();
            common.sort_by_key(|(w, h)| std::cmp::Reverse(i64::from(*w) * i64::from(*h)));
            let r = common.first().copied().ok_or_else(|| {
                err(format!(
                    "can't mirror {}: no resolution supported by all of {}",
                    g.head.key,
                    g.members
                        .iter()
                        .map(|m| m.connector.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                ))
            })?;
            notes.push(format!(
                "mirror group {}: using {}x{}, the largest resolution all members support",
                g.head.key, r.0, r.1
            ));
            r
        };
        let mut modes: Vec<&RawMode> = g
            .members
            .iter()
            .map(|m| mode_at(m, rw, rh).expect("resolution was checked for every member"))
            .collect();
        // Remembered refresh rate for the head, if that exact rate still exists.
        let remembered_mode = remembered_res
            .and(remembered)
            .and_then(|r| refresh_near(head, rw, rh, r.refresh_hz));
        if let Some(m) = remembered_mode {
            modes[0] = m;
        }
        if g.existing.is_none() && !head.modes.iter().any(|x| x.current) {
            notes.push(match (remembered, remembered_mode) {
                (_, Some(m)) => {
                    format!("{} turns on with its remembered mode {}", g.head.key, m.id)
                }
                (Some(r), None) => format!(
                    "{} turns on with mode {}; remembered {}x{}@{:.2} isn't available now",
                    g.head.key, modes[0].id, r.width, r.height, r.refresh_hz
                ),
                (None, None) => format!(
                    "{} turns on with mode {} (no remembered mode yet)",
                    g.head.key, modes[0].id
                ),
            });
        }

        let transform = g.existing.map_or(0, |l| l.transform);
        let candidates = g
            .existing
            .map(|l| l.scale)
            .into_iter()
            .chain(remembered.map(|r| r.scale))
            .chain([modes[0].preferred_scale, 1.0]);
        let mut chosen = None;
        for s in candidates {
            if modes.iter().all(|m| supports(m, s))
                && let Some((w, h)) = layout_size(rw, rh, s, logical_layout)
            {
                chosen = Some((s, w, h));
                break;
            }
        }
        let (scale, mut w, mut h) =
            chosen.ok_or_else(|| err(format!("no valid scale for {} at {rw}x{rh}", g.head.key)))?;
        if rotated(transform) {
            std::mem::swap(&mut w, &mut h);
        }
        out.push(PlannedLogical {
            x: 0,
            y: 0,
            scale,
            transform,
            primary: g.primary,
            monitors: g
                .members
                .iter()
                .zip(&modes)
                .map(|(m, md)| PlannedMonitor {
                    connector: m.connector.clone(),
                    mode_id: md.id.clone(),
                    props: props_of(m),
                })
                .collect(),
            w,
            h,
        });
    }

    // 3. Positions: existing ones stay. New ones go to their remembered spot
    //    (translated so the displays already on line up with how they were
    //    remembered); if that doesn't make a valid layout, they're appended to
    //    the right instead; if even that fails, everything is re-packed.
    let remembered_spots = remembered_positions(&groups);
    let mut used_remembered = false;
    if let Some(spots) = &remembered_spots {
        place(&mut out, &groups, Some(spots));
        normalize(&mut out);
        used_remembered = layout_ok(&out);
        if used_remembered && spots.iter().any(Option::is_some) {
            notes.push("turned-on displays placed at their remembered positions".into());
        }
    }
    if !used_remembered {
        place(&mut out, &groups, None);
        normalize(&mut out);
        if remembered_spots
            .as_ref()
            .is_some_and(|s| s.iter().any(Option::is_some))
        {
            notes.push(
                "remembered positions would overlap or leave a gap now; appended to the right instead"
                    .into(),
            );
        }
    }
    if !layout_ok(&out) {
        repack(&mut out);
        notes.push(
            "kept positions would leave a gap or overlap; displays re-packed left to right".into(),
        );
    }

    Ok(Plan {
        serial: state.serial,
        layout_mode: state
            .layout_mode
            .filter(|_| state.supports_changing_layout_mode),
        logical: out,
        notes,
    })
}

/// Mode at `w`x`h` whose refresh is within 0.5 Hz of `hz` (closest wins).
fn refresh_near(m: &RawMonitor, w: i32, h: i32, hz: f64) -> Option<&RawMode> {
    m.modes
        .iter()
        .filter(|x| x.width == w && x.height == h && (x.refresh - hz).abs() < 0.5)
        .min_by(|a, b| {
            // Prefer the fixed-rate mode over its +vrr twin at the same rate.
            (a.variable, (a.refresh - hz).abs())
                .partial_cmp(&(b.variable, (b.refresh - hz).abs()))
                .unwrap_or(std::cmp::Ordering::Equal)
        })
}

/// For each group not currently on: its remembered position translated into
/// today's coordinates. `None` overall if there's nothing to anchor on (some
/// display is on but none of those has a remembered spot).
fn remembered_positions(groups: &[Group<'_>]) -> Option<Vec<Option<(i32, i32)>>> {
    let anchored = groups
        .iter()
        .find_map(|g| Some((g.existing?, g.head.remembered.as_ref()?)));
    let (dx, dy) = match anchored {
        Some((e, r)) => (e.x - r.x, e.y - r.y),
        None if groups.iter().any(|g| g.existing.is_some()) => return None,
        None => (0, 0),
    };
    Some(
        groups
            .iter()
            .map(|g| match (g.existing, &g.head.remembered) {
                (None, Some(r)) => Some((r.x + dx, r.y + dy)),
                _ => None,
            })
            .collect(),
    )
}

/// Set positions: existing groups keep theirs, groups with a spot in `spots`
/// take it, the rest are appended right of the rightmost placed one.
fn place(
    out: &mut [PlannedLogical],
    groups: &[Group<'_>],
    spots: Option<&Vec<Option<(i32, i32)>>>,
) {
    let mut placed = vec![false; out.len()];
    for (i, g) in groups.iter().enumerate() {
        let spot = g
            .existing
            .map(|e| (e.x, e.y))
            .or_else(|| spots.and_then(|s| s[i]));
        if let Some((x, y)) = spot {
            out[i].x = x;
            out[i].y = y;
            placed[i] = true;
        }
    }
    for i in 0..out.len() {
        if placed[i] {
            continue;
        }
        let anchor = out
            .iter()
            .enumerate()
            .filter(|(j, _)| placed[*j])
            .map(|(_, l)| l)
            .max_by_key(|l| l.x + l.w)
            .map(|l| (l.x + l.w, l.y));
        let (x, y) = anchor.unwrap_or((0, 0));
        out[i].x = x;
        out[i].y = y;
        placed[i] = true;
    }
}

fn normalize(ls: &mut [PlannedLogical]) {
    let min_x = ls.iter().map(|l| l.x).min().unwrap_or(0);
    let min_y = ls.iter().map(|l| l.y).min().unwrap_or(0);
    for l in ls {
        l.x -= min_x;
        l.y -= min_y;
    }
}

fn overlaps(a: &PlannedLogical, b: &PlannedLogical) -> bool {
    a.x < b.x + b.w && b.x < a.x + a.w && a.y < b.y + b.h && b.y < a.y + a.h
}

/// Mutter's `mtk_rectangle_is_adjacent_to`: shared edge with positive overlap.
fn adjacent(a: &PlannedLogical, b: &PlannedLogical) -> bool {
    let (ax2, ay2, bx2, by2) = (a.x + a.w, a.y + a.h, b.x + b.w, b.y + b.h);
    ((a.x == bx2 || ax2 == b.x) && !(ay2 <= b.y || a.y >= by2))
        || ((a.y == by2 || ay2 == b.y) && !(ax2 <= b.x || a.x >= bx2))
}

pub(crate) fn layout_ok(ls: &[PlannedLogical]) -> bool {
    for (i, a) in ls.iter().enumerate() {
        if a.x < 0 || a.y < 0 || ls[i + 1..].iter().any(|b| overlaps(a, b)) {
            return false;
        }
    }
    // Connectivity: flood fill from the first.
    let mut seen = vec![false; ls.len()];
    let mut stack = vec![0];
    while let Some(i) = stack.pop() {
        if std::mem::replace(&mut seen[i], true) {
            continue;
        }
        for (j, b) in ls.iter().enumerate() {
            if !seen[j] && adjacent(&ls[i], b) {
                stack.push(j);
            }
        }
    }
    let min_x = ls.iter().map(|l| l.x).min();
    let min_y = ls.iter().map(|l| l.y).min();
    seen.iter().all(|s| *s) && min_x == Some(0) && min_y == Some(0)
}

/// Fallback: one row, top-aligned, in current left-to-right order. Newly enabled
/// displays were already placed right of everything, so they stay last.
fn repack(ls: &mut [PlannedLogical]) {
    let mut order: Vec<usize> = (0..ls.len()).collect();
    order.sort_by_key(|&i| (ls[i].x, ls[i].y, i));
    let mut x = 0;
    for i in order {
        ls[i].x = x;
        ls[i].y = 0;
        x += ls[i].w;
    }
}

/// Rebuild the layout captured in `snap` (positions, modes, scale, transform,
/// primary, mirror groups, per-monitor settings) as a plan against `now`'s serial.
/// Monitors that have since disappeared are dropped (noted); if that breaks the
/// layout rules, the rest are re-packed.
pub(crate) fn plan_restore(snap: &RawState, now: &RawState) -> Result<Plan, DisplayError> {
    let logical_layout = snap.layout_mode.unwrap_or(LAYOUT_LOGICAL) == LAYOUT_LOGICAL;
    let mut notes = Vec::new();
    let mut out = Vec::new();
    for l in &snap.logical {
        let mut monitors = Vec::new();
        let mut size = None;
        for c in &l.connectors {
            let (Some(old), Some(cur)) = (snap.monitor(c), now.monitor(c)) else {
                notes.push(format!("{c} is no longer connected; not restored"));
                continue;
            };
            let old_id = old.modes.iter().find(|m| m.current).map(|m| m.id.as_str());
            let mode = cur
                .modes
                .iter()
                .find(|m| Some(m.id.as_str()) == old_id)
                .or_else(|| default_mode(cur))
                .ok_or_else(|| err(format!("{c} reports no modes")))?;
            size.get_or_insert((mode.width, mode.height));
            monitors.push(PlannedMonitor {
                connector: c.clone(),
                mode_id: mode.id.clone(),
                props: props_of(old),
            });
        }
        let Some((mw, mh)) = size else { continue };
        let (mut w, mut h) = layout_size(mw, mh, l.scale, logical_layout)
            .ok_or_else(|| err(format!("previous scale {} is no longer valid", l.scale)))?;
        if rotated(l.transform) {
            std::mem::swap(&mut w, &mut h);
        }
        out.push(PlannedLogical {
            x: l.x,
            y: l.y,
            scale: l.scale,
            transform: l.transform,
            primary: l.primary,
            monitors,
            w,
            h,
        });
    }
    if out.is_empty() {
        return Err(err(
            "nothing to restore: none of the previous displays are connected",
        ));
    }
    if !out.iter().any(|l| l.primary) {
        out[0].primary = true;
        notes.push("previous primary is gone; first restored display becomes primary".into());
    }
    normalize(&mut out);
    if !layout_ok(&out) {
        repack(&mut out);
        notes.push("previous positions no longer fit; displays re-packed left to right".into());
    }
    Ok(Plan {
        serial: now.serial,
        layout_mode: snap
            .layout_mode
            .filter(|_| now.supports_changing_layout_mode),
        logical: out,
        notes,
    })
}

impl Plan {
    /// Human-readable rendering of the exact D-Bus call.
    pub(crate) fn render(&self, method: u32) -> String {
        let method_desc = match method {
            0 => "0 (verify: validate only, change nothing)",
            1 => "1 (temporary: no confirmation dialog, not saved to monitors.xml)",
            2 => "2 (persistent)",
            _ => "?",
        };
        let mut s = String::new();
        let _ = writeln!(s, "org.gnome.Mutter.DisplayConfig.ApplyMonitorsConfig(");
        let _ = writeln!(s, "  serial = {},", self.serial);
        let _ = writeln!(s, "  method = {method_desc},");
        let _ = writeln!(s, "  logical_monitors = [");
        for l in &self.logical {
            let _ = writeln!(
                s,
                "    (x={}, y={}, scale={}, transform={}, primary={},   # {}x{} in layout space",
                l.x, l.y, l.scale, l.transform, l.primary, l.w, l.h
            );
            let mons: Vec<String> = l
                .monitors
                .iter()
                .map(|m| {
                    let props: Vec<String> = m
                        .props
                        .iter()
                        .map(|(k, v)| match v {
                            PropVal::B(b) => format!("'{k}': <{b}>"),
                            PropVal::U(u) => format!("'{k}': <uint32 {u}>"),
                        })
                        .collect();
                    format!(
                        "('{}', '{}', {{{}}})",
                        m.connector,
                        m.mode_id,
                        props.join(", ")
                    )
                })
                .collect();
            let _ = writeln!(s, "       [{}]),", mons.join(", "));
        }
        let _ = writeln!(s, "  ],");
        match self.layout_mode {
            Some(m) => {
                let _ = writeln!(s, "  properties = {{'layout-mode': <uint32 {m}>}})");
            }
            None => {
                let _ = writeln!(s, "  properties = {{}})");
            }
        }
        s
    }
}

#[cfg(test)]
mod tests {
    use super::super::mutter::fixtures::*;
    use super::*;
    use jankykvm_core::config::{Config, Event};
    use jankykvm_core::profile::resolve;

    const PANEL: &str = "connector:eDP-1";
    const ASUS: &str = "edid:AUS:XG27AQDMG:FAKE00SERIAL";

    fn cfg(rules: &[(&str, &str, &str)]) -> Config {
        let mut s = String::from("[trigger]\nmatch = [{ vid = \"3554\", pid = \"f58a\" }]\n");
        for (k, c, d) in rules {
            s += &format!(
                "[[displays]]\nkey = \"{k}\"\non_connect = \"{c}\"\non_disconnect = \"{d}\"\n"
            );
        }
        Config::from_toml(&s).unwrap()
    }

    fn run(state: &RawState, c: &Config, ev: Event) -> Plan {
        let cur = state.to_displays();
        let t = resolve(c, ev, &cur).unwrap();
        plan(state, &cur, &t).unwrap()
    }

    fn conns(l: &PlannedLogical) -> Vec<&str> {
        l.monitors.iter().map(|m| m.connector.as_str()).collect()
    }

    /// Johnny's machine after on_disconnect: ASUS off, no current mode.
    fn asus_off() -> RawState {
        let mut s = this_host();
        s.logical.retain(|l| l.connectors[0] == "eDP-1");
        for m in &mut s.monitors {
            if m.connector == "HDMI-1" {
                m.modes.iter_mut().for_each(|x| x.current = false);
            }
        }
        s
    }

    fn placed(w: u32, h: u32, hz: f64, x: i32, y: i32) -> jankykvm_core::placement::Placement {
        jankykvm_core::placement::Placement {
            width: w,
            height: h,
            refresh_hz: hz,
            scale: 1.0,
            x,
            y,
        }
    }

    fn run_with(
        state: &RawState,
        c: &Config,
        ev: Event,
        mem: &[(&str, jankykvm_core::placement::Placement)],
    ) -> Plan {
        let cur = state.to_displays();
        let mut t = resolve(c, ev, &cur).unwrap();
        let mut store = jankykvm_core::placement::Placements::default();
        for (k, p) in mem {
            store.displays.insert((*k).into(), p.clone());
        }
        jankykvm_core::placement::attach(&mut t, &store);
        plan(state, &cur, &t).unwrap()
    }

    fn on_connect_cfg() -> Config {
        cfg(&[
            (PANEL, "enable", "enable_primary"),
            (ASUS, "enable_primary", "disable"),
        ])
    }

    #[test]
    fn no_memory_uses_preferred_60hz() {
        let p = run(&asus_off(), &on_connect_cfg(), Event::Connect);
        let asus = p.logical.iter().find(|l| conns(l) == ["HDMI-1"]).unwrap();
        assert_eq!(asus.monitors[0].mode_id, "2560x1440@59.951");
    }

    #[test]
    fn remembered_120hz_and_spot_come_back() {
        let p = run_with(
            &asus_off(),
            &on_connect_cfg(),
            Event::Connect,
            &[
                (PANEL, placed(1920, 1200, 60.003, 0, 0)),
                (ASUS, placed(2560, 1440, 119.998, 1920, 0)),
            ],
        );
        let asus = p.logical.iter().find(|l| conns(l) == ["HDMI-1"]).unwrap();
        assert_eq!(asus.monitors[0].mode_id, "2560x1440@119.998");
        assert_eq!((asus.x, asus.y), (1920, 0));
        assert!(p.notes.iter().any(|n| n.contains("remembered mode")));
    }

    #[test]
    fn remembered_left_side_is_translated() {
        // Remembered: ASUS on the left at 0,0, panel to its right at 2560,0.
        // Now the panel is at 0,0 → ASUS goes to -2560,0, then normalized.
        let p = run_with(
            &asus_off(),
            &on_connect_cfg(),
            Event::Connect,
            &[
                (PANEL, placed(1920, 1200, 60.003, 2560, 0)),
                (ASUS, placed(2560, 1440, 119.998, 0, 0)),
            ],
        );
        let asus = p.logical.iter().find(|l| conns(l) == ["HDMI-1"]).unwrap();
        let panel = p.logical.iter().find(|l| conns(l) == ["eDP-1"]).unwrap();
        assert_eq!((asus.x, panel.x), (0, 2560));
    }

    #[test]
    fn bad_remembered_spot_falls_back_to_append() {
        // Remembered ASUS overlapping the panel: must not be used.
        let p = run_with(
            &asus_off(),
            &on_connect_cfg(),
            Event::Connect,
            &[
                (PANEL, placed(1920, 1200, 60.003, 0, 0)),
                (ASUS, placed(2560, 1440, 119.998, 100, 0)),
            ],
        );
        let asus = p.logical.iter().find(|l| conns(l) == ["HDMI-1"]).unwrap();
        assert_eq!((asus.x, asus.y), (1920, 0));
        assert_eq!(
            asus.monitors[0].mode_id, "2560x1440@119.998",
            "mode still remembered"
        );
        assert!(p.notes.iter().any(|n| n.contains("appended to the right")));
    }

    #[test]
    fn remembered_mode_that_no_longer_exists_is_ignored() {
        let p = run_with(
            &asus_off(),
            &on_connect_cfg(),
            Event::Connect,
            &[(ASUS, placed(3840, 2160, 144.0, 1920, 0))],
        );
        let asus = p.logical.iter().find(|l| conns(l) == ["HDMI-1"]).unwrap();
        assert_eq!(asus.monitors[0].mode_id, "2560x1440@59.951");
        assert!(p.notes.iter().any(|n| n.contains("isn't available now")));
    }

    #[test]
    fn disconnect_profile_panel_only() {
        let c = cfg(&[
            (PANEL, "enable", "enable_primary"),
            (ASUS, "enable_primary", "disable"),
        ]);
        let p = run(&this_host(), &c, Event::Disconnect);
        assert_eq!(p.logical.len(), 1);
        let l = &p.logical[0];
        assert_eq!(conns(l), ["eDP-1"]);
        assert!(l.primary);
        assert_eq!((l.x, l.y), (0, 0));
        assert_eq!(
            l.monitors[0].mode_id, "1920x1200@60.003",
            "keeps current fixed-rate mode, not +vrr"
        );
        assert_eq!(p.serial, 8);
        assert_eq!(p.layout_mode, Some(1));
        assert!(layout_ok(&p.logical));
    }

    #[test]
    fn external_only_is_normalised_to_origin() {
        let c = cfg(&[
            (PANEL, "disable", "enable"),
            (ASUS, "enable_primary", "enable"),
        ]);
        let p = run(&this_host(), &c, Event::Connect);
        assert_eq!(p.logical.len(), 1);
        assert_eq!(
            (p.logical[0].x, p.logical[0].y),
            (0, 0),
            "was at x=1920; Mutter rejects offsets"
        );
        assert_eq!(p.logical[0].monitors[0].mode_id, "2560x1440@119.998");
    }

    #[test]
    fn newly_enabled_goes_right_with_preferred_mode() {
        let mut s = this_host();
        s.logical = vec![logical(0, 0, true, &["eDP-1"])];
        for m in &mut s.monitors[1].modes {
            m.current = false; // a disabled monitor has no current mode
        }
        let c = cfg(&[
            (PANEL, "enable", "enable"),
            (ASUS, "enable_primary", "disable"),
        ]);
        let p = run(&s, &c, Event::Connect);
        assert_eq!(p.logical.len(), 2);
        let asus = p.logical.iter().find(|l| conns(l) == ["HDMI-1"]).unwrap();
        assert_eq!((asus.x, asus.y), (1920, 0));
        assert!(asus.primary);
        assert_eq!(asus.monitors[0].mode_id, "2560x1440@59.951");
        assert!(p.notes.iter().any(|n| n.contains("no remembered mode")));
        assert!(layout_ok(&p.logical));
    }

    #[test]
    fn vertical_arrangement_is_kept() {
        let mut s = this_host();
        s.logical = vec![
            logical(0, 0, true, &["HDMI-1"]),
            logical(320, 1440, false, &["eDP-1"]),
        ];
        let c = cfg(&[
            (PANEL, "enable", "enable"),
            (ASUS, "enable_primary", "enable"),
        ]);
        // Already satisfied → the backend wouldn't call; plan anyway to check positions.
        let cur = s.to_displays();
        let t = resolve(&c, Event::Connect, &cur).unwrap();
        assert!(t.is_satisfied_by(&cur));
        let p = plan(&s, &cur, &t).unwrap();
        let edp = p.logical.iter().find(|l| conns(l) == ["eDP-1"]).unwrap();
        assert_eq!((edp.x, edp.y), (320, 1440));
        assert!(p.notes.is_empty());
    }

    #[test]
    fn gap_after_disabling_middle_monitor_is_repacked() {
        let mut s = this_host();
        let m = s.monitors[1].modes.clone();
        s.monitors
            .push(mon("DP-1", "DEL", "U2720Q", "XYZ", false, m));
        s.logical = vec![
            logical(0, 0, false, &["eDP-1"]),
            logical(1920, 0, true, &["HDMI-1"]),
            logical(4480, 0, false, &["DP-1"]),
        ];
        let c = cfg(&[(ASUS, "disable", "enable")]);
        let p = run(&s, &c, Event::Connect);
        assert_eq!(p.logical.len(), 2);
        assert!(layout_ok(&p.logical));
        let dp = p.logical.iter().find(|l| conns(l) == ["DP-1"]).unwrap();
        assert_eq!(dp.x, 1920);
        assert!(p.notes.iter().any(|n| n.contains("re-packed")));
        // HDMI was primary and went off → resolve picks the built-in.
        assert!(
            p.logical
                .iter()
                .find(|l| conns(l) == ["eDP-1"])
                .unwrap()
                .primary
        );
    }

    #[test]
    fn mirror_uses_largest_common_resolution() {
        let c = cfg(&[
            (PANEL, &format!("mirror:{ASUS}"), "enable"),
            (ASUS, "enable_primary", "enable"),
        ]);
        let p = run(&this_host(), &c, Event::Connect);
        assert_eq!(p.logical.len(), 1);
        let l = &p.logical[0];
        assert_eq!(conns(l), ["HDMI-1", "eDP-1"]);
        assert!(l.primary);
        assert_eq!(l.monitors[0].mode_id, "1280x720@60.000");
        assert_eq!(
            l.monitors[1].mode_id, "1280x720@60.003+vrr",
            "only mode at that size on the panel"
        );
        assert_eq!((l.w, l.h), (1280, 720));
        assert!(p.notes.iter().any(|n| n.contains("largest resolution")));
    }

    #[test]
    fn mirror_without_common_resolution_is_an_error() {
        let mut s = this_host();
        s.monitors[0].modes.retain(|m| m.width == 1920);
        let c = cfg(&[
            (PANEL, &format!("mirror:{ASUS}"), "enable"),
            (ASUS, "enable_primary", "enable"),
        ]);
        let cur = s.to_displays();
        let t = resolve(&c, Event::Connect, &cur).unwrap();
        let e = plan(&s, &cur, &t).unwrap_err();
        assert!(e.0.contains("no resolution supported by all"), "{e}");
    }

    #[test]
    fn fractional_scale_falls_back() {
        let mut s = this_host();
        s.logical[1].scale = 1.5; // eDP at 1.5: 1920/1.5 = 1280 ok
        s.logical[0].x = 1280;
        let c = cfg(&[(ASUS, "disable", "enable")]);
        let p = run(&s, &c, Event::Connect);
        assert_eq!(p.logical[0].scale, 1.5);
        assert_eq!((p.logical[0].w, p.logical[0].h), (1280, 800));

        // 1280x720 at 1.5 → 853.33 wide: not allowed, falls back to 1.0.
        assert_eq!(layout_size(1280, 720, 1.5, true), None);
        // In f32 (as Mutter computes it) 1920/1.3333334 is exactly 1440, which is
        // why Mutter offers 1.333 for this panel. An f64 check would wrongly reject it.
        assert_eq!(
            layout_size(1920, 1200, 1.333_333_373_069_763_2, true),
            Some((1440, 900))
        );
        assert_eq!(layout_size(2560, 1440, 1.25, true), Some((2048, 1152)));
        assert_eq!(layout_size(2560, 1440, 2.0, false), Some((2560, 1440)));
        assert_eq!(layout_size(2560, 1440, 1.5, false), None);
    }

    #[test]
    fn rotation_swaps_layout_size() {
        let mut s = this_host();
        s.logical[0].transform = 1; // HDMI rotated 90°
        let c = cfg(&[(PANEL, "disable", "enable")]);
        let p = run(&s, &c, Event::Connect);
        assert_eq!((p.logical[0].w, p.logical[0].h), (1440, 2560));
        assert_eq!(p.logical[0].transform, 1);
    }

    #[test]
    fn monitor_settings_are_passed_through() {
        let c = cfg(&[(ASUS, "disable", "enable")]);
        let p = run(&this_host(), &c, Event::Connect);
        assert_eq!(
            p.logical[0].monitors[0].props,
            vec![
                ("underscanning", PropVal::B(false)),
                ("color-mode", PropVal::U(0)),
                ("rgb-range", PropVal::U(1)),
            ]
        );
        let r = p.render(1);
        assert!(
            r.contains("('eDP-1', '1920x1200@60.003', {'underscanning': <false>"),
            "{r}"
        );
        assert!(r.contains("method = 1 (temporary"));
    }

    #[test]
    fn restore_rebuilds_previous_layout_exactly() {
        // Snapshot: vertical layout, ASUS 120 Hz primary on top, panel below.
        let mut snap = this_host();
        snap.logical = vec![
            logical(0, 0, true, &["HDMI-1"]),
            logical(320, 1440, false, &["eDP-1"]),
        ];
        // Now: panel only, newer serial.
        let mut now = this_host();
        now.serial = 9;
        now.logical = vec![logical(0, 0, true, &["eDP-1"])];
        for m in &mut now.monitors[1].modes {
            m.current = false;
        }
        let p = plan_restore(&snap, &now).unwrap();
        assert_eq!(
            p.serial, 9,
            "must use the current serial or Mutter rejects it as stale"
        );
        assert!(p.notes.is_empty(), "{:?}", p.notes);
        let asus = p.logical.iter().find(|l| conns(l) == ["HDMI-1"]).unwrap();
        assert_eq!((asus.x, asus.y, asus.primary), (0, 0, true));
        assert_eq!(
            asus.monitors[0].mode_id, "2560x1440@119.998",
            "remembered 120 Hz, not preferred 60"
        );
        let edp = p.logical.iter().find(|l| conns(l) == ["eDP-1"]).unwrap();
        assert_eq!((edp.x, edp.y, edp.primary), (320, 1440, false));
        assert!(layout_ok(&p.logical));
    }

    #[test]
    fn restore_keeps_mirror_groups() {
        let mut snap = this_host();
        snap.logical = vec![logical(0, 0, true, &["HDMI-1", "eDP-1"])];
        snap.monitors[1]
            .modes
            .iter_mut()
            .for_each(|m| m.current = m.id == "1280x720@60.000");
        snap.monitors[0]
            .modes
            .iter_mut()
            .for_each(|m| m.current = m.id == "1280x720@60.003+vrr");
        let p = plan_restore(&snap, &this_host()).unwrap();
        assert_eq!(p.logical.len(), 1);
        assert_eq!(conns(&p.logical[0]), ["HDMI-1", "eDP-1"]);
        assert_eq!(p.logical[0].monitors[0].mode_id, "1280x720@60.000");
    }

    #[test]
    fn restore_with_unplugged_monitor_drops_it_and_repacks() {
        // Snapshot had ASUS (primary) left of the panel; ASUS is gone now.
        let snap = {
            let mut s = this_host();
            s.logical = vec![
                logical(0, 0, true, &["HDMI-1"]),
                logical(2560, 0, false, &["eDP-1"]),
            ];
            s
        };
        let mut now = this_host();
        now.monitors.retain(|m| m.connector == "eDP-1");
        now.logical = vec![logical(0, 0, true, &["eDP-1"])];
        let p = plan_restore(&snap, &now).unwrap();
        assert_eq!(p.logical.len(), 1);
        assert_eq!((p.logical[0].x, p.logical[0].y), (0, 0), "offset removed");
        assert!(p.logical[0].primary);
        assert!(p.notes.iter().any(|n| n.contains("no longer connected")));
        assert!(p.notes.iter().any(|n| n.contains("primary is gone")));
    }

    #[test]
    fn adjacency_matches_mutter() {
        let r = |x, y, w, h| PlannedLogical {
            x,
            y,
            w,
            h,
            scale: 1.0,
            transform: 0,
            primary: false,
            monitors: vec![],
        };
        assert!(adjacent(&r(0, 0, 10, 10), &r(10, 5, 10, 10)));
        assert!(
            !adjacent(&r(0, 0, 10, 10), &r(10, 10, 10, 10)),
            "corner only"
        );
        assert!(adjacent(&r(0, 0, 10, 10), &r(3, 10, 2, 2)));
        assert!(!layout_ok(&[r(0, 0, 10, 10), r(5, 0, 10, 10)]), "overlap");
        assert!(!layout_ok(&[r(5, 0, 10, 10)]), "offset");
    }
}
