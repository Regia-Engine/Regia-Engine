// SPDX-License-Identifier: MPL-2.0
//! CT-32 agent workflow (ADR-8684): an agent starts the content scale proof, waits on its
//! `content_scale` events with `play.wait_until`, checks progress, cancellation and the final
//! report identity with `play.expect`, and reads the same report back read-only. Synchronization
//! uses the job's channel hooks and fixed app updates, never sleeps.

use std::path::{Path, PathBuf};

use regia_agent::{AgentConfig, AgentPermissions, AgentPlugin, AgentSettings, LocalReply, call_local};
use regia_app::prelude::*;
use serde_json::{Value, json};

fn project(tag: &str) -> PathBuf {
    let root = regia_test_utils::unique_temp_dir(&format!("content-scale-{tag}"));
    std::fs::create_dir_all(root.join("assets")).expect("assets");
    root
}

fn edit_app(root: &Path, read_only: bool) -> App {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins);
    app.add_plugins(regia_scene::ScenePlugin);
    app.insert_resource(AgentSettings {
        project_dir: Some(root.to_path_buf()),
    });
    app.add_plugins(AgentPlugin);
    regia_editor::agent_ext::install(app.world_mut());
    app.world_mut()
        .insert_resource(regia_editor::agent_ext::EditorProject {
            root: Some(root.to_path_buf()),
        });
    app.finish_plugins();
    app.update();
    let permissions = if read_only {
        ["read".to_string()].into_iter().collect()
    } else {
        AgentConfig::default().permissions
    };
    app.world_mut().insert_resource(AgentPermissions {
        config: AgentConfig {
            read_only,
            rate_limit_per_second: u32::MAX,
            permissions,
            ..Default::default()
        },
        source: None,
    });
    app
}

fn call(app: &mut App, method: &str, params: Value) -> Result<Value, regia_agent::protocol::RpcError> {
    match call_local(app.world_mut(), method, params, Some("content-scale")) {
        LocalReply::Done(result) => result,
        LocalReply::Pending(_) => panic!("{method} is synchronous"),
    }
}

