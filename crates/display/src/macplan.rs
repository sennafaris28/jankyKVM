//! Pure planning for the macOS CoreGraphics backend (no FFI, so it's
//! unit-tested on Linux too).
//!
//! macOS model: every online display is always "on"; there is **no public
//! API to turn one off** (`disable` is refused, see [`refuse_disable`]). What
//! CoreGraphics can do is mirroring (`CGConfigureDisplayMirrorOfDisplay`) and
//! placement (`CGConfigureDisplayOrigin`). The main (primary) display is the
//! one at (0, 0), the same rule as Windows, so phase 2 reuses
//! [`winplan::layout`].
//!
//! Apply is two phases, each confirmed by re-reading:
//! 1. **mirrors** ([`mirrors`]): which display mirrors which.
//! 2. **layout** ([`layout`]): positions so the primary is at the origin,
//!    remembered placements if they still fit, else the current arrangement
//!    translated.

use jankykvm_core::profile::Target;

use crate::winplan::{self, Out, Place};

/// One online display as read from CoreGraphics.
#[derive(Debug, Clone, PartialEq)]
pub struct MacOut {
    pub key: String,
    pub connector: String,
    /// `CGDirectDisplayID`.
    pub id: u32,
    /// The display this one mirrors (`CGDisplayMirrorsDisplay`), if any.
    pub mirrors: Option<u32>,
    /// Global position and size in points (`CGDisplayBounds`).
    pub pos: (i32, i32),
    pub size: (u32, u32),
}

pub const DISABLE_UNSUPPORTED: &str = "macOS has no public API to turn a display off";

/// Refuse a target that needs a connected display turned off.
pub fn refuse_disable(outs: &[MacOut], target: &Target) -> Result<(), String> {
    let off: Vec<&str> = target
        .displays
        .iter()
        .filter(|t| !t.enabled && outs.iter().any(|o| o.key == t.key))
        .map(|t| t.connector.as_str())
        .collect();
    if off.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "{DISABLE_UNSUPPORTED} ({}); on macOS use `mirror:<key>` or `leave` for it instead of `disable`",
            off.join(", ")
        ))
    }
}

/// The display at the top of `o`'s mirror chain (itself if it mirrors
/// nothing). Bounded, so a bogus cycle in what the OS reports can't hang us.
fn root(outs: &[MacOut], o: &MacOut) -> u32 {
    let mut id = o.id;
    for _ in 0..outs.len() {
        match outs.iter().find(|x| x.id == id).and_then(|x| x.mirrors) {
            Some(m) if m != id => id = m,
            _ => break,
        }
    }
    id
}

/// Phase 1: `(display, new master)` for every display whose mirror state
/// must change; master 0 (`kCGNullDirectDisplay`) = stop mirroring. Only
/// displays in `target` are touched.
pub fn mirrors(outs: &[MacOut], target: &Target) -> Result<Vec<(u32, u32)>, String> {
    let mut v = Vec::new();
    for t in target.displays.iter().filter(|t| t.enabled) {
        let Some(o) = outs.iter().find(|o| o.key == t.key) else {
            continue;
        };
        let want = match &t.mirror_of {
            Some(k) => {
                let src = outs.iter().find(|s| &s.key == k).ok_or_else(|| {
                    format!("{}: mirror source {k} is not connected", t.connector)
                })?;
                if src.id == o.id {
                    return Err(format!("{}: can't mirror itself", t.connector));
                }
                Some(root(outs, src))
            }
            None => None,
        };
        if o.mirrors != want {
            v.push((o.id, want.unwrap_or(0)));
        }
    }
    Ok(v)
}

/// The same displays as `winplan` outs: one "adapter", and a mirror set
/// shares its master's id as its "source", like a Windows clone group.
pub fn as_outs(outs: &[MacOut]) -> Vec<Out> {
    outs.iter()
        .map(|o| Out {
            key: o.key.clone(),
            connector: o.connector.clone(),
            adapter: (0, 0),
            target: o.id,
            source: Some(root(outs, o)),
            pos: Some(o.pos),
            size: Some(o.size),
            sources: vec![],
        })
        .collect()
}

