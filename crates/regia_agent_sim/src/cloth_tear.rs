// SPDX-License-Identifier: MPL-2.0
//! Agent-protocol methods for re-meshed and per-edge cloth tearing (`cloth.tear_get`,
//! `cloth.tear_set`; spec 55 § 2.5, ADR-17299, `book/agents/cloth-tearing.md`).

use serde_json::{Value, json};

use regia_app::prelude::*;
use regia_framework::cloth::garment::{GarmentSim, GarmentState};
use regia_physics::cloth::{ClothSet, ClothSolver, RemeshTearParams, RemeshTearStats, SoftSet, TearParams};

use crate::cloth::{bad, missing, number, refused, require_plugin, target_name, unsigned32};
use crate::cloth_garment::target_garment;
use crate::protocol::RpcError;
use crate::schema::{MethodSchema, ParamSchema, Permission};

const TARGET_PARAM: ParamSchema = ParamSchema {
    name: "target",
    kind: "object",
    required: true,
    description: "{ name } of a ClothSet solver or garment:<entity>, or { entity } of a ClothSim or GarmentSim",
};

/// Schema for `cloth.tear_get`.
pub(crate) fn tear_get_schema() -> MethodSchema {
    MethodSchema {
        name: "cloth.tear_get",
        tool: "cloth_tear_get",
        description: "Read per-edge and stress-guided re-meshed tearing parameters and cumulative counters for a cloth solver or garment.",
        params: &[TARGET_PARAM],
        result: "{ target, per_edge: null | { strain, max_per_step }, remesh: null | { enabled, toughness, max_splits_per_step, max_added_particles, min_edge_length, snap_fraction, fallback_per_edge, max_fallback_per_step }, stats: { particles, base_particles, added_particles, topology_version, remesh_splits, triangles_split, fallback_cuts, torn_links } }",
        mutating: false,
        permission: Permission::Read,
    }
}

/// Schema for `cloth.tear_set`.
pub(crate) fn tear_set_schema() -> MethodSchema {
    MethodSchema {
        name: "cloth.tear_set",
        tool: "cloth_tear_set",
        description: "Configure stress-guided re-meshed tearing and/or per-edge tearing atomically on a cloth solver or garment; pass null to disable a mode.",
        params: &[
            TARGET_PARAM,
            ParamSchema {
                name: "remesh",
                kind: "object",
                required: false,
                description: "{ enabled?, toughness?, max_splits_per_step?, max_added_particles?, min_edge_length?, snap_fraction?, fallback_per_edge?, max_fallback_per_step? } or null to disable",
            },
            ParamSchema {
                name: "per_edge",
                kind: "object",
                required: false,
                description: "{ strain?, max_per_step? } or null to disable",
            },
        ],
        result: "{ target, per_edge, remesh, stats }",
        mutating: true,
        permission: Permission::Play,
    }
}

fn per_edge_json(tear: Option<TearParams>) -> Value {
    tear.map_or(Value::Null, |t| {
        json!({
            "strain": t.strain,
            "max_per_step": t.max_per_step,
        })
    })
}

fn remesh_json(params: Option<RemeshTearParams>) -> Value {
    params.map_or(Value::Null, |p| {
        json!({
            "enabled": p.enabled,
            "toughness": p.toughness,
            "max_splits_per_step": p.max_splits_per_step,
            "max_added_particles": p.max_added_particles,
            "min_edge_length": p.min_edge_length,
            "snap_fraction": p.snap_fraction,
            "fallback_per_edge": p.fallback_per_edge,
            "max_fallback_per_step": p.max_fallback_per_step,
        })
    })
}

fn stats_json(particles: usize, stats: RemeshTearStats, torn_links: usize) -> Value {
    let base_particles = if stats.topology_version > 0 {
        stats.base_particles
    } else {
        particles
    };
    json!({
        "particles": particles,
        "base_particles": base_particles,
        "added_particles": stats.added_particles,
        "topology_version": stats.topology_version,
        "remesh_splits": stats.remesh_splits,
        "triangles_split": stats.triangles_split,
        "fallback_cuts": stats.fallback_cuts,
        "torn_links": torn_links,
    })
}

fn solver_response(name: &str, solver: &ClothSolver) -> Value {
    json!({
        "target": name,
        "per_edge": per_edge_json(solver.tuning().tear),
        "remesh": remesh_json(solver.remesh_tear()),
        "stats": stats_json(
            solver.particles().len(),
            solver.remesh_tear_stats(),
            solver.diagnostics().torn,
        ),
    })
}

