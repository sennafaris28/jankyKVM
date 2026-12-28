//! `jankykvm run`: watch USB, apply profiles on trigger changes.
//!
//! **Threads, not tokio.** One event-loop thread owns all decisions and is the
//! only place that applies, so single-flight comes from the structure rather
//! than from locks. Feeder threads (USB hotplug, logind sleep signal, IPC)
//! only send messages to it over an `mpsc` channel. Everything we block on is
//! already a blocking API (nusb via `block_on`, zbus `blocking`), so an async
//! runtime would add a dependency and buy nothing. Idle = every thread parked
//! in a blocking read: no polling, no timers unless a change is pending.

pub mod applog;
#[cfg(any(unix, windows))]
pub mod ipc;
pub mod metrics;
pub mod pipeline;
#[cfg(target_os = "linux")]
pub mod session;
#[cfg(target_os = "macos")]
pub mod session_macos;
#[cfg(windows)]
pub mod session_windows;
pub mod sound;
#[cfg(windows)]
mod win;

/// The OS session gates: lock probe + sleep/resume watcher.
#[cfg(target_os = "linux")]
use session::{Logind as OsProbe, watch_sleep};
#[cfg(target_os = "macos")]
use session_macos::{CgSession as OsProbe, watch_sleep};
#[cfg(windows)]
use session_windows::{Wts as OsProbe, watch_sleep};

use jankykvm_core::config::{Config, Event};
use jankykvm_core::display::summarize;
use jankykvm_core::placement::{self, Placements};
use jankykvm_core::usb::{UsbDevice, UsbEvent};
use jankykvm_display::{ApplyMode, DisplayBackend};
use pipeline::{Outcome, Pipeline, SessionProbe, Step};
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Messages into the event loop.
/// How often the daemon checks for monitors being plugged in. One cheap
/// query (Mutter D-Bus on an open connection, QueryDisplayConfig, CG list).
pub const MONITOR_POLL: Duration = Duration::from_secs(3);

pub enum Msg {
    /// An event plus the full device list right after it.
    Usb(UsbEvent, Vec<UsbDevice>),
    /// The USB watch ended or failed; the daemon exits (systemd restarts it).
    UsbEnded(String),
    /// logind `PrepareForSleep`: true = suspending, false = resumed.
    Sleep(bool),
    /// Re-read the config file; reply with a JSON line.
    Reload(std::sync::mpsc::SyncSender<String>),
    Shutdown,
}

/// Apply one profile for real: read the state, resolve, learn placements,
/// apply (the backend confirms and rolls back on failure), learn again.
pub fn execute(
    backend: &dyn DisplayBackend,
    cfg: &Config,
    event: Event,
    placements: Option<&std::path::Path>,
    write_apply_log: bool,
    log: &mut dyn FnMut(String),
) -> Outcome {
    let mut alog = if write_apply_log {
        applog::AppLog::open()
    } else {
        applog::AppLog::disabled()
    };
    let current = match backend.list() {
        Ok(c) => c,
        Err(e) => return Outcome::Failed(format!("reading displays: {e}")),
    };
    let mut target = match jankykvm_core::profile::resolve(cfg, event, &current) {
        Ok(t) => t,
        Err(e) => return Outcome::Refused(e.to_string()),
    };
    for n in &target.notes {
        log(format!("  note: {n}"));
    }
    let store = match placements {
        Some(p) => {
            for w in Placements::record_to_disk(p, &current) {
                log(format!("  placements: {w}"));
            }
            Placements::load(p).0
        }
        None => {
            let mut s = Placements::default();
            s.record(&current);
            s
        }
    };
    placement::attach(&mut target, &store);
    if target.is_satisfied_by(&current) {
        return Outcome::Noop;
    }
    alog.line(&format!(
        "daemon apply start: profile={} backend={}",
        event.name(),
        backend.name()
    ));
    alog.line(&format!("  before: {}", summarize(&current)));
    match backend.apply(&target, ApplyMode::Real) {
        Ok(r) if r.noop => Outcome::Noop,
        Ok(r) => {
            for n in &r.notes {
                log(format!("  note: {n}"));
            }
            for (ms, s) in &r.confirm_timeline {
                alog.line(&format!("  confirm +{ms}ms: {s}"));
            }
            alog.line("daemon apply: sent and confirmed");
            if let (Some(p), Ok(now)) = (placements, backend.list()) {
                for w in Placements::record_to_disk(p, &now) {
                    log(format!("  placements: {w}"));
                }
            }
            Outcome::Applied
        }
        Err(e) => {
            alog.line(&format!("daemon apply FAILED: {e}"));
            Outcome::Failed(e.to_string())
        }
    }
}

