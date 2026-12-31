// SPDX-License-Identifier: MPL-2.0
//! Video motion capture in the editor (`docs/specs/85-retarget-crowds.md` § 2.7,
//! `book/agents/video-mocap.md`): a video of a person, or the body points another program found in
//! one, becomes clips for a character.
//!
//! The stages are in `regia_asset_pipeline::video_mocap`. This module runs them on a worker thread
//! as a cancellable editor job and shows the video, the detected points and the character side by
//! side ([`ui`]). The window and `assets.video_mocap_import` fill in the same [`ImportForm`] and
//! call the same [`start`]. All of it runs in this process; nothing is sent anywhere.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use regia_agent::protocol::RpcError;
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_animation::{RetargetSolver, SolverQuality};
use regia_asset_pipeline::video_mocap::body::DEFAULT_HEIGHT;
use regia_asset_pipeline::video_mocap::import::{
    self, CharacterClip, MocapBuild, MocapImport, PointInput, WeightFile,
};
use regia_asset_pipeline::video_mocap::weights::WeightsManifest;
use regia_asset_pipeline::video_mocap::{Body, MocapError, MocapSettings, PersonChoice, Watch, synthetic};
use regia_ecs::prelude::*;
use serde_json::{Value, json};

use super::retarget_panel::{BUILTIN_RIGS, RetargetRig, solver};
use crate::data_panels::PanelError;
use crate::editor_jobs::WorkerJob;
use crate::viewport_agent::Handler;

#[cfg(test)]
mod tests;
pub mod ui;

/// The job kind (and background-task id) of an import.
pub const JOB_KIND: &str = "video_mocap_import";

/// The lifting network's name in the weights manifest.
const LIFTER_NETWORK: &str = "regia-lifter";

const HINT: &str = "see book/agents/video-mocap.md";

/// Where the body points come from.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PointSource {
    /// A keypoint file.
    #[default]
    File,
    /// The walk that ships with the engine.
    Sample,
    /// A detector run on the video.
    Detector,
}

/// What to import and how: the window's fields, and the parameters of `assets.video_mocap_import`.
#[derive(Clone, Debug, PartialEq)]
pub struct ImportForm {
    /// Where the points come from.
    pub source: PointSource,
    /// The keypoint file ([`PointSource::File`]).
    pub keypoints: String,
    /// The video: the detector's input, and otherwise only the picture beside the points.
    pub video: String,
    /// The detector's name in the weights manifest.
    pub network: String,
    /// The detector's weight file.
    pub weights: String,
    /// The lifting network's weight file; empty uses the geometric lifter.
    pub lifter_weights: String,
    /// A project weights manifest; empty uses the engine's.
    pub weights_manifest: String,
    /// The character: a built-in rig or a model file.
    pub character: String,
    /// The performer's height, meters.
    pub height: f64,
    /// Which person of the video.
    pub person: PersonChoice,
    /// Points below this confidence are not used.
    pub min_confidence: f64,
    /// The longest gap that is filled in, seconds.
    pub max_gap: f64,
    /// Smoothing cut-off, hertz.
    pub smooth_hz: f64,
    /// How the motion is moved to the character.
    pub solver: RetargetSolver,
    /// Hold planted feet on the character.
    pub foot_plant: bool,
    /// The clips' name; empty uses the input file's name.
    pub name: String,
    /// The folder the clips are written to.
    pub out_dir: String,
}

impl Default for ImportForm {
    fn default() -> Self {
        Self {
            source: PointSource::default(),
            keypoints: String::new(),
            video: String::new(),
            network: "movenet-singlepose-lightning".into(),
            weights: String::new(),
            lifter_weights: String::new(),
            weights_manifest: String::new(),
            character: "demo".into(),
            height: DEFAULT_HEIGHT,
            person: PersonChoice::Largest,
            min_confidence: 0.3,
            max_gap: 0.25,
            smooth_hz: 6.0,
            solver: RetargetSolver::WholeBody,
            foot_plant: true,
            name: String::new(),
            out_dir: String::new(),
        }
    }
}

