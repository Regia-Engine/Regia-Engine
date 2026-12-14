// SPDX-License-Identifier: MPL-2.0
//! The Terrain panel's paint layer list (ADR-13278, `book/agents/terrain-editing.md`).
//!
//! One row per painted material channel of the terrain: a thumbnail of the layer's albedo texture
//! (or a swatch of its tint), the layer name, how much of the terrain it covers, badges for a
//! channel that has paint but no layer asset (`layer_missing`) and for a layer whose albedo
//! texture file is missing (`texture_missing`), and the Paint and Fill actions. While the brush
//! paints a layer the list warns when the paint will not show or the stroke will be refused.
//!
//! Fill makes one layer cover the whole terrain (that channel at full weight, every other channel
//! cleared) as one undo entry. The entry restores the original paint map and channel count,
//! including a missing map. With edit layers, it stages the active target's signed material
//! vector ([`regia_terrain::TerrainEditLayers::fill_weight_sample`]) before publishing it.
//!
//! Coverage counts scan every paint plane, so the panel keeps them in [`PaintLayersPanel`] and
//! recounts only when the paint, the layer stack or the terrain changes and no stroke is running.

use std::hash::{Hash, Hasher};
use std::path::PathBuf;

use regia_agent::protocol::{INVALID_PARAMS, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ecs::ecs::entity::Entity;
use regia_ecs::prelude::*;
use regia_terrain::deform::DirtyRect;
use regia_terrain::edit_layers::install_stack;
use regia_terrain::{
    BrushTarget, LayerWeightMap, MAX_IMPORT_UNDO_SAMPLES, MAX_LAYERS, Terrain, TerrainEditLayers,
    TerrainEdits, TerrainPaint,
};
use serde::Serialize;
use serde_json::{Value, json};

use crate::command::{EditorCommand, UndoStack};
use crate::terrain_tool::TerrainTool;
use crate::viewport_agent::Handler;

/// The largest paint map, in bytes (`width × height × planes`), a Fill allocates or retains
/// for its undo entry. Authored edit-layer weights also have a changed-sample cap.
pub const FILL_UNDO_BYTES: u64 = 1 << 28;

/// Badge: the channel holds paint but the terrain has no layer asset at its index, so the paint
/// does not show.
pub const BADGE_LAYER_MISSING: &str = "layer_missing";
/// Badge: the layer names an albedo texture whose file is not in the project.
pub const BADGE_TEXTURE_MISSING: &str = "texture_missing";
/// Warning: the brush paints a layer whose channel is not in the paint map of a terrain without
/// edit layers, so strokes are refused (Fill creates the channel).
pub const WARN_NO_CHANNEL: &str = "no_channel";

/// One row of the paint layer list.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PaintLayerRow {
    /// Channel index (the layer index in the terrain's layer stack).
    pub index: usize,
    /// The layer asset's name; `None` when the terrain has no layer at this index.
    pub name: Option<String>,
    /// The layer's albedo (the tint over its texture when it has one), linear RGB.
    pub tint: [f32; 3],
    /// The layer's albedo texture path, project-relative.
    pub albedo_texture: Option<String>,
    /// The terrain has a layer asset at this index.
    pub has_layer: bool,
    /// The paint map has a plane for this channel.
    pub has_channel: bool,
    /// Samples whose weight on this channel is above zero.
    pub painted: u64,
    /// [`BADGE_LAYER_MISSING`], [`BADGE_TEXTURE_MISSING`].
    pub badges: Vec<&'static str>,
}

/// The paint layer list of one terrain.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PaintLayerReport {
    /// The terrain entity's bits.
    pub entity: u64,
    /// Samples per row.
    pub width: u32,
    /// Sample rows.
    pub height: u32,
    /// Planes in the paint map (0 without one).
    pub channels: u32,
    /// The terrain has edit layers (strokes and Fill go through the active one).
    pub edit_layers: bool,
    /// One row per layer asset or paint channel, at most [`MAX_LAYERS`].
    pub rows: Vec<PaintLayerRow>,
}

impl PaintLayerReport {
    /// What is wrong with painting `layer`: [`WARN_NO_CHANNEL`], then the row's badges.
    #[must_use]
    pub fn warnings(&self, layer: usize) -> Vec<&'static str> {
        let mut out = Vec::new();
        if !self.edit_layers && layer as u32 >= self.channels {
            out.push(WARN_NO_CHANNEL);
        }
        match self.rows.get(layer) {
            Some(row) => {
                if !row.has_layer {
                    out.push(BADGE_LAYER_MISSING);
                }
                if row.badges.contains(&BADGE_TEXTURE_MISSING) {
                    out.push(BADGE_TEXTURE_MISSING);
                }
            }
            None => out.push(BADGE_LAYER_MISSING),
        }
        out
    }
}

