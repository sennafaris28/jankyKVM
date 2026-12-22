//! Pure planning for the Windows CCD backend (also reused by macOS for the
//! primary/position step). No FFI, so it's unit-tested on Linux too.
//!
//! Windows model: each *target* (a monitor on a GPU connector) is driven by a
//! *source* (a desktop surface) of the same adapter. A target is on when an
//! active path links it to a source; two targets on one source = clone
//! (mirror). The primary display is the one whose source sits at (0, 0).
//!
//! Apply is two phases, each confirmed by re-reading:
//! 1. **topology** ([`topology`]): which targets are on and which source each
//!    uses. Paths whose (target, source) pair and clone group are unchanged
//!    keep their modes; new ones get `DISPLAYCONFIG_PATH_MODE_IDX_INVALID`, so
//!    Windows picks the mode itself (from its own per-monitor database: this is
//!    how a 120 Hz choice survives being switched off and on).
//! 2. **layout** ([`layout`]): source positions so the primary is at (0, 0).
//!    Remembered placements are used when they form a valid arrangement;
//!    otherwise the arrangement Windows produced in phase 1 is translated.

use jankykvm_core::profile::Target;

pub type Adapter = (u32, i32);

/// One connected target as read from `QueryDisplayConfig(QDC_ALL_PATHS)`.
#[derive(Debug, Clone, PartialEq)]
pub struct Out {
    pub key: String,
    pub connector: String,
    pub adapter: Adapter,
    pub target: u32,
    /// Active source id, if on.
    pub source: Option<u32>,
    /// Source position and size, if on.
    pub pos: Option<(i32, i32)>,
    pub size: Option<(u32, u32)>,
    /// Sources this target can be driven by (paths listed by QDC_ALL_PATHS).
    pub sources: Vec<u32>,
}

/// One active path in the plan.
#[derive(Debug, Clone, PartialEq)]
pub struct Assign {
    /// Index into the `outs` slice.
    pub out: usize,
    pub source: u32,
    /// (target, source) and its clone group are unchanged: keep current modes.
    pub keep_mode: bool,
}

fn group_of(outs: &[Out], adapter: Adapter, source: u32) -> Vec<usize> {
    let mut v: Vec<usize> = outs
        .iter()
        .enumerate()
        .filter(|(_, o)| o.adapter == adapter && o.source == Some(source))
        .map(|(i, _)| i)
        .collect();
    v.sort_unstable();
    v
}

/// Phase 1. Displays missing from `target` keep their current state.
pub fn topology(outs: &[Out], target: &Target) -> Result<Vec<Assign>, String> {
    let find = |key: &str| outs.iter().position(|o| o.key == key);
    let mut plan: Vec<(usize, Option<u32>)> = Vec::new(); // (out, source) for standalone outs
    let mut mirrors: Vec<(usize, String)> = Vec::new();
    for (i, o) in outs.iter().enumerate() {
        match target.displays.iter().find(|t| t.key == o.key) {
            None if o.source.is_some() => plan.push((i, None)),
            None => {}
            Some(t) if !t.enabled => {}
            Some(t) => match &t.mirror_of {
                Some(src) => mirrors.push((i, src.clone())),
                None => plan.push((i, None)),
            },
        }
    }
    let mut used: Vec<(Adapter, u32)> = Vec::new();
    // Pass 1: standalone outputs keep their current source when it's free.
    for (i, s) in plan.iter_mut() {
        let o = &outs[*i];
        if let Some(cur) = o.source
            && !used.contains(&(o.adapter, cur))
        {
            *s = Some(cur);
            used.push((o.adapter, cur));
        }
    }
    // Pass 2: the rest take the lowest free source they can use.
    for (i, s) in plan.iter_mut() {
        if s.is_some() {
            continue;
        }
        let o = &outs[*i];
        let mut cands = o.sources.clone();
        cands.sort_unstable();
        let pick = cands
            .into_iter()
            .find(|c| !used.contains(&(o.adapter, *c)))
            .ok_or_else(|| {
                format!(
                    "{}: no free display source on its graphics adapter",
                    o.connector
                )
            })?;
        *s = Some(pick);
        used.push((o.adapter, pick));
    }
    let mut out: Vec<(usize, u32)> = plan
        .into_iter()
        .map(|(i, s)| (i, s.expect("assigned above")))
        .collect();
    for (i, src_key) in mirrors {
        let o = &outs[i];
        let si = find(&src_key)
            .ok_or_else(|| format!("{}: mirror source {src_key} isn't connected", o.connector))?;
        let (_, source) = *out.iter().find(|(j, _)| *j == si).ok_or_else(|| {
            format!(
                "{}: mirror source {} isn't on",
                o.connector, outs[si].connector
            )
        })?;
        if outs[si].adapter != o.adapter || !o.sources.contains(&source) {
            return Err(format!(
                "{} can't mirror {}: Windows can only clone displays on the same graphics adapter",
                o.connector, outs[si].connector
            ));
        }
        out.push((i, source));
    }
    if out.is_empty() {
        return Err("the plan would leave no display on".into());
    }
    out.sort_unstable();
    // keep_mode: same (target, source) as now, and the same clone group.
    let planned_group = |adapter: Adapter, source: u32| -> Vec<usize> {
        out.iter()
            .filter(|(j, s)| outs[*j].adapter == adapter && *s == source)
            .map(|(j, _)| *j)
            .collect()
    };
    Ok(out
        .iter()
        .map(|&(i, source)| {
            let o = &outs[i];
            Assign {
                out: i,
                source,
                keep_mode: o.source == Some(source)
                    && group_of(outs, o.adapter, source) == planned_group(o.adapter, source),
            }
        })
        .collect())
}

