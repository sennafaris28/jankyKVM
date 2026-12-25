//! `jankykvm service install | uninstall`: per-user autostart for the daemon
//! and the tray icon, on all three OSes.
//!
//! | OS | daemon | tray (`jankykvm-gui --hidden`) |
//! |---|---|---|
//! | Linux | systemd user unit `jankykvm.service` (`daemon-reload` + `enable` + `restart`) | XDG autostart `jankykvm-gui.desktop` |
//! | macOS | LaunchAgent `jankykvm.daemon` (`launchctl bootstrap gui/<uid>`) | LaunchAgent `jankykvm.gui` |
//! | Windows | Task Scheduler at-logon task `jankykvm-daemon` running `jankykvmd.exe` (no console) | task `jankykvm-gui` |
//!
//! Nothing here runs as root/admin or as SYSTEM: display changes must happen
//! in the user's own session.
//!
//! Planning is pure ([`plan_install`], [`plan_uninstall`] → a list of
//! [`Step`]s), so all three OSes are unit-tested on Linux, and `--dry-run`
//! prints exactly the steps that would run. Execution never uses a shell:
//! `systemctl` / `launchctl` / `schtasks` are absolute paths, checked to be
//! system-owned and not writable by others, called with argument arrays.
//!
//! Binaries are copied to a per-user directory first (Linux `~/.local/bin`,
//! macOS `~/Library/Application Support/jankykvm/bin`, Windows
//! `%LOCALAPPDATA%\Programs\jankykvm`), so the service never points into a
//! build tree. Copies go through a temp file + rename, which also works while
//! the old binary is running.

use std::fmt;
use std::path::{Path, PathBuf};

use crate::Res;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Os {
    Linux,
    Mac,
    Windows,
}

/// What the plan is built from. Discovered from the real system by
/// [`Env::discover`]; built by hand in tests.
#[derive(Debug, Clone)]
pub struct Env {
    pub os: Os,
    pub home: PathBuf,
    /// Per-user config dir root (Linux `~/.config`, honours XDG_CONFIG_HOME).
    pub config_home: PathBuf,
    /// Per-user data dir root (Linux `~/.local/share`, honours XDG_DATA_HOME):
    /// app-menu launcher and icon.
    pub data_home: PathBuf,
    /// Where binaries are installed.
    pub bin_dir: PathBuf,
    /// The running `jankykvm` binary.
    pub exe: PathBuf,
    /// `jankykvm-gui` next to it, if built.
    pub gui: Option<PathBuf>,
    /// `jankykvmd` next to it, if built (required on Windows).
    pub daemon: Option<PathBuf>,
    /// `--config` passed to `jankykvm`, baked into the service command line.
    pub config: Option<PathBuf>,
    /// jankykvm's own config dir and state dir (for `--purge`).
    pub config_dir: Option<PathBuf>,
    pub state_dir: Option<PathBuf>,
    /// macOS: our uid (for `gui/<uid>`).
    pub uid: Option<u32>,
    /// Windows: our SID (task principal) and `%SystemRoot%`.
    pub sid: Option<String>,
    pub system_root: Option<PathBuf>,
}

/// One action. `Run` failures abort unless `may_fail`; `Remove*` of a missing
/// path is fine.
#[derive(Debug, Clone, PartialEq)]
pub enum Step {
    Mkdir(PathBuf),
    /// Copy a binary (temp + rename, 0755 on Unix).
    CopyExe {
        from: PathBuf,
        to: PathBuf,
    },
    /// Write a file (0600 on Unix: only we read our own unit files).
    Write {
        path: PathBuf,
        contents: Vec<u8>,
    },
    Remove(PathBuf),
    /// Remove a whole directory (`--purge` only; must end in a `jankykvm`
    /// path component).
    RemoveDir(PathBuf),
    Run {
        exe: PathBuf,
        args: Vec<String>,
        may_fail: bool,
    },
    /// Ask a running `jankykvm-gui` to exit over its own channel (GUI only,
    /// not the daemon), so the new tray can start. Failure is fatal only if
    /// `required` (updates).
    QuitTray {
        required: bool,
    },
    /// Start a program we just installed, detached (own process group, no
    /// stdio), and don't wait for it. Failure is not fatal.
    Spawn {
        exe: PathBuf,
        args: Vec<String>,
    },
}

impl fmt::Display for Step {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Step::Mkdir(p) => write!(f, "mkdir -p {}", p.display()),
            Step::CopyExe { from, to } => {
                write!(f, "copy {} -> {}", from.display(), to.display())
            }
            Step::Write { path, contents } => {
                write!(f, "write {} ({} bytes)", path.display(), contents.len())
            }
            Step::Remove(p) => write!(f, "remove {}", p.display()),
            Step::RemoveDir(p) => write!(f, "remove dir {} (recursive)", p.display()),
            Step::QuitTray { .. } => f.write_str("ask a running jankykvm-gui to quit (GUI only)"),
            Step::Spawn { exe, args } => {
                write!(f, "start {}", exe.display())?;
                for a in args {
                    write!(f, " {a}")?;
                }
                f.write_str("   (detached)")
            }
            Step::Run {
                exe,
                args,
                may_fail,
            } => {
                write!(f, "run {}", exe.display())?;
                for a in args {
                    write!(f, " {a}")?;
                }
                if *may_fail {
                    f.write_str("   (failure ignored)")?;
                }
                Ok(())
            }
        }
    }
}

pub const UNIT: &str = "jankykvm.service";
pub const DESKTOP: &str = "jankykvm-gui.desktop";
/// App-menu launcher. Its basename must equal the GUI's Wayland app_id
/// (`slint::set_xdg_app_id("jankykvm")`) so the shell matches the window to it.
pub const LAUNCHER: &str = "jankykvm.desktop";
pub const ICON_FILE: &str = "jankykvm.svg";
/// The same SVG the window and tray use, embedded so a release tarball needs
/// no extra files.
pub const ICON_SVG: &[u8] = include_bytes!("../../gui/ui/icon.svg");
pub const MAC_DAEMON: &str = "jankykvm.daemon";
pub const MAC_GUI: &str = "jankykvm.gui";
pub const WIN_DAEMON: &str = "jankykvm-daemon";
pub const WIN_GUI: &str = "jankykvm-gui";

fn exe_name(os: Os, base: &str) -> String {
    if os == Os::Windows {
        format!("{base}.exe")
    } else {
        base.to_owned()
    }
}

