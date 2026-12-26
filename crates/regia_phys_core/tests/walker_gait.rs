// SPDX-License-Identifier: MPL-2.0
//! Integration and acceptance tests for `regia_phys_core::gait` (ADR-15581):
//!
//! - Six-leg alternating tripod cruise, stance invariance, and positive static stability margin.
//! - Sloped ramps: body height, least-squares foot-plane pitch and roll, and attitude quaternion.
//! - Second-order spring-damper attitude tracking, locomotion lean, and leapfrog integration.
//! - Obstacle step-over: chord obstacle probing lifts swinging feet cleanly above curbs (with
//!   disabled-clearance control).
//! - Steep cliffs and voids: body slope blocking, ring foothold search, and hanging feet.
//! - Multi-level `FloorQuery` / `LayeredGround`: bridge deck vs under-bridge layer isolation,
//!   ceiling headroom rejection, and stepping onto static/kinematic body obstacles.
//! - Stomp and foot contacts through `DiscPushSolver` `DiscRole::Foot` (ADR-14454): same-layer
//!   push, touchdown stomps, layer isolation, airborne pass-over, hull crush, and `TickEvents`.
//! - Driven mode, teleport replants, idle settling, turn-in-place stepping without slide, speed-
//!   switched pattern blending, jump/airborne/fall-drag, performance scaling, `FootholdHook`,
//!   `DetState` snapshot round-trip, hostile decode refusal, atomic validation, and multi-provider
//!   Strict == Fast determinism.

#![expect(clippy::unwrap_used, clippy::expect_used)]

use regia_phys_core::arena::EntityId;
use regia_phys_core::body::BodyType;
use regia_phys_core::collide::response::{DiscBody, DiscFloorRule, DiscPushParams, DiscPushSolver, DiscRole};
use regia_phys_core::det_math::{DetMath, LibmBare, Mode, PinnedLibm, PortableTrig};
use regia_phys_core::event::{EventKind, EventSource, TickEvents};
use regia_phys_core::float::det_max;
use regia_phys_core::gait::{
    ClosureGround, DISC_FEATURE_FOOT_CONTACT, DISC_FEATURE_FOOT_STOMP, FlatGround, FloorQueryGround,
    FloorQueryMode, FootDiscMode, FootEventKind, FootMode, FootPushFeedback, FootholdCheckArgs, FootholdHook,
    ForwardAxis, GaitError, GaitGroundHit, GaitMode, GaitPattern, GaitPatternSet, GaitPosture,
    HeightFnGround, IntegrationRule, LayeredGaitGround, WalkerBody, WalkerGaitParams, WalkerGaitState,
    WalkerGaitStepper, WalkerInput, build_foot_discs, foot_disc_id, leg_array, push_gait_disc_events,
    resolve_foot_contacts,
};
use regia_phys_core::geom::height::{GridFrame, HeightGrid, HeightInterp};
use regia_phys_core::geom::shape::Shape;
use regia_phys_core::geom::tris::{LayeredGroundParams, StaticTriSet};
use regia_phys_core::hash::StateHash;
use regia_phys_core::linalg::{Quaternion, Transform, Vec3};
use regia_phys_core::query::floor::{FloorBodyPolicy, FloorHitId, FloorKind};
use regia_phys_core::query::layered::LayeredGround;
use regia_phys_core::query::unified::{BodyEntry, SliceBodyBackend};
use regia_phys_core::state::{DetReadLimits, DetReader, DetState, DetWriter};

const DT: f32 = 1.0 / 60.0;

fn id(index: u32) -> EntityId {
    EntityId { index, generation: 1 }
}

fn flat_grid(y: f32) -> HeightGrid {
    let cols = 17;
    let rows = 17;
    let frame = GridFrame {
        origin: [-32.0, -32.0],
        spacing: 4.0,
        mirror_x: false,
        height_scale: regia_phys_core::geom::height::Scale::IDENTITY,
        ..GridFrame::default()
    };
    HeightGrid::new(frame, HeightInterp::Bilinear, cols, rows, vec![y; cols * rows]).expect("grid")
}

fn quad(y: f32, x0: f32, x1: f32, z0: f32, z1: f32) -> [[[f32; 3]; 3]; 2] {
    [
        [[x0, y, z0], [x1, y, z1], [x1, y, z0]],
        [[x0, y, z0], [x0, y, z1], [x1, y, z1]],
    ]
}

#[test]
fn six_leg_tripod_cruises_on_flat_ground_with_alternating_stance_and_positive_stability() {
    let params = WalkerGaitParams::regia_hexapod();
    let stepper = WalkerGaitStepper::strict(PinnedLibm);
    let ground = FlatGround::ZERO;
    let mut state = stepper
        .at_rest(&params, [0.0, params.clearance, 0.0], 0.0, &ground)
        .unwrap();
    assert_eq!(state.leg_count(), 6);
    assert_eq!(state.planted_mask(), 0b11_1111);
    assert!(state.stability_margin > 0.5);

    let input = WalkerInput {
        forward: 1.0,
        ..WalkerInput::default()
    };
    let mut liftoffs = 0u32;
    let mut touchdowns = 0u32;
    let mut min_planted = 6u32;
    for _ in 0..120 {
        let report = stepper.step(&params, &mut state, input, DT, &ground).unwrap();
        let planted = state.planted_mask().count_ones();
        min_planted = min_planted.min(planted);
        assert!(
            state.stability_margin > 0.0,
            "hexapod tripod must remain statically stable: margin {}",
            state.stability_margin
        );
        for ev in report.events() {
            if ev.kind == FootEventKind::LiftOff {
                liftoffs += 1;
            } else if ev.is_touchdown() {
                touchdowns += 1;
            }
        }
    }
    assert!(
        min_planted >= 3,
        "at least three feet stay planted; saw {min_planted}"
    );
    assert!(
        state.position[2] < -9.0,
        "expected cruise along -Z; pos {:?}",
        state.position
    );
    assert!((state.position[1] - params.clearance).abs() < 1.0e-4);
    assert_eq!(state.attitude, [0.0, 0.0, 0.0, 1.0]);
    assert!(
        liftoffs >= 6 && touchdowns >= 6,
        "liftoffs={liftoffs}, touchdowns={touchdowns}"
    );
    assert_eq!(state.refused, 0);
    assert_eq!(state.forced_steps, 0);
}