/// Same set of (target, source) links as now: phase 1 has nothing to send.
pub fn topology_unchanged(outs: &[Out], plan: &[Assign]) -> bool {
    let now: Vec<(usize, u32)> = outs
        .iter()
        .enumerate()
        .filter_map(|(i, o)| o.source.map(|s| (i, s)))
        .collect();
    let planned: Vec<(usize, u32)> = plan.iter().map(|a| (a.out, a.source)).collect();
    now == planned
}

/// Phase 1 sends kept paths with their *current* source positions, and
/// Windows rejects a supplied config with no source at (0, 0)
/// (`ERROR_INVALID_PARAMETER`, error 87): the source at the origin is the
/// primary. That happens whenever the display being turned off *is* the
/// current primary (seen live 18/12/2026: primary DP-0 at 0,0 off, DP-8 kept
/// at 2560,60). Returns the offset to add to every kept source position: the
/// planned primary's source lands on the origin if it's kept; otherwise the
/// top-left kept source does, unless one is already there. The relative
/// arrangement is unchanged; phase 2 still places everything properly.
pub fn phase1_offset(outs: &[Out], plan: &[Assign], target: &Target) -> (i32, i32) {
    let kept: Vec<(&Assign, (i32, i32))> = plan
        .iter()
        .filter(|a| a.keep_mode && outs[a.out].source == Some(a.source))
        .filter_map(|a| outs[a.out].pos.map(|p| (a, p)))
        .collect();
    let is_primary = |a: &Assign| {
        target
            .displays
            .iter()
            .any(|t| t.primary && t.key == outs[a.out].key)
    };
    let neg = |(x, y): (i32, i32)| (-x, -y);
    if let Some((_, p)) = kept.iter().find(|(a, _)| is_primary(a)) {
        return neg(*p);
    }
    if kept.is_empty() || kept.iter().any(|(_, p)| *p == (0, 0)) {
        return (0, 0);
    }
    kept.iter()
        .map(|(_, p)| *p)
        .min_by_key(|&(x, y)| (x, y))
        .map_or((0, 0), neg)
}

type Rect = (i32, i32, i32, i32); // x, y, w, h

fn overlap(a: Rect, b: Rect) -> bool {
    a.0 < b.0 + b.2 && b.0 < a.0 + a.2 && a.1 < b.1 + b.3 && b.1 < a.1 + a.3
}

