// SPDX-License-Identifier: MPL-2.0
//! Sleep and wake events: an island falling asleep reports each of its bodies once, in body-id
//! order; every wake path reports each body it actually moved out of a sleeping set; an awake body
//! reports nothing.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use regia_phys_core::event::{EventKind, TickEvents, shape_entity};
use regia_phys_core::joint::SphericalJointDef;
use regia_phys_core::linalg::Transform;
use regia_phys_core::{BodyDef, BodyId, BodyType, Quaternion, Shape, ShapeDef, Vec3, World, WorldDef};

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

fn cube(world: &mut World, p: Vec3) -> BodyId {
    world
        .create_body(&BodyDef::new(
            BodyType::Dynamic,
            p,
            ShapeDef::new(Shape::cuboid(0.5, 0.5, 0.5)),
        ))
        .unwrap()
}

/// A floor and a column of `n` unit cubes resting on it.
fn column(n: usize) -> (World, BodyId, Vec<BodyId>) {
    let mut world = World::new(WorldDef::default());
    let floor = floor(&mut world);
    let ids = (0..n)
        .map(|i| cube(&mut world, Vec3::new(0.0, 0.5 + i as f32, 0.0)))
        .collect();
    (world, floor, ids)
}

/// Step until every body sleeps; returns the step on which they fell asleep.
fn step_until_asleep(world: &mut World) -> usize {
    for step in 1..=600 {
        world.step(DT);
        world.validate().unwrap();
        if world.awake_body_count() == 0 {
            return step;
        }
    }
    panic!("the pile did not fall asleep within 10 s");
}

fn ids_of(events: &[regia_phys_core::BodySleepEvent]) -> Vec<BodyId> {
    events.iter().map(|e| e.body_id).collect()
}

/// A column that sleeps reports one sleep event per body, in body-id order, on the step it fell
/// asleep, matching the bodies whose move event has `fell_asleep`, and nothing on any other step.
#[test]
fn pile_sleeps_once() {
    let (mut world, _, ids) = column(4);
    let mut slept = Vec::new();
    let mut slept_step = None;
    for step in 1..=600 {
        world.step(DT);
        let events = world.sleep_events();
        assert!(events.woke.is_empty(), "nothing wakes an undisturbed pile");
        if !events.slept.is_empty() {
            assert!(slept_step.is_none(), "the pile sleeps once");
            slept_step = Some(step);
            slept = ids_of(events.slept);
            let fell: Vec<BodyId> = world
                .body_events()
                .moved
                .iter()
                .filter(|m| m.fell_asleep)
                .map(|m| m.body_id)
                .collect();
            let mut fell_sorted = fell.clone();
            fell_sorted.sort();
            assert_eq!(fell_sorted, slept, "fell_asleep marks the same bodies");
        }
    }
    assert!(slept_step.is_some(), "the pile fell asleep");
    assert_eq!(slept, ids, "every body once, in body-id order");
    assert_eq!(world.awake_body_count(), 0);
    assert_eq!(world.sleeping_body_count(), ids.len());

    // The ordered stream carries the same records as `Sleep` events, `a == b` the body's entity.
    let mut world = column(4).0;
    let mut sleeps = Vec::new();
    let mut stream = TickEvents::new();
    for tick in 0..600 {
        world.step(DT);
        stream.begin_tick(tick);
        stream.push_world_sleep(&world, shape_entity);
        stream.finish();
        assert_eq!(stream.of_kind(EventKind::Wake).count(), 0);
        for e in stream.of_kind(EventKind::Sleep) {
            assert_eq!(e.record.a, e.record.b);
            sleeps.push(e.record.a.index);
        }
    }
    assert_eq!(sleeps, ids.iter().map(|id| id.index() as u32).collect::<Vec<_>>());
}

/// A ball striking a sleeping column wakes the whole island on one step: every body once, sorted.
#[test]
fn hit_wakes_island() {
    let (mut world, _, ids) = column(3);
    step_until_asleep(&mut world);
    let mut ball = BodyDef::new(
        BodyType::Dynamic,
        Vec3::new(-3.0, 0.5, 0.0),
        ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.25)),
    );
    ball.linear_velocity = Vec3::new(8.0, 0.0, 0.0);
    let ball = world.create_body(&ball).unwrap();
    let mut woke = None;
    for _ in 0..120 {
        world.step(DT);
        let events = world.sleep_events();
        if !events.woke.is_empty() {
            assert!(woke.is_none(), "the island wakes once");
            woke = Some(ids_of(events.woke));
        }
    }
    assert_eq!(woke.expect("the hit woke the column"), ids);
    assert!(!ids.contains(&ball));
}

/// Run `wake` on a freshly slept column and return the bodies reported woken by the next step.
/// A wake between steps is delivered with the next step, not before.
fn woken_by(n: usize, wake: impl FnOnce(&mut World, BodyId, &[BodyId])) -> Vec<BodyId> {
    let (mut world, floor, ids) = column(n);
    step_until_asleep(&mut world);
    wake(&mut world, floor, &ids);
    assert!(world.sleep_events().woke.is_empty(), "staged until the next step");
    world.step(DT);
    let woke = ids_of(world.sleep_events().woke);
    // Nothing further: the bodies are awake now.
    world.step(DT);
    assert!(world.sleep_events().woke.is_empty());
    woke
}

/// Each public wake path reports the bodies it moved out of the sleeping set, and an awake body
/// reports nothing.
#[test]
fn wake_api_paths() {
    let all = column(3).2;
    assert_eq!(woken_by(3, |w, _, ids| w.wake_body(ids[1])), all, "wake_body");
    assert_eq!(
        woken_by(3, |w, _, ids| {
            let mut xf = w.transform(ids[2]);
            xf.p.x += 0.01;
            w.set_transform(ids[2], xf);
        }),
        all,
        "set_transform"
    );
    assert_eq!(
        woken_by(3, |w, _, ids| {
            w.set_body_transform(
                ids[2],
                Transform::new(Vec3::new(0.0, 2.6, 0.0), Quaternion::IDENTITY),
                true,
            );
        }),
        all,
        "set_body_transform with wake"
    );
    assert_eq!(
        woken_by(3, |w, _, ids| w
            .apply_linear_impulse(ids[0], Vec3::new(0.1, 0.0, 0.0))),
        all,
        "impulse"
    );
    assert_eq!(
        woken_by(3, |w, _, ids| {
            let p = w.position(ids[0]);
            w.apply_force(ids[0], Vec3::new(1.0, 0.0, 0.0), p, true);
        }),
        all,
        "force"
    );
    assert_eq!(
        woken_by(3, |w, _, ids| {
            let other = cube(w, Vec3::new(5.0, 0.5, 0.0));
            w.create_spherical_joint(ids[0], other, &SphericalJointDef::default())
                .unwrap();
        }),
        all,
        "joint"
    );
    // Removing the bottom body wakes the bodies it supported; the removed body reports nothing.
    assert_eq!(
        woken_by(3, |w, _, ids| {
            assert!(w.destroy_body(ids[0]));
        }),
        all[1..].to_vec(),
        "removal of a supporting body"
    );

    // An awake body reports nothing for any wake call.
    let (mut world, _, ids) = column(2);
    world.step(DT);
    assert!(world.is_awake(ids[0]));
    world.wake_body(ids[0]);
    world.apply_linear_impulse(ids[1], Vec3::new(0.1, 0.0, 0.0));
    world.step(DT);
    assert!(world.sleep_events().woke.is_empty());
    assert!(world.sleep_events().slept.is_empty());
}
