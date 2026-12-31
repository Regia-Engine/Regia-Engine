// SPDX-License-Identifier: MPL-2.0
//! Scene render requests (`docs/specs/23-agent-native.md`, ADR-16819, `book/agents/scene-render.md`):
//! a scene, a camera path and output settings in, frames or a video out.
//!
//! [`SceneRenderRequest`] is the one request type of `regia render --camera`, the
//! [`crate::render_http`] service and the `render.scene` method. [`SceneRenderRequest::prepare`]
//! checks it against a project (paths confined, camera parsed, output settings valid) without a GPU
//! and turns it into an ordinary one-take [`RenderJob`], so the frames, encoders and manifest are
//! those of render-out.
//!
//! [`RenderBoard`] is the bounded queue between the service's connections and the thread that
//! renders.

use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};

use regia_app::prelude::World;
use regia_framework::shots::{SHOT_SEQUENCE_FORMAT_VERSION, ShotSequence};
use serde_json::{Map, Value, json};

use crate::protocol::{self, RpcError};
use crate::render_job::{
    OutputSettings, RENDER_JOB_FORMAT_VERSION, RenderJob, Take, TakeRange, is_valid_name,
};
use crate::render_out::{MAX_FRAMES, Rate, Request, confine_out_dir, frame_at, output_params};

/// The `name` of a request that gives none.
pub const DEFAULT_NAME: &str = "scene";

/// Finished renders the board remembers; the oldest is forgotten first. Its files stay on disk.
const MAX_FINISHED: usize = 64;

/// The keys of a request.
const KEYS: [&str; 7] = ["scene", "camera", "name", "out", "output", "start", "end"];

/// The camera move of a request.
#[derive(Debug, Clone, PartialEq)]
pub enum CameraMove {
    /// A project-relative `.shots.ron` file.
    File(String),
    /// The shot sequence itself.
    Inline(ShotSequence),
}

/// One render: what to show, how the camera moves, and what to write.
#[derive(Debug, Clone, PartialEq)]
pub struct SceneRenderRequest {
    /// Project-relative `.level.ron` or `.level.d`. The headless service needs one; in a running app
    /// `None` means the open scene.
    pub scene: Option<String>,
    /// The camera move.
    pub camera: CameraMove,
    /// The file stem of the frames or the video, and of the manifest.
    pub name: String,
    /// Output folder, confined like `render.out_start` `out`.
    pub out: String,
    /// Size, rate, format and the other render-out settings.
    pub output: OutputSettings,
    /// First timeline frame (default 0).
    pub start: Option<u64>,
    /// The frame after the last (default: the end of the camera move).
    pub end: Option<u64>,
}

/// Why a request is refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message} ({code})")]
pub struct SceneRenderRefusal {
    /// Lowercase code, listed in `book/agents/scene-render.md`.
    pub code: &'static str,
    /// What is wrong, without absolute host paths.
    pub message: String,
}

impl SceneRenderRefusal {
    /// A refusal with this code.
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    /// The refusal behind a render-out error: a path rule keeps its own code.
    fn from_output(error: &RpcError) -> Self {
        let reason = error
            .data
            .as_ref()
            .and_then(|data| data.get("reason"))
            .and_then(Value::as_str);
        let code = match reason {
            Some("path_outside_project") => "path_outside_project",
            Some("golden_path_denied") => "golden_path_denied",
            Some("media_encode_unavailable") => "media_encode_unavailable",
            _ => "scene_render_bad_output",
        };
        Self::new(code, error.message.clone())
    }

    /// The refusal as the agent protocol reports it: `F0002`, the code in `data.reason`.
    pub(crate) fn to_rpc(&self) -> RpcError {
        let mut error = RpcError::new(
            protocol::INVALID_PARAMS,
            "F0002",
            self.message.clone(),
            "book/agents/scene-render.md lists the request's fields and refusals",
        );
        if let Some(Value::Object(data)) = &mut error.data {
            data.insert("reason".into(), json!(self.code));
        }
        error
    }
}

/// A request checked against its project, ready to start.
#[derive(Debug, Clone)]
pub struct PreparedRender {
    /// The scene file, when the request names one.
    pub scene: Option<PathBuf>,
    /// The camera move.
    pub shots: ShotSequence,
    /// The render job: one take, no shot file (the move travels beside it).
    pub job: RenderJob,
    /// The resolved output folder. It may not exist yet.
    pub out_dir: PathBuf,
    /// Frames the render delivers.
    pub frames: u64,
}

