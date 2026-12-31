// SPDX-License-Identifier: MPL-2.0
//! Terrain ▸ Erosion (spec 82 § 16, ADR-16079): [`regia_terrain::erode_terrain`] on the open
//! terrain, run off the editor thread as the cancellable job `terrain_erosion:<n>`.
//!
//! - **Start**: [`start`] / `editor.terrain_erode`. The job works on a copy of the heights, the
//!   region mask and the layer weights, so the editor stays live while it runs.
//! - **End**: the new heights go in as one undo step, through the active edit layer when the
//!   terrain has edit layers. The step also swaps the by-product maps, so undo brings back the
//!   maps that belong to the heights. A job whose terrain changed under it ends
//!   `terrain_erosion_changed` and leaves everything as it was.
//! - **Maps**: [`TerrainErosionMaps`] holds the maps of every eroded terrain for the session.
//!   `editor.terrain_erosion_maps` lists them with their numbers, `editor.terrain_erosion_save`
//!   writes them as 16-bit mask images that mask rules read.
//! - **Cancel**: `editor.cancel_job { id }`, the panel's button or the task row. The worker looks
//!   at the cancel before every water step and settling sweep.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::ControlFlow;
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex};

use regia_agent::protocol::{INVALID_PARAMS, NOT_FOUND, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_app::prelude::*;
use regia_core::math::IVec2;
use regia_terrain::brush::{Brush, StrokeRecord, StrokeSample, TerrainRegionMask};
use regia_terrain::{
    DirtyRect, EDIT_CELL_SIZE, EDITOR_EROSION_BUDGET, ErosionInput, ErosionMapSet, ErosionMapStats,
    ErosionPreset, ErosionStage, ErosionStats, ErosionWindow, MAX_LAYERS, MaskCurve, QuantizedMask,
    RainPattern, StrokeUndo, TalusMaterial, Terrain, TerrainErosionError, TerrainErosionMap,
    TerrainErosionParams, TerrainLayers, TerrainPaint, erode_terrain,
};
use serde_json::{Map, Value, json};

use crate::command::{CommandGroup, EditorCommand, UndoStack};
use crate::editor_jobs::{WorkerContext, WorkerJob};
use crate::viewport_agent::Handler;

/// The job kind (`terrain_erosion:<n>`).
pub const JOB_KIND: &str = "terrain_erosion";

/// The background-task row id.
const TASK: &str = "terrain_erosion";

/// The agent event kind every transition is recorded under.
pub const EVENT_KIND: &str = "terrain_erosion";

const HINT: &str = "see book/agents/terrain-erosion-maps.md";

/// Border simulated around a region when the request names none, samples.
const DEFAULT_PADDING: u32 = 32;

/// Largest border a request may ask for, samples.
const MAX_PADDING: u32 = 1024;

/// Longest side of the panel's map preview, pixels.
pub const PREVIEW_MAX: usize = 256;

fn coded(status: i64, code: &str, message: impl Into<String>) -> RpcError {
    RpcError::new(status, code, message, HINT)
}

/// What the worker hands back: the undoable edit and the maps, or why there is none.
enum Outcome {
    Done(Box<Finished>),
    Canceled,
    Failed(String),
}

struct Finished {
    /// The window heights the run started from.
    before: Vec<f32>,
    record: StrokeRecord<f32>,
    maps: ErodedMaps,
    stats: ErosionStats,
    duration_ms: u64,
}

/// One map's numbers and small preview, worked out by the job so that nothing has to scan a large
/// terrain on the editor thread.
#[derive(Debug, Clone, PartialEq)]
pub struct MapSummary {
    /// The map.
    pub map: TerrainErosionMap,
    /// Range, mean, percentiles and coverage.
    pub stats: ErosionMapStats,
    /// Value that reads as full intensity in the saved mask.
    pub scale: f32,
    /// Preview size, at most [`PREVIEW_MAX`] on the longer side.
    pub preview_size: [usize; 2],
    /// Mask intensities, row-major. Each pixel is the strongest of the samples under it, so thin
    /// channels stay visible.
    pub preview: Vec<u8>,
}

/// The by-product maps of one terrain with their summaries.
#[derive(Debug, Clone, PartialEq)]
pub struct ErodedMaps {
    /// The maps, one value per terrain sample.
    pub set: ErosionMapSet,
    /// One entry per map, in [`TerrainErosionMap::ALL`] order.
    pub summaries: Vec<MapSummary>,
}

impl ErodedMaps {
    /// Summarizes `set`, calling `step` with the part done before each map.
    fn new(
        set: ErosionMapSet,
        step: &mut dyn FnMut(f64) -> ControlFlow<()>,
    ) -> Result<Self, TerrainErosionError> {
        let count = TerrainErosionMap::ALL.len();
        let mut summaries = Vec::with_capacity(count);
        for (i, map) in TerrainErosionMap::ALL.into_iter().enumerate() {
            if step(i as f64 / count as f64).is_break() {
                return Err(TerrainErosionError::Canceled);
            }
            let mask = set.mask(map)?;
            let (preview_size, preview) = preview_of(&mask);
            summaries.push(MapSummary {
                map,
                stats: set.stats(map),
                scale: mask.scale,
                preview_size,
                preview,
            });
        }
        Ok(Self { set, summaries })
    }

    /// The summary of `map`.
    #[must_use]
    pub fn summary(&self, map: TerrainErosionMap) -> Option<&MapSummary> {
        self.summaries.iter().find(|s| s.map == map)
    }
}

/// Cuts a mask down to [`PREVIEW_MAX`] on its longer side, keeping the strongest sample of each
/// block.
fn preview_of(mask: &QuantizedMask) -> ([usize; 2], Vec<u8>) {
    let [w, h] = mask.size.map(|v| v as usize);
    let step = w.max(h).div_ceil(PREVIEW_MAX).max(1);
    let (pw, ph) = (w.div_ceil(step), h.div_ceil(step));
    let mut out = vec![0u8; pw * ph];
    for (z, row) in mask.samples.chunks_exact(w.max(1)).enumerate() {
        for (x, sample) in row.iter().enumerate() {
            let cell = &mut out[z / step * pw + x / step];
            *cell = (*cell).max((sample >> 8) as u8);
        }
    }
    ([pw, ph], out)
}

/// The running erosion job.
#[derive(Resource)]
pub struct TerrainErosionJob {
    /// The job id (`terrain_erosion:<n>`).
    pub id: String,
    entity: Entity,
    window: ErosionWindow,
    /// The request as it runs: terrain, region and every setting.
    run: Value,
    job: WorkerJob<Outcome>,
}

/// How the last erosion job ended (what `editor.terrain_erosion_status` answers for it).
#[derive(Resource, Debug, Clone, PartialEq)]
pub struct TerrainErosionLast {
    /// The job id.
    pub id: String,
    /// `done`, `cancelled` or `failed`.
    pub state: &'static str,
    /// `{ job, state, result?, error? }`.
    pub report: Value,
}

/// The by-product maps of the eroded terrains, by terrain entity. Session state: save the maps a
/// level needs with `editor.terrain_erosion_save`.
#[derive(Resource, Debug, Default)]
pub struct TerrainErosionMaps {
    sets: BTreeMap<u64, Arc<ErodedMaps>>,
    /// Counts every change, so the preview knows when to redraw.
    revision: u64,
}

impl TerrainErosionMaps {
    /// The maps of `entity`, when it was eroded this session.
    #[must_use]
    pub fn get(&self, entity: Entity) -> Option<&Arc<ErodedMaps>> {
        self.sets.get(&entity.to_bits())
    }

    fn set(&mut self, entity: Entity, maps: Option<Arc<ErodedMaps>>) {
        match maps {
            Some(maps) => self.sets.insert(entity.to_bits(), maps),
            None => self.sets.remove(&entity.to_bits()),
        };
        self.revision += 1;
    }
}

/// Tests: the next job's worker waits for this channel before it starts, so a test cancels it at a
/// known point without sleeping.
#[derive(Resource)]
pub struct TerrainErosionStartGate(pub Mutex<Option<Receiver<()>>>);

/// The half of the undo step that swaps the maps with the heights.
struct ErosionMapsCommand {
    entity: Entity,
    before: Option<Arc<ErodedMaps>>,
    after: Arc<ErodedMaps>,
}

impl ErosionMapsCommand {
    fn put(&self, world: &mut World, maps: Option<Arc<ErodedMaps>>) {
        // A terrain deleted and restored by undo has a new id; follow it.
        if let Some(entity) = crate::command::resolve_entity(world, self.entity.to_bits()) {
            world
                .get_resource_or_insert_with(TerrainErosionMaps::default)
                .set(entity, maps);
        }
    }
}

impl EditorCommand for ErosionMapsCommand {
    fn apply(&mut self, world: &mut World) {
        self.put(world, Some(Arc::clone(&self.after)));
    }

    fn revert(&mut self, world: &mut World) {
        self.put(world, self.before.clone());
    }

    fn merge(&mut self, _next: &dyn EditorCommand) -> bool {
        false
    }

    fn changes_level_state(&self) -> bool {
        false
    }

    fn description(&self) -> String {
        "Terrain erosion maps".into()
    }
}

/// A checked request.
struct Request {
    entity: Entity,
    params: TerrainErosionParams,
    preset: ErosionPreset,
    window: ErosionWindow,
    feather: u32,
    use_mask: bool,
    by_layer: bool,
}

fn bad(message: impl Into<String>) -> RpcError {
    RpcError::invalid_params(message.into())
}

fn number(key: &str, value: &Value) -> Result<f32, RpcError> {
    value
        .as_f64()
        .map(|v| v as f32)
        .filter(|v| v.is_finite())
        .ok_or_else(|| bad(format!("settings.{key} must be a finite number")))
}

fn whole(key: &str, value: &Value) -> Result<u32, RpcError> {
    value
        .as_u64()
        .and_then(|v| u32::try_from(v).ok())
        .ok_or_else(|| bad(format!("{key} must be a nonnegative 32-bit integer")))
}

/// Puts the `settings` object over `params`. Answers whether a layer got its own angle.
fn apply_settings(
    params: &mut TerrainErosionParams,
    settings: &Map<String, Value>,
) -> Result<bool, RpcError> {
    let mut by_layer = false;
    let mut scale_m = None;
    for (key, value) in settings {
        match key.as_str() {
            "iterations" => params.iterations = whole("settings.iterations", value)?,
            "dt" => params.dt = number(key, value)?,
            "rain" => params.rain = number(key, value)?,
            "rain_jitter" => params.rain_jitter = number(key, value)?,
            "rain_pattern" => {
                params.rain_pattern = match value.as_str() {
                    Some("uniform") => RainPattern::Uniform,
                    Some("patches") => RainPattern::Patches { scale_m: 64.0 },
                    Some("highland") => RainPattern::Highland,
                    _ => return Err(bad("settings.rain_pattern is uniform, patches or highland")),
                }
            }
            "rain_scale_m" => scale_m = Some(number(key, value)?),
            "evaporate" => params.evaporate = number(key, value)?,
            "capacity" => params.capacity = number(key, value)?,
            "min_tilt" => params.min_tilt = number(key, value)?,
            "channel_depth_m" => params.channel_depth_m = number(key, value)?,
            "erode_rate" => params.erode_rate = number(key, value)?,
            "deposit_rate" => params.deposit_rate = number(key, value)?,
            "talus_deg" => params.talus_deg = number(key, value)?,
            "layer_talus_deg" => {
                let angles = value
                    .as_array()
                    .filter(|a| a.len() <= MAX_LAYERS)
                    .ok_or_else(|| {
                        bad(format!(
                            "settings.layer_talus_deg is an array of at most {MAX_LAYERS} degrees or nulls"
                        ))
                    })?;
                for (slot, angle) in params.material_talus_deg.iter_mut().zip(angles) {
                    *slot = if angle.is_null() {
                        None
                    } else {
                        Some(number(key, angle)?)
                    };
                }
                by_layer = true;
            }
            "settle_every" => params.settle_every = whole("settings.settle_every", value)?,
            "settle_sweeps" => params.settle_sweeps = whole("settings.settle_sweeps", value)?,
            "settle_tolerance_m" => params.settle_tolerance_m = number(key, value)?,
            "water_level" => {
                params.water_level = if value.is_null() {
                    None
                } else {
                    Some(number(key, value)?)
                }
            }
            "wet_reach_m" => params.wet_reach_m = number(key, value)?,
            "wet_rise_m" => params.wet_rise_m = number(key, value)?,
            "seed" => {
                params.seed = value
                    .as_u64()
                    .ok_or_else(|| bad("settings.seed must be a nonnegative integer"))?;
            }
            other => return Err(bad(format!("settings has no `{other}`"))),
        }
    }
    if let Some(scale) = scale_m {
        let RainPattern::Patches { scale_m } = &mut params.rain_pattern else {
            return Err(bad("settings.rain_scale_m needs rain_pattern \"patches\""));
        };
        *scale_m = scale;
    }
    Ok(by_layer)
}

/// Every setting of a run, as `settings` takes them.
fn settings_value(p: &TerrainErosionParams, layers: Option<usize>) -> Value {
    let mut out = json!({
        "iterations": p.iterations,
        "dt": p.dt,
        "rain": p.rain,
        "rain_jitter": p.rain_jitter,
        "rain_pattern": p.rain_pattern.id(),
        "evaporate": p.evaporate,
        "capacity": p.capacity,
        "min_tilt": p.min_tilt,
        "channel_depth_m": p.channel_depth_m,
        "erode_rate": p.erode_rate,
        "deposit_rate": p.deposit_rate,
        "talus_deg": p.talus_deg,
        "settle_every": p.settle_every,
        "settle_sweeps": p.settle_sweeps,
        "settle_tolerance_m": p.settle_tolerance_m,
        "water_level": p.water_level,
        "wet_reach_m": p.wet_reach_m,
        "wet_rise_m": p.wet_rise_m,
        "seed": p.seed,
    });
    if let RainPattern::Patches { scale_m } = p.rain_pattern {
        out["rain_scale_m"] = json!(scale_m);
    }
    if let Some(count) = layers {
        out["layer_talus_deg"] = json!(&p.material_talus_deg[..count.min(MAX_LAYERS)]);
    }
    out
}

fn terrain_of(world: &mut World, params: &Value) -> Result<Entity, RpcError> {
    let entity = match params.get("entity") {
        None | Some(Value::Null) => crate::terrain_tool::target_terrain(world),
        Some(value) => {
            let bits = value.as_u64().ok_or_else(|| bad("entity must be an entity id"))?;
            Entity::try_from_bits(bits).filter(|e| world.get::<Terrain>(*e).is_some())
        }
    };
    entity.ok_or_else(|| {
        coded(
            NOT_FOUND,
            "terrain_erosion_no_terrain",
            "no such terrain in the open level",
        )
    })
}

fn flag(params: &Value, key: &str, default: bool) -> Result<bool, RpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(value) => value
            .as_bool()
            .ok_or_else(|| bad(format!("{key} must be true or false"))),
    }
}

