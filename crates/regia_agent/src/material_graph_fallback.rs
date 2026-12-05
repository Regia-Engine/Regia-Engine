// SPDX-License-Identifier: MPL-2.0
//! Agent methods for a material graph's fallback while its pipeline set builds
//! (`book/agents/material-graph.md`, ADR-13210): `material.graph_fallback` reads a mesh entity's
//! policy and whether its graph draws on the renderer's current target,
//! `material.set_graph_fallback` edits the policy.
//!
//! The policy belongs to the entity's material (`LabMaterial::graph_fallback`). Editing it gives
//! the entity its own copy of the material, so entities that shared the old one keep theirs.

use std::sync::Arc;

use regia_app::prelude::*;
use regia_render::{CpuMaterial, GraphFallback, MeshRenderer, RuntimeRenderer};
use serde_json::{Value, json};

use crate::protocol::RpcError;
use crate::scene::entity_from;

fn mesh_entity(world: &World, params: &Value) -> Result<Entity, RpcError> {
    let entity = entity_from(params)?;
    if world.get::<MeshRenderer>(entity).is_none() {
        return Err(RpcError::not_found(
            format!("entity {} has no MeshRenderer", entity.to_bits()),
            "a graph fallback belongs to a mesh entity's material: pick one from scene.query_entities",
        ));
    }
    Ok(entity)
}

/// The policy of one material and what it does with the material's own alpha mode.
fn policy_json(material: &CpuMaterial) -> Value {
    let alpha_mode = regia_render::hair::effective_alpha_mode(material);
    json!({
        "graph": material.surface_graph.is_some(),
        "policy": material.graph_fallback.name(),
        "alpha_mode": alpha_mode,
        "skips": material.surface_graph.is_some() && material.graph_fallback.skips(alpha_mode),
    })
}

fn parse_policy(params: &Value) -> Result<GraphFallback, RpcError> {
    match crate::params::opt_str(params, "policy")? {
        Some("auto") => Ok(GraphFallback::Auto),
        Some("standard") => Ok(GraphFallback::Standard),
        Some("skip") => Ok(GraphFallback::Skip),
        Some(other) => Err(RpcError::invalid_params(format!(
            "unknown `policy` `{other}`: use auto, standard or skip"
        ))),
        None => Err(RpcError::invalid_params(
            "`policy` (string: auto, standard or skip) is required",
        )),
    }
}

/// `material.graph_fallback { entity }`: the entity's policy, its graph's readiness on the
/// target of the renderer's last frame (`null` without a renderer) and the renderer's counts.
pub fn get(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let entity = mesh_entity(world, params)?;
    let Some(material) = world.get::<MeshRenderer>(entity).map(|r| Arc::clone(&r.material)) else {
        return Err(RpcError::not_found("mesh renderer vanished", "retry"));
    };
    let mut out = policy_json(&material);
    let (readiness, renderer) = match world.get_resource_mut::<RuntimeRenderer>() {
        Some(mut r) => {
            let state = r.0.material_graph_readiness(&material);
            let stats = r.0.material_graph_stats();
            (
                json!(state.name()),
                json!({ "fallback_draws": stats.fallback_draws, "skipped_draws": stats.skipped_draws }),
            )
        }
        None => (Value::Null, Value::Null),
    };
    if let Value::Object(map) = &mut out {
        map.insert("entity".into(), json!(entity.to_bits()));
        map.insert("readiness".into(), readiness);
        map.insert("renderer".into(), renderer);
    }
    Ok(out)
}

