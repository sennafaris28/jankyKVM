//! Linux session gates via logind on the system bus:
//! - lock state: `LockedHint` of the user's graphical session (GNOME Shell
//!   sets it when the screen locks);
//! - sleep/resume: the `PrepareForSleep(bool)` signal.
//!
//! The session is looked up on every check through
//! `/org/freedesktop/login1/user/self` → `Display`, so it also works when the
//! daemon runs as a systemd user service (which isn't inside the session).

use crate::pipeline::SessionProbe;
use zbus::blocking::Connection;
use zbus::zvariant::{OwnedObjectPath, OwnedValue};

const LOGIN1: &str = "org.freedesktop.login1";

pub struct Logind {
    conn: Connection,
}

impl Logind {
    pub fn new() -> Result<Self, String> {
        Ok(Self {
            conn: Connection::system().map_err(|e| format!("connecting to the system bus: {e}"))?,
        })
    }

    fn get(&self, path: &str, iface: &str, prop: &str) -> Result<OwnedValue, String> {
        let reply = self
            .conn
            .call_method(
                Some(LOGIN1),
                path,
                Some("org.freedesktop.DBus.Properties"),
                "Get",
                &(iface, prop),
            )
            .map_err(|e| format!("logind {iface}.{prop}: {e}"))?;
        reply
            .body()
            .deserialize::<OwnedValue>()
            .map_err(|e| format!("decoding logind {prop}: {e}"))
    }

    /// Object path of the user's graphical session.
    pub fn display_session(&self) -> Result<String, String> {
        let v = self.get(
            "/org/freedesktop/login1/user/self",
            "org.freedesktop.login1.User",
            "Display",
        )?;
        let (id, path): (String, OwnedObjectPath) = v
            .try_into()
            .map_err(|e| format!("decoding logind Display: {e}"))?;
        if id.is_empty() || path.as_str() == "/" {
            return Err("no graphical session for this user".into());
        }
        Ok(path.to_string())
    }
}

impl SessionProbe for Logind {
    fn locked(&self) -> Result<bool, String> {
        let s = self.display_session()?;
        let v = self.get(&s, "org.freedesktop.login1.Session", "LockedHint")?;
        bool::try_from(v).map_err(|e| format!("decoding LockedHint: {e}"))
    }
}

/// Subscribe to `PrepareForSleep` and call `on_signal(going_to_sleep)` for each,
/// on a new thread. Returns once the subscription is in place.
pub fn watch_sleep(on_signal: impl Fn(bool) + Send + 'static) -> Result<(), String> {
    let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<Result<(), String>>(1);
    std::thread::Builder::new()
        .name("logind-sleep".into())
        .spawn(move || {
            let setup = || -> Result<_, String> {
                let conn = Connection::system().map_err(|e| format!("system bus: {e}"))?;
                let proxy = zbus::blocking::Proxy::new(
                    &conn,
                    LOGIN1,
                    "/org/freedesktop/login1",
                    "org.freedesktop.login1.Manager",
                )
                .map_err(|e| format!("logind proxy: {e}"))?;
                let it = proxy
                    .receive_signal("PrepareForSleep")
                    .map_err(|e| format!("subscribing to PrepareForSleep: {e}"))?;
                Ok((conn, proxy, it))
            };
            // conn + proxy stay alive for as long as we iterate.
            let (_conn, _proxy, it) = match setup() {
                Ok(x) => {
                    let _ = ready_tx.send(Ok(()));
                    x
                }
                Err(e) => {
                    let _ = ready_tx.send(Err(e));
                    return;
                }
            };
            for msg in it {
                if let Ok(b) = msg.body().deserialize::<bool>() {
                    on_signal(b);
                }
            }
        })
        .map_err(|e| format!("spawning sleep watcher: {e}"))?;
    ready_rx
        .recv()
        .map_err(|_| "sleep watcher thread died during setup".to_owned())?
}
