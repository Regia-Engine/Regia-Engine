// SPDX-License-Identifier: MPL-2.0
//! The multibody (articulated) joint set through the facade on both backends (spec 15 § 8).
//!
//! A multibody joint lives in `PhysicsWorld::multibody_joints` (a raw rapier set: there is no
//! facade `Joint` wrapper for it). The rapier backend steps it in the pipeline; the phys_v2
//! backend mirrors each link's `GenericJoint` into a core joint, so an articulated body is really
//! constrained instead of left free. This test builds a fixed joint between a static anchor and a
//! dynamic body and checks the body is held: it runs identically on both backends.

use std::time::Duration;

use rapier3d::dynamics::FixedJointBuilder;
use rapier3d::math::Pose;
use regia_app::{App, FixedTime, TimeUpdateStrategy};
use regia_core::math::Vec3;
use regia_ecs::prelude::Entity;
use regia_physics::{
    Collider, ColliderShape, PhysicsPlugin, PhysicsPose, PhysicsWorld, RigidBody, RigidBodyHandle,
};
use regia_scene::Transform;

/// A static anchor at the origin and a dynamic body one metre above it, both with a ball collider.
fn pair(app: &mut App) -> (Entity, Entity) {
    let anchor = app
        .world_mut()
        .spawn((
            Transform::from_translation(Vec3::ZERO),
            RigidBody::static_body(),
            Collider {
                shape: ColliderShape::Sphere { radius: 0.1 },
                ..Collider::default()
            },
        ))
        .id();
    let body = app
        .world_mut()
        .spawn((
            Transform::from_translation(Vec3::new(0.0, 1.0, 0.0)),
            RigidBody::dynamic(),
            Collider {
                shape: ColliderShape::Sphere { radius: 0.1 },
                ..Collider::default()
            },
        ))
        .id();
    (anchor, body)
}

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

/// The body's translation after the last step, from the facade's pose component.
fn translation(app: &App, entity: Entity) -> Vec3 {
    app.world().get::<PhysicsPose>(entity).map_or_else(
        || {
            app.world()
                .get::<Transform>(entity)
                .expect("transform")
                .translation
        },
        |p| p.translation,
    )
}

/// A fixed multibody joint welds the dynamic body to the anchor, so it does not fall.
#[test]
fn a_fixed_multibody_joint_holds_the_body_to_its_anchor() {
    let mut app = physics_app();
    let (anchor, body) = pair(&mut app);
    app.update();
    {
        let anchor_handle = app
            .world()
            .get::<RigidBodyHandle>(anchor)
            .expect("anchor handle")
            .to_handle();
        let body_handle = app
            .world()
            .get::<RigidBodyHandle>(body)
            .expect("body handle")
            .to_handle();
        let joint = FixedJointBuilder::new()
            .local_frame1(Pose::from_parts(
                rapier3d::math::Vector::new(0.0, 1.0, 0.0),
                rapier3d::math::Rotation::IDENTITY,
            ))
            .local_frame2(Pose::IDENTITY)
            .build();
        app.world_mut()
            .resource_mut::<PhysicsWorld>()
            .multibody_joints
            .insert(anchor_handle, body_handle, joint, true);
    }
    for _ in 0..120 {
        app.update();
    }
    let pos = translation(&app, body);
    assert!(
        pos.y > 0.8,
        "the fixed multibody joint let the body fall to y={}",
        pos.y
    );
    assert!(
        (pos.x.abs() < 0.05) && (pos.z.abs() < 0.05),
        "the body drifted off its anchor: {pos}"
    );
}

/// Without the joint the same body falls (it comes to rest on the anchor's collider), so the hold
/// above is the joint's doing, not a resting contact.
#[test]
fn the_same_body_without_the_joint_falls() {
    let mut app = physics_app();
    let (_, body) = pair(&mut app);
    app.update();
    for _ in 0..120 {
        app.update();
    }
    let pos = translation(&app, body);
    assert!(
        pos.y < 0.5,
        "the unjointed body should have fallen onto the anchor, but stayed at y={}",
        pos.y
    );
}

/// On phys_v2 the multibody joint is no longer reported unsupported, and stepping a world that
/// has one does not count a `multibody-joints` gap.
#[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
#[test]
fn phys_v2_reports_multibody_joints_as_supported() {
    let mut app = physics_app();
    let (anchor, body) = pair(&mut app);
    app.update();
    {
        let anchor_handle = app
            .world()
            .get::<RigidBodyHandle>(anchor)
            .expect("anchor handle")
            .to_handle();
        let body_handle = app
            .world()
            .get::<RigidBodyHandle>(body)
            .expect("body handle")
            .to_handle();
        let joint = FixedJointBuilder::new()
            .local_frame1(Pose::from_parts(
                rapier3d::math::Vector::new(0.0, 1.0, 0.0),
                rapier3d::math::Rotation::IDENTITY,
            ))
            .local_frame2(Pose::IDENTITY)
            .build();
        app.world_mut()
            .resource_mut::<PhysicsWorld>()
            .multibody_joints
            .insert(anchor_handle, body_handle, joint, true);
    }
    for _ in 0..4 {
        app.update();
    }
    let physics = app.world().resource::<PhysicsWorld>();
    let info = physics.backend_info();
    assert!(
        !info.unsupported.contains(&"multibody-joints"),
        "phys_v2 still reports multibody-joints unsupported: {:?}",
        info.unsupported
    );
    assert!(
        !info
            .unsupported_hits
            .iter()
            .any(|(name, _)| *name == "multibody-joints"),
        "phys_v2 counted a multibody-joints gap: {:?}",
        info.unsupported_hits
    );
}
