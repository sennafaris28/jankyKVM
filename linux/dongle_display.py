#!/usr/bin/env python3
"""dongle-display: extend onto the external monitor only while a specific USB dongle is plugged in.

Dongle present  + external monitor connected -> built-in + external (extended)
Dongle absent                                -> built-in only (external disabled)
Toggle OFF (tray icon / CLI)                 -> hands-off, display is left alone

GNOME/Mutter on Wayland. No third-party deps (PyGObject only).
Tray icon is a StatusNotifierItem (works with the ubuntu-appindicators extension).
"""
import glob
import json
import os
import shutil
import subprocess
import sys

import gi

gi.require_version("Gio", "2.0")
from gi.repository import Gio, GLib  # noqa: E402

VENDOR, PRODUCT = "3554", "f58a"  # Compx VXE NordicMouse 1K Dongle
CFG_DIR = os.path.expanduser("~/.config/dongle-display")
DISABLED_FLAG = os.path.join(CFG_DIR, "disabled")  # file exists => mechanism OFF
CFG_FILE = os.path.join(CFG_DIR, "config.json")
DEFAULTS = {
    "vendor": VENDOR,
    "product": PRODUCT,
    "layout": "right",  # where the external sits relative to the built-in: right|left|above|below
    "external_is_primary": True,
    "scale": {"builtin": 1.0, "external": 1.0},
    "notify": True,
}

MUTTER = ("org.gnome.Mutter.DisplayConfig", "/org/gnome/Mutter/DisplayConfig", "org.gnome.Mutter.DisplayConfig")


def log(*a):
    print("[dongle-display]", *a, flush=True)


def load_cfg():
    cfg = dict(DEFAULTS)
    try:
        with open(CFG_FILE) as f:
            cfg.update(json.load(f))
    except FileNotFoundError:
        pass
    except Exception as e:  # bad JSON shouldn't kill the daemon
        log("config.json unreadable, using defaults:", e)
    return cfg


def is_enabled():
    return not os.path.exists(DISABLED_FLAG)


def set_enabled(on):
    os.makedirs(CFG_DIR, exist_ok=True)
    if on:
        try:
            os.remove(DISABLED_FLAG)
        except FileNotFoundError:
            pass
    else:
        open(DISABLED_FLAG, "w").close()


def dongle_present(cfg):
    for d in glob.glob("/sys/bus/usb/devices/*"):
        try:
            with open(d + "/idVendor") as f:
                v = f.read().strip()
            with open(d + "/idProduct") as f:
                p = f.read().strip()
        except OSError:
            continue
        if v == cfg["vendor"] and p == cfg["product"]:
            return True
    return False


# ---------------------------------------------------------------- Mutter ----
def mutter_state(bus):
    r = bus.call_sync(*MUTTER[:2], MUTTER[2], "GetCurrentState", None, None, Gio.DBusCallFlags.NONE, -1, None)
    serial, monitors, logicals, _props = r.unpack()
    return serial, monitors, logicals


def pick_mode(mon):
    """Preferred resolution, highest refresh rate at that resolution."""
    modes = mon[1]
    pref = next((m for m in modes if m[6].get("is-preferred")), modes[0])
    same = [m for m in modes if m[1] == pref[1] and m[2] == pref[2]]
    return max(same, key=lambda m: m[3])


def split(monitors):
    builtin = next((m for m in monitors if m[2].get("is-builtin")), None)
    external = next((m for m in monitors if not m[2].get("is-builtin")), None)
    return builtin, external


