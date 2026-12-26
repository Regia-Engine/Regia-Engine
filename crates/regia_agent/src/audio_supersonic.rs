// SPDX-License-Identifier: MPL-2.0
//! Agent methods for supersonic Doppler, retarded-time propagation, Mach-cone state and sonic
//! booms (`docs/specs/16-audio.md` § 3h, `book/agents/audio-supersonic.md`, ADR-15929):
//! - `audio.supersonic_state`: live cone state, active forward/time-reversed retarded branches,
//!   boom arrival predictions and recent `SonicBoomEvent` history.
//! - `audio.arrival_time`: query exact arrival time and cone state for a tracked entity or an
//!   analytic hypothetical source (`position`, `velocity`, `body_length_m`, `emission_time_secs`).
//! - `audio.set_supersonic`: attach, configure or remove `AudioSupersonic` on an entity.

use regia_app::prelude::*;
use regia_audio::{
    AnalyticArrivalInput, AtmosphereConditions, Audio, AudioSupersonic, ListenerFrame, RetardedArrival,
    SonicBoomEvent, SupersonicQuery,
};
use regia_core::math::Vec3;
use regia_scene::{GlobalTransform, Transform};
use serde_json::{Map, Value, json};

use crate::protocol::{self, RpcError};

fn require_audio(world: &World) -> Result<&Audio, RpcError> {
    world.get_resource::<Audio>().ok_or_else(|| {
        RpcError::new(
            protocol::UNSUPPORTED,
            "F0013",
            "no audio in this app",
            "add regia_audio::AudioPlugin (regia::DefaultPlugins includes it)",
        )
    })
}

fn v3(v: Vec3) -> Value {
    json!([v.x, v.y, v.z])
}

fn parse_vec3(params: &Map<String, Value>, field: &str) -> Result<Option<Vec3>, RpcError> {
    let Some(value) = params.get(field) else {
        return Ok(None);
    };
    let items = value
        .as_array()
        .filter(|a| a.len() == 3)
        .ok_or_else(|| RpcError::invalid_params(format!("`{field}` must be [x, y, z]")))?;
    let mut out = [0.0f32; 3];
    for (slot, item) in out.iter_mut().zip(items) {
        let n = item
            .as_f64()
            .ok_or_else(|| RpcError::invalid_params(format!("`{field}` must be three finite numbers")))?
            as f32;
        if !n.is_finite() {
            return Err(RpcError::invalid_params(format!(
                "`{field}` must be three finite numbers within f32 range"
            )));
        }
        *slot = n;
    }
    Ok(Some(Vec3::from_array(out)))
}

fn parse_f32_range(
    params: &Map<String, Value>,
    field: &str,
    range: (f32, f32),
) -> Result<Option<f32>, RpcError> {
    let Some(value) = params.get(field) else {
        return Ok(None);
    };
    let n = value
        .as_f64()
        .ok_or_else(|| RpcError::invalid_params(format!("`{field}` must be a number")))? as f32;
    if !n.is_finite() || n < range.0 || n > range.1 {
        return Err(RpcError::invalid_params(format!(
            "`{field}` must be within {}..={}",
            range.0, range.1
        )));
    }
    Ok(Some(n))
}

fn parse_bool(params: &Map<String, Value>, field: &str) -> Result<Option<bool>, RpcError> {
    match params.get(field) {
        None => Ok(None),
        Some(v) => v
            .as_bool()
            .map(Some)
            .ok_or_else(|| RpcError::invalid_params(format!("`{field}` must be true or false"))),
    }
}

fn arrival_json(a: &RetardedArrival) -> Value {
    json!({
        "emission_time_secs": a.emission_time_secs,
        "delay_secs": a.delay_secs,
        "delay_ms": a.delay_secs * 1000.0,
        "emission_position": v3(a.emission_position),
        "distance_m": a.distance_m,
        "doppler_ratio": a.doppler_ratio,
        "playback_rate": a.playback_rate,
        "time_reversed": a.time_reversed,
        "gain": a.gain,
        "pan": a.pan,
        "air_cutoff_hz": a.air_cutoff_hz,
        "absorption_1khz_db": a.absorption_1khz_db,
        "absorption_4khz_db": a.absorption_4khz_db,
    })
}

