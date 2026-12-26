// SPDX-License-Identifier: MPL-2.0
//! The Vehicle Tuning panel's hover-hull section (ADR-8685): the hull's `params`, `limits` and flight
//! mode as forms (each number with its unit and validator range), the notes, the proving-ground
//! ride, the A/B run table against the target bands, the run plots and Apply to a running hull.
//! Every button has the `editor.vehicle_tuning_*` method with `asset: "hoverhull"`; the Run, Pin and
//! Apply buttons act once per editor frame (`HoverTuning::once` with `cumulative_frame_nr`), however
//! many times egui draws the frame. Colors come from the theme tokens only.

use std::collections::BTreeMap;
use std::path::Path;

use egui::{Color32, Ui};
use regia::framework::det_hover::HoverHullAsset;
use regia_detsim::hover::{FieldRange, HoverLimits, HoverParams};
use serde_json::{Value, json};

use super::{DragMarks, Edit, VehicleTuningUi, apply_edits, doc_bar, line_plot_with, ride_section};
use crate::vehicle_tuning::hover::{self, Band, HoverRun, HoverScript, split_notes, unit_of};
use crate::vehicle_tuning::{AssetKind, VehicleTuning};
use crate::vehicle_tuning_plots::{HoverChannel, hover_series};

/// A button action of the section, run after the draw.
enum Action {
    Run(Vec<HoverScript>),
    Pin,
    Apply,
}

/// Draws the hover-hull section.
pub(super) fn hover_section(
    ui: &mut Ui,
    panel: &mut VehicleTuning,
    local: &mut VehicleTuningUi,
    project: Option<&Path>,
    playing: bool,
    frame: u64,
) {
    let tokens = crate::theme::ui_tokens(ui.ctx());
    let Some(asset) = doc_bar(
        ui,
        &mut panel.others.hoverhull,
        &mut local.hover_path,
        project,
        tokens.error,
    ) else {
        return;
    };
    let refused = panel
        .others
        .hoverhull
        .error
        .as_ref()
        .and_then(|e| e.field.clone());
    let mut edits: Vec<Edit> = Vec::new();
    let mut drag_stopped = false;
    ui.push_id("vt-hover", |ui| {
        let mut form = Form {
            edits: &mut edits,
            drag_stopped: &mut drag_stopped,
            refused: refused.as_deref(),
            error: tokens.error,
        };
        hull_forms(ui, &mut form, &asset);
    });
    apply_edits(
        &mut panel.others.hoverhull,
        edits,
        DragMarks::of(ui, drag_stopped),
    );
    ui.separator();
    ride_section(ui, panel, local, AssetKind::HoverHull);
    ui.separator();
    let action = runs_section(ui, panel, &tokens);
    let action = action.or_else(|| apply_row(ui, panel, playing, &tokens));
    if let Some(action) = action
        && panel.others.hover.once(frame)
    {
        let Some(hull) = panel.others.hoverhull.asset.clone() else {
            return;
        };
        match action {
            Action::Run(scripts) => {
                panel.others.hover.run(&hull, &scripts, None);
            }
            Action::Pin => panel.others.hover.pinned = Some(hull),
            Action::Apply => {
                panel.others.hover.pending_apply = Some(panel.others.hover.target);
            }
        }
    }
}

/// What the form widgets write to.
struct Form<'a> {
    edits: &'a mut Vec<Edit>,
    drag_stopped: &'a mut bool,
    refused: Option<&'a str>,
    error: Color32,
}

