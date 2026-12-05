// SPDX-License-Identifier: MPL-2.0
//! The DSP graph modulation runtime (spec 130 § 2.3, § 3, § 6; job 8176, ADR-10768): offline
//! mixer, fixed steps, no wall clock.

use std::f64::consts::TAU;

use regia_audio::dsp::eval;
use regia_audio::dsp_graph::{
    AudioGraphDef, ConstantDef, DSP_GRAPH_PATH, DspTarget, GameParamDef, LfoDef, LfoShape, ModulationDef,
    ModulatorDef, ModulatorSource, codes,
};
use regia_audio::{
    Audio, AudioSettings, BusLayout, DspLoad, LoopRegion, PlaybackParams, SoundAsset, SoundClip,
};

const DT: f64 = 1.0 / 60.0;

/// `Amb`: a 4 kHz low-pass and a −12 dB send into `Verb`. `Hp`: the neutral 10 Hz high-pass.
/// `Loud`: a +10 dB fader and a −80 dB send. `Dry`: no effects, no sends.
const LAYOUT: &str = r#"(buses: [
    (name: "Master"),
    (name: "Amb", parent: Some("Master"), effects: [LowPass(cutoff_hz: 4000.0, resonance: 0.0)],
     sends: [(bus: "Verb", volume_db: -12.0)]),
    (name: "Hp", parent: Some("Master"), effects: [HighPass(cutoff_hz: 10.0, resonance: 0.0)]),
    (name: "Loud", parent: Some("Master"), volume_db: 10.0, sends: [(bus: "Verb", volume_db: -80.0)]),
    (name: "Dry", parent: Some("Master")),
], send_buses: [(name: "Verb", effects: [Reverb(feedback: 0.5, damping: 0.4, stereo_width: 1.0, mix: 1.0)])])"#;

fn layout() -> BusLayout {
    match BusLayout::parse(LAYOUT) {
        Ok(layout) => layout,
        Err(error) => panic!("test layout: {error}"),
    }
}

fn new_audio() -> Audio {
    Audio::new(&AudioSettings {
        headless: true,
        buses: layout(),
        ..AudioSettings::default()
    })
}

fn clip(samples: Vec<f32>) -> SoundAsset {
    match SoundClip::new(samples, 48_000) {
        Ok(clip) => SoundAsset::from_clip(&clip),
        Err(error) => panic!("clip: {error}"),
    }
}

fn tone() -> SoundAsset {
    clip(
        (0..4_800)
            .map(|i| ((i as f32 / 48_000.0) * 440.0 * std::f32::consts::TAU).sin() * 0.25)
            .collect(),
    )
}

fn looping_on(audio: &mut Audio, asset: &SoundAsset, bus: &str) {
    let params = PlaybackParams {
        bus: Some(bus.into()),
        loop_region: Some(LoopRegion {
            start_secs: 0.0,
            end_secs: None,
        }),
        ..PlaybackParams::default()
    };
    if let Err(error) = audio.start_asset(asset, params) {
        panic!("start voice on {bus}: {error}");
    }
}

fn render(audio: &mut Audio, frames: usize) -> Vec<f32> {
    match audio.render_offline(frames) {
        Ok(out) => out,
        Err(error) => panic!("offline render: {error}"),
    }
}

fn fnv(samples: &[f32], mut hash: u64) -> u64 {
    for s in samples {
        for b in s.to_bits().to_le_bytes() {
            hash ^= u64::from(b);
            hash = hash.wrapping_mul(0x0100_0000_01b3);
        }
    }
    hash
}

fn modulator(name: &str, source: ModulatorSource) -> ModulatorDef {
    ModulatorDef::new(name, source)
}

fn constant(name: &str, value: f32) -> ModulatorDef {
    modulator(name, ModulatorSource::Constant(ConstantDef { value }))
}

fn graph(tick_hz: u32, modulators: Vec<ModulatorDef>, modulations: Vec<ModulationDef>) -> AudioGraphDef {
    AudioGraphDef {
        tick_hz,
        modulators,
        modulations,
        ..AudioGraphDef::default()
    }
}

fn install(audio: &mut Audio, def: &AudioGraphDef) {
    match audio.dsp_install(def) {
        Ok(DspLoad::Loaded { .. }) => {}
        other => panic!("install: {other:?}"),
    }
}

fn bus(name: &str) -> String {
    name.to_string()
}

/// One game frame: the `AudioSync` tick, then `DspSync`.
fn frame(audio: &mut Audio, dt: f64) {
    audio.tick(dt);
    audio.dsp_step(dt);
}

fn target_value(audio: &Audio, label: &str) -> Option<f32> {
    audio
        .dsp_state()
        .targets
        .iter()
        .find(|t| t.target == label)
        .and_then(|t| t.value)
}

// ------------------------------------------------------------------ acceptance

/// Spec 130 § 3 rule 7: a project with no graph file mixes bit for bit as before. Two runs give
/// the same hash, the run that steps the runtime matches the run without it, and the step never
/// opened its span or wrote a tween.
#[test]
fn dsp_bit_for_bit_without_a_file() {
    let root = regia_test_utils::unique_temp_dir("dsp-no-file");
    let run = |with_runtime: bool| {
        let mut audio = new_audio();
        if with_runtime {
            audio.dsp_set_path(Some(root.join(DSP_GRAPH_PATH)));
            assert_eq!(audio.dsp_reload(), DspLoad::NoFile, "no file is a no-op");
        }
        let asset = tone();
        looping_on(&mut audio, &asset, "Amb");
        looping_on(&mut audio, &asset, "Loud");
        let mut hash = 0xcbf2_9ce4_8422_2325;
        for _ in 0..120 {
            audio.tick(DT);
            if with_runtime {
                audio.dsp_step(DT);
            }
            hash = fnv(&render(&mut audio, 800), hash);
        }
        let state = audio.dsp_state();
        (hash, state)
    };
    let (plain_a, _) = run(false);
    let (plain_b, _) = run(false);
    let (with_runtime, state) = run(true);
    assert_eq!(plain_a, plain_b, "two plain runs hash the same");
    assert_eq!(
        with_runtime, plain_a,
        "the runtime without a file changes no sample"
    );
    assert!(!state.loaded);
    assert_eq!(state.load, DspLoad::NoFile);
    assert_eq!(
        state.counters.sync_runs, 0,
        "the audio.dsp_sync span stays closed"
    );
    assert_eq!(state.counters.evaluations, 0);
    assert_eq!(state.counters.writes, 0);
    assert!(state.targets.is_empty());
    let _ = std::fs::remove_dir_all(&root);
}