#[test]
fn body_height_and_tilt_follow_sloped_ramp_from_feet() {
    let mut params = WalkerGaitParams::regia_hexapod();
    params.posture.attitude_weight = 1.0;
    params.posture.height_tau = 0.0;
    params.posture.attitude_tau = 0.0;
    params.posture.height_slew = f32::INFINITY;
    params.posture.max_pitch = 0.7;
    params.posture.max_roll = 0.7;

    // Slope rises +0.25 m per meter along forward (-Z) and +0.15 m per meter along right (+X).
    let slope_fwd = 0.25_f32;
    let slope_right = 0.15_f32;
    let ground = ClosureGround(|x: f32, z: f32, _exp: f32, _band: f32| {
        let y = slope_right * x + slope_fwd * (-z);
        let n = [-slope_right, 1.0, slope_fwd];
        Some(GaitGroundHit::terrain(y, n))
    });

    let stepper = WalkerGaitStepper::strict(PinnedLibm);
    let mut state = stepper
        .at_rest(&params, [0.0, params.clearance, 0.0], 0.0, &ground)
        .unwrap();
    let expected_pitch = DetMath::atan2(&PinnedLibm, slope_fwd, 1.0);
    let (_, cos_p) = DetMath::sin_cos(&PinnedLibm, expected_pitch);
    let expected_roll = DetMath::atan2(&PinnedLibm, slope_right * cos_p, 1.0);
    assert!(
        (state.pitch - expected_pitch).abs() < 1.0e-3,
        "pitch {} vs expected {expected_pitch}",
        state.pitch
    );
    assert!(
        (state.roll - expected_roll).abs() < 1.0e-3,
        "roll {} vs expected {expected_roll}",
        state.roll
    );
    assert_ne!(state.attitude, [0.0, 0.0, 0.0, 1.0]);

    let start_y = state.position[1];
    let input = WalkerInput {
        forward: 1.0,
        ..WalkerInput::default()
    };
    for _ in 0..90 {
        stepper.step(&params, &mut state, input, DT, &ground).unwrap();
    }
    let expected_floor = slope_right * state.position[0] + slope_fwd * (-state.position[2]);
    assert!(
        state.position[1] > start_y + 1.5,
        "body climbed ramp: start={start_y}, now={}",
        state.position[1]
    );
    assert!(
        (state.position[1] - (expected_floor + params.clearance)).abs() < 0.25,
        "body y {} tracks floor+clearance {}",
        state.position[1],
        expected_floor + params.clearance
    );
    assert!(
        (state.pitch - expected_pitch).abs() < 0.03,
        "pitch stayed aligned with ramp: {} vs {expected_pitch}",
        state.pitch
    );
}

#[test]
fn second_order_spring_attitude_and_locomotion_lean_track_commands() {
    let mut params = WalkerGaitParams::regia_hexapod();
    params.motion.integration = IntegrationRule::Leapfrog;
    params.motion.yaw_accel = 5.0;
    params.motion.yaw_damp = 8.0;
    params.posture = GaitPosture {
        attitude_weight: 0.0,
        pitch_thrust: 0.12,
        pitch_aim: 0.2,
        roll_strafe: 0.1,
        attitude_spring_stiffness: 15.0,
        attitude_spring_damping: 8.0,
        max_angular_rate: 12.0,
        ..GaitPosture::UPRIGHT
    };

    let stepper = WalkerGaitStepper::strict(PinnedLibm);
    let ground = FlatGround::ZERO;
    let mut state = stepper
        .at_rest(&params, [0.0, params.clearance, 0.0], 0.0, &ground)
        .unwrap();

    let cmd = WalkerInput {
        forward: 1.0,
        strafe: 1.0,
        aim: 0.5,
        ..WalkerInput::default()
    };
    for _ in 0..90 {
        stepper.step(&params, &mut state, cmd, DT, &ground).unwrap();
        assert!(state.pitch_rate.abs() <= params.posture.max_angular_rate + 1.0e-5);
        assert!(state.roll_rate.abs() <= params.posture.max_angular_rate + 1.0e-5);
    }
    let expected_pitch = 0.12 + 0.5 * 0.2;
    assert!(
        (state.pitch - expected_pitch).abs() < 0.02,
        "spring pitch {} vs {expected_pitch}",
        state.pitch
    );
    assert!(
        (state.roll - 0.1).abs() < 0.02,
        "spring roll {} vs 0.1",
        state.roll
    );

    // Releasing commands damps back near level.
    for _ in 0..120 {
        stepper
            .step(&params, &mut state, WalkerInput::default(), DT, &ground)
            .unwrap();
    }
    assert!(state.pitch.abs() < 0.02, "pitch damped back: {}", state.pitch);
    assert!(state.roll.abs() < 0.02, "roll damped back: {}", state.roll);
}