fn touch(a: Rect, b: Rect) -> bool {
    let xs = a.0 < b.0 + b.2 && b.0 < a.0 + a.2; // x ranges overlap
    let ys = a.1 < b.1 + b.3 && b.1 < a.1 + a.3;
    (ys && (a.0 + a.2 == b.0 || b.0 + b.2 == a.0)) || (xs && (a.1 + a.3 == b.1 || b.1 + b.3 == a.1))
}

/// No overlaps and every rectangle connected to the rest by shared edges.
pub fn valid_arrangement(r: &[Rect]) -> bool {
    for i in 0..r.len() {
        for j in i + 1..r.len() {
            if overlap(r[i], r[j]) {
                return false;
            }
        }
    }
    let mut seen = vec![false; r.len()];
    let mut stack = vec![0];
    while let Some(i) = stack.pop() {
        if r.is_empty() || seen[i] {
            continue;
        }
        seen[i] = true;
        stack.extend((0..r.len()).filter(|&j| !seen[j] && touch(r[i], r[j])));
    }
    seen.iter().all(|s| *s)
}

/// One source (desktop surface) to place: (adapter, source) and its new position.
#[derive(Debug, Clone, PartialEq)]
pub struct Place {
    pub adapter: Adapter,
    pub source: u32,
    pub pos: (i32, i32),
}

/// Phase 2: positions for every active source (outs re-read after phase 1).
/// `None` when the current positions already satisfy the target.
pub fn layout(outs: &[Out], target: &Target) -> Result<Option<Vec<Place>>, String> {
    // Distinct active sources, in a stable order.
    let mut groups: Vec<(Adapter, u32, Vec<usize>)> = Vec::new();
    for (i, o) in outs.iter().enumerate() {
        let Some(s) = o.source else { continue };
        match groups.iter_mut().find(|g| g.0 == o.adapter && g.1 == s) {
            Some(g) => g.2.push(i),
            None => groups.push((o.adapter, s, vec![i])),
        }
    }
    if groups.is_empty() {
        return Err("no display is on".into());
    }
    let rect = |g: &(Adapter, u32, Vec<usize>), pos: (i32, i32)| -> Result<Rect, String> {
        let o = &outs[g.2[0]];
        let (w, h) = o
            .size
            .ok_or_else(|| format!("{}: no mode after enabling", o.connector))?;
        Ok((pos.0, pos.1, w as i32, h as i32))
    };
    let wants_primary = |g: &(Adapter, u32, Vec<usize>)| {
        g.2.iter().any(|&i| {
            target
                .displays
                .iter()
                .any(|t| t.key == outs[i].key && t.enabled && t.primary)
        })
    };
    let current = |g: &(Adapter, u32, Vec<usize>)| outs[g.2[0]].pos.unwrap_or((0, 0));
    let primary = groups
        .iter()
        .position(wants_primary)
        .or_else(|| groups.iter().position(|g| current(g) == (0, 0)))
        .unwrap_or(0);

    // Remembered placements, if every source has one and they fit together.
    let remembered: Option<Vec<(i32, i32)>> = groups
        .iter()
        .map(|g| {
            g.2.iter().find_map(|&i| {
                target
                    .displays
                    .iter()
                    .find(|t| t.key == outs[i].key)
                    .and_then(|t| t.remembered.as_ref())
                    .map(|p| (p.x, p.y))
            })
        })
        .collect();
    let translate = |ps: &[(i32, i32)]| -> Vec<(i32, i32)> {
        let (ox, oy) = ps[primary];
        ps.iter().map(|(x, y)| (x - ox, y - oy)).collect()
    };
    let candidate = |ps: Vec<(i32, i32)>| -> Result<Option<Vec<(i32, i32)>>, String> {
        let rects: Vec<Rect> = groups
            .iter()
            .zip(&ps)
            .map(|(g, p)| rect(g, *p))
            .collect::<Result<_, _>>()?;
        Ok(valid_arrangement(&rects).then_some(ps))
    };
    let mut chosen = None;
    if groups.len() > 1
        && let Some(r) = remembered
    {
        chosen = candidate(translate(&r))?;
    }
    if chosen.is_none() {
        let now: Vec<(i32, i32)> = groups.iter().map(current).collect();
        chosen = Some(translate(&now));
    }
    let chosen = chosen.expect("set above");
    if groups.iter().zip(&chosen).all(|(g, p)| current(g) == *p) {
        return Ok(None);
    }
    Ok(Some(
        groups
            .iter()
            .zip(chosen)
            .map(|(g, pos)| Place {
                adapter: g.0,
                source: g.1,
                pos,
            })
            .collect(),
    ))
}

