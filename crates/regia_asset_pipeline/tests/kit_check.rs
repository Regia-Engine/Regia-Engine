// SPDX-License-Identifier: MPL-2.0
//! The kit check: a drop folder goes through the normal import pipeline in a scratch project and
//! comes back as one report row per file, with the project and the folder left untouched.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use image::ImageEncoder;
use regia_asset_pipeline::kit_check::{
    KitAssetRow, KitCheckError, KitCheckOptions, KitReport, KitResult, check_kit,
};
use regia_test_utils::TempDir;

/// An opaque RGBA PNG with `edge` pixels per side.
fn png(edge: u32) -> Vec<u8> {
    let mut pixels = Vec::new();
    for y in 0..edge {
        for x in 0..edge {
            pixels.extend_from_slice(&[(x * 8) as u8, (y * 8) as u8, 90, 255]);
        }
    }
    let mut out = Vec::new();
    image::codecs::png::PngEncoder::new(&mut out)
        .write_image(&pixels, edge, edge, image::ExtendedColorType::Rgba8)
        .expect("png encode");
    out
}

fn glb(json: &str, bin: &[u8]) -> Vec<u8> {
    let mut json = json.as_bytes().to_vec();
    json.resize(json.len().next_multiple_of(4), b' ');
    let mut bin = bin.to_vec();
    bin.resize(bin.len().next_multiple_of(4), 0);
    let mut out = b"glTF".to_vec();
    out.extend_from_slice(&2u32.to_le_bytes());
    out.extend_from_slice(&((28 + json.len() + bin.len()) as u32).to_le_bytes());
    out.extend_from_slice(&(json.len() as u32).to_le_bytes());
    out.extend_from_slice(b"JSON");
    out.extend_from_slice(&json);
    out.extend_from_slice(&(bin.len() as u32).to_le_bytes());
    out.extend_from_slice(b"BIN\0");
    out.extend_from_slice(&bin);
    out
}

/// A mesh of `triangles` separate triangles.
fn triangles_glb(triangles: u32) -> Vec<u8> {
    let count = triangles * 3;
    let mut bin = Vec::new();
    for t in 0..triangles {
        let x = t as f32;
        for corner in [[x, 0.0, 0.0], [x, 1.0, 0.0], [x + 0.5, 0.0, 1.0]] {
            for v in corner {
                bin.extend_from_slice(&f32::to_le_bytes(v));
            }
        }
    }
    let indices_at = bin.len();
    for i in 0..count {
        bin.extend_from_slice(&i.to_le_bytes());
    }
    let max_x = (triangles - 1) as f32 + 0.5;
    let json = format!(
        r#"{{"asset":{{"version":"2.0"}},"scene":0,"scenes":[{{"nodes":[0]}}],"nodes":[{{"mesh":0,"name":"body"}}],"meshes":[{{"primitives":[{{"attributes":{{"POSITION":0}},"indices":1,"mode":4}}]}}],"accessors":[{{"bufferView":0,"componentType":5126,"count":{count},"type":"VEC3","min":[0.0,0.0,0.0],"max":[{max_x:.1},1.0,1.0]}},{{"bufferView":1,"componentType":5125,"count":{count},"type":"SCALAR"}}],"bufferViews":[{{"buffer":0,"byteOffset":0,"byteLength":{indices_at}}},{{"buffer":0,"byteOffset":{indices_at},"byteLength":{}}}],"buffers":[{{"byteLength":{}}}]}}"#,
        count * 4,
        bin.len(),
    );
    glb(&json, &bin)
}

/// One triangle whose positions are in `tri.bin`.
const TRI_GLTF: &[u8] = br#"{"asset":{"version":"2.0"},"scene":0,"scenes":[{"nodes":[0]}],"nodes":[{"mesh":0}],"meshes":[{"primitives":[{"attributes":{"POSITION":0}}]}],"accessors":[{"bufferView":0,"componentType":5126,"count":3,"type":"VEC3","min":[0,0,0],"max":[0.5,1,1]}],"bufferViews":[{"buffer":0,"byteLength":36}],"buffers":[{"uri":"tri.bin","byteLength":36}]}"#;

/// The bytes of `tri.bin`.
fn tri_bin() -> Vec<u8> {
    [0.0f32, 0.0, 0.0, 0.0, 1.0, 0.0, 0.5, 0.0, 1.0]
        .iter()
        .flat_map(|v| v.to_le_bytes())
        .collect()
}

