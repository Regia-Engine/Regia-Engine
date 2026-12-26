// SPDX-License-Identifier: MPL-2.0
//! Multirotor drone flight acceptance tests (`regia_physics::multirotor`, ADR-15927):
//! - Quad-X and Hex-X hover hold altitude within 0.5 m for 60 s (3600 fixed steps).
//! - Flip-and-burn completes a 180-degree pitch flip in under 1.5 s and decelerates against travel.
//! - Rear boost thruster reaches a 120 m/s chase speed.
//! - After an external shock impulse that tumbles the airframe by at least 2 full rotations,
//!   automatic recovery regains level flight within 5 s.
//! - Fixed-step runs are bit-identical (positions, velocities, rotations, rotor RPMs and loads).
//! - Per-rotor RPM, load, reaction torque and motor spin-up lag are exposed and physical.
//! - Stabilized and Acro modes exhibit distinct attitude vs rate response.
//! - The narrow [`MultirotorBodySeam`] runs standalone without a `PhysicsWorld`.

use std::f32::consts::TAU;

use regia_core::math::{Quat, Vec3};
use regia_physics::aero::AeroEnvironment;
use regia_physics::multirotor::{
    FlightMode, FlightPhase, Multirotor, MultirotorBodySeam, MultirotorBodyState, MultirotorCommand,
    MultirotorConfig, MultirotorImpulse, MultirotorWrench, SpinDirection,
};
use regia_physics::{PhysicsWorld, RigidBodyHandle};

const DT: f32 = 1.0 / 60.0;
const GRAVITY: Vec3 = Vec3::new(0.0, -9.81, 0.0);

fn step_drone(
    physics: &mut PhysicsWorld,
    drone: &mut Multirotor,
    cmd: MultirotorCommand,
    env: &AeroEnvironment,
) {
    drone
        .update(physics, cmd, env, GRAVITY, MultirotorWrench::default(), DT)
        .expect("multirotor update");
    physics.step_simulation(GRAVITY, DT);
}

#[test]
fn quad_hover_holds_altitude_within_half_meter_for_60s() {
    let target_alt = 50.0_f32;
    let mut physics = PhysicsWorld::default();
    let mut drone = Multirotor::spawn(
        &mut physics,
        MultirotorConfig::quad_x(),
        Vec3::new(0.0, target_alt, 0.0),
        Quat::IDENTITY,
        Vec3::ZERO,
    )
    .expect("spawn quad");
    let env = AeroEnvironment::default();
    let cmd = MultirotorCommand {
        mode: FlightMode::Stabilized,
        altitude_hold: true,
        target_altitude: Some(target_alt),
        ..MultirotorCommand::default()
    };

    let mut worst_err = 0.0_f32;
    for _ in 0..3600 {
        step_drone(&mut physics, &mut drone, cmd, &env);
        let alt = drone.telemetry().position.y;
        worst_err = worst_err.max((alt - target_alt).abs());
    }
    assert!(
        worst_err < 0.5,
        "quad hover drifted {worst_err:.4} m from {target_alt} m over 60 s"
    );
    let t = drone.telemetry();
    assert!(t.pitch_rad.abs() < 0.05 && t.roll_rad.abs() < 0.05, "{t:?}");
    assert!(t.rotors.len() == 4);
    assert!(
        t.rotors.iter().all(|r| r.rpm > 4_000.0 && r.load > 0.1),
        "rotors should sustain hover RPM and load: {:?}",
        t.rotors
    );
}

