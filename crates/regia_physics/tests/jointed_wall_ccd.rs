// SPDX-License-Identifier: MPL-2.0
//! Jointed bodies thrown at a thin wall stay on the near side.
//!
//! The layout matches the solver bench's ragdoll-impact scene: twenty ragdolls of eleven
//! capsules, thrown from z = 5 into a static wall whose faces are at z = ±0.1. A segment is
//! behind the wall when its center's z is below -0.1. Both backends must leave every segment
//! on the near side at 50 m/s and at 100 m/s (ADR-15123). Poses are read from `PhysicsPose`.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::f32::consts::PI;
use std::time::Duration;

use regia_app::{App, FixedTime, TimeUpdateStrategy};
use regia_core::math::{Quat, Vec3};
use regia_ecs::prelude::Entity;
use regia_physics::{
    Collider, ColliderShape, Joint, JointKind, JointNoContacts, PhysicsPlugin, PhysicsPose, PhysicsWorld,
    RigidBody, ShapeAxis, Velocity,
};
use regia_scene::Transform;

const WALL_HALF_Z: f32 = 0.1;
const REACH_Z: f32 = WALL_HALF_Z + 0.2;
const STEPS: u32 = 12;

struct Segment {
    center: Vec3,
    radius: f32,
    half_height: f32,
    mass: f32,
}

const fn seg(x: f32, y: f32, radius: f32, half_height: f32, mass: f32) -> Segment {
    Segment {
        center: Vec3::new(x, y, 0.0),
        radius,
        half_height,
        mass,
    }
}

const SEGMENTS: [Segment; 11] = [
    seg(0.0, 1.0, 0.13, 0.05, 10.65),
    seg(0.0, 1.38, 0.15, 0.12, 26.6),
    seg(0.0, 1.78, 0.11, 0.02, 6.1),
    seg(-0.25, 1.38, 0.05, 0.10, 2.1),
    seg(-0.25, 1.08, 0.045, 0.10, 1.65),
    seg(0.25, 1.38, 0.05, 0.10, 2.1),
    seg(0.25, 1.08, 0.045, 0.10, 1.65),
    seg(-0.1, 0.65, 0.07, 0.13, 7.5),
    seg(-0.1, 0.25, 0.055, 0.14, 4.6),
    seg(0.1, 0.65, 0.07, 0.13, 7.5),
    seg(0.1, 0.25, 0.055, 0.14, 4.6),
];

struct Link {
    child: usize,
    parent: usize,
    at: Vec3,
    bone: Vec3,
    /// Bend toward +Z (a knee) when true, toward −Z otherwise.
    flex_back: bool,
    bend: (f32, f32),
    side: (f32, f32),
    twist: (f32, f32),
}

/// Authored bend, side and twist ranges, in that order.
struct AngularLimits {
    bend: (f32, f32),
    side: (f32, f32),
    twist: (f32, f32),
}

const fn limits(bend: (f32, f32), side: (f32, f32), twist: (f32, f32)) -> AngularLimits {
    AngularLimits { bend, side, twist }
}

const fn link(
    child: usize,
    parent: usize,
    at: (f32, f32),
    up: bool,
    flex_back: bool,
    angular: AngularLimits,
) -> Link {
    Link {
        child,
        parent,
        at: Vec3::new(at.0, at.1, 0.0),
        bone: if up { Vec3::Y } else { Vec3::NEG_Y },
        flex_back,
        bend: angular.bend,
        side: angular.side,
        twist: angular.twist,
    }
}

const LINKS: [Link; 10] = [
    link(
        1,
        0,
        (0.0, 1.15),
        true,
        false,
        limits((-0.35, 0.7), (-0.35, 0.35), (-0.5, 0.5)),
    ),
    link(
        2,
        1,
        (0.0, 1.63),
        true,
        false,
        limits((-0.6, 0.8), (-0.6, 0.6), (-1.0, 1.0)),
    ),
    link(
        3,
        1,
        (-0.25, 1.55),
        false,
        false,
        limits((-0.8, 1.6), (-1.5, 1.5), (-1.0, 1.0)),
    ),
    link(
        4,
        3,
        (-0.25, 1.23),
        false,
        false,
        limits((0.0, 2.4), (-0.35, 0.35), (-1.2, 1.2)),
    ),
    link(
        5,
        1,
        (0.25, 1.55),
        false,
        false,
        limits((-0.8, 1.6), (-1.5, 1.5), (-1.0, 1.0)),
    ),
    link(
        6,
        5,
        (0.25, 1.23),
        false,
        false,
        limits((0.0, 2.4), (-0.35, 0.35), (-1.2, 1.2)),
    ),
    link(
        7,
        0,
        (-0.1, 0.9),
        false,
        false,
        limits((-0.4, 1.8), (-0.7, 0.7), (-0.6, 0.6)),
    ),
    link(
        8,
        7,
        (-0.1, 0.45),
        false,
        true,
        limits((0.0, 2.3), (-0.15, 0.15), (-0.3, 0.3)),
    ),
    link(
        9,
        0,
        (0.1, 0.9),
        false,
        false,
        limits((-0.4, 1.8), (-0.7, 0.7), (-0.6, 0.6)),
    ),
    link(
        10,
        9,
        (0.1, 0.45),
        false,
        true,
        limits((0.0, 2.3), (-0.15, 0.15), (-0.3, 0.3)),
    ),
];

