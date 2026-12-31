// SPDX-License-Identifier: MPL-2.0
//! External foliage force sources and blowdown state on the agent protocol (ADR-15928,
//! `book/agents/foliage-blowdown.md`):
//!
//! - `foliage.add_force_source` (play): registers a `downwash_cone` or `shock_front` external
//!   force source in [`FoliageForceSources`] (inserting the resource if missing), optionally
//!   attached to a moving `follow_entity`.
//! - `foliage.remove_force_source` (play): removes an active external force source by `id`.
//! - `foliage.force_sources` (read): lists all active external force sources with their live
//!   world positions, parameters, and derived physical values (rotor radius, induced speed,
//!   expanding shock ring radius).
//! - `foliage.blowdown_state` (read): reads bend, permanent lean, flattening, felling, and
//!   fracture state for a single ECS plant entity or across ECS plants and [`BlowdownForest`].

use regia_app::prelude::*;
use regia_framework::foliage_breaks::{
    FOLIAGE_FRACTURE_LOG_LEN, FoliageBlowdownTotals, FoliageFractureEvent, FoliageFractureLog,
};
use regia_render::foliage_dynamics::blowdown::{
    BlowdownForest, DEFAULT_DOWNWASH_HALF_ANGLE_RAD, DEFAULT_SHOCK_DECAY_SHAPE, DEFAULT_SHOCK_DURATION_S,
    DEFAULT_SHOCK_FALLOFF_EXPONENT, DEFAULT_SHOCK_REFERENCE_DISTANCE_M, FoliageBlowdownState,
    FoliageForceKind, FoliageForceSourceEntry, FoliageForceSources, MAX_FOLIAGE_FORCE_SOURCES,
};
use regia_render::foliage_dynamics::system::{FoliageClock, FoliageDynamicsRuntime};
use regia_scene::GlobalTransform;
use serde_json::{Map, Value, json};

use crate::protocol::{self, RpcError};

/// Maximum instances returned by one `foliage.blowdown_state` call.
const MAX_STATE_LIMIT: usize = 512;

/// Default instances returned by `foliage.blowdown_state` when `limit` is omitted.
const DEFAULT_STATE_LIMIT: usize = 64;

/// Fracture events returned by `foliage.blowdown_state` when `events_limit` is omitted.
const DEFAULT_EVENTS_LIMIT: usize = 16;

fn bad(param: &str, expected: &str) -> RpcError {
    RpcError::wrong_type(param, expected)
}

fn object<'a>(params: &'a Value, empty: &'a Map<String, Value>) -> Result<&'a Map<String, Value>, RpcError> {
    match params {
        Value::Object(map) => Ok(map),
        Value::Null => Ok(empty),
        _ => Err(RpcError::invalid_params("params must be an object")),
    }
}

fn check_allowed_keys(map: &Map<String, Value>, allowed: &[&str]) -> Result<(), RpcError> {
    if let Some(unknown) = map.keys().find(|k| !allowed.contains(&k.as_str())) {
        return Err(bad(unknown, &format!("one of {}", allowed.join(", "))));
    }
    Ok(())
}

fn req_f32_range(map: &Map<String, Value>, key: &str, min: f64, max: f64) -> Result<f32, RpcError> {
    match map.get(key).and_then(Value::as_f64) {
        Some(v) if v.is_finite() && v >= min && v <= max => Ok(v as f32),
        _ => Err(bad(key, &format!("a finite number in {min}..={max}"))),
    }
}

fn opt_f32_range(
    map: &Map<String, Value>,
    key: &str,
    min: f64,
    max: f64,
    default: f32,
) -> Result<f32, RpcError> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(v) => match v.as_f64() {
            Some(x) if x.is_finite() && x >= min && x <= max => Ok(x as f32),
            _ => Err(bad(key, &format!("a finite number in {min}..={max}"))),
        },
    }
}

/// A number that is finite as an `f32`: a larger double would become infinite in the cast.
fn finite_f32(value: &Value) -> Option<f32> {
    value.as_f64().map(|v| v as f32).filter(|v| v.is_finite())
}

fn opt_vec3(map: &Map<String, Value>, key: &str) -> Result<Option<[f32; 3]>, RpcError> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(arr)) if arr.len() == 3 => {
            let mut out = [0.0f32; 3];
            for (slot, item) in out.iter_mut().zip(arr) {
                *slot = finite_f32(item).ok_or_else(|| bad(key, "an array of 3 finite numbers"))?;
            }
            Ok(Some(out))
        }
        Some(_) => Err(bad(key, "an array of 3 finite numbers")),
    }
}

