// SPDX-License-Identifier: MPL-2.0
//! Playtest telemetry on the agent protocol (ADR-16174; `book/agents/net-playtest-telemetry.md`):
//! `net.telemetry_start`, `net.telemetry_stop`, `net.telemetry_flush` and `net.telemetry_status`
//! drive the process's `regia_net::playtest::PlaytestControl` (a dedicated server host inserts
//! one; a game can insert its own for a relay or client recorder), and `net.telemetry_summary`
//! reads a folder of `.rgnt` files the way `regia net telemetry-summary` does.
//!
//! The recorder writes local files only, inside the project. Codes: `telemetry_bad_params`,
//! `telemetry_no_recorder`, `telemetry_not_running`, `telemetry_folder_unreadable`, plus
//! `path_outside_project` for a folder outside the project.

use regia_app::prelude::*;
use regia_net::playtest::{PlaytestControl, RecorderStatus, RingConfig, summarize_dir};
use serde_json::{Value, json};

use crate::protocol::{INVALID_PARAMS, NOT_FOUND, RpcError, UNSUPPORTED};

/// The folder a recorder writes into when `folder` is not given.
pub const DEFAULT_TELEMETRY_DIR: &str = "saved/playtest";

/// Largest `max_file_kb` accepted (64 MiB per file).
const MAX_FILE_KB: u64 = 64 * 1024;
/// Largest `max_files` accepted.
const MAX_FILES: u64 = 1024;

fn bad_params(message: String) -> RpcError {
    RpcError::new(
        INVALID_PARAMS,
        "telemetry_bad_params",
        message,
        "see book/agents/net-playtest-telemetry.md for the parameters",
    )
}

fn no_recorder() -> RpcError {
    RpcError::new(
        UNSUPPORTED,
        "telemetry_no_recorder",
        "this process has no playtest recorder (no PlaytestControl resource)".to_owned(),
        "a dedicated server host has one; a game inserts regia_net::playtest::PlaytestControl for a relay or client",
    )
}

fn not_running(method: &str) -> RpcError {
    RpcError::new(
        NOT_FOUND,
        "telemetry_not_running",
        format!("{method}: no recorder runs"),
        "start one with net.telemetry_start",
    )
}

fn control(world: &World) -> Result<PlaytestControl, RpcError> {
    world
        .get_resource::<PlaytestControl>()
        .cloned()
        .ok_or_else(no_recorder)
}

/// Refuses keys other than `allowed` and anything but an object or null.
fn check_keys(method: &str, params: &Value, allowed: &[&str]) -> Result<(), RpcError> {
    match params {
        Value::Null => Ok(()),
        Value::Object(map) => match map.keys().find(|k| !allowed.contains(&k.as_str())) {
            Some(key) => Err(bad_params(format!("{method}: unknown parameter `{key}`"))),
            None => Ok(()),
        },
        _ => Err(bad_params(format!("{method} takes an object"))),
    }
}

fn opt_u64(method: &str, params: &Value, key: &str, min: u64, max: u64) -> Result<Option<u64>, RpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => match v.as_u64() {
            Some(n) if (min..=max).contains(&n) => Ok(Some(n)),
            _ => Err(bad_params(format!(
                "{method}: `{key}` must be an integer from {min} to {max}"
            ))),
        },
    }
}

fn opt_text<'a>(method: &str, params: &'a Value, key: &str) -> Result<Option<&'a str>, RpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if !s.is_empty() => Ok(Some(s.as_str())),
        Some(_) => Err(bad_params(format!(
            "{method}: `{key}` must be a non-empty string"
        ))),
    }
}

fn status_json(status: Option<&RecorderStatus>) -> Value {
    status.map_or(Value::Null, |s| serde_json::to_value(s).unwrap_or(Value::Null))
}

/// `net.telemetry_start {folder?, label?, max_file_kb?, max_files?}`: starts the recorder (a
/// running one is closed first) writing into a project folder.
#[doc(hidden)]
pub fn start(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    const M: &str = "net.telemetry_start";
    check_keys(M, params, &["folder", "label", "max_file_kb", "max_files"])?;
    let folder = opt_text(M, params, "folder")?
        .unwrap_or(DEFAULT_TELEMETRY_DIR)
        .to_owned();
    let label = opt_text(M, params, "label")?.map(regia_net::playtest::clip_note);
    let max_file_kb = opt_u64(M, params, "max_file_kb", 4, MAX_FILE_KB)?;
    let max_files = opt_u64(M, params, "max_files", 1, MAX_FILES)?;
    let control = control(world)?;
    let path = crate::req_path::project_path(world, "folder", &folder)?;
    let mut config = RingConfig::new(path);
    if let Some(label) = label {
        config.label = label;
    }
    if let Some(kb) = max_file_kb {
        config.max_file_bytes = kb * 1024;
    }
    if let Some(n) = max_files {
        config.max_files = u32::try_from(n).unwrap_or(u32::MAX);
    }
    let max_run_bytes = config.max_run_bytes();
    let status = control.start(config);
    Ok(json!({
        "folder": folder,
        "role": control.role().name(),
        "max_run_bytes": max_run_bytes,
        "status": status_json(Some(&status)),
    }))
}

