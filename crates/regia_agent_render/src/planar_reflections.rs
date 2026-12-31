// SPDX-License-Identifier: MPL-2.0
//! Planar reflection views on the agent protocol (`book/agents/planar-reflections.md`,
//! ADR-14607): `render.planar_reflections` reads what the newest `Render` schedule did with the
//! frame's [`regia_render::PlanarReflector`]s ([`regia_render::planar_reflection_stats`]): the
//! budget and where it came from, and per reflector whether it drew a view or why it fell back to
//! screen-space reflections.

use regia_app::prelude::*;
use regia_core::math::{Quat, Vec3};
use regia_render::{
    PlanarReflectionDebug, PlanarReflectionRow, PlanarReflectionSettings, PlanarReflectionStats,
    PlanarReflector, RuntimeRenderer,
};
use regia_scene::components::Name;
use regia_scene::{GlobalTransform, PreviousGlobalTransform, Transform};
use serde_json::{Value, json};

use crate::protocol::{INVALID_PARAMS, RpcError};

fn row_json(row: &PlanarReflectionRow) -> Value {
    json!({
        "entity": row.entity,
        "drawn": row.skip.is_none() && row.error.is_none(),
        "skip": row.skip.map(regia_render::PlanarReflectionSkip::as_str),
        "distance": row.distance,
        "size": row.size,
        // View ids sit high in the u64 range; a hex string keeps every bit in JSON clients.
        "view_id": row.view_id.map(|id| format!("{id:#018x}")),
        "clip_from_world": row.clip_from_world.map(|m| m.to_cols_array()),
        "cpu_ms": row.cpu_ms,
        "gpu_ms": row.gpu_ms,
        "error": row.error,
    })
}

fn stats_json(stats: &PlanarReflectionStats) -> Value {
    json!({
        "budget": {
            "max_views": stats.budget.max_views,
            "max_texels": stats.budget.max_texels,
            "source": stats.budget_source.as_str(),
        },
        "reflectors": stats.reflectors,
        "screen_space": stats.screen_space,
        "drawn": stats.drawn,
        "texels": stats.texels,
        "cpu_ms": stats.cpu_ms,
        "gpu_ms": stats.gpu_ms,
        "seq": stats.seq,
        "rows": stats.rows.iter().map(row_json).collect::<Vec<_>>(),
    })
}

/// `render.planar_reflections {}`: `{ budget: { max_views, max_texels, source }, reflectors,
/// screen_space, drawn, texels, cpu_ms, gpu_ms, seq, rows: [{ entity, drawn, skip, distance,
/// size, view_id, clip_from_world, cpu_ms, gpu_ms, error }] }`. `seq` 0: no `Render` schedule has
/// planned reflections yet (no `RenderPlugin`, or no frame drawn).
#[doc(hidden)]
pub fn get(_world: &mut World, _params: &Value) -> Result<Value, RpcError> {
    Ok(stats_json(&regia_render::planar_reflection_stats()))
}

fn bad_params(message: impl Into<String>) -> RpcError {
    RpcError::new(
        INVALID_PARAMS,
        "planar_reflector_bad_params",
        message,
        "origin, normal and half_extents are arrays of three finite numbers; the normal must not be zero. \
         resolution_scale is 0.0625..=1, max_distance is 0..=1e7, clip_plane_bias is 0..=100, roughness_blur is 0..=64.",
    )
}

fn bad_mode() -> RpcError {
    RpcError::new(
        INVALID_PARAMS,
        "planar_reflection_debug_bad_mode",
        "`mode` must be \"off\", \"texture\" or \"corner\"",
        "see book/agents/planar-reflections.md",
    )
}

/// Three finite numbers, or `default` when the key is absent.
fn vec3_param(params: &Value, key: &str, default: [f32; 3]) -> Result<[f32; 3], RpcError> {
    let Some(array) = crate::params::opt_array(params, key)? else {
        return Ok(default);
    };
    if array.len() != 3 {
        return Err(bad_params(format!(
            "`{key}` must be an array of three finite numbers"
        )));
    }
    let mut out = [0.0_f32; 3];
    for (slot, value) in array.iter().enumerate() {
        let Some(number) = value.as_f64() else {
            return Err(bad_params(format!(
                "`{key}` must be an array of three finite numbers"
            )));
        };
        let number = number as f32;
        if !number.is_finite() {
            return Err(bad_params(format!(
                "`{key}` must be an array of three finite numbers"
            )));
        }
        out[slot] = number;
    }
    Ok(out)
}

/// A rotation that maps local +Y onto `normal`.
fn rotation_from_y(normal: Vec3) -> Quat {
    let dot = Vec3::Y.dot(normal).clamp(-1.0, 1.0);
    if dot > 0.9999 {
        Quat::IDENTITY
    } else if dot < -0.9999 {
        Quat::from_rotation_x(std::f32::consts::PI)
    } else {
        Quat::from_axis_angle(Vec3::Y.cross(normal).normalize(), dot.acos())
    }
}

