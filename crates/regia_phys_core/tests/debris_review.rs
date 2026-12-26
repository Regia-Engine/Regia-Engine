// SPDX-License-Identifier: MPL-2.0
//! Independent geometric regressions for bounded tick replay.
use regia_phys_core::arena::EntityId;
use regia_phys_core::debris::replay::{DebrisParams, RestRule, tick_replay_at};
use regia_phys_core::linalg::Vec3;
const ID: EntityId = EntityId {
    index: 0,
    generation: 0,
};
fn params(throw: Vec3) -> DebrisParams {
    DebrisParams {
        throw,
        spread: Vec3::ZERO,
        gravity: Vec3::ZERO,
        restitution: 1.0,
        tick_hz: 1,
        rest_rule: RestRule::BounceCount { max_bounces: 1 },
        ..DebrisParams::default()
    }
}
#[test]
fn ascending_plane_is_incoming_in_surface_coordinates() {
    let floor = regia_phys_core::debris::floor::PlaneFloor {
        point: Vec3::ZERO,
        normal: Vec3::new(-1.0, 1.0, 0.0).normalize(),
    };
    let piece = tick_replay_at(
        ID,
        0,
        Vec3::new(0.0, 0.5, 0.0),
        1,
        &params(Vec3::new(2.0, 1.0, 0.0)),
        &floor,
    )
    .expect("valid fixture");
    assert_eq!(piece.landed, Some(1));
    assert!(piece.position.y >= piece.position.x);
}
#[test]
fn below_floor_start_recovers_onto_support() {
    let piece = tick_replay_at(
        ID,
        0,
        Vec3::new(0.0, -1.0, 0.0),
        1,
        &params(Vec3::ZERO),
        &regia_phys_core::debris::FlatFloor::at(0.0),
    )
    .expect("valid fixture");
    assert_eq!(piece.position.y, 0.0);
}

use regia_phys_core::debris::error::DebrisError;
use regia_phys_core::debris::floor::{DebrisFloor, DebrisHit, FloorQueryAdapter, PlaneFloor};
use regia_phys_core::geom::height::{Diagonal, GridConvention, GridFrame, HeightGrid, HeightInterp};
use regia_phys_core::query::floor::{FloorHitId, FloorKind, FloorQuery, FloorRule, FloorSample, GroundRule};

fn ridge() -> HeightGrid {
    HeightGrid::new(
        GridFrame {
            origin: [0.0, 0.0],
            spacing: 1.0,
            mirror_x: false,
            height_scale: regia_phys_core::geom::height::Scale::IDENTITY,
            convention: GridConvention::SpanNMinus1,
        },
        HeightInterp::two_triangle(Diagonal::Rising),
        3,
        2,
        vec![0.0, 2.0, 0.0, 0.0, 2.0, 0.0],
    )
    .expect("valid fixture")
}

#[test]
fn interior_ridge_uses_impact_triangle_normal() {
    let grid = ridge();
    let from = Vec3::new(0.0, 1.0, 0.25);
    let to = Vec3::new(2.0, 1.0, 0.25);
    let hit = grid
        .sweep(from, to, 32)
        .expect("valid fixture")
        .expect("valid fixture");
    assert!((hit.fraction - 0.25).abs() < 1e-6);
    assert!(hit.normal.x < 0.0);
    assert!(grid.floor_at(to).expect("valid fixture").normal.x > 0.0);
    let p = tick_replay_at(ID, 0, from, 1, &params(Vec3::new(2.0, 0.0, 0.0)), &grid).expect("valid fixture");
    assert_eq!(p.landed, Some(1));
    assert!((p.position.x - 0.5).abs() < 1e-6);
    assert!(p.velocity.x < 0.0);
    assert!(p.velocity.y > 0.0);
}

