//! GUI logic with no Slint types: builds table rows from (config, live state),
//! applies edits to the working config, validates, and diffs row lists so the
//! UI models are updated in place instead of rebuilt.

use jankykvm_core::config::{Action, Config, ConfigIssue, DisplayRule, Event, MatchRule};
use jankykvm_core::display::Display;
use jankykvm_core::sound::Choice;
use jankykvm_core::usb::{UsbDevice, parse_hex_id, sanitize_for_terminal};
use std::collections::HashMap;

const MAX_TEXT: usize = 80;
fn clean(s: &str) -> String {
    sanitize_for_terminal(s, MAX_TEXT)
}

pub const BASE_OPTIONS: [&str; 4] = [
    "Leave unchanged",
    "Turn on",
    "Turn on + make primary",
    "Turn off",
];

#[derive(Debug, Clone, PartialEq, Default)]
pub struct MonRow {
    pub key: String,
    pub nickname: String,
    pub model: String,
    pub connector: String,
    pub mode: String,
    pub state: String,
    pub connected: bool,
    pub can_identify: bool,
    pub options: Vec<String>,
    /// options[4 + i] mirrors mirror_keys[i].
    pub mirror_keys: Vec<String>,
    pub on_connect: i32,
    pub on_disconnect: i32,
    pub error: String,
}

/// Name shown for a monitor in mirror options and errors.
fn display_title(cfg: &Config, key: &str, live: Option<&Display>) -> String {
    if let Some(l) = cfg
        .rule(key)
        .and_then(|r| r.label.as_deref())
        .filter(|l| !l.is_empty())
    {
        return clean(l);
    }
    match live {
        Some(d) if !d.name.is_empty() => clean(&format!("{} ({})", d.name, d.connector)),
        Some(d) => clean(&d.connector),
        None => clean(key),
    }
}

/// Keys of every monitor the table knows: connected ones (backend order),
/// then configured ones that aren't connected.
pub fn known_keys(cfg: &Config, displays: &[Display]) -> Vec<String> {
    let mut keys: Vec<String> = displays.iter().map(|d| d.key.clone()).collect();
    for r in &cfg.displays {
        if !keys.contains(&r.key) {
            keys.push(r.key.clone());
        }
    }
    keys
}

/// Can this OS's backend turn a display off? macOS has no public API for it
/// (README: macOS), so "Turn off" is flagged inline there and Save is blocked.
pub const CAN_DISABLE: bool = !cfg!(target_os = "macos");

pub const NO_DISABLE_MSG: &str =
    "macOS can't turn displays off via public API: use Mirror or Leave unchanged";

/// One issue per display rule that uses "Turn off", when the OS can't do it.
fn disable_issues(cfg: &Config, can_disable: bool) -> Vec<ConfigIssue> {
    if can_disable {
        return vec![];
    }
    cfg.displays
        .iter()
        .filter(|r| r.on_connect == Action::Disable || r.on_disconnect == Action::Disable)
        .map(|r| ConfigIssue {
            display_key: Some(r.key.clone()),
            message: NO_DISABLE_MSG.into(),
        })
        .collect()
}

/// Validation split by display key (for inline row errors) and the rest.
pub fn validate(cfg: &Config, displays: &[Display]) -> (Vec<String>, HashMap<String, Vec<String>>) {
    validate_for(cfg, displays, CAN_DISABLE)
}

fn validate_for(
    cfg: &Config,
    displays: &[Display],
    can_disable: bool,
) -> (Vec<String>, HashMap<String, Vec<String>>) {
    let keys = known_keys(cfg, displays);
    let refs: Vec<&str> = keys.iter().map(String::as_str).collect();
    let mut issues: Vec<ConfigIssue> = cfg.validate().err().unwrap_or_default();
    issues.extend(cfg.check_not_all_off(&refs));
    issues.extend(disable_issues(cfg, can_disable));
    let mut global = Vec::new();
    let mut per: HashMap<String, Vec<String>> = HashMap::new();
    for i in issues {
        match i.display_key {
            Some(k) if keys.contains(&k) => per.entry(k).or_default().push(clean(&i.message)),
            Some(k) => global.push(clean(&format!("{k}: {}", i.message))),
            None => global.push(clean(&i.message)),
        }
    }
    for v in per.values_mut() {
        v.dedup();
    }
    (global, per)
}

