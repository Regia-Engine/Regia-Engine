// SPDX-License-Identifier: MPL-2.0
//! Agent-protocol surface for physics scene queries (specs/15 § 3, specs/23 § 3):
//! `physics.raycast`, `physics.overlap` and `physics.closest_point` run against the live
//! rapier world (`physics.teleport` moves a body without sweeping, ADR-7233), so agents can verify where things landed, who is inside a volume, and
//! what a point is near — without driving gameplay. `physics.stats` reports the world's
//! counts (awake/sleeping bodies, contacts, joints, the last step's cost) and a state
//! digest for determinism checks (ADR-870).
//!
//! Every handler degrades gracefully when `PhysicsPlugin` is not installed (`NOT_FOUND`
//! with a hint naming the plugin), so the protocol surface stays uniform across apps.
//! Handlers are plain functions over `&mut World`; tests drive them without a server.

use regia_app::prelude::*;
use serde_json::{Value, json};

use crate::protocol::RpcError;

/// Extracts a 3-component vector (`[x, y, z]`, or `{x, y, z}`) from `params[field]`.
#[doc(hidden)]
pub fn vec3_param(params: &Value, field: &str) -> Result<regia_core::math::Vec3, RpcError> {
    let value = params
        .get(field)
        .ok_or_else(|| RpcError::invalid_params(format!("`{field}` ([x, y, z]) is required")))?;
    let components = match value {
        Value::Array(items) if items.len() == 3 => {
            let mut out = [0.0f64; 3];
            for (i, item) in items.iter().enumerate() {
                out[i] = item
                    .as_f64()
                    .ok_or_else(|| RpcError::invalid_params(format!("`{field}` must be three numbers")))?;
            }
            out
        }
        Value::Object(map) => {
            let g = |k: &str| map.get(k).and_then(Value::as_f64);
            let invalid = || RpcError::invalid_params(format!("`{field}` must be three numbers"));
            [
                g("x").ok_or_else(invalid)?,
                g("y").ok_or_else(invalid)?,
                g("z").ok_or_else(invalid)?,
            ]
        }
        _ => {
            return Err(RpcError::invalid_params(format!("`{field}` must be [x, y, z]")));
        }
    };
    let v = regia_core::math::Vec3::new(components[0] as f32, components[1] as f32, components[2] as f32);
    // A JSON number past f32's range becomes infinity here (and NaN in the queries).
    if !v.is_finite() {
        return Err(RpcError::invalid_params(format!(
            "`{field}` must be three finite numbers within f32 range"
        )));
    }
    Ok(v)
}

/// Extracts an optional positive-number parameter with a default.
pub(crate) fn distance_param(params: &Value, field: &str, default: f32) -> Result<f32, RpcError> {
    match params.get(field) {
        None => Ok(default),
        Some(value) => {
            let n = value
                .as_f64()
                .ok_or_else(|| RpcError::invalid_params(format!("`{field}` must be a number")))?;
            if !((n as f32).is_finite() && (n as f32) > 0.0) {
                return Err(RpcError::invalid_params(format!(
                    "`{field}` must be a positive, finite number"
                )));
            }
            Ok(n as f32)
        }
    }
}

/// Extracts a required positive dimension using the distance parameter's numeric checks.
fn required_distance_param(params: &Value, field: &str) -> Result<f32, RpcError> {
    if params.get(field).is_none() {
        return Err(RpcError::invalid_params(format!("`{field}` is required")));
    }
    distance_param(params, field, 0.0)
}

/// Builds the [`regia_physics::WorldQueries`] over the app's physics world, or the
/// `NOT_FOUND` error naming the plugin when there is none.
#[doc(hidden)]
pub fn queries(world: &mut World) -> Result<regia_physics::WorldQueries<'_>, RpcError> {
    if world.get_resource::<regia_physics::PhysicsWorld>().is_none() {
        return Err(RpcError::not_found(
            "no PhysicsWorld in this app",
            "add regia_physics::PhysicsPlugin so physics queries have a world to run against",
        ));
    }
    Ok(regia_physics::WorldQueries {
        world: world.resource::<regia_physics::PhysicsWorld>(),
        layers: world.get_resource::<regia_physics::PhysicsLayers>(),
    })
}

/// The optional `geometry` param: `"simple"` (the default) tests each collider's own shape,
/// `"complex"` its query shape where it has one (ADR-14719).
fn geometry_param(params: &Value) -> Result<regia_physics::QueryGeometry, RpcError> {
    match params.get("geometry") {
        None | Some(Value::Null) => Ok(regia_physics::QueryGeometry::Simple),
        Some(value) => match value.as_str() {
            Some("simple") => Ok(regia_physics::QueryGeometry::Simple),
            Some("complex") => Ok(regia_physics::QueryGeometry::Complex),
            _ => Err(RpcError::invalid_params(
                "`geometry` must be \"simple\" or \"complex\"",
            )),
        },
    }
}

/// Whether a hit on `entity` under `geometry` was tested against a complex query shape.
fn used_complex(
    q: &regia_physics::WorldQueries<'_>,
    geometry: regia_physics::QueryGeometry,
    entity: Entity,
) -> bool {
    geometry == regia_physics::QueryGeometry::Complex && q.world.has_query_shape(entity)
}

/// One ray hit as JSON (entity bits, point, normal, distance, whether the complex query shape
/// answered).
fn ray_hit_json(hit: regia_physics::RayHit, used_complex: bool) -> Value {
    json!({
        "entity": hit.entity.to_bits(),
        "point": [hit.point.x, hit.point.y, hit.point.z],
        "normal": [hit.normal.x, hit.normal.y, hit.normal.z],
        "distance": hit.distance,
        "used_complex": used_complex,
    })
}

/// `physics.raycast`: cast a ray through the physics world.
///
/// Returns the closest hit, or every hit sorted by distance with `all: true`. Sensors are
/// skipped with `exclude_sensors: true` (the default). `geometry: "complex"` tests query shapes
/// where colliders have them; each hit reports `used_complex`.
pub fn raycast(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let origin = vec3_param(params, "origin")?;
    let direction = vec3_param(params, "direction")?;
    if direction.length_squared() < f32::MIN_POSITIVE {
        return Err(RpcError::invalid_params("`direction` must not be zero"));
    }
    let max_distance = distance_param(params, "max_distance", 100.0)?;
    let all = crate::params::opt_bool(params, "all")?.unwrap_or(false);
    let exclude_sensors = crate::params::opt_bool(params, "exclude_sensors")?.unwrap_or(true);
    let geometry = geometry_param(params)?;
    let mut filter = regia_physics::QueryFilter::new().geometry(geometry);
    if exclude_sensors {
        filter = filter.exclude_sensors();
    }

    let q = queries(world)?;
    let hit_json = |hit: regia_physics::RayHit| ray_hit_json(hit, used_complex(&q, geometry, hit.entity));
    if all {
        let hits: Vec<Value> = q
            .raycast_all(origin, direction, max_distance, filter)
            .into_iter()
            .map(hit_json)
            .collect();
        let count = hits.len();
        return Ok(json!({ "hits": hits, "count": count }));
    }
    let hit = q.raycast(origin, direction, max_distance, filter);
    let count = usize::from(hit.is_some());
    Ok(json!({
        "hit": hit.map(hit_json),
        "count": count,
    }))
}

/// Builds a [`regia_physics::ColliderShape`] from `{kind: "box"|"sphere"|"capsule", ...}`.
pub(crate) fn shape_from_params(value: &Value) -> Result<regia_physics::ColliderShape, RpcError> {
    use regia_core::math::Vec3;
    use regia_physics::ColliderShape;
    let kind = value
        .get("kind")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::invalid_params("`shape.kind` (box | sphere | capsule) is required"))?;
    match kind {
        "box" => {
            let half = vec3_param(value, "half_extents")?;
            if half.cmple(Vec3::ZERO).any() || !half.cmpge(Vec3::splat(f32::MIN_POSITIVE)).all() {
                return Err(RpcError::invalid_params("`half_extents` must be positive"));
            }
            Ok(ColliderShape::Box { half_extents: half })
        }
        "sphere" => {
            let radius = required_distance_param(value, "radius")?;
            Ok(ColliderShape::Sphere { radius })
        }
        "capsule" => {
            let half_height = required_distance_param(value, "half_height")?;
            let radius = required_distance_param(value, "radius")?;
            Ok(ColliderShape::Capsule {
                half_height,
                radius,
                axis: regia_physics::ShapeAxis::Y,
            })
        }
        other => Err(RpcError::invalid_params(format!(
            "unknown shape kind {other:?} (box | sphere | capsule)"
        ))),
    }
}

/// `physics.overlap`: every entity whose collider intersects a query shape at `position`.
/// `geometry: "complex"` tests query shapes where colliders have them; `used_complex` lists
/// the entities whose query shape answered.
pub fn overlap(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let shape_value = params.get("shape").ok_or_else(|| {
        RpcError::invalid_params("`shape` ({kind: \"box\"|\"sphere\"|\"capsule\", ...}) is required")
    })?;
    let shape = shape_from_params(shape_value)?;
    let position = vec3_param(params, "position")?;
    let exclude_sensors = crate::params::opt_bool(params, "exclude_sensors")?.unwrap_or(false);
    let geometry = geometry_param(params)?;
    let mut filter = regia_physics::QueryFilter::new().geometry(geometry);
    if exclude_sensors {
        filter = filter.exclude_sensors();
    }
    let pose = regia_scene::Transform::from_translation(position);

    let q = queries(world)?;
    let found = q.overlap(&shape, pose, filter);
    let mut entities: Vec<u64> = found.iter().map(|e| e.to_bits()).collect();
    let mut complex: Vec<u64> = found
        .iter()
        .filter(|&&e| used_complex(&q, geometry, e))
        .map(|e| e.to_bits())
        .collect();
    // Broadphase order shifts when bodies are added; ids are stable.
    entities.sort_unstable();
    complex.sort_unstable();
    let count = entities.len();
    Ok(json!({ "entities": entities, "count": count, "used_complex": complex }))
}

