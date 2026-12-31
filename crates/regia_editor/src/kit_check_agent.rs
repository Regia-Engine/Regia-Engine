// SPDX-License-Identifier: MPL-2.0
//! Kit check over the agent protocol.
//!
//! `kit.check` imports a drop folder of assets in a scratch project on a worker thread, as a
//! cancellable `kit_check:<n>` job whose result is the [`regia_asset_pipeline::kit_check`] report.
//! `dry_run` lists the files at once instead. The open project gives its import settings and budgets
//! and is only read.

use std::panic::{AssertUnwindSafe, catch_unwind};

use regia_agent::extension::AgentHandler;
use regia_agent::jobs::{JobHandle, JobRegistry};
use regia_agent::protocol::RpcError;
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_asset_pipeline::kit_check::{KitCheckError, KitCheckOptions, KitReport, check_kit};
use regia_ecs::prelude::*;
use serde_json::{Value, json};

const HINT: &str = "see book/agents/kit-check.md";

/// The job kind: `kit_check:<n>`.
const JOB_KIND: &str = "kit_check";

/// The schema and handler installed by the editor.
#[must_use]
pub fn agent_method() -> (MethodSchema, AgentHandler) {
    const PARAMS: &[ParamSchema] = &[
        ParamSchema {
            name: "folder",
            kind: "string",
            required: true,
            description: "Drop folder with the kit's files: project-relative, or absolute under the project, the temp directory or an output root.",
        },
        ParamSchema {
            name: "dry_run",
            kind: "boolean",
            required: false,
            description: "When true, answers the files with their kinds and source sizes at once and imports nothing.",
        },
    ];
    (
        MethodSchema {
            name: "kit.check",
            tool: "kit_check",
            description: "Imports every file of a drop folder through the normal cook in a scratch project, with the open project's import settings, and reports each file: kind, result (ok, warning, error), messages, cooked size and the budgets of config/validation.ron it breaks. The project and the folder are only read. Answers a cancellable job id (kit_check:<n>); agent.job_status ends with the report as its result. dry_run answers the report without results at once. Errors: kit_check_params, kit_check_busy, kit_folder_missing, kit_folder_empty, kit_not_a_folder, kit_too_many_files, kit_limits_invalid, kit_settings_invalid, kit_io, kit_cook_failed, path_outside_project.",
            params: PARAMS,
            result: "{ok, dry_run, folder, job?, files?, format_version?, clean?, platform?, limits?, totals?, assets?, errors?, warnings?}",
            mutating: false,
            permission: Permission::Read,
        },
        check,
    )
}

fn error(reason: &str, message: impl Into<String>) -> RpcError {
    let mut rpc = RpcError::invalid_params(message);
    if let Some(Value::Object(data)) = rpc.data.as_mut() {
        data.insert("reason".into(), json!(reason));
        data.insert("hint".into(), json!(HINT));
    }
    rpc
}

fn params_of(params: &Value) -> Result<(String, bool), RpcError> {
    let bad = |message: String| error("kit_check_params", message);
    let fields = params
        .as_object()
        .ok_or_else(|| bad("expected an object".to_owned()))?;
    if let Some(key) = fields.keys().find(|key| *key != "folder" && *key != "dry_run") {
        return Err(bad(format!("unknown parameter `{key}`")));
    }
    let folder = match fields.get("folder") {
        Some(Value::String(folder)) if !folder.is_empty() => folder.clone(),
        Some(Value::String(_)) => return Err(bad("`folder` is empty".to_owned())),
        Some(_) => return Err(bad("`folder` must be a string".to_owned())),
        None => return Err(bad("`folder` is required".to_owned())),
    };
    let dry_run = match fields.get("dry_run") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(value)) => *value,
        Some(_) => return Err(bad("`dry_run` must be a boolean".to_owned())),
    };
    Ok((folder, dry_run))
}

