//! Updates: find a newer release, download it, verify it, stage it.
//!
//! Nothing here runs by itself: the CLI (`jankykvm update`) and the GUI's
//! button call it when the user asks, so there is no background traffic.
//!
//! Trust: the only thing believed is the minisign public key compiled in
//! from `release-key.pub`. GitHub (its API, the release assets, SHA256SUMS)
//! is untrusted transport: somebody who takes over the repository can offer
//! files but can't sign them. The signature's *trusted comment* must also
//! name the exact archive (`file:jankykvm-v1.2.3-<target>…`), so an old or
//! other-platform archive can't be passed off as a newer one, and only
//! versions above the running one are ever offered.
//!
//! No HTTP/TLS/zip crates: it runs the system's own `curl` and `tar` by
//! absolute path, without a shell. Installing is the new version's own
//! `service install --from-update`.

use std::fmt;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::str::FromStr;

use jankykvm_core::usb::sanitize_for_terminal;
use minisign_verify::{PublicKey, Signature};

const REPO: &str = "sennafaris28/jankyKVM";
const RELEASE_KEY: &str = include_str!("../release-key.pub");
const MAX_LIST: u64 = 4 * 1024 * 1024;
const MAX_SIG: u64 = 64 * 1024;
const MAX_ARCHIVE: u64 = 200 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version(pub u32, pub u32, pub u32);

impl FromStr for Version {
    type Err = String;
    /// Exactly `MAJOR.MINOR.PATCH`, digits only: it ends up in URLs and paths.
    fn from_str(s: &str) -> Result<Self, String> {
        let bad = || format!("not a version: {}", sanitize_for_terminal(s, 40));
        let mut it = s.split('.').map(|p| {
            let ok = !p.is_empty()
                && p.bytes().all(|b| b.is_ascii_digit())
                && (p == "0" || !p.starts_with('0'));
            if ok { p.parse::<u32>().ok() } else { None }
        });
        match (it.next(), it.next(), it.next(), it.next()) {
            (Some(Some(a)), Some(Some(b)), Some(Some(c)), None) => Ok(Version(a, b, c)),
            _ => Err(bad()),
        }
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.0, self.1, self.2)
    }
}

/// The version of this build.
pub fn current() -> Version {
    env!("CARGO_PKG_VERSION")
        .parse()
        .expect("workspace version is MAJOR.MINOR.PATCH")
}

/// The version in `jankykvm --version` output.
pub fn parse_version_output(out: &str) -> Option<Version> {
    out.trim().strip_prefix("jankykvm ")?.parse().ok()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Check {
    /// Nothing newer than this build.
    UpToDate,
    Available(Version),
    /// A newer release exists, but its signature hasn't been uploaded.
    Unsigned(Version),
}

/// Where releases come from. Not configurable in a shipped binary: only the
/// tests build another one.
struct Source {
    releases: String,
    downloads: String,
    proto: &'static str,
    key: String,
    target: &'static str,
}

impl Source {
    fn github() -> Result<Self, String> {
        Ok(Source {
            releases: format!("https://api.github.com/repos/{REPO}/releases?per_page=20"),
            downloads: format!("https://github.com/{REPO}/releases/download"),
            proto: "=https",
            key: RELEASE_KEY.into(),
            target: target().ok_or("there are no prebuilt releases for this platform")?,
        })
    }

    fn key(&self) -> Result<PublicKey, String> {
        PublicKey::decode(&self.key).map_err(|_| {
            "this build has no release signing key, so it can't verify updates; download the new version by hand".into()
        })
    }

    fn stem(&self, v: Version) -> String {
        format!("jankykvm-v{v}-{}", self.target)
    }

    fn archive(&self, v: Version) -> String {
        let ext = if self.target.contains("windows") {
            "zip"
        } else {
            "tar.gz"
        };
        format!("{}.{ext}", self.stem(v))
    }
}

fn target() -> Option<&'static str> {
    if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        Some("x86_64-unknown-linux-gnu")
    } else if cfg!(all(windows, target_arch = "x86_64")) {
        Some("x86_64-pc-windows-msvc")
    } else if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        Some("aarch64-apple-darwin")
    } else if cfg!(all(target_os = "macos", target_arch = "x86_64")) {
        Some("x86_64-apple-darwin")
    } else {
        None
    }
}

