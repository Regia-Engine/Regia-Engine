// SPDX-License-Identifier: MPL-2.0
//! The `.animgraph.ron` v5 IK nodes (format batch 3, KI-AN-001, ADR-10433 and ADR-10498):
//! multi-effector `FullBodyIk` and `HandGrip`, evaluated on a fixed pose.

use std::collections::HashMap;

use regia_animation::Skeleton;
use regia_animation::chain_ik::ChainSolver;
use regia_animation::clip::AnimationClip;
use regia_animation::debug::{IkNodeKind, graph_debug_with_ik};
use regia_animation::eval::{ClipLibrary, EvalContext, EvalReuse, GraphInstance, evaluate_graph};
use regia_animation::graph::{
    ANIMGRAPH_FORMAT_VERSION, AnimGraph, AnimNode, ClipNode, FullBodyEffector, FullBodyIkNode, HandGripNode,
    IkTarget,
};
use regia_animation::params::{ParamDecl, ParamValue, ParameterSet};
use regia_animation::pose::Pose;
use regia_animation::skeleton::LocalBind;
use regia_core::math::{Mat4, Quat, Vec3};
use regia_ecs::prelude::Entity;

const PELVIS: usize = 0;
const SPINE: usize = 1;
const R_SHOULDER: usize = 2;
const R_ELBOW: usize = 3;
const R_HAND: usize = 4;
const L_SHOULDER: usize = 5;
const L_ELBOW: usize = 6;
const L_HAND: usize = 7;
const HEAD: usize = 8;

/// Pelvis at 1 m, spine 0.3 m above it, both arms straight out along ∓X (0.2 m shoulder offset,
/// 0.3 m upper arm, 0.3 m forearm), head 0.25 m above the spine.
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

/// A chain whose local offsets are the bone vectors (identity bind rotations).
fn bind_rig(names: &[&str], parents: Vec<Option<u32>>, offsets: &[Vec3]) -> Skeleton {
    let binds = offsets
        .iter()
        .map(|&translation| LocalBind {
            translation,
            ..LocalBind::default()
        })
        .collect();
    Skeleton::from_local_bind(names.iter().map(|s| (*s).to_string()).collect(), parents, binds).expect("rig")
}

fn idle() -> Box<AnimNode> {
    Box::new(AnimNode::Clip(ClipNode {
        clip: "idle".into(),
        looping: true,
        speed: 1.0,
        sync_group: None,
    }))
}

/// The right hand's target: in front of the chest, inside both arms' reach.
const HAND_TARGET: Vec3 = Vec3::new(0.0, 1.2, -0.4);
/// The left hand's grip in the right hand's frame (a two-handed hold).
const GRIP_OFFSET: Vec3 = Vec3::new(0.05, 0.0, 0.0);

fn grip_rotation() -> Quat {
    Quat::from_rotation_y(0.5)
}

fn effector(root: &str, tip: &str, target: &str, weight: Option<&str>) -> FullBodyEffector {
    FullBodyEffector {
        root: root.into(),
        tip: tip.into(),
        target: IkTarget::Param(target.into()),
        pole: None,
        weight_param: weight.map(str::to_string),
    }
}

fn body(inner: Box<AnimNode>, effectors: Vec<FullBodyEffector>, passes: u32) -> AnimNode {
    AnimNode::FullBodyIk(FullBodyIkNode {
        inner,
        effectors,
        solver: ChainSolver::Fabrik,
        passes,
        iterations: 64,
        tolerance: 1e-4,
        limits: None,
        weight_param: Some("BodyWeight".into()),
    })
}

fn grip(inner: Box<AnimNode>) -> AnimNode {
    AnimNode::HandGrip(HandGripNode {
        inner,
        hand: ["l_shoulder".into(), "l_elbow".into(), "l_hand".into()],
        attach: "r_hand".into(),
        offset: GRIP_OFFSET,
        rotation: grip_rotation(),
        pole: None,
        weight_param: Some("GripWeight".into()),
    })
}

fn params() -> Vec<ParamDecl> {
    vec![
        ParamDecl("HandTarget".into(), ParamValue::Vec3(HAND_TARGET)),
        ParamDecl("LeftTarget".into(), ParamValue::Vec3(Vec3::ZERO)),
        ParamDecl("HandWeight".into(), ParamValue::Float(1.0)),
        ParamDecl("BodyWeight".into(), ParamValue::Float(1.0)),
        ParamDecl("GripWeight".into(), ParamValue::Float(1.0)),
    ]
}