/// Phase 2 (outs re-read after phase 1). `Place::source` is the display id
/// to move (a mirror set's master). `None` = positions already fine.
pub fn layout(outs: &[MacOut], target: &Target) -> Result<Option<Vec<Place>>, String> {
    winplan::layout(&as_outs(outs), target)
}

/// Connector-style name. CoreGraphics has no connector names, so: the
/// built-in panel is `Built-in`, others `Display-<unit>` from
/// `CGDisplayUnitNumber` (unique among online displays, but **not** stable
/// across docks/ports, so connector keys aren't portable on macOS).
pub fn connector_name(builtin: bool, unit: u32) -> String {
    if builtin {
        "Built-in".into()
    } else {
        format!("Display-{unit}")
    }
}

/// EDID-style identity from CoreGraphics' numbers, in Mutter's fallback
/// format: model `0x%04x` (product code), serial `0x%08x` (header serial,
/// `None` when 0). CoreGraphics doesn't expose the EDID's product-name or
/// serial-string descriptors, so a monitor that has them gets a different
/// key here than on Linux/Windows (see README: macOS).
pub fn edid_parts(vendor: u32, model: u32, serial: u32) -> (String, String, Option<String>) {
    let v = u16::try_from(vendor)
        .ok()
        .and_then(jankykvm_core::edid::pnp_id)
        .unwrap_or_default();
    let s = (serial != 0).then(|| format!("0x{serial:08x}"));
    (v, format!("0x{model:04x}"), s)
}

#[cfg(test)]
mod tests {
    use super::*;
    use jankykvm_core::config::{Action, Event};
    use jankykvm_core::placement::Placement;
    use jankykvm_core::profile::TargetDisplay;

    fn mo(key: &str, id: u32, mirrors: Option<u32>, pos: (i32, i32)) -> MacOut {
        MacOut {
            key: key.into(),
            connector: key.to_uppercase(),
            id,
            mirrors,
            pos,
            size: (1440, 900),
        }
    }

    fn td(key: &str, enabled: bool, primary: bool, mirror_of: Option<&str>) -> TargetDisplay {
        TargetDisplay {
            key: key.into(),
            connector: key.to_uppercase(),
            action: Action::Enable,
            enabled,
            primary,
            mirror_of: mirror_of.map(Into::into),
            remembered: None,
        }
    }

    fn target(ds: Vec<TargetDisplay>) -> Target {
        Target {
            event: Event::Connect,
            displays: ds,
            notes: vec![],
            restore_icons: false,
        }
    }

    #[test]
    fn disable_is_refused_only_for_connected_displays() {
        let outs = [mo("a", 1, None, (0, 0)), mo("b", 2, None, (1440, 0))];
        let t = target(vec![td("a", true, true, None), td("b", false, false, None)]);
        let e = refuse_disable(&outs, &t).unwrap_err();
        assert!(e.contains("no public API") && e.contains('B'), "{e}");
        // A disable rule for a display that isn't there is moot.
        let t = target(vec![
            td("a", true, true, None),
            td("gone", false, false, None),
        ]);
        assert!(refuse_disable(&outs, &t).is_ok());
    }

    #[test]
    fn mirror_plan_only_lists_changes() {
        let outs = [mo("a", 1, None, (0, 0)), mo("b", 2, None, (1440, 0))];
        let t = target(vec![
            td("a", true, true, None),
            td("b", true, false, Some("a")),
        ]);
        assert_eq!(mirrors(&outs, &t).unwrap(), vec![(2, 1)]);

        // Already mirrored: nothing to do.
        let outs = [mo("a", 1, None, (0, 0)), mo("b", 2, Some(1), (0, 0))];
        assert!(mirrors(&outs, &t).unwrap().is_empty());

        // Un-mirror.
        let t = target(vec![td("a", true, true, None), td("b", true, false, None)]);
        assert_eq!(mirrors(&outs, &t).unwrap(), vec![(2, 0)]);
    }

