// SPDX-License-Identifier: MPL-2.0
//! Windows: the audio stream thread's MMCSS registration, made on the stream's first data callback
//! and reverted when the thread ends (ADR-12393).
//!
//! Registering a thread with the Multimedia Class Scheduler Service
//! (`AvSetMmThreadCharacteristics`) opens a kernel handle that only
//! `AvRevertMmThreadCharacteristics` releases. cpal runs each WASAPI stream on its own thread and
//! ends that thread when the stream is dropped, so the registration lives in a thread-local guard
//! whose destructor reverts it as the thread exits. A thread that is reopened N times therefore
//! holds at most one registration at any moment instead of leaking N handles.
//!
//! When MMCSS refuses (the service is stopped, or the task table is full), the thread falls back to
//! `THREAD_PRIORITY_TIME_CRITICAL`, which needs no handle and ends with the thread.

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use audio_thread_priority::{
    RtPriorityHandle, demote_current_thread_from_real_time, promote_current_thread_to_real_time,
};

/// Threads that ran the hook for the first time (registered or fallback).
static STARTED: AtomicU64 = AtomicU64::new(0);
/// Threads whose state was dropped as the thread ended, counted after any revert.
static ENDED: AtomicU64 = AtomicU64::new(0);
/// Registrations made.
static PROMOTED: AtomicU64 = AtomicU64::new(0);
/// Registrations reverted by a thread's guard.
static REVERTED: AtomicU64 = AtomicU64::new(0);
/// Set after the first MMCSS refusal, so the fallback warns once per process, not per stream.
static WARNED: AtomicBool = AtomicBool::new(false);

/// Windows ignores both arguments of `promote_current_thread_to_real_time`; the crate rejects a
/// sample rate of zero, so a valid rate is passed.
const NOMINAL_SAMPLE_RATE: u32 = 48_000;

/// One stream thread's scheduling state. Dropped with the thread's locals.
enum ThreadState {
    /// Registered with MMCSS; the handle is reverted on drop.
    Registered(Option<RtPriorityHandle>),
    /// MMCSS refused; the thread runs at `THREAD_PRIORITY_TIME_CRITICAL` (or unchanged if that
    /// failed as well). Nothing to release.
    Fallback,
}

impl Drop for ThreadState {
    fn drop(&mut self) {
        if let ThreadState::Registered(handle) = self
            && let Some(handle) = handle.take()
        {
            match demote_current_thread_from_real_time(handle) {
                Ok(()) => {
                    REVERTED.fetch_add(1, Ordering::Relaxed);
                }
                Err(error) => {
                    tracing::warn!(target: "regia_audio", "MMCSS revert failed: {error:?}");
                }
            }
        }
        // Release: a reader that sees this count also sees the revert above.
        ENDED.fetch_add(1, Ordering::Release);
    }
}

thread_local! {
    static STATE: RefCell<Option<ThreadState>> = const { RefCell::new(None) };
}

/// The stream-thread hook: registers the calling thread with MMCSS once. Later calls on the same
/// thread do nothing, so a callback may call it every time without opening a second handle.
pub(crate) fn on_stream_thread_start() {
    // `try_with` fails only while the thread's locals are being destroyed; a callback cannot run
    // then, and registering a thread that is ending would leak the handle this module exists to
    // release.
    let _ = STATE.try_with(|slot| {
        let mut slot = slot.borrow_mut();
        if slot.is_some() {
            return;
        }
        STARTED.fetch_add(1, Ordering::Release);
        *slot = Some(match promote_current_thread_to_real_time(0, NOMINAL_SAMPLE_RATE) {
            Ok(handle) => {
                PROMOTED.fetch_add(1, Ordering::Relaxed);
                ThreadState::Registered(Some(handle))
            }
            Err(error) => {
                let boosted = set_time_critical();
                if !WARNED.swap(true, Ordering::Relaxed) {
                    tracing::warn!(
                        target: "regia_audio",
                        boosted,
                        "MMCSS registration refused ({error:?}); audio thread uses THREAD_PRIORITY_TIME_CRITICAL"
                    );
                }
                ThreadState::Fallback
            }
        });
    });
}

/// Raises the calling thread to `THREAD_PRIORITY_TIME_CRITICAL`. Returns whether Windows accepted.
#[allow(unsafe_code)]
fn set_time_critical() -> bool {
    use windows_sys::Win32::System::Threading::{
        GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_TIME_CRITICAL,
    };
    // SAFETY: `GetCurrentThread` returns the calling thread's pseudo-handle, which is always
    // valid on that thread and needs no closing; `SetThreadPriority` only reads it and the
    // priority constant.
    unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL) != 0 }
}

