# jankyKVM

A janky-but-works "KVM" for people who share one USB dongle between machines.
When a specific USB dongle (default: **Compx VXE NordicMouse 1K Dongle, `3554:f58a`**) is plugged into this computer, the external monitor is **extended**. Unplug it and the display falls back to **built-in only**. A tray / menu-bar toggle pauses the whole thing.

| Folder | OS | How it works | Status |
|---|---|---|---|
| [`linux/`](linux) | GNOME (Mutter D-Bus) **and** KDE Plasma (`kscreen-doctor`), Wayland | Python + PyGObject, `udevadm monitor`, auto-detected display backend, StatusNotifierItem tray icon, systemd user service | **tested** on Ubuntu / GNOME 50 and KDE Plasma 6 Wayland |
| [`windows/`](windows) | Windows 10/11 | PowerShell 5.1 + WinForms tray, `WM_DEVICECHANGE`, `DisplaySwitch.exe /extend` / `/internal`, Startup shortcut | **untested** |
| [`macos/`](macos) | macOS 12+ | single Swift file, IOKit USB notifications, private `CGSConfigureDisplayEnabled`, menu-bar item, LaunchAgent | **untested** |

No third-party dependencies on any OS, and no admin/root needed.

## Install

```bash
# Linux
./linux/install.sh

# macOS (needs Xcode Command Line Tools: xcode-select --install)
./macos/install.sh
```

```powershell
# Windows
powershell -ExecutionPolicy Bypass -File .\windows\install.ps1
```

Each install gives you a CLI with the same verbs: `status`, `toggle`, `enable`, `disable`, `apply` (Windows also has `extend` to force all monitors back on).

## Settings window

Every OS has a small GUI (tray / menu-bar icon -> **Settings…**, or `dongle-display gui` on Linux, `DongleDisplay.ps1 settings` on Windows) where you pick:

- **Trigger dongles** - tick one or more attached USB devices (hubs hidden). When ANY ticked device is plugged in (OR), the displays are extended.
- **Screen kept ON when all dongles are unplugged** - the other screen is switched off. Default: built-in.
- **Automatic switching enabled** - the master toggle.

Settings live in `config.json` (`~/.config/dongle-display/` on Linux, `%APPDATA%\DongleDisplay\` on Windows, `~/Library/Application Support/JankyKVM/` on macOS) and the running service applies them within a couple of seconds, no restart.

## Caveats

- **Manual display changes get overridden** while the toggle is ON (e.g. disabling the external by hand while the dongle is in). Toggle it OFF for manual control.
- **Linux** applies layouts as temporary (never rewrites `monitors.xml`) and pins external-right, primary, highest refresh at preferred resolution. Override in `~/.config/dongle-display/config.json`.
- **Windows** extends with `DisplaySwitch.exe /extend` (layout/refresh come from Windows' saved display memory), but isolates the "kept ON" monitor with the Win32 display API (`ChangeDisplaySettingsEx`): it makes that monitor the main display and detaches the others. Every connected monitor is listed individually, so this works on desktop PCs with no built-in panel.
- **Linux** monitor names differ per desktop (GNOME `HDMI-1`, KDE `HDMI-A-1`), so re-pick the kept monitor in Settings after switching desktops; an unknown name falls back to the built-in panel.
- Linux and macOS handle two monitors (built-in + one external); a third is ignored.
- **macOS** has no public "switch display off" API; this uses a private CoreGraphics call (as `displayplacer` does) that may break in a future macOS release. When unplugging it turns the kept screen on first and only then switches the others off, so it can't blank everything.
- Windows and macOS builds have not been run on real hardware yet. Expect first-run bugs and please file them.
