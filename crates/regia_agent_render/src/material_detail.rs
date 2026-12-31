// SPDX-License-Identifier: MPL-2.0
//! Agent methods for detail maps (book/agents/detail-uv.md, ADR-16444).
//!
//! `material.detail` / `material.set_detail` read and write a mesh entity's
//! [`regia_render::HardSurfaceFactors`] detail fields. The entity gets its own material copy.
//! `terrain.detail` / `terrain.set_detail` read and write the photoreal terrain fade and
//! triplanar slope on [`regia_terrain::TerrainDetailControl`]. The draw uploads that handle
//! at its next prepare.

use std::sync::Arc;

use regia_app::prelude::*;
use regia_render::{DetailUv, HardSurfaceFactors, MeshRenderer};
use regia_terrain::{TerrainDetailControl, TerrainDetailKnobs, TerrainDetailReject};
use serde_json::{Value, json};

use crate::protocol::{INVALID_PARAMS, NOT_FOUND, RpcError};
use crate::scene::entity_from;

const MESH_MODES: [&str; 3] = ["uv0", "world_xz", "mesh_uv1"];

fn reason(code: i64, regia: &str, why: &str, message: &str, hint: &str) -> RpcError {
    let mut err = RpcError::new(code, regia, message, hint);
    if let Some(Value::Object(data)) = err.data.as_mut() {
        data.insert("reason".into(), json!(why));
    }
    err
}

fn bad_number(name: &str) -> RpcError {
    reason(
        INVALID_PARAMS,
        "F0002",
        "detail_bad_number",
        &format!("`{name}` must be a finite number in range"),
        "see book/agents/detail-uv.md for each field's range",
    )
}

fn bad_pair(message: &str) -> RpcError {
    reason(
        INVALID_PARAMS,
        "F0002",
        "detail_bad_pair",
        message,
        "fade_end is at least fade_start; a pair is two finite numbers",
    )
}

fn bad_mode() -> RpcError {
    reason(
        INVALID_PARAMS,
        "F0002",
        "detail_bad_mode",
        "mode is uv0, world_xz or mesh_uv1",
        "omit mode to keep the current projection",
    )
}

fn mesh_entity(world: &World, params: &Value) -> Result<Entity, RpcError> {
    let entity = entity_from(params)?;
    if world.get::<MeshRenderer>(entity).is_none() {
        return Err(reason(
            NOT_FOUND,
            "F0003",
            "detail_no_mesh",
            &format!("entity {} has no MeshRenderer", entity.to_bits()),
            "detail maps go on a mesh entity: pick one from scene.query_entities",
        ));
    }
    Ok(entity)
}

fn finite_in(value: &Value, name: &str, min: f32, max: f32) -> Result<f32, RpcError> {
    let number = value.as_f64().ok_or_else(|| bad_number(name))?;
    if !number.is_finite() {
        return Err(bad_number(name));
    }
    let number = number as f32;
    if !number.is_finite() || !(min..=max).contains(&number) {
        return Err(bad_number(name));
    }
    Ok(number)
}

fn opt_number(params: &Value, name: &str, min: f32, max: f32) -> Result<Option<f32>, RpcError> {
    match params.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => Ok(Some(finite_in(value, name, min, max)?)),
    }
}

fn opt_pair(params: &Value, name: &str, min: f32, max: f32) -> Result<Option<[f32; 2]>, RpcError> {
    match params.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(items)) if items.len() == 2 => Ok(Some([
            finite_in(&items[0], name, min, max)?,
            finite_in(&items[1], name, min, max)?,
        ])),
        Some(_) => Err(bad_pair(&format!("`{name}` is two numbers"))),
    }
}

fn snap_right_angle(slope: f32) -> f32 {
    if (slope - std::f32::consts::FRAC_PI_2).abs() <= 1.0e-5 {
        std::f32::consts::FRAC_PI_2
    } else {
        slope
    }
}

fn mode_name(uv: DetailUv) -> &'static str {
    match uv {
        DetailUv::Uv0Scaled => "uv0",
        DetailUv::WorldXz { .. } => "world_xz",
        DetailUv::MeshUv1 => "mesh_uv1",
        _ => "uv0",
    }
}

fn origin_of(uv: DetailUv) -> Option<[f32; 2]> {
    match uv {
        DetailUv::WorldXz { origin } => Some(origin),
        _ => None,
    }
}

