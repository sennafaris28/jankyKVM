//! Minimal EDID 1.x base-block parsing: just the identity fields used for
//! display keys, formatted exactly like GNOME Mutter's `GetCurrentState`
//! (`meta-output.c`, `set_output_details_from_edid`, Mutter 50.1), so the same
//! monitor gets the same `edid:VENDOR:PRODUCT:SERIAL` key on every OS:
//!
//! - vendor: 3-letter PNP id from bytes 8–9;
//! - product: the product-name descriptor (tag 0xFC), else `0x%04x` of the
//!   product code (bytes 10–11, little endian);
//! - serial: the serial-number descriptor (tag 0xFF), else `0x%08x` of the
//!   numeric serial (bytes 12–15, little endian).
//!
//! Descriptor strings end at the first `\n` and lose trailing spaces (EDID pads
//! them with 0x20). This parser reads untrusted bytes (the monitor's firmware):
//! it never indexes past the slice and rejects non-printable text.

const HEADER: [u8; 8] = [0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x00];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EdidId {
    pub vendor: String,
    pub product: String,
    pub serial: String,
}

/// PNP id from the big-endian packed 5-bit letters ('A' = 1). Also used for
/// the `edidManufactureId` Windows reports (same encoding, byte-swapped).
pub fn pnp_id(packed_be: u16) -> Option<String> {
    let s: String = [10u16, 5, 0]
        .iter()
        .map(|sh| ((packed_be >> sh) & 0x1f) as u8)
        .map(|v| (1..=26).contains(&v).then_some((b'A' + v - 1) as char))
        .collect::<Option<String>>()?;
    Some(s)
}

fn descriptor_text(raw: &[u8]) -> Option<String> {
    let end = raw.iter().position(|&b| b == b'\n').unwrap_or(raw.len());
    let s = std::str::from_utf8(&raw[..end]).ok()?.trim_end_matches(' ');
    (!s.is_empty() && s.chars().all(|c| c.is_ascii_graphic() || c == ' ')).then(|| s.to_owned())
}

pub fn parse(edid: &[u8]) -> Option<EdidId> {
    if edid.len() < 128 || edid[..8] != HEADER {
        return None;
    }
    let vendor = pnp_id(u16::from_be_bytes([edid[8], edid[9]]))?;
    let product_code = u16::from_le_bytes([edid[10], edid[11]]);
    let serial_num = u32::from_le_bytes([edid[12], edid[13], edid[14], edid[15]]);
    let (mut name, mut serial) = (None, None);
    // Four 18-byte descriptors at 54, 72, 90, 108. A display descriptor starts
    // with 00 00 00 <tag> 00, then 13 bytes of text.
    for off in [54usize, 72, 90, 108] {
        let d = &edid[off..off + 18];
        if d[0] != 0 || d[1] != 0 || d[2] != 0 {
            continue; // detailed timing descriptor
        }
        match d[3] {
            0xFC if name.is_none() => name = descriptor_text(&d[5..18]),
            0xFF if serial.is_none() => serial = descriptor_text(&d[5..18]),
            _ => {}
        }
    }
    Some(EdidId {
        vendor,
        product: name.unwrap_or_else(|| format!("0x{product_code:04x}")),
        serial: serial.unwrap_or_else(|| format!("0x{serial_num:08x}")),
    })
}

#[cfg(test)]
pub(crate) fn sample(
    vendor: &str,
    code: u16,
    serial_num: u32,
    name: Option<&str>,
    serial: Option<&str>,
) -> Vec<u8> {
    let mut e = vec![0u8; 128];
    e[..8].copy_from_slice(&HEADER);
    let b = vendor.as_bytes();
    let packed = ((u16::from(b[0] - b'A' + 1)) << 10)
        | ((u16::from(b[1] - b'A' + 1)) << 5)
        | u16::from(b[2] - b'A' + 1);
    e[8..10].copy_from_slice(&packed.to_be_bytes());
    e[10..12].copy_from_slice(&code.to_le_bytes());
    e[12..16].copy_from_slice(&serial_num.to_le_bytes());
    e[54] = 1; // first descriptor: a detailed timing (non-zero pixel clock)
    let mut put = |off: usize, tag: u8, text: &str| {
        e[off + 3] = tag;
        let mut t = text.as_bytes().to_vec();
        t.push(b'\n');
        t.resize(13, b' ');
        e[off + 5..off + 18].copy_from_slice(&t);
    };
    if let Some(n) = name {
        put(72, 0xFC, n);
    }
    if let Some(s) = serial {
        put(90, 0xFF, s);
    }
    e
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn descriptors_win_like_mutter() {
        let e = sample(
            "AUS",
            0x27af,
            0x0102_0304,
            Some("XG27AQDMG"),
            Some("S1LMQS012345"),
        );
        assert_eq!(
            parse(&e),
            Some(EdidId {
                vendor: "AUS".into(),
                product: "XG27AQDMG".into(),
                serial: "S1LMQS012345".into()
            })
        );
    }

    #[test]
    fn numeric_fallbacks_like_mutter() {
        // Laptop panel: no name/serial descriptors → "0x%04x" / "0x%08x".
        let e = sample("LEN", 0x41c6, 0, None, None);
        let id = parse(&e).unwrap();
        assert_eq!(
            (id.product.as_str(), id.serial.as_str()),
            ("0x41c6", "0x00000000")
        );
        assert!(
            !crate::display::is_meaningful_serial(&id.serial),
            "→ connector key, as on Linux"
        );
    }

    #[test]
    fn hostile_or_short_input() {
        assert_eq!(parse(&[0u8; 10]), None);
        assert_eq!(parse(&[0u8; 128]), None, "bad header");
        let mut e = sample("DEL", 1, 7, Some("ok"), Some("x"));
        e[90 + 5] = 0x1b; // ESC in the serial descriptor → ignored, numeric fallback
        assert_eq!(parse(&e).unwrap().serial, "0x00000007");
        assert_eq!(pnp_id(0), None);
    }
}
