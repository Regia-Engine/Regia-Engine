// SPDX-License-Identifier: MPL-2.0
//! The whole-body solver against poses worked out in double precision by a separate program (see
//! `fixtures/whole_body_vectors.rs` for how), and its parts against hand-checkable numbers.

#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "fixtures/retarget_rigs.rs"]
mod rigs;
#[path = "fixtures/whole_body_vectors.rs"]
mod vectors;

use regia_animation::pose::Pose;
use regia_animation::retarget::{RetargetOptions, RetargetProfile, RetargetSolver, Retargeter};
use regia_animation::retarget_live::{LivePose, LiveRetargetSettings, LiveRetargeter};
use regia_animation::retarget_solve::{root_height_correction, scaled_effector, smooth_joint_filter};
use regia_core::math::{Quat, Vec3};
use rigs::{SOURCE, TARGET};
use vectors::{FRAMES, Frame};

fn source_pose(bind: &Pose, frame: &Frame) -> Pose {
    let mut pose = bind.clone();
    for (rotation, vector) in pose.rotations.iter_mut().zip(&frame.source) {
        *rotation = Quat::from_scaled_axis(Vec3::from(*vector));
    }
    pose.translations[1] = Vec3::from(frame.source_hips);
    pose
}

/// The largest joint rotation error in degrees, with its joint, and the hips' distance in meters.
fn error(pose: &Pose, frame: &Frame) -> (f32, usize, f32) {
    let (mut worst, mut joint) = (0.0f32, 0);
    for (j, (got, want)) in pose.rotations.iter().zip(&frame.target).enumerate() {
        // The arc cosine of a dot product near 1 is noise in single precision; the vector part of
        // the difference is not.
        let apart = Quat::from_array(*want).normalize().inverse() * *got;
        let angle = 2.0 * apart.xyz().length().min(1.0).asin().to_degrees();
        if angle > worst {
            (worst, joint) = (angle, j);
        }
    }
    (
        worst,
        joint,
        pose.translations[1].distance(Vec3::from(frame.target_hips)),
    )
}

fn run(solver: RetargetSolver) -> Vec<(f32, usize, f32)> {
    let (source, target) = (rigs::rig(&SOURCE), rigs::rig(&TARGET));
    let options = RetargetOptions {
        solver,
        ..RetargetOptions::default()
    };
    let retargeter = Retargeter::with_options(
        &source,
        &RetargetProfile::guess_humanoid(&source),
        &target,
        &RetargetProfile::guess_humanoid(&target),
        &options,
    )
    .expect("pairs");
    let mut live = LiveRetargeter::new(retargeter, LiveRetargetSettings::default());
    let bind = source.bind_pose_pose();
    let mut out = target.bind_pose_pose();
    FRAMES
        .iter()
        .map(|frame| {
            live.push(&LivePose::new(&source_pose(&bind, frame), 1.0 / 60.0), &mut out);
            error(&out, frame)
        })
        .collect()
}

#[test]
fn solver_port_matches_reference_vectors() {
    for (k, (angle, joint, hips)) in run(RetargetSolver::WholeBody).into_iter().enumerate() {
        assert!(
            angle < 0.2,
            "frame {k}: {} is off by {angle} degrees",
            rigs::NAMES[joint]
        );
        assert!(hips < 1e-3, "frame {k}: the hips are off by {hips} m");
    }
    // The vectors are far from the plain transfer, so matching them takes the solver.
    for (k, (angle, _, _)) in run(RetargetSolver::Transfer).into_iter().enumerate() {
        assert!(
            angle > 5.0,
            "frame {k}: the transfer is only {angle} degrees away"
        );
    }
}

#[test]
fn solver_parts_match_reference_vectors() {
    let near = |got: f32, want: f32| assert!((got - want).abs() < 1e-4, "{got} is not {want}");

    let limit = 95f32.to_radians();
    for (value, want) in [
        (0.0, 0.0),
        (0.6, 0.0),
        (1.2, 0.022_172),
        (1.6, 0.787_680),
        (-1.6, -0.787_680),
        (2.4, 2.4),
    ] {
        near(smooth_joint_filter(value, -limit, limit, 1.0, 1.0), want);
    }
    for (value, want) in [(-0.2, 0.0), (0.5, 0.0), (1.9, 0.313_514), (-1.0, -0.131_240)] {
        near(smooth_joint_filter(value, -0.4, 1.2, 0.1, 0.1), want);
    }

    let place = scaled_effector(
        Vec3::new(0.2, 1.0, -0.1),
        Vec3::new(0.5, 0.4, 0.3),
        Quat::from_scaled_axis(Vec3::new(0.3, -0.7, 0.5)),
        Vec3::new(0.02, -0.05, 0.1),
        1.25,
    );
    assert!(
        place.distance(Vec3::new(0.610_962, 0.422_301, 0.456_644)) < 1e-5,
        "{place}"
    );

    let feet = [
        (0.10, 0.07, Vec3::new(0.1, -0.9, 0.2)),
        (0.12, 0.13, Vec3::new(-0.05, -0.8, -0.3)),
    ];
    near(root_height_correction(&feet, 0.015, 0.8), 0.010_262);
}
