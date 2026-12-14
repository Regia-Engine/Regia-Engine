// SPDX-License-Identifier: MPL-2.0
//! The character family's capsule step on the swept collide-and-slide mover (ADR-14777).
//!
//! - Stairs up and down, the slope limit (a steep ramp slides the character down and cannot be
//!   climbed), a ledge drop, and stick-to-floor down a ramp (with a step-down-off control that
//!   leaves the ground).
//! - Moving platforms: carried at the platform's velocity, the weight reported as a load at the
//!   contact point, and the platform's velocity kept on a jump off it.
//! - Air control (share and hook), the jetpack in air and in a vacuum (refuse and rocket).
//! - Multi-level floors through a [`FloorQuery`] with no mover geometry.
//! - State and parameter snapshots, and a hook that cannot be restored.
//! - `capsule_course_golden`: a scripted course hash, the same on two runs, locked.
//! - `scan_world_matches_tree_world`: the allocation-free scan world gives the tree world's
//!   contacts and casts bit for bit.

#[path = "support/rng.rs"]
mod rng;

use regia_phys_core::character::{
    AirArgs, AirHook, AirRule, AirlessThrust, CapsuleParams, CapsuleState, CapsuleStep, CharacterInput,
    CharacterStep, CharacterWorld, GroundState, Jetpack, StepRule,
};
use regia_phys_core::float::det_max;
use regia_phys_core::hash::{Mix, StateHash};
use regia_phys_core::linalg::Vec3;
use regia_phys_core::motion::MoverWorld;
use regia_phys_core::motion::mover_world::{ConvexPiece, ConvexSet, MoverBody, MoverContact, MoverRole};
use regia_phys_core::query::floor::{FloorHitId, FloorKind, FloorQuery, FloorRule, FloorSample};
use regia_phys_core::query::world::QueryShape;
use regia_phys_core::state::{restore, snapshot};
use rng::Rng;

const DT: f32 = 1.0 / 60.0;
const TAG: u64 = u64::from_le_bytes(*b"RGD5CHAR");

// Locked on aarch64 macOS; the same bits are expected on every target.
const LOCKED_COURSE: u64 = 0x5d41_262b_1ef3_aa21;

fn cuboid(set: &mut ConvexSet, id: u64, center: Vec3, half: Vec3) {
    set.add(ConvexPiece::cuboid(center, half, MoverBody::fixed(id)))
        .expect("cuboid");
}

/// A wedge rising along +x from `x0` to `x1` by `h`, `z` in `[z0, z1]`, base at `y = 0`.
fn ramp(set: &mut ConvexSet, id: u64, x0: f32, x1: f32, z0: f32, z1: f32, h: f32) {
    let points = vec![
        Vec3::new(x0, 0.0, z0),
        Vec3::new(x1, 0.0, z0),
        Vec3::new(x1, h, z0),
        Vec3::new(x0, 0.0, z1),
        Vec3::new(x1, 0.0, z1),
        Vec3::new(x1, h, z1),
    ];
    set.add(ConvexPiece {
        points,
        radius: 0.0,
        body: MoverBody::fixed(id),
    })
    .expect("ramp");
}

/// Ground with its top at `y = 0`.
fn ground(set: &mut ConvexSet) {
    cuboid(set, 1, Vec3::new(0.0, -0.5, 0.0), Vec3::new(60.0, 0.5, 60.0));
}

/// Three 0.2 m steps up along +x from `x = 2`, 0.6 m treads, a 3 m landing at 0.6 m, and two
/// steps down (0.4 m, 0.2 m) to the ground at `x = 8`.
fn stairs(set: &mut ConvexSet) {
    let mut id = 10;
    for i in 0..3 {
        let x = 2.0 + 0.6 * i as f32;
        let top = 0.2 * (i + 1) as f32;
        cuboid(
            set,
            id,
            Vec3::new(x + 0.3, top * 0.5, 0.0),
            Vec3::new(0.3, top * 0.5, 2.0),
        );
        id += 1;
    }
    cuboid(set, id, Vec3::new(3.8 + 1.5, 0.3, 0.0), Vec3::new(1.5, 0.3, 2.0));
    id += 1;
    for i in 0..2 {
        let x = 6.8 + 0.6 * i as f32;
        let top = 0.6 - 0.2 * (i + 1) as f32;
        cuboid(
            set,
            id,
            Vec3::new(x + 0.3, top * 0.5, 0.0),
            Vec3::new(0.3, top * 0.5, 2.0),
        );
        id += 1;
    }
}

fn rest_y(params: &CapsuleParams, floor: f32) -> f32 {
    floor + params.foot_offset() + params.slide.skin
}

fn walk(wish: Vec3) -> CharacterInput {
    CharacterInput {
        wish,
        ..CharacterInput::default()
    }
}