#[test]
fn stepping_over_curb_obstacle_lifts_swing_arc_above_peak() {
    // A 0.45 m tall curb spanning z in [-4.0, -3.2], flat elsewhere.
    let curb_h = 0.45_f32;
    let curb = HeightFnGround(
        |_x: f32, z: f32| {
            if (-4.0..=-3.2).contains(&z) { curb_h } else { 0.0 }
        },
    );

    let run = |obstacle_clearance: f32, probes: u8| -> (f32, [f32; 3]) {
        let mut params = WalkerGaitParams::regia_hexapod();
        params.swing_lift = 0.15;
        params.max_step_height = 0.8;
        params.max_slope = 2.0;
        params.obstacle_clearance = obstacle_clearance;
        params.obstacle_probe_samples = probes;
        params.motion.block_steep_body = false;

        let stepper = WalkerGaitStepper::strict(PinnedLibm);
        let mut state = stepper
            .at_rest(&params, [0.0, params.clearance, 0.0], 0.0, &curb)
            .unwrap();
        let input = WalkerInput {
            forward: 0.7,
            ..WalkerInput::default()
        };
        let mut max_swing_y_over_curb = 0.0_f32;
        for _ in 0..150 {
            stepper.step(&params, &mut state, input, DT, &curb).unwrap();
            for foot in state.feet() {
                if !foot.planted && (-4.0..=-3.2).contains(&foot.position[2]) {
                    max_swing_y_over_curb = det_max(max_swing_y_over_curb, foot.position[1]);
                }
            }
        }
        (max_swing_y_over_curb, state.position)
    };

    // Control (obstacle clearance off): swinging feet only lift by base swing_lift (0.15 m).
    let (without_clearance, _) = run(0.0, 0);
    // With obstacle clearance enabled (0.25 m, 5 chord probes): swinging feet clear curb_h + 0.25 = 0.70 m.
    let (with_clearance, end_pos) = run(0.25, 5);
    assert!(
        end_pos[2] < -6.0,
        "walker crossed past the curb; end_pos={end_pos:?}"
    );
    assert!(
        with_clearance >= curb_h + 0.20,
        "expected swinging feet to clear curb ({curb_h} + 0.25), got {with_clearance} (without={without_clearance})"
    );
    assert!(
        with_clearance > without_clearance + 0.15,
        "obstacle clearance must lift higher than disabled control: with={with_clearance}, without={without_clearance}"
    );
}

#[test]
fn steep_cliff_blocks_body_and_void_hangs_unsupported_foot() {
    let mut params = WalkerGaitParams::regia_hexapod();
    params.max_slope = 0.6;
    params.max_step_height = 0.8;
    params.motion.block_steep_body = true;

    // Sheer 5 m cliff wall for z < -2.0, plus an open void on the right side for x > 1.0.
    let cliff_and_void = ClosureGround(|x: f32, z: f32, _exp: f32, _band: f32| {
        if x > 1.0 {
            return None;
        }
        if z < -2.0 {
            Some(GaitGroundHit::terrain(5.0, [0.0, 0.2, 0.98]))
        } else {
            Some(GaitGroundHit::terrain(0.0, [0.0, 1.0, 0.0]))
        }
    });

    let stepper = WalkerGaitStepper::strict(PinnedLibm);
    let mut state = stepper
        .at_rest(&params, [0.0, params.clearance, 0.0], 0.0, &cliff_and_void)
        .unwrap();
    // Right-side feet at x = +1.35/+1.55 sit over the void; foothold search either finds x <= 1.0
    // or hangs.
    let input = WalkerInput {
        forward: 1.0,
        ..WalkerInput::default()
    };
    for _ in 0..90 {
        stepper
            .step(&params, &mut state, input, DT, &cliff_and_void)
            .unwrap();
    }
    assert!(
        state.position[2] >= -2.1,
        "steep cliff blocked body advance; z={}",
        state.position[2]
    );

    // Pure void on right with foothold search disabled forces right-side feet to hang.
    let mut no_search = params;
    no_search.foothold_candidates = 0;
    let hanging_state = stepper
        .at_rest(&no_search, [0.0, no_search.clearance, 0.0], 0.0, &cliff_and_void)
        .unwrap();
    assert_eq!(hanging_state.foot_modes[1], FootMode::Hanging);
    assert!(!hanging_state.feet[1].planted);
    assert!(hanging_state.refused >= 3);
}

#[test]
fn layered_ground_bridge_and_tunnel_floor_isolation() {
    let grid = flat_grid(0.0);
    let bridge_y = 6.0_f32;
    let bridge_tris = quad(bridge_y, -8.0, 8.0, -24.0, 8.0);
    let lg_params = LayeredGroundParams::default();
    let surfaces = StaticTriSet::build(&bridge_tris, &[], &[], lg_params).expect("bridge surfaces");
    let layered = LayeredGround::new(&grid, Some(&surfaces), lg_params);

    let ground_fq = FloorQueryGround::new(&layered).with_mode(FloorQueryMode::NearestFloor);
    let ground_lg = LayeredGaitGround::new(&layered, Mode::Strict);

    let mut params = WalkerGaitParams::regia_hexapod();
    params.ground_band = 2.0; // smaller than the 6 m bridge clearance

    let stepper = WalkerGaitStepper::strict(PinnedLibm);

    // Upper walker on bridge deck (y = 6.0) via FloorQueryGround.
    let mut upper = stepper
        .at_rest(&params, [0.0, bridge_y + params.clearance, 0.0], 0.0, &ground_fq)
        .unwrap();
    // Lower walker under bridge deck (y = 0.0) via LayeredGaitGround.
    let mut lower = stepper
        .at_rest(&params, [0.0, params.clearance, 0.0], 0.0, &ground_lg)
        .unwrap();

    let walk = WalkerInput {
        forward: 0.8,
        ..WalkerInput::default()
    };
    for _ in 0..90 {
        stepper.step(&params, &mut upper, walk, DT, &ground_fq).unwrap();
        stepper.step(&params, &mut lower, walk, DT, &ground_lg).unwrap();
    }

    assert!(
        (upper.position[1] - (bridge_y + params.clearance)).abs() < 0.1,
        "upper walker stayed on bridge deck: y={}",
        upper.position[1]
    );
    assert_eq!(upper.layer, 0, "upper deck is outdoor layer 0");
    assert!(
        upper
            .feet()
            .iter()
            .filter(|f| f.planted)
            .all(|f| f.kind == FloorKind::Surface),
        "upper planted feet stand on static bridge surface"
    );

    assert!(
        (lower.position[1] - params.clearance).abs() < 0.1,
        "lower walker stayed under bridge: y={}",
        lower.position[1]
    );
    assert_eq!(lower.layer, 1, "under-bridge floor is covered layer 1");
    assert!(
        lower
            .feet()
            .iter()
            .filter(|f| f.planted)
            .all(|f| f.kind == FloorKind::Terrain),
        "lower planted feet stay on terrain under the bridge"
    );

    // Low headroom rejects footholds under a low ceiling.
    let mut tall = params;
    tall.min_headroom = 8.0; // exceeds 6 m bridge clearance
    tall.foothold_candidates = 0;
    let blocked = stepper
        .at_rest(&tall, [0.0, tall.clearance, 0.0], 0.0, &ground_lg)
        .unwrap();
    assert_eq!(blocked.planted_mask(), 0, "6 m roof fails 8 m headroom check");
}

