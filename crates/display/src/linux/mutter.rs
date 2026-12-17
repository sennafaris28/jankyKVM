//! GNOME backend: `org.gnome.Mutter.DisplayConfig` over the session bus.
//!
//! Signatures checked against the live interface (GNOME Shell 50.1, 16/12/2026):
//! `GetCurrentState() -> (u serial,
//!     a((ssss)a(siiddada{sv})a{sv}) monitors,
//!     a(iiduba(ssss)a{sv}) logical_monitors,
//!     a{sv} properties)`
//! `ApplyMonitorsConfig(u serial, u method, a(iiduba(ssa{sv})) logical_monitors, a{sv} properties)`
//!
//! The D-Bus tuple is converted into small `Raw*` structs first. Mapping to core
//! `Display`s and building the apply call (see `mutter_plan`) are pure
//! functions over those structs, so they're unit-testable without a compositor.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use jankykvm_core::display::{
    Display, Mode, assign_keys, is_meaningful_serial, layout_matches, summarize,
};
use jankykvm_core::profile::Target;
use zbus::zvariant::{OwnedValue, Value};

use super::mutter_plan::{Plan, PropVal, plan, plan_restore};
use crate::{ApplyMode, ApplyReport, DisplayBackend, DisplayError, RestoreReport, Snapshot};

pub(crate) const BUS_NAME: &str = "org.gnome.Mutter.DisplayConfig";
const PATH: &str = "/org/gnome/Mutter/DisplayConfig";

type Props = HashMap<String, OwnedValue>;
type MonitorSpec = (String, String, String, String); // connector, vendor, product, serial
type ModeT = (String, i32, i32, f64, f64, Vec<f64>, Props);
type MonitorT = (MonitorSpec, Vec<ModeT>, Props);
type LogicalT = (i32, i32, f64, u32, bool, Vec<MonitorSpec>, Props);
type StateT = (u32, Vec<MonitorT>, Vec<LogicalT>, Props);
// GetResources: (u serial, a(uxiiiiiuaua{sv}) crtcs, a(uxiausauaua{sv}) outputs,
//                a(uxuudu) modes, i max_w, i max_h)
type CrtcT = (u32, i64, i32, i32, i32, i32, i32, u32, Vec<u32>, Props);
type OutputT = (u32, i64, i32, Vec<u32>, String, Vec<u32>, Vec<u32>, Props);
type ResModeT = (u32, i64, u32, u32, f64, u32);
type ResourcesT = (u32, Vec<CrtcT>, Vec<OutputT>, Vec<ResModeT>, i32, i32);

/// ApplyMonitorsConfig `method` values (Mutter `MetaMonitorsConfigMethod`).
pub(crate) const METHOD_VERIFY: u32 = 0;
/// Applied without GNOME's "Keep these settings?" dialog and not written to
/// monitors.xml. Method 2 (persistent) would pop that dialog on every switch.
pub(crate) const METHOD_TEMPORARY: u32 = 1;

pub(crate) struct Mutter {
    conn: zbus::blocking::Connection,
}

impl Mutter {
    pub(crate) fn new(conn: zbus::blocking::Connection) -> Self {
        Self { conn }
    }

    fn current_state(&self) -> Result<RawState, DisplayError> {
        let reply = self
            .conn
            .call_method(Some(BUS_NAME), PATH, Some(BUS_NAME), "GetCurrentState", &())
            .map_err(|e| DisplayError::ctx("Mutter GetCurrentState", e))?;
        let st: StateT = reply
            .body()
            .deserialize()
            .map_err(|e| DisplayError::ctx("decoding GetCurrentState reply", e))?;
        let mut state = RawState::from_dbus(st);
        // GetCurrentState's per-logical-monitor primary flag can be stale (see
        // `fix_primary`); the per-output flag from GetResources is rebuilt on
        // every apply. If that call fails we keep the logical flags.
        if let Ok(conn) = self.primary_output() {
            state.fix_primary(conn.as_deref());
        }
        Ok(state)
    }

