//! Profile resolution: (config, event, displays connected right now) → target state.
//!
//! Pure and backend-neutral. The backend then turns a [`Target`] into its native
//! call (Mutter `ApplyMonitorsConfig`, kscreen-doctor args, CCD paths, …).

use std::fmt;

use crate::config::{Action, Config, Event};
use crate::display::Display;

/// Desired end state for one connected display.
#[derive(Debug, Clone, PartialEq)]
pub struct TargetDisplay {
    pub key: String,
    pub connector: String,
    /// The action that produced this (after fallbacks), for reporting.
    pub action: Action,
    pub enabled: bool,
    /// True for the primary display. If the primary is part of a mirror group,
    /// the group's source carries the flag.
    pub primary: bool,
    /// `Some(key)`: show the same content as that display.
    pub mirror_of: Option<String>,
    /// Last placement seen while this display was on. Filled by
    /// [`crate::placement::attach`];
    /// `resolve` leaves it `None`. Backends treat it as a hint and fall back
    /// to their defaults if it no longer fits.
    pub remembered: Option<crate::placement::Placement>,
}

/// Desired end state for all connected displays, plus human-readable notes on
/// any fallback that was taken.
#[derive(Debug, Clone, PartialEq)]
pub struct Target {
    pub event: Event,
    pub displays: Vec<TargetDisplay>,
    pub notes: Vec<String>,
    /// `[desktop] restore_icons` (Windows backend only).
    pub restore_icons: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolveError {
    /// The result would have zero enabled displays.
    NoDisplayLeft,
    NoDisplaysConnected,
}

impl fmt::Display for ResolveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ResolveError::NoDisplayLeft => f.write_str(
                "refusing: this profile would leave zero displays on (safety.never_disable_all)",
            ),
            ResolveError::NoDisplaysConnected => f.write_str("no displays connected"),
        }
    }
}

impl std::error::Error for ResolveError {}

/// Resolve `event`'s profile against the displays connected right now.
///
/// * Connected displays without a rule are left alone, unless the only rule for
///   that model has the key it had before its EDID serial changed (noted).
/// * Rules for displays that aren't connected are ignored (noted).
/// * A mirror whose source is off or missing falls back to `enable` (noted).
/// * Primary: the `enable_primary` display if any; else the current primary if it
///   stays on; else the first display that's on (built-in preferred) (noted).
/// * Zero displays on is always refused. Every backend we target rejects it, or
///   would black the screen, so `never_disable_all = false` doesn't unlock it.
pub fn resolve(cfg: &Config, event: Event, current: &[Display]) -> Result<Target, ResolveError> {
    if current.is_empty() {
        return Err(ResolveError::NoDisplaysConnected);
    }
    let mut notes = Vec::new();
    let mut cfg = cfg.clone();
    let live: Vec<&str> = current.iter().map(|d| d.key.as_str()).collect();
    for (old, new) in cfg.follow_serial_changes(&live) {
        notes.push(format!(
            "{new} has no rule; using the one for {old} (same model, its EDID serial changed)"
        ));
    }
    for r in &cfg.displays {
        if !current.iter().any(|d| d.key == r.key) && *r.action(event) != Action::Leave {
            notes.push(format!(
                "{} is configured but not connected; skipped",
                r.key
            ));
        }
    }

    // Pass 1: enabled flag + explicit primary.
    let mut out: Vec<TargetDisplay> = current
        .iter()
        .map(|d| {
            let action = cfg
                .rule(&d.key)
                .map(|r| r.action(event).clone())
                .unwrap_or(Action::Leave);
            let enabled = match &action {
                Action::Leave => d.enabled,
                Action::Disable => false,
                Action::Enable | Action::EnablePrimary | Action::Mirror(_) => true,
            };
            TargetDisplay {
                key: d.key.clone(),
                connector: d.connector.clone(),
                primary: action == Action::EnablePrimary,
                mirror_of: None,
                action,
                enabled,
                remembered: None,
            }
        })
        .collect();

    // Pass 2: mirrors. "Leave" keeps an existing mirror relationship intact.
    let enabled_keys: Vec<String> = out
        .iter()
        .filter(|t| t.enabled)
        .map(|t| t.key.clone())
        .collect();
    for (t, d) in out.iter_mut().zip(current) {
        match &t.action {
            Action::Mirror(src) => {
                if enabled_keys.contains(src) {
                    t.mirror_of = Some(src.clone());
                } else {
                    notes.push(format!(
                        "{}: mirror source {src} is off or not connected; enabling it on its own instead",
                        t.key
                    ));
                    t.action = Action::Enable;
                }
            }
            Action::Leave if d.enabled => {
                // Keep an existing mirror: attach to the first other member that stays on.
                t.mirror_of = d
                    .mirrored_with
                    .iter()
                    .find(|k| enabled_keys.contains(k) && **k < d.key)
                    .cloned();
            }
            _ => {}
        }
    }

    if !out.iter().any(|t| t.enabled) {
        return Err(ResolveError::NoDisplayLeft);
    }

    // Pass 3: exactly one primary, carried by a mirror-group source.
    if !out.iter().any(|t| t.primary) {
        let keep = current
            .iter()
            .zip(&out)
            .find(|(d, t)| d.primary && t.enabled)
            .map(|(d, _)| d.key.clone());
        let pick = keep.or_else(|| {
            let on = || out.iter().zip(current).filter(|(t, _)| t.enabled);
            let k = on()
                .find(|(_, d)| d.builtin)
                .or_else(|| on().next())
                .map(|(t, _)| t.key.clone());
            if let Some(k) = &k {
                notes.push(format!(
                    "no primary configured and the current one is going off; {k} becomes primary"
                ));
            }
            k
        });
        if let Some(k) = pick
            && let Some(t) = out.iter_mut().find(|t| t.key == k)
        {
            t.primary = true;
        }
    }
    // A mirror member can't be primary on its own: move the flag to its source.
    let moved: Vec<String> = out
        .iter()
        .filter(|t| t.primary)
        .filter_map(|t| t.mirror_of.clone())
        .collect();
    if !moved.is_empty() {
        for t in &mut out {
            if t.primary && t.mirror_of.is_some() {
                t.primary = false;
            }
            if moved.contains(&t.key) {
                t.primary = true;
            }
        }
    }

    Ok(Target {
        event,
        displays: out,
        notes,
        restore_icons: cfg.desktop.restore_icons,
    })
}