pub fn monitor_rows(cfg: &Config, displays: &[Display]) -> Vec<MonRow> {
    let keys = known_keys(cfg, displays);
    let (_, errors) = validate(cfg, displays);
    keys.iter()
        .map(|key| {
            let live = displays.iter().find(|d| &d.key == key);
            let rule = cfg.rule(key);
            let mut mirror_keys: Vec<String> = keys.iter().filter(|k| *k != key).cloned().collect();
            let mut options: Vec<String> = BASE_OPTIONS.iter().map(|s| (*s).to_owned()).collect();
            for k in &mirror_keys {
                let other = displays.iter().find(|d| &d.key == k);
                options.push(format!("Mirror {}", display_title(cfg, k, other)));
            }
            // A mirror target that isn't known any more still gets an entry,
            // so the current setting is shown instead of silently changed.
            let mut index_of = |a: &Action| -> i32 {
                match a {
                    Action::Leave => 0,
                    Action::Enable => 1,
                    Action::EnablePrimary => 2,
                    Action::Disable => 3,
                    Action::Mirror(t) => {
                        let pos = mirror_keys.iter().position(|k| k == t).unwrap_or_else(|| {
                            mirror_keys.push(t.clone());
                            options.push(format!("Mirror {} (not known)", clean(t)));
                            mirror_keys.len() - 1
                        });
                        4 + pos as i32
                    }
                }
            };
            let on_connect = rule.map_or(0, |r| index_of(&r.on_connect));
            let on_disconnect = rule.map_or(0, |r| index_of(&r.on_disconnect));
            let (model, connector, mode, state) = match live {
                Some(d) => (
                    clean(&if d.name.is_empty() {
                        format!("{} {}", d.vendor, d.model)
                    } else {
                        d.name.clone()
                    }),
                    clean(&d.connector),
                    d.current_mode
                        .as_ref()
                        .map_or("off".into(), |m| format!("{m}")),
                    format!(
                        "{}{}",
                        d.state_label(),
                        if d.builtin { ", built-in" } else { "" }
                    ),
                ),
                None => (clean(key), "—".into(), "—".into(), "not connected".into()),
            };
            MonRow {
                key: key.clone(),
                nickname: rule
                    .and_then(|r| r.label.clone())
                    .map(|l| clean(&l))
                    .unwrap_or_default(),
                model,
                connector,
                mode,
                state,
                connected: live.is_some(),
                can_identify: live.is_some_and(|d| d.enabled),
                options,
                mirror_keys,
                on_connect,
                on_disconnect,
                error: errors.get(key).map(|v| v.join("; ")).unwrap_or_default(),
            }
        })
        .collect()
}

fn rule_mut<'a>(cfg: &'a mut Config, key: &str) -> &'a mut DisplayRule {
    if let Some(i) = cfg.displays.iter().position(|r| r.key == key) {
        return &mut cfg.displays[i];
    }
    cfg.displays.push(DisplayRule {
        key: key.to_owned(),
        label: None,
        on_connect: Action::Leave,
        on_disconnect: Action::Leave,
    });
    cfg.displays.last_mut().expect("just pushed")
}

