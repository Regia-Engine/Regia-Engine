// SPDX-License-Identifier: MPL-2.0
//! Agent methods for named effect inputs (ADR-15107): `editor.vfx_inputs`,
//! `editor.vfx_input_set` and `editor.vfx_input_clear`.
//!
//! Asset edits (promote, rename, delete, a new default) go through [`super::VfxEdit`]. A placed
//! override is its own undo entry and, because it is saved on the level, marks the level dirty
//! (ADR-15125). A write that does not change the saved map is not a step. A runtime write is not
//! an undo entry and is not saved.

use std::collections::BTreeMap;

use regia_agent::protocol::RpcError;
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ecs::prelude::*;
use regia_vfx::format::{FloatKey, VfxParamValue};
use regia_vfx::inputs::{EffectInputState, InputError, InputStage, OverrideLayer};
use serde_json::{Value, json};

use super::{HINT, VfxChange, VfxEditorPanel, edit_effect, err};
use crate::command::{EditorCommand, UndoStack};
use crate::viewport_agent::Handler;

fn rpc(error: &crate::data_panels::PanelError) -> RpcError {
    error.rpc(HINT)
}

fn refused(error: InputError) -> RpcError {
    rpc(&err(error.code(), error.message()))
}

/// `editor.vfx_inputs`, `editor.vfx_input_set` and `editor.vfx_input_clear`.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![
        (
            MethodSchema {
                name: "editor.vfx_inputs",
                tool: "vfx_inputs",
                description: "List the open effect's named inputs, the resolved value of each, and overrides that no longer match.",
                params: &[ParamSchema {
                    name: "name",
                    kind: "string",
                    required: false,
                    description: "Return only this input. An unknown name is vfx_editor_unknown_input.",
                }],
                result: "{ inputs: [{ name, kind, default, range, resolved, runtime, placed, stage, bindings }], orphans, undo_depth }",
                mutating: false,
                permission: Permission::Read,
            },
            vfx_inputs as Handler,
        ),
        (
            MethodSchema {
                name: "editor.vfx_input_set",
                tool: "vfx_input_set",
                description: "Write one input on layer runtime, placed or asset. runtime is not an undo step and is not saved. placed is one undo step \
                    (consecutive writes of the same name coalesce) and marks the level dirty, because the override is saved with the level. asset replaces the default and is one undo step.",
                params: &[
                    ParamSchema {
                        name: "name",
                        kind: "string",
                        required: true,
                        description: "Input name.",
                    },
                    ParamSchema {
                        name: "layer",
                        kind: "string",
                        required: true,
                        description: "runtime, placed or asset.",
                    },
                    ParamSchema {
                        name: "value",
                        kind: "any",
                        required: false,
                        description: "A number, a 4-number color, a #rrggbb or #rrggbbaa string, or curve keys [[t, v], ...].",
                    },
                    ParamSchema {
                        name: "blend_s",
                        kind: "number",
                        required: false,
                        description: "Seconds of a linear blend for a runtime float. 0 writes at once. Refused on placed and asset.",
                    },
                ],
                result: "editor.vfx_inputs's result for this name",
                mutating: true,
                permission: Permission::Assets,
            },
            vfx_input_set as Handler,
        ),
        (
            MethodSchema {
                name: "editor.vfx_input_clear",
                tool: "vfx_input_clear",
                description: "Drop a runtime or placed override. Without name, drops every override on that layer. runtime is not an undo step. \
                    placed is one undo step. asset is refused: delete the input with editor.vfx_edit op delete_input.",
                params: &[
                    ParamSchema {
                        name: "name",
                        kind: "string",
                        required: false,
                        description: "Input name. Omit to clear the whole layer.",
                    },
                    ParamSchema {
                        name: "layer",
                        kind: "string",
                        required: true,
                        description: "runtime or placed.",
                    },
                ],
                result: "editor.vfx_inputs's result",
                mutating: true,
                permission: Permission::Assets,
            },
            vfx_input_clear as Handler,
        ),
    ]
}

fn vfx_inputs(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    document(world, params.get("name").and_then(Value::as_str))
}

