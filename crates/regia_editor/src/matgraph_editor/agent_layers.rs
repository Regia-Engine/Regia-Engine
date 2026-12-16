// SPDX-License-Identifier: MPL-2.0
//! Agent-protocol surface for material layer stacks (MAT-10, `docs/specs/80-matgraph-remainder.md`
//! § 14, `book/agents/material-graph-editor.md`, ADR-14904):
//!
//! - `editor.matgraph_stack_get`: read the open material's layer stack, resolved parameter/texture
//!   mappings, binding counts, and compile status.
//! - `editor.matgraph_stack_edit`: one undoable stack edit (`add`, `remove`, `move`, `set`) on the
//!   editor's single global [`crate::command::UndoStack`].
//! - `editor.matgraph_stack_reset`: on an instance tab, clear the instance's overrides of one
//!   entry's layer parameters and textures, or of every entry, as one undo step.

use std::collections::BTreeMap;

use regia_agent::protocol::{INVALID_PARAMS, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ecs::prelude::*;
use regia_matgraph::{
    LayerComposeOptions, LayerPreviewMode, MAX_MATERIAL_LAYERS, MaterialLayerSlot, MissingLayerPolicy,
    ParamValue,
};
use serde_json::{Value, json};

use super::agent::{errors_json, open_editor, required, str_param};
use super::layer_stack::{
    LayerSlotPatch, compose_editor_layers, edit_stack_add, edit_stack_move, edit_stack_remove, edit_stack_set,
};
use super::model::{DocMode, READ_ONLY};
use super::{MatGraphEditor, doc_kind};

type Handler = fn(&mut World, &Value) -> Result<Value, RpcError>;

const fn p(name: &'static str, kind: &'static str, required: bool, description: &'static str) -> ParamSchema {
    ParamSchema {
        name,
        kind,
        required,
        description,
    }
}

const fn m(
    name: &'static str,
    tool: &'static str,
    description: &'static str,
    params: &'static [ParamSchema],
    result: &'static str,
    mutating: bool,
) -> MethodSchema {
    MethodSchema {
        name,
        tool,
        description,
        params,
        result,
        mutating,
        permission: if mutating {
            Permission::EditScene
        } else {
            Permission::Read
        },
    }
}

/// Material layer stack agent methods with their handlers.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![
        (
            m(
                "editor.matgraph_stack_get",
                "matgraph_stack_get",
                "Read the open material graph or instance's layer stack: entries in bottom-to-top order, blend and mask settings, overrides, resolved parameter and texture mappings, binding counts against limits, and compile status.",
                &[],
                "{ layers, count, max_layers, active_count, texture_bindings, texture_binding_limit, param_slots, param_slot_limit, ok, key, graph_hash, warnings, errors, kind, instance_overrides? }",
                false,
            ),
            matgraph_stack_get as Handler,
        ),
        (
            m(
                "editor.matgraph_stack_edit",
                "matgraph_stack_edit",
                "One undoable edit of the open material graph's layer stack (on the editor's global undo stack). op: add { layer, name?, blend?, mask_node?, weight?, enabled?, at?, param_overrides?, texture_overrides? }, remove { entry }, move { entry, to }, set { entry, name?, layer?, blend?, mask_node?, weight?, enabled?, param_overrides?, set_param?, clear_param?, texture_overrides?, set_texture?, clear_texture? }. Base entry 0 stays at the bottom and enabled.",
                &const {
                    [
                        p("op", "string", true, "add | remove | move | set."),
                        p(
                            "entry",
                            "number",
                            false,
                            "0-based stack entry index (remove, move, set).",
                        ),
                        p(
                            "to",
                            "number",
                            false,
                            "Destination 0-based index for move (must be >= 1; base entry 0 cannot move).",
                        ),
                        p(
                            "at",
                            "number",
                            false,
                            "Insertion 0-based index for add (default: top of stack; cannot be 0 when non-empty).",
                        ),
                        p(
                            "name",
                            "string",
                            false,
                            "Display name for the stack entry (add, set).",
                        ),
                        p(
                            "layer",
                            "string",
                            false,
                            "Project-relative .matlayer.ron asset path (add, set).",
                        ),
                        p(
                            "blend",
                            "string",
                            false,
                            "Optional blend function name or .matfunc.ron path, or null to clear (add, set).",
                        ),
                        p(
                            "mask_node",
                            "string",
                            false,
                            "Optional owning-graph scalar mask node name, or null to clear (add, set).",
                        ),
                        p(
                            "weight",
                            "number",
                            false,
                            "Scalar blend weight in 0..=1 (default 1.0; add, set).",
                        ),
                        p(
                            "enabled",
                            "boolean",
                            false,
                            "Visibility toggle (default true; entry 0 cannot be disabled; add, set).",
                        ),
                        p(
                            "param_overrides",
                            "object",
                            false,
                            "Map of layer parameter name to ParamValue JSON/RON (replaces overrides; add, set).",
                        ),
                        p(
                            "set_param",
                            "object",
                            false,
                            "{ name, value }: set or update one layer parameter override (set).",
                        ),
                        p(
                            "clear_param",
                            "string",
                            false,
                            "Remove one layer parameter override by name (set).",
                        ),
                        p(
                            "texture_overrides",
                            "object",
                            false,
                            "Map of layer texture name to project-relative path (replaces overrides; add, set).",
                        ),
                        p(
                            "set_texture",
                            "object",
                            false,
                            "{ name, path }: set or update one layer texture override (set).",
                        ),
                        p(
                            "clear_texture",
                            "string",
                            false,
                            "Remove one layer texture override by name (set).",
                        ),
                    ]
                },
                "{ op, revision, ok, errors, warnings, layers, index?, key?, graph_hash?, permutation_changed }",
                true,
            ),
            matgraph_stack_edit as Handler,
        ),
        (
            m(
                "editor.matgraph_stack_reset",
                "matgraph_stack_reset",
                "One undoable reset of the open instance's layer overrides to its parent: clears the instance overrides (layer_<slot>__<name>) of entry `entry`'s parameters and textures, or of every entry when `entry` is omitted. Instance tabs of stacked materials only.",
                &const {
                    [p(
                        "entry",
                        "number",
                        false,
                        "0-based stack entry index whose overrides reset; omitted: every entry.",
                    )]
                },
                "{ revision, entry, cleared }",
                true,
            ),
            matgraph_stack_reset as Handler,
        ),
    ]
}

