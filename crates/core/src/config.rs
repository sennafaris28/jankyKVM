//! Config file: schema, strict parsing, validation, safe load/save.
//!
//! Parsing is strict on purpose: unknown keys are an error (`deny_unknown_fields`),
//! and every field is validated after parsing. Errors that belong to one display
//! rule carry its key so the GUI can show them inline on that row.

use std::fmt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::sound::Sound;
use crate::usb::{UsbDevice, VidPid, parse_hex_id};

/// Hard cap on config size; a display config is a few KB at most.
const MAX_CONFIG_BYTES: u64 = 256 * 1024;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub trigger: Trigger,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub displays: Vec<DisplayRule>,
    #[serde(default)]
    pub safety: Safety,
    #[serde(default)]
    pub watchdog: Watchdog,
    #[serde(default, skip_serializing_if = "Desktop::is_default")]
    pub desktop: Desktop,
    #[serde(default, skip_serializing_if = "Sound::is_default")]
    pub sound: Sound,
}

/// Desktop extras around a switch.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Desktop {
    /// Windows: save the desktop icon positions before a switch and put them
    /// back after it (Explorer reflows them when the primary monitor
    /// changes size). Ignored on Linux and macOS.
    #[serde(default = "yes")]
    pub restore_icons: bool,
}

impl Default for Desktop {
    fn default() -> Self {
        Self {
            restore_icons: true,
        }
    }
}

impl Desktop {
    fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Trigger {
    /// OR across entries.
    #[serde(rename = "match")]
    pub rules: Vec<MatchRule>,
    #[serde(default = "default_debounce_ms")]
    pub debounce_ms: u64,
    #[serde(default = "default_settle_ms")]
    pub settle_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MatchRule {
    pub vid: String,
    pub pid: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub serial: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DisplayRule {
    pub key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default)]
    pub on_connect: Action,
    #[serde(default)]
    pub on_disconnect: Action,
}

/// Daemon self-monitoring limits. Breaching one logs an error with a metrics
/// snapshot; nothing is restarted automatically.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Watchdog {
    #[serde(default = "default_max_rss_mb")]
    pub max_rss_mb: u64,
    /// Open FDs allowed above the baseline taken at the first check.
    #[serde(default = "default_fd_growth")]
    pub max_fd_growth: u64,
    #[serde(default = "default_thread_growth")]
    pub max_thread_growth: u64,
}

impl Default for Watchdog {
    fn default() -> Self {
        Self {
            max_rss_mb: default_max_rss_mb(),
            max_fd_growth: default_fd_growth(),
            max_thread_growth: default_thread_growth(),
        }
    }
}

fn default_max_rss_mb() -> u64 {
    64
}
fn default_fd_growth() -> u64 {
    32
}
fn default_thread_growth() -> u64 {
    8
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Safety {
    #[serde(default = "default_hold_off")]
    pub hold_off_after_resume_s: u64,
    #[serde(default = "yes")]
    pub skip_while_locked: bool,
    #[serde(default = "yes")]
    pub never_disable_all: bool,
    /// Daemon: at most this many display changes per rolling minute. Past it,
    /// the daemon stops switching and logs an error until `reload` or restart
    /// (protects against a flapping cable or a bad dock).
    #[serde(default = "default_max_per_min")]
    pub max_applies_per_minute: u32,
}

impl Default for Safety {
    fn default() -> Self {
        Self {
            hold_off_after_resume_s: default_hold_off(),
            skip_while_locked: true,
            never_disable_all: true,
            max_applies_per_minute: default_max_per_min(),
        }
    }
}

fn default_debounce_ms() -> u64 {
    1500
}
fn default_settle_ms() -> u64 {
    800
}
fn default_hold_off() -> u64 {
    20
}
fn default_max_per_min() -> u32 {
    6
}
fn yes() -> bool {
    true
}

/// What to do to one display on one event.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub enum Action {
    #[default]
    Leave,
    Enable,
    EnablePrimary,
    Disable,
    /// Mirror the display with this key.
    Mirror(String),
}

impl fmt::Display for Action {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Action::Leave => f.write_str("leave"),
            Action::Enable => f.write_str("enable"),
            Action::EnablePrimary => f.write_str("enable_primary"),
            Action::Disable => f.write_str("disable"),
            Action::Mirror(k) => write!(f, "mirror:{k}"),
        }
    }
}

