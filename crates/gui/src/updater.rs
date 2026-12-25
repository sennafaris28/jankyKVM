//! The About tab's update button. Contacts GitHub only when it's clicked;
//! download, verification and the install itself are `jankykvm_update`.

use crate::{App, post};
use jankykvm_core::usb::sanitize_for_terminal;
use jankykvm_update::{self as update, Check, Version};
use std::path::PathBuf;

pub const IDLE: &str = "Asks GitHub for the newest release, only when you click.";

fn idle(a: &App, text: &str, to: Option<Version>) {
    let ui = a.ui();
    ui.set_update_busy(false);
    ui.set_busy(false);
    ui.set_update_text(sanitize_for_terminal(text, 600).into());
    ui.set_update_to(to.map(|v| v.to_string()).unwrap_or_default().into());
}

pub fn check(a: &mut App) {
    let ui = a.ui();
    if ui.get_update_busy() {
        return;
    }
    ui.set_update_busy(true);
    ui.set_update_to("".into());
    ui.set_update_text("Checking…".into());
    std::thread::spawn(|| {
        let r = update::check();
        post(move |a| match r {
            Ok(Check::Available(v)) => idle(
                a,
                &format!(
                    "Version {v} is available ({}). Updating closes this window; jankyKVM comes back in the tray.",
                    update::page(v)
                ),
                Some(v),
            ),
            Ok(Check::Unsigned(v)) => idle(
                a,
                &format!(
                    "Version {v} is published but not signed yet, so it can't be installed from here. Try again later."
                ),
                None,
            ),
            Ok(Check::UpToDate) => idle(a, "You have the latest version.", None),
            Err(e) => idle(a, &format!("Couldn't check: {e}"), None),
        });
    });
}

pub fn install(a: &mut App) {
    let ui = a.ui();
    let Ok(v) = ui.get_update_to().parse::<Version>() else {
        return;
    };
    // A running or unconfirmed test must be settled first; the button is
    // disabled then, but don't rely on it.
    if ui.get_update_busy() || ui.get_busy() || ui.get_confirming() {
        return;
    }
    if ui.get_dirty() {
        ui.set_update_text(
            "You have unsaved changes. Save or discard them first, then update.".into(),
        );
        return;
    }
    // `busy` also blocks display tests and saving while we replace the app.
    ui.set_update_busy(true);
    ui.set_busy(true);
    ui.set_update_text(format!("Downloading {v} and checking its signature…").into());
    // Only a non-default config has to be passed on.
    let config = Some(a.cfg_path.clone())
        .filter(|p| Some(p) != jankykvm_core::config::default_path().as_ref())
        .and_then(|p| std::path::absolute(p).ok());
    std::thread::spawn(move || {
        let r = run(v, config);
        // Normally the installer has already asked us to quit by now.
        post(move |a| match r {
            Ok(()) => idle(
                a,
                &format!("Updated to {v}. Quit and reopen jankyKVM to use it."),
                None,
            ),
            Err(e) => idle(a, &format!("Update failed: {e}"), Some(v)),
        });
    });
}

fn run(v: Version, config: Option<PathBuf>) -> Result<(), String> {
    let staged = update::prepare(v, config.as_deref())?;
    post(move |a| {
        a.ui()
            .set_update_text(format!("Signature OK. Installing {v}…").into())
    });
    let (mut child, log) = staged.install_detached(config.as_deref())?;
    let st = child.wait().map_err(|e| e.to_string())?;
    if st.success() {
        Ok(())
    } else {
        Err(format!(
            "the installer stopped ({st}); see {}",
            log.display()
        ))
    }
}
