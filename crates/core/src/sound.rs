//! Switch sounds: the config section, the built-in sounds (synthesised here,
//! so there are no audio files to license or ship) and a small WAV reader.
//! Pure; playback is `jankykvm_daemon::sound`.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::config::Event;

/// Largest sound file we read, and the longest we play.
pub const MAX_FILE_BYTES: u64 = 20 * 1024 * 1024;
const MAX_SECONDS: usize = 10;
const RATE: u32 = 44_100;

/// `[sound]`: played when the trigger was plugged in or out and its profile
/// has been applied.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Sound {
    #[serde(default = "yes")]
    pub enabled: bool,
    /// 0..=100
    #[serde(default = "default_volume")]
    pub volume: u8,
    #[serde(default)]
    pub on_connect: Choice,
    #[serde(default)]
    pub on_disconnect: Choice,
}

fn yes() -> bool {
    true
}
fn default_volume() -> u8 {
    60
}

impl Default for Sound {
    fn default() -> Self {
        Self {
            enabled: true,
            volume: default_volume(),
            on_connect: Choice::default(),
            on_disconnect: Choice::default(),
        }
    }
}

impl Sound {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    pub fn choice(&self, ev: Event) -> &Choice {
        match ev {
            Event::Connect => &self.on_connect,
            Event::Disconnect => &self.on_disconnect,
        }
    }

    pub fn choice_mut(&mut self, ev: Event) -> &mut Choice {
        match ev {
            Event::Connect => &mut self.on_connect,
            Event::Disconnect => &mut self.on_disconnect,
        }
    }

    /// Would `ev` make a sound?
    pub fn audible(&self, ev: Event) -> bool {
        self.enabled && self.volume > 0 && *self.choice(ev) != Choice::None
    }

    /// Problems that don't depend on this PC's files (a config can be shared
    /// between PCs; a missing file is only an error when it's played).
    pub fn problems(&self) -> Vec<String> {
        let mut v = Vec::new();
        if self.volume > 100 {
            v.push("sound.volume must be 0..=100".to_owned());
        }
        for ev in [Event::Connect, Event::Disconnect] {
            if let Choice::File(p) = self.choice(ev) {
                if p.trim().is_empty() {
                    v.push(format!("sound for {}: choose a .wav file", ev.name()));
                } else if p.len() > 1024 || p.chars().any(char::is_control) {
                    v.push(format!("sound for {}: not a usable path", ev.name()));
                }
            }
        }
        v
    }
}

/// Which sound: `chime`, `blip`, `pop`, `none` or `file:<path to a .wav>`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub enum Choice {
    #[default]
    Chime,
    Blip,
    Pop,
    None,
    File(String),
}

impl fmt::Display for Choice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Choice::Chime => f.write_str("chime"),
            Choice::Blip => f.write_str("blip"),
            Choice::Pop => f.write_str("pop"),
            Choice::None => f.write_str("none"),
            Choice::File(p) => write!(f, "file:{p}"),
        }
    }
}

impl TryFrom<String> for Choice {
    type Error = String;
    fn try_from(s: String) -> Result<Self, String> {
        Ok(match s.as_str() {
            "chime" => Choice::Chime,
            "blip" => Choice::Blip,
            "pop" => Choice::Pop,
            "none" => Choice::None,
            _ => match s.strip_prefix("file:") {
                Some(p) => Choice::File(p.to_owned()),
                None => {
                    return Err(format!(
                        "unknown sound {s:?} (expected chime, blip, pop, none, file:<path>)"
                    ));
                }
            },
        })
    }
}

impl From<Choice> for String {
    fn from(c: Choice) -> String {
        c.to_string()
    }
}

/// 16-bit PCM, interleaved.
#[derive(Debug, Clone, PartialEq)]
pub struct Pcm {
    pub channels: u16,
    pub rate: u32,
    pub samples: Vec<i16>,
}

/// The built-in sound for `c`; rising for connect, falling for disconnect.
/// `None` for `none` and files.
pub fn builtin(c: &Choice, ev: Event) -> Option<Pcm> {
    let up = ev == Event::Connect;
    let order = |a: f32, b: f32| if up { [a, b] } else { [b, a] };
    let samples = match c {
        Choice::Chime => notes(&order(659.26, 987.77), 0.13, 0.55, 7.0, 0.25),
        Choice::Blip => notes(&order(880.0, 1318.5), 0.07, 0.06, 12.0, 0.1),
        Choice::Pop => {
            let [from, to] = order(320.0, 900.0);
            sweep(from, to, 0.09)
        }
        Choice::None | Choice::File(_) => return None,
    };
    Some(Pcm {
        channels: 1,
        rate: RATE,
        samples,
    })
}

/// Silence first: a sleeping audio device swallows the first moments.
fn lead_in() -> Vec<f32> {
    vec![0.0; RATE as usize / 15]
}

