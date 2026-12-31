// SPDX-License-Identifier: MPL-2.0
//! Agent protocol surface for simulation-driven sound emitters and event sound hooks
//! (`book/agents/sim-event-audio.md`, ADR-15931):
//!
//! - `audio.sim_events`: inspect the live `SimEventAudioBank`, `SimEventAudioState`, fire
//!   emitters, cooling-metal tick emitters, and startleable creatures.
//! - `audio.sim_events_set`: replace or toggle `SimEventAudioBank` from RON or reset counters.
//! - `audio.fire_probe`: pure offline probe of `FireSoundSpec` and deterministic crackle steps.
//! - `audio.cooling_probe`: pure offline probe of `CoolingTickSpec` exponential decay and ticks.
//! - `audio.trigger_sim_event`: write an `AirWakeEvent`, `StartleStimulus`, `BlastShock`, or
//!   `LimbBendEvent` into the live world for deterministic verification.

use regia_app::prelude::*;
use regia_audio::sim_sounds::{
    CoolingTickModel, CoolingTickSpec, FireSoundModel, FireSoundSpec, SimEventAudioBank, SimEventRecord,
    SimSoundError,
};
use regia_audio::{Audio, MUTE_DB};
use regia_core::math::Vec3;
use regia_framework::shock_shake::{BlastShock, ShockShake};
use regia_framework::sim_event_audio::{
    AirWakeEvent, CoolingTickEmitter, CreatureStartleState, FireSoundEmitter, LimbBendEvent,
    SimEventAudioState, StartleStimulus, StartleableCreature,
};
use regia_scene::Transform;
use serde_json::{Map, Value, json};

use crate::protocol::{self, RpcError};

/// Maximum fixed steps one offline probe call may simulate.
const MAX_PROBE_STEPS: u64 = 10_000;

fn require_audio(world: &World) -> Result<(), RpcError> {
    if world.get_resource::<Audio>().is_none() {
        return Err(RpcError::new(
            protocol::UNSUPPORTED,
            "F0013",
            "no audio in this app",
            "add regia_audio::AudioPlugin (regia::DefaultPlugins includes it)",
        ));
    }
    Ok(())
}

fn sim_err(code: &'static str, message: impl Into<String>, hint: &str) -> RpcError {
    RpcError::new(protocol::INVALID_PARAMS, code, message, hint)
}

fn bank_err(error: &SimSoundError) -> RpcError {
    sim_err(
        error.code(),
        error.to_string(),
        "see book/agents/sim-event-audio.md for valid ranges and fields",
    )
}

fn obj(params: &Value) -> Result<&Map<String, Value>, RpcError> {
    static EMPTY: std::sync::OnceLock<Map<String, Value>> = std::sync::OnceLock::new();
    match params {
        Value::Null => Ok(EMPTY.get_or_init(Map::new)),
        Value::Object(map) => Ok(map),
        _ => Err(sim_err(
            "sim_sound_bad_param",
            "params must be an object",
            "pass a JSON object",
        )),
    }
}

fn opt_f32(p: &Map<String, Value>, field: &str, range: (f32, f32)) -> Result<Option<f32>, RpcError> {
    let Some(value) = p.get(field) else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(None);
    }
    let v = value.as_f64().map(|v| v as f32).filter(|v| v.is_finite());
    match v {
        Some(v) if (range.0..=range.1).contains(&v) => Ok(Some(v)),
        _ => Err(sim_err(
            "sim_sound_bad_param",
            format!("`{field}` must be a finite number in {}..={}", range.0, range.1),
            "see book/agents/sim-event-audio.md for parameter ranges",
        )),
    }
}

fn opt_u64(p: &Map<String, Value>, field: &str, range: (u64, u64)) -> Result<Option<u64>, RpcError> {
    let Some(value) = p.get(field) else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(None);
    }
    match value.as_u64() {
        Some(v) if (range.0..=range.1).contains(&v) => Ok(Some(v)),
        _ => Err(sim_err(
            "sim_sound_bad_param",
            format!("`{field}` must be an integer in {}..={}", range.0, range.1),
            "see book/agents/sim-event-audio.md for parameter ranges",
        )),
    }
}

fn opt_str<'a>(p: &'a Map<String, Value>, field: &str) -> Result<Option<&'a str>, RpcError> {
    match p.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.as_str())),
        Some(_) => Err(sim_err(
            "sim_sound_bad_param",
            format!("`{field}` must be a string"),
            "see book/agents/sim-event-audio.md",
        )),
    }
}

