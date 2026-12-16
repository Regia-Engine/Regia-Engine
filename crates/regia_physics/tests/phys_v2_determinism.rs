// SPDX-License-Identifier: MPL-2.0
//! Facade-level determinism golden on the `phys_v2` backend (ADR-14796): one 300-step mixed
//! scene (a stack of boxes, thrown spheres, a hull, a capsule and a limited hinge on a floor)
//! runs twice from scratch and once with a save at step 150, a detour to step 200 and a restore
//! back to 150. All three runs end on the same core `StateHash` and the same facade digest.
//!
//! The cross-platform legs run this file on every target the platform lanes cover.

#![cfg(all(feature = "phys_v2", not(feature = "rapier")))]
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::time::Duration;

use regia_app::{App, FixedTime, TimeUpdateStrategy};
use regia_core::math::{Quat, Vec3};
use regia_ecs::prelude::Entity;
use regia_physics::{
    Collider, ColliderShape, Joint, JointKind, JointNoContacts, PhysicsPlugin, PhysicsWorld, RigidBody,
    ShapeAxis, Velocity,
};
use regia_scene::Transform;

const STEPS: u32 = 300;
const SAVE_AT: u32 = 150;
const DETOUR_TO: u32 = 200;

fn app() -> App {
    let mut app = App::new();
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(
        1.0 / 60.0,
    )));
    let mut fixed = FixedTime::default();
    fixed.hz = 60.0;
    app.insert_resource(fixed);
    app.add_plugins(PhysicsPlugin);
    app
}

fn at(x: f32, y: f32, z: f32) -> Transform {
    Transform::from_translation(Vec3::new(x, y, z))
}

fn shape(shape: ColliderShape) -> Collider {
    Collider {
        shape,
        ..Collider::default()
    }
}

fn boxed(x: f32, y: f32, z: f32) -> ColliderShape {
    ColliderShape::Box {
        half_extents: Vec3::new(x, y, z),
    }
}

/// Builds the mixed scene and returns the app.
fn scene() -> App {
    let mut app = app();
    let world = app.world_mut();
    world.spawn((
        at(0.0, -0.5, 0.0),
        RigidBody::static_body(),
        shape(boxed(20.0, 0.5, 20.0)),
    ));
    for i in 0..6 {
        let y = 0.5 + 1.01 * i as f32;
        world.spawn((
            at(0.02 * i as f32, y, 0.0),
            RigidBody::dynamic(),
            shape(boxed(0.5, 0.5, 0.5)),
        ));
    }
    for i in 0..3 {
        let z = -3.0 + 3.0 * i as f32;
        world.spawn((
            at(-6.0, 1.0 + i as f32, z),
            RigidBody::dynamic(),
            shape(ColliderShape::Sphere { radius: 0.4 }),
            Velocity {
                linear: Vec3::new(8.0, 2.0, -0.5 * z),
                angular: Vec3::ZERO,
            },
        ));
    }
    world.spawn((
        Transform {
            translation: Vec3::new(4.0, 3.0, 2.0),
            rotation: Quat::from_rotation_z(0.4),
            ..Transform::IDENTITY
        },
        RigidBody::dynamic(),
        shape(ColliderShape::ConvexHull {
            points: vec![
                Vec3::new(-0.8, -0.6, -0.7),
                Vec3::new(0.9, -0.6, -0.5),
                Vec3::new(0.0, -0.6, 0.9),
                Vec3::new(0.1, 0.9, 0.0),
            ],
        }),
    ));
    world.spawn((
        Transform {
            translation: Vec3::new(-3.0, 2.0, 4.0),
            rotation: Quat::from_rotation_x(0.7),
            ..Transform::IDENTITY
        },
        RigidBody::dynamic(),
        shape(ColliderShape::Capsule {
            half_height: 0.5,
            radius: 0.3,
            axis: ShapeAxis::Y,
        }),
    ));
    let anchor = world.spawn((at(6.0, 5.0, -4.0), RigidBody::static_body())).id();
    world.spawn((
        at(7.0, 5.0, -4.0),
        RigidBody {
            angular_damping: 0.5,
            ..RigidBody::dynamic()
        },
        shape(boxed(1.0, 0.05, 0.05)),
        Joint {
            kind: JointKind::Revolute {
                axis: Vec3::Z,
                limits: Some((-0.7, 0.7)),
                motor: None,
            },
            connected: anchor,
            anchor: Vec3::new(-1.0, 0.0, 0.0),
            connected_anchor: Vec3::ZERO,
            break_force: 0.0,
        },
        JointNoContacts,
    ));
    let _: Entity = anchor;
    app
}

fn run(app: &mut App, steps: u32) {
    for _ in 0..steps {
        app.update();
    }
}

/// The core state hash and the facade digest of the world.
fn hashes(app: &App) -> (u64, u64) {
    let physics = app.world().resource::<PhysicsWorld>();
    let core = physics
        .backend_state_hash()
        .expect("phys_v2 reports a core state hash");
    (core, physics.state_digest())
}

#[test]
fn phys_v2_mixed_scene_is_deterministic_across_runs_and_a_save_restore() {
    let mut first = scene();
    run(&mut first, STEPS);
    let a = hashes(&first);

    let mut second = scene();
    run(&mut second, STEPS);
    let b = hashes(&second);
    assert_eq!(a, b, "two runs of the same scene diverged");

    let mut third = scene();
    run(&mut third, SAVE_AT);
    let saved = third
        .world()
        .resource::<PhysicsWorld>()
        .save_backend_state()
        .expect("phys_v2 saves its state");
    let at_save = hashes(&third);
    run(&mut third, DETOUR_TO - SAVE_AT);
    assert_ne!(hashes(&third), at_save, "the detour did not move the scene");
    third
        .world_mut()
        .resource_mut::<PhysicsWorld>()
        .restore_backend_state(&saved)
        .expect("phys_v2 restores its state");
    assert_eq!(
        hashes(&third),
        at_save,
        "the restore did not return to the saved state"
    );
    run(&mut third, STEPS - SAVE_AT);
    let c = hashes(&third);
    assert_eq!(a, c, "the save/restore run diverged from the straight run");

    let info = first.world().resource::<PhysicsWorld>().backend_info();
    assert_eq!(info.name, "phys_v2");
    println!(
        "phys_v2 determinism golden: core 0x{:016x} facade 0x{:016x} ({})",
        a.0, a.1, info.mode
    );
}

#[test]
fn backend_info_names_phys_v2_and_its_gaps() {
    let world = PhysicsWorld::default();
    let info = world.backend_info();
    assert_eq!(info.name, "phys_v2");
    assert!(matches!(info.mode, "Strict" | "Fast"), "{info:?}");
    // multibody-joints (ADR-15075) and facade vehicles (ADR-15624) are routed.
    assert!(!info.unsupported.contains(&"multibody-joints"), "{info:?}");
    assert!(!info.unsupported.contains(&"vehicles"), "{info:?}");
    assert!(info.unsupported_hits.is_empty(), "{info:?}");
}
