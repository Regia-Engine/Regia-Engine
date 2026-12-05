// SPDX-License-Identifier: MPL-2.0
//! `nav.bake` and `nav.bake_status` (ADR-8431).
//!
//! The bake gathers the open level's static collision on the calling thread, then builds a
//! `NavTileCache` on a worker. The editor panel installs the mesh when the worker ends.
//! A second bake while one is still running is `bake_running`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::Instant;

use regia_app::prelude::*;
use regia_core::math::Vec3;
use regia_nav::{NavAgentParams, NavMesh, NavMeshBuildParams, NavTileCache, NavTileCacheParams};
use regia_scene::level::{LevelId, LevelManager};
use regia_scene::streaming::{LevelStreaming, StreamNavCook};
use serde_json::{Value, json};

use crate::jobs::{JobHandle, JobRegistry, JobState};
use crate::protocol::{self, RpcError};

const HINT: &str = "see book/agents/navigation-authoring.md";
const JOB_KIND: &str = "nav_bake";
/// Half side of the box the bake gathers, metres. The whole open level.
const GATHER_HALF_EXTENT: f32 = 1.0e9;
const MAX_TILES: usize = 4096;

/// Test hook. When `hold` is true the worker sets `entered` and spins until `hold` is false,
/// so a second `nav.bake` observes `bake_running`. Production never inserts this resource.
#[derive(Resource, Clone)]
pub struct NavBakeHold {
    /// While true, the worker waits after it has entered.
    pub hold: Arc<AtomicBool>,
    /// Set once the worker is inside the wait.
    pub entered: Arc<AtomicBool>,
}

/// The mesh and counts a finished bake left for the editor thread.
#[derive(Clone, Debug)]
pub struct NavBakeOutput {
    /// The built mesh. `None` when the build failed.
    pub mesh: Option<NavMesh>,
    /// Voxel settings the build used.
    pub params: NavMeshBuildParams,
    /// `level_streaming` when the level stored a cook, otherwise `default`.
    pub settings: &'static str,
    /// Source triangles the gather read.
    pub triangles: usize,
    /// Tiles the requested scope counted.
    pub tiles: usize,
    /// Polygons the requested scope counted.
    pub polys: usize,
    /// Registry job id (`nav_bake:<n>`).
    pub job: String,
    /// Milliseconds the worker spent after the hold, for the panel. Not a test assertion.
    pub bake_ms: u64,
    /// Whether the build and the requested tiles succeeded.
    pub ok: bool,
    /// The level the gather read.
    pub level: Option<LevelId>,
    /// `bake_failed` when `ok` is false.
    pub reason: Option<String>,
    /// `level` or `tiles`.
    pub scope: &'static str,
}

/// Shared slot the worker writes and the editor thread takes.
#[derive(Resource, Clone)]
pub struct NavBakeSlot {
    output: Arc<Mutex<Option<NavBakeOutput>>>,
}

/// The worker thread of the current bake, if one was started.
#[derive(Resource)]
pub struct NavBakeWorker {
    join: Option<JoinHandle<()>>,
    job: String,
}

#[derive(Resource, Debug)]
struct NavBakeLast {
    id: String,
}

enum Scope {
    Level,
    Tiles(Option<Vec<(u32, u32)>>),
}

impl Scope {
    fn name(&self) -> &'static str {
        match self {
            Self::Level => "level",
            Self::Tiles(_) => "tiles",
        }
    }
}

fn bad_params(message: impl Into<String>) -> RpcError {
    RpcError::new(protocol::INVALID_PARAMS, "bad_params", message, HINT)
}

fn no_level() -> RpcError {
    RpcError::new(
        protocol::INVALID_PARAMS,
        "no_level",
        "nav.bake: no level is open",
        HINT,
    )
}

fn bake_running(job: &str) -> RpcError {
    RpcError::new(
        protocol::INVALID_PARAMS,
        "bake_running",
        format!("nav.bake: job {job} is still running"),
        HINT,
    )
}

