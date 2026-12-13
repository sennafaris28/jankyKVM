// jankyKVM for macOS (12+): menu-bar app, no third-party deps.
//
// Dongle present  -> external display(s) enabled (extended)
// Dongle absent   -> only the screen picked in Settings stays on (default: built-in)
// Toggle OFF      -> hands-off
//
// Build: swiftc -O JankyKVM.swift -o JankyKVM        (needs Xcode Command Line Tools)
// CLI:   JankyKVM status|enable|disable|toggle|apply   (no args = run the menu-bar app)
//
// NOTE: macOS has no public API to switch a display off. This uses the private
// CGSConfigureDisplayEnabled (same call the `displayplacer` tool uses). It can break in a macOS update.

import Cocoa
import CoreGraphics
import Darwin
import IOKit

@_silgen_name("CGSConfigureDisplayEnabled")
func CGSConfigureDisplayEnabled(_ config: CGDisplayConfigRef?, _ display: CGDirectDisplayID, _ enable: Bool) -> CGError

let supportDir = FileManager.default.homeDirectoryForCurrentUser
    .appendingPathComponent("Library/Application Support/JankyKVM")
let flagURL = supportDir.appendingPathComponent("disabled")  // exists => OFF
let knownURL = supportDir.appendingPathComponent("known-displays.json")
let cfgURL = supportDir.appendingPathComponent("config.json")

struct Dongle: Codable, Equatable {
    var vendor: String  // hex, no 0x
    var product: String
    var name: String
}

/// Edited through the Settings window (menu bar icon -> Settings…).
struct Cfg: Codable {
    // any ONE of these being plugged in counts as "dongle present" (OR)
    var dongles = [Dongle(vendor: "3554", product: "f58a", name: "Compx VXE NordicMouse 1K Dongle")]
    var keep_on = "builtin"  // screen left ON when all dongles are unplugged: "builtin" or a display UUID

    enum CodingKeys: String, CodingKey { case dongles, keep_on, vendor, product, dongle_name }
    init() {}
    init(from d: Decoder) throws {
        let c = try d.container(keyedBy: CodingKeys.self)
        keep_on = try c.decodeIfPresent(String.self, forKey: .keep_on) ?? "builtin"
        if let ds = try c.decodeIfPresent([Dongle].self, forKey: .dongles) {
            dongles = ds
        } else if let v = try c.decodeIfPresent(String.self, forKey: .vendor) {  // old single-dongle config
            dongles = [Dongle(vendor: v, product: try c.decodeIfPresent(String.self, forKey: .product) ?? "",
                              name: try c.decodeIfPresent(String.self, forKey: .dongle_name) ?? "Dongle")]
        }
    }
    func encode(to e: Encoder) throws {
        var c = e.container(keyedBy: CodingKeys.self)
        try c.encode(dongles, forKey: .dongles)
        try c.encode(keep_on, forKey: .keep_on)
    }
}

func loadCfg() -> Cfg {
    guard let d = try? Data(contentsOf: cfgURL), let c = try? JSONDecoder().decode(Cfg.self, from: d) else { return Cfg() }
    return c
}

func saveCfg(_ c: Cfg) {
    try? FileManager.default.createDirectory(at: supportDir, withIntermediateDirectories: true)
    let e = JSONEncoder()
    e.outputFormatting = .prettyPrinted
    try? e.encode(c).write(to: cfgURL)
}

func isEnabled() -> Bool { !FileManager.default.fileExists(atPath: flagURL.path) }

func setEnabled(_ on: Bool) {
    try? FileManager.default.createDirectory(at: supportDir, withIntermediateDirectories: true)
    if on { try? FileManager.default.removeItem(at: flagURL) }
    else { FileManager.default.createFile(atPath: flagURL.path, contents: nil) }
}

// MARK: dongle detection (IOKit)

func usbMatch(_ d: Dongle) -> CFDictionary {
    let m = IOServiceMatching("IOUSBHostDevice") as NSMutableDictionary
    m["idVendor"] = Int(d.vendor, radix: 16) ?? 0
    m["idProduct"] = Int(d.product, radix: 16) ?? 0
    return m
}

/// True if ANY configured dongle is attached.
func donglePresent() -> Bool {
    for d in loadCfg().dongles {
        var it: io_iterator_t = 0
        guard IOServiceGetMatchingServices(kIOMainPortDefault, usbMatch(d), &it) == KERN_SUCCESS else { continue }
        defer { IOObjectRelease(it) }
        let svc = IOIteratorNext(it)
        if svc != 0 { IOObjectRelease(svc); return true }
    }
    return false
}