fn request(world: &mut World, params: &Value) -> Result<Request, RpcError> {
    let entity = terrain_of(world, params)?;
    let Some(terrain) = world.get::<Terrain>(entity) else {
        return Err(coded(
            NOT_FOUND,
            "terrain_erosion_no_terrain",
            "the terrain is gone",
        ));
    };
    let preset = match params.get("preset") {
        None | Some(Value::Null) => ErosionPreset::LightWeathering,
        Some(value) => value.as_str().and_then(ErosionPreset::from_id).ok_or_else(|| {
            bad(format!(
                "preset is one of {}",
                ErosionPreset::ALL.map(ErosionPreset::id).join(", ")
            ))
        })?,
    };
    let mut settings = preset.params();
    settings.water_level = terrain.water.as_ref().map(|w| w.level);
    let mut by_layer = flag(params, "layer_angles", false)?;
    if by_layer {
        for (i, slot) in settings.material_talus_deg.iter_mut().enumerate() {
            *slot = terrain
                .layers
                .layer(i)
                .and_then(|layer| TalusMaterial::from_layer_name(&layer.name))
                .map(TalusMaterial::angle_deg);
        }
    }
    match params.get("settings") {
        None | Some(Value::Null) => {}
        Some(Value::Object(object)) => by_layer |= apply_settings(&mut settings, object)?,
        Some(_) => return Err(bad("settings must be an object")),
    }
    let size = [terrain.map.width(), terrain.map.height()];
    let use_mask = flag(params, "use_mask", true)?
        && world
            .get::<TerrainRegionMask>(entity)
            .is_some_and(|m| m.0.is_active() && [m.0.width(), m.0.height()] == size);
    let rect = match params.get("rect") {
        None | Some(Value::Null) => None,
        Some(value) => {
            let values = value
                .as_array()
                .filter(|a| a.len() == 4)
                .ok_or_else(|| bad("rect is [column, row, width, height]"))?;
            let mut rect = [0; 4];
            for (slot, v) in rect.iter_mut().zip(values) {
                *slot = whole("rect", v)?;
            }
            Some(rect)
        }
    };
    let samples = |key: &str, default: u32| match params.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(value) => whole(key, value)
            .ok()
            .filter(|v| *v <= MAX_PADDING)
            .ok_or_else(|| bad(format!("{key} must be 0 to {MAX_PADDING} samples"))),
    };
    let padding = samples("padding", DEFAULT_PADDING)?;
    // Without a rectangle an active mask bounds the run, so a small mask costs a small run.
    let masked = use_mask
        .then(|| world.get::<TerrainRegionMask>(entity).and_then(|m| m.0.bounds()))
        .flatten()
        .map(|b| {
            [
                b.col_start,
                b.row_start,
                b.col_end - b.col_start,
                b.row_end - b.row_start,
            ]
        });
    let region = rect.or(masked).unwrap_or([0, 0, size[0], size[1]]);
    let window = ErosionWindow::new(size, region, padding).map_err(|e| bad(e.to_string()))?;
    let feather = samples(
        "feather",
        if rect.is_some() {
            16.min(region[2].min(region[3]) / 4)
        } else {
            0
        },
    )?;
    settings
        .validate(cell_size(terrain))
        .map_err(|e| bad(e.to_string()))?;
    Ok(Request {
        entity,
        params: settings,
        preset,
        window,
        feather,
        use_mask,
        by_layer,
    })
}

