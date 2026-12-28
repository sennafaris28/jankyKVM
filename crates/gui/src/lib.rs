//! `jankykvm gui`: settings window + tray icon. A library: the `jankykvm`
//! binary is the only executable, and runs this in a process of its own.
//!
//! Process model (spec): a separate process from the daemon. It edits the
//! config file, writes it atomically, and asks the daemon to `reload` over the
//! per-user socket. Closing the window hides it to the tray; the tray's
//! "Quit jankyKVM" also stops the daemon (`quit` over its socket), so
//! switching stops until the next login or `jankykvm run`. A GUI *crash*
//! can't take switching down: the daemon is untouched.
//!
//! Threads: the Slint UI thread owns all state (`APP`, thread-local). USB
//! hotplug, the display backend and the status poller run on their own
//! threads and post results back with `invoke_from_event_loop`. Models are
//! updated row by row (`model::diff`), never rebuilt per event.
//!
//! Single instance: a second launch (app menu, `jankykvm gui`) asks the
//! running one to show its window over the per-user GUI channel and exits;
//! a second `--hidden` launch just exits. See `jankykvm_daemon::ipc::gui_instance`.
//!
//! `--hidden` (used by the login autostart) starts in the tray without
//! opening the window. It waits up to 60 s for a tray host (the shell's
//! extension may register after autostart runs); with none it exits, since
//! a hidden window would be unreachable.

mod model;
mod status;
mod updater;
mod worker;

slint::include_modules!();

use jankykvm_core::config::{Config, Event, Safety, Trigger, Watchdog};
use jankykvm_core::display::Display;
use jankykvm_core::sound::Choice;
use jankykvm_core::usb::{UsbDevice, UsbEvent};
use model::{DevRow, MonRow, Op};
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};
use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// Same window as the CLI prompt (owner decision, step 4): 30 s.
const KEEP_SECS: i32 = 30;
const IDENTIFY_FOR: Duration = Duration::from_secs(2);
/// `--hidden` at login: how long to wait for the tray host to appear.
const TRAY_WAIT: Duration = Duration::from_secs(60);

/// Index of the About tab in `AppWindow`.
const ABOUT_TAB: i32 = 4;
/// The Sound tab's rows, in order.
const SOUND_EVENTS: [Event; 2] = [Event::Connect, Event::Disconnect];

/// Starts the daemon for this config file and returns once it answers, or
/// says why it didn't. Provided by the binary, which knows about the
/// installed service.
pub type StartDaemon = fn(&std::path::Path) -> Result<(), String>;

struct App {
    window: AppWindow,
    cfg_path: PathBuf,
    /// What's on disk (None: no file yet / unreadable).
    saved: Option<Config>,
    /// What the user is editing.
    work: Config,
    devices: Vec<UsbDevice>,
    displays: Vec<Display>,
    dev_rows: Vec<DevRow>,
    mon_rows: Vec<MonRow>,
    dev_model: Rc<VecModel<DeviceRow>>,
    mon_model: Rc<VecModel<MonitorRow>>,
    sound_model: Rc<VecModel<SoundRow>>,
    show_all: bool,
    usb_identify: bool,
    highlight: Option<String>,
    worker: std::sync::mpsc::Sender<worker::Job>,
    countdown: slint::Timer,
    identify: Option<IdentifyWindow>,
    tray_ok: bool,
    visible: Arc<AtomicBool>,
    quitting: bool,
}

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
}

fn with_app<R>(f: impl FnOnce(&mut App) -> R) -> Option<R> {
    APP.with(|a| a.borrow_mut().as_mut().map(f))
}

/// Run `f` on the UI thread from any thread.
fn post(f: impl FnOnce(&mut App) + Send + 'static) {
    let _ = slint::invoke_from_event_loop(move || {
        with_app(f);
    });
}

fn empty_config() -> Config {
    Config {
        trigger: Trigger {
            rules: vec![],
            debounce_ms: 1500,
            settle_ms: 800,
        },
        displays: vec![],
        safety: Safety {
            skip_while_locked: false,
            ..Safety::default()
        },
        watchdog: Watchdog::default(),
        desktop: Default::default(),
        sound: Default::default(),
    }
}

fn to_dev(r: &DevRow) -> DeviceRow {
    DeviceRow {
        key: r.key.clone().into(),
        name: r.name.clone().into(),
        manufacturer: r.manufacturer.clone().into(),
        vidpid: r.vidpid.clone().into(),
        serial: r.serial.clone().into(),
        connected: r.connected,
        trigger: r.trigger,
        highlight: r.highlight,
    }
}

