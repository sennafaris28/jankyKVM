//! `jankykvm run | stats | reload | stop`.

use crate::Res;

pub(crate) fn run(cfg_path: Option<std::path::PathBuf>) -> Res {
    let path = crate::config_cmd::resolve_path(cfg_path)?;
    jankykvm_daemon::run(path)?;
    Ok(())
}

/// `jankykvm run --background`: the daemon with no terminal (the Windows logon
/// task, the settings window's "Run daemon"). Logs to `<state dir>/daemon.log`.
pub(crate) fn run_background(cfg_path: Option<std::path::PathBuf>) -> Res {
    use std::io::Write;
    jankykvm_daemon::close_own_console();
    let log = log_path().ok_or("no state dir")?;
    jankykvm_daemon::log_to_file(&log)?;
    let note = move |s: String| {
        if let Ok(mut f) = std::fs::OpenOptions::new().append(true).open(&log) {
            let _ = writeln!(f, "{} jankykvm: {s}", jankykvm_daemon::pipeline::unix_now());
        }
    };
    // Panics and errors would otherwise vanish with no console.
    let n = note.clone();
    std::panic::set_hook(Box::new(move |info| n(format!("PANIC: {info}"))));
    // One that's just been stopped may still be on its way out.
    let dir = jankykvm_daemon::ipc::runtime_dir()?;
    jankykvm_daemon::ipc::wait_for_no_daemon(&dir, std::time::Duration::from_secs(10));
    run(cfg_path).inspect_err(|e| note(format!("exiting: {e}")))
}

pub(crate) fn log_path() -> Option<std::path::PathBuf> {
    jankykvm_core::config::state_dir().map(|d| d.join("daemon.log"))
}

#[cfg(any(unix, windows))]
fn ask(cmd: &str) -> Result<serde_json::Value, Box<dyn std::error::Error>> {
    let line = jankykvm_daemon::ipc::request(cmd)?;
    let v: serde_json::Value = serde_json::from_str(&line)?;
    if v["ok"] != serde_json::Value::Bool(true) {
        return Err(v["error"]
            .as_str()
            .unwrap_or("daemon returned an error")
            .into());
    }
    Ok(v)
}

#[cfg(not(any(unix, windows)))]
fn ask(_cmd: &str) -> Result<serde_json::Value, Box<dyn std::error::Error>> {
    Err("daemon IPC isn't available on this OS".into())
}

pub(crate) fn stats(json: bool) -> Res {
    let v = ask("stats")?;
    if json {
        println!("{v}");
        return Ok(());
    }
    let s = |k: &str| {
        v[k].as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| v[k].to_string())
    };
    let clean = |x: String| jankykvm_core::usb::sanitize_for_terminal(&x, 300);
    let up = v["started_unix"]
        .as_u64()
        .map(|t| jankykvm_daemon::pipeline::unix_now().saturating_sub(t));
    println!(
        "daemon {}, pid {}, up {}",
        v["version"]
            .as_str()
            .map_or("0.1.8 or older".into(), |x| clean(x.to_owned())),
        v["pid"],
        up.map_or("?".into(), |s| format!(
            "{}h{:02}m{:02}s",
            s / 3600,
            s / 60 % 60,
            s % 60
        ))
    );
    println!("backend:  {}", clean(s("backend")));
    println!("config:   {}", clean(s("config")));
    println!("state:    {}", clean(s("state")));
    println!(
        "trigger:  {}",
        if v["trigger_present"] == true {
            "present"
        } else {
            "absent"
        }
    );
    if let Some(e) = v["last_event"].as_str() {
        println!("last event: {}", clean(e.to_owned()));
    }
    if let Some(a) = v["last_apply"].as_object() {
        println!(
            "last apply: {} at unix {}: {} ({} ms)",
            a["profile"].as_str().unwrap_or("?"),
            a["at_unix"],
            clean(a["result"].as_str().unwrap_or("?").to_owned()),
            a["latency_ms"]
        );
    }
    if let Some(l) = v["latency_ms"].as_object() {
        println!(
            "event→apply latency ms: p50 {} p95 {} max {}",
            l["p50"], l["p95"], l["max"]
        );
    }
    if let Some(pr) = v["process"].as_object() {
        println!(
            "process:  rss {} KiB, {} fds, {} threads, children {} (zombies {}), cpu {} over the last {}s",
            pr["rss_kb"],
            pr["fds"],
            pr["threads"],
            pr["children"],
            pr["zombies"],
            v["cpu_pct_last_interval"]
                .as_f64()
                .map_or("n/a yet".into(), |c| format!("{c:.3}%")),
            v["metrics_interval_s"]
        );
    }
    let wd = &v["watchdog"];
    println!(
        "watchdog: rss ≤ {} KiB, fds ≤ baseline+{}, threads ≤ baseline+{}{}",
        wd["max_rss_kb"],
        wd["max_fd_growth"],
        wd["max_thread_growth"],
        wd["baseline"].as_object().map_or(
            " (baseline after the first minute)".into(),
            |b| format!(" (baseline: {} fds, {} threads)", b["fds"], b["threads"])
        )
    );
    println!("counters:");
    if let Some(c) = v["counters"].as_object() {
        for (k, n) in c {
            println!("  {k:<22} {n}");
        }
    }
    Ok(())
}

pub(crate) fn reload() -> Res {
    let v = ask("reload")?;
    println!(
        "{}",
        jankykvm_core::usb::sanitize_for_terminal(v["message"].as_str().unwrap_or("reloaded"), 500)
    );
    Ok(())
}

/// Ask the daemon to quit, then wait until it's gone (it finishes a switch in
/// progress first, up to ~25 s with a waking monitor and a rollback).
pub(crate) fn stop() -> Res {
    let pid = ask("stats").ok().map(|v| v["pid"].to_string());
    ask("quit")?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(40);
    while std::time::Instant::now() < deadline {
        if jankykvm_daemon::ipc::request("stats").is_err() {
            println!(
                "daemon stopped (pid {}). It starts again at next login if autostart is installed; `jankykvm run` starts it now.",
                pid.as_deref().unwrap_or("?")
            );
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    Err("the daemon accepted `quit` but is still running after 40 s".into())
}
