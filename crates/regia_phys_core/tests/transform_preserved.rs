// SPDX-License-Identifier: MPL-2.0
//! A facade pose write keeps a near-unit quaternion's bits (ADR-15669).
//!
//! `set_body_transform` always renormalizes, and `1/sqrt(l2)` moves the last bits of a
//! quaternion that is already a rotation. `set_body_transform_preserved` stores that
//! quaternion unchanged and still renormalizes one that is not near unit length.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use regia_phys_core::linalg::{Mat3, Transform};
use regia_phys_core::{BodyDef, BodyType, MassData, Quaternion, Shape, ShapeDef, Vec3, World, WorldDef};

fn body() -> (World, regia_phys_core::BodyId) {
    let mut world = World::new(WorldDef::default());
    let id = world
        .create_body(&BodyDef::new(
            BodyType::Dynamic,
            Vec3::ZERO,
            ShapeDef::new(Shape::cuboid(0.5, 0.5, 0.5)),
        ))
        .expect("body");
    (world, id)
}

/// Scalar `1 + 1e-7` is within `1e-6` of unit length, and normalizing it changes the bits.
#[test]
fn a_near_unit_quaternion_keeps_its_bits() {
    let (mut world, id) = body();
    let q = Quaternion::new(Vec3::ZERO, 1.0 + 1.0e-7);
    let l2 = q.v.length_squared() + q.s * q.s;
    assert!(
        (l2 - 1.0).abs() <= 1.0e-6,
        "the fixture must sit inside the slack"
    );
    let normalized = q.normalize();
    assert_ne!(
        normalized.s.to_bits(),
        q.s.to_bits(),
        "normalizing this quaternion must change a bit, or the test proves nothing"
    );

    world.set_body_transform(id, Transform::new(Vec3::ZERO, q), false);
    assert_eq!(world.rotation(id).s.to_bits(), normalized.s.to_bits());

    world.set_body_transform_preserved(id, Transform::new(Vec3::new(0.25, 0.0, 0.0), q), false);
    let kept = world.rotation(id);
    assert_eq!(kept.s.to_bits(), q.s.to_bits());
    assert_eq!(kept.v.x.to_bits(), 0);
    assert_eq!(world.position(id).x.to_bits(), 0.25_f32.to_bits());
}

/// A quaternion that is not a rotation is still normalized on the preserving path.
#[test]
fn a_far_quaternion_is_still_normalized() {
    let (mut world, id) = body();
    let q = Quaternion::new(Vec3::new(0.0, 0.5, 0.0), 0.5);
    let l2 = q.v.length_squared() + q.s * q.s;
    assert!((l2 - 1.0).abs() > 1.0e-6);
    world.set_body_transform_preserved(id, Transform::new(Vec3::ZERO, q), false);
    let stored = world.rotation(id);
    let normalized = q.normalize();
    assert_eq!(stored.s.to_bits(), normalized.s.to_bits());
    assert_eq!(stored.v.y.to_bits(), normalized.v.y.to_bits());
}

/// A body whose center of mass is not the origin, stepped, then overwritten with its own
/// published pose, takes the same next step as a body that was never overwritten.
#[test]
fn a_rewritten_pose_matches_the_next_step() {
    let mut plain = offset_world();
    let mut saved = offset_world();
    let dt = 1.0 / 60.0;
    for step in 0..180 {
        plain.0.step(dt);
        saved.0.step(dt);
        let id = plain.1;
        plain.0.canonicalize_body_center(id);
        saved.0.canonicalize_body_center(saved.1);
        let pose = Transform::new(plain.0.position(id), plain.0.rotation(id));
        let linear = plain.0.linear_velocity(id);
        let angular = plain.0.angular_velocity(id);
        saved.0.set_body_transform_preserved(saved.1, pose, true);
        saved.0.set_linear_velocity(saved.1, linear);
        saved.0.set_angular_velocity(saved.1, angular);
        assert_eq!(
            saved.0.center_of_mass(saved.1).y.to_bits(),
            plain.0.center_of_mass(id).y.to_bits(),
            "step {step}: rewriting the published pose moved the center of mass"
        );
    }
    plain.0.step(dt);
    saved.0.step(dt);
    let id = plain.1;
    assert_eq!(
        saved.0.position(saved.1).y.to_bits(),
        plain.0.position(id).y.to_bits()
    );
}

fn offset_world() -> (World, regia_phys_core::BodyId) {
    let mut world = World::new(WorldDef::default());
    let id = world
        .create_body(&BodyDef::new(
            BodyType::Dynamic,
            Vec3::new(0.2, 1.5, -0.4),
            ShapeDef::new(Shape::cuboid(0.5, 0.5, 0.5)),
        ))
        .expect("body");
    assert!(world.set_body_mass_data(
        id,
        MassData {
            mass: 12.0,
            center: Vec3::new(0.0, -0.3, 0.0),
            inertia: Mat3::IDENTITY,
        },
    ));
    world.set_linear_velocity(id, Vec3::new(0.4, 0.0, -1.2));
    world.set_angular_velocity(id, Vec3::new(0.2, -0.15, 0.35));
    (world, id)
}

/// A non-finite pose is ignored on both writes.
#[test]
fn a_non_finite_pose_is_ignored() {
    let (mut world, id) = body();
    let before = world.rotation(id).s.to_bits();
    let q = Quaternion::new(Vec3::ZERO, f32::NAN);
    world.set_body_transform_preserved(id, Transform::new(Vec3::new(3.0, 0.0, 0.0), q), false);
    world.set_body_transform(id, Transform::new(Vec3::new(4.0, 0.0, 0.0), q), false);
    assert_eq!(world.rotation(id).s.to_bits(), before);
    assert_eq!(world.position(id).x.to_bits(), 0.0_f32.to_bits());
}