fn reason(e: &regia_agent::protocol::RpcError) -> String {
    e.data
        .as_ref()
        .and_then(|d| d.get("reason"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

fn wait_until(app: &mut App, condition: &Value) {
    let pending = call_local(
        app.world_mut(),
        "play.wait_until",
        json!({"condition": condition, "timeout_ms": 10_000}),
        None,
    );
    for _ in 0..2 {
        regia_editor::editor_jobs::tick(app.world_mut());
        app.update();
    }
    let response = match pending {
        LocalReply::Pending(receiver) => receiver.try_recv().expect("wait reply after fixed updates"),
        LocalReply::Done(other) => panic!("wait should defer: {other:?}"),
    };
    assert!(response.error.is_none(), "{response:?}");
    assert_eq!(
        response.result.as_ref().unwrap_or(&Value::Null)["satisfied"],
        true,
        "{response:?}"
    );
}

fn expect(app: &mut App, name: &str, condition: &Value) {
    match call_local(
        app.world_mut(),
        "play.expect",
        json!({"assertions": [{"name": name, "condition": condition}]}),
        None,
    ) {
        LocalReply::Done(Ok(value)) => assert_eq!(value["pass"], true, "{value}"),
        LocalReply::Done(Err(e)) => panic!("expect: {e:?}"),
        LocalReply::Pending(_) => panic!("expect answers in the call"),
    }
}

/// Progress events count rows, the done event carries the identity that status and the read-only
/// report method agree on, and the published report is the verified file.
#[test]
fn agents_wait_for_progress_and_the_final_report_identity() {
    let root = project("done");
    let mut app = edit_app(&root, false);
    let idle = call(&mut app, "asset.content_scale_read", json!({})).expect("idle read");
    assert_eq!(idle["code"], "content_scale_idle");
    let done = regia_editor::content_scale_jobs::inject_done(app.world_mut());
    let started = call(
        &mut app,
        "asset.content_scale_start",
        json!({"workloads": ["closure", "terrain", "log"], "sizes": {"closure": 200, "terrain": 1024, "log": 100}}),
    )
    .expect("start");
    assert_eq!(started["rows"], 3);
    let job = started["job"].as_str().expect("job").to_owned();
    let busy = call(&mut app, "asset.content_scale_start", json!({})).expect_err("one job at a time");
    assert_eq!(reason(&busy), "content_scale_busy");
    done.recv().expect("worker stored its report");
    let finished = json!({"all": [
        {"events_contain": {"kind": "content_scale", "contains": "\"done\":3"}},
        {"events_contain": {"kind": "content_scale", "contains": "\"state\":\"done\""}},
    ]});
    wait_until(&mut app, &finished);
    let status = call(&mut app, "asset.content_scale_status", json!({"id": job})).expect("status");
    assert_eq!(status["state"], "done");
    assert_eq!(status["complete"], true, "{status}");
    let identity = status["identity"].as_str().expect("identity").to_owned();
    expect(
        &mut app,
        "the done event names the final report identity",
        &json!({"events_contain": {"kind": "content_scale", "contains": identity}}),
    );
    let read = call(&mut app, "asset.content_scale_read", json!({})).expect("read");
    assert_eq!(read["identity"], identity.as_str());
    assert_eq!(read["report"]["schema"], "regia.content_scale.v1");
    assert_eq!(read["report"]["rows"].as_array().map(Vec::len), Some(3));
    let on_disk = std::fs::read(root.join("build/content-scale/report.json")).expect("published");
    let parsed = regia_asset_pipeline::content_scale::ScaleReport::from_json(&on_disk).expect("verified");
    assert_eq!(parsed.identity, identity);
    assert!(
        !root.join("build/content-scale/scratch").exists(),
        "scratch removed"
    );
    let outside =
        call(&mut app, "asset.content_scale_read", json!({"path": "../x.json"})).expect_err("outside");
    assert_eq!(reason(&outside), "path_outside_project");
    let _ = std::fs::remove_dir_all(&root);
}

/// A cancel before the first row (the job is held at its gate) stops at that boundary: every row
/// is cancelled, the event carries `content_scale_cancelled`, and no row ran.
#[test]
fn agents_see_a_cancellation_at_a_row_boundary() {
    let root = project("cancel");
    let mut app = edit_app(&root, false);
    let gate = regia_editor::content_scale_jobs::inject_gate(app.world_mut());
    let done = regia_editor::content_scale_jobs::inject_done(app.world_mut());
    let started = call(
        &mut app,
        "asset.content_scale_start",
        json!({"workloads": ["closure", "terrain"], "sizes": {"closure": 200, "terrain": 1024}}),
    )
    .expect("start");
    let running = call(&mut app, "asset.content_scale_status", json!({})).expect("status");
    assert_eq!(running["state"], "running");
    assert_eq!(running["done"], 0);
    let requested = call(
        &mut app,
        "asset.content_scale_cancel",
        json!({"id": started["job"]}),
    )
    .expect("cancel");
    assert_eq!(requested["requested"], true);
    gate.send(()).expect("release the worker");
    done.recv().expect("worker stored its report");
    let cancelled =
        json!({"events_contain": {"kind": "content_scale", "contains": "content_scale_cancelled"}});
    wait_until(&mut app, &cancelled);
    expect(&mut app, "the job reports its cancellation", &cancelled);
    let status = call(&mut app, "asset.content_scale_status", json!({})).expect("status");
    assert_eq!(status["state"], "cancelled");
    assert_eq!(status["done"], 0, "{status}");
    assert_eq!(status["complete"], false);
    let idle = call(&mut app, "asset.content_scale_cancel", json!({})).expect("idle cancel");
    assert_eq!(idle["requested"], false);
    let _ = std::fs::remove_dir_all(&root);
}

/// Over-limit plans are never complete, bad parameters are refused, and a read-only session can
/// still read the report.
#[test]
fn limits_params_and_read_only_sessions() {
    let root = project("limits");
    let mut app = edit_app(&root, false);
    for bad in [
        json!({"tier": 3}),
        json!({"workloads": ["nope"]}),
        json!({"sizes": {"closure": 0}}),
        json!({"limits": {"max_widgets": 1}}),
        json!({"bogus": true}),
    ] {
        let e = call(&mut app, "asset.content_scale_start", bad.clone()).expect_err("bad params");
        assert_eq!(reason(&e), "content_scale_params", "{bad}");
    }
    let done = regia_editor::content_scale_jobs::inject_done(app.world_mut());
    call(
        &mut app,
        "asset.content_scale_start",
        json!({"workloads": ["closure"], "sizes": {"closure": 300}, "limits": {"max_elements": 299}}),
    )
    .expect("start");
    done.recv().expect("done");
    let status = call(&mut app, "asset.content_scale_status", json!({})).expect("status");
    assert_eq!(status["complete"], false);
    assert_eq!(status["rows"][0]["status"], "incomplete");
    assert_eq!(status["rows"][0]["code"], "content_scale_limit");
    drop(app);
    let mut viewer = edit_app(&root, true);
    let read = call(&mut viewer, "asset.content_scale_read", json!({})).expect("read-only read");
    assert_eq!(read["complete"], false);
    let _ = std::fs::remove_dir_all(&root);
}