fn app() -> App {
    let mut app = App::new();
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(
        1.0 / 60.0,
    )));
    let mut fixed = FixedTime::default();
    fixed.hz = 60.0;
    app.insert_resource(fixed).add_plugins(PhysicsPlugin);
    app
}

fn spawn_ragdoll(app: &mut App, origin: Vec3, speed: f32, segments: &mut Vec<Entity>) {
    let base = segments.len();
    let world = app.world_mut();
    for segment in &SEGMENTS {
        let volume =
            PI * segment.radius * segment.radius * (2.0 * segment.half_height + 4.0 / 3.0 * segment.radius);
        let entity = world
            .spawn((
                Transform::from_translation(origin + segment.center),
                RigidBody::dynamic(),
                Collider {
                    shape: ColliderShape::Capsule {
                        half_height: segment.half_height,
                        radius: segment.radius,
                        axis: ShapeAxis::Y,
                    },
                    density: segment.mass / volume,
                    friction: 0.7,
                    ..Collider::default()
                },
                Velocity {
                    linear: Vec3::new(0.0, 0.0, -speed),
                    angular: Vec3::ZERO,
                },
            ))
            .id();
        segments.push(entity);
    }
    for link in &LINKS {
        let child = segments[base + link.child];
        let parent = segments[base + link.parent];
        let flex = if link.flex_back { Vec3::Z } else { Vec3::NEG_Z };
        let bend_axis = link.bone.cross(flex);
        world.entity_mut(child).insert((
            Joint {
                kind: JointKind::SwingTwist {
                    twist_axis: link.bone,
                    bend_axis,
                    bend: link.bend,
                    side: link.side,
                    twist: link.twist,
                    rest: Some(Quat::IDENTITY),
                },
                connected: parent,
                anchor: link.at - SEGMENTS[link.child].center,
                connected_anchor: link.at - SEGMENTS[link.parent].center,
                break_force: 0.0,
            },
            JointNoContacts,
        ));
    }
}

fn step_once(app: &mut App) {
    let before = app.world().resource::<PhysicsWorld>().stats().steps;
    for _ in 0..4 {
        app.update();
        if app.world().resource::<PhysicsWorld>().stats().steps > before {
            return;
        }
    }
    panic!("a fixed step did not run");
}

/// Throw twenty ragdolls at `speed` and require every segment to reach the wall and none to
/// finish behind it.
fn impact(speed: f32) {
    let mut app = app();
    app.world_mut().spawn((
        Transform::from_translation(Vec3::new(0.0, -0.5, 0.0)),
        RigidBody::static_body(),
        Collider {
            shape: ColliderShape::Box {
                half_extents: Vec3::new(40.0, 0.5, 40.0),
            },
            friction: 0.8,
            ..Collider::default()
        },
    ));
    app.world_mut().spawn((
        Transform::from_translation(Vec3::new(0.0, 5.0, 0.0)),
        RigidBody::static_body(),
        Collider {
            shape: ColliderShape::Box {
                half_extents: Vec3::new(10.0, 5.0, WALL_HALF_Z),
            },
            friction: 0.6,
            ..Collider::default()
        },
    ));
    let mut segments = Vec::new();
    for row in 0..4 {
        for col in 0..5 {
            let origin = Vec3::new((col as f32 - 2.0) * 1.5, 0.5 + row as f32 * 2.2, 5.0);
            spawn_ragdoll(&mut app, origin, speed, &mut segments);
        }
    }
    assert_eq!(segments.len(), 220);
    // The first update may only register the spawns. The twelve counted steps follow it.
    step_once(&mut app);
    let mut nearest = vec![f32::INFINITY; segments.len()];
    for _ in 0..STEPS {
        step_once(&mut app);
        for (nearest, entity) in nearest.iter_mut().zip(&segments) {
            let z = app
                .world()
                .get::<PhysicsPose>(*entity)
                .expect("pose")
                .translation
                .z;
            *nearest = nearest.min(z);
        }
    }
    let mut through = 0usize;
    let mut reached = 0usize;
    for (entity, nearest) in segments.iter().zip(&nearest) {
        let z = app
            .world()
            .get::<PhysicsPose>(*entity)
            .expect("pose")
            .translation
            .z;
        if z < -WALL_HALF_Z {
            through += 1;
        }
        if *nearest <= REACH_Z {
            reached += 1;
        }
    }
    assert_eq!(
        through, 0,
        "{through} of 220 segments finished behind the wall at {speed} m/s"
    );
    assert_eq!(
        reached, 220,
        "only {reached} of 220 segments reached the wall at {speed} m/s"
    );
}

#[test]
fn ragdolls_at_50_mps_stay_in_front_of_the_wall() {
    impact(50.0);
}

#[test]
fn ragdolls_at_100_mps_stay_in_front_of_the_wall() {
    impact(100.0);
}