fn register_reflect(world: &mut World) {
    let Some(registry) = world.get_resource::<AppTypeRegistry>() else {
        return;
    };
    let registry = registry.clone();
    let mut registry = registry.write();
    registry.register::<PlanarReflector>();
    registry.register::<regia_render::Reflection>();
    registry.register::<PlanarReflectionDebug>();
    registry.register::<Transform>();
}

fn register_queried(world: &mut World) {
    let _ = world.register_component::<PlanarReflector>();
    let _ = world.register_component::<Name>();
    let _ = world.register_component::<GlobalTransform>();
    let _ = world.register_component::<Transform>();
    let _ = world.register_component::<PreviousGlobalTransform>();
}

/// `render.planar_reflector_add`: spawn a flat reflector. Every field is optional; `{}` is a
/// horizontal surface at the origin.
#[doc(hidden)]
pub fn add(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    register_reflect(world);
    let origin = vec3_param(params, "origin", [0.0, 0.0, 0.0])?;
    let normal = Vec3::from_array(vec3_param(params, "normal", [0.0, 1.0, 0.0])?);
    let Some(normal) = normal.try_normalize() else {
        return Err(bad_params("`normal` must be a non-zero finite direction"));
    };
    let half = vec3_param(params, "half_extents", [10.0, 0.05, 10.0])?;
    let half_extents = Vec3::new(half[0].abs(), half[1].abs(), half[2].abs());
    let mut settings = PlanarReflectionSettings::default();
    if let Some(scale) = crate::params::opt_f64(params, "resolution_scale")? {
        settings.resolution_scale = scale as f32;
    }
    if let Some(distance) = crate::params::opt_f64(params, "max_distance")? {
        settings.max_distance = distance as f32;
    }
    if let Some(bias) = crate::params::opt_f64(params, "clip_plane_bias")? {
        settings.clip_plane_bias = bias as f32;
    }
    if let Some(reduced) = crate::params::opt_bool(params, "reduced_quality")? {
        settings.reduced_quality = reduced;
    }
    if let Some(blur) = crate::params::opt_f64(params, "roughness_blur")? {
        settings.roughness_blur = blur as f32;
    }
    let settings = settings.sanitized();
    let name = crate::params::opt_str(params, "name")?
        .filter(|name| !name.is_empty())
        .unwrap_or("Planar Reflector");
    let transform = Transform {
        translation: Vec3::from_array(origin),
        rotation: rotation_from_y(normal),
        ..Transform::IDENTITY
    };
    let affine = transform.compute_affine();
    let reflector = PlanarReflector::planar(settings, half_extents);
    let entity = world
        .spawn((
            Name::new(name),
            transform,
            GlobalTransform(affine),
            PreviousGlobalTransform(affine),
            reflector,
        ))
        .id();
    Ok(json!({
        "entity": entity.to_bits(),
        "name": name,
        "origin": origin,
        "normal": normal.to_array(),
        "half_extents": half_extents.to_array(),
        "resolution_scale": settings.resolution_scale,
        "max_distance": settings.max_distance,
        "clip_plane_bias": settings.clip_plane_bias,
        "reduced_quality": settings.reduced_quality,
        "roughness_blur": settings.roughness_blur,
    }))
}

/// `render.planar_reflectors`: every entity that carries a [`PlanarReflector`], not the frame report.
#[doc(hidden)]
pub fn list_reflectors(world: &mut World, _params: &Value) -> Result<Value, RpcError> {
    register_queried(world);
    let mut rows = Vec::new();
    let mut query = world.query::<(Entity, &PlanarReflector, Option<&Name>, Option<&GlobalTransform>)>();
    for (entity, reflector, name, global) in query.iter(world) {
        let settings = reflector.reflection.planar();
        let (origin, normal) = match global {
            Some(global) => {
                let linear = regia_core::math::Mat3::from(global.0.matrix3);
                let normal = (linear.inverse().transpose() * Vec3::Y).try_normalize();
                (
                    Some(global.translation().to_array()),
                    normal.map(|n| n.to_array()),
                )
            }
            None => (None, None),
        };
        rows.push((
            entity.to_bits(),
            json!({
                "entity": entity.to_bits(),
                "name": name.map(Name::as_str),
                "origin": origin,
                "normal": normal,
                "half_extents": reflector.half_extents.to_array(),
                "kind": if settings.is_some() { "planar" } else { "screen_space" },
                "resolution_scale": settings.map(|s| s.resolution_scale),
                "max_distance": settings.map(|s| s.max_distance),
                "clip_plane_bias": settings.map(|s| s.clip_plane_bias),
                "reduced_quality": settings.map(|s| s.reduced_quality),
                "roughness_blur": settings.map(|s| s.roughness_blur),
            }),
        ));
    }
    rows.sort_by_key(|(bits, _)| *bits);
    Ok(json!({
        "reflectors": rows.into_iter().map(|(_, row)| row).collect::<Vec<_>>(),
    }))
}

