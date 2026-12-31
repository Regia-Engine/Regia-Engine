// SPDX-License-Identifier: MPL-2.0
//! Unit tests for `regia_phys_core::seats` (ADR-15582).

use std::sync::Arc;

use crate::linalg::{Quaternion, Transform, Vec3};
use crate::modes::{HookId, ModeMachine, NoHooks as NoModeHooks, RecordingBody};
use crate::mount::{
    Aim, AngleLimit, AxisSettings, MountSettings, NoHooks as NoMountHooks, Stabilization, TargetState,
    axis_quat, compose,
};
use crate::query::floor::{FloorHitId, FloorKind, FloorQuery, FloorRule, FloorSample};
use crate::state::{restore, snapshot};
use crate::{DetMath, Mode, PinnedLibm, PortableTrig};

use super::*;

const DT: f32 = 1.0 / 60.0;

fn board_cmd(occupant: u64, team: u16, pos: Vec3) -> SeatCommand {
    SeatCommand::Board {
        occupant: OccupantId(occupant),
        team,
        role_bits: u32::MAX,
        mass: 0.0,
        position: pos,
        preferred_seat: None,
        preferred_role: None,
        allow_displace: false,
    }
}

fn step_one(
    carrier: &mut SeatCarrier,
    world: &dyn SeatWorld,
    pose: CarrierPose,
    commands: &[SeatCommand],
    events: &mut Vec<SeatEvent>,
) -> SeatStepReport {
    let input = SeatStepInput {
        pose,
        commands,
        seat_aims: &[],
        eject_inputs: &[],
        mode_report: None,
        mode_events: &[],
        dt: DT,
    };
    carrier
        .step(
            &PinnedLibm,
            world,
            &mut NoSeatHooks,
            &mut NoMountHooks,
            &input,
            events,
        )
        .expect("step succeeds")
}

#[test]
fn validate_refuses_invalid_configs() {
    let mut empty = CarrierSeatConfig::default();
    empty.seats.clear();
    assert_eq!(empty.validate().expect_err("empty seats").code, "no_seats");

    let too_many = CarrierSeatConfig {
        seats: (0..=MAX_SEATS_PER_CARRIER).map(|_| SeatDef::default()).collect(),
        ..Default::default()
    };
    assert_eq!(
        too_many.validate().expect_err("too many seats").code,
        "too_many_seats"
    );

    let neg_radius = CarrierSeatConfig {
        carrier_radius: -0.1,
        ..Default::default()
    };
    assert_eq!(
        neg_radius.validate().expect_err("negative radius").code,
        "bad_carrier_radius"
    );

    let empty_gate = CarrierSeatConfig {
        board_gate: ModeGate::SettledIn(Vec::new()),
        ..Default::default()
    };
    assert_eq!(
        empty_gate.validate().expect_err("empty gate").code,
        "empty_gate_states"
    );

    let mut bad_drag = CarrierSeatConfig::default();
    bad_drag.eject_flight.drag = DragRule::QuadraticTerminalY {
        terminal_speed: 0.0,
        gravity_mag: 9.81,
    };
    assert_eq!(bad_drag.validate().expect_err("bad drag").code, "bad_drag");

    let mut bad_mount = CarrierSeatConfig::default();
    bad_mount.seats[0].mount = Some(MountSettings {
        yaw: AxisSettings {
            limit: AngleLimit::Asymmetric { min: 1.0, max: -1.0 },
            ..Default::default()
        },
        ..Default::default()
    });
    assert_eq!(
        bad_mount.validate().expect_err("bad mount").code,
        "bad_seat_mount"
    );

    let mut bad_normal = CarrierSeatConfig::default();
    bad_normal.eject_flight.landing.min_normal_y = 1.5;
    assert_eq!(bad_normal.validate().expect_err("bad normal").code, "bad_landing");
}

#[test]
fn capacity_range_team_role_and_duplicate_board_rules() {
    let mut cfg = CarrierSeatConfig::troop_carrier(2);
    cfg.seats[0].allowed_roles = Some(SeatRole::Pilot.mask_bit());
    cfg.seats[1].allowed_roles = Some(SeatRole::Passenger.mask_bit());
    cfg.seats[2].allowed_roles = Some(SeatRole::Passenger.mask_bit());
    cfg.default_range = RangeRule::Within {
        distance: 3.0,
        add_carrier_radius: true,
        origin: RangeOrigin::Carrier,
    };
    cfg.carrier_radius = 2.0; // total reach = 5.0 m
    cfg.team_rule = TeamRule::SameOrNeutral;

    let mut carrier = SeatCarrier::new(CarrierId(10), cfg).expect("valid");
    let world = FlatFloorWorld::at(0.0);
    let pose = CarrierPose::fixed(Transform::IDENTITY);
    let mut events = Vec::new();

    // Out of range (6 m > 5 m).
    step_one(
        &mut carrier,
        &world,
        pose,
        &[SeatCommand::Board {
            occupant: OccupantId(1),
            team: 1,
            role_bits: SeatRole::Pilot.mask_bit(),
            mass: 90.0,
            position: Vec3::new(6.0, 0.0, 0.0),
            preferred_seat: None,
            preferred_role: Some(SeatRole::Pilot),
            allow_displace: false,
        }],
        &mut events,
    );
    assert!(matches!(
        events.last(),
        Some(SeatEvent::Refused {
            reason: SeatRefusal::OutOfRange,
            ..
        })
    ));
    assert_eq!(carrier.occupied_count(), 0);

    // Board pilot + 2 passengers + try 4th passenger (CarrierFull) + duplicate + enemy team.
    events.clear();
    let cmds = [
        SeatCommand::Board {
            occupant: OccupantId(1),
            team: 1,
            role_bits: SeatRole::Pilot.mask_bit(),
            mass: 90.0,
            position: Vec3::new(1.0, 0.0, 0.0),
            preferred_seat: None,
            preferred_role: Some(SeatRole::Pilot),
            allow_displace: false,
        },
        // Duplicate occupant refused.
        SeatCommand::Board {
            occupant: OccupantId(1),
            team: 1,
            role_bits: SeatRole::Passenger.mask_bit(),
            mass: 80.0,
            position: Vec3::ZERO,
            preferred_seat: None,
            preferred_role: None,
            allow_displace: false,
        },
        // Wrong team refused.
        SeatCommand::Board {
            occupant: OccupantId(99),
            team: 2,
            role_bits: SeatRole::Passenger.mask_bit(),
            mass: 80.0,
            position: Vec3::ZERO,
            preferred_seat: None,
            preferred_role: None,
            allow_displace: false,
        },
        // Wrong role bits for passenger seats refused.
        SeatCommand::Board {
            occupant: OccupantId(98),
            team: 1,
            role_bits: SeatRole::Gunner.mask_bit(),
            mass: 80.0,
            position: Vec3::ZERO,
            preferred_seat: None,
            preferred_role: None,
            allow_displace: false,
        },
        // Two passengers fill capacity.
        SeatCommand::Board {
            occupant: OccupantId(2),
            team: 1,
            role_bits: SeatRole::Passenger.mask_bit(),
            mass: 75.0,
            position: Vec3::ZERO,
            preferred_seat: None,
            preferred_role: None,
            allow_displace: false,
        },
        SeatCommand::Board {
            occupant: OccupantId(3),
            team: 1,
            role_bits: SeatRole::Passenger.mask_bit(),
            mass: 75.0,
            position: Vec3::ZERO,
            preferred_seat: None,
            preferred_role: None,
            allow_displace: false,
        },
        // Overflow passenger refused with CarrierFull.
        SeatCommand::Board {
            occupant: OccupantId(4),
            team: 1,
            role_bits: SeatRole::Passenger.mask_bit(),
            mass: 75.0,
            position: Vec3::ZERO,
            preferred_seat: None,
            preferred_role: None,
            allow_displace: false,
        },
    ];
    let rep = step_one(&mut carrier, &world, pose, &cmds, &mut events);
    assert_eq!(carrier.capacity(), 3);
    assert_eq!(carrier.occupied_count(), 3);
    assert_eq!(carrier.free_count(), 0);
    assert!(carrier.is_full());
    assert_eq!(rep.total_payload_mass, 240.0);
    assert!(events.contains(&SeatEvent::Refused {
        occupant: Some(OccupantId(1)),
        seat: None,
        reason: SeatRefusal::AlreadySeated,
    }));
    assert!(events.contains(&SeatEvent::Refused {
        occupant: Some(OccupantId(99)),
        seat: None,
        reason: SeatRefusal::TeamMismatch,
    }));
    assert!(events.contains(&SeatEvent::Refused {
        occupant: Some(OccupantId(98)),
        seat: None,
        reason: SeatRefusal::RoleMismatch,
    }));
    assert!(events.contains(&SeatEvent::Refused {
        occupant: Some(OccupantId(4)),
        seat: None,
        reason: SeatRefusal::CarrierFull,
    }));
}

