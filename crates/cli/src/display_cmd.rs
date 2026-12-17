//! `jankykvm display …`

use std::io::{self, Write};

use jankykvm_core::display::Display;
use serde_json::{Value, json};

use crate::{Res, opt_clean};

fn display_json(d: &Display) -> Value {
    let mode = |m: &Option<jankykvm_core::display::Mode>| {
        m.as_ref()
            .map(|m| json!({ "width": m.width, "height": m.height, "refresh_hz": m.refresh_hz }))
    };
    json!({
        "key": d.key,
        "connector": d.connector,
        "vendor": d.vendor,
        "model": d.model,
        "serial": d.serial,
        "name": d.name,
        "builtin": d.builtin,
        "enabled": d.enabled,
        "primary": d.primary,
        "current_mode": mode(&d.current_mode),
        "preferred_mode": mode(&d.preferred_mode),
        "position": d.position.map(|(x, y)| json!({ "x": x, "y": y })),
        "scale": d.scale,
        "mirrored_with": d.mirrored_with,
    })
}

pub(crate) fn list(json_out: bool) -> Res {
    let backend = jankykvm_display::detect()?;
    let displays = backend.list()?;
    let mut w = io::stdout().lock();
    if json_out {
        let arr: Vec<Value> = displays.iter().map(display_json).collect();
        let doc = json!({ "backend": backend.name(), "displays": arr });
        writeln!(w, "{}", serde_json::to_string_pretty(&doc)?)?;
        return Ok(());
    }
    // EDID strings come from the monitor (or anything pretending to be one), so
    // they get the same terminal sanitising as USB strings.
    writeln!(
        w,
        "{:<38} {:<26} {:<9} {:<18} {:<11} {:<5} STATE",
        "KEY", "NAME", "CONNECTOR", "MODE", "POSITION", "SCALE"
    )?;
    for d in &displays {
        let mode = d
            .current_mode
            .as_ref()
            .map_or_else(|| "-".to_owned(), ToString::to_string);
        let pos = d
            .position
            .map_or_else(|| "-".to_owned(), |(x, y)| format!("{x},{y}"));
        let scale = d.scale.map_or_else(|| "-".to_owned(), |s| format!("{s}"));
        let mut state = d.state_label().to_owned();
        if d.builtin {
            state.push_str(", built-in");
        }
        if !d.mirrored_with.is_empty() {
            state.push_str(", mirrored");
        }
        writeln!(
            w,
            "{:<38} {:<26} {:<9} {:<18} {:<11} {:<5} {state}",
            opt_clean(Some(&d.key), 38),
            opt_clean(Some(&d.name), 25),
            opt_clean(Some(&d.connector), 9),
            mode,
            pos,
            scale,
        )?;
    }
    writeln!(w, "\n{} display(s) via {}.", displays.len(), backend.name())?;
    Ok(())
}

