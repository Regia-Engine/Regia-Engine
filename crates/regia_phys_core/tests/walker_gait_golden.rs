// SPDX-License-Identifier: MPL-2.0
//! Strict and Fast bit-exact cross-architecture goldens for `regia_phys_core::gait` (ADR-15581).
//!
//! Each scenario runs fixed deterministic inputs in both [`Mode::Strict`] and [`Mode::Fast`],
//! asserts both modes produce the exact same folded digest, and checks against a locked 64-bit
//! constant verified on x86-64 Linux and aarch64 macOS. Every test prints one `PLATFORM LEGS:`
//! line so cross-target legs can be compared directly from test logs.

#![expect(clippy::unwrap_used, clippy::expect_used)]

use regia_phys_core::arena::EntityId;
use regia_phys_core::collide::response::{DiscBody, DiscFloorRule, DiscPushParams, DiscPushSolver, DiscRole};
use regia_phys_core::det_math::{DetMath, Mode, PinnedLibm, PortableTrig};
use regia_phys_core::event::TickEvents;
use regia_phys_core::gait::{
    ClosureGround, FootDiscMode, GaitGroundHit, GaitPatternSet, GaitPosture, IntegrationRule,
    LayeredGaitGround, WalkerGaitParams, WalkerGaitState, WalkerGaitStepper, WalkerInput,
    push_gait_disc_events, resolve_foot_contacts,
};
use regia_phys_core::geom::height::{GridFrame, HeightGrid, HeightInterp};
use regia_phys_core::geom::tris::{LayeredGroundParams, StaticTriSet};
use regia_phys_core::hash::{Mix, StateHash};
use regia_phys_core::query::layered::LayeredGround;
use regia_phys_core::state::{DetReadLimits, DetReader, DetState, DetWriter};

const DT: f32 = 1.0 / 60.0;
const TAG: u64 = u64::from_le_bytes(*b"RGWGAIT1");

// Locked on aarch64 macOS and verified bit-identical on x86-64 Linux.
const LOCKED_FLAT_SLOPE_PINNED: u64 = 0x9e67_1438_50d3_7b42;
const LOCKED_LAYERED_OBSTACLE_STOMP: u64 = 0xe315_6b03_9bdd_6b66;
const LOCKED_PORTABLE_TRIG_LEAPFROG: u64 = 0x3a81_8ce5_e142_eb5b;
const LOCKED_SNAPSHOT_RESUME: u64 = 0x9d8b_dd4d_eabc_0047;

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

fn run_flat_slope_pinned(mode: Mode) -> u64 {
    let params = WalkerGaitParams::regia_hexapod();
    let stepper = WalkerGaitStepper::new(mode, PinnedLibm);
    let ground = ClosureGround(|x: f32, z: f32, _exp: f32, _band: f32| {
        if z < -4.0 {
            let y = (-z - 4.0) * 0.2 + x * 0.08;
            Some(GaitGroundHit::terrain(y, [-0.08, 1.0, 0.2]))
        } else {
            Some(GaitGroundHit::terrain(0.0, [0.0, 1.0, 0.0]))
        }
    });
    let mut state = stepper
        .at_rest(&params, [0.0, params.clearance, 0.0], 0.0, &ground)
        .unwrap();
    let mut mix = Mix::new_raw(TAG ^ 1);
    for tick in 0..240u32 {
        let input = if tick < 120 {
            WalkerInput {
                forward: 1.0,
                steer: if tick < 60 { 0.0 } else { 0.25 },
                ..WalkerInput::default()
            }
        } else if tick < 170 {
            WalkerInput::default()
        } else {
            WalkerInput {
                steer: -0.9,
                ..WalkerInput::default()
            }
        };
        let report = stepper.step(&params, &mut state, input, DT, &ground).unwrap();
        state.hash_into(&mut mix);
        report.hash_into(&mut mix);
    }
    mix.finish()
}