/// `HandGrip` over `FullBodyIk` (one effector, the right arm) over an idle clip.
fn grip_over_body() -> AnimGraph {
    AnimGraph {
        parameters: params(),
        root: grip(Box::new(body(
            idle(),
            vec![effector("r_shoulder", "r_hand", "HandTarget", Some("HandWeight"))],
            4,
        ))),
    }
}

/// The same `FullBodyIk` without the grip above it.
fn body_only() -> AnimGraph {
    AnimGraph {
        parameters: params(),
        root: body(
            idle(),
            vec![effector("r_shoulder", "r_hand", "HandTarget", Some("HandWeight"))],
            4,
        ),
    }
}

struct Run {
    pose: Pose,
    reuse: EvalReuse,
    instance: GraphInstance,
}

/// One fixed evaluation of `graph` on `skeleton` with `params` (the idle clip is the bind pose).
fn run(skeleton: &Skeleton, graph: &AnimGraph, params: &ParameterSet, ik_debug: bool) -> Run {
    let mut clips = ClipLibrary::new();
    clips.insert(AnimationClip::empty("idle", 1.0));
    let sockets: HashMap<(Entity, String), Vec3> = HashMap::new();
    let mut reuse = EvalReuse::default();
    reuse.set_ik_debug(ik_debug);
    let mut instance = GraphInstance::from_node(&graph.root);
    let mut pose = Pose::from_identity(skeleton.len());
    let mut ctx = EvalContext::new(
        skeleton,
        &clips,
        params,
        1.0 / 60.0,
        Entity::PLACEHOLDER,
        &sockets,
        Vec::new(),
    )
    .with_reuse(reuse);
    evaluate_graph(graph, &mut instance, &mut ctx, &mut pose).expect("evaluate");
    let reuse = ctx.take_reuse();
    Run {
        pose,
        reuse,
        instance,
    }
}

fn input_pose(skeleton: &Skeleton) -> Pose {
    let graph = AnimGraph {
        parameters: Vec::new(),
        root: *idle(),
    };
    run(skeleton, &graph, &ParameterSet::default(), false).pose
}

fn globals(skeleton: &Skeleton, pose: &Pose) -> Vec<Mat4> {
    skeleton.globals(pose, None)
}

fn position(m: Mat4) -> Vec3 {
    m.w_axis.truncate()
}

fn rotation(m: Mat4) -> Quat {
    m.to_scale_rotation_translation().1.normalize()
}

