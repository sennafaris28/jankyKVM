# jankyKVM

USB-triggered display switcher ("poor man's KVM") for Linux, Windows and macOS.
Plug the dongle in and the displays switch to profile A. Unplug it and they switch to profile B.
This is the Rust rewrite; the original Python/PowerShell/Swift version lives on the `jankykvm-legacy` branch.

> **Status: build step 10 of 10 (all steps built).** Working now: `usb list|watch`, `display list`, `config path|init|check`,
> `display apply <profile>` (GNOME only) as dry-run, verify, or a real switch with a 30 s keep-or-revert prompt, and
> `jankykvm run`: the daemon that switches automatically on dongle plug/unplug, with the safety gates, plus `stats` / `reload`.
> Step 6: daemon self-metrics + watchdog, and the `jankykvm-soak` harness (results in `soak-results/`).
> Step 7: `jankykvm gui`, the settings window + tray icon (Linux).
> Step 8: **Windows** backend (CCD API), Windows daemon gates, named-pipe IPC and metrics. It's compile- and clippy-checked
> and the planner is unit-tested, but it's **untested on real Windows hardware** (test script: "Windows: test script").
> Step 9: **macOS** backend (CoreGraphics), macOS daemon gates, metrics and socket location. Compile- and clippy-checked
> for `aarch64-apple-darwin`, planner unit-tested, **untested on a real Mac** (test script: "macOS: test script").
> Step 10: `jankykvm service install|uninstall` (systemd user unit / LaunchAgent / Task Scheduler + tray autostart), `jankykvm doctor`, `jankykvm gui`.
> Linux install verified by dry-run + `systemd-analyze verify` only; **the real install is yours to run**. macOS/Windows installers are untested.

## Download

