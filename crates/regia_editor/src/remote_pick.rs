// SPDX-License-Identifier: MPL-2.0
//! Picking and a free camera in a separate-process Game tab (ADR-13624).
//!
//! **Pick** turns a click on the tab's picture into a selection in the remote world: the click's
//! place on the picture becomes a `u`/`v` point of the game's image, the game process answers what
//! lies under it, and the remote Outliner shows that process with the entity selected. The game's
//! own picking does the work, over its connection's thread:
//!
//! - `seeing.pick_entity` reads the game's GPU picking buffer at the pixel, so whatever is drawn on
//!   top is found, flat sprites included; a game without the buffer refuses and the step is left
//!   out;
//! - `camera.raycast` casts the camera's ray over meshes and terrain; casting again with the hits so
//!   far in `skip` lists what lies behind, nearest first, at most [`MAX_PICK_STACK`] entities.
//!
//! Entities locked in the edit world (the Outliner's lock or a locked layer) are matched to the
//! game's entities by path (names from the root down, as Copy path writes them) and skipped. One
//! hit is selected at once; several open a list to choose from (Esc closes it).
//!
//! **Free camera** spawns an editor camera in the game: a copy of the game camera's `Camera` with a
//! higher draw order ([`FREE_CAMERA_ORDER_OFFSET`] over the game's), placed where the game camera
//! looks from. It draws over the game camera until it is turned off, when it is despawned. While it
//! is on and the picture has focus, the keys W A S D Q E move it, a secondary drag turns it and the
//! scroll wheel sets its speed; the game gets no input then. Pose updates go as one
//! `scene.apply_edits` at a time, the latest pose winning.
//!
//! Neither tool edits the edit world, so neither adds an undo step. The free camera lives in the
//! running game and ends with it.
//!
//! Agents call `editor.game_pick` and `editor.game_free_camera` (`book/agents/live-edit.md`).

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::mpsc::RecvTimeoutError;
use std::time::{Duration, Instant};

use regia_agent::protocol::{INVALID_PARAMS, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_core::math::{Quat, Vec3};
use regia_ecs::prelude::*;
use regia_ecs::reflect::serde::TypedReflectSerializer;
use regia_ecs::reflect::{AppTypeRegistry, TypeRegistry};
use regia_scene::prelude::{Name, Transform};
use serde_json::{Value, json};

use crate::pie_process::{PieProcesses, ProcessRole};
use crate::remote_world::{self, Answer, Job, JobKind, RemoteError, RemoteRow, RemoteTransport, Worker};
use crate::viewport_agent::Handler;

/// The most entities one pick lists.
pub const MAX_PICK_STACK: usize = 8;

/// The most `camera.raycast` calls one pick makes (hits on locked entities cost a cast each).
pub const MAX_PICK_CASTS: usize = 32;

/// The free camera's entity name in the game.
pub const FREE_CAMERA_NAME: &str = "Editor free camera";

/// How far above the game camera's order the free camera draws.
pub const FREE_CAMERA_ORDER_OFFSET: i64 = 10_000;

/// The free camera's speed at first, meters per second.
pub const DEFAULT_SPEED: f32 = 5.0;

/// The scene type path of `Transform`.
const TRANSFORM_KEY: &str = "regia_scene::transform::Transform";

/// The longest an agent call waits for the game.
const WAIT_LIMIT: Duration = Duration::from_secs(30);

/// Radians the free camera turns per point of secondary drag.
const LOOK_PER_POINT: f32 = 0.004;

/// The free camera's pitch stops short of straight up or down.
const PITCH_LIMIT: f32 = std::f32::consts::FRAC_PI_2 - 0.01;

/// The most rows a pick reads to match locked entities by path.
const LOCK_ROWS: usize = 4096;

/// The agent error codes of the Game tab tools (`book/agents/live-edit.md`).
pub mod codes {
    /// `process` is not `server` or `client <k>`.
    pub const BAD_PROCESS: &str = "game_pick_bad_process";
    /// No running PIE process of that role with an agent connection.
    pub const NO_PROCESS: &str = "game_pick_no_process";
    /// `u`/`v` missing or outside `0..=1`.
    pub const BAD_POINT: &str = "game_pick_bad_point";
    /// `choose` names no hit.
    pub const BAD_CHOICE: &str = "game_pick_bad_choice";
    /// The game has no camera to copy (or its `Camera` is not reflected).
    pub const NO_CAMERA: &str = "free_camera_no_camera";
    /// A move was asked with the free camera off.
    pub const CAMERA_OFF: &str = "free_camera_off";
    /// `move` or `speed` is malformed.
    pub const BAD_MOVE: &str = "free_camera_bad_move";

    /// Every code, for the book page and its test.
    pub const ALL: &[&str] = &[
        BAD_PROCESS,
        NO_PROCESS,
        BAD_POINT,
        BAD_CHOICE,
        NO_CAMERA,
        CAMERA_OFF,
        BAD_MOVE,
    ];
}

fn error(code: &'static str, message: impl Into<String>) -> RpcError {
    RpcError::new(INVALID_PARAMS, code, message, "see book/agents/live-edit.md")
}

// ---------------------------------------------------------------------------
// Free camera math
// ---------------------------------------------------------------------------

/// Where the free camera is and where it looks: yaw about +Y, then pitch about the camera's +X;
/// yaw 0 and pitch 0 look down −Z.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FlyPose {
    /// The eye, world space.
    pub eye: Vec3,
    /// Radians about +Y.
    pub yaw: f32,
    /// Radians about the camera's +X, within ±(π/2 − 0.01).
    pub pitch: f32,
}

impl FlyPose {
    /// The pose at `eye` looking along `direction` (any length; zero looks down −Z).
    #[must_use]
    pub fn looking(eye: Vec3, direction: Vec3) -> Self {
        let d = direction.normalize_or_zero();
        if d == Vec3::ZERO {
            return Self {
                eye,
                yaw: 0.0,
                pitch: 0.0,
            };
        }
        Self {
            eye,
            yaw: (-d.x).atan2(-d.z),
            pitch: d.y.clamp(-1.0, 1.0).asin().clamp(-PITCH_LIMIT, PITCH_LIMIT),
        }
    }

    /// The camera's rotation.
    #[must_use]
    pub fn rotation(&self) -> Quat {
        Quat::from_rotation_y(self.yaw) * Quat::from_rotation_x(self.pitch)
    }

    /// The way it looks (unit length).
    #[must_use]
    pub fn forward(&self) -> Vec3 {
        self.rotation() * Vec3::NEG_Z
    }

