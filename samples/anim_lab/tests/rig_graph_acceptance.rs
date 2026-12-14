// SPDX-License-Identifier: MIT-0
//! Spec 104 § 12.6 (R-05) acceptance: the anim_lab Rig Graph case runs the graph end to end.
//!
//! The lab loads its checked-in `assets/biped.riggraph.ron`, compiles it on the demo humanoid,
//! solves one pose (left hand, left foot and head targets, mirror-follow on), mirrors it, saves
//! the pose as a preset, writes and reloads the document, and applies the preset back. The posed
//! hash must equal the oracle: the same document and inputs through `rig_graph::solve` (the pure
//! wrapper with a fresh scratch), computed here without the lab's code, and the pinned value. The
//! solvers use the `det` math, so the hash is the same on every target.
//!
//! No clock and no network: the budget figures the test reads are counts.

use anim_lab::rig_graph::{
    self, CASE_RIG_CHAINS, CASE_RIG_CONTROLS, CASE_RIG_JOINTS, MIRROR_WORLD_BOUND, ORACLE_POSE_HASH,
    REACH_BOUND,
};
use regia_animation::rig_graph::{ControlInput, RigGraphDocument, RigInputs, pose_hash, solve};

/// The oracle pose: the lab's inputs replayed through the library's pure `solve`.
fn oracle_hash() -> u64 {
    let skeleton = rig_graph::sample_biped().expect("the demo biped builds");
    let doc = RigGraphDocument::from_ron_str(rig_graph::BIPED_RIG_RON).expect("the sample rig parses");
    let compiled = doc.compile(&skeleton).expect("the sample rig compiles");
    let control = |name: &str| compiled.control_index(name).expect("control in the sample rig");
    let inputs = RigInputs {
        controls: rig_graph::case_targets()
            .iter()
            .map(|&(name, at)| ControlInput {
                control: control(name),
                translation: Some(at),
                rotation: None,
            })
            .collect(),
        mirror_follow: true,
    };
    pose_hash(&solve(&compiled, &skeleton.bind_pose_pose(), &inputs))
}

#[test]
fn anim_lab_rig_graph_case() {
    let dir = regia_test_utils::unique_temp_dir("anim-lab-rig-graph");
    let report = rig_graph::run_case(&dir).expect("the Rig Graph case runs");
    eprintln!("{report:?}");

    // One pose, solved, and it is the oracle's pose.
    assert_eq!(
        report.posed_hash,
        oracle_hash(),
        "the lab's pose differs from the pure solve"
    );
    assert_eq!(
        report.posed_hash, ORACLE_POSE_HASH,
        "posed hash {:016x}, pinned {ORACLE_POSE_HASH:016x}",
        report.posed_hash
    );
    assert_ne!(report.posed_hash, report.bind_hash, "the solve moved nothing");

    // Every IK chain with a target reached it, and mirror-follow solved the right side.
    assert!(
        report.worst_residual <= REACH_BOUND,
        "worst chain residual {} m",
        report.worst_residual
    );
    assert!(
        report.mirrored_hand_miss <= REACH_BOUND,
        "the right hand missed the reflected target by {} m",
        report.mirrored_hand_miss
    );
    assert_eq!(report.mirrored_chains, 2, "mirror-follow solves ArmR and LegR");
    assert_eq!(report.ignored, 0);

    // The mirror is an involution bit for bit, and matches the world-space reflection.
    assert!(report.mirror_involution, "mirror(mirror(pose)) != pose");
    assert!(
        report.mirror_world_error <= MIRROR_WORLD_BOUND,
        "mirrored pose is {} off the reflected world pose",
        report.mirror_world_error
    );

    // The document round-trips byte for byte with the preset, and the preset restores the pose.
    assert!(
        report.asset_canonical,
        "the checked-in asset is not in canonical form"
    );
    assert!(
        report.saved_round_trip,
        "the saved document did not re-save byte for byte"
    );
    assert!(
        report.saved_path.ends_with(".riggraph.ron"),
        "{}",
        report.saved_path
    );
    assert_eq!(
        report.preset_hash, report.posed_hash,
        "the preset did not restore the pose"
    );

    // The counted budget figures the progress doc records.
    assert_eq!(report.joints, CASE_RIG_JOINTS);
    assert_eq!(report.controls, CASE_RIG_CONTROLS);
    assert_eq!(report.chains, CASE_RIG_CHAINS);
    assert_eq!(
        report.chain_solves, 5,
        "Spine, ArmL, LegL and the two mirror-follow chains"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn anim_lab_rig_graph_summary_line_names_the_hash() {
    let line = rig_graph::run().expect("the Rig Graph summary runs");
    assert!(line.starts_with("anim_lab: rig graph"), "{line}");
    assert!(line.contains(&format!("{ORACLE_POSE_HASH:016x}")), "{line}");
}

#[test]
fn anim_lab_rig_graph_budget_rig_has_the_spec_shape() {
    use anim_lab::rig_graph::{BUDGET_RIG_CHAINS, BUDGET_RIG_CONTROLS, BUDGET_RIG_JOINTS, BudgetRig};
    let mut rig = BudgetRig::new().expect("the budget rig builds");
    assert_eq!(
        rig.shape(),
        (BUDGET_RIG_JOINTS, BUDGET_RIG_CONTROLS, BUDGET_RIG_CHAINS)
    );
    assert_eq!(
        (BUDGET_RIG_JOINTS, BUDGET_RIG_CONTROLS, BUDGET_RIG_CHAINS),
        (60, 30, 6)
    );
    // Spine, Neck, ArmL, LegL, then mirror-follow's ArmR and LegR.
    assert_eq!(rig.solve_once(), 6);
    assert_eq!(rig.ignored(), 0);
    let first = rig.hash();
    rig.solve_once();
    assert_eq!(rig.hash(), first, "a warm pass from bind is not repeatable");
}
