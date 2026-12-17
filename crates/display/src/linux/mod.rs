//! Linux backend detection.
//!
//! Detection order (first match wins):
//! 1. `org.gnome.Mutter.DisplayConfig` owned on the session bus → GNOME (Wayland or X11).
//! 2. KDE Plasma (`XDG_CURRENT_DESKTOP` contains `KDE`) → kscreen-doctor  *(not yet)*
//! 3. wlroots (`SWAYSOCK` / `HYPRLAND_INSTANCE_SIGNATURE`) → wlr-randr / hyprctl *(not yet)*
//! 4. `DISPLAY` set → xrandr *(not yet)*
//!
//! D-Bus name ownership beats env vars for GNOME: it's what we'll actually talk to.

use std::time::Duration;

use crate::{DisplayBackend, DisplayError};

mod mutter;
mod mutter_plan;

/// Upper bound for any single D-Bus call. A wedged compositor must not hang us.
pub(crate) const DBUS_TIMEOUT: Duration = Duration::from_secs(5);

pub(crate) fn session_bus() -> Result<zbus::blocking::Connection, DisplayError> {
    zbus::blocking::connection::Builder::session()
        .map_err(|e| DisplayError::ctx("D-Bus session bus", e))?
        .method_timeout(DBUS_TIMEOUT)
        .build()
        .map_err(|e| DisplayError::ctx("connecting to the D-Bus session bus", e))
}

fn name_has_owner(conn: &zbus::blocking::Connection, name: &str) -> Result<bool, DisplayError> {
    let reply = conn
        .call_method(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            Some("org.freedesktop.DBus"),
            "NameHasOwner",
            &(name,),
        )
        .map_err(|e| DisplayError::ctx("NameHasOwner", e))?;
    reply
        .body()
        .deserialize::<bool>()
        .map_err(|e| DisplayError::ctx("NameHasOwner reply", e))
}

fn env_has(var: &str) -> bool {
    std::env::var_os(var).is_some_and(|v| !v.is_empty())
}

pub(crate) fn detect() -> Result<Box<dyn DisplayBackend>, DisplayError> {
    // A session bus is expected on any desktop; if it's missing we can still
    // report what *would* have been picked.
    if let Ok(conn) = session_bus()
        && name_has_owner(&conn, mutter::BUS_NAME)?
    {
        return Ok(Box::new(mutter::Mutter::new(conn)));
    }
    let desktop = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default();
    let todo = |what: &str| {
        Err(DisplayError(format!(
            "detected {what}, but that backend isn't implemented yet (GNOME/Mutter is the only one so far)"
        )))
    };
    if desktop.split(':').any(|d| d.eq_ignore_ascii_case("KDE")) {
        return todo("KDE Plasma (kscreen-doctor)");
    }
    if env_has("SWAYSOCK") || env_has("HYPRLAND_INSTANCE_SIGNATURE") {
        return todo("a wlroots compositor");
    }
    if env_has("DISPLAY") {
        return todo("plain X11 (xrandr)");
    }
    Err(DisplayError(
        "no supported display server found (no Mutter on the session bus, no KDE/wlroots/X11)"
            .into(),
    ))
}
