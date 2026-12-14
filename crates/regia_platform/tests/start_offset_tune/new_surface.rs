// SPDX-License-Identifier: MPL-2.0
//! What ADR-12531 added to the pacing API: the start offset tuner, its switch on the pacer and its
//! fields in [`FrameSteadyStart`].

use regia_platform::frame_pacing::{
    FrameSteadyStart, MAX_TUNED_OFFSET_NS, StartOffsetTuner, TUNE_STEP_NS, TUNE_WINDOW,
};

use super::{MS, PERIOD, long_intervals, phone, run};

/// Feeds one window of `TUNE_WINDOW` frames that each waited `wait_ns` in acquire, with `late`
/// late starts in the window, and returns the tuner's offset after it.
fn window(tuner: &mut StartOffsetTuner, late_total: &mut u64, wait_ns: u64, late: u64) -> i64 {
    let mut offset = tuner.offset_ns();
    for i in 0..TUNE_WINDOW as u64 {
        if i < late {
            *late_total += 1;
        }
        offset = tuner.frame(wait_ns, *late_total, PERIOD);
    }
    offset
}

#[test]
fn the_tuner_steps_later_while_frames_wait_in_acquire_up_to_its_cap() {
    let mut tuner = StartOffsetTuner::default();
    let mut late = 0;
    assert_eq!(tuner.offset_ns(), 0);
    // A window not yet full changes nothing.
    for _ in 0..TUNE_WINDOW - 1 {
        assert_eq!(tuner.frame(6 * MS, late, PERIOD), 0);
    }
    assert_eq!(tuner.frame(6 * MS, late, PERIOD), TUNE_STEP_NS);
    let steps: Vec<i64> = (0..6).map(|_| window(&mut tuner, &mut late, 6 * MS, 0)).collect();
    assert_eq!(
        steps,
        [2, 3, 4, 4, 4, 4].map(|n| n * TUNE_STEP_NS),
        "1 ms per window, capped"
    );
    assert_eq!(MAX_TUNED_OFFSET_NS, 4 * TUNE_STEP_NS);
}

#[test]
fn the_tuner_holds_when_the_waits_are_short() {
    let mut tuner = StartOffsetTuner::default();
    let mut late = 0;
    // An eighth of a period is the line; a tenth of the frames may wait longer.
    for _ in 0..4 {
        assert_eq!(window(&mut tuner, &mut late, PERIOD / 8, 0), 0);
    }
    for i in 0..TUNE_WINDOW {
        let wait = if i < TUNE_WINDOW / 10 { 8 * MS } else { MS };
        tuner.frame(wait, late, PERIOD);
    }
    assert_eq!(tuner.offset_ns(), 0, "the 90th percentile is what counts");
}

#[test]
fn late_starts_step_the_tuner_back_and_lower_its_ceiling() {
    let mut tuner = StartOffsetTuner::default();
    let mut late = 0;
    for _ in 0..3 {
        window(&mut tuner, &mut late, 6 * MS, 0);
    }
    assert_eq!(tuner.offset_ns(), 3 * TUNE_STEP_NS);
    // Up to one late start in 32 frames is the usual rate on the grid: no step.
    assert_eq!(window(&mut tuner, &mut late, 0, 3), 3 * TUNE_STEP_NS);
    // More is the offset leaving too little time before the next slot.
    assert_eq!(window(&mut tuner, &mut late, 6 * MS, 10), 2 * TUNE_STEP_NS);
    // The long waits are still there, but the ceiling stays where starts turned late.
    for _ in 0..4 {
        assert_eq!(window(&mut tuner, &mut late, 6 * MS, 0), 2 * TUNE_STEP_NS);
    }
    assert_eq!(window(&mut tuner, &mut late, 6 * MS, 10), TUNE_STEP_NS);
    assert_eq!(window(&mut tuner, &mut late, 6 * MS, 10), 0);
    assert_eq!(
        window(&mut tuner, &mut late, 6 * MS, 10),
        0,
        "never below the set offset"
    );
}

#[test]
fn the_steady_start_resource_has_the_tuner_on() {
    let steady = FrameSteadyStart::default();
    assert!(steady.auto_offset);
    assert_eq!(steady.tuned_offset_ns, 0);
}

#[test]
fn the_pacer_reports_the_tuned_offset_and_can_switch_it_off() {
    let mut pacer = phone();
    assert_eq!(pacer.tuned_offset_ns(), 0);
    run(&mut pacer, 1500);
    let tuned = pacer.tuned_offset_ns();
    assert!(
        tuned > 0 && tuned <= MAX_TUNED_OFFSET_NS,
        "the tuner found an offset: {tuned}"
    );
    // Off: the frames start on the tick again and the slow compositor cycles are back.
    let mut pacer = phone();
    pacer.set_auto_offset(false);
    let rows = run(&mut pacer, 1500);
    assert_eq!(
        pacer.tuned_offset_ns(),
        0,
        "the tuner does not look while it is off"
    );
    let long = long_intervals(&rows[1000..]);
    assert!(
        long.len() > 20,
        "one slow cycle in eight runs past its slot: {}",
        long.len()
    );
}
