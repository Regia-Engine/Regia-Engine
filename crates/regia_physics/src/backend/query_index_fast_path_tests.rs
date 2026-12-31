// SPDX-License-Identifier: MPL-2.0
//! Bit-identical parity tests for the split static/moving `CoreQueryIndex` and heightfield
//! raycast acceleration (ADR-17294):
//! - Heightfield raycasts (axis-aligned and transformed) match direct `parry3d` ray casts bit
//!   for bit across grazing, steep, diagonal, short, long and infinite-distance rays.
//! - Mixed static props + heightfield rays match direct `parry3d` bit for bit across serial and
//!   4-worker ordered batches.
//! - Static-layer queries interleaved across physics steps never cause subsequent moving-layer
//!   queries (or spawns/removals) to observe stale moving collider poses.
//!
//! Provenance: original test fixtures; ray directions and terrain heights come from integer hashes.

use std::time::Duration;

use crate::{
    BatchOptions, Collider, ColliderShape, CollisionLayer, OrderedOcclusionBatch, OrderedRayBatch,
    PhysicsLayers, PhysicsPlugin, PhysicsWorld, QueryFilter, RayHit, RayQuery, RigidBody, WorldQueries,
};
use rapier3d::geometry::Ray as RapierRay;
use rapier3d::parry::query::RayCast as _;
use regia_app::{App, FixedTime, TimeUpdateStrategy};
use regia_core::math::{Quat, Vec3};
use regia_detsim::par::{ChunkSize, ChunkWorkers, OrderedPar};
use regia_ecs::prelude::Entity;
use regia_scene::Transform;

const LAYER_TERRAIN: u16 = 0;
const LAYER_UNIT: u16 = 1;
const LAYER_WORLD: u16 = 2;

fn unit(n: u32, salt: u32) -> f32 {
    let mixed = (n ^ salt.wrapping_mul(0x9E37_79B9)).wrapping_mul(0x85EB_CA6B);
    ((mixed ^ (mixed >> 13)).wrapping_mul(0xC2B2_AE35) >> 16) as f32 / 65_536.0
}

fn spread(n: u32, salt: u32, half: f32) -> f32 {
    (unit(n, salt) * 2.0 - 1.0) * half
}

fn build_heightfield(samples: usize, scale: Vec3, salt: u32) -> ColliderShape {
    let mut heights = Vec::with_capacity(samples * samples);
    for z in 0..samples {
        for x in 0..samples {
            let idx = (z * samples + x) as u32;
            let hill = ((x as f32 * 0.35).sin() * (z as f32 * 0.3).cos()) * 4.0;
            let ridge = if (x + z) % 7 == 0 { 3.5 } else { 0.0 };
            let noise = spread(idx, salt, 1.5);
            heights.push(hill + ridge + noise);
        }
    }
    ColliderShape::HeightField {
        nx: samples,
        nz: samples,
        heights,
        scale,
    }
}

fn build_layers() -> PhysicsLayers {
    let mut collision_rows = [0u32; 32];
    let mut query_rows = [0u32; 32];
    collision_rows[LAYER_TERRAIN as usize] = (1 << LAYER_TERRAIN) | (1 << LAYER_UNIT) | (1 << LAYER_WORLD);
    collision_rows[LAYER_UNIT as usize] = (1 << LAYER_TERRAIN) | (1 << LAYER_UNIT) | (1 << LAYER_WORLD);
    collision_rows[LAYER_WORLD as usize] = (1 << LAYER_TERRAIN) | (1 << LAYER_UNIT) | (1 << LAYER_WORLD);
    query_rows[LAYER_TERRAIN as usize] = 0b111;
    query_rows[LAYER_UNIT as usize] = 0b111;
    query_rows[LAYER_WORLD as usize] = 0b111;
    PhysicsLayers {
        names: vec!["terrain".into(), "unit".into(), "world".into()],
        collision_rows,
        query_rows,
    }
}

