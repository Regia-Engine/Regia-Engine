// SPDX-License-Identifier: MPL-2.0
//! Read-only `asset.clip_lint` adapter (ADR-8549).

use std::path::Path;

use regia_agent::protocol::{self, RpcError};
use regia_agent::req_path;
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_asset_pipeline::clip_lint::{self, ClipLintRequest};
use regia_ecs::prelude::*;
use serde_json::{Value, json};

use crate::export_glb::MethodHandler;

const HINT: &str = "see book/agents/clip-lint.md";

/// Schema and handler installed by the editor, which owns the desktop pipeline dependency.
#[must_use]
pub fn agent_method() -> (MethodSchema, MethodHandler) {
    const PARAMS: &[ParamSchema] = &[
        ParamSchema {
            name: "path",
            kind: "string",
            required: true,
            description: "Project-relative .gltf, .glb, or cooked .fckd path.",
        },
        ParamSchema {
            name: "settings",
            kind: "object",
            required: false,
            description: "Optional delivery, ranges, clips, classes, joint_count, morph_target_count, root_motion, and budgets. Unknown fields are refused.",
        },
        ParamSchema {
            name: "clip",
            kind: "string",
            required: false,
            description: "Planned clip name, or the glTF animation name. Selects the diagnostic. Does not move the clip timeline.",
        },
        ParamSchema {
            name: "channel",
            kind: "integer",
            required: false,
            description: "Channel index in that animation, or track order in a cooked clip. Selects the diagnostic. Does not move the clip timeline.",
        },
    ];
    (
        MethodSchema {
            name: "asset.clip_lint",
            tool: "asset_clip_lint",
            description: "Read-only source and cooked clip lint: split ranges, key sequences, quaternion validity, morph and skeleton compatibility, and importer delivery. Never resamples, retargets, or rewrites. Errors carry data.reason: clip_lint_params, clip_lint_settings, clip_lint_limit, clip_unreadable, content_lint_limit, content_lint_cancelled, content_lint_changed, gltf_unreadable, path_outside_project.",
            params: PARAMS,
            result: "{ ok, path, findings: [{code, location, message}], channels: [{clip, channel, node, property, supported, keys}], work: {channels, keys, findings, allocations}, rewrote_source }",
            mutating: false,
            permission: Permission::Read,
        },
        clip_lint,
    )
}

fn refused(reason: &str, message: impl Into<String>) -> RpcError {
    let mut error = RpcError::new(protocol::INVALID_PARAMS, "F0002", message, HINT);
    if let Some(Value::Object(data)) = error.data.as_mut() {
        data.insert("reason".into(), json!(reason));
    }
    error
}

fn optional_clip(params: &Value) -> Result<Option<String>, RpcError> {
    match params.get("clip") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        Some(_) => Err(refused("clip_lint_params", "`clip` must be a string")),
    }
}

fn optional_channel(params: &Value) -> Result<Option<usize>, RpcError> {
    match params.get("channel") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(number)) => {
            let value = number
                .as_u64()
                .ok_or_else(|| refused("clip_lint_params", "`channel` must be a non-negative integer"))?;
            usize::try_from(value)
                .map(Some)
                .map_err(|_| refused("clip_lint_params", "`channel` does not fit in a channel index"))
        }
        Some(_) => Err(refused("clip_lint_params", "`channel` must be an integer")),
    }
}

fn clip_lint(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let root = req_path::project_root(world);
    let text = params
        .get("path")
        .and_then(Value::as_str)
        .ok_or_else(|| refused("clip_lint_params", "`path` is required"))?;
    let request = match params.get("settings") {
        None | Some(Value::Null) => ClipLintRequest::default(),
        Some(value) => clip_lint::parse_settings(value.clone())
            .map_err(|error| refused(error.code(), error.to_string()))?,
    };
    let settings = request
        .into_settings(optional_clip(params)?, optional_channel(params)?)
        .map_err(|error| refused(error.code(), error.to_string()))?;
    let path = req_path::project_path_in(&root, "path", text)?;
    if !path.is_file() {
        return Err(RpcError::not_found(format!("no file at {text}"), HINT));
    }
    if let Some((reason, message)) = crate::content_lint_jobs::sync_limit_error(&path) {
        return Err(refused(reason, message));
    }
    let report = lint_path(&path, &settings)?;
    let mut answer =
        serde_json::to_value(&report).map_err(|error| refused("clip_unreadable", error.to_string()))?;
    if let Value::Object(fields) = &mut answer {
        fields.insert("ok".into(), json!(true));
        fields.insert("path".into(), json!(text));
    }
    Ok(answer)
}

fn lint_path(
    path: &Path,
    settings: &regia_asset_pipeline::clip_lint::ClipLintSettings,
) -> Result<regia_asset_pipeline::clip_lint::ClipLintReport, RpcError> {
    let cooked = path
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("fckd"));
    if cooked {
        let bytes = regia_agent::confined_fs::read(path)
            .map_err(|error| refused("clip_unreadable", error.to_string()))?;
        clip_lint::lint_cooked_clip(&bytes, settings)
            .map_err(|error| refused(error.code(), error.to_string()))
    } else {
        clip_lint::lint_gltf_clips(path, settings).map_err(|error| refused(error.code(), error.to_string()))
    }
}