/// `render.planar_reflection_debug`: the mirror composite's debug view.
#[doc(hidden)]
pub fn set_debug(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    register_reflect(world);
    let Some(mode) = crate::params::opt_str(params, "mode")? else {
        return Err(bad_mode());
    };
    let debug = match mode {
        "off" => PlanarReflectionDebug::Off,
        "texture" => PlanarReflectionDebug::Texture,
        "corner" => PlanarReflectionDebug::Corner,
        _ => return Err(bad_mode()),
    };
    world.insert_resource(debug);
    if let Some(mut renderer) = world.get_resource_mut::<RuntimeRenderer>() {
        renderer.0.set_planar_reflection_debug(debug.as_code());
    }
    Ok(json!({ "mode": debug.as_str() }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_render::{PlanarBudgetSource, PlanarReflectionBudget, PlanarReflectionSkip};

    #[test]
    fn before_any_frame_the_report_is_empty() {
        let mut world = World::new();
        let got = get(&mut world, &json!({})).expect("always answers");
        assert!(got["rows"].is_array(), "{got}");
        assert!(got["budget"]["source"].is_string(), "{got}");
    }

    #[test]
    fn rows_name_the_skip_reason_and_the_view() {
        let stats = PlanarReflectionStats {
            budget: PlanarReflectionBudget {
                max_views: 2,
                max_texels: 100,
            },
            budget_source: PlanarBudgetSource::Resource,
            reflectors: 2,
            drawn: 1,
            texels: 96 * 64,
            rows: vec![
                PlanarReflectionRow {
                    entity: 5,
                    distance: 4.0,
                    size: [96, 64],
                    skip: None,
                    view_id: Some(regia_render::planar_reflection_view_id(0)),
                    clip_from_world: Some(regia_core::glam::Mat4::IDENTITY),
                    cpu_ms: 0.5,
                    gpu_ms: 0.25,
                    error: None,
                },
                PlanarReflectionRow {
                    entity: 6,
                    distance: 300.0,
                    size: [96, 64],
                    skip: Some(PlanarReflectionSkip::TooFar),
                    view_id: None,
                    clip_from_world: None,
                    cpu_ms: 0.0,
                    gpu_ms: 0.0,
                    error: None,
                },
            ],
            ..PlanarReflectionStats::default()
        };
        let got = stats_json(&stats);
        assert_eq!(got["budget"]["source"], "resource");
        assert_eq!(got["drawn"], 1);
        assert_eq!(got["rows"][0]["drawn"], true);
        assert_eq!(got["rows"][0]["view_id"], "0xfd01000000000000");
        assert_eq!(got["rows"][0]["clip_from_world"][0], 1.0);
        assert_eq!(got["rows"][1]["drawn"], false);
        assert_eq!(got["rows"][1]["skip"], "too_far");
        assert!(got["rows"][1]["view_id"].is_null());
    }

    #[test]
    fn an_empty_add_spawns_a_horizontal_reflector() {
        let mut world = World::new();
        let got = add(&mut world, &json!({})).expect("defaults");
        assert!(got["entity"].as_u64().is_some(), "{got}");
        assert_eq!(got["normal"][1], 1.0);
        assert_eq!(got["resolution_scale"], 0.5);
        let listed = list_reflectors(&mut world, &json!({})).expect("lists");
        let rows = listed["reflectors"].as_array().expect("rows");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["kind"], "planar");
        assert_eq!(rows[0]["name"], "Planar Reflector");
    }

    #[test]
    fn a_zero_normal_and_a_bad_mode_are_refused() {
        let mut world = World::new();
        let err = add(&mut world, &json!({ "normal": [0.0, 0.0, 0.0] })).expect_err("zero normal");
        assert_eq!(
            err.data.as_ref().and_then(|d| d["code"].as_str()),
            Some("planar_reflector_bad_params")
        );
        let err = add(&mut world, &json!({ "origin": "here" })).expect_err("wrong type");
        assert_eq!(err.data.as_ref().and_then(|d| d["code"].as_str()), Some("F0002"));
        let err = set_debug(&mut world, &json!({})).expect_err("missing mode");
        assert_eq!(
            err.data.as_ref().and_then(|d| d["code"].as_str()),
            Some("planar_reflection_debug_bad_mode")
        );
        let err = set_debug(&mut world, &json!({ "mode": "nope" })).expect_err("unknown mode");
        assert_eq!(
            err.data.as_ref().and_then(|d| d["code"].as_str()),
            Some("planar_reflection_debug_bad_mode")
        );
        let got = set_debug(&mut world, &json!({ "mode": "corner" })).expect("corner");
        assert_eq!(got["mode"], "corner");
        assert_eq!(
            *world.resource::<PlanarReflectionDebug>(),
            PlanarReflectionDebug::Corner
        );
    }
}