/// Paths in unit/desktop files get no escaping: anything outside this set is
/// refused instead (systemd and the desktop-entry spec both give meaning to
/// `%`, `$`, `\`, quotes…). Spaces are allowed and the value is quoted.
/// Windows paths may also have `\`, `:` and `()` (`Program Files (x86)`).
fn plain_path(os: Os, p: &Path) -> Result<String, String> {
    let s = p
        .to_str()
        .ok_or_else(|| format!("{}: not valid UTF-8", p.display()))?;
    let win_abs = os == Os::Windows
        && s.as_bytes().get(1..3) == Some(b":\\")
        && s.as_bytes()[0].is_ascii_alphabetic();
    if !(win_abs || (os != Os::Windows && s.starts_with('/'))) {
        return Err(format!("{s}: not an absolute path"));
    }
    let extra = if os == Os::Windows { ":\\()" } else { "" };
    if let Some(c) = s
        .chars()
        .find(|c| !(c.is_ascii_alphanumeric() || " /._-+@".contains(*c) || extra.contains(*c)))
    {
        return Err(format!(
            "{s}: contains {c:?}; install into a path without special characters"
        ));
    }
    Ok(s.to_owned())
}

/// `"a b"` when needed (systemd ExecStart and desktop Exec quote alike).
fn quoted(s: &str) -> String {
    if s.contains(' ') {
        format!("\"{s}\"")
    } else {
        s.to_owned()
    }
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

fn config_args(env: &Env) -> Result<Vec<String>, String> {
    match &env.config {
        Some(c) => Ok(vec!["--config".into(), plain_path(env.os, c)?]),
        None => Ok(vec![]),
    }
}

// ---------------------------------------------------------------- Linux ---

pub fn systemd_unit(exe: &Path, config: &[String]) -> Result<String, String> {
    let mut cmd = quoted(&plain_path(Os::Linux, exe)?);
    cmd += " run";
    for a in config {
        cmd += " ";
        cmd += &quoted(a);
    }
    Ok(format!(
        "# Installed by `jankykvm service install`; removed by `jankykvm service uninstall`.
[Unit]
Description=jankyKVM: USB-triggered display switcher
# Needs the graphical session (Mutter D-Bus); stops with it at logout.
After=graphical-session.target
PartOf=graphical-session.target
# A crash loop gives up after 3 tries in 2 minutes instead of spinning.
StartLimitIntervalSec=120
StartLimitBurst=3

[Service]
Type=simple
ExecStart={cmd}
Restart=on-failure
RestartSec=5

[Install]
WantedBy=graphical-session.target
"
    ))
}

fn gui_cmd(gui: &Path, config: &[String]) -> Result<String, String> {
    let mut cmd = quoted(&plain_path(Os::Linux, gui)?);
    for a in config {
        cmd += " ";
        cmd += &quoted(a);
    }
    Ok(cmd)
}

/// XDG autostart entry: the tray icon at login, window hidden.
pub fn desktop_entry(gui: &Path, config: &[String], icon: &Path) -> Result<String, String> {
    let cmd = gui_cmd(gui, config)? + " --hidden";
    let icon = plain_path(Os::Linux, icon)?;
    Ok(format!(
        "[Desktop Entry]
Type=Application
Name=jankyKVM tray
Comment=jankyKVM settings and tray icon (installed by jankykvm service install)
Exec={cmd}
Icon={icon}
Terminal=false
X-GNOME-Autostart-enabled=true
"
    ))
}

/// App-menu launcher: opens the settings window (or raises the running one;
/// the GUI is single-instance). `Icon=` is the absolute path of the
/// installed SVG, so no icon-theme cache is involved.
pub fn launcher_entry(gui: &Path, config: &[String], icon: &Path) -> Result<String, String> {
    let cmd = gui_cmd(gui, config)?;
    let icon = plain_path(Os::Linux, icon)?;
    Ok(format!(
        "[Desktop Entry]
Type=Application
Name=jankyKVM
GenericName=Display switcher
Comment=Switch display layouts when a USB device is plugged in or out
Exec={cmd}
Icon={icon}
Terminal=false
Categories=Settings;HardwareSettings;
Keywords=kvm;display;monitor;usb;switch;
StartupNotify=true
"
    ))
}

// ---------------------------------------------------------------- macOS ---

pub fn launch_agent(label: &str, args: &[String], keep_alive: bool, log: Option<&Path>) -> String {
    let mut s = String::from(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
"#,
    );
    s += &format!("  <key>Label</key><string>{}</string>\n", xml_escape(label));
    s += "  <key>ProgramArguments</key>\n  <array>\n";
    for a in args {
        s += &format!("    <string>{}</string>\n", xml_escape(a));
    }
    s += "  </array>\n";
    s += "  <key>RunAtLoad</key><true/>\n";
    if keep_alive {
        // Restart only after a crash/error exit, at most every 10 s.
        s += "  <key>KeepAlive</key><dict><key>SuccessfulExit</key><false/></dict>\n";
        s += "  <key>ThrottleInterval</key><integer>10</integer>\n";
    }
    // Only in a logged-in GUI session (display changes need one).
    s += "  <key>LimitLoadToSessionType</key><string>Aqua</string>\n";
    s += "  <key>ProcessType</key><string>Interactive</string>\n";
    if let Some(l) = log {
        let l = xml_escape(&l.display().to_string());
        s += &format!("  <key>StandardErrorPath</key><string>{l}</string>\n");
        s += &format!("  <key>StandardOutPath</key><string>{l}</string>\n");
    }
    s += "</dict>\n</plist>\n";
    s
}

// -------------------------------------------------------------- Windows ---

/// Task Scheduler 1.2 XML: at logon of this user, as this user (interactive
/// token, least privilege), no time limit, not stopped on battery, one
/// instance. Daemon: restarted 3× on failure.
pub fn task_xml(sid: &str, command: &str, args: &str, restart: bool, what: &str) -> String {
    let restart = if restart {
        "    <RestartOnFailure><Interval>PT1M</Interval><Count>3</Count></RestartOnFailure>\n"
    } else {
        ""
    };
    format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo>
    <Description>{what} (installed by jankykvm service install)</Description>
  </RegistrationInfo>
  <Triggers>
    <LogonTrigger>
      <Enabled>true</Enabled>
      <UserId>{sid}</UserId>
    </LogonTrigger>
  </Triggers>
  <Principals>
    <Principal id="Author">
      <UserId>{sid}</UserId>
      <LogonType>InteractiveToken</LogonType>
      <RunLevel>LeastPrivilege</RunLevel>
    </Principal>
  </Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
{restart}    <IdleSettings>
      <StopOnIdleEnd>false</StopOnIdleEnd>
      <RestartOnIdle>false</RestartOnIdle>
    </IdleSettings>
    <AllowStartOnDemand>true</AllowStartOnDemand>
    <Enabled>true</Enabled>
    <Priority>7</Priority>
  </Settings>
  <Actions Context="Author">
    <Exec>
      <Command>{}</Command>
      <Arguments>{}</Arguments>
    </Exec>
  </Actions>
</Task>
"#,
        xml_escape(command),
        xml_escape(args),
        sid = xml_escape(sid),
        what = xml_escape(what),
    )
}