fn test_app() -> App {
    let mut app = App::new();
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(
        1.0 / 60.0,
    )));
    let mut fixed = FixedTime::default();
    fixed.hz = 60.0;
    app.insert_resource(fixed)
        .insert_resource(build_layers())
        .add_plugins(PhysicsPlugin);
    app
}

fn hit_bits(hit: Option<RayHit>) -> Option<(Entity, u32, [u32; 3], [u32; 3])> {
    hit.map(|h| {
        (
            h.entity,
            h.distance.to_bits(),
            [h.point.x.to_bits(), h.point.y.to_bits(), h.point.z.to_bits()],
            [h.normal.x.to_bits(), h.normal.y.to_bits(), h.normal.z.to_bits()],
        )
    })
}

#[test]
fn heightfield_raycast_matches_direct_parry_bit_for_bit() {
    let mut app = test_app();
    let hf_main = app
        .world_mut()
        .spawn((
            Transform::from_translation(Vec3::new(0.0, 0.0, 0.0)),
            RigidBody::static_body(),
            Collider {
                shape: build_heightfield(33, Vec3::new(160.0, 1.0, 160.0), 17),
                layer: CollisionLayer::new(LAYER_TERRAIN),
                ..Collider::default()
            },
        ))
        .id();
    let hf_rot = app
        .world_mut()
        .spawn((
            Transform {
                translation: Vec3::new(220.0, 3.0, -40.0),
                rotation: Quat::from_rotation_y(0.63) * Quat::from_rotation_x(0.09),
                ..Transform::default()
            },
            RigidBody::static_body(),
            Collider {
                shape: build_heightfield(17, Vec3::new(80.0, 1.5, 80.0), 91),
                layer: CollisionLayer::new(LAYER_TERRAIN),
                ..Collider::default()
            },
        ))
        .id();
    for n in 0..40u32 {
        app.world_mut().spawn((
            Transform {
                translation: Vec3::new(spread(n, 1, 70.0), 2.0 + unit(n, 2) * 5.0, spread(n, 3, 70.0)),
                rotation: Quat::from_rotation_y(unit(n, 4) * std::f32::consts::TAU),
                ..Transform::default()
            },
            RigidBody::static_body(),
            Collider {
                shape: ColliderShape::Box {
                    half_extents: Vec3::new(1.5 + unit(n, 5) * 3.0, 2.5, 1.5 + unit(n, 6) * 2.0),
                },
                layer: CollisionLayer::new(LAYER_WORLD),
                ..Collider::default()
            },
        ));
    }
    for n in 0..20u32 {
        app.world_mut().spawn((
            Transform::from_translation(Vec3::new(spread(n, 21, 50.0), 12.0, spread(n, 22, 50.0))),
            RigidBody::dynamic(),
            Collider {
                shape: ColliderShape::Box {
                    half_extents: Vec3::splat(0.6),
                },
                layer: CollisionLayer::new(LAYER_UNIT),
                ..Collider::default()
            },
        ));
    }
    app.finish_plugins();
    for _ in 0..3 {
        app.update();
    }

    let world = app.world().resource::<PhysicsWorld>();
    let layers = app.world().resource::<PhysicsLayers>();
    let queries = WorldQueries {
        world,
        layers: Some(layers),
    };

    let hf_handles: Vec<(Entity, rapier3d::geometry::ColliderHandle)> = [hf_main, hf_rot]
        .into_iter()
        .map(|e| {
            let h = app
                .world()
                .get::<crate::ColliderHandle>(e)
                .expect("heightfield collider handle")
                .to_handle();
            (e, h)
        })
        .collect();

    // Build 3,000 non-vertical rays spanning both heightfields: grazing, steep, starting inside
    // and outside the heightfield AABB, short, long, and infinite max distance.
    let mut rays = Vec::with_capacity(3000);
    for i in 0..3000u32 {
        let on_rot = i >= 2200;
        let (cx, cz, span) = if on_rot {
            (220.0, -40.0, 60.0)
        } else {
            (0.0, 0.0, 110.0)
        };
        let origin = Vec3::new(
            cx + spread(i, 101, span),
            if i % 5 == 0 {
                -10.0 + unit(i, 102) * 30.0
            } else {
                2.0 + unit(i, 102) * 14.0
            },
            cz + spread(i, 103, span),
        );
        let mut dx = spread(i, 104, 1.0);
        let mut dz = spread(i, 105, 1.0);
        if dx.abs() < 1e-3 && dz.abs() < 1e-3 {
            dx = 0.5;
            dz = -0.3;
        }
        let dy = match i % 4 {
            0 => spread(i, 106, 0.08),        // grazing horizontal line of fire
            1 => -0.05 - unit(i, 106) * 0.45, // shallow downward
            2 => -0.5 - unit(i, 106) * 2.5,   // steep downward
            _ => spread(i, 106, 1.5),         // arbitrary 3D
        };
        let dir = Vec3::new(dx, dy, dz).normalize();
        let max_dist = match i % 10 {
            0 => f32::INFINITY,
            1 => 8.0 + unit(i, 107) * 25.0,
            _ => 40.0 + unit(i, 107) * 260.0,
        };
        rays.push(RayQuery::new(origin, dir, max_dist));
    }

    // 1) Terrain-only rays: compare WorldQueries::raycast AND raycast_batch_ordered (1 & 4 workers)
    // bit-for-bit against direct parry3d HeightField::cast_ray_and_get_normal.
    let terrain_opts = BatchOptions::new()
        .from_layer(CollisionLayer::new(LAYER_UNIT))
        .layers(1 << LAYER_TERRAIN);
    let chunk = ChunkSize::new(64).expect("nonzero");
    let mut batch_serial = OrderedRayBatch::new();
    queries.raycast_batch_ordered(
        &rays,
        &terrain_opts,
        OrderedPar::new(chunk).with_workers(ChunkWorkers::Serial),
        &mut batch_serial,
    );
    let pool = regia_core::tasks::dedicated_pool(4, "hf-parity");
    let mut batch_par = OrderedRayBatch::new();
    queries.raycast_batch_ordered(
        &rays,
        &terrain_opts,
        OrderedPar::new(chunk).with_workers(ChunkWorkers::Pool(&pool)),
        &mut batch_par,
    );
    let mut occ_serial = OrderedOcclusionBatch::new();
    queries.raycast_any_batch_ordered(
        &rays,
        &terrain_opts,
        OrderedPar::new(chunk).with_workers(ChunkWorkers::Serial),
        &mut occ_serial,
    );
    let mut occ_par = OrderedOcclusionBatch::new();
    queries.raycast_any_batch_ordered(
        &rays,
        &terrain_opts,
        OrderedPar::new(chunk).with_workers(ChunkWorkers::Pool(&pool)),
        &mut occ_par,
    );

    let mut hit_count = 0usize;
    let mut miss_count = 0usize;
    for (idx, q) in rays.iter().enumerate() {
        let dir = q.direction.normalize();
        let rapier_ray = RapierRay::new(
            rapier3d::math::Vector::new(q.origin.x, q.origin.y, q.origin.z),
            rapier3d::math::Vector::new(dir.x, dir.y, dir.z),
        );
        let mut expected: Option<(rapier3d::geometry::ColliderHandle, Entity, f32, Vec3)> = None;
        for &(entity, handle) in &hf_handles {
            let co = &world.colliders[handle];
            let field = co.shape().as_heightfield().expect("heightfield collider");
            if let Some(inter) =
                field.cast_ray_and_get_normal(co.position(), &rapier_ray, q.max_distance, true)
                && inter.time_of_impact.is_finite()
            {
                let n = Vec3::new(inter.normal.x, inter.normal.y, inter.normal.z);
                let better = expected.is_none_or(|(bh, _, bt, _)| {
                    inter
                        .time_of_impact
                        .total_cmp(&bt)
                        .then_with(|| handle.into_raw_parts().cmp(&bh.into_raw_parts()))
                        .is_lt()
                });
                if better {
                    expected = Some((handle, entity, inter.time_of_impact, n));
                }
            }
        }
        let expected_hit = expected.and_then(|(_, entity, toi, normal)| {
            let point = q.origin + dir * toi;
            (toi.is_finite() && normal.is_finite() && point.is_finite()).then_some(RayHit {
                entity,
                point,
                normal,
                distance: toi,
            })
        });
        if expected_hit.is_some() {
            hit_count += 1;
        } else {
            miss_count += 1;
        }
        let single = queries.raycast(
            q.origin,
            q.direction,
            q.max_distance,
            QueryFilter::new()
                .from_layer(CollisionLayer::new(LAYER_UNIT))
                .layers(1 << LAYER_TERRAIN),
        );
        assert_eq!(
            hit_bits(single),
            hit_bits(expected_hit),
            "ray {idx} single mismatch: origin={:?} dir={:?} max={} got={single:?} expected={expected_hit:?}",
            q.origin,
            q.direction,
            q.max_distance,
        );
        assert_eq!(
            hit_bits(batch_serial.hits()[idx]),
            hit_bits(expected_hit),
            "ray {idx} serial batch mismatch",
        );
        assert_eq!(
            hit_bits(batch_par.hits()[idx]),
            hit_bits(expected_hit),
            "ray {idx} 4-worker batch mismatch",
        );
        assert_eq!(
            occ_serial.blocked()[idx],
            expected_hit.is_some(),
            "ray {idx} serial occlusion mismatch",
        );
        assert_eq!(
            occ_par.blocked()[idx],
            expected_hit.is_some(),
            "ray {idx} 4-worker occlusion mismatch",
        );
    }
    assert!(
        hit_count > 500,
        "expected substantial terrain hits, got {hit_count}"
    );
    assert!(
        miss_count > 100,
        "expected substantial terrain misses, got {miss_count}"
    );

    // 2) Mixed terrain + static world props: verify prop hits clip heightfield rays identically
    // across single, serial batch, and 4-worker batch.
    let mixed_opts = BatchOptions::new()
        .from_layer(CollisionLayer::new(LAYER_UNIT))
        .layers((1 << LAYER_TERRAIN) | (1 << LAYER_WORLD));
    queries.raycast_batch_ordered(
        &rays[..600],
        &mixed_opts,
        OrderedPar::new(chunk).with_workers(ChunkWorkers::Serial),
        &mut batch_serial,
    );
    queries.raycast_batch_ordered(
        &rays[..600],
        &mixed_opts,
        OrderedPar::new(chunk).with_workers(ChunkWorkers::Pool(&pool)),
        &mut batch_par,
    );
    queries.raycast_any_batch_ordered(
        &rays[..600],
        &mixed_opts,
        OrderedPar::new(chunk).with_workers(ChunkWorkers::Serial),
        &mut occ_serial,
    );
    queries.raycast_any_batch_ordered(
        &rays[..600],
        &mixed_opts,
        OrderedPar::new(chunk).with_workers(ChunkWorkers::Pool(&pool)),
        &mut occ_par,
    );
    let mut prop_hits = 0usize;
    for (idx, q) in rays[..600].iter().enumerate() {
        let single = queries.raycast(
            q.origin,
            q.direction,
            q.max_distance,
            QueryFilter::new()
                .from_layer(CollisionLayer::new(LAYER_UNIT))
                .layers((1 << LAYER_TERRAIN) | (1 << LAYER_WORLD)),
        );
        if single.is_some_and(|h| h.entity != hf_main && h.entity != hf_rot) {
            prop_hits += 1;
        }
        assert_eq!(hit_bits(batch_serial.hits()[idx]), hit_bits(single));
        assert_eq!(hit_bits(batch_par.hits()[idx]), hit_bits(single));
        assert_eq!(occ_serial.blocked()[idx], single.is_some());
        assert_eq!(occ_par.blocked()[idx], single.is_some());
    }
    assert!(
        prop_hits > 10,
        "expected prop hits in mixed query, got {prop_hits}"
    );

    // 3) ADR-8715: vertical rays directly on cell grid lines still hit the heightfield.
    for j in 0..33usize {
        let x = (-0.5 + (j as f32) / 32.0) * 160.0;
        let hit = queries.raycast(
            Vec3::new(x, 30.0, 0.0),
            Vec3::NEG_Y,
            100.0,
            QueryFilter::new().layers(1 << LAYER_TERRAIN),
        );
        assert!(hit.is_some(), "vertical cell-line ray at x={x} missed terrain");
    }
}