/// `\\?\DISPLAY#AUS27AF#5&2a1b&0&UID4352#{e6f07b5f-…}` →
/// `SYSTEM\CurrentControlSet\Enum\DISPLAY\AUS27AF\5&2a1b&0&UID4352\Device Parameters`
/// (where Windows caches the monitor's EDID). Only plain `DISPLAY` device
/// paths with safe characters are accepted; anything else → `None`.
pub fn edid_registry_key(device_path: &str) -> Option<String> {
    let rest = device_path.strip_prefix(r"\\?\")?;
    let mut parts = rest.split('#');
    let (class, model, instance) = (parts.next()?, parts.next()?, parts.next()?);
    let ok = |s: &str| {
        !s.is_empty()
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '&' | '_' | '-'))
    };
    if !class.eq_ignore_ascii_case("DISPLAY") || !ok(model) || !ok(instance) {
        return None;
    }
    Some(format!(
        r"SYSTEM\CurrentControlSet\Enum\DISPLAY\{model}\{instance}\Device Parameters"
    ))
}

/// Linux-style connector name from `DISPLAYCONFIG_VIDEO_OUTPUT_TECHNOLOGY`
/// + connector instance, e.g. `HDMI-1`, `DP-2`, `eDP-1`. (bool = built-in)
pub fn connector_name(tech: i32, instance: u32) -> (String, bool) {
    let (name, builtin) = match tech {
        0 => ("VGA", false),
        4 => ("DVI", false),
        5 => ("HDMI", false),
        6 => ("LVDS", true),
        10 => ("DP", false),
        11 => ("eDP", true),
        12 => ("UDI", false),
        13 => ("UDI-embedded", true),
        15 => ("Miracast", false),
        16 => ("IndirectWired", false),
        17 => ("Virtual", false),
        18 => ("DP-USB", false),
        i32::MIN => ("Internal", true), // DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INTERNAL
        _ => ("Other", false),
    };
    (format!("{name}-{instance}"), builtin)
}

#[cfg(test)]
mod tests {
    use super::*;
    use jankykvm_core::config::{Action, Event};
    use jankykvm_core::placement::Placement;
    use jankykvm_core::profile::TargetDisplay;

    const A: Adapter = (1, 0);

    fn out(key: &str, target: u32, source: Option<u32>, pos: (i32, i32)) -> Out {
        Out {
            key: key.into(),
            connector: key.to_uppercase(),
            adapter: A,
            target,
            source,
            pos: source.map(|_| pos),
            size: source.map(|_| (1920, 1080)),
            sources: vec![0, 1, 2, 3],
        }
    }

    fn td(key: &str, enabled: bool, primary: bool, mirror_of: Option<&str>) -> TargetDisplay {
        TargetDisplay {
            key: key.into(),
            connector: key.into(),
            action: Action::Leave,
            enabled,
            primary,
            mirror_of: mirror_of.map(Into::into),
            remembered: None,
        }
    }

    fn tgt(d: Vec<TargetDisplay>) -> Target {
        Target {
            event: Event::Connect,
            displays: d,
            notes: vec![],
            restore_icons: false,
        }
    }

    #[test]
    fn turning_off_the_primary_moves_the_kept_primary_to_origin() {
        // Live Windows case (18/12/2026): DP-0 primary at 0,0 goes off,
        // DP-8 at 2560,60 stays on and becomes primary. Without the shift,
        // SetDisplayConfig failed with error 87 (no source at the origin).
        let outs = [
            out("dp0", 0, Some(1), (0, 0)),
            out("dp8", 8, Some(0), (2560, 60)),
        ];
        let t = tgt(vec![
            td("dp0", false, false, None),
            td("dp8", true, true, None),
        ]);
        let p = topology(&outs, &t).unwrap();
        assert_eq!(p.len(), 1);
        assert!(p[0].keep_mode);
        assert_eq!(phase1_offset(&outs, &p, &t), (-2560, -60));
    }