/// `schtasks /XML` wants UTF-16 (LE, with BOM) to match the declaration.
pub fn utf16le_bom(s: &str) -> Vec<u8> {
    let mut v = vec![0xff, 0xfe];
    for u in s.encode_utf16() {
        v.extend_from_slice(&u.to_le_bytes());
    }
    v
}

fn win_args(config: &[String], extra: &[&str]) -> String {
    let mut v: Vec<String> = extra.iter().map(|s| (*s).to_owned()).collect();
    v.extend(config.iter().map(|a| quoted(a)));
    v.join(" ")
}

// ------------------------------------------------------------- planning ---

fn tool(env: &Env, name: &str) -> Result<PathBuf, String> {
    Ok(match (env.os, name) {
        (Os::Linux, "systemctl") => PathBuf::from("/usr/bin/systemctl"),
        (Os::Mac, "launchctl") => PathBuf::from("/bin/launchctl"),
        (Os::Windows, "schtasks") => env
            .system_root
            .as_ref()
            .ok_or("SystemRoot is not set")?
            .join("System32")
            .join("schtasks.exe"),
        _ => return Err(format!("no {name} on this OS")),
    })
}

fn linux_icon_dir(env: &Env) -> PathBuf {
    env.data_home
        .join("icons")
        .join("hicolor")
        .join("scalable")
        .join("apps")
}

fn run(exe: &Path, args: &[&str], may_fail: bool) -> Step {
    Step::Run {
        exe: exe.to_path_buf(),
        args: args.iter().map(|s| (*s).to_owned()).collect(),
        may_fail,
    }
}

fn copy(env: &Env, from: &Path, base: &str) -> (Step, PathBuf) {
    let to = env.bin_dir.join(exe_name(env.os, base));
    (
        Step::CopyExe {
            from: from.to_path_buf(),
            to: to.clone(),
        },
        to,
    )
}

/// Steps for `service install`. `gui`: also autostart the tray icon.
/// `from_update`: we may be a child of the running tray, so never kill it
/// through the task scheduler (that can take us down with it, halfway); it
/// quits when asked, or the update stops there.
pub fn plan_install(env: &Env, gui: bool, from_update: bool) -> Result<Vec<Step>, String> {
    let cfg = config_args(env)?;
    let gui_src = if gui {
        Some(env.gui.clone().ok_or(
            "jankykvm-gui isn't built next to this binary (cargo build --release builds it); or use --no-gui",
        )?)
    } else {
        None
    };
    let mut steps = vec![Step::Mkdir(env.bin_dir.clone())];
    if gui {
        // An older tray would otherwise keep running (single instance).
        steps.push(Step::QuitTray {
            required: from_update,
        });
    }
    match env.os {
        Os::Linux => {
            let sc = tool(env, "systemctl")?;
            let (s, exe) = copy(env, &env.exe, "jankykvm");
            steps.push(s);
            let unit_dir = env.config_home.join("systemd").join("user");
            steps.push(Step::Mkdir(unit_dir.clone()));
            steps.push(Step::Write {
                path: unit_dir.join(UNIT),
                contents: systemd_unit(&exe, &cfg)?.into_bytes(),
            });
            if let Some(g) = &gui_src {
                let (s, gexe) = copy(env, g, "jankykvm-gui");
                steps.push(s);
                let icon_dir = linux_icon_dir(env);
                let icon = icon_dir.join(ICON_FILE);
                steps.push(Step::Mkdir(icon_dir));
                steps.push(Step::Write {
                    path: icon.clone(),
                    contents: ICON_SVG.to_vec(),
                });
                let apps = env.data_home.join("applications");
                steps.push(Step::Mkdir(apps.clone()));
                steps.push(Step::Write {
                    path: apps.join(LAUNCHER),
                    contents: launcher_entry(&gexe, &cfg, &icon)?.into_bytes(),
                });
                let dir = env.config_home.join("autostart");
                steps.push(Step::Mkdir(dir.clone()));
                steps.push(Step::Write {
                    path: dir.join(DESKTOP),
                    contents: desktop_entry(&gexe, &cfg, &icon)?.into_bytes(),
                });
            }
            // Spec: daemon-reload + restart, so a new binary/unit is picked
            // up even when the service was already running.
            steps.push(run(&sc, &["--user", "daemon-reload"], false));
            steps.push(run(&sc, &["--user", "enable", UNIT], false));
            steps.push(run(&sc, &["--user", "restart", UNIT], false));
            // Start the tray now instead of at next login (Windows /Run and
            // macOS bootstrap already do).
            if gui_src.is_some() {
                let gexe = env.bin_dir.join(exe_name(env.os, "jankykvm-gui"));
                let mut args = cfg.clone();
                args.push("--hidden".into());
                steps.push(Step::Spawn { exe: gexe, args });
            }
        }
        Os::Mac => {
            let lc = tool(env, "launchctl")?;
            let uid = env.uid.ok_or("unknown uid")?;
            let domain = format!("gui/{uid}");
            let agents = env.home.join("Library").join("LaunchAgents");
            let logs = env.home.join("Library").join("Logs").join("jankykvm");
            // Stop what's running before replacing it.
            steps.push(run(
                &lc,
                &["bootout", &format!("{domain}/{MAC_DAEMON}")],
                true,
            ));
            if gui {
                steps.push(run(&lc, &["bootout", &format!("{domain}/{MAC_GUI}")], true));
            }
            let (s, exe) = copy(env, &env.exe, "jankykvm");
            steps.push(s);
            steps.push(Step::Mkdir(agents.clone()));
            steps.push(Step::Mkdir(logs.clone()));
            let mut args = vec![plain_path(env.os, &exe)?, "run".into()];
            args.extend(cfg.iter().cloned());
            let plist = agents.join(format!("{MAC_DAEMON}.plist"));
            steps.push(Step::Write {
                path: plist.clone(),
                contents: launch_agent(MAC_DAEMON, &args, true, Some(&logs.join("daemon.log")))
                    .into_bytes(),
            });
            let mut boot = vec![run(
                &lc,
                &["bootstrap", &domain, &plist.display().to_string()],
                false,
            )];
            if let Some(g) = &gui_src {
                let (s, gexe) = copy(env, g, "jankykvm-gui");
                steps.push(s);
                let mut args = vec![plain_path(env.os, &gexe)?];
                args.extend(cfg.iter().cloned());
                args.push("--hidden".into());
                let plist = agents.join(format!("{MAC_GUI}.plist"));
                steps.push(Step::Write {
                    path: plist.clone(),
                    contents: launch_agent(MAC_GUI, &args, false, Some(&logs.join("gui.log")))
                        .into_bytes(),
                });
                boot.push(run(
                    &lc,
                    &["bootstrap", &domain, &plist.display().to_string()],
                    false,
                ));
            }
            steps.extend(boot);
        }
        Os::Windows => {
            let st = tool(env, "schtasks")?;
            let sid = env.sid.as_deref().ok_or("unknown user SID")?;
            let state = env.state_dir.as_ref().ok_or("no state dir")?;
            let daemon = env.daemon.as_ref().ok_or(
                "jankykvmd.exe isn't built next to this binary (cargo build --release builds it)",
            )?;
            steps.push(run(&st, &["/End", "/TN", WIN_DAEMON], true));
            if gui && !from_update {
                steps.push(run(&st, &["/End", "/TN", WIN_GUI], true));
            }
            let (s, _) = copy(env, &env.exe, "jankykvm");
            steps.push(s);
            let (s, dexe) = copy(env, daemon, "jankykvmd");
            steps.push(s);
            steps.push(Step::Mkdir(state.clone()));
            let mut tasks = vec![(
                WIN_DAEMON,
                task_xml(
                    sid,
                    &plain_path(env.os, &dexe)?,
                    &win_args(&cfg, &[]),
                    true,
                    "jankyKVM daemon",
                ),
            )];
            if let Some(g) = &gui_src {
                let (s, gexe) = copy(env, g, "jankykvm-gui");
                steps.push(s);
                tasks.push((
                    WIN_GUI,
                    task_xml(
                        sid,
                        &plain_path(env.os, &gexe)?,
                        &win_args(&cfg, &["--hidden"]),
                        false,
                        "jankyKVM tray icon",
                    ),
                ));
            }
            for (name, xml) in tasks {
                let file = state.join(format!("{name}.xml"));
                steps.push(Step::Write {
                    path: file.clone(),
                    contents: utf16le_bom(&xml),
                });
                steps.push(run(
                    &st,
                    &[
                        "/Create",
                        "/TN",
                        name,
                        "/XML",
                        &file.display().to_string(),
                        "/F",
                    ],
                    false,
                ));
                steps.push(Step::Remove(file));
                steps.push(run(&st, &["/Run", "/TN", name], false));
            }
        }
    }
    Ok(steps)
}

