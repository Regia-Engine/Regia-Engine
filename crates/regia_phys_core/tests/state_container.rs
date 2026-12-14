// SPDX-License-Identifier: MPL-2.0
//! Acceptance tests for the versioned state container, the hit history, the correction smoother and
//! the world digest hook working together on a real solver world (ADR-14330).

#![allow(clippy::unwrap_used, clippy::expect_used)]

use regia_phys_core::container::{Container, ContainerHeader, ContainerWriter, GameBuffer};
use regia_phys_core::digest::DigestHook;
use regia_phys_core::hash::Mix;
use regia_phys_core::history::{
    HitHistory, HitHistorySettings, HitPart, HitRay, HitSample, HitTime, HitVolume,
};
use regia_phys_core::linalg::Transform;
use regia_phys_core::narrow::{Capsule, Sphere};
use regia_phys_core::smoothing::{Correction, CorrectionSmoother, SmoothingSettings};
use regia_phys_core::state::{self, DetReadLimits};
use regia_phys_core::{
    BodyDef, BodyId, BodyType, Mode, Quaternion, Shape, ShapeDef, StateHash, Vec3, World, WorldDef,
};

const DT: f32 = 1.0 / 60.0;
const GAME_VERSION: u32 = 11;
const SCORE_TAG: [u8; 8] = *b"score\0\0\0";

struct Lcg(u64);

impl Lcg {
    fn next_u64(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.0
    }

    fn range(&mut self, lo: f32, hi: f32) -> f32 {
        let unit = ((self.next_u64() >> 40) as f32) / ((1u32 << 24) as f32);
        lo + (hi - lo) * unit
    }
}

/// 40 mixed dynamic bodies falling onto a plane, with a kinematic pusher, so contacts, islands
/// and sleep all have state worth saving.
fn scene() -> World {
    let mut world = World::new(WorldDef {
        mode: Mode::Strict,
        enable_sleep: true,
        substeps: 4,
        ..WorldDef::default()
    });
    world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::ZERO,
            ShapeDef::new(Shape::half_space(Vec3::Y, 0.0)),
        ))
        .unwrap();
    let mut rng = Lcg(0x0d08_0d08_0d08_0d08);
    for k in 0..40usize {
        let geom = match k % 3 {
            0 => Shape::Sphere(Sphere {
                center: Vec3::ZERO,
                radius: 0.4,
            }),
            1 => Shape::Capsule(Capsule {
                center1: Vec3::new(0.0, -0.2, 0.0),
                center2: Vec3::new(0.0, 0.2, 0.0),
                radius: 0.3,
            }),
            _ => Shape::cuboid(0.4, 0.4, 0.4),
        };
        let mut shape = ShapeDef::new(geom);
        shape.material.friction = 0.6;
        let p = Vec3::new(
            ((k % 5) as f32 - 2.0) * 1.1 + rng.range(-0.05, 0.05),
            0.6 + (k / 10) as f32 * 1.1,
            (((k / 5) % 2) as f32 - 0.5) * 1.1,
        );
        let mut def = BodyDef::new(BodyType::Dynamic, p, shape);
        def.rotation =
            Quaternion::new(Vec3::new(rng.range(-0.2, 0.2), rng.range(-0.2, 0.2), 0.0), 1.0).normalize();
        world.create_body(&def).unwrap();
    }
    let mut kin = BodyDef::new(
        BodyType::Kinematic,
        Vec3::new(-6.0, 0.5, 0.0),
        ShapeDef::new(Shape::cuboid(0.5, 0.5, 0.5)),
    );
    kin.linear_velocity = Vec3::new(0.6, 0.0, 0.0);
    world.create_body(&kin).unwrap();
    world
}

fn body(world: &World, index: u64) -> BodyId {
    world.body_at(index).unwrap()
}

/// The game's own state: a score and a raw float, written as untyped bytes.
fn write_score(buf: &mut GameBuffer, tick: u64) {
    buf.write(|w| {
        w.u64(tick * 3);
        w.f32(-0.0);
    })
    .unwrap();
}