#[test]
fn layered_ground_with_body_obstacle_steps_onto_box_body() {
    let grid = flat_grid(0.0);
    let layered = LayeredGround::new(&grid, None, LayeredGroundParams::default());

    // Static raised platform body (top at y = 0.5) spanning x in [-4, 4], z in [-8, -2].
    let box_shape = Shape::cuboid(4.0, 0.25, 3.0);
    let entries = [BodyEntry {
        stable_id: 77,
        body_type: BodyType::Static,
        layer_mask: u32::MAX,
        transform: Transform {
            p: Vec3::new(0.0, 0.25, -5.0),
            q: Quaternion::IDENTITY,
        },
        shape: &box_shape,
    }];
    let backend = SliceBodyBackend(&entries);
    let ground = LayeredGaitGround::new(&layered, Mode::Strict)
        .with_bodies(&backend, FloorBodyPolicy::include_all(0.5));

    let mut params = WalkerGaitParams::regia_hexapod();
    params.max_step_height = 0.8;
    params.max_slope = 2.0;
    params.motion.block_steep_body = false;

    let stepper = WalkerGaitStepper::strict(PinnedLibm);
    let mut state = stepper
        .at_rest(&params, [0.0, params.clearance, 0.0], 0.0, &ground)
        .unwrap();
    let walk = WalkerInput {
        forward: 0.7,
        ..WalkerInput::default()
    };
    let mut stepped_on_body = false;
    for _ in 0..100 {
        stepper.step(&params, &mut state, walk, DT, &ground).unwrap();
        for f in state.feet() {
            if f.planted && f.kind == FloorKind::Body && f.hit_id == FloorHitId::Body(77) {
                assert!((f.position[1] - 0.5).abs() < 1.0e-4);
                stepped_on_body = true;
            }
        }
    }
    assert!(
        stepped_on_body,
        "walker feet must plant on FloorKind::Body obstacle"
    );
}

#[test]
fn stomp_and_foot_contacts_through_disc_push_solver_foot_role() {
    let mut params = WalkerGaitParams::regia_hexapod();
    params.contacts.foot_radius = [0.6; 16];
    params.contacts.disc_mode = FootDiscMode::PlantedAnchor;
    params.contacts.stomp_min_speed = 0.2;

    let stepper = WalkerGaitStepper::strict(PinnedLibm);
    let ground = FlatGround::ZERO;
    let walker_id = id(10);
    let mut state = stepper
        .at_rest(&params, [0.0, params.clearance, 0.0], 0.0, &ground)
        .unwrap();

    // Verify foot disc projection uses DiscRole::Foot.
    let mut discs = Vec::new();
    build_foot_discs(walker_id, &state, &params.contacts, 10, None, &mut discs);
    assert_eq!(discs.len(), 6);
    assert!(
        discs
            .iter()
            .all(|d| d.role == DiscRole::Foot && !d.airborne && d.parked)
    );

    // Place a same-layer infantry target directly in leg 0's path and another on layer 1 (isolated).
    let same_layer_foot =
        DiscBody::new(id(200), [-1.35, 0.0, -3.2], [0.0, 0.0, 0.0], 0.5).with_role(DiscRole::Foot);
    let mut other_layer_foot =
        DiscBody::new(id(201), [-1.35, 0.0, -3.2], [0.0, 0.0, 0.0], 0.5).with_role(DiscRole::Foot);
    other_layer_foot.layer = 1;
    let same_layer_hull =
        DiscBody::new(id(202), [1.35, 0.0, -4.2], [0.0, 0.0, 6.0], 0.7).with_role(DiscRole::Hull);

    let mut targets = [same_layer_foot, other_layer_foot, same_layer_hull];
    let disc_params = DiscPushParams {
        floor: DiscFloorRule::SameLayer,
        crush_foot_reach_m: 0.65,
        ..DiscPushParams::default()
    };
    let solver = DiscPushSolver::new(PinnedLibm);

    let walk = WalkerInput {
        forward: 0.75,
        ..WalkerInput::default()
    };
    let mut total_pushes = 0u32;
    let mut total_stomps = 0usize;
    let mut total_crushes = 0usize;

    for tick in 0..90u64 {
        targets[2].pos[2] += targets[2].vel[2] * DT;
        let report = stepper.step(&params, &mut state, walk, DT, &ground).unwrap();
        let res = resolve_foot_contacts(
            &solver,
            &disc_params,
            &params.contacts,
            walker_id,
            &mut state,
            report.events(),
            &mut targets,
            tick + 10,
            None,
            &mut |_, _| true,
        );
        total_pushes += res.stats.pushed;
        total_stomps += res.stomps.len();
        total_crushes += res.crush_records.len();
        for stomp in &res.stomps {
            assert_ne!(
                stomp.target_id,
                id(201),
                "different-layer target must never be stomped"
            );
        }
        let mut tick_events = TickEvents::new();
        push_gait_disc_events(&mut tick_events, &res);
        tick_events.finish();
        for ev in tick_events.events() {
            assert_eq!(ev.source, EventSource::Disc);
            assert!(
                ev.kind == EventKind::Hit || ev.kind == EventKind::ControllerContact,
                "unexpected kind {:?}",
                ev.kind
            );
            if ev.kind == EventKind::ControllerContact {
                assert_eq!(ev.feature, DISC_FEATURE_FOOT_STOMP);
            } else if ev.feature == DISC_FEATURE_FOOT_CONTACT {
                assert!(ev.record.closing_speed > 0.0);
            }
        }
    }

    // Same-layer target was displaced; different-layer target was untouched.
    assert_ne!(
        targets[0].pos, same_layer_foot.pos,
        "same-layer foot target must be pushed"
    );
    assert_eq!(
        targets[1].pos, other_layer_foot.pos,
        "layer-1 foot target must be isolated"
    );
    assert!(
        total_pushes > 0,
        "expected DiscPushSolver pushes against walker Foot discs"
    );
    assert!(
        total_stomps > 0,
        "expected at least one stomp contact on touchdown"
    );
    assert!(
        total_crushes > 0,
        "fast hull colliding with walker Foot disc should report crush"
    );
}

