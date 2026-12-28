//! `jankykvm` command-line front end: `usb`, `display`, `config`, `run`,
//! `stats`, `reload`, `doctor`, `gui`, `service`, `update`.

mod config_cmd;
mod daemon_cmd;
mod display_cmd;
mod doctor;
mod service;
mod update_cmd;

use std::io::{self, Write};
use std::process::ExitCode;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use clap::{Parser, Subcommand};
use jankykvm_core::usb::{UsbDevice, UsbEvent, sanitize_for_terminal};
use jankykvm_usb::{NusbWatcher, UsbWatcher};
use serde_json::{Value, json};

#[derive(Parser)]
#[command(name = "jankykvm", version, about = "USB-triggered display switcher")]
struct Cli {
    /// Config file (default: per-user config dir, see `jankykvm config path`)
    #[arg(long, global = true, value_name = "PATH")]
    config: Option<std::path::PathBuf>,
    /// Without one: open the settings window (e.g. a double-click)
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Inspect USB devices
    #[command(subcommand)]
    Usb(UsbCmd),
    /// Inspect and switch displays
    #[command(subcommand)]
    Display(DisplayCmd),
    /// Create, locate and check the config file
    #[command(subcommand)]
    Config(ConfigCmd),
    /// Daemon: watch USB and switch displays when the trigger device comes or goes
    Run {
        /// No terminal: log to daemon.log in the state dir
        #[arg(long)]
        background: bool,
    },
    /// Show the running daemon's state and counters
    Stats {
        /// Raw JSON (as served over the socket)
        #[arg(long)]
        json: bool,
    },
    /// Tell the running daemon to re-read the config file
    Reload,
    /// Stop the running daemon cleanly (it finishes any switch in progress first)
    Stop,
    /// Check USB, display backend, config, daemon and autostart (read-only)
    Doctor,
    /// Open the settings window (also what running `jankykvm` alone does)
    Gui {
        /// Start in the tray only (used at login)
        #[arg(long)]
        hidden: bool,
        /// Run in this process instead of starting a separate one
        #[arg(long, hide = true)]
        foreground: bool,
    },
    /// Play the sound configured for an event (the daemon uses this)
    Sound {
        /// on_connect | on_disconnect
        event: jankykvm_core::config::Event,
    },
    /// Per-user autostart for the daemon and tray icon
    #[command(subcommand)]
    Service(ServiceCmd),
    /// Check GitHub for a newer signed release and install it (asks first)
    Update {
        /// Only say whether there's a newer version
        #[arg(long)]
        check: bool,
        /// Install without asking
        #[arg(long, conflicts_with = "check")]
        yes: bool,
    },
}

#[derive(Subcommand)]
enum ServiceCmd {
    /// Copy the binaries to a per-user dir and register them to start at login
    /// (systemd user unit / LaunchAgent / Task Scheduler), then start them now
    Install {
        /// Print every file and command; change nothing
        #[arg(long)]
        dry_run: bool,
        /// Only the daemon, no tray icon at login
        #[arg(long)]
        no_gui: bool,
        /// Used by the updater: replace an existing install, keeping its
        /// choices (tray or not, custom config path)
        #[arg(long, hide = true, conflicts_with = "no_gui")]
        from_update: bool,
    },
    /// Stop and remove everything `install` added (config and state are kept)
    Uninstall {
        /// Print every file and command; change nothing
        #[arg(long)]
        dry_run: bool,
        /// Also delete the config and state (apply.log, placements)
        #[arg(long)]
        purge: bool,
    },
}

#[derive(Subcommand)]
enum ConfigCmd {
    /// Print the config file path
    Path,
    /// Write a starter config from the displays connected right now
    Init {
        /// Trigger device as VID:PID (see `jankykvm usb list`)
        #[arg(long, value_name = "VID:PID")]
        trigger: jankykvm_core::usb::VidPid,
        /// Overwrite an existing config
        #[arg(long)]
        force: bool,
    },
    /// Load and validate the config (also against the connected displays)
    Check,
}

#[derive(Subcommand)]
enum DisplayCmd {
    /// Enumerate connected displays via the detected native backend
    List {
        /// Machine-readable JSON array
        #[arg(long)]
        json: bool,
    },
    /// Print the display state every time it changes (read-only; Ctrl+C to stop)
    Watch,
    /// Apply a profile once (`on_connect` or `on_disconnect`)
    Apply {
        /// on_connect | on_disconnect
        profile: jankykvm_core::config::Event,
        /// Print exactly what would be called; change nothing
        #[arg(long)]
        dry_run: bool,
        /// Real apply only: keep the result without the 30s keep-or-revert prompt
        #[arg(long, conflicts_with = "dry_run")]
        yes: bool,
        /// With --dry-run: also ask the compositor to validate the call without
        /// applying it (Mutter method 0). Still changes nothing.
        #[arg(long, requires = "dry_run")]
        verify: bool,
    },
}

