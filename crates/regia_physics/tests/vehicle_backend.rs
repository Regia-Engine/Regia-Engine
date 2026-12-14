// SPDX-License-Identifier: MPL-2.0
//! The facade's ray-cast vehicle through the backend seam on both backends (spec 15 § 8).
//!
//! `drive_vehicles` casts each wheel's suspension ray and pushes the chassis with rapier's
//! controller impulses; on the rapier backend the pipeline integrates them, and on the phys_v2
//! backend those velocity writes flow into the core body and the core solver integrates and
//! resolves the chassis-ground contact. This test drives a `Vehicle` through the ECS and checks
//! it accelerates forward and turns the right way, so the vehicle is really simulated on either
//! backend, not silently ignored.

use std::time::Duration;

use regia_app::{App, FixedTime, TimeUpdateStrategy};
use regia_core::math::{Quat, Vec3};
use regia_ecs::prelude::Entity;
use regia_physics::vehicle::{VehicleConfig, VehicleController, VehicleInput, VehiclePlugin, spawn_vehicle};
use regia_physics::{Collider, ColliderShape, PhysicsPlugin, PhysicsWorld, RigidBody};
use regia_scene::Transform;

const DT: f32 = 1.0 / 60.0;

fn app() -> App {
    let mut app = App::new();
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(
        f64::from(DT),
    )));
    let mut fixed = FixedTime::default();
    fixed.hz = 60.0;
    app.insert_resource(fixed)
        .add_plugins((PhysicsPlugin, VehiclePlugin));
    app
}

/// A 400 m square ground plane at y = 0 and a spawned car resting on it, returned with its entity.
fn car_on_ground(app: &mut App) -> Entity {
    app.world_mut().spawn((
        Transform::from_translation(Vec3::new(0.0, -0.5, 0.0)),
        RigidBody::static_body(),
        Collider {
            shape: ColliderShape::Box {
                half_extents: Vec3::new(200.0, 0.5, 200.0),
            },
            ..Collider::default()
        },
    ));
    spawn_vehicle(
        app.world_mut(),
        VehicleConfig::default(),
        Vec3::new(0.0, 1.0, 0.0),
        Quat::IDENTITY,
    )
    .expect("spawn the car")
}

/// The car's forward speed along its local −Z axis after the last step.
fn forward_speed(app: &App, physics: &PhysicsWorld, car: Entity) -> f32 {
    let controller = app
        .world()
        .get::<VehicleController>(car)
        .expect("vehicle controller");
    controller
        .vehicle
        .state(physics)
        .map_or(0.0, |state| state.forward_speed)
}

/// Full throttle accelerates the car forward (local −Z, so its world translation goes negative z).
#[test]
fn full_throttle_accelerates_the_car_forward() {
    let mut app = app();
    let car = car_on_ground(&mut app);
    app.update();
    {
        let mut input = app.world_mut().get_mut::<VehicleInput>(car).expect("input");
        input.throttle = 1.0;
    }
    for _ in 0..120 {
        app.update();
    }
    let physics = app.world().resource::<PhysicsWorld>();
    let speed = forward_speed(&app, physics, car);
    assert!(
        speed > 1.0,
        "the car did not accelerate under full throttle: forward speed {speed}"
    );
    let controller = app.world().get::<VehicleController>(car).expect("controller");
    let state = controller.vehicle.state(physics).expect("state");
    assert!(
        state.translation.z < -0.5,
        "the car did not move forward: {state:?}"
    );
}

/// A constant steer at speed turns the car right (toward +X, the chassis' right side).
#[test]
fn steering_turns_the_car_right() {
    let mut app = app();
    let car = car_on_ground(&mut app);
    app.update();
    {
        let mut input = app.world_mut().get_mut::<VehicleInput>(car).expect("input");
        input.throttle = 1.0;
        input.steer = 1.0;
    }
    for _ in 0..90 {
        app.update();
    }
    let physics = app.world().resource::<PhysicsWorld>();
    let controller = app.world().get::<VehicleController>(car).expect("controller");
    let state = controller.vehicle.state(physics).expect("state");
    // Positive steer turns right: the car's forward (−Z) swings toward +X, and the car moves to
    // the right of its start line (positive x).
    assert!(
        state.forward.x > 0.2,
        "the car's forward did not swing toward +X: {state:?}"
    );
    assert!(
        state.translation.x > 0.2,
        "the car did not turn right (toward +X): {state:?}"
    );
}
