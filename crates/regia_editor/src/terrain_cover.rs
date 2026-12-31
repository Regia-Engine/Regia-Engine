// SPDX-License-Identifier: MPL-2.0
//! Terrain cover generation jobs, scalar previews, PNG masks and undoable paint baking.

use crate::command::{EditorCommand, UndoStack};
use crate::editor_jobs::WorkerJob;
use crate::viewport_agent::Handler;
use regia_agent::protocol::{INVALID_PARAMS, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_app::prelude::*;
use regia_terrain::cover::{
    self, CoverInputs, CoverMap, CoverRaster, SandSettings, SnowSettings, TerrainCoverMaps, WetBandSettings,
};
use regia_terrain::{Terrain, TerrainEditLayers, TerrainEdits, TerrainPaint};
use serde_json::{Value, json};

fn error(message: impl Into<String>) -> RpcError {
    RpcError::new(
        INVALID_PARAMS,
        "terrain_cover_invalid",
        message,
        "see book/agents/terrain-cover.md",
    )
}
fn target(world: &mut World, p: &Value) -> Result<Entity, RpcError> {
    if let Some(value) = p.get("entity") {
        let e = value
            .as_u64()
            .and_then(Entity::try_from_bits)
            .ok_or_else(|| error("entity must name a terrain"))?;
        return world
            .get::<Terrain>(e)
            .map(|_| e)
            .ok_or_else(|| error("entity has no terrain"));
    }
    crate::terrain_panel::panel_terrain(world).ok_or_else(|| error("no terrain in the level"))
}
fn signature(map: &regia_terrain::TerrainMap) -> blake3::Hash {
    let mut h = blake3::Hasher::new();
    h.update(&map.width().to_le_bytes());
    h.update(&map.height().to_le_bytes());
    for v in map
        .grid_origin()
        .into_iter()
        .chain(map.world_extent())
        .chain(map.heights().iter().copied())
    {
        h.update(&v.to_bits().to_le_bytes());
    }
    h.finalize()
}

#[derive(Debug)]
enum Generated {
    Snow(CoverMap),
    Sand(CoverMap),
    Wet(CoverRaster),
}
#[derive(Resource, Debug)]
struct CoverJob {
    entity: Entity,
    signature: blake3::Hash,
    shore: Option<(
        Entity,
        std::sync::Arc<regia_terrain::water_body::shore::ShoreField>,
    )>,
    job: WorkerJob<Result<Generated, String>>,
}
#[derive(Resource, Clone, Debug, Default)]
struct LastJob(Value);

/// Session settings and preview controls for the Terrain cover section.
#[derive(Resource, Clone)]
pub struct TerrainCoverPanel {
    /// Snow generation settings.
    pub snow: SnowSettings,
    /// Sand generation settings.
    pub sand: SandSettings,
    /// Shoreline wetness settings.
    pub wet: WetBandSettings,
    /// Map to preview/export/bake.
    pub map: String,
    /// Project-relative PNG export path.
    pub path: String,
    /// Export and preview value at white (meters for a depth map).
    pub white: f32,
    /// Existing paint channel receiving the selected scalar coverage.
    pub layer: usize,
    /// Optional water-body entity for shoreline generation.
    pub water_entity: Option<u64>,
    /// Last action status or error.
    pub message: String,
    preview_texture: Option<egui::TextureHandle>,
    preview_key: Option<(u64, u32, u32, String)>,
}
impl Default for TerrainCoverPanel {
    fn default() -> Self {
        Self {
            snow: SnowSettings::default(),
            sand: SandSettings::default(),
            wet: WetBandSettings::default(),
            map: "snow_coverage".into(),
            path: "assets/maps/cover.png".into(),
            white: 1.0,
            layer: 0,
            water_entity: None,
            message: String::new(),
            preview_texture: None,
            preview_key: None,
        }
    }
}
fn get_raster<'a>(maps: &'a TerrainCoverMaps, name: &str) -> Result<&'a CoverRaster, RpcError> {
    let raster = match name {
        "snow_depth" => maps.snow.as_ref().map(|m| &m.depth),
        "snow_coverage" => maps.snow.as_ref().map(|m| &m.coverage),
        "sand_depth" => maps.sand.as_ref().map(|m| &m.depth),
        "sand_coverage" => maps.sand.as_ref().map(|m| &m.coverage),
        "wetness" => maps.wetness.as_ref(),
        _ => {
            return Err(error(
                "unknown map; use snow_depth, snow_coverage, sand_depth, sand_coverage or wetness",
            ));
        }
    };
    raster.ok_or_else(|| error(format!("generate {name} first")))
}
fn selected<'a>(world: &'a World, e: Entity, name: &str) -> Result<&'a CoverRaster, RpcError> {
    let maps = world
        .get::<TerrainCoverMaps>(e)
        .ok_or_else(|| error("generate cover maps first"))?;
    let r = get_raster(maps, name)?;
    r.validate().map_err(|err| error(err.to_string()))?;
    if !name.ends_with("depth") && r.values.iter().any(|value| *value > 1.0) {
        return Err(error("coverage and wetness must be in 0..1"));
    }
    let terrain = world.get::<Terrain>(e).ok_or_else(|| error("terrain is gone"))?;
    if (r.width, r.height) != (terrain.map.width(), terrain.map.height()) {
        return Err(error("terrain dimensions changed; regenerate cover maps"));
    }
    Ok(r)
}
fn report(r: &CoverRaster) -> Value {
    let min = r.values.iter().copied().fold(f32::INFINITY, f32::min);
    let max = r.values.iter().copied().fold(0.0, f32::max);
    let mut hash = blake3::Hasher::new();
    for v in &r.values {
        hash.update(&v.to_bits().to_le_bytes());
    }
    json!({"width":r.width,"height":r.height,"min":min,"max":max,"hash":hash.finalize().to_hex().to_string()})
}
fn panel_state(world: &World) -> Value {
    let panel = world
        .get_resource::<TerrainCoverPanel>()
        .cloned()
        .unwrap_or_default();
    json!({"snow":panel.snow,"sand":panel.sand,"wetness":panel.wet,"map":panel.map,"path":panel.path,"white":panel.white,"layer":panel.layer,"water_entity":panel.water_entity})
}

