// SPDX-License-Identifier: MPL-2.0
//! Spec 104 § 12.2-12.3 acceptance for `regia_animation::rig_graph` (ADR-10752):
//! two-bone and FABRIK solves, constraint order and offsets, the bit-exact mirror involution and
//! its test vector, the world-space mirror check, mirror-follow partners, pop-free FK/IK
//! switching, presets, and one refusal per error code.

use regia_animation::Skeleton;
use regia_animation::demo_rig::{DemoRig, RigNaming, demo_humanoid};
use regia_animation::pose::Pose;
use regia_animation::rig_graph::{
    ChainLimits, CompiledRigGraph, ConstraintKind, ControlBinding, ControlInput, ControlMode, ControlShape,
    ControlSpace, MirrorAxis, MirrorSetup, ModeSwitch, PosePreset, PresetJoint, PresetSource,
    RIG_GRAPH_ERROR_CODES, RigChain, RigConstraint, RigControl, RigGraphDocument, RigGraphError, RigInputs,
    RigSolveReport, RigSolveScratch, RigSolverKind, pose_hash, solve, solve_into,
};
use regia_animation::skeleton::LocalBind;
use regia_core::math::{Mat4, Quat, Vec3};

// ---------------------------------------------------------------------------------------------
// Fixtures

fn biped() -> Skeleton {
    demo_humanoid(&DemoRig {
        naming: RigNaming::Game,
        ..DemoRig::default()
    })
    .expect("the demo biped builds")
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

fn control(name: &str, joint: &str, binding: ControlBinding, mode: ControlMode) -> RigControl {
    control_at(name, joint, LocalBind::default(), binding, mode)
}

fn control_at(
    name: &str,
    joint: &str,
    offset: LocalBind,
    binding: ControlBinding,
    mode: ControlMode,
) -> RigControl {
    RigControl {
        name: name.to_string(),
        shape: ControlShape::Box,
        size: 0.05,
        color: None,
        space: ControlSpace::Joint {
            joint: joint.to_string(),
            offset,
        },
        binding,
        mode,
        mirror_of: None,
    }
}

fn effector(chain: &str) -> ControlBinding {
    ControlBinding::IkEffector {
        chain: chain.to_string(),
    }
}

fn pole(chain: &str) -> ControlBinding {
    ControlBinding::IkPole {
        chain: chain.to_string(),
    }
}

fn fk(joint: &str, translate: bool) -> ControlBinding {
    ControlBinding::Fk {
        joint: joint.to_string(),
        translate,
    }
}

fn point(name: &str, on: &str, target: &str, maintain_offset: bool) -> RigConstraint {
    RigConstraint {
        name: name.to_string(),
        on: on.to_string(),
        kind: ConstraintKind::Point {
            target: target.to_string(),
        },
        weight: 1.0,
        enabled: true,
        maintain_offset,
    }
}

fn mirror_x() -> MirrorSetup {
    MirrorSetup {
        axis: MirrorAxis::X,
        pairs: vec![("_l".to_string(), "_r".to_string())],
    }
}

/// The biped's left arm as a two-bone chain with an effector and a pole.
fn arm_document() -> RigGraphDocument {
    RigGraphDocument {
        chains: vec![chain("ArmL", "upperarm_l", "hand_l", RigSolverKind::TwoBone)],
        controls: vec![
            control("hand_l", "hand_l", effector("ArmL"), ControlMode::Ik),
            control_at(
                "arm_pole_l",
                "upperarm_l",
                LocalBind {
                    translation: Vec3::new(0.0, 0.0, 0.3),
                    ..LocalBind::default()
                },
                pole("ArmL"),
                ControlMode::Ik,
            ),
            control(
                "upperarm_l_fk",
                "upperarm_l",
                fk("upperarm_l", false),
                ControlMode::Fk,
            ),
            control(
                "lowerarm_l_fk",
                "lowerarm_l",
                fk("lowerarm_l", false),
                ControlMode::Fk,
            ),
        ],
        ..RigGraphDocument::default()
    }
}

fn input(control: usize, translation: Option<Vec3>, rotation: Option<Quat>) -> ControlInput {
    ControlInput {
        control,
        translation,
        rotation,
    }
}

fn moves(controls: Vec<ControlInput>) -> RigInputs {
    RigInputs {
        controls,
        mirror_follow: false,
    }
}

fn world_position(skeleton: &Skeleton, pose: &Pose, joint: &str) -> Vec3 {
    let j = skeleton.joint_index(joint).expect("joint exists") as usize;
    skeleton.globals(pose, None)[j].w_axis.truncate()
}

fn pose_bits(pose: &Pose) -> Vec<u32> {
    let mut bits = Vec::new();
    for t in &pose.translations {
        bits.extend(t.to_array().map(f32::to_bits));
    }
    for r in &pose.rotations {
        bits.extend(r.to_array().map(f32::to_bits));
    }
    for s in &pose.scales {
        bits.extend(s.to_array().map(f32::to_bits));
    }
    bits
}

/// SplitMix64: a fixed, seeded stream (no wall clock, same on every platform).
struct Seeded(u64);

impl Seeded {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// Uniform in [-1, 1).
    fn unit(&mut self) -> f32 {
        (self.next() >> 40) as f32 / (1u64 << 23) as f32 - 1.0
    }

    /// Any f32: ordinary values, signed zeros, infinities and NaNs with payloads.
    fn any(&mut self) -> f32 {
        match self.next() % 8 {
            0 => 0.0,
            1 => -0.0,
            2 => f32::from_bits(self.next() as u32),
            3 => f32::from_bits(
                0x7fc0_0000 | (self.next() as u32 & 0x003f_ffff) | ((self.next() as u32) & 0x8000_0000),
            ),
            _ => self.unit() * 3.0,
        }
    }
}

// ---------------------------------------------------------------------------------------------
// § 12.2: solve

#[test]
fn rig_two_bone_reaches_within_1_mm() {
    let skeleton = biped();
    let compiled = arm_document().compile(&skeleton).expect("the arm rig compiles");
    let hand = compiled.control_index("hand_l").expect("hand control");
    let pole_control = compiled.control_index("arm_pole_l").expect("pole control");
    let start = skeleton.bind_pose_pose();
    let shoulder = world_position(&skeleton, &start, "upperarm_l");
    // Reachable: 0.45 m from the shoulder, the arm is 0.56 m long.
    let target = shoulder + Vec3::new(-0.32, -0.25, -0.2);
    assert!(target.distance(shoulder) < 0.5);
    let pole_at = shoulder + Vec3::new(-0.2, 0.0, 0.5);

    let mut pose = start.clone();
    let mut scratch = RigSolveScratch::default();
    let mut report = RigSolveReport::default();
    solve_into(
        &compiled,
        &mut pose,
        &moves(vec![
            input(hand, Some(target), None),
            input(pole_control, Some(pole_at), None),
        ]),
        &mut scratch,
        &mut report,
    );

    let tip = world_position(&skeleton, &pose, "hand_l");
    assert!(
        tip.distance(target) < 1e-3,
        "hand {tip:?} missed {target:?} by {}",
        tip.distance(target)
    );
    assert_eq!(report.residuals.len(), 1);
    assert!(
        report.residuals[0].residual < 1e-3,
        "residual {}",
        report.residuals[0].residual
    );
    assert_eq!(report.ignored, 0);

    // The elbow bends to the pole's side of the shoulder→hand line.
    let elbow = world_position(&skeleton, &pose, "lowerarm_l");
    let line = (tip - shoulder).normalize();
    let off_line = |p: Vec3| {
        let v = p - shoulder;
        v - line * v.dot(line)
    };
    assert!(
        off_line(elbow).dot(off_line(pole_at)) > 0.0,
        "elbow {elbow:?} is not on the pole side {pole_at:?}"
    );
    // Only the arm moved.
    let arm: Vec<u32> = ["upperarm_l", "lowerarm_l", "hand_l"]
        .iter()
        .filter_map(|n| skeleton.joint_index(n))
        .collect();
    assert!(!report.moved.is_empty());
    assert!(
        report.moved.iter().all(|j| arm.contains(j)),
        "moved {:?}",
        report.moved
    );
}

fn spine_document(solver: RigSolverKind) -> RigGraphDocument {
    let mut spine = chain("Spine", "pelvis", "head", solver);
    spine.iterations = Some(24);
    spine.tolerance = Some(1e-3);
    RigGraphDocument {
        chains: vec![spine],
        controls: vec![control("head_ik", "head", effector("Spine"), ControlMode::Ik)],
        ..RigGraphDocument::default()
    }
}

#[test]
fn rig_fabrik_spine_is_deterministic() {
    let skeleton = biped();
    let compiled = spine_document(RigSolverKind::Fabrik)
        .compile(&skeleton)
        .expect("the spine rig compiles");
    let head = compiled.control_index("head_ik").expect("head control");
    let start = skeleton.bind_pose_pose();
    let pelvis = world_position(&skeleton, &start, "pelvis");
    let target = pelvis + Vec3::new(0.05, 0.5, -0.2);
    let inputs = moves(vec![input(head, Some(target), None)]);

    let solve_once = || {
        let mut pose = start.clone();
        let mut scratch = RigSolveScratch::default();
        let mut report = RigSolveReport::default();
        solve_into(&compiled, &mut pose, &inputs, &mut scratch, &mut report);
        (pose, report)
    };
    let (a, report_a) = solve_once();
    let (b, report_b) = solve_once();
    assert_eq!(
        pose_bits(&a),
        pose_bits(&b),
        "two solves of the same spine differ"
    );
    assert_eq!(pose_hash(&a), pose_hash(&b));
    assert_eq!(report_a.residuals.len(), 1);
    assert_eq!(
        report_a.residuals[0].residual.to_bits(),
        report_b.residuals[0].residual.to_bits()
    );
    // The pure wrapper and a warm scratch give the same bits too.
    assert_eq!(pose_bits(&solve(&compiled, &start, &inputs)), pose_bits(&a));
    let mut warm = start.clone();
    let mut scratch = RigSolveScratch::default();
    let mut report = RigSolveReport::default();
    solve_into(&compiled, &mut warm, &inputs, &mut scratch, &mut report);
    let mut again = start.clone();
    solve_into(&compiled, &mut again, &inputs, &mut scratch, &mut report);
    assert_eq!(
        pose_bits(&again),
        pose_bits(&a),
        "a reused scratch changed the result"
    );

    // Reached within its tolerance at the pinned iterations.
    let tip = world_position(&skeleton, &a, "head");
    assert!(
        tip.distance(target) <= 1e-3,
        "head missed by {}",
        tip.distance(target)
    );
    assert!(report_a.residuals[0].residual <= 1e-3);
}

#[test]
fn rig_ccd_spine_is_deterministic_too() {
    let skeleton = biped();
    let compiled = spine_document(RigSolverKind::Ccd)
        .compile(&skeleton)
        .expect("compiles");
    let head = compiled.control_index("head_ik").expect("head control");
    let start = skeleton.bind_pose_pose();
    let target = world_position(&skeleton, &start, "pelvis") + Vec3::new(-0.05, 0.5, -0.15);
    let inputs = moves(vec![input(head, Some(target), None)]);
    let a = solve(&compiled, &start, &inputs);
    let b = solve(&compiled, &start, &inputs);
    assert_eq!(pose_bits(&a), pose_bits(&b));
    assert_ne!(pose_hash(&a), pose_hash(&start), "the CCD solve moved nothing");
}

/// Root plus three children at unit offsets, with a translating FK control on each child.
fn triad() -> (Skeleton, RigGraphDocument) {
    let names = ["root", "a", "b", "c"].map(String::from).to_vec();
    let at = |v: Vec3| LocalBind {
        translation: v,
        ..LocalBind::default()
    };
    let skeleton = Skeleton::from_local_bind(
        names,
        vec![None, Some(0), Some(0), Some(0)],
        vec![at(Vec3::ZERO), at(Vec3::X), at(Vec3::Y), at(Vec3::Z)],
    )
    .expect("the triad builds");
    let document = RigGraphDocument {
        controls: ["a", "b", "c"]
            .iter()
            .map(|j| control(&format!("ctrl_{j}"), j, fk(j, true), ControlMode::Fk))
            .collect(),
        ..RigGraphDocument::default()
    };
    (skeleton, document)
}

fn solved_positions(skeleton: &Skeleton, document: &RigGraphDocument, inputs: &RigInputs) -> [Vec3; 3] {
    let compiled = document.compile(skeleton).expect("the triad rig compiles");
    let pose = solve(&compiled, &skeleton.bind_pose_pose(), inputs);
    ["a", "b", "c"].map(|j| world_position(skeleton, &pose, j))
}

fn near(a: Vec3, b: Vec3) -> bool {
    a.distance(b) < 1e-6
}

#[test]
fn rig_constraints_apply_in_order() {
    let (skeleton, base) = triad();
    let b_to_c = point("b_to_c", "ctrl_b", "ctrl_c", false);
    let a_to_b = point("a_to_b", "ctrl_a", "ctrl_b", false);
    let none = RigInputs::default();

    // Each constraint is observable alone.
    let mut doc = base.clone();
    doc.constraints = vec![b_to_c.clone()];
    let [a, b, c] = solved_positions(&skeleton, &doc, &none);
    assert!(
        near(a, Vec3::X) && near(b, Vec3::Z) && near(c, Vec3::Z),
        "b_to_c alone: {a:?} {b:?} {c:?}"
    );
    doc.constraints = vec![a_to_b.clone()];
    let [a, b, _] = solved_positions(&skeleton, &doc, &none);
    assert!(near(a, Vec3::Y) && near(b, Vec3::Y), "a_to_b alone: {a:?} {b:?}");

    // Listed order: b moves to c first, so a follows b to c.
    doc.constraints = vec![b_to_c.clone(), a_to_b.clone()];
    let [a, b, _] = solved_positions(&skeleton, &doc, &none);
    assert!(
        near(a, Vec3::Z) && near(b, Vec3::Z),
        "b_to_c then a_to_b: {a:?} {b:?}"
    );
    // The other order: a takes b's old place, then b moves.
    doc.constraints = vec![a_to_b.clone(), b_to_c.clone()];
    let [a, b, _] = solved_positions(&skeleton, &doc, &none);
    assert!(
        near(a, Vec3::Y) && near(b, Vec3::Z),
        "a_to_b then b_to_c: {a:?} {b:?}"
    );

    // A disabled or zero-weight constraint does nothing.
    let mut off = b_to_c.clone();
    off.enabled = false;
    let mut zero = a_to_b.clone();
    zero.weight = 0.0;
    doc.constraints = vec![off, zero];
    let [a, b, _] = solved_positions(&skeleton, &doc, &none);
    assert!(near(a, Vec3::X) && near(b, Vec3::Y));
}

#[test]
fn rig_constraint_maintain_offset_holds_the_rest_offset() {
    let (skeleton, mut doc) = triad();
    doc.constraints = vec![point("a_follows_b", "ctrl_a", "ctrl_b", true)];
    let compiled = doc.compile(&skeleton).expect("compiles");
    // The rest offset a - b = (1, -1, 0) is captured at compile time.
    assert!(near(
        compiled.constraints()[0].rest_translation,
        Vec3::new(1.0, -1.0, 0.0)
    ));
    let b = compiled.control_index("ctrl_b").expect("b");
    // Drag b (FK, before constraints): a keeps its rest offset from b's new place.
    let pose = solve(
        &compiled,
        &skeleton.bind_pose_pose(),
        &moves(vec![input(b, Some(Vec3::new(0.0, 2.0, 0.0)), None)]),
    );
    let a_at = world_position(&skeleton, &pose, "a");
    assert!(near(a_at, Vec3::new(1.0, 1.0, 0.0)), "a at {a_at:?}");
    // Without the offset a lands on b.
    doc.constraints[0].maintain_offset = false;
    let compiled = doc.compile(&skeleton).expect("compiles");
    let pose = solve(
        &compiled,
        &skeleton.bind_pose_pose(),
        &moves(vec![input(b, Some(Vec3::new(0.0, 2.0, 0.0)), None)]),
    );
    assert!(near(
        world_position(&skeleton, &pose, "a"),
        Vec3::new(0.0, 2.0, 0.0)
    ));
    // Half weight lands halfway between a's rest place and b.
    doc.constraints[0].weight = 0.5;
    let compiled = doc.compile(&skeleton).expect("compiles");
    let pose = solve(
        &compiled,
        &skeleton.bind_pose_pose(),
        &moves(vec![input(b, Some(Vec3::new(0.0, 2.0, 0.0)), None)]),
    );
    assert!(near(
        world_position(&skeleton, &pose, "a"),
        Vec3::new(0.5, 1.0, 0.0)
    ));
}

#[test]
fn rig_orient_and_aim_constraints_turn_the_control() {
    let (skeleton, mut doc) = triad();
    doc.constraints = vec![RigConstraint {
        name: "a_aims_at_c".to_string(),
        on: "ctrl_a".to_string(),
        kind: ConstraintKind::Aim {
            target: "ctrl_c".to_string(),
            axis: Vec3::NEG_Z,
            up: None,
        },
        weight: 1.0,
        enabled: true,
        maintain_offset: false,
    }];
    let compiled = doc.compile(&skeleton).expect("compiles");
    let pose = solve(&compiled, &skeleton.bind_pose_pose(), &RigInputs::default());
    let a = skeleton.joint_index("a").expect("a") as usize;
    let aim = pose.rotations[a] * Vec3::NEG_Z;
    let want = (Vec3::Z - Vec3::X).normalize();
    assert!(aim.distance(want) < 1e-5, "a aims along {aim:?}, want {want:?}");

    let turned = Quat::from_rotation_y(0.7);
    doc.constraints = vec![RigConstraint {
        name: "a_orients_to_c".to_string(),
        on: "ctrl_a".to_string(),
        kind: ConstraintKind::Orient {
            target: "ctrl_c".to_string(),
        },
        weight: 1.0,
        enabled: true,
        maintain_offset: false,
    }];
    let compiled = doc.compile(&skeleton).expect("compiles");
    let c = compiled.control_index("ctrl_c").expect("c");
    let pose = solve(
        &compiled,
        &skeleton.bind_pose_pose(),
        &moves(vec![input(c, None, Some(turned))]),
    );
    assert!(pose.rotations[a].angle_between(turned) < 1e-5);
}

// ---------------------------------------------------------------------------------------------
// § 5.5 / § 12.2: mirror

fn biped_mirror() -> CompiledRigGraph {
    RigGraphDocument {
        mirror: Some(mirror_x()),
        ..RigGraphDocument::default()
    }
    .compile(&biped())
    .expect("the biped mirror compiles")
}

#[test]
fn rig_mirror_involution() {
    let compiled = biped_mirror();
    let mirror = compiled.mirror().expect("mirror set");
    let n = compiled.skeleton().len();
    let mut rng = Seeded(0x5eed_0104);
    let mut once = Pose::default();
    let mut twice = Pose::default();
    for round in 0..1000 {
        let mut pose = Pose::from_identity(n);
        for j in 0..n {
            pose.translations[j] = Vec3::new(rng.any(), rng.any(), rng.any());
            pose.rotations[j] = Quat::from_xyzw(rng.any(), rng.any(), rng.any(), rng.any());
            pose.scales[j] = Vec3::new(rng.any(), rng.any(), rng.any());
        }
        mirror.mirror_pose_into(&pose, &mut once);
        mirror.mirror_pose_into(&once, &mut twice);
        assert_eq!(
            pose_bits(&twice),
            pose_bits(&pose),
            "round {round}: mirror(mirror(p)) != p"
        );
    }
    // The partner map is the left/right swap of the demo biped, centerline joints on themselves.
    let s = compiled.skeleton();
    let index = |n: &str| s.joint_index(n).expect("joint");
    assert_eq!(mirror.partner(index("hand_l")), Some(index("hand_r")));
    assert_eq!(mirror.partner(index("ball_r")), Some(index("ball_l")));
    assert_eq!(mirror.partner(index("pelvis")), Some(index("pelvis")));
}

#[test]
fn rig_mirror_test_vector_matches_bit_for_bit() {
    let skeleton = Skeleton::from_local_bind(
        ["pelvis", "hand_l", "hand_r"].map(String::from).to_vec(),
        vec![None, Some(0), Some(0)],
        vec![LocalBind::default(); 3],
    )
    .expect("builds");
    let compiled = RigGraphDocument {
        mirror: Some(mirror_x()),
        ..RigGraphDocument::default()
    }
    .compile(&skeleton)
    .expect("compiles");
    let mirror = compiled.mirror().expect("mirror");
    let pose = Pose {
        translations: vec![
            Vec3::new(0.0, 1.0, 0.0),
            Vec3::new(0.25, -1.5, -0.0),
            Vec3::new(-0.125, 0.0, 3.0),
        ],
        rotations: vec![
            Quat::from_xyzw(0.0, 0.707_106_77, 0.0, 0.707_106_77),
            Quat::from_xyzw(0.5, 0.5, 0.5, 0.5),
            Quat::from_xyzw(0.0, 0.0, 0.0, 1.0),
        ],
        scales: vec![Vec3::ONE, Vec3::new(1.0, 2.0, 1.0), Vec3::ONE],
    };
    let want = Pose {
        translations: vec![
            Vec3::new(-0.0, 1.0, 0.0),
            Vec3::new(0.125, 0.0, 3.0),
            Vec3::new(-0.25, -1.5, -0.0),
        ],
        rotations: vec![
            Quat::from_xyzw(0.0, -0.707_106_77, -0.0, 0.707_106_77),
            Quat::from_xyzw(0.0, -0.0, -0.0, 1.0),
            Quat::from_xyzw(0.5, -0.5, -0.5, 0.5),
        ],
        scales: vec![Vec3::ONE, Vec3::ONE, Vec3::new(1.0, 2.0, 1.0)],
    };
    let mirrored = mirror.mirror_pose(&pose);
    assert_eq!(pose_bits(&mirrored), pose_bits(&want));
    let back = mirror.mirror_pose(&mirrored);
    assert_eq!(pose_bits(&back), pose_bits(&pose));
    // Signed zeros as the spec spells them out.
    assert_eq!(mirrored.translations[0].x.to_bits(), (-0.0f32).to_bits());
    assert_eq!(back.translations[0].x.to_bits(), 0.0f32.to_bits());
    assert_eq!(back.rotations[2].y.to_bits(), 0.0f32.to_bits());
}

#[test]
fn rig_mirror_hand_computed_asymmetric_pose() {
    // Axis Z this time: translation z and rotation x, y flip.
    let skeleton = Skeleton::from_local_bind(
        ["spine", "arm_l", "arm_r"].map(String::from).to_vec(),
        vec![None, Some(0), Some(0)],
        vec![LocalBind::default(); 3],
    )
    .expect("builds");
    let compiled = RigGraphDocument {
        mirror: Some(MirrorSetup {
            axis: MirrorAxis::Z,
            pairs: vec![("_l".to_string(), "_r".to_string())],
        }),
        ..RigGraphDocument::default()
    }
    .compile(&skeleton)
    .expect("compiles");
    let mut pose = Pose::from_identity(3);
    pose.translations[1] = Vec3::new(1.0, 2.0, 3.0);
    pose.rotations[1] = Quat::from_xyzw(0.1, 0.2, 0.3, 0.9);
    pose.scales[1] = Vec3::new(2.0, 3.0, 4.0);
    let out = compiled.mirror().expect("mirror").mirror_pose(&pose);
    assert_eq!(out.translations[2], Vec3::new(1.0, 2.0, -3.0));
    assert_eq!(
        pose_bits_of(out.rotations[2]),
        pose_bits_of(Quat::from_xyzw(-0.1, -0.2, 0.3, 0.9))
    );
    assert_eq!(out.scales[2], Vec3::new(2.0, 3.0, 4.0));
    // arm_l takes arm_r's identity, reflected (signed zeros on the flipped components).
    assert_eq!(
        pose_bits_of(out.rotations[1]),
        pose_bits_of(Quat::from_xyzw(-0.0, -0.0, 0.0, 1.0))
    );
    assert_eq!(out.translations[1].z.to_bits(), (-0.0f32).to_bits());
}

fn pose_bits_of(q: Quat) -> [u32; 4] {
    q.to_array().map(f32::to_bits)
}

#[test]
fn rig_mirror_matches_world_space_definition_within_1e5() {
    let compiled = biped_mirror();
    let skeleton = compiled.skeleton();
    let mirror = compiled.mirror().expect("mirror");
    let r = Mat4::from_scale(Vec3::new(-1.0, 1.0, 1.0));
    let mut rng = Seeded(0x0001_04e5);
    for round in 0..200 {
        let mut pose = skeleton.bind_pose_pose();
        for j in 0..pose.len() {
            pose.translations[j] += Vec3::new(rng.unit(), rng.unit(), rng.unit()) * 0.1;
            pose.rotations[j] =
                Quat::from_xyzw(rng.unit(), rng.unit(), rng.unit(), rng.unit() + 2.0).normalize();
        }
        let mirrored = mirror.mirror_pose(&pose);
        let w = skeleton.globals(&pose, None);
        let w_mirrored = skeleton.globals(&mirrored, None);
        for (j, &got) in w_mirrored.iter().enumerate() {
            let m = mirror.partners()[j] as usize;
            let want = r * w[m] * r;
            let diff = (want - got)
                .to_cols_array()
                .iter()
                .fold(0.0f32, |a, d| a.max(d.abs()));
            assert!(
                diff <= 1e-5,
                "round {round} joint {j}: world mirror off by {diff}"
            );
        }
    }
}

#[test]
fn rig_mirror_follow_solves_only_the_partner_arm() {
    let skeleton = biped();
    let mut doc = RigGraphDocument {
        mirror: Some(mirror_x()),
        chains: vec![
            chain("ArmL", "upperarm_l", "hand_l", RigSolverKind::TwoBone),
            chain("ArmR", "upperarm_r", "hand_r", RigSolverKind::TwoBone),
            chain("Spine", "pelvis", "head", RigSolverKind::Fabrik),
        ],
        controls: vec![
            control("hand_l", "hand_l", effector("ArmL"), ControlMode::Ik),
            control("hand_r", "hand_r", effector("ArmR"), ControlMode::Ik),
            control("head_ik", "head", effector("Spine"), ControlMode::Ik),
        ],
        ..RigGraphDocument::default()
    };
    // The saved partner field may carry the derived partner.
    doc.controls[0].mirror_of = Some("hand_r".to_string());
    let compiled = doc.compile(&skeleton).expect("compiles");
    let arm_l = compiled.chain_index("ArmL").expect("ArmL");
    let arm_r = compiled.chain_index("ArmR").expect("ArmR");
    let spine = compiled.chain_index("Spine").expect("Spine");
    assert_eq!(compiled.chains()[arm_l].partner, Some(arm_r));
    assert_eq!(compiled.chains()[arm_r].partner, Some(arm_l));
    assert_eq!(
        compiled.chains()[spine].partner,
        Some(spine),
        "a centerline chain is its own partner"
    );

    let hand = compiled.control_index("hand_l").expect("hand_l");
    let start = skeleton.bind_pose_pose();
    let target = world_position(&skeleton, &start, "upperarm_l") + Vec3::new(-0.3, -0.25, -0.2);
    let mut pose = start.clone();
    let mut scratch = RigSolveScratch::default();
    let mut report = RigSolveReport::default();
    let inputs = RigInputs {
        controls: vec![input(hand, Some(target), None)],
        mirror_follow: true,
    };
    solve_into(&compiled, &mut pose, &inputs, &mut scratch, &mut report);
    assert_eq!(report.mirrored_chains, vec![arm_r], "exactly ArmR follows");
    let right = world_position(&skeleton, &pose, "hand_r");
    let want = Vec3::new(-target.x, target.y, target.z);
    let partner = compiled.control_index("hand_r").expect("partner");
    assert_eq!(scratch.mirrored_target(partner), Some(want));
    assert_eq!(scratch.mirrored_target(hand), None);
    assert_eq!(scratch.mirrored_target(usize::MAX), None);
    assert!(
        right.distance(want) < 1e-3,
        "hand_r at {right:?}, mirrored goal {want:?}"
    );
    for name in ["pelvis", "spine_01", "spine_02", "neck_01", "head"] {
        let j = skeleton.joint_index(name).expect("joint");
        assert!(!report.moved.contains(&j), "{name} moved");
    }
    // A subsequent non-mirrored solve must not leak the last mirrored target.
    solve_into(
        &compiled,
        &mut pose,
        &RigInputs::default(),
        &mut scratch,
        &mut report,
    );
    assert_eq!(scratch.mirrored_target(partner), None);
    // Invalid poses clear the exposed goals as well.
    solve_into(&compiled, &mut pose, &inputs, &mut scratch, &mut report);
    let mut short = Pose::from_identity(0);
    solve_into(&compiled, &mut short, &inputs, &mut scratch, &mut report);
    assert_eq!(scratch.mirrored_target(partner), None);
    // Without mirror-follow only the left arm moves.
    let alone = solve(&compiled, &start, &moves(vec![input(hand, Some(target), None)]));
    assert_eq!(
        world_position(&skeleton, &alone, "hand_r"),
        world_position(&skeleton, &start, "hand_r")
    );
}

// ---------------------------------------------------------------------------------------------
// § 6 / § 12.3: FK/IK switching

#[test]
fn rig_fk_ik_preserves_pose_hash() {
    let skeleton = biped();
    let mut compiled = arm_document().compile(&skeleton).expect("compiles");
    let hand = compiled.control_index("hand_l").expect("hand");
    let upper_fk = compiled.control_index("upperarm_l_fk").expect("upper fk");
    let lower_fk = compiled.control_index("lowerarm_l_fk").expect("lower fk");
    let start = skeleton.bind_pose_pose();
    let target = world_position(&skeleton, &start, "upperarm_l") + Vec3::new(-0.3, -0.2, -0.25);
    let posed = solve(&compiled, &start, &moves(vec![input(hand, Some(target), None)]));
    let h = pose_hash(&posed);
    assert_ne!(h, pose_hash(&start), "the IK solve moved the arm");

    // IK -> FK: the pose is untouched and the chain's joints are held by FK.
    let switch = compiled.set_mode(hand, ControlMode::Fk, &posed).expect("switch");
    let arm: Vec<u32> = ["upperarm_l", "lowerarm_l", "hand_l"]
        .iter()
        .filter_map(|n| skeleton.joint_index(n))
        .collect();
    assert_eq!(switch, ModeSwitch::ToFk { joints: arm });
    assert_eq!(pose_hash(&solve(&compiled, &posed, &RigInputs::default())), h);
    // The effector's target is discarded: moving it in FK mode does nothing.
    let mut scratch = RigSolveScratch::default();
    let mut report = RigSolveReport::default();
    let mut pose = posed.clone();
    solve_into(
        &compiled,
        &mut pose,
        &moves(vec![input(hand, Some(target + Vec3::X), None)]),
        &mut scratch,
        &mut report,
    );
    assert_eq!(pose_hash(&pose), h);
    assert_eq!(report.ignored, 1);
    // Holding the FK controls where they are keeps the bits.
    let (_, upper_rotation) = compiled.control_world(upper_fk, &posed).expect("upper");
    let (_, lower_rotation) = compiled.control_world(lower_fk, &posed).expect("lower");
    let held = solve(
        &compiled,
        &posed,
        &moves(vec![
            input(upper_fk, None, Some(upper_rotation)),
            input(lower_fk, None, Some(lower_rotation)),
        ]),
    );
    assert_eq!(pose_hash(&held), h);

    // FK -> IK: the effector snaps to the tip and a solve to that seed leaves the pose.
    let switch = compiled.set_mode(hand, ControlMode::Ik, &posed).expect("switch");
    let ModeSwitch::ToIk {
        translation,
        rotation,
    } = switch
    else {
        panic!("FK -> IK seeds the effector, got {switch:?}");
    };
    assert_eq!(translation, world_position(&skeleton, &posed, "hand_l"));
    let seeded = solve(
        &compiled,
        &posed,
        &moves(vec![input(hand, Some(translation), Some(rotation))]),
    );
    assert_eq!(
        pose_hash(&seeded),
        h,
        "solving to the seeded target popped the pose"
    );
    // Switching to the mode it already has is a no-op.
    assert_eq!(
        compiled.set_mode(hand, ControlMode::Ik, &posed).expect("switch"),
        ModeSwitch::Unchanged
    );
}

#[test]
fn rig_presets_capture_and_apply() {
    let skeleton = biped();
    let mut doc = arm_document();
    let compiled = doc.compile(&skeleton).expect("compiles");
    let hand = compiled.control_index("hand_l").expect("hand");
    let start = skeleton.bind_pose_pose();
    let target = world_position(&skeleton, &start, "upperarm_l") + Vec3::new(-0.3, -0.2, -0.25);
    let posed = solve(&compiled, &start, &moves(vec![input(hand, Some(target), None)]));
    doc.poses.push(PosePreset::capture(
        "reach",
        PresetSource::Bind,
        &skeleton,
        &posed,
    ));
    let compiled = doc.compile(&skeleton).expect("compiles with the preset");
    let preset = compiled.preset_index("reach").expect("preset");
    let mut pose = start.clone();
    compiled.apply_preset(preset, &mut pose).expect("apply");
    assert_eq!(pose_hash(&pose), pose_hash(&posed));
    assert_eq!(
        compiled.preset_index("missing").map_err(|e| e.code()),
        Err("unknown_preset")
    );
}

// ---------------------------------------------------------------------------------------------
// § 4 / § 12.2: one refusal per error code

fn compile_code(doc: &RigGraphDocument) -> &'static str {
    match doc.compile(&biped()) {
        Ok(_) => "ok",
        Err(e) => e.code(),
    }
}