/// Record every dynamic body as a sphere hit volume at its current pose.
fn record_hits(history: &mut HitHistory, world: &World, tick: u64) {
    let parts = [HitPart::new(HitVolume::Sphere { radius: 0.4 }, 1)];
    let samples: Vec<HitSample<'_>> = (1..41u64)
        .map(|i| HitSample {
            id: i,
            pose: world.transform(body(world, i)),
            parts: &parts,
        })
        .collect();
    history.record(tick, &samples).unwrap();
}

/// The game's combined state hash: the world, the game buffer and the history in one word.
fn game_hash(world: &World, score: &GameBuffer, history: &HitHistory) -> u64 {
    let mut mix = Mix::new(0x6761_6d65_6861_7368);
    world.hash_into(&mut mix);
    score.hash_into(&mut mix);
    history.hash_into(&mut mix);
    mix.finish()
}

fn save(out: &mut Vec<u8>, world: &World, score: &GameBuffer, history: &HitHistory) {
    let tick = world.step_count();
    let mut c = ContainerWriter::begin(
        out,
        ContainerHeader {
            game_version: GAME_VERSION,
            tick,
        },
    );
    c.state(world);
    c.game_buffer(score);
    c.state(history);
    c.finish().unwrap();
}

struct Restored {
    world: World,
    score: GameBuffer,
    history: HitHistory,
}

fn restore(bytes: &[u8]) -> Restored {
    let open = Container::open(bytes, DetReadLimits::DEFAULT).unwrap();
    open.expect_game_version(GAME_VERSION).unwrap();
    let world: World = open.require().unwrap();
    assert_eq!(open.header().tick, world.step_count());
    let mut score = GameBuffer::new(SCORE_TAG, 1);
    assert!(open.game_buffer_into(&mut score).unwrap());
    let history: HitHistory = open.require().unwrap();
    Restored {
        world,
        score,
        history,
    }
}

#[test]
fn round_trip_keeps_every_part_bit_identical() {
    let mut world = scene();
    let mut score = GameBuffer::new(SCORE_TAG, 1);
    let mut history = HitHistory::new(HitHistorySettings::default()).unwrap();
    for tick in 0..45u64 {
        world.step(DT);
        write_score(&mut score, tick);
        record_hits(&mut history, &world, tick);
    }
    let mut buf = Vec::new();
    save(&mut buf, &world, &score, &history);
    let back = restore(&buf);

    assert_eq!(back.world.state_hash(), world.state_hash());
    assert_eq!(
        state::to_bytes(&back.world).unwrap(),
        state::to_bytes(&world).unwrap()
    );
    assert_eq!(back.score, score);
    assert_eq!(back.history, history);
    assert_eq!(
        game_hash(&back.world, &back.score, &back.history),
        game_hash(&world, &score, &history)
    );

    // Saving the restored state gives the same container bytes.
    let mut again = Vec::new();
    save(&mut again, &back.world, &back.score, &back.history);
    assert_eq!(again, buf);

    // Every section is listed in write order.
    let open = Container::open(&buf, DetReadLimits::DEFAULT).unwrap();
    let tags: Vec<[u8; 8]> = open.sections().map(|s| s.tag).collect();
    assert_eq!(tags, vec![*b"phyworld", SCORE_TAG, *b"phyhits\0"]);
}

#[test]
fn fork_and_step_is_bit_identical() {
    let mut world = scene();
    let mut score = GameBuffer::new(SCORE_TAG, 1);
    let mut history = HitHistory::new(HitHistorySettings::default()).unwrap();
    for tick in 0..30u64 {
        world.step(DT);
        write_score(&mut score, tick);
        record_hits(&mut history, &world, tick);
    }
    let mut buf = Vec::new();
    save(&mut buf, &world, &score, &history);

    // The original carries on; a fork restored from the container must follow it bit for bit.
    let mut fork = restore(&buf);
    for tick in 30..150u64 {
        world.step(DT);
        write_score(&mut score, tick);
        record_hits(&mut history, &world, tick);

        fork.world.step(DT);
        write_score(&mut fork.score, tick);
        record_hits(&mut fork.history, &fork.world, tick);

        assert_eq!(fork.world.state_hash(), world.state_hash(), "tick {tick}");
        assert_eq!(
            game_hash(&fork.world, &fork.score, &fork.history),
            game_hash(&world, &score, &history),
            "tick {tick}"
        );
    }
    assert_eq!(
        state::to_bytes(&fork.world).unwrap(),
        state::to_bytes(&world).unwrap()
    );
    let (mut a, mut b) = (Vec::new(), Vec::new());
    save(&mut a, &world, &score, &history);
    save(&mut b, &fork.world, &fork.score, &fork.history);
    assert_eq!(a, b);
}

