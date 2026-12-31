// SPDX-License-Identifier: MPL-2.0
//! Voice admission for many-unit scenes: the inaudible pre-cull, the per-cue start limit per
//! tick and the deterministic choice of which plays start (`Audio::voice_budget_stats`).

use regia_audio::{
    Audio, AudioEmitter, AudioSettings, CueEntry, DEFAULT_CUE_STARTS_PER_TICK, PlaybackParams, SoundAsset,
    SoundClip, SoundCue, SoundInstanceId,
};
use regia_core::math::Vec3;

const FRAME: f64 = 1.0 / 60.0;

fn headless() -> Audio {
    Audio::new(&AudioSettings {
        headless: true,
        ..AudioSettings::default()
    })
}

fn tone(len: usize) -> SoundAsset {
    let clip = SoundClip::new(vec![0.2; len], 48_000).expect("clip");
    SoundAsset::from_clip(&clip)
}

fn cue(name: &str) -> SoundCue {
    SoundCue::new(
        name,
        (0..3)
            .map(|i| CueEntry {
                asset: tone(4_800 + i * 480),
                weight: 1.0,
            })
            .collect(),
    )
}

fn emitter(max_distance: f32) -> AudioEmitter {
    AudioEmitter {
        max_distance,
        looping: false,
        autoplay: false,
        ..AudioEmitter::default()
    }
}

/// A positional play past the emitter's range never makes a voice and is counted as culled;
/// one inside the range still plays.
#[test]
fn an_out_of_range_positional_play_makes_no_voice() {
    let mut audio = headless();
    audio.register_cue(cue("shot"));
    let far = emitter(50.0);
    for i in 0..100 {
        let played = audio
            .play_cue_seeded_at("shot", i, Vec3::new(500.0 + i as f32, 0.0, 0.0), &far)
            .expect("registered");
        assert_eq!(played, None);
    }
    assert_eq!(audio.played_count(), 0, "a culled cue play is not a played one");
    audio
        .play_asset_at(
            &tone(4_800),
            PlaybackParams::default(),
            Vec3::new(0.0, 0.0, 900.0),
            &far,
        )
        .expect("queued");
    audio.drain();
    let stats = audio.voice_budget_stats();
    assert_eq!(
        stats.real + stats.virtual_voices,
        0,
        "no voice was allocated: {stats:?}"
    );
    assert_eq!(stats.culled_inaudible, 101, "every play counted as culled");

    let near = audio
        .play_cue_seeded_at("shot", 7, Vec3::new(10.0, 0.0, 0.0), &far)
        .expect("registered");
    assert!(near.is_some(), "a play in range still starts");
    assert_eq!(audio.voice_budget_stats().culled_inaudible, 101);
}

/// A 2D emitter (spatial blend below 1) is heard at any distance, so it is never culled.
#[test]
fn a_partly_flat_emitter_is_never_culled_by_distance() {
    let mut audio = headless();
    audio.register_cue(cue("shot"));
    let mut wide = emitter(50.0);
    wide.spatial_blend = 0.5;
    let played = audio
        .play_cue_seeded_at("shot", 1, Vec3::new(5_000.0, 0.0, 0.0), &wide)
        .expect("registered");
    assert!(played.is_some(), "half the gain is distance-free");
    assert_eq!(audio.voice_budget_stats().culled_inaudible, 0);
}

