//! The daemon's decision logic, with no I/O except the lock probe, so every
//! gate can be unit-tested with synthetic time.
//!
//! **Level-triggered.** USB events only mean "something changed, look again".
//! After the debounce, the pipeline asks "is any trigger device present now?"
//! and compares that with the presence it last acted on. A replug inside the
//! debounce window, or a resume that re-enumerates the dongle, ends up
//! "unchanged" and does nothing. Only a real change becomes one apply.
//!
//! Order of gates for a pending change (re-checked at every wake-up):
//! debounce → presence changed? → asleep? → resume hold-off → rate-limit
//! tripped? → session locked? → settle delay → rate limit → act.

use jankykvm_core::config::{Config, Event};
use jankykvm_core::usb::{UsbDevice, UsbEvent};
use serde::Serialize;
use std::collections::VecDeque;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Is the user's session locked? (logind `LockedHint` on Linux.)
pub trait SessionProbe {
    fn locked(&self) -> Result<bool, String>;
}

/// Never locked. Tests, and `skip_while_locked = false`.
pub struct NeverLocked;
impl SessionProbe for NeverLocked {
    fn locked(&self) -> Result<bool, String> {
        Ok(false)
    }
}

/// How often to re-check while waiting for an unlock.
pub const LOCK_RECHECK: Duration = Duration::from_secs(2);
const RATE_WINDOW: Duration = Duration::from_secs(60);
const LATENCY_SAMPLES: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// Nothing pending; sleep until the next message.
    Idle,
    /// Something pending; poll again at this time (or on the next message).
    WaitUntil(Instant),
    /// Apply this profile now. `since` = first event of the burst (latency).
    Act {
        event: Event,
        present: bool,
        since: Instant,
    },
}

#[derive(Debug, Clone, Copy)]
struct Pending {
    first: Instant,
    last: Instant,
    settle_until: Option<Instant>,
    /// Re-apply even if trigger presence is unchanged: a configured monitor
    /// was plugged in, and the OS turned it on with its own idea of a layout.
    force: bool,
}