fn emit(world: &mut World, id: &str, state: &str) {
    let frame = world.get_resource::<Time>().map_or(0, |time| time.frame_count());
    if let Some(mut log) = world.get_resource_mut::<regia_agent::AgentEventLog>() {
        log.push_host(
            frame,
            "terrain_cover",
            json!({"event":format!("{id} {state}"),"job":id,"state":state}),
        );
    }
}

fn state(world: &World, e: Entity) -> Value {
    let maps = world.get::<TerrainCoverMaps>(e);
    let mut out = serde_json::Map::new();
    if let Some(maps) = maps {
        for name in [
            "snow_depth",
            "snow_coverage",
            "sand_depth",
            "sand_coverage",
            "wetness",
        ] {
            if let Ok(r) = get_raster(maps, name) {
                out.insert(name.into(), report(r));
            }
        }
    }
    json!({"entity":e.to_bits(),"maps":out,"panel":panel_state(world),"job":world.get_resource::<LastJob>().map(|j|json!({"job":j.0["job"],"state":j.0["state"]}))})
}
fn settings<T: serde::de::DeserializeOwned>(p: &Value) -> Result<T, RpcError> {
    serde_json::from_value(p.get("settings").cloned().unwrap_or_else(|| json!({})))
        .map_err(|e| error(e.to_string()))
}
fn input(p: &Value, name: &str, len: usize) -> Result<Option<Vec<f32>>, RpcError> {
    let Some(v) = p.get(name) else { return Ok(None) };
    let data = v
        .as_array()
        .filter(|v| v.len() == len)
        .ok_or_else(|| error(format!("{name} must have {len} aligned samples")))?;
    data.iter()
        .map(|v| {
            v.as_f64()
                .map(|v| v as f32)
                .filter(|v| v.is_finite() && *v >= 0.0)
                .ok_or_else(|| error(format!("{name} needs finite nonnegative values")))
        })
        .collect::<Result<Vec<_>, _>>()
        .map(Some)
}
fn start(world: &mut World, e: Entity, p: &Value) -> Result<Value, RpcError> {
    if world.contains_resource::<CoverJob>() {
        return Err(error("a cover job is running; wait or cancel it"));
    }
    let terrain = world.get::<Terrain>(e).ok_or_else(|| error("no terrain"))?;
    if terrain.map.heights().len() > cover::MAX_COVER_SAMPLES {
        return Err(error("terrain exceeds the 4194304-sample cover limit"));
    }
    let map = terrain.map.clone();
    let sig = signature(&map);
    let flow = input(p, "flow", map.heights().len())?;
    let deposition = input(p, "deposition", map.heights().len())?;
    let loose = input(p, "loose_material", map.heights().len())?;
    let kind = match p.get("kind") {
        None => "snow",
        Some(v) => v.as_str().ok_or_else(|| error("kind must be a string"))?,
    }
    .to_owned();
    let snow: SnowSettings = if kind == "snow" {
        settings(p)?
    } else {
        SnowSettings::default()
    };
    let sand: SandSettings = if kind == "sand" {
        settings(p)?
    } else {
        SandSettings::default()
    };
    let wet: WetBandSettings = if kind == "wetness" {
        settings(p)?
    } else {
        WetBandSettings::default()
    };
    if !["snow", "sand", "wetness"].contains(&kind.as_str()) {
        return Err(error("kind must be snow, sand or wetness"));
    }
    let source_shore = if kind == "wetness" {
        let water = match p.get("water_entity") {
            None | Some(Value::Null) => {
                if world
                    .get::<regia_terrain::water_body::shore::WaterShore>(e)
                    .is_some()
                {
                    e
                } else {
                    world.iter_entities().filter(|entity| entity
                        .get::<regia_terrain::water_body::TerrainWater>().is_some_and(|water| water.terrain == e)
                        && entity.contains::<regia_terrain::water_body::shore::WaterShore>())
                        .map(|entity|entity.id()).min_by_key(|entity|entity.to_bits())
                        .ok_or_else(||error("terrain has no baked shoreline body; name water_entity or bake the shore first"))?
                }
            }
            Some(value) => value
                .as_u64()
                .and_then(Entity::try_from_bits)
                .ok_or_else(|| error("water_entity must name a water body"))?,
        };
        Some((
            water,
            world
                .get::<regia_terrain::water_body::shore::WaterShore>(water)
                .ok_or_else(|| error("water_entity has no baked WaterShore; bake the body's shore first"))?
                .field
                .clone(),
        ))
    } else {
        None
    };
    let shore = source_shore.as_ref().map(|(_, field)| field.clone());
    let job = WorkerJob::spawn(
        world,
        "terrain_cover",
        "terrain_cover",
        format!("Generating {kind} cover"),
        "regia-terrain-cover",
        move |cx| {
            if cx.cancelled() {
                return Err("cancelled".into());
            }
            cx.progress(Some(0.0), "generating");
            let inputs = CoverInputs {
                flow: flow.as_deref(),
                deposition: deposition.as_deref(),
                loose_material: loose.as_deref(),
            };
            let result = match kind.as_str() {
                "snow" => cover::snow(&map, &snow, inputs).map(Generated::Snow),
                "sand" => cover::sand(&map, &sand, inputs).map(Generated::Sand),
                _ => match shore.as_deref() {
                    Some(shore) => cover::wet_band(&map, shore, &wet).map(Generated::Wet),
                    None => return Err("missing shoreline".into()),
                },
            };
            if cx.cancelled() {
                return Err("cancelled".into());
            }
            cx.progress(Some(1.0), "ready");
            result.map_err(|e| e.to_string())
        },
    )
    .map_err(error)?;
    let id = job.id.clone();
    world.insert_resource(CoverJob {
        entity: e,
        signature: sig,
        shore: source_shore,
        job,
    });
    emit(world, &id, "running");
    Ok(json!({"job":id,"state":"running"}))
}