/// The documented deltas (ADR-10498): `FullBodyIk` turns only its chain's non-tip joints and
/// puts the tip on the target; `HandGrip` above it turns only the left arm's three joints and
/// puts the left hand on the grip frame carried by the right hand, both position and rotation.
/// Translations and scales never change.
#[test]
fn full_body_ik_and_hand_grip_produce_the_documented_joint_deltas() {
    assert_eq!(ANIMGRAPH_FORMAT_VERSION, 5);
    let skeleton = rig();
    let input = input_pose(&skeleton);
    let both = grip_over_body();
    both.validate().expect("valid graph");
    let alone = body_only();
    let params = both.default_parameters();

    // FullBodyIk alone: the right hand reaches the target; only r_shoulder and r_elbow turn.
    let body_pose = run(&skeleton, &alone, &params, false).pose;
    let g = globals(&skeleton, &body_pose);
    let miss = (position(g[R_HAND]) - HAND_TARGET).length();
    assert!(miss < 1e-3, "right hand misses its target by {miss}");
    for joint in [R_SHOULDER, R_ELBOW] {
        assert_ne!(
            body_pose.rotations[joint], input.rotations[joint],
            "joint {joint} must turn"
        );
    }
    for joint in [PELVIS, SPINE, R_HAND, L_SHOULDER, L_ELBOW, L_HAND, HEAD] {
        assert_eq!(
            body_pose.rotations[joint], input.rotations[joint],
            "FullBodyIk must not turn joint {joint}"
        );
    }
    assert_eq!(body_pose.translations, input.translations);
    assert_eq!(body_pose.scales, input.scales);

    // HandGrip over it: the right arm keeps the FullBodyIk bits, only the left arm turns.
    let both_pose = run(&skeleton, &both, &params, false).pose;
    for joint in [PELVIS, SPINE, R_SHOULDER, R_ELBOW, R_HAND, HEAD] {
        assert_eq!(
            both_pose.rotations[joint], body_pose.rotations[joint],
            "HandGrip must not turn joint {joint}"
        );
    }
    for joint in [L_SHOULDER, L_ELBOW, L_HAND] {
        assert_ne!(
            both_pose.rotations[joint], input.rotations[joint],
            "joint {joint} must turn"
        );
    }
    assert_eq!(both_pose.translations, input.translations);
    assert_eq!(both_pose.scales, input.scales);

    // The left hand sits on the grip frame: right hand × (GRIP_OFFSET, grip_rotation()).
    let g = globals(&skeleton, &both_pose);
    let grip_frame = g[R_HAND] * Mat4::from_rotation_translation(grip_rotation(), GRIP_OFFSET);
    let grip_miss = (position(g[L_HAND]) - position(grip_frame)).length();
    assert!(grip_miss < 1e-4, "left hand misses the grip by {grip_miss}");
    let turn = rotation(g[L_HAND]).angle_between(rotation(grip_frame));
    assert!(turn < 1e-3, "left hand rotation is {turn} rad off the grip");
    // Bone lengths hold, and the elbow's interior angle is the law-of-cosines angle for the
    // shoulder-to-grip distance (0.3 m bones).
    let (s, e, h) = (position(g[L_SHOULDER]), position(g[L_ELBOW]), position(g[L_HAND]));
    assert!(((e - s).length() - 0.3).abs() < 1e-5);
    assert!(((h - e).length() - 0.3).abs() < 1e-5);
    let d = (position(grip_frame) - s).length();
    let expected = ((0.09 + 0.09 - d * d) / (2.0 * 0.09)).clamp(-1.0, 1.0).acos();
    let interior = (s - e).angle_between(h - e);
    assert!(
        (interior - expected).abs() < 1e-3,
        "elbow angle {interior}, law of cosines {expected}"
    );

    // Fixed inputs give fixed bits.
    let again = run(&skeleton, &both, &params, false).pose;
    assert_eq!(again.rotations, both_pose.rotations);
}

/// Weights: an effector at 0.5 aims at the point halfway from where the inner graph left the
/// tip; a node weight of 0 passes the input bits; a grip weight of 0 passes the IK output bits.
#[test]
fn effector_node_and_grip_weights_blend_as_documented() {
    let skeleton = rig();
    let input = input_pose(&skeleton);
    let graph = grip_over_body();
    let start = position(globals(&skeleton, &input)[R_HAND]);

    let mut params = graph.default_parameters();
    params.set_float("HandWeight", 0.5);
    params.set_float("GripWeight", 0.0);
    let half = run(&skeleton, &graph, &params, false).pose;
    let goal = start + (HAND_TARGET - start) * 0.5;
    let miss = (position(globals(&skeleton, &half)[R_HAND]) - goal).length();
    assert!(
        miss < 1e-3,
        "a half-weight effector misses its halfway goal by {miss}"
    );
    let body_half = run(&skeleton, &body_only(), &params, false).pose;
    assert_eq!(
        half.rotations, body_half.rotations,
        "grip weight 0 passes the pose"
    );

    let mut params = graph.default_parameters();
    params.set_float("BodyWeight", 0.0);
    params.set_float("GripWeight", 0.0);
    let off = run(&skeleton, &graph, &params, false).pose;
    assert_eq!(
        off.rotations, input.rotations,
        "node weight 0 passes the input bits"
    );

    // A node weight of 0.5 blends the solved rotations halfway back to the input.
    let mut params = graph.default_parameters();
    params.set_float("BodyWeight", 0.5);
    params.set_float("GripWeight", 0.0);
    let blended = run(&skeleton, &graph, &params, false).pose;
    let full = run(&skeleton, &body_only(), &graph.default_parameters(), false).pose;
    for joint in [R_SHOULDER, R_ELBOW] {
        let to_full = blended.rotations[joint].angle_between(full.rotations[joint]);
        let to_input = blended.rotations[joint].angle_between(input.rotations[joint]);
        assert!(
            (to_full - to_input).abs() < 1e-3,
            "joint {joint}: {to_full} vs {to_input}"
        );
    }
}