    /// Connector of the output Mutter flags as primary in GetResources.
    fn primary_output(&self) -> Result<Option<String>, DisplayError> {
        let reply = self
            .conn
            .call_method(Some(BUS_NAME), PATH, Some(BUS_NAME), "GetResources", &())
            .map_err(|e| DisplayError::ctx("Mutter GetResources", e))?;
        let res: ResourcesT = reply
            .body()
            .deserialize()
            .map_err(|e| DisplayError::ctx("decoding GetResources reply", e))?;
        Ok(res
            .2
            .into_iter()
            .find(|o| prop::<bool>(&o.7, "primary").unwrap_or(false))
            .map(|o| o.4))
    }

    /// Send the plan with the given method (`METHOD_VERIFY` or `METHOD_TEMPORARY`).
    fn send(&self, p: &Plan, method: u32) -> Result<(), DisplayError> {
        type MonOut<'a> = (String, String, HashMap<&'static str, Value<'a>>);
        let logical: Vec<(i32, i32, f64, u32, bool, Vec<MonOut<'_>>)> = p
            .logical
            .iter()
            .map(|l| {
                let mons = l
                    .monitors
                    .iter()
                    .map(|m| {
                        let props = m
                            .props
                            .iter()
                            .map(|(k, v)| {
                                let v = match v {
                                    PropVal::B(b) => Value::from(*b),
                                    PropVal::U(u) => Value::from(*u),
                                };
                                (*k, v)
                            })
                            .collect();
                        (m.connector.clone(), m.mode_id.clone(), props)
                    })
                    .collect();
                (l.x, l.y, l.scale, l.transform, l.primary, mons)
            })
            .collect();
        let mut props: HashMap<&str, Value<'_>> = HashMap::new();
        if let Some(lm) = p.layout_mode {
            props.insert("layout-mode", Value::from(lm));
        }
        self.conn
            .call_method(
                Some(BUS_NAME),
                PATH,
                Some(BUS_NAME),
                "ApplyMonitorsConfig",
                &(p.serial, method, logical, props),
            )
            .map(|_| ())
            .map_err(|e| DisplayError::ctx("Mutter ApplyMonitorsConfig", e))
    }
}

impl DisplayBackend for Mutter {
    fn name(&self) -> &'static str {
        "GNOME / Mutter D-Bus"
    }

    fn list(&self) -> Result<Vec<Display>, DisplayError> {
        Ok(self.current_state()?.to_displays())
    }

    fn apply(&self, target: &Target, mode: ApplyMode) -> Result<ApplyReport, DisplayError> {
        // Fresh read: the serial must match what the plan was built from.
        let state = self.current_state()?;
        let displays = state.to_displays();
        if target.is_satisfied_by(&displays) {
            return Ok(ApplyReport {
                noop: true,
                call: None,
                notes: target.notes.clone(),
                verified_by_backend: false,
                applied: false,
                confirm_timeline: vec![],
            });
        }
        let p = plan(&state, &displays, target)?;
        let mut notes = target.notes.clone();
        notes.extend(p.notes.iter().cloned());
        // Always show what a real apply sends (temporary); verify mode sends
        // the same config with method 0 instead.
        let call = p.render(METHOD_TEMPORARY);
        let mut report = ApplyReport {
            noop: false,
            call: Some(call),
            notes,
            verified_by_backend: false,
            applied: false,
            confirm_timeline: vec![],
        };
        match mode {
            ApplyMode::DryRun => {}
            ApplyMode::Verify => {
                self.send(&p, METHOD_VERIFY)?;
                // Also prove the undo path: the config that would restore the
                // current layout must be acceptable too.
                let undo = plan_restore(&state, &state)?;
                self.send(&undo, METHOD_VERIFY)
                    .map_err(|e| DisplayError::ctx("rollback config failed verification", e))?;
                report.verified_by_backend = true;
            }
            ApplyMode::Real => {
                self.send(&p, METHOD_TEMPORARY)?;
                let timeout = confirm_timeout(&displays, |d| {
                    target.displays.iter().any(|t| t.key == d.key && t.enabled)
                });
                let w = self.wait_for(timeout, |d| target.is_satisfied_by(d))?;
                if w.ok {
                    report.applied = true;
                    report.confirm_timeline = w.timeline;
                } else {
                    let rb = match self.restore_state(&state) {
                        Ok(r) if r.noop => "layout was already back to the previous one".to_owned(),
                        Ok(_) => "rolled back to the previous layout".to_owned(),
                        Err(e) => format!("ROLLBACK FAILED TOO: {e}"),
                    };
                    return Err(DisplayError(format!(
                        "Mutter accepted the config but the displays didn't reach the target within {}s; {rb}.\n{}",
                        timeout.as_secs(),
                        w.describe(&target.explain_mismatch(&w.last))
                    )));
                }
            }
        }
        Ok(report)
    }