fn opt_bool(p: &Map<String, Value>, field: &str) -> Result<Option<bool>, RpcError> {
    match p.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(_) => Err(sim_err(
            "sim_sound_bad_param",
            format!("`{field}` must be a boolean"),
            "see book/agents/sim-event-audio.md",
        )),
    }
}

fn opt_vec3(p: &Map<String, Value>, field: &str) -> Result<Option<Vec3>, RpcError> {
    let Some(value) = p.get(field) else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(None);
    }
    let bad = || {
        sim_err(
            "sim_sound_bad_param",
            format!("`{field}` must be a 3-element array of finite numbers"),
            "pass [x, y, z]",
        )
    };
    let arr = value.as_array().filter(|a| a.len() == 3).ok_or_else(bad)?;
    let mut out = [0.0f32; 3];
    for (slot, item) in out.iter_mut().zip(arr) {
        *slot = item.as_f64().filter(|n| n.is_finite()).ok_or_else(bad)? as f32;
    }
    Ok(Some(Vec3::from_array(out)))
}

fn record_json(rec: &SimEventRecord) -> Value {
    json!({
        "kind": rec.kind.as_str(),
        "step": rec.step,
        "source_id": rec.source_id,
        "cue": rec.cue,
        "position": rec.position,
        "volume_db": rec.volume_db,
        "pitch": rec.pitch,
        "seed": rec.seed,
        "started": rec.started,
        "detail": rec.detail,
    })
}

/// `audio.sim_events`: inspects the live bank, counters, recent deterministic event log, and
/// live fire emitters, cooling-metal emitters, and startleable creatures.
#[doc(hidden)]
pub fn sim_events(world: &mut World) -> Result<Value, RpcError> {
    require_audio(world)?;
    let bank = world
        .get_resource::<SimEventAudioBank>()
        .and_then(|b| serde_json::to_value(b).ok());

    let state_json = world.get_resource::<SimEventAudioState>().map(|state| {
        let s = state.stats();
        json!({
            "step": state.step(),
            "stats": {
                "steps": s.steps,
                "fire_crackles": s.fire_crackles,
                "cooling_ticks": s.cooling_ticks,
                "air_wake_cues": s.air_wake_cues,
                "startle_cues": s.startle_cues,
                "shock_cues": s.shock_cues,
                "limb_creak_cues": s.limb_creak_cues,
                "voices_started": s.voices_started,
                "dropped_by_budget": s.dropped_by_budget,
                "cooled_down": s.cooled_down,
            },
            "recent": state.recent().map(record_json).collect::<Vec<_>>(),
        })
    });

    let mut fire_q = world.query::<(Entity, &FireSoundEmitter, Option<&Transform>)>();
    let mut fires: Vec<(u64, Value)> = fire_q
        .iter(world)
        .map(|(entity, em, tf)| {
            let eval = world
                .get_resource::<SimEventAudioState>()
                .and_then(|st| st.fire_eval(entity));
            let crackles = world
                .get_resource::<SimEventAudioState>()
                .map_or(0, |st| st.fire_crackles(entity));
            let roar_playing = world
                .get_resource::<SimEventAudioState>()
                .is_some_and(|st| st.fire_roar_playing(entity));
            (
                entity.to_bits(),
                json!({
                    "entity": entity.to_bits(),
                    "enabled": em.enabled,
                    "fire_size_m": em.fire_size_m,
                    "airspeed_m_s": em.airspeed_m_s,
                    "position": tf.map(|t| t.translation.to_array()),
                    "roar_playing": roar_playing,
                    "crackles_fired": crackles,
                    "eval": eval.and_then(|e| serde_json::to_value(e).ok()),
                }),
            )
        })
        .collect();
    fires.sort_unstable_by_key(|(id, _)| *id);

    let mut cool_q = world.query::<(Entity, &CoolingTickEmitter, Option<&Transform>)>();
    let mut cooling: Vec<(u64, Value)> = cool_q
        .iter(world)
        .map(|(entity, em, tf)| {
            let eval = world
                .get_resource::<SimEventAudioState>()
                .and_then(|st| st.cooling_eval(entity));
            let ticks = world
                .get_resource::<SimEventAudioState>()
                .map_or(0, |st| st.cooling_ticks(entity));
            (
                entity.to_bits(),
                json!({
                    "entity": entity.to_bits(),
                    "enabled": em.enabled,
                    "temperature_c": em.temperature_c,
                    "auto_cool": em.auto_cool,
                    "position": tf.map(|t| t.translation.to_array()),
                    "ticks_fired": ticks,
                    "eval": eval.and_then(|e| serde_json::to_value(e).ok()),
                }),
            )
        })
        .collect();
    cooling.sort_unstable_by_key(|(id, _)| *id);

    let mut creature_q = world.query::<(Entity, &StartleableCreature, Option<&Transform>)>();
    let mut creatures: Vec<(u64, Value)> = creature_q
        .iter(world)
        .map(|(entity, c, tf)| {
            let state_val = match c.state {
                CreatureStartleState::Idle => json!({ "mode": "idle" }),
                CreatureStartleState::Fleeing {
                    direction,
                    speed_m_s,
                    climb_speed_m_s,
                    elapsed_s,
                    cause,
                    triggered_step,
                } => json!({
                    "mode": "fleeing",
                    "direction": direction.to_array(),
                    "speed_m_s": speed_m_s,
                    "climb_speed_m_s": climb_speed_m_s,
                    "elapsed_s": elapsed_s,
                    "cause": cause.as_str(),
                    "triggered_step": triggered_step,
                }),
            };
            (
                entity.to_bits(),
                json!({
                    "entity": entity.to_bits(),
                    "kind": c.kind,
                    "flee_cue": c.flee_cue,
                    "position": tf.map(|t| t.translation.to_array()),
                    "state": state_val,
                }),
            )
        })
        .collect();
    creatures.sort_unstable_by_key(|(id, _)| *id);

    Ok(json!({
        "bank": bank,
        "state": state_json,
        "fires": fires.into_iter().map(|(_, v)| v).collect::<Vec<_>>(),
        "cooling": cooling.into_iter().map(|(_, v)| v).collect::<Vec<_>>(),
        "creatures": creatures.into_iter().map(|(_, v)| v).collect::<Vec<_>>(),
    }))
}

