// SPDX-License-Identifier: MPL-2.0
//! Shared material values panel and the material-graph node body for one shared entry.
//!
//! Document edits go through `shared_values` onto the editor's single undo stack.
//! Selection, the delete confirmation, and range drafts are view state and stay off that stack.
//! Reference counts come from `SharedValuesEditor::cached_refs`, refreshed on open, save, and
//! structural edits, not while a default slider is moving.

use std::collections::{BTreeMap, BTreeSet};

use egui::StrokeKind;
use regia_ecs::prelude::*;
use regia_matgraph::{
    MAX_SHARED_PARAM_SETS_PER_MATERIAL, MAX_SHARED_PARAMS, MaterialGraph, MaterialParamSet, Node, ParamRange,
    ParamValue, SharedMaterialValues, SharedParamDecl, SharedParamScope, ValueType,
};

use super::shared_values::{
    self, SharedValueReference, SharedValuesEditor, delete_entry, refresh_cached_refs, rename_entry,
    reorder_entry, save_set, set_entry_default, set_entry_metadata, set_header, set_scope,
};
use super::{MatGraphEditor, PendingEdit};
use crate::agent_parity::{self, EditorAction};
use crate::editor_layout::{LayoutRequest, LayoutRequests};
use crate::shell::Panel;

/// View state for the shared material values panel. Not an undo command.
#[derive(Resource, Clone, Debug, Default)]
pub struct SharedValuesUiState {
    pending_delete: Option<String>,
    selected: Option<String>,
    /// Min, max, and step drafts, parallel to `order`, committed when the pointer is released.
    range_rows: Vec<RangeDraft>,
    /// Committed entry names. Rebuilt only when the name list changes.
    order: Vec<String>,
    header_name: String,
    header_desc: String,
    /// Parallel to `order`. Holds typed text so a field survives the next frame.
    rename_draft: Vec<String>,
    category_draft: Vec<String>,
    tooltip_draft: Vec<String>,
    refs_stamp: u64,
    refs_ready: bool,
    refs_cache: Vec<SharedValueReference>,
    toast: String,
}

#[derive(Clone, Copy, Debug)]
struct RangeDraft {
    min: f32,
    max: f32,
    step: f32,
    touched: bool,
}

/// In-memory shared sets for one material-graph frame. Built from the registry, not a project scan.
#[derive(Clone, Debug, Default)]
pub(crate) struct SharedFrame {
    /// Alias or path strings the set dropdown can offer.
    options: Vec<String>,
    /// Alias to the project-relative path it names.
    aliases: BTreeMap<String, String>,
    /// Entry names keyed by alias and by path.
    entries: BTreeMap<String, Vec<String>>,
    /// Live values keyed by set string, then entry. Nested maps look up with `&str` (no key alloc).
    live: BTreeMap<String, BTreeMap<String, ParamValue>>,
    /// Set strings that resolve to a registered set or the open asset.
    known: BTreeSet<String>,
    /// The graph reads more sets than one material may bind.
    over_budget: bool,
    /// The document revision the frame was taken at (typed text belongs to it).
    revision: u64,
}

impl SharedFrame {
    /// The path an alias names, or `set` when it is already a path.
    #[must_use]
    pub(crate) fn resolve<'a>(&'a self, set: &'a str) -> &'a str {
        self.aliases.get(set).map_or(set, String::as_str)
    }

    /// True when `set` is non-empty and neither it nor its alias target is registered.
    #[must_use]
    pub(crate) fn missing(&self, set: &str) -> bool {
        if set.is_empty() {
            return false;
        }
        let resolved = self.resolve(set);
        !self.known.contains(set) && !self.known.contains(resolved)
    }

    fn live_value(&self, set: &str, entry: &str) -> Option<ParamValue> {
        let direct = self.live.get(set).and_then(|entries| entries.get(entry)).copied();
        if direct.is_some() {
            return direct;
        }
        let resolved = self.resolve(set);
        if resolved == set {
            None
        } else {
            self.live
                .get(resolved)
                .and_then(|entries| entries.get(entry))
                .copied()
        }
    }
}

/// Copies registered sets, the open asset, and this graph's aliases into a frame snapshot.
#[must_use]
pub(crate) fn snapshot(world: &World, graph: &MaterialGraph, revision: u64) -> SharedFrame {
    let mut frame = SharedFrame {
        revision,
        ..SharedFrame::default()
    };
    let (open_key, open_entries) = {
        let open = world
            .get_resource::<SharedValuesEditor>()
            .filter(|editor| editor.is_open());
        let key = open.and_then(|editor| editor.key().map(str::to_string));
        let entries = open
            .map(|editor| editor.doc.params.iter().map(|param| param.name.clone()).collect())
            .unwrap_or_default();
        (key, entries)
    };
    if let Some(shared) = world.get_resource::<SharedMaterialValues>() {
        for summary in shared.list_sets() {
            frame.known.insert(summary.key.clone());
            let names = shared
                .asset(&summary.key)
                .map(|asset| asset.params.iter().map(|param| param.name.clone()).collect())
                .unwrap_or_else(Vec::new);
            for name in &names {
                if let Ok(value) = shared.get(&summary.key, name) {
                    frame
                        .live
                        .entry(summary.key.clone())
                        .or_default()
                        .insert(name.clone(), value);
                }
            }
            frame.entries.insert(summary.key.clone(), names);
        }
    }
    if let Some(key) = &open_key {
        frame.known.insert(key.clone());
        frame.entries.entry(key.clone()).or_insert(open_entries);
    }
    for (alias, path) in &graph.shared_param_sets {
        frame.aliases.insert(alias.clone(), path.clone());
        frame.known.insert(alias.clone());
        if frame.known.contains(path) {
            frame.known.insert(path.clone());
        }
        if let Some(names) = frame.entries.get(path).cloned() {
            frame.entries.insert(alias.clone(), names.clone());
            let aliased = frame.live.get(path).map(|values| {
                let mut aliased = BTreeMap::new();
                for name in &names {
                    if let Some(value) = values.get(name).copied() {
                        aliased.insert(name.clone(), value);
                    }
                }
                aliased
            });
            if let Some(aliased) = aliased
                && !aliased.is_empty()
            {
                frame.live.insert(alias.clone(), aliased);
            }
        }
    }
    let mut options: BTreeSet<String> = frame.known.clone();
    options.extend(frame.aliases.keys().cloned());
    frame.options = options.into_iter().collect();
    let mut resolved = BTreeSet::new();
    for node in graph.nodes.values() {
        if let Node::SharedParam { set, .. } = node
            && !set.is_empty()
        {
            let path = graph
                .shared_param_sets
                .get(set)
                .cloned()
                .unwrap_or_else(|| set.clone());
            resolved.insert(path);
        }
    }
    frame.over_budget = resolved.len() > MAX_SHARED_PARAM_SETS_PER_MATERIAL;
    frame
}

/// Draws the Shared Material Values panel.
pub fn shared_values_panel(ui: &mut egui::Ui, world: &mut World) {
    let _span = tracing::info_span!(target: "regia_editor", "shared_values_panel").entered();
    world.get_resource_or_insert_with(SharedValuesUiState::default);
    let mut state = std::mem::take(&mut *world.resource_mut::<SharedValuesUiState>());
    draw_panel(ui, world, &mut state);
    if ui.input(|input| input.pointer.any_released()) {
        commit_range_drafts(world, &mut state);
        if let Some(mut stack) = world.get_resource_mut::<crate::command::UndoStack>() {
            stack.seal();
        }
    }
    *world.resource_mut::<SharedValuesUiState>() = state;
}