/// The paint layer list of `entity`. `texture_exists` answers whether a project-relative texture
/// path names a file (`None`: unknown, no badge). Scans every plane: callers cache it.
#[must_use]
pub fn report(
    world: &World,
    entity: Entity,
    texture_exists: &dyn Fn(&str) -> Option<bool>,
) -> Option<PaintLayerReport> {
    let _span = tracing::info_span!(target: "regia_editor", "editor.terrain_paint_layers.report").entered();
    let terrain = world.get::<Terrain>(entity)?;
    let (width, height) = (terrain.map.width(), terrain.map.height());
    let paint = world
        .get::<TerrainPaint>(entity)
        .filter(|p| p.0.width() == width && p.0.height() == height);
    let channels = paint.map_or(0, |p| p.0.layers());
    let count = terrain.layers.count().max(channels as usize).min(MAX_LAYERS);
    let rows = (0..count)
        .map(|index| {
            let desc = terrain.layers.layer(index);
            let painted = paint
                .and_then(|p| p.0.plane(index as u32))
                .map_or(0, |plane| plane.iter().filter(|w| **w > 0).count() as u64);
            let albedo_texture = desc.and_then(|d| d.albedo_texture.clone());
            let mut badges = Vec::new();
            if desc.is_none() {
                badges.push(BADGE_LAYER_MISSING);
            }
            if albedo_texture
                .as_deref()
                .is_some_and(|path| texture_exists(path) == Some(false))
            {
                badges.push(BADGE_TEXTURE_MISSING);
            }
            PaintLayerRow {
                index,
                name: desc.map(|d| d.name.clone()),
                tint: desc.map_or([0.0; 3], |d| d.albedo),
                albedo_texture,
                has_layer: desc.is_some(),
                has_channel: (index as u32) < channels,
                painted,
                badges,
            }
        })
        .collect();
    Some(PaintLayerReport {
        entity: entity.to_bits(),
        width,
        height,
        channels,
        edit_layers: world.get::<TerrainEditLayers>(entity).is_some(),
        rows,
    })
}

/// A texture-existence check against the project directory (`None` without a project).
fn project_files(root: Option<PathBuf>) -> impl Fn(&str) -> Option<bool> {
    move |rel: &str| root.as_ref().map(|root| root.join(rel).is_file())
}

/// The layer the brush paints, when the terrain tool is in its paint mode.
#[must_use]
pub fn brush_layer(world: &World) -> Option<usize> {
    let tool = world.get_resource::<TerrainTool>()?;
    if tool.paint_scatter || tool.paint_density || tool.cut_holes {
        return None;
    }
    match tool.brush.target {
        BrushTarget::LayerWeight { layer } => Some(layer),
        BrushTarget::Height => None,
    }
}

/// Puts the terrain tool on and makes its brush paint `layer` (tool state, not an undo entry).
pub fn select_brush_layer(world: &mut World, layer: usize) {
    let mut tool = world.get_resource_or_insert_with(TerrainTool::default);
    tool.active = true;
    tool.select_mode(5);
    if let BrushTarget::LayerWeight { layer: current } = &mut tool.brush.target {
        *current = layer.min(MAX_LAYERS - 1);
    }
}

/// Why a Fill was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum FillError {
    /// The entity has no terrain.
    #[error("entity has no terrain")]
    NoTerrain,
    /// The layer index is past [`MAX_LAYERS`].
    #[error("layer {0} is past the last paint channel ({max})", max = MAX_LAYERS - 1)]
    BadLayer(usize),
    /// The change is too large to keep for undo.
    #[error("the fill changes {0} and is too large to undo; split the terrain or paint it")]
    TooLarge(String),
    /// The paint map or the active edit layer refused the change.
    #[error("{0}")]
    Refused(String),
}

impl FillError {
    /// The agent error reason.
    #[must_use]
    pub fn reason(&self) -> &'static str {
        match self {
            Self::NoTerrain => "terrain_paint_no_terrain",
            Self::BadLayer(_) => "terrain_paint_bad_layer",
            Self::TooLarge(_) => "terrain_paint_fill_too_large",
            Self::Refused(_) => "terrain_paint_refused",
        }
    }
}

/// One Fill on the global undo stack. Redo reconstructs the filled map; undo restores the
/// original map, including its absence or smaller channel count. Edit-layer snapshots retain
/// the authored material data before and after the fill.
pub struct PaintLayerFillCommand {
    entity: Entity,
    layer: usize,
    shape: [u32; 3],
    before: Option<LayerWeightMap>,
    before_stack: Option<TerrainEditLayers>,
    after_stack: Option<TerrainEditLayers>,
}

fn filled(shape: [u32; 3], layer: usize) -> Result<LayerWeightMap, FillError> {
    let [width, height, channels] = shape;
    let mut map = LayerWeightMap::new(width, height, channels)
        .map_err(|error| FillError::Refused(error.to_string()))?;
    for row in 0..height {
        for col in 0..width {
            map.set(layer as u32, col, row, u8::MAX);
        }
    }
    Ok(map)
}

fn full_rect(shape: [u32; 3]) -> DirtyRect {
    DirtyRect {
        col_start: 0,
        col_end: shape[0],
        row_start: 0,
        row_end: shape[1],
    }
}

impl PaintLayerFillCommand {
    fn install(
        &self,
        world: &mut World,
        map: Option<LayerWeightMap>,
        stack: Option<&TerrainEditLayers>,
    ) -> Result<(), FillError> {
        let target = crate::command::resolve_entity(world, self.entity.to_bits())
            .filter(|entity| world.get::<Terrain>(*entity).is_some())
            .ok_or(FillError::NoTerrain)?;
        if let Some(stack) = stack {
            let previous = world.get::<TerrainEditLayers>(target).cloned();
            let mut next = stack.clone();
            // Selecting an active edit target is tool state and stays outside the undo entry.
            if let Some(previous) = &previous {
                next.set_active(previous.active())
                    .map_err(|error| FillError::Refused(error.to_string()))?;
            }
            install_stack(world, target, previous.as_ref(), Some(next))
                .map_err(|error| FillError::Refused(error.to_string()))?;
        }
        let rect = full_rect(self.shape);
        let mut entity = world.entity_mut(target);
        if let Some(map) = map {
            entity.insert(TerrainPaint(map));
        } else {
            entity.remove::<TerrainPaint>();
        }
        match entity.get_mut::<TerrainEdits>() {
            Some(mut edits) => edits.note_paint(rect),
            None => {
                let mut edits = TerrainEdits::default();
                edits.note_paint(rect);
                entity.insert(edits);
            }
        }
        Ok(())
    }
}