/// Meters between samples along X. [`start`] refuses a terrain whose Z spacing differs, as the grid
/// solver has square cells.
fn cell_size(terrain: &Terrain) -> f32 {
    regia_terrain::brush::map_scale(&terrain.map).x
}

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

fn window_heights(terrain: &Terrain, [col, row, w, h]: [u32; 4]) -> Vec<f32> {
    let stride = terrain.map.width() as usize;
    let heights = terrain.map.heights();
    let mut out = Vec::with_capacity(w as usize * h as usize);
    for z in row..row + h {
        let start = z as usize * stride + col as usize;
        out.extend_from_slice(&heights[start..start + w as usize]);
    }
    out
}

/// Starts an erosion run as job `terrain_erosion:<n>` and answers its id.
///
/// # Errors
///
/// `terrain_erosion_busy` (a job runs: wait for it or cancel it), `terrain_erosion_no_terrain`,
/// `terrain_erosion_refused` (a brush stroke is under way, or the active edit layer is locked or
/// hidden), `terrain_erosion_failed` (the worker cannot start) and `invalid_params`.
pub fn start(world: &mut World, params: &Value) -> Result<String, RpcError> {
    if let Some(running) = world.get_resource::<TerrainErosionJob>() {
        return Err(coded(
            INVALID_PARAMS,
            "terrain_erosion_busy",
            format!("{} is running; wait for it or cancel it first", running.id),
        ));
    }
    let request = request(world, params)?;
    let entity = request.entity;
    refuse_if_blocked(world, entity)?;
    let Some(terrain) = world.get::<Terrain>(entity) else {
        return Err(coded(
            NOT_FOUND,
            "terrain_erosion_no_terrain",
            "the terrain is gone",
        ));
    };
    let (dx, dz) = (terrain.map.sample_spacing(), terrain.map.sample_spacing_z());
    if (dx - dz).abs() > 0.01 * dx {
        return Err(coded(
            INVALID_PARAMS,
            "terrain_erosion_refused",
            format!("erosion needs square cells; this terrain's are {dx} x {dz} m"),
        ));
    }
    let size = [terrain.map.width(), terrain.map.height()];
    let [col, row, w, h] = request.window.rect;
    let cell_m = cell_size(terrain);
    let heights = window_heights(terrain, request.window.window);
    let (low, high) = terrain.map.min_max_height();
    let layers = request.by_layer.then(|| LayerInput {
        layers: terrain.layers.clone(),
        paint: world.get::<TerrainPaint>(entity).cloned(),
        range: [low, high],
    });
    let layer_count = layers.as_ref().map(|l| l.layers.count());
    let mask = request
        .use_mask
        .then(|| world.get::<TerrainRegionMask>(entity))
        .flatten()
        .map(|mask| {
            let mut out = Vec::with_capacity(w as usize * h as usize);
            for z in row..row + h {
                out.extend((col..col + w).map(|x| f32::from(mask.0.get(x, z)) / 255.0));
            }
            out
        });
    let previous = world
        .get_resource::<TerrainErosionMaps>()
        .and_then(|maps| maps.get(entity))
        .filter(|maps| maps.set.size() == size)
        .cloned();
    let run = json!({
        "entity": entity.to_bits(),
        "preset": request.preset.id(),
        "rect": request.window.rect,
        "window": request.window.window,
        "feather": request.feather,
        "masked": mask.is_some(),
        "settings": settings_value(&request.params, layer_count),
    });
    let gate = world
        .remove_resource::<TerrainErosionStartGate>()
        .and_then(|g| g.0.into_inner().ok().flatten());
    let (window, feather, settings) = (request.window, request.feather, request.params);
    let job = WorkerJob::spawn(
        world,
        JOB_KIND,
        TASK,
        format!("eroding {w} x {h} terrain samples"),
        "regia-terrain-erosion",
        move |cx: WorkerContext| {
            if let Some(gate) = gate {
                cx.progress(Some(0.0), "waiting");
                let _ = gate.recv();
            }
            let work = Work {
                size,
                window,
                cell_m,
                heights,
                layers,
                mask,
                feather,
                settings,
                previous,
            };
            match work.run(&cx) {
                Ok(done) => Outcome::Done(Box::new(done)),
                Err(TerrainErosionError::Canceled) => Outcome::Canceled,
                Err(e) => Outcome::Failed(e.to_string()),
            }
        },
    )
    .map_err(|e| coded(INVALID_PARAMS, "terrain_erosion_failed", e))?;
    let id = job.id.clone();
    world.insert_resource(TerrainErosionJob {
        id: id.clone(),
        entity,
        window,
        run,
        job,
    });
    emit(world, &id, "running");
    Ok(id)
}