fn garment_response(world: &World, entity: Entity) -> Result<Value, RpcError> {
    let name = format!("garment:{}", entity.to_bits());
    let Some(sim) = world.get::<GarmentSim>(entity) else {
        return Err(missing(
            "cloth_not_found",
            format!("entity {} has no garment", entity.to_bits()),
            "physics.cloth_inspect lists the garments",
        ));
    };
    if let Some(preview) = world.get::<GarmentState>(entity).and_then(GarmentState::preview) {
        let solver = preview.solver();
        let remesh = sim.remesh_tear.or_else(|| solver.remesh_tear());
        return Ok(json!({
            "target": name,
            "per_edge": per_edge_json(solver.tuning().tear),
            "remesh": remesh_json(remesh),
            "stats": stats_json(
                solver.particles().len(),
                solver.remesh_tear_stats(),
                solver.diagnostics().torn,
            ),
        }));
    }
    Ok(json!({
        "target": name,
        "per_edge": Value::Null,
        "remesh": remesh_json(sim.remesh_tear),
        "stats": stats_json(0, RemeshTearStats::default(), 0),
    }))
}

fn parse_remesh_patch(
    value: &Value,
    base: Option<RemeshTearParams>,
) -> Result<Option<RemeshTearParams>, RpcError> {
    match value {
        Value::Null => Ok(None),
        Value::Object(map) => {
            let mut params = base.unwrap_or_default();
            for (key, val) in map {
                match key.as_str() {
                    "enabled" => {
                        params.enabled = val
                            .as_bool()
                            .ok_or_else(|| bad("cloth_bad_param", "`remesh.enabled` must be a boolean"))?;
                    }
                    "toughness" => params.toughness = number(val, "remesh.toughness")?,
                    "max_splits_per_step" => {
                        params.max_splits_per_step = unsigned32(val, "remesh.max_splits_per_step")?;
                    }
                    "max_added_particles" => {
                        params.max_added_particles = unsigned32(val, "remesh.max_added_particles")?;
                    }
                    "min_edge_length" => {
                        params.min_edge_length = number(val, "remesh.min_edge_length")?;
                    }
                    "snap_fraction" => params.snap_fraction = number(val, "remesh.snap_fraction")?,
                    "fallback_per_edge" => {
                        params.fallback_per_edge = val.as_bool().ok_or_else(|| {
                            bad("cloth_bad_param", "`remesh.fallback_per_edge` must be a boolean")
                        })?;
                    }
                    "max_fallback_per_step" => {
                        params.max_fallback_per_step = unsigned32(val, "remesh.max_fallback_per_step")?;
                    }
                    other => {
                        return Err(bad(
                            "cloth_bad_param",
                            format!("unknown `remesh` field `{other}`"),
                        ));
                    }
                }
            }
            params.validate().map_err(|e| refused(&e))?;
            Ok(Some(params))
        }
        _ => Err(bad("cloth_bad_param", "`remesh` must be an object or null")),
    }
}

fn parse_per_edge_patch(value: &Value, base: Option<TearParams>) -> Result<Option<TearParams>, RpcError> {
    match value {
        Value::Null => Ok(None),
        Value::Object(map) => {
            let mut params = base.unwrap_or(TearParams {
                strain: 2.0,
                max_per_step: 4,
            });
            for (key, val) in map {
                match key.as_str() {
                    "strain" => params.strain = number(val, "per_edge.strain")?,
                    "max_per_step" => params.max_per_step = unsigned32(val, "per_edge.max_per_step")?,
                    other => {
                        return Err(bad(
                            "cloth_bad_param",
                            format!("unknown `per_edge` field `{other}`"),
                        ));
                    }
                }
            }
            if !params.strain.is_finite() {
                return Err(bad("cloth_non_finite", "`per_edge.strain` must be finite"));
            }
            if params.strain <= 1.0 {
                return Err(bad(
                    "cloth_bad_param",
                    "`per_edge.strain` must be greater than 1.0",
                ));
            }
            if params.max_per_step == 0 {
                return Err(bad(
                    "cloth_bad_param",
                    "`per_edge.max_per_step` must be at least 1",
                ));
            }
            Ok(Some(params))
        }
        _ => Err(bad("cloth_bad_param", "`per_edge` must be an object or null")),
    }
}