/// `physics.closest_point`: the collider nearest to `point` within `max_distance`.
/// `geometry: "complex"` tests query shapes where colliders have them.
pub fn closest_point(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let point = vec3_param(params, "point")?;
    let max_distance = distance_param(params, "max_distance", f32::INFINITY)?;
    let geometry = geometry_param(params)?;
    let q = queries(world)?;
    let result = q.closest_point(
        point,
        max_distance,
        regia_physics::QueryFilter::new().geometry(geometry),
    );
    let Some(hit) = result else {
        return Ok(json!({ "hit": null }));
    };
    Ok(json!({
        "hit": {
            "entity": hit.entity.to_bits(),
            "point": [hit.point.x, hit.point.y, hit.point.z],
            "is_inside": hit.is_inside,
            "normal": [hit.normal.x, hit.normal.y, hit.normal.z],
            "distance": hit.distance,
            "used_complex": used_complex(&q, geometry, hit.entity),
        }
    }))
}

/// `physics.teleport`: moves a rigid body to `position` (and `rotation`) on the next fixed step
/// without sweeping the way there, keeping or clearing its velocity (`regia_physics::teleport`,
/// ADR-7233). `F0003` when the entity does not exist or has no `RigidBody`.
pub fn teleport(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let bits = params
        .get("entity")
        .ok_or_else(|| {
            RpcError::invalid_params("`entity` (a body's id from scene.query_entities) is required")
        })?
        .as_u64()
        .ok_or_else(|| RpcError::invalid_params("`entity` must be an entity id"))?;
    let entity = Entity::try_from_bits(bits)
        .ok_or_else(|| RpcError::invalid_params(format!("{bits} is not an entity id")))?;
    let position = vec3_param(params, "position")?;
    let velocity = match params.get("velocity") {
        None | Some(Value::Null) => regia_physics::TeleportVelocity::Keep,
        Some(value) => value
            .as_str()
            .and_then(regia_physics::TeleportVelocity::parse)
            .ok_or_else(|| RpcError::invalid_params("`velocity` must be \"keep\" or \"clear\""))?,
    };
    let Some(current) = world.get::<regia_scene::Transform>(entity).copied() else {
        return Err(RpcError::not_found(
            format!("entity {bits} does not exist or has no Transform"),
            "list bodies with scene.query_entities { with: [\"RigidBody\"] }",
        ));
    };
    let rotation = match params.get("rotation") {
        None | Some(Value::Null) => current.rotation,
        Some(Value::Array(items)) if items.len() == 4 => {
            let mut q = [0.0f32; 4];
            for (slot, item) in q.iter_mut().zip(items) {
                *slot = item
                    .as_f64()
                    .ok_or_else(|| RpcError::invalid_params("`rotation` must be four numbers [x, y, z, w]"))?
                    as f32;
            }
            let q = regia_core::math::Quat::from_array(q);
            if !q.is_finite() || q.length_squared() < 1e-12 {
                return Err(RpcError::invalid_params(
                    "`rotation` must be a finite, non-zero quaternion [x, y, z, w]",
                ));
            }
            q.normalize()
        }
        Some(_) => return Err(RpcError::invalid_params("`rotation` must be [x, y, z, w]")),
    };
    let pose = regia_scene::Transform {
        translation: position,
        rotation,
        ..current
    };
    if !regia_physics::teleport(world, entity, pose, velocity) {
        return Err(RpcError::not_found(
            format!("entity {bits} has no RigidBody"),
            "only rigid bodies teleport; list them with scene.query_entities { with: [\"RigidBody\"] }",
        ));
    }
    Ok(json!({
        "entity": bits,
        "position": [position.x, position.y, position.z],
        "rotation": [rotation.x, rotation.y, rotation.z, rotation.w],
        "velocity": velocity.as_str(),
    }))
}

/// `physics.stats`: body/collider/joint counts, sleep state, contacts, the last step's
/// cost and its split (`step_times_ms`), the solver settings, non-finite inputs dropped at the
/// rapier seam (ADR-1507) and a 64-bit state digest (16 hex digits), plus whether a capture
/// observer is attached through `regia_physics::capture::PhysicsCapture` and the channels it
/// captures.
///
/// Two runs with the same inputs have the same `digest` at the same `steps`; a different
/// digest means the simulations diverged (ADR-870).
pub fn stats(world: &mut World, _params: &Value) -> Result<Value, RpcError> {
    let Some(physics) = world.get_resource::<regia_physics::PhysicsWorld>() else {
        return Err(RpcError::not_found(
            "no PhysicsWorld in this app",
            "add regia_physics::PhysicsPlugin so there is a physics world to report on",
        ));
    };
    let s = physics.stats();
    let queries = physics.query_stats();
    let digest = format!("{:016x}", physics.state_digest());
    let (solver_iterations, ccd_substeps) = world
        .get_resource::<regia_physics::PhysicsSettings>()
        .map_or((None, None), |settings| {
            (Some(settings.solver_iterations), Some(settings.ccd_substeps))
        });
    // The last frame's step schedule (ADR-14717): `FixedTime` keeps it until the next frame
    // schedules its own.
    let (steps_last_frame, step_lengths_ms, dropped_ms) = world
        .get_resource::<regia_app::FixedTime>()
        .map_or((0, Vec::new(), 0.0), |fixed| {
            let lengths: Vec<f64> = fixed.step_lengths().iter().map(duration_ms).collect();
            (lengths.len(), lengths, duration_ms(&fixed.dropped_time_total()))
        });
    let (capture_attached, capture_channels) = world
        .get_resource::<regia_physics::capture::PhysicsCapture>()
        .map_or((false, Vec::new()), |capture| {
            (
                capture.is_attached(),
                capture.channels().names().collect::<Vec<_>>(),
            )
        });
    Ok(json!({
        "bodies": s.bodies,
        "dynamic": s.dynamic,
        "kinematic": s.kinematic,
        "fixed": s.fixed,
        "awake": s.awake_dynamic,
        "sleeping": s.sleeping_dynamic,
        "bodies_awake": s.awake_dynamic,
        "bodies_asleep": s.sleeping_dynamic,
        "ccd_bodies": s.ccd_bodies,
        "colliders": s.colliders,
        "sensors": s.sensors,
        "query_only_shapes": s.query_only_shapes,
        "complex_query_shapes": s.complex_query_shapes,
        "joints": s.joints,
        "contact_pairs": s.contact_pairs,
        "articulations": s.articulations,
        "articulation_links": s.articulation_links,
        "articulation_rows": s.articulation_rows,
        "steps": s.steps,
        "last_step_ms": s.last_step_ms,
        "step_times_ms": {
            "sync": s.step_times.sync_ms,
            "broadphase": s.step_times.broadphase_ms,
            "narrowphase": s.step_times.narrowphase_ms,
            "solver": s.step_times.solver_ms,
            "finalize": s.step_times.finalize_ms,
            "events": s.step_times.events_ms,
            "write_back": s.step_times.write_back_ms,
        },
        "non_finite_inputs": s.non_finite_inputs,
        "events_last_frame": s.events_last_frame,
        "queries_last_frame": queries.queries,
        "query_batches_last_frame": queries.batches,
        "query_ms_last_frame": queries.ms,
        "solver_iterations": solver_iterations,
        "ccd_substeps": ccd_substeps,
        "digest": digest,
        "steps_last_frame": steps_last_frame,
        "step_lengths_ms_last_frame": step_lengths_ms,
        "dropped_time_ms_total": dropped_ms,
        "capture_attached": capture_attached,
        "capture_channels": capture_channels,
    }))
}

/// A duration in milliseconds, for JSON.
fn duration_ms(duration: &std::time::Duration) -> f64 {
    duration.as_secs_f64() * 1000.0
}

/// A [`StepPolicy`](regia_app::StepPolicy) as JSON: `"fixed"` or `{ "even_split": { "max_step_ms" } }`.
fn step_policy_json(policy: regia_app::StepPolicy) -> Value {
    match policy {
        regia_app::StepPolicy::Fixed => json!("fixed"),
        regia_app::StepPolicy::EvenSplit { max_step } => {
            json!({ "even_split": { "max_step_ms": duration_ms(&max_step) } })
        }
    }
}

/// Parses `params.step_policy`: `"fixed"` or `{ "even_split": { "max_step_ms": f } }` with a
/// finite, positive step of at most one second.
fn step_policy_param(value: &Value) -> Result<regia_app::StepPolicy, RpcError> {
    const SHAPE: &str = "\"fixed\" or { \"even_split\": { \"max_step_ms\": number } }";
    if value.as_str() == Some("fixed") {
        return Ok(regia_app::StepPolicy::Fixed);
    }
    let max_step_ms = value
        .get("even_split")
        .and_then(|split| split.get("max_step_ms"))
        .and_then(Value::as_f64)
        .ok_or_else(|| RpcError::wrong_type("step_policy", SHAPE))?;
    if !(max_step_ms.is_finite() && max_step_ms > 0.0 && max_step_ms <= 1000.0) {
        return Err(RpcError::invalid_params(format!(
            "`step_policy.even_split.max_step_ms` must be in (0, 1000], got {max_step_ms}"
        )));
    }
    Ok(regia_app::StepPolicy::EvenSplit {
        max_step: std::time::Duration::from_secs_f64(max_step_ms / 1000.0),
    })
}

/// An `UNSUPPORTED` (`F0011`) error with a machine-readable `data.reason`.
fn lockstep_refusal(message: &str, hint: &str, reason: &str) -> RpcError {
    let mut error = RpcError::new(crate::protocol::UNSUPPORTED, "F0011", message, hint);
    if let Some(Value::Object(data)) = error.data.as_mut() {
        data.insert("reason".into(), json!(reason));
    }
    error
}

/// Parses the execution parameters of `physics.settings` over `current`; `None` when the call sets
/// none of them.
fn execution_params(
    params: &Value,
    current: regia_physics::PhysicsExecution,
) -> Result<Option<regia_physics::PhysicsExecution>, RpcError> {
    let mut next = current;
    let mut set = false;
    if let Some(value) = params.get("mode").filter(|value| !value.is_null()) {
        next.mode = value
            .as_str()
            .and_then(regia_physics::PhysicsMode::from_name)
            .ok_or_else(|| RpcError::wrong_type("mode", "\"strict\" or \"fast\""))?;
        set = true;
    }
    let limits = [
        ("workers", regia_physics::execution::MAX_STEP_WORKERS),
        ("min_parallel_collisions", MAX_PARALLEL_THRESHOLD),
        ("min_parallel_contacts", MAX_PARALLEL_THRESHOLD),
    ];
    let fields = [
        &mut next.workers,
        &mut next.min_parallel_collisions,
        &mut next.min_parallel_contacts,
    ];
    for ((name, limit), field) in limits.into_iter().zip(fields) {
        let Some(n) = crate::params::opt_u64(params, name)? else {
            continue;
        };
        *field = usize::try_from(n)
            .ok()
            .filter(|n| *n <= limit)
            .ok_or_else(|| RpcError::invalid_params(format!("`{name}` must be at most {limit}, got {n}")))?;
        set = true;
    }
    if regia_physics::execution::LOCKSTEP_REFUSES_FAST_MODE && next.mode == regia_physics::PhysicsMode::Fast {
        return Err(lockstep_refusal(
            "fast mode is refused in lockstep builds",
            "lockstep peers must step in strict mode on one thread; keep mode \"strict\"",
            "lockstep_requires_strict",
        ));
    }
    Ok(set.then_some(next))
}