/// `audio.sim_events_set { ron?, enabled?, reset_stats? }`: replaces or toggles
/// `SimEventAudioBank` and optionally resets counters.
#[doc(hidden)]
pub fn sim_events_set(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    require_audio(world)?;
    let p = obj(params)?;
    let parsed_bank = match opt_str(p, "ron")? {
        Some(text) => Some(SimEventAudioBank::from_ron(text).map_err(|e| bank_err(&e))?),
        None => None,
    };
    let enabled = opt_bool(p, "enabled")?;
    let reset_stats = opt_bool(p, "reset_stats")?.unwrap_or(false);

    if world.get_resource::<SimEventAudioBank>().is_none() && parsed_bank.is_none() {
        return Err(sim_err(
            "sim_sound_not_installed",
            "SimEventAudioBank is not installed in this app",
            "add regia_framework::sim_event_audio::SimEventAudioPlugin or pass `ron`",
        ));
    }

    let before = world
        .get_resource::<SimEventAudioBank>()
        .and_then(|b| serde_json::to_value(b).ok());

    if let Some(mut bank) = parsed_bank {
        if let Some(en) = enabled {
            bank.enabled = en;
        }
        world.insert_resource(bank);
    } else if let Some(en) = enabled
        && let Some(mut bank) = world.get_resource_mut::<SimEventAudioBank>()
    {
        bank.enabled = en;
    }

    if reset_stats && let Some(mut state) = world.get_resource_mut::<SimEventAudioState>() {
        state.reset_stats();
    }

    let after = world
        .get_resource::<SimEventAudioBank>()
        .and_then(|b| serde_json::to_value(b).ok());
    Ok(json!({ "before": before, "after": after }))
}

