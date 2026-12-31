// SPDX-License-Identifier: MPL-2.0
//! macOS raw HID over IOKit's HID manager (Apple Developer documentation: `IOHIDManager`,
//! `IOHIDDevice`, `CFRunLoop`), through the `objc2-io-kit` bindings.
//!
//! IOKit delivers input reports as callbacks on a run loop, while [`super::HidDevice::read`]
//! blocks. Each open device therefore owns one run-loop thread, which opens the device, receives
//! its reports into a [`ReportQueue`] and closes it. A device is never seized: other apps and the
//! vendor's driver keep their access, and a driver that seized it first shows as
//! [`HidError::Busy`].

use std::ffi::c_void;
use std::ptr::{NonNull, null};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Sender, channel};

use objc2_core_foundation::{
    CFData, CFDictionary, CFIndex, CFNumber, CFRetained, CFRunLoop, CFRunLoopRunResult, CFString,
    kCFRunLoopDefaultMode,
};
use objc2_io_kit::{
    IO_OBJECT_NULL, IOHIDAccessType, IOHIDCheckAccess, IOHIDDevice, IOHIDManager, IOHIDReportType,
    IOHIDRequestType, IOObjectRelease, IORegistryEntryGetRegistryEntryID, IORegistryEntryIDMatching,
    IOReturn, IOServiceGetMatchingService, kIOMainPortDefault,
};

use super::iokit::{ReportQueue, SUCCESS, device_path, open_error, parse_path, report_buffer_len};
use super::{HidDeviceInfo, HidError};

/// `kIOHIDOptionsTypeNone`: open without seizing the device.
const OPEN_SHARED: u32 = 0;
/// Longest run-loop slice before the stop flag is read again. A stop request interrupts the slice;
/// this bounds the case where it arrives just before the slice starts.
const RUN_SLICE_SECONDS: f64 = 1.0;

fn number(device: &IOHIDDevice, key: &'static str) -> Option<i64> {
    device
        .property(&CFString::from_static_str(key))?
        .downcast_ref::<CFNumber>()?
        .as_i64()
}

fn id16(device: &IOHIDDevice, key: &'static str) -> Option<u16> {
    u16::try_from(number(device, key)?).ok()
}

fn string(device: &IOHIDDevice, key: &'static str) -> Option<String> {
    let value = device.property(&CFString::from_static_str(key))?;
    Some(value.downcast_ref::<CFString>()?.to_string())
}

fn data(device: &IOHIDDevice, key: &'static str) -> Option<Vec<u8>> {
    let value = device.property(&CFString::from_static_str(key))?;
    Some(value.downcast_ref::<CFData>()?.to_vec())
}

fn registry_id(device: &IOHIDDevice) -> Option<u64> {
    let mut id = 0;
    // SAFETY: the service port belongs to `device`, which outlives the call; `id` is a valid out
    // pointer.
    let result = unsafe { IORegistryEntryGetRegistryEntryID(device.service(), &raw mut id) };
    (result == SUCCESS).then_some(id)
}

/// Lists devices without opening any, so it needs no permission and raises no prompt.
pub(super) fn enumerate(vendor_filter: &dyn Fn(u16) -> bool) -> Result<Vec<HidDeviceInfo>, HidError> {
    let manager = IOHIDManager::new(None, OPEN_SHARED);
    // SAFETY: no dictionary, so no generics to get wrong; `None` matches every HID device.
    unsafe { manager.set_device_matching(None) };
    let Some(set) = manager.devices() else {
        return Ok(Vec::new());
    };
    let mut devices: Vec<*const c_void> = vec![null(); usize::try_from(set.count()).unwrap_or(0)];
    // SAFETY: the buffer holds exactly `count` pointers, and the set is an immutable copy.
    unsafe { set.values(devices.as_mut_ptr()) };
    let mut out = Vec::new();
    for pointer in devices {
        // SAFETY: the values of this set are IOHIDDevice references, which `set` keeps alive.
        let Some(device) = (unsafe { pointer.cast::<IOHIDDevice>().as_ref() }) else {
            continue;
        };
        let Some(vendor_id) = id16(device, "VendorID").filter(|vendor| vendor_filter(*vendor)) else {
            continue;
        };
        // A device unplugged since the copy has no registry entry any more.
        let (Some(product_id), Some(id)) = (id16(device, "ProductID"), registry_id(device)) else {
            continue;
        };
        out.push(HidDeviceInfo {
            path: device_path(id),
            vendor_id,
            product_id,
            product: string(device, "Product").unwrap_or_default(),
            usage: id16(device, "PrimaryUsagePage").zip(id16(device, "PrimaryUsage")),
            report_descriptor: data(device, "ReportDescriptor"),
        });
    }
    Ok(out)
}