struct Valley;
impl DebrisFloor for Valley {
    fn floor_at(&self, p: Vec3) -> Option<regia_phys_core::debris::floor::DebrisFloorSample> {
        let n = if p.x < 0.0 {
            Vec3::new(1.0, 1.0, 0.0)
        } else {
            Vec3::new(-1.0, 1.0, 0.0)
        };
        Some(regia_phys_core::debris::floor::DebrisFloorSample {
            height: p.x.abs(),
            normal: n.normalize(),
        })
    }
    fn sweep(&self, a: Vec3, b: Vec3, budget: u32) -> Result<Option<DebrisHit>, DebrisError> {
        let mut best = None;
        for sign in [-1.0, 1.0] {
            let plane = PlaneFloor {
                point: Vec3::ZERO,
                normal: Vec3::new(-sign, 1.0, 0.0).normalize(),
            };
            if let Some(h) = plane.sweep(a, b, budget)?
                && h.position.x * sign >= 0.0
                && best.is_none_or(|old: DebrisHit| h.fraction < old.fraction)
            {
                best = Some(h);
            }
        }
        Ok(best)
    }
}
#[test]
fn multiple_impacts_consume_remaining_tick_and_budget() {
    let mut p = params(Vec3::new(8.0, 0.0, 0.0));
    p.rest_rule = RestRule::BounceCount { max_bounces: 2 };
    // A custom reflection reverses the horizontal direction, keeping the second wall reachable.
    p.bounce_rule = regia_phys_core::debris::replay::BounceRule::Custom(|v, _, _| Vec3::new(-v.x, v.y, v.z));
    let from = Vec3::new(0.0, 1.0, 0.0);
    let out = tick_replay_at(ID, 0, from, 1, &p, &Valley).expect("valid fixture");
    assert_eq!(out.landed, Some(1));
    assert!((out.position.x + 1.0).abs() < 1e-5);
    p.limits.max_impacts_per_tick = 1;
    assert_eq!(
        tick_replay_at(ID, 0, from, 1, &p, &Valley),
        Err(DebrisError::CollisionBudget)
    );
}