fn reuse_string(buf: &mut String, source: &str) {
    if buf == source {
        return;
    }
    buf.clear();
    buf.push_str(source);
}

/// Rebuilds name and text buffers when entries are added, removed, or renamed.
/// A default edit does not change names, so this returns without allocating.
fn sync_structure(world: &World, state: &mut SharedValuesUiState) {
    let Some(editor) = world
        .get_resource::<SharedValuesEditor>()
        .filter(|editor| editor.is_open())
    else {
        if !state.order.is_empty() {
            state.order.clear();
            state.rename_draft.clear();
            state.category_draft.clear();
            state.tooltip_draft.clear();
            state.range_rows.clear();
        }
        return;
    };
    let same = state.order.len() == editor.doc.params.len()
        && state
            .order
            .iter()
            .zip(editor.doc.params.iter())
            .all(|(name, param)| name == &param.name);
    if same {
        // Names did not change. Refresh range widgets from the document unless a drag is in progress,
        // so undo of a range edit shows up without rebuilding the name list.
        for (row, param) in state.range_rows.iter_mut().zip(editor.doc.params.iter()) {
            if row.touched {
                continue;
            }
            let min = param.range.map(|range| range.min).unwrap_or(0.0);
            let max = param.range.map(|range| range.max).unwrap_or(1.0);
            let step = param.range.map(|range| range.step).unwrap_or(0.0);
            if row.min != min || row.max != max || row.step != step {
                row.min = min;
                row.max = max;
                row.step = step;
            }
        }
        return;
    }
    state.order.clear();
    state.rename_draft.clear();
    state.category_draft.clear();
    state.tooltip_draft.clear();
    state.range_rows.clear();
    for param in &editor.doc.params {
        state.order.push(param.name.clone());
        state.rename_draft.push(param.name.clone());
        state.category_draft.push(param.category.clone());
        state.tooltip_draft.push(param.tooltip.clone());
        state.range_rows.push(RangeDraft {
            min: param.range.map(|range| range.min).unwrap_or(0.0),
            max: param.range.map(|range| range.max).unwrap_or(1.0),
            step: param.range.map(|range| range.step).unwrap_or(0.0),
            touched: false,
        });
    }
}

fn sync_refs(world: &World, state: &mut SharedValuesUiState) {
    let Some(editor) = world.get_resource::<SharedValuesEditor>() else {
        return;
    };
    if state.refs_ready && state.refs_stamp == editor.refs_stamp() {
        return;
    }
    state.refs_cache.clone_from(&editor.cached_refs);
    state.refs_stamp = editor.refs_stamp();
    state.refs_ready = true;
}

fn sync_toast(world: &World, state: &mut SharedValuesUiState) {
    let source = world
        .get_resource::<SharedValuesEditor>()
        .map(|editor| editor.toast.as_str())
        .unwrap_or("");
    reuse_string(&mut state.toast, source);
}

fn draw_panel(ui: &mut egui::Ui, world: &mut World, state: &mut SharedValuesUiState) {
    let accents = crate::theme::ui_tokens(ui.ctx()).accents;
    sync_structure(world, state);
    sync_refs(world, state);
    sync_toast(world, state);
    handle_keys(ui, world, state);
    let open = world
        .get_resource::<SharedValuesEditor>()
        .is_some_and(|editor| editor.is_open());
    ui.heading(tr!(
        "ed-matgraph-editor-shared-values-heading",
        "Shared material values"
    ));
    if !open {
        ui.label(tr!(
            "ed-matgraph-editor-shared-values-none-open",
            "No shared material values set is open."
        ));
    } else {
        draw_header(ui, world, state);
        draw_scope(ui, world);
    }
    ui.separator();
    draw_add_row(ui, world, open);
    if open {
        draw_entries(ui, world, state);
        ui.separator();
        draw_references(ui, world, state);
        draw_delete_dialog(ui, world, state);
    }
    ui.separator();
    let save = agent_parity::action_enabled(ui, open, &agent_parity::SHARED_SAVE, None);
    if save.clicked()
        && let Err(err) = save_set(world, None)
    {
        set_toast(world, err);
    }
    if !state.toast.is_empty() {
        let color = if state.toast.starts_with("created")
            || state.toast.starts_with("opened")
            || state.toast.starts_with("saved")
        {
            accents.ok
        } else {
            accents.error_text
        };
        ui.colored_label(color, &state.toast);
    }
}

fn handle_keys(ui: &mut egui::Ui, world: &mut World, state: &mut SharedValuesUiState) {
    let escape = ui.input(|input| input.key_pressed(egui::Key::Escape));
    let up = ui.input(|input| input.key_pressed(egui::Key::ArrowUp));
    let down = ui.input(|input| input.key_pressed(egui::Key::ArrowDown));
    let delete = ui.input(|input| input.key_pressed(egui::Key::Delete));
    if escape {
        state.pending_delete = None;
    }
    if ui.ctx().egui_wants_keyboard_input() {
        return;
    }
    if (up || down) && !state.order.is_empty() {
        let index = state
            .selected
            .as_ref()
            .and_then(|selected| state.order.iter().position(|name| name == selected));
        let next = match (index, down) {
            (None, _) => 0,
            (Some(index), true) => (index + 1).min(state.order.len() - 1),
            (Some(0), false) => 0,
            (Some(index), false) => index - 1,
        };
        if state.selected.as_deref() != state.order.get(next).map(String::as_str) {
            state.selected = state.order.get(next).cloned();
        }
    }
    if delete && let Some(name) = state.selected.clone() {
        arm_delete(world, state, &name);
    }
}

fn field_id(ui: &egui::Ui, salt: &str, index: usize) -> egui::Id {
    ui.make_persistent_id((salt, index))
}

#[cfg(test)]
fn remember_id(ui: &egui::Ui, key: &str, id: egui::Id) {
    ui.data_mut(|data| data.insert_temp(egui::Id::new(("shared-values-test", key)), id));
}

