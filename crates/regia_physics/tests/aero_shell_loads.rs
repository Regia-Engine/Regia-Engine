// SPDX-License-Identifier: MPL-2.0
//! Forces and torques of the aerodynamic shell against published values, energy and stability.

mod aero_shell_support;

use aero_shell_support::{Random, aircraft_parts, box_shell, finned_body, moving, sphere_shell};
use regia_core::math::{Quat, Vec3};
use regia_physics::aero::shell::{AeroShell, shell_loads};
use regia_physics::aero::{AeroEnvironment, ISA_SEA_LEVEL_DENSITY};
use std::f32::consts::PI;

const SPEED: f32 = 20.0;

/// Dynamic pressure at [`SPEED`].
fn pressure() -> f32 {
    0.5 * ISA_SEA_LEVEL_DENSITY * SPEED * SPEED
}

/// Force on a shell that moves at `velocity` through still air without turning.
fn force(shell: &AeroShell, velocity: Vec3) -> Vec3 {
    let motion = moving(Quat::IDENTITY, velocity, Vec3::ZERO);
    shell_loads(shell, &motion, &AeroEnvironment::default(), Vec3::ZERO).force
}

/// Lift and drag of a shell flying toward −z at `angle` radians, nose up for a positive angle.
fn lift_and_drag(shell: &AeroShell, angle: f32) -> (f32, f32) {
    let flight = Vec3::new(0.0, -angle.sin(), -angle.cos());
    let up = Vec3::new(0.0, angle.cos(), -angle.sin());
    let load = force(shell, flight * SPEED);
    (load.dot(up), -load.dot(flight))
}

fn plate(span: f32) -> AeroShell {
    box_shell(&[(Vec3::ZERO, Vec3::new(span, 0.02, 1.0))])
}

#[test]
fn flat_plate_lift_slope_matches_helmbold() {
    for aspect in [1.0_f32, 2.0, 4.0, 8.0] {
        let shell = plate(aspect);
        let angle = 2.0_f32.to_radians();
        let (up, _) = lift_and_drag(&shell, angle);
        let (down, _) = lift_and_drag(&shell, -angle);
        let slope = (up - down) / (2.0 * angle * pressure() * aspect);
        let helmbold = 2.0 * PI * aspect / (2.0 + (aspect * aspect + 4.0).sqrt());
        println!("aspect {aspect}: slope {slope}, Helmbold {helmbold}");
        assert!(
            (slope / helmbold - 1.0).abs() < 0.15,
            "aspect {aspect}: {slope} against {helmbold}"
        );
    }
}

#[test]
fn sphere_drag_near_measured() {
    let shell = sphere_shell(0.5, 50, 51);
    let area = PI * 0.25;
    for flight in [Vec3::X, Vec3::Y, Vec3::new(0.6, 0.0, 0.8)] {
        let load = force(&shell, flight * SPEED);
        let drag = -load.dot(flight) / (pressure() * area);
        println!("sphere along {flight}: {drag}");
        assert!((drag / 0.47 - 1.0).abs() < 0.2, "{drag}");
        assert!((load + flight * drag * pressure() * area).length() < 0.05 * pressure() * area);
    }
}

#[test]
fn cube_drag_near_measured() {
    let shell = box_shell(&[(Vec3::ZERO, Vec3::ONE)]);
    let drag = -force(&shell, Vec3::Z * SPEED).z / pressure();
    println!("cube face on: {drag}");
    assert!((drag / 1.05 - 1.0).abs() < 0.2, "{drag}");
}

#[test]
fn stall_is_smooth() {
    for aspect in [1.0_f32, 4.0, 8.0] {
        let shell = plate(aspect);
        let loads: Vec<Vec3> = (0..=720)
            .map(|step| {
                let angle = (step as f32 * 0.25).to_radians();
                force(&shell, Vec3::new(0.0, -angle.sin(), -angle.cos()) * SPEED)
            })
            .collect();
        let peak = loads.iter().map(|f| f.length()).fold(0.0, f32::max);
        let jump = loads
            .windows(2)
            .map(|w| (w[1] - w[0]).length())
            .fold(0.0, f32::max);
        println!("aspect {aspect}: peak {peak} N, largest step {jump} N");
        // A straight rise to the peak over 90 degrees is 0.3 % per step.
        assert!(
            jump < 0.04 * peak,
            "aspect {aspect}: a step of {jump} N with a peak of {peak} N"
        );
        // The lift does fall past the stall.
        let lift = |degrees: f32| lift_and_drag(&shell, degrees.to_radians()).0;
        let best = (0..90).map(|d| lift(d as f32)).fold(0.0, f32::max);
        assert!(best > lift(75.0) * 1.5);
        assert!(lift(90.0).abs() < 0.02 * peak);
    }
}