fn vfx_input_set(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let name = str_req(params, "name")?;
    let layer = str_req(params, "layer")?;
    let value = parse_value(params.get("value"))?;
    let blend_s = blend_param(params)?;
    match layer.as_str() {
        "runtime" => {
            let mut panel = panel_mut(world)?;
            if blend_s > 0.0 {
                let VfxParamValue::Float(to) = value else {
                    return Err(rpc(&err("bad_value", "a blend needs a float value")));
                };
                panel.inputs.begin_blend(&name, to, blend_s).map_err(refused)?;
            } else {
                panel.inputs.set_runtime(&name, value).map_err(refused)?;
            }
        }
        "placed" => {
            if blend_s > 0.0 {
                return Err(rpc(&err("bad_value", "blend_s is only for the runtime layer")));
            }
            commit_placed_input(world, Some(name.clone()), |state| state.set_placed(&name, value))
                .map_err(|e| rpc(&e))?;
        }
        "asset" => {
            if blend_s > 0.0 {
                return Err(rpc(&err("bad_value", "blend_s is only for the runtime layer")));
            }
            edit_effect(
                world,
                &VfxChange::SetInputDefault {
                    name: name.clone(),
                    value,
                },
            )
            .map_err(|e| rpc(&e))?;
        }
        _ => return Err(rpc(&err("bad_layer", "layer must be runtime, placed or asset"))),
    }
    document(world, Some(&name))
}

fn vfx_input_clear(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let name = params.get("name").and_then(Value::as_str).map(str::to_owned);
    let layer = str_req(params, "layer")?;
    match layer.as_str() {
        "runtime" => {
            let mut panel = panel_mut(world)?;
            match &name {
                Some(name) => panel.inputs.clear_runtime(name).map_err(refused)?,
                None => panel.inputs.clear_all_runtime(),
            }
        }
        "placed" => {
            commit_placed_input(world, name.clone(), |state| {
                clear_placed_layer(state, name.as_deref())
            })
            .map_err(|e| rpc(&e))?;
        }
        _ => {
            return Err(rpc(&err(
                "bad_layer",
                "clear accepts runtime or placed; delete an asset input with editor.vfx_edit op delete_input",
            )));
        }
    }
    document(world, name.as_deref())
}

fn panel_mut(world: &mut World) -> Result<Mut<'_, VfxEditorPanel>, RpcError> {
    if world
        .get_resource::<VfxEditorPanel>()
        .and_then(|p| p.doc())
        .is_none()
    {
        return Err(rpc(&err(
            "no_effect",
            "no effect is open; call editor.vfx_open first",
        )));
    }
    Ok(world.resource_mut::<VfxEditorPanel>())
}

fn str_req(params: &Value, key: &str) -> Result<String, RpcError> {
    params
        .get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| RpcError::invalid_params(format!("`{key}` is required")))
}

fn blend_param(params: &Value) -> Result<f32, RpcError> {
    match params.get("blend_s") {
        None | Some(Value::Null) => Ok(0.0),
        Some(value) => {
            let seconds = value
                .as_f64()
                .ok_or_else(|| RpcError::invalid_params("`blend_s` must be a number"))?
                as f32;
            if !seconds.is_finite() {
                return Err(rpc(&err("non_finite", "blend_s must be finite")));
            }
            if seconds < 0.0 {
                return Err(rpc(&err("bad_value", "blend_s must be >= 0")));
            }
            Ok(seconds)
        }
    }
}

fn parse_value(value: Option<&Value>) -> Result<VfxParamValue, RpcError> {
    let Some(value) = value else {
        return Err(RpcError::invalid_params("`value` is required"));
    };
    match value {
        Value::Number(number) => {
            let parsed = number
                .as_f64()
                .ok_or_else(|| rpc(&err("bad_value", "`value` must be finite")))?
                as f32;
            if !parsed.is_finite() {
                return Err(rpc(&err("non_finite", "effect input values must be finite")));
            }
            Ok(VfxParamValue::Float(parsed))
        }
        Value::String(text) => parse_hex(text)
            .map(VfxParamValue::Color)
            .ok_or_else(|| rpc(&err("bad_value", "`value` color must be #rrggbb or #rrggbbaa"))),
        Value::Array(items) if items.first().is_some_and(Value::is_array) => {
            let mut keys = Vec::with_capacity(items.len());
            for item in items {
                let pair = item
                    .as_array()
                    .ok_or_else(|| rpc(&err("bad_value", "a curve key is [t, v]")))?;
                if pair.len() != 2 {
                    return Err(rpc(&err("bad_value", "a curve key is [t, v]")));
                }
                let t = pair[0]
                    .as_f64()
                    .ok_or_else(|| rpc(&err("bad_value", "a curve key is [t, v]")))?
                    as f32;
                let v = pair[1]
                    .as_f64()
                    .ok_or_else(|| rpc(&err("bad_value", "a curve key is [t, v]")))?
                    as f32;
                keys.push(FloatKey { t, v });
            }
            Ok(VfxParamValue::Curve(keys))
        }
        Value::Array(items) if items.len() == 4 && items.iter().all(Value::is_number) => {
            let mut color = [0.0; 4];
            for (slot, item) in color.iter_mut().zip(items) {
                *slot = item
                    .as_f64()
                    .ok_or_else(|| rpc(&err("bad_value", "a color is four numbers")))?
                    as f32;
            }
            Ok(VfxParamValue::Color(color))
        }
        _ => Err(rpc(&err(
            "bad_value",
            "`value` must be a number, a color or curve keys",
        ))),
    }
}