fn opt_center_xz(map: &Map<String, Value>, key: &str) -> Result<Option<[f32; 2]>, RpcError> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(arr)) if arr.len() == 2 || arr.len() == 3 => {
            let x = finite_f32(&arr[0]).ok_or_else(|| bad(key, "[x, z] or [x, y, z] finite numbers"))?;
            let z = finite_f32(&arr[arr.len() - 1])
                .ok_or_else(|| bad(key, "[x, z] or [x, y, z] finite numbers"))?;
            Ok(Some([x, z]))
        }
        Some(_) => Err(bad(key, "[x, z] or [x, y, z] finite numbers")),
    }
}

fn opt_entity(map: &Map<String, Value>, key: &str) -> Result<Option<Entity>, RpcError> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_u64()
            .and_then(Entity::try_from_bits)
            .map(Some)
            .ok_or_else(|| bad(key, "an entity id")),
    }
}

fn opt_bool(map: &Map<String, Value>, key: &str, default: bool) -> Result<bool, RpcError> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(Value::Bool(b)) => Ok(*b),
        Some(_) => Err(bad(key, "a boolean")),
    }
}

fn source_json(entry: &FoliageForceSourceEntry, tick: u64, hz: f32) -> Value {
    let (kind_name, params, derived) = match entry.kind {
        FoliageForceKind::DownwashCone {
            thrust_n,
            rotor_radius_m,
            cone_half_angle_rad,
            axis,
            max_range_m,
            ground_y,
        } => {
            let eff_r = FoliageForceKind::effective_rotor_radius(thrust_n, rotor_radius_m);
            let vi = FoliageForceKind::downwash_induced_velocity(thrust_n, rotor_radius_m);
            let range = FoliageForceKind::effective_downwash_range(thrust_n, rotor_radius_m, max_range_m);
            (
                "downwash_cone",
                json!({
                    "thrust_n": thrust_n,
                    "rotor_radius_m": rotor_radius_m,
                    "cone_half_angle_rad": cone_half_angle_rad,
                    "axis": axis,
                    "max_range_m": max_range_m,
                    "ground_y": ground_y,
                }),
                json!({
                    "effective_rotor_radius_m": eff_r,
                    "induced_velocity_m_per_s": vi,
                    "effective_max_range_m": range,
                }),
            )
        }
        FoliageForceKind::ShockFront {
            front_speed_m_per_s,
            peak_overpressure_pa,
            reference_distance_m,
            falloff_exponent,
            duration_s,
            decay_shape,
            max_radius_m,
            start_tick,
        } => {
            let eff_max = FoliageForceKind::effective_shock_max_radius(
                peak_overpressure_pa,
                reference_distance_m,
                falloff_exponent,
                max_radius_m,
            );
            let elapsed_s = if tick >= start_tick {
                ((tick - start_tick) as f64 / f64::from(hz.max(1.0))) as f32
            } else {
                0.0
            };
            let front = FoliageForceKind::decaying_front(
                front_speed_m_per_s,
                peak_overpressure_pa,
                reference_distance_m,
            );
            let (outer_r, inner_r) =
                FoliageForceKind::shock_band(front.as_ref(), front_speed_m_per_s, elapsed_s, duration_s);
            let front_r = outer_r.min(eff_max);
            let active = tick >= start_tick && inner_r <= eff_max;
            (
                "shock_front",
                json!({
                    "front_speed_m_per_s": front_speed_m_per_s,
                    "peak_overpressure_pa": peak_overpressure_pa,
                    "reference_distance_m": reference_distance_m,
                    "falloff_exponent": falloff_exponent,
                    "duration_s": duration_s,
                    "decay_shape": decay_shape,
                    "max_radius_m": max_radius_m,
                    "start_tick": start_tick,
                }),
                json!({
                    "effective_max_radius_m": eff_max,
                    "front_radius_m": front_r,
                    "inner_radius_m": inner_r,
                    "active": active,
                }),
            )
        }
    };
    json!({
        "id": entry.id,
        "kind": kind_name,
        "position": entry.position,
        "follow_entity": entry.follow_entity.map(Entity::to_bits),
        "orient_with_entity": entry.orient_with_entity,
        "enabled": entry.enabled,
        "from_component": entry.from_component,
        "params": params,
        "derived": derived,
    })
}