/// Spec 130 § 2.3 and § 3 rule 6: a 0.5 Hz sine LFO onto `bus_filter_cutoff` at 60 virtual ticks
/// per second for 4 s follows the hand-computed phase table `p_k = k · 0.5 / 60 (mod 1)`, value
/// `4000 + 2200 · sin(2π p_k)`, one write per tick.
#[test]
fn dsp_lfo_fixed_steps() {
    let mut audio = new_audio();
    let def = graph(
        60,
        vec![modulator(
            "wind",
            ModulatorSource::Lfo(LfoDef {
                shape: LfoShape::Sine,
                rate_hz: 0.5,
                phase: 0.0,
            }),
        )],
        vec![ModulationDef::new(
            DspTarget::BusFilterCutoff { bus: bus("Amb") },
            "wind",
            2200.0,
        )],
    );
    install(&mut audio, &def);
    for k in 1..=240u32 {
        frame(&mut audio, DT);
        let phase = (f64::from(k) * 0.5 / 60.0).fract();
        let expected = 4000.0f32 + 2200.0f32 * ((TAU * phase).sin() as f32);
        let got = match target_value(&audio, "bus_filter_cutoff(Amb)") {
            Some(v) => v,
            None => panic!("tick {k}: no value written"),
        };
        assert!(
            (got - expected).abs() < 0.01,
            "tick {k}: phase {phase}: cutoff {got} Hz, expected {expected} Hz"
        );
    }
    let state = audio.dsp_state();
    assert_eq!(state.counters.evaluations, 240);
    assert_eq!(state.counters.writes, 240);
    assert_eq!(state.counters.write_failures, 0);
    assert!(
        (state.time_secs - 4.0).abs() < 1e-9,
        "4 s of game time: {}",
        state.time_secs
    );
    // The LFO is back at phase 0 after two full cycles.
    let wind = state
        .modulators
        .iter()
        .find(|m| m.name == "wind")
        .map(|m| m.value);
    assert!(wind.is_some_and(|v| v.abs() < 1e-4), "wind after 4 s: {wind:?}");
}

/// Spec 130 § 3 rule 3 and ADR-872: replacing the graph happens on the game thread between
/// blocks. The block rendered before the swap is entirely at the old level; the change after it
/// is a declicked ramp (no sample-to-sample step), ending at the new level.
#[test]
fn dsp_boundary_replacement() {
    let mut audio = new_audio();
    looping_on(&mut audio, &clip(vec![0.25; 48_000]), "Dry");
    let level = |amount: f32| {
        graph(
            60,
            vec![constant("one", 1.0)],
            vec![ModulationDef::new(
                DspTarget::BusVolume { bus: bus("Dry") },
                "one",
                amount,
            )],
        )
    };
    install(&mut audio, &level(-6.0));
    // Settle: 0.5 s of 10 ms blocks.
    const BLOCK: usize = 480;
    let block_dt = BLOCK as f64 / 48_000.0;
    for _ in 0..50 {
        frame(&mut audio, block_dt);
        let _ = render(&mut audio, BLOCK);
    }
    frame(&mut audio, block_dt);
    let before = render(&mut audio, BLOCK);
    // The swap, at the block boundary.
    install(&mut audio, &level(-20.0));
    frame(&mut audio, block_dt);
    let mut after = render(&mut audio, BLOCK);
    for _ in 0..9 {
        frame(&mut audio, block_dt);
        after.extend(render(&mut audio, BLOCK));
    }
    let left = |s: &[f32]| s.iter().step_by(2).copied().collect::<Vec<f32>>();
    let before_l = left(&before);
    let after_l = left(&after);
    let old = before_l[0];
    assert!(old > 0.01, "the dry bus plays: {old}");
    for (i, s) in before_l.iter().enumerate() {
        assert!(
            (s - old).abs() < 1e-4,
            "frame {i} of the block before the swap moved: {s} vs {old}"
        );
    }
    let new = after_l[after_l.len() - 1];
    let ratio = new / old;
    let expected = 10f32.powf(-14.0 / 20.0);
    assert!(
        (ratio - expected).abs() < 0.01,
        "level ratio {ratio}, expected {expected}"
    );
    let largest_step = after_l
        .windows(2)
        .map(|w| (w[1] - w[0]).abs())
        .fold(0.0f32, f32::max);
    let jump = old - new;
    assert!(
        largest_step < jump / 20.0,
        "the swap tore the block: a {largest_step} step for a {jump} change"
    );
    for s in &after_l {
        assert!(
            *s <= old + 1e-4 && *s >= new - 1e-4,
            "{s} overshoots {old}..{new}"
        );
    }
    assert_eq!(audio.dsp_state().counters.write_failures, 0);
}

/// ADR-872 at the kira boundary: a modulation product that overflows to infinity is replaced by
/// the base and counted; nothing non-finite reaches the mixer.
#[test]
fn dsp_boundary_replacement_non_finite() {
    let mut audio = new_audio();
    let def = graph(
        60,
        vec![constant("huge", 3.0e38)],
        vec![
            ModulationDef::new(DspTarget::BusVolume { bus: bus("Loud") }, "huge", 3.0e38),
            ModulationDef::new(DspTarget::BusFilterCutoff { bus: bus("Amb") }, "huge", 3.0e38),
        ],
    );
    install(&mut audio, &def);
    for _ in 0..10 {
        frame(&mut audio, DT);
    }
    let state = audio.dsp_state();
    assert_eq!(state.counters.dsp_rejected_values, 20, "two targets × 10 ticks");
    let volume = state.targets.iter().find(|t| t.target == "bus_volume(Loud)");
    assert!(
        volume.is_some_and(|t| t.value == Some(10.0) && t.sum.is_infinite()),
        "{volume:?}"
    );
    let cutoff = state
        .targets
        .iter()
        .find(|t| t.target == "bus_filter_cutoff(Amb)");
    assert!(cutoff.is_some_and(|t| t.value == Some(4000.0)), "{cutoff:?}");
    // The bus still plays a finite signal.
    looping_on(&mut audio, &tone(), "Loud");
    for _ in 0..10 {
        frame(&mut audio, DT);
        assert!(render(&mut audio, 800).iter().all(|s| s.is_finite()));
    }
}

/// Spec 130 § 3 rule 6 and § 6: suspend then resume continues the phase (game time), the writes
/// resume on the rebuilt output, and no write fails.
#[test]
fn dsp_suspend_resume() {
    let mut audio = new_audio();
    let def = graph(
        60,
        vec![modulator(
            "wobble",
            ModulatorSource::Lfo(LfoDef {
                shape: LfoShape::Triangle,
                rate_hz: 0.7,
                phase: 0.1,
            }),
        )],
        vec![
            ModulationDef::new(DspTarget::BusVolume { bus: bus("Amb") }, "wobble", 6.0),
            ModulationDef::new(
                DspTarget::SendLevel {
                    bus: bus("Amb"),
                    send: bus("Verb"),
                },
                "wobble",
                3.0,
            ),
        ],
    );
    install(&mut audio, &def);
    looping_on(&mut audio, &tone(), "Amb");
    for _ in 0..90 {
        frame(&mut audio, DT);
        let _ = render(&mut audio, 800);
    }
    let writes_before = audio.dsp_state().counters.writes;
    audio.suspend_output();
    // The game keeps time while the output is down (a hidden window): modulators advance, nothing
    // is written.
    for _ in 0..30 {
        frame(&mut audio, DT);
    }
    assert_eq!(
        audio.dsp_state().counters.writes,
        writes_before,
        "no writes while suspended"
    );
    assert!(audio.resume_output(), "the offline backend resumes");
    for _ in 0..60 {
        frame(&mut audio, DT);
        let _ = render(&mut audio, 800);
    }
    let state = audio.dsp_state();
    let t = 180.0 * DT;
    assert!(
        (state.time_secs - t).abs() < 1e-9,
        "game time {}",
        state.time_secs
    );
    let expected = eval::lfo_value(LfoShape::Triangle, 0.1 + 0.7 * t);
    let wobble = state
        .modulators
        .iter()
        .find(|m| m.name == "wobble")
        .map(|m| m.value);
    assert!(
        wobble.is_some_and(|v| (v - expected).abs() < 1e-5),
        "phase continued: {wobble:?} vs {expected}"
    );
    assert_eq!(
        state.counters.writes,
        writes_before + 2 * 60,
        "writes resumed on the new output"
    );
    assert_eq!(
        state.counters.write_failures, 0,
        "no tween failed after the resume"
    );
    let volume = state.targets.iter().find(|t| t.target == "bus_volume(Amb)");
    assert!(
        volume.is_some_and(|t| t.value.is_some_and(|v| (v - 6.0 * expected).abs() < 1e-4)),
        "{volume:?}"
    );
}

