// SPDX-License-Identifier: MPL-2.0
//! Vertex painting on placed meshes (`docs/specs/19-editor.md` § mesh painting,
//! `book/agents/mesh-paint.md`).
//!
//! A stroke paints the vertex colors of one placed mesh: a color on chosen channels, an erase
//! back to the mesh's own colors (or a chosen erase color), or a blend weight that keeps the
//! weights of 2–4 channels summing to one. The result is a [`MeshPaint`] on the entity, saved
//! with the level, so each placement keeps its own paint and the mesh asset is unchanged.
//!
//! Each stroke is one [`MeshPaintCommand`] on the global undo stack. [`sync_mesh_paint`] runs at
//! the end of every mesh resolve and swaps each painted part's drawn mesh for a painted copy
//! (and back when the paint is removed), so picking, rendering and thumbnails see the paint.
//!
//! Blending: every dab adds coverage `c += (1 - c) * w` per vertex, where `w` is the falloff
//! weight times flow times pressure, so a slow flow builds up over repeated dabs. At the end of
//! the stroke each vertex moves from its starting color toward the target by `c * strength`, so
//! strength caps how far one stroke goes no matter how many dabs overlap. Blending happens in
//! floating point from the stroke's starting colors and is quantized to 8 bits once.

use std::collections::HashMap;
use std::sync::Arc;

use regia_agent::protocol::{INVALID_PARAMS, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_core::math::{Mat3, Mat4, Vec3};
use regia_ecs::ecs::change_detection::Tick;
use regia_ecs::prelude::*;
use regia_render::mesh_paint::{MeshPaint, MeshPaintPart, apply_paint, pack_rgba8, unpack_rgba8};
use regia_render::{CpuMesh, LabVertex, MeshRenderer};
use serde_json::{Value, json};

use crate::command::{CommandTouch, EditorCommand, downcast_to, resolve_entity};
use crate::data_panels::{opt_bool, opt_f32};
use crate::mesh_brush::{self, Brush, BrushRay, Falloff, Stroke, StrokeError};
use crate::mesh_source::{ResolvedMesh, ResolvedPrimitive, pick_owner, world_matrix};
use crate::selection::Selection;
use crate::viewport_agent::Handler;

/// Default brush radius in meters.
pub const DEFAULT_RADIUS: f32 = 0.25;
/// Largest brush radius a stroke accepts, in meters.
pub const MAX_RADIUS: f32 = 1000.0;

/// On a drawn part whose mesh was swapped for a painted copy: the mesh it replaced and the
/// [`MeshPaint`] change tick the copy was built from.
#[derive(Component, Clone, Debug)]
pub struct PaintedPart {
    /// The part's own mesh (the shared asset mesh).
    pub base: Arc<CpuMesh>,
    /// The mesh the part draws while painted (`base` when its layer is empty or stale).
    pub painted: Arc<CpuMesh>,
    /// The owner's `MeshPaint` change tick when `painted` was built.
    pub tick: Tick,
}

/// What a stroke writes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum PaintMode {
    /// Blend toward a color on the masked channels.
    Color,
    /// Blend back toward the erase color, or the mesh's own vertex colors when none is set.
    Erase,
    /// Blend the weight of one layer toward one, keeping the first `layers` channels summing to
    /// one.
    Weight {
        /// The layer (channel index) being painted.
        layer: usize,
        /// How many channels carry weights (2–4).
        layers: usize,
    },
}

/// The settings of one paint stroke, in world units.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PaintSettings {
    /// What the stroke writes.
    pub mode: PaintMode,
    /// The paint color (linear RGBA).
    pub color: [f32; 4],
    /// The erase color; `None` erases to the mesh's own vertex colors.
    pub erase_color: Option<[f32; 4]>,
    /// Which channels a color or erase stroke writes (R, G, B, A).
    pub channels: [bool; 4],
    /// Brush radius in meters.
    pub radius: f32,
    /// Radial falloff.
    pub falloff: Falloff,
    /// Dab spacing in meters (`None`: a quarter of the radius).
    pub spacing: Option<f32>,
    /// How far one stroke moves a vertex toward the target (`0..=1`).
    pub strength: f32,
    /// How fast coverage builds per dab (`0..=1`).
    pub flow: f32,
    /// Whether vertices facing away from `facing` are painted.
    pub backfaces: bool,
}

impl Default for PaintSettings {
    fn default() -> Self {
        Self {
            mode: PaintMode::Color,
            color: [1.0; 4],
            erase_color: None,
            channels: [true; 4],
            radius: DEFAULT_RADIUS,
            falloff: Falloff::Smooth,
            spacing: None,
            strength: 1.0,
            flow: 1.0,
            backfaces: false,
        }
    }
}

/// Inserts or removes an entity's [`MeshPaint`]: one paint stroke or one clear.
pub struct MeshPaintCommand {
    /// Target entity (bits).
    pub entity: u64,
    /// The paint before the edit (`None`: unpainted).
    pub before: Option<MeshPaint>,
    /// The paint after the edit (`None`: unpainted).
    pub after: Option<MeshPaint>,
    /// The undo history label.
    pub label: &'static str,
}

impl MeshPaintCommand {
    fn write(&self, world: &mut World, value: Option<&MeshPaint>) {
        let Some(entity) = resolve_entity(world, self.entity) else {
            tracing::warn!(target: "regia_editor", "MeshPaintCommand: entity {} is gone", self.entity);
            return;
        };
        let Ok(mut entry) = world.get_entity_mut(entity) else {
            return;
        };
        match value {
            Some(paint) => {
                entry.insert(paint.clone());
            }
            None => {
                entry.remove::<MeshPaint>();
            }
        }
        sync_mesh_paint(world);
    }
}

impl EditorCommand for MeshPaintCommand {
    fn apply(&mut self, world: &mut World) {
        self.write(world, self.after.as_ref());
    }

    fn revert(&mut self, world: &mut World) {
        self.write(world, self.before.as_ref());
    }

    fn merge(&mut self, next: &dyn EditorCommand) -> bool {
        // Strokes never coalesce: one stroke is one undo step.
        let _ = downcast_to::<MeshPaintCommand>(next);
        false
    }

    fn touched(&self) -> Vec<CommandTouch> {
        vec![CommandTouch::entity(self.entity, Some("MeshPaint".into()))]
    }

    fn description(&self) -> String {
        self.label.to_string()
    }

    fn activity_targets(&self) -> (Vec<u64>, Vec<String>) {
        (vec![self.entity], Vec::new())
    }
}

/// The drawn mesh entities of `owner` in paint-layer order: a mesh source's resolved parts, a
/// greybox primitive's part, or the owner itself when it carries its own [`MeshRenderer`].
#[must_use]
pub fn paint_parts(world: &World, owner: Entity) -> Vec<Entity> {
    if let Some(resolved) = world.get::<ResolvedMesh>(owner)
        && !resolved.parts.is_empty()
    {
        return resolved.parts.clone();
    }
    if let Some(part) = world
        .get::<ResolvedPrimitive>(owner)
        .and_then(|resolved| resolved.part)
    {
        return vec![part];
    }
    if world.get::<MeshRenderer>(owner).is_some() {
        return vec![owner];
    }
    Vec::new()
}

