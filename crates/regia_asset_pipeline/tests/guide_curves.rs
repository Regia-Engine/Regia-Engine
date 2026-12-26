// SPDX-License-Identifier: MPL-2.0
//! Acceptance tests for the shared glTF guide-curve reader and `.groom.ron` cook (ADR-15803).

use regia_asset::AssetId;
use regia_asset::groom::{GROOM_TYPE_PATH, GroomAsset, GroomInterpolation, GroomShading};
use regia_asset_pipeline::guide_curves::{
    GuideImportSourceMode, GuideReadError, GuideReadOptions, import_groom_from_gltf_bytes,
    read_guide_curves_from_bytes,
};
use regia_asset_pipeline::{CookOptions, Forward, TextureCookQuality, cook_project, import_gltf_glb_bytes};
use regia_test_utils::unique_temp_dir;
use serde_json::json;

/// Builds a minimal valid GLB 2.0 binary from JSON text and binary buffer bytes.
fn build_glb(json_value: &serde_json::Value, bin: &[u8]) -> Vec<u8> {
    let mut json_bytes = serde_json::to_vec(json_value).expect("serialize gltf json");
    while !json_bytes.len().is_multiple_of(4) {
        json_bytes.push(b' ');
    }
    let mut bin_bytes = bin.to_vec();
    while !bin_bytes.len().is_multiple_of(4) {
        bin_bytes.push(0);
    }
    let total_len = 12 + 8 + json_bytes.len() + 8 + bin_bytes.len();
    let mut out = Vec::with_capacity(total_len);
    out.extend_from_slice(b"glTF");
    out.extend_from_slice(&2u32.to_le_bytes());
    out.extend_from_slice(&(total_len as u32).to_le_bytes());
    out.extend_from_slice(&(json_bytes.len() as u32).to_le_bytes());
    out.extend_from_slice(b"JSON");
    out.extend_from_slice(&json_bytes);
    out.extend_from_slice(&(bin_bytes.len() as u32).to_le_bytes());
    out.extend_from_slice(b"BIN\0");
    out.extend_from_slice(&bin_bytes);
    out
}

fn push_f32s(buf: &mut Vec<u8>, vals: &[f32]) -> (usize, usize) {
    let offset = buf.len();
    for v in vals {
        buf.extend_from_slice(&v.to_le_bytes());
    }
    (offset, buf.len() - offset)
}

fn push_u16s(buf: &mut Vec<u8>, vals: &[u16]) -> (usize, usize) {
    let offset = buf.len();
    for v in vals {
        buf.extend_from_slice(&v.to_le_bytes());
    }
    while !buf.len().is_multiple_of(4) {
        buf.push(0);
    }
    (offset, vals.len() * 2)
}