/// Largest `min_parallel_*` value `physics.settings` takes: more contacts than any step has, so it
/// keeps that part of the step inline.
const MAX_PARALLEL_THRESHOLD: usize = 1_000_000_000;

/// `physics.settings`: reads, and optionally sets, how frames become fixed steps (ADR-14717) and
/// how a step executes (ADR-16071).
///
/// `step_policy` is `"fixed"` or `{ "even_split": { "max_step_ms" } }`; `max_substeps` is the most
/// steps one frame runs. `mode` (`"strict"` or `"fast"`), `workers` (0 = automatic),
/// `min_parallel_collisions` and `min_parallel_contacts` set
/// [`PhysicsExecution`](regia_physics::PhysicsExecution). Lockstep builds refuse `even_split`
/// (`UNSUPPORTED`, reason `lockstep_requires_fixed`) and `fast` (reason
/// `lockstep_requires_strict`). A refused call changes nothing. Returns the settings in force after
/// the call.
pub fn settings(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    if world.get_resource::<regia_physics::PhysicsWorld>().is_none() {
        return Err(RpcError::not_found(
            "no PhysicsWorld in this app",
            "add regia_physics::PhysicsPlugin so there are physics settings to read",
        ));
    }
    let policy = match params.get("step_policy") {
        None | Some(Value::Null) => None,
        Some(value) => Some(step_policy_param(value)?),
    };
    let max_substeps = match params.get("max_substeps") {
        None | Some(Value::Null) => None,
        Some(value) => {
            let n = value
                .as_u64()
                .ok_or_else(|| RpcError::wrong_type("max_substeps", "an integer from 0 to 64"))?;
            let n = u32::try_from(n)
                .ok()
                .filter(|n| *n <= regia_app::MAX_SUBSTEPS_LIMIT)
                .ok_or_else(|| {
                    RpcError::invalid_params(format!(
                        "`max_substeps` must be at most {}, got {n}",
                        regia_app::MAX_SUBSTEPS_LIMIT
                    ))
                })?;
            Some(n)
        }
    };
    let execution = world
        .get_resource::<regia_physics::PhysicsSettings>()
        .map(|settings| settings.execution)
        .unwrap_or_default();
    let new_execution = execution_params(params, execution)?;
    if let Some(requested) = policy {
        let (resolved, refused) = regia_physics::world::resolve_step_policy(requested);
        if refused {
            return Err(lockstep_refusal(
                "even_split is refused in lockstep builds",
                "lockstep peers must cut every frame into the same fixed steps; keep step_policy \"fixed\"",
                "lockstep_requires_fixed",
            ));
        }
        if let Some(mut settings) = world.get_resource_mut::<regia_physics::PhysicsSettings>() {
            settings.step_policy = Some(resolved);
        }
        world
            .get_resource_or_insert_with(regia_app::FixedTime::default)
            .policy = resolved;
    }
    if let Some(n) = max_substeps {
        world
            .get_resource_or_insert_with(regia_app::FixedTime::default)
            .max_substeps = n;
    }
    if let Some(new) = new_execution {
        world
            .get_resource_or_insert_with(regia_physics::PhysicsSettings::default)
            .execution = new;
    }
    let execution = new_execution.unwrap_or(execution);
    let resolved = execution.resolved();
    let (policy, max_substeps, hz) = world
        .get_resource::<regia_app::FixedTime>()
        .map_or((regia_app::StepPolicy::Fixed, 0, 0.0), |fixed| {
            (fixed.policy, fixed.max_substeps, fixed.hz)
        });
    Ok(json!({
        "step_policy": step_policy_json(policy),
        "max_substeps": max_substeps,
        "fixed_hz": hz,
        "lockstep": regia_physics::world::LOCKSTEP_REFUSES_EVEN_SPLIT,
        "mode": resolved.mode.name(),
        "workers": execution.workers,
        "resolved_workers": resolved.workers,
        "min_parallel_collisions": execution.min_parallel_collisions,
        "min_parallel_contacts": execution.min_parallel_contacts,
    }))
}

/// `physics.events`: the most recent physics events in delivery order (`(step, seq)`), from
/// the world's bounded event log ([`regia_physics::RECENT_EVENT_CAPACITY`] events).
///
/// `since_step` (default 0) keeps events whose step is greater, so an agent polls with the
/// `latest_step` of its previous call; `kinds` keeps only the named kinds. `truncated` is true
/// when the log has dropped events of steps after `since_step`. `point` and `normal` are null
/// where the backend does not report them for the event (the rapier backend's pair events);
/// `impulse` is the contact force times the fixed step, null for kinds without a force.
pub fn events(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    crate::params::check_known_and_types("physics.events", params, &[])?;
    let since_step = crate::params::opt_u64(params, "since_step")?.unwrap_or(0);
    let kinds = match crate::params::opt_array(params, "kinds")? {
        None => None,
        Some(items) => {
            let mut wanted = Vec::with_capacity(items.len());
            for item in items {
                let name = item
                    .as_str()
                    .filter(|n| regia_physics::PhysicsEvent::KIND_NAMES.contains(n));
                let Some(name) = name else {
                    return Err(RpcError::invalid_params(format!(
                        "`kinds` entries must be one of {}; got {item}",
                        regia_physics::PhysicsEvent::KIND_NAMES.join(", ")
                    )));
                };
                wanted.push(name);
            }
            Some(wanted)
        }
    };
    let Some(physics) = world.get_resource::<regia_physics::PhysicsWorld>() else {
        return Err(RpcError::not_found(
            "no PhysicsWorld in this app",
            "add regia_physics::PhysicsPlugin so there is a physics world to report on",
        ));
    };
    let log = physics.event_log();
    let events: Vec<Value> = log
        .recent()
        .filter(|logged| logged.event.step() > since_step)
        .filter(|logged| {
            kinds
                .as_ref()
                .is_none_or(|wanted| wanted.contains(&logged.event.kind_name()))
        })
        .map(|logged| {
            let (a, b) = logged.event.entities();
            json!({
                "step": logged.event.step(),
                "seq": logged.event.seq(),
                "kind": logged.event.kind_name(),
                "entity_a": a.to_bits(),
                "entity_b": b.to_bits(),
                "point": Value::Null,
                "normal": Value::Null,
                "impulse": logged.impulse,
            })
        })
        .collect();
    Ok(json!({
        "events": events,
        "latest_step": physics.step_count(),
        "truncated": log.dropped_through_step() > since_step,
    }))
}

/// The entity named by a required `entity` parameter.
fn entity_param(params: &Value) -> Result<(u64, Entity), RpcError> {
    let bits = params
        .get("entity")
        .ok_or_else(|| {
            RpcError::invalid_params("`entity` (a body's id from scene.query_entities) is required")
        })?
        .as_u64()
        .ok_or_else(|| RpcError::invalid_params("`entity` must be an entity id"))?;
    let entity = Entity::try_from_bits(bits)
        .ok_or_else(|| RpcError::invalid_params(format!("{bits} is not an entity id")))?;
    Ok((bits, entity))
}

/// `physics.sleep_events`: the sleep and wake transitions logged after step `since_step`
/// (default 0: everything still in the log), oldest first, plus the current step count to pass
/// as the next `since_step` (ADR-14785).
pub fn sleep_events(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let since_step = match params.get("since_step") {
        None | Some(Value::Null) => 0,
        Some(value) => value
            .as_u64()
            .ok_or_else(|| RpcError::invalid_params("`since_step` must be a non-negative integer"))?,
    };
    let Some(physics) = world.get_resource::<regia_physics::PhysicsWorld>() else {
        return Err(RpcError::not_found(
            "no PhysicsWorld in this app",
            "add regia_physics::PhysicsPlugin so there is a physics world to report on",
        ));
    };
    let steps = physics.stats().steps;
    let (events, dropped) =
        world
            .get_resource::<regia_physics::SleepEventLog>()
            .map_or((Vec::new(), 0), |log| {
                let events = log
                    .since(since_step)
                    .map(|e| {
                        json!({
                            "entity": e.entity.to_bits(),
                            "step": e.step,
                            "kind": if e.slept { "sleep" } else { "wake" },
                        })
                    })
                    .collect();
                (events, log.dropped())
            });
    Ok(json!({ "events": events, "steps": steps, "dropped": dropped }))
}

/// `physics.body_mass`: where a body's mass comes from and the solver's resulting values
/// (ADR-14785). `source` is `"derived"` (from the colliders' shapes and density) or
/// `"override"` (a `Mass::Explicit`).
pub fn body_mass(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let (bits, entity) = entity_param(params)?;
    let Some(physics) = world.get_resource::<regia_physics::PhysicsWorld>() else {
        return Err(RpcError::not_found(
            "no PhysicsWorld in this app",
            "add regia_physics::PhysicsPlugin so there is a physics world to report on",
        ));
    };
    let Some(info) = physics.body_mass_info(entity) else {
        return Err(RpcError::not_found(
            format!("entity {bits} has no rigid body in the physics world"),
            "list bodies with scene.query_entities { with: [\"RigidBody\"] }",
        ));
    };
    let source = match world.get::<regia_physics::Mass>(entity) {
        Some(regia_physics::Mass::Explicit { .. }) => "override",
        _ => "derived",
    };
    let scale = world
        .get::<regia_scene::Transform>(entity)
        .map_or(regia_core::math::Vec3::ONE, |t| t.scale);
    Ok(json!({
        "entity": bits,
        "source": source,
        "rescale": false,
        "mass": info.mass,
        "center_of_mass": [info.center_of_mass.x, info.center_of_mass.y, info.center_of_mass.z],
        "inertia": [info.principal_inertia.x, info.principal_inertia.y, info.principal_inertia.z],
        "scale": [scale.x, scale.y, scale.z],
    }))
}

