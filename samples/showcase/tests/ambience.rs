// SPDX-License-Identifier: MIT-0
//! `--ambience` (ADR-2442), without a GPU: the flag installs the forest ambience bed with generated placeholder
//! loops, the bed hears the `--foliage-wind` breeze through its wind override (still trees: calm), and off (the
//! default) installs nothing. In a render-out mixdown on the headless mixer (no output device) the bed the flag
//! installed holds through the pre-roll and restarts on frame 0 (ADR-14742), so the `Ambience` stem is heard
//! from frame 0; without the flag the stem stays silent.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};
use std::sync::Arc;

use regia::audio::{
    AmbienceBed, Audio, AudioPlugin, AudioSettings, MixdownAmbience, MixdownSettings, SoundAssets,
    TEST_TONE_PREFIX,
};
use regia::prelude::*;
use regia_app::enable_fixed_step;
use showcase::STEP_HZ;
use showcase::app::{Options, SHOWCASE_WIND, ShowcasePlugin};
use showcase::cli::{Command, parse};
use showcase::scene::load_scene;

fn example_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("example_scene")
}

fn app(ambience: bool, foliage_wind: bool) -> App {
    let scene = load_scene(&example_dir()).expect("the example scene loads");
    let mut app = App::new();
    app.add_plugins(MinimalPlugins);
    app.insert_resource(AudioSettings {
        headless: true,
        ..Default::default()
    });
    app.add_plugins(AudioPlugin);
    enable_fixed_step(&mut app, STEP_HZ);
    app.add_plugins(ShowcasePlugin {
        scene: Arc::new(scene),
        options: Options {
            plain: true,
            ambience,
            foliage_wind,
            ..Options::default()
        },
    });
    app
}

#[test]
fn the_flag_plays_the_forest_bed_in_the_showcase_wind() {
    let mut app = app(true, true);
    for _ in 0..3 {
        app.update();
    }
    let bed = app.world().resource::<AmbienceBed>();
    assert_eq!(
        bed.wind_override,
        Some(SHOWCASE_WIND),
        "the bed hears the breeze the trees sway in"
    );
    let speed = SHOWCASE_WIND[0].hypot(SHOWCASE_WIND[1]);
    assert!((bed.inputs.wind_m_per_s - speed).abs() < 1e-4, "{:?}", bed.inputs);
    let sounds = app.world().resource::<SoundAssets>();
    for (layer, state) in bed.layers.iter().zip(&bed.state) {
        let name = layer
            .sound
            .as_deref()
            .expect("every forest layer has a test tone");
        assert!(name.starts_with(TEST_TONE_PREFIX), "{name}");
        assert!(sounds.by_name(name).is_some(), "{name} is registered");
        assert!(state.voice.is_some(), "{} loops", layer.name);
    }
    assert!(
        bed.state[bed.layer_index("wind").unwrap()].target_db > -40.0,
        "a 5.4 m/s breeze is heard"
    );
}

#[test]
fn still_trees_leave_the_wind_silent_and_off_installs_nothing() {
    let mut app = app(true, false);
    for _ in 0..3 {
        app.update();
    }
    let bed = app.world().resource::<AmbienceBed>();
    assert_eq!(bed.wind_override, None);
    for name in ["wind", "gust", "rustle"] {
        let i = bed.layer_index(name).unwrap();
        assert!(
            bed.state[i].target_db <= regia::audio::MUTE_DB,
            "{name} is silent with still trees"
        );
    }
    let mut off = app_off();
    for _ in 0..3 {
        off.update();
    }
    assert!(off.world().get_resource::<AmbienceBed>().is_none());
}

fn app_off() -> App {
    app(false, true)
}

/// 30 fps at 48 kHz.
const PER_FRAME: usize = 1_600;

/// Runs the showcase from `args` for `live` frames, then a mixdown with one held pre-roll block and `frames`
/// frames after the release, the way a render-out job does; returns the `Ambience` stem.
fn mixdown(args: &[&str], live: usize, frames: usize) -> Vec<f32> {
    let Ok(Command::Run(run)) = parse(args.iter().map(|a| (*a).to_string())) else {
        panic!("expected a run");
    };
    let mut app = app(run.ambience, run.foliage_wind);
    for _ in 0..live {
        app.update();
    }
    let settings = MixdownSettings {
        sample_rate: 48_000,
        stems: vec!["Ambience".into()],
    };
    app.world_mut()
        .resource_mut::<Audio>()
        .begin_mixdown(&settings)
        .expect("the mixdown starts");
    app.update();
    {
        let mut audio = app.world_mut().resource_mut::<Audio>();
        assert_eq!(audio.mixdown_ambience(), MixdownAmbience::Held);
        let block = audio.render_mixdown(PER_FRAME).expect("a pre-roll block");
        assert!(block.stems[0].iter().all(|s| *s == 0.0), "the pre-roll is silent");
        audio.release_mixdown_ambience();
    }
    let mut stem = Vec::with_capacity(frames * PER_FRAME * 2);
    for _ in 0..frames {
        app.update();
        let block = app
            .world_mut()
            .resource_mut::<Audio>()
            .render_mixdown(PER_FRAME)
            .expect("a block");
        assert_eq!(block.mix.len(), PER_FRAME * 2, "a frame of stereo samples");
        stem.extend_from_slice(&block.stems[0]);
    }
    assert!(app.world_mut().resource_mut::<Audio>().end_mixdown());
    stem
}

#[test]
fn the_flag_bed_is_heard_in_a_mixdown_from_frame_zero() {
    let stem = mixdown(&["s", "--ambience"], 5, 8);
    let peak = |frame: usize| {
        stem[frame * PER_FRAME * 2..(frame + 1) * PER_FRAME * 2]
            .iter()
            .fold(0.0f32, |m, s| m.max(s.abs()))
    };
    assert!(peak(0) > 1e-4, "frame 0 carries the bed: {}", peak(0));
    for frame in 1..8 {
        assert!(peak(frame) > 1e-4, "frame {frame}: {}", peak(frame));
    }
    // The same flags give the same stem whatever ran before the mixdown.
    assert!(
        mixdown(&["s", "--ambience"], 17, 8) == stem,
        "the take does not depend on the live run"
    );
    let off = mixdown(&["s"], 5, 8);
    assert!(
        off.iter().all(|s| *s == 0.0),
        "without the flag no ambience reaches the stem"
    );
}
