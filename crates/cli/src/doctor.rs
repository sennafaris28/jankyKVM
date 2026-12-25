//! `jankykvm doctor`: one read-only pass over everything jankykvm depends on,
//! with a hint per failure. Changes nothing.

use crate::Res;

fn line(ok: bool, what: &str, detail: &str) {
    let mark = if ok { "ok  " } else { "FAIL" };
    println!(
        "[{mark}] {what}: {}",
        jankykvm_core::usb::sanitize_for_terminal(detail, 400)
    );
}

pub(crate) fn run(cfg_path: Option<std::path::PathBuf>) -> Res {
    let mut fails = 0;
    let mut check = |ok: bool, what: &str, detail: String| {
        if !ok {
            fails += 1;
        }
        line(ok, what, &detail);
    };

    println!(
        "jankykvm {} on {} ({})",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH
    );

    match jankykvm_usb::list_devices() {
        Ok(d) => check(true, "USB enumeration", format!("{} devices", d.len())),
        Err(e) => check(false, "USB enumeration", e.to_string()),
    }

    let backend = jankykvm_display::detect();
    let displays = match &backend {
        Ok(b) => match b.list() {
            Ok(ds) => {
                check(
                    true,
                    "display backend",
                    format!("{}, {} display(s)", b.name(), ds.len()),
                );
                Some(ds)
            }
            Err(e) => {
                check(
                    false,
                    "display backend",
                    format!("{}: list failed: {e}", b.name()),
                );
                None
            }
        },
        Err(e) => {
            check(false, "display backend", e.to_string());
            None
        }
    };

    let path = crate::config_cmd::resolve_path(cfg_path)?;
    match jankykvm_core::config::Config::load(&path) {
        Ok(c) => {
            check(true, "config", path.display().to_string());
            if let Some(ds) = &displays {
                let keys: Vec<&str> = ds.iter().map(|d| d.key.as_str()).collect();
                let unknown: Vec<&str> = c
                    .displays
                    .iter()
                    .map(|r| r.key.as_str())
                    .filter(|k| !keys.contains(k))
                    .collect();
                if !unknown.is_empty() {
                    println!(
                        "       note: configured but not connected now: {}",
                        unknown.join(", ")
                    );
                }
            }
        }
        Err(e) => check(
            false,
            "config",
            format!("{e} (try `jankykvm config init --trigger VID:PID`)"),
        ),
    }

    match jankykvm_daemon::ipc::request("stats") {
        Ok(l) => {
            let v: serde_json::Value = serde_json::from_str(&l).unwrap_or_default();
            let me = env!("CARGO_PKG_VERSION");
            let theirs = v["version"].as_str().unwrap_or("0.1.8 or older");
            let same = theirs == me;
            check(
                same,
                "daemon",
                format!(
                    "running, pid {}, version {theirs}{}",
                    v["pid"],
                    if same {
                        String::new()
                    } else {
                        format!(" but this is {me} (restart it, or `jankykvm service install`)")
                    }
                ),
            );
        }
        Err(e) => check(
            false,
            "daemon",
            format!(
                "not reachable ({e}); start it with `jankykvm run` or `jankykvm service install`"
            ),
        ),
    }

    let arts = crate::service::artifacts();
    let installed = arts.iter().filter(|a| a.2).count();
    if installed == 0 {
        println!("[--  ] autostart: not installed (`jankykvm service install`)");
    } else {
        for (what, p, present) in arts {
            check(present, what, p.display().to_string());
        }
    }

    if let Some(i) = crate::service::installed_version() {
        let me = jankykvm_update::current();
        let (ok, text) = match i {
            Ok(v) if v == me => (true, v.to_string()),
            Ok(v) => (
                false,
                format!(
                    "{v}, but this is {me}. Login starts the installed one; `service install` with the version you want replaces it"
                ),
            ),
            Err(e) => (false, e),
        };
        check(ok, "installed version", text);
    }

    if fails == 0 {
        println!("all good.");
        Ok(())
    } else {
        Err(format!("{fails} check(s) failed").into())
    }
}