#[test]
fn still_air_takes_energy_only() {
    let shells = [
        box_shell(&aircraft_parts()),
        box_shell(&finned_body(1.7)),
        plate(4.0),
        sphere_shell(0.5, 16, 12),
    ];
    let mut random = Random(0x5eed);
    let mut moved = 0;
    for state in 0..10_000 {
        let shell = &shells[state % shells.len()];
        let motion = moving(random.rotation(), random.vector() * 80.0, random.vector() * 12.0);
        let center_of_mass = random.vector() * 0.5;
        let loads = shell_loads(shell, &motion, &AeroEnvironment::default(), center_of_mass);
        let power = loads.force.dot(motion.linear_velocity) + loads.torque.dot(motion.angular_velocity);
        assert!(power <= 0.0, "state {state}: {power} W from {motion:?}");
        moved += usize::from(power < 0.0);
    }
    assert!(moved > 9_990, "almost every state loses energy, {moved} did");
}

/// Torque about the vertical when a body along z meets the air from a little to the side, positive
/// when it turns the nose into the wind.
fn restoring_torque(fins_z: f32) -> f32 {
    let shell = box_shell(&finned_body(fins_z));
    let slip = 4.0_f32.to_radians();
    // Moving toward −z and +x: the nose must turn toward +x, which is a negative turn about y.
    let motion = moving(
        Quat::IDENTITY,
        Vec3::new(slip.sin(), 0.0, -slip.cos()) * SPEED,
        Vec3::ZERO,
    );
    -shell_loads(&shell, &motion, &AeroEnvironment::default(), Vec3::ZERO)
        .torque
        .y
}

#[test]
fn fins_aft_weathervane() {
    let torque = restoring_torque(1.7);
    assert!(torque > 1.0, "{torque} N m");
}

#[test]
fn fins_forward_diverge() {
    let torque = restoring_torque(-1.7);
    assert!(torque < -1.0, "{torque} N m");
}

#[test]
fn spin_decays_without_a_damping_term() {
    let shell = box_shell(&aircraft_parts());
    let (inertia, step) = (3_000.0_f32, 1.0 / 60.0);
    for axis in [Vec3::X, Vec3::Y, Vec3::Z] {
        let mut spin = 3.0_f32;
        let mut angle = 0.0_f32;
        for _ in 0..600 {
            let motion = moving(Quat::from_axis_angle(axis, angle), Vec3::ZERO, axis * spin);
            let torque = shell_loads(&shell, &motion, &AeroEnvironment::default(), Vec3::ZERO).torque;
            let next = spin + torque.dot(axis) / inertia * step;
            assert!(next < spin && next > 0.0, "spin about {axis}: {spin} to {next}");
            spin = next;
            angle += spin * step;
        }
        println!("spin about {axis} after 10 s: {spin}");
        assert!(spin < 2.9, "spin about {axis} after 10 s: {spin}");
    }
}

/// Only the motion through the air matters, and turning body and motion together turns the loads.
#[test]
fn loads_follow_the_relative_wind_and_the_pose() {
    let shell = box_shell(&aircraft_parts());
    let velocity = Vec3::new(3.0, -2.0, -40.0);
    let wind = Vec3::new(5.0, 1.0, -7.0);
    let still = shell_loads(
        &shell,
        &moving(Quat::IDENTITY, velocity, Vec3::ZERO),
        &AeroEnvironment::default(),
        Vec3::ZERO,
    );
    let air = AeroEnvironment {
        wind,
        ..AeroEnvironment::default()
    };
    let windy = shell_loads(
        &shell,
        &moving(Quat::IDENTITY, velocity + wind, Vec3::ZERO),
        &air,
        Vec3::ZERO,
    );
    assert!((windy.force - still.force).length() < 1e-3 * still.force.length());
    let turn = Quat::from_xyzw(0.36, 0.48, 0.0, 0.8);
    let turned = shell_loads(
        &shell,
        &moving(turn, turn * velocity, Vec3::ZERO),
        &AeroEnvironment::default(),
        Vec3::ZERO,
    );
    assert!((turned.force - turn * still.force).length() < 1e-3 * still.force.length());
    assert!((turned.torque - turn * still.torque).length() < 1e-3 * still.torque.length());
    let broken = moving(Quat::IDENTITY, Vec3::NAN, Vec3::ZERO);
    let none = shell_loads(&shell, &broken, &AeroEnvironment::default(), Vec3::ZERO);
    assert_eq!((none.force, none.torque), (Vec3::ZERO, Vec3::ZERO));
}

