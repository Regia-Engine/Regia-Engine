// SPDX-License-Identifier: MPL-2.0
//! `hair.sim_get` and `hair.sim_set` (`book/agents/hair-dynamics.md`, ADR-16734): the guide
//! simulation of one entity's groom.

use regia_animation::hair_sim::{HairGuideSim, HairSimParams, MAX_HAIR_COLLIDERS};
use regia_animation::spring::ColliderShape;
use regia_app::prelude::*;
use regia_core::math::Vec3;
use regia_framework::hair::{HairBodyCollider, HairSim, HairSimInstalled, HairSimInstance};
use regia_render::MeshRenderer;
use serde_json::{Value, json};

use crate::hair::{hair_entity, number};
use crate::params::{opt_array, opt_bool, opt_u64};
use crate::protocol::{NOT_FOUND, RpcError};

/// `hair.sim_get { entity, guide? }`: settings, state and, for one guide, its points.
pub fn sim_get(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    crate::params::check_known_and_types("hair.sim_get", params, &[])?;
    let guide = opt_u64(params, "guide")?;
    let entity = hair_entity(world, params)?;
    let mut out = report(world, entity);
    if let Some(guide) = guide {
        out["points"] = json!(guide_points(world, entity, guide)?);
    }
    Ok(out)
}

/// `hair.sim_set { entity, enabled?, ..., colliders?, reset? }`: patches the settings, adding the
/// component on the first call. Nothing changes when any field is refused.
pub fn sim_set(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    crate::params::check_known_and_types("hair.sim_set", params, &[])?;
    let entity = hair_entity(world, params)?;
    crate::scene::require_not_feed_owned(world, entity)?;
    if !world.contains_resource::<HairSimInstalled>() {
        return Err(RpcError::new(
            NOT_FOUND,
            "hair_sim_not_installed",
            "this app does not run hair dynamics",
            "add regia_framework::hair::HairSimPlugin to the app",
        ));
    }
    let mut sim = world.get::<HairSim>(entity).cloned().unwrap_or_default();
    let p = &mut sim.params;
    for (field, lo, hi, slot) in [
        ("step_hz", 15.0, 240.0, &mut p.step_hz),
        ("stiffness", 0.0, 1.0, &mut p.stiffness),
        ("tip_stiffness", 0.0, 1.0, &mut p.tip_stiffness),
        ("damping", 0.0, 1.0, &mut p.damping),
        ("air_drag", 0.0, 100.0, &mut p.air_drag),
        ("hit_radius", 0.0, 0.1, &mut p.hit_radius),
        ("teleport_distance", 0.001, 1.0e6, &mut p.teleport_distance),
        ("wind_scale", 0.0, 100.0, &mut sim.wind_scale),
    ] {
        if let Some(value) = number(params, field, lo, hi)? {
            *slot = value;
        }
    }
    if let Some(v) = params.get("gravity") {
        p.gravity = vector(v, "gravity")?;
    }
    if let Some(v) = params.get("rest_down") {
        p.rest_down = vector(v, "rest_down")?;
    }
    p.validate()
        .map_err(|e| RpcError::invalid_params(e.to_string()))?;
    if let Some(v) = opt_bool(params, "enabled")? {
        sim.enabled = v;
    }
    if let Some(list) = opt_array(params, "colliders")? {
        if list.len() > MAX_HAIR_COLLIDERS {
            return Err(RpcError::invalid_params(format!(
                "`colliders` holds {} items; at most {MAX_HAIR_COLLIDERS}",
                list.len()
            )));
        }
        sim.colliders = list
            .iter()
            .map(|v| collider(world, v))
            .collect::<Result<_, _>>()?;
    }
    let reset = opt_bool(params, "reset")?.unwrap_or(false);
    if world.get::<HairSim>(entity) != Some(&sim) {
        world.entity_mut(entity).insert(sim);
    }
    if reset && let Some(mut state) = world.get_mut::<HairSimInstance>(entity) {
        state.reset();
    }
    Ok(report(world, entity))
}