/// After a failed update: start whatever is installed now (old or new), so a
/// failure doesn't leave the PC without a daemon or tray until next login.
/// All of these do nothing if it's already running.
fn plan_recover(env: &Env, gui: bool) -> Result<Vec<Step>, String> {
    let mut steps = vec![];
    match env.os {
        Os::Linux => {
            let sc = tool(env, "systemctl")?;
            steps.push(run(&sc, &["--user", "start", UNIT], true));
            if gui {
                let mut args = config_args(env)?;
                args.push("--hidden".into());
                steps.push(Step::Spawn {
                    exe: env.bin_dir.join("jankykvm-gui"),
                    args,
                });
            }
        }
        Os::Mac => {
            let lc = tool(env, "launchctl")?;
            let domain = format!("gui/{}", env.uid.ok_or("unknown uid")?);
            let agents = env.home.join("Library").join("LaunchAgents");
            for label in [MAC_DAEMON].into_iter().chain(gui.then_some(MAC_GUI)) {
                let plist = agents.join(format!("{label}.plist")).display().to_string();
                steps.push(run(&lc, &["bootstrap", &domain, &plist], true));
            }
        }
        Os::Windows => {
            let st = tool(env, "schtasks")?;
            for name in [WIN_DAEMON].into_iter().chain(gui.then_some(WIN_GUI)) {
                steps.push(run(&st, &["/Run", "/TN", name], true));
            }
        }
    }
    Ok(steps)
}

/// Steps for `service uninstall`. `purge`: also delete config and state.
pub fn plan_uninstall(env: &Env, purge: bool) -> Result<Vec<Step>, String> {
    let mut steps = vec![Step::QuitTray { required: false }];
    let bins: &[&str] = match env.os {
        Os::Windows => &["jankykvm", "jankykvmd", "jankykvm-gui"],
        _ => &["jankykvm", "jankykvm-gui"],
    };
    match env.os {
        Os::Linux => {
            let sc = tool(env, "systemctl")?;
            steps.push(run(&sc, &["--user", "disable", "--now", UNIT], true));
            steps.push(Step::Remove(
                env.config_home.join("systemd").join("user").join(UNIT),
            ));
            steps.push(run(&sc, &["--user", "daemon-reload"], false));
            steps.push(run(&sc, &["--user", "reset-failed", UNIT], true));
            steps.push(Step::Remove(
                env.config_home.join("autostart").join(DESKTOP),
            ));
            steps.push(Step::Remove(
                env.data_home.join("applications").join(LAUNCHER),
            ));
            steps.push(Step::Remove(linux_icon_dir(env).join(ICON_FILE)));
        }
        Os::Mac => {
            let lc = tool(env, "launchctl")?;
            let uid = env.uid.ok_or("unknown uid")?;
            let agents = env.home.join("Library").join("LaunchAgents");
            for l in [MAC_DAEMON, MAC_GUI] {
                steps.push(run(&lc, &["bootout", &format!("gui/{uid}/{l}")], true));
                steps.push(Step::Remove(agents.join(format!("{l}.plist"))));
            }
            if purge {
                steps.push(Step::RemoveDir(
                    env.home.join("Library").join("Logs").join("jankykvm"),
                ));
            }
        }
        Os::Windows => {
            let st = tool(env, "schtasks")?;
            for t in [WIN_DAEMON, WIN_GUI] {
                steps.push(run(&st, &["/End", "/TN", t], true));
                steps.push(run(&st, &["/Delete", "/TN", t, "/F"], true));
            }
        }
    }
    for b in bins {
        steps.push(Step::Remove(env.bin_dir.join(exe_name(env.os, b))));
    }
    if env.os == Os::Windows {
        steps.push(Step::RemoveDir(env.bin_dir.clone()));
    }
    if purge {
        if let Some(d) = &env.config_dir {
            steps.push(Step::RemoveDir(d.clone()));
        }
        if let Some(d) = &env.state_dir
            && Some(d) != env.config_dir.as_ref()
        {
            steps.push(Step::RemoveDir(d.clone()));
        }
    }
    Ok(steps)
}

