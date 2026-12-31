// SPDX-License-Identifier: MPL-2.0
//! Agent-protocol surface for geometry-only contact queries and report-only contacts
//! (book/agents/physics-contact-queries.md, ADR-16082): `physics.overlap_contacts`,
//! `physics.sweep_contacts`, `physics.signed_distance`, `physics.report_only` and
//! `physics.report_only_set`.
//!
//! The queries return the narrow phase's manifolds (points, normal, separation, feature ids) in
//! the order the facade guarantees: by collider handle, then by point. Normals point from the
//! query shape to the other collider; a negative separation is a penetration depth.

use regia_app::prelude::*;
use serde_json::{Value, json};

use crate::physics::{distance_param, queries, shape_from_params, vec3_param};
use crate::protocol::{self, RpcError};

/// The error for a refused contact query, with a stable lowercase code.
fn query_error(error: regia_physics::ContactQueryError) -> RpcError {
    use regia_physics::ContactQueryError as E;
    match error {
        E::InvalidShape => RpcError::new(
            protocol::INVALID_PARAMS,
            "contact_invalid_shape",
            error.to_string(),
            "query shapes are box, sphere or capsule",
        ),
        E::InvalidInput => RpcError::new(
            protocol::INVALID_PARAMS,
            "contact_invalid_input",
            error.to_string(),
            "positions, rotations, directions and distances must be finite; distances not negative",
        ),
        E::UnknownEntity => RpcError::new(
            protocol::NOT_FOUND,
            "contact_unknown_entity",
            error.to_string(),
            "list colliders with scene.query_entities { with: [\"Collider\"] }",
        ),
        E::Unsupported => RpcError::new(
            protocol::UNSUPPORTED,
            "contact_unsupported",
            error.to_string(),
            "contact queries run on the default phys_v2 backend (physics.backend)",
        ),
    }
}

fn v3(v: regia_core::math::Vec3) -> Value {
    json!([v.x, v.y, v.z])
}

/// The optional `rotation` quaternion `[x, y, z, w]` (identity when absent).
fn rotation_param(params: &Value) -> Result<regia_core::math::Quat, RpcError> {
    match params.get("rotation") {
        None | Some(Value::Null) => Ok(regia_core::math::Quat::IDENTITY),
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
            Ok(q.normalize())
        }
        Some(_) => Err(RpcError::invalid_params("`rotation` must be [x, y, z, w]")),
    }
}

/// The required `shape` and the pose from `position` and `rotation`.
fn shape_and_pose(
    params: &Value,
) -> Result<(regia_physics::ColliderShape, regia_scene::Transform), RpcError> {
    let shape_value = params.get("shape").ok_or_else(|| {
        RpcError::invalid_params("`shape` ({kind: \"box\"|\"sphere\"|\"capsule\", ...}) is required")
    })?;
    let shape = shape_from_params(shape_value)?;
    let pose = regia_scene::Transform {
        translation: vec3_param(params, "position")?,
        rotation: rotation_param(params)?,
        ..regia_scene::Transform::default()
    };
    Ok((shape, pose))
}

fn filter_param(params: &Value) -> Result<regia_physics::QueryFilter<'static>, RpcError> {
    let exclude_sensors = crate::params::opt_bool(params, "exclude_sensors")?.unwrap_or(true);
    let filter = regia_physics::QueryFilter::new();
    Ok(if exclude_sensors {
        filter.exclude_sensors()
    } else {
        filter
    })
}

/// The optional non-negative `margin` in meters.
fn margin_param(params: &Value, default: f32) -> Result<f32, RpcError> {
    match crate::params::opt_f64(params, "margin")? {
        None => Ok(default),
        Some(m) if (m as f32).is_finite() && m >= 0.0 => Ok(m as f32),
        Some(_) => Err(RpcError::invalid_params("`margin` must be a finite number >= 0")),
    }
}

fn manifold_json(m: &regia_physics::ContactManifold) -> Value {
    let points: Vec<Value> = m
        .points()
        .iter()
        .map(|p| {
            json!({
                "point": v3(p.point),
                "on_query": v3(p.on_query),
                "on_other": v3(p.on_other),
                "separation": p.separation,
                "feature_id": p.feature_id,
                "triangle_index": p.triangle_index,
            })
        })
        .collect();
    json!({
        "entity": m.entity.to_bits(),
        "collider": [m.collider.raw, m.collider.generation],
        "query_part": m.query_part,
        "other_part": m.other_part,
        "normal": v3(m.normal),
        "points": points,
    })
}