fn validate_code(doc: &RigGraphDocument) -> &'static str {
    match doc.validate() {
        Ok(()) => "ok",
        Err(e) => e.code(),
    }
}

#[test]
fn rig_compile_accepts_the_base_documents() {
    assert_eq!(compile_code(&arm_document()), "ok");
    assert_eq!(compile_code(&spine_document(RigSolverKind::Fabrik)), "ok");
    assert_eq!(compile_code(&RigGraphDocument::default()), "ok");
}

#[test]
fn rig_compile_rejects_duplicate_control() {
    let mut doc = arm_document();
    doc.controls
        .push(control("hand_l", "hand_l", fk("hand_l", false), ControlMode::Fk));
    assert_eq!(validate_code(&doc), "duplicate_control");
    assert_eq!(compile_code(&doc), "duplicate_control");
}

#[test]
fn rig_compile_rejects_duplicate_chain() {
    let mut doc = arm_document();
    doc.chains
        .push(chain("ArmL", "upperarm_r", "hand_r", RigSolverKind::TwoBone));
    assert_eq!(validate_code(&doc), "duplicate_chain");
    assert_eq!(compile_code(&doc), "duplicate_chain");
}

#[test]
fn rig_compile_rejects_duplicate_constraint() {
    let (_, mut doc) = triad();
    doc.constraints = vec![
        point("follow", "ctrl_a", "ctrl_b", false),
        point("follow", "ctrl_c", "ctrl_b", false),
    ];
    assert_eq!(validate_code(&doc), "duplicate_constraint");
}