fn boom_json(b: &SonicBoomEvent) -> Value {
    json!({
        "entity": b.entity.to_bits(),
        "emission_time_secs": b.emission_time_secs,
        "arrival_time_secs": b.arrival_time_secs,
        "delay_secs": b.delay_secs,
        "delay_ms": b.delay_secs * 1000.0,
        "shock_gap_secs": b.shock_gap_secs,
        "shock_gap_ms": f64::from(b.shock_gap_secs) * 1000.0,
        "emission_position": v3(b.emission_position),
        "propagation_distance_m": b.propagation_distance_m,
        "speed_mps": b.speed_mps,
        "mach_number": b.mach_number,
        "mach_angle_deg": b.mach_angle_rad.to_degrees(),
        "overpressure_pa": b.overpressure_pa,
        "amplitude": b.amplitude,
        "pan": b.pan,
        "air_cutoff_hz": b.air_cutoff_hz,
    })
}

fn query_json(world: &World, q: &SupersonicQuery) -> Value {
    let arrivals: Vec<Value> = q.arrivals.iter().map(arrival_json).collect();
    json!({
        "entity": q.entity.map(Entity::to_bits),
        "name": q.entity.and_then(|e| crate::scene::entity_name(world, e)),
        "now_secs": q.now_secs,
        "cone_state": q.cone_state.name(),
        "speed_mps": q.speed_mps,
        "mach_number": q.mach_number,
        "mach_angle_deg": q.mach_angle_deg,
        "heard_now": q.heard_now,
        "arrival_time_secs": q.arrival_time_secs,
        "time_until_arrival_secs": q.time_until_arrival_secs,
        "boom_arrival_time_secs": q.boom_arrival_time_secs,
        "shock_gap_secs": q.shock_gap_secs,
        "arrivals": arrivals,
        "last_boom": q.last_boom.as_ref().map(boom_json),
    })
}

fn config_json(cfg: &AudioSupersonic) -> Value {
    json!({
        "enabled": cfg.enabled,
        "body_length_m": cfg.body_length_m,
        "boom_gain": cfg.boom_gain,
        "boom_max_distance_m": cfg.boom_max_distance_m,
        "velocity_override": cfg.velocity_override.map(v3),
        "max_history_secs": cfg.max_history_secs,
        "atmosphere": cfg.atmosphere.map(|a| json!({
            "temperature_c": a.temperature_c,
            "relative_humidity_pct": a.relative_humidity_pct,
            "pressure_kpa": a.pressure_kpa,
        })),
    })
}

fn entity_position(world: &World, entity: Entity) -> Vec3 {
    let Ok(eref) = world.get_entity(entity) else {
        return Vec3::ZERO;
    };
    eref.get::<GlobalTransform>()
        .map(|g| g.0.to_scale_rotation_translation().2)
        .filter(|p| *p != Vec3::ZERO)
        .or_else(|| eref.get::<Transform>().map(|t| t.translation))
        .unwrap_or(Vec3::ZERO)
}

