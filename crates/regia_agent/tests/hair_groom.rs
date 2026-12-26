// SPDX-License-Identifier: MPL-2.0
//! Agent-protocol acceptance tests for `hair.groom_import` and `hair.groom_get` (ADR-15803).

use regia_agent::groom::GroomImportHook;
use regia_agent::protocol::RpcError;
use regia_agent::{AgentConfig, AgentPermissions, AgentSettings, LocalReply, call_local};
use regia_app::prelude::*;
use regia_test_utils::unique_temp_dir;
use serde_json::{Value, json};

fn build_line_strip_glb() -> Vec<u8> {
    let mut bin = Vec::new();
    for v in [0.0f32, 1.0, 0.0, 0.0, 0.9, -0.05, 0.0, 0.75, -0.12] {
        bin.extend_from_slice(&v.to_le_bytes());
    }
    let gltf = json!({
        "asset": { "version": "2.0" },
        "scene": 0,
        "scenes": [{ "nodes": [0] }],
        "nodes": [{ "name": "guides_mane", "mesh": 0 }],
        "meshes": [{
            "name": "Mane",
            "primitives": [{ "mode": 3, "attributes": { "POSITION": 0 } }]
        }],
        "buffers": [{ "byteLength": bin.len() }],
        "bufferViews": [{ "buffer": 0, "byteOffset": 0, "byteLength": bin.len() }],
        "accessors": [{
            "bufferView": 0, "componentType": 5126, "count": 3, "type": "VEC3",
            "min": [0.0, 0.75, -0.12], "max": [0.0, 1.0, 0.0]
        }]
    });
    let mut j = serde_json::to_vec(&gltf).expect("json");
    while !j.len().is_multiple_of(4) {
        j.push(b' ');
    }
    let mut b = bin;
    while !b.len().is_multiple_of(4) {
        b.push(0);
    }
    let total = 12 + 8 + j.len() + 8 + b.len();
    let mut out = Vec::with_capacity(total);
    out.extend_from_slice(b"glTF");
    out.extend_from_slice(&2u32.to_le_bytes());
    out.extend_from_slice(&(total as u32).to_le_bytes());
    out.extend_from_slice(&(j.len() as u32).to_le_bytes());
    out.extend_from_slice(b"JSON");
    out.extend_from_slice(&j);
    out.extend_from_slice(&(b.len() as u32).to_le_bytes());
    out.extend_from_slice(b"BIN\0");
    out.extend_from_slice(&b);
    out
}

fn call(world: &mut World, method: &str, params: Value) -> Result<Value, RpcError> {
    match call_local(world, method, params, Some("hair-groom-test")) {
        LocalReply::Done(result) => result,
        LocalReply::Pending(_) => panic!("{method} should complete immediately"),
    }
}

#[test]
fn hair_groom_import_and_get_work_through_agent_dispatch() {
    let root = unique_temp_dir("agent-groom");
    std::fs::create_dir_all(root.join("assets/hair")).expect("mkdir");
    std::fs::write(root.join("assets/hair/mane.glb"), build_line_strip_glb()).expect("write glb");

    let mut world = World::new();
    world.insert_resource(AgentPermissions {
        config: AgentConfig::default(),
        source: None,
    });
    world.insert_resource(AgentSettings {
        project_dir: Some(root.clone()),
    });

    // Without the pipeline hook installed, `hair.groom_import` returns `groom_importer_unavailable`.
    let err = call(
        &mut world,
        "hair.groom_import",
        json!({ "source": "assets/hair/mane.glb" }),
    )
    .expect_err("error without hook");
    assert_eq!(err.data.expect("data")["code"], "groom_importer_unavailable");

    // Install the desktop pipeline hook and import in dry_run first.
    world.insert_resource(GroomImportHook(
        regia_asset_pipeline::guide_curves::agent_groom_import,
    ));
    let dry_res = call(
        &mut world,
        "hair.groom_import",
        json!({
            "source": "assets/hair/mane.glb",
            "output": "assets/hair/mane.groom.ron",
            "dry_run": true,
            "strands_per_guide": 12,
            "melanin": 0.7,
        }),
    )
    .expect("dry import");
    assert_eq!(dry_res["written"], false);
    assert_eq!(dry_res["guide_count"], 1);
    assert_eq!(dry_res["total_strands"], 12);
    assert!(!root.join("assets/hair/mane.groom.ron").exists());

    // Real import writes `assets/hair/mane.groom.ron`.
    let res = call(
        &mut world,
        "hair.groom_import",
        json!({
            "source": "assets/hair/mane.glb",
            "output": "assets/hair/mane.groom.ron",
            "strands_per_guide": 12,
            "clumping": 0.45,
            "seed": 77,
            "melanin": 0.7,
            "red_melanin": 0.25,
            "roughness": 0.3,
            "cuticle_tilt": 0.04,
            "per_strand_variation": 0.2,
        }),
    )
    .expect("real import");
    assert_eq!(res["written"], true);
    assert_eq!(res["output"], "assets/hair/mane.groom.ron");
    assert!(root.join("assets/hair/mane.groom.ron").is_file());

    // `hair.groom_get` reads back the written groom file with guides.
    let got_res = call(
        &mut world,
        "hair.groom_get",
        json!({ "path": "assets/hair/mane.groom.ron", "include_guides": true }),
    )
    .expect("get result");
    assert_eq!(got_res["format_version"], 1);
    assert_eq!(got_res["guide_count"], 1);
    assert_eq!(got_res["total_points"], 3);
    assert_eq!(got_res["total_strands"], 12);
    assert_eq!(got_res["groups"], json!(["mane"]));
    assert_eq!(got_res["interpolation"]["seed"], 77);
    assert_eq!(got_res["guides"].as_array().expect("guides array").len(), 1);

    // Discovery guide topic and error explanations cover the new surface.
    call(&mut world, "agent.guide", json!({ "topic": "hair-groom" })).expect("agent.guide hair-groom");
    for code in [
        "groom_bad_path",
        "groom_gltf",
        "groom_importer_unavailable",
        "groom_invalid",
        "groom_io",
        "groom_no_guides",
        "groom_parse",
        "groom_version",
        "groom_wrong_extension",
    ] {
        call(&mut world, "errors.explain", json!({ "code": code }))
            .unwrap_or_else(|e| panic!("errors.explain missing `{code}`: {e:?}"));
    }
}
