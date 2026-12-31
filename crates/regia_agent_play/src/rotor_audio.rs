// SPDX-License-Identifier: MPL-2.0
//! Multirotor audio on the agent protocol (`book/agents/rotor-audio.md`, ADR-15930):
//! - `audio.rotor_audio`: live synthesized parameters, inputs, budget verdicts, and per-voice CPU cost.
//! - `audio.rotor_audio_probe`: offline settled parameter readout and optional rendered spectral/CPU probe.
//! - `audio.rotor_audio_set`: attach, configure, drive, or remove multirotor audio and adjust budget.

use regia_app::prelude::*;
use regia_audio::{
    DEFAULT_ROTOR_SAMPLE_RATE, MAX_ROTORS, RotorAudio, RotorAudioBudget, RotorAudioConfig, RotorAudioError,
    RotorAudioInputs, RotorAudioModel, RotorAudioRuntime, RotorDriveInput, RotorSynthCore, RotorSynthParams,
    RotorVoiceCpuStats, gain_to_db,
};
use regia_core::clock::Instant;
use serde_json::{Map, Value, json};

use crate::protocol::{self, RpcError};

fn obj(params: &Value) -> Result<&Map<String, Value>, RpcError> {
    static EMPTY: std::sync::OnceLock<Map<String, Value>> = std::sync::OnceLock::new();
    match params {
        Value::Null => Ok(EMPTY.get_or_init(Map::new)),
        Value::Object(map) => Ok(map),
        _ => Err(RpcError::invalid_params("params must be an object")),
    }
}

fn num(p: &Map<String, Value>, field: &str, (lo, hi): (f64, f64)) -> Result<Option<f64>, RpcError> {
    let Some(value) = p.get(field) else {
        return Ok(None);
    };
    let Some(v) = value.as_f64() else {
        return Err(RpcError::invalid_params(format!("`{field}` must be a number")));
    };
    if !v.is_finite() || v < lo || v > hi {
        return Err(RpcError::new(
            protocol::INVALID_PARAMS,
            "rotor_audio_bad_input",
            format!("`{field}` must be within {lo}..={hi}"),
            "see book/agents/rotor-audio.md for valid parameter ranges",
        ));
    }
    Ok(Some(v))
}

fn whole(p: &Map<String, Value>, field: &str, (lo, hi): (f64, f64)) -> Result<Option<usize>, RpcError> {
    let Some(v) = num(p, field, (lo, hi))? else {
        return Ok(None);
    };
    if v.fract() != 0.0 {
        return Err(RpcError::new(
            protocol::INVALID_PARAMS,
            "rotor_audio_bad_input",
            format!("`{field}` must be a whole number within {lo}..={hi}"),
            "pass an integer count",
        ));
    }
    Ok(Some(v as usize))
}

fn cfg_error(err: &RotorAudioError) -> RpcError {
    RpcError::new(
        protocol::INVALID_PARAMS,
        err.code(),
        err.to_string(),
        "see book/agents/rotor-audio.md for valid rotor audio configuration ranges",
    )
}

fn parse_config(
    p: &Map<String, Value>,
    base: Option<&RotorAudioConfig>,
) -> Result<RotorAudioConfig, RpcError> {
    let mut cfg = match p.get("preset") {
        None => base.cloned().unwrap_or_else(RotorAudioConfig::quadcopter),
        Some(value) => {
            let Some(name) = value.as_str() else {
                return Err(RpcError::invalid_params("`preset` must be a string"));
            };
            RotorAudioConfig::by_preset(name).ok_or_else(|| {
                RpcError::new(
                    protocol::INVALID_PARAMS,
                    "rotor_audio_unknown_preset",
                    format!("unknown rotor audio preset `{name}`"),
                    "use quadcopter, hexacopter, or boosted_drone",
                )
            })?
        }
    };
    if let Some(blades) = whole(p, "blades", (1.0, 12.0))? {
        cfg.blade.blades = blades as u8;
    }
    if let Some(poles) = whole(p, "pole_count", (2.0, 64.0))? {
        cfg.motor.pole_count = poles as u8;
    }
    if let Some(count) = whole(p, "rotor_count", (1.0, MAX_ROTORS as f64))? {
        cfg.rotor_count = count;
    }
    cfg.validate().map_err(|e| cfg_error(&e))?;
    Ok(cfg)
}