/// The unpainted mesh of a drawn part: the mesh it replaced when painted, else its own.
#[must_use]
pub fn base_mesh(world: &World, part: Entity) -> Option<Arc<CpuMesh>> {
    let renderer = world.get::<MeshRenderer>(part)?;
    match world.get::<PaintedPart>(part) {
        Some(painted) if Arc::ptr_eq(&painted.painted, &renderer.mesh) => Some(Arc::clone(&painted.base)),
        _ => Some(Arc::clone(&renderer.mesh)),
    }
}

/// Brings every drawn part in line with its owner's [`MeshPaint`]: builds a painted copy for
/// parts whose paint changed or whose mesh was re-resolved, and restores the base mesh on parts
/// whose owner lost its paint. Returns how many parts changed. A settled world costs one query
/// over painted entities and one over painted parts.
pub fn sync_mesh_paint(world: &mut World) -> usize {
    let _span = tracing::info_span!(target: "regia_editor", "sync_mesh_paint").entered();
    let owners: Vec<(Entity, Tick)> = world
        .query::<(Entity, Ref<MeshPaint>)>()
        .iter(world)
        .map(|(entity, paint)| (entity, paint.last_changed()))
        .collect();
    let mut changed = 0usize;
    for (owner, tick) in owners {
        for (index, part) in paint_parts(world, owner).into_iter().enumerate() {
            let Some(renderer) = world.get::<MeshRenderer>(part) else {
                continue;
            };
            let current = world.get::<PaintedPart>(part);
            let drawn_is_ours = current.is_some_and(|p| Arc::ptr_eq(&p.painted, &renderer.mesh));
            if drawn_is_ours && current.is_some_and(|p| p.tick == tick) {
                continue;
            }
            let base = match current {
                Some(p) if drawn_is_ours => Arc::clone(&p.base),
                _ => Arc::clone(&renderer.mesh),
            };
            let painted = world
                .get::<MeshPaint>(owner)
                .and_then(|paint| paint.parts.get(index))
                .and_then(|layer| apply_paint(&base, layer))
                .map_or_else(|| Arc::clone(&base), Arc::new);
            if let Ok(mut entry) = world.get_entity_mut(part) {
                if let Some(mut renderer) = entry.get_mut::<MeshRenderer>() {
                    renderer.mesh = Arc::clone(&painted);
                }
                entry.insert(PaintedPart { base, painted, tick });
            }
            changed += 1;
        }
    }
    let orphans: Vec<(Entity, Arc<CpuMesh>, Arc<CpuMesh>)> = world
        .query::<(Entity, &PaintedPart)>()
        .iter(world)
        .filter(|(part, _)| world.get::<MeshPaint>(pick_owner(world, *part)).is_none())
        .map(|(part, painted)| (part, Arc::clone(&painted.base), Arc::clone(&painted.painted)))
        .collect();
    for (part, base, painted) in orphans {
        if let Ok(mut entry) = world.get_entity_mut(part) {
            if let Some(mut renderer) = entry.get_mut::<MeshRenderer>()
                && Arc::ptr_eq(&renderer.mesh, &painted)
            {
                renderer.mesh = base;
            }
            entry.remove::<PaintedPart>();
        }
        changed += 1;
    }
    if changed > 0 {
        // A later edit in this same tick would carry the tick just recorded and look unchanged.
        world.increment_change_tick();
    }
    changed
}

/// The memory a placed mesh's paint costs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PaintMemory {
    /// Bytes of saved vertex colors (four per painted vertex).
    pub paint_bytes: usize,
    /// Bytes of the per-instance painted mesh copies the editor draws.
    pub mesh_bytes: usize,
}

impl PaintMemory {
    /// Saved paint plus drawn copies.
    #[must_use]
    pub fn total(self) -> usize {
        self.paint_bytes + self.mesh_bytes
    }
}

fn mesh_bytes(mesh: &CpuMesh) -> usize {
    mesh.vertices.len() * std::mem::size_of::<LabVertex>() + mesh.indices.len() * std::mem::size_of::<u32>()
}

/// The extra memory `owner`'s paint uses: the saved colors and the painted copies drawn in
/// place of the shared meshes.
#[must_use]
pub fn paint_memory(world: &World, owner: Entity) -> PaintMemory {
    let paint_bytes = world.get::<MeshPaint>(owner).map_or(0, MeshPaint::paint_bytes);
    let mesh_bytes = paint_parts(world, owner)
        .into_iter()
        .filter_map(|part| world.get::<PaintedPart>(part))
        .filter(|painted| !Arc::ptr_eq(&painted.base, &painted.painted))
        .map(|painted| mesh_bytes(&painted.painted))
        .sum();
    PaintMemory {
        paint_bytes,
        mesh_bytes,
    }
}

/// One part's vertices in world space, for a stroke.
struct PartGeometry {
    base: Arc<CpuMesh>,
    positions: Vec<Vec3>,
    normals: Vec<Vec3>,
    start: Vec<[f32; 4]>,
}

fn part_geometry(world: &World, part: Entity, layer: Option<&MeshPaintPart>) -> Option<PartGeometry> {
    let base = base_mesh(world, part)?;
    let matrix = world_matrix(world, part).unwrap_or(Mat4::IDENTITY);
    let linear = Mat3::from_mat4(matrix);
    let normal_matrix = if linear.determinant().abs() > 1e-12 {
        linear.inverse().transpose()
    } else {
        linear
    };
    let positions = base
        .vertices
        .iter()
        .map(|v| matrix.transform_point3(Vec3::from_array(v.position)))
        .collect();
    let normals = base
        .vertices
        .iter()
        .map(|v| (normal_matrix * Vec3::from_array(v.normal)).normalize_or_zero())
        .collect();
    let start = match layer {
        Some(layer) if layer.fits(&base) => layer.colors.iter().map(|&c| unpack_rgba8(c)).collect(),
        _ => base.vertices.iter().map(|v| v.color).collect(),
    };
    Some(PartGeometry {
        base,
        positions,
        normals,
        start,
    })
}

fn cell_of(position: Vec3, cell: f32) -> (i32, i32, i32) {
    let c = (position / cell).floor();
    (c.x as i32, c.y as i32, c.z as i32)
}

/// Per-vertex stroke coverage for one part: each dab adds `(1 - c) * weight`.
fn coverage(
    geometry: &PartGeometry,
    dabs: &[mesh_brush::Dab],
    facing: Option<Vec3>,
    backfaces: bool,
) -> Vec<f32> {
    let mut out = vec![0.0f32; geometry.positions.len()];
    let cell = dabs
        .iter()
        .map(|dab| dab.radius)
        .filter(|r| r.is_finite() && *r > 0.0)
        .fold(0.0f32, f32::max);
    if cell <= 0.0 {
        return out;
    }
    let mut grid: HashMap<(i32, i32, i32), Vec<u32>> = HashMap::new();
    for (index, position) in geometry.positions.iter().enumerate() {
        if !position.is_finite() {
            continue;
        }
        if let (Some(view), false) = (facing, backfaces)
            && geometry.normals[index].dot(-view) <= 0.0
        {
            continue;
        }
        grid.entry(cell_of(*position, cell))
            .or_default()
            .push(u32::try_from(index).unwrap_or(u32::MAX));
    }
    for dab in dabs {
        if !dab.radius.is_finite() || dab.radius <= 0.0 {
            continue;
        }
        let (cx, cy, cz) = cell_of(dab.position, cell);
        for dx in -1..=1 {
            for dy in -1..=1 {
                for dz in -1..=1 {
                    let Some(cell_entries) = grid.get(&(cx + dx, cy + dy, cz + dz)) else {
                        continue;
                    };
                    for &index in cell_entries {
                        let index = index as usize;
                        let weight = dab.weight(geometry.positions[index].distance(dab.position));
                        if weight > 0.0 {
                            out[index] += (1.0 - out[index]) * weight.min(1.0);
                        }
                    }
                }
            }
        }
    }
    out
}