fn refuse_if_blocked(world: &World, entity: Entity) -> Result<(), RpcError> {
    let refused = |message: String| coded(INVALID_PARAMS, "terrain_erosion_refused", message);
    if world
        .get_resource::<crate::terrain_tool::TerrainTool>()
        .is_some_and(crate::terrain_tool::TerrainTool::stroking)
    {
        return Err(refused("finish the brush stroke first".into()));
    }
    crate::terrain_layers::check_stroke_target(world, entity).map_err(|e| refused(e.to_string()))
}

/// The terrain's layers and painted weights, for finding the material under each sample.
struct LayerInput {
    layers: TerrainLayers,
    paint: Option<TerrainPaint>,
    /// Lowest and highest ground of the terrain, meters.
    range: [f32; 2],
}

impl LayerInput {
    /// The strongest layer at each sample of the window, the lower index on a tie.
    fn strongest(&self, heights: &[f32], [col, row, w, h]: [u32; 4], cell_m: f32) -> Vec<u8> {
        let (wu, hu) = (w as usize, h as usize);
        let count = self.layers.count().min(MAX_LAYERS);
        let paint = self.paint.as_ref().filter(|p| !p.0.is_blank());
        let mut out = Vec::with_capacity(heights.len());
        for z in 0..hu {
            for x in 0..wu {
                let at = |x: usize, z: usize| heights[z * wu + x];
                let (x0, x1) = (x.saturating_sub(1), (x + 1).min(wu - 1));
                let (z0, z1) = (z.saturating_sub(1), (z + 1).min(hu - 1));
                let gx = (at(x1, z) - at(x0, z)) / (cell_m * (x1 - x0).max(1) as f32);
                let gz = (at(x, z1) - at(x, z0)) / (cell_m * (z1 - z0).max(1) as f32);
                let slope = regia_core::math::det_atan((gx * gx + gz * gz).sqrt());
                let mut weights = [0.0f32; MAX_LAYERS];
                let mut total = 0.0;
                for (i, weight) in weights.iter_mut().enumerate().take(count) {
                    if let Some(layer) = self.layers.layer(i) {
                        *weight = layer.weight_in(slope, at(x, z), Some(self.range));
                        total += *weight;
                    }
                }
                if let Some(paint) = paint {
                    let painted = paint.0.sample(col + x as u32, row + z as u32);
                    let sum: f32 = painted.iter().sum();
                    if sum > 0.0 {
                        let cover = sum.min(1.0);
                        let ground = if total > 0.0 { (1.0 - cover) / total } else { 0.0 };
                        for (weight, p) in weights.iter_mut().zip(painted) {
                            *weight = *weight * ground + cover * p / sum;
                        }
                    }
                }
                let mut best = 0;
                for i in 1..count {
                    if weights[i] > weights[best] {
                        best = i;
                    }
                }
                out.push(best as u8);
            }
        }
        out
    }
}

/// Everything the worker needs, copied out of the world.
struct Work {
    size: [u32; 2],
    window: ErosionWindow,
    cell_m: f32,
    heights: Vec<f32>,
    layers: Option<LayerInput>,
    mask: Option<Vec<f32>>,
    feather: u32,
    settings: TerrainErosionParams,
    /// The terrain's maps so far: a region run replaces only its own samples.
    previous: Option<Arc<ErodedMaps>>,
}