#[test]
fn rig_compile_rejects_duplicate_pose() {
    let mut doc = arm_document();
    let preset = PosePreset {
        name: "idle".to_string(),
        source: PresetSource::Bind,
        joints: Vec::new(),
    };
    doc.poses = vec![preset.clone(), preset];
    assert_eq!(validate_code(&doc), "duplicate_pose");
    assert_eq!(compile_code(&doc), "duplicate_pose");
}

#[test]
fn rig_compile_rejects_duplicate_chain_span() {
    let mut doc = arm_document();
    doc.chains
        .push(chain("ArmL2", "upperarm_l", "hand_l", RigSolverKind::Fabrik));
    assert_eq!(validate_code(&doc), "duplicate_chain_span");
    assert_eq!(compile_code(&doc), "duplicate_chain_span");
}

#[test]
fn rig_compile_rejects_duplicate_binding() {
    let mut doc = arm_document();
    doc.controls
        .push(control("hand_l_2", "hand_l", effector("ArmL"), ControlMode::Ik));
    assert_eq!(validate_code(&doc), "duplicate_binding");
    let mut doc = arm_document();
    doc.controls
        .push(control("pole_2", "upperarm_l", pole("ArmL"), ControlMode::Ik));
    assert_eq!(compile_code(&doc), "duplicate_binding");
}

