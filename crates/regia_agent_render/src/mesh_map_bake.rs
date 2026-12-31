// SPDX-License-Identifier: MPL-2.0
//! `mesh.bake_maps`, `mesh.bake_batch`, `mesh.bake_status` and `mesh.bake_cancel` (ADR-15356,
//! ADR-16813).
//!
//! The bake runs on a worker. `wait: true` joins that worker. The tracer lives in the asset
//! pipeline. This crate ships in runtime builds and must not depend on it, so a host that links
//! both installs [`MeshBakeHook`]. Without that hook the two bake methods answer
//! `mesh_bake_no_pipeline`.

mod paths;

use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use regia_app::prelude::*;
use serde_json::{Value, json};

use crate::jobs::{JobHandle, JobRegistry, JobState};
use crate::protocol::{self, RpcError};

const HINT: &str = "see book/agents/mesh-map-bake.md";
const JOB_KIND: &str = "mesh_bake";
const ERR_BAD_PARAMS: &str = "mesh_bake_bad_params";
const ERR_CANCELLED: &str = "mesh_bake_cancelled";
const ERR_FAILED: &str = "mesh_bake_failed";
const ERR_NO_JOB: &str = "mesh_bake_no_job";
const ERR_NO_PIPELINE: &str = "mesh_bake_no_pipeline";
const ERR_RUNNING: &str = "mesh_bake_running";