/// Apply a dropdown choice. `index` follows `row.options`.
pub fn set_action(cfg: &mut Config, row: &MonRow, ev: Event, index: i32) {
    let action = match index {
        0 => Action::Leave,
        1 => Action::Enable,
        2 => Action::EnablePrimary,
        3 => Action::Disable,
        n => match usize::try_from(n - 4)
            .ok()
            .and_then(|i| row.mirror_keys.get(i))
        {
            Some(k) => Action::Mirror(k.clone()),
            None => return,
        },
    };
    let r = rule_mut(cfg, &row.key);
    match ev {
        Event::Connect => r.on_connect = action,
        Event::Disconnect => r.on_disconnect = action,
    }
}

/// Forget a monitor's settings. Only for unplugged ones: a connected monitor's
/// row would come straight back. Other rows that mirror it keep that setting
/// (shown as "not known"). Returns whether anything was removed.
pub fn remove_monitor(cfg: &mut Config, row: &MonRow) -> bool {
    let before = cfg.displays.len();
    if !row.connected {
        cfg.displays.retain(|r| r.key != row.key);
    }
    cfg.displays.len() != before
}

/// `SoundScreen`'s dropdown, in order; 4 is "my own file".
pub fn sound_index(c: &Choice) -> i32 {
    match c {
        Choice::Chime => 0,
        Choice::Blip => 1,
        Choice::Pop => 2,
        Choice::None => 3,
        Choice::File(_) => 4,
    }
}

pub fn sound_choice(index: i32) -> Option<Choice> {
    Some(match index {
        0 => Choice::Chime,
        1 => Choice::Blip,
        2 => Choice::Pop,
        3 => Choice::None,
        4 => Choice::File(String::new()),
        _ => return None,
    })
}