/// One triangle skinned to a chain of three joints.
fn three_joint_glb() -> Vec<u8> {
    let mut bin = Vec::new();
    for v in [0.0f32, 0.0, 0.0, 0.0, 1.0, 0.0, 0.5, 0.0, 1.0] {
        bin.extend_from_slice(&v.to_le_bytes());
    }
    for joint in 0..3u8 {
        bin.extend_from_slice(&[joint, 0, 0, 0]);
    }
    for _ in 0..3 {
        for v in [1.0f32, 0.0, 0.0, 0.0] {
            bin.extend_from_slice(&v.to_le_bytes());
        }
    }
    for i in 0..3u32 {
        bin.extend_from_slice(&i.to_le_bytes());
    }
    let json = format!(
        r#"{{"asset":{{"version":"2.0"}},"scene":0,"scenes":[{{"nodes":[0,1]}}],"nodes":[{{"mesh":0,"skin":0,"name":"body"}},{{"name":"root","children":[2]}},{{"name":"spine","children":[3]}},{{"name":"head"}}],"skins":[{{"joints":[1,2,3],"skeleton":1}}],"meshes":[{{"primitives":[{{"attributes":{{"POSITION":0,"JOINTS_0":1,"WEIGHTS_0":2}},"indices":3,"mode":4}}]}}],"accessors":[{{"bufferView":0,"componentType":5126,"count":3,"type":"VEC3","min":[0.0,0.0,0.0],"max":[0.5,1.0,1.0]}},{{"bufferView":1,"componentType":5121,"count":3,"type":"VEC4"}},{{"bufferView":2,"componentType":5126,"count":3,"type":"VEC4"}},{{"bufferView":3,"componentType":5125,"count":3,"type":"SCALAR"}}],"bufferViews":[{{"buffer":0,"byteOffset":0,"byteLength":36}},{{"buffer":0,"byteOffset":36,"byteLength":12}},{{"buffer":0,"byteOffset":48,"byteLength":48}},{{"buffer":0,"byteOffset":96,"byteLength":12}}],"buffers":[{{"byteLength":{}}}]}}"#,
        bin.len(),
    );
    glb(&json, &bin)
}

fn put(path: &Path, bytes: &[u8]) {
    std::fs::create_dir_all(path.parent().expect("parent")).expect("folder");
    std::fs::write(path, bytes).expect("write");
}

/// A project whose budgets are 2 triangles, 32 pixels and 2 bones.
fn project(dir: &Path) -> PathBuf {
    let root = dir.join("project");
    put(&root.join("Regia.toml"), b"[project]\nname = \"kit\"\n");
    put(&root.join("assets/own.png"), &png(4));
    put(
        &root.join("config/validation.ron"),
        b"(format_version: 1, limits: (mesh_triangle_budget: 2, max_texture_dimension: 32, mesh_bone_budget: 2))",
    );
    root
}

/// Every file under `root` with its bytes.
fn snapshot(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut out = BTreeMap::new();
    let mut open = vec![root.to_path_buf()];
    while let Some(dir) = open.pop() {
        for entry in std::fs::read_dir(&dir).expect("read dir") {
            let path = entry.expect("entry").path();
            if path.is_dir() {
                open.push(path.clone());
                out.insert(path, Vec::new());
            } else {
                let bytes = std::fs::read(&path).expect("read");
                out.insert(path, bytes);
            }
        }
    }
    out
}

fn check(project: &Path, folder: &Path) -> Result<KitReport, KitCheckError> {
    check_kit(&KitCheckOptions::new(project, folder), &AtomicBool::new(false))
}

fn row<'a>(report: &'a KitReport, path: &str) -> &'a KitAssetRow {
    report
        .assets
        .iter()
        .find(|r| r.path == path)
        .unwrap_or_else(|| panic!("no row {path}: {report:#?}"))
}

