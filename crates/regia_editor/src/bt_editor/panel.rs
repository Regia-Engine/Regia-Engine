// SPDX-License-Identifier: MPL-2.0
//! The Behavior Tree panel: toolbar (new/open/save, undo/redo, validity), a node palette, the tree
//! as a numbered node canvas with stacked modifiers and an indented outline (with live status per
//! node while the game plays), a blackboard key declaration catalog, and an inspector for the
//! selected node (name, key pickers, parameters, reorder, connect, remove) with validation issues.
//! Edits are collected while drawing and applied through [`super::edit`] afterwards.

use std::collections::{BTreeMap, BTreeSet};

use regia_ai::bt_edit::{BtIssue, BtOp, BtSeverity, is_childless, is_decorator};
use regia_ai::{
    AbortMode, BehaviorTreeDef, BtCompareOp, BtLiteral, BtStatus, BtValueKind, DefKind, ParallelPolicy,
};
use regia_ecs::prelude::*;

use super::canvas::Projection;
use super::keys::KeyField;
use super::{BtEditor, diagnose, edit, palette_tasks, resolve_path};
use crate::graph_kit::{clipboard as clip, tabs};
use clip::Editor as _;

/// Every node kind, in palette order.
pub const KINDS: [DefKind; 12] = [
    DefKind::Selector,
    DefKind::Sequence,
    DefKind::Parallel,
    DefKind::Inverter,
    DefKind::Condition,
    DefKind::Compare,
    DefKind::Cooldown,
    DefKind::Repeat,
    DefKind::Timeout,
    DefKind::Service,
    DefKind::StateTree,
    DefKind::Leaf,
];

/// The panel's own state (not part of the document; not undone).
#[derive(Default)]
pub struct PanelState {
    pub(super) clipboard_selection: BTreeSet<usize>,
    pub(super) clipboard_layout: BTreeMap<usize, clip::Point>,
    pub(super) clipboard_at: clip::Point,
    /// Open / save-as path field.
    path_field: String,
    /// The revision at which New or Open warned about unsaved work.
    discard_armed: Option<u64>,
    /// Text buffer of the selected node's name: (node, revision loaded at, text).
    name_text: Option<(usize, u64, String)>,
    /// Scroll the outline to the selected node on the next draw (a Find usages hit).
    pub(crate) reveal: bool,
    /// The canvas row (by node) that takes the keyboard focus on the next draw.
    canvas_focus: Option<usize>,
    /// Text buffer of the blackboard key declaration field.
    keys_text: String,
    /// The catalog `keys_text` was last filled from; a change elsewhere refills the field.
    keys_seen: Vec<String>,
}

impl PanelState {
    /// Clears per-document UI state when a tab opens or starts a new tree.
    pub(super) fn reset_document_state(&mut self) {
        self.clipboard_selection.clear();
        self.clipboard_layout.clear();
        self.clipboard_at = [0.0, 0.0];
        self.canvas_focus = None;
        self.keys_text.clear();
        self.keys_seen.clear();
    }
}

/// What the panel asks for after drawing.
enum Action {
    New,
    Open(String),
    Save(Option<String>),
    Undo,
    Redo,
    Edit {
        label: String,
        merge_key: Option<String>,
        ops: Vec<BtOp>,
        select_created: bool,
    },
    Select(Option<usize>),
    SelectNodes(BTreeSet<usize>),
    ToggleNode(usize),
    Clipboard(clip::Action),
    Watch(u64),
    /// Replace the tab's declared blackboard keys (view state, not undone).
    DeclareKeys(Vec<String>),
    /// Point a node's key field at a declared key, or clear an optional one, as one undo step.
    SetKey {
        node: usize,
        field: KeyField,
        key: String,
    },
    History(crate::ai_history::HistoryAction),
}

/// The kind's name as the file spells it.
#[must_use]
pub fn kind_name(kind: DefKind) -> String {
    ron::ser::to_string(&kind).unwrap_or_default()
}

/// A status as the protocol and the panel spell it.
pub(crate) fn status_text(status: BtStatus) -> &'static str {
    match status {
        BtStatus::Success => "success",
        BtStatus::Failure => "failure",
        BtStatus::Running => "running",
    }
}

/// Draws the panel.
#[tracing::instrument(target = "regia_editor", skip_all, name = "bt_editor_panel")]
pub fn bt_editor_panel(ui: &mut egui::Ui, world: &mut World) {
    if !world.contains_resource::<BtEditor>() {
        world.init_resource::<BtEditor>();
    }
    let tab_action = tabs::toolbar::<BtEditor>(ui, world);
    let (undo, redo) = crate::command::next_in_panel(world, crate::shell::Panel::BehaviorTree);
    let issues = diagnose(world);
    let tasks = palette_tasks(world);
    let mut actions = Vec::new();
    world.resource_scope(|_world, mut editor: Mut<BtEditor>| {
        draw(ui, &mut editor, &issues, &tasks, (undo, redo), &mut actions);
    });
    for action in actions {
        if let Action::Clipboard(action) = action {
            if let Err(err) = clip::perform::<BtEditor>(ui.ctx(), world, action) {
                world.resource_mut::<BtEditor>().toast = err;
            }
        } else {
            perform(world, action);
        }
    }
    if let Some(action) = tab_action
        && let Err(err) = tabs::run::<BtEditor>(world, action)
    {
        world.resource_mut::<BtEditor>().toast = err;
    }
    ui.separator();
    egui::CollapsingHeader::new(tr!("ed-bt-editor-find-usages", "Find usages"))
        .id_salt("bt-find-usages")
        .show(ui, |ui| {
            crate::graph_usages::find_bar(ui, world, crate::graph_usages::GraphKind::BehaviorTree);
        });
}

fn may_replace_document(editor: &mut BtEditor) -> bool {
    if !editor.has_unsaved_work() || editor.ui.discard_armed == Some(editor.revision) {
        return true;
    }
    editor.ui.discard_armed = Some(editor.revision);
    editor.toast = "unsaved changes: press again to discard them".into();
    false
}

fn perform(world: &mut World, action: Action) {
    if matches!(action, Action::New | Action::Open(_))
        && !may_replace_document(&mut world.resource_mut::<BtEditor>())
    {
        return;
    }
    let result: Result<(), String> = match action {
        Action::Undo => {
            crate::command::step_panel(
                world,
                crate::shell::Panel::BehaviorTree,
                crate::command::HistoryDirection::Undo,
            );
            Ok(())
        }
        Action::Redo => {
            crate::command::step_panel(
                world,
                crate::shell::Panel::BehaviorTree,
                crate::command::HistoryDirection::Redo,
            );
            Ok(())
        }
        Action::New => {
            world.resource_mut::<BtEditor>().new_tree(None);
            Ok(())
        }
        Action::Open(path) => {
            let path = resolve_path(world, &path);
            world.resource_mut::<BtEditor>().open(&path)
        }
        Action::Save(path) => {
            let path = path.map(|p| resolve_path(world, &p));
            let valid = regia_ai::bt_edit::is_valid(&diagnose(world));
            world
                .resource_mut::<BtEditor>()
                .save(path.as_deref(), valid)
                .map(|_| ())
        }
        Action::Edit {
            label,
            merge_key,
            ops,
            select_created,
        } => match edit(world, &label, merge_key, &ops) {
            Ok(created) => {
                let mut editor = world.resource_mut::<BtEditor>();
                if select_created && let Some(node) = created.iter().rev().flatten().next() {
                    editor.selected = Some(*node);
                }
                let count = editor.doc.nodes.len();
                if editor.selected.is_some_and(|s| s >= count) {
                    editor.selected = None;
                }
                Ok(())
            }
            Err(e) => Err(e.error.to_string()),
        },
        Action::Select(node) => {
            world
                .resource_mut::<BtEditor>()
                .select(node.into_iter().collect());
            Ok(())
        }
        Action::SelectNodes(nodes) => {
            world.resource_mut::<BtEditor>().select(nodes);
            Ok(())
        }
        Action::ToggleNode(node) => {
            let mut editor = world.resource_mut::<BtEditor>();
            let mut picked = editor.selected();
            clip::toggle(&mut picked, node);
            editor.select(picked);
            Ok(())
        }
        Action::Clipboard(_) => Ok(()),
        Action::Watch(entity) => {
            world.resource_mut::<BtEditor>().watch = Some(entity);
            Ok(())
        }
        Action::DeclareKeys(names) => world
            .resource_mut::<BtEditor>()
            .key_catalog
            .replace(names)
            .map_err(|err| err.to_string()),
        Action::SetKey { node, field, key } => {
            super::keys::set_key(world, node, field, &key).map_err(|err| err.to_string())
        }
        Action::History(action) => {
            world.resource_mut::<BtEditor>().history.apply(action);
            Ok(())
        }
    };
    if let Err(err) = result {
        world.resource_mut::<BtEditor>().toast = err;
    }
}

