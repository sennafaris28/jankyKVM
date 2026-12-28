//! Soak harness: drives the real daemon event loop (`Daemon::run`, same code
//! as `jankykvm run`) with synthetic USB events through `MockUsbWatcher`, one
//! connect + one disconnect per cycle, each awaited until the loop has acted.
//! Samples this process's RSS / FDs / threads every N cycles into a CSV and
//! fails (exit 1) if the least-squares slope over the last 80% of samples is
//! above a threshold.
//!
//! Backends:
//! - `mock` (default): in-memory displays. Pure pipeline + loop + executor.
//! - `mutter-dry-run`: the real GNOME backend; every apply becomes a dry run
//!   (fresh `GetCurrentState` + full plan, nothing sent). Safe anytime.
//! - `mutter-real`: really toggles your displays. Needs
//!   `--i-am-at-the-machine`, is capped at 50 cycles and paced 10 s apart.

use clap::{Parser, ValueEnum};
use jankykvm_core::config::Config;
use jankykvm_core::profile::Target;
use jankykvm_core::usb::{UsbDevice, UsbEvent};
use jankykvm_daemon::metrics::{ProcSample, sample};
use jankykvm_daemon::pipeline::{NeverLocked, Pipeline};
use jankykvm_daemon::{Daemon, Msg};
use jankykvm_display::{
    ApplyMode, ApplyReport, DisplayBackend, DisplayError, RestoreReport, Snapshot,
};
use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[cfg(feature = "dhat-heap")]
#[global_allocator]
static ALLOC: dhat::Alloc = dhat::Alloc;

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Backend {
    Mock,
    MutterDryRun,
    MutterReal,
}

#[derive(Parser)]
#[command(about = "Soak-test the jankykvm daemon pipeline for leaks and slowdown")]
struct Args {
    #[arg(long, default_value_t = 10_000)]
    cycles: u64,
    #[arg(long, default_value_t = 100)]
    sample_every: u64,
    #[arg(long, value_enum, default_value = "mock")]
    backend: Backend,
    /// CSV path (default soak-results/<backend>-<cycles>.csv)
    #[arg(long)]
    out: Option<PathBuf>,
    /// Display rules for mutter-* backends (default: your jankykvm config)
    #[arg(long)]
    config: Option<PathBuf>,
    /// Required for --backend mutter-real
    #[arg(long)]
    i_am_at_the_machine: bool,
    /// Fail if RSS grows faster than this, KiB per 1000 cycles
    #[arg(long, default_value_t = 16.0)]
    max_rss_slope: f64,
    /// Fail if open FDs grow faster than this, per 1000 cycles
    #[arg(long, default_value_t = 0.5)]
    max_fd_slope: f64,
    /// Fail if thread count grows faster than this, per 1000 cycles
    #[arg(long, default_value_t = 0.5)]
    max_thread_slope: f64,
}

/// The synthetic trigger: VID:PID dead:beef, never a real device.
fn dongle() -> UsbDevice {
    UsbDevice {
        vid: 0xdead,
        pid: 0xbeef,
        serial: Some("SOAKSERIAL".into()),
        manufacturer: Some("soak".into()),
        product: Some("synthetic trigger".into()),
        bus: "99".into(),
        port_chain: vec![9],
        address: 99,
        class: 0,
        interface_classes: vec![3],
    }
}

/// Real backend with every apply turned into a dry run.
struct DryRun(Box<dyn DisplayBackend>);
impl DisplayBackend for DryRun {
    fn name(&self) -> &'static str {
        "mutter (dry-run)"
    }
    fn list(&self) -> Result<Vec<jankykvm_core::display::Display>, DisplayError> {
        self.0.list()
    }
    fn apply(&self, t: &Target, _m: ApplyMode) -> Result<ApplyReport, DisplayError> {
        self.0.apply(t, ApplyMode::DryRun)
    }
    fn snapshot(&self) -> Result<Snapshot, DisplayError> {
        self.0.snapshot()
    }
    fn restore(&self, _s: &Snapshot) -> Result<RestoreReport, DisplayError> {
        Err(DisplayError("dry-run soak never restores".into()))
    }
}

fn config_for(args: &Args) -> Result<Config, String> {
    let trigger =
        "[trigger]\nmatch = [{ vid = \"dead\", pid = \"beef\" }]\ndebounce_ms = 0\nsettle_ms = 0\n";
    let mut cfg = if args.backend == Backend::Mock {
        Config::from_toml(&format!(
            "{trigger}\
             [[displays]]\nkey = \"connector:eDP-1\"\non_connect = \"enable\"\non_disconnect = \"enable_primary\"\n\
             [[displays]]\nkey = \"edid:MOCK:EXT:1\"\non_connect = \"enable_primary\"\non_disconnect = \"disable\"\n"
        ))
        .map_err(|e| format!("{e:?}"))?
    } else {
        let path = args
            .config
            .clone()
            .or_else(jankykvm_core::config::default_path)
            .ok_or("no config path")?;
        let mut c = Config::load(&path).map_err(|e| e.to_string())?;
        let t = Config::from_toml(trigger).map_err(|e| format!("{e:?}"))?;
        c.trigger = t.trigger;
        if args.backend == Backend::MutterReal {
            c.trigger.debounce_ms = 1500;
            c.trigger.settle_ms = 800;
        }
        c
    };
    cfg.safety.skip_while_locked = false;
    cfg.safety.max_applies_per_minute = 60;
    Ok(cfg)
}

