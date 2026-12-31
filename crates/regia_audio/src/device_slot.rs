// SPDX-License-Identifier: MPL-2.0
//! The slot an opened output device is installed into, with a generation per open request
//! (`docs/specs/16-audio.md` § 1, ADR-16810).
//!
//! Opening a device can block for a long time in the operating system, so the open runs without
//! the slot's lock. That leaves a window in which a newer request, or a close, can overtake it.
//! Each request takes the next generation; when an open finishes it compares its generation with
//! the slot's newest under the lock and installs only when they are equal. An overtaken open is
//! cancelled: its device is dropped on the thread that opened it and the slot is left as it is.
//!
//! The lock is taken only by the callers that open, close and use the device. The audio callback
//! never touches the slot.

use std::sync::{Mutex, MutexGuard};

use crate::backend::lock;

/// The output device's open requests ([`crate::Audio::output_device_opens`]). The mixer backend
/// restarting its own stream after a device change is not a request and does not count.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OutputDeviceOpens {
    /// The open request whose device is installed, counted from 1. 0 while no device is
    /// installed: suspended, or an output that runs on the offline renderer.
    pub generation: u64,
    /// Open requests made on this output so far.
    pub requests: u64,
    /// Opens that finished after a newer request or a suspend and were cancelled, so their
    /// device was not installed.
    pub cancelled: u64,
}

/// How an open ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Opened {
    /// The device is installed.
    Installed,
    /// The device did not open. What was installed before stays.
    Failed,
    /// A newer request or a close overtook this open; its device was dropped.
    Cancelled,
}

/// The generation an open request was given.
#[derive(Debug)]
#[must_use = "an open request ends with `DeviceSlot::finish`"]
pub(crate) struct OpenTicket(u64);

/// An output device that can be replaced while an older open is still in flight.
#[derive(Debug)]
pub(crate) struct DeviceSlot<T>(Mutex<Slot<T>>);

/// What the lock of a [`DeviceSlot`] protects.
#[derive(Debug)]
pub(crate) struct Slot<T> {
    /// The installed device; `None` while closed.
    pub(crate) device: Option<T>,
    /// The generation of `device`; 0 while closed.
    installed: u64,
    /// The newest request or close. An open may install only while this is its own generation.
    newest: u64,
    requests: u64,
    cancelled: u64,
}

impl<T> DeviceSlot<T> {
    /// A slot with no device.
    pub(crate) fn closed() -> Self {
        Self(Mutex::new(Slot {
            device: None,
            installed: 0,
            newest: 0,
            requests: 0,
            cancelled: 0,
        }))
    }