fn parse_hex(text: &str) -> Option<[f32; 4]> {
    let hex = text.strip_prefix('#')?;
    let bytes = hex.as_bytes();
    let nibble = |c: u8| match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    };
    let channel = |index: usize| -> Option<f32> {
        let hi = nibble(*bytes.get(index)?)?;
        let lo = nibble(*bytes.get(index + 1)?)?;
        Some(f32::from(hi * 16 + lo) / 255.0)
    };
    match bytes.len() {
        6 => Some([channel(0)?, channel(2)?, channel(4)?, 1.0]),
        8 => Some([channel(0)?, channel(2)?, channel(4)?, channel(6)?]),
        _ => None,
    }
}

/// Drops one placed override, or the whole placed layer including placed orphans.
///
/// # Errors
///
/// [`InputError::UnknownInput`] when a named clear matches neither an input nor a placed orphan.
pub(crate) fn clear_placed_layer(state: &mut EffectInputState, name: Option<&str>) -> Result<(), InputError> {
    match name {
        Some(name) => state.clear_placed(name),
        None => {
            let names: Vec<String> = state.placed_snapshot().into_keys().collect();
            for name in names {
                state.clear_placed(&name)?;
            }
            let orphans: Vec<String> = state
                .orphans()
                .iter()
                .filter(|orphan| orphan.layer == OverrideLayer::Placed)
                .map(|orphan| orphan.name.clone())
                .collect();
            for name in orphans {
                state.clear_placed(&name)?;
            }
            Ok(())
        }
    }
}

/// Applies one placed-layer edit and pushes it on the shared undo stack.
/// A change to the saved map marks the level dirty. An edit that changes nothing is not a step.
///
/// # Errors
///
/// No effect is open, or the edit was refused (`vfx_editor_*`).
pub(crate) fn commit_placed_input(
    world: &mut World,
    key: Option<String>,
    edit: impl FnOnce(&mut EffectInputState) -> Result<(), InputError>,
) -> Result<(), crate::data_panels::PanelError> {
    let panel = world
        .get_resource::<VfxEditorPanel>()
        .ok_or_else(|| err("no_effect", "no effect is open; call editor.vfx_open first"))?;
    let path = panel
        .doc()
        .map(|doc| doc.path.clone())
        .ok_or_else(|| err("no_effect", "no effect is open; call editor.vfx_open first"))?;
    let before_placed = panel.inputs.placed_snapshot();
    let before_orphans = panel.inputs.orphans().to_vec();
    let mut trial = panel.inputs.clone();
    edit(&mut trial).map_err(|error| err(error.code(), error.message()))?;
    let after_placed = trial.placed_snapshot();
    let after_orphans = trial.orphans().to_vec();
    if before_placed == after_placed && before_orphans == after_orphans {
        return Ok(());
    }
    let mut command = PlacedInputEdit {
        path,
        before_placed,
        after_placed,
        before_orphans,
        after_orphans,
        key,
    };
    command.apply_or_unwind(world);
    world
        .get_resource_or_insert_with::<UndoStack>(UndoStack::new)
        .push(Box::new(command));
    Ok(())
}

/// One placed-override edit. It updates the level's saved copy and not the effect asset.
struct PlacedInputEdit {
    path: String,
    before_placed: BTreeMap<String, VfxParamValue>,
    after_placed: BTreeMap<String, VfxParamValue>,
    before_orphans: Vec<regia_vfx::inputs::OrphanInput>,
    after_orphans: Vec<regia_vfx::inputs::OrphanInput>,
    key: Option<String>,
}

impl PlacedInputEdit {
    fn write(
        world: &mut World,
        path: &str,
        placed: BTreeMap<String, VfxParamValue>,
        orphans: Vec<regia_vfx::inputs::OrphanInput>,
    ) {
        let mut scratch = EffectInputState::default();
        scratch.restore_placed(placed.clone());
        scratch.restore_orphans(orphans.clone());
        let saved = regia_vfx::inputs::saved_overrides(&scratch);
        if let Some(mut panel) = world.get_resource_mut::<VfxEditorPanel>()
            && panel.doc.as_ref().is_some_and(|doc| doc.path == path)
        {
            panel.inputs.restore_placed(placed);
            panel.inputs.restore_orphans(orphans);
        }
        world
            .get_resource_or_insert_with(regia_scene::effect_inputs::LevelEffectInputs::default)
            .upsert_editor_copy(path, saved);
    }
}

