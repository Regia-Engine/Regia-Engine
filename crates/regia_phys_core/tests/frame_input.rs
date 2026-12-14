// SPDX-License-Identifier: MPL-2.0
//! [`World::step_frame`] (spec 15 § 1, ADR-14717): forces act on every hidden step of a frame,
//! impulses and teleports once, a zero-step frame keeps its one-shot intents, and an empty input
//! is a plain step. Ends with the Strict det-golden of a 20-body scene stepped through a frame-time
//! sequence under the fixed policy, and a Fast replay under even splitting.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::time::Duration;

use regia_phys_core::linalg::{Quaternion, Transform};
use regia_phys_core::narrow::Sphere;
use regia_phys_core::{
    BodyDef, BodyId, BodyType, FrameInput, Mode, Shape, ShapeDef, StateHash, Vec3, World, WorldDef,
};

const DT: f32 = 1.0 / 60.0;

fn sphere_def(p: Vec3, r: f32) -> BodyDef {
    BodyDef::new(
        BodyType::Dynamic,
        p,
        ShapeDef::new(Shape::Sphere(Sphere {
            center: Vec3::ZERO,
            radius: r,
        })),
    )
}

fn ground(world: &mut World) {
    let plane = Shape::half_space(Vec3::Y, 0.0);
    world
        .create_body(&BodyDef::new(BodyType::Static, Vec3::ZERO, ShapeDef::new(plane)))
        .unwrap();
}

/// A ground plane and one ball in the air.
fn one_ball(mode: Mode) -> (World, BodyId) {
    let mut world = World::new(WorldDef {
        mode,
        ..WorldDef::default()
    });
    ground(&mut world);
    let ball = world
        .create_body(&sphere_def(Vec3::new(0.0, 5.0, 0.0), 0.5))
        .unwrap();
    (world, ball)
}

fn bits(v: Vec3) -> [u32; 3] {
    [v.x.to_bits(), v.y.to_bits(), v.z.to_bits()]
}

#[test]
fn force_survives_hidden_steps() {
    let force = Vec3::new(30.0, 4.0, -7.0);
    let point = Vec3::new(0.2, 5.1, 0.0);
    let (mut frame_world, ball) = one_ball(Mode::Strict);
    let mut input = FrameInput::new();
    input.add_force(ball, force, point);
    input.add_torque(ball, Vec3::new(0.0, 1.5, 0.0));
    frame_world.step_frame(&mut input, &[DT, DT, DT]);

    let (mut single, ball2) = one_ball(Mode::Strict);
    for _ in 0..3 {
        single.apply_force(ball2, force, point, true);
        single.apply_torque(ball2, Vec3::new(0.0, 1.5, 0.0), true);
        single.step(DT);
    }
    assert_eq!(frame_world.state_hash(), single.state_hash());
    assert_eq!(
        bits(frame_world.linear_velocity(ball)),
        bits(single.linear_velocity(ball2))
    );
    // The force pushed on every step: more than one step of it.
    let (mut once, ball3) = one_ball(Mode::Strict);
    once.apply_force(ball3, force, point, true);
    for _ in 0..3 {
        once.step(DT);
    }
    assert!(frame_world.linear_velocity(ball).x > 2.5 * once.linear_velocity(ball3).x);
    assert!(input.is_empty(), "a stepping frame consumes its input");
}

#[test]
fn impulse_applies_once_per_frame() {
    let impulse = Vec3::new(2.0, 0.0, 1.0);
    let spin = Vec3::new(0.0, 0.3, 0.0);
    let (mut world, ball) = one_ball(Mode::Strict);
    let mut input = FrameInput::new();
    input.add_linear_impulse(ball, impulse);
    input.add_angular_impulse(ball, spin);
    world.step_frame(&mut input, &[DT, DT, DT]);

    let (mut reference, ball2) = one_ball(Mode::Strict);
    reference.apply_linear_impulse(ball2, impulse);
    reference.apply_angular_impulse(ball2, spin);
    for _ in 0..3 {
        reference.step(DT);
    }
    assert_eq!(world.state_hash(), reference.state_hash());
    // An impulse re-applied on every step would end three times as fast sideways.
    let (mut every_step, ball3) = one_ball(Mode::Strict);
    for _ in 0..3 {
        every_step.apply_linear_impulse(ball3, impulse);
        every_step.step(DT);
    }
    assert!(every_step.linear_velocity(ball3).x > 2.5 * world.linear_velocity(ball).x);
}

