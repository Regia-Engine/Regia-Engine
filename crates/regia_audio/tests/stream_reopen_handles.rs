// SPDX-License-Identifier: MPL-2.0
//! Windows: reopening the audio output and the voice capture stream does not grow the process's
//! kernel handle count (ADR-12393).
//!
//! Each WASAPI stream runs on a thread of its own that is registered with MMCSS. A registration
//! that is never reverted leaves its handle behind when the thread ends, so N reopens would add
//! N handles. Here the count has to come back to its baseline, within a small slack for handles
//! the audio stack opens lazily, once the old streams' threads have ended.
//!
//! The tests need a real output device (and an input device for the capture test). Without one
//! they print why and pass, as the other device-dependent audio tests do.

#![cfg(windows)]
// `GetProcessHandleCount` is a Win32 call; the one site states why it is sound.
#![allow(unsafe_code)]

use std::sync::Mutex;
use std::time::{Duration, Instant};

use regia_audio::{Audio, AudioCapture, AudioSettings, VoiceCaptureSettings, stream_thread_counts};

/// Reopens per test. Each leaked registration is at least one handle, so a leak shows as at
/// least `CYCLES` extra handles, far above [`SLACK`].
const CYCLES: u32 = 32;
/// Handles the count may stay above its baseline after the cycles: lazily created event and
/// registry handles in the audio stack, not one per stream.
const SLACK: i64 = 8;
/// Failure guard: how long a reopened stream may take to run its first data callback.
const FIRST_BLOCK: Duration = Duration::from_secs(5);
/// Failure guard: how long an old output stream's thread may take to end. kira's stream manager
/// checks its stop flag every 500 ms before it drops the stream and joins the stream thread.
const SETTLE: Duration = Duration::from_secs(10);

/// The handle counts are process-wide, so the two tests run one at a time.
static SERIAL: Mutex<()> = Mutex::new(());

/// This process's open kernel handles.
fn handle_count() -> u32 {
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessHandleCount};
    let mut count = 0u32;
    // SAFETY: `GetCurrentProcess` returns this process's pseudo-handle, valid for the process's
    // life and never closed; `GetProcessHandleCount` writes one `u32` through a pointer to a live
    // local.
    let ok = unsafe { GetProcessHandleCount(GetCurrentProcess(), &mut count) };
    assert_ne!(ok, 0, "GetProcessHandleCount failed");
    count
}