fn find_cloth_solver<'w>(world: &'w World, name: &str) -> Result<&'w ClothSolver, RpcError> {
    if let Some(solver) = world.get_resource::<ClothSet>().and_then(|set| set.get(name)) {
        return Ok(solver);
    }
    if world
        .get_resource::<SoftSet>()
        .is_some_and(|set| set.get(name).is_some())
    {
        return Err(bad(
            "cloth_bad_param",
            format!("`{name}` is a soft body; tearing applies to cloth solvers and garments only"),
        ));
    }
    Err(missing(
        "cloth_not_found",
        format!("no cloth solver named `{name}`"),
        "call physics.cloth_stats or physics.cloth_inspect without a target to list them",
    ))
}

/// `cloth.tear_get`.
pub(crate) fn cloth_tear_get(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    if let Some(entity) = target_garment(world, params) {
        return garment_response(world, entity);
    }
    require_plugin(world)?;
    let name = target_name(world, params, true)?.unwrap_or_default();
    let solver = find_cloth_solver(world, &name)?;
    Ok(solver_response(&name, solver))
}

/// `cloth.tear_set`.
pub(crate) fn cloth_tear_set(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let obj = params
        .as_object()
        .ok_or_else(|| bad("cloth_bad_param", "params must be an object"))?;
    let has_remesh = obj.contains_key("remesh");
    let has_per_edge = obj.contains_key("per_edge");
    if !has_remesh && !has_per_edge {
        return Err(bad(
            "cloth_bad_param",
            "provide at least one of `remesh` or `per_edge`",
        ));
    }

    if let Some(entity) = target_garment(world, params) {
        let current_remesh = world
            .get::<GarmentSim>(entity)
            .and_then(|sim| sim.remesh_tear)
            .or_else(|| {
                world
                    .get::<GarmentState>(entity)
                    .and_then(GarmentState::preview)
                    .and_then(|p| p.remesh_tear())
            });
        let current_per_edge = world
            .get::<GarmentState>(entity)
            .and_then(GarmentState::preview)
            .and_then(|p| p.solver().tuning().tear);
        let next_remesh = if has_remesh {
            Some(parse_remesh_patch(&obj["remesh"], current_remesh)?)
        } else {
            None
        };
        let next_per_edge = if has_per_edge {
            Some(parse_per_edge_patch(&obj["per_edge"], current_per_edge)?)
        } else {
            None
        };
        if let Some(remesh) = next_remesh {
            if let Some(mut sim) = world.get_mut::<GarmentSim>(entity) {
                sim.remesh_tear = remesh;
            }
            if let Some(mut state) = world.get_mut::<GarmentState>(entity)
                && let Some(preview) = state.preview_mut()
            {
                preview.set_remesh_tear(remesh).map_err(|e| refused(&e))?;
            }
        }
        if let Some(per_edge) = next_per_edge
            && let Some(mut state) = world.get_mut::<GarmentState>(entity)
            && let Some(preview) = state.preview_mut()
        {
            let mut tuning = *preview.solver().tuning();
            tuning.tear = per_edge;
            preview.solver_mut().set_tuning(tuning).map_err(|e| refused(&e))?;
        }
        return garment_response(world, entity);
    }

    require_plugin(world)?;
    let name = target_name(world, params, true)?.unwrap_or_default();
    let (current_remesh, mut next_tuning) = {
        let solver = find_cloth_solver(world, &name)?;
        (solver.remesh_tear(), *solver.tuning())
    };
    // Validate both patches before mutating anything.
    let next_remesh = if has_remesh {
        Some(parse_remesh_patch(&obj["remesh"], current_remesh)?)
    } else {
        None
    };
    if has_per_edge {
        next_tuning.tear = parse_per_edge_patch(&obj["per_edge"], next_tuning.tear)?;
        next_tuning.validate().map_err(|e| refused(&e))?;
    }

    let mut set = world.resource_mut::<ClothSet>();
    let solver = set.get_mut(&name).ok_or_else(|| {
        missing(
            "cloth_not_found",
            format!("no cloth solver named `{name}`"),
            "call physics.cloth_stats without a target to list them",
        )
    })?;
    if let Some(remesh) = next_remesh {
        solver.set_remesh_tear(remesh).map_err(|e| refused(&e))?;
    }
    if has_per_edge {
        solver.set_tuning(next_tuning).map_err(|e| refused(&e))?;
    }
    Ok(solver_response(&name, solver))
}