// ------------------------------------------------------------------ the combination law

/// Spec 130 § 2.3: the clamp never rewrites a game-set level. A +10 dB bus and a −80 dB send keep
/// their levels with a zero-sum modulation; the 10 Hz neutral high-pass stays 10 Hz; a nonzero
/// sum moves only toward `base + Σ` and is cut at −100..=48 dB, never at the dock's windows.
#[test]
fn dsp_law_never_rewrites_a_game_level() {
    let mut audio = new_audio();
    let zero = graph(
        60,
        vec![constant("zero", 0.0), constant("one", 1.0)],
        vec![
            ModulationDef::new(DspTarget::BusVolume { bus: bus("Loud") }, "zero", 5.0),
            ModulationDef::new(
                DspTarget::SendLevel {
                    bus: bus("Loud"),
                    send: bus("Verb"),
                },
                "one",
                0.0,
            ),
            ModulationDef::new(DspTarget::BusFilterCutoff { bus: bus("Hp") }, "zero", 2000.0),
        ],
    );
    install(&mut audio, &zero);
    frame(&mut audio, DT);
    assert_eq!(target_value(&audio, "bus_volume(Loud)"), Some(10.0));
    assert_eq!(target_value(&audio, "send_level(Loud, Verb)"), Some(-80.0));
    assert_eq!(target_value(&audio, "bus_filter_cutoff(Hp)"), Some(10.0));
    assert_eq!(audio.dsp_state().counters.dsp_rejected_values, 0);

    let push = graph(
        60,
        vec![constant("one", 1.0)],
        vec![
            ModulationDef::new(DspTarget::BusVolume { bus: bus("Loud") }, "one", 20.0),
            ModulationDef::new(DspTarget::BusVolume { bus: bus("Loud") }, "one", 30.0),
            ModulationDef::new(
                DspTarget::SendLevel {
                    bus: bus("Loud"),
                    send: bus("Verb"),
                },
                "one",
                -50.0,
            ),
            ModulationDef::new(DspTarget::BusVolume { bus: bus("Amb") }, "one", 7.0),
            ModulationDef::new(DspTarget::BusFilterCutoff { bus: bus("Hp") }, "one", -30.0),
        ],
    );
    install(&mut audio, &push);
    frame(&mut audio, DT);
    // 10 + 20 + 30 = 60: cut at +48 (the runtime range), not at the dock's +6.
    assert_eq!(target_value(&audio, "bus_volume(Loud)"), Some(48.0));
    // −80 − 50: cut at −100.
    assert_eq!(target_value(&audio, "send_level(Loud, Verb)"), Some(-100.0));
    // 0 + 7 dB: past the dock's +6 window, inside the runtime range.
    assert_eq!(target_value(&audio, "bus_volume(Amb)"), Some(7.0));
    // A finite filter sum is forwarded unclamped, even below 0 Hz.
    assert_eq!(target_value(&audio, "bus_filter_cutoff(Hp)"), Some(-20.0));
    let state = audio.dsp_state();
    assert_eq!(state.counters.dsp_rejected_values, 2, "the two cut sums");
    let loud = state.targets.iter().find(|t| t.target == "bus_volume(Loud)");
    assert!(
        loud.is_some_and(|t| t.modulations == 2 && t.sum == 50.0),
        "{loud:?}"
    );
}

/// Spec 130 § 2.3: a target whose modulations are all disabled is not evaluated; adding the
/// graph changes no level.
#[test]
fn dsp_disabled_modulation_passes_the_base_through() {
    let mut audio = new_audio();
    let mut off = ModulationDef::new(DspTarget::BusVolume { bus: bus("Loud") }, "one", 12.0);
    off.enabled = false;
    install(&mut audio, &graph(60, vec![constant("one", 1.0)], vec![off]));
    for _ in 0..5 {
        frame(&mut audio, DT);
    }
    let state = audio.dsp_state();
    assert!(state.targets.is_empty(), "{:?}", state.targets);
    assert_eq!(state.counters.writes, 0);
}

/// Pure law: the result always lies between the base and `base + Σ`.
#[test]
fn dsp_combine_stays_between_base_and_sum() {
    for base in [-100.0f32, -80.0, -12.0, 0.0, 10.0, 48.0] {
        for sum in [-500.0f32, -60.0, -1.0, 0.0, 1.0, 60.0, 500.0] {
            let c = eval::combine(base, sum, -100.0, 48.0);
            let (lo, hi) = if sum >= 0.0 {
                (base, base + sum)
            } else {
                (base + sum, base)
            };
            assert!(c.value >= lo && c.value <= hi, "{base} + {sum} → {}", c.value);
            if sum == 0.0 {
                assert_eq!(c.value, base);
                assert!(!c.rejected);
            }
        }
    }
    assert!(eval::combine(0.0, f32::NAN, -100.0, 48.0).rejected);
    assert_eq!(eval::combine(0.0, f32::NAN, -100.0, 48.0).value, 0.0);
    assert_eq!(eval::combine_filter(10.0, 0.0).value, 10.0);
    assert!(eval::combine_filter(10.0, f32::INFINITY).rejected);
}

// ------------------------------------------------------------------ cadence and modulators

/// Spec 130 § 3 rule 3: at `tick_hz` 240 and 1000 frames per second, evaluations and writes never
/// exceed 240 per second of game time.
#[test]
fn dsp_tick_hz_caps_writes() {
    let mut audio = new_audio();
    let def = graph(
        240,
        vec![constant("one", 1.0)],
        vec![ModulationDef::new(
            DspTarget::BusVolume { bus: bus("Dry") },
            "one",
            -3.0,
        )],
    );
    install(&mut audio, &def);
    for _ in 0..2_000 {
        frame(&mut audio, 0.001);
    }
    let counters = audio.dsp_state().counters;
    assert!(
        counters.evaluations <= 480,
        "{} evaluations in 2 s",
        counters.evaluations
    );
    assert!(
        counters.evaluations >= 400,
        "{} evaluations in 2 s",
        counters.evaluations
    );
    assert!(counters.writes <= 480, "{} writes in 2 s", counters.writes);
    assert_eq!(
        counters.reapplies, 0,
        "a steady base is never rewritten between ticks"
    );

    let mut slow = new_audio();
    let def = graph(
        1,
        vec![constant("one", 1.0)],
        vec![ModulationDef::new(
            DspTarget::BusVolume { bus: bus("Dry") },
            "one",
            -3.0,
        )],
    );
    install(&mut slow, &def);
    for _ in 0..300 {
        frame(&mut slow, DT);
    }
    let counters = slow.dsp_state().counters;
    // The install evaluates at once; then one per second of game time.
    assert!(
        counters.evaluations <= 6,
        "{} evaluations in 5 s at 1 Hz",
        counters.evaluations
    );
}