/// Release page for a version, for messages.
pub fn page(v: Version) -> String {
    format!("https://github.com/{REPO}/releases/tag/v{v}")
}

/// Newest release above `cur` that has our archive. Signed ones win; an
/// unsigned newer one is only reported when no signed one exists.
fn pick(list: &serde_json::Value, src: &Source, cur: Version) -> Result<Check, String> {
    let arr = list
        .as_array()
        .ok_or("unexpected answer from GitHub (not a release list)")?;
    let (mut signed, mut unsigned) = (None, None);
    for r in arr {
        if r["draft"] == true {
            continue;
        }
        let Some(v) = r["tag_name"]
            .as_str()
            .and_then(|t| t.strip_prefix('v'))
            .and_then(|t| t.parse::<Version>().ok())
        else {
            continue;
        };
        if v <= cur {
            continue;
        }
        let has = |n: &str| {
            r["assets"]
                .as_array()
                .is_some_and(|a| a.iter().any(|x| x["name"] == n))
        };
        let archive = src.archive(v);
        if !has(&archive) {
            continue;
        }
        let slot = if has(&format!("{archive}.minisig")) {
            &mut signed
        } else {
            &mut unsigned
        };
        *slot = (*slot).max(Some(v));
    }
    Ok(match (signed, unsigned) {
        (Some(v), _) => Check::Available(v),
        (None, Some(v)) => Check::Unsigned(v),
        (None, None) => Check::UpToDate,
    })
}

/// Ask GitHub for the release list (one HTTPS request, nothing about us in it).
pub fn check() -> Result<Check, String> {
    let src = Source::github()?;
    src.key()?;
    let (_lock, dir) = workspace()?;
    check_with(&src, &dir, current())
}

fn check_with(src: &Source, dir: &Path, cur: Version) -> Result<Check, String> {
    let f = dir.join("releases.json");
    fetch(src, &src.releases, &f, MAX_LIST)?;
    let text = std::fs::read_to_string(&f).map_err(|e| format!("{}: {e}", f.display()))?;
    let list = serde_json::from_str(&text).map_err(|e| format!("reading GitHub's answer: {e}"))?;
    pick(&list, src, cur)
}

/// A verified, unpacked release, ready to install. Holds the update lock.
#[derive(Debug)]
pub struct Staged {
    pub version: Version,
    cli: PathBuf,
    _lock: File,
}

/// Download `v`, verify its signature, unpack it, and check that it runs
/// here and could install. Changes nothing outside our own update folder.
pub fn prepare(v: Version, config: Option<&Path>) -> Result<Staged, String> {
    if v <= current() {
        return Err(format!("{v} isn't newer than this version ({})", current()));
    }
    let (lock, dir) = workspace()?;
    let cli = stage(&Source::github()?, &dir, v)?;
    let s = Staged {
        version: v,
        cli,
        _lock: lock,
    };
    // Rehearsal by the new version itself: is there an install to update, does
    // it accept the config, is the install dir safe?
    let out = s
        .installer(config, true, true)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("{}: {e}", s.cli.display()))?;
    if !out.status.success() {
        return Err(format!(
            "version {v} can't be installed here: {}",
            clean(&out.stderr)
        ));
    }
    Ok(s)
}

impl Staged {
    /// `hidden`: no console window (GUI). In a terminal it must stay false,
    /// or the output goes to a hidden console instead of the user's.
    fn installer(&self, config: Option<&Path>, dry_run: bool, hidden: bool) -> Command {
        let mut c = if hidden {
            command(&self.cli)
        } else {
            Command::new(&self.cli)
        };
        if let Some(p) = config {
            c.arg("--config").arg(p);
        }
        c.args(["service", "install", "--from-update"]);
        if dry_run {
            c.arg("--dry-run");
        }
        c
    }