#[test]
fn rig_compile_rejects_unknown_chain() {
    let mut doc = arm_document();
    doc.controls
        .push(control("hand_r", "hand_r", effector("ArmR"), ControlMode::Ik));
    assert_eq!(validate_code(&doc), "unknown_chain");
    assert_eq!(compile_code(&doc), "unknown_chain");
}

#[test]
fn rig_compile_rejects_unknown_joint() {
    // Not a load error: `validate` passes, `compile(&skeleton)` refuses.
    let mut doc = arm_document();
    doc.chains[0].tip = "hand_left".to_string();
    assert_eq!(validate_code(&doc), "ok");
    assert_eq!(compile_code(&doc), "unknown_joint");
    let mut doc = arm_document();
    doc.controls.push(control(
        "tail_fk",
        "tail_01",
        fk("tail_01", false),
        ControlMode::Fk,
    ));
    assert_eq!(validate_code(&doc), "ok");
    assert_eq!(compile_code(&doc), "unknown_joint");
    let mut doc = arm_document();
    doc.poses.push(PosePreset {
        name: "bad".to_string(),
        source: PresetSource::Bind,
        joints: vec![PresetJoint {
            joint: "nope".to_string(),
            rotation: Quat::IDENTITY,
            translation: Vec3::ZERO,
            scale: Vec3::ONE,
        }],
    });
    assert_eq!(compile_code(&doc), "unknown_joint");
}