#[test]
fn timed_board_leave_and_seat_switch() {
    let mut cfg = CarrierSeatConfig::troop_carrier(1);
    cfg.seats[0].board_ticks = 3;
    cfg.seats[0].leave_ticks = 2;
    let mut carrier = SeatCarrier::new(CarrierId(1), cfg).expect("valid");
    let world = FlatFloorWorld::at(0.0);
    let pose = CarrierPose::fixed(Transform::IDENTITY);
    let mut events = Vec::new();

    step_one(
        &mut carrier,
        &world,
        pose,
        &[board_cmd(10, 1, Vec3::ZERO)],
        &mut events,
    );
    assert!(matches!(
        events[0],
        SeatEvent::BoardStarted {
            seat: 0,
            occupant: OccupantId(10),
            ticks: 3
        }
    ));
    assert_eq!(
        carrier.state().seats[0].phase,
        SeatPhase::Boarding { remaining_ticks: 3 }
    );

    // Switching while boarding is refused with SeatBusy.
    events.clear();
    step_one(
        &mut carrier,
        &world,
        pose,
        &[SeatCommand::SwitchSeat {
            occupant: OccupantId(10),
            target_seat: 1,
        }],
        &mut events,
    );
    assert!(events.contains(&SeatEvent::Refused {
        occupant: Some(OccupantId(10)),
        seat: Some(0),
        reason: SeatRefusal::SeatBusy,
    }));

    // 2 more ticks complete boarding (total 3 ticks after start tick).
    step_one(&mut carrier, &world, pose, &[], &mut events);
    assert_eq!(
        carrier.state().seats[0].phase,
        SeatPhase::Boarding { remaining_ticks: 1 }
    );
    events.clear();
    step_one(&mut carrier, &world, pose, &[], &mut events);
    assert_eq!(carrier.state().seats[0].phase, SeatPhase::Seated);
    assert!(events.contains(&SeatEvent::Boarded {
        seat: 0,
        occupant: OccupantId(10),
    }));

    // Switch from seat 0 to seat 1, then back to seat 0 and timed leave.
    events.clear();
    step_one(
        &mut carrier,
        &world,
        pose,
        &[SeatCommand::SwitchSeat {
            occupant: OccupantId(10),
            target_seat: 1,
        }],
        &mut events,
    );
    assert_eq!(carrier.seat_of(OccupantId(10)), Some(1));
    assert!(events.contains(&SeatEvent::SwitchedSeat {
        occupant: OccupantId(10),
        from_seat: 0,
        to_seat: 1,
    }));

    step_one(
        &mut carrier,
        &world,
        pose,
        &[
            SeatCommand::SwitchSeat {
                occupant: OccupantId(10),
                target_seat: 0,
            },
            SeatCommand::Leave {
                occupant: OccupantId(10),
            },
        ],
        &mut events,
    );
    assert_eq!(
        carrier.state().seats[0].phase,
        SeatPhase::Leaving { remaining_ticks: 2 }
    );
    step_one(&mut carrier, &world, pose, &[], &mut events);
    events.clear();
    step_one(&mut carrier, &world, pose, &[], &mut events);
    assert!(carrier.is_empty());
    assert!(carrier.state().abandoned);
    assert!(events.iter().any(|e| matches!(
        e,
        SeatEvent::Left {
            seat: 0,
            occupant: OccupantId(10),
            reason: LeaveReason::Manual,
            ..
        }
    )));
}