/// Positional plays of one cue stop at the default start limit within a tick, first come
/// first served, and start again on the next tick. Other cues keep their own count.
#[test]
fn positional_cue_starts_are_limited_per_tick() {
    let mut audio = headless();
    audio.register_cue(cue("shot"));
    audio.register_cue(cue("hit"));
    let near = emitter(500.0);
    let limit = DEFAULT_CUE_STARTS_PER_TICK as usize;
    let mut started = Vec::new();
    for i in 0..(limit as u64 + 5) {
        let at = Vec3::new(10.0 + i as f32, 0.0, 0.0);
        started.push(
            audio
                .play_cue_seeded_at("shot", i, at, &near)
                .expect("registered"),
        );
    }
    assert!(
        started[..limit].iter().all(Option::is_some),
        "the first {limit} start"
    );
    assert!(
        started[limit..].iter().all(Option::is_none),
        "the rest are refused"
    );
    assert_eq!(audio.voice_budget_stats().rate_limited, 5);
    assert!(
        audio
            .play_cue_seeded_at("hit", 0, Vec3::new(5.0, 0.0, 0.0), &near)
            .expect("registered")
            .is_some(),
        "another cue has its own count"
    );

    audio.tick(FRAME);
    assert!(
        audio
            .play_cue_seeded_at("shot", 99, Vec3::new(5.0, 0.0, 0.0), &near)
            .expect("registered")
            .is_some(),
        "a new tick opens a new window"
    );
}

/// Flat plays have no default limit; a per-cue override limits every place, and `None`
/// lifts the limit for positional plays too.
#[test]
fn cue_start_limit_overrides_apply_per_cue() {
    let mut audio = headless();
    audio.register_cue(cue("ui"));
    audio.register_cue(cue("shot"));
    for i in 0..20 {
        assert!(
            audio.play_cue_seeded("ui", i).expect("registered").is_some(),
            "flat play {i}"
        );
    }
    audio.tick(FRAME);
    audio.set_cue_starts_per_tick("ui", Some(2));
    let flat: Vec<bool> = (0..4)
        .map(|i| audio.play_cue_seeded("ui", i).expect("registered").is_some())
        .collect();
    assert_eq!(flat, vec![true, true, false, false]);

    audio.set_cue_starts_per_tick("shot", None);
    assert_eq!(audio.cue_starts_per_tick("shot"), None);
    let near = emitter(500.0);
    for i in 0..20 {
        let at = Vec3::new(10.0, 0.0, i as f32);
        assert!(
            audio
                .play_cue_seeded_at("shot", i, at, &near)
                .expect("registered")
                .is_some()
        );
    }
    audio.clear_cue_starts_per_tick("shot");
    assert_eq!(
        audio.cue_starts_per_tick("shot"),
        Some(DEFAULT_CUE_STARTS_PER_TICK)
    );
}

/// Runs a seeded many-unit burst and returns which plays started and the voice states.
fn run_burst() -> (Vec<Option<SoundInstanceId>>, Vec<(u64, bool)>) {
    let mut audio = headless();
    audio.register_cue(cue("shot"));
    audio.register_cue(cue("hit"));
    let weapon = emitter(200.0);
    let mut started = Vec::new();
    for frame in 0..30u64 {
        for unit in 0..120u64 {
            if (unit + frame) % 4 != 0 {
                continue;
            }
            let ring = 15.0 + (unit / 10) as f32 * 20.0;
            let angle = unit as f32 * 0.7;
            let at = Vec3::new(ring * angle.cos(), 0.0, ring * angle.sin());
            let name = if unit % 2 == 0 { "shot" } else { "hit" };
            started.push(
                audio
                    .play_cue_seeded_at(name, (unit << 32) | frame, at, &weapon)
                    .expect("registered"),
            );
        }
        audio.tick(FRAME);
    }
    let voices = audio
        .voice_list()
        .into_iter()
        .map(|voice| (voice.id.0, voice.real))
        .collect();
    (started, voices)
}

/// The same calls in the same order choose the same plays and the same real voices.
#[test]
fn admission_and_budget_choices_are_deterministic() {
    let (started_a, voices_a) = run_burst();
    let (started_b, voices_b) = run_burst();
    assert_eq!(started_a, started_b);
    assert_eq!(voices_a, voices_b);
    assert!(
        started_a.iter().any(Option::is_none),
        "some plays were refused or culled"
    );
    assert!(voices_a.iter().any(|(_, real)| *real));
}