/// `physics.body_info`: read-only typed snapshot of an entity's rigid body from
/// [`regia_physics::PhysicsWorld::body_snapshot`], plus its attached collider handles and
/// world-space AABB (ADR-16908).
pub fn body_info(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let (bits, entity) = entity_param(params)?;
    let Some(physics) = world.get_resource::<regia_physics::PhysicsWorld>() else {
        return Err(RpcError::not_found(
            "no PhysicsWorld in this app",
            "add regia_physics::PhysicsPlugin so there is a physics world to inspect",
        ));
    };
    let Some(&handle) = world.get::<regia_physics::BodyHandle>(entity) else {
        return Err(RpcError::not_found(
            format!("entity {bits} has no BodyHandle in the physics world"),
            "list bodies with scene.query_entities { with: [\"RigidBody\"] }",
        ));
    };
    let Some(snap) = physics.body_snapshot(handle) else {
        return Err(RpcError::not_found(
            format!(
                "body handle ({}, {}) for entity {bits} is no longer in the physics world",
                handle.raw, handle.generation
            ),
            "step the simulation or list live bodies with scene.query_entities { with: [\"RigidBody\"] }",
        ));
    };
    let kind = match snap.kind {
        regia_physics::BodyKind::Dynamic => "dynamic",
        regia_physics::BodyKind::Kinematic => "kinematic",
        regia_physics::BodyKind::Static => "static",
    };
    let colliders: Vec<Value> = physics
        .body_colliders(handle)
        .into_iter()
        .map(|co| {
            json!({
                "raw": co.raw,
                "generation": co.generation,
                "entity": physics.entity_of_collider(co).map(Entity::to_bits),
            })
        })
        .collect();
    let aabb = physics.body_aabb(handle).map(|b| {
        json!({
            "min": [b.min.x, b.min.y, b.min.z],
            "max": [b.max.x, b.max.y, b.max.z],
        })
    });
    Ok(json!({
        "entity": bits,
        "handle": { "raw": handle.raw, "generation": handle.generation },
        "kind": kind,
        "translation": [snap.translation.x, snap.translation.y, snap.translation.z],
        "rotation": [snap.rotation.x, snap.rotation.y, snap.rotation.z, snap.rotation.w],
        "center_of_mass": [snap.center_of_mass.x, snap.center_of_mass.y, snap.center_of_mass.z],
        "linear_velocity": [snap.linear_velocity.x, snap.linear_velocity.y, snap.linear_velocity.z],
        "angular_velocity": [snap.angular_velocity.x, snap.angular_velocity.y, snap.angular_velocity.z],
        "mass": snap.mass,
        "inverse_mass": snap.inverse_mass,
        "sleeping": snap.sleeping,
        "can_sleep": snap.can_sleep,
        "enabled": snap.enabled,
        "ccd": snap.ccd,
        "gravity_scale": snap.gravity_scale,
        "linear_damping": snap.linear_damping,
        "angular_damping": snap.angular_damping,
        "dominance_group": snap.dominance_group,
        "colliders": colliders,
        "aabb": aabb,
    }))
}

/// `physics.collider_info`: read-only typed snapshot of an entity's collider from
/// [`regia_physics::PhysicsWorld::collider_snapshot`] (ADR-16908).
pub fn collider_info(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let (bits, entity) = entity_param(params)?;
    let Some(physics) = world.get_resource::<regia_physics::PhysicsWorld>() else {
        return Err(RpcError::not_found(
            "no PhysicsWorld in this app",
            "add regia_physics::PhysicsPlugin so there is a physics world to inspect",
        ));
    };
    let Some(&handle) = world.get::<regia_physics::ColliderHandle>(entity) else {
        return Err(RpcError::not_found(
            format!("entity {bits} has no ColliderHandle in the physics world"),
            "list colliders with scene.query_entities { with: [\"Collider\"] }",
        ));
    };
    let Some(snap) = physics.collider_snapshot(handle) else {
        return Err(RpcError::not_found(
            format!(
                "collider handle ({}, {}) for entity {bits} is no longer in the physics world",
                handle.raw, handle.generation
            ),
            "step the simulation or list live colliders with scene.query_entities { with: [\"Collider\"] }",
        ));
    };
    let parent = snap.parent.map(|p| {
        json!({
            "raw": p.raw,
            "generation": p.generation,
            "entity": physics.entity_of_body(p).map(Entity::to_bits),
        })
    });
    let local_translation = snap.local_translation.map(|t| [t.x, t.y, t.z]);
    Ok(json!({
        "entity": bits,
        "handle": { "raw": handle.raw, "generation": handle.generation },
        "parent": parent,
        "local_translation": local_translation,
        "translation": [snap.translation.x, snap.translation.y, snap.translation.z],
        "rotation": [snap.rotation.x, snap.rotation.y, snap.rotation.z, snap.rotation.w],
        "aabb": {
            "min": [snap.aabb.min.x, snap.aabb.min.y, snap.aabb.min.z],
            "max": [snap.aabb.max.x, snap.aabb.max.y, snap.aabb.max.z],
        },
        "sensor": snap.sensor,
        "enabled": snap.enabled,
        "friction": snap.friction,
        "restitution": snap.restitution,
        "density": snap.density,
        "contact_force_threshold": snap.contact_force_threshold,
        "collision_groups": {
            "memberships": snap.collision_groups.memberships,
            "filter": snap.collision_groups.filter,
        },
        "solver_groups": {
            "memberships": snap.solver_groups.memberships,
            "filter": snap.solver_groups.filter,
        },
    }))
}

/// `physics.contact_pairs`: read-only summary of contact pairs tracked by
/// [`regia_physics::PhysicsWorld::contact_pairs`], sorted deterministically by collider handle
/// (ADR-16908).
pub fn contact_pairs(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let active_only = crate::params::opt_bool(params, "active_only")?.unwrap_or(true);
    let limit = match params.get("limit") {
        None | Some(Value::Null) => 256usize,
        Some(value) => {
            let Some(n) = value.as_u64() else {
                return Err(RpcError::invalid_params(
                    "`limit` must be an integer between 1 and 4096",
                ));
            };
            if !(1..=4096).contains(&n) {
                return Err(RpcError::invalid_params("`limit` must be between 1 and 4096"));
            }
            n as usize
        }
    };
    let Some(physics) = world.get_resource::<regia_physics::PhysicsWorld>() else {
        return Err(RpcError::not_found(
            "no PhysicsWorld in this app",
            "add regia_physics::PhysicsPlugin so there is a physics world to inspect",
        ));
    };
    let mut pairs = physics.contact_pairs();
    if active_only {
        pairs.retain(|p| p.active);
    }
    pairs.sort_by_key(|p| {
        (
            p.collider_a.raw,
            p.collider_a.generation,
            p.collider_b.raw,
            p.collider_b.generation,
        )
    });
    let total = pairs.len();
    let truncated = total > limit;
    let items: Vec<Value> = pairs
        .into_iter()
        .take(limit)
        .map(|p| {
            json!({
                "collider_a": { "raw": p.collider_a.raw, "generation": p.collider_a.generation },
                "collider_b": { "raw": p.collider_b.raw, "generation": p.collider_b.generation },
                "entity_a": p.entity_a.map(Entity::to_bits),
                "entity_b": p.entity_b.map(Entity::to_bits),
                "active": p.active,
                "normal": [p.normal.x, p.normal.y, p.normal.z],
                "point": [p.point.x, p.point.y, p.point.z],
                "max_penetration": p.max_penetration,
                "total_impulse": p.total_impulse,
            })
        })
        .collect();
    let count = items.len();
    Ok(json!({
        "count": count,
        "total": total,
        "truncated": truncated,
        "pairs": items,
    }))
}

/// The debug-draw switch as JSON: the state plus the counters that show it is free while off.
fn debug_draw_json(world: &World) -> Value {
    let draw = world.resource::<regia_physics::debug_draw::PhysicsDebugDraw>();
    let group_enabled = world
        .get_resource::<regia_render::gizmos::GizmoConfigStore>()
        .is_some_and(|store| store.is_enabled::<regia_render::gizmos::PhysicsGizmos>());
    let stats = draw.stats();
    json!({
        "on": draw.is_on(),
        "kinds": draw.kinds().names(),
        "gizmo_group_enabled": group_enabled,
        "lines": draw.lines().len(),
        "collections": stats.collections,
        "lines_emitted": stats.lines_emitted,
        "dropped": stats.dropped,
    })
}

/// `physics.parented_bodies`: the play-world check of spec 15 § 1 — `Dynamic` [`RigidBody`]
/// entities parented under an entity with no `RigidBody`. The hierarchy and the simulation
/// fight there (spec 15 § 1 step 3 writes a `Dynamic` body's world pose back into its local
/// `Transform`); the spec recommends bodies as hierarchy roots. `Static`/`Kinematic` bodies
/// under a group node are the supported case and are not listed. Each offending entity is
/// logged once (a `tracing::warn!`, so the editor log shows it) and counted here; findings
/// are pruned when the body despawns. Read-only; needs `PhysicsPlugin` (the check runs
/// wherever the plugin runs — a play world).
pub fn parented_bodies(world: &mut World, _params: &Value) -> Result<Value, RpcError> {
    let Some(warnings) = world.get_resource::<regia_physics::ParentedBodyWarnings>() else {
        return Err(RpcError::not_found(
            "no ParentedBodyWarnings in this app",
            "add regia_physics::PhysicsPlugin so the play world runs the parented-body check",
        ));
    };
    let bodies: Vec<Value> = warnings
        .entries
        .iter()
        .map(|w| {
            json!({
                "entity": w.entity.to_bits(),
                "parent": w.parent.to_bits(),
            })
        })
        .collect();
    Ok(json!({ "count": warnings.count(), "bodies": bodies }))
}

