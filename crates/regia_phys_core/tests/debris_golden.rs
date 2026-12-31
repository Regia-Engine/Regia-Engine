// SPDX-License-Identifier: MPL-2.0
//! Acceptance tests, floor-hook tests, bounce/rest rule family tests and Strict/Fast goldens for
//! `regia_phys_core::debris::replay`.

#[path = "support/rng.rs"]
mod rng;

use regia_phys_core::arena::EntityId;
use regia_phys_core::debris::replay::{
    BounceRule, DebrisBurst, DebrisFloor, DebrisFloorSample, DebrisParams, DebrisPiece, DebrisState,
    FlatFloor, HeightFnFloor, RestContext, RestRule, debris_draws, tick_replay_at, tick_replay_at_mode,
};
use regia_phys_core::det_math::Mode;
use regia_phys_core::geom::height::{GridConvention, GridFrame, HeightGrid, HeightInterp};
use regia_phys_core::hash::{Mix, STATE_HASH_TAG, StateHash};
use regia_phys_core::linalg::Vec3;
use regia_phys_core::state::{self, DetStateError};
use rng::Rng;

const ID: EntityId = EntityId {
    index: 7,
    generation: 3,
};

fn build_hilly_grid() -> HeightGrid {
    let cols = 16usize;
    let rows = 16usize;
    let mut samples = Vec::with_capacity(cols * rows);
    for iz in 0..rows {
        for ix in 0..cols {
            let fx = ix as f32;
            let fz = iz as f32;
            // Smooth polynomial hill/valley with no transcendentals.
            let dx = (fx - 7.5) * 0.2;
            let dz = (fz - 7.5) * 0.2;
            let h = 2.0 + 0.35 * fx - 0.15 * fz - 0.2 * (dx * dx + dz * dz);
            samples.push(h);
        }
    }
    let frame = GridFrame {
        origin: [-16.0, -16.0],
        spacing: 2.0,
        mirror_x: false,
        height_scale: regia_phys_core::geom::height::Scale::IDENTITY,
        convention: GridConvention::SpanNMinus1,
    };
    HeightGrid::new(frame, HeightInterp::Bilinear, cols, rows, samples).expect("valid height grid")
}

// --- Ported unit-test behaviors (neutral Regia parameters) ---

#[test]
fn piece_bounces_with_configured_restitution_until_rest_then_vanishes_next_tick() {
    let params = legacy_params();
    let floor = FlatFloor::at(0.0);
    let from = Vec3::new(0.0, 2.0, 0.0);
    let max_ticks = 400u32;

    let first = tick_replay_at(ID, 0, from, 0, &params, &floor).expect("valid fixture");
    assert_eq!((first.position, first.landed), (from, None));
    assert!(first.is_present(0));
    assert!(first.velocity.y > 0.0, "thrown upward: {:?}", first.velocity);

    let bounce = (1..max_ticks)
        .find(|age| {
            tick_replay_at(ID, 0, from, *age, &params, &floor)
                .expect("valid fixture")
                .velocity
                .y
                > 0.0
                && tick_replay_at(ID, 0, from, age - 1, &params, &floor)
                    .expect("valid fixture")
                    .velocity
                    .y
                    < 0.0
        })
        .expect("bounces within lifetime");
    let before = tick_replay_at(ID, 0, from, bounce - 1, &params, &floor).expect("valid fixture");
    let after = tick_replay_at(ID, 0, from, bounce, &params, &floor).expect("valid fixture");
    let dt = 1.0 / params.tick_hz as f32;
    let falling = before.velocity.y + params.gravity.y * dt;
    let k = params.restitution;
    assert!(
        (after.velocity.y + k * falling).abs() < 1e-3,
        "{before:?} -> {after:?}"
    );
    assert!((after.velocity.x - k * before.velocity.x).abs() < 1e-4);
    assert!(after.landed.is_none(), "fast bounce continues flying");

    let landed = (bounce..max_ticks)
        .find_map(|age| {
            tick_replay_at(ID, 0, from, age, &params, &floor)
                .expect("valid fixture")
                .landed
        })
        .expect("rests within lifetime");
    let on = tick_replay_at(ID, 0, from, landed, &params, &floor).expect("valid fixture");
    assert!(on.velocity.y.abs() < params.rest_speed, "{on:?}");
    assert!(on.is_present(landed), "present on landing tick");

    let next = tick_replay_at(ID, 0, from, landed + 1, &params, &floor).expect("valid fixture");
    assert!(!next.is_present(landed + 1), "absent on following tick");
    assert_eq!(
        (next.position, next.tumble),
        (on.position, on.tumble),
        "frozen once landed"
    );
}