fn parse_rotors_array(value: &Value) -> Result<Vec<RotorDriveInput>, RpcError> {
    let Some(arr) = value.as_array() else {
        return Err(RpcError::invalid_params(
            "`rotors` must be an array of { rpm, load }",
        ));
    };
    if arr.is_empty() || arr.len() > MAX_ROTORS {
        return Err(RpcError::new(
            protocol::INVALID_PARAMS,
            "rotor_audio_bad_input",
            format!("`rotors` length {} must be in 1..={MAX_ROTORS}", arr.len()),
            "pass between 1 and 8 rotor drive objects",
        ));
    }
    let mut out = Vec::with_capacity(arr.len());
    for (i, item) in arr.iter().enumerate() {
        let Some(map) = item.as_object() else {
            return Err(RpcError::invalid_params(format!(
                "`rotors[{i}]` must be an object"
            )));
        };
        let rpm = num(map, "rpm", (0.0, 100_000.0))?.ok_or_else(|| {
            RpcError::new(
                protocol::INVALID_PARAMS,
                "rotor_audio_bad_input",
                format!("`rotors[{i}].rpm` is required"),
                "pass { rpm, load } for each rotor",
            )
        })? as f32;
        let load = num(map, "load", (0.0, 1.0))?.unwrap_or(0.5) as f32;
        out.push(RotorDriveInput { rpm, load });
    }
    Ok(out)
}

fn entity_of(world: &World, value: &Value) -> Result<Entity, RpcError> {
    let bits = value
        .as_u64()
        .ok_or_else(|| RpcError::invalid_params("`entity` must be an entity id (integer)"))?;
    let entity = Entity::try_from_bits(bits).ok_or_else(|| {
        RpcError::not_found(format!("no entity {bits}"), "use scene.list or audio.rotor_audio")
    })?;
    if world.get_entity(entity).is_err() {
        return Err(RpcError::not_found(
            format!("no entity {bits}"),
            "use scene.list or audio.rotor_audio",
        ));
    }
    Ok(entity)
}

fn params_json(p: &RotorSynthParams) -> Value {
    let n = p.active_rotors.min(MAX_ROTORS);
    let rotors: Vec<Value> = p.rotors[..n]
        .iter()
        .enumerate()
        .map(|(i, r)| {
            json!({
                "index": i,
                "rpm": r.rpm,
                "load": r.load,
                "shaft_hz": r.shaft_hz,
                "blade_pass_hz": r.blade_pass_hz,
                "electrical_hz": r.electrical_hz,
                "blade_amplitude": r.blade_amplitude,
                "blade_level_db": gain_to_db(r.blade_amplitude),
                "blade_brightness": r.blade_brightness,
                "blade_rolloff_exponent": r.blade_rolloff_exponent,
                "blade_cutoff_hz": r.blade_cutoff_hz,
                "motor_amplitude": r.motor_amplitude,
                "motor_level_db": gain_to_db(r.motor_amplitude),
                "motor_brightness": r.motor_brightness,
            })
        })
        .collect();
    json!({
        "active_rotors": n,
        "rpm_spread": p.rpm_spread,
        "beat_hz_min": p.beat_hz_min,
        "beat_hz_max": p.beat_hz_max,
        "total_level_db": p.total_level_db,
        "rotors": rotors,
        "jet_boost": {
            "boost": p.jet_boost.boost,
            "amplitude": p.jet_boost.amplitude,
            "level_db": gain_to_db(p.jet_boost.amplitude),
            "rumble_hz": p.jet_boost.rumble_hz,
            "hiss_hz": p.jet_boost.hiss_hz,
            "turbine_hz": p.jet_boost.turbine_hz,
            "turbine_amplitude": p.jet_boost.turbine_amplitude,
        },
        "air_wake": {
            "airspeed_mps": p.air_wake.airspeed_mps,
            "amplitude": p.air_wake.amplitude,
            "level_db": gain_to_db(p.air_wake.amplitude),
            "band_center_hz": p.air_wake.band_center_hz,
            "band_q": p.air_wake.band_q,
        },
    })
}

fn inputs_json(inputs: &RotorAudioInputs) -> Value {
    let rotors: Vec<Value> = inputs
        .active_rotors()
        .iter()
        .map(|r| json!({ "rpm": r.rpm, "load": r.load }))
        .collect();
    json!({
        "rotor_count": inputs.active_rotors().len(),
        "rotors": rotors,
        "jet_boost": inputs.jet_boost,
        "airspeed_mps": inputs.airspeed_mps,
    })
}