/// `physics.debug_draw`: turns the physics debug draw (contacts, joints, centers of mass) on or
/// off and chooses its `kinds` (ADR-2424). Turning it on also enables the `physics` gizmo group so
/// the lines show (the collider outlines of that group draw too); turning it off leaves the group
/// alone, and while the draw is off nothing is collected (`collections` stays put). Both fields
/// are optional; with neither, the call reports the state. Errors carry a stable code in brackets:
/// `physics_debug_flag`, `physics_debug_kinds`, `physics_debug_kind_unknown`.
pub fn debug_draw(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    use regia_physics::debug_draw::{PhysicsDebugDraw, PhysicsDebugKinds};
    if world.get_resource::<regia_physics::PhysicsWorld>().is_none() {
        return Err(RpcError::not_found(
            "no PhysicsWorld in this app",
            "add regia_physics::PhysicsPlugin so there is a physics world to draw",
        ));
    }
    let on = match params.get("on") {
        None | Some(Value::Null) => None,
        Some(Value::Bool(b)) => Some(*b),
        Some(_) => {
            return Err(RpcError::invalid_params(
                "[physics_debug_flag] `on` must be a boolean",
            ));
        }
    };
    let kinds = match params.get("kinds") {
        None | Some(Value::Null) => None,
        Some(Value::Array(names)) => {
            let mut kinds = PhysicsDebugKinds::NONE;
            for name in names {
                let name = name.as_str().ok_or_else(|| {
                    RpcError::invalid_params(
                        "[physics_debug_kinds] `kinds` must be strings: contacts, joints, com, aero",
                    )
                })?;
                if !kinds.enable(name) {
                    return Err(RpcError::invalid_params(format!(
                        "[physics_debug_kind_unknown] `{name}` is not a kind (contacts, joints, com, aero)"
                    )));
                }
            }
            Some(kinds)
        }
        Some(_) => {
            return Err(RpcError::invalid_params(
                "[physics_debug_kinds] `kinds` must be an array of contacts, joints, com, aero",
            ));
        }
    };
    {
        let mut draw = world.get_resource_or_insert_with(PhysicsDebugDraw::default);
        if let Some(kinds) = kinds {
            draw.set_kinds(kinds);
        }
        if let Some(on) = on {
            draw.set_on(on);
        }
    }
    if on == Some(true)
        && let Some(mut store) = world.get_resource_mut::<regia_render::gizmos::GizmoConfigStore>()
    {
        store.set_enabled("physics", true);
    }
    Ok(debug_draw_json(world))
}

/// `physics.material_check`: parses and validates the text of a `.physmat.ron` without registering
/// it (a summary on success, an F0002 error whose message starts with the stable code in brackets).
pub fn material_check(_world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let text = params
        .get("ron")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::invalid_params("`ron` (the text of a .physmat.ron) is required"))?;
    match regia_physics::PhysicsMaterial::from_ron(text) {
        Ok(m) => Ok(material_json(&m)),
        Err(error) => Err(RpcError::invalid_params(format!("[{}] {error}", error.code()))),
    }
}

/// `physics.material_register`: validates a `.physmat.ron` text and adds the material to the
/// `PhysicsMaterials` registry (replacing one of the same name), so colliders with a
/// `PhysicsMaterialRef` naming it take its values on the next frame.
pub fn material_register(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let checked = material_check(world, params)?;
    let text = crate::params::opt_str(params, "ron")?.unwrap_or_default();
    let mut materials = world.get_resource_or_insert_with(regia_physics::PhysicsMaterials::default);
    materials
        .insert_ron(text)
        .map_err(|error| RpcError::invalid_params(format!("[{}] {error}", error.code())))?;
    let mut out = checked;
    out["registered"] = json!(materials.len());
    Ok(out)
}

