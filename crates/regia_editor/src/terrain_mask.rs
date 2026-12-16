// SPDX-License-Identifier: MPL-2.0
//! Terrain region mask: paint, subtract, show/hide, invert and clear a per-sample selection mask
//! that limits later sculpt and paint strokes (`editor.terrain_mask`, ADR-14465).
//!
//! All mask mutations push one [`TerrainMaskCommand`] onto the editor's global [`UndoStack`].
//! Visibility (`mask_visible`) and mask paint mode (`paint_mask`) are view/tool state and stay off
//! the undo stack.

use regia_agent::protocol::{INVALID_PARAMS, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_app::prelude::*;
use regia_core::math::Vec2;
use regia_terrain::brush::{
    Brush, BrushFalloff, BrushMode, BrushShape, BrushStroke, RegionMask, RegionMaskUndo, TerrainRegionMask,
    map_scale, world_to_sample,
};
use regia_terrain::{EDIT_CELL_SIZE, Terrain};
use serde_json::{Value, json};

use crate::command::{EditorCommand, UndoStack};
use crate::terrain_brush_set::MAX_SIZE;
use crate::terrain_tool::TerrainTool;
use crate::viewport_agent::Handler;

/// One undoable region mask edit on the global [`UndoStack`].
#[derive(Debug, Clone)]
pub struct TerrainMaskCommand {
    entity: Entity,
    undo: RegionMaskUndo,
    label: &'static str,
}

impl TerrainMaskCommand {
    /// Creates an undo command for an edit already applied to `entity`'s [`TerrainRegionMask`].
    #[must_use]
    pub fn new(entity: Entity, undo: RegionMaskUndo, label: &'static str) -> Self {
        Self { entity, undo, label }
    }

    fn restore(&self, world: &mut World, undo: bool) {
        let Some(target) = crate::command::resolve_entity(world, self.entity.to_bits()) else {
            tracing::warn!(
                target: "regia_editor",
                "terrain mask undo: entity {} is gone",
                self.entity.to_bits()
            );
            return;
        };
        if ensure_mask(world, target).is_none() {
            return;
        }
        if let Some(mut mask) = world.get_mut::<TerrainRegionMask>(target) {
            if undo {
                self.undo.undo(&mut mask.0);
            } else {
                self.undo.redo(&mut mask.0);
            }
        }
    }
}

impl EditorCommand for TerrainMaskCommand {
    fn apply(&mut self, world: &mut World) {
        self.restore(world, false);
    }

    fn revert(&mut self, world: &mut World) {
        self.restore(world, true);
    }

    fn merge(&mut self, _next: &dyn EditorCommand) -> bool {
        false
    }

    fn description(&self) -> String {
        self.label.to_owned()
    }
}

/// Ensures `entity` holds a [`TerrainRegionMask`] matching its [`Terrain`] dimensions.
/// Returns `(width, height)` or `None` when `entity` has no terrain.
pub fn ensure_mask(world: &mut World, entity: Entity) -> Option<(u32, u32)> {
    let (w, h) = world
        .get::<Terrain>(entity)
        .map(|t| (t.map.width(), t.map.height()))?;
    let matches = world
        .get::<TerrainRegionMask>(entity)
        .is_some_and(|m| m.0.width() == w && m.0.height() == h);
    if !matches {
        let mask = RegionMask::new(w, h)?;
        world.entity_mut(entity).insert(TerrainRegionMask(mask));
    }
    Some((w, h))
}

/// Paints (`subtract == false`, toward `255`) or subtracts (`subtract == true`, toward `0`) a
/// brush stroke into `entity`'s [`TerrainRegionMask`] and pushes one undo command when samples
/// change. Returns the number of changed samples.
///
/// # Errors
///
/// Returns an error if `entity` has no terrain or `path` is empty / non-finite.
pub fn apply_mask_stroke(
    world: &mut World,
    entity: Entity,
    brush: &Brush,
    path: &[Vec2],
    subtract: bool,
) -> Result<u64, String> {
    if path.is_empty() || path.iter().any(|p| !p.is_finite()) {
        return Err("mask stroke needs at least one finite [x, z] point".into());
    }
    ensure_mask(world, entity).ok_or_else(|| format!("entity {} has no terrain", entity.to_bits()))?;
    let (scale, samples): (Vec2, Vec<Vec2>) = {
        let terrain = world
            .get::<Terrain>(entity)
            .ok_or_else(|| format!("entity {} has no terrain", entity.to_bits()))?;
        let scale = map_scale(&terrain.map);
        let pts = path
            .iter()
            .map(|p| world_to_sample(&terrain.map, p.x, p.y))
            .collect();
        (scale, pts)
    };
    let mask_brush = Brush {
        mode: BrushMode::Assign {
            value: if subtract { 0.0 } else { 1.0 },
        },
        ..*brush
    };
    let record = {
        let mut mask = world
            .get_mut::<TerrainRegionMask>(entity)
            .ok_or("no terrain region mask")?;
        let mut stroke = BrushStroke::<u8>::new(mask_brush, EDIT_CELL_SIZE);
        let mut prev: Option<Vec2> = None;
        for s in samples {
            match prev {
                None => stroke.stamp(&mask.0, s, scale, 0.0),
                Some(start) => stroke.smear(&mask.0, start, s, scale, 0.0),
            }
            prev = Some(s);
        }
        stroke.finish_into(&mut mask.0)
    };
    let changed = record.samples.len() as u64;
    if changed > 0 {
        let label = if subtract {
            "Terrain mask subtract"
        } else {
            "Terrain mask paint"
        };
        world
            .get_resource_or_insert_with::<UndoStack>(UndoStack::new)
            .push(Box::new(TerrainMaskCommand::new(
                entity,
                RegionMaskUndo::Samples(record.samples),
                label,
            )));
    }
    Ok(changed)
}

/// Sets a sample rectangle `[col, row, width, height]` in `entity`'s region mask to `value`
/// (`0.0..=1.0`) as one undo step. Returns changed samples.
///
/// # Errors
///
/// Returns an error when `entity` has no terrain or `rect` is empty / out of bounds.
pub fn set_mask_rect(world: &mut World, entity: Entity, rect: [u32; 4], value: f32) -> Result<u64, String> {
    let (w, h) =
        ensure_mask(world, entity).ok_or_else(|| format!("entity {} has no terrain", entity.to_bits()))?;
    let [col, row, rw, rh] = rect;
    if rw == 0
        || rh == 0
        || col.checked_add(rw).is_none_or(|end| end > w)
        || row.checked_add(rh).is_none_or(|end| end > h)
    {
        return Err("rect must be nonempty and inside the terrain grid".into());
    }
    if !value.is_finite() || !(0.0..=1.0).contains(&value) {
        return Err("value must be in 0..=1".into());
    }
    let byte = (value * 255.0).round() as u8;
    let samples = {
        let mut mask = world
            .get_mut::<TerrainRegionMask>(entity)
            .ok_or("no terrain region mask")?;
        mask.0.set_rect(col, row, rw, rh, byte)
    };
    let changed = samples.len() as u64;
    if changed > 0 {
        world
            .get_resource_or_insert_with::<UndoStack>(UndoStack::new)
            .push(Box::new(TerrainMaskCommand::new(
                entity,
                RegionMaskUndo::Samples(samples),
                "Terrain mask set",
            )));
    }
    Ok(changed)
}

/// Inverts `entity`'s region mask (`v -> 255 - v`) as one undo step. Returns total grid samples.
///
/// # Errors
///
/// Returns an error when `entity` has no terrain.
pub fn invert_mask(world: &mut World, entity: Entity) -> Result<u64, String> {
    let (w, h) =
        ensure_mask(world, entity).ok_or_else(|| format!("entity {} has no terrain", entity.to_bits()))?;
    {
        let mut mask = world
            .get_mut::<TerrainRegionMask>(entity)
            .ok_or("no terrain region mask")?;
        mask.0.invert();
    }
    let total = u64::from(w) * u64::from(h);
    world
        .get_resource_or_insert_with::<UndoStack>(UndoStack::new)
        .push(Box::new(TerrainMaskCommand::new(
            entity,
            RegionMaskUndo::Invert,
            "Terrain mask invert",
        )));
    Ok(total)
}

/// Clears `entity`'s region mask to all zeros as one undo step (no-op when already empty).
/// Returns the number of previously masked samples cleared.
///
/// # Errors
///
/// Returns an error when `entity` has no terrain.
pub fn clear_mask(world: &mut World, entity: Entity) -> Result<u64, String> {
    ensure_mask(world, entity).ok_or_else(|| format!("entity {} has no terrain", entity.to_bits()))?;
    let prev = {
        let mut mask = world
            .get_mut::<TerrainRegionMask>(entity)
            .ok_or("no terrain region mask")?;
        mask.0.clear()
    };
    let changed = prev.len() as u64;
    if changed > 0 {
        world
            .get_resource_or_insert_with::<UndoStack>(UndoStack::new)
            .push(Box::new(TerrainMaskCommand::new(
                entity,
                RegionMaskUndo::Clear(prev),
                "Terrain mask clear",
            )));
    }
    Ok(changed)
}

/// JSON summary of `entity`'s region mask and tool mask view state.
#[must_use]
pub fn state(world: &World, entity: Entity, changed: u64) -> Value {
    let (width, height) = world
        .get::<Terrain>(entity)
        .map_or((0, 0), |t| (t.map.width(), t.map.height()));
    let (active, masked_samples, bounds) = match world.get::<TerrainRegionMask>(entity) {
        Some(mask) if mask.0.width() == width && mask.0.height() == height => (
            mask.0.is_active(),
            mask.0.masked_samples(),
            mask.0
                .bounds()
                .map(|r| json!([r.col_start, r.row_start, r.col_end, r.row_end])),
        ),
        _ => (false, 0, None),
    };
    let (visible, paint_mode) = world
        .get_resource::<TerrainTool>()
        .map_or((true, false), |t| (t.mask_visible, t.paint_mask));
    json!({
        "entity": entity.to_bits(),
        "width": width,
        "height": height,
        "active": active,
        "masked_samples": masked_samples,
        "changed": changed,
        "visible": visible,
        "paint_mode": paint_mode,
        "bounds": bounds,
    })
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

fn parse_xz(value: &Value, name: &str) -> Result<Vec2, RpcError> {
    let arr = value
        .as_array()
        .filter(|a| a.len() == 2)
        .ok_or_else(|| refuse("terrain_mask_bad_params", format!("`{name}` must be [x, z]")))?;
    let x = arr[0]
        .as_f64()
        .map(|v| v as f32)
        .filter(|v| v.is_finite())
        .ok_or_else(|| {
            refuse(
                "terrain_mask_bad_params",
                format!("`{name}`[0] must be a finite number"),
            )
        })?;
    let z = arr[1]
        .as_f64()
        .map(|v| v as f32)
        .filter(|v| v.is_finite())
        .ok_or_else(|| {
            refuse(
                "terrain_mask_bad_params",
                format!("`{name}`[1] must be a finite number"),
            )
        })?;
    Ok(Vec2::new(x, z))
}

fn opt_number(params: &Value, name: &str, lo: f32, hi: f32) -> Result<Option<f32>, RpcError> {
    let Some(val) = params.get(name) else {
        return Ok(None);
    };
    let n = val
        .as_f64()
        .map(|v| v as f32)
        .filter(|v| v.is_finite() && (lo..=hi).contains(v))
        .ok_or_else(|| {
            refuse(
                "terrain_mask_bad_params",
                format!("`{name}` must be a number from {lo} to {hi}"),
            )
        })?;
    Ok(Some(n))
}

fn resolve_target_terrain(world: &mut World, params: &Value) -> Result<Entity, RpcError> {
    if let Some(val) = params.get("entity") {
        let bits = val
            .as_u64()
            .ok_or_else(|| refuse("terrain_mask_bad_params", "`entity` must be an integer".into()))?;
        let entity = Entity::try_from_bits(bits)
            .ok_or_else(|| refuse("terrain_mask_no_terrain", format!("invalid entity {bits}")))?;
        if world.get::<Terrain>(entity).is_none() {
            return Err(refuse(
                "terrain_mask_no_terrain",
                format!("entity {bits} has no Terrain"),
            ));
        }
        return Ok(entity);
    }
    crate::terrain_panel::panel_terrain(world)
        .ok_or_else(|| refuse("terrain_mask_no_terrain", "no Terrain in the level".into()))
}

fn handler(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let op = match params.get("op") {
        None => "state",
        Some(v) => v
            .as_str()
            .ok_or_else(|| refuse("terrain_mask_bad_op", "`op` must be a string".into()))?,
    };
    let entity = resolve_target_terrain(world, params)?;
    if matches!(op, "paint" | "subtract" | "rect" | "invert" | "clear")
        && world
            .get_resource::<TerrainTool>()
            .is_some_and(TerrainTool::stroking)
    {
        return Err(refuse(
            "terrain_mask_stroke_active",
            "finish the active terrain stroke before editing the region mask".into(),
        ));
    }
    match op {
        "state" => Ok(state(world, entity, 0)),
        "show" => {
            world
                .get_resource_or_insert_with(TerrainTool::default)
                .mask_visible = true;
            Ok(state(world, entity, 0))
        }
        "hide" => {
            world
                .get_resource_or_insert_with(TerrainTool::default)
                .mask_visible = false;
            Ok(state(world, entity, 0))
        }
        "mode" => {
            let enabled = match params.get("enabled") {
                None => true,
                Some(v) => v
                    .as_bool()
                    .ok_or_else(|| refuse("terrain_mask_bad_params", "`enabled` must be a boolean".into()))?,
            };
            let mut tool = world.get_resource_or_insert_with(TerrainTool::default);
            if enabled {
                tool.select_mask_mode();
            } else {
                tool.paint_mask = false;
            }
            Ok(state(world, entity, 0))
        }
        "paint" | "subtract" => {
            let center = params
                .get("center")
                .ok_or_else(|| refuse("terrain_mask_bad_params", "`center` [x, z] is required".into()))
                .and_then(|v| parse_xz(v, "center"))?;
            let mut path = vec![center];
            if let Some(to) = params.get("to") {
                path.push(parse_xz(to, "to")?);
            }
            if let Some(points) = params.get("path") {
                let arr = points.as_array().ok_or_else(|| {
                    refuse(
                        "terrain_mask_bad_params",
                        "`path` must be an array of [x, z]".into(),
                    )
                })?;
                if arr.len() > 4096 {
                    return Err(refuse(
                        "terrain_mask_bad_params",
                        "`path` exceeds 4096 points".into(),
                    ));
                }
                for p in arr {
                    path.push(parse_xz(p, "path")?);
                }
            }
            let base = world
                .get_resource::<TerrainTool>()
                .map(|t| t.brush)
                .unwrap_or_default();
            let shape = match opt_number(params, "radius", 0.01, MAX_SIZE)? {
                Some(radius) => BrushShape::Circle { radius },
                None => base.shape,
            };
            let hardness = opt_number(params, "hardness", 0.0, 1.0)?.unwrap_or(base.hardness);
            let alpha = opt_number(params, "strength", 0.0, 1.0)?.unwrap_or(base.alpha);
            let falloff = match params.get("falloff") {
                None => base.falloff,
                Some(v) => match v.as_str() {
                    Some("smooth") => BrushFalloff::Smooth,
                    Some("linear") => BrushFalloff::Linear,
                    Some("sphere") => BrushFalloff::Sphere,
                    Some("tip") => BrushFalloff::Tip,
                    _ => {
                        return Err(refuse(
                            "terrain_mask_bad_params",
                            "`falloff` must be smooth, linear, sphere or tip".into(),
                        ));
                    }
                },
            };
            let brush = Brush {
                shape,
                hardness,
                falloff,
                alpha,
                ..base
            };
            let changed = apply_mask_stroke(world, entity, &brush, &path, op == "subtract")
                .map_err(|e| refuse("terrain_mask_bad_params", e))?;
            Ok(state(world, entity, changed))
        }
        "rect" => {
            let arr = params
                .get("rect")
                .and_then(Value::as_array)
                .filter(|a| a.len() == 4)
                .ok_or_else(|| {
                    refuse(
                        "terrain_mask_bad_params",
                        "`rect` must be [col, row, width, height]".into(),
                    )
                })?;
            let mut rect = [0u32; 4];
            for (slot, val) in rect.iter_mut().zip(arr) {
                let n = val.as_u64().and_then(|u| u32::try_from(u).ok()).ok_or_else(|| {
                    refuse(
                        "terrain_mask_bad_params",
                        "`rect` elements must be non-negative integers".into(),
                    )
                })?;
                *slot = n;
            }
            let value = opt_number(params, "value", 0.0, 1.0)?.unwrap_or(1.0);
            let changed = set_mask_rect(world, entity, rect, value)
                .map_err(|e| refuse("terrain_mask_bad_params", e))?;
            Ok(state(world, entity, changed))
        }
        "invert" => {
            let changed = invert_mask(world, entity).map_err(|e| refuse("terrain_mask_bad_params", e))?;
            Ok(state(world, entity, changed))
        }
        "clear" => {
            let changed = clear_mask(world, entity).map_err(|e| refuse("terrain_mask_bad_params", e))?;
            Ok(state(world, entity, changed))
        }
        other => Err(refuse(
            "terrain_mask_bad_op",
            format!("unknown op `{other}`: state, paint, subtract, rect, invert, clear, show, hide or mode"),
        )),
    }
}

/// The agent method for the terrain region mask (`editor.terrain_mask`).
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![(
        MethodSchema {
            name: "editor.terrain_mask",
            tool: "terrain_mask",
            description: "Read, paint, subtract, set, show/hide, invert or clear a terrain's region mask. \
                When active, later sculpt and paint strokes leave unmasked samples untouched. Mask edits \
                push one undo entry; show, hide and mode are view/tool state.",
            params: &[
                ParamSchema {
                    name: "op",
                    kind: "string",
                    required: false,
                    description: "state (default), paint, subtract, rect, invert, clear, show, hide or mode.",
                },
                ParamSchema {
                    name: "entity",
                    kind: "integer",
                    required: false,
                    description: "Terrain entity id (default: selected terrain, else first terrain).",
                },
                ParamSchema {
                    name: "center",
                    kind: "array",
                    required: false,
                    description: "paint / subtract: stroke start [x, z] in world meters.",
                },
                ParamSchema {
                    name: "to",
                    kind: "array",
                    required: false,
                    description: "paint / subtract: drag end [x, z] in world meters.",
                },
                ParamSchema {
                    name: "path",
                    kind: "array",
                    required: false,
                    description: "paint / subtract: additional [x, z] points in world meters (up to 4096).",
                },
                ParamSchema {
                    name: "radius",
                    kind: "number",
                    required: false,
                    description: "paint / subtract: brush radius in meters, 0.01 to 4096 (default: current brush).",
                },
                ParamSchema {
                    name: "hardness",
                    kind: "number",
                    required: false,
                    description: "paint / subtract: brush hardness 0 to 1 (default: current brush).",
                },
                ParamSchema {
                    name: "falloff",
                    kind: "string",
                    required: false,
                    description: "paint / subtract: smooth, linear, sphere or tip (default: current brush).",
                },
                ParamSchema {
                    name: "strength",
                    kind: "number",
                    required: false,
                    description: "paint / subtract: mask brush strength 0 to 1 (default: current brush).",
                },
                ParamSchema {
                    name: "rect",
                    kind: "array",
                    required: false,
                    description: "rect: sample rectangle [col, row, width, height].",
                },
                ParamSchema {
                    name: "value",
                    kind: "number",
                    required: false,
                    description: "rect: target mask weight 0 to 1 (default 1).",
                },
                ParamSchema {
                    name: "enabled",
                    kind: "boolean",
                    required: false,
                    description: "mode: enable or disable mask paint mode (default true).",
                },
            ],
            result: "{ entity, width, height, active, masked_samples, changed, visible, paint_mode, bounds }",
            mutating: true,
            permission: Permission::EditScene,
        },
        handler as Handler,
    )]
}

/// Terrain panel UI section for the terrain region mask (keyboard accessible, theme-tokenized).
pub fn panel_ui(ui: &mut egui::Ui, world: &mut World, entity: Option<Entity>) {
    use crate::agent_parity::{self as parity, action_button, action_toggle};
    ui.separator();
    ui.heading(tr!("ed-terrain-mask-heading", "Region mask"));
    let (masked_samples, total_samples) = match entity {
        Some(e) => {
            let total = world
                .get::<Terrain>(e)
                .map_or(0, |t| u64::from(t.map.width()) * u64::from(t.map.height()));
            let count = world
                .get::<TerrainRegionMask>(e)
                .map_or(0, |m| m.0.masked_samples());
            (count, total)
        }
        None => (0, 0),
    };
    if masked_samples == 0 {
        ui.label(tr!(
            "ed-terrain-mask-inactive",
            "No mask active: sculpt and paint affect the whole terrain."
        ));
    } else {
        ui.label(tr!(
            "ed-terrain-mask-active-count",
            "Active mask: { $masked } / { $total } samples (Shift subtracts).",
            masked = masked_samples,
            total = total_samples
        ));
    }
    let (mut paint_mode, mut visible) = {
        let tool = world.get_resource_or_insert_with(TerrainTool::default);
        (tool.paint_mask, tool.mask_visible)
    };
    ui.horizontal_wrapped(|ui| {
        if action_toggle(ui, &parity::TERRAIN_MASK_MODE, &mut paint_mode).changed() {
            let mut tool = world.get_resource_or_insert_with(TerrainTool::default);
            if paint_mode {
                tool.active = true;
                tool.select_mask_mode();
            } else {
                tool.paint_mask = false;
            }
        }
        if action_toggle(ui, &parity::TERRAIN_MASK_VISIBLE, &mut visible).changed() {
            world
                .get_resource_or_insert_with(TerrainTool::default)
                .mask_visible = visible;
        }
    });
    let mut run_invert = false;
    let mut run_clear = false;
    ui.horizontal_wrapped(|ui| {
        ui.add_enabled_ui(entity.is_some(), |ui| {
            if action_button(ui, &parity::TERRAIN_MASK_INVERT).clicked() {
                run_invert = true;
            }
        });
        ui.add_enabled_ui(entity.is_some() && masked_samples > 0, |ui| {
            if action_button(ui, &parity::TERRAIN_MASK_CLEAR).clicked() {
                run_clear = true;
            }
        });
    });
    if let Some(e) = entity {
        if run_invert && let Err(err) = invert_mask(world, e) {
            tracing::warn!(target: "regia_editor", "terrain mask invert refused: {err}");
        }
        if run_clear && let Err(err) = clear_mask(world, e) {
            tracing::warn!(target: "regia_editor", "terrain mask clear refused: {err}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_terrain::{CdlodConfig, TerrainLayers, TerrainMap};

    fn world_with_terrain() -> (World, Entity) {
        let mut world = World::new();
        world.init_resource::<UndoStack>();
        world.init_resource::<TerrainTool>();
        let n = 33u32;
        let map =
            TerrainMap::from_heights(n, n, vec![5.0; (n * n) as usize], 32.0, 50.0, 0.0).expect("valid map");
        let terrain = Terrain::new(
            &map.to_heightfield(),
            32.0,
            50.0,
            0.0,
            CdlodConfig::default(),
            2,
            TerrainLayers::default(),
        )
        .expect("terrain");
        let e = world.spawn(terrain).id();
        (world, e)
    }

    #[test]
    fn agent_mask_ops_validate_and_undo() {
        let (mut world, entity) = world_with_terrain();
        let (_, call) = methods().remove(0);

        let initial = call(&mut world, &json!({})).expect("state");
        assert_eq!(initial["active"], false);
        assert_eq!(initial["visible"], true);
        assert_eq!(initial["paint_mode"], false);

        let rect = call(
            &mut world,
            &json!({ "op": "rect", "rect": [4, 4, 5, 5], "value": 1.0 }),
        )
        .expect("rect");
        assert_eq!(rect["active"], true);
        assert_eq!(rect["masked_samples"], json!(25));
        assert_eq!(rect["changed"], json!(25));
        assert_eq!(world.resource::<UndoStack>().undo_depth(), 1);

        // Mode toggle and show/hide stay off undo stack.
        let mode_on = call(&mut world, &json!({ "op": "mode", "enabled": true })).expect("mode");
        assert_eq!(mode_on["paint_mode"], true);
        let hidden = call(&mut world, &json!({ "op": "hide" })).expect("hide");
        assert_eq!(hidden["visible"], false);
        assert_eq!(world.resource::<UndoStack>().undo_depth(), 1);

        // Refusals report documented reasons and mutate nothing.
        let mut reason = |params: Value| -> String {
            call(&mut world, &params)
                .expect_err("refused")
                .data
                .and_then(|d| d["reason"].as_str().map(str::to_owned))
                .unwrap_or_default()
        };
        assert_eq!(reason(json!({ "op": "bogus" })), "terrain_mask_bad_op");
        assert_eq!(reason(json!({ "op": "paint" })), "terrain_mask_bad_params");
        assert_eq!(
            reason(json!({ "op": "rect", "rect": [30, 30, 10, 10] })),
            "terrain_mask_bad_params"
        );
        assert_eq!(
            reason(json!({ "op": "state", "entity": 999_999 })),
            "terrain_mask_no_terrain"
        );
        assert_eq!(
            world
                .get::<TerrainRegionMask>(entity)
                .map(|m| m.0.masked_samples()),
            Some(25)
        );
    }
}
