// SPDX-License-Identifier: MPL-2.0
//! Regression checks for event switches, body lifecycle and sleeping contacts.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use regia_phys_core::linalg::Transform;
use regia_phys_core::state::{restore, snapshot};
use regia_phys_core::{
    BodyDef, BodyId, BodyType, Mode, Quaternion, Shape, ShapeDef, StateHash, Vec3, World, WorldDef,
};

const DT: f32 = 1.0 / 60.0;

fn sphere(kind: BodyType, p: Vec3) -> BodyDef {
    BodyDef::new(kind, p, ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.5)))
}

#[test]
fn hit_switch_applies_to_existing_recycled_contact() {
    for mode in [Mode::Strict, Mode::Fast] {
        for initial in [false, true] {
            let mut world = World::new(WorldDef {
                gravity: Vec3::ZERO,
                enable_sleep: false,
                mode,
                ..WorldDef::default()
            });
            let a = world
                .create_body(&BodyDef::new(
                    BodyType::Static,
                    Vec3::ZERO,
                    ShapeDef::new(Shape::half_space(Vec3::Y, 0.0)),
                ))
                .unwrap();
            let mut def = sphere(BodyType::Dynamic, Vec3::new(0.0, 0.5, 0.0));
            def.shape.enable_hit_events = initial;
            let b = world.create_body(&def).unwrap();
            world.step(0.0);
            assert_eq!(world.touching_contact_count(), 1);
            world.set_hit_events_enabled(b, !initial);
            world.set_linear_velocity(b, Vec3::new(0.0, -3.0, 0.0));
            world.step(DT);
            world.validate().unwrap();
            assert_eq!(
                world.contact_events().hit.len(),
                usize::from(!initial),
                "mode={mode:?}, initial={initial}, a={a:?}"
            );
            if !initial {
                assert_eq!(world.contact_events().hit[0].approach_speed, 3.0);
            }
        }
    }
}

#[test]
fn teleport_static_support_wakes_sleepers_and_emits_contact_end() {
    for mode in [Mode::Strict, Mode::Fast] {
        let mut world = World::new(WorldDef {
            mode,
            ..WorldDef::default()
        });
        let floor = world
            .create_body(&BodyDef::new(
                BodyType::Static,
                Vec3::ZERO,
                ShapeDef::new(Shape::half_space(Vec3::Y, 0.0)),
            ))
            .unwrap();
        let mut def = sphere(BodyType::Dynamic, Vec3::new(0.0, 0.5, 0.0));
        def.shape.enable_contact_events = true;
        let b = world.create_body(&def).unwrap();
        for _ in 0..180 {
            world.step(DT);
        }
        assert!(!world.is_awake(b));
        assert_eq!(world.touching_contact_count(), 1);
        world.set_transform(
            floor,
            Transform::new(Vec3::new(0.0, -5.0, 0.0), Quaternion::IDENTITY),
        );
        assert!(world.is_awake(b), "teleported support must wake touching bodies");
        world.step(DT);
        world.validate().unwrap();
        assert_eq!(world.contact_events().end.len(), 1);
        assert_eq!(world.contact_events().end[0].body_id_b, b);
        assert!(world.linear_velocity(b).y < 0.0);
    }
}