/// Polls the cover worker, publishing only against its unchanged input terrain. Never waits.
pub fn tick_job(world: &mut World) {
    let _span = tracing::trace_span!("terrain_cover_job_poll").entered();
    let Some(mut running) = world.remove_resource::<CoverJob>() else {
        return;
    };
    let Some(result) = running.job.take() else {
        running.job.sync_row(
            world,
            "Generating terrain cover",
            running.job.context().fraction(),
        );
        world.insert_resource(running);
        return;
    };
    let cancelled = running.job.context().cancelled();
    let result = result.flatten().and_then(|generated| {
        if cancelled {
            return Err("cancelled".into());
        }
        if world
            .get::<Terrain>(running.entity)
            .is_none_or(|t| signature(&t.map) != running.signature)
        {
            return Err("terrain changed while generating; regenerate".into());
        }
        if running.shore.as_ref().is_some_and(|(entity, field)| {
            world
                .get::<regia_terrain::water_body::shore::WaterShore>(*entity)
                .is_none_or(|current| !std::sync::Arc::ptr_eq(&current.field, field))
        }) {
            return Err("shoreline changed while generating; regenerate".into());
        }
        let mut maps = world
            .get::<TerrainCoverMaps>(running.entity)
            .cloned()
            .unwrap_or_default();
        match generated {
            Generated::Snow(m) => maps.snow = Some(m),
            Generated::Sand(m) => maps.sand = Some(m),
            Generated::Wet(m) => maps.wetness = Some(m),
        };
        world.entity_mut(running.entity).insert(maps);
        Ok(state(world, running.entity))
    });
    let value = match result {
        Ok(value) => {
            running.job.end(world, Ok((value.clone(), false)));
            json!({"job":running.job.id,"state":"done","result":value})
        }
        Err(reason) if cancelled || reason == "cancelled" => {
            running.job.end(world, Ok((json!({"published":false}), true)));
            json!({"job":running.job.id,"state":"cancelled"})
        }
        Err(reason) => {
            running
                .job
                .end(world, Err(("terrain_cover_invalid", reason.clone())));
            json!({"job":running.job.id,"state":"failed","error":{"code":"terrain_cover_invalid","message":reason}})
        }
    };
    emit(
        world,
        &running.job.id,
        value["state"].as_str().unwrap_or("failed"),
    );
    world.insert_resource(LastJob(value));
}

#[derive(Clone)]
struct PaintSnapshot {
    paint: TerrainPaint,
    stack: Option<TerrainEditLayers>,
}
struct BakeCommand {
    entity: Entity,
    before: PaintSnapshot,
    after: PaintSnapshot,
}
impl BakeCommand {
    fn restore(&self, world: &mut World, s: &PaintSnapshot) {
        let Some(e) = crate::command::resolve_entity(world, self.entity.to_bits()) else {
            return;
        };
        if s.stack.is_some() {
            let previous = world.get::<TerrainEditLayers>(e).cloned();
            let mut next = s.stack.clone();
            if let (Some(prev), Some(next)) = (&previous, &mut next)
                && let Err(err) = next.set_active(prev.active())
            {
                tracing::warn!("cover undo target: {err}");
                return;
            }
            if let Err(err) = regia_terrain::edit_layers::install_stack(world, e, previous.as_ref(), next) {
                tracing::warn!("cover undo: {err}");
                return;
            }
        }
        world.entity_mut(e).insert(s.paint.clone());
        let rect = regia_terrain::DirtyRect {
            col_start: 0,
            row_start: 0,
            col_end: s.paint.0.width(),
            row_end: s.paint.0.height(),
        };
        if !world.entity(e).contains::<TerrainEdits>() {
            world.entity_mut(e).insert(TerrainEdits::default());
        }
        if let Some(mut edits) = world.get_mut::<TerrainEdits>(e) {
            edits.note_paint(rect);
        }
    }
}
impl EditorCommand for BakeCommand {
    fn apply(&mut self, w: &mut World) {
        self.restore(w, &self.after);
    }
    fn revert(&mut self, w: &mut World) {
        self.restore(w, &self.before);
    }
    fn merge(&mut self, _: &dyn EditorCommand) -> bool {
        false
    }
    fn description(&self) -> String {
        "Bake terrain cover to paint".into()
    }
}
fn bake(world: &mut World, e: Entity, name: &str, layer: usize) -> Result<Value, RpcError> {
    let _span = tracing::info_span!("terrain_cover_bake").entered();
    if !["snow_coverage", "sand_coverage", "wetness"].contains(&name) {
        return Err(error("bake needs a coverage or wetness map"));
    }
    let r = selected(world, e, name)?;
    let paint = world
        .get::<TerrainPaint>(e)
        .ok_or_else(|| error("paint channel is missing; use Terrain Paint layers Fill first"))?;
    if layer >= paint.0.layers() as usize || paint.0.width() != r.width || paint.0.height() != r.height {
        return Err(error("paint channel or grid does not match cover"));
    }
    if r.values.len() > regia_terrain::MAX_IMPORT_UNDO_SAMPLES {
        return Err(error("cover bake exceeds undo sample limit"));
    }
    if let Some(stack) = world.get::<TerrainEditLayers>(e) {
        stack
            .check_target(stack.active())
            .map_err(|err| error(err.to_string()))?;
    }
    let before = PaintSnapshot {
        paint: paint.clone(),
        stack: world.get::<TerrainEditLayers>(e).cloned(),
    };
    let mut samples = Vec::new();
    for (i, v) in r.values.iter().enumerate() {
        let x = i as u32 % r.width;
        let z = i as u32 / r.width;
        let old = paint.0.get(layer as u32, x, z);
        let new = (f64::from(*v) * 255.0).round() as u8;
        if old != new {
            samples.push(regia_terrain::brush::StrokeSample {
                position: regia_core::math::IVec2::new(x as i32, z as i32),
                before: old,
                after: new,
            });
        }
    }
    let changed = samples.len();
    if changed == 0 {
        return Ok(json!({"changed":0,"undoable":false}));
    }
    let record = regia_terrain::StrokeUndo::LayerWeight {
        layer,
        record: regia_terrain::brush::StrokeRecord {
            brush: regia_terrain::Brush {
                target: regia_terrain::BrushTarget::LayerWeight { layer },
                ..Default::default()
            },
            samples,
            dirty: regia_terrain::DirtyRect {
                col_start: 0,
                row_start: 0,
                col_end: r.width,
                row_end: r.height,
            },
            tiles: Default::default(),
        },
    };
    let mut command = crate::terrain_tool::TerrainStrokeCommand::new(e, record.clone());
    command.apply_or_unwind(world);
    if let Err(err) = regia_terrain::absorb_world_stroke(world, e, None, record) {
        BakeCommand {
            entity: e,
            before: before.clone(),
            after: before.clone(),
        }
        .restore(world, &before);
        return Err(error(err.to_string()));
    }
    let after = PaintSnapshot {
        paint: world
            .get::<TerrainPaint>(e)
            .ok_or_else(|| error("paint disappeared"))?
            .clone(),
        stack: world.get::<TerrainEditLayers>(e).cloned(),
    };
    world
        .get_resource_or_insert_with::<UndoStack>(UndoStack::new)
        .push(Box::new(BakeCommand {
            entity: e,
            before,
            after,
        }));
    Ok(json!({"changed":changed,"undoable":true}))
}

