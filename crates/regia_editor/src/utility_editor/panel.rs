// SPDX-License-Identifier: MPL-2.0
//! The Utility AI panel: toolbar (new/open/save, undo/redo, validity), the option list, the selected
//! option's considerations with a curve plot each, the runtime's validation error inline, a preview
//! for typed-in inputs and, while the game plays, the watched reasoner's last decision. Edits are
//! collected while drawing and applied through [`super::edit`] afterwards, so a refused edit (the
//! runtime would not load the result) changes nothing and says why.

use std::collections::BTreeMap;

use egui::{Color32, Pos2, Sense, Stroke, Vec2};
use regia_ecs::prelude::*;

use super::{
    CurveRef, DET_CURVE_KINDS, LiveView, PLOT_SAMPLES, Preview, SaveOptions, UTILITY_CURVE_KINDS, UtilityDoc,
    UtilityEditor, UtilityIssue, UtilityKind, UtilityOp, curve_samples, edit, preview, preview_inputs,
    resolve_path, save_document,
};

/// The panel's own state (not part of the document; not undone).
#[derive(Default)]
pub struct PanelState {
    /// Open / save-as path field.
    path_field: String,
    /// The revision at which New or Open warned about unsaved work.
    discard_armed: Option<u64>,
    /// Text buffer of the selected option's name: (option, revision loaded at, text).
    name_text: Option<(usize, u64, String)>,
    /// Text buffers of `.utility.ron` consideration keys: (option, consideration) -> (revision, text).
    key_text: BTreeMap<(usize, usize), (u64, String)>,
    /// The new input's name (`.detutility.ron`).
    new_input: String,
    /// The last refused edit's reason, shown until the next edit.
    refusal: Option<String>,
    /// Preview input values by name.
    preview_values: BTreeMap<String, f32>,
    /// The preview computed for (revision, values) at `preview_key`.
    preview: Option<Preview>,
    /// The revision and values the preview was computed for.
    preview_key: Option<(u64, Vec<(String, u32)>)>,
    /// The egui frame the preview was last checked on: egui may run a panel's UI more than once per
    /// frame, and the preview is computed at most once per frame.
    preview_frame: Option<u64>,
    /// How many times the preview was computed (the headless tests count it).
    pub(crate) preview_runs: u64,
}

impl PanelState {
    /// Typed preview values for `names`. A name the user has not set reads as 0.
    pub(crate) fn stored_inputs(&self, names: &[String]) -> Vec<(String, f32)> {
        names
            .iter()
            .map(|name| {
                (
                    name.clone(),
                    self.preview_values.get(name).copied().unwrap_or(0.0),
                )
            })
            .collect()
    }
}

/// What the panel asks for after drawing.
enum Action {
    New(UtilityKind),
    Open(String),
    Save(Option<String>, SaveOptions),
    /// Re-read the open file, discarding unsaved edits (the changed-on-disk prompt).
    Reload,
    Undo,
    Redo,
    Edit {
        label: String,
        merge_key: Option<String>,
        ops: Vec<UtilityOp>,
    },
    Select(Option<usize>),
    Watch(u64),
}

fn edit_action(label: impl Into<String>, merge_key: Option<String>, op: UtilityOp) -> Action {
    Action::Edit {
        label: label.into(),
        merge_key,
        ops: vec![op],
    }
}

/// Draws the panel.
pub fn utility_editor_panel(ui: &mut egui::Ui, world: &mut World) {
    if !world.contains_resource::<UtilityEditor>() {
        world.init_resource::<UtilityEditor>();
    }
    let (undo, redo) = crate::command::next_in_panel(world, crate::shell::Panel::UtilityAi);
    let _span = tracing::debug_span!(target: "regia_editor", "utility_editor_panel").entered();
    let mut actions = Vec::new();
    world.resource_scope(|_world, mut editor: Mut<UtilityEditor>| {
        draw(ui, &mut editor, (undo, redo), &mut actions);
    });
    for action in actions {
        perform(world, action);
    }
}

fn may_replace_document(editor: &mut UtilityEditor) -> bool {
    if !editor.has_unsaved_work() || editor.ui.discard_armed == Some(editor.revision) {
        return true;
    }
    editor.ui.discard_armed = Some(editor.revision);
    editor.toast = "unsaved changes: press again to discard them".into();
    false
}