fn cpu_json(cpu: &RotorVoiceCpuStats) -> Value {
    json!({
        "blocks_rendered": cpu.blocks_rendered,
        "frames_rendered": cpu.frames_rendered,
        "sample_rate": cpu.sample_rate,
        "avg_ns_per_sample": cpu.avg_ns_per_sample,
        "avg_us_per_frame_16ms": cpu.avg_us_per_frame_16ms,
        "last_us_per_frame_16ms": cpu.last_us_per_frame_16ms,
        "peak_us_per_frame_16ms": cpu.peak_us_per_frame_16ms,
        "cpu_load_percent": cpu.cpu_load_percent,
    })
}

fn budget_json(budget: &RotorAudioBudget) -> Value {
    json!({
        "max_voices": budget.max_voices,
        "max_distance": budget.max_distance,
    })
}

/// `audio.rotor_audio`: every multirotor entity's synthesized parameters, inputs, budget status,
/// and per-voice CPU cost telemetry.
#[doc(hidden)]
pub fn state(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let p = obj(params)?;
    let filter_entity = match p.get("entity") {
        None => None,
        Some(v) => Some(entity_of(world, v)?),
    };
    let budget = world.get_resource::<RotorAudioBudget>().copied();
    let Some(runtime) = world.get_resource::<RotorAudioRuntime>() else {
        return Ok(json!({
            "plugin": false,
            "budget": budget.map(|b| budget_json(&b)),
            "counts": { "active": 0, "silent": 0 },
            "digest": format!("{:016x}", 0u64),
            "drones": [],
            "rejected": [],
        }));
    };
    let drones: Vec<Value> = runtime
        .drones
        .iter()
        .filter(|(entity, _)| filter_entity.is_none_or(|wanted| **entity == wanted))
        .map(|(entity, state)| {
            let cpu = state.cpu_stats();
            json!({
                "entity": entity.to_bits(),
                "name": state.model.config().name,
                "active": state.active,
                "distance": if state.distance.is_finite() { json!(state.distance) } else { Value::Null },
                "voice_live": state.voice.is_some(),
                "steps": state.model.steps(),
                "voices_started": state.voices_started,
                "voices_stopped": state.voices_stopped,
                "problem": state.problem,
                "digest": format!("{:016x}", state.model.parameter_digest()),
                "inputs": inputs_json(&state.inputs),
                "params": params_json(state.model.params()),
                "cpu": cpu_json(&cpu),
            })
        })
        .collect();
    let rejected: Vec<Value> = runtime
        .rejected
        .iter()
        .filter(|(entity, _)| filter_entity.is_none_or(|wanted| **entity == wanted))
        .map(|(entity, error)| json!({ "entity": entity.to_bits(), "error": error }))
        .collect();
    let (active, silent) = runtime.counts();
    Ok(json!({
        "plugin": true,
        "budget": budget.map(|b| budget_json(&b)),
        "counts": { "active": active, "silent": silent },
        "digest": format!("{:016x}", runtime.digest()),
        "drones": drones,
        "rejected": rejected,
    }))
}