// ------------------------------------------------------------ execution ---

impl Env {
    pub fn discover(config: Option<PathBuf>) -> Result<Self, String> {
        let os = if cfg!(target_os = "macos") {
            Os::Mac
        } else if cfg!(windows) {
            Os::Windows
        } else if cfg!(target_os = "linux") {
            Os::Linux
        } else {
            return Err("service install isn't supported on this OS".into());
        };
        let base = directories::BaseDirs::new().ok_or("can't find the home directory")?;
        let home = base.home_dir().to_path_buf();
        let exe = std::env::current_exe()
            .and_then(std::fs::canonicalize)
            .map_err(|e| format!("locating this binary: {e}"))?;
        let dir = exe
            .parent()
            .ok_or("binary has no parent dir")?
            .to_path_buf();
        let sibling = |b: &str| Some(dir.join(exe_name(os, b))).filter(|p| p.is_file());
        let bin_dir = match os {
            Os::Linux => base
                .executable_dir()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| home.join(".local").join("bin")),
            Os::Mac => base.data_dir().join("jankykvm").join("bin"),
            Os::Windows => base.data_local_dir().join("Programs").join("jankykvm"),
        };
        let config = match config {
            Some(c) => Some(std::path::absolute(&c).map_err(|e| format!("{}: {e}", c.display()))?),
            None => None,
        };
        #[cfg(unix)]
        let uid = {
            use std::os::unix::fs::MetadataExt;
            std::fs::metadata(&home).ok().map(|m| m.uid())
        };
        #[cfg(not(unix))]
        let uid = None;
        #[cfg(windows)]
        let sid = Some(jankykvm_daemon::user_sid()?);
        #[cfg(not(windows))]
        let sid = None;
        Ok(Env {
            os,
            config_home: base.config_dir().to_path_buf(),
            data_home: base.data_dir().to_path_buf(),
            bin_dir,
            gui: sibling("jankykvm-gui"),
            daemon: sibling("jankykvmd"),
            config,
            config_dir: jankykvm_core::config::default_path()
                .and_then(|p| p.parent().map(Path::to_path_buf)),
            state_dir: jankykvm_core::config::state_dir(),
            uid,
            sid,
            system_root: std::env::var_os("SystemRoot").map(PathBuf::from),
            exe,
            home,
        })
    }
}

/// The install dir must be ours and nobody else may be able to write into
/// it. Unix: refuse if it's owned by someone else, or if it's group/other-
/// writable *and reachable*: a group-writable dir (Ubuntu's umask 002 makes
/// `~/.local/bin` 0775 with a private group) is still safe when an ancestor
/// we own has no group/other search bit (e.g. `~/.local` at 0700), since
/// nobody else can get to it.
fn check_bin_dir(p: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let Ok(m) = std::fs::metadata(p) else {
            return Ok(()); // created by us, 0755 via umask at worst
        };
        let Ok(me) = std::fs::metadata(std::env::var_os("HOME").unwrap_or_default()) else {
            return Err("can't stat $HOME".into());
        };
        if m.uid() != me.uid() {
            return Err(format!(
                "{} is owned by uid {}, not us; refusing to install there",
                p.display(),
                m.uid()
            ));
        }
        if m.mode() & 0o022 != 0 {
            let fenced = p.ancestors().skip(1).any(|a| {
                std::fs::metadata(a).is_ok_and(|am| am.uid() == me.uid() && am.mode() & 0o011 == 0)
            });
            if !fenced {
                return Err(format!(
                    "{} is writable by group/others and reachable by them; refusing to install a service binary there (chmod go-w it)",
                    p.display()
                ));
            }
        }
    }
    #[cfg(not(unix))]
    let _ = p;
    Ok(())
}

fn copy_exe(from: &Path, to: &Path) -> Result<(), String> {
    let same = std::fs::canonicalize(to)
        .ok()
        .is_some_and(|t| std::fs::canonicalize(from).ok() == Some(t));
    if same {
        return Ok(()); // already running the installed copy
    }
    let tmp = to.with_extension("jankykvm-new");
    std::fs::copy(from, &tmp).map_err(|e| format!("copy to {}: {e}", tmp.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755))
            .map_err(|e| format!("{}: {e}", tmp.display()))?;
    }
    // Windows can't replace a running .exe, but can rename it out of the way.
    if cfg!(windows) && to.exists() {
        let old = to.with_extension("old");
        let _ = std::fs::remove_file(&old);
        std::fs::rename(to, &old).map_err(|e| format!("{}: {e}", to.display()))?;
    }
    std::fs::rename(&tmp, to).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("{}: {e}", to.display())
    })
}

fn remove_dir_guarded(p: &Path) -> Result<(), String> {
    // Only our own dirs: `…/jankykvm` or `…/jankykvm/<sub>` (Windows
    // `%APPDATA%\\jankykvm\\config`, `%LOCALAPPDATA%\\jankykvm\\data`).
    let is = |q: Option<&Path>| q.and_then(Path::file_name).is_some_and(|n| n == "jankykvm");
    let named = is(Some(p)) || is(p.parent());
    if !named {
        return Err(format!(
            "{}: not a jankykvm directory; not removing",
            p.display()
        ));
    }
    match std::fs::symlink_metadata(p) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("{}: {e}", p.display())),
        Ok(m) if !m.is_dir() => Err(format!("{}: not a directory; not removing", p.display())),
        Ok(_) => std::fs::remove_dir_all(p).map_err(|e| format!("{}: {e}", p.display())),
    }
}

/// Start `exe` without waiting: own process group (a Ctrl+C in this terminal
/// doesn't reach it), stdio to /dev/null. It outlives us (re-parented when
/// we exit).
fn spawn_detached(exe: &Path, args: &[String]) -> Result<(), String> {
    let mut c = std::process::Command::new(exe);
    c.args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        c.process_group(0);
    }
    c.spawn()
        .map(drop)
        .map_err(|e| format!("{}: {e}", exe.display()))
}