fn material_json(m: &regia_physics::PhysicsMaterial) -> Value {
    json!({
        "ok": true,
        "name": m.name,
        "format_version": m.format_version,
        "friction": m.friction,
        "restitution": m.restitution,
        "density": m.density,
        "friction_combine": format!("{:?}", m.friction_combine),
        "restitution_combine": format!("{:?}", m.restitution_combine),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_core::math::Vec3;
    use regia_ecs::prelude::ChildOf;
    use regia_physics::{Collider, ColliderShape, RigidBody};
    use regia_scene::Transform;

    /// A headless app with physics and a ground plate (top at y = 0).
    fn app_with_ground() -> App {
        let mut app = App::new();
        app.add_plugins((MinimalPlugins, regia_physics::PhysicsPlugin))
            .insert_resource(TimeUpdateStrategy::ManualDuration(
                std::time::Duration::from_millis(16),
            ));
        app.world_mut().spawn((
            Transform::from_translation(Vec3::new(0.0, -0.5, 0.0)),
            RigidBody::static_body(),
            Collider {
                shape: ColliderShape::Box {
                    half_extents: Vec3::new(10.0, 0.5, 10.0),
                },
                ..Collider::default()
            },
        ));
        app.update(); // the sync chain creates the rapier collider
        for _ in 0..9 {
            app.update();
        }
        app
    }

    #[test]
    fn raycast_finds_the_ground() {
        let mut app = app_with_ground();
        let result = raycast(
            app.world_mut(),
            &json!({ "origin": [0.0, 5.0, 0.0], "direction": [0.0, -1.0, 0.0] }),
        )
        .expect("raycast works");
        let hit = result["hit"].as_object().expect("a hit");
        assert_eq!(hit["distance"], 5.0);
        assert_eq!(hit["normal"], json!([0.0, 1.0, 0.0]));
        assert_eq!(hit["point"], json!([0.0, 0.0, 0.0]));

        let all = raycast(
            app.world_mut(),
            &json!({ "origin": [0.0, 5.0, 0.0], "direction": [0.0, -1.0, 0.0], "all": true }),
        )
        .expect("all hits");
        assert_eq!(all["count"], 1);
    }

    #[test]
    fn queries_still_hit_a_layer_the_query_matrix_hides() {
        // `secret` collides with itself, so its collision-filter row is not empty, but no query
        // row names it. These handlers do not set `from_layer`, so the secret box stays visible.
        let mut app = App::new();
        app.add_plugins((MinimalPlugins, regia_physics::PhysicsPlugin))
            .insert_resource(TimeUpdateStrategy::ManualDuration(
                std::time::Duration::from_millis(16),
            ));
        let file = regia_physics::LayerFile::parse(
            r#"(layers: ["world", "secret", "player"], collides: [("secret", "secret"), ("world", "world")], queries: [("player", "world")])"#,
        )
        .expect("layers");
        let layers = regia_physics::PhysicsLayers::from_file(&file).expect("table");
        let secret = layers.index_of("secret").expect("secret");
        let player = regia_physics::CollisionLayer::new(layers.index_of("player").expect("player"));
        assert_eq!(
            layers.query_groups(Some(&player), None).filter & (1u32 << u32::from(secret)),
            0,
            "the query matrix does not let player see secret"
        );
        app.insert_resource(layers);
        app.world_mut().spawn((
            Transform::IDENTITY,
            RigidBody::static_body(),
            Collider {
                shape: ColliderShape::Box {
                    half_extents: Vec3::splat(0.5),
                },
                layer: regia_physics::CollisionLayer::new(secret),
                ..Collider::default()
            },
        ));
        for _ in 0..5 {
            app.update();
        }
        let ray = raycast(
            app.world_mut(),
            &json!({ "origin": [0.0, 5.0, 0.0], "direction": [0.0, -1.0, 0.0] }),
        )
        .expect("raycast");
        assert!(ray["hit"].is_object(), "raycast still hits secret: {ray}");
        let overlap = overlap(
            app.world_mut(),
            &json!({ "shape": { "kind": "sphere", "radius": 0.2 }, "position": [0.0, 0.0, 0.0] }),
        )
        .expect("overlap");
        assert_eq!(overlap["count"], 1, "overlap still hits secret: {overlap}");
        let closest = closest_point(
            app.world_mut(),
            &json!({ "point": [0.0, 2.0, 0.0], "max_distance": 5.0 }),
        )
        .expect("closest");
        assert!(
            closest["hit"].is_object(),
            "closest point still hits secret: {closest}"
        );
    }

    #[test]
    fn raycast_misses_past_max_distance() {
        let mut app = app_with_ground();
        let result = raycast(
            app.world_mut(),
            &json!({ "origin": [0.0, 5.0, 0.0], "direction": [0.0, -1.0, 0.0], "max_distance": 2.0 }),
        )
        .expect("raycast works");
        assert!(result["hit"].is_null());
    }

    #[test]
    fn raycast_validates_params() {
        let mut app = app_with_ground();
        assert!(raycast(app.world_mut(), &json!({ "origin": [0.0, 0.0, 0.0] })).is_err());
        assert!(
            raycast(
                app.world_mut(),
                &json!({ "origin": [0.0, 5.0, 0.0], "direction": [0.0, 0.0, 0.0] })
            )
            .is_err()
        );
        assert!(
            raycast(
                app.world_mut(),
                &json!({ "origin": [0.0, 5.0, 0.0], "direction": [0.0, -1.0, 0.0], "max_distance": -1.0 })
            )
            .is_err()
        );
    }

    #[test]
    fn geometry_param_selects_query_shapes() {
        // A slab whose query shape is a frame around a 0.6 m opening, and a plain slab behind it.
        let mut app = App::new();
        app.add_plugins((MinimalPlugins, regia_physics::PhysicsPlugin))
            .insert_resource(TimeUpdateStrategy::ManualDuration(
                std::time::Duration::from_millis(16),
            ));
        let slab = || ColliderShape::Box {
            half_extents: Vec3::new(1.0, 1.0, 0.1),
        };
        let bar = |x: f32, y: f32, hx: f32, hy: f32| {
            (
                Transform::from_translation(Vec3::new(x, y, 0.0)),
                ColliderShape::Box {
                    half_extents: Vec3::new(hx, hy, 0.1),
                },
            )
        };
        let wall = app
            .world_mut()
            .spawn((
                Transform::IDENTITY,
                RigidBody::static_body(),
                Collider {
                    shape: slab(),
                    query_shape: Some(ColliderShape::Compound {
                        shapes: vec![
                            bar(0.0, 0.65, 1.0, 0.35),
                            bar(0.0, -0.65, 1.0, 0.35),
                            bar(0.65, 0.0, 0.35, 0.3),
                            bar(-0.65, 0.0, 0.35, 0.3),
                        ],
                    }),
                    ..Collider::default()
                },
            ))
            .id();
        let back = app
            .world_mut()
            .spawn((
                Transform::from_translation(Vec3::new(0.0, 0.0, 3.0)),
                RigidBody::static_body(),
                Collider {
                    shape: slab(),
                    ..Collider::default()
                },
            ))
            .id();
        let ghost = app
            .world_mut()
            .spawn((
                Transform::from_translation(Vec3::new(5.0, 0.0, 0.0)),
                RigidBody::static_body(),
                Collider {
                    shape: ColliderShape::Sphere { radius: 0.5 },
                    role: regia_physics::ColliderRole::QueryOnly,
                    ..Collider::default()
                },
            ))
            .id();
        for _ in 0..3 {
            app.update();
        }

        let ray = |app: &mut App, x: f32, geometry: Option<&str>| {
            let mut params = json!({ "origin": [x, 0.0, -5.0], "direction": [0.0, 0.0, 1.0] });
            if let Some(g) = geometry {
                params["geometry"] = json!(g);
            }
            raycast(app.world_mut(), &params).expect("raycast")
        };
        let simple = ray(&mut app, 0.0, None);
        assert_eq!(simple["hit"]["entity"], wall.to_bits(), "{simple}");
        assert_eq!(simple["hit"]["used_complex"], false);
        let explicit = ray(&mut app, 0.0, Some("simple"));
        assert_eq!(explicit, simple);
        let complex = ray(&mut app, 0.0, Some("complex"));
        assert_eq!(complex["hit"]["entity"], back.to_bits(), "{complex}");
        assert_eq!(
            complex["hit"]["used_complex"], false,
            "the back slab has no query shape"
        );
        let frame = ray(&mut app, 0.8, Some("complex"));
        assert_eq!(frame["hit"]["entity"], wall.to_bits(), "{frame}");
        assert_eq!(frame["hit"]["used_complex"], true);

        // The query-only sphere is found by queries.
        let on_ghost = ray(&mut app, 5.0, None);
        assert_eq!(on_ghost["hit"]["entity"], ghost.to_bits(), "{on_ghost}");

        let over = overlap(
            app.world_mut(),
            &json!({ "shape": { "kind": "sphere", "radius": 0.2 }, "position": [0.8, 0.0, 0.0], "geometry": "complex" }),
        )
        .expect("overlap");
        assert_eq!(over["entities"], json!([wall.to_bits()]), "{over}");
        assert_eq!(over["used_complex"], json!([wall.to_bits()]));

        assert!(
            raycast(
                app.world_mut(),
                &json!({ "origin": [0.0, 0.0, -5.0], "direction": [0.0, 0.0, 1.0], "geometry": "fancy" })
            )
            .is_err()
        );

        let s = stats(app.world_mut(), &json!({})).expect("stats");
        assert_eq!(s["query_only_shapes"], 1, "{s}");
        assert_eq!(s["complex_query_shapes"], 1, "{s}");
        // No articulation in this world: the three counts are present and zero.
        assert_eq!(s["articulations"], 0, "{s}");
        assert_eq!(s["articulation_links"], 0, "{s}");
        assert_eq!(s["articulation_rows"], 0, "{s}");
    }

    #[test]
    fn audit_overlap_requires_positive_sphere_and_capsule_dimensions() {
        let mut app = app_with_ground();
        for shape in [
            json!({ "kind": "sphere" }),
            json!({ "kind": "sphere", "radius": 0 }),
            json!({ "kind": "capsule" }),
            json!({ "kind": "capsule", "radius": 1 }),
            json!({ "kind": "capsule", "half_height": 1 }),
            json!({ "kind": "capsule", "half_height": 0, "radius": 1 }),
            json!({ "kind": "capsule", "half_height": 1, "radius": 0 }),
            json!({ "kind": "sphere", "radius": 1e-100 }),
        ] {
            let err = overlap(app.world_mut(), &json!({ "shape": shape, "position": [0, 0, 0] }))
                .expect_err("missing or zero size");
            assert_eq!(err.code, crate::protocol::INVALID_PARAMS, "{shape}");
        }
        for shape in [
            json!({ "kind": "sphere", "radius": 1 }),
            json!({ "kind": "capsule", "half_height": 1, "radius": 1 }),
        ] {
            let result = overlap(app.world_mut(), &json!({ "shape": shape, "position": [0, 0, 0] }))
                .expect("positive dimensions");
            assert_eq!(result["count"], 1);
        }
    }

    #[test]
    fn overlap_finds_the_ground_box() {
        let mut app = app_with_ground();
        let result = overlap(
            app.world_mut(),
            &json!({ "shape": { "kind": "sphere", "radius": 1.0 }, "position": [0.0, 0.5, 0.0] }),
        )
        .expect("overlap works");
        assert_eq!(result["count"], 1, "the ground plate is inside the sphere");

        let empty = overlap(
            app.world_mut(),
            &json!({ "shape": { "kind": "sphere", "radius": 1.0 }, "position": [0.0, 5.0, 0.0] }),
        )
        .expect("overlap works");
        assert_eq!(empty["count"], 0);
    }

    #[test]
    fn overlap_supports_boxes_and_validates() {
        let mut app = app_with_ground();
        let result = overlap(
            app.world_mut(),
            &json!({ "shape": { "kind": "box", "half_extents": [0.5, 0.5, 0.5] }, "position": [0.0, 0.25, 0.0] }),
        )
        .expect("box overlap works");
        assert_eq!(result["count"], 1);

        assert!(
            overlap(
                app.world_mut(),
                &json!({ "shape": { "kind": "dodecahedron" }, "position": [0.0, 0.0, 0.0] })
            )
            .is_err()
        );
        assert!(overlap(
            app.world_mut(),
            &json!({ "shape": { "kind": "box", "half_extents": [0.0, 0.0, 0.0] }, "position": [0.0, 0.0, 0.0] })
        )
        .is_err());
    }

    #[test]
    fn closest_point_finds_the_surface() {
        let mut app = app_with_ground();
        let result = closest_point(app.world_mut(), &json!({ "point": [0.0, 2.0, 0.0] }))
            .expect("closest_point works");
        let hit = result["hit"].as_object().expect("a hit");
        assert_eq!(hit["point"], json!([0.0, 0.0, 0.0]));
        assert_eq!(hit["is_inside"], false);

        let far = closest_point(
            app.world_mut(),
            &json!({ "point": [0.0, 50.0, 0.0], "max_distance": 1.0 }),
        )
        .expect("closest_point works");
        assert!(far["hit"].is_null());
    }

    #[test]
    fn without_physics_plugin_the_handlers_hint_the_plugin() {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        let error = raycast(
            app.world_mut(),
            &json!({ "origin": [0.0, 0.0, 0.0], "direction": [0.0, 1.0, 0.0] }),
        )
        .expect_err("no physics world");
        assert!(error.message.contains("PhysicsWorld"), "{}", error.message);
        let hint = error
            .data
            .as_ref()
            .and_then(|d| d.get("hint"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        assert!(hint.contains("PhysicsPlugin"), "{hint}");
        assert!(
            overlap(
                app.world_mut(),
                &json!({ "shape": { "kind": "sphere", "radius": 1.0 }, "position": [0.0, 0.0, 0.0] })
            )
            .is_err()
        );
        assert!(closest_point(app.world_mut(), &json!({ "point": [0.0, 0.0, 0.0] })).is_err());
    }

    #[test]
    fn sensors_are_excludable() {
        let mut app = app_with_ground();
        let sensor = app
            .world_mut()
            .spawn((
                Transform::from_translation(Vec3::new(0.0, 1.0, 0.0)),
                RigidBody::static_body(),
                Collider {
                    shape: ColliderShape::Sphere { radius: 0.5 },
                    sensor: true,
                    ..Collider::default()
                },
            ))
            .id();
        app.update();
        let _ = sensor;

        // Default skips sensors: only the ground is hit.
        let without = raycast(
            app.world_mut(),
            &json!({ "origin": [0.0, 5.0, 0.0], "direction": [0.0, -1.0, 0.0], "all": true }),
        )
        .expect("raycast works");
        assert_eq!(without["count"], 1, "sensors are excluded by default");

        // Opting in sees both.
        let with = raycast(
            app.world_mut(),
            &json!({
                "origin": [0.0, 5.0, 0.0],
                "direction": [0.0, -1.0, 0.0],
                "all": true,
                "exclude_sensors": false
            }),
        )
        .expect("raycast works");
        assert_eq!(with["count"], 2, "the sensor is visible when asked for");
    }

    #[test]
    fn stats_report_counts_sleep_and_digest() {
        let mut app = app_with_ground();
        app.world_mut().spawn((
            Transform::from_translation(Vec3::new(0.0, 0.25, 0.0)),
            RigidBody::dynamic(),
            Collider {
                shape: ColliderShape::Box {
                    half_extents: Vec3::splat(0.25),
                },
                ..Collider::default()
            },
        ));
        for _ in 0..240 {
            app.update();
        }
        let stats = stats(app.world_mut(), &json!({})).expect("stats");
        assert_eq!(stats["bodies"], 2, "{stats}");
        assert_eq!(stats["dynamic"], 1, "{stats}");
        assert_eq!(stats["fixed"], 1, "{stats}");
        assert_eq!(stats["colliders"], 2, "{stats}");
        assert_eq!(stats["sleeping"], 1, "a box resting for 4 s sleeps: {stats}");
        assert_eq!(stats["awake"], 0, "{stats}");
        assert_eq!(stats["solver_iterations"], 4, "{stats}");
        assert_eq!(
            stats["non_finite_inputs"], 0,
            "a healthy world drops nothing: {stats}"
        );
        let digest = stats["digest"].as_str().expect("digest string");
        for part in [
            "sync",
            "broadphase",
            "narrowphase",
            "solver",
            "finalize",
            "events",
            "write_back",
        ] {
            assert!(stats["step_times_ms"][part].is_f64(), "{part}: {stats}");
        }
        assert_eq!(digest.len(), 16, "{stats}");
        assert!(digest.chars().all(|c| c.is_ascii_hexdigit()), "{stats}");

        // Asleep, the world does not change: the digest holds.
        app.update();
        let again = stats_digest(&mut app);
        assert_eq!(again, digest);
    }

    #[test]
    fn settings_read_and_set_execution() {
        let mut app = app_with_ground();
        let read = settings(app.world_mut(), &json!({})).expect("settings");
        assert_eq!(read["mode"], "strict", "{read}");
        assert_eq!(read["workers"], 0, "{read}");
        assert_eq!(read["resolved_workers"], 1, "strict is single-threaded: {read}");

        let set = settings(
            app.world_mut(),
            &json!({ "workers": 2, "min_parallel_collisions": 64, "min_parallel_contacts": 128 }),
        )
        .expect("thresholds");
        assert_eq!(set["workers"], 2, "{set}");
        assert_eq!(set["min_parallel_collisions"], 64, "{set}");
        assert_eq!(set["min_parallel_contacts"], 128, "{set}");
        let stored = app.world().resource::<regia_physics::PhysicsSettings>().execution;
        assert_eq!(stored.workers, 2);
        assert_eq!(stored.min_parallel_contacts, 128);

        let fast = settings(app.world_mut(), &json!({ "mode": "fast" }));
        if regia_physics::execution::LOCKSTEP_REFUSES_FAST_MODE {
            let error = fast.expect_err("lockstep refuses fast mode");
            assert!(
                format!("{error:?}").contains("lockstep_requires_strict"),
                "{error:?}"
            );
        } else {
            let fast = fast.expect("fast mode");
            assert_eq!(fast["mode"], "fast", "{fast}");
            assert_eq!(fast["resolved_workers"], 2, "{fast}");
            app.update();
            let physics = app.world().resource::<regia_physics::PhysicsWorld>();
            assert_eq!(
                physics.execution().workers,
                2,
                "the scheduled step takes the settings"
            );
        }

        // A call with one bad value changes nothing.
        let before = settings(app.world_mut(), &json!({})).expect("settings");
        for bad in [
            json!({ "max_substeps": 3, "mode": "quick" }),
            json!({ "max_substeps": 3, "workers": 65 }),
            json!({ "max_substeps": 3, "min_parallel_contacts": -1 }),
        ] {
            settings(app.world_mut(), &bad).expect_err("bad value");
            let after = settings(app.world_mut(), &json!({})).expect("settings");
            assert_eq!(after, before, "{bad}");
        }
    }

    #[test]
    fn events_report_landing_in_step_order_and_filter() {
        let mut app = app_with_ground();
        let ball = app
            .world_mut()
            .spawn((
                Transform::from_translation(Vec3::new(0.0, 0.5, 0.0)),
                RigidBody::dynamic(),
                Collider {
                    shape: ColliderShape::Sphere { radius: 0.25 },
                    active_events: regia_physics::ActiveEvents {
                        collision: true,
                        contact_force: false,
                    },
                    ..Collider::default()
                },
            ))
            .id();
        for _ in 0..60 {
            app.update();
        }

        let out = events(app.world_mut(), &json!({})).expect("events");
        let list = out["events"].as_array().expect("events array");
        let landing = list
            .iter()
            .find(|e| e["kind"] == "collision_started")
            .unwrap_or_else(|| panic!("the ball lands: {out}"));
        assert!(
            landing["entity_a"] == ball.to_bits() || landing["entity_b"] == ball.to_bits(),
            "{out}"
        );
        assert!(landing["step"].as_u64().is_some_and(|s| s >= 1), "{out}");
        assert!(
            landing["impulse"].is_null(),
            "pair events carry no impulse: {out}"
        );
        let keys: Vec<(u64, u64)> = list
            .iter()
            .map(|e| (e["step"].as_u64().unwrap_or(0), e["seq"].as_u64().unwrap_or(0)))
            .collect();
        assert!(
            keys.windows(2).all(|w| w[0] < w[1]),
            "(step, seq) order: {keys:?}"
        );
        let latest = out["latest_step"].as_u64().expect("latest_step");
        assert!(latest >= keys.last().map_or(0, |k| k.0), "{out}");
        assert_eq!(out["truncated"], false, "{out}");

        let after = events(app.world_mut(), &json!({ "since_step": latest })).expect("events");
        assert_eq!(
            after["events"],
            json!([]),
            "nothing after the latest step: {after}"
        );
        let ended_only = events(app.world_mut(), &json!({ "kinds": ["collision_ended"] })).expect("events");
        assert!(
            ended_only["events"]
                .as_array()
                .is_some_and(|l| l.iter().all(|e| e["kind"] == "collision_ended")),
            "{ended_only}"
        );
        let bad = events(app.world_mut(), &json!({ "kinds": ["landed"] })).expect_err("unknown kind");
        assert!(format!("{bad:?}").contains("collision_started"), "{bad:?}");

        let stats = stats(app.world_mut(), &json!({})).expect("stats");
        assert!(stats["events_last_frame"].is_u64(), "{stats}");
    }

    #[test]
    fn stats_report_the_last_frames_queries() {
        let mut app = app_with_ground();
        app.update();
        {
            let queries = regia_physics::WorldQueries {
                world: app.world().resource::<regia_physics::PhysicsWorld>(),
                layers: None,
            };
            let ray = regia_physics::RayQuery::new(Vec3::Y, Vec3::NEG_Y, 5.0);
            let hits = queries.raycast_batch(&[ray; 20], &regia_physics::BatchOptions::new());
            assert!(hits.iter().all(Option::is_some), "the ground is below");
            let _ = queries.raycast(Vec3::Y, Vec3::Y, 5.0, regia_physics::QueryFilter::new());
        }
        app.update();
        let after = stats(app.world_mut(), &json!({})).expect("stats");
        assert_eq!(after["queries_last_frame"], 21, "{after}");
        assert_eq!(after["query_batches_last_frame"], 1, "{after}");
        assert!(
            after["query_ms_last_frame"].as_f64().is_some_and(|ms| ms > 0.0),
            "{after}"
        );
        app.update();
        let idle = stats(app.world_mut(), &json!({})).expect("stats");
        assert_eq!(idle["queries_last_frame"], 0, "{idle}");
        assert_eq!(idle["query_ms_last_frame"], 0.0, "{idle}");
    }

    #[test]
    fn events_without_physics_is_not_found() {
        let mut app = App::new();
        let error = events(app.world_mut(), &json!({})).expect_err("no physics world");
        assert!(format!("{error:?}").contains("PhysicsPlugin"), "{error:?}");
    }

    fn stats_digest(app: &mut App) -> String {
        stats(app.world_mut(), &json!({})).expect("stats")["digest"]
            .as_str()
            .expect("digest")
            .to_owned()
    }

    #[test]
    fn stats_without_physics_is_not_found() {
        let mut app = App::new();
        let error = stats(app.world_mut(), &json!({})).expect_err("no physics world");
        assert!(format!("{error:?}").contains("PhysicsPlugin"), "{error:?}");
    }

    #[test]
    fn parented_bodies_counts_the_play_world_check() {
        // Without the plugin the method refuses.
        let mut app = App::new();
        let error = parented_bodies(app.world_mut(), &json!({})).expect_err("no plugin");
        assert!(format!("{error:?}").contains("PhysicsPlugin"), "{error:?}");

        // With the resource present, the offending pair is counted once.
        let mut app = App::new();
        app.init_resource::<regia_physics::ParentedBodyWarnings>();
        let parent = app.world_mut().spawn_empty().id();
        let body = app
            .world_mut()
            .spawn((regia_physics::RigidBody::default(), ChildOf(parent)))
            .id();
        app.add_systems(PostUpdate, regia_physics::warn_parented_bodies);
        app.update();
        let out = parented_bodies(app.world_mut(), &json!({})).expect("counted");
        assert_eq!(out["count"], 1, "{out}");
        assert_eq!(out["bodies"][0]["entity"], body.to_bits());
        assert_eq!(out["bodies"][0]["parent"], parent.to_bits());
        let again = parented_bodies(app.world_mut(), &json!({})).expect("stable");
        assert_eq!(again, out, "a read does not change the count");
    }

    #[test]
    fn debug_draw_toggles_and_validates() {
        let mut app = app_with_ground();
        let off = debug_draw(app.world_mut(), &json!({})).expect("state");
        assert_eq!(off["on"], false);
        assert_eq!(off["collections"], 0);
        app.update();
        assert_eq!(
            debug_draw(app.world_mut(), &json!({})).expect("state")["collections"],
            0
        );
        let on = debug_draw(
            app.world_mut(),
            &json!({ "on": true, "kinds": ["contacts", "com"] }),
        )
        .expect("on");
        assert_eq!(on["on"], true);
        assert_eq!(on["kinds"], json!(["contacts", "com"]));
        app.update();
        let after = debug_draw(app.world_mut(), &json!({})).expect("state");
        assert!(after["collections"].as_u64().unwrap_or(0) >= 1, "{after}");
        for bad in [
            json!({ "on": 1 }),
            json!({ "kinds": "joints" }),
            json!({ "kinds": ["wheels"] }),
        ] {
            assert!(debug_draw(app.world_mut(), &bad).is_err(), "{bad}");
        }
        let unknown = debug_draw(app.world_mut(), &json!({ "kinds": ["wheels"] })).expect_err("unknown kind");
        assert!(
            format!("{unknown:?}").contains("physics_debug_kind_unknown"),
            "{unknown:?}"
        );
    }

    #[test]
    fn material_check_and_register() {
        let mut app = app_with_ground();
        let ok = material_check(
            app.world_mut(),
            &json!({ "ron": "(format_version: 1, name: \"ice\", friction: 0.02)" }),
        )
        .expect("valid");
        assert_eq!(ok["name"], "ice");
        assert_eq!(ok["friction"], 0.02f32 as f64);
        let bad = material_check(
            app.world_mut(),
            &json!({ "ron": "(format_version: 1, name: \"x\", friction: 9.0)" }),
        )
        .expect_err("out of range");
        assert!(format!("{bad:?}").contains("physmat_value"), "{bad:?}");
        let registered = material_register(
            app.world_mut(),
            &json!({ "ron": "(format_version: 1, name: \"ice\", friction: 0.02)" }),
        )
        .expect("registered");
        assert_eq!(registered["registered"], 1);
        let materials = app.world().resource::<regia_physics::PhysicsMaterials>();
        assert!(materials.get("ice").is_some());
    }

    /// ADR-7233: the closest point reports the outward normal and signed distance.
    #[test]
    fn closest_point_reports_normal_and_signed_distance() {
        let mut app = app_with_ground();
        let out = closest_point(app.world_mut(), &json!({ "point": [1.0, 2.0, 0.0] })).expect("works");
        assert_eq!(out["hit"]["normal"], json!([0.0, 1.0, 0.0]));
        assert_eq!(out["hit"]["distance"], json!(2.0));
        let inside = closest_point(app.world_mut(), &json!({ "point": [1.0, -0.25, 0.0] })).expect("works");
        assert_eq!(inside["hit"]["is_inside"], true);
        assert_eq!(inside["hit"]["normal"], json!([0.0, 1.0, 0.0]));
        assert_eq!(inside["hit"]["distance"], json!(-0.25));
    }

    /// A weightless dynamic ball moving along +x at 2 m/s, with a `Velocity` read-back.
    fn moving_ball(app: &mut App) -> regia_ecs::prelude::Entity {
        app.world_mut()
            .spawn((
                Transform::from_translation(Vec3::new(0.0, 5.0, 0.0)),
                RigidBody {
                    gravity_scale: 0.0,
                    can_sleep: false,
                    ..RigidBody::dynamic()
                },
                Collider {
                    shape: ColliderShape::Sphere { radius: 0.25 },
                    ..Collider::default()
                },
                regia_physics::Velocity {
                    linear: Vec3::new(2.0, 0.0, 0.0),
                    angular: Vec3::ZERO,
                },
            ))
            .id()
    }

    #[test]
    fn teleport_moves_a_body_and_keeps_or_clears_its_velocity() {
        let mut app = app_with_ground();
        let ball = moving_ball(&mut app);
        for _ in 0..3 {
            app.update();
        }
        let out = teleport(
            app.world_mut(),
            &json!({ "entity": ball.to_bits(), "position": [3.0, 4.0, 5.0], "velocity": "clear" }),
        )
        .expect("teleports");
        assert_eq!(out["velocity"], "clear");
        assert_eq!(out["position"], json!([3.0, 4.0, 5.0]));
        for _ in 0..3 {
            app.update();
        }
        let at = app.world().get::<Transform>(ball).map(|t| t.translation);
        assert_eq!(at, Some(Vec3::new(3.0, 4.0, 5.0)), "cleared: it stays");
        // Keep (the default) carries on at 2 m/s.
        let world = app.world_mut();
        if let Some(mut v) = world.get_mut::<regia_physics::Velocity>(ball) {
            v.linear = Vec3::new(2.0, 0.0, 0.0);
        }
        teleport(
            world,
            &json!({ "entity": ball.to_bits(), "position": [0.0, 8.0, 0.0] }),
        )
        .expect("keep");
        for _ in 0..3 {
            app.update();
        }
        let x = app
            .world()
            .get::<Transform>(ball)
            .map_or(0.0, |t| t.translation.x);
        assert!(x > 0.01, "kept velocity moves it on (x = {x})");

        // Refusals: a missing entity, an entity without a body, a bad velocity name, a bad rotation.
        let plain = app.world_mut().spawn(Transform::IDENTITY).id();
        for (params, code) in [
            (
                json!({ "entity": 4294967295u64 * 2, "position": [0, 0, 0] }),
                "F0003",
            ),
            (
                json!({ "entity": plain.to_bits(), "position": [0, 0, 0] }),
                "F0003",
            ),
            (
                json!({ "entity": ball.to_bits(), "position": [0, 0, 0], "velocity": "stop" }),
                "F0002",
            ),
            (
                json!({ "entity": ball.to_bits(), "position": [0, 0, 0], "rotation": [0, 0, 0, 0] }),
                "F0002",
            ),
            (json!({ "entity": ball.to_bits() }), "F0002"),
        ] {
            let err = teleport(app.world_mut(), &params).expect_err("refused");
            assert_eq!(
                err.data
                    .as_ref()
                    .and_then(|d| d.get("code"))
                    .and_then(Value::as_str),
                Some(code),
                "{params}"
            );
        }
    }

    /// The method end to end through the JSON-RPC dispatcher (schema row, permission, dispatch arm).
    #[test]
    fn teleport_dispatches_through_the_protocol() {
        use crate::dispatch::{AgentInbox, RateLimit, process_requests};
        use crate::protocol::Request;
        use crate::safety::{AgentConfig, AgentPermissions};
        use crate::server::Inbound;

        let mut app = app_with_ground();
        app.insert_resource(AgentPermissions {
            config: AgentConfig::default(),
            source: None,
        })
        .init_resource::<crate::safety::AuditLog>()
        .init_resource::<crate::safety::AgentSession>()
        .init_resource::<crate::playtest::AgentTimeControl>()
        .init_resource::<RateLimit>()
        .init_resource::<AppTypeRegistry>();
        let ball = moving_ball(&mut app);
        app.update();
        let (tx, rx) = crossbeam_channel::bounded(1);
        let (inbox_tx, inbox_rx) = crossbeam_channel::unbounded();
        inbox_tx
            .send(Inbound {
                request: Request {
                    jsonrpc: "2.0".into(),
                    id: Some(json!(7)),
                    method: "physics.teleport".into(),
                    params: json!({ "entity": ball.to_bits(), "position": [-4.0, 6.0, 1.0], "rotation": [0.0, 0.0, 0.0, 1.0], "velocity": "clear" }),
                },
                reply: tx,
            })
            .expect("queued");
        app.world_mut().insert_resource(AgentInbox(inbox_rx));
        process_requests(app.world_mut());
        let response = rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("answered");
        assert!(response.error.is_none(), "{:?}", response.error);
        let result = response.result.expect("a result");
        assert_eq!(result["entity"], json!(ball.to_bits()));
        for _ in 0..3 {
            app.update();
        }
        let at = app.world().get::<Transform>(ball).map(|t| t.translation);
        assert_eq!(at, Some(Vec3::new(-4.0, 6.0, 1.0)));
    }

    #[test]
    fn settings_switch_the_step_policy_and_stats_report_the_frame() {
        let mut app = app_with_ground();
        let read = settings(app.world_mut(), &json!({})).expect("read");
        assert_eq!(read["step_policy"], "fixed", "{read}");
        let set = settings(
            app.world_mut(),
            &json!({ "step_policy": { "even_split": { "max_step_ms": 20 } }, "max_substeps": 4 }),
        );
        if regia_physics::world::LOCKSTEP_REFUSES_EVEN_SPLIT {
            let error = set.expect_err("lockstep refuses even_split");
            assert!(
                format!("{error:?}").contains("lockstep_requires_fixed"),
                "{error:?}"
            );
            return;
        }
        let set = set.expect("set");
        assert_eq!(set["step_policy"]["even_split"]["max_step_ms"], 20.0, "{set}");
        assert_eq!(set["max_substeps"], 4, "{set}");
        // A 50 ms frame runs three even steps; a 200 ms frame hits the 4-step ceiling (80 ms).
        app.insert_resource(TimeUpdateStrategy::ManualDuration(
            std::time::Duration::from_millis(50),
        ));
        app.update();
        let frame = stats(app.world_mut(), &json!({})).expect("stats");
        assert_eq!(frame["steps_last_frame"], 3, "{frame}");
        let lengths = frame["step_lengths_ms_last_frame"].as_array().expect("lengths");
        let sum: f64 = lengths.iter().filter_map(Value::as_f64).sum();
        assert!((sum - 50.0).abs() < 1e-6, "{frame}");
        let before = frame["dropped_time_ms_total"].as_f64().expect("dropped");
        app.insert_resource(TimeUpdateStrategy::ManualDuration(
            std::time::Duration::from_millis(200),
        ));
        app.update();
        let slow = stats(app.world_mut(), &json!({})).expect("stats");
        assert_eq!(slow["steps_last_frame"], 4, "{slow}");
        let dropped = slow["dropped_time_ms_total"].as_f64().expect("dropped") - before;
        assert!((dropped - 120.0).abs() < 1e-6, "{slow}");
        // Back to fixed.
        let back = settings(app.world_mut(), &json!({ "step_policy": "fixed" })).expect("fixed");
        assert_eq!(back["step_policy"], "fixed", "{back}");
    }

    #[test]
    fn settings_refuse_bad_params() {
        let mut app = app_with_ground();
        for bad in [
            json!({ "step_policy": "even" }),
            json!({ "step_policy": { "even_split": { "max_step_ms": 0 } } }),
            json!({ "step_policy": { "even_split": { "max_step_ms": -5 } } }),
            json!({ "max_substeps": 65 }),
            json!({ "max_substeps": -1 }),
        ] {
            assert!(settings(app.world_mut(), &bad).is_err(), "{bad}");
        }
        let mut bare = App::new();
        let error = settings(bare.world_mut(), &json!({})).expect_err("no physics world");
        assert!(format!("{error:?}").contains("PhysicsPlugin"), "{error:?}");
    }

    #[test]
    fn body_collider_and_contact_pair_info_read_typed_snapshots() {
        let mut app = app_with_ground();
        let box_entity = app
            .world_mut()
            .spawn((
                Transform::from_translation(Vec3::new(0.0, 0.55, 0.0)),
                RigidBody::dynamic(),
                Collider {
                    shape: ColliderShape::Box {
                        half_extents: Vec3::splat(0.5),
                    },
                    friction: 0.7,
                    restitution: 0.1,
                    ..Collider::default()
                },
            ))
            .id();
        for _ in 0..30 {
            app.update();
        }

        let body = body_info(app.world_mut(), &json!({ "entity": box_entity.to_bits() }))
            .expect("physics.body_info");
        assert_eq!(body["kind"], "dynamic", "{body}");
        assert!(body["mass"].as_f64().is_some_and(|m| m > 0.0), "{body}");
        assert_eq!(body["colliders"].as_array().map(Vec::len), Some(1), "{body}");
        assert!(body["aabb"]["min"].is_array(), "{body}");

        let collider = collider_info(app.world_mut(), &json!({ "entity": box_entity.to_bits() }))
            .expect("physics.collider_info");
        assert!(collider["parent"].is_object(), "{collider}");
        assert_eq!(collider["sensor"], false, "{collider}");
        assert!(collider["collision_groups"]["memberships"].is_u64(), "{collider}");

        let pairs = contact_pairs(app.world_mut(), &json!({ "active_only": true, "limit": 16 }))
            .expect("physics.contact_pairs");
        assert!(
            pairs["count"].as_u64().is_some_and(|c| c >= 1),
            "resting box should report an active contact pair: {pairs}"
        );

        // Missing PhysicsWorld returns NOT_FOUND (F0003).
        let mut bare = App::new();
        assert!(body_info(bare.world_mut(), &json!({ "entity": 1 })).is_err());
        assert!(collider_info(bare.world_mut(), &json!({ "entity": 1 })).is_err());
        assert!(contact_pairs(bare.world_mut(), &json!({})).is_err());
        assert!(contact_pairs(app.world_mut(), &json!({ "limit": 0 })).is_err());
    }
}
