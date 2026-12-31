// SPDX-License-Identifier: MPL-2.0
//! The GOAP panel: toolbar (new/open/save, undo/redo, validity), the fact table, the action list with
//! the selected action's preconditions and effects as chips, the goal list with the selected goal's
//! conditions and weights, the runtime's validation error inline and the "plan from state" preview.
//! Edits are collected while drawing and applied through [`super::edit`] afterwards, so a refused edit
//! (the runtime would not load the result) changes nothing and says why. Colors come from the theme
//! tokens only.

use std::collections::BTreeMap;

use regia_ai::goap_asset::{GoapCmp, GoapDef, GoapFactKind};
use regia_ecs::prelude::*;

use super::{
    GoapEditor, GoapIssue, GoapOp, GoapPreview, OpValue, PREVIEW_MAX_NODES, edit, issue, preview,
    resolve_path,
};

/// What a preview was computed for: the document revision, the start state and the goal name.
type PreviewKey = (u64, Vec<(String, i64)>, String);

/// The panel's own state (not part of the document; not undone).
#[derive(Default)]
pub struct PanelState {
    /// Open / save-as path field.
    path_field: String,
    /// The revision at which New or Open warned about unsaved work.
    discard_armed: Option<u64>,
    /// Text buffers of document names by field id: (revision loaded at, text).
    text: BTreeMap<String, (u64, String)>,
    /// The new fact's name and whether it is an integer.
    new_fact: String,
    new_fact_int: bool,
    /// The chip builder: the fact, the comparison, the boolean and integer values, add-or-assign.
    chip_fact: String,
    chip_cmp: usize,
    chip_bool: bool,
    chip_int: i64,
    chip_add: bool,
    /// The last refused edit's reason, shown until the next edit.
    refusal: Option<String>,
    /// The preview's start state by fact name.
    start: BTreeMap<String, i64>,
    /// The preview's goal (empty: by priority).
    preview_goal: String,
    /// The preview computed for `preview_key`.
    pub(crate) preview: Option<Result<GoapPreview, String>>,
    /// The revision, start state and goal the preview was computed for.
    preview_key: Option<PreviewKey>,
    /// The egui frame the preview was last checked on: egui may run a panel's UI more than once per
    /// frame, and the preview is computed at most once per frame.
    preview_frame: Option<u64>,
    /// How many times the preview was computed (the headless tests count it).
    pub(crate) preview_runs: u64,
}

/// What the panel asks for after drawing.
enum Request {
    New,
    Open(String),
    Save(Option<String>),
    Undo,
    Redo,
    Edit {
        label: String,
        merge_key: Option<String>,
        ops: Vec<GoapOp>,
    },
    SelectAction(Option<usize>),
    SelectGoal(Option<usize>),
}

fn edit_action(label: impl Into<String>, merge_key: Option<String>, op: GoapOp) -> Request {
    Request::Edit {
        label: label.into(),
        merge_key,
        ops: vec![op],
    }
}

/// Draws the panel.
pub fn goap_editor_panel(ui: &mut egui::Ui, world: &mut World) {
    if !world.contains_resource::<GoapEditor>() {
        world.init_resource::<GoapEditor>();
    }
    let (undo, redo) = crate::command::next_in_panel(world, crate::shell::Panel::Goap);
    let _span = tracing::debug_span!(target: "regia_editor", "goap_editor_panel").entered();
    let mut actions = Vec::new();
    world.resource_scope(|_world, mut editor: Mut<GoapEditor>| {
        draw(ui, &mut editor, (undo, redo), &mut actions);
    });
    for action in actions {
        perform(world, action);
    }
}

fn may_replace_document(editor: &mut GoapEditor) -> bool {
    if !editor.has_unsaved_work() || editor.ui.discard_armed == Some(editor.revision) {
        return true;
    }
    editor.ui.discard_armed = Some(editor.revision);
    editor.toast = "unsaved changes: press again to discard them".into();
    false
}