    /// Its transform (scale one).
    #[must_use]
    pub fn transform(&self) -> Transform {
        Transform {
            translation: self.eye,
            rotation: self.rotation(),
            ..Default::default()
        }
    }
}

/// One step of free camera input: movement axes in `-1..=1` (forward, right, world up) and the
/// turn in radians.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct FlyInput {
    /// +1 forward, −1 back.
    pub forward: f32,
    /// +1 right, −1 left.
    pub right: f32,
    /// +1 up, −1 down (world up).
    pub up: f32,
    /// Radians added to the yaw.
    pub yaw: f32,
    /// Radians added to the pitch.
    pub pitch: f32,
}

impl FlyInput {
    /// Whether it moves or turns at all.
    #[must_use]
    pub fn is_idle(&self) -> bool {
        *self == Self::default()
    }
}

/// The pose after `input` for `dt` seconds at `speed` meters per second: turns first, then moves
/// along the turned camera's forward and right and the world's up. Diagonal moves are not faster.
#[must_use]
pub fn fly(pose: FlyPose, input: FlyInput, speed: f32, dt: f32) -> FlyPose {
    let mut next = pose;
    next.yaw = (pose.yaw + input.yaw).rem_euclid(std::f32::consts::TAU);
    next.pitch = (pose.pitch + input.pitch).clamp(-PITCH_LIMIT, PITCH_LIMIT);
    let axes = Vec3::new(input.right, input.up, input.forward).clamp(Vec3::splat(-1.0), Vec3::splat(1.0));
    let rotation = next.rotation();
    let way = rotation * Vec3::X * axes.x + Vec3::Y * axes.y + rotation * Vec3::NEG_Z * axes.z;
    let step = speed.max(0.0) * dt.max(0.0);
    if way.length_squared() > 0.0 && step > 0.0 {
        next.eye = pose.eye + way.clamp_length_max(1.0) * step;
    }
    next
}

// ---------------------------------------------------------------------------
// Jobs
// ---------------------------------------------------------------------------

/// One entity under the cursor.
#[derive(Debug, Clone, PartialEq)]
pub struct Hit {
    /// The runtime entity.
    pub entity: u64,
    /// Its name when known.
    pub name: Option<String>,
    /// Meters along the ray (`None` for the picking buffer's hit).
    pub distance: Option<f64>,
    /// `"buffer"` (the GPU picking buffer) or `"ray"` (`camera.raycast`).
    pub via: &'static str,
}

impl Hit {
    fn label(&self) -> String {
        match self.name.as_deref().filter(|n| !n.is_empty()) {
            Some(name) => name.to_owned(),
            None => format!("Entity {}", self.entity),
        }
    }

    fn to_json(&self) -> Value {
        json!({ "entity": self.entity, "name": self.name, "distance": self.distance, "via": self.via })
    }
}

/// What a pick found.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PickOutcome {
    /// Nearest (topmost) first.
    pub hits: Vec<Hit>,
    /// Hits left out because their entity is locked in the edit world.
    pub skipped_locked: usize,
}

/// The free camera, while it is on.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FreeCamera {
    /// Its entity in the game.
    pub entity: u64,
    /// The game camera it copied.
    pub game_camera: u64,
    /// Its pose as last asked.
    pub pose: FlyPose,
}

/// Why the free camera did not start.
#[derive(Debug, Clone)]
enum StartFail {
    Remote(RemoteError),
    NoCamera(String),
}

/// What a tools job answered.
enum ToolAnswer {
    Picked(Result<PickOutcome, RemoteError>),
    CameraOn(Result<FreeCamera, StartFail>),
    Moved(Result<(), RemoteError>),
    CameraOff(Result<(), RemoteError>),
}