/// `physics.overlap_contacts`: every collider overlapping a query shape, with its manifold.
pub fn overlap_contacts(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let (shape, pose) = shape_and_pose(params)?;
    let options = regia_physics::ContactQueryOptions {
        margin: margin_param(params, 0.0)?,
    };
    let filter = filter_param(params)?;
    let q = queries(world)?;
    let manifolds = q
        .overlap_contacts(&shape, pose, options, filter)
        .map_err(query_error)?;
    let contacts: Vec<Value> = manifolds.iter().map(manifold_json).collect();
    let count = contacts.len();
    Ok(json!({ "contacts": contacts, "count": count }))
}

/// `physics.overlap_contacts_batch`: independently filtered queries in input order.
pub fn overlap_contacts_batch(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let items = params
        .get("queries")
        .and_then(Value::as_array)
        .ok_or_else(|| RpcError::invalid_params("`queries` must be an array"))?;
    if items.len() > 10_000 {
        return Err(RpcError::invalid_params("`queries` is limited to 10000 entries"));
    }
    let parsed: Vec<_> = items
        .iter()
        .map(shape_and_pose)
        .collect::<Result<_, RpcError>>()?;
    let inputs: Vec<_> = parsed
        .iter()
        .zip(items)
        .map(|((shape, pose), item)| {
            Ok(regia_physics::ContactBatchQuery {
                shape,
                pose: *pose,
                filter: filter_param(item)?,
            })
        })
        .collect::<Result<_, RpcError>>()?;
    let options = regia_physics::ContactQueryOptions {
        margin: margin_param(params, 0.0)?,
    };
    let mut out = regia_physics::ContactBatch::default();
    let q = queries(world)?;
    q.overlap_contacts_batch_into(&inputs, options, &regia_physics::ComputeExecutor, &mut out);
    let results: Vec<_> = (0..items.len()).map(|i| match out.query(i) {
        Some(Ok(contacts)) => json!({ "contacts": contacts.iter().map(manifold_json).collect::<Vec<_>>(), "count": contacts.len() }),
        Some(Err(error)) => json!({ "error": query_error(error) }),
        None => json!({ "error": query_error(regia_physics::ContactQueryError::InvalidInput) }),
    }).collect();
    Ok(json!({"results": results, "count": results.len()}))
}

/// `physics.sweep_contacts`: the first collider a shape hits moving along `direction` (or every
/// hit in time-of-impact order with `all: true`), with the manifold at impact.
pub fn sweep_contacts(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let (shape, pose) = shape_and_pose(params)?;
    let direction = vec3_param(params, "direction")?;
    let max_distance = distance_param(params, "max_distance", 100.0)?;
    let options = regia_physics::SweepOptions {
        all_hits: crate::params::opt_bool(params, "all")?.unwrap_or(false),
        contact_margin: margin_param(params, regia_physics::contact_manifold::SWEEP_CONTACT_MARGIN)?,
    };
    let filter = filter_param(params)?;
    let q = queries(world)?;
    let found = q
        .sweep_contacts(&shape, pose, direction, max_distance, options, filter)
        .map_err(query_error)?;
    let hits: Vec<Value> = found
        .iter()
        .map(|h| {
            json!({
                "entity": h.entity.to_bits(),
                "collider": [h.collider.raw, h.collider.generation],
                "toi": h.toi,
                "normal": v3(h.normal),
                "on_query": v3(h.on_query),
                "on_other": v3(h.on_other),
                "manifolds": h.manifolds.iter().map(manifold_json).collect::<Vec<_>>(),
            })
        })
        .collect();
    let count = hits.len();
    Ok(json!({ "hits": hits, "count": count }))
}

/// `physics.signed_distance`: signed distances from a query shape to the colliders within
/// `max_distance` (negative when overlapping), nearest first with `all: true`, else the nearest.
pub fn signed_distance(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let (shape, pose) = shape_and_pose(params)?;
    let max_distance = distance_param(params, "max_distance", 10.0)?;
    let all = crate::params::opt_bool(params, "all")?.unwrap_or(false);
    let filter = filter_param(params)?;
    let q = queries(world)?;
    let mut found = q
        .signed_distance(&shape, pose, max_distance, filter)
        .map_err(query_error)?;
    if !all {
        let nearest = found
            .iter()
            .enumerate()
            .min_by(|a, b| a.1.distance.total_cmp(&b.1.distance))
            .map(|(i, _)| i);
        found = nearest.map(|i| vec![found[i]]).unwrap_or_default();
    }
    let results: Vec<Value> = found
        .iter()
        .map(|d| {
            json!({
                "entity": d.entity.to_bits(),
                "collider": [d.collider.raw, d.collider.generation],
                "distance": d.distance,
                "normal": v3(d.normal),
                "on_query": v3(d.on_query),
                "on_other": v3(d.on_other),
            })
        })
        .collect();
    let count = results.len();
    Ok(json!({ "results": results, "count": count }))
}

