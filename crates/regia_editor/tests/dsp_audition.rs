// SPDX-License-Identifier: MPL-2.0
//! `editor.dsp_audition` (spec 130 § 7, ADR-10787): the offline audition renders a
//! DSP graph to a buffer on fixed game steps. Headless offline mixer, fixed steps, no wall
//! clock, no GPU.

use regia_agent::protocol::RpcError;
use regia_audio::dsp_graph::{
    AudioGraphDef, ConstantDef, DspTarget, LfoDef, LfoShape, ModulationDef, ModulatorDef, ModulatorSource,
};
use regia_audio::{Audio, AudioSettings, BusLayout, DspLoad, LoopRegion, MixdownSettings, PlaybackParams};
use regia_ecs::prelude::*;
use regia_editor::dsp_audition::{
    AUDITION_MAX_FRAMES, AUDITION_SAMPLE_RATE, AUDITION_STEP_FRAMES, AuditionRequest, render_audition,
    sample_hash, sine_probe,
};
use serde_json::{Value, json};

/// `Amb`: a 4 kHz low-pass and a −12 dB send into `Verb`. `Dry`: no effects, no sends.
const LAYOUT: &str = r#"(buses: [
    (name: "Master"),
    (name: "Amb", parent: Some("Master"), effects: [LowPass(cutoff_hz: 4000.0, resonance: 0.0)],
     sends: [(bus: "Verb", volume_db: -12.0)]),
    (name: "Dry", parent: Some("Master")),
], send_buses: [(name: "Verb", effects: [Reverb(feedback: 0.5, damping: 0.4, stereo_width: 1.0, mix: 1.0)])])"#;

fn new_audio() -> Audio {
    let buses = match BusLayout::parse(LAYOUT) {
        Ok(layout) => layout,
        Err(error) => panic!("test layout: {error}"),
    };
    Audio::new(&AudioSettings {
        headless: true,
        buses,
        ..AudioSettings::default()
    })
}

/// A patch with two parameters, for a modulation loop through patch parameters.
const PATCH: &str = r#"(
    version: 2,
    name: "rover",
    bus: Some("Dry"),
    parameters: [
        (name: "rpm", min: 0.0, max: 1.0),
        (name: "load", min: 0.0, max: 1.0),
    ],
    layers: [
        (name: "motor", sound: Some("audio/motor.ogg")),
    ],
)"#;

/// A temp project whose `config/audio.ron` is [`LAYOUT`] (so the DSP Graph panel resolves the
/// names the edit world's mixer has) with one patch, and an edit world with that mixer.
fn project_world() -> (World, std::path::PathBuf) {
    let root = regia_test_utils::unique_temp_dir("dsp-audition");
    std::fs::create_dir_all(root.join("config")).expect("config dir");
    std::fs::write(root.join("config/audio.ron"), LAYOUT).expect("audio.ron");
    std::fs::create_dir_all(root.join("assets/audio")).expect("assets dir");
    std::fs::write(root.join("assets/audio/rover.audiopatch.ron"), PATCH).expect("patch");
    let mut world = world_with_audio();
    world.insert_resource(regia_editor::agent_ext::EditorProject {
        root: Some(root.clone()),
    });
    (world, root)
}

/// One of the DSP Graph panel's methods (work item 8177).
fn panel(world: &mut World, name: &str, params: Value) -> Value {
    let methods = regia_editor::dsp::methods();
    let Some((_, handler)) = methods.iter().find(|(s, _)| s.name == name) else {
        panic!("{name} is not in dsp::methods()");
    };
    match handler(world, &params) {
        Ok(v) => v,
        Err(e) => panic!("{name} {params}: {} {:?}", e.message, e.data),
    }
}

fn world_with_audio() -> World {
    let mut world = World::new();
    world.insert_resource(new_audio());
    world
}

fn lfo(name: &str, rate_hz: f32) -> ModulatorDef {
    ModulatorDef::new(
        name,
        ModulatorSource::Lfo(LfoDef {
            shape: LfoShape::Sine,
            rate_hz,
            phase: 0.0,
        }),
    )
}