/// Stored as typed (no trimming), so the text field isn't rewritten under the
/// cursor while the user types; blank → no label.
pub fn set_label(cfg: &mut Config, key: &str, label: &str) {
    let r = rule_mut(cfg, key);
    r.label = (!label.trim().is_empty()).then(|| label.chars().take(64).collect());
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct DevRow {
    pub key: String,
    pub name: String,
    pub manufacturer: String,
    pub vidpid: String,
    pub serial: String,
    pub connected: bool,
    pub trigger: bool,
    pub highlight: bool,
    pub noise: bool,
}

fn rule_matches_ids(r: &MatchRule, vid: u16, pid: u16) -> bool {
    parse_hex_id(&r.vid).ok() == Some(vid) && parse_hex_id(&r.pid).ok() == Some(pid)
}

/// Connected devices, then trigger rules with nothing connected (greyed rows).
/// `show_all = false` hides noise (hubs, Bluetooth, webcams) unless ticked.
pub fn device_rows(
    cfg: &Config,
    devices: &[UsbDevice],
    show_all: bool,
    highlight: Option<&str>,
) -> Vec<DevRow> {
    let mut out: Vec<DevRow> = devices
        .iter()
        .map(|d| {
            let key = format!("{}@{}", d.vid_pid(), d.location());
            DevRow {
                trigger: cfg.matches(d),
                highlight: highlight == Some(key.as_str()),
                key,
                name: clean(&d.display_name()),
                manufacturer: clean(d.manufacturer.as_deref().unwrap_or("")),
                vidpid: d.vid_pid().to_string(),
                serial: d.serial_masked().map(|s| clean(&s)).unwrap_or_default(),
                connected: true,
                noise: d.is_noise(),
            }
        })
        .filter(|r| show_all || !r.noise || r.trigger)
        .collect();
    for r in &cfg.trigger.rules {
        let (Ok(vid), Ok(pid)) = (parse_hex_id(&r.vid), parse_hex_id(&r.pid)) else {
            continue;
        };
        if devices
            .iter()
            .any(|d| cfg.matches(d) && d.vid == vid && d.pid == pid)
        {
            continue;
        }
        let vidpid = format!("{vid:04x}:{pid:04x}");
        if out.iter().any(|o| o.key == format!("rule:{vidpid}")) {
            continue;
        }
        out.push(DevRow {
            key: format!("rule:{vidpid}"),
            name: format!("{vidpid} (configured trigger)"),
            manufacturer: String::new(),
            vidpid,
            serial: r
                .serial
                .as_deref()
                .map(jankykvm_core::usb::mask_serial)
                .unwrap_or_default(),
            connected: false,
            trigger: true,
            highlight: false,
            noise: false,
        });
    }
    out
}

/// Tick/untick a device row: adds `{vid, pid}`, or removes every rule for that
/// VID:PID (with or without serial).
pub fn set_trigger(cfg: &mut Config, vidpid: &str, on: bool) -> bool {
    let Some((v, p)) = vidpid.split_once(':') else {
        return false;
    };
    let (Ok(vid), Ok(pid)) = (parse_hex_id(v), parse_hex_id(p)) else {
        return false;
    };
    cfg.trigger.rules.retain(|r| !rule_matches_ids(r, vid, pid));
    if on {
        cfg.trigger.rules.push(MatchRule {
            vid: format!("{vid:04x}"),
            pid: format!("{pid:04x}"),
            serial: None,
        });
    }
    true
}

/// Edit script that turns `old` into `new` (rows matched by key): returns the
/// minimal-ish sequence of operations for a `VecModel`.
#[derive(Debug, PartialEq)]
pub enum Op<T> {
    Remove(usize),
    Insert(usize, T),
    Set(usize, T),
}

pub fn diff<T: Clone + PartialEq>(old: &[T], new: &[T], key: impl Fn(&T) -> &str) -> Vec<Op<T>> {
    let mut cur: Vec<T> = old.to_vec();
    let mut ops = Vec::new();
    // Drop rows whose key is gone (from the end, so indexes stay valid).
    for i in (0..cur.len()).rev() {
        if !new.iter().any(|n| key(n) == key(&cur[i])) {
            cur.remove(i);
            ops.push(Op::Remove(i));
        }
    }
    for (i, n) in new.iter().enumerate() {
        match cur.iter().position(|c| key(c) == key(n)) {
            Some(j) if j == i => {
                if cur[i] != *n {
                    cur[i] = n.clone();
                    ops.push(Op::Set(i, n.clone()));
                }
            }
            Some(j) => {
                cur.remove(j);
                ops.push(Op::Remove(j));
                cur.insert(i, n.clone());
                ops.push(Op::Insert(i, n.clone()));
            }
            None => {
                cur.insert(i, n.clone());
                ops.push(Op::Insert(i, n.clone()));
            }
        }
    }
    debug_assert!(cur == new);
    ops
}

#[cfg(test)]
mod tests {
    use super::*;
    use jankykvm_core::display::Mode;

    fn disp(key: &str, conn: &str, on: bool, primary: bool) -> Display {
        Display {
            key: key.into(),
            connector: conn.into(),
            vendor: "DEL".into(),
            model: "U2720Q".into(),
            serial: None,
            name: "Dell 27\"".into(),
            builtin: false,
            enabled: on,
            primary,
            current_mode: on.then_some(Mode {
                width: 3840,
                height: 2160,
                refresh_hz: 60.0,
            }),
            preferred_mode: None,
            position: on.then_some((0, 0)),
            scale: on.then_some(1.0),
            mirrored_with: vec![],
        }
    }

    fn cfg(extra: &str) -> Config {
        Config::from_toml(&format!(
            "[trigger]\nmatch = [{{ vid = \"3554\", pid = \"f58a\" }}]\n{extra}"
        ))
        .unwrap()
    }

    #[test]
    fn turn_off_is_flagged_where_the_os_cannot_do_it() {
        let c = cfg(
            "[[displays]]\nkey = \"connector:Built-in\"\non_connect = \"disable\"\non_disconnect = \"enable\"\n",
        );
        let ds = [disp("connector:Built-in", "Built-in", true, true)];
        let (_, per) = validate_for(&c, &ds, false);
        assert!(
            per["connector:Built-in"]
                .iter()
                .any(|m| m == NO_DISABLE_MSG)
        );
        let (_, per) = validate_for(&c, &ds, true);
        assert!(
            per.get("connector:Built-in")
                .is_none_or(|v| !v.iter().any(|m| m == NO_DISABLE_MSG))
        );
    }

    #[test]
    fn two_identical_monitors_are_two_rows() {
        let ds = [
            disp("edid:DEL:U2720Q:ABC123", "DP-1", true, true),
            disp("edid:DEL:U2720Q:XYZ789", "DP-2", true, false),
        ];
        let rows = monitor_rows(&cfg(""), &ds);
        assert_eq!(rows.len(), 2);
        assert_ne!(rows[0].key, rows[1].key);
        // Each row can mirror the other, never itself.
        assert_eq!(
            rows[0].mirror_keys,
            vec!["edid:DEL:U2720Q:XYZ789".to_owned()]
        );
        assert_eq!(rows[0].options.len(), 5);
    }

    #[test]
    fn configured_but_unplugged_stays_greyed() {
        let c = cfg(
            "[[displays]]\nkey = \"edid:OLD:MON:1\"\nlabel = \"Old\"\non_connect = \"enable\"\n",
        );
        let rows = monitor_rows(&c, &[disp("connector:eDP-1", "eDP-1", true, true)]);
        assert_eq!(rows.len(), 2);
        assert!(!rows[1].connected && !rows[1].can_identify);
        assert_eq!((rows[1].nickname.as_str(), rows[1].on_connect), ("Old", 1));
    }

    #[test]
    fn sound_dropdown_roundtrips() {
        for i in 0..5 {
            assert_eq!(sound_index(&sound_choice(i).unwrap()), i);
        }
        assert_eq!(sound_choice(5), None);
        // "My own file" without a file can't be saved yet.
        let mut c = cfg("");
        *c.sound.choice_mut(Event::Connect) = sound_choice(4).unwrap();
        let (global, _) = validate(&c, &[]);
        assert!(
            global.iter().any(|m| m.contains("choose a .wav")),
            "{global:?}"
        );
        *c.sound.choice_mut(Event::Connect) = Choice::File("C:\\x.wav".into());
        assert!(validate(&c, &[]).0.is_empty());
        let back = Config::from_toml(&c.to_toml().unwrap()).unwrap();
        assert_eq!(back.sound, c.sound);
        // Untouched settings stay out of the file (older versions refuse it).
        assert!(!cfg("").to_toml().unwrap().contains("[sound]"));
    }

    #[test]
    fn only_unplugged_monitors_can_be_removed() {
        let mut c = cfg(
            "[[displays]]\nkey = \"connector:a\"\non_connect = \"enable\"\n[[displays]]\nkey = \"connector:old\"\non_connect = \"enable\"\n",
        );
        let ds = [disp("connector:a", "DP-1", true, true)];
        let rows = monitor_rows(&c, &ds);
        assert!(!remove_monitor(&mut c, &rows[0]), "connected: refused");
        assert!(remove_monitor(&mut c, &rows[1]));
        let rows = monitor_rows(&c, &ds);
        assert_eq!((rows.len(), rows[0].key.as_str()), (1, "connector:a"));
    }

    #[test]
    fn edits_roundtrip_and_validate_inline() {
        let ds = [
            disp("a", "DP-1", true, true),
            disp("b", "DP-2", true, false),
        ];
        let mut c = cfg("");
        let rows = monitor_rows(&c, &ds);
        set_action(&mut c, &rows[0], Event::Connect, 4); // a mirrors b
        set_action(&mut c, &rows[1], Event::Connect, 4); // b mirrors a → loop
        let rows = monitor_rows(&c, &ds);
        assert_eq!(rows[0].on_connect, 4);
        assert!(
            !rows[0].error.is_empty() || !rows[1].error.is_empty(),
            "{rows:?}"
        );
        // All off on disconnect → every row flagged.
        set_action(&mut c, &rows[0], Event::Connect, 2);
        set_action(&mut c, &rows[1], Event::Connect, 1);
        set_action(&mut c, &rows[0], Event::Disconnect, 3);
        set_action(&mut c, &rows[1], Event::Disconnect, 3);
        let rows = monitor_rows(&c, &ds);
        assert!(
            rows.iter().all(|r| r.error.contains("no screen on")),
            "{rows:?}"
        );
        set_label(&mut c, "a", "Left ");
        assert_eq!(c.rule("a").unwrap().label.as_deref(), Some("Left "));
        set_label(&mut c, "a", "   ");
        assert_eq!(c.rule("a").unwrap().label, None);
    }

    #[test]
    fn two_primaries_flagged() {
        let ds = [
            disp("a", "DP-1", true, true),
            disp("b", "DP-2", true, false),
        ];
        let mut c = cfg("");
        let rows = monitor_rows(&c, &ds);
        set_action(&mut c, &rows[0], Event::Connect, 2);
        set_action(&mut c, &rows[1], Event::Connect, 2);
        let (global, per) = validate(&c, &ds);
        assert!(!global.is_empty() || !per.is_empty());
    }

    fn dev(vid: u16, pid: u16, class: u8) -> UsbDevice {
        UsbDevice {
            vid,
            pid,
            serial: Some("ABCDEFGHIJ".into()),
            manufacturer: Some("Compx".into()),
            product: Some("Dongle\u{1b}[31m".into()),
            bus: "1".into(),
            port_chain: vec![4],
            address: 3,
            class,
            interface_classes: vec![],
        }
    }

    #[test]
    fn device_rows_trigger_noise_and_unplugged_rules() {
        let mut c = cfg("");
        let devs = [dev(0x3554, 0xf58a, 0), dev(0x1a40, 0x0801, 9)];
        let rows = device_rows(&c, &devs, false, None);
        assert_eq!(rows.len(), 1, "hub hidden");
        assert!(rows[0].trigger && rows[0].connected);
        assert!(!rows[0].name.contains('\u{1b}'), "escape sanitised");
        assert!(!rows[0].serial.contains("EFGHIJ"), "serial masked");
        assert_eq!(device_rows(&c, &devs, true, None).len(), 2);
        // Unplugged trigger stays as a greyed row.
        let rows = device_rows(&c, &[], false, None);
        assert_eq!(
            (rows.len(), rows[0].connected, rows[0].trigger),
            (1, false, true)
        );
        // Untick removes it, tick adds it back.
        assert!(set_trigger(&mut c, "3554:f58a", false));
        assert!(c.trigger.rules.is_empty());
        assert!(set_trigger(&mut c, "1a40:0801", true));
        assert_eq!(
            device_rows(&c, &devs, false, None).len(),
            2,
            "dongle (not noise) + ticked hub shown"
        );
    }

    #[test]
    fn diff_updates_in_place() {
        #[derive(Clone, PartialEq, Debug)]
        struct R(&'static str, u8);
        fn k(r: &R) -> &str {
            r.0
        }
        let old = [R("a", 1), R("b", 1), R("c", 1)];
        assert!(diff(&old, &old, k).is_empty(), "no churn when unchanged");
        let ops = diff(&old, &[R("a", 1), R("b", 2), R("c", 1)], k);
        assert_eq!(ops, vec![Op::Set(1, R("b", 2))]);
        let new = [R("c", 1), R("a", 1), R("d", 1)];
        let ops = diff(&old, &new, k);
        // Replay to check correctness.
        let mut cur = old.to_vec();
        for op in ops {
            match op {
                Op::Remove(i) => {
                    cur.remove(i);
                }
                Op::Insert(i, r) => cur.insert(i, r),
                Op::Set(i, r) => cur[i] = r,
            }
        }
        assert_eq!(cur, new);
    }
}