/// `audio.fire_probe { fire_size_m, airspeed_m_s?, steps?, dt_s?, seed? }`: stateless offline
/// probe of [`FireSoundSpec`] and deterministic crackle timing.
#[doc(hidden)]
pub fn fire_probe(params: &Value) -> Result<Value, RpcError> {
    let p = obj(params)?;
    let fire_size_m = opt_f32(p, "fire_size_m", (0.0, 1_000.0))?.ok_or_else(|| {
        sim_err(
            "sim_sound_bad_param",
            "`fire_size_m` is required (0..=1000)",
            "pass fire_size_m in metres",
        )
    })?;
    let airspeed_m_s = opt_f32(p, "airspeed_m_s", (0.0, 2_000.0))?.unwrap_or(0.0);
    let steps = opt_u64(p, "steps", (0, MAX_PROBE_STEPS))?.unwrap_or(0);
    let dt_s = f64::from(opt_f32(p, "dt_s", (1.0e-4, 1.0))?.unwrap_or(1.0 / 60.0));
    let seed = opt_u64(p, "seed", (0, u64::MAX))?.unwrap_or(1);

    let spec = FireSoundSpec::default();
    spec.validate().map_err(|e| bank_err(&e))?;
    let eval = spec.evaluate(fire_size_m, airspeed_m_s);

    let mut crackle_steps = Vec::new();
    let mut crackles_fired = 0u64;
    if steps > 0 {
        let mut model = FireSoundModel::new(spec, seed);
        for _ in 0..steps {
            let out = model.step_events(dt_s, fire_size_m, airspeed_m_s);
            for c in out.crackles {
                if crackle_steps.len() < 128 {
                    crackle_steps.push(c.step);
                }
            }
        }
        crackles_fired = model.crackles_fired();
    }

    Ok(json!({
        "active": eval.active,
        "fire_size_m": eval.fire_size_m,
        "airspeed_m_s": eval.airspeed_m_s,
        "roar_db": eval.roar_db,
        "roar_pitch": eval.roar_pitch,
        "crackle_hz": eval.crackle_hz,
        "steps": steps,
        "crackles_fired": crackles_fired,
        "crackle_steps": crackle_steps,
    }))
}

/// `audio.cooling_probe { initial_temp_c, steps?, dt_s?, seed?, ambient_temp_c?, stop_temp_c?,
/// reference_temp_c?, time_constant_s? }`: stateless offline probe of [`CoolingTickSpec`].
#[doc(hidden)]
pub fn cooling_probe(params: &Value) -> Result<Value, RpcError> {
    let p = obj(params)?;
    let initial_temp_c = opt_f32(p, "initial_temp_c", (-273.15, 10_000.0))?.ok_or_else(|| {
        sim_err(
            "sim_sound_bad_param",
            "`initial_temp_c` is required (-273.15..=10000)",
            "pass initial_temp_c in degrees Celsius",
        )
    })?;
    let steps = opt_u64(p, "steps", (1, MAX_PROBE_STEPS))?.unwrap_or(60);
    let dt_s = f64::from(opt_f32(p, "dt_s", (1.0e-4, 1.0))?.unwrap_or(1.0 / 60.0));
    let seed = opt_u64(p, "seed", (0, u64::MAX))?.unwrap_or(1);

    let mut spec = CoolingTickSpec::default();
    if let Some(v) = opt_f32(p, "ambient_temp_c", (-273.15, 2_000.0))? {
        spec.ambient_temp_c = v;
    }
    if let Some(v) = opt_f32(p, "stop_temp_c", (-273.15, 5_000.0))? {
        spec.stop_temp_c = v;
    }
    if let Some(v) = opt_f32(p, "reference_temp_c", (-273.15, 10_000.0))? {
        spec.reference_temp_c = v;
    }
    if let Some(v) = opt_f32(p, "time_constant_s", (0.05, 86_400.0))? {
        spec.time_constant_s = v;
    }
    spec.validate().map_err(|e| bank_err(&e))?;

    let initial_eval = spec.evaluate(initial_temp_c);
    let mut model = CoolingTickModel::new(spec, initial_temp_c, seed);
    let mut tick_steps = Vec::new();
    for _ in 0..steps {
        let out = model.step_events(dt_s);
        for t in out.ticks {
            if tick_steps.len() < 128 {
                tick_steps.push(t.step);
            }
        }
    }
    let final_eval = model.eval();

    Ok(json!({
        "initial_temp_c": initial_temp_c,
        "final_temp_c": final_eval.temperature_c,
        "active": final_eval.active,
        "initial_rate_hz": initial_eval.tick_rate_hz,
        "final_rate_hz": final_eval.tick_rate_hz,
        "initial_pitch": initial_eval.pitch,
        "final_pitch": final_eval.pitch,
        "steps": steps,
        "ticks_fired": model.ticks_fired(),
        "tick_steps": tick_steps,
    }))
}