#[test]
fn foot_push_feedback_shift_body_and_dynamic_mode() {
    let mut params = WalkerGaitParams::regia_hexapod();
    params.contacts.disc_mode = FootDiscMode::Dynamic;
    params.contacts.feedback = FootPushFeedback::ShiftBody;
    params.contacts.foot_radius = [0.6; 16];

    let stepper = WalkerGaitStepper::strict(PinnedLibm);
    let ground = FlatGround::ZERO;
    let mut state = stepper
        .at_rest(&params, [0.0, params.clearance, 0.0], 0.0, &ground)
        .unwrap();
    let f0 = state.feet[0].position;

    // A static wreck overlapping foot 0 pushes it away and shifts the body.
    let mut targets =
        [DiscBody::new(id(50), [f0[0] + 0.3, 0.0, f0[2]], [0.0; 3], 0.5).with_role(DiscRole::Wreck)];
    let solver = DiscPushSolver::new(PinnedLibm);
    let res = resolve_foot_contacts(
        &solver,
        &DiscPushParams::default(),
        &params.contacts,
        id(1),
        &mut state,
        &[],
        &mut targets,
        10,
        None,
        &mut |_, _| true,
    );
    assert!(
        res.body_push_delta[0] < -0.05,
        "expected negative X push-back: {:?}",
        res.body_push_delta
    );
    assert!(
        state.position[0] < -0.05,
        "ShiftBody moved walker body: {:?}",
        state.position
    );
}

#[test]
fn driven_mode_follows_external_body_and_replants_on_teleport() {
    let params = WalkerGaitParams::regia_hexapod();
    let stepper = WalkerGaitStepper::strict(PinnedLibm);
    let ground = FlatGround::ZERO;

    let mut body = WalkerBody {
        position: [0.0, params.clearance, 0.0],
        yaw: 0.0,
        velocity: [0.0, 0.0, -3.0],
        ..WalkerBody::default()
    };
    let mut state = stepper.at_rest_driven(&params, body, &ground).unwrap();
    assert_eq!(state.mode, GaitMode::Driven);
    assert_eq!(state.replants, 0);

    for _ in 0..45 {
        body.position[2] += body.velocity[2] * DT;
        let report = stepper
            .step_driven(&params, &mut state, body, DT, &ground)
            .unwrap();
        assert!(!report.replanted);
        assert_eq!(state.position[0].to_bits(), body.position[0].to_bits());
        assert_eq!(state.position[2].to_bits(), body.position[2].to_bits());
        assert_eq!(state.yaw.to_bits(), body.yaw.to_bits());
    }
    assert_eq!(state.replants, 0);

    // Teleport farther than step_length triggers clean neutral replant.
    body.position[0] += params.step_length * 3.0;
    let report = stepper
        .step_driven(&params, &mut state, body, DT, &ground)
        .unwrap();
    assert!(report.replanted);
    assert_eq!(state.replants, 1);
}