/// JSON parameters, the `done` counter, the `total` counter and the cancel flag.
/// The value has no `job` field. The error is `(code, message)`.
pub type MeshBakeFn =
    fn(&Value, Arc<AtomicU32>, Arc<AtomicU32>, Arc<AtomicBool>) -> Result<Value, (&'static str, String)>;

/// Sidecar stale check. `Ok(false)` when `link` is absent. The error is `(code, message)`.
pub type MeshBakeStaleFn = fn(&Value) -> Result<bool, (&'static str, String)>;

/// The pipeline half of `mesh.bake_maps` and the sidecar check.
///
/// Direct file arguments are resolved against the project. The worker supplies the original
/// high-mesh label in `_mesh_high_label` and passes a checked batch inline with its directory
/// in `_mesh_base`. Both values are set internally.
///
/// A host that links the asset pipeline installs
/// `regia_asset_pipeline::mesh_map_bake::{agent_bake, agent_bake_batch, agent_stale}`. The editor
/// does this at startup. A runtime build that does not install it answers `mesh_bake_no_pipeline`.
#[derive(Resource, Clone, Copy)]
pub struct MeshBakeHook {
    /// Runs one bake. The returned object has no `job` field.
    pub bake: MeshBakeFn,
    /// Runs the bakes of a manifest one after the other. The returned object has no `job` field.
    pub batch: MeshBakeFn,
    /// Reads a `.meshbake.ron` sidecar when `link` is set.
    pub stale: MeshBakeStaleFn,
}

/// Test hook. While `hold` is true the worker sets `entered` and yields until `hold` is
/// clear or cancel is requested. Production never inserts this resource.
#[derive(Resource, Clone)]
pub struct MeshBakeHold {
    /// While true, the worker waits after it has entered.
    pub hold: Arc<AtomicBool>,
    /// Set once the worker is inside the wait.
    pub entered: Arc<AtomicBool>,
}

/// What a finished worker leaves behind.
#[derive(Clone)]
struct Saved {
    /// The fields `mesh.bake_status` answers.
    body: Value,
    /// Error code and message of a failed bake.
    failure: Option<(String, String)>,
}

/// Empty until the worker ends.
type ResultSlot = Mutex<Option<Saved>>;

#[derive(Resource)]
struct MeshBakeLive {
    job: String,
    handle: JobHandle,
    done: Arc<AtomicU32>,
    total: Arc<AtomicU32>,
    cancel: Arc<AtomicBool>,
    slot: Arc<ResultSlot>,
}

#[derive(Resource)]
struct MeshBakeWorker {
    join: Option<JoinHandle<()>>,
}

fn err(code: &str, message: impl Into<String>) -> RpcError {
    RpcError::new(protocol::INVALID_PARAMS, code, message, HINT)
}

fn bad(message: impl Into<String>) -> RpcError {
    err(ERR_BAD_PARAMS, message)
}

fn no_pipeline(method: &str) -> RpcError {
    err(
        ERR_NO_PIPELINE,
        format!("{method}: no asset pipeline in this build"),
    )
}

/// `mesh.bake_maps`: bake tangent-space maps from a high mesh onto a low mesh.
///
/// # Errors
/// `mesh_bake_bad_params`, `mesh_bake_too_large`, `mesh_bake_running`, `mesh_bake_no_device`,
/// `mesh_bake_no_pipeline`, `mesh_bake_cancelled`, `mesh_bake_gpu`, `mesh_bake_io`,
/// `mesh_bake_failed`.
pub fn bake(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    preflight(params)?;
    let hook = world
        .get_resource::<MeshBakeHook>()
        .copied()
        .ok_or_else(|| no_pipeline("mesh.bake_maps"))?;
    start(world, "mesh.bake_maps", params, hook.bake)
}

/// `mesh.bake_batch`: run every bake of a manifest and return the report.
///
/// It is the same job kind as `mesh.bake_maps`, so one of the two runs at a time and
/// `mesh.bake_status` and `mesh.bake_cancel` apply to both. An item that fails is an entry in the
/// report, not an error of the call.
///
/// # Errors
/// `mesh_bake_bad_params`, `mesh_bake_running`, `mesh_bake_no_pipeline`, `mesh_bake_cancelled`,
/// `mesh_bake_io`, `mesh_bake_failed`.
pub fn bake_batch(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    preflight_batch(params)?;
    let hook = world
        .get_resource::<MeshBakeHook>()
        .copied()
        .ok_or_else(|| no_pipeline("mesh.bake_batch"))?;
    start(world, "mesh.bake_batch", params, hook.batch)
}

/// Starts `bake` on the worker and joins it when `wait` is true.
fn start(
    world: &mut World,
    method: &'static str,
    params: &Value,
    bake: MeshBakeFn,
) -> Result<Value, RpcError> {
    reap_finished(world, method)?;
    let still_running = world
        .get_resource::<MeshBakeWorker>()
        .is_some_and(|worker| worker.join.as_ref().is_some_and(|join| !join.is_finished()));
    if still_running {
        let job = world
            .get_resource::<MeshBakeLive>()
            .map(|live| live.job.clone())
            .unwrap_or_else(|| JOB_KIND.to_string());
        return Err(err(ERR_RUNNING, format!("{method}: job {job} is still running")));
    }
    let wait = opt_bool(params, "wait")?.unwrap_or(false);
    let (job, handle) = {
        let mut registry = world.get_resource_or_insert_with::<JobRegistry>(Default::default);
        if let Some(running) = registry.running(JOB_KIND) {
            return Err(err(
                ERR_RUNNING,
                format!("{method}: job {running} is still running"),
            ));
        }
        registry.start(JOB_KIND, "mesh map bake", true)
    };
    let done = Arc::new(AtomicU32::new(0));
    let total = Arc::new(AtomicU32::new(0));
    let cancel = Arc::new(AtomicBool::new(false));
    let slot = Arc::new(Mutex::new(None));
    let live = MeshBakeLive {
        job: job.clone(),
        handle: handle.clone(),
        done: Arc::clone(&done),
        total: Arc::clone(&total),
        cancel: Arc::clone(&cancel),
        slot: Arc::clone(&slot),
    };
    let hold = world.get_resource::<MeshBakeHold>().cloned();
    world.insert_resource(live);
    let work = WorkerJob {
        root: crate::req_path::project_root(world),
        batch: method == "mesh.bake_batch",
        hold,
        handle,
        slot,
        job: job.clone(),
        params: params.clone(),
        bake,
        done,
        total,
        cancel,
    };
    let join = std::thread::Builder::new()
        .name("mesh-map-bake".into())
        .spawn(move || worker(work));
    let join = match join {
        Ok(join) => join,
        Err(error) => {
            let message = format!("spawn: {error}");
            if let Some(live) = world.get_resource::<MeshBakeLive>() {
                store_fail(
                    &live.slot,
                    &live.handle,
                    &live.job,
                    &live.done,
                    &live.total,
                    ERR_FAILED,
                    message.clone(),
                );
            }
            return Err(err(ERR_FAILED, message));
        }
    };
    world.insert_resource(MeshBakeWorker { join: Some(join) });
    if wait {
        finish_wait(world, method)
    } else {
        Ok(json!({ "job": job, "state": "running" }))
    }
}

/// `mesh.bake_status`: progress of a bake, or whether a sidecar is stale.
///
/// # Errors
/// `invalid_params` (a parameter of the wrong JSON type), `mesh_bake_bad_params`,
/// `mesh_bake_no_job`, `mesh_bake_no_pipeline`, `mesh_bake_io`.
pub fn status(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    // An idle host and a call without `link` answer without using every parameter, so all of them
    // are checked first. `job` is a number or a `mesh_bake:<n>` string.
    crate::params::check_types_except("mesh.bake_status", params, &["job"])?;
    let wanted = wanted_job(params)?;
    let stale = stale_flag(world, params)?;
    let Some(live) = world.get_resource::<MeshBakeLive>() else {
        return Ok(json!({ "state": "idle", "running": false, "stale": stale }));
    };
    if let Some(wanted) = wanted
        && wanted != live.job
    {
        return Err(err(ERR_NO_JOB, format!("mesh.bake_status: no job {wanted}")));
    }
    let mut body = snapshot(live);
    if let Some(map) = body.as_object_mut() {
        map.insert("stale".into(), json!(stale));
    }
    Ok(body)
}

/// `mesh.bake_cancel`: ask the running bake to stop.
///
/// # Errors
/// `invalid_params` (`job` of the wrong JSON type), `mesh_bake_bad_params`, `mesh_bake_no_job`.
pub fn cancel(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let wanted = wanted_job(params)?;
    let Some(live) = world.get_resource::<MeshBakeLive>() else {
        return Err(err(ERR_NO_JOB, "mesh.bake_cancel: no bake is running"));
    };
    if let Some(wanted) = wanted
        && wanted != live.job
    {
        return Err(err(ERR_NO_JOB, format!("mesh.bake_cancel: no job {wanted}")));
    }
    live.handle.request_cancel();
    live.cancel.store(true, Ordering::Release);
    Ok(snapshot(live))
}

struct WorkerJob {
    root: PathBuf,
    batch: bool,
    hold: Option<MeshBakeHold>,
    handle: JobHandle,
    slot: Arc<ResultSlot>,
    job: String,
    params: Value,
    bake: MeshBakeFn,
    done: Arc<AtomicU32>,
    total: Arc<AtomicU32>,
    cancel: Arc<AtomicBool>,
}

/// Runs the job. A panic in the bake ends it as failed: a job left running would refuse every later
/// bake.
fn worker(work: WorkerJob) {
    let slot = Arc::clone(&work.slot);
    let handle = work.handle.clone();
    let job = work.job.clone();
    let (done, total) = (Arc::clone(&work.done), Arc::clone(&work.total));
    let run = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run_job(work)));
    if run.is_err() {
        store_fail(
            &slot,
            &handle,
            &job,
            &done,
            &total,
            ERR_FAILED,
            "worker panicked".to_string(),
        );
    }
}