fn text(map: &Map<String, Value>, key: &str) -> Result<Option<String>, SceneRenderRefusal> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) if !value.trim().is_empty() => Ok(Some(value.trim().to_string())),
        Some(_) => Err(SceneRenderRefusal::new(
            "scene_render_invalid",
            format!("`{key}` must be a non-empty string"),
        )),
    }
}

fn frame(map: &Map<String, Value>, key: &str) -> Result<Option<u64>, SceneRenderRefusal> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value.as_u64().map(Some).ok_or_else(|| {
            SceneRenderRefusal::new(
                "scene_render_invalid",
                format!("`{key}` must be a whole frame number, 0 or more"),
            )
        }),
    }
}

fn unknown(key: &str, known: &str) -> SceneRenderRefusal {
    SceneRenderRefusal::new(
        "scene_render_unknown_key",
        format!("unknown key `{key}`; known: {known}"),
    )
}

fn camera(value: Option<&Value>) -> Result<CameraMove, SceneRenderRefusal> {
    let bad = |message: String| SceneRenderRefusal::new("scene_render_bad_camera", message);
    match value {
        Some(Value::String(path)) if !path.trim().is_empty() => Ok(CameraMove::File(path.trim().to_string())),
        Some(Value::Object(map)) => {
            let mut map = map.clone();
            map.entry("version")
                .or_insert_with(|| json!(SHOT_SEQUENCE_FORMAT_VERSION));
            let mut shots: ShotSequence =
                serde_json::from_value(Value::Object(map)).map_err(|e| bad(format!("`camera`: {e}")))?;
            shots
                .migrate_to_latest()
                .map_err(|e| bad(format!("`camera`: {e}")))?;
            shots.validate().map_err(|e| bad(format!("`camera`: {e}")))?;
            Ok(CameraMove::Inline(shots))
        }
        _ => Err(bad(
            "`camera` must be a project-relative .shots.ron path or a shot sequence object".to_string(),
        )),
    }
}

fn output(value: Option<&Value>) -> Result<OutputSettings, SceneRenderRefusal> {
    let bad = |message: String| SceneRenderRefusal::new("scene_render_bad_output", message);
    let value = match value {
        None | Some(Value::Null) => return Ok(OutputSettings::default()),
        Some(value) => value,
    };
    let Value::Object(map) = value else {
        return Err(bad("`output` must be an object".to_string()));
    };
    let known = match serde_json::to_value(OutputSettings::default()) {
        Ok(Value::Object(known)) => known,
        _ => Map::new(),
    };
    if let Some(key) = map.keys().find(|key| !known.contains_key(*key)) {
        let names: Vec<&str> = known.keys().map(String::as_str).collect();
        return Err(unknown(&format!("output.{key}"), &names.join(", ")));
    }
    serde_json::from_value(value.clone()).map_err(|e| bad(format!("`output`: {e}")))
}

impl SceneRenderRequest {
    /// Parses a request object. Unknown keys are refused, so a misspelt setting never renders with
    /// a default.
    ///
    /// # Errors
    /// The first field that is wrong.
    pub fn from_json(value: &Value) -> Result<Self, SceneRenderRefusal> {
        let invalid = |message: &str| SceneRenderRefusal::new("scene_render_invalid", message);
        let Value::Object(map) = value else {
            return Err(invalid("a scene render request is a JSON object"));
        };
        if let Some(key) = map.keys().find(|key| !KEYS.contains(&key.as_str())) {
            return Err(unknown(key, &KEYS.join(", ")));
        }
        let name = text(map, "name")?.unwrap_or_else(|| DEFAULT_NAME.to_string());
        if !is_valid_name(&name) {
            return Err(invalid(
                "`name` must be 1 to 64 letters, digits, `_`, `-` or `.`, not starting with `.`",
            ));
        }
        let (start, end) = (frame(map, "start")?, frame(map, "end")?);
        if end.is_some_and(|end| end <= start.unwrap_or(0)) {
            return Err(invalid("`end` must be after `start`"));
        }
        Ok(Self {
            scene: text(map, "scene")?,
            camera: camera(map.get("camera"))?,
            out: text(map, "out")?.unwrap_or_else(|| format!("renders/{name}")),
            name,
            output: output(map.get("output"))?,
            start,
            end,
        })
    }

