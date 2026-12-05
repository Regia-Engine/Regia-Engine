// SPDX-License-Identifier: MPL-2.0
//! Agent surface of the content scale proof (CT-32, ADR-8684): `asset.content_scale_start`,
//! `asset.content_scale_status`, `asset.content_scale_cancel` and the read-only
//! `asset.content_scale_read`.
//!
//! One plan runs on a plain worker thread (never the frame thread). Cancellation is polled before
//! every row and inside the terrain import and glTF lint, so a request is acknowledged after at
//! most one bounded work unit. [`tick`](crate::content_scale_jobs::tick), called from
//! [`crate::editor_jobs::tick`] and every method here, publishes `content_scale` agent events for progress, the final report identity and a
//! cancellation, which `play.wait_until` / `play.expect` conditions read. The finished report is
//! written atomically to `build/content-scale/report.json` under the project.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Mutex, PoisonError};

use regia_agent::extension::AgentHandler;
use regia_agent::protocol::{self, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_asset_pipeline::content_scale::{self, ScaleControl, ScalePlan, ScaleReport, Workload};
use regia_ecs::prelude::*;
use serde_json::{Value, json};

/// Agent event kind of every progress, completion and cancellation record.
pub const EVENT: &str = "content_scale";
/// Project-relative path of the published report.
pub const REPORT_PATH: &str = "build/content-scale/report.json";
const HINT: &str = "see book/agents/content-scale.md";

struct Active {
    id: String,
    control: ScaleControl,
    done: Mutex<Receiver<ScaleReport>>,
    published: (u64, u64),
}

/// Job state of the scale proof: the running plan and the last finished report.
#[derive(Resource, Default)]
pub struct ContentScaleJobs {
    next: u64,
    active: Option<Active>,
    last: Option<(String, ScaleReport)>,
    gate: Option<Mutex<Receiver<()>>>,
    finished: Option<Sender<()>>,
}

/// Test hook: the next started job waits for a send on the returned channel before its first row
/// (so a test can cancel at an exact boundary without sleeping).
pub fn inject_gate(world: &mut World) -> Sender<()> {
    let (tx, rx) = std::sync::mpsc::channel();
    world.get_resource_or_insert_with(ContentScaleJobs::default).gate = Some(Mutex::new(rx));
    tx
}

/// Test hook: the next started job sends on the returned channel after its report is stored.
pub fn inject_done(world: &mut World) -> Receiver<()> {
    let (tx, rx) = std::sync::mpsc::channel();
    world
        .get_resource_or_insert_with(ContentScaleJobs::default)
        .finished = Some(tx);
    rx
}

fn error(reason: &str, message: impl Into<String>) -> RpcError {
    let mut rpc = RpcError::new(protocol::INVALID_PARAMS, "F0002", message, HINT);
    if let Some(Value::Object(data)) = rpc.data.as_mut() {
        data.insert("reason".into(), json!(reason));
    }
    rpc
}

fn object(params: &Value) -> Result<serde_json::Map<String, Value>, RpcError> {
    match params {
        Value::Null => Ok(serde_json::Map::new()),
        Value::Object(map) => Ok(map.clone()),
        _ => Err(error("content_scale_params", "params must be an object")),
    }
}

fn reject_unknown(fields: &serde_json::Map<String, Value>, allowed: &[&str]) -> Result<(), RpcError> {
    match fields.keys().find(|k| !allowed.contains(&k.as_str())) {
        Some(key) => Err(error("content_scale_params", format!("unknown field {key}"))),
        None => Ok(()),
    }
}

fn push_event(world: &mut World, value: Value) {
    let frame = world
        .get_resource::<regia_app::prelude::Time>()
        .map_or(0, regia_app::prelude::Time::frame_count);
    if let Some(mut log) = world.get_resource_mut::<regia_agent::AgentEventLog>() {
        log.push_host(frame, EVENT, value);
    }
}

fn summary(id: &str, report: &ScaleReport) -> Value {
    let cancelled = report
        .rows
        .iter()
        .any(|r| r.row.status == content_scale::RowStatus::Cancelled);
    let state = if cancelled { "cancelled" } else { "done" };
    let mut value = json!({
        "job": id,
        "state": state,
        "identity": report.identity,
        "complete": report.all_complete(),
        "rows": report.rows.iter().map(|r| json!({
            "workload": r.row.workload,
            "size": r.row.size,
            "status": r.row.status,
            "code": r.row.code,
        })).collect::<Vec<_>>(),
        "path": REPORT_PATH,
    });
    if cancelled {
        value["code"] = json!("content_scale_cancelled");
    }
    value
}

/// Publishes progress and drains a finished worker. Cheap when idle.
pub fn tick(world: &mut World) {
    for event in poll(world) {
        push_event(world, event);
    }
}

/// The events of one poll: a progress change and, once, the finished report.
fn poll(world: &mut World) -> Vec<Value> {
    let mut events = Vec::new();
    let Some(mut jobs) = world.get_resource_mut::<ContentScaleJobs>() else {
        return events;
    };
    let Some(active) = jobs.active.as_mut() else {
        return events;
    };
    let progress = active.control.progress();
    if progress != active.published {
        active.published = progress;
        events.push(json!({"job": active.id, "state": "running", "done": progress.0, "total": progress.1}));
    }
    let received = active
        .done
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .try_recv()
        .ok();
    if let Some(report) = received {
        let id = jobs.active.as_ref().map(|a| a.id.clone()).unwrap_or_default();
        events.push(summary(&id, &report));
        jobs.active = None;
        jobs.last = Some((id, report));
    }
    events
}

fn plan_from(fields: &serde_json::Map<String, Value>) -> Result<ScalePlan, RpcError> {
    let tier = match fields.get("tier") {
        None | Some(Value::Null) => 0,
        Some(v) => v
            .as_u64()
            .filter(|t| *t <= 2)
            .ok_or_else(|| error("content_scale_params", "tier is 0, 1 or 2"))? as usize,
    };
    let mut plan = ScalePlan::tier(tier);
    if let Some(list) = fields.get("workloads").filter(|v| !v.is_null()) {
        let ids = list
            .as_array()
            .ok_or_else(|| error("content_scale_params", "workloads must be an array of ids"))?;
        let mut picked = Vec::new();
        for id in ids {
            let w = id
                .as_str()
                .and_then(Workload::from_id)
                .ok_or_else(|| error("content_scale_params", format!("unknown workload {id}")))?;
            picked.push(w);
        }
        plan.rows.retain(|(w, _)| picked.contains(w));
    }
    if let Some(sizes) = fields.get("sizes").filter(|v| !v.is_null()) {
        let map = sizes
            .as_object()
            .ok_or_else(|| error("content_scale_params", "sizes maps workload ids to sizes"))?;
        for (id, size) in map {
            let w = Workload::from_id(id)
                .ok_or_else(|| error("content_scale_params", format!("unknown workload {id}")))?;
            let size = size
                .as_u64()
                .filter(|s| *s > 0 && *s <= w.tiers()[2])
                .ok_or_else(|| {
                    error(
                        "content_scale_params",
                        format!("size of {id} is 1..={}", w.tiers()[2]),
                    )
                })?;
            for row in plan.rows.iter_mut().filter(|(rw, _)| *rw == w) {
                row.1 = size;
            }
        }
    }
    if let Some(limits) = fields.get("limits").filter(|v| !v.is_null()) {
        plan.limits = serde_json::from_value(limits.clone())
            .map_err(|e| error("content_scale_params", format!("limits: {e}")))?;
    }
    if plan.rows.is_empty() {
        return Err(error("content_scale_params", "the plan has no rows"));
    }
    Ok(plan)
}

fn start(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    tick(world);
    let fields = object(params)?;
    reject_unknown(&fields, &["tier", "workloads", "sizes", "limits"])?;
    let plan = plan_from(&fields)?;
    let root = crate::agent_ext::agent_root(world);
    let mut jobs = world.get_resource_or_insert_with(ContentScaleJobs::default);
    if let Some(active) = &jobs.active {
        return Err(error(
            "content_scale_busy",
            format!(
                "job {} is still running; cancel it or wait for its content_scale event",
                active.id
            ),
        ));
    }
    jobs.next += 1;
    let id = format!("scale-{}", jobs.next);
    let control = ScaleControl::default();
    let (tx, rx) = std::sync::mpsc::channel();
    let gate = jobs.gate.take();
    let finished = jobs.finished.take();
    let worker_control = control.clone();
    let rows = plan.rows.len();
    let spawned = std::thread::Builder::new()
        .name("content-scale".into())
        .spawn(move || {
            if let Some(gate) = gate {
                let _ = gate.into_inner().unwrap_or_else(PoisonError::into_inner).recv();
            }
            let report = run(&plan, &worker_control, &root);
            let _ = tx.send(report);
            if let Some(finished) = finished {
                let _ = finished.send(());
            }
        });
    if let Err(e) = spawned {
        return Err(error(
            "content_scale_io",
            format!("the worker did not start: {e}"),
        ));
    }
    jobs.active = Some(Active {
        id: id.clone(),
        control,
        done: Mutex::new(rx),
        published: (0, 0),
    });
    Ok(json!({"ok": true, "state": "running", "job": id, "rows": rows}))
}

fn run(plan: &ScalePlan, control: &ScaleControl, root: &Path) -> ScaleReport {
    let scratch = root.join("build/content-scale/scratch");
    let report = content_scale::run_plan(plan, control, &scratch, "dev");
    let _ = std::fs::remove_dir_all(&scratch);
    if let Err(e) = report.write_atomic(&root.join(REPORT_PATH)) {
        tracing::warn!(target: "regia_editor", "content scale report not written: {e}");
    }
    report
}

fn wanted_id(fields: &serde_json::Map<String, Value>) -> Result<Option<String>, RpcError> {
    match fields.get("id") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(error("content_scale_params", "id must be a string")),
    }
}

