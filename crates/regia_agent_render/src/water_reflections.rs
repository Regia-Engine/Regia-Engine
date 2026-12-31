// SPDX-License-Identifier: MPL-2.0
//! Off-screen water reflection controls and per-tier telemetry on the agent protocol
//! (ADR-15932, `book/agents/water-offscreen-reflections.md`).
//!
//! - `water.reflections`: reports whether `WaterOffscreenReflection` is enabled, confirms that
//!   hardware ray-traced reflections (`rt_reflections`) do not cover water, reports the active
//!   tier's [`regia_render::WaterReflectionPolicy`], lists every preset's budgeted policy (Android
//!   and Steam Deck included), and reports the newest frame's [`regia_render::WaterReflectionStats`].
//! - `water.set_reflections`: enables/disables scene-wide off-screen water reflections, overrides
//!   policy fields (`mode`, `resolution_scale`, `max_distance`, `clip_plane_bias`,
//!   `max_draw_distance`, `ssr_blend`) or toggles per-entity [`regia_terrain::WaterReflector`].

use regia_app::prelude::*;
use regia_render::{
    PlanarReflectionSettings, RenderProfilePreset, RenderSettings, WaterReflectionMode,
    WaterReflectionOverrides, WaterReflectionPolicy, WaterReflectionRow, WaterReflectionStats,
    water_reflection_stats,
};
use regia_terrain::{WaterBody, WaterOffscreenReflection, WaterReflector};
use serde_json::{Map, Value, json};

use crate::post_volumes::{check_fields, object};
use crate::protocol::{INVALID_PARAMS, RpcError};

const SET_FIELDS: &[&str] = &[
    "enabled",
    "mode",
    "resolution_scale",
    "max_distance",
    "clip_plane_bias",
    "max_draw_distance",
    "ssr_blend",
    "entity",
    "body_reflector",
];

const MAX_DISTANCE_M: f32 = 10_000.0;
const MAX_CLIP_BIAS_M: f32 = 2.0;
const MIN_DRAW_DISTANCE_M: f32 = 1.0;

fn policy_json(policy: &WaterReflectionPolicy) -> Value {
    json!({
        "preset": policy.preset.name(),
        "mode": policy.mode.as_str(),
        "ssr_blend": policy.ssr_blend,
        "resolution_scale": policy.settings.resolution_scale,
        "max_edge": policy.detail.max_edge,
        "max_views": policy.budget.max_views,
        "max_texels": policy.budget.max_texels,
        "max_distance": policy.settings.max_distance,
        "clip_plane_bias": policy.settings.clip_plane_bias,
        "max_draw_distance": policy.detail.max_draw_distance,
        "sun_cascades": policy.detail.sun_cascades,
        "shadow_resolution": policy.detail.shadow_resolution,
        "local_shadows": policy.detail.local_shadows,
        "fxaa": policy.detail.fxaa,
        "depth_prepass": policy.detail.depth_prepass,
        "simplified_terrain": policy.detail.simplified_terrain,
        "max_visible_lights": policy.detail.max_visible_lights,
    })
}

fn overrides_json(ov: &WaterReflectionOverrides) -> Value {
    json!({
        "mode": ov.mode.map(WaterReflectionMode::as_str),
        "resolution_scale": ov.resolution_scale,
        "max_distance": ov.max_distance,
        "clip_plane_bias": ov.clip_plane_bias,
        "max_draw_distance": ov.max_draw_distance,
        "ssr_blend": ov.ssr_blend,
    })
}

fn row_json(row: &WaterReflectionRow) -> Value {
    json!({
        "entity": row.entity,
        "shape": row.shape,
        "drawn": row.skip.is_none() && row.error.is_none(),
        "skip": row.skip.map(regia_render::PlanarReflectionSkip::as_str),
        "distance": row.distance,
        "size": row.size,
        "plane": row.plane,
        "view_id": row.view_id.map(|id| format!("{id:#018x}")),
        "cpu_ms": row.cpu_ms,
        "gpu_ms": row.gpu_ms,
        "error": row.error,
    })
}

fn frame_json(stats: &WaterReflectionStats) -> Value {
    json!({
        "bodies": stats.bodies,
        "drawn": stats.drawn,
        "texels": stats.texels,
        "cpu_ms": stats.cpu_ms,
        "gpu_ms": stats.gpu_ms,
        "seq": stats.seq,
        "rows": stats.rows.iter().map(row_json).collect::<Vec<_>>(),
    })
}