#[test]
fn rig_compile_rejects_unknown_control() {
    let (_, mut doc) = triad();
    doc.constraints = vec![point("follow", "ctrl_a", "ctrl_z", false)];
    assert_eq!(validate_code(&doc), "unknown_control");
    doc.constraints = vec![point("follow", "ctrl_z", "ctrl_a", false)];
    assert_eq!(validate_code(&doc), "unknown_control");
}

#[test]
fn rig_compile_rejects_chain_not_a_chain() {
    // hand_r is not under upperarm_l. Not a load error.
    let mut doc = arm_document();
    doc.chains[0].tip = "hand_r".to_string();
    doc.chains[0].solver = RigSolverKind::Fabrik;
    assert_eq!(validate_code(&doc), "ok");
    assert_eq!(compile_code(&doc), "chain_not_a_chain");
    // root == tip is no chain either.
    doc.chains[0].tip = "upperarm_l".to_string();
    assert_eq!(compile_code(&doc), "chain_not_a_chain");
}

#[test]
fn rig_compile_rejects_chain_not_two_bone() {
    let mut doc = arm_document();
    doc.chains[0].root = "spine_02".to_string(); // four joints
    assert_eq!(validate_code(&doc), "ok");
    assert_eq!(compile_code(&doc), "chain_not_two_bone");
    let mut doc = arm_document();
    doc.chains[0].root = "lowerarm_l".to_string(); // two joints
    assert_eq!(compile_code(&doc), "chain_not_two_bone");
}

