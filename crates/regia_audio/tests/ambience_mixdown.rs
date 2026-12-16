// SPDX-License-Identifier: MPL-2.0
//! Ambience in a render-out mixdown (ADR-14742), through the `AudioPlugin` systems and the offline
//! mixer: the ambience bed and an `.ambience.ron` file hold through the pre-roll blocks and restart
//! on the block after `release_mixdown_ambience`, every loop from its first sample at its settled
//! level and the file from its seed at clock 0. So the take does not depend on the pre-roll length
//! or on how long the ambience played before it.

use std::time::Duration;

use regia_app::{App, TimeUpdateStrategy};
use regia_audio::{
    AmbienceBed, AmbienceDef, Audio, AudioPlugin, AudioSettings, BedDrive, BedLayer, MixdownAmbience,
    MixdownSettings, SoundAsset, SoundAssets, SoundClip,
};

const RATE: u32 = 48_000;
/// 30 fps: 1600 sample frames per app frame.
const PER_FRAME: usize = 1_600;
const FRAMES: usize = 40;

/// A room tone and one call every 0.55 s at the listener.
const GLADE: &str = r#"( version: 1, name: "glade", seed: 11,
    beds: [( name: "room", sound: Some("steady"), drive: Constant, curve: [(1.0, -12.0)] )],
    one_shots: [( name: "call", sounds: ["call"], interval_secs: (0.55, 0.55),
                  distance_m: (0.0, 0.0), volume_db: (-12.0, -12.0) )] )"#;

fn clip(samples: Vec<f32>) -> SoundAsset {
    SoundAsset::from_clip(&SoundClip::new(samples, RATE).expect("a valid clip"))
}

/// A one-second loop, loud for four frames from half a frame in, silent elsewhere: its phase in
/// the take shows where the loop started.
fn marker() -> SoundAsset {
    let on = PER_FRAME / 2..PER_FRAME / 2 + 4 * PER_FRAME;
    clip(
        (0..RATE as usize)
            .map(|i| if on.contains(&i) { 0.5 } else { 0.0 })
            .collect(),
    )
}

fn app() -> App {
    let mut app = App::new();
    app.insert_resource(AudioSettings {
        headless: true,
        ..Default::default()
    });
    app.add_plugins(AudioPlugin);
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_nanos(
        1_000_000_000 / 30,
    )));
    let mut sounds = SoundAssets::default();
    sounds.add("marker", marker());
    sounds.add("steady", clip(vec![0.5; RATE as usize]));
    sounds.add("call", clip(vec![0.5; RATE as usize / 10]));
    app.insert_resource(sounds);
    app.insert_resource(AmbienceBed::with_layers(vec![
        BedLayer {
            sound: Some("marker".into()),
            ..BedLayer::new("marker", BedDrive::Constant, vec![(1.0, -6.0)])
        },
        BedLayer {
            sound: Some("steady".into()),
            ..BedLayer::new("steady", BedDrive::Constant, vec![(1.0, -12.0)])
        },
    ]));
    app.world_mut()
        .resource_mut::<Audio>()
        .play_ambience(AmbienceDef::from_ron(GLADE).expect("the file parses"))
        .expect("the file plays");
    app
}

/// What a take saw: the `Ambience` stem, the file's clock and its calls at the end.
struct Take {
    stem: Vec<f32>,
    clock_secs: f64,
    calls: u64,
}

