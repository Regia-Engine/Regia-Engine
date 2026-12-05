// SPDX-License-Identifier: MPL-2.0
//! The `.animgraph.ron` v5 `FullBodyIk` and `HandGrip` nodes (ADR-10498) allocate nothing per frame
//! once warm: their joints resolve once per rig and their solves run on kept buffers.

use std::collections::HashMap;

use regia_animation::Skeleton;
use regia_animation::chain_ik::ChainSolver;
use regia_animation::clip::AnimationClip;
use regia_animation::eval::{ClipLibrary, EvalContext, EvalReuse, GraphInstance, evaluate_graph};
use regia_animation::graph::{
    AnimGraph, AnimNode, ClipNode, FullBodyEffector, FullBodyIkNode, HandGripNode, IkTarget,
};
use regia_animation::params::{ParamDecl, ParamValue, ParameterSet};
use regia_animation::pose::Pose;
use regia_animation::skeleton::LocalBind;
use regia_core::math::{Quat, Vec3};
use regia_ecs::prelude::Entity;
use regia_test_utils::alloc_counter::{self, CountingAlloc};

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc::new();

/// Pelvis, spine, two straight arms along ∓X and a head.
fn rig() -> Skeleton {
    let names = [
        "pelvis",
        "spine",
        "r_shoulder",
        "r_elbow",
        "r_hand",
        "l_shoulder",
        "l_elbow",
        "l_hand",
        "head",
    ];
    let parents = vec![
        None,
        Some(0),
        Some(1),
        Some(2),
        Some(3),
        Some(1),
        Some(5),
        Some(6),
        Some(1),
    ];
    let offsets = [
        Vec3::new(0.0, 1.0, 0.0),
        Vec3::new(0.0, 0.3, 0.0),
        Vec3::new(-0.2, 0.0, 0.0),
        Vec3::new(-0.3, 0.0, 0.0),
        Vec3::new(-0.3, 0.0, 0.0),
        Vec3::new(0.2, 0.0, 0.0),
        Vec3::new(0.3, 0.0, 0.0),
        Vec3::new(0.3, 0.0, 0.0),
        Vec3::new(0.0, 0.25, 0.0),
    ];
    let binds = offsets
        .iter()
        .map(|&translation| LocalBind {
            translation,
            ..LocalBind::default()
        })
        .collect();
    Skeleton::from_local_bind(names.iter().map(|s| s.to_string()).collect(), parents, binds).expect("rig")
}

fn clip() -> AnimNode {
    AnimNode::Clip(ClipNode {
        clip: "idle".into(),
        looping: true,
        speed: 1.0,
        sync_group: None,
    })
}

fn parameters() -> Vec<ParamDecl> {
    vec![
        ParamDecl("Right".into(), ParamValue::Vec3(Vec3::ZERO)),
        ParamDecl("Head".into(), ParamValue::Vec3(Vec3::ZERO)),
        ParamDecl("Weight".into(), ParamValue::Float(0.8)),
    ]
}

/// A grip over a two-effector full-body IK (the right arm from the spine and the head).
fn v5_graph() -> AnimGraph {
    AnimGraph {
        parameters: parameters(),
        root: AnimNode::HandGrip(HandGripNode {
            inner: Box::new(AnimNode::FullBodyIk(FullBodyIkNode {
                inner: Box::new(clip()),
                effectors: vec![
                    FullBodyEffector {
                        root: "spine".into(),
                        tip: "r_hand".into(),
                        target: IkTarget::Param("Right".into()),
                        pole: None,
                        weight_param: None,
                    },
                    FullBodyEffector {
                        root: "spine".into(),
                        tip: "head".into(),
                        target: IkTarget::Param("Head".into()),
                        pole: None,
                        weight_param: Some("Weight".into()),
                    },
                ],
                solver: ChainSolver::Fabrik,
                passes: 4,
                iterations: 24,
                tolerance: 1e-3,
                limits: None,
                weight_param: Some("Weight".into()),
            })),
            hand: ["l_shoulder".into(), "l_elbow".into(), "l_hand".into()],
            attach: "r_hand".into(),
            offset: Vec3::new(0.05, 0.0, 0.0),
            rotation: Quat::from_rotation_y(0.4),
            pole: None,
            weight_param: None,
        }),
    }
}

fn allocations_of(graph: &AnimGraph, frames: usize, ik_debug: bool) -> u64 {
    let skeleton = rig();
    let mut clips = ClipLibrary::new();
    clips.insert(AnimationClip::empty("idle", 1.0));
    let mut params = graph.default_parameters();
    let sockets = HashMap::new();
    let mut instance = GraphInstance::from_node(&graph.root);
    let mut reuse = EvalReuse::default();
    reuse.set_ik_debug(ik_debug);
    let mut scratch: Vec<Pose> = Vec::new();
    let mut pose = Pose::from_identity(skeleton.len());
    let mut step = |frame: usize, params: &mut ParameterSet| {
        let a = frame as f32 * 0.1;
        params.set_vec3("Right", Vec3::new(0.1 * a.cos(), 1.2, -0.4 + 0.05 * a.sin()));
        params.set_vec3("Head", Vec3::new(0.05 * a.sin(), 1.55, -0.1));
        let mut ctx = EvalContext::new(
            &skeleton,
            &clips,
            params,
            1.0 / 60.0,
            Entity::PLACEHOLDER,
            &sockets,
            std::mem::take(&mut scratch),
        )
        .with_reuse(std::mem::take(&mut reuse));
        evaluate_graph(graph, &mut instance, &mut ctx, &mut pose).expect("evaluate");
        reuse = ctx.take_reuse();
        scratch = ctx.finish().scratch;
    };
    for frame in 0..8 {
        step(frame, &mut params);
    }
    let ((), stats) = alloc_counter::measure(|| {
        for frame in 8..8 + frames {
            step(frame, &mut params);
        }
    });
    stats.allocs
}

#[test]
fn full_body_ik_and_hand_grip_add_no_allocation_per_frame() {
    let plain = AnimGraph {
        parameters: parameters(),
        root: clip(),
    };
    let base = allocations_of(&plain, 120, false);
    for ik_debug in [false, true] {
        let with_v5 = allocations_of(&v5_graph(), 120, ik_debug);
        assert_eq!(
            with_v5,
            base,
            "the v5 IK nodes added {} allocations over 120 warm frames (IK debug {ik_debug})",
            with_v5 as i64 - base as i64
        );
    }
}