#[test]
fn rig_compile_rejects_cyclic_constraint() {
    let (_, mut doc) = triad();
    doc.constraints = vec![
        point("a_b", "ctrl_a", "ctrl_b", false),
        point("b_c", "ctrl_b", "ctrl_c", false),
        point("c_a", "ctrl_c", "ctrl_a", false),
    ];
    assert_eq!(validate_code(&doc), "cyclic_constraint");
    doc.constraints = vec![point("self", "ctrl_a", "ctrl_a", false)];
    assert_eq!(validate_code(&doc), "cyclic_constraint");
    // A diamond is no cycle.
    doc.constraints = vec![
        point("a_b", "ctrl_a", "ctrl_b", false),
        point("a_c", "ctrl_a", "ctrl_c", false),
        point("b_c", "ctrl_b", "ctrl_c", false),
    ];
    assert_eq!(validate_code(&doc), "ok");
}

#[test]
fn rig_compile_rejects_iterations_outside_1_to_256() {
    for (iterations, want) in [(0, "bad_setting"), (1, "ok"), (256, "ok"), (257, "bad_setting")] {
        let mut doc = spine_document(RigSolverKind::Fabrik);
        doc.chains[0].iterations = Some(iterations);
        assert_eq!(validate_code(&doc), want, "iterations {iterations}");
        assert_eq!(compile_code(&doc), want, "iterations {iterations}");
    }
}

