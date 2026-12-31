// SPDX-License-Identifier: MPL-2.0
//! Gear and rack joints on bodies that turn more than half a turn in one step.

#![allow(clippy::expect_used)]

use regia_phys_core::joint::{GearJointDef, PrismaticJointDef, RackAndPinionJointDef, RevoluteJointDef};
use regia_phys_core::{BodyDef, BodyId, BodyType, Shape, ShapeDef, Vec3, World, WorldDef};

const DT: f32 = 1.0 / 60.0;
/// 3.7 to 5 rad per step, about 1 rad per substep.
const SPEED: f32 = 280.0;

fn scene() -> (World, BodyId) {
    let mut world = World::new(WorldDef {
        gravity: Vec3::ZERO,
        ..WorldDef::default()
    });
    let ground = world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::ZERO,
            ShapeDef::new(Shape::cuboid(0.1, 0.1, 0.1)),
        ))
        .expect("ground");
    (world, ground)
}

/// A cube on a hinge about Z at `center`, turning at `speed`.
fn wheel(world: &mut World, ground: BodyId, center: Vec3, speed: f32) -> BodyId {
    let mut def = BodyDef::new(
        BodyType::Dynamic,
        center,
        ShapeDef::new(Shape::cuboid(0.3, 0.3, 0.3)),
    );
    def.allow_fast_rotation = true;
    let wheel = world.create_body(&def).expect("wheel");
    let mut hinge = RevoluteJointDef::default();
    hinge.base.local_frame_a.p = center;
    world.create_revolute_joint(ground, wheel, &hinge).expect("hinge");
    world.set_angular_velocity(wheel, Vec3::new(0.0, 0.0, speed));
    wheel
}

#[test]
fn a_gear_pair_keeps_its_ratio_past_half_a_turn_per_step() {
    let (mut world, ground) = scene();
    let a = wheel(&mut world, ground, Vec3::new(-2.0, 0.0, 0.0), SPEED);
    let b = wheel(&mut world, ground, Vec3::new(2.0, 0.0, 0.0), -SPEED / 2.0);
    let def = GearJointDef::from_axes(Vec3::Z, Vec3::Z, 2.0).expect("gear");
    world.create_gear_joint(a, b, &def).expect("gear joint");
    for step in 0..40 {
        world.step(DT);
        let (wa, wb) = (world.angular_velocity(a).z, world.angular_velocity(b).z);
        assert!(wa > 0.8 * SPEED, "step {step}: the driver slowed to {wa}");
        assert!(
            (wa + 2.0 * wb).abs() < 0.05 * SPEED,
            "step {step}: {wa} and {wb} left the ratio"
        );
    }
}

#[test]
fn a_rack_follows_a_pinion_past_half_a_turn_per_step() {
    let ratio = 40.0;
    let (mut world, ground) = scene();
    let pinion = wheel(&mut world, ground, Vec3::new(0.0, 2.0, 0.0), SPEED);
    let rack = world
        .create_body(&BodyDef::new(
            BodyType::Dynamic,
            Vec3::new(0.0, -2.0, 0.0),
            ShapeDef::new(Shape::cuboid(0.5, 0.1, 0.1)),
        ))
        .expect("rack");
    let mut slide = PrismaticJointDef::default();
    slide.base.local_frame_a.p = Vec3::new(0.0, -2.0, 0.0);
    world.create_prismatic_joint(ground, rack, &slide).expect("slide");
    world.set_linear_velocity(rack, Vec3::new(SPEED / ratio, 0.0, 0.0));
    let def = RackAndPinionJointDef::from_axes(Vec3::Z, Vec3::X, ratio).expect("rack");
    world
        .create_rack_and_pinion_joint(pinion, rack, &def)
        .expect("rack joint");
    for step in 0..40 {
        world.step(DT);
        let (w, v) = (world.angular_velocity(pinion).z, world.linear_velocity(rack).x);
        assert!(w > 0.8 * SPEED, "step {step}: the pinion slowed to {w}");
        assert!(
            (w - ratio * v).abs() < 0.05 * SPEED,
            "step {step}: {w} rad/s and {v} m/s left the ratio"
        );
    }
}