fn perform(world: &mut World, action: Action) {
    if matches!(action, Action::New(_) | Action::Open(_))
        && !may_replace_document(&mut world.resource_mut::<UtilityEditor>())
    {
        return;
    }
    let result: Result<(), String> = match action {
        Action::Undo => {
            crate::command::step_panel(
                world,
                crate::shell::Panel::UtilityAi,
                crate::command::HistoryDirection::Undo,
            );
            Ok(())
        }
        Action::Redo => {
            crate::command::step_panel(
                world,
                crate::shell::Panel::UtilityAi,
                crate::command::HistoryDirection::Redo,
            );
            Ok(())
        }
        Action::New(kind) => {
            world.resource_mut::<UtilityEditor>().new_document(kind, None);
            Ok(())
        }
        Action::Open(path) => {
            let path = resolve_path(world, &path);
            world
                .resource_mut::<UtilityEditor>()
                .open(&path)
                .map_err(|(code, message)| format!("{code}: {message}"))
        }
        Action::Save(path, options) => {
            let path = path.map(|p| resolve_path(world, &p));
            save_document(world, path.as_deref(), options)
                .map(|_| ())
                .map_err(|(reason, message)| format!("{reason}: {message}"))
        }
        Action::Reload => world
            .resource_mut::<UtilityEditor>()
            .reload()
            .map_err(|(code, message)| format!("{code}: {message}")),
        Action::Edit {
            label,
            merge_key,
            ops,
        } => match edit(world, &label, merge_key, &ops) {
            Ok(()) => {
                world.resource_mut::<UtilityEditor>().ui.refusal = None;
                Ok(())
            }
            Err(e) => {
                let text = match e.code {
                    Some(code) => format!("refused ({}, {code}): {}", e.reason, e.message),
                    None => format!("refused ({}): {}", e.reason, e.message),
                };
                world.resource_mut::<UtilityEditor>().ui.refusal = Some(text.clone());
                Err(text)
            }
        },
        Action::Select(option) => {
            world.resource_mut::<UtilityEditor>().selected = option;
            Ok(())
        }
        Action::Watch(entity) => {
            world.resource_mut::<UtilityEditor>().watch = Some(entity);
            Ok(())
        }
    };
    if let Err(err) = result {
        world.resource_mut::<UtilityEditor>().toast = err;
    }
}

fn draw(
    ui: &mut egui::Ui,
    editor: &mut UtilityEditor,
    (undo, redo): (Option<String>, Option<String>),
    actions: &mut Vec<Action>,
) {
    let accents = crate::theme::ui_tokens(ui.ctx()).accents;
    let issue = editor.doc.as_ref().and_then(UtilityDoc::issue);
    toolbar(ui, editor, issue.as_ref(), (undo, redo), actions);
    disk_prompts(ui, editor, actions);
    ui.separator();
    let Some(doc) = editor.doc.clone() else {
        ui.weak(
            tr!("ed-utility-editor-no-document-is-open-new", "No document is open. New starts a .utility.ron (ECS reasoner) or a .detutility.ron (lockstep catalogue); Open reads one."),
        );
        return;
    };
    if let Some(issue) = &issue {
        ui.colored_label(
            accents.error_text,
            tr!(
                "ed-utility-editor-the-runtime-will-not-load",
                "{ $code }: { $message } (the runtime will not load this file)",
                code = issue.code,
                message = issue.message
            ),
        );
    }
    if let Some(refusal) = &editor.ui.refusal {
        ui.colored_label(accents.error_text, refusal.as_str());
    }
    ui.columns(2, |cols| {
        document_ui(&mut cols[0], editor, &doc, issue.as_ref(), actions);
        option_ui(&mut cols[1], editor, &doc, issue.as_ref(), actions);
    });
    ui.separator();
    preview_ui(ui, editor, &doc);
    live_ui(ui, editor, &doc, actions);
}

fn toolbar(
    ui: &mut egui::Ui,
    editor: &mut UtilityEditor,
    issue: Option<&UtilityIssue>,
    (undo, redo): (Option<String>, Option<String>),
    actions: &mut Vec<Action>,
) {
    let accents = crate::theme::ui_tokens(ui.ctx()).accents;
    ui.horizontal_wrapped(|ui| {
        for kind in [UtilityKind::Utility, UtilityKind::DetUtility] {
            if ui
                .button(tr!(
                    "ed-utility-editor-new",
                    "New { $suffix }",
                    suffix = kind.suffix()
                ))
                .clicked()
            {
                actions.push(Action::New(kind));
            }
        }
        ui.add(
            crate::controls::floor_singleline(ui, &mut editor.ui.path_field)
                .hint_text(tr!(
                    "ed-utility-editor-assets-ai-utility-ron",
                    "assets/ai/….utility.ron"
                ))
                .desired_width(220.0),
        );
        if ui.button(tr!("ed-utility-editor-open", "Open")).clicked() && !editor.ui.path_field.is_empty() {
            actions.push(Action::Open(editor.ui.path_field.clone()));
        }
        if ui
            .add_enabled(
                editor.path.is_some(),
                egui::Button::new(tr!("ed-utility-editor-save", "Save")),
            )
            .clicked()
        {
            actions.push(Action::Save(None, SaveOptions::default()));
        }
        if ui.button(tr!("ed-utility-editor-save-as", "Save as")).clicked()
            && !editor.ui.path_field.is_empty()
        {
            actions.push(Action::Save(
                Some(editor.ui.path_field.clone()),
                SaveOptions::default(),
            ));
        }
        ui.separator();
        if ui
            .add_enabled(
                undo.is_some(),
                egui::Button::new(tr!("ed-utility-editor-undo", "Undo")),
            )
            .on_hover_text(undo.unwrap_or_default())
            .clicked()
        {
            actions.push(Action::Undo);
        }
        if ui
            .add_enabled(
                redo.is_some(),
                egui::Button::new(tr!("ed-utility-editor-redo", "Redo")),
            )
            .on_hover_text(redo.unwrap_or_default())
            .clicked()
        {
            actions.push(Action::Redo);
        }
        ui.separator();
        if editor.is_open() {
            let name = editor
                .path
                .as_ref()
                .map_or_else(|| "(unsaved document)".to_string(), |p| p.display().to_string());
            ui.weak(if editor.dirty() { format!("{name} *") } else { name });
            if issue.is_none() {
                ui.colored_label(accents.ok, tr!("ed-utility-editor-valid", "valid"));
            } else {
                ui.colored_label(accents.error_text, tr!("ed-utility-editor-invalid", "invalid"));
            }
        }
    });
}

