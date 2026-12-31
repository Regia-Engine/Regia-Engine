// SPDX-License-Identifier: MPL-2.0
//! `render.pipeline_manifest`, `render.pipeline_manifest_record`, `render.pipeline_manifest_stop`:
//! the pipeline manifest recorder (`regia_render::pipeline_manifest`, ADR-14654,
//! book/agents/pipeline-manifest.md). `render.pipeline_manifest_replay`: draws a saved manifest's
//! frames on the app's device (`regia_render::pipeline_replay`, ADR-14836).
//!
//! The recorder is process-wide: one session lists every pipeline any renderer creates while it
//! records. A session started here saves to a `.rpman` file under the project, the temp directory
//! or an `output_roots` entry when it stops.

use regia_app::prelude::*;
use regia_render::ReplaySettings;
use regia_render::pipeline_manifest::{
    self as manifest, MANIFEST_EXTENSION, MANIFEST_VERSION, RecordedManifest,
};
use serde_json::{Value, json};

use crate::protocol::{self, RpcError};

/// Entries `render.pipeline_manifest_stop { entries: true }` lists at most.
const MAX_LISTED: usize = 4096;

/// `render.pipeline_manifest {}`: whether a session records, where it saves, its entry and
/// creation counts, whether it knows its device key yet and its usage tags.
#[doc(hidden)]
pub fn status(_world: &mut World, _params: &Value) -> Result<Value, RpcError> {
    let st = manifest::status();
    Ok(json!({
        "recording": st.recording,
        "path": st.path.map(|p| p.display().to_string()),
        "entries": st.entries,
        "creations": st.creations,
        "key_known": st.key_known,
        "tags": st.tags,
        "format_version": MANIFEST_VERSION,
        "extension": MANIFEST_EXTENSION,
    }))
}

/// The `path` parameter: a `.rpman` file under the allowed roots.
fn manifest_path(world: &World, params: &Value) -> Result<std::path::PathBuf, RpcError> {
    let path = match params.get("path") {
        Some(Value::String(path)) => path.as_str(),
        Some(_) => return Err(RpcError::wrong_type("path", "string")),
        None => return Err(RpcError::invalid_params("`path` is required (a .rpman file)")),
    };
    let has_extension = std::path::Path::new(path)
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case(MANIFEST_EXTENSION));
    if !has_extension {
        return Err(RpcError::invalid_params(format!(
            "`path` must end in .{MANIFEST_EXTENSION}: {path:?}"
        )));
    }
    crate::req_path::allowed_path(world, "path", path)
}

/// `render.pipeline_manifest_replay { path }`: loads the manifest at `path` against the app's
/// device and draws its frame recipes on the warm helpers, then queues the replayed renderer for
/// the window's renderer to adopt. A manifest the device cannot use (another device, driver or
/// build; a corrupt file) answers `rejected` and replays nothing; recipes the app's settings
/// cannot draw are counted under `skipped`.
#[doc(hidden)]
pub fn replay(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let full = manifest_path(world, params)?;
    let Some(device) = world.get_resource::<regia_render::RenderDevice>().cloned() else {
        return Err(RpcError::new(
            protocol::UNSUPPORTED,
            "F0011",
            "no render device (render plugin not added or no device opened yet)",
            "add RenderPlugin, or open the device first (RenderDevice::early)",
        ));
    };
    let key = manifest::ManifestKey::for_adapter(&device.adapter.get_info());
    let loaded = manifest::load_file(&full, Some(&key));
    let settings = world
        .get_resource::<regia_render::RenderSettings>()
        .map_or_else(ReplaySettings::default, ReplaySettings::for_render_settings);
    let mut report = regia_render::replay_pipeline_manifest_with(&device, &loaded.manifest, &settings);
    let handed = world
        .get_resource::<regia_render::PipelineWarmQueue>()
        .is_some_and(|queue| report.hand_to(queue));
    let skipped: serde_json::Map<String, Value> = report
        .skipped_by_code()
        .into_iter()
        .map(|(code, n)| (code.to_owned(), json!(n)))
        .collect();
    Ok(json!({
        "path": full.display().to_string(),
        "rejected": loaded.rejected.as_ref().map(|r| json!({ "code": r.code(), "message": r.to_string() })),
        "entries": report.entries,
        "recipes": report.recipes,
        "replayed": report.replayed,
        "skipped": skipped,
        "pipelines_created": report.pipelines_created,
        "ms": report.ms,
        "handed": handed,
    }))
}

/// `render.pipeline_manifest_record { path, tags?, misses_only? }`: starts a session that saves to
/// `path` (a `.rpman` file) when it stops. A session already recording is stopped and saved first;
/// `replaced` reports it. The device key comes from the next frame the main view renders.
#[doc(hidden)]
pub fn record(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let full = manifest_path(world, params)?;
    let tags = match params.get("tags") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => items
            .iter()
            .map(|t| t.as_str().map(str::to_owned))
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| RpcError::wrong_type("tags", "array of strings"))?,
        Some(_) => return Err(RpcError::wrong_type("tags", "array of strings")),
    };
    match params.get("misses_only") {
        None | Some(Value::Null | Value::Bool(false)) => {}
        Some(Value::Bool(true)) => {
            // Recording only the pipelines a replay missed needs the replay itself.
            return Err(RpcError::new(
                protocol::UNSUPPORTED,
                "F0011",
                "misses_only (record only what a replay missed) is not supported yet",
                "record without misses_only",
            ));
        }
        Some(_) => return Err(RpcError::wrong_type("misses_only", "boolean")),
    }
    let replaced = manifest::start(None, Some(full.clone()));
    manifest::set_tags(&tags);
    let replaced = replaced.map(|prev| finished_json(&prev, false));
    Ok(json!({
        "recording": true,
        "path": full.display().to_string(),
        "tags": manifest::status().tags,
        "replaced": replaced,
    }))
}

