// SPDX-License-Identifier: MPL-2.0
//! The cook consumer of `BvhRetarget.setup`: a saved `.retarget.ron` drives the cooked
//! `retarget/<clip>`, its bytes are a cook input, and a setup that does not fit is refused.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use regia_animation::retarget::{RoleSettings, ScaleRule};
use regia_animation::retarget_setup::{RetargetSetup, RigRoles, RoleSource};
use regia_animation::{AnimationClip, Skeleton};
use regia_core::math::Vec3;

use super::{BvhImport, BvhImportSettings, BvhRetarget, convert_bvh, retarget_import};
use crate::cook::CookReport;
use crate::{CookOptions, cook_project};

/// Two legs under a hip: `LegA` swings 90 degrees about X, `LegB` stays at rest.
const LEGS_BVH: &str = "HIERARCHY\nROOT Hips\n{\n  OFFSET 0 0 0\n  CHANNELS 6 Xposition Yposition Zposition Zrotation Xrotation Yrotation\n  JOINT LegA\n  {\n    OFFSET -0.1 -0.1 0\n    CHANNELS 3 Zrotation Xrotation Yrotation\n    End Site\n    {\n      OFFSET 0 -0.4 0\n    }\n  }\n  JOINT LegB\n  {\n    OFFSET 0.1 -0.1 0\n    CHANNELS 3 Zrotation Xrotation Yrotation\n    End Site\n    {\n      OFFSET 0 -0.4 0\n    }\n  }\n}\nMOTION\nFrames: 3\nFrame Time: 0.1\n0 1 0 0 0 0 0 0 0 0 0 0\n0 1 0 0 0 0 0 45 0 0 0 0\n0 1 0 0 0 0 0 90 0 0 0 0\n";

const SETUP: &str = "assets/retarget/legs.retarget.ron";
const TARGET: &str = "assets/rigs/target.gltf";

/// A glTF whose one skin is `Pelvis` with the children `left` and `right`.
fn target_gltf(left: &str, right: &str) -> String {
    format!(
        r#"{{"asset":{{"version":"2.0"}},"scene":0,"scenes":[{{"nodes":[0]}}],
        "nodes":[{{"name":"Pelvis","translation":[0,2,0],"children":[1,2]}},
                 {{"name":"{left}","translation":[0.1,-0.1,0]}},
                 {{"name":"{right}","translation":[-0.1,-0.1,0]}}],
        "skins":[{{"joints":[0,1,2]}}]}}"#
    )
}

fn explicit(pairs: &[(&str, &str)]) -> RigRoles {
    RigRoles {
        roles: RoleSource::Explicit(
            pairs
                .iter()
                .map(|(role, joint)| ((*role).to_string(), (*joint).to_string()))
                .collect(),
        ),
        overrides: BTreeMap::new(),
    }
}

/// `LegA` drives `Right` with a rest offset, `LegB` is skipped, and translations use a fixed scale:
/// nothing a bone map can say.
fn nonidentity_setup(offset_x_deg: f32) -> RetargetSetup {
    RetargetSetup {
        name: "legs".into(),
        source: explicit(&[("pelvis", "Hips"), ("leg_a", "LegA"), ("leg_b", "LegB")]),
        target: explicit(&[("pelvis", "Pelvis"), ("leg_a", "Right"), ("leg_b", "Left")]),
        roles: BTreeMap::from([
            (
                "leg_a".to_string(),
                RoleSettings {
                    rest_offset_deg: Vec3::new(offset_x_deg, 0.0, 15.0),
                    ..Default::default()
                },
            ),
            (
                "leg_b".to_string(),
                RoleSettings {
                    skip: true,
                    ..Default::default()
                },
            ),
        ]),
        translation_scale: ScaleRule::Fixed(3.0),
        ..Default::default()
    }
}

struct Project {
    root: PathBuf,
}

