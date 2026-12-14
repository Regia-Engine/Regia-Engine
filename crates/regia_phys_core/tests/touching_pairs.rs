// SPDX-License-Identifier: MPL-2.0
//! `World::touching_pairs` and `World::set_gravity`: the two read/write hooks a host facade needs to
//! raise pair events and follow a gravity change without rebuilding the world.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use regia_phys_core::{BodyDef, BodyType, Shape, ShapeDef, Vec3, World, WorldDef};

const DT: f32 = 1.0 / 60.0;

fn ground_and_box(world: &mut World, box_y: f32) -> (regia_phys_core::BodyId, regia_phys_core::BodyId) {
    let ground = world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::new(0.0, -0.5, 0.0),
            ShapeDef::new(Shape::cuboid(5.0, 0.5, 5.0)),
        ))
        .unwrap();
    let cube = world
        .create_body(&BodyDef::new(
            BodyType::Dynamic,
            Vec3::new(0.0, box_y, 0.0),
            ShapeDef::new(Shape::cuboid(0.5, 0.5, 0.5)),
        ))
        .unwrap();
    (ground, cube)
}

#[test]
fn a_resting_box_lists_one_touching_pair_carrying_its_weight() {
    let mut world = World::new(WorldDef::default());
    let (ground, cube) = ground_and_box(&mut world, 0.5);
    for _ in 0..30 {
        world.step(DT);
    }
    let pairs = world.touching_pairs();
    assert_eq!(pairs.len(), 1, "{pairs:?}");
    let pair = pairs[0];
    assert_eq!((pair.body_a, pair.body_b), (ground.min(cube), ground.max(cube)));
    assert_eq!((pair.child_a, pair.child_b), (-1, -1));
    // A resting box's contact carries its weight over the step: m g dt.
    let weight_impulse = world.mass(cube) * 10.0 * DT;
    assert!(
        (pair.normal_impulse - weight_impulse).abs() < 0.05 * weight_impulse,
        "impulse {} vs weight impulse {weight_impulse}",
        pair.normal_impulse
    );
}

/// A sphere resting on a box ground: the box (a hull) outranks the sphere, so it is the contact's
/// shape A whichever body was created first. `flipped` reports when that puts shape A on the higher
/// body, and the manifold normal and `anchor_a` follow shape A.
#[test]
fn flipped_names_the_body_that_holds_shape_a() {
    for sphere_first in [true, false] {
        let mut world = World::new(WorldDef::default());
        let sphere_def = BodyDef::new(
            BodyType::Dynamic,
            Vec3::new(0.0, 0.5, 0.0),
            ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.5)),
        );
        let ground_def = BodyDef::new(
            BodyType::Static,
            Vec3::new(0.0, -0.5, 0.0),
            ShapeDef::new(Shape::cuboid(5.0, 0.5, 5.0)),
        );
        let ground = if sphere_first {
            world.create_body(&sphere_def).unwrap();
            world.create_body(&ground_def).unwrap()
        } else {
            world.create_body(&ground_def).unwrap()
        };
        if !sphere_first {
            world.create_body(&sphere_def).unwrap();
        }
        for _ in 0..30 {
            world.step(DT);
        }
        let pairs = world.touching_pairs();
        assert_eq!(pairs.len(), 1, "{pairs:?}");
        let pair = pairs[0];
        assert_eq!(pair.flipped, sphere_first, "{pair:?}");
        let shape_a_body = if pair.flipped { pair.body_b } else { pair.body_a };
        assert_eq!(shape_a_body, ground);
        let lists = world.contacts_between(pair.body_a, pair.body_b);
        let manifold = &lists[0].2[0];
        assert!(
            manifold.normal.y > 0.99,
            "ground → sphere is up: {:?}",
            manifold.normal
        );
        let point = manifold.points()[0];
        let world_point = world.center_of_mass(shape_a_body) + point.anchor_a;
        assert!(
            world_point.y.abs() < 0.05,
            "on the ground's top face: {world_point:?}"
        );
    }
}

#[test]
fn a_separated_box_lists_no_pair() {
    let mut world = World::new(WorldDef::default());
    let _ = ground_and_box(&mut world, 3.0);
    world.step(DT);
    assert!(world.touching_pairs().is_empty());
}

#[test]
fn set_gravity_changes_the_fall_and_ignores_non_finite() {
    let mut world = World::new(WorldDef::default());
    let (_, cube) = ground_and_box(&mut world, 10.0);
    world.set_gravity(Vec3::new(0.0, 5.0, 0.0));
    world.set_gravity(Vec3::new(f32::NAN, 0.0, 0.0));
    assert_eq!(world.def().gravity, Vec3::new(0.0, 5.0, 0.0));
    world.step(DT);
    assert!(
        world.linear_velocity(cube).y > 0.0,
        "the box rises under +y gravity"
    );
}