    fn snapshot(&self) -> Result<Snapshot, DisplayError> {
        let state = self.current_state()?;
        Ok(Snapshot::new(state.to_displays(), state))
    }

    fn restore(&self, snap: &Snapshot) -> Result<RestoreReport, DisplayError> {
        let state = snap
            .inner::<RawState>()
            .ok_or_else(|| DisplayError("snapshot is from a different backend".into()))?;
        self.restore_state(state)
    }
}

/// What `wait_for` observed.
#[derive(Default)]
struct WaitOutcome {
    ok: bool,
    polls: u32,
    last: Vec<Display>,
    /// (ms since send, layout summary), one entry per distinct state.
    timeline: Vec<(u128, String)>,
}

impl WaitOutcome {
    fn describe(&self, mismatches: &[String]) -> String {
        let mut s = String::new();
        if !mismatches.is_empty() {
            s += "  last seen vs wanted:\n";
            for m in mismatches {
                s += &format!("    - {m}\n");
            }
        }
        s += &format!(
            "  states seen over {} polls ({} distinct):\n",
            self.polls,
            self.timeline.len()
        );
        for (ms, sum) in &self.timeline {
            s += &format!("    +{ms:>5}ms  {sum}\n");
        }
        s
    }
}

/// How long to wait for Mutter's state to reflect an applied config.
/// Normal case: only existing outputs change.
const CONFIRM_TIMEOUT: Duration = Duration::from_secs(3);
/// When an output goes off → on: the monitor has to wake and the link has to
/// train. On the dev laptop (amdgpu + ASUS XG27AQDMG over HDMI) this took
/// longer than 3 s on 16/12/2026, so the first real on_connect rolled back.
const CONFIRM_TIMEOUT_WAKE: Duration = Duration::from_secs(12);

/// Pick the confirm window: longer if any display is off in `before` and on in `after`.
fn confirm_timeout(before: &[Display], turns_on: impl Fn(&Display) -> bool) -> Duration {
    if before.iter().any(|d| !d.enabled && turns_on(d)) {
        CONFIRM_TIMEOUT_WAKE
    } else {
        CONFIRM_TIMEOUT
    }
}
const CONFIRM_POLL: Duration = Duration::from_millis(100);

impl Mutter {
    /// Poll the state until `ok` holds or `timeout` passes, recording every
    /// distinct state seen so a failure can say what actually happened.
    fn wait_for(
        &self,
        timeout: Duration,
        ok: impl Fn(&[Display]) -> bool,
    ) -> Result<WaitOutcome, DisplayError> {
        let start = Instant::now();
        let deadline = start + timeout;
        let mut out = WaitOutcome::default();
        loop {
            let ds = self.current_state()?.to_displays();
            out.polls += 1;
            let sum = summarize(&ds);
            if out.timeline.last().is_none_or(|(_, s)| *s != sum) {
                out.timeline.push((start.elapsed().as_millis(), sum));
            }
            let done = ok(&ds);
            out.last = ds;
            if done {
                out.ok = true;
                return Ok(out);
            }
            if Instant::now() >= deadline {
                return Ok(out);
            }
            std::thread::sleep(CONFIRM_POLL);
        }
    }