/// `audio.rotor_audio_set`: attach, configure, drive, or remove multirotor audio and adjust budget.
#[doc(hidden)]
pub fn set(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let p = obj(params)?;
    if world.get_resource::<RotorAudioRuntime>().is_none() {
        return Err(RpcError::new(
            protocol::UNSUPPORTED,
            "rotor_audio_no_plugin",
            "multirotor audio is not running in this app",
            "add regia_audio::RotorAudioPlugin",
        ));
    }

    // Validate budget before mutating world.
    let mut next_budget = None;
    if let Some(budget) = p.get("budget") {
        let Some(b) = budget.as_object() else {
            return Err(RpcError::invalid_params("`budget` must be an object"));
        };
        let mut next = world
            .get_resource::<RotorAudioBudget>()
            .copied()
            .unwrap_or_default();
        if let Some(v) = whole(b, "max_voices", (0.0, 64.0))? {
            next.max_voices = v;
        }
        if let Some(v) = num(b, "max_distance", (0.0, 100_000.0))? {
            next.max_distance = v as f32;
        }
        next_budget = Some(next);
    }

    enum PendingEntity {
        Remove,
        Update {
            config: Option<Box<RotorAudioConfig>>,
            inputs: Option<RotorAudioInputs>,
        },
    }

    let mut pending: Option<(Entity, PendingEntity)> = None;
    if let Some(entity_val) = p.get("entity") {
        let remove = match p.get("remove") {
            None => None,
            Some(v) => Some(
                v.as_bool()
                    .ok_or_else(|| RpcError::invalid_params("`remove` must be a boolean"))?,
            ),
        };
        let entity = entity_of(world, entity_val)?;
        if remove.unwrap_or(false) {
            pending = Some((entity, PendingEntity::Remove));
        } else {
            let existing_cfg = world.get::<RotorAudio>(entity).map(|r| &r.config);
            let wants_cfg = existing_cfg.is_none()
                || p.contains_key("preset")
                || p.contains_key("blades")
                || p.contains_key("pole_count")
                || p.contains_key("rotor_count");
            let config = if wants_cfg {
                Some(Box::new(parse_config(p, existing_cfg)?))
            } else {
                None
            };

            let wants_inputs =
                p.contains_key("rotors") || p.contains_key("jet_boost") || p.contains_key("airspeed_mps");
            let inputs = if wants_inputs {
                let mut cur = world.get::<RotorAudioInputs>(entity).copied().unwrap_or_default();
                if let Some(rotors_val) = p.get("rotors") {
                    let parsed = parse_rotors_array(rotors_val)?;
                    cur = RotorAudioInputs::from_slice(&parsed, cur.jet_boost, cur.airspeed_mps);
                }
                if let Some(boost) = num(p, "jet_boost", (0.0, 1.0))? {
                    cur.jet_boost = boost as f32;
                }
                if let Some(speed) = num(p, "airspeed_mps", (0.0, 2_000.0))? {
                    cur.airspeed_mps = speed as f32;
                }
                Some(cur)
            } else {
                None
            };

            pending = Some((entity, PendingEntity::Update { config, inputs }));
        }
    } else if p.contains_key("preset")
        || p.contains_key("blades")
        || p.contains_key("pole_count")
        || p.contains_key("rotor_count")
        || p.contains_key("rotors")
        || p.contains_key("jet_boost")
        || p.contains_key("airspeed_mps")
        || p.contains_key("remove")
    {
        return Err(RpcError::invalid_params(
            "pass `entity` with configuration, drive inputs, or `remove`",
        ));
    }

    let mut changed = Vec::new();
    if next_budget.is_some() {
        changed.push("budget");
    }
    let mut entity_bits = None;
    if let Some((entity, ref change)) = pending {
        entity_bits = Some(entity.to_bits());
        match change {
            PendingEntity::Remove => changed.push("removed"),
            PendingEntity::Update { config, inputs } => {
                if config.is_some() {
                    changed.push("config");
                }
                if inputs.is_some() {
                    changed.push("inputs");
                }
            }
        }
    }
    if changed.is_empty() {
        return Err(RpcError::invalid_params(
            "pass `entity` (with preset/config/inputs/remove) or `budget`",
        ));
    }

    if let Some(next) = next_budget {
        world.insert_resource(next);
    }
    if let Some((entity, change)) = pending {
        match change {
            PendingEntity::Remove => {
                world.entity_mut(entity).remove::<RotorAudio>();
            }
            PendingEntity::Update { config, inputs } => {
                if let Some(config) = config {
                    world.entity_mut(entity).insert(RotorAudio { config: *config });
                }
                if let Some(inputs) = inputs {
                    world.entity_mut(entity).insert(inputs);
                }
            }
        }
    }

    let budget = world
        .get_resource::<RotorAudioBudget>()
        .copied()
        .unwrap_or_default();
    Ok(json!({ "entity": entity_bits, "changed": changed, "budget": budget_json(&budget) }))
}