#[test]
fn bounce_on_sloped_floor_reflects_about_surface_normal() {
    let params = legacy_params();
    let s = core::f32::consts::FRAC_1_SQRT_2;
    let n = Vec3::new(-s, s, 0.0);
    let slope = move |p: Vec3| Some((p.x, n));
    let from = Vec3::new(0.0, 2.0, 0.0);
    let dt = 1.0 / params.tick_hz as f32;
    let at = |age| tick_replay_at(ID, 0, from, age, &params, &slope).expect("valid fixture");

    let (before, after) = (1..400u32)
        .map(|age| (at(age - 1), at(age)))
        .find(|(b, a)| (a.velocity.y - (b.velocity.y + params.gravity.y * dt)).abs() > 1e-3)
        .expect("bounces on slope");
    let v = Vec3::new(
        before.velocity.x + params.gravity.x * dt,
        before.velocity.y + params.gravity.y * dt,
        before.velocity.z + params.gravity.z * dt,
    );
    let into = v.x * n.x + v.y * n.y + v.z * n.z;
    assert!(into < 0.0, "meets slope moving inward: {v:?}");
    let k = params.restitution;
    let want = Vec3::new(
        k * v.x - 2.0 * k * into * n.x,
        k * v.y - 2.0 * k * into * n.y,
        k * v.z - 2.0 * k * into * n.z,
    );
    let got = after.velocity;
    assert!(
        (got.x - want.x).abs() < 1e-3 && (got.y - want.y).abs() < 1e-3 && (got.z - want.z).abs() < 1e-3,
        "{got:?} != {want:?}"
    );
}

#[test]
fn pieces_of_one_burst_differ_and_repeat_deterministically() {
    let params = legacy_params();
    let floor = FlatFloor::at(0.0);
    let from = Vec3::new(10.0, 3.0, -4.0);
    let a = tick_replay_at(ID, 0, from, 30, &params, &floor).expect("valid fixture");
    let b = tick_replay_at(ID, 1, from, 30, &params, &floor).expect("valid fixture");
    let other = EntityId {
        index: 7,
        generation: 4,
    };
    let c = tick_replay_at(other, 0, from, 30, &params, &floor).expect("valid fixture");
    assert_ne!(a.position, b.position);
    assert_ne!(a.position, c.position);
    assert_eq!(
        a,
        tick_replay_at(ID, 0, from, 30, &params, &floor).expect("valid fixture")
    );
    for index in 0..16u32 {
        let v = tick_replay_at(ID, index, from, 0, &params, &floor)
            .expect("valid fixture")
            .velocity;
        assert!((v.x - params.throw.x).abs() <= params.spread.x);
        assert!((v.y - params.throw.y).abs() <= params.spread.y);
        assert!((v.z - params.throw.z).abs() <= params.spread.z);
    }
}

#[test]
fn piece_over_a_hole_keeps_falling_and_stays_present() {
    let params = legacy_params();
    let hole = |_: Vec3| -> Option<(f32, Vec3)> { None };
    let c = tick_replay_at(ID, 0, Vec3::new(0.0, 2.0, 0.0), 300, &params, &hole).expect("valid fixture");
    assert_eq!(c.landed, None);
    assert!(c.is_present(300));
    assert!(c.position.y < -50.0, "{:?}", c.position);
}

// --- Ported integration behaviors on DebrisState ---

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Life {
    Flying,
    Landed(u32),
    Gone,
}