#[test]
fn explicit_slot_gaps_and_sleeping_destruction_survive_restore() {
    let mut world = World::new(WorldDef {
        gravity: Vec3::ZERO,
        ..WorldDef::default()
    });
    let def = sphere(BodyType::Dynamic, Vec3::ZERO);
    let high = world.create_body_with_id(BodyId::from_index(8), &def).unwrap();
    let low = world
        .create_body_with_id(
            BodyId::from_index(2),
            &sphere(BodyType::Dynamic, Vec3::new(5.0, 0.0, 0.0)),
        )
        .unwrap();
    for _ in 0..120 {
        world.step(DT);
    }
    assert_eq!(world.sleeping_set_count(), 2);
    assert!(world.destroy_body(high));
    assert_eq!(world.sleeping_set_count(), 1);
    assert!(world.disable_body(low));
    assert_eq!(world.sleeping_set_count(), 0);
    world.validate().unwrap();
    let bytes = snapshot(&world, world.step_count()).unwrap();
    let (_, mut back): (u64, World) = restore(&bytes).unwrap();
    assert_eq!(world.state_hash(), back.state_hash());
    for x in 0..9 {
        let def = sphere(BodyType::Static, Vec3::new(x as f32 * 2.0, 0.0, 0.0));
        let a = world.create_body(&def).unwrap();
        let b = back.create_body(&def).unwrap();
        assert_eq!(a, b);
        assert_ne!(a, low);
        world.validate().unwrap();
        back.validate().unwrap();
        assert_eq!(world.state_hash(), back.state_hash());
    }
    assert_eq!(world.body_count(), 10);
}

#[test]
fn event_shape_identity_rejects_a_reused_slot_after_restore() {
    let mut world = World::new(WorldDef {
        gravity: Vec3::ZERO,
        ..WorldDef::default()
    });
    let mut sensor_def = sphere(BodyType::Static, Vec3::ZERO);
    sensor_def.shape = ShapeDef::sensor(Shape::sphere(Vec3::ZERO, 2.0));
    let sensor = world.create_body(&sensor_def).unwrap();
    let mut visitor_def = sphere(BodyType::Dynamic, Vec3::ZERO);
    visitor_def.shape.enable_sensor_events = true;
    let visitor = world.create_body(&visitor_def).unwrap();
    world.step(0.0);
    let old_shape = world.sensor_events().begin[0].visitor_shape_id;
    assert!(world.destroy_body(visitor));
    let replacement = world.create_body(&visitor_def).unwrap();
    assert_eq!(replacement, visitor, "BodyId addresses a reusable slot");
    assert_ne!(world.shape_id(visitor), Some(old_shape));
    assert!(!world.is_shape_alive(old_shape));
    assert!(world.is_shape_alive(world.shape_id(replacement).unwrap()));
    let bytes = snapshot(&world, world.step_count()).unwrap();
    let (_, mut back): (u64, World) = restore(&bytes).unwrap();
    for w in [&mut world, &mut back] {
        w.step(0.0);
        w.validate().unwrap();
        assert_eq!(w.sensor_events().end.len(), 1);
        assert_eq!(w.sensor_events().end[0].visitor_shape_id, old_shape);
        assert_eq!(w.sensor_events().begin.len(), 1);
        assert_eq!(w.sensor_events().begin[0].sensor_body_id, sensor);
        let new_shape = w.sensor_events().begin[0].visitor_shape_id;
        assert_ne!(new_shape, old_shape);
        assert!(!w.is_shape_alive(old_shape));
        assert!(w.is_shape_alive(new_shape));
        assert_eq!(w.shape_id(replacement), Some(new_shape));
    }
}

#[test]
fn solid_destroy_and_disable_preserve_pending_ends_across_restore() {
    for destroy in [false, true] {
        let mut world = World::new(WorldDef::default());
        let floor = world
            .create_body(&BodyDef::new(
                BodyType::Static,
                Vec3::ZERO,
                ShapeDef::new(Shape::half_space(Vec3::Y, 0.0)),
            ))
            .unwrap();
        let mut def = sphere(BodyType::Dynamic, Vec3::new(0.0, 0.5, 0.0));
        def.shape.enable_contact_events = true;
        let body = world.create_body(&def).unwrap();
        for _ in 0..180 {
            world.step(DT);
        }
        assert!(!world.is_awake(body));
        assert_eq!(world.touching_contact_count(), 1);
        let old_floor_shape = world.shape_id(floor).unwrap();
        let body_shape = world.shape_id(body).unwrap();
        if destroy {
            assert!(world.destroy_body(floor));
        } else {
            assert!(world.disable_body(floor));
        }
        assert!(world.is_awake(body));
        world.validate().unwrap();
        let bytes = snapshot(&world, world.step_count()).unwrap();
        let (_, mut back): (u64, World) = restore(&bytes).unwrap();
        for w in [&mut world, &mut back] {
            w.step(DT);
            w.validate().unwrap();
            assert_eq!(w.contact_events().end.len(), 1);
            assert_eq!(w.contact_events().end[0].shape_id_a, old_floor_shape);
            assert_eq!(w.contact_events().end[0].shape_id_b, body_shape);
            w.step(DT);
            assert!(w.contact_events().end.is_empty());
        }
        assert_eq!(world.state_hash(), back.state_hash());
    }
}