#[test]
fn hex_hover_holds_altitude_within_half_meter_for_60s() {
    let target_alt = 80.0_f32;
    let mut physics = PhysicsWorld::default();
    let mut drone = Multirotor::spawn(
        &mut physics,
        MultirotorConfig::hex_x(),
        Vec3::new(0.0, target_alt, 0.0),
        Quat::IDENTITY,
        Vec3::ZERO,
    )
    .expect("spawn hex");
    let env = AeroEnvironment::default();
    let cmd = MultirotorCommand {
        mode: FlightMode::Stabilized,
        altitude_hold: true,
        target_altitude: Some(target_alt),
        ..MultirotorCommand::default()
    };

    let mut worst_err = 0.0_f32;
    for _ in 0..3600 {
        step_drone(&mut physics, &mut drone, cmd, &env);
        worst_err = worst_err.max((drone.telemetry().position.y - target_alt).abs());
    }
    assert!(
        worst_err < 0.5,
        "hex hover drifted {worst_err:.4} m from {target_alt} m over 60 s"
    );
    assert_eq!(drone.telemetry().rotors.len(), 6);
}

#[test]
fn rear_boost_reaches_120_m_s_chase_speed() {
    let mut physics = PhysicsWorld::default();
    let mut drone = Multirotor::spawn(
        &mut physics,
        MultirotorConfig::quad_x(),
        Vec3::new(0.0, 120.0, 0.0),
        Quat::IDENTITY,
        Vec3::ZERO,
    )
    .expect("spawn quad");
    let env = AeroEnvironment::default();
    let cmd = MultirotorCommand {
        mode: FlightMode::Stabilized,
        altitude_hold: true,
        target_altitude: Some(120.0),
        boost: 1.0,
        ..MultirotorCommand::default()
    };

    let mut max_speed = 0.0_f32;
    for _ in 0..360 {
        step_drone(&mut physics, &mut drone, cmd, &env);
        max_speed = max_speed.max(drone.telemetry().speed);
    }
    assert!(
        max_speed >= 120.0,
        "boosted chase only reached {max_speed:.2} m/s (expected >= 120 m/s)"
    );
    let t = drone.telemetry();
    assert!(t.boost_thrust_n > 200.0, "boost thrust: {}", t.boost_thrust_n);
    assert!(
        t.linear_velocity.z < -100.0,
        "boost should accelerate along forward -Z: {:?}",
        t.linear_velocity
    );
}

#[test]
fn flip_and_burn_completes_180_deg_flip_under_1_5s_and_decelerates() {
    let initial_speed = 90.0_f32;
    let mut physics = PhysicsWorld::default();
    let mut drone = Multirotor::spawn(
        &mut physics,
        MultirotorConfig::quad_x(),
        Vec3::new(0.0, 150.0, 0.0),
        Quat::IDENTITY,
        Vec3::new(0.0, 0.0, -initial_speed),
    )
    .expect("spawn quad");
    let env = AeroEnvironment::default();

    // Brief steady cruise before triggering flip-and-burn.
    let cruise = MultirotorCommand {
        mode: FlightMode::Stabilized,
        altitude_hold: true,
        target_altitude: Some(150.0),
        ..MultirotorCommand::default()
    };
    for _ in 0..10 {
        step_drone(&mut physics, &mut drone, cruise, &env);
    }
    let entry_forward = drone.telemetry().rotation * Vec3::NEG_Z;
    let speed_at_trigger = drone.telemetry().linear_velocity.dot(entry_forward);
    assert!(speed_at_trigger > 70.0, "pre-flip speed: {speed_at_trigger}");

    // Trigger flip-and-burn.
    let trigger = MultirotorCommand {
        trigger_flip_and_burn: true,
        ..cruise
    };
    step_drone(&mut physics, &mut drone, trigger, &env);
    assert_eq!(drone.telemetry().phase, FlightPhase::FlipPitching);

    let mut saw_burning = false;
    let mut min_dot_after_flip = 1.0_f32;
    let mut flip_duration: Option<f32> = None;
    for _ in 0..300 {
        step_drone(&mut physics, &mut drone, cruise, &env);
        let t = drone.telemetry();
        let fwd = t.rotation * Vec3::NEG_Z;
        min_dot_after_flip = min_dot_after_flip.min(fwd.dot(entry_forward));
        if t.phase == FlightPhase::FlipBurning {
            saw_burning = true;
        }
        if flip_duration.is_none() && t.last_flip_duration_s.is_some() {
            flip_duration = t.last_flip_duration_s;
        }
    }

    let dur = flip_duration.expect("180-degree flip must complete");
    assert!(
        dur < 1.5,
        "180-degree pitch flip took {dur:.3} s (acceptance: < 1.5 s)"
    );
    assert!(
        min_dot_after_flip < -0.95,
        "drone never inverted heading by ~180 deg (min forward dot = {min_dot_after_flip:.3})"
    );
    assert!(saw_burning, "flip-and-burn never entered FlipBurning phase");

    let final_speed_along_entry = drone.telemetry().linear_velocity.dot(entry_forward);
    assert!(
        final_speed_along_entry < speed_at_trigger - 35.0,
        "expected strong deceleration against travel: entry {speed_at_trigger:.2} m/s -> final {final_speed_along_entry:.2} m/s"
    );
}