    /// Install in the foreground (CLI): inherits the terminal.
    pub fn install(&self, config: Option<&Path>) -> Result<(), String> {
        let st = self
            .installer(config, false, false)
            .status()
            .map_err(|e| format!("{}: {e}", self.cli.display()))?;
        if st.success() {
            Ok(())
        } else {
            Err(format!("installing {} failed ({st})", self.version))
        }
    }

    /// Install from the GUI: the installer outlives us (it asks us to quit),
    /// so it gets its own process group and writes to a log file.
    pub fn install_detached(&self, config: Option<&Path>) -> Result<(Child, PathBuf), String> {
        let log = jankykvm_core::config::state_dir()
            .ok_or("no state dir")?
            .join("update.log");
        let f = File::create(&log).map_err(|e| format!("{}: {e}", log.display()))?;
        let f2 = f
            .try_clone()
            .map_err(|e| format!("{}: {e}", log.display()))?;
        let mut c = self.installer(config, false, true);
        c.stdin(Stdio::null()).stdout(f).stderr(f2);
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            c.process_group(0);
        }
        let child = c
            .spawn()
            .map_err(|e| format!("{}: {e}", self.cli.display()))?;
        Ok((child, log))
    }
}

/// Our private folder, emptied, plus a lock so two updates can't interleave.
fn workspace() -> Result<(File, PathBuf), String> {
    let state = jankykvm_core::config::state_dir().ok_or("no state dir")?;
    std::fs::create_dir_all(&state).map_err(|e| format!("{}: {e}", state.display()))?;
    let lockp = state.join("update.lock");
    let lock = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lockp)
        .map_err(|e| format!("{}: {e}", lockp.display()))?;
    match lock.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => {
            return Err("another update is already running".into());
        }
        Err(std::fs::TryLockError::Error(e)) => {
            return Err(format!("{}: {e}", lockp.display()));
        }
    }
    let dir = state.join("update");
    fresh_dir(&dir)?;
    Ok((lock, dir))
}

fn fresh_dir(dir: &Path) -> Result<(), String> {
    let err = |e: std::io::Error| format!("{}: {e}", dir.display());
    match std::fs::symlink_metadata(dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(err(e)),
        Ok(m) if !m.is_dir() => return Err(format!("{}: not a directory", dir.display())),
        Ok(_) => std::fs::remove_dir_all(dir).map_err(err)?,
    }
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut b = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        b.mode(0o700);
    }
    b.create(dir).map_err(err)
}

/// Download, verify, unpack. Returns the new CLI binary.
fn stage(src: &Source, dir: &Path, v: Version) -> Result<PathBuf, String> {
    let key = src.key()?;
    let name = src.archive(v);
    let (archive, sig) = (dir.join(&name), dir.join(format!("{name}.minisig")));
    let url = format!("{}/v{v}/{name}", src.downloads);
    fetch(src, &format!("{url}.minisig"), &sig, MAX_SIG)?;
    fetch(src, &url, &archive, MAX_ARCHIVE)?;
    let text = std::fs::read_to_string(&sig).map_err(|e| format!("{}: {e}", sig.display()))?;
    // Nothing from the archive is parsed or run before this passes.
    verify(&key, &text, &archive, &name)
        .map_err(|e| format!("REFUSED {name}: {e}. Nothing was installed"))?;
    unpack(&archive, dir)?;
    let root = dir.join(src.stem(v));
    let exts = if cfg!(windows) { ".exe" } else { "" };
    let mut need = vec!["jankykvm", "jankykvm-gui"];
    if cfg!(windows) {
        need.push("jankykvmd");
    }
    for n in need {
        let p = root.join(format!("{n}{exts}"));
        if !std::fs::symlink_metadata(&p).is_ok_and(|m| m.is_file()) {
            return Err(format!("{name} has no {n}{exts}"));
        }
    }
    let cli = root.join(format!("jankykvm{exts}"));
    let out = command(&cli)
        .arg("--version")
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("the new version doesn't start here: {e}"))?;
    if parse_version_output(&String::from_utf8_lossy(&out.stdout)) != Some(v) {
        return Err(format!(
            "the new version doesn't start here ({}): {}",
            out.status,
            clean(&out.stderr)
        ));
    }
    Ok(cli)
}