/// The changed-on-disk prompt and the unknown-fields warning (ADR-8691): the file changed while the
/// document had unsaved edits, or a save was refused for it, so the panel offers Reload (discard the
/// edits), Keep mine (overwrite the file) or Save as (the path field); a `.utility.ron` with fields
/// the format does not know refuses a rewriting save until they are fixed or dropped.
fn disk_prompts(ui: &mut egui::Ui, editor: &UtilityEditor, actions: &mut Vec<Action>) {
    let accents = crate::theme::ui_tokens(ui.ctx()).accents;
    if editor.disk_conflict() {
        ui.horizontal_wrapped(|ui| {
            ui.colored_label(
                accents.error_text,
                tr!(
                    "ed-utility-editor-the-file-changed-on-disk",
                    "The file changed on disk since it was opened or saved."
                ),
            );
            if ui
                .button(tr!("ed-utility-editor-reload-from-disk", "Reload from disk"))
                .clicked()
            {
                actions.push(Action::Reload);
            }
            if ui
                .button(tr!("ed-utility-editor-keep-mine", "Keep mine"))
                .clicked()
            {
                actions.push(Action::Save(
                    None,
                    SaveOptions {
                        overwrite: true,
                        ..SaveOptions::default()
                    },
                ));
            }
            ui.weak(tr!(
                "ed-utility-editor-or-save-as-another-path",
                "or Save as another path"
            ));
        });
    }
    if !editor.unknown_fields().is_empty() {
        ui.horizontal_wrapped(|ui| {
            ui.colored_label(
                accents.error_text,
                tr!(
                    "ed-utility-editor-fields-this-format-does-not",
                    "Fields this format does not know: { $n } (a save of an edit would drop them).",
                    n = editor.unknown_fields().join(", ")
                ),
            );
            if ui
                .button(tr!("ed-utility-editor-save-without-them", "Save without them"))
                .clicked()
            {
                actions.push(Action::Save(
                    None,
                    SaveOptions {
                        drop_unknown_fields: true,
                        ..SaveOptions::default()
                    },
                ));
            }
        });
    }
}

/// One button that sends a document edit (every edit button of the panel is drawn here).
fn edit_button(ui: &mut egui::Ui, enabled: bool, text: &str) -> bool {
    ui.add_enabled(enabled, egui::Button::new(text).small()).clicked()
}

/// One number field that sends a document edit (every number of the document is drawn here). Returns
/// the new value when it changed.
fn number(ui: &mut egui::Ui, label: &str, value: f32, speed: f64) -> Option<f32> {
    let mut v = value;
    ui.label(label);
    let changed = ui
        .add(egui::DragValue::new(&mut v).speed(speed).max_decimals(4))
        .changed();
    (changed && v.to_bits() != value.to_bits()).then_some(v)
}