#[test]
fn shock_impulse_tumbles_at_least_two_rotations_and_recovers_within_5s() {
    let mut physics = PhysicsWorld::default();
    let mut drone = Multirotor::spawn(
        &mut physics,
        MultirotorConfig::quad_x(),
        Vec3::new(0.0, 250.0, 0.0),
        Quat::IDENTITY,
        Vec3::new(0.0, 0.0, -30.0),
    )
    .expect("spawn quad");
    let env = AeroEnvironment::default();
    let hold = MultirotorCommand {
        mode: FlightMode::Stabilized,
        altitude_hold: true,
        target_altitude: Some(250.0),
        auto_recovery: true,
        ..MultirotorCommand::default()
    };

    for _ in 0..30 {
        step_drone(&mut physics, &mut drone, hold, &env);
    }

    // Large external shock-wave impulse: strong backward kick + violent multi-axis angular kick
    // (~35 rad/s pitch + ~25 rad/s roll + ~10 rad/s yaw on 0.08/0.14/0.08 kg*m^2 inertia).
    drone
        .apply_impulse(
            &mut physics,
            MultirotorImpulse {
                linear: Vec3::new(40.0, 30.0, 260.0),
                angular: Vec3::new(2.8, 1.4, 2.2),
            },
        )
        .expect("apply shock impulse");

    let mut integrated_angle = 0.0_f32;
    let mut saw_tumble_or_recovery = false;
    let mut recovered_at_s: Option<f32> = None;

    for step in 1..=360 {
        step_drone(&mut physics, &mut drone, hold, &env);
        let t = drone.telemetry();
        if matches!(t.phase, FlightPhase::Tumbling | FlightPhase::Recovering) {
            saw_tumble_or_recovery = true;
            integrated_angle += t.body_rates.length() * DT;
        } else if saw_tumble_or_recovery && recovered_at_s.is_none() {
            recovered_at_s = Some(step as f32 * DT);
            break;
        }
    }

    let rotations = integrated_angle / TAU;
    assert!(
        rotations >= 2.0,
        "shock tumble rotated only {rotations:.2} full turns (expected >= 2.0)"
    );
    let rec_s = recovered_at_s.expect("drone must recover to Normal level flight within 6 s");
    assert!(
        rec_s <= 5.0,
        "tumble recovery took {rec_s:.2} s (acceptance: <= 5.0 s)"
    );
    let t = drone.telemetry();
    let up = t.rotation * Vec3::Y;
    assert!(
        up.y > 0.985,
        "recovered attitude not level: up = {up:?}, pitch = {:.1} deg, roll = {:.1} deg",
        t.pitch_rad.to_degrees(),
        t.roll_rad.to_degrees()
    );
    assert!(
        t.body_rates.length() < 0.75,
        "residual rates too high after recovery: {:?}",
        t.body_rates
    );
}

