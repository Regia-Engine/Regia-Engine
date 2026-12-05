// SPDX-License-Identifier: MPL-2.0
//! Cost probe for `DspSync` at the spec 130 § 6 caps: 64 modulators and 256 modulations, an
//! evaluation every step. Prints the mean step time; asserts no time (the number goes to
//! `docs/perf-log.md`, spec 130 § 10). Run by hand:
//! `cargo test -p regia_audio --release --test dsp_runtime_perf -- --ignored --nocapture`.

use regia_audio::dsp_graph::{
    AudioGraphDef, BusMeterDef, ConstantDef, DspTarget, GameParamDef, LfoDef, LfoShape, MeterFigure,
    ModulationDef, ModulatorDef, ModulatorSource, RandomDef,
};
use regia_audio::{Audio, AudioSettings, BusLayout, DspLoad};

const BUSES: usize = 16;

fn layout() -> BusLayout {
    let mut text = String::from("(buses: [(name: \"Master\")");
    for i in 0..BUSES {
        text.push_str(&format!(
            ", (name: \"B{i}\", parent: Some(\"Master\"), effects: [LowPass(cutoff_hz: 4000.0, resonance: 0.0)], \
             sends: [(bus: \"Verb\", volume_db: -12.0)])"
        ));
    }
    text.push_str("], send_buses: [(name: \"Verb\")])");
    match BusLayout::parse(&text) {
        Ok(layout) => layout,
        Err(error) => panic!("layout: {error}"),
    }
}

fn at_the_caps() -> AudioGraphDef {
    let mut modulators = Vec::with_capacity(64);
    for i in 0..64 {
        let name = format!("m{i}");
        let source = match i % 5 {
            0 => ModulatorSource::Constant(ConstantDef { value: 0.25 }),
            1 => ModulatorSource::Lfo(LfoDef {
                shape: LfoShape::Sine,
                rate_hz: 0.1 + i as f32 * 0.1,
                phase: 0.0,
            }),
            2 => ModulatorSource::Random(RandomDef {
                rate_hz: 10.0,
                seed: i as u64,
            }),
            3 => ModulatorSource::BusMeter(BusMeterDef {
                bus: format!("B{}", i % BUSES),
                figure: MeterFigure::RmsDb,
                attack_secs: 0.01,
                release_secs: 0.1,
            }),
            _ => ModulatorSource::GameParam(GameParamDef {
                name: format!("g{i}"),
            }),
        };
        modulators.push(ModulatorDef::new(name, source));
    }
    let mut modulations = Vec::with_capacity(256);
    for i in 0..256 {
        let bus = format!("B{}", i % BUSES);
        let target = match (i / BUSES) % 3 {
            0 => DspTarget::BusVolume { bus },
            1 => DspTarget::BusFilterCutoff { bus },
            _ => DspTarget::SendLevel {
                bus,
                send: "Verb".into(),
            },
        };
        let mut m = ModulationDef::new(target, format!("m{}", i % 64), 0.5);
        if i % 4 == 0 {
            m.curve = Some(vec![(-1.0, -0.5), (0.0, 0.0), (1.0, 1.0)]);
        }
        modulations.push(m);
    }
    AudioGraphDef {
        tick_hz: 240,
        modulators,
        modulations,
        ..AudioGraphDef::default()
    }
}

#[test]
#[ignore = "cost probe: prints a timing, asserts none"]
fn dsp_sync_cost_at_the_caps() {
    let mut audio = Audio::new(&AudioSettings {
        headless: true,
        buses: layout(),
        ..AudioSettings::default()
    });
    match audio.dsp_install(&at_the_caps()) {
        Ok(DspLoad::Loaded { .. }) => {}
        other => panic!("install: {other:?}"),
    }
    let dt = 1.0 / 240.0;
    for _ in 0..1_000 {
        audio.dsp_step(dt);
    }
    const STEPS: u32 = 20_000;
    let start = std::time::Instant::now();
    for _ in 0..STEPS {
        audio.dsp_step(dt);
    }
    let elapsed = start.elapsed();
    let state = audio.dsp_state();
    println!(
        "audio.dsp_sync at the caps: {} modulators, {} targets, {:.4} ms per evaluating step (mean of {STEPS}); \
         evaluations {}, writes {}",
        state.modulators.len(),
        state.targets.len(),
        elapsed.as_secs_f64() * 1e3 / f64::from(STEPS),
        state.counters.evaluations,
        state.counters.writes,
    );
}
