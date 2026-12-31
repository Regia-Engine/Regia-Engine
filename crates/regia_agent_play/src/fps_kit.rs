// SPDX-License-Identifier: MPL-2.0
//! Agent protocol handlers for the first-person weapon feel kit (ADR-16614):
//! `fps_kit.state`, `fps_kit.set_params`, and `fps_kit.action`.

use std::f64::consts::PI;

use regia_app::prelude::*;
use regia_core::math::Vec2;
use regia_framework::fps_kit::{
    AdsParams, FpsMontageAction, FpsWeaponInput, FpsWeaponMontages, FpsWeaponRecoil, FpsWeaponRig,
    FpsWeaponState, RecoilPattern, WeaponSwayParams,
};
use serde_json::{Map, Value, json};

use crate::protocol::{INVALID_PARAMS, NOT_FOUND, RpcError};

const CODE_NO_RIG: &str = "fps_kit_no_rig";
const CODE_BAD_PARAM: &str = "fps_kit_bad_param";
const CODE_BAD_PATTERN: &str = "fps_kit_bad_pattern";
const CODE_UNKNOWN_MONTAGE: &str = "fps_kit_unknown_montage";

fn bad_param(message: impl Into<String>, hint: impl Into<String>) -> RpcError {
    RpcError::new(INVALID_PARAMS, CODE_BAD_PARAM, message, hint)
}

fn no_rig(message: impl Into<String>) -> RpcError {
    RpcError::new(
        NOT_FOUND,
        CODE_NO_RIG,
        message,
        "spawn an entity with FpsWeaponRig (and FpsWeaponPlugin) or pass a valid entity id",
    )
}

fn resolve_rig_entity(world: &mut World, params: &Value) -> Result<Entity, RpcError> {
    if let Some(value) = params.get("entity")
        && !value.is_null()
    {
        let Some(bits) = value.as_u64() else {
            return Err(bad_param(
                "`entity` must be an unsigned entity id integer",
                "omit `entity` to target the first FpsWeaponRig, or pass an id from scene.query_entities",
            ));
        };
        let Some(entity) = Entity::try_from_bits(bits) else {
            return Err(no_rig(format!("entity {bits} is not a valid entity id")));
        };
        if world.get::<FpsWeaponRig>(entity).is_some() {
            return Ok(entity);
        }
        return Err(no_rig(format!(
            "entity {bits} does not carry an FpsWeaponRig component"
        )));
    }

    let mut q = world.query_filtered::<Entity, With<FpsWeaponRig>>();
    let mut entities: Vec<Entity> = q.iter(world).collect();
    entities.sort_by_key(|e| e.to_bits());
    entities
        .into_iter()
        .next()
        .ok_or_else(|| no_rig("no entity with FpsWeaponRig exists in this world"))
}

fn sway_json(s: &WeaponSwayParams) -> Value {
    json!({
        "look_spring_hz": s.look_spring_hz,
        "look_scale_x": s.look_scale_x,
        "look_scale_y": s.look_scale_y,
        "look_rot_pitch": s.look_rot_pitch,
        "look_rot_yaw": s.look_rot_yaw,
        "look_max_translation": s.look_max_translation,
        "look_max_rotation": s.look_max_rotation,
        "strafe_spring_hz": s.strafe_spring_hz,
        "strafe_tilt_rad": s.strafe_tilt_rad,
        "strafe_offset_x": s.strafe_offset_x,
        "walk_sway_x": s.walk_sway_x,
        "walk_sway_y": s.walk_sway_y,
        "walk_sway_roll": s.walk_sway_roll,
        "walk_reference_speed": s.walk_reference_speed,
        "walk_max_gain": s.walk_max_gain,
        "breath_amplitude_y": s.breath_amplitude_y,
        "breath_amplitude_x": s.breath_amplitude_x,
        "breath_amplitude_pitch": s.breath_amplitude_pitch,
        "breath_freq_hz": s.breath_freq_hz,
    })
}