fn run(
    step: &mut CapsuleStep,
    params: &CapsuleParams,
    world: &CharacterWorld<'_>,
    state: &mut CapsuleState,
    input: &CharacterInput,
    ticks: u32,
) -> Vec<regia_phys_core::character::CapsuleReport> {
    (0..ticks)
        .map(|_| step.step(params, world, state, input, DT))
        .collect()
}

#[test]
fn walks_on_flat_ground_at_the_wished_speed() {
    let mut set = ConvexSet::new();
    ground(&mut set);
    let world = set.mover_world();
    let cw = CharacterWorld::mover(&world);
    let params = CapsuleParams::REGIA;
    let mut s = CapsuleState::at(Vec3::new(0.0, rest_y(&params, 0.0), 0.0));
    let mut step = CapsuleStep::new();
    let reports = run(
        &mut step,
        &params,
        &cw,
        &mut s,
        &walk(Vec3::new(4.0, 0.0, 0.0)),
        120,
    );
    assert!(reports.iter().all(|r| r.was_walking), "never left the ground");
    assert_eq!(s.ground, GroundState::Walkable);
    assert!(
        (s.velocity.x - 4.0).abs() < 1e-4,
        "reached the wished speed: {:?}",
        s.velocity
    );
    assert!(
        (s.position.y - rest_y(&params, 0.0)).abs() < 0.02,
        "height held: {}",
        s.position.y
    );
    assert!(s.position.x > 6.0, "walked: {}", s.position.x);
}

#[test]
fn climbs_stairs_up_and_walks_down_them() {
    let mut set = ConvexSet::new();
    ground(&mut set);
    stairs(&mut set);
    let world = set.mover_world();
    let cw = CharacterWorld::mover(&world);
    let params = CapsuleParams::REGIA;
    let mut s = CapsuleState::at(Vec3::new(0.0, rest_y(&params, 0.0), 0.0));
    let mut step = CapsuleStep::new();
    let input = walk(Vec3::new(3.0, 0.0, 0.0));
    let mut steps_up = 0;
    let mut highest = s.position.y;
    let mut air_ticks = 0;
    for _ in 0..240 {
        let r = step.step(&params, &cw, &mut s, &input, DT);
        if r.stepped_up > 0.0 {
            steps_up += 1;
            assert!(
                r.stepped_up <= params.step_up + 1e-5,
                "rise within step_up: {}",
                r.stepped_up
            );
        }
        if s.ground == GroundState::Air {
            air_ticks += 1;
        }
        highest = det_max(highest, s.position.y);
    }
    assert!(steps_up >= 3, "took each step up: {steps_up}");
    assert!(
        (highest - rest_y(&params, 0.6)).abs() < 0.05,
        "reached the landing: {highest}"
    );
    assert!(s.position.x > 10.0, "crossed the stairs: {}", s.position.x);
    assert!(
        (s.position.y - rest_y(&params, 0.0)).abs() < 0.02,
        "back on the ground: {}",
        s.position.y
    );
    assert_eq!(s.ground, GroundState::Walkable);
    assert!(
        air_ticks <= 2,
        "stayed on the steps going down: {air_ticks} ticks in the air"
    );
}

/// A slow walk moves only a little past the riser in a tick and lands on the step's edge, too
/// steep to stand on; the step-up retry carries it onto the tread. With the retry off it stalls.
#[test]
fn slow_walk_climbs_stairs_through_the_retry() {
    let mut set = ConvexSet::new();
    ground(&mut set);
    stairs(&mut set);
    let world = set.mover_world();
    let cw = CharacterWorld::mover(&world);
    let climb = |params: &CapsuleParams| {
        let mut s = CapsuleState::at(Vec3::new(0.0, rest_y(params, 0.0), 0.0));
        let mut step = CapsuleStep::new();
        let input = walk(Vec3::new(1.0, 0.0, 0.0));
        let mut highest = s.position.y;
        for _ in 0..330 {
            step.step(params, &cw, &mut s, &input, DT);
            highest = det_max(highest, s.position.y);
        }
        (highest, s)
    };
    let params = CapsuleParams::REGIA;
    let (highest, s) = climb(&params);
    assert!(
        (highest - rest_y(&params, 0.6)).abs() < 0.05,
        "reached the landing at 1 m/s: {highest}"
    );
    assert!(s.position.x > 3.8, "walked onto the landing: {}", s.position.x);
    assert_eq!(s.ground, GroundState::Walkable);

    let off = CapsuleParams {
        step_forward_retry: 0.0,
        ..CapsuleParams::REGIA
    };
    let (highest_off, _) = climb(&off);
    assert!(
        highest_off < rest_y(&off, 0.2),
        "without the retry the first step stalls: {highest_off}"
    );
}

