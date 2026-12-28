//! Display model and stable display keys.

use std::collections::HashMap;

/// A mode (resolution + refresh).
#[derive(Clone, Debug, PartialEq)]
pub struct Mode {
    pub width: u32,
    pub height: u32,
    /// Hz, e.g. 119.998.
    pub refresh_hz: f64,
}

impl std::fmt::Display for Mode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}x{}@{:.2}", self.width, self.height, self.refresh_hz)
    }
}

/// One physical monitor as reported by the backend.
///
/// `key` is the stable identity used in config; see [`assign_keys`].
#[derive(Clone, Debug, PartialEq)]
pub struct Display {
    pub key: String,
    /// Connector name, e.g. `"HDMI-1"`, `"eDP-1"`, `"DP-3"`.
    pub connector: String,
    /// EDID manufacturer (PNP id), e.g. `"AUS"`, `"DEL"`. Empty if unknown.
    pub vendor: String,
    /// EDID model / product name.
    pub model: String,
    /// EDID serial, `None` if absent or a placeholder like `0x00000000`.
    pub serial: Option<String>,
    /// Friendly name from the OS, e.g. `ASUSTek COMPUTER INC 27"`.
    pub name: String,
    /// Laptop panel / internal display.
    pub builtin: bool,
    pub enabled: bool,
    pub primary: bool,
    /// Current mode, `None` when disabled.
    pub current_mode: Option<Mode>,
    pub preferred_mode: Option<Mode>,
    /// Top-left in the desktop layout, `None` when disabled.
    pub position: Option<(i32, i32)>,
    pub scale: Option<f64>,
    /// Keys of other displays sharing the same logical area (mirroring), if any.
    pub mirrored_with: Vec<String>,
}

impl Display {
    /// `"on (primary)"`, `"on"`, `"off"`.
    pub fn state_label(&self) -> &'static str {
        match (self.enabled, self.primary) {
            (true, true) => "on (primary)",
            (true, false) => "on",
            (false, _) => "off",
        }
    }
}

/// Compact one-line summary of a layout, for logs and timelines, e.g.
/// `eDP-1 on 1920x1200@60.00 @0,0 | HDMI-1 on* 2560x1440@120.00 @1920,0`
/// (`*` = primary, `=X` = mirrored with X, `off` = disabled).
pub fn summarize(ds: &[Display]) -> String {
    ds.iter()
        .map(|d| {
            if !d.enabled {
                return format!("{} off", d.connector);
            }
            let mut s = format!("{} on{}", d.connector, if d.primary { "*" } else { "" });
            if let Some(m) = &d.current_mode {
                s += &format!(" {m}");
            }
            if let Some((x, y)) = d.position {
                s += &format!(" @{x},{y}");
            }
            for k in &d.mirrored_with {
                if let Some(o) = ds.iter().find(|o| &o.key == k) {
                    s += &format!(" ={}", o.connector);
                }
            }
            s
        })
        .collect::<Vec<_>>()
        .join(" | ")
}

/// Does `now` show the same arrangement as `before`, for every display present
/// in both? Compares on/off, primary, position, resolution, scale and mirror
/// partners. Used to confirm a restore/rollback actually took effect.
pub fn layout_matches(before: &[Display], now: &[Display]) -> bool {
    let res = |d: &Display| d.current_mode.as_ref().map(|m| (m.width, m.height));
    before.iter().all(|b| {
        let Some(n) = now.iter().find(|n| n.key == b.key) else {
            return true; // gone: nothing to compare
        };
        if b.enabled != n.enabled {
            return false;
        }
        if !b.enabled {
            return true;
        }
        let mut bm = b.mirrored_with.clone();
        let mut nm = n.mirrored_with.clone();
        bm.sort();
        nm.sort();
        b.primary == n.primary
            && b.position == n.position
            && res(b) == res(n)
            && b.scale
                .zip(n.scale)
                .is_none_or(|(x, y)| (x - y).abs() < 1e-4)
            && bm == nm
    })
}

/// Is this EDID serial a real identifier? Panels often report 0 / all-zero / blanks.
pub fn is_meaningful_serial(s: &str) -> bool {
    let t = s.trim();
    if t.is_empty() {
        return false;
    }
    let digits = t
        .strip_prefix("0x")
        .or_else(|| t.strip_prefix("0X"))
        .unwrap_or(t);
    !digits.chars().all(|c| c == '0')
}

/// All-ones numeric serial (`0xffffffff`): what an unprogrammed EDID field
/// reads as. It still makes a key (existing configs use it), but it doesn't
/// identify a monitor. Seen live on Windows (28/12/2026): the same XG27AQDMG
/// reported it at one connection and a real serial descriptor at another.
fn is_filler_serial(s: &str) -> bool {
    s.eq_ignore_ascii_case("0xffffffff")
}

/// Could two different keys be one monitor whose EDID serial came and went?
/// Same vendor and model, and exactly one of the serials is filler. Two real
/// serials are always two monitors. Callers must also rule out ambiguity
/// ([`crate::config::Config::follow_serial_changes`]).
pub fn differs_only_by_filler_serial(a: &str, b: &str) -> bool {
    match (edid_key_parts(a), edid_key_parts(b)) {
        (Some((ma, sa)), Some((mb, sb))) => {
            ma == mb && is_filler_serial(sa) != is_filler_serial(sb)
        }
        _ => false,
    }
}