fn status(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    tick(world);
    let fields = object(params)?;
    reject_unknown(&fields, &["id"])?;
    let id = wanted_id(&fields)?;
    let jobs = world.get_resource_or_insert_with(ContentScaleJobs::default);
    if let Some(active) = &jobs.active
        && id.as_ref().is_none_or(|w| *w == active.id)
    {
        let (done, total) = active.control.progress();
        return Ok(json!({"ok": true, "state": "running", "job": active.id, "done": done, "total": total}));
    }
    match &jobs.last {
        Some((last, report)) if id.as_ref().is_none_or(|w| w == last) => {
            let mut value = summary(last, report);
            value["ok"] = json!(true);
            value["done"] = json!(
                report
                    .rows
                    .iter()
                    .filter(|r| r.row.status != content_scale::RowStatus::Cancelled)
                    .count()
            );
            value["total"] = json!(report.rows.len());
            Ok(value)
        }
        _ if id.is_some() => Err(error("content_scale_params", "unknown job")),
        _ => Ok(json!({"ok": true, "state": "idle", "code": "content_scale_idle"})),
    }
}

fn cancel(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    tick(world);
    let fields = object(params)?;
    reject_unknown(&fields, &["id"])?;
    let id = wanted_id(&fields)?;
    let jobs = world.get_resource_or_insert_with(ContentScaleJobs::default);
    match &jobs.active {
        Some(active) if id.as_ref().is_none_or(|w| *w == active.id) => {
            active.control.cancel();
            Ok(json!({"ok": true, "requested": true, "state": "running", "job": active.id}))
        }
        Some(_) => Err(error("content_scale_params", "unknown job")),
        None => Ok(json!({"ok": true, "requested": false, "state": "idle", "code": "content_scale_idle"})),
    }
}