#[test]
fn stairs_block_with_the_step_rule_off() {
    let mut set = ConvexSet::new();
    ground(&mut set);
    stairs(&mut set);
    let world = set.mover_world();
    let cw = CharacterWorld::mover(&world);
    let params = CapsuleParams {
        step_rule: StepRule::Off,
        ..CapsuleParams::REGIA
    };
    let mut s = CapsuleState::at(Vec3::new(0.0, rest_y(&params, 0.0), 0.0));
    let mut step = CapsuleStep::new();
    run(
        &mut step,
        &params,
        &cw,
        &mut s,
        &walk(Vec3::new(3.0, 0.0, 0.0)),
        120,
    );
    assert!(s.position.x < 2.0, "the first step blocks: {}", s.position.x);
    assert!(s.position.y < rest_y(&params, 0.0) + 0.05);
}

#[test]
fn steep_slope_slides_down_and_cannot_be_climbed() {
    let mut set = ConvexSet::new();
    ground(&mut set);
    // About 61 degrees (4 m over 2.2 m, normal y 0.48), steeper than the 0.6 walkable limit.
    ramp(&mut set, 2, 2.0, 4.2, -3.0, 3.0, 4.0);
    let world = set.mover_world();
    let cw = CharacterWorld::mover(&world);
    let params = CapsuleParams {
        walkable_normal_y: 0.6,
        ..CapsuleParams::REGIA
    };
    let mut s = CapsuleState::at(Vec3::new(0.0, rest_y(&params, 0.0), 0.0));
    let mut step = CapsuleStep::new();
    let mut highest = s.position.y;
    for _ in 0..240 {
        step.step(&params, &cw, &mut s, &walk(Vec3::new(5.0, 0.0, 0.0)), DT);
        highest = det_max(highest, s.position.y);
    }
    assert!(
        highest < rest_y(&params, 0.0) + 1.0,
        "did not climb the steep ramp: {highest}"
    );
    assert!(
        s.position.x < 2.0,
        "held at the foot of the ramp: {:?}",
        s.position
    );
    // Dropped onto the ramp face, the character slides off it.
    let mut s = CapsuleState::at(Vec3::new(3.6, 4.5, 0.0));
    let mut was_steep = false;
    for _ in 0..240 {
        step.step(&params, &cw, &mut s, &CharacterInput::default(), DT);
        was_steep |= s.ground == GroundState::Steep;
    }
    assert!(was_steep, "stood on the face as steep ground");
    assert!(s.position.x < 2.0, "slid off the face: {:?}", s.position);
    assert_eq!(s.ground, GroundState::Walkable);
}

#[test]
fn walkable_ramp_is_climbed_without_steps() {
    let mut set = ConvexSet::new();
    ground(&mut set);
    // 20 degrees: 1.46 m over 4 m, then a deck.
    ramp(&mut set, 2, 2.0, 6.0, -3.0, 3.0, 1.456);
    cuboid(
        &mut set,
        3,
        Vec3::new(8.0, 0.728, 0.0),
        Vec3::new(2.0, 0.728, 3.0),
    );
    let world = set.mover_world();
    let cw = CharacterWorld::mover(&world);
    let params = CapsuleParams::REGIA;
    let mut s = CapsuleState::at(Vec3::new(0.0, rest_y(&params, 0.0), 0.0));
    let mut step = CapsuleStep::new();
    let reports = run(
        &mut step,
        &params,
        &cw,
        &mut s,
        &walk(Vec3::new(3.0, 0.0, 0.0)),
        180,
    );
    assert!(s.position.x > 7.0, "walked up: {:?}", s.position);
    assert!(
        (s.position.y - rest_y(&params, 1.456)).abs() < 0.05,
        "on the deck: {}",
        s.position.y
    );
    let off = reports.iter().filter(|r| r.left_ground).count();
    assert_eq!(off, 0, "never left the ground on the ramp");
}

#[test]
fn walks_off_a_ledge_and_lands() {
    let mut set = ConvexSet::new();
    ground(&mut set);
    cuboid(&mut set, 2, Vec3::new(-5.0, 1.0, 0.0), Vec3::new(5.0, 1.0, 5.0));
    let world = set.mover_world();
    let cw = CharacterWorld::mover(&world);
    let params = CapsuleParams::REGIA;
    let mut s = CapsuleState::at(Vec3::new(-1.0, rest_y(&params, 2.0), 0.0));
    let mut step = CapsuleStep::new();
    let reports = run(
        &mut step,
        &params,
        &cw,
        &mut s,
        &walk(Vec3::new(3.0, 0.0, 0.0)),
        120,
    );
    let left = reports
        .iter()
        .position(|r| r.left_ground)
        .expect("walked off the ledge");
    let landed = reports.iter().position(|r| r.landed).expect("landed below");
    assert!(landed > left);
    assert!(
        reports[landed].landing_speed > 3.0,
        "fell 2 m: {}",
        reports[landed].landing_speed
    );
    assert!(
        (s.position.y - rest_y(&params, 0.0)).abs() < 0.02,
        "on the ground: {}",
        s.position.y
    );
    assert_eq!(s.ground, GroundState::Walkable);
}