    /// Checks the request against the project at `root` and builds its render job. Reads the camera
    /// file; writes and creates nothing.
    ///
    /// # Errors
    /// A path outside the project or the output roots, a missing scene or camera file, a bad camera
    /// move, output settings render-out refuses, or an empty frame range.
    pub fn prepare(
        &self,
        root: &Path,
        output_roots: &[PathBuf],
    ) -> Result<PreparedRender, SceneRenderRefusal> {
        let scene = self
            .scene
            .as_deref()
            .map(|scene| project_file(root, "scene", scene, &[".level.ron", ".level.d"]))
            .transpose()?;
        let shots = match &self.camera {
            CameraMove::Inline(shots) => shots.clone(),
            CameraMove::File(path) => {
                let file = project_file(root, "camera", path, &[".shots.ron"])?;
                let bad = |e: String| {
                    SceneRenderRefusal::new("scene_render_bad_camera", format!("`camera` {path}: {e}"))
                };
                let source = std::fs::read_to_string(file).map_err(|e| bad(e.to_string()))?;
                ShotSequence::from_ron(&source).map_err(|e| bad(e.to_string()))?
            }
        };
        let out_dir = confine_out_dir(root, output_roots, Path::new(&self.out))
            .map_err(|e| SceneRenderRefusal::from_output(&e))?;
        // The same parser that starts the render judges the settings, one frame long.
        let mut probe = output_params(&self.output);
        probe.insert("out".into(), json!(self.out));
        probe.insert("name".into(), json!(self.name));
        probe.insert("frames".into(), json!(1));
        let probe = Request::parse(&Value::Object(probe)).map_err(|e| SceneRenderRefusal::from_output(&e))?;
        let start = self.start.unwrap_or(0);
        let whole = frame_at(shots.duration(), Rate::of(&probe));
        let end = self.end.unwrap_or(whole);
        let frames = end.saturating_sub(start);
        if frames == 0 || end > MAX_FRAMES {
            return Err(SceneRenderRefusal::new(
                "scene_render_invalid",
                format!(
                    "frames {start}..{end} are not a range of 1 to {MAX_FRAMES} frames; the camera move has \
                     {whole} at this rate"
                ),
            ));
        }
        let range = if self.start.is_none() && self.end.is_none() {
            TakeRange::Whole
        } else {
            TakeRange::Frames { start, end }
        };
        let job = RenderJob {
            version: RENDER_JOB_FORMAT_VERSION,
            name: self.name.clone(),
            shots: None,
            sequence: None,
            bindings: BTreeMap::new(),
            camera: None,
            exposure_ev: None,
            setup: Vec::new(),
            out: self.out.clone(),
            path: "{take}".to_string(),
            output: self.output.clone(),
            takes: vec![Take {
                name: self.name.clone(),
                range,
                path: None,
            }],
            cuts: Vec::new(),
            max_preroll_frames: None,
            product: None,
        };
        job.validate()
            .map_err(|e| SceneRenderRefusal::new("scene_render_invalid", e.to_string()))?;
        Ok(PreparedRender {
            scene,
            shots,
            job,
            out_dir,
            frames,
        })
    }
}

/// A project-relative input file with one of `extensions`.
fn project_file(
    root: &Path,
    key: &str,
    path: &str,
    extensions: &[&str],
) -> Result<PathBuf, SceneRenderRefusal> {
    use regia_core::project_path::ProjectPathError;
    if !extensions.iter().any(|ext| path.ends_with(ext)) {
        return Err(SceneRenderRefusal::new(
            "scene_render_invalid",
            format!("`{key}` {path} must end in {}", extensions.join(" or ")),
        ));
    }
    regia_core::project_path::resolve_read(root, path).map_err(|e| {
        let code = match e {
            ProjectPathError::Io(_) => "scene_render_not_found",
            _ => "path_outside_project",
        };
        SceneRenderRefusal::new(code, format!("`{key}` {path}: {e}"))
    })
}

