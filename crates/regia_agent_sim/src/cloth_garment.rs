// SPDX-License-Identifier: MPL-2.0
//! Garments on characters in the `physics.cloth_*` methods (spec 55 § 11.11).
//!
//! A garment (`GarmentSim`) has its own solver and is not in the `ClothSet`. It is addressed by its entity, or by
//! the name `garment:<entity id>` that `physics.cloth_inspect` lists. This module holds what the methods of
//! [`crate::cloth`] need for that, and `physics.cloth_set_budget`.

use serde_json::{Map, Value, json};

use regia_core::math::Vec3;
use regia_ecs::prelude::*;
use regia_framework::cloth::garment::{
    GarmentLearnedUse, GarmentSim, GarmentSourceState, GarmentState, LearnedClothBackend, LearnedClothBudget,
};
use regia_physics::cloth::ClothSolver;
use regia_physics::cloth::garment::GarmentSolverChoice;
use regia_physics::cloth::garment::intersect::intersecting_pairs;
use regia_physics::cloth::preview::GarmentLevel;

use crate::cloth::{bad, finite_json, inspect_json, missing, number, unsigned32};
use crate::protocol::RpcError;
use crate::schema::{MethodSchema, ParamSchema, Permission};

/// Prefix of a garment's name; the entity id follows.
const NAME_PREFIX: &str = "garment:";
/// Most iterations per substep a caller may ask for.
const MAX_ITERATIONS: u32 = 30;
/// Most characters the learned solver may be allowed.
const MAX_CHARACTERS: u32 = 256;

fn garment_name(entity: Entity) -> String {
    format!("{NAME_PREFIX}{}", entity.to_bits())
}

/// The garment that `target` names, by entity or by `garment:<entity id>`; `None` when it names something else.
pub(crate) fn target_garment(world: &World, params: &Value) -> Option<Entity> {
    let target = params.get("target")?;
    let bits = match (target.get("name"), target.get("entity")) {
        (Some(name), _) => name.as_str()?.strip_prefix(NAME_PREFIX)?.parse::<u64>().ok()?,
        (None, entity) => entity?.as_u64()?,
    };
    let entity = Entity::try_from_bits(bits)?;
    world.get::<GarmentSim>(entity).map(|_| entity)
}

fn choice_name(choice: GarmentSolverChoice) -> &'static str {
    match choice {
        GarmentSolverChoice::Auto => "auto",
        GarmentSolverChoice::LearnedGpu => "learned_gpu",
        GarmentSolverChoice::Xpbd => "xpbd",
        GarmentSolverChoice::Skinned => "skinned",
    }
}

fn level_name(level: GarmentLevel) -> &'static str {
    match level {
        GarmentLevel::LearnedGpu => "learned_gpu",
        GarmentLevel::XpbdLod => "xpbd",
        GarmentLevel::Skinned => "skinned",
    }
}

/// Adds the solver fields to the row of a cloth or soft body, which always runs on XPBD.
pub(crate) fn add_solver_fields(row: &mut Value, solver: &ClothSolver, check_intersections: bool) {
    let Value::Object(map) = row else { return };
    let iterations = solver.config().iterations;
    let intersections = check_intersections.then(|| {
        let positions: Vec<Vec3> = solver.particles().iter().map(|p| p.position).collect();
        intersecting_pairs(&positions, solver.triangles(), std::iter::empty(), |index| {
            solver.triangle_visible(index)
        })
        .len()
    });
    let fields = json!({
        "solver": "xpbd",
        "requested_solver": "xpbd",
        "iterations": iterations,
        "iteration_budget": { "min": iterations, "max": iterations, "active": iterations },
        "fallback_level": GarmentLevel::XpbdLod.index(),
        "fallback_reason": null,
        "residual": null,
        "intersections": intersections,
        "gpu_ms": null,
        "replay_digest": format!("{:016x}", solver.state_digest()),
        "dat_enabled": false,
        "dat_truncations": 0,
        "broad_phase_refreshes": 0,
        "nan_faults": solver.health().faults,
    });
    if let Value::Object(fields) = fields {
        map.extend(fields);
    }
}

fn not_running(entity: Entity) -> RpcError {
    missing(
        "cloth_not_found",
        format!("entity {} has no garment", entity.to_bits()),
        "physics.cloth_inspect lists the garments",
    )
}

