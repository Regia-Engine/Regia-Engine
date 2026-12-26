// SPDX-License-Identifier: MPL-2.0
//! End-to-end tests for 2D physics backed by `regia_phys_core` (ADR-15739):
//! planar constraint, all 2D shapes, tilemap colliders, joints, sensors/events,
//! spatial queries, and the 2D character controller.
#![cfg(feature = "physics2d")]
#![allow(clippy::unwrap_used, clippy::expect_used)]

use regia_app::prelude::*;
use regia_core::math::{Vec2, Vec3};
use regia_physics::components::BodyKind;
use regia_physics::physics2d::{
    CharacterBody2d, Collider2d, ColliderShape2d, Collision2d, Joint2d, Joint2dHandle, Joint2dKind,
    Joint2dMotor, Joint2dSpring, OutlineChain2d, Physics2dPlugin, PhysicsWorld2d, QueryFilter2d, RigidBody2d,
    TileCell2d, TilemapCollider2d, Trigger2d, Velocity2d, capsule_has_headroom_2d, move_character_2d,
};
use regia_scene::Transform;

fn app() -> App {
    let mut app = App::new();
    app.add_plugins((MinimalPlugins, Physics2dPlugin));
    enable_fixed_step(&mut app, 60.0);
    app
}

fn step_n(app: &mut App, n: usize) {
    for _ in 0..n {
        app.update();
    }
}