#[test]
fn burst_lifecycle_throws_lands_and_expires_pieces_cleanly() {
    let params = legacy_params();
    let floor = FlatFloor::at(1.5);
    let origin = Vec3::new(4.0, 3.5, -2.0);
    let piece_count = 6u32;
    let max_age = 400u32;
    let mut state = DebrisState::new();
    state.spawn(ID, origin, piece_count, max_age);

    for i in 0..piece_count {
        let c = state
            .piece_at(ID, i, &params, &floor)
            .expect("valid fixture")
            .expect("present on spawn tick");
        assert_eq!((c.position, c.landed), (origin, None));
        assert!(c.velocity.y > 0.0);
    }
    assert_eq!(
        state
            .piece_at(ID, piece_count, &params, &floor)
            .expect("valid fixture"),
        None
    );

    let mut life = vec![Life::Flying; piece_count as usize];
    for age in 1..max_age {
        state.advance(Mode::Strict);
        for i in 0..piece_count {
            let piece = state.piece_at(ID, i, &params, &floor).expect("valid fixture");
            life[i as usize] = match (life[i as usize], piece) {
                (Life::Flying, Some(c)) => match c.landed {
                    None => Life::Flying,
                    Some(at) => {
                        assert_eq!(at, age);
                        assert!(
                            (c.position.y - floor.height).abs()
                                < params.rest_speed / params.tick_hz as f32 + 1e-3,
                            "piece {i} rests near floor: {c:?}"
                        );
                        assert!(c.velocity.y.abs() < params.rest_speed);
                        Life::Landed(at)
                    }
                },
                (Life::Landed(at), None) => {
                    assert_eq!(age, at + 1);
                    Life::Gone
                }
                (Life::Gone, None) => Life::Gone,
                (was, now) => panic!("piece {i} age {age}: unexpected transition {was:?} -> {now:?}"),
            };
        }
    }
    assert!(
        life.iter().all(|l| *l == Life::Gone),
        "all pieces landed and cleared: {life:?}"
    );
    // One more tick expires the burst entry itself.
    state.advance(Mode::Strict);
    assert!(state.bursts().is_empty());
}

#[test]
fn snapshot_restore_mid_flight_preserves_state_hash_and_pieces() {
    let params = legacy_params();
    let grid = build_hilly_grid();
    let mut state = DebrisState::new();
    state.spawn(ID, Vec3::new(0.0, 5.0, 0.0), 8, 300);
    for _ in 0..40 {
        state.advance(Mode::Strict);
    }
    let live_before = state
        .evaluate_all(Mode::Strict, &params, &grid)
        .expect("valid fixture");
    assert!(live_before.iter().any(|(_, _, p)| p.landed.is_none()));

    let bytes = state::snapshot(&state, state.tick()).expect("snapshot encodes");
    let (tick, mut restored): (u64, DebrisState) = state::restore(&bytes).expect("snapshot decodes");
    assert_eq!(tick, state.tick());
    assert_eq!(restored.state_hash(), state.state_hash());
    assert_eq!(
        restored
            .evaluate_all(Mode::Strict, &params, &grid)
            .expect("valid fixture"),
        live_before
    );

    for _ in 0..260 {
        state.advance(Mode::Strict);
        restored.advance(Mode::Strict);
        assert_eq!(restored.state_hash(), state.state_hash());
        assert_eq!(
            restored
                .evaluate_all(Mode::Strict, &params, &grid)
                .expect("valid fixture"),
            state
                .evaluate_all(Mode::Strict, &params, &grid)
                .expect("valid fixture")
        );
    }
    assert!(state.bursts().is_empty());
    assert!(restored.bursts().is_empty());
}

#[test]
fn querying_pieces_does_not_mutate_debris_state() {
    let params = legacy_params();
    let floor = FlatFloor::at(0.0);
    let mut a = DebrisState::new();
    let mut b = DebrisState::new();
    a.spawn(ID, Vec3::new(0.0, 3.0, 0.0), 8, 250);
    b.spawn(ID, Vec3::new(0.0, 3.0, 0.0), 8, 250);

    for _ in 0..60 {
        for i in 0..10 {
            let _ = a.piece_at(ID, i, &params, &floor).expect("valid fixture");
        }
        let _ = a
            .evaluate_all(Mode::Strict, &params, &floor)
            .expect("valid fixture");
        a.advance(Mode::Strict);
        b.advance(Mode::Strict);
        assert_eq!(a.state_hash(), b.state_hash());
    }
}

