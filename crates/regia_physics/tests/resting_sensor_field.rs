// SPDX-License-Identifier: MPL-2.0
//! Sensor overlaps in a field of resting sensors (dropped pickup items around a few units).
//!
//! The step finds the overlaps of sensors on static bodies from the dynamic colliders' side once
//! they outnumber them, and from each sensor's side otherwise. Both scenes here hold the same
//! overlapping pairs, one with many resting sensors and one with few, so each direction must
//! report exactly that set: a resting sensor senses dynamic bodies only (not the static floor it
//! touches), and a sensor on a dynamic body senses the static floor too.

use std::collections::BTreeSet;
use std::time::Duration;

use regia_app::{App, FixedTime, TimeUpdateStrategy, Update};
use regia_core::math::Vec3;
use regia_ecs::prelude::*;
use regia_physics::{
    ActiveEvents, Collider, ColliderShape, PhysicsPlugin, PhysicsSettings, RigidBody, TriggerEnter,
};
use regia_scene::Transform;

/// A set of (trigger, other) entity pairs.
type Pairs = BTreeSet<(Entity, Entity)>;

/// Every `TriggerEnter` seen so far, as (trigger, other).
#[derive(Resource, Default)]
struct Entered(Pairs);

fn record(mut seen: ResMut<Entered>, mut enter: MessageReader<TriggerEnter>) {
    seen.0.extend(enter.read().map(|m| (m.trigger, m.other)));
}

const EVENTS: ActiveEvents = ActiveEvents {
    collision: true,
    contact_force: false,
};

/// Spawns `sensors` resting sensor spheres in a row (3 m apart) on a static floor that touches
/// them, four dynamic balls (three inside sensors 0, 1 and the last, one far away) and one sensor
/// on a dynamic body inside the floor. Returns the app and the expected (trigger, other) set.
fn scene(sensors: usize) -> (App, Pairs) {
    let mut app = App::new();
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(
        1.0 / 60.0,
    )));
    let mut fixed = FixedTime::default();
    fixed.hz = 60.0;
    app.insert_resource(fixed).add_plugins(PhysicsPlugin);
    app.insert_resource(PhysicsSettings {
        gravity: Vec3::ZERO,
        ..PhysicsSettings::default()
    });
    app.init_resource::<Entered>();
    app.add_systems(Update, record);

    let world = app.world_mut();
    // Top face at y = -0.2: inside every resting sensor (y = 0, radius 0.5), clear of the balls.
    let floor = world
        .spawn((
            Transform::from_translation(Vec3::new(0.0, -0.7, 0.0)),
            RigidBody::static_body(),
            Collider {
                shape: ColliderShape::Box {
                    half_extents: Vec3::new(400.0, 0.5, 10.0),
                },
                active_events: EVENTS,
                ..Collider::default()
            },
        ))
        .id();
    let resting: Vec<Entity> = (0..sensors)
        .map(|i| {
            world
                .spawn((
                    Transform::from_translation(Vec3::new(i as f32 * 3.0, 0.0, 0.0)),
                    RigidBody::static_body(),
                    Collider {
                        shape: ColliderShape::Sphere { radius: 0.5 },
                        sensor: true,
                        active_events: EVENTS,
                        ..Collider::default()
                    },
                ))
                .id()
        })
        .collect();
    let mut ball = |at: Vec3| {
        world
            .spawn((
                Transform::from_translation(at),
                RigidBody::dynamic(),
                Collider {
                    shape: ColliderShape::Sphere { radius: 0.3 },
                    active_events: EVENTS,
                    ..Collider::default()
                },
            ))
            .id()
    };
    let last = sensors - 1;
    let inside = [0, 1, last].map(|i| ball(Vec3::new(i as f32 * 3.0 + 0.1, 0.2, 0.0)));
    ball(Vec3::new(1.5, 0.2, 5.0));
    let carried = world
        .spawn((
            Transform::from_translation(Vec3::new(1.5, -0.3, 0.0)),
            RigidBody::dynamic(),
            Collider {
                shape: ColliderShape::Sphere { radius: 0.3 },
                sensor: true,
                active_events: EVENTS,
                ..Collider::default()
            },
        ))
        .id();

    let mut expected: Pairs = [0, 1, last]
        .iter()
        .zip(inside)
        .map(|(&i, b)| (resting[i], b))
        .collect();
    expected.insert((carried, floor));
    (app, expected)
}

fn entered_after_steps(sensors: usize) -> (Pairs, Pairs) {
    let (mut app, expected) = scene(sensors);
    for _ in 0..6 {
        app.update();
    }
    let seen = std::mem::take(&mut app.world_mut().resource_mut::<Entered>().0);
    (seen, expected)
}

#[test]
fn many_resting_sensors_report_exactly_the_overlaps() {
    // 40 resting sensors, four dynamic solids: the overlaps are found from the solids' side.
    let (seen, expected) = entered_after_steps(40);
    assert_eq!(seen, expected);
}

#[test]
fn few_resting_sensors_report_exactly_the_overlaps() {
    // Two resting sensors, four dynamic solids: each sensor queries for its own overlaps.
    let (seen, expected) = entered_after_steps(2);
    assert_eq!(seen, expected);
}