fn check(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let (raw, dry_run) = params_of(params)?;
    let folder = crate::agent_ext::allowed_request_path(world, "folder", &raw)?;
    let mut options = KitCheckOptions::new(&crate::agent_ext::agent_root(world), &folder);
    // The listing runs first in both forms, so a wrong folder is this call's error and not a failed
    // job the caller has to poll for.
    options.dry_run = true;
    let listing = check_kit(&options, &Default::default()).map_err(|e| error(e.code(), e.to_string()))?;
    if dry_run {
        return report_value(&listing).map_err(|e| error("kit_io", e));
    }
    options.dry_run = false;

    let files = listing.totals.files;
    let mut registry = world.get_resource_or_insert_with::<JobRegistry>(Default::default);
    if let Some(job) = registry.running(JOB_KIND) {
        return Err(error(
            "kit_check_busy",
            format!("{job} is still running; poll it with agent.job_status or stop it with agent.job_cancel"),
        ));
    }
    let (job, handle) = registry.start(JOB_KIND, format!("check kit {raw}"), true);
    handle.progress(None, format!("importing {files} file(s)"));
    world
        .get_resource_or_insert_with::<crate::editor_jobs::EditorJobs>(Default::default)
        .register(&job, handle.clone());
    // The worker owns `handle`; this copy ends the job when the worker never starts.
    let unstarted = handle.clone();
    let spawned = std::thread::Builder::new()
        .name("regia-kit-check".into())
        .spawn(move || run_job(&options, &handle));
    if let Err(e) = spawned {
        let message = format!("cannot start the kit check: {e}");
        unstarted.fail("kit_io", message.clone());
        return Err(error("kit_io", message));
    }
    Ok(json!({ "ok": true, "dry_run": false, "folder": raw, "job": job, "files": files }))
}

fn report_value(report: &KitReport) -> Result<Value, String> {
    serde_json::to_value(report).map_err(|e| e.to_string())
}

/// Runs the check and ends the job. An importer that panics on a damaged file ends the job as
/// failed; without that the job would read `running` for the rest of the session.
fn run_job(options: &KitCheckOptions, handle: &JobHandle) {
    let cancel = handle.cancel_flag();
    match catch_unwind(AssertUnwindSafe(|| check_kit(options, &cancel))) {
        Ok(Ok(report)) => match report_value(&report) {
            Ok(value) => handle.finish_as(value, false),
            Err(message) => handle.fail("kit_io", message),
        },
        Ok(Err(KitCheckError::Cancelled)) => {
            handle.finish_as(json!({ "ok": false, "reason": "kit_check_cancelled" }), true);
        }
        Ok(Err(e)) => handle.fail(e.code(), e.to_string()),
        Err(_) => handle.fail("kit_cook_failed", "an importer panicked; the log names the place"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A project with one picture-named file in `kit/`.
    fn options(tag: &str) -> (regia_test_utils::TempDir, KitCheckOptions) {
        let dir = regia_test_utils::TempDir::new(tag);
        std::fs::create_dir_all(dir.join("kit")).expect("dir");
        std::fs::write(dir.join("kit/a.png"), b"not a picture").expect("file");
        let options = KitCheckOptions::new(&dir, &dir.join("kit"));
        (dir, options)
    }

    #[test]
    fn a_cancelled_job_ends_as_cancelled_and_not_as_failed() {
        let (_dir, options) = options("kit-check-cancel");
        let mut registry = JobRegistry::default();
        let (_, handle) = registry.start(JOB_KIND, "check kit", true);
        handle.request_cancel();
        run_job(&options, &handle);
        assert_eq!(handle.state().name(), "cancelled");
    }

    #[test]
    fn a_second_check_waits_for_the_first() {
        let (dir, _) = options("kit-check-busy");
        let mut world = World::new();
        world.insert_resource(regia_agent::AgentSettings {
            project_dir: Some(dir.to_path_buf()),
        });
        let mut registry = JobRegistry::default();
        let (job, _running) = registry.start(JOB_KIND, "check kit", true);
        world.insert_resource(registry);
        let error = check(&mut world, &json!({ "folder": "kit" })).expect_err("busy");
        assert_eq!(error.data.expect("data")["reason"], "kit_check_busy");
        assert!(error.message.contains(&job), "{}", error.message);
    }
}
