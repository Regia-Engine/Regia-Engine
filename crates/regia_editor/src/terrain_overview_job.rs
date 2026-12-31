// SPDX-License-Identifier: MPL-2.0
//! Terrain ▸ Overview (ADR-8596): a count source's north-up shaded overview baked off the editor
//! thread as the cancellable job `terrain_overview:<n>` and published as a registered pair (the PNG
//! and its descriptor `<name>.overview.json`, `docs/formats/terrain.md` § 16).
//!
//! The job runs the same service as `terrain.bake_overview { register: true }` and
//! `regia terrain source-overview` ([`regia_agent::publish_project_overview`]), so the three agree on
//! settings, markers, cache and output by construction. Entity markers are resolved on the editor
//! thread when the job starts.
//!
//! - **Start**: [`start`] / `editor.terrain_overview_start` (the `terrain.bake_overview`
//!   parameters). A current pair is not baked again (`cached: true` in the result).
//! - **Wait**: the agent event [`EVENT_KIND`] `"<job> done"` (or `cancelled`, `failed`);
//!   `play.wait_until { events_contain }` waits on it without polling.
//! - **Status**: [`status`] / `editor.terrain_overview_status`, or `agent.job_status { id }`.
//! - **Cancel**: `editor.cancel_job { id }` (or `agent.job_cancel`, or the task row). The worker
//!   checks the cancel at every bake step and once more before publication; a cancelled job leaves
//!   no PNG, descriptor or temporary file, and an earlier pair untouched.

use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::mpsc::Receiver;

