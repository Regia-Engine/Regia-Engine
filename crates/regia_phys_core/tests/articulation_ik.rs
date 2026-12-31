// SPDX-License-Identifier: MPL-2.0
//! Inverse kinematics: an arm reaches a pose it can reach, honors the axis mask and the joint
//! limits, and leaves the velocities alone.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use regia_phys_core::articulation::{Articulation, IkOptions, JointKind, LinkDef, LinkJoint};
use regia_phys_core::linalg::{Mat3, Transform};
use regia_phys_core::{PinnedLibm, Quaternion, Vec3};

/// An arm of `joints` revolute links of 0.3 m along x. Each joint axis is turned a quarter turn
/// about the arm from the one before, so the arm bends both ways; with `twist` the frames are also
/// tilted about y, so the end link can turn about every axis.
fn arm(joints: u32, twist: bool) -> Articulation {
    let math = PinnedLibm;
    let quarter = Quaternion::from_axis_angle(Vec3::X, core::f32::consts::FRAC_PI_2, &math);
    let tilt = Quaternion::from_axis_angle(Vec3::Y, 0.6, &math);
    let mut links = Vec::new();
    for i in 0..joints {
        let turn = if twist { quarter.mul_quat(tilt) } else { quarter };
        let parent_frame = if i == 0 {
            Transform::IDENTITY
        } else {
            Transform::new(Vec3::new(0.3, 0.0, 0.0), turn)
        };
        links.push(LinkDef {
            key: i,
            parent: i.checked_sub(1),
            joint: LinkJoint::new(JointKind::Revolute, parent_frame, Transform::IDENTITY),
            mass: 1.0,
            center_of_mass: Vec3::new(0.15, 0.0, 0.0),
            inertia: Mat3::diagonal(1.0e-3, 8.0e-3, 8.0e-3),
        });
    }
    Articulation::new(&links, &math).unwrap()
}

/// The angle between two rotations, in radians (small-angle form).
fn rotation_gap(a: Quaternion, b: Quaternion) -> f32 {
    let d = a.mul_quat(b.conjugate());
    2.0 * d.v.length()
}

#[test]
fn arm_reaches_a_pose_it_can_reach() {
    let math = PinnedLibm;
    let mut arm = arm(7, true);
    let last = arm.link_count() - 1;
    let goal = [0.4, -0.5, 0.7, 0.3, -0.6, 0.5, 0.2];
    arm.set_positions(&goal, &math).unwrap();
    let target = arm.link_pose(last);

    let start = [0.2, -0.3, 0.5, 0.5, -0.4, 0.3, 0.0];
    arm.set_positions(&start, &math).unwrap();
    let speeds = [0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7];
    arm.set_velocities(&speeds).unwrap();
    let away = (arm.link_pose(last).p - target.p).length();
    assert!(away > 0.05, "the start is already at the target ({away} m)");

    let options = IkOptions {
        damping: 0.05,
        max_iterations: 200,
        ..IkOptions::default()
    };
    let outcome = arm.inverse_kinematics(last, target, &options, &math);
    println!("7-joint arm: {outcome:?}");
    assert!(outcome.converged, "no convergence: {outcome:?}");
    let pose = arm.link_pose(last);
    assert!((pose.p - target.p).length() <= 1.0e-3);
    assert!(rotation_gap(pose.q, target.q) <= 2.0e-3);
    assert_eq!(
        arm.velocities(),
        &speeds,
        "inverse kinematics changed the velocities"
    );
    assert!(arm.positions().iter().all(|x| x.is_finite()));
}

#[test]
fn position_only_target_leaves_the_rotation_free() {
    let math = PinnedLibm;
    let mut arm = arm(4, false);
    let last = arm.link_count() - 1;
    arm.set_positions(&[0.3, 0.4, -0.5, 0.6], &math).unwrap();
    // A reachable position, with a rotation the arm cannot have there.
    let reachable = arm.link_pose(last);
    let flipped = Quaternion::from_axis_angle(Vec3::Y, 2.0, &math).mul_quat(reachable.q);
    let target = Transform::new(reachable.p, flipped);
    arm.set_positions(&[0.1, 0.2, -0.2, 0.3], &math).unwrap();

    let options = IkOptions {
        damping: 0.05,
        max_iterations: 200,
        constrained_axes: IkOptions::POSITION,
        ..IkOptions::default()
    };
    let outcome = arm.inverse_kinematics(last, target, &options, &math);
    println!("position-only: {outcome:?}");
    assert!(outcome.converged, "no convergence: {outcome:?}");
    assert!(outcome.angular_error == 0.0, "a free axis counted as an error");
    assert!((arm.link_pose(last).p - target.p).length() <= 1.0e-3);
}

#[test]
fn inverse_kinematics_stays_inside_the_limits_when_asked() {
    let math = PinnedLibm;
    let build = || {
        let mut arm = arm(4, false);
        for dof in 0..arm.dof_count() {
            let axis = arm.axis_mut(dof);
            axis.enable_limit = true;
            axis.lower = -0.25;
            axis.upper = 0.25;
        }
        arm
    };
    // A pose that needs joints far outside ±0.25 rad.
    let mut free = arm(4, false);
    let last = free.link_count() - 1;
    free.set_positions(&[0.9, -0.8, 0.7, 0.9], &math).unwrap();
    let target = free.link_pose(last);

    let mut options = IkOptions {
        damping: 0.05,
        max_iterations: 100,
        constrained_axes: IkOptions::POSITION,
        ..IkOptions::default()
    };
    let mut loose = build();
    let reached = loose.inverse_kinematics(last, target, &options, &math);
    assert!(
        reached.converged,
        "without limits the target is reachable: {reached:?}"
    );
    assert!(loose.positions().iter().any(|x| x.abs() > 0.25));

    options.respect_limits = true;
    let mut held = build();
    let outcome = held.inverse_kinematics(last, target, &options, &math);
    println!("with limits: {outcome:?}");
    assert!(
        held.positions().iter().all(|x| x.abs() <= 0.25),
        "a joint left its limits: {:?}",
        held.positions()
    );
    assert!(
        !outcome.converged,
        "the target cannot be reached inside the limits"
    );
    assert_eq!(outcome.iterations, 100);
    // It still got closer than where it started.
    let start = (build().link_pose(last).p - target.p).length();
    assert!(
        outcome.linear_error < start,
        "error {} from a start of {start}",
        outcome.linear_error
    );
}

#[test]
fn a_target_already_met_takes_no_iteration() {
    let math = PinnedLibm;
    let mut arm = arm(5, true);
    let last = arm.link_count() - 1;
    let pose = [0.3, 0.1, -0.4, 0.2, 0.5];
    arm.set_positions(&pose, &math).unwrap();
    let target = arm.link_pose(last);
    let outcome = arm.inverse_kinematics(last, target, &IkOptions::default(), &math);
    assert!(outcome.converged);
    assert_eq!(outcome.iterations, 0);
    assert_eq!(arm.positions(), &pose);
}