/// Runs the Terrain cover operation shared by UI and `editor.terrain_cover`.
///
/// # Errors
/// Returns `terrain_cover_invalid` for bad settings, paths, entities, job or map state.
pub fn operate(world: &mut World, p: &Value) -> Result<Value, RpcError> {
    tick_job(world);
    let op = match p.get("op") {
        None => "state",
        Some(v) => v.as_str().ok_or_else(|| error("op must be a string"))?,
    };
    if op == "status" {
        return Ok(world.get_resource::<CoverJob>().map_or_else(
            || {
                world
                    .get_resource::<LastJob>()
                    .map_or_else(|| json!({"state":"idle"}), |v| v.0.clone())
            },
            |v| json!({"job":v.job.id,"state":"running"}),
        ));
    }
    let e = target(world, p)?;
    if world
        .get_resource::<crate::terrain_tool::TerrainTool>()
        .is_some_and(|t| t.stroking())
        && ["generate", "bake", "clear"].contains(&op)
    {
        return Err(error("finish the active terrain stroke first"));
    }
    let name = p.get("map").and_then(Value::as_str).unwrap_or("snow_coverage");
    match op {
        "state" => Ok(state(world, e)),
        "configure" => {
            let mut panel = world
                .get_resource::<TerrainCoverPanel>()
                .cloned()
                .unwrap_or_default();
            if p.get("settings").is_some() {
                match p.get("kind").and_then(Value::as_str).unwrap_or("snow") {
                    "snow" => panel.snow = settings(p)?,
                    "sand" => panel.sand = settings(p)?,
                    "wetness" => panel.wet = settings(p)?,
                    _ => return Err(error("kind must be snow, sand or wetness")),
                }
            }
            if let Some(map) = p.get("map") {
                panel.map = map
                    .as_str()
                    .ok_or_else(|| error("map must be a string"))?
                    .to_owned();
            }
            if let Some(path) = p.get("path") {
                panel.path = path
                    .as_str()
                    .ok_or_else(|| error("path must be a string"))?
                    .to_owned();
            }
            if let Some(white) = p.get("white") {
                panel.white = white
                    .as_f64()
                    .map(|v| v as f32)
                    .filter(|v| v.is_finite() && *v > 0.0)
                    .ok_or_else(|| error("white must be positive"))?;
            }
            if let Some(layer) = p.get("layer") {
                panel.layer = layer
                    .as_u64()
                    .and_then(|v| usize::try_from(v).ok())
                    .filter(|v| *v < regia_terrain::MAX_LAYERS)
                    .ok_or_else(|| error("layer must be 0..7"))?;
            }
            if let Some(water) = p.get("water_entity") {
                panel.water_entity = if water.is_null() {
                    None
                } else {
                    Some(
                        water
                            .as_u64()
                            .ok_or_else(|| error("water_entity must be an integer or null"))?,
                    )
                };
            }
            world.insert_resource(panel);
            Ok(state(world, e))
        }
        "generate" => start(world, e, p),
        "clear" => {
            if world.get_resource::<CoverJob>().is_some_and(|j| j.entity == e) {
                return Err(error("cancel or finish the running cover job first"));
            }
            world.entity_mut(e).remove::<TerrainCoverMaps>();
            Ok(state(world, e))
        }
        "bake" => {
            let layer = p
                .get("layer")
                .and_then(Value::as_u64)
                .and_then(|v| usize::try_from(v).ok())
                .ok_or_else(|| error("layer must name an existing paint channel"))?;
            bake(world, e, name, layer)
        }
        "preview" | "export" => {
            let r = selected(world, e, name)?;
            let white = p.get("white").and_then(Value::as_f64).unwrap_or(1.0) as f32;
            let data = r.mask_u16(white).map_err(|e| error(e.to_string()))?;
            if op == "preview" {
                let stride = r.width.max(r.height).div_ceil(128).max(1);
                let mut preview = Vec::new();
                for z in (0..r.height).step_by(stride as usize) {
                    for x in (0..r.width).step_by(stride as usize) {
                        preview.push(data[(z * r.width + x) as usize]);
                    }
                }
                Ok(
                    json!({"map":name,"white":white,"stats":report(r),"width":r.width.div_ceil(stride),"height":r.height.div_ceil(stride),"values_u16":preview}),
                )
            } else {
                let rel = p
                    .get("path")
                    .and_then(Value::as_str)
                    .ok_or_else(|| error("path is required"))?;
                let root = crate::agent_ext::project_root(world)?;
                let path = regia_agent::req_path::project_path_in(&root, "path", rel)?;
                if path.extension().is_none_or(|e| e != "png") {
                    return Err(error("cover export requires a .png path"));
                }
                let bytes = crate::terrain_panel::encode_png16(&regia_asset::Heightfield {
                    width: r.width,
                    height: r.height,
                    samples: data,
                })
                .map_err(error)?;
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent).map_err(|e| error(e.to_string()))?;
                }
                crate::level_io::write_atomic(&path, &bytes).map_err(error)?;
                Ok(
                    json!({"path":rel,"bytes":bytes.len(),"white":white,"units":if name.ends_with("depth") {"meters"}else{"coverage"}}),
                )
            }
        }
        _ => Err(error(
            "op must be state, configure, generate, status, preview, export, bake or clear",
        )),
    }
}