fn perform(world: &mut World, action: Request) {
    if matches!(action, Request::New | Request::Open(_))
        && !may_replace_document(&mut world.resource_mut::<GoapEditor>())
    {
        return;
    }
    let result: Result<(), String> = match action {
        Request::Undo => {
            crate::command::step_panel(
                world,
                crate::shell::Panel::Goap,
                crate::command::HistoryDirection::Undo,
            );
            Ok(())
        }
        Request::Redo => {
            crate::command::step_panel(
                world,
                crate::shell::Panel::Goap,
                crate::command::HistoryDirection::Redo,
            );
            Ok(())
        }
        Request::New => {
            world.resource_mut::<GoapEditor>().new_document(None);
            Ok(())
        }
        Request::Open(path) => {
            let path = resolve_path(world, &path);
            world
                .resource_mut::<GoapEditor>()
                .open(&path)
                .map_err(|(code, message)| format!("{code}: {message}"))
        }
        Request::Save(path) => {
            let path = path.map(|p| resolve_path(world, &p));
            world
                .resource_mut::<GoapEditor>()
                .save(path.as_deref())
                .map(|_| ())
                .map_err(|(reason, message)| format!("{reason}: {message}"))
        }
        Request::Edit {
            label,
            merge_key,
            ops,
        } => match edit(world, &label, merge_key, &ops) {
            Ok(()) => {
                world.resource_mut::<GoapEditor>().ui.refusal = None;
                Ok(())
            }
            Err(e) => {
                let text = match e.code {
                    Some(code) => format!("refused ({}, {code}): {}", e.reason, e.message),
                    None => format!("refused ({}): {}", e.reason, e.message),
                };
                world.resource_mut::<GoapEditor>().ui.refusal = Some(text.clone());
                Err(text)
            }
        },
        Request::SelectAction(row) => {
            world.resource_mut::<GoapEditor>().selected_action = row;
            Ok(())
        }
        Request::SelectGoal(row) => {
            world.resource_mut::<GoapEditor>().selected_goal = row;
            Ok(())
        }
    };
    if let Err(err) = result {
        world.resource_mut::<GoapEditor>().toast = err;
    }
}

fn draw(
    ui: &mut egui::Ui,
    editor: &mut GoapEditor,
    (undo, redo): (Option<String>, Option<String>),
    actions: &mut Vec<Request>,
) {
    let accents = crate::theme::ui_tokens(ui.ctx()).accents;
    let problem = editor.doc.as_ref().and_then(issue);
    toolbar(ui, editor, problem.as_ref(), (undo, redo), actions);
    ui.separator();
    let Some(doc) = editor.doc.clone() else {
        ui.weak(tr!(
            "ed-goap-editor-no-document-is-open-new",
            "No document is open. New starts a .goap.ron; Open reads one."
        ));
        return;
    };
    if let Some(problem) = &problem {
        ui.colored_label(
            accents.error_text,
            tr!(
                "ed-goap-editor-the-runtime-will-not-load",
                "{ $code }: { $message } (the runtime will not load this file)",
                code = problem.code,
                message = problem.message
            ),
        );
    }
    if let Some(refusal) = &editor.ui.refusal {
        ui.colored_label(accents.error_text, refusal.as_str());
    }
    egui::ScrollArea::vertical()
        .id_salt("goap-editor-scroll")
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(tr!("ed-goap-editor-name", "Name"));
                if let Some(text) = text_buffer(ui, editor, "doc-name", &doc.name, 220.0) {
                    actions.push(edit_action("rename the file", None, GoapOp::SetName { text }));
                }
            });
            egui::CollapsingHeader::new(tr!(
                "ed-goap-editor-facts",
                "Facts ({ $len })",
                len = doc.facts.len()
            ))
            .id_salt("goap-facts")
            .default_open(true)
            .show(ui, |ui| facts_ui(ui, editor, &doc, problem.as_ref(), actions));
            egui::CollapsingHeader::new(tr!(
                "ed-goap-editor-actions",
                "Actions ({ $len })",
                len = doc.actions.len()
            ))
            .id_salt("goap-actions")
            .default_open(true)
            .show(ui, |ui| actions_ui(ui, editor, &doc, problem.as_ref(), actions));
            egui::CollapsingHeader::new(tr!(
                "ed-goap-editor-goals",
                "Goals ({ $len })",
                len = doc.goals.len()
            ))
            .id_salt("goap-goals")
            .default_open(true)
            .show(ui, |ui| goals_ui(ui, editor, &doc, problem.as_ref(), actions));
            egui::CollapsingHeader::new(tr!(
                "ed-goap-editor-live",
                "Live ({ $len })",
                len = editor.live.len()
            ))
            .id_salt("goap-live")
            .default_open(true)
            .show(ui, |ui| {
                if editor.live.is_empty() {
                    ui.weak(tr!(
                        "ed-goap-editor-press-play-a-running-goap",
                        "Press Play: a running GOAP agent shows its path, action and plan steps here."
                    ));
                }
                for agent in &editor.live {
                    let path = if agent.path.is_empty() {
                        "(built in code)"
                    } else {
                        agent.path.as_str()
                    };
                    let action = if agent.action.is_empty() {
                        "-"
                    } else {
                        agent.action.as_str()
                    };
                    ui.label(tr!(
                        "ed-goap-editor-agent-line",
                        "agent { $entity }  { $path }  { $action }  { $steps }",
                        entity = agent.entity,
                        path = path,
                        action = action,
                        steps = agent.steps.join(", ")
                    ));
                }
            });
            egui::CollapsingHeader::new(tr!("ed-goap-editor-plan-from-state", "Plan from state"))
                .id_salt("goap-preview")
                .default_open(true)
                .show(ui, |ui| preview_ui(ui, editor, &doc, problem.is_none()));
        });
}

