// SPDX-License-Identifier: MIT-0
//! The Rig Graph case (spec 104 § 12.6, R-05): the sample's checked-in `assets/biped.riggraph.ron`
//! runs through the whole `regia_animation::rig_graph` path on the demo humanoid.
//!
//! Steps: parse the asset (and check it is in canonical form), compile it on the skeleton, solve
//! one pose from bind (left hand, left foot and head targets, with poles; mirror-follow solves
//! the right arm and leg to the reflected targets), mirror the pose and check the involution and
//! the world-space definition, capture the pose as a preset, write the document atomically and
//! read it back, then apply the preset to the bind pose and compare hashes.
//!
//! [`run_case`] returns the numbers; `tests/rig_graph_acceptance.rs` asserts them against the
//! pure `rig_graph::solve` oracle. [`BudgetRig`] is the warm solve the binary times with
//! `--rig-graph-budget`; the library itself reads no clock.

use std::path::Path;

use regia_animation::Skeleton;
use regia_animation::demo_rig::{DemoRig, RigNaming, demo_humanoid};
use regia_animation::pose::Pose;
use regia_animation::rig_graph::{
    CompiledRigGraph, ControlBinding, ControlInput, ControlMode, ControlShape, ControlSpace, PosePreset,
    PresetSource, RIGGRAPH_SUFFIX, RigChain, RigControl, RigGraphDocument, RigInputs, RigSolveReport,
    RigSolveScratch, RigSolverKind, pose_hash, solve_into,
};
use regia_animation::skeleton::LocalBind;
use regia_core::math::{Mat4, Quat, Vec3};

/// The sample rig: five chains (FABRIK spine, two-bone arms and legs) and eleven controls on the
/// demo humanoid's game joint names, with an X mirror.
pub const BIPED_RIG_RON: &str = include_str!("../assets/biped.riggraph.ron");

/// Joints in the case's skeleton (the demo humanoid, game naming).
pub const CASE_RIG_JOINTS: usize = 20;
/// Controls in [`BIPED_RIG_RON`].
pub const CASE_RIG_CONTROLS: usize = 11;
/// Chains in [`BIPED_RIG_RON`].
pub const CASE_RIG_CHAINS: usize = 5;

/// The left hand's world target, meters (the demo humanoid faces −Z with its left side on −X).
pub const HAND_TARGET: Vec3 = Vec3::new(-0.46, 1.22, -0.2);
/// The left elbow's pole: behind the shoulder.
pub const ARM_POLE: Vec3 = Vec3::new(-0.35, 1.45, 0.4);
/// The left foot's world target: raised and forward.
pub const FOOT_TARGET: Vec3 = Vec3::new(-0.1, 0.25, -0.25);
/// The left knee's pole: in front of the knee.
pub const KNEE_POLE: Vec3 = Vec3::new(-0.1, 0.55, -0.6);
/// The head's world target: a small forward lean.
pub const HEAD_TARGET: Vec3 = Vec3::new(0.0, 1.58, -0.12);

/// Largest accepted distance from a solved tip to its target, meters (spec 104 § 12.2: 1 mm).
pub const REACH_BOUND: f32 = 1e-3;
/// Largest accepted world-space difference between a mirrored pose and the reflected pose (spec
/// 104 § 5.5).
pub const MIRROR_WORLD_BOUND: f32 = 1e-5;

/// `pose_hash` of the solved pose. The solvers use the `det` math, so this value holds on every
/// target; the acceptance test also recomputes it through the pure `rig_graph::solve`.
pub const ORACLE_POSE_HASH: u64 = 0xa377750ac90053ec;

/// The preset the case captures from the solved pose.
pub const PRESET_NAME: &str = "lab_reach";

