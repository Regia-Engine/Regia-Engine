// SPDX-License-Identifier: MPL-2.0
//! `KHR_gaussian_splatting` and SPZ captures through the project cooker, against the PLY cook.
use regia_asset::gaussian_splats::{GaussianSplat, SPLAT_TYPE_PATH, SplatAsset};
use regia_asset::{AssetManifest, cooked_cache_dir, cooked_file_name, decode_cooked_file};
use regia_asset_pipeline::{CookOptions, cook_project, host_platform};
use serde_json::json;
use std::path::{Path, PathBuf};

#[path = "../src/splat_import/fixture.rs"]
mod fixture;

fn publish(root: &Path, name: &str, bytes: &[u8]) {
    std::fs::create_dir_all(root.join("assets")).expect("asset folder");
    let partial = root.join("assets").join(format!("{name}.tmp"));
    std::fs::write(&partial, bytes).expect("source bytes");
    std::fs::rename(partial, root.join("assets").join(name)).expect("publish source");
}

fn cook(tag: &str, files: &[(&str, &[u8])]) -> (PathBuf, regia_asset_pipeline::CookReport) {
    let root = regia_test_utils::unique_temp_dir(tag);
    for (name, bytes) in files {
        publish(&root, name, bytes);
    }
    let report = cook_project(CookOptions::for_host(root.clone())).expect("the cook runs");
    (root, report)
}

fn cooked(root: &Path, name: &str) -> SplatAsset {
    let cache = cooked_cache_dir(root, host_platform());
    let manifest = AssetManifest::read_from_cache(&cache)
        .expect("readable manifest")
        .expect("a manifest");
    let entry = manifest
        .entries
        .iter()
        .find(|e| e.path == format!("assets/{name}"))
        .unwrap_or_else(|| panic!("{name} has no cooked entry"));
    assert_eq!(entry.type_path, SPLAT_TYPE_PATH, "{name}");
    let bytes = std::fs::read(cache.join(cooked_file_name(entry.id))).expect("cooked file");
    let (_, payload) = decode_cooked_file(&bytes).expect("cooked envelope");
    SplatAsset::decode(payload).expect("cooked splats")
}

/// Largest difference allowed per field.
struct Tolerance {
    position: f32,
    /// Of the natural logarithm of the scale.
    log_scale: f32,
    opacity: f32,
    /// Of each quaternion component, up to the common sign.
    rotation: f32,
    color: f32,
    /// Bands 1, 2 and 3.
    bands: [f32; 3],
}

const FLOAT: Tolerance = Tolerance {
    position: 0.0,
    log_scale: 1.0e-6,
    opacity: 1.0e-6,
    rotation: 1.0e-6,
    color: 0.0,
    bands: [0.0; 3],
};

/// Half a quantization step of every SPZ field: 12 fractional position bits, 16 log-scale steps per
/// unit, 8-bit opacity and color, 9-bit quaternion magnitudes (the restored component adds up the
/// other three), and 5-bit and 4-bit band buckets on top of the 1/128 coefficient step.
const SPZ: Tolerance = Tolerance {
    position: 0.5 / 4096.0 + 1.0e-6,
    log_scale: 0.5 / 16.0 + 1.0e-5,
    opacity: 0.5 / 255.0 + 1.0e-6,
    rotation: 0.003,
    color: 0.5 / (0.15 * 255.0) + 1.0e-5,
    bands: [4.5 / 128.0 + 1.0e-5, 8.5 / 128.0 + 1.0e-5, 8.5 / 128.0 + 1.0e-5],
};

fn assert_close(got: &[GaussianSplat], want: &[GaussianSplat], t: &Tolerance, what: &str) {
    assert_eq!(got.len(), want.len(), "{what}: splat count");
    for (i, (a, b)) in got.iter().zip(want).enumerate() {
        let near = |a: f32, b: f32, tolerance: f32, field: &str| {
            assert!(
                (a - b).abs() <= tolerance,
                "{what}, splat {i}, {field}: {a} is not {b}"
            );
        };
        let same: f32 = a.rotation.iter().zip(b.rotation).map(|(a, b)| a * b).sum();
        for axis in 0..3 {
            near(a.position[axis], b.position[axis], t.position, "position");
            near(a.scale[axis].ln(), b.scale[axis].ln(), t.log_scale, "log scale");
        }
        for (a, b) in a.rotation.iter().zip(b.rotation) {
            near(*a, b * same.signum(), t.rotation, "rotation");
        }
        near(a.opacity, b.opacity, t.opacity, "opacity");
        for (k, (a, b)) in a.sh.iter().zip(b.sh).enumerate() {
            let tolerance = match k {
                0 => t.color,
                1..4 => t.bands[0],
                4..9 => t.bands[1],
                _ => t.bands[2],
            };
            for (a, b) in a.iter().zip(b) {
                near(*a, b, tolerance, &format!("coefficient {k}"));
            }
        }
    }
}