fn draw(
    ui: &mut egui::Ui,
    editor: &mut BtEditor,
    issues: &[BtIssue],
    tasks: &[String],
    (undo, redo): (Option<String>, Option<String>),
    actions: &mut Vec<Action>,
) {
    let accents = crate::theme::ui_tokens(ui.ctx()).accents;
    let errors = issues.iter().filter(|i| i.severity == BtSeverity::Error).count();
    ui.horizontal(|ui| {
        if ui.button(tr!("ed-bt-editor-new", "New")).clicked() {
            actions.push(Action::New);
        }
        ui.add(
            crate::controls::floor_singleline(ui, &mut editor.ui.path_field)
                .hint_text(tr!("ed-bt-editor-assets-ai-bt-ron", "assets/ai/….bt.ron"))
                .desired_width(220.0),
        );
        if ui.button(tr!("ed-bt-editor-open", "Open")).clicked() && !editor.ui.path_field.is_empty() {
            actions.push(Action::Open(editor.ui.path_field.clone()));
        }
        if ui
            .add_enabled(
                editor.path.is_some(),
                egui::Button::new(tr!("ed-bt-editor-save", "Save")),
            )
            .clicked()
        {
            actions.push(Action::Save(None));
        }
        if ui.button(tr!("ed-bt-editor-save-as", "Save as")).clicked() && !editor.ui.path_field.is_empty() {
            actions.push(Action::Save(Some(editor.ui.path_field.clone())));
        }
        ui.separator();
        if ui
            .add_enabled(
                undo.is_some(),
                egui::Button::new(tr!("ed-bt-editor-undo", "Undo")),
            )
            .on_hover_text(undo.unwrap_or_default())
            .clicked()
        {
            actions.push(Action::Undo);
        }
        if ui
            .add_enabled(
                redo.is_some(),
                egui::Button::new(tr!("ed-bt-editor-redo", "Redo")),
            )
            .on_hover_text(redo.unwrap_or_default())
            .clicked()
        {
            actions.push(Action::Redo);
        }
        ui.separator();
        let name = editor.path.as_ref().map_or_else(
            || tr!("ed-bt-editor-unsaved-tree", "(unsaved tree)"),
            |p| p.display().to_string(),
        );
        ui.weak(if editor.dirty() { format!("{name} *") } else { name });
        if errors == 0 {
            ui.colored_label(accents.ok, tr!("ed-bt-editor-compiles", "compiles"));
        } else {
            ui.colored_label(
                accents.error_text,
                tr!(
                    "ed-bt-editor-error-s",
                    "{ $errors ->\n    [one] { $errors } error\n   *[other] { $errors } errors\n}",
                    errors = errors
                ),
            );
        }
    });
    ui.separator();
    if !editor.is_open() {
        ui.weak(tr!(
            "ed-bt-editor-no-tree-is-open-new",
            "No tree is open. New starts an empty one; Open reads a .bt.ron."
        ));
        return;
    }
    palette_ui(ui, editor, tasks, actions);
    ui.separator();
    live_header(ui, editor, actions);
    if let Some(action) = clip::toolbar(ui, editor.selected.is_some(), true, editor.ui.clipboard_at) {
        actions.push(Action::Clipboard(action));
    }
    let marks = issue_marks(issues);
    egui::CollapsingHeader::new(tr!("ed-bt-editor-clipboard-node-view", "Node view"))
        .default_open(true)
        .show(ui, |ui| {
            ui.weak(tr!(
                "ed-bt-editor-canvas-help",
                "Numbers give the execution order. Conditions and modifiers stack above the node they guard. Tab reaches a card; arrows walk the steps; Enter selects."
            ));
            egui::ScrollArea::both()
                .id_salt(("behavior-tree-canvas", editor.session))
                .max_height(ui.spacing().interact_size.y * 16.0)
                .show(ui, |ui| node_view(ui, editor, &marks, actions));
        });
    let mut reveal = editor.ui.reveal;
    outline_ui(ui, editor, &mut reveal, &marks, actions);
    editor.ui.reveal = reveal;
    ui.separator();
    key_catalog_ui(ui, editor, actions);
    inspector_ui(ui, editor, tasks, actions);
    ui.separator();
    issues_ui(ui, issues, actions);
}

/// Whether node `parent` can take one more child.
fn can_take_child(def: &BehaviorTreeDef, parent: usize) -> bool {
    let Some(node) = def.nodes.get(parent) else {
        return false;
    };
    !is_childless(node.kind) && !(is_decorator(node.kind) && !node.children.is_empty())
}

fn add_op(kind: DefKind, parent: Option<usize>, task: Option<String>) -> BtOp {
    BtOp::AddNode {
        kind,
        name: None,
        parent,
        index: None,
        task,
        key: None,
        seconds: None,
        times: None,
        policy: None,
        abort: None,
        op: None,
        value_kind: None,
        literal: None,
        literal_hi: None,
        rhs_key: None,
    }
}

fn palette_ui(ui: &mut egui::Ui, editor: &BtEditor, tasks: &[String], actions: &mut Vec<Action>) {
    let target = editor.selected.filter(|s| can_take_child(&editor.doc, *s));
    let note = match (target, editor.doc.nodes.is_empty()) {
        (Some(_), _) => "adds under the selected node",
        (None, true) => "adds the root",
        (None, false) => "adds an unconnected node (connect it in the inspector)",
    };
    ui.horizontal_wrapped(|ui| {
        ui.label(tr!("ed-bt-editor-add", "Add:"));
        for kind in KINDS {
            if kind == DefKind::Leaf {
                continue;
            }
            if ui.button(kind_name(kind)).on_hover_text(note).clicked() {
                actions.push(Action::Edit {
                    label: format!("add {}", kind_name(kind)),
                    merge_key: None,
                    ops: vec![add_op(kind, target, None)],
                    select_created: true,
                });
            }
        }
        ui.separator();
        ui.label(tr!("ed-bt-editor-leaf", "Leaf:"));
        if tasks.is_empty()
            && ui
                .button(tr!("ed-bt-editor-leaf-2", "leaf"))
                .on_hover_text(note)
                .clicked()
        {
            actions.push(Action::Edit {
                label: "add leaf".into(),
                merge_key: None,
                ops: vec![add_op(DefKind::Leaf, target, None)],
                select_created: true,
            });
        }
        for task in tasks {
            if ui.button(task).on_hover_text(note).clicked() {
                actions.push(Action::Edit {
                    label: format!("add leaf {task}"),
                    merge_key: None,
                    ops: vec![add_op(DefKind::Leaf, target, Some(task.clone()))],
                    select_created: true,
                });
            }
        }
    });
}