#[test]
fn core_shapes_all_simulate_in_xy_plane_with_two_sided_segments_and_polylines() {
    let mut app = app();
    // Static two-sided polyline floor from left to right (solid on either side).
    let floor = app
        .world_mut()
        .spawn((
            Collider2d {
                shape: ColliderShape2d::Polyline {
                    points: vec![Vec2::new(-20.0, 0.0), Vec2::new(0.0, 0.0), Vec2::new(20.0, 0.0)],
                },
                friction: 0.5,
                ..Collider2d::default()
            },
            Transform::default(),
        ))
        .id();

    // Static two-sided single segment platform at y = 3.0.
    let ledge = app
        .world_mut()
        .spawn((
            Collider2d {
                shape: ColliderShape2d::Segment {
                    a: Vec2::new(-8.0, 3.0),
                    b: Vec2::new(-4.0, 3.0),
                },
                ..Collider2d::default()
            },
            Transform::default(),
        ))
        .id();

    let circle = app
        .world_mut()
        .spawn((
            RigidBody2d::default(),
            Collider2d::ball(0.4),
            Transform::from_translation(Vec3::new(-6.0, 4.5, 3.5)),
        ))
        .id();

    let box_e = app
        .world_mut()
        .spawn((
            RigidBody2d::default(),
            Collider2d::cuboid(0.8, 0.8),
            Transform::from_translation(Vec3::new(-2.0, 2.0, 1.0)),
        ))
        .id();

    let capsule = app
        .world_mut()
        .spawn((
            RigidBody2d::default(),
            Collider2d {
                shape: ColliderShape2d::Capsule {
                    half_height: 0.4,
                    radius: 0.25,
                },
                ..Collider2d::default()
            },
            Transform::from_translation(Vec3::new(0.0, 2.5, 2.0)),
        ))
        .id();

    let convex = app
        .world_mut()
        .spawn((
            RigidBody2d::default(),
            Collider2d {
                shape: ColliderShape2d::ConvexPolygon {
                    points: vec![
                        Vec2::new(-0.5, -0.4),
                        Vec2::new(0.5, -0.4),
                        Vec2::new(0.7, 0.1),
                        Vec2::new(0.0, 0.6),
                        Vec2::new(-0.6, 0.2),
                    ],
                },
                ..Collider2d::default()
            },
            Transform::from_translation(Vec3::new(3.0, 2.5, 0.0)),
        ))
        .id();

    let concave = app
        .world_mut()
        .spawn((
            RigidBody2d::default(),
            Collider2d {
                shape: ColliderShape2d::ConcavePolygon {
                    points: vec![
                        Vec2::new(-0.6, -0.6),
                        Vec2::new(0.6, -0.6),
                        Vec2::new(0.6, 0.0),
                        Vec2::new(0.0, 0.0),
                        Vec2::new(0.0, 0.6),
                        Vec2::new(-0.6, 0.6),
                    ],
                },
                ..Collider2d::default()
            },
            Transform::from_translation(Vec3::new(6.0, 2.5, 4.0)),
        ))
        .id();

    // Oriented one-sided planar outline ramp on the right (solid on left of directed edge).
    let _outline = app
        .world_mut()
        .spawn((
            Collider2d {
                shape: ColliderShape2d::PlanarOutline {
                    chains: vec![OutlineChain2d::open(vec![
                        Vec2::new(14.0, 2.0),
                        Vec2::new(10.0, 0.0),
                    ])],
                },
                ..Collider2d::default()
            },
            Transform::default(),
        ))
        .id();

    step_n(&mut app, 180);

    // Core world is planar and running on regia_phys_core.
    assert!(app.world().resource::<PhysicsWorld2d>().core_world().is_planar());

    // Circle landed on the two-sided segment ledge at y = 3.0 + 0.4 = 3.4, preserving draw z = 3.5.
    let c_pos = app.world().get::<Transform>(circle).unwrap().translation;
    assert!(
        (c_pos.y - 3.4).abs() < 0.08,
        "circle should rest on segment ledge at y~3.4, got {c_pos}"
    );
    assert_eq!(c_pos.z, 3.5, "draw order z must be preserved");

    // Box, capsule, convex polygon, and concave polygon all rest on the polyline floor y = 0.
    for (label, e, min_y, max_y, expect_z) in [
        ("box", box_e, 0.35, 0.5, 1.0),
        ("capsule", capsule, 0.2, 0.75, 2.0),
        ("convex", convex, 0.25, 0.7, 0.0),
        ("concave", concave, 0.45, 0.75, 4.0),
    ] {
        let t = app.world().get::<Transform>(e).unwrap();
        assert!(
            t.translation.y >= min_y && t.translation.y <= max_y,
            "{label} should rest on polyline floor, got {:?}",
            t.translation
        );
        assert_eq!(t.translation.z, expect_z, "{label} draw z preserved");
        assert!(
            t.rotation.x.abs() < 1e-6 && t.rotation.y.abs() < 1e-6,
            "{label} pure Z rotation"
        );
    }

    // Raycast hits the polyline floor and the segment ledge.
    let pw = app.world().resource::<PhysicsWorld2d>();
    let hit_ledge = pw
        .raycast(Vec2::new(-5.0, 5.0), -Vec2::Y, 10.0)
        .expect("ray hits segment ledge");
    assert_eq!(hit_ledge.entity, ledge);
    assert!((hit_ledge.point.y - 3.0).abs() < 0.05);

    let hit_floor = pw
        .raycast(Vec2::new(-12.0, 2.0), -Vec2::Y, 10.0)
        .expect("ray hits polyline floor");
    assert_eq!(hit_floor.entity, floor);
    assert!(hit_floor.point.y.abs() < 0.05);
}

