#!/usr/bin/env python3
"""dongle-display: extend onto the external monitor only while a specific USB dongle is plugged in.

Dongle present  + external monitor connected -> built-in + external (extended)
Dongle absent                                -> built-in only (external disabled)
Toggle OFF (tray icon / CLI)                 -> hands-off, display is left alone

Display backends (auto-detected): GNOME/Mutter (D-Bus) and KDE Plasma/KWin (kscreen-doctor, Wayland or X11).
No third-party deps (PyGObject only). The tray icon is a StatusNotifierItem (Plasma has it natively;
GNOME needs the ubuntu-appindicators extension).
"""
import glob
import json
import os
import shutil
import subprocess
import sys
import time

import gi

gi.require_version("Gio", "2.0")
from gi.repository import Gio, GLib  # noqa: E402

VENDOR, PRODUCT = "3554", "f58a"  # Compx VXE NordicMouse 1K Dongle
CFG_DIR = os.path.expanduser("~/.config/dongle-display")
DISABLED_FLAG = os.path.join(CFG_DIR, "disabled")  # file exists => mechanism OFF
CFG_FILE = os.path.join(CFG_DIR, "config.json")
DEFAULTS = {
    # any ONE of these being plugged in counts as "dongle present" (OR)
    "dongles": [{"vendor": VENDOR, "product": PRODUCT, "name": "Compx VXE NordicMouse 1K Dongle"}],
    "keep_on": "builtin",  # monitor left ON when the dongle is unplugged: "builtin" or a connector like "HDMI-1"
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
            raw = json.load(f)
        if "dongles" not in raw and "vendor" in raw:  # old single-dongle config
            raw["dongles"] = [{"vendor": raw["vendor"], "product": raw.get("product", ""),
                               "name": raw.get("dongle_name", "Dongle")}]
        cfg.update(raw)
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
    """True if ANY configured dongle is attached."""
    wanted = {(d["vendor"].lower(), d["product"].lower()) for d in cfg["dongles"]}
    for d in glob.glob("/sys/bus/usb/devices/*"):
        v, p = _rd(d + "/idVendor").lower(), _rd(d + "/idProduct").lower()
        if (v, p) in wanted:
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
    if builtin is None and monitors:  # desktop PC: no laptop panel, so the first monitor plays that role
        builtin = monitors[0]
    external = next((m for m in monitors if m is not builtin), None)
    return builtin, external


def pick_keeper(cfg, monitors, builtin):
    """The monitor that stays ON when the dongle is unplugged (falls back to built-in)."""
    want = cfg.get("keep_on", "builtin")
    if want != "builtin":
        m = next((m for m in monitors if m[0][0] == want), None)
        if m is not None:
            return m
    return builtin


def build_solo(cfg, mon):
    scale = cfg["scale"]["builtin"] if mon[2].get("is-builtin") else cfg["scale"]["external"]
    return [(0, 0, scale, 0, True, [(mon[0][0], pick_mode(mon)[0], {})])]


def build_config(cfg, builtin, external):
    """Extended layout: list of logical monitors (x, y, scale, transform, primary, [(connector, mode_id, {})])."""
    sb, se = cfg["scale"]["builtin"], cfg["scale"]["external"]
    bm = pick_mode(builtin)
    bw, bh = int(bm[1] / sb), int(bm[2] / sb)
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


def reconcile_mutter(bus, cfg, present):
    """GNOME backend: make the display match the dongle state. Idempotent. Returns a status dict."""
    serial, monitors, logicals = mutter_state(bus)
    builtin, external = split(monitors)
    st = {"dongle": present, "external_connected": external is not None, "action": "none"}
    if builtin is None:
        st["action"] = "no-builtin-found"
        return st
    active = {m[0] for lm in logicals for m in lm[5]}
    want_ext = present and external is not None
    keeper = pick_keeper(cfg, monitors, builtin)
    want_active = {builtin[0][0], external[0][0]} if want_ext else {keeper[0][0]}
    if want_active == active:
        return st  # already in the desired shape
    if want_ext:
        apply_config(bus, serial, build_config(cfg, builtin, external))
        st["action"] = "extended"
    else:
        apply_config(bus, serial, build_solo(cfg, keeper))
        st["action"] = f"only {keeper[0][0]}"
    return st


# ---------------------------------------------------------------- KWin (KDE) ----
def kscreen_outputs():
    r = subprocess.run(["kscreen-doctor", "-j"], capture_output=True, text=True, timeout=15)
    if r.returncode != 0:
        raise RuntimeError("kscreen-doctor failed: " + (r.stderr.strip() or r.stdout.strip()))
    return json.loads(r.stdout)["outputs"]


def kw_is_builtin(o):
    return o.get("type") == 7 or o["name"].startswith(("eDP", "LVDS", "DSI"))  # 7 = KScreen "Panel"


def kw_best_mode(o):
    """Preferred resolution, highest refresh rate at that resolution."""
    modes = o["modes"]
    pref_ids = {(p["id"] if isinstance(p, dict) else p) for p in (o.get("preferredModes") or [])}
    pref = next((m for m in modes if m["id"] in pref_ids), modes[0])
    same = [m for m in modes if m["size"] == pref["size"]]
    return max(same, key=lambda m: m["refreshRate"])


def kw_logical(o, mode):
    sc = o.get("scale") or 1
    return int(mode["size"]["width"] / sc), int(mode["size"]["height"] / sc)


def kw_split(outs):
    builtin = next((o for o in outs if kw_is_builtin(o)), None) or (outs[0] if outs else None)
    external = next((o for o in outs if o is not builtin), None)
    return builtin, external


def kw_apply(args):
    r = subprocess.run(["kscreen-doctor", *args], capture_output=True, text=True, timeout=20)
    if r.returncode != 0:
        raise RuntimeError("kscreen-doctor apply failed: " + (r.stderr.strip() or r.stdout.strip()))


def reconcile_kwin(cfg, present):
    """KDE backend (kscreen-doctor). Same behaviour as the GNOME one."""
    outs = [o for o in kscreen_outputs() if o.get("connected")]
    builtin, external = kw_split(outs)
    st = {"dongle": present, "external_connected": external is not None, "action": "none"}
    if builtin is None:
        st["action"] = "no-builtin-found"
        return st
    active = {o["name"] for o in outs if o.get("enabled")}
    want_ext = present and external is not None
    keeper = builtin
    want = cfg.get("keep_on", "builtin")
    if want != "builtin":
        keeper = next((o for o in outs if o["name"] == want), builtin)
    want_active = {builtin["name"], external["name"]} if want_ext else {keeper["name"]}
    if want_active == active:
        return st
    args = []
    if want_ext:
        bm, em = kw_best_mode(builtin), kw_best_mode(external)
        bw, bh = kw_logical(builtin, bm)
        ew, eh = kw_logical(external, em)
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
        for o, m, x, y, prio in ((builtin, bm, bx, by, 2 if ext_primary else 1),
                                 (external, em, ex, ey, 1 if ext_primary else 2)):
            n = o["name"]
            args += [f"output.{n}.enable", f"output.{n}.mode.{m['id']}", f"output.{n}.position.{x},{y}", f"output.{n}.priority.{prio}"]
        st["action"] = "extended"
    else:
        km = kw_best_mode(keeper)
        n = keeper["name"]
        args += [f"output.{n}.enable", f"output.{n}.mode.{km['id']}", f"output.{n}.position.0,0", f"output.{n}.priority.1"]
        args += [f"output.{o['name']}.disable" for o in outs if o["name"] != n]
        st["action"] = f"only {n}"
    kw_apply(args)  # one atomic call
    return st


def list_monitors_kwin():
    out = []
    for o in kscreen_outputs():
        if not o.get("connected"):
            continue
        b = kw_is_builtin(o)
        sz = o["size"]
        out.append(("builtin" if b else o["name"], f"{o['name']}{' (built-in)' if b else ''} — {sz['width']}x{sz['height']}"))
    return out


# ------------------------------------------------------- backend dispatch ----
def backend(bus):
    try:
        r = bus.call_sync("org.freedesktop.DBus", "/org/freedesktop/DBus", "org.freedesktop.DBus", "NameHasOwner",
                          GLib.Variant("(s)", (MUTTER[0],)), GLib.VariantType("(b)"), Gio.DBusCallFlags.NONE, 2000, None)
        if r.unpack()[0]:
            return "mutter"
    except GLib.Error:
        pass
    if shutil.which("kscreen-doctor"):
        return "kwin"
    raise RuntimeError("no supported display backend (need GNOME/Mutter or KDE with kscreen-doctor)")


def reconcile(bus, cfg, force_want=None):
    """Make the display match the dongle state. Idempotent. Returns a status dict."""
    present = dongle_present(cfg) if force_want is None else (force_want == "extend")
    if backend(bus) == "kwin":
        return reconcile_kwin(cfg, present)
    return reconcile_mutter(bus, cfg, present)


def display_status(bus):
    """(backend, connected outputs, active outputs)"""
    be = backend(bus)
    if be == "kwin":
        outs = [o for o in kscreen_outputs() if o.get("connected")]
        return be, [o["name"] for o in outs], [o["name"] for o in outs if o.get("enabled")]
    _s, mons, lms = mutter_state(bus)
    return be, [m[0][0] for m in mons], [m[0] for lm in lms for m in lm[5]]


# ------------------------------------------------- device / monitor lists ----
def _rd(path):
    try:
        with open(path) as f:
            return f.read().strip()
    except OSError:
        return ""


def list_usb_devices():
    """[(vendor, product, name)] of attached USB devices, hubs and root hubs excluded."""
    seen = {}
    for d in sorted(glob.glob("/sys/bus/usb/devices/*")):
        v, p = _rd(d + "/idVendor"), _rd(d + "/idProduct")
        if not v or v == "1d6b" or _rd(d + "/bDeviceClass") == "09":
            continue
        name = " ".join(x for x in (_rd(d + "/manufacturer"), _rd(d + "/product")) if x) or "USB device"
        seen.setdefault((v, p), name)
    return [(v, p, n) for (v, p), n in seen.items()]


def list_monitors(bus):
    """[(key, label)] of connected monitors. key is 'builtin' for the laptop panel, else the connector."""
    if backend(bus) == "kwin":
        return list_monitors_kwin()
    _s, monitors, _l = mutter_state(bus)
    out = []
    for m in monitors:
        conn = m[0][0]
        name = m[2].get("display-name", conn)
        out.append(("builtin" if m[2].get("is-builtin") else conn, f"{name} ({conn})"))
    return out


def save_cfg(updates):
    os.makedirs(CFG_DIR, exist_ok=True)
    try:
        with open(CFG_FILE) as f:
            cur = json.load(f)
    except Exception:
        cur = {}
    for old in ("vendor", "product", "dongle_name"):  # legacy single-dongle keys
        cur.pop(old, None)
    cur.update(updates)
    tmp = CFG_FILE + ".tmp"
    with open(tmp, "w") as f:
        json.dump(cur, f, indent=2)
    os.replace(tmp, CFG_FILE)


# ------------------------------------------------------------------- GUI ----
def run_gui():
    gi.require_version("Gtk", "3.0")
    from gi.repository import Gtk

    bus = Gio.bus_get_sync(Gio.BusType.SESSION, None)
    cfg = load_cfg()

    win = Gtk.Window(title="jankyKVM settings")
    win.set_default_size(460, -1)
    win.set_border_width(16)
    win.connect("destroy", Gtk.main_quit)
    box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=8)
    win.add(box)

    def heading(text):
        l = Gtk.Label(xalign=0)
        l.set_markup(f"<b>{GLib.markup_escape_text(text)}</b>")
        return l

    def hint(text):
        l = Gtk.Label(label=text, xalign=0, wrap=True)
        l.get_style_context().add_class("dim-label")
        return l

    # --- dongle checklist (any ticked device present => extend)
    box.pack_start(heading("Trigger dongles"), False, False, 0)
    box.pack_start(hint("Tick one or more. When ANY ticked device is plugged in, the displays are extended."), False, False, 0)
    scroll = Gtk.ScrolledWindow()
    scroll.set_min_content_height(150)
    scroll.set_shadow_type(Gtk.ShadowType.IN)
    lb = Gtk.ListBox(selection_mode=Gtk.SelectionMode.NONE)
    scroll.add(lb)
    refresh = Gtk.Button(label="Rescan USB devices")
    box.pack_start(scroll, True, True, 0)
    box.pack_start(refresh, False, False, 0)
    rows = []  # (CheckButton, (vendor, product, name))

    def fill_dongles(checked):
        for r in lb.get_children():
            lb.remove(r)
        rows.clear()
        devs = list_usb_devices()
        known = {(v, p) for v, p, _n in devs}
        for d in cfg["dongles"]:  # configured but unplugged: keep them visible
            if (d["vendor"], d["product"]) not in known:
                devs.append((d["vendor"], d["product"], d.get("name", "Dongle") + " — not connected"))
        for v, p, n in devs:
            cb = Gtk.CheckButton(label=f"{n}  [{v}:{p}]")
            cb.set_active((v, p) in checked)
            cb.set_margin_start(6)
            lb.add(cb)
            rows.append((cb, (v, p, n)))
        lb.show_all()

    fill_dongles({(d["vendor"], d["product"]) for d in cfg["dongles"]})
    refresh.connect("clicked", lambda *_: fill_dongles({(v, p) for cb, (v, p, _n) in rows if cb.get_active()}))

    # --- monitor picker
    box.pack_start(heading("Monitor kept ON when the dongle is unplugged"), False, False, 0)
    box.pack_start(hint("The other monitor is switched off. With the dongle plugged in, both are extended."), False, False, 0)
    mon_combo = Gtk.ComboBoxText()
    box.pack_start(mon_combo, False, False, 0)
    mons = list_monitors(bus)
    if not any(k == cfg["keep_on"] for k, _l in mons):
        mons.append((cfg["keep_on"], f"{cfg['keep_on']} — not connected"))
    for i, (k, l) in enumerate(mons):
        mon_combo.append_text(l)
        if k == cfg["keep_on"]:
            mon_combo.set_active(i)
    if mon_combo.get_active() < 0:
        mon_combo.set_active(0)

    # --- master switch
    sw_row = Gtk.Box(spacing=8)
    sw = Gtk.Switch(active=is_enabled(), valign=Gtk.Align.CENTER)
    sw_row.pack_start(Gtk.Label(label="Automatic switching enabled", xalign=0), True, True, 0)
    sw_row.pack_start(sw, False, False, 0)
    box.pack_start(sw_row, False, False, 6)

    status = Gtk.Label(label="", xalign=0)
    box.pack_start(status, False, False, 0)
    btns = Gtk.Box(spacing=6, halign=Gtk.Align.END)
    close = Gtk.Button(label="Close")
    save = Gtk.Button(label="Save")
    save.get_style_context().add_class("suggested-action")
    btns.pack_start(close, False, False, 0)
    btns.pack_start(save, False, False, 0)
    box.pack_start(btns, False, False, 0)
    close.connect("clicked", lambda *_: win.destroy())

    def do_save(*_):
        picked = [{"vendor": v, "product": p, "name": n.replace(" — not connected", "")}
                  for cb, (v, p, n) in rows if cb.get_active()]
        if not picked:
            status.set_text("Tick at least one dongle.")
            return
        keep = mons[mon_combo.get_active()][0]
        save_cfg({"dongles": picked, "keep_on": keep})
        set_enabled(sw.get_active())
        status.set_text("Saved. The running service applies it within a second or two.")

    save.connect("clicked", do_save)
    win.show_all()
    if os.environ.get("DD_GUI_SELFTEST"):
        print("dongles:", [r[1] for r in rows])
        print("monitors:", mons)
        GLib.timeout_add(1500, Gtk.main_quit)
    Gtk.main()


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