#[test]
fn fixed_step_simulation_is_bit_deterministic() {
    fn run_once() -> (Vec3, Quat, Vec3, Vec3, Vec<f32>, Vec<f32>, u64) {
        let mut physics = PhysicsWorld::default();
        let mut drone = Multirotor::spawn(
            &mut physics,
            MultirotorConfig::quad_x(),
            Vec3::new(0.0, 100.0, 0.0),
            Quat::IDENTITY,
            Vec3::ZERO,
        )
        .expect("spawn");
        let env = AeroEnvironment {
            wind: Vec3::new(2.5, 0.0, -1.5),
            sea_level_y: 0.0,
        };
        for step in 0..300 {
            if step == 140 {
                drone
                    .apply_impulse(
                        &mut physics,
                        MultirotorImpulse {
                            linear: Vec3::new(15.0, 8.0, 120.0),
                            angular: Vec3::new(2.2, 0.9, 1.8),
                        },
                    )
                    .expect("impulse");
            }
            let cmd = MultirotorCommand {
                mode: FlightMode::Stabilized,
                pitch: if step < 60 { -0.35 } else { 0.0 },
                roll: if (30..90).contains(&step) { 0.2 } else { 0.0 },
                yaw: if (40..80).contains(&step) { 0.4 } else { 0.0 },
                boost: if step < 90 { 0.85 } else { 0.0 },
                trigger_flip_and_burn: step == 95,
                altitude_hold: true,
                target_altitude: Some(100.0),
                auto_recovery: true,
                ..MultirotorCommand::default()
            };
            step_drone(&mut physics, &mut drone, cmd, &env);
        }
        let t = drone.telemetry();
        let rpms: Vec<f32> = t.rotors.iter().map(|r| r.rpm).collect();
        let loads: Vec<f32> = t.rotors.iter().map(|r| r.load).collect();
        (
            t.position,
            t.rotation,
            t.linear_velocity,
            t.angular_velocity,
            rpms,
            loads,
            physics.state_digest(),
        )
    }

    let a = run_once();
    let b = run_once();
    assert_eq!(a.0.to_array().map(f32::to_bits), b.0.to_array().map(f32::to_bits));
    assert_eq!(a.1.to_array().map(f32::to_bits), b.1.to_array().map(f32::to_bits));
    assert_eq!(a.2.to_array().map(f32::to_bits), b.2.to_array().map(f32::to_bits));
    assert_eq!(a.3.to_array().map(f32::to_bits), b.3.to_array().map(f32::to_bits));
    assert_eq!(
        a.4.iter().map(|v| v.to_bits()).collect::<Vec<_>>(),
        b.4.iter().map(|v| v.to_bits()).collect::<Vec<_>>()
    );
    assert_eq!(
        a.5.iter().map(|v| v.to_bits()).collect::<Vec<_>>(),
        b.5.iter().map(|v| v.to_bits()).collect::<Vec<_>>()
    );
    assert_eq!(a.6, b.6);
    // Ensure the drone actually flew (not trivially all zeros).
    assert!(a.0.length() > 10.0, "expected motion, got {:?}", a.0);
}