fn sound_row(title: &str, c: &Choice) -> SoundRow {
    SoundRow {
        title: title.into(),
        choice: model::sound_index(c),
        path: match c {
            Choice::File(p) => p.into(),
            _ => "".into(),
        },
    }
}

fn to_mon(r: &MonRow) -> MonitorRow {
    let opts: Vec<SharedString> = r.options.iter().map(SharedString::from).collect();
    MonitorRow {
        key: r.key.clone().into(),
        nickname: r.nickname.clone().into(),
        model: r.model.clone().into(),
        connector: r.connector.clone().into(),
        mode: r.mode.clone().into(),
        state: r.state.clone().into(),
        connected: r.connected,
        can_identify: r.can_identify,
        options: ModelRc::new(VecModel::from(opts)),
        on_connect: r.on_connect,
        on_disconnect: r.on_disconnect,
        error: r.error.clone().into(),
    }
}

fn apply_ops<T: Clone + PartialEq, U: Clone + 'static>(
    model: &VecModel<U>,
    ops: Vec<Op<T>>,
    conv: impl Fn(&T) -> U,
) {
    for op in ops {
        match op {
            Op::Remove(i) => {
                model.remove(i);
            }
            Op::Insert(i, r) => model.insert(i, conv(&r)),
            Op::Set(i, r) => model.set_row_data(i, conv(&r)),
        }
    }
}

