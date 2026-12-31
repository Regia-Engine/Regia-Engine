// SPDX-License-Identifier: MPL-2.0
//! Joints follow the lifetime of their bodies: destroying a body removes its joints, and disabling
//! a body parks them until it is enabled again.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use regia_phys_core::joint::{JointDef, JointError, JointId, SphericalJointDef};
use regia_phys_core::linalg::Transform;
use regia_phys_core::state::{restore, snapshot};
use regia_phys_core::{BodyDef, BodyId, BodyType, Shape, ShapeDef, StateHash, Vec3, World, WorldDef};

const DT: f32 = 1.0 / 60.0;

fn ball(world: &mut World, kind: BodyType, x: f32) -> BodyId {
    world
        .create_body(&BodyDef::new(
            kind,
            Vec3::new(x, 0.0, 0.0),
            ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.25)),
        ))
        .unwrap()
}

/// Ball joint half way between two bodies one meter apart on x.
fn link(world: &mut World, a: BodyId, b: BodyId) -> JointId {
    let base = JointDef {
        local_frame_a: Transform::from_translation(Vec3::X.scale(0.5)),
        local_frame_b: Transform::from_translation(Vec3::X.scale(-0.5)),
        ..JointDef::default()
    };
    let def = SphericalJointDef {
        base,
        ..SphericalJointDef::default()
    };
    world.create_spherical_joint(a, b, &def).unwrap()
}

fn assert_restores(world: &World) {
    world.validate().unwrap();
    let bytes = snapshot(world, 3).expect("save");
    let (_, copy): (_, World) = restore(&bytes).expect("a live world restores");
    assert_eq!(copy.state_hash(), world.state_hash());
}

#[test]
fn destroying_a_body_destroys_every_joint_on_it() {
    let mut world = World::new(WorldDef::default());
    let anchor = ball(&mut world, BodyType::Static, 0.0);
    let middle = ball(&mut world, BodyType::Dynamic, 1.0);
    let end = ball(&mut world, BodyType::Dynamic, 2.0);
    let far = ball(&mut world, BodyType::Dynamic, 3.0);
    let hold = link(&mut world, anchor, middle);
    let next = link(&mut world, middle, end);
    let filter = world
        .create_filter_joint(middle, far, &JointDef::default())
        .unwrap();
    let off = link(&mut world, end, middle);
    world.set_joint_enabled(off, false).unwrap();
    let kept = link(&mut world, end, far);
    world.step(DT);

    assert!(world.destroy_body(middle));
    assert_eq!(world.joint_count(), 1);
    for id in [hold, next, filter, off] {
        assert_eq!(world.destroy_joint(id), Err(JointError::InvalidJoint));
    }
    assert_restores(&world);

    // A new body in the freed slot starts with no joint.
    let reused = ball(&mut world, BodyType::Dynamic, 1.0);
    assert_eq!(reused, middle);
    for _ in 0..30 {
        world.step(DT);
    }
    assert!(world.position(reused).x == 1.0);
    assert_restores(&world);
    world.destroy_joint(kept).unwrap();
    assert_restores(&world);
}

#[test]
fn destroying_a_sleeping_chain_link_wakes_the_rest() {
    let mut world = World::new(WorldDef {
        gravity: Vec3::ZERO,
        ..WorldDef::default()
    });
    let a = ball(&mut world, BodyType::Dynamic, 0.0);
    let b = ball(&mut world, BodyType::Dynamic, 1.0);
    let c = ball(&mut world, BodyType::Dynamic, 2.0);
    link(&mut world, a, b);
    link(&mut world, b, c);
    for _ in 0..120 {
        world.step(DT);
    }
    assert!(!world.is_awake(a));
    assert!(world.destroy_body(b));
    assert_eq!(world.joint_count(), 0);
    assert!(world.is_awake(a) && world.is_awake(c));
    assert_restores(&world);
    world.step(DT);
    assert_restores(&world);
}

#[test]
fn a_disabled_body_parks_its_joints_until_it_is_enabled() {
    let mut world = World::new(WorldDef::default());
    let anchor = ball(&mut world, BodyType::Static, 0.0);
    let middle = ball(&mut world, BodyType::Dynamic, 1.0);
    let end = ball(&mut world, BodyType::Dynamic, 2.0);
    link(&mut world, anchor, middle);
    link(&mut world, middle, end);
    world.step(DT);

    assert!(world.disable_body(middle));
    assert_restores(&world);
    // With its only support parked the end body falls straight down.
    for _ in 0..30 {
        world.step(DT);
    }
    assert!(world.position(end).y < -1.0);
    assert_restores(&world);

    assert!(world.enable_body(middle));
    assert_eq!(world.joint_count(), 2);
    assert_restores(&world);
    for _ in 0..240 {
        world.step(DT);
    }
    // Both joints hold again.
    assert!((world.position(middle).length() - 1.0).abs() < 0.1);
    assert!(((world.position(end) - world.position(middle)).length()) < 1.1);
    assert_restores(&world);
}

#[test]
fn joints_edited_while_a_body_is_disabled_stay_parked() {
    let mut world = World::new(WorldDef::default());
    let a = ball(&mut world, BodyType::Dynamic, 0.0);
    let b = ball(&mut world, BodyType::Dynamic, 1.0);
    let c = ball(&mut world, BodyType::Dynamic, 2.0);
    let first = link(&mut world, a, b);
    assert!(world.disable_body(b));
    let second = link(&mut world, b, c);
    assert_restores(&world);
    world.set_joint_enabled(first, false).unwrap();
    assert_restores(&world);
    world.set_joint_enabled(first, true).unwrap();
    assert_restores(&world);
    assert!(world.disable_body(a));
    assert!(world.enable_body(b));
    assert_restores(&world);
    assert_eq!(world.body_island_id(b), world.body_island_id(c));
    world.destroy_joint(second).unwrap();
    assert!(world.enable_body(a));
    assert_eq!(world.body_island_id(a), world.body_island_id(b));
    assert_restores(&world);
}

#[test]
fn disabling_a_sleeping_jointed_body_keeps_the_world_valid() {
    let mut world = World::new(WorldDef {
        gravity: Vec3::ZERO,
        ..WorldDef::default()
    });
    let a = ball(&mut world, BodyType::Dynamic, 0.0);
    let b = ball(&mut world, BodyType::Dynamic, 1.0);
    link(&mut world, a, b);
    for _ in 0..120 {
        world.step(DT);
    }
    assert!(!world.is_awake(a));
    assert!(world.disable_body(a));
    assert_restores(&world);
    for _ in 0..60 {
        world.step(DT);
    }
    assert!(world.enable_body(a));
    assert_restores(&world);
    world.step(DT);
    assert_restores(&world);
}