#[test]
fn a_gltf_splat_primitive_cooks_to_the_splats_of_the_equivalent_ply() {
    for degree in 0..=3 {
        let source = fixture::splats(degree);
        let binary = fixture::gltf(&source, degree);
        let mut text = binary.clone();
        text.json["buffers"][0]["uri"] = json!("capture.bin");
        let (root, report) = cook(
            "splat-gltf",
            &[
                ("capture.bin", &text.bin),
                ("reference.ply", &fixture::ply(&source, degree)),
                ("binary.glb", &binary.glb()),
                ("text.gltf", text.json.to_string().as_bytes()),
            ],
        );
        assert!(report.errors.is_empty(), "degree {degree}: {:?}", report.errors);
        let reference = cooked(&root, "reference.ply");
        for name in ["binary.glb", "text.gltf"] {
            let asset = cooked(&root, name);
            assert_eq!(asset.degree(), degree, "{name}");
            assert_close(asset.splats(), reference.splats(), &FLOAT, name);
        }
        std::fs::remove_dir_all(root).expect("clean up");
    }
}

#[test]
fn a_gltf_splat_cook_is_skipped_until_its_sidecar_buffer_changes() {
    let source = fixture::splats(1);
    let mut file = fixture::gltf(&source, 1);
    file.json["buffers"][0]["uri"] = json!("capture.bin");
    let (root, report) = cook(
        "splat-gltf-sidecar",
        &[
            ("capture.bin", &file.bin),
            ("capture.gltf", file.json.to_string().as_bytes()),
        ],
    );
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert_eq!(cooked(&root, "capture.gltf").splats().len(), source.len());
    let again = cook_project(CookOptions::for_host(root.clone())).expect("second cook");
    assert_eq!((again.cooked, again.imports_skipped), (0, 1));
    // The first float of the buffer is the first splat's x.
    file.bin[..4].copy_from_slice(&(-3.5_f32).to_le_bytes());
    publish(&root, "capture.bin", &file.bin);
    let changed = cook_project(CookOptions::for_host(root.clone())).expect("third cook");
    assert!(changed.errors.is_empty(), "{:?}", changed.errors);
    assert_eq!(changed.cooked, 1);
    assert_eq!(cooked(&root, "capture.gltf").splats()[0].position[0], -3.5);
    std::fs::remove_dir_all(root).expect("clean up");
}

#[test]
fn an_spz_file_cooks_to_its_source_splats_within_the_quantization_step() {
    for degree in 0..=3_u8 {
        let source = fixture::splats(u32::from(degree));
        let count = source.len() as u32;
        let streams = |version| fixture::spz_streams(&source, u32::from(degree), version);
        let (root, report) = cook(
            "splat-spz",
            &[
                (
                    "legacy.spz",
                    &fixture::spz_gzip(&streams(3), count, degree, 3, 0, &[]),
                ),
                (
                    "current.spz",
                    &fixture::spz_v4(&streams(4), count, degree, 0, &[]),
                ),
            ],
        );
        assert!(report.errors.is_empty(), "degree {degree}: {:?}", report.errors);
        for name in ["legacy.spz", "current.spz"] {
            let asset = cooked(&root, name);
            assert_eq!(asset.degree(), u32::from(degree), "{name}");
            assert_close(asset.splats(), &source, &SPZ, name);
        }
        let again = cook_project(CookOptions::for_host(root.clone())).expect("second cook");
        assert_eq!((again.cooked, again.imports_skipped), (0, 2));
        std::fs::remove_dir_all(root).expect("clean up");
    }
}

#[test]
fn a_file_that_requires_the_extension_without_a_valid_splat_primitive_is_refused() {
    let source = fixture::splats(0);
    let good = fixture::gltf(&source, 0);
    let mut no_primitive = good.clone();
    no_primitive.json["meshes"][0]["primitives"][0]
        .as_object_mut()
        .expect("primitive")
        .remove("extensions");
    let mut triangles = good.clone();
    triangles.json["meshes"][0]["primitives"][0]["mode"] = json!(4);
    let mut no_scale = good;
    no_scale.json["meshes"][0]["primitives"][0]["attributes"]
        .as_object_mut()
        .expect("attributes")
        .remove("KHR_gaussian_splatting:SCALE");
    for (file, word) in [
        (no_primitive, "no splat primitive"),
        (triangles, "POINTS"),
        (no_scale, "SCALE"),
    ] {
        let (root, report) = cook("splat-gltf-refused", &[("capture.glb", &file.glb())]);
        let text = format!("{:?}", report.errors);
        assert_eq!(report.errors.len(), 1, "{text}");
        assert!(
            text.contains("KHR_gaussian_splatting") && text.contains(word),
            "{text}"
        );
        std::fs::remove_dir_all(root).expect("clean up");
    }
}

#[test]
fn a_truncated_spz_file_is_a_cook_error() {
    let source = fixture::splats(1);
    let bytes = fixture::spz_v4(&fixture::spz_streams(&source, 1, 4), 7, 1, 0, &[]);
    let (root, report) = cook("splat-spz-short", &[("capture.spz", &bytes[..bytes.len() - 9])]);
    let text = format!("{:?}", report.errors);
    assert_eq!(report.errors.len(), 1, "{text}");
    assert!(text.contains("capture.spz") && text.contains("SPZ"), "{text}");
    std::fs::remove_dir_all(root).expect("clean up");
}