fn lerp4(from: [f32; 4], to: [f32; 4], t: f32, mask: [bool; 4]) -> [f32; 4] {
    std::array::from_fn(|i| {
        if mask[i] {
            from[i] + (to[i] - from[i]) * t
        } else {
            from[i]
        }
    })
}

/// Normalizes the first `layers` channels to sum to one (all weight on layer 0 when they sum to
/// zero).
fn normalized_weights(color: [f32; 4], layers: usize) -> [f32; 4] {
    let sum: f32 = color[..layers].iter().map(|c| c.max(0.0)).sum();
    std::array::from_fn(|i| {
        if i >= layers {
            color[i]
        } else if sum > 1e-6 {
            color[i].max(0.0) / sum
        } else if i == 0 {
            1.0
        } else {
            0.0
        }
    })
}

/// Packs weights so the first `layers` bytes sum to exactly 255: rounding error goes to the
/// painted layer, or the largest weight when that cannot absorb it.
fn pack_weights(color: [f32; 4], layers: usize, layer: usize) -> u32 {
    let mut bytes: [i32; 4] = std::array::from_fn(|i| (color[i].clamp(0.0, 1.0) * 255.0).round() as i32);
    let error = 255 - bytes[..layers].iter().sum::<i32>();
    let fixed = (bytes[layer] + error).clamp(0, 255);
    let mut rest = error - (fixed - bytes[layer]);
    bytes[layer] = fixed;
    while rest != 0 {
        let Some(target) = (0..layers)
            .filter(|&i| i != layer)
            .max_by_key(|&i| bytes[i] * -rest.signum())
        else {
            break;
        };
        let moved = (bytes[target] + rest).clamp(0, 255);
        rest -= moved - bytes[target];
        if moved == bytes[target] {
            break;
        }
        bytes[target] = moved;
    }
    bytes
        .iter()
        .enumerate()
        .fold(0u32, |packed, (i, b)| packed | ((*b as u32) << (i * 8)))
}

/// The layer a stroke leaves on one part, or `None` when the stroke touched no vertex.
fn paint_part(geometry: &PartGeometry, cover: &[f32], settings: &PaintSettings) -> Option<MeshPaintPart> {
    if cover.iter().all(|c| *c <= 0.0) {
        return None;
    }
    let colors = geometry
        .start
        .iter()
        .zip(cover)
        .zip(&geometry.base.vertices)
        .map(|((&start, &c), vertex)| {
            let t = (c * settings.strength).clamp(0.0, 1.0);
            match settings.mode {
                PaintMode::Color if t > 0.0 => pack_rgba8(lerp4(start, settings.color, t, settings.channels)),
                PaintMode::Erase if t > 0.0 => {
                    let target = settings.erase_color.unwrap_or(vertex.color);
                    pack_rgba8(lerp4(start, target, t, settings.channels))
                }
                PaintMode::Weight { layer, layers } if t > 0.0 => {
                    let start = normalized_weights(start, layers);
                    let target: [f32; 4] = std::array::from_fn(|i| {
                        if i >= layers {
                            start[i]
                        } else if i == layer {
                            1.0
                        } else {
                            0.0
                        }
                    });
                    let mask = std::array::from_fn(|i| i < layers);
                    pack_weights(lerp4(start, target, t, mask), layers, layer)
                }
                _ => pack_rgba8(start),
            }
        })
        .collect();
    Some(MeshPaintPart {
        vertex_count: u32::try_from(geometry.base.vertices.len()).unwrap_or(u32::MAX),
        colors,
    })
}

/// Paints one stroke of `dabs` (world space) onto `owner`'s drawn parts and returns the paint
/// the entity would have afterward, or `None` when no vertex changed. `facing` is the view
/// direction used to skip back-facing vertices when `settings.backfaces` is off.
#[must_use]
pub fn paint_stroke(
    world: &World,
    owner: Entity,
    dabs: &[mesh_brush::Dab],
    facing: Option<Vec3>,
    settings: &PaintSettings,
) -> Option<MeshPaint> {
    let _span = tracing::info_span!(target: "regia_editor", "mesh_paint_stroke", dabs = dabs.len()).entered();
    let before = world.get::<MeshPaint>(owner);
    let parts = paint_parts(world, owner);
    let mut after = MeshPaint {
        parts: Vec::with_capacity(parts.len()),
    };
    for (index, part) in parts.iter().enumerate() {
        let previous = before.and_then(|paint| paint.parts.get(index));
        let painted = part_geometry(world, *part, previous).and_then(|geometry| {
            let cover = coverage(&geometry, dabs, facing, settings.backfaces);
            paint_part(&geometry, &cover, settings)
        });
        after
            .parts
            .push(painted.or_else(|| previous.cloned()).unwrap_or_default());
    }
    while after.parts.last().is_some_and(|part| part.colors.is_empty()) {
        after.parts.pop();
    }
    let unchanged = match before {
        Some(before) => *before == after,
        None => after.parts.is_empty(),
    };
    (!unchanged).then_some(after)
}

fn refused(reason: &str, message: impl Into<String>, hint: impl Into<String>) -> RpcError {
    RpcError::new(INVALID_PARAMS, reason, message, hint)
}

fn target_entity(world: &World, params: &Value) -> Result<Entity, RpcError> {
    let entity = if params.get("entity").is_some() {
        crate::undo_agent::live_entity(world, params, "entity")?
    } else {
        world
            .get_resource::<Selection>()
            .and_then(Selection::primary)
            .ok_or_else(|| {
                refused(
                    "mesh_paint_no_entity",
                    "name `entity` or select a placed mesh",
                    "editor.select",
                )
            })?
    };
    Ok(pick_owner(world, entity))
}

fn color_param(params: &Value, key: &str) -> Result<Option<[f32; 4]>, RpcError> {
    let Some(value) = params.get(key).filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let bad = || {
        RpcError::invalid_params(format!(
            "`{key}` must be [r, g, b] or [r, g, b, a] in 0..=1 (linear)"
        ))
    };
    let list = value
        .as_array()
        .filter(|l| l.len() == 3 || l.len() == 4)
        .ok_or_else(bad)?;
    let mut color = [1.0f32; 4];
    for (slot, v) in color.iter_mut().zip(list) {
        *slot = v
            .as_f64()
            .map(|f| f as f32)
            .filter(|f| (0.0..=1.0).contains(f))
            .ok_or_else(bad)?;
    }
    Ok(Some(color))
}