#[derive(Subcommand)]
enum UsbCmd {
    /// Snapshot of connected USB devices
    List {
        #[command(flatten)]
        out: OutOpts,
        /// Hide hubs, Bluetooth radios and webcams
        #[arg(long)]
        hide_noise: bool,
    },
    /// Stream connect/disconnect events until Ctrl+C
    Watch {
        #[command(flatten)]
        out: OutOpts,
    },
}

#[derive(clap::Args, Clone, Copy)]
struct OutOpts {
    /// Machine-readable output (JSON array for list, JSON lines for watch)
    #[arg(long)]
    json: bool,
    /// Print full serial numbers (masked by default: they are device identifiers)
    #[arg(long)]
    show_serial: bool,
}

#[cfg(feature = "dhat-heap")]
#[global_allocator]
static ALLOC: dhat::Alloc = dhat::Alloc;

fn main() -> ExitCode {
    #[cfg(feature = "dhat-heap")]
    let _profiler = dhat::Profiler::new_heap();
    let cli = Cli::parse();
    let cfg_path = cli.config.clone();
    let cmd = cli.cmd.unwrap_or(Cmd::Gui {
        hidden: false,
        foreground: false,
    });
    let res = match cmd {
        Cmd::Usb(UsbCmd::List { out, hide_noise }) => usb_list(out, hide_noise),
        Cmd::Usb(UsbCmd::Watch { out }) => usb_watch(out),
        Cmd::Display(DisplayCmd::List { json }) => display_cmd::list(json),
        Cmd::Display(DisplayCmd::Watch) => display_cmd::watch(),
        Cmd::Display(DisplayCmd::Apply {
            profile,
            dry_run,
            yes,
            verify,
        }) => display_cmd::apply(cfg_path, profile, dry_run, verify, yes),
        Cmd::Config(ConfigCmd::Path) => config_cmd::path(cfg_path),
        Cmd::Config(ConfigCmd::Init { trigger, force }) => {
            config_cmd::init(cfg_path, trigger, force)
        }
        Cmd::Config(ConfigCmd::Check) => config_cmd::check(cfg_path),
        Cmd::Run { background: false } => daemon_cmd::run(cfg_path),
        Cmd::Run { background: true } => daemon_cmd::run_background(cfg_path),
        Cmd::Stats { json } => daemon_cmd::stats(json),
        Cmd::Reload => daemon_cmd::reload(),
        Cmd::Stop => daemon_cmd::stop(),
        Cmd::Doctor => doctor::run(cfg_path),
        Cmd::Gui { hidden, foreground } => gui(cfg_path, hidden, foreground),
        Cmd::Service(ServiceCmd::Install {
            dry_run,
            no_gui,
            from_update,
        }) => service::install(cfg_path, dry_run, no_gui, from_update),
        Cmd::Sound { event } => sound(cfg_path, event),
        Cmd::Update { check, yes } => update_cmd::run(cfg_path, check, yes),
        Cmd::Service(ServiceCmd::Uninstall { dry_run, purge }) => {
            service::uninstall(dry_run, purge)
        }
    };
    match res {
        Ok(()) => ExitCode::SUCCESS,
        // `jankykvm usb watch | head` closing the pipe is a normal way to stop.
        Err(e) if is_broken_pipe(e.as_ref()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("jankykvm: {e}");
            ExitCode::FAILURE
        }
    }
}

pub(crate) type Res = Result<(), Box<dyn std::error::Error>>;

/// `jankykvm gui`. From a terminal or a double-click it starts itself again,
/// detached, and returns, so the window outlives the terminal. `--hidden`
/// (autostart) and `--foreground` are that second process.
fn gui(cfg_path: Option<std::path::PathBuf>, hidden: bool, foreground: bool) -> Res {
    if hidden || foreground {
        jankykvm_daemon::close_own_console();
        let path = config_cmd::resolve_path(cfg_path)?;
        return jankykvm_gui::run(path, hidden, service::start_daemon);
    }
    let mut args = vec!["gui".into(), "--foreground".into()];
    if let Some(c) = cfg_path {
        args.push("--config".into());
        args.push(std::path::absolute(c)?.into_os_string());
    }
    service::spawn_detached(&std::env::current_exe()?, &args)?;
    Ok(())
}

