//! Polls the daemon's `stats` over the per-user socket every 3 s while the
//! settings window is visible. Runs on its own thread so a hung daemon can
//! never freeze the UI (the socket has 2 s timeouts anyway).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

#[derive(Debug, Clone, Default)]
pub struct Status {
    pub running: bool,
    pub daemon: String,
    pub last_event: String,
    pub last_apply: String,
    pub metrics: String,
    pub counters: String,
}

fn fmt_unix(t: u64) -> String {
    let now = jankykvm_daemon::pipeline::unix_now();
    let ago = now.saturating_sub(t);
    if ago < 120 {
        format!("{ago} s ago")
    } else if ago < 7200 {
        format!("{} min ago", ago / 60)
    } else {
        format!("{} h ago", ago / 3600)
    }
}

pub fn summarize(line: Result<String, String>) -> Status {
    let clean = |s: &str| jankykvm_core::usb::sanitize_for_terminal(s, 300);
    let v: serde_json::Value =
        match line.and_then(|l| serde_json::from_str(&l).map_err(|e| e.to_string())) {
            Ok(v) => v,
            Err(e) => {
                return Status {
                    daemon: format!("not running ({})", clean(&e)),
                    ..Default::default()
                };
            }
        };
    let up = v["started_unix"].as_u64().map(fmt_unix).unwrap_or_default();
    let me = env!("CARGO_PKG_VERSION");
    let version = match v["version"].as_str() {
        Some(x) if x == me => format!("version {me}"),
        x => format!(
            "⚠ version {}, but this window is {me}: the daemon needs an update or a restart",
            x.map_or("0.1.8 or older".into(), clean)
        ),
    };
    let mut s = Status {
        running: true,
        daemon: format!(
            "running, {version}; pid {}, started {up}; state: {}; trigger {}",
            v["pid"],
            clean(v["state"].as_str().unwrap_or("?")),
            if v["trigger_present"] == true {
                "present"
            } else {
                "absent"
            }
        ),
        ..Default::default()
    };
    if let Some(e) = v["last_event"].as_str() {
        // "<unix> <text>"
        let (t, rest) = e.split_once(' ').unwrap_or(("", e));
        s.last_event = format!(
            "{} ({})",
            clean(rest),
            t.parse().map(fmt_unix).unwrap_or_default()
        );
    } else {
        s.last_event = "none since the daemon started".into();
    }
    if let Some(a) = v["last_apply"].as_object() {
        s.last_apply = format!(
            "{}: {} ({} ms after the event, {})",
            a["profile"].as_str().unwrap_or("?"),
            clean(a["result"].as_str().unwrap_or("?")),
            a["latency_ms"],
            a["at_unix"].as_u64().map(fmt_unix).unwrap_or_default()
        );
    } else {
        s.last_apply = "none since the daemon started".into();
    }
    if let Some(p) = v["process"].as_object() {
        s.metrics = format!(
            "RSS {} KiB · {} FDs · {} threads · children {} (zombies {}) · CPU {}",
            p["rss_kb"],
            p["fds"],
            p["threads"],
            p["children"],
            p["zombies"],
            v["cpu_pct_last_interval"]
                .as_f64()
                .map_or("n/a yet".into(), |c| format!("{c:.3} %"))
        );
    }
    if s.metrics.is_empty() {
        s.metrics = "not reported (daemon is older than this GUI; restart it)".into();
    }
    if let Some(c) = v["counters"].as_object() {
        s.counters = c
            .iter()
            .filter(|(_, n)| n.as_u64() != Some(0))
            .map(|(k, n)| format!("{k} {n}"))
            .collect::<Vec<_>>()
            .join(" · ");
        if s.counters.is_empty() {
            s.counters = "all zero".into();
        }
    }
    s
}

pub fn now() -> Status {
    summarize(jankykvm_daemon::ipc::request("stats"))
}

pub fn spawn(visible: Arc<AtomicBool>, on_status: impl Fn(Status) + Send + 'static) {
    std::thread::Builder::new()
        .name("status-poll".into())
        .spawn(move || {
            loop {
                if visible.load(Ordering::Relaxed) {
                    on_status(now());
                }
                std::thread::sleep(Duration::from_secs(3));
            }
        })
        .expect("spawning status poller");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn not_running_and_running() {
        assert!(
            summarize(Err("nothing listening".into()))
                .daemon
                .starts_with("not running")
        );
        let s = summarize(Ok(r#"{"ok":true,"pid":42,"started_unix":0,"state":"idle","trigger_present":true,
            "last_event":"0 trigger 3554:f58a connected at 001-1.4","counters":{"applies_ok":2,"collapsed":0},
            "process":{"rss_kb":6420,"fds":12,"threads":10,"children":0,"zombies":0}}"#
            .into()));
        assert!(s.running && !summarize(Err("x".into())).running);
        assert!(s.daemon.contains("pid 42") && s.daemon.contains("present"));
        assert!(s.last_event.starts_with("trigger 3554:f58a connected"));
        assert_eq!(s.counters, "applies_ok 2");
        assert!(s.metrics.contains("6420 KiB"));
        assert!(s.daemon.contains("0.1.8 or older"), "{}", s.daemon);
        let d = |v: &str| summarize(Ok(format!(r#"{{"ok":true,"version":"{v}"}}"#))).daemon;
        assert!(d("0.0.1").contains("⚠ version 0.0.1"));
        assert!(!d(env!("CARGO_PKG_VERSION")).contains('⚠'));
    }
}