fn toolbar(
    ui: &mut egui::Ui,
    editor: &mut GoapEditor,
    problem: Option<&GoapIssue>,
    (undo, redo): (Option<String>, Option<String>),
    actions: &mut Vec<Request>,
) {
    let accents = crate::theme::ui_tokens(ui.ctx()).accents;
    ui.horizontal_wrapped(|ui| {
        if ui
            .button(tr!("ed-goap-editor-new-goap-ron", "New .goap.ron"))
            .clicked()
        {
            actions.push(Request::New);
        }
        ui.add(
            crate::controls::floor_singleline(ui, &mut editor.ui.path_field)
                .hint_text(tr!("ed-goap-editor-assets-ai-goap-ron", "assets/ai/….goap.ron"))
                .desired_width(220.0),
        );
        if ui.button(tr!("ed-goap-editor-open", "Open")).clicked() && !editor.ui.path_field.is_empty() {
            actions.push(Request::Open(editor.ui.path_field.clone()));
        }
        if ui
            .add_enabled(
                editor.path.is_some(),
                egui::Button::new(tr!("ed-goap-editor-save", "Save")),
            )
            .clicked()
        {
            actions.push(Request::Save(None));
        }
        if ui.button(tr!("ed-goap-editor-save-as", "Save as")).clicked() && !editor.ui.path_field.is_empty() {
            actions.push(Request::Save(Some(editor.ui.path_field.clone())));
        }
        ui.separator();
        if ui
            .add_enabled(
                undo.is_some(),
                egui::Button::new(tr!("ed-goap-editor-undo", "Undo")),
            )
            .on_hover_text(undo.unwrap_or_default())
            .clicked()
        {
            actions.push(Request::Undo);
        }
        if ui
            .add_enabled(
                redo.is_some(),
                egui::Button::new(tr!("ed-goap-editor-redo", "Redo")),
            )
            .on_hover_text(redo.unwrap_or_default())
            .clicked()
        {
            actions.push(Request::Redo);
        }
        ui.separator();
        if editor.is_open() {
            let name = editor
                .path
                .as_ref()
                .map_or_else(|| "(unsaved document)".to_string(), |p| p.display().to_string());
            ui.weak(if editor.dirty() { format!("{name} *") } else { name });
            if problem.is_none() {
                ui.colored_label(accents.ok, tr!("ed-goap-editor-valid", "valid"));
            } else {
                ui.colored_label(accents.error_text, tr!("ed-goap-editor-invalid", "invalid"));
            }
        }
    });
}

/// One button that sends a document edit (every edit button of the panel is drawn here).
fn edit_button(ui: &mut egui::Ui, enabled: bool, text: &str) -> bool {
    ui.add_enabled(enabled, egui::Button::new(text).small()).clicked()
}