fn ads_json(a: &AdsParams) -> Value {
    json!({
        "ads_in_secs": a.ads_in_secs,
        "ads_out_secs": a.ads_out_secs,
        "hip_world_fov_y": a.hip_world_fov_y,
        "ads_world_fov_y": a.ads_world_fov_y,
        "hip_view_model_fov_y": a.hip_view_model_fov_y,
        "ads_view_model_fov_y": a.ads_view_model_fov_y,
        "sway_scale": a.sway_scale,
        "recoil_scale": a.recoil_scale,
        "sensitivity_scale": a.sensitivity_scale,
    })
}

fn params_snapshot(rig: &FpsWeaponRig, recoil: Option<&FpsWeaponRecoil>) -> Value {
    let recoil_val = recoil.map_or_else(
        || Value::Null,
        |r| {
            json!({
                "pattern_name": r.pattern.name,
                "shot_count": r.pattern.shots.len(),
                "repeat_tail": r.pattern.repeat_tail,
                "recovery_delay_ticks": r.pattern.recovery_delay_ticks,
                "recovery_rate_rad_per_sec": r.pattern.recovery_rate_rad_per_sec,
                "tick_hz": r.tick_hz,
                "seed": r.aim.seed,
            })
        },
    );
    json!({
        "enabled": rig.enabled,
        "eye_relief_m": rig.eye_relief_m,
        "hip_translation": rig.hip_pose.translation.to_array(),
        "sight_translation": rig.sight_socket.translation.to_array(),
        "sway": sway_json(&rig.sway),
        "ads": ads_json(&rig.ads),
        "recoil": recoil_val,
    })
}

fn parse_f32_range(value: &Value, field: &str, min: f64, max: f64) -> Result<f32, RpcError> {
    let Some(n) = value.as_f64() else {
        return Err(bad_param(
            format!("`{field}` must be a finite number"),
            format!("pass a finite number for `{field}` in {min}..={max}"),
        ));
    };
    if n.is_finite() && (min..=max).contains(&n) {
        Ok(n as f32)
    } else {
        Err(bad_param(
            format!("`{field}` must be in {min}..={max} (got {n})"),
            format!("pass a finite number for `{field}` in {min}..={max}"),
        ))
    }
}

fn parse_f32_exclusive(value: &Value, field: &str, lo: f64, hi: f64) -> Result<f32, RpcError> {
    let Some(n) = value.as_f64() else {
        return Err(bad_param(
            format!("`{field}` must be a finite number"),
            format!("pass a finite number for `{field}` strictly between {lo} and {hi}"),
        ));
    };
    if n.is_finite() && n > lo && n < hi {
        Ok(n as f32)
    } else {
        Err(bad_param(
            format!("`{field}` must be strictly in ({lo}, {hi}) (got {n})"),
            format!("pass a finite number for `{field}` strictly between {lo} and {hi}"),
        ))
    }
}

fn parse_u32_range(value: &Value, field: &str, max: u64) -> Result<u32, RpcError> {
    if let Some(n) = value.as_u64()
        && n <= max
    {
        return Ok(n as u32);
    }
    Err(bad_param(
        format!("`{field}` must be an integer in 0..={max}"),
        format!("pass an integer from 0 to {max} for `{field}`"),
    ))
}

fn parse_u64(value: &Value, field: &str) -> Result<u64, RpcError> {
    value.as_u64().ok_or_else(|| {
        bad_param(
            format!("`{field}` must be an unsigned 64-bit integer"),
            format!("pass a non-negative integer for `{field}`"),
        )
    })
}

fn parse_bool(value: &Value, field: &str) -> Result<bool, RpcError> {
    value.as_bool().ok_or_else(|| {
        bad_param(
            format!("`{field}` must be a boolean"),
            format!("pass true or false for `{field}`"),
        )
    })
}

fn parse_vec2(value: &Value, field: &str) -> Result<Vec2, RpcError> {
    let Some(arr) = value.as_array() else {
        return Err(bad_param(
            format!("`{field}` must be a 2-element number array [x, y]"),
            format!("pass [x, y] with finite numbers for `{field}`"),
        ));
    };
    if arr.len() != 2 {
        return Err(bad_param(
            format!("`{field}` must contain exactly 2 numbers"),
            format!("pass [x, y] with finite numbers for `{field}`"),
        ));
    }
    let x = parse_f32_range(&arr[0], field, -1000.0, 1000.0)?;
    let y = parse_f32_range(&arr[1], field, -1000.0, 1000.0)?;
    Ok(Vec2::new(x, y))
}