/// `audio.supersonic_state`: Mach-cone state, retarded-time branches and recent sonic booms for
/// one entity or every tracked supersonic source.
pub fn supersonic_state(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let audio = require_audio(world)?;
    let fields = crate::audio_mix::fields(params)?;
    if fields.contains_key("entity") {
        let entity = crate::scene::entity_from(params)?;
        if world.get_entity(entity).is_err() {
            return Err(RpcError::not_found(
                format!("entity {} does not exist", entity.to_bits()),
                "use scene.query_entities or audio.supersonic_state",
            ));
        }
        let cfg = world.get::<AudioSupersonic>(entity).ok_or_else(|| {
            RpcError::invalid_params(format!(
                "entity {} has no AudioSupersonic component; attach one with audio.set_supersonic",
                entity.to_bits()
            ))
        })?;
        let state = audio.supersonic_state(entity).cloned().unwrap_or_else(|| {
            let input = AnalyticArrivalInput {
                position: entity_position(world, entity),
                velocity: cfg.velocity_override.unwrap_or(Vec3::ZERO),
                body_length_m: cfg.body_length_m,
                emission_time_secs: None,
                atmosphere: cfg.atmosphere,
            };
            let mut q = audio.query_analytic_arrival(&input, None);
            q.entity = Some(entity);
            q
        });
        let mut out = query_json(world, &state);
        out["config"] = config_json(cfg);
        return Ok(out);
    }

    let sources: Vec<Value> = audio
        .all_supersonic_states()
        .into_iter()
        .map(|q| {
            let mut row = query_json(world, q);
            if let Some(e) = q.entity
                && let Some(cfg) = world.get::<AudioSupersonic>(e)
            {
                row["config"] = config_json(cfg);
            }
            row
        })
        .collect();
    let recent_booms: Vec<Value> = audio.recent_sonic_booms().iter().map(boom_json).collect();
    let medium = audio.medium();
    Ok(json!({
        "now_secs": audio.now_secs(),
        "speed_of_sound": medium.speed_of_sound,
        "airborne": medium.carries_sound(),
        "sources": sources,
        "recent_booms": recent_booms,
    }))
}

/// `audio.arrival_time`: queries exact acoustic arrival time and Mach-cone state for a tracked
/// entity or an analytic hypothetical source (`position`, optional `velocity`, `body_length_m`,
/// `emission_time_secs`, `listener_position`, `listener_velocity`, atmosphere overrides).
pub fn arrival_time(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let audio = require_audio(world)?;
    let fields = crate::audio_mix::fields(params)?;
    if fields.contains_key("entity") {
        let entity = crate::scene::entity_from(params)?;
        if world.get_entity(entity).is_err() {
            return Err(RpcError::not_found(
                format!("entity {} does not exist", entity.to_bits()),
                "use scene.query_entities",
            ));
        }
        if let Some(tracked) = audio.supersonic_state(entity) {
            return Ok(query_json(world, tracked));
        }
        let cfg = world.get::<AudioSupersonic>(entity).cloned().unwrap_or_default();
        let input = AnalyticArrivalInput {
            position: entity_position(world, entity),
            velocity: cfg.velocity_override.unwrap_or(Vec3::ZERO),
            body_length_m: cfg.body_length_m,
            emission_time_secs: None,
            atmosphere: cfg.atmosphere,
        };
        let mut q = audio.query_analytic_arrival(&input, None);
        q.entity = Some(entity);
        return Ok(query_json(world, &q));
    }

    let position = parse_vec3(&fields, "position")?
        .ok_or_else(|| RpcError::invalid_params("`entity` or `position` ([x, y, z]) is required"))?;
    let velocity = parse_vec3(&fields, "velocity")?.unwrap_or(Vec3::ZERO);
    let body_length_m = parse_f32_range(&fields, "body_length_m", (0.0, 1_000.0))?.unwrap_or(15.0);
    let emission_time_secs = match fields.get("emission_time_secs") {
        None | Some(Value::Null) => None,
        Some(v) => {
            let t = v
                .as_f64()
                .ok_or_else(|| RpcError::invalid_params("`emission_time_secs` must be a finite number"))?;
            if !t.is_finite() {
                return Err(RpcError::invalid_params(
                    "`emission_time_secs` must be a finite number",
                ));
            }
            Some(t)
        }
    };
    let listener_pos = parse_vec3(&fields, "listener_position")?;
    let listener_vel = parse_vec3(&fields, "listener_velocity")?;
    let listener_override = if listener_pos.is_some() || listener_vel.is_some() {
        let mut base = audio
            .listeners()
            .first()
            .map(|(_, f)| *f)
            .unwrap_or_else(ListenerFrame::default);
        if let Some(p) = listener_pos {
            base.position = p;
        }
        if let Some(v) = listener_vel {
            base.velocity = v;
        }
        Some(base)
    } else {
        None
    };

    let temp = parse_f32_range(&fields, "temperature_c", (-60.0, 60.0))?;
    let rh = parse_f32_range(&fields, "relative_humidity_pct", (0.0, 100.0))?;
    let press = parse_f32_range(&fields, "pressure_kpa", (1.0, 200.0))?;
    let atmosphere = if temp.is_some() || rh.is_some() || press.is_some() {
        let def = AtmosphereConditions::default();
        Some(AtmosphereConditions {
            temperature_c: temp.unwrap_or(def.temperature_c),
            relative_humidity_pct: rh.unwrap_or(def.relative_humidity_pct),
            pressure_kpa: press.unwrap_or(def.pressure_kpa),
        })
    } else {
        None
    };

    let input = AnalyticArrivalInput {
        position,
        velocity,
        body_length_m,
        emission_time_secs,
        atmosphere,
    };
    let q = audio.query_analytic_arrival(&input, listener_override);
    Ok(query_json(world, &q))
}