impl Work {
    fn run(self, cx: &WorkerContext) -> Result<Finished, TerrainErosionError> {
        let _span = tracing::info_span!(target: "regia_editor", "terrain_erosion.job").entered();
        let material = self
            .layers
            .as_ref()
            .map(|l| l.strongest(&self.heights, self.window.window, self.cell_m));
        let input = ErosionInput {
            heights: &self.heights,
            cell_m: self.cell_m,
            material: material.as_deref(),
            mask: self.mask.as_deref(),
            feather: self.feather,
        };
        // Water takes most of the time of a run that has any; the rest goes to settling.
        let water = if self.settings.iterations > 0 { 0.7 } else { 0.0 };
        let result = erode_terrain(
            &input,
            &self.window,
            &self.settings,
            EDITOR_EROSION_BUDGET,
            &mut |stage, done| {
                let (fraction, message) = match stage {
                    ErosionStage::Water => (water * done, "running water"),
                    ErosionStage::Settle => (water + (0.95 - water) * done, "settling slopes"),
                    ErosionStage::Maps => (0.95, "writing maps"),
                };
                cx.progress(Some(fraction), message);
                if cx.cancelled() {
                    ControlFlow::Break(())
                } else {
                    ControlFlow::Continue(())
                }
            },
        )?;
        let [col, row, w, h] = self.window.rect;
        let [wcol, wrow, ww, _] = self.window.window;
        let mut samples = Vec::with_capacity(result.stats.changed as usize);
        let mut tiles = BTreeSet::new();
        for z in 0..h {
            for x in 0..w {
                let (tx, tz) = (col + x, row + z);
                let before = self.heights[(tz - wrow) as usize * ww as usize + (tx - wcol) as usize];
                let after = result.heights[z as usize * w as usize + x as usize];
                if before.to_bits() != after.to_bits() {
                    samples.push(StrokeSample {
                        position: IVec2::new(tx as i32, tz as i32),
                        before,
                        after,
                    });
                    tiles.insert((tx / EDIT_CELL_SIZE, tz / EDIT_CELL_SIZE));
                }
            }
        }
        let set = if [w, h] == self.size {
            result.maps
        } else {
            let mut all = self
                .previous
                .map_or_else(|| ErosionMapSet::zeros(self.size), |maps| maps.set.clone());
            all.paste(&result.maps, [col, row])?;
            all
        };
        let maps = ErodedMaps::new(set, &mut |done| {
            cx.progress(Some(0.95 + 0.05 * done), "writing maps");
            if cx.cancelled() {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        })?;
        Ok(Finished {
            before: self.heights,
            record: StrokeRecord {
                brush: Brush::default(),
                samples,
                dirty: DirtyRect {
                    col_start: col,
                    col_end: col + w,
                    row_start: row,
                    row_end: row + h,
                },
                tiles,
            },
            maps,
            stats: result.stats,
            duration_ms: result.report.totals.ms,
        })
    }
}

/// Puts a finished run into the world as one undo step and answers the job's result.
fn publish(
    world: &mut World,
    entity: Entity,
    window: &ErosionWindow,
    run: &Value,
    done: Finished,
) -> Result<Value, (&'static str, String)> {
    let same = world.get::<Terrain>(entity).is_some_and(|terrain| {
        let [col, row, w, h] = window.window;
        let inside = col + w <= terrain.map.width() && row + h <= terrain.map.height();
        inside
            && window_heights(terrain, window.window)
                .iter()
                .zip(&done.before)
                .all(|(now, then)| now.to_bits() == then.to_bits())
    });
    if !same {
        return Err((
            "terrain_erosion_changed",
            "the terrain changed while the job ran; nothing was applied, start it again".into(),
        ));
    }
    refuse_if_blocked(world, entity).map_err(|e| ("terrain_erosion_refused", e.message))?;
    crate::terrain_tool::drain_stroke_log(world);
    let mut group = CommandGroup::new("Erode terrain");
    if !done.record.samples.is_empty() {
        let undo = StrokeUndo::Height(done.record);
        let mut stroke = crate::terrain_tool::TerrainStrokeCommand::new(entity, undo.clone());
        stroke.apply_or_unwind(world);
        let Some(command) = crate::terrain_layers::stroke_command(world, entity, undo) else {
            stroke.revert(world);
            return Err((
                "terrain_erosion_refused",
                "the active edit layer refused the new heights; nothing was applied".into(),
            ));
        };
        group.push(command);
    }
    let maps = Arc::new(done.maps);
    let swap = ErosionMapsCommand {
        entity,
        before: world
            .get_resource::<TerrainErosionMaps>()
            .and_then(|all| all.get(entity))
            .cloned(),
        after: Arc::clone(&maps),
    };
    crate::command::apply_next(world, &mut group.commands, Box::new(swap));
    world
        .get_resource_or_insert_with(UndoStack::new)
        .push(Box::new(group));
    let s = done.stats;
    let mut result = run.clone();
    result["changed"] = json!(s.changed);
    result["water_steps"] = json!(s.water_steps);
    result["settle_sweeps"] = json!(s.settle_sweeps);
    result["settled"] = json!(s.settled);
    result["max_excess_m"] = json!(s.max_excess_m);
    result["height_sum_before"] = json!(s.height_sum_before);
    result["height_sum_after"] = json!(s.height_sum_after);
    result["dissolved"] = json!(s.dissolved);
    result["deposited"] = json!(s.deposited);
    result["duration_ms"] = json!(done.duration_ms);
    result["maps"] = json!(TerrainErosionMap::ALL.map(TerrainErosionMap::id));
    result["undoable"] = json!(true);
    Ok(result)
}

/// Polls the running job (every frame, [`crate::editor_jobs::tick`]) and ends it when its worker
/// returned. Never waits.
pub fn tick_job(world: &mut World) {
    let Some(mut running) = world.remove_resource::<TerrainErosionJob>() else {
        return;
    };
    let Some(outcome) = running.job.take() else {
        let context = running.job.context();
        let (message, fraction) = (context.message(), context.fraction());
        running.job.sync_row(world, &message, fraction);
        world.insert_resource(running);
        return;
    };
    let id = running.id.clone();
    // A cancel that arrives after the last check still keeps the heights as they were.
    let canceled = running.job.context().cancelled();
    let ended = match outcome {
        Ok(Outcome::Done(done)) if !canceled => {
            publish(world, running.entity, &running.window, &running.run, *done).map(Some)
        }
        Ok(Outcome::Done(_) | Outcome::Canceled) => Ok(None),
        Ok(Outcome::Failed(message)) | Err(message) => Err(("terrain_erosion_failed", message)),
    };
    let (state, report) = match ended {
        Ok(Some(result)) => {
            running.job.end(world, Ok((result.clone(), false)));
            ("done", json!({ "job": id, "state": "done", "result": result }))
        }
        Ok(None) => {
            running
                .job
                .end(world, Ok((json!({ "state": "cancelled", "changed": 0 }), true)));
            (
                "cancelled",
                json!({ "job": id, "state": "cancelled", "changed": 0 }),
            )
        }
        Err((code, message)) => {
            running.job.end(world, Err((code, message.clone())));
            (
                "failed",
                json!({ "job": id, "state": "failed", "error": { "code": code, "message": message } }),
            )
        }
    };
    world.insert_resource(TerrainErosionLast {
        id: id.clone(),
        state,
        report,
    });
    emit(world, &id, state);
}

/// Waits for a running worker and ends its job: for blocking callers and tests.
pub fn finish_now(world: &mut World) {
    wait_worker(world);
    tick_job(world);
}

/// Waits for the running worker to return without ending its job: the next [`tick_job`] (the next
/// frame) does, so the frame the end event appears in is deterministic.
pub fn wait_worker(world: &mut World) {
    if let Some(mut running) = world.get_resource_mut::<TerrainErosionJob>() {
        running.job.wait();
    }
}

/// The job's state: the running one when `id` is `None` or matches (with progress), else the last
/// ended one (with its result or error).
///
/// # Errors
///
/// `terrain_erosion_not_found` for an id the editor has no record of.
pub fn status(world: &World, id: Option<&str>) -> Result<Value, RpcError> {
    if let Some(running) = world.get_resource::<TerrainErosionJob>()
        && id.is_none_or(|id| id == running.id)
    {
        let context = running.job.context();
        return Ok(json!({
            "job": running.id, "state": "running",
            "progress": { "fraction": context.fraction(), "message": context.message() },
            "run": running.run,
        }));
    }
    if let Some(last) = world.get_resource::<TerrainErosionLast>()
        && id.is_none_or(|id| id == last.id)
    {
        return Ok(last.report.clone());
    }
    Err(coded(
        NOT_FOUND,
        "terrain_erosion_not_found",
        match id {
            Some(id) => format!("no terrain erosion job {id}"),
            None => "no terrain erosion job has run".to_owned(),
        },
    ))
}

fn curve_id(map: TerrainErosionMap) -> &'static str {
    match map.curve() {
        MaskCurve::Linear => "linear",
        MaskCurve::Sqrt => "sqrt",
        MaskCurve::Square => "square",
    }
}

fn maps_of(world: &mut World, params: &Value) -> Result<(Entity, Arc<ErodedMaps>), RpcError> {
    let entity = terrain_of(world, params)?;
    let maps = world
        .get_resource::<TerrainErosionMaps>()
        .and_then(|all| all.get(entity))
        .cloned()
        .ok_or_else(|| {
            coded(
                NOT_FOUND,
                "terrain_erosion_no_maps",
                "this terrain has no erosion maps in this session; run editor.terrain_erode first",
            )
        })?;
    Ok((entity, maps))
}

fn map_list(params: &Value) -> Result<Vec<TerrainErosionMap>, RpcError> {
    let Some(value) = params.get("maps").filter(|v| !v.is_null()) else {
        return Ok(TerrainErosionMap::ALL.to_vec());
    };
    let ids = value
        .as_array()
        .filter(|a| !a.is_empty())
        .ok_or_else(|| bad("maps is a list of map ids"))?;
    let mut out = Vec::new();
    for id in ids {
        let map = id.as_str().and_then(TerrainErosionMap::from_id).ok_or_else(|| {
            bad(format!(
                "maps has {id}; the ids are {}",
                TerrainErosionMap::ALL.map(TerrainErosionMap::id).join(", ")
            ))
        })?;
        if !out.contains(&map) {
            out.push(map);
        }
    }
    Ok(out)
}

/// The terrain's maps with their units and numbers (`editor.terrain_erosion_maps`).
///
/// # Errors
///
/// `terrain_erosion_no_terrain`, `terrain_erosion_no_maps`, `invalid_params` for an unknown map.
pub fn list_maps(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let _span = tracing::info_span!(target: "regia_editor", "terrain_erosion.list").entered();
    let wanted = map_list(params)?;
    let (entity, maps) = maps_of(world, params)?;
    let rows: Vec<Value> = wanted
        .into_iter()
        .filter_map(|map| {
            let s = maps.summary(map)?;
            let (scale, s) = (s.scale, s.stats);
            Some(json!({
                "id": map.id(), "unit": maps.set.unit(map), "curve": curve_id(map), "scale": scale,
                "min": s.min, "max": s.max, "mean": s.mean, "p50": s.p50, "p95": s.p95,
                "coverage": s.coverage,
            }))
        })
        .collect();
    Ok(json!({ "entity": entity.to_bits(), "size": maps.set.size(), "maps": rows }))
}

