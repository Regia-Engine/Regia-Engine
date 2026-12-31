// SPDX-License-Identifier: MPL-2.0
//! Material layer stack editing, resolution, and undo integration for the material graph editor
//! (MAT-10, `docs/specs/80-matgraph-remainder.md` § 14, ADR-14904).
//!
//! Every document mutation goes through [`edit`] so it lands on the editor's single global
//! [`crate::command::UndoStack`].

use std::collections::BTreeMap;
use std::path::Path;

use regia_ecs::prelude::*;
use regia_matgraph::{
    ComposedLayerStack, LayerComposeOptions, LayerPreviewMode, LayerReadError, LayerStackError,
    MAX_MATERIAL_LAYERS, MaterialGraph, MaterialLayerSlot, MissingLayerPolicy, ParamValue,
    compose_layer_stack, compose_layer_stack_with_base_fallback,
};

use super::edit;
use super::model::{DocMode, LiveFunctions, MatGraphDoc, READ_ONLY, graph_file_path};

/// Partial update applied to one [`MaterialLayerSlot`] by [`stack_set`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LayerSlotPatch {
    /// New slot display name.
    pub name: Option<String>,
    /// New project-relative `.matlayer.ron` asset path.
    pub layer: Option<String>,
    /// `Some(Some(ref))` sets the blend function/path; `Some(None)` clears it.
    pub blend: Option<Option<String>>,
    /// `Some(Some(node))` sets `mask_node`; `Some(None)` clears it.
    pub mask_node: Option<Option<String>>,
    /// New scalar blend weight in `0..=1`.
    pub weight: Option<f32>,
    /// New enabled flag (entry `0` must stay `true`).
    pub enabled: Option<bool>,
    /// Full replacement of `param_overrides`.
    pub param_overrides: Option<BTreeMap<String, ParamValue>>,
    /// Individual parameter overrides to insert or update.
    pub set_params: BTreeMap<String, ParamValue>,
    /// Parameter override keys to remove.
    pub clear_params: Vec<String>,
    /// Full replacement of `texture_overrides`.
    pub texture_overrides: Option<BTreeMap<String, String>>,
    /// Individual texture overrides to insert or update.
    pub set_textures: BTreeMap<String, String>,
    /// Texture override keys to remove.
    pub clear_textures: Vec<String>,
}

fn ensure_graph_mode(doc: &MatGraphDoc) -> Result<(), String> {
    match doc.mode {
        DocMode::Graph => Ok(()),
        DocMode::Instance(_) => Err(format!(
            "{READ_ONLY}this is an instance: structural layer stack edits belong to its parent graph; override layer parameters on the instance instead"
        )),
        DocMode::Function(_) => Err("material functions do not have a layer stack".to_string()),
    }
}

fn validate_project_relative(path: &str, field: &str) -> Result<(), String> {
    if path.trim().is_empty() {
        return Err(format!("`{field}` cannot be empty"));
    }
    graph_file_path(None, None, path).map(|_| ())
}

/// Checks a blend reference: a function name of the graph, or a project-relative path (anything
/// with a separator or a drive colon).
fn validate_blend(blend: &str) -> Result<(), String> {
    if blend.contains(['/', '\\', ':']) {
        validate_project_relative(blend, "blend")?;
    }
    Ok(())
}

/// Checks every path of a texture override map.
fn validate_texture_overrides(overrides: &BTreeMap<String, String>) -> Result<(), String> {
    overrides
        .values()
        .try_for_each(|path| validate_project_relative(path, "texture_override"))
}

