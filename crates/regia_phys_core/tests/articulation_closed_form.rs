// SPDX-License-Identifier: MPL-2.0
//! Articulations against closed forms from classical mechanics: the pendulum period, the energy of
//! a double pendulum, and sign checks of the gravity, centrifugal, Coriolis and gyroscopic terms
//! against textbook equations of motion.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use regia_phys_core::articulation::{Articulation, JointKind, LinkDef, LinkJoint, StepInput};
use regia_phys_core::linalg::{Mat3, Transform};
use regia_phys_core::{PinnedLibm, Quaternion, Vec3};

const G: f32 = 9.81;
const GRAVITY: Vec3 = Vec3::new(0.0, -G, 0.0);
const DT: f32 = 1.0 / 60.0;

/// A uniform rod of `length` hinged at its top end about z, hanging along -y at angle zero. `at`
/// places the hinge in the parent link's frame (the world for a root).
fn rod(key: u32, parent: Option<u32>, at: Vec3, length: f32, mass: f32) -> LinkDef {
    let about_center = mass * length * length / 12.0;
    LinkDef {
        key,
        parent,
        joint: LinkJoint::new(
            JointKind::Revolute,
            Transform::from_translation(at),
            Transform::IDENTITY,
        ),
        mass,
        center_of_mass: Vec3::new(0.0, -0.5 * length, 0.0),
        inertia: Mat3::diagonal(about_center, 0.0, about_center),
    }
}

/// The complete elliptic integral of the first kind `K(k)`, by the arithmetic-geometric mean.
fn elliptic_k(k: f64) -> f64 {
    let mut a = 1.0;
    let mut b = libm::sqrt(1.0 - k * k);
    for _ in 0..40 {
        let mean = 0.5 * (a + b);
        b = libm::sqrt(a * b);
        a = mean;
    }
    core::f64::consts::PI / (2.0 * a)
}

/// The mean period of the rod pendulum released from rest at `amplitude`, timed between upward
/// zero crossings of the angle over 30 s at 60 Hz with 4 substeps.
fn measured_period(amplitude: f32) -> f64 {
    let math = PinnedLibm;
    let mut pendulum = Articulation::new(&[rod(0, None, Vec3::ZERO, 1.5, 2.0)], &math).unwrap();
    pendulum.set_positions(&[amplitude], &math).unwrap();
    let input = StepInput::new(DT, 4, GRAVITY);
    let dt = f64::from(DT);
    let mut crossings = Vec::new();
    let mut before = f64::from(pendulum.positions()[0]);
    for step in 0..1800_u32 {
        pendulum.step(&input, &math);
        let after = f64::from(pendulum.positions()[0]);
        if before < 0.0 && after >= 0.0 {
            // Linear interpolation of the crossing inside the step.
            crossings.push((f64::from(step) + before / (before - after)) * dt);
        }
        before = after;
    }
    assert!(
        crossings.len() >= 4,
        "the pendulum did not swing: {} crossings",
        crossings.len()
    );
    let periods = (crossings.len() - 1) as f64;
    (crossings[crossings.len() - 1] - crossings[0]) / periods
}

#[test]
fn articulation_pendulum_period_matches_closed_form() {
    // A rod of length 1.5 m about its end is a simple pendulum of length 2/3 of that.
    let equivalent_length = 1.0_f64;
    for amplitude in [0.1_f32, 1.0, 2.5] {
        let k = libm::sin(0.5 * f64::from(amplitude));
        let exact = 4.0 * libm::sqrt(equivalent_length / f64::from(G)) * elliptic_k(k);
        let measured = measured_period(amplitude);
        let error = (measured - exact).abs() / exact;
        println!(
            "amplitude {amplitude} rad: period {measured:.6} s, closed form {exact:.6} s, error {error:.2e}"
        );
        assert!(
            error < 0.005,
            "amplitude {amplitude}: period {measured} s against {exact} s"
        );
    }
}

fn double_pendulum(math: &PinnedLibm) -> Articulation {
    let links = [
        rod(0, None, Vec3::ZERO, 1.0, 1.0),
        rod(1, Some(0), Vec3::new(0.0, -1.0, 0.0), 1.0, 1.0),
    ];
    Articulation::new(&links, math).unwrap()
}

fn energy(articulation: &Articulation) -> f64 {
    articulation.kinetic_energy() + articulation.potential_energy(GRAVITY)
}

/// The largest departure of the total energy from its starting value over 20 s at 60 Hz with 4
/// substeps, as a fraction of the energy the start holds above the hanging rest pose.
fn energy_error(start: [f32; 2]) -> f64 {
    let math = PinnedLibm;
    let rest = energy(&double_pendulum(&math));
    let mut pendulum = double_pendulum(&math);
    pendulum.set_positions(&start, &math).unwrap();
    let initial = energy(&pendulum);
    let available = initial - rest;
    assert!(available > 1.0, "the start must hold energy above rest");
    let input = StepInput::new(DT, 4, GRAVITY);
    let mut worst = 0.0_f64;
    for _ in 0..1200 {
        pendulum.step(&input, &math);
        let error = (energy(&pendulum) - initial).abs() / available;
        if error > worst {
            worst = error;
        }
    }
    worst
}

