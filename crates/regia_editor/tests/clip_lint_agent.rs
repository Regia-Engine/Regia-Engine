// SPDX-License-Identifier: MPL-2.0
//! CT-12 clip lint through the dispatcher, with wait_until and expect.

#[path = "../../regia_asset_pipeline/tests/support/gltf_lint.rs"]
mod fixture;

use regia_agent::{LocalReply, call_local};
use regia_app::prelude::*;
use serde_json::{Value, json};

#[derive(Component, Reflect, Clone, Debug, Default)]
#[reflect(Component, Default)]
struct ClipLintEvidence {
    zero_rotation: bool,
    rewrote_source: bool,
    channel_count: u64,
}

fn call(app: &mut App, method: &str, params: Value) -> Result<Value, regia_agent::protocol::RpcError> {
    match call_local(app.world_mut(), method, params, Some("clip-lint-test")) {
        LocalReply::Done(result) => result,
        LocalReply::Pending(answer) => {
            app.update();
            let response = answer.try_recv().expect("one deterministic update");
            match (response.result, response.error) {
                (_, Some(error)) => Err(error),
                (Some(result), None) => Ok(result),
                _ => panic!("missing response"),
            }
        }
    }
}

fn zero_rotation_glb() -> Vec<u8> {
    let mut document = fixture::Fixture::stretched();
    document.json["nodes"] = json!([{"mesh": 0}, {"name": "Joint"}]);
    document.json["skins"] = json!([{"joints": [1]}]);
    let times = document.accessor(&[0.0, 1.0], 1);
    let quats = document.accessor(&[0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 1.0], 4);
    document.json["animations"] = json!([{
        "name": "walk",
        "samplers": [{"input": times, "output": quats}],
        "channels": [{"sampler": 0, "target": {"node": 1, "path": "rotation"}}]
    }]);
    document.glb()
}

#[test]
fn asset_clip_lint_waits_for_evidence_and_refuses_bad_calls() {
    let dir = regia_test_utils::unique_temp_dir("clip-lint-agent");
    let bytes = zero_rotation_glb();
    regia_test_utils::write_atomic(&dir.join("model.glb"), &bytes).expect("fixture");
    regia_test_utils::write_atomic(&dir.join("big.glb"), &vec![0_u8; 1_048_577]).expect("oversize");
    let mut app = App::new();
    app.add_plugins(MinimalPlugins);
    app.add_plugins(regia_scene::ScenePlugin);
    app.insert_resource(regia_agent::AgentSettings {
        project_dir: Some(dir.clone()),
    });
    app.add_plugins(regia_agent::AgentPlugin);
    app.register_type::<ClipLintEvidence>();
    regia_editor::agent_ext::install(app.world_mut());
    app.finish_plugins();
    app.update();
    assert!(regia_agent::guide_mentions("asset.clip_lint"));
    let result = call(
        &mut app,
        "asset.clip_lint",
        json!({"path": "model.glb", "clip": "walk", "channel": 0}),
    )
    .expect("asset.clip_lint");
    assert_eq!(result["ok"], true);
    assert_eq!(result["rewrote_source"], false);
    assert!(
        result["findings"]
            .as_array()
            .expect("findings")
            .iter()
            .any(|row| {
                row["code"] == "clip_quaternion_zero" && row["location"] == "clip/walk/channel/0/key/0"
            })
    );
    assert_eq!(std::fs::read(dir.join("model.glb")).expect("source"), bytes);
    let entity = app
        .world_mut()
        .spawn(ClipLintEvidence {
            zero_rotation: true,
            rewrote_source: result["rewrote_source"].as_bool().expect("flag"),
            channel_count: result["channels"].as_array().expect("channels").len() as u64,
        })
        .id();
    let selector = json!(entity.to_bits());
    let condition = json!({"all": [
        {"entity": selector, "component": "ClipLintEvidence", "path": "zero_rotation", "op": "eq", "value": true},
        {"entity": selector, "component": "ClipLintEvidence", "path": "rewrote_source", "op": "eq", "value": false},
        {"entity": selector, "component": "ClipLintEvidence", "path": "channel_count", "op": "eq", "value": 1}
    ]});
    let waited = call(&mut app, "play.wait_until", json!({"condition": condition})).expect("wait_until");
    assert_eq!(waited["satisfied"], true, "{waited}");
    let checked = call(
        &mut app,
        "play.expect",
        json!({"assertions": [{"name": "clip lint evidence", "condition": condition}]}),
    )
    .expect("expect");
    assert_eq!(checked["pass"], true, "{checked}");

    let unknown = call(
        &mut app,
        "asset.clip_lint",
        json!({"path": "model.glb", "settings": {"nope": true}}),
    )
    .expect_err("settings");
    assert_eq!(unknown.data.expect("data")["reason"], "clip_lint_settings");
    let missing = call(&mut app, "asset.clip_lint", json!({})).expect_err("path");
    assert_eq!(missing.data.expect("data")["reason"], "clip_lint_params");
    let oversize = call(&mut app, "asset.clip_lint", json!({"path": "big.glb"})).expect_err("limit");
    assert_eq!(oversize.data.expect("data")["reason"], "content_lint_limit");
    let outside = call(&mut app, "asset.clip_lint", json!({"path": "../model.glb"})).expect_err("boundary");
    assert_eq!(outside.data.expect("data")["reason"], "path_outside_project");
    std::fs::remove_dir_all(&dir).expect("cleanup");
}