/// The optional `direction` of a world-space stroke, normalized.
fn direction_param(params: &Value) -> Result<Option<Vec3>, RpcError> {
    let Some(value) = params.get("direction").filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let bad = || RpcError::invalid_params("`direction` must be a finite nonzero [x, y, z]");
    let list = value.as_array().filter(|l| l.len() == 3).ok_or_else(bad)?;
    let mut direction = [0.0f32; 3];
    for (slot, v) in direction.iter_mut().zip(list) {
        *slot = v
            .as_f64()
            .map(|f| f as f32)
            .filter(|f| f.is_finite())
            .ok_or_else(bad)?;
    }
    Vec3::from_array(direction)
        .try_normalize()
        .map(Some)
        .ok_or_else(bad)
}

fn unit_param(params: &Value, key: &str) -> Result<Option<f32>, RpcError> {
    match opt_f32(params, key)? {
        Some(v) if !(0.0..=1.0).contains(&v) => Err(refused(
            "mesh_paint_bad_settings",
            format!("`{key}` must be in 0..=1"),
            "pass a fraction",
        )),
        other => Ok(other),
    }
}

fn index_param(params: &Value, key: &str) -> Result<Option<usize>, RpcError> {
    match params.get(key).filter(|v| !v.is_null()) {
        None => Ok(None),
        Some(v) => v
            .as_u64()
            .and_then(|n| usize::try_from(n).ok())
            .map(Some)
            .ok_or_else(|| RpcError::invalid_params(format!("`{key}` must be a nonnegative integer"))),
    }
}

/// Reads stroke settings from an RPC's params over [`PaintSettings::default`].
fn settings_from(params: &Value) -> Result<PaintSettings, RpcError> {
    let mut settings = PaintSettings::default();
    if let Some(color) = color_param(params, "color")? {
        settings.color = color;
    }
    settings.erase_color = color_param(params, "erase_color")?;
    if let Some(channels) = params.get("channels").filter(|v| !v.is_null()) {
        let text = channels
            .as_str()
            .filter(|t| !t.is_empty() && t.chars().all(|c| "rgbaRGBA".contains(c)))
            .ok_or_else(|| {
                refused(
                    "mesh_paint_bad_settings",
                    "`channels` must name some of r, g, b, a (for example \"rgb\")",
                    "pass \"rgba\" for all channels",
                )
            })?
            .to_ascii_lowercase();
        settings.channels = ['r', 'g', 'b', 'a'].map(|c| text.contains(c));
    }
    let layers = index_param(params, "layers")?.unwrap_or(4);
    let layer = index_param(params, "layer")?.unwrap_or(0);
    settings.mode = match params.get("mode").and_then(Value::as_str).unwrap_or("color") {
        "color" => PaintMode::Color,
        "erase" => PaintMode::Erase,
        "weight" => {
            if !(2..=4).contains(&layers) || layer >= layers {
                return Err(refused(
                    "mesh_paint_bad_settings",
                    format!(
                        "weight painting needs `layers` in 2..=4 and `layer` below it (got layer {layer} of {layers})"
                    ),
                    "for example layers 3, layer 0..=2",
                ));
            }
            PaintMode::Weight { layer, layers }
        }
        other => {
            return Err(refused(
                "mesh_paint_bad_settings",
                format!("unknown `mode` `{other}`"),
                "color, erase or weight",
            ));
        }
    };
    if opt_bool(params, "swap")?.unwrap_or(false) {
        // Swap exchanges the paint and erase colors: a color stroke paints the erase color
        // (or the mesh's own colors when none is set) and an erase stroke paints the paint color.
        if let Some(erase) = settings.erase_color {
            settings.erase_color = Some(settings.color);
            settings.color = erase;
        } else {
            settings.mode = match settings.mode {
                PaintMode::Color => PaintMode::Erase,
                PaintMode::Erase => PaintMode::Color,
                weight => weight,
            };
        }
    }
    if let Some(radius) = opt_f32(params, "radius")? {
        if !(radius > 0.0 && radius <= MAX_RADIUS) {
            return Err(refused(
                "mesh_paint_bad_settings",
                format!("`radius` must be in (0, {MAX_RADIUS}] meters"),
                "pass a brush radius in meters",
            ));
        }
        settings.radius = radius;
    }
    if let Some(name) = params.get("falloff").and_then(Value::as_str) {
        settings.falloff = match name {
            "linear" => Falloff::Linear,
            "smooth" => Falloff::Smooth,
            "hard" => Falloff::Hard,
            other => {
                return Err(refused(
                    "mesh_paint_bad_settings",
                    format!("unknown `falloff` `{other}`"),
                    "linear, smooth or hard",
                ));
            }
        };
    }
    settings.spacing = opt_f32(params, "spacing")?;
    settings.strength = unit_param(params, "strength")?.unwrap_or(settings.strength);
    settings.flow = unit_param(params, "flow")?.unwrap_or(settings.flow);
    settings.backfaces = opt_bool(params, "backfaces")?.unwrap_or(false);
    Ok(settings)
}

fn stroke_error(error: StrokeError) -> RpcError {
    refused(
        "mesh_paint_bad_stroke",
        error.to_string(),
        "check points, pressures, radius and spacing",
    )
}

fn refresh(world: &mut World) {
    regia_scene::prelude::propagate_transforms(world);
    crate::mesh_source::resolve_mesh_sources(world);
}

fn memory_json(memory: PaintMemory) -> Value {
    json!({
        "paint_bytes": memory.paint_bytes,
        "mesh_bytes": memory.mesh_bytes,
        "total_bytes": memory.total(),
    })
}