fn run_layered_obstacle_stomp(mode: Mode) -> u64 {
    let grid = flat_grid(0.0);
    // Bridge deck at y = 6.0 and a raised 0.45 m curb strip across z in [-5.0, -4.0] on layer 0.
    let mut tris = Vec::new();
    tris.extend_from_slice(&quad(6.0, -10.0, 10.0, -24.0, 8.0));
    tris.extend_from_slice(&quad(6.45, -10.0, 10.0, -5.0, -4.0));
    let lg_params = LayeredGroundParams::default();
    let surfaces = StaticTriSet::build(&tris, &[], &[], lg_params).expect("surfaces");
    let layered = LayeredGround::new(&grid, Some(&surfaces), lg_params);
    let ground = LayeredGaitGround::new(&layered, mode);

    let mut params = WalkerGaitParams::regia_hexapod();
    params.ground_band = 2.0;
    params.max_slope = 2.0;
    params.max_step_height = 0.8;
    params.obstacle_clearance = 0.25;
    params.obstacle_probe_samples = 4;
    params.motion.block_steep_body = false;
    params.contacts.disc_mode = FootDiscMode::PlantedAnchor;
    params.contacts.foot_radius = [0.6; 16];
    params.contacts.stomp_min_speed = 0.25;

    let stepper = WalkerGaitStepper::new(mode, PinnedLibm);
    let mut state = stepper
        .at_rest(&params, [0.0, 6.0 + params.clearance, 0.0], 0.0, &ground)
        .unwrap();

    let mut targets = [
        DiscBody::new(id(300), [-1.35, 6.0, -2.8], [0.0; 3], 0.5).with_role(DiscRole::Foot),
        DiscBody::new(id(301), [1.35, 6.0, -6.2], [0.0, 0.0, 5.0], 0.7).with_role(DiscRole::Hull),
        {
            let mut under =
                DiscBody::new(id(302), [-1.35, 0.0, -2.8], [0.0; 3], 0.5).with_role(DiscRole::Foot);
            under.layer = 1;
            under
        },
    ];
    let disc_params = DiscPushParams {
        floor: DiscFloorRule::SameLayer,
        ..DiscPushParams::default()
    };
    let solver = DiscPushSolver::new(PinnedLibm);

    let mut mix = Mix::new_raw(TAG ^ 2);
    let walk = WalkerInput {
        forward: 0.8,
        ..WalkerInput::default()
    };
    for tick in 0..180u64 {
        let report = stepper.step(&params, &mut state, walk, DT, &ground).unwrap();
        let contacts = resolve_foot_contacts(
            &solver,
            &disc_params,
            &params.contacts,
            id(10),
            &mut state,
            report.events(),
            &mut targets,
            tick + 1,
            None,
            &mut |_, _| true,
        );
        let mut events = TickEvents::new();
        push_gait_disc_events(&mut events, &contacts);
        events.finish();
        state.hash_into(&mut mix);
        report.hash_into(&mut mix);
        contacts.hash_into(&mut mix);
        events.hash_into(&mut mix);
        for t in &targets {
            t.pos.hash_into(&mut mix);
            t.vel.hash_into(&mut mix);
        }
    }
    mix.finish()
}

fn run_portable_trig_leapfrog(mode: Mode) -> u64 {
    let mut params = WalkerGaitParams::regia_hexapod();
    params.patterns = GaitPatternSet::hexapod_auto(1.6, 3.6, 0.25).unwrap();
    params.motion.integration = IntegrationRule::Leapfrog;
    params.motion.yaw_accel = 5.0;
    params.motion.yaw_damp = 8.0;
    params.motion.jump_velocity = 7.5;
    params.motion.fall_drag = 0.1;
    params.motion.turbo_multiplier = 1.5;
    params.posture = GaitPosture {
        attitude_weight: 0.75,
        pitch_thrust: 0.1,
        pitch_aim: 0.15,
        roll_strafe: 0.1,
        attitude_spring_stiffness: 15.0,
        attitude_spring_damping: 8.0,
        max_angular_rate: 12.0,
        ..GaitPosture::REGIA
    };

    let stepper = WalkerGaitStepper::new(mode, PortableTrig);
    let ground = ClosureGround(|x: f32, z: f32, _exp: f32, _band: f32| {
        let sx = DetMath::sin(&PortableTrig, x * 0.25);
        let cz = DetMath::cos(&PortableTrig, z * 0.2);
        let y = 0.35 * sx * cz;
        let dx = 0.35 * 0.25 * DetMath::cos(&PortableTrig, x * 0.25) * cz;
        let dz = -0.35 * 0.2 * sx * DetMath::sin(&PortableTrig, z * 0.2);
        Some(GaitGroundHit::terrain(y, [-dx, 1.0, -dz]))
    });
    let mut state = stepper
        .at_rest(&params, [0.0, params.clearance, 0.0], 0.1, &ground)
        .unwrap();
    let mut mix = Mix::new_raw(TAG ^ 3);
    for tick in 0..180u32 {
        let input = WalkerInput {
            forward: if tick < 130 { 1.0 } else { 0.0 },
            strafe: if (30..90).contains(&tick) { 0.6 } else { 0.0 },
            steer: if tick < 60 { 0.3 } else { -0.2 },
            aim: if tick < 90 { 0.4 } else { -0.2 },
            jump: tick == 70,
            turbo: (80..120).contains(&tick),
            crouch: false,
            performance: if tick < 100 { 1.0 } else { 0.75 },
        };
        let report = stepper.step(&params, &mut state, input, DT, &ground).unwrap();
        state.hash_into(&mut mix);
        report.hash_into(&mut mix);
    }
    mix.finish()
}