fn document_ui(
    ui: &mut egui::Ui,
    editor: &mut UtilityEditor,
    doc: &UtilityDoc,
    issue: Option<&UtilityIssue>,
    actions: &mut Vec<Action>,
) {
    let accents = crate::theme::ui_tokens(ui.ctx()).accents;
    match doc {
        UtilityDoc::Utility(def) => {
            ui.horizontal(|ui| {
                ui.label(tr!("ed-utility-editor-selection", "Selection"));
                let current = match def.selection {
                    regia_ai::SelectionMode::Best => "best",
                    regia_ai::SelectionMode::WeightedRandom { .. } => "weighted_random",
                };
                egui::ComboBox::from_id_salt("utility-selection")
                    .selected_text(current)
                    .show_ui(ui, |ui| {
                        for mode in ["best", "weighted_random"] {
                            if ui.selectable_label(current == mode, mode).clicked() && current != mode {
                                actions.push(edit_action(
                                    "selection mode",
                                    None,
                                    UtilityOp::SetSelection {
                                        mode: mode.into(),
                                        top_n: None,
                                        margin: None,
                                    },
                                ));
                            }
                        }
                    });
            });
            if let regia_ai::SelectionMode::WeightedRandom { top_n, margin } = def.selection {
                ui.horizontal(|ui| {
                    let mut n = top_n;
                    ui.label(tr!("ed-utility-editor-top-n", "top n"));
                    if ui.add(egui::DragValue::new(&mut n).range(1..=64)).changed() && n != top_n {
                        actions.push(edit_action(
                            "top n",
                            Some("selection:top_n".into()),
                            UtilityOp::SetSelection {
                                mode: "weighted_random".into(),
                                top_n: Some(n),
                                margin: Some(margin),
                            },
                        ));
                    }
                    if let Some(v) = number(ui, "margin", margin, 0.01) {
                        actions.push(edit_action(
                            "margin",
                            Some("selection:margin".into()),
                            UtilityOp::SetSelection {
                                mode: "weighted_random".into(),
                                top_n: Some(top_n),
                                margin: Some(v),
                            },
                        ));
                    }
                });
                ui.horizontal(|ui| {
                    let mut seed = def.seed;
                    ui.label(tr!("ed-utility-editor-seed", "seed"));
                    if ui.add(egui::DragValue::new(&mut seed)).changed() && seed != def.seed {
                        actions.push(edit_action(
                            "seed",
                            Some("seed".into()),
                            UtilityOp::SetSeed { seed },
                        ));
                    }
                });
            }
        }
        UtilityDoc::DetUtility(file) => {
            ui.strong(tr!("ed-utility-editor-inputs", "Inputs"));
            for input in &file.inputs {
                ui.horizontal(|ui| {
                    ui.label(input.name.as_str());
                    if edit_button(ui, true, "Remove") {
                        actions.push(edit_action(
                            format!("remove input {}", input.name),
                            None,
                            UtilityOp::RemoveInput {
                                name: input.name.clone(),
                            },
                        ));
                    }
                });
            }
            ui.horizontal(|ui| {
                ui.add(
                    crate::controls::floor_singleline(ui, &mut editor.ui.new_input)
                        .hint_text(tr!("ed-utility-editor-input-name", "input name"))
                        .desired_width(120.0),
                );
                if edit_button(ui, !editor.ui.new_input.is_empty(), "Add input") {
                    actions.push(edit_action(
                        "add input",
                        None,
                        UtilityOp::AddInput {
                            name: std::mem::take(&mut editor.ui.new_input),
                        },
                    ));
                }
            });
            ui.separator();
        }
    }
    ui.horizontal(|ui| {
        ui.strong(tr!("ed-utility-editor-options", "Options"));
        if edit_button(ui, true, "Add option") {
            actions.push(edit_action(
                "add option",
                None,
                UtilityOp::AddOption {
                    name: None,
                    index: None,
                },
            ));
            actions.push(Action::Select(Some(doc.option_count())));
        }
    });
    egui::ScrollArea::vertical()
        .id_salt("utility-options")
        .max_height(260.0)
        .show(ui, |ui| {
            for o in 0..doc.option_count() {
                let name = doc.option_name(o).unwrap_or_default();
                let marked = issue.is_some_and(|i| i.option == Some(o));
                let mut text = egui::RichText::new(tr!(
                    "ed-utility-editor-considerations",
                    "{ $name }  ({ $n } considerations)",
                    name = name,
                    n = doc.consideration_count(o)
                ));
                if marked {
                    text = text.color(accents.error_text);
                }
                if ui.selectable_label(editor.selected == Some(o), text).clicked() {
                    actions.push(Action::Select(Some(o)));
                }
            }
        });
    if let Some(o) = editor.selected.filter(|o| *o < doc.option_count()) {
        let last = doc.option_count() - 1;
        ui.horizontal(|ui| {
            if edit_button(ui, o > 0, "Move up") {
                actions.push(edit_action(
                    "move option",
                    None,
                    UtilityOp::MoveOption { option: o, to: o - 1 },
                ));
                actions.push(Action::Select(Some(o - 1)));
            }
            if edit_button(ui, o < last, "Move down") {
                actions.push(edit_action(
                    "move option",
                    None,
                    UtilityOp::MoveOption { option: o, to: o + 1 },
                ));
                actions.push(Action::Select(Some(o + 1)));
            }
            if edit_button(ui, true, "Remove option") {
                actions.push(edit_action(
                    "remove option",
                    None,
                    UtilityOp::RemoveOption { option: o },
                ));
            }
        });
    }
}

/// A `set_curve` op of option `o`, consideration `c` with every field unset.
fn curve_op(o: usize, c: usize) -> UtilityOp {
    UtilityOp::SetCurve {
        option: o,
        consideration: c,
        kind: None,
        slope: None,
        exponent: None,
        x_shift: None,
        y_shift: None,
        points: None,
        m: None,
        k: None,
        b: None,
        c: None,
    }
}

/// [`curve_op`] with the named number set.
fn curve_number_op(o: usize, c: usize, field: &str, v: f32) -> UtilityOp {
    let mut op = curve_op(o, c);
    if let UtilityOp::SetCurve {
        slope,
        exponent,
        x_shift,
        y_shift,
        m,
        k,
        b,
        c,
        ..
    } = &mut op
    {
        let slot = match field {
            "slope" => slope,
            "exponent" => exponent,
            "x_shift" => x_shift,
            "y_shift" => y_shift,
            "m" => m,
            "k" => k,
            "b" => b,
            _ => c,
        };
        *slot = Some(v);
    }
    op
}

/// A `set_consideration` op with every field unset.
fn consideration_op(o: usize, c: usize) -> UtilityOp {
    UtilityOp::SetConsideration {
        option: o,
        consideration: c,
        input: None,
        min: None,
        max: None,
        weight: None,
        multiplier: None,
    }
}

/// A `set_option` op with every field unset.
fn option_op(o: usize) -> UtilityOp {
    UtilityOp::SetOption {
        option: o,
        name: None,
        weight: None,
        cooldown: None,
        momentum: None,
        min_score: None,
    }
}