impl App {
    fn ui(&self) -> Ui<'_> {
        self.window.global::<Ui>()
    }

    fn banner(&self, kind: BannerKind, msg: impl Into<SharedString>) {
        self.ui().set_banner(msg.into());
        self.ui().set_banner_kind(kind);
    }

    /// Show `work`'s sound settings, with fresh rows (see `on_discard`).
    fn rebuild_sounds(&self) {
        let s = &self.work.sound;
        let ui = self.ui();
        ui.set_sound_on(s.enabled);
        ui.set_sound_volume(f32::from(s.volume));
        ui.set_sound_note("".into());
        self.sound_model.clear();
        for (ev, title) in SOUND_EVENTS.into_iter().zip(["Plugged in", "Unplugged"]) {
            self.sound_model.push(sound_row(title, s.choice(ev)));
        }
    }

    fn set_sound(&mut self, row: i32, c: Choice) {
        let i = row as usize;
        if let (Some(ev), Some(old)) = (SOUND_EVENTS.get(i), self.sound_model.row_data(i)) {
            self.sound_model.set_row_data(i, sound_row(&old.title, &c));
            *self.work.sound.choice_mut(*ev) = c;
            self.ui().set_sound_note("".into());
            self.refresh_all();
        }
    }

    fn show_status(&self, s: status::Status) {
        let ui = self.ui();
        ui.set_daemon_running(s.running);
        ui.set_daemon(s.daemon.into());
        ui.set_last_event(s.last_event.into());
        ui.set_last_apply(s.last_apply.into());
        ui.set_metrics(s.metrics.into());
        ui.set_counters(s.counters.into());
    }

    fn refresh_devices(&mut self) {
        let rows = model::device_rows(
            &self.work,
            &self.devices,
            self.show_all,
            self.highlight.as_deref(),
        );
        let ops = model::diff(&self.dev_rows, &rows, |r| r.key.as_str());
        apply_ops(&self.dev_model, ops, to_dev);
        self.dev_rows = rows;
    }

    fn refresh_monitors(&mut self) {
        let rows = model::monitor_rows(&self.work, &self.displays);
        let ops = model::diff(&self.mon_rows, &rows, |r| r.key.as_str());
        apply_ops(&self.mon_model, ops, to_mon);
        self.mon_rows = rows;
    }

    /// Validation + dirty flag + both tables. Called after every edit.
    fn refresh_all(&mut self) {
        // Same monitor, new EDID serial: keep its row and settings. Applied to
        // both copies, so it doesn't count as an unsaved edit.
        let live: Vec<&str> = self.displays.iter().map(|d| d.key.as_str()).collect();
        self.work.follow_serial_changes(&live);
        if let Some(s) = &mut self.saved {
            s.follow_serial_changes(&live);
        }
        self.refresh_devices();
        self.refresh_monitors();
        let (global, per) = model::validate(&self.work, &self.displays);
        let valid = global.is_empty() && per.is_empty();
        self.ui().set_config_valid(valid);
        self.ui().set_dirty(self.saved.as_ref() != Some(&self.work));
        if !global.is_empty() {
            self.banner(BannerKind::Error, global.join("  ·  "));
        } else if !per.is_empty() {
            self.banner(
                BannerKind::Error,
                "fix the monitor rows marked ⚠ before testing or saving",
            );
        } else if self.ui().get_banner_kind() == BannerKind::Error {
            self.banner(BannerKind::None, "");
        }
    }

    fn on_usb(&mut self, ev: UsbEvent, devices: Vec<UsbDevice>) {
        self.devices = devices;
        if self.usb_identify
            && let UsbEvent::Connected(d) = &ev
        {
            let key = format!("{}@{}", d.vid_pid(), d.location());
            self.highlight = Some(key);
            self.usb_identify = false;
            self.ui().set_usb_identify_active(false);
            self.ui().set_usb_identify_text(
                format!(
                    "Just reconnected: {} ({}). It's highlighted below; tick it to use it as the trigger.",
                    jankykvm_core::usb::sanitize_for_terminal(&d.display_name(), 60),
                    d.vid_pid()
                )
                .into(),
            );
            // Make sure it's visible even if it counts as "noise".
            if d.is_noise() && !self.show_all {
                self.show_all = true;
                self.ui().set_show_all(true);
            }
        }
        self.refresh_devices();
    }

    fn on_worker(&mut self, r: worker::Reply) {
        use worker::Reply;
        match r {
            Reply::Backend(name) => self.ui().set_backend(name.into()),
            Reply::Displays(Ok(ds)) => {
                self.displays = ds;
                self.refresh_all();
            }
            Reply::Displays(Err(e)) => {
                self.banner(BannerKind::Error, format!("reading displays: {e}"))
            }
            Reply::Tested(res) => {
                self.ui().set_busy(false);
                match res {
                    Ok(true) => self.start_countdown(),
                    Ok(false) => self.banner(
                        BannerKind::Info,
                        "The displays already match this profile; nothing to test.",
                    ),
                    Err(e) => self.banner(
                        BannerKind::Error,
                        format!("test failed, previous layout kept: {e}"),
                    ),
                }
            }
            Reply::Kept => {
                self.ui().set_busy(false);
                self.banner(
                    BannerKind::Ok,
                    "Kept. (This only kept the test layout; Save writes the config.)",
                );
            }
            Reply::Reverted(res) => {
                self.ui().set_busy(false);
                match res {
                    Ok(m) => self.banner(BannerKind::Info, format!("Reverted: {m}.")),
                    Err(e) => self.banner(
                        BannerKind::Error,
                        format!(
                            "revert failed: {e}. Use Super+P or see README 'screen went black'."
                        ),
                    ),
                }
            }
            Reply::Done => {
                if self.quitting {
                    let _ = slint::quit_event_loop();
                }
            }
        }
    }

    fn start_countdown(&mut self) {
        self.ui().set_confirming(true);
        self.ui().set_revert_in(KEEP_SECS);
        self.banner(
            BannerKind::Info,
            "Test applied. Keep it, or it reverts automatically.",
        );
        self.window.show().ok();
        self.countdown
            .start(slint::TimerMode::Repeated, Duration::from_secs(1), || {
                with_app(|a| {
                    let left = a.ui().get_revert_in() - 1;
                    a.ui().set_revert_in(left.max(0));
                    if left <= 0 {
                        a.finish_test(false);
                    }
                });
            });
    }

    fn finish_test(&mut self, keep: bool) {
        self.countdown.stop();
        self.ui().set_confirming(false);
        self.ui().set_busy(true);
        let _ = self.worker.send(if keep {
            worker::Job::Keep
        } else {
            worker::Job::Revert
        });
    }

    fn identify(&mut self, row: usize) {
        let Some(r) = self.mon_rows.get(row).cloned() else {
            return;
        };
        if let Some(old) = self.identify.take() {
            let _ = old.hide();
        }
        let w = match IdentifyWindow::new() {
            Ok(w) => w,
            Err(e) => return self.banner(BannerKind::Error, format!("identify: {e}")),
        };
        let label = if r.nickname.trim().is_empty() {
            r.connector.clone()
        } else {
            r.nickname.clone()
        };
        w.set_label(label.into());
        w.set_detail(format!("{} · {}", r.model, r.connector).into());
        if let Err(e) = w.show() {
            return self.banner(BannerKind::Error, format!("identify: {e}"));
        }
        let weak = w.as_weak();
        let connector = r.connector.clone();
        // Windows/macOS name outputs differently (`\\.\DISPLAY1`), so also
        // match by desktop position (CCD and winit both use physical pixels).
        let at = self
            .displays
            .iter()
            .find(|d| d.key == r.key)
            .and_then(|d| d.position);
        let _ = slint::spawn_local(async move {
            use slint::winit_030::{WinitWindowAccessor, winit};
            let Some(w) = weak.upgrade() else { return };
            // Wait until winit has the window; drop the Arc right away (holding it
            // would keep the window on screen after hide()).
            if w.window().winit_window().await.is_err() {
                return;
            }
            let placed = w
                .window()
                .with_winit_window(|ww: &winit::window::Window| {
                    let m = ww
                        .available_monitors()
                        .find(|m| m.name().as_deref() == Some(connector.as_str()))
                        .or_else(|| {
                            let (x, y) = at?;
                            ww.available_monitors().find(|m| {
                                let p = m.position();
                                (p.x, p.y) == (x, y)
                            })
                        })?;
                    ww.set_fullscreen(Some(winit::window::Fullscreen::Borderless(Some(m))));
                    Some(())
                })
                .flatten();
            if placed.is_none() {
                let _ = w.hide();
                with_app(|a| {
                    a.banner(
                        BannerKind::Info,
                        format!("This compositor wouldn't let us place a window on {connector}; that row is {connector}."),
                    )
                });
            }
        });
        let weak = w.as_weak();
        slint::Timer::single_shot(IDENTIFY_FOR, move || {
            if let Some(w) = weak.upgrade() {
                let _ = w.hide();
            }
            with_app(|a| a.identify = None);
        });
        self.identify = Some(w);
    }

    fn save(&mut self) {
        let (global, per) = model::validate(&self.work, &self.displays);
        if !global.is_empty() || !per.is_empty() {
            return self.refresh_all();
        }
        if let Err(e) = self.work.save(&self.cfg_path) {
            return self.banner(BannerKind::Error, format!("saving: {e}"));
        }
        self.saved = Some(self.work.clone());
        self.refresh_all();
        self.banner(BannerKind::Info, "Saved. Asking the daemon to reload…");
        std::thread::spawn(|| {
            let r = jankykvm_daemon::ipc::request("reload");
            post(move |a| {
                match r {
                Ok(line) if line.contains("\"ok\":true") => {
                    a.banner(BannerKind::Ok, "Saved, and the daemon reloaded the config.")
                }
                Ok(line) => a.banner(
                    BannerKind::Error,
                    format!("Saved, but the daemon refused the reload: {}", jankykvm_core::usb::sanitize_for_terminal(&line, 200)),
                ),
                Err(e) => a.banner(
                    BannerKind::Info,
                    format!("Saved. The daemon isn't running ({}); it'll read the config when it starts.", jankykvm_core::usb::sanitize_for_terminal(&e, 150)),
                ),
            }
            });
        });
    }

    fn show(&self) {
        self.visible.store(true, Ordering::Relaxed);
        let _ = self.window.show();
    }

    /// `show` from another launch: un-hide, un-minimize and ask for focus.
    /// Compositors may refuse the focus request (Wayland focus-stealing
    /// prevention); the window is still shown.
    fn raise(&self) {
        use slint::winit_030::{WinitWindowAccessor, winit};
        self.show();
        let _ = self
            .window
            .window()
            .with_winit_window(|w: &winit::window::Window| {
                w.set_minimized(false);
                w.focus_window();
            });
    }

    fn quit(&mut self) {
        // A pending test must not outlive the GUI: revert it first.
        self.quitting = true;
        self.countdown.stop();
        let _ = self.worker.send(worker::Job::Shutdown);
    }
}

