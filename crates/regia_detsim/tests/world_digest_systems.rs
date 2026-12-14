// SPDX-License-Identifier: MPL-2.0
//! The world digest hook (ADR-14330) fills one slot of a per-system hash vector and rides the
//! system ring like any other system word; with no writer registered the slot is left alone.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use regia_detsim::digest::{DigestHook, DigestIds, DigestSettings};
use regia_detsim::hash::{SystemHashes, SystemRing, Systems};
use regia_phys_core::{BodyDef, BodyType, Mode, Shape, ShapeDef, StateHash, Vec3, World, WorldDef};

const SYSTEMS: Systems<3> = Systems::new(["units", "physics", "economy"]);

fn world() -> World {
    let mut world = World::new(WorldDef {
        mode: Mode::Strict,
        ..WorldDef::default()
    });
    world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::ZERO,
            ShapeDef::new(Shape::half_space(Vec3::Y, 0.0)),
        ))
        .unwrap();
    for i in 0..6 {
        world
            .create_body(&BodyDef::new(
                BodyType::Dynamic,
                Vec3::new(i as f32 * 1.2, 1.0 + i as f32 * 0.5, 0.0),
                ShapeDef::new(Shape::cuboid(0.4, 0.4, 0.4)),
            ))
            .unwrap();
    }
    world
}

fn hook() -> DigestHook<World> {
    let mut hook = DigestHook::new(DigestSettings {
        ids: DigestIds::U32,
        ..DigestSettings::default()
    });
    hook.register(|index, world: &World, w| {
        if let Some(id) = world.body_at(index) {
            w.vec3(world.position(id));
            w.quat(world.rotation(id));
        }
    });
    hook
}

fn run(hook: &DigestHook<World>, ticks: u64) -> SystemRing<3> {
    let mut world = world();
    let mut ring = SystemRing::new();
    for tick in 0..ticks {
        world.step(1.0 / 60.0);
        let mut hashes = SystemHashes::<3>::default();
        SYSTEMS.set(&mut hashes, "units", tick);
        if let Some(word) = hook.digest_world(&world).unwrap() {
            SYSTEMS.set(&mut hashes, "physics", word);
        }
        ring.push(tick, hashes);
    }
    ring
}

#[test]
fn digest_fills_the_physics_slot_and_matches_across_runs() {
    let hook = hook();
    let a = run(&hook, 30);
    let b = run(&hook, 30);
    let (wa, wb) = (a.window(29, 30), b.window(29, 30));
    assert_eq!(wa.len(), 30);
    assert_eq!(wa, wb);
    for row in &wa {
        let physics = SYSTEMS.get(&row.hashes, "physics").unwrap();
        assert_ne!(physics, 0);
        assert_eq!(SYSTEMS.get(&row.hashes, "economy"), Some(0));
    }
    // The bodies fall, so the digest moves every tick.
    assert_ne!(
        SYSTEMS.get(&wa[0].hashes, "physics"),
        SYSTEMS.get(&wa[29].hashes, "physics")
    );
}

#[test]
fn a_moved_body_names_the_physics_slot() {
    let hook = hook();
    let mut left = world();
    let mut right = world();
    left.step(1.0 / 60.0);
    right.step(1.0 / 60.0);
    let id = right.body_at(3).unwrap();
    right.set_linear_velocity(id, Vec3::new(0.0, 0.0, 1.0));
    right.step(1.0 / 60.0);
    left.step(1.0 / 60.0);

    let fill = |w: &World| {
        let mut h = SystemHashes::<3>::default();
        SYSTEMS.set(&mut h, "physics", hook.digest_world(w).unwrap().unwrap());
        h
    };
    assert_eq!(SYSTEMS.first_diff(&fill(&left), &fill(&right)), Some("physics"));
}

#[test]
fn no_writer_leaves_the_slot_and_the_state_hash_alone() {
    let empty: DigestHook<World> = DigestHook::default();
    let w = world();
    let before = w.state_hash();
    assert_eq!(empty.digest_world(&w).unwrap(), None);
    let ring = run(&empty, 3);
    for row in ring.window(2, 3) {
        assert_eq!(SYSTEMS.get(&row.hashes, "physics"), Some(0));
    }
    assert_eq!(w.state_hash(), before);
}