/// Attached USB devices for the Settings picker (hubs excluded).
func listUSB() -> [(v: String, p: String, name: String)] {
    var out: [(v: String, p: String, name: String)] = []
    var seen = Set<String>()
    var it: io_iterator_t = 0
    guard IOServiceGetMatchingServices(kIOMainPortDefault, IOServiceMatching("IOUSBHostDevice"), &it) == KERN_SUCCESS else { return [] }
    defer { IOObjectRelease(it) }
    var s = IOIteratorNext(it)
    while s != 0 {
        var props: Unmanaged<CFMutableDictionary>?
        if IORegistryEntryCreateCFProperties(s, &props, kCFAllocatorDefault, 0) == KERN_SUCCESS,
           let d = props?.takeRetainedValue() as? [String: Any] {
            let v = d["idVendor"] as? Int ?? 0, p = d["idProduct"] as? Int ?? 0, cls = d["bDeviceClass"] as? Int ?? 0
            let name = d["USB Product Name"] as? String ?? d["kUSBProductString"] as? String ?? "USB device"
            let key = String(format: "%04x:%04x", v, p)
            if v != 0, cls != 9, !seen.contains(key) {
                seen.insert(key)
                out.append((String(format: "%04x", v), String(format: "%04x", p), name))
            }
        }
        IOObjectRelease(s)
        s = IOIteratorNext(it)
    }
    return out
}

// MARK: displays

func displayList(online: Bool) -> [CGDirectDisplayID] {
    var ids = [CGDirectDisplayID](repeating: 0, count: 16)
    var n: UInt32 = 0
    let err = online ? CGGetOnlineDisplayList(16, &ids, &n) : CGGetActiveDisplayList(16, &ids, &n)
    return err == .success ? Array(ids.prefix(Int(n))) : []
}

func loadKnown() -> Set<UInt32> {
    guard let d = try? Data(contentsOf: knownURL), let a = try? JSONDecoder().decode([UInt32].self, from: d) else { return [] }
    return Set(a)
}

func saveKnown(_ s: Set<UInt32>) {
    try? FileManager.default.createDirectory(at: supportDir, withIntermediateDirectories: true)
    try? JSONEncoder().encode(Array(s)).write(to: knownURL)
}

var lastAttempt: (key: String, at: Date)? = nil

/// Idempotent. Returns a short human-readable result.
func reconcile() -> String {
    let present = donglePresent()
    let active = Set(displayList(online: false))
    let online = displayList(online: true)

    // every display we have ever seen (a disabled display may vanish from the online list)
    var known = loadKnown()
    for d in online { known.insert(d) }
    for d in active { known.insert(d) }
    saveKnown(known)

    var toEnable: [CGDirectDisplayID] = []
    var toDisable: [CGDirectDisplayID] = []
    let label: String
    if present {
        toEnable = Array(known.subtracting(active))  // bring everything back: extended
        label = "extended"
    } else {
        guard let keeper = resolveKeeper(loadCfg().keep_on, pool: known) else { return "no keeper display found; left alone" }
        if !active.contains(keeper) {
            toEnable = [keeper]  // phase 1: turn the keeper on FIRST; the others go off on the next pass
        } else {
            toDisable = Array(active.subtracting([keeper]))
        }
        label = "only \(CGDisplayIsBuiltin(keeper) != 0 ? "built-in" : "external") display"
    }
    if toEnable.isEmpty && toDisable.isEmpty { return "none" }

    // Don't hammer the API if the same attempt just failed to change anything
    let key = "\(present):\(toEnable.sorted()):\(toDisable.sorted())"
    if let l = lastAttempt, l.key == key, Date().timeIntervalSince(l.at) < 10 { return "none" }
    lastAttempt = (key, Date())

    var cfg: CGDisplayConfigRef?
    guard CGBeginDisplayConfiguration(&cfg) == .success else { return "begin config failed" }
    for d in toEnable { _ = CGSConfigureDisplayEnabled(cfg, d, true) }
    for d in toDisable { _ = CGSConfigureDisplayEnabled(cfg, d, false) }
    if CGCompleteDisplayConfiguration(cfg, .forSession) != .success {
        CGCancelDisplayConfiguration(cfg)
        return "apply failed"
    }
    return label
}

