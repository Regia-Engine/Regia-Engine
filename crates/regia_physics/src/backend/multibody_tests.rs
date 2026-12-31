// SPDX-License-Identifier: MPL-2.0
//! Multibody links that have no typed call on `PhysicsWorld`: a link removed by its handle and a link
//! inserted with the kinematic flag. The links with a typed call are tested in
//! `tests/multibody_joints.rs`.

use std::time::Duration;

use rapier3d::dynamics::{GenericJoint, MultibodyJointHandle};
use regia_app::{App, FixedTime, TimeUpdateStrategy};
use regia_core::math::Vec3;
use regia_ecs::prelude::Entity;
use regia_scene::Transform;

use crate::{
    BodyHandle, Collider, ColliderShape, JointDescriptor, PhysicsPlugin, PhysicsPose, PhysicsWorld, RigidBody,
};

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

fn step_n(app: &mut App, n: u32) {
    for _ in 0..n {
        app.update();
    }
}

/// Spawns a ball of 0.1 m radius with `rigid` at `translation`.
fn ball(app: &mut App, rigid: RigidBody, translation: Vec3) -> Entity {
    app.world_mut()
        .spawn((
            Transform::from_translation(translation),
            rigid,
            Collider {
                shape: ColliderShape::Sphere { radius: 0.1 },
                ..Collider::default()
            },
        ))
        .id()
}

/// A static anchor at the origin and a dynamic body one metre above it, both known to the physics world.
fn pair(app: &mut App) -> (Entity, Entity) {
    let anchor = ball(app, RigidBody::static_body(), Vec3::ZERO);
    let body = ball(app, RigidBody::dynamic(), Vec3::new(0.0, 1.0, 0.0));
    app.update();
    (anchor, body)
}

/// A weld that keeps the body one metre above the anchor.
fn fixed_weld() -> GenericJoint {
    JointDescriptor::fixed()
        .with_local_anchor_a(Vec3::new(0.0, 1.0, 0.0))
        .to_rapier_joint(None)
}

/// The backend handles of `anchor` and `body`.
fn handles(
    app: &App,
    anchor: Entity,
    body: Entity,
) -> (
    rapier3d::dynamics::RigidBodyHandle,
    rapier3d::dynamics::RigidBodyHandle,
) {
    let handle = |entity| {
        app.world()
            .get::<BodyHandle>(entity)
            .expect("body handle")
            .to_handle()
    };
    (handle(anchor), handle(body))
}

fn height(app: &App, entity: Entity) -> f32 {
    app.world()
        .get::<PhysicsPose>(entity)
        .expect("pose")
        .translation
        .y
}

/// Removing the multibody joint releases the body, so it falls.
#[test]
fn removing_the_multibody_joint_lets_the_body_fall() {
    let mut app = physics_app();
    let (anchor, body) = pair(&mut app);
    let (raw_anchor, raw_body) = handles(&app, anchor, body);
    let link: MultibodyJointHandle = app
        .world_mut()
        .resource_mut::<PhysicsWorld>()
        .multibody_joints
        .insert(raw_anchor, raw_body, fixed_weld(), true)
        .expect("multibody joint");
    step_n(&mut app, 30);
    let held = height(&app, body);
    assert!(held > 0.8, "the joint did not hold before removal: y={held}");
    app.world_mut()
        .resource_mut::<PhysicsWorld>()
        .multibody_joints
        .remove(link, true);
    step_n(&mut app, 90);
    let y = height(&app, body);
    assert!(
        y < 0.5,
        "removing the multibody joint left the body held at y={y}"
    );
}

/// A fixed link inserted as kinematic (the joint flag, not the body type) still welds the child.
#[test]
fn a_kinematic_fixed_link_still_welds() {
    let mut app = physics_app();
    let (anchor, body) = pair(&mut app);
    let (raw_anchor, raw_body) = handles(&app, anchor, body);
    app.world_mut()
        .resource_mut::<PhysicsWorld>()
        .multibody_joints
        .insert_kinematic(raw_anchor, raw_body, fixed_weld(), true)
        .expect("kinematic multibody joint");
    step_n(&mut app, 120);
    let y = height(&app, body);
    assert!(y > 0.8, "the kinematic fixed link let the body fall to y={y}");
}