impl Target {
    /// One line per display that doesn't match, `"<key>: want X, saw Y"`.
    /// Empty when `is_satisfied_by` would be true for the per-display parts.
    pub fn explain_mismatch(&self, current: &[Display]) -> Vec<String> {
        let want = |t: &TargetDisplay| match (t.enabled, t.primary, &t.mirror_of) {
            (false, _, _) => "off".to_owned(),
            (true, _, Some(src)) => format!("mirror of {src}"),
            (true, true, None) => "on (primary)".to_owned(),
            (true, false, None) => "on".to_owned(),
        };
        let seen = |d: &Display| {
            let mut s = d.state_label().to_owned();
            if let Some(m) = &d.current_mode {
                s += &format!(" {m}");
            }
            if let Some((x, y)) = d.position {
                s += &format!(" at {x},{y}");
            }
            if !d.mirrored_with.is_empty() {
                s += &format!(" mirrored with {}", d.mirrored_with.join(","));
            }
            s
        };
        self.displays
            .iter()
            .filter_map(|t| match current.iter().find(|d| d.key == t.key) {
                None => Some(format!(
                    "{}: want {}, saw it missing (not reported at all)",
                    t.key,
                    want(t)
                )),
                Some(d) if !self.display_ok(t, d) => {
                    Some(format!("{}: want {}, saw {}", t.key, want(t), seen(d)))
                }
                Some(_) => None,
            })
            .collect()
    }

    /// True when `current` already matches: same on/off set, same primary, same
    /// mirror pairs. The apply path uses this for idempotence (no flicker, no call).
    pub fn is_satisfied_by(&self, current: &[Display]) -> bool {
        self.displays.iter().all(|t| {
            current
                .iter()
                .find(|d| d.key == t.key)
                .is_some_and(|d| self.display_ok(t, d))
        })
    }

