//! USB device model, events, VID:PID parsing and serial masking.

use std::fmt;

/// USB class codes we care about for "noise" filtering.
/// Source: usb.org defined class codes.
const CLASS_HUB: u8 = 0x09;
const CLASS_VIDEO: u8 = 0x0E;
const CLASS_WIRELESS: u8 = 0xE0; // Bluetooth radios live here
/// Linux Foundation VID, used by the kernel's virtual root hubs.
const VID_LINUX_FOUNDATION: u16 = 0x1d6b;

/// A USB device as seen at enumeration time (nothing is opened).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UsbDevice {
    pub vid: u16,
    pub pid: u16,
    /// Raw serial string. Treat as an identifier: never log it unmasked.
    pub serial: Option<String>,
    pub manufacturer: Option<String>,
    pub product: Option<String>,
    /// Bus / host-controller identifier (OS-specific format).
    pub bus: String,
    /// Port numbers from the root hub down. Stable across replugs into the same port.
    pub port_chain: Vec<u8>,
    /// Address on the bus. Changes on every replug.
    pub address: u8,
    /// bDeviceClass.
    pub class: u8,
    /// bInterfaceClass of each interface (may be empty if the OS didn't report them).
    pub interface_classes: Vec<u8>,
}

impl UsbDevice {
    /// `"3554:f58a"` (lowercase hex, as `lsusb` prints it).
    pub fn vid_pid(&self) -> VidPid {
        VidPid {
            vid: self.vid,
            pid: self.pid,
        }
    }

    /// Physical location: `"<bus>-<port>.<port>…"`, e.g. `"1-3.2"`. Empty chain → `"<bus>-root"`.
    pub fn location(&self) -> String {
        if self.port_chain.is_empty() {
            return format!("{}-root", self.bus);
        }
        let ports: Vec<String> = self.port_chain.iter().map(u8::to_string).collect();
        format!("{}-{}", self.bus, ports.join("."))
    }

    /// Serial masked for logs/output. See [`mask_serial`].
    pub fn serial_masked(&self) -> Option<String> {
        self.serial.as_deref().map(mask_serial)
    }

    /// Best human name: product, else manufacturer, else VID:PID.
    pub fn display_name(&self) -> String {
        match (&self.manufacturer, &self.product) {
            (_, Some(p)) if !p.trim().is_empty() => p.trim().to_owned(),
            (Some(m), _) if !m.trim().is_empty() => m.trim().to_owned(),
            _ => self.vid_pid().to_string(),
        }
    }

    /// True for devices a user almost never wants as a trigger: hubs (incl. root hubs),
    /// Bluetooth/wireless controllers, and video-class devices (webcams).
    /// The GUI hides these behind "Show all devices"; the CLI only uses it when asked.
    pub fn is_noise(&self) -> bool {
        self.class == CLASS_HUB
            || self.vid == VID_LINUX_FOUNDATION
            || self.class == CLASS_WIRELESS
            || self
                .interface_classes
                .iter()
                .any(|c| matches!(*c, CLASS_HUB | CLASS_WIRELESS | CLASS_VIDEO))
    }
}

/// A connect/disconnect event. Disconnect carries the full last-known device info
/// (the watcher keeps a live map), so match rules work for both directions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UsbEvent {
    Connected(UsbDevice),
    Disconnected(UsbDevice),
}

impl UsbEvent {
    pub fn device(&self) -> &UsbDevice {
        match self {
            UsbEvent::Connected(d) | UsbEvent::Disconnected(d) => d,
        }
    }

    pub fn kind(&self) -> &'static str {
        match self {
            UsbEvent::Connected(_) => "connected",
            UsbEvent::Disconnected(_) => "disconnected",
        }
    }
}

/// Vendor + product ID pair.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct VidPid {
    pub vid: u16,
    pub pid: u16,
}

impl fmt::Display for VidPid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:04x}:{:04x}", self.vid, self.pid)
    }
}

/// Error from parsing a VID or PID string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseIdError(pub String);

impl fmt::Display for ParseIdError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid USB id: {}", self.0)
    }
}

impl std::error::Error for ParseIdError {}

/// Parse a 16-bit hex id: `"3554"`, `"0x3554"`, `"F58A"`. Exactly 1–4 hex digits.
pub fn parse_hex_id(s: &str) -> Result<u16, ParseIdError> {
    let t = s.trim();
    let digits = t
        .strip_prefix("0x")
        .or_else(|| t.strip_prefix("0X"))
        .unwrap_or(t);
    if digits.is_empty() || digits.len() > 4 || !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(ParseIdError(format!(
            "{s:?} (expected 1-4 hex digits, e.g. \"3554\")"
        )));
    }
    u16::from_str_radix(digits, 16).map_err(|_| ParseIdError(s.to_owned()))
}

impl std::str::FromStr for VidPid {
    type Err = ParseIdError;

