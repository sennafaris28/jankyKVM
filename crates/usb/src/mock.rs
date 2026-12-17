//! Scripted watcher for tests and the soak harness. No OS access.

use std::collections::{BTreeMap, VecDeque};

use jankykvm_core::usb::{UsbDevice, UsbEvent};

use crate::{UsbError, UsbWatcher};

/// Replays a queue of events and keeps the same live view a real watcher would.
#[derive(Default)]
pub struct MockUsbWatcher {
    known: BTreeMap<(String, Vec<u8>, u8), UsbDevice>,
    queue: VecDeque<UsbEvent>,
    /// When the queue is empty, block on this (soak harness: paced events).
    feed: Option<std::sync::mpsc::Receiver<UsbEvent>>,
}

impl MockUsbWatcher {
    /// Start with `initial` devices connected.
    pub fn new(initial: impl IntoIterator<Item = UsbDevice>) -> Self {
        let mut m = Self::default();
        for d in initial {
            m.known.insert(key(&d), d);
        }
        m
    }

    /// Like `new`, but once the queue is empty `next_event` blocks on `feed`
    /// (and returns `Ok(None)` when its sender is dropped).
    pub fn with_feed(
        initial: impl IntoIterator<Item = UsbDevice>,
        feed: std::sync::mpsc::Receiver<UsbEvent>,
    ) -> Self {
        let mut m = Self::new(initial);
        m.feed = Some(feed);
        m
    }

    /// Queue an event to be returned by a later `next_event`.
    pub fn push(&mut self, ev: UsbEvent) {
        self.queue.push_back(ev);
    }

    /// Events still queued.
    pub fn pending(&self) -> usize {
        self.queue.len()
    }
}

fn key(d: &UsbDevice) -> (String, Vec<u8>, u8) {
    (d.bus.clone(), d.port_chain.clone(), d.address)
}

impl UsbWatcher for MockUsbWatcher {
    fn devices(&self) -> Vec<UsbDevice> {
        self.known.values().cloned().collect()
    }

    fn next_event(&mut self) -> Result<Option<UsbEvent>, UsbError> {
        let Some(ev) = self
            .queue
            .pop_front()
            .or_else(|| self.feed.as_ref().and_then(|f| f.recv().ok()))
        else {
            return Ok(None);
        };
        match &ev {
            UsbEvent::Connected(d) => {
                self.known.insert(key(d), d.clone());
            }
            UsbEvent::Disconnected(d) => {
                self.known.remove(&key(d));
            }
        }
        Ok(Some(ev))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dev(addr: u8) -> UsbDevice {
        UsbDevice {
            vid: 0x3554,
            pid: 0xf58a,
            serial: None,
            manufacturer: None,
            product: Some("Dongle".into()),
            bus: "1".into(),
            port_chain: vec![3],
            address: addr,
            class: 0,
            interface_classes: vec![],
        }
    }

    #[test]
    fn live_view_tracks_events() {
        let mut w = MockUsbWatcher::new([]);
        w.push(UsbEvent::Connected(dev(5)));
        w.push(UsbEvent::Disconnected(dev(5)));
        assert!(w.devices().is_empty());
        assert!(matches!(
            w.next_event().unwrap(),
            Some(UsbEvent::Connected(_))
        ));
        assert_eq!(w.devices().len(), 1);
        assert!(matches!(
            w.next_event().unwrap(),
            Some(UsbEvent::Disconnected(_))
        ));
        assert!(w.devices().is_empty());
        assert!(w.next_event().unwrap().is_none());
    }
}