fn physics_world(world: &mut World) -> Result<Mut<'_, regia_physics::PhysicsWorld>, RpcError> {
    world
        .get_resource_mut::<regia_physics::PhysicsWorld>()
        .ok_or_else(|| {
            RpcError::not_found(
                "no PhysicsWorld in this app",
                "add regia_physics::PhysicsPlugin so physics queries have a world to run against",
            )
        })
}

fn report_only_json(physics: &regia_physics::PhysicsWorld) -> Value {
    let rules = physics.report_only_rules();
    let pairs: Vec<Value> = rules
        .pairs()
        .map(|(a, b)| {
            json!([
                physics.entity_of(a).map(Entity::to_bits),
                physics.entity_of(b).map(Entity::to_bits),
            ])
        })
        .collect();
    let contacts: Vec<Value> = physics
        .reported_contacts()
        .iter()
        .map(|c| {
            let mut m = manifold_json(&c.manifold);
            m["entity_a"] = json!(c.entity_a.to_bits());
            m
        })
        .collect();
    let count = contacts.len();
    json!({
        "groups": rules.groups,
        "pairs": pairs,
        "contacts": contacts,
        "count": count,
    })
}

/// `physics.report_only`: the report-only rules and the manifolds reported for those pairs at
/// the start of the last physics step.
pub fn report_only(world: &mut World, _params: &Value) -> Result<Value, RpcError> {
    let physics = physics_world(world)?;
    Ok(report_only_json(&physics))
}

/// The collider of `bits`, or the stable error naming the entity.
fn collider_of_bits(
    physics: &regia_physics::PhysicsWorld,
    bits: u64,
) -> Result<regia_physics::ColliderHandle, RpcError> {
    Entity::try_from_bits(bits)
        .and_then(|e| physics.collider_of(e))
        .ok_or_else(|| {
            RpcError::new(
                protocol::NOT_FOUND,
                "contact_unknown_entity",
                format!("entity {bits} has no live collider"),
                "list colliders with scene.query_entities { with: [\"Collider\"] }",
            )
        })
}