#[test]
fn sticks_to_the_floor_down_a_ramp() {
    let mut set = ConvexSet::new();
    ground(&mut set);
    cuboid(
        &mut set,
        2,
        Vec3::new(-5.0, 0.728, 0.0),
        Vec3::new(5.0, 0.728, 3.0),
    );
    // 20 degrees down along +x from the deck edge: the wedge's high side is at x = 0.
    let points = vec![
        Vec3::new(0.0, 0.0, -3.0),
        Vec3::new(4.0, 0.0, -3.0),
        Vec3::new(0.0, 1.456, -3.0),
        Vec3::new(0.0, 0.0, 3.0),
        Vec3::new(4.0, 0.0, 3.0),
        Vec3::new(0.0, 1.456, 3.0),
    ];
    set.add(ConvexPiece {
        points,
        radius: 0.0,
        body: MoverBody::fixed(3),
    })
    .expect("ramp");
    let world = set.mover_world();
    let cw = CharacterWorld::mover(&world);
    let run_down = |params: &CapsuleParams| {
        let mut s = CapsuleState::at(Vec3::new(-2.0, rest_y(params, 1.456), 0.0));
        let mut step = CapsuleStep::new();
        let mut air = 0;
        for _ in 0..90 {
            step.step(params, &cw, &mut s, &walk(Vec3::new(6.0, 0.0, 0.0)), DT);
            if s.ground == GroundState::Air {
                air += 1;
            }
        }
        (air, s)
    };
    let (air, s) = run_down(&CapsuleParams::REGIA);
    assert_eq!(air, 0, "never left the ramp");
    assert!(s.position.x > 5.0 && (s.position.y - rest_y(&CapsuleParams::REGIA, 0.0)).abs() < 0.02);
    // Control: with no step down the same run leaves the ground.
    let (air, _) = run_down(&CapsuleParams {
        step_down: 0.0,
        ..CapsuleParams::REGIA
    });
    assert!(air > 0, "without stick-to-floor the character hops off the ramp");
}

/// A world with `ground` and a platform box (id 50, top at `y = 1`) centered at `x`, moving at `v`.
fn platform_world(x: f32, v: Vec3) -> ConvexSet {
    let mut set = ConvexSet::new();
    ground(&mut set);
    set.add(ConvexPiece::cuboid(
        Vec3::new(x, 0.5, 0.0),
        Vec3::new(2.0, 0.5, 2.0),
        MoverBody::body(50, MoverRole::Obstacle, v),
    ))
    .expect("platform");
    set
}

#[test]
fn moving_platform_carries_and_takes_the_weight() {
    let params = CapsuleParams::REGIA;
    let v = Vec3::new(2.0, 0.0, 0.0);
    let mut s = CapsuleState::at(Vec3::new(0.0, rest_y(&params, 1.0), 0.0));
    let mut step = CapsuleStep::new();
    let mut px = 0.0;
    for tick in 0..60 {
        let set = platform_world(px, v);
        let world = set.mover_world();
        let cw = CharacterWorld::mover(&world);
        let r = step.step(&params, &cw, &mut s, &CharacterInput::default(), DT);
        assert!(r.was_walking, "on the platform at tick {tick}");
        assert_eq!(r.platform_velocity, v);
        let load = r.platform_load.expect("weight on the platform");
        assert_eq!(load.stable_id, 50);
        assert_eq!(load.force, params.mass * params.gravity);
        assert!(
            (load.point.y - 1.0).abs() < 0.05,
            "load at the contact: {:?}",
            load.point
        );
        assert_eq!(s.platform.map(|p| p.stable_id), Some(50));
        assert!(
            s.velocity.x.abs() < 1e-5,
            "own velocity stays zero: {:?}",
            s.velocity
        );
        px += v.x * DT;
    }
    assert!(
        (s.position.x - px).abs() < 0.01,
        "carried with the platform: {} vs {px}",
        s.position.x
    );
    // A jump off keeps the platform's velocity.
    let set = platform_world(px, v);
    let world = set.mover_world();
    let cw = CharacterWorld::mover(&world);
    let jump = CharacterInput {
        impulse: Vec3::new(0.0, 5.0, 0.0),
        ..CharacterInput::default()
    };
    let r = step.step(&params, &cw, &mut s, &jump, DT);
    assert!(r.left_ground);
    assert!(
        (s.velocity.x - 2.0).abs() < 1e-5,
        "kept the platform's velocity: {:?}",
        s.velocity
    );
    assert!(s.velocity.y > 4.0);
}

