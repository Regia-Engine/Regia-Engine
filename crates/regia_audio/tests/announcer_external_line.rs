// SPDX-License-Identifier: MPL-2.0
//! The simulation already chose a variation. The announcer plays that clip.
//!
//! Offline renderer only: a fixed tick count, no wall-clock pacing. Three tones in one bank
//! are far enough apart that a Goertzel read names the clip that actually reached the mixer.

use regia_audio::{
    AnnounceOutcome, AnnouncePriority, AnnouncerBank, Audio, AudioSettings, SoundAsset, SoundClip,
};

const RATE: u32 = 48_000;
const FRAME: f64 = 1.0 / 60.0;

fn headless() -> Audio {
    Audio::new(&AudioSettings {
        headless: true,
        ..AudioSettings::default()
    })
}

fn tone(hz: f32, seconds: f64, amp: f32) -> SoundAsset {
    let len = (seconds * f64::from(RATE)) as usize;
    let samples: Vec<f32> = (0..len)
        .map(|i| ((i as f32 / RATE as f32) * hz * std::f32::consts::TAU).sin() * amp)
        .collect();
    SoundAsset::from_clip(&SoundClip::new(samples, RATE).expect("sine clip"))
}

fn channels(frames: &[f32]) -> (Vec<f32>, Vec<f32>) {
    let left: Vec<f32> = frames.iter().step_by(2).copied().collect();
    let right: Vec<f32> = frames.iter().skip(1).step_by(2).copied().collect();
    (left, right)
}

fn goertzel(samples: &[f32], hz: f32, rate: f32) -> f32 {
    let k = 2.0 * std::f32::consts::PI * hz / rate;
    let coeff = 2.0 * k.cos();
    let (mut s1, mut s2) = (0.0f32, 0.0f32);
    for &x in samples {
        let s0 = x + coeff * s1 - s2;
        s2 = s1;
        s1 = s0;
    }
    (s1 * s1 + s2 * s2 - coeff * s1 * s2).max(0.0).sqrt() / samples.len().max(1) as f32
}

fn tone_level(frames: &[f32], hz: f32) -> f32 {
    let (left, right) = channels(frames);
    goertzel(&left, hz, RATE as f32).max(goertzel(&right, hz, RATE as f32))
}

/// Renders `seconds` with a fixed step. Static clips do not need a streaming decoder, so this
/// does not sleep.
fn render(audio: &mut Audio, seconds: f64) -> Vec<f32> {
    let mut out = Vec::new();
    let frames_per_tick = (RATE as f64 * FRAME) as usize;
    let ticks = (seconds / FRAME).round() as usize;
    for _ in 0..ticks {
        audio.tick(FRAME);
        out.extend_from_slice(&audio.render_offline(frames_per_tick).expect("offline"));
    }
    out
}

fn callout_bank() -> AnnouncerBank {
    // Distinct lengths so the played-log entry names the index even before the spectrum does.
    AnnouncerBank::new(
        vec![
            tone(440.0, 0.25, 0.5),
            tone(660.0, 0.40, 0.5),
            tone(880.0, 0.55, 0.5),
        ],
        AnnouncePriority::High,
    )
}

/// The sim passed variation index 1. The mixer must contain that clip and not the other two.
#[test]
fn external_line_id_plays_that_line() {
    let mut audio = headless();
    audio.register_announcer_bank("callout", callout_bank());

    let outcome = audio.announce_line("callout", 1);
    assert_eq!(outcome, AnnounceOutcome::Started);
    assert_eq!(audio.announcer_line(), Some(("callout", 1)));

    let heard = render(&mut audio, 0.2);
    let chosen = tone_level(&heard, 660.0);
    let other_low = tone_level(&heard, 440.0);
    let other_high = tone_level(&heard, 880.0);
    assert!(chosen > 0.02, "the chosen line is audible: {chosen}");
    assert!(
        other_low < chosen * 0.25,
        "rotation must not play line 0: {other_low} vs {chosen}"
    );
    assert!(
        other_high < chosen * 0.25,
        "rotation must not play line 2: {other_high} vs {chosen}"
    );
}

/// An index outside the bank is refused and the line already playing stays up.
#[test]
fn an_out_of_range_line_id_does_not_stop_the_current_line() {
    let mut audio = headless();
    audio.register_announcer_bank("callout", callout_bank());
    assert_eq!(audio.announce_line("callout", 1), AnnounceOutcome::Started);

    assert_eq!(audio.announce_line("callout", 3), AnnounceOutcome::Rejected);
    assert_eq!(audio.announce_line("missing", 0), AnnounceOutcome::Rejected);
    assert_eq!(audio.announcer_line(), Some(("callout", 1)));

    let heard = render(&mut audio, 0.2);
    let chosen = tone_level(&heard, 660.0);
    assert!(chosen > 0.02, "the original line is still audible: {chosen}");
    assert!(tone_level(&heard, 440.0) < chosen * 0.25);
    assert!(tone_level(&heard, 880.0) < chosen * 0.25);
}

/// A low line queued with an index plays that clip once the channel frees.
#[test]
fn queued_external_line_id_plays_when_the_channel_frees() {
    let mut audio = headless();
    audio.register_announcer_bank(
        "callout",
        AnnouncerBank::new(vec![tone(440.0, 0.12, 0.5)], AnnouncePriority::High),
    );
    audio.register_announcer_bank(
        "aside",
        AnnouncerBank::new(
            vec![tone(330.0, 0.25, 0.5), tone(990.0, 0.25, 0.5)],
            AnnouncePriority::Low,
        ),
    );

    assert_eq!(audio.announce_line("callout", 0), AnnounceOutcome::Started);
    assert_eq!(audio.announce_line("aside", 1), AnnounceOutcome::Queued);
    assert_eq!(audio.announcer_queued(), Some("aside"));

    // The callout is 0.12 s. Past that, the tick that sees it end starts the queued line.
    let _ = render(&mut audio, 0.2);
    let heard = render(&mut audio, 0.15);
    let chosen = tone_level(&heard, 990.0);
    let other = tone_level(&heard, 330.0);
    assert!(chosen > 0.02, "the queued index is audible: {chosen}");
    assert!(
        other < chosen * 0.25,
        "the other aside clip stayed quiet: {other}"
    );
    assert_eq!(audio.announcer_line(), Some(("aside", 1)));
}

/// With no index, rotation still picks, and it does not immediately repeat the external line.
#[test]
fn announce_without_a_line_id_still_rotates_and_skips_the_external_pick() {
    let mut audio = headless();
    audio.register_announcer_bank(
        "callout",
        AnnouncerBank::new(
            vec![
                tone(200.0, 0.1, 0.5),
                tone(400.0, 0.1, 0.5),
                tone(800.0, 0.1, 0.5),
            ],
            AnnouncePriority::High,
        ),
    );
    assert_eq!(audio.announce_line("callout", 1), AnnounceOutcome::Started);
    assert_eq!(audio.announcer_line(), Some(("callout", 1)));
    let _ = render(&mut audio, 0.25);
    assert!(audio.announcer_line().is_none(), "the named line has ended");

    assert_eq!(audio.announce("callout"), AnnounceOutcome::Started);
    let played = audio.announcer_line().expect("rotation started a line");
    assert_eq!(played.0, "callout");
    assert_ne!(
        played.1, 1,
        "rotation must not redraw the line the sim just played"
    );
}