use regia_agent::protocol::{INVALID_PARAMS, NOT_FOUND, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_app::prelude::*;
use regia_terrain::overview::OverviewLayer;
use serde_json::{Value, json};

use crate::editor_jobs::{WorkerContext, WorkerJob};
use crate::viewport_agent::Handler;

/// The job kind (`terrain_overview:<n>`).
pub const JOB_KIND: &str = "terrain_overview";

/// The background-task row id.
const TASK: &str = "terrain_overview";

/// The agent event kind every transition is recorded under.
pub const EVENT_KIND: &str = "terrain_overview";

const HINT: &str = "see book/agents/terrain-source.md";

fn coded(status: i64, code: &str, message: impl Into<String>) -> RpcError {
    RpcError::new(status, code, message, HINT)
}

type Outcome = Result<Value, RpcError>;

/// The running overview job.
#[derive(Resource, Debug)]
pub struct TerrainOverviewJob {
    /// The job id (`terrain_overview:<n>`).
    pub id: String,
    /// The request (`terrain.bake_overview`'s parameters).
    pub params: Value,
    job: WorkerJob<Outcome>,
}

/// How the last overview job ended, and its report (what `editor.terrain_overview_status` answers
/// for it).
#[derive(Resource, Debug, Clone, PartialEq)]
pub struct TerrainOverviewLast {
    /// The job id.
    pub id: String,
    /// `done`, `cancelled` or `failed`.
    pub state: &'static str,
    /// `{ job, state, result? , error? }`.
    pub report: Value,
}

/// Tests: the next job's worker waits for this channel before it bakes, so a test cancels it at a
/// known point without sleeping.
#[derive(Resource)]
pub struct TerrainOverviewStartGate(pub Mutex<Option<Receiver<()>>>);

fn emit(world: &mut World, id: &str, state: &str) {
    let frame = world.get_resource::<Time>().map_or(0, |t| t.frame_count());
    if let Some(mut log) = world.get_resource_mut::<regia_agent::AgentEventLog>() {
        log.push_host(
            frame,
            EVENT_KIND,
            json!({ "event": format!("{id} {state}"), "job": id, "state": state }),
        );
    }
}

fn project_root(world: &World) -> Result<PathBuf, RpcError> {
    world
        .get_resource::<crate::agent_ext::EditorProject>()
        .and_then(|p| p.root.clone())
        .ok_or_else(|| {
            coded(
                INVALID_PARAMS,
                "terrain_overview_no_project",
                "open a project first",
            )
        })
}

/// Starts an overview bake as job `terrain_overview:<n>` and answers its id.
///
/// # Errors
///
/// `terrain_overview_busy` (a job runs: wait for it or cancel it), `terrain_overview_no_project`,
/// `invalid_params` for malformed settings or markers, `terrain_overview_failed` (the worker
/// cannot start).
pub fn start(world: &mut World, params: Value) -> Result<String, RpcError> {
    if let Some(running) = world.get_resource::<TerrainOverviewJob>() {
        return Err(coded(
            INVALID_PARAMS,
            "terrain_overview_busy",
            format!("{} is running; wait for it or cancel it first", running.id),
        ));
    }
    for key in ["path", "output"] {
        if params.get(key).and_then(Value::as_str).is_none() {
            return Err(RpcError::invalid_params(format!("{key} is required")));
        }
    }
    // Settings and markers are checked (and entity markers resolved) before the job starts.
    regia_agent::overview_settings(&params)?;
    let markers = regia_agent::overview_markers(Some(world), &params)?;
    let root = project_root(world)?;
    let policy = world
        .get_resource::<regia_agent::TerrainSourcePolicy>()
        .copied()
        .unwrap_or_default()
        .limits;
    let gate = world
        .remove_resource::<TerrainOverviewStartGate>()
        .and_then(|g| g.0.into_inner().ok().flatten());
    let worker_params = params.clone();
    let output = params
        .get("output")
        .and_then(Value::as_str)
        .unwrap_or("?")
        .to_owned();
    let job = WorkerJob::spawn(
        world,
        JOB_KIND,
        TASK,
        format!("baking terrain overview {output}"),
        "regia-terrain-overview",
        move |cx: WorkerContext| {
            if let Some(gate) = gate {
                cx.progress(Some(0.0), "waiting");
                let _ = gate.recv();
            }
            run(&root, policy, &worker_params, markers, &cx)
        },
    )
    .map_err(|e| coded(INVALID_PARAMS, "terrain_overview_failed", e))?;
    let id = job.id.clone();
    world.insert_resource(TerrainOverviewJob {
        id: id.clone(),
        params,
        job,
    });
    emit(world, &id, "running");
    Ok(id)
}

fn run(
    root: &std::path::Path,
    policy: regia_terrain::source::ImportLimits,
    params: &Value,
    markers: Vec<regia_terrain::overview::OverviewMarker>,
    cx: &WorkerContext,
) -> Outcome {
    let _span = tracing::info_span!(target: "regia_editor", "terrain_overview.job").entered();
    regia_agent::publish_project_overview(root, policy, params, markers, |p| {
        cx.progress(
            Some(f64::from(p.step) / f64::from(p.steps.max(1))),
            if p.step == p.steps { "publishing" } else { "baking" },
        );
        if cx.cancelled() {
            std::ops::ControlFlow::Break(())
        } else {
            std::ops::ControlFlow::Continue(())
        }
    })
}

fn error_code(e: &RpcError) -> String {
    e.data
        .as_ref()
        .and_then(|d| d.get("code"))
        .and_then(Value::as_str)
        .unwrap_or("terrain_overview_failed")
        .to_owned()
}

/// Polls the running job (every frame, [`crate::editor_jobs::tick`]) and ends it when its worker
/// returned. Never waits.
pub fn tick_job(world: &mut World) {
    let Some(mut running) = world.remove_resource::<TerrainOverviewJob>() else {
        return;
    };
    let Some(outcome) = running.job.take() else {
        let message = running.job.context().message();
        running
            .job
            .sync_row(world, &message, running.job.context().fraction());
        world.insert_resource(running);
        return;
    };
    let id = running.id.clone();
    let (state, report) = match outcome {
        Ok(Ok(result)) => {
            running.job.end(world, Ok((result.clone(), false)));
            ("done", json!({ "job": id, "state": "done", "result": result }))
        }
        Ok(Err(e)) if error_code(&e) == "terrain_overview_cancelled" => {
            let result = json!({ "state": "cancelled", "published": false });
            running.job.end(world, Ok((result, true)));
            (
                "cancelled",
                json!({ "job": id, "state": "cancelled", "published": false }),
            )
        }
        Ok(Err(e)) => {
            let code = error_code(&e);
            running.job.end(world, Err((code.as_str(), e.message.clone())));
            (
                "failed",
                json!({ "job": id, "state": "failed", "error": { "code": code, "message": e.message, "data": e.data } }),
            )
        }
        Err(panic) => {
            running
                .job
                .end(world, Err(("terrain_overview_failed", panic.clone())));
            (
                "failed",
                json!({ "job": id, "state": "failed", "error": { "code": "terrain_overview_failed", "message": panic } }),
            )
        }
    };
    world.insert_resource(TerrainOverviewLast {
        id: id.clone(),
        state,
        report,
    });
    emit(world, &id, state);
}

/// Waits for a running worker and ends its job: for blocking callers and tests.
pub fn finish_now(world: &mut World) {
    if let Some(mut running) = world.get_resource_mut::<TerrainOverviewJob>() {
        running.job.wait();
    }
    tick_job(world);
}

/// Waits for the running worker to return without ending its job: the next [`tick_job`] (the next
/// frame) does, so the frame the end event appears in is deterministic.
pub fn wait_worker(world: &mut World) {
    if let Some(mut running) = world.get_resource_mut::<TerrainOverviewJob>() {
        running.job.wait();
    }
}

/// The job's state: the running one when `id` is `None` or matches (with progress), else the last
/// ended one (with its result or error).
///
/// # Errors
///
/// `terrain_overview_not_found` for an id the editor has no record of.
pub fn status(world: &World, id: Option<&str>) -> Result<Value, RpcError> {
    if let Some(running) = world.get_resource::<TerrainOverviewJob>()
        && id.is_none_or(|id| id == running.id)
    {
        return Ok(json!({
            "job": running.id, "state": "running",
            "progress": { "fraction": running.job.context().fraction(), "message": running.job.context().message() },
            "params": running.params,
        }));
    }
    if let Some(last) = world.get_resource::<TerrainOverviewLast>()
        && id.is_none_or(|id| id == last.id)
    {
        return Ok(last.report.clone());
    }
    Err(coded(
        NOT_FOUND,
        "terrain_overview_not_found",
        match id {
            Some(id) => format!("no terrain overview job {id}"),
            None => "no terrain overview job has run".to_owned(),
        },
    ))
}

/// Longest side, in pixels, of the Overview section's preview of the baked image.
pub const THUMB_MAX: u32 = 256;

/// The baked overview as the panel shows it (KI-ED-095): the PNG of the last `done` job, cut down
/// to [`THUMB_MAX`] on its longest side, and the texture the panel uploaded for it.
#[derive(Resource, Clone, Default)]
pub struct TerrainOverviewThumb {
    /// The job the image belongs to (`terrain_overview:<n>`); a new job reloads it.
    pub id: String,
    /// The project-relative PNG it was read from.
    pub output: String,
    /// The preview, or why there is none (a missing or unreadable file).
    pub image: Option<Result<egui::ColorImage, String>>,
    /// The uploaded texture of `image`.
    pub texture: Option<egui::TextureHandle>,
}

/// Reads the project-relative PNG `output` and cuts it down to [`THUMB_MAX`] on its longest side
/// (an image already that small is kept at its size).
///
/// # Errors
///
/// A readable reason when `output` leaves the project folder, or the file is missing or not an image.
pub fn load_thumbnail(root: &std::path::Path, output: &str) -> Result<egui::ColorImage, String> {
    let rel = std::path::Path::new(output);
    if output.contains(':')
        || !rel
            .components()
            .all(|part| matches!(part, std::path::Component::Normal(_)))
    {
        return Err(format!("{output} is not a path inside the project"));
    }
    let image = image::ImageReader::open(root.join(rel))
        .map_err(|e| format!("{output}: {e}"))?
        .with_guessed_format()
        .map_err(|e| format!("{output}: {e}"))?
        .decode()
        .map_err(|e| format!("{output}: {e}"))?;
    let image = if image.width().max(image.height()) > THUMB_MAX {
        image.thumbnail(THUMB_MAX, THUMB_MAX)
    } else {
        image
    };
    let rgba = image.to_rgba8();
    Ok(egui::ColorImage::from_rgba_unmultiplied(
        [rgba.width() as usize, rgba.height() as usize],
        rgba.as_raw(),
    ))
}

/// Keeps [`TerrainOverviewThumb`] for the last `done` job: loads the image once per job (a failure is
/// kept as the reason, not retried every frame).
fn refresh_thumb(world: &mut World) {
    let Some((id, output)) = world
        .get_resource::<TerrainOverviewLast>()
        .filter(|last| last.state == "done")
        .map(|last| {
            (
                last.id.clone(),
                last.report
                    .pointer("/result/output")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
            )
        })
    else {
        world.remove_resource::<TerrainOverviewThumb>();
        return;
    };
    if world
        .get_resource::<TerrainOverviewThumb>()
        .is_some_and(|thumb| thumb.id == id)
    {
        return;
    }
    let image = project_root(world)
        .map_err(|e| e.message)
        .and_then(|root| load_thumbnail(&root, &output));
    world.insert_resource(TerrainOverviewThumb {
        id,
        output,
        image: Some(image),
        texture: None,
    });
}

/// The Terrain panel's Overview fields.
#[derive(Resource, Debug, Clone, PartialEq)]
pub struct TerrainOverviewPanel {
    /// The overview PNG, project-relative (the descriptor goes beside it).
    pub output: String,
    /// Keep the source's aspect ratio (letterbox) instead of the legacy stretch.
    pub preserve_aspect: bool,
    /// Output width and height, pixels.
    pub size: [u32; 2],
    /// What the image shows: shaded ground or the slope ramp.
    pub layer: OverviewLayer,
    /// Hatch the ground steeper than `passable_max_slope_deg`, on either layer.
    pub hatch_impassable: bool,
    /// The steepest passable slope, degrees. Kept while the hatch is off, so turning it on again
    /// finds the last value.
    pub passable_max_slope_deg: f64,
    /// The last result or error.
    pub message: String,
}

/// The hatch slope the panel offers: the request's bounds, 0 and 90 degrees, are exclusive.
const PASSABLE_SLOPE_DEG: std::ops::RangeInclusive<f64> = 0.1..=89.9;

impl Default for TerrainOverviewPanel {
    fn default() -> Self {
        Self {
            output: "assets/maps/overview.png".into(),
            preserve_aspect: true,
            size: [512, 512],
            layer: OverviewLayer::Shaded,
            hatch_impassable: false,
            passable_max_slope_deg: 35.0,
            message: String::new(),
        }
    }
}

impl TerrainOverviewPanel {
    /// The `editor.terrain_overview_start` parameters for the Import source fields' source. The
    /// layer and the hatch slope are sent only when they differ from the service's defaults
    /// (shaded, no hatch).
    #[must_use]
    pub fn params(&self, source: &crate::terrain_source_import::TerrainSourcePanel) -> Value {
        let fit = if self.preserve_aspect {
            "preserve_aspect"
        } else {
            "stretch"
        };
        let mut params = json!({
            "path": source.path,
            "output": self.output,
            "overview": {
                "size": self.size,
                "fit": fit,
            },
        });
        if self.layer != OverviewLayer::default() {
            params["overview"]["layer"] = json!(self.layer.as_str());
        }
        if self.hatch_impassable {
            params["overview"]["passable_max_slope_deg"] = json!(self.passable_max_slope_deg);
        }
        if !source.mapping.trim().is_empty() {
            params["mapping"] = json!(source.mapping.trim());
        }
        if let Ok(png @ Value::Object(_)) = serde_json::from_str::<Value>(&source.png) {
            params["png"] = png;
        }
        params
    }
}

/// The Terrain panel's Overview section: the Import source fields' source, an output, fit, size,
/// layer and hatch slope; Bake (`editor.terrain_overview_start`) and, while it runs, Cancel (`editor.cancel_job`).
pub fn panel_ui(ui: &mut egui::Ui, world: &mut World) {
    let mut panel = world
        .get_resource::<TerrainOverviewPanel>()
        .cloned()
        .unwrap_or_default();
    ui.heading(tr!("ed-terrain-overview-job-overview", "Overview"));
    ui.label(tr!(
        "ed-terrain-overview-job-north-up-shaded-image-of",
        "North-up shaded image of the source above, with its world mapping (.overview.json)."
    ));
    ui.horizontal(|ui| {
        ui.label(tr!("ed-terrain-overview-job-output", "Output"));
        ui.add(crate::controls::floor_text_line(ui, &mut panel.output));
    });
    ui.checkbox(
        &mut panel.preserve_aspect,
        tr!(
            "ed-terrain-overview-job-keep-aspect-ratio-letterbox",
            "Keep aspect ratio (letterbox)"
        ),
    );
    ui.horizontal(|ui| {
        ui.label(tr!("ed-terrain-overview-job-size", "Size"));
        ui.add(egui::DragValue::new(&mut panel.size[0]).range(2..=2048));
        ui.add(egui::DragValue::new(&mut panel.size[1]).range(2..=2048));
    });
    ui.horizontal(|ui| {
        ui.label(tr!("ed-terrain-overview-job-layer", "Layer"));
        ui.radio_value(
            &mut panel.layer,
            OverviewLayer::Shaded,
            tr!("ed-terrain-overview-job-layer-shaded", "Shaded"),
        );
        ui.radio_value(
            &mut panel.layer,
            OverviewLayer::Slope,
            tr!("ed-terrain-overview-job-layer-slope", "Slope"),
        );
    });
    ui.horizontal(|ui| {
        ui.checkbox(
            &mut panel.hatch_impassable,
            tr!(
                "ed-terrain-overview-job-hatch-impassable-slopes",
                "Hatch impassable slopes"
            ),
        );
        let response = ui.add_enabled(
            panel.hatch_impassable,
            egui::DragValue::new(&mut panel.passable_max_slope_deg)
                .range(PASSABLE_SLOPE_DEG)
                .speed(0.5)
                .max_decimals(1)
                .suffix("°"),
        );
        crate::a11y_audit::named_drag_value(
            response,
            &tr!(
                "ed-terrain-overview-job-maximum-passable-slope-degrees",
                "Maximum passable slope, degrees"
            ),
            panel.passable_max_slope_deg,
        );
    });
    let running = world.get_resource::<TerrainOverviewJob>().map(|r| r.id.clone());
    match running {
        None => {
            if ui
                .button(tr!("ed-terrain-overview-job-bake-overview", "Bake overview"))
                .clicked()
            {
                let source = world
                    .get_resource::<crate::terrain_source_import::TerrainSourcePanel>()
                    .cloned()
                    .unwrap_or_default();
                panel.message = match start(world, panel.params(&source)) {
                    Ok(id) => format!("{id}: baking"),
                    Err(e) => e.message,
                };
            }
        }
        Some(id) => {
            let fraction = status(world, Some(&id))
                .ok()
                .and_then(|s| s.pointer("/progress/fraction").and_then(Value::as_f64))
                .unwrap_or(0.0);
            ui.label(format!("{id}: {:.0} %", fraction * 100.0));
            if ui
                .button(tr!("ed-terrain-overview-job-cancel-overview", "Cancel overview"))
                .clicked()
            {
                panel.message = match crate::editor_jobs::cancel_job(world, &json!({ "id": id })) {
                    Ok(_) => format!("{id}: cancelling"),
                    Err(e) => e.message,
                };
            }
        }
    }
    if let Some(last) = world.get_resource::<TerrainOverviewLast>() {
        let r = &last.report;
        let line = match last.state {
            "done" => format!(
                "{}: {} ({}), {} m/px, scale bar {} m{}",
                last.id,
                r.pointer("/result/output").and_then(Value::as_str).unwrap_or("?"),
                r.pointer("/result/descriptor")
                    .and_then(Value::as_str)
                    .unwrap_or("?"),
                r.pointer("/result/mapping/meters_per_pixel/0")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0),
                r.pointer("/result/legend/scale_bar_m")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0),
                if r.pointer("/result/cached").and_then(Value::as_bool) == Some(true) {
                    ", up to date"
                } else {
                    ""
                },
            ),
            state => format!(
                "{}: {state} {}",
                last.id,
                r.pointer("/error/message").and_then(Value::as_str).unwrap_or("")
            ),
        };
        ui.label(line);
    }
    refresh_thumb(world);
    if let Some(mut thumb) = world.remove_resource::<TerrainOverviewThumb>() {
        match &thumb.image {
            Some(Ok(image)) => {
                if thumb.texture.is_none() {
                    thumb.texture = Some(ui.ctx().load_texture(
                        "terrain-overview-thumb",
                        image.clone(),
                        egui::TextureOptions::LINEAR,
                    ));
                }
                if let Some(texture) = &thumb.texture {
                    let response = ui.add(
                        egui::Image::new(texture)
                            .fit_to_exact_size(egui::vec2(image.size[0] as f32, image.size[1] as f32)),
                    );
                    crate::a11y_audit::name(
                        response,
                        egui::WidgetType::Image,
                        &tr!(
                            "ed-terrain-overview-job-overview-image-x-px-preview",
                            "Overview image { $output } ({ $n } x { $n2 } px preview)",
                            output = thumb.output,
                            n = image.size[0],
                            n2 = image.size[1]
                        ),
                    );
                }
            }
            Some(Err(why)) => {
                ui.label(tr!(
                    "ed-terrain-overview-job-no-preview",
                    "No preview: { $why }",
                    why = why
                ));
            }
            None => {}
        }
        world.insert_resource(thumb);
    }
    if !panel.message.is_empty() {
        ui.label(&panel.message);
    }
    world.insert_resource(panel);
}