#[test]
fn per_rotor_rpm_load_reaction_torque_and_motor_lag_are_exposed() {
    let config = MultirotorConfig::quad_x();
    let mut physics = PhysicsWorld::default();
    let mut drone = Multirotor::spawn(
        &mut physics,
        config.clone(),
        Vec3::new(0.0, 50.0, 0.0),
        Quat::IDENTITY,
        Vec3::ZERO,
    )
    .expect("spawn");
    let env = AeroEnvironment::default();

    // Command full collective in Acro mode: motor lag means RPM rises smoothly over several steps,
    // never snapping instantaneously to max_rpm on step 1.
    let full = MultirotorCommand {
        mode: FlightMode::Acro,
        collective: 1.0,
        yaw: 0.6,
        altitude_hold: false,
        auto_recovery: false,
        ..MultirotorCommand::default()
    };
    step_drone(&mut physics, &mut drone, full, &env);
    let rpm_step1 = drone.telemetry().rotors[0].rpm;
    assert!(
        rpm_step1 > config.rotors[0].idle_rpm + 200.0 && rpm_step1 < config.rotors[0].max_rpm * 0.9,
        "motor spin-up lag should produce intermediate RPM on step 1: {rpm_step1}"
    );

    for _ in 0..20 {
        step_drone(&mut physics, &mut drone, full, &env);
    }
    let t = drone.telemetry();
    // Positive yaw (+nose right, -Y torque on body) speeds up CCW rotors relative to CW rotors.
    let ccw_avg: f32 = t
        .rotors
        .iter()
        .filter(|r| r.spin == SpinDirection::Ccw)
        .map(|r| r.rpm)
        .sum::<f32>()
        / 2.0;
    let cw_avg: f32 = t
        .rotors
        .iter()
        .filter(|r| r.spin == SpinDirection::Cw)
        .map(|r| r.rpm)
        .sum::<f32>()
        / 2.0;
    assert!(
        ccw_avg > cw_avg + 100.0,
        "positive yaw right should spin CCW rotors faster than CW: ccw={ccw_avg}, cw={cw_avg}"
    );
    assert!(
        t.body_rates.y < -0.2,
        "reaction torque difference must yaw body right (omega_y < 0): {:?}",
        t.body_rates
    );
    for rotor in &t.rotors {
        assert!(
            rotor.load >= 0.0 && rotor.load <= 1.0,
            "load out of range: {rotor:?}"
        );
        assert!(rotor.normalized_rpm > 0.0 && rotor.normalized_rpm <= 1.0);
    }
}

#[test]
fn stabilized_and_acro_modes_differ_appropriately() {
    let env = AeroEnvironment::default();
    let config = MultirotorConfig::quad_x();
    let hover_col = config.hover_collective(9.81);

    // Stabilized: releasing pitch after tilting returns to level (~0 pitch).
    let mut phys_stab = PhysicsWorld::default();
    let mut stab = Multirotor::spawn(
        &mut phys_stab,
        config.clone(),
        Vec3::new(0.0, 80.0, 0.0),
        Quat::IDENTITY,
        Vec3::ZERO,
    )
    .expect("spawn");
    for _ in 0..30 {
        step_drone(
            &mut phys_stab,
            &mut stab,
            MultirotorCommand {
                mode: FlightMode::Stabilized,
                pitch: 0.6,
                target_altitude: Some(80.0),
                ..MultirotorCommand::default()
            },
            &env,
        );
    }
    let tilted = stab.telemetry().pitch_rad;
    assert!(
        tilted > 0.25,
        "stabilized pitch input should tilt nose up: {tilted}"
    );
    for _ in 0..90 {
        step_drone(
            &mut phys_stab,
            &mut stab,
            MultirotorCommand {
                mode: FlightMode::Stabilized,
                pitch: 0.0,
                target_altitude: Some(80.0),
                ..MultirotorCommand::default()
            },
            &env,
        );
    }
    assert!(
        stab.telemetry().pitch_rad.abs() < 0.08,
        "stabilized should self-level when stick returns to 0: {}",
        stab.telemetry().pitch_rad
    );

    // Acro: releasing pitch after tilting holds the pitched attitude (rate -> 0, not angle -> 0).
    let mut phys_acro = PhysicsWorld::default();
    let mut acro = Multirotor::spawn(
        &mut phys_acro,
        config,
        Vec3::new(0.0, 80.0, 0.0),
        Quat::IDENTITY,
        Vec3::ZERO,
    )
    .expect("spawn");
    for _ in 0..15 {
        step_drone(
            &mut phys_acro,
            &mut acro,
            MultirotorCommand {
                mode: FlightMode::Acro,
                pitch: 0.4,
                collective: hover_col,
                altitude_hold: false,
                auto_recovery: false,
                ..MultirotorCommand::default()
            },
            &env,
        );
    }
    for _ in 0..45 {
        step_drone(
            &mut phys_acro,
            &mut acro,
            MultirotorCommand {
                mode: FlightMode::Acro,
                pitch: 0.0,
                collective: hover_col,
                altitude_hold: false,
                auto_recovery: false,
                ..MultirotorCommand::default()
            },
            &env,
        );
    }
    assert!(
        acro.telemetry().pitch_rad > 0.25,
        "acro mode should hold attitude instead of self-leveling: {}",
        acro.telemetry().pitch_rad
    );
    assert!(
        acro.telemetry().body_rates.x.abs() < 0.25,
        "acro mode should arrest pitch rate on zero stick: {:?}",
        acro.telemetry().body_rates
    );
}