/// `net.telemetry_stop {}`: stops the recorder and closes its file.
#[doc(hidden)]
pub fn stop(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    const M: &str = "net.telemetry_stop";
    check_keys(M, params, &[])?;
    let control = control(world)?;
    let stopped = control.stop();
    Ok(json!({ "stopped": stopped.is_some(), "status": status_json(stopped.as_ref()) }))
}

/// `net.telemetry_flush {}`: pushes the running recorder's bytes to disk.
#[doc(hidden)]
pub fn flush(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    const M: &str = "net.telemetry_flush";
    check_keys(M, params, &[])?;
    let control = control(world)?;
    let status = control.flush().ok_or_else(|| not_running(M))?;
    Ok(json!({ "status": status_json(Some(&status)) }))
}

/// `net.telemetry_status {}`: whether a recorder runs, its status and the last stopped run's.
#[doc(hidden)]
pub fn status(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    const M: &str = "net.telemetry_status";
    check_keys(M, params, &[])?;
    let control = control(world)?;
    let status = control.status();
    Ok(json!({
        "running": status.is_some(),
        "role": control.role().name(),
        "status": status_json(status.as_ref()),
        "last_stopped": status_json(control.last_stopped().as_ref()),
    }))
}

/// `net.telemetry_summary {folder?}`: the summary of every `.rgnt` file under a project folder,
/// as JSON and as the text table.
#[doc(hidden)]
pub fn summary(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    const M: &str = "net.telemetry_summary";
    check_keys(M, params, &["folder"])?;
    let folder = opt_text(M, params, "folder")?
        .unwrap_or(DEFAULT_TELEMETRY_DIR)
        .to_owned();
    let path = crate::req_path::project_path(world, "folder", &folder)?;
    let summary = summarize_dir(&path).map_err(|e| {
        RpcError::new(
            NOT_FOUND,
            e.code(),
            e.to_string(),
            "pass the project-relative folder the recorder wrote (net.telemetry_status names it)",
        )
    })?;
    let table = summary.to_table();
    Ok(json!({
        "folder": folder,
        "summary": serde_json::to_value(&summary).unwrap_or(Value::Null),
        "table": table,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn code(r: Result<Value, RpcError>) -> Option<String> {
        r.err()
            .and_then(|e| e.data)
            .and_then(|d| d["code"].as_str().map(str::to_owned))
    }

    fn world_with_control(root: &std::path::Path) -> World {
        let mut world = World::new();
        world.insert_resource(PlaytestControl::new(regia_net::playtest::Role::Server));
        world.insert_resource(crate::AgentSettings {
            project_dir: Some(root.to_path_buf()),
        });
        world
    }

    #[test]
    fn start_status_flush_stop_and_summary_round_trip() {
        let root = regia_test_utils::unique_temp_dir("agent-telemetry");
        let mut world = world_with_control(&root);
        let started = start(&mut world, &json!({ "folder": "saved/pt", "label": "soak" }));
        let started = started.unwrap_or_else(|e| panic!("start: {e:?}"));
        assert_eq!(started["role"], "server");
        let st = status(&mut world, &json!({})).unwrap_or_else(|e| panic!("status: {e:?}"));
        assert_eq!(st["running"], true);
        // The ring creates its file at the first record, so write one.
        let control = world.resource::<PlaytestControl>();
        assert!(control.mark("wave 1"));
        assert_eq!(control.with(1_000, |_| ()), Some(()));
        assert!(flush(&mut world, &Value::Null).is_ok());
        let stopped = stop(&mut world, &json!({})).unwrap_or_else(|e| panic!("stop: {e:?}"));
        assert_eq!(stopped["stopped"], true);
        assert_eq!(
            code(flush(&mut world, &json!({}))).as_deref(),
            Some("telemetry_not_running")
        );
        let sum = summary(&mut world, &json!({ "folder": "saved/pt" }))
            .unwrap_or_else(|e| panic!("summary: {e:?}"));
        assert_eq!(sum["summary"]["runs"].as_array().map(Vec::len), Some(1));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn errors_carry_their_codes() {
        let root = regia_test_utils::unique_temp_dir("agent-telemetry-err");
        let mut bare = World::new();
        bare.insert_resource(crate::AgentSettings {
            project_dir: Some(root.clone()),
        });
        assert_eq!(
            code(start(&mut bare, &json!({}))).as_deref(),
            Some("telemetry_no_recorder")
        );
        let mut world = world_with_control(&root);
        assert_eq!(
            code(start(&mut world, &json!({ "max_files": 0 }))).as_deref(),
            Some("telemetry_bad_params")
        );
        assert_eq!(
            code(start(&mut world, &json!({ "bogus": 1 }))).as_deref(),
            Some("telemetry_bad_params")
        );
        assert_eq!(
            code(summary(&mut world, &json!({ "folder": "nope" }))).as_deref(),
            Some("telemetry_folder_unreadable")
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