fn apply_sway_patch(base: WeaponSwayParams, obj: &Map<String, Value>) -> Result<WeaponSwayParams, RpcError> {
    let mut out = base;
    for (k, v) in obj {
        match k.as_str() {
            "look_spring_hz" => out.look_spring_hz = parse_f32_range(v, "sway.look_spring_hz", 0.1, 60.0)?,
            "look_scale_x" => out.look_scale_x = parse_f32_range(v, "sway.look_scale_x", -0.5, 0.5)?,
            "look_scale_y" => out.look_scale_y = parse_f32_range(v, "sway.look_scale_y", -0.5, 0.5)?,
            "look_rot_pitch" => out.look_rot_pitch = parse_f32_range(v, "sway.look_rot_pitch", -1.0, 1.0)?,
            "look_rot_yaw" => out.look_rot_yaw = parse_f32_range(v, "sway.look_rot_yaw", -1.0, 1.0)?,
            "look_max_translation" => {
                out.look_max_translation = parse_f32_range(v, "sway.look_max_translation", 0.0, 0.5)?;
            }
            "look_max_rotation" => {
                out.look_max_rotation = parse_f32_range(v, "sway.look_max_rotation", 0.0, 1.0)?;
            }
            "strafe_spring_hz" => {
                out.strafe_spring_hz = parse_f32_range(v, "sway.strafe_spring_hz", 0.1, 60.0)?;
            }
            "strafe_tilt_rad" => {
                out.strafe_tilt_rad = parse_f32_range(v, "sway.strafe_tilt_rad", -0.5, 0.5)?;
            }
            "strafe_offset_x" => {
                out.strafe_offset_x = parse_f32_range(v, "sway.strafe_offset_x", -0.2, 0.2)?;
            }
            "walk_sway_x" => out.walk_sway_x = parse_f32_range(v, "sway.walk_sway_x", 0.0, 0.2)?,
            "walk_sway_y" => out.walk_sway_y = parse_f32_range(v, "sway.walk_sway_y", 0.0, 0.2)?,
            "walk_sway_roll" => out.walk_sway_roll = parse_f32_range(v, "sway.walk_sway_roll", 0.0, 0.5)?,
            "walk_reference_speed" => {
                out.walk_reference_speed = parse_f32_range(v, "sway.walk_reference_speed", 0.1, 20.0)?;
            }
            "walk_max_gain" => out.walk_max_gain = parse_f32_range(v, "sway.walk_max_gain", 0.0, 10.0)?,
            "breath_amplitude_y" => {
                out.breath_amplitude_y = parse_f32_range(v, "sway.breath_amplitude_y", 0.0, 0.1)?;
            }
            "breath_amplitude_x" => {
                out.breath_amplitude_x = parse_f32_range(v, "sway.breath_amplitude_x", 0.0, 0.1)?;
            }
            "breath_amplitude_pitch" => {
                out.breath_amplitude_pitch = parse_f32_range(v, "sway.breath_amplitude_pitch", 0.0, 0.2)?;
            }
            "breath_freq_hz" => {
                out.breath_freq_hz = parse_f32_range(v, "sway.breath_freq_hz", 0.0, 10.0)?;
            }
            unknown => {
                return Err(bad_param(
                    format!("unknown sway parameter `{unknown}`"),
                    "read fps_kit.state for the supported sway parameter names",
                ));
            }
        }
    }
    Ok(out)
}

