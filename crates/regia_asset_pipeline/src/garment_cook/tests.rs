// SPDX-License-Identifier: MPL-2.0
use regia_core::math::Vec3;
use regia_physics::cloth::learned::weights::ClothNetWeights;

use super::*;
use crate::gltf_write::{GlbMesh, GlbNode, GlbPrimitive, GlbScene, GlbSkin};

const GARMENT: &str = r#"(
    format_version: 1,
    name: "flag",
    skeleton: Some("rig.glb"),
    solver: Auto,
    model: Some((path: "net/flag.clothnet.bin", blake3: "HASH")),
    layers: [(
        name: "flag",
        layer_index: 0,
        sim_mesh: (source: "rig.glb", node: "Sheet"),
        render_mesh: Some((source: "rig.glb", node: "Sheet")),
        pattern_rest: UvPattern(uv_set: 1, meters_per_uv: 2.0),
        rest_dihedrals: Flat,
        maps: { "pin": Sparse(default: 0.0, entries: [(0, 1.0), (1, 1.0)]) },
        joint_pins: [(vertex: 0, joint: "chest")],
    )],
    collision: (body_mesh: Some((mesh: (source: "rig.glb", node: "Sheet"), contact_radius: 0.004, friction: 0.5))),
)"#;

/// A skinned square with two texture coordinate sets on a two-joint skeleton.
fn rig() -> Vec<u8> {
    let corners = [[0.0, 0.0], [0.4, 0.0], [0.0, -0.4], [0.4, -0.4]];
    let sheet = GlbPrimitive {
        positions: corners.iter().map(|[x, y]| [*x, *y, 0.0]).collect(),
        uvs: vec![
            vec![[0.5, 0.5]; 4],
            corners.iter().map(|[x, y]| [x / 2.0, -y / 2.0]).collect(),
        ],
        joints: vec![vec![[1, 0, 0, 0]; 4]],
        weights: vec![vec![[1.0, 0.0, 0.0, 0.0]; 4]],
        indices: vec![0, 2, 1, 1, 2, 3],
        ..GlbPrimitive::default()
    };
    let mut lifted = Mat4::IDENTITY.to_cols_array();
    lifted[13] = -1.5;
    GlbScene {
        generator: "garment test".into(),
        nodes: vec![
            GlbNode {
                name: "hips".into(),
                children: vec![1],
                ..GlbNode::default()
            },
            GlbNode {
                name: "chest".into(),
                translation: [0.0, 1.5, 0.0],
                ..GlbNode::default()
            },
            GlbNode {
                name: "Sheet".into(),
                mesh: Some(0),
                skin: Some(0),
                ..GlbNode::default()
            },
        ],
        roots: vec![0, 2],
        meshes: vec![GlbMesh {
            name: "Sheet".into(),
            primitives: vec![sheet],
            ..GlbMesh::default()
        }],
        skins: vec![GlbSkin {
            joints: vec![0, 1],
            inverse_bind: vec![Mat4::IDENTITY.to_cols_array(), lifted],
            ..GlbSkin::default()
        }],
        ..GlbScene::default()
    }
    .to_glb()
    .expect("writes")
}

/// A project folder with the garment, its rig and its model; the garment's path.
fn project(edit: impl Fn(String) -> String) -> std::path::PathBuf {
    let dir = regia_test_utils::unique_temp_dir("garment_cook");
    let model = ClothNetWeights::seeded_random(3).to_bytes();
    std::fs::create_dir_all(dir.join("net")).expect("folder");
    std::fs::write(dir.join("net/flag.clothnet.bin"), &model).expect("model");
    std::fs::write(dir.join("rig.glb"), rig()).expect("rig");
    let text = GARMENT.replace("HASH", &ClothNetWeights::file_hash_hex(&model));
    let path = dir.join("flag.garment.ron");
    std::fs::write(&path, edit(text)).expect("garment");
    path
}

fn clean(path: &Path) {
    if let Some(dir) = path.parent() {
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[test]
fn a_garment_loads_with_its_meshes_skeleton_and_model() {
    let path = project(|text| text);
    let loaded = load_garment(&path).expect("loads");
    assert_eq!(loaded.asset.name(), "flag");
    assert_eq!(loaded.asset.layers(), ["flag"]);
    assert!(loaded.asset.body_mesh().is_some());
    let skeleton = loaded.skeleton.expect("skeleton");
    assert_eq!(skeleton.names(), ["hips", "chest"]);
    let chest = skeleton.bind_pose()[1];
    assert!(Vec3::from(chest.translation).distance(Vec3::new(0.0, 1.5, 0.0)) < 1e-6);
    let model = loaded.model.expect("model");
    assert_eq!(model.path, "net/flag.clothnet.bin");
    let weights = model.weights.expect("the hash fits");
    assert_eq!(weights.values(), ClothNetWeights::seeded_random(3).values());
    clean(&path);
}

#[test]
fn the_pattern_reads_its_own_texture_coordinate_set() {
    // Set 0 puts every corner on one point, which is no pattern at all.
    let path = project(|text| text.replace("uv_set: 1", "uv_set: 0"));
    let error = load_garment(&path).expect_err("a pattern without area");
    assert_eq!(error.code(), "garment_bad_pattern", "{error}");
    clean(&path);
}

#[test]
fn a_model_that_does_not_fit_leaves_the_garment_loaded() {
    let wrong = project(|text| {
        let at = text.find("blake3: \"").expect("hash") + 9;
        format!("{}{}{}", &text[..at], "0".repeat(64), &text[at + 64..])
    });
    let gone = project(|text| text.replace("net/flag", "net/other"));
    for (path, code) in [(&wrong, "clothnet_hash_mismatch"), (&gone, "clothnet_invalid")] {
        let model = load_garment(path).expect("loads").model.expect("model");
        assert_eq!(model.weights.expect_err("refused").code(), code);
        clean(path);
    }
}

#[test]
fn missing_and_outside_files_report_codes() {
    for (from, to, code) in [
        ("node: \"Sheet\"", "node: \"Shirt\"", "cloth_cook_gltf"),
        (
            "skeleton: Some(\"rig.glb\")",
            "skeleton: Some(\"no.glb\")",
            "cloth_cook_io",
        ),
        (
            "source: \"rig.glb\"",
            "source: \"../../rig.glb\"",
            "cloth_cook_gltf",
        ),
        ("joint: \"chest\"", "joint: \"tail\"", "garment_asset_invalid"),
        (
            "format_version: 1",
            "format_version: 99",
            "garment_unsupported_version",
        ),
    ] {
        let path = project(|text| text.replace(from, to));
        let error = load_garment(&path).expect_err(to);
        assert_eq!(error.code(), code, "{to}: {error}");
        clean(&path);
    }
}