/// A paused game (a zero step) holds the modulation: no evaluation, no time.
#[test]
fn dsp_paused_game_holds_the_modulation() {
    let mut audio = new_audio();
    let def = graph(
        60,
        vec![modulator(
            "saw",
            ModulatorSource::Lfo(LfoDef {
                shape: LfoShape::Saw,
                rate_hz: 1.0,
                phase: 0.0,
            }),
        )],
        vec![ModulationDef::new(
            DspTarget::BusVolume { bus: bus("Dry") },
            "saw",
            6.0,
        )],
    );
    install(&mut audio, &def);
    for _ in 0..10 {
        frame(&mut audio, DT);
    }
    let held = audio.dsp_state();
    for _ in 0..30 {
        audio.dsp_step(0.0);
    }
    let after = audio.dsp_state();
    assert_eq!(after.time_secs, held.time_secs);
    assert_eq!(after.counters.evaluations, held.counters.evaluations);
    assert_eq!(after.modulators, held.modulators);
}

/// Spec 130 § 2.3: the `bus_meter` follower is a one-pole attack/release smoother; scripted meter
/// figures give the hand-computed series.
#[test]
fn dsp_bus_meter_follower() {
    let (attack, release, step) = (0.05f32, 0.4f32, 1.0 / 60.0);
    let script = [-60.0f32, -10.0, -10.0, -10.0, -40.0, -40.0, -40.0];
    let mut y = script[0];
    for &x in &script[1..] {
        let next = eval::follow(y, x, step, attack, release);
        let tau = if x > y { attack } else { release };
        let k = 1.0 - (-step / f64::from(tau)).exp();
        let expected = (f64::from(y) + k * (f64::from(x) - f64::from(y))) as f32;
        assert!((next - expected).abs() < 1e-5, "{y} → {x}: {next} vs {expected}");
        assert!(next >= y.min(x) && next <= y.max(x), "the follower overshot");
        y = next;
    }
    // Rising is faster than falling with these times.
    let up = eval::follow(-60.0, 0.0, step, attack, release) + 60.0;
    let down = -eval::follow(0.0, -60.0, step, attack, release);
    assert!(up > down, "attack {up} dB vs release {down} dB per tick");
    // A zero time constant jumps; a non-finite input holds.
    assert_eq!(eval::follow(-30.0, -3.0, step, 0.0, 0.0), -3.0);
    assert_eq!(
        eval::follow(-30.0, f32::NEG_INFINITY, step, attack, release),
        -30.0
    );
}

/// The stepped random sequence: the same seed gives the same series, a new value only every
/// `1 / rate_hz`, every value in −1..=1.
#[test]
fn dsp_random_is_seeded_and_stepped() {
    let a: Vec<f32> = (0..64).map(|n| eval::random_step_value(7, n)).collect();
    let b: Vec<f32> = (0..64).map(|n| eval::random_step_value(7, n)).collect();
    let c: Vec<f32> = (0..64).map(|n| eval::random_step_value(8, n)).collect();
    assert_eq!(a, b);
    assert_ne!(a, c);
    assert!(a.iter().all(|v| (-1.0..=1.0).contains(v)));
    let mean = a.iter().sum::<f32>() / a.len() as f32;
    assert!(mean.abs() < 0.3, "mean {mean}");
}

/// LFO shapes at their quarter points.
#[test]
fn dsp_lfo_shapes() {
    let at = |shape, p| eval::lfo_value(shape, p);
    assert!(at(LfoShape::Sine, 0.25) > 0.9999);
    assert_eq!(at(LfoShape::Triangle, 0.0), 0.0);
    assert_eq!(at(LfoShape::Triangle, 0.25), 1.0);
    assert_eq!(at(LfoShape::Triangle, 0.75), -1.0);
    assert_eq!(at(LfoShape::Saw, 0.0), -1.0);
    assert_eq!(at(LfoShape::Saw, 0.5), 0.0);
    assert_eq!(at(LfoShape::Square, 0.1), 1.0);
    assert_eq!(at(LfoShape::Square, 0.6), -1.0);
    assert_eq!(at(LfoShape::Sine, 1.25), at(LfoShape::Sine, 0.25));
}

// ------------------------------------------------------------------ game params, files, counters

/// `Audio::dsp_set` drives a `game_param` modulator; unknown names and non-finite values are
/// refused with their codes.
#[test]
fn dsp_set_drives_a_game_param() {
    let mut audio = new_audio();
    let def = graph(
        60,
        vec![modulator(
            "throttle",
            ModulatorSource::GameParam(GameParamDef { name: "speed".into() }),
        )],
        vec![ModulationDef::new(
            DspTarget::BusVolume { bus: bus("Dry") },
            "throttle",
            -1.0,
        )],
    );
    install(&mut audio, &def);
    frame(&mut audio, DT);
    assert_eq!(target_value(&audio, "bus_volume(Dry)"), Some(0.0), "0 until set");
    assert!(audio.dsp_set("speed", 6.0).is_ok());
    frame(&mut audio, DT);
    assert_eq!(target_value(&audio, "bus_volume(Dry)"), Some(-6.0));
    assert!(
        audio.dsp_set("throttle", 3.0).is_ok(),
        "the modulator's own name works too"
    );
    frame(&mut audio, DT);
    assert_eq!(target_value(&audio, "bus_volume(Dry)"), Some(-3.0));
    let unknown = audio.dsp_set("nope", 1.0);
    assert_eq!(unknown.map_err(|e| e.code()), Err(codes::UNKNOWN_MODULATOR));
    let bad = audio.dsp_set("speed", f32::NAN);
    assert_eq!(bad.map_err(|e| e.code()), Err(codes::BAD_VALUE));
    let state = audio.dsp_state();
    assert_eq!(state.game_params, vec![("speed".to_string(), 3.0)]);
}