# ------------------------------------------------- resume / lock safety ----
RESUME_HOLD_S = 20  # after waking from suspend, leave the displays alone this long
LOCK_RETRY_MS = 5000


def screen_locked(bus):
    """True while the session's lock screen is up. Never reconfigure displays under it: the KDE/GNOME
    lock screens rebuild their windows on every output change, which can eat keyboard focus/typed text."""
    for dest, path, iface in (("org.freedesktop.ScreenSaver", "/ScreenSaver", "org.freedesktop.ScreenSaver"),  # KDE
                              ("org.gnome.ScreenSaver", "/org/gnome/ScreenSaver", "org.gnome.ScreenSaver")):  # GNOME
        try:
            r = bus.call_sync(dest, path, iface, "GetActive", None, GLib.VariantType("(b)"),
                              Gio.DBusCallFlags.NONE, 1500, None)
            return bool(r.unpack()[0])
        except GLib.Error:
            continue
    try:  # fallback: logind's LockedHint on the current session
        sysbus = Gio.bus_get_sync(Gio.BusType.SYSTEM, None)
        r = sysbus.call_sync("org.freedesktop.login1", "/org/freedesktop/login1/session/auto",
                             "org.freedesktop.DBus.Properties", "Get",
                             GLib.Variant("(ss)", ("org.freedesktop.login1.Session", "LockedHint")),
                             GLib.VariantType("(v)"), Gio.DBusCallFlags.NONE, 1500, None)
        return bool(r.unpack()[0])
    except GLib.Error:
        return False