impl ImportForm {
    /// The clips' name: the given one, else the input file's name without its extension.
    fn clip_name(&self) -> String {
        let given = self.name.trim();
        if !given.is_empty() {
            return given.to_owned();
        }
        let input = match self.source {
            PointSource::File => &self.keypoints,
            PointSource::Detector => &self.video,
            PointSource::Sample => return "sample_walk".into(),
        };
        Path::new(input.trim())
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.split('.').next())
            .filter(|stem| !stem.is_empty())
            .map_or_else(|| "capture".into(), str::to_owned)
    }
}

/// A finished import: what the window previews and the report describes.
#[derive(Debug)]
pub struct Finished {
    /// The points, the performer's motion and the clips on the character.
    pub build: MocapBuild,
    /// The clip files, when they were written.
    pub written: Vec<PathBuf>,
    /// The character the clips play on.
    pub character: RetargetRig,
    /// The settings it was made with.
    pub form: ImportForm,
}

impl Finished {
    /// The clip playing at `time` of the video: the last one that has started.
    #[must_use]
    pub fn clip_at(&self, time: f64) -> Option<&CharacterClip> {
        let after = self.build.clips.partition_point(|clip| clip.start <= time);
        self.build.clips.get(after.saturating_sub(1))
    }

    /// The end of the last frame or clip, seconds.
    #[must_use]
    pub fn duration(&self) -> f64 {
        self.build.points.last().map_or(0.0, |frame| frame.time)
    }

    fn json(&self) -> Value {
        let clips: Vec<Value> = self
            .build
            .clips
            .iter()
            .map(|clip| {
                let quality = chosen_quality(clip, self.form.solver);
                json!({
                    "name": clip.clip.name,
                    "start_s": clip.start,
                    "duration_s": clip.clip.duration,
                    "foot_slide_m": quality.foot_slide,
                    "planted_frames": quality.planted_frames,
                    "joint_limit_hits": quality.joint_limit_hits,
                    "hand_reach_error_mean_m": quality.hand_reach_error_mean,
                })
            })
            .collect();
        json!({
            "written": self.written.iter().map(|p| p.display().to_string()).collect::<Vec<_>>(),
            "count": self.written.len(),
            "cancelled": false,
            "report": serde_json::to_value(self.build.report()).unwrap_or(Value::Null),
            "clips": clips,
        })
    }
}

/// The quality figures of the solver the clip was made with.
fn chosen_quality(clip: &CharacterClip, solver: RetargetSolver) -> &SolverQuality {
    match solver {
        RetargetSolver::Transfer => &clip.quality.transfer,
        RetargetSolver::WholeBody => &clip.quality.whole_body,
    }
}

type Work = Result<(MocapBuild, Vec<PathBuf>), MocapError>;

/// An import whose worker has not been collected yet.
struct Running {
    job: WorkerJob<Work>,
    form: ImportForm,
    character: RetargetRig,
}

/// The state of video motion capture (a world resource shared by the window and the agent method).
#[derive(Resource, Default)]
pub struct VideoMocap {
    /// The window is shown.
    pub open: bool,
    /// The window's fields.
    pub form: ImportForm,
    /// The last import that finished; shared, so the window can draw it while it borrows the world.
    pub finished: Option<Arc<Finished>>,
    /// The last import's error.
    pub error: Option<PanelError>,
    /// The last import's result (agent JSON).
    pub last_result: Option<Value>,
    running: Option<Running>,
    view: ui::ViewState,
}

impl VideoMocap {
    /// The id of the running import's job.
    #[must_use]
    pub fn job(&self) -> Option<&str> {
        self.running.as_ref().map(|running| running.job.id.as_str())
    }

    /// The skeleton of the character in the preview.
    pub(crate) fn preview_skeleton(&self) -> Option<Arc<regia_animation::Skeleton>> {
        self.finished
            .as_ref()
            .map(|finished| finished.character.skeleton.clone())
    }
}