#[test]
fn articulation_double_pendulum_energy_drift() {
    for start in [[1.570_796_4_f32, 0.0], [2.0, 1.0], [3.0, 0.5]] {
        let worst = energy_error(start);
        println!("start {start:?}: largest energy error {:.4} %", worst * 100.0);
        assert!(
            worst < 0.01,
            "start {start:?}: energy moved by {} %",
            worst * 100.0
        );
    }
}

#[test]
fn gravity_torque_on_a_pendulum_has_the_textbook_sign() {
    // θ̈ = −(g / L) sin θ for the equivalent simple pendulum of length L = 1 m.
    let math = PinnedLibm;
    let mut pendulum = Articulation::new(&[rod(0, None, Vec3::ZERO, 1.5, 2.0)], &math).unwrap();
    for angle in [-2.0_f32, -0.4, 0.3, 1.2, 2.8] {
        pendulum.set_positions(&[angle], &math).unwrap();
        let mut accel = [0.0];
        pendulum.forward_dynamics(GRAVITY, &mut accel).unwrap();
        let expected = -f64::from(G) * libm::sin(f64::from(angle));
        assert!(
            (f64::from(accel[0]) - expected).abs() < 1.0e-4,
            "angle {angle}: {} against {expected}",
            accel[0]
        );
    }
}

#[test]
fn bead_on_a_turning_rod_matches_the_lagrangian() {
    // A rod turning about z carries a bead that slides along it. With the rod inertia I, the bead
    // mass m and inertia J, radius r and angle θ:
    //   r̈ = r θ̇²                         (centrifugal)
    //   (I + J + m r²) θ̈ = −2 m r ṙ θ̇     (Coriolis)
    let math = PinnedLibm;
    let (rod_inertia, bead_mass, bead_inertia) = (0.7_f32, 1.3_f32, 0.05_f32);
    let links = [
        LinkDef {
            key: 0,
            parent: None,
            joint: LinkJoint::new(JointKind::Revolute, Transform::IDENTITY, Transform::IDENTITY),
            mass: 2.0,
            center_of_mass: Vec3::ZERO,
            inertia: Mat3::diagonal(rod_inertia, rod_inertia, rod_inertia),
        },
        LinkDef {
            key: 1,
            parent: Some(0),
            joint: LinkJoint::new(JointKind::Prismatic, Transform::IDENTITY, Transform::IDENTITY),
            mass: bead_mass,
            center_of_mass: Vec3::ZERO,
            inertia: Mat3::diagonal(bead_inertia, bead_inertia, bead_inertia),
        },
    ];
    let mut tree = Articulation::new(&links, &math).unwrap();
    for (angle, radius, spin, slide) in [
        (0.3_f32, 0.8_f32, 1.5_f32, 0.4_f32),
        (-1.1, 1.4, -2.0, 0.9),
        (2.0, 0.5, 0.7, -1.2),
    ] {
        tree.set_positions(&[angle, radius], &math).unwrap();
        tree.set_velocities(&[spin, slide]).unwrap();
        let mut accel = [0.0; 2];
        tree.forward_dynamics(Vec3::ZERO, &mut accel).unwrap();
        let radial = radius * spin * spin;
        let turning = -2.0 * bead_mass * radius * slide * spin
            / (rod_inertia + bead_inertia + bead_mass * radius * radius);
        assert!(
            (accel[1] - radial).abs() < 1.0e-4,
            "radial {} against {radial}",
            accel[1]
        );
        assert!(
            (accel[0] - turning).abs() < 1.0e-4,
            "turning {} against {turning}",
            accel[0]
        );
    }

    // The angular momentum about the axis, (I + J + m r²) θ̇, is constant while the bead slides out.
    tree.set_positions(&[0.0, 0.5], &math).unwrap();
    tree.set_velocities(&[2.0, 0.3]).unwrap();
    let momentum = |tree: &Articulation| {
        let r = f64::from(tree.positions()[1]);
        let total = f64::from(rod_inertia) + f64::from(bead_inertia) + f64::from(bead_mass) * r * r;
        total * f64::from(tree.velocities()[0])
    };
    let before = momentum(&tree);
    let input = StepInput::new(DT, 4, Vec3::ZERO);
    for _ in 0..120 {
        tree.step(&input, &math);
    }
    assert!(tree.positions()[1] > 1.0, "the bead slides outward");
    let after = momentum(&tree);
    assert!(
        (after - before).abs() < 2.0e-3 * before.abs(),
        "angular momentum {before} became {after}"
    );
}

fn free_body(math: &PinnedLibm, center_of_mass: Vec3) -> Articulation {
    let body = LinkDef {
        key: 7,
        parent: None,
        joint: LinkJoint::new(JointKind::Free, Transform::IDENTITY, Transform::IDENTITY),
        mass: 2.0,
        center_of_mass,
        inertia: Mat3::diagonal(1.0, 2.0, 3.0),
    };
    Articulation::new(&[body], math).unwrap()
}