fn draw_header(ui: &mut egui::Ui, world: &mut World, state: &mut SharedValuesUiState) {
    let name_id = ui.make_persistent_id("sv-header-name");
    let desc_id = ui.make_persistent_id("sv-header-desc");
    #[cfg(test)]
    {
        remember_id(ui, "header-name", name_id);
        remember_id(ui, "header-desc", desc_id);
    }
    if !ui.memory(|memory| memory.has_focus(name_id))
        && state.header_name.is_empty()
        && let Some(editor) = world.get_resource::<SharedValuesEditor>()
    {
        reuse_string(&mut state.header_name, &editor.doc.name);
    }
    if !ui.memory(|memory| memory.has_focus(desc_id))
        && state.header_desc.is_empty()
        && let Some(editor) = world.get_resource::<SharedValuesEditor>()
    {
        reuse_string(&mut state.header_desc, &editor.doc.description);
    }
    ui.label(tr!("ed-matgraph-editor-shared-values-name", "Set name"));
    let name_edit = ui.add(
        crate::controls::floor_singleline(ui, &mut state.header_name)
            .id(name_id)
            .desired_width(220.0),
    );
    let name_lost = name_edit.lost_focus();
    let name_focused = name_edit.has_focus();
    let _ = crate::a11y_audit::name(
        name_edit,
        egui::WidgetType::TextEdit,
        &tr!("ed-matgraph-editor-shared-values-name", "Set name"),
    );
    ui.label(tr!("ed-matgraph-editor-shared-values-description", "Description"));
    let desc_edit = ui.add(
        crate::controls::floor_singleline(ui, &mut state.header_desc)
            .id(desc_id)
            .desired_width(280.0),
    );
    let desc_lost = desc_edit.lost_focus();
    let desc_focused = desc_edit.has_focus();
    let _ = crate::a11y_audit::name(
        desc_edit,
        egui::WidgetType::TextEdit,
        &tr!("ed-matgraph-editor-shared-values-description", "Description"),
    );
    if let Some(editor) = world.get_resource::<SharedValuesEditor>() {
        if !name_focused && !name_lost {
            reuse_string(&mut state.header_name, &editor.doc.name);
        }
        if !desc_focused && !desc_lost {
            reuse_string(&mut state.header_desc, &editor.doc.description);
        }
    }
    if name_lost || desc_lost {
        let current = world
            .get_resource::<SharedValuesEditor>()
            .map(|editor| (editor.doc.name.clone(), editor.doc.description.clone()));
        if current.is_some_and(|(name, desc)| name != state.header_name || desc != state.header_desc)
            && let Err(err) = set_header(world, state.header_name.clone(), state.header_desc.clone())
        {
            set_toast(world, err);
        }
    }
}

fn draw_scope(ui: &mut egui::Ui, world: &mut World) {
    let scope = world
        .get_resource::<SharedValuesEditor>()
        .map(|editor| editor.scope)
        .unwrap_or_default();
    ui.horizontal(|ui| {
        ui.label(tr!("ed-matgraph-editor-shared-values-scope", "Scope"));
        let project = tr!("ed-matgraph-editor-shared-values-scope-project", "Project");
        if agent_parity::action_selectable(
            ui,
            &agent_parity::SHARED_SCOPE_PROJECT,
            &project,
            scope == SharedParamScope::Project,
        )
        .clicked()
            && let Err(err) = set_scope(world, SharedParamScope::Project)
        {
            set_toast(world, err);
        }
        let level = tr!("ed-matgraph-editor-shared-values-scope-level", "Level");
        if agent_parity::action_selectable(
            ui,
            &agent_parity::SHARED_SCOPE_LEVEL,
            &level,
            scope == SharedParamScope::Level,
        )
        .clicked()
            && let Err(err) = set_scope(world, SharedParamScope::Level)
        {
            set_toast(world, err);
        }
    });
    if scope == SharedParamScope::Level {
        ui.label(tr!(
            "ed-matgraph-editor-shared-values-level-note",
            "Level scope resets when a level loads. The file does not store scope."
        ));
    }
}

fn draw_add_row(ui: &mut egui::Ui, world: &mut World, open: bool) {
    let len = world
        .get_resource::<SharedValuesEditor>()
        .filter(|editor| editor.is_open())
        .map(|editor| editor.doc.params.len())
        .unwrap_or(0);
    let room = open && len < MAX_SHARED_PARAMS;
    if !room && open {
        let accents = crate::theme::ui_tokens(ui.ctx()).accents;
        ui.colored_label(
            accents.log_warn,
            tr!(
                "ed-matgraph-editor-shared-values-full",
                "This set has { $count } entries, the maximum.",
                count = MAX_SHARED_PARAMS
            ),
        );
    }
    ui.horizontal(|ui| {
        add_button(
            ui,
            world,
            room,
            &agent_parity::SHARED_ADD_SCALAR,
            "scalar",
            ParamValue::Float(0.0),
        );
        add_button(
            ui,
            world,
            room,
            &agent_parity::SHARED_ADD_VEC2,
            "vec2",
            ParamValue::Vec2([0.0, 0.0]),
        );
        add_button(
            ui,
            world,
            room,
            &agent_parity::SHARED_ADD_VEC3,
            "vec3",
            ParamValue::Vec3([0.0, 0.0, 0.0]),
        );
        add_button(
            ui,
            world,
            room,
            &agent_parity::SHARED_ADD_COLOR,
            "color",
            ParamValue::Color([1.0, 1.0, 1.0]),
        );
        add_button(
            ui,
            world,
            room,
            &agent_parity::SHARED_ADD_VEC4,
            "vec4",
            ParamValue::Vec4([0.0, 0.0, 0.0, 0.0]),
        );
    });
}

fn add_button(
    ui: &mut egui::Ui,
    world: &mut World,
    enabled: bool,
    action: &EditorAction,
    base: &str,
    value: ParamValue,
) {
    if agent_parity::action_enabled(ui, enabled, action, None).clicked() {
        let name = {
            let editor = world.get_resource::<SharedValuesEditor>();
            editor
                .map(|editor| fresh_entry_name(&editor.doc, base))
                .unwrap_or_else(|| base.to_string())
        };
        if let Err(err) = shared_values::add_entry(world, SharedParamDecl::new(name, value)) {
            set_toast(world, err);
        }
    }
}

fn fresh_entry_name(doc: &MaterialParamSet, base: &str) -> String {
    if !doc.params.iter().any(|param| param.name == base) {
        return base.to_string();
    }
    for index in 2..10_000 {
        let candidate = format!("{base}_{index}");
        if !doc.params.iter().any(|param| param.name == candidate) {
            return candidate;
        }
    }
    format!("{base}_{}", doc.params.len().saturating_add(1))
}

fn draw_entries(ui: &mut egui::Ui, world: &mut World, state: &mut SharedValuesUiState) {
    let count = state.order.len();
    for index in 0..count {
        let selected = state.selected.as_deref() == Some(state.order[index].as_str());
        ui.group(|ui| {
            ui.horizontal(|ui| {
                let label = tr!(
                    "ed-matgraph-editor-shared-values-select-entry",
                    "Entry { $name }",
                    name = state.order[index].as_str()
                );
                if agent_parity::action_selectable(ui, &agent_parity::SHARED_SELECT_ENTRY, &label, selected)
                    .clicked()
                {
                    state.selected = Some(state.order[index].clone());
                }
                let up = agent_parity::action_enabled(ui, index > 0, &agent_parity::SHARED_MOVE_UP, None);
                if up.clicked() {
                    let name = state.order[index].clone();
                    if let Err(err) = reorder_entry(world, &name, index - 1) {
                        set_toast(world, err);
                    }
                }
                let down = agent_parity::action_enabled(
                    ui,
                    index + 1 < count,
                    &agent_parity::SHARED_MOVE_DOWN,
                    None,
                );
                if down.clicked() {
                    let name = state.order[index].clone();
                    if let Err(err) = reorder_entry(world, &name, index + 1) {
                        set_toast(world, err);
                    }
                }
                if agent_parity::action_button(ui, &agent_parity::SHARED_DELETE_ENTRY).clicked() {
                    let name = state.order[index].clone();
                    arm_delete(world, state, &name);
                }
            });
            draw_rename(ui, world, state, index);
            draw_default(ui, world, state, index);
            draw_metadata(ui, world, state, index);
        });
    }
}