#[test]
fn tilemap_colliders_slide_smoothly_across_chunk_borders_and_support_custom_polygons_and_edits() {
    let mut app = app();
    // 32x4 tilemap (two 16x16 chunks along X, chunk border at x = 16.0):
    // Row 0 (y in [0, 1]) is solid ground across all 32 columns.
    // Cell (24, 1) has a custom sloped triangle polygon ramp.
    let width = 32;
    let height = 4;
    let mut cells = vec![TileCell2d::Empty; width * height];
    for cell in cells.iter_mut().take(width) {
        *cell = TileCell2d::Solid;
    }
    // Custom tile polygon in tile-pixel coordinates (16x16 tile, +Y down): right-leaning slope.
    cells[width + 24] = TileCell2d::from_tile_pixels_y_down(
        &[vec![[0.0, 16.0], [16.0, 16.0], [16.0, 0.0]]],
        Vec2::splat(16.0),
        Vec2::ONE,
    );

    let tilemap = app
        .world_mut()
        .spawn((
            TilemapCollider2d {
                width,
                height,
                tile_size: Vec2::ONE,
                origin: Vec2::ZERO,
                chunk_size: 16,
                cells,
                friction: 0.05,
                restitution: 0.0,
            },
            Transform::default(),
        ))
        .id();

    let slider = app
        .world_mut()
        .spawn((
            RigidBody2d {
                lock_rotation: true,
                ..RigidBody2d::default()
            },
            Collider2d {
                friction: 0.05,
                ..Collider2d::cuboid(0.8, 0.8)
            },
            Transform::from_translation(Vec3::new(12.0, 1.4, 0.0)),
            Velocity2d {
                linear: Vec2::new(8.0, 0.0),
                angular: 0.0,
            },
        ))
        .id();

    step_n(&mut app, 90);
    let pos = app.world().get::<Transform>(slider).unwrap().translation;
    // Must cross the x = 16 chunk border smoothly without snagging!
    assert!(
        pos.x > 19.0 && (pos.y - 1.4).abs() < 0.1,
        "slider should glide past chunk border x=16, got {pos}"
    );

    // Raycast against the custom sloped polygon tile at x = 24.5 hits the slope around y = 1.5.
    let hit = app
        .world()
        .resource::<PhysicsWorld2d>()
        .raycast(Vec2::new(24.5, 4.0), -Vec2::Y, 5.0)
        .expect("ray hits custom tile polygon");
    assert_eq!(hit.entity, tilemap);
    assert!(
        (hit.point.y - 1.5).abs() < 0.08,
        "expected slope hit at y~1.5, got {:?}",
        hit.point
    );

    // Edit cell (2, 0) to Empty and verify only that area becomes open (ray misses y = 1).
    {
        let mut grid = app.world_mut().get::<TilemapCollider2d>(tilemap).unwrap().clone();
        let mut pw = app.world_mut().resource_mut::<PhysicsWorld2d>();
        assert!(pw.update_tilemap_cell(tilemap, &mut grid, 2, 0, TileCell2d::Empty));
        *app.world_mut().get_mut::<TilemapCollider2d>(tilemap).unwrap() = grid;
    }
    let hole_hit = app
        .world()
        .resource::<PhysicsWorld2d>()
        .raycast(Vec2::new(2.5, 2.0), -Vec2::Y, 3.0);
    assert!(hole_hit.is_none(), "removed tile cell should no longer block ray");
}