/// Loading from `config/audio_graph.ron`: a valid file runs; an unparseable file, a target that
/// is not live (`dsp_param_not_live`) or a missing bus turn the graph off with the reason; a
/// deleted file turns it off silently and restores the base.
#[test]
fn dsp_reload_from_the_project_file() {
    let root = regia_test_utils::unique_temp_dir("dsp-reload");
    let file = root.join(DSP_GRAPH_PATH);
    if let Some(dir) = file.parent()
        && let Err(error) = std::fs::create_dir_all(dir)
    {
        panic!("config dir: {error}");
    }
    let write = |text: &str| {
        if let Err(error) = regia_test_utils::write_atomic(&file, text.as_bytes()) {
            panic!("write graph: {error}");
        }
    };
    let mut audio = new_audio();
    audio.dsp_set_path(Some(file.clone()));
    let def = graph(
        60,
        vec![constant("one", 1.0)],
        vec![ModulationDef::new(
            DspTarget::BusVolume { bus: bus("Dry") },
            "one",
            -9.0,
        )],
    );
    let text = match def.to_ron() {
        Ok(text) => text,
        Err(error) => panic!("to_ron: {error}"),
    };
    write(&text);
    assert_eq!(
        audio.dsp_reload(),
        DspLoad::Loaded {
            modulators: 1,
            modulations: 1
        }
    );
    frame(&mut audio, DT);
    assert_eq!(target_value(&audio, "bus_volume(Dry)"), Some(-9.0));

    write("( format_version: 1, tick_hz: 60, modulators: [");
    let off = audio.dsp_reload();
    assert!(
        matches!(&off, DspLoad::Off { code, .. } if code == codes::PARSE_FAILED),
        "{off:?}"
    );
    assert!(!audio.dsp_loaded());
    let off = audio.dsp_reload();
    assert!(matches!(&off, DspLoad::Off { .. }), "still off, warned once");

    write(
        r#"(format_version: 1, modulators: [(name: "one", constant: Some((value: 1.0)))],
            modulations: [(target: ReverbFeedback(bus: "Verb"), from: "one", amount: 0.1)])"#,
    );
    let off = audio.dsp_reload();
    assert!(
        matches!(&off, DspLoad::Off { code, .. } if code == codes::PARAM_NOT_LIVE),
        "{off:?}"
    );

    write(&text.replace("\"Dry\"", "\"Gone\""));
    let off = audio.dsp_reload();
    assert!(
        matches!(&off, DspLoad::Off { code, .. } if code == codes::UNKNOWN_BUS),
        "{off:?}"
    );

    write(&text);
    assert!(matches!(audio.dsp_reload(), DspLoad::Loaded { .. }));
    if let Err(error) = std::fs::remove_file(&file) {
        panic!("remove graph: {error}");
    }
    assert_eq!(audio.dsp_reload(), DspLoad::NoFile);
    let state = audio.dsp_state();
    assert!(!state.loaded);
    assert_eq!(state.load, DspLoad::NoFile);
    let _ = std::fs::remove_dir_all(&root);
}

/// Spec 130 § 3 rule 2: `dsp_rebuilds_total` counts one per `set_bus_layout` rebuild; a
/// level-only change does not count. The modulation is written again onto the rebuilt tracks.
#[test]
fn dsp_rebuilds_total_counts_layout_rebuilds() {
    let mut audio = new_audio();
    install(
        &mut audio,
        &graph(
            60,
            vec![constant("one", 1.0)],
            vec![ModulationDef::new(
                DspTarget::BusVolume { bus: bus("Dry") },
                "one",
                -4.0,
            )],
        ),
    );
    frame(&mut audio, DT);
    assert_eq!(audio.dsp_state().counters.dsp_rebuilds_total, 0);
    let mut levels = layout();
    if let Some(def) = levels.buses.iter_mut().find(|b| b.name == "Amb") {
        def.volume_db = -3.0;
    }
    if let Err(error) = audio.set_bus_layout(levels.clone()) {
        panic!("level-only layout: {error}");
    }
    frame(&mut audio, DT);
    assert_eq!(
        audio.dsp_state().counters.dsp_rebuilds_total,
        0,
        "a level edit is not a rebuild"
    );
    let mut chain = levels;
    if let Some(def) = chain.buses.iter_mut().find(|b| b.name == "Dry") {
        def.effects.push(regia_audio::BusEffect::HighPass {
            cutoff_hz: 20.0,
            resonance: 0.0,
        });
    }
    if let Err(error) = audio.set_bus_layout(chain.clone()) {
        panic!("chain edit: {error}");
    }
    frame(&mut audio, DT);
    if let Some(def) = chain.buses.iter_mut().find(|b| b.name == "Dry") {
        def.effects.clear();
    }
    if let Err(error) = audio.set_bus_layout(chain) {
        panic!("chain edit back: {error}");
    }
    frame(&mut audio, DT);
    let state = audio.dsp_state();
    assert_eq!(state.counters.dsp_rebuilds_total, 2);
    assert_eq!(target_value(&audio, "bus_volume(Dry)"), Some(-4.0));
    assert_eq!(state.counters.write_failures, 0);
}

/// `DspGraphPlugin` and the `DspSync` system: the first run loads `config/audio_graph.ron` under
/// the plugin's root (present: runs; missing: a no-op; broken: off with the reason).
#[test]
fn dsp_sync_system_loads_the_project_file() {
    use regia_audio::dsp::{DspGraphPlugin, DspGraphSource, dsp_sync};
    use regia_ecs::ecs::system::RunSystemOnce;

    let run = |root: &std::path::Path| {
        let mut app = regia_app::App::new();
        app.add_plugins(DspGraphPlugin {
            root: Some(root.to_path_buf()),
        });
        let source = app.world().get_resource::<DspGraphSource>().cloned();
        assert!(
            source
                .as_ref()
                .is_some_and(|s| s.path == root.join(DSP_GRAPH_PATH) && !s.loaded),
            "{source:?}"
        );
        let world = app.world_mut();
        world.insert_resource(new_audio());
        world.init_resource::<regia_app::Time>();
        if let Err(error) = world.run_system_once(dsp_sync) {
            panic!("dsp_sync: {error}");
        }
        if let Err(error) = world.run_system_once(dsp_sync) {
            panic!("dsp_sync: {error}");
        }
        let loaded = world.resource::<DspGraphSource>().loaded;
        assert!(loaded, "the first run loads");
        world.resource::<Audio>().dsp_state()
    };

    let missing = regia_test_utils::unique_temp_dir("dsp-plugin-missing");
    let state = run(&missing);
    assert_eq!(state.load, DspLoad::NoFile);
    assert_eq!(state.counters.sync_runs, 0);

    let present = regia_test_utils::unique_temp_dir("dsp-plugin-present");
    let def = graph(
        60,
        vec![constant("one", 1.0)],
        vec![ModulationDef::new(
            DspTarget::BusVolume { bus: bus("Dry") },
            "one",
            -2.0,
        )],
    );
    let text = match def.to_ron() {
        Ok(text) => text,
        Err(error) => panic!("to_ron: {error}"),
    };
    let file = present.join(DSP_GRAPH_PATH);
    if let Some(dir) = file.parent()
        && let Err(error) = std::fs::create_dir_all(dir)
    {
        panic!("config dir: {error}");
    }
    if let Err(error) = regia_test_utils::write_atomic(&file, text.as_bytes()) {
        panic!("write: {error}");
    }
    let state = run(&present);
    assert!(state.loaded, "{:?}", state.load);
    assert_eq!(
        state.counters.evaluations, 1,
        "the install evaluates once; a zero step waits"
    );
    assert_eq!(state.targets.first().and_then(|t| t.value), Some(-2.0));

    if let Err(error) = regia_test_utils::write_atomic(&file, b"(format_version: 2)") {
        panic!("write: {error}");
    }
    let state = run(&present);
    assert!(!state.loaded);
    assert!(
        matches!(&state.load, DspLoad::Off { code, .. } if code == codes::NEWER_FORMAT),
        "{:?}",
        state.load
    );
    let _ = std::fs::remove_dir_all(&missing);
    let _ = std::fs::remove_dir_all(&present);
}

