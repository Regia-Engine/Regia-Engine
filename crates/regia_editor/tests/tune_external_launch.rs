// SPDX-License-Identifier: MPL-2.0
//! External launch of a headless dial host: attach, set, export, refuse a shipped save, stop.
//!
//! The wait is the launcher's condition variable. The hang guard only stops a stuck launch;
//! no assertion reads the wall clock.
#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::time::Duration;

use regia_ecs::prelude::*;
use regia_editor::launch::Launcher;
use serde_json::{Value, json};

/// The hang guard of every wait (never an assertion).
const HANG_GUARD: Duration = Duration::from_secs(120);

fn call(world: &mut World, method: &str, params: Value) -> Result<Value, regia_agent::protocol::RpcError> {
    let (_, handler) = regia_editor::agent_ext::all_methods()
        .into_iter()
        .find(|(schema, _)| schema.name == method)
        .unwrap_or_else(|| panic!("{method} is installed"));
    handler(world, &params)
}

fn code(err: &regia_agent::protocol::RpcError) -> String {
    err.data
        .as_ref()
        .and_then(|data| data.get("code"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

fn project(root: &Path) -> PathBuf {
    let project = root.join("project");
    std::fs::create_dir_all(&project).expect("project");
    std::fs::write(
        project.join("Regia.toml"),
        "[project]\nname = \"Tune\"\nid = \"dev.regia.tunetest\"\nversion = \"0.1.0\"\n",
    )
    .expect("Regia.toml");
    project
}

fn editor_world(project: &Path) -> World {
    let mut app = regia_app::App::new();
    app.add_plugins(regia_scene::ScenePlugin);
    let mut world = std::mem::take(app.world_mut());
    world.insert_resource(regia_editor::agent_ext::EditorProject {
        root: Some(project.to_path_buf()),
    });
    world.insert_resource(Launcher::default());
    world
}

fn status(world: &mut World) -> Value {
    call(world, "editor.launch_status", json!({ "tail": 400 })).expect("launch_status")
}

fn wait_line(world: &World, needle: &str) -> bool {
    world.resource::<Launcher>().wait_for(
        |state| state.tail_contains(needle) || !state.state.is_active(),
        HANG_GUARD,
    )
}

/// Whether `pid` is gone or a zombie.
#[cfg(target_os = "linux")]
fn not_running(pid: u32) -> bool {
    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Err(_) => true,
        Ok(stat) => stat
            .rsplit_once(") ")
            .is_some_and(|(_, rest)| rest.starts_with('Z') || rest.starts_with('X')),
    }
}

#[cfg(not(target_os = "linux"))]
fn not_running(pid: u32) -> bool {
    std::process::Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| !status.success())
}

fn dial_value(list: &Value, id: &str) -> f64 {
    list["dials"]
        .as_array()
        .and_then(|dials| dials.iter().find(|dial| dial["id"] == id))
        .and_then(|dial| dial["value"].as_f64())
        .unwrap_or_else(|| panic!("no {id} in {list}"))
}

#[test]
fn external_launch_sets_a_dial_exports_a_patch_and_stop_ends_the_process() {
    let root = regia_test_utils::unique_temp_dir("tune-external");
    let project = project(&root);
    let mut world = editor_world(&project);
    let host = env!("CARGO_BIN_EXE_tune_dev_host");
    call(
        &mut world,
        "editor.launch_profiles",
        json!({
            "op": "save",
            "profile": {
                "name": "External tune",
                "target": "external",
                "build_profile": "dev",
                "cook": "skip",
                "package": false,
                "device": null,
                "start_level": null,
                "extra_arguments": ["--pin-shipped"],
                "program": host,
                "working_directory": null,
                "environment": []
            }
        }),
    )
    .expect("save profile");

    let started = call(&mut world, "editor.launch", json!({ "profile": "External tune" })).expect("launch");
    let id = started["id"].as_u64().expect("a launch id") as u32;
    assert!(
        wait_line(&world, "tune host ready"),
        "the host did not advertise: {}",
        status(&mut world)
    );

    call(
        &mut world,
        "editor.tune_set",
        json!({ "id": "hover.lift", "value": 40 }),
    )
    .expect("tune_set");
    assert!(
        wait_line(&world, "tune applied"),
        "the host did not commit: {}",
        status(&mut world)
    );

    let list = call(&mut world, "editor.tune_list", json!({})).expect("tune_list");
    assert_eq!(list["tuned"], true, "{list}");
    assert!(
        (dial_value(&list, "hover.lift") - 40.0).abs() < f64::EPSILON,
        "{list}"
    );
    assert_eq!(list["dials"][0]["id"], "hover.lift", "HOVER stays before PILOT");

    let patch = root.join("patch.tune.ron");
    let patch_text = patch.to_str().expect("utf-8 patch path");
    call(&mut world, "editor.tune_export", json!({ "path": patch_text })).expect("export");
    let text = std::fs::read_to_string(&patch).expect("read patch");
    assert!(text.contains("hover.lift"), "{text}");
    assert!(text.contains("40"), "{text}");
    assert!(!text.contains("pilot.sens"), "{text}");

    let saved = root.join("saved.tune.ron");
    let save_err = call(
        &mut world,
        "editor.tune_save",
        json!({ "path": saved.to_str().expect("utf-8 save path") }),
    )
    .expect_err("shipped values are pinned");
    assert_eq!(code(&save_err), "tune_shipped_pinned");
    assert!(!saved.exists(), "a pinned save must not write a file");

    let running = status(&mut world);
    let pid = running["pid"].as_u64().expect("a pid") as u32;
    call(&mut world, "editor.launch_stop", json!({})).expect("stop");
    assert!(not_running(pid), "pid {pid} is still running");
    let agent = regia_editor::launch::agent_dir_in(&project, id);
    assert!(!agent.exists(), "agent dir remains at {}", agent.display());
}

fn game_call(dir: &Path, method: &str, params: Value) -> Result<Value, String> {
    let (endpoint, token) = regia_agent::endpoint::read(dir).map_err(|err| err.to_string())?;
    let mut client =
        regia_agent::client::Client::connect(&endpoint.url, &token).map_err(|err| err.to_string())?;
    client
        .set_read_timeout(Some(Duration::from_secs(60)))
        .map_err(|err| err.to_string())?;
    client.call(method, params).map_err(|err| err.to_string())
}

fn log_line(log: &mut Vec<String>, method: &str, body: &str) {
    let line = format!("{method} {body}");
    eprintln!("{line}");
    log.push(line);
}

/// External launch, dock list and set, in-game panel, A/B record, Keep, then Stop.
///
/// The host has no play-in-editor session. Keep is still called; `tune_not_playing` is the
/// answer when no pie mode is set. The lines are the call log.
#[test]
fn external_launch_lists_sets_opens_the_panel_records_keeps_and_stops() {
    let root = regia_test_utils::unique_temp_dir("tune-owner-path");
    let project = project(&root);
    let mut world = editor_world(&project);
    let host = env!("CARGO_BIN_EXE_tune_dev_host");
    let mut log = Vec::new();
    call(
        &mut world,
        "editor.launch_profiles",
        json!({
            "op": "save",
            "profile": {
                "name": "External tune",
                "target": "external",
                "build_profile": "dev",
                "cook": "skip",
                "package": false,
                "device": null,
                "start_level": null,
                "extra_arguments": ["--pin-shipped"],
                "program": host,
                "working_directory": null,
                "environment": []
            }
        }),
    )
    .expect("save profile");

    let started = call(&mut world, "editor.launch", json!({ "profile": "External tune" })).expect("launch");
    log_line(&mut log, "editor.launch", &started.to_string());
    let id = started["id"].as_u64().expect("a launch id") as u32;
    assert!(
        wait_line(&world, "tune host ready"),
        "the host did not advertise: {}",
        status(&mut world)
    );
    let agent = regia_editor::launch::agent_dir_in(&project, id);

    let listed = call(&mut world, "editor.tune_list", json!({})).expect("tune_list");
    log_line(&mut log, "editor.tune_list", &listed.to_string());
    assert_eq!(dial_value(&listed, "hover.lift"), 10.0, "{listed}");

    let set = call(
        &mut world,
        "editor.tune_set",
        json!({ "id": "hover.lift", "value": 40 }),
    )
    .expect("tune_set");
    log_line(&mut log, "editor.tune_set", &set.to_string());
    assert!(
        wait_line(&world, "tune applied"),
        "the host did not commit: {}",
        status(&mut world)
    );
    let listed = call(&mut world, "editor.tune_list", json!({})).expect("tune_list after set");
    log_line(&mut log, "editor.tune_list", &listed.to_string());
    assert!(
        (dial_value(&listed, "hover.lift") - 40.0).abs() < f64::EPSILON,
        "{listed}"
    );

    let opened = game_call(&agent, "tune.panel_open", json!({})).expect("panel_open");
    log_line(&mut log, "tune.panel_open", &opened.to_string());
    assert_eq!(opened["open"], true, "{opened}");
    let state = game_call(&agent, "tune.panel_state", json!({})).expect("panel_state");
    log_line(&mut log, "tune.panel_state", &state.to_string());
    assert_eq!(state["open"], true, "{state}");
    let recorded = game_call(
        &agent,
        "tune.ab_record",
        json!({ "scenario": "hover-accel", "seconds": 1 }),
    )
    .expect("ab_record");
    log_line(&mut log, "tune.ab_record", &recorded.to_string());
    assert_eq!(recorded["scenario"], "hover-accel", "{recorded}");

    match call(&mut world, "editor.tune_pin_keep", json!({})) {
        Ok(value) => {
            log_line(&mut log, "editor.tune_pin_keep", &value.to_string());
            assert_eq!(value["queued"], true, "{value}");
        }
        Err(err) => {
            log_line(&mut log, "editor.tune_pin_keep", &code(&err));
            assert_eq!(code(&err), "tune_not_playing");
        }
    }

    let running = status(&mut world);
    let pid = running["pid"].as_u64().expect("a pid") as u32;
    let stopped = call(&mut world, "editor.launch_stop", json!({})).expect("stop");
    log_line(&mut log, "editor.launch_stop", &stopped.to_string());
    assert!(not_running(pid), "pid {pid} is still running");
    assert!(!agent.exists(), "agent dir remains at {}", agent.display());
    eprintln!("CALL_LOG_BEGIN");
    for line in &log {
        eprintln!("{line}");
    }
    eprintln!("CALL_LOG_END");
}