impl EditorCommand for PaintLayerFillCommand {
    fn apply(&mut self, world: &mut World) {
        let result = filled(self.shape, self.layer)
            .and_then(|map| self.install(world, Some(map), self.after_stack.as_ref()));
        if let Err(error) = result {
            tracing::warn!(target: "regia_editor", "paint layer fill redo: {error}");
        }
    }

    fn revert(&mut self, world: &mut World) {
        if let Err(error) = self.install(world, self.before.clone(), self.before_stack.as_ref()) {
            tracing::warn!(target: "regia_editor", "paint layer fill undo: {error}");
        }
    }

    fn merge(&mut self, _next: &dyn EditorCommand) -> bool {
        false
    }

    fn description(&self) -> String {
        format!("Fill paint layer {}", self.layer)
    }
}

fn fill_sample_changes(map: &LayerWeightMap, layer: usize, index: usize) -> bool {
    if layer >= map.layers() as usize {
        return true;
    }
    (0..map.layers()).any(|channel| {
        let desired = if channel as usize == layer { u8::MAX } else { 0 };
        map.plane(channel).and_then(|plane| plane.get(index)).copied() != Some(desired)
    })
}

fn fill_changes(map: &LayerWeightMap, layer: usize) -> u64 {
    (0..map.width() as usize * map.height() as usize)
        .filter(|&index| fill_sample_changes(map, layer, index))
        .count() as u64
}

/// Fills `layer` over the whole terrain and pushes one global undo entry. The result counts
/// changed grid samples, regardless of how many material channels changed at each sample.
///
/// # Errors
///
/// [`FillError`]: no terrain, an invalid channel, an undo copy above its cap, a refused active
/// edit target, or a mix that cannot represent the fill. Refusal leaves the world unchanged.
pub fn fill_layer(world: &mut World, entity: Entity, layer: usize) -> Result<u64, FillError> {
    let _span = tracing::info_span!(target: "regia_editor", "editor.terrain_paint_layers.fill").entered();
    if layer >= MAX_LAYERS {
        return Err(FillError::BadLayer(layer));
    }
    let terrain = world.get::<Terrain>(entity).ok_or(FillError::NoTerrain)?;
    let (width, height) = (terrain.map.width(), terrain.map.height());
    let current = world.get::<TerrainPaint>(entity);
    if let Some(paint) = current
        && (paint.0.width() != width || paint.0.height() != height)
    {
        return Err(FillError::Refused(format!(
            "the paint map is {}×{} and the terrain {width}×{height}",
            paint.0.width(),
            paint.0.height()
        )));
    }
    if let Some(stack) = world.get::<TerrainEditLayers>(entity) {
        stack
            .check_target(stack.active())
            .map_err(|error| FillError::Refused(error.to_string()))?;
    }
    let channels = (layer as u32 + 1)
        .max(terrain.layers.count().clamp(1, MAX_LAYERS) as u32)
        .max(current.map_or(0, |paint| paint.0.layers()));
    let bytes = u64::from(width)
        .saturating_mul(u64::from(height))
        .saturating_mul(u64::from(channels));
    if bytes > FILL_UNDO_BYTES {
        return Err(FillError::TooLarge(format!("{bytes} bytes of paint")));
    }
    let changed = current.map_or(u64::from(width) * u64::from(height), |paint| {
        fill_changes(&paint.0, layer)
    });
    if changed == 0 {
        return Ok(0);
    }
    let shape = [width, height, channels];
    let after_map = filled(shape, layer)?;
    let (before_stack, after_stack) = match world.get::<TerrainEditLayers>(entity) {
        Some(stack) => {
            if changed.saturating_mul(MAX_LAYERS as u64) > MAX_IMPORT_UNDO_SAMPLES as u64 {
                return Err(FillError::TooLarge(format!(
                    "{changed} samples of material vectors"
                )));
            }
            let before = stack.clone();
            let mut after = before.clone();
            for index in 0..width as usize * height as usize {
                if current.is_some_and(|paint| !fill_sample_changes(&paint.0, layer, index)) {
                    continue;
                }
                let folded = after
                    .fill_weight_sample(terrain, current, index, layer)
                    .map_err(|error| FillError::Refused(error.to_string()))?;
                if folded.iter().enumerate().any(|(channel, weight)| {
                    let published = (weight * 255.0).round().clamp(0.0, 255.0) as u8;
                    published != if channel == layer { u8::MAX } else { 0 }
                }) {
                    return Err(FillError::Refused(
                        "the material weights cannot represent this fill".into(),
                    ));
                }
            }
            (Some(before), Some(after))
        }
        None => (None, None),
    };
    let command = PaintLayerFillCommand {
        entity,
        layer,
        shape,
        before: current.map(|paint| paint.0.clone()),
        before_stack,
        after_stack,
    };
    command.install(world, Some(after_map), command.after_stack.as_ref())?;
    world
        .get_resource_or_insert_with::<UndoStack>(UndoStack::new)
        .push(Box::new(command));
    Ok(changed)
}

/// A fingerprint of what the list shows, so the cached rows are recounted only when it changes.
fn rows_key(world: &World, entity: Entity) -> Option<u64> {
    let terrain = world.get::<Terrain>(entity)?;
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    entity.to_bits().hash(&mut hasher);
    terrain.map.width().hash(&mut hasher);
    terrain.map.height().hash(&mut hasher);
    for layer in &terrain.layers.layers {
        layer.name.hash(&mut hasher);
        layer.albedo_texture.hash(&mut hasher);
        layer.albedo.map(f32::to_bits).hash(&mut hasher);
    }
    world
        .get::<TerrainEdits>(entity)
        .map(TerrainEdits::generation)
        .hash(&mut hasher);
    world
        .get::<TerrainPaint>(entity)
        .map(|p| p.0.layers())
        .hash(&mut hasher);
    world.get::<TerrainEditLayers>(entity).is_some().hash(&mut hasher);
    Some(hasher.finish())
}

