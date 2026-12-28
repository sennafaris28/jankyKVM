//! `jankykvm config …`

use std::path::PathBuf;

use jankykvm_core::config::{self, Config};
use jankykvm_core::usb::VidPid;

use crate::Res;

pub(crate) fn resolve_path(
    explicit: Option<PathBuf>,
) -> Result<PathBuf, Box<dyn std::error::Error>> {
    explicit
        .or_else(config::default_path)
        .ok_or_else(|| "can't determine the per-user config directory; pass --config".into())
}

pub(crate) fn path(explicit: Option<PathBuf>) -> Res {
    println!("{}", resolve_path(explicit)?.display());
    Ok(())
}

pub(crate) fn init(explicit: Option<PathBuf>, trigger: VidPid, force: bool) -> Res {
    let path = resolve_path(explicit)?;
    if path.exists() && !force {
        return Err(format!(
            "{} already exists (use --force to overwrite)",
            path.display()
        )
        .into());
    }
    let backend = jankykvm_display::detect()?;
    let displays = backend.list()?;
    let cfg = config::starter(trigger, &displays);
    cfg.save(&path)?;
    println!(
        "wrote {} ({} display(s), trigger {trigger}). Review it, then try:\n  jankykvm display apply on_connect --dry-run\n  jankykvm display apply on_disconnect --dry-run",
        path.display(),
        displays.len()
    );
    Ok(())
}

pub(crate) fn check(explicit: Option<PathBuf>) -> Res {
    let path = resolve_path(explicit)?;
    let mut cfg = Config::load(&path)?;
    println!("{}: syntax and static rules OK", path.display());
    let backend = jankykvm_display::detect()?;
    let displays = backend.list()?;
    let mut known: Vec<&str> = displays.iter().map(|d| d.key.as_str()).collect();
    for (old, new) in cfg.follow_serial_changes(&known) {
        println!("  note: {new} uses the rule for {old} (same model, its EDID serial changed)");
    }
    for r in &cfg.displays {
        if !known.contains(&r.key.as_str()) {
            println!(
                "  note: {} is configured but not connected right now",
                r.key
            );
            known.push(&r.key);
        }
    }
    for d in &displays {
        if cfg.rule(&d.key).is_none() {
            println!(
                "  note: {} ({}) has no rule; it will be left alone",
                d.key, d.connector
            );
        }
    }
    let issues = cfg.check_not_all_off(&known);
    if issues.is_empty() {
        println!("  safety: no profile turns every known display off");
        Ok(())
    } else {
        for i in &issues {
            eprintln!("  error: {i}");
        }
        Err("config would turn every display off".into())
    }
}