/// `editor.mesh_paint_stroke`.
fn mesh_paint_stroke_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let _span = tracing::info_span!(target: "regia_editor", "mesh_paint_stroke_rpc").entered();
    let settings = settings_from(params)?;
    let owner = target_entity(world, params)?;
    refresh(world);
    if paint_parts(world, owner).is_empty() {
        return Err(refused(
            "mesh_paint_no_mesh",
            "the entity draws no mesh to paint",
            "select a placed mesh (MeshSource, greybox primitive or MeshRenderer)",
        ));
    }
    let pressures = match params.get("pressures").filter(|v| !v.is_null()) {
        None => None,
        Some(list) => {
            let items = list.as_array().ok_or_else(|| {
                RpcError::invalid_params("`pressures` must be an array of numbers in 0..=1")
            })?;
            if items.len() > mesh_brush::MAX_STROKE_POINTS {
                return Err(stroke_error(StrokeError::PointLimit));
            }
            Some(
                items
                    .iter()
                    .map(|v| {
                        v.as_f64()
                            .map(|f| f as f32)
                            .filter(|p| (0.0..=1.0).contains(p))
                            .ok_or(StrokeError::Pressure)
                    })
                    .collect::<Result<Vec<f32>, _>>()
                    .map_err(stroke_error)?,
            )
        }
    };
    let mut stroke = Stroke::default();
    let mut misses = 0usize;
    let facing = match (params.get("pixels").is_some(), params.get("points").is_some()) {
        (true, false) => {
            let pixels = mesh_brush::rpc_points::<2>(params, "pixels", stroke_error)?;
            let (view, size) = crate::handles::pane_view(world, params)?;
            let cull = if settings.backfaces {
                crate::picking::FaceCull::None
            } else {
                crate::picking::FaceCull::Back
            };
            let mut directions = Vec3::ZERO;
            let world_ref: &World = world;
            let hits: Vec<Option<(Vec3, Vec3)>> =
                mesh_brush::pick_path(&view, size, &pixels, |ray: BrushRay| {
                    ray.pick_drawn(world_ref, cull, &|e| pick_owner(world_ref, e) == owner)
                        .map(|hit| (hit.position, ray.parts().1))
                })
                .collect();
            for (index, hit) in hits.into_iter().enumerate() {
                match hit {
                    Some((position, direction)) => {
                        directions += direction;
                        let pressure = pressures
                            .as_ref()
                            .and_then(|p| p.get(index))
                            .copied()
                            .unwrap_or(1.0);
                        stroke.push(position, pressure).map_err(stroke_error)?;
                    }
                    None => {
                        misses += 1;
                        stroke.break_segment();
                    }
                }
            }
            directions.try_normalize()
        }
        (false, true) => {
            let points = mesh_brush::rpc_points::<3>(params, "points", stroke_error)?;
            for (index, point) in points.iter().enumerate() {
                let pressure = pressures
                    .as_ref()
                    .and_then(|p| p.get(index))
                    .copied()
                    .unwrap_or(1.0);
                stroke
                    .push(Vec3::from_array(*point), pressure)
                    .map_err(stroke_error)?;
            }
            direction_param(params)?
        }
        _ => {
            return Err(refused(
                "mesh_paint_bad_stroke",
                "pass exactly one of `pixels` (pane pixels) or `points` (world positions)",
                "pixels: [[x, y], ...] with view/width/height, or points: [[x, y, z], ...]",
            ));
        }
    };
    let mut result = json!({
        "entity": owner.to_bits(),
        "hits": stroke.len(),
        "misses": misses,
        "dabs": 0,
        "changed": false,
    });
    if !stroke.is_empty() {
        let brush = Brush::new(settings.radius, settings.falloff, settings.spacing, settings.flow)
            .map_err(stroke_error)?;
        let stroke_settings = crate::brush_stroke::settings_for(world, crate::brush_stroke::BRUSH_MESH);
        let dabs = stroke.dabs_with(brush, stroke_settings).map_err(stroke_error)?;
        result["dabs"] = json!(dabs.len());
        if let Some(after) = paint_stroke(world, owner, &dabs, facing, &settings) {
            let command = MeshPaintCommand {
                entity: owner.to_bits(),
                before: world.get::<MeshPaint>(owner).cloned(),
                after: Some(after),
                label: "Mesh paint stroke",
            };
            mesh_brush::commit_stroke(world, command);
            result["changed"] = json!(true);
        }
    }
    result["memory"] = memory_json(paint_memory(world, owner));
    result["undo_depth"] = json!(
        world
            .get_resource::<crate::command::UndoStack>()
            .map_or(0, crate::command::UndoStack::undo_depth)
    );
    Ok(result)
}

/// `editor.mesh_paint_state`.
fn mesh_paint_state_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let owner = target_entity(world, params)?;
    refresh(world);
    let paint = world.get::<MeshPaint>(owner);
    let sample: Vec<usize> = match params.get("vertices").filter(|v| !v.is_null()) {
        None => Vec::new(),
        Some(list) => list
            .as_array()
            .filter(|l| l.len() <= 256)
            .ok_or_else(|| {
                RpcError::invalid_params("`vertices` must be an array of at most 256 vertex indices")
            })?
            .iter()
            .map(|v| v.as_u64().and_then(|n| usize::try_from(n).ok()))
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| RpcError::invalid_params("`vertices` must hold nonnegative integers"))?,
    };
    let parts: Vec<Value> = paint_parts(world, owner)
        .into_iter()
        .enumerate()
        .map(|(index, part)| {
            let base = base_mesh(world, part);
            let layer = paint.and_then(|p| p.parts.get(index));
            let drawn = world.get::<MeshRenderer>(part).map(|r| Arc::clone(&r.mesh));
            let colors: Vec<Value> = sample
                .iter()
                .map(|&v| {
                    drawn
                        .as_ref()
                        .and_then(|mesh| mesh.vertices.get(v))
                        .map_or(Value::Null, |vertex| json!(vertex.color))
                })
                .collect();
            json!({
                "part": index,
                "entity": part.to_bits(),
                "vertex_count": base.as_ref().map_or(0, |m| m.vertices.len()),
                "painted": layer.zip(base.as_ref()).is_some_and(|(l, m)| l.fits(m)),
                "stale": layer.zip(base.as_ref()).is_some_and(|(l, m)| l.is_stale(m)),
                "paint_bytes": layer.map_or(0, |l| l.colors.len() * 4),
                "colors": colors,
            })
        })
        .collect();
    Ok(json!({
        "entity": owner.to_bits(),
        "has_paint": paint.is_some(),
        "parts": parts,
        "memory": memory_json(paint_memory(world, owner)),
    }))
}

/// `editor.mesh_paint_clear`.
fn mesh_paint_clear_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let owner = target_entity(world, params)?;
    let Some(before) = world.get::<MeshPaint>(owner).cloned() else {
        return Err(refused(
            "mesh_paint_none",
            "the entity has no vertex paint",
            "editor.mesh_paint_state reports has_paint",
        ));
    };
    let command = MeshPaintCommand {
        entity: owner.to_bits(),
        before: Some(before),
        after: None,
        label: "Clear mesh paint",
    };
    mesh_brush::commit_stroke(world, command);
    refresh(world);
    Ok(
        json!({ "entity": owner.to_bits(), "cleared": true, "memory": memory_json(paint_memory(world, owner)) }),
    )
}

const ENTITY_PARAM: ParamSchema = ParamSchema {
    name: "entity",
    kind: "number",
    required: false,
    description: "The placed mesh (or one of its parts). Default: the primary selection.",
};