/// Between evaluation ticks (`tick_hz` 1): a fader the game moves is re-applied at once with the
/// held sum, and an output resume writes the held values onto the new tracks before the next tick.
#[test]
fn dsp_reapplies_between_ticks() {
    let mut audio = new_audio();
    let def = graph(
        1,
        vec![constant("one", 1.0)],
        vec![ModulationDef::new(
            DspTarget::BusVolume { bus: bus("Dry") },
            "one",
            -5.0,
        )],
    );
    install(&mut audio, &def);
    frame(&mut audio, DT);
    assert_eq!(target_value(&audio, "bus_volume(Dry)"), Some(-5.0));
    for _ in 0..10 {
        frame(&mut audio, DT);
    }
    let counters = audio.dsp_state().counters;
    assert_eq!(
        (counters.evaluations, counters.reapplies),
        (1, 0),
        "a steady base waits for the tick"
    );

    if let Err(error) = audio.set_bus_volume("Dry", -8.0, std::time::Duration::ZERO) {
        panic!("fader: {error}");
    }
    frame(&mut audio, DT);
    let state = audio.dsp_state();
    assert_eq!(state.counters.evaluations, 1, "no evaluation yet at 1 Hz");
    assert_eq!(state.counters.reapplies, 1, "the moved fader was re-applied");
    assert_eq!(
        target_value(&audio, "bus_volume(Dry)"),
        Some(-13.0),
        "new base −8 plus the held −5"
    );

    audio.suspend_output();
    frame(&mut audio, DT);
    assert!(audio.resume_output(), "the offline backend resumes");
    frame(&mut audio, DT);
    let state = audio.dsp_state();
    assert_eq!(state.counters.evaluations, 1, "still no evaluation at 1 Hz");
    assert_eq!(
        state.counters.reapplies, 2,
        "the resumed tracks got the held value"
    );
    assert_eq!(state.counters.write_failures, 0);
}

fn rover() -> regia_audio::AudioPatch {
    let def = match regia_audio::AudioPatchDef::from_ron(
        r#"(
        version: 2,
        name: "rover",
        bus: Some("Dry"),
        parameters: [(name: "speed", min: 0.0, max: 30.0, smoothing_secs: 0.0),
                     (name: "load", min: 0.0, max: 1.0, smoothing_secs: 0.0)],
        layers: [(name: "motor", sound: Some("s"))],
    )"#,
    ) {
        Ok(def) => def,
        Err(error) => panic!("patch: {error}"),
    };
    let sound = tone();
    match regia_audio::AudioPatch::from_def(def, |_| Ok(sound.clone())) {
        Ok(patch) => patch,
        Err(error) => panic!("patch sounds: {error}"),
    }
}

fn patch_target(audio: &Audio, id: u64, name: &str) -> f32 {
    audio
        .patch_state()
        .iter()
        .find(|p| p.id == id)
        .and_then(|p| p.parameters.iter().find(|q| q.name == name))
        .map_or(f32::NAN, |q| q.target)
}

/// Spec 130 § 2.3: a `patch_parameter` target adds to the target the game set (by asset name
/// `audio/rover` or declared name), follows a new game set, clamps to the declared range without
/// moving the base, and a `patch_param` modulator reads the smoothed value.
#[test]
fn dsp_patch_parameter_keeps_the_game_base() {
    let mut audio = new_audio();
    let id = match audio.spawn_patch(rover()) {
        Ok(id) => id,
        Err(error) => panic!("spawn: {error}"),
    };
    if let Err(error) = audio.patch_set_param(id, "speed", 10.0) {
        panic!("set speed: {error}");
    }
    let def = graph(
        60,
        vec![
            constant("one", 1.0),
            modulator(
                "rpm",
                ModulatorSource::PatchParam(regia_audio::dsp_graph::PatchParamSourceDef {
                    patch: "rover".into(),
                    parameter: "speed".into(),
                }),
            ),
        ],
        vec![
            ModulationDef::new(
                DspTarget::PatchParameter {
                    patch: "audio/rover".into(),
                    parameter: "speed".into(),
                },
                "one",
                5.0,
            ),
            ModulationDef::new(
                DspTarget::PatchParameter {
                    patch: "rover".into(),
                    parameter: "load".into(),
                },
                "rpm",
                0.01,
            ),
        ],
    );
    install(&mut audio, &def);
    frame(&mut audio, DT);
    assert_eq!(patch_target(&audio, id, "speed"), 15.0, "game 10 + 5");
    for _ in 0..5 {
        frame(&mut audio, DT);
    }
    assert_eq!(
        patch_target(&audio, id, "speed"),
        15.0,
        "the runtime's own write is not a new base"
    );
    if let Err(error) = audio.patch_set_param(id, "speed", 28.0) {
        panic!("set speed: {error}");
    }
    frame(&mut audio, DT);
    assert_eq!(
        patch_target(&audio, id, "speed"),
        30.0,
        "game 28 + 5, cut at the declared max"
    );
    let state = audio.dsp_state();
    let speed = state
        .targets
        .iter()
        .find(|t| t.target == "patch_parameter(audio/rover, speed)");
    assert!(
        speed.is_some_and(|t| t.base == Some(28.0) && t.value == Some(30.0)),
        "{speed:?}"
    );
    assert!(state.counters.dsp_rejected_values >= 1);
    // `load` follows the smoothed speed (0.01 per unit), within its 0..=1 range.
    let load = patch_target(&audio, id, "load");
    assert!(load > 0.0 && load <= 1.0, "load {load}");
    let rpm = state.modulators.iter().find(|m| m.name == "rpm").map(|m| m.value);
    assert!(rpm.is_some_and(|v| v > 0.0), "{rpm:?}");

    audio.dsp_clear();
    assert_eq!(
        patch_target(&audio, id, "speed"),
        28.0,
        "clearing the graph restores the game's target"
    );
}

/// While a bus is muted the snapshot reports no base and no written value (the mute floor is
/// not the fader the law adds to) and the held sum stays put for the unmute.
#[test]
fn dsp_muted_bus_reports_no_base() {
    let mut audio = new_audio();
    install(
        &mut audio,
        &graph(
            1,
            vec![constant("one", 1.0)],
            vec![ModulationDef::new(
                DspTarget::BusVolume { bus: bus("Dry") },
                "one",
                -5.0,
            )],
        ),
    );
    frame(&mut audio, DT);
    if let Err(error) = audio.set_bus_mute("Dry", true) {
        panic!("mute: {error}");
    }
    frame(&mut audio, DT);
    let state = audio.dsp_state();
    assert_eq!(state.counters.evaluations, 1, "mute is not a new tick");
    let target = state.targets.iter().find(|t| t.target == "bus_volume(Dry)");
    assert!(
        target.is_some_and(|t| t.base.is_none() && t.value.is_none() && t.sum == -5.0),
        "a muted bus reports no base and no write, and keeps the held sum: {target:?}"
    );
}