/// A 2 Hz sine LFO sweeps `Amb`'s low-pass 200..7800 Hz; a 0.5 Hz one moves its fader ±6 dB.
fn wired_graph() -> AudioGraphDef {
    AudioGraphDef {
        tick_hz: 60,
        modulators: vec![lfo("sweep", 2.0), lfo("swell", 0.5)],
        modulations: vec![
            ModulationDef::new(DspTarget::BusFilterCutoff { bus: "Amb".into() }, "sweep", 3_800.0),
            ModulationDef::new(DspTarget::BusVolume { bus: "Amb".into() }, "swell", 6.0),
        ],
        ..AudioGraphDef::default()
    }
}

fn request(frames: usize, bus: &str, taps: &[&str]) -> AuditionRequest {
    AuditionRequest {
        frames,
        bus: bus.into(),
        taps: taps.iter().map(|t| (*t).to_owned()).collect(),
    }
}

fn call(world: &mut World, params: Value) -> Result<Value, RpcError> {
    let methods = regia_editor::dsp_audition::methods();
    let Some((_, handler)) = methods.iter().find(|(s, _)| s.name == "editor.dsp_audition") else {
        panic!("editor.dsp_audition is not in dsp_audition::methods()");
    };
    handler(world, &params)
}

fn ok(world: &mut World, params: Value) -> Value {
    match call(world, params.clone()) {
        Ok(v) => v,
        Err(e) => panic!("editor.dsp_audition {params}: {} {:?}", e.message, e.data),
    }
}

fn code(world: &mut World, params: Value) -> String {
    match call(world, params.clone()) {
        Ok(v) => panic!("editor.dsp_audition {params} rendered: {v}"),
        Err(e) => e
            .data
            .as_ref()
            .and_then(|d| d.get("code"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
    }
}

fn tap<'a>(result: &'a Value, bus: &str) -> &'a Value {
    match result["taps"]
        .as_array()
        .and_then(|t| t.iter().find(|t| t["bus"] == bus))
    {
        Some(tap) => tap,
        None => panic!("no tap {bus} in {result}"),
    }
}

fn num(v: &Value) -> f64 {
    match v.as_f64() {
        Some(n) => n,
        None => panic!("not a number: {v}"),
    }
}

/// The same graph and probe mixed by the runtime itself, as its own tests drive it: one
/// `AudioSync` tick, one `DspSync` step and one 800-frame `render_offline` block per 60 Hz game
/// frame (spec 130 § 6) on the headless output. No mixdown.
fn runtime_mix(def: Option<&AudioGraphDef>, bus: &str, frames: usize) -> Vec<f32> {
    let mut audio = new_audio();
    if let Some(def) = def {
        match audio.dsp_install(def) {
            Ok(DspLoad::Loaded { .. }) => {}
            other => panic!("install: {other:?}"),
        }
    }
    let probe = match sine_probe() {
        Ok(p) => p,
        Err(e) => panic!("probe: {e}"),
    };
    let params = PlaybackParams {
        bus: Some(bus.into()),
        loop_region: Some(LoopRegion {
            start_secs: 0.0,
            end_secs: None,
        }),
        ..PlaybackParams::default()
    };
    if let Err(e) = audio.start_asset(&probe, params) {
        panic!("probe start: {e}");
    }
    let mut out = Vec::with_capacity(frames * 2);
    let mut left = frames;
    while left > 0 {
        let n = left.min(800);
        let dt = n as f64 / 48_000.0;
        audio.tick(dt);
        audio.dsp_step(dt);
        match audio.render_offline(n) {
            Ok(block) => out.extend_from_slice(&block),
            Err(e) => panic!("block: {e}"),
        }
        left -= n;
    }
    out
}

// ------------------------------------------------------------------ acceptance