    fn restore_state(&self, snap: &RawState) -> Result<RestoreReport, DisplayError> {
        let want = snap.to_displays();
        let now = self.current_state()?;
        if layout_matches(&want, &now.to_displays()) {
            return Ok(RestoreReport {
                noop: true,
                notes: vec![],
            });
        }
        let p = plan_restore(snap, &now)?;
        self.send(&p, METHOD_TEMPORARY)?;
        let timeout = confirm_timeout(&now.to_displays(), |d| {
            want.iter().any(|x| x.key == d.key && x.enabled)
        });
        let w = self.wait_for(timeout, |d| layout_matches(&want, d))?;
        if !w.ok {
            return Err(DisplayError(format!(
                "restore was sent but the layout didn't come back as before.\n  wanted: {}\n{}",
                summarize(&want),
                w.describe(&[])
            )));
        }
        Ok(RestoreReport {
            noop: false,
            notes: p.notes,
        })
    }
}

// ---- raw model -------------------------------------------------------------

#[derive(Debug, Clone)]
pub(crate) struct RawMode {
    pub id: String,
    pub width: i32,
    pub height: i32,
    pub refresh: f64,
    pub preferred_scale: f64,
    pub supported_scales: Vec<f64>,
    pub current: bool,
    pub preferred: bool,
    /// `+vrr` variant (`refresh-rate-mode = variable`).
    pub variable: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct RawMonitor {
    pub connector: String,
    pub vendor: String,
    pub product: String,
    pub serial: String,
    pub modes: Vec<RawMode>,
    pub builtin: bool,
    pub display_name: String,
    /// Current per-monitor settings, passed back on apply so a switch doesn't
    /// reset them (Mutter applies defaults for omitted keys).
    pub underscanning: Option<bool>,
    pub color_mode: Option<u32>,
    pub rgb_range: Option<u32>,
}

#[derive(Debug, Clone)]
pub(crate) struct RawLogical {
    pub x: i32,
    pub y: i32,
    pub scale: f64,
    pub transform: u32,
    pub primary: bool,
    /// Connectors in this logical monitor (>1 = mirrored).
    pub connectors: Vec<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct RawState {
    pub serial: u32,
    pub monitors: Vec<RawMonitor>,
    pub logical: Vec<RawLogical>,
    /// 1 = logical (sizes are mode/scale), 2 = physical. `None` if not reported.
    pub layout_mode: Option<u32>,
    pub supports_changing_layout_mode: bool,
}

fn prop<'a, T>(p: &'a Props, k: &str) -> Option<T>
where
    T: TryFrom<&'a Value<'a>>,
    <T as TryFrom<&'a Value<'a>>>::Error: Into<zbus::zvariant::Error>,
{
    p.get(k).and_then(|v| v.downcast_ref::<T>().ok())
}

impl RawState {
    fn from_dbus((serial, monitors, logical, props): StateT) -> Self {
        let monitors = monitors
            .into_iter()
            .map(
                |((connector, vendor, product, serial), modes, p)| RawMonitor {
                    builtin: prop::<bool>(&p, "is-builtin").unwrap_or(false),
                    display_name: prop::<&str>(&p, "display-name")
                        .unwrap_or_default()
                        .to_owned(),
                    underscanning: prop::<bool>(&p, "is-underscanning"),
                    color_mode: prop::<u32>(&p, "color-mode"),
                    rgb_range: prop::<u32>(&p, "rgb-range"),
                    modes: modes
                        .into_iter()
                        .map(|(id, width, height, refresh, pscale, scales, mp)| RawMode {
                            current: prop::<bool>(&mp, "is-current").unwrap_or(false),
                            preferred: prop::<bool>(&mp, "is-preferred").unwrap_or(false),
                            variable: prop::<&str>(&mp, "refresh-rate-mode") == Some("variable"),
                            id,
                            width,
                            height,
                            refresh,
                            preferred_scale: pscale,
                            supported_scales: scales,
                        })
                        .collect(),
                    connector,
                    vendor,
                    product,
                    serial,
                },
            )
            .collect();
        let logical = logical
            .into_iter()
            .map(|(x, y, scale, transform, primary, specs, _p)| RawLogical {
                x,
                y,
                scale,
                transform,
                primary,
                connectors: specs.into_iter().map(|s| s.0).collect(),
            })
            .collect();
        RawState {
            serial,
            monitors,
            logical,
            layout_mode: prop::<u32>(&props, "layout-mode"),
            supports_changing_layout_mode: prop::<bool>(&props, "supports-changing-layout-mode")
                .unwrap_or(false),
        }
    }