/// `audio.set_supersonic`: attaches, modifies or removes [`AudioSupersonic`] on an entity.
/// All fields are validated before any world mutation.
pub fn set_supersonic(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let _ = require_audio(world)?;
    let entity = crate::scene::entity_from(params)?;
    if world.get_entity(entity).is_err() {
        return Err(RpcError::not_found(
            format!("entity {} does not exist", entity.to_bits()),
            "use scene.query_entities",
        ));
    }
    let fields = crate::audio_mix::fields(params)?;
    let remove = parse_bool(&fields, "remove")?.unwrap_or(false);
    if remove {
        let existed = world.get::<AudioSupersonic>(entity).is_some();
        if existed {
            world.entity_mut(entity).remove::<AudioSupersonic>();
        }
        return Ok(json!({
            "entity": entity.to_bits(),
            "removed": existed,
            "config": Value::Null,
        }));
    }

    let existed = world.get::<AudioSupersonic>(entity).is_some();
    let mut after = world.get::<AudioSupersonic>(entity).cloned().unwrap_or_default();

    if let Some(v) = parse_bool(&fields, "enabled")? {
        after.enabled = v;
    }
    if let Some(v) = parse_f32_range(&fields, "body_length_m", (0.0, 1_000.0))? {
        after.body_length_m = v;
    }
    if let Some(v) = parse_f32_range(&fields, "boom_gain", (0.0, 10.0))? {
        after.boom_gain = v;
    }
    if let Some(v) = parse_f32_range(&fields, "boom_max_distance_m", (0.0, 200_000.0))? {
        after.boom_max_distance_m = v;
    }
    if let Some(v) = parse_f32_range(&fields, "max_history_secs", (1.0, 300.0))? {
        after.max_history_secs = v;
    }
    match fields.get("velocity_override") {
        None => {}
        Some(Value::Null) => after.velocity_override = None,
        Some(_) => {
            after.velocity_override = parse_vec3(&fields, "velocity_override")?;
        }
    }

    let temp = parse_f32_range(&fields, "temperature_c", (-60.0, 60.0))?;
    let rh = parse_f32_range(&fields, "relative_humidity_pct", (0.0, 100.0))?;
    let press = parse_f32_range(&fields, "pressure_kpa", (1.0, 200.0))?;
    if temp.is_some() || rh.is_some() || press.is_some() {
        let base = after.atmosphere.unwrap_or_default();
        after.atmosphere = Some(AtmosphereConditions {
            temperature_c: temp.unwrap_or(base.temperature_c),
            relative_humidity_pct: rh.unwrap_or(base.relative_humidity_pct),
            pressure_kpa: press.unwrap_or(base.pressure_kpa),
        });
    }

    world.entity_mut(entity).insert(after.clone());
    Ok(json!({
        "entity": entity.to_bits(),
        "created": !existed,
        "removed": false,
        "config": config_json(&after),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_app::TimeUpdateStrategy;
    use regia_audio::{AudioListener, AudioPlugin, AudioSettings, SPEED_OF_SOUND};
    use std::time::Duration;

    fn app() -> App {
        let mut app = App::new();
        app.insert_resource(AudioSettings {
            headless: true,
            ..Default::default()
        });
        app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(
            1.0 / 60.0,
        )));
        app.add_plugins(AudioPlugin);
        app.insert_resource(crate::safety::AgentPermissions::default());
        app.world_mut()
            .spawn((AudioListener::default(), Transform::IDENTITY));
        app
    }

    #[test]
    fn analytic_arrival_time_reports_cone_state_and_exact_timing() {
        let mut app = app();
        // 600 m/s source 2 km back, 1 km miss, 60 m long -> ahead of cone, boom in ~5.722 s, gap 100 ms.
        let out = crate::dispatch::call_in_process(
            app.world_mut(),
            "audio.arrival_time",
            json!({
                "position": [-2000.0, 0.0, 1000.0],
                "velocity": [600.0, 0.0, 0.0],
                "body_length_m": 60.0
            }),
        )
        .expect("dispatch")
        .expect("arrival");

        let c = f64::from(SPEED_OF_SOUND);
        let m = 600.0 / c;
        let expected_boom = 2000.0 / 600.0 + 1000.0 * (m * m - 1.0).sqrt() / 600.0;
        assert_eq!(out["cone_state"], json!("ahead_of_cone"));
        assert_eq!(out["heard_now"], json!(false));
        let boom_t = out["boom_arrival_time_secs"].as_f64().expect("boom_t");
        assert!(
            (boom_t - expected_boom).abs() < 1e-3,
            "{boom_t} vs {expected_boom}"
        );
        let gap = out["shock_gap_secs"].as_f64().expect("gap");
        assert!((gap - 0.1).abs() < 1e-4, "{gap}");

        // Far stationary flash at 3 km -> subsonic, arrives in 3000 / 343.3 s.
        let flash = crate::dispatch::call_in_process(
            app.world_mut(),
            "audio.arrival_time",
            json!({ "position": [0.0, 0.0, 3000.0] }),
        )
        .expect("dispatch")
        .expect("flash");
        assert_eq!(flash["cone_state"], json!("subsonic"));
        let t_flash = flash["arrival_time_secs"].as_f64().expect("flash t");
        assert!((t_flash - 3000.0 / c).abs() < 1e-3, "{t_flash}");
    }

    #[test]
    fn set_supersonic_and_supersonic_state_track_flyby_and_validate_atomically() {
        let mut app = app();
        let entity = app
            .world_mut()
            .spawn(Transform::from_translation(Vec3::new(-2000.0, 0.0, 1000.0)))
            .id();
        let bits = entity.to_bits();

        let res = crate::dispatch::call_in_process(
            app.world_mut(),
            "audio.set_supersonic",
            json!({
                "entity": bits,
                "body_length_m": 48.0,
                "boom_gain": 1.0,
                "velocity_override": [600.0, 0.0, 0.0]
            }),
        )
        .expect("dispatch")
        .expect("set");
        assert_eq!(res["created"], json!(true));
        assert_eq!(res["config"]["body_length_m"], json!(48.0));

        // Invalid call must not mutate existing config.
        let err = crate::dispatch::call_in_process(
            app.world_mut(),
            "audio.set_supersonic",
            json!({ "entity": bits, "body_length_m": -5.0, "boom_gain": 0.2 }),
        )
        .expect("dispatch")
        .expect_err("negative length refused");
        assert_eq!(err.code, protocol::INVALID_PARAMS);
        assert_eq!(
            app.world()
                .get::<AudioSupersonic>(entity)
                .expect("component")
                .boom_gain,
            1.0
        );

        app.update();
        let state = crate::dispatch::call_in_process(
            app.world_mut(),
            "audio.supersonic_state",
            json!({ "entity": bits }),
        )
        .expect("dispatch")
        .expect("state");
        assert_eq!(state["cone_state"], json!("ahead_of_cone"));

        let list = crate::dispatch::call_in_process(app.world_mut(), "audio.supersonic_state", json!({}))
            .expect("dispatch")
            .expect("list");
        assert_eq!(list["sources"].as_array().map(Vec::len), Some(1));

        // Remove cleanly.
        let removed = crate::dispatch::call_in_process(
            app.world_mut(),
            "audio.set_supersonic",
            json!({ "entity": bits, "remove": true }),
        )
        .expect("dispatch")
        .expect("remove");
        assert_eq!(removed["removed"], json!(true));
        assert!(app.world().get::<AudioSupersonic>(entity).is_none());
    }
}
