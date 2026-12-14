// SPDX-License-Identifier: MPL-2.0
//! Exact geometry repair through the real editor agent dispatcher (ADR-12145).
use regia_agent::{AgentConfig, AgentPermissions, LocalReply, call_local};
use regia_ecs::prelude::*;
use serde_json::{Value, json};

fn call(world: &mut World, params: Value) -> Result<Value, regia_agent::protocol::RpcError> {
    match call_local(world, "asset.drop_coincident", params, Some("repair-test")) {
        LocalReply::Done(result) => result,
        LocalReply::Pending(_) => panic!("repair is synchronous"),
    }
}
#[test]
fn editor_repairs_only_with_assets_permission_and_never_overwrites_source() {
    let dir = regia_test_utils::unique_temp_dir("geometry-fix-agent");
    let bytes = regia_asset_pipeline::content_scale::generate::geometry_glb(2, 1, false);
    std::fs::write(dir.join("model.glb"), &bytes).expect("fixture");
    let mut world = World::new();
    world.insert_resource(regia_agent::AgentSettings {
        project_dir: Some(dir.clone()),
    });
    regia_editor::agent_ext::install(&mut world);
    world.insert_resource(AgentPermissions {
        config: AgentConfig {
            read_only: true,
            permissions: ["read".into()].into_iter().collect(),
            ..Default::default()
        },
        source: None,
    });
    assert_eq!(
        call(&mut world, json!({"path":"model.glb"}))
            .expect_err("permission")
            .code,
        regia_agent::protocol::PERMISSION_DENIED
    );
    world.insert_resource(AgentPermissions {
        config: AgentConfig {
            permissions: ["read".into(), "assets".into()].into_iter().collect(),
            ..Default::default()
        },
        source: None,
    });
    let dry = call(&mut world, json!({"path":"model.glb"})).expect("dry run");
    assert_eq!(dry["dropped_triangles"], 1);
    assert_eq!(dry["dry_run"], true);
    let fixed = call(&mut world, json!({"path":"model.glb","output":"fixed.gltf"})).expect("write");
    assert_eq!(fixed["dry_run"], false);
    assert!(dir.join("fixed.gltf").is_file());
    assert!(call(&mut world, json!({"path":"model.glb","output":"fixed.gltf"})).is_err());
    assert!(call(&mut world, json!({"path":"model.glb","output":"../escape.gltf"})).is_err());
    assert_eq!(std::fs::read(dir.join("model.glb")).expect("source"), bytes);
    std::fs::remove_dir_all(dir).expect("cleanup");
}