/// Frames between re-checks of the texture files of an unchanged list.
const FILE_RECHECK_FRAMES: u64 = 120;

/// The paint layer list's state (a world resource): the cached rows and the last action's message.
#[derive(Resource, Default, Clone)]
pub struct PaintLayersPanel {
    /// The last Fill's outcome or refusal.
    pub message: Option<String>,
    /// The frame an action already ran in (the panel can run twice in one frame).
    pub acted_frame: Option<u64>,
    frame: u64,
    cached: Option<(u64, u64, PaintLayerReport)>,
}

impl PaintLayersPanel {
    fn act(&mut self) -> bool {
        if self.acted_frame == Some(self.frame) {
            return false;
        }
        self.acted_frame = Some(self.frame);
        true
    }

    /// The rows of `entity`, recounted only when [`rows_key`] changes (or the texture re-check is
    /// due) and no stroke is running.
    fn rows(&mut self, world: &World, entity: Entity) -> Option<PaintLayerReport> {
        let key = rows_key(world, entity)?;
        let stroking = world
            .get_resource::<TerrainTool>()
            .is_some_and(TerrainTool::stroking);
        if let Some((cached_key, at, report)) = &self.cached
            && report.entity == entity.to_bits()
            && (stroking || (*cached_key == key && self.frame.saturating_sub(*at) < FILE_RECHECK_FRAMES))
        {
            return Some(report.clone());
        }
        let root = world
            .get_resource::<crate::agent_ext::EditorProject>()
            .and_then(|p| p.root.clone());
        let fresh = report(world, entity, &project_files(root))?;
        self.cached = Some((key, self.frame, fresh.clone()));
        Some(fresh)
    }
}

fn linear_to_color(tint: [f32; 3]) -> egui::Color32 {
    egui::Rgba::from_rgb(tint[0], tint[1], tint[2]).into()
}

/// The thumbnail of a row: the albedo texture tinted by the layer color when its picture is ready,
/// else a swatch of the tint.
fn thumbnail(ui: &mut egui::Ui, world: &mut World, row: &PaintLayerRow, name: &str) {
    let side = ui.spacing().interact_size.y * 1.5;
    let size = egui::vec2(side, side);
    let tint = linear_to_color(row.tint);
    let texture = row.albedo_texture.as_deref().and_then(|rel| {
        let mut thumbs = world.get_resource_mut::<crate::thumb_cache::ThumbCache>()?;
        let thumbs = thumbs.bypass_change_detection();
        matches!(thumbs.request(rel), crate::thumb_cache::ThumbState::Ready)
            .then(|| thumbs.texture(ui.ctx(), rel))
            .flatten()
    });
    let response = match texture {
        Some(id) => ui.add(
            egui::Image::new(egui::load::SizedTexture::new(id, size))
                .tint(tint)
                .sense(egui::Sense::hover()),
        ),
        None => {
            let (rect, response) = ui.allocate_exact_size(size, egui::Sense::hover());
            let tokens = crate::theme::tokens(world);
            let color = if row.has_layer { tint } else { tokens.well };
            let visual = &ui.visuals().widgets.noninteractive;
            ui.painter().rect_filled(rect, visual.corner_radius, color);
            ui.painter().rect_stroke(
                rect,
                visual.corner_radius,
                egui::Stroke::new(visual.bg_stroke.width, tokens.line),
                egui::StrokeKind::Inside,
            );
            response
        }
    };
    let label = name.to_owned();
    response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Label, true, label.clone()));
}