/// One number field of the document (costs, priorities, weights). Returns the new value when it
/// changed.
fn number(ui: &mut egui::Ui, label: &str, value: f32, speed: f64) -> Option<f32> {
    let mut v = value;
    ui.label(label);
    let changed = ui
        .add(egui::DragValue::new(&mut v).speed(speed).max_decimals(4))
        .changed();
    (changed && v.to_bits() != value.to_bits()).then_some(v)
}

/// One whole-number field of the chip builder or the start state.
fn whole_number(ui: &mut egui::Ui, value: &mut i64) -> bool {
    ui.add(egui::DragValue::new(value).speed(0.2)).changed()
}

/// One on/off box of the chip builder or the start state.
fn toggle(ui: &mut egui::Ui, value: &mut bool, text: &str) -> bool {
    ui.checkbox(value, text).changed()
}

/// One selectable row (an action or a goal).
fn row(ui: &mut egui::Ui, selected: bool, text: egui::RichText) -> bool {
    ui.selectable_label(selected, text).clicked()
}

/// One drop-down of names; returns the index picked when it changed.
fn choice(ui: &mut egui::Ui, id: &str, current: usize, options: &[String]) -> Option<usize> {
    let mut picked = None;
    egui::ComboBox::from_id_salt(id)
        .selected_text(options.get(current).map_or("", String::as_str))
        .show_ui(ui, |ui| {
            for (i, option) in options.iter().enumerate() {
                if ui.selectable_label(i == current, option.as_str()).clicked() && i != current {
                    picked = Some(i);
                }
            }
        });
    picked
}

/// A text field over a document name: kept in a buffer while typing, sent as an edit on Enter or when
/// focus leaves. Returns the text to apply.
fn text_buffer(
    ui: &mut egui::Ui,
    editor: &mut GoapEditor,
    id: &str,
    value: &str,
    width: f32,
) -> Option<String> {
    let revision = editor.revision;
    let entry = editor
        .ui
        .text
        .entry(id.to_string())
        .or_insert_with(|| (revision, value.to_string()));
    if entry.0 != revision {
        *entry = (revision, value.to_string());
    }
    let response = ui.add(crate::controls::floor_singleline(ui, &mut entry.1).desired_width(width));
    (response.lost_focus() && entry.1 != value).then(|| entry.1.clone())
}

/// A chip: a framed label with a remove button. Returns whether remove was pressed.
fn chip(ui: &mut egui::Ui, text: &str) -> bool {
    let tokens = crate::theme::ui_tokens(ui.ctx());
    let radius = ui.visuals().widgets.inactive.corner_radius;
    let mut removed = false;
    egui::Frame::new()
        .fill(tokens.well)
        .stroke(egui::Stroke::new(1.0, tokens.line))
        .corner_radius(radius)
        .inner_margin(egui::Margin::symmetric(4, 1))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(text);
                removed = crate::a11y_audit::glyph_button(
                    ui,
                    "x",
                    &tr!("ed-goap-editor-remove", "Remove { $text }", text = text),
                )
                .clicked();
            });
        });
    removed
}

fn marked(text: &str, flagged: bool, color: egui::Color32) -> egui::RichText {
    if flagged {
        egui::RichText::new(format!("{text}  (!)")).color(color)
    } else {
        egui::RichText::new(text)
    }
}