fn option_ui(
    ui: &mut egui::Ui,
    editor: &mut UtilityEditor,
    doc: &UtilityDoc,
    issue: Option<&UtilityIssue>,
    actions: &mut Vec<Action>,
) {
    let Some(o) = editor.selected.filter(|o| *o < doc.option_count()) else {
        ui.weak(tr!(
            "ed-utility-editor-select-an-option-to-edit",
            "Select an option to edit its considerations."
        ));
        return;
    };
    let revision = editor.revision;
    // The name commits on Enter or when the field loses focus (a half-typed name is not an edit).
    let name = doc.option_name(o).unwrap_or_default().to_string();
    let buffer = match &mut editor.ui.name_text {
        Some((at, rev, text)) if *at == o && *rev == revision => text,
        slot => &mut slot.insert((o, revision, name.clone())).2,
    };
    ui.horizontal(|ui| {
        ui.label(tr!("ed-utility-editor-name", "Name"));
        let response = ui.add(crate::controls::floor_singleline(ui, buffer).desired_width(160.0));
        if response.lost_focus() && *buffer != name {
            let mut op = option_op(o);
            if let UtilityOp::SetOption { name: n, .. } = &mut op {
                *n = Some(buffer.clone());
            }
            actions.push(edit_action("rename option", None, op));
        }
    });
    let numbers: Vec<(&str, f32, f64)> = match doc {
        UtilityDoc::Utility(def) => {
            let a = &def.actions[o];
            vec![
                ("weight", a.weight, 0.01),
                ("cooldown", a.cooldown, 0.05),
                ("momentum", a.momentum, 0.01),
            ]
        }
        UtilityDoc::DetUtility(file) => vec![("min_score", file.options[o].min_score, 0.01)],
    };
    ui.horizontal(|ui| {
        for (field, value, speed) in numbers {
            if let Some(v) = number(ui, field, value, speed) {
                let mut op = option_op(o);
                if let UtilityOp::SetOption {
                    weight,
                    cooldown,
                    momentum,
                    min_score,
                    ..
                } = &mut op
                {
                    match field {
                        "weight" => *weight = Some(v),
                        "cooldown" => *cooldown = Some(v),
                        "momentum" => *momentum = Some(v),
                        _ => *min_score = Some(v),
                    }
                }
                actions.push(edit_action(field, Some(format!("option:{o}:{field}")), op));
            }
        }
    });
    ui.horizontal(|ui| {
        ui.strong(tr!("ed-utility-editor-considerations-2", "Considerations"));
        if edit_button(ui, true, "Add consideration") {
            actions.push(edit_action(
                "add consideration",
                None,
                UtilityOp::AddConsideration {
                    option: o,
                    input: None,
                    index: None,
                },
            ));
        }
    });
    let live_inputs = live_inputs(editor.live.as_ref(), o);
    egui::ScrollArea::vertical()
        .id_salt("utility-considerations")
        .max_height(520.0)
        .show(ui, |ui| {
            for c in 0..doc.consideration_count(o) {
                ui.group(|ui| {
                    consideration_ui(ui, editor, doc, o, c, live_inputs.get(c).copied(), actions);
                    if let Some(issue) = issue.filter(|i| i.option == Some(o) && i.consideration == Some(c)) {
                        let accents = crate::theme::ui_tokens(ui.ctx()).accents;
                        ui.colored_label(accents.error_text, format!("{}: {}", issue.code, issue.message));
                    }
                });
            }
        });
}

/// The normalized input of each consideration of option `o` in the live reasoner's last decision,
/// when the running definition is the open document.
fn live_inputs(live: Option<&LiveView>, o: usize) -> Vec<f32> {
    live.filter(|l| l.matches_document)
        .and_then(|l| l.last_decision.as_ref())
        .and_then(|r| r.actions.get(o))
        .map(|a| a.considerations.iter().map(|c| c.normalized).collect())
        .unwrap_or_default()
}