impl TryFrom<String> for Action {
    type Error = String;
    fn try_from(s: String) -> Result<Self, String> {
        Ok(match s.as_str() {
            "leave" => Action::Leave,
            "enable" => Action::Enable,
            "enable_primary" => Action::EnablePrimary,
            "disable" => Action::Disable,
            _ => match s.strip_prefix("mirror:") {
                Some(k) if !k.is_empty() => Action::Mirror(k.to_owned()),
                _ => {
                    return Err(format!(
                        "unknown action {s:?} (expected leave, enable, enable_primary, disable, mirror:<key>)"
                    ));
                }
            },
        })
    }
}

impl From<Action> for String {
    fn from(a: Action) -> String {
        a.to_string()
    }
}

/// Which side of the trigger a profile belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    Connect,
    Disconnect,
}

impl Event {
    pub fn name(self) -> &'static str {
        match self {
            Event::Connect => "on_connect",
            Event::Disconnect => "on_disconnect",
        }
    }
}

impl std::str::FromStr for Event {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        match s {
            "on_connect" | "connect" => Ok(Event::Connect),
            "on_disconnect" | "disconnect" => Ok(Event::Disconnect),
            _ => Err(format!(
                "unknown profile {s:?} (expected on_connect or on_disconnect)"
            )),
        }
    }
}

impl DisplayRule {
    pub fn action(&self, ev: Event) -> &Action {
        match ev {
            Event::Connect => &self.on_connect,
            Event::Disconnect => &self.on_disconnect,
        }
    }
}

/// One validation problem. `display_key` is set when it belongs to a display row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigIssue {
    pub display_key: Option<String>,
    pub message: String,
}

impl fmt::Display for ConfigIssue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.display_key {
            Some(k) => write!(f, "display {k}: {}", self.message),
            None => f.write_str(&self.message),
        }
    }
}

/// Error from loading/saving a config.
#[derive(Debug)]
pub enum ConfigError {
    Io(PathBuf, std::io::Error),
    Insecure(PathBuf, String),
    Parse(PathBuf, String),
    Invalid(PathBuf, Vec<ConfigIssue>),
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ConfigError::Io(p, e) => write!(f, "{}: {e}", p.display()),
            ConfigError::Insecure(p, why) => write!(f, "refusing to load {}: {why}", p.display()),
            ConfigError::Parse(p, e) => write!(f, "{}: {e}", p.display()),
            ConfigError::Invalid(p, issues) => {
                write!(f, "{}: invalid config:", p.display())?;
                for i in issues {
                    write!(f, "\n  - {i}")?;
                }
                Ok(())
            }
        }
    }
}

impl std::error::Error for ConfigError {}

fn issue(key: Option<&str>, msg: impl Into<String>) -> ConfigIssue {
    ConfigIssue {
        display_key: key.map(str::to_owned),
        message: msg.into(),
    }
}

impl Config {
    /// Parse + validate from a TOML string.
    pub fn from_toml(s: &str) -> Result<Self, Result<Vec<ConfigIssue>, String>> {
        let cfg: Config = toml::from_str(s).map_err(|e| Err(e.to_string()))?;
        cfg.validate().map_err(Ok)?;
        Ok(cfg)
    }

    /// Does this USB device match any trigger rule? (OR logic.)
    /// Call only on a validated config.
    pub fn matches(&self, dev: &UsbDevice) -> bool {
        self.trigger.rules.iter().any(|r| {
            let (Ok(vid), Ok(pid)) = (parse_hex_id(&r.vid), parse_hex_id(&r.pid)) else {
                return false;
            };
            vid == dev.vid
                && pid == dev.pid
                && r.serial
                    .as_deref()
                    .is_none_or(|s| dev.serial.as_deref() == Some(s))
        })
    }

    pub fn rule(&self, key: &str) -> Option<&DisplayRule> {
        self.displays.iter().find(|d| d.key == key)
    }