fn report(world: &World, entity: Entity) -> Value {
    let sim = world.get::<HairSim>(entity);
    let state = world.get::<HairSimInstance>(entity);
    let solver = state.and_then(HairSimInstance::solver);
    let defaults = HairSimParams::default();
    let p = sim.map_or(&defaults, |s| &s.params);
    let colliders: Vec<Value> = sim
        .map_or(&[][..], |s| &s.colliders)
        .iter()
        .map(collider_json)
        .collect();
    json!({
        "entity": entity.to_bits(),
        "installed": world.contains_resource::<HairSimInstalled>(),
        "groom": world.get::<MeshRenderer>(entity).is_some_and(|m| m.material.strands.is_some()),
        "enabled": sim.is_some_and(|s| s.enabled),
        "running": solver.is_some(),
        "guides": solver.map_or(0, HairGuideSim::guide_count),
        "point_count": solver.and_then(|s| s.guide_offsets().last().copied()).unwrap_or(0),
        "steps": solver.map_or(0, HairGuideSim::steps),
        "max_deflection": solver.map_or(0.0, HairGuideSim::max_deflection),
        "step_hz": p.step_hz,
        "stiffness": p.stiffness,
        "tip_stiffness": p.tip_stiffness,
        "damping": p.damping,
        "air_drag": p.air_drag,
        "gravity": p.gravity.to_array(),
        "rest_down": p.rest_down.to_array(),
        "hit_radius": p.hit_radius,
        "teleport_distance": p.teleport_distance,
        "wind_scale": sim.map_or(1.0, |s| s.wind_scale),
        "wind": state.map_or(Vec3::ZERO, HairSimInstance::wind).to_array(),
        "colliders": colliders,
        "error": state.and_then(HairSimInstance::error).map(ToString::to_string),
    })
}

fn guide_points(world: &World, entity: Entity, guide: u64) -> Result<Vec<[f32; 3]>, RpcError> {
    let solver = world
        .get::<HairSimInstance>(entity)
        .and_then(HairSimInstance::solver)
        .ok_or_else(|| {
            RpcError::not_found(
                "the hair simulation is not running on this entity",
                "attach a groom, call hair.sim_set, then let the game run one frame",
            )
        })?;
    let offsets = solver.guide_offsets();
    let range = usize::try_from(guide)
        .ok()
        .and_then(|g| Some(*offsets.get(g)? as usize..*offsets.get(g.checked_add(1)?)? as usize))
        .ok_or_else(|| RpcError::invalid_params(format!("`guide` must be below {}", solver.guide_count())))?;
    let points = solver.local_positions();
    Ok(points[range].iter().map(|p| p.to_array()).collect())
}

fn collider_json(body: &HairBodyCollider) -> Value {
    let (radius, tail) = match body.shape {
        ColliderShape::Sphere { radius } => (radius, None),
        ColliderShape::Capsule { radius, tail } => (radius, Some(tail.to_array())),
    };
    json!({
        "entity": body.entity.map(Entity::to_bits),
        "offset": body.offset.to_array(),
        "radius": radius,
        "tail": tail,
    })
}

fn collider(world: &World, value: &Value) -> Result<HairBodyCollider, RpcError> {
    let object = value
        .as_object()
        .ok_or_else(|| RpcError::invalid_params("a collider must be {entity?, offset?, radius, tail?}"))?;
    if let Some(key) = object
        .keys()
        .find(|k| !["entity", "offset", "radius", "tail"].contains(&k.as_str()))
    {
        return Err(RpcError::invalid_params(format!(
            "a collider has no field `{key}`"
        )));
    }
    let present = |key: &str| object.get(key).filter(|v| !v.is_null());
    let entity = match present("entity") {
        None => None,
        Some(_) => {
            let entity = crate::scene::entity_from(value)?;
            if world.get_entity(entity).is_err() {
                return Err(RpcError::not_found(
                    format!("collider entity {} does not exist", entity.to_bits()),
                    "pick an entity from scene.query_entities",
                ));
            }
            Some(entity)
        }
    };
    let radius = number(value, "radius", 0.0, 1000.0)?
        .ok_or_else(|| RpcError::invalid_params("a collider needs a `radius` in meters"))?;
    let offset = present("offset").map_or(Ok(Vec3::ZERO), |v| vector(v, "offset"))?;
    let shape = match present("tail") {
        Some(v) => ColliderShape::Capsule {
            radius,
            tail: vector(v, "tail")?,
        },
        None => ColliderShape::Sphere { radius },
    };
    Ok(HairBodyCollider {
        entity,
        offset,
        shape,
    })
}

fn vector(value: &Value, field: &str) -> Result<Vec3, RpcError> {
    let read = || {
        let [x, y, z] = value.as_array()?.as_slice() else {
            return None;
        };
        let v = Vec3::new(x.as_f64()? as f32, y.as_f64()? as f32, z.as_f64()? as f32);
        (v.is_finite() && v.abs().max_element() <= 1.0e6).then_some(v)
    };
    read().ok_or_else(|| {
        RpcError::invalid_params(format!("`{field}` must be [x, y, z], each within 1000000 of 0"))
    })
}