fn execute(step: &Step) -> Result<(), String> {
    match step {
        Step::Mkdir(p) => std::fs::create_dir_all(p).map_err(|e| format!("{}: {e}", p.display())),
        Step::QuitTray { .. } => jankykvm_daemon::ipc::gui_instance::ask_quit().map(|_| ()),
        Step::Spawn { exe, args } => spawn_detached(exe, args),
        Step::CopyExe { from, to } => copy_exe(from, to),
        Step::Write { path, contents } => jankykvm_core::config::write_atomic(path, contents)
            .map_err(|e| format!("{}: {e}", path.display())),
        Step::Remove(p) => match std::fs::remove_file(p) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                Err(format!("{}: {e}", p.display()))
            }
            _ => Ok(()),
        },
        Step::RemoveDir(p) => remove_dir_guarded(p),
        Step::Run { exe, args, .. } => {
            jankykvm_update::check_tool(exe)?;
            let out = std::process::Command::new(exe)
                .args(args)
                .stdin(std::process::Stdio::null())
                .output()
                .map_err(|e| format!("{}: {e}", exe.display()))?;
            if out.status.success() {
                Ok(())
            } else {
                let err = String::from_utf8_lossy(&out.stderr);
                let msg = jankykvm_core::usb::sanitize_for_terminal(err.trim(), 500);
                Err(format!("{step}: {} {msg}", out.status))
            }
        }
    }
}

fn perform(steps: &[Step], dry_run: bool, uninstall: bool) -> Res {
    for s in steps {
        if dry_run {
            println!("  {s}");
            // Show text files in full so the dry run is reviewable (Windows
            // task XML is UTF-16, so it's summarised only).
            if let Step::Write { contents, .. } = s
                && let Ok(t) = std::str::from_utf8(contents)
            {
                for l in t.lines() {
                    println!("      | {l}");
                }
            }
            continue;
        }
        println!("  {s}");
        match execute(s) {
            Ok(()) => {}
            Err(e) => {
                let may_fail = matches!(
                    s,
                    Step::Run { may_fail: true, .. }
                        | Step::QuitTray { required: false }
                        | Step::Spawn { .. }
                );
                // Uninstall keeps going so one stuck file doesn't leave the
                // service half-removed; install stops at the first error.
                if may_fail || uninstall {
                    println!("    (ignored: {e})");
                } else {
                    return Err(e.into());
                }
            }
        }
    }
    Ok(())
}

/// Version of the installed copy (what autostart runs), by asking it.
/// `None`: not installed.
pub(crate) fn installed_version() -> Option<Result<jankykvm_update::Version, String>> {
    let env = Env::discover(None).ok()?;
    let exe = env.bin_dir.join(exe_name(env.os, "jankykvm"));
    if !exe.is_file() {
        return None;
    }
    if std::fs::canonicalize(&exe).is_ok_and(|p| p == env.exe) {
        return Some(Ok(jankykvm_update::current()));
    }
    let out = std::process::Command::new(&exe)
        .arg("--version")
        .stdin(std::process::Stdio::null())
        .output();
    Some(
        out.ok()
            .and_then(|o| {
                jankykvm_update::parse_version_output(&String::from_utf8_lossy(&o.stdout))
            })
            .ok_or_else(|| format!("unknown ({} didn't answer --version)", exe.display())),
    )
}

/// The config path the running daemon was started with, if it isn't the
/// default one: an update must not silently drop a `--config`.
fn running_custom_config() -> Option<PathBuf> {
    let v: serde_json::Value =
        serde_json::from_str(&jankykvm_daemon::ipc::request("stats").ok()?).ok()?;
    let p = PathBuf::from(v["config"].as_str()?);
    (p.is_absolute() && Some(&p) != jankykvm_core::config::default_path().as_ref()).then_some(p)
}

pub(crate) fn install(
    config: Option<PathBuf>,
    dry_run: bool,
    no_gui: bool,
    from_update: bool,
) -> Res {
    let config = config.or_else(|| from_update.then(running_custom_config).flatten());
    let env = Env::discover(config)?;
    check_bin_dir(&env.bin_dir)?;
    let mut gui = !no_gui;
    if from_update {
        let has = |b: &str| env.bin_dir.join(exe_name(env.os, b)).is_file();
        if !has("jankykvm") {
            return Err(format!(
                "jankyKVM isn't installed in {}, so there's nothing to update; run `jankykvm service install` first",
                env.bin_dir.display()
            )
            .into());
        }
        gui = has("jankykvm-gui"); // installed with --no-gui: keep it that way
    }
    if let Some(p) = env
        .config
        .clone()
        .or_else(jankykvm_core::config::default_path)
        && let Err(e) = jankykvm_core::config::Config::load(&p)
    {
        return Err(format!(
            "the daemon would fail to start: {e}\n(fix it first: `jankykvm config init` / `jankykvm config check`)"
        )
        .into());
    }
    if let Ok(line) = jankykvm_daemon::ipc::request("stats") {
        let pid = serde_json::from_str::<serde_json::Value>(&line)
            .ok()
            .map(|v| v["pid"].to_string())
            .unwrap_or_else(|| "?".into());
        println!(
            "note: a daemon is already running (pid {pid}). If it's a `jankykvm run` in a terminal, stop it (Ctrl+C) so the service can take over; the service restart replaces a service-run one."
        );
    }
    let steps = plan_install(&env, gui, from_update)?;
    println!(
        "{} the per-user service:",
        if dry_run {
            "Would install"
        } else {
            "Installing"
        }
    );
    if let Err(e) = perform(&steps, dry_run, false) {
        if from_update && !dry_run {
            println!("update failed; starting what's installed again:");
            let _ = perform(&plan_recover(&env, gui)?, false, true);
        }
        return Err(e);
    }
    if dry_run {
        println!("(dry run: nothing changed)");
    } else {
        println!(
            "done. `jankykvm stats` should answer within a few seconds; `jankykvm doctor` checks everything."
        );
    }
    Ok(())
}

pub(crate) fn uninstall(dry_run: bool, purge: bool) -> Res {
    let env = Env::discover(None)?;
    let steps = plan_uninstall(&env, purge)?;
    println!(
        "{} the per-user service{}:",
        if dry_run { "Would remove" } else { "Removing" },
        if purge { " + config and state" } else { "" }
    );
    perform(&steps, dry_run, true)?;
    if dry_run {
        println!("(dry run: nothing changed)");
    } else if !purge {
        println!(
            "done. Config and state were kept ({}); `--purge` removes them too. A tray icon that's still running goes away at next login (or Quit it).",
            env.config_dir
                .as_ref()
                .map_or("?".into(), |p| p.display().to_string())
        );
    }
    Ok(())
}