/// Plays the ambience live for `live` frames, then runs a mixdown with `pre_roll` held blocks
/// (the arming frame and the warm-up frames) and [`FRAMES`] frames after the release.
fn take(live: usize, pre_roll: usize) -> Take {
    let mut app = app();
    for _ in 0..live {
        app.update();
        app.world_mut()
            .resource_mut::<Audio>()
            .render_offline(PER_FRAME)
            .expect("the headless output renders");
    }
    let settings = MixdownSettings {
        sample_rate: RATE,
        stems: vec!["Ambience".into()],
    };
    app.world_mut()
        .resource_mut::<Audio>()
        .begin_mixdown(&settings)
        .expect("the mixdown starts");
    for block in 0..pre_roll {
        app.update();
        let mut audio = app.world_mut().resource_mut::<Audio>();
        assert_eq!(audio.mixdown_ambience(), MixdownAmbience::Held);
        assert_eq!(
            audio.real_voice_count(),
            0,
            "pre-roll block {block} starts no voice"
        );
        let out = audio.render_mixdown(PER_FRAME).expect("a block");
        assert!(
            out.mix.iter().chain(&out.stems[0]).all(|s| *s == 0.0),
            "pre-roll block {block} is silent"
        );
    }
    let clock_held = app.world().resource::<Audio>().ambience_files()[0].clock_secs;
    assert!(app.world_mut().resource_mut::<Audio>().release_mixdown_ambience());
    assert!(
        !app.world_mut().resource_mut::<Audio>().release_mixdown_ambience(),
        "a second release changes nothing"
    );
    let restarted = &app.world().resource::<Audio>().ambience_files()[0];
    assert_eq!(
        restarted.clock_secs, 0.0,
        "the file restarts at clock 0 (held at {clock_held})"
    );
    assert_eq!(restarted.calls_played, 0);
    let mut stem = Vec::with_capacity(FRAMES * PER_FRAME * 2);
    for frame in 0..FRAMES {
        app.update();
        let mut audio = app.world_mut().resource_mut::<Audio>();
        if frame == 0 {
            assert_eq!(audio.mixdown_ambience(), MixdownAmbience::Restart);
            assert_eq!(
                audio.real_voice_count(),
                3,
                "two bed loops and the file's room tone"
            );
        }
        let out = audio.render_mixdown(PER_FRAME).expect("a block");
        assert_eq!(
            audio.mixdown_ambience(),
            MixdownAmbience::Live,
            "frame 0's block ends the restart"
        );
        stem.extend_from_slice(&out.stems[0]);
    }
    let info = app.world().resource::<Audio>().ambience_files()[0].clone();
    let mut audio = app.world_mut().resource_mut::<Audio>();
    assert!(audio.end_mixdown());
    assert_eq!(audio.mixdown_ambience(), MixdownAmbience::Live);
    // The live bed comes back on the output after the take.
    app.update();
    assert!(
        app.world().resource::<Audio>().real_voice_count() >= 2,
        "the live bed plays again"
    );
    Take {
        stem,
        clock_secs: info.clock_secs,
        calls: info.calls_played,
    }
}

fn frame(stem: &[f32], index: usize) -> &[f32] {
    &stem[index * PER_FRAME * 2..(index + 1) * PER_FRAME * 2]
}

#[test]
fn the_ambience_restarts_on_frame_zero_at_its_settled_level() {
    let t = take(0, 1);
    // Sample 0 already carries the settled steady layers (no 0.4 s attack): frame 0 and frame 30
    // (where the one-second loops wrap) hold the same samples, and so does every sample of the
    // first half frame, before the marker comes in.
    let first = frame(&t.stem, 0);
    assert!(first[0].abs() > 0.05, "sample 0 is heard: {}", first[0]);
    let settled = frame(&t.stem, 30);
    for (i, (a, b)) in first.iter().zip(settled).enumerate() {
        assert!((a - b).abs() < 1e-4, "sample {i}: frame 0 {a} vs frame 30 {b}");
    }
    assert!(first[..PER_FRAME].iter().all(|s| (s - first[0]).abs() < 1e-4));
    // The marker loop started on frame 0's first sample: it is on from half a frame in.
    let quiet = first[0].abs();
    let loud = first[PER_FRAME + 2].abs();
    assert!(
        loud > quiet * 1.5,
        "the marker is on half a frame in: {loud} vs {quiet}"
    );
    // The file's clock is the job's and its calls were drawn from its seed.
    assert!(
        (t.clock_secs - FRAMES as f64 / 30.0).abs() < 1e-3,
        "{}",
        t.clock_secs
    );
    assert_eq!(t.calls, 2, "calls at 0.55 s and 1.10 s within 1.33 s");
}