/// Opens the window.
pub fn open_window(world: &mut World) {
    world.get_resource_or_insert_with(VideoMocap::default).open = true;
}

/// A path under the agent methods' rule: relative to the project, absolute only under it or the
/// temp directory.
fn project_file(root: &Path, key: &str, text: &str) -> Result<PathBuf, PanelError> {
    let text = text.trim();
    if text.is_empty() {
        return Err(PanelError::new(
            "mocap_bad_request",
            format!("`{key}` needs a path"),
        ));
    }
    regia_agent::req_path::document_path_in(root, key, text).map_err(|e| {
        let reason = e
            .data
            .as_ref()
            .and_then(|data| data["reason"].as_str())
            .unwrap_or("path_outside_project");
        PanelError::new(reason, e.message.clone())
    })
}

fn stage_error(error: &MocapError) -> PanelError {
    PanelError::new(error.code(), error.to_string())
}

/// Turns the form into an import: checks the paths and the performer, loads the character.
fn prepare(root: &Path, form: &ImportForm) -> Result<(MocapImport, RetargetRig), PanelError> {
    let input = match form.source {
        PointSource::File => PointInput::File(project_file(root, "keypoints", &form.keypoints)?),
        PointSource::Sample => PointInput::Text(synthetic::SAMPLE.to_owned()),
        PointSource::Detector => PointInput::Video {
            video: project_file(root, "video", &form.video)?,
            network: WeightFile {
                name: form.network.trim().to_owned(),
                path: project_file(root, "weights", &form.weights)?,
            },
        },
    };
    let lifter = if form.lifter_weights.trim().is_empty() {
        None
    } else {
        Some(WeightFile {
            name: LIFTER_NETWORK.into(),
            path: project_file(root, "lifter_weights", &form.lifter_weights)?,
        })
    };
    let manifest = if form.weights_manifest.trim().is_empty() {
        WeightsManifest::built_in()
    } else {
        let path = project_file(root, "weights_manifest", &form.weights_manifest)?;
        let text = std::fs::read_to_string(&path)
            .map_err(|e| PanelError::new("mocap_io", format!("cannot read {}: {e}", path.display())))?;
        WeightsManifest::parse(&text)
    }
    .map_err(|e| stage_error(&e))?;
    let body = Body::from_height(form.height).map_err(|e| stage_error(&e))?;
    let settings = MocapSettings {
        person: form.person,
        min_confidence: form.min_confidence,
        max_gap: form.max_gap,
        smooth_hz: form.smooth_hz,
        ..MocapSettings::new(body)
    };
    settings.validate().map_err(|e| stage_error(&e))?;
    let character = form.character.trim();
    let rig = match RetargetRig::builtin(character) {
        Some(rig) => rig,
        None => RetargetRig::load(&project_file(root, "character", character)?, character)
            .map_err(|e| PanelError::new("mocap_bad_character", e))?,
    };
    let import = MocapImport {
        input,
        lifter,
        manifest,
        settings,
        target: (*rig.skeleton).clone(),
        solver: form.solver,
        foot_plant: form.foot_plant,
        name: form.clip_name(),
    };
    Ok((import, rig))
}