/// Builds a GLB containing a skinned scalp quad (2 triangles) plus a `guides_hair` LineStrip
/// node (with `_WIDTH`) and a `guides_down` Lines node (2 separate strands packed as line segments).
fn build_combined_mesh_and_guides_glb() -> Vec<u8> {
    let mut bin = Vec::new();
    // Scalp quad in glTF +Z space: y = 1.0, x in [-0.5, 0.5], z in [-0.5, 0.5].
    let scalp_pos: &[f32] = &[-0.5, 1.0, -0.5, 0.5, 1.0, -0.5, 0.5, 1.0, 0.5, -0.5, 1.0, 0.5];
    let (scalp_pos_off, scalp_pos_len) = push_f32s(&mut bin, scalp_pos);
    let scalp_idx: &[u16] = &[0, 1, 2, 0, 2, 3];
    let (scalp_idx_off, scalp_idx_len) = push_u16s(&mut bin, scalp_idx);
    let scalp_joints: &[u16] = &[0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    let (scalp_joints_off, scalp_joints_len) = push_u16s(&mut bin, scalp_joints);
    let scalp_weights: &[f32] = &[
        1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0,
    ];
    let (scalp_weights_off, scalp_weights_len) = push_f32s(&mut bin, scalp_weights);
    let ibm: &[f32] = &[
        1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0,
    ];
    let (ibm_off, ibm_len) = push_f32s(&mut bin, ibm);

    // LineStrip guide 0 (3 points) on `guides_hair` with explicit `_WIDTH`.
    let strip_pos: &[f32] = &[0.0, 1.0, 0.0, 0.0, 1.1, 0.1, 0.0, 1.05, 0.25];
    let (strip_pos_off, strip_pos_len) = push_f32s(&mut bin, strip_pos);
    let strip_width: &[f32] = &[0.002, 0.001, 0.0004];
    let (strip_width_off, strip_width_len) = push_f32s(&mut bin, strip_width);

    // Lines primitive on `guides_down` with 2 chains (each 2 segments = 3 vertices).
    let lines_pos: &[f32] = &[
        -0.2, 1.0, 0.0, -0.2, 1.08, 0.05, -0.2, 1.04, 0.12, // chain A: 0-1-2
        0.2, 1.0, -0.1, 0.2, 1.07, -0.05, 0.2, 1.02, 0.02, // chain B: 3-4-5
    ];
    let (lines_pos_off, lines_pos_len) = push_f32s(&mut bin, lines_pos);
    let lines_idx: &[u16] = &[0, 1, 1, 2, 3, 4, 4, 5];
    let (lines_idx_off, lines_idx_len) = push_u16s(&mut bin, lines_idx);

    let gltf = json!({
        "asset": { "version": "2.0" },
        "scene": 0,
        "scenes": [{ "nodes": [0, 1, 2, 3] }],
        "nodes": [
            { "name": "HeadJoint" },
            { "name": "ScalpMesh", "mesh": 0, "skin": 0 },
            { "name": "guides_hair", "mesh": 1 },
            { "name": "guides_down", "mesh": 2 }
        ],
        "skins": [{
            "joints": [0],
            "inverseBindMatrices": 4
        }],
        "meshes": [
            {
                "name": "Scalp",
                "primitives": [{
                    "mode": 4,
                    "attributes": { "POSITION": 0, "JOINTS_0": 2, "WEIGHTS_0": 3 },
                    "indices": 1
                }]
            },
            {
                "name": "HairGuides",
                "primitives": [{
                    "mode": 3,
                    "attributes": { "POSITION": 5, "_WIDTH": 6 }
                }]
            },
            {
                "name": "DownGuides",
                "primitives": [{
                    "mode": 1,
                    "attributes": { "POSITION": 7 },
                    "indices": 8
                }]
            }
        ],
        "buffers": [{ "byteLength": bin.len() }],
        "bufferViews": [
            { "buffer": 0, "byteOffset": scalp_pos_off, "byteLength": scalp_pos_len },
            { "buffer": 0, "byteOffset": scalp_idx_off, "byteLength": scalp_idx_len },
            { "buffer": 0, "byteOffset": scalp_joints_off, "byteLength": scalp_joints_len },
            { "buffer": 0, "byteOffset": scalp_weights_off, "byteLength": scalp_weights_len },
            { "buffer": 0, "byteOffset": ibm_off, "byteLength": ibm_len },
            { "buffer": 0, "byteOffset": strip_pos_off, "byteLength": strip_pos_len },
            { "buffer": 0, "byteOffset": strip_width_off, "byteLength": strip_width_len },
            { "buffer": 0, "byteOffset": lines_pos_off, "byteLength": lines_pos_len },
            { "buffer": 0, "byteOffset": lines_idx_off, "byteLength": lines_idx_len }
        ],
        "accessors": [
            { "bufferView": 0, "componentType": 5126, "count": 4, "type": "VEC3", "min": [-0.5, 1.0, -0.5], "max": [0.5, 1.0, 0.5] },
            { "bufferView": 1, "componentType": 5123, "count": 6, "type": "SCALAR" },
            { "bufferView": 2, "componentType": 5123, "count": 4, "type": "VEC4" },
            { "bufferView": 3, "componentType": 5126, "count": 4, "type": "VEC4" },
            { "bufferView": 4, "componentType": 5126, "count": 1, "type": "MAT4" },
            { "bufferView": 5, "componentType": 5126, "count": 3, "type": "VEC3", "min": [0.0, 1.0, 0.0], "max": [0.0, 1.1, 0.25] },
            { "bufferView": 6, "componentType": 5126, "count": 3, "type": "SCALAR" },
            { "bufferView": 7, "componentType": 5126, "count": 6, "type": "VEC3", "min": [-0.2, 1.0, -0.1], "max": [0.2, 1.08, 0.12] },
            { "bufferView": 8, "componentType": 5123, "count": 8, "type": "SCALAR" }
        ]
    });
    build_glb(&gltf, &bin)
}

#[test]
fn shared_guide_reader_reads_line_strips_lines_and_binds_skinned_mesh() {
    let glb = build_combined_mesh_and_guides_glb();
    let imported =
        read_guide_curves_from_bytes(&glb, None, &GuideReadOptions::default()).expect("read guide curves");
    assert_eq!(imported.guides.len(), 3);
    assert_eq!(imported.source_mode, GuideImportSourceMode::NamedGuideNodes);
    let mesh = imported.binding_mesh.as_ref().expect("binding mesh found");
    assert!(mesh.skinned);
    assert_eq!(mesh.triangle_count, 2);

    // First guide comes from `guides_hair` LineStrip with explicit `_WIDTH` and Forward::Convert.
    let g0 = &imported.guides[0];
    assert_eq!(g0.group, "hair");
    assert_eq!(g0.points.len(), 3);
    assert!((g0.widths[0] - 0.002).abs() < 1e-6);
    assert!((g0.widths[2] - 0.0004).abs() < 1e-6);
    // Forward::Convert rotates +Z (0.25) to -Z (-0.25).
    assert!((g0.points[2][2] + 0.25).abs() < 1e-5);
    assert!(g0.root_binding.is_some());
    assert!(g0.root_bind_distance_m.expect("dist") < 1e-5);
    assert_eq!(g0.root_skin_joints, Some([0, 0, 0, 0]));
    assert_eq!(g0.root_skin_weights, Some([1.0, 0.0, 0.0, 0.0]));

    // Second and third guides come from `guides_down` Lines chains, with default tapered widths.
    assert_eq!(imported.guides[1].group, "down");
    assert_eq!(imported.guides[2].group, "down");
    assert!(imported.guides[1].widths[0] > imported.guides[1].widths[2]);
    assert!(imported.guides[1].root_bind_distance_m.expect("dist") < 1e-5);

    // Group filter isolates a single group (for feather-cards layer import).
    let opts = GuideReadOptions {
        group_filter: Some("down".to_string()),
        ..GuideReadOptions::default()
    };
    let filtered = read_guide_curves_from_bytes(&glb, None, &opts).expect("filtered read");
    assert_eq!(filtered.guides.len(), 2);
    assert!(filtered.guides.iter().all(|g| g.group == "down"));

    // Standard glTF mesh cook still succeeds on a combined mesh + `guides_*` GLB.
    let cooked_mesh = import_gltf_glb_bytes(
        &glb,
        AssetId::new_random(),
        Forward::Convert,
        regia_asset_pipeline::host_platform(),
        TextureCookQuality::High,
    )
    .expect("combined mesh+guides GLB cooks its triangle mesh cleanly");
    assert!(cooked_mesh.primary_mesh.vertex_count > 0);
}

#[test]
fn groom_import_is_deterministic_and_cooks_into_project_cache() {
    let glb = build_combined_mesh_and_guides_glb();
    let (g1, _) = import_groom_from_gltf_bytes(
        &glb,
        None,
        Some("assets/hero.glb".to_string()),
        Some("hero_hair".to_string()),
        &GuideReadOptions::default(),
        GroomInterpolation::default(),
        GroomShading::default(),
    )
    .expect("import 1");
    let (g2, _) = import_groom_from_gltf_bytes(
        &glb,
        None,
        Some("assets/hero.glb".to_string()),
        Some("hero_hair".to_string()),
        &GuideReadOptions::default(),
        GroomInterpolation::default(),
        GroomShading::default(),
    )
    .expect("import 2");
    assert_eq!(g1.to_ron().expect("ron 1"), g2.to_ron().expect("ron 2"));

    // Cook `.groom.ron` through `cook_project` and read back from cooked cache.
    let root = unique_temp_dir("groom-cook");
    std::fs::create_dir_all(root.join("assets/hair")).expect("mkdir");
    let ron = g1.to_ron().expect("ron");
    std::fs::write(root.join("assets/hair/hero.groom.ron"), &ron).expect("write groom");
    let host = regia_asset_pipeline::host_platform();
    let report = cook_project(CookOptions::for_host(root.clone())).expect("cook project");
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    let cooked_dir = regia_asset::cooked_cache_dir(&root, host);
    let manifest_bytes = std::fs::read(cooked_dir.join("asset_manifest.bin")).expect("manifest");
    let manifest = regia_asset::AssetManifest::from_postcard(&manifest_bytes).expect("decode manifest");
    let entry = manifest
        .entries
        .iter()
        .find(|e| e.path == "assets/hair/hero.groom.ron")
        .expect("groom entry in manifest");
    assert_eq!(entry.type_path, GROOM_TYPE_PATH);
    let cooked_bytes =
        std::fs::read(cooked_dir.join(regia_asset::cooked_file_name(entry.id))).expect("cooked file");
    let (_, payload) = regia_asset::decode_cooked_file(&cooked_bytes).expect("decode fckd");
    let loaded = GroomAsset::from_ron_bytes(payload).expect("load cooked groom");
    assert_eq!(loaded, g1);

    // No-guide glTF returns `groom_no_guides`.
    let mut bin = Vec::new();
    let (pos_off, pos_len) = push_f32s(&mut bin, &[0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0]);
    let tri_only = build_glb(
        &json!({
            "asset": { "version": "2.0" },
            "scene": 0,
            "scenes": [{ "nodes": [0] }],
            "nodes": [{ "name": "MeshOnly", "mesh": 0 }],
            "meshes": [{ "primitives": [{ "mode": 4, "attributes": { "POSITION": 0 } }] }],
            "buffers": [{ "byteLength": bin.len() }],
            "bufferViews": [{ "buffer": 0, "byteOffset": pos_off, "byteLength": pos_len }],
            "accessors": [{ "bufferView": 0, "componentType": 5126, "count": 3, "type": "VEC3", "min": [0.0, 0.0, 0.0], "max": [1.0, 1.0, 0.0] }]
        }),
        &bin,
    );
    let err =
        read_guide_curves_from_bytes(&tri_only, None, &GuideReadOptions::default()).expect_err("no guides");
    assert!(matches!(err, GuideReadError::NoGuides));
    assert_eq!(err.code(), "groom_no_guides");
}