/// `render.pipeline_manifest_stop { entries? }`: ends the session and saves it to its path;
/// answers the counts, the bytes written and, with `entries: true`, the entries themselves.
/// `stopped` is false when no session recorded.
#[doc(hidden)]
pub fn stop(_world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let list = match params.get("entries") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => return Err(RpcError::wrong_type("entries", "boolean")),
    };
    let Some(recorded) = manifest::take() else {
        return Ok(json!({ "stopped": false }));
    };
    let mut value = finished_json(&recorded, list);
    value["stopped"] = json!(true);
    Ok(value)
}

/// A finished session: saved to its path, with its counts, the save result and optionally its
/// entries (at most [`MAX_LISTED`]).
fn finished_json(recorded: &RecordedManifest, list: bool) -> Value {
    let (saved_bytes, save_error) = match recorded.save() {
        Ok(bytes) => (bytes, None),
        Err(err) => (None, Some(err.to_string())),
    };
    let m = &recorded.manifest;
    let mut value = json!({
        "path": recorded.path.as_ref().map(|p| p.display().to_string()),
        "entries": m.entries.len(),
        "creations": m.creations(),
        "saved_bytes": saved_bytes,
        "save_error": save_error,
        // Every key field, as the file stores it, so any `key_mismatch` field can be compared.
        "key": serde_json::to_value(&m.key).unwrap_or(Value::Null),
    });
    if list {
        value["list"] = Value::Array(
            m.entries
                .iter()
                .take(MAX_LISTED)
                .map(|e| {
                    json!({
                        "kind": e.kind,
                        "key": e.key,
                        "site": e.site,
                        "desc": e.desc,
                        "tags": e.tags,
                        "created": e.created,
                        "first_frame": e.first_frame,
                        "last_frame": e.last_frame,
                    })
                })
                .collect(),
        );
        value["truncated"] = json!(m.entries.len() > MAX_LISTED);
    }
    value
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;

    fn code(err: &RpcError) -> &str {
        err.data.as_ref().and_then(|d| d["code"].as_str()).unwrap_or("")
    }

    #[test]
    fn record_status_and_stop_round_the_session() {
        let dir = regia_test_utils::TempDir::new("pipeline-manifest-agent");
        let mut world = World::new();
        world.insert_resource(crate::AgentSettings {
            project_dir: Some(dir.to_path_buf()),
        });

        let bad = record(&mut world, &json!({ "path": "first.ron" })).unwrap_err();
        assert_eq!(code(&bad), "F0002");
        let unsupported = record(&mut world, &json!({ "path": "a.rpman", "misses_only": true })).unwrap_err();
        assert_eq!(code(&unsupported), "F0011");
        let outside = record(&mut world, &json!({ "path": "../out.rpman" })).unwrap_err();
        assert_eq!(code(&outside), "F0002");

        let started = record(
            &mut world,
            &json!({ "path": "first.rpman", "tags": ["menu", "menu"] }),
        )
        .unwrap();
        assert_eq!(started["recording"], json!(true));
        assert_eq!(started["tags"], json!(["menu"]));
        let st = status(&mut world, &json!({})).unwrap();
        assert_eq!(st["recording"], json!(true));
        assert_eq!(st["format_version"], json!(MANIFEST_VERSION));

        let second = record(&mut world, &json!({ "path": "second.rpman" })).unwrap();
        assert!(second["replaced"]["saved_bytes"].as_u64().is_some_and(|b| b > 0));
        assert!(dir.join("first.rpman").is_file());

        let stopped = stop(&mut world, &json!({ "entries": true })).unwrap();
        assert_eq!(stopped["stopped"], json!(true));
        assert!(stopped["list"].is_array());
        assert!(dir.join("second.rpman").is_file());
        // Every key field is answered, so a `key_mismatch` on any of them can be read back.
        let fields = |v: &Value| v.as_object().map(|o| o.keys().cloned().collect::<Vec<_>>());
        let every = serde_json::to_value(regia_render::pipeline_manifest::ManifestKey::default()).unwrap();
        assert_eq!(fields(&stopped["key"]), fields(&every));
        assert_eq!(stop(&mut world, &json!({})).unwrap()["stopped"], json!(false));
        assert_eq!(status(&mut world, &json!({})).unwrap()["recording"], json!(false));
    }

    #[test]
    fn replay_checks_its_path_and_needs_a_device() {
        let dir = regia_test_utils::TempDir::new("pipeline-manifest-agent-replay");
        let mut world = World::new();
        world.insert_resource(crate::AgentSettings {
            project_dir: Some(dir.to_path_buf()),
        });
        assert_eq!(code(&replay(&mut world, &json!({})).unwrap_err()), "F0002");
        assert_eq!(
            code(&replay(&mut world, &json!({ "path": 3 })).unwrap_err()),
            "F0002"
        );
        assert_eq!(
            code(&replay(&mut world, &json!({ "path": "a.ron" })).unwrap_err()),
            "F0002"
        );
        assert_eq!(
            code(&replay(&mut world, &json!({ "path": "../a.rpman" })).unwrap_err()),
            "F0002"
        );
        // A valid path without a render device: nothing to replay on.
        assert_eq!(
            code(&replay(&mut world, &json!({ "path": "a.rpman" })).unwrap_err()),
            "F0011"
        );
    }
}