/// What one run of the case measured.
#[derive(Clone, Debug, PartialEq)]
pub struct RigGraphCaseReport {
    /// Joints in the skeleton.
    pub joints: usize,
    /// Controls in the compiled rig.
    pub controls: usize,
    /// Chains in the compiled rig.
    pub chains: usize,
    /// Chain solves in the pass (one per entry of the solve report's residuals).
    pub chain_solves: usize,
    /// Distinct chains mirror-follow solved.
    pub mirrored_chains: usize,
    /// Inputs the pass ignored.
    pub ignored: u32,
    /// Largest residual of any chain solve, meters.
    pub worst_residual: f32,
    /// Distance from the right hand to the reflected left-hand target, meters.
    pub mirrored_hand_miss: f32,
    /// `pose_hash` of the bind pose.
    pub bind_hash: u64,
    /// `pose_hash` of the solved pose.
    pub posed_hash: u64,
    /// `pose_hash` of the mirrored solved pose.
    pub mirrored_hash: u64,
    /// `mirror(mirror(pose))` equals the pose bit for bit.
    pub mirror_involution: bool,
    /// Largest world-matrix element difference between the mirrored pose and the reflection of
    /// the solved pose.
    pub mirror_world_error: f32,
    /// The checked-in asset re-saves to the same bytes.
    pub asset_canonical: bool,
    /// Where the document with the preset was written.
    pub saved_path: String,
    /// The written document parses and re-saves to the same bytes.
    pub saved_round_trip: bool,
    /// `pose_hash` of the bind pose with the saved preset applied, after the reload.
    pub preset_hash: u64,
}

/// The demo humanoid with game joint names (`upperarm_l`, `hand_l`, `thigh_l`, …).
///
/// # Errors
///
/// When the demo joint table does not build a skeleton.
pub fn sample_biped() -> Result<Skeleton, String> {
    demo_humanoid(&DemoRig {
        naming: RigNaming::Game,
        ..DemoRig::default()
    })
    .ok_or_else(|| "the demo humanoid did not build".to_string())
}