/// A world with `ground` and a platform box (id 51) with its top at `top`, moving at `v`.
fn elevator_world(top: f32, v: Vec3) -> ConvexSet {
    let mut set = ConvexSet::new();
    ground(&mut set);
    set.add(ConvexPiece::cuboid(
        Vec3::new(0.0, top - 0.5, 0.0),
        Vec3::new(2.0, 0.5, 2.0),
        MoverBody::body(51, MoverRole::Obstacle, v),
    ))
    .expect("elevator");
    set
}

/// The host moves the platform between ticks, so at the start of a tick a platform going down has
/// dropped `|v.y| * dt` (5 cm at 3 m/s) below the feet, more than the ground probe reaches. The
/// character still stands on it and rides it down.
#[test]
fn descending_platform_keeps_the_character() {
    let params = CapsuleParams::REGIA;
    let v = Vec3::new(0.0, -3.0, 0.0);
    let mut top = 10.0f32;
    let mut s = CapsuleState::at(Vec3::new(0.0, rest_y(&params, top), 0.0));
    let mut step = CapsuleStep::new();
    for tick in 0..60 {
        let set = elevator_world(top, v);
        let world = set.mover_world();
        let cw = CharacterWorld::mover(&world);
        let r = step.step(&params, &cw, &mut s, &CharacterInput::default(), DT);
        assert!(
            r.was_walking && !r.left_ground,
            "on the platform at tick {tick}: {:?}",
            s.position
        );
        assert_eq!(r.platform_velocity, v, "carried at tick {tick}");
        assert_eq!(s.ground, GroundState::Walkable, "standing at tick {tick}");
        assert_eq!(s.platform.map(|p| p.stable_id), Some(51));
        top += v.y * DT;
    }
    assert!(
        (s.position.y - rest_y(&params, top)).abs() < 0.1,
        "rode down with the platform: {} vs top {top}",
        s.position.y
    );
}

/// A platform going up lifts the character.
#[test]
fn ascending_platform_lifts_the_character() {
    let params = CapsuleParams::REGIA;
    let v = Vec3::new(0.0, 3.0, 0.0);
    let mut top = 1.0f32;
    let mut s = CapsuleState::at(Vec3::new(0.0, rest_y(&params, top), 0.0));
    let mut step = CapsuleStep::new();
    for tick in 0..60 {
        let set = elevator_world(top, v);
        let world = set.mover_world();
        let cw = CharacterWorld::mover(&world);
        let r = step.step(&params, &cw, &mut s, &CharacterInput::default(), DT);
        assert!(r.was_walking, "on the platform at tick {tick}: {:?}", s.position);
        assert_eq!(s.ground, GroundState::Walkable, "standing at tick {tick}");
        top += v.y * DT;
    }
    assert!(
        (s.position.y - rest_y(&params, top)).abs() < 0.1,
        "rode up with the platform: {} vs top {top}",
        s.position.y
    );
}

#[test]
fn platform_rule_ignore_does_not_carry() {
    let params = CapsuleParams {
        platform: regia_phys_core::character::PlatformRule::Ignore,
        ..CapsuleParams::REGIA
    };
    let set = platform_world(0.0, Vec3::new(2.0, 0.0, 0.0));
    let world = set.mover_world();
    let cw = CharacterWorld::mover(&world);
    let mut s = CapsuleState::at(Vec3::new(0.0, rest_y(&params, 1.0), 0.0));
    let mut step = CapsuleStep::new();
    let r = step.step(&params, &cw, &mut s, &CharacterInput::default(), DT);
    assert!(r.platform_load.is_none());
    assert_eq!(r.platform_velocity, Vec3::ZERO);
    assert!(s.position.x.abs() < 1e-5);
}