/// The audition buffer's hash equals the runtime mix of the same graph and the same step count.
#[test]
fn dsp_audition_matches_runtime() {
    let def = wired_graph();
    // 3 s and a partial last step (144 200 = 180 · 800 + 200).
    let frames = 144_200;
    let reference = runtime_mix(Some(&def), "Amb", frames);
    assert_eq!(reference.len(), frames * 2);

    let mut audio = new_audio();
    let probe = sine_probe().ok();
    let report = match render_audition(
        &mut audio,
        Some(&def),
        probe.as_ref(),
        &request(frames, "Amb", &["Master"]),
    ) {
        Ok(r) => r,
        Err(e) => panic!("audition: {e}"),
    };
    assert_eq!(report.steps, frames.div_ceil(AUDITION_STEP_FRAMES));
    assert_eq!(report.steps, 181);
    assert_eq!(report.samples.len(), frames * 2);
    assert_eq!(report.graph, Some((2, 2)));
    assert_eq!(
        report.hash,
        sample_hash(&reference),
        "the audition buffer is the runtime's mix of the same graph and steps"
    );
    assert_eq!(
        report.taps[0].hash, report.hash,
        "the Master tap hashes the buffer"
    );
    assert!(report.samples == reference, "sample for sample");

    // Through the agent method, the hash is the same.
    let mut world = World::new();
    world.insert_resource(new_audio());
    let text = match def.to_ron() {
        Ok(t) => t,
        Err(e) => panic!("to_ron: {e}"),
    };
    let result = ok(
        &mut world,
        json!({ "frames": frames, "probe": "sine_440", "bus": "Amb", "graph": text }),
    );
    assert_eq!(result["hash"], format!("{:016x}", sample_hash(&reference)));
    assert_eq!(result["graph"]["source"], "param");
    assert_eq!(result["steps"], 181);
}

/// A graph that does not compile is refused with its code (graph text: the document reader's and
/// the runtime's own; the open document: the DSP Graph panel's compile, work item 8177), and the mixer
/// is left as it was: no mixdown running, the edit world's own graph still installed.
#[test]
fn dsp_audition_rejects_a_bad_graph() {
    let (mut world, root) = project_world();
    {
        let mut audio = world.resource_mut::<Audio>();
        let mut own = wired_graph();
        own.modulations.truncate(1);
        assert!(matches!(audio.dsp_install(&own), Ok(DspLoad::Loaded { .. })));
        for _ in 0..30 {
            audio.tick(1.0 / 60.0);
            audio.dsp_step(1.0 / 60.0);
        }
    }
    let before = world.resource::<Audio>().dsp_state();

    // The runtime's code: a modulation onto a bus the layout does not have.
    let mut unknown_bus = wired_graph();
    unknown_bus.modulations[1].target = DspTarget::BusVolume { bus: "Nope".into() };
    let text = unknown_bus.to_ron().unwrap_or_default();
    let err = match call(&mut world, json!({ "frames": 800, "graph": text })) {
        Err(e) => e,
        Ok(v) => panic!("rendered: {v}"),
    };
    let data = err.data.clone().unwrap_or(Value::Null);
    assert_eq!(data["code"], "dsp_unknown_bus", "{data}");
    assert!(
        data["errors"].as_array().is_some_and(|e| !e.is_empty()),
        "every finding is listed: {data}"
    );

    // The document reader's codes.
    let newer = "(format_version: 2, modulators: [], modulations: [])";
    assert_eq!(
        code(&mut world, json!({ "graph": newer })),
        "dsp_graph_newer_format"
    );
    assert_eq!(
        code(&mut world, json!({ "graph": "(nope" })),
        "dsp_graph_parse_failed"
    );
    let mut no_source = wired_graph();
    no_source.modulations[0].from = "missing".into();
    assert_eq!(
        code(
            &mut world,
            json!({ "graph": no_source.to_ron().unwrap_or_default() })
        ),
        "dsp_unknown_modulator"
    );

    // The same file opened in the DSP Graph panel: its compile refuses it, every issue listed.
    std::fs::write(root.join("config/audio_graph.ron"), &text).expect("graph file");
    panel(&mut world, "editor.dsp_open", json!({}));
    let err = match call(&mut world, json!({ "frames": 800 })) {
        Err(e) => e,
        Ok(v) => panic!("rendered: {v}"),
    };
    let data = err.data.clone().unwrap_or(Value::Null);
    assert_eq!(data["code"], "dsp_unknown_bus", "{data}");
    assert!(
        data["errors"].as_array().is_some_and(|e| e
            .iter()
            .any(|i| i["code"] == "dsp_unknown_bus" && i["target"].is_string())),
        "the compile's issue, with its target: {data}"
    );

    // Nothing changed on the mixer.
    let audio = world.resource::<Audio>();
    assert!(!audio.mixdown_active(), "no mixdown is left running");
    let after = audio.dsp_state();
    assert!(after.loaded, "the edit world's graph is still installed");
    assert_eq!(after.time_secs, before.time_secs, "its game time is untouched");
    assert_eq!(after.counters.evaluations, before.counters.evaluations);
}