fn run_job(work: WorkerJob) {
    let WorkerJob {
        root,
        batch,
        hold,
        handle,
        slot,
        job,
        mut params,
        bake,
        done,
        total,
        cancel,
    } = work;
    if let Some(hold) = hold {
        hold.entered.store(true, Ordering::Release);
        while hold.hold.load(Ordering::Acquire) {
            if handle.cancel_requested() {
                cancel.store(true, Ordering::Release);
                store_cancel(&slot, &handle, &job, &done, &total);
                return;
            }
            std::thread::yield_now();
        }
    }
    if handle.cancel_requested() {
        cancel.store(true, Ordering::Release);
        store_cancel(&slot, &handle, &job, &done, &total);
        return;
    }
    if let Err(error) = paths::prepare(&root, &mut params, batch) {
        let code = error
            .data
            .as_ref()
            .and_then(|data| data["code"].as_str())
            .unwrap_or(ERR_BAD_PARAMS);
        store_fail(&slot, &handle, &job, &done, &total, code, error.message);
        return;
    }
    match bake(
        &params,
        Arc::clone(&done),
        Arc::clone(&total),
        Arc::clone(&cancel),
    ) {
        Ok(value) => store_ok(&slot, &handle, &job, value),
        Err((code, message)) => {
            if code == ERR_CANCELLED {
                store_cancel(&slot, &handle, &job, &done, &total);
            } else {
                store_fail(&slot, &handle, &job, &done, &total, code, message);
            }
        }
    }
}

fn store_ok(slot: &ResultSlot, handle: &JobHandle, job: &str, mut value: Value) {
    if let Some(map) = value.as_object_mut() {
        map.insert("job".into(), json!(job));
    }
    *lock_slot(slot) = Some(Saved {
        body: value.clone(),
        failure: None,
    });
    handle.finish(value);
}

fn store_cancel(slot: &ResultSlot, handle: &JobHandle, job: &str, done: &AtomicU32, total: &AtomicU32) {
    let value = json!({
        "job": job,
        "state": "cancelled",
        "running": false,
        "done": done.load(Ordering::Relaxed),
        "total": total.load(Ordering::Relaxed),
        "stale": false,
        "reason": ERR_CANCELLED,
    });
    *lock_slot(slot) = Some(Saved {
        body: value.clone(),
        failure: None,
    });
    handle.finish_as(value, true);
}

fn store_fail(
    slot: &ResultSlot,
    handle: &JobHandle,
    job: &str,
    done: &AtomicU32,
    total: &AtomicU32,
    code: &str,
    message: String,
) {
    let value = json!({
        "job": job,
        "state": "failed",
        "running": false,
        "done": done.load(Ordering::Relaxed),
        "total": total.load(Ordering::Relaxed),
        "stale": false,
        "reason": code,
        "message": message,
    });
    *lock_slot(slot) = Some(Saved {
        body: value,
        failure: Some((code.to_string(), message.clone())),
    });
    handle.fail(code, message);
}

fn finish_wait(world: &mut World, method: &str) -> Result<Value, RpcError> {
    let join = world
        .get_resource_mut::<MeshBakeWorker>()
        .and_then(|mut worker| worker.join.take());
    let Some(join) = join else {
        return Err(err(ERR_FAILED, format!("{method}: worker missing")));
    };
    if join.join().is_err() {
        return Err(err(ERR_FAILED, format!("{method}: worker panicked")));
    }
    let Some(live) = world.get_resource::<MeshBakeLive>() else {
        return Err(err(ERR_FAILED, format!("{method}: result missing")));
    };
    let saved = lock_slot(&live.slot).clone();
    let state = live.handle.state();
    let Some(Saved { body, failure }) = saved else {
        return Err(err(ERR_FAILED, format!("{method}: empty result")));
    };
    match state {
        JobState::Done => Ok(body),
        JobState::Cancelled => Err(err(ERR_CANCELLED, format!("{method}: cancelled"))),
        JobState::Failed => {
            let (code, message) = failure.unwrap_or_else(|| (ERR_FAILED.into(), "failed".into()));
            Err(err(&code, format!("{method}: {message}")))
        }
        JobState::Running => Err(err(
            ERR_FAILED,
            format!("{method}: worker ended while the job was still running"),
        )),
    }
}

fn reap_finished(world: &mut World, method: &str) -> Result<(), RpcError> {
    let finished = world
        .get_resource::<MeshBakeWorker>()
        .is_some_and(|worker| worker.join.as_ref().is_some_and(JoinHandle::is_finished));
    if !finished {
        return Ok(());
    }
    let join = world
        .get_resource_mut::<MeshBakeWorker>()
        .and_then(|mut worker| worker.join.take());
    if let Some(join) = join
        && join.join().is_err()
    {
        return Err(err(ERR_FAILED, format!("{method}: worker panicked")));
    }
    Ok(())
}