pub(crate) fn apply(
    cfg_path: Option<std::path::PathBuf>,
    event: jankykvm_core::config::Event,
    dry_run: bool,
    verify: bool,
    yes: bool,
) -> Res {
    use jankykvm_core::config::Config;
    use jankykvm_display::ApplyMode;
    use std::io::IsTerminal;

    if !dry_run && !yes && !io::stdin().is_terminal() {
        return Err(
            "a real apply asks \"keep these displays?\" on the terminal and reverts after 30s; \
             stdin isn't a terminal. Run it interactively, or pass --yes to skip the prompt."
                .into(),
        );
    }
    if verify && std::env::var("XDG_SESSION_TYPE").is_ok_and(|s| s == "x11") {
        return Err(
            "--verify has only been checked against Mutter's native (Wayland) backend; refusing on X11"
                .into(),
        );
    }
    let path = crate::config_cmd::resolve_path(cfg_path)?;
    let cfg = Config::load(&path)?;
    let backend = jankykvm_display::detect()?;
    let current = backend.list()?;
    let mut target = jankykvm_core::profile::resolve(&cfg, event, &current)?;

    // Remembered placements: learn from the current layout first (it may hold a
    // change made in GNOME Settings since the last switch), then hint the
    // backend. Dry runs learn in memory only and write nothing.
    let mut warnings = Vec::new();
    let store_path = jankykvm_core::placement::Placements::default_path();
    let (mut store, warn) = store_path
        .as_deref()
        .map(jankykvm_core::placement::Placements::load)
        .unwrap_or_default();
    warnings.extend(warn);
    if store.record(&current)
        && !dry_run
        && let Some(p) = &store_path
        && let Err(e) = store.save(p)
    {
        warnings.push(format!("saving {}: {e}", p.display()));
    }
    jankykvm_core::placement::attach(&mut target, &store);

    let mut w = io::stdout().lock();
    for x in &warnings {
        writeln!(
            w,
            "warning: remembered placements: {}",
            opt_clean(Some(x), 300)
        )?;
    }
    writeln!(w, "backend: {}", backend.name())?;
    writeln!(w, "config:  {}", path.display())?;
    writeln!(w, "profile: {}\n", event.name())?;
    writeln!(
        w,
        "  {:<38} {:<14}    {:<16} ACTION",
        "DISPLAY", "NOW", "TARGET"
    )?;
    for t in &target.displays {
        let now = current
            .iter()
            .find(|d| d.key == t.key)
            .map_or("?", |d| d.state_label());
        let to = match (t.enabled, t.primary, &t.mirror_of) {
            (false, _, _) => "off".to_owned(),
            (true, _, Some(_)) => "mirror".to_owned(),
            (true, true, None) => "on (primary)".to_owned(),
            (true, false, None) => "on".to_owned(),
        };
        writeln!(
            w,
            "  {:<38} {:<14} →  {to:<16} {}",
            opt_clean(Some(&t.key), 38),
            now,
            opt_clean(Some(&t.action.to_string()), 80),
        )?;
    }

    let mode = match (dry_run, verify) {
        (true, true) => ApplyMode::Verify,
        (true, false) => ApplyMode::DryRun,
        (false, _) => ApplyMode::Real,
    };
    // Captured before anything changes, for keep-or-revert.
    let snap = if mode == ApplyMode::Real {
        Some(backend.snapshot()?)
    } else {
        None
    };
    let mut log = jankykvm_daemon::applog::AppLog::open();
    if mode == ApplyMode::Real {
        use jankykvm_core::display::summarize;
        log.line(&format!(
            "apply start: profile={} config={} backend={}",
            event.name(),
            path.display(),
            backend.name()
        ));
        log.line(&format!("  before: {}", summarize(&current)));
        for t in &target.displays {
            log.line(&format!(
                "  want: {} enabled={} primary={} mirror_of={:?} (action {})",
                t.key, t.enabled, t.primary, t.mirror_of, t.action
            ));
        }
        writeln!(w, "\nApplying now (Mutter method 1, temporary)…")?;
        writeln!(
            w,
            "Checking the result (up to 12 s if a screen is waking up). The keep prompt comes next; don't type yet."
        )?;
        w.flush()?;
    }
    let report = match backend.apply(&target, mode) {
        Ok(r) => r,
        Err(e) => {
            if mode == ApplyMode::Real {
                log.line(&format!("apply FAILED: {e}"));
            }
            return Err(e.into());
        }
    };
    if mode == ApplyMode::Real {
        log.line(if report.noop {
            "apply: already in target state, nothing sent"
        } else {
            "apply: sent and confirmed by re-reading"
        });
        for (ms, sum) in &report.confirm_timeline {
            log.line(&format!("  confirm +{ms}ms: {sum}"));
        }
    }
    if !report.notes.is_empty() {
        writeln!(w, "\nnotes:")?;
        for n in &report.notes {
            writeln!(w, "  - {}", opt_clean(Some(n), 300))?;
        }
    }
    if report.noop {
        writeln!(
            w,
            "\nAlready in the target state: nothing would be called (no flicker)."
        )?;
        return Ok(());
    }
    if let Some(snap) = snap {
        drop(w); // release stdout before the interactive part
        let res = keep_or_revert(backend.as_ref(), &snap, yes, &mut log);
        if let Some(p) = &log.path {
            eprintln!("(log: {})", p.display());
        }
        return res;
    }
    writeln!(
        w,
        "\nDRY RUN, nothing was changed. A real apply would send:\n"
    )?;
    if let Some(call) = &report.call {
        write!(w, "{call}")?;
    }
    if report.verified_by_backend {
        writeln!(
            w,
            "\nVERIFIED: Mutter accepted this exact config, and the rollback config that restores the\ncurrent layout, both sent with method 0 (verify), which validates without applying."
        )?;
    }
    Ok(())
}

/// Seconds the user gets to confirm a real apply before it's reverted.
/// 30 s (was 15): a monitor that is still waking up can eat half the window
/// before you even see the prompt (owner feedback, 16/12/2026).
const KEEP_SECS: u64 = 30;

/// Input arriving this soon after the prompt was already buffered before it.
const EARLY_INPUT: std::time::Duration = std::time::Duration::from_millis(300);

/// After a real apply: keep only on an explicit "y" within `KEEP_SECS`.
/// Timeout, any other answer, or EOF restores the snapshot, so a black screen
/// fixes itself if you just wait. (Ctrl+C kills the process without reverting;
/// proper signal handling lands with the daemon in step 5.)
/// Remember the layout the user just kept.
fn remember_now(
    backend: &dyn jankykvm_display::DisplayBackend,
    log: &mut jankykvm_daemon::applog::AppLog,
) {
    if let (Ok(ds), Some(p)) = (
        backend.list(),
        jankykvm_core::placement::Placements::default_path(),
    ) {
        for e in jankykvm_core::placement::Placements::record_to_disk(&p, &ds) {
            log.line(&format!("placements: {e}"));
        }
    }
}