    /// Point rules at monitors whose key changed only because the EDID serial
    /// switched between a real one and filler (`0xffffffff`). Mirror targets
    /// follow too. Returns the `(old, new)` keys. In memory only.
    ///
    /// Never guesses: a connected monitor with its own rule keeps it, and
    /// nothing happens unless there is exactly one rule and exactly one
    /// connected monitor of that vendor and model.
    pub fn follow_serial_changes(&mut self, connected: &[&str]) -> Vec<(String, String)> {
        use crate::display::{differs_only_by_filler_serial, edid_key_parts};
        // Connector-suffixed keys count as the same model, so twins block this.
        let model = |k: &str| {
            let k = k.split('@').next().unwrap_or(k);
            edid_key_parts(k).map(|(m, _)| m.to_owned())
        };
        let mut moved = Vec::new();
        for new in connected {
            let Some(m) = model(new) else { continue };
            let same = |k: &str| model(k).as_deref() == Some(m.as_str());
            let mut rules = self.displays.iter().filter(|r| same(&r.key));
            let (Some(rule), None) = (rules.next(), rules.next()) else {
                continue;
            };
            if connected.iter().filter(|k| same(k)).count() == 1
                && differs_only_by_filler_serial(&rule.key, new)
            {
                moved.push((rule.key.clone(), (*new).to_owned()));
            }
        }
        for (old, new) in &moved {
            for r in &mut self.displays {
                if r.key == *old {
                    r.key.clone_from(new);
                }
                for a in [&mut r.on_connect, &mut r.on_disconnect] {
                    if matches!(a, Action::Mirror(t) if t == old) {
                        *a = Action::Mirror(new.clone());
                    }
                }
            }
        }
        moved
    }

    /// Every rule we can check without knowing which displays are connected.
    pub fn validate(&self) -> Result<(), Vec<ConfigIssue>> {
        let mut out = Vec::new();

        // trigger
        if self.trigger.rules.is_empty() {
            out.push(issue(
                None,
                "trigger.match needs at least one { vid, pid } entry",
            ));
        }
        for (i, r) in self.trigger.rules.iter().enumerate() {
            if let Err(e) = parse_hex_id(&r.vid) {
                out.push(issue(None, format!("trigger.match[{i}].vid: {e}")));
            }
            if let Err(e) = parse_hex_id(&r.pid) {
                out.push(issue(None, format!("trigger.match[{i}].pid: {e}")));
            }
            if r.serial.as_deref().is_some_and(|s| s.trim().is_empty()) {
                out.push(issue(
                    None,
                    format!("trigger.match[{i}].serial is empty (omit it instead)"),
                ));
            }
        }
        if self.trigger.debounce_ms > 60_000 {
            out.push(issue(None, "trigger.debounce_ms must be <= 60000"));
        }
        if self.trigger.settle_ms > 30_000 {
            out.push(issue(None, "trigger.settle_ms must be <= 30000"));
        }
        let w = &self.watchdog;
        if !(8..=4096).contains(&w.max_rss_mb) {
            out.push(issue(None, "watchdog.max_rss_mb must be 8..=4096"));
        }
        if !(1..=10_000).contains(&w.max_fd_growth) || !(1..=1000).contains(&w.max_thread_growth) {
            out.push(issue(
                None,
                "watchdog.max_fd_growth must be 1..=10000 and max_thread_growth 1..=1000",
            ));
        }
        if !(1..=60).contains(&self.safety.max_applies_per_minute) {
            out.push(issue(None, "safety.max_applies_per_minute must be 1..=60"));
        }
        if self.safety.hold_off_after_resume_s > 600 {
            out.push(issue(None, "safety.hold_off_after_resume_s must be <= 600"));
        }

        for m in self.sound.problems() {
            out.push(issue(None, m));
        }

        // displays
        for (i, d) in self.displays.iter().enumerate() {
            let k = Some(d.key.as_str());
            if !(d.key.starts_with("edid:") || d.key.starts_with("connector:"))
                || d.key.len() > 200
                || d.key.chars().any(char::is_control)
            {
                out.push(issue(k, "key must start with \"edid:\" or \"connector:\" (copy it from `jankykvm display list`)"));
            }
            if self.displays[..i].iter().any(|o| o.key == d.key) {
                out.push(issue(k, "duplicate display key"));
            }
            if let Some(l) = &d.label
                && (l.chars().count() > 64 || l.chars().any(char::is_control))
            {
                out.push(issue(
                    k,
                    "label must be <= 64 characters, no control characters",
                ));
            }
        }

        for ev in [Event::Connect, Event::Disconnect] {
            let n = ev.name();
            let primaries: Vec<&str> = self
                .displays
                .iter()
                .filter(|d| *d.action(ev) == Action::EnablePrimary)
                .map(|d| d.key.as_str())
                .collect();
            if primaries.len() > 1 {
                for k in &primaries {
                    out.push(issue(
                        Some(k),
                        format!("{n}: more than one display is enable_primary"),
                    ));
                }
            }
            for d in &self.displays {
                let Action::Mirror(target) = d.action(ev) else {
                    continue;
                };
                let k = Some(d.key.as_str());
                if *target == d.key {
                    out.push(issue(k, format!("{n}: a display can't mirror itself")));
                    continue;
                }
                match self.rule(target).map(|t| t.action(ev)) {
                    None => out.push(issue(
                        k,
                        format!("{n}: mirror target {target:?} isn't a configured display"),
                    )),
                    Some(Action::Mirror(back)) if *back == d.key => out.push(issue(
                        k,
                        format!("{n}: mirror loop ({} ↔ {target})", d.key),
                    )),
                    Some(Action::Mirror(_)) => out.push(issue(
                        k,
                        format!("{n}: {target} is itself mirroring another display; mirror the source directly"),
                    )),
                    Some(Action::Disable) => out.push(issue(
                        k,
                        format!("{n}: can't mirror {target}, it is set to disable"),
                    )),
                    Some(_) => {}
                }
            }
        }

        if out.is_empty() { Ok(()) } else { Err(out) }
    }