    /// Correct the logical monitors' primary flags.
    ///
    /// Mutter 50.1 bug: `meta_logical_monitor_make_primary` only ever sets
    /// `is_primary = TRUE` and nothing clears it, while `rebuild_logical_monitors`
    /// reuses old logical monitor objects when they still fit. After moving the
    /// primary to a newly enabled screen, the old primary keeps its flag and
    /// GetCurrentState reports two primaries (seen live 16/12/2026). The output
    /// flag from GetResources is reset on every apply, so it decides.
    ///
    /// `primary_connector = None` (no output flagged): if several logical
    /// monitors claim primary, keep only the first so a snapshot never carries
    /// two primaries into a restore (Mutter would reject it).
    pub(crate) fn fix_primary(&mut self, primary_connector: Option<&str>) {
        let truth = primary_connector.and_then(|c| {
            self.logical
                .iter()
                .position(|l| l.connectors.iter().any(|x| x == c))
        });
        let keep = truth.or_else(|| self.logical.iter().position(|l| l.primary));
        for (i, l) in self.logical.iter_mut().enumerate() {
            l.primary = Some(i) == keep;
        }
    }

    pub(crate) fn logical_of(&self, connector: &str) -> Option<&RawLogical> {
        self.logical
            .iter()
            .find(|l| l.connectors.iter().any(|c| c == connector))
    }

    pub(crate) fn monitor(&self, connector: &str) -> Option<&RawMonitor> {
        self.monitors.iter().find(|m| m.connector == connector)
    }

    /// Pure mapping to core displays. A monitor is enabled iff it belongs to a
    /// logical monitor (Mutter's definition); position/scale/primary come from it.
    pub(crate) fn to_displays(&self) -> Vec<Display> {
        let to_mode = |m: &RawMode| Mode {
            width: u32::try_from(m.width).unwrap_or(0),
            height: u32::try_from(m.height).unwrap_or(0),
            refresh_hz: m.refresh,
        };
        let mut out: Vec<Display> = self
            .monitors
            .iter()
            .map(|m| {
                let lm = self.logical_of(&m.connector);
                Display {
                    key: String::new(),
                    connector: m.connector.clone(),
                    vendor: m.vendor.clone(),
                    model: m.product.clone(),
                    serial: Some(m.serial.clone()).filter(|s| is_meaningful_serial(s)),
                    name: if m.display_name.is_empty() {
                        m.connector.clone()
                    } else {
                        m.display_name.clone()
                    },
                    builtin: m.builtin,
                    enabled: lm.is_some(),
                    primary: lm.is_some_and(|l| l.primary),
                    current_mode: lm.and(m.modes.iter().find(|x| x.current)).map(to_mode),
                    preferred_mode: m.modes.iter().find(|x| x.preferred).map(to_mode),
                    position: lm.map(|l| (l.x, l.y)),
                    scale: lm.map(|l| l.scale),
                    mirrored_with: vec![],
                }
            })
            .collect();
        assign_keys(&mut out);

        // Mirroring: other members of the same logical monitor, by key.
        let key_of: HashMap<String, String> = out
            .iter()
            .map(|d| (d.connector.clone(), d.key.clone()))
            .collect();
        for d in &mut out {
            if let Some(l) = self.logical_of(&d.connector) {
                d.mirrored_with = l
                    .connectors
                    .iter()
                    .filter(|c| **c != d.connector)
                    .filter_map(|c| key_of.get(c).cloned())
                    .collect();
            }
        }
        out
    }
}

/// Shared fixtures for this module's and the planner's tests.
#[cfg(test)]
pub(crate) mod fixtures {
    use super::*;