// ------------------------------------------------------------------ the draft's rows

/// (1) The same request twice gives identical figures and hash.
#[test]
fn dsp_audition_is_deterministic() {
    let mut world = world_with_audio();
    let text = wired_graph().to_ron().unwrap_or_default();
    let params = json!({ "frames": 48_000, "bus": "Amb", "taps": ["Master", "Amb", "Verb"], "graph": text });
    let first = ok(&mut world, params.clone());
    let second = ok(&mut world, params);
    assert_eq!(
        first, second,
        "the same request renders the same figures and hashes"
    );
    // A runtime that ran before (game time, game params) does not leak into the audition.
    world.insert_resource(new_audio());
    {
        let mut audio = world.resource_mut::<Audio>();
        assert!(matches!(
            audio.dsp_install(&wired_graph()),
            Ok(DspLoad::Loaded { .. })
        ));
        for _ in 0..77 {
            audio.tick(1.0 / 60.0);
            audio.dsp_step(1.0 / 60.0);
        }
    }
    let third = ok(
        &mut world,
        json!({ "frames": 48_000, "bus": "Amb", "taps": ["Master", "Amb", "Verb"], "graph": wired_graph().to_ron().unwrap_or_default() }),
    );
    assert_eq!(
        first, third,
        "an edit world whose runtime ran 77 steps renders the same audition"
    );
}

/// (2) The sine probe with no graph reads −6.02 dBFS peak on the master and the RMS of a sine.
#[test]
fn dsp_audition_sine_probe_reads_its_level() {
    let mut world = world_with_audio();
    let result = ok(&mut world, json!({ "frames": 96_000, "probe": "sine_440" }));
    let master = tap(&result, "Master");
    let amplitude = 10f64.powf(-6.0 / 20.0);
    let expected_peak = 20.0 * amplitude.log10();
    let expected_rms = 20.0 * (amplitude / std::f64::consts::SQRT_2).log10();
    let peak = num(&master["peak_db"]);
    let rms = num(&master["rms_db"]);
    eprintln!(
        "sine_440 on Master: peak {peak:.4} dBFS, rms {rms:.4} dBFS, true peak {} dBTP",
        master["true_peak_db"]
    );
    assert!(
        (peak - (-6.02)).abs() <= 0.05,
        "peak {peak} dBFS, want -6.02 ± 0.05"
    );
    assert!((peak - expected_peak).abs() <= 0.05);
    assert!(
        (rms - expected_rms).abs() <= 0.05,
        "rms {rms} dBFS, want {expected_rms:.3} ± 0.05"
    );
    let true_peak = num(&master["true_peak_db"]);
    assert!(
        true_peak >= peak - 0.05 && true_peak <= peak + 0.5,
        "true peak {true_peak} near the sample peak {peak}"
    );
    assert_eq!(result["graph"]["source"], "none");
    assert_eq!(result["sample_rate"], AUDITION_SAMPLE_RATE);
    assert_eq!(master["nonfinite_samples"], 0);
}

