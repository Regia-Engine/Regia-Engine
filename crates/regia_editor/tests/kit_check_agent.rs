// SPDX-License-Identifier: MPL-2.0
//! `kit.check` over the agent protocol: the job, the dry run and the refusals.

use std::path::Path;
use std::time::Duration;

use regia_agent::protocol::RpcError;
use regia_agent::{AgentConfig, AgentPermissions, LocalReply, call_local};
use regia_app::prelude::*;
use serde_json::{Value, json};

fn call(world: &mut World, method: &str, params: Value) -> Result<Value, RpcError> {
    match call_local(world, method, params, Some("kit-check")) {
        LocalReply::Done(result) => result,
        LocalReply::Pending(_) => panic!("{method} answers at once"),
    }
}

/// A world whose session may only read: the check must not need more.
fn open_world(root: &Path) -> World {
    let mut world = World::new();
    world.insert_resource(regia_agent::AgentSettings {
        project_dir: Some(root.to_path_buf()),
    });
    world.insert_resource(AgentPermissions {
        config: AgentConfig {
            read_only: true,
            permissions: ["read".to_string()].into_iter().collect(),
            ..Default::default()
        },
        source: None,
    });
    regia_editor::agent_ext::install(&mut world);
    world
}

fn png(edge: u32) -> Vec<u8> {
    let mut out = std::io::Cursor::new(Vec::new());
    image::RgbaImage::from_pixel(edge, edge, image::Rgba([90, 120, 30, 255]))
        .write_to(&mut out, image::ImageFormat::Png)
        .expect("png");
    out.into_inner()
}

/// A project with a 32-pixel texture budget and a kit of one good, one broken and one too large file.
fn project(root: &Path) {
    for dir in ["assets", "config", "drop/kit", "drop/empty"] {
        std::fs::create_dir_all(root.join(dir)).expect("dir");
    }
    std::fs::write(root.join("Regia.toml"), "[project]\nname = \"kit\"\n").expect("manifest");
    std::fs::write(
        root.join("config/validation.ron"),
        "(format_version: 1, limits: (max_texture_dimension: 32))",
    )
    .expect("budgets");
    std::fs::write(root.join("drop/kit/good.png"), png(16)).expect("good");
    std::fs::write(root.join("drop/kit/broken.png"), b"not a picture").expect("broken");
    std::fs::write(root.join("drop/kit/large.png"), png(64)).expect("large");
}

fn finished(world: &mut World, job: &Value) -> Value {
    for _ in 0..12_000 {
        let status = call(world, "agent.job_status", json!({ "id": job })).expect("status");
        if status["state"] != "running" {
            return status;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("the kit check did not end");
}

fn row<'a>(report: &'a Value, path: &str) -> &'a Value {
    report["assets"]
        .as_array()
        .and_then(|rows| rows.iter().find(|row| row["path"] == path))
        .unwrap_or_else(|| panic!("no row {path}: {report:#}"))
}

#[test]
fn a_read_only_session_gets_the_report_as_the_job_result() {
    assert!(regia_agent::guide_mentions("kit.check"));
    let root = regia_test_utils::unique_temp_dir("kit-check-agent");
    project(&root);
    let mut world = open_world(&root);

    let started = call(&mut world, "kit.check", json!({ "folder": "drop/kit" })).expect("start");
    assert_eq!(
        (&started["ok"], &started["dry_run"], &started["files"]),
        (&json!(true), &json!(false), &json!(3))
    );
    assert!(
        started["job"]
            .as_str()
            .is_some_and(|job| job.starts_with("kit_check:"))
    );

    let status = finished(&mut world, &started["job"]);
    assert_eq!(status["state"], "done", "{status:#}");
    let report = &status["result"];
    assert_eq!(report["ok"], false, "{report:#}");
    assert_eq!(report["totals"]["files"], 3);
    assert_eq!(row(report, "good.png")["result"], "ok");
    let broken = row(report, "broken.png");
    assert_eq!(broken["result"], "error");
    assert_eq!(broken["errors"].as_array().map(Vec::len), Some(1));
    let large = row(report, "large.png");
    assert_eq!(large["result"], "warning");
    assert_eq!(
        large["limits"],
        json!([{ "limit": "texture_size", "value": 64, "max": 32 }])
    );
    assert!(report.get("scratch").is_none());
    std::fs::remove_dir_all(root).expect("cleanup");
}

#[test]
fn a_dry_run_lists_the_files_and_starts_no_job() {
    let root = regia_test_utils::unique_temp_dir("kit-check-agent-dry");
    project(&root);
    let mut world = open_world(&root);
    let report = call(
        &mut world,
        "kit.check",
        json!({ "folder": "drop/kit", "dry_run": true }),
    )
    .expect("dry run");
    assert_eq!((&report["ok"], &report["dry_run"]), (&json!(true), &json!(true)));
    assert_eq!(report["totals"]["files"], 3);
    assert_eq!(row(&report, "broken.png")["kind"], "texture");
    assert_eq!(row(&report, "broken.png")["result"], Value::Null);
    assert!(report.get("job").is_none());
    let jobs = call(&mut world, "agent.job_status", json!({})).expect("jobs");
    assert_eq!(jobs["jobs"], json!([]));
    std::fs::remove_dir_all(root).expect("cleanup");
}

#[test]
fn a_wrong_folder_or_parameter_is_the_calls_error() {
    let root = regia_test_utils::unique_temp_dir("kit-check-agent-errors");
    project(&root);
    let mut world = open_world(&root);
    for (params, reason) in [
        (json!({ "folder": "drop/none" }), "kit_folder_missing"),
        (json!({ "folder": "drop/empty" }), "kit_folder_empty"),
        (json!({ "folder": "Regia.toml" }), "kit_not_a_folder"),
        (json!({ "folder": "../outside" }), "path_outside_project"),
        (json!({ "folder": "" }), "kit_check_params"),
    ] {
        let error = call(&mut world, "kit.check", params.clone()).expect_err("refused");
        let data = error.data.as_ref().expect("data");
        assert_eq!(data["reason"], reason, "{params}: {error:?}");
        assert!(!error.message.is_empty());
    }
    for params in [
        json!({}),
        json!({ "folder": 3 }),
        json!({ "folder": "drop/kit", "dry_run": "yes" }),
        json!({ "folder": "drop/kit", "strict": true }),
    ] {
        assert!(call(&mut world, "kit.check", params.clone()).is_err(), "{params}");
    }
    let jobs = call(&mut world, "agent.job_status", json!({})).expect("jobs");
    assert_eq!(jobs["jobs"], json!([]), "a refused call starts no job");
    std::fs::remove_dir_all(root).expect("cleanup");
}