#[test]
fn thickness_ratio_transition_is_continuous() {
    let angle = 5.0_f32.to_radians();
    let ratios = [0.10_f32, 0.14, 0.16, 0.20, 0.24, 0.26, 0.30, 0.36, 0.42, 0.50];
    let mut lifts = Vec::new();
    for ratio in ratios {
        let shell = box_shell(&[(Vec3::ZERO, Vec3::new(2.0, ratio, 1.0))]);
        if ratio <= 0.14 {
            assert_eq!(shell.sections().len(), 1, "thin ratio {ratio}");
        }
        if ratio >= 0.42 {
            assert!(shell.sections().is_empty(), "bluff ratio {ratio}");
        }
        let (lift, _) = lift_and_drag(&shell, angle);
        lifts.push(lift);
    }
    // Full thin lift decays monotonically across 0.15..0.40 with no cliff at 0.25.
    assert!(lifts[0] > 5.0 * lifts[ratios.len() - 1], "{lifts:?}");
    for w in lifts.windows(2) {
        assert!(w[1] <= w[0] + 1e-2 * lifts[0], "non-monotonic lifts: {lifts:?}");
    }
    let across_quarter = (lifts[4] - lifts[5]).abs();
    assert!(
        across_quarter < 0.25 * lifts[0],
        "cliff across ratio 0.25: {across_quarter} vs peak {}",
        lifts[0]
    );
}

#[test]
fn opposed_transition_is_continuous_and_dissipative() {
    let angle = 5.0_f32.to_radians();
    // Symmetrically tapered wedges with half-angles from 0° (parallel) to 40° (opposed = 0.766).
    let half_angles_deg = [0.0_f32, 10.0, 20.0, 25.0, 27.0, 32.0, 40.0];
    let mut lifts = Vec::new();
    for half_deg in half_angles_deg {
        let half_rad = half_deg.to_radians();
        let leading = 0.02_f32;
        let chord = 1.0_f32;
        let trailing = leading + chord * half_rad.tan();
        let half_span = 1.5_f32;
        let points = [
            Vec3::new(-half_span, -leading, -0.5 * chord),
            Vec3::new(half_span, -leading, -0.5 * chord),
            Vec3::new(-half_span, leading, -0.5 * chord),
            Vec3::new(half_span, leading, -0.5 * chord),
            Vec3::new(-half_span, -trailing, 0.5 * chord),
            Vec3::new(half_span, -trailing, 0.5 * chord),
            Vec3::new(-half_span, trailing, 0.5 * chord),
            Vec3::new(half_span, trailing, 0.5 * chord),
        ];
        let mut source = regia_physics::aero::shell::ShellSource::new();
        source.add_convex(&points).expect("wedge");
        let shell = AeroShell::scan(&source).expect("scan");
        let (lift, _) = lift_and_drag(&shell, angle);
        lifts.push(lift);
        // Blended patches in still air must still only take energy.
        let mut random = Random(half_deg.to_bits() as u64 + 1);
        for _ in 0..128 {
            let motion = moving(random.rotation(), random.vector() * 50.0, random.vector() * 8.0);
            let loads = shell_loads(&shell, &motion, &AeroEnvironment::default(), Vec3::ZERO);
            let power = loads.force.dot(motion.linear_velocity) + loads.torque.dot(motion.angular_velocity);
            assert!(power <= 0.0, "half angle {half_deg}°: positive power {power}");
        }
    }
    assert!(lifts[0] > 3.0 * lifts[lifts.len() - 1], "{lifts:?}");
    let across_old_cliff = (lifts[3] - lifts[4]).abs();
    assert!(
        across_old_cliff < 0.25 * lifts[0],
        "cliff across opposed=0.9: {across_old_cliff} vs peak {}",
        lifts[0]
    );
}

#[test]
fn bridging_gap_transition_is_continuous() {
    let angle = 2.0_f32.to_radians();
    // Sweep across the solid-bridge fade band (1.5..2.5 chords) so aspect ratio transitions
    // smoothly from a joined wing down to two separate wing halves without a step jump.
    let gaps = [1.60_f32, 1.75, 1.90, 2.05, 2.20, 2.35, 2.50, 2.70];
    let mut lifts = Vec::new();
    for gap in gaps {
        let half_gap = 0.5 * gap;
        let shell = box_shell(&[
            (Vec3::ZERO, Vec3::new(gap, 0.6, 1.2)),
            (Vec3::new(-(half_gap + 1.0), 0.0, 0.0), Vec3::new(2.0, 0.04, 1.0)),
            (Vec3::new(half_gap + 1.0, 0.0, 0.0), Vec3::new(2.0, 0.04, 1.0)),
        ]);
        let (lift, _) = lift_and_drag(&shell, angle);
        lifts.push(lift);
    }
    assert!(lifts[0] > 1.5 * lifts[lifts.len() - 1], "{lifts:?}");
    for w in lifts.windows(2) {
        assert!(
            w[1] <= w[0] + 0.03 * lifts[0],
            "non-monotonic bridge lifts: {lifts:?}"
        );
    }
    let max_step = lifts
        .windows(2)
        .map(|w| (w[0] - w[1]).abs())
        .fold(0.0_f32, f32::max);
    assert!(
        max_step < 0.25 * lifts[0],
        "bridge jump {max_step} vs peak {}: {lifts:?}",
        lifts[0]
    );
}