    /// `"3554:f58a"`.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let (v, p) = s
            .split_once(':')
            .ok_or_else(|| ParseIdError(format!("{s:?} (expected VID:PID, e.g. 3554:f58a)")))?;
        Ok(VidPid {
            vid: parse_hex_id(v)?,
            pid: parse_hex_id(p)?,
        })
    }
}

/// Mask a serial number so logs don't carry a full device identifier.
///
/// Keeps the first 4 characters and the total length: `"ABCD…(16)"`.
/// Serials of 6 chars or fewer are fully masked (`"…(5)"`) since 4 chars
/// would be most of the identifier. Counts chars, not bytes (no UTF-8 panics).
pub fn mask_serial(serial: &str) -> String {
    let n = serial.chars().count();
    if n <= 6 {
        return format!("…({n})");
    }
    let head: String = serial.chars().take(4).collect();
    format!("{head}…({n})")
}

/// Make a device-supplied string safe to print to a terminal.
///
/// Manufacturer/product/serial strings come from the device's firmware, i.e. they
/// are attacker-controlled. Control characters (incl. ESC, which starts ANSI/OSC
/// sequences) and bidi overrides are replaced with U+FFFD so a hostile device
/// can't rewrite the terminal or spoof another line. Also caps the length.
pub fn sanitize_for_terminal(s: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i == max_chars {
            out.push('…');
            break;
        }
        let bidi = matches!(c, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}');
        out.push(if c.is_control() || bidi {
            '\u{FFFD}'
        } else {
            c
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dev() -> UsbDevice {
        UsbDevice {
            vid: 0x3554,
            pid: 0xf58a,
            serial: Some("ABCDEF123456".into()),
            manufacturer: Some("Compx".into()),
            product: Some("VXE Dongle".into()),
            bus: "1".into(),
            port_chain: vec![3, 2],
            address: 7,
            class: 0,
            interface_classes: vec![3, 3],
        }
    }

    #[test]
    fn vid_pid_formats_lowercase_padded() {
        let d = UsbDevice {
            vid: 0x0a,
            pid: 0xBEEF,
            ..dev()
        };
        assert_eq!(d.vid_pid().to_string(), "000a:beef");
    }

    #[test]
    fn parse_vid_pid_variants() {
        assert_eq!(
            "3554:f58a".parse::<VidPid>().unwrap(),
            VidPid {
                vid: 0x3554,
                pid: 0xf58a
            }
        );
        assert_eq!("0x3554:0XF58A".parse::<VidPid>().unwrap().pid, 0xf58a);
        for bad in [
            "",
            "3554",
            "3554:",
            ":f58a",
            "35541:f58a",
            "zz:00",
            "+1:2",
            "35 4:1",
        ] {
            assert!(bad.parse::<VidPid>().is_err(), "{bad:?} should fail");
        }
    }

    #[test]
    fn location_and_name() {
        assert_eq!(dev().location(), "1-3.2");
        let root = UsbDevice {
            port_chain: vec![],
            ..dev()
        };
        assert_eq!(root.location(), "1-root");
        assert_eq!(dev().display_name(), "VXE Dongle");
        let anon = UsbDevice {
            product: None,
            manufacturer: Some("  ".into()),
            ..dev()
        };
        assert_eq!(anon.display_name(), "3554:f58a");
    }

    #[test]
    fn serial_masking() {
        assert_eq!(mask_serial("ABCDEF123456"), "ABCD…(12)");
        assert_eq!(mask_serial("12345"), "…(5)");
        assert_eq!(mask_serial(""), "…(0)");
        // multi-byte chars must not panic or split
        assert_eq!(mask_serial("ÄÖÜßéèêë"), "ÄÖÜß…(8)");
        assert!(!dev().serial_masked().unwrap().contains("123456"));
    }

    #[test]
    fn terminal_sanitising() {
        assert_eq!(sanitize_for_terminal("VXE Dongle", 64), "VXE Dongle");
        let evil = "ok\x1b]0;pwned\x07\r\nfake line\u{202E}";
        let clean = sanitize_for_terminal(evil, 64);
        assert!(!clean.chars().any(|c| c.is_control() || c == '\u{202E}'));
        assert_eq!(sanitize_for_terminal("abcdef", 3), "abc…");
    }

    #[test]
    fn noise_detection() {
        assert!(!dev().is_noise());
        assert!(
            UsbDevice {
                vid: 0x1d6b,
                ..dev()
            }
            .is_noise()
        );
        assert!(UsbDevice { class: 9, ..dev() }.is_noise());
        assert!(
            UsbDevice {
                interface_classes: vec![0x0e, 0x0e, 1],
                ..dev()
            }
            .is_noise()
        );
        assert!(
            UsbDevice {
                interface_classes: vec![0xe0],
                ..dev()
            }
            .is_noise()
        );
    }
}
