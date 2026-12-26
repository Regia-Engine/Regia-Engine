// SPDX-License-Identifier: MPL-2.0
//! End-to-end tests for the indexed `phys_v2` query and character controller seam:
//! dynamic step updates, raw teleports, despawns, unbounded half-spaces, inside-start rays,
//! corner slides, headroom checks, and character sweeps.

use std::time::Duration;

use regia_app::{App, FixedTime, TimeUpdateStrategy};
use regia_core::math::{Quat, Vec3};
use regia_physics::character::move_anchored_character;
use regia_physics::{
    CharacterBody, Collider, ColliderHandle, ColliderShape, PhysicsPlugin, PhysicsPose, PhysicsWorld,
    QueryFilter, RigidBody, RigidBodyHandle, Velocity, WorldQueries, capsule_has_headroom, move_character,
};
use regia_scene::Transform;

fn physics_app() -> App {
    let mut app = App::new();
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(
        1.0 / 60.0,
    )));
    let mut fixed = FixedTime::default();
    fixed.hz = 60.0;
    app.insert_resource(fixed).add_plugins(PhysicsPlugin);
    app
}

fn step_n(app: &mut App, n: usize) {
    for _ in 0..n {
        app.update();
    }
}

#[test]
fn index_tracks_dynamic_steps_raw_teleports_and_despawns() {
    let mut app = physics_app();
    // Wide ground slab and 20 static pillars so cold SAH construction runs.
    app.world_mut().spawn((
        Transform::from_translation(Vec3::new(0.0, -0.5, 0.0)),
        RigidBody::static_body(),
        Collider {
            shape: ColliderShape::Box {
                half_extents: Vec3::new(30.0, 0.5, 30.0),
            },
            ..Collider::default()
        },
    ));
    for i in 0..20 {
        app.world_mut().spawn((
            Transform::from_translation(Vec3::new(-15.0 + i as f32 * 1.5, 0.5, -10.0)),
            RigidBody::static_body(),
            Collider {
                shape: ColliderShape::Box {
                    half_extents: Vec3::splat(0.3),
                },
                ..Collider::default()
            },
        ));
    }
    let mover = app
        .world_mut()
        .spawn((
            Transform::from_translation(Vec3::new(0.0, 5.0, 0.0)),
            RigidBody::dynamic(),
            Collider {
                shape: ColliderShape::Sphere { radius: 0.5 },
                ..Collider::default()
            },
            Velocity {
                linear: Vec3::new(4.0, 0.0, 0.0),
                angular: Vec3::ZERO,
            },
        ))
        .id();

    step_n(&mut app, 2);

    // Step across 30 frames: incremental index updates must track the falling/moving sphere every step.
    for _ in 0..30 {
        app.update();
        let pos = app
            .world()
            .get::<PhysicsPose>(mover)
            .expect("mover physics pose")
            .translation;
        let physics = app.world().resource::<PhysicsWorld>();
        let q = WorldQueries {
            world: physics,
            layers: None,
        };
        let hit = q
            .raycast(
                Vec3::new(pos.x, pos.y + 5.0, pos.z),
                Vec3::NEG_Y,
                10.0,
                QueryFilter::new(),
            )
            .expect("raycast hits moving sphere");
        assert_eq!(hit.entity, mover);
        assert!(
            (hit.distance - 4.5).abs() < 1.0e-3,
            "expected distance 4.5 for sphere at {pos:?}, got {}",
            hit.distance
        );
        let sphere_hit = q
            .shapecast(
                &ColliderShape::Sphere { radius: 0.25 },
                Transform::from_translation(Vec3::new(pos.x, pos.y + 5.0, pos.z)),
                Vec3::NEG_Y,
                10.0,
                QueryFilter::new(),
            )
            .expect("shapecast hits moving sphere");
        assert_eq!(sphere_hit.entity, mover);
    }

    // Raw teleport without stepping must immediately reflect in queries.
    let rb_handle = app
        .world()
        .get::<RigidBodyHandle>(mover)
        .expect("mover handle")
        .to_handle();
    let teleport_pos = Vec3::new(12.0, 3.0, 7.0);
    {
        let mut physics = app.world_mut().resource_mut::<PhysicsWorld>();
        let rb = physics.bodies.get_mut(rb_handle).expect("rb");
        rb.set_translation(regia_physics::convert::to_rapier_vec3(teleport_pos), true);
    }
    {
        let physics = app.world().resource::<PhysicsWorld>();
        let q = WorldQueries {
            world: physics,
            layers: None,
        };
        let hit = q
            .raycast(
                teleport_pos + Vec3::Y * 4.0,
                Vec3::NEG_Y,
                10.0,
                QueryFilter::new(),
            )
            .expect("ray hits teleported sphere");
        assert_eq!(hit.entity, mover);
        assert!((hit.distance - 3.5).abs() < 0.05);
        let overlaps = q.overlap_aabb(
            teleport_pos - Vec3::splat(1.0),
            teleport_pos + Vec3::splat(1.0),
            QueryFilter::new(),
        );
        assert!(overlaps.contains(&mover));
    }

    // Despawning removes the proxy cleanly.
    app.world_mut().despawn(mover);
    step_n(&mut app, 2);
    {
        let physics = app.world().resource::<PhysicsWorld>();
        let q = WorldQueries {
            world: physics,
            layers: None,
        };
        let overlaps = q.overlap_aabb(
            teleport_pos - Vec3::splat(1.0),
            teleport_pos + Vec3::splat(1.0),
            QueryFilter::new(),
        );
        assert!(!overlaps.contains(&mover));
    }
}