    /// "Never zero displays on", checked against every display the caller knows
    /// about (connected + configured), e.g. the GUI's table. Displays without a
    /// rule count as `leave`, so they keep whatever state they have; only a set
    /// where *every* known display is `disable` is rejected here. The
    /// authoritative check runs at apply time in `profile::resolve`.
    pub fn check_not_all_off(&self, known_keys: &[&str]) -> Vec<ConfigIssue> {
        let mut out = Vec::new();
        if !self.safety.never_disable_all || known_keys.is_empty() {
            return out;
        }
        for ev in [Event::Connect, Event::Disconnect] {
            let all_off = known_keys.iter().all(|k| {
                self.rule(k)
                    .is_some_and(|r| *r.action(ev) == Action::Disable)
            });
            if all_off {
                for k in known_keys {
                    out.push(issue(
                        Some(k),
                        format!(
                            "{}: every display is set to disable, that would leave no screen on",
                            ev.name()
                        ),
                    ));
                }
            }
        }
        out
    }

    /// Load from disk with the security checks from the spec.
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let p = || path.to_path_buf();
        let meta = std::fs::metadata(path).map_err(|e| ConfigError::Io(p(), e))?;
        if !meta.is_file() {
            return Err(ConfigError::Insecure(p(), "not a regular file".into()));
        }
        if meta.len() > MAX_CONFIG_BYTES {
            return Err(ConfigError::Insecure(
                p(),
                format!("larger than {MAX_CONFIG_BYTES} bytes"),
            ));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = meta.permissions().mode();
            if mode & 0o002 != 0 {
                return Err(ConfigError::Insecure(
                    p(),
                    format!(
                        "file is world-writable (mode {:o}); fix with: chmod 600 {}",
                        mode & 0o777,
                        path.display()
                    ),
                ));
            }
        }
        let text = std::fs::read_to_string(path).map_err(|e| ConfigError::Io(p(), e))?;
        match Config::from_toml(&text) {
            Ok(c) => Ok(c),
            Err(Err(parse)) => Err(ConfigError::Parse(p(), parse)),
            Err(Ok(issues)) => Err(ConfigError::Invalid(p(), issues)),
        }
    }

    /// Serialise with a header comment documenting the actions.
    pub fn to_toml(&self) -> Result<String, String> {
        let body = toml::to_string_pretty(self).map_err(|e| e.to_string())?;
        Ok(format!("{HEADER}\n{body}"))
    }

    /// Validate, then write atomically: temp file in the same dir (0600) + fsync + rename.
    pub fn save(&self, path: &Path) -> Result<(), ConfigError> {
        let p = || path.to_path_buf();
        self.validate().map_err(|i| ConfigError::Invalid(p(), i))?;
        let text = self.to_toml().map_err(|e| ConfigError::Parse(p(), e))?;
        write_atomic(path, text.as_bytes()).map_err(|e| ConfigError::Io(p(), e))
    }
}

const HEADER: &str = "\
# jankykvm config. Edit by hand or via `jankykvm gui`; validated on load (unknown keys are errors).
#
# Display keys come from `jankykvm display list`.
# Actions per display, per event:
#   leave            don't touch this monitor
#   enable           turn on (keep current/remembered mode + position)
#   enable_primary   turn on and make it the primary display
#   disable          turn off (not available on macOS)
#   mirror:<key>     mirror another monitor
";

