// SPDX-License-Identifier: MPL-2.0
//! Cross-architecture determinism golden for `regia_phys_core::seats` (ADR-15582).
//!
//! Runs two deterministic carriers for 600 ticks:
//! - Carrier A: a 6-seat APC (pilot, articulated gunner mount, 4 passengers) gated by a timed
//!   hatch [`ModeMachine`] (ADR-14258) with capacity overflow, auto-unload formation row,
//!   world-stabilized turret tracking (ADR-14257), mid-run snapshot/restore, and destruction while
//!   occupied.
//! - Carrier B: a single-seat craft with deliberate pilot ejection (launch velocity, velocity
//!   inheritance, scuttling, terminal fall drag, air steering, and touchdown damage).
//!
//! A run in [`Mode::Strict`] and a run in [`Mode::Fast`] must agree tick by tick on every
//! snapshot byte and event digest, and match the locked words for [`PinnedLibm`] and
//! [`PortableTrig`]. Each test prints a `regia-seats-golden` line for cross-architecture checks.

use std::sync::Arc;

use regia_phys_core::hash::Mix;
use regia_phys_core::linalg::{Quaternion, Transform, Vec3};
use regia_phys_core::modes::{ModeMachine, ModeState, NoHooks as NoModeHooks, RecordingBody};
use regia_phys_core::mount::{
    Aim, AngleLimit, AxisSettings, MountSettings, NoHooks as NoMountHooks, Stabilization, TargetState,
    axis_quat,
};
use regia_phys_core::seats::{
    AirControlParams, AutoUnloadRoles, AutoUnloadRule, AutoUnloadTrigger, CarrierDestroyedPolicy, CarrierId,
    CarrierPose, CarrierSeatConfig, DeliberateEjectEffect, DeliberateEjectScope, DestroyedSeatAction,
    DragRule, EjectFlightParams, EjectInput, EjectOrigin, EjectProfile, ExitOrientation, ExitPlacement,
    FallDamageRule, FlatFloorWorld, HATCH_STATE_CLOSED, HATCH_STATE_OPEN, HatchModeParams, ImpactSpeedRule,
    LandingRule, LandingStopRule, ModeDriver, ModeGate, NoSeatHooks, OccupantId, SeatCarrier,
    SeatCarrierState, SeatCommand, SeatDef, SeatEvent, SeatRole, SeatStepInput, SteepLandingRule, StepHooks,
    UpAxis, VelocityInheritance, hatch_mode_def,
};
use regia_phys_core::state::{restore, snapshot};
use regia_phys_core::{DetMath, Mode, PinnedLibm, PortableTrig, StateHash};

const TAG: u64 = u64::from_le_bytes(*b"RGSEATG1");
const TICKS: u32 = 600;
const RESUME_TICK: u32 = 300;
const DT: f32 = 1.0 / 60.0;

/// Locked cross-architecture golden word for `PinnedLibm`.
const EXPECTED_PINNED_LIBM: u64 = 0x5bcd_4ef4_ad7d_41b0;
/// Locked cross-architecture golden word for `PortableTrig`.
const EXPECTED_PORTABLE_TRIG: u64 = 0x8dc5_fceb_57da_8039;