#[test]
fn idle_settle_and_turn_in_place_step_without_sliding() {
    let params = WalkerGaitParams::regia_hexapod();
    let stepper = WalkerGaitStepper::strict(PinnedLibm);
    let ground = FlatGround::ZERO;
    let mut state = stepper
        .at_rest(&params, [0.0, params.clearance, 0.0], 0.0, &ground)
        .unwrap();

    // Walk briefly then stop.
    let walk = WalkerInput {
        forward: 0.8,
        ..WalkerInput::default()
    };
    for _ in 0..40 {
        stepper.step(&params, &mut state, walk, DT, &ground).unwrap();
    }
    for _ in 0..80 {
        stepper
            .step(&params, &mut state, WalkerInput::default(), DT, &ground)
            .unwrap();
    }
    assert!(state.settled, "walker should settle within ~2 settle periods");

    // Turn in place: planted feet must hold world XZ until they lift!
    let turn = WalkerInput {
        steer: 1.0,
        ..WalkerInput::default()
    };
    let mut stepped_while_turning = false;
    for _ in 0..90 {
        let prev_feet = state.feet;
        let report = stepper.step(&params, &mut state, turn, DT, &ground).unwrap();
        if !report.events().is_empty() {
            stepped_while_turning = true;
        }
        for (i, prev) in prev_feet.iter().enumerate().take(state.leg_count()) {
            if prev.planted && state.feet[i].planted {
                let dx = (state.feet[i].position[0] - prev.position[0]).abs();
                let dz = (state.feet[i].position[2] - prev.position[2]).abs();
                assert!(
                    dx == 0.0 && dz == 0.0,
                    "planted foot {i} slid while turning: dx={dx}, dz={dz}"
                );
            }
        }
    }
    assert!(stepped_while_turning, "turning in place must take turn steps");
}

#[test]
fn pattern_switching_wave_ripple_tripod_and_performance_jump() {
    let mut params = WalkerGaitParams::regia_hexapod();
    params.patterns = GaitPatternSet::hexapod_auto(1.5, 3.5, 0.25).unwrap();
    params.motion.jump_velocity = 8.0;
    params.motion.fall_drag = 0.1;

    let stepper = WalkerGaitStepper::strict(PinnedLibm);
    let ground = FlatGround::ZERO;
    let mut state = stepper
        .at_rest(&params, [0.0, params.clearance, 0.0], 0.0, &ground)
        .unwrap();
    assert_eq!(state.pattern_index, 0);

    // Ramp speed up so pattern switches wave -> ripple -> tripod.
    let mut saw_blend = false;
    let fast_walk = WalkerInput {
        forward: 1.0,
        ..WalkerInput::default()
    };
    for _ in 0..160 {
        stepper.step(&params, &mut state, fast_walk, DT, &ground).unwrap();
        saw_blend |= state.blending;
    }
    assert!(saw_blend, "expected smooth pattern blend across speed thresholds");
    assert_eq!(state.pattern_index, 2, "fast walk should reach tripod pattern");

    // Performance scaling halves speed at performance = 0.5.
    let damaged = WalkerInput {
        forward: 1.0,
        performance: 0.5,
        ..WalkerInput::default()
    };
    for _ in 0..90 {
        stepper.step(&params, &mut state, damaged, DT, &ground).unwrap();
    }
    let spd = DetMath::sqrt(
        &PinnedLibm,
        state.velocity[0] * state.velocity[0] + state.velocity[2] * state.velocity[2],
    );
    assert!((spd - 3.0).abs() < 0.15, "50% performance speed={spd}");

    // Jump launches airborne, hangs feet, and lands with nonzero landing_speed.
    let jump_cmd = WalkerInput {
        jump: true,
        ..WalkerInput::default()
    };
    let launch = stepper.step(&params, &mut state, jump_cmd, DT, &ground).unwrap();
    assert!(launch.jumped && state.airborne);
    assert_eq!(state.planted_mask(), 0);
    let mut landed = false;
    for _ in 0..150 {
        let rep = stepper
            .step(&params, &mut state, WalkerInput::default(), DT, &ground)
            .unwrap();
        if rep.landed {
            assert!(rep.landing_speed > 1.0);
            landed = true;
            break;
        }
    }
    assert!(landed && !state.airborne, "walker should land from jump");
}

#[test]
fn foothold_hook_escape_hatch_vetoes_hazard_strip() {
    fn avoid_hazard(args: &FootholdCheckArgs) -> bool {
        !(args.point[2] < -2.0 && args.point[2] > -2.8)
    }

    let mut params = WalkerGaitParams::regia_hexapod();
    params.foothold_hook = Some(FootholdHook(avoid_hazard));
    params.foothold_candidates = 32;
    params.foothold_spacing = 0.3;

    let stepper = WalkerGaitStepper::strict(PinnedLibm);
    let ground = FlatGround::ZERO;
    let mut state = stepper
        .at_rest(&params, [0.0, params.clearance, 0.0], 0.0, &ground)
        .unwrap();
    let walk = WalkerInput {
        forward: 0.6,
        ..WalkerInput::default()
    };
    for _ in 0..120 {
        stepper.step(&params, &mut state, walk, DT, &ground).unwrap();
        for f in state.feet() {
            if f.planted {
                assert!(
                    !(f.position[2] < -2.0 && f.position[2] > -2.8),
                    "planted foot entered vetoed strip: {:?}",
                    f.position
                );
            }
        }
    }
}

