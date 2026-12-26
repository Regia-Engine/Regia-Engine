// SPDX-License-Identifier: MPL-2.0
//! Unit property tests for [`BodySolver`]: monotone objective descent across Levenberg-Marquardt
//! iterations on diverse synthetic rigs and poses (ADR-17142).

use super::*;
use crate::retarget::{RetargetOptions, RetargetProfile, RetargetSolver, Retargeter, TransferScratch};
use crate::skeleton::LocalBind;

const NAMES: [&str; 20] = [
    "root",
    "hips",
    "spine",
    "chest",
    "neck",
    "head",
    "left_upper_arm",
    "left_forearm",
    "left_hand",
    "right_upper_arm",
    "right_forearm",
    "right_hand",
    "left_thigh",
    "left_calf",
    "left_foot",
    "left_toes",
    "right_thigh",
    "right_calf",
    "right_foot",
    "right_toes",
];

const PARENTS: [Option<u32>; 20] = [
    None,
    Some(0),
    Some(1),
    Some(2),
    Some(3),
    Some(4),
    Some(3),
    Some(6),
    Some(7),
    Some(3),
    Some(9),
    Some(10),
    Some(1),
    Some(12),
    Some(13),
    Some(14),
    Some(1),
    Some(16),
    Some(17),
    Some(18),
];

struct BodySpec {
    name: &'static str,
    ankle: f32,
    thigh: f32,
    calf: f32,
    hip_x: f32,
    spine: f32,
    neck: f32,
    shoulder_x: f32,
    upper_arm: f32,
    forearm: f32,
}

const BODIES: [BodySpec; 5] = [
    BodySpec {
        name: "standard",
        ankle: 0.10,
        thigh: 0.40,
        calf: 0.40,
        hip_x: 0.10,
        spine: 0.25,
        neck: 0.20,
        shoulder_x: 0.18,
        upper_arm: 0.28,
        forearm: 0.28,
    },
    BodySpec {
        name: "tall",
        ankle: 0.06,
        thigh: 0.60,
        calf: 0.50,
        hip_x: 0.12,
        spine: 0.30,
        neck: 0.22,
        shoulder_x: 0.22,
        upper_arm: 0.30,
        forearm: 0.36,
    },
    BodySpec {
        name: "stocky",
        ankle: 0.07,
        thigh: 0.30,
        calf: 0.28,
        hip_x: 0.16,
        spine: 0.36,
        neck: 0.16,
        shoulder_x: 0.25,
        upper_arm: 0.22,
        forearm: 0.20,
    },
    BodySpec {
        name: "lanky",
        ankle: 0.08,
        thigh: 0.65,
        calf: 0.60,
        hip_x: 0.08,
        spine: 0.20,
        neck: 0.24,
        shoulder_x: 0.15,
        upper_arm: 0.36,
        forearm: 0.38,
    },
    BodySpec {
        name: "uneven",
        ankle: 0.14,
        thigh: 0.32,
        calf: 0.52,
        hip_x: 0.11,
        spine: 0.28,
        neck: 0.18,
        shoulder_x: 0.20,
        upper_arm: 0.38,
        forearm: 0.22,
    },
];

fn build_rig(b: &BodySpec) -> Skeleton {
    let v = Vec3::new;
    let hips = b.ankle + b.thigh + b.calf + 0.2 * b.hip_x;
    let shoulder = |side: f32| v(side * b.shoulder_x, b.shoulder_x * 0.9, 0.0);
    let hip = |side: f32| v(side * b.hip_x, -0.2 * b.hip_x, 0.0);
    let offsets = [
        Vec3::ZERO,
        v(0.0, hips, 0.0),
        v(0.0, 0.1, 0.0),
        v(0.0, b.spine, 0.0),
        v(0.0, b.neck, 0.0),
        v(0.0, 0.1, 0.0),
        shoulder(-1.0),
        v(-b.upper_arm, 0.0, 0.0),
        v(-b.forearm, 0.0, 0.0),
        shoulder(1.0),
        v(b.upper_arm, 0.0, 0.0),
        v(b.forearm, 0.0, 0.0),
        hip(-1.0),
        v(0.0, -b.thigh, 0.0),
        v(0.0, -b.calf, 0.0),
        v(0.0, -b.ankle, -1.2 * b.ankle),
        hip(1.0),
        v(0.0, -b.thigh, 0.0),
        v(0.0, -b.calf, 0.0),
        v(0.0, -b.ankle, -1.2 * b.ankle),
    ];
    let binds = offsets
        .iter()
        .map(|&translation| LocalBind {
            translation,
            rotation: Quat::IDENTITY,
            scale: Vec3::ONE,
        })
        .collect();
    Skeleton::from_local_bind(
        NAMES.iter().map(|n| (*n).to_string()).collect(),
        PARENTS.to_vec(),
        binds,
    )
    .expect("rig")
}