static LOG_FILE: std::sync::OnceLock<Mutex<std::fs::File>> = std::sync::OnceLock::new();

/// Rotate at this size when the log file is opened (one `.old` generation).
const LOG_ROTATE_BYTES: u64 = 1024 * 1024;

/// Send the daemon's log lines to `path` (0600, appended) instead of stderr.
/// For `jankykvm run --background`, which has no console. If the file is over 1 MiB
/// it's moved to `<path>.old` first, so it can't grow without bound across
/// restarts. Call once, before [`run`].
pub fn log_to_file(path: &std::path::Path) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    if std::fs::metadata(path).is_ok_and(|m| m.len() > LOG_ROTATE_BYTES) {
        let _ = std::fs::rename(path, path.with_extension("log.old"));
    }
    let mut o = std::fs::OpenOptions::new();
    o.create(true).append(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
    let f = o
        .open(path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    LOG_FILE
        .set(Mutex::new(f))
        .map_err(|_| "log file already set".to_string())
}

/// Log line to stderr (journald when run as a systemd user service; the
/// launchd log file on macOS) or to the [`log_to_file`] file. USB serials
/// never get here: the pipeline only logs VID:PID and port.
fn stderr_log(l: String) {
    let line = jankykvm_core::usb::sanitize_for_terminal(&l, 2000);
    match LOG_FILE.get().and_then(|m| m.lock().ok()) {
        Some(mut f) => {
            use std::io::Write;
            let _ = writeln!(f, "{} jankykvm: {line}", pipeline::unix_now());
        }
        None => eprintln!("jankykvm: {line}"),
    }
}

/// The current user's SID (`S-1-5-21-…`), for the installer's Task
/// Scheduler principal.
#[cfg(windows)]
pub fn user_sid() -> Result<String, String> {
    win::my_sid()
}

/// Windows before 11 24H2 ignores our manifest and opens a console window for
/// a console program started without one (Task Scheduler, Explorer). Close it
/// if we're its only user. In somebody's terminal this does nothing.
pub fn close_own_console() {
    #[cfg(windows)]
    win::close_own_console();
}

/// Ask for a .wav with the system's file dialog (Windows only; blocks).
#[cfg(windows)]
pub fn pick_wav() -> Option<String> {
    win::pick_wav()
}

/// Feed a watcher's events into the loop from its own thread. Each event is
/// sent with the device list right after it.
pub fn spawn_usb<W: jankykvm_usb::UsbWatcher + Send + 'static>(
    mut watcher: W,
    tx: std::sync::mpsc::Sender<Msg>,
) -> Result<(), String> {
    std::thread::Builder::new()
        .name("usb".into())
        .spawn(move || {
            loop {
                let m = match watcher.next_event() {
                    Ok(Some(ev)) => Msg::Usb(ev, watcher.devices()),
                    Ok(None) => Msg::UsbEnded("hotplug stream closed".into()),
                    Err(e) => Msg::UsbEnded(e.to_string()),
                };
                let end = matches!(m, Msg::UsbEnded(_));
                if tx.send(m).is_err() || end {
                    return;
                }
            }
        })
        .map(|_| ())
        .map_err(|e| format!("spawning USB thread: {e}"))
}