/// The game's rows by path (names from the root down), for matching locked entities.
fn row_paths(transport: &mut dyn RemoteTransport) -> Result<HashMap<u64, String>, RemoteError> {
    let answer = transport.call("scene.query_entities", json!({ "limit": LOCK_ROWS }))?;
    let rows: Vec<RemoteRow> = answer
        .get("entities")
        .and_then(Value::as_array)
        .map(|list| {
            list.iter()
                .filter_map(|e| {
                    Some(RemoteRow {
                        entity: e.get("entity")?.as_u64()?,
                        name: e.get("name").and_then(Value::as_str).map(str::to_owned),
                        kind: None,
                        parent: e.get("parent").and_then(Value::as_u64),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    Ok(rows
        .iter()
        .filter_map(|r| Some((r.entity, crate::remote_branch::remote_path(&rows, r.entity)?)))
        .collect())
}

/// The job of a pick at `u`/`v` of an image of `size` pixels, skipping entities at `locked` paths.
fn pick_job(u: f64, v: f64, size: Option<(u32, u32)>, locked: HashSet<String>) -> Job {
    Box::new(move |transport: &mut dyn RemoteTransport| -> Answer {
        let _span = tracing::debug_span!(target: "regia_editor", "game_pick").entered();
        Box::new(ToolAnswer::Picked(pick_now(transport, u, v, size, &locked)))
    })
}

fn pick_now(
    transport: &mut dyn RemoteTransport,
    u: f64,
    v: f64,
    size: Option<(u32, u32)>,
    locked: &HashSet<String>,
) -> Result<PickOutcome, RemoteError> {
    let paths = if locked.is_empty() {
        HashMap::new()
    } else {
        row_paths(transport)?
    };
    let is_locked = |entity: u64| paths.get(&entity).is_some_and(|p| locked.contains(p));
    let mut out = PickOutcome::default();
    let mut skip: Vec<u64> = Vec::new();
    // The picking buffer's answer is what is drawn on top, flat sprites included.
    if let Some((w, h)) = size.filter(|(w, h)| *w > 0 && *h > 0) {
        let x = (u * f64::from(w)).floor().min(f64::from(w - 1));
        let y = (v * f64::from(h)).floor().min(f64::from(h - 1));
        if let Ok(answer) = transport.call("seeing.pick_entity", json!({ "x": x, "y": y }))
            && let Some(entity) = answer.get("entity").and_then(Value::as_u64)
        {
            if is_locked(entity) {
                out.skipped_locked += 1;
            } else {
                out.hits.push(Hit {
                    entity,
                    name: answer.get("name").and_then(Value::as_str).map(str::to_owned),
                    distance: None,
                    via: "buffer",
                });
            }
            skip.push(entity);
        }
    }
    let mut params = json!({ "u": u, "v": v });
    if let Some((w, h)) = size.filter(|(w, h)| *w > 0 && *h > 0) {
        params["width"] = json!(w);
        params["height"] = json!(h);
    }
    for _ in 0..MAX_PICK_CASTS {
        if out.hits.len() >= MAX_PICK_STACK {
            break;
        }
        params["skip"] = json!(skip);
        let answer = transport.call("camera.raycast", params.clone())?;
        let Some(hit) = answer.get("hit").filter(|h| !h.is_null()) else {
            break;
        };
        let Some(entity) = hit.get("entity").and_then(Value::as_u64) else {
            break;
        };
        if skip.contains(&entity) {
            break;
        }
        skip.push(entity);
        if is_locked(entity) {
            out.skipped_locked += 1;
            continue;
        }
        out.hits.push(Hit {
            entity,
            name: hit.get("name").and_then(Value::as_str).map(str::to_owned),
            distance: hit.get("distance").and_then(Value::as_f64),
            via: "ray",
        });
    }
    Ok(out)
}

/// The JSON a game reads for `transform` (the reflect serializer's plain form).
fn transform_json(registry: &TypeRegistry, transform: &Transform) -> Result<Value, String> {
    serde_json::to_value(TypedReflectSerializer::new(
        transform.as_partial_reflect(),
        registry,
    ))
    .map_err(|e| e.to_string())
}

fn vec3_of(value: Option<&Value>) -> Option<Vec3> {
    let list = value?.as_array()?;
    let get = |i: usize| list.get(i).and_then(Value::as_f64).map(|f| f as f32);
    Some(Vec3::new(get(0)?, get(1)?, get(2)?))
}

/// The job that starts the free camera over the game camera.
fn camera_on_job(registry: AppTypeRegistry) -> Job {
    Box::new(move |transport: &mut dyn RemoteTransport| -> Answer {
        Box::new(ToolAnswer::CameraOn(camera_on_now(transport, &registry)))
    })
}

fn camera_on_now(
    transport: &mut dyn RemoteTransport,
    registry: &AppTypeRegistry,
) -> Result<FreeCamera, StartFail> {
    let ray = transport
        .call("camera.raycast", json!({ "u": 0.5, "v": 0.5, "ray_only": true }))
        .map_err(|e| match e {
            RemoteError::Refused(why) => StartFail::NoCamera(why),
            other => StartFail::Remote(other),
        })?;
    let game_camera = ray
        .get("camera")
        .and_then(Value::as_u64)
        .ok_or_else(|| StartFail::NoCamera("the game answered no camera".to_owned()))?;
    let origin = vec3_of(ray.get("origin")).unwrap_or(Vec3::ZERO);
    let direction = vec3_of(ray.get("direction")).unwrap_or(Vec3::NEG_Z);
    let entity = transport
        .call("scene.get_entity", json!({ "entity": game_camera }))
        .map_err(StartFail::Remote)?;
    let (camera_type, mut camera) = entity
        .get("components")
        .and_then(Value::as_object)
        .and_then(|components| {
            components.values().find_map(|c| {
                let path = c.get("type")?.as_str()?;
                if !path.ends_with("::Camera") {
                    return None;
                }
                Some((path.to_owned(), c.get("value")?.clone()))
            })
        })
        .ok_or_else(|| {
            StartFail::NoCamera(format!("entity {game_camera} has no reflected Camera to copy"))
        })?;
    let order = camera.get("order").and_then(Value::as_i64).unwrap_or(0);
    let raised = order
        .saturating_add(FREE_CAMERA_ORDER_OFFSET)
        .clamp(i64::from(i32::MIN), i64::from(i32::MAX));
    if let Some(fields) = camera.as_object_mut() {
        fields.insert("order".to_owned(), json!(raised));
    }
    let pose = FlyPose::looking(origin, direction);
    let transform = transform_json(&registry.read(), &pose.transform()).map_err(StartFail::NoCamera)?;
    let spawned = transport
        .call(
            "scene.spawn",
            json!({
                "name": FREE_CAMERA_NAME,
                "components": { camera_type: camera, TRANSFORM_KEY: transform },
            }),
        )
        .map_err(StartFail::Remote)?;
    let entity = spawned.get("entity").and_then(Value::as_u64).ok_or_else(|| {
        StartFail::Remote(RemoteError::Refused("scene.spawn answered no entity".to_owned()))
    })?;
    Ok(FreeCamera {
        entity,
        game_camera,
        pose,
    })
}

/// The job that moves the free camera to `transform` (its reflect JSON).
fn move_job(entity: u64, transform: Value) -> Job {
    Box::new(move |transport: &mut dyn RemoteTransport| -> Answer {
        let edit =
            json!({ "op": "set_property", "entity": entity, "component": TRANSFORM_KEY, "value": transform });
        let out = transport
            .call("scene.apply_edits", json!({ "edits": [edit] }))
            .map(|_| ());
        Box::new(ToolAnswer::Moved(out))
    })
}

/// The job that despawns the free camera.
fn camera_off_job(entity: u64) -> Job {
    Box::new(move |transport: &mut dyn RemoteTransport| -> Answer {
        let out = transport
            .call("scene.despawn", json!({ "entity": entity }))
            .map(|_| ());
        Box::new(ToolAnswer::CameraOff(out))
    })
}

// ---------------------------------------------------------------------------
// Per-process state
// ---------------------------------------------------------------------------

/// What the job in flight is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Purpose {
    Pick,
    CameraOn,
    Move,
    CameraOff,
}

/// A pick the panel asked for, queued when the connection is free.
#[derive(Debug, Clone, Copy, PartialEq)]
struct PickRequest {
    u: f64,
    v: f64,
    size: Option<(u32, u32)>,
    add: bool,
    at: egui::Pos2,
}

/// The list of overlapping hits the panel shows after a pick.
#[derive(Debug, Clone, PartialEq)]
pub struct Choices {
    /// The hits, nearest first.
    pub hits: Vec<Hit>,
    /// Add the chosen one to the selection.
    pub add: bool,
    at: egui::Pos2,
    focus_first: bool,
}

/// The tools of one process's Game tab (view state: never on the undo stack).
pub struct ProcessTools {
    /// Clicks on the picture pick instead of going to the game.
    pub pick: bool,
    /// The free camera, while it is on.
    pub free: Option<FreeCamera>,
    /// The free camera's speed, meters per second.
    pub speed: f32,
    /// The overlap list shown after a pick.
    pub choices: Option<Choices>,
    /// The last outcome, shown under the toolbar.
    pub status: Option<Result<String, String>>,
    /// The last pick's outcome.
    pub last_pick: Option<PickOutcome>,
    last_error: Option<RpcError>,
    source: String,
    dir: Option<PathBuf>,
    worker: Option<Worker>,
    preset: bool,
    in_flight: Option<(u64, Purpose)>,
    pending_pick: Option<PickRequest>,
    pending_camera: Option<bool>,
    pending_select: Option<(Vec<u64>, bool)>,
    sent_pose: Option<FlyPose>,
    input_frame: Option<u64>,
}

impl ProcessTools {
    fn new(source: String, dir: Option<PathBuf>) -> Self {
        Self {
            pick: false,
            free: None,
            speed: DEFAULT_SPEED,
            choices: None,
            status: None,
            last_pick: None,
            last_error: None,
            source,
            dir,
            worker: None,
            preset: false,
            in_flight: None,
            pending_pick: None,
            pending_camera: None,
            pending_select: None,
            sent_pose: None,
            input_frame: None,
        }
    }

    /// Whether the game's input is held back (a tool owns the picture's clicks or keys).
    #[must_use]
    pub fn holds_input(&self) -> bool {
        self.pick || self.free.is_some()
    }

    /// Whether a job is in flight.
    #[must_use]
    pub fn busy(&self) -> bool {
        self.in_flight.is_some()
    }

    fn worker(&mut self) -> Option<&mut Worker> {
        if self.worker.is_none() {
            let dir = self.dir.clone()?;
            self.worker = Some(Worker::start(&self.source, Some(dir), None));
        }
        self.worker.as_mut()
    }

    fn queue(&mut self, purpose: Purpose, job: Job) -> Result<u64, String> {
        let worker = self
            .worker()
            .ok_or_else(|| "this process has no agent connection".to_owned())?;
        match worker.queue(JobKind::Call, job) {
            Ok(ticket) => {
                self.in_flight = Some((ticket, purpose));
                Ok(ticket)
            }
            Err(remote_world::QueueError::Full) => Err("the connection is busy; try again".to_owned()),
            Err(remote_world::QueueError::Closed(err)) => {
                self.worker = None;
                Err(err.to_string())
            }
        }
    }

    /// Applies a finished job's answer.
    fn absorb(&mut self, ticket: u64, out: Answer) {
        if self.in_flight.is_some_and(|(t, _)| t == ticket) {
            self.in_flight = None;
        }
        let Ok(answer) = out.downcast::<ToolAnswer>() else {
            return;
        };
        match *answer {
            ToolAnswer::Picked(Ok(outcome)) => {
                let request = self.pending_pick.take();
                let add = request.is_some_and(|r| r.add);
                let at = request.map_or(egui::Pos2::ZERO, |r| r.at);
                self.status = Some(Ok(pick_summary(&outcome)));
                self.last_error = None;
                if outcome.hits.len() > 1 {
                    self.choices = Some(Choices {
                        hits: outcome.hits.clone(),
                        add,
                        at,
                        focus_first: true,
                    });
                } else {
                    let ids: Vec<u64> = outcome.hits.iter().map(|h| h.entity).collect();
                    self.pending_select = Some((ids, add));
                }
                self.last_pick = Some(outcome);
            }
            ToolAnswer::Picked(Err(err)) => {
                self.pending_pick = None;
                self.status = Some(Err(err.to_string()));
                self.last_error = Some(err.rpc());
            }
            ToolAnswer::CameraOn(Ok(free)) => {
                self.sent_pose = Some(free.pose);
                self.free = Some(free);
                self.status = None;
                self.last_error = None;
            }
            ToolAnswer::CameraOn(Err(StartFail::NoCamera(why))) => {
                self.status = Some(Err(why.clone()));
                self.last_error = Some(error(codes::NO_CAMERA, why));
            }
            ToolAnswer::CameraOn(Err(StartFail::Remote(err))) => {
                self.status = Some(Err(err.to_string()));
                self.last_error = Some(err.rpc());
            }
            ToolAnswer::Moved(Ok(())) => {
                self.last_error = None;
            }
            ToolAnswer::Moved(Err(err)) => {
                self.status = Some(Err(err.to_string()));
                self.last_error = Some(err.rpc());
            }
            ToolAnswer::CameraOff(out) => {
                self.free = None;
                self.sent_pose = None;
                if let Err(err) = out {
                    self.status = Some(Err(err.to_string()));
                    self.last_error = Some(err.rpc());
                } else {
                    self.last_error = None;
                }
            }
        }
    }

    /// Applies every finished answer without waiting.
    fn drain(&mut self) {
        let finished = self.worker.as_ref().map(Worker::drain).unwrap_or_default();
        for done in finished {
            self.absorb(done.ticket, done.out);
        }
    }

    /// Waits for the job `ticket`, applying every answer that comes back meanwhile.
    fn wait_for(&mut self, ticket: u64) -> Result<(), RemoteError> {
        let deadline = Instant::now() + WAIT_LIMIT;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let Some(worker) = self.worker.as_ref() else {
                return Err(RemoteError::Connection("the connection's thread stopped".into()));
            };
            match worker.recv(left) {
                Ok(done) => {
                    let mine = done.ticket == ticket;
                    self.absorb(done.ticket, done.out);
                    if mine {
                        return Ok(());
                    }
                }
                Err(RecvTimeoutError::Timeout) => {
                    return Err(RemoteError::Connection(format!(
                        "the game did not answer in {} s",
                        WAIT_LIMIT.as_secs()
                    )));
                }
                Err(RecvTimeoutError::Disconnected) => {
                    self.worker = None;
                    self.in_flight = None;
                    return Err(RemoteError::Connection("the connection's thread stopped".into()));
                }
            }
        }
    }

    /// Waits for the job in flight, if any.
    fn settle(&mut self) -> Result<(), RemoteError> {
        match self.in_flight {
            Some((ticket, _)) => self.wait_for(ticket),
            None => Ok(()),
        }
    }
}

fn pick_summary(outcome: &PickOutcome) -> String {
    match (outcome.hits.len(), outcome.skipped_locked) {
        (0, 0) => tr!(
            "ed-remote-pick-nothing-under-the-cursor",
            "Nothing under the cursor."
        ),
        (0, locked) => tr!(
            "ed-remote-pick-only-locked-entities",
            "Only locked entities under the cursor ({ $locked } skipped).",
            locked = locked
        ),
        (n, locked) => tr!(
            "ed-remote-pick-found",
            "{ $n } under the cursor, { $locked } locked skipped.",
            n = n,
            locked = locked
        ),
    }
}

/// The Game tab tools of every process (an edit-world resource).
#[derive(Resource, Default)]
pub struct GameTools {
    tools: HashMap<String, ProcessTools>,
}

impl GameTools {
    /// The tools of `role`, when its tab has used any.
    #[must_use]
    pub fn get(&self, role: ProcessRole) -> Option<&ProcessTools> {
        self.tools.get(&crate::profiler_source::role_name(role))
    }

    /// Makes `role`'s tools talk to the game through `transport`, its entities shown as remote
    /// source `source` (tests, and tools that hold their own connection).
    pub fn set_transport(&mut self, role: ProcessRole, source: &str, transport: Box<dyn RemoteTransport>) {
        let mut tools = ProcessTools::new(source.to_owned(), None);
        tools.worker = Some(Worker::start(source, None, Some(transport)));
        tools.preset = true;
        self.tools.insert(crate::profiler_source::role_name(role), tools);
    }

    /// Waits until `role`'s job in flight answers and applies it (tests and agent calls).
    ///
    /// # Errors
    /// The connection failed or timed out.
    pub fn settle(&mut self, role: ProcessRole) -> Result<(), RemoteError> {
        match self.tools.get_mut(&crate::profiler_source::role_name(role)) {
            Some(tools) => tools.settle(),
            None => Ok(()),
        }
    }
}

/// The tools of `role`, created for its running process; an entry made by
/// [`GameTools::set_transport`] stands without a process.
fn tools_for<'a>(
    world: &World,
    all: &'a mut GameTools,
    role: ProcessRole,
) -> Result<&'a mut ProcessTools, RpcError> {
    let key = crate::profiler_source::role_name(role);
    let dir = world
        .get_resource::<PieProcesses>()
        .and_then(|p| p.agent_dir(role));
    let source = remote_world::process_source_id(role);
    let preset = all.tools.get(&key).is_some_and(|t| t.preset);
    if !preset {
        let Some(dir) = dir else {
            all.tools.remove(&key);
            return Err(error(
                codes::NO_PROCESS,
                format!("no running PIE process `{key}` with an agent connection (editor.pie_processes)"),
            ));
        };
        let entry = all
            .tools
            .entry(key.clone())
            .or_insert_with(|| ProcessTools::new(source.clone(), None));
        if entry.dir.as_ref() != Some(&dir) {
            // First use, or a new process: a new connection, and nothing of the last run's game.
            entry.dir = Some(dir);
            entry.source = source;
            entry.worker = None;
            entry.in_flight = None;
            entry.free = None;
            entry.sent_pose = None;
            entry.choices = None;
            entry.pending_pick = None;
        }
    }
    all.tools
        .get_mut(&key)
        .ok_or_else(|| error(codes::NO_PROCESS, format!("no tools for `{key}`")))
}

// ---------------------------------------------------------------------------
// Edit-world side
// ---------------------------------------------------------------------------

/// The paths (names from the root down, as Copy path writes them) of entities locked in the edit
/// world: what a pick skips. Unnamed entities have no path to match.
#[must_use]
pub fn locked_paths(world: &mut World) -> HashSet<String> {
    let _span = tracing::debug_span!(target: "regia_editor", "game_pick_locked_paths").entered();
    let named: Vec<Entity> = {
        let mut query = world.query_filtered::<Entity, With<Name>>();
        query.iter(world).collect()
    };
    let step = |world: &World, entity: Entity| -> Option<String> {
        let name = world.get::<Name>(entity)?.as_str();
        (!name.is_empty()).then(|| name.replace('/', "\\/"))
    };
    let mut out = HashSet::new();
    for entity in named {
        if !crate::viewport_ops::is_locked(world, entity) {
            continue;
        }
        let mut steps = Vec::new();
        let mut whole = true;
        for e in crate::hierarchy_ops::ancestors(world, entity)
            .into_iter()
            .rev()
            .chain([entity])
        {
            match step(world, e) {
                Some(s) => steps.push(s),
                None => {
                    whole = false;
                    break;
                }
            }
        }
        if whole {
            out.insert(steps.join("/"));
        }
    }
    out
}

/// Shows `role`'s process in the remote world with `entities` selected (`add`: toggled into the
/// selection). `wait`: read the selection back before answering (the agent path).
fn select_in_remote(
    world: &mut World,
    source: &str,
    entities: &[u64],
    add: bool,
    wait: bool,
) -> Result<(), RpcError> {
    if remote_world::current(world).id != source {
        remote_world::select_source(world, source)?;
    }
    if wait {
        remote_world::select_entities(world, entities, add);
    } else {
        remote_world::pick_entities(world, entities, add);
    }
    Ok(())
}

/// Queues what the panel asked for and applies what came back: picks, the overlap list's choice,
/// the free camera's start, stop and moves.
fn run_pending(world: &mut World, tools: &mut ProcessTools) {
    tools.drain();
    if let Some((ids, add)) = tools.pending_select.take() {
        let source = tools.source.clone();
        if let Err(err) = select_in_remote(world, &source, &ids, add, false) {
            tools.status = Some(Err(err.message));
        }
    }
    if tools.busy() {
        return;
    }
    if let Some(on) = tools.pending_camera.take() {
        let queued = match (on, tools.free) {
            (true, None) => match world.get_resource::<AppTypeRegistry>() {
                Some(registry) => tools.queue(Purpose::CameraOn, camera_on_job(registry.clone())),
                None => Err("no type registry".to_owned()),
            },
            (false, Some(free)) => tools.queue(Purpose::CameraOff, camera_off_job(free.entity)),
            _ => Ok(0),
        };
        if let Err(err) = queued {
            tools.status = Some(Err(err));
        }
        return;
    }
    if let Some(request) = tools.pending_pick
        && tools.in_flight.is_none()
        && !tools.last_pick_queued()
    {
        let locked = locked_paths(world);
        if let Err(err) = tools.queue(
            Purpose::Pick,
            pick_job(request.u, request.v, request.size, locked),
        ) {
            tools.pending_pick = None;
            tools.status = Some(Err(err));
        }
        return;
    }
    if let Some(free) = tools.free
        && tools.sent_pose != Some(free.pose)
    {
        let registry = world.get_resource::<AppTypeRegistry>().cloned();
        let value = registry
            .ok_or_else(|| "no type registry".to_owned())
            .and_then(|r| transform_json(&r.read(), &free.pose.transform()));
        match value {
            Ok(value) => {
                if tools.queue(Purpose::Move, move_job(free.entity, value)).is_ok() {
                    tools.sent_pose = Some(free.pose);
                }
            }
            Err(err) => tools.status = Some(Err(err)),
        }
    }
}

impl ProcessTools {
    /// Whether the pending pick was already sent (its answer clears it).
    fn last_pick_queued(&self) -> bool {
        self.in_flight.is_some_and(|(_, p)| p == Purpose::Pick)
    }
}

// ---------------------------------------------------------------------------
// Panel
// ---------------------------------------------------------------------------

/// What the Game tab tells the tools about its picture this pass.
pub struct Picture {
    /// The picture's rectangle on screen.
    pub rect: egui::Rect,
    /// The game image's size in pixels (`(0, 0)` when not known yet).
    pub source: (u32, u32),
    /// The picture was clicked this pass (the primary button).
    pub clicked: Option<egui::Pos2>,
    /// The picture has keyboard focus.
    pub focused: bool,
}

/// The Game tab's tool buttons (Pick, Free camera) for `role`; `running`: its process is up.
pub fn toolbar(ui: &mut egui::Ui, tools: &mut GameTools, role: ProcessRole, running: bool) {
    let key = crate::profiler_source::role_name(role);
    let entry = tools.tools.get(&key);
    let enabled = running || entry.is_some_and(|t| t.preset);
    let (pick, free, busy) = entry.map_or((false, false, false), |t| (t.pick, t.free.is_some(), t.busy()));
    let clicked = ui
        .add_enabled_ui(enabled, |ui| tool_buttons(ui, pick, free))
        .inner;
    let (pick_clicked, free_clicked) = clicked;
    if !(pick_clicked || free_clicked) {
        return;
    }
    let entry = tools
        .tools
        .entry(key)
        .or_insert_with(|| ProcessTools::new(remote_world::process_source_id(role), None));
    if pick_clicked {
        entry.pick = !entry.pick;
        entry.choices = None;
    }
    if free_clicked && !(busy && entry.pending_camera.is_some()) {
        entry.pending_camera = Some(!free);
    }
}

/// The two toggles; answers which was clicked.
fn tool_buttons(ui: &mut egui::Ui, pick: bool, free: bool) -> (bool, bool) {
    let pick_clicked = crate::agent_parity::action_selectable(
        ui,
        &crate::agent_parity::GAME_PICK,
        &crate::agent_parity::GAME_PICK.label_text(),
        pick,
    )
    .on_hover_text(tr!(
        "ed-remote-pick-hover",
        "Click the picture to select what is under the cursor in the remote world"
    ))
    .clicked();
    let free_clicked = crate::agent_parity::action_selectable(
        ui,
        &crate::agent_parity::GAME_FREE_CAMERA,
        &crate::agent_parity::GAME_FREE_CAMERA.label_text(),
        free,
    )
    .on_hover_text(tr!(
        "ed-remote-pick-free-camera-hover",
        "Fly an editor camera over the game camera: W A S D Q E move, a right drag turns, the wheel sets the speed"
    ))
    .clicked();
    (pick_clicked, free_clicked)
}

/// The free camera's input this pass: held keys and a secondary drag.
fn fly_input(input: &egui::InputState) -> FlyInput {
    let axis = |plus: egui::Key, minus: egui::Key| {
        f32::from(u8::from(input.key_down(plus))) - f32::from(u8::from(input.key_down(minus)))
    };
    let look = if input.pointer.secondary_down() {
        input.pointer.delta()
    } else {
        egui::Vec2::ZERO
    };
    FlyInput {
        forward: axis(egui::Key::W, egui::Key::S),
        right: axis(egui::Key::D, egui::Key::A),
        up: axis(egui::Key::E, egui::Key::Q),
        yaw: -look.x * LOOK_PER_POINT,
        pitch: -look.y * LOOK_PER_POINT,
    }
}

/// The tools' share of the Game tab after the picture: turns a click into a pick, flies the free
/// camera, shows the overlap list and the status, and runs what was asked. Answers whether the
/// game should get this pass's input.
pub fn after_picture(
    ui: &mut egui::Ui,
    world: &mut World,
    tools: &mut GameTools,
    role: ProcessRole,
    picture: &Picture,
) -> bool {
    let key = crate::profiler_source::role_name(role);
    if !tools.tools.contains_key(&key) {
        return true;
    }
    if !tools.tools.get(&key).is_some_and(|t| t.preset) {
        let all = &mut *tools;
        if tools_for(world, all, role).is_err() {
            // The process stopped: its free camera ended with it.
            return true;
        }
    }
    let Some(tools) = tools.tools.get_mut(&key) else {
        return true;
    };
    let frame = ui.ctx().cumulative_frame_nr();
    let first_pass = tools.input_frame != Some(frame);
    tools.input_frame = Some(frame);
    if first_pass {
        if tools.pick
            && let Some(pos) = picture.clicked
            && tools.choices.is_none()
            && tools.pending_pick.is_none()
        {
            let size = picture.rect.size().max(egui::vec2(1.0, 1.0));
            let u = f64::from(((pos.x - picture.rect.min.x) / size.x).clamp(0.0, 1.0));
            let v = f64::from(((pos.y - picture.rect.min.y) / size.y).clamp(0.0, 1.0));
            let add = ui.input(|i| i.modifiers.command);
            let source = Some(picture.source).filter(|(w, h)| *w > 0 && *h > 0);
            tools.pending_pick = Some(PickRequest {
                u,
                v,
                size: source,
                add,
                at: pos,
            });
        }
        if let Some(free) = tools.free.as_mut()
            && picture.focused
        {
            let (input, dt, scroll) =
                ui.input(|i| (fly_input(i), i.stable_dt.min(0.1), i.smooth_scroll_delta.y));
            if scroll != 0.0 {
                tools.speed = (tools.speed * 1.25_f32.powf(scroll / 50.0)).clamp(0.1, 500.0);
            }
            if !input.is_idle() {
                free.pose = fly(free.pose, input, tools.speed, dt);
                ui.ctx().request_repaint();
            }
        }
    }
    run_pending(world, tools);
    if tools.busy() || tools.pending_pick.is_some() {
        ui.ctx().request_repaint_after(Duration::from_millis(30));
    }
    choices_popup(ui, world, tools);
    if let Some(status) = tools.status.clone() {
        let tokens = crate::theme::tokens(world);
        match status {
            Ok(text) => ui.colored_label(tokens.muted, text),
            Err(text) => ui.colored_label(tokens.error, text),
        };
    }
    !tools.holds_input()
}

/// The overlap list: one row per hit, nearest first; choosing one selects it, Esc or Cancel closes.
fn choices_popup(ui: &mut egui::Ui, world: &mut World, tools: &mut ProcessTools) {
    let Some(choices) = tools.choices.clone() else {
        return;
    };
    let mut chosen = None;
    let mut cancel = ui.input(|i| i.key_pressed(egui::Key::Escape));
    let mut focused_first = false;
    egui::Area::new(ui.id().with(("game-pick-choices", &tools.source)))
        .order(egui::Order::Foreground)
        .fixed_pos(choices.at)
        .default_size(egui::vec2(200.0, 120.0))
        .show(ui.ctx(), |ui| {
            egui::Frame::popup(ui.style()).show(ui, |ui| {
                ui.label(tr!(
                    "ed-remote-pick-several-under-the-cursor",
                    "Several entities are under the cursor:"
                ));
                for (i, hit) in choices.hits.iter().enumerate() {
                    let text = match hit.distance {
                        Some(d) => format!("{} · {d:.2} m", hit.label()),
                        None => hit.label(),
                    };
                    let row = crate::agent_parity::action_selectable(
                        ui,
                        &crate::agent_parity::GAME_PICK_CHOICE,
                        &text,
                        false,
                    );
                    if i == 0 && (choices.focus_first || ui.memory(|m| m.focused().is_none())) {
                        row.request_focus();
                        focused_first = true;
                    }
                    if row.clicked() {
                        chosen = Some(hit.entity);
                    }
                }
                if crate::agent_parity::action_button(ui, &crate::agent_parity::GAME_PICK_CANCEL).clicked() {
                    cancel = true;
                }
            });
        });
    if focused_first && let Some(open) = tools.choices.as_mut() {
        open.focus_first = false;
    }
    if let Some(entity) = chosen {
        tools.choices = None;
        let source = tools.source.clone();
        if let Err(err) = select_in_remote(world, &source, &[entity], choices.add, false) {
            tools.status = Some(Err(err.message));
        }
    } else if cancel {
        tools.choices = None;
    }
}

// ---------------------------------------------------------------------------
// Agent methods
// ---------------------------------------------------------------------------

fn role_param(params: &Value) -> Result<ProcessRole, RpcError> {
    let text = params
        .get("process")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::wrong_type("process", "\"server\" or \"client <k>\""))?;
    crate::profiler_source::parse_role(text).ok_or_else(|| {
        error(
            codes::BAD_PROCESS,
            format!("`{text}` is not \"server\" or \"client <k>\""),
        )
    })
}

fn unit_param(params: &Value, name: &str) -> Result<f64, RpcError> {
    params
        .get(name)
        .and_then(Value::as_f64)
        .filter(|f| (0.0..=1.0).contains(f))
        .ok_or_else(|| error(codes::BAD_POINT, format!("`{name}` must be a number in 0..=1")))
}

fn optional_bool(params: &Value, name: &str) -> Result<Option<bool>, RpcError> {
    match params.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_bool()
            .map(Some)
            .ok_or_else(|| RpcError::wrong_type(name, "true or false")),
    }
}