/// Writes the terrain's maps as 16-bit grayscale PNG masks `<dir>/<map id>.png`
/// (`editor.terrain_erosion_save`).
///
/// # Errors
///
/// `terrain_erosion_no_terrain`, `terrain_erosion_no_maps`, `terrain_erosion_failed` (a file cannot
/// be written), `invalid_params` for an unknown map or a folder outside the project.
pub fn save_maps(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let _span = tracing::info_span!(target: "regia_editor", "terrain_erosion.save").entered();
    let dir = params
        .get("dir")
        .and_then(Value::as_str)
        .map(|dir| dir.trim_end_matches('/'))
        .filter(|dir| !dir.is_empty())
        .ok_or_else(|| bad("dir (a project folder) is required"))?;
    let wanted = map_list(params)?;
    let (entity, maps) = maps_of(world, params)?;
    let root = crate::agent_ext::project_root(world)?;
    let failed = |message: String| coded(INVALID_PARAMS, "terrain_erosion_failed", message);
    let mut files = Vec::new();
    for map in wanted {
        let rel = format!("{dir}/{}.png", map.id());
        let full = regia_agent::req_path::project_path_in(&root, "dir", &rel)?;
        let mask = maps.set.mask(map).map_err(|e| failed(e.to_string()))?;
        let png = mask.encode_png().map_err(|e| failed(e.to_string()))?;
        if let Some(parent) = full.parent() {
            std::fs::create_dir_all(parent).map_err(|e| failed(format!("{rel}: {e}")))?;
        }
        crate::atomic_write::write_atomic(&full, &png).map_err(failed)?;
        files.push(json!({
            "id": map.id(), "path": rel, "size": mask.size, "scale": mask.scale,
            "unit": maps.set.unit(map), "curve": curve_id(map), "bytes": png.len(),
        }));
    }
    Ok(json!({ "entity": entity.to_bits(), "files": files }))
}

/// State of the panel's Erosion section.
#[derive(Resource, Debug, Clone)]
pub struct TerrainErosionPanel {
    preset: ErosionPreset,
    settings: TerrainErosionParams,
    /// Run only inside the Terrain region rectangle.
    use_rect: bool,
    use_mask: bool,
    layer_angles: bool,
    map: TerrainErosionMap,
    dir: String,
    message: String,
    /// The UI frame of the last action. One frame may lay the panel out twice.
    action_frame: Option<u64>,
}

impl Default for TerrainErosionPanel {
    fn default() -> Self {
        Self {
            preset: ErosionPreset::LightWeathering,
            settings: ErosionPreset::LightWeathering.params(),
            use_rect: false,
            use_mask: true,
            layer_angles: false,
            map: TerrainErosionMap::Flow,
            dir: "assets/masks/erosion".into(),
            message: String::new(),
            action_frame: None,
        }
    }
}

impl TerrainErosionPanel {
    /// The `editor.terrain_erode` parameters of the panel's settings.
    fn request(&self, entity: Entity, rect: Option<[u32; 4]>) -> Value {
        let mut settings = settings_value(&self.settings, None);
        if let Some(object) = settings.as_object_mut() {
            // Not a panel setting: the terrain's own water plane applies.
            object.remove("water_level");
        }
        json!({
            "entity": entity.to_bits(),
            "preset": self.preset.id(),
            "settings": settings,
            "layer_angles": self.layer_angles,
            "use_mask": self.use_mask,
            "rect": rect,
        })
    }
}

/// The preview texture, for the map and revision it was made from.
#[derive(Resource)]
struct ErosionPreview {
    key: (u64, u64, TerrainErosionMap),
    texture: egui::TextureHandle,
}

fn preset_label(preset: ErosionPreset) -> String {
    match preset {
        ErosionPreset::LightWeathering => {
            tr!("ed-terrain-erosion-job-light-weathering", "Light weathering")
        }
        ErosionPreset::RiverCarving => tr!("ed-terrain-erosion-job-river-carving", "River carving"),
        ErosionPreset::SandSettle => tr!("ed-terrain-erosion-job-sand-settle", "Sand settle"),
    }
}

fn rain_label(rain: RainPattern) -> String {
    match rain {
        RainPattern::Uniform => tr!("ed-terrain-erosion-job-rain-uniform", "Even rain"),
        RainPattern::Patches { .. } => tr!("ed-terrain-erosion-job-rain-patches", "Patchy rain"),
        RainPattern::Highland => tr!("ed-terrain-erosion-job-rain-highland", "Rain on high ground"),
    }
}

fn map_label(map: TerrainErosionMap) -> String {
    match map {
        TerrainErosionMap::Flow => tr!("ed-terrain-erosion-job-map-flow", "Flow"),
        TerrainErosionMap::Wetness => tr!("ed-terrain-erosion-job-map-wetness", "Wetness"),
        TerrainErosionMap::Deposit => tr!("ed-terrain-erosion-job-map-deposit", "Deposited sediment"),
        TerrainErosionMap::Wear => tr!("ed-terrain-erosion-job-map-wear", "Removed ground"),
        TerrainErosionMap::Talus => tr!("ed-terrain-erosion-job-map-talus", "Talus"),
        TerrainErosionMap::SlopeFailure => {
            tr!("ed-terrain-erosion-job-map-slope-failure", "Slope failure")
        }
        TerrainErosionMap::Loose => tr!("ed-terrain-erosion-job-map-loose", "Loose material"),
    }
}

fn float_row<T: egui::emath::Numeric>(
    ui: &mut egui::Ui,
    label: &str,
    value: &mut T,
    range: std::ops::RangeInclusive<T>,
    speed: f64,
) {
    let response = ui.add(
        egui::DragValue::new(value)
            .range(range)
            .speed(speed)
            .max_decimals(4)
            .prefix(format!("{label} ")),
    );
    crate::a11y_audit::named_drag_value(response, label, value.to_f64());
}

