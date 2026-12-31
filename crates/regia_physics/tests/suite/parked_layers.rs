// SPDX-License-Identifier: MPL-2.0
//! Members of a parked data layer are not in the physics world (spec 37 § 13): a body spawned
//! parked is never inserted, a live one leaves and comes back with its pose and velocity, and the
//! 2D, platformer and vehicle paths follow.

use regia_app::prelude::*;
use regia_core::math::{Quat, Vec3};
use regia_physics::vehicle::{VehicleConfig, VehicleController, VehiclePlugin, spawn_vehicle};
use regia_physics::{
    BodyHandle, BodyKind, Collider, ColliderHandle, ColliderShape, Joint, JointKind, PhysicsPlugin,
    PhysicsWorld, RigidBody, Velocity,
};
use regia_scene::Transform;
use regia_scene::layers::LayerParked;
use regia_scene::prelude::Visibility;

fn at(x: f32, y: f32) -> Transform {
    Transform {
        translation: Vec3::new(x, y, 0.0),
        ..Transform::default()
    }
}

fn parked() -> LayerParked {
    LayerParked {
        restore: Visibility::Inherited,
        inherited: false,
    }
}

fn app() -> App {
    let mut app = App::new();
    app.insert_resource(regia_app::FixedTime::default());
    app.add_plugins(PhysicsPlugin);
    app
}

/// Runs `n` fixed steps directly (no frame clock involved).
fn step(app: &mut App, n: usize) {
    for _ in 0..n {
        app.world_mut().run_schedule(FixedUpdate);
    }
}

fn ball() -> (RigidBody, Collider, Transform) {
    (
        RigidBody {
            kind: BodyKind::Dynamic,
            ..Default::default()
        },
        Collider {
            shape: ColliderShape::Sphere { radius: 0.5 },
            ..Default::default()
        },
        at(0.0, 10.0),
    )
}

#[test]
fn a_body_spawned_parked_is_not_inserted_until_live() {
    let mut app = app();
    let entity = app.world_mut().spawn((ball(), parked())).id();
    step(&mut app, 3);
    assert_eq!(app.world().resource::<PhysicsWorld>().body_count(), 0);
    assert!(app.world().get::<BodyHandle>(entity).is_none());
    assert_eq!(
        app.world().get::<Transform>(entity).expect("t").translation.y,
        10.0
    );

    app.world_mut().entity_mut(entity).remove::<LayerParked>();
    step(&mut app, 3);
    assert_eq!(app.world().resource::<PhysicsWorld>().body_count(), 1);
    assert!(app.world().get::<BodyHandle>(entity).is_some());
    assert!(app.world().get::<Transform>(entity).expect("t").translation.y < 10.0);
}

#[test]
fn a_parked_body_leaves_the_world_and_returns_with_its_velocity() {
    let mut app = app();
    let entity = app.world_mut().spawn(ball()).id();
    step(&mut app, 5);
    let before = *app.world().get::<Transform>(entity).expect("t");
    // `ball()` has no `Velocity`: the motion is only in rapier when it parks.
    assert!(app.world().get::<Velocity>(entity).is_none());
    let handle = *app.world().get::<BodyHandle>(entity).expect("handle");
    let velocity = app
        .world()
        .resource::<PhysicsWorld>()
        .body_velocity(handle)
        .expect("body")
        .0;
    assert!(velocity.y < 0.0, "it fell: {velocity:?}");

    app.world_mut().entity_mut(entity).insert(parked());
    step(&mut app, 10);
    let world = app.world();
    assert_eq!(world.resource::<PhysicsWorld>().body_count(), 0, "no rapier body");
    assert_eq!(
        world.resource::<PhysicsWorld>().collider_count(),
        0,
        "no rapier collider"
    );
    assert!(world.get::<RigidBody>(entity).is_some(), "the component stays");
    assert_eq!(
        world.get::<Transform>(entity).expect("t").translation,
        before.translation
    );

    app.world_mut().entity_mut(entity).remove::<LayerParked>();
    step(&mut app, 1);
    let world = app.world();
    assert_eq!(world.resource::<PhysicsWorld>().body_count(), 1);
    assert_eq!(world.resource::<PhysicsWorld>().collider_count(), 1);
    let handle = *world.get::<BodyHandle>(entity).expect("handle");
    let speed = world
        .resource::<PhysicsWorld>()
        .body_velocity(handle)
        .expect("body")
        .0
        .y;
    assert!(speed <= velocity.y, "resumes at {velocity:?}, moves at {speed}");
}