/// Runs `f` on `role`'s tools with the resource taken out of the world.
fn with_tools<T>(
    world: &mut World,
    role: ProcessRole,
    f: impl FnOnce(&mut World, &mut ProcessTools) -> Result<T, RpcError>,
) -> Result<T, RpcError> {
    let mut all = world.remove_resource::<GameTools>().unwrap_or_default();
    let out = match tools_for(world, &mut all, role) {
        Ok(tools) => f(world, tools),
        Err(err) => Err(err),
    };
    world.insert_resource(all);
    out
}

/// `editor.game_pick { process, u, v, add?, choose?, width?, height? }`.
fn editor_game_pick(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let role = role_param(params)?;
    let u = unit_param(params, "u")?;
    let v = unit_param(params, "v")?;
    let add = optional_bool(params, "add")?.unwrap_or(false);
    let choose = match params.get("choose") {
        None | Some(Value::Null) => None,
        Some(v) => Some(
            v.as_u64()
                .ok_or_else(|| RpcError::wrong_type("choose", "a hit index (0 = nearest)"))?,
        ),
    };
    let dim = |name: &str| -> Result<Option<u32>, RpcError> {
        match params.get(name) {
            None | Some(Value::Null) => Ok(None),
            Some(v) => v
                .as_u64()
                .filter(|n| *n > 0)
                .and_then(|n| u32::try_from(n).ok())
                .map(Some)
                .ok_or_else(|| RpcError::wrong_type(name, "a positive pixel count")),
        }
    };
    let size = match (dim("width")?, dim("height")?) {
        (Some(w), Some(h)) => Some((w, h)),
        (None, None) => None,
        _ => {
            return Err(RpcError::invalid_params(
                "give both `width` and `height`, or neither",
            ));
        }
    };
    let locked = locked_paths(world);
    with_tools(world, role, |world, tools| {
        tools.settle().map_err(|e| e.rpc())?;
        tools.choices = None;
        tools.last_pick = None;
        tools.status = None;
        tools.last_error = None;
        let ticket = tools
            .queue(Purpose::Pick, pick_job(u, v, size, locked))
            .map_err(|e| RemoteError::Connection(e).rpc())?;
        tools.pending_pick = Some(PickRequest {
            u,
            v,
            size,
            add,
            at: egui::Pos2::ZERO,
        });
        tools.wait_for(ticket).map_err(|e| e.rpc())?;
        let Some(outcome) = tools.last_pick.clone() else {
            if let Some(err) = tools.last_error.take() {
                return Err(err);
            }
            let why = match tools.status.clone() {
                Some(Err(why)) => why,
                _ => "the pick did not answer".to_owned(),
            };
            return Err(RemoteError::Refused(why).rpc());
        };
        tools.choices = None;
        tools.pending_select = None;
        let selected: Vec<u64> = match choose {
            Some(i) => {
                let hit = outcome
                    .hits
                    .get(usize::try_from(i).unwrap_or(usize::MAX))
                    .ok_or_else(|| {
                        error(
                            codes::BAD_CHOICE,
                            format!("`choose` {i} names no hit: {} found", outcome.hits.len()),
                        )
                    })?;
                vec![hit.entity]
            }
            None => outcome.hits.first().map(|h| h.entity).into_iter().collect(),
        };
        let source = tools.source.clone();
        select_in_remote(world, &source, &selected, add, true)?;
        Ok(json!({
            "process": crate::profiler_source::role_name(role),
            "source": source,
            "hits": outcome.hits.iter().map(Hit::to_json).collect::<Vec<_>>(),
            "skipped_locked": outcome.skipped_locked,
            "selected": selected,
        }))
    })
}