/// The hooked stream threads' lifecycle counts so far, process-wide.
pub(crate) fn thread_counts() -> super::StreamThreadCounts {
    // `ended` is read first: every ended thread has started, so `started >= ended` in the result.
    let ended = ENDED.load(Ordering::Acquire);
    let reverted = REVERTED.load(Ordering::Relaxed);
    super::StreamThreadCounts {
        started: STARTED.load(Ordering::Acquire),
        ended,
        registered: PROMOTED.load(Ordering::Relaxed),
        reverted,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;
    use crate::{AudioCapture, VoiceCaptureSettings};

    /// The counters are process-wide; tests that read them run one at a time.
    static SERIAL: Mutex<()> = Mutex::new(());

    /// Runs `body` on a fresh thread and joins it, so the thread's locals have been destroyed when
    /// this returns.
    fn on_thread(body: fn()) {
        std::thread::spawn(body).join().expect("stream-like thread");
    }

    #[test]
    fn a_thread_that_ends_reverts_its_registration() {
        let _serial = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let before = thread_counts();
        for _ in 0..8 {
            on_thread(|| {
                on_stream_thread_start();
                // A second call on the same thread opens nothing.
                on_stream_thread_start();
            });
        }
        let after = thread_counts();
        let made = after.registered - before.registered;
        let released = after.reverted - before.reverted;
        assert_eq!(after.started - before.started, 8, "one start per thread");
        assert_eq!(
            after.ended - before.ended,
            8,
            "a joined thread has released its state"
        );
        // MMCSS may be unavailable on a service-less host (the fallback path); then neither moves.
        assert!(made <= 8, "at most one registration per thread, made {made}");
        assert!(
            released >= made,
            "every registration of an ended thread is reverted: made {made}, reverted {released}"
        );
    }

    #[test]
    fn the_hook_is_idempotent_on_one_thread() {
        let _serial = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let before = thread_counts();
        on_thread(|| {
            on_stream_thread_start();
            assert!(
                STATE.with(|slot| slot.borrow().is_some()),
                "the first call records the thread's state"
            );
            on_stream_thread_start();
            on_stream_thread_start();
        });
        let after = thread_counts();
        assert_eq!(after.started - before.started, 1, "one thread, one start");
        assert!(
            after.registered - before.registered <= 1,
            "one thread, at most one registration"
        );
    }

    /// Loopback capture streams reopened per run. A leaked registration is at least one handle,
    /// so a leak shows as at least this many extra handles, far above [`LOOPBACK_SLACK`].
    const LOOPBACK_CYCLES: u64 = 32;
    /// Handles the count may stay above its baseline after the cycles: lazily created event and
    /// registry handles in the audio stack, not one per stream.
    const LOOPBACK_SLACK: i64 = 8;
    /// Failure guard: how long a condition the test waits for may take before the test fails.
    const GUARD: std::time::Duration = std::time::Duration::from_secs(5);

    /// This process's open kernel handles.
    #[allow(unsafe_code)]
    fn handle_count() -> u32 {
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessHandleCount};
        let mut count = 0u32;
        // SAFETY: `GetCurrentProcess` returns this process's pseudo-handle, valid for the
        // process's life and never closed; `GetProcessHandleCount` writes one `u32` through a
        // pointer to a live local.
        let ok = unsafe { GetProcessHandleCount(GetCurrentProcess(), &mut count) };
        assert_ne!(ok, 0, "GetProcessHandleCount failed");
        count
    }

    /// Polls `done` every 10 ms until it holds or [`GUARD`] passes. Returns whether it held.
    fn wait_for(mut done: impl FnMut() -> bool) -> bool {
        let deadline = std::time::Instant::now() + GUARD;
        while !done() {
            if std::time::Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        true
    }

    /// The capture side of ADR-12393 on real hardware, through the voice capture's own stream
    /// builder (`AudioCapture::start_on`, the path `AudioCapture::start` takes): every capture
    /// stream thread runs the stream-thread hook once, and dropping the capture joins the thread,
    /// which reverts its registration, so the process handle count returns to its baseline.
    ///
    /// `device` is the default output endpoint, which cpal's WASAPI host opens for input in
    /// loopback mode, so the capture path runs on a host without a microphone. Ignored by
    /// default: other lib tests that open real devices at the same time move the process-wide
    /// counts. Run it alone on a Windows host with an output device:
    /// `cargo test -p regia_audio --lib loopback_capture -- --ignored`.
    #[test]
    #[ignore = "opens real audio endpoints; run alone with --ignored on Windows"]
    fn reopened_loopback_capture_streams_do_not_grow_the_handle_count() {
        use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};

        let _serial = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let host = cpal::default_host();
        let Some(device) = host.default_output_device() else {
            eprintln!("skipped: no output device on this host");
            return;
        };
        let Ok(supported) = device.default_output_config() else {
            eprintln!("skipped: the output device reports no default config");
            return;
        };
        let format = supported.sample_format();
        let config = supported.config();
        // WASAPI loopback delivers packets only while the endpoint's engine runs; a render stream
        // writing silence keeps it running. Its callback does not run the hook.
        let render = device.build_output_stream_raw(
            config,
            format,
            |data: &mut cpal::Data, _: &cpal::OutputCallbackInfo| data.bytes_mut().fill(0),
            |error: cpal::Error| eprintln!("render error: {error}"),
            None,
        );
        let Some(render) = render.ok().filter(|stream| stream.play().is_ok()) else {
            eprintln!("skipped: the output device does not open for rendering");
            return;
        };

        let settings = VoiceCaptureSettings::default();
        // One capture stream's life: open it through the production builder, wait for a block
        // from this stream's own callback (each open gets fresh counters, so a block from an
        // earlier stream cannot count), then drop it. cpal's WASAPI `Stream::drop` joins the
        // stream thread, so the thread's hook state has been released when this returns.
        let cycle = || -> Result<bool, crate::AudioError> {
            let capture = AudioCapture::start_on(&device, config, format, &settings)?;
            let delivered = wait_for(|| capture.callback_blocks_published() > 0);
            drop(capture);
            Ok(delivered)
        };
        // Warm-up: the first streams create the handles the audio stack keeps for the process.
        for _ in 0..4 {
            match cycle() {
                Ok(true) => {}
                Ok(false) => {
                    eprintln!("skipped: the loopback capture stream delivers no blocks on this host");
                    return;
                }
                Err(error) => {
                    eprintln!("skipped: loopback capture does not open on this host ({error})");
                    return;
                }
            }
        }
        let before = thread_counts();
        assert_eq!(
            before.live(),
            0,
            "the warm-up capture threads have ended (their streams were joined)"
        );
        let baseline = handle_count();
        for index in 0..LOOPBACK_CYCLES {
            let delivered = cycle()
                .unwrap_or_else(|error| panic!("loopback capture stream {index} did not reopen: {error}"));
            assert!(delivered, "reopened loopback stream {index} delivered no block");
            let now = thread_counts();
            assert_eq!(
                now.live(),
                0,
                "dropping capture stream {index} ended its thread and released its state"
            );
        }
        // Handles the audio stack closes asynchronously (not per thread) get the guard's time.
        let mut after = handle_count();
        wait_for(|| {
            after = handle_count();
            i64::from(after) - i64::from(baseline) <= LOOPBACK_SLACK
        });
        let now = thread_counts();
        let started = now.started - before.started;
        let ended = now.ended - before.ended;
        let made = now.registered - before.registered;
        let released = now.reverted - before.reverted;
        drop(render);
        eprintln!(
            "loopback capture: {LOOPBACK_CYCLES} reopens, handles {baseline} -> {after}, \
             hooked threads started {started}, ended {ended}, \
             registrations made {made}, reverted {released}"
        );
        // The production capture callback runs the hook on every stream thread.
        assert_eq!(
            started, LOOPBACK_CYCLES,
            "every capture stream thread runs the stream-thread hook"
        );
        assert_eq!(ended, started, "every ended capture thread released its state");
        // MMCSS may refuse on a host without the service (the fallback path); then neither moves.
        assert!(
            made == 0 || made == LOOPBACK_CYCLES,
            "one registration per capture stream thread, made {made}"
        );
        assert_eq!(
            released, made,
            "every ended capture thread reverts its registration"
        );
        assert!(
            i64::from(after) - i64::from(baseline) <= LOOPBACK_SLACK,
            "{LOOPBACK_CYCLES} capture reopens left {} extra handles (baseline {baseline}, after {after})",
            i64::from(after) - i64::from(baseline)
        );
    }
}