fn apc_config() -> CarrierSeatConfig {
    let turret = MountSettings {
        yaw: AxisSettings {
            max_rate: Some(1.8),
            max_accel: Some(6.0),
            inertia: 80.0,
            ..Default::default()
        },
        pitch: AxisSettings {
            limit: AngleLimit::Asymmetric { min: -0.2, max: 0.9 },
            max_rate: Some(1.2),
            ..Default::default()
        },
        stabilization: Stabilization::World,
        muzzle_offset: Vec3::new(0.0, 0.0, -2.0),
        ..Default::default()
    };

    let mut cfg = CarrierSeatConfig::troop_carrier(4);
    cfg.seats.insert(
        1,
        SeatDef::mounted(
            SeatRole::Gunner,
            Transform::new(Vec3::new(0.0, 1.9, -0.3), Quaternion::IDENTITY),
            turret,
        ),
    );
    cfg.carrier_radius = 3.0;
    cfg.board_gate = ModeGate::SettledIn(vec![HATCH_STATE_OPEN]);
    cfg.leave_gate = ModeGate::SettledIn(vec![HATCH_STATE_OPEN]);
    cfg.eject_gate = ModeGate::Always;
    cfg.default_leave.placement = ExitPlacement::FormationRow {
        behind_offset: 2.0,
        spacing: 1.75,
        up_offset: 0.0,
    };
    cfg.auto_unload = Some(AutoUnloadRule {
        state: HATCH_STATE_OPEN,
        roles: AutoUnloadRoles::PassengersOnly,
        trigger: AutoUnloadTrigger::OnEnterEvent,
    });
    cfg.destroyed_policy = CarrierDestroyedPolicy::ByRole {
        pilot: DestroyedSeatAction::Eject,
        gunner: DestroyedSeatAction::Leave,
        passenger: DestroyedSeatAction::Eject,
        commander: DestroyedSeatAction::Eject,
        custom: DestroyedSeatAction::Eject,
    };
    cfg
}

fn scout_config() -> CarrierSeatConfig {
    let mut cfg = CarrierSeatConfig::default();
    cfg.seats[0].local_frame = Transform::new(Vec3::new(0.0, 1.2, -0.4), Quaternion::IDENTITY);
    cfg.default_eject = EjectProfile {
        origin: EjectOrigin::SeatAnchor {
            up_offset: 1.0,
            up_axis: UpAxis::CarrierUp,
        },
        launch_axis: UpAxis::CarrierUp,
        up_speed: 22.0,
        forward_speed: 3.0,
        lateral_speed: 0.0,
        inherit_velocity: VelocityInheritance::RigidPoint,
        orientation: ExitOrientation::UprightFromCarrierForward,
        constrain_roof: true,
        ..Default::default()
    };
    cfg.deliberate_eject_effect = DeliberateEjectEffect::DestroyCarrier {
        scope: DeliberateEjectScope::PilotSeat,
    };
    cfg.eject_flight = EjectFlightParams {
        gravity: Vec3::new(0.0, -9.8, 0.0),
        drag: DragRule::QuadraticTerminalY {
            terminal_speed: 10.5,
            gravity_mag: 9.8,
        },
        air_control: AirControlParams {
            enabled: true,
            max_control_rise_speed: 14.0,
            forward_speed: 14.0,
            side_speed: 7.0,
            air_accel: 9.0,
            ..Default::default()
        },
        constrain_roof: true,
        landing: LandingRule {
            min_airborne_ticks: 1,
            max_landing_vy: 0.0,
            ground_snap_gap: 0.05,
            min_normal_y: 0.4,
            steep_rule: SteepLandingRule::Slide,
            impact_speed_rule: ImpactSpeedRule::DownwardY,
            fall_damage: FallDamageRule::Quadratic {
                safe_speed: 5.0,
                min_effective_speed: 0.5,
                scale: 0.4,
                round_floor: true,
                post_multiplier: 10.0,
            },
            stop_rule: LandingStopRule::DampHorizontal { factor: 0.25 },
        },
    };
    cfg
}