#[test]
fn teleport_applies_before_first_step() {
    let (mut world, ball) = one_ball(Mode::Strict);
    // Let the ball fall asleep-free for a moment, then teleport it within one 3-step frame.
    for _ in 0..10 {
        world.step(DT);
    }
    let target = Transform::new(Vec3::new(4.0, 9.0, -2.0), Quaternion::IDENTITY);
    let mut input = FrameInput::new();
    input.teleport(ball, target);
    world.step_frame(&mut input, &[DT, DT, DT]);

    let (mut reference, ball2) = one_ball(Mode::Strict);
    for _ in 0..10 {
        reference.step(DT);
    }
    reference.wake_body(ball2);
    reference.set_transform(ball2, target);
    for _ in 0..3 {
        reference.step(DT);
    }
    assert_eq!(world.state_hash(), reference.state_hash());
    // Three steps of fall from the target, not from the old pose, and only one teleport.
    let p = world.transform(ball).p;
    assert_eq!(p.x, 4.0);
    assert!(p.y < 9.0 && p.y > 8.5, "{p:?}");
}

#[test]
fn teleport_wakes_a_sleeping_body() {
    let (mut world, ball) = one_ball(Mode::Strict);
    for _ in 0..600 {
        world.step(DT);
    }
    assert!(!world.is_awake(ball), "the resting ball sleeps");
    let mut input = FrameInput::new();
    input.teleport(
        ball,
        Transform::new(Vec3::new(0.0, 3.0, 0.0), Quaternion::IDENTITY),
    );
    world.step_frame(&mut input, &[DT]);
    assert!(world.is_awake(ball));
    assert!(
        world.transform(ball).p.y < 3.0,
        "the woken ball falls from the target"
    );
}

#[test]
fn zero_step_frame_keeps_intents() {
    let impulse = Vec3::new(0.0, 0.0, 3.0);
    let target = Transform::new(Vec3::new(1.0, 6.0, 0.0), Quaternion::IDENTITY);
    let (mut world, ball) = one_ball(Mode::Fast);
    let before = world.state_hash();
    let mut input = FrameInput::new();
    input.add_linear_impulse(ball, impulse);
    input.teleport(ball, target);
    input.add_force(ball, Vec3::new(100.0, 0.0, 0.0), Vec3::new(0.0, 5.0, 0.0));
    world.step_frame(&mut input, &[]);
    assert_eq!(world.state_hash(), before, "a zero-step frame changes nothing");
    assert!(
        input.has_one_shots(),
        "the impulse and teleport wait for a stepping frame"
    );

    // The next stepping frame applies them once; the zero-step frame's force (no time) is gone.
    world.step_frame(&mut input, &[DT, DT]);
    let (mut reference, ball2) = one_ball(Mode::Fast);
    reference.wake_body(ball2);
    reference.set_transform(ball2, target);
    reference.apply_linear_impulse(ball2, impulse);
    reference.step(DT);
    reference.step(DT);
    assert_eq!(world.state_hash(), reference.state_hash());
    assert!(input.is_empty());
}

#[test]
fn empty_frame_input_is_a_plain_step() {
    let (mut frame_world, _) = one_ball(Mode::Strict);
    let (mut plain, _) = one_ball(Mode::Strict);
    let mut input = FrameInput::new();
    for _ in 0..120 {
        frame_world.step_frame(&mut input, &[DT]);
        plain.step(DT);
        assert_eq!(frame_world.state_hash(), plain.state_hash());
    }
    // Several steps in one frame equal the same steps one per frame.
    frame_world.step_frame(&mut input, &[DT, DT, DT]);
    for _ in 0..3 {
        plain.step(DT);
    }
    assert_eq!(frame_world.state_hash(), plain.state_hash());
}

/// The frame deltas of the golden, in integer nanoseconds: 16.6, 33.3, 0, 50 and 8.3 ms.
const DELTAS_NS: [u64; 5] = [16_600_000, 33_300_000, 0, 50_000_000, 8_300_000];
/// Repeats of [`DELTAS_NS`].
const ROUNDS: usize = 120;
/// The fixed step: 1/60 s in whole nanoseconds, as the app's fixed loop stores it.
const STEP_NS: u64 = 16_666_667;
/// Most steps per frame.
const MAX_SUBSTEPS: u64 = 5;