/// The mesh-paint agent methods.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![
        (
            MethodSchema {
                name: "editor.mesh_paint_stroke",
                tool: "mesh_paint_stroke",
                description: "Vertex-paints one stroke onto a placed mesh: color on chosen channels, erase back to the mesh's own colors (or erase_color), or a blend weight that keeps 2-4 channels summing to one. The paint is saved per instance (MeshPaint) and the stroke is one undo step; a stroke that changes nothing adds no step.",
                params: &[
                    ENTITY_PARAM,
                    ParamSchema {
                        name: "pixels",
                        kind: "array",
                        required: false,
                        description: "Ordered pane pixels [[x, y], ...] picked onto the mesh (front faces only unless backfaces). Pass this or points.",
                    },
                    ParamSchema {
                        name: "points",
                        kind: "array",
                        required: false,
                        description: "Ordered world-space brush centers [[x, y, z], ...]. Pass this or pixels.",
                    },
                    ParamSchema {
                        name: "pressures",
                        kind: "array",
                        required: false,
                        description: "Pen pressure 0..=1 per input point (default 1).",
                    },
                    ParamSchema {
                        name: "direction",
                        kind: "array",
                        required: false,
                        description: "With points: the view direction [x, y, z] used to skip back-facing vertices.",
                    },
                    ParamSchema {
                        name: "mode",
                        kind: "string",
                        required: false,
                        description: "color (default), erase or weight.",
                    },
                    ParamSchema {
                        name: "color",
                        kind: "array",
                        required: false,
                        description: "Paint color [r, g, b(, a)] linear 0..=1. Default white.",
                    },
                    ParamSchema {
                        name: "erase_color",
                        kind: "array",
                        required: false,
                        description: "Erase color [r, g, b(, a)]. Default: the mesh's own vertex colors.",
                    },
                    ParamSchema {
                        name: "swap",
                        kind: "boolean",
                        required: false,
                        description: "Exchange the paint and erase colors for this stroke.",
                    },
                    ParamSchema {
                        name: "channels",
                        kind: "string",
                        required: false,
                        description: "Channels a color or erase stroke writes, some of \"rgba\" (default all).",
                    },
                    ParamSchema {
                        name: "layer",
                        kind: "number",
                        required: false,
                        description: "Weight mode: the channel index to paint (default 0).",
                    },
                    ParamSchema {
                        name: "layers",
                        kind: "number",
                        required: false,
                        description: "Weight mode: how many channels hold weights, 2..=4 (default 4).",
                    },
                    ParamSchema {
                        name: "radius",
                        kind: "number",
                        required: false,
                        description: "Brush radius in meters (default 0.25).",
                    },
                    ParamSchema {
                        name: "falloff",
                        kind: "string",
                        required: false,
                        description: "linear, smooth (default) or hard.",
                    },
                    ParamSchema {
                        name: "spacing",
                        kind: "number",
                        required: false,
                        description: "Dab spacing in meters (default a quarter of the radius; 0 dabs only at the points).",
                    },
                    ParamSchema {
                        name: "strength",
                        kind: "number",
                        required: false,
                        description: "How far one stroke moves a vertex toward the target, 0..=1 (default 1).",
                    },
                    ParamSchema {
                        name: "flow",
                        kind: "number",
                        required: false,
                        description: "How fast coverage builds per dab, 0..=1 (default 1).",
                    },
                    ParamSchema {
                        name: "backfaces",
                        kind: "boolean",
                        required: false,
                        description: "Also paint faces turned away from the view (default false).",
                    },
                    ParamSchema {
                        name: "view",
                        kind: "string",
                        required: false,
                        description: "With pixels: pane camera perspective (default), top, front or side.",
                    },
                    ParamSchema {
                        name: "width",
                        kind: "number",
                        required: false,
                        description: "With pixels: pane width in pixels. Default 640.",
                    },
                    ParamSchema {
                        name: "height",
                        kind: "number",
                        required: false,
                        description: "With pixels: pane height in pixels. Default 480.",
                    },
                ],
                result: "{ entity, hits, misses, dabs, changed, undo_depth, memory: { paint_bytes, mesh_bytes, total_bytes } }",
                mutating: true,
                permission: Permission::EditScene,
            },
            mesh_paint_stroke_method as Handler,
        ),
        (
            MethodSchema {
                name: "editor.mesh_paint_state",
                tool: "mesh_paint_state",
                description: "Reads a placed mesh's vertex paint: per part whether it is painted or stale (the mesh changed vertex count), the saved bytes, drawn vertex colors at chosen indices, and the extra memory the paint uses.",
                params: &[
                    ENTITY_PARAM,
                    ParamSchema {
                        name: "vertices",
                        kind: "array",
                        required: false,
                        description: "Vertex indices (at most 256) whose drawn colors each part reports.",
                    },
                ],
                result: "{ entity, has_paint, parts: [{ part, entity, vertex_count, painted, stale, paint_bytes, colors }], memory: { paint_bytes, mesh_bytes, total_bytes } }",
                mutating: false,
                permission: Permission::Read,
            },
            mesh_paint_state_method as Handler,
        ),
        (
            MethodSchema {
                name: "editor.mesh_paint_clear",
                tool: "mesh_paint_clear",
                description: "Removes a placed mesh's vertex paint so it draws the mesh's own colors again (one undo step).",
                params: &[ENTITY_PARAM],
                result: "{ entity, cleared, memory }",
                mutating: true,
                permission: Permission::EditScene,
            },
            mesh_paint_clear_method as Handler,
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    use regia_render::LabMaterial;
    use regia_scene::GlobalTransform;
    use regia_scene::prelude::Transform;

    fn spawn_box(world: &mut World, half: [f32; 3], transform: Transform) -> Entity {
        let (vertices, indices) = regia_render::box_mesh(half);
        world
            .spawn((
                transform,
                GlobalTransform(transform.compute_affine()),
                MeshRenderer::new(
                    Arc::new(CpuMesh { vertices, indices }),
                    Arc::new(LabMaterial::default()),
                ),
            ))
            .id()
    }

    fn test_world() -> World {
        let mut world = World::new();
        world.init_resource::<regia_app::Time>();
        crate::agent_ext::install(&mut world);
        crate::mesh_source::register_level_types(&mut world);
        world
    }

    fn call(world: &mut World, method: &str, params: Value) -> Value {
        let regia_agent::LocalReply::Done(result) = regia_agent::call_local(world, method, params, None)
        else {
            panic!("{method} must reply in the request")
        };
        result.unwrap_or_else(|error| panic!("{method} failed: {error:?}"))
    }

    fn call_err(world: &mut World, method: &str, params: Value) -> RpcError {
        let regia_agent::LocalReply::Done(result) = regia_agent::call_local(world, method, params, None)
        else {
            panic!("{method} must reply in the request")
        };
        result.expect_err("the call is refused")
    }

    fn code(error: RpcError) -> String {
        error
            .data
            .and_then(|data| data["code"].as_str().map(str::to_string))
            .unwrap_or_default()
    }

    fn drawn_colors(world: &World, entity: Entity) -> Vec<[f32; 4]> {
        world
            .get::<MeshRenderer>(entity)
            .expect("test value")
            .mesh
            .vertices
            .iter()
            .map(|v| v.color)
            .collect()
    }

    fn undo_depth(world: &World) -> usize {
        world.resource::<crate::command::UndoStack>().undo_depth()
    }

    #[test]
    fn wld05_mesh_paint_stroke_paints_channels_and_undoes_once() {
        let mut world = test_world();
        let entity = spawn_box(&mut world, [0.5; 3], Transform::IDENTITY);
        let shared = Arc::clone(&world.get::<MeshRenderer>(entity).expect("test value").mesh);
        let (view, size) =
            crate::handles::pane_view(&world, &json!({ "view": "front" })).expect("test value");
        let pixels: Vec<[f32; 2]> = [-0.2f32, 0.0, 0.2]
            .iter()
            .map(|x| {
                view.project(Vec3::new(*x, 0.0, 0.5), size)
                    .expect("test value")
                    .to_array()
            })
            .collect();
        let result = call(
            &mut world,
            "editor.mesh_paint_stroke",
            json!({
                "entity": entity.to_bits(), "view": "front", "pixels": pixels,
                "color": [0.0, 0.0, 0.0, 1.0], "channels": "rg", "radius": 3.0, "falloff": "hard",
            }),
        );
        assert_eq!(result["changed"], true, "{result}");
        assert_eq!(result["hits"], 3);
        assert_eq!(undo_depth(&world), 1, "one stroke is one undo step");
        let colors = drawn_colors(&world, entity);
        let front: Vec<_> = world
            .get::<MeshRenderer>(entity)
            .expect("test value")
            .mesh
            .vertices
            .iter()
            .zip(&colors)
            .filter(|(v, _)| v.normal[2] > 0.5)
            .map(|(_, c)| *c)
            .collect();
        assert_eq!(front.len(), 4);
        assert!(
            front.iter().all(|c| *c == [0.0, 0.0, 1.0, 1.0]),
            "red and green painted, blue kept: {front:?}"
        );
        assert!(
            shared.vertices.iter().all(|v| v.color == [1.0; 4]),
            "the shared mesh is untouched"
        );
        assert!(result["memory"]["paint_bytes"].as_u64().expect("test value") > 0);

        assert_eq!(call(&mut world, "editor.undo", json!({}))["undone"], true);
        assert!(world.get::<MeshPaint>(entity).is_none());
        assert!(Arc::ptr_eq(
            &world.get::<MeshRenderer>(entity).expect("test value").mesh,
            &shared
        ));
        assert_eq!(call(&mut world, "editor.redo", json!({}))["redone"], true);
        assert!(drawn_colors(&world, entity).contains(&[0.0, 0.0, 1.0, 1.0]));

        // Painting the same color again changes nothing and adds no step.
        let again = call(
            &mut world,
            "editor.mesh_paint_stroke",
            json!({
                "entity": entity.to_bits(), "view": "front", "pixels": pixels,
                "color": [0.0, 0.0, 0.0, 1.0], "channels": "rg", "radius": 3.0, "falloff": "hard",
            }),
        );
        assert_eq!(again["changed"], false);
        assert_eq!(undo_depth(&world), 1);
    }

    #[test]
    fn wld05_backfaces_option_limits_the_stroke_to_facing_vertices() {
        let mut world = test_world();
        let entity = spawn_box(&mut world, [0.5; 3], Transform::IDENTITY);
        let stroke = |world: &mut World, backfaces: bool| {
            call(
                world,
                "editor.mesh_paint_stroke",
                json!({
                    "entity": entity.to_bits(), "points": [[0.0, 0.0, 0.5]], "direction": [0.0, 0.0, -1.0],
                    "color": [1.0, 0.0, 0.0, 1.0], "radius": 5.0, "falloff": "hard", "backfaces": backfaces,
                }),
            )
        };
        stroke(&mut world, false);
        let mesh = Arc::clone(&world.get::<MeshRenderer>(entity).expect("test value").mesh);
        for vertex in &mesh.vertices {
            let facing = vertex.normal[2] > 0.5;
            assert_eq!(
                vertex.color == [1.0, 0.0, 0.0, 1.0],
                facing,
                "only front-facing vertices: {vertex:?}"
            );
        }
        stroke(&mut world, true);
        assert!(
            drawn_colors(&world, entity)
                .iter()
                .all(|c| *c == [1.0, 0.0, 0.0, 1.0])
        );
        assert_eq!(undo_depth(&world), 2);
    }

    #[test]
    fn wld05_weight_mode_keeps_weights_summing_to_one_and_erase_restores() {
        let mut world = test_world();
        let entity = spawn_box(&mut world, [0.5; 3], Transform::IDENTITY);
        for (layer, strength) in [(1usize, 0.37f32), (2, 0.61), (0, 0.13)] {
            call(
                &mut world,
                "editor.mesh_paint_stroke",
                json!({
                    "entity": entity.to_bits(), "points": [[0.5, 0.5, 0.5]], "mode": "weight",
                    "layer": layer, "layers": 3, "strength": strength, "radius": 0.9, "flow": 0.7,
                }),
            );
        }
        let paint = world.get::<MeshPaint>(entity).expect("test value").clone();
        let mut blended = 0;
        for color in paint.parts[0].colors.iter().filter(|c| **c != u32::MAX) {
            let bytes = color.to_le_bytes();
            assert_eq!(
                bytes[..3].iter().map(|b| u32::from(*b)).sum::<u32>(),
                255,
                "{bytes:?}"
            );
            if bytes[..3].iter().filter(|b| **b > 0).count() > 1 {
                blended += 1;
            }
        }
        assert!(blended > 0, "some vertices blend several layers");
        assert_eq!(
            code(call_err(
                &mut world,
                "editor.mesh_paint_stroke",
                json!({
                    "entity": entity.to_bits(), "points": [[0.0, 0.0, 0.0]], "mode": "weight", "layer": 3, "layers": 3,
                })
            )),
            "mesh_paint_bad_settings"
        );

        // Erase with no erase color goes back to the mesh's own (white) colors.
        call(
            &mut world,
            "editor.mesh_paint_stroke",
            json!({ "entity": entity.to_bits(), "points": [[0.0, 0.0, 0.0]], "mode": "erase", "radius": 5.0, "falloff": "hard" }),
        );
        assert!(drawn_colors(&world, entity).iter().all(|c| *c == [1.0; 4]));
    }

    #[test]
    fn wld05_mesh_paint_saves_per_instance_and_reapplies_after_a_reload() {
        let mut world = test_world();
        let a = spawn_box(&mut world, [0.5; 3], Transform::IDENTITY);
        let b = spawn_box(
            &mut world,
            [0.5; 3],
            Transform::from_translation(Vec3::new(10.0, 0.0, 0.0)),
        );
        let shared = Arc::clone(&world.get::<MeshRenderer>(a).expect("test value").mesh);
        world.get_mut::<MeshRenderer>(b).expect("test value").mesh = Arc::clone(&shared);
        call(
            &mut world,
            "editor.mesh_paint_stroke",
            json!({ "entity": a.to_bits(), "points": [[0.0, 0.0, 0.0]], "color": [0.0, 1.0, 0.0], "radius": 5.0, "falloff": "hard" }),
        );
        assert!(drawn_colors(&world, a).iter().all(|c| *c == [0.0, 1.0, 0.0, 1.0]));
        assert!(
            drawn_colors(&world, b).iter().all(|c| *c == [1.0; 4]),
            "the other placement is unpainted"
        );

        // The saved component round-trips through reflection, the scene format's path.
        let paint = world.get::<MeshPaint>(a).expect("test value").clone();
        let registry = world.resource::<regia_ecs::reflect::AppTypeRegistry>().clone();
        let text = {
            let registry = registry.read();
            let serializer = regia_ecs::reflect::serde::ReflectSerializer::new(&paint, &registry);
            ron::to_string(&serializer).expect("test value")
        };
        let restored: MeshPaint = {
            use serde::de::DeserializeSeed;
            let registry = registry.read();
            let mut deserializer = ron::Deserializer::from_str(&text).expect("test value");
            let value = regia_ecs::reflect::serde::ReflectDeserializer::new(&registry)
                .deserialize(&mut deserializer)
                .expect("test value");
            <MeshPaint as regia_ecs::reflect::FromReflect>::from_reflect(value.as_ref()).expect("test value")
        };
        assert_eq!(restored, paint);

        // A fresh placement of the shared mesh that loads with paint draws it after a resolve.
        let reloaded = spawn_box(&mut world, [0.5; 3], Transform::IDENTITY);
        world.get_mut::<MeshRenderer>(reloaded).expect("test value").mesh = Arc::clone(&shared);
        world.entity_mut(reloaded).insert(restored);
        crate::mesh_source::resolve_mesh_sources(&mut world);
        assert!(
            drawn_colors(&world, reloaded)
                .iter()
                .all(|c| *c == [0.0, 1.0, 0.0, 1.0])
        );

        // A layer for another topology is stale: reported, not applied.
        world.get_mut::<MeshPaint>(reloaded).expect("test value").parts[0].vertex_count = 7;
        crate::mesh_source::resolve_mesh_sources(&mut world);
        assert!(drawn_colors(&world, reloaded).iter().all(|c| *c == [1.0; 4]));
        let state = call(
            &mut world,
            "editor.mesh_paint_state",
            json!({ "entity": reloaded.to_bits() }),
        );
        assert_eq!(state["parts"][0]["stale"], true, "{state}");
    }

    #[test]
    fn wld05_memory_readout_and_clear() {
        let mut world = test_world();
        let entity = spawn_box(&mut world, [0.5; 3], Transform::IDENTITY);
        let none = call(
            &mut world,
            "editor.mesh_paint_state",
            json!({ "entity": entity.to_bits() }),
        );
        assert_eq!(none["memory"]["total_bytes"], 0);
        assert_eq!(none["has_paint"], false);
        call(
            &mut world,
            "editor.mesh_paint_stroke",
            json!({ "entity": entity.to_bits(), "points": [[0.0, 0.0, 0.0]], "color": [0.2, 0.4, 0.6], "radius": 5.0 }),
        );
        let state = call(
            &mut world,
            "editor.mesh_paint_state",
            json!({ "entity": entity.to_bits(), "vertices": [0] }),
        );
        let vertices = world
            .get::<MeshRenderer>(entity)
            .expect("test value")
            .mesh
            .vertices
            .len();
        let indices = world
            .get::<MeshRenderer>(entity)
            .expect("test value")
            .mesh
            .indices
            .len();
        assert_eq!(state["memory"]["paint_bytes"], vertices * 4);
        assert_eq!(
            state["memory"]["mesh_bytes"],
            vertices * std::mem::size_of::<LabVertex>() + indices * 4
        );
        assert_eq!(state["parts"][0]["painted"], true);
        assert_eq!(state["parts"][0]["colors"].as_array().map(Vec::len), Some(1));

        let cleared = call(
            &mut world,
            "editor.mesh_paint_clear",
            json!({ "entity": entity.to_bits() }),
        );
        assert_eq!(cleared["memory"]["total_bytes"], 0);
        assert_eq!(undo_depth(&world), 2);
        assert!(world.get::<PaintedPart>(entity).is_none());
        assert_eq!(
            code(call_err(
                &mut world,
                "editor.mesh_paint_clear",
                json!({ "entity": entity.to_bits() })
            )),
            "mesh_paint_none"
        );
        assert_eq!(
            code(call_err(
                &mut world,
                "editor.mesh_paint_stroke",
                json!({ "entity": entity.to_bits() })
            )),
            "mesh_paint_bad_stroke"
        );
    }

    #[test]
    fn wld05_swap_exchanges_paint_and_erase_colors() {
        let mut world = test_world();
        let entity = spawn_box(&mut world, [0.5; 3], Transform::IDENTITY);

        // Color mode with swap and an explicit erase color paints the erase color.
        call(
            &mut world,
            "editor.mesh_paint_stroke",
            json!({
                "entity": entity.to_bits(), "points": [[0.0, 0.0, 0.0]],
                "mode": "color", "color": [1.0, 0.0, 0.0, 1.0], "erase_color": [0.0, 0.0, 1.0, 1.0],
                "swap": true, "radius": 5.0, "falloff": "hard",
            }),
        );
        assert!(
            drawn_colors(&world, entity)
                .iter()
                .all(|c| *c == [0.0, 0.0, 1.0, 1.0])
        );

        // Erase mode with swap and an explicit erase color paints the paint color.
        call(
            &mut world,
            "editor.mesh_paint_stroke",
            json!({
                "entity": entity.to_bits(), "points": [[0.0, 0.0, 0.0]],
                "mode": "erase", "color": [1.0, 0.0, 0.0, 1.0], "erase_color": [0.0, 0.0, 1.0, 1.0],
                "swap": true, "radius": 5.0, "falloff": "hard",
            }),
        );
        assert!(
            drawn_colors(&world, entity)
                .iter()
                .all(|c| *c == [1.0, 0.0, 0.0, 1.0])
        );

        // Color mode with swap and no erase color restores the mesh's own (white) vertex colors.
        call(
            &mut world,
            "editor.mesh_paint_stroke",
            json!({
                "entity": entity.to_bits(), "points": [[0.0, 0.0, 0.0]],
                "mode": "color", "color": [0.0, 1.0, 0.0, 1.0],
                "swap": true, "radius": 5.0, "falloff": "hard",
            }),
        );
        assert!(drawn_colors(&world, entity).iter().all(|c| *c == [1.0; 4]));

        // Erase mode with swap and no erase color paints the paint color.
        call(
            &mut world,
            "editor.mesh_paint_stroke",
            json!({
                "entity": entity.to_bits(), "points": [[0.0, 0.0, 0.0]],
                "mode": "erase", "color": [0.0, 1.0, 0.0, 1.0],
                "swap": true, "radius": 5.0, "falloff": "hard",
            }),
        );
        assert!(
            drawn_colors(&world, entity)
                .iter()
                .all(|c| *c == [0.0, 1.0, 0.0, 1.0])
        );
    }

    #[test]
    fn wld05_flow_builds_up_without_exceeding_strength_cap() {
        let mut world = test_world();
        let entity = spawn_box(&mut world, [0.5; 3], Transform::IDENTITY);
        // Repeated overlapping dabs at low flow build coverage toward 1, capped by strength=0.5.
        let points: Vec<[f32; 3]> = (0..20).map(|_| [0.0, 0.0, 0.0]).collect();
        call(
            &mut world,
            "editor.mesh_paint_stroke",
            json!({
                "entity": entity.to_bits(), "points": points,
                "color": [0.0, 0.0, 0.0, 1.0], "channels": "r",
                "radius": 5.0, "falloff": "hard", "spacing": 0.0,
                "strength": 0.5, "flow": 0.25,
            }),
        );
        for color in drawn_colors(&world, entity) {
            assert!(
                (color[0] - 0.5).abs() <= 2.0 / 255.0,
                "red must approach 0.5 and never overshoot: {color:?}"
            );
            assert!(
                color[0] >= 0.5 - 1.0 / 255.0,
                "cannot overshoot strength cap: {color:?}"
            );
        }
    }

    #[test]
    fn wld05_packed_weights_always_sum_to_255() {
        for layers in 2..=4 {
            for layer in 0..layers {
                for t in [0.0f32, 0.1, 0.333, 0.5, 0.77, 1.0] {
                    let mut color = [0.0f32; 4];
                    for (i, c) in color.iter_mut().enumerate().take(layers) {
                        *c = if i == layer {
                            t
                        } else {
                            (1.0 - t) / (layers - 1) as f32
                        };
                    }
                    let packed = pack_weights(color, layers, layer).to_le_bytes();
                    assert_eq!(
                        packed[..layers].iter().map(|b| u32::from(*b)).sum::<u32>(),
                        255,
                        "{packed:?}"
                    );
                }
            }
        }
    }
}