// --- Floor hooks: HeightGrid, HeightFnFloor, and multi-level floor ---

#[test]
fn height_grid_and_height_fn_floor_hooks_land_pieces_on_surface() {
    let params = legacy_params();
    let grid = build_hilly_grid();
    let origin = Vec3::new(2.0, grid.base_height(2.0, -3.0) + 3.0, -3.0);

    let landed_tick = (1..400u32)
        .find_map(|age| {
            tick_replay_at(ID, 2, origin, age, &params, &grid)
                .expect("valid fixture")
                .landed
        })
        .expect("lands on height grid");
    let piece = tick_replay_at(ID, 2, origin, landed_tick, &params, &grid).expect("valid fixture");
    let ground_y = grid.base_height(piece.position.x, piece.position.z);
    assert!(
        (piece.position.y - ground_y).abs() < 0.05,
        "landed on height grid: piece={piece:?}, ground_y={ground_y}"
    );

    // One-method (x, z) -> Option<f32> adapter.
    let fn_floor = HeightFnFloor(|x: f32, z: f32| {
        if x.abs() < 50.0 && z.abs() < 50.0 {
            Some(3.25)
        } else {
            None
        }
    });
    let fn_landed = (1..400u32)
        .find_map(|age| {
            tick_replay_at(ID, 2, Vec3::new(0.0, 5.0, 0.0), age, &params, &fn_floor)
                .expect("valid fixture")
                .landed
        })
        .expect("lands on height-fn floor");
    let fn_piece = tick_replay_at(ID, 2, Vec3::new(0.0, 5.0, 0.0), fn_landed, &params, &fn_floor)
        .expect("valid fixture");
    assert!((fn_piece.position.y - 3.25).abs() < 0.05);
}

#[test]
fn multi_level_floor_lands_each_piece_on_the_deck_it_stood_above() {
    /// Two-deck structure: an upper bridge at y = 10.0 and lower ground at y = 0.0.
    struct TwoDeckFloor;
    impl DebrisFloor for TwoDeckFloor {
        fn floor_at(&self, pos: Vec3) -> Option<DebrisFloorSample> {
            let h = if pos.y >= 9.5 { 10.0 } else { 0.0 };
            Some(DebrisFloorSample {
                height: h,
                normal: Vec3::Y,
            })
        }
    }

    let params = legacy_params();
    let upper_tick = (1..400u32)
        .find_map(|age| {
            tick_replay_at(ID, 0, Vec3::new(0.0, 12.0, 0.0), age, &params, &TwoDeckFloor)
                .expect("valid fixture")
                .landed
        })
        .expect("upper piece lands on upper deck");
    let upper = tick_replay_at(
        ID,
        0,
        Vec3::new(0.0, 12.0, 0.0),
        upper_tick,
        &params,
        &TwoDeckFloor,
    )
    .expect("valid fixture");
    assert!(
        (upper.position.y - 10.0).abs() < 0.05,
        "expected upper deck ~10.0, got {:?}",
        upper.position
    );

    let lower_tick = (1..400u32)
        .find_map(|age| {
            tick_replay_at(ID, 0, Vec3::new(0.0, 2.0, 0.0), age, &params, &TwoDeckFloor)
                .expect("valid fixture")
                .landed
        })
        .expect("lower piece lands on lower floor");
    let lower = tick_replay_at(
        ID,
        0,
        Vec3::new(0.0, 2.0, 0.0),
        lower_tick,
        &params,
        &TwoDeckFloor,
    )
    .expect("valid fixture");
    assert!(
        lower.position.y.abs() < 0.05,
        "expected lower floor ~0.0, got {:?}",
        lower.position
    );
}

// --- Parameterized BounceRule and RestRule family tests ---