fn camera_state(role: ProcessRole, tools: &ProcessTools) -> Value {
    let free = tools.free;
    json!({
        "process": crate::profiler_source::role_name(role),
        "on": free.is_some(),
        "entity": free.map(|f| f.entity),
        "game_camera": free.map(|f| f.game_camera),
        "eye": free.map(|f| f.pose.eye.to_array()),
        "yaw": free.map(|f| f.pose.yaw),
        "pitch": free.map(|f| f.pose.pitch),
        "speed": tools.speed,
    })
}

fn fly_param(value: &Value) -> Result<(FlyInput, f32), RpcError> {
    let bad = || {
        error(
            codes::BAD_MOVE,
            "`move` takes numbers: forward, right, up (-1..=1), yaw, pitch (radians), dt (seconds, 0..=10)",
        )
    };
    let Some(fields) = value.as_object() else {
        return Err(bad());
    };
    let num = |name: &str, lo: f64, hi: f64| -> Result<f32, RpcError> {
        match fields.get(name) {
            None | Some(Value::Null) => Ok(0.0),
            Some(v) => v
                .as_f64()
                .filter(|f| f.is_finite() && (lo..=hi).contains(f))
                .map(|f| f as f32)
                .ok_or_else(bad),
        }
    };
    let input = FlyInput {
        forward: num("forward", -1.0, 1.0)?,
        right: num("right", -1.0, 1.0)?,
        up: num("up", -1.0, 1.0)?,
        yaw: num("yaw", -10.0, 10.0)?,
        pitch: num("pitch", -10.0, 10.0)?,
    };
    let dt = match fields.get("dt") {
        None | Some(Value::Null) => 1.0,
        Some(_) => num("dt", 0.0, 10.0)?,
    };
    Ok((input, dt))
}