fn apply_ads_patch(base: AdsParams, obj: &Map<String, Value>) -> Result<AdsParams, RpcError> {
    let mut out = base;
    for (k, v) in obj {
        match k.as_str() {
            "ads_in_secs" => out.ads_in_secs = parse_f32_range(v, "ads.ads_in_secs", 0.0, 10.0)?,
            "ads_out_secs" => out.ads_out_secs = parse_f32_range(v, "ads.ads_out_secs", 0.0, 10.0)?,
            "hip_world_fov_y" => {
                out.hip_world_fov_y = parse_f32_exclusive(v, "ads.hip_world_fov_y", 0.0, PI)?;
            }
            "ads_world_fov_y" => {
                out.ads_world_fov_y = parse_f32_exclusive(v, "ads.ads_world_fov_y", 0.0, PI)?;
            }
            "hip_view_model_fov_y" => {
                out.hip_view_model_fov_y = parse_f32_exclusive(v, "ads.hip_view_model_fov_y", 0.0, PI)?;
            }
            "ads_view_model_fov_y" => {
                out.ads_view_model_fov_y = parse_f32_exclusive(v, "ads.ads_view_model_fov_y", 0.0, PI)?;
            }
            "sway_scale" => out.sway_scale = parse_f32_range(v, "ads.sway_scale", 0.0, 2.0)?,
            "recoil_scale" => out.recoil_scale = parse_f32_range(v, "ads.recoil_scale", 0.0, 2.0)?,
            "sensitivity_scale" => {
                out.sensitivity_scale = parse_f32_range(v, "ads.sensitivity_scale", 0.05, 4.0)?;
            }
            unknown => {
                return Err(bad_param(
                    format!("unknown ads parameter `{unknown}`"),
                    "read fps_kit.state for the supported ads parameter names",
                ));
            }
        }
    }
    Ok(out)
}

/// `fps_kit.state`: read live sway, recoil, ADS state, and current kit parameters.
#[doc(hidden)]
pub fn state(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let entity = resolve_rig_entity(world, params)?;
    let rig = world
        .get::<FpsWeaponRig>(entity)
        .ok_or_else(|| no_rig("rig disappeared"))?;
    let state = world.get::<FpsWeaponState>(entity).copied().unwrap_or_default();
    let input = world.get::<FpsWeaponInput>(entity).copied().unwrap_or_default();
    let recoil = world.get::<FpsWeaponRecoil>(entity);

    Ok(json!({
        "entity": entity.to_bits(),
        "enabled": rig.enabled,
        "sway": {
            "translation": state.sway_translation.to_array(),
            "rotation_euler": state.sway_rotation_euler.to_array(),
        },
        "recoil": {
            "aim_pitch": state.recoil_aim_pitch,
            "aim_yaw": state.recoil_aim_yaw,
            "shot_index": state.recoil_shot_index,
            "total_shots": state.recoil_total_shots,
            "seed": recoil.map(|r| r.aim.seed),
            "visual_translation": state.recoil_visual_translation.to_array(),
            "visual_rotation_euler": state.recoil_visual_rotation_euler.to_array(),
        },
        "ads": {
            "aiming": input.aiming,
            "raw_alpha": state.ads_raw_alpha,
            "alpha": state.ads_alpha,
            "sensitivity_scale": state.sensitivity_scale,
            "world_fov_y": state.world_fov_y,
            "view_model_fov_y": state.view_model_fov_y,
        },
        "weapon_local": {
            "translation": state.weapon_local_translation.to_array(),
            "rotation": state.weapon_local_rotation.to_array(),
        },
        "montage": {
            "last_action": state.last_montage_action.as_str(),
            "trigger_count": state.montage_trigger_count,
        },
        "params": params_snapshot(rig, recoil),
    }))
}