fn snapshot(live: &MeshBakeLive) -> Value {
    let state = live.handle.state();
    let done = live.done.load(Ordering::Relaxed);
    let total = live.total.load(Ordering::Relaxed);
    if !state.finished() {
        let whole = total.max(1);
        let fraction = f64::from(done) / f64::from(whole);
        live.handle.progress(Some(fraction), "baking");
    }
    let mut body = json!({
        "job": live.job,
        "state": state.name(),
        "running": !state.finished(),
        "done": done,
        "total": total,
        "stale": false,
    });
    if let Some(saved) = lock_slot(&live.slot).clone()
        && let (Some(map), Some(saved_map)) = (body.as_object_mut(), saved.body.as_object())
    {
        for (key, value) in saved_map {
            map.insert(key.clone(), value.clone());
        }
    }
    body
}

fn lock_slot(slot: &ResultSlot) -> std::sync::MutexGuard<'_, Option<Saved>> {
    slot.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn stale_flag(world: &World, params: &Value) -> Result<bool, RpcError> {
    let Some(link_path) = opt_str(params, "link")? else {
        return Ok(false);
    };
    check_path(link_path)?;
    let hook = world
        .get_resource::<MeshBakeHook>()
        .copied()
        .ok_or_else(|| no_pipeline("mesh.bake_status"))?;
    let mut checked = params.clone();
    paths::prepare(&crate::req_path::project_root(world), &mut checked, false)?;
    (hook.stale)(&checked).map_err(|(code, message)| err(code, message))
}

/// The two forms of a `job` parameter, for the refusal of anything else.
const JOB_TYPES: &str = "an integer or a `mesh_bake:<n>` string";

/// The job id named by `params`, or `None` when `job` is absent or null.
///
/// # Errors
/// `invalid_params` naming `job` for a value of another type, `mesh_bake_bad_params` for a negative
/// or fractional number and for a malformed `mesh_bake:<n>`.
fn wanted_job(params: &Value) -> Result<Option<String>, RpcError> {
    match params.get("job") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(number)) => {
            let id = number
                .as_u64()
                .ok_or_else(|| bad("job must be the numeric suffix"))?;
            Ok(Some(format!("{JOB_KIND}:{id}")))
        }
        Some(Value::String(text)) => {
            // A bare `"3"` is a number sent as a string: refused like any other wrong JSON type.
            let Some(rest) = text.strip_prefix("mesh_bake:") else {
                return Err(RpcError::wrong_type("job", JOB_TYPES));
            };
            if rest.is_empty() || !rest.bytes().all(|b| b.is_ascii_digit()) {
                return Err(bad("job must look like mesh_bake:<n>"));
            }
            Ok(Some(text.clone()))
        }
        Some(_) => Err(RpcError::wrong_type("job", JOB_TYPES)),
    }
}

/// Rejects a batch call that cannot start, before a worker is spawned.
fn preflight_batch(params: &Value) -> Result<(), RpcError> {
    if !params.is_object() {
        return Err(bad("params must be an object with manifest or manifest_path"));
    }
    let inline = match params.get("manifest") {
        None | Some(Value::Null) => false,
        Some(Value::Object(_)) => true,
        Some(_) => return Err(bad("manifest must be an object")),
    };
    let path = opt_str(params, "manifest_path")?;
    if inline == path.is_some() {
        return Err(bad("pass either manifest or manifest_path"));
    }
    if let Some(path) = path {
        check_path(path)?;
    }
    if let Some(path) = opt_str(params, "report_path")? {
        check_path(path)?;
    }
    let _ = opt_bool(params, "wait")?;
    Ok(())
}

/// Rejects a call that cannot start, before a worker is spawned.
fn preflight(params: &Value) -> Result<(), RpcError> {
    if !params.is_object() && !params.is_null() {
        return Err(bad("params must be an object"));
    }
    let low = params.get("low").is_some_and(|value| value.is_object());
    let low_path = opt_str(params, "low_path")?;
    if let Some(path) = low_path {
        check_path(path)?;
    }
    if !low && low_path.is_none() {
        return Err(bad("low or low_path is required"));
    }
    let high = params.get("high").is_some_and(|value| value.is_object());
    let high_path = opt_str(params, "high_path")?;
    if let Some(path) = high_path {
        check_path(path)?;
    }
    if !high && high_path.is_none() {
        return Err(bad("high or high_path is required"));
    }
    let items = params
        .get("maps")
        .and_then(Value::as_array)
        .ok_or_else(|| bad("maps must be an array of map names"))?;
    if items.is_empty() {
        return Err(bad("maps is empty"));
    }
    for item in items {
        let Some(name) = item.as_str() else {
            return Err(bad("a map name must be a string"));
        };
        if !known_map(name) {
            return Err(bad(format!("unknown map {name}")));
        }
    }
    if let Some(name) = opt_str(params, "device")?
        && !matches!(name, "cpu" | "gpu")
    {
        return Err(bad(format!("device {name} is not cpu or gpu")));
    }
    if let Some(name) = opt_str(params, "format")?
        && !matches!(name, "unorm8" | "unorm16" | "float")
    {
        return Err(bad(format!("unknown format {name}")));
    }
    match params.get("cage") {
        None | Some(Value::Null) | Some(Value::Object(_)) => {}
        Some(Value::String(text)) if text == "auto" => {}
        Some(Value::String(other)) => {
            return Err(bad(format!("cage {other} is not auto or a mesh object")));
        }
        Some(_) => return Err(bad("cage must be \"auto\" or a mesh object")),
    }
    if let Some(path) = opt_str(params, "cage_path")? {
        check_path(path)?;
    }
    if let Some(name) = opt_str(params, "ray_direction")?
        && !matches!(name, "shading" | "averaged")
    {
        return Err(bad(format!("ray_direction {name} is not shading or averaged")));
    }
    let _ = opt_bool(params, "match_by_name")?;
    if let Some(dir) = opt_str(params, "out_dir")? {
        check_path(dir)?;
    }
    if let Some(path) = opt_str(params, "mesh_path")? {
        check_path(path)?;
    }
    let _ = opt_bool(params, "wait")?;
    Ok(())
}

