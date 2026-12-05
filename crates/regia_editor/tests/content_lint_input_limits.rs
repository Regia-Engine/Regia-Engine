// SPDX-License-Identifier: MPL-2.0
//! `asset.content_lint_thresholds` writes the `input_limits` overlay of `config/source_lint.ron`
//! (ADR-13212), and `asset.content_lint_policy` shows the resolved limits and the layer that set
//! each one.
use std::path::Path;

use regia_agent::protocol::RpcError;
use regia_agent::{AgentConfig, AgentPermissions, LocalReply, call_local};
use regia_app::prelude::*;
use regia_asset_pipeline::content_lint::ContentLimits;
use regia_asset_pipeline::source_lint::SourceLintPolicy;
use serde_json::{Value, json};

fn call(world: &mut World, method: &str, params: Value) -> Result<Value, RpcError> {
    match call_local(world, method, params, Some("content-lint-input-limits")) {
        LocalReply::Done(result) => result,
        LocalReply::Pending(_) => panic!("{method} is synchronous"),
    }
}

fn open_world(root: &Path) -> World {
    let mut world = World::new();
    world.insert_resource(regia_agent::AgentSettings {
        project_dir: Some(root.to_path_buf()),
    });
    world.insert_resource(AgentPermissions {
        config: AgentConfig::default(),
        source: None,
    });
    regia_editor::agent_ext::install(&mut world);
    world
}

fn reason(error: RpcError) -> Value {
    error.data.expect("error data")["reason"].clone()
}

#[test]
fn thresholds_write_input_limits_and_policy_reports_their_layer() {
    let dir = regia_test_utils::unique_temp_dir("content-lint-input-limits");
    let mut world = open_world(&dir);
    let engine = ContentLimits::default();

    let written = call(
        &mut world,
        "asset.content_lint_thresholds",
        json!({"target": "project", "input_limits": {"max_work": 128000000}}),
    )
    .expect("project input_limits");
    assert_eq!(written["format_version"], 2);
    assert_eq!(written["geometry"]["input_limits"]["max_work"], 128_000_000);
    assert_eq!(
        written["provenance"]["input_limits"]["max_work"],
        "project_defaults"
    );

    call(
        &mut world,
        "asset.content_lint_thresholds",
        json!({"target": "mobile", "input_limits": {"max_decoded_bytes": 268435456}}),
    )
    .expect("profile input_limits");
    let view = call(
        &mut world,
        "asset.content_lint_policy",
        json!({"path": "assets/tank.gltf", "target": "mobile"}),
    )
    .expect("policy");
    let limits = &view["geometry"]["input_limits"];
    assert_eq!(limits["max_work"], 128_000_000);
    assert_eq!(limits["max_decoded_bytes"], 268_435_456);
    assert_eq!(limits["max_accessors"], engine.max_accessors);
    let layers = &view["provenance"]["input_limits"];
    assert_eq!(layers["max_work"], "project_defaults");
    assert_eq!(layers["max_decoded_bytes"], "target_profile");
    assert_eq!(layers["max_accessors"], "engine_defaults");

    let loaded = SourceLintPolicy::load_project(&dir).expect("load");
    assert_eq!(loaded.format_version, 2);
    let resolved = loaded.resolve("mobile", None).expect("resolve");
    assert_eq!(resolved.geometry.input_limits.max_work, 128_000_000);
    assert_eq!(resolved.geometry.input_limits.max_decoded_bytes, 268_435_456);
}

#[test]
fn zero_or_unknown_input_limit_is_refused_and_the_file_is_kept() {
    let dir = regia_test_utils::unique_temp_dir("content-lint-input-limits-bad");
    let mut world = open_world(&dir);
    call(
        &mut world,
        "asset.content_lint_thresholds",
        json!({"target": "project", "input_limits": {"max_accessors": 200000}}),
    )
    .expect("first write");
    let policy_path = dir.join("config/source_lint.ron");
    let before = std::fs::read(&policy_path).expect("policy bytes");

    let zero = call(
        &mut world,
        "asset.content_lint_thresholds",
        json!({"target": "project", "input_limits": {"max_json_bytes": 0}}),
    )
    .expect_err("zero limit");
    let message = zero.message.clone();
    assert_eq!(reason(zero), "content_lint_policy");
    assert!(message.contains("input_limits.max_json_bytes"), "{message}");

    let unknown = call(
        &mut world,
        "asset.content_lint_thresholds",
        json!({"target": "project", "input_limits": {"max_bytes": 1}}),
    )
    .expect_err("unknown limit name");
    assert_eq!(reason(unknown), "content_lint_policy");

    assert_eq!(
        std::fs::read(&policy_path).expect("policy bytes"),
        before,
        "a refused edit leaves the policy file as it was"
    );
}