/// Least-squares slope of y over x.
fn slope(xs: &[f64], ys: &[f64]) -> f64 {
    let n = xs.len() as f64;
    if n < 2.0 {
        return 0.0;
    }
    let (mx, my) = (xs.iter().sum::<f64>() / n, ys.iter().sum::<f64>() / n);
    let (mut num, mut den) = (0.0, 0.0);
    for (x, y) in xs.iter().zip(ys) {
        num += (x - mx) * (y - my);
        den += (x - mx) * (x - mx);
    }
    if den == 0.0 { 0.0 } else { num / den }
}

struct Row {
    cycle: u64,
    ms: u128,
    s: ProcSample,
}

fn main() -> ExitCode {
    // Dropped at the end of main → writes the profile.
    #[cfg(feature = "dhat-heap")]
    let _profiler = {
        let _ = std::fs::create_dir_all("soak-results");
        dhat::Profiler::builder()
            .file_name("soak-results/dhat-heap.json")
            .build()
    };
    match real_main() {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::from(1),
        Err(e) => {
            eprintln!("jankykvm-soak: {e}");
            ExitCode::from(2)
        }
    }
}

fn real_main() -> Result<bool, String> {
    let mut args = Args::parse();
    if args.backend == Backend::MutterReal {
        if !args.i_am_at_the_machine {
            return Err(
                "mutter-real really switches your displays; pass --i-am-at-the-machine".into(),
            );
        }
        args.cycles = args.cycles.min(50);
    }
    let pace = if args.backend == Backend::MutterReal {
        Duration::from_secs(10)
    } else {
        Duration::ZERO
    };
    let cfg = config_for(&args)?;
    let backend: Box<dyn DisplayBackend> = match args.backend {
        Backend::Mock => {
            Box::new(jankykvm_display::mock::MockDisplayBackend::laptop_plus_external())
        }
        Backend::MutterDryRun => Box::new(DryRun(
            jankykvm_display::detect().map_err(|e| e.to_string())?,
        )),
        Backend::MutterReal => jankykvm_display::detect().map_err(|e| e.to_string())?,
    };

    let (tx, rx) = std::sync::mpsc::channel::<Msg>();
    let (feed_tx, feed_rx) = std::sync::mpsc::channel::<UsbEvent>();
    let watcher = jankykvm_usb::MockUsbWatcher::with_feed([], feed_rx);
    jankykvm_daemon::spawn_usb(watcher, tx.clone())?;

    let acted = Arc::new(AtomicU64::new(0));
    let rows: Arc<Mutex<Vec<Row>>> = Arc::new(Mutex::new(Vec::new()));
    let (cycles, every) = (args.cycles, args.sample_every.max(1));
    let feeder = {
        let (acted, rows, tx) = (acted.clone(), rows.clone(), tx.clone());
        std::thread::Builder::new()
            .name("soak-feeder".into())
            .spawn(move || -> Result<(), String> {
                let t0 = Instant::now();
                let mut expect = 0;
                let wait = |n: u64| -> Result<(), String> {
                    let deadline = Instant::now() + Duration::from_secs(60);
                    while acted.load(Ordering::SeqCst) < n {
                        if Instant::now() > deadline {
                            return Err(format!("loop stalled waiting for decision #{n}"));
                        }
                        std::thread::sleep(Duration::from_micros(50));
                    }
                    Ok(())
                };
                for c in 0..=cycles {
                    if c % every == 0 {
                        let s = sample()?;
                        rows.lock().unwrap().push(Row {
                            cycle: c,
                            ms: t0.elapsed().as_millis(),
                            s,
                        });
                    }
                    if c == cycles {
                        break;
                    }
                    for ev in [
                        UsbEvent::Connected(dongle()),
                        UsbEvent::Disconnected(dongle()),
                    ] {
                        feed_tx.send(ev).map_err(|_| "USB thread gone")?;
                        expect += 1;
                        wait(expect)?;
                        std::thread::sleep(pace);
                    }
                }
                let _ = tx.send(Msg::Shutdown);
                Ok(())
            })
            .map_err(|e| e.to_string())?
    };

    let mut pipeline = Pipeline::new(cfg, vec![]);
    pipeline.set_rate_window_for_soak(Duration::from_millis(1));
    let mut log_lines = 0u64;
    let mut logf = |_l: String| log_lines += 1;
    let started = Instant::now();
    let mut d = Daemon {
        pipeline,
        backend: backend.as_ref(),
        probe: &NeverLocked,
        config_path: PathBuf::from("(soak)"),
        placements: None,
        write_apply_log: false,
        sounds: false,
        sounds_started: 0,
        act_counter: Some(acted.clone()),
        periodic: jankykvm_daemon::metrics::Periodic::new(
            &Default::default(),
            Duration::from_secs(3600),
        ),
        stats: Arc::new(Mutex::new(String::new())),
        started_unix: 0,
        monitor_poll: jankykvm_daemon::MONITOR_POLL,
        log: &mut logf,
    };
    let run = d.run(&rx);
    let counters = d.pipeline.counters.clone();
    let latency = d.pipeline.latency();
    feeder.join().map_err(|_| "feeder panicked")??;
    run?;
    let wall = started.elapsed();

    let rows = std::mem::take(&mut *rows.lock().unwrap());
    let name = match args.backend {
        Backend::Mock => "mock",
        Backend::MutterDryRun => "mutter-dry-run",
        Backend::MutterReal => "mutter-real",
    };
    let out = args
        .out
        .clone()
        .unwrap_or_else(|| PathBuf::from(format!("soak-results/{name}-{cycles}.csv")));
    if let Some(dir) = out.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    let mut f = std::fs::File::create(&out).map_err(|e| format!("{}: {e}", out.display()))?;
    writeln!(
        f,
        "cycle,elapsed_ms,rss_kb,fds,threads,cpu_ticks,children,zombies"
    )
    .map_err(|e| e.to_string())?;
    for r in &rows {
        writeln!(
            f,
            "{},{},{},{},{},{},{},{}",
            r.cycle,
            r.ms,
            r.s.rss_kb,
            r.s.fds,
            r.s.threads,
            r.s.cpu_ticks,
            r.s.children,
            r.s.zombies
        )
        .map_err(|e| e.to_string())?;
    }

    let tail = &rows[rows.len() / 5..];
    let xs: Vec<f64> = tail.iter().map(|r| r.cycle as f64 / 1000.0).collect();
    let col =
        |g: fn(&ProcSample) -> u64| -> Vec<f64> { tail.iter().map(|r| g(&r.s) as f64).collect() };
    let rss = slope(&xs, &col(|s| s.rss_kb));
    let fds = slope(&xs, &col(|s| s.fds));
    let thr = slope(&xs, &col(|s| s.threads));
    // Slowdown: ms per cycle in the first vs last fifth of the run.
    let per_cycle = |a: &Row, b: &Row| (b.ms - a.ms) as f64 / (b.cycle - a.cycle).max(1) as f64;
    let n = rows.len();
    let (early, late) = if n >= 10 {
        (
            per_cycle(&rows[0], &rows[n / 5]),
            per_cycle(&rows[n - 1 - n / 5], &rows[n - 1]),
        )
    } else {
        (0.0, 0.0)
    };
    let zombies = rows.iter().map(|r| r.s.zombies).max().unwrap_or(0);
    let checks = [
        ("RSS slope (KiB / 1000 cycles)", rss, args.max_rss_slope),
        ("FD slope (/ 1000 cycles)", fds, args.max_fd_slope),
        ("thread slope (/ 1000 cycles)", thr, args.max_thread_slope),
        ("zombie children (max)", zombies as f64, 0.0),
    ];
    let mut pass = true;
    let first = &rows[0].s;
    let last = &rows[n - 1].s;
    let mut report = format!(
        "jankykvm soak: backend={name} cycles={cycles} decisions={} wall={:.1}s\n\
         counters: {counters:?}\n\
         event→apply latency ms (p50,p95,max): {latency:?}\n\
         first sample: rss={}KiB fds={} threads={}; last: rss={}KiB fds={} threads={}\n\
         ms/cycle: first fifth {early:.3}, last fifth {late:.3}\n\
         loop log lines: {log_lines}\n",
        acted.load(Ordering::SeqCst),
        wall.as_secs_f64(),
        first.rss_kb,
        first.fds,
        first.threads,
        last.rss_kb,
        last.fds,
        last.threads,
    );
    for (what, v, max) in checks {
        let ok = v <= max;
        pass &= ok;
        report += &format!(
            "{} {what}: {v:.3} (limit {max})\n",
            if ok { "PASS" } else { "FAIL" }
        );
    }
    report += &format!(
        "RESULT: {}\nCSV: {}\n",
        if pass { "PASS" } else { "FAIL" },
        out.display()
    );
    print!("{report}");
    std::fs::write(out.with_extension("txt"), &report).map_err(|e| e.to_string())?;
    Ok(pass)
}