fn load(path: &std::path::Path) -> (Option<Config>, Config, Option<(BannerKind, String)>) {
    if !path.exists() {
        return (
            None,
            empty_config(),
            Some((
                BannerKind::Info,
                "No config yet: tick a trigger device, choose what each monitor does, then Save."
                    .into(),
            )),
        );
    }
    match Config::load(path) {
        Ok(c) => (Some(c.clone()), c, None),
        Err(e) => (
            None,
            empty_config(),
            Some((
                BannerKind::Error,
                format!("can't load the config ({e}). Saving here will replace it."),
            )),
        ),
    }
}

/// Is there a StatusNotifierItem host? Without one (GNOME without the
/// AppIndicator extension) a "hidden to tray" window would be unreachable.
#[cfg(target_os = "linux")]
fn tray_host_present() -> bool {
    let Ok(conn) = zbus::blocking::Connection::session() else {
        return false;
    };
    conn.call_method(
        Some("org.freedesktop.DBus"),
        "/org/freedesktop/DBus",
        Some("org.freedesktop.DBus"),
        "NameHasOwner",
        &("org.kde.StatusNotifierWatcher",),
    )
    .ok()
    .and_then(|r| r.body().deserialize::<bool>().ok())
    .unwrap_or(false)
}

#[cfg(not(target_os = "linux"))]
fn tray_host_present() -> bool {
    true // Windows notification area / macOS menu bar always exist.
}