struct Decks;
fn sample(y: f32, id: u32) -> FloorSample {
    FloorSample {
        y,
        normal: [0.0, 1.0, 0.0],
        kind: FloorKind::Surface,
        layer: 0,
        hit_id: FloorHitId::Triangle(id),
        rule: FloorRule::SurfaceInReach,
    }
}
impl FloorQuery for Decks {
    fn floor_under(&self, _: [f32; 2], y: f32) -> Option<FloorSample> {
        if y >= 2.0 {
            Some(sample(2.0, 2))
        } else if y >= 0.0 {
            Some(sample(0.0, 0))
        } else {
            None
        }
    }
    fn raw_ground(&self, _: [f32; 2]) -> Option<FloorSample> {
        Some(sample(-3.0, 3))
    }
    fn nearest_floor(&self, _: [f32; 2], y: f32) -> Option<FloorSample> {
        Some(sample(if y > 1.0 { 2.0 } else { 0.0 }, 0))
    }
    fn rest_floor(&self, _: [f32; 2], _: f32, clearance: f32) -> Option<FloorSample> {
        Some(sample(if clearance > 1.0 { 0.0 } else { 2.0 }, 0))
    }
    fn ceiling_over(&self, _: [f32; 2], _: f32) -> Option<f32> {
        Some(3.0)
    }
    fn layer_of_point(&self, _: [f32; 3]) -> u32 {
        0
    }
}
#[test]
fn fast_descent_keeps_upper_deck_and_rest_checks_full_clearance() {
    let adapter = FloorQueryAdapter {
        query: &Decks,
        rule: GroundRule::Layered,
        recovery_above: 0.0,
        sweep: |rule, from, to, budget| {
            regia_phys_core::debris::FlatFloor::at(if rule == GroundRule::RawGrid { -3.0 } else { 2.0 })
                .sweep(from, to, budget)
        },
    };
    assert!(adapter.floor_at(Vec3::new(0.0, -10.0, 0.0)).is_none());
    let p = tick_replay_at(
        ID,
        0,
        Vec3::new(0.0, 3.0, 0.0),
        1,
        &params(Vec3::new(0.0, -20.0, 0.0)),
        &adapter,
    )
    .expect("valid fixture");
    assert_eq!(p.position.y, 2.0);
    assert_eq!(adapter.rest_floor(0.0, 0.0, 2.0, 0.75), Some(0.0));
    let raw = FloorQueryAdapter {
        rule: GroundRule::RawGrid,
        ..adapter
    };
    assert_eq!(raw.floor_at(Vec3::ZERO).expect("valid fixture").height, -3.0);
    assert_eq!(raw.rest_floor(0.0, 0.0, 2.0, 0.75), Some(-3.0));
    let p = tick_replay_at(
        ID,
        0,
        Vec3::new(0.0, 3.0, 0.0),
        1,
        &params(Vec3::new(0.0, -20.0, 0.0)),
        &raw,
    )
    .expect("valid fixture");
    assert_eq!(p.position.y, -3.0);
}
#[test]
fn tangent_motion_does_not_count_as_impact() {
    let out = tick_replay_at(
        ID,
        0,
        Vec3::ZERO,
        1,
        &params(Vec3::X),
        &regia_phys_core::debris::FlatFloor::at(0.0),
    )
    .expect("valid fixture");
    assert_eq!(out.landed, None);
    assert_eq!(out.position, Vec3::X);
}
#[test]
fn invalid_and_overflow_inputs_are_typed_errors() {
    let floor = regia_phys_core::debris::FlatFloor::at(0.0);
    let p = params(Vec3::new(f32::MAX, 0.0, 0.0));
    assert_eq!(
        tick_replay_at(ID, 0, Vec3::new(f32::MAX, 1.0, 0.0), 1, &p, &floor),
        Err(DebrisError::Overflow)
    );
    let mut p = params(Vec3::ZERO);
    p.gravity.y = f32::NAN;
    assert_eq!(
        tick_replay_at(ID, 0, Vec3::ZERO, 1, &p, &floor),
        Err(DebrisError::InvalidInput)
    );
    p = params(Vec3::ZERO);
    let invalid = regia_phys_core::debris::FlatFloor::at(f32::INFINITY);
    assert_eq!(
        tick_replay_at(ID, 0, Vec3::ZERO, 1, &p, &invalid),
        Err(DebrisError::InvalidInput)
    );
    let invalid = PlaneFloor {
        point: Vec3::ZERO,
        normal: Vec3::new(0.0, 2.0, 0.0),
    };
    assert_eq!(
        tick_replay_at(ID, 0, Vec3::ZERO, 1, &p, &invalid),
        Err(DebrisError::InvalidInput)
    );
    p.bounce_rule =
        regia_phys_core::debris::replay::BounceRule::Custom(|_, _, _| Vec3::new(f32::INFINITY, 0.0, 0.0));
    p.throw.y = -2.0;
    assert_eq!(
        tick_replay_at(ID, 0, Vec3::Y, 1, &p, &floor),
        Err(DebrisError::Overflow)
    );
}
#[test]
fn replay_and_sweep_work_are_bounded_even_over_voids() {
    let mut p = params(Vec3::ZERO);
    p.limits.max_ticks = 2;
    assert_eq!(
        tick_replay_at(ID, 0, Vec3::Y, u32::MAX, &p, &|_: Vec3| None),
        Err(DebrisError::TickBudget)
    );
    assert_eq!(
        tick_replay_at(ID, 0, Vec3::Y, 1, &p, &|_: Vec3| None),
        Err(DebrisError::UnsupportedSweep)
    );
    assert_eq!(
        ridge().sweep(Vec3::new(0.0, 1.0, 0.25), Vec3::new(2.0, 1.0, 0.25), 0),
        Err(DebrisError::CollisionBudget)
    );
}
#[test]
fn coherent_slope_reflection_is_independent_of_legacy_fixture() {
    // Construct the reference unit normal in f64 before rounding each component to f32,
    // independently of the f32 vector-normalization path used by terrain queries.
    let length = libm::sqrt(0.35_f64 * 0.35 + 1.0 + 0.2 * 0.2);
    let normal = Vec3::new(
        (-0.35 / length) as f32,
        (1.0 / length) as f32,
        (0.2 / length) as f32,
    );
    let plane = PlaneFloor {
        point: Vec3::new(0.0, 0.5, 0.0),
        normal,
    };
    let incoming = Vec3::new(0.0, -4.0, 0.0);
    let out =
        tick_replay_at(ID, 0, Vec3::new(0.0, 1.5, 0.0), 1, &params(incoming), &plane).expect("valid fixture");
    assert_eq!(out.position.y, 0.5);
    let denominator = 1.0 + 0.35 * 0.35 + 0.2 * 0.2;
    let expected = Vec3::new(
        -8.0 * 0.35 / denominator,
        -4.0 + 8.0 / denominator,
        8.0 * 0.2 / denominator,
    );
    assert!((out.velocity - expected).length() < 1e-5);
    assert!(
        (out.velocity.dot(plane.normal) + incoming.dot(plane.normal)).abs() < 1e-6,
        "normal={:?}, n2={}, velocity={:?}, delta={}",
        plane.normal,
        plane.normal.length_squared(),
        out.velocity,
        out.velocity.dot(plane.normal) + incoming.dot(plane.normal)
    );
    assert!((out.velocity.length_squared() - incoming.length_squared()).abs() < 1e-5);
}