/// `fps_kit.set_params`: validate and atomically update FPS weapon kit parameters.
#[doc(hidden)]
pub fn set_params(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let entity = resolve_rig_entity(world, params)?;
    let Value::Object(obj) = params else {
        return Err(bad_param(
            "parameters must be a JSON object",
            "pass an object with the kit parameter keys to update",
        ));
    };

    let mut next_rig = world
        .get::<FpsWeaponRig>(entity)
        .cloned()
        .ok_or_else(|| no_rig("rig disappeared"))?;
    let mut next_recoil = world.get::<FpsWeaponRecoil>(entity).cloned();
    let before = params_snapshot(&next_rig, next_recoil.as_ref());

    if let Some(v) = obj.get("enabled") {
        next_rig.enabled = parse_bool(v, "enabled")?;
    }
    if let Some(v) = obj.get("eye_relief_m") {
        next_rig.eye_relief_m = parse_f32_range(v, "eye_relief_m", 0.02, 2.0)?;
    }
    if let Some(v) = obj.get("sway") {
        let Some(map) = v.as_object() else {
            return Err(bad_param(
                "`sway` must be an object",
                "pass a partial object of sway parameters",
            ));
        };
        next_rig.sway = apply_sway_patch(next_rig.sway, map)?;
    }
    if let Some(v) = obj.get("ads") {
        let Some(map) = v.as_object() else {
            return Err(bad_param(
                "`ads` must be an object",
                "pass a partial object of ads parameters",
            ));
        };
        next_rig.ads = apply_ads_patch(next_rig.ads, map)?;
    }

    let mut aiming_update: Option<bool> = None;
    if let Some(v) = obj.get("aiming") {
        aiming_update = Some(parse_bool(v, "aiming")?);
    }

    let recoil_pattern_update = if let Some(v) = obj.get("recoil_pattern_ron") {
        let Some(text) = v.as_str() else {
            return Err(bad_param(
                "`recoil_pattern_ron` must be a RON string",
                "pass a valid version 1 .recoil.ron document string",
            ));
        };
        let parsed = RecoilPattern::from_ron(text).map_err(|err| {
            RpcError::new(
                INVALID_PARAMS,
                CODE_BAD_PATTERN,
                format!("invalid recoil_pattern_ron: {err}"),
                "pass a valid version 1 RecoilPattern RON document with non-empty shots",
            )
        })?;
        Some(parsed)
    } else {
        None
    };

    let recoil_seed_update = obj
        .get("recoil_seed")
        .map(|v| parse_u64(v, "recoil_seed"))
        .transpose()?;
    let recoil_delay_update = obj
        .get("recoil_recovery_delay_ticks")
        .map(|v| parse_u32_range(v, "recoil_recovery_delay_ticks", 600))
        .transpose()?;
    let recoil_rate_update = obj
        .get("recoil_recovery_rate")
        .map(|v| parse_f32_range(v, "recoil_recovery_rate", 0.0, 50.0))
        .transpose()?;

    if recoil_pattern_update.is_some()
        || recoil_seed_update.is_some()
        || recoil_delay_update.is_some()
        || recoil_rate_update.is_some()
    {
        let rec = next_recoil.get_or_insert_with(FpsWeaponRecoil::default);
        if let Some(pattern) = recoil_pattern_update {
            rec.pattern = pattern;
        }
        if let Some(delay) = recoil_delay_update {
            rec.pattern.recovery_delay_ticks = delay;
        }
        if let Some(rate) = recoil_rate_update {
            rec.pattern.recovery_rate_rad_per_sec = rate;
        }
        if let Some(seed) = recoil_seed_update {
            rec.aim.reset(seed);
            rec.visual.reset();
        }
    }

    let after = params_snapshot(&next_rig, next_recoil.as_ref());

    // Commit atomically after every validation succeeded.
    if let Some(mut rig_mut) = world.get_mut::<FpsWeaponRig>(entity) {
        *rig_mut = next_rig;
    }
    if let Some(rec) = next_recoil {
        let aim_pitch = rec.aim.accumulated_pitch;
        let aim_yaw = rec.aim.accumulated_yaw;
        let shot_index = rec.aim.shot_index;
        let total_shots = rec.aim.total_shots;
        world.entity_mut(entity).insert(rec);
        if recoil_seed_update.is_some()
            && let Some(mut st) = world.get_mut::<FpsWeaponState>(entity)
        {
            st.recoil_aim_pitch = aim_pitch;
            st.recoil_aim_yaw = aim_yaw;
            st.recoil_shot_index = shot_index;
            st.recoil_total_shots = total_shots;
        }
    }
    if let Some(aiming) = aiming_update {
        if let Some(mut input) = world.get_mut::<FpsWeaponInput>(entity) {
            input.aiming = aiming;
        } else {
            world.entity_mut(entity).insert(FpsWeaponInput {
                aiming,
                ..FpsWeaponInput::default()
            });
        }
    }

    Ok(json!({
        "entity": entity.to_bits(),
        "before": before,
        "after": after,
    }))
}