/// Offline spectral centroid (Hz) over `20..12_000` Hz using a Hann window and Goertzel/DFT bins.
fn offline_centroid(samples: &[f32], sample_rate: u32) -> f32 {
    let n = samples.len().min(4_096);
    if n < 64 {
        return 0.0;
    }
    let slice = &samples[samples.len() - n..];
    let bin_hz = sample_rate as f32 / n as f32;
    let lo = ((20.0 / bin_hz).ceil() as usize).max(1);
    let hi = ((12_000.0 / bin_hz).floor() as usize).min(n / 2);
    // Stride to ~256 bins so offline probes stay lightweight and fast.
    let stride = ((hi - lo) / 256).max(1);
    let (mut weighted, mut total) = (0.0f64, 0.0f64);
    let mut k = lo;
    while k <= hi {
        let w = std::f64::consts::TAU * k as f64 / n as f64;
        let coeff = 2.0 * w.cos();
        let (mut s1, mut s2) = (0.0f64, 0.0f64);
        for (i, &x) in slice.iter().enumerate() {
            let win = 0.5 * (1.0 - (std::f64::consts::TAU * i as f64 / n as f64).cos());
            let s0 = f64::from(x) * win + coeff * s1 - s2;
            s2 = s1;
            s1 = s0;
        }
        let mag = (s1 * s1 + s2 * s2 - coeff * s1 * s2).max(0.0).sqrt();
        weighted += mag * k as f64 * f64::from(bin_hz);
        total += mag;
        k += stride;
    }
    if total <= 1e-12 {
        0.0
    } else {
        (weighted / total) as f32
    }
}