/// `editor.game_free_camera { process, on?, move?, speed? }`.
fn editor_game_free_camera(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    crate::launch_grant::refuse_assistant_edit(world)?;
    let role = role_param(params)?;
    let on = optional_bool(params, "on")?;
    let speed = match params.get("speed") {
        None | Some(Value::Null) => None,
        Some(v) => Some(
            v.as_f64()
                .filter(|f| f.is_finite() && (0.1..=500.0).contains(f))
                .map(|f| f as f32)
                .ok_or_else(|| error(codes::BAD_MOVE, "`speed` must be a number in 0.1..=500"))?,
        ),
    };
    let moved = params
        .get("move")
        .filter(|m| !m.is_null())
        .map(fly_param)
        .transpose()?;
    with_tools(world, role, |world, tools| {
        tools.settle().map_err(|e| e.rpc())?;
        if let Some(speed) = speed {
            tools.speed = speed;
        }
        if let Some(want) = on
            && want != tools.free.is_some()
        {
            tools.pending_camera = Some(want);
            tools.status = None;
            tools.last_error = None;
            run_pending(world, tools);
            tools.settle().map_err(|e| e.rpc())?;
            if want && tools.free.is_none() {
                if let Some(err) = tools.last_error.take() {
                    return Err(err);
                }
                let why = match &tools.status {
                    Some(Err(why)) => why.clone(),
                    _ => "the free camera did not start".to_owned(),
                };
                return Err(error(codes::NO_CAMERA, why));
            }
        }
        if let Some((input, dt)) = moved {
            let speed = tools.speed;
            let free = tools
                .free
                .as_mut()
                .ok_or_else(|| error(codes::CAMERA_OFF, "turn the free camera on first: { on: true }"))?;
            free.pose = fly(free.pose, input, speed, dt);
            tools.status = None;
            tools.last_error = None;
            run_pending(world, tools);
            tools.settle().map_err(|e| e.rpc())?;
            if let Some(err) = tools.last_error.take() {
                return Err(err);
            }
            if let Some(Err(err)) = tools.status.clone() {
                return Err(RemoteError::Refused(err).rpc());
            }
        }
        Ok(camera_state(role, tools))
    })
}