/// (3) An LFO onto the cutoff lowers the tapped figures (the low half of the sweep cuts the
/// 440 Hz probe), and a graph whose only modulation is disabled renders bit for bit as no graph.
#[test]
fn dsp_audition_lfo_cutoff_moves_the_figures() {
    let mut world = world_with_audio();
    let plain = ok(
        &mut world,
        json!({ "frames": 96_000, "bus": "Amb", "taps": ["Amb"] }),
    );
    let mut sweep_only = wired_graph();
    sweep_only.modulations.truncate(1);
    let swept = ok(
        &mut world,
        json!({ "frames": 96_000, "bus": "Amb", "taps": ["Amb"], "graph": sweep_only.to_ron().unwrap_or_default() }),
    );
    let (plain_rms, swept_rms) = (
        num(&tap(&plain, "Amb")["rms_db"]),
        num(&tap(&swept, "Amb")["rms_db"]),
    );
    eprintln!("Amb rms: plain {plain_rms:.3} dBFS, cutoff swept 200..7800 Hz {swept_rms:.3} dBFS");
    assert!(
        swept_rms < plain_rms - 0.5,
        "the sweep's low half cuts the probe: {swept_rms} vs {plain_rms}"
    );

    let mut disabled = sweep_only;
    disabled.modulations[0].enabled = false;
    let unmodulated = ok(
        &mut world,
        json!({ "frames": 96_000, "bus": "Amb", "taps": ["Amb"], "graph": disabled.to_ron().unwrap_or_default() }),
    );
    assert_eq!(
        unmodulated["hash"], plain["hash"],
        "unmodulated = graph-free, bit for bit"
    );
    assert_eq!(tap(&unmodulated, "Amb"), tap(&plain, "Amb"));

    // A constant pinned at the bottom of the sweep cuts harder than the sweep's average.
    let pinned = AudioGraphDef {
        modulators: vec![ModulatorDef::new(
            "low",
            ModulatorSource::Constant(ConstantDef { value: -1.0 }),
        )],
        modulations: vec![ModulationDef::new(
            DspTarget::BusFilterCutoff { bus: "Amb".into() },
            "low",
            3_800.0,
        )],
        ..AudioGraphDef::default()
    };
    let low = ok(
        &mut world,
        json!({ "frames": 96_000, "bus": "Amb", "taps": ["Amb"], "graph": pinned.to_ron().unwrap_or_default() }),
    );
    let low_rms = num(&tap(&low, "Amb")["rms_db"]);
    assert!(
        low_rms < swept_rms,
        "200 Hz all the time cuts more: {low_rms} vs {swept_rms}"
    );
}

/// (4) `frames` outside 1..=480 000, or not an integer, is `dsp_bad_value`; the bounds render.
#[test]
fn dsp_audition_frames_bounds() {
    let mut world = world_with_audio();
    for bad in [
        json!(0),
        json!(AUDITION_MAX_FRAMES + 1),
        json!(-5),
        json!(1.5),
        json!("48000"),
    ] {
        assert_eq!(
            code(&mut world, json!({ "frames": bad })),
            "dsp_bad_value",
            "frames {bad}"
        );
    }
    for bad in [
        json!({ "taps": [] }),
        json!({ "taps": ["Master", "Master"] }),
        json!({ "taps": "Master" }),
        json!({ "taps": [3] }),
    ] {
        assert_eq!(code(&mut world, bad.clone()), "dsp_bad_value", "{bad}");
    }
    assert_eq!(code(&mut world, json!({ "taps": ["Nope"] })), "dsp_unknown_bus");
    assert_eq!(
        code(&mut world, json!({ "bus": "Verb" })),
        "dsp_unknown_bus",
        "a send bus cannot take the probe"
    );
    let one = ok(&mut world, json!({ "frames": 1 }));
    assert_eq!(
        (one["frames"].as_u64(), one["steps"].as_u64()),
        (Some(1), Some(1))
    );
    let full = ok(&mut world, json!({ "probe": "silence" }));
    assert_eq!(
        full["frames"], AUDITION_MAX_FRAMES,
        "the default is the 10 s maximum"
    );
    assert_eq!(full["steps"], AUDITION_MAX_FRAMES / AUDITION_STEP_FRAMES);
    assert_eq!(
        num(&tap(&full, "Master")["peak_db"]),
        -100.0,
        "silence reads the meter floor"
    );
}

/// (5) An unknown probe is `dsp_bad_probe`.
#[test]
fn dsp_audition_unknown_probe() {
    let mut world = world_with_audio();
    for bad in [
        json!("sine_441"),
        json!("noise"),
        json!(""),
        json!("sound:"),
        json!(5),
        json!("sound:audio/nope.ogg"),
    ] {
        assert_eq!(
            code(&mut world, json!({ "frames": 800, "probe": bad })),
            "dsp_bad_probe",
            "probe {bad}"
        );
    }
}

