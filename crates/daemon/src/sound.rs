//! Playing the switch sounds (`core::sound` makes them).
//!
//! The daemon doesn't play them itself: it starts `jankykvm sound <event>`
//! and carries on, so audio drivers never load into the long-running process
//! and a hung audio device can't hold up a switch.

use std::path::Path;

use jankykvm_core::config::Event;
use jankykvm_core::sound::{Choice, MAX_FILE_BYTES, Pcm, Sound, builtin};

/// Play the sound for `ev` and return when it's finished. Ignores `enabled`
/// (that's for the caller), so the settings window can preview.
pub fn play(cfg: &Sound, ev: Event) -> Result<(), String> {
    let mut pcm = match cfg.choice(ev) {
        Choice::None => return Ok(()),
        Choice::File(p) => read_wav(Path::new(p.trim()))?,
        c => builtin(c, ev).ok_or("no such sound")?,
    };
    pcm.scale(cfg.volume);
    play_wav(&pcm.to_wav())
}

fn read_wav(p: &Path) -> Result<Pcm, String> {
    use std::io::Read;
    let err = |e: std::io::Error| format!("{}: {e}", p.display());
    // Also refuses pipes and devices, which could block forever.
    if !std::fs::metadata(p).map_err(err)?.is_file() {
        return Err(format!("{}: not a file", p.display()));
    }
    let mut b = Vec::new();
    std::fs::File::open(p)
        .map_err(err)?
        .take(MAX_FILE_BYTES + 1)
        .read_to_end(&mut b)
        .map_err(err)?;
    if b.len() as u64 > MAX_FILE_BYTES {
        return Err(format!("{}: larger than 20 MB", p.display()));
    }
    Pcm::from_wav(&b).map_err(|e| format!("{}: {e}", p.display()))
}

#[cfg(windows)]
fn play_wav(wav: &[u8]) -> Result<(), String> {
    crate::win::play_wav(wav)
}

/// The desktop's own player, by absolute path, with a private temp file.
#[cfg(not(windows))]
fn play_wav(wav: &[u8]) -> Result<(), String> {
    const PLAYERS: &[&str] = if cfg!(target_os = "macos") {
        &["/usr/bin/afplay"]
    } else {
        &["/usr/bin/pw-play", "/usr/bin/paplay", "/usr/bin/aplay"]
    };
    let player = PLAYERS
        .iter()
        .find(|p| Path::new(p).is_file())
        .ok_or_else(|| format!("no sound player found (looked for {})", PLAYERS.join(", ")))?;
    let dir = jankykvm_core::config::state_dir().ok_or("no state dir")?;
    let f = dir.join(format!("sound-{}.wav", std::process::id()));
    jankykvm_core::config::write_atomic(&f, wav).map_err(|e| format!("{}: {e}", f.display()))?;
    let out = std::process::Command::new(player)
        .arg(&f)
        .stdin(std::process::Stdio::null())
        .output();
    let _ = std::fs::remove_file(&f);
    let out = out.map_err(|e| format!("{player}: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        let e = String::from_utf8_lossy(&out.stderr);
        Err(format!(
            "{player}: {} {}",
            out.status,
            jankykvm_core::usb::sanitize_for_terminal(e.trim(), 200)
        ))
    }
}

/// Start `jankykvm sound <event>` in the background. Errors are only worth a
/// log line; `done` gets them.
pub fn spawn_player(config: &Path, ev: Event, done: impl FnOnce(String) + Send + 'static) {
    let config = config.to_path_buf();
    let run = move || -> Result<(), String> {
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let mut c = std::process::Command::new(exe);
        c.arg("sound").arg(ev.name()).arg("--config").arg(config);
        c.stdin(std::process::Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const DETACHED_PROCESS: u32 = 0x0000_0008;
            c.creation_flags(DETACHED_PROCESS);
        }
        // Waits for it, so it never lingers as a zombie on Unix.
        let out = c.output().map_err(|e| e.to_string())?;
        if out.status.success() {
            return Ok(());
        }
        Err(String::from_utf8_lossy(&out.stderr).trim().to_owned())
    };
    let _ = std::thread::Builder::new()
        .name("sound".into())
        .spawn(move || {
            if let Err(e) = run() {
                done(format!("sound not played: {e}"));
            }
        });
}