fn live_header(ui: &mut egui::Ui, editor: &BtEditor, actions: &mut Vec<Action>) {
    let Some(live) = &editor.live else {
        if editor.agents.is_empty() {
            ui.weak(tr!(
                "ed-bt-editor-live-state-press-play-a",
                "Live state: press Play; a running tree shows its node statuses here."
            ));
        }
        return;
    };
    ui.horizontal(|ui| {
        egui::ComboBox::from_id_salt("bt-live-agent")
            .selected_text(tr!(
                "ed-bt-editor-agent",
                "agent { $entity }",
                entity = live.entity
            ))
            .show_ui(ui, |ui| {
                // A screenful at a time (ADR-7306): a crowd can run one tree thousands of times.
                crate::virtual_list::rows(
                    ui,
                    "bt-live-agent-rows",
                    editor.agents.len(),
                    crate::virtual_list::DROP_DOWN_HEIGHT,
                    |ui, i| {
                        let agent = editor.agents[i];
                        if ui
                            .selectable_label(
                                agent == live.entity,
                                tr!("ed-bt-editor-agent-2", "agent { $agent }", agent = agent),
                            )
                            .clicked()
                        {
                            actions.push(Action::Watch(agent));
                        }
                    },
                );
            });
        ui.label(tr!(
            "ed-bt-editor-tick-root",
            "tick { $ticks }  root { $n }",
            ticks = live.ticks,
            n = status_text(live.last_status)
        ));
        if !live.matches_document {
            ui.weak(tr!(
                "ed-bt-editor-the-running-tree-differs-from",
                "the running tree differs from the open document: statuses are not shown on nodes"
            ));
        }
    });
    let selected = editor
        .selected
        .and_then(|i| editor.doc.nodes.get(i).map(|n| (i, format!("#{i} {}", n.name))));
    if let Some(action) = crate::ai_history::history_bar(ui, &editor.history, selected) {
        actions.push(Action::History(action));
    }
}

fn outline_rows(def: &BehaviorTreeDef) -> (Vec<(usize, usize)>, Vec<usize>) {
    let mut rows = Vec::new();
    let mut seen = vec![false; def.nodes.len()];
    if def.root < def.nodes.len() {
        let mut stack = vec![(def.root, 0usize)];
        while let Some((index, depth)) = stack.pop() {
            if std::mem::replace(&mut seen[index], true) {
                continue;
            }
            rows.push((index, depth));
            for child in def.nodes[index].children.iter().rev() {
                if *child < def.nodes.len() {
                    stack.push((*child, depth + 1));
                }
            }
        }
    }
    let orphans = (0..def.nodes.len()).filter(|i| !seen[*i]).collect();
    (rows, orphans)
}

/// Width of a card on the canvas, in graph units.
const CARD_WIDTH: f32 = 160.0;
/// Horizontal distance between neighboring projected columns (half a leaf card's pitch).
const SLOT_WIDTH: f32 = 88.0;
/// Height of one card row (the base node or one stacked modifier), in graph units.
const ROW_HEIGHT: f32 = 24.0;
/// Vertical room between tree levels for the wires.
const LEVEL_GAP: f32 = 32.0;
/// Width of the order badge at the left of a card row.
const BADGE_WIDTH: f32 = 34.0;
/// Width of the live status bar at the right of a card row.
const STATUS_WIDTH: f32 = 4.0;

/// Graph positions of every node row: cards sit at their projected column and tree level, with
/// the stacked modifiers directly above their base row. Each level is as tall as its tallest
/// stack so base rows of one level line up.
fn projected_positions(projection: &Projection) -> BTreeMap<usize, clip::Point> {
    let levels = projection
        .cards
        .iter()
        .map(|card| card.row + 1)
        .max()
        .unwrap_or(0);
    let mut stacked = vec![0usize; levels];
    for card in &projection.cards {
        stacked[card.row] = stacked[card.row].max(card.modifiers.len());
    }
    let mut tops = Vec::with_capacity(levels);
    let mut y = 0.0;
    for &rows in &stacked {
        tops.push(y);
        y += (rows + 1) as f32 * ROW_HEIGHT + LEVEL_GAP;
    }
    let mut positions = BTreeMap::new();
    for card in &projection.cards {
        let x = card.column as f32 * SLOT_WIDTH;
        let base = tops[card.row] + stacked[card.row] as f32 * ROW_HEIGHT;
        let above = card.modifiers.len();
        for (at, modifier) in card.modifiers.iter().enumerate() {
            positions.insert(modifier.node, [x, base - (above - at) as f32 * ROW_HEIGHT]);
        }
        positions.insert(card.node, [x, base]);
    }
    positions
}

/// Canvas positions of every node: the projected layout, with nodes placed by a paste kept where
/// they were dropped.
pub(super) fn node_positions(editor: &BtEditor) -> BTreeMap<usize, clip::Point> {
    let built;
    let projection = if let Some(projection) = editor.canvas.peek(editor.revision) {
        projection
    } else {
        built = Projection::new(&editor.doc);
        &built
    };
    let mut positions = projected_positions(projection);
    for (id, at) in &editor.ui.clipboard_layout {
        if let Some(position) = positions.get_mut(id) {
            *position = *at;
        }
    }
    positions
}

/// The text a node shows on its card row and in its accessible name.
fn node_label(node: &regia_ai::DefNode) -> String {
    if !node.name.is_empty() {
        return node.name.clone();
    }
    let kind = kind_name(node.kind);
    if matches!(node.kind, DefKind::Leaf | DefKind::Service | DefKind::StateTree) && !node.task.is_empty() {
        format!("{kind} {}", node.task)
    } else {
        kind
    }
}

/// The text of an order badge: the one-based execution step, or a dash for an unconnected node.
fn order_text(order: Option<usize>) -> String {
    order.map_or_else(|| "\u{2013}".to_string(), |order| order.to_string())
}

/// One drawn row of the canvas: a card's base node or one of its stacked modifiers.
struct CanvasRow {
    node: usize,
    order: Option<usize>,
    /// The card's base node, for a stacked modifier row.
    base: Option<usize>,
}

/// Every row in execution order (unconnected cards last), as keyboard focus walks them.
fn canvas_rows(projection: &Projection) -> Vec<CanvasRow> {
    let total = projection.cards.iter().map(|card| 1 + card.modifiers.len()).sum();
    let mut rows = Vec::with_capacity(total);
    for card in &projection.cards {
        rows.extend(card.modifiers.iter().map(|modifier| CanvasRow {
            node: modifier.node,
            order: modifier.order,
            base: Some(card.node),
        }));
        rows.push(CanvasRow {
            node: card.node,
            order: card.order,
            base: None,
        });
    }
    rows
}

/// The accessible name of a canvas row.
fn row_name(def: &BehaviorTreeDef, row: &CanvasRow, node: &str, issues: usize) -> String {
    let mut name = match (row.order, row.base) {
        (Some(order), None) => tr!(
            "ed-bt-editor-canvas-step",
            "Step { $order }: { $node }",
            order = order,
            node = node
        ),
        (Some(order), Some(base)) => tr!(
            "ed-bt-editor-canvas-stacked-step",
            "Step { $order }: { $node }, stacked on { $base }",
            order = order,
            node = node,
            base = node_label(&def.nodes[base])
        ),
        (None, _) => tr!(
            "ed-bt-editor-canvas-unconnected",
            "Unconnected: { $node }",
            node = node
        ),
    };
    if issues > 0 {
        name.push_str(", ");
        name.push_str(&tr!(
            "ed-bt-editor-canvas-issues",
            "{ $count ->\n    [one] { $count } issue\n   *[other] { $count } issues\n}",
            count = issues
        ));
    }
    name
}

/// Issue counts per node, with whether any of them is an error.
fn issue_marks(issues: &[BtIssue]) -> BTreeMap<usize, (usize, bool)> {
    let mut marks = BTreeMap::new();
    for issue in issues {
        if let Some(node) = issue.node {
            let mark: &mut (usize, bool) = marks.entry(node).or_default();
            mark.0 += 1;
            mark.1 |= issue.severity == BtSeverity::Error;
        }
    }
    marks
}