fn consideration_ui(
    ui: &mut egui::Ui,
    editor: &mut UtilityEditor,
    doc: &UtilityDoc,
    o: usize,
    c: usize,
    live_x: Option<f32>,
    actions: &mut Vec<Action>,
) {
    let revision = editor.revision;
    let last = doc.consideration_count(o).saturating_sub(1);
    ui.horizontal_wrapped(|ui| {
        ui.label(format!("#{c}"));
        match doc {
            UtilityDoc::Utility(def) => {
                let key = def.actions[o].considerations[c].key.clone();
                let (rev, text) = editor
                    .ui
                    .key_text
                    .entry((o, c))
                    .or_insert_with(|| (revision, key.clone()));
                if *rev != revision {
                    *rev = revision;
                    text.clone_from(&key);
                }
                ui.label(tr!("ed-utility-editor-key", "key"));
                let response = ui.add(crate::controls::floor_singleline(ui, text).desired_width(110.0));
                if response.lost_focus() && *text != key {
                    let mut op = consideration_op(o, c);
                    if let UtilityOp::SetConsideration { input, .. } = &mut op {
                        *input = Some(text.clone());
                    }
                    actions.push(edit_action("consideration key", None, op));
                }
                let k = &def.actions[o].considerations[c];
                for (field, value) in [("min", k.min), ("max", k.max)] {
                    if let Some(v) = number(ui, field, value, 0.05) {
                        let mut op = consideration_op(o, c);
                        if let UtilityOp::SetConsideration { min, max, .. } = &mut op {
                            if field == "min" {
                                *min = Some(v);
                            } else {
                                *max = Some(v);
                            }
                        }
                        actions.push(edit_action(field, Some(format!("cons:{o}:{c}:{field}")), op));
                    }
                }
            }
            UtilityDoc::DetUtility(file) => {
                let k = &file.options[o].considerations[c];
                ui.label(tr!("ed-utility-editor-input", "input"));
                egui::ComboBox::from_id_salt(("utility-input", o, c))
                    .selected_text(k.input.as_str())
                    .show_ui(ui, |ui| {
                        for input in &file.inputs {
                            if ui
                                .selectable_label(input.name == k.input, input.name.as_str())
                                .clicked()
                                && input.name != k.input
                            {
                                let mut op = consideration_op(o, c);
                                if let UtilityOp::SetConsideration { input: i, .. } = &mut op {
                                    *i = Some(input.name.clone());
                                }
                                actions.push(edit_action("consideration input", None, op));
                            }
                        }
                    });
                if let Some(v) = number(ui, "weight", k.weight, 0.01) {
                    let mut op = consideration_op(o, c);
                    if let UtilityOp::SetConsideration { weight, .. } = &mut op {
                        *weight = Some(v);
                    }
                    actions.push(edit_action("weight", Some(format!("cons:{o}:{c}:weight")), op));
                }
                let mut multiplier = k.multiplier;
                if ui
                    .checkbox(&mut multiplier, tr!("ed-utility-editor-multiplier", "multiplier"))
                    .changed()
                {
                    let mut op = consideration_op(o, c);
                    if let UtilityOp::SetConsideration { multiplier: mm, .. } = &mut op {
                        *mm = Some(multiplier);
                    }
                    actions.push(edit_action("multiplier", None, op));
                }
            }
        }
        if edit_button(ui, c > 0, "Up") {
            actions.push(edit_action(
                "move consideration",
                None,
                UtilityOp::MoveConsideration {
                    option: o,
                    consideration: c,
                    to: c - 1,
                },
            ));
        }
        if edit_button(ui, c < last, "Down") {
            actions.push(edit_action(
                "move consideration",
                None,
                UtilityOp::MoveConsideration {
                    option: o,
                    consideration: c,
                    to: c + 1,
                },
            ));
        }
        if edit_button(ui, true, "Remove") {
            actions.push(edit_action(
                "remove consideration",
                None,
                UtilityOp::RemoveConsideration {
                    option: o,
                    consideration: c,
                },
            ));
        }
    });
    let Some(curve) = doc.curve(o, c) else {
        return;
    };
    let kinds: &[&str] = match doc.kind() {
        UtilityKind::Utility => &UTILITY_CURVE_KINDS,
        UtilityKind::DetUtility => &DET_CURVE_KINDS,
    };
    let current = curve.kind_name();
    ui.horizontal_wrapped(|ui| {
        ui.label(tr!("ed-utility-editor-curve", "curve"));
        egui::ComboBox::from_id_salt(("utility-curve", o, c))
            .selected_text(current.as_str())
            .show_ui(ui, |ui| {
                for kind in kinds {
                    if ui.selectable_label(*kind == current, *kind).clicked() && *kind != current {
                        let mut op = curve_op(o, c);
                        if let UtilityOp::SetCurve { kind: k, .. } = &mut op {
                            *k = Some((*kind).to_string());
                        }
                        actions.push(edit_action("curve kind", None, op));
                    }
                }
            });
        let params: Vec<(&str, f32)> = match curve {
            CurveRef::Utility(r) => vec![
                ("slope", r.slope),
                ("exponent", r.exponent),
                ("x_shift", r.x_shift),
                ("y_shift", r.y_shift),
            ],
            CurveRef::DetUtility(r) => vec![("m", r.m), ("k", r.k), ("b", r.b), ("c", r.c)],
        };
        for (field, value) in params {
            if let Some(v) = number(ui, field, value, 0.01) {
                actions.push(edit_action(
                    format!("curve {field}"),
                    Some(format!("curve:{o}:{c}:{field}")),
                    curve_number_op(o, c, field, v),
                ));
            }
        }
        if let CurveRef::Utility(r) = curve
            && r.kind == regia_ai::CurveKind::Piecewise
        {
            let points: Vec<[f32; 2]> = r.points.iter().map(|p| [p.x, p.y]).collect();
            ui.weak(tr!(
                "ed-utility-editor-points",
                "{ $len } points",
                len = points.len()
            ))
            .on_hover_text(tr!(
                "ed-utility-editor-agent-editor-utility-edit-set",
                "Agent: editor.utility_edit set_curve points"
            ));
            piecewise_points_ui(ui, editor, o, c, &points, actions);
        }
    });
    curve_plot(ui, curve, live_x);
}