/// Synthetic pose sequence covering walks, asymmetric reaches and rotations past joint limits.
fn test_poses(source: &Skeleton) -> Vec<Pose> {
    let mut poses = Vec::new();
    for frame in 0..8usize {
        let mut pose = source.bind_pose_pose();
        let phase = frame as f32 * 0.65;
        let (s, c) = det::sin_cos(phase);
        pose.translations[1] += Vec3::new(0.08 * s, -0.06 - 0.03 * c, -0.12 * frame as f32);
        pose.rotations[1] = det::quat_from_axis_angle(Vec3::Y, 0.25 * s);
        pose.rotations[2] = det::quat_from_axis_angle(Vec3::X, 0.2 * c);
        pose.rotations[3] =
            det::quat_from_axis_angle(Vec3::Y, 0.35 * s) * det::quat_from_axis_angle(Vec3::Z, 0.15 * c);
        // On frame 4, deliberately exceed head and shoulder limits to exercise limit and filter terms.
        let extreme = if frame == 4 { 2.4 } else { 0.4 };
        pose.rotations[5] = det::quat_from_axis_angle(Vec3::Y, extreme * s);
        pose.rotations[6] = det::quat_from_axis_angle(Vec3::Z, 1.1 + 0.5 * s)
            * det::quat_from_axis_angle(Vec3::X, extreme * 0.6);
        pose.rotations[7] = det::quat_from_axis_angle(Vec3::Y, -0.8 - 0.3 * c);
        pose.rotations[9] =
            det::quat_from_axis_angle(Vec3::Z, -1.0 - 0.4 * c) * det::quat_from_axis_angle(Vec3::X, -0.5 * s);
        pose.rotations[10] = det::quat_from_axis_angle(Vec3::Y, 0.7 + 0.3 * s);
        pose.rotations[12] = det::quat_from_axis_angle(Vec3::X, 0.5 * s);
        pose.rotations[13] = det::quat_from_axis_angle(Vec3::X, -0.6 - 0.3 * c.abs());
        pose.rotations[16] = det::quat_from_axis_angle(Vec3::X, -0.45 * s);
        pose.rotations[17] = det::quat_from_axis_angle(Vec3::X, -0.4 - 0.2 * s.abs());
        poses.push(pose);
    }
    poses
}