fn positive(name: &str, value: f32) -> Result<(), RpcError> {
    if value.is_finite() && value > 0.0 {
        Ok(())
    } else {
        Err(bad_params(format!("{name} must be finite and positive")))
    }
}

fn non_negative(name: &str, value: f32) -> Result<(), RpcError> {
    if value.is_finite() && value >= 0.0 {
        Ok(())
    } else {
        Err(bad_params(format!("{name} must be finite and at least 0")))
    }
}

fn validate_cook(cook: &StreamNavCook) -> Result<(), RpcError> {
    positive("cell_size", cook.cell_size)?;
    positive("cell_height", cook.cell_height)?;
    positive("agent_radius", cook.agent_radius)?;
    positive("agent_height", cook.agent_height)?;
    non_negative("border_size", cook.border_size)?;
    non_negative("agent_max_climb", cook.agent_max_climb)?;
    if !cook.agent_max_slope.is_finite() {
        return Err(bad_params("agent_max_slope must be finite"));
    }
    if !(1..=4096).contains(&cook.tile_size) {
        return Err(bad_params("tile_size must be from 1 to 4096"));
    }
    Ok(())
}

fn tile_coord(value: &Value) -> Result<u32, RpcError> {
    let Some(n) = value.as_u64() else {
        return Err(bad_params("a tile coordinate must be an integer"));
    };
    if n > 4096 {
        return Err(bad_params("a tile coordinate must be at most 4096"));
    }
    u32::try_from(n).map_err(|_| bad_params("a tile coordinate must fit in u32"))
}

fn parse_tiles(items: &[Value]) -> Result<Vec<(u32, u32)>, RpcError> {
    if items.is_empty() {
        return Err(bad_params("tiles must list at least one tile"));
    }
    if items.len() > MAX_TILES {
        return Err(bad_params("tiles lists more than 4096 tiles"));
    }
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let Some(pair) = item.as_array() else {
            return Err(bad_params("tiles entries must be [x, z] pairs"));
        };
        if pair.len() != 2 {
            return Err(bad_params("tiles entries must be [x, z] pairs"));
        }
        out.push((tile_coord(&pair[0])?, tile_coord(&pair[1])?));
    }
    Ok(out)
}

fn scope_of(params: &Value) -> Result<Scope, RpcError> {
    // Required: absent and wrong-typed both refuse (ADR-2622).
    let scope = params
        .get("scope")
        .and_then(Value::as_str)
        .ok_or_else(|| bad_params("scope must be \"level\" or \"tiles\""))?;
    match scope {
        "level" => {
            if params.get("tiles").is_some() {
                return Err(bad_params("tiles is only valid when scope is \"tiles\""));
            }
            Ok(Scope::Level)
        }
        "tiles" => {
            let tiles = match params.get("tiles") {
                None => None,
                Some(Value::Array(items)) => Some(parse_tiles(items)?),
                Some(_) => return Err(bad_params("tiles must be an array of [x, z] pairs")),
            };
            Ok(Scope::Tiles(tiles))
        }
        _ => Err(bad_params("scope must be \"level\" or \"tiles\"")),
    }
}

fn params_from_cook(cook: &StreamNavCook) -> NavMeshBuildParams {
    NavMeshBuildParams {
        cell_size: cook.cell_size,
        cell_height: cook.cell_height,
        border_size: cook.border_size,
        agent: NavAgentParams {
            radius: cook.agent_radius,
            height: cook.agent_height,
            max_climb: cook.agent_max_climb,
            max_slope: cook.agent_max_slope,
        },
    }
}

fn cook_of(world: &World) -> (StreamNavCook, &'static str) {
    match world
        .get_resource::<LevelStreaming>()
        .and_then(|streaming| streaming.nav)
    {
        Some(cook) => (cook, "level_streaming"),
        None => (StreamNavCook::default(), "default"),
    }
}

fn current_level(world: &World) -> Option<LevelId> {
    world
        .get_resource::<LevelManager>()
        .and_then(LevelManager::current)
}