/// The curve sampled over 0..1 by the runtime ([`curve_samples`]) and drawn with the painter, with
/// the live input marked when there is one.
/// Point rows for one `Piecewise` curve. Each button calls [`super::apply_piecewise_edit`]; a
/// refused edit sets the panel refusal and does not push a document change.
fn piecewise_points_ui(
    ui: &mut egui::Ui,
    editor: &mut UtilityEditor,
    o: usize,
    c: usize,
    points: &[[f32; 2]],
    actions: &mut Vec<Action>,
) {
    for (index, point) in points.iter().enumerate() {
        ui.horizontal(|ui| {
            ui.label(format!("#{index}"));
            let mut x = point[0];
            let mut y = point[1];
            let x_changed = ui
                .add(egui::DragValue::new(&mut x).speed(0.01).prefix("x "))
                .changed();
            let y_changed = ui
                .add(egui::DragValue::new(&mut y).speed(0.01).prefix("y "))
                .changed();
            if x_changed || y_changed {
                push_piecewise(
                    editor,
                    actions,
                    o,
                    c,
                    points,
                    super::PiecewiseEdit::Set { index, x, y },
                );
            }
            if edit_button(ui, index > 0, "Up") {
                push_piecewise(
                    editor,
                    actions,
                    o,
                    c,
                    points,
                    super::PiecewiseEdit::Move { index, to: index - 1 },
                );
            }
            let last = points.len().saturating_sub(1);
            if edit_button(ui, index < last, "Down") {
                push_piecewise(
                    editor,
                    actions,
                    o,
                    c,
                    points,
                    super::PiecewiseEdit::Move { index, to: index + 1 },
                );
            }
            if edit_button(ui, true, "Delete") {
                push_piecewise(
                    editor,
                    actions,
                    o,
                    c,
                    points,
                    super::PiecewiseEdit::Delete { index },
                );
            }
        });
    }
    if edit_button(ui, true, "Add point") {
        push_piecewise(editor, actions, o, c, points, super::PiecewiseEdit::Add);
    }
}

fn push_piecewise(
    editor: &mut UtilityEditor,
    actions: &mut Vec<Action>,
    o: usize,
    c: usize,
    points: &[[f32; 2]],
    edit: super::PiecewiseEdit,
) {
    match super::apply_piecewise_edit(points, edit) {
        Ok(next) => {
            let mut op = curve_op(o, c);
            if let UtilityOp::SetCurve { points: slot, .. } = &mut op {
                *slot = Some(next);
            }
            actions.push(edit_action(
                "piecewise points",
                Some(format!("curve:{o}:{c}:points")),
                op,
            ));
        }
        Err(err) => editor.ui.refusal = Some(err.message().to_string()),
    }
}

fn curve_plot(ui: &mut egui::Ui, curve: CurveRef<'_>, live_x: Option<f32>) {
    let tokens = crate::theme::ui_tokens(ui.ctx());
    let size = Vec2::new(ui.available_width().clamp(120.0, 320.0), 90.0);
    let (rect, response) = ui.allocate_exact_size(size, Sense::hover());
    let painter = ui.painter_at(rect);
    let inner = rect.shrink(4.0);
    let to_screen = |x: f32, y: f32| -> Pos2 {
        Pos2::new(
            inner.left() + x * inner.width(),
            inner.bottom() - y.clamp(0.0, 1.0) * inner.height(),
        )
    };
    painter.rect_stroke(rect, 2.0, Stroke::new(1.0, tokens.line), egui::StrokeKind::Inside);
    let mid = Stroke::new(1.0, tokens.shade);
    painter.line_segment([to_screen(0.5, 0.0), to_screen(0.5, 1.0)], mid);
    painter.line_segment([to_screen(0.0, 0.5), to_screen(1.0, 0.5)], mid);
    let points: Vec<Pos2> = curve_samples(curve, PLOT_SAMPLES)
        .into_iter()
        .map(|[x, y]| to_screen(x, y))
        .collect();
    painter.add(egui::Shape::line(points, Stroke::new(1.5, tokens.signal)));
    if let Some(x) = live_x.filter(|x| x.is_finite()) {
        let x = x.clamp(0.0, 1.0);
        let accents = tokens.accents;
        painter.circle_filled(to_screen(x, curve.evaluate(x)), 3.5, accents.active);
    }
    if let Some(pos) = response.hover_pos() {
        let x = ((pos.x - inner.left()) / inner.width().max(1.0)).clamp(0.0, 1.0);
        let y = curve.evaluate(x);
        painter.circle_stroke(to_screen(x, y), 3.0, Stroke::new(1.0, tokens.strong));
        response.on_hover_text(tr!(
            "ed-utility-editor-x",
            "x { $x } -> { $y }",
            x = format!("{:.3}", x),
            y = format!("{:.4}", y)
        ));
    }
}

fn preview_ui(ui: &mut egui::Ui, editor: &mut UtilityEditor, doc: &UtilityDoc) {
    egui::CollapsingHeader::new(tr!(
        "ed-utility-editor-preview-score-these-inputs",
        "Preview: score these inputs"
    ))
    .id_salt("utility-preview")
    .default_open(true)
    .show(ui, |ui| {
        let names = preview_inputs(doc);
        ui.horizontal_wrapped(|ui| {
            for name in &names {
                let value = editor.ui.preview_values.get(name).copied().unwrap_or(0.0);
                let mut v = value;
                ui.label(name.as_str());
                if ui.add(egui::DragValue::new(&mut v).speed(0.01)).changed() {
                    editor.ui.preview_values.insert(name.clone(), v);
                }
            }
        });
        // At most once per egui frame, and only when the document or an input changed.
        let frame = ui.ctx().cumulative_frame_nr();
        if editor.ui.preview_frame != Some(frame) {
            editor.ui.preview_frame = Some(frame);
            let values: Vec<(String, f32)> = names
                .iter()
                .map(|n| (n.clone(), editor.ui.preview_values.get(n).copied().unwrap_or(0.0)))
                .collect();
            let key = (
                editor.revision,
                values.iter().map(|(n, v)| (n.clone(), v.to_bits())).collect(),
            );
            if editor.ui.preview_key.as_ref() != Some(&key) {
                editor.ui.preview = preview(doc, &values);
                editor.ui.preview_key = Some(key);
                editor.ui.preview_runs += 1;
            }
        }
        match &editor.ui.preview {
            Some(p) => decision_grid(ui, "utility-preview-grid", p),
            None => {
                ui.weak(tr!(
                    "ed-utility-editor-the-document-is-invalid-the",
                    "The document is invalid: the runtime cannot score it."
                ));
            }
        }
    });
}