fn read(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    tick(world);
    let fields = object(params)?;
    reject_unknown(&fields, &["path"])?;
    let root = crate::agent_ext::agent_root(world);
    let rel = match fields.get("path") {
        None | Some(Value::Null) => PathBuf::from(REPORT_PATH),
        Some(Value::String(s)) => PathBuf::from(s),
        Some(_) => return Err(error("content_scale_params", "path must be a string")),
    };
    if rel.is_absolute()
        || rel
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(error("path_outside_project", "path must stay under the project"));
    }
    let bytes = match std::fs::read(root.join(&rel)) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(json!({"ok": true, "state": "idle", "code": "content_scale_idle", "path": rel}));
        }
        Err(e) => return Err(error("content_scale_io", e.to_string())),
    };
    let report = ScaleReport::from_json(&bytes).map_err(|e| error(e.code(), e.to_string()))?;
    Ok(json!({
        "ok": true,
        "path": rel,
        "identity": report.identity,
        "complete": report.all_complete(),
        "report": report,
    }))
}

/// Method table registered by [`crate::agent_ext::install`].
pub fn agent_methods() -> [(MethodSchema, AgentHandler); 4] {
    const START: &[ParamSchema] = &[
        ParamSchema {
            name: "tier",
            kind: "integer",
            required: false,
            description: "Scale tier 0, 1 or 2 for every workload. Omitted means 0.",
        },
        ParamSchema {
            name: "workloads",
            kind: "array",
            required: false,
            description: "Workload ids to run: geometry, closure, terrain, package_stream, log, warm_lint. Omitted runs all.",
        },
        ParamSchema {
            name: "sizes",
            kind: "object",
            required: false,
            description: "Per-workload size overrides, e.g. {closure: 500}; at most the workload's largest tier.",
        },
        ParamSchema {
            name: "limits",
            kind: "object",
            required: false,
            description: "ScaleLimits for every row: max_elements, max_work, max_charged_bytes, max_decodes. A row over one is incomplete.",
        },
    ];
    const ID: &[ParamSchema] = &[ParamSchema {
        name: "id",
        kind: "string",
        required: false,
        description: "Job id from asset.content_scale_start. Omitted means the current or last job.",
    }];
    const READ: &[ParamSchema] = &[ParamSchema {
        name: "path",
        kind: "string",
        required: false,
        description: "Project-relative report JSON. Omitted means build/content-scale/report.json.",
    }];
    [
        (
            MethodSchema {
                name: "asset.content_scale_cancel",
                tool: "asset_content_scale_cancel",
                description: "Asks the scale-proof job to stop at its next poll (at most one bounded work unit). Its content_scale event then has state cancelled and code content_scale_cancelled. Errors: content_scale_params.",
                params: ID,
                result: "{ok, requested, state, job?, code?}",
                mutating: false,
                permission: Permission::Read,
            },
            cancel,
        ),
        (
            MethodSchema {
                name: "asset.content_scale_read",
                tool: "asset_content_scale_read",
                description: "Read-only: the verified regia.content_scale.v1 report (rows, counters, budget matrix) and its identity. Codes: content_scale_idle. Errors: content_scale_params, content_scale_io, content_scale_report, content_scale_identity, path_outside_project.",
                params: READ,
                result: "{ok, path, identity, complete, report} | {ok, state:idle, code:content_scale_idle}",
                mutating: false,
                permission: Permission::Read,
            },
            read,
        ),
        (
            MethodSchema {
                name: "asset.content_scale_start",
                tool: "asset_content_scale_start",
                description: "Starts one scale-proof plan off the editor thread; writes build/content-scale/report.json atomically. Progress and the final identity arrive as content_scale agent events. Errors: content_scale_params, content_scale_busy, content_scale_io.",
                params: START,
                result: "{ok, state:running, job, rows}",
                mutating: false,
                permission: Permission::Read,
            },
            start,
        ),
        (
            MethodSchema {
                name: "asset.content_scale_status",
                tool: "asset_content_scale_status",
                description: "Job state without waiting: running with done/total rows, done or cancelled with the report identity and row statuses, or idle (content_scale_idle). Errors: content_scale_params.",
                params: ID,
                result: "{ok, state, job?, done?, total?, identity?, complete?, rows?, code?}",
                mutating: false,
                permission: Permission::Read,
            },
            status,
        ),
    ]
}