#[test]
fn joints_revolute_prismatic_distance_weld_and_mouse_work_via_ecs_and_world() {
    let mut app = app();

    // 1. Revolute pendulum anchored at (0, 6) with motor.
    let rev_anchor = app
        .world_mut()
        .spawn((
            RigidBody2d {
                kind: BodyKind::Static,
                ..Default::default()
            },
            Collider2d::ball(0.1),
            Transform::from_translation(Vec3::new(0.0, 6.0, 0.0)),
        ))
        .id();
    let rev_bob = app
        .world_mut()
        .spawn((
            RigidBody2d::default(),
            Collider2d::cuboid(1.0, 0.2),
            Transform::from_translation(Vec3::new(1.5, 6.0, 0.0)),
            Joint2d {
                connected: rev_anchor,
                kind: Joint2dKind::Revolute {
                    limits: Some((-1.2, 1.2)),
                    motor: Some(Joint2dMotor {
                        target_velocity: 2.0,
                        max_effort: 40.0,
                    }),
                    spring: None,
                },
                anchor: Vec2::new(-1.5, 0.0),
                connected_anchor: Vec2::ZERO,
                collide_connected: false,
            },
        ))
        .id();

    // 2. Prismatic slider along +X with limits [-1.0, 1.0].
    let pris_anchor = app
        .world_mut()
        .spawn((
            RigidBody2d {
                kind: BodyKind::Static,
                ..Default::default()
            },
            Collider2d::ball(0.1),
            Transform::from_translation(Vec3::new(6.0, 5.0, 0.0)),
        ))
        .id();
    let pris_body = app
        .world_mut()
        .spawn((
            RigidBody2d::default(),
            Collider2d::cuboid(0.4, 0.4),
            Transform::from_translation(Vec3::new(6.0, 5.0, 0.0)),
            Velocity2d {
                linear: Vec2::new(6.0, 0.0),
                angular: 0.0,
            },
            Joint2d {
                connected: pris_anchor,
                kind: Joint2dKind::Prismatic {
                    axis: Vec2::X,
                    limits: Some((-1.0, 1.0)),
                    motor: None,
                    spring: Some(Joint2dSpring {
                        hertz: 2.0,
                        damping_ratio: 0.5,
                    }),
                },
                anchor: Vec2::ZERO,
                connected_anchor: Vec2::ZERO,
                collide_connected: false,
            },
        ))
        .id();

    // 3. Distance joint holding bob 2 m below anchor.
    let dist_anchor = app
        .world_mut()
        .spawn((
            RigidBody2d {
                kind: BodyKind::Static,
                ..Default::default()
            },
            Collider2d::ball(0.1),
            Transform::from_translation(Vec3::new(12.0, 6.0, 0.0)),
        ))
        .id();
    let dist_bob = app
        .world_mut()
        .spawn((
            RigidBody2d::default(),
            Collider2d::ball(0.3),
            Transform::from_translation(Vec3::new(14.0, 6.0, 0.0)),
            Joint2d {
                connected: dist_anchor,
                kind: Joint2dKind::Distance {
                    length: 2.0,
                    min_length: None,
                    max_length: None,
                    spring: None,
                },
                anchor: Vec2::ZERO,
                connected_anchor: Vec2::ZERO,
                collide_connected: false,
            },
        ))
        .id();

    // 4. Weld pair staying rigidly joined while falling.
    let weld_a = app
        .world_mut()
        .spawn((
            RigidBody2d::default(),
            Collider2d::cuboid(0.5, 0.5),
            Transform::from_translation(Vec3::new(18.0, 6.0, 0.0)),
        ))
        .id();
    let weld_b = app
        .world_mut()
        .spawn((
            RigidBody2d::default(),
            Collider2d::cuboid(0.5, 0.5),
            Transform::from_translation(Vec3::new(18.5, 6.0, 0.0)),
            Joint2d {
                connected: weld_a,
                kind: Joint2dKind::Weld {
                    reference_angle: 0.0,
                    linear_spring: None,
                    angular_spring: None,
                },
                anchor: Vec2::new(-0.25, 0.0),
                connected_anchor: Vec2::new(0.25, 0.0),
                collide_connected: false,
            },
        ))
        .id();

    // 5. Mouse joint pulling a dynamic body toward a moving target.
    let mouse_body = app
        .world_mut()
        .spawn((
            RigidBody2d {
                gravity_scale: 0.0,
                ..Default::default()
            },
            Collider2d::ball(0.35),
            Transform::from_translation(Vec3::new(-6.0, 2.0, 0.0)),
            Joint2d {
                connected: Entity::PLACEHOLDER,
                kind: Joint2dKind::Mouse {
                    target: Vec2::new(-4.0, 4.0),
                    max_force: 200.0,
                    hertz: 5.0,
                    damping_ratio: 0.8,
                },
                anchor: Vec2::ZERO,
                connected_anchor: Vec2::ZERO,
                collide_connected: false,
            },
        ))
        .id();

    step_n(&mut app, 90);

    assert!(app.world().get::<Joint2dHandle>(rev_bob).is_some());
    assert!(app.world().get::<Joint2dHandle>(pris_body).is_some());
    assert!(app.world().get::<Joint2dHandle>(dist_bob).is_some());
    assert!(app.world().get::<Joint2dHandle>(weld_b).is_some());
    assert!(app.world().get::<Joint2dHandle>(mouse_body).is_some());
    assert_eq!(app.world().resource::<PhysicsWorld2d>().joint_count(), 5);

    // Revolute bob stays ~1.5 m from anchor (0, 6).
    let rb_p = app
        .world()
        .get::<Transform>(rev_bob)
        .unwrap()
        .translation
        .truncate();
    assert!(
        (rb_p.distance(Vec2::new(0.0, 6.0)) - 1.5).abs() < 0.15,
        "rev_bob {rb_p}"
    );

    // Prismatic body stays on y = 5 and within x in [5.0, 7.0].
    let pb_p = app
        .world()
        .get::<Transform>(pris_body)
        .unwrap()
        .translation
        .truncate();
    assert!((pb_p.y - 5.0).abs() < 0.08, "prismatic drifted off axis: {pb_p}");
    assert!(
        pb_p.x >= 4.85 && pb_p.x <= 7.15,
        "prismatic exceeded limits: {pb_p}"
    );

    // Distance bob stays ~2.0 m from (12, 6).
    let db_p = app
        .world()
        .get::<Transform>(dist_bob)
        .unwrap()
        .translation
        .truncate();
    assert!(
        (db_p.distance(Vec2::new(12.0, 6.0)) - 2.0).abs() < 0.15,
        "dist_bob {db_p}"
    );

    // Welded bodies stay 0.5 m apart.
    let wa_p = app
        .world()
        .get::<Transform>(weld_a)
        .unwrap()
        .translation
        .truncate();
    let wb_p = app
        .world()
        .get::<Transform>(weld_b)
        .unwrap()
        .translation
        .truncate();
    assert!(
        (wa_p.distance(wb_p) - 0.5).abs() < 0.08,
        "weld separated: {wa_p} vs {wb_p}"
    );

    // Mouse body moved close to target (-4, 4).
    let mb_p = app
        .world()
        .get::<Transform>(mouse_body)
        .unwrap()
        .translation
        .truncate();
    assert!(
        mb_p.distance(Vec2::new(-4.0, 4.0)) < 0.35,
        "mouse body did not reach target: {mb_p}"
    );

    // Retarget mouse joint and verify the body follows.
    if let Some(mut j) = app.world_mut().get_mut::<Joint2d>(mouse_body) {
        j.kind = Joint2dKind::Mouse {
            target: Vec2::new(-2.0, 2.0),
            max_force: 200.0,
            hertz: 5.0,
            damping_ratio: 0.8,
        };
    }
    step_n(&mut app, 90);
    let mb_p2 = app
        .world()
        .get::<Transform>(mouse_body)
        .unwrap()
        .translation
        .truncate();
    assert!(
        mb_p2.distance(Vec2::new(-2.0, 2.0)) < 0.35,
        "mouse body did not follow retarget: {mb_p2}"
    );

    // Removing Joint2d cleans up the core joint and handle.
    app.world_mut().entity_mut(weld_b).remove::<Joint2d>();
    step_n(&mut app, 2);
    assert!(app.world().get::<Joint2dHandle>(weld_b).is_none());
    assert_eq!(app.world().resource::<PhysicsWorld2d>().joint_count(), 4);
}