fn state_json(world: &mut World) -> Value {
    let offscreen = world.get_resource::<WaterOffscreenReflection>().copied();
    let preset = world
        .get_resource::<RenderSettings>()
        .and_then(RenderSettings::preset)
        .unwrap_or_else(RenderProfilePreset::runtime_default);
    let base_policy = WaterReflectionPolicy::for_preset(preset);
    let effective = match offscreen {
        Some(cfg) => cfg.overrides.apply_to(base_policy),
        None => base_policy,
    };
    let mut reflector_entities: Vec<u64> = world
        .query_filtered::<Entity, (With<WaterBody>, With<WaterReflector>)>()
        .iter(world)
        .map(Entity::to_bits)
        .collect();
    reflector_entities.sort_unstable();
    let tiers: Vec<Value> = WaterReflectionPolicy::all_presets()
        .iter()
        .map(policy_json)
        .collect();
    let stats = water_reflection_stats();
    json!({
        "plugin": offscreen.is_some(),
        "enabled": offscreen.is_some_and(|cfg| cfg.enabled),
        "rt_reflections_cover_water": false,
        "active_tier": preset.name(),
        "policy": policy_json(&effective),
        "overrides": overrides_json(&offscreen.map_or_else(WaterReflectionOverrides::default, |c| c.overrides)),
        "body_reflectors": reflector_entities,
        "tiers": tiers,
        "last_frame": frame_json(&stats),
    })
}

/// `water.reflections {}`: reads the off-screen water reflection configuration, active tier
/// policy, every preset's budgeted tier row, and the newest frame's reflection telemetry.
#[doc(hidden)]
pub fn get(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let map = object(params)?;
    check_fields(map, &[])?;
    Ok(state_json(world))
}

enum Patch<T> {
    Unchanged,
    Clear,
    Set(T),
}

fn opt_f32_patch(map: &Map<String, Value>, key: &str, min: f32, max: f32) -> Result<Patch<f32>, RpcError> {
    match map.get(key) {
        None => Ok(Patch::Unchanged),
        Some(Value::Null) => Ok(Patch::Clear),
        Some(value) => {
            let num = value
                .as_f64()
                .ok_or_else(|| RpcError::wrong_type(key, "a number or null"))? as f32;
            if !num.is_finite() || !(min..=max).contains(&num) {
                return Err(RpcError::new(
                    INVALID_PARAMS,
                    "water_reflection_out_of_range",
                    format!("`{key}` must be a finite number in {min}..={max}, got {num}"),
                    format!("pass a finite number in {min}..={max} or null to restore the tier default"),
                ));
            }
            Ok(Patch::Set(num))
        }
    }
}

fn opt_bool_patch(map: &Map<String, Value>, key: &str) -> Result<Patch<bool>, RpcError> {
    match map.get(key) {
        None => Ok(Patch::Unchanged),
        Some(Value::Null) => Ok(Patch::Clear),
        Some(Value::Bool(b)) => Ok(Patch::Set(*b)),
        Some(_) => Err(RpcError::wrong_type(key, "true, false, or null")),
    }
}