/// The Terrain cover agent method and its edit-scene permission.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![(
        MethodSchema {
            name: "editor.terrain_cover",
            tool: "terrain_cover",
            description: "Generate snow/sand/wetness as a cancellable background job; inspect, preview, export PNG masks or bake coverage into an existing terrain paint channel. See book/agents/terrain-cover.md.",
            params: &[
                ParamSchema {
                    name: "op",
                    kind: "string",
                    required: false,
                    description: "state (default), configure, generate, status, preview, export, bake or clear.",
                },
                ParamSchema {
                    name: "entity",
                    kind: "integer",
                    required: false,
                    description: "Terrain entity, default selected terrain.",
                },
                ParamSchema {
                    name: "kind",
                    kind: "string",
                    required: false,
                    description: "snow (default), sand or wetness for generate.",
                },
                ParamSchema {
                    name: "settings",
                    kind: "object",
                    required: false,
                    description: "SnowSettings, SandSettings or WetBandSettings; omitted fields use defaults.",
                },
                ParamSchema {
                    name: "water_entity",
                    kind: "integer|null",
                    required: false,
                    description: "Body holding WaterShore for wetness; null or omitted discovers the terrain's baked body.",
                },
                ParamSchema {
                    name: "flow",
                    kind: "array",
                    required: false,
                    description: "Optional aligned R1 flow (0..1).",
                },
                ParamSchema {
                    name: "deposition",
                    kind: "array",
                    required: false,
                    description: "Optional aligned R1 deposited meters.",
                },
                ParamSchema {
                    name: "loose_material",
                    kind: "array",
                    required: false,
                    description: "Optional aligned R1 loose meters.",
                },
                ParamSchema {
                    name: "map",
                    kind: "string",
                    required: false,
                    description: "snow_depth, snow_coverage (default), sand_depth, sand_coverage or wetness.",
                },
                ParamSchema {
                    name: "white",
                    kind: "number",
                    required: false,
                    description: "Positive value at PNG/preview white, default 1; depth in meters.",
                },
                ParamSchema {
                    name: "path",
                    kind: "string",
                    required: false,
                    description: "Project-relative .png export path.",
                },
                ParamSchema {
                    name: "layer",
                    kind: "integer",
                    required: false,
                    description: "Existing paint channel for bake.",
                },
            ],
            result: "{maps,job} | {job,state} | {width,height,values_u16} | {path,bytes,white} | {changed,undoable}",
            mutating: true,
            permission: Permission::EditScene,
        },
        operate,
    )]
}

fn number(ui: &mut egui::Ui, label: &str, value: &mut f32) {
    ui.horizontal(|ui| {
        ui.label(label);
        let response = ui.add(egui::DragValue::new(value).speed(0.05));
        crate::a11y_audit::named_drag_value(response, label, f64::from(*value));
    });
}

