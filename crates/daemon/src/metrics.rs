//! Self-metrics from `/proc/self` (Linux), plus the watchdog.
//!
//! Why not `sysinfo`: everything the spec asks for (RSS, FDs, threads, CPU
//! time, child processes) is a few lines of `/proc` parsing on Linux, and
//! `sysinfo` would add a large dependency tree for it. Windows/macOS get their
//! own readers (`metrics_windows.rs`, `metrics_macos.rs`).
//!
//! CPU time is `utime + stime` from `/proc/self/stat`, in USER_HZ ticks. USER_HZ
//! is part of the Linux userspace ABI and is 100 on every architecture we
//! build for (`getconf CLK_TCK` = 100 on the dev machine), so 1 tick = 10 ms.

use serde::Serialize;

pub const USER_HZ: u64 = 100;

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct ProcSample {
    pub rss_kb: u64,
    pub fds: u64,
    pub threads: u64,
    /// utime + stime, in ticks of 1/USER_HZ s.
    pub cpu_ticks: u64,
    /// Live child processes (jankykvm spawns none on GNOME; KDE/X11 backends will).
    pub children: u64,
    /// Children in state Z (exited, not reaped). Must stay 0.
    pub zombies: u64,
}

#[cfg(target_os = "linux")]
pub fn sample() -> Result<ProcSample, String> {
    let rd = |p: &str| std::fs::read_to_string(p).map_err(|e| format!("{p}: {e}"));
    let status = rd("/proc/self/status")?;
    let field = |name: &str| -> Result<u64, String> {
        status
            .lines()
            .find_map(|l| l.strip_prefix(name))
            .and_then(|v| v.split_whitespace().next())
            .and_then(|v| v.parse().ok())
            .ok_or_else(|| format!("/proc/self/status: no {name}"))
    };
    let rss_kb = field("VmRSS:")?;
    let threads = field("Threads:")?;
    let fds = std::fs::read_dir("/proc/self/fd")
        .map_err(|e| format!("/proc/self/fd: {e}"))?
        .count() as u64;
    let cpu_ticks = stat_cpu_ticks(&rd("/proc/self/stat")?)?;

    // Children of every thread of this process.
    let mut children = 0;
    let mut zombies = 0;
    if let Ok(tasks) = std::fs::read_dir("/proc/self/task") {
        for t in tasks.flatten() {
            let Ok(list) = std::fs::read_to_string(t.path().join("children")) else {
                continue;
            };
            for pid in list.split_whitespace() {
                children += 1;
                if std::fs::read_to_string(format!("/proc/{pid}/stat"))
                    .ok()
                    .and_then(|s| state_of(&s))
                    == Some('Z')
                {
                    zombies += 1;
                }
            }
        }
    }
    Ok(ProcSample {
        rss_kb,
        fds,
        threads,
        cpu_ticks,
        children,
        zombies,
    })
}

#[cfg(windows)]
#[path = "metrics_windows.rs"]
mod windows;
#[cfg(windows)]
pub use windows::sample;

#[cfg(target_os = "macos")]
#[path = "metrics_macos.rs"]
mod macos;
#[cfg(target_os = "macos")]
pub use macos::sample;

#[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
pub fn sample() -> Result<ProcSample, String> {
    Err("self-metrics aren't implemented for this OS".into())
}

#[cfg(any(target_os = "linux", test))]
/// `/proc/<pid>/stat`: the comm field is in parentheses and may contain
/// spaces, so split after the *last* ')'. Then field 3 is state, 14/15 are
/// utime/stime (1-based in proc(5)).
fn after_comm(stat: &str) -> Option<Vec<&str>> {
    let rest = &stat[stat.rfind(')')? + 1..];
    Some(rest.split_whitespace().collect())
}

#[cfg(any(target_os = "linux", test))]
fn state_of(stat: &str) -> Option<char> {
    after_comm(stat)?.first()?.chars().next()
}

#[cfg(any(target_os = "linux", test))]
fn stat_cpu_ticks(stat: &str) -> Result<u64, String> {
    let f = after_comm(stat).ok_or("/proc/self/stat: unparsable")?;
    // After comm: index 0 = field 3 (state), so field N = index N-3.
    let get = |n: usize| -> Result<u64, String> {
        f.get(n - 3)
            .and_then(|v| v.parse().ok())
            .ok_or_else(|| format!("/proc/self/stat: field {n}"))
    };
    Ok(get(14)? + get(15)?)
}

/// The daemon's periodic self-check: every `every`, sample, compute the CPU
/// share since the last sample, run the watchdog, and emit log lines.
pub struct Periodic {
    pub every: std::time::Duration,
    pub next: std::time::Instant,
    pub watchdog: Watchdog,
    last: Option<(std::time::Instant, ProcSample)>,
    /// CPU % (of one core) over the last interval.
    pub cpu_pct: Option<f64>,
    pub latest: Option<ProcSample>,
    /// Emit the 60 s metrics line (JANKYKVM_LOG=debug).
    pub debug: bool,
}