#[test]
fn rollback_through_the_container_replays_the_same_hashes() {
    let mut world = scene();
    let mut buf = Vec::new();
    let score = GameBuffer::new(SCORE_TAG, 1);
    let history = HitHistory::new(HitHistorySettings::default()).unwrap();
    let mut hashes = Vec::new();
    let mut saved_at = None;
    for tick in 0..90u64 {
        if tick == 40 {
            save(&mut buf, &world, &score, &history);
            saved_at = Some(hashes.len());
        }
        world.step(DT);
        hashes.push(world.state_hash());
    }
    let start = saved_at.unwrap();
    let mut back = restore(&buf);
    for (offset, expected) in hashes[start..].iter().enumerate() {
        back.world.step(DT);
        assert_eq!(back.world.state_hash(), *expected, "replayed step {offset}");
    }
}

/// One client run: predict 60 ticks, learn at tick 30 that an input landed at tick 20, roll back
/// through the container, re-simulate and carry on. Returns the state hash after every tick, and
/// (when smoothing) the smoother's corrections and the displayed and simulated positions of the
/// pushed body after every tick.
fn client_run(smooth: bool) -> (Vec<u64>, Vec<Correction>, Vec<(Vec3, Vec3)>) {
    let pushed = 7u64;
    let mut world = scene();
    let score = GameBuffer::new(SCORE_TAG, 1);
    let history = HitHistory::new(HitHistorySettings::default()).unwrap();
    let mut smoother = CorrectionSmoother::new(SmoothingSettings::default()).unwrap();
    let mut saves: Vec<Vec<u8>> = Vec::new();
    let mut hashes = Vec::new();
    let mut corrections = Vec::new();
    let mut shown = Vec::new();

    for tick in 0..60u64 {
        let mut buf = Vec::new();
        save(&mut buf, &world, &score, &history);
        saves.push(buf);
        if tick == 30 {
            let before: Vec<Transform> = (1..41u64).map(|i| world.transform(body(&world, i))).collect();
            let rolled = restore(&saves[20]);
            world = rolled.world;
            for t in 20..30u64 {
                if t == 20 {
                    let id = body(&world, pushed);
                    world.set_linear_velocity(id, Vec3::new(2.0, 1.0, 0.0));
                }
                world.step(DT);
            }
            if smooth {
                for (i, shown_pose) in (1..41u64).zip(before) {
                    let corrected = world.transform(body(&world, i));
                    corrections.push(smoother.correct(i, shown_pose, corrected));
                }
            }
        }
        world.step(DT);
        hashes.push(world.state_hash());
        if smooth {
            smoother.advance(DT);
            let id = body(&world, pushed);
            let sim = world.transform(id);
            shown.push((smoother.display(pushed, sim).p, sim.p));
        }
    }
    (hashes, corrections, shown)
}

#[test]
fn smoothing_never_changes_the_simulation() {
    let (plain, none, _) = client_run(false);
    let (smoothed, corrections, shown) = client_run(true);
    assert!(none.is_empty());
    assert_eq!(plain, smoothed, "the smoother is presentation only");
    assert_eq!(corrections.len(), 40);
    let pushed = corrections[6];
    assert_ne!(pushed, Correction::None, "the late input moved the pushed body");
    assert_eq!(shown.len(), 60);
    // Before the rollback nothing is smoothed.
    for (display, sim) in &shown[..30] {
        assert_eq!(display, sim);
    }
    if pushed == Correction::Smoothed {
        // Just after the correction the display still lags the simulation ...
        assert_ne!(shown[30].0, shown[30].1);
    }
    // ... and ten ticks (more than 150 ms) later it is back on the simulated pose.
    for (display, sim) in &shown[40..] {
        assert_eq!(display, sim);
    }
}