    /// Does display `d` (as reported now) match its target `t`?
    fn display_ok(&self, t: &TargetDisplay, d: &Display) -> bool {
        if d.enabled != t.enabled {
            return false;
        }
        if !t.enabled {
            return true;
        }
        // Mirror members share the primary flag with their source.
        let primary_ok = d.primary == t.primary || (t.mirror_of.is_some() && d.primary);
        let mirror_ok = match &t.mirror_of {
            Some(src) => d.mirrored_with.contains(src),
            // Not supposed to mirror anything, unless something mirrors *us*.
            None => d.mirrored_with.iter().all(|k| {
                self.displays
                    .iter()
                    .any(|o| &o.key == k && o.mirror_of.as_deref() == Some(&t.key))
            }),
        };
        primary_ok && mirror_ok
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    fn disp(key: &str, conn: &str, builtin: bool, enabled: bool, primary: bool) -> Display {
        Display {
            key: key.into(),
            connector: conn.into(),
            vendor: String::new(),
            model: String::new(),
            serial: None,
            name: key.into(),
            builtin,
            enabled,
            primary,
            current_mode: None,
            preferred_mode: None,
            position: None,
            scale: None,
            mirrored_with: vec![],
        }
    }

    const PANEL: &str = "connector:eDP-1";
    const ASUS: &str = "edid:AUS:XG27AQDMG:FAKE00SERIAL";

    /// This host, 16/12/2026: both on, ASUS primary.
    fn host() -> Vec<Display> {
        vec![
            disp(PANEL, "eDP-1", true, true, false),
            disp(ASUS, "HDMI-1", false, true, true),
        ]
    }

    fn cfg(rules: &str) -> Config {
        Config::from_toml(&format!(
            "[trigger]\nmatch = [{{ vid = \"3554\", pid = \"f58a\" }}]\n{rules}"
        ))
        .unwrap()
    }

    fn rule(key: &str, on_c: &str, on_d: &str) -> String {
        format!(
            "[[displays]]\nkey = \"{key}\"\non_connect = \"{on_c}\"\non_disconnect = \"{on_d}\"\n"
        )
    }

    fn t<'a>(t: &'a Target, k: &str) -> &'a TargetDisplay {
        t.displays.iter().find(|d| d.key == k).unwrap()
    }

    #[test]
    fn current_state_is_already_satisfied() {
        let c =
            cfg(&(rule(PANEL, "enable", "enable_primary")
                + &rule(ASUS, "enable_primary", "disable")));
        let tg = resolve(&c, Event::Connect, &host()).unwrap();
        assert!(tg.is_satisfied_by(&host()));
        let tg = resolve(&c, Event::Disconnect, &host()).unwrap();
        assert!(!tg.is_satisfied_by(&host()));
        assert!(!t(&tg, ASUS).enabled);
        assert!(t(&tg, PANEL).primary && t(&tg, PANEL).enabled);
    }

    #[test]
    fn rule_survives_a_serial_changing_to_or_from_filler() {
        const REAL: &str = "edid:AUS:XG27AQDMG:FAKE00SERIAL";
        const OTHER: &str = "edid:AUS:XG27AQDMG:FAKE00OTHER";
        const FILLER: &str = "edid:AUS:XG27AQDMG:0xffffffff";
        let host_with = |keys: &[&str]| {
            let mut h = vec![host()[0].clone()];
            for k in keys {
                let mut d = host()[1].clone();
                d.key = (*k).into();
                h.push(d);
            }
            h
        };
        let off = |rules: &[&str], live: &[&str]| -> Vec<bool> {
            let c = cfg(&rules
                .iter()
                .map(|k| rule(k, "enable", "disable"))
                .collect::<String>());
            let tg = resolve(&c, Event::Disconnect, &host_with(live)).unwrap();
            live.iter().map(|k| !t(&tg, k).enabled).collect()
        };
        assert_eq!(off(&[FILLER], &[REAL]), [true]);
        assert_eq!(off(&[REAL], &[FILLER]), [true]);
        // Two real serials are two monitors.
        assert_eq!(off(&[REAL], &[OTHER]), [false]);
        // Ambiguous: never guess.
        assert_eq!(off(&[FILLER], &[REAL, OTHER]), [false, false]);
        assert_eq!(off(&[REAL, OTHER], &[FILLER]), [false]);
        let (a, b) = (format!("{FILLER}@DP-1"), format!("{FILLER}@DP-2"));
        assert_eq!(off(&[REAL], &[&a, &b]), [false, false]);
        // An exact rule wins over a leftover one.
        let c = cfg(&(rule(FILLER, "enable", "disable") + &rule(REAL, "enable", "enable")));
        let tg = resolve(&c, Event::Disconnect, &host_with(&[REAL])).unwrap();
        assert!(t(&tg, REAL).enabled);
        // Mirror targets follow.
        let c = cfg(&(rule(PANEL, &format!("mirror:{FILLER}"), "enable")
            + &rule(FILLER, "enable", "enable")));
        let tg = resolve(&c, Event::Connect, &host_with(&[REAL])).unwrap();
        assert_eq!(t(&tg, PANEL).mirror_of.as_deref(), Some(REAL));
    }

    #[test]
    fn unconfigured_displays_are_left_alone() {
        let c = cfg("");
        let tg = resolve(&c, Event::Connect, &host()).unwrap();
        assert!(tg.is_satisfied_by(&host()));
    }

    #[test]
    fn primary_falls_back_when_current_primary_goes_off() {
        let c = cfg(&rule(ASUS, "enable", "disable"));
        let tg = resolve(&c, Event::Disconnect, &host()).unwrap();
        assert!(t(&tg, PANEL).primary);
        assert!(tg.notes.iter().any(|n| n.contains("becomes primary")));
    }

    #[test]
    fn current_primary_kept_if_it_stays_on() {
        let c = cfg(&rule(PANEL, "enable", "enable"));
        let tg = resolve(&c, Event::Connect, &host()).unwrap();
        assert!(t(&tg, ASUS).primary && !t(&tg, PANEL).primary);
        assert!(tg.notes.is_empty());
    }

    #[test]
    fn never_zero_displays_even_via_leave() {
        // Panel already off, ASUS set to disable → nothing left.
        let mut h = host();
        h[0].enabled = false;
        let c = cfg(&rule(ASUS, "enable", "disable"));
        assert_eq!(
            resolve(&c, Event::Disconnect, &h),
            Err(ResolveError::NoDisplayLeft)
        );
    }

    #[test]
    fn mirror_and_primary_moves_to_source() {
        let c = cfg(&(rule(PANEL, &format!("mirror:{ASUS}"), "enable")
            + &rule(ASUS, "enable_primary", "enable")));
        let tg = resolve(&c, Event::Connect, &host()).unwrap();
        assert_eq!(t(&tg, PANEL).mirror_of.as_deref(), Some(ASUS));
        assert!(t(&tg, ASUS).primary);
        assert!(!tg.is_satisfied_by(&host()));

        let mut mirrored = host();
        mirrored[0].mirrored_with = vec![ASUS.into()];
        mirrored[1].mirrored_with = vec![PANEL.into()];
        mirrored[0].primary = true; // Mutter reports primary on every member
        assert!(tg.is_satisfied_by(&mirrored));
    }

    #[test]
    fn mirror_of_disabled_source_falls_back_to_enable() {
        let c =
            cfg(&(rule(PANEL, "enable", &format!("mirror:{ASUS}"))
                + &rule(ASUS, "enable", "enable")));
        let mut h = host();
        h.retain(|d| d.key == PANEL); // ASUS unplugged
        let tg = resolve(&c, Event::Disconnect, &h).unwrap();
        assert_eq!(t(&tg, PANEL).action, Action::Enable);
        assert!(t(&tg, PANEL).mirror_of.is_none());
        assert!(
            tg.notes
                .iter()
                .any(|n| n.contains("not connected; skipped"))
        );
        assert!(
            tg.notes
                .iter()
                .any(|n| n.contains("enabling it on its own"))
        );
    }

    #[test]
    fn builtin_preferred_as_fallback_primary() {
        let mut h = host();
        h.push(disp("connector:DP-1", "DP-1", false, true, false));
        let c = cfg(&rule(ASUS, "enable", "disable"));
        let tg = resolve(&c, Event::Disconnect, &h).unwrap();
        assert!(t(&tg, PANEL).primary);
        assert!(!t(&tg, "connector:DP-1").primary);
    }
}