/// Stable per-display UUID (CGDirectDisplayIDs can change between reboots).
func displayUUID(_ id: CGDirectDisplayID) -> String {
    guard let u = CGDisplayCreateUUIDFromDisplayID(id)?.takeRetainedValue(), let s = CFUUIDCreateString(nil, u) else { return "id-\(id)" }
    return s as String
}

func resolveKeeper(_ key: String, pool: Set<CGDirectDisplayID>) -> CGDirectDisplayID? {
    let main = CGMainDisplayID()
    let builtin = pool.first { CGDisplayIsBuiltin($0) != 0 } ?? (pool.contains(main) ? main : pool.sorted().first)  // desktop Mac: main display
    if key == "builtin" { return builtin }
    return pool.first { displayUUID($0) == key } ?? builtin
}

func displayName(_ id: CGDirectDisplayID) -> String {
    if CGDisplayIsBuiltin(id) != 0 { return "Built-in display" }
    let key = NSDeviceDescriptionKey("NSScreenNumber")
    let n = NSScreen.screens.first { ($0.deviceDescription[key] as? NSNumber)?.uint32Value == id }?.localizedName
    return n ?? "External display (\(id))"
}

/// [(key stored in config, label shown)] for the Settings picker.
func monitorChoices() -> [(key: String, label: String)] {
    let ids = Set(displayList(online: true)).union(loadKnown()).union(displayList(online: false))
    return ids.sorted().map { (CGDisplayIsBuiltin($0) != 0 ? "builtin" : displayUUID($0), displayName($0)) }
}

// MARK: settings window

final class FlippedView: NSView { override var isFlipped: Bool { true } }