fn layer_refused(message: String) -> RpcError {
    if let Some(rest) = message.strip_prefix(READ_ONLY) {
        return RpcError::new(
            INVALID_PARAMS,
            "matgraph_read_only",
            rest.to_string(),
            "open the parent .matgraph.ron to change the layer stack, or use editor.matgraph_instance_set for parameter overrides",
        );
    }
    RpcError::new(
        INVALID_PARAMS,
        "matgraph_layer_refused",
        message,
        "editor.matgraph_stack_get lists the entries, limits, and diagnostics",
    )
}

fn parse_usize(params: &Value, name: &str, required_field: bool) -> Result<Option<usize>, RpcError> {
    let Some(raw) = params.get(name) else {
        if required_field {
            return Err(RpcError::invalid_params(format!(
                "`{name}` (non-negative integer) is required"
            )));
        }
        return Ok(None);
    };
    if raw.is_null() && !required_field {
        return Ok(None);
    }
    let Some(n) = raw.as_u64() else {
        return Err(RpcError::invalid_params(format!(
            "`{name}` must be a non-negative integer"
        )));
    };
    usize::try_from(n)
        .map(Some)
        .map_err(|_| RpcError::invalid_params(format!("`{name}` is out of range")))
}

fn parse_f32_opt(params: &Value, name: &str) -> Result<Option<f32>, RpcError> {
    let Some(raw) = params.get(name) else {
        return Ok(None);
    };
    let Some(v) = raw.as_f64() else {
        return Err(RpcError::invalid_params(format!("`{name}` must be a number")));
    };
    Ok(Some(v as f32))
}

fn parse_bool_opt(params: &Value, name: &str) -> Result<Option<bool>, RpcError> {
    let Some(raw) = params.get(name) else {
        return Ok(None);
    };
    let Some(v) = raw.as_bool() else {
        return Err(RpcError::invalid_params(format!("`{name}` must be a boolean")));
    };
    Ok(Some(v))
}

fn parse_opt_string_patch(params: &Value, name: &str) -> Result<Option<Option<String>>, RpcError> {
    let Some(raw) = params.get(name) else {
        return Ok(None);
    };
    match raw {
        Value::Null => Ok(Some(None)),
        Value::String(s) => Ok(Some(Some(s.clone()))),
        _ => Err(RpcError::invalid_params(format!(
            "`{name}` must be a string or null"
        ))),
    }
}

