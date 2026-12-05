// SPDX-License-Identifier: MPL-2.0
//! Spec 104 § 5 and § 10 (ADR-10752): a warm Rig Graph solve pass allocates nothing.
//! The pass is what a gizmo drag runs once per pointer move, so FK, two-bone IK, a FABRIK spine,
//! a constraint and mirror-follow all run here on reused buffers. Allocations are counted, never
//! timed.

use regia_animation::Skeleton;
use regia_animation::demo_rig::{DemoRig, RigNaming, demo_humanoid};
use regia_animation::rig_graph::{
    ConstraintKind, ControlBinding, ControlInput, ControlMode, ControlShape, ControlSpace, MirrorAxis,
    MirrorSetup, RigChain, RigConstraint, RigControl, RigGraphDocument, RigInputs, RigSolveReport,
    RigSolveScratch, RigSolverKind, solve_into,
};
use regia_animation::skeleton::LocalBind;
use regia_core::math::{Quat, Vec3};
use regia_test_utils::alloc_counter::{self, CountingAlloc};

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc::new();

fn control(name: &str, joint: &str, binding: ControlBinding, mode: ControlMode) -> RigControl {
    RigControl {
        name: name.to_string(),
        shape: ControlShape::Sphere,
        size: 0.05,
        color: None,
        space: ControlSpace::Joint {
            joint: joint.to_string(),
            offset: LocalBind::default(),
        },
        binding,
        mode,
        mirror_of: None,
    }
}

fn chain(name: &str, root: &str, tip: &str, solver: RigSolverKind) -> RigChain {
    RigChain {
        name: name.to_string(),
        root: root.to_string(),
        tip: tip.to_string(),
        solver,
        iterations: None,
        tolerance: None,
        limits: None,
    }
}

#[test]
fn warm_rig_graph_solve_allocates_nothing() {
    let skeleton: Skeleton = demo_humanoid(&DemoRig {
        naming: RigNaming::Game,
        ..DemoRig::default()
    })
    .expect("the demo biped builds");
    let effector = |c: &str| ControlBinding::IkEffector { chain: c.to_string() };
    let doc = RigGraphDocument {
        mirror: Some(MirrorSetup {
            axis: MirrorAxis::X,
            pairs: vec![("_l".to_string(), "_r".to_string())],
        }),
        chains: vec![
            chain("ArmL", "upperarm_l", "hand_l", RigSolverKind::TwoBone),
            chain("ArmR", "upperarm_r", "hand_r", RigSolverKind::TwoBone),
            chain("Spine", "pelvis", "head", RigSolverKind::Fabrik),
        ],
        controls: vec![
            control("hand_l", "hand_l", effector("ArmL"), ControlMode::Ik),
            control("hand_r", "hand_r", effector("ArmR"), ControlMode::Ik),
            control("head_ik", "head", effector("Spine"), ControlMode::Ik),
            control(
                "spine_01_fk",
                "spine_01",
                ControlBinding::Fk {
                    joint: "spine_01".to_string(),
                    translate: false,
                },
                ControlMode::Fk,
            ),
            control(
                "neck_fk",
                "neck_01",
                ControlBinding::Fk {
                    joint: "neck_01".to_string(),
                    translate: false,
                },
                ControlMode::Fk,
            ),
        ],
        constraints: vec![RigConstraint {
            name: "neck_aims_hand".to_string(),
            on: "neck_fk".to_string(),
            kind: ConstraintKind::Aim {
                target: "hand_l".to_string(),
                axis: Vec3::NEG_Z,
                up: Some(Vec3::Y),
            },
            weight: 0.5,
            enabled: true,
            maintain_offset: true,
        }],
        ..RigGraphDocument::default()
    };
    let compiled = doc.compile(&skeleton).expect("the rig compiles");
    let hand = compiled.control_index("hand_l").expect("hand");
    let head = compiled.control_index("head_ik").expect("head");
    let spine = compiled.control_index("spine_01_fk").expect("spine");
    let start = skeleton.bind_pose_pose();
    let shoulder = skeleton.globals(&start, None)
        [skeleton.joint_index("upperarm_l").expect("joint") as usize]
        .w_axis
        .truncate();
    // A drag: the goal moves a little every step (fixed steps, no clock).
    let inputs_at = |step: usize, inputs: &mut RigInputs| {
        let s = step as f32 * 0.01;
        inputs.controls.clear();
        inputs.controls.push(ControlInput {
            control: spine,
            translation: None,
            rotation: Some(Quat::from_rotation_y(0.1 + s)),
        });
        inputs.controls.push(ControlInput {
            control: hand,
            translation: Some(shoulder + Vec3::new(-0.3 + s, -0.2, -0.2)),
            rotation: None,
        });
        inputs.controls.push(ControlInput {
            control: head,
            translation: Some(Vec3::new(0.02, 1.55 - s, -0.15)),
            rotation: None,
        });
    };
    let mut inputs = RigInputs {
        controls: Vec::with_capacity(4),
        mirror_follow: true,
    };
    let mut pose = start.clone();
    let mut scratch = RigSolveScratch::default();
    let mut report = RigSolveReport::default();
    for step in 0..4 {
        inputs_at(step, &mut inputs);
        pose.clone_from(&start);
        solve_into(&compiled, &mut pose, &inputs, &mut scratch, &mut report);
    }
    assert!(!report.moved.is_empty() && !report.mirrored_chains.is_empty());
    let ((), stats) = alloc_counter::measure(|| {
        for step in 4..24 {
            inputs_at(step, &mut inputs);
            pose.clone_from(&start);
            solve_into(&compiled, &mut pose, &inputs, &mut scratch, &mut report);
        }
    });
    assert_eq!(stats.allocs, 0, "a warm solve pass allocated ({stats:?})");
}