#[test]
fn hit_threshold_uses_strict_pre_solve_speed_and_confirmed_impulse() {
    for speed in [1.0, f32::from_bits(1.0_f32.to_bits() + 1)] {
        let mut world = World::new(WorldDef {
            gravity: Vec3::ZERO,
            enable_sleep: false,
            ..WorldDef::default()
        });
        assert_eq!(world.hit_event_threshold(), 1.0);
        let floor = world
            .create_body(&BodyDef::new(
                BodyType::Static,
                Vec3::ZERO,
                ShapeDef::new(Shape::half_space(Vec3::Y, 0.0)),
            ))
            .unwrap();
        let mut def = sphere(BodyType::Dynamic, Vec3::new(0.0, 0.5, 0.0));
        def.linear_velocity = Vec3::new(0.0, -speed, 0.0);
        def.shape.enable_hit_events = true;
        let body = world.create_body(&def).unwrap();
        world.step(DT);
        let manifold = world.manifold(floor, body).unwrap();
        assert!(manifold.points().iter().any(|p| p.total_normal_impulse > 0.0));
        assert_eq!(world.contact_events().hit.len(), usize::from(speed > 1.0));
        if speed > 1.0 {
            assert_eq!(
                world.contact_events().hit[0].approach_speed.to_bits(),
                speed.to_bits()
            );
        }
    }

    let mut world = World::new(WorldDef {
        gravity: Vec3::ZERO,
        enable_sleep: false,
        ..WorldDef::default()
    });
    let floor = world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::ZERO,
            ShapeDef::new(Shape::half_space(Vec3::Y, 0.0)),
        ))
        .unwrap();
    let mut def = sphere(BodyType::Dynamic, Vec3::new(0.0, 0.515, 0.0));
    def.linear_velocity = Vec3::new(0.0, -2.0, 0.0);
    def.shape.enable_hit_events = true;
    let body = world.create_body(&def).unwrap();
    world.step(0.0001);
    let manifold = world.manifold(floor, body).unwrap();
    assert!(
        !manifold.points().is_empty(),
        "a real speculative contact must exist"
    );
    for point in manifold.points() {
        assert_eq!(point.normal_velocity, -2.0);
        assert_eq!(point.total_normal_impulse, 0.0);
    }
    assert!(
        world.contact_events().hit.is_empty(),
        "an unconfirmed speculative approach is not a hit"
    );
}