/// `foliage.add_force_source` (play, ADR-15928): registers a downwash cone or radial shock front.
#[doc(hidden)]
pub fn add_force_source(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let empty = Map::new();
    let map = object(params, &empty)?;
    let Some(kind_str) = map.get("kind").and_then(Value::as_str) else {
        return Err(bad("kind", "\"downwash_cone\" or \"shock_front\""));
    };

    let follow_entity = opt_entity(map, "follow_entity")?;
    let follow_pose = follow_entity.and_then(|e| {
        world.get::<GlobalTransform>(e).map(|gt| {
            let (_, rot, pos) = gt.0.to_scale_rotation_translation();
            (pos.to_array(), rot)
        })
    });
    let position = match opt_vec3(map, "position")? {
        Some(p) => p,
        None => match follow_pose {
            Some((pos, _)) => pos,
            None => {
                return Err(bad(
                    "position",
                    "[x, y, z] finite numbers (or provide a live follow_entity)",
                ));
            }
        },
    };
    let orient_with_entity = opt_bool(map, "orient_with_entity", follow_entity.is_some())?;
    let clock = world.get_resource::<FoliageClock>().copied().unwrap_or_default();
    let hz = if clock.hz.is_finite() && clock.hz > 0.0 {
        clock.hz
    } else {
        60.0
    };

    let kind = match kind_str {
        "downwash_cone" => {
            check_allowed_keys(
                map,
                &[
                    "kind",
                    "position",
                    "follow_entity",
                    "orient_with_entity",
                    "thrust_n",
                    "rotor_radius_m",
                    "cone_half_angle_rad",
                    "axis",
                    "max_range_m",
                    "ground_y",
                ],
            )?;
            let thrust_n = req_f32_range(map, "thrust_n", 1.0e-3, 1.0e8)?;
            let rotor_radius_m = opt_f32_range(map, "rotor_radius_m", 0.0, 200.0, 0.0)?;
            let cone_half_angle_rad = opt_f32_range(
                map,
                "cone_half_angle_rad",
                0.01,
                1.2,
                DEFAULT_DOWNWASH_HALF_ANGLE_RAD,
            )?;
            let axis = match opt_vec3(map, "axis")? {
                Some(a) => {
                    // In `f64`: the squares of a long `f32` axis overflow an `f32`.
                    let a = a.map(f64::from);
                    let l2 = a[0] * a[0] + a[1] * a[1] + a[2] * a[2];
                    if l2 < 1.0e-10 {
                        return Err(bad("axis", "a non-zero [x, y, z] vector"));
                    }
                    let inv = 1.0 / l2.sqrt();
                    a.map(|v| (v * inv) as f32)
                }
                None => [0.0, -1.0, 0.0],
            };
            let max_range_m = opt_f32_range(map, "max_range_m", 0.0, 2_000.0, 0.0)?;
            let ground_y = opt_f32_range(map, "ground_y", -10_000.0, 10_000.0, 0.0)?;
            FoliageForceKind::DownwashCone {
                thrust_n,
                rotor_radius_m,
                cone_half_angle_rad,
                axis,
                max_range_m,
                ground_y,
            }
        }
        "shock_front" => {
            check_allowed_keys(
                map,
                &[
                    "kind",
                    "position",
                    "follow_entity",
                    "orient_with_entity",
                    "front_speed_m_per_s",
                    "peak_overpressure_pa",
                    "reference_distance_m",
                    "falloff_exponent",
                    "duration_s",
                    "decay_shape",
                    "max_radius_m",
                    "start_tick",
                ],
            )?;
            // 0 is the decaying front of the blast the reference overpressure names (ADR-17526).
            let front_speed_m_per_s = match req_f32_range(map, "front_speed_m_per_s", 0.0, 10_000.0)? {
                0.0 => 0.0,
                _ => req_f32_range(map, "front_speed_m_per_s", 1.0, 10_000.0)?,
            };
            let peak_overpressure_pa = req_f32_range(map, "peak_overpressure_pa", 1.0, 1.0e8)?;
            let reference_distance_m = opt_f32_range(
                map,
                "reference_distance_m",
                1.0,
                10_000.0,
                DEFAULT_SHOCK_REFERENCE_DISTANCE_M,
            )?;
            let falloff_exponent =
                opt_f32_range(map, "falloff_exponent", 0.1, 5.0, DEFAULT_SHOCK_FALLOFF_EXPONENT)?;
            let duration_s = opt_f32_range(map, "duration_s", 0.01, 60.0, DEFAULT_SHOCK_DURATION_S)?;
            let decay_shape = opt_f32_range(map, "decay_shape", 0.0, 10.0, DEFAULT_SHOCK_DECAY_SHAPE)?;
            let max_radius_m = opt_f32_range(map, "max_radius_m", 0.0, 50_000.0, 0.0)?;
            let start_tick = match map.get("start_tick") {
                None | Some(Value::Null) => clock.tick,
                Some(v) => v
                    .as_u64()
                    .ok_or_else(|| bad("start_tick", "a non-negative integer tick"))?,
            };
            FoliageForceKind::ShockFront {
                front_speed_m_per_s,
                peak_overpressure_pa,
                reference_distance_m,
                falloff_exponent,
                duration_s,
                decay_shape,
                max_radius_m,
                start_tick,
            }
        }
        _ => return Err(bad("kind", "\"downwash_cone\" or \"shock_front\"")),
    };

    if !world.contains_resource::<FoliageForceSources>() {
        world.insert_resource(FoliageForceSources::default());
    }
    let (id, entry, active_count) = {
        let mut sources = world.resource_mut::<FoliageForceSources>();
        let Some(id) = sources.add(position, kind, follow_entity) else {
            return Err(RpcError::new(
                protocol::INVALID_PARAMS,
                "foliage_force_source_limit",
                format!(
                    "foliage.add_force_source: at most {MAX_FOLIAGE_FORCE_SOURCES} active sources are allowed"
                ),
                "remove an existing source with foliage.remove_force_source (book/agents/foliage-blowdown.md)",
            ));
        };
        let Some(entry_mut) = sources.get_mut(id) else {
            return Err(RpcError::internal("inserted force source missing"));
        };
        entry_mut.orient_with_entity = orient_with_entity;
        let entry = *entry_mut;
        (id, entry, sources.len())
    };
    // Mirror immediately into FoliageDynamicsRuntime when present so same-tick reads see it.
    let snapshot = world.resource::<FoliageForceSources>().clone();
    if let Some(mut rt) = world.get_resource_mut::<FoliageDynamicsRuntime>() {
        rt.set_active_forces(snapshot);
    }

    Ok(json!({
        "id": id,
        "active_count": active_count,
        "source": source_json(&entry, clock.tick, hz),
    }))
}