/// (6) No edit-world mixer, a suspended output, or a take already running is
/// `dsp_audition_mixer_down`.
#[test]
fn dsp_audition_mixer_down() {
    let mut world = World::new();
    assert_eq!(
        code(&mut world, json!({ "frames": 800 })),
        "dsp_audition_mixer_down",
        "no Audio"
    );
    world.insert_resource(new_audio());
    world.resource_mut::<Audio>().suspend_output();
    assert_eq!(
        code(&mut world, json!({ "frames": 800 })),
        "dsp_audition_mixer_down",
        "suspended"
    );
    world.insert_resource(new_audio());
    if let Err(e) = world
        .resource_mut::<Audio>()
        .begin_mixdown(&MixdownSettings::default())
    {
        panic!("mixdown: {e}");
    }
    assert_eq!(
        code(&mut world, json!({ "frames": 800 })),
        "dsp_audition_mixer_down",
        "a take is running"
    );
    assert!(
        world.resource_mut::<Audio>().end_mixdown(),
        "the running take is left alone"
    );
}

/// (7) A tap on a bus reports that bus's figures: the modulated `Amb` stem differs from the
/// master (which adds the `Verb` return), `Verb` carries the reverb, the idle `Dry` is silent.
#[test]
fn dsp_audition_taps_report_their_bus() {
    let mut world = world_with_audio();
    let result = ok(
        &mut world,
        json!({ "frames": 96_000, "bus": "Amb", "taps": ["Master", "Amb", "Verb", "Dry"], "graph": wired_graph().to_ron().unwrap_or_default() }),
    );
    let (master, amb, verb, dry) = (
        tap(&result, "Master"),
        tap(&result, "Amb"),
        tap(&result, "Verb"),
        tap(&result, "Dry"),
    );
    for t in [master, amb, verb, dry] {
        eprintln!(
            "{}: peak {} rms {} hash {}",
            t["bus"], t["peak_db"], t["rms_db"], t["hash"]
        );
    }
    assert_ne!(amb["hash"], master["hash"]);
    assert_ne!(amb["rms_db"], master["rms_db"]);
    assert!(master.get("true_peak_db").is_some() && amb.get("true_peak_db").is_none());
    assert!(num(&verb["rms_db"]) > -100.0, "the send carries the reverb");
    assert!(
        num(&verb["rms_db"]) < num(&amb["rms_db"]),
        "the −12 dB send is quieter than its bus"
    );
    assert_eq!(num(&dry["peak_db"]), -100.0, "nothing plays on Dry");
    assert_eq!(result["hash"], master["hash"]);
}

/// The audition leaves the edit world's mixer as it was: its runtime (game time, counters) is
/// put back and evaluates on the rebuilt tracks at the next step.
#[test]
fn dsp_audition_restores_the_edit_runtime() {
    let mut world = world_with_audio();
    {
        let mut audio = world.resource_mut::<Audio>();
        assert!(matches!(
            audio.dsp_install(&wired_graph()),
            Ok(DspLoad::Loaded { .. })
        ));
        for _ in 0..10 {
            audio.tick(1.0 / 60.0);
            audio.dsp_step(1.0 / 60.0);
        }
    }
    let before = world.resource::<Audio>().dsp_state();
    let empty = AudioGraphDef::default().to_ron().unwrap_or_default();
    let _ = ok(&mut world, json!({ "frames": 4_000, "graph": empty }));
    let mut audio = world.resource_mut::<Audio>();
    let after = audio.dsp_state();
    assert!(after.loaded);
    assert_eq!(after.time_secs, before.time_secs);
    assert_eq!(after.counters.writes, before.counters.writes);
    // tick_hz 60 and a 1 ms step: only the forced evaluation of the put-back runtime runs.
    audio.tick(0.001);
    audio.dsp_step(0.001);
    let next = audio.dsp_state();
    assert_eq!(
        next.counters.evaluations,
        before.counters.evaluations + 1,
        "evaluated at once"
    );
    assert_eq!(next.counters.write_failures, 0);
}

