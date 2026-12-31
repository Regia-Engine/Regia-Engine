// SPDX-License-Identifier: MPL-2.0
//! The multibody (articulated) joint set through the facade (spec 15 § 8).
//!
//! `PhysicsWorld::create_multibody_joint` links two bodies in reduced coordinates (there is no
//! facade `Joint` component for it). The phys_v2 backend mirrors each link's joint frames into a core
//! joint, so an articulated body is really constrained instead of left free. These tests build links
//! between an anchor and a dynamic body and check how the body moves. A removal by handle and a link
//! with the kinematic flag have no typed call: `backend::multibody_tests` covers them inside the crate.

use std::time::Duration;

use regia_app::{App, FixedTime, TimeUpdateStrategy};
use regia_core::math::Vec3;
use regia_ecs::prelude::Entity;
use regia_physics::{
    BodyHandle, Collider, ColliderShape, JointDescriptor, JointKind, JointMotorConfig, PhysicsPlugin,
    PhysicsPose, PhysicsWorld, RigidBody,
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

fn step_n(app: &mut App, n: u32) {
    for _ in 0..n {
        app.update();
    }
}

/// Links `body` to `anchor` with a multibody joint described by `joint`.
fn insert_link(app: &mut App, anchor: Entity, body: Entity, joint: &JointDescriptor) {
    let anchor_handle = *app.world().get::<BodyHandle>(anchor).expect("anchor handle");
    let body_handle = *app.world().get::<BodyHandle>(body).expect("body handle");
    assert!(
        app.world_mut()
            .resource_mut::<PhysicsWorld>()
            .create_multibody_joint(anchor_handle, body_handle, joint),
        "the multibody joint was not inserted"
    );
}

/// A weld that keeps the body one metre above the anchor.
fn fixed_weld() -> JointDescriptor {
    JointDescriptor::fixed().with_local_anchor_a(Vec3::new(0.0, 1.0, 0.0))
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
    insert_link(&mut app, anchor, body, &fixed_weld());
    step_n(&mut app, 120);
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
    step_n(&mut app, 120);
    let pos = translation(&app, body);
    assert!(
        pos.y < 0.5,
        "the unjointed body should have fallen onto the anchor, but stayed at y={}",
        pos.y
    );
}

/// On phys_v2 the multibody joint is no longer reported unsupported, and stepping a world that
/// has one does not count a `multibody-joints` gap.
#[test]
fn phys_v2_reports_multibody_joints_as_supported() {
    let mut app = physics_app();
    let (anchor, body) = pair(&mut app);
    app.update();
    insert_link(&mut app, anchor, body, &fixed_weld());
    step_n(&mut app, 4);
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

/// A kinematic root (the parent body is kinematic, not fixed) still welds the child.
#[test]
fn a_fixed_joint_on_a_kinematic_root_holds_the_child() {
    let mut app = physics_app();
    let anchor = app
        .world_mut()
        .spawn((
            Transform::from_translation(Vec3::ZERO),
            RigidBody::kinematic(),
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
    app.update();
    insert_link(&mut app, anchor, body, &fixed_weld());
    step_n(&mut app, 120);
    let pos = translation(&app, body);
    assert!(
        pos.y > 0.8,
        "the kinematic root let the welded child fall to y={}",
        pos.y
    );
}

/// A revolute around Z lets the offset body rotate about the hinge while keeping its length.
#[test]
fn a_revolute_multibody_joint_swings_and_keeps_its_length() {
    let mut app = physics_app();
    let anchor = app
        .world_mut()
        .spawn((
            Transform::from_translation(Vec3::ZERO),
            RigidBody::static_body(),
            Collider {
                shape: ColliderShape::Sphere { radius: 0.05 },
                // At the default density of 1 kg/m³ the hinge angle moves too little to see. 1000 kg/m³ is
                // a normal solid.
                density: 1000.0,
                ..Collider::default()
            },
        ))
        .id();
    let body = app
        .world_mut()
        .spawn((
            Transform::from_translation(Vec3::new(1.0, 1.0, 0.0)),
            RigidBody::dynamic(),
            Collider {
                shape: ColliderShape::Sphere { radius: 0.05 },
                density: 1000.0,
                ..Collider::default()
            },
        ))
        .id();
    app.update();
    // The free coordinate is the angle about the hinge axis Z. A velocity motor drives it, and gravity
    // pulls the offset mass. Either one has to carry the body off its start pose; the hinge length is
    // checked separately.
    let joint = JointDescriptor {
        kind: JointKind::Revolute {
            axis: Vec3::Z,
            limits: None,
            motor: Some(JointMotorConfig {
                target_position: 0.0,
                target_velocity: 2.0,
                stiffness: 0.0,
                damping: 1.0,
                max_force: 0.0,
            }),
        },
        ..JointDescriptor::default()
    }
    .with_anchors(Vec3::new(0.0, 1.0, 0.0), Vec3::new(-1.0, 0.0, 0.0))
    .with_contacts_enabled(false);
    insert_link(&mut app, anchor, body, &joint);
    let start = translation(&app, body);
    step_n(&mut app, 90);
    let pos = translation(&app, body);
    let hinge = Vec3::new(0.0, 1.0, 0.0);
    let distance = (pos - hinge).length();
    assert!(
        (distance - 1.0).abs() < 0.2,
        "the revolute joint did not keep the hinge length: pos {pos} distance {distance}"
    );
    assert!(
        (pos - start).length() > 0.25,
        "the revolute joint did not let the body rotate about its hinge: start {start} pos {pos}"
    );
    assert!(
        pos.z.abs() < 0.2,
        "the revolute joint let the body leave the hinge plane: {pos}"
    );
}

/// A prismatic joint along X holds the body up and lets a force along X slide it.
#[test]
fn a_prismatic_multibody_joint_slides_along_its_axis() {
    let mut app = physics_app();
    let (anchor, body) = pair(&mut app);
    app.update();
    let joint = JointDescriptor::prismatic(Vec3::X)
        .with_anchors(Vec3::new(0.0, 1.0, 0.0), Vec3::ZERO)
        .with_contacts_enabled(false);
    insert_link(&mut app, anchor, body, &joint);
    // Same reduced-coordinate rule as the revolute: a rigid-body linear velocity is overwritten
    // from the joint dof, which stays at rest. A persistent force along the free axis drives it.
    // 0.008 N on the default-density ball (about 0.004 kg) slides it past 0.4 m in 60 steps.
    let handle = *app.world().get::<BodyHandle>(body).expect("body handle");
    assert!(app.world_mut().resource_mut::<PhysicsWorld>().add_body_force(
        handle,
        Vec3::new(0.008, 0.0, 0.0),
        true
    ));
    step_n(&mut app, 60);
    let pos = translation(&app, body);
    assert!(
        pos.y > 0.8,
        "the prismatic joint let the body fall off its axis: {pos}"
    );
    assert!(
        pos.x > 0.4,
        "the prismatic joint did not let the body slide along X: {pos}"
    );
}

/// Despawning the anchor body drops the joint and the child falls. The step does not panic.
#[test]
fn despawning_the_anchor_drops_the_joint() {
    let mut app = physics_app();
    let (anchor, body) = pair(&mut app);
    app.update();
    insert_link(&mut app, anchor, body, &fixed_weld());
    step_n(&mut app, 15);
    app.world_mut().despawn(anchor);
    step_n(&mut app, 90);
    let pos = translation(&app, body);
    assert!(
        pos.y < 0.5,
        "despawning the anchor left the child held at y={}",
        pos.y
    );
}

/// Despawning the child body removes its joint. The anchor stays and later steps do not panic.
#[test]
fn despawning_the_child_removes_its_joint() {
    let mut app = physics_app();
    let (anchor, body) = pair(&mut app);
    app.update();
    insert_link(&mut app, anchor, body, &fixed_weld());
    step_n(&mut app, 15);
    app.world_mut().despawn(body);
    step_n(&mut app, 30);
    let pos = translation(&app, anchor);
    assert!(
        pos.y.abs() < 0.05 && pos.x.abs() < 0.05,
        "the anchor moved after the child was despawned: {pos}"
    );
}
