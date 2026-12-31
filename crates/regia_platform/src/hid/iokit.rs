// SPDX-License-Identifier: MPL-2.0
//! The parts of the macOS HID backend that need no Mac: device paths, the meaning of `IOReturn`
//! codes and the report queue between the run-loop thread and the reader. `hid/macos.rs` holds
//! the IOKit calls. The codes are the public ones of `IOKit/IOReturn.h` in the macOS SDK.

use std::collections::VecDeque;
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};

use super::HidError;

/// `kIOReturnSuccess`.
pub(super) const SUCCESS: i32 = 0;
/// `kIOReturnNoDevice`: the device is gone.
pub(super) const NO_DEVICE: i32 = io_return(0x2C0);
/// `kIOReturnNotPrivileged`.
pub(super) const NOT_PRIVILEGED: i32 = io_return(0x2C1);
/// `kIOReturnExclusiveAccess`: another client seized the device.
pub(super) const EXCLUSIVE_ACCESS: i32 = io_return(0x2C5);
/// `kIOReturnBusy`.
pub(super) const BUSY: i32 = io_return(0x2D5);
/// `kIOReturnOffline`.
pub(super) const OFFLINE: i32 = io_return(0x2D7);
/// `kIOReturnNotAttached`.
pub(super) const NOT_ATTACHED: i32 = io_return(0x2D9);
/// `kIOReturnNotPermitted`: Input Monitoring is denied for this app.
pub(super) const NOT_PERMITTED: i32 = io_return(0x2E2);

/// Where macOS keeps the permission a refused open needs.
pub(super) const INPUT_MONITORING: &str = "System Settings > Privacy & Security > Input Monitoring";

const PATH_PREFIX: &str = "iokit:";
/// Reports held for a reader that falls behind.
const QUEUE_CAPACITY: usize = 256;
/// Smallest and largest input-report buffer handed to IOKit.
const REPORT_BUFFER: (usize, usize) = (64, 4096);

/// An `IOReturn` of the common I/O Kit family (`iokit_common_err`).
const fn io_return(code: u32) -> i32 {
    (0xE000_0000 | code).cast_signed()
}

/// The [`super::HidDeviceInfo::path`] of the service with this I/O registry entry id. The id is
/// unique until the next boot, so a replugged device gets a new path.
pub(super) fn device_path(registry_id: u64) -> String {
    format!("{PATH_PREFIX}{registry_id:016x}")
}

/// The registry entry id in a path from [`device_path`]; `None` for any other string.
pub(super) fn parse_path(path: &str) -> Option<u64> {
    let digits = path.strip_prefix(PATH_PREFIX)?;
    if digits.len() != 16 || !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    u64::from_str_radix(digits, 16).ok()
}

/// Why opening `path` failed with `code`. `access_denied` is the answer of `IOHIDCheckAccess`: it
/// settles codes that do not name the permission themselves.
pub(super) fn open_error(code: i32, access_denied: bool, path: &str) -> HidError {
    let denied = || {
        HidError::PermissionDenied(format!(
            "{path}: allow this app in {INPUT_MONITORING}, then restart it"
        ))
    };
    match code {
        NOT_PERMITTED | NOT_PRIVILEGED => denied(),
        EXCLUSIVE_ACCESS | BUSY => HidError::Busy(path.to_string()),
        NO_DEVICE | NOT_ATTACHED | OFFLINE => HidError::Disconnected,
        _ if access_denied => denied(),
        _ => HidError::Io(format!("opening {path} failed (IOReturn {code:#010x})")),
    }
}

/// The input-report buffer size for a device's `MaxInputReportSize` property.
pub(super) fn report_buffer_len(max_input_report: Option<i64>) -> usize {
    let (min, max) = REPORT_BUFFER;
    max_input_report
        .and_then(|len| usize::try_from(len).ok())
        .unwrap_or(min)
        .clamp(min, max)
}