/// `foliage.remove_force_source { id }` (play, ADR-15928): removes an external force source.
#[doc(hidden)]
pub fn remove_force_source(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let empty = Map::new();
    let map = object(params, &empty)?;
    check_allowed_keys(map, &["id"])?;
    let id = map
        .get("id")
        .and_then(Value::as_u64)
        .filter(|&v| v > 0)
        .ok_or_else(|| bad("id", "a positive integer force source id"))?;

    let Some(mut sources) = world.get_resource_mut::<FoliageForceSources>() else {
        return Err(RpcError::not_found(
            "no FoliageForceSources resource in this app",
            "add a source with foliage.add_force_source or add FoliageDynamicsPlugin \
             (book/agents/foliage-blowdown.md)",
        ));
    };
    if !sources.remove(id) {
        return Err(RpcError::new(
            protocol::NOT_FOUND,
            "foliage_unknown_force_source",
            format!("foliage.remove_force_source: no active source with id {id}"),
            "call foliage.force_sources to list active ids (book/agents/foliage-blowdown.md)",
        ));
    }
    let active_count = sources.len();
    let snapshot = sources.clone();
    if let Some(mut rt) = world.get_resource_mut::<FoliageDynamicsRuntime>() {
        rt.set_active_forces(snapshot);
    }
    Ok(json!({
        "id": id,
        "removed": true,
        "active_count": active_count,
    }))
}

/// `foliage.force_sources` (read, ADR-15928): lists all active external foliage force sources.
#[doc(hidden)]
pub fn force_sources(world: &World, params: &Value) -> Result<Value, RpcError> {
    let empty = Map::new();
    let map = object(params, &empty)?;
    check_allowed_keys(map, &[])?;
    let clock = world.get_resource::<FoliageClock>().copied().unwrap_or_default();
    let hz = if clock.hz.is_finite() && clock.hz > 0.0 {
        clock.hz
    } else {
        60.0
    };
    let sources_ref = world.get_resource::<FoliageForceSources>().or_else(|| {
        world
            .get_resource::<FoliageDynamicsRuntime>()
            .map(|r| r.active_forces())
    });
    let Some(sources) = sources_ref else {
        return Err(RpcError::not_found(
            "no FoliageForceSources resource in this app",
            "add FoliageDynamicsPlugin or call foliage.add_force_source (book/agents/foliage-blowdown.md)",
        ));
    };
    let list: Vec<Value> = sources.iter().map(|e| source_json(e, clock.tick, hz)).collect();
    Ok(json!({
        "count": list.len(),
        "max_sources": MAX_FOLIAGE_FORCE_SOURCES,
        "tick": clock.tick,
        "hz": hz,
        "sources": list,
    }))
}