/// (8) Rule 8: the method is installed on the editor's agent extension, named in the agent
/// guide, on the book page with its codes, and in `book/COVERAGE.md`; its contract is heavy.
#[test]
fn dsp_audition_rule8_surface() {
    let mut world = World::new();
    regia_editor::agent_ext::install(&mut world);
    let extension = world.resource::<regia_agent::extension::AgentExtension>().clone();
    assert!(extension.method("editor.dsp_audition").is_some(), "installed");
    let contract = regia_agent::contract::contract("editor.dsp_audition");
    assert!(
        contract.is_some_and(|c| c.cost == regia_agent::contract::Cost::Heavy),
        "a heavy contract"
    );
    assert!(
        regia_agent::guide_mentions("editor.dsp_audition"),
        "agent.guide names the method"
    );
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let page = std::fs::read_to_string(root.join("book/agents/dsp-graph.md")).unwrap_or_default();
    for needle in [
        "editor.dsp_audition",
        "dsp_audition_mixer_down",
        "dsp_bad_probe",
        "dsp_bad_value",
        "dsp_unknown_bus",
    ] {
        assert!(page.contains(needle), "book/agents/dsp-graph.md names {needle}");
    }
    let coverage = std::fs::read_to_string(root.join("book/COVERAGE.md")).unwrap_or_default();
    assert!(
        coverage
            .lines()
            .any(|l| l.starts_with("| `editor.dsp_audition` |") && l.contains("agents/dsp-graph.md")),
        "COVERAGE row"
    );
}

// ------------------------------------------------------------ the DSP Graph panel (work item 8177)

/// Without `graph` text the audition renders the DSP Graph panel's open document as edited (saved
/// or not): the same samples as the file it was opened from, then the unsaved edit, and the call's
/// text still wins. The method stays read: the panel's compile counter does not move.
#[test]
fn dsp_audition_renders_the_open_document() {
    let (mut world, root) = project_world();
    let def = wired_graph();
    let text = def.to_ron().expect("to_ron");
    let file = root.join("config/audio_graph.ron");
    std::fs::write(&file, &text).expect("graph file");
    let req = json!({ "frames": 9_600, "probe": "sine_440", "bus": "Amb", "taps": ["Master", "Amb"] });

    // No document open: the project file.
    let from_file = ok(&mut world, req.clone());
    assert_eq!(from_file["graph"]["source"], "file");

    // The same file open in the panel: the document, the same samples.
    panel(&mut world, "editor.dsp_open", json!({}));
    let from_doc = ok(&mut world, req.clone());
    assert_eq!(from_doc["graph"]["source"], "document");
    assert_eq!(from_doc["graph"]["modulators"], 2);
    assert_eq!(from_doc["graph"]["modulations"], 2);
    assert_eq!(from_doc["hash"], from_file["hash"]);
    assert_eq!(from_doc["taps"], from_file["taps"]);

    // An unsaved edit: the audition renders the document as edited, not the file.
    panel(
        &mut world,
        "editor.dsp_edit",
        json!({ "ops": [{ "op": "set_amount", "index": 0, "amount": 1000.0 }] }),
    );
    let compiles = world.resource::<regia_editor::dsp::DspGraphPanel>().compiles();
    let edited = ok(&mut world, req.clone());
    assert_eq!(edited["graph"]["source"], "document");
    assert_ne!(edited["hash"], from_doc["hash"], "the edit changes the render");
    let mut edited_def = def.clone();
    edited_def.modulations[0].amount = 1000.0;
    let mut with_text = req.clone();
    with_text["graph"] = json!(edited_def.to_ron().expect("to_ron"));
    let from_text = ok(&mut world, with_text);
    assert_eq!(from_text["graph"]["source"], "param");
    assert_eq!(
        edited["hash"], from_text["hash"],
        "the edited document renders as its text"
    );
    assert_eq!(
        std::fs::read_to_string(&file).expect("graph file"),
        text,
        "the file is not written"
    );

    // The call's text wins over the open document.
    let mut over = req;
    over["graph"] = json!(text);
    assert_eq!(ok(&mut world, over)["hash"], from_file["hash"]);
    assert_eq!(
        world.resource::<regia_editor::dsp::DspGraphPanel>().compiles(),
        compiles,
        "the audition does not count as a panel compile"
    );
}