#[derive(Debug, Default)]
struct QueueState {
    reports: VecDeque<Vec<u8>>,
    closed: bool,
}

/// Input reports on their way from the run-loop thread to the blocking reader. A full queue drops
/// its oldest report: every report carries absolute values, so the newest ones matter.
#[derive(Debug, Default)]
pub(super) struct ReportQueue {
    state: Mutex<QueueState>,
    changed: Condvar,
}

impl ReportQueue {
    fn lock(&self) -> MutexGuard<'_, QueueState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Queues one report; ignored once the queue is closed.
    pub(super) fn push(&self, report: &[u8]) {
        let mut state = self.lock();
        if state.closed {
            return;
        }
        if state.reports.len() == QUEUE_CAPACITY {
            state.reports.pop_front();
        }
        state.reports.push_back(report.to_vec());
        self.changed.notify_one();
    }

    /// The device is gone: readers get what is queued, then [`HidError::Disconnected`].
    pub(super) fn close(&self) {
        self.lock().closed = true;
        self.changed.notify_all();
    }

    /// True after [`ReportQueue::close`].
    pub(super) fn is_closed(&self) -> bool {
        self.lock().closed
    }

    /// Blocks until a report is queued and copies it into `buf`, cut to its length.
    pub(super) fn read(&self, buf: &mut [u8]) -> Result<usize, HidError> {
        let mut state = self.lock();
        loop {
            if let Some(report) = state.reports.pop_front() {
                let len = report.len().min(buf.len());
                buf[..len].copy_from_slice(&report[..len]);
                return Ok(len);
            }
            if state.closed {
                return Err(HidError::Disconnected);
            }
            state = self.changed.wait(state).unwrap_or_else(PoisonError::into_inner);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    const PATH: &str = "iokit:00000001000004d2";

    #[test]
    fn a_path_round_trips_its_registry_id() {
        assert_eq!(device_path(0x1_0000_04D2), PATH);
        for id in [0, 1, 0x1_0000_04D2, u64::MAX] {
            assert_eq!(parse_path(&device_path(id)), Some(id));
        }
    }

    #[test]
    fn a_foreign_path_is_refused() {
        for path in [
            "",
            "iokit:",
            "iokit:4d2",
            "iokit:+000000100000004d",
            "iokit:00000001000004d2f",
            "iokit:0000000100000zzz",
            "/dev/hidraw0",
        ] {
            assert_eq!(parse_path(path), None, "{path:?}");
        }
    }

    /// The SDK's literal values, so a slip in the constants above cannot pass.
    #[test]
    fn the_codes_are_the_sdk_values() {
        let expected: [(i32, u32); 8] = [
            (SUCCESS, 0),
            (NO_DEVICE, 0xE000_02C0),
            (NOT_PRIVILEGED, 0xE000_02C1),
            (EXCLUSIVE_ACCESS, 0xE000_02C5),
            (BUSY, 0xE000_02D5),
            (OFFLINE, 0xE000_02D7),
            (NOT_ATTACHED, 0xE000_02D9),
            (NOT_PERMITTED, 0xE000_02E2),
        ];
        for (code, bits) in expected {
            assert_eq!(code.cast_unsigned(), bits);
        }
    }

    #[test]
    fn a_denied_open_names_the_settings_pane() {
        for (code, access_denied) in [
            (NOT_PERMITTED, false),
            (NOT_PRIVILEGED, false),
            // Any code, once IOHIDCheckAccess says the permission is denied.
            (io_return(0x2BC), true),
        ] {
            let err = open_error(code, access_denied, PATH);
            assert!(matches!(err, HidError::PermissionDenied(_)), "{err:?}");
            assert_eq!(err.code(), "hid_permission_denied");
            let text = err.to_string();
            assert!(text.contains(PATH) && text.contains(INPUT_MONITORING), "{text}");
        }
    }

    /// Another driver's hold is not a permission problem, even when the permission is also denied.
    #[test]
    fn an_exclusive_hold_is_busy() {
        for code in [EXCLUSIVE_ACCESS, BUSY] {
            for access_denied in [false, true] {
                let err = open_error(code, access_denied, PATH);
                assert_eq!(err, HidError::Busy(PATH.to_string()));
                assert_eq!(err.code(), "hid_device_busy");
            }
        }
    }

    #[test]
    fn a_missing_device_is_disconnected_and_the_rest_keeps_its_code() {
        for code in [NO_DEVICE, NOT_ATTACHED, OFFLINE] {
            assert_eq!(open_error(code, false, PATH), HidError::Disconnected);
        }
        let err = open_error(io_return(0x2BC), false, PATH);
        assert_eq!(err.code(), "hid_io_error");
        assert!(err.to_string().contains("0xe00002bc"), "{err}");
    }

    #[test]
    fn the_report_buffer_has_bounds() {
        for (property, len) in [
            (None, 64),
            (Some(-1), 64),
            (Some(0), 64),
            (Some(13), 64),
            (Some(300), 300),
            (Some(i64::MAX), 4096),
        ] {
            assert_eq!(report_buffer_len(property), len, "{property:?}");
        }
    }

    #[test]
    fn queued_reports_are_read_in_order_before_the_disconnect() {
        let queue = ReportQueue::default();
        queue.push(&[1, 10, 20]);
        queue.push(&[2, 30]);
        assert!(!queue.is_closed());
        queue.close();
        queue.push(&[3]);
        assert!(queue.is_closed());
        let mut buf = [0u8; 8];
        assert_eq!(queue.read(&mut buf), Ok(3));
        assert_eq!(buf[..3], [1, 10, 20]);
        assert_eq!(queue.read(&mut buf), Ok(2));
        assert_eq!(buf[..2], [2, 30]);
        assert_eq!(queue.read(&mut buf), Err(HidError::Disconnected));
        assert_eq!(queue.read(&mut buf), Err(HidError::Disconnected));
    }

    #[test]
    fn a_long_report_is_cut_to_the_buffer() {
        let queue = ReportQueue::default();
        queue.push(&[1, 2, 3, 4]);
        queue.push(&[5]);
        let mut buf = [0u8; 2];
        assert_eq!(queue.read(&mut buf), Ok(2));
        assert_eq!(buf, [1, 2]);
        assert_eq!(queue.read(&mut buf), Ok(1), "the tail is not a report of its own");
        assert_eq!(buf[0], 5);
    }

    #[test]
    fn a_full_queue_drops_its_oldest_report() {
        let queue = ReportQueue::default();
        for i in 0..QUEUE_CAPACITY + 2 {
            queue.push(&i.to_le_bytes());
        }
        queue.close();
        let mut buf = [0u8; size_of::<usize>()];
        let mut seen = Vec::new();
        while queue.read(&mut buf).is_ok() {
            seen.push(usize::from_le_bytes(buf));
        }
        assert_eq!(seen, (2..QUEUE_CAPACITY + 2).collect::<Vec<_>>());
    }

    /// A reader blocked on an empty queue wakes for a report and for the disconnect.
    #[test]
    fn a_blocked_reader_wakes_for_a_report_and_for_the_disconnect() {
        let queue = Arc::new(ReportQueue::default());
        let (seen_tx, seen) = std::sync::mpsc::channel();
        let reader = {
            let queue = Arc::clone(&queue);
            std::thread::spawn(move || {
                let mut buf = [0u8; 8];
                loop {
                    let result = queue.read(&mut buf);
                    let ended = result.is_err();
                    let _ = seen_tx.send(result.map(|len| buf[..len].to_vec()));
                    if ended {
                        return;
                    }
                }
            })
        };
        queue.push(&[7, 8]);
        assert_eq!(seen.recv(), Ok(Ok(vec![7, 8])));
        queue.close();
        assert_eq!(seen.recv(), Ok(Err(HidError::Disconnected)));
        assert!(reader.join().is_ok());
    }
}