/// Polls `done` every 10 ms until it holds or `timeout` passes. Returns whether it held. The
/// timeout only bounds a failure; every wait ends on its condition.
fn wait_for(timeout: Duration, mut done: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if done() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Waits for the handle count to come back within [`SLACK`] of `baseline`, up to [`SETTLE`]:
/// handles the audio stack closes asynchronously, not per stream thread. Returns the last count.
fn settled_count(baseline: u32) -> u32 {
    let mut now = handle_count();
    wait_for(SETTLE, || {
        now = handle_count();
        i64::from(now) - i64::from(baseline) <= SLACK
    });
    now
}

/// Frames the output has rendered, 0 before its first block.
fn rendered(audio: &Audio) -> u64 {
    audio.sample_clock().map_or(0, |clock| clock.frames)
}

/// Waits until exactly one hooked stream thread runs and it started after `started_before`
/// threads had: the newest stream's thread has run its first data callback (its initialization
/// acknowledgment), and every older stream's thread has ended and released its registration
/// (their teardown acknowledgments).
fn only_new_stream_runs(started_before: u64) -> bool {
    wait_for(SETTLE, || {
        let now = stream_thread_counts();
        now.started > started_before && now.live() == 1
    })
}

/// Suspends and resumes the output, then waits for the new stream's own thread to run and the
/// old one's to end, and for the new stream to render.
fn reopen_output(audio: &mut Audio) {
    let started_before = stream_thread_counts().started;
    audio.suspend_output();
    assert!(
        wait_for(FIRST_BLOCK, || audio.resume_output()),
        "the output device did not reopen"
    );
    assert!(
        only_new_stream_runs(started_before),
        "the reopened output stream's thread did not start, or an old one did not end: {:?}",
        stream_thread_counts()
    );
    // The old stream's thread has ended, so the shared clock now moves only through the new
    // stream.
    let frames = rendered(audio);
    assert!(
        wait_for(FIRST_BLOCK, || rendered(audio) > frames),
        "the reopened output did not render"
    );
}

/// Stops and resumes the capture stream, then waits for the new stream's first block.
fn reopen_capture(capture: &mut AudioCapture) {
    let started_before = stream_thread_counts().started;
    capture.stop();
    // Dropping the stream joins its thread (cpal's WASAPI `Stream::drop`), so its hook state has
    // been released.
    assert_eq!(
        stream_thread_counts().live(),
        0,
        "the stopped capture stream's thread has ended"
    );
    capture.resume().expect("the input device reopens");
    // Each opened stream gets fresh counters, so a block counted here is the new stream's own.
    assert!(
        wait_for(FIRST_BLOCK, || capture.callback_blocks_published() > 0),
        "the reopened capture stream delivered no block"
    );
    assert!(
        stream_thread_counts().started > started_before,
        "the reopened capture stream's thread ran the stream-thread hook"
    );
}

/// No hooked stream thread from an earlier test is still running.
fn no_stream_threads() -> bool {
    wait_for(SETTLE, || stream_thread_counts().live() == 0)
}

#[test]
fn reopening_the_output_does_not_grow_the_handle_count() {
    let _serial = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    assert!(no_stream_threads(), "an earlier stream thread is still running");
    let started_before = stream_thread_counts().started;
    let mut audio = Audio::new(&AudioSettings {
        headless: false,
        ..AudioSettings::default()
    });
    if audio.is_headless() || !wait_for(FIRST_BLOCK, || rendered(&audio) > 0) {
        eprintln!("skipped: no output device renders on this host");
        return;
    }
    assert!(
        only_new_stream_runs(started_before),
        "the output stream's thread did not run the stream-thread hook: {:?}",
        stream_thread_counts()
    );
    // Warm-up: the first reopens create the handles the audio stack keeps for the process.
    for _ in 0..4 {
        reopen_output(&mut audio);
    }
    let baseline = handle_count();
    for _ in 0..CYCLES {
        reopen_output(&mut audio);
    }
    let after = settled_count(baseline);
    eprintln!("output: {CYCLES} reopens, handles {baseline} -> {after}");
    drop(audio);
    // The last stream's thread ends too, so the next test starts with none running.
    assert!(
        no_stream_threads(),
        "the dropped output's stream thread did not end"
    );
    assert!(
        i64::from(after) - i64::from(baseline) <= SLACK,
        "{CYCLES} output reopens left {} extra handles (baseline {baseline}, after {after})",
        i64::from(after) - i64::from(baseline)
    );
}

#[test]
fn reopening_the_capture_stream_does_not_grow_the_handle_count() {
    let _serial = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    assert!(no_stream_threads(), "an earlier stream thread is still running");
    let mut capture = match AudioCapture::start(&VoiceCaptureSettings::default()) {
        Ok(capture) => capture,
        Err(error) => {
            eprintln!("skipped: no input device opens on this host ({error})");
            return;
        }
    };
    if !wait_for(FIRST_BLOCK, || capture.callback_blocks_published() > 0) {
        eprintln!("skipped: the input device delivers no blocks on this host");
        return;
    }
    for _ in 0..4 {
        reopen_capture(&mut capture);
    }
    let baseline = handle_count();
    for _ in 0..CYCLES {
        reopen_capture(&mut capture);
    }
    let after = settled_count(baseline);
    eprintln!("capture: {CYCLES} reopens, handles {baseline} -> {after}");
    assert!(
        i64::from(after) - i64::from(baseline) <= SLACK,
        "{CYCLES} capture reopens left {} extra handles (baseline {baseline}, after {after})",
        i64::from(after) - i64::from(baseline)
    );
}