#[test]
fn mode_machine_gates_apc_board_and_auto_unloads_passengers_in_formation() {
    let mut cfg = CarrierSeatConfig::troop_carrier(4);
    cfg.carrier_radius = 3.0;
    cfg.board_gate = ModeGate::SettledIn(vec![HATCH_STATE_OPEN]);
    cfg.leave_gate = ModeGate::SettledIn(vec![HATCH_STATE_OPEN]);
    cfg.eject_gate = ModeGate::Always;
    cfg.default_leave.placement = ExitPlacement::FormationRow {
        behind_offset: 2.0,
        spacing: 2.0,
        up_offset: 0.0,
    };
    cfg.auto_unload = Some(AutoUnloadRule {
        state: HATCH_STATE_OPEN,
        roles: AutoUnloadRoles::PassengersOnly,
        trigger: AutoUnloadTrigger::OnEnterEvent,
    });

    let hatch_params = HatchModeParams {
        open_ticks: 5,
        close_ticks: 4,
        start_open: false,
        ..Default::default()
    };
    let program = Arc::new(hatch_mode_def(&hatch_params).compile().expect("valid def"));
    let mut machine = ModeMachine::new(program);
    let mut mode_body = RecordingBody::default();
    let mut carrier = SeatCarrier::new(CarrierId(77), cfg).expect("valid");
    let world = FlatFloorWorld::at(0.0);
    let pose = CarrierPose::fixed(Transform::new(Vec3::new(0.0, 1.0, 0.0), Quaternion::IDENTITY));

    let mut mode_events = Vec::new();
    let mut seat_events = Vec::new();

    // Closed hatch refuses boarding.
    let board_all = [
        board_cmd(1, 1, Vec3::ZERO),
        board_cmd(2, 1, Vec3::ZERO),
        board_cmd(3, 1, Vec3::ZERO),
        board_cmd(4, 1, Vec3::ZERO),
        board_cmd(5, 1, Vec3::ZERO),
    ];
    let step_in = SeatStepInput {
        pose,
        commands: &board_all,
        seat_aims: &[],
        eject_inputs: &[],
        mode_report: None,
        mode_events: &[],
        dt: DT,
    };
    carrier
        .step_with_mode_machine(
            &mut ModeDriver {
                machine: &mut machine,
                body: &mut mode_body,
                hooks: &NoModeHooks,
                events: &mut mode_events,
            },
            &PinnedLibm,
            &world,
            &mut StepHooks {
                seat: &mut NoSeatHooks,
                mount: &mut NoMountHooks,
            },
            &step_in,
            &mut seat_events,
        )
        .expect("step");
    assert_eq!(carrier.occupied_count(), 0);
    assert!(seat_events.iter().all(|e| matches!(
        e,
        SeatEvent::Refused {
            reason: SeatRefusal::CarrierGateClosed,
            ..
        }
    )));

    // Open hatch (takes 1 tick to start + 5 ticks to settle = 6 acting calls).
    machine.request(HATCH_STATE_OPEN);
    for _ in 0..6 {
        let empty_in = SeatStepInput {
            pose,
            commands: &[],
            seat_aims: &[],
            eject_inputs: &[],
            mode_report: None,
            mode_events: &[],
            dt: DT,
        };
        carrier
            .step_with_mode_machine(
                &mut ModeDriver {
                    machine: &mut machine,
                    body: &mut mode_body,
                    hooks: &NoModeHooks,
                    events: &mut mode_events,
                },
                &PinnedLibm,
                &world,
                &mut StepHooks {
                    seat: &mut NoSeatHooks,
                    mount: &mut NoMountHooks,
                },
                &empty_in,
                &mut seat_events,
            )
            .expect("step");
    }
    assert_eq!(machine.report().state, HATCH_STATE_OPEN.0);

    // Now board all 5 seats while open (OnEnterEvent does not re-fire after the settle tick).
    seat_events.clear();
    carrier
        .step_with_mode_machine(
            &mut ModeDriver {
                machine: &mut machine,
                body: &mut mode_body,
                hooks: &NoModeHooks,
                events: &mut mode_events,
            },
            &PinnedLibm,
            &world,
            &mut StepHooks {
                seat: &mut NoSeatHooks,
                mount: &mut NoMountHooks,
            },
            &step_in,
            &mut seat_events,
        )
        .expect("step");
    assert_eq!(carrier.occupied_count(), 5);

    // Close hatch, then open again to trigger OnEnterEvent auto-unload of the 4 passengers.
    machine.request(HATCH_STATE_CLOSED);
    for _ in 0..5 {
        let empty_in = SeatStepInput {
            pose,
            commands: &[],
            seat_aims: &[],
            eject_inputs: &[],
            mode_report: None,
            mode_events: &[],
            dt: DT,
        };
        carrier
            .step_with_mode_machine(
                &mut ModeDriver {
                    machine: &mut machine,
                    body: &mut mode_body,
                    hooks: &NoModeHooks,
                    events: &mut mode_events,
                },
                &PinnedLibm,
                &world,
                &mut StepHooks {
                    seat: &mut NoSeatHooks,
                    mount: &mut NoMountHooks,
                },
                &empty_in,
                &mut seat_events,
            )
            .expect("step");
    }
    assert_eq!(machine.report().state, HATCH_STATE_CLOSED.0);
    assert_eq!(carrier.occupied_count(), 5);

    seat_events.clear();
    machine.request(HATCH_STATE_OPEN);
    for _ in 0..6 {
        let empty_in = SeatStepInput {
            pose,
            commands: &[],
            seat_aims: &[],
            eject_inputs: &[],
            mode_report: None,
            mode_events: &[],
            dt: DT,
        };
        carrier
            .step_with_mode_machine(
                &mut ModeDriver {
                    machine: &mut machine,
                    body: &mut mode_body,
                    hooks: &NoModeHooks,
                    events: &mut mode_events,
                },
                &PinnedLibm,
                &world,
                &mut StepHooks {
                    seat: &mut NoSeatHooks,
                    mount: &mut NoMountHooks,
                },
                &empty_in,
                &mut seat_events,
            )
            .expect("step");
    }

    // Pilot (seat 0) stayed aboard; 4 passengers (seats 1..=4) unloaded behind the APC (+Z = rear).
    assert_eq!(carrier.occupied_count(), 1);
    assert_eq!(carrier.occupant_in(0), Some(OccupantId(1)));
    let left: Vec<(u16, Vec3)> = seat_events
        .iter()
        .filter_map(|e| match *e {
            SeatEvent::Left {
                seat,
                position,
                reason: LeaveReason::AutoUnload,
                ..
            } => Some((seat, position)),
            _ => None,
        })
        .collect();
    assert_eq!(left.len(), 4);
    let expected_x = [-3.0f32, -1.0, 1.0, 3.0];
    for (i, (seat, pos)) in left.iter().enumerate() {
        assert_eq!(*seat, (i + 1) as u16);
        assert!((pos.x - expected_x[i]).abs() < 1e-5);
        assert!((pos.y - 0.0).abs() < 1e-5);
        assert!((pos.z - 5.0).abs() < 1e-5); // carrier_radius (3) + behind_offset (2) along -(-Z) = +Z
    }
}

#[test]
fn articulated_gunner_seat_tracks_target_on_yawing_carrier() {
    let turret = MountSettings {
        yaw: AxisSettings {
            max_rate: Some(2.0),
            max_accel: Some(8.0),
            inertia: 120.0,
            ..Default::default()
        },
        pitch: AxisSettings {
            limit: AngleLimit::Asymmetric { min: -0.2, max: 0.9 },
            max_rate: Some(1.5),
            ..Default::default()
        },
        stabilization: Stabilization::World,
        muzzle_offset: Vec3::new(0.0, 0.0, -2.5),
        ..Default::default()
    };
    let mut cfg = CarrierSeatConfig::default();
    cfg.seats.push(SeatDef::mounted(
        SeatRole::Gunner,
        Transform::new(Vec3::new(0.0, 1.8, 0.5), Quaternion::IDENTITY),
        turret,
    ));

    let mut carrier = SeatCarrier::new(CarrierId(5), cfg).expect("valid");
    let world = FlatFloorWorld::at(0.0);
    let mut events = Vec::new();
    let target = Aim::Point(TargetState {
        position: Vec3::new(15.0, 4.0, -30.0),
        ..Default::default()
    });

    // Board gunner into seat 1.
    step_one(
        &mut carrier,
        &world,
        CarrierPose::fixed(Transform::IDENTITY),
        &[SeatCommand::Board {
            occupant: OccupantId(20),
            team: 1,
            role_bits: u32::MAX,
            mass: 80.0,
            position: Vec3::ZERO,
            preferred_seat: Some(1),
            preferred_role: None,
            allow_displace: false,
        }],
        &mut events,
    );

    let mut yaw = 0.0f32;
    let mut last_report = None;
    for _ in 0..90 {
        let before_q = axis_quat(&PinnedLibm, Vec3::Y, yaw);
        yaw += 0.4 * DT;
        let after_q = axis_quat(&PinnedLibm, Vec3::Y, yaw);
        let pose = CarrierPose {
            before: Transform::new(Vec3::ZERO, before_q),
            after: Transform::new(Vec3::ZERO, after_q),
            linear_velocity: Vec3::ZERO,
            angular_velocity: Vec3::new(0.0, 0.4, 0.0),
        };
        let input = SeatStepInput {
            pose,
            commands: &[],
            seat_aims: &[(1, target)],
            eject_inputs: &[],
            mode_report: None,
            mode_events: &[],
            dt: DT,
        };
        let rep = carrier
            .step(
                &PinnedLibm,
                &world,
                &mut NoSeatHooks,
                &mut NoMountHooks,
                &input,
                &mut events,
            )
            .expect("step");
        last_report = Some(rep);
    }

    let rep = last_report.expect("ran");
    assert!(rep.seat_poses[0].mount_report.is_none());
    let gunner_pose = rep.seat_poses[1];
    let mrep = gunner_pose.mount_report.expect("gunner has mount report");
    assert_eq!(gunner_pose.world, mrep.muzzle);
    let forward = mrep.muzzle.q.rotate(Vec3::new(0.0, 0.0, -1.0));
    let to_target = Vec3::new(15.0, 4.0, -30.0) - gunner_pose.anchor.p;
    let len = DetMath::sqrt(&PinnedLibm, to_target.length_squared());
    let dir = to_target.scale(1.0 / len);
    assert!(
        forward.dot(dir) > 0.995,
        "gunner mount should converge on world target while carrier yaws, dot={}",
        forward.dot(dir)
    );
}

