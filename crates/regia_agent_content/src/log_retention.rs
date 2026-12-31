// SPDX-License-Identifier: MPL-2.0
//! Peer-log retention methods (ADR-8552).
//!
//! `logs.retention_status`, `logs.retention_inspect` and `logs.retention_prune_preview` are
//! read-only. `logs.retention_prune` deletes eligible sessions and needs `edit_scene`.
//! The editor dispatches these same methods; there is no `editor.*` retention method.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use regia_ecs::prelude::World;
use serde_json::{Value, json};

use regia_core::log::session::{
    RetentionPolicy, effective_policy, inspect_sessions, prune, prune_preview as preview_root,
    retention_status,
};

use crate::protocol::{self, RpcError};

fn retention_error(code: &str, message: impl Into<String>, hint: impl Into<String>) -> RpcError {
    let jsonrpc = match code {
        "retention_io" => protocol::INTERNAL_ERROR,
        "retention_not_owned" => protocol::NOT_FOUND,
        _ => protocol::INVALID_PARAMS,
    };
    RpcError::new(jsonrpc, code, message, hint)
}

/// The `root` of a request, under the project, the temp directory or an output root: the methods
/// list what is there, and `logs.retention_prune` deletes from it.
fn root_dir(world: &World, params: &Value) -> Result<PathBuf, RpcError> {
    let Some(value) = params.get("root") else {
        return Err(retention_error(
            "retention_root",
            "`root` is required",
            "pass the peer-log directory",
        ));
    };
    let Some(text) = value.as_str() else {
        return Err(RpcError::wrong_type("root", "string"));
    };
    if text.is_empty() {
        return Err(retention_error(
            "retention_root",
            "`root` is empty",
            "pass the peer-log directory",
        ));
    }
    let path = crate::req_path::allowed_path(world, "root", text)?;
    match std::fs::metadata(&path) {
        Ok(meta) if meta.is_dir() => Ok(path),
        Ok(_) => Err(retention_error(
            "retention_root",
            format!("{} is not a directory", path.display()),
            "pass the peer-log directory",
        )),
        Err(error) if error.kind() == ErrorKind::NotFound => Err(retention_error(
            "retention_root",
            format!("{} does not exist", path.display()),
            "create the log root before asking for its retention status",
        )),
        Err(error) => Err(retention_error(
            "retention_io",
            error.to_string(),
            "check that the log root is readable",
        )),
    }
}

fn session_filter(params: &Value) -> Result<Option<&str>, RpcError> {
    match params.get("session") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.as_str())),
        Some(_) => Err(RpcError::wrong_type("session", "string")),
    }
}

fn io_error(error: std::io::Error) -> RpcError {
    retention_error(
        "retention_io",
        error.to_string(),
        "check that the log root is readable and that log-retention.project.ron and log-retention.host.ron are valid RON",
    )
}

fn incomplete(visited: u64) -> RpcError {
    retention_error(
        "scan_incomplete",
        format!("recovery scan stopped after {visited} directory entries"),
        "raise max_scan_entries or move unrelated files out of the log root; nothing was deleted",
    )
}

fn json_value(value: impl serde::Serialize) -> Result<Value, RpcError> {
    serde_json::to_value(value).map_err(|error| {
        retention_error(
            "retention_io",
            error.to_string(),
            "the retention report could not be encoded",
        )
    })
}

/// Caps and census for `root`. Project then host RON overlays win over the defaults.
#[doc(hidden)]
pub fn status(world: &World, params: &Value) -> Result<Value, RpcError> {
    let root = root_dir(world, params)?;
    let report = retention_status(&root, RetentionPolicy::default()).map_err(io_error)?;
    if !report.scan_complete {
        return Err(incomplete(report.entries_visited));
    }
    json_value(report)
}

/// Owned sessions under `root`. `session` matches a directory name or a session id.
#[doc(hidden)]
pub fn inspect(world: &World, params: &Value) -> Result<Value, RpcError> {
    let root = root_dir(world, params)?;
    let filter = session_filter(params)?;
    let census = retention_status(&root, RetentionPolicy::default()).map_err(io_error)?;
    if !census.scan_complete {
        return Err(incomplete(census.entries_visited));
    }
    let (policy, _) = effective_policy(&root, RetentionPolicy::default()).map_err(io_error)?;
    let rows = inspect_sessions(&root, filter, &policy).map_err(io_error)?;
    if filter.is_some() && rows.is_empty() {
        return Err(retention_error(
            "retention_not_owned",
            "session is not an owned peer-log directory",
            "pass a session id or a <session>-peer<id> directory this logger published",
        ));
    }
    Ok(json!({ "sessions": rows }))
}

/// The sessions [`prune_method`] would remove. Deletes nothing.
#[doc(hidden)]
pub fn prune_preview(world: &World, params: &Value) -> Result<Value, RpcError> {
    let root = root_dir(world, params)?;
    let _ = session_filter(params)?;
    report_prune(&root, false)
}

/// Deletes eligible sessions. Preserved evidence that still exceeds the cap is `retention_refused`.
#[doc(hidden)]
pub fn prune_method(world: &World, params: &Value) -> Result<Value, RpcError> {
    let root = root_dir(world, params)?;
    let _ = session_filter(params)?;
    report_prune(&root, true)
}

fn report_prune(root: &Path, apply: bool) -> Result<Value, RpcError> {
    let (policy, _) = effective_policy(root, RetentionPolicy::default()).map_err(io_error)?;
    let report = if apply {
        prune(root, policy)
    } else {
        preview_root(root, policy)
    }
    .map_err(io_error)?;
    if !report.scan_complete {
        return Err(incomplete(report.entries_visited));
    }
    if apply && report.refused {
        return Err(retention_error(
            "retention_refused",
            format!(
                "preserved evidence still exceeds the cap after {} eligible deletes",
                report.deleted
            ),
            "raise max_sessions or max_total_bytes, or move unclean evidence; live leases and unclean sessions were not deleted",
        ));
    }
    json_value(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::path_testing as testing;

    /// `root` names a directory the engine lists and deletes from, so it is confined.
    #[test]
    fn a_log_root_outside_the_project_is_refused_by_every_method() {
        let root = regia_test_utils::unique_temp_dir("retention-outside");
        let mut world = testing::project_world(&root);
        // A file, not a directory: even an unchecked prune finds nothing to delete there.
        let outside = testing::outside_file();
        for method in [
            "logs.retention_status",
            "logs.retention_inspect",
            "logs.retention_prune_preview",
            "logs.retention_prune",
        ] {
            let crate::LocalReply::Done(answer) =
                crate::call_local(&mut world, method, json!({ "root": outside }), None)
            else {
                panic!("{method} answers at once");
            };
            let error = answer.expect_err(method);
            assert_eq!(
                testing::reason(&error),
                "path_outside_project",
                "{method}: {error:?}"
            );
        }
        // A project-relative root is the project's, whatever the working directory is.
        std::fs::create_dir_all(root.join("peer-logs")).expect("logs");
        let crate::LocalReply::Done(answer) = crate::call_local(
            &mut world,
            "logs.retention_status",
            json!({ "root": "peer-logs" }),
            None,
        ) else {
            panic!("answers at once");
        };
        answer.expect("a project directory");
        let _ = std::fs::remove_dir_all(&root);
    }
}