#[test]
fn air_control_share_and_hook() {
    let set = ConvexSet::new();
    let world = set.mover_world();
    let cw = CharacterWorld::mover(&world);
    let mut step = CapsuleStep::new();
    let input = walk(Vec3::new(5.0, 0.0, 0.0));
    let air = |rule: AirRule| CapsuleParams {
        air: rule,
        ..CapsuleParams::REGIA
    };

    let mut s = CapsuleState::at(Vec3::new(0.0, 100.0, 0.0));
    run(&mut step, &air(AirRule::Share(0.0)), &cw, &mut s, &input, 30);
    assert_eq!(s.velocity.x, 0.0, "no air control");

    let mut s = CapsuleState::at(Vec3::new(0.0, 100.0, 0.0));
    run(&mut step, &air(AirRule::Share(0.5)), &cw, &mut s, &input, 6);
    let expected = 6.0 * 40.0 * 0.5 * DT;
    assert!(
        (s.velocity.x - expected).abs() < 1e-4,
        "half the ground acceleration: {}",
        s.velocity.x
    );
    assert!(s.air_time > 5.0 * DT);

    fn push_x(a: &AirArgs) -> Vec3 {
        a.velocity + Vec3::new(1.0, 0.0, 0.0)
    }
    let mut s = CapsuleState::at(Vec3::new(0.0, 100.0, 0.0));
    run(
        &mut step,
        &air(AirRule::Hook(AirHook(push_x))),
        &cw,
        &mut s,
        &input,
        3,
    );
    assert_eq!(s.velocity.x, 3.0, "the hook steers");
}

#[test]
fn jetpack_climbs_and_refuses_in_a_vacuum() {
    let set = ConvexSet::new();
    let world = set.mover_world();
    let mut step = CapsuleStep::new();
    let thrust = CharacterInput {
        thrust: true,
        ..CharacterInput::default()
    };
    let jet = |airless| CapsuleParams {
        jetpack: Some(Jetpack {
            accel: 30.0,
            max_climb: 4.0,
            airless,
        }),
        ..CapsuleParams::REGIA
    };
    let mut vacuum = CharacterWorld::mover(&world);
    vacuum.airless = true;

    let mut s = CapsuleState::at(Vec3::new(0.0, 100.0, 0.0));
    let reports = run(
        &mut step,
        &jet(AirlessThrust::Refuse),
        &CharacterWorld::mover(&world),
        &mut s,
        &thrust,
        60,
    );
    assert!(reports.iter().all(|r| r.thrusting && !r.thrust_refused));
    assert!(s.position.y > 101.0, "climbed: {}", s.position.y);
    assert!(s.velocity.y <= 4.0, "climb rate capped: {}", s.velocity.y);

    let mut s = CapsuleState::at(Vec3::new(0.0, 100.0, 0.0));
    let reports = run(
        &mut step,
        &jet(AirlessThrust::Refuse),
        &vacuum,
        &mut s,
        &thrust,
        60,
    );
    assert!(reports.iter().all(|r| r.thrust_refused && !r.thrusting));
    assert!(s.position.y < 99.0, "fell: {}", s.position.y);

    let mut s = CapsuleState::at(Vec3::new(0.0, 100.0, 0.0));
    let reports = run(
        &mut step,
        &jet(AirlessThrust::Rocket),
        &vacuum,
        &mut s,
        &thrust,
        60,
    );
    assert!(reports.iter().all(|r| r.thrusting));
    assert!(
        s.position.y > 101.0,
        "a rocket climbs in a vacuum: {}",
        s.position.y
    );
}

/// Ground at `y = 0` everywhere and a deck at `y = 3` over `x` in `[0, 10]`; the deck is a roof
/// (layer 1) for anything under it.
struct TwoLevels;

impl TwoLevels {
    fn sample(y: f32, layer: u32) -> FloorSample {
        FloorSample {
            y,
            normal: [0.0, 1.0, 0.0],
            kind: if y > 0.0 {
                FloorKind::Surface
            } else {
                FloorKind::Terrain
            },
            layer,
            hit_id: if y > 0.0 {
                FloorHitId::Triangle(7)
            } else {
                FloorHitId::Terrain
            },
            rule: if y > 0.0 {
                FloorRule::SurfaceInReach
            } else {
                FloorRule::TerrainOnly
            },
        }
    }
    fn on_deck(xz: [f32; 2]) -> bool {
        (0.0..=10.0).contains(&xz[0])
    }
}

impl FloorQuery for TwoLevels {
    fn floor_under(&self, xz: [f32; 2], y: f32) -> Option<FloorSample> {
        if Self::on_deck(xz) && y >= 3.0 {
            Some(Self::sample(3.0, 0))
        } else {
            Some(Self::sample(0.0, u32::from(Self::on_deck(xz))))
        }
    }
    fn raw_ground(&self, _xz: [f32; 2]) -> Option<FloorSample> {
        Some(Self::sample(0.0, 0))
    }
    fn nearest_floor(&self, xz: [f32; 2], y: f32) -> Option<FloorSample> {
        self.floor_under(xz, if y > 1.5 { 3.0 } else { 0.0 })
    }
    fn rest_floor(&self, xz: [f32; 2], y: f32, _hull_clearance: f32) -> Option<FloorSample> {
        self.floor_under(xz, y)
    }
    fn ceiling_over(&self, xz: [f32; 2], y: f32) -> Option<f32> {
        (Self::on_deck(xz) && y < 3.0).then_some(3.0)
    }
    fn layer_of_point(&self, pos: [f32; 3]) -> u32 {
        u32::from(Self::on_deck([pos[0], pos[2]]) && pos[1] < 3.0)
    }
}