fn plant_blowdown_json(
    entity: Entity,
    key: u64,
    species: &str,
    position: Option<[f32; 3]>,
    state: &FoliageBlowdownState,
) -> Value {
    json!({
        "entity": entity.to_bits(),
        "key": key,
        "species": species,
        "position": position,
        "current_bend_rad": state.current_bend_rad,
        "lean_xz": state.root_lean_xz,
        "lean_angle_rad": state.lean_angle_rad(),
        "lean_direction_xz": state.lean_direction_xz(),
        "flatten": state.flatten,
        "felled": state.felled,
        "trunk_fractured": state.trunk_fractured,
        "fracture_joints": state.fracture_joints,
        "fractured_bones": state.fractured_bones,
        "peak_stress_ratio": state.peak_stress_ratio,
        "damaged": state.is_damaged(),
    })
}

/// One tree-break event with the field names of [`FoliageFractureEvent`]
/// (`book/agents/film-contracts.md`).
fn fracture_event_json(event: &FoliageFractureEvent) -> Value {
    json!({
        "entity": event.entity.map(Entity::to_bits),
        "forest_instance": event.forest_instance,
        "instance_key": event.instance_key,
        "bone": event.bone,
        "is_trunk": event.is_trunk,
        "position": event.position,
        "size_m": event.size_m,
        "mass_kg": event.mass_kg,
        "species": event.species,
        "direction": event.direction,
        "overload": event.overload,
        "tick": event.tick,
        "seed": event.seed,
    })
}