/// One number row of a grid: name, value (a drag is one undo step, clamped to the range), unit and
/// range.
fn number_row<T>(ui: &mut Ui, form: &mut Form<'_>, group: &str, field: &FieldRange<T>, value: f32) {
    let path = format!("{group}.{}", field.name);
    ui.label(field.name);
    let mut v = value;
    let speed = (value.abs() * 0.005).max(0.001);
    let response = ui.add(
        egui::DragValue::new(&mut v)
            .range(field.min..=field.max)
            .speed(speed),
    );
    if response.drag_stopped() {
        *form.drag_stopped = true;
    }
    if response.changed() && v != value {
        form.edits.push((path.clone(), json!(v), response.dragged()));
    }
    ui.weak(unit_of(field.name));
    if form.refused == Some(path.as_str()) {
        ui.colored_label(
            form.error,
            tr!("ed-vehicle-tuning-hover-panel-refused", "refused"),
        );
    } else {
        ui.weak(format!("{}–{}", field.min, field.max));
    }
    ui.end_row();
}

/// The name, the params and limits grids, the flight mode and the notes.
fn hull_forms(ui: &mut Ui, form: &mut Form<'_>, asset: &HoverHullAsset) {
    let mut name = asset.name.clone();
    ui.horizontal(|ui| {
        ui.label(tr!("ed-vehicle-tuning-hover-panel-name", "name"));
        if ui
            .add(crate::controls::floor_text_line(ui, &mut name))
            .lost_focus()
            && name != asset.name
        {
            form.edits.push(("name".to_string(), json!(name), false));
        }
    });
    egui::CollapsingHeader::new(tr!("ed-vehicle-tuning-hover-panel-hull-params", "Hull (params)"))
        .id_salt("vt-hover-params")
        .default_open(true)
        .show(ui, |ui| {
            egui::Grid::new("vt-hover-params-grid")
                .num_columns(4)
                .striped(true)
                .show(ui, |ui| {
                    for field in HoverParams::FIELD_RANGES {
                        number_row(ui, form, "params", field, (field.get)(&asset.params));
                    }
                });
        });
    egui::CollapsingHeader::new(tr!("ed-vehicle-tuning-hover-panel-model-limits", "Model limits"))
        .id_salt("vt-hover-limits")
        .show(ui, |ui| {
            let mut own = asset.limits.is_some();
            if ui
                .checkbox(
                    &mut own,
                    tr!(
                        "ed-vehicle-tuning-hover-panel-the-file-sets-its-limits",
                        "the file sets its limits (else the host's)"
                    ),
                )
                .changed()
            {
                let value = if own { json!({}) } else { Value::Null };
                form.edits.push(("limits".to_string(), value, false));
            }
            match &asset.limits {
                Some(limits) => {
                    egui::Grid::new("vt-hover-limits-grid")
                        .num_columns(4)
                        .striped(true)
                        .show(ui, |ui| {
                            for field in HoverLimits::FIELD_RANGES {
                                number_row(ui, form, "limits", field, (field.get)(limits));
                            }
                        });
                }
                None => {
                    ui.weak(tr!(
                        "ed-vehicle-tuning-hover-panel-the-host-steps-its-own",
                        "the host steps its own limits (runs use the default model limits)"
                    ));
                }
            }
        });
    ui.horizontal(|ui| {
        ui.label(tr!("ed-vehicle-tuning-hover-panel-flight", "flight"));
        let current = asset.flight.clone();
        let shown = current.as_deref().unwrap_or("host's mode");
        egui::ComboBox::from_id_salt("vt-hover-flight")
            .selected_text(shown)
            .show_ui(ui, |ui| {
                for (label, value) in [
                    ("host's mode", Value::Null),
                    ("air_time", json!("air_time")),
                    ("clamped", json!("clamped")),
                ] {
                    let selected = current.as_deref() == value.as_str();
                    if ui.selectable_label(selected, label).clicked() && !selected {
                        form.edits.push(("flight".to_string(), value, false));
                    }
                }
            });
    });
    let (text, _) = split_notes(asset.notes.as_deref());
    let mut notes = text.clone();
    ui.label(tr!("ed-vehicle-tuning-hover-panel-notes", "notes"));
    if ui
        .add(egui::TextEdit::multiline(&mut notes).desired_rows(2))
        .lost_focus()
        && notes != text
    {
        form.edits.push(("notes".to_string(), json!(notes), false));
    }
    let unread = hover::unread_band_lines(asset.notes.as_deref());
    if !unread.is_empty() {
        ui.weak(tr!(
            "ed-vehicle-tuning-hover-panel-line-s-after-are-not",
            "{ $len ->\n    [one] { $len } line\n   *[other] { $len } lines\n} after { $n } are not bands; the file keeps them as written",
            len = unread.len(),
            n = hover::BANDS_HEADER
        ))
        .on_hover_text(unread.join("\n"));
    }
}