#[test]
fn narrow_body_seam_works_standalone_without_physics_world() {
    /// Minimal standalone rigid-body integrator proving `Multirotor` depends ONLY on
    /// `MultirotorBodySeam` (3 methods) and not on `PhysicsWorld` internals.
    struct ToyBody {
        state: MultirotorBodyState,
        wrench: MultirotorWrench,
    }
    impl MultirotorBodySeam for ToyBody {
        fn read_body(&self, _handle: RigidBodyHandle) -> Option<MultirotorBodyState> {
            Some(self.state)
        }
        fn set_wrench(&mut self, _handle: RigidBodyHandle, wrench: MultirotorWrench) -> bool {
            self.wrench = wrench;
            true
        }
        fn apply_impulse(&mut self, _handle: RigidBodyHandle, impulse: MultirotorImpulse) -> bool {
            self.state.linear_velocity += impulse.linear / self.state.mass;
            self.state.angular_velocity += impulse.angular / self.state.principal_inertia;
            true
        }
    }

    let config = MultirotorConfig::quad_x();
    let handle = RigidBodyHandle::from_raw(1);
    let mut toy = ToyBody {
        state: MultirotorBodyState {
            translation: Vec3::new(0.0, 20.0, 0.0),
            rotation: Quat::IDENTITY,
            linear_velocity: Vec3::ZERO,
            angular_velocity: Vec3::ZERO,
            mass: config.mass,
            center_of_mass: config.center_of_mass,
            principal_inertia: config.inertia,
        },
        wrench: MultirotorWrench::default(),
    };
    let mut drone = Multirotor::attach(config, handle, toy.state.translation, Quat::IDENTITY, Vec3::ZERO)
        .expect("attach");
    let env = AeroEnvironment::default();
    let cmd = MultirotorCommand {
        mode: FlightMode::Stabilized,
        altitude_hold: true,
        target_altitude: Some(20.0),
        ..MultirotorCommand::default()
    };

    for _ in 0..180 {
        drone
            .update(&mut toy, cmd, &env, GRAVITY, MultirotorWrench::default(), DT)
            .expect("update");
        let acc = GRAVITY + toy.wrench.force / toy.state.mass;
        toy.state.linear_velocity += acc * DT;
        toy.state.translation += toy.state.linear_velocity * DT;
    }
    assert!(
        (toy.state.translation.y - 20.0).abs() < 0.25,
        "standalone seam hover drifted: y = {}",
        toy.state.translation.y
    );
}