/// Two arms rooted at the spine: their chains share the spine joint. Targets taken from a
/// reachable pose (spine turned, both elbows bent) are reached together; more passes leave less.
#[test]
fn two_effectors_sharing_the_spine_reach_together() {
    let skeleton = rig();
    let mut posed = input_pose(&skeleton);
    posed.rotations[SPINE] = Quat::from_rotation_y(0.3);
    posed.rotations[R_ELBOW] = Quat::from_rotation_y(-0.6);
    posed.rotations[L_ELBOW] = Quat::from_rotation_y(0.5);
    let g = globals(&skeleton, &posed);
    let (right, left) = (position(g[R_HAND]), position(g[L_HAND]));

    let worst = |passes: u32| -> (f32, u32) {
        let graph = AnimGraph {
            parameters: params(),
            root: body(
                idle(),
                vec![
                    effector("spine", "r_hand", "HandTarget", None),
                    effector("spine", "l_hand", "LeftTarget", None),
                ],
                passes,
            ),
        };
        graph.validate().expect("valid graph");
        let mut params = graph.default_parameters();
        params.set_vec3("HandTarget", right);
        params.set_vec3("LeftTarget", left);
        let out = run(&skeleton, &graph, &params, true);
        let g = globals(&skeleton, &out.pose);
        let measured = (position(g[R_HAND]) - right)
            .length()
            .max((position(g[L_HAND]) - left).length());
        let report = graph_debug_with_ik(&graph, &out.instance, &params, &out.reuse);
        let row = report.ik.first().expect("one IK row");
        assert_eq!(row.kind, IkNodeKind::FullBodyIk);
        assert!(row.solved);
        assert!(
            (row.residual - measured).abs() < 1e-5,
            "{} vs {measured}",
            row.residual
        );
        (measured, row.iterations)
    };
    let (one, one_passes) = worst(1);
    let (many, many_passes) = worst(32);
    assert_eq!(one_passes, 1);
    assert!((1..=32).contains(&many_passes));
    assert!(many <= one, "more passes must not leave more: {many} > {one}");
    assert!(
        many < 5e-3,
        "two shared-root effectors leave {many} m after {many_passes} passes"
    );
}

/// `anim.ik_report` lists both v5 nodes with their kinds, depth-first, solved, with meter
/// residuals.
#[test]
fn ik_report_lists_full_body_ik_and_hand_grip_rows() {
    let skeleton = rig();
    let graph = grip_over_body();
    let params = graph.default_parameters();
    let out = run(&skeleton, &graph, &params, true);
    let report = graph_debug_with_ik(&graph, &out.instance, &params, &out.reuse);
    let rows: Vec<(&str, IkNodeKind)> = report.ik.iter().map(|r| (r.path.as_str(), r.kind)).collect();
    assert_eq!(
        rows,
        vec![
            ("root", IkNodeKind::HandGrip),
            ("root/inner", IkNodeKind::FullBodyIk)
        ]
    );
    for row in &report.ik {
        assert!(row.solved, "{row:?}");
        assert!(row.residual < 1e-3, "{row:?}");
        assert!(!row.clamped, "{row:?}");
        assert_eq!(row.weight, 1.0);
    }
    // The protocol spells the kinds in snake case.
    assert_eq!(ron::to_string(&IkNodeKind::HandGrip).expect("ron"), "hand_grip");
    assert_eq!(
        ron::to_string(&IkNodeKind::FullBodyIk).expect("ron"),
        "full_body_ik"
    );

    // A target out of reach is reported clamped.
    let mut params = graph.default_parameters();
    params.set_vec3("HandTarget", Vec3::new(0.0, 1.2, -2.0));
    let out = run(&skeleton, &graph, &params, true);
    let report = graph_debug_with_ik(&graph, &out.instance, &params, &out.reuse);
    let body_row = report
        .ik
        .iter()
        .find(|r| r.kind == IkNodeKind::FullBodyIk)
        .expect("row");
    assert!(body_row.clamped && body_row.residual > 1.0, "{body_row:?}");

    // With the flag off nothing is measured.
    let out = run(&skeleton, &graph, &graph.default_parameters(), false);
    assert_eq!(out.reuse.ik_debug_captures(), 0);
}