fn facts_ui(
    ui: &mut egui::Ui,
    editor: &mut GoapEditor,
    doc: &GoapDef,
    problem: Option<&GoapIssue>,
    actions: &mut Vec<Request>,
) {
    let accents = crate::theme::ui_tokens(ui.ctx()).accents;
    let kinds = ["bool".to_string(), "int".to_string()];
    for (i, fact) in doc.facts.iter().enumerate() {
        ui.horizontal(|ui| {
            let flagged = problem.is_some_and(|p| p.section == Some("fact") && p.index == Some(i));
            if flagged {
                ui.colored_label(accents.error_text, "(!)");
            }
            if let Some(to) = text_buffer(ui, editor, &format!("fact-{i}"), &fact.name, 140.0) {
                actions.push(edit_action(
                    "rename a fact",
                    None,
                    GoapOp::RenameFact {
                        name: fact.name.clone(),
                        to,
                    },
                ));
            }
            let current = usize::from(fact.kind == GoapFactKind::Int);
            if let Some(k) = choice(ui, &format!("goap-fact-kind-{i}"), current, &kinds) {
                actions.push(edit_action(
                    "change a fact's kind",
                    None,
                    GoapOp::SetFactKind {
                        name: fact.name.clone(),
                        kind: kinds[k].clone(),
                    },
                ));
            }
            if edit_button(ui, true, "Remove") {
                actions.push(edit_action(
                    "remove a fact",
                    None,
                    GoapOp::RemoveFact {
                        name: fact.name.clone(),
                    },
                ));
            }
        });
    }
    ui.horizontal(|ui| {
        ui.add(
            crate::controls::floor_singleline(ui, &mut editor.ui.new_fact)
                .hint_text(tr!("ed-goap-editor-new-fact", "new fact"))
                .desired_width(140.0),
        );
        toggle(ui, &mut editor.ui.new_fact_int, "integer");
        if edit_button(ui, !editor.ui.new_fact.is_empty(), "Add fact") {
            actions.push(edit_action(
                "add a fact",
                None,
                GoapOp::AddFact {
                    name: std::mem::take(&mut editor.ui.new_fact),
                    kind: if editor.ui.new_fact_int { "int" } else { "bool" }.into(),
                },
            ));
        }
    });
}

/// The chip builder: a fact, then a value (and a comparison or add flag for an integer fact). Returns
/// the op parts `(fact, cmp, value, add)` when the button is pressed.
fn chip_builder(
    ui: &mut egui::Ui,
    editor: &mut GoapEditor,
    doc: &GoapDef,
    id: &str,
    effect: bool,
) -> Option<(String, Option<String>, OpValue, bool)> {
    if doc.facts.is_empty() {
        ui.weak(tr!(
            "ed-goap-editor-declare-a-fact-first",
            "Declare a fact first."
        ));
        return None;
    }
    let names: Vec<String> = doc.facts.iter().map(|f| f.name.clone()).collect();
    let mut current = names.iter().position(|n| *n == editor.ui.chip_fact).unwrap_or(0);
    let mut out = None;
    ui.horizontal(|ui| {
        if let Some(k) = choice(ui, &format!("{id}-fact"), current, &names) {
            current = k;
        }
        editor.ui.chip_fact.clone_from(&names[current]);
        let kind = doc.facts[current].kind;
        let mut cmp = None;
        let value = match kind {
            GoapFactKind::Bool => {
                toggle(ui, &mut editor.ui.chip_bool, "true");
                OpValue::Bool(editor.ui.chip_bool)
            }
            GoapFactKind::Int => {
                if effect {
                    toggle(ui, &mut editor.ui.chip_add, "add");
                } else {
                    let symbols: Vec<String> = GoapCmp::ALL.iter().map(|c| c.symbol().to_string()).collect();
                    if let Some(k) = choice(ui, &format!("{id}-cmp"), editor.ui.chip_cmp, &symbols) {
                        editor.ui.chip_cmp = k;
                    }
                    cmp = Some(GoapCmp::ALL[editor.ui.chip_cmp.min(5)].name().to_string());
                }
                whole_number(ui, &mut editor.ui.chip_int);
                OpValue::Int(editor.ui.chip_int)
            }
        };
        let add = effect && kind == GoapFactKind::Int && editor.ui.chip_add;
        if edit_button(ui, true, if effect { "Add effect" } else { "Add condition" }) {
            out = Some((names[current].clone(), cmp, value, add));
        }
    });
    out
}