fn state(factors: &HardSurfaceFactors) -> Value {
    let uv = factors.detail_uv;
    json!({
        "mode": mode_name(uv),
        "origin": origin_of(uv),
        "uv_scale": factors.detail_uv_scale,
        "fade_start": factors.detail_fade_start,
        "fade_end": factors.detail_fade_end,
        "uv_scale_b": factors.detail_uv_scale_b,
        "slope_start": factors.detail_slope_start,
        "slope_width": factors.detail_slope_width,
        "height_start": factors.detail_height_start,
        "height_width": factors.detail_height_width,
        "triplanar_slope": factors.detail_triplanar_slope,
        "triplanar_width": factors.detail_triplanar_width,
        "albedo_strength": factors.detail_albedo_strength,
        "normal_strength": factors.detail_normal_strength,
        "roughness_strength": factors.detail_roughness_strength,
    })
}

/// `material.detail { entity }`.
pub fn get(world: &World, params: &Value) -> Result<Value, RpcError> {
    let entity = mesh_entity(world, params)?;
    let Some(renderer) = world.get::<MeshRenderer>(entity) else {
        return Err(reason(
            NOT_FOUND,
            "F0003",
            "detail_no_mesh",
            "mesh renderer vanished",
            "retry",
        ));
    };
    let mut out = state(&renderer.material.hard_surface);
    if let Value::Object(map) = &mut out {
        map.insert("entity".into(), json!(entity.to_bits()));
    }
    Ok(out)
}

/// `material.set_detail`: omitted fields keep their value. Returns `{ entity, before, after }`.
pub fn set(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let entity = mesh_entity(world, params)?;
    let mode = match params.get("mode") {
        None | Some(Value::Null) => None,
        Some(Value::String(name)) if MESH_MODES.contains(&name.as_str()) => Some(name.clone()),
        Some(_) => return Err(bad_mode()),
    };
    let origin = opt_pair(params, "origin", -1.0e7, 1.0e7)?;
    let uv_scale = opt_pair(params, "uv_scale", -1.0e6, 1.0e6)?;
    let uv_scale_b = opt_pair(params, "uv_scale_b", -1.0e6, 1.0e6)?;
    let fade_start = opt_number(params, "fade_start", 0.0, 1.0e6)?;
    let fade_end = opt_number(params, "fade_end", 0.0, 1.0e6)?;
    let slope_start = opt_number(params, "slope_start", 0.0, std::f32::consts::PI)?;
    let slope_width = opt_number(params, "slope_width", 0.0, std::f32::consts::PI)?;
    let height_start = opt_number(params, "height_start", -1.0e6, 1.0e6)?;
    let height_width = opt_number(params, "height_width", 0.0, 1.0e6)?;
    let triplanar_slope =
        opt_number(params, "triplanar_slope", 0.0, std::f32::consts::PI)?.map(snap_right_angle);
    let triplanar_width = opt_number(params, "triplanar_width", 0.0, std::f32::consts::PI)?;
    let albedo_strength = opt_number(params, "albedo_strength", 0.0, 8.0)?;
    let normal_strength = opt_number(params, "normal_strength", 0.0, 8.0)?;
    let roughness_strength = opt_number(params, "roughness_strength", 0.0, 8.0)?;

    let Some(mut renderer) = world.get_mut::<MeshRenderer>(entity) else {
        return Err(reason(
            NOT_FOUND,
            "F0003",
            "detail_no_mesh",
            "mesh renderer vanished",
            "retry",
        ));
    };
    let before_factors = renderer.material.hard_surface;
    let before = state(&before_factors);
    let mut next = before_factors;
    if let Some(name) = mode.as_deref() {
        next.detail_uv = match name {
            "uv0" => DetailUv::Uv0Scaled,
            "mesh_uv1" => DetailUv::MeshUv1,
            "world_xz" => {
                let origin = origin
                    .or_else(|| origin_of(before_factors.detail_uv))
                    .unwrap_or([0.0, 0.0]);
                DetailUv::WorldXz { origin }
            }
            _ => return Err(bad_mode()),
        };
    } else if let Some(origin) = origin {
        next.detail_uv = DetailUv::WorldXz { origin };
    }
    if let Some(scale) = uv_scale {
        next.detail_uv_scale = scale;
    }
    if let Some(scale) = uv_scale_b {
        next.detail_uv_scale_b = scale;
    }
    if let Some(start) = fade_start {
        next.detail_fade_start = start;
    }
    if let Some(end) = fade_end {
        next.detail_fade_end = end;
    }
    if next.detail_fade_end < next.detail_fade_start {
        return Err(bad_pair("fade_end is less than fade_start"));
    }
    if let Some(start) = slope_start {
        next.detail_slope_start = start;
    }
    if let Some(width) = slope_width {
        next.detail_slope_width = width;
    }
    if let Some(start) = height_start {
        next.detail_height_start = start;
    }
    if let Some(width) = height_width {
        next.detail_height_width = width;
    }
    if let Some(slope) = triplanar_slope {
        next.detail_triplanar_slope = slope;
    }
    if let Some(width) = triplanar_width {
        next.detail_triplanar_width = width;
    }
    if let Some(strength) = albedo_strength {
        next.detail_albedo_strength = strength;
    }
    if let Some(strength) = normal_strength {
        next.detail_normal_strength = strength;
    }
    if let Some(strength) = roughness_strength {
        next.detail_roughness_strength = strength;
    }
    if next != before_factors {
        let mut material = (*renderer.material).clone();
        material.hard_surface = next;
        renderer.material = Arc::new(material);
    }
    let after = state(&renderer.material.hard_surface);
    Ok(json!({ "entity": entity.to_bits(), "before": before, "after": after }))
}