    #[test]
    fn phase1_offset_cases() {
        // Kept display already at the origin and the primary isn't kept:
        // nothing to move (phase 2 does the primary).
        let outs = [
            out("a", 0, Some(0), (0, 0)),
            out("b", 1, Some(1), (1920, 0)),
            out("c", 2, None, (0, 0)),
        ];
        let t = tgt(vec![
            td("a", true, false, None),
            td("b", false, false, None),
            td("c", true, true, None),
        ]);
        let p = topology(&outs, &t).unwrap();
        assert_eq!(phase1_offset(&outs, &p, &t), (0, 0));
        // Origin display goes off, primary is a new (unkept) path: the
        // top-left kept source goes to the origin.
        let t = tgt(vec![
            td("a", false, false, None),
            td("b", true, false, None),
            td("c", true, true, None),
        ]);
        let p = topology(&outs, &t).unwrap();
        assert_eq!(phase1_offset(&outs, &p, &t), (-1920, 0));
        // Primary kept and already at the origin: no shift.
        let t = tgt(vec![td("a", true, true, None), td("b", false, false, None)]);
        let p = topology(&outs, &t).unwrap();
        assert_eq!(phase1_offset(&outs, &p, &t), (0, 0));
        // Kept primary at a negative position (left of the old origin).
        let outs = [
            out("a", 0, Some(0), (0, 0)),
            out("b", 1, Some(1), (-1920, 0)),
        ];
        let t = tgt(vec![td("a", false, false, None), td("b", true, true, None)]);
        let p = topology(&outs, &t).unwrap();
        assert_eq!(phase1_offset(&outs, &p, &t), (1920, 0));
    }

    #[test]
    fn enable_external_keeps_panel_source_and_mode() {
        let outs = [
            out("panel", 10, Some(0), (0, 0)),
            out("ext", 11, None, (0, 0)),
        ];
        let p = topology(
            &outs,
            &tgt(vec![
                td("panel", true, false, None),
                td("ext", true, true, None),
            ]),
        )
        .unwrap();
        assert_eq!(
            p,
            vec![
                Assign {
                    out: 0,
                    source: 0,
                    keep_mode: true
                },
                Assign {
                    out: 1,
                    source: 1,
                    keep_mode: false
                }
            ]
        );
        assert!(!topology_unchanged(&outs, &p));
    }

    #[test]
    fn disable_and_noop() {
        let outs = [
            out("panel", 10, Some(0), (0, 0)),
            out("ext", 11, Some(1), (1920, 0)),
        ];
        let p = topology(
            &outs,
            &tgt(vec![
                td("panel", false, false, None),
                td("ext", true, true, None),
            ]),
        )
        .unwrap();
        assert_eq!(
            p,
            vec![Assign {
                out: 1,
                source: 1,
                keep_mode: true
            }]
        );
        let same = topology(
            &outs,
            &tgt(vec![
                td("panel", true, true, None),
                td("ext", true, false, None),
            ]),
        )
        .unwrap();
        assert!(topology_unchanged(&outs, &same));
    }

    #[test]
    fn mirror_shares_source_and_drops_kept_modes() {
        let outs = [
            out("panel", 10, Some(0), (0, 0)),
            out("ext", 11, Some(1), (1920, 0)),
        ];
        let p = topology(
            &outs,
            &tgt(vec![
                td("panel", true, true, None),
                td("ext", true, false, Some("panel")),
            ]),
        )
        .unwrap();
        assert_eq!(
            p[1],
            Assign {
                out: 1,
                source: 0,
                keep_mode: false
            }
        );
        assert!(
            !p[0].keep_mode,
            "clone group changed, so Windows picks a common mode"
        );
    }

    #[test]
    fn mirror_across_adapters_refused() {
        let mut ext = out("ext", 11, Some(1), (1920, 0));
        ext.adapter = (2, 0);
        let outs = [out("panel", 10, Some(0), (0, 0)), ext];
        let e = topology(
            &outs,
            &tgt(vec![
                td("panel", true, true, None),
                td("ext", true, false, Some("panel")),
            ]),
        )
        .unwrap_err();
        assert!(e.contains("same graphics adapter"), "{e}");
    }

