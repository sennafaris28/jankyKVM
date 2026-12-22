//! In-memory [`DisplayBackend`] for tests and the soak harness. Never touches
//! the OS. Optional per-apply delay plus counters, so tests can check
//! single-flight (never two applies at once) and apply counts.

use crate::{ApplyMode, ApplyReport, DisplayBackend, DisplayError, RestoreReport, Snapshot};
use jankykvm_core::display::{Display, Mode};
use jankykvm_core::profile::Target;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

pub struct MockDisplayBackend {
    state: Mutex<Vec<Display>>,
    pub apply_delay: Duration,
    /// Real applies that actually changed something.
    pub applies: AtomicUsize,
    in_flight: AtomicUsize,
    /// Highest number of applies seen running at the same time.
    pub max_in_flight: AtomicUsize,
}

impl MockDisplayBackend {
    pub fn new(displays: Vec<Display>) -> Self {
        Self {
            state: Mutex::new(displays),
            apply_delay: Duration::ZERO,
            applies: AtomicUsize::new(0),
            in_flight: AtomicUsize::new(0),
            max_in_flight: AtomicUsize::new(0),
        }
    }

    /// A laptop panel (`connector:eDP-1`) plus one external (`edid:MOCK:EXT:1`), both on.
    pub fn laptop_plus_external() -> Self {
        let d = |key: &str, conn: &str, builtin: bool, x: i32, primary: bool| Display {
            key: key.into(),
            connector: conn.into(),
            vendor: "MOCK".into(),
            model: conn.into(),
            serial: None,
            name: conn.into(),
            builtin,
            enabled: true,
            primary,
            current_mode: Some(Mode {
                width: 1920,
                height: 1080,
                refresh_hz: 60.0,
            }),
            preferred_mode: Some(Mode {
                width: 1920,
                height: 1080,
                refresh_hz: 60.0,
            }),
            position: Some((x, 0)),
            scale: Some(1.0),
            mirrored_with: vec![],
        };
        Self::new(vec![
            d("connector:eDP-1", "eDP-1", true, 0, true),
            d("edid:MOCK:EXT:1", "HDMI-1", false, 1920, false),
        ])
    }

    /// Replace the display list (simulates a hotplug or an outside change).
    pub fn set_state(&self, displays: Vec<Display>) {
        *self.lock() = displays;
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<Display>> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }
}

impl DisplayBackend for MockDisplayBackend {
    fn name(&self) -> &'static str {
        "mock"
    }

    fn list(&self) -> Result<Vec<Display>, DisplayError> {
        Ok(self.lock().clone())
    }

    fn apply(&self, target: &Target, mode: ApplyMode) -> Result<ApplyReport, DisplayError> {
        let mut report = ApplyReport {
            noop: target.is_satisfied_by(&self.lock()),
            call: None,
            notes: vec![],
            verified_by_backend: false,
            applied: false,
            confirm_timeline: vec![],
        };
        if report.noop || mode != ApplyMode::Real {
            return Ok(report);
        }
        let now = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
        self.max_in_flight.fetch_max(now, Ordering::SeqCst);
        std::thread::sleep(self.apply_delay);
        {
            let mut st = self.lock();
            let mut x = 0;
            for d in st.iter_mut() {
                let Some(t) = target.displays.iter().find(|t| t.key == d.key) else {
                    continue;
                };
                d.enabled = t.enabled;
                d.primary = t.enabled && t.primary;
                d.current_mode = t.enabled.then(|| d.preferred_mode.clone()).flatten();
                d.scale = t.enabled.then_some(1.0);
                d.position = t.enabled.then_some((x, 0));
                d.mirrored_with.clear();
                if t.enabled {
                    x += 1920;
                }
            }
        }
        self.in_flight.fetch_sub(1, Ordering::SeqCst);
        self.applies.fetch_add(1, Ordering::SeqCst);
        report.applied = true;
        Ok(report)
    }

    fn snapshot(&self) -> Result<Snapshot, DisplayError> {
        let ds = self.lock().clone();
        Ok(Snapshot::new(ds.clone(), ds))
    }

    fn restore(&self, snap: &Snapshot) -> Result<RestoreReport, DisplayError> {
        let old: &Vec<Display> = snap
            .inner()
            .ok_or_else(|| DisplayError("not a mock snapshot".into()))?;
        let mut st = self.lock();
        let noop = *st == *old;
        *st = old.clone();
        Ok(RestoreReport {
            noop,
            notes: vec![],
        })
    }
}