/// The run buttons, the A/B table of the chosen run (with its bands) and its plots.
fn runs_section(
    ui: &mut Ui,
    panel: &mut VehicleTuning,
    tokens: &crate::theme::ThemeTokens,
) -> Option<Action> {
    let mut action = None;
    ui.strong(tr!(
        "ed-vehicle-tuning-hover-panel-runs-a-pinned-against-b",
        "Runs: A (pinned) against B (edited)"
    ));
    ui.horizontal_wrapped(|ui| {
        if ui
            .button(tr!("ed-vehicle-tuning-hover-panel-run-all", "Run all"))
            .clicked()
        {
            action = Some(Action::Run(HoverScript::ALL.to_vec()));
        }
        for script in HoverScript::ALL {
            if ui.button(script.name()).clicked() {
                action = Some(Action::Run(vec![script]));
            }
        }
        if ui
            .button(tr!(
                "ed-vehicle-tuning-hover-panel-pin-edited-as-a",
                "Pin edited as A"
            ))
            .on_hover_text(tr!(
                "ed-vehicle-tuning-hover-panel-the-next-runs-measure-the",
                "the next runs measure the hull as it is now in the A column"
            ))
            .clicked()
        {
            action = Some(Action::Pin);
        }
    });
    let hover = &panel.others.hover;
    if let (Some(a), Some(b)) = (&hover.pinned, &panel.others.hoverhull.asset) {
        ui.weak(tr!(
            "ed-vehicle-tuning-hover-panel-a-b",
            "A: { $name } { $n } · B: { $n2 }",
            name = a.name,
            n = hover::hull_digest(a),
            n2 = hover::hull_digest(b)
        ));
    }
    if hover.runs.is_empty() {
        ui.weak(tr!(
            "ed-vehicle-tuning-hover-panel-no-runs-yet-a-run",
            "no runs yet: a run measures A and B on the probe and feel scripts"
        ));
        return action;
    }
    let pick_id = ui.id().with("vt-hover-run-pick");
    let latest = hover.runs.len() - 1;
    let mut pick: usize = ui.data(|d| d.get_temp(pick_id)).unwrap_or(latest).min(latest);
    egui::ComboBox::from_id_salt("vt-hover-run")
        .selected_text(format!(
            "{} ({})",
            hover.runs[pick].label, hover.runs[pick].script
        ))
        .show_ui(ui, |ui| {
            for (i, run) in hover.runs.iter().enumerate().rev() {
                ui.selectable_value(&mut pick, i, format!("{} ({})", run.label, run.script));
            }
        });
    ui.data_mut(|d| d.insert_temp(pick_id, pick));
    // Borrowed, not cloned, each frame: the run (its traces) and the document are disjoint fields.
    let others = &mut panel.others;
    let run = &others.hover.runs[pick];
    let notes = others.hoverhull.asset.as_ref().and_then(|a| a.notes.as_deref());
    let (_, bands) = split_notes(notes);
    let mut edits: Vec<Edit> = Vec::new();
    let mut drag_stopped = false;
    band_table(ui, run, &bands, tokens, &mut edits, &mut drag_stopped);
    apply_edits(&mut others.hoverhull, edits, DragMarks::of(ui, drag_stopped));
    run_plots(ui, run, tokens);
    action
}

fn number(v: Option<f32>) -> String {
    v.map_or_else(|| "—".to_string(), |v| format!("{v:.3}"))
}

