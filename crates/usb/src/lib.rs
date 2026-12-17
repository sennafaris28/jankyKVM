//! USB device enumeration + hotplug.
//!
//! [`UsbWatcher`] is the seam the daemon/GUI/soak harness depend on. The real
//! implementation ([`NusbWatcher`]) is backed by `nusb`, which provides hotplug on
//! Linux (udev netlink multicast group, no root), Windows (CfgMgr notifications)
//! and macOS (IOKit) without libusb or an async runtime. [`MockUsbWatcher`] feeds
//! scripted events for tests and the soak harness.
//!
//! The watcher is blocking by design: the daemon runs it on one dedicated thread
//! and forwards events over a channel.

use std::collections::HashMap;
use std::fmt;

use jankykvm_core::usb::{UsbDevice, UsbEvent};

mod mock;
pub use mock::MockUsbWatcher;

/// Error from the USB layer. Carries a human message; the OS error is folded in.
#[derive(Debug)]
pub struct UsbError(String);

impl fmt::Display for UsbError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for UsbError {}

impl UsbError {
    fn ctx(what: &str, e: impl fmt::Display) -> Self {
        UsbError(format!("{what}: {e}"))
    }
}

/// Live view of connected USB devices plus a blocking event stream.
pub trait UsbWatcher {
    /// Devices currently believed connected, sorted by physical location.
    fn devices(&self) -> Vec<UsbDevice>;

    /// Block until the next connect/disconnect. `Ok(None)` means the source ended
    /// (mock exhausted, or the OS watch closed) and the caller should stop.
    fn next_event(&mut self) -> Result<Option<UsbEvent>, UsbError>;
}

/// One-shot snapshot of connected devices, sorted by location. No watch is created.
pub fn list_devices() -> Result<Vec<UsbDevice>, UsbError> {
    use nusb::MaybeFuture;
    let iter = nusb::list_devices()
        .wait()
        .map_err(|e| UsbError::ctx("listing USB devices", e))?;
    let mut v: Vec<UsbDevice> = iter.map(|d| convert(&d)).collect();
    sort_by_location(&mut v);
    Ok(v)
}

fn sort_by_location(v: &mut [UsbDevice]) {
    v.sort_by(|a, b| {
        (a.bus.as_str(), &a.port_chain, a.address).cmp(&(b.bus.as_str(), &b.port_chain, b.address))
    });
}

/// Map nusb's `DeviceInfo` into the OS-neutral core type.
fn convert(d: &nusb::DeviceInfo) -> UsbDevice {
    UsbDevice {
        vid: d.vendor_id(),
        pid: d.product_id(),
        serial: d.serial_number().map(str::to_owned),
        manufacturer: d.manufacturer_string().map(str::to_owned),
        product: d.product_string().map(str::to_owned),
        bus: d.bus_id().to_owned(),
        port_chain: d.port_chain().to_vec(),
        address: d.device_address(),
        class: d.class(),
        interface_classes: d.interfaces().map(|i| i.class()).collect(),
    }
}

/// Real watcher backed by `nusb::watch_devices`.
pub struct NusbWatcher {
    known: HashMap<nusb::DeviceId, UsbDevice>,
    events: futures_lite::stream::BlockOn<nusb::hotplug::HotplugWatch>,
}

impl NusbWatcher {
    /// Start watching. Per nusb's docs the watch is created *before* listing, so a
    /// device plugged in between the two calls is not missed (it may be reported
    /// twice; duplicates are suppressed in `next_event`).
    pub fn new() -> Result<Self, UsbError> {
        use nusb::MaybeFuture;
        let watch =
            nusb::watch_devices().map_err(|e| UsbError::ctx("starting USB hotplug watch", e))?;
        let list = nusb::list_devices()
            .wait()
            .map_err(|e| UsbError::ctx("listing USB devices", e))?;
        let known = list.map(|d| (d.id(), convert(&d))).collect();
        Ok(Self {
            known,
            events: futures_lite::stream::block_on(watch),
        })
    }
}

impl UsbWatcher for NusbWatcher {
    fn devices(&self) -> Vec<UsbDevice> {
        let mut v: Vec<UsbDevice> = self.known.values().cloned().collect();
        sort_by_location(&mut v);
        v
    }

    fn next_event(&mut self) -> Result<Option<UsbEvent>, UsbError> {
        loop {
            match self.events.next() {
                None => return Ok(None),
                Some(nusb::hotplug::HotplugEvent::Connected(info)) => {
                    let dev = convert(&info);
                    // Already known with identical info = the watch/list race; skip it.
                    if self.known.get(&info.id()) == Some(&dev) {
                        continue;
                    }
                    self.known.insert(info.id(), dev.clone());
                    return Ok(Some(UsbEvent::Connected(dev)));
                }
                Some(nusb::hotplug::HotplugEvent::Disconnected(id)) => {
                    // Unknown id = connected and gone before we could enumerate it.
                    // Nothing useful to report (no VID:PID), so drop it.
                    if let Some(dev) = self.known.remove(&id) {
                        return Ok(Some(UsbEvent::Disconnected(dev)));
                    }
                }
            }
        }
    }
}
