// jankyKVM for macOS (12+): menu-bar app, no third-party deps.
//
// Dongle present  -> external display(s) enabled (extended)
// Dongle absent   -> external display(s) disabled, built-in only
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

let VID = 0x3554  // Compx VXE NordicMouse 1K Dongle
let PID = 0xF58A

let supportDir = FileManager.default.homeDirectoryForCurrentUser
    .appendingPathComponent("Library/Application Support/JankyKVM")
let flagURL = supportDir.appendingPathComponent("disabled")  // exists => OFF
let knownURL = supportDir.appendingPathComponent("known-externals.json")

func isEnabled() -> Bool { !FileManager.default.fileExists(atPath: flagURL.path) }

func setEnabled(_ on: Bool) {
    try? FileManager.default.createDirectory(at: supportDir, withIntermediateDirectories: true)
    if on { try? FileManager.default.removeItem(at: flagURL) }
    else { FileManager.default.createFile(atPath: flagURL.path, contents: nil) }
}

// MARK: dongle detection (IOKit)

func usbMatch() -> CFDictionary {
    let m = IOServiceMatching("IOUSBHostDevice") as NSMutableDictionary
    m["idVendor"] = VID
    m["idProduct"] = PID
    return m
}

func donglePresent() -> Bool {
    var it: io_iterator_t = 0
    guard IOServiceGetMatchingServices(kIOMainPortDefault, usbMatch(), &it) == KERN_SUCCESS else { return false }
    defer { IOObjectRelease(it) }
    let svc = IOIteratorNext(it)
    if svc != 0 { IOObjectRelease(svc); return true }
    return false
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

    var known = loadKnown()
    for d in online where CGDisplayIsBuiltin(d) == 0 { known.insert(d) }
    saveKnown(known)

    // Safety: never touch anything unless the built-in panel is currently live
    guard active.contains(where: { CGDisplayIsBuiltin($0) != 0 }) else { return "no active built-in display; left alone" }

    let activeExternals = active.filter { CGDisplayIsBuiltin($0) == 0 }
    let targets: [CGDirectDisplayID]
    if present { targets = Array(known.subtracting(active)) } else { targets = Array(activeExternals) }
    if targets.isEmpty { return "none" }

    // Don't hammer the API if the same attempt just failed to change anything
    let key = "\(present):\(targets.sorted())"
    if let l = lastAttempt, l.key == key, Date().timeIntervalSince(l.at) < 10 { return "none" }
    lastAttempt = (key, Date())

    var cfg: CGDisplayConfigRef?
    guard CGBeginDisplayConfiguration(&cfg) == .success else { return "begin config failed" }
    for d in targets { _ = CGSConfigureDisplayEnabled(cfg, d, present) }
    if CGCompleteDisplayConfiguration(cfg, .forSession) != .success {
        CGCancelDisplayConfiguration(cfg)
        return "apply failed"
    }
    return present ? "extended" : "built-in only"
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
            IOServiceAddMatchingNotification(port, name, usbMatch(), cb, Unmanaged.passUnretained(self).toOpaque(), &it)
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
        menu.addItem(.separator())
        let q = NSMenuItem(title: "Quit", action: #selector(quit), keyEquivalent: "q")
        q.target = self
        menu.addItem(q)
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
    print(String(format: "dongle %04x:%04x:", VID, PID), donglePresent() ? "PRESENT" : "absent")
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