fn actions_ui(
    ui: &mut egui::Ui,
    editor: &mut GoapEditor,
    doc: &GoapDef,
    problem: Option<&GoapIssue>,
    actions: &mut Vec<Request>,
) {
    let accents = crate::theme::ui_tokens(ui.ctx()).accents;
    for (i, action) in doc.actions.iter().enumerate() {
        let flagged = problem.is_some_and(|p| p.section == Some("action") && p.index == Some(i));
        let text = format!("{}  (cost {})", action.name, action.cost);
        if row(
            ui,
            editor.selected_action == Some(i),
            marked(&text, flagged, accents.error_text),
        ) {
            actions.push(Request::SelectAction(Some(i)));
        }
    }
    ui.horizontal(|ui| {
        if edit_button(ui, true, "Add action") {
            actions.push(edit_action(
                "add an action",
                None,
                GoapOp::AddAction {
                    name: None,
                    cost: None,
                    index: None,
                },
            ));
            actions.push(Request::SelectAction(Some(doc.actions.len())));
        }
        if let Some(a) = editor.selected_action.filter(|a| *a < doc.actions.len()) {
            if edit_button(ui, a > 0, "Up") {
                actions.push(edit_action(
                    "move an action",
                    None,
                    GoapOp::MoveAction { action: a, to: a - 1 },
                ));
                actions.push(Request::SelectAction(Some(a - 1)));
            }
            if edit_button(ui, a + 1 < doc.actions.len(), "Down") {
                actions.push(edit_action(
                    "move an action",
                    None,
                    GoapOp::MoveAction { action: a, to: a + 1 },
                ));
                actions.push(Request::SelectAction(Some(a + 1)));
            }
            if edit_button(ui, true, "Remove action") {
                actions.push(edit_action(
                    "remove an action",
                    None,
                    GoapOp::RemoveAction { action: a },
                ));
            }
        }
    });
    let Some(a) = editor.selected_action.filter(|a| *a < doc.actions.len()) else {
        return;
    };
    let action = &doc.actions[a];
    ui.separator();
    ui.horizontal(|ui| {
        ui.label(tr!("ed-goap-editor-name", "Name"));
        if let Some(name) = text_buffer(ui, editor, &format!("action-{a}"), &action.name, 160.0) {
            actions.push(edit_action(
                "rename an action",
                None,
                GoapOp::SetAction {
                    action: a,
                    name: Some(name),
                    cost: None,
                    leaf: None,
                },
            ));
        }
        if let Some(cost) = number(ui, "Cost", action.cost, 0.05) {
            actions.push(edit_action(
                "change a cost",
                Some(format!("goap-cost-{a}")),
                GoapOp::SetAction {
                    action: a,
                    name: None,
                    cost: Some(cost),
                    leaf: None,
                },
            ));
        }
        ui.label(tr!("ed-goap-editor-leaf", "Leaf"));
        let leaf = action.leaf.clone().unwrap_or_default();
        if let Some(leaf) = text_buffer(ui, editor, &format!("leaf-{a}"), &leaf, 160.0) {
            actions.push(edit_action(
                "change a leaf",
                None,
                GoapOp::SetAction {
                    action: a,
                    name: None,
                    cost: None,
                    leaf: Some(leaf),
                },
            ));
        }
    });
    ui.label(tr!("ed-goap-editor-preconditions", "Preconditions"));
    ui.horizontal_wrapped(|ui| {
        for (c, cond) in action.requires.iter().enumerate() {
            if chip(ui, &cond.label()) {
                actions.push(edit_action(
                    "remove a precondition",
                    None,
                    GoapOp::RemovePrecondition { action: a, index: c },
                ));
            }
        }
    });
    if let Some((fact, cmp, value, _)) = chip_builder(ui, editor, doc, &format!("goap-pre-{a}"), false) {
        actions.push(edit_action(
            "add a precondition",
            None,
            GoapOp::AddPrecondition {
                action: a,
                fact,
                cmp,
                value,
            },
        ));
    }
    ui.label(tr!("ed-goap-editor-effects", "Effects"));
    ui.horizontal_wrapped(|ui| {
        for (e, effect) in action.effects.iter().enumerate() {
            if chip(ui, &effect.label()) {
                actions.push(edit_action(
                    "remove an effect",
                    None,
                    GoapOp::RemoveEffect { action: a, index: e },
                ));
            }
        }
    });
    if let Some((fact, _, value, add)) = chip_builder(ui, editor, doc, &format!("goap-eff-{a}"), true) {
        actions.push(edit_action(
            "add an effect",
            None,
            GoapOp::AddEffect {
                action: a,
                fact,
                value,
                add,
            },
        ));
    }
}