final class SettingsController: NSObject {
    static let H: CGFloat = 410
    let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 480, height: SettingsController.H),
                          styleMask: [.titled, .closable], backing: .buffered, defer: false)
    let scroll = NSScrollView()
    let listView = FlippedView()
    var checks: [NSButton] = []
    let monMenu = NSPopUpButton(frame: .zero, pullsDown: false)
    let enableBox = NSButton(checkboxWithTitle: "Automatic switching enabled", target: nil, action: nil)
    let status = NSTextField(labelWithString: "")
    var usb: [(v: String, p: String, name: String)] = []
    var mons: [(key: String, label: String)] = []
    let onSaved: () -> Void

    init(onSaved: @escaping () -> Void) {
        self.onSaved = onSaved
        super.init()
        let H = SettingsController.H
        window.title = "jankyKVM settings"
        window.isReleasedWhenClosed = false
        let v = window.contentView!
        func label(_ t: String, top: CGFloat, bold: Bool) {
            let l = NSTextField(labelWithString: t)
            l.font = bold ? .boldSystemFont(ofSize: 13) : .systemFont(ofSize: 11)
            l.textColor = bold ? .labelColor : .secondaryLabelColor
            l.frame = NSRect(x: 20, y: H - top - 18, width: 440, height: 18)
            v.addSubview(l)
        }
        label("Trigger dongles", top: 16, bold: true)
        label("Tick one or more. When ANY ticked device is plugged in, the displays are extended.", top: 36, bold: false)
        scroll.frame = NSRect(x: 20, y: H - 62 - 120, width: 440, height: 120)
        scroll.hasVerticalScroller = true
        scroll.borderType = .bezelBorder
        scroll.documentView = listView
        v.addSubview(scroll)
        let rescan = NSButton(title: "Rescan USB devices", target: self, action: #selector(rescan))
        rescan.frame = NSRect(x: 20, y: H - 190 - 26, width: 160, height: 26)
        v.addSubview(rescan)

        label("Screen kept ON when the dongles are unplugged", top: 232, bold: true)
        label("The other screen is switched off. With a dongle plugged in, both are extended.", top: 252, bold: false)
        monMenu.frame = NSRect(x: 20, y: H - 278 - 26, width: 440, height: 26)
        v.addSubview(monMenu)

        enableBox.frame = NSRect(x: 20, y: H - 322 - 22, width: 440, height: 22)
        v.addSubview(enableBox)
        status.frame = NSRect(x: 20, y: H - 356 - 18, width: 440, height: 18)
        status.textColor = .secondaryLabelColor
        v.addSubview(status)

        let save = NSButton(title: "Save", target: self, action: #selector(save))
        save.keyEquivalent = "\r"
        save.frame = NSRect(x: 296, y: 16, width: 84, height: 30)
        let close = NSButton(title: "Close", target: self, action: #selector(closeWin))
        close.frame = NSRect(x: 386, y: 16, width: 74, height: 30)
        v.addSubview(save)
        v.addSubview(close)
    }

    func show() {
        reload(checked: Set(loadCfg().dongles.map { "\($0.vendor):\($0.product)" }))
        window.center()
        NSApp.activate(ignoringOtherApps: true)
        window.makeKeyAndOrderFront(nil)
    }

    func reload(checked: Set<String>) {
        let c = loadCfg()
        usb = listUSB()
        for d in c.dongles where !usb.contains(where: { $0.v == d.vendor && $0.p == d.product }) {
            usb.append((d.vendor, d.product, d.name + " (not connected)"))  // configured but unplugged: keep visible
        }
        listView.subviews.forEach { $0.removeFromSuperview() }
        checks = []
        let rowH: CGFloat = 24
        for (i, d) in usb.enumerated() {
            let b = NSButton(checkboxWithTitle: "\(d.name)  [\(d.v):\(d.p)]", target: nil, action: nil)
            b.state = checked.contains("\(d.v):\(d.p)") ? .on : .off
            b.frame = NSRect(x: 6, y: CGFloat(i) * rowH + 2, width: 410, height: 20)
            listView.addSubview(b)
            checks.append(b)
        }
        listView.frame = NSRect(x: 0, y: 0, width: 420, height: max(CGFloat(usb.count) * rowH + 4, 116))

        mons = monitorChoices()
        if !mons.contains(where: { $0.key == c.keep_on }) { mons.append((c.keep_on, "\(c.keep_on) (not connected)")) }
        monMenu.removeAllItems()
        for m in mons { monMenu.addItem(withTitle: m.label) }
        monMenu.selectItem(at: mons.firstIndex { $0.key == c.keep_on } ?? 0)
        enableBox.state = isEnabled() ? .on : .off
        status.stringValue = ""
    }

    @objc func rescan() {
        var now = Set<String>()
        for (i, b) in checks.enumerated() where b.state == .on { now.insert("\(usb[i].v):\(usb[i].p)") }
        reload(checked: now)
    }

    @objc func save() {
        var c = Cfg()
        c.dongles = checks.enumerated().filter { $0.element.state == .on }.map {
            Dongle(vendor: usb[$0.offset].v, product: usb[$0.offset].p,
                   name: usb[$0.offset].name.replacingOccurrences(of: " (not connected)", with: ""))
        }
        if c.dongles.isEmpty { status.stringValue = "Tick at least one dongle."; return }
        c.keep_on = mons[monMenu.indexOfSelectedItem].key
        saveCfg(c)
        setEnabled(enableBox.state == .on)
        status.stringValue = "Saved."
        onSaved()
    }

    @objc func closeWin() { window.close() }
}

// MARK: menu-bar app

final class App: NSObject, NSApplicationDelegate {
    let item = NSStatusBar.system.statusItem(withLength: NSStatusItem.squareLength)
    let menu = NSMenu()
    var timer: Timer?
    var lastEnabled: Bool? = nil
    var lastResult = "starting"
    var usbPort: IONotificationPortRef?

    func applicationDidFinishLaunching(_ n: Notification) {
        item.menu = menu
        watchUSB()
        CGDisplayRegisterReconfigurationCallback({ _, _, ref in
            let me = Unmanaged<App>.fromOpaque(ref!).takeUnretainedValue()
            DispatchQueue.main.async { me.schedule(0.5) }
        }, Unmanaged.passUnretained(self).toOpaque())
        Timer.scheduledTimer(withTimeInterval: 2, repeats: true) { [weak self] _ in  // pick up CLI toggles
            guard let s = self, isEnabled() != s.lastEnabled else { return }
            s.schedule(0.2)
        }
        schedule(0.2)
    }

    func watchUSB() {
        let port = IONotificationPortCreate(kIOMainPortDefault)
        usbPort = port
        CFRunLoopAddSource(CFRunLoopGetMain(), IONotificationPortGetRunLoopSource(port).takeUnretainedValue(), .defaultMode)
        let cb: IOServiceMatchingCallback = { ref, iterator in
            var s = IOIteratorNext(iterator)
            while s != 0 { IOObjectRelease(s); s = IOIteratorNext(iterator) }  // drain = re-arm
            Unmanaged<App>.fromOpaque(ref!).takeUnretainedValue().schedule(1.5)
        }
        for name in [kIOFirstMatchNotification, kIOTerminatedNotification] {
            var it: io_iterator_t = 0
            // match ANY usb device (not just the configured dongle) so changing the dongle in Settings needs no restart
            IOServiceAddMatchingNotification(port, name, IOServiceMatching("IOUSBHostDevice"), cb, Unmanaged.passUnretained(self).toOpaque(), &it)
            var s = IOIteratorNext(it)
            while s != 0 { IOObjectRelease(s); s = IOIteratorNext(it) }
        }
    }

    func schedule(_ after: TimeInterval) {  // debounce
        timer?.invalidate()
        timer = Timer.scheduledTimer(withTimeInterval: after, repeats: false) { [weak self] _ in self?.run() }
    }

    func run() {
        if isEnabled() {
            lastResult = reconcile()
        } else {
            lastResult = "paused"
        }
        rebuild()
    }

    func rebuild() {
        let on = isEnabled()
        lastEnabled = on
        let sym = on ? "rectangle.on.rectangle" : "rectangle"
        let img = NSImage(systemSymbolName: sym, accessibilityDescription: "jankyKVM")
        img?.isTemplate = true
        item.button?.image = img
        item.button?.toolTip = on ? "jankyKVM: ON (auto)" : "jankyKVM: OFF (manual)"

        menu.removeAllItems()
        let t = NSMenuItem(title: (on ? "✔ " : "✖ ") + "Auto-extend with dongle: " + (on ? "ON" : "OFF"),
                           action: #selector(toggle), keyEquivalent: "")
        t.target = self
        menu.addItem(t)
        let a = NSMenuItem(title: "Apply now", action: #selector(applyNow), keyEquivalent: "")
        a.target = self
        a.isEnabled = on
        menu.addItem(a)
        let info = NSMenuItem(title: "dongle: \(donglePresent() ? "yes" : "no") | last: \(lastResult)", action: nil, keyEquivalent: "")
        info.isEnabled = false
        menu.addItem(info)
        let s = NSMenuItem(title: "Settings…", action: #selector(openSettings), keyEquivalent: ",")
        s.target = self
        menu.addItem(s)
        menu.addItem(.separator())
        let q = NSMenuItem(title: "Quit", action: #selector(quit), keyEquivalent: "q")
        q.target = self
        menu.addItem(q)
    }

    var settings: SettingsController?
    @objc func openSettings() {
        if settings == nil { settings = SettingsController { [weak self] in self?.schedule(0.2) } }
        settings?.show()
    }

    @objc func toggle() { setEnabled(!isEnabled()); schedule(0.1) }
    @objc func applyNow() { schedule(0.1) }
    @objc func quit() { NSApp.terminate(nil) }
}

// MARK: entry point

let cmd = CommandLine.arguments.dropFirst().first ?? "run"
switch cmd {
case "status":
    print("auto-extend:", isEnabled() ? "ON" : "OFF")
    let c = loadCfg()
    print("dongles:", c.dongles.map { "\($0.vendor):\($0.product) (\($0.name))" }.joined(separator: ", "),
          "->", donglePresent() ? "PRESENT" : "absent")
    print("keep on when unplugged:", c.keep_on)
    print("active displays:", displayList(online: false).map { CGDisplayIsBuiltin($0) != 0 ? "built-in" : "external(\($0))" })
case "enable": setEnabled(true); print("enabled (running app picks it up within ~2s)")
case "disable": setEnabled(false); print("disabled: displays left alone")
case "toggle": setEnabled(!isEnabled()); print("now", isEnabled() ? "ON" : "OFF")
case "apply": print(reconcile())
case "restore":  // force every known external back on (used by uninstall)
    let off = loadKnown().subtracting(Set(displayList(online: false)))
    var cfg: CGDisplayConfigRef?
    if !off.isEmpty, CGBeginDisplayConfiguration(&cfg) == .success {
        for d in off { _ = CGSConfigureDisplayEnabled(cfg, d, true) }
        if CGCompleteDisplayConfiguration(cfg, .forSession) != .success { CGCancelDisplayConfiguration(cfg) }
    }
    print("restored \(off.count) display(s)")
default:
    // single instance
    try? FileManager.default.createDirectory(at: supportDir, withIntermediateDirectories: true)
    let fd = open(supportDir.appendingPathComponent("lock").path, O_CREAT | O_RDWR, 0o644)
    if flock(fd, LOCK_EX | LOCK_NB) != 0 { print("already running"); exit(0) }
    let app = NSApplication.shared
    let delegate = App()
    app.delegate = delegate
    app.setActivationPolicy(.accessory)  // menu-bar only, no Dock icon
    app.run()
}