#[cfg(feature = "fp-test-hooks")]
#[test]
fn strict_entry_resets_poison_separately_for_each_api() {
    use regia_phys_core::debris::replay::{DebrisState, tick_replay_at_mode};
    use regia_phys_core::det_math::Mode;
    use regia_phys_core::fpu::{ensure_default_fp_env, set_flush_to_zero_for_tests};
    let tiny = f32::from_bits(0x00400000);
    let p = params(Vec3::new(tiny, 0.0, 0.0));
    let floor = regia_phys_core::debris::FlatFloor::at(0.0);
    set_flush_to_zero_for_tests();
    let direct = tick_replay_at(ID, 0, Vec3::Y, 1, &p, &floor).expect("valid fixture");
    set_flush_to_zero_for_tests();
    let strict = tick_replay_at_mode(Mode::Strict, ID, 0, Vec3::Y, 1, &p, &floor).expect("valid fixture");
    let mut state = DebrisState::new();
    state.spawn(ID, Vec3::Y, 1, 10);
    state.advance(Mode::Strict);
    set_flush_to_zero_for_tests();
    let saved = state
        .piece_at(ID, 0, &p, &floor)
        .expect("valid fixture")
        .expect("valid fixture");
    set_flush_to_zero_for_tests();
    let all = state
        .evaluate_all(Mode::Strict, &p, &floor)
        .expect("valid fixture");
    set_flush_to_zero_for_tests();
    let fast = tick_replay_at_mode(Mode::Fast, ID, 0, Vec3::Y, 1, &p, &floor).expect("valid fixture");
    ensure_default_fp_env();
    assert_eq!(direct.position.x.to_bits(), tiny.to_bits());
    assert_eq!(direct, strict);
    assert_eq!(direct, saved);
    assert_eq!(direct, all[0].2);
    assert!(fast.position.x.is_finite());
    #[cfg(target_arch = "x86_64")]
    assert_eq!(fast.position.x.to_bits(), 0);
    let ieee_fast = tick_replay_at_mode(Mode::Fast, ID, 0, Vec3::Y, 1, &p, &floor).expect("valid fixture");
    assert_eq!(ieee_fast, direct);
}