/// The paint layer list in the Terrain panel.
pub fn paint_layers_ui(ui: &mut egui::Ui, world: &mut World, entity: Option<Entity>) {
    use crate::agent_parity as ap;
    let _span = tracing::trace_span!(target: "regia_editor", "editor.terrain_paint_layers.ui").entered();
    let mut panel = world
        .get_resource::<PaintLayersPanel>()
        .cloned()
        .unwrap_or_default();
    panel.frame = ui.ctx().cumulative_frame_nr();
    ui.heading(tr!("ed-terrain-paint-layers-heading", "Paint layers"));
    let Some(entity) = entity else {
        ui.label(tr!(
            "ed-terrain-paint-layers-no-terrain",
            "No terrain in the level."
        ));
        world.insert_resource(panel);
        return;
    };
    let Some(report) = panel.rows(world, entity) else {
        world.insert_resource(panel);
        return;
    };
    let samples = (u64::from(report.width) * u64::from(report.height)).max(1);
    let warn = crate::theme::tokens(world).warn;
    let brush = brush_layer(world);
    if let Some(layer) = brush {
        for warning in report.warnings(layer) {
            let text = match warning {
                WARN_NO_CHANNEL => tr!(
                    "ed-terrain-paint-layers-warn-no-channel",
                    "Layer { $layer } has no paint channel yet: strokes are refused. Fill it to start.",
                    layer = layer
                ),
                BADGE_TEXTURE_MISSING => tr!(
                    "ed-terrain-paint-layers-warn-texture-missing",
                    "Layer { $layer } names an albedo texture that is not in the project.",
                    layer = layer
                ),
                _ => tr!(
                    "ed-terrain-paint-layers-warn-no-layer",
                    "Layer { $layer } has no layer asset: its paint does not show.",
                    layer = layer
                ),
            };
            ui.colored_label(warn, text);
        }
    }
    if report.rows.is_empty() {
        ui.label(tr!("ed-terrain-paint-layers-empty", "The terrain has no layers."));
    }
    for row in &report.rows {
        ui.horizontal(|ui| {
            let name = row.name.clone().unwrap_or_else(|| {
                tr!(
                    "ed-terrain-paint-layers-unnamed",
                    "Channel { $index }",
                    index = row.index
                )
            });
            thumbnail(ui, world, row, &name);
            let painted = (row.painted as f64 * 100.0 / samples as f64).round();
            let selected = brush == Some(row.index);
            let text = if selected {
                egui::RichText::new(&name).strong()
            } else {
                egui::RichText::new(&name)
            };
            ui.label(text);
            ui.label(tr!(
                "ed-terrain-paint-layers-coverage",
                "{ $percent } %",
                percent = painted
            ));
            for badge in &row.badges {
                let text = match *badge {
                    BADGE_LAYER_MISSING => {
                        tr!("ed-terrain-paint-layers-badge-layer-missing", "No layer asset")
                    }
                    _ => tr!("ed-terrain-paint-layers-badge-texture-missing", "Texture missing"),
                };
                ui.colored_label(warn, text);
            }
            if ap::action_button(ui, &ap::TERRAIN_PAINT_LAYER_PAINT).clicked() && panel.act() {
                world
                    .get_resource_or_insert_with(crate::selection::Selection::default)
                    .select_only(&[entity]);
                select_brush_layer(world, row.index);
            }
            if ap::action_button(ui, &ap::TERRAIN_PAINT_LAYER_FILL).clicked() && panel.act() {
                panel.message = Some(match fill_layer(world, entity, row.index) {
                    Ok(0) => tr!(
                        "ed-terrain-paint-layers-fill-nothing",
                        "Layer { $layer } already covers the terrain.",
                        layer = row.index
                    ),
                    Ok(n) => tr!(
                        "ed-terrain-paint-layers-filled",
                        "Filled layer { $layer } ({ $samples } samples changed).",
                        layer = row.index,
                        samples = n
                    ),
                    Err(err) => err.to_string(),
                });
            }
        });
    }
    if let Some(message) = &panel.message {
        ui.label(message.as_str());
    }
    world.insert_resource(panel);
}

fn refuse(reason: &str, message: String) -> RpcError {
    RpcError {
        code: INVALID_PARAMS,
        message,
        data: Some(json!({
            "code": "F0002",
            "reason": reason,
            "hint": "see book/agents/terrain-editing.md",
        })),
    }
}

/// The terrain an agent call names (`entity`) or the one the tool edits.
fn agent_terrain(world: &mut World, params: &Value) -> Result<Entity, RpcError> {
    let entity = match params.get("entity") {
        Some(value) => {
            let bits = value
                .as_u64()
                .ok_or_else(|| refuse("terrain_paint_no_terrain", "`entity` is an entity id".into()))?;
            crate::command::resolve_entity(world, bits)
        }
        None => crate::terrain_tool::target_terrain(world),
    };
    entity
        .filter(|e| world.get::<Terrain>(*e).is_some())
        .ok_or_else(|| refuse("terrain_paint_no_terrain", "no terrain to paint".into()))
}

fn agent_layer(params: &Value) -> Result<usize, RpcError> {
    params
        .get("layer")
        .and_then(Value::as_u64)
        .filter(|l| (*l as usize) < MAX_LAYERS)
        .map(|l| l as usize)
        .ok_or_else(|| {
            refuse(
                "terrain_paint_bad_layer",
                format!("`layer` is a channel index from 0 to {}", MAX_LAYERS - 1),
            )
        })
}

fn agent_report(world: &mut World, entity: Entity) -> Result<Value, RpcError> {
    let root = world
        .get_resource::<crate::agent_ext::EditorProject>()
        .and_then(|p| p.root.clone());
    let report = report(world, entity, &project_files(root))
        .ok_or_else(|| refuse("terrain_paint_no_terrain", "no terrain to paint".into()))?;
    let brush = brush_layer(world);
    let warnings = brush.map(|layer| report.warnings(layer)).unwrap_or_default();
    let mut value =
        serde_json::to_value(&report).map_err(|e| refuse("terrain_paint_refused", e.to_string()))?;
    value["brush_layer"] = json!(brush);
    value["warnings"] = json!(warnings);
    Ok(value)
}

fn handle_list(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let entity = agent_terrain(world, params)?;
    agent_report(world, entity)
}

fn handle_select(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let layer = agent_layer(params)?;
    let entity = agent_terrain(world, params)?;
    world
        .get_resource_or_insert_with(crate::selection::Selection::default)
        .select_only(&[entity]);
    select_brush_layer(world, layer);
    agent_report(world, entity)
}

fn handle_fill(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let layer = agent_layer(params)?;
    let entity = agent_terrain(world, params)?;
    let changed = fill_layer(world, entity, layer).map_err(|err| refuse(err.reason(), err.to_string()))?;
    let mut value = agent_report(world, entity)?;
    value["changed"] = json!(changed);
    Ok(value)
}

const ENTITY_PARAM: ParamSchema = ParamSchema {
    name: "entity",
    kind: "integer",
    required: false,
    description: "The terrain entity; default the selected terrain, else the first one.",
};

const LAYER_PARAM: ParamSchema = ParamSchema {
    name: "layer",
    kind: "integer",
    required: true,
    description: "The paint channel, 0 to 7 (the layer index in the terrain's layer stack).",
};

const RESULT: &str = "{ entity, width, height, channels, edit_layers, rows: [{ index, name, tint, albedo_texture, \
    has_layer, has_channel, painted, badges }], brush_layer, warnings }";