/// `render.scene { camera, out?, name?, output?, start?, end?, scene?, dry_run? }`: a camera move
/// through the open scene, started like `render.out_job`. The app never switches scenes for a render,
/// because that would drop unsaved changes.
pub(crate) fn render_scene(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let mut request = params.as_object().cloned().unwrap_or_default();
    request.remove("timeout_ms");
    let dry_run = match request.remove("dry_run") {
        None | Some(Value::Null) => false,
        Some(value) => value
            .as_bool()
            .ok_or_else(|| RpcError::invalid_params("`dry_run` must be a boolean"))?,
    };
    let request = SceneRenderRequest::from_json(&Value::Object(request)).map_err(|e| e.to_rpc())?;
    let root = crate::render_out::out_root(world)
        .ok_or_else(|| RpcError::internal("no project root to resolve the request's paths against"))?;
    let output_roots = world
        .get_resource::<crate::safety::AgentPermissions>()
        .map(|p| p.config.output_roots.clone())
        .unwrap_or_default();
    let prepared = request.prepare(&root, &output_roots).map_err(|e| e.to_rpc())?;
    if let Some(scene) = &prepared.scene {
        let id = regia_framework::level_assets::level_id_of(scene);
        let open = world
            .get_resource::<regia_scene::level::LevelManager>()
            .is_some_and(|levels| levels.state(id) == Some(regia_scene::level::LevelState::Active));
        if !open {
            return Err(SceneRenderRefusal::new(
                "scene_not_open",
                "`scene` is not open in this app; leave it out to render the open scene, open it first, or use \
                 `regia render --level`, which renders in its own process",
            )
            .to_rpc());
        }
    }
    start(world, &prepared, dry_run)
}

/// Starts (or, with `dry_run`, plans) a prepared render in `world`, whatever scene is open there.
pub(crate) fn start(world: &mut World, prepared: &PreparedRender, dry_run: bool) -> Result<Value, RpcError> {
    let job = prepared
        .job
        .to_ron()
        .map_err(|e| RpcError::internal(format!("the render job does not serialize: {e}")))?;
    crate::render_out::out_job_with(
        world,
        &json!({ "job": job, "dry_run": dry_run }),
        Some(prepared.shots.clone()),
    )
}

/// One file a render wrote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderedFile {
    /// Its path below the output folder, `/`-separated.
    pub name: String,
    /// Where it is.
    pub path: PathBuf,
    /// Its size.
    pub bytes: u64,
}

/// The files a finished render's manifest lists, and the manifest itself, last. `manifest` is the path
/// `render.out_progress` reports. A file that is gone, or lies outside `out_dir`, is left out.
#[must_use]
pub fn rendered_files(root: &Path, out_dir: &Path, manifest: &str) -> Vec<RenderedFile> {
    let manifest_path = root.join(manifest);
    let listed: Value = std::fs::read(&manifest_path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or(Value::Null);
    let mut shown = Vec::new();
    collect_strings(&listed["files"]["frames"], &mut shown);
    // A job with takes lists its frames per take and leaves `files.frames` empty.
    if let Some(takes) = listed["job"]["takes"].as_array() {
        for take in takes {
            collect_strings(&take["files"], &mut shown);
        }
    }
    collect_strings(&listed["files"]["audio"], &mut shown);
    if let Some(passes) = listed["files"]["aov"].as_array() {
        for pass in passes {
            collect_strings(&pass["files"], &mut shown);
        }
    }
    let mut paths: Vec<PathBuf> = shown.into_iter().map(|path| root.join(path)).collect();
    paths.push(manifest_path);
    let mut files: Vec<RenderedFile> = Vec::with_capacity(paths.len());
    for path in paths {
        let Ok(below) = path.strip_prefix(out_dir) else {
            continue;
        };
        let name = below
            .components()
            .map(|part| part.as_os_str().to_string_lossy())
            .collect::<Vec<_>>()
            .join("/");
        // A video's manifest names the one file once per take.
        if files.iter().any(|file| file.name == name) {
            continue;
        }
        if let Ok(meta) = std::fs::metadata(&path)
            && meta.is_file()
        {
            files.push(RenderedFile {
                name,
                path,
                bytes: meta.len(),
            });
        }
    }
    files
}

fn collect_strings(value: &Value, into: &mut Vec<String>) {
    match value {
        Value::String(path) => into.push(path.clone()),
        Value::Array(items) => items.iter().for_each(|item| collect_strings(item, into)),
        _ => {}
    }
}

/// How a render ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RenderOutcome {
    /// Every frame is written.
    Done {
        /// Frames delivered.
        frames: u64,
        /// What it wrote.
        files: Vec<RenderedFile>,
    },
    /// It stopped with an error.
    Failed {
        /// Lowercase code.
        code: String,
        /// What went wrong.
        message: String,
    },
    /// It was cancelled; the frames written so far stay on disk.
    Cancelled {
        /// Frames delivered.
        frames: u64,
    },
}

/// A render the board accepts no more of, or cannot find.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum BoardError {
    /// The queue is full.
    #[error("{0} renders are waiting, the limit; try again when one has started")]
    QueueFull(usize),
    /// A queued or running render writes the same files.
    #[error("render {0} writes the same `out` and `name`; wait for it or choose another")]
    OutputBusy(u64),
    /// The service is stopping.
    #[error("the render service is stopping")]
    Closed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum State {
    Queued,
    Running,
    Ended(RenderOutcome),
}