#[test]
fn the_take_does_not_depend_on_the_pre_roll_or_on_live_history() {
    let a = take(0, 1);
    for (live, pre_roll) in [(23, 3), (7, 10)] {
        let b = take(live, pre_roll);
        assert_eq!(a.calls, b.calls);
        assert_eq!(a.stem.len(), b.stem.len());
        let worst = a
            .stem
            .iter()
            .zip(&b.stem)
            .map(|(x, y)| (x - y).abs())
            .fold(0.0f32, f32::max);
        assert_eq!(
            worst, 0.0,
            "{live} live frames, {pre_roll} pre-roll blocks: the same samples"
        );
    }
}

#[test]
fn without_a_mixdown_there_is_nothing_to_release() {
    let mut app = app();
    app.update();
    let mut audio = app.world_mut().resource_mut::<Audio>();
    assert_eq!(audio.mixdown_ambience(), MixdownAmbience::Live);
    assert!(!audio.release_mixdown_ambience());
    assert!(audio.real_voice_count() >= 2, "the live bed plays");
}

#[test]
fn a_settled_bed_skips_the_attack() {
    let mut bed = AmbienceBed::with_layers(vec![BedLayer::new(
        "steady",
        BedDrive::Constant,
        vec![(1.0, -12.0)],
    )]);
    let inputs = regia_audio::AmbienceInputs::default();
    bed.step(&inputs, 1.0 / 30.0);
    assert!(
        bed.voice_db(0) < -20.0,
        "one frame into the attack: {}",
        bed.voice_db(0)
    );
    bed.settle(&inputs);
    assert!(
        (bed.voice_db(0) + 12.0).abs() < 1e-3,
        "settled: {}",
        bed.voice_db(0)
    );
    bed.step(&inputs, 1.0 / 30.0);
    assert!((bed.voice_db(0) + 12.0).abs() < 1e-3, "and it stays there");
}

#[test]
fn a_mixdown_ended_in_its_pre_roll_gives_the_live_ambience_back_unrestarted() {
    // A job cancelled or failed before frame 0 ends its mixdown while the ambience is held: the
    // files keep the clock they had (no restart) and every voice comes back on the output.
    let mut app = app();
    for _ in 0..12 {
        app.update();
        app.world_mut()
            .resource_mut::<Audio>()
            .render_offline(PER_FRAME)
            .expect("the headless output renders");
    }
    let before = app.world().resource::<Audio>().ambience_files()[0].clone();
    assert!(
        before.clock_secs > 0.3,
        "the file ran live: {}",
        before.clock_secs
    );
    let settings = MixdownSettings {
        sample_rate: RATE,
        stems: vec!["Ambience".into()],
    };
    app.world_mut()
        .resource_mut::<Audio>()
        .begin_mixdown(&settings)
        .expect("the mixdown starts");
    app.update();
    let mut audio = app.world_mut().resource_mut::<Audio>();
    assert_eq!(audio.mixdown_ambience(), MixdownAmbience::Held);
    audio.render_mixdown(PER_FRAME).expect("a pre-roll block");
    assert!(audio.end_mixdown());
    assert_eq!(audio.mixdown_ambience(), MixdownAmbience::Live);
    assert!(
        !audio.release_mixdown_ambience(),
        "nothing to release after the mixdown ended"
    );
    let held = audio.ambience_files()[0].clone();
    assert_eq!(
        held.clock_secs, before.clock_secs,
        "the hold stopped the file's clock"
    );
    assert_eq!(held.calls_played, before.calls_played, "and kept its calls");
    app.update();
    let audio = app.world().resource::<Audio>();
    assert_eq!(
        audio.real_voice_count(),
        3,
        "two bed loops and the file's room tone play on the output again"
    );
    assert!(
        audio.ambience_files()[0].clock_secs > held.clock_secs,
        "the file's clock runs on from where it was held"
    );
}