#[test]
fn snapshot_roundtrip_bit_identical_and_hostile_decode_refused() {
    let mut params = WalkerGaitParams::regia_hexapod();
    params.forward_axis = ForwardAxis::PosZ;
    params.patterns = GaitPatternSet::single(GaitPattern::ripple(6).unwrap());

    let stepper = WalkerGaitStepper::strict(PinnedLibm);
    let ground = HeightFnGround(|x: f32, z: f32| 0.1 * x + 0.15 * z);
    let mut straight = stepper
        .at_rest(&params, [0.0, params.clearance, 0.0], 0.2, &ground)
        .unwrap();
    let input = WalkerInput {
        forward: 0.9,
        strafe: 0.2,
        steer: 0.3,
        ..WalkerInput::default()
    };
    for _ in 0..45 {
        stepper.step(&params, &mut straight, input, DT, &ground).unwrap();
    }

    // Save params and state.
    let mut pw = DetWriter::new();
    params.save(&mut pw);
    let pbytes = pw.into_bytes().expect("save params");
    let loaded_params = WalkerGaitParams::load(
        &mut DetReader::new(&pbytes, DetReadLimits::default()).expect("params reader"),
    )
    .expect("load params");
    assert_eq!(loaded_params.state_hash(), params.state_hash());

    let mut sw = DetWriter::new();
    straight.save(&mut sw);
    let sbytes = sw.into_bytes().expect("save state");
    let mut restored =
        WalkerGaitState::load(&mut DetReader::new(&sbytes, DetReadLimits::default()).expect("state reader"))
            .expect("load state");
    assert_eq!(restored.state_hash(), straight.state_hash());

    for _ in 0..45 {
        let r1 = stepper.step(&params, &mut straight, input, DT, &ground).unwrap();
        let r2 = stepper
            .step(&loaded_params, &mut restored, input, DT, &ground)
            .unwrap();
        assert_eq!(r1.state_hash(), r2.state_hash());
    }
    assert_eq!(straight.state_hash(), restored.state_hash());
    assert_eq!(straight, restored);

    // Hostile decode checks: truncated bytes, bad leg count, and hooked params refused.
    assert!(
        WalkerGaitState::load(
            &mut DetReader::new(&sbytes[..sbytes.len() / 2], DetReadLimits::default()).unwrap()
        )
        .is_err()
    );
    let mut bad_legs = sbytes.clone();
    bad_legs[0] = 0;
    assert!(
        WalkerGaitState::load(&mut DetReader::new(&bad_legs, DetReadLimits::default()).unwrap()).is_err()
    );
    bad_legs[0] = 17;
    assert!(
        WalkerGaitState::load(&mut DetReader::new(&bad_legs, DetReadLimits::default()).unwrap()).is_err()
    );

    let mut hooked = params;
    hooked.foothold_hook = Some(FootholdHook(|_| true));
    let mut hw = DetWriter::new();
    hooked.save(&mut hw);
    let hbytes = hw.into_bytes().expect("save hooked");
    assert!(WalkerGaitParams::load(&mut DetReader::new(&hbytes, DetReadLimits::default()).unwrap()).is_err());
}

#[test]
fn validation_refuses_bad_settings_inputs_and_step_too_large_atomically() {
    let params = WalkerGaitParams::regia_hexapod();
    let stepper = WalkerGaitStepper::strict(PinnedLibm);
    let ground = FlatGround::ZERO;
    let mut state = stepper
        .at_rest(&params, [0.0, params.clearance, 0.0], 0.0, &ground)
        .unwrap();
    let snapshot = state;

    let mut bad_settings = params;
    bad_settings.step_length = 0.0;
    assert_eq!(
        stepper.step(&bad_settings, &mut state, WalkerInput::default(), DT, &ground),
        Err(GaitError::Settings)
    );
    assert_eq!(state, snapshot);

    let bad_input = WalkerInput {
        forward: f32::NAN,
        ..WalkerInput::default()
    };
    assert_eq!(
        stepper.step(&params, &mut state, bad_input, DT, &ground),
        Err(GaitError::Input)
    );
    assert_eq!(state, snapshot);

    // Step too large (> 1 stance period at full speed): refused atomically.
    let fast_input = WalkerInput {
        forward: 1.0,
        ..WalkerInput::default()
    };
    assert_eq!(
        stepper.step(&params, &mut state, fast_input, 2.0, &ground),
        Err(GaitError::StepTooLarge)
    );
    assert_eq!(state, snapshot);
}

#[test]
fn all_math_providers_match_strict_and_fast() {
    fn run_provider<M: DetMath + Copy>(math: M, mode: Mode) -> u64 {
        let params = WalkerGaitParams::regia_hexapod();
        let stepper = WalkerGaitStepper::new(mode, math);
        let ground = HeightFnGround(|x: f32, z: f32| 0.12 * x - 0.18 * z);
        let mut state = stepper
            .at_rest(&params, [0.0, params.clearance, 0.0], 0.15, &ground)
            .unwrap();
        let input = WalkerInput {
            forward: 0.85,
            strafe: -0.25,
            steer: 0.4,
            ..WalkerInput::default()
        };
        for _ in 0..90 {
            stepper.step(&params, &mut state, input, DT, &ground).unwrap();
        }
        state.state_hash()
    }

    assert_eq!(
        run_provider(PinnedLibm, Mode::Strict),
        run_provider(PinnedLibm, Mode::Fast)
    );
    assert_eq!(
        run_provider(PortableTrig, Mode::Strict),
        run_provider(PortableTrig, Mode::Fast)
    );
    assert_eq!(
        run_provider(LibmBare, Mode::Strict),
        run_provider(LibmBare, Mode::Fast)
    );
}

