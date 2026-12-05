// SPDX-License-Identifier: MPL-2.0
//! Lockstep pacing of a media stream (ADR-10680, KI-AU-028): a paced stream stays within
//! `MEDIA_PACE_LEAD_SECS` / `MEDIA_PACE_LAG_SECS` of the frames its lockstep clock allows,
//! however far the output's pace drifts from the steps, and pacing that matches the output exactly
//! (render-out) changes no sample. Driven block by block with kira's mock info, no device.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use kira::Frame;
use kira::sound::{Sound, SoundData};
use regia_audio::media_feed::{
    MEDIA_PACE_LAG_SECS, MEDIA_PACE_LEAD_SECS, MediaStreamData, MediaStreamHandle, PcmFeed, PcmProducer,
};

const RATE: u32 = 48_000;
/// Feed frames due per lockstep step at 60 Hz.
const PER_STEP: u64 = 800;

fn stream() -> (PcmProducer, Box<dyn Sound>, MediaStreamHandle) {
    let (producer, consumer) = PcmFeed::channel(1, 1 << 20).expect("one channel is valid");
    let data = MediaStreamData::new(consumer, RATE, RATE, 1.0);
    let (sound, handle) = data.into_sound().expect("infallible");
    (producer, sound, handle)
}

/// Runs `steps` lockstep steps; each one pushes its 800 feed frames (a ramp, so position is
/// audible), sets the allowance (when `paced`) and mixes `device_frames` output frames. Returns
/// the largest |taken - due| seen after each block and the output samples.
fn run(paced: bool, steps: u64, device_frames: usize) -> (u64, Vec<f32>, MediaStreamHandle) {
    let (mut producer, mut sound, handle) = stream();
    let info = kira::info::MockInfoBuilder::new().build();
    let mut worst = 0u64;
    let mut heard = Vec::new();
    let mut fed = 0u64;
    for step in 0..steps {
        let chunk: Vec<f32> = (0..PER_STEP).map(|i| ((fed + i) % 997) as f32 / 1000.0).collect();
        fed += PER_STEP;
        producer.push(&chunk);
        let due = (step + 1) * PER_STEP;
        if paced {
            handle.pace(1, due);
        }
        let mut out = vec![Frame::ZERO; device_frames];
        sound.process(&mut out, 1.0 / f64::from(RATE), &info);
        heard.extend(out.iter().map(|f| f.left));
        if paced {
            let taken = handle.paced_frames_taken();
            worst = worst.max(taken.abs_diff(due));
        }
    }
    (worst, heard, handle)
}

/// The bound a paced stream keeps from its allowance: the lead or the lag, plus one output block
/// (the pacing acts once per block) and the stream's two-frame interpolation window.
fn bound(device_frames: usize) -> u64 {
    let lead = (f64::from(RATE) * MEDIA_PACE_LEAD_SECS) as u64;
    let lag = (f64::from(RATE) * MEDIA_PACE_LAG_SECS) as u64;
    lead.max(lag) + device_frames as u64 + 2
}

/// An output 25 % faster than the steps (1000 frames per 800-frame step): unpaced, it runs ahead
/// by 200 frames a step (12,000 frames, a quarter second, after a minute); paced, it holds silence
/// at the lead bound and never gets further ahead.
#[test]
fn a_fast_output_is_held_to_the_lockstep_clock() {
    let steps = 60;
    let (worst, _, handle) = run(true, steps, 1000);
    assert!(
        worst <= bound(1000),
        "a paced stream got {worst} frames from the clock (bound {})",
        bound(1000)
    );
    assert!(handle.pace_held_frames() > 0, "the fast output was held");
    // Control: the same output unpaced takes at the device's pace.
    let (_, _, free) = run(false, steps, 1000);
    assert!(!free.is_paced());
    assert_eq!(free.frames(), steps * 1000);
    assert_eq!(free.pace_held_frames(), 0);
}

/// An output 25 % slower than the steps (600 frames per step): paced, it skips the part of the
/// backlog past the lag bound, so the audio never falls further behind the clock.
#[test]
fn a_slow_output_skips_to_the_lockstep_clock() {
    let (worst, _, handle) = run(true, 120, 600);
    assert!(
        worst <= bound(600),
        "a paced stream fell {worst} frames behind the clock (bound {})",
        bound(600)
    );
    assert!(handle.pace_skipped_frames() > 0, "the slow output skipped");
}

/// Pacing whose allowance matches the output exactly (render-out steps its mixdown by the same
/// integer rule) changes no sample: the paced and unpaced outputs are identical.
#[test]
fn exact_pacing_changes_no_sample() {
    let (_, paced, handle) = run(true, 30, 800);
    let (_, free, _) = run(false, 30, 800);
    assert_eq!(paced, free);
    assert_eq!(handle.pace_held_frames(), 0);
    assert_eq!(handle.pace_skipped_frames(), 0);
}

/// A new epoch (the player's lockstep base moved: a seek, a rate change) restarts the stream's
/// count, so a smaller allowance after the move is not read as the output running ahead.
#[test]
fn a_new_epoch_restarts_the_count() {
    let (mut producer, mut sound, handle) = stream();
    let info = kira::info::MockInfoBuilder::new().build();
    producer.push(&vec![0.25; 48_000]);
    let mut out = vec![Frame::ZERO; 800];
    for step in 1..=10u64 {
        handle.pace(1, step * PER_STEP);
        sound.process(&mut out, 1.0 / f64::from(RATE), &info);
    }
    assert!(handle.paced_frames_taken() >= 8_000);
    handle.pace(2, PER_STEP);
    sound.process(&mut out, 1.0 / f64::from(RATE), &info);
    assert!(
        out.iter().all(|f| f.left != 0.0),
        "the first block of the new epoch plays (held {})",
        handle.pace_held_frames()
    );
    assert!(handle.paced_frames_taken() <= 2 * PER_STEP);
    handle.unpace();
    assert!(!handle.is_paced());
}

/// An output that starts ten steps late (8,000 frames due, none taken) skips only the part past
/// the lag bound (5,600 frames) and plays on from 50 ms behind the clock, so a late start loses no
/// more of the clip than it must.
#[test]
fn a_late_output_skips_only_past_the_lag_bound() {
    let (mut producer, mut sound, handle) = stream();
    let info = kira::info::MockInfoBuilder::new().build();
    producer.push(&vec![0.25; 16_000]);
    handle.pace(1, 10 * PER_STEP);
    let mut out = vec![Frame::ZERO; 800];
    sound.process(&mut out, 1.0 / f64::from(RATE), &info);
    let lag = (f64::from(RATE) * MEDIA_PACE_LAG_SECS) as u64;
    assert_eq!(handle.pace_skipped_frames(), 10 * PER_STEP - lag);
    let taken = handle.paced_frames_taken();
    assert!(
        (10 * PER_STEP - lag + 800..=10 * PER_STEP - lag + 802).contains(&taken),
        "taken {taken}"
    );
    // The stream's first output frame interpolates from silence (a fresh stream); every later
    // one is the clip's.
    assert!(
        out[1..].iter().all(|f| f.left != 0.0),
        "the block after the skip plays"
    );
}