/// Starts an import as an editor job and returns its id. With `write` the clips go to the form's
/// output folder, otherwise they are only previewed.
///
/// # Errors
///
/// `mocap_busy` while an import runs, `mocap_bad_request` for a missing path, `mocap_bad_character`,
/// `path_outside_project`, the settings' and manifest's [`MocapError`] codes, `job_start_failed`.
pub fn start(world: &mut World, form: &ImportForm, write: bool) -> Result<String, PanelError> {
    tick(world);
    if world
        .get_resource_or_insert_with(VideoMocap::default)
        .running
        .is_some()
    {
        return Err(PanelError::new(
            "mocap_busy",
            "a video motion capture import is already running",
        ));
    }
    let root = crate::agent_ext::agent_root(world);
    let (import, character) = prepare(&root, form)?;
    let folder = write
        .then(|| project_file(&root, "out_dir", &form.out_dir))
        .transpose()?;
    let label = format!("Video motion capture: {}", import.name);
    let job = WorkerJob::spawn(world, JOB_KIND, JOB_KIND, label, "video-mocap", move |cx| {
        let cancelled = || cx.cancelled();
        let progress = |share: f32, what: &str| cx.progress(Some(f64::from(share)), what);
        let watch = Watch {
            cancelled: &cancelled,
            progress: &progress,
        };
        match &folder {
            Some(folder) => import::run(&import, folder, watch),
            None => import::build(&import, watch).map(|build| (build, Vec::new())),
        }
    })
    .map_err(|e| PanelError::new("job_start_failed", e))?;
    let id = job.id.clone();
    let mut state = world.resource_mut::<VideoMocap>();
    state.error = None;
    state.running = Some(Running {
        job,
        form: form.clone(),
        character,
    });
    Ok(id)
}

/// Asks the running import to stop.
pub fn cancel(world: &World) {
    if let Some(running) = world
        .get_resource::<VideoMocap>()
        .and_then(|state| state.running.as_ref())
    {
        running.job.cancel();
    }
}

/// Follows the running import and ends its job when the worker returned. The editor's job tick
/// calls it every frame; the window and the agent method call it too.
pub fn tick(world: &mut World) {
    let Some(mut running) = world
        .get_resource_mut::<VideoMocap>()
        .and_then(|mut state| state.running.take())
    else {
        return;
    };
    let fraction = running.job.context().fraction();
    let Some(outcome) = running.job.take() else {
        let label = running.job.context().message();
        running.job.sync_row(world, &label, fraction);
        world.resource_mut::<VideoMocap>().running = Some(running);
        return;
    };
    let Running { job, form, character } = running;
    let failed = match outcome {
        Ok(Ok((build, written))) => {
            let finished = Finished {
                build,
                written,
                character,
                form,
            };
            let value = finished.json();
            if !finished.written.is_empty() {
                // New files in the project: the Content Browser rescans.
                crate::content_index::invalidate(world);
            }
            let mut state = world.resource_mut::<VideoMocap>();
            state.finished = Some(Arc::new(finished));
            state.last_result = Some(value.clone());
            job.end(world, Ok((value, false)));
            return;
        }
        Ok(Err(MocapError::Cancelled)) => {
            let value = json!({ "written": [], "count": 0, "cancelled": true });
            world.resource_mut::<VideoMocap>().last_result = Some(value.clone());
            job.end(world, Ok((value, true)));
            return;
        }
        Ok(Err(error)) => stage_error(&error),
        Err(panic) => PanelError::new("mocap_worker_stopped", panic),
    };
    let mut state = world.resource_mut::<VideoMocap>();
    state.last_result = Some(json!({ "error": failed.json() }));
    state.error = Some(failed.clone());
    job.end(world, Err((&failed.code, failed.message)));
}

/// Waits for the running import and applies it.
pub fn wait(world: &mut World) {
    if let Some(mut state) = world.get_resource_mut::<VideoMocap>()
        && let Some(running) = state.running.as_mut()
    {
        running.job.wait();
    }
    tick(world);
}

// ---------------------------------------------------------------------------------------------
// Agent method
// ---------------------------------------------------------------------------------------------

fn bad_request(message: impl Into<String>) -> PanelError {
    PanelError::new("mocap_bad_request", message)
}

fn text(params: &Value, key: &str) -> Result<Option<String>, PanelError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(bad_request(format!("`{key}` must be a string"))),
    }
}

fn number(params: &Value, key: &str) -> Result<Option<f64>, PanelError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_f64()
            .map(Some)
            .ok_or_else(|| bad_request(format!("`{key}` must be a number"))),
    }
}

fn flag(params: &Value, key: &str) -> Result<Option<bool>, PanelError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_bool()
            .map(Some)
            .ok_or_else(|| bad_request(format!("`{key}` must be true or false"))),
    }
}