fn parse_param_value(raw: &Value, context: &str) -> Result<ParamValue, RpcError> {
    match raw {
        Value::String(text) => {
            ron::from_str::<ParamValue>(text).map_err(|e| RpcError::invalid_params(format!("{context}: {e}")))
        }
        other => serde_json::from_value::<ParamValue>(other.clone())
            .map_err(|e| RpcError::invalid_params(format!("{context}: {e}"))),
    }
}

fn parse_param_overrides(
    params: &Value,
    name: &str,
) -> Result<Option<BTreeMap<String, ParamValue>>, RpcError> {
    let Some(raw) = params.get(name) else {
        return Ok(None);
    };
    let Some(map) = raw.as_object() else {
        return Err(RpcError::invalid_params(format!(
            "`{name}` must be an object mapping parameter names to ParamValue"
        )));
    };
    let mut out = BTreeMap::new();
    for (k, v) in map {
        out.insert(k.clone(), parse_param_value(v, &format!("`{name}.{k}`"))?);
    }
    Ok(Some(out))
}

fn parse_texture_overrides(params: &Value, name: &str) -> Result<Option<BTreeMap<String, String>>, RpcError> {
    let Some(raw) = params.get(name) else {
        return Ok(None);
    };
    let Some(map) = raw.as_object() else {
        return Err(RpcError::invalid_params(format!(
            "`{name}` must be an object mapping texture names to paths"
        )));
    };
    let mut out = BTreeMap::new();
    for (k, v) in map {
        let Some(s) = v.as_str() else {
            return Err(RpcError::invalid_params(format!(
                "`{name}.{k}` must be a string path"
            )));
        };
        out.insert(k.clone(), s.to_string());
    }
    Ok(Some(out))
}

/// JSON summary of every slot in `editor.doc.graph.layers`, enriched with resolved parameter and
/// texture symbol mappings when composition succeeds.
pub(super) fn layers_json(editor: &MatGraphEditor) -> (Value, Option<regia_matgraph::LayerStackReport>) {
    let live = editor.live_functions();
    let dir = editor.graph_dir();
    let root = editor.root.as_deref();
    let report = if editor.doc.graph.layers.is_empty() {
        None
    } else {
        let options = LayerComposeOptions {
            preview: LayerPreviewMode::Full,
            missing_policy: MissingLayerPolicy::SkipUpperWithWarning,
        };
        compose_editor_layers(&editor.doc.graph, dir.as_deref(), root, &live, &options)
            .ok()
            .map(|c| c.report)
    };
    let rows: Vec<Value> = editor
        .doc
        .graph
        .layers
        .iter()
        .enumerate()
        .map(|(idx, slot)| {
            let resolved = report.as_ref().and_then(|r| r.entries.get(idx));
            json!({
                "index": idx,
                "is_base": idx == 0,
                "name": slot.name,
                "layer": slot.layer,
                "blend": slot.blend,
                "mask_node": slot.mask_node,
                "weight": slot.weight,
                "enabled": slot.enabled,
                "param_overrides": slot.param_overrides,
                "texture_overrides": slot.texture_overrides,
                "missing": resolved.is_some_and(|e| e.missing),
                "param_names": resolved.map(|e| &e.param_names),
                "texture_names": resolved.map(|e| &e.texture_names),
                "texture_count": resolved.map_or(0, |e| e.texture_count),
                "output_slots": resolved.map(|e| &e.output_slots),
            })
        })
        .collect();
    (Value::Array(rows), report)
}

/// `editor.matgraph_stack_get`.
fn matgraph_stack_get(world: &mut World, _params: &Value) -> Result<Value, RpcError> {
    let mut editor = open_editor(world)?;
    let editor = &mut *editor;
    let (ok, errors, warnings) = errors_json(editor);
    let diag = editor.diagnostics().clone();
    let (layers, report) = layers_json(editor);
    let count = editor.doc.graph.layers.len();
    let active_count = report.as_ref().map_or(0, |r| r.active_count);
    let texture_bindings = report
        .as_ref()
        .map_or(editor.doc.graph.textures.len(), |r| r.texture_bindings);
    let param_slots = report
        .as_ref()
        .map_or(editor.doc.graph.params.len(), |r| r.param_slots);
    let mut out = json!({
        "layers": layers,
        "count": count,
        "max_layers": MAX_MATERIAL_LAYERS,
        "active_count": active_count,
        "texture_bindings": texture_bindings,
        "texture_binding_limit": regia_render::surface_graph::GRAPH_TEXTURE_SLOTS,
        "param_slots": param_slots,
        "param_slot_limit": regia_matgraph::MAX_PARAMS,
        "ok": ok,
        "key": diag.key.map(|k| format!("{k:016x}")),
        "graph_hash": diag.graph_hash.map(|k| format!("{k:016x}")),
        "warnings": warnings,
        "errors": errors,
        "kind": doc_kind(&editor.doc),
    });
    if let DocMode::Instance(ref inst) = editor.doc.mode {
        out["instance_overrides"] = json!({
            "params": inst.params,
            "textures": inst.textures,
            "switches": inst.switches,
        });
    }
    Ok(out)
}