#[test]
fn index_supports_unbounded_halfspace_and_infinite_ray_distance() {
    let mut app = physics_app();
    let floor = app
        .world_mut()
        .spawn((
            Transform::IDENTITY,
            RigidBody::static_body(),
            Collider {
                shape: ColliderShape::Box {
                    half_extents: Vec3::splat(0.5),
                },
                ..Collider::default()
            },
        ))
        .id();
    let box_e = app
        .world_mut()
        .spawn((
            Transform::from_translation(Vec3::new(5.0, 2.0, 0.0)),
            RigidBody::static_body(),
            Collider {
                shape: ColliderShape::Box {
                    half_extents: Vec3::splat(0.5),
                },
                ..Collider::default()
            },
        ))
        .id();
    step_n(&mut app, 2);

    // Swap `floor` to an unbounded half-space in place, exercising both live shape transitions
    // and `CoreQueryIndex`'s unbounded side list alongside finite index entries.
    let floor_handle = app
        .world()
        .get::<ColliderHandle>(floor)
        .expect("floor collider")
        .to_handle();
    {
        let mut physics = app.world_mut().resource_mut::<PhysicsWorld>();
        let co = physics.colliders.get_mut(floor_handle).expect("floor co");
        co.set_shape(rapier3d::geometry::SharedShape::halfspace(
            rapier3d::math::Vector::new(0.0, 1.0, 0.0),
        ));
    }

    let physics = app.world().resource::<PhysicsWorld>();
    let q = WorldQueries {
        world: physics,
        layers: None,
    };

    // Ray far from origin hits the unbounded half-space cleanly.
    let plane_hit = q
        .raycast(
            Vec3::new(500.0, 10.0, -400.0),
            Vec3::NEG_Y,
            f32::INFINITY,
            QueryFilter::new(),
        )
        .expect("infinite ray hits half-space");
    assert_eq!(plane_hit.entity, floor);
    assert!((plane_hit.distance - 10.0).abs() < 1.0e-3);

    // Ray above the elevated box hits the closer box before the half-space.
    let box_hit = q
        .raycast(
            Vec3::new(5.0, 10.0, 0.0),
            Vec3::NEG_Y,
            f32::INFINITY,
            QueryFilter::new(),
        )
        .expect("infinite ray hits box first");
    assert_eq!(box_hit.entity, box_e);
    assert!((box_hit.distance - 7.5).abs() < 1.0e-3);

    let all = q.raycast_all(Vec3::new(5.0, 10.0, 0.0), Vec3::NEG_Y, 20.0, QueryFilter::new());
    assert!(all.len() >= 2);
    assert_eq!(all[0].entity, box_e);
    assert_eq!(all[1].entity, floor);

    // Closest point query checks both the index and unbounded half-space.
    let cp = q
        .closest_point(Vec3::new(50.0, 3.0, 50.0), 10.0, QueryFilter::new())
        .expect("closest point on half-space");
    assert_eq!(cp.entity, floor);
    assert!((cp.distance - 3.0).abs() < 1.0e-3);
}