#[test]
fn hit_history_survives_the_container_and_answers_rewound_queries() {
    let mut world = scene();
    let score = GameBuffer::new(SCORE_TAG, 1);
    let mut history = HitHistory::new(HitHistorySettings {
        capacity_ticks: 32,
        ..HitHistorySettings::default()
    })
    .unwrap();
    for tick in 0..40u64 {
        world.step(DT);
        record_hits(&mut history, &world, tick);
    }
    assert_eq!(history.oldest(), Some(8));
    let mut buf = Vec::new();
    save(&mut buf, &world, &score, &history);
    let back = restore(&buf);

    for tick in 8..40u64 {
        for frac in [0.0f32, 0.5] {
            let Some(time) = HitTime::new(tick, frac) else {
                continue;
            };
            let Ok(window) = back.history.window_for(time) else {
                continue;
            };
            let (pose, _) = window.entity(5).unwrap();
            let ray =
                HitRay::new(pose.p + Vec3::new(0.0, 5.0, 0.0), Vec3::new(0.0, -1.0, 0.0), 10.0).unwrap();
            let hit = back.history.raycast(time, ray, |id| id == 5).unwrap().unwrap();
            assert_eq!(hit.id, 5);
            assert!(
                (hit.distance - 4.6).abs() < 1e-3,
                "tick {tick} frac {frac}: {}",
                hit.distance
            );
            assert_eq!(
                Some(hit),
                history.raycast(time, ray, |id| id == 5).unwrap(),
                "restored history answers like the original"
            );
        }
    }
}

#[test]
fn world_digest_is_separate_from_the_state_hash() {
    let mut world = scene();
    for _ in 0..20 {
        world.step(DT);
    }
    let hash = world.state_hash();
    let mut hook: DigestHook<World> = DigestHook::default();
    assert_eq!(hook.digest_world(&world).unwrap(), None);
    hook.register(|index, world: &World, w| {
        if let Some(id) = world.body_at(index) {
            w.transform(world.transform(id));
            w.vec3(world.linear_velocity(id));
        }
    });
    let digest = hook.digest_world(&world).unwrap().unwrap();
    assert_eq!(world.state_hash(), hash);

    // The same world restored from a container digests the same; one step later it differs.
    let mut buf = Vec::new();
    let score = GameBuffer::new(SCORE_TAG, 1);
    let history = HitHistory::new(HitHistorySettings::default()).unwrap();
    save(&mut buf, &world, &score, &history);
    let mut back = restore(&buf);
    assert_eq!(hook.digest_world(&back.world).unwrap(), Some(digest));
    back.world.step(DT);
    assert_ne!(hook.digest_world(&back.world).unwrap(), Some(digest));
}

#[test]
fn save_restore_step_matches_every_byte_in_both_modes() {
    for mode in [Mode::Strict, Mode::Fast] {
        let mut world = scene();
        world.set_mode(mode);
        let mut score = GameBuffer::new(SCORE_TAG, 1);
        let mut history = HitHistory::new(HitHistorySettings {
            capacity_ticks: 8,
            ..HitHistorySettings::default()
        })
        .unwrap();
        for tick in 0..32 {
            world.step(DT);
            write_score(&mut score, tick);
            record_hits(&mut history, &world, tick);
        }
        let mut original = Vec::new();
        save(&mut original, &world, &score, &history);
        let mut restored = restore(&original);
        restored.world.set_mode(mode);
        assert_eq!(restored.world.def().mode, mode);
        let mut replay = Vec::new();
        for tick in 32..96 {
            world.step(DT);
            restored.world.step(DT);
            write_score(&mut score, tick);
            write_score(&mut restored.score, tick);
            record_hits(&mut history, &world, tick);
            record_hits(&mut restored.history, &restored.world, tick);
            save(&mut original, &world, &score, &history);
            save(&mut replay, &restored.world, &restored.score, &restored.history);
            assert_eq!(replay, original, "{mode:?} tick {tick}");
        }
    }
}