fn goals_ui(
    ui: &mut egui::Ui,
    editor: &mut GoapEditor,
    doc: &GoapDef,
    problem: Option<&GoapIssue>,
    actions: &mut Vec<Request>,
) {
    let accents = crate::theme::ui_tokens(ui.ctx()).accents;
    for (i, goal) in doc.goals.iter().enumerate() {
        let flagged = problem.is_some_and(|p| p.section == Some("goal") && p.index == Some(i));
        let text = format!("{}  (priority {})", goal.name, goal.priority);
        if row(
            ui,
            editor.selected_goal == Some(i),
            marked(&text, flagged, accents.error_text),
        ) {
            actions.push(Request::SelectGoal(Some(i)));
        }
    }
    ui.horizontal(|ui| {
        if edit_button(ui, true, "Add goal") {
            actions.push(edit_action(
                "add a goal",
                None,
                GoapOp::AddGoal {
                    name: None,
                    priority: None,
                },
            ));
            actions.push(Request::SelectGoal(Some(doc.goals.len())));
        }
        if let Some(g) = editor.selected_goal.filter(|g| *g < doc.goals.len())
            && edit_button(ui, true, "Remove goal")
        {
            actions.push(edit_action("remove a goal", None, GoapOp::RemoveGoal { goal: g }));
        }
    });
    let Some(g) = editor.selected_goal.filter(|g| *g < doc.goals.len()) else {
        return;
    };
    let goal = &doc.goals[g];
    ui.separator();
    ui.horizontal(|ui| {
        ui.label(tr!("ed-goap-editor-name", "Name"));
        if let Some(name) = text_buffer(ui, editor, &format!("goal-{g}"), &goal.name, 160.0) {
            actions.push(edit_action(
                "rename a goal",
                None,
                GoapOp::SetGoal {
                    goal: g,
                    name: Some(name),
                    priority: None,
                },
            ));
        }
        if let Some(priority) = number(ui, "Priority", goal.priority, 0.1) {
            actions.push(edit_action(
                "change a priority",
                Some(format!("goap-priority-{g}")),
                GoapOp::SetGoal {
                    goal: g,
                    name: None,
                    priority: Some(priority),
                },
            ));
        }
    });
    ui.label(tr!("ed-goap-editor-conditions", "Conditions"));
    ui.horizontal_wrapped(|ui| {
        for (c, cond) in goal.conditions.iter().enumerate() {
            if chip(ui, &cond.label()) {
                actions.push(edit_action(
                    "remove a goal condition",
                    None,
                    GoapOp::RemoveCondition { goal: g, index: c },
                ));
            }
        }
    });
    if let Some((fact, cmp, value, _)) = chip_builder(ui, editor, doc, &format!("goap-goal-{g}"), false) {
        actions.push(edit_action(
            "add a goal condition",
            None,
            GoapOp::AddCondition {
                goal: g,
                fact,
                cmp,
                value,
            },
        ));
    }
    let mut facts: Vec<&str> = goal.conditions.iter().map(|c| c.fact()).collect();
    facts.sort_unstable();
    facts.dedup();
    if !facts.is_empty() {
        ui.label(tr!(
            "ed-goap-editor-heuristic-weights-1-when-unset",
            "Heuristic weights (1 when unset)"
        ));
        for fact in facts {
            ui.horizontal(|ui| {
                let weight = goal.weights.get(fact).copied().unwrap_or(1.0);
                if let Some(w) = number(ui, fact, weight, 0.05) {
                    actions.push(edit_action(
                        "change a weight",
                        Some(format!("goap-weight-{g}-{fact}")),
                        GoapOp::SetWeight {
                            goal: g,
                            fact: fact.to_string(),
                            weight: Some(w),
                        },
                    ));
                }
                if goal.weights.contains_key(fact) && edit_button(ui, true, "Clear") {
                    actions.push(edit_action(
                        "clear a weight",
                        None,
                        GoapOp::SetWeight {
                            goal: g,
                            fact: fact.to_string(),
                            weight: None,
                        },
                    ));
                }
            });
        }
    }
}