/// The case's control targets, by control name, in input order.
#[must_use]
pub fn case_targets() -> [(&'static str, Vec3); 5] {
    [
        ("head_ik", HEAD_TARGET),
        ("hand_l", HAND_TARGET),
        ("arm_pole_l", ARM_POLE),
        ("foot_l", FOOT_TARGET),
        ("knee_pole_l", KNEE_POLE),
    ]
}

fn case_inputs(compiled: &CompiledRigGraph) -> Result<RigInputs, String> {
    let mut controls = Vec::with_capacity(5);
    for (name, at) in case_targets() {
        let control = compiled
            .control_index(name)
            .map_err(|e| format!("{}: {e}", e.code()))?;
        controls.push(ControlInput {
            control,
            translation: Some(at),
            rotation: None,
        });
    }
    Ok(RigInputs {
        controls,
        mirror_follow: true,
    })
}

fn compile(doc: &RigGraphDocument, skeleton: &Skeleton) -> Result<CompiledRigGraph, String> {
    doc.compile(skeleton)
        .map_err(|e| format!("the sample rig does not compile ({}): {e}", e.code()))
}

fn world_position(skeleton: &Skeleton, pose: &Pose, joint: &str) -> Result<Vec3, String> {
    let j = skeleton
        .joint_index(joint)
        .ok_or_else(|| format!("no joint {joint:?}"))? as usize;
    let globals = skeleton.globals(pose, None);
    globals
        .get(j)
        .map(|m| m.w_axis.truncate())
        .ok_or_else(|| format!("joint {joint:?} out of range"))
}

fn same_bits(a: &Pose, b: &Pose) -> bool {
    let v3 = |x: &[Vec3], y: &[Vec3]| {
        x.len() == y.len()
            && x.iter()
                .zip(y)
                .all(|(p, q)| p.to_array().map(f32::to_bits) == q.to_array().map(f32::to_bits))
    };
    v3(&a.translations, &b.translations)
        && v3(&a.scales, &b.scales)
        && a.rotations.len() == b.rotations.len()
        && a.rotations
            .iter()
            .zip(&b.rotations)
            .all(|(p, q)| p.to_array().map(f32::to_bits) == q.to_array().map(f32::to_bits))
}

/// Writes `text` to `path` through a temporary sibling and a rename, so a reader never sees a
/// partial file.
fn write_atomic(path: &Path, text: &str) -> Result<(), String> {
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, text).map_err(|e| format!("write {}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, path).map_err(|e| format!("rename to {}: {e}", path.display()))
}

/// Run the case, writing the document with its preset under `dir`.
///
/// # Errors
///
/// When the asset does not parse or compile, a control is missing, or the file IO fails. The
/// measured numbers are returned, not judged; [`run`] and the acceptance test judge them.
pub fn run_case(dir: &Path) -> Result<RigGraphCaseReport, String> {
    let _span = tracing::info_span!("anim_lab::rig_graph_case").entered();
    let skeleton = sample_biped()?;
    let mut doc = RigGraphDocument::from_ron_str(BIPED_RIG_RON)
        .map_err(|e| format!("the sample rig does not parse ({}): {e}", e.code()))?;
    let canonical = doc
        .to_ron_string()
        .map_err(|e| format!("the sample rig does not save ({}): {e}", e.code()))?;
    let asset_canonical = canonical == BIPED_RIG_RON;
    let compiled = compile(&doc, &skeleton)?;
    let inputs = case_inputs(&compiled)?;

    // One solve pass from bind.
    let bind = skeleton.bind_pose_pose();
    let mut pose = bind.clone();
    let mut scratch = RigSolveScratch::default();
    let mut report = RigSolveReport::default();
    solve_into(&compiled, &mut pose, &inputs, &mut scratch, &mut report);
    let posed_hash = pose_hash(&pose);
    let worst_residual = report.residuals.iter().fold(0.0f32, |a, r| a.max(r.residual));
    let mut mirrored_chains = report.mirrored_chains.clone();
    mirrored_chains.sort_unstable();
    mirrored_chains.dedup();

    // Mirror-follow put the right hand on the reflected left-hand target.
    let mirror = compiled
        .mirror()
        .ok_or_else(|| "the sample rig has no mirror setup".to_string())?;
    let axis = mirror.axis();
    let reflected = axis.reflect_translation(HAND_TARGET);
    let mirrored_hand_miss = world_position(&skeleton, &pose, "hand_r")?.distance(reflected);

    // The mirror: an involution bit for bit, and the reflection of the world pose.
    let mirrored = mirror.mirror_pose(&pose);
    let mirrored_hash = pose_hash(&mirrored);
    let mirror_involution = same_bits(&mirror.mirror_pose(&mirrored), &pose);
    let r = Mat4::from_scale(Vec3::ONE - 2.0 * axis.normal().abs());
    let w = skeleton.globals(&pose, None);
    let w_mirrored = skeleton.globals(&mirrored, None);
    let mut mirror_world_error = 0.0f32;
    for (j, got) in w_mirrored.iter().enumerate() {
        let m = mirror.partners().get(j).copied().unwrap_or(j as u32) as usize;
        let Some(source) = w.get(m) else { continue };
        let want = r * *source * r;
        for d in (want - *got).to_cols_array() {
            mirror_world_error = mirror_world_error.max(d.abs());
        }
    }

    // Save the pose as a preset, write the document, read it back.
    doc.poses.push(PosePreset::capture(
        PRESET_NAME,
        PresetSource::Bind,
        &skeleton,
        &pose,
    ));
    let text = doc
        .to_ron_string()
        .map_err(|e| format!("the rig does not save ({}): {e}", e.code()))?;
    std::fs::create_dir_all(dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
    let path = dir.join(format!("lab_biped{RIGGRAPH_SUFFIX}"));
    write_atomic(&path, &text)?;
    let read = std::fs::read_to_string(&path).map_err(|e| format!("read {}: {e}", path.display()))?;
    let reloaded = RigGraphDocument::from_ron_str(&read)
        .map_err(|e| format!("the saved rig does not parse ({}): {e}", e.code()))?;
    let saved_round_trip = reloaded
        .to_ron_string()
        .map_err(|e| format!("the saved rig does not re-save ({}): {e}", e.code()))?
        == read;

    // The preset restores the solved pose on the bind pose.
    let recompiled = compile(&reloaded, &skeleton)?;
    let preset = recompiled
        .preset_index(PRESET_NAME)
        .map_err(|e| format!("{}: {e}", e.code()))?;
    let mut restored = bind.clone();
    recompiled
        .apply_preset(preset, &mut restored)
        .map_err(|e| format!("{}: {e}", e.code()))?;

    Ok(RigGraphCaseReport {
        joints: skeleton.len(),
        controls: compiled.controls().len(),
        chains: compiled.chains().len(),
        chain_solves: report.residuals.len(),
        mirrored_chains: mirrored_chains.len(),
        ignored: report.ignored,
        worst_residual,
        mirrored_hand_miss,
        bind_hash: pose_hash(&bind),
        posed_hash,
        mirrored_hash,
        mirror_involution,
        mirror_world_error,
        asset_canonical,
        saved_path: path.display().to_string(),
        saved_round_trip,
        preset_hash: pose_hash(&restored),
    })
}

/// Run the case in a scratch folder under the system temp dir and return the lab's summary line.
///
/// # Errors
///
/// When [`run_case`] fails or its numbers miss a bound: the oracle hash, the 1 mm reach, the
/// mirror checks, the byte-identical save or the preset restore.
pub fn run() -> Result<String, String> {
    let dir = std::env::temp_dir().join(format!("anim_lab-rig-graph-{}", std::process::id()));
    let result = run_case(&dir);
    let _ = std::fs::remove_dir_all(&dir);
    let r = result?;
    let mut misses = Vec::new();
    if r.posed_hash != ORACLE_POSE_HASH {
        misses.push(format!(
            "posed hash {:016x} is not the oracle {ORACLE_POSE_HASH:016x}",
            r.posed_hash
        ));
    }
    if r.worst_residual > REACH_BOUND || r.mirrored_hand_miss > REACH_BOUND {
        misses.push(format!(
            "reach {:.2e} m, mirrored hand {:.2e} m (bound {REACH_BOUND} m)",
            r.worst_residual, r.mirrored_hand_miss
        ));
    }
    if !r.mirror_involution || r.mirror_world_error > MIRROR_WORLD_BOUND {
        misses.push(format!(
            "mirror involution {}, world error {:.2e}",
            r.mirror_involution, r.mirror_world_error
        ));
    }
    if !r.asset_canonical || !r.saved_round_trip || r.preset_hash != r.posed_hash {
        misses.push(format!(
            "canonical asset {}, saved round trip {}, preset hash {:016x}",
            r.asset_canonical, r.saved_round_trip, r.preset_hash
        ));
    }
    if !misses.is_empty() {
        return Err(format!("rig graph case: {}", misses.join("; ")));
    }
    Ok(format!(
        "anim_lab: rig graph {} joints, {} controls, {} chains: {} chain solves, worst residual {:.2e} m, mirror world error {:.2e}, pose {:016x}",
        r.joints, r.controls, r.chains, r.chain_solves, r.worst_residual, r.mirror_world_error, r.posed_hash
    ))
}

/// Joints of the budget rig: the demo humanoid plus four joints on each of five fingers per hand
/// (spec 104 § 10's full-body shape).
pub const BUDGET_RIG_JOINTS: usize = 60;
/// Controls of the budget rig: the case rig's IK controls, a look control and two FK controls per
/// finger.
pub const BUDGET_RIG_CONTROLS: usize = 30;
/// Chains of the budget rig: the case rig's five and a CCD neck.
pub const BUDGET_RIG_CHAINS: usize = 6;

const FINGERS: [&str; 5] = ["thumb", "index", "middle", "ring", "pinky"];

/// The demo humanoid with five four-joint fingers on each hand (60 joints).
fn budget_skeleton() -> Result<Skeleton, String> {
    let base = sample_biped()?;
    let mut names = base.joint_names.clone();
    let mut parents = base.parents.clone();
    let mut binds = base.bind_pose.clone();
    for (side, sign) in [("l", -1.0f32), ("r", 1.0)] {
        let hand = base
            .joint_index(&format!("hand_{side}"))
            .ok_or_else(|| format!("no joint hand_{side}"))?;
        for (f, finger) in FINGERS.iter().enumerate() {
            let mut parent = hand;
            for k in 1..=4 {
                let translation = if k == 1 {
                    Vec3::new(sign * 0.04, 0.0, (f as f32 - 2.0) * 0.02)
                } else {
                    Vec3::new(sign * 0.025, 0.0, 0.0)
                };
                parents.push(Some(parent));
                parent = names.len() as u32;
                names.push(format!("finger_{finger}_{k}_{side}"));
                binds.push(LocalBind {
                    translation,
                    ..LocalBind::default()
                });
            }
        }
    }
    Skeleton::from_local_bind(names, parents, binds).map_err(|e| format!("the budget skeleton: {e}"))
}

fn joint_control(name: String, joint: String, binding: ControlBinding, mode: ControlMode) -> RigControl {
    RigControl {
        name,
        shape: ControlShape::Circle,
        size: 0.02,
        color: None,
        space: ControlSpace::Joint {
            joint,
            offset: LocalBind::default(),
        },
        binding,
        mode,
        mirror_of: None,
    }
}

/// The budget rig's document: the case rig without its two FK body controls, plus a CCD neck
/// with a look control and two FK controls on every finger.
fn budget_document() -> Result<RigGraphDocument, String> {
    let mut doc = RigGraphDocument::from_ron_str(BIPED_RIG_RON)
        .map_err(|e| format!("the sample rig does not parse ({}): {e}", e.code()))?;
    doc.controls
        .retain(|c| c.name != "pelvis_ctrl" && c.name != "spine_fk");
    doc.chains.insert(
        1,
        RigChain {
            name: "Neck".to_string(),
            root: "spine_02".to_string(),
            tip: "head".to_string(),
            solver: RigSolverKind::Ccd,
            iterations: Some(8),
            tolerance: None,
            limits: None,
        },
    );
    doc.controls.push(joint_control(
        "look_ik".to_string(),
        "head".to_string(),
        ControlBinding::IkEffector {
            chain: "Neck".to_string(),
        },
        ControlMode::Ik,
    ));
    for side in ["l", "r"] {
        for finger in FINGERS {
            for k in 1..=2 {
                let joint = format!("finger_{finger}_{k}_{side}");
                doc.controls.push(joint_control(
                    format!("{joint}_fk"),
                    joint.clone(),
                    ControlBinding::Fk {
                        joint,
                        translate: false,
                    },
                    ControlMode::Fk,
                ));
            }
        }
    }
    Ok(doc)
}

/// The budget pass's inputs: the case targets (mirror-follow on), a look target and a curl on
/// every finger control.
fn budget_inputs(compiled: &CompiledRigGraph) -> Result<RigInputs, String> {
    let mut inputs = case_inputs(compiled)?;
    let look = compiled
        .control_index("look_ik")
        .map_err(|e| format!("{}: {e}", e.code()))?;
    inputs.controls.push(ControlInput {
        control: look,
        translation: Some(HEAD_TARGET + Vec3::new(0.0, 0.02, -0.03)),
        rotation: None,
    });
    for (side, sign) in [("l", 1.0f32), ("r", -1.0)] {
        for finger in FINGERS {
            for k in 1..=2 {
                let control = compiled
                    .control_index(&format!("finger_{finger}_{k}_{side}_fk"))
                    .map_err(|e| format!("{}: {e}", e.code()))?;
                inputs.controls.push(ControlInput {
                    control,
                    translation: None,
                    rotation: Some(Quat::from_rotation_z(sign * 0.6)),
                });
            }
        }
    }
    Ok(inputs)
}

/// The spec 104 § 10 full-body solve (60 joints, 30 controls, 6 chains), warm, for timing: the
/// compiled rig, its inputs and a reused scratch. Each [`BudgetRig::solve_once`] restarts from
/// bind, so every pass does the same work.
pub struct BudgetRig {
    compiled: CompiledRigGraph,
    inputs: RigInputs,
    bind: Pose,
    pose: Pose,
    scratch: RigSolveScratch,
    report: RigSolveReport,
}

impl BudgetRig {
    /// Build and compile the budget rig and run one pass to size the scratch.
    ///
    /// # Errors
    ///
    /// When the asset does not parse, the rig does not compile or a control is missing.
    pub fn new() -> Result<Self, String> {
        let skeleton = budget_skeleton()?;
        let compiled = compile(&budget_document()?, &skeleton)?;
        let inputs = budget_inputs(&compiled)?;
        let bind = skeleton.bind_pose_pose();
        let mut rig = BudgetRig {
            compiled,
            inputs,
            pose: bind.clone(),
            bind,
            scratch: RigSolveScratch::default(),
            report: RigSolveReport::default(),
        };
        rig.solve_once();
        Ok(rig)
    }

    /// One warm solve pass from bind; returns the chain solves it ran.
    pub fn solve_once(&mut self) -> usize {
        self.pose.clone_from(&self.bind);
        solve_into(
            &self.compiled,
            &mut self.pose,
            &self.inputs,
            &mut self.scratch,
            &mut self.report,
        );
        self.report.residuals.len()
    }

    /// Joints, controls and chains of the compiled rig.
    #[must_use]
    pub fn shape(&self) -> (usize, usize, usize) {
        (
            self.compiled.skeleton().len(),
            self.compiled.controls().len(),
            self.compiled.chains().len(),
        )
    }

    /// Inputs the last pass ignored.
    #[must_use]
    pub fn ignored(&self) -> u32 {
        self.report.ignored
    }

    /// Largest chain residual of the last pass, meters.
    #[must_use]
    pub fn worst_residual(&self) -> f32 {
        self.report
            .residuals
            .iter()
            .fold(0.0f32, |a, r| a.max(r.residual))
    }

    /// `pose_hash` of the last pass.
    #[must_use]
    pub fn hash(&self) -> u64 {
        pose_hash(&self.pose)
    }
}