/// The paint layer list's agent methods.
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![
        (
            MethodSchema {
                name: "editor.terrain_paint_layers",
                tool: "terrain_paint_layers",
                description: "The Terrain panel's Paint layers list: one row per layer or paint channel with its \
                    coverage and badges (layer_missing, texture_missing), the brush's layer and the warnings for \
                    painting it (no_channel, layer_missing, texture_missing). Errors: terrain_paint_no_terrain.",
                params: &[ENTITY_PARAM],
                result: RESULT,
                mutating: false,
                permission: Permission::Read,
            },
            handle_list as Handler,
        ),
        (
            MethodSchema {
                name: "editor.terrain_paint_layer_select",
                tool: "terrain_paint_layer_select",
                description: "The row's Paint button: turns the terrain tool on and makes the brush paint `layer` \
                    (tool state, no undo entry). Errors: terrain_paint_no_terrain, terrain_paint_bad_layer.",
                params: &[LAYER_PARAM, ENTITY_PARAM],
                result: RESULT,
                mutating: true,
                permission: Permission::EditScene,
            },
            handle_select as Handler,
        ),
        (
            MethodSchema {
                name: "editor.terrain_paint_layer_fill",
                tool: "terrain_paint_layer_fill",
                description: "The row's Fill button: `layer` at full weight over the whole terrain, every other \
                    channel cleared, as one undo entry (through the active edit layer when the terrain has edit \
                    layers). Answers the list plus `changed` samples. Errors: terrain_paint_no_terrain, \
                    terrain_paint_bad_layer, terrain_paint_fill_too_large, terrain_paint_refused.",
                params: &[LAYER_PARAM, ENTITY_PARAM],
                result: "{ entity, width, height, channels, edit_layers, rows: [{ index, name, tint, albedo_texture, \
                    has_layer, has_channel, painted, badges }], brush_layer, warnings, changed }",
                mutating: true,
                permission: Permission::EditScene,
            },
            handle_fill as Handler,
        ),
    ]
}