#[test]
fn eject_launch_velocity_drag_air_control_roof_and_landing() {
    let mut cfg = CarrierSeatConfig::default();
    cfg.seats[0].local_frame = Transform::new(Vec3::new(0.0, 1.5, -0.5), Quaternion::IDENTITY);
    cfg.default_eject = EjectProfile {
        origin: EjectOrigin::SeatAnchor {
            up_offset: 1.0,
            up_axis: UpAxis::CarrierUp,
        },
        launch_axis: UpAxis::CarrierUp,
        up_speed: 22.0,
        forward_speed: 2.0,
        lateral_speed: 0.0,
        inherit_velocity: VelocityInheritance::CarrierLinear,
        orientation: ExitOrientation::UprightFromCarrierForward,
        constrain_roof: true,
        forward_local: DEFAULT_FORWARD_LOCAL,
        right_local: DEFAULT_RIGHT_LOCAL,
    };
    cfg.eject_flight = EjectFlightParams {
        gravity: Vec3::new(0.0, -9.8, 0.0),
        drag: DragRule::QuadraticTerminalY {
            terminal_speed: 10.0,
            gravity_mag: 9.8,
        },
        air_control: AirControlParams {
            enabled: true,
            max_control_rise_speed: 14.0,
            forward_speed: 12.0,
            side_speed: 6.0,
            air_accel: 10.0,
            mode: AirControlMode::AccelCapped,
            forward_local: DEFAULT_FORWARD_LOCAL,
            right_local: DEFAULT_RIGHT_LOCAL,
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
                scale: 0.5,
                round_floor: true,
                post_multiplier: 10.0,
            },
            stop_rule: LandingStopRule::StopAll,
        },
    };

    let mut carrier = SeatCarrier::new(CarrierId(42), cfg).expect("valid");
    let world = FlatFloorWorld::at(0.0);
    let pose = CarrierPose {
        before: Transform::new(Vec3::new(10.0, 2.0, 0.0), Quaternion::IDENTITY),
        after: Transform::new(Vec3::new(10.0, 2.0, 0.0), Quaternion::IDENTITY),
        linear_velocity: Vec3::new(5.0, 0.0, -8.0),
        angular_velocity: Vec3::ZERO,
    };
    let mut events = Vec::new();
    step_one(
        &mut carrier,
        &world,
        pose,
        &[
            board_cmd(100, 1, Vec3::new(10.0, 2.0, 0.0)),
            SeatCommand::EjectOccupant {
                occupant: OccupantId(100),
                deliberate: true,
            },
        ],
        &mut events,
    );

    assert_eq!(carrier.state().ejectees.len(), 1);
    let ej0 = carrier.state().ejectees[0];
    // Launch origin: carrier(10,2,0) + seat(0,1.5,-0.5) + up(0,1,0) = (10, 4.5, -0.5).
    assert!((ej0.position.x - 10.0).abs() < 1e-5);
    assert!((ej0.position.y - 4.5).abs() < 1e-5);
    assert!((ej0.position.z - (-0.5)).abs() < 1e-5);
    // Launch velocity: carrier(5,0,-8) + up(0,22,0) + fwd(0,0,-2) = (5, 22, -10).
    assert!((ej0.velocity.x - 5.0).abs() < 1e-5);
    assert!((ej0.velocity.y - 22.0).abs() < 1e-5);
    assert!((ej0.velocity.z - (-10.0)).abs() < 1e-5);

    // First flight tick: vy is still > max_control_rise_speed (14), so air control is locked out.
    let steer = [(
        OccupantId(100),
        EjectInput {
            wish_forward: 1.0,
            wish_right: 1.0,
            heading_yaw: None,
        },
    )];
    let input = SeatStepInput {
        pose,
        commands: &[],
        seat_aims: &[],
        eject_inputs: &steer,
        mode_report: None,
        mode_events: &[],
        dt: DT,
    };
    carrier
        .step(
            &PinnedLibm,
            &world,
            &mut NoSeatHooks,
            &mut NoMountHooks,
            &input,
            &mut events,
        )
        .expect("step");
    let after_one = carrier.state().ejectees[0];
    assert_eq!(after_one.velocity.x, 5.0);
    assert_eq!(after_one.velocity.z, -10.0);

    // Run until touchdown.
    let mut landed_event = None;
    for _ in 0..600 {
        events.clear();
        carrier
            .step(
                &PinnedLibm,
                &world,
                &mut NoSeatHooks,
                &mut NoMountHooks,
                &input,
                &mut events,
            )
            .expect("step");
        if let Some(ev) = events.iter().find(|e| matches!(e, SeatEvent::Landed { .. })) {
            landed_event = Some(*ev);
            break;
        }
    }
    let Some(SeatEvent::Landed {
        occupant,
        position,
        landing,
        ..
    }) = landed_event
    else {
        panic!("ejectee must land within 600 ticks");
    };
    assert_eq!(occupant, OccupantId(100));
    assert_eq!(position.y, 0.0);
    assert!(carrier.state().ejectees[0].peak_y > 25.0);
    // Terminal speed drag caps impact speed near 10 m/s (well below ballistic ~24 m/s).
    assert!(landing.impact_speed > 8.5 && landing.impact_speed < 10.5);
    assert!(landing.damage > 0.0);
    assert_eq!(carrier.state().ejectees[0].velocity, Vec3::ZERO);

    // Roof constraint stops an indoor eject below ceiling height.
    let roof_world = FlatFloorWorld::with_ceiling(0.0, 3.5);
    let mut roof_carrier = SeatCarrier::new(CarrierId(43), CarrierSeatConfig::default()).expect("ok");
    let mut roof_events = Vec::new();
    step_one(
        &mut roof_carrier,
        &roof_world,
        CarrierPose::fixed(Transform::new(Vec3::new(0.0, 2.0, 0.0), Quaternion::IDENTITY)),
        &[
            board_cmd(101, 1, Vec3::new(0.0, 2.0, 0.0)),
            SeatCommand::EjectOccupant {
                occupant: OccupantId(101),
                deliberate: true,
            },
        ],
        &mut roof_events,
    );
    let ej_roof = roof_carrier.state().ejectees[0];
    assert!(ej_roof.position.y <= 3.5);
    assert!(ej_roof.velocity.y <= 0.0);
}

