// SPDX-License-Identifier: MPL-2.0
//! A stall report for driver calls that no deadline can bound (KI-PL-016, ADR-10244).
//!
//! Instance creation, adapter enumeration and device creation call into the GPU driver, which
//! on a faulted kernel driver blocks the calling thread in an uninterruptible wait (observed with
//! an NVIDIA GPU throwing bad register reads: every process
//! that opened the driver stuck in D state). The Vulkan calls take no timeout
//! (`vkCreateInstance`, `vkEnumeratePhysicalDevices`, `vkCreateDevice`), and a thread stuck in
//! the kernel cannot be cancelled, so the engine cannot return from such a call or end the
//! process cleanly. What it can do is say so: [`watch`] runs the call and, when it has not
//! returned after [`STALL_AFTER`], logs one error that names the step and points at the driver,
//! so a hung run's log tells a driver fault from an engine deadlock.

use std::sync::mpsc;
use std::time::Duration;

/// How long a driver call may take before [`watch`] reports it as stalled. Healthy drivers answer
/// these calls in milliseconds to a few seconds (a cold shader cache does not touch them).
pub(crate) const STALL_AFTER: Duration = Duration::from_secs(20);

/// The error [`watch`] logs for a stalled `step`.
pub(crate) fn stall_message(step: &str, after: Duration) -> String {
    format!(
        "GPU driver call stalled: {step} has not returned after {} s. The driver may be faulted \
         (check the kernel log for GPU errors; on Linux a thread stuck in the driver shows state D); \
         the engine cannot cancel the call, so this process waits for the driver",
        after.as_secs()
    )
}

/// Runs `work` (a driver call named by `step`) and logs [`stall_message`] once if it has not
/// returned after [`STALL_AFTER`]. The result is `work`'s, whenever it returns.
pub(crate) fn watch<T>(step: &'static str, work: impl FnOnce() -> T) -> T {
    watch_with(step, STALL_AFTER, report, work)
}

fn report(message: &str) {
    tracing::error!(target: "regia_render", "{message}");
}

/// [`watch`] with its deadline and report injected (tests).
pub(crate) fn watch_with<T>(
    step: &'static str,
    after: Duration,
    on_stall: impl Fn(&str) + Send + 'static,
    work: impl FnOnce() -> T,
) -> T {
    let (done, finished) = mpsc::channel::<()>();
    let watchdog = std::thread::Builder::new()
        .name("regia-driver-watch".into())
        .spawn(move || {
            if finished.recv_timeout(after) == Err(mpsc::RecvTimeoutError::Timeout) {
                on_stall(&stall_message(step, after));
            }
        });
    let out = work();
    drop(done);
    if let Ok(watchdog) = watchdog {
        let _ = watchdog.join();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// KI-PL-016: a driver call that does not return is reported once, by name, while it is still
    /// blocked; the call's result still comes back when it returns. No clock: the "driver call"
    /// blocks until the report arrives.
    #[test]
    fn a_driver_call_that_does_not_return_is_reported_while_it_blocks() {
        let (reported_tx, reported_rx) = mpsc::channel::<String>();
        let out = watch_with(
            "adapter enumeration",
            Duration::ZERO,
            move |message| {
                let _ = reported_tx.send(message.to_owned());
            },
            || {
                // Blocks like a wedged driver until the watchdog has spoken.
                let message = reported_rx
                    .recv()
                    .expect("the stall is reported while the call blocks");
                assert!(
                    message.contains("adapter enumeration has not returned"),
                    "{message}"
                );
                assert!(message.contains("driver may be faulted"), "{message}");
                reported_rx
            },
        );
        assert!(out.try_recv().is_err(), "reported once");
    }

    /// A call that returns before the deadline is never reported.
    #[test]
    fn a_driver_call_that_returns_is_not_reported() {
        let (reported_tx, reported_rx) = mpsc::channel::<String>();
        let value = watch_with(
            "device creation",
            Duration::MAX,
            move |message| {
                let _ = reported_tx.send(message.to_owned());
            },
            || 7,
        );
        assert_eq!(value, 7);
        assert!(
            reported_rx.try_recv().is_err(),
            "no report for a call that returned"
        );
    }

    #[test]
    fn the_stall_deadline_is_twenty_seconds() {
        assert_eq!(STALL_AFTER, Duration::from_secs(20));
        assert!(stall_message("device creation", STALL_AFTER).contains("after 20 s"));
    }
}