#[test]
fn wind_gust_disturbance_and_velocity_setpoint_tracking() {
    let config = MultirotorConfig::quad_x();
    let mut physics = PhysicsWorld::default();
    let mut drone = Multirotor::spawn(
        &mut physics,
        config,
        Vec3::new(0.0, 80.0, 0.0),
        Quat::IDENTITY,
        Vec3::ZERO,
    )
    .expect("spawn");
    let windy = AeroEnvironment {
        wind: Vec3::new(10.0, 0.0, -4.0),
        sea_level_y: 0.0,
    };
    let hover = MultirotorCommand {
        mode: FlightMode::Stabilized,
        altitude_hold: true,
        target_altitude: Some(80.0),
        ..MultirotorCommand::default()
    };
    let mut max_alt_err = 0.0_f32;
    for _ in 0..300 {
        step_drone(&mut physics, &mut drone, hover, &windy);
        max_alt_err = max_alt_err.max((drone.telemetry().position.y - 80.0).abs());
    }
    assert!(max_alt_err < 0.5, "crosswind hover drifted by {max_alt_err:.3} m");

    // Command a 3D velocity setpoint matching a fast moving target along -Z with gentle descent.
    let target_vel = Vec3::new(0.0, -3.0, -60.0);
    let chase = MultirotorCommand {
        mode: FlightMode::Stabilized,
        target_velocity: Some(target_vel),
        altitude_hold: false,
        ..MultirotorCommand::default()
    };
    for _ in 0..300 {
        step_drone(&mut physics, &mut drone, chase, &AeroEnvironment::default());
    }
    let vel = drone.telemetry().linear_velocity;
    assert!(
        (vel.z - target_vel.z).abs() < 6.0 && (vel.y - target_vel.y).abs() < 2.0,
        "velocity setpoint tracking missed target {target_vel:?}: got {vel:?}"
    );
}

#[test]
fn octocopter_custom_layout_and_non_finite_input_safety() {
    use regia_physics::multirotor::{MultirotorError, RotorConfig};

    let mut octo = MultirotorConfig::hex_x();
    octo.mass = 8.0;
    octo.inertia = Vec3::new(0.28, 0.45, 0.28);
    octo.rotors.clear();
    let arm = 0.55_f32;
    for i in 0..8_usize {
        let angle = (i as f32 + 0.5) * (std::f32::consts::TAU / 8.0);
        let spin = if i.is_multiple_of(2) {
            SpinDirection::Ccw
        } else {
            SpinDirection::Cw
        };
        octo.rotors.push(RotorConfig {
            position: Vec3::new(arm * angle.sin(), 0.05, -arm * angle.cos()),
            spin,
            max_thrust_n: 32.0,
            max_rpm: 12_500.0,
            idle_rpm: 1_250.0,
            torque_ratio_m: 0.036,
            spin_up_tau_s: 0.05,
            spin_down_tau_s: 0.08,
        });
    }

    let mut physics = PhysicsWorld::default();
    let mut drone = Multirotor::spawn(
        &mut physics,
        octo,
        Vec3::new(0.0, 40.0, 0.0),
        Quat::IDENTITY,
        Vec3::ZERO,
    )
    .expect("octocopter spawn");
    let env = AeroEnvironment::default();

    // Non-finite impulse is refused cleanly without poisoning state.
    let err = drone
        .apply_impulse(
            &mut physics,
            MultirotorImpulse {
                linear: Vec3::new(f32::NAN, 0.0, 0.0),
                angular: Vec3::ZERO,
            },
        )
        .expect_err("NaN impulse must fail");
    assert_eq!(err, MultirotorError::InvalidPose);

    // Non-finite command fields are sanitized to safe finite defaults and the octocopter hovers.
    let bad_cmd = MultirotorCommand {
        mode: FlightMode::Stabilized,
        pitch: f32::NAN,
        roll: f32::INFINITY,
        yaw: f32::NEG_INFINITY,
        boost: f32::NAN,
        altitude_hold: true,
        target_altitude: Some(40.0),
        ..MultirotorCommand::default()
    };
    let t0 = std::time::Instant::now();
    for _ in 0..300 {
        step_drone(&mut physics, &mut drone, bad_cmd, &env);
    }
    let cpu_us_per_step = t0.elapsed().as_secs_f64() * 1.0e6 / 300.0;
    let t = drone.telemetry();
    assert_eq!(t.rotors.len(), 8);
    assert!(t.position.is_finite() && t.linear_velocity.is_finite());
    assert!(
        (t.position.y - 40.0).abs() < 0.5,
        "octocopter hover drifted: y = {}",
        t.position.y
    );
    eprintln!("DRONE_CPU_OCTO_METRICS us_per_step={cpu_us_per_step:.2}");
}