def defer_ms(now, hold_until, sleeping, locked):
    """How long to postpone a reconcile (ms), or 0 to go ahead."""
    if sleeping:
        return 5000
    if now < hold_until:
        return int((hold_until - now) * 1000) + 500
    if locked:
        return LOCK_RETRY_MS
    return 0


class Daemon:
    def __init__(self):
        self.bus = Gio.bus_get_sync(Gio.BusType.SESSION, None)
        self.cfg = load_cfg()
        self.loop = GLib.MainLoop()
        self.last = {"dongle": None, "external_connected": None, "action": "none"}
        self.rev = 1
        self.pending = None
        self.sleeping = False
        self.hold_until = 0.0
        self.applying = False
        self.udev = None
        self._build_tray()
        self._watch_flag()
        self._watch_udev()
        self._watch_mutter()
        self._watch_sleep()
        self.schedule(200)

    # ---- reconcile plumbing
    def schedule(self, ms=1500):
        if self.pending:
            GLib.source_remove(self.pending)
        self.pending = GLib.timeout_add(ms, self._run)

    def _watch_sleep(self):
        """Hold off while suspending and for a while after resume (USB devices re-enumerate, outputs flap)."""
        try:
            self.sysbus = Gio.bus_get_sync(Gio.BusType.SYSTEM, None)
            self.sysbus.signal_subscribe("org.freedesktop.login1", "org.freedesktop.login1.Manager", "PrepareForSleep",
                                         "/org/freedesktop/login1", None, Gio.DBusSignalFlags.NONE, self._on_sleep)
        except GLib.Error as e:
            log("cannot watch logind sleep signal:", e)

    def _on_sleep(self, conn, sender, path, iface, signal, params):
        going = params.unpack()[0]
        if going:
            self.sleeping = True
            log("suspending: display changes paused")
        else:
            self.sleeping = False
            self.hold_until = time.monotonic() + RESUME_HOLD_S
            log(f"resumed: no display changes for {RESUME_HOLD_S}s and not while the screen is locked")
            self.schedule(RESUME_HOLD_S * 1000 + 500)

    def _run(self):
        self.pending = None
        self.cfg = load_cfg()
        if is_enabled():
            wait = defer_ms(time.monotonic(), self.hold_until, self.sleeping, screen_locked(self.bus))
            if wait:
                log(f"deferring display sync {wait / 1000:.1f}s (resume settling or screen locked)")
                self.schedule(wait)
                return False
            self.applying = True
            try:
                st = reconcile(self.bus, self.cfg)
                self.last = st
                if st["action"] != "none":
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
            (5, {"label": GLib.Variant("s", "Settings…"), "enabled": GLib.Variant("b", True)}),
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
        elif item == 5:
            subprocess.Popen([sys.executable, os.path.abspath(sys.argv[0]), "gui"])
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
        log("running; dongles", [f"{d['vendor']}:{d['product']}" for d in self.cfg["dongles"]], "| enabled:", is_enabled())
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
        print("dongles:", ", ".join(f"{d['vendor']}:{d['product']} ({d.get('name', '')})" for d in cfg["dongles"]),
              "->", "PRESENT" if dongle_present(cfg) else "absent")
        print("keep on when unplugged:", cfg["keep_on"])
        bus = Gio.bus_get_sync(Gio.BusType.SESSION, None)
        be, connected, active = display_status(bus)
        print("backend:", be)
        print("connected monitors:", connected)
        print("active outputs:", active)
    elif cmd in ("gui", "settings"):
        run_gui()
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
        print("usage: dongle-display [run|gui|status|enable|disable|toggle|apply [extend|solo]]")
        return 2
    return 0


if __name__ == "__main__":
    sys.exit(cli(sys.argv[1:]))
