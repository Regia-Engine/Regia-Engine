// SPDX-License-Identifier: MPL-2.0
//! Per-platform audio pieces outside the mixer: the iOS audio session (spec 140 § 6.4) and the
//! Windows stream threads' MMCSS registration (ADR-12393).

pub(crate) mod ios_session;
#[cfg(windows)]
pub(crate) mod windows_mmcss;

/// The hook each audio stream thread calls once from its first data callback, or `None` where the
/// stream backend schedules its own threads.
///
/// On Windows the hook registers the thread with MMCSS and reverts the registration when the thread
/// ends (cpal's own registration there is never reverted, one kernel handle per stream). Elsewhere
/// cpal's `realtime` feature boosts the threads and there is nothing to add.
pub(crate) fn stream_thread_init() -> Option<fn()> {
    #[cfg(windows)]
    {
        Some(windows_mmcss::on_stream_thread_start)
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// Lifecycle counts of the audio stream threads that ran the stream-thread hook, process-wide.
///
/// A diagnostic for the stream-reopen tests (ADR-12504): a thread counts as started when its
/// first data callback runs the hook, and as ended once its hook state is dropped as the thread
/// exits (after the MMCSS registration, if any, is reverted). All zero where no hook is
/// installed (every platform but Windows).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StreamThreadCounts {
    /// Stream threads whose first data callback ran the hook.
    pub started: u64,
    /// Of those, threads that have ended and released their hook state.
    pub ended: u64,
    /// Threads the hook registered with MMCSS.
    pub registered: u64,
    /// MMCSS registrations reverted as their threads ended.
    pub reverted: u64,
}

impl StreamThreadCounts {
    /// Hooked stream threads still running: `started - ended`.
    #[must_use]
    pub fn live(self) -> u64 {
        self.started.saturating_sub(self.ended)
    }
}

/// The current [`StreamThreadCounts`].
#[must_use]
pub fn stream_thread_counts() -> StreamThreadCounts {
    #[cfg(windows)]
    {
        windows_mmcss::thread_counts()
    }
    #[cfg(not(windows))]
    {
        StreamThreadCounts::default()
    }
}