/// The world angular momentum about the center of mass of the free body.
fn free_body_momentum(body: &Articulation) -> Vec3 {
    let q: Quaternion = body.link_pose(0).q;
    let local = q.inv_rotate(body.link_angular_velocity(0));
    q.rotate(Mat3::diagonal(1.0, 2.0, 3.0).mul_v(local))
}

#[test]
fn torque_free_body_obeys_eulers_equations() {
    // With principal inertias (1, 2, 3) and the body on the world axes, Euler's equations give
    //   α = I⁻¹ (−ω × I ω),
    // and the center of mass does not accelerate, so the joint origin, at −c from it, has
    //   a = −α × c − ω × (ω × c).
    let math = PinnedLibm;
    let offset = Vec3::new(0.2, -0.1, 0.3);
    let mut body = free_body(&math, offset);
    let omega = Vec3::new(0.9, -1.4, 0.6);
    body.set_velocities(&[0.3, 0.1, -0.2, omega.x, omega.y, omega.z])
        .unwrap();
    let mut accel = [0.0; 6];
    body.forward_dynamics(Vec3::ZERO, &mut accel).unwrap();

    let momentum = Vec3::new(omega.x, 2.0 * omega.y, 3.0 * omega.z);
    let torque = -omega.cross(momentum);
    let alpha = Vec3::new(torque.x, torque.y / 2.0, torque.z / 3.0);
    let linear = -alpha.cross(offset) - omega.cross(omega.cross(offset));
    let expected = [linear.x, linear.y, linear.z, alpha.x, alpha.y, alpha.z];
    for (got, want) in accel.iter().zip(expected) {
        assert!(
            (got - want).abs() < 1.0e-4,
            "acceleration {accel:?} against {expected:?}"
        );
    }

    // Stepped without forces, the body keeps its world angular momentum and energy while it tumbles
    // about its intermediate axis, and its center of mass moves in a straight line.
    let start_momentum = free_body_momentum(&body);
    let start_energy = body.kinetic_energy();
    let start_center = body.link_center_of_mass(0);
    let velocity = body.link_linear_velocity(0);
    let input = StepInput::new(DT, 4, Vec3::ZERO);
    for _ in 0..600 {
        body.step(&input, &math);
    }
    let drift = (free_body_momentum(&body) - start_momentum).length() / start_momentum.length();
    assert!(drift < 5.0e-3, "angular momentum moved by {drift}");
    let energy_drift = (body.kinetic_energy() - start_energy).abs() / start_energy;
    assert!(energy_drift < 5.0e-3, "kinetic energy moved by {energy_drift}");
    let expected_center = start_center + velocity.scale(10.0);
    let miss = (body.link_center_of_mass(0) - expected_center).length();
    assert!(
        miss < 5.0e-3,
        "the center of mass left its straight line by {miss} m"
    );
}

#[test]
fn free_body_under_gravity_is_a_projectile() {
    let math = PinnedLibm;
    let mut body = free_body(&math, Vec3::ZERO);
    body.set_velocities(&[3.0, 4.0, -1.0, 0.0, 0.0, 0.0]).unwrap();
    let input = StepInput::new(DT, 4, GRAVITY);
    for _ in 0..90 {
        body.step(&input, &math);
    }
    // 1.5 s of flight: x = v t + g t² / 2.
    let t = 1.5_f32;
    let expected = Vec3::new(3.0 * t, 4.0 * t - 0.5 * G * t * t, -t);
    let miss = (body.link_center_of_mass(0) - expected).length();
    assert!(miss < 1.0e-3, "projectile missed by {miss} m");
    assert!((body.velocities()[1] - (4.0 - G * t)).abs() < 1.0e-3);
}

#[test]
fn prismatic_joint_falls_along_its_axis() {
    // A slider on an axis tilted 30° below the horizontal accelerates at g sin 30°, and armature
    // adds to its mass.
    let math = PinnedLibm;
    let tilt = Quaternion::from_axis_angle(Vec3::Z, -core::f32::consts::FRAC_PI_6, &math);
    let mut joint = LinkJoint::new(
        JointKind::Prismatic,
        Transform::new(Vec3::ZERO, tilt),
        Transform::IDENTITY,
    );
    let slider = |joint| LinkDef {
        key: 0,
        parent: None,
        joint,
        mass: 2.0,
        center_of_mass: Vec3::new(0.1, 0.2, 0.0),
        inertia: Mat3::diagonal(0.1, 0.1, 0.1),
    };
    let mut plain = Articulation::new(&[slider(joint)], &math).unwrap();
    let mut accel = [0.0];
    plain.forward_dynamics(GRAVITY, &mut accel).unwrap();
    assert!(
        (accel[0] - 0.5 * G).abs() < 1.0e-4,
        "slide acceleration {}",
        accel[0]
    );

    joint.axes[0].armature = 2.0;
    let mut geared = Articulation::new(&[slider(joint)], &math).unwrap();
    geared.forward_dynamics(GRAVITY, &mut accel).unwrap();
    assert!(
        (accel[0] - 0.25 * G).abs() < 1.0e-4,
        "slide acceleration with armature {}",
        accel[0]
    );
}