fn agent_start(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let id = start(world, params.clone())?;
    Ok(json!({ "job": id, "state": "running" }))
}

fn agent_status(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    tick_job(world);
    status(world, params.get("job").and_then(Value::as_str))
}

/// The agent methods of the overview job.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![
        (
            MethodSchema {
                name: "editor.terrain_overview_start",
                tool: "terrain_overview_start",
                description: "Start a registered terrain overview bake (ADR-8596) as the cancellable job \
                    `terrain_overview:<n>`: the terrain.bake_overview { register: true } parameters (path, png?, \
                    mapping?, raster?, limits?, output, overview? with fit, markers?). Wait for the agent event \
                    `terrain_overview` \"<job> done\" (play.wait_until events_contain); cancel with \
                    editor.cancel_job { id } (nothing is published). Errors terrain_overview_busy, \
                    terrain_overview_no_project, terrain_overview_failed, invalid_params.",
                params: &[
                    ParamSchema {
                        name: "path",
                        kind: "string",
                        required: true,
                        description: "Project-relative .json or .png count source.",
                    },
                    ParamSchema {
                        name: "output",
                        kind: "string",
                        required: true,
                        description: "Project-relative overview .png; the descriptor <name>.overview.json goes beside it.",
                    },
                    ParamSchema {
                        name: "overview",
                        kind: "object",
                        required: false,
                        description: "As terrain.bake_overview: size, fit (stretch | preserve_aspect), relief, contour_step_m, blur_passes, light, ambient, contrast, frame_pixels, layer (shaded: hillshade and contours, the default | slope: slope angle on a fixed color ramp up to 45 degrees), passable_max_slope_deg (hatch ground steeper than this on either layer; 0 to 90 exclusive, default no hatch).",
                    },
                    ParamSchema {
                        name: "markers",
                        kind: "array",
                        required: false,
                        description: "As terrain.bake_overview: {label?, xz} or {label?, entity}; entities resolve when the job starts.",
                    },
                    ParamSchema {
                        name: "png",
                        kind: "object",
                        required: false,
                        description: "PNG settings as for terrain.inspect_source.",
                    },
                    ParamSchema {
                        name: "mapping",
                        kind: "string",
                        required: false,
                        description: "A schema-2 heightfield.json, as for terrain.inspect_source.",
                    },
                    ParamSchema {
                        name: "raster",
                        kind: "string|object",
                        required: false,
                        description: "A raster descriptor, as for terrain.inspect_source.",
                    },
                    ParamSchema {
                        name: "limits",
                        kind: "object",
                        required: false,
                        description: "Lower import limits, as for terrain.inspect_source.",
                    },
                ],
                result: "{ job, state }",
                mutating: true,
                permission: Permission::Assets,
            },
            agent_start as Handler,
        ),
        (
            MethodSchema {
                name: "editor.terrain_overview_status",
                tool: "terrain_overview_status",
                description: "State of a terrain overview job: running (progress, params), done (result: the \
                    terrain.bake_overview { register: true } reply: mapping, legend, layer, slope_legend (null for a \
                    shaded layer without a hatch), markers, descriptor, cached), \
                    cancelled (published: false) or failed (error). Errors terrain_overview_not_found.",
                params: &[ParamSchema {
                    name: "job",
                    kind: "string",
                    required: false,
                    description: "The job id (`terrain_overview:<n>`); default the current or last job.",
                }],
                result: "{ job, state, progress?, params?, result?, published?, error? }",
                mutating: false,
                permission: Permission::Read,
            },
            agent_status as Handler,
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_png(path: &std::path::Path, size: [u32; 2]) {
        let mut image = image::RgbaImage::new(size[0], size[1]);
        for (x, _, pixel) in image.enumerate_pixels_mut() {
            *pixel = image::Rgba([(x % 256) as u8, 40, 200, 255]);
        }
        std::fs::create_dir_all(path.parent().expect("parent")).expect("dir");
        image.save(path).expect("png");
    }

    /// KI-ED-095: the panel's preview is the baked PNG cut down to `THUMB_MAX` on its longest side
    /// (aspect kept), and a path outside the project or a missing file is a reason, not a panic.
    #[test]
    fn the_thumbnail_keeps_the_aspect_and_caps_the_longest_side() {
        let root = regia_test_utils::unique_temp_dir("tov-thumb");
        write_png(&root.join("assets/maps/big.png"), [1024, 512]);
        write_png(&root.join("assets/maps/small.png"), [64, 32]);
        let big = load_thumbnail(&root, "assets/maps/big.png").expect("big");
        assert_eq!(big.size, [256, 128]);
        let small = load_thumbnail(&root, "assets/maps/small.png").expect("small");
        assert_eq!(small.size, [64, 32], "a small image keeps its size");
        assert!(load_thumbnail(&root, "../outside.png").is_err());
        assert!(load_thumbnail(&root, "/etc/passwd").is_err());
        assert!(load_thumbnail(&root, "assets/maps/missing.png").is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// KI-ED-095: after a job is done the Overview section loads and draws the image (one texture
    /// per job, the image's pixels in it); a job whose PNG is gone shows the reason instead.
    #[test]
    fn the_overview_section_draws_the_baked_image_of_the_last_done_job() {
        let root = regia_test_utils::unique_temp_dir("tov-panel");
        write_png(&root.join("assets/maps/ov.png"), [64, 32]);
        let mut world = World::new();
        world.insert_resource(crate::agent_ext::EditorProject {
            root: Some(root.clone()),
        });
        let done = |id: &str, output: &str| TerrainOverviewLast {
            id: id.to_owned(),
            state: "done",
            report: json!({ "job": id, "state": "done", "result": { "output": output } }),
        };
        let ctx = egui::Context::default();
        let draw = |world: &mut World| {
            crate::canvas_keys::test_input::frame(&ctx, [800.0, 900.0], Vec::new(), |ui| {
                panel_ui(ui, world);
            });
        };
        draw(&mut world);
        assert!(
            world.get_resource::<TerrainOverviewThumb>().is_none(),
            "no job, no image"
        );
        world.insert_resource(done("terrain_overview:1", "assets/maps/ov.png"));
        draw(&mut world);
        let thumb = world.resource::<TerrainOverviewThumb>();
        assert_eq!(thumb.id, "terrain_overview:1");
        let image = thumb.image.as_ref().expect("loaded").as_ref().expect("an image");
        assert_eq!(image.size, [64, 32]);
        assert_eq!(image.pixels[1].r(), 1, "the baked pixels, not a placeholder");
        assert!(thumb.texture.is_some(), "uploaded to the GPU side");
        world.insert_resource(done("terrain_overview:2", "assets/maps/gone.png"));
        draw(&mut world);
        let thumb = world.resource::<TerrainOverviewThumb>();
        assert_eq!(thumb.id, "terrain_overview:2");
        assert!(matches!(&thumb.image, Some(Err(why)) if why.contains("gone.png")));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A project with a small count source, the Import source fields pointing at it.
    fn overview_world(tag: &str) -> (World, PathBuf) {
        let root = regia_test_utils::unique_temp_dir(tag);
        std::fs::create_dir_all(root.join("assets/maps")).expect("dir");
        // 32 x 32 samples 1 m apart, rising 4 m per meter along X: about 76 degrees everywhere.
        let counts: Vec<u16> = (0..32 * 32u16).map(|i| (i % 32) * 400).collect();
        let source = json!({
            "schema": 2,
            "grid": { "cols": 32, "rows": 32, "cell_m": 1.0, "sample0_x_m": -15.5, "sample0_z_m": -15.5 },
            "units": { "kind": "counts", "meters_per_count": 0.01, "zero_counts": 0 },
            "counts": counts,
        });
        std::fs::write(root.join("assets/maps/source.json"), source.to_string()).expect("source");
        let mut world = World::new();
        world.insert_resource(crate::agent_ext::EditorProject {
            root: Some(root.clone()),
        });
        world.insert_resource(crate::terrain_source_import::TerrainSourcePanel {
            path: "assets/maps/source.json".into(),
            ..Default::default()
        });
        (world, root)
    }

    /// Sends an accessible action to a control of the Overview section.
    fn act(
        ctx: &egui::Context,
        world: &mut World,
        role: egui::accesskit::Role,
        name: &str,
        action: egui::accesskit::Action,
        data: Option<egui::accesskit::ActionData>,
    ) {
        crate::canvas_keys::test_input::act(ctx, [800.0, 900.0], (role, name), (action, data), |ui| {
            panel_ui(ui, world)
        });
    }

    /// The request the Bake overview button would send.
    fn request(world: &World) -> Value {
        world
            .resource::<TerrainOverviewPanel>()
            .params(world.resource::<crate::terrain_source_import::TerrainSourcePanel>())
    }

    /// The panel's layer and slope controls write the typed request values the shared parser reads.
    #[test]
    fn kib_editor_terrain_authoring_overview_controls_set_the_request() {
        use egui::accesskit::{Action, ActionData, Role};
        let (mut world, root) = overview_world("tov-controls");
        let ctx = egui::Context::default();
        act(&ctx, &mut world, Role::RadioButton, "Slope", Action::Click, None);
        let settings = regia_agent::overview_settings(&request(&world)).expect("settings");
        assert_eq!(settings.layer, regia_terrain::overview::OverviewLayer::Slope);
        assert_eq!(
            settings.passable_max_slope_deg, None,
            "no hatch until it is asked for"
        );

        act(
            &ctx,
            &mut world,
            Role::CheckBox,
            "Hatch impassable slopes",
            Action::Click,
            None,
        );
        let name = "Maximum passable slope, degrees";
        let set = |v: f64| Some(ActionData::NumericValue(v));
        act(
            &ctx,
            &mut world,
            Role::SpinButton,
            name,
            Action::SetValue,
            set(32.5),
        );
        let sent = request(&world);
        assert_eq!(sent["overview"]["layer"], "slope");
        assert_eq!(sent["overview"]["passable_max_slope_deg"], 32.5);
        let settings = regia_agent::overview_settings(&sent).expect("settings");
        assert_eq!(settings.passable_max_slope_deg, Some(32.5));

        // The control cannot leave the parser's exclusive bounds.
        for out_of_range in [-5.0, 0.0, 90.0, 400.0] {
            act(
                &ctx,
                &mut world,
                Role::SpinButton,
                name,
                Action::SetValue,
                set(out_of_range),
            );
            let settings = regia_agent::overview_settings(&request(&world))
                .unwrap_or_else(|e| panic!("{out_of_range} became a refused request: {}", e.message));
            assert!(
                settings
                    .passable_max_slope_deg
                    .is_some_and(|v| v > 0.0 && v < 90.0)
            );
        }

        act(
            &ctx,
            &mut world,
            Role::CheckBox,
            "Hatch impassable slopes",
            Action::Click,
            None,
        );
        act(&ctx, &mut world, Role::RadioButton, "Shaded", Action::Click, None);
        let settings = regia_agent::overview_settings(&request(&world)).expect("settings");
        assert_eq!(settings.layer, regia_terrain::overview::OverviewLayer::Shaded);
        assert_eq!(settings.passable_max_slope_deg, None);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The panel's request bakes: the job's result and the descriptor on disk carry the layer and
    /// the hatch slope that were picked.
    #[test]
    fn kib_editor_terrain_authoring_overview_layer_and_slope_reach_the_published_pair() {
        use egui::accesskit::{Action, ActionData, Role};
        let (mut world, root) = overview_world("tov-publish");
        let ctx = egui::Context::default();
        act(&ctx, &mut world, Role::RadioButton, "Slope", Action::Click, None);
        act(
            &ctx,
            &mut world,
            Role::CheckBox,
            "Hatch impassable slopes",
            Action::Click,
            None,
        );
        act(
            &ctx,
            &mut world,
            Role::SpinButton,
            "Maximum passable slope, degrees",
            Action::SetValue,
            Some(ActionData::NumericValue(20.0)),
        );
        let sent = request(&world);
        start(&mut world, sent).expect("started");
        finish_now(&mut world);
        let last = world.resource::<TerrainOverviewLast>().report.clone();
        assert_eq!(last["state"], "done", "{last}");
        assert_eq!(last["result"]["layer"], "slope", "{last}");
        assert_eq!(
            last["result"]["slope_legend"]["passable_max_slope_deg"], 20.0,
            "{last}"
        );
        assert!(root.join("assets/maps/overview.png").is_file());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Every invalid bound is refused before a job, a file or an event exists.
    #[test]
    fn kib_editor_terrain_authoring_overview_refuses_invalid_bounds() {
        let (mut world, root) = overview_world("tov-refuse");
        for overview in [
            json!({ "passable_max_slope_deg": 0.0 }),
            json!({ "passable_max_slope_deg": 90.0 }),
            json!({ "passable_max_slope_deg": -1.0 }),
            json!({ "passable_max_slope_deg": 1e300 }),
            json!({ "passable_max_slope_deg": "steep" }),
            json!({ "layer": "contours" }),
            json!({ "layer": 1 }),
            json!({ "max_slope": 30.0 }),
        ] {
            let params = json!({
                "path": "assets/maps/source.json",
                "output": "assets/maps/overview.png",
                "overview": overview,
            });
            let e = start(&mut world, params).expect_err("refused");
            assert_eq!(e.code, INVALID_PARAMS, "{overview}: {}", e.message);
            assert!(world.get_resource::<TerrainOverviewJob>().is_none(), "{overview}");
            assert!(
                world.get_resource::<TerrainOverviewLast>().is_none(),
                "{overview}"
            );
        }
        assert!(!root.join("assets/maps/overview.png").exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The editor's method descriptions name every setting `terrain.bake_overview` takes, with the
    /// same bounds, and the slope parts of its result.
    #[test]
    fn kib_editor_terrain_authoring_overview_schema_matches_bake_overview() {
        let methods = methods();
        let schema = |name: &str| {
            methods
                .iter()
                .map(|(schema, _)| schema)
                .find(|schema| schema.name == name)
                .expect("registered")
        };
        let start = schema("editor.terrain_overview_start");
        let overview = start
            .params
            .iter()
            .find(|p| p.name == "overview")
            .expect("overview")
            .description;
        let bake = regia_agent::schema::METHODS
            .iter()
            .find(|m| m.name == "terrain.bake_overview")
            .expect("terrain.bake_overview");
        let reference = bake
            .params
            .iter()
            .find(|p| p.name == "overview")
            .expect("overview")
            .description;
        for setting in [
            "size",
            "fit",
            "relief",
            "contour_step_m",
            "blur_passes",
            "light",
            "ambient",
            "contrast",
            "frame_pixels",
            "layer",
            "passable_max_slope_deg",
        ] {
            assert!(
                reference.contains(setting),
                "terrain.bake_overview lacks {setting}"
            );
            assert!(
                overview.contains(setting),
                "editor.terrain_overview_start lacks {setting}: {overview}"
            );
        }
        for value in [
            "stretch",
            "preserve_aspect",
            "shaded",
            "slope",
            "0 to 90 exclusive",
        ] {
            assert!(reference.contains(value), "terrain.bake_overview lacks {value}");
            assert!(
                overview.contains(value),
                "editor.terrain_overview_start lacks {value}: {overview}"
            );
        }
        let status = schema("editor.terrain_overview_status").description;
        for part in ["layer", "slope_legend"] {
            assert!(
                bake.result.contains(part),
                "terrain.bake_overview's result lacks {part}"
            );
            assert!(
                status.contains(part),
                "editor.terrain_overview_status lacks {part}: {status}"
            );
        }
    }
}