/// The undoable state a test compares: every plane of the paint map.
#[cfg(test)]
fn planes(world: &World, entity: Entity) -> Vec<Vec<u8>> {
    world.get::<TerrainPaint>(entity).map_or_else(Vec::new, |p| {
        (0..p.0.layers())
            .map(|c| p.0.plane(c).map(<[u8]>::to_vec).unwrap_or_default())
            .collect()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_terrain::{LayerDesc, TerrainLayers};

    fn terrain(layers: usize) -> Terrain {
        let hf = regia_asset::Heightfield {
            width: 9,
            height: 9,
            samples: (0..81).map(|i| i * 311).collect(),
        };
        let stack = TerrainLayers {
            layers: (0..layers)
                .map(|i| LayerDesc {
                    name: format!("layer{i}"),
                    ..LayerDesc::ground()
                })
                .collect(),
            ..TerrainLayers::default()
        };
        Terrain::new(
            &hf,
            8.0,
            100.0,
            -20.0,
            regia_terrain::CdlodConfig::default(),
            2,
            stack,
        )
        .expect("terrain")
    }

    fn world_with(layers: usize, paint: Option<LayerWeightMap>) -> (World, Entity) {
        let mut world = World::new();
        world.init_resource::<UndoStack>();
        let mut entity = world.spawn(terrain(layers));
        if let Some(map) = paint {
            entity.insert(TerrainPaint(map));
        }
        let id = entity.id();
        (world, id)
    }

    fn reason(err: &RpcError) -> &str {
        err.data
            .as_ref()
            .and_then(|d| d.get("reason"))
            .and_then(Value::as_str)
            .unwrap_or_default()
    }

    #[test]
    fn fill_covers_the_terrain_and_undo_redo_restore_the_paint_as_one_entry() {
        let mut map = LayerWeightMap::new(9, 9, 2).expect("map");
        map.set(1, 3, 4, 200);
        map.set(0, 0, 0, 17);
        let (mut world, e) = world_with(2, Some(map));
        let before = planes(&world, e);
        let changed = fill_layer(&mut world, e, 1).expect("fill");
        assert_eq!(changed, 81, "every sample changes: layer 1 was 255 nowhere");
        let after = planes(&world, e);
        assert!(after[1].iter().all(|w| *w == 255));
        assert!(after[0].iter().all(|w| *w == 0));
        let mut stack = world.remove_resource::<UndoStack>().expect("stack");
        assert_eq!(stack.undo_depth(), 1);
        assert_eq!(stack.next_undo().as_deref(), Some("Fill paint layer 1"));
        assert!(stack.undo(&mut world));
        assert_eq!(planes(&world, e), before);
        assert!(stack.redo(&mut world));
        assert_eq!(planes(&world, e), after);
        assert!(
            world
                .get::<TerrainEdits>(e)
                .is_some_and(TerrainEdits::unsaved_paint)
        );
    }

    #[test]
    fn fill_creates_the_missing_channel_and_undo_restores_no_map() {
        let (mut world, e) = world_with(3, None);
        let changed = fill_layer(&mut world, e, 2).expect("fill");
        assert_eq!(changed, 81);
        let after = planes(&world, e);
        assert_eq!(after.len(), 3, "planes cover every layer asset");
        assert!(after[2].iter().all(|w| *w == 255));
        let mut stack = world.remove_resource::<UndoStack>().expect("stack");
        assert!(stack.undo(&mut world));
        let undone = planes(&world, e);
        assert!(
            world.get::<TerrainPaint>(e).is_none(),
            "undo restores the absent component"
        );
        assert!(
            undone.iter().flatten().all(|w| *w == 0),
            "blank paint draws as no paint"
        );
        // A second Fill of a filled layer changes nothing and adds no entry.
        assert!(stack.redo(&mut world));
        world.insert_resource(stack);
        assert_eq!(fill_layer(&mut world, e, 2).expect("refill"), 0);
        assert_eq!(world.resource::<UndoStack>().undo_depth(), 1);
    }

    #[test]
    fn fill_undo_restores_the_original_channel_count() {
        let mut map = LayerWeightMap::new(9, 9, 1).expect("map");
        map.set(0, 2, 3, 117);
        let (mut world, entity) = world_with(3, Some(map));
        let before = planes(&world, entity);
        fill_layer(&mut world, entity, 2).expect("fill");
        assert_eq!(planes(&world, entity).len(), 3);
        let mut stack = world.remove_resource::<UndoStack>().expect("stack");
        assert!(stack.undo(&mut world));
        assert_eq!(planes(&world, entity), before);
        assert!(stack.redo(&mut world));
        assert_eq!(planes(&world, entity).len(), 3);
    }

    #[test]
    fn saving_after_undo_of_a_first_fill_removes_the_saved_weights() {
        let root = regia_test_utils::unique_temp_dir("paint-fill-save-undo");
        std::fs::create_dir_all(&root).expect("project directory");
        let level = root.join("terrain.level.ron");
        let (mut world, entity) = world_with(2, None);
        fill_layer(&mut world, entity, 1).expect("fill");
        let file = crate::terrain_tool::save_terrain_paint(&mut world, &level)
            .expect("save filled weights")
            .expect("weights path");
        assert!(file.is_file());
        let mut stack = world.remove_resource::<UndoStack>().expect("stack");
        assert!(stack.undo(&mut world));
        crate::terrain_tool::save_terrain_paint(&mut world, &level).expect("save undone weights");
        assert!(
            !file.exists(),
            "the first Fill's saved weights must not reload after undo"
        );
        assert!(!world.get::<TerrainEdits>(entity).expect("edits").unsaved_paint());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn mismatched_paint_map_is_refused_without_changes() {
        let map = LayerWeightMap::new(3, 3, 1).expect("map");
        let (mut world, entity) = world_with(2, Some(map));
        let before = planes(&world, entity);
        assert!(matches!(
            fill_layer(&mut world, entity, 0),
            Err(FillError::Refused(_))
        ));
        assert_eq!(planes(&world, entity), before);
        assert_eq!(world.resource::<UndoStack>().undo_depth(), 0);
        assert!(world.get::<TerrainEdits>(entity).is_none());
    }

    #[test]
    fn rows_badge_a_painted_channel_without_a_layer_asset_and_a_missing_texture() {
        let mut map = LayerWeightMap::new(9, 9, 3).expect("map");
        map.set(2, 1, 1, 90);
        map.set(2, 2, 1, 90);
        let (mut world, e) = world_with(2, Some(map));
        world.get_mut::<Terrain>(e).expect("terrain").layers.layers[1].albedo_texture =
            Some("textures/gone.png".into());
        let exists = |rel: &str| Some(rel != "textures/gone.png");
        let report = report(&world, e, &exists).expect("report");
        assert_eq!(report.rows.len(), 3);
        assert_eq!(report.rows[0].badges, Vec::<&str>::new());
        assert_eq!(report.rows[1].badges, vec![BADGE_TEXTURE_MISSING]);
        assert_eq!(report.rows[2].badges, vec![BADGE_LAYER_MISSING]);
        assert_eq!(report.rows[2].painted, 2);
        assert!(!report.rows[2].has_layer && report.rows[2].has_channel);
    }

    #[test]
    fn painting_a_layer_without_an_asset_or_a_channel_warns() {
        let (mut world, e) = world_with(2, Some(LayerWeightMap::new(9, 9, 2).expect("map")));
        select_brush_layer(&mut world, 0);
        let value = handle_list(&mut world, &json!({ "entity": e.to_bits() })).expect("list");
        assert_eq!(value["brush_layer"], json!(0));
        assert_eq!(value["warnings"], json!([]));
        select_brush_layer(&mut world, 5);
        let value = handle_list(&mut world, &json!({})).expect("list");
        assert_eq!(value["brush_layer"], json!(5));
        assert_eq!(value["warnings"], json!([WARN_NO_CHANNEL, BADGE_LAYER_MISSING]));
    }

    #[test]
    fn agent_fill_answers_changed_and_refuses_bad_input_without_an_entry() {
        let (mut world, e) = world_with(2, Some(LayerWeightMap::new(9, 9, 2).expect("map")));
        let value = handle_fill(&mut world, &json!({ "layer": 0, "entity": e.to_bits() })).expect("fill");
        assert_eq!(value["changed"], json!(81));
        assert_eq!(value["rows"][0]["painted"], json!(81));
        for (params, expected) in [
            (json!({ "layer": 8 }), "terrain_paint_bad_layer"),
            (json!({}), "terrain_paint_bad_layer"),
            (
                json!({ "layer": 0, "entity": 999_999u64 }),
                "terrain_paint_no_terrain",
            ),
        ] {
            let err = handle_fill(&mut world, &params).expect_err("refused");
            assert_eq!(reason(&err), expected, "{params}");
        }
        assert_eq!(world.resource::<UndoStack>().undo_depth(), 1);
    }

    #[test]
    fn edit_layer_fill_compensates_opacity_and_preserves_other_authored_layers() {
        use regia_terrain::edit_layers::{apply_op, set_active_layer};
        use regia_terrain::{EditLayerBlend, EditLayerOp, EditLayerPatch};
        let (mut world, entity) = world_with(2, Some(LayerWeightMap::new(9, 9, 2).expect("map")));
        let active = apply_op(
            &mut world,
            entity,
            &EditLayerOp::Create {
                name: "fill".into(),
                blend: EditLayerBlend::Add,
            },
        )
        .expect("active layer")
        .layer
        .expect("layer id");
        let other = apply_op(
            &mut world,
            entity,
            &EditLayerOp::Create {
                name: "other".into(),
                blend: EditLayerBlend::Add,
            },
        )
        .expect("other layer")
        .layer
        .expect("layer id");
        let mut weights = [0.0; MAX_LAYERS];
        weights[0] = 0.5;
        weights[1] = 0.25;
        apply_op(
            &mut world,
            entity,
            &EditLayerOp::PaintWeights {
                layer: Some(other),
                index: 0,
                channels: weights,
            },
        )
        .expect("other layer weights");
        apply_op(
            &mut world,
            entity,
            &EditLayerOp::Set {
                id: active,
                patch: EditLayerPatch {
                    opacity: Some(0.25),
                    ..Default::default()
                },
            },
        )
        .expect("opacity");
        set_active_layer(&mut world, entity, Some(active)).expect("active layer");
        let before = planes(&world, entity);
        let authored = |world: &World| {
            let stack = world.get::<TerrainEditLayers>(entity).expect("stack");
            let layer = stack.layer(other).expect("other layer");
            (0..81).map(|index| layer.weight_delta(index)).collect::<Vec<_>>()
        };
        let before_authored = authored(&world);
        assert!(fill_layer(&mut world, entity, 1).expect("fill") > 0);
        let after = planes(&world, entity);
        assert!(after[0].iter().all(|w| *w == 0));
        assert!(after[1].iter().all(|w| *w == 255));
        assert_eq!(authored(&world), before_authored);
        set_active_layer(&mut world, entity, Some(other)).expect("select another target");
        let mut undo = world.remove_resource::<UndoStack>().expect("undo stack");
        assert_eq!(undo.undo_depth(), 1);
        assert!(undo.undo(&mut world));
        assert_eq!(planes(&world, entity), before);
        assert_eq!(
            world.get::<TerrainEditLayers>(entity).expect("layers").active(),
            Some(other)
        );
        assert!(undo.redo(&mut world));
        assert_eq!(planes(&world, entity), after);
        assert_eq!(
            world.get::<TerrainEditLayers>(entity).expect("layers").active(),
            Some(other)
        );
    }

    #[test]
    fn fill_on_an_edit_layer_terrain_goes_through_the_active_layer_as_one_entry() {
        let (mut world, e) = world_with(2, Some(LayerWeightMap::new(9, 9, 2).expect("map")));
        let created = regia_terrain::edit_layers::apply_op(
            &mut world,
            e,
            &regia_terrain::EditLayerOp::Create {
                name: "paint".into(),
                blend: regia_terrain::EditLayerBlend::Add,
            },
        );
        assert!(created.is_ok(), "{created:?}");
        // Stack creation is logged for the frame's drain; it is not the Fill's entry.
        let depth = world.resource::<UndoStack>().undo_depth();
        let before = planes(&world, e);
        let changed = fill_layer(&mut world, e, 1).expect("fill");
        assert!(changed > 0);
        assert!(planes(&world, e)[1].iter().all(|w| *w == 255));
        let mut stack = world.remove_resource::<UndoStack>().expect("stack");
        assert_eq!(stack.undo_depth(), depth + 1);
        assert_eq!(stack.next_undo().as_deref(), Some("Fill paint layer 1"));
        assert!(stack.undo(&mut world));
        assert_eq!(planes(&world, e), before);
    }

    /// Reproducible latency measurement for synchronous Fill across larger terrain grids
    /// (run with `-- --ignored --nocapture`). Contains no wall-clock assertions.
    #[test]
    #[ignore = "product latency measurement, not a deterministic unit assert"]
    fn measure_large_terrain_fill_latency() {
        let make = |side: u32| {
            let samples = vec![0_u16; (side as usize) * (side as usize)];
            let hf = regia_asset::Heightfield {
                width: side,
                height: side,
                samples,
            };
            let stack = TerrainLayers {
                layers: (0..4)
                    .map(|i| LayerDesc {
                        name: format!("layer{i}"),
                        ..LayerDesc::ground()
                    })
                    .collect(),
                ..TerrainLayers::default()
            };
            Terrain::new(
                &hf,
                8.0,
                100.0,
                -20.0,
                regia_terrain::CdlodConfig::default(),
                2,
                stack,
            )
            .expect("terrain")
        };
        for side in [257_u32, 513, 1025] {
            let mut world = World::new();
            world.init_resource::<UndoStack>();
            let map = LayerWeightMap::new(side, side, 4).expect("map");
            let e = world.spawn((make(side), TerrainPaint(map))).id();
            let t0 = std::time::Instant::now();
            let changed = fill_layer(&mut world, e, 1).expect("plain fill");
            let plain_ms = t0.elapsed().as_secs_f64() * 1000.0;
            println!("fill_latency plain {side}x{side} changed={changed} ms={plain_ms:.2}");
        }
        for side in [257_u32, 513] {
            let mut world = World::new();
            world.init_resource::<UndoStack>();
            let map = LayerWeightMap::new(side, side, 4).expect("map");
            let e = world.spawn((make(side), TerrainPaint(map))).id();
            regia_terrain::edit_layers::apply_op(
                &mut world,
                e,
                &regia_terrain::EditLayerOp::Create {
                    name: "paint".into(),
                    blend: regia_terrain::EditLayerBlend::Add,
                },
            )
            .expect("edit layer");
            let t0 = std::time::Instant::now();
            let changed = fill_layer(&mut world, e, 1).expect("edit-layer fill");
            let edit_ms = t0.elapsed().as_secs_f64() * 1000.0;
            println!("fill_latency edit_layer {side}x{side} changed={changed} ms={edit_ms:.2}");
        }
    }
}
