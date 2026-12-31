// SPDX-License-Identifier: MPL-2.0
//! `world.horizon_status` and `world.horizon_rebake` through the dispatcher.

use regia_agent::protocol::RpcError;
use regia_agent::{AgentConfig, AgentPermissions, AgentPlugin, AgentSettings, LocalReply, call_local};
use regia_app::prelude::*;
use regia_terrain::HorizonRuntime;
use serde_json::{Value, json};

fn code_of(error: &RpcError) -> String {
    error
        .data
        .as_ref()
        .and_then(|data| data.get("code"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

fn call(app: &mut App, method: &str, params: Value) -> Result<Result<Value, RpcError>, String> {
    match call_local(app.world_mut(), method, params, None) {
        LocalReply::Done(result) => Ok(result),
        LocalReply::Pending(_) => Err(format!("{method} deferred")),
    }
}

fn app(with_runtime: bool) -> App {
    let project = regia_test_utils::unique_temp_dir("horizon_backdrop_dispatch");
    let mut app = App::new();
    app.add_plugins((MinimalPlugins, AgentPlugin))
        .insert_resource(AgentSettings {
            project_dir: Some(project),
        });
    app.finish_plugins();
    app.insert_resource(AgentPermissions {
        config: AgentConfig {
            rate_limit_per_second: u32::MAX,
            heavy_rate_limit_per_second: u32::MAX,
            ..AgentConfig::default()
        },
        source: None,
    });
    if with_runtime {
        let mut runtime = HorizonRuntime::default();
        let mut settings = runtime.baker().settings();
        settings.columns = 4;
        settings.rows = 2;
        settings.rays_per_step = 64;
        runtime.baker_mut().set_settings(settings);
        app.insert_resource(runtime);
    }
    app
}

#[test]
fn horizon_status_and_rebake_round_trip() -> Result<(), String> {
    let mut absent = app(false);
    let status = call(&mut absent, "world.horizon_status", json!({}))?.map_err(|err| code_of(&err))?;
    assert_eq!(status["enabled"], false);
    assert_eq!(status["state"], "absent");
    assert!(status.get("radius_m").is_some());
    assert!(status.get("seam_band_m").is_some());
    let missing = call(&mut absent, "world.horizon_rebake", json!({}))?;
    let Err(missing) = missing else {
        return Err("rebake without a runtime returned Ok".into());
    };
    assert_eq!(code_of(&missing), "F0003");

    let mut app = app(true);
    let idle = call(&mut app, "world.horizon_status", json!({}))?.map_err(|err| code_of(&err))?;
    assert_eq!(idle["enabled"], true);
    assert_eq!(idle["state"], "idle");
    assert_eq!(idle["tier"], "Medium");
    assert_eq!(idle["generation"], 0);
    assert_eq!(idle["columns"], 4);
    assert_eq!(idle["rows"], 2);

    let bad = call(&mut app, "world.horizon_rebake", json!({ "camera": "no" }))?;
    let Err(bad) = bad else {
        return Err("a string camera returned Ok".into());
    };
    assert_eq!(code_of(&bad), "F0002");
    let short = call(&mut app, "world.horizon_rebake", json!({ "camera": [1.0, 2.0] }))?;
    let Err(short) = short else {
        return Err("a short camera returned Ok".into());
    };
    assert_eq!(code_of(&short), "F0002");

    let unknown = call(
        &mut app,
        "world.horizon_rebake",
        json!({ "camera": [0.0, 8.0, 0.0], "unused": true }),
    )?;
    let Err(unknown) = unknown else {
        return Err("an unknown key returned Ok".into());
    };
    assert_eq!(code_of(&unknown), "F0002");

    let baked = call(
        &mut app,
        "world.horizon_rebake",
        json!({ "camera": [0.0, 8.0, 0.0] }),
    )?
    .map_err(|err| code_of(&err))?;
    assert_eq!(baked["generation"], 1);
    assert_eq!(baked["state"], "ready");

    let shown = call(&mut app, "world.horizon_status", json!({}))?.map_err(|err| code_of(&err))?;
    assert_eq!(shown["state"], "ready");
    assert_eq!(shown["generation"], 1);
    assert_eq!(shown["baked_texels"], 8);
    Ok(())
}