/// `water.set_reflections`: validates and applies scene-wide or per-body off-screen water
/// reflection settings. Refusals leave world state untouched.
#[doc(hidden)]
pub fn set(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let map = object(params)?;
    check_fields(map, SET_FIELDS)?;
    if !world.contains_resource::<WaterOffscreenReflection>() {
        return Err(RpcError::not_found(
            "no WaterOffscreenReflection resource in this app",
            "add regia_terrain::WaterPlugin before calling water.set_reflections",
        ));
    }

    let enabled = match map.get("enabled") {
        None => None,
        Some(Value::Bool(b)) => Some(*b),
        Some(_) => return Err(RpcError::wrong_type("enabled", "true or false")),
    };
    let mode = match map.get("mode") {
        None => Patch::Unchanged,
        Some(Value::Null) => Patch::Clear,
        Some(Value::String(s)) if s == "auto" => Patch::Clear,
        Some(Value::String(s)) => match WaterReflectionMode::from_name(s) {
            Some(m) => Patch::Set(m),
            None => {
                return Err(RpcError::new(
                    INVALID_PARAMS,
                    "water_reflection_invalid_mode",
                    format!("unknown water reflection mode `{s}`"),
                    "mode must be \"auto\", \"off\", \"budgeted_planar\", or \"planar_with_ssr\"",
                ));
            }
        },
        Some(_) => return Err(RpcError::wrong_type("mode", "a mode string or null")),
    };
    let resolution_scale = opt_f32_patch(map, "resolution_scale", PlanarReflectionSettings::MIN_SCALE, 1.0)?;
    let max_distance = opt_f32_patch(map, "max_distance", 0.0, MAX_DISTANCE_M)?;
    let clip_plane_bias = opt_f32_patch(map, "clip_plane_bias", 0.0, MAX_CLIP_BIAS_M)?;
    let max_draw_distance = opt_f32_patch(map, "max_draw_distance", MIN_DRAW_DISTANCE_M, MAX_DISTANCE_M)?;
    let ssr_blend = opt_bool_patch(map, "ssr_blend")?;

    let body_reflector = match map.get("body_reflector") {
        None => None,
        Some(Value::Bool(b)) => Some(*b),
        Some(_) => return Err(RpcError::wrong_type("body_reflector", "true or false")),
    };
    let target_entity = match map.get("entity") {
        None => None,
        Some(v) => {
            let bits = v
                .as_u64()
                .ok_or_else(|| RpcError::wrong_type("entity", "an unsigned entity id"))?;
            let entity = Entity::try_from_bits(bits)
                .filter(|entity| world.get::<WaterBody>(*entity).is_some())
                .ok_or_else(|| {
                    RpcError::not_found(
                        format!("entity {bits} has no WaterBody"),
                        "pass an entity id from water.state",
                    )
                })?;
            Some(entity)
        }
    };
    if target_entity.is_some() && body_reflector.is_none() {
        return Err(RpcError::invalid_params(
            "`entity` requires `body_reflector` (true or false)",
        ));
    }
    let resolved_body_entity = if body_reflector.is_some() {
        match target_entity {
            Some(e) => Some(e),
            None => {
                let mut entities: Vec<Entity> = world
                    .query_filtered::<Entity, With<WaterBody>>()
                    .iter(world)
                    .collect();
                entities.sort_unstable();
                let Some(first) = entities.into_iter().next() else {
                    return Err(RpcError::not_found(
                        "no WaterBody entity in the world",
                        "spawn a WaterBody before setting `body_reflector`",
                    ));
                };
                Some(first)
            }
        }
    } else {
        None
    };

    let has_change = enabled.is_some()
        || !matches!(mode, Patch::Unchanged)
        || !matches!(resolution_scale, Patch::Unchanged)
        || !matches!(max_distance, Patch::Unchanged)
        || !matches!(clip_plane_bias, Patch::Unchanged)
        || !matches!(max_draw_distance, Patch::Unchanged)
        || !matches!(ssr_blend, Patch::Unchanged)
        || body_reflector.is_some();
    if !has_change {
        return Err(RpcError::invalid_params(
            "provide at least one of enabled, mode, resolution_scale, max_distance, clip_plane_bias, max_draw_distance, ssr_blend, or body_reflector",
        ));
    }

    let before = state_json(world);
    if let Some(mut cfg) = world.get_resource_mut::<WaterOffscreenReflection>() {
        if let Some(v) = enabled {
            cfg.enabled = v;
        }
        match mode {
            Patch::Unchanged => {}
            Patch::Clear => cfg.overrides.mode = None,
            Patch::Set(v) => cfg.overrides.mode = Some(v),
        }
        match resolution_scale {
            Patch::Unchanged => {}
            Patch::Clear => cfg.overrides.resolution_scale = None,
            Patch::Set(v) => cfg.overrides.resolution_scale = Some(v),
        }
        match max_distance {
            Patch::Unchanged => {}
            Patch::Clear => cfg.overrides.max_distance = None,
            Patch::Set(v) => cfg.overrides.max_distance = Some(v),
        }
        match clip_plane_bias {
            Patch::Unchanged => {}
            Patch::Clear => cfg.overrides.clip_plane_bias = None,
            Patch::Set(v) => cfg.overrides.clip_plane_bias = Some(v),
        }
        match max_draw_distance {
            Patch::Unchanged => {}
            Patch::Clear => cfg.overrides.max_draw_distance = None,
            Patch::Set(v) => cfg.overrides.max_draw_distance = Some(v),
        }
        match ssr_blend {
            Patch::Unchanged => {}
            Patch::Clear => cfg.overrides.ssr_blend = None,
            Patch::Set(v) => cfg.overrides.ssr_blend = Some(v),
        }
    }
    if let (Some(entity), Some(attach)) = (resolved_body_entity, body_reflector) {
        if attach {
            world.entity_mut(entity).insert(WaterReflector::default());
        } else {
            world.entity_mut(entity).remove::<WaterReflector>();
        }
    }
    let after = state_json(world);
    Ok(json!({ "before": before, "after": after }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_terrain::{WaterLook, WaterPlugin};

    #[test]
    fn get_without_plugin_reports_tiers_and_rt_gap() {
        let mut world = World::new();
        let res = get(&mut world, &json!({})).expect("water.reflections works without plugin");
        assert_eq!(res["plugin"], json!(false));
        assert_eq!(res["enabled"], json!(false));
        assert_eq!(res["rt_reflections_cover_water"], json!(false));
        let tiers = res["tiers"].as_array().expect("tier table");
        assert_eq!(tiers.len(), 7);
        assert!(tiers.iter().any(|t| t["preset"] == "Deck" && t["max_views"] == 1));
        assert!(
            tiers
                .iter()
                .any(|t| t["preset"] == "MobileLow" && t["max_views"] == 1)
        );
        assert!(
            tiers
                .iter()
                .any(|t| t["preset"] == "MobileHigh" && t["max_views"] == 1)
        );
    }

    fn err_code(err: &RpcError) -> &str {
        err.data.as_ref().and_then(|d| d["code"].as_str()).unwrap_or("")
    }

    #[test]
    fn set_without_plugin_fails_not_found() {
        let mut world = World::new();
        let err = set(&mut world, &json!({ "enabled": true })).expect_err("needs WaterPlugin");
        assert_eq!(err_code(&err), "F0003");
    }

    #[test]
    fn set_patches_overrides_body_reflector_and_validates_errors() {
        let mut app = App::new();
        app.add_plugins(WaterPlugin);
        let pond = app
            .world_mut()
            .spawn(WaterBody::plane([0.0; 3], [10.0, 10.0], WaterLook::lake()))
            .id();

        let res = set(
            app.world_mut(),
            &json!({
                "enabled": true,
                "mode": "budgeted_planar",
                "resolution_scale": 0.25,
                "max_distance": 160.0,
                "clip_plane_bias": 0.05,
                "max_draw_distance": 140.0,
                "ssr_blend": false,
                "entity": pond.to_bits(),
                "body_reflector": true
            }),
        )
        .expect("valid patch");
        assert_eq!(res["before"]["enabled"], json!(false));
        assert_eq!(res["after"]["enabled"], json!(true));
        assert_eq!(res["after"]["policy"]["mode"], json!("budgeted_planar"));
        assert_eq!(res["after"]["policy"]["ssr_blend"], json!(false));
        assert_eq!(res["after"]["body_reflectors"], json!([pond.to_bits()]));

        // Reset overrides back to tier defaults.
        let reset = set(
            app.world_mut(),
            &json!({
                "mode": "auto",
                "resolution_scale": null,
                "ssr_blend": null,
                "body_reflector": false
            }),
        )
        .expect("reset");
        assert!(reset["after"]["overrides"]["mode"].is_null());
        assert!(reset["after"]["overrides"]["resolution_scale"].is_null());
        assert_eq!(reset["after"]["body_reflectors"], json!([]));

        // Invalid mode and out-of-range values refuse cleanly without mutating state.
        let bad_mode = set(app.world_mut(), &json!({ "mode": "cubemap_magic" })).expect_err("bad mode");
        assert_eq!(err_code(&bad_mode), "water_reflection_invalid_mode");
        let bad_scale = set(app.world_mut(), &json!({ "resolution_scale": 4.0 })).expect_err("bad scale");
        assert_eq!(err_code(&bad_scale), "water_reflection_out_of_range");
        let empty = set(app.world_mut(), &json!({})).expect_err("empty patch");
        assert_eq!(err_code(&empty), "F0002");
    }

    /// Bits no entity can have are an unknown entity, not a panic.
    #[test]
    fn set_refuses_bits_that_are_no_entity() {
        let mut app = App::new();
        app.add_plugins(WaterPlugin);
        for bits in [0, u64::from(u32::MAX), u64::MAX] {
            let err = set(
                app.world_mut(),
                &json!({ "entity": bits, "body_reflector": true }),
            )
            .expect_err("no such entity");
            assert_eq!(err_code(&err), "F0003", "{bits}");
        }
    }
}
