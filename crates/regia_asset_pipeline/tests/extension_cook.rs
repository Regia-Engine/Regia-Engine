// SPDX-License-Identifier: MPL-2.0
//! Spec 57 § 4.4 and § 8 test 8: a cook takes the referenced closure of extension content and
//! nothing else, the project shadows an extension's file, and extension directories stay untouched.

use std::path::{Path, PathBuf};

use regia_asset::{AssetManifest, MaterialAssetRon, cooked_cache_dir};
use regia_asset_pipeline::extension_cook::{
    ExtensionCookOptions, ExtensionCookReport, ExtensionRoot, cook_extension_content,
};
use regia_asset_pipeline::{CookOptions, cook_project, host_platform};

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().expect("parent")).expect("dir");
    std::fs::write(path, text).expect("write");
}

fn material(name: &str) -> String {
    let mut mat = MaterialAssetRon::default_standard();
    mat.name = Some(name.to_owned());
    mat.to_ron_string().expect("material ron")
}

struct Project(PathBuf);

impl Drop for Project {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

impl Project {
    /// `dialogue` provides a referenced graph (one file naming the next) and an unreferenced file.
    fn new(tag: &str) -> Self {
        let root = regia_test_utils::unique_temp_dir(tag);
        let ext = root.join("extensions/dialogue/content");
        write(
            &ext.join("talk/one.ron"),
            "(next: \"ext://dialogue/talk/two.dlg\")",
        );
        write(&ext.join("talk/two.dlg"), "HELLO");
        write(&ext.join("unused.dlg"), "NOBODY NAMES ME");
        write(&ext.join("rock.material.ron"), &material("rock"));
        write(
            &ext.join("shadowed.material.ron"),
            &material("from the extension"),
        );
        write(
            &root.join("assets/shadowed.material.ron"),
            &material("from the project"),
        );
        write(
            &root.join("src/game.rs"),
            "const A: &str = \"ext://dialogue/talk/one.ron\";\n\
             const B: &str = \"ext://dialogue/rock.material.ron\";\n\
             const C: &str = \"ext://dialogue/shadowed.material.ron\";\n\
             const D: &str = \"ext://ghost/none.png\";\n",
        );
        Self(root)
    }

    fn options(&self) -> ExtensionCookOptions {
        ExtensionCookOptions {
            project_root: self.0.clone(),
            platform: host_platform().to_owned(),
            incremental: true,
            roots: vec![ExtensionRoot {
                id: "dialogue".into(),
                root: self.0.join("extensions/dialogue/content"),
            }],
            record: Some(("ext://regia/extensions.ron".into(), "(format_version: 1)".into())),
        }
    }

    fn cook(&self) -> ExtensionCookReport {
        let report = cook_project(CookOptions::for_host(self.0.clone())).expect("cook");
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        cook_extension_content(&self.options()).expect("extension cook")
    }

    fn manifest(&self) -> AssetManifest {
        AssetManifest::read_from_cache(&cooked_cache_dir(&self.0, host_platform()))
            .expect("read")
            .expect("manifest")
    }