/// The A/B table of `run`: each number of A and B, the difference, the band and whether each column
/// is inside it; the band ends edit in place.
fn band_table(
    ui: &mut Ui,
    run: &HoverRun,
    bands: &BTreeMap<String, Band>,
    tokens: &crate::theme::ThemeTokens,
    edits: &mut Vec<Edit>,
    drag_stopped: &mut bool,
) {
    let mark = |ui: &mut Ui, inside: Option<bool>| match inside {
        Some(true) => {
            ui.colored_label(tokens.accents.ok, tr!("ed-vehicle-tuning-hover-panel-in", "in"));
        }
        Some(false) => {
            ui.colored_label(
                tokens.accents.alert,
                tr!("ed-vehicle-tuning-hover-panel-out", "out"),
            );
        }
        None => {
            ui.weak("—");
        }
    };
    egui::Grid::new(("vt-hover-ab", run.label.as_str()))
        .striped(true)
        .show(ui, |ui| {
            for head in ["number", "A", "B", "B − A", "band", "A", "B", ""] {
                ui.strong(head);
            }
            ui.end_row();
            for (metric, a) in &run.a.numbers {
                let key = format!("{}.{metric}", run.script);
                let b = run.b.numbers.get(metric).copied().flatten();
                let band = bands.get(&key).copied();
                ui.label(key.as_str());
                ui.label(number(*a));
                ui.label(number(b));
                ui.label(number(a.zip(b).map(|(a, b)| b - a)));
                ui.horizontal(|ui| match band {
                    Some(band) => {
                        let mut ends = [band.min, band.max];
                        for (i, end) in ends.iter_mut().enumerate() {
                            match end {
                                Some(v) => {
                                    let before = *v;
                                    let speed = (before.abs() * 0.005).max(0.001);
                                    let response = ui.add(egui::DragValue::new(v).speed(speed));
                                    if response.drag_stopped() {
                                        *drag_stopped = true;
                                    }
                                    if response.changed() && *v != before {
                                        edits.push((
                                            format!("bands.{key}"),
                                            json!(fix(ends_with(band, i, Some(*v)))),
                                            response.dragged(),
                                        ));
                                    }
                                }
                                None => {
                                    // A band always has one end set: close this one there.
                                    let other = if i == 0 { band.max } else { band.min };
                                    if let Some(at) = other
                                        && ui
                                            .add(crate::controls::floor_button(
                                                ui,
                                                tr!("ed-vehicle-tuning-hover-panel-open", "open"),
                                            ))
                                            .on_hover_text(tr!(
                                                "ed-vehicle-tuning-hover-panel-close-this-end-at-the",
                                                "close this end at the other end's value, then drag it"
                                            ))
                                            .clicked()
                                    {
                                        edits.push((
                                            format!("bands.{key}"),
                                            json!(fix(ends_with(band, i, Some(at)))),
                                            false,
                                        ));
                                    }
                                }
                            }
                            if i == 0 {
                                ui.weak("..");
                            }
                        }
                    }
                    None => {
                        ui.weak(tr!("ed-vehicle-tuning-hover-panel-none", "none"));
                    }
                });
                mark(ui, band.and_then(|band| band.holds(*a)));
                mark(ui, band.and_then(|band| band.holds(b)));
                ui.horizontal(|ui| {
                    if band.is_none()
                        && let Some(b) = b
                        && ui
                            .add(crate::controls::floor_button(ui, "±10 %"))
                            .on_hover_text(tr!(
                                "ed-vehicle-tuning-hover-panel-set-a-band-of-b",
                                "set a band of B ± 10 %"
                            ))
                            .clicked()
                    {
                        let d = (b.abs() * 0.1).max(1e-3);
                        edits.push((format!("bands.{key}"), json!([b - d, b + d]), false));
                    }
                    if band.is_some()
                        && ui
                            .add(crate::controls::floor_button(ui, "×"))
                            .on_hover_text(tr!(
                                "ed-vehicle-tuning-hover-panel-clear-the-band",
                                "clear the band"
                            ))
                            .clicked()
                    {
                        edits.push((format!("bands.{key}"), Value::Null, false));
                    }
                });
                ui.end_row();
            }
        });
}