/// `editor.matgraph_stack_edit`.
fn matgraph_stack_edit(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let before_key = {
        let mut editor = open_editor(world)?;
        editor.diagnostics().key
    };
    let op = required(params, "op")?.to_string();
    let mut extra = json!({});
    let result: Result<(), String> = match op.as_str() {
        "add" => {
            let layer = required(params, "layer")?.to_string();
            let name = str_param(params, "name").unwrap_or("").to_string();
            let mut slot = MaterialLayerSlot::new(name, layer);
            if let Some(blend) = parse_opt_string_patch(params, "blend")? {
                slot.blend = blend.filter(|s| !s.trim().is_empty());
            }
            if let Some(mask_node) = parse_opt_string_patch(params, "mask_node")? {
                slot.mask_node = mask_node.filter(|s| !s.trim().is_empty());
            }
            if let Some(weight) = parse_f32_opt(params, "weight")? {
                slot.weight = weight;
            }
            if let Some(enabled) = parse_bool_opt(params, "enabled")? {
                slot.enabled = enabled;
            }
            if let Some(overrides) = parse_param_overrides(params, "param_overrides")? {
                slot.param_overrides = overrides;
            }
            if let Some(overrides) = parse_texture_overrides(params, "texture_overrides")? {
                slot.texture_overrides = overrides;
            }
            let at = parse_usize(params, "at", false)?;
            edit_stack_add(world, slot, at).map(|idx| {
                extra["index"] = json!(idx);
            })
        }
        "remove" => {
            let entry = parse_usize(params, "entry", true)?.unwrap_or(0);
            edit_stack_remove(world, entry).map(|removed| {
                extra["removed"] = json!(removed.name);
            })
        }
        "move" => {
            let entry = parse_usize(params, "entry", true)?.unwrap_or(0);
            let to = parse_usize(params, "to", true)?.unwrap_or(0);
            edit_stack_move(world, entry, to)
        }
        "set" => {
            let entry = parse_usize(params, "entry", true)?.unwrap_or(0);
            let mut patch = LayerSlotPatch {
                name: str_param(params, "name").map(str::to_string),
                layer: str_param(params, "layer").map(str::to_string),
                blend: parse_opt_string_patch(params, "blend")?,
                mask_node: parse_opt_string_patch(params, "mask_node")?,
                weight: parse_f32_opt(params, "weight")?,
                enabled: parse_bool_opt(params, "enabled")?,
                param_overrides: parse_param_overrides(params, "param_overrides")?,
                texture_overrides: parse_texture_overrides(params, "texture_overrides")?,
                ..LayerSlotPatch::default()
            };
            if let Some(set_param) = params.get("set_param") {
                let Some(obj) = set_param.as_object() else {
                    return Err(RpcError::invalid_params("`set_param` must be { name, value }"));
                };
                let pname = obj
                    .get("name")
                    .and_then(Value::as_str)
                    .ok_or_else(|| RpcError::invalid_params("`set_param.name` (string) is required"))?;
                let pval = obj
                    .get("value")
                    .ok_or_else(|| RpcError::invalid_params("`set_param.value` is required"))?;
                patch
                    .set_params
                    .insert(pname.to_string(), parse_param_value(pval, "`set_param.value`")?);
            }
            if let Some(clear_param) = str_param(params, "clear_param") {
                patch.clear_params.push(clear_param.to_string());
            }
            if let Some(set_tex) = params.get("set_texture") {
                let Some(obj) = set_tex.as_object() else {
                    return Err(RpcError::invalid_params("`set_texture` must be { name, path }"));
                };
                let tname = obj
                    .get("name")
                    .and_then(Value::as_str)
                    .ok_or_else(|| RpcError::invalid_params("`set_texture.name` (string) is required"))?;
                let tpath = obj
                    .get("path")
                    .and_then(Value::as_str)
                    .ok_or_else(|| RpcError::invalid_params("`set_texture.path` (string) is required"))?;
                patch.set_textures.insert(tname.to_string(), tpath.to_string());
            }
            if let Some(clear_tex) = str_param(params, "clear_texture") {
                patch.clear_textures.push(clear_tex.to_string());
            }
            edit_stack_set(world, entry, patch, None)
        }
        other => {
            return Err(RpcError::invalid_params(format!(
                "unknown stack op `{other}` (add, remove, move, set)"
            )));
        }
    };
    result.map_err(layer_refused)?;
    let mut editor = world.resource_mut::<MatGraphEditor>();
    let (ok, errors, warnings) = errors_json(&mut editor);
    let diag = editor.diagnostics().clone();
    let (layers, _) = layers_json(&editor);
    let permutation_changed = match (before_key, diag.key) {
        (Some(a), Some(b)) => a != b,
        (None, Some(_)) | (Some(_), None) => true,
        (None, None) => false,
    };
    let mut out = json!({
        "op": op,
        "revision": editor.revision,
        "ok": ok,
        "errors": errors,
        "warnings": warnings,
        "layers": layers,
        "key": diag.key.map(|k| format!("{k:016x}")),
        "graph_hash": diag.graph_hash.map(|k| format!("{k:016x}")),
        "permutation_changed": permutation_changed,
    });
    if let (Some(map), Value::Object(extra)) = (out.as_object_mut(), extra) {
        map.extend(extra);
    }
    Ok(out)
}