/// `physics.report_only_set`: replaces the report-only rules. Listed entity pairs and pairs where
/// either collider is in `groups` have their manifolds reported and get no solver response.
pub fn report_only_set(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let groups = match crate::params::opt_u64(params, "groups")? {
        None => 0,
        Some(g) => u32::try_from(g).map_err(|_| RpcError::invalid_params("`groups` must fit in 32 bits"))?,
    };
    let mut physics = physics_world(world)?;
    let mut rules = regia_physics::ReportOnlyRules::default();
    rules.groups = groups;
    if let Some(items) = crate::params::opt_array(params, "pairs")? {
        for item in items {
            let pair = item
                .as_array()
                .filter(|p| p.len() == 2)
                .ok_or_else(|| RpcError::invalid_params("`pairs` must be a list of [entity, entity]"))?;
            let mut ends = [0u64; 2];
            for (slot, v) in ends.iter_mut().zip(pair) {
                *slot = v
                    .as_u64()
                    .ok_or_else(|| RpcError::invalid_params("`pairs` entries must be entity ids"))?;
            }
            let a = collider_of_bits(&physics, ends[0])?;
            let b = collider_of_bits(&physics, ends[1])?;
            rules.add_pair(a, b);
        }
    }
    physics.set_report_only_rules(rules);
    Ok(report_only_json(&physics))
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_core::math::Vec3;
    use regia_physics::{Collider, ColliderShape, RigidBody};
    use regia_scene::Transform;

    /// A headless app with physics and a ground plate (top at y = 0).
    fn app_with_ground() -> (App, Entity) {
        let mut app = App::new();
        app.add_plugins((MinimalPlugins, regia_physics::PhysicsPlugin))
            .insert_resource(TimeUpdateStrategy::ManualDuration(
                std::time::Duration::from_millis(16),
            ));
        let ground = app
            .world_mut()
            .spawn((
                Transform::from_translation(Vec3::new(0.0, -0.5, 0.0)),
                RigidBody::static_body(),
                Collider {
                    shape: ColliderShape::Box {
                        half_extents: Vec3::new(10.0, 0.5, 10.0),
                    },
                    ..Collider::default()
                },
            ))
            .id();
        for _ in 0..3 {
            app.update();
        }
        (app, ground)
    }

    #[test]
    fn batch_contacts_match_single_rpc_answers_in_order_without_changing_state() {
        let (mut app, _) = app_with_ground();
        let physics = app.world().resource::<regia_physics::PhysicsWorld>();
        let before = (physics.backend_state_hash(), physics.state_digest());
        let inputs = vec![
            json!({"shape": {"kind": "sphere", "radius": 0.5}, "position": [0, 0.25, 0]}),
            json!({"shape": {"kind": "box", "half_extents": [0.5, 0.5, 0.5]}, "position": [100, 100, 0], "exclude_sensors": false}),
        ];
        let expected: Vec<_> = inputs
            .iter()
            .map(|input| overlap_contacts(app.world_mut(), input).expect("single contact query"))
            .collect();
        assert!(expected[0]["count"].as_u64().is_some_and(|n| n > 0));
        assert_eq!(expected[1]["count"], 0);
        let answer =
            overlap_contacts_batch(app.world_mut(), &json!({"queries": inputs})).expect("contact batch");
        assert_eq!(answer["count"], 2);
        assert_eq!(answer["results"], json!(expected));
        let physics = app.world().resource::<regia_physics::PhysicsWorld>();
        assert_eq!((physics.backend_state_hash(), physics.state_digest()), before);
    }

    #[test]
    fn overlap_sweep_and_distance_against_the_ground() {
        let (mut app, ground) = app_with_ground();
        let sphere = json!({ "kind": "sphere", "radius": 0.5 });
        let out = overlap_contacts(
            app.world_mut(),
            &json!({ "shape": sphere, "position": [0, 0.4, 0] }),
        )
        .expect("overlap");
        assert_eq!(out["count"], 1, "{out}");
        assert_eq!(out["contacts"][0]["entity"], ground.to_bits());
        let normal_y = out["contacts"][0]["normal"][1].as_f64().unwrap_or(0.0);
        assert!(
            (normal_y + 1.0).abs() < 1e-3,
            "query-to-other normal points down: {out}"
        );
        let sep = out["contacts"][0]["points"][0]["separation"]
            .as_f64()
            .unwrap_or(0.0);
        assert!((sep + 0.1).abs() < 1e-3, "{out}");

        let out = sweep_contacts(
            app.world_mut(),
            &json!({ "shape": sphere, "position": [0, 3, 0], "direction": [0, -1, 0], "max_distance": 10 }),
        )
        .expect("sweep");
        assert_eq!(out["count"], 1, "{out}");
        let toi = out["hits"][0]["toi"].as_f64().unwrap_or(0.0);
        assert!((toi - 2.5).abs() < 1e-2, "{out}");

        let out = signed_distance(
            app.world_mut(),
            &json!({ "shape": sphere, "position": [0, 1.5, 0] }),
        )
        .expect("distance");
        let d = out["results"][0]["distance"].as_f64().unwrap_or(0.0);
        assert!((d - 1.0).abs() < 1e-3, "{out}");
    }

    #[test]
    fn report_only_set_round_trips() {
        let (mut app, ground) = app_with_ground();
        let out = report_only_set(
            app.world_mut(),
            &json!({ "groups": 2, "pairs": [[ground.to_bits(), ground.to_bits()]] }),
        )
        .expect("set");
        assert_eq!(out["groups"], 2);
        assert_eq!(out["pairs"].as_array().map(Vec::len), Some(1));
        let err =
            report_only_set(app.world_mut(), &json!({ "pairs": [[1, 2]] })).expect_err("unknown entity");
        assert_eq!(err.code, protocol::NOT_FOUND);
        let out = report_only_set(app.world_mut(), &json!({})).expect("clear");
        assert_eq!(out["groups"], 0);
        assert_eq!(out["pairs"].as_array().map(Vec::len), Some(0));
    }

    #[test]
    fn methods_report_a_missing_world() {
        let mut world = World::new();
        let params = json!({ "shape": { "kind": "sphere", "radius": 1.0 }, "position": [0, 0, 0] });
        for f in [overlap_contacts, signed_distance, report_only] {
            let err = f(&mut world, &params).expect_err("no physics world");
            assert_eq!(err.code, protocol::NOT_FOUND);
        }
    }

    #[test]
    fn bad_params_are_refused() {
        let mut world = World::new();
        let no_shape = json!({ "position": [0, 0, 0] });
        assert_eq!(
            overlap_contacts(&mut world, &no_shape)
                .expect_err("no shape")
                .code,
            protocol::INVALID_PARAMS
        );
        let bad_margin =
            json!({ "shape": { "kind": "sphere", "radius": 1.0 }, "position": [0, 0, 0], "margin": -1 });
        assert_eq!(
            overlap_contacts(&mut world, &bad_margin)
                .expect_err("bad margin")
                .code,
            protocol::INVALID_PARAMS
        );
        let bad_rotation = json!({ "shape": { "kind": "sphere", "radius": 1.0 }, "position": [0, 0, 0], "rotation": [0, 0, 0, 0] });
        assert_eq!(
            signed_distance(&mut world, &bad_rotation)
                .expect_err("zero rotation")
                .code,
            protocol::INVALID_PARAMS
        );
    }
}
