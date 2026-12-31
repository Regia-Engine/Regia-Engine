// SPDX-License-Identifier: MPL-2.0
//! The solver choice of a BVH retarget: the default bakes what it did, a choice goes over the
//! setup, and a bake reports both solvers.

use std::collections::BTreeMap;

use regia_animation::demo_rig::{DemoGait, DemoRig, RigNaming, demo_humanoid, demo_locomotion};
use regia_animation::retarget_setup::RetargetSetup;
use regia_animation::{RetargetSolver, Skeleton};
use serde_json::json;

use super::{
    BvhImport, BvhRetarget, SetupFile, SolverChoice, bake_with_solver, import_retargeter, retarget_import,
};

const WHOLE_BODY: SolverChoice = SolverChoice {
    solver: Some(RetargetSolver::WholeBody),
    foot_plant: Some(true),
};

fn humanoid(naming: RigNaming, size: f32) -> Skeleton {
    demo_humanoid(&DemoRig {
        naming,
        size,
        ..DemoRig::default()
    })
    .expect("rig")
}

/// A walk on the plain rig, as an import returns it.
fn walk() -> BvhImport {
    let skeleton = humanoid(RigNaming::Plain, 1.0);
    let clip = demo_locomotion(&skeleton, &DemoGait::standard())
        .into_iter()
        .nth(1)
        .expect("walk");
    BvhImport {
        skeleton,
        clip,
        keys_before: 0,
        keys_after: 0,
    }
}

/// `skeleton` as a glTF file with one skin.
fn gltf(skeleton: &Skeleton) -> String {
    let count = skeleton.len();
    let nodes: Vec<_> = (0..count)
        .map(|j| {
            let bind = &skeleton.bind_pose[j];
            let children: Vec<usize> = (0..count).filter(|&c| skeleton.parent_of(c) == Some(j)).collect();
            let mut node = json!({
                "name": skeleton.joint_names[j],
                "translation": bind.translation.to_array(),
                "rotation": bind.rotation.to_array(),
            });
            if !children.is_empty() {
                node["children"] = json!(children);
            }
            node
        })
        .collect();
    json!({
        "asset": { "version": "2.0" },
        "scene": 0,
        "scenes": [{ "nodes": [0] }],
        "nodes": nodes,
        "skins": [{ "joints": (0..count).collect::<Vec<_>>() }],
    })
    .to_string()
}

#[test]
fn the_default_choice_bakes_what_the_import_bakes() {
    let import = walk();
    let target = humanoid(RigNaming::Biped, 0.8);
    let map = BTreeMap::new();
    let plain = retarget_import(&import, &target, &map).expect("bakes");
    let rt =
        import_retargeter(&import.skeleton, &target, &map, None, SolverChoice::default()).expect("pairs");
    assert_eq!((rt.solver(), rt.foot_plant()), (RetargetSolver::Transfer, false));
    assert_eq!(rt.retarget_clip(&import.clip).tracks, plain.tracks);

    let chosen = import_retargeter(&import.skeleton, &target, &map, None, WHOLE_BODY).expect("pairs");
    assert_eq!(
        (chosen.solver(), chosen.foot_plant()),
        (RetargetSolver::WholeBody, true)
    );
    assert_ne!(chosen.retarget_clip(&import.clip).tracks, plain.tracks);
}

#[test]
fn a_choice_goes_over_the_saved_setup() {
    let import = walk();
    let target = humanoid(RigNaming::Biped, 0.8);
    let setup = SetupFile {
        path: "walk.retarget.ron".into(),
        setup: RetargetSetup {
            solver: RetargetSolver::WholeBody,
            foot_plant: true,
            ..Default::default()
        },
        hash: [0; 32],
    };
    let build = |choice| {
        import_retargeter(&import.skeleton, &target, &BTreeMap::new(), Some(&setup), choice).expect("pairs")
    };
    let saved = build(SolverChoice::default());
    assert_eq!(
        (saved.solver(), saved.foot_plant()),
        (RetargetSolver::WholeBody, true)
    );
    let chosen = build(SolverChoice {
        solver: Some(RetargetSolver::Transfer),
        foot_plant: None,
    });
    assert_eq!(
        (chosen.solver(), chosen.foot_plant()),
        (RetargetSolver::Transfer, true)
    );
}

#[test]
fn a_bake_reports_both_solvers() {
    let root = regia_test_utils::unique_temp_dir("bvh_solver_bake");
    std::fs::create_dir_all(root.join("assets")).expect("folder");
    std::fs::write(
        root.join("assets/guard.gltf"),
        gltf(&humanoid(RigNaming::Biped, 0.8)),
    )
    .expect("target");
    let retarget = BvhRetarget {
        target: "assets/guard.gltf".into(),
        skin: 0,
        bone_map: BTreeMap::new(),
        setup: None,
    };
    let import = walk();
    let bake = bake_with_solver(&root, &import, &retarget, WHOLE_BODY).expect("bakes");
    assert_eq!((bake.solver, bake.foot_plant), (RetargetSolver::WholeBody, true));
    assert_eq!(bake.clip.name, import.clip.name);
    assert!(
        bake.comparison.whole_body.planted_frames > 0,
        "{:?}",
        bake.comparison
    );
    assert!(
        bake.comparison.whole_body.hand_reach_error_mean <= bake.comparison.transfer.hand_reach_error_mean,
        "{:?}",
        bake.comparison
    );
    let gone = BvhRetarget {
        target: "assets/none.gltf".into(),
        ..retarget
    };
    let err = bake_with_solver(&root, &import, &gone, WHOLE_BODY).expect_err("no target");
    assert_eq!(err.code(), "bvh_retarget");
    let _ = std::fs::remove_dir_all(&root);
}