#[test]
fn multi_walker_disc_push_foot_interaction_is_order_independent_and_canonical() {
    let mut params = WalkerGaitParams::regia_hexapod();
    params.contacts.disc_mode = FootDiscMode::Dynamic;
    params.contacts.foot_radius = [0.65; 16];

    let stepper = WalkerGaitStepper::strict(PinnedLibm);
    let ground = FlatGround::ZERO;
    let w_a = id(10);
    let w_b = id(20);
    let mut state_a = stepper
        .at_rest(&params, [0.0, params.clearance, 0.0], 0.0, &ground)
        .unwrap();
    let mut state_b = stepper
        .at_rest(
            &params,
            [0.25, params.clearance, -4.6],
            core::f32::consts::PI,
            &ground,
        )
        .unwrap();

    // Advance a few ticks so feet approach and overlap across walkers.
    let fwd = WalkerInput {
        forward: 0.6,
        ..WalkerInput::default()
    };
    for _ in 0..10 {
        stepper.step(&params, &mut state_a, fwd, DT, &ground).unwrap();
        stepper.step(&params, &mut state_b, fwd, DT, &ground).unwrap();
    }

    let solver = DiscPushSolver::new(PinnedLibm);
    let disc_params = DiscPushParams::default();

    let run_order = |first_id: EntityId,
                     first_state: &WalkerGaitState,
                     second_id: EntityId,
                     second_state: &WalkerGaitState| {
        let mut discs = Vec::new();
        build_foot_discs(first_id, first_state, &params.contacts, 10, None, &mut discs);
        build_foot_discs(second_id, second_state, &params.contacts, 10, None, &mut discs);
        discs.sort_by_key(|d| d.id);
        let is_same_walker = |a: EntityId, b: EntityId| {
            let a_is_first = (0..6u8).any(|l| foot_disc_id(first_id, l) == a);
            let b_is_first = (0..6u8).any(|l| foot_disc_id(first_id, l) == b);
            a_is_first == b_is_first
        };
        let mut records = Vec::new();
        let stats = solver.step(
            &disc_params,
            &mut discs,
            &mut |a, b| !is_same_walker(a.id, b.id),
            &mut records,
        );
        (discs, records, stats)
    };

    let (discs_ab, rec_ab, stats_ab) = run_order(w_a, &state_a, w_b, &state_b);
    let (discs_ba, rec_ba, stats_ba) = run_order(w_b, &state_b, w_a, &state_a);
    assert!(
        stats_ab.pushed > 0,
        "expected cross-walker DiscRole::Foot contacts"
    );
    assert_eq!(
        discs_ab, discs_ba,
        "canonical sort must make push order-independent"
    );
    assert_eq!(rec_ab, rec_ba);
    assert_eq!(stats_ab.pushed, stats_ba.pushed);
    assert_eq!(stats_ab.overlapping, stats_ba.overlapping);
    for r in &rec_ab {
        assert!(r.a <= r.b, "contact record ids must be canonical a <= b");
    }
}

#[test]
fn biped_quadruped_and_octopod_patterns_walk_on_floor_query_modes_and_nearest_layer() {
    let grid = flat_grid(0.0);
    let deck = quad(4.0, -20.0, 20.0, -20.0, 20.0);
    let lg_params = LayeredGroundParams::default();
    let surfaces = StaticTriSet::build(&deck, &[], &[], lg_params).expect("deck");
    let layered = LayeredGround::new(&grid, Some(&surfaces), lg_params);

    let g_vertical = FloorQueryGround::new(&layered).with_mode(FloorQueryMode::FloorUnder);
    let g_nearest_fq = FloorQueryGround::new(&layered).with_mode(FloorQueryMode::NearestFloor);
    let g_nearest_lg = LayeredGaitGround::nearest(&layered, Mode::Strict);

    let cases: [(&str, GaitPatternSet, [[f32; 2]; 16], f32); 3] = [
        (
            "biped",
            GaitPatternSet::single(GaitPattern::biped_walk()),
            leg_array([[-0.45, 0.0], [0.45, 0.0]], [0.0; 2]),
            0.0,
        ),
        (
            "quadruped",
            GaitPatternSet::single(GaitPattern::quadruped_walk()),
            leg_array([[-1.0, 1.2], [1.0, 1.2], [-1.0, -1.2], [1.0, -1.2]], [0.0; 2]),
            4.0,
        ),
        (
            "octopod",
            GaitPatternSet::single(GaitPattern::ripple(8).unwrap()),
            leg_array(
                [
                    [-1.2, 2.1],
                    [1.2, 2.1],
                    [-1.5, 0.7],
                    [1.5, 0.7],
                    [-1.5, -0.7],
                    [1.5, -0.7],
                    [-1.2, -2.1],
                    [1.2, -2.1],
                ],
                [0.0; 2],
            ),
            4.0,
        ),
    ];

    let stepper = WalkerGaitStepper::strict(PinnedLibm);
    let walk = WalkerInput {
        forward: 0.75,
        ..WalkerInput::default()
    };

    for (label, pat, hips, start_floor) in cases {
        let mut params = WalkerGaitParams::regia_hexapod();
        params.patterns = pat;
        params.hip_offsets = hips;
        params.ground_band = 1.5;

        let mut s_v = stepper
            .at_rest(
                &params,
                [0.0, start_floor + params.clearance, 0.0],
                0.0,
                &g_vertical,
            )
            .unwrap();
        let mut s_n = stepper
            .at_rest(
                &params,
                [0.0, start_floor + params.clearance, 0.0],
                0.0,
                &g_nearest_fq,
            )
            .unwrap();
        let mut s_lg = stepper
            .at_rest(
                &params,
                [0.0, start_floor + params.clearance, 0.0],
                0.0,
                &g_nearest_lg,
            )
            .unwrap();

        for _ in 0..60 {
            stepper.step(&params, &mut s_v, walk, DT, &g_vertical).unwrap();
            stepper.step(&params, &mut s_n, walk, DT, &g_nearest_fq).unwrap();
            stepper.step(&params, &mut s_lg, walk, DT, &g_nearest_lg).unwrap();
        }
        assert!(
            s_n.position[2] < -2.0 && s_lg.position[2] < -2.0,
            "{label} failed to walk on layered deck"
        );
        assert!(
            (s_n.position[1] - (start_floor + params.clearance)).abs() < 0.15,
            "{label} FloorQuery NearestFloor lost deck height: {}",
            s_n.position[1]
        );
        assert!(
            (s_lg.position[1] - (start_floor + params.clearance)).abs() < 0.15,
            "{label} LayeredGaitGround::nearest lost deck height: {}",
            s_lg.position[1]
        );
        assert!(
            s_v.position[2] < -2.0,
            "{label} FloorQuery Vertical failed to advance"
        );
    }
}