/// Moves the keyboard focus along the canvas rows: Down or Right to the next execution step, Up
/// or Left to the previous one. Returns the row to focus next.
fn canvas_arrow(ui: &egui::Ui, at: usize, len: usize) -> Option<usize> {
    use egui::{Key, Modifiers};
    let target = ui.input_mut(|input| {
        let next = input.consume_key(Modifiers::NONE, Key::ArrowDown)
            | input.consume_key(Modifiers::NONE, Key::ArrowRight);
        let previous = input.consume_key(Modifiers::NONE, Key::ArrowUp)
            | input.consume_key(Modifiers::NONE, Key::ArrowLeft);
        let home = input.consume_key(Modifiers::NONE, Key::Home);
        let end = input.consume_key(Modifiers::NONE, Key::End);
        if home {
            Some(0)
        } else if end {
            len.checked_sub(1)
        } else if next {
            Some((at + 1).min(len.saturating_sub(1)))
        } else if previous {
            Some(at.saturating_sub(1))
        } else {
            None
        }
    });
    if target.is_some() {
        // egui moves the focus with the arrows too; the canvas has already picked the next row.
        ui.memory_mut(|memory| memory.move_focus(egui::FocusDirection::None));
    }
    target
}

#[tracing::instrument(target = "regia_editor", skip_all, name = "bt_canvas_draw")]
fn node_view(
    ui: &mut egui::Ui,
    editor: &mut BtEditor,
    marks: &BTreeMap<usize, (usize, bool)>,
    actions: &mut Vec<Action>,
) {
    let picked = editor.selected();
    let pending = editor.ui.canvas_focus.take();
    editor.canvas.get(&editor.doc, editor.revision);
    let positions = node_positions(editor);
    let node_size = egui::vec2(CARD_WIDTH, ROW_HEIGHT);
    let (response, painter, rects, transform) = clip::tree_canvas(ui, &positions, node_size);
    let projection = editor.canvas.get(&editor.doc, editor.revision);
    let rows = canvas_rows(projection);
    let tokens = crate::theme::ui_tokens(ui.ctx());
    let widgets = &ui.visuals().widgets;
    let radius = widgets.inactive.corner_radius;
    let line = egui::Stroke::new(widgets.noninteractive.bg_stroke.width, tokens.line);
    // The live statuses, or the recorded frame the AI history is scrubbed to.
    let shown = super::statuses_shown(editor.live.as_ref(), &editor.history);
    let focused_at_start = ui.memory(|memory| memory.focused());
    let body = egui::TextStyle::Body.resolve(ui.style());
    let small = egui::TextStyle::Small.resolve(ui.style());

    // Wires run from a parent card's base row to the top row of each child card.
    for card in &projection.cards {
        let top = card.modifiers.first().map_or(card.node, |modifier| modifier.node);
        let (Some(from), Some(to)) = (card.parent.and_then(|parent| rects.get(&parent)), rects.get(&top))
        else {
            continue;
        };
        let a = from.center_bottom();
        let b = to.center_top();
        if !ui.is_rect_visible(egui::Rect::from_two_pos(a, b)) {
            continue;
        }
        let bend = (a.y + b.y) * 0.5;
        let points = vec![a, egui::pos2(a.x, bend), egui::pos2(b.x, bend), b];
        painter.add(egui::Shape::line(points, line));
    }
    // Card frames enclose the base row and its stack.
    for card in &projection.cards {
        let frame = card
            .modifiers
            .iter()
            .filter_map(|modifier| rects.get(&modifier.node))
            .fold(rects.get(&card.node).copied(), |frame, rect| {
                Some(frame.map_or(*rect, |frame| frame.union(*rect)))
            });
        if let Some(frame) = frame.filter(|frame| ui.is_rect_visible(*frame)) {
            painter.rect_filled(frame, radius, tokens.ground);
            painter.rect_stroke(frame, radius, line, egui::StrokeKind::Inside);
        }
    }
    let mut focus_next = None;
    for (at, row) in rows.iter().enumerate() {
        let Some(rect) = rects.get(&row.node).copied() else {
            continue;
        };
        let id = egui::Id::new(("behavior-tree-node", editor.session, row.node));
        let wanted = pending == Some(row.node);
        let keep_focused = focused_at_start == Some(id);
        // Rows outside the view are skipped; a focused row or one about to take the focus is laid
        // out anyway so keyboard navigation stays active when clipped offscreen.
        if !wanted && !keep_focused && !ui.is_rect_visible(rect) {
            continue;
        }
        let node = &editor.doc.nodes[row.node];
        let label = node_label(node);
        let (issues, error) = marks.get(&row.node).copied().unwrap_or_default();
        let row_response = ui.interact(rect, id, egui::Sense::click_and_drag());
        let row_response = crate::a11y_audit::name(
            row_response,
            egui::WidgetType::Button,
            &row_name(&editor.doc, row, &label, issues),
        );
        if row.base.is_some() {
            painter.rect_filled(rect.shrink(1.0), radius, tokens.raised);
        } else if at > 0 && rows[at - 1].base == Some(row.node) {
            // The base row of a stacked card starts below its modifiers.
            painter.line_segment([rect.left_top(), rect.right_top()], line);
        }
        if picked.contains(&row.node) {
            painter.rect_stroke(
                rect,
                radius,
                ui.visuals().selection.stroke,
                egui::StrokeKind::Inside,
            );
        }
        let inset = ui.spacing().item_spacing.x * 0.5;
        let badge = egui::Rect::from_min_size(
            rect.min + egui::vec2(inset, 3.0),
            egui::vec2(BADGE_WIDTH, rect.height() - 6.0),
        );
        let (badge_fill, badge_text) = if row.order.is_some() {
            (tokens.signal, tokens.on_signal)
        } else {
            (tokens.muted, tokens.text)
        };
        painter.rect_filled(badge, radius, badge_fill);
        painter.text(
            badge.center(),
            egui::Align2::CENTER_CENTER,
            order_text(row.order),
            small.clone(),
            badge_text,
        );
        let mut right = rect.right() - inset;
        if let Some(status) = shown.and_then(|shown| shown.get(row.node)) {
            let color = match status {
                BtStatus::Running => tokens.accents.active,
                BtStatus::Success => tokens.accents.ok,
                BtStatus::Failure => tokens.accents.alert,
            };
            let bar = egui::Rect::from_min_max(
                egui::pos2(rect.right() - STATUS_WIDTH - 1.0, rect.top() + 2.0),
                egui::pos2(rect.right() - 1.0, rect.bottom() - 2.0),
            );
            painter.rect_filled(bar, 0.0, color);
            right -= STATUS_WIDTH;
        }
        if issues > 0 {
            let color = if error { tokens.error } else { tokens.warn };
            let mark = painter.text(
                egui::pos2(right, rect.center().y),
                egui::Align2::RIGHT_CENTER,
                crate::graph_kit::badges::count_text(issues),
                small.clone(),
                color,
            );
            right = mark.left() - inset;
        }
        let text_left = badge.right() + inset;
        let text_clip = egui::Rect::from_min_max(
            egui::pos2(text_left, rect.top()),
            egui::pos2(right.max(text_left), rect.bottom()),
        );
        painter
            .with_clip_rect(text_clip.intersect(painter.clip_rect()))
            .text(
                egui::pos2(text_left, rect.center().y),
                egui::Align2::LEFT_CENTER,
                label,
                body.clone(),
                if row.order.is_some() {
                    tokens.text
                } else {
                    tokens.muted
                },
            );
        if row_response.clicked() {
            actions.push(if ui.input(|input| input.modifiers.shift) {
                Action::ToggleNode(row.node)
            } else {
                Action::Select(Some(row.node))
            });
        }
        if row_response.drag_stopped()
            && let Some(pointer) = row_response.interact_pointer_pos()
            && let Some(other) = rows.iter().find(|other| {
                other.node != row.node && rects.get(&other.node).is_some_and(|rect| rect.contains(pointer))
            })
            && let Ok(op) = super::canvas::drag_tree_edit(&editor.doc, row.node, other.node)
        {
            let label = if matches!(op, BtOp::Reorder { .. }) {
                "reorder"
            } else {
                "connect"
            };
            actions.push(Action::Edit {
                label: label.into(),
                merge_key: None,
                ops: vec![op],
                select_created: false,
            });
        }
        if wanted {
            row_response.request_focus();
            row_response.scroll_to_me(None);
        }
        if row_response.has_focus() {
            crate::canvas_keys::focus_ring(&painter, rect);
            ui.memory_mut(|memory| {
                memory.set_focus_lock_filter(
                    row_response.id,
                    egui::EventFilter {
                        horizontal_arrows: true,
                        vertical_arrows: true,
                        ..Default::default()
                    },
                );
            });
            if keep_focused {
                focus_next = canvas_arrow(ui, at, rows.len()).map(|next| rows[next].node);
            }
        }
    }
    if focus_next.is_some() {
        ui.ctx().request_repaint();
    }
    editor.ui.canvas_focus = focus_next;
    if let Some(nodes) = clip::marquee(ui, &response, &painter, &rects) {
        actions.push(Action::SelectNodes(nodes));
    }
    if let Some(at) = clip::cursor(&response, transform) {
        editor.ui.clipboard_at = at;
    }
    if let Some(action) = clip::shortcut(&response, editor.ui.clipboard_at) {
        actions.push(Action::Clipboard(action));
    }
    let name = tr!(
        "ed-bt-editor-clipboard-behavior-tree-canvas",
        "Behavior tree canvas, { $count } nodes",
        count = editor.doc.nodes.len()
    );
    crate::canvas_keys::name_canvas(ui.ctx(), response.id, &name);
}