fn settings_ui(ui: &mut egui::Ui, p: &mut TerrainErosionParams) {
    ui.horizontal_wrapped(|ui| {
        float_row(
            ui,
            &tr!("ed-terrain-erosion-job-water-steps", "Water steps"),
            &mut p.iterations,
            0..=regia_terrain::MAX_WATER_STEPS,
            1.0,
        );
        float_row(
            ui,
            &tr!("ed-terrain-erosion-job-rain", "Rain"),
            &mut p.rain,
            0.0..=1.0,
            0.0005,
        );
        float_row(
            ui,
            &tr!("ed-terrain-erosion-job-evaporation", "Evaporation"),
            &mut p.evaporate,
            0.0..=1.0,
            0.001,
        );
        float_row(
            ui,
            &tr!("ed-terrain-erosion-job-capacity", "Sediment capacity"),
            &mut p.capacity,
            0.0..=2.0,
            0.005,
        );
        float_row(
            ui,
            &tr!("ed-terrain-erosion-job-channel-depth", "Channel depth (m)"),
            &mut p.channel_depth_m,
            0.0..=20.0,
            0.01,
        );
        float_row(
            ui,
            &tr!("ed-terrain-erosion-job-dissolve-rate", "Dissolve rate"),
            &mut p.erode_rate,
            0.0..=1.0,
            0.005,
        );
        float_row(
            ui,
            &tr!("ed-terrain-erosion-job-deposit-rate", "Deposit rate"),
            &mut p.deposit_rate,
            0.0..=1.0,
            0.005,
        );
    });
    ui.horizontal_wrapped(|ui| {
        float_row(
            ui,
            &tr!("ed-terrain-erosion-job-talus-angle", "Talus angle"),
            &mut p.talus_deg,
            1.0..=regia_terrain::MAX_TALUS_DEG,
            0.25,
        );
        float_row(
            ui,
            &tr!("ed-terrain-erosion-job-settling-sweeps", "Settling sweeps"),
            &mut p.settle_sweeps,
            0..=regia_terrain::MAX_SETTLE_SWEEPS,
            1.0,
        );
        float_row(
            ui,
            &tr!("ed-terrain-erosion-job-wet-reach", "Wet reach (m)"),
            &mut p.wet_reach_m,
            0.0..=200.0,
            0.1,
        );
        float_row(
            ui,
            &tr!("ed-terrain-erosion-job-wet-rise", "Wet rise (m)"),
            &mut p.wet_rise_m,
            0.0..=20.0,
            0.02,
        );
        float_row(
            ui,
            &tr!("ed-terrain-erosion-job-seed", "Seed"),
            &mut p.seed,
            0..=u64::MAX,
            1.0,
        );
    });
    egui::ComboBox::from_label(tr!("ed-terrain-erosion-job-rain-pattern", "Rain pattern"))
        .selected_text(rain_label(p.rain_pattern))
        .show_ui(ui, |ui| {
            for rain in [
                RainPattern::Uniform,
                RainPattern::Patches { scale_m: 64.0 },
                RainPattern::Highland,
            ] {
                // Picking the pattern in use keeps its scale.
                let used = rain.id() == p.rain_pattern.id();
                let value = if used { p.rain_pattern } else { rain };
                ui.selectable_value(&mut p.rain_pattern, value, rain_label(rain));
            }
        });
    if let RainPattern::Patches { scale_m } = &mut p.rain_pattern {
        float_row(
            ui,
            &tr!("ed-terrain-erosion-job-patch-size", "Patch size (m)"),
            scale_m,
            1.0..=10_000.0,
            1.0,
        );
    }
}

fn result_line(last: &TerrainErosionLast) -> String {
    let number = |key: &str| last.report["result"][key].as_f64().unwrap_or(0.0);
    match last.state {
        "done" => {
            let line = tr!(
                "ed-terrain-erosion-job-done",
                "Changed { $n } samples in { $seconds } s",
                n = number("changed"),
                seconds = format!("{:.1}", number("duration_ms") / 1000.0)
            );
            if last.report["result"]["settled"] == json!(false) {
                let left = tr!(
                    "ed-terrain-erosion-job-not-settled",
                    "Slopes are still up to { $excess } m too steep: raise the settling sweeps or run again.",
                    excess = format!("{:.2}", number("max_excess_m"))
                );
                format!("{line}. {left}")
            } else {
                line
            }
        }
        "cancelled" => tr!(
            "ed-terrain-erosion-job-canceled",
            "Canceled: the terrain is as it was"
        ),
        _ => tr!(
            "ed-terrain-erosion-job-failed",
            "Failed: { $why }",
            why = last.report["error"]["message"].as_str().unwrap_or_default()
        ),
    }
}

fn preview_ui(ui: &mut egui::Ui, world: &mut World, entity: Entity, map: TerrainErosionMap) {
    let Some(all) = world.get_resource::<TerrainErosionMaps>() else {
        return;
    };
    let key = (entity.to_bits(), all.revision, map);
    let Some(maps) = all.get(entity).cloned() else {
        return;
    };
    let Some(summary) = maps.summary(map) else {
        return;
    };
    let [w, h] = summary.preview_size;
    if world
        .get_resource::<ErosionPreview>()
        .is_none_or(|p| p.key != key)
    {
        let image = egui::ColorImage::from_gray([w, h], &summary.preview);
        let texture = ui
            .ctx()
            .load_texture("terrain-erosion-map", image, egui::TextureOptions::LINEAR);
        world.insert_resource(ErosionPreview { key, texture });
    }
    if let Some(preview) = world.get_resource::<ErosionPreview>() {
        let response =
            ui.add(egui::Image::new(&preview.texture).fit_to_exact_size(egui::vec2(w as f32, h as f32)));
        crate::a11y_audit::name(
            response,
            egui::WidgetType::Image,
            &tr!(
                "ed-terrain-erosion-job-map-preview",
                "{ $map } map preview",
                map = map_label(map)
            ),
        );
    }
    ui.label(tr!(
        "ed-terrain-erosion-job-map-numbers",
        "Highest { $max } { $unit }, mean { $mean }, { $coverage } % covered",
        max = format!("{:.3}", summary.stats.max),
        unit = maps.set.unit(map),
        mean = format!("{:.4}", summary.stats.mean),
        coverage = format!("{:.1}", summary.stats.coverage * 100.0)
    ));
}

/// The Terrain panel's Erosion section: preset and settings, Erode and Cancel, the maps' preview
/// and Save masks.
pub fn panel_ui(ui: &mut egui::Ui, world: &mut World, entity: Option<Entity>) {
    use crate::agent_parity::{self as parity, action_button};
    let Some(entity) = entity else {
        return;
    };
    let mut panel = world
        .get_resource_or_insert_with(TerrainErosionPanel::default)
        .clone();
    ui.heading(tr!("ed-terrain-erosion-job-erosion", "Erosion"));
    let before = panel.preset;
    egui::ComboBox::from_label(tr!("ed-terrain-erosion-job-preset", "Preset"))
        .selected_text(preset_label(panel.preset))
        .show_ui(ui, |ui| {
            for preset in ErosionPreset::ALL {
                ui.selectable_value(&mut panel.preset, preset, preset_label(preset));
            }
        });
    if panel.preset != before {
        panel.settings = panel.preset.params();
    }
    settings_ui(ui, &mut panel.settings);
    ui.checkbox(
        &mut panel.use_rect,
        tr!("ed-terrain-erosion-job-only-region", "Only the region rectangle"),
    );
    ui.checkbox(
        &mut panel.use_mask,
        tr!("ed-terrain-erosion-job-use-mask", "Respect the region mask"),
    );
    ui.checkbox(
        &mut panel.layer_angles,
        tr!("ed-terrain-erosion-job-layer-angles", "Talus angle by layer name"),
    );
    let mut op = None;
    let running = world
        .get_resource::<TerrainErosionJob>()
        .map(|job| (job.id.clone(), job.job.context().clone()));
    if let Some((id, context)) = running {
        let mut bar = egui::ProgressBar::new(context.fraction().unwrap_or(0.0)).show_percentage();
        bar = bar.text(context.message());
        ui.add(bar);
        if action_button(ui, &parity::TERRAIN_ERODE_CANCEL).clicked() {
            op = Some(PanelOp::Cancel(id));
        }
    } else {
        if action_button(ui, &parity::TERRAIN_ERODE).clicked() {
            op = Some(PanelOp::Erode);
        }
        if let Some(last) = world.get_resource::<TerrainErosionLast>() {
            ui.label(result_line(last));
        }
    }
    if world
        .get_resource::<TerrainErosionMaps>()
        .is_some_and(|all| all.get(entity).is_some())
    {
        egui::ComboBox::from_label(tr!("ed-terrain-erosion-job-map", "Map"))
            .selected_text(map_label(panel.map))
            .show_ui(ui, |ui| {
                for map in TerrainErosionMap::ALL {
                    ui.selectable_value(&mut panel.map, map, map_label(map));
                }
            });
        preview_ui(ui, world, entity, panel.map);
        let label = ui.label(tr!("ed-terrain-erosion-job-mask-folder", "Mask folder"));
        ui.add(crate::controls::floor_text_line(ui, &mut panel.dir))
            .labelled_by(label.id);
        if action_button(ui, &parity::TERRAIN_EROSION_SAVE).clicked() {
            op = Some(PanelOp::Save);
        }
    }
    let frame = ui.ctx().cumulative_frame_nr();
    if let Some(op) = op.filter(|_| panel.action_frame != Some(frame)) {
        panel.action_frame = Some(frame);
        panel.message = run_panel_op(world, &panel, entity, op);
    }
    if !panel.message.is_empty() {
        ui.label(&panel.message);
    }
    world.insert_resource(panel);
}