impl Drop for Project {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

impl Project {
    /// A project with the BVH, its target and `setup`, whose `.meta` names `retarget`.
    fn new(tag: &str, setup: Option<&RetargetSetup>, retarget: BvhRetarget) -> Self {
        let project = Self {
            root: regia_test_utils::unique_temp_dir(tag),
        };
        project.write("assets/legs.bvh", LEGS_BVH);
        project.write(TARGET, &target_gltf("Left", "Right"));
        if let Some(setup) = setup {
            project.write(SETUP, &setup.to_ron_string().expect("setup text"));
        }
        project.settings(retarget);
        project
    }

    fn write(&self, rel: &str, text: &str) {
        let path = self.root.join(rel);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("folder");
        std::fs::write(path, text).expect("write");
    }

    fn bvh(&self) -> PathBuf {
        self.root.join("assets/legs.bvh")
    }

    /// Puts `retarget` in the BVH's `.meta`, keeping its id.
    fn settings(&self, retarget: BvhRetarget) {
        let path = regia_asset::meta_path_for(&self.bvh());
        let mut meta = match std::fs::read(&path) {
            Ok(bytes) => regia_asset::MetaSidecar::from_ron(&bytes).expect("meta"),
            Err(_) => regia_asset::MetaSidecar::new("bvh", regia_asset::AssetId::new_random()),
        };
        meta.settings = Some(ron::to_string(&import_settings(Some(retarget))).expect("settings"));
        std::fs::write(&path, meta.to_ron_string().expect("meta text")).expect("meta");
    }

    fn cook(&self) -> CookReport {
        cook_project(CookOptions::for_host(self.root.clone())).expect("cook runs")
    }

    fn cook_ok(&self) -> CookReport {
        let report = self.cook();
        assert_eq!(self.bvh_errors(&report), Vec::<String>::new());
        report
    }

    fn bvh_errors(&self, report: &CookReport) -> Vec<String> {
        report
            .errors
            .iter()
            .filter(|(path, _)| path == "assets/legs.bvh")
            .map(|(_, error)| error.clone())
            .collect()
    }

    fn cooked_path(&self) -> PathBuf {
        let bytes = std::fs::read(regia_asset::meta_path_for(&self.bvh())).expect("meta");
        let meta = regia_asset::MetaSidecar::from_ron(&bytes).expect("meta");
        let id = crate::subasset_remap::sub_id(meta.id, "retarget/legs");
        regia_asset::cooked_cache_dir(&self.root, crate::host_platform())
            .join(regia_asset::cooked_file_name(id))
    }

    fn cooked(&self) -> AnimationClip {
        let bytes = std::fs::read(self.cooked_path()).expect("the cook wrote retarget/legs");
        regia_animation::cooked::load_cooked_clip(&bytes)
            .expect("cooked clip")
            .1
    }