/// `jankykvm run`: wire up the real USB watcher, display backend, logind gates
/// and IPC, then run the loop. Returns only on a fatal error or shutdown.
#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
pub fn run(config_path: PathBuf) -> Result<(), String> {
    use jankykvm_usb::UsbWatcher;

    let cfg = Config::load(&config_path).map_err(|e| e.to_string())?;
    let dir = ipc::runtime_dir()?;
    let _instance = ipc::single_instance(&dir)?;
    let backend = jankykvm_display::detect().map_err(|e| e.to_string())?;
    let os_probe = OsProbe::new()?;
    let probe: &dyn SessionProbe = if cfg.safety.skip_while_locked {
        match os_probe.locked() {
            Ok(l) => stderr_log(format!("lock gate: on (session locked now: {l})")),
            Err(e) => stderr_log(format!(
                "WARNING: lock gate can't read the lock state ({e}); changes will be held until it can"
            )),
        }
        &os_probe
    } else {
        stderr_log("lock gate: OFF (safety.skip_while_locked = false)".into());
        #[cfg(windows)]
        stderr_log(
            "note: Windows may refuse display changes while the lock screen is up; \
             such an apply fails and is rolled back (README: Windows)"
                .into(),
        );
        &pipeline::NeverLocked
    };

    let (tx, rx) = std::sync::mpsc::channel::<Msg>();
    let sleep_tx = tx.clone();
    watch_sleep(move |b| {
        let _ = sleep_tx.send(Msg::Sleep(b));
    })?;

    let watcher = jankykvm_usb::NusbWatcher::new().map_err(|e| e.to_string())?;
    let devices = watcher.devices();
    spawn_usb(watcher, tx.clone())?;

    let stats = Arc::new(Mutex::new(String::new()));
    let ipc_tx = std::sync::Mutex::new(tx);
    let sock = ipc::serve(&dir, stats.clone(), move |req| {
        let msg = match req {
            ipc::Request::Reload(reply) => Msg::Reload(reply),
            ipc::Request::Quit => Msg::Shutdown,
        };
        ipc_tx.lock().map(|t| t.send(msg).is_ok()).unwrap_or(false)
    })?;

    let periodic = metrics::Periodic::new(&cfg.watchdog, std::time::Duration::from_secs(60));
    let pipeline = Pipeline::new(cfg, devices);
    stderr_log(format!(
        "running: config {}, backend {}, trigger {} now (no action at startup), ipc {}",
        config_path.display(),
        backend.name(),
        if pipeline.present() {
            "present"
        } else {
            "absent"
        },
        sock.display()
    ));
    let mut logf = stderr_log;
    let mut d = Daemon {
        pipeline,
        backend: backend.as_ref(),
        probe,
        config_path,
        placements: Placements::default_path(),
        write_apply_log: true,
        sounds: true,
        sounds_started: 0,
        act_counter: None,
        periodic,
        stats,
        started_unix: pipeline::unix_now(),
        monitor_poll: MONITOR_POLL,
        log: &mut logf,
    };
    d.run(&rx)
}

#[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
pub fn run(_config_path: PathBuf) -> Result<(), String> {
    Err("`jankykvm run` isn't available on this OS".into())
}

/// Everything the loop needs besides its inbox.
pub struct Daemon<'a> {
    pub pipeline: Pipeline,
    pub backend: &'a dyn DisplayBackend,
    pub probe: &'a dyn SessionProbe,
    pub config_path: PathBuf,
    /// `None` in tests: placements are learned in memory only.
    pub placements: Option<PathBuf>,
    /// Append real applies to `~/.local/state/jankykvm/apply.log` (off in tests/soak).
    pub write_apply_log: bool,
    /// Play the configured sounds, via a helper process (off in tests/soak).
    pub sounds: bool,
    /// How many helper processes that took (`children_spawned` in `stats`).
    pub sounds_started: u64,
    /// Bumped after every finished apply decision (soak harness pacing).
    pub act_counter: Option<Arc<std::sync::atomic::AtomicU64>>,
    /// 60 s self-metrics + watchdog.
    pub periodic: metrics::Periodic,
    /// Latest `stats` JSON, read by the IPC thread.
    pub stats: Arc<Mutex<String>>,
    pub started_unix: u64,
    /// How often to check for monitors being plugged in (`MONITOR_POLL`).
    pub monitor_poll: Duration,
    pub log: &'a mut dyn FnMut(String),
}