    #[test]
    fn mirror_of_a_mirror_targets_the_master() {
        // c mirrors b, b mirrors a: asking d to mirror c means mirroring a.
        let outs = [
            mo("a", 1, None, (0, 0)),
            mo("b", 2, Some(1), (0, 0)),
            mo("c", 3, Some(2), (0, 0)),
            mo("d", 4, None, (1440, 0)),
        ];
        let t = target(vec![td("d", true, false, Some("c"))]);
        assert_eq!(mirrors(&outs, &t).unwrap(), vec![(4, 1)]);
    }

    #[test]
    fn bogus_cycle_from_the_os_does_not_hang() {
        let outs = [mo("a", 1, Some(2), (0, 0)), mo("b", 2, Some(1), (0, 0))];
        let o = as_outs(&outs);
        assert_eq!(o.len(), 2);
    }

    #[test]
    fn primary_moves_to_origin() {
        let outs = [mo("a", 1, None, (0, 0)), mo("b", 2, None, (1440, 0))];
        let t = target(vec![td("a", true, false, None), td("b", true, true, None)]);
        let pl = layout(&outs, &t).unwrap().unwrap();
        let b = pl.iter().find(|p| p.source == 2).unwrap();
        let a = pl.iter().find(|p| p.source == 1).unwrap();
        assert_eq!(b.pos, (0, 0));
        assert_eq!(a.pos, (-1440, 0));
        // Already in place → None.
        let t = target(vec![td("a", true, true, None), td("b", true, false, None)]);
        assert!(layout(&outs, &t).unwrap().is_none());
    }

    #[test]
    fn mirror_set_is_placed_once_by_its_master() {
        let outs = [
            mo("a", 1, None, (0, 0)),
            mo("b", 2, Some(1), (0, 0)),
            mo("c", 3, None, (1440, 0)),
        ];
        let t = target(vec![
            td("a", true, false, None),
            td("b", true, false, Some("a")),
            td("c", true, true, None),
        ]);
        let pl = layout(&outs, &t).unwrap().unwrap();
        assert_eq!(pl.len(), 2, "{pl:?}");
        assert!(pl.iter().all(|p| p.source != 2));
    }

    #[test]
    fn remembered_layout_is_used_when_it_fits() {
        let outs = [mo("a", 1, None, (0, 0)), mo("b", 2, None, (1440, 0))];
        let mut b = td("b", true, false, None);
        b.remembered = Some(Placement {
            width: 1440,
            height: 900,
            refresh_hz: 60.0,
            scale: 1.0,
            x: 0,
            y: -900,
        });
        let mut a = td("a", true, true, None);
        a.remembered = Some(Placement {
            width: 1440,
            height: 900,
            refresh_hz: 60.0,
            scale: 1.0,
            x: 0,
            y: 0,
        });
        let pl = layout(&outs, &target(vec![a, b])).unwrap().unwrap();
        assert_eq!(pl.iter().find(|p| p.source == 2).unwrap().pos, (0, -900));
    }

    #[test]
    fn names_and_edid_parts() {
        assert_eq!(connector_name(true, 0), "Built-in");
        assert_eq!(connector_name(false, 2), "Display-2");
        // 0x06b3 is "AUS" packed (A=1, U=21, S=19 → 0 00001 10101 10011).
        let (v, m, s) = edid_parts(0x06b3, 0x27af, 0);
        assert_eq!(v, "AUS");
        assert_eq!(m, "0x27af");
        assert_eq!(s, None);
        let (_, _, s) = edid_parts(0x06b3, 1, 0x1234);
        assert_eq!(s.as_deref(), Some("0x00001234"));
        // Out-of-range vendor number → empty vendor, no panic.
        assert_eq!(edid_parts(0x1_0000, 1, 1).0, "");
    }
}
