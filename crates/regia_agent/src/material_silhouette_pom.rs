// SPDX-License-Identifier: MPL-2.0
//! Agent methods for silhouette POM (`book/agents/silhouette-pom.md`, ADR-16683):
//! `material.silhouette_pom` reads a mesh entity's relief, `material.set_silhouette_pom` edits it.
//!
//! The factors belong to the entity's material (`HardSurfaceFactors`). Editing them gives the
//! entity its own copy of the material, so entities that shared the old one keep theirs.

use std::sync::Arc;

use regia_app::prelude::*;
use regia_render::{CpuMaterial, MeshCurvature, MeshRenderer};
use serde_json::{Value, json};

use crate::params::{opt_bool, opt_f64};
use crate::protocol::RpcError;
use crate::scene::entity_from;

fn mesh_entity(world: &World, params: &Value) -> Result<Entity, RpcError> {
    let entity = entity_from(params)?;
    if world.get::<MeshRenderer>(entity).is_none() {
        return Err(RpcError::not_found(
            format!("entity {} has no MeshRenderer", entity.to_bits()),
            "silhouette POM goes on a mesh entity: pick one from scene.query_entities",
        ));
    }
    Ok(entity)
}

/// Why the stored factors do not displace (`null` when they can).
fn unsupported(material: &CpuMaterial) -> Value {
    if material.hair.enabled {
        json!("hair")
    } else if material.surface_graph.is_some() {
        json!("material_graph")
    } else {
        Value::Null
    }
}

fn finite(name: &str, value: Option<f64>, current: f32) -> Result<f32, RpcError> {
    match value {
        None => Ok(current),
        Some(v) if v.is_finite() => Ok(v as f32),
        Some(_) => Err(RpcError::invalid_params(format!(
            "`{name}` must be a finite number"
        ))),
    }
}

fn state_json(
    material: &CpuMaterial,
    profile_on: Option<bool>,
    curvature_vertices: usize,
    vertex_count: usize,
) -> Value {
    let hs = material.hard_surface;
    let reason = unsupported(material);
    let profile = profile_on.unwrap_or(false);
    let active = reason.is_null() && hs.pom_scale > 1.0e-5 && (hs.pom_opt_in || profile);
    let has_curvature = curvature_vertices > 0 && curvature_vertices == vertex_count;
    let curved_active = active && has_curvature;
    let profile_enabled = match profile_on {
        Some(on) => Value::Bool(on),
        None => Value::Null,
    };
    json!({
        "scale": hs.pom_scale,
        "min_steps": hs.pom_min_steps,
        "max_steps": hs.pom_max_steps,
        "fade_start": hs.pom_fade_start,
        "fade_end": hs.pom_fade_end,
        "opt_in": hs.pom_opt_in,
        "clip_mask": hs.pom_clip_mask,
        "active": active,
        "has_curvature": has_curvature,
        "curvature_vertices": curvature_vertices,
        "curved_active": curved_active,
        "profile_enabled": profile_enabled,
        "unsupported": reason,
    })
}

fn curvature_len(world: &World, entity: Entity) -> usize {
    world.get::<MeshCurvature>(entity).map_or(0, |c| c.0.len())
}

fn fit_entity_curvature(mesh: &regia_render::CpuMesh) -> Vec<[f32; 2]> {
    let positions: Vec<[f32; 3]> = mesh.vertices.iter().map(|v| v.position).collect();
    let normals: Vec<[f32; 3]> = mesh.vertices.iter().map(|v| v.normal).collect();
    let tangents: Vec<[f32; 4]> = mesh.vertices.iter().map(|v| v.tangent).collect();
    regia_asset::compute_vertex_curvatures(&positions, &normals, &tangents, &mesh.indices)
}

fn profile_on(world: &World) -> Option<bool> {
    world
        .get_resource::<regia_render::RenderSettings>()
        .map(|settings| settings.quality().silhouette_pom)
}