/// Per-user config path: `~/.config/jankykvm/config.toml` on Linux,
/// `~/Library/Application Support/jankykvm/config.toml` on macOS,
/// `%APPDATA%\jankykvm\config\config.toml` on Windows.
pub fn default_path() -> Option<PathBuf> {
    directories::ProjectDirs::from("", "", "jankykvm").map(|d| d.config_dir().join("config.toml"))
}

/// Write `bytes` to `path` atomically: a 0600 temp file in the same directory,
/// fsync, then rename over the target. Creates the parent directory.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let dir = path.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir)?;
    let tmp = dir.join(format!(
        ".{}.tmp-{}",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("file"),
        std::process::id()
    ));
    let write = || -> std::io::Result<()> {
        let mut o = std::fs::OpenOptions::new();
        o.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            o.mode(0o600);
        }
        let mut f = o.open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        std::fs::rename(&tmp, path)
    };
    write().inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

/// Per-user state dir for logs: `~/.local/state/jankykvm` on Linux. macOS and
/// Windows have no "state" dir in `directories`, so they use the local data dir.
pub fn state_dir() -> Option<PathBuf> {
    directories::ProjectDirs::from("", "", "jankykvm")
        .map(|d| d.state_dir().unwrap_or(d.data_local_dir()).to_path_buf())
}