/// The published v5 example loads, round-trips, and its parameters cover every reference.
#[test]
fn published_v5_example_loads() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../docs/formats/full_body_ik.animgraph.ron");
    let text = std::fs::read_to_string(path).expect("example");
    let graph = AnimGraph::from_ron_str(&text).expect("v5 example parses");
    assert!(matches!(graph.root, AnimNode::HandGrip(_)));
    let again = AnimGraph::from_ron_str(&graph.to_ron_string().expect("write")).expect("reparse");
    assert_eq!(again, graph);
}

/// `HandGrip` places the hand with the analytic two-bone solve (`aim_ik::place_hand_into`),
/// which only reaches the annulus between `|upper − lower|` and `upper + lower`. ADR-10498 (4)
/// and `book/agents/locomotion-quality.md` say `hand_grip.clamped` when the grip lay out of the
/// arm's reach. A 0.40 m / 0.10 m arm cannot put the hand 5 cm from the shoulder: the residual
/// stays the distance the solve could not close, and the row is clamped.
#[test]
fn hand_grip_reports_clamped_inside_the_two_bone_reach() {
    const SHOULDER: usize = 1;
    const ELBOW: usize = 2;
    const HAND: usize = 3;
    const PROP: usize = 4;
    // The prop is a sibling of the shoulder, so the grip does not hang from the arm.
    let skeleton = bind_rig(
        &["pelvis", "shoulder", "elbow", "hand", "prop"],
        vec![None, Some(0), Some(1), Some(2), Some(0)],
        &[
            Vec3::ZERO,
            Vec3::new(0.0, 1.0, 0.0),
            Vec3::new(0.40, 0.0, 0.0),
            Vec3::new(0.10, 0.0, 0.0),
            Vec3::new(0.0, 0.0, 1.0),
        ],
    );
    // Identity prop frame: grip = prop + offset = (0, 1, 0.05), 5 cm from the shoulder.
    let offset = Vec3::new(0.0, 1.0, -0.95);
    let graph = AnimGraph {
        parameters: Vec::new(),
        root: AnimNode::HandGrip(HandGripNode {
            inner: idle(),
            hand: ["shoulder".into(), "elbow".into(), "hand".into()],
            attach: "prop".into(),
            offset,
            rotation: Quat::IDENTITY,
            pole: None,
            weight_param: None,
        }),
    };
    graph.validate().expect("valid grip");
    let input = input_pose(&skeleton);
    let g = globals(&skeleton, &input);
    let shoulder = position(g[SHOULDER]);
    let upper = (position(g[ELBOW]) - shoulder).length();
    let lower = (position(g[HAND]) - position(g[ELBOW])).length();
    let grip = position(g[PROP]) + offset;
    let dist = (grip - shoulder).length();
    let folded = (upper - lower).abs();
    assert!(
        dist > 1e-3 && dist + 0.05 < folded,
        "fixture must sit inside the folded reach and off the shoulder: dist {dist}, folded {folded}"
    );

    let params = graph.default_parameters();
    let out = run(&skeleton, &graph, &params, true);
    let solved = globals(&skeleton, &out.pose);
    let miss = (position(solved[HAND]) - grip).length();
    assert!(
        miss > 0.1,
        "the hand must miss a grip inside the folded reach, miss {miss}"
    );
    // The prop is not on the arm, so the grip frame stays where the inner graph left it.
    assert!((position(solved[PROP]) - position(g[PROP])).length() < 1e-6);

    let report = graph_debug_with_ik(&graph, &out.instance, &params, &out.reuse);
    let row = report
        .ik
        .iter()
        .find(|r| r.kind == IkNodeKind::HandGrip)
        .expect("hand_grip row");
    assert!(row.solved, "{row:?}");
    assert!(
        (row.residual - miss).abs() < 1e-3,
        "residual {} must be the hand-to-grip miss {miss}",
        row.residual
    );
    assert!(
        row.clamped,
        "a grip inside the two-bone annulus is out of the arm's reach: {row:?}"
    );
}