/// The instance overrides a reset clears: the parameters and textures of entry `entry` (every
/// entry when `None`) that `instance` overrides, by their composed names.
fn overridden_layer_names(
    report: &regia_matgraph::LayerStackReport,
    instance: &regia_matgraph::MaterialInstance,
    entry: Option<usize>,
) -> (Vec<String>, Vec<String>) {
    let entries = report
        .entries
        .iter()
        .filter(|e| entry.is_none_or(|i| e.index == i));
    let mut params = Vec::new();
    let mut textures = Vec::new();
    for resolved in entries {
        params.extend(
            resolved
                .param_names
                .values()
                .filter(|scoped| instance.params.contains_key(*scoped))
                .cloned(),
        );
        textures.extend(
            resolved
                .texture_names
                .values()
                .filter(|scoped| instance.textures.contains_key(*scoped))
                .cloned(),
        );
    }
    (params, textures)
}

/// `editor.matgraph_stack_reset`.
fn matgraph_stack_reset(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let entry = parse_usize(params, "entry", false)?;
    let (parent, names, textures) = {
        let editor = open_editor(world)?;
        let DocMode::Instance(instance) = &editor.doc.mode else {
            return Err(layer_refused(
                "only an instance tab resets layer overrides to its parent".to_string(),
            ));
        };
        let len = editor.doc.graph.layers.len();
        if len == 0 {
            return Err(layer_refused(
                "the parent material has no layer stack".to_string(),
            ));
        }
        if let Some(index) = entry
            && index >= len
        {
            return Err(layer_refused(format!(
                "layer index {index} is out of range (stack has {len} entries)"
            )));
        }
        let options = LayerComposeOptions {
            preview: LayerPreviewMode::Full,
            missing_policy: MissingLayerPolicy::SkipUpperWithWarning,
        };
        let dir = editor.graph_dir();
        let composed = compose_editor_layers(
            &editor.doc.graph,
            dir.as_deref(),
            editor.root.as_deref(),
            &editor.live_functions(),
            &options,
        )
        .map_err(|errs| {
            layer_refused(
                errs.iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join("; "),
            )
        })?;
        let (names, textures) = overridden_layer_names(&composed.report, instance, entry);
        (composed.graph, names, textures)
    };
    let cleared: Vec<String> = names.iter().chain(&textures).cloned().collect();
    if !cleared.is_empty() {
        super::edit(world, "reset layer overrides", None, move |d| {
            for name in &names {
                d.set_param_override_against(&parent, name, None)?;
            }
            for name in &textures {
                d.set_texture_override_against(&parent, name, None)?;
            }
            Ok(())
        })
        .map_err(layer_refused)?;
    }
    let editor = world.resource::<MatGraphEditor>();
    Ok(json!({
        "revision": editor.revision,
        "entry": entry,
        "cleared": cleared,
    }))
}