fn outline_ui(
    ui: &mut egui::Ui,
    editor: &BtEditor,
    reveal: &mut bool,
    marks: &BTreeMap<usize, (usize, bool)>,
    actions: &mut Vec<Action>,
) {
    let accents = crate::theme::ui_tokens(ui.ctx()).accents;
    let (rows, orphans) = outline_rows(&editor.doc);
    let shown = super::shown_statuses(editor);
    let picked = editor.selected();
    let mut row_ui = |ui: &mut egui::Ui, index: usize, depth: usize| {
        let node = &editor.doc.nodes[index];
        let marks = marks.get(&index).map_or(0, |(count, _)| *count);
        let mut text = format!(
            "{}{} {}{}",
            "    ".repeat(depth),
            kind_name(node.kind),
            node.name,
            if marks > 0 {
                format!("  ⚠{marks}")
            } else {
                String::new()
            }
        );
        if matches!(node.kind, DefKind::Leaf | DefKind::Service | DefKind::StateTree) {
            text.push_str(&format!("  [{}]", node.task));
        }
        let mut label = egui::RichText::new(text);
        if let Some(status) = shown.and_then(|l| l.get(index)) {
            let color = match status {
                BtStatus::Running => accents.active,
                BtStatus::Success => accents.ok,
                BtStatus::Failure => accents.alert,
            };
            label = label.color(color);
        }
        let response = ui.selectable_label(picked.contains(&index), label);
        if *reveal && editor.selected == Some(index) {
            response.scroll_to_me(Some(egui::Align::Center));
            *reveal = false;
        }
        if response.clicked() {
            actions.push(if ui.input(|input| input.modifiers.shift) {
                Action::ToggleNode(index)
            } else {
                Action::Select(Some(index))
            });
        }
        if let Some(status) = shown.and_then(|l| l.get(index)) {
            response.on_hover_text(status_text(*status));
        }
    };
    if editor.doc.nodes.is_empty() {
        ui.weak(tr!(
            "ed-bt-editor-the-tree-is-empty-add",
            "The tree is empty: add a node to make the root."
        ));
        return;
    }
    let orphan_label = usize::from(!orphans.is_empty());
    let row_height = ui.spacing().interact_size.y;
    egui::ScrollArea::vertical()
        .id_salt("bt-outline")
        .max_height(row_height * 12.0)
        .show_rows(
            ui,
            row_height,
            rows.len() + orphan_label + orphans.len(),
            |ui, range| {
                for row in range {
                    if let Some(&(index, depth)) = rows.get(row) {
                        row_ui(ui, index, depth);
                    } else if row == rows.len() {
                        ui.weak(tr!("ed-bt-editor-unconnected-nodes", "Unconnected nodes"));
                    } else if let Some(&index) = orphans.get(row - rows.len() - orphan_label) {
                        row_ui(ui, index, 0);
                    }
                }
            },
        );
}

/// Splits the declaration field into key names (commas or new lines between them).
fn parse_keys(text: &str) -> Vec<String> {
    text.split([',', '\n'])
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .collect()
}

/// The tab's blackboard key declarations: a field of names and a button that replaces the
/// catalog the key pickers list.
fn key_catalog_ui(ui: &mut egui::Ui, editor: &mut BtEditor, actions: &mut Vec<Action>) {
    let names = editor.key_catalog.names();
    if editor.ui.keys_seen.as_slice() != names {
        editor.ui.keys_seen = names.to_vec();
        editor.ui.keys_text = names.join(", ");
    }
    let title = tr!(
        "ed-bt-editor-keys-heading",
        "Blackboard keys ({ $count })",
        count = names.len()
    );
    egui::CollapsingHeader::new(title)
        .id_salt("bt-key-catalog")
        .show(ui, |ui| {
            ui.weak(tr!(
                "ed-bt-editor-keys-help",
                "Declare the keys this tree reads, separated by commas or new lines. Key fields pick from this list."
            ));
            let field = ui.add(
                egui::TextEdit::multiline(&mut editor.ui.keys_text)
                    .desired_rows(2)
                    .desired_width(f32::INFINITY)
                    .hint_text(tr!("ed-bt-editor-keys-hint", "health, target, …")),
            );
            crate::a11y_audit::name(
                field,
                egui::WidgetType::TextEdit,
                &tr!("ed-bt-editor-keys-field", "Blackboard key names"),
            );
            if ui
                .button(tr!("ed-bt-editor-keys-declare", "Declare keys"))
                .clicked()
            {
                actions.push(Action::DeclareKeys(parse_keys(&editor.ui.keys_text)));
            }
        });
}

/// A drop-down of the declared blackboard keys for one key field of node `index`. Only declared
/// names (and, for an optional field, none) can be picked; a current value that is not declared
/// is shown with a warning so it can be repaired. `optional` fields offer "(none)" to clear.
fn key_picker(
    ui: &mut egui::Ui,
    names: &[String],
    (index, field, optional): (usize, KeyField, bool),
    current: &str,
    label: &str,
    actions: &mut Vec<Action>,
) {
    let declared = current.is_empty() || names.binary_search_by(|name| name.as_str().cmp(current)).is_ok();
    let none = tr!("ed-bt-editor-keys-none", "(none)");
    let shown = if current.is_empty() {
        none.clone()
    } else {
        current.to_owned()
    };
    let spoken = if declared {
        tr!(
            "ed-bt-editor-keys-picker",
            "{ $field }: { $key }",
            field = label,
            key = shown.as_str()
        )
    } else {
        tr!(
            "ed-bt-editor-keys-picker-undeclared",
            "{ $field }: { $key } (undeclared)",
            field = label,
            key = shown.as_str()
        )
    };
    let salt = matches!(field, KeyField::RhsKey);
    ui.horizontal(|ui| {
        ui.label(label);
        let pick = |key: &str| Action::SetKey {
            node: index,
            field,
            key: key.to_owned(),
        };
        let combo = egui::ComboBox::from_id_salt(("bt-key-pick", index, salt))
            .selected_text(shown)
            .show_ui(ui, |ui| {
                if optional
                    && ui.selectable_label(current.is_empty(), none.as_str()).clicked()
                    && !current.is_empty()
                {
                    actions.push(pick(""));
                }
                if names.is_empty() {
                    ui.weak(tr!(
                        "ed-bt-editor-keys-declare-first",
                        "Declare blackboard keys first."
                    ));
                }
                crate::virtual_list::rows(
                    ui,
                    ("bt-key-rows", index, salt),
                    names.len(),
                    crate::virtual_list::DROP_DOWN_HEIGHT,
                    |ui, i| {
                        let name = names[i].as_str();
                        if ui.selectable_label(name == current, name).clicked() && name != current {
                            actions.push(pick(name));
                        }
                    },
                );
            });
        crate::a11y_audit::name(combo.response, egui::WidgetType::ComboBox, &spoken);
        if !declared {
            let tokens = crate::theme::ui_tokens(ui.ctx());
            ui.colored_label(
                tokens.warn,
                tr!(
                    "ed-bt-editor-keys-undeclared",
                    "undeclared: pick a declared key to repair"
                ),
            );
        }
    });
}

