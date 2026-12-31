// SPDX-License-Identifier: MPL-2.0
//! Planar snapshot and mass mutation invariants.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use regia_phys_core::state::{self, DetReadLimits};
use regia_phys_core::{BodyDef, BodyType, PlanarDef, Shape, ShapeDef, Vec3, World, WorldDef};

fn add_planar_section(world: &World) -> Vec<u8> {
    let mut bytes = state::to_bytes(world).unwrap();
    let count = u32::from_le_bytes(bytes[4..8].try_into().unwrap());
    bytes[4..8].copy_from_slice(&(count + 1).to_le_bytes());
    bytes.extend_from_slice(b"PLNR");
    bytes.extend_from_slice(&4u32.to_le_bytes());
    bytes.extend_from_slice(&1.0f32.to_le_bytes());
    bytes
}

#[test]
fn planar_snapshot_rejects_nonplanar_shapes_and_body_state() {
    for case in 0..5 {
        let mut world = World::new(WorldDef::default());
        let shape = if case == 0 {
            Shape::cuboid(0.5, 0.5, 0.5)
        } else {
            Shape::planar_box(0.5, 0.5, 1.0).unwrap()
        };
        let mut def = BodyDef::new(BodyType::Dynamic, Vec3::ZERO, ShapeDef::new(shape));
        match case {
            1 => def.position.z = 1.0,
            2 => def.linear_velocity.z = 1.0,
            3 => def.angular_velocity.x = 1.0,
            4 => def.angular_velocity.y = 1.0,
            _ => {}
        }
        world.create_body(&def).unwrap();
        let bytes = add_planar_section(&world);
        assert!(
            state::from_bytes::<World>(&bytes, DetReadLimits::DEFAULT).is_err(),
            "accepted nonplanar body state in case {case}"
        );
    }
}

#[test]
fn planar_snapshot_accepts_projected_mutations() {
    let mut world = World::new(WorldDef {
        planar: Some(PlanarDef::default()),
        ..WorldDef::default()
    });
    let id = world
        .create_body(&BodyDef::new(
            BodyType::Dynamic,
            Vec3::ZERO,
            ShapeDef::new(Shape::planar_circle([0.0, 0.0], 0.5)),
        ))
        .unwrap();
    world.set_linear_velocity(id, Vec3::new(1.0, 2.0, 3.0));
    world.set_angular_velocity(id, Vec3::new(1.0, 2.0, 3.0));
    world.apply_force(id, Vec3::new(2.0, 1.0, 4.0), Vec3::new(1.0, 0.0, 2.0), true);
    let bytes = state::to_bytes(&world).unwrap();
    let restored: World = state::from_bytes(&bytes, DetReadLimits::DEFAULT).unwrap();
    assert_eq!(restored.linear_velocity(id), Vec3::new(1.0, 2.0, 0.0));
    assert_eq!(restored.angular_velocity(id), Vec3::new(0.0, 0.0, 3.0));
}

#[test]
fn planar_world_box_circle_floor_example() {
    let slab = 1.0;
    let mut world = World::new(WorldDef {
        planar: Some(PlanarDef::new(slab)),
        ..WorldDef::default()
    });
    world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::ZERO,
            ShapeDef::new(Shape::planar_half_space([0.0, 1.0], 0.0).unwrap()),
        ))
        .unwrap();
    for (x, shape) in [
        (-2.0, Shape::planar_box(0.5, 0.5, slab).unwrap()),
        (2.0, Shape::planar_circle([0.0, 0.0], 0.5)),
    ] {
        world
            .create_body(&BodyDef::new(
                BodyType::Dynamic,
                Vec3::new(x, 2.0, 0.0),
                ShapeDef::new(shape),
            ))
            .unwrap();
    }
    for _ in 0..120 {
        world.step(1.0 / 60.0);
    }
    assert!(world.contacts().any(|contact| contact.touching));
    world.validate().unwrap();
}

#[test]
fn planar_slab_requires_representable_half_extent() {
    let slab = f32::from_bits(1);
    assert!(!PlanarDef::new(slab).is_valid());
    assert!(Shape::planar_box(0.5, 0.5, slab).is_err());
}

#[test]
fn planar_half_space_rejects_overflowing_normal_length() {
    assert!(Shape::planar_half_space([f32::MAX, f32::MAX], 0.0).is_err());
}