#[test]
fn replay_is_explicitly_euler_and_not_a_continuous_arc() {
    let mut p = params(Vec3::ZERO);
    p.gravity = Vec3::new(0.0, -2.0, 0.0);
    p.rest_rule = RestRule::BounceCount { max_bounces: 99 };
    let out = tick_replay_at(
        ID,
        0,
        Vec3::Y,
        1,
        &p,
        &regia_phys_core::debris::FlatFloor::at(0.0),
    )
    .expect("valid fixture");
    // Euler applies all gravity first: v=-2, impact at half a tick, rebound for half a tick.
    assert_eq!(out.position, Vec3::Y);
    assert_eq!(out.velocity, Vec3::new(0.0, 2.0, 0.0));
}

#[test]
fn grid_holes_and_unsupported_interpolation_are_explicit() {
    let mut grid = ridge();
    grid.set_cell_hole(0, 0, true);
    let from = Vec3::new(0.25, 1.0, 0.25);
    let to = Vec3::new(0.25, -1.0, 0.25);
    assert!(grid.floor_at(from).is_none());
    assert!(grid.sweep(from, to, 32).expect("valid fixture").is_none());
    let bilinear = HeightGrid::new(
        *grid.frame(),
        HeightInterp::Bilinear,
        3,
        2,
        grid.raw_samples().to_vec(),
    )
    .expect("valid fixture");
    assert_eq!(bilinear.sweep(from, to, 32), Err(DebrisError::UnsupportedSweep));
}

#[test]
fn layered_start_recovery_uses_explicit_upward_band() {
    let adapter = FloorQueryAdapter {
        query: &Decks,
        rule: GroundRule::Layered,
        recovery_above: 0.5,
        sweep: |rule, from, to, budget| {
            regia_phys_core::debris::FlatFloor::at(if rule == GroundRule::RawGrid { -3.0 } else { 2.0 })
                .sweep(from, to, budget)
        },
    };
    let out = tick_replay_at(ID, 0, Vec3::new(0.0, 1.75, 0.0), 1, &params(Vec3::ZERO), &adapter)
        .expect("valid fixture");
    assert_eq!(out.position.y, 2.0);
    let disabled = FloorQueryAdapter {
        recovery_above: 0.0,
        ..adapter
    };
    let out = tick_replay_at(
        ID,
        0,
        Vec3::new(0.0, 1.75, 0.0),
        1,
        &params(Vec3::ZERO),
        &disabled,
    )
    .expect("valid fixture");
    assert_eq!(out.position.y, 1.75);
}

#[test]
fn grid_extrapolation_never_silently_becomes_a_clear_segment() {
    let grid = ridge();
    assert_eq!(
        grid.sweep(Vec3::new(-1.0, 1.0, 0.25), Vec3::new(-1.0, -1.0, 0.25), 32),
        Err(DebrisError::UnsupportedSweep)
    );
}

#[test]
fn finite_tumble_overflow_is_rejected() {
    let mut p = params(Vec3::ZERO);
    p.tumble_rate = f32::MAX;
    assert_eq!(
        tick_replay_at(
            ID,
            0,
            Vec3::Y,
            2,
            &p,
            &regia_phys_core::debris::FlatFloor::at(0.0)
        ),
        Err(DebrisError::Overflow)
    );
}