#[test]
fn bounce_rule_split_and_custom_variants_apply_exact_formulas() {
    let floor = FlatFloor::at(0.0);
    let from = Vec3::new(0.0, 2.0, 0.0);
    let split_params = DebrisParams {
        bounce_rule: BounceRule::Split { tangential: 0.9 },
        ..legacy_params()
    };
    let bounce = (1..400u32)
        .find(|age| {
            tick_replay_at(ID, 0, from, *age, &split_params, &floor)
                .expect("valid fixture")
                .velocity
                .y
                > 0.0
                && tick_replay_at(ID, 0, from, age - 1, &split_params, &floor)
                    .expect("valid fixture")
                    .velocity
                    .y
                    < 0.0
        })
        .expect("bounces under Split");
    let before = tick_replay_at(ID, 0, from, bounce - 1, &split_params, &floor).expect("valid fixture");
    let after = tick_replay_at(ID, 0, from, bounce, &split_params, &floor).expect("valid fixture");
    let dt = 1.0 / split_params.tick_hz as f32;
    let falling = before.velocity.y + split_params.gravity.y * dt;
    assert!((after.velocity.x - 0.9 * before.velocity.x).abs() < 1e-4);
    assert!((after.velocity.z - 0.9 * before.velocity.z).abs() < 1e-4);
    assert!((after.velocity.y + split_params.restitution * falling).abs() < 1e-3);

    fn sticky_bounce(_v: Vec3, _n: Vec3, _k: f32) -> Vec3 {
        Vec3::ZERO
    }
    let custom_params = DebrisParams {
        bounce_rule: BounceRule::Custom(sticky_bounce),
        ..legacy_params()
    };
    let stuck = tick_replay_at(ID, 0, from, bounce, &custom_params, &floor).expect("valid fixture");
    assert_eq!(stuck.velocity, Vec3::ZERO);
    assert_eq!(stuck.landed, Some(bounce));
}

#[test]
fn rest_rule_family_variants_stop_at_expected_conditions() {
    let floor = FlatFloor::at(0.0);
    let from = Vec3::new(0.0, 2.0, 0.0);

    // BounceCount(1) rests on the very first impact.
    let one_bounce = DebrisParams {
        rest_rule: RestRule::BounceCount { max_bounces: 1 },
        ..legacy_params()
    };
    let first_land = (1..400u32)
        .find_map(|age| {
            tick_replay_at(ID, 0, from, age, &one_bounce, &floor)
                .expect("valid fixture")
                .landed
        })
        .expect("lands on first bounce");

    // BounceCount(2) takes strictly more ticks than BounceCount(1).
    let two_bounce = DebrisParams {
        rest_rule: RestRule::BounceCount { max_bounces: 2 },
        ..legacy_params()
    };
    let second_land = (1..400u32)
        .find_map(|age| {
            tick_replay_at(ID, 0, from, age, &two_bounce, &floor)
                .expect("valid fixture")
                .landed
        })
        .expect("lands on second bounce");
    assert!(second_land > first_land);

    // TotalSpeed and NormalSpeed and EnergyThreshold all converge to rest.
    for rule in [
        RestRule::VerticalSpeed,
        RestRule::TotalSpeed,
        RestRule::NormalSpeed,
        RestRule::EnergyThreshold { min_energy: 0.08 },
    ] {
        let p = DebrisParams {
            rest_rule: rule,
            ..legacy_params()
        };
        let landed = (1..600u32)
            .find_map(|age| {
                tick_replay_at(ID, 0, from, age, &p, &floor)
                    .expect("valid fixture")
                    .landed
            })
            .unwrap_or_else(|| panic!("rule {rule:?} never rested"));
        let piece = tick_replay_at(ID, 0, from, landed, &p, &floor).expect("valid fixture");
        assert!(piece.is_present(landed));
        assert!(!piece.is_present(landed + 1));
    }

    // Custom rest predicate hook.
    fn rest_on_third_bounce(ctx: RestContext) -> bool {
        ctx.bounces >= 3
    }
    let custom = DebrisParams {
        rest_rule: RestRule::Custom(rest_on_third_bounce),
        ..legacy_params()
    };
    let third_land = (1..600u32)
        .find_map(|age| {
            tick_replay_at(ID, 0, from, age, &custom, &floor)
                .expect("valid fixture")
                .landed
        })
        .expect("lands on third bounce");
    assert!(third_land > second_land);
}