    fn cooked_paths(&self) -> Vec<String> {
        let mut paths: Vec<String> = self
            .manifest()
            .entries
            .into_iter()
            .map(|e| e.path)
            .filter(|p| p.starts_with("ext://"))
            .collect();
        paths.sort();
        paths
    }
}

#[test]
fn only_the_referenced_closure_is_cooked() {
    let p = Project::new("ext-cook-closure");
    let report = p.cook();
    assert_eq!(
        p.cooked_paths(),
        [
            "ext://dialogue/rock.material.ron",
            "ext://dialogue/shadowed.material.ron",
            "ext://dialogue/talk/one.ron",
            "ext://dialogue/talk/two.dlg",
            "ext://regia/extensions.ron",
        ],
        "`two.dlg` comes in through `one.ron`; `unused.dlg` stays out"
    );
    assert_eq!(report.missing, ["ext://ghost/none.png"]);
    assert!(report.errors.is_empty(), "{:?}", report.errors);
}

#[test]
fn the_project_shadows_an_extension_file() {
    let p = Project::new("ext-cook-shadow");
    let report = p.cook();
    assert_eq!(report.shadowed, ["ext://dialogue/shadowed.material.ron"]);
    let manifest = p.manifest();
    assert_eq!(
        manifest.id_for_path("ext://dialogue/shadowed.material.ron"),
        manifest.id_for_path("assets/shadowed.material.ron"),
    );
    assert!(manifest.id_for_path("assets/shadowed.material.ron").is_some());
}

#[test]
fn the_extension_directory_is_left_as_it_was() {
    let p = Project::new("ext-cook-readonly");
    let before = list(&p.0.join("extensions"));
    p.cook();
    assert_eq!(
        list(&p.0.join("extensions")),
        before,
        "no `.meta` written beside the sources"
    );
}

#[test]
fn a_dropped_reference_leaves_the_cook_and_ids_stay_put() {
    let p = Project::new("ext-cook-stale");
    p.cook();
    let id = p.manifest().id_for_path("ext://dialogue/rock.material.ron");
    assert!(id.is_some());
    p.cook();
    assert_eq!(
        p.manifest().id_for_path("ext://dialogue/rock.material.ron"),
        id,
        "a second cook keeps the id"
    );
    write(
        &p.0.join("src/game.rs"),
        "const A: &str = \"ext://dialogue/talk/one.ron\";\n",
    );
    p.cook();
    assert_eq!(
        p.cooked_paths(),
        [
            "ext://dialogue/talk/one.ron",
            "ext://dialogue/talk/two.dlg",
            "ext://regia/extensions.ron",
        ]
    );
}

/// A referenced file that cooked before but fails now keeps its previous
/// manifest row, id and cooked file; the failure is still reported.
#[test]
fn a_failed_recook_keeps_the_previous_row_and_cooked_file() {
    let p = Project::new("ext-cook-fail-keeps");
    p.cook();
    let id = p
        .manifest()
        .id_for_path("ext://dialogue/rock.material.ron")
        .expect("row after the first cook");
    let cache = cooked_cache_dir(&p.0, host_platform());
    let before: Vec<PathBuf> = list(&cache);

    // The importer rejects the replacement bytes.
    write(
        &p.0.join("extensions/dialogue/content/rock.material.ron"),
        "this is not a material",
    );
    let report = cook_extension_content(&p.options()).expect("extension cook");
    assert!(
        report
            .errors
            .iter()
            .any(|(path, _)| path == "ext://dialogue/rock.material.ron"),
        "the failure is reported: {:?}",
        report.errors
    );
    assert_eq!(
        p.manifest().id_for_path("ext://dialogue/rock.material.ron"),
        Some(id),
        "the previous manifest row and id stay"
    );
    let after: Vec<PathBuf> = list(&cache);
    for file in &before {
        assert!(after.contains(file), "cooked file {} was swept", file.display());
    }
}

#[test]
fn a_disabled_extension_takes_its_content_out() {
    let p = Project::new("ext-cook-disabled");
    p.cook();
    let mut options = p.options();
    options.roots.clear();
    options.record = None;
    let report = cook_extension_content(&options).expect("cook");
    assert!(p.cooked_paths().is_empty(), "{:?}", p.cooked_paths());
    assert_eq!(report.missing.len(), 4, "{:?}", report.missing);
}

#[test]
fn a_project_with_no_extensions_is_not_touched() {
    let root = regia_test_utils::unique_temp_dir("ext-cook-none");
    let options = ExtensionCookOptions {
        project_root: root.clone(),
        platform: host_platform().to_owned(),
        incremental: true,
        roots: Vec::new(),
        record: None,
    };
    assert_eq!(
        cook_extension_content(&options).expect("cook"),
        ExtensionCookReport::default()
    );
    let _ = std::fs::remove_dir_all(&root);
}

fn list(dir: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = walkdir::WalkDir::new(dir)
        .into_iter()
        .filter_map(Result::ok)
        .map(|e| e.into_path())
        .collect();
    out.sort();
    out
}

/// A mesh deleted from an extension's model leaves the manifest and the cache, as one of the
/// project does.
#[test]
fn a_mesh_deleted_from_an_extension_model_leaves_the_cook() {
    let p = Project::new("ext-cook-sub-assets");
    let ext = p.0.join("extensions/dialogue/content");
    let bin: Vec<u8> = [0.0f32, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0]
        .iter()
        .flat_map(|v| v.to_le_bytes())
        .collect();
    std::fs::write(ext.join("tri.bin"), &bin).expect("bin");
    let model = |second: &str, node: &str, scene: &str| {
        format!(
            r#"{{"asset":{{"version":"2.0"}},"scene":0,"scenes":[{{"nodes":[0{scene}]}}],
               "nodes":[{{"name":"Body","mesh":0}}{node}],
               "meshes":[{{"name":"Body","primitives":[{{"attributes":{{"POSITION":0}}}}]}}{second}],
               "buffers":[{{"uri":"tri.bin","byteLength":36}}],"bufferViews":[{{"buffer":0,"byteLength":36}}],
               "accessors":[{{"bufferView":0,"componentType":5126,"count":3,"type":"VEC3","min":[0,0,0],"max":[1,1,0]}}]}}"#
        )
    };
    write(
        &ext.join("m.gltf"),
        &model(
            r#",{"name":"Wheel","primitives":[{"attributes":{"POSITION":0}}]}"#,
            r#",{"name":"Wheel","mesh":1}"#,
            ",1",
        ),
    );
    write(
        &p.0.join("src/model.rs"),
        "const M: &str = \"ext://dialogue/m.gltf\";\n",
    );
    let report = p.cook();
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    let wheel = || -> Vec<PathBuf> {
        p.manifest()
            .entries
            .iter()
            .filter(|e| e.path.starts_with("ext://dialogue/m.gltf#") && e.path.contains("Wheel"))
            .map(|e| cooked_cache_dir(&p.0, host_platform()).join(regia_asset::cooked_file_name(e.id)))
            .collect()
    };
    let old = wheel();
    assert!(
        !old.is_empty() && old.iter().all(|file| file.is_file()),
        "{old:?}"
    );
    write(&ext.join("m.gltf"), &model("", "", ""));
    let report = cook_extension_content(&p.options()).expect("extension cook");
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert_eq!(wheel(), Vec::<PathBuf>::new(), "the deleted mesh stays listed");
    assert!(
        old.iter().all(|file| !file.exists()),
        "the deleted mesh's file stays"
    );
}