fn person(params: &Value) -> Result<PersonChoice, PanelError> {
    let refused = || {
        bad_request(
            "`person` must be \"largest\", a number from the report's list, or { time, x, y } in seconds and pixels",
        )
    };
    match params.get("person") {
        None | Some(Value::Null) => Ok(PersonChoice::Largest),
        Some(Value::String(s)) if s == "largest" => Ok(PersonChoice::Largest),
        Some(value @ Value::Number(_)) => value
            .as_u64()
            .and_then(|n| usize::try_from(n).ok())
            .map(PersonChoice::Index)
            .ok_or_else(refused),
        Some(value @ Value::Object(_)) => {
            let part = |key: &str| value.get(key).and_then(Value::as_f64).ok_or_else(refused);
            Ok(PersonChoice::Near {
                time: part("time")?,
                x: part("x")?,
                y: part("y")?,
            })
        }
        Some(_) => Err(refused()),
    }
}

/// The form a request describes. A setting that is not given has its default, whatever the window
/// shows.
fn form_of(params: &Value) -> Result<ImportForm, PanelError> {
    let default = ImportForm::default();
    let keypoints = text(params, "keypoints")?;
    let sample = flag(params, "sample")?.unwrap_or(false);
    let network = text(params, "network")?;
    let source = match (&keypoints, sample, &network) {
        (Some(_), false, None) => PointSource::File,
        (None, true, None) => PointSource::Sample,
        (None, false, Some(_)) => PointSource::Detector,
        _ => {
            return Err(bad_request(
                "give one of `keypoints`, `sample: true`, or `network` with `weights` and `video`",
            ));
        }
    };
    Ok(ImportForm {
        source,
        keypoints: keypoints.unwrap_or_default(),
        video: text(params, "video")?.unwrap_or_default(),
        network: network.unwrap_or(default.network),
        weights: text(params, "weights")?.unwrap_or_default(),
        lifter_weights: text(params, "lifter_weights")?.unwrap_or_default(),
        weights_manifest: text(params, "weights_manifest")?.unwrap_or_default(),
        character: text(params, "character")?.unwrap_or(default.character),
        height: number(params, "height")?.unwrap_or(default.height),
        person: person(params)?,
        min_confidence: number(params, "min_confidence")?.unwrap_or(default.min_confidence),
        max_gap: number(params, "max_gap")?.unwrap_or(default.max_gap),
        smooth_hz: number(params, "smooth_hz")?.unwrap_or(default.smooth_hz),
        solver: match params.get("solver") {
            None | Some(Value::Null) => default.solver,
            Some(value) => solver::parse_solver(value)
                .map_err(|_| bad_request("`solver` must be Transfer or WholeBody"))?,
        },
        foot_plant: flag(params, "foot_plant")?.unwrap_or(default.foot_plant),
        name: text(params, "name")?.unwrap_or_default(),
        out_dir: text(params, "out_dir")?.unwrap_or_default(),
    })
}

/// `assets.video_mocap_import { keypoints | sample | network + weights + video, ... }`.
fn video_mocap_import(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let request = || -> Result<(ImportForm, bool, bool), PanelError> {
        Ok((
            form_of(params)?,
            flag(params, "wait")?.unwrap_or(false),
            flag(params, "show")?.unwrap_or(false),
        ))
    };
    let (form, wait_for_end, show) = request().map_err(|e| e.rpc(HINT))?;
    let write = !form.out_dir.trim().is_empty();
    let job = start(world, &form, write).map_err(|e| e.rpc(HINT))?;
    let mut state = world.resource_mut::<VideoMocap>();
    state.form = form;
    state.open |= show;
    if wait_for_end {
        wait(world);
        let result = world.resource::<VideoMocap>().last_result.clone();
        return Ok(json!({ "job": job, "done": true, "result": result }));
    }
    Ok(json!({ "job": job, "done": false }))
}