/// The run loop of a device's thread, kept to stop it from another thread.
#[derive(Debug)]
struct RunLoop(CFRetained<CFRunLoop>);

// SAFETY: Core Foundation reference counts are atomic, and the one call made through this handle
// is `CFRunLoopStop`, which Apple documents as callable from any thread.
unsafe impl Send for RunLoop {}

/// An open device: the reading end of its run-loop thread.
#[derive(Debug)]
pub(super) struct Device {
    queue: Arc<ReportQueue>,
    stop: Arc<AtomicBool>,
    run_loop: RunLoop,
}

impl Device {
    pub(super) fn open(path: &str) -> Result<Self, HidError> {
        let id = parse_path(path).ok_or_else(|| HidError::Io(format!("{path} is not an IOKit HID path")))?;
        let queue = Arc::new(ReportQueue::default());
        let stop = Arc::new(AtomicBool::new(false));
        let (ready_tx, ready) = channel();
        let (thread_queue, thread_stop) = (Arc::clone(&queue), Arc::clone(&stop));
        let thread_path = path.to_string();
        std::thread::Builder::new()
            .name("regia-hid-runloop".into())
            .spawn(move || run_device(id, &thread_path, &thread_queue, &thread_stop, &ready_tx))
            .map_err(|err| HidError::Io(err.to_string()))?;
        let run_loop = ready
            .recv()
            .map_err(|_| HidError::Io(format!("the run-loop thread of {path} ended early")))??;
        Ok(Self {
            queue,
            stop,
            run_loop,
        })
    }

    pub(super) fn read(&mut self, buf: &mut [u8]) -> Result<usize, HidError> {
        self.queue.read(buf)
    }
}

impl Drop for Device {
    /// Asks the thread to close the device. It owns everything it uses, so nothing waits for it.
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.run_loop.0.stop();
    }
}

/// The device with registry entry `id`, opened shared.
fn open_device(id: u64, path: &str) -> Result<CFRetained<IOHIDDevice>, HidError> {
    // SAFETY: any id is accepted; an unknown one matches nothing below.
    let matching = unsafe { IORegistryEntryIDMatching(id) }.ok_or(HidError::Disconnected)?;
    // SAFETY: a CFMutableDictionary is a CFDictionary.
    let matching = unsafe { CFRetained::cast_unchecked::<CFDictionary>(matching) };
    // SAFETY: the main port constant is always valid, and the dictionary is a matching dictionary
    // whose reference the call consumes.
    let service = unsafe { IOServiceGetMatchingService(kIOMainPortDefault, Some(matching)) };
    if service == IO_OBJECT_NULL {
        return Err(HidError::Disconnected);
    }
    let device = IOHIDDevice::new(None, service);
    // The device holds its own reference to the service.
    IOObjectRelease(service);
    let device = device.ok_or(HidError::Disconnected)?;
    let code = device.open(OPEN_SHARED);
    if code == SUCCESS {
        return Ok(device);
    }
    let access_denied = IOHIDCheckAccess(IOHIDRequestType::ListenEvent) == IOHIDAccessType::Denied;
    Err(open_error(code, access_denied, path))
}