/// The asset, owner, distance and problem of a garment.
fn instance_json(entity: Entity, sim: &GarmentSim, state: &GarmentState) -> Value {
    json!({
        "entity": entity.to_bits(),
        "asset": sim.asset.name(),
        "owner": state.owner().map(Entity::to_bits),
        "distance": finite_json(state.distance()),
        "garment_lod": state.lod(),
        "visible": state.is_visible(),
        "problem": state.problem().map(|p| json!({ "code": p.code, "message": p.message })),
    })
}

/// One garment that has a solver, `None` for one that does not run.
fn garment_row(
    entity: Entity,
    sim: &GarmentSim,
    state: &GarmentState,
    slice: Option<(usize, usize)>,
    check_intersections: bool,
) -> Option<Value> {
    let preview = state.preview()?;
    let solver = preview.solver();
    let mut row = inspect_json(&garment_name(entity), "garment", solver, None, slice);
    let level = state.level();
    let learned = (level == GarmentLevel::LearnedGpu)
        .then(|| preview.learned_status())
        .flatten();
    let own = solver.config().iterations;
    let (iterations, range) = match (&learned, level) {
        (Some(status), _) => (status.iterations, status.iteration_range),
        (None, GarmentLevel::Skinned) => (0, [0, 0]),
        (None, _) => (own, [own, own]),
    };
    let dat = sim.dat.unwrap_or(preview.garment().learned_params().dat);
    let fields = json!({
        "solver": level_name(level),
        "requested_solver": choice_name(state.requested()),
        "iterations": iterations,
        "iteration_budget": { "min": range[0], "max": range[1], "active": iterations },
        "fallback_level": level.index(),
        "fallback_reason": state.fallback_reason(),
        "residual": learned.as_ref().map(|status| finite_json(status.stats.residual)),
        "intersections": check_intersections.then(|| preview.intersections().len()),
        "gpu_ms": learned.as_ref().filter(|s| s.measured).map(|s| finite_json(s.step_ms)),
        "replay_digest": format!("{:016x}", preview.replay_digest()),
        "dat_enabled": learned.is_some() && dat,
        "dat_truncations": 0,
        "broad_phase_refreshes": 0,
        "nan_faults": state.faults(),
        "instance": instance_json(entity, sim, state),
    });
    if let (Value::Object(row), Value::Object(fields)) = (&mut row, fields) {
        row.extend(fields);
    }
    Some(row)
}

/// Adds every garment, or only `only`, to `solvers`, ordered by entity id; garments that do not run go to
/// `failed`.
pub(crate) fn inspect_garments(
    world: &mut World,
    only: Option<Entity>,
    slice: Option<(usize, usize)>,
    check_intersections: bool,
    solvers: &mut Vec<Value>,
    failed: &mut Vec<Value>,
) -> Result<(), RpcError> {
    let mut garments: Vec<Entity> = world
        .query_filtered::<Entity, With<GarmentSim>>()
        .iter(world)
        .filter(|entity| only.is_none_or(|wanted| wanted == *entity))
        .collect();
    garments.sort_unstable_by_key(|entity| entity.to_bits());
    for entity in garments {
        let (Some(sim), Some(state)) = (world.get::<GarmentSim>(entity), world.get::<GarmentState>(entity))
        else {
            continue;
        };
        if let (Some(_), Some((from, _)), Some(preview)) = (only, slice, state.preview())
            && from >= preview.particle_count()
        {
            return Err(bad(
                "cloth_particle_out_of_range",
                format!("`particles.from` {from} is out of range"),
            ));
        }
        if let Some(row) = garment_row(entity, sim, state, slice, check_intersections) {
            solvers.push(row);
        } else {
            failed.push(json!({
                "entity": entity.to_bits(),
                "asset": sim.asset.name(),
                "error": state.problem().map_or("garment_not_built", |p| p.code),
                "message": state.problem().map(|p| p.message.clone()),
            }));
        }
    }
    if only.is_none() {
        for (entity, source) in world.query::<(Entity, &GarmentSourceState)>().iter(world) {
            if let Some(error) = source.error {
                failed.push(json!({ "entity": entity.to_bits(), "asset": source.asset, "error": error }));
            }
        }
    }
    Ok(())
}