/// An earlier `FullBodyIk` effector can translate a later effector's root: that root is a
/// non-tip joint of the earlier chain, and each pass solves in list order (`solve_chain`
/// rebuilds the root from the pose so far). ADR-10498 (4) says `full_body_ik.clamped` when a
/// goal is past its chain's length from that root. The spine effector plants the shoulder on a
/// target one bone-length away, which swings the arm's root; the hand goal, inside reach on
/// the input pose, is then past the arm.
#[test]
fn full_body_ik_reports_clamped_when_an_earlier_effector_moves_the_root() {
    const SPINE: usize = 0;
    const SHOULDER: usize = 1;
    const ELBOW: usize = 2;
    const HAND: usize = 3;
    let skeleton = bind_rig(
        &["spine", "shoulder", "elbow", "hand"],
        vec![None, Some(0), Some(1), Some(2)],
        &[
            Vec3::ZERO,
            Vec3::new(0.0, 1.0, 0.0),
            Vec3::new(0.0, 0.0, -0.25),
            Vec3::new(0.0, 0.0, -0.25),
        ],
    );
    let shoulder_target = Vec3::new(0.0, 0.0, 1.0);
    let hand_target = Vec3::new(0.0, 1.2, 0.0);
    let graph = AnimGraph {
        parameters: vec![
            ParamDecl("ShoulderTarget".into(), ParamValue::Vec3(shoulder_target)),
            ParamDecl("HandTarget".into(), ParamValue::Vec3(hand_target)),
        ],
        root: AnimNode::FullBodyIk(FullBodyIkNode {
            inner: idle(),
            effectors: vec![
                effector("spine", "shoulder", "ShoulderTarget", None),
                effector("shoulder", "hand", "HandTarget", None),
            ],
            solver: ChainSolver::Fabrik,
            passes: 4,
            iterations: 64,
            tolerance: 1e-4,
            limits: None,
            weight_param: None,
        }),
    };
    graph.validate().expect("valid body");

    // On the input pose the hand goal is inside the arm, so a check taken before any pass
    // would leave `clamped` clear. The spine goal sits on the 1 m bone and swings the shoulder.
    let input = globals(&skeleton, &input_pose(&skeleton));
    let input_shoulder = position(input[SHOULDER]);
    let spine_len = (input_shoulder - position(input[SPINE])).length();
    let arm = (position(input[ELBOW]) - input_shoulder).length()
        + (position(input[HAND]) - position(input[ELBOW])).length();
    assert!((hand_target - input_shoulder).length() + 0.05 < arm);
    assert!((shoulder_target - position(input[SPINE])).length() <= spine_len + 1e-4);

    let params = graph.default_parameters();
    let out = run(&skeleton, &graph, &params, true);
    let solved = globals(&skeleton, &out.pose);
    let shoulder = position(solved[SHOULDER]);
    assert!(
        (shoulder - shoulder_target).length() < 1e-3,
        "the spine effector must plant the shoulder, at {shoulder:?}"
    );
    let from_root = (hand_target - shoulder).length();
    assert!(
        from_root > arm + 0.5,
        "the hand goal must be past the arm once the shoulder has moved: {from_root} vs {arm}"
    );
    let miss = (position(solved[HAND]) - hand_target).length();
    assert!(miss > 0.5, "the hand must miss, miss {miss}");

    let report = graph_debug_with_ik(&graph, &out.instance, &params, &out.reuse);
    let row = report
        .ik
        .iter()
        .find(|r| r.kind == IkNodeKind::FullBodyIk)
        .expect("full_body_ik row");
    assert!(row.solved, "{row:?}");
    assert!(
        row.residual > 0.5,
        "residual must record the unreachable hand: {row:?}"
    );
    assert!(
        row.clamped,
        "a goal past the moved chain root's length must be clamped: {row:?}"
    );
}