/// Terrain tools section for generation settings, map previews, export and paint baking.
pub fn panel(ui: &mut egui::Ui, world: &mut World, entity: Option<Entity>) {
    let _span = tracing::trace_span!("terrain_cover_panel").entered();
    tick_job(world);
    let mut state = world
        .get_resource_or_insert_with(TerrainCoverPanel::default)
        .clone();
    egui::CollapsingHeader::new(tr!("ed-terrain-cover-cover-maps", "Cover maps")).default_open(true).show(ui, |ui| {
        ui.label(tr!("ed-terrain-cover-summary", "Snow and sand depth, coverage, and shoreline wetness"));
        if world.get_resource::<crate::terrain_tool::TerrainTool>().is_some_and(|tool| tool.active) {
            ui.label(tr!("ed-terrain-cover-sculpt-hides-cover", "Turn off the sculpt brush to see cover shading on the terrain."));
        }
        ui.collapsing(tr!("ed-terrain-cover-snow-settings", "Snow settings"), |ui| {
            number(ui, &tr!("ed-terrain-cover-snow-depth", "Snow depth (m)"), &mut state.snow.depth_m);
            number(ui, &tr!("ed-terrain-cover-full-coverage-depth", "Full coverage depth (m)"), &mut state.snow.coverage_depth_m);
            number(ui, &tr!("ed-terrain-cover-snow-line", "Snow line (m)"), &mut state.snow.altitude_min_m);
            number(ui, &tr!("ed-terrain-cover-altitude-fade", "Altitude fade (m)"), &mut state.snow.altitude_fade_m);
            number(ui, &tr!("ed-terrain-cover-slide-limit", "Slide limit (degrees)"), &mut state.snow.slide_limit_deg);
            for (label, value) in [tr!("ed-terrain-cover-sun-x", "Sun X"), tr!("ed-terrain-cover-sun-y", "Sun Y"), tr!("ed-terrain-cover-sun-z", "Sun Z")].iter().zip(&mut state.snow.sun_direction) {
                number(ui, label, value);
            }
            number(ui, &tr!("ed-terrain-cover-sun-melt", "Sun melt"), &mut state.snow.sun_melt);
            for (label, value) in [tr!("ed-terrain-cover-wind-x", "Wind X"), tr!("ed-terrain-cover-wind-z", "Wind Z")].iter().zip(&mut state.snow.wind_direction) {
                number(ui, label, value);
            }
            number(ui, &tr!("ed-terrain-cover-wind-strength", "Wind strength"), &mut state.snow.wind_strength);
            number(ui, &tr!("ed-terrain-cover-curvature-response", "Curvature response"), &mut state.snow.curvature_strength);
        });
        ui.collapsing(tr!("ed-terrain-cover-sand-settings", "Sand settings"), |ui| {
            number(ui, &tr!("ed-terrain-cover-sand-depth", "Sand depth (m)"), &mut state.sand.depth_m);
            number(ui, &tr!("ed-terrain-cover-full-coverage-depth", "Full coverage depth (m)"), &mut state.sand.coverage_depth_m);
            number(ui, &tr!("ed-terrain-cover-repose-angle", "Repose angle (degrees)"), &mut state.sand.repose_angle_deg);
            for (label, value) in [tr!("ed-terrain-cover-wind-x", "Wind X"), tr!("ed-terrain-cover-wind-z", "Wind Z")].iter().zip(&mut state.sand.wind_direction) {
                number(ui, label, value);
            }
            number(ui, &tr!("ed-terrain-cover-wind-strength", "Wind strength"), &mut state.sand.wind_strength);
            number(ui, &tr!("ed-terrain-cover-curvature-response", "Curvature response"), &mut state.sand.curvature_strength);
        });
        ui.collapsing(tr!("ed-terrain-cover-wet-band-settings", "Wet band settings"), |ui| {
            number(ui, &tr!("ed-terrain-cover-capillary-rise", "Capillary rise (m)"), &mut state.wet.capillary_rise_m);
            number(ui, &tr!("ed-terrain-cover-recent-swash", "Recent swash (m)"), &mut state.wet.recent_swash_m);
            number(ui, &tr!("ed-terrain-cover-shore-reach", "Shore reach (m)"), &mut state.wet.shore_reach_m);
            ui.horizontal(|ui| {
                let mut body = state.water_entity.unwrap_or(0);
                ui.label(tr!("ed-terrain-cover-water-body-id-auto", "Water body id (0 = automatic)"));
                let response = ui.add(egui::DragValue::new(&mut body));
                let changed = response.changed();
                crate::a11y_audit::named_drag_value(response, &tr!("ed-terrain-cover-water-body-id", "Water body id"), body as f64);
                if changed { state.water_entity = (body != 0).then_some(body); }
            });
        });
        let mut request = None;
        ui.horizontal(|ui| {
            for (kind, label) in [("snow", tr!("ed-terrain-cover-generate-snow", "Generate snow")), ("sand", tr!("ed-terrain-cover-generate-sand", "Generate sand")), ("wetness", tr!("ed-terrain-cover-generate-wetness", "Generate wetness"))] {
                if ui.button(label).clicked() {
                    let settings = match kind {
                        "snow" => json!(state.snow),
                        "sand" => json!(state.sand),
                        _ => json!(state.wet),
                    };
                    let mut params = json!({"op":"generate","kind":kind,"settings":settings});
                    if let Some(water) = state.water_entity { params["water_entity"] = json!(water); }
                    request = Some(params);
                }
            }
        });
        egui::ComboBox::from_label(tr!("ed-terrain-cover-map", "Map")).selected_text(&state.map).show_ui(ui, |ui| {
            for name in ["snow_depth", "snow_coverage", "sand_depth", "sand_coverage", "wetness"] {
                ui.selectable_value(&mut state.map, name.into(), name);
            }
        });
        number(ui, &tr!("ed-terrain-cover-value-at-white", "Value at white"), &mut state.white);
        let response = ui.add(crate::controls::floor_text_line(ui, &mut state.path));
        crate::a11y_audit::name(response, egui::WidgetType::TextEdit, &tr!("ed-terrain-cover-png-path", "Cover PNG path"));
        ui.horizontal(|ui| {
            ui.label(tr!("ed-terrain-cover-paint-channel", "Paint channel"));
            let response = ui.add(egui::DragValue::new(&mut state.layer).range(0..=7));
            crate::a11y_audit::named_drag_value(response, &tr!("ed-terrain-cover-paint-channel", "Paint channel"), state.layer as f64);
        });
        ui.horizontal(|ui| {
            for (op, label) in [("preview", tr!("ed-terrain-cover-preview-map", "Preview map")), ("export", tr!("ed-terrain-cover-export-png", "Export PNG")), ("bake", tr!("ed-terrain-cover-bake-to-paint", "Bake to paint")), ("clear", tr!("ed-terrain-cover-clear-cover", "Clear cover"))] {
                if ui.button(label).clicked() {
                    request = Some(json!({"op":op,"map":state.map,"white":state.white,"path":state.path,"layer":state.layer}));
                }
            }
        });
        if let Some(mut params) = request {
            if let Some(e) = entity { params["entity"] = json!(e.to_bits()); }
            match operate(world, &params) {
                Ok(value) => state.message = value.get("stats").unwrap_or(&value).to_string(),
                Err(err) => state.message = err.message,
            }
        }
        if let Some(e) = entity {
            let key = world.entity(e).get_ref::<TerrainCoverMaps>().map(|maps|
                (e.to_bits(), maps.last_changed().get(), state.white.to_bits(), state.map.clone()));
            if state.preview_key != key {
                state.preview_texture = None;
                if let Ok(r) = selected(world, e, &state.map) {
                    let stride = r.width.max(r.height).div_ceil(128).max(1);
                    let mut bytes = Vec::new();
                    for z in (0..r.height).step_by(stride as usize) {
                        for x in (0..r.width).step_by(stride as usize) {
                            let v = (r.values[(z * r.width + x) as usize] / state.white * 255.0).clamp(0.0, 255.0).round() as u8;
                            bytes.extend_from_slice(&[v, v, v, 255]);
                        }
                    }
                    let size = [r.width.div_ceil(stride) as usize, r.height.div_ceil(stride) as usize];
                    state.preview_texture = Some(ui.ctx().load_texture("terrain-cover-preview",
                        egui::ColorImage::from_rgba_unmultiplied(size, &bytes), egui::TextureOptions::LINEAR));
                }
                state.preview_key = key;
            }
        }
        if let Some(texture) = &state.preview_texture {
            let size = texture.size();
            ui.image((texture.id(), egui::vec2(192.0, 192.0 * size[1] as f32 / size[0] as f32)));
        }
        if let Some(job) = world.get_resource::<CoverJob>() {
            crate::brand_motion::working(ui, ("terrain-cover", &job.job.id), Some(tr!("ed-terrain-cover-generating", "Generating cover…").as_str()));
            if ui.button(tr!("ed-terrain-cover-cancel-generation", "Cancel generation")).clicked() { job.job.cancel(); }
            ui.ctx().request_repaint_after(std::time::Duration::from_millis(100));
        } else if let Some(last) = world.get_resource::<LastJob>() {
            ui.label(tr!("ed-terrain-cover-generation-state", "Generation: { $state }", state = last.0["state"]));
            if let Some(err) = last.0.get("error") { ui.label(err.to_string()); }
        }
        ui.label(&state.message);
    });
    world.insert_resource(state);
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture() -> (World, Entity) {
        let mut world = World::new();
        let map = regia_terrain::TerrainMap::from_heights(9, 9, vec![0.0; 81], 8.0, 10.0, 0.0).expect("map");
        let terrain = Terrain::new(
            &map.to_heightfield(),
            8.0,
            10.0,
            0.0,
            Default::default(),
            1,
            Default::default(),
        )
        .expect("terrain");
        let e = world
            .spawn((
                terrain,
                TerrainPaint(regia_terrain::LayerWeightMap::new(9, 9, 2).expect("weights")),
            ))
            .id();
        (world, e)
    }
    fn finish(world: &mut World) {
        world.resource_mut::<CoverJob>().job.wait();
        tick_job(world);
    }
    fn call(world: &mut World, e: Entity, mut p: Value) -> Value {
        p["entity"] = json!(e.to_bits());
        operate(world, &p).expect("operation")
    }
    #[test]
    fn cover_agent_job_preview_bake_and_undo() {
        let (mut w, e) = fixture();
        let result = call(
            &mut w,
            e,
            json!({"op":"generate","kind":"snow","settings":{"depth_m":0.05}}),
        );
        assert!(result["job"].as_str().expect("job").starts_with("terrain_cover:"));
        finish(&mut w);
        assert_eq!(
            operate(&mut w, &json!({"op":"status"})).expect("status")["state"],
            "done"
        );
        let preview = call(&mut w, e, json!({"op":"preview"}));
        assert_eq!(preview["values_u16"].as_array().expect("values").len(), 81);
        let before = w.get::<TerrainPaint>(e).expect("paint").clone();
        let result = call(&mut w, e, json!({"op":"bake","layer":1}));
        assert!(result["changed"].as_u64().expect("changed") > 0);
        let after = w.get::<TerrainPaint>(e).expect("paint").clone();
        assert_ne!(before, after);
        let mut undo = w.remove_resource::<UndoStack>().expect("undo");
        undo.undo(&mut w);
        assert_eq!(w.get::<TerrainPaint>(e), Some(&before));
        undo.redo(&mut w);
        assert_eq!(w.get::<TerrainPaint>(e), Some(&after));
    }
    #[test]
    fn cover_job_refuses_stale_publish_and_cancels_without_a_map() {
        let (mut w, e) = fixture();
        call(&mut w, e, json!({"op":"generate","kind":"sand"}));
        w.resource_mut::<CoverJob>().job.wait();
        w.entity_mut(e).remove::<Terrain>();
        tick_job(&mut w);
        assert_eq!(
            operate(&mut w, &json!({"op":"status"})).expect("status")["state"],
            "failed"
        );
        assert!(w.get::<TerrainCoverMaps>(e).is_none());
        let (mut w, e) = fixture();
        call(&mut w, e, json!({"op":"generate"}));
        w.resource::<CoverJob>().job.cancel();
        finish(&mut w);
        assert_eq!(
            operate(&mut w, &json!({"op":"status"})).expect("status")["state"],
            "cancelled"
        );
        assert!(w.get::<TerrainCoverMaps>(e).is_none());
    }
    #[test]
    fn cover_errors_are_atomic_and_png_preserves_the_mask() {
        let (mut w, e) = fixture();
        let configured = call(&mut w, e, json!({"op":"configure","water_entity":null}));
        assert!(configured["panel"]["water_entity"].is_null());
        assert!(
            operate(
                &mut w,
                &json!({"entity":e.to_bits(),"op":"generate","kind":"sand","settings":{"typo":true}})
            )
            .is_err()
        );
        assert!(!w.contains_resource::<CoverJob>());
        call(&mut w, e, json!({"op":"generate","kind":"sand"}));
        finish(&mut w);
        let before = w.get::<TerrainPaint>(e).expect("paint").clone();
        assert!(
            operate(
                &mut w,
                &json!({"entity":e.to_bits(),"op":"bake","map":"sand_coverage","layer":7})
            )
            .is_err()
        );
        assert_eq!(w.get::<TerrainPaint>(e), Some(&before));
        let root = regia_test_utils::unique_temp_dir("terrain_cover_export");
        std::fs::create_dir_all(&root).expect("root");
        w.insert_resource(crate::agent_ext::EditorProject {
            root: Some(root.clone()),
        });
        call(
            &mut w,
            e,
            json!({"op":"export","map":"sand_depth","path":"assets/cover.png","white":2.0}),
        );
        let bytes = std::fs::read(root.join("assets/cover.png")).expect("png");
        let back = crate::terrain_panel::decode_png16(&bytes).expect("decode");
        assert_eq!(
            back.samples,
            selected(&w, e, "sand_depth")
                .expect("raster")
                .mask_u16(2.0)
                .expect("mask")
        );
        assert!(
            operate(
                &mut w,
                &json!({"entity":e.to_bits(),"op":"export","path":"../escape.png"})
            )
            .is_err()
        );
        std::fs::remove_dir_all(root).expect("cleanup");
    }
    #[test]
    fn cover_bake_restores_edit_layer_weights_and_rejects_locked_targets() {
        let (mut world, e) = fixture();
        let mut stack = TerrainEditLayers::new(&world.get::<Terrain>(e).expect("terrain").map);
        let id = stack
            .create("cover", regia_terrain::EditLayerBlend::Add)
            .expect("layer");
        world.entity_mut(e).insert(stack);
        call(
            &mut world,
            e,
            json!({"op":"generate","kind":"sand","settings":{"depth_m":0.04}}),
        );
        finish(&mut world);
        let before = world.get::<TerrainPaint>(e).expect("paint").clone();
        let stack_before = world.get::<TerrainEditLayers>(e).expect("stack").clone();
        call(
            &mut world,
            e,
            json!({"op":"bake","map":"sand_coverage","layer":1}),
        );
        let after = world.get::<TerrainPaint>(e).expect("paint").clone();
        let stack_after = world.get::<TerrainEditLayers>(e).expect("stack").clone();
        assert_ne!(before, after);
        assert_ne!(stack_before, stack_after);
        let mut undo = world.remove_resource::<UndoStack>().expect("undo");
        undo.undo(&mut world);
        assert_eq!(world.get::<TerrainPaint>(e), Some(&before));
        // Serialization compares persisted contributions while ignoring publication bookkeeping.
        assert_eq!(
            world
                .get::<TerrainEditLayers>(e)
                .expect("stack")
                .to_bytes()
                .expect("bytes"),
            stack_before.to_bytes().expect("bytes")
        );
        undo.redo(&mut world);
        assert_eq!(world.get::<TerrainPaint>(e), Some(&after));
        world.insert_resource(undo);
        world
            .get_mut::<TerrainEditLayers>(e)
            .expect("stack")
            .set(
                id,
                &regia_terrain::EditLayerPatch {
                    locked: Some(true),
                    ..Default::default()
                },
            )
            .expect("lock");
        let refused = operate(
            &mut world,
            &json!({"op":"bake","entity":e.to_bits(),"map":"sand_coverage","layer":1}),
        );
        assert!(refused.is_err());
        assert_eq!(world.get::<TerrainPaint>(e), Some(&after));
    }

    #[test]
    fn cover_panel_has_named_controls_and_keyboard_generation() {
        use crate::canvas_keys::test_input::{frame, key, tab_to};
        let (mut world, e) = fixture();
        let context = egui::Context::default();
        let mut draw = |ui: &mut egui::Ui| {
            egui::CentralPanel::default().show(ui, |ui| panel(ui, &mut world, Some(e)));
        };
        let tree = frame(&context, [1000.0, 1200.0], vec![], &mut draw);
        assert!(
            crate::a11y_audit::unnamed_widgets(&tree).is_empty(),
            "{:?}",
            crate::a11y_audit::widget_names(&tree)
        );
        tab_to(&context, [1000.0, 1200.0], "Generate sand", false, 40, &mut draw);
        frame(
            &context,
            [1000.0, 1200.0],
            vec![key(egui::Key::Enter, egui::Modifiers::NONE)],
            &mut draw,
        );
        assert!(world.contains_resource::<CoverJob>() || world.get::<TerrainCoverMaps>(e).is_some());
        if world.contains_resource::<CoverJob>() {
            finish(&mut world);
        }
        assert!(world.get::<TerrainCoverMaps>(e).expect("cover").sand.is_some());
    }

    #[test]
    fn cover_dispatch_job_wait_expect_and_read_only_permission() {
        let root = regia_test_utils::unique_temp_dir("terrain_cover_dispatch");
        std::fs::create_dir_all(&root).expect("project");
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        app.add_plugins(regia_scene::ScenePlugin);
        app.insert_resource(regia_agent::AgentSettings {
            project_dir: Some(root.clone()),
        });
        app.add_plugins(regia_agent::AgentPlugin);
        crate::agent_ext::install(app.world_mut());
        app.world_mut().init_resource::<crate::selection::Selection>();
        app.finish_plugins();
        app.update();
        let (fixture, e) = fixture();
        let terrain = fixture.get::<Terrain>(e).expect("fixture").clone();
        let paint = fixture.get::<TerrainPaint>(e).expect("paint").clone();
        let e = app.world_mut().spawn((terrain, paint)).id();
        let (inbox, rx) = crossbeam_channel::unbounded();
        app.world_mut().insert_resource(regia_agent::AgentInbox(rx));
        let mut permissions = regia_agent::AgentPermissions::default();
        permissions.config.rate_limit_per_second = 10000;
        permissions.config.heavy_rate_limit_per_second = 10000;
        app.world_mut().insert_resource(permissions);
        let dispatch = |app: &mut App, method: &str, params: Value| {
            let (reply, rx) = crossbeam_channel::bounded(1);
            inbox
                .send(regia_agent::server::Inbound {
                    request: regia_agent::protocol::Request {
                        jsonrpc: "2.0".into(),
                        id: Some(json!(1)),
                        method: method.into(),
                        params,
                    },
                    reply,
                })
                .expect("inbox");
            for _ in 0..8 {
                app.update();
                if let Ok(response) = rx.try_recv() {
                    return response;
                }
            }
            panic!("dispatcher did not answer {method} within eight fixed updates");
        };
        let response = dispatch(
            &mut app,
            "editor.terrain_cover",
            json!({"op":"generate","kind":"sand","entity":e.to_bits()}),
        );
        assert!(response.error.is_none(), "{:?}", response.error);
        let job = response.result.expect("job")["job"]
            .as_str()
            .expect("id")
            .to_owned();
        app.world_mut().resource_mut::<CoverJob>().job.wait();
        tick_job(app.world_mut());
        let condition = json!({"events_contain":{"kind":"terrain_cover","contains":format!("{job} done")}});
        let waited = dispatch(
            &mut app,
            "play.wait_until",
            json!({"condition":condition,"timeout_ms":1000}),
        );
        assert!(waited.error.is_none(), "{:?}", waited.error);
        let checked = dispatch(
            &mut app,
            "play.expect",
            json!({"assertions":[{"name":"cover generated","condition":condition}]}),
        );
        assert_eq!(checked.result.expect("expect")["pass"], true);
        let preview = dispatch(
            &mut app,
            "editor.terrain_cover",
            json!({"op":"preview","map":"sand_coverage","entity":e.to_bits()}),
        );
        assert_eq!(
            preview.result.expect("preview")["values_u16"]
                .as_array()
                .expect("pixels")
                .len(),
            81
        );
        let schema = app
            .world()
            .resource::<regia_agent::extension::AgentExtension>()
            .method_schema("editor.terrain_cover")
            .expect("schema");
        assert_eq!(schema.permission, Permission::EditScene);
        assert!(regia_agent::guide_mentions("editor.terrain_cover"));
        assert_eq!(
            schema
                .params
                .iter()
                .find(|param| param.name == "water_entity")
                .expect("water schema")
                .kind,
            "integer|null"
        );
        app.world_mut()
            .resource_mut::<regia_agent::AgentPermissions>()
            .config
            .read_only = true;
        let refused = dispatch(
            &mut app,
            "editor.terrain_cover",
            json!({"op":"clear","entity":e.to_bits()}),
        );
        assert!(refused.error.is_some());
        assert!(app.world().get::<TerrainCoverMaps>(e).is_some());
        drop(app);
        std::fs::remove_dir_all(root).expect("cleanup");
    }
}