struct Record {
    request: SceneRenderRequest,
    out_dir: PathBuf,
    frames: u64,
    frame: u64,
    state: State,
    cancel: Arc<AtomicBool>,
}

impl Record {
    fn to_json(&self, id: u64) -> Value {
        let status = match &self.state {
            State::Queued => "queued",
            State::Running if self.cancel.load(Ordering::Acquire) => "cancelling",
            State::Running => "running",
            State::Ended(RenderOutcome::Done { .. }) => "done",
            State::Ended(RenderOutcome::Failed { .. }) => "failed",
            State::Ended(RenderOutcome::Cancelled { .. }) => "cancelled",
        };
        let mut answer = json!({
            "id": id,
            "status": status,
            "scene": self.request.scene,
            "name": self.request.name,
            "out": self.request.out,
            "frame": self.frame,
            "frames": self.frames,
        });
        match &self.state {
            State::Ended(RenderOutcome::Done { files, .. }) => {
                let files: Vec<Value> = files
                    .iter()
                    .map(|file| json!({ "name": file.name, "bytes": file.bytes }))
                    .collect();
                answer["files"] = json!(files);
            }
            State::Ended(RenderOutcome::Failed { code, message }) => {
                answer["error"] = json!({ "code": code, "message": message });
            }
            _ => {}
        }
        answer
    }
}

#[derive(Default)]
struct Shelf {
    last_id: u64,
    records: BTreeMap<u64, Record>,
    waiting: VecDeque<u64>,
    closed: bool,
}

struct Shared {
    shelf: Mutex<Shelf>,
    wake: Condvar,
    max_queued: usize,
}

/// The renders of one service: a bounded queue the worker takes from in order, and the state every
/// connection reads. Clones share it.
#[derive(Clone)]
pub struct RenderBoard(Arc<Shared>);

impl RenderBoard {
    /// An empty board that lets `max_queued` renders wait (at least 1) beside the running one.
    #[must_use]
    pub fn new(max_queued: usize) -> Self {
        Self(Arc::new(Shared {
            shelf: Mutex::default(),
            wake: Condvar::new(),
            max_queued: max_queued.max(1),
        }))
    }

    fn shelf(&self) -> MutexGuard<'_, Shelf> {
        self.0.shelf.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Queues a request [`SceneRenderRequest::prepare`] accepted and returns its id.
    ///
    /// # Errors
    /// A full queue, a render in progress that writes the same files, or a closed board.
    pub fn submit(&self, request: SceneRenderRequest, prepared: &PreparedRender) -> Result<u64, BoardError> {
        let mut shelf = self.shelf();
        if shelf.closed {
            return Err(BoardError::Closed);
        }
        // Letter case is ignored in the folder and the name: both are one file on some file systems.
        if let Some((id, _)) = shelf.records.iter().find(|(_, record)| {
            !matches!(record.state, State::Ended(_))
                && record
                    .out_dir
                    .as_os_str()
                    .eq_ignore_ascii_case(prepared.out_dir.as_os_str())
                && record.request.name.eq_ignore_ascii_case(&request.name)
        }) {
            return Err(BoardError::OutputBusy(*id));
        }
        if shelf.waiting.len() >= self.0.max_queued {
            return Err(BoardError::QueueFull(self.0.max_queued));
        }
        shelf.last_id += 1;
        let id = shelf.last_id;
        shelf.records.insert(
            id,
            Record {
                request,
                out_dir: prepared.out_dir.clone(),
                frames: prepared.frames,
                frame: 0,
                state: State::Queued,
                cancel: Arc::default(),
            },
        );
        shelf.waiting.push_back(id);
        self.0.wake.notify_one();
        Ok(id)
    }

    /// Waits for the next render and marks it running; `None` once the board is closed.
    #[must_use]
    pub fn next(&self) -> Option<QueuedRender> {
        let mut shelf = self.shelf();
        loop {
            if shelf.closed {
                return None;
            }
            if let Some(id) = shelf.waiting.pop_front()
                && let Some(record) = shelf.records.get_mut(&id)
            {
                record.state = State::Running;
                return Some(QueuedRender {
                    board: self.clone(),
                    id,
                    request: record.request.clone(),
                    cancel: Arc::clone(&record.cancel),
                });
            }
            shelf = self.0.wake.wait(shelf).unwrap_or_else(PoisonError::into_inner);
        }
    }