/// The budget of the learned solver and what garments take of it.
#[doc(hidden)]
pub fn budget_json(world: &World) -> Value {
    let budget = world
        .get_resource::<LearnedClothBudget>()
        .copied()
        .unwrap_or_default();
    let (used, active) = world
        .get_resource::<GarmentLearnedUse>()
        .map_or((0.0, 0), |used| (used.used_gpu_ms(), used.active_characters()));
    json!({
        "max_gpu_ms": budget.max_gpu_ms,
        "used_gpu_ms": used,
        "max_learned_characters": budget.max_learned_characters,
        "active_learned_characters": active,
    })
}

/// Whether `key` of a `physics.cloth_set_params` patch is one that garments have and cloth does not.
pub(crate) fn is_garment_key(key: &str) -> bool {
    matches!(
        key,
        "solver" | "learned_iterations" | "dat" | "learned_max_distance" | "fabric"
    )
}

/// Whether the learned solver can run `sim`, as the refusal to return when it cannot.
fn check_learned(world: &World, sim: &GarmentSim) -> Result<(), RpcError> {
    let backend = world.get_resource::<LearnedClothBackend>();
    let Some(backend) = backend.filter(|backend| backend.device().is_some()) else {
        let why = backend
            .and_then(|backend| backend.refusal())
            .unwrap_or("there is no graphics device");
        return Err(bad(
            "cloth_gpu_unavailable",
            format!("the learned solver cannot run here: {why}"),
        ));
    };
    let model = sim
        .asset
        .lods()
        .iter()
        .find_map(|lod| lod.garment.as_ref()?.model());
    match model {
        None => Err(bad(
            "cloth_bad_param",
            "the garment names no trained model, which `learned_gpu` needs",
        )),
        Some(model) => match backend.model_error(model) {
            Some((code, message)) => Err(bad(code, format!("{}: {message}", model.path))),
            None => Ok(()),
        },
    }
}

/// The settings of a garment as `physics.cloth_set_params` echoes them: its own value, else the asset's.
/// `fabric` is there only when the garment has one of its own.
fn params_json(sim: &GarmentSim) -> Value {
    let cooked = sim.asset.lods().iter().find_map(|lod| lod.garment.as_ref());
    let params = cooked.map(|garment| *garment.learned_params());
    let choice = sim
        .solver
        .or_else(|| cooked.map(|garment| garment.solver_choice()))
        .unwrap_or_default();
    let mut out = json!({
        "solver": choice_name(choice),
        "learned_iterations": sim.learned_iterations.or(params.map(|p| p.iterations)),
        "dat": sim.dat.or(params.map(|p| p.dat)),
        "learned_max_distance": sim.learned_max_distance.or(params.map(|p| p.learned_max_distance)),
    });
    if !sim.fabrics.is_empty() {
        out["fabric"] = crate::cloth_fabric::to_json(&sim.fabrics);
    }
    out
}