#[test]
fn carrier_destroyed_while_occupied_ejects_kills_and_continues_flight() {
    // Policy: ByRole (pilot ejects, gunner leaves, passengers killed).
    let mut cfg = CarrierSeatConfig {
        seats: vec![
            SeatDef::fixed(SeatRole::Pilot, Vec3::new(0.0, 1.0, -1.0)),
            SeatDef::fixed(SeatRole::Gunner, Vec3::new(0.0, 1.5, 0.0)),
            SeatDef::fixed(SeatRole::Passenger, Vec3::new(-0.5, 0.8, 1.0)),
            SeatDef::fixed(SeatRole::Passenger, Vec3::new(0.5, 0.8, 1.0)),
        ],
        destroyed_policy: CarrierDestroyedPolicy::ByRole {
            pilot: DestroyedSeatAction::Eject,
            gunner: DestroyedSeatAction::Leave,
            passenger: DestroyedSeatAction::Kill,
            commander: DestroyedSeatAction::Eject,
            custom: DestroyedSeatAction::Eject,
        },
        ..Default::default()
    };
    cfg.seats[3].board_ticks = 4; // still mid-boarding when destroyed!

    let mut carrier = SeatCarrier::new(CarrierId(99), cfg).expect("valid");
    let world = FlatFloorWorld::at(0.0);
    let pose = CarrierPose::fixed(Transform::new(Vec3::new(0.0, 1.0, 0.0), Quaternion::IDENTITY));
    let mut events = Vec::new();

    step_one(
        &mut carrier,
        &world,
        pose,
        &[
            board_cmd(1, 1, Vec3::ZERO),
            board_cmd(2, 1, Vec3::ZERO),
            board_cmd(3, 1, Vec3::ZERO),
            board_cmd(4, 1, Vec3::ZERO),
        ],
        &mut events,
    );
    assert_eq!(carrier.occupied_count(), 4);

    events.clear();
    step_one(
        &mut carrier,
        &world,
        pose,
        &[SeatCommand::DestroyCarrier],
        &mut events,
    );
    assert!(carrier.state().destroyed);
    assert!(carrier.is_empty());

    assert!(events.iter().any(|e| matches!(
        e,
        SeatEvent::Ejected {
            seat: 0,
            occupant: OccupantId(1),
            reason: EjectReason::CarrierDestroyed,
            ..
        }
    )));
    assert!(events.iter().any(|e| matches!(
        e,
        SeatEvent::Left {
            seat: 1,
            occupant: OccupantId(2),
            reason: LeaveReason::CarrierDestroyed,
            ..
        }
    )));
    assert!(events.contains(&SeatEvent::OccupantKilled {
        seat: 2,
        occupant: OccupantId(3),
        reason: KillReason::CarrierDestroyed,
    }));
    // Mid-boarding seat 3 was also resolved cleanly on destruction.
    assert!(events.contains(&SeatEvent::OccupantKilled {
        seat: 3,
        occupant: OccupantId(4),
        reason: KillReason::CarrierDestroyed,
    }));
    assert!(events.contains(&SeatEvent::CarrierDestroyed {
        carrier_id: CarrierId(99),
    }));

    // Boarding a destroyed carrier is refused, while the ejected pilot continues flying to touchdown.
    let mut landed = false;
    for t in 0..600 {
        events.clear();
        let cmds: &[SeatCommand] = if t == 0 {
            &[board_cmd(55, 1, Vec3::ZERO)]
        } else {
            &[]
        };
        step_one(&mut carrier, &world, pose, cmds, &mut events);
        if t == 0 {
            assert!(events.contains(&SeatEvent::Refused {
                occupant: Some(OccupantId(55)),
                seat: None,
                reason: SeatRefusal::CarrierDestroyed,
            }));
        }
        if events.iter().any(|e| {
            matches!(
                e,
                SeatEvent::Landed {
                    occupant: OccupantId(1),
                    ..
                }
            )
        }) {
            landed = true;
            break;
        }
    }
    assert!(landed, "pilot ejected from destroyed carrier must still land");
}

#[test]
fn deliberate_eject_scuttle_vs_pickup_displacement() {
    let cfg = CarrierSeatConfig {
        occupied_policy: OccupiedPolicy::DisplaceEject,
        deliberate_eject_effect: DeliberateEjectEffect::DestroyCarrier {
            scope: DeliberateEjectScope::PilotSeat,
        },
        ..Default::default()
    };
    let mut carrier = SeatCarrier::new(CarrierId(7), cfg).expect("valid");
    let world = FlatFloorWorld::at(0.0);
    let pose = CarrierPose::fixed(Transform::IDENTITY);
    let mut events = Vec::new();

    // Seat AI crewman 1, then displace with player 2: non-deliberate, carrier stays intact!
    step_one(
        &mut carrier,
        &world,
        pose,
        &[
            board_cmd(1, 1, Vec3::ZERO),
            SeatCommand::Board {
                occupant: OccupantId(2),
                team: 1,
                role_bits: u32::MAX,
                mass: 80.0,
                position: Vec3::ZERO,
                preferred_seat: Some(0),
                preferred_role: None,
                allow_displace: true,
            },
        ],
        &mut events,
    );
    assert!(!carrier.state().destroyed);
    assert_eq!(carrier.occupant_in(0), Some(OccupantId(2)));
    assert!(events.iter().any(|e| matches!(
        e,
        SeatEvent::Ejected {
            occupant: OccupantId(1),
            reason: EjectReason::Displaced,
            ..
        }
    )));

    // Now player 2 deliberately ejects: scuttles and destroys the carrier.
    events.clear();
    step_one(
        &mut carrier,
        &world,
        pose,
        &[SeatCommand::EjectOccupant {
            occupant: OccupantId(2),
            deliberate: true,
        }],
        &mut events,
    );
    assert!(carrier.state().destroyed);
    assert!(events.contains(&SeatEvent::CarrierScuttled {
        carrier_id: CarrierId(7),
        seat: 0,
        occupant: OccupantId(2),
    }));
}