/// ADR-10768 point 6: between evaluation ticks, a bus the mixer silenced and then unmuted is
/// written again with the held sum. Mute is not a new base the law should keep.
///
/// `tick_hz` is 1, so the mute and the unmute each fall between ticks. The held sum is −5 dB
/// on a 0 dB bus.
#[test]
fn dsp_reapplies_after_unmute_between_ticks() {
    let mut audio = new_audio();
    install(
        &mut audio,
        &graph(
            1,
            vec![constant("one", 1.0)],
            vec![ModulationDef::new(
                DspTarget::BusVolume { bus: bus("Dry") },
                "one",
                -5.0,
            )],
        ),
    );
    frame(&mut audio, DT);
    assert_eq!(target_value(&audio, "bus_volume(Dry)"), Some(-5.0));
    assert_eq!(audio.dsp_state().counters.evaluations, 1);

    if let Err(error) = audio.set_bus_mute("Dry", true) {
        panic!("mute: {error}");
    }
    frame(&mut audio, DT);
    if let Err(error) = audio.set_bus_mute("Dry", false) {
        panic!("unmute: {error}");
    }
    frame(&mut audio, DT);

    let state = audio.dsp_state();
    assert_eq!(state.counters.evaluations, 1, "unmute is not a new tick");
    assert!(
        state.counters.reapplies >= 1,
        "unmute must re-apply the held sum, reapplies {}",
        state.counters.reapplies
    );
    assert_eq!(
        target_value(&audio, "bus_volume(Dry)"),
        Some(-5.0),
        "held −5 dB is back on the bus; state {:?}",
        state.targets.iter().find(|t| t.target == "bus_volume(Dry)")
    );
}

/// The first frame of a run has a zero gameplay delta (`RealTime`'s first tick). `DspSync`
/// still force-evaluates and writes. The mixer's next tick then applies the composed level
/// because `last_applied_db` is still NaN. That apply must not leave the bus unmodulated until
/// the next `tick_hz` slot: the numeric base does not move, so a base-diff reapply misses it.
#[test]
fn dsp_zero_delta_write_survives_the_mixers_first_apply() {
    let mut audio = new_audio();
    install(
        &mut audio,
        &graph(
            1,
            vec![constant("one", 1.0)],
            vec![ModulationDef::new(
                DspTarget::BusVolume { bus: bus("Dry") },
                "one",
                -12.0,
            )],
        ),
    );
    looping_on(&mut audio, &tone(), "Dry");
    // Control: one real tick applies the composed level, then the same step writes −12 dB.
    let mut held_audio = new_audio();
    install(
        &mut held_audio,
        &graph(
            1,
            vec![constant("one", 1.0)],
            vec![ModulationDef::new(
                DspTarget::BusVolume { bus: bus("Dry") },
                "one",
                -12.0,
            )],
        ),
    );
    looping_on(&mut held_audio, &tone(), "Dry");
    frame(&mut held_audio, DT);
    let held = settled_peak(&mut held_audio);

    // The production order: a zero-delta frame writes, the next real tick is the NaN apply.
    frame(&mut audio, 0.0);
    frame(&mut audio, DT);
    let after = settled_peak(&mut audio);
    let state = audio.dsp_state();
    assert_eq!(
        state.counters.evaluations, 1,
        "the second frame is not a tick yet"
    );
    assert!(
        held > 0.01 && after > 0.01,
        "both renders play: held {held}, after {after}"
    );
    let ratio = after / held;
    assert!(
        (ratio - 1.0).abs() < 0.2,
        "the mixer's first apply wiped the held −12 dB: tail ratio {ratio} (held {held}, after {after}); \
         dsp_state still says {:?}",
        state.targets.iter().find(|t| t.target == "bus_volume(Dry)")
    );
}

/// Peak of the settled tail of an offline block (the 10 ms write tween has finished).
fn settled_peak(audio: &mut Audio) -> f32 {
    let samples = render(audio, 24_000);
    let left: Vec<f32> = samples.iter().copied().step_by(2).collect();
    let start = left.len().saturating_sub(2_400);
    left[start..]
        .iter()
        .map(|sample| sample.abs())
        .fold(0.0, f32::max)
}

/// `counters.dropped` counts targets whose bus or send the live tree no longer has, as of the
/// last step, not only as of the last evaluation. A layout edit between ticks (tick_hz 1)
/// removes the bus immediately.
#[test]
fn dsp_dropped_counter_updates_between_ticks() {
    let mut audio = new_audio();
    install(
        &mut audio,
        &graph(
            1,
            vec![constant("one", 1.0)],
            vec![ModulationDef::new(
                DspTarget::BusVolume { bus: bus("Dry") },
                "one",
                -5.0,
            )],
        ),
    );
    frame(&mut audio, DT);
    assert_eq!(audio.dsp_state().counters.dropped, 0);

    let text = LAYOUT.replace("    (name: \"Dry\", parent: Some(\"Master\")),\n", "");
    let shrunk = match BusLayout::parse(&text) {
        Ok(layout) => layout,
        Err(error) => panic!("layout without Dry: {error}\n{text}"),
    };
    if let Err(error) = audio.set_bus_layout(shrunk) {
        panic!("remove Dry: {error}");
    }
    frame(&mut audio, DT);

    let state = audio.dsp_state();
    assert_eq!(state.counters.evaluations, 1, "the removal is between ticks");
    let target = state.targets.iter().find(|t| t.target == "bus_volume(Dry)");
    assert!(
        target.is_some_and(|t| t.dropped),
        "the target is dropped: {target:?}"
    );
    assert_eq!(
        state.counters.dropped, 1,
        "the counter matches the target flag between ticks"
    );
}

/// `Audio::dsp_set` addresses one game parameter. A modulator's own name wins when that
/// string is also another modulator's parameter name: the other parameter stays put.
#[test]
fn dsp_set_modulator_name_does_not_clobber_another_parameter() {
    let mut audio = new_audio();
    install(
        &mut audio,
        &graph(
            60,
            vec![
                modulator(
                    "alpha",
                    ModulatorSource::GameParam(GameParamDef { name: "beta".into() }),
                ),
                modulator(
                    "beta",
                    ModulatorSource::GameParam(GameParamDef { name: "gamma".into() }),
                ),
            ],
            vec![ModulationDef::new(
                DspTarget::BusVolume { bus: bus("Dry") },
                "beta",
                1.0,
            )],
        ),
    );
    if let Err(error) = audio.dsp_set("beta", 4.0) {
        panic!("set beta: {error}");
    }
    let params = audio.dsp_state().game_params;
    let value = |name: &str| params.iter().find(|(n, _)| n == name).map(|(_, v)| *v);
    assert_eq!(
        value("gamma"),
        Some(4.0),
        "the modulator named beta reads gamma: {params:?}"
    );
    assert_eq!(
        value("beta"),
        Some(0.0),
        "alpha's parameter beta is a different slot and stays 0: {params:?}"
    );
}

/// A mixer mute/unmute can happen without a DSP step observing the mute. Even when the
/// final base is identical, the mixer overwrote the track and the held sum must return.
#[test]
fn dsp_reapplies_after_unobserved_mute_cycle() {
    let mut audio = new_audio();
    install(
        &mut audio,
        &graph(
            1,
            vec![constant("one", 1.0)],
            vec![ModulationDef::new(
                DspTarget::BusVolume { bus: bus("Dry") },
                "one",
                -12.0,
            )],
        ),
    );
    looping_on(&mut audio, &tone(), "Dry");
    frame(&mut audio, DT);
    let held = settled_peak(&mut audio);
    audio.set_bus_mute("Dry", true).expect("mute");
    audio.tick(DT);
    audio.set_bus_mute("Dry", false).expect("unmute");
    frame(&mut audio, DT);
    let after = settled_peak(&mut audio);
    assert!((after / held - 1.0).abs() < 0.02, "held {held}, after {after}");
    assert_eq!(audio.dsp_state().counters.evaluations, 1);
}