/// Reach is measured on the solved geometry in both directions: a goal initially outside the
/// arm becomes reachable when the spine plants the shoulder near it. Input-pose clamping must
/// not survive that move, including when the node weight blends the visible pose back.
#[test]
fn full_body_ik_clears_clamped_when_the_root_moves_into_reach() {
    let skeleton = bind_rig(
        &["spine", "shoulder", "elbow", "hand"],
        vec![None, Some(0), Some(1), Some(2)],
        &[
            Vec3::ZERO,
            Vec3::Y,
            Vec3::new(0.0, 0.0, -0.25),
            Vec3::new(0.0, 0.0, -0.25),
        ],
    );
    let shoulder_target = Vec3::Z;
    let hand_target = Vec3::new(0.1, 0.0, 0.6);
    let graph = AnimGraph {
        parameters: vec![
            ParamDecl("ShoulderTarget".into(), ParamValue::Vec3(shoulder_target)),
            ParamDecl("HandTarget".into(), ParamValue::Vec3(hand_target)),
            ParamDecl("BodyWeight".into(), ParamValue::Float(1.0)),
        ],
        root: body(
            idle(),
            vec![
                effector("spine", "shoulder", "ShoulderTarget", None),
                effector("shoulder", "hand", "HandTarget", None),
            ],
            4,
        ),
    };
    graph.validate().expect("valid body");
    assert!((hand_target - Vec3::Y).length() > 0.5);
    assert!((hand_target - shoulder_target).length() < 0.5);
    for weight in [1.0, 0.25] {
        let mut params = graph.default_parameters();
        params.set_float("BodyWeight", weight);
        let out = run(&skeleton, &graph, &params, true);
        let report = graph_debug_with_ik(&graph, &out.instance, &params, &out.reuse);
        let row = report.ik.first().expect("full-body row");
        assert!(row.solved, "{row:?}");
        assert!(!row.clamped, "reachable after the root moves: {row:?}");
        assert!(row.residual < 1e-3, "{row:?}");
        if weight == 1.0 {
            let solved = globals(&skeleton, &out.pose);
            assert!((position(solved[1]) - shoulder_target).length() < 1e-3);
            assert!((position(solved[3]) - hand_target).length() < 1e-3);
        }
    }
}

/// Producer-to-consumer `FullBodyIk` graph evaluation + `anim.ik_report`: conflicting goals
/// sharing `pelvis -> spine` settle on a symmetric compromise that is invariant when effector
/// order is swapped, reports accurate worst residual and `clamped` through `graph_debug_with_ik`,
/// and keeps deterministic output across repeated evaluations.
#[test]
fn kib_fullbody_ik_compromise_graph_eval_and_ik_report() {
    let skeleton = rig();
    let target_r = Vec3::new(-1.05, 1.15, -0.55);
    let target_l = Vec3::new(1.05, 1.15, -0.55);

    let graph_ab = AnimGraph {
        parameters: params(),
        root: body(
            idle(),
            vec![
                effector("pelvis", "r_hand", "HandTarget", None),
                effector("pelvis", "l_hand", "LeftTarget", None),
            ],
            8,
        ),
    };
    let graph_ba = AnimGraph {
        parameters: params(),
        root: body(
            idle(),
            vec![
                effector("pelvis", "l_hand", "LeftTarget", None),
                effector("pelvis", "r_hand", "HandTarget", None),
            ],
            8,
        ),
    };
    graph_ab.validate().expect("valid ab");
    graph_ba.validate().expect("valid ba");

    let mut p = graph_ab.default_parameters();
    p.set_vec3("HandTarget", target_r);
    p.set_vec3("LeftTarget", target_l);

    let out_ab = run(&skeleton, &graph_ab, &p, true);
    let out_ba = run(&skeleton, &graph_ba, &p, true);
    assert_eq!(
        out_ab.pose.rotations, out_ba.pose.rotations,
        "graph evaluation must produce the same pose under swapped effector order"
    );
    assert_eq!(out_ab.pose.translations, input_pose(&skeleton).translations);
    assert_eq!(out_ab.pose.scales, input_pose(&skeleton).scales);

    let g = globals(&skeleton, &out_ab.pose);
    let r_err = (position(g[R_HAND]) - target_r).length();
    let l_err = (position(g[L_HAND]) - target_l).length();
    assert!(
        (r_err - l_err).abs() < 1e-3,
        "symmetric conflicting goals must compromise equally: r={r_err}, l={l_err}"
    );
    let spine = position(g[SPINE]);
    assert!(spine.x.abs() < 1e-3, "spine biased laterally: {spine:?}");
    assert!(
        spine.z < -0.05,
        "spine should pitch forward toward centroid: {spine:?}"
    );

    let report_ab = graph_debug_with_ik(&graph_ab, &out_ab.instance, &p, &out_ab.reuse);
    let report_ba = graph_debug_with_ik(&graph_ba, &out_ba.instance, &p, &out_ba.reuse);
    let row_ab = report_ab.ik.first().expect("full_body_ik row");
    let row_ba = report_ba.ik.first().expect("full_body_ik row");
    assert_eq!(row_ab.kind, IkNodeKind::FullBodyIk);
    assert!(row_ab.solved);
    assert!((row_ab.residual - r_err.max(l_err)).abs() < 1e-5);
    assert_eq!(row_ab.residual.to_bits(), row_ba.residual.to_bits());
    assert_eq!(row_ab.clamped, row_ba.clamped);
}