#[test]
fn rig_compile_rejects_bad_tolerance() {
    for tolerance in [0.0, -1e-3, f32::NAN, f32::INFINITY] {
        let mut doc = spine_document(RigSolverKind::Fabrik);
        doc.chains[0].tolerance = Some(tolerance);
        assert_eq!(validate_code(&doc), "bad_setting", "tolerance {tolerance}");
    }
}

#[test]
fn rig_compile_rejects_weight_outside_0_to_1() {
    for (weight, want) in [
        (-0.1, "bad_setting"),
        (0.0, "ok"),
        (1.0, "ok"),
        (1.5, "bad_setting"),
        (f32::NAN, "bad_setting"),
    ] {
        let (skeleton, mut doc) = triad();
        let mut c = point("follow", "ctrl_a", "ctrl_b", false);
        c.weight = weight;
        doc.constraints = vec![c];
        assert_eq!(validate_code(&doc), want, "weight {weight}");
        let compiled = doc.compile(&skeleton).map(|_| ()).map_err(|e| e.code());
        assert_eq!(compiled.err().unwrap_or("ok"), want, "weight {weight}");
    }
}

#[test]
fn rig_compile_rejects_bad_mirror() {
    // Rule 6 (load): a token used twice.
    let mut doc = arm_document();
    doc.mirror = Some(MirrorSetup {
        axis: MirrorAxis::X,
        pairs: vec![("_l".into(), "_r".into()), ("_r".into(), "_x".into())],
    });
    assert_eq!(validate_code(&doc), "bad_mirror");
    // Rule 8 (compile): a partner map that breaks the hierarchy.
    let skeleton = Skeleton::from_local_bind(
        ["pelvis", "hand_l", "hand_r"].map(String::from).to_vec(),
        vec![None, Some(0), Some(1)],
        vec![LocalBind::default(); 3],
    )
    .expect("builds");
    let doc = RigGraphDocument {
        mirror: Some(mirror_x()),
        ..RigGraphDocument::default()
    };
    assert_eq!(validate_code(&doc), "ok");
    assert_eq!(
        doc.compile(&skeleton).map(|_| ()).map_err(|e| e.code()),
        Err("bad_mirror")
    );
    // Rule 8: a swapped name missing from the skeleton.
    let lonely = Skeleton::from_local_bind(
        ["pelvis", "hand_l"].map(String::from).to_vec(),
        vec![None, Some(0)],
        vec![LocalBind::default(); 2],
    )
    .expect("builds");
    assert_eq!(
        doc.compile(&lonely).map(|_| ()).map_err(|e| e.code()),
        Err("bad_mirror")
    );
    // Rule 8: partner controls must bind mirrored joints.
    let doc = RigGraphDocument {
        mirror: Some(mirror_x()),
        controls: vec![
            control("hand_l", "hand_l", fk("hand_l", false), ControlMode::Fk),
            control("hand_r", "hand_r", fk("lowerarm_r", false), ControlMode::Fk),
        ],
        ..RigGraphDocument::default()
    };
    assert_eq!(compile_code(&doc), "bad_mirror");
    // Rule 8: a loaded `mirror_of` that is not the derived partner.
    let mut doc = arm_document();
    doc.mirror = Some(mirror_x());
    doc.controls[0].mirror_of = Some("hand_r".to_string()); // no control named hand_r
    assert_eq!(compile_code(&doc), "bad_mirror");
    // `hand_left` is not the partner of `hand_right`: delimited tokens only.
    let words = Skeleton::from_local_bind(
        ["pelvis", "hand_left", "hand_right"].map(String::from).to_vec(),
        vec![None, Some(0), Some(0)],
        vec![LocalBind::default(); 3],
    )
    .expect("builds");
    let doc = RigGraphDocument {
        mirror: Some(mirror_x()),
        ..RigGraphDocument::default()
    };
    let compiled = doc
        .compile(&words)
        .expect("no tokens match: every joint is its own partner");
    assert_eq!(compiled.mirror().expect("mirror").partners(), &[0, 1, 2]);
}

#[test]
fn rig_error_codes_are_lowercase_and_listed() {
    let samples = [
        RigGraphError::DuplicateControl(String::new()),
        RigGraphError::UnknownConstraint(String::new()),
        RigGraphError::UnknownPreset(String::new()),
        RigGraphError::BadSetting(String::new()),
    ];
    for code in RIG_GRAPH_ERROR_CODES {
        assert!(
            code.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'),
            "{code}"
        );
    }
    for e in samples {
        assert!(RIG_GRAPH_ERROR_CODES.contains(&e.code()));
    }
    // Chain limits reuse the graph's shape.
    let mut doc = spine_document(RigSolverKind::Fabrik);
    doc.chains[0].limits = Some(ChainLimits::Uniform(regia_animation::chain_ik::JointLimit::Free));
    assert_eq!(compile_code(&doc), "ok");
}

// ---------------------------------------------------------------------------------------------
// Edge cases

#[test]
fn rig_parent_constraint_carries_the_rest_offset_in_the_target_frame() {
    let (skeleton, mut doc) = triad();
    doc.constraints = vec![RigConstraint {
        name: "a_parented_to_b".to_string(),
        on: "ctrl_a".to_string(),
        kind: ConstraintKind::Parent {
            target: "ctrl_b".to_string(),
        },
        weight: 1.0,
        enabled: true,
        maintain_offset: true,
    }];
    let compiled = doc.compile(&skeleton).expect("compiles");
    let b = compiled.control_index("ctrl_b").expect("b");
    let quarter = Quat::from_rotation_z(std::f32::consts::FRAC_PI_2);
    // b turns a quarter about Z where it stands: a's rest offset (1, -1, 0) from b turns with it.
    let pose = solve(
        &compiled,
        &skeleton.bind_pose_pose(),
        &moves(vec![input(b, None, Some(quarter))]),
    );
    let a_at = world_position(&skeleton, &pose, "a");
    assert!(a_at.distance(Vec3::new(1.0, 2.0, 0.0)) < 1e-5, "a at {a_at:?}");
    let a = skeleton.joint_index("a").expect("a") as usize;
    assert!(pose.rotations[a].angle_between(quarter) < 1e-5);
}