fn sound(cfg_path: Option<std::path::PathBuf>, ev: jankykvm_core::config::Event) -> Res {
    let cfg = jankykvm_core::config::Config::load(&config_cmd::resolve_path(cfg_path)?)?;
    if !cfg.sound.audible(ev) {
        println!("no sound for {} (see [sound] in the config)", ev.name());
        return Ok(());
    }
    jankykvm_daemon::sound::play(&cfg.sound, ev)?;
    Ok(())
}

fn is_broken_pipe(e: &(dyn std::error::Error + 'static)) -> bool {
    e.downcast_ref::<io::Error>()
        .is_some_and(|io| io.kind() == io::ErrorKind::BrokenPipe)
}

fn serial_for(d: &UsbDevice, o: OutOpts) -> Option<String> {
    if o.show_serial {
        d.serial.clone()
    } else {
        d.serial_masked()
    }
}

fn device_json(d: &UsbDevice, o: OutOpts) -> Value {
    json!({
        "vid": format!("{:04x}", d.vid),
        "pid": format!("{:04x}", d.pid),
        "vid_pid": d.vid_pid().to_string(),
        "serial": serial_for(d, o),
        "manufacturer": d.manufacturer,
        "product": d.product,
        "bus": d.bus,
        "port_chain": d.port_chain,
        "location": d.location(),
        "address": d.address,
        "class": format!("{:02x}", d.class),
        "interface_classes": d.interface_classes.iter().map(|c| format!("{c:02x}")).collect::<Vec<_>>(),
        "noise": d.is_noise(),
    })
}

pub(crate) fn opt_clean(s: Option<&str>, max: usize) -> String {
    s.map(|s| sanitize_for_terminal(s.trim(), max))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "-".into())
}

fn usb_list(o: OutOpts, hide_noise: bool) -> Res {
    let mut devs = jankykvm_usb::list_devices()?;
    if hide_noise {
        devs.retain(|d| !d.is_noise());
    }
    let mut w = io::stdout().lock();
    if o.json {
        let arr: Vec<Value> = devs.iter().map(|d| device_json(d, o)).collect();
        writeln!(w, "{}", serde_json::to_string_pretty(&arr)?)?;
        return Ok(());
    }
    writeln!(
        w,
        "{:<10} {:<9} {:<5} {:<30} {:<20} SERIAL",
        "LOCATION", "VID:PID", "CLASS", "PRODUCT", "MANUFACTURER"
    )?;
    for d in &devs {
        writeln!(
            w,
            "{:<10} {:<9} {:<5} {:<30} {:<20} {}",
            d.location(),
            d.vid_pid().to_string(),
            format!("{:02x}{}", d.class, if d.is_noise() { "*" } else { "" }),
            opt_clean(d.product.as_deref(), 29),
            opt_clean(d.manufacturer.as_deref(), 19),
            opt_clean(serial_for(d, o).as_deref(), 64),
        )?;
    }
    writeln!(
        w,
        "\n{} device(s). * = hub/radio/webcam (hidden by --hide-noise).",
        devs.len()
    )?;
    Ok(())
}

fn usb_watch(o: OutOpts) -> Res {
    let mut watcher = NusbWatcher::new()?;
    eprintln!(
        "jankykvm: watching USB hotplug ({} devices connected now). Ctrl+C to stop.",
        watcher.devices().len()
    );
    let start = Instant::now();
    loop {
        let Some(ev) = watcher.next_event()? else {
            eprintln!("jankykvm: hotplug watch ended");
            return Ok(());
        };
        let mut w = io::stdout().lock();
        let d = ev.device();
        if o.json {
            let ts_ms = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|t| t.as_millis())
                .unwrap_or(0);
            let line = json!({ "ts_ms": ts_ms, "event": ev.kind(), "device": device_json(d, o) });
            writeln!(w, "{line}")?;
        } else {
            let sign = match ev {
                UsbEvent::Connected(_) => '+',
                UsbEvent::Disconnected(_) => '-',
            };
            writeln!(
                w,
                "[{:>9.3}s] {sign} {:<12} {}  {:<10} {} ({})  serial={}",
                start.elapsed().as_secs_f64(),
                ev.kind(),
                d.vid_pid(),
                d.location(),
                opt_clean(Some(&d.display_name()), 40),
                opt_clean(d.manufacturer.as_deref(), 30),
                opt_clean(serial_for(d, o).as_deref(), 64),
            )?;
        }
        w.flush()?;
    }
}