/// Starting and ending a take replace every track. Held bus/filter/send modulation must
/// reach both new trees without waiting for the next 1 Hz evaluation.
#[test]
fn dsp_mixdown_swaps_reapply_held_targets() {
    let mut audio = new_audio();
    install(
        &mut audio,
        &graph(
            1,
            vec![constant("one", 1.0)],
            vec![
                ModulationDef::new(DspTarget::BusVolume { bus: bus("Dry") }, "one", -12.0),
                ModulationDef::new(DspTarget::BusFilterCutoff { bus: bus("Amb") }, "one", 500.0),
                ModulationDef::new(
                    DspTarget::SendLevel {
                        bus: bus("Amb"),
                        send: bus("Verb"),
                    },
                    "one",
                    -6.0,
                ),
            ],
        ),
    );
    frame(&mut audio, DT);
    looping_on(&mut audio, &tone(), "Dry");
    let held = settled_peak(&mut audio);
    let before = audio.dsp_state().counters;
    let generation = audio.output_generation();
    audio
        .begin_mixdown(&regia_audio::MixdownSettings::default())
        .expect("begin take");
    assert_ne!(
        audio.output_generation(),
        generation,
        "the take replaced the tracks"
    );
    looping_on(&mut audio, &tone(), "Dry");
    frame(&mut audio, DT);
    let during = settled_peak(&mut audio);
    assert!((during / held - 1.0).abs() < 0.02, "held {held}, take {during}");
    assert_eq!(audio.dsp_state().counters.reapplies, before.reapplies + 3);
    let generation = audio.output_generation();
    assert!(audio.end_mixdown());
    assert_ne!(
        audio.output_generation(),
        generation,
        "the output tracks were restored"
    );
    looping_on(&mut audio, &tone(), "Dry");
    frame(&mut audio, DT);
    let after = settled_peak(&mut audio);
    assert!((after / held - 1.0).abs() < 0.02, "held {held}, restored {after}");
    let counters = audio.dsp_state().counters;
    assert_eq!(counters.evaluations, 1);
    assert_eq!(counters.reapplies, before.reapplies + 6);
}

/// A take has its own live offline mixer even when the device output is suspended.
#[test]
fn dsp_evaluates_in_a_take_while_device_output_is_suspended() {
    let mut audio = new_audio();
    install(
        &mut audio,
        &graph(
            60,
            vec![constant("one", 1.0)],
            vec![ModulationDef::new(
                DspTarget::BusVolume { bus: bus("Dry") },
                "one",
                -12.0,
            )],
        ),
    );
    audio.suspend_output();
    audio
        .begin_mixdown(&regia_audio::MixdownSettings::default())
        .expect("take");
    looping_on(&mut audio, &tone(), "Dry");
    frame(&mut audio, DT);
    let peak = settled_peak(&mut audio);
    assert_eq!(target_value(&audio, "bus_volume(Dry)"), Some(-12.0));
    assert!(peak > 0.05 && peak < 0.08, "the take applies -12 dB: {peak}");
    assert!(audio.output_suspended(), "the device remains suspended");
    assert!(audio.end_mixdown());
    assert!(audio.output_suspended());
}

/// A parameter alias cannot shadow a modulator that has no game-parameter slot.
#[test]
fn dsp_set_does_not_use_an_alias_owned_by_a_constant() {
    let mut audio = new_audio();
    install(
        &mut audio,
        &graph(
            60,
            vec![
                constant("beta", 1.0),
                modulator(
                    "alpha",
                    ModulatorSource::GameParam(GameParamDef { name: "beta".into() }),
                ),
            ],
            vec![],
        ),
    );
    assert_eq!(
        audio.dsp_set("beta", 4.0).expect_err("constant owns beta").code(),
        codes::UNKNOWN_MODULATOR
    );
    assert_eq!(audio.dsp_state().game_params, vec![("beta".into(), 0.0)]);
    audio.dsp_set("alpha", 3.0).expect("exact game modulator");
    assert_eq!(audio.dsp_state().game_params, vec![("beta".into(), 3.0)]);
}

/// Removing then restoring a send between evaluations updates both the snapshot flags and
/// dropped count, and immediately restores the held sum onto the recreated route.
#[test]
fn dsp_dropped_send_recovers_between_ticks() {
    let mut audio = new_audio();
    install(
        &mut audio,
        &graph(
            1,
            vec![constant("one", 1.0)],
            vec![ModulationDef::new(
                DspTarget::SendLevel {
                    bus: bus("Amb"),
                    send: bus("Verb"),
                },
                "one",
                -6.0,
            )],
        ),
    );
    frame(&mut audio, DT);
    let mut without_send = layout();
    without_send
        .buses
        .iter_mut()
        .find(|b| b.name == "Amb")
        .expect("Amb")
        .sends
        .clear();
    audio.set_bus_layout(without_send).expect("remove route");
    frame(&mut audio, DT);
    let missing = audio.dsp_state();
    assert_eq!(missing.counters.evaluations, 1);
    assert_eq!(missing.counters.dropped, 1);
    assert!(missing.targets[0].dropped);
    assert_eq!(missing.targets[0].base, None);
    assert_eq!(missing.targets[0].value, None);
    assert_eq!(missing.targets[0].sum, -6.0);
    audio.set_bus_layout(layout()).expect("restore route");
    frame(&mut audio, DT);
    let restored = audio.dsp_state();
    assert_eq!(restored.counters.evaluations, 1);
    assert_eq!(restored.counters.dropped, 0);
    assert!(!restored.targets[0].dropped);
    assert_eq!(restored.targets[0].base, Some(-12.0));
    assert_eq!(restored.targets[0].value, Some(-18.0));
}

/// DSP observes suspend generations during an active take. A later device resume must
/// still invalidate every held target even if no further suspend occurred after that step.
#[test]
fn dsp_resume_after_a_suspended_take_restores_every_target() {
    let mut audio = new_audio();
    install(
        &mut audio,
        &graph(
            1,
            vec![constant("one", 1.0)],
            vec![
                ModulationDef::new(DspTarget::BusVolume { bus: bus("Dry") }, "one", -12.0),
                ModulationDef::new(DspTarget::BusFilterCutoff { bus: bus("Amb") }, "one", 500.0),
                ModulationDef::new(
                    DspTarget::SendLevel {
                        bus: bus("Amb"),
                        send: bus("Verb"),
                    },
                    "one",
                    -6.0,
                ),
            ],
        ),
    );
    frame(&mut audio, DT);
    audio.suspend_output();
    audio
        .begin_mixdown(&regia_audio::MixdownSettings::default())
        .expect("take");
    frame(&mut audio, DT);
    let before = audio.dsp_state().counters;
    assert_eq!(before.evaluations, 1);
    assert_eq!(before.reapplies, 3);
    assert!(audio.end_mixdown());
    let generation = audio.output_generation();
    assert!(audio.resume_output());
    assert_ne!(
        audio.output_generation(),
        generation,
        "resume replaced every track"
    );
    frame(&mut audio, DT);
    let state = audio.dsp_state();
    assert_eq!(state.counters.evaluations, 1);
    assert_eq!(state.counters.reapplies, before.reapplies + 3);
    assert_eq!(state.counters.write_failures, 0);
    assert_eq!(state.targets[0].value, Some(-12.0));
    assert_eq!(state.targets[1].value, Some(4500.0));
    assert_eq!(state.targets[2].value, Some(-18.0));
}