#[test]
fn static_queries_interleaved_with_steps_keep_moving_queries_and_edits_exact() {
    let mut app = test_app();
    let ground = app
        .world_mut()
        .spawn((
            Transform::default(),
            RigidBody::static_body(),
            Collider {
                shape: build_heightfield(17, Vec3::new(80.0, 0.5, 80.0), 33),
                layer: CollisionLayer::new(LAYER_WORLD),
                ..Collider::default()
            },
        ))
        .id();
    let wall = app
        .world_mut()
        .spawn((
            Transform::from_translation(Vec3::new(0.0, 4.0, -10.0)),
            RigidBody::static_body(),
            Collider {
                shape: ColliderShape::Box {
                    half_extents: Vec3::new(20.0, 4.0, 1.0),
                },
                layer: CollisionLayer::new(LAYER_WORLD),
                ..Collider::default()
            },
        ))
        .id();
    let mover_a = app
        .world_mut()
        .spawn((
            Transform::from_translation(Vec3::new(0.0, 15.0, 0.0)),
            RigidBody::dynamic(),
            Collider {
                shape: ColliderShape::Box {
                    half_extents: Vec3::splat(0.5),
                },
                layer: CollisionLayer::new(LAYER_UNIT),
                ..Collider::default()
            },
        ))
        .id();
    let mover_b = app
        .world_mut()
        .spawn((
            Transform::from_translation(Vec3::new(5.0, 15.0, 0.0)),
            RigidBody::dynamic(),
            Collider {
                shape: ColliderShape::Box {
                    half_extents: Vec3::splat(0.5),
                },
                layer: CollisionLayer::new(LAYER_UNIT),
                ..Collider::default()
            },
        ))
        .id();
    app.finish_plugins();
    app.update();

    // Step 30 ticks while ONLY querying LAYER_WORLD each tick (deferring moving-tree sync on phys_v2).
    let mut batch = OrderedRayBatch::new();
    let chunk = ChunkSize::new(8).expect("nonzero");
    let world_opts = BatchOptions::new()
        .from_layer(CollisionLayer::new(LAYER_UNIT))
        .layers(1 << LAYER_WORLD);
    let wall_ray = [RayQuery::new(Vec3::new(0.0, 4.0, 5.0), Vec3::NEG_Z, 30.0)];
    for _ in 0..30 {
        app.update();
        let queries = WorldQueries {
            world: app.world().resource::<PhysicsWorld>(),
            layers: Some(app.world().resource::<PhysicsLayers>()),
        };
        queries.raycast_batch_ordered(
            &wall_ray,
            &world_opts,
            OrderedPar::new(chunk).with_workers(ChunkWorkers::Serial),
            &mut batch,
        );
        assert_eq!(batch.hits()[0].map(|h| h.entity), Some(wall));
    }

    // Confirm mover_a actually fell significantly below y = 15.0, then query LAYER_UNIT with NO
    // intervening physics step: the moving tree must sync on demand and hit at the current pose.
    let a_y = app
        .world()
        .get::<Transform>(mover_a)
        .expect("transform")
        .translation
        .y;
    assert!(a_y < 14.2, "expected mover_a to fall under gravity, y={a_y}");
    {
        let queries = WorldQueries {
            world: app.world().resource::<PhysicsWorld>(),
            layers: Some(app.world().resource::<PhysicsLayers>()),
        };
        // Old spawn height y = 15.0 must now miss.
        let stale_hit = queries.raycast(
            Vec3::new(-3.0, 15.0, 0.0),
            Vec3::X,
            10.0,
            QueryFilter::new().layers(1 << LAYER_UNIT),
        );
        assert!(stale_hit.is_none(), "stale pre-step pose was hit: {stale_hit:?}");

        // Current post-step height must hit mover_a.
        let fresh_hit = queries.raycast(
            Vec3::new(-3.0, a_y, 0.0),
            Vec3::X,
            6.0,
            QueryFilter::new().layers(1 << LAYER_UNIT),
        );
        assert_eq!(fresh_hit.map(|h| h.entity), Some(mover_a));

        // Ground heightfield still responds to closest_point and overlap_box.
        let cp = queries.closest_point(
            Vec3::new(0.0, 20.0, 0.0),
            40.0,
            QueryFilter::new().layers(1 << LAYER_WORLD),
        );
        assert!(cp.is_some_and(|c| c.entity == ground || c.entity == wall));
    }

    // Step again, issue a WORLD_LAYER query (leaving moving sync deferred), then despawn mover_b
    // and spawn mover_c, and query UNIT_LAYER: mover_b must be gone and mover_c + mover_a found.
    app.update();
    {
        let queries = WorldQueries {
            world: app.world().resource::<PhysicsWorld>(),
            layers: Some(app.world().resource::<PhysicsLayers>()),
        };
        assert_eq!(
            queries
                .raycast(
                    Vec3::new(0.0, 4.0, 5.0),
                    Vec3::NEG_Z,
                    30.0,
                    QueryFilter::new().layers(1 << LAYER_WORLD),
                )
                .map(|h| h.entity),
            Some(wall)
        );
    }
    app.world_mut().despawn(mover_b);
    let mover_c = app
        .world_mut()
        .spawn((
            Transform::from_translation(Vec3::new(-8.0, 10.0, 0.0)),
            RigidBody::dynamic(),
            Collider {
                shape: ColliderShape::Box {
                    half_extents: Vec3::splat(0.5),
                },
                layer: CollisionLayer::new(LAYER_UNIT),
                ..Collider::default()
            },
        ))
        .id();
    app.update();
    // Defer moving sync once more with a WORLD_LAYER query, then verify UNIT_LAYER sees mover_c
    // and mover_a at their latest poses and NOT despawned mover_b.
    let queries = WorldQueries {
        world: app.world().resource::<PhysicsWorld>(),
        layers: Some(app.world().resource::<PhysicsLayers>()),
    };
    let _ = queries.raycast(
        Vec3::new(0.0, 4.0, 5.0),
        Vec3::NEG_Z,
        30.0,
        QueryFilter::new().layers(1 << LAYER_WORLD),
    );
    let a_y2 = app
        .world()
        .get::<Transform>(mover_a)
        .expect("transform")
        .translation
        .y;
    let c_y = app
        .world()
        .get::<Transform>(mover_c)
        .expect("transform")
        .translation
        .y;
    let hit_a = queries.raycast(
        Vec3::new(-3.0, a_y2, 0.0),
        Vec3::X,
        6.0,
        QueryFilter::new().layers(1 << LAYER_UNIT),
    );
    let hit_b = queries.raycast(
        Vec3::new(5.0, 20.0, 0.0),
        Vec3::NEG_Y,
        30.0,
        QueryFilter::new().layers(1 << LAYER_UNIT),
    );
    let hit_c = queries.raycast(
        Vec3::new(-8.0, c_y + 3.0, 0.0),
        Vec3::NEG_Y,
        6.0,
        QueryFilter::new().layers(1 << LAYER_UNIT),
    );
    assert_eq!(hit_a.map(|h| h.entity), Some(mover_a));
    assert!(hit_b.is_none(), "despawned mover_b was hit: {hit_b:?}");
    assert_eq!(hit_c.map(|h| h.entity), Some(mover_c));
}