#[test]
fn snapshot_rejects_corrupt_and_truncated_bytes() {
    let mut state = DebrisState::new();
    state.spawn(ID, Vec3::new(1.0, 2.0, 3.0), 4, 120);
    let bytes = state::snapshot(&state, 0).expect("snapshot");
    let truncated = &bytes[..bytes.len() - 5];
    let err = state::restore::<DebrisState>(truncated).expect_err("truncated rejected");
    assert!(matches!(
        err,
        DetStateError::Truncated { .. } | DetStateError::BadHash { .. }
    ));

    // DebrisPiece and DebrisBurst DetState round-trip (preserving raw -0.0 float bits).
    let piece = DebrisPiece {
        position: Vec3::new(-0.0, 2.5, -1.0),
        velocity: Vec3::new(0.0, -0.1, 0.3),
        tumble: 1.5,
        landed: Some(42),
    };
    let p_bytes = state::snapshot(&piece, 42).expect("piece snapshot");
    let (p_tick, p_back): (u64, DebrisPiece) = state::restore(&p_bytes).expect("piece restore");
    assert_eq!((p_tick, p_back), (42, piece));
    assert_eq!(p_back.position.x.to_bits(), (-0.0f32).to_bits());

    let burst = DebrisBurst {
        id: ID,
        origin: Vec3::new(1.0, -0.0, 3.0),
        piece_count: 5,
        spawn_tick: 9,
        max_age: 120,
    };
    let b_bytes = state::snapshot(&burst, 9).expect("burst snapshot");
    let (b_tick, b_back): (u64, DebrisBurst) = state::restore(&b_bytes).expect("burst restore");
    assert_eq!((b_tick, b_back), (9, burst));
    assert_eq!(b_back.origin.y.to_bits(), (-0.0f32).to_bits());

    // Zero tick_hz never produces NaN/Inf.
    let zero_hz = DebrisParams {
        tick_hz: 0,
        ..legacy_params()
    };
    let p = tick_replay_at(ID, 0, Vec3::new(0.0, 2.0, 0.0), 5, &zero_hz, &FlatFloor::at(0.0))
        .expect("valid fixture");
    assert!(p.position.x.is_finite() && p.position.y.is_finite() && p.position.z.is_finite());
    assert!(p.tumble.is_finite());
}

// --- Strict and Fast Goldens ---

fn run_flat_and_sloped_golden(mode: Mode) -> u64 {
    let mut rng = Rng::new(0xD3B2_601D_0001);
    let mut mix = Mix::new(STATE_HASH_TAG ^ 0xDE01);
    let params_flat = legacy_params();
    let params_sloped = DebrisParams {
        restitution: 0.44,
        rest_speed: 0.18,
        tick_hz: 30,
        ..legacy_params()
    };
    let flat = FlatFloor::at(-1.25);
    let s = core::f32::consts::FRAC_1_SQRT_2;
    // This legacy callback deliberately supplies independent height and reflection-normal inputs.
    // Physical plane reflection is checked separately with a gradient-consistent unit normal.
    let callback_normal = Vec3::new(-s, s, 0.0);
    let sloped = move |p: Vec3| Some((0.5 + 0.35 * p.x - 0.2 * p.z, callback_normal));

    for i in 0..240u32 {
        let id = EntityId {
            index: rng.range(0u32..4096),
            generation: rng.range(0u32..64),
        };
        let draws = debris_draws(id, i);
        draws.hash_into(&mut mix);
        let from = Vec3::new(
            (rng.f32() - 0.5) * 20.0,
            2.0 + rng.f32() * 6.0,
            (rng.f32() - 0.5) * 20.0,
        );
        let age = rng.range(0u32..200);
        let p_flat =
            tick_replay_at_mode(mode, id, i % 8, from, age, &params_flat, &flat).expect("valid fixture");
        p_flat.hash_into(&mut mix);
        p_flat.is_present(age).hash_into(&mut mix);

        let p_slope = tick_replay_at_mode(mode, id, (i + 3) % 8, from, age, &params_sloped, &sloped)
            .expect("valid fixture");
        p_slope.hash_into(&mut mix);
        p_slope.is_present(age).hash_into(&mut mix);
    }
    mix.finish()
}