    #[test]
    fn untargeted_displays_stay_as_they_are() {
        let outs = [
            out("panel", 10, Some(0), (0, 0)),
            out("ext", 11, Some(1), (1920, 0)),
        ];
        let p = topology(&outs, &tgt(vec![td("panel", true, true, None)])).unwrap();
        assert_eq!(p.len(), 2);
    }

    #[test]
    fn layout_moves_primary_to_origin() {
        let outs = [
            out("panel", 10, Some(0), (0, 0)),
            out("ext", 11, Some(1), (1920, 0)),
        ];
        let t = tgt(vec![
            td("panel", true, false, None),
            td("ext", true, true, None),
        ]);
        let l = layout(&outs, &t).unwrap().unwrap();
        assert_eq!(l[0].pos, (-1920, 0));
        assert_eq!(l[1].pos, (0, 0));
        // Already right → nothing to send.
        let t2 = tgt(vec![
            td("panel", true, true, None),
            td("ext", true, false, None),
        ]);
        assert_eq!(layout(&outs, &t2).unwrap(), None);
    }

    #[test]
    fn layout_uses_valid_remembered_and_rejects_overlap() {
        let outs = [
            out("panel", 10, Some(0), (0, 0)),
            out("ext", 11, Some(1), (1920, 0)),
        ];
        let mut a = td("panel", true, false, None);
        let mut b = td("ext", true, true, None);
        let pl = |x, y| Placement {
            width: 1920,
            height: 1080,
            refresh_hz: 60.0,
            scale: 1.0,
            x,
            y,
        };
        // Remembered: panel *below* the external.
        a.remembered = Some(pl(0, 1080));
        b.remembered = Some(pl(0, 0));
        let l = layout(&outs, &tgt(vec![a.clone(), b.clone()]))
            .unwrap()
            .unwrap();
        assert_eq!((l[0].pos, l[1].pos), ((0, 1080), (0, 0)));
        // Overlapping memory → falls back to translating the current layout.
        a.remembered = Some(pl(100, 100));
        let l = layout(&outs, &tgt(vec![a, b])).unwrap().unwrap();
        assert_eq!((l[0].pos, l[1].pos), ((-1920, 0), (0, 0)));
    }

    #[test]
    fn registry_key_and_connector() {
        assert_eq!(
            edid_registry_key(
                r"\\?\DISPLAY#AUS27AF#5&2a1b&0&UID4352#{e6f07b5f-ee97-4a90-b076-33f57bf4eaa7}"
            )
            .as_deref(),
            Some(
                r"SYSTEM\CurrentControlSet\Enum\DISPLAY\AUS27AF\5&2a1b&0&UID4352\Device Parameters"
            )
        );
        assert_eq!(
            edid_registry_key(r"\\?\DISPLAY#..\x#1#{g}"),
            None,
            "no path tricks"
        );
        assert_eq!(edid_registry_key(r"\\?\USB#VID_1#2#{g}"), None);
        assert_eq!(edid_registry_key("DISPLAY#A#B"), None);
        assert_eq!(connector_name(5, 1), ("HDMI-1".into(), false));
        assert_eq!(connector_name(11, 0), ("eDP-0".into(), true));
        assert!(connector_name(i32::MIN, 0).1);
    }

    #[test]
    fn arrangement_rules() {
        assert!(valid_arrangement(&[(0, 0, 10, 10), (10, 0, 10, 10)]));
        assert!(valid_arrangement(&[(0, 0, 10, 10), (0, 10, 10, 10)]));
        assert!(
            !valid_arrangement(&[(0, 0, 10, 10), (5, 0, 10, 10)]),
            "overlap"
        );
        assert!(
            !valid_arrangement(&[(0, 0, 10, 10), (11, 0, 10, 10)]),
            "gap"
        );
        assert!(
            !valid_arrangement(&[(0, 0, 10, 10), (10, 10, 10, 10)]),
            "corner only"
        );
    }
}
