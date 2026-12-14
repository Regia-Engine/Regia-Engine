// SPDX-License-Identifier: MPL-2.0
//! KI-TL-016: a glTF whose rest pose scales a joint (or a node above the root joint) to zero
//! cooks instead of failing the whole cook. An integration test, kept out of the production file so
//! the cook code can be reverted without touching the test.

use regia_animation::skeleton::LocalBind;
use regia_asset_pipeline::Forward;
use regia_asset_pipeline::gltf_anim::{GltfAnimSettings, import_gltf_animation};
use regia_core::math::{Mat4, Quat, Vec3};

fn keep() -> GltfAnimSettings {
    GltfAnimSettings {
        forward: Forward::Keep,
        ..GltfAnimSettings::default()
    }
}

fn f32_bytes(values: &[f32]) -> Vec<u8> {
    values.iter().flat_map(|v| v.to_le_bytes()).collect()
}

fn mat4_translation(x: f32, y: f32, z: f32) -> [f32; 16] {
    [
        1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, x, y, z, 1.0,
    ]
}

/// A two-joint skin (`root` → `bone` → `socket_muzzle`) with inverse bind matrices and two
/// linear translation clips; the same fixture the importer's unit tests use.
fn sample_json_and_bin() -> (String, Vec<u8>) {
    let mut bin = Vec::new();
    bin.extend(f32_bytes(&mat4_translation(-1.0, 0.0, 0.0)));
    bin.extend(f32_bytes(&mat4_translation(-1.0, -1.0, 0.0)));
    bin.extend(f32_bytes(&[0.0, 1.0]));
    bin.extend(f32_bytes(&[0.0, 1.0, 0.0, 0.0, 2.0, 0.0]));
    bin.extend(f32_bytes(&[1.0, 0.0, 0.0, 3.0, 0.0, 0.0]));
    assert_eq!(bin.len(), 128 + 8 + 24 + 24);
    let json = r#"{
        "asset": {"version": "2.0"},
        "scene": 0,
        "scenes": [{"nodes": [0]}],
        "nodes": [
            {"name": "root", "translation": [1.0, 0.0, 0.0], "children": [1]},
            {"name": "bone", "translation": [0.0, 1.0, 0.0], "children": [2]},
            {"name": "socket_muzzle", "translation": [0.0, 0.0, -0.2]}
        ],
        "skins": [{"joints": [0, 1], "inverseBindMatrices": 0, "skeleton": 0}],
        "animations": [{
            "name": "lift",
            "channels": [
                {"sampler": 0, "target": {"node": 1, "path": "translation"}},
                {"sampler": 1, "target": {"node": 0, "path": "translation"}}
            ],
            "samplers": [
                {"input": 1, "output": 2, "interpolation": "LINEAR"},
                {"input": 1, "output": 3, "interpolation": "LINEAR"}
            ]
        }],
        "accessors": [
            {"bufferView": 0, "componentType": 5126, "count": 2, "type": "MAT4"},
            {"bufferView": 1, "componentType": 5126, "count": 2, "type": "SCALAR", "min": [0.0], "max": [1.0]},
            {"bufferView": 2, "componentType": 5126, "count": 2, "type": "VEC3"},
            {"bufferView": 3, "componentType": 5126, "count": 2, "type": "VEC3"}
        ],
        "bufferViews": [
            {"buffer": 0, "byteOffset": 0, "byteLength": 128},
            {"buffer": 0, "byteOffset": 128, "byteLength": 8},
            {"buffer": 0, "byteOffset": 136, "byteLength": 24},
            {"buffer": 0, "byteOffset": 160, "byteLength": 24}
        ],
        "buffers": [{"byteLength": 184}]
    }"#;
    (json.to_string(), bin)
}

fn glb(json: &str, bin: &[u8]) -> Vec<u8> {
    let json_bytes = json.as_bytes();
    let json_pad = (4 - json_bytes.len() % 4) % 4;
    let bin_pad = (4 - bin.len() % 4) % 4;
    let json_len = json_bytes.len() + json_pad;
    let bin_len = bin.len() + bin_pad;
    let total = 12 + 8 + json_len + 8 + bin_len;
    let mut out = Vec::new();
    out.extend_from_slice(b"glTF");
    out.extend_from_slice(&2u32.to_le_bytes());
    out.extend_from_slice(&(total as u32).to_le_bytes());
    out.extend_from_slice(&(json_len as u32).to_le_bytes());
    out.extend_from_slice(b"JSON");
    out.extend_from_slice(json_bytes);
    out.extend(std::iter::repeat_n(b' ', json_pad));
    out.extend_from_slice(&(bin_len as u32).to_le_bytes());
    out.extend_from_slice(b"BIN\0");
    out.extend_from_slice(bin);
    out.extend(std::iter::repeat_n(0, bin_pad));
    out
}