#[test]
fn sensors_emit_trigger_and_collision_events_without_blocking_motion() {
    let mut app = app();
    let sensor = app
        .world_mut()
        .spawn((
            Collider2d {
                sensor: true,
                ..Collider2d::cuboid(2.0, 1.0)
            },
            Transform::from_translation(Vec3::new(0.0, 2.0, 0.0)),
        ))
        .id();
    let ball = app
        .world_mut()
        .spawn((
            RigidBody2d::default(),
            Collider2d::ball(0.4),
            Transform::from_translation(Vec3::new(0.0, 4.0, 0.0)),
        ))
        .id();

    let mut triggers = Vec::new();
    let mut collisions = Vec::new();
    for _ in 0..90 {
        app.update();
        triggers.extend(
            app.world()
                .resource::<Messages<Trigger2d>>()
                .iter_current_update_messages()
                .copied(),
        );
        collisions.extend(
            app.world()
                .resource::<Messages<Collision2d>>()
                .iter_current_update_messages()
                .copied(),
        );
    }

    // Ball passed straight through the sensor without bouncing.
    let y = app.world().get::<Transform>(ball).unwrap().translation.y;
    assert!(y < 0.0, "ball should fall cleanly through sensor, y={y}");

    assert!(
        triggers
            .iter()
            .any(|t| t.sensor == sensor && t.other == ball && t.entered),
        "expected Trigger2d entered: {triggers:?}"
    );
    assert!(
        triggers
            .iter()
            .any(|t| t.sensor == sensor && t.other == ball && !t.entered),
        "expected Trigger2d exited: {triggers:?}"
    );
    assert!(
        collisions.iter().any(|c| c.started),
        "expected Collision2d started for sensor overlap"
    );
    assert!(
        collisions.iter().any(|c| !c.started),
        "expected Collision2d ended for sensor overlap"
    );
}