/// `material.silhouette_pom { entity }`: the relief factors, curvature status and whether they displace.
pub fn get(world: &World, params: &Value) -> Result<Value, RpcError> {
    let entity = mesh_entity(world, params)?;
    let Some(renderer) = world.get::<MeshRenderer>(entity) else {
        return Err(RpcError::not_found("mesh renderer vanished", "retry"));
    };
    let mut out = state_json(
        &renderer.material,
        profile_on(world),
        curvature_len(world, entity),
        renderer.mesh.vertices.len(),
    );
    if let Value::Object(map) = &mut out {
        map.insert("entity".into(), json!(entity.to_bits()));
    }
    Ok(out)
}

/// `material.set_silhouette_pom`: edits the relief factors and optional curved-silhouette
/// `CURVATURE` stream, returning `{ entity, before, after }`.
///
/// Omitted fields keep their value. `scale` is at least 0. Step counts are in `1..=16`.
/// `fade_end` below 0 turns the distance fade off. Setting `compute_curvature: true` fits
/// per-vertex `CURVATURE` from the entity's mesh normals and attaches [`MeshCurvature`]; setting
/// `compute_curvature: false` clears [`MeshCurvature`] so the mesh uses the flat Part A path.
pub fn set(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let entity = mesh_entity(world, params)?;
    let profile = profile_on(world);
    let before_curv = curvature_len(world, entity);
    let (current, vertex_count, before, mesh_arc) = {
        let Some(renderer) = world.get::<MeshRenderer>(entity) else {
            return Err(RpcError::not_found("mesh renderer vanished", "retry"));
        };
        let vc = renderer.mesh.vertices.len();
        (
            renderer.material.hard_surface,
            vc,
            state_json(&renderer.material, profile, before_curv, vc),
            Arc::clone(&renderer.mesh),
        )
    };
    let scale = finite("scale", opt_f64(params, "scale")?, current.pom_scale)?;
    let min_steps = finite("min_steps", opt_f64(params, "min_steps")?, current.pom_min_steps)?;
    let max_steps = finite("max_steps", opt_f64(params, "max_steps")?, current.pom_max_steps)?;
    let fade_start = finite(
        "fade_start",
        opt_f64(params, "fade_start")?,
        current.pom_fade_start,
    )?;
    let fade_end = finite("fade_end", opt_f64(params, "fade_end")?, current.pom_fade_end)?;
    let opt_in = opt_bool(params, "opt_in")?.unwrap_or(current.pom_opt_in);
    let clip_mask = opt_bool(params, "clip_mask")?.unwrap_or(current.pom_clip_mask);
    let compute_curvature = opt_bool(params, "compute_curvature")?;
    if scale < 0.0 {
        return Err(RpcError::invalid_params("`scale` must be at least 0"));
    }
    if !(1.0..=16.0).contains(&min_steps) || !(1.0..=16.0).contains(&max_steps) || min_steps > max_steps {
        return Err(RpcError::invalid_params(
            "`min_steps` and `max_steps` must be in 1..=16, and min_steps must not exceed max_steps",
        ));
    }
    let changed = scale != current.pom_scale
        || min_steps != current.pom_min_steps
        || max_steps != current.pom_max_steps
        || fade_start != current.pom_fade_start
        || fade_end != current.pom_fade_end
        || opt_in != current.pom_opt_in
        || clip_mask != current.pom_clip_mask;
    if changed && let Some(mut renderer) = world.get_mut::<MeshRenderer>(entity) {
        let mut material = (*renderer.material).clone();
        material.hard_surface.pom_scale = scale;
        material.hard_surface.pom_min_steps = min_steps;
        material.hard_surface.pom_max_steps = max_steps;
        material.hard_surface.pom_fade_start = fade_start;
        material.hard_surface.pom_fade_end = fade_end;
        material.hard_surface.pom_opt_in = opt_in;
        material.hard_surface.pom_clip_mask = clip_mask;
        renderer.material = Arc::new(material);
    }
    match compute_curvature {
        Some(true) => {
            let fitted = fit_entity_curvature(&mesh_arc);
            world.entity_mut(entity).insert(MeshCurvature(Arc::new(fitted)));
        }
        Some(false) => {
            world.entity_mut(entity).remove::<MeshCurvature>();
        }
        None => {}
    }
    let after_curv = curvature_len(world, entity);
    let after = match world.get::<MeshRenderer>(entity) {
        Some(renderer) => state_json(&renderer.material, profile, after_curv, vertex_count),
        None => return Err(RpcError::not_found("mesh renderer vanished", "retry")),
    };
    Ok(json!({ "entity": entity.to_bits(), "before": before, "after": after }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_render::{CpuMesh, LabVertex};

    fn world_with_mesh(material: CpuMaterial) -> (World, Entity, Arc<CpuMaterial>) {
        let mut world = World::new();
        let shared = Arc::new(material);
        let vertices = vec![LabVertex::from_pos_normal_uv([0.0; 3], [0.0, 1.0, 0.0], [0.0; 2]); 3];
        let entity = world
            .spawn(MeshRenderer::new(
                Arc::new(CpuMesh {
                    vertices,
                    indices: vec![0, 1, 2],
                }),
                shared.clone(),
            ))
            .id();
        (world, entity, shared)
    }

    #[test]
    fn set_edits_a_copy_and_reads_back() {
        let (mut world, entity, shared) = world_with_mesh(CpuMaterial::default());
        let params = json!({
            "entity": entity.to_bits(),
            "scale": 0.04,
            "min_steps": 8,
            "max_steps": 16,
            "fade_start": 6.0,
            "fade_end": -1.0,
            "opt_in": true,
            "clip_mask": true,
        });
        let out = set(&mut world, &params).expect("set");
        assert_eq!(out["before"]["active"], false);
        assert_eq!(out["after"]["active"], true);
        assert_eq!(out["after"]["clip_mask"], true);
        assert_eq!(out["after"]["fade_end"], -1.0);
        assert_eq!(
            shared.hard_surface.pom_scale, 0.0,
            "the shared material is untouched"
        );
        let read = get(&world, &json!({ "entity": entity.to_bits() })).expect("get");
        assert_eq!(read["opt_in"], true);
        assert_eq!(read["unsupported"], Value::Null);
        assert_eq!(read["profile_enabled"], Value::Null);
        assert_eq!(read["has_curvature"], false);
        assert_eq!(read["curved_active"], false);

        // Fitting curvature attaches `MeshCurvature` and marks `curved_active`; clearing restores flat Part A.
        let fit = set(
            &mut world,
            &json!({ "entity": entity.to_bits(), "compute_curvature": true }),
        )
        .expect("fit curvature");
        assert_eq!(fit["before"]["has_curvature"], false);
        assert_eq!(fit["after"]["has_curvature"], true);
        assert_eq!(fit["after"]["curvature_vertices"], 3);
        assert_eq!(fit["after"]["curved_active"], true);

        let cleared = set(
            &mut world,
            &json!({ "entity": entity.to_bits(), "compute_curvature": false }),
        )
        .expect("clear curvature");
        assert_eq!(cleared["after"]["has_curvature"], false);
        assert_eq!(cleared["after"]["curved_active"], false);
    }

    #[test]
    fn hair_is_unsupported_and_bad_values_are_refused() {
        let mut hairy = CpuMaterial::default();
        hairy.hair.enabled = true;
        let (mut world, entity, _) = world_with_mesh(hairy);
        let read = get(&world, &json!({ "entity": entity.to_bits() })).expect("get");
        assert_eq!(read["unsupported"], "hair");
        assert_eq!(read["active"], false);
        let bad = json!({ "entity": entity.to_bits(), "min_steps": 0 });
        let err = set(&mut world, &bad).expect_err("steps");
        let text = format!("{err:?}");
        assert!(
            text.contains("F0002") || text.to_ascii_lowercase().contains("invalid"),
            "{text}"
        );
        assert!(get(&world, &json!({ "entity": 12345 })).is_err());
    }
}