#[test]
fn a_body_parked_before_it_reached_rapier_starts_with_its_authored_velocity() {
    let mut app = app();
    let entity = app
        .world_mut()
        .spawn((
            ball(),
            parked(),
            Velocity {
                linear: Vec3::new(3.0, 0.0, 0.0),
                angular: Vec3::ZERO,
            },
        ))
        .id();
    step(&mut app, 3);
    assert_eq!(app.world().resource::<PhysicsWorld>().body_count(), 0);

    app.world_mut().entity_mut(entity).remove::<LayerParked>();
    step(&mut app, 2);
    let velocity = app.world().get::<Velocity>(entity).expect("velocity");
    assert!(
        velocity.linear.x > 2.9,
        "the authored velocity survives the parked ticks: {velocity:?}"
    );
    let x = app.world().get::<Transform>(entity).expect("t").translation.x;
    assert!(x > 0.0, "the body moved with it: {x}");
}

#[test]
fn a_collider_on_a_parked_child_leaves_while_the_body_stays() {
    let mut app = app();
    let body = app.world_mut().spawn(ball()).id();
    let child = app
        .world_mut()
        .spawn((
            Collider {
                shape: ColliderShape::Sphere { radius: 0.2 },
                ..Default::default()
            },
            Transform::default(),
            ChildOf(body),
        ))
        .id();
    step(&mut app, 2);
    assert_eq!(app.world().resource::<PhysicsWorld>().collider_count(), 2);

    app.world_mut().entity_mut(child).insert(parked());
    step(&mut app, 2);
    assert_eq!(app.world().resource::<PhysicsWorld>().collider_count(), 1);
    assert!(app.world().get::<ColliderHandle>(child).is_none());

    app.world_mut().entity_mut(child).remove::<LayerParked>();
    step(&mut app, 2);
    assert_eq!(app.world().resource::<PhysicsWorld>().collider_count(), 2);
    assert!(app.world().get::<ColliderHandle>(child).is_some());
}

#[test]
fn a_joint_comes_back_with_its_parked_body() {
    let mut app = app();
    let anchor = app
        .world_mut()
        .spawn((
            RigidBody {
                kind: BodyKind::Static,
                ..Default::default()
            },
            Transform::default(),
        ))
        .id();
    let swinging = app
        .world_mut()
        .spawn((
            ball(),
            Joint {
                connected: anchor,
                kind: JointKind::Fixed,
                ..Joint::default()
            },
        ))
        .id();
    step(&mut app, 2);
    assert_eq!(app.world().resource::<PhysicsWorld>().joint_count(), 1);

    app.world_mut().entity_mut(swinging).insert(parked());
    step(&mut app, 2);
    assert_eq!(app.world().resource::<PhysicsWorld>().joint_count(), 0);

    app.world_mut().entity_mut(swinging).remove::<LayerParked>();
    step(&mut app, 2);
    assert_eq!(app.world().resource::<PhysicsWorld>().joint_count(), 1);
}

#[test]
fn a_parked_vehicle_keeps_its_chassis_disabled() {
    let mut app = app();
    app.add_plugins(VehiclePlugin);
    let entity = spawn_vehicle(
        app.world_mut(),
        VehicleConfig::default(),
        Vec3::new(0.0, 5.0, 0.0),
        Quat::IDENTITY,
    )
    .expect("vehicle");
    let chassis = *app.world().get::<BodyHandle>(entity).expect("handle");
    step(&mut app, 2);
    let height = |app: &App| {
        app.world()
            .resource::<PhysicsWorld>()
            .body_pose(chassis)
            .expect("chassis")
            .0
            .y
    };
    let before = height(&app);

    app.world_mut().entity_mut(entity).insert(parked());
    step(&mut app, 10);
    let world = app.world();
    assert!(world.get::<VehicleController>(entity).is_some());
    assert!(
        world.get::<BodyHandle>(entity).is_some(),
        "the vehicle owns the handle"
    );
    assert!(
        !world
            .resource::<PhysicsWorld>()
            .body_snapshot(chassis)
            .expect("chassis")
            .enabled
    );
    assert_eq!(height(&app), before, "disabled bodies do not move");

    app.world_mut().entity_mut(entity).remove::<LayerParked>();
    step(&mut app, 2);
    assert!(
        app.world()
            .resource::<PhysicsWorld>()
            .body_snapshot(chassis)
            .expect("chassis")
            .enabled
    );
    assert!(height(&app) < before, "it falls again");
}