impl Periodic {
    pub fn new(cfg: &jankykvm_core::config::Watchdog, every: std::time::Duration) -> Self {
        Self {
            every,
            next: std::time::Instant::now() + every,
            watchdog: Watchdog::new(cfg),
            last: None,
            cpu_pct: None,
            latest: None,
            debug: std::env::var("JANKYKVM_LOG").is_ok_and(|v| v == "debug"),
        }
    }

    /// New limits from a reloaded config; the baseline is kept.
    pub fn set_limits(&mut self, cfg: &jankykvm_core::config::Watchdog) {
        self.watchdog.max_rss_kb = cfg.max_rss_mb * 1024;
        self.watchdog.fd_growth = cfg.max_fd_growth;
        self.watchdog.thread_growth = cfg.max_thread_growth;
    }

    /// Run if due; returns log lines.
    pub fn tick(&mut self, now: std::time::Instant) -> Vec<String> {
        if now < self.next {
            return vec![];
        }
        self.next = now + self.every;
        let s = match sample() {
            Ok(s) => s,
            Err(e) => return vec![format!("metrics: {e}")],
        };
        if let Some((t, prev)) = &self.last {
            let secs = now.duration_since(*t).as_secs_f64();
            if secs > 0.0 {
                let used = s.cpu_ticks.saturating_sub(prev.cpu_ticks) as f64 / USER_HZ as f64;
                self.cpu_pct = Some(100.0 * used / secs);
            }
        }
        let mut out = self.watchdog.check(&s);
        if self.debug {
            out.push(format!(
                "debug: metrics rss={}KiB fds={} threads={} cpu_ticks={} cpu%={} children={} zombies={}",
                s.rss_kb,
                s.fds,
                s.threads,
                s.cpu_ticks,
                self.cpu_pct.map_or("?".into(), |c| format!("{c:.3}")),
                s.children,
                s.zombies
            ));
        }
        self.last = Some((now, s.clone()));
        self.latest = Some(s);
        out
    }
}

/// Watchdog: compares samples against limits and a baseline taken at the
/// first check. Never restarts anything; it returns error lines to log, once
/// per condition until it clears.
pub struct Watchdog {
    pub max_rss_kb: u64,
    pub fd_growth: u64,
    pub thread_growth: u64,
    baseline: Option<ProcSample>,
    firing: [bool; 4],
}

impl Watchdog {
    pub fn new(cfg: &jankykvm_core::config::Watchdog) -> Self {
        Self {
            max_rss_kb: cfg.max_rss_mb * 1024,
            fd_growth: cfg.max_fd_growth,
            thread_growth: cfg.max_thread_growth,
            baseline: None,
            firing: [false; 4],
        }
    }

    pub fn baseline(&self) -> Option<&ProcSample> {
        self.baseline.as_ref()
    }

    pub fn check(&mut self, s: &ProcSample) -> Vec<String> {
        let base = self.baseline.get_or_insert_with(|| s.clone()).clone();
        let conds = [
            (
                s.rss_kb > self.max_rss_kb,
                format!("RSS {} KiB > limit {} KiB", s.rss_kb, self.max_rss_kb),
            ),
            (
                s.fds > base.fds + self.fd_growth,
                format!(
                    "open FDs {} > baseline {} + {}",
                    s.fds, base.fds, self.fd_growth
                ),
            ),
            (
                s.threads > base.threads + self.thread_growth,
                format!(
                    "threads {} > baseline {} + {}",
                    s.threads, base.threads, self.thread_growth
                ),
            ),
            (
                s.zombies > 0,
                format!("{} zombie child process(es)", s.zombies),
            ),
        ];
        let mut out = Vec::new();
        for (i, (bad, msg)) in conds.into_iter().enumerate() {
            if bad && !self.firing[i] {
                out.push(format!("ERROR: watchdog: {msg}; snapshot {s:?}"));
            } else if !bad && self.firing[i] {
                out.push(format!("watchdog: cleared ({msg})"));
            }
            self.firing[i] = bad;
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_stat_with_spaces_and_parens_in_comm() {
        let st = "1234 (jankykvm (x) y) S 1 2 3 4 5 6 7 8 9 10 42 8 0 0 20 0 9";
        assert_eq!(state_of(st), Some('S'));
        assert_eq!(stat_cpu_ticks(st).unwrap(), 50);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn samples_self() {
        let s = sample().unwrap();
        assert!(s.rss_kb > 0 && s.fds >= 3 && s.threads >= 1, "{s:?}");
        assert_eq!(s.zombies, 0);
    }

    #[test]
    fn watchdog_fires_once_and_clears() {
        let mut w = Watchdog::new(&jankykvm_core::config::Watchdog {
            max_rss_mb: 1,
            max_fd_growth: 2,
            max_thread_growth: 1,
        });
        let base = ProcSample {
            rss_kb: 500,
            fds: 10,
            threads: 5,
            ..Default::default()
        };
        assert!(w.check(&base).is_empty());
        let leaky = ProcSample {
            rss_kb: 2000,
            fds: 13,
            ..base.clone()
        };
        let out = w.check(&leaky);
        assert_eq!(out.len(), 2, "{out:?}");
        assert!(w.check(&leaky).is_empty(), "logged once");
        assert_eq!(w.check(&base).len(), 2, "both cleared");
    }
}
