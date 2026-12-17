//! Remembered placements: the last mode, scale and position seen for each
//! display while it was on. When a profile turns a display back on, the
//! backend uses its remembered placement (if still valid) instead of the
//! monitor's preferred mode, so e.g. a 120 Hz monitor comes back at 120 Hz in
//! its old spot instead of at the EDID's preferred 60 Hz.
//!
//! Stored in `<state dir>/placements.toml` (0600, atomic writes). This is a
//! cache, not config: a missing or unreadable file just means "nothing
//! remembered yet", never an error that blocks switching.

use crate::display::Display;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Where and how a display was last shown.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Placement {
    pub width: u32,
    pub height: u32,
    pub refresh_hz: f64,
    pub scale: f64,
    pub x: i32,
    pub y: i32,
}

impl Placement {
    /// From a display that's currently on; `None` if it's off or incomplete.
    pub fn of(d: &Display) -> Option<Self> {
        if !d.enabled {
            return None;
        }
        let m = d.current_mode.as_ref()?;
        let (x, y) = d.position?;
        Some(Self {
            width: m.width,
            height: m.height,
            refresh_hz: m.refresh_hz,
            scale: d.scale.unwrap_or(1.0),
            x,
            y,
        })
    }
}

/// key → last placement. Upper bound on entries so a laptop that sees many
/// monitors over the years doesn't grow this file without limit.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Placements {
    #[serde(default)]
    pub displays: BTreeMap<String, Placement>,
}

const MAX_ENTRIES: usize = 64;
const MAX_FILE_BYTES: u64 = 64 * 1024;

impl Placements {
    /// Record every display that's on. Returns true if anything changed.
    pub fn record(&mut self, current: &[Display]) -> bool {
        let mut changed = false;
        for d in current {
            if let Some(p) = Placement::of(d)
                && self.displays.get(&d.key) != Some(&p)
            {
                self.displays.insert(d.key.clone(), p);
                changed = true;
            }
        }
        // Over the cap: drop keys not currently connected (BTreeMap order, so
        // deterministic) until we fit.
        while self.displays.len() > MAX_ENTRIES {
            let Some(k) = self
                .displays
                .keys()
                .find(|k| !current.iter().any(|d| &d.key == *k))
                .cloned()
            else {
                break;
            };
            self.displays.remove(&k);
            changed = true;
        }
        changed
    }

    pub fn get(&self, key: &str) -> Option<&Placement> {
        self.displays.get(key)
    }

    pub fn default_path() -> Option<PathBuf> {
        crate::config::state_dir().map(|d| d.join("placements.toml"))
    }

    /// Load; anything wrong (missing, too big, unparsable) → empty, plus a
    /// reason for the log when it wasn't simply missing.
    pub fn load(path: &Path) -> (Self, Option<String>) {
        match std::fs::metadata(path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return (Self::default(), None),
            Err(e) => return (Self::default(), Some(format!("{}: {e}", path.display()))),
            Ok(m) if !m.is_file() || m.len() > MAX_FILE_BYTES => {
                return (
                    Self::default(),
                    Some(format!(
                        "{}: not a small regular file; ignored",
                        path.display()
                    )),
                );
            }
            Ok(_) => {}
        }
        match std::fs::read_to_string(path)
            .map_err(|e| e.to_string())
            .and_then(|t| toml::from_str::<Self>(&t).map_err(|e| e.to_string()))
        {
            Ok(p) => (p, None),
            Err(e) => (
                Self::default(),
                Some(format!("{}: {e}; ignored", path.display())),
            ),
        }
    }

    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        let body = toml::to_string_pretty(self).map_err(std::io::Error::other)?;
        let text = format!(
            "# jankykvm remembered placements (cache; safe to delete).\n# Last mode/scale/position seen for each display while it was on.\n\n{body}"
        );
        crate::config::write_atomic(path, text.as_bytes())
    }

    /// Load, record `current`, save if changed. Errors become log text.
    pub fn record_to_disk(path: &Path, current: &[Display]) -> Vec<String> {
        let (mut p, warn) = Self::load(path);
        let mut out: Vec<String> = warn.into_iter().collect();
        if p.record(current)
            && let Err(e) = p.save(path)
        {
            out.push(format!("saving {}: {e}", path.display()));
        }
        out
    }
}

/// Attach remembered placements to every display the target turns on.
///
/// Backends use the mode/scale only for displays that are off now (one that's
/// on keeps what it has), but they need the remembered *positions* of the ones
/// already on as well, to translate the old arrangement onto the current one.
pub fn attach(target: &mut crate::profile::Target, store: &Placements) {
    for t in &mut target.displays {
        t.remembered = if t.enabled {
            store.get(&t.key).cloned()
        } else {
            None
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::display::Mode;

    fn disp(key: &str, on: bool, hz: f64, x: i32) -> Display {
        Display {
            key: key.into(),
            connector: key.into(),
            vendor: String::new(),
            model: String::new(),
            serial: None,
            name: String::new(),
            builtin: false,
            enabled: on,
            primary: false,
            current_mode: on.then_some(Mode {
                width: 2560,
                height: 1440,
                refresh_hz: hz,
            }),
            preferred_mode: None,
            position: on.then_some((x, 0)),
            scale: on.then_some(1.0),
            mirrored_with: vec![],
        }
    }

    #[test]
    fn records_only_enabled_and_roundtrips() {
        let mut p = Placements::default();
        assert!(p.record(&[disp("a", true, 119.998, 1920), disp("b", false, 0.0, 0)]));
        assert!(!p.record(&[disp("a", true, 119.998, 1920)]), "no change");
        assert_eq!(p.get("a").unwrap().refresh_hz, 119.998);
        assert!(p.get("b").is_none());
        let text = toml::to_string_pretty(&p).unwrap();
        assert_eq!(toml::from_str::<Placements>(&text).unwrap(), p);
    }

    #[test]
    fn caps_entries_keeping_connected_ones() {
        let mut p = Placements::default();
        for i in 0..(MAX_ENTRIES + 5) {
            p.record(&[disp(&format!("k{i:03}"), true, 60.0, 0)]);
        }
        p.record(&[disp("k000", true, 60.0, 0)]);
        assert_eq!(p.displays.len(), MAX_ENTRIES);
        assert!(p.get("k000").is_some(), "connected display kept");
    }

    #[test]
    fn bad_file_is_ignored_not_fatal() {
        let dir = std::env::temp_dir().join(format!("jankykvm-pl-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("placements.toml");
        std::fs::write(&f, "garbage = [").unwrap();
        let (p, warn) = Placements::load(&f);
        assert!(p.displays.is_empty() && warn.is_some());
        let (p, warn) = Placements::load(&dir.join("missing.toml"));
        assert!(p.displays.is_empty() && warn.is_none());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