/// Derives a unique default slot name from `layer_path` (for example `"moss"` from
/// `"assets/materials/moss.matlayer.ron"`).
#[must_use]
pub fn fresh_slot_name(doc: &MatGraphDoc, layer_path: &str) -> String {
    let file = Path::new(layer_path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("layer");
    let stem = file
        .strip_suffix(".matlayer.ron")
        .or_else(|| file.strip_suffix(".ron"))
        .unwrap_or(file);
    let mut base: String = stem
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if base.is_empty() {
        base.push_str("layer");
    }
    if !doc.graph.layers.iter().any(|s| s.name == base) {
        return base;
    }
    for n in 2u32.. {
        let candidate = format!("{base}_{n}");
        if !doc.graph.layers.iter().any(|s| s.name == candidate) {
            return candidate;
        }
    }
    unreachable!("u32 sequence exhausted")
}

/// Adds one [`MaterialLayerSlot`] to `doc.graph.layers` at `at` (default: top of stack).
///
/// Enforces [`MAX_MATERIAL_LAYERS`], unique names, project-relative asset paths, finite weights
/// in `0..=1`, finite overrides, and base-layer invariants (cannot insert below entry `0`, and
/// entry `0` must stay enabled).
///
/// # Errors
///
/// Returns a human-readable refusal message when any invariant is violated.
pub fn stack_add(
    doc: &mut MatGraphDoc,
    mut slot: MaterialLayerSlot,
    at: Option<usize>,
) -> Result<usize, String> {
    ensure_graph_mode(doc)?;
    if doc.graph.layers.len() >= MAX_MATERIAL_LAYERS {
        return Err(format!(
            "layer stack already has {MAX_MATERIAL_LAYERS} entries (the maximum)"
        ));
    }
    validate_project_relative(&slot.layer, "layer")?;
    if let Some(ref blend) = slot.blend {
        validate_blend(blend)?;
    }
    validate_texture_overrides(&slot.texture_overrides)?;
    if !(slot.weight.is_finite() && (0.0..=1.0).contains(&slot.weight)) {
        return Err(format!("weight {} must be finite and in 0..=1", slot.weight));
    }
    for (k, v) in &slot.param_overrides {
        if !v.is_finite() {
            return Err(format!("parameter override `{k}` is not finite"));
        }
    }
    if slot.name.trim().is_empty() {
        slot.name = fresh_slot_name(doc, &slot.layer);
    } else if doc.graph.layers.iter().any(|s| s.name == slot.name) {
        return Err(format!("a layer entry named `{}` already exists", slot.name));
    }
    let idx = if doc.graph.layers.is_empty() {
        if at.is_some_and(|i| i > 0) {
            return Err("first layer must be inserted at index 0 (base layer)".to_string());
        }
        if !slot.enabled {
            return Err("the base layer (entry 0) cannot be disabled".to_string());
        }
        0
    } else {
        let target = at.unwrap_or(doc.graph.layers.len());
        if target == 0 {
            return Err("cannot insert at or below the base layer (entry 0)".to_string());
        }
        if target > doc.graph.layers.len() {
            return Err(format!(
                "insert index {target} is out of range (stack has {} entries)",
                doc.graph.layers.len()
            ));
        }
        target
    };
    doc.graph.layers.insert(idx, slot);
    Ok(idx)
}

/// Removes stack entry `index` from `doc.graph.layers`.
///
/// Removing entry `0` (the base layer) is refused while upper layers exist; removing the sole
/// entry `0` returns the material to an unlayered graph.
///
/// # Errors
///
/// Refused on non-graph documents, out-of-range indices, or removing the base layer under upper
/// entries.
pub fn stack_remove(doc: &mut MatGraphDoc, index: usize) -> Result<MaterialLayerSlot, String> {
    ensure_graph_mode(doc)?;
    if index >= doc.graph.layers.len() {
        return Err(format!(
            "layer index {index} is out of range (stack has {} entries)",
            doc.graph.layers.len()
        ));
    }
    if index == 0 && doc.graph.layers.len() > 1 {
        return Err(
            "the base layer (entry 0) cannot be removed while upper layers exist; swap its layer asset or remove upper entries first"
                .to_string(),
        );
    }
    Ok(doc.graph.layers.remove(index))
}

/// Reorders stack entry `from` to `to`.
///
/// Refuses moving entry `0` (base layer) or moving any upper entry onto index `0`.
///
/// # Errors
///
/// Refused on non-graph documents, out-of-range indices, or base-layer moves.
pub fn stack_move(doc: &mut MatGraphDoc, from: usize, to: usize) -> Result<(), String> {
    ensure_graph_mode(doc)?;
    let len = doc.graph.layers.len();
    if from >= len {
        return Err(format!(
            "layer index {from} is out of range (stack has {len} entries)"
        ));
    }
    if to >= len {
        return Err(format!(
            "destination index {to} is out of range (stack has {len} entries)"
        ));
    }
    if from == 0 || to == 0 {
        return Err("the base layer (entry 0) stays at the bottom and cannot be moved".to_string());
    }
    if from != to {
        let item = doc.graph.layers.remove(from);
        doc.graph.layers.insert(to, item);
    }
    Ok(())
}

/// Updates fields and overrides of stack entry `index`.
///
/// Validates all fields before mutating so a rejected edit leaves the document unchanged.
///
/// # Errors
///
/// Refused on non-graph documents, out-of-range indices, invalid values, duplicate names, or
/// disabling entry `0`.
pub fn stack_set(doc: &mut MatGraphDoc, index: usize, patch: LayerSlotPatch) -> Result<(), String> {
    ensure_graph_mode(doc)?;
    if index >= doc.graph.layers.len() {
        return Err(format!(
            "layer index {index} is out of range (stack has {} entries)",
            doc.graph.layers.len()
        ));
    }
    let mut updated = doc.graph.layers[index].clone();
    if let Some(name) = patch.name {
        if name.trim().is_empty() {
            return Err("layer entry name cannot be empty".to_string());
        }
        if doc
            .graph
            .layers
            .iter()
            .enumerate()
            .any(|(i, s)| i != index && s.name == name)
        {
            return Err(format!("a layer entry named `{name}` already exists"));
        }
        updated.name = name;
    }
    if let Some(layer) = patch.layer {
        validate_project_relative(&layer, "layer")?;
        updated.layer = layer;
    }
    if let Some(blend) = patch.blend {
        if let Some(ref b) = blend {
            validate_blend(b)?;
        }
        updated.blend = blend.filter(|s| !s.trim().is_empty());
    }
    if let Some(mask_node) = patch.mask_node {
        updated.mask_node = mask_node.filter(|s| !s.trim().is_empty());
    }
    if let Some(weight) = patch.weight {
        if !(weight.is_finite() && (0.0..=1.0).contains(&weight)) {
            return Err(format!("weight {weight} must be finite and in 0..=1"));
        }
        updated.weight = weight;
    }
    if let Some(enabled) = patch.enabled {
        if index == 0 && !enabled {
            return Err("the base layer (entry 0) cannot be disabled".to_string());
        }
        updated.enabled = enabled;
    }
    if let Some(overrides) = patch.param_overrides {
        for (k, v) in &overrides {
            if !v.is_finite() {
                return Err(format!("parameter override `{k}` is not finite"));
            }
        }
        updated.param_overrides = overrides;
    }
    for (k, v) in patch.set_params {
        if !v.is_finite() {
            return Err(format!("parameter override `{k}` is not finite"));
        }
        updated.param_overrides.insert(k, v);
    }
    for k in patch.clear_params {
        updated.param_overrides.remove(&k);
    }
    if let Some(overrides) = patch.texture_overrides {
        validate_texture_overrides(&overrides)?;
        updated.texture_overrides = overrides;
    }
    for (k, path) in patch.set_textures {
        validate_project_relative(&path, "texture_override")?;
        updated.texture_overrides.insert(k, path);
    }
    for k in patch.clear_textures {
        updated.texture_overrides.remove(&k);
    }
    doc.graph.layers[index] = updated;
    Ok(())
}

/// Undoable world command: adds a layer slot on the editor's shared [`crate::command::UndoStack`].
///
/// # Errors
///
/// As [`stack_add`].
pub fn edit_stack_add(
    world: &mut World,
    slot: MaterialLayerSlot,
    at: Option<usize>,
) -> Result<usize, String> {
    edit(world, "add material layer", None, move |d| stack_add(d, slot, at))
}

/// Undoable world command: removes a layer slot on the editor's shared [`crate::command::UndoStack`].
///
/// # Errors
///
/// As [`stack_remove`].
pub fn edit_stack_remove(world: &mut World, index: usize) -> Result<MaterialLayerSlot, String> {
    edit(world, "remove material layer", None, move |d| {
        stack_remove(d, index)
    })
}

/// Undoable world command: reorders a layer slot on the editor's shared [`crate::command::UndoStack`].
///
/// # Errors
///
/// As [`stack_move`].
pub fn edit_stack_move(world: &mut World, from: usize, to: usize) -> Result<(), String> {
    edit(world, "reorder material layer", None, move |d| {
        stack_move(d, from, to)
    })
}

/// Undoable world command: edits a layer slot on the editor's shared [`crate::command::UndoStack`].
///
/// Pass a `merge_key` to coalesce continuous slider drags (for example weight or tint drags).
///
/// # Errors
///
/// As [`stack_set`].
pub fn edit_stack_set(
    world: &mut World,
    index: usize,
    patch: LayerSlotPatch,
    merge_key: Option<String>,
) -> Result<(), String> {
    edit(world, "edit material layer", merge_key, move |d| {
        stack_set(d, index, patch)
    })
}

/// Reads a project-relative `.matlayer.ron` or `.matfunc.ron` file for stack composition,
/// preferring open live function tabs when a `.matfunc.ron` blend is open in the editor.
fn read_editor_layer_file(
    dir: Option<&Path>,
    root: Option<&Path>,
    live: &LiveFunctions,
    path: &str,
) -> Result<String, LayerReadError> {
    let full = graph_file_path(dir, root, path).map_err(LayerReadError::Io)?;
    if let Some(live_fn) = live.get(&full) {
        return live_fn.to_ron().map_err(|e| LayerReadError::Io(e.to_string()));
    }
    if let Ok(canon) = std::fs::canonicalize(&full)
        && let Some((_, live_fn)) = live
            .iter()
            .find(|(p, _)| std::fs::canonicalize(p).ok().as_ref() == Some(&canon))
    {
        return live_fn.to_ron().map_err(|e| LayerReadError::Io(e.to_string()));
    }
    match std::fs::read_to_string(&full) {
        Ok(text) => Ok(text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            Err(LayerReadError::NotFound(full.display().to_string()))
        }
        Err(e) => Err(LayerReadError::Io(format!("{}: {e}", full.display()))),
    }
}

/// Composes `graph.layers` against files resolved from `dir`/`root` and open `live` function tabs.
///
/// # Errors
///
/// Returns every [`LayerStackError`] produced by validation or asset resolution.
pub fn compose_editor_layers(
    graph: &MaterialGraph,
    dir: Option<&Path>,
    root: Option<&Path>,
    live: &LiveFunctions,
    options: &LayerComposeOptions,
) -> Result<ComposedLayerStack, Vec<LayerStackError>> {
    compose_layer_stack(
        graph,
        &mut |path| read_editor_layer_file(dir, root, live, path),
        options,
    )
}

/// Composes `graph.layers` for preview with base-layer fallback when an upper entry fails in
/// [`LayerPreviewMode::Full`].
///
/// # Errors
///
/// Fails if even the base layer cannot be composed.
pub fn compose_editor_layers_preview(
    graph: &MaterialGraph,
    dir: Option<&Path>,
    root: Option<&Path>,
    live: &LiveFunctions,
    mode: LayerPreviewMode,
) -> Result<(ComposedLayerStack, Vec<LayerStackError>), Vec<LayerStackError>> {
    let options = LayerComposeOptions {
        preview: mode,
        missing_policy: MissingLayerPolicy::SkipUpperWithWarning,
    };
    compose_layer_stack_with_base_fallback(
        graph,
        &mut |path| read_editor_layer_file(dir, root, live, path),
        &options,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every way an override path or a blend reference enters the stack refuses a path that leaves
    /// the project, as `set_textures` does, and leaves the document as it was.
    #[test]
    fn stack_refuses_texture_overrides_and_blends_outside_the_project() {
        let base = || MaterialLayerSlot::new("base", "assets/base.matlayer.ron");
        let outside = || BTreeMap::from([("albedo".to_string(), "../outside.png".to_string())]);
        let mut doc = MatGraphDoc::default();
        let mut slot = base();
        slot.texture_overrides = outside();
        assert!(stack_add(&mut doc, slot, None).is_err());
        for blend in ["..\\outside.matfunc.ron", "C:outside.matfunc.ron"] {
            let mut slot = base();
            slot.blend = Some(blend.to_string());
            assert!(stack_add(&mut doc, slot, None).is_err(), "{blend}");
        }
        assert!(doc.graph.layers.is_empty());

        stack_add(&mut doc, base(), None).expect("add");
        let before = doc.clone();
        let patch = LayerSlotPatch {
            texture_overrides: Some(outside()),
            ..Default::default()
        };
        assert!(stack_set(&mut doc, 0, patch).is_err());
        for blend in ["..\\outside.matfunc.ron", "C:outside.matfunc.ron"] {
            let patch = LayerSlotPatch {
                blend: Some(Some(blend.to_string())),
                ..Default::default()
            };
            assert!(stack_set(&mut doc, 0, patch).is_err(), "{blend}");
        }
        assert_eq!(doc, before);

        // A function name and project paths still pass.
        let patch = LayerSlotPatch {
            blend: Some(Some("wear".to_string())),
            texture_overrides: Some(BTreeMap::from([("albedo".into(), "assets/a.png".into())])),
            ..Default::default()
        };
        stack_set(&mut doc, 0, patch).expect("set");
    }
}