    const SCALES: [f64; 6] = [
        1.0,
        1.25,
        1.333_333_373_069_763_2,
        1.5,
        1.666_666_626_930_236_8,
        2.0,
    ];

    pub fn mode(id: &str, w: i32, h: i32, r: f64, cur: bool, pref: bool) -> RawMode {
        RawMode {
            id: id.into(),
            width: w,
            height: h,
            refresh: r,
            preferred_scale: 1.0,
            supported_scales: SCALES.to_vec(),
            current: cur,
            preferred: pref,
            variable: false,
        }
    }

    pub fn mon(
        conn: &str,
        v: &str,
        p: &str,
        s: &str,
        builtin: bool,
        modes: Vec<RawMode>,
    ) -> RawMonitor {
        RawMonitor {
            connector: conn.into(),
            vendor: v.into(),
            product: p.into(),
            serial: s.into(),
            modes,
            builtin,
            display_name: String::new(),
            underscanning: Some(false),
            color_mode: Some(0),
            rgb_range: Some(1),
        }
    }

    pub fn logical(x: i32, y: i32, primary: bool, conns: &[&str]) -> RawLogical {
        RawLogical {
            x,
            y,
            scale: 1.0,
            transform: 0,
            primary,
            connectors: conns.iter().map(|c| (*c).to_owned()).collect(),
        }
    }