fn run_snapshot_resume(mode: Mode) -> u64 {
    let params = WalkerGaitParams::regia_hexapod();
    let stepper = WalkerGaitStepper::new(mode, PinnedLibm);
    let ground = ClosureGround(|x: f32, z: f32, _exp: f32, _band: f32| {
        Some(GaitGroundHit::terrain(0.1 * x - 0.12 * z, [-0.1, 1.0, 0.12]))
    });
    let mut state = stepper
        .at_rest(&params, [0.0, params.clearance, 0.0], 0.25, &ground)
        .unwrap();
    let input = WalkerInput {
        forward: 0.9,
        strafe: 0.2,
        steer: -0.3,
        ..WalkerInput::default()
    };
    for _ in 0..60 {
        stepper.step(&params, &mut state, input, DT, &ground).unwrap();
    }
    let mut w = DetWriter::new();
    state.save(&mut w);
    let bytes = w.into_bytes().expect("save");
    let mut restored = WalkerGaitState::load(&mut DetReader::new(&bytes, DetReadLimits::default()).unwrap())
        .expect("restore");
    let mut mix = Mix::new_raw(TAG ^ 4);
    for _ in 0..60 {
        let rep = stepper.step(&params, &mut restored, input, DT, &ground).unwrap();
        restored.hash_into(&mut mix);
        rep.hash_into(&mut mix);
    }
    mix.finish()
}

fn check(name: &str, strict: u64, fast: u64, locked: u64) {
    println!("PLATFORM LEGS: {name} 0x{strict:016x}");
    assert_eq!(strict, fast, "{name}: Strict and Fast diverged");
    assert_eq!(strict, locked, "{name} moved: got 0x{strict:016x}");
}

#[test]
fn walker_gait_flat_slope_pinned_libm_golden() {
    let strict = run_flat_slope_pinned(Mode::Strict);
    let fast = run_flat_slope_pinned(Mode::Fast);
    check(
        "walker_gait_flat_slope_pinned_libm_golden",
        strict,
        fast,
        LOCKED_FLAT_SLOPE_PINNED,
    );
}

#[test]
fn walker_gait_layered_obstacle_stomp_golden() {
    let strict = run_layered_obstacle_stomp(Mode::Strict);
    let fast = run_layered_obstacle_stomp(Mode::Fast);
    check(
        "walker_gait_layered_obstacle_stomp_golden",
        strict,
        fast,
        LOCKED_LAYERED_OBSTACLE_STOMP,
    );
}

#[test]
fn walker_gait_portable_trig_leapfrog_golden() {
    let strict = run_portable_trig_leapfrog(Mode::Strict);
    let fast = run_portable_trig_leapfrog(Mode::Fast);
    check(
        "walker_gait_portable_trig_leapfrog_golden",
        strict,
        fast,
        LOCKED_PORTABLE_TRIG_LEAPFROG,
    );
}

#[test]
fn walker_gait_snapshot_resume_golden() {
    let strict = run_snapshot_resume(Mode::Strict);
    let fast = run_snapshot_resume(Mode::Fast);
    check(
        "walker_gait_snapshot_resume_golden",
        strict,
        fast,
        LOCKED_SNAPSHOT_RESUME,
    );
}