/// The fields of a `set_node` op a panel edit changes; the rest stay.
#[derive(Default)]
struct Patch {
    name: Option<String>,
    key: Option<String>,
    seconds: Option<f32>,
    times: Option<u32>,
    clear_times: bool,
    task: Option<String>,
    policy: Option<ParallelPolicy>,
    abort: Option<AbortMode>,
    op: Option<BtCompareOp>,
    value_kind: Option<BtValueKind>,
    literal: Option<BtLiteral>,
    literal_hi: Option<BtLiteral>,
    clear_literal: bool,
    clear_literal_hi: bool,
    rhs_key: Option<String>,
}

fn patch(node: usize, p: Patch) -> BtOp {
    BtOp::SetNode {
        node,
        name: p.name,
        kind: None,
        key: p.key,
        seconds: p.seconds,
        times: p.times,
        clear_times: p.clear_times,
        task: p.task,
        policy: p.policy,
        abort: p.abort,
        op: p.op,
        value_kind: p.value_kind,
        literal: p.literal,
        literal_hi: p.literal_hi,
        clear_literal: p.clear_literal,
        clear_literal_hi: p.clear_literal_hi,
        rhs_key: p.rhs_key,
    }
}

fn allows_abort(kind: DefKind) -> bool {
    matches!(
        kind,
        DefKind::Condition
            | DefKind::Compare
            | DefKind::Inverter
            | DefKind::Cooldown
            | DefKind::Repeat
            | DefKind::Timeout
            | DefKind::Service
    )
}

fn push_field(actions: &mut Vec<Action>, index: usize, label: &str, merge: &str, fields: Patch) {
    actions.push(Action::Edit {
        label: label.into(),
        merge_key: Some(format!("{merge}:{index}")),
        ops: vec![patch(index, fields)],
        select_created: false,
    });
}

fn abort_row(ui: &mut egui::Ui, index: usize, current: AbortMode, actions: &mut Vec<Action>) {
    ui.horizontal_wrapped(|ui| {
        ui.label(tr!("ed-bt-editor-abort", "abort"));
        for mode in [
            AbortMode::None,
            AbortMode::AbortSelf,
            AbortMode::LowerPriority,
            AbortMode::Both,
        ] {
            let name = ron::ser::to_string(&mode).unwrap_or_default();
            if ui.selectable_label(current == mode, name).clicked() {
                push_field(
                    actions,
                    index,
                    "set abort",
                    "abort",
                    Patch {
                        abort: Some(mode),
                        ..Patch::default()
                    },
                );
            }
        }
    });
}

fn compare_fields(
    ui: &mut egui::Ui,
    index: usize,
    node: &regia_ai::DefNode,
    names: &[String],
    actions: &mut Vec<Action>,
) {
    key_picker(
        ui,
        names,
        (index, KeyField::Key, false),
        &node.key,
        &tr!("ed-bt-editor-blackboard-key", "blackboard key"),
        actions,
    );
    ui.horizontal_wrapped(|ui| {
        ui.label(tr!("ed-bt-editor-op", "op"));
        for op in [
            BtCompareOp::Eq,
            BtCompareOp::Ne,
            BtCompareOp::Lt,
            BtCompareOp::Le,
            BtCompareOp::Gt,
            BtCompareOp::Ge,
            BtCompareOp::IsSet,
            BtCompareOp::InRange,
        ] {
            let name = ron::ser::to_string(&op).unwrap_or_default();
            if ui.selectable_label(node.op == op, name).clicked() {
                push_field(
                    actions,
                    index,
                    "set op",
                    "op",
                    Patch {
                        op: Some(op),
                        ..Patch::default()
                    },
                );
            }
        }
    });
    ui.horizontal_wrapped(|ui| {
        ui.label(tr!("ed-bt-editor-type", "type"));
        for kind in [
            BtValueKind::Bool,
            BtValueKind::Int,
            BtValueKind::Float,
            BtValueKind::Tag,
            BtValueKind::Entity,
        ] {
            let name = ron::ser::to_string(&kind).unwrap_or_default();
            if ui.selectable_label(node.value_kind == kind, name).clicked() {
                push_field(
                    actions,
                    index,
                    "set value kind",
                    "kind",
                    Patch {
                        value_kind: Some(kind),
                        ..Patch::default()
                    },
                );
            }
        }
    });
    literal_row(
        ui,
        index,
        "literal",
        node.value_kind,
        node.literal.as_ref(),
        false,
        actions,
    );
    if node.op == BtCompareOp::InRange {
        literal_row(
            ui,
            index,
            "high",
            node.value_kind,
            node.literal_hi.as_ref(),
            true,
            actions,
        );
    }
    // A right-hand key compares against another key instead of the literal; ranges and presence
    // checks take none, but a stale one stays visible so it can be cleared.
    if !matches!(node.op, BtCompareOp::InRange | BtCompareOp::IsSet) || !node.rhs_key.is_empty() {
        key_picker(
            ui,
            names,
            (index, KeyField::RhsKey, true),
            &node.rhs_key,
            &tr!("ed-bt-editor-other-key", "other key"),
            actions,
        );
    }
}

fn literal_row(
    ui: &mut egui::Ui,
    index: usize,
    label: &str,
    kind: BtValueKind,
    current: Option<&BtLiteral>,
    high: bool,
    actions: &mut Vec<Action>,
) {
    let store = |value: BtLiteral| {
        if high {
            Patch {
                literal_hi: Some(value),
                ..Patch::default()
            }
        } else {
            Patch {
                literal: Some(value),
                ..Patch::default()
            }
        }
    };
    ui.horizontal(|ui| {
        ui.label(label);
        match kind {
            BtValueKind::Bool => {
                let mut on = matches!(current, Some(BtLiteral::Bool(true)));
                if ui.checkbox(&mut on, tr!("ed-bt-editor-true", "true")).changed() {
                    push_field(actions, index, "set literal", label, store(BtLiteral::Bool(on)));
                }
            }
            BtValueKind::Int => {
                let mut value = match current {
                    Some(BtLiteral::Int(n)) => *n,
                    _ => 0,
                };
                if ui.add(egui::DragValue::new(&mut value)).changed() {
                    push_field(actions, index, "set literal", label, store(BtLiteral::Int(value)));
                }
            }
            BtValueKind::Float => {
                let mut value = match current {
                    Some(BtLiteral::Float(n)) => *n,
                    _ => 0.0,
                };
                if ui.add(egui::DragValue::new(&mut value).speed(0.05)).changed() {
                    push_field(
                        actions,
                        index,
                        "set literal",
                        label,
                        store(BtLiteral::Float(value)),
                    );
                }
            }
            BtValueKind::Tag => {
                let mut text = match current {
                    Some(BtLiteral::Tag(text)) => text.clone(),
                    _ => String::new(),
                };
                if ui.add(crate::controls::floor_text_line(ui, &mut text)).changed() {
                    push_field(
                        actions,
                        index,
                        "set literal",
                        label,
                        store(BtLiteral::Tag(text.clone())),
                    );
                }
            }
            BtValueKind::Entity => {
                let mut value = match current {
                    Some(BtLiteral::Entity(n)) => *n,
                    _ => 0,
                };
                if ui.add(egui::DragValue::new(&mut value)).changed() {
                    push_field(
                        actions,
                        index,
                        "set literal",
                        label,
                        store(BtLiteral::Entity(value)),
                    );
                }
            }
        }
    });
}