    /// The status of render `id`.
    #[must_use]
    pub fn status(&self, id: u64) -> Option<Value> {
        self.shelf().records.get(&id).map(|record| record.to_json(id))
    }

    /// Every render the board remembers, oldest first.
    #[must_use]
    pub fn list(&self) -> Vec<Value> {
        self.shelf()
            .records
            .iter()
            .map(|(id, record)| record.to_json(*id))
            .collect()
    }

    /// File `name` of the finished render `id`; only a file the render reported.
    #[must_use]
    pub fn file(&self, id: u64, name: &str) -> Option<RenderedFile> {
        match &self.shelf().records.get(&id)?.state {
            State::Ended(RenderOutcome::Done { files, .. }) => {
                files.iter().find(|file| file.name == name).cloned()
            }
            _ => None,
        }
    }

    /// Cancels render `id` and returns its status: a waiting one ends at once, a running one at its
    /// next frame, a finished one is unchanged.
    #[must_use]
    pub fn cancel(&self, id: u64) -> Option<Value> {
        let mut shelf = self.shelf();
        let record = shelf.records.get_mut(&id)?;
        match record.state {
            State::Queued => {
                record.state = State::Ended(RenderOutcome::Cancelled { frames: 0 });
                shelf.waiting.retain(|waiting| *waiting != id);
            }
            State::Running => record.cancel.store(true, Ordering::Release),
            State::Ended(_) => {}
        }
        shelf.records.get(&id).map(|record| record.to_json(id))
    }

    /// Stops the board: waiting renders are cancelled, the running one is asked to stop, and
    /// [`Self::next`] returns `None`.
    pub fn close(&self) {
        let mut shelf = self.shelf();
        shelf.closed = true;
        shelf.waiting.clear();
        for record in shelf.records.values_mut() {
            match record.state {
                State::Queued => record.state = State::Ended(RenderOutcome::Cancelled { frames: 0 }),
                State::Running => record.cancel.store(true, Ordering::Release),
                State::Ended(_) => {}
            }
        }
        self.0.wake.notify_all();
    }

    fn end(&self, id: u64, outcome: RenderOutcome) {
        let mut shelf = self.shelf();
        if let Some(record) = shelf.records.get_mut(&id)
            && !matches!(record.state, State::Ended(_))
        {
            if let RenderOutcome::Done { frames, .. } | RenderOutcome::Cancelled { frames } = &outcome {
                record.frame = *frames;
            }
            record.state = State::Ended(outcome);
        }
        let ended: Vec<u64> = shelf
            .records
            .iter()
            .filter(|(_, record)| matches!(record.state, State::Ended(_)))
            .map(|(id, _)| *id)
            .collect();
        for old in ended.iter().take(ended.len().saturating_sub(MAX_FINISHED)) {
            shelf.records.remove(old);
        }
    }
}

/// A render the worker took. Dropping it without [`Self::finish`] marks the render failed, so a
/// worker that stops early never leaves one running for ever.
pub struct QueuedRender {
    board: RenderBoard,
    id: u64,
    request: SceneRenderRequest,
    cancel: Arc<AtomicBool>,
}

impl QueuedRender {
    /// The render's id.
    #[must_use]
    pub fn id(&self) -> u64 {
        self.id
    }

    /// What to render.
    #[must_use]
    pub fn request(&self) -> &SceneRenderRequest {
        &self.request
    }

    /// Becomes true when a client cancels the render.
    #[must_use]
    pub fn cancel_flag(&self) -> &AtomicBool {
        &self.cancel
    }

    /// Reports the frames delivered so far.
    pub fn progress(&self, frame: u64) {
        if let Some(record) = self.board.shelf().records.get_mut(&self.id) {
            record.frame = frame;
        }
    }

    /// Ends the render.
    pub fn finish(self, outcome: RenderOutcome) {
        self.board.end(self.id, outcome);
    }
}

impl Drop for QueuedRender {
    fn drop(&mut self) {
        // Nothing after `finish`: an ended record keeps its outcome.
        self.board.end(
            self.id,
            RenderOutcome::Failed {
                code: "render_worker_stopped".to_string(),
                message: "the render thread stopped before the render ended".to_string(),
            },
        );
    }
}

/// Fuzz entry (`agent.scene_render_request`): a request is untrusted JSON. No writer to round-trip.
///
/// # Errors
/// What [`SceneRenderRequest::from_json`] refuses, or text that is not JSON.
pub(crate) fn fuzz_load(bytes: &[u8]) -> Result<Vec<u8>, String> {
    let value: Value = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
    SceneRenderRequest::from_json(&value)
        .map(|_| Vec::new())
        .map_err(|e| e.to_string())
}