#[cfg(test)]
mod regression_on_connect_16_12 {
    use super::*;
    use crate::config::Config;

    /// Johnny's failing run: before = panel only (primary), ASUS off.
    /// After the forward apply the state should be panel on + ASUS on primary.
    #[test]
    fn expected_after_state_satisfies_target() {
        let cfg = Config::from_toml(
            r#"
[trigger]
match = [{ vid = "3554", pid = "f58a" }]
[[displays]]
key = "connector:eDP-1"
on_connect = "enable"
on_disconnect = "enable_primary"
[[displays]]
key = "edid:AUS:XG27AQDMG:FAKE00SERIAL"
on_connect = "enable_primary"
on_disconnect = "disable"
"#,
        )
        .unwrap();
        let mk = |key: &str, conn: &str, builtin, enabled, primary| crate::display::Display {
            key: key.into(),
            connector: conn.into(),
            vendor: String::new(),
            model: String::new(),
            serial: None,
            name: String::new(),
            builtin,
            enabled,
            primary,
            current_mode: None,
            preferred_mode: None,
            position: None,
            scale: None,
            mirrored_with: vec![],
        };
        let before = vec![
            mk("connector:eDP-1", "eDP-1", true, true, true),
            mk(
                "edid:AUS:XG27AQDMG:FAKE00SERIAL",
                "HDMI-1",
                false,
                false,
                false,
            ),
        ];
        let t = resolve(&cfg, Event::Connect, &before).unwrap();
        let after = vec![
            mk("connector:eDP-1", "eDP-1", true, true, false),
            mk(
                "edid:AUS:XG27AQDMG:FAKE00SERIAL",
                "HDMI-1",
                false,
                true,
                true,
            ),
        ];
        assert!(t.is_satisfied_by(&after), "{t:#?}");
        // And the state on screen now (panel primary, ASUS on) is NOT the target:
        let now = vec![
            mk("connector:eDP-1", "eDP-1", true, true, true),
            mk(
                "edid:AUS:XG27AQDMG:FAKE00SERIAL",
                "HDMI-1",
                false,
                true,
                false,
            ),
        ];
        assert!(!t.is_satisfied_by(&now));
        let why = t.explain_mismatch(&now);
        assert_eq!(why.len(), 2, "{why:?}");
        assert!(why[1].contains("want on (primary), saw on"), "{why:?}");
        assert!(t.explain_mismatch(&after).is_empty());
    }
}