fn gather(world: &World) -> Vec<[Vec3; 3]> {
    let mut triangles = Vec::new();
    regia_framework::nav_world::level_triangles_in(
        world,
        Vec3::splat(-GATHER_HALF_EXTENT),
        Vec3::splat(GATHER_HALF_EXTENT),
        &mut triangles,
    );
    triangles
}

fn slot_of(world: &mut World) -> Arc<Mutex<Option<NavBakeOutput>>> {
    if world.get_resource::<NavBakeSlot>().is_none() {
        world.insert_resource(NavBakeSlot {
            output: Arc::new(Mutex::new(None)),
        });
    }
    Arc::clone(&world.resource::<NavBakeSlot>().output)
}

fn write_slot(slot: &Mutex<Option<NavBakeOutput>>, output: NavBakeOutput) {
    let mut guard = slot.lock().unwrap_or_else(PoisonError::into_inner);
    *guard = Some(output);
}

fn result_json(output: &NavBakeOutput) -> Value {
    json!({
        "ok": output.ok,
        "polys": output.polys,
        "tiles": output.tiles,
        "triangles": output.triangles,
        "scope": output.scope,
        "reason": output.reason,
        "bake_ms": output.bake_ms,
    })
}

fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

struct FailIfRunning {
    handle: JobHandle,
    slot: Arc<Mutex<Option<NavBakeOutput>>>,
    output: NavBakeOutput,
    armed: bool,
}

impl Drop for FailIfRunning {
    fn drop(&mut self) {
        if !self.armed || self.handle.state() != JobState::Running {
            return;
        }
        self.output.ok = false;
        self.output.reason = Some("bake_failed".to_owned());
        let mut guard = self.slot.lock().unwrap_or_else(PoisonError::into_inner);
        if guard.is_none() {
            *guard = Some(self.output.clone());
        }
        drop(guard);
        self.handle.finish(result_json(&self.output));
    }
}

fn counts(cache: &NavTileCache, scope: &Scope) -> Result<(usize, usize), ()> {
    let (tiles_x, tiles_z) = cache.tile_grid();
    let all = (tiles_x as usize).saturating_mul(tiles_z as usize);
    match scope {
        Scope::Level | Scope::Tiles(None) => Ok((cache.mesh().polys.len(), all)),
        Scope::Tiles(Some(list)) => {
            let mut polys = 0usize;
            for &(x, z) in list {
                let Some(n) = cache.tile_poly_count(x, z) else {
                    return Err(());
                };
                polys += n;
            }
            Ok((polys, list.len()))
        }
    }
}

fn failed_output(
    job: &str,
    params: NavMeshBuildParams,
    settings: &'static str,
    triangles: usize,
    level: Option<LevelId>,
    scope: &'static str,
    started: Instant,
) -> NavBakeOutput {
    NavBakeOutput {
        mesh: None,
        params,
        settings,
        triangles,
        tiles: 0,
        polys: 0,
        job: job.to_owned(),
        bake_ms: elapsed_ms(started),
        ok: false,
        level,
        reason: Some("bake_failed".to_owned()),
        scope,
    }
}

fn publish(slot: &Mutex<Option<NavBakeOutput>>, handle: &JobHandle, output: NavBakeOutput) {
    let value = result_json(&output);
    write_slot(slot, output);
    handle.finish(value);
}

/// Joins a worker that has already ended so the thread is not left detached.
pub fn reap(world: &mut World) {
    let finished = world.get_resource::<NavBakeWorker>().is_some_and(|worker| {
        worker
            .join
            .as_ref()
            .is_some_and(std::thread::JoinHandle::is_finished)
    });
    if !finished {
        return;
    }
    let Some(mut worker) = world.remove_resource::<NavBakeWorker>() else {
        return;
    };
    if let Some(join) = worker.join.take() {
        if join.is_finished() {
            if join.join().is_err() {
                tracing::warn!(target: "regia_agent", "nav bake worker ended");
            }
        } else {
            worker.join = Some(join);
            world.insert_resource(worker);
        }
    }
}