#[test]
fn multi_level_floor_walks_under_and_over_a_deck() {
    let set = ConvexSet::new();
    let world = set.mover_world();
    let floors = TwoLevels;
    let cw = CharacterWorld::mover(&world).with_floor(&floors);
    let params = CapsuleParams::REGIA;
    let mut step = CapsuleStep::new();
    let foot = params.foot_offset();

    // Under the deck: walks through on the ground, in layer 1 while under it.
    let mut s = CapsuleState::at(Vec3::new(-1.0, foot, 0.0));
    let mut under = false;
    for _ in 0..120 {
        step.step(&params, &cw, &mut s, &walk(Vec3::new(4.0, 0.0, 0.0)), DT);
        assert_eq!(s.ground, GroundState::Walkable);
        assert!(
            (s.position.y - foot).abs() < 1e-5,
            "stays on the ground: {}",
            s.position.y
        );
        under |= s.layer == 1;
    }
    assert!(under, "reported the covered layer");

    // On the deck: walks along it, then off its end, falls 3 m and lands on the ground.
    let mut s = CapsuleState::at(Vec3::new(8.0, 3.0 + foot, 0.0));
    let reports = run(
        &mut step,
        &params,
        &cw,
        &mut s,
        &walk(Vec3::new(4.0, 0.0, 0.0)),
        120,
    );
    let left = reports
        .iter()
        .position(|r| r.left_ground)
        .expect("walked off the deck");
    let landed = reports.iter().position(|r| r.landed).expect("landed");
    assert!(landed > left && reports[landed].floor_clamped);
    assert!((s.position.y - foot).abs() < 1e-5);
    assert_eq!(s.layer, 0);
}

#[test]
fn state_and_params_snapshots_round_trip() {
    let mut set = ConvexSet::new();
    ground(&mut set);
    stairs(&mut set);
    let world = set.mover_world();
    let cw = CharacterWorld::mover(&world);
    let params = CapsuleParams::REGIA;
    let mut s = CapsuleState::at(Vec3::new(0.0, rest_y(&params, 0.0), 0.0));
    let mut step = CapsuleStep::new();
    run(
        &mut step,
        &params,
        &cw,
        &mut s,
        &walk(Vec3::new(3.0, 0.0, 1.0)),
        50,
    );

    let bytes = snapshot(&s, 50).expect("snapshot state");
    let (tick, back): (u64, CapsuleState) = restore(&bytes).expect("restore state");
    assert_eq!(tick, 50);
    assert_eq!(back, s);
    assert_eq!(back.state_hash(), s.state_hash());

    // Resuming from the restored state gives the same bits as running on.
    let mut a = s;
    let mut b = back;
    let mut step_b = CapsuleStep::new();
    run(
        &mut step,
        &params,
        &cw,
        &mut a,
        &walk(Vec3::new(3.0, 0.0, 1.0)),
        40,
    );
    run(
        &mut step_b,
        &params,
        &cw,
        &mut b,
        &walk(Vec3::new(3.0, 0.0, 1.0)),
        40,
    );
    assert_eq!(a.state_hash(), b.state_hash());

    let bytes = snapshot(&params, 0).expect("snapshot params");
    let (_, p): (u64, CapsuleParams) = restore(&bytes).expect("restore params");
    assert_eq!(p.state_hash(), params.state_hash());

    fn none(_: &AirArgs) -> Vec3 {
        Vec3::ZERO
    }
    let hooked = CapsuleParams {
        air: AirRule::Hook(AirHook(none)),
        ..params
    };
    let bytes = snapshot(&hooked, 0).expect("snapshot hooked params");
    assert!(
        restore::<CapsuleParams>(&bytes).is_err(),
        "a hook cannot be restored"
    );
}

#[test]
fn bad_input_and_state_are_contained() {
    let mut set = ConvexSet::new();
    ground(&mut set);
    let world = set.mover_world();
    let cw = CharacterWorld::mover(&world);
    let params = CapsuleParams::REGIA;
    let mut step = CapsuleStep::new();
    let mut s = CapsuleState::at(Vec3::new(0.0, rest_y(&params, 0.0), 0.0));
    let r = step.step(&params, &cw, &mut s, &CharacterInput::default(), f32::NAN);
    assert!(r.skipped);
    let r = step.step(
        &params,
        &cw,
        &mut s,
        &walk(Vec3::new(f32::NAN, 0.0, f32::INFINITY)),
        DT,
    );
    assert!(!r.skipped && s.is_finite());
    s.velocity = Vec3::new(f32::NAN, 0.0, 0.0);
    let r = step.step(&params, &cw, &mut s, &CharacterInput::default(), DT);
    assert!(r.recovered && s.is_finite());
}