/// A starter config for the given trigger and currently connected displays:
/// on connect every display is on and the first external becomes primary;
/// on disconnect only the built-in panel stays on (or everything is left alone
/// if there is no built-in panel).
pub fn starter(trigger: VidPid, displays: &[crate::display::Display]) -> Config {
    let has_builtin = displays.iter().any(|d| d.builtin);
    let first_external = displays.iter().find(|d| !d.builtin).map(|d| d.key.clone());
    let rules = displays
        .iter()
        .map(|d| DisplayRule {
            key: d.key.clone(),
            label: Some(
                d.name
                    .chars()
                    .take(64)
                    .filter(|c| !c.is_control())
                    .collect(),
            ),
            on_connect: if Some(&d.key) == first_external.as_ref() {
                Action::EnablePrimary
            } else {
                Action::Enable
            },
            on_disconnect: match (has_builtin, d.builtin) {
                (true, true) => Action::EnablePrimary,
                (true, false) => Action::Disable,
                (false, _) => Action::Leave,
            },
        })
        .collect();
    Config {
        trigger: Trigger {
            rules: vec![MatchRule {
                vid: format!("{:04x}", trigger.vid),
                pid: format!("{:04x}", trigger.pid),
                serial: None,
            }],
            debounce_ms: default_debounce_ms(),
            settle_ms: default_settle_ms(),
        },
        displays: rules,
        // Lock gate off: with a KVM switch you typically lock, then flip the
        // switch, and the change must happen while locked (owner decision,
        // 16/12/2026). Mutter 50.1 doesn't refuse configs while locked.
        safety: Safety {
            skip_while_locked: false,
            ..Safety::default()
        },
        watchdog: Watchdog::default(),
        desktop: Desktop::default(),
        sound: Sound::default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SPEC_EXAMPLE: &str = r#"
[trigger]
match = [ { vid = "3554", pid = "f58a" } ]
debounce_ms = 1500
settle_ms = 800

[[displays]]
key = "edid:DEL:U2720Q:ABC123"
label = "Dell left"
on_connect = "enable"
on_disconnect = "disable"

[[displays]]
key = "edid:DEL:U2720Q:XYZ789"
label = "Dell right"
on_connect = "enable_primary"
on_disconnect = "disable"

[[displays]]
key = "connector:eDP-1"
label = "Laptop panel"
on_connect = "disable"
on_disconnect = "enable_primary"

[safety]
hold_off_after_resume_s = 20
skip_while_locked = true
never_disable_all = true
"#;

    fn issues(s: &str) -> Vec<ConfigIssue> {
        match Config::from_toml(s) {
            Err(Ok(i)) => i,
            other => panic!("expected validation issues, got {other:?}"),
        }
    }

    #[test]
    fn spec_example_parses() {
        let c = Config::from_toml(SPEC_EXAMPLE).unwrap();
        assert_eq!(c.displays.len(), 3);
        assert_eq!(c.displays[1].on_connect, Action::EnablePrimary);
        assert!(c.safety.never_disable_all);
    }

    #[test]
    fn roundtrip_is_lossless() {
        let c = Config::from_toml(SPEC_EXAMPLE).unwrap();
        let again = Config::from_toml(&c.to_toml().unwrap()).unwrap();
        assert_eq!(c, again);
    }

    #[test]
    fn unknown_keys_are_errors() {
        let bad = SPEC_EXAMPLE.replace("settle_ms = 800", "settle_ms = 800\nsetle_ms = 1");
        assert!(matches!(Config::from_toml(&bad), Err(Err(_))));
        let bad = SPEC_EXAMPLE.replace("label = \"Dell left\"", "lable = \"x\"");
        assert!(matches!(Config::from_toml(&bad), Err(Err(_))));
        let bad = SPEC_EXAMPLE.replace("\"disable\"", "\"off\"");
        assert!(matches!(Config::from_toml(&bad), Err(Err(_))));
    }

    #[test]
    fn defaults_apply() {
        let c = Config::from_toml("[trigger]\nmatch = [{ vid = \"1\", pid = \"2\" }]\n").unwrap();
        assert_eq!(c.trigger.debounce_ms, 1500);
        assert_eq!(c.safety, Safety::default());
    }

    #[test]
    fn bad_ids_and_two_primaries() {
        let s = SPEC_EXAMPLE
            .replace("vid = \"3554\"", "vid = \"35541\"")
            .replace("on_connect = \"enable\"", "on_connect = \"enable_primary\"");
        let i = issues(&s);
        assert!(i.iter().any(|x| x.message.contains("vid")));
        let prim: Vec<_> = i
            .iter()
            .filter(|x| x.message.contains("enable_primary"))
            .collect();
        assert_eq!(prim.len(), 2);
        assert!(prim.iter().all(|x| x.display_key.is_some()));
    }

    #[test]
    fn mirror_rules() {
        let s = SPEC_EXAMPLE
            .replace(
                "on_connect = \"enable\"",
                "on_connect = \"mirror:edid:DEL:U2720Q:XYZ789\"",
            )
            .replace(
                "on_connect = \"enable_primary\"",
                "on_connect = \"mirror:edid:DEL:U2720Q:ABC123\"",
            );
        let i = issues(&s);
        assert!(i.iter().any(|x| x.message.contains("mirror loop")), "{i:?}");

        let s = SPEC_EXAMPLE.replace(
            "on_connect = \"enable\"",
            "on_connect = \"mirror:connector:eDP-1\"",
        );
        let i = issues(&s);
        assert!(
            i.iter().any(|x| x.message.contains("set to disable")),
            "{i:?}"
        );

        let s = SPEC_EXAMPLE.replace(
            "on_connect = \"enable\"",
            "on_connect = \"mirror:connector:HDMI-9\"",
        );
        assert!(issues(&s)[0].message.contains("isn't a configured display"));
    }

    #[test]
    fn all_disabled_rejected_against_known_displays() {
        let s = SPEC_EXAMPLE.replace(
            "on_disconnect = \"enable_primary\"",
            "on_disconnect = \"disable\"",
        );
        let c = Config::from_toml(&s).unwrap();
        let keys: Vec<&str> = c.displays.iter().map(|d| d.key.as_str()).collect();
        let i = c.check_not_all_off(&keys);
        assert_eq!(i.len(), 3);
        assert!(i[0].message.contains("on_disconnect") && i[0].message.contains("no screen on"));
        // An unconfigured display (left alone) makes it fine.
        let mut more = keys.clone();
        more.push("connector:DP-9");
        assert!(c.check_not_all_off(&more).is_empty());
    }

    #[test]
    fn trigger_matching() {
        let c = Config::from_toml(SPEC_EXAMPLE).unwrap();
        let mut d = UsbDevice {
            vid: 0x3554,
            pid: 0xf58a,
            serial: Some("S1".into()),
            manufacturer: None,
            product: None,
            bus: "1".into(),
            port_chain: vec![1],
            address: 1,
            class: 0,
            interface_classes: vec![],
        };
        assert!(c.matches(&d));
        d.pid = 0xf58b;
        assert!(!c.matches(&d));
        let mut c2 = c.clone();
        c2.trigger.rules[0].serial = Some("S2".into());
        d.pid = 0xf58a;
        assert!(!c2.matches(&d));
    }

    #[cfg(unix)]
    #[test]
    fn save_is_0600_and_world_writable_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("jankykvm-cfg-test-{}", std::process::id()));
        let path = dir.join("config.toml");
        let c = Config::from_toml(SPEC_EXAMPLE).unwrap();
        c.save(&path).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert_eq!(Config::load(&path).unwrap(), c);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o666)).unwrap();
        assert!(matches!(
            Config::load(&path),
            Err(ConfigError::Insecure(..))
        ));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