/// Acceptance (the compile error path): an open document the panel's compile
/// refuses renders nothing and answers the compile's code, with every issue in `data.errors`.
/// A modulation loop through patch parameters is such an issue; the runtime itself would load it,
/// so the same graph as `graph` text is auditioned (ADR-10817 point 4).
#[test]
fn dsp_audition_honors_the_document_compile() {
    let (mut world, root) = project_world();
    panel(&mut world, "editor.dsp_new", json!({}));
    // rpm drives load, load drives rpm: a loop through patch parameters.
    let edited = panel(
        &mut world,
        "editor.dsp_edit",
        json!({ "ops": [
            { "op": "add_modulator", "name": "rpm_in", "kind": "patch_param",
              "fields": { "patch": "audio/rover", "parameter": "rpm" } },
            { "op": "add_modulator", "name": "load_in", "kind": "patch_param",
              "fields": { "patch": "audio/rover", "parameter": "load" } },
            { "op": "add_modulation", "target": { "kind": "patch_parameter", "patch": "audio/rover",
              "parameter": "load" }, "from": "rpm_in", "amount": 0.5 },
            { "op": "add_modulation", "target": { "kind": "patch_parameter", "patch": "audio/rover",
              "parameter": "rpm" }, "from": "load_in", "amount": 0.5 },
        ] }),
    );
    assert_eq!(edited["errors"][0]["code"], "dsp_graph_cycle", "{edited}");
    let compiles = world.resource::<regia_editor::dsp::DspGraphPanel>().compiles();
    let before = world.resource::<Audio>().dsp_state();

    let err = match call(&mut world, json!({ "frames": 800 })) {
        Err(e) => e,
        Ok(v) => panic!("a cyclic document rendered: {v}"),
    };
    let data = err.data.clone().unwrap_or(Value::Null);
    assert_eq!(data["code"], "dsp_graph_cycle", "{data}");
    let errors = data["errors"].as_array().cloned().unwrap_or_default();
    assert_eq!(errors.len(), 1, "{data}");
    assert_eq!(errors[0]["code"], "dsp_graph_cycle");
    assert_eq!(errors[0]["modulator"], "rpm_in");
    assert!(
        errors[0]["message"]
            .as_str()
            .is_some_and(|m| m.contains("load_in")),
        "the issue names the loop: {data}"
    );
    assert!(
        err.message.contains("config/audio_graph.ron"),
        "the message names the document: {}",
        err.message
    );

    // Nothing rendered, nothing written, nothing counted.
    let audio = world.resource::<Audio>();
    assert!(!audio.mixdown_active(), "no mixdown is left running");
    let after = audio.dsp_state();
    assert_eq!(after.loaded, before.loaded);
    assert_eq!(after.counters.evaluations, before.counters.evaluations);
    assert!(
        !root.join("config/audio_graph.ron").exists(),
        "nothing was written"
    );
    assert_eq!(
        world.resource::<regia_editor::dsp::DspGraphPanel>().compiles(),
        compiles
    );

    // The same graph as text loads as the runtime loads it: no editor compile.
    let text = world
        .resource::<regia_editor::dsp::DspGraphPanel>()
        .doc()
        .map(|d| d.def.to_ron().expect("to_ron"))
        .expect("an open document");
    let from_text = ok(&mut world, json!({ "frames": 800, "graph": text }));
    assert_eq!(from_text["graph"]["source"], "param");
    assert_eq!(from_text["graph"]["modulators"], 2);

    // Breaking the loop lets the document render.
    panel(
        &mut world,
        "editor.dsp_edit",
        json!({ "ops": [{ "op": "set_enabled", "index": 1, "enabled": false }] }),
    );
    let fixed = ok(&mut world, json!({ "frames": 800 }));
    assert_eq!(fixed["graph"]["source"], "document");
    assert_eq!(fixed["steps"], 1);
}
