//! Desktop icon positions per monitor layout (pure; the Windows backend does
//! the Explorer calls).
//!
//! Explorer keeps desktop icons on the primary monitor. When a switch turns
//! the primary off (or makes a smaller monitor primary), Explorer reflows
//! every icon to fit, and doesn't put them back when the big monitor returns.
//! So: before a switch, save the icons under the layout they were arranged
//! for; after it, if the new layout has a saved arrangement, put it back.
//!
//! The file is a cache (`desktop-icons.toml` in the state dir, safe to
//! delete). Item names are Explorer's parsing names (desktop file paths, or
//! `::{CLSID}` for Recycle Bin and friends): local only, never logged.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::display::Display;
use serde::{Deserialize, Serialize};

/// Icon parsing name → position in the desktop view.
pub type Icons = BTreeMap<String, (i32, i32)>;

const MAX_LAYOUTS: usize = 8;
const MAX_ICONS: usize = 2000;
const MAX_FILE_BYTES: u64 = 1024 * 1024;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IconStore {
    /// Bumped on every save; the oldest layouts are dropped past the cap.
    #[serde(default)]
    pub seq: u64,
    #[serde(default)]
    pub layouts: BTreeMap<String, Layout>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Layout {
    pub seq: u64,
    pub icons: BTreeMap<String, [i32; 2]>,
}

/// Which monitor layout the icons were arranged for: every display that's
/// on, with its position and size. `None` if nothing is on.
pub fn layout_key(displays: &[Display]) -> Option<String> {
    let mut parts: Vec<String> = displays
        .iter()
        .filter(|d| d.enabled)
        .map(|d| {
            let (x, y) = d.position.unwrap_or((0, 0));
            let (w, h) = d
                .current_mode
                .as_ref()
                .map_or((0, 0), |m| (m.width, m.height));
            format!("{}@{x},{y}:{w}x{h}", d.key)
        })
        .collect();
    if parts.is_empty() {
        return None;
    }
    parts.sort();
    Some(parts.join(" | "))
}

impl IconStore {
    pub fn default_path() -> Option<PathBuf> {
        crate::config::state_dir().map(|d| d.join("desktop-icons.toml"))
    }

    /// Missing, too big or unparsable → empty (it's a cache).
    pub fn load(path: &Path) -> Self {
        match std::fs::metadata(path) {
            Ok(m) if m.is_file() && m.len() <= MAX_FILE_BYTES => std::fs::read_to_string(path)
                .ok()
                .and_then(|t| toml::from_str(&t).ok())
                .unwrap_or_default(),
            _ => Self::default(),
        }
    }

    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        let body = toml::to_string_pretty(self).map_err(std::io::Error::other)?;
        let text = format!(
            "# jankykvm desktop icon positions per monitor layout (cache; safe to delete).\n\n{body}"
        );
        crate::config::write_atomic(path, text.as_bytes())
    }

    /// Remember `icons` for `layout`. Empty arrangements aren't stored (an
    /// empty desktop, or Explorer not answering, shouldn't wipe a good one).
    pub fn record(&mut self, layout: &str, icons: &Icons) {
        if icons.is_empty() {
            return;
        }
        self.seq += 1;
        let icons = icons
            .iter()
            .take(MAX_ICONS)
            .map(|(k, &(x, y))| (k.clone(), [x, y]))
            .collect();
        self.layouts.insert(
            layout.to_owned(),
            Layout {
                seq: self.seq,
                icons,
            },
        );
        while self.layouts.len() > MAX_LAYOUTS {
            let oldest = self
                .layouts
                .iter()
                .min_by_key(|(_, l)| l.seq)
                .map(|(k, _)| k.clone())
                .expect("non-empty");
            self.layouts.remove(&oldest);
        }
    }

    pub fn get(&self, layout: &str) -> Option<Icons> {
        self.layouts.get(layout).map(|l| {
            l.icons
                .iter()
                .map(|(k, &[x, y])| (k.clone(), (x, y)))
                .collect()
        })
    }
}

/// The moves that put `now` back to `saved`: icons present in both whose
/// position differs. New icons stay where Explorer put them; icons that were
/// deleted since are skipped.
pub fn moves(saved: &Icons, now: &Icons) -> Vec<(String, (i32, i32))> {
    now.iter()
        .filter_map(|(k, p)| {
            let want = saved.get(k)?;
            (want != p).then(|| (k.clone(), *want))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::display::Mode;

    fn disp(key: &str, on: bool, x: i32, w: u32) -> Display {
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
                width: w,
                height: 1080,
                refresh_hz: 60.0,
            }),
            preferred_mode: None,
            position: on.then_some((x, 0)),
            scale: Some(1.0),
            mirrored_with: vec![],
        }
    }

    fn icons(v: &[(&str, i32, i32)]) -> Icons {
        v.iter()
            .map(|(k, x, y)| ((*k).to_owned(), (*x, *y)))
            .collect()
    }

    #[test]
    fn layout_key_ignores_off_displays_and_order() {
        let a = [disp("b", true, 2560, 1920), disp("a", true, 0, 2560)];
        let b = [
            disp("a", true, 0, 2560),
            disp("c", false, 0, 0),
            disp("b", true, 2560, 1920),
        ];
        assert_eq!(layout_key(&a), layout_key(&b));
        assert_eq!(
            layout_key(&a).unwrap(),
            "a@0,0:2560x1080 | b@2560,0:1920x1080"
        );
        // Same monitors, different arrangement → a different layout.
        let moved = [disp("a", true, 0, 2560), disp("b", true, -1920, 1920)];
        assert_ne!(layout_key(&a), layout_key(&moved));
        assert_eq!(layout_key(&[disp("a", false, 0, 0)]), None);
    }

    #[test]
    fn records_roundtrips_and_caps_layouts() {
        let mut s = IconStore::default();
        s.record("L", &Icons::new());
        assert!(s.layouts.is_empty(), "empty arrangement not stored");
        s.record("L", &icons(&[(r"C:\Users\u\Desktop\a.lnk", 10, 20)]));
        let text = toml::to_string_pretty(&s).unwrap();
        assert_eq!(toml::from_str::<IconStore>(&text).unwrap(), s);
        assert_eq!(s.get("L").unwrap()[r"C:\Users\u\Desktop\a.lnk"], (10, 20));
        for i in 0..MAX_LAYOUTS + 3 {
            s.record(&format!("X{i}"), &icons(&[("a", 1, 1)]));
        }
        assert_eq!(s.layouts.len(), MAX_LAYOUTS);
        assert!(s.get("L").is_none(), "oldest dropped");
        assert!(s.get(&format!("X{}", MAX_LAYOUTS + 2)).is_some());
    }

    #[test]
    fn moves_only_touch_known_icons_that_moved() {
        let saved = icons(&[("a", 10, 10), ("b", 20, 20), ("gone", 1, 1)]);
        let now = icons(&[("a", 10, 10), ("b", 99, 99), ("new", 5, 5)]);
        assert_eq!(moves(&saved, &now), vec![("b".to_owned(), (20, 20))]);
    }

    #[test]
    fn junk_file_loads_empty() {
        let dir = std::env::temp_dir().join(format!("jk-icons-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("desktop-icons.toml");
        std::fs::write(&p, "not = [valid").unwrap();
        assert_eq!(IconStore::load(&p), IconStore::default());
        let mut s = IconStore::default();
        s.record("L", &icons(&[("a", 1, 2)]));
        s.save(&p).unwrap();
        assert_eq!(IconStore::load(&p), s);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