/// The Game tab tools' methods.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![
        (
            MethodSchema {
                name: "editor.game_pick",
                tool: "game_pick",
                description: "A separate-process Game tab's Pick: what lies under a point of the game's image \
                    (the game's GPU picking buffer, flat sprites included, then camera rays nearest first, at most 8), \
                    skipping entities locked in the edit world (matched by path). The remote world then shows the \
                    process with the chosen hit selected. No undo step. game_pick_bad_process, game_pick_no_process, \
                    game_pick_bad_point, game_pick_bad_choice, remote_not_connected, remote_call_failed.",
                params: &[
                    ParamSchema {
                        name: "process",
                        kind: "string",
                        required: true,
                        description: "\"server\" or \"client <k>\" (editor.pie_processes lists them).",
                    },
                    ParamSchema {
                        name: "u",
                        kind: "number",
                        required: true,
                        description: "Horizontal place on the image, 0..=1 from the left.",
                    },
                    ParamSchema {
                        name: "v",
                        kind: "number",
                        required: true,
                        description: "Vertical place on the image, 0..=1 from the top.",
                    },
                    ParamSchema {
                        name: "add",
                        kind: "boolean",
                        required: false,
                        description: "Toggle the hit into the remote selection instead of replacing it.",
                    },
                    ParamSchema {
                        name: "choose",
                        kind: "integer",
                        required: false,
                        description: "Which hit to select (default 0, the nearest).",
                    },
                    ParamSchema {
                        name: "width",
                        kind: "integer",
                        required: false,
                        description: "The image's width in pixels (with height; enables the picking buffer step).",
                    },
                    ParamSchema {
                        name: "height",
                        kind: "integer",
                        required: false,
                        description: "The image's height in pixels.",
                    },
                ],
                result: "{ process, source, hits: [{ entity, name, distance, via }], skipped_locked, selected }",
                mutating: false,
                permission: Permission::Read,
            },
            editor_game_pick as Handler,
        ),
        (
            MethodSchema {
                name: "editor.game_free_camera",
                tool: "game_free_camera",
                description: "A separate-process Game tab's Free camera: `on: true` spawns an editor camera in the \
                    game over the game camera (its Camera copied with a higher order, placed where the game camera \
                    looks from); `move` flies it; `on: false` despawns it. It ends with the process. No undo step. \
                    An assistant needs the drive seat: seat_staging_unsupported. \
                    game_pick_bad_process, game_pick_no_process, free_camera_no_camera, free_camera_off, \
                    free_camera_bad_move, remote_not_connected, remote_call_failed.",
                params: &[
                    ParamSchema {
                        name: "process",
                        kind: "string",
                        required: true,
                        description: "\"server\" or \"client <k>\".",
                    },
                    ParamSchema {
                        name: "on",
                        kind: "boolean",
                        required: false,
                        description: "Turn the free camera on or off (omit to leave it).",
                    },
                    ParamSchema {
                        name: "move",
                        kind: "object",
                        required: false,
                        description: "{ forward, right, up } in -1..=1, { yaw, pitch } radians, dt seconds (default 1).",
                    },
                    ParamSchema {
                        name: "speed",
                        kind: "number",
                        required: false,
                        description: "Meters per second, 0.1..=500 (default 5).",
                    },
                ],
                result: "{ process, on, entity, game_camera, eye, yaw, pitch, speed }",
                mutating: true,
                permission: Permission::Play,
            },
            editor_game_free_camera as Handler,
        ),
    ]
}

#[cfg(test)]
mod tests;