/// Writes the world's placed effect-input copies into `scene`, or removes the entry when there
/// are none, so a level with no overrides saves as before.
pub(crate) fn keep_saved_effect_inputs(world: &World, scene: &mut regia_scene::format::SceneFile) {
    let level = world
        .get_resource::<regia_scene::effect_inputs::LevelEffectInputs>()
        .cloned()
        .unwrap_or_default();
    if let Err(error) = level.write_to(scene) {
        tracing::warn!(target: "regia_editor", "effect input overrides not saved: {error}");
    }
}

impl EditorCommand for PlacedInputEdit {
    fn apply(&mut self, world: &mut World) {
        Self::write(
            world,
            &self.path,
            self.after_placed.clone(),
            self.after_orphans.clone(),
        );
    }

    fn revert(&mut self, world: &mut World) {
        Self::write(
            world,
            &self.path,
            self.before_placed.clone(),
            self.before_orphans.clone(),
        );
    }

    fn merge(&mut self, next: &dyn EditorCommand) -> bool {
        let Some(next) = (next as &dyn std::any::Any).downcast_ref::<Self>() else {
            return false;
        };
        if self.key.is_some() && self.key == next.key && self.path == next.path {
            self.after_placed = next.after_placed.clone();
            self.after_orphans = next.after_orphans.clone();
            true
        } else {
            false
        }
    }

    fn changes_level_state(&self) -> bool {
        true
    }

    fn description(&self) -> String {
        "VFX: placed input".to_owned()
    }
}

fn document(world: &World, name: Option<&str>) -> Result<Value, RpcError> {
    let panel = world
        .get_resource::<VfxEditorPanel>()
        .ok_or_else(|| rpc(&err("no_effect", "no effect is open; call editor.vfx_open first")))?;
    let doc = panel
        .doc()
        .ok_or_else(|| rpc(&err("no_effect", "no effect is open; call editor.vfx_open first")))?;
    let state = &panel.inputs;
    let bindings = &doc.state.def.system.param_bindings;
    let mut inputs = Vec::new();
    for param in state.defaults() {
        if name.is_some_and(|wanted| wanted != param.name) {
            continue;
        }
        let bound: Vec<Value> = bindings
            .iter()
            .filter(|binding| binding.param == param.name)
            .map(|binding| json!({ "emitter": binding.emitter, "target": binding.target }))
            .collect();
        let stage = bindings
            .iter()
            .find(|binding| binding.param == param.name)
            .and_then(|binding| regia_vfx::inputs::target_stage(&binding.target).map(InputStage::name));
        inputs.push(json!({
            "name": param.name,
            "kind": kind_name(&param.default),
            "default": value_json(&param.default),
            "range": param.range.map(|range| json!({ "min": range.min, "max": range.max })),
            "resolved": state.resolved(&param.name).as_ref().map(value_json),
            "runtime": state.runtime(&param.name).map(value_json),
            "placed": state.placed(&param.name).map(value_json),
            "stage": stage,
            "bindings": bound,
        }));
    }
    let orphans: Vec<Value> = state
        .orphans()
        .iter()
        .filter(|orphan| name.is_none_or(|wanted| wanted == orphan.name))
        .map(|orphan| {
            json!({
                "name": orphan.name,
                "kind": kind_name(&orphan.value),
                "layer": orphan.layer.name(),
                "value": value_json(&orphan.value),
            })
        })
        .collect();
    if let Some(wanted) = name
        && inputs.is_empty()
        && orphans.is_empty()
    {
        return Err(rpc(&err("unknown_input", format!("no effect input `{wanted}`"))));
    }
    Ok(json!({
        "inputs": inputs,
        "orphans": orphans,
        "undo_depth": world.get_resource::<UndoStack>().map_or(0, UndoStack::undo_depth),
        "redo_depth": world.get_resource::<UndoStack>().map_or(0, UndoStack::redo_depth),
    }))
}

fn kind_name(value: &VfxParamValue) -> &'static str {
    match value {
        VfxParamValue::Float(_) => "float",
        VfxParamValue::Color(_) => "color",
        VfxParamValue::Curve(_) => "curve",
    }
}

fn value_json(value: &VfxParamValue) -> Value {
    match value {
        VfxParamValue::Float(number) => json!(number),
        VfxParamValue::Color(color) => json!(color),
        VfxParamValue::Curve(keys) => json!(keys.iter().map(|key| [key.t, key.v]).collect::<Vec<_>>()),
    }
}