fn draw_rename(ui: &mut egui::Ui, world: &mut World, state: &mut SharedValuesUiState, index: usize) {
    let id = field_id(ui, "sv-rename", index);
    #[cfg(test)]
    if index == 0 {
        remember_id(ui, "rename-0", id);
    }
    ui.label(tr!("ed-matgraph-editor-shared-values-rename", "Rename"));
    // egui reports `lost_focus` on the frame after the field gives up the keyboard.
    // Copying the document name before that frame would drop the typed text.
    let response = ui.add(
        crate::controls::floor_singleline(ui, &mut state.rename_draft[index])
            .id(id)
            .desired_width(120.0),
    );
    let lost = response.lost_focus();
    let focused = response.has_focus();
    let _ = crate::a11y_audit::name(
        response,
        egui::WidgetType::TextEdit,
        &tr!("ed-matgraph-editor-shared-values-rename-entry", "Rename entry"),
    );
    if lost {
        let committed = state.order.get(index).cloned().unwrap_or_default();
        let typed = state.rename_draft.get(index).cloned().unwrap_or_default();
        if typed != committed
            && let Err(err) = rename_entry(world, &committed, &typed)
        {
            set_toast(world, err);
            if let Some(draft) = state.rename_draft.get_mut(index) {
                reuse_string(draft, &committed);
            }
        }
    } else if !focused {
        let committed = state.order.get(index).map(String::as_str).unwrap_or("");
        if let Some(draft) = state.rename_draft.get_mut(index) {
            reuse_string(draft, committed);
        }
    }
}

fn entry_value(world: &World, index: usize) -> Option<(ParamValue, Option<ParamRange>)> {
    let editor = world.get_resource::<SharedValuesEditor>()?;
    let param = editor.doc.params.get(index)?;
    Some((param.value, param.range))
}

fn draw_default(ui: &mut egui::Ui, world: &mut World, state: &SharedValuesUiState, index: usize) {
    let Some(name) = state.order.get(index).map(String::as_str) else {
        return;
    };
    let Some((value, range)) = entry_value(world, index) else {
        return;
    };
    let spoken = tr!(
        "ed-matgraph-editor-shared-values-default",
        "Default { $name }",
        name = name
    );
    match value {
        ParamValue::Float(value) => {
            let mut next = value;
            if number_widget(ui, &mut next, range, &spoken) {
                commit_default(world, name, ParamValue::Float(next));
            }
        }
        ParamValue::Vec2(value) => {
            let mut next = value;
            if vector_widgets(ui, &mut next, range, name) {
                commit_default(world, name, ParamValue::Vec2(next));
            }
        }
        ParamValue::Vec3(value) => {
            let mut next = value;
            if vector_widgets(ui, &mut next, range, name) {
                commit_default(world, name, ParamValue::Vec3(next));
            }
        }
        ParamValue::Vec4(value) => {
            let mut next = value;
            if vector_widgets(ui, &mut next, range, name) {
                commit_default(world, name, ParamValue::Vec4(next));
            }
        }
        ParamValue::Color(value) => {
            let mut rgb = value;
            let response = ui.color_edit_button_rgb(&mut rgb);
            let changed = response.changed();
            let _ = crate::a11y_audit::name(response, egui::WidgetType::Button, &spoken);
            if changed {
                commit_default(world, name, ParamValue::Color(rgb));
            }
        }
    }
}

fn vector_widgets<const N: usize>(
    ui: &mut egui::Ui,
    value: &mut [f32; N],
    range: Option<ParamRange>,
    name: &str,
) -> bool {
    let mut changed = false;
    for (index, slot) in value.iter_mut().enumerate() {
        let spoken = tr!(
            "ed-matgraph-editor-shared-values-component",
            "Default { $name } { $index }",
            name = name,
            index = index
        );
        changed |= number_widget(ui, slot, range, &spoken);
    }
    changed
}

fn number_widget(ui: &mut egui::Ui, value: &mut f32, range: Option<ParamRange>, spoken: &str) -> bool {
    let response = match range {
        Some(range) => ui.add(egui::Slider::new(value, range.min..=range.max)),
        None => ui.add(egui::DragValue::new(value).speed(0.01)),
    };
    let changed = response.changed();
    if range.is_some() {
        let _ = crate::a11y_audit::name(response, egui::WidgetType::Slider, spoken);
    } else {
        let _ = crate::a11y_audit::named_drag_value(response, spoken, f64::from(*value));
    }
    changed
}

fn commit_default(world: &mut World, name: &str, value: ParamValue) {
    // The same merge key coalesces one drag into one undo step. Pointer release seals the stack.
    if let Err(err) = set_entry_default(world, name, value, Some(format!("shared-default:{name}"))) {
        set_toast(world, err);
    }
}

fn draw_metadata(ui: &mut egui::Ui, world: &mut World, state: &mut SharedValuesUiState, index: usize) {
    let category_id = field_id(ui, "sv-category", index);
    let tooltip_id = field_id(ui, "sv-tooltip", index);
    if state.order.get(index).is_none() || state.range_rows.get(index).is_none() {
        return;
    }
    ui.label(tr!("ed-matgraph-editor-shared-values-category", "Category"));
    let category_edit = ui.add(
        crate::controls::floor_singleline(ui, &mut state.category_draft[index])
            .id(category_id)
            .desired_width(100.0),
    );
    let category_lost = category_edit.lost_focus();
    let category_focused = category_edit.has_focus();
    let _ = crate::a11y_audit::name(
        category_edit,
        egui::WidgetType::TextEdit,
        &tr!("ed-matgraph-editor-shared-values-category", "Category"),
    );
    if category_lost {
        let category = state.category_draft[index].clone();
        let name = state.order[index].clone();
        let committed = world
            .get_resource::<SharedValuesEditor>()
            .and_then(|editor| editor.doc.params.get(index).map(|param| param.category.clone()))
            .unwrap_or_default();
        if category != committed {
            commit_metadata(world, &name, Some(category), None, None);
        }
    } else if !category_focused
        && let Some(editor) = world.get_resource::<SharedValuesEditor>()
        && let Some(param) = editor.doc.params.get(index)
        && let Some(draft) = state.category_draft.get_mut(index)
    {
        reuse_string(draft, &param.category);
    }
    ui.label(tr!("ed-matgraph-editor-shared-values-tooltip", "Tooltip"));
    let tooltip_edit = ui.add(
        crate::controls::floor_singleline(ui, &mut state.tooltip_draft[index])
            .id(tooltip_id)
            .desired_width(180.0),
    );
    let tooltip_lost = tooltip_edit.lost_focus();
    let tooltip_focused = tooltip_edit.has_focus();
    let _ = crate::a11y_audit::name(
        tooltip_edit,
        egui::WidgetType::TextEdit,
        &tr!("ed-matgraph-editor-shared-values-tooltip", "Tooltip"),
    );
    if tooltip_lost {
        let tooltip = state.tooltip_draft[index].clone();
        let name = state.order[index].clone();
        let committed = world
            .get_resource::<SharedValuesEditor>()
            .and_then(|editor| editor.doc.params.get(index).map(|param| param.tooltip.clone()))
            .unwrap_or_default();
        if tooltip != committed {
            commit_metadata(world, &name, None, Some(tooltip), None);
        }
    } else if !tooltip_focused
        && let Some(editor) = world.get_resource::<SharedValuesEditor>()
        && let Some(param) = editor.doc.params.get(index)
        && let Some(draft) = state.tooltip_draft.get_mut(index)
    {
        reuse_string(draft, &param.tooltip);
    }
    let mut draft = state.range_rows[index];
    let min_label = tr!(
        "ed-matgraph-editor-shared-values-min-value",
        "Minimum { $name }",
        name = state.order[index].as_str()
    );
    ui.label(tr!("ed-matgraph-editor-shared-values-min", "Minimum"));
    if number_widget(ui, &mut draft.min, None, &min_label) {
        draft.touched = true;
    }
    let max_label = tr!(
        "ed-matgraph-editor-shared-values-max-value",
        "Maximum { $name }",
        name = state.order[index].as_str()
    );
    ui.label(tr!("ed-matgraph-editor-shared-values-max", "Maximum"));
    if number_widget(ui, &mut draft.max, None, &max_label) {
        draft.touched = true;
    }
    let step_label = tr!(
        "ed-matgraph-editor-shared-values-step-value",
        "Step { $name }",
        name = state.order[index].as_str()
    );
    ui.label(tr!("ed-matgraph-editor-shared-values-step", "Step"));
    if number_widget(ui, &mut draft.step, None, &step_label) {
        draft.touched = true;
    }
    state.range_rows[index] = draft;
}