    /// Locks the slot to use its device.
    pub(crate) fn lock(&self) -> MutexGuard<'_, Slot<T>> {
        lock(&self.0)
    }

    /// Runs `open` without holding the lock and installs its device, unless a newer request or a
    /// close came in meanwhile.
    pub(crate) fn open_with(&self, open: impl FnOnce() -> Option<T>) -> Opened {
        let ticket = self.request();
        let device = open();
        self.finish(&ticket, device)
    }

    /// Starts an open request. Every open still in flight is overtaken from here on.
    fn request(&self) -> OpenTicket {
        let mut slot = self.lock();
        slot.newest += 1;
        slot.requests += 1;
        OpenTicket(slot.newest)
    }

    /// Ends the request `ticket` with the device it opened. The generation check and the install
    /// share one lock, so no request can come in between them. Whatever is dropped here (the
    /// overtaken device or the replaced one) is dropped after the lock is released: closing a
    /// stream can wait for its thread.
    fn finish(&self, ticket: &OpenTicket, device: Option<T>) -> Opened {
        let mut slot = self.lock();
        let (opened, dropped) = if ticket.0 != slot.newest {
            slot.cancelled += 1;
            (Opened::Cancelled, device)
        } else if device.is_some() {
            slot.installed = ticket.0;
            (Opened::Installed, std::mem::replace(&mut slot.device, device))
        } else {
            (Opened::Failed, None)
        };
        drop(slot);
        drop(dropped);
        opened
    }

    /// Closes the device and overtakes every open still in flight, so a stream does not come back
    /// after its owner let go of it.
    pub(crate) fn close(&self) {
        let mut slot = self.lock();
        slot.newest += 1;
        slot.installed = 0;
        let device = slot.device.take();
        drop(slot);
        drop(device);
    }

    /// The slot's counters.
    pub(crate) fn opens(&self) -> OutputDeviceOpens {
        let slot = self.lock();
        OutputDeviceOpens {
            generation: slot.installed,
            requests: slot.requests,
            cancelled: slot.cancelled,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::mpsc::channel;

    use super::*;

    /// A device that records its name in `dropped` when it is dropped.
    struct FakeDevice {
        name: u32,
        dropped: Arc<AtomicU32>,
    }

    impl Drop for FakeDevice {
        fn drop(&mut self) {
            self.dropped.store(self.name, Ordering::SeqCst);
        }
    }

    fn installed(slot: &DeviceSlot<FakeDevice>) -> Option<u32> {
        slot.lock().device.as_ref().map(|device| device.name)
    }

    /// The older open is held inside its own `open` call until the newer one is installed, so the
    /// older one always finishes last, on another thread as a slow driver would.
    #[test]
    fn an_older_open_that_finishes_last_is_cancelled_and_never_installed() {
        let slot = Arc::new(DeviceSlot::closed());
        let dropped = Arc::new(AtomicU32::new(0));
        let (opening, is_opening) = channel::<()>();
        let (release, released) = channel::<()>();
        let older = std::thread::spawn({
            let (slot, dropped) = (Arc::clone(&slot), Arc::clone(&dropped));
            move || {
                slot.open_with(|| {
                    opening.send(()).expect("the test waits for this");
                    released.recv().expect("the test releases this");
                    Some(FakeDevice { name: 1, dropped })
                })
            }
        });
        is_opening.recv().expect("the older open started");
        let newer = slot.open_with(|| {
            Some(FakeDevice {
                name: 2,
                dropped: Arc::clone(&dropped),
            })
        });
        assert_eq!(newer, Opened::Installed);
        assert_eq!(installed(&slot), Some(2));
        let before = slot.opens();
        assert_eq!((before.generation, before.requests, before.cancelled), (2, 2, 0));

        release.send(()).expect("the older open waits for this");
        assert_eq!(older.join().expect("the older open ended"), Opened::Cancelled);
        assert_eq!(
            installed(&slot),
            Some(2),
            "the stale device replaced the newer one"
        );
        assert_eq!(
            dropped.load(Ordering::SeqCst),
            1,
            "the stale device was not dropped"
        );
        let after = slot.opens();
        assert_eq!((after.generation, after.requests, after.cancelled), (2, 2, 1));
    }

    /// An older open that finishes first is overtaken too: the newer request is the one wanted,
    /// also when its own device then fails to open.
    #[test]
    fn an_overtaken_open_is_cancelled_before_the_newer_one_finishes() {
        let slot = DeviceSlot::closed();
        let older = slot.request();
        let newer = slot.request();
        assert_eq!(slot.finish(&older, Some(1)), Opened::Cancelled);
        assert_eq!(slot.lock().device, None);
        assert_eq!(slot.finish(&newer, None), Opened::Failed);
        assert_eq!(slot.lock().device, None);
        assert_eq!(slot.opens().generation, 0);
    }

    #[test]
    fn a_close_cancels_the_open_in_flight() {
        let slot = DeviceSlot::closed();
        let ticket = slot.request();
        slot.close();
        assert_eq!(slot.finish(&ticket, Some(1)), Opened::Cancelled);
        assert_eq!(slot.lock().device, None, "a suspended output came back by itself");
        assert_eq!(slot.open_with(|| Some(2)), Opened::Installed);
        assert_eq!(slot.lock().device, Some(2));
    }

    #[test]
    fn a_failed_open_keeps_the_installed_device_and_its_generation() {
        let slot = DeviceSlot::closed();
        assert_eq!(slot.open_with(|| Some(1)), Opened::Installed);
        let generation = slot.opens().generation;
        assert_eq!(slot.open_with(|| None), Opened::Failed);
        assert_eq!(slot.lock().device, Some(1));
        assert_eq!(slot.opens().generation, generation);
        slot.close();
        assert_eq!(slot.opens().generation, 0, "a closed slot has no generation");
        assert_eq!(slot.opens().requests, 2);
    }
}