fn worker_live(world: &World) -> Option<String> {
    let worker = world.get_resource::<NavBakeWorker>()?;
    let join = worker.join.as_ref()?;
    if join.is_finished() {
        None
    } else {
        Some(worker.job.clone())
    }
}

/// Takes the worker's output once the thread has ended.
#[must_use]
pub fn take_finished(world: &mut World) -> Option<NavBakeOutput> {
    let pending = world
        .get_resource::<NavBakeWorker>()
        .is_some_and(|worker| worker.join.as_ref().is_some_and(|join| !join.is_finished()));
    if pending {
        return None;
    }
    if let Some(mut worker) = world.remove_resource::<NavBakeWorker>()
        && let Some(join) = worker.join.take()
    {
        if join.is_finished() {
            if join.join().is_err() {
                tracing::warn!(target: "regia_agent", "nav bake worker ended");
            }
        } else {
            worker.join = Some(join);
            world.insert_resource(worker);
            return None;
        }
    }
    let slot = world.get_resource::<NavBakeSlot>()?;
    let mut guard = slot.output.lock().unwrap_or_else(PoisonError::into_inner);
    guard.take()
}

fn view(job: &str, state: JobState, result: Option<Value>) -> Value {
    if state != JobState::Done {
        return json!({ "job": job, "state": state.name() });
    }
    let result = result.unwrap_or_else(|| json!({}));
    json!({
        "job": job,
        "state": "done",
        "ok": result.get("ok").cloned().unwrap_or(Value::Bool(false)),
        "polys": result.get("polys").cloned().unwrap_or(json!(0)),
        "tiles": result.get("tiles").cloned().unwrap_or(json!(0)),
        "triangles": result.get("triangles").cloned().unwrap_or(json!(0)),
        "reason": result.get("reason").cloned().unwrap_or(Value::Null),
    })
}

fn job_status(world: &World, job: &str) -> Result<Value, RpcError> {
    let Some((kind, state, result)) = world
        .get_resource::<JobRegistry>()
        .and_then(|jobs| jobs.outcome(job))
    else {
        return Err(bad_params("unknown job"));
    };
    if kind != JOB_KIND {
        return Err(bad_params("unknown job"));
    }
    Ok(view(job, state, result))
}

/// `nav.bake_status`: the running bake, a named job, or idle.
///
/// # Errors
///
/// `bad_params` when `job` is not a string or names no `nav_bake` job.
pub fn status(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    reap(world);
    if let Some(job) = params.get("job") {
        let Some(job) = job.as_str() else {
            return Err(bad_params("job must be a string"));
        };
        return job_status(world, job);
    }
    if let Some(job) = worker_live(world) {
        return Ok(json!({ "job": job, "state": "running" }));
    }
    if let Some(job) = world
        .get_resource::<JobRegistry>()
        .and_then(|jobs| jobs.running(JOB_KIND))
    {
        return Ok(json!({ "job": job, "state": "running" }));
    }
    if let Some(last) = world.get_resource::<NavBakeLast>() {
        let id = last.id.clone();
        return job_status(world, &id);
    }
    Ok(json!({ "state": "idle", "running": false }))
}