impl Daemon<'_> {
    /// Run until `Shutdown`, the channel closes (`Ok`), or the USB watch dies (`Err`).
    pub fn run(&mut self, rx: &Receiver<Msg>) -> Result<(), String> {
        let mut wake: Option<Instant> = None;
        // Connected monitors as of the last check (`None` = re-baseline).
        let mut monitors: Option<BTreeSet<String>> = self.connected_monitors();
        let mut next_monitor_check = Instant::now() + self.monitor_poll;
        self.publish();
        loop {
            let next = wake.map_or(self.periodic.next, |w| w.min(self.periodic.next));
            let wake_at = Some(next.min(next_monitor_check));
            let msg = match wake_at {
                Some(t) => match rx.recv_timeout(t.saturating_duration_since(Instant::now())) {
                    Ok(m) => Some(m),
                    Err(RecvTimeoutError::Timeout) => None,
                    Err(RecvTimeoutError::Disconnected) => return Ok(()),
                },
                None => match rx.recv() {
                    Ok(m) => Some(m),
                    Err(_) => return Ok(()),
                },
            };
            match msg {
                None => {}
                Some(Msg::Usb(ev, devs)) => self.pipeline.on_usb(Instant::now(), &ev, devs),
                Some(Msg::Sleep(b)) => self.pipeline.on_sleep(Instant::now(), b),
                Some(Msg::Reload(reply)) => {
                    let r = self.reload();
                    let _ = reply.send(r);
                }
                Some(Msg::UsbEnded(why)) => {
                    self.flush_log();
                    return Err(format!("USB watch ended: {why}"));
                }
                Some(Msg::Shutdown) => {
                    (self.log)("stopping: quit requested".into());
                    self.flush_log();
                    return Ok(());
                }
            }
            let now = Instant::now();
            if now >= next_monitor_check {
                next_monitor_check = now + self.monitor_poll;
                if self.pipeline.sleeping() {
                    monitors = None; // displays come and go around sleep
                } else if let Some(cur) = self.connected_monitors() {
                    if let Some(old) = &monitors {
                        let labels = self.configured_labels(cur.difference(old));
                        self.pipeline.on_monitors_added(now, &labels);
                    }
                    monitors = Some(cur);
                }
            }
            wake = loop {
                match self.pipeline.poll(Instant::now(), self.probe) {
                    Step::Idle => break None,
                    Step::WaitUntil(t) => break Some(t),
                    Step::Act {
                        event,
                        present,
                        since,
                    } => {
                        self.flush_log();
                        (self.log)(format!("applying {}…", event.name()));
                        let cfg = self.pipeline.config().clone();
                        let out = execute(
                            self.backend,
                            &cfg,
                            event,
                            self.placements.as_deref(),
                            self.write_apply_log,
                            &mut *self.log,
                        );
                        // Only for the dongle itself, not for re-applying a
                        // layout because a monitor was plugged in.
                        if self.sounds
                            && self.pipeline.presence_changed(present)
                            && matches!(out, Outcome::Applied | Outcome::Noop)
                            && cfg.sound.audible(event)
                        {
                            self.sounds_started += 1;
                            sound::spawn_player(&self.config_path, event, stderr_log);
                        }
                        self.pipeline
                            .finished(Instant::now(), event, present, since, &out);
                        // Our own change isn't a hotplug.
                        monitors = self.connected_monitors();
                        if let Some(c) = &self.act_counter {
                            c.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        }
                    }
                }
            };
            for l in self.periodic.tick(Instant::now()) {
                (self.log)(l);
            }
            self.flush_log();
            self.publish();
        }
    }

    /// Keys of every connected monitor (on or off); `None` if the backend
    /// can't list right now (the next check re-baselines).
    fn connected_monitors(&self) -> Option<BTreeSet<String>> {
        self.backend
            .list()
            .ok()
            .map(|ds| ds.into_iter().map(|d| d.key).collect())
    }

    /// Labels of the configured monitors among `keys` (others are ignored:
    /// the profiles don't mention them).
    fn configured_labels<'k>(&self, keys: impl Iterator<Item = &'k String>) -> Vec<String> {
        let mut cfg = self.pipeline.config().clone();
        let keys: Vec<&str> = keys.map(String::as_str).collect();
        cfg.follow_serial_changes(&keys);
        keys.into_iter()
            .filter_map(|k| {
                cfg.displays
                    .iter()
                    .find(|r| r.key == k)
                    .map(|r| r.label.clone().unwrap_or_else(|| r.key.clone()))
            })
            .collect()
    }

    fn reload(&mut self) -> String {
        match Config::load(&self.config_path) {
            Ok(cfg) => {
                self.periodic.set_limits(&cfg.watchdog);
                self.pipeline.reload(cfg);
                let msg = format!(
                    "config reloaded from {}; trigger {}",
                    self.config_path.display(),
                    if self.pipeline.present() {
                        "present"
                    } else {
                        "absent"
                    }
                );
                (self.log)(msg.clone());
                serde_json::json!({ "ok": true, "message": msg }).to_string()
            }
            Err(e) => {
                let msg = format!("reload failed, keeping the old config: {e}");
                (self.log)(msg.clone());
                serde_json::json!({ "ok": false, "error": msg }).to_string()
            }
        }
    }

    fn flush_log(&mut self) {
        for l in std::mem::take(&mut self.pipeline.log) {
            (self.log)(l);
        }
    }

    fn publish(&self) {
        let p = &self.pipeline;
        let now = Instant::now();
        let lat = p.latency();
        let v = serde_json::json!({
            "ok": true,
            "version": env!("CARGO_PKG_VERSION"),
            "pid": std::process::id(),
            "started_unix": self.started_unix,
            "backend": self.backend.name(),
            "config": self.config_path.display().to_string(),
            "state": p.state(now),
            "trigger_present": p.present(),
            "counters": p.counters,
            "last_event": p.last_event,
            "last_apply": p.last_apply,
            "cpu_pct_last_interval": self.periodic.cpu_pct,
            "metrics_interval_s": self.periodic.every.as_secs(),
            "watchdog": {
                "max_rss_kb": self.periodic.watchdog.max_rss_kb,
                "max_fd_growth": self.periodic.watchdog.fd_growth,
                "max_thread_growth": self.periodic.watchdog.thread_growth,
                "baseline": self.periodic.watchdog.baseline(),
            },
            "children_spawned": self.sounds_started,
            "latency_ms": lat.map(|(p50, p95, max)| serde_json::json!({"p50": p50, "p95": p95, "max": max})),
        });
        *self.stats.lock().unwrap_or_else(|e| e.into_inner()) = v.to_string();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jankykvm_display::mock::MockDisplayBackend;
    use pipeline::NeverLocked;
    use std::sync::atomic::Ordering;
    use std::time::Duration;

    fn dongle() -> UsbDevice {
        UsbDevice {
            vid: 0x3554,
            pid: 0xf58a,
            serial: Some("SECRETSERIAL123".into()),
            manufacturer: None,
            product: None,
            bus: "1".into(),
            port_chain: vec![1, 4],
            address: 9,
            class: 0,
            interface_classes: vec![3],
        }
    }

    fn cfg(debounce: u64) -> Config {
        Config::from_toml(&format!(
            "[trigger]\nmatch = [{{ vid = \"3554\", pid = \"f58a\" }}]\ndebounce_ms = {debounce}\nsettle_ms = 0\n\
             [[displays]]\nkey = \"connector:eDP-1\"\non_connect = \"disable\"\non_disconnect = \"enable_primary\"\n\
             [[displays]]\nkey = \"edid:MOCK:EXT:1\"\non_connect = \"enable_primary\"\non_disconnect = \"disable\"\n\
             [safety]\nmax_applies_per_minute = 60\n"
        ))
        .unwrap()
    }

    /// Spec check: events arrive much faster than applies complete. Debounce
    /// must collapse bursts, and there must never be two applies at once.
    #[test]
    fn burst_faster_than_applies_is_debounced_and_single_flight() {
        let mut backend = MockDisplayBackend::laptop_plus_external();
        backend.apply_delay = Duration::from_millis(40);
        let (tx, rx) = std::sync::mpsc::channel();
        let feeder = std::thread::spawn(move || {
            // Phase 1: 200 flaps 1 ms apart (well inside the 30 ms debounce),
            // ending plugged in.
            for i in 0..200 {
                let ev = if i % 2 == 0 {
                    (UsbEvent::Connected(dongle()), vec![dongle()])
                } else {
                    (UsbEvent::Disconnected(dongle()), vec![])
                };
                tx.send(Msg::Usb(ev.0, ev.1)).unwrap();
                std::thread::sleep(Duration::from_millis(1));
            }
            tx.send(Msg::Usb(UsbEvent::Connected(dongle()), vec![dongle()]))
                .unwrap();
            // Phase 2: changes every 50 ms: each passes the debounce, but
            // applies (40 ms) keep the loop busy while the next ones queue.
            std::thread::sleep(Duration::from_millis(100));
            for i in 0..10 {
                let ev = if i % 2 == 0 {
                    (UsbEvent::Disconnected(dongle()), vec![])
                } else {
                    (UsbEvent::Connected(dongle()), vec![dongle()])
                };
                tx.send(Msg::Usb(ev.0, ev.1)).unwrap();
                std::thread::sleep(Duration::from_millis(50));
            }
            std::thread::sleep(Duration::from_millis(300));
            tx.send(Msg::Shutdown).unwrap();
        });
        let mut lines = Vec::new();
        let mut logf = |l: String| lines.push(l);
        let mut d = Daemon {
            pipeline: Pipeline::new(cfg(30), vec![]),
            backend: &backend,
            probe: &NeverLocked,
            config_path: PathBuf::from("/nonexistent"),
            placements: None,
            write_apply_log: false,
            sounds: false,
            sounds_started: 0,
            act_counter: None,
            periodic: metrics::Periodic::new(&Default::default(), Duration::from_secs(3600)),
            stats: Arc::new(Mutex::new(String::new())),
            started_unix: 0,
            monitor_poll: MONITOR_POLL,
            log: &mut logf,
        };
        d.run(&rx).unwrap();
        let counters = d.pipeline.counters.clone();
        feeder.join().unwrap();

        assert_eq!(
            backend.max_in_flight.load(Ordering::SeqCst),
            1,
            "single-flight"
        );
        let applies = backend.applies.load(Ordering::SeqCst);
        // Phase 1 → at most 1 apply; phase 2 → at most 10.
        assert!((1..=11).contains(&applies), "applies = {applies}");
        assert_eq!(counters.trigger_events, 211);
        // Final state: dongle present (phase 2 ends on Connected) → external primary.
        let ds = backend.list().unwrap();
        assert!(!ds[0].enabled && ds[1].enabled && ds[1].primary, "{ds:?}");
        // Serials never reach the log.
        assert!(
            lines.iter().all(|l| !l.contains("SECRETSERIAL")),
            "{lines:?}"
        );
    }

    /// Live bug 22/12/2026: dongle out, `on_disconnect` already applied, then
    /// the external monitor was plugged in and the OS turned it on as
    /// primary. The daemon must notice and re-apply `on_disconnect`.
    #[test]
    fn monitor_plugged_in_while_absent_gets_the_disconnect_layout() {
        let backend = MockDisplayBackend::laptop_plus_external();
        let all = backend.list().unwrap();
        let mut laptop_only = vec![all[0].clone()];
        laptop_only[0].primary = true;
        backend.set_state(laptop_only);
        let (tx, rx) = std::sync::mpsc::channel();
        let mut lines = Vec::new();
        let mut logf = |l: String| lines.push(l);
        let mut d = Daemon {
            pipeline: Pipeline::new(cfg(30), vec![]),
            backend: &backend,
            probe: &NeverLocked,
            config_path: PathBuf::from("/nonexistent"),
            placements: None,
            write_apply_log: false,
            sounds: false,
            sounds_started: 0,
            act_counter: None,
            periodic: metrics::Periodic::new(&Default::default(), Duration::from_secs(3600)),
            stats: Arc::new(Mutex::new(String::new())),
            started_unix: 0,
            monitor_poll: Duration::from_millis(20),
            log: &mut logf,
        };
        std::thread::scope(|sc| {
            sc.spawn(|| {
                std::thread::sleep(Duration::from_millis(100));
                // Plugged in; the OS turns it on as primary.
                let mut v = all.clone();
                v[0].primary = false;
                v[1].primary = true;
                backend.set_state(v);
                std::thread::sleep(Duration::from_millis(400));
                tx.send(Msg::Shutdown).unwrap();
            });
            d.run(&rx).unwrap();
        });
        let counters = d.pipeline.counters.clone();
        let ds = backend.list().unwrap();
        assert!(ds[0].enabled && ds[0].primary && !ds[1].enabled, "{ds:?}");
        assert_eq!(counters.monitor_hotplugs, 1, "{lines:?}");
        assert_eq!(backend.applies.load(Ordering::SeqCst), 1, "{lines:?}");
        assert!(lines.iter().any(|l| l.contains("monitor plugged in")));
    }

    #[test]
    fn execute_refuses_all_off_and_is_idempotent() {
        let backend = MockDisplayBackend::laptop_plus_external();
        let mut sink = |_l: String| {};
        let off = Config::from_toml(
            "[trigger]\nmatch = [{ vid = \"3554\", pid = \"f58a\" }]\n\
             [[displays]]\nkey = \"connector:eDP-1\"\non_connect = \"disable\"\n\
             [[displays]]\nkey = \"edid:MOCK:EXT:1\"\non_connect = \"disable\"\n",
        )
        .unwrap();
        assert!(matches!(
            execute(&backend, &off, Event::Connect, None, false, &mut sink),
            Outcome::Refused(_)
        ));
        let c = cfg(10);
        assert_eq!(
            execute(&backend, &c, Event::Connect, None, false, &mut sink),
            Outcome::Applied
        );
        assert_eq!(
            execute(&backend, &c, Event::Connect, None, false, &mut sink),
            Outcome::Noop
        );
        assert_eq!(backend.applies.load(Ordering::SeqCst), 1);
    }
}