fn run_height_grid_and_rules_golden(mode: Mode) -> u64 {
    let grid = build_hilly_grid();
    let mut state = DebrisState::new();
    let mut mix = Mix::new(STATE_HASH_TAG ^ 0xDE02);

    let rules = [
        legacy_params(),
        DebrisParams {
            bounce_rule: BounceRule::Split { tangential: 0.85 },
            rest_rule: RestRule::TotalSpeed,
            restitution: 0.38,
            rest_speed: 0.22,
            ..legacy_params()
        },
        DebrisParams {
            bounce_rule: BounceRule::Uniform,
            rest_rule: RestRule::NormalSpeed,
            restitution: 0.45,
            rest_speed: 0.28,
            ..legacy_params()
        },
        DebrisParams {
            bounce_rule: BounceRule::Uniform,
            rest_rule: RestRule::BounceCount { max_bounces: 3 },
            ..legacy_params()
        },
        DebrisParams {
            bounce_rule: BounceRule::Uniform,
            rest_rule: RestRule::EnergyThreshold { min_energy: 0.06 },
            ..legacy_params()
        },
    ];

    for b in 0..8u32 {
        let id = EntityId {
            index: 100 + b,
            generation: b + 1,
        };
        let x = -8.0 + (b as f32) * 2.25;
        let z = -6.0 + (b as f32) * 1.75;
        let y = grid.base_height(x, z) + 2.5;
        state.spawn(id, Vec3::new(x, y, z), 5, 220);
    }

    for step in 0..200u32 {
        state.advance(mode);
        if step.is_multiple_of(20) {
            state.hash_into(&mut mix);
            let params = &rules[(step / 20) as usize % rules.len()];
            for (id, piece_idx, piece) in state.evaluate_all(mode, params, &grid).expect("valid fixture") {
                id.index.hash_into(&mut mix);
                id.generation.hash_into(&mut mix);
                piece_idx.hash_into(&mut mix);
                piece.hash_into(&mut mix);
            }
        }
    }

    // Exercise DebrisBurst and DebrisPiece direct StateHash / DetState paths.
    let burst = DebrisBurst {
        id: ID,
        origin: Vec3::new(1.0, 2.0, 3.0),
        piece_count: 4,
        spawn_tick: 12,
        max_age: 180,
    };
    burst.hash_into(&mut mix);
    let piece = tick_replay_at_mode(mode, burst.id, 0, burst.origin, 25, &legacy_params(), &grid)
        .expect("valid fixture");
    piece.hash_into(&mut mix);

    mix.finish()
}

/// Locked legacy endpoint replay with a flat plane and an independent height/normal callback.
const LOCKED_FLAT_SLOPED: u64 = 0xe049_20c2_c36a_1c38;
/// Locked Strict/Fast golden for height-grid, rule-family and `DebrisState` evaluation.
const LOCKED_GRID_RULES: u64 = 0xf4c1_8a75_3905_1c56;

#[test]
fn debris_flat_and_sloped_golden() {
    let strict = run_flat_and_sloped_golden(Mode::Strict);
    let fast = run_flat_and_sloped_golden(Mode::Fast);
    println!("PLATFORM LEGS: debris_flat_and_sloped_golden strict={strict:#018x} fast={fast:#018x}");
    assert_eq!(strict, fast, "Fast mode must equal Strict mode");
    assert_eq!(
        strict, LOCKED_FLAT_SLOPED,
        "debris_flat_and_sloped_golden moved: got {strict:#018x}"
    );
}

#[test]
fn debris_height_grid_and_rules_golden() {
    let strict = run_height_grid_and_rules_golden(Mode::Strict);
    let fast = run_height_grid_and_rules_golden(Mode::Fast);
    println!("PLATFORM LEGS: debris_height_grid_and_rules_golden strict={strict:#018x} fast={fast:#018x}");
    assert_eq!(strict, fast, "Fast mode must equal Strict mode");
    assert_eq!(
        strict, LOCKED_GRID_RULES,
        "debris_height_grid_and_rules_golden moved: got {strict:#018x}"
    );
}

fn legacy_params() -> DebrisParams {
    DebrisParams {
        collision: regia_phys_core::debris::replay::ReplayCollision::LegacyEndpoints,
        ..DebrisParams::default()
    }
}