def build_config(cfg, builtin, external):
    """Return list of logical monitors (x, y, scale, transform, primary, [(connector, mode_id, {})])."""
    sb, se = cfg["scale"]["builtin"], cfg["scale"]["external"]
    bm = pick_mode(builtin)
    bw, bh = int(bm[1] / sb), int(bm[2] / sb)
    if external is None:
        return [(0, 0, sb, 0, True, [(builtin[0][0], bm[0], {})])]
    em = pick_mode(external)
    ew, eh = int(em[1] / se), int(em[2] / se)
    lay = cfg["layout"]
    if lay == "left":
        bx, by, ex, ey = ew, 0, 0, 0
    elif lay == "above":
        bx, by, ex, ey = 0, eh, 0, 0
    elif lay == "below":
        bx, by, ex, ey = 0, 0, 0, bh
    else:  # right
        bx, by, ex, ey = 0, 0, bw, 0
    ext_primary = cfg["external_is_primary"]
    return [
        (bx, by, sb, 0, not ext_primary, [(builtin[0][0], bm[0], {})]),
        (ex, ey, se, 0, ext_primary, [(external[0][0], em[0], {})]),
    ]


def apply_config(bus, serial, logicals):
    params = GLib.Variant("(uua(iiduba(ssa{sv}))a{sv})", (serial, 1, logicals, {}))  # 1 = temporary (not saved)
    bus.call_sync(*MUTTER[:2], MUTTER[2], "ApplyMonitorsConfig", params, None, Gio.DBusCallFlags.NONE, 10000, None)


def reconcile(bus, cfg, force_want=None):
    """Make the display match the dongle state. Idempotent. Returns a status dict."""
    present = dongle_present(cfg) if force_want is None else (force_want == "extend")
    serial, monitors, logicals = mutter_state(bus)
    builtin, external = split(monitors)
    st = {"dongle": present, "external_connected": external is not None, "action": "none"}
    if builtin is None:
        st["action"] = "no-builtin-found"
        return st
    active = {m[0] for lm in logicals for m in lm[5]}
    ext_on = external is not None and external[0][0] in active
    want_ext = present and external is not None
    if want_ext == ext_on and builtin[0][0] in active:
        return st  # already in the desired shape
    apply_config(bus, serial, build_config(cfg, builtin, external if want_ext else None))
    st["action"] = "extended" if want_ext else "built-in only"
    return st


# ------------------------------------------------------------ Tray (SNI) ----
SNI_XML = """
<node>
 <interface name="org.kde.StatusNotifierItem">
  <property name="Category" type="s" access="read"/>
  <property name="Id" type="s" access="read"/>
  <property name="Title" type="s" access="read"/>
  <property name="Status" type="s" access="read"/>
  <property name="WindowId" type="u" access="read"/>
  <property name="IconName" type="s" access="read"/>
  <property name="IconPixmap" type="a(iiay)" access="read"/>
  <property name="OverlayIconName" type="s" access="read"/>
  <property name="OverlayIconPixmap" type="a(iiay)" access="read"/>
  <property name="AttentionIconName" type="s" access="read"/>
  <property name="AttentionIconPixmap" type="a(iiay)" access="read"/>
  <property name="AttentionMovieName" type="s" access="read"/>
  <property name="ToolTip" type="(sa(iiay)ss)" access="read"/>
  <property name="ItemIsMenu" type="b" access="read"/>
  <property name="Menu" type="o" access="read"/>
  <method name="ContextMenu"><arg type="i" direction="in"/><arg type="i" direction="in"/></method>
  <method name="Activate"><arg type="i" direction="in"/><arg type="i" direction="in"/></method>
  <method name="SecondaryActivate"><arg type="i" direction="in"/><arg type="i" direction="in"/></method>
  <method name="Scroll"><arg type="i" direction="in"/><arg type="s" direction="in"/></method>
  <signal name="NewTitle"/><signal name="NewIcon"/><signal name="NewToolTip"/>
  <signal name="NewStatus"><arg type="s"/></signal>
 </interface>
</node>"""