    /// The live GetCurrentState on Johnny's laptop, 16/12/2026 (trimmed mode lists).
    pub fn this_host() -> RawState {
        let mut vrr = mode("1920x1200@60.003+vrr", 1920, 1200, 60.003, false, false);
        vrr.variable = true;
        RawState {
            serial: 8,
            monitors: vec![
                mon(
                    "eDP-1",
                    "LEN",
                    "0x41c6",
                    "0x00000000",
                    true,
                    vec![
                        mode("1920x1200@60.003", 1920, 1200, 60.003, true, true),
                        vrr,
                        mode("1280x720@60.003+vrr", 1280, 720, 60.003, false, false),
                    ],
                ),
                mon(
                    "HDMI-1",
                    "AUS",
                    "XG27AQDMG",
                    "FAKE00SERIAL",
                    false,
                    vec![
                        mode("2560x1440@119.998", 2560, 1440, 119.998, true, false),
                        mode("2560x1440@59.951", 2560, 1440, 59.951, false, true),
                        mode("1920x1080@60.000", 1920, 1080, 60.0, false, false),
                        mode("1280x720@60.000", 1280, 720, 60.0, false, false),
                    ],
                ),
            ],
            logical: vec![
                logical(1920, 0, true, &["HDMI-1"]),
                logical(0, 0, false, &["eDP-1"]),
            ],
            layout_mode: Some(1),
            supports_changing_layout_mode: true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fixtures::*;
    use super::{CONFIRM_TIMEOUT, CONFIRM_TIMEOUT_WAKE, confirm_timeout};
    use jankykvm_core::config::{Config, Event};
    use jankykvm_core::profile::resolve;

    /// The exact state from Johnny's apply.log, 16/12/2026: on_connect landed
    /// in 5 ms but Mutter reported both logical monitors as primary.
    #[test]
    fn stale_double_primary_is_corrected_from_output_flag() {
        let mut s = this_host();
        s.logical = vec![
            logical(0, 0, true, &["eDP-1"]), // stale flag, reused object
            logical(1920, 0, true, &["HDMI-1"]),
        ];
        let before = s.to_displays();
        assert!(before[0].primary && before[1].primary, "reproduces the bug");

        s.fix_primary(Some("HDMI-1"));
        let d = s.to_displays();
        assert!(!d[0].primary, "panel's stale flag cleared");
        assert!(d[1].primary);

        // And with the fix, Johnny's on_connect target counts as reached.
        let cfg = Config::from_toml(
            "[trigger]\nmatch = [{ vid = \"3554\", pid = \"f58a\" }]\n\
             [[displays]]\nkey = \"connector:eDP-1\"\non_connect = \"enable\"\n\
             [[displays]]\nkey = \"edid:AUS:XG27AQDMG:FAKE00SERIAL\"\non_connect = \"enable_primary\"\n",
        )
        .unwrap();
        let t = resolve(&cfg, Event::Connect, &before).unwrap();
        assert!(
            !t.is_satisfied_by(&before),
            "unfixed state fails the check (the bug)"
        );
        assert!(t.is_satisfied_by(&d), "fixed state passes");

        // No output flagged: keep only the first claimant, never two.
        let mut s2 = this_host();
        s2.logical = vec![
            logical(0, 0, true, &["eDP-1"]),
            logical(1920, 0, true, &["HDMI-1"]),
        ];
        s2.fix_primary(None);
        assert_eq!(s2.to_displays().iter().filter(|d| d.primary).count(), 1);
    }

    #[test]
    fn longer_confirm_window_only_when_a_display_wakes() {
        let mut s = this_host();
        s.logical.retain(|l| l.connectors[0] == "eDP-1"); // ASUS off
        let before = s.to_displays();
        // on_connect turns the ASUS on → long window.
        assert_eq!(confirm_timeout(&before, |_| true), CONFIRM_TIMEOUT_WAKE);
        // Nothing turns on (e.g. only the panel changes) → normal window.
        assert_eq!(
            confirm_timeout(&before, |d| d.connector == "eDP-1"),
            CONFIRM_TIMEOUT
        );
        // Everything already on → normal window.
        assert_eq!(
            confirm_timeout(&this_host().to_displays(), |_| true),
            CONFIRM_TIMEOUT
        );
    }

    #[test]
    fn maps_live_layout() {
        let d = this_host().to_displays();
        assert_eq!(d.len(), 2);
        let (edp, hdmi) = (&d[0], &d[1]);
        assert_eq!(edp.key, "connector:eDP-1");
        assert!(edp.builtin && edp.enabled && !edp.primary);
        assert_eq!(edp.serial, None);
        assert_eq!(hdmi.key, "edid:AUS:XG27AQDMG:FAKE00SERIAL");
        assert!(hdmi.primary);
        assert_eq!(hdmi.position, Some((1920, 0)));
        assert_eq!(
            hdmi.current_mode.as_ref().unwrap().to_string(),
            "2560x1440@120.00"
        );
        assert_eq!(hdmi.preferred_mode.as_ref().unwrap().refresh_hz, 59.951);
    }

    #[test]
    fn disabled_monitor_has_no_mode_or_position() {
        let mut s = this_host();
        s.logical.retain(|l| l.connectors[0] != "eDP-1");
        let d = s.to_displays();
        assert!(!d[0].enabled);
        assert_eq!(d[0].state_label(), "off");
        assert_eq!(d[0].current_mode, None);
        assert_eq!(d[0].position, None);
        assert!(d[0].preferred_mode.is_some());
    }

    #[test]
    fn two_identical_externals_are_two_rows() {
        let mut s = this_host();
        let m = s.monitors[1].modes.clone();
        s.monitors
            .push(mon("DP-1", "DEL", "U2720Q", "0", false, m.clone()));
        s.monitors.push(mon("DP-2", "DEL", "U2720Q", "0", false, m));
        let d = s.to_displays();
        assert_eq!(d.len(), 4);
        assert_eq!(d[2].key, "connector:DP-1");
        assert_eq!(d[3].key, "connector:DP-2");
    }

    #[test]
    fn mirrored_monitors_point_at_each_other() {
        let mut s = this_host();
        s.logical = vec![logical(0, 0, true, &["eDP-1", "HDMI-1"])];
        let d = s.to_displays();
        assert_eq!(d[0].mirrored_with, vec![d[1].key.clone()]);
        assert_eq!(d[1].mirrored_with, vec![d[0].key.clone()]);
        assert!(d[0].primary && d[1].primary);
    }
}
