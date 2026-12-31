// SPDX-License-Identifier: MPL-2.0
//! Headless beach-lab scenarios through the agent dispatcher, including wait_until and expect.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use regia::prelude::*;
use regia_agent::{AgentPlugin, AgentSettings, LocalReply, call_local, protocol::RpcError};
use regia_terrain::TerrainPlugin;
use serde_json::{Value, json};

fn call(app: &mut App, method: &str, params: Value) -> Result<Value, RpcError> {
    let reply = call_local(app.world_mut(), method, params, Some("beach-lab-test"));
    match reply {
        LocalReply::Done(result) => result,
        LocalReply::Pending(pending) => {
            for _ in 0..8 {
                if let Ok(response) = pending.try_recv() {
                    if let Some(error) = response.error {
                        return Err(error);
                    }
                    return Ok(response.result.unwrap_or(Value::Null));
                }
                app.update();
            }
            panic!("{method} did not answer within fixed app steps");
        }
    }
}

#[test]
fn beach_lab_scenarios_answer_expect_and_wait_until() {
    let project = regia_test_utils::unique_temp_dir("beach_lab_agent");
    let mut app = App::new();
    app.add_plugins((MinimalPlugins, TerrainPlugin, AgentPlugin))
        .insert_resource(AgentSettings {
            project_dir: Some(project),
        });

    let loaded = call(&mut app, "beach_lab.load", json!({})).expect("load");
    assert_eq!(loaded["driftwood"], 6);
    assert_eq!(loaded["pebbles"], 12);
    assert_eq!(loaded["sea_density"], 1025.0);

    let missing = call(&mut app, "beach_lab.pebble_cost", json!({})).expect_err("missing count");
    let code = missing
        .data
        .as_ref()
        .and_then(|data| data.get("code"))
        .and_then(Value::as_str);
    assert_eq!(code, Some("beach_lab_bad_count"));

    let flood = call(&mut app, "beach_lab.crater_flood", json!({})).expect("flood");
    assert_eq!(flood["flooded"], true, "{flood}");
    assert!(flood["depth_m"].as_f64().unwrap_or(0.0) > 0.25);
    assert!(flood["rel_error"].as_f64().unwrap_or(1.0) < 1.0e-4);

    let wood = call(&mut app, "beach_lab.driftwood", json!({})).expect("driftwood");
    assert_eq!(wood["floats"], true, "{wood}");
    assert_eq!(wood["rolled"], true, "{wood}");

    let pebbles = call(
        &mut app,
        "beach_lab.pebble_cost",
        json!({ "count": 100, "steps": 4 }),
    )
    .expect("pebbles");
    assert_eq!(pebbles["ready"], true, "{pebbles}");
    assert_eq!(pebbles["asleep_at_spawn"], 100);
    assert_eq!(pebbles["awake_after_impulse"], 100);
    let p50 = pebbles["p50_ms"].as_f64().expect("p50");
    let p95 = pebbles["p95_ms"].as_f64().expect("p95");
    assert!(p50.is_finite() && p95.is_finite() && p95 >= p50);

    let expected = call(
        &mut app,
        "play.expect",
        json!({
            "assertions": [
                {"name": "loaded", "condition": {"resource": "BeachLab", "path": "loaded", "op": "eq", "value": true}},
                {"name": "flooded", "condition": {"resource": "BeachLab", "path": "crater_flooded", "op": "eq", "value": true}},
                {"name": "depth", "condition": {"resource": "BeachLab", "path": "crater_depth_m", "op": "gt", "value": 0.25}},
                {"name": "volume", "condition": {"resource": "BeachLab", "path": "crater_rel_error", "op": "lt", "value": 0.0001}},
                {"name": "floats", "condition": {"resource": "BeachLab", "path": "driftwood_floats", "op": "eq", "value": true}},
                {"name": "rolled", "condition": {"resource": "BeachLab", "path": "driftwood_rolled", "op": "eq", "value": true}},
                {"name": "pebbles", "condition": {"resource": "BeachLab", "path": "pebble_ready", "op": "eq", "value": true}}
            ]
        }),
    )
    .expect("expect");
    assert_eq!(expected["pass"], true, "{expected}");

    let waited = call(
        &mut app,
        "play.wait_until",
        json!({
            "timeout_ms": 5000,
            "condition": {"resource": "BeachLab", "path": "crater_flooded", "op": "eq", "value": true}
        }),
    )
    .expect("wait");
    assert_eq!(waited["satisfied"], true, "{waited}");
}