#[test]
fn rig_pole_alone_swings_the_elbow_and_keeps_the_hand() {
    let skeleton = biped();
    let compiled = arm_document().compile(&skeleton).expect("compiles");
    let hand = compiled.control_index("hand_l").expect("hand");
    let pole_control = compiled.control_index("arm_pole_l").expect("pole");
    let start = skeleton.bind_pose_pose();
    let shoulder = world_position(&skeleton, &start, "upperarm_l");
    let target = shoulder + Vec3::new(-0.3, -0.25, -0.2);
    let reached = solve(
        &compiled,
        &start,
        &moves(vec![
            input(hand, Some(target), None),
            input(pole_control, Some(shoulder + Vec3::new(0.0, 0.0, 0.5)), None),
        ]),
    );
    let low_pole = shoulder + Vec3::new(-0.2, -0.6, 0.0);
    let mut pose = reached.clone();
    let mut scratch = RigSolveScratch::default();
    let mut report = RigSolveReport::default();
    solve_into(
        &compiled,
        &mut pose,
        &moves(vec![input(pole_control, Some(low_pole), None)]),
        &mut scratch,
        &mut report,
    );
    assert_eq!(report.residuals.len(), 1, "a pole move alone re-solves its chain");
    let tip = world_position(&skeleton, &pose, "hand_l");
    assert!(
        tip.distance(target) < 1e-3,
        "the hand drifted by {}",
        tip.distance(target)
    );
    let line = (tip - shoulder).normalize();
    let off_line = |p: Vec3| {
        let v = p - shoulder;
        v - line * v.dot(line)
    };
    let elbow = world_position(&skeleton, &pose, "lowerarm_l");
    assert!(
        off_line(elbow).dot(off_line(low_pole)) > 0.0,
        "the elbow did not follow the pole"
    );
}

#[test]
fn rig_bad_inputs_are_ignored_and_change_nothing() {
    let skeleton = biped();
    let compiled = arm_document().compile(&skeleton).expect("compiles");
    let start = skeleton.bind_pose_pose();
    let mut scratch = RigSolveScratch::default();
    let mut report = RigSolveReport::default();
    // An index past the controls.
    let mut pose = start.clone();
    solve_into(
        &compiled,
        &mut pose,
        &moves(vec![input(99, Some(Vec3::ONE), None)]),
        &mut scratch,
        &mut report,
    );
    assert_eq!((report.ignored, pose_hash(&pose)), (1, pose_hash(&start)));
    assert!(report.moved.is_empty());
    // An FK control in IK mode does not move its joint.
    let mut doc = arm_document();
    doc.controls[2].mode = ControlMode::Ik;
    let compiled = doc.compile(&skeleton).expect("compiles");
    let upper_fk = compiled.control_index("upperarm_l_fk").expect("fk");
    solve_into(
        &compiled,
        &mut pose,
        &moves(vec![input(upper_fk, None, Some(Quat::from_rotation_x(0.5)))]),
        &mut scratch,
        &mut report,
    );
    assert_eq!((report.ignored, pose_hash(&pose)), (1, pose_hash(&start)));
    // A pose shorter than the skeleton is left alone.
    let mut short = Pose::from_identity(3);
    let hand = compiled.control_index("hand_l").expect("hand");
    solve_into(
        &compiled,
        &mut short,
        &moves(vec![input(hand, Some(Vec3::ONE), None)]),
        &mut scratch,
        &mut report,
    );
    assert_eq!(pose_bits(&short), pose_bits(&Pose::from_identity(3)));
    assert_eq!(report.ignored, 1);
}

#[test]
fn rig_fk_binding_reports_mode_changes_without_pose_changes() {
    let skeleton = biped();
    let mut compiled = arm_document().compile(&skeleton).expect("compiles");
    let control = compiled
        .controls()
        .iter()
        .position(|c| matches!(c.binding, regia_animation::rig_graph::CompiledBinding::Fk { .. }))
        .expect("FK control");
    let pose = skeleton.bind_pose_pose();
    let before = pose_hash(&pose);
    let (translation, rotation) = compiled.control_world(control, &pose).expect("world");
    assert_eq!(
        compiled
            .set_mode(control, ControlMode::Ik, &pose)
            .expect("switch"),
        ModeSwitch::ToIk {
            translation,
            rotation
        }
    );
    assert_eq!(compiled.controls()[control].mode, ControlMode::Ik);
    assert_eq!(
        compiled
            .set_mode(control, ControlMode::Ik, &pose)
            .expect("same mode"),
        ModeSwitch::Unchanged
    );
    assert!(matches!(
        compiled.set_mode(control, ControlMode::Fk, &pose).expect("back"),
        ModeSwitch::ToFk { .. }
    ));
    assert_eq!(pose_hash(&pose), before);
}

#[test]
fn rig_mirror_goals_include_poles_and_respect_explicit_partner_inputs() {
    let skeleton = biped();
    let doc = RigGraphDocument {
        mirror: Some(mirror_x()),
        chains: vec![
            chain("ArmL", "upperarm_l", "hand_l", RigSolverKind::TwoBone),
            chain("ArmR", "upperarm_r", "hand_r", RigSolverKind::TwoBone),
        ],
        controls: vec![
            control("hand_l", "hand_l", effector("ArmL"), ControlMode::Ik),
            control("hand_r", "hand_r", effector("ArmR"), ControlMode::Ik),
            control("pole_l", "upperarm_l", pole("ArmL"), ControlMode::Ik),
            control("pole_r", "upperarm_r", pole("ArmR"), ControlMode::Ik),
        ],
        ..RigGraphDocument::default()
    };
    let compiled = doc.compile(&skeleton).expect("compiles");
    let mut pose = skeleton.bind_pose_pose();
    let goal = Vec3::new(3.0, 2.0, 0.3);
    let pole_goal = Vec3::new(0.3, 0.5, -0.5);
    let mut scratch = RigSolveScratch::default();
    let mut report = RigSolveReport::default();
    let inputs = RigInputs {
        controls: vec![input(0, Some(goal), None), input(2, Some(pole_goal), None)],
        mirror_follow: true,
    };
    solve_into(&compiled, &mut pose, &inputs, &mut scratch, &mut report);
    assert_eq!(
        scratch.mirrored_target(1),
        Some(MirrorAxis::X.reflect_translation(goal))
    );
    assert_eq!(
        scratch.mirrored_target(3),
        Some(MirrorAxis::X.reflect_translation(pole_goal))
    );
    assert_eq!(scratch.mirrored_target(0), None);
    assert_eq!(scratch.mirrored_target(2), None);
    // Both sides explicitly driven: neither side is mirror-followed.
    let both = RigInputs {
        controls: vec![
            input(0, Some(goal), None),
            input(1, Some(-goal), None),
            input(2, Some(pole_goal), None),
            input(3, Some(-pole_goal), None),
        ],
        mirror_follow: true,
    };
    solve_into(&compiled, &mut pose, &both, &mut scratch, &mut report);
    assert!(report.mirrored_chains.is_empty());
    for control in 0..4 {
        assert_eq!(scratch.mirrored_target(control), None);
    }
    // Turning mirror follow off clears previous goals even when the inputs still move controls.
    solve_into(&compiled, &mut pose, &inputs, &mut scratch, &mut report);
    let single_side = RigInputs {
        mirror_follow: false,
        ..inputs
    };
    solve_into(&compiled, &mut pose, &single_side, &mut scratch, &mut report);
    assert_eq!(scratch.mirrored_target(1), None);
    assert_eq!(scratch.mirrored_target(3), None);
}