#[test]
fn real_layered_query_preserves_bridge_holes_and_raw_grid() {
    use regia_phys_core::geom::tris::{LayeredGroundParams, StaticTriSet};
    use regia_phys_core::query::layered::LayeredGround;
    let grid = HeightGrid::new(
        GridFrame::default(),
        HeightInterp::two_triangle(Diagonal::Rising),
        5,
        5,
        vec![0.0; 25],
    )
    .expect("valid fixture");
    let surfaces = StaticTriSet::new(
        &[
            [[0.0, 2.0, 0.0], [1.0, 2.0, 1.0], [1.0, 2.0, 0.0]],
            [[0.0, 2.0, 0.0], [0.0, 2.0, 1.0], [1.0, 2.0, 1.0]],
        ],
        &[vec![[3.0, 3.0], [4.0, 3.0], [4.0, 4.0], [3.0, 4.0]]],
    )
    .expect("valid fixture");
    let ground = LayeredGround::new(
        &grid,
        Some(&surfaces),
        LayeredGroundParams {
            step_up: 0.0,
            ..LayeredGroundParams::default()
        },
    );
    let adapter = FloorQueryAdapter {
        query: &ground,
        rule: GroundRule::Layered,
        recovery_above: 0.0,
        sweep: |rule, from: Vec3, to: Vec3, budget| {
            if from.x != to.x || from.z != to.z {
                return Err(DebrisError::UnsupportedSweep);
            }
            match ground.floor_with_rule([from.x, from.z], from.y, rule) {
                Some(s) => regia_phys_core::debris::FlatFloor::at(s.y).sweep(from, to, budget),
                None => Ok(None),
            }
        },
    };
    let launch = params(Vec3::new(0.0, -20.0, 0.0));
    let upper =
        tick_replay_at(ID, 0, Vec3::new(0.25, 3.0, 0.25), 1, &launch, &adapter).expect("valid fixture");
    assert_eq!(upper.position.y, 2.0);
    let lower =
        tick_replay_at(ID, 0, Vec3::new(0.25, 1.0, 0.25), 1, &launch, &adapter).expect("valid fixture");
    assert_eq!(lower.position.y, 0.0);
    let hole = tick_replay_at(ID, 0, Vec3::new(3.5, 1.0, 3.5), 1, &launch, &adapter).expect("valid fixture");
    assert_eq!(hole.landed, None);
    assert_eq!(hole.position.y, -19.0);
    let raw = FloorQueryAdapter {
        rule: GroundRule::RawGrid,
        ..adapter
    };
    let raw_hole = tick_replay_at(ID, 0, Vec3::new(3.5, 1.0, 3.5), 1, &launch, &raw).expect("valid fixture");
    assert_eq!(raw_hole.position.y, 0.0);
}

#[test]
fn adapter_reads_active_displacement_for_start_support() {
    use regia_phys_core::field::{DisplacementField, DisplacementWave, FrontCut, ProfileFn, WaveProfile};
    use regia_phys_core::geom::height::DisplacedGrid;
    use regia_phys_core::geom::tris::LayeredGroundParams;
    use regia_phys_core::query::layered::LayeredGround;
    let grid = HeightGrid::new(
        GridFrame::default(),
        HeightInterp::two_triangle(Diagonal::Rising),
        3,
        3,
        vec![0.0; 9],
    )
    .expect("valid fixture");
    let wave = DisplacementWave {
        centre: [1.0, 1.0],
        dir: Some([1.0, 0.0]),
        radius: 10.0,
        max_height: 2.0,
        ramp_up: 1.0,
        ramp_down: 1.0,
        life: 10.0,
        speed: 0.0,
        front_cut: FrontCut::Round,
        profile: WaveProfile::Custom(ProfileFn(|_| 1.0)),
        ..DisplacementWave::default()
    };
    let field = DisplacementField::new(60, 60, vec![wave]);
    let displaced = DisplacedGrid {
        grid: &grid,
        field: &field,
    };
    let ground = LayeredGround::new(&displaced, None, LayeredGroundParams::default());
    let adapter = FloorQueryAdapter {
        query: &ground,
        rule: GroundRule::Layered,
        recovery_above: 0.0,
        sweep: |_, from, to, budget| regia_phys_core::debris::FlatFloor::at(2.0).sweep(from, to, budget),
    };
    let out = tick_replay_at(ID, 0, Vec3::new(1.0, 0.0, 1.0), 1, &params(Vec3::ZERO), &adapter)
        .expect("valid fixture");
    assert_eq!(out.position.y, 2.0);
}