fn preview_ui(ui: &mut egui::Ui, editor: &mut GoapEditor, doc: &GoapDef, valid: bool) {
    let accents = crate::theme::ui_tokens(ui.ctx()).accents;
    if !valid {
        ui.weak(tr!(
            "ed-goap-editor-fix-the-error-above-to",
            "Fix the error above to plan."
        ));
        return;
    }
    // Facts the document no longer declares drop out of the start state.
    editor
        .ui
        .start
        .retain(|name, _| doc.facts.iter().any(|f| f.name == *name));
    ui.label(tr!("ed-goap-editor-start-state", "Start state"));
    ui.horizontal_wrapped(|ui| {
        for fact in &doc.facts {
            let value = editor.ui.start.entry(fact.name.clone()).or_insert(0);
            match fact.kind {
                GoapFactKind::Bool => {
                    let mut on = *value != 0;
                    if toggle(ui, &mut on, &fact.name) {
                        *value = i64::from(on);
                    }
                }
                GoapFactKind::Int => {
                    ui.label(fact.name.as_str());
                    whole_number(ui, value);
                }
            }
        }
    });
    let mut goals: Vec<String> = vec!["(by priority)".to_string()];
    goals.extend(doc.goals.iter().map(|g| g.name.clone()));
    let current = doc
        .goals
        .iter()
        .position(|g| g.name == editor.ui.preview_goal)
        .map_or(0, |i| i + 1);
    ui.horizontal(|ui| {
        ui.label(tr!("ed-goap-editor-goal", "Goal"));
        if let Some(k) = choice(ui, "goap-preview-goal", current, &goals) {
            editor.ui.preview_goal = if k == 0 { String::new() } else { goals[k].clone() };
        }
    });
    // Planned at most once per egui frame, and only when the document, the start or the goal moved.
    let frame = ui.ctx().cumulative_frame_nr();
    if editor.ui.preview_frame != Some(frame) {
        editor.ui.preview_frame = Some(frame);
        let start: Vec<(String, i64)> = editor.ui.start.iter().map(|(k, v)| (k.clone(), *v)).collect();
        let key = (editor.revision, start.clone(), editor.ui.preview_goal.clone());
        if editor.ui.preview_key.as_ref() != Some(&key) {
            let goal = (!editor.ui.preview_goal.is_empty()).then_some(editor.ui.preview_goal.as_str());
            editor.ui.preview = Some(preview(doc, &start, goal, PREVIEW_MAX_NODES).map_err(|e| e.message));
            editor.ui.preview_key = Some(key);
            editor.ui.preview_runs += 1;
        }
    }
    match &editor.ui.preview {
        Some(Ok(p)) => match (&p.goal, &p.error) {
            (None, _) => {
                ui.colored_label(
                    accents.ok,
                    tr!(
                        "ed-goap-editor-every-goal-holds-in-this",
                        "Every goal holds in this state: nothing to plan."
                    ),
                );
            }
            (Some(goal), Some(error)) => {
                ui.colored_label(accents.error_text, format!("{goal}: {error}"));
            }
            (Some(goal), None) if p.satisfied => {
                ui.colored_label(
                    accents.ok,
                    tr!(
                        "ed-goap-editor-already-holds",
                        "{ $goal } already holds.",
                        goal = goal
                    ),
                );
            }
            (Some(goal), None) => {
                ui.label(tr!(
                    "ed-goap-editor-steps-total-cost-nodes",
                    "{ $goal }: { $len } steps, total cost { $total_cost } ({ $nodes_expanded } nodes)",
                    goal = goal,
                    len = p.steps.len(),
                    total_cost = p.total_cost,
                    nodes_expanded = p.nodes_expanded
                ));
                for (i, step) in p.steps.iter().enumerate() {
                    let leaf = step
                        .leaf
                        .as_deref()
                        .map(|l| format!("  -> {l}"))
                        .unwrap_or_default();
                    ui.monospace(tr!(
                        "ed-goap-editor-cost",
                        "{ $n }. { $name }  (cost { $cost }){ $leaf }",
                        n = i + 1,
                        name = step.name,
                        cost = step.cost,
                        leaf = leaf
                    ));
                }
            }
        },
        Some(Err(message)) => {
            ui.colored_label(accents.error_text, message.as_str());
        }
        None => {}
    }
}
