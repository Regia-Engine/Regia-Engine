// SPDX-License-Identifier: MPL-2.0
//! `startup.report` through the agent dispatcher: the ladder fields after a climb, the open-files
//! outcome and the update-check switch; a failed backend pick in the report and in `events.read`.

use regia_agent::protocol::RpcError;
use regia_agent::{LocalReply, call_local};
use regia_app::prelude::*;
use regia_render::startup_ladder::{BackendChoice, StartupLadder, StartupRung};
use serde_json::{Value, json};

fn call(world: &mut World, method: &str, params: Value) -> Result<Value, RpcError> {
    match call_local(world, method, params, Some("startup-report-test")) {
        LocalReply::Done(result) => result,
        LocalReply::Pending(_) => panic!("{method} answers immediately"),
    }
}

#[test]
fn the_report_shows_the_landed_rung_every_attempt_and_the_switches() {
    let dir = regia_test_utils::unique_temp_dir("startup-report");
    let ladder = StartupLadder::for_os("linux", Some(&dir)).with_injected_failures(&[StartupRung::Preferred]);
    ladder
        .climb(Ok::<_, String>)
        .unwrap_or_else(|failure| panic!("{failure}"));
    regia_platform::open_files::raise_at_start();

    let mut world = World::new();
    regia_agent::install_builtin_extensions(&mut world);
    let report = call(&mut world, "startup.report", json!({})).unwrap_or_else(|err| panic!("{err:?}"));
    assert_eq!(report["ladder"], json!(true));
    assert_eq!(report["start"], json!("preferred"));
    assert_eq!(report["rung"], json!("reduced"));
    assert_eq!(report["attempts"][0]["rung"], json!("preferred"));
    assert!(
        report["attempts"][0]["error"]
            .as_str()
            .is_some_and(|e| e.contains("injected"))
    );
    assert_eq!(report["attempts"][1], json!({ "rung": "reduced", "error": null }));
    assert!(
        report["record"]
            .as_str()
            .is_some_and(|p| p.ends_with("gpu-startup-rung"))
    );
    assert_eq!(report["backend_choice"], json!("auto"));
    assert_eq!(report["picked_failure"], Value::Null);
    assert_ne!(report["open_files"]["outcome"], json!("not_run"));
    assert_eq!(report["update_checks_disabled"], json!(false));

    regia_core::update_check::disable();
    let report = call(&mut world, "startup.report", Value::Null).unwrap_or_else(|err| panic!("{err:?}"));
    assert_eq!(report["update_checks_disabled"], json!(true));

    let err = call(&mut world, "startup.report", json!({ "verbose": true })).err();
    let reason = err.and_then(|e| e.data).map(|d| d["reason"].clone());
    assert_eq!(reason, Some(json!("unknown_field")));

    // A failed pick: named in the report with its offer, and one event for an agent to act on.
    // In this test, not one of its own: the report and the failure are process-wide.
    let mut app = App::new();
    app.add_plugins(MinimalPlugins)
        .add_plugins(regia_agent::AgentPlugin);
    app.update();
    let kind = "graphics_backend_failed";
    let of_kind = |app: &mut App| -> Vec<Value> {
        let read = call(app.world_mut(), "events.read", json!({})).unwrap_or_else(|err| panic!("{err:?}"));
        read["records"]
            .as_array()
            .map(|records| records.iter().filter(|r| r["kind"] == kind).cloned().collect())
            .unwrap_or_default()
    };
    assert_eq!(of_kind(&mut app), Vec::<Value>::new());
    let picked = StartupLadder::for_os("windows", Some(&dir))
        .with_backend_choice(BackendChoice::UserPicked(wgpu::Backend::Vulkan))
        .with_injected_failures(&[StartupRung::Preferred])
        .climb(Ok::<_, String>);
    assert!(picked.is_err());
    app.update();
    app.update();
    let failure = json!({
        "backend": "vulkan",
        "error": "failure injected by REGIA_GPU_LADDER_FAIL",
        "offer": "dx12",
    });
    let events = of_kind(&mut app);
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0]["data"], failure);
    let report = call(app.world_mut(), "startup.report", json!({})).unwrap_or_else(|err| panic!("{err:?}"));
    assert_eq!(report["backend_choice"], json!("vulkan"));
    assert_eq!(report["rung"], Value::Null);
    assert_eq!(report["picked_failure"], failure);
}