#[test]
fn flat_sweep_rejects_tilted_legacy_normal() {
    let floor = regia_phys_core::debris::FlatFloor {
        height: 0.0,
        normal: Vec3::new(-1.0, 1.0, 0.0).normalize(),
    };
    assert_eq!(floor.sweep(Vec3::Y, -Vec3::Y, 1), Err(DebrisError::InvalidInput));
}

#[test]
fn parameter_domain_rejects_negative_coefficients_and_invalid_tick_controls() {
    use regia_phys_core::debris::replay::BounceRule;
    let floor = regia_phys_core::debris::FlatFloor::at(0.0);
    let base = params(Vec3::ZERO);
    let mut invalid = vec![
        DebrisParams {
            restitution: -1.0,
            ..base
        },
        DebrisParams {
            rest_speed: -1.0,
            ..base
        },
        DebrisParams {
            spread: -Vec3::X,
            ..base
        },
        DebrisParams { tick_hz: 0, ..base },
        DebrisParams {
            bounce_rule: BounceRule::Split { tangential: -1.0 },
            ..base
        },
        DebrisParams {
            rest_rule: RestRule::EnergyThreshold { min_energy: -1.0 },
            ..base
        },
    ];
    let mut tolerance = base;
    tolerance.limits.normal_tolerance = 1.0;
    invalid.push(tolerance);
    for p in invalid {
        assert_eq!(
            tick_replay_at(ID, 0, Vec3::Y, 1, &p, &floor),
            Err(DebrisError::InvalidInput)
        );
    }
    let p = params(Vec3::new(f32::MAX, 0.0, 0.0));
    assert_eq!(
        tick_replay_at(ID, 0, Vec3::Y, 0, &p, &floor),
        Err(DebrisError::Overflow)
    );
}

#[test]
fn rest_selection_cannot_drop_a_swept_hit_to_a_lower_deck() {
    struct DecksWithRoundoff;
    impl DebrisFloor for DecksWithRoundoff {
        fn floor_at(&self, pos: Vec3) -> Option<regia_phys_core::debris::floor::DebrisFloorSample> {
            Some(regia_phys_core::debris::floor::DebrisFloorSample {
                height: if pos.y >= 0.2 { 0.2 } else { -1.0 },
                normal: Vec3::Y,
            })
        }
        fn sweep(&self, from: Vec3, to: Vec3, budget: u32) -> Result<Option<DebrisHit>, DebrisError> {
            regia_phys_core::debris::FlatFloor::at(0.2).sweep(from, to, budget)
        }
    }
    let hit = DecksWithRoundoff
        .sweep(Vec3::Y, Vec3::new(0.0, -2.0, 0.0), 1)
        .expect("finite sweep")
        .expect("upper deck");
    assert!(hit.position.y < 0.2, "fixture must round below the upper deck");
    let out = tick_replay_at(
        ID,
        0,
        Vec3::Y,
        1,
        &params(Vec3::new(0.0, -3.0, 0.0)),
        &DecksWithRoundoff,
    )
    .expect("finite upper-deck hit");
    assert_eq!(out.landed, Some(1));
    assert!(
        (out.position.y - 0.2).abs() < 1e-6,
        "dropped to {}",
        out.position.y
    );
}

#[test]
fn drag_cutoff_preserves_equal_and_unordered_comparisons() {
    use regia_phys_core::debris::{QuadraticDragParams, step_ballistic_velocity};
    for (min_speed, expected) in [(2.0, 1.0), (1.0, 0.5), (f32::NAN, 0.5)] {
        let drag = QuadraticDragParams {
            drag_per_m: 0.5,
            ref_air: 1.0,
            min_speed,
        };
        assert_eq!(
            step_ballistic_velocity([1.0, 0.0, 0.0], 0.0, 1.0, drag, 1.0),
            [expected, 0.0, 0.0]
        );
    }
}