fn inspector_ui(ui: &mut egui::Ui, editor: &mut BtEditor, tasks: &[String], actions: &mut Vec<Action>) {
    let Some(index) = editor.selected.filter(|s| *s < editor.doc.nodes.len()) else {
        ui.weak(tr!(
            "ed-bt-editor-select-a-node-to-edit",
            "Select a node to edit it."
        ));
        return;
    };
    let node = editor.doc.nodes[index].clone();
    let parent = editor.doc.nodes.iter().position(|n| n.children.contains(&index));
    let revision = editor.revision;
    ui.label(tr!(
        "ed-bt-editor-node",
        "Node { $index }: { $n }",
        index = index,
        n = kind_name(node.kind)
    ));
    // Name.
    let stale = editor
        .ui
        .name_text
        .as_ref()
        .is_none_or(|(n, r, _)| *n != index || *r != revision);
    if stale {
        editor.ui.name_text = Some((index, revision, node.name.clone()));
    }
    if let Some((_, _, text)) = editor.ui.name_text.as_mut() {
        ui.horizontal(|ui| {
            ui.label(tr!("ed-bt-editor-name", "name"));
            if ui.add(crate::controls::floor_text_line(ui, text)).changed() {
                actions.push(Action::Edit {
                    label: "rename".into(),
                    merge_key: Some(format!("name:{index}")),
                    ops: vec![patch(
                        index,
                        Patch {
                            name: Some(text.clone()),
                            ..Patch::default()
                        },
                    )],
                    select_created: false,
                });
            }
        });
    }
    // Parameters by kind.
    match node.kind {
        DefKind::Condition => key_picker(
            ui,
            editor.key_catalog.names(),
            (index, KeyField::Key, false),
            &node.key,
            &tr!("ed-bt-editor-blackboard-key", "blackboard key"),
            actions,
        ),
        DefKind::Cooldown | DefKind::Timeout => {
            let mut seconds = node.seconds;
            ui.horizontal(|ui| {
                ui.label(tr!("ed-bt-editor-seconds", "seconds"));
                if ui
                    .add(egui::DragValue::new(&mut seconds).speed(0.05).range(0.0..=3600.0))
                    .changed()
                {
                    actions.push(Action::Edit {
                        label: "set seconds".into(),
                        merge_key: Some(format!("seconds:{index}")),
                        ops: vec![patch(
                            index,
                            Patch {
                                seconds: Some(seconds),
                                ..Patch::default()
                            },
                        )],
                        select_created: false,
                    });
                }
            });
        }
        DefKind::Repeat => {
            let mut forever = node.times.is_none();
            let mut times = node.times.unwrap_or(1);
            ui.horizontal(|ui| {
                if ui
                    .checkbox(
                        &mut forever,
                        tr!("ed-bt-editor-repeat-for-ever", "repeat for ever"),
                    )
                    .changed()
                {
                    let op = if forever {
                        patch(
                            index,
                            Patch {
                                clear_times: true,
                                ..Patch::default()
                            },
                        )
                    } else {
                        patch(
                            index,
                            Patch {
                                times: Some(times),
                                ..Patch::default()
                            },
                        )
                    };
                    actions.push(Action::Edit {
                        label: "set repeat".into(),
                        merge_key: None,
                        ops: vec![op],
                        select_created: false,
                    });
                }
                if !forever
                    && ui
                        .add(egui::DragValue::new(&mut times).range(1..=1_000_000))
                        .changed()
                {
                    actions.push(Action::Edit {
                        label: "set times".into(),
                        merge_key: Some(format!("times:{index}")),
                        ops: vec![patch(
                            index,
                            Patch {
                                times: Some(times),
                                ..Patch::default()
                            },
                        )],
                        select_created: false,
                    });
                }
            });
        }
        DefKind::Parallel => {
            ui.horizontal(|ui| {
                ui.label(tr!("ed-bt-editor-policy", "policy"));
                for policy in [ParallelPolicy::RequireAll, ParallelPolicy::RequireOne] {
                    let name = ron::ser::to_string(&policy).unwrap_or_default();
                    if ui.selectable_label(node.policy == policy, name).clicked() {
                        actions.push(Action::Edit {
                            label: "set policy".into(),
                            merge_key: None,
                            ops: vec![patch(
                                index,
                                Patch {
                                    policy: Some(policy),
                                    ..Patch::default()
                                },
                            )],
                            select_created: false,
                        });
                    }
                }
            });
        }
        DefKind::Leaf | DefKind::Service => {
            let mut task = node.task.clone();
            ui.horizontal(|ui| {
                ui.label(tr!("ed-bt-editor-task", "task"));
                let changed = ui.add(crate::controls::floor_text_line(ui, &mut task)).changed();
                egui::ComboBox::from_id_salt("bt-task-pick")
                    .selected_text(tr!("ed-bt-editor-registered", "registered"))
                    .show_ui(ui, |ui| {
                        for t in tasks {
                            if ui.selectable_label(*t == node.task, t).clicked() {
                                task.clone_from(t);
                                actions.push(Action::Edit {
                                    label: "pick task".into(),
                                    merge_key: None,
                                    ops: vec![patch(
                                        index,
                                        Patch {
                                            task: Some(t.clone()),
                                            ..Patch::default()
                                        },
                                    )],
                                    select_created: false,
                                });
                            }
                        }
                    });
                if changed {
                    actions.push(Action::Edit {
                        label: "set task".into(),
                        merge_key: Some(format!("task:{index}")),
                        ops: vec![patch(
                            index,
                            Patch {
                                task: Some(task.clone()),
                                ..Patch::default()
                            },
                        )],
                        select_created: false,
                    });
                }
            });
            if node.kind == DefKind::Service {
                let mut seconds = node.seconds;
                ui.horizontal(|ui| {
                    ui.label(tr!("ed-bt-editor-seconds", "seconds"));
                    if ui
                        .add(egui::DragValue::new(&mut seconds).speed(0.05).range(0.0..=3600.0))
                        .changed()
                    {
                        actions.push(Action::Edit {
                            label: "set seconds".into(),
                            merge_key: Some(format!("seconds:{index}")),
                            ops: vec![patch(
                                index,
                                Patch {
                                    seconds: Some(seconds),
                                    ..Patch::default()
                                },
                            )],
                            select_created: false,
                        });
                    }
                });
            }
        }
        DefKind::Compare => compare_fields(ui, index, &node, editor.key_catalog.names(), actions),
        DefKind::StateTree => {
            let mut task = node.task.clone();
            ui.horizontal(|ui| {
                ui.label(tr!("ed-bt-editor-state-tree", "state tree"));
                if ui.add(crate::controls::floor_text_line(ui, &mut task)).changed() {
                    push_field(
                        actions,
                        index,
                        "set state tree",
                        "task",
                        Patch {
                            task: Some(task.clone()),
                            ..Patch::default()
                        },
                    );
                }
            });
        }
        DefKind::Selector | DefKind::Sequence | DefKind::Inverter => {}
    }
    if is_decorator(node.kind) {
        key_picker(
            ui,
            editor.key_catalog.names(),
            (index, KeyField::Key, true),
            &node.key,
            &tr!("ed-bt-editor-keys-observed", "observed key"),
            actions,
        );
    }
    if allows_abort(node.kind) {
        abort_row(ui, index, node.abort, actions);
    }
    // Structure.
    ui.horizontal_wrapped(|ui| {
        if let Some(p) = parent {
            let at = editor.doc.nodes[p]
                .children
                .iter()
                .position(|c| *c == index)
                .unwrap_or(0);
            let last = editor.doc.nodes[p].children.len().saturating_sub(1);
            if ui
                .add_enabled(at > 0, egui::Button::new(tr!("ed-bt-editor-move-up", "Move up")))
                .clicked()
            {
                actions.push(Action::Edit {
                    label: "move up".into(),
                    merge_key: None,
                    ops: vec![BtOp::Reorder {
                        parent: p,
                        from: at,
                        to: at - 1,
                    }],
                    select_created: false,
                });
            }
            if ui
                .add_enabled(
                    at < last,
                    egui::Button::new(tr!("ed-bt-editor-move-down", "Move down")),
                )
                .clicked()
            {
                actions.push(Action::Edit {
                    label: "move down".into(),
                    merge_key: None,
                    ops: vec![BtOp::Reorder {
                        parent: p,
                        from: at,
                        to: at + 1,
                    }],
                    select_created: false,
                });
            }
            if ui.button(tr!("ed-bt-editor-disconnect", "Disconnect")).clicked() {
                actions.push(Action::Edit {
                    label: "disconnect".into(),
                    merge_key: None,
                    ops: vec![BtOp::Disconnect {
                        parent: p,
                        child: index,
                    }],
                    select_created: false,
                });
            }
        }
        if editor.doc.root != index && ui.button(tr!("ed-bt-editor-make-root", "Make root")).clicked() {
            actions.push(Action::Edit {
                label: "set root".into(),
                merge_key: None,
                ops: vec![BtOp::SetRoot { node: index }],
                select_created: false,
            });
        }
        if ui
            .button(tr!("ed-bt-editor-remove", "Remove"))
            .on_hover_text(tr!(
                "ed-bt-editor-removes-the-node-and-everything",
                "removes the node and everything below it"
            ))
            .clicked()
        {
            actions.push(Action::Edit {
                label: "remove".into(),
                merge_key: None,
                ops: vec![BtOp::RemoveNode {
                    node: index,
                    subtree: true,
                }],
                select_created: false,
            });
        }
        if ui
            .button(tr!("ed-bt-editor-remove-keep-children", "Remove (keep children)"))
            .clicked()
        {
            actions.push(Action::Edit {
                label: "remove".into(),
                merge_key: None,
                ops: vec![BtOp::RemoveNode {
                    node: index,
                    subtree: false,
                }],
                select_created: false,
            });
        }
    });
    // Connect under another node.
    let candidates: Vec<usize> = (0..editor.doc.nodes.len())
        .filter(|c| *c != index && Some(*c) != parent && can_take_child(&editor.doc, *c))
        .collect();
    if !candidates.is_empty() {
        ui.horizontal(|ui| {
            ui.label(tr!("ed-bt-editor-connect-under", "connect under"));
            egui::ComboBox::from_id_salt("bt-connect")
                .selected_text(tr!("ed-bt-editor-choose-a-node", "choose a node"))
                .show_ui(ui, |ui| {
                    for c in candidates {
                        let n = &editor.doc.nodes[c];
                        if ui
                            .selectable_label(false, format!("{c}: {} {}", kind_name(n.kind), n.name))
                            .clicked()
                        {
                            actions.push(Action::Edit {
                                label: "connect".into(),
                                merge_key: None,
                                ops: vec![BtOp::Connect {
                                    parent: c,
                                    child: index,
                                    index: None,
                                }],
                                select_created: false,
                            });
                        }
                    }
                });
        });
    }
}