const fn param(
    name: &'static str,
    kind: &'static str,
    required: bool,
    description: &'static str,
) -> ParamSchema {
    ParamSchema {
        name,
        kind,
        required,
        description,
    }
}

const PARAMS: &[ParamSchema] = &[
    param(
        "keypoints",
        "string",
        false,
        "A keypoint file (JSON, format regia-keypoints) another program wrote for the video.",
    ),
    param(
        "sample",
        "boolean",
        false,
        "Use the walk that ships with the engine instead of a file.",
    ),
    param(
        "network",
        "string",
        false,
        "Detect the points in `video` with this network of the weights manifest (needs a build with the detector).",
    ),
    param("weights", "string", false, "The weight file of `network`."),
    param(
        "video",
        "string",
        false,
        "The video (.webm or .mkv): read by `network`, otherwise only shown in the window.",
    ),
    param(
        "lifter_weights",
        "string",
        false,
        "The weight file of the regia-lifter network; without it the geometric lifter is used.",
    ),
    param(
        "weights_manifest",
        "string",
        false,
        "A project weights manifest (RON) with the SHA-256 pins of the networks; default: the engine's.",
    ),
    param(
        "character",
        "string",
        false,
        "The character: a built-in rig (demo, fixture:source, fixture:target) or a .glb/.gltf/.bvh path. Default demo.",
    ),
    param(
        "height",
        "number",
        false,
        "The performer's height in meters, 0.5 to 2.6. Default 1.72.",
    ),
    param(
        "person",
        "string|integer|object",
        false,
        "Who becomes the clip: \"largest\" (default), an index into the people by size, or { time, x, y } in seconds \
         and pixels.",
    ),
    param(
        "min_confidence",
        "number",
        false,
        "Points below this confidence are not used, 0.01 to 0.99. Default 0.3.",
    ),
    param(
        "max_gap",
        "number",
        false,
        "The longest gap that is filled in, seconds, 0 to 2. Default 0.25.",
    ),
    param(
        "smooth_hz",
        "number",
        false,
        "Smoothing cut-off in hertz, 0.5 to 30; lower is smoother. Default 6.",
    ),
    param(
        "solver",
        "string",
        false,
        "How the motion is moved to the character: WholeBody (default) or Transfer.",
    ),
    param(
        "foot_plant",
        "boolean",
        false,
        "Hold planted feet on the character. Default true.",
    ),
    param(
        "name",
        "string",
        false,
        "The clips' name; more clips get -2, -3. Default: the input file's name.",
    ),
    param(
        "out_dir",
        "string",
        false,
        "The folder the clips are written to. Without it the import is only previewed and nothing is written.",
    ),
    param("show", "boolean", false, "Open the import window on the result."),
    param("wait", "boolean", false, "Return when the job has ended."),
];

/// The agent methods of this module.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![(
        MethodSchema {
            name: "assets.video_mocap_import",
            tool: "assets_video_mocap_import",
            description: "Turn the body points of a video into clips for a character: from a keypoint file, or \
                found in the video by a detector network the user supplies. Runs on this computer as a cancellable \
                editor job (`agent.job_status`, `editor.cancel_job { id }`); clips are moved into `out_dir` only when \
                every one is written, so a cancel writes none. The report has the frames used, the gaps filled and \
                left, foot slide and confidence.",
            params: PARAMS,
            result: "{ job, done, result?: { written, count, cancelled, report: { frames, frames_used, people, person, \
                confidence, reprojection_px, gaps_filled, gaps_long, contacts, clips }, clips: [{ name, start_s, \
                duration_s, foot_slide_m, planted_frames, joint_limit_hits, hand_reach_error_mean_m }] } }",
            mutating: true,
            permission: Permission::Assets,
        },
        video_mocap_import as Handler,
    )]
}

/// Whether a name is a rig the editor builds itself.
fn is_builtin_rig(name: &str) -> bool {
    BUILTIN_RIGS.contains(&name)
}