fn hash_seat_event(ev: &SeatEvent, mix: &mut Mix) {
    match *ev {
        SeatEvent::BoardStarted {
            seat,
            occupant,
            ticks,
        } => {
            mix.u64(1);
            mix.u64(u64::from(seat));
            occupant.hash_into(mix);
            mix.u64(u64::from(ticks));
        }
        SeatEvent::Boarded { seat, occupant } => {
            mix.u64(2);
            mix.u64(u64::from(seat));
            occupant.hash_into(mix);
        }
        SeatEvent::LeaveStarted {
            seat,
            occupant,
            ticks,
        } => {
            mix.u64(3);
            mix.u64(u64::from(seat));
            occupant.hash_into(mix);
            mix.u64(u64::from(ticks));
        }
        SeatEvent::Left {
            seat,
            occupant,
            position,
            rotation,
            velocity,
            reason,
        } => {
            mix.u64(4);
            mix.u64(u64::from(seat));
            occupant.hash_into(mix);
            position.hash_into(mix);
            rotation.hash_into(mix);
            velocity.hash_into(mix);
            mix.u64(reason as u64);
        }
        SeatEvent::SwitchedSeat {
            occupant,
            from_seat,
            to_seat,
        } => {
            mix.u64(5);
            occupant.hash_into(mix);
            mix.u64(u64::from(from_seat));
            mix.u64(u64::from(to_seat));
        }
        SeatEvent::Ejected {
            seat,
            occupant,
            position,
            rotation,
            velocity,
            reason,
        } => {
            mix.u64(6);
            mix.u64(u64::from(seat));
            occupant.hash_into(mix);
            position.hash_into(mix);
            rotation.hash_into(mix);
            velocity.hash_into(mix);
            mix.u64(reason as u64);
        }
        SeatEvent::Landed {
            carrier_id,
            seat,
            occupant,
            position,
            landing,
        } => {
            mix.u64(7);
            carrier_id.hash_into(mix);
            mix.u64(u64::from(seat));
            occupant.hash_into(mix);
            position.hash_into(mix);
            landing.hash_into(mix);
        }
        SeatEvent::OccupantKilled {
            seat,
            occupant,
            reason,
        } => {
            mix.u64(8);
            mix.u64(u64::from(seat));
            occupant.hash_into(mix);
            mix.u64(reason as u64);
        }
        SeatEvent::CarrierScuttled {
            carrier_id,
            seat,
            occupant,
        } => {
            mix.u64(9);
            carrier_id.hash_into(mix);
            mix.u64(u64::from(seat));
            occupant.hash_into(mix);
        }
        SeatEvent::CarrierDestroyed { carrier_id } => {
            mix.u64(10);
            carrier_id.hash_into(mix);
        }
        SeatEvent::Refused {
            occupant,
            seat,
            reason,
        } => {
            mix.u64(11);
            mix.u64(occupant.map_or(0, |o| o.0));
            mix.u64(u64::from(seat.unwrap_or(u16::MAX)));
            mix.u64(reason as u64);
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct TickDigest {
    apc_bytes: Vec<u8>,
    scout_bytes: Vec<u8>,
    event_hash: u64,
    payload_bits: u32,
}

fn board(occ: u64, pos: Vec3) -> SeatCommand {
    SeatCommand::Board {
        occupant: OccupantId(occ),
        team: 1,
        role_bits: u32::MAX,
        mass: 80.0,
        position: pos,
        preferred_seat: None,
        preferred_role: None,
        allow_displace: false,
    }
}

fn run<M: DetMath>(math: &M, mode: Mode, ticks_out: &mut Vec<TickDigest>) -> u64 {
    let _fp = mode.enter_step();
    let apc_cfg = apc_config();
    let scout_cfg = scout_config();

    let hatch_program = Arc::new(
        hatch_mode_def(&HatchModeParams {
            open_ticks: 8,
            close_ticks: 6,
            start_open: false,
            ..Default::default()
        })
        .compile()
        .expect("valid hatch program"),
    );
    let mut hatch = ModeMachine::new(Arc::clone(&hatch_program));
    let mut hatch_body = RecordingBody::default();
    let mut apc = SeatCarrier::new(CarrierId(1), apc_cfg.clone()).expect("apc");
    let mut scout = SeatCarrier::new(CarrierId(2), scout_cfg.clone()).expect("scout");
    let world = FlatFloorWorld::at(0.0);

    let mut mix = Mix::new(TAG);
    let mut mode_events = Vec::new();
    let mut seat_events = Vec::new();

    for t in 0..TICKS {
        mode_events.clear();
        seat_events.clear();

        let tf = t as f32;
        let apc_before_q = axis_quat(math, Vec3::Y, tf * 0.008);
        let apc_after_q = axis_quat(math, Vec3::Y, (tf + 1.0) * 0.008);
        let apc_pose = CarrierPose {
            before: Transform::new(Vec3::new(tf * 0.08, 1.0, -tf * 0.04), apc_before_q),
            after: Transform::new(Vec3::new((tf + 1.0) * 0.08, 1.0, -(tf + 1.0) * 0.04), apc_after_q),
            linear_velocity: Vec3::new(4.8, 0.0, -2.4),
            angular_velocity: Vec3::new(0.0, 0.48, 0.0),
        };

        let scout_q = axis_quat(math, Vec3::Y, 0.35 + tf * 0.012).mul_quat(axis_quat(math, Vec3::X, 0.12));
        let scout_pose = CarrierPose {
            before: Transform::new(Vec3::new(-15.0 + tf * 0.15, 2.5, -10.0), scout_q),
            after: Transform::new(Vec3::new(-15.0 + (tf + 1.0) * 0.15, 2.5, -10.0), scout_q),
            linear_velocity: Vec3::new(9.0, 0.0, -4.0),
            angular_velocity: Vec3::new(0.0, 0.72, 0.0),
        };

        match t {
            2 => {
                hatch.request(HATCH_STATE_OPEN);
            }
            18 => {
                hatch.request(HATCH_STATE_CLOSED);
            }
            90 => {
                hatch.request(HATCH_STATE_OPEN);
            }
            _ => {}
        }

        let apc_cmds: Vec<SeatCommand> = match t {
            0 => vec![board(1, apc_pose.after.p)], // refused: hatch closed
            14 => vec![
                board(1, apc_pose.after.p),
                board(2, apc_pose.after.p),
                board(3, apc_pose.after.p),
                board(4, apc_pose.after.p),
                board(5, apc_pose.after.p),
                board(6, apc_pose.after.p),
                board(7, apc_pose.after.p), // overflow -> CarrierFull
            ],
            210 => vec![SeatCommand::DestroyCarrier],
            _ => Vec::new(),
        };

        let gunner_aim = [(
            1u16,
            Aim::Point(TargetState {
                position: Vec3::new(40.0, 4.0, -60.0 + tf * 0.1),
                velocity: Vec3::new(0.0, 0.0, 6.0),
                acceleration: Vec3::ZERO,
            }),
        )];
        let apc_eject_in = [(
            OccupantId(1),
            EjectInput {
                wish_forward: 0.6,
                wish_right: -0.3,
                heading_yaw: None,
            },
        )];
        let apc_input = SeatStepInput {
            pose: apc_pose,
            commands: &apc_cmds,
            seat_aims: &gunner_aim,
            eject_inputs: &apc_eject_in,
            mode_report: None,
            mode_events: &[],
            dt: DT,
        };
        let apc_rep = apc
            .step_with_mode_machine(
                &mut ModeDriver {
                    machine: &mut hatch,
                    body: &mut hatch_body,
                    hooks: &NoModeHooks,
                    events: &mut mode_events,
                },
                math,
                &world,
                &mut StepHooks {
                    seat: &mut NoSeatHooks,
                    mount: &mut NoMountHooks,
                },
                &apc_input,
                &mut seat_events,
            )
            .expect("apc step");

        let scout_cmds: Vec<SeatCommand> = match t {
            5 => vec![board(100, scout_pose.after.p)],
            40 => vec![SeatCommand::EjectOccupant {
                occupant: OccupantId(100),
                deliberate: true,
            }],
            _ => Vec::new(),
        };
        let scout_eject_in = [(
            OccupantId(100),
            EjectInput {
                wish_forward: 0.8,
                wish_right: 0.2,
                heading_yaw: None,
            },
        )];
        let scout_input = SeatStepInput {
            pose: scout_pose,
            commands: &scout_cmds,
            seat_aims: &[],
            eject_inputs: &scout_eject_in,
            mode_report: None,
            mode_events: &[],
            dt: DT,
        };
        let _scout_rep = scout
            .step(
                math,
                &world,
                &mut NoSeatHooks,
                &mut NoMountHooks,
                &scout_input,
                &mut seat_events,
            )
            .expect("scout step");

        let apc_bytes = snapshot(apc.state(), u64::from(t)).expect("apc snap");
        let scout_bytes = snapshot(scout.state(), u64::from(t)).expect("scout snap");
        let mut ev_mix = Mix::new(u64::from(t) ^ 0x51a7_cafe);
        for ev in &seat_events {
            hash_seat_event(ev, &mut ev_mix);
        }
        let event_hash = ev_mix.finish();

        mix.u64(apc.state_hash());
        mix.u64(scout.state_hash());
        mix.u64(hatch.report().state_hash);
        mix.u64(event_hash);

        ticks_out.push(TickDigest {
            apc_bytes: apc_bytes.clone(),
            scout_bytes: scout_bytes.clone(),
            event_hash,
            payload_bits: apc_rep.total_payload_mass.to_bits(),
        });

        if t == RESUME_TICK {
            let (_, apc_restored): (u64, SeatCarrierState) = restore(&apc_bytes).expect("restore apc");
            let (_, scout_restored): (u64, SeatCarrierState) = restore(&scout_bytes).expect("restore scout");
            let hatch_bytes = snapshot(hatch.state(), u64::from(t)).expect("hatch snap");
            let (_, hatch_restored): (u64, ModeState) = restore(&hatch_bytes).expect("restore hatch");

            apc = SeatCarrier::from_state(apc_cfg.clone(), apc_restored).expect("apc from_state");
            scout = SeatCarrier::from_state(scout_cfg.clone(), scout_restored).expect("scout from_state");
            hatch = ModeMachine::from_state(Arc::clone(&hatch_program), hatch_restored)
                .expect("hatch from_state");
        }
    }

    assert!(apc.state().destroyed);
    assert!(scout.state().destroyed);
    assert!(apc.state().ejectees.iter().all(|e| e.is_landed()));
    assert!(scout.state().ejectees.iter().all(|e| e.is_landed()));
    mix.finish()
}

fn check_provider<M: DetMath>(math: &M, name: &str, expected: u64) {
    let mut strict_ticks = Vec::with_capacity(TICKS as usize);
    let mut fast_ticks = Vec::with_capacity(TICKS as usize);
    let strict_word = run(math, Mode::Strict, &mut strict_ticks);
    let fast_word = run(math, Mode::Fast, &mut fast_ticks);

    println!("regia-seats-golden provider={name} word=0x{strict_word:016x}");

    for (tick, (s, f)) in strict_ticks.iter().zip(fast_ticks.iter()).enumerate() {
        assert_eq!(s, f, "Strict and Fast diverged on {name} at tick {tick}");
    }
    assert_eq!(strict_word, fast_word, "Strict/Fast word mismatch on {name}");
    assert_eq!(
        strict_word, expected,
        "locked golden word changed for {name}: got 0x{strict_word:016x}, expected 0x{expected:016x}"
    );
}

#[test]
fn seats_golden_pinned_libm_is_locked_and_strict_equals_fast() {
    check_provider(&PinnedLibm, "pinned_libm", EXPECTED_PINNED_LIBM);
}

#[test]
fn seats_golden_portable_trig_is_locked_and_strict_equals_fast() {
    check_provider(&PortableTrig, "portable_trig", EXPECTED_PORTABLE_TRIG);
}