MENU_XML = """
<node>
 <interface name="com.canonical.dbusmenu">
  <property name="Version" type="u" access="read"/>
  <property name="TextDirection" type="s" access="read"/>
  <property name="Status" type="s" access="read"/>
  <property name="IconThemePath" type="as" access="read"/>
  <method name="GetLayout">
   <arg type="i" direction="in"/><arg type="i" direction="in"/><arg type="as" direction="in"/>
   <arg type="u" direction="out"/><arg type="(ia{sv}av)" direction="out"/>
  </method>
  <method name="GetGroupProperties">
   <arg type="ai" direction="in"/><arg type="as" direction="in"/>
   <arg type="a(ia{sv})" direction="out"/>
  </method>
  <method name="GetProperty">
   <arg type="i" direction="in"/><arg type="s" direction="in"/><arg type="v" direction="out"/>
  </method>
  <method name="Event">
   <arg type="i" direction="in"/><arg type="s" direction="in"/><arg type="v" direction="in"/><arg type="u" direction="in"/>
  </method>
  <method name="EventGroup">
   <arg type="a(isvu)" direction="in"/><arg type="ai" direction="out"/>
  </method>
  <method name="AboutToShow"><arg type="i" direction="in"/><arg type="b" direction="out"/></method>
  <method name="AboutToShowGroup"><arg type="ai" direction="in"/><arg type="ai" direction="out"/><arg type="ai" direction="out"/></method>
  <signal name="ItemsPropertiesUpdated"><arg type="a(ia{sv})"/><arg type="a(ias)"/></signal>
  <signal name="LayoutUpdated"><arg type="u"/><arg type="i"/></signal>
  <signal name="ItemActivationRequested"><arg type="i"/><arg type="u"/></signal>
 </interface>
</node>"""