/// Soft start and end, so nothing clicks.
fn fade(i: usize, n: usize) -> f32 {
    let edge = (RATE as usize / 250).min(n / 2).max(1);
    (i.min(n - 1 - i) as f32 / edge as f32).min(1.0)
}

/// Notes starting `gap` s apart, each `len` s, decaying, with a bit of the
/// octave above mixed in.
fn notes(freqs: &[f32], gap: f32, len: f32, decay: f32, octave: f32) -> Vec<i16> {
    let mut out = lead_in();
    let start = out.len();
    let n = (len * RATE as f32) as usize;
    for (k, f) in freqs.iter().enumerate() {
        let at = start + (k as f32 * gap * RATE as f32) as usize;
        out.resize(out.len().max(at + n), 0.0);
        for i in 0..n {
            let t = i as f32 / RATE as f32;
            let w = std::f32::consts::TAU * f * t;
            out[at + i] +=
                0.45 * fade(i, n) * (-decay * t).exp() * (w.sin() + octave * (2.0 * w).sin());
        }
    }
    to_i16(&out)
}

fn sweep(from: f32, to: f32, len: f32) -> Vec<i16> {
    let mut out = lead_in();
    let n = (len * RATE as f32) as usize;
    let mut phase = 0.0f32;
    for i in 0..n {
        let x = i as f32 / n as f32;
        phase += std::f32::consts::TAU * (from + (to - from) * x) / RATE as f32;
        out.push(0.7 * fade(i, n) * (1.0 - 0.6 * x) * phase.sin());
    }
    to_i16(&out)
}

fn to_i16(v: &[f32]) -> Vec<i16> {
    v.iter()
        .map(|s| (s.clamp(-1.0, 1.0) * f32::from(i16::MAX)) as i16)
        .collect()
}

impl Pcm {
    /// Volume 0..=100, squared so the slider feels even to the ear.
    pub fn scale(&mut self, volume: u8) {
        let g = f32::from(volume.min(100)) / 100.0;
        for s in &mut self.samples {
            *s = (f32::from(*s) * g * g) as i16;
        }
    }

    pub fn to_wav(&self) -> Vec<u8> {
        let data = (self.samples.len() * 2) as u32;
        let align = self.channels * 2;
        let mut w = Vec::with_capacity(44 + data as usize);
        w.extend(b"RIFF");
        w.extend((36 + data).to_le_bytes());
        w.extend(b"WAVEfmt ");
        w.extend(16u32.to_le_bytes());
        w.extend(1u16.to_le_bytes());
        w.extend(self.channels.to_le_bytes());
        w.extend(self.rate.to_le_bytes());
        w.extend((self.rate * u32::from(align)).to_le_bytes());
        w.extend(align.to_le_bytes());
        w.extend(16u16.to_le_bytes());
        w.extend(b"data");
        w.extend(data.to_le_bytes());
        for s in &self.samples {
            w.extend(s.to_le_bytes());
        }
        w
    }