fn known_map(name: &str) -> bool {
    matches!(
        name,
        "normal"
            | "ambient_occlusion"
            | "ao"
            | "curvature"
            | "thickness"
            | "world_position"
            | "object_position"
            | "material_id"
            | "vertex_color"
            | "bent_normal"
            | "height"
    )
}

fn opt_str<'a>(params: &'a Value, key: &str) -> Result<Option<&'a str>, RpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.as_str())),
        Some(_) => Err(bad(format!("{key} must be a string"))),
    }
}

fn opt_bool(params: &Value, key: &str) -> Result<Option<bool>, RpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(value)) => Ok(Some(*value)),
        Some(_) => Err(bad(format!("{key} must be a boolean"))),
    }
}

fn check_path(text: &str) -> Result<(), RpcError> {
    if text.is_empty() || text.contains('\0') {
        return Err(bad("path is empty or contains NUL"));
    }
    if Path::new(text)
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return Err(bad("path must not contain .."));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering;

    use super::*;

    fn code(error: &RpcError) -> Option<&str> {
        error
            .data
            .as_ref()
            .and_then(|data| data.get("code"))
            .and_then(Value::as_str)
    }

    fn triangle() -> Value {
        json!({
            "positions": [[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]],
            "uvs": [[0.0, 0.0], [1.0, 0.0], [0.0, 1.0]],
            "indices": [0, 1, 2]
        })
    }

    fn install(world: &mut World) {
        world.insert_resource(MeshBakeHook {
            bake: regia_asset_pipeline::mesh_map_bake::agent_bake,
            batch: regia_asset_pipeline::mesh_map_bake::agent_bake_batch,
            stale: regia_asset_pipeline::mesh_map_bake::agent_stale,
        });
    }

    fn call(world: &mut World, params: Value) -> Result<Value, RpcError> {
        install(world);
        bake(world, &params)
    }

    #[test]
    fn a_job_is_a_number_or_a_full_id_and_any_other_type_is_refused_by_name() {
        for named in [json!(3), json!("mesh_bake:3")] {
            let wanted = wanted_job(&json!({ "job": named })).unwrap_or_else(|e| panic!("{}", e.message));
            assert_eq!(wanted.as_deref(), Some("mesh_bake:3"));
        }
        let mut world = World::new();
        for wrong in [
            json!("3"),
            json!(""),
            json!("render_out:3"),
            json!(true),
            json!([3]),
        ] {
            let params = json!({ "job": wrong });
            for answer in [status(&mut world, &params), cancel(&mut world, &params)] {
                let error = match answer {
                    Err(error) => error,
                    Ok(value) => panic!("job {wrong} should be refused, got {value}"),
                };
                assert_eq!(error.code, crate::protocol::INVALID_PARAMS, "job {wrong}");
                assert_eq!(
                    error.data.as_ref().map(|data| &data["param"]),
                    Some(&json!("job"))
                );
            }
        }
        for malformed in [json!(-1), json!(1.5), json!("mesh_bake:"), json!("mesh_bake:x")] {
            let error = match wanted_job(&json!({ "job": malformed })) {
                Err(error) => error,
                Ok(value) => panic!("job {malformed} should be refused, got {value:?}"),
            };
            assert_eq!(code(&error), Some(ERR_BAD_PARAMS), "job {malformed}");
        }
    }

    #[test]
    fn bake_maps_returns_a_tangent_normal_on_the_cpu() {
        let mut world = World::new();
        let high = json!({
            "positions": [[0.0, 0.0, 0.1], [1.0, 0.0, 0.1], [0.0, 1.0, 0.1]],
            "indices": [0, 1, 2]
        });
        let result = call(
            &mut world,
            json!({
                "low": triangle(),
                "high": high,
                "maps": ["normal"],
                "resolution": 8,
                "wait": true,
                "device": "cpu",
                "padding": 0
            }),
        )
        .unwrap_or_else(|e| panic!("{}", e.message));
        crate::contract::assert_result_named("mesh.bake_maps", &result);
        assert_eq!(result["device"], "cpu");
        assert_eq!(result["state"], "done");
        assert!(result["covered_texels"].as_u64().unwrap_or(0) > 0);
        assert_eq!(result["maps"][0]["kind"], "normal");
        assert_eq!(result["stale"], false);
        crate::contract::assert_listed("mesh.bake_maps", ERR_BAD_PARAMS);
    }

    #[test]
    fn a_shifted_cage_reports_missed_texels() {
        let mut world = World::new();
        let quad = json!({
            "positions": [[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [1.0, 1.0, 0.0], [0.0, 1.0, 0.0]],
            "uvs": [[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]],
            "indices": [0, 1, 2, 0, 2, 3]
        });
        let cage = json!({
            "positions": [[5.0, 0.0, 0.0], [6.0, 0.0, 0.0], [6.0, 1.0, 0.0], [5.0, 1.0, 0.0]],
            "indices": [0, 1, 2, 0, 2, 3]
        });
        let result = call(
            &mut world,
            json!({
                "low": quad,
                "high": quad,
                "cage": cage,
                "maps": ["normal"],
                "resolution": 4,
                "max_ray_distance": 0.5,
                "padding": 0,
                "wait": true,
                "device": "cpu"
            }),
        )
        .unwrap_or_else(|e| panic!("{}", e.message));
        let covered = result["covered_texels"].as_u64().unwrap_or(0);
        let missed = result["missed_texels"].as_u64().unwrap_or(0);
        assert!(covered > 0);
        assert_eq!(covered, missed);
        assert!(result["missed"].as_array().is_some_and(|rows| !rows.is_empty()));
    }

    #[test]
    fn hold_shows_running_and_cancel_stops_the_job() {
        let mut world = World::new();
        let hold = Arc::new(AtomicBool::new(true));
        let entered = Arc::new(AtomicBool::new(false));
        world.insert_resource(MeshBakeHold {
            hold: Arc::clone(&hold),
            entered: Arc::clone(&entered),
        });
        let started = call(
            &mut world,
            json!({
                "low": triangle(),
                "high": triangle(),
                "maps": ["normal"],
                "resolution": 8,
                "wait": false,
                "device": "cpu"
            }),
        )
        .unwrap_or_else(|e| panic!("{}", e.message));
        assert_eq!(started["state"], "running");
        let mut spins = 0u32;
        while !entered.load(Ordering::Acquire) {
            spins += 1;
            assert!(spins < 10_000_000, "worker did not enter");
            std::thread::yield_now();
        }
        let seen = status(&mut world, &json!({})).unwrap_or_else(|e| panic!("{}", e.message));
        crate::contract::assert_result_named("mesh.bake_status", &seen);
        assert_eq!(seen["running"], true);
        let again = call(
            &mut world,
            json!({
                "low": triangle(),
                "high": triangle(),
                "maps": ["normal"],
                "resolution": 4,
                "wait": false
            }),
        );
        let again = match again {
            Err(error) => error,
            Ok(value) => panic!("a second bake should be refused, got {value}"),
        };
        assert_eq!(code(&again), Some(ERR_RUNNING));
        crate::contract::assert_listed("mesh.bake_maps", ERR_RUNNING);
        cancel(&mut world, &json!({})).unwrap_or_else(|e| panic!("{}", e.message));
        hold.store(false, Ordering::Release);
        let mut spins = 0u32;
        loop {
            let now = status(&mut world, &json!({})).unwrap_or_else(|e| panic!("{}", e.message));
            if now.get("running").and_then(Value::as_bool) == Some(false) {
                assert_eq!(now["state"], "cancelled");
                assert_eq!(now["reason"], ERR_CANCELLED);
                break;
            }
            spins += 1;
            assert!(spins < 10_000_000, "cancel did not stop the worker");
            std::thread::yield_now();
        }
    }

    #[test]
    fn empty_params_are_bad_and_cancel_without_a_job_is_no_job() {
        let mut world = World::new();
        let missing = match call(&mut world, json!({})) {
            Err(error) => error,
            Ok(value) => panic!("missing meshes should fail, got {value}"),
        };
        assert_eq!(code(&missing), Some(ERR_BAD_PARAMS));
        let idle = status(&mut world, &json!({})).unwrap_or_else(|e| panic!("{}", e.message));
        assert_eq!(idle["state"], "idle");
        assert_eq!(idle["running"], false);
        let no_job = match cancel(&mut world, &json!({})) {
            Err(error) => error,
            Ok(value) => panic!("nothing to cancel should fail, got {value}"),
        };
        assert_eq!(code(&no_job), Some(ERR_NO_JOB));
        crate::contract::assert_listed("mesh.bake_cancel", ERR_NO_JOB);
        crate::contract::assert_listed("mesh.bake_status", ERR_NO_JOB);
        let mut bare = World::new();
        let missing_hook = match bake(
            &mut bare,
            &json!({
                "low": triangle(),
                "high": triangle(),
                "maps": ["normal"],
                "resolution": 4,
                "wait": true,
                "device": "cpu"
            }),
        ) {
            Err(error) => error,
            Ok(value) => panic!("a build without the hook should fail, got {value}"),
        };
        assert_eq!(code(&missing_hook), Some(ERR_NO_PIPELINE));
        crate::contract::assert_listed("mesh.bake_maps", ERR_NO_PIPELINE);
    }

    #[test]
    fn status_refuses_wrong_types_before_it_answers_idle() {
        let mut world = World::new();
        for (name, value) in [
            ("job", json!("5")),
            ("link", json!(5)),
            ("high_hash", json!(12345)),
            ("high_path", json!(12345)),
        ] {
            let params = json!({ name: value });
            match status(&mut world, &params) {
                Err(error) => {
                    assert_eq!(error.code, crate::protocol::INVALID_PARAMS, "{params}");
                    assert_eq!(error.data.as_ref().map(|data| &data["param"]), Some(&json!(name)));
                }
                Ok(value) => panic!("{params} should fail, got {value}"),
            }
        }
        for params in [
            json!({ "job": 5 }),
            json!({ "job": "mesh_bake:5" }),
            json!({ "job": null, "high_hash": "12345", "high_path": "high.obj" }),
        ] {
            let idle = status(&mut world, &params).unwrap_or_else(|e| panic!("{params}: {}", e.message));
            assert_eq!(idle["state"], "idle", "{params}");
        }
    }

    #[test]
    fn a_changed_high_mesh_marks_the_sidecar_stale() {
        let dir = regia_test_utils::TempDir::new("mesh_bake_agent");
        let mut world = World::new();
        let low = triangle();
        let high = triangle();
        let out = dir.path().to_string_lossy().into_owned();
        let result = call(
            &mut world,
            json!({
                "low": low,
                "high": high,
                "maps": ["normal"],
                "resolution": 4,
                "format": "unorm8",
                "wait": true,
                "device": "cpu",
                "out_dir": out,
                "mesh_path": "hero.obj",
                "high_path": "hero_high.obj",
                "padding": 0
            }),
        )
        .unwrap_or_else(|e| panic!("{}", e.message));
        assert_eq!(result["stale"], false);
        let outputs = result["outputs"].as_array().unwrap_or_else(|| panic!("outputs"));
        assert!(!outputs.is_empty());
        let link = dir.path().join("hero.meshbake.ron");
        let hash = regia_asset_pipeline::mesh_map_bake::content_hash(&[
            [0.0, 0.0, 0.0],
            [1.0, 0.0, 0.0],
            [0.0, 1.0, 0.0],
        ]);
        let fresh = status(
            &mut world,
            &json!({ "link": link.display().to_string(), "high_hash": hash.to_string() }),
        )
        .unwrap_or_else(|e| panic!("{}", e.message));
        assert_eq!(fresh["stale"], false);
        let stale = status(
            &mut world,
            &json!({ "link": link.display().to_string(), "high_hash": "1" }),
        )
        .unwrap_or_else(|e| panic!("{}", e.message));
        assert_eq!(stale["stale"], true);
    }

    /// Two parts side by side: the high part of one crosses the space of the other.
    fn parts_mesh(suffix: &str, heights: [f32; 2]) -> Value {
        let mut positions = Vec::new();
        for (x, z) in [(0.0, heights[0]), (1.0, heights[1])] {
            positions.extend([[x, 0.0, z], [x + 1.0, 0.0, z], [x, 1.0, z]]);
        }
        json!({
            "positions": positions,
            "uvs": [[0.0, 0.0], [0.5, 0.0], [0.0, 1.0], [0.5, 0.0], [1.0, 0.0], [0.5, 1.0]],
            "indices": [0, 1, 2, 3, 4, 5],
            "parts": [format!("a{suffix}"), format!("b{suffix}")],
            "triangle_parts": [0, 1],
        })
    }

    #[test]
    fn height_and_matching_report_their_range_and_parts() {
        let mut world = World::new();
        let result = call(
            &mut world,
            json!({
                "low": parts_mesh("_low", [0.0, 0.0]),
                "high": parts_mesh("_high", [0.02, -0.03]),
                "maps": ["height"],
                "resolution": 16,
                "match_by_name": true,
                "height_range": [-0.05, 0.05],
                "wait": true,
                "padding": 0
            }),
        )
        .unwrap_or_else(|e| panic!("{}", e.message));
        crate::contract::assert_result_named("mesh.bake_maps", &result);
        assert_eq!(result["maps"][0]["kind"], "height");
        assert_eq!(result["parts"]["matched"].as_array().map(Vec::len), Some(2));
        let bound = |at: usize| result["height"]["measured"][at].as_f64().unwrap_or(f64::NAN);
        assert!((bound(0) + 0.03).abs() < 1.0e-4, "{result}");
        assert!((bound(1) - 0.02).abs() < 1.0e-4, "{result}");
    }

    #[test]
    fn a_failure_message_names_the_parameter() {
        let mut world = World::new();
        let error = match call(
            &mut world,
            json!({
                "low": triangle(),
                "high": triangle(),
                "maps": ["normal"],
                "resolution": 4,
                "low_suffix": "_lo",
                "wait": true
            }),
        ) {
            Err(error) => error,
            Ok(value) => panic!("a suffix without match_by_name should fail, got {value}"),
        };
        assert_eq!(code(&error), Some(ERR_BAD_PARAMS));
        assert!(error.message.contains("match_by_name"), "{}", error.message);
        let after = status(&mut world, &json!({})).unwrap_or_else(|e| panic!("{}", e.message));
        assert_eq!(after["state"], "failed");
        crate::contract::assert_result_named("mesh.bake_status", &after);
    }

    #[test]
    fn a_batch_reports_each_item() {
        let dir = regia_test_utils::TempDir::new("mesh_bake_agent_batch");
        let obj = "v 0 0 0\nv 1 0 0\nv 0 1 0\nvt 0 0\nvt 1 0\nvt 0 1\nf 1/1 2/2 3/3\n";
        std::fs::write(dir.path().join("tri.obj"), obj).unwrap_or_else(|e| panic!("{e}"));
        let manifest = json!({
            "format": "meshbakebatch",
            "version": 1,
            "out_dir": "baked",
            "defaults": { "maps": ["normal", "height"], "resolution": 8, "format": "unorm8" },
            "items": [
                { "name": "good", "low_path": "tri.obj", "high_path": "tri.obj" },
                { "name": "lost", "low_path": "tri.obj", "high_path": "missing.obj" }
            ]
        });
        let path = dir.path().join("batch.json");
        std::fs::write(&path, manifest.to_string()).unwrap_or_else(|e| panic!("{e}"));
        let report = dir.path().join("report.json");
        let mut world = World::new();
        install(&mut world);
        let result = bake_batch(
            &mut world,
            &json!({
                "manifest_path": path.display().to_string(),
                "report_path": report.display().to_string(),
                "wait": true
            }),
        )
        .unwrap_or_else(|e| panic!("{}", e.message));
        crate::contract::assert_result_named("mesh.bake_batch", &result);
        assert_eq!(result["baked"], 1);
        assert_eq!(result["failed"], 1);
        assert_eq!(result["report"]["items"][0]["status"], "baked");
        assert_eq!(result["report"]["items"][1]["code"], "mesh_bake_io");
        assert!(report.is_file());
        assert!(dir.path().join("baked/good/height.png").is_file());
        let after = status(&mut world, &json!({})).unwrap_or_else(|e| panic!("{}", e.message));
        crate::contract::assert_result_named("mesh.bake_status", &after);
        assert_eq!(after["baked"], 1);
    }

    #[test]
    fn a_batch_needs_one_manifest_and_the_hook() {
        let mut world = World::new();
        for params in [
            json!({}),
            json!({ "manifest": {}, "manifest_path": "a.json" }),
            json!({ "manifest": "a.json" }),
            json!({ "manifest_path": "../a.json" }),
        ] {
            let error = match bake_batch(&mut world, &params) {
                Err(error) => error,
                Ok(value) => panic!("{params} should fail, got {value}"),
            };
            assert_eq!(code(&error), Some(ERR_BAD_PARAMS), "{params}");
        }
        let error = match bake_batch(&mut world, &json!({ "manifest": {} })) {
            Err(error) => error,
            Ok(value) => panic!("a build without the hook should fail, got {value}"),
        };
        assert_eq!(code(&error), Some(ERR_NO_PIPELINE));
        crate::contract::assert_listed("mesh.bake_batch", ERR_NO_PIPELINE);
        crate::contract::assert_listed("mesh.bake_batch", ERR_BAD_PARAMS);
    }

    #[test]
    fn project_paths_apply_to_input_output_and_sidecars() {
        let dir = regia_test_utils::TempDir::new("mesh_bake_root");
        let obj = "v 0 0 0\nv 1 0 0\nv 0 1 0\nvt 0 0\nvt 1 0\nvt 0 1\nf 1/1 2/2 3/3\n";
        std::fs::write(dir.join("surface.obj"), obj).unwrap_or_else(|e| panic!("{e}"));
        let mut world = World::new();
        world.insert_resource(crate::AgentSettings {
            project_dir: Some(dir.path().to_owned()),
        });
        let result = call(
            &mut world,
            json!({
                "low_path": "surface.obj", "high_path": "surface.obj", "maps": ["normal"],
                "out_dir": "maps", "mesh_path": "surface.obj", "resolution": 8,
                "format": "unorm8", "wait": true
            }),
        )
        .unwrap_or_else(|e| panic!("{}", e.message));
        assert_eq!(result["state"], "done");
        assert!(dir.join("maps/normal.png").is_file());
        let check = status(
            &mut world,
            &json!({
                "link": "maps/surface.meshbake.ron", "high_path": "surface.obj"
            }),
        )
        .unwrap_or_else(|e| panic!("{}", e.message));
        assert_eq!(check["stale"], false);
    }

    #[test]
    fn file_manifest_checks_derived_paths_before_writing() {
        let dir = regia_test_utils::TempDir::new("mesh_batch_root");
        let mut world = World::new();
        install(&mut world);
        world.insert_resource(crate::AgentSettings {
            project_dir: Some(dir.path().to_owned()),
        });
        let file = dir.join("jobs.json");
        let manifest = json!({
            "format": "meshbakebatch", "version": 1, "out_dir": "baked",
            "defaults": { "maps": ["normal"], "resolution": 8 },
            "items": [{ "name": "part", "low_path": "a.obj", "high_path": "b.obj" }]
        });
        for key in ["/out_dir", "/items/0/low_path", "/items/0/name"] {
            let mut request = manifest.clone();
            *request.pointer_mut(key).expect("manifest key") = json!("goldens");
            std::fs::write(&file, request.to_string()).unwrap_or_else(|e| panic!("{e}"));
            let result = bake_batch(
                &mut world,
                &json!({
                    "manifest_path": file, "report_path": dir.join("report.json"), "wait": true
                }),
            );
            let error = result.expect_err("nested path is outside the allowed output set");
            assert_eq!(code(&error), Some(ERR_BAD_PARAMS), "{key}: {error:?}");
            assert!(!dir.join("report.json").exists());
        }
    }

    /// A bake that panics ends its job as failed: the next bake starts, with and without `wait`.
    #[test]
    fn a_panicking_bake_fails_its_job_and_the_next_one_runs() {
        fn panics(
            _: &Value,
            _: Arc<AtomicU32>,
            _: Arc<AtomicU32>,
            _: Arc<AtomicBool>,
        ) -> Result<Value, (&'static str, String)> {
            panic!("a bug in the bake")
        }
        for wait in [true, false] {
            let mut world = World::new();
            install(&mut world);
            world.resource_mut::<MeshBakeHook>().bake = panics;
            let params = |wait: bool| {
                json!({
                    "low": triangle(), "high": triangle(), "maps": ["normal"], "resolution": 4,
                    "padding": 0, "device": "cpu", "wait": wait
                })
            };
            let started = bake(&mut world, &params(wait));
            if wait {
                let error = started.expect_err("the bake failed");
                assert_eq!(code(&error), Some(ERR_FAILED), "{error:?}");
            } else {
                started.expect("starts");
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
                let answer = loop {
                    let answer = status(&mut world, &json!({})).expect("status");
                    if answer["running"] == false || std::time::Instant::now() > deadline {
                        break answer;
                    }
                    std::thread::yield_now();
                };
                assert_eq!(answer["state"], "failed", "{answer}");
                assert_eq!(answer["reason"], ERR_FAILED, "{answer}");
            }
            let next = call(&mut world, params(true))
                .unwrap_or_else(|e| panic!("the next bake (wait {wait}): {}", e.message));
            assert_eq!(next["state"], "done");
        }
    }
}