#[test]
fn good_broken_and_over_budget_files_give_three_rows() {
    let dir = TempDir::new("kit-check-three");
    let project = project(&dir);
    let kit = dir.join("kit");
    put(&kit.join("good.png"), &png(16));
    put(&kit.join("broken.glb"), b"glTF this is not a model");
    put(&kit.join("props/heavy.glb"), &triangles_glb(3));
    let (project_before, kit_before) = (snapshot(&project), snapshot(&kit));

    let report = check(&project, &kit).expect("report");

    assert_eq!(report.assets.len(), 3, "{report:#?}");
    let good = row(&report, "good.png");
    assert_eq!(
        (good.kind, good.result),
        ("texture", Some(KitResult::Ok)),
        "{good:?}"
    );
    assert_eq!(good.texture_size, Some([16, 16]));
    assert!(good.cooked_bytes > 0 && good.limits.is_empty() && good.errors.is_empty());

    let broken = row(&report, "broken.glb");
    assert_eq!((broken.kind, broken.result), ("mesh", Some(KitResult::Error)));
    assert_eq!((broken.errors.len(), broken.cooked_bytes), (1, 0), "{broken:?}");

    let heavy = row(&report, "props/heavy.glb");
    assert_eq!(
        (heavy.kind, heavy.result),
        ("mesh", Some(KitResult::Warning)),
        "{heavy:?}"
    );
    assert_eq!(heavy.triangles, Some(3));
    assert_eq!(heavy.limits.len(), 1);
    assert_eq!(
        (heavy.limits[0].limit, heavy.limits[0].value, heavy.limits[0].max),
        ("triangles", 3, 2)
    );

    assert!(!report.ok, "a broken file fails the kit");
    let totals = &report.totals;
    assert_eq!(
        (totals.files, totals.ok, totals.warnings, totals.errors),
        (3, 1, 1, 1)
    );
    assert_eq!(totals.cooked_bytes, good.cooked_bytes + heavy.cooked_bytes);

    assert_eq!(snapshot(&project), project_before, "the project is untouched");
    assert_eq!(snapshot(&kit), kit_before, "the drop folder is untouched");
    assert!(!report.scratch.exists(), "the scratch project is removed");
}

#[test]
fn texture_and_bone_budgets_are_reported() {
    let dir = TempDir::new("kit-check-budgets");
    let project = project(&dir);
    let kit = dir.join("kit");
    put(&kit.join("big.png"), &png(64));
    put(&kit.join("rig.glb"), &three_joint_glb());

    let report = check(&project, &kit).expect("report");
    let big = row(&report, "big.png");
    assert_eq!(big.result, Some(KitResult::Warning), "{big:?}");
    assert_eq!(
        (big.limits[0].limit, big.limits[0].value, big.limits[0].max),
        ("texture_size", 64, 32)
    );
    let rig = row(&report, "rig.glb");
    assert_eq!(rig.bones, Some(3), "{rig:?}");
    assert_eq!(
        (rig.limits[0].limit, rig.limits[0].value, rig.limits[0].max),
        ("bones", 3, 2)
    );
    assert!(report.ok && !report.clean, "over budget warns, it does not fail");
}

#[test]
fn files_without_output_of_their_own_say_why() {
    let dir = TempDir::new("kit-check-sidecars");
    let project = project(&dir);
    let kit = dir.join("kit");
    put(&kit.join("tri.bin"), &tri_bin());
    put(&kit.join("tri.gltf"), TRI_GLTF);
    put(&kit.join("README.txt"), b"hello");
    put(&kit.join("rules.ron"), b"(broken: ");

    let report = check(&project, &kit).expect("report");
    let bin = row(&report, "tri.bin");
    assert_eq!(bin.imported_by, vec!["tri.gltf".to_owned()], "{bin:?}");
    assert_eq!(bin.result, Some(KitResult::Ok));
    let readme = row(&report, "README.txt");
    assert_eq!(readme.result, Some(KitResult::Warning), "{readme:?}");
    assert!(readme.warnings[0].contains("no importer"), "{readme:?}");
    let ron = row(&report, "rules.ron");
    assert_eq!(ron.result, Some(KitResult::Error), "{ron:?}");
    assert_eq!(row(&report, "tri.gltf").result, Some(KitResult::Ok));
}

#[test]
fn dry_run_lists_the_files_and_imports_nothing() {
    let dir = TempDir::new("kit-check-dry");
    let project = project(&dir);
    let kit = dir.join("kit");
    put(&kit.join("broken.glb"), b"not a model");
    put(&kit.join("hit.wav"), b"not a sound");
    put(&kit.join("hit.wav.meta"), b"()");
    let mut options = KitCheckOptions::new(&project, &kit);
    options.dry_run = true;
    let report = check_kit(&options, &AtomicBool::new(false)).expect("report");
    assert!(report.dry_run && report.ok);
    assert_eq!(
        report.assets.len(),
        2,
        "a .meta belongs to its asset: {report:#?}"
    );
    assert_eq!(row(&report, "hit.wav").kind, "audio");
    assert!(report.assets.iter().all(|r| r.result.is_none()));
    assert_eq!(row(&report, "broken.glb").source_bytes, 11);
}

#[test]
fn missing_empty_and_non_folder_paths_are_clear_errors() {
    let dir = TempDir::new("kit-check-bad-folder");
    let project = project(&dir);
    let missing = check(&project, &dir.join("nowhere")).expect_err("missing");
    assert_eq!(missing.code(), "kit_folder_missing");
    assert!(missing.to_string().contains("nowhere"), "{missing}");

    let empty = dir.join("empty");
    std::fs::create_dir_all(empty.join("sub")).expect("empty folder");
    let error = check(&project, &empty).expect_err("empty");
    assert_eq!(error.code(), "kit_folder_empty");

    let file = dir.join("one.png");
    put(&file, &png(4));
    assert_eq!(
        check(&project, &file).expect_err("a file").code(),
        "kit_not_a_folder"
    );
}