/// A step of `ns` nanoseconds in seconds, converted as the physics facade converts
/// `FixedTime::step`.
fn seconds(ns: u64) -> f32 {
    Duration::from_nanos(ns).as_secs_f32()
}

/// A 20-ball scene: four columns of five balls over a ground plane.
fn twenty_balls(mode: Mode) -> (World, Vec<BodyId>) {
    let mut world = World::new(WorldDef {
        mode,
        ..WorldDef::default()
    });
    ground(&mut world);
    let mut ids = Vec::new();
    for column in 0..4 {
        for level in 0..5 {
            let p = Vec3::new(
                column as f32 * 1.1 - 1.65,
                0.5 + level as f32 * 1.05,
                0.05 * level as f32,
            );
            ids.push(world.create_body(&sphere_def(p, 0.5)).unwrap());
        }
    }
    (world, ids)
}

/// One frame's intents: a force on every ball, an impulse on one ball every frame, and a single
/// teleport on frame 200.
fn frame_intents(input: &mut FrameInput, ids: &[BodyId], frame: usize) {
    for (i, &id) in ids.iter().enumerate() {
        let phase = ((frame + i) % 7) as f32 - 3.0;
        input.add_force(id, Vec3::new(phase * 1.5, 2.0, -phase), Vec3::new(0.0, 0.0, 0.0));
    }
    let kicked = ids[frame % ids.len()];
    input.add_linear_impulse(kicked, Vec3::new(0.4, 1.2, -0.3));
    if frame == 200 {
        input.teleport(
            ids[7],
            Transform::new(Vec3::new(0.0, 8.0, 3.0), Quaternion::IDENTITY),
        );
    }
}

/// Steps the 20-ball scene through `ROUNDS` repeats of [`DELTAS_NS`], splitting each frame with
/// `split`, and folds the world hash after every frame.
fn run_sequence(mode: Mode, mut split: impl FnMut(u64, &mut Vec<f32>)) -> u64 {
    let (mut world, ids) = twenty_balls(mode);
    let mut input = FrameInput::new();
    let mut steps = Vec::with_capacity(MAX_SUBSTEPS as usize);
    let mut fold = 0xcbf2_9ce4_8422_2325u64;
    let mut frame = 0;
    for _ in 0..ROUNDS {
        for delta in DELTAS_NS {
            steps.clear();
            split(delta, &mut steps);
            frame_intents(&mut input, &ids, frame);
            world.step_frame(&mut input, &steps);
            fold = (fold ^ world.state_hash()).wrapping_mul(0x0000_0100_0000_01b3);
            frame += 1;
        }
    }
    fold
}

/// ADR-15063. The previous pin named the old inertia association and the inflated
/// no-hit continuous-collision box. Every target must print the same value.
const LOCKED_FIXED_STRICT: u64 = 0xbe94_fc84_02f7_37ea;

#[test]
fn strict_fixed_policy_frame_sequence_is_locked() {
    // The fixed policy's accumulator, as `FixedTime` runs it: whole 1/60 s steps, the rest banked,
    // at most five per frame.
    let mut bank = 0u64;
    let hash = run_sequence(Mode::Strict, |delta, steps| {
        bank += delta;
        while bank >= STEP_NS && (steps.len() as u64) < MAX_SUBSTEPS {
            bank -= STEP_NS;
            steps.push(seconds(STEP_NS));
        }
        if steps.len() as u64 == MAX_SUBSTEPS && bank >= STEP_NS {
            bank = 0;
        }
    });
    println!("strict fixed frame-sequence hash: {hash:#018x}");
    assert_eq!(hash, LOCKED_FIXED_STRICT, "got {hash:#018x}");
}

#[test]
fn fast_even_split_frame_sequence_replays() {
    // The even-split policy: ceil(delta / 20 ms) steps of whole nanoseconds, the remainder one
    // nanosecond each on the last steps.
    let split = |delta: u64, steps: &mut Vec<f32>| {
        if delta == 0 {
            return;
        }
        let n = delta.div_ceil(20_000_000).min(MAX_SUBSTEPS);
        let base = delta / n;
        let remainder = delta % n;
        for i in 0..n {
            let extra = u64::from(i >= n - remainder);
            steps.push(seconds(base + extra));
        }
    };
    let first = run_sequence(Mode::Fast, split);
    let second = run_sequence(Mode::Fast, split);
    assert_eq!(first, second);
}