/// `nav.bake`: start a bake of the open level and return its job id.
///
/// `scope` is `level` or `tiles`. `tiles` is a list of `[x, z]` pairs and is only valid for
/// `tiles`. An omitted tile list reports every tile of a full build. The build is always a full
/// `NavTileCache::build`; there is no incremental dirty-tile API.
///
/// # Errors
///
/// `bad_params` for a bad scope, tile list or cook. `no_level` when no level is open.
/// `bake_running` when a bake is already in progress.
pub fn bake(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let scope = scope_of(params)?;
    let level = current_level(world).ok_or_else(no_level)?;
    reap(world);
    if let Some(job) = worker_live(world) {
        return Err(bake_running(&job));
    }
    if let Some(job) = world
        .get_resource::<JobRegistry>()
        .and_then(|jobs| jobs.running(JOB_KIND))
    {
        return Err(bake_running(&job));
    }
    let (cook, settings) = cook_of(world);
    validate_cook(&cook)?;
    let params_build = params_from_cook(&cook);
    let tile_size = cook.tile_size;
    let triangles = {
        let _span = tracing::info_span!(target: "regia_agent", "nav_bake").entered();
        gather(world)
    };
    let triangle_count = triangles.len();
    let (job, handle) =
        world
            .get_resource_or_insert_with(JobRegistry::default)
            .start(JOB_KIND, "navigation bake", false);
    world.insert_resource(NavBakeLast { id: job.clone() });
    let slot = slot_of(world);
    let started = Instant::now();
    if triangles.is_empty() {
        let output = failed_output(
            &job,
            params_build,
            settings,
            0,
            Some(level),
            scope.name(),
            started,
        );
        publish(&slot, &handle, output);
        world.insert_resource(NavBakeWorker {
            join: None,
            job: job.clone(),
        });
        return Ok(json!({ "job": job, "state": "done" }));
    }
    let hold = world.get_resource::<NavBakeHold>().cloned();
    let wait = hold
        .as_ref()
        .is_some_and(|hook| hook.hold.load(Ordering::Acquire));
    let scope_name = scope.name();
    let params_if_spawn_fails = params_build.clone();
    let job_for_worker = job.clone();
    let handle_for_worker = handle.clone();
    let slot_for_worker = Arc::clone(&slot);
    let spawned = std::thread::Builder::new()
        .name("nav_bake".to_owned())
        .spawn(move || {
            let output = failed_output(
                &job_for_worker,
                params_build.clone(),
                settings,
                triangle_count,
                Some(level),
                scope_name,
                started,
            );
            let mut guard = FailIfRunning {
                handle: handle_for_worker.clone(),
                slot: Arc::clone(&slot_for_worker),
                output,
                armed: true,
            };
            if let Some(hook) = hold {
                hook.entered.store(true, Ordering::Release);
                while hook.hold.load(Ordering::Acquire) {
                    std::hint::spin_loop();
                }
            }
            let _worker = tracing::info_span!(target: "regia_agent", "nav_bake_worker").entered();
            let built = NavTileCache::build(
                NavTileCacheParams {
                    build: params_build.clone(),
                    tile_size,
                },
                &triangles,
            );
            let mut output = guard.output.clone();
            output.bake_ms = elapsed_ms(started);
            match built {
                Ok(cache) => match counts(&cache, &scope) {
                    Ok((polys, tiles)) => {
                        output.mesh = Some(cache.mesh().clone());
                        output.polys = polys;
                        output.tiles = tiles;
                        output.ok = true;
                        output.reason = None;
                    }
                    Err(()) => {
                        output.mesh = Some(cache.mesh().clone());
                        output.ok = false;
                        output.reason = Some("bake_failed".to_owned());
                    }
                },
                Err(_) => {
                    output.ok = false;
                    output.reason = Some("bake_failed".to_owned());
                }
            }
            publish(&slot_for_worker, &handle_for_worker, output);
            guard.armed = false;
        });
    let join = match spawned {
        Ok(join) => join,
        Err(_) => {
            let output = failed_output(
                &job,
                params_if_spawn_fails,
                settings,
                triangle_count,
                Some(level),
                scope_name,
                started,
            );
            publish(&slot, &handle, output);
            world.insert_resource(NavBakeWorker {
                join: None,
                job: job.clone(),
            });
            return Ok(json!({ "job": job, "state": "done" }));
        }
    };
    if wait && let Some(hook) = world.get_resource::<NavBakeHold>() {
        let entered = Arc::clone(&hook.entered);
        while !entered.load(Ordering::Acquire) {
            if join.is_finished() {
                break;
            }
            std::hint::spin_loop();
        }
    }
    let state = if join.is_finished() { "done" } else { "running" };
    world.insert_resource(NavBakeWorker {
        join: Some(join),
        job: job.clone(),
    });
    Ok(json!({ "job": job, "state": state }))
}