/// `physics.cloth_set_params` on a garment. `null` gives a setting back to the asset. Everything is checked
/// before the garment changes.
pub(crate) fn set_garment_params(
    world: &mut World,
    entity: Entity,
    patch: &Map<String, Value>,
) -> Result<Value, RpcError> {
    let Some(mut sim) = world.get::<GarmentSim>(entity).cloned() else {
        return Err(not_running(entity));
    };
    let mut applied = Vec::new();
    for (key, value) in patch {
        match key.as_str() {
            "solver" => {
                sim.solver = match value.as_str() {
                    None if value.is_null() => None,
                    Some("auto") => Some(GarmentSolverChoice::Auto),
                    Some("learned_gpu") => Some(GarmentSolverChoice::LearnedGpu),
                    Some("xpbd") => Some(GarmentSolverChoice::Xpbd),
                    Some("skinned") => Some(GarmentSolverChoice::Skinned),
                    _ => {
                        return Err(bad(
                            "cloth_bad_param",
                            "`solver` is auto, learned_gpu, xpbd, skinned or null",
                        ));
                    }
                };
                if sim.solver == Some(GarmentSolverChoice::LearnedGpu) {
                    check_learned(world, &sim)?;
                }
            }
            "learned_iterations" => {
                sim.learned_iterations = if value.is_null() {
                    None
                } else {
                    let iterations = unsigned32(value, key)?;
                    if !(1..=MAX_ITERATIONS).contains(&iterations) {
                        return Err(bad(
                            "cloth_bad_param",
                            format!("`learned_iterations` must be 1 to {MAX_ITERATIONS}"),
                        ));
                    }
                    Some(iterations)
                };
            }
            "dat" => {
                sim.dat = match value {
                    Value::Null => None,
                    Value::Bool(on) => Some(*on),
                    _ => return Err(bad("cloth_bad_param", "`dat` must be true, false or null")),
                };
            }
            "learned_max_distance" => {
                sim.learned_max_distance = if value.is_null() {
                    None
                } else {
                    let distance = number(value, key)?;
                    if distance <= 0.0 {
                        return Err(bad(
                            "cloth_bad_param",
                            "`learned_max_distance` must be greater than 0",
                        ));
                    }
                    Some(distance)
                };
            }
            "fabric" => sim.fabrics = crate::cloth_fabric::read(value, sim.asset.layers())?,
            other => {
                return Err(bad(
                    "cloth_bad_param",
                    format!(
                        "`{other}` is not a garment setting: use solver, learned_iterations, dat, fabric or \
                         learned_max_distance (the garment's own file sets the rest)"
                    ),
                ));
            }
        }
        applied.push(key.clone());
    }
    let params = params_json(&sim);
    if let Some(mut current) = world.get_mut::<GarmentSim>(entity) {
        *current = sim;
    }
    Ok(json!({ "applied": applied, "params": params }))
}

/// `physics.cloth_reset` on a garment: the next fixed step puts it on the pose of its character, at rest.
pub(crate) fn reset_garment(world: &mut World, entity: Entity) -> Result<Value, RpcError> {
    let Some(mut state) = world.get_mut::<GarmentState>(entity) else {
        return Err(not_running(entity));
    };
    state.request_reset();
    let now = state.preview().map(|preview| preview.solver().state().name());
    Ok(json!({ "state": now }))
}

/// Schema of `physics.cloth_set_budget`.
pub(crate) fn budget_schema() -> MethodSchema {
    MethodSchema {
        name: "physics.cloth_set_budget",
        tool: "physics_cloth_set_budget",
        description: "Set how much GPU time per fixed step and how many characters the learned cloth solver may take; garments over the budget move to XPBD, the farthest first.",
        params: &[
            ParamSchema {
                name: "max_gpu_ms",
                kind: "number",
                required: false,
                description: "milliseconds of GPU time per fixed step for every learned garment together, at least 0; 0 turns the learned solver off",
            },
            ParamSchema {
                name: "max_learned_characters",
                kind: "integer",
                required: false,
                description: "characters whose garments may use the learned solver, 0 to 256; the nearest come first",
            },
        ],
        result: "{ max_gpu_ms, max_learned_characters, active_learned_characters, used_gpu_ms }",
        mutating: true,
        permission: Permission::Play,
    }
}

/// `physics.cloth_set_budget`: both values are checked before either is set. The counts are those of the last
/// fixed step, so a new budget shows in them one step later.
#[doc(hidden)]
pub fn cloth_set_budget(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let mut budget = world
        .get_resource::<LearnedClothBudget>()
        .copied()
        .ok_or_else(|| {
            missing(
                "cloth_plugin_missing",
                "this app has no garments",
                "add regia_framework::cloth::ClothGluePlugin",
            )
        })?;
    if let Some(value) = params.get("max_gpu_ms").filter(|v| !v.is_null()) {
        let ms = number(value, "max_gpu_ms")?;
        if ms < 0.0 {
            return Err(bad("cloth_bad_param", "`max_gpu_ms` must be at least 0"));
        }
        budget.max_gpu_ms = ms;
    }
    if let Some(value) = params.get("max_learned_characters").filter(|v| !v.is_null()) {
        let characters = unsigned32(value, "max_learned_characters")?;
        if characters > MAX_CHARACTERS {
            return Err(bad(
                "cloth_bad_param",
                format!("`max_learned_characters` must be 0 to {MAX_CHARACTERS}"),
            ));
        }
        budget.max_learned_characters = characters;
    }
    world.insert_resource(budget);
    Ok(budget_json(world))
}

#[cfg(test)]
mod tests;