#[test]
fn candidate_exits_and_high_altitude_leave_conversion() {
    struct SelectiveWorld;
    impl SeatWorld for SelectiveWorld {
        fn sample_floor(&self, _x: f32, _y: f32, _z: f32) -> Option<FloorSample> {
            Some(FloorSample {
                y: 0.0,
                normal: [0.0, 1.0, 0.0],
                kind: FloorKind::Terrain,
                layer: 0,
                hit_id: FloorHitId::Terrain,
                rule: FloorRule::TerrainOnly,
            })
        }

        fn is_exit_clear(&self, _carrier_pos: Vec3, exit_pos: Vec3, _radius: f32) -> bool {
            // Left side (x < 0) blocked by a wall; right side (x > 0) clear.
            exit_pos.x > 0.0
        }
    }

    let mut cfg = CarrierSeatConfig::default();
    cfg.default_leave.placement = ExitPlacement::CandidateOffsets {
        offsets: vec![Vec3::new(-3.0, 0.0, 0.0), Vec3::new(3.0, 0.0, 0.0)],
        occupant_radius: 0.5,
    };
    cfg.default_leave.altitude_rule = LeaveAltitudeRule::ConvertToEjectAbove { max_height: 3.0 };

    let mut carrier = SeatCarrier::new(CarrierId(12), cfg).expect("valid");
    let world = SelectiveWorld;
    let mut events = Vec::new();

    // Low altitude: picks clear right candidate (+3, 0, 0).
    let low_pose = CarrierPose::fixed(Transform::new(Vec3::new(0.0, 1.0, 0.0), Quaternion::IDENTITY));
    step_one(
        &mut carrier,
        &world,
        low_pose,
        &[
            board_cmd(1, 1, Vec3::new(0.0, 1.0, 0.0)),
            SeatCommand::Leave {
                occupant: OccupantId(1),
            },
        ],
        &mut events,
    );
    let left_pos = events.iter().find_map(|e| match *e {
        SeatEvent::Left { position, .. } => Some(position),
        _ => None,
    });
    assert_eq!(left_pos, Some(Vec3::new(3.0, 0.0, 0.0)));

    // High altitude (y = 10 > max_height 3): converts Leave into HighAltitudeLeave eject.
    events.clear();
    let high_pose = CarrierPose::fixed(Transform::new(Vec3::new(0.0, 10.0, 0.0), Quaternion::IDENTITY));
    step_one(
        &mut carrier,
        &world,
        high_pose,
        &[
            board_cmd(2, 1, Vec3::new(0.0, 10.0, 0.0)),
            SeatCommand::Leave {
                occupant: OccupantId(2),
            },
        ],
        &mut events,
    );
    assert!(events.iter().any(|e| matches!(
        e,
        SeatEvent::Ejected {
            occupant: OccupantId(2),
            reason: EjectReason::HighAltitudeLeave,
            ..
        }
    )));
}