#[test]
fn every_event_buffer_retains_its_allocation_after_warmup() {
    let mut world = World::new(WorldDef {
        gravity: Vec3::ZERO,
        enable_sleep: false,
        ..WorldDef::default()
    });
    world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::ZERO,
            ShapeDef::new(Shape::half_space(Vec3::Y, 0.0)),
        ))
        .unwrap();
    let mut def = sphere(BodyType::Dynamic, Vec3::new(0.0, 0.5, 0.0));
    def.shape.enable_contact_events = true;
    def.shape.enable_hit_events = true;
    let ball = world.create_body(&def).unwrap();
    let mut sensor_def = sphere(BodyType::Static, Vec3::new(10.0, 0.0, 0.0));
    sensor_def.shape = ShapeDef::sensor(Shape::sphere(Vec3::ZERO, 2.0));
    world.create_body(&sensor_def).unwrap();
    let mut visitor_def = sphere(BodyType::Kinematic, Vec3::new(10.0, 0.0, 0.0));
    visitor_def.shape.enable_sensor_events = true;
    let visitor = world.create_body(&visitor_def).unwrap();
    let mut begins = None;
    let mut ends = [None, None];

    for _ in 0..8 {
        world.set_transform(
            ball,
            Transform::new(Vec3::new(0.0, 0.5, 0.0), Quaternion::IDENTITY),
        );
        world.set_linear_velocity(ball, Vec3::new(0.0, -2.0, 0.0));
        world.set_transform(
            visitor,
            Transform::new(Vec3::new(10.0, 0.0, 0.0), Quaternion::IDENTITY),
        );
        world.step(DT);
        assert_eq!(world.sensor_events().begin.len(), 1);
        assert_eq!(world.contact_events().begin.len(), 1);
        assert_eq!(world.contact_events().hit.len(), 1);
        assert_eq!(world.body_events().moved.len(), 2);
        let pointers = (
            world.sensor_events().begin.as_ptr(),
            world.contact_events().begin.as_ptr(),
            world.contact_events().hit.as_ptr(),
            world.body_events().moved.as_ptr(),
        );
        if let Some(previous) = begins {
            assert_eq!(previous, pointers);
        }
        begins = Some(pointers);

        world.set_transform(
            ball,
            Transform::new(Vec3::new(0.0, 5.0, 0.0), Quaternion::IDENTITY),
        );
        world.set_linear_velocity(ball, Vec3::ZERO);
        world.set_transform(
            visitor,
            Transform::new(Vec3::new(20.0, 0.0, 0.0), Quaternion::IDENTITY),
        );
        world.step(DT);
        assert_eq!(world.sensor_events().end.len(), 1);
        assert_eq!(world.contact_events().end.len(), 1);
        let parity = (world.step_count() & 1) as usize;
        let pointers = (
            world.sensor_events().end.as_ptr(),
            world.contact_events().end.as_ptr(),
        );
        if let Some(previous) = ends[parity] {
            assert_eq!(previous, pointers);
        }
        ends[parity] = Some(pointers);
        // An extra zero-duration step alternates which end buffer the next cycle uses.
        world.step(0.0);
    }
    assert!(ends.iter().all(Option::is_some));
    world.validate().unwrap();
}

#[test]
fn exhausted_shape_generations_retire_the_slot_and_survive_restore() {
    let mut world = World::new(WorldDef::default());
    let def = sphere(BodyType::Static, Vec3::ZERO);
    let first = world.create_body(&def).unwrap();
    let first_shape = world.shape_id(first).unwrap();
    let mut current = first;
    for generation in first_shape.generation..=u16::MAX {
        assert_eq!(current.index(), first.index());
        assert_eq!(world.shape_id(current).unwrap().generation, generation);
        assert!(world.destroy_body(current));
        if generation != u16::MAX {
            current = world.create_body(&def).unwrap();
        }
    }
    let replacement = world.create_body(&def).unwrap();
    assert_ne!(
        replacement.index(),
        first.index(),
        "an exhausted generation must not wrap"
    );
    assert!(!world.is_shape_alive(first_shape));
    assert!(
        world.create_body_with_id(first, &def).is_err(),
        "explicit allocation must not resurrect a retired slot"
    );
    world.validate().unwrap();
    let bytes = snapshot(&world, world.step_count()).unwrap();
    let (_, mut back): (u64, World) = restore(&bytes).unwrap();
    assert_eq!(world.state_hash(), back.state_hash());
    assert!(back.create_body_with_id(first, &def).is_err());
    let a = world.create_body(&def).unwrap();
    let b = back.create_body(&def).unwrap();
    assert_eq!(a, b);
    assert_ne!(a.index(), first.index());
    assert_eq!(world.state_hash(), back.state_hash());
}