/// A bad cook table in `Regia.toml` stops the extension cook of a source as it stops the project's.
#[test]
fn an_extension_cook_refuses_a_bad_cook_table() {
    let p = Project::new("ext-cook-bad-table");
    p.cook();
    write(&p.0.join("Regia.toml"), "[cook]\ntexture_quality = \"nope\"\n");
    write(
        &p.0.join("extensions/dialogue/content/rock.material.ron"),
        &material("changed"),
    );
    let report = cook_extension_content(&p.options()).expect("extension cook");
    assert!(
        report
            .errors
            .iter()
            .any(|(path, e)| path == "ext://dialogue/rock.material.ron" && e.contains("Regia.toml")),
        "{:?}",
        report.errors
    );
}

/// The extension cook lists extension content only, so it never writes a manifest over a damaged or
/// missing one while the cache holds a cooked project.
#[test]
fn an_extension_cook_never_replaces_a_lost_manifest() {
    for damaged in [true, false] {
        let p = Project::new("ext-cook-lost-manifest");
        p.cook();
        let manifest = cooked_cache_dir(&p.0, host_platform()).join("asset_manifest.bin");
        if damaged {
            std::fs::write(&manifest, [0xff; 7]).expect("damage");
        } else {
            std::fs::remove_file(&manifest).expect("remove");
        }
        let before = std::fs::read(&manifest).ok();
        let error = cook_extension_content(&p.options())
            .expect_err("cooked over a lost manifest")
            .to_string();
        assert!(error.contains("regia cook"), "{error}");
        assert_eq!(std::fs::read(&manifest).ok(), before, "the manifest was replaced");
        assert!(p.cook().errors.is_empty());
        assert!(p.manifest().id_for_path("assets/shadowed.material.ron").is_some());
    }
}