fn terrain_handle(world: &World) -> Result<regia_terrain::TerrainDetailHandle, RpcError> {
    world
        .get_resource::<TerrainDetailControl>()
        .map(|control| control.0.clone())
        .ok_or_else(|| {
            reason(
                NOT_FOUND,
                "F0003",
                "detail_no_terrain",
                "no TerrainDetailControl resource in this app",
                "insert TerrainSharedDraw::detail_handle() or TerrainGpu::detail_handle() as TerrainDetailControl",
            )
        })
}

fn terrain_state(generation: u64, knobs: &TerrainDetailKnobs) -> Value {
    json!({
        "generation": generation,
        "fade_start": knobs.detail_fade_start,
        "fade_end": knobs.detail_fade_end,
        "triplanar_slope": knobs.triplanar_auto_slope,
    })
}

/// `terrain.detail {}`: the knobs the draw uploads, and their generation (0 until a material
/// install or an edit).
pub fn terrain_get(world: &World) -> Result<Value, RpcError> {
    let (generation, knobs) = terrain_handle(world)?.get();
    Ok(terrain_state(generation, &knobs))
}

/// `terrain.set_detail`: omitted fields keep their value. Applied at the draw's next prepare.
pub fn terrain_set(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let fade_start = opt_number(params, "fade_start", 0.0, 20000.0)?;
    let fade_end = opt_number(params, "fade_end", 0.0, 20000.0)?;
    let triplanar_slope = opt_number(params, "triplanar_slope", 0.0, std::f32::consts::FRAC_PI_2)?;
    if fade_start.is_none() && fade_end.is_none() && triplanar_slope.is_none() {
        return Err(reason(
            INVALID_PARAMS,
            "F0002",
            "detail_bad_number",
            "terrain.set_detail needs fade_start, fade_end or triplanar_slope",
            "omit a field to keep it; pass at least one",
        ));
    }
    if triplanar_slope.is_some_and(|slope| slope >= std::f32::consts::FRAC_PI_2) {
        return Err(reason(
            INVALID_PARAMS,
            "F0002",
            "detail_bad_number",
            "triplanar_slope must be below pi/2",
            "pi/2 never blends; the terrain field is strictly below that",
        ));
    }
    let handle = terrain_handle(world)?;
    let (generation, current) = handle.get();
    let before = terrain_state(generation, &current);
    let mut next = current;
    if let Some(start) = fade_start {
        next.detail_fade_start = start;
    }
    if let Some(end) = fade_end {
        next.detail_fade_end = end;
    }
    if let Some(slope) = triplanar_slope {
        next.triplanar_auto_slope = slope;
    }
    if let Err(reject) = next.check() {
        return Err(match reject {
            TerrainDetailReject::Fade => {
                bad_pair("fade distances are out of range or the end is before the start")
            }
            TerrainDetailReject::Slope => bad_number("triplanar_slope"),
        });
    }
    let generation = if next == current {
        generation
    } else {
        handle.set(next)
    };
    Ok(json!({
        "before": before,
        "after": terrain_state(generation, &next),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_render::{CpuMaterial, CpuMesh, LabVertex};

    fn world_with_mesh() -> (World, Entity, Arc<CpuMaterial>) {
        let mut world = World::new();
        let shared = Arc::new(CpuMaterial::default());
        let entity = world
            .spawn(MeshRenderer::new(
                Arc::new(CpuMesh {
                    vertices: vec![LabVertex::from_pos_normal_uv([0.0; 3], [0.0, 1.0, 0.0], [0.0; 2]); 3],
                    indices: vec![0, 1, 2],
                }),
                shared.clone(),
            ))
            .id();
        (world, entity, shared)
    }

    #[test]
    fn set_round_trips_and_leaves_a_shared_material_alone() {
        let (mut world, entity, shared) = world_with_mesh();
        let got = get(&world, &json!({ "entity": entity.to_bits() })).expect("get");
        assert_eq!(got["mode"], "uv0");
        assert_eq!(got["uv_scale_b"][0], 0.0);
        assert_eq!(
            got["triplanar_slope"].as_f64(),
            Some(f64::from(std::f32::consts::FRAC_PI_2))
        );
        let out = set(
            &mut world,
            &json!({
                "entity": entity.to_bits(),
                "mode": "world_xz",
                "origin": [-2.0, 4.0],
                "fade_start": 10.0,
                "fade_end": 30.0,
                "uv_scale_b": [0.5, 0.25],
                "slope_start": 0.4,
                "slope_width": 0.15,
                "height_start": 12.0,
                "height_width": 4.0,
                "triplanar_slope": 0.8,
                "triplanar_width": 0.2,
                "normal_strength": 1.0,
            }),
        )
        .expect("set");
        assert_eq!(out["before"]["mode"], "uv0");
        assert_eq!(out["after"]["mode"], "world_xz");
        assert_eq!(out["after"]["origin"][0], -2.0);
        assert_eq!(out["after"]["fade_end"], 30.0);
        assert_eq!(out["after"]["uv_scale_b"][1], 0.25);
        assert_eq!(shared.hard_surface.detail_uv, DetailUv::Uv0Scaled);
        let owned = &world.get::<MeshRenderer>(entity).expect("renderer").material;
        assert!(matches!(owned.hard_surface.detail_uv, DetailUv::WorldXz { .. }));
        assert_eq!(owned.hard_surface.detail_normal_strength, 1.0);
        // Just inside the snap band, so the stored slope is exactly π/2.
        let near_right_angle = std::f32::consts::FRAC_PI_2 - 1.0e-6;
        set(
            &mut world,
            &json!({ "entity": entity.to_bits(), "triplanar_slope": near_right_angle }),
        )
        .expect("snap");
        let held = world
            .get::<MeshRenderer>(entity)
            .expect("renderer")
            .material
            .clone();
        assert_eq!(
            held.hard_surface.detail_triplanar_slope,
            std::f32::consts::FRAC_PI_2
        );
        set(
            &mut world,
            &json!({ "entity": entity.to_bits(), "triplanar_slope": near_right_angle }),
        )
        .expect("again");
        assert!(Arc::ptr_eq(
            &held,
            &world.get::<MeshRenderer>(entity).expect("renderer").material
        ));
    }

    #[test]
    fn bad_mesh_params_change_nothing() {
        let (mut world, entity, _) = world_with_mesh();
        assert_eq!(
            set(
                &mut world,
                &json!({ "entity": entity.to_bits(), "mode": "atlas" })
            )
            .expect_err("mode")
            .data
            .expect("data")["reason"],
            "detail_bad_mode"
        );
        assert_eq!(
            set(
                &mut world,
                &json!({ "entity": entity.to_bits(), "fade_start": 40.0, "fade_end": 10.0 })
            )
            .expect_err("fade")
            .data
            .expect("data")["reason"],
            "detail_bad_pair"
        );
        assert!(get(&world, &json!({})).is_err());
        assert_eq!(
            get(&world, &json!({ "entity": 4_294_967_301u64 }))
                .expect_err("missing")
                .data
                .expect("data")["reason"],
            "detail_no_mesh"
        );
        assert_eq!(
            world
                .get::<MeshRenderer>(entity)
                .expect("renderer")
                .material
                .hard_surface
                .detail_fade_start,
            0.0
        );
    }

    #[test]
    fn terrain_detail_round_trips_on_the_control() {
        let mut world = World::new();
        assert_eq!(
            terrain_get(&world).expect_err("missing").data.expect("data")["reason"],
            "detail_no_terrain"
        );
        world.insert_resource(TerrainDetailControl::default());
        let got = terrain_get(&world).expect("get");
        assert_eq!(got["generation"], 0);
        assert_eq!(got["fade_start"], 60.0);
        let out = terrain_set(
            &mut world,
            &json!({ "fade_start": 12.0, "fade_end": 80.0, "triplanar_slope": 0.9 }),
        )
        .expect("set");
        assert_eq!(out["before"]["generation"], 0);
        assert_eq!(out["after"]["generation"], 1);
        assert_eq!(out["after"]["fade_start"], 12.0);
        // 0.9 is not an exact f32. JSON writes the f32's exact value.
        assert_eq!(out["after"]["triplanar_slope"].as_f64(), Some(f64::from(0.9f32)));
        assert!(terrain_set(&mut world, &json!({})).is_err());
        assert!(terrain_set(&mut world, &json!({ "fade_end": 4.0 })).is_err());
        assert_eq!(terrain_get(&world).expect("still")["fade_end"], 80.0);
    }
}