fn commit_metadata(
    world: &mut World,
    name: &str,
    category: Option<String>,
    tooltip: Option<String>,
    range: Option<Option<ParamRange>>,
) {
    if let Err(err) = set_entry_metadata(world, name, category, tooltip, range) {
        set_toast(world, err);
    }
}

fn commit_range_drafts(world: &mut World, state: &mut SharedValuesUiState) {
    let touched: Vec<(String, RangeDraft)> = state
        .order
        .iter()
        .zip(state.range_rows.iter())
        .filter(|(_, draft)| draft.touched)
        .map(|(name, draft)| (name.clone(), *draft))
        .collect();
    for (name, draft) in touched {
        let range = ParamRange {
            min: draft.min,
            max: draft.max,
            step: draft.step,
        };
        if range.error().is_none() {
            commit_metadata(world, &name, None, None, Some(Some(range)));
        }
        if let Some(index) = state.order.iter().position(|entry| entry == &name)
            && let Some(stored) = state.range_rows.get_mut(index)
        {
            stored.touched = false;
        }
    }
}

fn draw_references(ui: &mut egui::Ui, world: &mut World, state: &SharedValuesUiState) {
    if agent_parity::action_button(ui, &agent_parity::SHARED_REFRESH_REFS).clicked() {
        refresh_cached_refs(world);
    }
    let materials = distinct_graphs(&state.refs_cache);
    ui.label(tr!(
        "ed-matgraph-editor-shared-values-used-by",
        "Used by { $count } materials",
        count = materials
    ));
    show_ref_rows(ui, &state.refs_cache, &mut |reference| {
        open_graph(world, reference)
    });
}

fn distinct_graphs(refs: &[SharedValueReference]) -> usize {
    // `find_references` sorts by graph path, so a change of path is a new material.
    let mut count = 0usize;
    let mut previous: Option<&str> = None;
    for reference in refs {
        if previous != Some(reference.graph_rel.as_str()) {
            count += 1;
            previous = Some(reference.graph_rel.as_str());
        }
    }
    count
}

fn show_ref_rows(
    ui: &mut egui::Ui,
    refs: &[SharedValueReference],
    on_open: &mut dyn FnMut(&SharedValueReference),
) {
    let row = |ui: &mut egui::Ui,
               reference: &SharedValueReference,
               on_open: &mut dyn FnMut(&SharedValueReference)| {
        let label = format!("{} · {}", reference.graph_rel, reference.entry);
        if ui.link(label).clicked() {
            on_open(reference);
        }
    };
    if refs.len() > 100 {
        let row_height = ui.spacing().interact_size.y;
        let height = row_height * 8.0;
        egui::ScrollArea::vertical()
            .max_height(height)
            .show_rows(ui, row_height, refs.len(), |ui, range| {
                for reference in &refs[range] {
                    row(ui, reference, on_open);
                }
            });
    } else {
        for reference in refs {
            row(ui, reference, on_open);
        }
    }
}

/// Shows the graph of `reference` at its node: its tab when it is open, else a tab of its own, so
/// the active document keeps its unsaved edits.
fn open_graph(world: &mut World, reference: &SharedValueReference) {
    let shown = if reference.graph_path.as_os_str().is_empty() {
        // A graph that was never saved has no file to open, only its tab.
        let shown = world
            .get_resource_mut::<MatGraphEditor>()
            .ok_or_else(|| "the material graph editor is not open".to_string())
            .and_then(|mut graphs| graphs.show_untitled_node(&reference.node));
        LayoutRequests::push(world, LayoutRequest::Open(Panel::MaterialGraph));
        shown
    } else {
        super::usages::open_usage(world, &reference.graph_path, Some(&reference.node)).map(|_| ())
    };
    if let Err(err) = shown {
        set_toast(world, err);
    }
}