    /// Read a WAV: PCM 8/16/24/32-bit or 32-bit float, 1–8 channels. Only the
    /// first 10 s are kept. Never trusts a length in the file.
    pub fn from_wav(b: &[u8]) -> Result<Self, String> {
        if b.get(..4) != Some(b"RIFF") || b.get(8..12) != Some(b"WAVE") {
            return Err("not a .wav file".into());
        }
        let u16_at = |c: &[u8], i: usize| u16::from_le_bytes([c[i], c[i + 1]]);
        let mut fmt = None;
        let mut rest = &b[12..];
        while let Some((head, tail)) = rest.split_at_checked(8) {
            let len = u32::from_le_bytes([head[4], head[5], head[6], head[7]]) as usize;
            let body = &tail[..len.min(tail.len())];
            match &head[..4] {
                b"fmt " if body.len() >= 16 => {
                    let mut kind = u16_at(body, 0);
                    if kind == 0xfffe && body.len() >= 26 {
                        kind = u16_at(body, 24); // WAVE_FORMAT_EXTENSIBLE
                    }
                    let rate = u32::from_le_bytes([body[4], body[5], body[6], body[7]]);
                    fmt = Some((kind, u16_at(body, 2), rate, u16_at(body, 14)));
                }
                b"data" => {
                    let (kind, channels, rate, bits) = fmt.ok_or("damaged .wav (no format)")?;
                    if !(1..=8).contains(&channels) || !(8_000..=192_000).contains(&rate) {
                        return Err(format!(
                            "unsupported .wav ({channels} channels at {rate} Hz)"
                        ));
                    }
                    let conv: fn(&[u8]) -> i16 = match (kind, bits) {
                        (1, 8) => |s| (i16::from(s[0]) - 128) << 8,
                        (1, 16) => |s| i16::from_le_bytes([s[0], s[1]]),
                        (1, 24) => |s| i16::from_le_bytes([s[1], s[2]]),
                        (1, 32) => |s| i16::from_le_bytes([s[2], s[3]]),
                        (3, 32) => |s| {
                            let f = f32::from_le_bytes([s[0], s[1], s[2], s[3]]);
                            (f.clamp(-1.0, 1.0) * f32::from(i16::MAX)) as i16
                        },
                        _ => {
                            return Err(format!(
                                "unsupported .wav encoding (type {kind}, {bits}-bit); save it as 16-bit PCM"
                            ));
                        }
                    };
                    let size = usize::from(bits / 8);
                    let frame = size * usize::from(channels);
                    let frames = (body.len() / frame).min(rate as usize * MAX_SECONDS);
                    if frames == 0 {
                        return Err("the .wav is empty".into());
                    }
                    return Ok(Pcm {
                        channels,
                        rate,
                        samples: body[..frames * frame]
                            .chunks_exact(size)
                            .map(conv)
                            .collect(),
                    });
                }
                _ => {}
            }
            // Chunks are padded to an even length.
            rest = tail.get(len.saturating_add(len & 1)..).unwrap_or(&[]);
        }
        Err("damaged .wav (no audio data)".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtins_are_audible_short_and_differ_per_event() {
        for c in [Choice::Chime, Choice::Blip, Choice::Pop] {
            let up = builtin(&c, Event::Connect).unwrap();
            let down = builtin(&c, Event::Disconnect).unwrap();
            assert_ne!(up, down, "{c}");
            for p in [up, down] {
                let peak = p.samples.iter().map(|s| s.unsigned_abs()).max().unwrap();
                assert!((8_000..32_767).contains(&peak), "{c}: peak {peak}");
                assert!(p.samples.len() < RATE as usize, "{c}: under 1 s");
                assert!(p.samples.last().unwrap().abs() < 400, "{c}: no click");
            }
        }
        assert_eq!(builtin(&Choice::None, Event::Connect), None);
    }

    #[test]
    fn wav_roundtrip_and_volume() {
        let p = builtin(&Choice::Chime, Event::Connect).unwrap();
        assert_eq!(Pcm::from_wav(&p.to_wav()).unwrap(), p);
        let mut q = Pcm {
            channels: 2,
            rate: 48_000,
            samples: vec![1000, -1000],
        };
        q.scale(50);
        assert_eq!(q.samples, [250, -250]);
        q.scale(0);
        assert_eq!(q.samples, [0, 0]);
    }

    fn wav(kind: u16, ch: u16, bits: u16, data: &[u8]) -> Vec<u8> {
        let mut w = b"RIFF\0\0\0\0WAVEfmt \x10\0\0\0".to_vec();
        w.extend(kind.to_le_bytes());
        w.extend(ch.to_le_bytes());
        w.extend(8000u32.to_le_bytes());
        w.extend([0; 6]);
        w.extend(bits.to_le_bytes());
        w.extend(b"LIST\x03\0\0\0abc\0"); // odd length, padded
        w.extend(b"data");
        w.extend((data.len() as u32).to_le_bytes());
        w.extend(data);
        w
    }

    #[test]
    fn reads_common_encodings() {
        let s = |w: Vec<u8>| Pcm::from_wav(&w).unwrap().samples;
        assert_eq!(s(wav(1, 1, 8, &[128, 255])), [0, 127 << 8]);
        assert_eq!(s(wav(1, 1, 24, &[9, 0x34, 0x12])), [0x1234]);
        assert_eq!(s(wav(1, 1, 32, &[9, 9, 0x34, 0x12])), [0x1234]);
        assert_eq!(s(wav(3, 1, 32, &1.0f32.to_le_bytes())), [i16::MAX]);
        // Longer than 10 s: cut.
        assert_eq!(s(wav(1, 1, 8, &vec![0; 100_000])).len(), 80_000);
    }

    #[test]
    fn hostile_wavs_are_errors_not_panics() {
        assert!(Pcm::from_wav(b"").is_err());
        assert!(Pcm::from_wav(b"ID3 an mp3, really").is_err());
        assert!(Pcm::from_wav(&wav(1, 0, 16, &[0, 0])).is_err());
        assert!(Pcm::from_wav(&wav(1, 1, 0, &[0, 0])).is_err());
        assert!(Pcm::from_wav(&wav(0x55, 1, 16, &[0, 0])).is_err());
        assert!(
            Pcm::from_wav(&wav(1, 2, 16, &[0, 0])).is_err(),
            "half a frame"
        );
        let good = wav(1, 2, 16, &[1, 0, 2, 0, 3, 0, 4, 0]);
        for n in 0..good.len() {
            let _ = Pcm::from_wav(&good[..n]);
        }
        for i in 0..good.len() {
            let mut b = good.clone();
            b[i] = 0xff;
            let _ = Pcm::from_wav(&b);
        }
    }
}