#[test]
fn floor_query_world_and_steep_slope_slide() {
    struct SlopedRamp;
    impl FloorQuery for SlopedRamp {
        fn floor_under(&self, xz: [f32; 2], _y: f32) -> Option<FloorSample> {
            // Steep ramp for x < 2, flat floor for x >= 2.
            if xz[0] < 2.0 {
                Some(FloorSample {
                    y: 2.0 - xz[0],
                    normal: [0.95, 0.312_249_9, 0.0],
                    kind: FloorKind::Surface,
                    layer: 0,
                    hit_id: FloorHitId::Triangle(1),
                    rule: FloorRule::SurfaceInReach,
                })
            } else {
                Some(FloorSample {
                    y: 0.0,
                    normal: [0.0, 1.0, 0.0],
                    kind: FloorKind::Terrain,
                    layer: 0,
                    hit_id: FloorHitId::Terrain,
                    rule: FloorRule::TerrainInReach,
                })
            }
        }
        fn raw_ground(&self, xz: [f32; 2]) -> Option<FloorSample> {
            self.floor_under(xz, 0.0)
        }
        fn nearest_floor(&self, xz: [f32; 2], y: f32) -> Option<FloorSample> {
            self.floor_under(xz, y)
        }
        fn rest_floor(&self, xz: [f32; 2], y: f32, _: f32) -> Option<FloorSample> {
            self.floor_under(xz, y)
        }
        fn ceiling_over(&self, _xz: [f32; 2], _y: f32) -> Option<f32> {
            None
        }
        fn layer_of_point(&self, _pos: [f32; 3]) -> u32 {
            0
        }
    }

    let ramp = SlopedRamp;
    let world = FloorQueryWorld::new(&ramp, None);
    let params = EjectFlightParams {
        drag: DragRule::None,
        air_control: AirControlParams {
            enabled: false,
            ..Default::default()
        },
        landing: LandingRule {
            min_normal_y: 0.5,
            steep_rule: SteepLandingRule::Slide,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut body = EjectedBody {
        occupant: OccupantId(5),
        carrier_id: CarrierId(1),
        seat_index: 0,
        position: Vec3::new(0.0, 2.01, 0.0),
        velocity: Vec3::new(1.0, -3.0, 0.0),
        rotation: Quaternion::IDENTITY,
        airborne_ticks: 5,
        peak_y: 3.0,
        phase: EjecteePhase::Airborne,
    };

    let mut slid = false;
    let mut landed = false;
    for _ in 0..300 {
        let rep = step_ejectee(
            &params,
            &PinnedLibm,
            &world,
            &mut NoEjectHooks,
            &mut body,
            &EjectInput::default(),
            DT,
        )
        .expect("step");
        if rep.slid_steep_slope {
            slid = true;
        }
        if rep.landed_this_tick {
            landed = true;
            break;
        }
    }
    assert!(slid, "must slide down steep slope instead of landing on it");
    assert!(landed, "must land once sliding onto flat ground x >= 2");
    assert!(body.position.x >= 2.0);
}

#[test]
fn refused_step_leaves_state_and_events_unchanged() {
    let mut carrier = SeatCarrier::new(CarrierId(1), CarrierSeatConfig::default()).expect("valid");
    let world = FlatFloorWorld::at(0.0);
    let mut events = Vec::new();
    step_one(
        &mut carrier,
        &world,
        CarrierPose::fixed(Transform::IDENTITY),
        &[board_cmd(1, 1, Vec3::ZERO)],
        &mut events,
    );
    let before = carrier.state().clone();
    let event_count = events.len();

    let bad_input = SeatStepInput {
        pose: CarrierPose::fixed(Transform::new(
            Vec3::new(f32::NAN, 0.0, 0.0),
            Quaternion::IDENTITY,
        )),
        commands: &[SeatCommand::DestroyCarrier],
        seat_aims: &[],
        eject_inputs: &[],
        mode_report: None,
        mode_events: &[],
        dt: DT,
    };
    let err = carrier
        .step(
            &PinnedLibm,
            &world,
            &mut NoSeatHooks,
            &mut NoMountHooks,
            &bad_input,
            &mut events,
        )
        .expect_err("NaN pose must be refused");
    assert_eq!(err.code, "bad_pose");
    assert_eq!(carrier.state(), &before);
    assert_eq!(events.len(), event_count);
}

#[test]
fn restore_then_step_equals_straight_run_and_strict_equals_fast() {
    let mut cfg = CarrierSeatConfig::troop_carrier(2);
    cfg.seats[0].mount = Some(MountSettings {
        yaw: AxisSettings {
            max_rate: Some(1.5),
            max_accel: Some(4.0),
            ..Default::default()
        },
        stabilization: Stabilization::World,
        ..Default::default()
    });
    cfg.seats[1].board_ticks = 3;

    let run = |mode: Mode, split: bool, use_portable: bool| -> (u64, SeatCarrierState) {
        let _fp = mode.enter_step();
        let mut carrier = SeatCarrier::new(CarrierId(88), cfg.clone()).expect("valid");
        let world = FlatFloorWorld::at(0.0);
        let mut events = Vec::new();
        for t in 0..180u32 {
            let yaw = (t as f32) * 0.01;
            let q = if use_portable {
                axis_quat(&PortableTrig, Vec3::Y, yaw)
            } else {
                axis_quat(&PinnedLibm, Vec3::Y, yaw)
            };
            let pose = CarrierPose {
                before: Transform::new(Vec3::new(t as f32 * 0.05, 1.5, 0.0), q),
                after: Transform::new(Vec3::new((t + 1) as f32 * 0.05, 1.5, 0.0), q),
                linear_velocity: Vec3::new(3.0, 0.0, -2.0),
                angular_velocity: Vec3::new(0.0, 0.6, 0.0),
            };
            let cmds: Vec<SeatCommand> = match t {
                0 => vec![
                    board_cmd(1, 1, pose.after.p),
                    board_cmd(2, 1, pose.after.p),
                    board_cmd(3, 1, pose.after.p),
                ],
                15 => vec![SeatCommand::EjectOccupant {
                    occupant: OccupantId(2),
                    deliberate: false,
                }],
                60 => vec![SeatCommand::DestroyCarrier],
                _ => Vec::new(),
            };
            let aim = [(
                0u16,
                Aim::Point(TargetState {
                    position: Vec3::new(20.0, 5.0, -30.0),
                    ..Default::default()
                }),
            )];
            let ein = [(
                OccupantId(2),
                EjectInput {
                    wish_forward: 0.75,
                    wish_right: -0.25,
                    heading_yaw: None,
                },
            )];
            let input = SeatStepInput {
                pose,
                commands: &cmds,
                seat_aims: &aim,
                eject_inputs: &ein,
                mode_report: None,
                mode_events: &[],
                dt: DT,
            };
            if use_portable {
                carrier
                    .step(
                        &PortableTrig,
                        &world,
                        &mut NoSeatHooks,
                        &mut NoMountHooks,
                        &input,
                        &mut events,
                    )
                    .expect("step");
            } else {
                carrier
                    .step(
                        &PinnedLibm,
                        &world,
                        &mut NoSeatHooks,
                        &mut NoMountHooks,
                        &input,
                        &mut events,
                    )
                    .expect("step");
            }
            if split && t == 70 {
                let bytes = snapshot(carrier.state(), u64::from(t)).expect("snapshot");
                let (saved_tick, restored): (u64, SeatCarrierState) = restore(&bytes).expect("restore");
                assert_eq!(saved_tick, u64::from(t));
                carrier = SeatCarrier::from_state(cfg.clone(), restored).expect("from_state");
            }
        }
        (carrier.state_hash(), carrier.state().clone())
    };

    let (strict_h, strict_s) = run(Mode::Strict, false, false);
    let (split_h, split_s) = run(Mode::Strict, true, false);
    let (fast_h, fast_s) = run(Mode::Fast, false, false);
    assert_eq!(strict_h, split_h);
    assert_eq!(strict_s, split_s);
    assert_eq!(strict_h, fast_h);
    assert_eq!(strict_s, fast_s);

    let (p_strict_h, p_strict_s) = run(Mode::Strict, false, true);
    let (p_fast_h, p_fast_s) = run(Mode::Fast, true, true);
    assert_eq!(p_strict_h, p_fast_h);
    assert_eq!(p_strict_s, p_fast_s);

    // Mismatched config fingerprint is refused by from_state.
    let mut other_cfg = cfg.clone();
    other_cfg.carrier_radius += 1.0;
    let err = SeatCarrier::from_state(other_cfg, strict_s).expect_err("mismatched config");
    assert_eq!(err.code, "config_mismatch");

    // Verify SeatRole mask_bit uniqueness across built-in roles.
    let bits = [
        SeatRole::Pilot.mask_bit(),
        SeatRole::Gunner.mask_bit(),
        SeatRole::Passenger.mask_bit(),
        SeatRole::Commander.mask_bit(),
    ];
    let mut mix = crate::hash::Mix::new(1);
    bits.iter().for_each(|b| mix.u64(u64::from(*b)));
    assert_ne!(mix.finish(), 0);
    assert_eq!(bits[0] & bits[1], 0);
    assert_eq!(bits[2] & bits[3], 0);
}

#[test]
fn compose_seat_anchor_matches_mount_compose() {
    let local = Transform::new(Vec3::new(0.5, 1.2, -0.8), axis_quat(&PinnedLibm, Vec3::Y, 0.3));
    let mut cfg = CarrierSeatConfig::default();
    cfg.seats[0].local_frame = local;
    let mut carrier = SeatCarrier::new(CarrierId(1), cfg).expect("valid");
    let world = FlatFloorWorld::at(0.0);
    let carrier_pose = Transform::new(Vec3::new(10.0, 2.0, -5.0), axis_quat(&PinnedLibm, Vec3::Y, -0.7));
    let mut events = Vec::new();
    let rep = step_one(
        &mut carrier,
        &world,
        CarrierPose::fixed(carrier_pose),
        &[],
        &mut events,
    );
    let expected = compose(carrier_pose, local);
    assert_eq!(rep.seat_poses[0].anchor, expected);
    assert_eq!(rep.seat_poses[0].world, expected);
}

#[test]
fn hooks_gate_destroy_drag_and_fall_damage_paths() {
    struct CustomHooks {
        allow_open: bool,
    }
    impl EjectHooks for CustomHooks {
        fn eject_drag(&mut self, _hook: HookId, _body: &EjectedBody, vel: Vec3, dt: f32) -> Vec3 {
            Vec3::new(vel.x, vel.y * (1.0 - 0.25 * dt), vel.z)
        }
        fn fall_damage(
            &mut self,
            _hook: HookId,
            _body: &EjectedBody,
            impact_speed: f32,
            _floor: &FloorSample,
        ) -> f32 {
            impact_speed * 2.5
        }
    }
    impl SeatHooks for CustomHooks {
        fn allow_gate(
            &mut self,
            _hook: HookId,
            _kind: GateKind,
            _mode_report: Option<&crate::modes::ModeReport>,
        ) -> bool {
            self.allow_open
        }
        fn allow_board(
            &mut self,
            _carrier_id: CarrierId,
            _seat: u16,
            occupant: OccupantId,
            _team: u16,
        ) -> bool {
            occupant.0 != 666
        }
        fn on_carrier_destroyed(
            &mut self,
            _hook: HookId,
            _carrier_id: CarrierId,
            seat: u16,
            _role: SeatRole,
            _occupant: OccupantId,
        ) -> DestroyedSeatAction {
            if seat == 0 {
                DestroyedSeatAction::Eject
            } else {
                DestroyedSeatAction::Kill
            }
        }
    }

    let mut cfg = CarrierSeatConfig::troop_carrier(1);
    cfg.board_gate = ModeGate::Hook(HookId(1));
    cfg.destroyed_policy = CarrierDestroyedPolicy::Hook(HookId(2));
    cfg.eject_flight.drag = DragRule::Hook(HookId(3));
    cfg.eject_flight.landing.fall_damage = FallDamageRule::Hook(HookId(4));

    let mut carrier = SeatCarrier::new(CarrierId(3), cfg).expect("valid");
    let world = FlatFloorWorld::at(0.0);
    let pose = CarrierPose::fixed(Transform::new(Vec3::new(0.0, 2.0, 0.0), Quaternion::IDENTITY));
    let mut hooks = CustomHooks { allow_open: false };
    let mut events = Vec::new();

    // Closed by hook.
    let in_closed = SeatStepInput {
        pose,
        commands: &[board_cmd(1, 1, Vec3::ZERO)],
        seat_aims: &[],
        eject_inputs: &[],
        mode_report: None,
        mode_events: &[],
        dt: DT,
    };
    carrier
        .step(
            &PinnedLibm,
            &world,
            &mut hooks,
            &mut NoMountHooks,
            &in_closed,
            &mut events,
        )
        .expect("step");
    assert!(events.contains(&SeatEvent::Refused {
        occupant: Some(OccupantId(1)),
        seat: None,
        reason: SeatRefusal::CarrierGateClosed,
    }));

    // Open gate: occupant 666 refused by allow_board, 1 and 2 accepted, then carrier destroyed.
    hooks.allow_open = true;
    events.clear();
    let cmds = [
        board_cmd(666, 1, Vec3::ZERO),
        board_cmd(1, 1, Vec3::ZERO),
        board_cmd(2, 1, Vec3::ZERO),
        SeatCommand::DestroyCarrier,
    ];
    let in_open = SeatStepInput {
        pose,
        commands: &cmds,
        seat_aims: &[],
        eject_inputs: &[],
        mode_report: None,
        mode_events: &[],
        dt: DT,
    };
    carrier
        .step(
            &PinnedLibm,
            &world,
            &mut hooks,
            &mut NoMountHooks,
            &in_open,
            &mut events,
        )
        .expect("step");
    assert!(events.contains(&SeatEvent::Refused {
        occupant: Some(OccupantId(666)),
        seat: Some(0),
        reason: SeatRefusal::BlockedByHook,
    }));
    assert!(events.contains(&SeatEvent::OccupantKilled {
        seat: 1,
        occupant: OccupantId(2),
        reason: KillReason::CarrierDestroyed,
    }));
    assert_eq!(carrier.state().ejectees.len(), 1);

    // Step until seat 0 occupant lands and uses hook fall damage.
    let mut landing = None;
    for _ in 0..600 {
        events.clear();
        let empty = SeatStepInput {
            pose,
            commands: &[],
            seat_aims: &[],
            eject_inputs: &[],
            mode_report: None,
            mode_events: &[],
            dt: DT,
        };
        carrier
            .step(
                &PinnedLibm,
                &world,
                &mut hooks,
                &mut NoMountHooks,
                &empty,
                &mut events,
            )
            .expect("step");
        if let Some(info) = events.iter().find_map(|e| match *e {
            SeatEvent::Landed { landing, .. } => Some(landing),
            _ => None,
        }) {
            landing = Some(info);
            break;
        }
    }
    let info = landing.expect("must land");
    assert!((info.damage - info.impact_speed * 2.5).abs() < 1e-4);
}

#[test]
fn kill_occupant_and_rigid_point_velocity_inheritance() {
    let mut cfg = CarrierSeatConfig::default();
    cfg.seats[0].local_frame = Transform::new(Vec3::new(2.0, 0.0, 0.0), Quaternion::IDENTITY);
    cfg.default_eject.origin = EjectOrigin::SeatAnchor {
        up_offset: 0.0,
        up_axis: UpAxis::WorldUp,
    };
    cfg.default_eject.up_speed = 10.0;
    cfg.default_eject.inherit_velocity = VelocityInheritance::RigidPoint;

    let mut carrier = SeatCarrier::new(CarrierId(19), cfg).expect("valid");
    let world = FlatFloorWorld::at(0.0);
    let pose = CarrierPose {
        before: Transform::IDENTITY,
        after: Transform::IDENTITY,
        linear_velocity: Vec3::new(1.0, 0.0, 0.0),
        angular_velocity: Vec3::new(0.0, 3.0, 0.0),
    };
    let mut events = Vec::new();
    // omega (0, 3, 0) x r (2, 0, 0) = (0, 0, -6); + linear (1,0,0) + up (0,10,0) = (1, 10, -6).
    step_one(
        &mut carrier,
        &world,
        pose,
        &[
            board_cmd(50, 1, Vec3::ZERO),
            SeatCommand::EjectOccupant {
                occupant: OccupantId(50),
                deliberate: false,
            },
        ],
        &mut events,
    );
    let v = carrier.state().ejectees[0].velocity;
    assert!((v.x - 1.0).abs() < 1e-5);
    assert!((v.y - 10.0).abs() < 1e-5);
    assert!((v.z - (-6.0)).abs() < 1e-5);

    // Re-board and snipe occupant: carrier remains alive and abandoned.
    events.clear();
    step_one(
        &mut carrier,
        &world,
        pose,
        &[
            board_cmd(51, 1, Vec3::ZERO),
            SeatCommand::KillOccupant {
                occupant: OccupantId(51),
            },
        ],
        &mut events,
    );
    assert!(!carrier.state().destroyed);
    assert!(carrier.state().abandoned);
    assert!(carrier.is_empty());
    assert!(events.contains(&SeatEvent::OccupantKilled {
        seat: 0,
        occupant: OccupantId(51),
        reason: KillReason::External,
    }));
}

fn landed_carrier() -> (SeatCarrier, FlatFloorWorld, CarrierPose) {
    let mut carrier = SeatCarrier::new(CarrierId(7), CarrierSeatConfig::default()).expect("valid");
    let world = FlatFloorWorld::at(0.0);
    let pose = CarrierPose::fixed(Transform::new(Vec3::new(0.0, 2.0, 0.0), Quaternion::IDENTITY));
    let mut events = Vec::new();
    let board_and_eject = [
        board_cmd(1, 1, Vec3::new(0.0, 2.0, 0.0)),
        SeatCommand::EjectOccupant {
            occupant: OccupantId(1),
            deliberate: false,
        },
    ];
    step_one(&mut carrier, &world, pose, &board_and_eject, &mut events);
    for _ in 0..1200 {
        step_one(&mut carrier, &world, pose, &[], &mut events);
    }
    assert!(carrier.state().ejectees[0].is_landed());
    let board = [board_cmd(2, 1, Vec3::new(0.0, 2.0, 0.0))];
    step_one(&mut carrier, &world, pose, &board, &mut events);
    assert_eq!(carrier.seat_of(OccupantId(2)), Some(0));
    (carrier, world, pose)
}

const EJECT_TWO: SeatCommand = SeatCommand::EjectOccupant {
    occupant: OccupantId(2),
    deliberate: false,
};

#[test]
fn an_ejectee_launched_after_landed_ones_are_cleared_keeps_its_launch_tick() {
    let (mut carrier, world, pose) = landed_carrier();
    let commands = [SeatCommand::ClearLandedEjectees, EJECT_TWO];
    step_one(&mut carrier, &world, pose, &commands, &mut Vec::new());
    let ejectees = &carrier.state().ejectees;
    assert_eq!(ejectees.len(), 1);
    assert_eq!(ejectees[0].occupant, OccupantId(2));
    assert_eq!(ejectees[0].airborne_ticks, 0);
}

#[test]
fn an_ejectee_that_evicts_an_older_one_keeps_its_launch_tick() {
    let (carrier, world, pose) = landed_carrier();
    let mut state = carrier.state().clone();
    let old = state.ejectees[0];
    state.ejectees.clear();
    for i in 0..MAX_EJECTEES_PER_CARRIER {
        state.ejectees.push(EjectedBody {
            occupant: OccupantId(100 + i as u64),
            ..old
        });
    }
    let mut carrier = SeatCarrier::from_state(carrier.config().clone(), state).expect("valid state");
    step_one(&mut carrier, &world, pose, &[EJECT_TWO], &mut Vec::new());
    let ejectees = &carrier.state().ejectees;
    assert_eq!(ejectees.len(), MAX_EJECTEES_PER_CARRIER);
    let new = ejectees
        .iter()
        .find(|e| e.occupant == OccupantId(2))
        .expect("launched");
    assert_eq!(new.airborne_ticks, 0);
}