enum PanelOp {
    Erode,
    Cancel(String),
    Save,
}

/// Runs a button and answers the line under it (empty when the job's own line says enough).
fn run_panel_op(world: &mut World, panel: &TerrainErosionPanel, entity: Entity, op: PanelOp) -> String {
    let result = match op {
        PanelOp::Erode => {
            let rect = panel
                .use_rect
                .then(|| {
                    world
                        .get_resource::<crate::terrain_region::TerrainRegion>()
                        .map(|r| r.rect)
                })
                .flatten();
            if panel.use_rect && rect.is_none_or(|r| r[2] == 0 || r[3] == 0) {
                return tr!(
                    "ed-terrain-erosion-job-no-rectangle",
                    "Choose a rectangle under Terrain region first"
                );
            }
            start(world, &panel.request(entity, rect)).map(|_| String::new())
        }
        PanelOp::Cancel(id) => {
            crate::editor_jobs::cancel_job(world, &json!({ "id": id })).map(|_| String::new())
        }
        PanelOp::Save => {
            save_maps(world, &json!({ "entity": entity.to_bits(), "dir": panel.dir })).map(|saved| {
                tr!(
                    "ed-terrain-erosion-job-saved",
                    "Saved { $n } masks in { $dir }",
                    n = saved["files"].as_array().map_or(0, Vec::len),
                    dir = panel.dir
                )
            })
        }
    };
    result.unwrap_or_else(|e| e.message)
}

fn agent_start(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let id = start(world, params)?;
    Ok(json!({ "job": id, "state": "running" }))
}

fn agent_status(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    tick_job(world);
    status(world, params.get("job").and_then(Value::as_str))
}

const ENTITY: ParamSchema = ParamSchema {
    name: "entity",
    kind: "integer",
    required: false,
    description: "Terrain entity; default the selected terrain, else the first one.",
};

const MAPS: ParamSchema = ParamSchema {
    name: "maps",
    kind: "array",
    required: false,
    description: "Map ids: flow, wetness, deposit, wear, talus, slope_failure, loose; default all.",
};

/// The agent methods of terrain erosion.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![
        (
            MethodSchema {
                name: "editor.terrain_erode",
                tool: "terrain_erode",
                description: "Erode the open terrain (ADR-16079) as the cancellable job `terrain_erosion:<n>`: \
                    water carving, settling to the talus angle, and seven by-product maps. The new heights and \
                    maps are one undo step. Wait for the agent event `terrain_erosion` \"<job> done\" \
                    (play.wait_until events_contain); cancel with editor.cancel_job { id } (nothing changes). \
                    Errors terrain_erosion_busy, terrain_erosion_no_terrain, terrain_erosion_refused, \
                    terrain_erosion_failed, invalid_params.",
                params: &[
                    ENTITY,
                    ParamSchema {
                        name: "preset",
                        kind: "string",
                        required: false,
                        description: "light_weathering (default), river_carving or sand_settle.",
                    },
                    ParamSchema {
                        name: "settings",
                        kind: "object",
                        required: false,
                        description: "Changes to the preset: iterations, dt, rain, rain_jitter, rain_pattern (uniform | patches | highland), rain_scale_m, evaporate, capacity, min_tilt, channel_depth_m, erode_rate, deposit_rate, talus_deg, layer_talus_deg (degrees or null per layer), settle_every, settle_sweeps, settle_tolerance_m, water_level (world Y or null; default the terrain's water plane), wet_reach_m, wet_rise_m, seed.",
                    },
                    ParamSchema {
                        name: "layer_angles",
                        kind: "boolean",
                        required: false,
                        description: "Take each layer's talus angle from its name (sand, gravel, soil, rock); default false.",
                    },
                    ParamSchema {
                        name: "rect",
                        kind: "array",
                        required: false,
                        description: "[column, row, width, height] in samples; default the active region mask's bounds, else the whole terrain.",
                    },
                    ParamSchema {
                        name: "padding",
                        kind: "integer",
                        required: false,
                        description: "Border simulated around a region but not written, 0 to 1024 samples; default 32.",
                    },
                    ParamSchema {
                        name: "feather",
                        kind: "integer",
                        required: false,
                        description: "Samples over which the change fades in from the region's edge; default up to 16 with rect, else 0.",
                    },
                    ParamSchema {
                        name: "use_mask",
                        kind: "boolean",
                        required: false,
                        description: "Scale the change by the terrain's region mask; default true.",
                    },
                ],
                result: "{ job, state }",
                mutating: true,
                permission: Permission::EditScene,
            },
            agent_start as Handler,
        ),
        (
            MethodSchema {
                name: "editor.terrain_erosion_status",
                tool: "terrain_erosion_status",
                description: "State of a terrain erosion job: running (progress, run), done (result: changed, \
                    settled, max_excess_m, height sums, dissolved, deposited, duration_ms, maps), cancelled or \
                    failed (error). Errors terrain_erosion_not_found.",
                params: &[ParamSchema {
                    name: "job",
                    kind: "string",
                    required: false,
                    description: "The job id (`terrain_erosion:<n>`); default the current or last job.",
                }],
                result: "{ job, state, progress?, run?, result?, changed?, error? }",
                mutating: false,
                permission: Permission::Read,
            },
            agent_status as Handler,
        ),
        (
            MethodSchema {
                name: "editor.terrain_erosion_maps",
                tool: "terrain_erosion_maps",
                description: "The by-product maps of the terrain's erosion runs in this session with their unit, \
                    mask curve and scale, and numbers (min, max, mean, p50, p95, coverage). Errors \
                    terrain_erosion_no_terrain, terrain_erosion_no_maps, invalid_params.",
                params: &[ENTITY, MAPS],
                result: "{ entity, size, maps: [{ id, unit, curve, scale, min, max, mean, p50, p95, coverage }] }",
                mutating: false,
                permission: Permission::Read,
            },
            list_maps as Handler,
        ),
        (
            MethodSchema {
                name: "editor.terrain_erosion_save",
                tool: "terrain_erosion_save",
                description: "Write the terrain's erosion maps as 16-bit grayscale mask images \
                    `<dir>/<map id>.png`, which mask rules read. Errors terrain_erosion_no_terrain, \
                    terrain_erosion_no_maps, terrain_erosion_failed, invalid_params.",
                params: &[
                    ParamSchema {
                        name: "dir",
                        kind: "string",
                        required: true,
                        description: "Project-relative folder; created when missing, files of the same name are replaced.",
                    },
                    ENTITY,
                    MAPS,
                ],
                result: "{ entity, files: [{ id, path, size, scale, unit, curve, bytes }] }",
                mutating: true,
                permission: Permission::Assets,
            },
            save_maps as Handler,
        ),
    ]
}