#[test]
fn bad_project_limits_and_a_set_cancel_flag_stop_the_check() {
    let dir = TempDir::new("kit-check-limits");
    let project = project(&dir);
    let kit = dir.join("kit");
    put(&kit.join("good.png"), &png(8));
    let cancelled = check_kit(&KitCheckOptions::new(&project, &kit), &AtomicBool::new(true));
    assert_eq!(cancelled.expect_err("cancelled").code(), "kit_check_cancelled");

    put(&project.join("config/validation.ron"), b"(limits: (nope: 1");
    let error = check(&project, &kit).expect_err("bad limits");
    assert_eq!(error.code(), "kit_limits_invalid");
    assert!(error.to_string().contains("validation.ron"), "{error}");
}

#[cfg(unix)]
#[test]
fn a_symlink_is_reported_and_not_followed() {
    let dir = TempDir::new("kit-check-link");
    let project = project(&dir);
    let kit = dir.join("kit");
    put(&kit.join("good.png"), &png(8));
    put(&dir.join("outside.png"), &png(8));
    std::os::unix::fs::symlink(dir.join("outside.png"), kit.join("link.png")).expect("symlink");
    let report = check(&project, &kit).expect("report");
    let link = row(&report, "link.png");
    assert_eq!(link.result, Some(KitResult::Warning), "{link:?}");
    assert!(link.warnings[0].contains("symbolic link"), "{link:?}");
    assert_eq!(link.cooked_bytes, 0);
}

/// Where the child process of [`overlay_roots_of_the_machine_do_not_complete_a_kit`] finds its kit.
const OVERLAY_CASE_ENV: &str = "KIT_CHECK_OVERLAY_CASE";

/// `REGIA_COOK_OVERLAY_ROOTS` names a folder that holds the buffer a kit lacks: the kit is as broken
/// as on a machine without the variable. The check runs in a child process, so the variable reaches
/// no other test.
#[test]
fn overlay_roots_of_the_machine_do_not_complete_a_kit() {
    if let Some(case) = std::env::var_os(OVERLAY_CASE_ENV) {
        let case = PathBuf::from(case);
        let report = check(&case.join("project"), &case.join("kit")).expect("report");
        let tri = row(&report, "tri.gltf");
        assert_eq!(tri.result, Some(KitResult::Error), "{report:#?}");
        assert!(!report.ok);
        assert!(report.warnings.is_empty(), "{:?}", report.warnings);
        return;
    }
    let dir = TempDir::new("kit-check-overlay");
    project(&dir);
    put(&dir.join("kit/tri.gltf"), TRI_GLTF);
    put(&dir.join("shared/tri.bin"), &tri_bin());
    let child = std::process::Command::new(std::env::current_exe().expect("test binary"))
        .args([
            "--exact",
            "overlay_roots_of_the_machine_do_not_complete_a_kit",
            "--nocapture",
        ])
        .env(OVERLAY_CASE_ENV, dir.join(""))
        .env(
            regia_asset_pipeline::overlay_roots::OVERLAY_ROOTS_ENV,
            dir.join("shared"),
        )
        .output()
        .expect("child test");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&child.stdout),
        String::from_utf8_lossy(&child.stderr)
    );
    assert!(child.status.success() && text.contains("1 passed"), "{text}");
}

/// A RON file too large to parse is not called good: its row says it was not checked.
#[test]
fn a_text_file_too_large_to_parse_is_not_reported_as_good() {
    let dir = TempDir::new("kit-check-large-ron");
    let project = project(&dir);
    let kit = dir.join("kit");
    put(&kit.join("rules.ron"), b"(broken: ");
    std::fs::File::options()
        .write(true)
        .open(kit.join("rules.ron"))
        .and_then(|file| file.set_len(regia_asset_pipeline::precommit::MAX_STAGED_BYTES + 1))
        .expect("sparse file");
    let report = check(&project, &kit).expect("report");
    let ron = row(&report, "rules.ron");
    assert_eq!(ron.result, Some(KitResult::Warning), "{ron:?}");
    assert!(ron.warnings[0].contains("not parsed"), "{ron:?}");
    assert!(
        !ron.warnings.iter().any(|w| w.contains("syntax was checked")),
        "{ron:?}"
    );
    assert!(ron.note.is_none(), "{ron:?}");
    assert!(!report.clean);
}