/// `audio.rotor_audio_probe`: offline settled parameter synthesis (and optional short PCM render
/// with spectral centroid and per-voice CPU cost). Needs no world or audio device.
#[doc(hidden)]
pub fn probe(params: &Value) -> Result<Value, RpcError> {
    let p = obj(params)?;
    let mut cfg = parse_config(p, None)?;
    let jet_boost = num(p, "jet_boost", (0.0, 1.0))?.unwrap_or(0.0) as f32;
    let airspeed_mps = num(p, "airspeed_mps", (0.0, 2_000.0))?.unwrap_or(0.0) as f32;
    let render_ms = num(p, "render_ms", (0.0, 500.0))?.unwrap_or(0.0) as f32;

    let inputs = if let Some(rotors_val) = p.get("rotors") {
        let parsed = parse_rotors_array(rotors_val)?;
        if !p.contains_key("rotor_count") {
            cfg.rotor_count = parsed.len();
            cfg.validate().map_err(|e| cfg_error(&e))?;
        }
        RotorAudioInputs::from_slice(&parsed, jet_boost, airspeed_mps)
    } else {
        let rpm = num(p, "rpm", (0.0, 100_000.0))?.unwrap_or(6_000.0) as f32;
        let load = num(p, "load", (0.0, 1.0))?.unwrap_or(0.7) as f32;
        RotorAudioInputs::uniform(cfg.rotor_count, rpm, load, jet_boost, airspeed_mps)
    };

    let mut model = RotorAudioModel::new(cfg.clone()).map_err(|e| cfg_error(&e))?;
    model.settle(&inputs);

    let render = if render_ms > 0.0 {
        let rate = DEFAULT_ROTOR_SAMPLE_RATE;
        let frames = ((f64::from(render_ms) / 1_000.0) * f64::from(rate)).round() as usize;
        let frames = frames.max(64);
        let mut core = RotorSynthCore::new(&cfg, rate);
        core.snap_to(model.params());
        let mut pcm = vec![0.0f32; frames];
        let start = Instant::now();
        core.render_mono(model.params(), 1.0, &mut pcm);
        let elapsed_ns = start.elapsed().as_nanos().min(u128::from(u64::MAX)) as u64;
        let rms =
            (pcm.iter().map(|&s| f64::from(s) * f64::from(s)).sum::<f64>() / frames as f64).sqrt() as f32;
        let peak = pcm.iter().map(|s| s.abs()).fold(0.0f32, f32::max);
        let avg_ns_per_sample = (elapsed_ns as f64 / frames as f64) as f32;
        let frames_per_16ms = f64::from(rate) / 60.0;
        let avg_us_per_frame_16ms = (f64::from(avg_ns_per_sample) * frames_per_16ms / 1_000.0) as f32;
        let cpu = RotorVoiceCpuStats {
            blocks_rendered: 1,
            frames_rendered: frames as u64,
            sample_rate: rate,
            avg_ns_per_sample,
            avg_us_per_frame_16ms,
            last_us_per_frame_16ms: avg_us_per_frame_16ms,
            peak_us_per_frame_16ms: avg_us_per_frame_16ms,
            cpu_load_percent: (f64::from(avg_ns_per_sample) * f64::from(rate) / 1_000_000_000.0 * 100.0)
                as f32,
        };
        json!({
            "frames": frames,
            "sample_rate": rate,
            "rms_db": gain_to_db(rms),
            "peak_db": gain_to_db(peak),
            "spectral_centroid_hz": offline_centroid(&pcm, rate),
            "cpu": cpu_json(&cpu),
        })
    } else {
        Value::Null
    };

    Ok(json!({
        "name": cfg.name,
        "config": {
            "rotor_count": cfg.rotor_count,
            "blades": cfg.blade.blades,
            "pole_count": cfg.motor.pole_count,
            "ref_rpm": cfg.blade.ref_rpm,
        },
        "params": params_json(model.params()),
        "render": render,
        "digest": format!("{:016x}", model.parameter_digest()),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn code(err: &RpcError) -> String {
        err.data
            .as_ref()
            .and_then(|d| d.get("code"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    }

    #[test]
    fn probe_reports_blade_pass_electrical_beating_and_optional_render() {
        let out = probe(&json!({
            "preset": "quadcopter",
            "blades": 3,
            "pole_count": 14,
            "rotors": [
                { "rpm": 6000, "load": 0.8 },
                { "rpm": 6060, "load": 0.8 },
                { "rpm": 5970, "load": 0.8 },
                { "rpm": 6030, "load": 0.8 }
            ],
            "jet_boost": 0.5,
            "airspeed_mps": 90.0,
            "render_ms": 50
        }))
        .expect("probe");
        let r0 = &out["params"]["rotors"][0];
        assert!((r0["blade_pass_hz"].as_f64().expect("bpf") - 300.0).abs() < 1e-3);
        assert!((r0["electrical_hz"].as_f64().expect("elec") - 700.0).abs() < 1e-3);
        assert!(out["params"]["beat_hz_max"].as_f64().expect("beat") > 0.0);
        assert!(out["params"]["jet_boost"]["amplitude"].as_f64().expect("jet") > 0.0);
        assert!(out["params"]["air_wake"]["amplitude"].as_f64().expect("wake") > 0.0);
        assert!(out["render"]["frames"].as_u64().expect("frames") >= 2400);
        assert!(
            out["render"]["cpu"]["avg_us_per_frame_16ms"]
                .as_f64()
                .expect("cpu")
                >= 0.0
        );
    }

    #[test]
    fn probe_rejects_bad_preset_poles_and_rotor_array() {
        let err = probe(&json!({ "preset": "blimp" })).expect_err("unknown preset");
        assert_eq!(code(&err), "rotor_audio_unknown_preset");
        let err = probe(&json!({ "pole_count": 13 })).expect_err("odd poles");
        assert_eq!(code(&err), "rotor_audio_bad_config");
        let err = probe(&json!({ "rotors": [] })).expect_err("empty rotors");
        assert_eq!(code(&err), "rotor_audio_bad_input");
    }

    #[test]
    fn state_and_set_handle_missing_plugin_budget_and_entity_updates() {
        let mut world = World::new();
        let s = state(&mut world, &json!({})).expect("state");
        assert_eq!(s["plugin"], json!(false));
        let err = set(&mut world, &json!({ "budget": { "max_voices": 4 } })).expect_err("no plugin");
        assert_eq!(code(&err), "rotor_audio_no_plugin");

        world.init_resource::<RotorAudioRuntime>();
        let entity = world.spawn_empty().id();
        let out = set(
            &mut world,
            &json!({
                "entity": entity.to_bits(),
                "preset": "boosted_drone",
                "rotors": [
                    { "rpm": 7000, "load": 0.6 },
                    { "rpm": 7050, "load": 0.6 },
                    { "rpm": 6980, "load": 0.6 },
                    { "rpm": 7020, "load": 0.6 }
                ],
                "jet_boost": 0.4,
                "airspeed_mps": 65.0,
                "budget": { "max_voices": 4, "max_distance": 350.0 }
            }),
        )
        .expect("set");
        assert_eq!(out["budget"]["max_voices"], json!(4));
        assert!(world.get::<RotorAudio>(entity).is_some());
        let inputs = world.get::<RotorAudioInputs>(entity).expect("inputs");
        assert_eq!(inputs.rotor_count, 4);
        assert!((inputs.airspeed_mps - 65.0).abs() < 1e-4);

        let removed =
            set(&mut world, &json!({ "entity": entity.to_bits(), "remove": true })).expect("remove");
        assert_eq!(removed["changed"], json!(["removed"]));
        assert!(world.get::<RotorAudio>(entity).is_none());
    }
}
