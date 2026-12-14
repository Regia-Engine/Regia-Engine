// SPDX-License-Identifier: MPL-2.0
//! `BodyDef::start_asleep`: a body created asleep sits in a sleeping set with zero velocity and no
//! event; start-asleep bodies that touch join one sleeping island without waking; a hit wakes the
//! joined island; only a dynamic body with sleep enabled may start asleep.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use regia_phys_core::{BodyDef, BodyError, BodyId, BodyType, Shape, ShapeDef, Vec3, World, WorldDef};

const DT: f32 = 1.0 / 60.0;

fn floor(world: &mut World) -> BodyId {
    world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::new(0.0, -0.5, 0.0),
            ShapeDef::new(Shape::cuboid(20.0, 0.5, 20.0)),
        ))
        .unwrap()
}

fn asleep_cube(p: Vec3) -> BodyDef {
    let mut def = BodyDef::new(BodyType::Dynamic, p, ShapeDef::new(Shape::cuboid(0.5, 0.5, 0.5)));
    def.start_asleep = true;
    def
}

/// A start-asleep body in mid-air stays put: no gravity, no events, one sleeping set.
#[test]
fn starts_asleep_no_event() {
    let mut world = World::new(WorldDef::default());
    let mut def = asleep_cube(Vec3::new(0.0, 5.0, 0.0));
    def.linear_velocity = Vec3::new(1.0, 2.0, 3.0);
    let id = world.create_body(&def).unwrap();
    assert!(!world.is_awake(id));
    assert_eq!(
        world.linear_velocity(id),
        Vec3::ZERO,
        "created with zero velocity"
    );
    assert_eq!(world.sleeping_set_count(), 1);
    assert_eq!(world.sleeping_body_count(), 1);
    let p0 = world.position(id);
    for _ in 0..120 {
        world.step(DT);
        world.validate().unwrap();
        let events = world.sleep_events();
        assert!(events.slept.is_empty() && events.woke.is_empty());
    }
    assert!(!world.is_awake(id));
    assert_eq!(world.position(id), p0);
}

/// Twenty start-asleep cubes stacked in a 4-by-5 block on a floor stay asleep and unmoved for
/// 600 steps, report no event, and join one sleeping island at the first contact update.
#[test]
fn start_asleep_pile_stays_asleep() {
    let mut world = World::new(WorldDef::default());
    floor(&mut world);
    let mut ids = Vec::new();
    for layer in 0..5 {
        for k in 0..4 {
            let p = Vec3::new(k as f32 * 1.0, 0.5 + layer as f32, 0.0);
            ids.push(world.create_body(&asleep_cube(p)).unwrap());
        }
    }
    assert_eq!(
        world.sleeping_set_count(),
        20,
        "one set per body until the first step"
    );
    let rest: Vec<Vec3> = ids.iter().map(|&id| world.position(id)).collect();
    for step in 0..600 {
        world.step(DT);
        world.validate().unwrap();
        if step == 0 {
            assert_eq!(
                world.sleeping_set_count(),
                1,
                "touching start-asleep bodies join one set"
            );
        }
        let events = world.sleep_events();
        assert!(events.slept.is_empty() && events.woke.is_empty());
        assert_eq!(world.awake_body_count(), 0);
    }
    for (k, &id) in ids.iter().enumerate() {
        assert_eq!(world.position(id), rest[k], "body {k} moved while asleep");
    }
    assert_eq!(world.sleeping_body_count(), 20);
}

/// A ball striking one cube of a start-asleep pile wakes the whole joined island on one step.
#[test]
fn start_asleep_wakes_on_hit() {
    let mut world = World::new(WorldDef::default());
    floor(&mut world);
    let ids: Vec<BodyId> = (0..5)
        .map(|i| {
            world
                .create_body(&asleep_cube(Vec3::new(0.0, 0.5 + i as f32, 0.0)))
                .unwrap()
        })
        .collect();
    world.step(DT);
    assert_eq!(world.sleeping_set_count(), 1);
    let mut ball = BodyDef::new(
        BodyType::Dynamic,
        Vec3::new(-3.0, 4.5, 0.0),
        ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.25)),
    );
    ball.linear_velocity = Vec3::new(10.0, 0.0, 0.0);
    ball.gravity_scale = 0.0;
    world.create_body(&ball).unwrap();
    let mut woke = None;
    for _ in 0..120 {
        world.step(DT);
        world.validate().unwrap();
        let events = world.sleep_events();
        if !events.woke.is_empty() {
            assert!(woke.is_none(), "the island wakes once");
            woke = Some(events.woke.iter().map(|e| e.body_id).collect::<Vec<_>>());
        }
    }
    assert_eq!(woke.expect("the hit woke the pile"), ids);
}

/// Static, kinematic and sleep-disabled bodies cannot start asleep; nothing is created.
#[test]
fn start_asleep_rejected_for_static_and_kinematic() {
    let mut world = World::new(WorldDef::default());
    for body_type in [BodyType::Static, BodyType::Kinematic] {
        let mut def = asleep_cube(Vec3::ZERO);
        def.body_type = body_type;
        assert_eq!(
            world.create_body(&def).unwrap_err(),
            BodyError::StartAsleepNotAllowed
        );
    }
    let mut def = asleep_cube(Vec3::ZERO);
    def.enable_sleep = false;
    assert_eq!(
        world.create_body(&def).unwrap_err(),
        BodyError::StartAsleepNotAllowed
    );
    assert_eq!(world.body_count(), 0);
    assert_eq!(world.sleeping_set_count(), 0);
}

/// A start-asleep body woken before its first step (an explicit wake, or a scale change that wakes
/// it) is an ordinary awake body: a snapshot taken then restores, and the restored world steps in
/// lockstep with the original.
#[test]
fn start_asleep_woken_before_first_step_round_trips() {
    use regia_phys_core::StateHash;
    use regia_phys_core::state::{restore, snapshot};
    for via_scale in [false, true] {
        let mut world = World::new(WorldDef::default());
        floor(&mut world);
        let id = world.create_body(&asleep_cube(Vec3::new(0.0, 2.0, 0.0))).unwrap();
        let other = world.create_body(&asleep_cube(Vec3::new(3.0, 0.5, 0.0))).unwrap();
        if via_scale {
            world.set_body_scale(id, Vec3::new(0.5, 0.5, 0.5)).unwrap();
        } else {
            world.wake_body(id);
        }
        assert!(world.is_awake(id) && !world.is_awake(other));
        let bytes = snapshot(&world, world.step_count()).unwrap();
        let (_, mut back): (u64, World) =
            restore(&bytes).unwrap_or_else(|e| panic!("restore failed (via_scale {via_scale}): {e:?}"));
        back.validate().unwrap();
        assert_eq!(back.state_hash(), world.state_hash());
        for step in 0..120 {
            world.step(DT);
            back.step(DT);
            assert_eq!(back.state_hash(), world.state_hash(), "diverged at step {step}");
        }
        assert!(
            !world.is_awake(other),
            "the untouched start-asleep body stays asleep"
        );
    }
}