/// `file` is signed by `key`, and signed *as* `name`.
fn verify(key: &PublicKey, sig: &str, file: &Path, name: &str) -> Result<(), String> {
    let sig = Signature::decode(sig).map_err(|e| format!("bad signature file: {e}"))?;
    let mut s = key.verify_stream(&sig).map_err(|e| e.to_string())?;
    let mut f = File::open(file).map_err(|e| e.to_string())?;
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = f.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        s.update(&buf[..n]);
    }
    s.finalize().map_err(|e| e.to_string())?;
    // minisign's default trusted comment: "timestamp:…\tfile:NAME\thashed".
    let signed_as = sig
        .trusted_comment()
        .split('\t')
        .find_map(|p| p.strip_prefix("file:"));
    if signed_as != Some(name) {
        return Err(format!(
            "the signature is for {}, not this file",
            sanitize_for_terminal(signed_as.unwrap_or("an unnamed file"), 100)
        ));
    }
    Ok(())
}

fn fetch(src: &Source, url: &str, to: &Path, max: u64) -> Result<(), String> {
    let curl = tool("curl")?;
    let out = command(&curl)
        // -q must come first: ignore ~/.curlrc.
        .args(["-q", "--proto", src.proto, "--proto-redir", src.proto])
        .args(["--tlsv1.2", "--fail", "--silent", "--show-error"])
        .args(["--location", "--max-redirs", "5"])
        .args(["--connect-timeout", "15", "--max-time", "600"])
        .args(["--max-filesize", &max.to_string()])
        .args(["--user-agent", "jankykvm-updater", "--output"])
        .arg(to)
        .args(["--url", url])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("{}: {e}", curl.display()))?;
    if !out.status.success() {
        return Err(format!("download failed: {}", clean(&out.stderr)));
    }
    let len = std::fs::metadata(to)
        .map_err(|e| format!("{}: {e}", to.display()))?
        .len();
    if len > max {
        return Err(format!(
            "download failed: {len} bytes is over the {max} limit"
        ));
    }
    Ok(())
}

/// Windows' `tar.exe` is bsdtar, which reads zip files too.
fn unpack(archive: &Path, dir: &Path) -> Result<(), String> {
    let tar = tool("tar")?;
    let out = command(&tar)
        .arg("-xf")
        .arg(archive)
        .arg("-C")
        .arg(dir)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("{}: {e}", tar.display()))?;
    if !out.status.success() {
        return Err(format!("unpacking failed: {}", clean(&out.stderr)));
    }
    Ok(())
}

fn tool(name: &str) -> Result<PathBuf, String> {
    let p = if cfg!(windows) {
        PathBuf::from(std::env::var_os("SystemRoot").ok_or("%SystemRoot% isn't set")?)
            .join("System32")
            .join(format!("{name}.exe"))
    } else {
        Path::new("/usr/bin").join(name)
    };
    check_tool(&p).map_err(|e| format!("the updater needs {name}: {e}"))?;
    Ok(p)
}

/// System tools must be absolute, present, and not replaceable by others
/// (Unix: owned by root, not group/world-writable).
pub fn check_tool(p: &Path) -> Result<(), String> {
    if !p.is_absolute() {
        return Err(format!("{}: not absolute", p.display()));
    }
    let m = std::fs::metadata(p).map_err(|e| format!("{}: {e}", p.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if m.uid() != 0 || m.mode() & 0o022 != 0 {
            return Err(format!(
                "{}: refusing to run (not root-owned, or writable by group/others)",
                p.display()
            ));
        }
    }
    #[cfg(not(unix))]
    let _ = m;
    Ok(())
}

/// A command that never flashes a console window on Windows. With no console
/// of its own (GUI) it gets a hidden one; output still goes where it's sent.
fn command(exe: &Path) -> Command {
    #[allow(unused_mut)]
    let mut c = Command::new(exe);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        c.creation_flags(CREATE_NO_WINDOW);
    }
    c
}

fn clean(b: &[u8]) -> String {
    sanitize_for_terminal(String::from_utf8_lossy(b).trim(), 500)
}

#[cfg(test)]
mod tests;