#[cfg(feature = "physics2d")]
#[test]
fn parked_2d_bodies_leave_the_world_and_return() {
    use regia_core::math::Vec2;
    use regia_physics::physics2d::{
        Collider2d, ColliderShape2d, Physics2dPlugin, PhysicsWorld2d, RigidBody2d, Velocity2d,
    };

    let mut app = App::new();
    app.insert_resource(regia_app::FixedTime::default());
    app.add_plugins(Physics2dPlugin);
    let entity = app
        .world_mut()
        .spawn((
            RigidBody2d::default(),
            Collider2d {
                shape: ColliderShape2d::Ball { radius: 0.5 },
                ..Default::default()
            },
            at(0.0, 3.0),
            Velocity2d {
                linear: Vec2::new(1.0, 0.0),
                angular: 0.0,
            },
        ))
        .id();
    step(&mut app, 2);
    assert_eq!(app.world().resource::<PhysicsWorld2d>().body_count(), 1);

    app.world_mut().entity_mut(entity).insert(parked());
    step(&mut app, 2);
    assert_eq!(app.world().resource::<PhysicsWorld2d>().body_count(), 0);

    app.world_mut().entity_mut(entity).remove::<LayerParked>();
    step(&mut app, 2);
    assert_eq!(app.world().resource::<PhysicsWorld2d>().body_count(), 1);
}

/// Parks and unparks a controller-owned chassis: the body stays, disabled, and drives again.
fn park_and_resume(app: &mut App, entity: Entity, error: impl Fn(&World) -> Option<String>) {
    let chassis = *app.world().get::<BodyHandle>(entity).expect("handle");
    let enabled = |app: &App| {
        app.world()
            .resource::<PhysicsWorld>()
            .body_snapshot(chassis)
            .map(|b| b.enabled)
    };
    step(app, 2);
    assert_eq!(enabled(app), Some(true));
    app.world_mut().entity_mut(entity).insert(parked());
    step(app, 5);
    assert_eq!(enabled(app), Some(false), "parked: the chassis stays, disabled");
    assert!(app.world().get::<BodyHandle>(entity).is_some());
    app.world_mut().entity_mut(entity).remove::<LayerParked>();
    step(app, 5);
    assert_eq!(enabled(app), Some(true), "live again");
    assert_eq!(app.world().get::<BodyHandle>(entity), Some(&chassis));
    assert_eq!(error(app.world()), None);
}

#[test]
fn a_parked_aircraft_keeps_its_chassis_disabled() {
    use regia_physics::aero::{AircraftConfig, AircraftController, drive_aircraft, spawn_aircraft};
    let mut app = app();
    app.add_systems(
        FixedUpdate,
        drive_aircraft
            .after(regia_physics::sync_velocity_and_forces)
            .before(regia_physics::step_physics),
    );
    let plane = spawn_aircraft(
        app.world_mut(),
        AircraftConfig::default(),
        Vec3::new(0.0, 500.0, 0.0),
        Quat::IDENTITY,
        Vec3::new(0.0, 0.0, -60.0),
    )
    .expect("aircraft");
    park_and_resume(&mut app, plane, |w| {
        w.get::<AircraftController>(plane)
            .expect("controller")
            .last_error
            .as_ref()
            .map(ToString::to_string)
    });
}

#[test]
fn a_parked_multirotor_keeps_its_chassis_disabled() {
    use regia_physics::multirotor::{
        MultirotorConfig, MultirotorController, drive_multirotors, spawn_multirotor,
    };
    let mut app = app();
    app.add_systems(
        FixedUpdate,
        drive_multirotors
            .after(regia_physics::sync_velocity_and_forces)
            .before(regia_physics::step_physics),
    );
    let drone = spawn_multirotor(
        app.world_mut(),
        MultirotorConfig::quad_x(),
        Vec3::new(0.0, 50.0, 0.0),
        Quat::IDENTITY,
        Vec3::ZERO,
    )
    .expect("multirotor");
    park_and_resume(&mut app, drone, |w| {
        w.get::<MultirotorController>(drone)
            .expect("controller")
            .last_error
            .as_ref()
            .map(ToString::to_string)
    });
}

#[test]
fn a_parked_trailer_keeps_its_chassis_disabled() {
    use regia_physics::vehicle_trailer::{TrailerConfig, TrailerController, TrailerPlugin, spawn_trailer};
    let mut app = app();
    app.add_plugins((VehiclePlugin, TrailerPlugin));
    let trailer = spawn_trailer(
        app.world_mut(),
        TrailerConfig::car_trailer(),
        Vec3::new(0.0, 5.0, 0.0),
        Quat::IDENTITY,
    )
    .expect("trailer");
    park_and_resume(&mut app, trailer, |w| {
        w.get::<TrailerController>(trailer)
            .expect("controller")
            .last_error
            .as_ref()
            .map(ToString::to_string)
    });
}