fn draw_delete_dialog(ui: &mut egui::Ui, world: &mut World, state: &mut SharedValuesUiState) {
    let Some(name) = state.pending_delete.clone() else {
        return;
    };
    let refs: Vec<SharedValueReference> = world
        .get_resource::<SharedValuesEditor>()
        .map(|editor| {
            editor
                .cached_refs
                .iter()
                .filter(|reference| reference.entry == name)
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    let materials = distinct_graphs(&refs);
    ui.group(|ui| {
        ui.label(tr!(
            "ed-matgraph-editor-shared-values-delete-title",
            "Delete { $name }? { $count } materials read it. They become constants at the current default.",
            name = name.as_str(),
            count = materials
        ));
        show_ref_rows(ui, &refs, &mut |reference| open_graph(world, reference));
        ui.horizontal(|ui| {
            if agent_parity::action_button(ui, &agent_parity::SHARED_CONFIRM_DELETE).clicked() {
                confirm_delete(world, state);
            }
            if agent_parity::action_button(ui, &agent_parity::SHARED_DELETE_CANCEL).clicked() {
                state.pending_delete = None;
            }
        });
    });
}

fn arm_delete(world: &mut World, state: &mut SharedValuesUiState, name: &str) {
    refresh_cached_refs(world);
    let count = world
        .get_resource::<SharedValuesEditor>()
        .map(|editor| {
            editor
                .cached_refs
                .iter()
                .filter(|reference| reference.entry == name)
                .count()
        })
        .unwrap_or(0);
    if count == 0 {
        if let Err(err) = delete_entry(world, name) {
            set_toast(world, err);
        }
        if state.selected.as_deref() == Some(name) {
            state.selected = None;
        }
        state.pending_delete = None;
    } else {
        state.pending_delete = Some(name.to_string());
    }
}

fn confirm_delete(world: &mut World, state: &mut SharedValuesUiState) {
    let Some(name) = state.pending_delete.take() else {
        return;
    };
    if let Err(err) = delete_entry(world, &name) {
        set_toast(world, err);
        state.pending_delete = Some(name);
        return;
    }
    state.selected = None;
}

fn set_toast(world: &mut World, toast: String) {
    if let Some(mut editor) = world.get_resource_mut::<SharedValuesEditor>() {
        editor.toast = toast;
    }
}

/// Inputs the shared-value node body needs while the canvas borrows the document.
pub(crate) struct SharedParamBody<'a> {
    /// Sets known this frame.
    pub frame: &'a SharedFrame,
    /// Node name in the graph.
    pub node: &'a str,
    /// Set alias or path on the node.
    pub set: &'a str,
    /// Entry name on the node.
    pub entry: &'a str,
    /// Declared value type.
    pub ty: ValueType,
    /// Edits applied after the canvas draw.
    pub pending: &'a mut Vec<PendingEdit>,
    /// Instance documents do not edit the parent graph.
    pub read_only: bool,
}

/// Draws the set dropdown, entry dropdown, live swatch, and budget warning on a shared-value node.
pub(crate) fn shared_param_body(
    ui: &mut egui::Ui,
    body: &mut SharedParamBody<'_>,
    on_open: &mut dyn FnMut(String),
) {
    let accents = crate::theme::ui_tokens(ui.ctx()).accents;
    if body.frame.missing(body.set) {
        let _ = crate::a11y_audit::warning_glyph(
            ui,
            accents.log_warn,
            &tr!(
                "ed-matgraph-editor-shared-values-missing-set",
                "This shared value set is not loaded."
            ),
        );
    }
    if body.frame.over_budget {
        let _ = crate::a11y_audit::warning_glyph(
            ui,
            accents.alert,
            &tr!(
                "ed-matgraph-editor-shared-values-over-budget",
                "This material reads more than { $count } shared value sets.",
                count = MAX_SHARED_PARAM_SETS_PER_MATERIAL
            ),
        );
    }
    let mut set_options = body.frame.options.clone();
    if !body.set.is_empty() && !set_options.iter().any(|option| option == body.set) {
        set_options.push(body.set.to_string());
    }
    ui.label(tr!("ed-matgraph-editor-shared-values-set", "Set"));
    if !body.read_only
        && let Some(picked) = pick_label(ui, "shared-set", body.set, &set_options)
    {
        push_node_edit(
            body,
            "shared value set",
            |set, entry, ty| Node::SharedParam { set, name: entry, ty },
            picked,
            body.entry.to_string(),
            body.ty,
        );
    }
    if let Some(typed) = typed_path(ui, body)
        && !typed.is_empty()
        && !body.read_only
    {
        push_node_edit(
            body,
            "shared value path",
            |set, entry, ty| Node::SharedParam { set, name: entry, ty },
            typed,
            body.entry.to_string(),
            body.ty,
        );
    }
    let mut entry_options = body
        .frame
        .entries
        .get(body.set)
        .or_else(|| body.frame.entries.get(body.frame.resolve(body.set)))
        .cloned()
        .unwrap_or_default();
    if !body.entry.is_empty() && !entry_options.iter().any(|option| option == body.entry) {
        entry_options.push(body.entry.to_string());
    }
    ui.label(tr!("ed-matgraph-editor-shared-values-entry", "Entry"));
    if !body.read_only
        && let Some(picked) = pick_label(ui, "shared-entry", body.entry, &entry_options)
    {
        let ty = entry_type(body, &picked).unwrap_or(body.ty);
        push_node_edit(
            body,
            "shared value entry",
            |set, entry, ty| Node::SharedParam { set, name: entry, ty },
            body.set.to_string(),
            picked,
            ty,
        );
    }
    if let Some(value) = body.frame.live_value(body.set, body.entry) {
        paint_swatch(ui, value);
    }
    let path = body.frame.resolve(body.set).to_string();
    if !path.is_empty() && agent_parity::action_button(ui, &agent_parity::MATGRAPH_OPEN_SHARED).clicked() {
        on_open(path);
    }
}

fn entry_type(body: &SharedParamBody<'_>, entry: &str) -> Option<ValueType> {
    body.frame
        .live_value(body.set, entry)
        .map(|value| value.value_type())
}

fn push_node_edit(
    body: &mut SharedParamBody<'_>,
    label: &str,
    build: impl Fn(String, String, ValueType) -> Node + Send + 'static,
    set: String,
    entry: String,
    ty: ValueType,
) {
    let node_name = body.node.to_string();
    body.pending.push(PendingEdit::new(label, None, move |doc| {
        if !doc.graph.nodes.contains_key(&node_name) {
            return Err(format!("no node `{node_name}`"));
        }
        doc.set_node(&node_name, build(set, entry, ty))
    }));
}

fn pick_label(ui: &mut egui::Ui, salt: &str, current: &str, options: &[String]) -> Option<String> {
    let shown = if current.is_empty() {
        tr!("ed-matgraph-editor-shared-values-pick", "(pick)")
    } else {
        current.to_string()
    };
    let mut picked = None;
    let combo = egui::ComboBox::from_id_salt(salt);
    let inner = combo.selected_text(&shown).show_ui(ui, |ui| {
        for option in options {
            let on = option == current;
            let response = ui.selectable_label(on, option.as_str());
            if response.clicked() {
                picked = Some(option.clone());
            }
        }
    });
    let _ = crate::a11y_audit::name(inner.response, egui::WidgetType::ComboBox, &shown);
    picked
}

/// The set path field: the committed text when it differs from the node's.
fn typed_path(ui: &mut egui::Ui, body: &SharedParamBody<'_>) -> Option<String> {
    let (response, typed) = super::panel::draft_text(
        ui,
        ("shared-value-path", body.node),
        body.frame.revision,
        body.set,
        true,
        |field| field.desired_width(160.0),
    );
    let _ = crate::a11y_audit::name(
        response,
        egui::WidgetType::TextEdit,
        &tr!("ed-matgraph-editor-shared-values-path", "Shared value path"),
    );
    typed
}

fn paint_swatch(ui: &mut egui::Ui, value: ParamValue) {
    let accents = crate::theme::ui_tokens(ui.ctx()).accents;
    ui.label(tr!("ed-matgraph-editor-shared-values-live-value", "Live value"));
    let side = ui.spacing().interact_size.y;
    let (rect, _response) = ui.allocate_exact_size(egui::vec2(side, side), egui::Sense::hover());
    let packed = value.to_vec4();
    let color = egui::Color32::from_rgb(byte(packed[0]), byte(packed[1]), byte(packed[2]));
    ui.painter().rect_filled(rect, 2.0, color);
    ui.painter().rect_stroke(
        rect,
        2.0,
        egui::Stroke::new(1.0, accents.select),
        StrokeKind::Inside,
    );
}

fn byte(channel: f32) -> u8 {
    (channel.clamp(0.0, 1.0) * 255.0).round() as u8
}

/// Read-only list of shared values this graph reads, with a link that opens the set.
pub(crate) fn used_on_graph(
    ui: &mut egui::Ui,
    graph: &MaterialGraph,
    frame: &SharedFrame,
    on_open: &mut dyn FnMut(String),
) {
    let any = graph
        .nodes
        .values()
        .any(|value| matches!(value, Node::SharedParam { .. }));
    if !any {
        return;
    }
    ui.separator();
    ui.strong(tr!(
        "ed-matgraph-editor-shared-values-used-heading",
        "Shared values used"
    ));
    for (node, value) in &graph.nodes {
        let Node::SharedParam { set, name, .. } = value else {
            continue;
        };
        ui.horizontal(|ui| {
            ui.label(format!("{node}: {set} · {name}"));
            if let Some(value) = frame.live_value(set, name) {
                ui.label(format!("{value:?}"));
            }
            let path = frame.resolve(set);
            if !path.is_empty()
                && ui
                    .link(tr!("ed-matgraph-editor-shared-values-open-set", "Open set"))
                    .clicked()
            {
                on_open(path.to_string());
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_matgraph::{MaterialGraph, Node, ParamValue, SharedMaterialValues, ValueType};

    fn test_world() -> (World, std::path::PathBuf) {
        let root = regia_test_utils::unique_temp_dir("shared_values_panel");
        std::fs::create_dir_all(root.join("assets/materials")).expect("assets");
        let mut world = World::new();
        world.insert_resource(crate::command::UndoStack::default());
        world.insert_resource(SharedMaterialValues::default());
        world.insert_resource(crate::agent_ext::EditorProject {
            root: Some(root.clone()),
        });
        let graphs = MatGraphEditor {
            root: Some(root.clone()),
            ..Default::default()
        };
        world.insert_resource(graphs);
        (world, root)
    }

    fn draw_panel_frame(
        ctx: &egui::Context,
        world: &mut World,
        mut events: Vec<egui::Event>,
    ) -> Option<egui::accesskit::TreeUpdate> {
        if !events
            .iter()
            .any(|event| matches!(event, egui::Event::PointerMoved(_)))
        {
            events.insert(0, egui::Event::PointerMoved(egui::pos2(400.0, 400.0)));
        }
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1100.0, 900.0),
            )),
            predicted_dt: 1.0 / 60.0,
            events,
            ..egui::RawInput::default()
        };
        let mut output = ctx.run_ui(raw, |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                shared_values_panel(ui, world);
            });
        });
        output.textures_delta.clear();
        output.platform_output.accesskit_update
    }

    fn key_event(key: egui::Key) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }
    }

    /// Create, add, scrub-coalesce, rename with a reader, and confirm delete-to-constant.
    #[test]
    fn shared_values_panel_edits_coalesce_and_confirms_delete() {
        let (mut world, root) = test_world();
        shared_values::create_set(
            &mut world,
            "assets/materials/weather.matparams.ron",
            Some("Weather".into()),
            Some("Sky".into()),
            vec![],
            SharedParamScope::Project,
        )
        .expect("create");
        shared_values::add_entry(
            &mut world,
            SharedParamDecl::new("wetness", ParamValue::Float(0.25)),
        )
        .expect("add");
        assert_eq!(
            crate::shell::Panel::SharedMaterialValues.id(),
            "shared_material_values"
        );
        assert!(crate::editor_layout::BUILT_IN_PANELS.contains(&crate::shell::Panel::SharedMaterialValues));
        assert!(
            !super::super::panel::palette_kinds(false, "")
                .iter()
                .any(|kind| kind == "SharedParam")
        );
        let found = super::super::search::search_kinds("shared value", None, false);
        assert!(found.contains(&"SharedParam"), "{found:?}");

        let ctx = egui::Context::default();
        let _ = draw_panel_frame(&ctx, &mut world, vec![]);
        let depth_before = world.resource::<crate::command::UndoStack>().undo_depth();
        shared_values::set_entry_default(
            &mut world,
            "wetness",
            ParamValue::Float(0.5),
            Some("shared-default:wetness".into()),
        )
        .expect("scrub");
        shared_values::set_entry_default(
            &mut world,
            "wetness",
            ParamValue::Float(0.75),
            Some("shared-default:wetness".into()),
        )
        .expect("scrub");
        assert_eq!(
            world.resource::<crate::command::UndoStack>().undo_depth(),
            depth_before + 1,
            "one drag is one undo step"
        );
        crate::command::undo_world(&mut world);
        let wetness = world
            .resource::<SharedValuesEditor>()
            .doc
            .params
            .iter()
            .find(|param| param.name == "wetness")
            .expect("entry")
            .value;
        assert_eq!(wetness, ParamValue::Float(0.25));

        let mut graph = MaterialGraph::new("reader");
        graph
            .shared_param_sets
            .insert("weather".into(), "assets/materials/weather.matparams.ron".into());
        graph.nodes.insert(
            "wet".into(),
            Node::SharedParam {
                set: "weather".into(),
                name: "wetness".into(),
                ty: ValueType::Float,
            },
        );
        let graph_path = root.join("assets/materials/reader.matgraph.ron");
        std::fs::write(&graph_path, graph.to_ron().expect("ron")).expect("write graph");
        let updated = rename_entry(&mut world, "wetness", "damp").expect("rename");
        assert_eq!(updated, 1);
        let renamed: MaterialGraph =
            MaterialGraph::from_ron(&std::fs::read_to_string(&graph_path).expect("read")).expect("parse");
        match renamed.nodes.get("wet") {
            Some(Node::SharedParam { name, .. }) => assert_eq!(name, "damp"),
            other => panic!("renamed node: {other:?}"),
        }

        let mut state = SharedValuesUiState::default();
        arm_delete(&mut world, &mut state, "damp");
        assert_eq!(state.pending_delete.as_deref(), Some("damp"));
        *world.resource_mut::<SharedValuesUiState>() = state;
        ctx.enable_accesskit();
        let update = draw_panel_frame(&ctx, &mut world, vec![]).expect("accesskit");
        let names = crate::a11y_audit::widget_names(&update);
        assert!(
            names
                .iter()
                .any(|(_, name)| name.contains("Convert to constants")),
            "{names:?}"
        );
        let mut state = std::mem::take(&mut *world.resource_mut::<SharedValuesUiState>());
        confirm_delete(&mut world, &mut state);
        *world.resource_mut::<SharedValuesUiState>() = state;
        assert!(
            world
                .resource::<SharedValuesEditor>()
                .doc
                .params
                .iter()
                .all(|param| param.name != "damp")
        );
        let converted: MaterialGraph =
            MaterialGraph::from_ron(&std::fs::read_to_string(&graph_path).expect("read")).expect("parse");
        assert!(
            !matches!(converted.nodes.get("wet"), Some(Node::SharedParam { .. })),
            "a deleted entry becomes a constant"
        );
        crate::command::undo_world(&mut world);
        assert!(
            world
                .resource::<SharedValuesEditor>()
                .doc
                .params
                .iter()
                .any(|param| param.name == "damp")
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Keyboard row changes and accessible names at ui scale 1.0 and 1.5.
    #[test]
    fn shared_values_panel_keyboard_and_a11y_work_at_both_ui_scales() {
        let (mut world, root) = test_world();
        shared_values::create_set(
            &mut world,
            "assets/materials/weather.matparams.ron",
            Some("Weather".into()),
            None,
            vec![SharedParamDecl::new("wetness", ParamValue::Float(0.2))],
            SharedParamScope::Project,
        )
        .expect("create");
        shared_values::add_entry(&mut world, SharedParamDecl::new("gust", ParamValue::Float(1.0)))
            .expect("add");
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        for scale in [1.0_f32, 1.5_f32] {
            ctx.set_zoom_factor(scale);
            let update = draw_panel_frame(&ctx, &mut world, vec![]).expect("accesskit");
            let unnamed = crate::a11y_audit::unnamed_widgets(&update);
            assert!(unnamed.is_empty(), "scale {scale}: unnamed {unnamed:?}");
            let names = crate::a11y_audit::widget_names(&update);
            assert!(
                names.iter().any(|(_, name)| name.contains("Add scalar")),
                "scale {scale}: {names:?}"
            );
            assert!(
                names.iter().any(|(_, name)| name.contains("Save")),
                "scale {scale}: {names:?}"
            );
        }
        ctx.set_zoom_factor(1.0);
        let _ = draw_panel_frame(&ctx, &mut world, vec![key_event(egui::Key::ArrowDown)]);
        assert_eq!(
            world.resource::<SharedValuesUiState>().selected.as_deref(),
            Some("wetness")
        );
        let _ = draw_panel_frame(&ctx, &mut world, vec![key_event(egui::Key::ArrowDown)]);
        assert_eq!(
            world.resource::<SharedValuesUiState>().selected.as_deref(),
            Some("gust")
        );
        {
            let mut state = world.resource_mut::<SharedValuesUiState>();
            state.pending_delete = Some("gust".into());
        }
        let _ = draw_panel_frame(&ctx, &mut world, vec![key_event(egui::Key::Escape)]);
        assert!(world.resource::<SharedValuesUiState>().pending_delete.is_none());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Typed text stays in the rename field across frames, then commits when focus leaves.
    #[test]
    fn shared_values_panel_rename_field_keeps_text_until_focus_leaves() {
        let (mut world, root) = test_world();
        shared_values::create_set(
            &mut world,
            "assets/materials/weather.matparams.ron",
            Some("Weather".into()),
            None,
            vec![SharedParamDecl::new("wetness", ParamValue::Float(0.2))],
            SharedParamScope::Project,
        )
        .expect("create");
        let ctx = egui::Context::default();
        let _ = draw_panel_frame(&ctx, &mut world, vec![]);
        let id = ctx
            .data_mut(|data| data.get_temp::<egui::Id>(egui::Id::new(("shared-values-test", "rename-0"))))
            .expect("rename field id");
        ctx.memory_mut(|memory| memory.request_focus(id));
        let _ = draw_panel_frame(&ctx, &mut world, vec![egui::Event::Text("x".into())]);
        let typed = world.resource::<SharedValuesUiState>().rename_draft[0].clone();
        assert_ne!(typed, "wetness", "the field accepted the key");
        let _ = draw_panel_frame(&ctx, &mut world, vec![]);
        assert_eq!(
            world.resource::<SharedValuesUiState>().rename_draft[0],
            typed,
            "the next frame keeps the typed text"
        );
        assert!(
            world
                .resource::<SharedValuesEditor>()
                .doc
                .params
                .iter()
                .any(|param| param.name == "wetness"),
            "commit waits for focus to leave"
        );
        ctx.memory_mut(|memory| memory.surrender_focus(id));
        let _ = draw_panel_frame(&ctx, &mut world, vec![]);
        assert!(
            world
                .resource::<SharedValuesEditor>()
                .doc
                .params
                .iter()
                .any(|param| param.name == typed),
            "leaving the field renames the entry to {typed}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A steady frame and a live default edit do not rebuild the name list or copy references.
    #[test]
    fn shared_values_panel_live_default_does_not_recopy_caches() {
        let (mut world, root) = test_world();
        shared_values::create_set(
            &mut world,
            "assets/materials/weather.matparams.ron",
            Some("Weather".into()),
            None,
            vec![SharedParamDecl::new("wetness", ParamValue::Float(0.2))],
            SharedParamScope::Project,
        )
        .expect("create");
        refresh_cached_refs(&mut world);
        let ctx = egui::Context::default();
        let _ = draw_panel_frame(&ctx, &mut world, vec![]);
        let structure_before = world.resource::<SharedValuesUiState>().order.clone();
        let refs_stamp = world.resource::<SharedValuesEditor>().refs_stamp();
        let compiles = regia_matgraph::thread_compile_count();
        shared_values::set_entry_default(
            &mut world,
            "wetness",
            ParamValue::Float(0.8),
            Some("shared-default:wetness".into()),
        )
        .expect("default");
        let _ = draw_panel_frame(&ctx, &mut world, vec![]);
        let _ = draw_panel_frame(&ctx, &mut world, vec![]);
        assert_eq!(regia_matgraph::thread_compile_count(), compiles);
        assert_eq!(world.resource::<SharedValuesUiState>().order, structure_before);
        assert_eq!(world.resource::<SharedValuesEditor>().refs_stamp(), refs_stamp);
        assert_eq!(
            world.resource::<SharedValuesUiState>().refs_stamp,
            refs_stamp,
            "a default edit must not copy the reference list again"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A material link opens its graph in a tab of its own, so the active graph's unsaved edits
    /// stay; a link to an unsaved graph shows that graph's tab.
    #[test]
    fn a_material_link_keeps_the_active_graphs_unsaved_edits() {
        let (mut world, root) = test_world();
        let target = root.join("assets/materials/other.matgraph.ron");
        let shared = || Node::SharedParam {
            set: "s".into(),
            name: "e".into(),
            ty: ValueType::Float,
        };
        let mut other = MaterialGraph::new("other");
        other.nodes.insert("n".into(), shared());
        std::fs::write(&target, other.to_ron().expect("ron")).expect("graph");
        {
            let mut graphs = world.resource_mut::<MatGraphEditor>();
            graphs.new_graph(None);
            graphs
                .doc
                .add_node(Some("unsaved_work"), shared(), None)
                .expect("add");
        }
        let mut reference = SharedValueReference {
            graph_path: target.clone(),
            graph_rel: "assets/materials/other.matgraph.ron".into(),
            node: "n".into(),
            set_alias: "s".into(),
            entry: "e".into(),
            ty: ValueType::Float,
            open_tab: false,
        };
        open_graph(&mut world, &reference);
        let graphs = world.resource::<MatGraphEditor>();
        assert_eq!(graphs.tabs().len(), 2);
        assert_eq!(graphs.path.as_deref(), Some(target.as_path()));

        reference.graph_path = std::path::PathBuf::new();
        reference.graph_rel = "<unsaved>".into();
        reference.node = "unsaved_work".into();
        open_graph(&mut world, &reference);
        let graphs = world.resource::<MatGraphEditor>();
        assert!(graphs.path.is_none());
        assert!(graphs.doc.graph.nodes.contains_key("unsaved_work"));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The shared-value node's path is typed over several frames and committed once on Enter.
    #[test]
    fn the_nodes_set_path_edit_survives_frames_and_commits() {
        use crate::canvas_keys::test_input::{frame, key, tab_to, text};
        use egui::{Key, Modifiers};
        let ctx = egui::Context::default();
        let shared = SharedFrame::default();
        let size = [500.0, 300.0];
        let mut pending = Vec::new();
        let mut draw = |ui: &mut egui::Ui| {
            let mut body = SharedParamBody {
                frame: &shared,
                node: "sp",
                set: "old",
                entry: "",
                ty: ValueType::Float,
                pending: &mut pending,
                read_only: false,
            };
            shared_param_body(ui, &mut body, &mut |_| {});
        };
        tab_to(&ctx, size, "Shared value path", false, 10, &mut draw);
        frame(&ctx, size, vec![key(Key::A, Modifiers::COMMAND)], &mut draw);
        frame(&ctx, size, vec![text("assets/")], &mut draw);
        frame(&ctx, size, vec![], &mut draw);
        frame(&ctx, size, vec![text("w.matparams.ron")], &mut draw);
        frame(&ctx, size, vec![key(Key::Enter, Modifiers::NONE)], &mut draw);
        frame(&ctx, size, vec![], &mut draw);
        assert_eq!(pending.len(), 1, "one committed edit");
        let mut doc = crate::matgraph_editor::model::MatGraphDoc::default();
        doc.graph.nodes.insert("sp".into(), Node::Time);
        (pending.pop().expect("edit").change)(&mut doc).expect("apply");
        assert!(
            matches!(&doc.graph.nodes["sp"], Node::SharedParam { set, .. } if set == "assets/w.matparams.ron")
        );
    }
}