/// `material.set_graph_fallback { entity, policy }`: sets the policy on the entity's material
/// and returns `{ entity, before, after }` (each as in [`get`], without the readiness and the
/// renderer's counts).
pub fn set(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let entity = mesh_entity(world, params)?;
    let policy = parse_policy(params)?;
    let Some(mut renderer) = world.get_mut::<MeshRenderer>(entity) else {
        return Err(RpcError::not_found("mesh renderer vanished", "retry"));
    };
    let before = policy_json(&renderer.material);
    if renderer.material.graph_fallback != policy {
        // A new `Arc` is a new material; the entities sharing the old one are unchanged.
        let mut material = (*renderer.material).clone();
        material.graph_fallback = policy;
        renderer.material = Arc::new(material);
    }
    let after = policy_json(&renderer.material);
    Ok(json!({ "entity": entity.to_bits(), "before": before, "after": after }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_render::{ALPHA_BLEND, CpuMesh, GraphCode, LabVertex, SurfaceGraph};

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

    fn blended_graph() -> CpuMaterial {
        let code = GraphCode::surface(
            "fn material_surface(in: regia::pbr::surface::SurfaceInput) -> regia::pbr::surface::Surface { \
             return regia::pbr::surface::Surface(vec3<f32>(0.5), 0.5, 0.0, 1.0, in.world_normal, 1.0, \
             vec3<f32>(0.0), 0.0); }",
        );
        CpuMaterial {
            base_color: [0.0, 0.0, 0.0, 1.0],
            alpha_mode: ALPHA_BLEND,
            surface_graph: Some(Arc::new(SurfaceGraph::from_code(&code))),
            ..CpuMaterial::default()
        }
    }

    #[test]
    fn get_reads_the_policy_and_set_edits_a_copy() {
        let (mut world, e, shared) = world_with_mesh(blended_graph());
        let id = e.to_bits();
        let got = get(&mut world, &json!({ "entity": id })).expect("get");
        assert_eq!(got["graph"], true);
        assert_eq!(got["policy"], "auto");
        assert_eq!(got["alpha_mode"], ALPHA_BLEND);
        assert_eq!(got["skips"], true, "a blended graph draw is skipped by default");
        assert_eq!(got["readiness"], Value::Null, "no renderer");
        assert_eq!(got["renderer"], Value::Null);
        let out = set(&mut world, &json!({ "entity": id, "policy": "standard" })).expect("set");
        assert_eq!(out["before"]["policy"], "auto");
        assert_eq!(out["after"]["policy"], "standard");
        assert_eq!(out["after"]["skips"], false);
        assert_eq!(
            shared.graph_fallback,
            GraphFallback::Auto,
            "the shared material is untouched"
        );
        let held = world.get::<MeshRenderer>(e).expect("renderer").material.clone();
        assert_eq!(held.graph_fallback, GraphFallback::Standard);
        // The same policy again keeps the `Arc`.
        set(&mut world, &json!({ "entity": id, "policy": "standard" })).expect("again");
        assert!(Arc::ptr_eq(
            &held,
            &world.get::<MeshRenderer>(e).expect("renderer").material
        ));
    }

    #[test]
    fn a_material_without_a_graph_never_skips() {
        let (mut world, e, _) = world_with_mesh(CpuMaterial::default());
        let out = set(&mut world, &json!({ "entity": e.to_bits(), "policy": "skip" })).expect("set");
        assert_eq!(out["after"]["graph"], false);
        assert_eq!(out["after"]["policy"], "skip");
        assert_eq!(out["after"]["skips"], false, "nothing to wait for");
    }

    #[test]
    fn bad_params_are_rejected() {
        let (mut world, e, shared) = world_with_mesh(blended_graph());
        let id = e.to_bits();
        for bad in [
            json!({ "entity": id }),
            json!({ "entity": id, "policy": "never" }),
            json!({ "entity": id, "policy": 1 }),
        ] {
            let err = set(&mut world, &bad).expect_err("bad policy");
            assert_eq!(err.code, crate::protocol::INVALID_PARAMS, "{bad}");
        }
        assert!(Arc::ptr_eq(
            &shared,
            &world.get::<MeshRenderer>(e).expect("r").material
        ));
        assert!(get(&mut world, &json!({})).is_err());
        assert!(get(&mut world, &json!({ "entity": 4_294_967_301u64 })).is_err());
    }
}