/// Runs one solve pass of `BodySolver`, returning each `minimize` call's per-iteration objective
/// history together with its filter weight.
fn solve_with_cost_traces(
    solver: &mut BodySolver,
    skeleton: &Skeleton,
    source_globals: &[Mat4],
    pose: &mut Pose,
) -> Vec<(f32, Vec<f64>)> {
    skeleton.globals_into(pose, None, &mut solver.globals);
    let hips_place = position_of(solver.globals[solver.hips]);
    solver.set_goals(source_globals, hips_place);
    let mut traces: Vec<(f32, Vec<f64>)> = Vec::new();
    let mut run_pass = |solver: &mut BodySolver, pose: &mut Pose, weight: f32| {
        let mut history = Vec::new();
        solver.minimize_observed(skeleton, pose, weight, |c| history.push(c));
        traces.push((weight, history));
    };
    if solver.started {
        let hips_local = pose.translations[solver.hips];
        let transferred = solver.assemble(skeleton, pose, FILTER_WEIGHT, false);
        for (j, previous) in solver.joints.iter().zip(&mut solver.previous_rotations) {
            std::mem::swap(&mut pose.rotations[j.joint], previous);
        }
        solver.move_hips_by(skeleton, pose, solver.previous_hips);
        let continued = solver.assemble(skeleton, pose, FILTER_WEIGHT, false);
        if transferred < continued {
            for (j, previous) in solver.joints.iter().zip(&solver.previous_rotations) {
                pose.rotations[j.joint] = *previous;
            }
            pose.translations[solver.hips] = hips_local;
        }
        run_pass(solver, pose, FILTER_WEIGHT);
    } else {
        for _ in 0..START_PASSES {
            run_pass(solver, pose, 0.0);
        }
        for k in 1..=START_RAMP {
            run_pass(solver, pose, FILTER_WEIGHT * k as f32 / START_RAMP as f32);
        }
        solver.started = true;
    }
    for (j, previous) in solver.joints.iter().zip(&mut solver.previous_rotations) {
        *previous = pose.rotations[j.joint];
    }
    skeleton.globals_into(pose, None, &mut solver.globals);
    solver.previous_hips = position_of(solver.globals[solver.hips]) - hips_place;
    solver.stand_on_feet(skeleton, pose);
    for j in &solver.joints {
        let local = pose.rotations[j.joint];
        if j.excess(local).length() > CLAMP_EPSILON {
            pose.rotations[j.joint] = j.limit.constrain(local, j.bind, j.bone_axis);
        }
    }
    traces
}

#[test]
fn objective_never_increases_across_solver_iterations() {
    let source = build_rig(&BODIES[0]);
    let poses = test_poses(&source);
    let mut strict_decreases = 0usize;
    let mut checked_steps = 0usize;

    for target_spec in &BODIES {
        let target = build_rig(target_spec);
        let options = RetargetOptions {
            solver: RetargetSolver::WholeBody,
            ..RetargetOptions::default()
        };
        let rt = Retargeter::with_options(
            &source,
            &RetargetProfile::guess_humanoid(&source),
            &target,
            &RetargetProfile::guess_humanoid(&target),
            &options,
        )
        .expect("pairs");
        let mut solver = BodySolver::new(&rt).expect("solver");
        let mut scratch = TransferScratch::default();
        let mut out = target.bind_pose_pose();

        for (frame, src_pose) in poses.iter().enumerate() {
            rt.retarget_pose_scaled(src_pose, &mut out, None, &mut scratch);
            let traces = solve_with_cost_traces(&mut solver, rt.target(), &scratch.source_globals, &mut out);
            assert!(
                !traces.is_empty(),
                "{} frame {frame}: no passes recorded",
                target_spec.name
            );

            let mut prev_zero_pass_end: Option<f64> = None;
            for (pass_idx, (weight, costs)) in traces.iter().enumerate() {
                assert!(
                    !costs.is_empty(),
                    "{} frame {frame} pass {pass_idx}",
                    target_spec.name
                );
                for &c in costs {
                    assert!(
                        c.is_finite() && c >= 0.0,
                        "{} frame {frame} pass {pass_idx}: bad cost {c}",
                        target_spec.name
                    );
                }
                for pair in costs.windows(2) {
                    assert!(
                        pair[1] <= pair[0],
                        "{} frame {frame} pass {pass_idx} (filter_weight {weight}): objective increased {} -> {}",
                        target_spec.name,
                        pair[0],
                        pair[1]
                    );
                    checked_steps += 1;
                    if pair[1] < pair[0] {
                        strict_decreases += 1;
                    }
                }
                // Consecutive start passes share filter_weight == 0.0, so cost never rises across them either.
                if *weight == 0.0 {
                    if let Some(prev_end) = prev_zero_pass_end {
                        assert!(
                            costs[0] <= prev_end + 1e-12,
                            "{} frame {frame} pass {pass_idx}: zero-filter cost rose across passes {prev_end} -> {}",
                            target_spec.name,
                            costs[0]
                        );
                    }
                    prev_zero_pass_end = costs.last().copied();
                }
            }
        }
    }
    assert!(checked_steps > 100, "exercised {checked_steps} LM steps");
    assert!(
        strict_decreases > 20,
        "control: objective strictly decreased in {strict_decreases} steps"
    );
}
