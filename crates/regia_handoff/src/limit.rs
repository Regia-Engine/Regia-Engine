// SPDX-License-Identifier: MPL-2.0
//! Time limits and cancellation of one piece of network work.
//!
//! Sockets run without blocking and the caller sleeps in short naps. A blocking read with a time
//! limit per call would start its limit again with every byte a slow peer sends, and could not
//! see the cancel flag.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::error::HandoffError;

/// Longest time a peer may take to send its request headers.
const REQUEST_TIME: Duration = Duration::from_secs(5);
/// Longest time to the response headers, and the fixed part of the time for a response.
const RESPONSE_TIME: Duration = Duration::from_secs(30);
/// Longest time without a single byte moving.
const IDLE_TIME: Duration = Duration::from_secs(30);
/// Slowest useful rate. A response may take [`RESPONSE_TIME`] plus its length at this rate, so
/// a default chunk of 1 MiB has 158 seconds and the largest one of 4 MiB has 542.
const SLOWEST_BYTES_PER_SEC: u64 = 8 * 1024;

const FIRST_NAP: Duration = Duration::from_micros(100);
const LONGEST_NAP: Duration = Duration::from_millis(5);

/// One total deadline, one idle limit and the cancel flag of one request.
pub(crate) struct Limit<'a> {
    cancel: &'a AtomicBool,
    deadline: Instant,
    idle: Duration,
    bytes_per_sec: u64,
    last_progress: Instant,
    nap: Duration,
}

impl<'a> Limit<'a> {
    /// `total` counts from now, whatever progress is made.
    pub(crate) fn new(cancel: &'a AtomicBool, total: Duration, idle: Duration, bytes_per_sec: u64) -> Self {
        let now = Instant::now();
        Self {
            cancel,
            deadline: now + total,
            idle,
            bytes_per_sec,
            last_progress: now,
            nap: FIRST_NAP,
        }
    }

    /// The server's limit for a peer that has not proved the key yet.
    pub(crate) fn for_request(cancel: &'a AtomicBool) -> Self {
        Self::new(cancel, REQUEST_TIME, IDLE_TIME, SLOWEST_BYTES_PER_SEC)
    }

    /// The limit of one response, before its length is known.
    pub(crate) fn for_response(cancel: &'a AtomicBool) -> Self {
        Self::new(cancel, RESPONSE_TIME, IDLE_TIME, SLOWEST_BYTES_PER_SEC)
    }

    /// Give a body of `len` bytes the time it needs at the slowest useful rate.
    pub(crate) fn allow_body(&mut self, len: usize) {
        let millis = u64::try_from(len)
            .unwrap_or(u64::MAX)
            .saturating_mul(1000)
            .div_ceil(self.bytes_per_sec.max(1));
        self.deadline = self
            .deadline
            .checked_add(Duration::from_millis(millis))
            .unwrap_or(self.deadline);
    }

    /// Bytes moved. The idle limit starts again; the deadline does not.
    pub(crate) fn progress(&mut self) {
        self.last_progress = Instant::now();
        self.nap = FIRST_NAP;
    }

    /// Fail when cancelled, past the deadline, or idle for too long.
    pub(crate) fn check(&self) -> Result<(), HandoffError> {
        if self.cancel.load(Ordering::Acquire) {
            return Err(HandoffError::Cancelled);
        }
        let now = Instant::now();
        if now >= self.deadline || now.duration_since(self.last_progress) >= self.idle {
            return Err(HandoffError::Io(std::io::ErrorKind::TimedOut.into()));
        }
        Ok(())
    }

    /// `most`, or the time to the deadline when that is less. Zero when cancelled.
    #[cfg(any(target_os = "ios", test))]
    pub(crate) fn at_most(&self, most: Duration) -> Duration {
        if self.check().is_err() {
            return Duration::ZERO;
        }
        self.deadline.saturating_duration_since(Instant::now()).min(most)
    }

    /// Sleep a moment because the socket is not ready. Naps grow while nothing moves.
    pub(crate) fn nap(&mut self) {
        std::thread::sleep(self.nap);
        self.nap = self.nap.saturating_mul(2).min(LONGEST_NAP);
    }
}