/// One decision as a grid: per option its score and each consideration's input and output, the
/// winner highlighted.
fn decision_grid(ui: &mut egui::Ui, id: &str, decision: &Preview) {
    let tokens = crate::theme::ui_tokens(ui.ctx());
    let accents = tokens.accents;
    ui.label(match &decision.winner {
        Some(w) => format!("winner: {w}"),
        None => "winner: none (nothing eligible)".to_string(),
    });
    egui::Grid::new(id).striped(true).show(ui, |ui| {
        ui.strong(tr!("ed-utility-editor-option", "option"));
        ui.strong(tr!("ed-utility-editor-score", "score"));
        ui.strong(tr!("ed-utility-editor-input-output", "input -> output"));
        ui.end_row();
        for option in &decision.options {
            let won = decision.winner.as_deref() == Some(option.name.as_str());
            let color: Color32 = if won {
                accents.ok
            } else if option.eligible {
                tokens.text
            } else {
                tokens.muted
            };
            ui.colored_label(color, option.name.as_str());
            ui.colored_label(color, format!("{:.4}", option.score));
            ui.label(
                option
                    .considerations
                    .iter()
                    .map(|(input, raw, out)| format!("{input} {raw:.3} -> {out:.3}"))
                    .collect::<Vec<_>>()
                    .join(",  "),
            );
            ui.end_row();
        }
    });
}

fn live_ui(ui: &mut egui::Ui, editor: &mut UtilityEditor, doc: &UtilityDoc, actions: &mut Vec<Action>) {
    egui::CollapsingHeader::new(tr!("ed-utility-editor-live-decision", "Live decision"))
        .id_salt("utility-live")
        .default_open(true)
        .show(ui, |ui| {
            if doc.kind() == UtilityKind::DetUtility {
                let names = preview_inputs(doc);
                ui.horizontal_wrapped(|ui| {
                    for name in &names {
                        let value = editor.ui.preview_values.get(name).copied().unwrap_or(0.0);
                        let mut v = value;
                        ui.label(name.as_str());
                        if ui.add(egui::DragValue::new(&mut v).speed(0.01)).changed() {
                            editor.ui.preview_values.insert(name.clone(), v);
                        }
                    }
                });
                match &editor.ui.preview {
                    Some(decision) => decision_grid(ui, "utility-catalogue-live", decision),
                    None => {
                        ui.weak(tr!(
                            "ed-utility-editor-the-document-is-invalid-the",
                            "The document is invalid: the runtime cannot score it."
                        ));
                    }
                }
                ui.weak(tr!(
                    "ed-utility-editor-a-detutility-ron-catalogue-runs",
                    "These rows are the catalogue explain of the typed inputs (input, raw value, curve output). The lockstep sim's explain call is separate."
                ));
                return;
            }
            let Some(live) = &editor.live else {
                ui.weak(tr!("ed-utility-editor-press-play-a-running-utility", "Press Play: a running utility reasoner shows its last decision here."));
                return;
            };
            ui.horizontal(|ui| {
                egui::ComboBox::from_id_salt("utility-live-agent")
                    .selected_text(tr!("ed-utility-editor-agent", "agent { $entity }", entity = live.entity))
                    .show_ui(ui, |ui| {
                        crate::virtual_list::rows(
                            ui,
                            "utility-live-agent-rows",
                            editor.agents.len(),
                            crate::virtual_list::DROP_DOWN_HEIGHT,
                            |ui, i| {
                                let agent = editor.agents[i];
                                if ui
                                    .selectable_label(agent == live.entity, tr!("ed-utility-editor-agent-2", "agent { $agent }", agent = agent))
                                    .clicked()
                                {
                                    actions.push(Action::Watch(agent));
                                }
                            },
                        );
                    });
                ui.label(tr!("ed-utility-editor-action-decisions-step", "{ $n }  action { $n2 }  decisions { $decisions }  step { $tick }", n = if live.path.is_empty() { "(built in code)" } else { live.path.as_str() }, n2 = if live.current_action.is_empty() { "-" } else { live.current_action.as_str() }, decisions = live.decisions, tick = live.tick));
                if !live.matches_document {
                    ui.weak(tr!("ed-utility-editor-runs-a-different-definition-than", "runs a different definition than the open document"));
                }
            });
            match &live.last_decision {
                Some(report) => decision_grid(ui, "utility-live-grid", &super::report_preview(report)),
                None => {
                    ui.weak(tr!("ed-utility-editor-no-decision-yet", "no decision yet"));
                }
            }
        });
}