#[test]
fn queries_raycast_shape_cast_overlaps_and_closest_point_respect_filters() {
    let mut app = app();
    let solid_a = app
        .world_mut()
        .spawn((
            Collider2d::cuboid(1.0, 1.0),
            Transform::from_translation(Vec3::new(0.0, 0.0, 0.0)),
        ))
        .id();
    let sensor_mid = app
        .world_mut()
        .spawn((
            Collider2d {
                sensor: true,
                ..Collider2d::cuboid(1.0, 1.0)
            },
            Transform::from_translation(Vec3::new(3.0, 0.0, 0.0)),
        ))
        .id();
    let solid_b = app
        .world_mut()
        .spawn((
            RigidBody2d {
                gravity_scale: 0.0,
                ..Default::default()
            },
            Collider2d::ball(0.5),
            Transform::from_translation(Vec3::new(6.0, 0.0, 0.0)),
        ))
        .id();
    // Collider-less body must never appear in queries.
    let _ghost = app
        .world_mut()
        .spawn((
            RigidBody2d {
                gravity_scale: 0.0,
                ..Default::default()
            },
            Transform::from_translation(Vec3::new(-2.0, 0.0, 0.0)),
        ))
        .id();

    step_n(&mut app, 2);
    let pw = app.world().resource::<PhysicsWorld2d>();

    // raycast_all along +X hits solid_a, sensor_mid, solid_b in ascending distance order.
    let all = pw.raycast_all(Vec2::new(-4.0, 0.0), Vec2::X, 20.0, QueryFilter2d::default());
    let entities: Vec<Entity> = all.iter().map(|h| h.entity).collect();
    assert_eq!(entities, vec![solid_a, sensor_mid, solid_b]);

    // Excluding sensors and solid_a hits solid_b directly.
    let hit = pw
        .raycast_filtered(
            Vec2::new(-4.0, 0.0),
            Vec2::X,
            20.0,
            QueryFilter2d {
                exclude_sensors: true,
                exclude_entity: Some(solid_a),
                ..QueryFilter2d::default()
            },
        )
        .expect("hits solid_b");
    assert_eq!(hit.entity, solid_b);
    assert!((hit.distance - 9.5).abs() < 0.05, "distance {}", hit.distance);

    // Shape cast with a 0.25-radius circle toward solid_a hits at x = -0.75.
    let sc = pw
        .shape_cast(
            &ColliderShape2d::Ball { radius: 0.25 },
            Vec2::new(-3.0, 0.0),
            0.0,
            Vec2::X,
            10.0,
            QueryFilter2d::default(),
        )
        .expect("shape cast hits solid_a");
    assert_eq!(sc.entity, solid_a);
    assert!((sc.toi - 2.25).abs() < 0.05, "toi {}", sc.toi);
    assert!(sc.normal.x < -0.95);

    // AABB overlap over x in [-1, 4] finds solid_a and sensor_mid (excluding sensors finds solid_a).
    let aabb_all = pw.aabb_overlaps(
        Vec2::new(-1.0, -1.0),
        Vec2::new(4.0, 1.0),
        QueryFilter2d::default(),
    );
    assert_eq!(aabb_all, vec![solid_a, sensor_mid]);
    let aabb_solid = pw.aabb_overlaps(
        Vec2::new(-1.0, -1.0),
        Vec2::new(4.0, 1.0),
        QueryFilter2d {
            exclude_sensors: true,
            ..QueryFilter2d::default()
        },
    );
    assert_eq!(aabb_solid, vec![solid_a]);

    // Shape overlap with a box around (6, 0) finds solid_b.
    let shape_ov = pw.shape_overlaps(
        &ColliderShape2d::Cuboid {
            half_extents: Vec2::splat(0.5),
        },
        Vec2::new(6.2, 0.0),
        0.0,
        QueryFilter2d::default(),
    );
    assert_eq!(shape_ov, vec![solid_b]);

    // Closest point to (6.0, 2.0) is the top of solid_b at (6.0, 0.5), distance 1.5.
    let cp = pw
        .closest_point(Vec2::new(6.0, 2.0), QueryFilter2d::default())
        .expect("closest point");
    assert_eq!(cp.entity, solid_b);
    assert!((cp.distance - 1.5).abs() < 0.05, "cp {cp:?}");
    assert!((cp.point - Vec2::new(6.0, 0.5)).length() < 0.05, "cp {cp:?}");
}