/// Run the settings app in this process until it quits. Must be called on the
/// main thread. `hidden`: start in the tray only (login autostart).
pub fn run(
    cfg_path: PathBuf,
    hidden: bool,
    start_daemon: StartDaemon,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut tray_ok = tray_host_present();
    if hidden && !tray_ok {
        // At login, autostart can run before the shell's AppIndicator
        // extension has registered the tray host (seen live 21/12/2026), so
        // wait for it instead of checking once.
        let deadline = std::time::Instant::now() + TRAY_WAIT;
        while !tray_ok && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(500));
            tray_ok = tray_host_present();
        }
        if !tray_ok {
            eprintln!(
                "jankykvm gui: --hidden but no tray host after {} s (GNOME: AppIndicator extension); not starting",
                TRAY_WAIT.as_secs()
            );
            return Ok(());
        }
    }

    use jankykvm_daemon::ipc::gui_instance::{self, Start};
    let (start, note) = gui_instance::start(!hidden);
    if let Some(n) = note {
        eprintln!("jankykvm gui: {n}");
    }
    let primary = match start {
        Start::First(p) => p,
        Start::AlreadyRunning => return Ok(()),
    };

    let window = AppWindow::new()?;
    // Wayland app_id = launcher basename (`jankykvm.desktop`), so the shell
    // shows our icon and groups the window under the launcher. Must be set
    // before the first window is shown.
    let _ = slint::set_xdg_app_id("jankykvm");
    let ui = window.global::<Ui>();
    let dev_model = Rc::new(VecModel::<DeviceRow>::default());
    let mon_model = Rc::new(VecModel::<MonitorRow>::default());
    ui.set_devices(ModelRc::from(dev_model.clone()));
    ui.set_monitors(ModelRc::from(mon_model.clone()));
    let sound_model = Rc::new(VecModel::<SoundRow>::default());
    ui.set_sounds(ModelRc::from(sound_model.clone()));
    ui.set_can_browse(cfg!(windows));
    ui.set_config_path(cfg_path.display().to_string().into());
    ui.set_version(env!("CARGO_PKG_VERSION").into());
    ui.set_daemon("checking…".into());
    ui.set_backend("detecting…".into());

    let (saved, work, msg) = load(&cfg_path);
    let worker = worker::spawn(|r| post(move |a| a.on_worker(r)));
    let visible = Arc::new(AtomicBool::new(!hidden));

    // USB: live list from the same watcher the daemon uses.
    let usb = jankykvm_usb::NusbWatcher::new().map_err(|e| e.to_string())?;
    let devices = {
        use jankykvm_usb::UsbWatcher;
        usb.devices()
    };
    std::thread::Builder::new()
        .name("usb".into())
        .spawn(move || {
            use jankykvm_usb::UsbWatcher;
            let mut usb = usb;
            while let Ok(Some(ev)) = usb.next_event() {
                let devs = usb.devices();
                post(move |a| a.on_usb(ev, devs));
            }
        })?;

    APP.with(|a| {
        *a.borrow_mut() = Some(App {
            window: window.clone_strong(),
            cfg_path,
            saved,
            work,
            devices,
            displays: vec![],
            dev_rows: vec![],
            mon_rows: vec![],
            dev_model,
            mon_model,
            sound_model,
            show_all: false,
            usb_identify: false,
            highlight: None,
            worker: worker.clone(),
            countdown: slint::Timer::default(),
            identify: None,
            tray_ok,
            visible: visible.clone(),
            quitting: false,
        })
    });
    with_app(|a| {
        a.rebuild_sounds();
        a.refresh_all();
        if let Some((k, m)) = msg {
            a.banner(k, m);
        }
    });
    let _ = worker.send(worker::Job::List);

    ui.on_toggle_trigger(|key, on| {
        with_app(|a| {
            let vidpid = a
                .dev_rows
                .iter()
                .find(|r| r.key == key.as_str())
                .map(|r| r.vidpid.clone());
            if let Some(v) = vidpid {
                model::set_trigger(&mut a.work, &v, on);
            }
            a.refresh_all();
        });
    });
    ui.on_show_all_changed(|on| {
        with_app(|a| {
            a.show_all = on;
            a.refresh_devices();
        });
    });
    ui.on_usb_identify(|on| {
        with_app(|a| {
            a.usb_identify = on;
            a.highlight = None;
            a.ui().set_usb_identify_active(on);
            a.ui().set_usb_identify_text(if on {
                "Unplug the device you want, then plug it back in…".into()
            } else {
                "".into()
            });
            a.refresh_devices();
        });
    });
    ui.on_nickname_edited(|row, text| {
        with_app(|a| {
            if let Some(key) = a.mon_rows.get(row as usize).map(|r| r.key.clone()) {
                model::set_label(&mut a.work, &key, &text);
                a.refresh_all();
            }
        });
    });
    ui.on_action_changed(|row, connect, index| {
        with_app(|a| {
            if let Some(r) = a.mon_rows.get(row as usize).cloned() {
                let ev = if connect {
                    Event::Connect
                } else {
                    Event::Disconnect
                };
                model::set_action(&mut a.work, &r, ev, index);
                a.refresh_all();
            }
        });
    });
    ui.on_remove_monitor(|row| {
        with_app(|a| {
            if let Some(r) = a.mon_rows.get(row as usize).cloned()
                && model::remove_monitor(&mut a.work, &r)
            {
                a.refresh_all();
                if a.ui().get_config_valid() {
                    a.banner(
                        BannerKind::Info,
                        "Removed. Save to make it permanent, or Discard changes to get it back.",
                    );
                }
            }
        });
    });
    ui.on_identify_monitor(|row| {
        with_app(|a| a.identify(row as usize));
    });
    ui.on_refresh_displays(|| {
        with_app(|a| {
            let _ = a.worker.send(worker::Job::List);
        });
    });
    ui.on_test(|connect| {
        with_app(|a| {
            a.ui().set_busy(true);
            a.banner(
                BannerKind::Info,
                "Applying the test… (up to ~12 s if a screen has to wake)",
            );
            let ev = if connect {
                Event::Connect
            } else {
                Event::Disconnect
            };
            let _ = a
                .worker
                .send(worker::Job::Test(Box::new(a.work.clone()), ev));
        });
    });
    ui.on_keep(|| {
        with_app(|a| a.finish_test(true));
    });
    ui.on_revert(|| {
        with_app(|a| a.finish_test(false));
    });
    ui.on_save(|| {
        with_app(App::save);
    });
    ui.on_sound_edited(|| {
        with_app(|a| {
            a.work.sound.enabled = a.ui().get_sound_on();
            a.work.sound.volume = a.ui().get_sound_volume().round().clamp(0.0, 100.0) as u8;
            a.refresh_all();
        });
    });
    ui.on_sound_choice(|row, index| {
        with_app(|a| {
            if let Some(c) = model::sound_choice(index) {
                a.set_sound(row, c);
            }
        });
    });
    ui.on_sound_path(|row, path| {
        with_app(|a| a.set_sound(row, Choice::File(path.into())));
    });
    #[cfg(windows)]
    ui.on_sound_browse(|row| {
        with_app(|a| a.ui().set_sound_busy(true));
        std::thread::spawn(move || {
            let picked = jankykvm_daemon::pick_wav();
            post(move |a| {
                a.ui().set_sound_busy(false);
                if let Some(p) = picked {
                    a.set_sound(row, Choice::File(p));
                    a.rebuild_sounds(); // the text field may have been typed in
                }
            });
        });
    });
    ui.on_sound_play(|row| {
        with_app(|a| {
            let Some(ev) = SOUND_EVENTS.get(row as usize).copied() else {
                return;
            };
            a.ui().set_sound_busy(true);
            a.ui().set_sound_note("".into());
            let s = a.work.sound.clone();
            std::thread::spawn(move || {
                let r = jankykvm_daemon::sound::play(&s, ev);
                post(move |a| {
                    a.ui().set_sound_busy(false);
                    if let Err(e) = r {
                        let e = jankykvm_core::usb::sanitize_for_terminal(&e, 300);
                        a.ui().set_sound_note(format!("Can't play it: {e}").into());
                    }
                });
            });
        });
    });
    ui.on_run_daemon(move || {
        with_app(|a| {
            let ui = a.ui();
            if ui.get_daemon_starting() {
                return;
            }
            if a.saved.is_none() {
                ui.set_daemon_note("Save a config first; the daemon needs one to start.".into());
                return;
            }
            ui.set_daemon_starting(true);
            ui.set_daemon_note("".into());
            let path = a.cfg_path.clone();
            std::thread::spawn(move || {
                let r = start_daemon(&path);
                let s = status::now();
                post(move |a| {
                    let ui = a.ui();
                    ui.set_daemon_starting(false);
                    ui.set_daemon_note(match r {
                        Ok(()) => "".into(),
                        Err(e) => format!(
                            "Couldn't start it: {}",
                            jankykvm_core::usb::sanitize_for_terminal(&e, 400)
                        )
                        .into(),
                    });
                    a.show_status(s);
                });
            });
        });
    });
    ui.on_discard(|| {
        with_app(|a| {
            let (saved, work, msg) = load(&a.cfg_path);
            a.saved = saved;
            a.work = work;
            // Rebuild the rows instead of updating them: once the user picks a
            // dropdown entry or types a nickname, that widget no longer follows
            // the model, so it kept showing the discarded value.
            a.mon_rows.clear();
            a.mon_model.clear();
            a.rebuild_sounds();
            a.refresh_all();
            match msg {
                Some((k, m)) => a.banner(k, m),
                None => a.banner(BannerKind::Info, "Reloaded the config from disk."),
            }
        });
    });

    ui.set_update_text(updater::IDLE.into());
    ui.on_check_update(|| {
        with_app(updater::check);
    });
    ui.on_install_update(|| {
        with_app(updater::install);
    });

    window.window().on_close_requested(|| {
        with_app(|a| {
            if a.tray_ok {
                a.visible.store(false, Ordering::Relaxed);
                slint::CloseRequestResponse::HideWindow
            } else {
                a.quit();
                slint::CloseRequestResponse::KeepWindowShown
            }
        })
        .unwrap_or(slint::CloseRequestResponse::HideWindow)
    });

    let tray = Tray::new()?;
    tray.on_open_settings(|| {
        with_app(|a| a.show());
    });
    tray.on_about(|| {
        with_app(|a| {
            a.ui().set_tab(ABOUT_TAB);
            a.show();
        });
    });
    tray.on_check_update(|| {
        with_app(|a| {
            a.ui().set_tab(ABOUT_TAB);
            a.show();
            updater::check(a);
        });
    });
    tray.on_quit(|| {
        // Stop the daemon first (it acks as soon as `quit` is queued and
        // finishes any switch in progress before exiting). Not running is fine.
        match jankykvm_daemon::ipc::request("quit") {
            Ok(r) if r.contains("\"ok\":true") => {}
            Ok(r) => eprintln!(
                "jankykvm gui: daemon refused quit: {}",
                jankykvm_core::usb::sanitize_for_terminal(&r, 200)
            ),
            Err(e) => eprintln!("jankykvm gui: daemon not stopped: {e}"),
        }
        with_app(App::quit);
    });

    // `quit` on the GUI channel (from `service install`/`uninstall`) exits
    // the GUI only; the tray menu's Quit additionally stops the daemon.
    if let Err(e) = primary.serve(|| post(|a| a.raise()), || post(App::quit)) {
        eprintln!("jankykvm gui: single-instance channel unavailable: {e}");
    }

    status::spawn(visible, |s| {
        post(move |a| a.show_status(s));
    });

    if !hidden {
        window.show()?;
    }
    if !tray_ok {
        with_app(|a| {
            a.banner(
                BannerKind::Info,
                "No tray host found (GNOME needs the AppIndicator extension), so closing this window quits the settings app. The daemon keeps running.",
            )
        });
    }
    slint::run_event_loop_until_quit()?;
    drop(tray);
    drop(primary);
    APP.with(|a| a.borrow_mut().take());
    Ok(())
}
