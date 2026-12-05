// SPDX-License-Identifier: MPL-2.0
//! Set and inspect the texture policy through the dispatcher before rendering.

use regia_agent::{AgentPermissions, LocalReply, call_local, protocol::RpcError};
use regia_app::prelude::*;
use regia_render::{RenderPlugin, RenderProfilePreset, RenderSettings, RuntimeRenderer};
use serde_json::{Value, json};

fn call(world: &mut World, method: &str, params: Value) -> Result<Value, RpcError> {
    match call_local(world, method, params, None) {
        LocalReply::Done(result) => result,
        LocalReply::Pending(_) => panic!("{method} deferred"),
    }
}

#[test]
fn agent_changes_and_reads_policy_without_rendering() {
    let mut app = App::new();
    let world = app.world_mut();
    world.insert_resource(AgentPermissions::default());
    let set = "render.set_texture_streaming_policy";
    let get = "render.get_texture_streaming_policy";
    let default_policy = RenderSettings::default().profile.texture_streaming;
    let default = call(world, get, json!({}))
        .unwrap_or_else(|error| panic!("read policy returned JSON-RPC {}: {}", error.code, error.message));
    assert_eq!(default["max_px"], default_policy.max_px);
    assert!(default["effective"].is_null());
    assert!(
        !world.contains_resource::<RenderSettings>(),
        "query inserted settings"
    );
    call(world, set, json!({"eager": false})).expect("set before profile installation");
    assert!(!world.resource::<RenderSettings>().profile.texture_streaming.eager);
    world.insert_resource(RenderSettings::from_profile(RenderProfilePreset::DesktopHigh));
    app.add_plugins((MinimalPlugins, RenderPlugin { headless: true }));
    app.finish_plugins();
    let world = app.world_mut();
    let patch = json!({"eager": false, "budget_mib": 73, "max_px": 128});
    let changed = call(world, set, patch)
        .unwrap_or_else(|error| panic!("set policy returned JSON-RPC {}: {}", error.code, error.message));
    assert_eq!(changed["eager"], false);
    assert_eq!(changed["budget_mib"], 73);
    assert_eq!(changed["max_px"], 128);
    assert_eq!(call(world, get, json!({})).expect("read policy"), changed);
    let policy = world.resource::<RenderSettings>().profile.texture_streaming;
    assert_eq!(policy.initial_max_px, 256);
    assert!(!policy.eager);
    assert_eq!(policy.budget_mib, 73);
    assert_eq!(policy.max_px, 128);

    for value in [json!(-1), json!(4_294_967_296_u64), json!("128")] {
        let error = call(world, set, json!({"eager": true, "max_px": value})).expect_err("bad edge");
        assert_eq!(error.code, regia_agent::protocol::INVALID_PARAMS);
    }
    assert_eq!(
        call(world, get, json!({})).expect("after rejected edits"),
        changed
    );
    let changed = call(world, set, json!({"budget_mib": 0})).expect("partial edit");
    assert_eq!(
        changed,
        json!({"enabled": true, "eager": false, "budget_mib": 0, "max_px": 128, "effective": {"enabled": false, "eager": false, "budget_mib": 0, "max_px": 0}})
    );
    world.run_schedule(Render);
    assert_eq!(world.resource::<RuntimeRenderer>().0.frame_index(), 0);
    let changed = call(world, get, json!({})).expect("after publication");
    assert_eq!(
        changed["effective"],
        json!({"enabled": true, "eager": false, "budget_mib": 0, "max_px": 128})
    );
    world.resource_mut::<AgentPermissions>().config.read_only = true;
    let denied = call(world, set, json!({"eager": true})).expect_err("read-only edit");
    assert_eq!(denied.code, regia_agent::protocol::PERMISSION_DENIED);
    assert_eq!(call(world, get, json!({})).expect("read-only query"), changed);
}