class Daemon:
    def __init__(self):
        self.bus = Gio.bus_get_sync(Gio.BusType.SESSION, None)
        self.cfg = load_cfg()
        self.loop = GLib.MainLoop()
        self.last = {"dongle": None, "external_connected": None, "action": "none"}
        self.rev = 1
        self.pending = None
        self.applying = False
        self.udev = None
        self._build_tray()
        self._watch_flag()
        self._watch_udev()
        self._watch_mutter()
        self.schedule(200)

    # ---- reconcile plumbing
    def schedule(self, ms=1500):
        if self.pending:
            GLib.source_remove(self.pending)
        self.pending = GLib.timeout_add(ms, self._run)

    def _run(self):
        self.pending = None
        self.cfg = load_cfg()
        if is_enabled():
            self.applying = True
            try:
                st = reconcile(self.bus, self.cfg)
                self.last = st
                if st["action"] in ("extended", "built-in only"):
                    log("applied:", st)
                    self._notify("Display: " + st["action"])
            except Exception as e:
                log("reconcile failed:", e)
            finally:
                GLib.timeout_add(1500, self._clear_applying)
        else:
            self.last = {"dongle": dongle_present(self.cfg), "external_connected": None, "action": "paused"}
        self._refresh_tray()
        return False

    def _clear_applying(self):
        self.applying = False
        return False

    def _notify(self, msg):
        if self.cfg.get("notify") and shutil.which("notify-send"):
            subprocess.Popen(["notify-send", "-a", "dongle-display", "-i", "video-joined-displays-symbolic", msg])

    # ---- event sources
    def _watch_udev(self):
        self.udev = subprocess.Popen(
            ["udevadm", "monitor", "--udev", "--subsystem-match=usb", "--subsystem-match=drm"],
            stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
        GLib.io_add_watch(self.udev.stdout.fileno(), GLib.IO_IN | GLib.IO_HUP, self._on_udev)

    def _on_udev(self, fd, cond):
        if cond & GLib.IO_HUP:
            log("udevadm monitor exited")
            return False
        line = self.udev.stdout.readline()
        if line and ("add" in line or "remove" in line or "change" in line):
            self.schedule()
        return True

    def _watch_mutter(self):
        # catches HDMI hot-plug; reconcile is idempotent so our own applies don't loop
        self.bus.signal_subscribe(MUTTER[0], MUTTER[2], "MonitorsChanged", MUTTER[1], None,
                                  Gio.DBusSignalFlags.NONE, self._on_monitors_changed)

    def _on_monitors_changed(self, *_a):
        if not self.applying:
            self.schedule()

    def _watch_flag(self):
        os.makedirs(CFG_DIR, exist_ok=True)
        self.mon = Gio.File.new_for_path(CFG_DIR).monitor_directory(Gio.FileMonitorFlags.NONE, None)
        self.mon.connect("changed", lambda *a: self.schedule(300))

    # ---- tray
    def _build_tray(self):
        self.sni_info = Gio.DBusNodeInfo.new_for_xml(SNI_XML).interfaces[0]
        self.menu_info = Gio.DBusNodeInfo.new_for_xml(MENU_XML).interfaces[0]
        self.bus.register_object("/StatusNotifierItem", self.sni_info, self._sni_call, self._sni_get, None)
        self.bus.register_object("/MenuBar", self.menu_info, self._menu_call, self._menu_get, None)
        self.name = f"org.kde.StatusNotifierItem-{os.getpid()}-1"
        Gio.bus_own_name_on_connection(self.bus, self.name, Gio.BusNameOwnerFlags.NONE, None, None)
        Gio.bus_watch_name_on_connection(self.bus, "org.kde.StatusNotifierWatcher", Gio.BusNameWatcherFlags.NONE,
                                         self._watcher_up, None)

    def _watcher_up(self, conn, name, owner):
        conn.call("org.kde.StatusNotifierWatcher", "/StatusNotifierWatcher", "org.kde.StatusNotifierWatcher",
                  "RegisterStatusNotifierItem", GLib.Variant("(s)", (self.name,)), None,
                  Gio.DBusCallFlags.NONE, -1, None, None)
        log("registered tray item")

    def _icon(self):
        return "video-joined-displays-symbolic" if is_enabled() else "video-single-display-symbolic"

    def _title(self):
        return "Dongle display: ON (auto)" if is_enabled() else "Dongle display: OFF (manual)"

    def _sni_get(self, conn, sender, path, iface, prop):
        t = {
            "Category": GLib.Variant("s", "Hardware"),
            "Id": GLib.Variant("s", "dongle-display"),
            "Title": GLib.Variant("s", self._title()),
            "Status": GLib.Variant("s", "Active"),
            "WindowId": GLib.Variant("u", 0),
            "IconName": GLib.Variant("s", self._icon()),
            "IconPixmap": GLib.Variant("a(iiay)", []),
            "OverlayIconName": GLib.Variant("s", ""),
            "OverlayIconPixmap": GLib.Variant("a(iiay)", []),
            "AttentionIconName": GLib.Variant("s", ""),
            "AttentionIconPixmap": GLib.Variant("a(iiay)", []),
            "AttentionMovieName": GLib.Variant("s", ""),
            "ToolTip": GLib.Variant("(sa(iiay)ss)", (self._icon(), [], self._title(), self._detail())),
            "ItemIsMenu": GLib.Variant("b", False),
            "Menu": GLib.Variant("o", "/MenuBar"),
        }
        return t.get(prop)

    def _sni_call(self, conn, sender, path, iface, method, params, inv):
        if method == "Activate":
            self.toggle()
        inv.return_value(None)

    def _detail(self):
        d = self.last
        return f"dongle: {'yes' if d.get('dongle') else 'no'} | external: {d.get('external_connected')}"

    def toggle(self):
        set_enabled(not is_enabled())
        self.schedule(100)

    def _items(self):
        on = is_enabled()
        return [
            (1, {"label": GLib.Variant("s", ("✔ " if on else "✖ ") + "Auto-extend with dongle: " + ("ON" if on else "OFF")),
                 "enabled": GLib.Variant("b", True)}),
            (2, {"label": GLib.Variant("s", "Apply now"), "enabled": GLib.Variant("b", on)}),
            (3, {"label": GLib.Variant("s", self._detail()), "enabled": GLib.Variant("b", False)}),
            (4, {"label": GLib.Variant("s", "Quit"), "enabled": GLib.Variant("b", True)}),
        ]

    def _layout(self):
        kids = [GLib.Variant("(ia{sv}av)", (i, p, [])) for i, p in self._items()]
        return GLib.Variant("(u(ia{sv}av))", (self.rev, (0, {"children-display": GLib.Variant("s", "submenu")}, kids)))

    def _menu_get(self, conn, sender, path, iface, prop):
        return {"Version": GLib.Variant("u", 3), "TextDirection": GLib.Variant("s", "ltr"),
                "Status": GLib.Variant("s", "normal"), "IconThemePath": GLib.Variant("as", [])}.get(prop)

    def _menu_call(self, conn, sender, path, iface, method, params, inv):
        if method == "GetLayout":
            inv.return_value(self._layout())
        elif method == "GetGroupProperties":
            inv.return_value(GLib.Variant("(a(ia{sv}))", (self._items(),)))
        elif method == "GetProperty":
            inv.return_value(GLib.Variant("(v)", (GLib.Variant("s", ""),)))
        elif method == "AboutToShow":
            inv.return_value(GLib.Variant("(b)", (False,)))
        elif method == "AboutToShowGroup":
            inv.return_value(GLib.Variant("(aiai)", ([], [])))
        elif method == "Event":
            item, evt = params.unpack()[:2]
            if evt == "clicked":
                self._clicked(item)
            inv.return_value(None)
        elif method == "EventGroup":
            for item, evt, _d, _t in params.unpack()[0]:
                if evt == "clicked":
                    self._clicked(item)
            inv.return_value(GLib.Variant("(ai)", ([],)))
        else:
            inv.return_value(None)

    def _clicked(self, item):
        if item == 1:
            self.toggle()
        elif item == 2:
            self.schedule(50)
        elif item == 4:
            self.loop.quit()

    def _refresh_tray(self):
        self.rev += 1
        e = lambda iface, sig, args=None: self.bus.emit_signal(None, "/StatusNotifierItem" if iface == "sni" else "/MenuBar",
                                                              "org.kde.StatusNotifierItem" if iface == "sni" else "com.canonical.dbusmenu",
                                                              sig, args)
        e("sni", "NewIcon")
        e("sni", "NewToolTip")
        e("sni", "NewTitle")
        e("menu", "LayoutUpdated", GLib.Variant("(ui)", (self.rev, 0)))

    def run(self):
        log("running; dongle", f"{VENDOR}:{PRODUCT}", "| enabled:", is_enabled())
        try:
            self.loop.run()
        finally:
            if self.udev:
                self.udev.terminate()


# ------------------------------------------------------------------ CLI ----
def cli(argv):
    cmd = argv[0] if argv else "run"
    cfg = load_cfg()
    if cmd == "run":
        Daemon().run()
    elif cmd == "status":
        print("auto-extend:", "ON" if is_enabled() else "OFF")
        print("dongle", f"{cfg['vendor']}:{cfg['product']}:", "PRESENT" if dongle_present(cfg) else "absent")
        bus = Gio.bus_get_sync(Gio.BusType.SESSION, None)
        _s, mons, lms = mutter_state(bus)
        print("connected monitors:", [m[0][0] for m in mons])
        print("active outputs:", [m[0] for lm in lms for m in lm[5]])
    elif cmd in ("enable", "on"):
        set_enabled(True); print("enabled (running daemon picks it up within ~1s)")
    elif cmd in ("disable", "off"):
        set_enabled(False); print("disabled: display left alone")
    elif cmd == "toggle":
        set_enabled(not is_enabled()); print("now", "ON" if is_enabled() else "OFF")
    elif cmd == "apply":  # one-shot reconcile, ignores the toggle; 'apply extend|solo' forces a state
        bus = Gio.bus_get_sync(Gio.BusType.SESSION, None)
        force = {"extend": "extend", "solo": "solo"}.get(argv[1]) if len(argv) > 1 else None
        print(reconcile(bus, cfg, force))
    else:
        print("usage: dongle-display [run|status|enable|disable|toggle|apply [extend|solo]]")
        return 2
    return 0


if __name__ == "__main__":
    sys.exit(cli(sys.argv[1:]))
