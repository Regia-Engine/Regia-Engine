// SPDX-License-Identifier: MPL-2.0
//! The start offset tuner (ADR-12531): a frame released on the vsync grid starts late enough that
//! its swapchain acquire does not wait for the compositor to hand the last image back.
//!
//! The TEST Pixel 9 Pro behind it: a frame that starts on its tick asks for its swapchain image a
//! few milliseconds later, while the compositor, woken by the same tick, is still returning the
//! image it latched. Most cycles the image comes back in time; a slow compositor cycle keeps the
//! frame in acquire for 6 to 9 ms, the frame runs past its slot, and that interval is long. In
//! one session, intervals over 1.05x the period in 600 frames: 10 to 20 at offset 0, 2 at
//! +2 ms, 1 at +4 ms, 24 at -2 ms.
//!
//! The tests run a phone on virtual time, as `steady_start` does: reading the pacer's clock moves
//! the time on and delivers the ticks that are due, so no assertion depends on the wall clock.
//! The regression test uses nothing newer than ADR-5946's API, so on that code it builds and
//! fails.

use std::cell::RefCell;
use std::sync::Arc;
use std::time::Duration;

use regia_platform::frame_pacing::{
    DEFAULT_WAKE_AHEAD_NS, DisplayPacer, FramePacingSettings, PacingCost, PacingMode, PacingSource,
    VsyncTicks,
};

/// What ADR-12531 added to the API. Kept apart so that the regression test builds against
/// ADR-5946's API alone and shows the old behavior failing it.
#[path = "start_offset_tune/new_surface.rs"]
mod new_surface;

const US: u64 = 1_000;
const MS: u64 = 1_000_000;
/// The stand-in panel: 60 Hz.
const PERIOD: u64 = 16_666_667;
/// What one read of the clock moves the virtual time on by.
const STEP: u64 = 2 * US;
/// The tick's callback reaches the vsync thread this long after the tick.
const DELIVERY: u64 = 500 * US;
/// A frame's work from its start to its swapchain acquire.
const BEFORE_ACQUIRE: u64 = 3 * MS;
/// A frame's work from its acquired image to its present.
const AFTER_ACQUIRE: u64 = 10 * MS;
/// When the compositor hands the last image back, after the tick it woke on.
const HANDBACK: u64 = 5 * MS;
/// The same, on the slow compositor cycle that comes every eighth tick.
const SLOW_HANDBACK: u64 = 9 * MS;

/// The vsync source and the clock of a phone on virtual time.
struct Phone {
    now: u64,
    ticks: Arc<VsyncTicks>,
    /// The index of the next tick to deliver.
    next: u64,
}

impl Phone {
    /// Delivers every tick whose callback has run by now.
    fn deliver(&mut self) {
        loop {
            let tick = self.next * PERIOD;
            let at = tick + DELIVERY;
            if at > self.now {
                break;
            }
            self.ticks.tick_delivered(tick, at);
            self.next += 1;
        }
    }
}

thread_local! {
    /// The phone of the test on this thread.
    #[cfg_attr(
        target_os = "android",
        expect(
            clippy::missing_const_for_thread_local,
            reason = "ADR-12692: Clippy #13422 misreads Android's const TLS expansion"
        )
    )]
    static PHONE: RefCell<Option<Phone>> = const { RefCell::new(None) };
}

fn with_phone<R>(f: impl FnOnce(&mut Phone) -> R) -> R {
    PHONE.with_borrow_mut(|phone| f(phone.as_mut().expect("a phone on this thread")))
}

/// The pacer's clock: every read is `STEP` later, and the ticks due by then have arrived.
fn clock() -> u64 {
    with_phone(|phone| {
        phone.now += STEP;
        phone.deliver();
        phone.now
    })
}

fn now() -> u64 {
    with_phone(|phone| phone.now)
}

/// The frame's work: the time moves to `to` with the ticks on the way delivered.
fn work_until(to: u64) {
    with_phone(|phone| {
        phone.now = phone.now.max(to);
        phone.deliver();
    });
}

fn settings() -> FramePacingSettings {
    FramePacingSettings {
        mode: PacingMode::Auto,
        cost: PacingCost::Work,
        ..Default::default()
    }
}

/// A pacer with the wake-ahead on a phone whose first eight ticks have arrived.
fn phone() -> DisplayPacer {
    let ticks = VsyncTicks::new();
    PHONE.set(Some(Phone {
        now: 0,
        ticks: ticks.clone(),
        next: 1,
    }));
    work_until(8 * PERIOD + 3 * MS);
    let mut pacer = DisplayPacer::new(ticks, PacingSource::Choreographer, clock);
    pacer.set_wake_ahead(Some(DEFAULT_WAKE_AHEAD_NS));
    pacer
}

/// One frame that starts now: its work up to the acquire, the wait for the compositor's image,
/// its work after. Returns the frame's cost and its time blocked in acquire.
fn frame() -> (u64, u64) {
    let start = now();
    let acquire = start + BEFORE_ACQUIRE;
    // The compositor cycle that hands the image back woke on the last tick at or before the start.
    let tick = start / PERIOD;
    let handback = tick * PERIOD
        + if tick.is_multiple_of(8) {
            SLOW_HANDBACK
        } else {
            HANDBACK
        };
    let wait = handback.saturating_sub(acquire);
    let end = acquire + wait + AFTER_ACQUIRE;
    work_until(end);
    (end - start, wait)
}

/// Runs `frames` frames on the compositor of [`frame`] and returns each frame's start and its
/// swapchain wait.
fn run(pacer: &mut DisplayPacer, frames: usize) -> Vec<(u64, u64)> {
    let mut out = Vec::with_capacity(frames);
    for _ in 0..frames {
        let start = now();
        let (cost, wait) = frame();
        let (cost, wait) = (Duration::from_nanos(cost), Duration::from_nanos(wait));
        let waited = pacer.pace_frame(cost, wait, None, settings());
        // The trace row closes the frame as the runner's does.
        let _row = pacer.trace_row(cost, wait, waited);
        out.push((start, wait.as_nanos() as u64));
    }
    out
}

/// The intervals over 1.05 periods between the starts of `rows`.
fn long_intervals(rows: &[(u64, u64)]) -> Vec<u64> {
    rows.windows(2)
        .map(|w| w[1].0 - w[0].0)
        .filter(|gap| gap * 100 > PERIOD * 105)
        .collect()
}

/// The regression test of ADR-12531. It uses nothing newer than ADR-5946's API; on that code
/// every slow compositor cycle keeps its frame in acquire past the slot, one long interval in
/// eight.
#[test]
fn frames_settle_out_of_the_compositors_way() {
    let mut pacer = phone();
    let rows = run(&mut pacer, 1500);
    // The tuner looks at 120 frames at a time: well settled after 1,000.
    let settled = &rows[1000..];
    let long = long_intervals(settled);
    let waits = settled.iter().filter(|(_, wait)| *wait > PERIOD / 8).count();
    assert!(
        long.is_empty(),
        "{} of {} intervals over 1.05 periods after settling ({} frames waited over an eighth of a period \
         in acquire): {:?}",
        long.len(),
        settled.len() - 1,
        waits,
        &long[..long.len().min(8)],
    );
}