fn keep_or_revert(
    backend: &dyn jankykvm_display::DisplayBackend,
    snap: &jankykvm_display::Snapshot,
    yes: bool,
    log: &mut jankykvm_daemon::applog::AppLog,
) -> Res {
    use jankykvm_core::display::summarize;
    use std::sync::mpsc;
    use std::time::Duration;

    let state_now = |log: &mut jankykvm_daemon::applog::AppLog, label: &str| match backend.list() {
        Ok(ds) => log.line(&format!("  {label}: {}", summarize(&ds))),
        Err(e) => log.line(&format!("  {label}: ERROR reading state: {e}")),
    };
    println!("Applied and confirmed by re-reading the display state.");
    state_now(log, "after apply");
    if yes {
        println!("--yes: keeping it without asking.");
        log.line("keep: --yes");
        remember_now(backend, log);
        return Ok(());
    }
    let (tx, rx) = mpsc::channel::<Option<String>>();
    // stdin has no timed read in std; a helper thread blocks on it and forwards
    // every line (None = EOF). If we finish first it stays blocked until exit.
    std::thread::spawn(move || {
        loop {
            let mut line = String::new();
            match io::stdin().read_line(&mut line) {
                Ok(n) if n > 0 => {
                    if tx.send(Some(line)).is_err() {
                        return;
                    }
                }
                _ => {
                    let _ = tx.send(None);
                    return;
                }
            }
        }
    });
    let shown = std::time::Instant::now();
    let deadline = shown + Duration::from_secs(KEEP_SECS);
    let mut answer = None;
    loop {
        let now = std::time::Instant::now();
        if now >= deadline {
            break;
        }
        let left = (deadline - now).as_secs() + 1;
        eprint!("\rKeep these displays? Type y then press Enter. Reverting in {left:>2}s… ");
        let _ = io::stderr().flush();
        match rx.recv_timeout(Duration::from_millis(250)) {
            // A line that shows up right after the prompt was typed *before*
            // it, while the screens were still switching: don't let it count
            // as a decision about a layout the user hadn't seen yet.
            Ok(Some(line)) if shown.elapsed() < EARLY_INPUT => {
                log.line(&format!(
                    "prompt: ignored {:?} typed before the prompt appeared",
                    line.chars().take(20).collect::<String>()
                ));
                eprintln!("\n(ignored input typed before the prompt; answer now)");
            }
            Ok(a) => {
                answer = a;
                break;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    eprintln!();
    log.line(&match &answer {
        Some(a) => format!(
            "prompt: received {:?}",
            a.chars().take(20).collect::<String>()
        ),
        None => "prompt: no answer (timeout or stdin closed)".to_owned(),
    });
    let keep = answer
        .as_deref()
        .is_some_and(|a| a.trim().eq_ignore_ascii_case("y"));
    if keep {
        println!("Kept.");
        log.line("keep: confirmed by user");
        state_now(log, "state at keep");
        remember_now(backend, log);
        return Ok(());
    }
    println!(
        "{} — restoring the previous layout…",
        if answer.is_some() {
            "Not confirmed"
        } else {
            "No answer"
        }
    );
    log.line(&format!(
        "revert: restoring snapshot {}",
        summarize(&snap.displays)
    ));
    let r = match backend.restore(snap) {
        Ok(r) => r,
        Err(e) => {
            log.line(&format!("revert FAILED: {e}"));
            return Err(e.into());
        }
    };
    log.line(if r.noop {
        "revert: already matched snapshot"
    } else {
        "revert: restored and confirmed"
    });
    state_now(log, "after revert");
    for n in &r.notes {
        println!("  - {}", opt_clean(Some(n), 300));
    }
    println!(
        "{}",
        if r.noop {
            "Layout was already the previous one."
        } else {
            "Restored and confirmed by re-reading the display state."
        }
    );
    Ok(())
}

/// Poll interval for `display watch`. Diagnostic tool only; the daemon will use
/// Mutter's `MonitorsChanged` signal instead of polling.
const WATCH_POLL: std::time::Duration = std::time::Duration::from_millis(100);

pub(crate) fn watch() -> Res {
    let backend = jankykvm_display::detect()?;
    eprintln!(
        "jankykvm: watching display state via {} every {}ms (read-only). Ctrl+C to stop.",
        backend.name(),
        WATCH_POLL.as_millis()
    );
    eprintln!("legend: * = primary, =X = mirrored with X");
    let start = std::time::Instant::now();
    let mut last = String::new();
    loop {
        let now = match backend.list() {
            Ok(ds) => jankykvm_core::display::summarize(&ds),
            Err(e) => format!("ERROR reading state: {e}"),
        };
        if now != last {
            let mut w = io::stdout().lock();
            writeln!(
                w,
                "[{:>9.3}s] {}",
                start.elapsed().as_secs_f64(),
                opt_clean(Some(&now), 500)
            )?;
            w.flush()?;
            last = now;
        }
        std::thread::sleep(WATCH_POLL);
    }
}
