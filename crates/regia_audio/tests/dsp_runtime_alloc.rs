// SPDX-License-Identifier: MPL-2.0
//! Spec 130 § 3 rule 1: the DSP graph adds no audio-thread work. With every modulator kind
//! running onto every live target kind, the offline mix callback allocates exactly what the plain
//! mixer's does (only the output buffer the test asks for), and the game-thread `DspSync` step
//! allocates nothing after warm-up (job 8176, ADR-10768).

#![allow(unsafe_code)]

include!("support/alloc_count.rs");

use regia_audio::dsp_graph::{
    AudioGraphDef, BusMeterDef, ConstantDef, DspTarget, GameParamDef, LfoDef, LfoShape, MeterFigure,
    ModulationDef, ModulatorDef, ModulatorSource, RandomDef,
};
use regia_audio::{
    Audio, AudioSettings, BusLayout, DspLoad, LoopRegion, PlaybackParams, SoundAsset, SoundClip,
};

const LAYOUT: &str = r#"(buses: [
    (name: "Master"),
    (name: "Amb", parent: Some("Master"), effects: [LowPass(cutoff_hz: 4000.0, resonance: 0.0)],
     sends: [(bus: "Verb", volume_db: -12.0)]),
    (name: "Dry", parent: Some("Master")),
], send_buses: [(name: "Verb", effects: [Reverb(feedback: 0.5, damping: 0.4, stereo_width: 1.0, mix: 1.0)])])"#;

const BLOCK: usize = 256;
const BLOCKS: usize = 10_000;

fn audio() -> Audio {
    let buses = match BusLayout::parse(LAYOUT) {
        Ok(layout) => layout,
        Err(error) => panic!("layout: {error}"),
    };
    let mut audio = Audio::new(&AudioSettings {
        headless: true,
        buses,
        ..AudioSettings::default()
    });
    let samples: Vec<f32> = (0..4_800)
        .map(|i| ((i as f32 / 48_000.0) * 220.0 * std::f32::consts::TAU).sin() * 0.3)
        .collect();
    let asset = match SoundClip::new(samples, 48_000) {
        Ok(clip) => SoundAsset::from_clip(&clip),
        Err(error) => panic!("clip: {error}"),
    };
    for bus in ["Amb", "Dry"] {
        let params = PlaybackParams {
            bus: Some(bus.into()),
            loop_region: Some(LoopRegion {
                start_secs: 0.0,
                end_secs: None,
            }),
            ..PlaybackParams::default()
        };
        if let Err(error) = audio.start_asset(&asset, params) {
            panic!("voice: {error}");
        }
    }
    audio
}

fn every_kind() -> AudioGraphDef {
    let m = ModulatorDef::new;
    AudioGraphDef {
        tick_hz: 240,
        modulators: vec![
            m("c", ModulatorSource::Constant(ConstantDef { value: 0.5 })),
            m(
                "lfo",
                ModulatorSource::Lfo(LfoDef {
                    shape: LfoShape::Sine,
                    rate_hz: 3.0,
                    phase: 0.0,
                }),
            ),
            m(
                "rnd",
                ModulatorSource::Random(RandomDef {
                    rate_hz: 20.0,
                    seed: 9,
                }),
            ),
            m(
                "meter",
                ModulatorSource::BusMeter(BusMeterDef {
                    bus: "Dry".into(),
                    figure: MeterFigure::PeakDb,
                    attack_secs: 0.01,
                    release_secs: 0.1,
                }),
            ),
            m(
                "game",
                ModulatorSource::GameParam(GameParamDef { name: "speed".into() }),
            ),
        ],
        modulations: vec![
            ModulationDef::new(DspTarget::BusFilterCutoff { bus: "Amb".into() }, "lfo", 1500.0),
            ModulationDef {
                curve: Some(vec![(-1.0, 0.0), (0.0, 0.5), (1.0, 2.0)]),
                ..ModulationDef::new(DspTarget::BusVolume { bus: "Amb".into() }, "rnd", 3.0)
            },
            ModulationDef::new(DspTarget::BusVolume { bus: "Amb".into() }, "c", -2.0),
            ModulationDef::new(
                DspTarget::SendLevel {
                    bus: "Amb".into(),
                    send: "Verb".into(),
                },
                "meter",
                0.1,
            ),
            ModulationDef::new(DspTarget::BusVolume { bus: "Dry".into() }, "game", -0.5),
        ],
        ..AudioGraphDef::default()
    }
}

/// Allocations of the mix callback over `BLOCKS` blocks while the game thread ticks the mixer
/// and the DSP step between blocks; returns (mix allocations, DSP step allocations).
fn run(audio: &mut Audio) -> (usize, usize) {
    let dt = BLOCK as f64 / 48_000.0;
    // Warm-up: tracks, meters, patch-free target state, tween slots.
    for _ in 0..200 {
        audio.tick(dt);
        audio.dsp_step(dt);
        let _ = audio.render_offline(BLOCK);
    }
    let (mut mix, mut step) = (0, 0);
    for i in 0..BLOCKS {
        if i == BLOCKS / 2 && audio.dsp_loaded() {
            let _ = audio.dsp_set("speed", 4.0);
        }
        audio.tick(dt);
        let before = allocations();
        audio.dsp_step(dt);
        step += allocations() - before;
        let before = allocations();
        let out = audio.render_offline(BLOCK);
        mix += allocations() - before;
        drop(out);
    }
    (mix, step)
}

#[test]
fn dsp_audio_thread_allocates_nothing() {
    let mut plain = audio();
    let (plain_mix, _) = run(&mut plain);

    let mut modulated = audio();
    match modulated.dsp_install(&every_kind()) {
        Ok(DspLoad::Loaded { .. }) => {}
        other => panic!("install: {other:?}"),
    }
    let (mix, step) = run(&mut modulated);
    let counters = modulated.dsp_state().counters;
    assert!(counters.evaluations > 1_000, "modulation ran: {counters:?}");
    assert!(counters.writes > 4_000, "modulation wrote: {counters:?}");
    assert_eq!(counters.write_failures, 0);
    // The returned output buffer is the test's, one per block; the callback itself adds nothing.
    let callback = mix.saturating_sub(BLOCKS);
    assert_eq!(
        mix, plain_mix,
        "the mix path allocated {mix} times with modulation, {plain_mix} without"
    );
    assert_eq!(
        callback, 0,
        "the mix callback allocated {callback} times beyond the output buffers"
    );
    assert_eq!(step, 0, "{BLOCKS} DspSync steps allocated {step} times");
}