#[test]
fn index_character_headroom_steep_slope_and_corner_slide() {
    let mut app = physics_app();
    // Floor at y = 0.
    app.world_mut().spawn((
        Transform::from_translation(Vec3::new(0.0, -0.5, 0.0)),
        RigidBody::static_body(),
        Collider {
            shape: ColliderShape::Box {
                half_extents: Vec3::new(20.0, 0.5, 20.0),
            },
            ..Collider::default()
        },
    ));
    // Low ceiling at y = 1.6 around x = 0, open sky around x = 8.
    app.world_mut().spawn((
        Transform::from_translation(Vec3::new(0.0, 2.1, 0.0)),
        RigidBody::static_body(),
        Collider {
            shape: ColliderShape::Box {
                half_extents: Vec3::new(2.0, 0.5, 2.0),
            },
            ..Collider::default()
        },
    ));
    // 90-degree corner formed by walls at x = 6.0 and z = 2.0.
    let wall_x = app
        .world_mut()
        .spawn((
            Transform::from_translation(Vec3::new(6.5, 2.0, 0.0)),
            RigidBody::static_body(),
            Collider {
                shape: ColliderShape::Box {
                    half_extents: Vec3::new(0.5, 2.0, 5.0),
                },
                ..Collider::default()
            },
        ))
        .id();
    let wall_z = app
        .world_mut()
        .spawn((
            Transform::from_translation(Vec3::new(4.0, 2.0, 2.5)),
            RigidBody::static_body(),
            Collider {
                shape: ColliderShape::Box {
                    half_extents: Vec3::new(5.0, 2.0, 0.5),
                },
                ..Collider::default()
            },
        ))
        .id();
    // Steep 70-degree unwalkable ramp near x = -6.
    app.world_mut().spawn((
        Transform {
            translation: Vec3::new(-6.0, 1.0, 0.0),
            rotation: Quat::from_rotation_z(-70.0_f32.to_radians()),
            scale: Vec3::ONE,
        },
        RigidBody::static_body(),
        Collider {
            shape: ColliderShape::Box {
                half_extents: Vec3::new(3.0, 0.1, 3.0),
            },
            ..Collider::default()
        },
    ));

    step_n(&mut app, 3);

    // Headroom check: crouched capsule (radius 0.3, half_height 0.3, top at 1.22) cannot rise 0.5 m
    // under the y = 1.6 ceiling, but can rise freely at x = 8.
    {
        let physics = app.world().resource::<PhysicsWorld>();
        assert!(!capsule_has_headroom(
            physics,
            0.3,
            0.3,
            Vec3::new(0.0, 0.62, 0.0),
            0.5,
            0.02,
            None,
        ));
        assert!(capsule_has_headroom(
            physics,
            0.3,
            0.3,
            Vec3::new(8.0, 0.62, 0.0),
            0.5,
            0.02,
            None,
        ));
    }

    // Walking diagonally into the 90-degree corner must stop short of both walls cleanly.
    let dt = 1.0 / 60.0;
    let rest_y = 0.6 + 0.3 + 0.02;
    let mut pos = Vec3::new(5.0, rest_y, 1.0);
    let mut hit_x = false;
    let mut hit_z = false;
    for _ in 0..40 {
        let mut physics = app.world_mut().resource_mut::<PhysicsWorld>();
        let m = move_character(
            &mut physics,
            &CharacterBody::default(),
            0.3,
            0.6,
            (pos, Quat::IDENTITY),
            Vec3::new(0.08, -0.05, 0.08),
            50.0_f32.to_radians(),
            0.0,
            0.2,
            None,
            dt,
            dt,
        );
        pos += m.translation;
        hit_x |= m.hits.contains(&wall_x);
        hit_z |= m.hits.contains(&wall_z);
        assert!(pos.x < 6.0 - 0.3 + 0.01, "escaped wall_x: {pos:?}");
        assert!(pos.z < 2.0 - 0.3 + 0.01, "escaped wall_z: {pos:?}");
    }
    assert!(hit_x && hit_z, "expected corner hits on both walls");

    // Anchored move on flat ground stays grounded and reports exact horizontal progress.
    {
        let mut physics = app.world_mut().resource_mut::<PhysicsWorld>();
        let m = move_anchored_character(
            &mut physics,
            &CharacterBody::default(),
            0.3,
            0.6,
            (Vec3::new(10.0, rest_y, 0.0), Quat::IDENTITY),
            Vec3::new(0.1, -0.05, 0.0),
            50.0_f32.to_radians(),
            0.3,
            0.2,
            None,
            dt,
            dt,
        );
        assert!(m.grounded);
        assert!((m.translation.x - 0.1).abs() < 1.0e-3);
    }
}