Prebuilt archives for Linux, Windows and macOS are on the [Releases](https://github.com/sennafaris28/jankyKVM/releases) page, with a `SHA256SUMS` file. They're built by `.github/workflows/release.yml` whenever a `v*` tag is pushed. Only the Linux build has been tested on real hardware; the macOS binaries are unsigned.

## Build

Everything is **one executable**, `jankykvm`: the command line, the daemon (`jankykvm run`) and the settings window + tray (`jankykvm gui`). The daemon and the window still run as separate processes, so a crash in the window can't stop switching. On Linux this means the whole program needs `libfontconfig1`, also with `--no-gui`.

```bash
cargo build --release
./target/release/jankykvm usb list
./target/release/jankykvm usb watch          # human-readable
./target/release/jankykvm usb watch --json   # JSON lines, e.g. | jq
./target/release/jankykvm display list       # table
./target/release/jankykvm display list --json

# config
./target/release/jankykvm config path                       # ~/.config/jankykvm/config.toml on Linux
./target/release/jankykvm config init --trigger 3554:f58a   # starter config from what's plugged in now
./target/release/jankykvm config check

# what would happen (changes nothing)
./target/release/jankykvm display apply on_connect --dry-run
./target/release/jankykvm display apply on_disconnect --dry-run --verify   # + Mutter validates it and the undo

# really switch (asks "keep?" and reverts after 30 s unless you type y + Enter)
./target/release/jankykvm display apply on_disconnect

# daemon: switch automatically when the trigger comes or goes (foreground; Ctrl+C stops it)
./target/release/jankykvm run
./target/release/jankykvm stats          # from another terminal
./target/release/jankykvm reload         # after editing the config
./target/release/jankykvm stop           # stop the daemon cleanly (finishes a switch in progress first)

# settings window + tray icon (separate process; closing the window keeps everything running,
# tray → "Quit jankyKVM" also stops the daemon)
./target/release/jankykvm                # or double-click it; same as `jankykvm gui`
./target/release/jankykvm gui --config /some/other/config.toml

# health check (read-only)
./target/release/jankykvm doctor

# start at login: daemon + tray icon (see "Install / autostart")
./target/release/jankykvm service install --dry-run   # print every file + command first
./target/release/jankykvm service install
./target/release/jankykvm service uninstall           # --purge also deletes config + state
```

Update an installed copy (see "Updating"):

```bash
jankykvm update --check   # only look
jankykvm update           # look, ask, then install
```

The binary needs no root and no udev rules: enumeration and hotplug only read device descriptors and never open the device.

## Layout (so far)

| Crate | Role |
|---|---|
| `crates/core` | Domain types, config (strict TOML, validation, atomic save), profile resolution (`resolve` → `Target`), EDID identity parsing (Mutter-compatible), serial masking, terminal sanitising. No USB/display OS calls. |
| `crates/usb` | `UsbWatcher` trait, `NusbWatcher` (real), `MockUsbWatcher` (tests/soak). |
| `crates/display` | `DisplayBackend` trait (`list`, `apply(target, DryRun/Verify/Real)`), runtime `detect()`, GNOME/Mutter backend + pure planner, Windows CCD backend (`windows/`, FFI) + pure planner (`winplan.rs`), macOS CoreGraphics backend (`macos/`, FFI) + pure planner (`macplan.rs`, reuses `winplan::layout`). |
| `crates/daemon` | `jankykvm run`: event loop, level-triggered pipeline + safety gates (pure, unit-tested), logind (Linux) / WTS + power notifications (Windows) / CGSession + IOKit power (macOS) lock/sleep, IPC socket or named pipe, single-instance lock, `apply.log`. |
| `crates/cli` | `jankykvm` binary (clap), incl. `doctor` and `service install/uninstall` (`service.rs`: pure per-OS planner + executor). This is the only executable; it runs `crates/gui` for `jankykvm gui`. |
| `crates/gui` | Library behind `jankykvm gui`: Slint settings window + tray. `.slint` files in `ui/`, logic in `src/`. |
| `crates/update` | `jankykvm update` and the GUI's update button: release list, download, minisign verification, unpacking. |
| `crates/soak` | `jankykvm-soak` binary: drives the real `Daemon::run` loop with synthetic USB events, samples RSS/FD/threads, fails on growth. |

`crates/display` has `MockDisplayBackend`, and `crates/usb` has `MockUsbWatcher` (with a blocking feed for paced soak events). 

## USB watching: why `nusb`

Checked against the `nusb` 0.2.9 source (`src/hotplug.rs`, `src/platform/*`), 16/12/2026.

| | Option A: `nusb` (chosen) | Option B: native per OS |
|---|---|---|
| Linux | Listens on the udev netlink multicast group. Needs `systemd-udevd` running, which is standard. No root needed. | `udev` crate, links libudev |
| Windows | CfgMgr notifications. `watch_devices` is documented for Windows. | `CM_Register_Notification` via `windows` crate |
| macOS | IOKit matching notifications | `IOServiceAddMatchingNotification` |
| Deps | Pure Rust, no libusb, no async runtime (driven with `futures_lite::stream::block_on`) | 3 separate FFI code paths to write and maintain |
| Caveats | On Windows, a composite device's interfaces may not be ready when `Connected` fires. That doesn't affect us because we never open the device. A device that connects and disconnects before enumeration finishes yields a `Disconnected` with no info. We drop it, since it has no VID:PID to match. | More code, more `unsafe` |

Polling is not used anywhere.

Watch/list race: the watch is created before the initial listing, as nusb's docs recommend. A device that shows up in both is reported once, because duplicates are suppressed.

## Displays

### Stable display keys

Config refers to monitors by key, never by index. The rules live in `core::display::assign_keys`:

1. If the EDID serial is meaningful, the key is `edid:<vendor>:<model>:<serial>`, e.g. `edid:AUS:XG27AQDMG:FAKE00SERIAL`. A serial of all zeros, such as the `0x00000000` most laptop panels report, doesn't count.
2. Otherwise the key is `connector:<name>`, e.g. `connector:eDP-1`.
3. If two monitors still end up with the same EDID key (some cheap monitors ship identical serials), each gets `@<connector>` appended.

So two identical monitors always get two keys, which means two GUI rows. Keys are tied to the monitor, not the port. On the dev laptop, `HDMI-1` has had 4 different monitors attached according to `~/.config/monitors.xml`, so keying by connector there would mix up their settings.

Some monitors report a real serial at one connection and the filler `0xffffffff` at another (seen on Windows, 28/12/2026). The key changes with it, so the only rule for that vendor and model is used for the only connected monitor of it, as long as exactly one of the two serials is filler. With two rules or two monitors of that model, nothing is guessed. A leftover row in the settings window has a **Remove** button while its monitor is unplugged.

### Backend detection (Linux, at runtime)

| Order | Signal | Backend | Status |
|---|---|---|---|
| 1 | `org.gnome.Mutter.DisplayConfig` owned on the session bus | Mutter D-Bus (`GetCurrentState`) | **list: done** |
| 2 | `XDG_CURRENT_DESKTOP` contains `KDE` | `kscreen-doctor -j` | not yet |
| 3 | `SWAYSOCK` / `HYPRLAND_INSTANCE_SIGNATURE` | `wlr-randr` / `hyprctl` | not yet |
| 4 | `DISPLAY` set | `xrandr` | not yet |

Each D-Bus call has a 5 s timeout, so a hung compositor can't hang jankykvm.

### Why zbus 5.19, not 6.x

zbus 6.0, released 16/10/2026, removed the blocking API. 6.x has also shipped 6 releases in 2 months. zbus 5.19 is mature and its `zbus::blocking` fits the plain-thread design. The zbus code is confined to `crates/display/src/linux/`, so moving to 6.x later means touching one module. This choice sets the workspace MSRV to 1.89.

The cost: zbus, with `async-io` and no tokio, accounts for most of the ~84 crates in the display crate's dependency tree. The alternatives were the libdbus C binding (`dbus`), which adds a system C dependency, or shelling out to `gdbus`, which adds parsing fragility.

## Config

The schema is the one in the spec: `[trigger]`, `[[displays]]` with per-event actions, and `[safety]`. `jankykvm config init` writes a starter config:

- **on_connect:** every display on, and the first external becomes primary.
- **on_disconnect:** only the built-in panel stays on, as primary. If there's no built-in panel, everything is left alone.

Loading is strict:
- Unknown keys are an error, and so is a bad action like `"off"`.
- Bad VID/PID, more than one `enable_primary` per event, mirroring yourself, mirror loops or chains, and mirroring a display set to `disable` are all rejected.
- `[desktop]` is optional and has one key, `restore_icons` (default `true`, Windows only; see "Windows" below).
- A world-writable file is refused. Saves go through a 0600 temp file, then fsync, then rename.
- Errors tied to a display carry its key, so the GUI can show them on that row.

"Never zero displays" is checked in two places:
- `config check` / the GUI test it against every known display. A display without a rule counts as `leave`.
- `profile::resolve` refuses at apply time. This is the authoritative check, and `never_disable_all = false` doesn't unlock it, because Mutter rejects an empty config anyway.

### Sounds

A sound plays after the dongle was plugged in or out and its profile was applied (also when the displays already matched). Set it on the settings window's **Sound** tab, or in the config:

```toml
[sound]
enabled = true
volume = 60                                # 0..=100
on_connect = "chime"                       # chime | blip | pop | none | file:<path>
on_disconnect = 'file:C:\sounds\bye.wav'   # single quotes: backslashes stay as they are
```

- That's on by default. A `[sound]` section is only written once you change something, because versions before 0.1.10 refuse unknown sections.
- The built-in sounds are generated in code (`core::sound`), so there are no audio files to license. Your own must be a `.wav` (PCM or 32-bit float, at most 20 MB); the first 10 s are played.
- The daemon starts `jankykvm sound <event>` for it, so audio drivers never load into the daemon and a stuck audio device can't delay a switch. A sound that can't be played is one line in the log. You can run that command yourself to test.
- Players: Windows `PlaySound`; Linux `pw-play`, `paplay` or `aplay`; macOS `afplay`. **Linux and macOS playback is untested.** The Browse button is Windows only; elsewhere type the path.
- Nothing plays when a switch fails, or when a layout is only re-applied because a monitor was plugged in.

## Profile resolution (`core::profile::resolve`)

| Situation | Behaviour |
|---|---|
| Connected display with no rule | `leave`: on/off state and mirror relationship are untouched |
| Rule for a display that isn't connected | Skipped, with a note |
| `mirror:<key>` whose source is off or missing | Falls back to `enable`, with a note |
| No `enable_primary` | Keep the current primary if it stays on; otherwise the first display that's on (built-in preferred), with a note |
| Primary is a mirror member | The primary flag moves to the mirror source |
| Result has 0 displays on | Refused |
| Current state already matches | No-op. No D-Bus call at all, so no flicker. |

## GNOME / Mutter apply rules

These were read from the Mutter **50.1** source (`meta-monitor-config-utils.c`, `meta-monitor-config-manager.c`, `meta-monitor-manager.c`, `native/meta-monitor-manager-native.c`) on 16/12/2026. The planner (`crates/display/src/linux/mutter_plan.rs`) enforces them before Mutter ever sees the call.

- At least 1 logical monitor and exactly 1 primary.
- No overlaps.
- Every monitor must be reachable from every other through shared edges. Corners don't count, matching `mtk_rectangle_is_adjacent_to`.
- `min(x) == 0` and `min(y) == 0`. Mutter rejects an offset layout, so disabling the left monitor means shifting the rest.
- Mirrored monitors need the same resolution. The planner picks the head's resolution if every member has it, otherwise the largest common one, then the highest fixed (non-VRR) refresh at that size.
- In logical layout mode, size = mode / scale, computed in **f32** like Mutter does. That's why 1920/1.3333334 = 1440 is valid.
- 90°/270° transforms swap width and height.

How the planner handles position, mode and settings:
- **Position:** enabled monitors keep their position, and newly enabled ones go to the right of the rightmost monitor. If the result has a gap or an overlap (for example the middle monitor turned off), everything is re-packed left to right, with a note.
- **Mode:** current mode if the monitor is on, else Mutter's preferred mode. Remembered per-monitor modes and positions arrive with the daemon in step 5.
- **Per-monitor settings:** `underscanning`, `color-mode` and `rgb-range` are copied from the current state. Mutter applies defaults to any key that's left out, so a switch would otherwise reset them.

Method:
- **1 (temporary)** is what real applies will use. Method 2 (persistent) makes GNOME Shell show its own "Keep these settings?" dialog on every switch, which you don't want from a daemon.
- **`--verify` sends method 0.** In Mutter 50.1 the D-Bus handler runs every validation step, then the native backend returns *before* `apply_crtc_assignments`. Nothing is applied. This rests on the source code; there's no separate live proof. An earlier version of this README cited "serial unchanged" as live evidence, but Mutter only bumps the serial on a hotplug/resource re-read (`meta_monitor_manager_real_read_current_state`), not when a config is applied, so it proves nothing here. GNOME Settings uses the same mechanism. Mutter 50.1 has no X11 backend, and jankyKVM refuses `--verify` on X11 sessions because older X11 Mutters weren't checked.
- **Mutter 50.1 reports stale primary flags.** `meta_logical_monitor_make_primary` only ever sets `is_primary = TRUE`, and nothing clears it, while `rebuild_logical_monitors` reuses old logical-monitor objects. After the primary moves to a screen that was just turned on, `GetCurrentState` claims **two** primaries. This was seen live on 16/12/2026: on_connect landed in 5 ms, but the check failed for 12 s and rolled back. jankyKVM takes the real primary from **`GetResources`'s per-output `primary` flag**, which Mutter resets on every apply, and corrects the logical flags from it. That matters for the post-apply check, and for snapshots too: a snapshot with two primaries would produce a rollback that Mutter rejects.
- A **stale serial** makes Mutter reject the call with "based on stale information". The serial only changes on **hotplug**, so this protects against monitors being plugged or unplugged between read and apply. It does *not* catch another program (Settings, Super+P) changing the layout in between. jankyKVM narrows that window by re-reading the state right before every apply.

## Real apply: what happens

`jankykvm display apply <profile>` without `--dry-run` runs these steps:

1. Loads and validates the config, then resolves the profile against the displays connected right now. A profile that would leave 0 screens on is refused.
2. Takes a **snapshot** of the current layout: positions, modes, scale, rotation, mirrors, primary, color settings.
3. Re-reads Mutter's state. If it already matches the target, **nothing is sent**.
4. Sends `ApplyMonitorsConfig` with **method 1 (temporary)**. That means no GNOME "Keep these settings?" dialog, and nothing is written to `~/.config/monitors.xml`.
5. **Checks the result.** It polls `GetCurrentState` every 100 ms until the displays match the target. It waits up to **3 s**, or **12 s if any screen goes from off to on**, because the monitor has to wake and the HDMI/DP link has to come up. On the dev laptop (amdgpu + ASUS over HDMI), the first real on_connect hit the 3 s limit and rolled back on 16/12/2026. If they don't, it **rolls back to the snapshot by itself** and exits with an error saying so. If the rollback also fails, the error says that too.
6. **Keep or revert.** You have **30 s to type `y` and press Enter** (`y` alone does nothing until Enter). The prompt only appears *after* the check in step 5. Anything typed before it shows up is ignored and logged, so an early `y` can't keep a layout you haven't seen yet. Timeout, any other answer, or end of input restores the snapshot, and the restore is checked the same way. `--yes` skips the prompt. If stdin isn't a terminal, a real apply refuses to run unless `--yes` is given.

`--dry-run --verify` sends both the forward config **and the rollback config** to Mutter with method 0. So before a real switch you know that Mutter accepts both the switch and the undo.

Every real apply is logged to `~/.local/state/jankykvm/apply.log` (0600, rotated at 1 MiB). The log records the layout before the apply, what each display should end up as, the confirm timeline (how long a waking screen took), what the keep prompt received, and every keep or revert with the resulting layout.

When a real apply doesn't reach its target, the error lists, for each display, what was wanted versus what was last seen. It also shows a timeline of every distinct state Mutter reported during the 3 s check.

To watch state changes live (read-only), run this in a second terminal while you test:

```bash
./target/release/jankykvm display watch
```

Known gap: pressing **Ctrl+C during the 30 s prompt exits without reverting**. Std Rust can't catch SIGINT, and signal handling comes with the daemon in step 5. If you want to revert, just wait, or press Enter.

## Daemon (`jankykvm run`)

### Threads, not tokio
There is one event-loop thread. It makes every decision, and it is the only place that applies a profile. That makes applies **single-flight by construction**: two can never run at once.

Three feeder threads only send messages into the loop over an `mpsc` channel:
- USB hotplug (nusb)
- the logind `PrepareForSleep` signal (zbus)
- the IPC socket

Everything the daemon waits on already has a blocking API, so tokio would add a dependency and buy nothing. When idle, every thread is parked in a blocking read. There are no timers unless a change is pending. Measured: 0 CPU ticks over 5 s idle (`/proc/<pid>/stat`).

### Pipeline
The pipeline is level-triggered. A USB event only means "look again". After the debounce, the daemon asks one question: **is any trigger device connected right now?** It compares the answer with the presence it last acted on, so:
- A replug inside `debounce_ms` changes nothing, so nothing happens.
- When the dongle re-enumerates on resume, presence is unchanged, so nothing happens.
- A real change produces exactly one apply.
- Startup state is adopted, not acted on: starting the daemon never switches anything.
- `reload` adopts the current presence the same way.
- **A configured monitor being plugged in also counts as "look again"** (since v0.1.8). Every 3 s the daemon lists the connected monitors (one query on the already-open connection: Mutter D-Bus, `QueryDisplayConfig`, CoreGraphics). If a monitor that has a rule in the config appears, it re-applies the profile for the trigger's *current* state through the same gates below. Why: the OS turns a freshly plugged monitor on with its own saved layout. Seen live 22/12/2026: dongle out, `on_disconnect` had already run while the XG27 wasn't connected, then the XG27 was plugged in over HDMI and GNOME made it primary. Monitors without a rule are ignored, the check pauses while asleep, and jankyKVM's own applies re-baseline the list so they never count as hotplugs. Counted as `monitor_hotplugs` in `stats`. Idle cost measured live: fds and RSS unchanged (15 fds, ~6 MB).

On a pending change, these gates run in order and are re-checked at every wake-up:

| Gate | Behaviour |
|---|---|
| `debounce_ms` (default 1500) | Waits for the trigger to stop changing. Each trigger event restarts the timer. |
| Presence unchanged? | Drops the change (counted as `collapsed`). |
| Asleep | Holds everything from logind `PrepareForSleep(true)` until resume. |
| `hold_off_after_resume_s` (default 20) | Holds the change after resume, then re-evaluates presence. A dongle plugged in while the laptop slept switches once the hold-off ends. |
| `skip_while_locked` (default true; `config init` writes **false**) | Reads logind `LockedHint` of the user's graphical session, found via `user/self` → `Display`, so it also works from a systemd user service. While locked, the change waits and is re-checked every 2 s; it is applied after unlock. **Fail closed**: if the lock state can't be read, the change is held. **Why `config init` turns it off:** with a KVM switch the usual routine is "lock the laptop, then flip the switch". With the gate on, the change waits for an unlock that can only happen after switching back, so it never happens (seen live 16/12/2026). Mutter 50.1's `ApplyMonitorsConfig` has no lock check, and confirm + rollback, never-zero-displays, the rate limit and the resume hold-off all still apply. |
| `settle_ms` (default 800) | Gives the monitor time to appear. The loop stays responsive during the wait. |
| `max_applies_per_minute` (default 6, range 1–60) | Counts applies and failed attempts in a rolling minute. No-ops don't count. Over the limit, the daemon **stops switching** and logs an error until `jankykvm reload` or a restart. |

The apply itself runs these steps in order:
1. Read the current state.
2. Resolve the profile. Zero enabled displays is refused.
3. Learn placements.
4. Do nothing if the displays are already in the target state.
5. Apply with Mutter method 1, confirming within 3 s, or 12 s if a screen wakes.
6. If confirmation fails, roll back automatically.
7. Learn placements again.

Unlike the CLI, the daemon has **no keep/revert prompt**, because there's nobody to ask. Its safety net is the automatic rollback when the result can't be confirmed. Every real apply is also logged to `~/.local/state/jankykvm/apply.log`.

Default latency is about debounce + settle = 2.3 s plus the apply. To get under the spec's ~2 s, lower `debounce_ms` (e.g. 800). Event→apply latency p50/p95/max shows in `jankykvm stats`.

### IPC, single instance
`$XDG_RUNTIME_DIR/jankykvm/` must be ours and 0700; it is created that way, and the daemon refuses otherwise. It holds:
- **`daemon.lock`**: an exclusive `flock` (std `File::try_lock`, stable since Rust 1.89). A second `jankykvm run` exits with "already running".
- **`ipc.sock`** (0600): one request line in, one JSON line out. Exactly three commands, no payload: `stats` (read-only, served from a snapshot, so it answers even mid-apply), `reload` (re-read the config from disk; an invalid file keeps the old config and returns the error) and `quit` (added 18/12/2026 for the tray's Quit and `jankykvm stop`). `quit` is acknowledged as soon as it's queued; the loop handles it after anything already in progress, so it never interrupts a switch, then the daemon exits with status 0, which systemd (`Restart=on-failure`), launchd (`KeepAlive` on failure only) and the Windows task (restart on failure) all leave stopped until the next login. Anything else gets `unknown command`. Requests are capped at 64 bytes, with 2 s timeouts.
- **`gui.lock` + `gui.sock`** (0600): the same pair for the settings app, a separate channel from the daemon's. Two commands: `show` (raise the window) and `quit` (exit the GUI only; used by `service install`/`uninstall` to replace an older tray). Anything else gets `unknown command`. The daemon socket keeps its own three. See "GUI → Single instance".
- Peer credentials aren't checked, because `peer_cred` is unstable in std. Access control is the directory permissions. There is no `/tmp` fallback.

Logs go to stderr (journald under systemd, step 10). They contain VID:PID and port only, never serials; a test asserts this.

### Remembered placements
On every apply (CLI or daemon), jankyKVM records each enabled display's mode, scale and position in `~/.local/state/jankykvm/placements.toml` (0600, capped at 64 displays; it's a cache, safe to delete). When a profile turns a display back on, the planner uses:
- its **remembered mode**, if that resolution and refresh (±0.5 Hz) still exist. Your ASUS returns at 119.998 Hz instead of the EDID-preferred 59.95 Hz.
- its remembered scale.
- its **remembered position**, translated so the screens already on line up with how they were remembered. If that would overlap or leave a gap, it is appended to the right instead, and the plan notes say so.

Because it learns from the state *before* each apply, a change you make in GNOME Settings is picked up the next time jankyKVM switches away from it. Dry runs learn in memory only and write nothing.

## Self-monitoring (daemon)

`jankykvm stats` shows a **live** `/proc/self` sample on every call, taken by the IPC thread, so the numbers are current even when the loop has been idle for hours:
- RSS, open FDs, threads, live child processes, and zombies
- CPU % over the last 60 s interval
- the counters, last event and last apply
- event→apply latency (p50 / p95 / max)

Every 60 s the loop also takes a sample and:
- with `JANKYKVM_LOG=debug`, logs a `debug: metrics …` line;
- runs the **watchdog**: an RSS ceiling, FD and thread growth over the baseline taken at the first check, and any zombie child. A breach logs one `ERROR: watchdog: … snapshot {…}` line until it clears. It never restarts anything.

```toml
[watchdog]            # optional; defaults shown
max_rss_mb = 64
max_fd_growth = 32
max_thread_growth = 8
```

**Why `/proc` and not `sysinfo`:** everything the spec asks for is a few lines of parsing on Linux, and `sysinfo` brings a big dependency tree for it. CPU time is `utime + stime` in USER_HZ ticks, and USER_HZ is fixed at 100 by the Linux userspace ABI. Child processes come from `/proc/self/task/*/children`; GNOME spawns none, KDE/X11 backends will. Windows and macOS readers come in steps 8/9.

## Soak harness (`jankykvm-soak`)

```bash
cargo build --release -p jankykvm-soak
./target/release/jankykvm-soak                                  # mock backend, 10,000 cycles
./target/release/jankykvm-soak --cycles 100000 --sample-every 1000
./target/release/jankykvm-soak --backend mutter-dry-run         # real GNOME backend, every apply a dry run (safe)
./target/release/jankykvm-soak --backend mutter-real --i-am-at-the-machine --cycles 10   # REALLY toggles; ≤50 cycles, 10 s apart
```

How a run works:
- One cycle is a synthetic trigger connect plus disconnect, VID:PID `dead:beef` (never a real device). Events are fed through `MockUsbWatcher` into the **same `Daemon::run` loop as `jankykvm run`**, and each event waits until the loop has decided.
- Debounce and settle are set to 0. The rate-limit window is shrunk to 1 ms through a soak-only hook; production is always 60 s.
- `apply.log` and `placements.toml` are not touched.
- Every `--sample-every` cycles, RSS/FDs/threads/CPU/children are written to `soak-results/<backend>-<cycles>.csv`, with a summary in a `.txt` next to it.
- **Exit 1** if the least-squares slope over the last 80% of samples is above the limits: RSS 16 KiB, FDs 0.5, threads 0.5 (all per 1000 cycles), or if any zombie appears. Exit 2 on a harness error.
- **Use 10k+ cycles.** A 2000-cycle run against Mutter failed at 49 KiB/1000 purely from warm-up (zbus/D-Bus caches fill in the first ~1000 cycles). The 10k run flattens out and passes. Both files are kept in `soak-results/` as evidence.

Results on the dev laptop (16/12/2026):

| Run | RSS first → last | Slope (KiB/1000) | FDs | Threads | ms/cycle (first → last fifth) | Result |
|---|---|---|---|---|---|---|
| mock, 10k | 4112 → 4300 | 2.6 | 4 → 4 | 3 → 3 | 0.213 → 0.212 | PASS |
| mock, 100k | 4108 → 4308 | 0.4 | 4 → 4 | 3 → 3 | 0.213 → 0.211 | PASS |
| mutter-dry-run, 10k (≈80k real D-Bus calls) | 5204 → 5772, flat after ~7k | 3.1 | 8 → 8 | 6 → 6 | 11.06 → 11.73 | PASS |
| mutter-dry-run, 2k | 5128 → 5672 | 49.1 | 8 → 8 | 6 → 6 | 11.7 → 10.8 | FAIL (warm-up, see above) |

`mutter-real` has not been run; it's for the owner, at the machine.

### Idle cost (10 min)
Measured on the owner's running daemon (the step-5 binary) from 14:58 to 15:08 on 16/12/2026, a window with no trigger events. Reads were from `/proc/<pid>/stat` and per-thread `/proc/<pid>/task/*/status`:

| Metric | Value |
|---|---|
| CPU | 3 ticks = **30 ms in 600 s ≈ 0.005 %** |
| RSS | 6420 KiB → 6420 KiB |
| Wakeups (voluntary context switches) | 1204 in 600 s ≈ **2/s** |

**Where the wakeups come from:** all of them are in one thread, `blocking-1`, at exactly 40 per 20 s. jankyKVM's own threads (`jankykvm`, `usb`, `ipc`, `logind-sleep`, `nusb-events`) and the zbus connection threads all showed 0. That thread belongs to `blocking` 1.7.0, which zbus uses for `unblock`. Its pool parks its last idle thread on a 500 ms `wait_timeout` and only lets it exit when the pool has more threads than its limit (`blocking-1.7.0/src/lib.rs` lines 295–308). It costs nothing measurable, but it isn't a true zero.
- **Options:** accept it (current choice); move zbus to its tokio executor (more dependencies, against the "smaller is better" goal); or report it upstream.
- The step-6 binary adds one wakeup per 60 s for the metrics tick.

### Heap profiling
- `heaptrack ./target/release/jankykvm-soak --cycles 10000`, then `heaptrack_gui heaptrack.jankykvm-soak.*.zst`.
- `valgrind --tool=massif ./target/release/jankykvm-soak --cycles 2000`, then `ms_print massif.out.*`. It's slow, so use fewer cycles.
- **dhat** (`dhat` 0.3.3, optional; only compiled with the `dhat-heap` feature, so normal builds don't include it or its deps):
  ```bash
  cargo build --release -p jankykvm-soak --features dhat-heap
  ./target/release/jankykvm-soak --cycles 2000 --out /tmp/dhat-soak.csv   # → soak-results/dhat-heap.json
  cargo run --release -p jankykvm --features dhat-heap -- run             # daemon; dhat-heap.json in cwd on exit
  ```
  Open the JSON in DHAT's viewer, `dh_view.html` (in the valgrind source tree, or online at nnethercote.github.io/dh_view/dh_view.html).
  - Result, mock 2000 cycles (4000 decisions), 16/12/2026: 54.7 MB allocated in total, **peak live heap 34 KB, and 1104 B in 7 blocks live at exit** (std's stdout buffer and the like). So no heap leak. The profile is in `soak-results/dhat-heap.json`.
  - Under dhat the soak's own RSS check fails by design: dhat's per-allocation-site bookkeeping lives in the same process. Judge heap leaks by dhat's t-gmax/t-end numbers, and RSS by the normal (non-dhat) soak.
- macOS `leaks --atExit -- …` / Instruments and Windows VS diagnostics / UMDH come with steps 8/9.

### Supply chain: `cargo deny` / `cargo audit`
```bash
cargo install --locked cargo-deny cargo-audit
cargo deny check          # advisories, licenses, bans, sources (config: deny.toml)
cargo audit               # RustSec advisories against Cargo.lock
```
Both fetch the RustSec advisory database from GitHub. That is the only network access, and it happens at dev time, never in jankyKVM itself.

**Results, 16/12/2026** (cargo-deny 0.22.3, cargo-audit 0.23.0):
- `cargo deny check`: **advisories ok, bans ok, licenses ok, sources ok**. Only duplicate-version warnings (`syn` 2/3, `windows-sys`, `windows-link`), all from upstream crates.
- After the GUI (step 7): still **advisories/bans/licenses/sources ok**. More duplicate-version warnings (winit/wayland/objc2 trees). `cargo audit` adds 4 transitive "unmaintained" notices from the Slint tree: `chrono` (RUSTSEC-2026-0543, via `i-slint-core`), `ttf-parser` (-0192, via winit's `sctk-adwaita` decorations), `pin-utils` (-0441, only via the Skia renderer, which isn't built for our targets) and `bincode` (RUSTSEC-2025-0141, only an *optional, disabled* dependency of `typed-index-collections` in the Slint compiler; it's in `Cargo.lock` but never compiled). None are vulnerabilities, and fixing them is upstream's job.
- `cargo audit` (before the GUI): **0 vulnerabilities**, but **3 "unmaintained" warnings**: RUSTSEC-2026-0370 `zvariant`, -0371 `zbus_names` and -0372 `zvariant_derive` (all 5.x). They aren't security bugs. zbus 6.0 (16/10/2026) merged these crates into itself, so their standalone 5.x line won't get fixes. This is the cost of pinning zbus 5.19 for its blocking API (see "Why zbus 5.19"). cargo-deny passes them because by default it only flags unmaintained **direct** dependencies, and these are transitive.
  - **Way out:** move to zbus 6's async API, driven by `futures_lite::future::block_on` (futures-lite is already in the tree via nusb). It's contained to `display/src/linux/mutter.rs` and `daemon/src/session.rs`. Pending the owner's call.

**Licenses** (all crates, including optional dhat): almost everything is MIT and/or Apache-2.0. Two worth knowing about:
- **`option-ext` 0.2.0 is MPL-2.0.** It comes in via `directories` → `dirs-sys`, and `directories` is required by the spec. MPL-2.0 is file-level copyleft: we use it unmodified, so the obligation is to keep its notice and point to its source if we ship binaries. It's explicitly allowed in `deny.toml` for that one crate.
- **Slint** (`slint`, `slint-build`, `slint-macros`, `i-slint-*`) is `GPL-3.0-only OR LicenseRef-Slint-Royalty-free-2.0 OR LicenseRef-Slint-Software-3.0`. `deny.toml` allows **only** the Royalty-free LicenseRef, per crate, so the GPL option can never be picked silently. See "Licensing".
- GUI tree, all permissive: `BSD-3-Clause` (tiny-skia), `ISC` (libloading), `BSL-1.0` (clipboard-win, error-code; Windows only).
- `r-efi`'s license expression includes LGPL-2.1+, but only as one alternative to MIT/Apache, and it only builds for UEFI targets.

## GUI (`jankykvm gui`)

A separate process from the daemon. It edits the config file, saves it atomically (`Config::save`: temp file + fsync + rename, 0600), then sends `reload` over the daemon's socket. Closing the window **hides it to the tray**. The tray's **"Quit jankyKVM (stops switching)"** sends `quit` to the daemon and then exits the GUI, so nothing switches until the next login (autostart) or `jankykvm run`. That was the owner's call (18/12/2026); before, Quit left the daemon running. The daemon still never depends on the GUI: a GUI *crash* doesn't stop switching. With no tray host, closing the window quits only the GUI.

**Run daemon.** While the daemon isn't running, the Status tab has a "Run daemon" button. It starts the installed service (systemd / launchd / Task Scheduler), or, without one or with a different `--config`, `jankykvm run --background`, which logs to `daemon.log` in the state dir. Starting the daemon doesn't switch anything; it acts on the next plug or unplug.

**Single instance.** Only one settings app runs per user. A second launch (app-menu launcher, `jankykvm gui`, or running the binary again) takes the `gui.lock` check, finds it held, sends `show` to the running one over `gui.sock` (Windows: `\\.\pipe\jankykvm-gui-<SID>`, with the same DACL and server-SID checks as the daemon pipe), and exits. The running one un-hides, un-minimises and asks for focus. Wayland compositors may refuse the focus request (focus-stealing prevention), but the window is still shown. A second `--hidden` launch (autostart) just exits quietly. If the runtime dir is unusable, the GUI logs why and runs without the check instead of not starting. A second launch with a *different* `--config` also just raises the running window. On Wayland the app_id is `jankykvm`, matching the launcher `jankykvm.desktop`, so GNOME shows the jankyKVM icon and groups the window under it.

**Screens**
- **Trigger device.** A live USB list fed by the same `NusbWatcher` as the daemon. Each row shows name, manufacturer, VID:PID, masked serial, and a dot **plus** the words "connected" / "not connected". Tick one or more devices; any ticked device counts (OR). Ticked devices that are unplugged stay as greyed rows. Hubs, Bluetooth and webcams are hidden behind **Show all devices**, unless ticked. **Identify: unplug + replug…** highlights the next device that reconnects and tells you which one it is.
- **Monitors.** One row per physical monitor, keyed like the daemon (EDID serial, else connector), so two identical monitors are two rows. Columns: editable nickname, make/model, connector · mode · state, and **On connect** / **On disconnect** dropdowns (Leave unchanged / Turn on / Turn on + make primary / Turn off / Mirror *each other monitor by nickname*). Configured monitors that aren't connected stay as greyed rows. Validation runs on every edit and shows a ⚠ line under the affected rows: never zero displays on, at most one primary, no mirror loops/chains. Save and Test stay disabled until it's clean.
  - **Identify** puts a full-screen label on that output for about 2 s (see "Identify overlay" below).
  - **Test "on connect" / "on disconnect" now** applies the *unsaved* settings for real, using the same path as the CLI: snapshot, then apply (Mutter confirms, and the backend rolls back by itself if it doesn't), then a **30 s keep-or-revert bar**. Keep confirms it; Revert, the timeout, or quitting the GUI restores the snapshot. Testing doesn't save. Every test, keep and revert is written to `apply.log`.
- **Status.** Polls `jankykvm stats` every 3 s while the window is visible (its own thread, so a hung daemon can't freeze the UI): daemon running/pid/state, backend, last event, last apply, process metrics, non-zero counters.
- **About.** Version, license, and Slint's `AboutSlint` attribution (also reachable from the tray menu).

**Threads.** The Slint UI thread owns all state. USB hotplug, the display worker (owns the Mutter backend, one job at a time, so tests can't overlap) and the status poller run on their own threads and post results with `slint::invoke_from_event_loop`. List models are `VecModel`s updated row by row through a keyed diff (`model::diff`), never rebuilt per event.

**Toolkit.** Slint 1.19.1, pinned exactly (`=1.19.1`), because the identify overlay needs the `unstable-winit-030` feature, which has no semver guarantee. `default-features = false` with: `std`, `compat-1-2`, `backend-winit`, `renderer-femtovg` (OpenGL) + `renderer-software` (fallback), `accessibility` (AccessKit/AT-SPI), `system-tray`, `unstable-winit-030`. No Skia: `i-slint-renderer-skia` is never built for Linux, Windows or macOS (checked with `cargo tree -i`). `tiny-skia` in the tree is a small pure-Rust rasteriser used by the software renderer, not Skia. Style: Fluent.

**Build needs** (Ubuntu 26.04): nothing beyond the usual toolchain. The release binary (24 MB) links only `libfontconfig` and `libfreetype`; Wayland, X11, xkbcommon and GL are `dlopen`ed at runtime. MSRV is now **1.95** (Slint 1.19 requires it).

**Tray on GNOME.** The tray is Slint's `SystemTrayIcon`, which uses `ksni` (StatusNotifierItem over D-Bus) on Linux. Stock GNOME has no tray. You need the **AppIndicator and KStatusNotifierItem Support** extension (Ubuntu ships it enabled as `ubuntu-appindicators@ubuntu.com`; elsewhere install `gnome-shell-extension-appindicator`). At startup the GUI checks the session bus for `org.kde.StatusNotifierWatcher`. If it's missing, closing the window **quits the GUI** instead of hiding it, because a hidden window with no tray would be unreachable, and a banner says so. KDE and most other desktops have a tray built in.

**Identify overlay.** A borderless window is placed with winit `Fullscreen::Borderless(Some(monitor))` on the output whose winit name equals the row's connector (`eDP-1`, `HDMI-1`…; on Wayland that name comes from `wl_output`). It shows the nickname (else the connector) in huge text plus make/model for about 2 s. **Fallback:** if the compositor won't place it, or there's no winit backend, the window closes and the banner names the connector. The connector is also always shown in the row, so you can match it against GNOME Settings → Displays.

**Accessibility.** Everything is a standard Fluent widget, reachable with Tab / Shift+Tab / Space / arrow keys, and checkboxes and dropdowns carry accessible labels ("On disconnect action for ASUSTek…"). State is never colour-only: connected/not connected is written out, errors are prefixed with ⚠ / "Error:", greyed rows also say "not connected". All sizes are logical pixels or `rem`, so 100–200% scaling (`GDK_SCALE`, GNOME fractional scaling, or `SLINT_SCALE_FACTOR=1.5` for a quick check) scales the layout as a whole.

**Verified headless** (16/12/2026, when the GUI was still its own binary) with Slint's MCP debug server (`slint/mcp` feature, `SLINT_BACKEND=headless`): all four tabs render with live data (3 USB devices, dongle ticked; the 2 monitors with their current rules; daemon stats). Picking "Turn off" for both on-disconnect rows shows the ⚠ errors and disables Save/Test. The config copy was byte-identical afterwards. **Not verified by me:** Test/Keep/Revert (real display changes; your call), the identify overlay on a real compositor, the tray menu, and HiDPI/keyboard walkthroughs on a real session.

## Windows (build step 8, untested on real hardware)

Everything in this section compiles for `x86_64-pc-windows-msvc` and passes clippy `-D warnings` (checked from Linux with `cargo clippy --target x86_64-pc-windows-msvc`). The pure parts (EDID parsing, topology/layout planner, registry-path and connector helpers) have unit tests that run on Linux. **Nothing has run on a real Windows machine yet.** The test script below is how we find out.

### Display backend: CCD (`QueryDisplayConfig` / `SetDisplayConfig`)
- **Listing.** `QDC_ALL_PATHS` gives every connected *target* (monitor) and the *sources* (desktop surfaces) its GPU can drive it from. A target is on when an active path links it to a source. Two targets on one source = mirror. **Primary = the display whose source sits at (0, 0).** Refresh comes from the path; the preferred mode from `DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_PREFERRED_MODE`; scale is not exposed by CCD (shown as unknown).
- **Keys match Linux.** The EDID is read from the copy Windows caches at `HKLM\SYSTEM\CurrentControlSet\Enum\DISPLAY\<model>\<instance>\Device Parameters\EDID` (readable by standard users; the path is derived from `monitorDevicePath` and validated). `core::edid` formats vendor/product/serial exactly like Mutter 50.1 does (`set_output_details_from_edid`: product-name descriptor else `0x%04x` product code; serial descriptor else `0x%08x`). So **an external monitor with a real serial gets the same `edid:…` key on Windows and Linux**, and one config works on both.
  - Not portable: displays *without* a meaningful serial (most laptop panels) are keyed by connector, and Windows connector names are synthesised (`<technology>-<connectorInstance>`, e.g. `HDMI-1`, `eDP-1`, `DP-2`), which may not equal the Linux name. Run `jankykvm config init` (or check `display list`) on each OS.
- **Apply is two phases, each confirmed by re-reading (3 s, or 12 s when a display wakes from off):**
  1. *Topology*: which targets are on and which source drives each (mirror = shared source). Paths that keep the same target, source and clone group keep their exact modes. New ones are sent with `DISPLAYCONFIG_PATH_MODE_IDX_INVALID` + `SDC_ALLOW_CHANGES`, so Windows picks a mode. That is **not** the last one you used: on the owner's machine (21/12/2026) a 240 Hz monitor came back at 60 Hz. The earlier assumption here, that Windows restores it from its own per-monitor database, was wrong.
  1b. *Mode restore*: for every display that was just turned on, jankyKVM puts back its remembered size + refresh (from `placements.toml`) with `ChangeDisplaySettingsExW`: the closest match within 1 Hz in the driver's own mode list (`EnumDisplaySettingsW`), tested with `CDS_TEST` first, flags 0 (dynamic, not saved, like the CCD calls). CCD can't do it, because a target mode needs the full signal timing, which "2560x1440@240" doesn't carry. If it fails, the apply still goes through and the result says why.
  2. *Layout*: move the primary's source to (0, 0). The remembered arrangement is used if it is overlap-free and edge-connected; otherwise the arrangement Windows produced in phase 1 is translated. Sent exactly first; if Windows rejects it, retried with `SDC_ALLOW_CHANGES`.
  - Any failure or a read-back mismatch restores the snapshot (`QDC_ONLY_ACTIVE_PATHS`, re-applied with `SDC_USE_SUPPLIED_DISPLAY_CONFIG`).
- **`--verify`** uses `SDC_VALIDATE` (Windows checks the config without applying it). It covers phase 1, or phase 2 when the topology doesn't change; when both are needed, phase 2 can only be planned after phase 1 really happened.
- **Temporary, like Mutter's method 1:** no `SDC_SAVE_TO_DATABASE`. Windows' saved layout for this monitor set is untouched, so a reboot (or plugging a monitor) restores it.
- **Desktop icons** (`[desktop] restore_icons`, default `true`; Windows only). Explorer keeps desktop icons on the primary monitor, and when a switch makes a smaller monitor primary it reflows them all and never puts them back. So before every real apply jankyKVM saves the icon positions under the monitor layout they were arranged for (which displays are on, where, and at what size). After a confirmed apply, if the new layout has a saved arrangement, it waits 1.5 s for Explorer's reflow, moves the icons back, then checks again 2.5 s later. It uses Explorer's documented desktop view (`IShellWindows::FindWindowSW(CSIDL_DESKTOP)` → `IShellBrowser` → `IFolderView::GetItemPosition` / `SelectAndPositionItems`) on its own short-lived COM thread. Positions are stored in `%LOCALAPPDATA%\jankykvm\data\desktop-icons.toml` (cache, capped at 8 layouts, safe to delete); icon names never reach the logs. Limits: with Explorer's **Auto arrange** on, positions can't be set, so jankyKVM leaves them alone and says so. A layout gets its arrangement the first time you switch *away* from it, so the first switch after installing only saves. Icons are not restored after a rollback or a "keep? → no" revert. Set `restore_icons = false` under `[desktop]` to turn it off.
- **Mirroring across two GPUs** isn't possible with CCD (a source belongs to one adapter); the planner refuses it with a clear error.
- `DisplaySwitch.exe /internal|/external|/extend|/clone` is a **manual fallback only**: it can't target one specific monitor, so jankyKVM never calls it.

### Daemon on Windows
- **Lock gate:** `WTSQuerySessionInformationW(WTSSessionInfoEx)` → `SessionFlags`, read on every check; an unreadable state counts as locked (fail closed), as on Linux. Microsoft documents `WTS_SESSIONSTATE_LOCK`/`UNLOCK` as swapped on Windows 7 / Server 2008 R2; jankyKVM targets Windows 10/11.
- **Sleep/resume:** `PowerRegisterSuspendResumeNotification` with a callback, the windowless form of `WM_POWERBROADCAST` (`PBT_APMSUSPEND`, `PBT_APMRESUMEAUTOMATIC`). No hidden window, no message loop.
- **`skip_while_locked = false` (your choice on Linux):** Windows may refuse `SetDisplayConfig` while the lock screen (secure desktop) is up. If it does, that apply fails, is rolled back, and the daemon logs it; the next plug/unplug after unlocking switches normally. **Unverified**; the test script checks it. If it bites, set `skip_while_locked = true` on Windows so the change waits for unlock instead.
- **IPC:** named pipe `\\.\pipe\jankykvm-<your SID>`:
  - DACL `D:P(A;;GA;;;<your SID>)`: protected; only your account can open it or create instances.
  - One instance, created with `FILE_FLAG_FIRST_PIPE_INSTANCE`: if the name is already taken (another daemon, or a squatter), `jankykvm run` fails at startup instead of sharing it. `PIPE_REJECT_REMOTE_CLIENTS`.
  - Clients open it at **`SECURITY_IDENTIFICATION`** QoS, so a fake server can't impersonate them. They also **refuse to talk unless the server process runs as the same user** (`GetNamedPipeServerProcessId` → process token SID).
  - All pipe I/O is overlapped with 2 s timeouts (40 s for `reload`); on timeout the I/O is cancelled *and waited for* before buffers are released.
- **Single instance:** `daemon.lock` in `%LOCALAPPDATA%\jankykvm\data` (std `File::try_lock` = `LockFileEx`). `apply.log` and `placements.toml` live there too.
- **Metrics:** working set (RSS), handle count (`GetProcessHandleCount`, reported as `fds`), threads and child processes (ToolHelp snapshot), CPU (`GetProcessTimes`, converted to the same 10 ms ticks as Linux). Windows has no zombie processes, so `zombies` is always 0.
- **Tray/GUI:** the same `jankykvm gui`; Slint's `SystemTrayIcon` uses the Win32 notification area directly (the spec suggested the `tray-icon` crate; Slint's built-in avoids a second tray stack and ~0 extra crates). Identify finds the monitor by name, else by desktop position (winit names Windows outputs `\\.\DISPLAY1`, not `HDMI-1`).
- Autostart: `jankykvm service install` (step 10) registers Task Scheduler at-logon tasks running `jankykvm.exe run --background` (logs to `%LOCALAPPDATA%\jankykvm\data\daemon.log`) and `jankykvm.exe gui --hidden`.
- **One exe, no stray console window.** `jankykvm.exe` is a console program, so terminals wait for it and the "keep?" prompt works. Its manifest sets [`consoleAllocationPolicy` = `detached`](https://learn.microsoft.com/windows/console/console-allocation-policy), so Windows 11 24H2 and later don't open a console window when Explorer or Task Scheduler starts it. Older Windows ignores that; there jankyKVM closes the window itself right away, so it may flash briefly. See "Install / autostart".

### `unsafe`
Windows needs FFI, so `unsafe` exists only in `display/src/windows/`, `daemon/src/win/`, `daemon/src/ipc/windows.rs`, `daemon/src/session_windows.rs` and `daemon/src/metrics_windows.rs` (each opts in with `#![allow(unsafe_code)]` against the workspace `deny`). Every block has a `// SAFETY:` comment, enforced by clippy's `undocumented_unsafe_blocks` lint (workspace-wide, so it's an error under `-D warnings`). Every site is annotated (76 `SAFETY` comments as of v0.1.8); none elsewhere.

### Windows: test script
For when you're at the Windows box. **Steps 5+ change your displays for real.** Run them in a PowerShell window you can see on the laptop panel, so you're never stuck on a black external screen.

**0. Build** (once). Needs Rust via `rustup` with the MSVC toolchain, which requires Visual Studio Build Tools with the "Desktop development with C++" workload. Clone the repo (`git clone https://github.com/sennafaris28/jankyKVM`), then:
```powershell
cd jankyKVM
cargo build --release
$d = ".\target\release\jankykvm.exe"
```

**1. USB:** is the dongle seen, and does hotplug fire?
```powershell
& $d usb list
& $d usb watch        # unplug + replug the dongle, then Ctrl+C
```
Expect `3554:f58a` in the list and a disconnect + connect pair from `watch`.

**2. Displays:** read-only.
```powershell
& $d display list
& $d display list --json
```
Check:
- one row per monitor, on/off and primary correct;
- the mode/refresh match Settings → Display;
- **the ASUS key is the same as on Linux** (`edid:AUS:XG27AQDMG:…`, compare with `jankykvm config check` on Linux);
- note the laptop panel's connector name (likely `eDP-…` or `Internal-…`).

**3. Config** for Windows (`config path` shows where it lives, normally `%APPDATA%\jankykvm\config\config.toml`):
```powershell
& $d config path
& $d config init --trigger 3554:f58a
& $d config check
```
Or copy your Linux config and fix the panel's `connector:` key to the Windows name from step 2.

**4. Dry run + verify:** nothing changes on screen.
```powershell
& $d display apply on_connect --dry-run
& $d display apply on_disconnect --dry-run --verify
& $d display apply on_connect --dry-run --verify
```
Expect a readable `SetDisplayConfig(...)` plan and `verified by backend` (that's Windows' `SDC_VALIDATE` accepting it).

**5. Real switch, auto-revert.** Run one profile, **don't type anything**, and wait 30 s:
```powershell
& $d display apply on_disconnect
```
It should switch, then revert by itself. Do the same with `on_connect`.

**6. Real switch, keep:** run again and type `y` + Enter within 30 s. The layout should stay.

**7. Daemon:**
```powershell
& $d run          # window 1
& $d stats        # window 2: running, pid, process metrics, counters
```
Then:
- unplug the dongle → `on_disconnect` layout; replug → `on_connect`;
- `& $d reload` after editing the config;
- start a second `& $d run`: it must refuse with "already running".

**8. Lock** (checks the unverified part): Win+L, unplug the dongle, wait ~5 s, unlock, and look at window 1's log.
- If it shows a failed apply + rollback, Windows refuses changes while locked: set `skip_while_locked = true` in the Windows config.
- If it switched fine, `false` is OK on Windows too.

**9. Sleep** (optional): with the daemon running, sleep the laptop for ~30 s and wake it. The log should show sleep + resume, then the resume hold-off.

**10. GUI:**
```powershell
.\target\release\jankykvm.exe gui
```
- All 4 tabs should show data.
- Identify should put the label on the right monitor.
- Test → Revert and Test → Keep should work.
- Save → "daemon reloaded".
- Closing the window should hide it to the tray; the tray menu should work.

**11. Autostart** (stop the window-1 daemon first):
```powershell
& $d service install --dry-run
& $d service install
& $d doctor                      # daemon running, tasks present
```
Then:
- `taskschd.msc` should show `jankykvm-daemon` and `jankykvm-gui` at the root, "At log on of <you>", Running.
- No console window should be open.
- Sign out and in: the tray icon is back, and `& $d stats` answers.
- `& $d service uninstall`: both tasks are gone and the folder `%LOCALAPPDATA%\Programs\jankykvm` is gone too (if `jankykvm.exe` itself was running from there, delete the leftover folder by hand).
- Unverified: whether a standard (non-admin) user may create an at-logon task. If `/Create` says "Access is denied", send me the message.

**If the screen goes black:** see "Troubleshooting → Windows" below.

**Send back:**
- the output of steps 2 and 4;
- `%LOCALAPPDATA%\jankykvm\data\apply.log` (it has display keys and layouts, no USB serials; your monitor serial *is* in the keys, so share it privately);
- anything that errored, with the full message.

## macOS (build step 9, untested on real hardware)

Everything here compiles for `aarch64-apple-darwin` and passes clippy `-D warnings` (checked from Linux; nothing is linked or run). The pure planner (`macplan.rs`: mirror plan, layout, `disable` refusal, key parts) has unit tests that run on Linux. **Nothing has run on a real Mac yet.** Intel Macs (`x86_64-apple-darwin`) use the same code but weren't compile-checked (target not installed).

### Display backend: CoreGraphics
- **Listing.** `CGGetOnlineDisplayList` (online = connected, including mirrored and sleeping displays). Per display:
  - built-in / main flags;
  - mirror master (`CGDisplayMirrorsDisplay`);
  - bounds in points (position);
  - current mode: pixel size, refresh, and scale = pixels per point;
  - vendor / model / serial numbers.
  
  **Primary = the main display = the one at (0, 0)**, the same rule as Windows. Members of the main display's mirror set are reported as primary too, like Mutter does.
- **What macOS can't do: turn a display off.** There is no public API for it. jankyKVM **refuses** a profile that would `disable` a connected display, with an error that says to use `mirror:<key>` or `leave` instead. The GUI flags "Turn off" inline on macOS and blocks Save. No private SPI (`CGSConfigureDisplayEnabled` and friends) is used, and there's no `--unsafe-private-api` flag. That's your call from 17/12/2026: nothing that can break on a macOS update. The usual Mac answer to "panel off when docked" is clamshell mode (close the lid with power and an external keyboard/mouse attached).
- **What it can do:** mirroring (`CGConfigureDisplayMirrorOfDisplay`), which display is main, and the arrangement (`CGConfigureDisplayOrigin`).
- **Apply is two phases, each confirmed by re-reading (5 s, or 12 s when mirroring changes):**
  1. *Mirrors*: who mirrors whom. Asking to mirror a display that is itself a mirror targets its master.
  2. *Layout*: the primary goes to (0, 0). This reuses the Windows planner: the remembered arrangement if it is overlap-free and edge-connected, else the current one translated.
  
  Each phase is one `CGBeginDisplayConfiguration` … `CGCompleteDisplayConfiguration` transaction. A failed call cancels the transaction; a failure after something was committed restores the saved mirror and origin state. Exact positions aren't part of the confirm, because macOS may nudge displays to keep them edge-adjacent. On/mirror/primary are.
- **`--verify`:** CoreGraphics has no validate-only mode. jankyKVM stages every call in a transaction and then cancels it. That only checks the arguments; it is weaker than Mutter's verify or Windows' `SDC_VALIDATE`, and the output says so.
- **Temporary:** committed with `kCGConfigureForSession`. Changes last until logout, and macOS' saved arrangement isn't touched.
- **Keys are NOT portable from Linux/Windows for most external monitors.** CoreGraphics exposes only the EDID header numbers (vendor, product code, 32-bit serial), not the product-name or serial-string descriptors that Mutter's key uses. So on macOS a monitor is keyed `edid:<PNP>:0x<product>:0x<serial>`, which is Mutter's fallback format. That matches Linux only for monitors without those descriptors (rare). The ASUS will get a different key on the Mac. Without a header serial, the key falls back to the connector name: `connector:Built-in` for the panel, `connector:Display-<unit>` for others. Unit numbers can change between docks/ports. **Use a separate config on the Mac** (`jankykvm config init` there). Reading the full EDID from the IORegistry would fix this, but matching registry entries to display IDs on Apple Silicon isn't something I can verify from here, so it's left out.
- **No hand-rolled wrapper crate:** the ~20 CoreGraphics functions are declared in `display/src/macos/mod.rs` and linked from the system framework. The signatures were cross-checked against `core-graphics` 0.23 / `objc2-core-graphics` 0.3 (both already in the tree via winit, not used by the CLI).

### Daemon on macOS
- **Lock gate:** `CGSessionCopyCurrentDictionary()`, read on every check. It counts as locked when `CGSSessionScreenIsLocked` is true, or when the session isn't on the console (`kCGSSessionOnConsoleKey` false, i.e. fast user switching). `CGSSessionScreenIsLocked` is a long-standing but **undocumented** key; it's absent when unlocked. No session dictionary counts as locked (fail closed).
- **Sleep/wake:** IOKit `IORegisterForSystemPower` on its own thread parked in `CFRunLoopRun` (no polling). It acknowledges `kIOMessageCanSystemSleep` / `SystemWillSleep` with `IOAllowPowerChange` (never vetoes), and resume = `kIOMessageSystemHasPoweredOn`. The spec named `NSWorkspace` notifications; this is the documented C-level equivalent (Apple QA1340) and needs no Objective-C runtime or AppKit.
- **IPC:** the same Unix socket code as Linux. macOS has no `XDG_RUNTIME_DIR`, so the base is `$TMPDIR` (launchd sets it per user: `/var/folders/…/T/`). It goes through the same checks: owned by us, no group/other access; never shared `/tmp`. Peer credentials aren't checked; access control is the private directory, as on Linux.
- **Paths** (`directories` crate): config `~/Library/Application Support/jankykvm/config.toml`; `daemon.lock`, `apply.log`, `placements.toml` in `~/Library/Application Support/jankykvm/` too. Check with `jankykvm config path`.
- **Metrics:**
  - RSS and threads: `proc_pidinfo(PROC_PIDTASKINFO)`.
  - FDs: `proc_pidinfo(PROC_PIDLISTFDS)`, counting the filled entries.
  - CPU: `getrusage`, in the same 10 ms ticks. Not `pti_total_*`, which is in Mach time units on Apple Silicon.
  - Children/zombies: always 0. The macOS backend spawns no processes.
- **GUI/tray:** the same `jankykvm gui`. Slint's `SystemTrayIcon` uses the menu bar. Identify matches the monitor by name, else by position (unverified on macOS).
- Autostart: `jankykvm service install` (step 10) adds LaunchAgents `jankykvm.daemon` (restarted after a crash, logs to `~/Library/Logs/jankykvm/daemon.log`) and `jankykvm.gui` (`--hidden`). macOS 13+ shows a "Background Items Added" notice; that's expected. See "Install / autostart".

### `unsafe` on macOS
It's only in `display/src/macos/`, `daemon/src/session_macos.rs` and `daemon/src/metrics_macos.rs`: 29 `// SAFETY:`-annotated sites, the same rule and lint as Windows.

### macOS: test script
For when you're at a Mac. **Steps 5+ change the displays for real**, but macOS can't turn a screen off through jankyKVM, so the worst case is a mirror/arrangement you don't want.

**0. Build.** Needs the Xcode Command Line Tools (`xcode-select --install`) and Rust via rustup:
```bash
git clone https://github.com/sennafaris28/jankyKVM && cd jankyKVM
cargo build --release
d=./target/release/jankykvm
```

**1. USB:** `$d usb list` and `$d usb watch` (unplug + replug the dongle, then Ctrl+C). Expect `3554:f58a` and a disconnect + connect pair.

**2. Displays (read-only):** `$d display list` and `$d display list --json`. Check:
- one row per screen;
- main display = primary;
- resolution, refresh and arrangement match System Settings → Displays;
- note the keys (they will differ from Linux, see above).

**3. Config:** `$d config path`, then `$d config init --trigger 3554:f58a`. Edit it so no display uses `disable` (use `mirror:<key>` or `leave`), then `$d config check`.

**4. Dry run + verify:**
```bash
$d display apply on_connect --dry-run
$d display apply on_disconnect --dry-run --verify
```
Expect a readable `CGConfigureDisplay…` plan and "verified by backend" with the "only checks arguments" note. Also try a config that has `disable`: it must be refused with the "no public API" message.

**5. Real switch, auto-revert:** `$d display apply on_disconnect`, don't type anything, and wait 30 s. It should switch, then revert by itself.

**6. Keep:** run it again and type `y` + Enter. The layout should stay.

**7. Daemon:** `$d run` in one terminal, `$d stats` in another. Then:
- plug/unplug the dongle;
- `$d reload`;
- a second `$d run` must refuse.

**8. Lock:** Ctrl+Cmd+Q, unplug the dongle, wait ~5 s, unlock. With `skip_while_locked = true` the log should show the change held until unlock. This also checks the undocumented `CGSSessionScreenIsLocked` key: if the log says "locked now: false" while locked, tell me.

**9. Sleep:** with the daemon running, sleep the Mac for ~30 s, then wake it. The log should show sleep + resume, then the hold-off.

**10. GUI:** `./target/release/jankykvm gui`. Check:
- the tabs show data;
- "Turn off" shows the macOS error;
- Identify lands on the right screen;
- Test → Revert / Keep work;
- the menu-bar icon works.

**11. Autostart:** stop the terminal daemon, then:
```bash
$d service install --dry-run
$d service install
$d doctor
launchctl print gui/$(id -u)/jankykvm.daemon | head -20
```
Log out and in: the menu-bar icon should come back and `$d stats` should answer. Then `$d service uninstall`: both plists are gone and `launchctl print` errors.

**Send back:** the output of steps 2 and 4, `~/Library/Application Support/jankykvm/apply.log` (has monitor keys, so share it privately), and anything that errored.

## Install / autostart (`jankykvm service`)

```bash
cargo build --release                                   # builds the one binary (and the soak test tool)
./target/release/jankykvm service install --dry-run      # every file (with contents) and command, nothing changed
./target/release/jankykvm service install                # copy binaries + register + start now
./target/release/jankykvm doctor                         # USB, display backend, config, daemon, autostart
./target/release/jankykvm service uninstall [--purge]    # stop + remove all of it (--purge: config + state too)
```
Options: `--no-gui` installs only the daemon. A global `--config PATH` is baked into the service command lines.

Why a Rust subcommand instead of the shell "install script" the spec describes: one code path for three OSes, no shell strings anywhere (the spec's "no shell interpolation" rule), and a planner that's unit-tested for all three OSes on Linux. `--dry-run` prints exactly what will happen, file contents included.

| | Daemon | Tray icon at login | Binaries copied to |
|---|---|---|---|
| Linux | systemd **user** unit `~/.config/systemd/user/jankykvm.service`: `WantedBy`/`PartOf=graphical-session.target`, `Restart=on-failure` (3 tries / 2 min). Install runs `daemon-reload` → `enable` → `restart` (restart, so a new binary is picked up). Logs: `journalctl --user -u jankykvm`. | XDG autostart `~/.config/autostart/jankykvm-gui.desktop` → `jankykvm gui --hidden` (it shows in GNOME's startup apps, where you can toggle it). Also an **app-menu launcher** `~/.local/share/applications/jankykvm.desktop` (opens the settings window, or raises the running one) and the icon `~/.local/share/icons/hicolor/scalable/apps/jankykvm.svg`, used by both entries (`$XDG_DATA_HOME`). | `~/.local/bin` (`$XDG_BIN_HOME`) |
| macOS | LaunchAgent `~/Library/LaunchAgents/jankykvm.daemon.plist` (`launchctl bootout` + `bootstrap gui/<uid>`), `KeepAlive` only after a failed exit, Aqua sessions only. Logs: `~/Library/Logs/jankykvm/daemon.log`. | LaunchAgent `jankykvm.gui.plist` | `~/Library/Application Support/jankykvm/bin` |
| Windows | Task Scheduler task `jankykvm-daemon`: at logon of *you* (by SID), interactive token, least privilege, no time limit (`PT0S`; the default 72 h would kill it), not stopped on battery, 3 restarts on failure. Runs `jankykvm.exe run --background`, with **no console window** (see "Daemon on Windows"); logs to `%LOCALAPPDATA%\jankykvm\data\daemon.log` (rotated at 1 MiB). Never SYSTEM: display changes need your session. | Task `jankykvm-gui` → `jankykvm.exe gui --hidden` | `%LOCALAPPDATA%\Programs\jankykvm` |

Install asks a running daemon to quit and waits until it's gone before it starts the new one. (Up to 0.1.9 it didn't wait, and on Windows the new daemon could find the old one's lock, exit, and leave none running; seen live 28/12/2026.) It also deletes the separate `jankykvm-gui` / `jankykvmd` programs that versions before 0.1.10 installed.

How install protects itself:
- `systemctl` / `launchctl` / `schtasks` are absolute paths (`%SystemRoot%\System32` on Windows) and are called with argument arrays. On Unix they must be root-owned and not group/world-writable, or install refuses to run them.
- Paths that go into unit/desktop/task files are **refused, not escaped**, if they contain anything beyond letters, digits, space and `/._-+@` (Windows: also `\:()`). So `%`, `$`, quotes and newlines can't change what systemd or the desktop launches. Plist/XML values are XML-escaped.
- The install dir must be owned by you. If it's group/other-writable, it must sit under a directory of yours that others can't enter. Ubuntu's default `~/.local/bin` is 0775 with a private group, under a 0700 `~/.local`, and passes for that reason.
- Binaries are copied via temp file + rename. That also works while the old daemon/tray is running (Windows: the old `.exe` is renamed out of the way).
- Install refuses to proceed if the config doesn't load (the service would just crash-loop).
- Uninstall carries on past individual failures, so one locked file doesn't leave a half-removed service. `--purge` only deletes directories named `jankykvm` (or directly inside one).

The tray starts **right away** on every OS, not just at the next login: Linux install ends by starting `jankykvm gui --hidden` detached (own process group, so closing the terminal doesn't kill it), Windows runs the logon task, macOS bootstraps the LaunchAgent. If a tray is already running, install first asks it to quit over the GUI channel (`quit`, GUI only, the daemon isn't touched), so an upgrade really swaps in the new version. A tray older than 0.1.6 doesn't know `quit`; install says so and the new one takes over at the next login. `service uninstall` also asks the tray to quit instead of leaving it running until logout. Verified live on GNOME 50.1 (21/12/2026): install started a tray, and a second install replaced it with a new process.

No app-menu entry on macOS or Windows yet: macOS would need a signed `.app` bundle, and Windows a Start-menu shortcut (`.lnk`, written through COM). Launch the GUI with `jankykvm gui` there, or from the tray.

GUI `--hidden`: starts in the tray without opening the window. At login the tray host can register *after* autostart runs (GNOME's AppIndicator extension did, 21/12/2026), so it waits up to 60 s for one, before taking the single-instance lock. With still no tray host (GNOME without the extension) it exits, since an invisible window would be unreachable.

Verified here (Linux, 17/12/2026):
- `service install --dry-run` and `service uninstall --dry-run --purge` on this machine;
- the generated unit passes `systemd-analyze --user verify`, and the autostart and launcher `.desktop` files pass `desktop-file-validate` (launcher + icon added 18/12/2026; the installed SVG is byte-identical to the GUI's);
- `doctor` against the live system;
- 9 planner tests (all three OSes, including "uninstall removes everything install adds" and hostile paths);
- GUI single instance, live on GNOME 50.1 Wayland (18/12/2026): a second launch exits in ~8 ms and leaves one process; a second `--hidden` launch exits; `gui.sock` is 0600 and refuses anything but `show`. *Not checked by eye:* whether GNOME actually raises/focuses the window and shows the icon in the dock (needs the launcher installed).

**Not run for real by me:** the install itself (it starts a daemon that switches displays on dongle events; your call), and anything on macOS/Windows.

## Updating

`jankykvm update`, the tray's "Check for updates…" and the button on the About tab do the same thing. **Nothing checks in the background**: GitHub is contacted only when you ask (owner decision, 26/12/2026).

1. Read this repo's public release list and pick the newest version above the running one that has an archive for this platform **and** its `.minisig`.
2. Download both into a private folder (`update/` in the state dir) with the system's own `curl`, HTTPS only.
3. Verify the signature against the public key compiled into the running version. The signed comment must also name that exact archive, so an old or other-platform file can't be passed off as a new one. Nothing is unpacked or run before this passes.
4. Unpack with the system's `tar`, check that the new version starts and reports the right number, and have it rehearse the install (`--dry-run`).
5. The new version runs `service install --from-update`: it asks the tray to quit, replaces the installed copy, and restarts the daemon and tray. It keeps a `--no-gui` install and a custom `--config` (the latter only if the daemon is running) as they were. If a step fails, it starts whatever is installed again.

From the GUI, the installer's output goes to `update.log` in the state dir. On Linux the updater needs `/usr/bin/curl`, which some desktop installs don't have.

**What it protects against:** somebody who takes over the GitHub account or swaps release files can't get their build installed. **What it doesn't:** a leaked signing key, or signing a bad build yourself.

**Installed vs. running version.** Login always starts the *installed* copy. Opening an `.exe` from a downloaded folder doesn't update it. `jankykvm doctor`, `jankykvm update` and the Status tab show a mismatch.

**0.1.9 and 0.1.10 can't update themselves:** the signing key was replaced in 0.1.11 (and 0.1.9 expects three separate programs in the archive). Install 0.1.11 or later by hand once (`jankykvm service install`).

### Releasing

Once, on the owner's machine, with minisign 2 (Windows: `winget install --id jedisct1.minisign --exact`, and run these in Git Bash). The current key is an SLH-DSA one, which minisign 0.12 and older can't use:

```bash
mkdir -p ~/.minisign && minisign -G -p new-release-key.pub -s ~/.minisign/minisign.key
```

Pick a strong password, and keep an offline backup of the key file. Copy the new `.pub` over `crates/update/release-key.pub` and commit only that. The release workflow refuses to build while it's the placeholder. If the key is lost or replaced, every PC needs one manual install to get the new public key.

For each release: bump the version, tag, wait for the green build, then `scripts/sign-release.sh vX.Y.Z`. Until that has run, the updater reports the release as "not signed yet".

## Troubleshooting: screen went black

### Linux / GNOME (Wayland)

Try these in order:

0. **If the daemon did it:** stop it first so it doesn't switch again. Press Ctrl+C in its terminal, `systemctl --user stop jankykvm` if it's installed as a service, or `pkill -x jankykvm` from a text console. It never reverts on its own once a switch was confirmed.
1. **Do nothing for 30 s.** If you ran `jankykvm display apply` from a terminal, the prompt reverts automatically.
2. **Super+P**, or the laptop's display key (`XF86Display`). This is GNOME's built-in display switcher; the binding here is `org.gnome.mutter.keybindings switch-monitor = ['<Super>p', 'XF86Display']`. Press it repeatedly to cycle through Mirror / Join / External only / Built-in only.
3. **Unplug the external monitor's cable.** Mutter reconfigures on hotplug and falls back to the screen that's still connected.
4. **Switch to a text console**: Ctrl+Alt+F3, log in, then:
   ```bash
   export DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/$(id -u)/bus
   ~/claudia/jankykvm/target/release/jankykvm display apply on_disconnect --yes
   ```
   Then Ctrl+Alt+F2 (or F1) to get back to the graphical session.
5. **Log out and back in.** jankyKVM only applies *temporary* configs. Your saved layout in `~/.config/monitors.xml` is never modified, so a fresh login restores it.

### Windows
1. **Do nothing for 30 s** if you ran `jankykvm display apply` yourself: the prompt reverts automatically.
2. **Win+P**: the projection menu (PC screen only / Duplicate / Extend / Second screen only). It works without seeing it: Win+P, then the arrow keys and Enter. "PC screen only" brings the laptop panel back.
3. **Win+Ctrl+Shift+B** restarts the graphics driver (the screen blinks), which often wakes a stuck output.
4. **Unplug the external monitor's cable.** Windows reapplies its saved layout for the remaining monitors.
5. **Reboot / sign out and in.** jankyKVM never saves to the Windows display database (`SDC_SAVE_TO_DATABASE` is never used), so Windows' own layout comes back.

If the daemon caused it, stop it first: Ctrl+C in its window, or `taskkill /im jankykvm.exe` (installed service: `schtasks /End /TN jankykvm-daemon`, or `jankykvm stop`).

### macOS
jankyKVM can't turn a Mac display off, so "black" here means an unwanted mirror or arrangement, or a display that didn't wake.
1. **Do nothing for 30 s** if you ran `jankykvm display apply` yourself: the prompt reverts automatically.
2. **Cmd+Brightness Down** toggles video mirroring (Apple's documented shortcut, support.apple.com/en-us/102650).
3. **Unplug the external monitor's cable.** macOS rearranges onto the remaining display.
4. **Log out and back in.** Changes are `kCGConfigureForSession`, so a new login restores macOS' saved arrangement.

If the daemon caused it, stop it first: Ctrl+C in its terminal, or `pkill -x jankykvm` (installed service: `launchctl bootout gui/$(id -u)/jankykvm.daemon`, since KeepAlive would otherwise restart it after a kill that counts as a failure).

## Security notes

- Serial numbers are masked by default (`ABCD…(12)`: first 4 chars plus length, or fully masked if 6 chars or fewer). `--show-serial` prints them in full on your own terminal. Logs will always mask them.
- Device strings (USB product, manufacturer, serial, and monitor EDID names) are written by the device's firmware, so a malicious device controls them. Before they're printed to a terminal, control characters (including ESC) and bidi overrides are replaced with `U+FFFD`. JSON output relies on serde_json escaping.
- `unsafe_code = "deny"` is set workspace-wide. The only exceptions are the Windows and macOS FFI modules, where every `unsafe` block carries a `// SAFETY:` comment (clippy `undocumented_unsafe_blocks` enforces it). See "Windows → unsafe" and "macOS → unsafe on macOS".
- EDID bytes come from the monitor (attacker-controlled). `core::edid` never indexes past the buffer and rejects non-printable descriptor text (falling back to the numeric form). The registry path built from `monitorDevicePath` only accepts `DISPLAY` paths with `[A-Za-z0-9&_-]` parts.
- GUI single-instance channel: same directory/pipe protections as the daemon's, two payload-free commands (`show`, `quit`), so another local process of yours can at most pop the settings window open or close it.
- Daemon IPC: a per-user 0700 directory in `$XDG_RUNTIME_DIR` (macOS: `$TMPDIR`, same ownership/mode checks) with a 0600 socket, three payload-free commands (`quit` only lets another process of yours stop the daemon, which it could already do by killing it), and capped requests (see "IPC, single instance"). Windows: a named pipe with a user-only protected DACL, first-instance squatting check, `SECURITY_IDENTIFICATION` clients and a server-SID check (see "Windows → Daemon on Windows").
- Updates: only a release signed with the owner's offline minisign key is installed; GitHub is treated as untrusted (see "Updating"). `curl` and `tar` run by absolute path without a shell, and `~/.curlrc` is ignored.
- State files (`apply.log`, `placements.toml`) are created 0600 in `~/.local/state/jankykvm`. They contain display keys and layouts, no USB serials.

## Dependencies

| Crate | Why |
|---|---|
| `nusb` 0.2.9 (default features off) | USB enumeration + hotplug on all three OSes (see above) |
| `futures-lite` (std only) | `stream::block_on`, to run nusb's hotplug `Stream` on a plain thread without tokio |
| `clap` (derive, trimmed features) | CLI parsing |
| `serde_json` | `--json` output |
| `zbus` 5.19 (Linux only, `blocking-api` + `async-io`) | Mutter D-Bus (see above), and logind `LockedHint` + `PrepareForSleep` for the daemon's gates |
| `serde` (derive) | Config schema, `deny_unknown_fields` |
| `toml` 1.x | Config parse and write |
| `directories` 6 | Per-user config and state dirs on all three OSes (required by the spec); the CLI also uses it for the install dirs (already in the tree via `core`) |
| `windows-sys` 0.61 (Windows only) | CCD display API, registry (EDID), WTS lock state, power notifications, named pipes, process metrics. It's the **same version nusb already pulls in on Windows**, so step 8 added **no new crate** (Cargo.lock: 581 before and after). Chosen over the `windows` crate the spec names: same Microsoft bindings, raw and lighter, and already in the tree. |
| `libc` 0.2, `core-foundation-sys` 0.8, `io-kit-sys` 0.5 (macOS only, daemon) | `proc_pidinfo`/`getrusage` metrics; CFDictionary/CFRunLoop for the lock probe and power thread; IOKit notification-port types. **All three were already in the macOS tree** (via `directories` and nusb), so step 9 added **no new crate**: Cargo.lock gained only 3 dependency edges, no packages. CoreGraphics and the two IOKit power functions are hand-declared. |
| `minisign-verify` =0.3.2 | Verifies release signatures for `jankykvm update`. MIT, by minisign's author, no dependencies, no build script, no `unsafe` found when reviewed (26/12/2026). Pinned exactly because it decides what gets installed. |
| `windows` 0.62 (Windows only, display crate) | COM for the desktop-icon restore (`IShellWindows`, `IFolderView`), which `windows-sys` can't call cleanly. The **same version the GUI's Slint/winit tree already pulls in**, so Cargo.lock gained one dependency edge and **no new package** (v0.1.8). |
| `slint` =1.19.1 + `slint-build` (GUI only) | The GUI toolkit required by the spec. Brings ~360 transitive crates (winit, AccessKit, FemtoVG, fontique/parley, ksni…), so the `jankykvm` CLI/daemon binary stays at ~110 and doesn't link any of it. |

The daemon added **no new crates**. Single-instance locking uses std `File::try_lock`, the IPC is std `UnixListener`, and the event loop is std threads + `mpsc`. `signal-hook` was considered for Ctrl+C handling and isn't needed: being killed mid-wait leaves either the old or the confirmed new layout, and the lock and socket are cleaned up on the next start.

## Test matrix

| OS / desktop | `usb list` | `usb watch` | `display list` | `display apply` | `run` (daemon) |
|---|---|---|---|---|---|
| Linux: Ubuntu 26.04, GNOME 50.1 Wayland | Tested | Tested (live replug confirmed by the owner) | Tested. Matches Mutter `GetCurrentState` and `~/.config/monitors.xml`. | `--dry-run` tested. `--verify` (forward + rollback) accepted by live Mutter for panel-only, external-only and mirror plans. Real apply tested by the owner (on_disconnect + on_connect, keep and revert), after fixing the stale-primary bug. | Unit-tested gates and concurrency. Live smoke test with a never-matching trigger: startup, lock gate read, sleep subscription, IPC `stats`/`reload`/unknown command, second instance refused, 0 idle CPU. **Not yet run with the real dongle**, and suspend/lock not exercised live. `service install`: dry-run + unit/desktop validators only. |
| Linux GUI (`jankykvm gui`), GNOME 50.1 | Headless (Slint MCP): all tabs, live USB + monitor data, validation, no writes. On the real desktop: **owner to test** (window, tray, Identify, Test/Keep/Revert, Save → reload). |
| Linux: KDE / wlroots / X11 | Same code as GNOME | Same code as GNOME | Detected, but no backend yet | No backend yet | Exits: no backend |
| Windows 10/11 | nusb (cross-checked only) | Untested | Implemented (CCD), **untested on hardware** | Implemented (CCD, two-phase + rollback; `--verify` = `SDC_VALIDATE`), **untested** | Implemented (WTS lock, power notifications, named pipe, metrics), **untested**. All of it: `cargo clippy --target x86_64-pc-windows-msvc -D warnings` clean; planner/EDID unit-tested on Linux. |
| macOS (Apple Silicon) | nusb (cross-checked only) | Untested | Implemented (CoreGraphics), **untested on hardware** | Implemented (mirror + arrangement, two-phase + rollback; `disable` refused; `--verify` = stage + cancel), **untested** | Implemented (CGSession lock, IOKit power, `$TMPDIR` socket, libproc metrics), **untested**. All of it: `cargo clippy --target aarch64-apple-darwin -D warnings` clean; planner unit-tested on Linux. Intel Macs not compile-checked. |

## Licensing

jankyKVM itself is **MIT OR Apache-2.0**.

`jankykvm` links **Slint** (for its settings window), used under the **Slint Royalty-free Desktop, Mobile, and Web Applications License 2.0** (`LicenseRef-Slint-Royalty-free-2.0`; full text in the Slint crates' `LICENSES/` folder and at https://slint.dev/terms-and-conditions). Re-read on 16/12/2026. How jankyKVM fits it:
- §1 covers distributing "Desktop Applications": jankyKVM is one. ✓
- §2(a) requires the `AboutSlint` widget (or the web badge) in an About screen "accessible from the top level menu". It's on the **About** tab and in the tray menu ("About jankyKVM"). ✓
- §3 restrictions: don't distribute Slint on its own or as a toolkit, don't expose Slint APIs to third parties, no embedded-device use, keep the copyright notices. jankyKVM does none of those. ✓
- It doesn't restrict the license of our own code, so jankyKVM stays MIT/Apache. The *combined* `jankykvm` binary carries Slint's terms on top. Since 0.1.10 that's the only binary, so it applies to the command line and daemon too.

**No conflict found.** One thing to watch: the royalty-free grant covers *desktop* apps; if jankyKVM ever targets an embedded device, that would need Slint's paid license.

Other notable licenses in the tree are listed under "Supply chain" (MPL-2.0 `option-ext`, BSL-1.0, ISC, BSD-3-Clause).