/// `edid:V:M:S` as (`edid:V:M`, `S`); `None` for connector keys and for keys
/// disambiguated by connector (several monitors share those).
pub fn edid_key_parts(key: &str) -> Option<(&str, &str)> {
    if !key.starts_with("edid:") || key.contains('@') {
        return None;
    }
    key.rsplit_once(':')
}

/// Key-sanitise one component: `:` is the separator, so it's replaced.
fn part(s: &str) -> String {
    s.trim().replace(':', "_")
}

/// Assign stable, unique keys to a set of displays (in place).
///
/// Rules, in order:
/// 1. `edid:<vendor>:<model>:<serial>` when the EDID serial is meaningful.
/// 2. `connector:<name>` otherwise. Connector names survive reboots on the same
///    hardware, so two identical monitors without serials still get distinct keys.
/// 3. If two displays still share an EDID key (cheap monitors sometimes ship
///    identical serials), each gets `@<connector>` appended, so they stay distinct.
pub fn assign_keys(displays: &mut [Display]) {
    let base: Vec<String> = displays
        .iter()
        .map(|d| match d.serial.as_deref() {
            Some(s) if is_meaningful_serial(s) => {
                format!("edid:{}:{}:{}", part(&d.vendor), part(&d.model), part(s))
            }
            _ => format!("connector:{}", part(&d.connector)),
        })
        .collect();
    let mut counts: HashMap<&str, usize> = HashMap::new();
    for k in &base {
        *counts.entry(k.as_str()).or_default() += 1;
    }
    let keys: Vec<String> = base
        .iter()
        .zip(displays.iter())
        .map(|(k, d)| {
            if counts[k.as_str()] > 1 {
                format!("{k}@{}", part(&d.connector))
            } else {
                k.clone()
            }
        })
        .collect();
    for (d, k) in displays.iter_mut().zip(keys) {
        d.key = k;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(conn: &str, vendor: &str, model: &str, serial: Option<&str>) -> Display {
        Display {
            key: String::new(),
            connector: conn.into(),
            vendor: vendor.into(),
            model: model.into(),
            serial: serial.map(Into::into),
            name: String::new(),
            builtin: false,
            enabled: true,
            primary: false,
            current_mode: None,
            preferred_mode: None,
            position: None,
            scale: None,
            mirrored_with: vec![],
        }
    }

    #[test]
    fn serial_placeholders() {
        for junk in ["", "  ", "0", "0x00000000", "0X0", "000000"] {
            assert!(!is_meaningful_serial(junk), "{junk:?}");
        }
        assert!(is_meaningful_serial("FAKE00SERIAL"));
        assert!(is_meaningful_serial("0x01"));
    }

    #[test]
    fn keys_match_this_hosts_layout() {
        // What Mutter reported on Johnny's machine, 16/12/2026.
        let mut v = vec![
            d("eDP-1", "LEN", "0x41c6", Some("0x00000000")),
            d("HDMI-1", "AUS", "XG27AQDMG", Some("FAKE00SERIAL")),
        ];
        assign_keys(&mut v);
        assert_eq!(v[0].key, "connector:eDP-1");
        assert_eq!(v[1].key, "edid:AUS:XG27AQDMG:FAKE00SERIAL");
    }

    #[test]
    fn identical_monitors_get_distinct_keys() {
        // Different serials: plain EDID keys.
        let mut v = vec![
            d("DP-1", "DEL", "U2720Q", Some("ABC123")),
            d("DP-2", "DEL", "U2720Q", Some("XYZ789")),
        ];
        assign_keys(&mut v);
        assert_ne!(v[0].key, v[1].key);
        assert_eq!(v[0].key, "edid:DEL:U2720Q:ABC123");

        // No serials: connector keys.
        let mut v = vec![
            d("DP-1", "DEL", "U2720Q", None),
            d("DP-2", "DEL", "U2720Q", Some("0")),
        ];
        assign_keys(&mut v);
        assert_eq!(v[0].key, "connector:DP-1");
        assert_eq!(v[1].key, "connector:DP-2");

        // Same (bogus-but-nonzero) serial: disambiguated by connector.
        let mut v = vec![
            d("DP-1", "DEL", "U2720Q", Some("1234")),
            d("DP-2", "DEL", "U2720Q", Some("1234")),
        ];
        assign_keys(&mut v);
        assert_eq!(v[0].key, "edid:DEL:U2720Q:1234@DP-1");
        assert_eq!(v[1].key, "edid:DEL:U2720Q:1234@DP-2");
    }

    #[test]
    fn layout_comparison() {
        let mut a = d("DP-1", "DEL", "U", Some("1"));
        a.position = Some((0, 0));
        a.primary = true;
        let mut b = a.clone();
        assert!(layout_matches(&[a.clone()], &[b.clone()]));
        b.position = Some((10, 0));
        assert!(!layout_matches(&[a.clone()], &[b.clone()]));
        b = a.clone();
        b.enabled = false;
        assert!(!layout_matches(&[a.clone()], &[b]));
        // A display that vanished doesn't count against the match.
        assert!(layout_matches(&[a], &[]));
    }

    #[test]
    fn colon_in_fields_cannot_forge_a_key() {
        let mut v = vec![d("DP-1", "A:B", "m", Some("s:1"))];
        assign_keys(&mut v);
        assert_eq!(v[0].key, "edid:A_B:m:s_1");
    }
}