/// Result of one apply, as the pipeline needs to know it.
#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    /// Displays already matched the profile; nothing was sent.
    Noop,
    Applied,
    /// Sent but not confirmed (the backend rolled back), or the backend errored.
    Failed(String),
    /// Refused before anything was sent (e.g. would leave no display on).
    Refused(String),
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct Counters {
    /// Every USB connect/disconnect seen.
    pub usb_events: u64,
    /// Events from a trigger device.
    pub trigger_events: u64,
    /// Bursts that ended with trigger presence unchanged (flaps, replugs).
    pub collapsed: u64,
    pub applies_ok: u64,
    pub applies_noop: u64,
    pub applies_failed: u64,
    pub applies_refused: u64,
    /// Changes dropped because the rate limit had tripped.
    pub dropped_rate_limited: u64,
    /// Times a change had to wait for the session to unlock.
    pub waited_for_unlock: u64,
    /// Times a change had to wait out the post-resume hold-off.
    pub waited_for_resume: u64,
    /// Configured monitors seen plugged in (each one re-checks the layout).
    pub monitor_hotplugs: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct LastApply {
    pub at_unix: u64,
    pub profile: &'static str,
    pub result: String,
    pub latency_ms: u64,
}

pub struct Pipeline {
    cfg: Config,
    devices: Vec<UsbDevice>,
    last_presence: bool,
    pending: Option<Pending>,
    sleeping: bool,
    resumed_at: Option<Instant>,
    applies: VecDeque<Instant>,
    tripped: bool,
    rate_window: Duration,
    /// Which wait we last logged, so a 2 s re-check loop logs once.
    waiting: Option<&'static str>,
    pub counters: Counters,
    pub last_event: Option<String>,
    pub last_apply: Option<LastApply>,
    latencies_ms: VecDeque<u64>,
    /// Log lines for the caller to emit.
    pub log: Vec<String>,
}

pub fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

impl Pipeline {
    /// `devices`: what's connected at start. The daemon doesn't act on startup
    /// state, only on changes from it.
    pub fn new(cfg: Config, devices: Vec<UsbDevice>) -> Self {
        let mut p = Self {
            cfg,
            devices,
            last_presence: false,
            pending: None,
            sleeping: false,
            resumed_at: None,
            applies: VecDeque::new(),
            tripped: false,
            rate_window: RATE_WINDOW,
            waiting: None,
            counters: Counters::default(),
            last_event: None,
            last_apply: None,
            latencies_ms: VecDeque::new(),
            log: Vec::new(),
        };
        p.last_presence = p.present();
        p
    }

    pub fn config(&self) -> &Config {
        &self.cfg
    }

    /// Any trigger device connected right now?
    pub fn present(&self) -> bool {
        self.devices.iter().any(|d| self.cfg.matches(d))
    }

    /// Soak harness only: shrink the rate-limit window so thousands of
    /// synthetic cycles per minute don't trip it. Production always uses 60 s.
    #[doc(hidden)]
    pub fn set_rate_window_for_soak(&mut self, d: Duration) {
        self.rate_window = d;
    }

    pub fn tripped(&self) -> bool {
        self.tripped
    }

    /// Short state for `stats`.
    pub fn state(&self, now: Instant) -> &'static str {
        if self.tripped {
            "rate-limited (stopped; reload to resume)"
        } else if self.sleeping {
            "asleep"
        } else if self.pending.is_none() {
            "idle"
        } else if self.in_hold_off(now).is_some() {
            "resume hold-off"
        } else if self.waiting == Some("lock") {
            "waiting for unlock"
        } else {
            "pending"
        }
    }

    /// A USB event plus the device list right after it.
    pub fn on_usb(&mut self, now: Instant, ev: &UsbEvent, devices: Vec<UsbDevice>) {
        self.devices = devices;
        self.counters.usb_events += 1;
        if !self.cfg.matches(ev.device()) {
            return;
        }
        self.counters.trigger_events += 1;
        let d = ev.device();
        let what = match ev {
            UsbEvent::Connected(_) => "connected",
            UsbEvent::Disconnected(_) => "disconnected",
        };
        let desc = format!("trigger {} {what} at {}", d.vid_pid(), d.location());
        self.log.push(desc.clone());
        self.last_event = Some(format!("{} {desc}", unix_now()));
        let first = self.pending.map_or(now, |p| p.first);
        let force = self.pending.is_some_and(|p| p.force);
        self.pending = Some(Pending {
            first,
            last: now,
            settle_until: None,
            force,
        });
    }

    /// Configured monitors (their labels) just showed up. The OS (GNOME,
    /// Windows) turns a newly plugged monitor on with its own remembered
    /// layout, which may not be the profile for the trigger's current
    /// state; re-apply that profile through the usual gates.
    pub fn on_monitors_added(&mut self, now: Instant, labels: &[String]) {
        if labels.is_empty() {
            return;
        }
        self.counters.monitor_hotplugs += 1;
        let profile = if self.last_presence {
            "on_connect"
        } else {
            "on_disconnect"
        };
        self.log.push(format!(
            "monitor plugged in: {}; re-checking the {profile} layout",
            labels.join(", ")
        ));
        let first = self.pending.map_or(now, |p| p.first);
        self.pending = Some(Pending {
            first,
            last: now,
            settle_until: None,
            force: true,
        });
    }

    pub fn sleeping(&self) -> bool {
        self.sleeping
    }

    /// logind `PrepareForSleep`: `true` = going to sleep, `false` = resumed.
    pub fn on_sleep(&mut self, now: Instant, going_to_sleep: bool) {
        self.sleeping = going_to_sleep;
        if going_to_sleep {
            self.log.push("going to sleep; holding all changes".into());
            if let Some(p) = &mut self.pending {
                p.settle_until = None;
            }
        } else {
            self.resumed_at = Some(now);
            self.log.push(format!(
                "resumed; ignoring trigger changes for {}s",
                self.cfg.safety.hold_off_after_resume_s
            ));
            // Whatever happened while asleep is re-evaluated after the hold-off.
            if self.present() != self.last_presence && self.pending.is_none() {
                self.pending = Some(Pending {
                    first: now,
                    last: now,
                    settle_until: None,
                    force: false,
                });
            }
        }
    }

    /// New config: replaces the old one, clears the rate limiter, and adopts
    /// the current presence without acting on it.
    pub fn reload(&mut self, cfg: Config) {
        self.cfg = cfg;
        self.tripped = false;
        self.applies.clear();
        self.pending = None;
        self.waiting = None;
        self.last_presence = self.present();
    }

    fn in_hold_off(&self, now: Instant) -> Option<Instant> {
        let end = self.resumed_at? + Duration::from_secs(self.cfg.safety.hold_off_after_resume_s);
        (now < end).then_some(end)
    }

    fn wait(&mut self, why: &'static str, msg: impl FnOnce() -> String) {
        if self.waiting != Some(why) {
            self.waiting = Some(why);
            self.log.push(msg());
            match why {
                "lock" => self.counters.waited_for_unlock += 1,
                "resume" => self.counters.waited_for_resume += 1,
                _ => {}
            }
        }
    }

    pub fn poll(&mut self, now: Instant, probe: &dyn SessionProbe) -> Step {
        let Some(p) = self.pending else {
            return Step::Idle;
        };
        let t = &self.cfg.trigger;
        let debounce_end = p.last + Duration::from_millis(t.debounce_ms);
        if now < debounce_end {
            return Step::WaitUntil(debounce_end);
        }
        let present = self.present();
        if present == self.last_presence && !p.force {
            self.pending = None;
            self.waiting = None;
            self.counters.collapsed += 1;
            self.log.push(format!(
                "trigger {} again, same as before; nothing to do",
                if present { "present" } else { "absent" }
            ));
            return Step::Idle;
        }
        if self.sleeping {
            return Step::Idle; // the resume message wakes us
        }
        if let Some(end) = self.in_hold_off(now) {
            self.wait("resume", || {
                "change pending; waiting out the post-resume hold-off".to_owned()
            });
            return Step::WaitUntil(end);
        }
        if self.tripped {
            self.pending = None;
            self.last_presence = present;
            self.counters.dropped_rate_limited += 1;
            self.log.push(
                "ERROR: rate limit tripped earlier; ignoring this change (run `jankykvm reload` to resume)"
                    .into(),
            );
            return Step::Idle;
        }
        if self.cfg.safety.skip_while_locked {
            match probe.locked() {
                Ok(false) => {
                    if self.waiting == Some("lock") {
                        self.log.push("session unlocked; continuing".into());
                    }
                }
                Ok(true) => {
                    self.wait("lock", || {
                        "session is locked; will switch after unlock".to_owned()
                    });
                    return Step::WaitUntil(now + LOCK_RECHECK);
                }
                Err(e) => {
                    // Fail closed: if we can't tell, treat it as locked.
                    self.wait("lock", || {
                        format!("can't read the lock state ({e}); holding the change")
                    });
                    return Step::WaitUntil(now + LOCK_RECHECK);
                }
            }
        }
        self.waiting = None;
        let settle_until = *self
            .pending
            .as_mut()
            .expect("checked above")
            .settle_until
            .get_or_insert(now + Duration::from_millis(t.settle_ms));
        if now < settle_until {
            return Step::WaitUntil(settle_until);
        }
        while self
            .applies
            .front()
            .is_some_and(|a| now.duration_since(*a) >= self.rate_window)
        {
            self.applies.pop_front();
        }
        if self.applies.len() >= self.cfg.safety.max_applies_per_minute as usize {
            self.tripped = true;
            self.pending = None;
            self.last_presence = present;
            self.counters.dropped_rate_limited += 1;
            self.log.push(format!(
                "ERROR: {} display changes in the last minute (limit {}); STOPPED switching. \
                 Check the cable/dock, then run `jankykvm reload` or restart the daemon",
                self.applies.len(),
                self.cfg.safety.max_applies_per_minute
            ));
            return Step::Idle;
        }
        self.pending = None;
        Step::Act {
            event: if present {
                Event::Connect
            } else {
                Event::Disconnect
            },
            present,
            since: p.first,
        }
    }

    /// Is `present` (from an `Act` not yet [`finished`](Self::finished)) news,
    /// i.e. was the trigger itself plugged in or out?
    pub fn presence_changed(&self, present: bool) -> bool {
        present != self.last_presence
    }

    /// Record the result of an `Act`.
    pub fn finished(
        &mut self,
        now: Instant,
        event: Event,
        present: bool,
        since: Instant,
        o: &Outcome,
    ) {
        self.last_presence = present;
        let latency = u64::try_from(now.duration_since(since).as_millis()).unwrap_or(u64::MAX);
        let result = match o {
            Outcome::Noop => {
                self.counters.applies_noop += 1;
                "already in target state".to_owned()
            }
            Outcome::Applied => {
                self.counters.applies_ok += 1;
                self.applies.push_back(now);
                "applied and confirmed".to_owned()
            }
            Outcome::Failed(e) => {
                self.counters.applies_failed += 1;
                self.applies.push_back(now);
                format!("FAILED: {e}")
            }
            Outcome::Refused(e) => {
                self.counters.applies_refused += 1;
                format!("refused: {e}")
            }
        };
        if matches!(o, Outcome::Applied | Outcome::Noop) {
            if self.latencies_ms.len() == LATENCY_SAMPLES {
                self.latencies_ms.pop_front();
            }
            self.latencies_ms.push_back(latency);
        }
        self.log.push(format!(
            "{}: {result} ({latency} ms after first event)",
            event.name()
        ));
        self.last_apply = Some(LastApply {
            at_unix: unix_now(),
            profile: event.name(),
            result,
            latency_ms: latency,
        });
    }

    /// (p50, p95, max) event→apply latency in ms, over the last 256 applies.
    pub fn latency(&self) -> Option<(u64, u64, u64)> {
        if self.latencies_ms.is_empty() {
            return None;
        }
        let mut v: Vec<u64> = self.latencies_ms.iter().copied().collect();
        v.sort_unstable();
        let at = |q: f64| v[((v.len() - 1) as f64 * q).round() as usize];
        Some((at(0.5), at(0.95), *v.last().expect("non-empty")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    fn cfg(debounce: u64, settle: u64, max: u32) -> Config {
        Config::from_toml(&format!(
            "[trigger]\nmatch = [{{ vid = \"3554\", pid = \"f58a\" }}]\ndebounce_ms = {debounce}\nsettle_ms = {settle}\n\
             [safety]\nhold_off_after_resume_s = 20\nmax_applies_per_minute = {max}\n"
        ))
        .unwrap()
    }

    fn dongle() -> UsbDevice {
        UsbDevice {
            vid: 0x3554,
            pid: 0xf58a,
            serial: None,
            manufacturer: None,
            product: None,
            bus: "1".into(),
            port_chain: vec![1, 4],
            address: 9,
            class: 0,
            interface_classes: vec![3],
        }
    }

    fn other() -> UsbDevice {
        UsbDevice {
            vid: 0x046d,
            pid: 0xc52b,
            ..dongle()
        }
    }

    fn plug(p: &mut Pipeline, t: Instant) {
        p.on_usb(t, &UsbEvent::Connected(dongle()), vec![dongle()]);
    }
    fn unplug(p: &mut Pipeline, t: Instant) {
        p.on_usb(t, &UsbEvent::Disconnected(dongle()), vec![]);
    }
    fn ms(t0: Instant, n: u64) -> Instant {
        t0 + Duration::from_millis(n)
    }

    struct Lock(RefCell<Result<bool, String>>);
    impl SessionProbe for Lock {
        fn locked(&self) -> Result<bool, String> {
            self.0.borrow().clone()
        }
    }

    #[test]
    fn plug_debounces_settles_then_acts_once() {
        let t0 = Instant::now();
        let mut p = Pipeline::new(cfg(1500, 800, 6), vec![]);
        plug(&mut p, t0);
        assert_eq!(
            p.poll(ms(t0, 10), &NeverLocked),
            Step::WaitUntil(ms(t0, 1500))
        );
        assert_eq!(
            p.poll(ms(t0, 1500), &NeverLocked),
            Step::WaitUntil(ms(t0, 2300))
        );
        let Step::Act {
            event,
            present,
            since,
        } = p.poll(ms(t0, 2300), &NeverLocked)
        else {
            panic!()
        };
        assert_eq!((event, present, since), (Event::Connect, true, t0));
        assert!(p.presence_changed(present));
        p.finished(ms(t0, 2350), event, present, since, &Outcome::Applied);
        assert_eq!(p.poll(ms(t0, 2400), &NeverLocked), Step::Idle);
        assert_eq!(p.latency(), Some((2350, 2350, 2350)));
    }

    #[test]
    fn replug_inside_debounce_is_a_noop() {
        let t0 = Instant::now();
        let mut p = Pipeline::new(cfg(1500, 800, 6), vec![dongle()]);
        unplug(&mut p, t0);
        plug(&mut p, ms(t0, 300));
        assert_eq!(
            p.poll(ms(t0, 1000), &NeverLocked),
            Step::WaitUntil(ms(t0, 1800))
        );
        assert_eq!(p.poll(ms(t0, 1800), &NeverLocked), Step::Idle);
        assert_eq!(p.counters.collapsed, 1);
    }

    #[test]
    fn other_devices_are_ignored() {
        let t0 = Instant::now();
        let mut p = Pipeline::new(cfg(10, 0, 6), vec![]);
        p.on_usb(t0, &UsbEvent::Connected(other()), vec![other()]);
        assert_eq!(p.poll(ms(t0, 100), &NeverLocked), Step::Idle);
        assert_eq!((p.counters.usb_events, p.counters.trigger_events), (1, 0));
    }

    #[test]
    fn startup_state_is_not_acted_on() {
        let t0 = Instant::now();
        let mut p = Pipeline::new(cfg(10, 0, 6), vec![dongle()]);
        assert_eq!(p.poll(t0, &NeverLocked), Step::Idle);
        assert!(p.present());
    }

    #[test]
    fn locked_session_waits_then_acts_after_unlock() {
        let t0 = Instant::now();
        let lock = Lock(RefCell::new(Ok(true)));
        let mut p = Pipeline::new(cfg(10, 0, 6), vec![]);
        plug(&mut p, t0);
        assert_eq!(
            p.poll(ms(t0, 10), &lock),
            Step::WaitUntil(ms(t0, 10) + LOCK_RECHECK)
        );
        assert_eq!(
            p.poll(ms(t0, 2010), &lock),
            Step::WaitUntil(ms(t0, 2010) + LOCK_RECHECK)
        );
        assert_eq!(p.counters.waited_for_unlock, 1, "logged/counted once");
        *lock.0.borrow_mut() = Ok(false);
        assert!(matches!(p.poll(ms(t0, 4010), &lock), Step::Act { .. }));
    }

    #[test]
    fn unreadable_lock_state_fails_closed() {
        let t0 = Instant::now();
        let lock = Lock(RefCell::new(Err("no logind".into())));
        let mut p = Pipeline::new(cfg(10, 0, 6), vec![]);
        plug(&mut p, t0);
        assert!(matches!(p.poll(ms(t0, 10), &lock), Step::WaitUntil(_)));
    }

    #[test]
    fn skip_while_locked_false_ignores_lock() {
        let t0 = Instant::now();
        let mut c = cfg(10, 0, 6);
        c.safety.skip_while_locked = false;
        let lock = Lock(RefCell::new(Ok(true)));
        let mut p = Pipeline::new(c, vec![]);
        plug(&mut p, t0);
        assert!(matches!(p.poll(ms(t0, 10), &lock), Step::Act { .. }));
    }

    #[test]
    fn monitor_plugged_in_reapplies_the_current_profile() {
        let t0 = Instant::now();
        let mut p = Pipeline::new(cfg(1500, 800, 6), vec![]); // starts absent
        p.on_monitors_added(t0, &[]);
        assert_eq!(p.poll(t0, &NeverLocked), Step::Idle, "nothing added: no-op");
        p.on_monitors_added(t0, &["XG27".to_owned()]);
        let Step::WaitUntil(_) = p.poll(t0, &NeverLocked) else {
            panic!("debounce first")
        };
        let mut t = t0;
        let step = loop {
            t += Duration::from_millis(250);
            match p.poll(t, &NeverLocked) {
                Step::WaitUntil(_) => continue,
                s => break s,
            }
        };
        let Step::Act { event, present, .. } = step else {
            panic!("expected Act, got {step:?}")
        };
        assert_eq!((event, present), (Event::Disconnect, false));
        assert_eq!(p.counters.monitor_hotplugs, 1);
        assert_eq!(p.counters.collapsed, 0);
        assert!(!p.presence_changed(present), "a monitor, not the dongle");
        p.finished(t, event, present, t0, &Outcome::Noop);
        assert_eq!(p.poll(t, &NeverLocked), Step::Idle);
    }

    #[test]
    fn monitor_hotplug_waits_while_asleep() {
        let t0 = Instant::now();
        let mut p = Pipeline::new(cfg(1500, 800, 6), vec![]);
        p.on_sleep(t0, true);
        p.on_monitors_added(t0, &["XG27".to_owned()]);
        assert_eq!(p.poll(ms(t0, 5000), &NeverLocked), Step::Idle);
    }

    #[test]
    fn resume_hold_off_then_reconcile() {
        let t0 = Instant::now();
        let mut p = Pipeline::new(cfg(10, 0, 6), vec![]);
        p.on_sleep(t0, true);
        plug(&mut p, ms(t0, 5)); // dongle plugged while asleep
        assert_eq!(p.poll(ms(t0, 100), &NeverLocked), Step::Idle, "asleep");
        let r = ms(t0, 60_000);
        p.on_sleep(r, false);
        let end = r + Duration::from_secs(20);
        assert_eq!(
            p.poll(r + Duration::from_secs(1), &NeverLocked),
            Step::WaitUntil(end)
        );
        assert!(matches!(
            p.poll(end, &NeverLocked),
            Step::Act {
                event: Event::Connect,
                ..
            }
        ));
    }

    #[test]
    fn resume_flap_with_unchanged_presence_does_nothing() {
        let t0 = Instant::now();
        let mut p = Pipeline::new(cfg(10, 0, 6), vec![dongle()]);
        p.on_sleep(t0, true);
        p.on_sleep(ms(t0, 1000), false);
        unplug(&mut p, ms(t0, 1100)); // re-enumeration on resume
        plug(&mut p, ms(t0, 1300));
        let after = ms(t0, 1000) + Duration::from_secs(20);
        assert_eq!(p.poll(after, &NeverLocked), Step::Idle);
    }

    #[test]
    fn rate_limit_trips_and_stops_until_reload() {
        let t0 = Instant::now();
        let mut p = Pipeline::new(cfg(10, 0, 3), vec![]);
        let mut t = t0;
        let mut acts = 0;
        for i in 0..6 {
            if i % 2 == 0 {
                plug(&mut p, t)
            } else {
                unplug(&mut p, t)
            }
            t += Duration::from_millis(20);
            if let Step::Act {
                event,
                present,
                since,
            } = p.poll(t, &NeverLocked)
            {
                acts += 1;
                p.finished(t, event, present, since, &Outcome::Applied);
            }
        }
        assert_eq!(acts, 3);
        assert!(p.tripped());
        // Still tripped later, even past the window.
        unplug(&mut p, t + Duration::from_secs(120));
        assert_eq!(
            p.poll(t + Duration::from_secs(121), &NeverLocked),
            Step::Idle
        );
        p.reload(cfg(10, 0, 3));
        assert!(!p.tripped());
        plug(&mut p, t + Duration::from_secs(130));
        assert!(matches!(
            p.poll(t + Duration::from_secs(131), &NeverLocked),
            Step::Act { .. }
        ));
    }

    #[test]
    fn noop_and_refused_dont_count_toward_rate_limit() {
        let t0 = Instant::now();
        let mut p = Pipeline::new(cfg(10, 0, 1), vec![]);
        let mut t = t0;
        for i in 0..4 {
            if i % 2 == 0 {
                plug(&mut p, t)
            } else {
                unplug(&mut p, t)
            }
            t += Duration::from_millis(20);
            if let Step::Act {
                event,
                present,
                since,
            } = p.poll(t, &NeverLocked)
            {
                p.finished(t, event, present, since, &Outcome::Noop);
            }
        }
        assert!(!p.tripped());
    }

    #[test]
    fn reload_adopts_presence_without_acting() {
        let t0 = Instant::now();
        let mut p = Pipeline::new(cfg(10, 0, 6), vec![]);
        plug(&mut p, t0);
        p.reload(cfg(10, 0, 6));
        assert_eq!(p.poll(ms(t0, 100), &NeverLocked), Step::Idle);
        assert!(p.present());
    }
}