/// `fps_kit.action`: queue shots, toggle ADS, reseed/reset recoil, inject look/move input, or
/// trigger a weapon montage (`fire`, `reload`, `equip`).
#[doc(hidden)]
pub fn action(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let entity = resolve_rig_entity(world, params)?;
    let Value::Object(obj) = params else {
        return Err(bad_param(
            "parameters must be a JSON object",
            "pass an object with action fields (aiming, fire_shots, seed, reset_recoil, look_delta, move_local, montage)",
        ));
    };

    let aiming = obj.get("aiming").map(|v| parse_bool(v, "aiming")).transpose()?;
    let fire_shots = obj
        .get("fire_shots")
        .map(|v| parse_u32_range(v, "fire_shots", 1000))
        .transpose()?;
    let reset_recoil = obj
        .get("reset_recoil")
        .map(|v| parse_bool(v, "reset_recoil"))
        .transpose()?
        .unwrap_or(false);
    let seed = obj.get("seed").map(|v| parse_u64(v, "seed")).transpose()?;
    let look_delta = obj
        .get("look_delta")
        .map(|v| parse_vec2(v, "look_delta"))
        .transpose()?;
    let move_local = obj
        .get("move_local")
        .map(|v| parse_vec2(v, "move_local"))
        .transpose()?;
    let montage = if let Some(v) = obj.get("montage") {
        let Some(name) = v.as_str() else {
            return Err(RpcError::new(
                INVALID_PARAMS,
                CODE_UNKNOWN_MONTAGE,
                "`montage` must be a string (\"fire\", \"reload\", or \"equip\")",
                "pass \"fire\", \"reload\", or \"equip\" for `montage`",
            ));
        };
        let parsed = match name {
            "fire" => FpsMontageAction::Fire,
            "reload" => FpsMontageAction::Reload,
            "equip" => FpsMontageAction::Equip,
            _ => {
                return Err(RpcError::new(
                    INVALID_PARAMS,
                    CODE_UNKNOWN_MONTAGE,
                    format!("unknown montage action `{name}`"),
                    "pass \"fire\", \"reload\", or \"equip\" for `montage`",
                ));
            }
        };
        Some(parsed)
    } else {
        None
    };

    // Apply recoil reset/reseed first.
    if reset_recoil || seed.is_some() {
        let existing_seed = world
            .get::<FpsWeaponRecoil>(entity)
            .map_or(0x5245_434f_494c_0001, |r| r.aim.seed);
        let chosen_seed = seed.unwrap_or(existing_seed);
        if let Some(mut rec) = world.get_mut::<FpsWeaponRecoil>(entity) {
            rec.aim.reset(chosen_seed);
            rec.visual.reset();
        } else {
            world
                .entity_mut(entity)
                .insert(FpsWeaponRecoil::with_pattern_and_seed(
                    RecoilPattern::default(),
                    chosen_seed,
                ));
        }
        if let Some(mut st) = world.get_mut::<FpsWeaponState>(entity) {
            st.recoil_aim_pitch = 0.0;
            st.recoil_aim_yaw = 0.0;
            st.recoil_shot_index = 0;
            st.recoil_total_shots = 0;
        }
    }

    // Apply input mutations.
    if world.get::<FpsWeaponInput>(entity).is_none() {
        world.entity_mut(entity).insert(FpsWeaponInput::default());
    }
    let (queued_shots, aiming_now) = {
        let mut input = world
            .get_mut::<FpsWeaponInput>(entity)
            .ok_or_else(|| no_rig("input disappeared"))?;
        if let Some(a) = aiming {
            input.aiming = a;
        }
        if let Some(shots) = fire_shots {
            input.pending_shots = input.pending_shots.saturating_add(shots);
        }
        if let Some(delta) = look_delta {
            input.look_delta += delta;
            input.recoil_counter_delta += delta;
        }
        if let Some(mv) = move_local {
            input.move_local = mv;
        }
        (input.pending_shots, input.aiming)
    };

    let mut montage_triggered = false;
    if let Some(action_kind) = montage
        && let Some(mut montages) = world.get_mut::<FpsWeaponMontages>(entity)
    {
        montages.pending_action = Some(action_kind);
        montage_triggered = true;
    }

    let st = world.get::<FpsWeaponState>(entity).copied().unwrap_or_default();

    Ok(json!({
        "entity": entity.to_bits(),
        "queued_shots": queued_shots,
        "aiming": aiming_now,
        "recoil_aim_pitch": st.recoil_aim_pitch,
        "recoil_aim_yaw": st.recoil_aim_yaw,
        "ads_alpha": st.ads_alpha,
        "montage_triggered": montage_triggered,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_scene::{ScenePlugin, Transform};
    use std::time::Duration;

    fn code(error: &RpcError) -> String {
        error
            .data
            .as_ref()
            .and_then(|d| d.get("code"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    }

    fn rig_app() -> (App, Entity) {
        let mut app = App::new();
        app.add_plugins((
            MinimalPlugins,
            ScenePlugin,
            regia_framework::fps_kit::FpsWeaponPlugin,
        ))
        .insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_millis(16)))
        .insert_resource(FixedTime::default());
        let cam = app.world_mut().spawn(Transform::default()).id();
        let weapon = app
            .world_mut()
            .spawn((
                Transform::default(),
                FpsWeaponRig {
                    camera: cam,
                    ..FpsWeaponRig::default()
                },
                FpsWeaponRecoil::with_pattern_and_seed(RecoilPattern::default(), 1234),
                FpsWeaponInput::default(),
                FpsWeaponState::default(),
                FpsWeaponMontages::default(),
            ))
            .id();
        (app, weapon)
    }

    #[test]
    fn fps_kit_state_set_params_and_action_round_trip() {
        let (mut app, weapon) = rig_app();
        let st0 = state(app.world_mut(), &json!({})).expect("state");
        assert_eq!(st0["entity"], weapon.to_bits());
        assert_eq!(st0["recoil"]["seed"], 1234);

        let updated = set_params(
            app.world_mut(),
            &json!({
                "eye_relief_m": 0.30,
                "sway": { "look_spring_hz": 5.0 },
                "ads": { "sway_scale": 0.15 },
                "recoil_seed": 777
            }),
        )
        .expect("set_params");
        assert!((updated["after"]["eye_relief_m"].as_f64().unwrap_or(0.0) - 0.30).abs() < 1e-5);
        assert!((updated["after"]["sway"]["look_spring_hz"].as_f64().unwrap_or(0.0) - 5.0).abs() < 1e-5);
        assert_eq!(updated["after"]["recoil"]["seed"], 777);

        let act = action(
            app.world_mut(),
            &json!({ "aiming": true, "fire_shots": 3, "montage": "reload" }),
        )
        .expect("action");
        assert_eq!(act["queued_shots"], 3);
        assert_eq!(act["aiming"], true);
        assert_eq!(act["montage_triggered"], true);

        for _ in 0..20 {
            app.update();
        }
        let st1 = state(app.world_mut(), &json!({ "entity": weapon.to_bits() })).expect("state after");
        assert_eq!(st1["recoil"]["total_shots"], 3);
        assert!(st1["ads"]["alpha"].as_f64().unwrap_or(0.0) > 0.9);
    }

    #[test]
    fn fps_kit_errors_are_structured_and_atomic() {
        let mut empty = World::new();
        assert_eq!(
            code(&state(&mut empty, &json!({})).expect_err("missing rig")),
            CODE_NO_RIG
        );

        let (mut app, weapon) = rig_app();
        // Invalid sibling must not apply valid eye_relief_m.
        let err = set_params(
            app.world_mut(),
            &json!({ "eye_relief_m": 0.33, "ads": { "hip_world_fov_y": 99.0 } }),
        )
        .expect_err("invalid fov");
        assert_eq!(code(&err), CODE_BAD_PARAM);
        let rig = app.world().get::<FpsWeaponRig>(weapon).expect("rig");
        assert!((rig.eye_relief_m - 0.24).abs() < 1e-5);

        let bad_pat = set_params(
            app.world_mut(),
            &json!({ "recoil_pattern_ron": "not valid ron ((" }),
        )
        .expect_err("bad ron");
        assert_eq!(code(&bad_pat), CODE_BAD_PATTERN);

        let bad_montage =
            action(app.world_mut(), &json!({ "montage": "dance" })).expect_err("unknown montage");
        assert_eq!(code(&bad_montage), CODE_UNKNOWN_MONTAGE);
    }
}