/// The scripted course: stairs, a ramp, a ledge and a strafe, hashed per tick.
fn course_hash() -> u64 {
    let mut set = ConvexSet::new();
    ground(&mut set);
    stairs(&mut set);
    ramp(&mut set, 30, 12.0, 16.0, -3.0, 3.0, 1.456);
    cuboid(
        &mut set,
        31,
        Vec3::new(18.0, 0.728, 0.0),
        Vec3::new(2.0, 0.728, 3.0),
    );
    cuboid(&mut set, 32, Vec3::new(14.0, 2.0, 4.0), Vec3::new(6.0, 2.0, 0.5));
    let world = set.mover_world();
    let cw = CharacterWorld::mover(&world);
    let params = CapsuleParams::REGIA;
    let mut s = CapsuleState::at(Vec3::new(0.0, rest_y(&params, 0.0), 0.0));
    let mut step = CapsuleStep::new();
    let mut mix = Mix::new_raw(TAG);
    for tick in 0..600u32 {
        let wish = match tick {
            0..=299 => Vec3::new(3.0, 0.0, 0.0),
            300..=359 => Vec3::new(0.0, 0.0, 3.0),
            360..=479 => Vec3::new(2.0, 0.0, 2.0),
            _ => Vec3::new(-3.0, 0.0, -1.0),
        };
        let impulse = if tick == 200 || tick == 420 {
            Vec3::new(0.0, 4.5, 0.0)
        } else {
            Vec3::ZERO
        };
        let input = CharacterInput {
            wish,
            impulse,
            thrust: false,
        };
        let r = step.step(&params, &cw, &mut s, &input, DT);
        s.hash_into(&mut mix);
        r.landed.hash_into(&mut mix);
        r.stepped_up.hash_into(&mut mix);
    }
    mix.finish()
}

#[test]
fn capsule_course_golden() {
    let a = course_hash();
    assert_eq!(a, course_hash(), "two runs give the same bits");
    println!("capsule course hash {a:#018x}");
    assert_eq!(a, LOCKED_COURSE, "course hash {a:#018x}");
}

fn same_contacts(a: &[MoverContact], b: &[MoverContact]) -> bool {
    a.len() == b.len()
        && a.iter().zip(b).all(|(x, y)| {
            x.plane.normal.state_hash() == y.plane.normal.state_hash()
                && x.plane.offset.to_bits() == y.plane.offset.to_bits()
                && x.plane.point.state_hash() == y.plane.point.state_hash()
                && x.body.stable_id == y.body.stable_id
        })
}

#[test]
fn scan_world_matches_tree_world() {
    let mut set = ConvexSet::new();
    ground(&mut set);
    stairs(&mut set);
    ramp(&mut set, 30, 12.0, 16.0, -3.0, 3.0, 1.456);
    cuboid(&mut set, 32, Vec3::new(14.0, 2.0, 4.0), Vec3::new(6.0, 2.0, 0.5));
    set.add(ConvexPiece::cuboid(
        Vec3::new(20.0, 1.0, 0.0),
        Vec3::new(1.0, 1.0, 1.0),
        MoverBody::body(60, MoverRole::Ignore, Vec3::ZERO),
    ))
    .expect("ignored body");
    let tree = set.mover_world();
    let scan = set.scan_world();
    let mut rng = Rng::new(0xD5C0_FFEE);
    let (mut a, mut b) = (Vec::new(), Vec::new());
    let mut touching = 0;
    for _ in 0..4000 {
        let c = Vec3::new(rng.f32() * 24.0 - 2.0, rng.f32() * 3.0, rng.f32() * 8.0 - 4.0);
        let points = [c - Vec3::new(0.0, 0.6, 0.0), c + Vec3::new(0.0, 0.6, 0.0)];
        let shape = QueryShape {
            points: &points,
            radius: 0.3,
        };
        a.clear();
        b.clear();
        tree.collide(&shape, &mut a);
        scan.collide(&shape, &mut b);
        assert!(same_contacts(&a, &b), "contacts differ at {c:?}: {a:?} vs {b:?}");
        touching += usize::from(!a.is_empty());
        let t = Vec3::new(
            rng.f32() * 4.0 - 2.0,
            rng.f32() * 2.0 - 1.0,
            rng.f32() * 4.0 - 2.0,
        );
        assert_eq!(
            tree.cast(&shape, t).to_bits(),
            scan.cast(&shape, t).to_bits(),
            "cast differs at {c:?} along {t:?}"
        );
    }
    assert!(touching > 400, "the sample touches geometry often: {touching}");
}