/// Installed artifacts for `doctor`: (what, path, present?).
pub(crate) fn artifacts() -> Vec<(&'static str, PathBuf, bool)> {
    let Ok(env) = Env::discover(None) else {
        return vec![];
    };
    let mut v = vec![(
        "jankykvm binary",
        env.bin_dir.join(exe_name(env.os, "jankykvm")),
    )];
    match env.os {
        Os::Linux => {
            v.push((
                "systemd unit",
                env.config_home.join("systemd").join("user").join(UNIT),
            ));
            v.push((
                "tray autostart",
                env.config_home.join("autostart").join(DESKTOP),
            ));
            v.push((
                "app-menu launcher",
                env.data_home.join("applications").join(LAUNCHER),
            ));
        }
        Os::Mac => {
            let a = env.home.join("Library").join("LaunchAgents");
            v.push(("daemon LaunchAgent", a.join(format!("{MAC_DAEMON}.plist"))));
            v.push(("tray LaunchAgent", a.join(format!("{MAC_GUI}.plist"))));
        }
        Os::Windows => {
            v.push(("jankykvmd.exe", env.bin_dir.join("jankykvmd.exe")));
        }
    }
    v.into_iter()
        .map(|(w, p)| {
            let e = p.exists();
            (w, p, e)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(os: Os) -> Env {
        let (home, bin) = match os {
            Os::Linux => ("/home/u", "/home/u/.local/bin"),
            Os::Mac => (
                "/Users/u",
                "/Users/u/Library/Application Support/jankykvm/bin",
            ),
            Os::Windows => (
                "C:\\Users\\u",
                "C:\\Users\\u\\AppData\\Local\\Programs\\jankykvm",
            ),
        };
        Env {
            os,
            home: home.into(),
            config_home: format!("{home}/.config").into(),
            data_home: format!("{home}/.local/share").into(),
            bin_dir: bin.into(),
            exe: "/src/jankykvm/target/release/jankykvm".into(),
            gui: Some("/src/jankykvm/target/release/jankykvm-gui".into()),
            daemon: Some("/src/jankykvm/target/release/jankykvmd".into()),
            config: None,
            config_dir: Some(format!("{home}/.config/jankykvm").into()),
            state_dir: Some(format!("{home}/.local/state/jankykvm").into()),
            uid: Some(501),
            sid: Some("S-1-5-21-1-2-3-1001".into()),
            system_root: Some("C:\\Windows".into()),
        }
    }

    fn runs(steps: &[Step]) -> Vec<String> {
        steps
            .iter()
            .filter_map(|s| match s {
                Step::Run { args, .. } => Some(args.join(" ")),
                _ => None,
            })
            .collect()
    }

    fn written<'a>(steps: &'a [Step], name: &str) -> &'a str {
        steps
            .iter()
            .find_map(|s| match s {
                Step::Write { path, contents } if path.ends_with(name) => {
                    std::str::from_utf8(contents).ok()
                }
                _ => None,
            })
            .unwrap_or_else(|| panic!("{name} not written"))
    }

    #[test]
    #[cfg_attr(
        windows,
        ignore = "simulates Linux/macOS paths; Path::join uses `\\` on a Windows host"
    )]
    fn linux_install_reloads_then_restarts() {
        let s = plan_install(&env(Os::Linux), true, false).unwrap();
        assert_eq!(
            runs(&s),
            [
                "--user daemon-reload",
                "--user enable jankykvm.service",
                "--user restart jankykvm.service"
            ]
        );
        let unit = written(&s, UNIT);
        assert!(
            unit.contains("ExecStart=/home/u/.local/bin/jankykvm run\n"),
            "{unit}"
        );
        assert!(unit.contains("WantedBy=graphical-session.target"));
        let de = written(&s, DESKTOP);
        assert!(
            de.contains("Exec=/home/u/.local/bin/jankykvm-gui --hidden\n"),
            "{de}"
        );
        let icon = "/home/u/.local/share/icons/hicolor/scalable/apps/jankykvm.svg";
        assert!(de.contains(&format!("Icon={icon}\n")), "{de}");
        // App-menu launcher: same binary, NOT hidden, same icon.
        let la = written(&s, LAUNCHER);
        assert!(
            la.contains("Exec=/home/u/.local/bin/jankykvm-gui\n"),
            "{la}"
        );
        assert!(la.contains(&format!("Icon={icon}\n")), "{la}");
        assert!(la.contains("Name=jankyKVM\n") && !la.contains("NoDisplay"));
        assert_eq!(written(&s, ICON_FILE).as_bytes(), ICON_SVG);
        // Old tray asked to quit first; new one started last, detached,
        // hidden, from the installed copy (after the service restart).
        assert_eq!(s[1], Step::QuitTray { required: false });
        assert_eq!(
            s.last(),
            Some(&Step::Spawn {
                exe: "/home/u/.local/bin/jankykvm-gui".into(),
                args: vec!["--hidden".into()],
            })
        );
        assert!(s.iter().any(
            |x| matches!(x, Step::Write { path, .. } if path == Path::new("/home/u/.local/share/applications/jankykvm.desktop"))
        ));
        // Unit file written after the binary it points at was copied.
        let copy_i = s
            .iter()
            .position(|x| matches!(x, Step::CopyExe { .. }))
            .unwrap();
        let unit_i = s
            .iter()
            .position(|x| matches!(x, Step::Write { path, .. } if path.ends_with(UNIT)))
            .unwrap();
        assert!(copy_i < unit_i);
    }

    #[test]
    #[cfg_attr(
        windows,
        ignore = "simulates Linux/macOS paths; Path::join uses `\\` on a Windows host"
    )]
    fn no_gui_skips_the_tray() {
        let s = plan_install(&env(Os::Linux), false, false).unwrap();
        assert!(
            !s.iter()
                .any(|x| matches!(x, Step::Write { path, .. } if path.ends_with(DESKTOP) || path.ends_with(LAUNCHER) || path.ends_with(ICON_FILE)))
        );
        assert!(
            !s.iter()
                .any(|x| matches!(x, Step::QuitTray { .. } | Step::Spawn { .. }))
        );
        let mut e = env(Os::Linux);
        e.gui = None;
        assert!(
            plan_install(&e, true, false)
                .unwrap_err()
                .contains("--no-gui")
        );
        assert!(plan_install(&e, false, false).is_ok());
    }

    #[test]
    #[cfg_attr(
        windows,
        ignore = "simulates Linux/macOS paths; Path::join uses `\\` on a Windows host"
    )]
    fn config_path_is_passed_through_and_quoted() {
        let mut e = env(Os::Linux);
        e.config = Some("/home/u/my cfg/jankykvm.toml".into());
        let s = plan_install(&e, true, false).unwrap();
        assert!(written(&s, UNIT).contains("run --config \"/home/u/my cfg/jankykvm.toml\"\n"));
        assert!(
            written(&s, DESKTOP).contains("--config \"/home/u/my cfg/jankykvm.toml\" --hidden")
        );
    }

    #[test]
    fn hostile_paths_are_refused_not_escaped() {
        for bad in [
            "/home/u/%h/x",
            "/home/u/$HOME/x",
            "/home/u/a\"b",
            "/home/u/a\nb",
            "rel/path",
        ] {
            let mut e = env(Os::Linux);
            e.config = Some(bad.into());
            assert!(plan_install(&e, false, false).is_err(), "{bad:?}");
        }
    }

    #[test]
    #[cfg_attr(
        windows,
        ignore = "simulates Linux/macOS paths; Path::join uses `\\` on a Windows host"
    )]
    fn mac_plists_and_bootstrap() {
        let s = plan_install(&env(Os::Mac), true, false).unwrap();
        let r = runs(&s);
        assert_eq!(r[0], "bootout gui/501/jankykvm.daemon");
        assert!(
            r.iter().any(
                |x| x.starts_with("bootstrap gui/501 ") && x.ends_with("jankykvm.daemon.plist")
            )
        );
        assert!(r.iter().any(|x| x.ends_with("jankykvm.gui.plist")));
        let p = written(&s, "jankykvm.daemon.plist");
        assert!(p.contains(
            "<string>/Users/u/Library/Application Support/jankykvm/bin/jankykvm</string>"
        ));
        assert!(p.contains("<key>KeepAlive</key><dict><key>SuccessfulExit</key><false/></dict>"));
        let g = written(&s, "jankykvm.gui.plist");
        assert!(g.contains("<string>--hidden</string>") && !g.contains("KeepAlive"));
    }

    #[test]
    fn xml_values_are_escaped() {
        let p = launch_agent("a&b", &["<x>".into()], false, None);
        assert!(p.contains("<string>a&amp;b</string>") && p.contains("<string>&lt;x&gt;</string>"));
    }

    #[test]
    fn windows_tasks() {
        let s = plan_install(&env(Os::Windows), true, false).unwrap();
        let r = runs(&s);
        assert!(
            r.iter()
                .any(|x| x.starts_with("/Create /TN jankykvm-daemon /XML "))
        );
        assert!(r.iter().any(|x| x == "/Run /TN jankykvm-gui"));
        let xml = s
            .iter()
            .find_map(|x| match x {
                Step::Write { path, contents } if path.ends_with("jankykvm-daemon.xml") => {
                    Some(contents.clone())
                }
                _ => None,
            })
            .unwrap();
        assert_eq!(&xml[..2], &[0xff, 0xfe], "UTF-16LE BOM");
        let text = String::from_utf16(
            &xml[2..]
                .chunks(2)
                .map(|c| u16::from_le_bytes([c[0], c[1]]))
                .collect::<Vec<_>>(),
        )
        .unwrap();
        assert!(text.contains("<UserId>S-1-5-21-1-2-3-1001</UserId>"));
        assert!(text.contains("<ExecutionTimeLimit>PT0S</ExecutionTimeLimit>"));
        assert!(text.contains("<LogonType>InteractiveToken</LogonType>"));
        assert!(text.contains("jankykvmd"));
        // The temp XML is removed after /Create.
        assert!(
            s.iter()
                .any(|x| matches!(x, Step::Remove(p) if p.ends_with("jankykvm-daemon.xml")))
        );
        let mut e = env(Os::Windows);
        e.daemon = None;
        assert!(
            plan_install(&e, false, false)
                .unwrap_err()
                .contains("jankykvmd")
        );
    }

    /// The updater can be a child of the tray task, so ending that task
    /// could kill the update halfway.
    #[test]
    fn windows_update_never_ends_the_tray_task() {
        let e = env(Os::Windows);
        let end = "/End /TN jankykvm-gui".to_owned();
        assert!(runs(&plan_install(&e, true, false).unwrap()).contains(&end));
        let s = plan_install(&e, true, true).unwrap();
        assert!(!runs(&s).contains(&end));
        assert!(runs(&s).contains(&"/End /TN jankykvm-daemon".to_owned()));
        let quit = s
            .iter()
            .position(|x| *x == Step::QuitTray { required: true })
            .unwrap();
        let copy = s
            .iter()
            .position(|x| matches!(x, Step::CopyExe { .. }))
            .unwrap();
        assert!(quit < copy, "nothing is replaced if the tray won't quit");
        assert_eq!(
            runs(&plan_recover(&e, true).unwrap()),
            ["/Run /TN jankykvm-daemon", "/Run /TN jankykvm-gui"]
        );
        assert_eq!(runs(&plan_recover(&e, false).unwrap()).len(), 1);
    }

    #[test]
    fn uninstall_removes_everything_install_adds() {
        // Linux/macOS plans are only simulated on a Unix host (Path::join
        // uses the host's separator); Windows plans work on every host.
        let oses: &[Os] = if cfg!(windows) {
            &[Os::Windows]
        } else {
            &[Os::Linux, Os::Mac, Os::Windows]
        };
        for &os in oses {
            let e = env(os);
            let ins = plan_install(&e, true, false).unwrap();
            let un = plan_uninstall(&e, false).unwrap();
            assert_eq!(un[0], Step::QuitTray { required: false }, "{os:?}");
            let removed: Vec<&PathBuf> = un
                .iter()
                .filter_map(|s| match s {
                    Step::Remove(p) | Step::RemoveDir(p) => Some(p),
                    _ => None,
                })
                .collect();
            for s in &ins {
                let p = match s {
                    Step::CopyExe { to, .. } => to,
                    Step::Write { path, .. } => path,
                    _ => continue,
                };
                let gone = removed.iter().any(|r| p == *r || p.starts_with(r))
                    // Windows task XML: removed right after /Create.
                    || ins.iter().any(|x| matches!(x, Step::Remove(r) if r == p));
                assert!(gone, "{os:?}: {} is never removed", p.display());
            }
            // Config is only touched with --purge.
            let cfg = e.config_dir.clone().unwrap();
            assert!(!removed.iter().any(|r| **r == cfg));
            let purge = plan_uninstall(&e, true).unwrap();
            assert!(purge.contains(&Step::RemoveDir(cfg)));
        }
    }

    #[test]
    fn purge_guard_refuses_foreign_dirs() {
        assert!(remove_dir_guarded(Path::new("/home/u")).is_err());
        assert!(remove_dir_guarded(Path::new("/home/jankykvmuser")).is_err());
        assert!(remove_dir_guarded(Path::new("/nonexistent-jankykvm-test/jankykvm")).is_ok());
    }
}