fn issues_ui(ui: &mut egui::Ui, issues: &[BtIssue], actions: &mut Vec<Action>) {
    let accents = crate::theme::ui_tokens(ui.ctx()).accents;
    if issues.is_empty() {
        ui.colored_label(accents.ok, tr!("ed-bt-editor-no-issues", "no issues"));
        return;
    }
    egui::ScrollArea::vertical()
        .id_salt("bt-issues")
        .max_height(120.0)
        .show(ui, |ui| {
            for issue in issues {
                let color = if issue.severity == BtSeverity::Error {
                    accents.error_text
                } else {
                    accents.log_warn
                };
                let text = egui::RichText::new(format!("{}: {}", issue.code, issue.message)).color(color);
                if ui.selectable_label(false, text).clicked() {
                    actions.push(Action::Select(issue.node));
                }
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn draw_once(world: &mut World, ctx: &egui::Context) {
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1000.0, 800.0),
            )),
            ..Default::default()
        };
        let mut output = ctx.run_ui(raw, |ui| bt_editor_panel(ui, world));
        output.textures_delta.clear();
    }

    fn open_with_tree(world: &mut World) {
        world.insert_resource(crate::command::UndoStack::new());
        let mut editor = BtEditor::default();
        editor.new_tree(None);
        world.insert_resource(editor);
        let ops = [
            add_op(DefKind::Selector, None, None),
            add_op(DefKind::Leaf, Some(0), Some("game::A".into())),
            add_op(DefKind::Cooldown, Some(0), None),
            add_op(DefKind::Leaf, Some(2), Some("game::B".into())),
        ];
        edit(world, "build", None, &ops).expect("builds");
    }

    #[test]
    fn the_panel_draws_headless_without_editing() {
        let mut world = World::new();
        open_with_tree(&mut world);
        let doc = world.resource::<BtEditor>().doc.clone();
        let depth = world.resource::<crate::command::UndoStack>().undo_depth();
        world.resource_mut::<BtEditor>().selected = Some(2);
        let ctx = egui::Context::default();
        for _ in 0..2 {
            draw_once(&mut world, &ctx);
        }
        let editor = world.resource::<BtEditor>();
        assert_eq!(editor.doc, doc, "drawing does not edit the document");
        assert_eq!(world.resource::<crate::command::UndoStack>().undo_depth(), depth);
        assert_eq!(editor.selected, Some(2));
    }

    #[test]
    fn the_panel_draws_with_live_state_and_an_empty_tree() {
        let mut world = World::new();
        open_with_tree(&mut world);
        {
            let mut editor = world.resource_mut::<BtEditor>();
            editor.selected = Some(1);
            editor.agents = vec![7];
            editor.live = Some(super::super::LiveView {
                entity: 7,
                ticks: 3,
                last_status: BtStatus::Running,
                node_status: vec![
                    BtStatus::Running,
                    BtStatus::Failure,
                    BtStatus::Running,
                    BtStatus::Success,
                ],
                changed_at: vec![0; 4],
                matches_document: true,
            });
        }
        let ctx = egui::Context::default();
        draw_once(&mut world, &ctx);
        let mut empty = World::new();
        empty.insert_resource(crate::command::UndoStack::new());
        let mut editor = BtEditor::default();
        editor.new_tree(None);
        empty.insert_resource(editor);
        draw_once(&mut empty, &ctx);
    }

    #[test]
    fn outline_lists_the_tree_depth_first_and_the_unconnected_nodes() {
        let mut world = World::new();
        open_with_tree(&mut world);
        edit(
            &mut world,
            "orphan",
            None,
            &[add_op(DefKind::Sequence, None, None)],
        )
        .expect("adds");
        let (rows, orphans) = outline_rows(&world.resource::<BtEditor>().doc);
        assert_eq!(rows, vec![(0, 0), (1, 1), (2, 1), (3, 2)]);
        assert_eq!(orphans, vec![4]);
    }

    #[test]
    fn panel_actions_are_undoable_edits() {
        let mut world = World::new();
        open_with_tree(&mut world);
        let depth = world.resource::<crate::command::UndoStack>().undo_depth();
        perform(
            &mut world,
            Action::Edit {
                label: "move down".into(),
                merge_key: None,
                ops: vec![BtOp::Reorder {
                    parent: 0,
                    from: 0,
                    to: 1,
                }],
                select_created: false,
            },
        );
        assert_eq!(world.resource::<BtEditor>().doc.nodes[0].children, vec![2, 1]);
        assert_eq!(
            world.resource::<crate::command::UndoStack>().undo_depth(),
            depth + 1
        );
        perform(&mut world, Action::Undo);
        assert_eq!(world.resource::<BtEditor>().doc.nodes[0].children, vec![1, 2]);
        // A refused op becomes the toast and changes nothing.
        perform(
            &mut world,
            Action::Edit {
                label: "bad".into(),
                merge_key: None,
                ops: vec![BtOp::Connect {
                    parent: 1,
                    child: 0,
                    index: None,
                }],
                select_created: false,
            },
        );
        assert!(world.resource::<BtEditor>().toast.contains("would_cycle"));
    }

    #[test]
    fn new_and_open_warn_before_discarding_unsaved_work() {
        let mut world = World::new();
        open_with_tree(&mut world);
        perform(&mut world, Action::New);
        assert!(world.resource::<BtEditor>().toast.contains("unsaved"));
        assert_eq!(
            world.resource::<BtEditor>().doc.nodes.len(),
            4,
            "the first press only warns"
        );
        perform(&mut world, Action::New);
        assert!(world.resource::<BtEditor>().doc.nodes.is_empty());
    }
}

#[cfg(test)]
#[path = "panel_canvas_tests.rs"]
mod canvas_tests;