#[test]
fn character_controller_2d_walks_climbs_steps_snaps_rides_platforms_and_pushes() {
    let mut app = app();
    // Main flat floor at y = 0 (top at y = 0).
    let floor = app
        .world_mut()
        .spawn((
            Collider2d::cuboid(40.0, 1.0),
            Transform::from_translation(Vec3::new(0.0, -0.5, 0.0)),
        ))
        .id();
    // Low step at x in [2.0, 4.0], height = 0.25 (below step_height = 0.4).
    let _step_block = app
        .world_mut()
        .spawn((
            Collider2d::cuboid(2.0, 0.25),
            Transform::from_translation(Vec3::new(3.0, 0.125, 0.0)),
        ))
        .id();
    // Tall wall at x = 6.0 (blocks walking and cannot be stepped over).
    let wall = app
        .world_mut()
        .spawn((
            Collider2d::cuboid(1.0, 4.0),
            Transform::from_translation(Vec3::new(6.5, 2.0, 0.0)),
        ))
        .id();
    // Low ceiling at x = -5.0, underside at y = 1.6.
    let _ceiling = app
        .world_mut()
        .spawn((
            Collider2d::cuboid(4.0, 0.5),
            Transform::from_translation(Vec3::new(-5.0, 1.85, 0.0)),
        ))
        .id();
    // Pushable dynamic box at x = -2.0, resting on floor.
    let crate_e = app
        .world_mut()
        .spawn((
            RigidBody2d {
                lock_rotation: true,
                ..Default::default()
            },
            Collider2d {
                friction: 0.1,
                ..Collider2d::cuboid(0.6, 0.6)
            },
            Transform::from_translation(Vec3::new(-2.0, 0.3, 0.0)),
        ))
        .id();

    step_n(&mut app, 10);

    let settings = CharacterBody2d {
        radius: 0.3,
        half_height: 0.4,
        skin_width: 0.02,
        step_height: 0.4,
        snap_to_ground: 0.3,
        push_dynamic_bodies: true,
        mass: 70.0,
        ..CharacterBody2d::default()
    };

    // Start standing on floor at (0.0, 0.72): bottom = 0.72 - 0.7 = 0.02.
    let mut pos = Vec2::new(0.0, 0.72);
    let mut pw = app.world_mut().resource_mut::<PhysicsWorld2d>();

    // Walk right onto the 0.25 m step and across it via autostep.
    for _ in 0..25 {
        let m = move_character_2d(&mut pw, &settings, pos, Vec2::new(0.15, -0.05), None, 1.0 / 60.0);
        pos += m.translation;
    }
    assert!(
        pos.x > 2.2 && pos.y > 0.9,
        "character should autostep onto 0.25 m step, got {pos}"
    );

    // Keep walking right into the tall wall at x = 6.0 -> stopped cleanly!
    let mut hit_wall = false;
    for _ in 0..40 {
        let m = move_character_2d(&mut pw, &settings, pos, Vec2::new(0.15, -0.05), None, 1.0 / 60.0);
        pos += m.translation;
        if m.wall_hit && m.hits.contains(&wall) {
            hit_wall = true;
        }
    }
    assert!(hit_wall, "character should detect tall wall");
    assert!(
        pos.x < 5.8,
        "character must not penetrate wall at x=6.0, pos={pos}"
    );

    // Headroom check under ceiling at x = -5.0 (underside y = 1.6; capsule top at y = 0.72 + 0.7 = 1.42).
    assert!(capsule_has_headroom_2d(
        &pw,
        0.3,
        0.4,
        Vec2::new(-5.0, 0.72),
        0.1,
        0.02,
        None
    ));
    assert!(!capsule_has_headroom_2d(
        &pw,
        0.3,
        0.4,
        Vec2::new(-5.0, 0.72),
        0.3,
        0.02,
        None
    ));

    // Jump straight into the ceiling -> ceiling_hit == true.
    let jump = move_character_2d(
        &mut pw,
        &settings,
        Vec2::new(-5.0, 0.72),
        Vec2::new(0.0, 0.5),
        None,
        1.0 / 60.0,
    );
    assert!(jump.ceiling_hit, "expected ceiling hit under y=1.6 ceiling");

    // Push the dynamic crate at x = -2.0 to the left.
    let mut pusher_pos = Vec2::new(-1.1, 0.72);
    let m_push = move_character_2d(
        &mut pw,
        &settings,
        pusher_pos,
        Vec2::new(-0.8, 0.0),
        None,
        1.0 / 60.0,
    );
    pusher_pos += m_push.translation;
    let _ = (floor, pusher_pos);
    step_n(&mut app, 15);
    let crate_x = app.world().get::<Transform>(crate_e).unwrap().translation.x;
    assert!(
        crate_x < -2.05,
        "dynamic crate should be pushed left, got x={crate_x}"
    );
}

