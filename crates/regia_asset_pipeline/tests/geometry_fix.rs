// SPDX-License-Identifier: MPL-2.0
//! Deterministic acceptance checks for offline tools (ADR-12145).
use base64::Engine;
use regia_asset_pipeline::gltf_lint::{GltfLintSettings, fix::drop_coincident};
use serde_json::json;

#[test]
fn repair_retains_backfaces_and_shared_accessor_without_modifying_source() {
    let dir = regia_test_utils::unique_temp_dir("geometry-fix");
    std::fs::create_dir_all(&dir).expect("dir");
    let mut bin = Vec::new();
    for p in [[0_f32, 0., 0.], [1., 0., 0.], [0., 1., 0.]] {
        for v in p {
            bin.extend_from_slice(&v.to_le_bytes());
        }
    }
    for i in [0_u32, 1, 2, 1, 2, 0, 2, 1, 0] {
        bin.extend_from_slice(&i.to_le_bytes());
    }
    let root = json!({"asset":{"version":"2.0"}, "buffers":[{"byteLength":bin.len(),"uri":format!("data:application/octet-stream;base64,{}",base64::engine::general_purpose::STANDARD.encode(&bin))}],
        "bufferViews":[{"buffer":0,"byteLength":36},{"buffer":0,"byteOffset":36,"byteLength":36}],
        "accessors":[{"bufferView":0,"componentType":5126,"count":3,"type":"VEC3","min":[0,0,0],"max":[1,1,0]}, {"bufferView":1,"componentType":5125,"count":9,"type":"SCALAR"}],
        "meshes":[{"primitives":[{"attributes":{"POSITION":0},"indices":1}, {"attributes":{"POSITION":0},"indices":1}]}]});
    let mut root = root;
    root["extensionsUsed"] = json!(["KHR_materials_clearcoat"]);
    root["materials"] = json!([{"extensions":{"KHR_materials_clearcoat":{"clearcoatFactor":0.7}}}]);
    root["meshes"][0]["primitives"][0]["material"] = json!(0);
    root["meshes"][0]["primitives"][1]["material"] = json!(0);
    let source = serde_json::to_vec(&root).expect("json");
    let path = dir.join("source.gltf");
    std::fs::write(&path, &source).expect("source");
    let mut admission = regia_asset_pipeline::content_lint::ContentBudget::new(Default::default(), &|| false);
    let _decoded =
        regia_asset_pipeline::open_gltf_bounded(&path, &mut admission).expect("source fits loader");
    let scratch_limited = GltfLintSettings {
        input_limits: regia_asset_pipeline::content_lint::ContentLimits {
            max_decoded_bytes: admission.usage().decoded_bytes,
            ..Default::default()
        },
        ..Default::default()
    };
    let error = drop_coincident(&path, &scratch_limited).expect_err("repair scratch must also fit");
    assert_eq!(error.code(), "content_lint_limit");
    let bounded = GltfLintSettings {
        max_vertices: 2,
        ..Default::default()
    };
    assert!(
        drop_coincident(&path, &bounded).is_err(),
        "honor vertex admission before repair"
    );
    let fixed = drop_coincident(&path, &GltfLintSettings::default()).expect("fix");
    assert_eq!(fixed.dropped_triangles, 2);
    assert_eq!(fixed.changed_primitives, 2);
    assert_eq!(std::fs::read(&path).expect("unchanged"), source);
    let out = dir.join("fixed.gltf");
    std::fs::write(&out, &fixed.json_bytes).expect("output");
    let again = drop_coincident(&out, &GltfLintSettings::default()).expect("idempotent");
    assert_eq!(again.dropped_triangles, 0);
    let root: serde_json::Value = serde_json::from_slice(&fixed.json_bytes).expect("json");
    assert_eq!(
        root["materials"][0]["extensions"]["KHR_materials_clearcoat"]["clearcoatFactor"], 0.7,
        "unread material metadata survives geometry-only repair"
    );
    assert_ne!(
        root["meshes"][0]["primitives"][0]["indices"],
        root["meshes"][0]["primitives"][1]["indices"]
    );
    assert_eq!(root["accessors"][1]["count"], 9, "shared accessor preserved");
    for kind in ["accessor_extension", "custom_morph"] {
        let mut unsupported: serde_json::Value = serde_json::from_slice(&source).expect("source JSON");
        if kind == "accessor_extension" {
            unsupported["accessors"][0]["extensions"] = json!({"EXAMPLE_decode":{"scale":2}});
        } else {
            unsupported["meshes"][0]["primitives"][0]["targets"] = json!([{"_CUSTOM":0}]);
        }
        let path = dir.join(format!("{kind}.gltf"));
        std::fs::write(&path, serde_json::to_vec(&unsupported).expect("JSON")).expect("fixture");
        assert!(drop_coincident(&path, &GltfLintSettings::default()).is_err());
    }
    std::fs::remove_dir_all(dir).expect("cleanup");
}

#[test]
fn distinct_vertex_normals_are_retained_and_identical_copies_are_removed() {
    let dir = regia_test_utils::unique_temp_dir("geometry-fix-attributes");
    std::fs::create_dir_all(&dir).expect("dir");
    for (same, collinear) in [(false, false), (true, false), (true, true)] {
        let mut bin = Vec::new();
        let triangle = if collinear {
            [[0_f32, 0., 0.], [1., 0., 0.], [2., 0., 0.]]
        } else {
            [[0., 0., 0.], [1., 0., 0.], [0., 1., 0.]]
        };
        for _ in 0..2 {
            for p in triangle {
                for v in p {
                    bin.extend_from_slice(&v.to_le_bytes());
                }
            }
        }
        for i in 0..6 {
            let n = if i < 3 || same {
                [0_f32, 0., 1.]
            } else {
                [0., 1., 0.]
            };
            for v in n {
                bin.extend_from_slice(&v.to_le_bytes());
            }
        }
        let root = json!({"asset":{"version":"2.0"},"buffers":[{"byteLength":bin.len(),"uri":format!("data:application/octet-stream;base64,{}",base64::engine::general_purpose::STANDARD.encode(bin))}],
            "bufferViews":[{"buffer":0,"byteLength":72},{"buffer":0,"byteOffset":72,"byteLength":72}],
            "accessors":[{"bufferView":0,"componentType":5126,"count":6,"type":"VEC3","min":[0,0,0],"max":(if collinear {[2,0,0]}else{[1,1,0]})},{"bufferView":1,"componentType":5126,"count":6,"type":"VEC3"}],
            "meshes":[{"primitives":[{"attributes":{"POSITION":0,"NORMAL":1}}]}]});
        let path = dir.join(format!("{same}-{collinear}.gltf"));
        std::fs::write(&path, serde_json::to_vec(&root).expect("json")).expect("fixture");
        let fixed = drop_coincident(&path, &GltfLintSettings::default()).expect("fix");
        assert_eq!(fixed.dropped_triangles, usize::from(same && !collinear));
        let out = dir.join(format!("fixed-{same}-{collinear}.gltf"));
        fixed.write_new_next_to(&path, &out).expect("atomic publication");
        assert!(fixed.write_new_next_to(&path, &out).is_err(), "never overwrite");
        assert!(
            fixed.write_new_next_to(&path, &path).is_err(),
            "never change source"
        );
    }
    std::fs::remove_dir_all(dir).expect("cleanup");
}