/// `foliage.blowdown_state` (read, ADR-15928): reads bend, lean, flattening, felling, and fracture
/// state across skeletal ECS plants and [`BlowdownForest`], and the latest tree-break events.
#[doc(hidden)]
pub fn blowdown_state(world: &World, params: &Value) -> Result<Value, RpcError> {
    let empty = Map::new();
    let map = object(params, &empty)?;
    check_allowed_keys(
        map,
        &[
            "entity",
            "center",
            "radius_m",
            "damaged_only",
            "limit",
            "events_limit",
        ],
    )?;

    let target_entity = opt_entity(map, "entity")?;
    let center = opt_center_xz(map, "center")?;
    let radius_m = match map.get("radius_m") {
        None | Some(Value::Null) => None,
        Some(v) => match v.as_f64() {
            Some(r) if r.is_finite() && r > 0.0 && r <= 100_000.0 => Some(r as f32),
            _ => return Err(bad("radius_m", "a finite number in (0, 100000]")),
        },
    };
    let damaged_only = opt_bool(map, "damaged_only", false)?;
    let limit = match map.get("limit") {
        None | Some(Value::Null) => DEFAULT_STATE_LIMIT,
        Some(v) => match v.as_u64() {
            Some(n) if (1..=MAX_STATE_LIMIT as u64).contains(&n) => n as usize,
            _ => return Err(bad("limit", &format!("an integer in 1..={MAX_STATE_LIMIT}"))),
        },
    };
    let events_limit = match map.get("events_limit") {
        None | Some(Value::Null) => DEFAULT_EVENTS_LIMIT,
        Some(v) => match v.as_u64() {
            Some(n) if n <= FOLIAGE_FRACTURE_LOG_LEN as u64 => n as usize,
            _ => {
                return Err(bad(
                    "events_limit",
                    &format!("an integer in 0..={FOLIAGE_FRACTURE_LOG_LEN}"),
                ));
            }
        },
    };

    let rt = world.get_resource::<FoliageDynamicsRuntime>();
    let forest = world.get_resource::<BlowdownForest>();
    if rt.is_none() && forest.is_none() {
        return Err(RpcError::not_found(
            "no FoliageDynamicsRuntime or BlowdownForest resource in this app",
            "add FoliageDynamicsPlugin or insert BlowdownForest (book/agents/foliage-blowdown.md)",
        ));
    }

    let clock = world.get_resource::<FoliageClock>().copied().unwrap_or_default();
    let active_sources = world.get_resource::<FoliageForceSources>().map_or_else(
        || rt.map_or(0, |r| r.active_forces().len()),
        FoliageForceSources::len,
    );

    let in_filter = |pos: [f32; 3]| -> bool {
        match (center, radius_m) {
            (Some(c), Some(r)) => {
                let dx = pos[0] - c[0];
                let dz = pos[2] - c[1];
                dx * dx + dz * dz <= r * r
            }
            _ => true,
        }
    };

    let mut plants_json: Vec<Value> = Vec::new();
    let plant_count: usize;
    if let Some(target) = target_entity {
        let from_rt = rt.and_then(|r| {
            r.plant_blowdown(target).map(|st| {
                let key = r.plant_key(target).unwrap_or(0);
                let species = r
                    .blowdown_states()
                    .into_iter()
                    .find(|(e, ..)| *e == target)
                    .map_or_else(|| "unknown".to_owned(), |(_, _, sp, _)| sp);
                (key, species, st.clone())
            })
        });
        let found = from_rt.or_else(|| {
            world
                .get::<FoliageBlowdownState>(target)
                .map(|st| (0u64, "unknown".to_owned(), st.clone()))
        });
        let Some((key, species, state)) = found else {
            return Err(RpcError::new(
                protocol::INVALID_PARAMS,
                "foliage_not_a_plant",
                format!(
                    "foliage.blowdown_state: entity {} is not a foliage dynamics plant",
                    target.to_bits()
                ),
                "attach FoliageDynamics and FoliagePlantModel and step the runtime (book/agents/foliage-blowdown.md)",
            ));
        };
        let pos = world
            .get::<GlobalTransform>(target)
            .map(|gt| gt.translation().to_array());
        plants_json.push(plant_blowdown_json(target, key, &species, pos, &state));
        plant_count = 1;
    } else if let Some(rt) = rt {
        let all = rt.blowdown_states();
        plant_count = all.len();
        for (entity, key, species, state) in all {
            if damaged_only && !state.is_damaged() {
                continue;
            }
            let pos = world
                .get::<GlobalTransform>(entity)
                .map(|gt| gt.translation().to_array());
            if let Some(p) = pos
                && !in_filter(p)
            {
                continue;
            }
            plants_json.push(plant_blowdown_json(entity, key, &species, pos, &state));
            if plants_json.len() >= limit {
                break;
            }
        }
    } else {
        plant_count = 0;
    }

    let forest_json = if let Some(forest) = forest {
        let summary = forest.summary();
        let mut instances = Vec::new();
        for i in 0..forest.len() {
            if instances.len() >= limit {
                break;
            }
            let Some(inst) = forest.instance_state(i) else {
                continue;
            };
            let damaged = inst.lean_angle_rad() > 1.0e-5
                || inst.flatten > 1.0e-5
                || inst.felled
                || inst.fracture != regia_render::foliage_dynamics::blowdown::ForestFractureKind::Intact;
            if damaged_only && !damaged {
                continue;
            }
            if !in_filter(inst.position) {
                continue;
            }
            instances.push(json!({
                "index": inst.index,
                "key": inst.key,
                "species": inst.species,
                "position": inst.position,
                "scale": inst.scale,
                "current_bend_rad": inst.current_bend_rad,
                "lean_xz": inst.lean_xz,
                "lean_angle_rad": inst.lean_angle_rad(),
                "lean_direction_xz": inst.lean_direction_xz(),
                "flatten": inst.flatten,
                "felled": inst.felled,
                "fracture": inst.fracture.as_str(),
                "fracture_tick": inst.fracture_tick,
                "peak_stress_ratio": inst.peak_stress_ratio,
            }));
        }
        json!({
            "instance_count": forest.len(),
            "ticks": forest.ticks(),
            "total_fractures": forest.total_fractures(),
            "state_digest": forest.state_digest(),
            "summary": {
                "total": summary.total,
                "leaned": summary.leaned,
                "flattened": summary.flattened,
                "felled": summary.felled,
                "limb_fractured": summary.limb_fractured,
                "trunk_fractured": summary.trunk_fractured,
            },
            "instances": instances,
        })
    } else {
        Value::Null
    };

    let totals_json = world
        .get_resource::<FoliageBlowdownTotals>()
        .map_or(Value::Null, |t| {
            json!({
                "fractures_emitted": t.fractures_emitted,
                "debris_budget_dropped": t.debris_budget_dropped,
                "forest_debris_spawned": t.forest_debris_spawned,
                "audio_fx_sent": t.audio_fx_sent,
            })
        });

    let recent_events: Vec<Value> = world
        .get_resource::<FoliageFractureLog>()
        .map(|log| log.latest(events_limit).map(fracture_event_json).collect())
        .unwrap_or_default();

    Ok(json!({
        "tick": clock.tick,
        "recent_events": recent_events,
        "active_force_sources": active_sources,
        "plant_count": plant_count,
        "plants": plants_json,
        "forest": forest_json,
        "totals": totals_json,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_render::foliage_dynamics::blowdown::BlowdownSpecies;

    fn code(err: &RpcError) -> String {
        err.data
            .as_ref()
            .and_then(|d| d.get("code"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    }

    #[test]
    fn add_list_and_remove_force_sources_round_trip_and_contracts() {
        let mut world = World::new();
        let err = force_sources(&world, &json!({})).expect_err("missing resource");
        assert_eq!(code(&err), "F0003");
        crate::contract::assert_listed("foliage.force_sources", &code(&err));

        let added_dw = add_force_source(
            &mut world,
            &json!({
                "kind": "downwash_cone",
                "position": [0.0, 12.0, 0.0],
                "thrust_n": 10000.0
            }),
        )
        .expect("add downwash");
        crate::contract::assert_result_named("foliage.add_force_source", &added_dw);
        let dw_id = added_dw["id"].as_u64().expect("id");
        assert!(
            added_dw["source"]["derived"]["effective_rotor_radius_m"]
                .as_f64()
                .expect("r")
                > 1.0
        );
        assert!(
            added_dw["source"]["derived"]["induced_velocity_m_per_s"]
                .as_f64()
                .expect("vi")
                > 10.0
        );

        let added_shock = add_force_source(
            &mut world,
            &json!({
                "kind": "shock_front",
                "position": [0.0, 0.0, 0.0],
                "front_speed_m_per_s": 343.0,
                "peak_overpressure_pa": 350000.0,
                "duration_s": 0.8
            }),
        )
        .expect("add shock");
        crate::contract::assert_result_named("foliage.add_force_source", &added_shock);

        let listed = force_sources(&world, &json!({})).expect("list");
        crate::contract::assert_result_named("foliage.force_sources", &listed);
        assert_eq!(listed["count"], 2);

        let removed = remove_force_source(&mut world, &json!({ "id": dw_id })).expect("remove");
        crate::contract::assert_result_named("foliage.remove_force_source", &removed);
        assert_eq!(removed["removed"], true);
        assert_eq!(removed["active_count"], 1);

        let missing = remove_force_source(&mut world, &json!({ "id": dw_id })).expect_err("already removed");
        assert_eq!(code(&missing), "foliage_unknown_force_source");
        crate::contract::assert_listed("foliage.remove_force_source", &code(&missing));
    }

    #[test]
    fn add_force_source_enforces_limit_and_validation() {
        let mut world = World::new();
        let bad_kind = add_force_source(&mut world, &json!({ "kind": "tornado", "position": [0, 0, 0] }))
            .expect_err("bad kind");
        assert_eq!(code(&bad_kind), "F0002");

        // 0 is the decaying front of the named overpressure; a speed between 0 and 1, or none, is refused.
        let shock = |speed: Value| {
            json!({
                "kind": "shock_front",
                "position": [0.0, 0.0, 0.0],
                "front_speed_m_per_s": speed,
                "peak_overpressure_pa": 350_000.0
            })
        };
        for bad in [
            json!(0.5),
            json!(-1.0),
            json!(20_000.0),
            json!("fast"),
            Value::Null,
        ] {
            let err = add_force_source(&mut world, &shock(bad)).expect_err("front speed");
            assert_eq!(code(&err), "F0002");
        }
        let decaying = add_force_source(&mut world, &shock(json!(0))).expect("decaying front");
        remove_force_source(&mut world, &json!({ "id": decaying["id"] })).expect("remove");

        for i in 0..MAX_FOLIAGE_FORCE_SOURCES {
            add_force_source(
                &mut world,
                &json!({
                    "kind": "downwash_cone",
                    "position": [i as f32, 10.0, 0.0],
                    "thrust_n": 2000.0
                }),
            )
            .expect("within limit");
        }
        let over = add_force_source(
            &mut world,
            &json!({
                "kind": "downwash_cone",
                "position": [0.0, 10.0, 0.0],
                "thrust_n": 2000.0
            }),
        )
        .expect_err("limit");
        assert_eq!(code(&over), "foliage_force_source_limit");
        crate::contract::assert_listed("foliage.add_force_source", &code(&over));
    }

    #[test]
    fn blowdown_state_reads_forest_after_shock_front() {
        let mut world = World::new();
        let err = blowdown_state(&world, &json!({})).expect_err("missing");
        assert_eq!(code(&err), "F0003");
        crate::contract::assert_listed("foliage.blowdown_state", &code(&err));

        let mut forest = BlowdownForest::new(42);
        let conifer = forest.add_species(BlowdownSpecies::from_preset("conifer", 18.0, 0.24));
        let grass = forest.add_species(BlowdownSpecies::from_preset("grass_clump", 0.5, 0.008));
        forest.add_instance(conifer, [400.0, 0.0, 0.0], 1.0);
        forest.add_instance(grass, [400.0, 0.0, 20.0], 1.0);
        world.insert_resource(forest);

        add_force_source(
            &mut world,
            &json!({
                "kind": "shock_front",
                "position": [0.0, 0.0, 0.0],
                "front_speed_m_per_s": 343.0,
                "peak_overpressure_pa": 380000.0,
                "duration_s": 0.8,
                "start_tick": 0
            }),
        )
        .expect("shock");
        let sources = world.resource::<FoliageForceSources>().clone();
        {
            let mut f = world.resource_mut::<BlowdownForest>();
            for tick in 0..160 {
                let _ = f.step(tick, 60.0, [0.0, 0.0], &sources);
            }
        }
        let state = blowdown_state(&world, &json!({ "damaged_only": true, "limit": 16 })).expect("state");
        crate::contract::assert_result_named("foliage.blowdown_state", &state);
        assert_eq!(state["forest"]["instance_count"], 2);
        assert!(
            state["forest"]["summary"]["flattened"].as_u64().expect("flat") >= 1
                || state["forest"]["summary"]["felled"].as_u64().expect("felled") >= 1
                || state["forest"]["summary"]["trunk_fractured"]
                    .as_u64()
                    .expect("snap")
                    >= 1,
            "shock front should damage forest instances: {state}"
        );
    }

    #[test]
    fn blowdown_state_lists_the_newest_fracture_events_oldest_first() {
        let mut world = World::new();
        world.insert_resource(BlowdownForest::new(42));
        let mut log = FoliageFractureLog::default();
        for tick in 0..20u64 {
            log.push(FoliageFractureEvent {
                entity: None,
                forest_instance: Some(7),
                instance_key: 11,
                bone: 0,
                is_trunk: true,
                position: [1.0, 2.0, 3.0],
                size_m: 0.4,
                mass_kg: 120.0,
                species: "conifer".to_owned(),
                direction: [0.0, 1.0, 0.0],
                overload: 0.0,
                tick,
                seed: tick + 1,
            });
        }
        world.insert_resource(log);
        let ticks = |params: Value| {
            let state = blowdown_state(&world, &params).expect("state");
            crate::contract::assert_result_named("foliage.blowdown_state", &state);
            let events = state["recent_events"].as_array().expect("events").clone();
            events
                .iter()
                .map(|e| e["tick"].as_u64().expect("tick"))
                .collect::<Vec<_>>()
        };
        assert_eq!(ticks(json!({})), (4..20).collect::<Vec<_>>(), "16 by default");
        assert_eq!(ticks(json!({"events_limit": 2})), [18, 19]);
        assert!(ticks(json!({"events_limit": 0})).is_empty());
        assert!(blowdown_state(&world, &json!({"events_limit": 257})).is_err());
    }

    /// A number that is finite as a double but not as a float is refused, and an axis is
    /// normalized whatever its length.
    #[test]
    fn vectors_that_overflow_a_float_are_refused() {
        let mut world = World::new();
        let add = |world: &mut World, position: Value, axis: Value| {
            add_force_source(
                world,
                &json!({ "kind": "downwash_cone", "position": position, "axis": axis, "thrust_n": 1000.0 }),
            )
        };
        add(&mut world, json!([1.0e300, 0.0, 0.0]), json!([0.0, -1.0, 0.0])).expect_err("position");
        add(&mut world, json!([0.0, 0.0, 0.0]), json!([0.0, -1.0e300, 0.0])).expect_err("axis");
        let long = add(&mut world, json!([0.0, 0.0, 0.0]), json!([0.0, -1.0e30, 0.0])).expect("adds");
        assert_eq!(
            long["source"]["params"]["axis"],
            json!([0.0, -1.0, 0.0]),
            "{long}"
        );
    }
}