/// The body of a device's thread: opens the device, answers on `ready`, then serves its reports
/// until the device goes away or `stop` is set.
fn run_device(
    id: u64,
    path: &str,
    queue: &Arc<ReportQueue>,
    stop: &AtomicBool,
    ready: &Sender<Result<RunLoop, HidError>>,
) {
    let opened = open_device(id, path).and_then(|device| {
        let run_loop =
            CFRunLoop::current().ok_or_else(|| HidError::Io("no run loop on this thread".into()))?;
        Ok((device, run_loop))
    });
    let (device, run_loop) = match opened {
        Ok(opened) => opened,
        Err(err) => {
            let _ = ready.send(Err(err));
            return;
        }
    };
    // SAFETY: a constant string of Core Foundation, valid for the life of the process.
    let mode = unsafe { kCFRunLoopDefaultMode };
    let Some(mode) = mode else {
        device.close(OPEN_SHARED);
        let _ = ready.send(Err(HidError::Io("no default run-loop mode".into())));
        return;
    };
    let mut report = vec![0u8; report_buffer_len(number(&device, "MaxInputReportSize"))];
    let report_len = CFIndex::try_from(report.len()).unwrap_or(0);
    let report_ptr = NonNull::from(report.as_mut_slice()).cast::<u8>();
    let context = Arc::as_ptr(queue).cast_mut().cast::<c_void>();
    // SAFETY: the callbacks run only inside `run_in_mode` on this thread. The queue behind
    // `context` and the report buffer live until the end of this function, after the device is
    // unscheduled and closed. The run loop is this thread's own.
    unsafe {
        device.register_input_report_callback(report_ptr, report_len, Some(on_report), context);
        device.register_removal_callback(Some(on_removal), context);
        device.schedule_with_run_loop(&run_loop, mode);
    }
    if ready.send(Ok(RunLoop(run_loop.clone()))).is_ok() {
        while !stop.load(Ordering::Acquire) && !queue.is_closed() {
            // `Finished`: the mode has no source left, so no report can arrive any more.
            if CFRunLoop::run_in_mode(Some(mode), RUN_SLICE_SECONDS, false) == CFRunLoopRunResult::Finished {
                break;
            }
        }
    }
    queue.close();
    // SAFETY: the run loop and mode the device was scheduled with, on the same thread.
    unsafe { device.unschedule_from_run_loop(&run_loop, mode) };
    device.close(OPEN_SHARED);
}

/// `IOHIDReportCallback`: queues one input report. A numbered report arrives with its id first.
///
/// # Safety
///
/// `context` is the [`ReportQueue`] that [`run_device`] registered, still alive, and `report` points to `len`
/// readable bytes that nobody writes during the call.
unsafe extern "C-unwind" fn on_report(
    context: *mut c_void,
    result: IOReturn,
    _sender: *mut c_void,
    _kind: IOHIDReportType,
    _report_id: u32,
    report: NonNull<u8>,
    len: CFIndex,
) {
    let len = usize::try_from(len).unwrap_or(0);
    if result != SUCCESS || len == 0 {
        return;
    }
    // SAFETY: `context` is the queue registered by `run_device`, alive while callbacks can run.
    let queue = unsafe { &*context.cast::<ReportQueue>() };
    // SAFETY: IOKit passes the registered buffer and the length it wrote, and does not write to it
    // during the callback.
    queue.push(unsafe { std::slice::from_raw_parts(report.as_ptr(), len) });
}

/// `IOHIDCallback` for removal: ends the reader, and `run_device` with it.
///
/// # Safety
///
/// `context` is the [`ReportQueue`] that [`run_device`] registered, still alive.
unsafe extern "C-unwind" fn on_removal(context: *mut c_void, _result: IOReturn, _sender: *mut c_void) {
    // SAFETY: as in `on_report`.
    let queue = unsafe { &*context.cast::<ReportQueue>() };
    queue.close();
    if let Some(run_loop) = CFRunLoop::current() {
        run_loop.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Enumeration opens nothing, so it passes with or without devices and permissions.
    #[test]
    fn enumeration_without_a_matching_device_is_empty_and_no_error() {
        assert_eq!(enumerate(&|_| false), Ok(Vec::new()));
    }

    /// Whatever HID devices this Mac has: every entry has a path `Device::open` can parse, and
    /// asking twice gives the same paths.
    #[test]
    fn every_listed_device_has_a_stable_path() {
        let paths = || {
            let mut paths: Vec<String> = enumerate(&|_| true)
                .expect("enumeration needs no permission")
                .into_iter()
                .map(|info| info.path)
                .collect();
            paths.sort();
            paths
        };
        let first = paths();
        assert!(first.iter().all(|path| parse_path(path).is_some()), "{first:?}");
        assert_eq!(first, paths());
    }

    #[test]
    fn opening_an_absent_device_is_disconnected() {
        // Registry entry ids count up from boot, so the largest one is never in use.
        let err = Device::open(&device_path(u64::MAX)).map(|_| ());
        assert_eq!(err, Err(HidError::Disconnected));
        let foreign = Device::open("/dev/hidraw0").map(|_| ());
        assert!(matches!(foreign, Err(HidError::Io(_))), "{foreign:?}");
    }
}