    /// Cooks twice and expects a refusal both times that names `needles`.
    fn refused(&self, needles: &[&str]) {
        for run in ["first", "second"] {
            let report = self.cook();
            let errors = self.bvh_errors(&report);
            assert_eq!(errors.len(), 1, "{run} cook must refuse: {:?}", report.errors);
            for needle in needles {
                assert!(errors[0].contains(needle), "{run}: {needle:?} in {:?}", errors[0]);
            }
        }
    }
}

/// Lossless clips, so a cooked clip compares bit for bit.
fn import_settings(retarget: Option<BvhRetarget>) -> BvhImportSettings {
    BvhImportSettings {
        lossless_clips: true,
        retarget,
        ..Default::default()
    }
}

fn names(setup: Option<&str>) -> BvhRetarget {
    BvhRetarget {
        target: TARGET.into(),
        setup: setup.map(str::to_string),
        ..Default::default()
    }
}

fn crossed_map() -> BTreeMap<String, String> {
    [("Hips", "Pelvis"), ("LegA", "Right"), ("LegB", "Left")]
        .into_iter()
        .map(|(s, t)| (s.to_string(), t.to_string()))
        .collect()
}

fn rigs() -> (BvhImport, Skeleton) {
    let import = convert_bvh(LEGS_BVH.as_bytes(), "legs", &import_settings(None)).expect("bvh");
    let target = crate::gltf_anim::import_gltf_animation(
        target_gltf("Left", "Right").as_bytes(),
        &crate::gltf_anim::GltfAnimSettings::default(),
    )
    .expect("target")
    .skins
    .remove(0)
    .skeleton;
    (import, target)
}

/// What the runtime retargeter bakes with `setup`.
fn runtime_bake(setup: &RetargetSetup) -> AnimationClip {
    let (import, target) = rigs();
    let mut clip = setup
        .build(&import.skeleton, &target)
        .expect("the setup fits")
        .retarget_clip(&import.clip);
    clip.name = import.clip.name;
    clip
}

#[test]
fn kib_bvh_retarget_cook_bakes_a_nonidentity_setup_like_the_runtime() {
    let setup = nonidentity_setup(30.0);
    let project = Project::new("bvh-setup-bake", Some(&setup), names(Some(SETUP)));
    project.cook_ok();
    let want = runtime_bake(&setup);
    let (import, target) = rigs();
    let by_map = retarget_import(&import, &target, &crossed_map()).expect("bone map");
    assert_ne!(want, by_map, "the control: a bone map cannot give this clip");
    assert_eq!(project.cooked(), want);
}

#[test]
fn kib_bvh_retarget_cook_accepts_a_bone_map_that_pairs_the_setups_joints() {
    let setup = nonidentity_setup(30.0);
    let retarget = BvhRetarget {
        bone_map: crossed_map(),
        ..names(Some(SETUP))
    };
    let project = Project::new("bvh-setup-map", Some(&setup), retarget);
    project.cook_ok();
    assert_eq!(project.cooked(), runtime_bake(&setup), "the setup decides");
}

#[test]
fn kib_bvh_retarget_cook_refuses_a_bone_map_that_pairs_other_joints() {
    let setup = nonidentity_setup(30.0);
    let mut bone_map = crossed_map();
    bone_map.insert("LegA".into(), "Left".into());
    bone_map.insert("LegB".into(), "Right".into());
    let retarget = BvhRetarget {
        bone_map,
        ..names(Some(SETUP))
    };
    let project = Project::new("bvh-setup-other-map", Some(&setup), retarget);
    project.refused(&[SETUP, "bone_map", "LegA"]);
}

#[test]
fn kib_bvh_retarget_cook_rebakes_after_a_setup_edit_and_only_then() {
    let project = Project::new(
        "bvh-setup-edit",
        Some(&nonidentity_setup(30.0)),
        names(Some(SETUP)),
    );
    project.cook_ok();
    let first = project.cooked();

    // Every cook opens the database, ledger and manifest from disk, as after a restart.
    let again = project.cook_ok();
    assert_eq!(again.cooked, 0, "nothing changed: {again:?}");
    assert_eq!(project.cooked(), first, "a reimport keeps the setup's bake");

    let edited = nonidentity_setup(-40.0);
    project.write(SETUP, &edited.to_ron_string().expect("setup text"));
    let rebake = project.cook_ok();
    assert_eq!(rebake.cooked, 1, "only the BVH re-cooks: {rebake:?}");
    assert_eq!(project.cooked(), runtime_bake(&edited));
    assert_ne!(project.cooked(), first);
}

#[test]
fn kib_bvh_retarget_cook_refuses_a_target_the_setup_does_not_fit() {
    let setup = nonidentity_setup(30.0);
    let project = Project::new("bvh-setup-target", Some(&setup), names(Some(SETUP)));
    project.cook_ok();
    let good = std::fs::read(project.cooked_path()).expect("first bake");

    project.write(TARGET, &target_gltf("LeftFoot", "RightFoot"));
    // `leg_a`, the first role the target cannot fill, is on `Right`.
    project.refused(&["retarget", SETUP, "leg_a", "Right"]);
    assert_eq!(
        std::fs::read(project.cooked_path()).expect("still there"),
        good,
        "a refused cook leaves the last good clip"
    );

    project.write(TARGET, &target_gltf("Left", "Right"));
    project.cook_ok();
    assert_eq!(
        project.cooked(),
        runtime_bake(&setup),
        "the matching target cooks again"
    );
}

#[test]
fn kib_bvh_retarget_cook_refuses_a_setup_for_another_source() {
    let mut setup = nonidentity_setup(30.0);
    setup.source = explicit(&[("pelvis", "Hips"), ("leg_a", "Thigh"), ("leg_b", "LegB")]);
    let project = Project::new("bvh-setup-source", Some(&setup), names(Some(SETUP)));
    project.refused(&["retarget", SETUP, "Thigh"]);
}

#[test]
fn kib_bvh_retarget_cook_refuses_a_missing_setup_file() {
    let project = Project::new("bvh-setup-missing", None, names(Some(SETUP)));
    project.refused(&["retarget", SETUP]);
}

#[test]
fn kib_bvh_retarget_cook_refuses_a_malformed_setup_file() {
    let project = Project::new("bvh-setup-bad", None, names(Some(SETUP)));
    for text in [
        "(format_version: 2, source: (",
        "(format_version: 99)",
        "(format_version: 2, translation_scale: Fixed(-1.0))",
    ] {
        project.write(SETUP, text);
        project.refused(&["retarget", SETUP]);
    }
}

#[test]
fn kib_bvh_retarget_cook_refuses_a_setup_outside_the_project() {
    let project = Project::new("bvh-setup-escape", None, names(None));
    let outside = regia_test_utils::unique_temp_dir("bvh-setup-outside");
    let file = outside.join("legs.retarget.ron");
    let text = nonidentity_setup(30.0).to_ron_string().expect("setup text");
    std::fs::write(&file, text).expect("outside setup");
    let folder = outside.file_name().and_then(|n| n.to_str()).expect("folder");
    let relative = format!("../{folder}/legs.retarget.ron");
    assert!(
        project.root.join(&relative).is_file(),
        "the control: the path resolves"
    );
    for path in [relative.as_str(), file.to_str().expect("utf-8")] {
        project.settings(names(Some(path)));
        project.refused(&["retarget", "legs.retarget.ron"]);
    }
    let _ = std::fs::remove_dir_all(&outside);
}

/// A map without a setup keeps its output, and an unrelated setup file is not an input to it.
#[test]
fn kib_bvh_retarget_cook_without_a_setup_keeps_the_bone_map() {
    let retarget = BvhRetarget {
        bone_map: crossed_map(),
        ..names(None)
    };
    let project = Project::new("bvh-setup-none", Some(&nonidentity_setup(30.0)), retarget);
    project.cook_ok();
    let (import, target) = rigs();
    let want = retarget_import(&import, &target, &crossed_map()).expect("bone map");
    assert_eq!(project.cooked(), want);
    project.write(SETUP, "(format_version: 2)");
    assert_eq!(project.cook_ok().cooked, 0);
}

#[test]
fn kib_bvh_retarget_cook_live_change_recooks_the_bvh_that_names_it() {
    let project = Project::new(
        "bvh-setup-live",
        Some(&nonidentity_setup(30.0)),
        names(Some(SETUP)),
    );
    project.write("assets/other.bvh", LEGS_BVH);
    project.write("assets/retarget/unused.retarget.ron", "(format_version: 2)");
    let assets = project.root.join("assets");
    let affected =
        |rel: &str| crate::live::affected_sources(&assets, crate::host_platform(), &[project.root.join(rel)]);
    let bvh_only = |set: BTreeSet<PathBuf>| -> Vec<PathBuf> {
        set.into_iter()
            .filter(|p: &PathBuf| p.extension() == Some("bvh".as_ref()))
            .collect()
    };
    assert_eq!(bvh_only(affected(SETUP)), vec![project.bvh()], "setup");
    assert_eq!(bvh_only(affected(TARGET)), vec![project.bvh()], "target");
    assert!(
        affected(TARGET).contains(Path::new(&project.root.join(TARGET))),
        "itself"
    );
    assert!(affected("assets/retarget/unused.retarget.ron").is_empty());
}