#[test]
fn character_controller_2d_rides_moving_kinematic_platform() {
    let mut app = app();
    let platform = app
        .world_mut()
        .spawn((
            RigidBody2d {
                kind: BodyKind::Kinematic,
                ..Default::default()
            },
            Collider2d::cuboid(4.0, 0.4),
            Transform::from_translation(Vec3::new(0.0, 0.0, 0.0)),
        ))
        .id();
    step_n(&mut app, 2);

    let settings = CharacterBody2d {
        radius: 0.3,
        half_height: 0.4,
        skin_width: 0.02,
        ..CharacterBody2d::default()
    };
    let mut char_pos = Vec2::new(0.0, 0.92);
    let dt = 1.0 / 60.0;
    for i in 1..=20 {
        // Move platform +0.05 m per step (+3.0 m/s).
        app.world_mut()
            .get_mut::<Transform>(platform)
            .unwrap()
            .translation
            .x = i as f32 * 0.05;
        app.update();
        let mut pw = app.world_mut().resource_mut::<PhysicsWorld2d>();
        let m = move_character_2d(&mut pw, &settings, char_pos, Vec2::new(0.0, -0.02), None, dt);
        assert!(m.grounded, "step {i}: should stay grounded on platform");
        assert_eq!(m.ground_entity, Some(platform));
        char_pos += m.translation;
    }
    assert!(
        char_pos.x > 0.7,
        "character should be carried along by moving platform, got {char_pos}"
    );
}