/// `band` with end `i` (0 min, 1 max) set to `value`.
fn ends_with(band: Band, i: usize, value: Option<f32>) -> Band {
    if i == 0 {
        Band { min: value, ..band }
    } else {
        Band { max: value, ..band }
    }
}

/// A band's ends as `[min, max]`, swapped back into order when a drag crossed them.
fn fix(band: Band) -> [Option<f32>; 2] {
    match (band.min, band.max) {
        (Some(lo), Some(hi)) if lo > hi => [Some(hi), Some(lo)],
        (lo, hi) => [lo, hi],
    }
}

/// The run's channels over time, A and B in one plot each.
fn run_plots(ui: &mut Ui, run: &HoverRun, tokens: &crate::theme::ThemeTokens) {
    if run.b.trace.is_empty() {
        ui.weak(tr!(
            "ed-vehicle-tuning-hover-panel-the-feel-rig-keeps-no",
            "the feel rig keeps no trace: plots show the probe drives"
        ));
        return;
    }
    egui::CollapsingHeader::new(tr!(
        "ed-vehicle-tuning-hover-panel-plots",
        "Plots: { $label } ({ $script })",
        label = run.label,
        script = run.script
    ))
    .id_salt("vt-hover-plots")
    .default_open(true)
    .show(ui, |ui| {
        let palette = [tokens.muted, tokens.signal];
        for channel in HoverChannel::ALL {
            let series = [
                ("A".to_string(), hover_series(&run.a.trace, channel)),
                ("B".to_string(), hover_series(&run.b.trace, channel)),
            ];
            line_plot_with(ui, channel.title(), &series, "s", &palette, tokens.line);
        }
    });
}

/// The live Apply row and the last Apply's answer.
fn apply_row(
    ui: &mut Ui,
    panel: &VehicleTuning,
    playing: bool,
    tokens: &crate::theme::ThemeTokens,
) -> Option<Action> {
    let hover = &panel.others.hover;
    let mut action = None;
    ui.horizontal(|ui| {
        if ui
            .add_enabled(
                playing,
                egui::Button::new(tr!(
                    "ed-vehicle-tuning-hover-panel-apply-to-play-hull",
                    "Apply to play hull"
                )),
            )
            .on_hover_text(tr!(
                "ed-vehicle-tuning-hover-panel-write-the-edited-hull-into",
                "write the edited hull into the running DetHoverHull at the next frame (no respawn)"
            ))
            .clicked()
        {
            action = Some(Action::Apply);
        }
        if !playing {
            ui.weak(tr!(
                "ed-vehicle-tuning-hover-panel-start-play-to-apply",
                "start play to apply"
            ));
        } else if hover.pending_apply.is_some() {
            ui.weak(tr!(
                "ed-vehicle-tuning-hover-panel-queued-for-the-next-frame",
                "queued for the next frame"
            ));
        }
    });
    match &hover.last_apply {
        Some(Ok(answer)) => {
            ui.colored_label(
                tokens.accents.ok,
                tr!(
                    "ed-vehicle-tuning-hover-panel-applied-to-hover-hull-state",
                    "applied to hover hull { $unwrap_or_default } (state kept)",
                    unwrap_or_default = answer["entity"].as_u64().unwrap_or_default()
                ),
            );
        }
        Some(Err(e)) => {
            ui.colored_label(tokens.error, crate::data_panels::sentence(&e.message))
                .on_hover_text(tr!(
                    "ed-vehicle-tuning-hover-panel-agent-error-code",
                    "Agent error code: { $code }",
                    code = e.code
                ));
        }
        None => {}
    }
    action
}