/// `audio.trigger_sim_event { kind, position?, velocity?, speed_m_s?, gust_m_s?, loudness_db?,
/// bend_rad?, bend_rate_rad_s?, stress_ratio?, radius_m?, bone?, source_id?, energy? }`: writes
/// one simulation sound event into the live world.
#[doc(hidden)]
pub fn trigger_sim_event(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    require_audio(world)?;
    let p = obj(params)?;
    let kind = opt_str(p, "kind")?.ok_or_else(|| {
        sim_err(
            "sim_sound_bad_param",
            "`kind` is required (`air_wake`, `startle`, `shock_shake`, or `limb_creak`)",
            "pass kind",
        )
    })?;
    if world.get_resource::<SimEventAudioState>().is_none() {
        return Err(sim_err(
            "sim_sound_not_installed",
            "SimEventAudioPlugin is not installed in this app",
            "add regia_framework::sim_event_audio::SimEventAudioPlugin",
        ));
    }
    let position = opt_vec3(p, "position")?.unwrap_or(Vec3::ZERO);
    let source_id = opt_u64(p, "source_id", (0, u64::MAX))?.unwrap_or(1);

    match kind {
        "air_wake" => {
            let speed_m_s = opt_f32(p, "speed_m_s", (0.0, 5_000.0))?.unwrap_or(80.0);
            let gust_m_s = opt_f32(p, "gust_m_s", (0.0, 500.0))?.unwrap_or(12.0);
            world.write_message(AirWakeEvent {
                source_id,
                position,
                speed_m_s,
                gust_m_s,
            });
            Ok(json!({ "queued": "air_wake", "source_id": source_id }))
        }
        "startle" => {
            let velocity = opt_vec3(p, "velocity")?.unwrap_or(Vec3::ZERO);
            let loudness_db = opt_f32(p, "loudness_db", (MUTE_DB, 60.0))?.unwrap_or(12.0);
            world.write_message(StartleStimulus {
                source_id,
                position,
                velocity,
                loudness_db,
                max_range_m: None,
            });
            Ok(json!({ "queued": "startle", "source_id": source_id }))
        }
        "shock_shake" => {
            let energy = opt_f32(p, "energy", (0.01, 1_000.0))?.unwrap_or(ShockShake::default().energy);
            let shock = ShockShake {
                energy,
                ..ShockShake::default()
            };
            world.write_message(BlastShock { position, shock });
            Ok(json!({ "queued": "shock_shake", "position": position.to_array() }))
        }
        "limb_creak" => {
            let bone = opt_u64(p, "bone", (0, u64::from(u16::MAX)))?.unwrap_or(0) as u16;
            let bend_rad = opt_f32(p, "bend_rad", (0.0, 3.2))?.unwrap_or(0.35);
            let bend_rate_rad_s = opt_f32(p, "bend_rate_rad_s", (0.0, 100.0))?.unwrap_or(0.5);
            let stress_ratio = opt_f32(p, "stress_ratio", (0.0, 10.0))?.unwrap_or(0.5);
            let radius_m = opt_f32(p, "radius_m", (0.002, 2.0))?.unwrap_or(0.08);
            world.write_message(LimbBendEvent {
                source_id,
                bone,
                position,
                bend_rad,
                bend_rate_rad_s,
                stress_ratio,
                radius_m,
            });
            Ok(json!({ "queued": "limb_creak", "source_id": source_id, "bone": bone }))
        }
        other => Err(sim_err(
            "sim_sound_unknown_kind",
            format!("unknown simulation sound event kind `{other}`"),
            "use `air_wake`, `startle`, `shock_shake`, or `limb_creak`",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_audio::{AudioPlugin, AudioSettings};
    use regia_framework::sim_event_audio::SimEventAudioPlugin;

    #[test]
    fn fire_and_cooling_probes_are_deterministic_and_validate_inputs() {
        let f1 = fire_probe(&json!({ "fire_size_m": 2.0, "airspeed_m_s": 50.0, "steps": 120, "seed": 7 }))
            .expect("fire probe");
        let f2 = fire_probe(&json!({ "fire_size_m": 2.0, "airspeed_m_s": 50.0, "steps": 120, "seed": 7 }))
            .expect("fire probe 2");
        assert_eq!(f1, f2);
        assert_eq!(f1["active"], true);
        assert!(f1["crackles_fired"].as_u64().unwrap_or(0) > 0);

        let c1 = cooling_probe(&json!({
            "initial_temp_c": 500.0,
            "steps": 1200,
            "time_constant_s": 5.0,
            "seed": 9
        }))
        .expect("cooling probe");
        let c2 = cooling_probe(&json!({
            "initial_temp_c": 500.0,
            "steps": 1200,
            "time_constant_s": 5.0,
            "seed": 9
        }))
        .expect("cooling probe 2");
        assert_eq!(c1, c2);
        assert_eq!(c1["active"], false, "cooled below stop_temp_c");
        assert!(c1["initial_rate_hz"].as_f64().unwrap_or(0.0) > c1["final_rate_hz"].as_f64().unwrap_or(1.0));
        assert!(c1["initial_pitch"].as_f64().unwrap_or(0.0) > c1["final_pitch"].as_f64().unwrap_or(2.0));

        let err = fire_probe(&json!({})).expect_err("missing size");
        assert_eq!(err.code, protocol::INVALID_PARAMS);
        assert_eq!(
            err.data
                .as_ref()
                .and_then(|d| d.get("code"))
                .and_then(Value::as_str),
            Some("sim_sound_bad_param")
        );
    }

    #[test]
    fn live_sim_events_inspect_set_and_trigger() {
        let mut app = App::new();
        app.insert_resource(TimeUpdateStrategy::ManualDuration(
            std::time::Duration::from_secs_f64(1.0 / 60.0),
        ));
        app.insert_resource(FixedTime::default());
        app.insert_resource(AudioSettings {
            headless: true,
            ..AudioSettings::default()
        });
        app.add_plugins((MinimalPlugins, AudioPlugin, SimEventAudioPlugin));

        let triggered = trigger_sim_event(
            app.world_mut(),
            &json!({ "kind": "limb_creak", "bend_rad": 0.4, "bend_rate_rad_s": 0.5 }),
        )
        .expect("trigger");
        assert_eq!(triggered["queued"], "limb_creak");
        app.update();

        let state = sim_events(app.world_mut()).expect("inspect");
        assert_eq!(state["state"]["stats"]["limb_creak_cues"], 1);

        let updated =
            sim_events_set(app.world_mut(), &json!({ "enabled": false, "reset_stats": true })).expect("set");
        assert_eq!(updated["after"]["enabled"], false);
        let after = sim_events(app.world_mut()).expect("after");
        assert_eq!(after["state"]["stats"]["limb_creak_cues"], 0);

        let bad_kind = trigger_sim_event(app.world_mut(), &json!({ "kind": "bogus" })).expect_err("bad kind");
        assert_eq!(bad_kind.code, protocol::INVALID_PARAMS);
        assert_eq!(
            bad_kind
                .data
                .as_ref()
                .and_then(|d| d.get("code"))
                .and_then(Value::as_str),
            Some("sim_sound_unknown_kind")
        );

        // Exercise all five methods through the RPC dispatcher end to end.
        let call = |world: &mut World, method: &str, params: Value| -> Result<Value, RpcError> {
            match crate::dispatch::call_local(world, method, params, None) {
                crate::dispatch::LocalReply::Done(res) => res,
                crate::dispatch::LocalReply::Pending(_) => panic!("unexpected deferred reply for {method}"),
            }
        };
        let r_set = call(
            app.world_mut(),
            "audio.sim_events_set",
            json!({ "enabled": true }),
        )
        .expect("rpc sim_events_set");
        assert_eq!(r_set["after"]["enabled"], true);
        let r_trig = call(
            app.world_mut(),
            "audio.trigger_sim_event",
            json!({ "kind": "air_wake", "speed_m_s": 90.0, "gust_m_s": 10.0 }),
        )
        .expect("rpc trigger_sim_event");
        assert_eq!(r_trig["queued"], "air_wake");
        app.update();
        let r_ev = call(app.world_mut(), "audio.sim_events", json!({})).expect("rpc sim_events");
        assert_eq!(r_ev["state"]["stats"]["air_wake_cues"], 1);
        let r_fire = call(
            app.world_mut(),
            "audio.fire_probe",
            json!({ "fire_size_m": 2.0, "airspeed_m_s": 25.0, "steps": 60, "seed": 7 }),
        )
        .expect("rpc fire_probe");
        assert_eq!(r_fire["active"], true);
        let r_cool = call(
            app.world_mut(),
            "audio.cooling_probe",
            json!({ "initial_temp_c": 450.0, "steps": 120, "time_constant_s": 10.0, "seed": 7 }),
        )
        .expect("rpc cooling_probe");
        assert!(r_cool["final_temp_c"].as_f64().unwrap_or(999.0) < 450.0);
    }
}