/// KI-TL-016 (was audit asset_pipeline1 #2): a zero scale axis on a joint, on the root joint
/// (every other joint's ancestor), or on a non-joint node above the root joint used to
/// decompose to a NaN rest rotation (fixed by refusing the skin, which failed the whole cook).
/// Each now imports with a finite rest pose: a joint whose parent joint is its glTF parent
/// takes its own node TRS (a zero-scale bone keeps its rotation and its zero axis, so the
/// geometry it carries collapses as authored), a singular composite decomposes column-wise,
/// and every inverse bind matrix and socket offset stays finite, with and without the file's
/// inverse bind matrices.
#[test]
fn ki_tl_016_zero_scale_rest_bone_cooks() {
    let (json, bin) = sample_json_and_bin();
    let swap = |from: &str, to: &str| {
        let out = json.replace(from, to);
        assert_ne!(out, json, "fixture text `{from}` not found");
        out
    };
    let zero_bone = swap(
        r#"{"name": "bone", "translation": [0.0, 1.0, 0.0], "children": [2]}"#,
        r#"{"name": "bone", "translation": [0.0, 1.0, 0.0], "scale": [0.0, 1.0, 1.0], "children": [2]}"#,
    );
    // The root joint, which is also the bone's parent joint.
    let zero_root = swap(
        r#"{"name": "root", "translation": [1.0, 0.0, 0.0], "children": [1]}"#,
        r#"{"name": "root", "translation": [1.0, 0.0, 0.0], "scale": [1.0, 0.0, 1.0], "children": [1]}"#,
    );
    let zero_armature = swap(
        r#"{"name": "socket_muzzle", "translation": [0.0, 0.0, -0.2]}"#,
        r#"{"name": "socket_muzzle", "translation": [0.0, 0.0, -0.2]},
            {"name": "armature", "scale": [0.0, 0.0, 0.0], "children": [0]}"#,
    )
    .replace(r#""scenes": [{"nodes": [0]}]"#, r#""scenes": [{"nodes": [3]}]"#);
    let finite = |bind: &LocalBind| {
        bind.translation.is_finite() && bind.rotation.is_finite() && bind.scale.is_finite()
    };
    for (what, text) in [
        ("joint", zero_bone.clone()),
        ("root joint", zero_root),
        ("armature", zero_armature),
    ] {
        let no_ibms = text.replace(r#", "inverseBindMatrices": 0"#, "");
        assert_ne!(no_ibms, text, "fixture has inverse bind matrices");
        for (variant, text) in [("file ibms", text), ("no ibms", no_ibms)] {
            for settings in [keep(), GltfAnimSettings::default()] {
                let import = import_gltf_animation(&glb(&text, &bin), &settings)
                    .unwrap_or_else(|e| panic!("{what} ({variant}): {e}"));
                let skeleton = &import.skins[0].skeleton;
                assert!(
                    skeleton.bind_pose.iter().all(finite),
                    "{what} ({variant}): {:?}",
                    skeleton.bind_pose
                );
                assert!(
                    skeleton.inverse_bind_matrices.iter().all(Mat4::is_finite),
                    "{what} ({variant}): {:?}",
                    skeleton.inverse_bind_matrices
                );
                assert!(
                    import.skins[0].sockets.iter().all(|s| finite(&s.offset)),
                    "{what} ({variant}): {:?}",
                    import.skins[0].sockets
                );
            }
        }
    }
    // The zero-scale bone keeps its authored rest pose exactly.
    let import = import_gltf_animation(&glb(&zero_bone, &bin), &keep()).expect("zero bone");
    let skeleton = &import.skins[0].skeleton;
    let bone = skeleton
        .joint_names
        .iter()
        .position(|n| n == "bone")
        .expect("bone joint");
    assert_eq!(skeleton.bind_pose[bone].scale, Vec3::new(0.0, 1.0, 1.0));
    assert_eq!(skeleton.bind_pose[bone].translation, Vec3::new(0.0, 1.0, 0.0));
    assert!(
        skeleton.bind_pose[bone]
            .rotation
            .abs_diff_eq(Quat::IDENTITY, 1e-6)
    );
    let socket = &import.skins[0].sockets[0];
    assert!(
        socket
            .offset
            .translation
            .abs_diff_eq(Vec3::new(0.0, 0.0, -0.2), 1e-6),
        "{socket:?}"
    );
    // The unmodified fixture still imports.
    import_gltf_animation(&glb(&json, &bin), &keep()).expect("sample");
}