/// A valid request the fuzzer mutates.
pub(crate) fn fuzz_fixture() -> Vec<u8> {
    br#"{"scene":"assets/levels/yard.level.ron","camera":{"shots":[{"name":"a","duration":0.5,"camera":{"path":{"interp":"Linear","keys":[{"time":0.0,"position":[0.0,1.0,4.0]}],"look_at":{"Point":[0.0,0.0,0.0]}}}}]},"name":"yard","output":{"width":64,"height":36,"fps":10,"format":"png"},"start":0,"end":4}"#
        .to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> Value {
        serde_json::from_slice(&fuzz_fixture()).expect("the fixture is JSON")
    }

    fn code(value: &Value) -> &'static str {
        SceneRenderRequest::from_json(value).expect_err("refused").code
    }

    fn project(tag: &str) -> PathBuf {
        let root = regia_test_utils::unique_temp_dir(tag);
        std::fs::create_dir_all(root.join("assets/levels")).expect("levels");
        std::fs::write(root.join("assets/levels/yard.level.ron"), "SceneFile()").expect("level");
        root
    }

    #[test]
    fn a_request_becomes_a_one_take_job() {
        let root = project("scene-render-job");
        let request = SceneRenderRequest::from_json(&fixture()).expect("valid");
        assert_eq!(request.out, "renders/yard", "the default folder");
        let prepared = request.prepare(&root, &[]).expect("prepared");
        assert_eq!(prepared.frames, 4);
        assert_eq!(prepared.job.takes.len(), 1);
        assert_eq!(
            prepared.job.takes[0].range,
            TakeRange::Frames { start: 0, end: 4 }
        );
        assert_eq!(prepared.out_dir, root.join("renders/yard"));
        assert!(!prepared.out_dir.exists(), "preparing creates nothing");
        let mut whole = fixture();
        whole.as_object_mut().expect("object").remove("end");
        whole["start"] = Value::Null;
        let prepared = SceneRenderRequest::from_json(&whole)
            .and_then(|r| r.prepare(&root, &[]))
            .expect("prepared");
        assert_eq!(prepared.job.takes[0].range, TakeRange::Whole);
        assert_eq!(prepared.frames, 5, "half a second at 10 fps");
    }

    #[test]
    fn malformed_requests_are_refused_by_name() {
        assert_eq!(code(&json!([])), "scene_render_invalid");
        let with = |key: &str, value: Value| {
            let mut request = fixture();
            request[key] = value;
            request
        };
        assert_eq!(code(&with("sceen", json!("x"))), "scene_render_unknown_key");
        assert_eq!(
            code(&with("output", json!({ "widht": 64 }))),
            "scene_render_unknown_key"
        );
        assert_eq!(code(&with("output", json!(4))), "scene_render_bad_output");
        assert_eq!(code(&with("name", json!("../x"))), "scene_render_invalid");
        assert_eq!(code(&with("scene", json!(""))), "scene_render_invalid");
        assert_eq!(code(&with("start", json!(-1))), "scene_render_invalid");
        assert_eq!(code(&with("start", json!(9))), "scene_render_invalid");
        assert_eq!(code(&with("camera", Value::Null)), "scene_render_bad_camera");
        assert_eq!(
            code(&with("camera", json!({ "shots": [] }))),
            "scene_render_bad_camera"
        );
    }

    #[test]
    fn paths_outside_the_project_are_refused_before_anything_runs() {
        let root = project("scene-render-paths");
        let refused = |key: &str, value: &str| {
            let mut request = fixture();
            request[key] = json!(value);
            SceneRenderRequest::from_json(&request)
                .expect("well formed")
                .prepare(&root, &[])
                .expect_err("refused")
                .code
        };
        assert_eq!(refused("out", "../elsewhere"), "path_outside_project");
        assert_eq!(refused("scene", "../yard.level.ron"), "path_outside_project");
        assert_eq!(refused("camera", "../move.shots.ron"), "path_outside_project");
        assert_eq!(
            refused("scene", "assets/levels/gone.level.ron"),
            "scene_render_not_found"
        );
        assert_eq!(refused("camera", "gone.shots.ron"), "scene_render_not_found");
        assert_eq!(refused("camera", "Regia.toml"), "scene_render_invalid");
    }

    #[test]
    fn bad_output_settings_are_refused_when_the_request_is_checked() {
        let root = project("scene-render-output");
        let mut request = fixture();
        request["output"] = json!({ "width": 0, "height": 36 });
        let refusal = SceneRenderRequest::from_json(&request)
            .and_then(|r| r.prepare(&root, &[]))
            .expect_err("refused");
        assert_eq!(refusal.code, "scene_render_bad_output");
    }

    fn queued(board: &RenderBoard, root: &Path, name: &str) -> Result<u64, BoardError> {
        let mut request = fixture();
        request["name"] = json!(name);
        let request = SceneRenderRequest::from_json(&request).expect("valid");
        let prepared = request.prepare(root, &[]).expect("prepared");
        board.submit(request, &prepared)
    }

    #[test]
    fn the_board_runs_renders_in_order_and_bounds_the_queue() {
        let root = project("scene-render-board");
        let board = RenderBoard::new(2);
        let a = queued(&board, &root, "a").expect("a");
        let b = queued(&board, &root, "b").expect("b");
        assert_eq!(queued(&board, &root, "B"), Err(BoardError::OutputBusy(b)));
        assert_eq!(queued(&board, &root, "c"), Err(BoardError::QueueFull(2)));
        let first = board.next().expect("a runs first");
        assert_eq!(first.id(), a);
        first.progress(3);
        let status = board.status(a).expect("known");
        assert_eq!(
            (&status["status"], &status["frame"]),
            (&json!("running"), &json!(3))
        );
        let status = board.cancel(a).expect("known");
        assert_eq!(status["status"], "cancelling");
        assert!(first.cancel_flag().load(Ordering::Acquire));
        first.finish(RenderOutcome::Cancelled { frames: 3 });
        assert_eq!(board.status(a).expect("known")["status"], "cancelled");
        // A waiting render ends at once and never reaches the worker.
        assert_eq!(board.cancel(b).expect("known")["status"], "cancelled");
        let c = queued(&board, &root, "c").expect("room again");
        drop(board.next().expect("c"));
        let status = board.status(c).expect("known");
        assert_eq!(status["error"]["code"], "render_worker_stopped");
        board.close();
        assert!(board.next().is_none());
        assert_eq!(queued(&board, &root, "d"), Err(BoardError::Closed));
    }

    #[test]
    fn finished_renders_are_forgotten_oldest_first() {
        let root = project("scene-render-forget");
        let board = RenderBoard::new(1);
        for _ in 0..=MAX_FINISHED {
            queued(&board, &root, "a").expect("queued");
            board
                .next()
                .expect("next")
                .finish(RenderOutcome::Cancelled { frames: 0 });
        }
        assert_eq!(board.list().len(), MAX_FINISHED);
        assert!(board.status(1).is_none());
    }

    #[test]
    fn only_files_below_the_output_folder_are_listed() {
        let root = project("scene-render-files");
        let out = root.join("renders/yard");
        std::fs::create_dir_all(&out).expect("out");
        std::fs::write(out.join("yard_000000.png"), b"12345").expect("frame");
        let manifest = json!({ "files": {
            "frames": ["renders/yard/yard_000000.png", "assets/levels/yard.level.ron", "renders/yard/gone.png"],
            "audio": [], "aov": [],
        } });
        std::fs::write(out.join("yard_render_out.json"), manifest.to_string()).expect("manifest");
        let files = rendered_files(&root, &out, "renders/yard/yard_render_out.json");
        let names: Vec<(&str, u64)> = files.iter().map(|f| (f.name.as_str(), f.bytes)).collect();
        assert_eq!(names[0], ("yard_000000.png", 5));
        assert_eq!(names[1].0, "yard_render_out.json");
        assert_eq!(names.len(), 2);
    }

    #[test]
    fn the_frames_of_every_take_are_listed() {
        let root = project("scene-render-take-files");
        let out = root.join("renders/yard");
        std::fs::create_dir_all(&out).expect("out");
        for frame in ["yard_000000.png", "yard_000001.png"] {
            std::fs::write(out.join(frame), b"12345").expect("frame");
        }
        let manifest = json!({
            "files": { "frames": [], "audio": [], "aov": [] },
            "job": { "takes": [{
                "files": ["renders/yard/yard_000000.png", "renders/yard/yard_000001.png"],
            }] },
        });
        std::fs::write(out.join("yard_render_out.json"), manifest.to_string()).expect("manifest");
        let files = rendered_files(&root, &out, "renders/yard/yard_render_out.json");
        let names: Vec<&str> = files.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(
            names,
            ["yard_000000.png", "yard_000001.png", "yard_render_out.json"]
        );
    }
}
