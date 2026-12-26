// SPDX-License-Identifier: MPL-2.0
//! The DSP Graph panel (`Panel::DspGraph`, spec 130 § 5, ADR-10788): the open document as
//! lists (modulators with their fields, modulations with amount, enable and remove), the add
//! rows, the view and tick rate, the run strip (graph hash, issue badges) and the Open, New,
//! Compile and Save buttons. Every control is an ordinary egui widget, so Tab reaches it and
//! Enter or Space operates it; the panel records each control's id per frame so a test can walk
//! them from the keyboard.
//!
//! Every change goes through [`super::doc::edit_graph`], the function `editor.dsp_edit` calls, so
//! the panel and the agent make the same undo entries.

use regia_audio::dsp_graph::{
    BusMeterDef, ConstantDef, DSP_GRAPH_PATH, DspGraphView, DspTarget, GameParamDef, LfoDef, LfoShape,
    MAX_TICK_HZ, MIN_TICK_HZ, MeterFigure, ModulationDef, ModulatorDef, ModulatorSource, PatchParamSourceDef,
    RandomDef,
};
use regia_ecs::prelude::*;

use super::doc::{
    DspGraphPanel, DspOp, SaveError, compile_graph, edit_graph, new_graph, open_graph, recompile, save_graph,
};
use crate::data_panels::PanelError;

/// Modulator kinds the add row offers, in palette order.
pub const MODULATOR_KINDS: [&str; 6] = [
    "constant",
    "lfo",
    "random",
    "bus_meter",
    "patch_param",
    "game_param",
];

/// Target kinds the add row offers (the four live targets).
pub const TARGET_KINDS: [&str; 4] = ["bus_volume", "bus_filter_cutoff", "send_level", "patch_parameter"];

/// The panel's widget scratch (text boxes and pickers of the add rows).
#[derive(Debug, Default)]
pub struct PanelScratch {
    /// The path box.
    pub(crate) path: String,
    pub(crate) mod_kind: usize,
    pub(crate) mod_name: String,
    /// `bus_meter` bus, `patch_param` patch, or `game_param` name of a new modulator.
    pub(crate) mod_text_a: String,
    /// `patch_param` parameter of a new modulator.
    pub(crate) mod_text_b: String,
    pub(crate) target_kind: usize,
    /// Bus or patch of a new modulation's target.
    pub(crate) target_a: String,
    /// Send or parameter of a new modulation's target.
    pub(crate) target_b: String,
    pub(crate) from: usize,
    pub(crate) amount: f32,
    pub(crate) note: String,
    /// The controls drawn last frame, by a stable name, with their egui ids (keyboard tests).
    pub(crate) controls: Vec<(String, egui::Id)>,
    /// The frame `controls` belongs to (egui may run the closure twice in a frame).
    pub(crate) controls_frame: u64,
}

/// What a widget asked for; applied after the draw, outside the panel borrow.
enum Action {
    Open,
    New,
    Compile,
    Save,
    Edit(DspOp),
}

fn reg(scratch: &mut PanelScratch, name: impl Into<String>, response: &egui::Response) {
    remember(scratch, name, response.id);
}

/// Records a control id under `name`, replacing the previous id when the frame draws twice.
pub(crate) fn remember(scratch: &mut PanelScratch, name: impl Into<String>, id: egui::Id) {
    let name = name.into();
    if let Some(slot) = scratch.controls.iter_mut().find(|(n, _)| *n == name) {
        slot.1 = id;
    } else {
        scratch.controls.push((name, id));
    }
}

fn default_source(kind: &str, a: &str, b: &str) -> ModulatorSource {
    match kind {
        "lfo" => ModulatorSource::Lfo(LfoDef {
            shape: LfoShape::Sine,
            rate_hz: 1.0,
            phase: 0.0,
        }),
        "random" => ModulatorSource::Random(RandomDef {
            rate_hz: 1.0,
            seed: 0,
        }),
        "bus_meter" => ModulatorSource::BusMeter(BusMeterDef {
            bus: a.to_owned(),
            figure: MeterFigure::PeakDb,
            attack_secs: regia_audio::dsp_graph::DEFAULT_ATTACK_SECS,
            release_secs: regia_audio::dsp_graph::DEFAULT_RELEASE_SECS,
        }),
        "patch_param" => ModulatorSource::PatchParam(PatchParamSourceDef {
            patch: a.to_owned(),
            parameter: b.to_owned(),
        }),
        "game_param" => ModulatorSource::GameParam(GameParamDef { name: a.to_owned() }),
        _ => ModulatorSource::Constant(ConstantDef { value: 0.0 }),
    }
}

fn target_from(kind: &str, a: &str, b: &str) -> DspTarget {
    match kind {
        "bus_filter_cutoff" => DspTarget::BusFilterCutoff { bus: a.to_owned() },
        "send_level" => DspTarget::SendLevel {
            bus: a.to_owned(),
            send: b.to_owned(),
        },
        "patch_parameter" => DspTarget::PatchParameter {
            patch: a.to_owned(),
            parameter: b.to_owned(),
        },
        _ => DspTarget::BusVolume { bus: a.to_owned() },
    }
}

/// The numeric fields of a modulator the row edits in place; returns a new source when one moved.
fn modulator_fields(
    ui: &mut egui::Ui,
    scratch: &mut PanelScratch,
    index: usize,
    m: &ModulatorDef,
) -> Option<ModulatorSource> {
    let mut out = None;
    match m.source() {
        Some(ModulatorSource::Constant(mut c)) => {
            let r = ui.add(egui::DragValue::new(&mut c.value).speed(0.01));
            reg(scratch, format!("mod{index}.value"), &r);
            if r.changed() {
                out = Some(ModulatorSource::Constant(c));
            }
        }
        Some(ModulatorSource::Lfo(mut l)) => {
            let before = l.clone();
            let mut shape = l.shape;
            let r = egui::ComboBox::from_id_salt(("dsp_lfo_shape", index))
                .selected_text(super::agent::shape_name(shape))
                .show_ui(ui, |ui| {
                    for s in [
                        LfoShape::Sine,
                        LfoShape::Triangle,
                        LfoShape::Saw,
                        LfoShape::Square,
                    ] {
                        ui.selectable_value(&mut shape, s, super::agent::shape_name(s));
                    }
                })
                .response;
            reg(scratch, format!("mod{index}.shape"), &r);
            l.shape = shape;
            let r = ui.add(
                egui::DragValue::new(&mut l.rate_hz)
                    .speed(0.01)
                    .range(0.001..=regia_audio::dsp_graph::MAX_RATE_HZ)
                    .suffix(" Hz"),
            );
            reg(scratch, format!("mod{index}.rate"), &r);
            let r = ui.add(egui::DragValue::new(&mut l.phase).speed(0.01).range(0.0..=1.0));
            reg(scratch, format!("mod{index}.phase"), &r);
            if l != before {
                out = Some(ModulatorSource::Lfo(l));
            }
        }
        Some(ModulatorSource::Random(mut r0)) => {
            let before = r0.clone();
            let r = ui.add(
                egui::DragValue::new(&mut r0.rate_hz)
                    .speed(0.01)
                    .range(0.001..=regia_audio::dsp_graph::MAX_RATE_HZ)
                    .suffix(" Hz"),
            );
            reg(scratch, format!("mod{index}.rate"), &r);
            let r = ui.add(egui::DragValue::new(&mut r0.seed).prefix("seed "));
            reg(scratch, format!("mod{index}.seed"), &r);
            if r0 != before {
                out = Some(ModulatorSource::Random(r0));
            }
        }
        Some(ModulatorSource::BusMeter(b)) => {
            ui.label(format!("{} {}", b.bus, super::agent::figure_name(b.figure)));
        }
        Some(ModulatorSource::PatchParam(p)) => {
            ui.label(format!("{}.{}", p.patch, p.parameter));
        }
        Some(ModulatorSource::GameParam(g)) => {
            ui.label(tr!("ed-dsp-panel-game-param", "game { $name }", name = g.name));
        }
        None => {
            ui.colored_label(
                ui.visuals().error_fg_color,
                tr!("ed-dsp-panel-no-single-kind", "no single kind"),
            );
        }
    }
    out
}

/// Draws the panel. One `editor.dsp_panel` span per draw.
pub fn dsp_graph_panel(ui: &mut egui::Ui, world: &mut World) {
    let _span = tracing::debug_span!("editor.dsp_panel").entered();
    let mut panel = world.remove_resource::<DspGraphPanel>().unwrap_or_default();
    let frame = ui.ctx().cumulative_frame_nr();
    if panel.ui.controls_frame != frame {
        panel.ui.controls.clear();
        panel.ui.controls_frame = frame;
    }
    if panel.ui.path.is_empty() {
        panel.ui.path = DSP_GRAPH_PATH.to_owned();
    }
    let mut actions: Vec<Action> = Vec::new();
    let DspGraphPanel {
        doc,
        last_compile,
        last_error,
        ui: scratch,
        ..
    } = &mut panel;

    ui.horizontal(|ui| {
        ui.label(tr!("ed-dsp-panel-file", "File"));
        let r = ui.add(crate::controls::floor_singleline(ui, &mut scratch.path).desired_width(220.0));
        reg(scratch, "path", &r);
        let r = ui.button(tr!("ed-dsp-panel-open", "Open"));
        reg(scratch, "open", &r);
        if r.clicked() {
            actions.push(Action::Open);
        }
        let r = ui.button(tr!("ed-dsp-panel-new", "New"));
        reg(scratch, "new", &r);
        if r.clicked() {
            actions.push(Action::New);
        }
        let enabled = doc.is_some();
        let r = ui.add_enabled(enabled, egui::Button::new(tr!("ed-dsp-panel-compile", "Compile")));
        reg(scratch, "compile", &r);
        if r.clicked() {
            actions.push(Action::Compile);
        }
        let r = ui.add_enabled(
            enabled,
            egui::Button::new(tr!("ed-dsp-panel-write-targets", "Write targets")),
        );
        reg(scratch, "save", &r);
        if r.clicked() {
            actions.push(Action::Save);
        }
    });
    if let Some(e) = last_error.as_ref() {
        e.draw(ui);
    }
    let Some(doc) = doc.as_ref() else {
        ui.label(tr!(
            "ed-dsp-panel-no-graph-open",
            "No DSP graph is open. Open config/audio_graph.ron or start a new one."
        ));
        world.insert_resource(panel);
        apply(world, actions);
        super::view::draw(ui, world);
        return;
    };
    let def = &doc.def;
    // Run strip: hash, dirty, issues.
    ui.horizontal(|ui| {
        ui.label(format!("{}{}", doc.path, if doc.dirty() { " *" } else { "" }));
        if let Some(view) = last_compile.as_ref() {
            ui.label(tr!(
                "ed-dsp-panel-hash",
                "hash { $hash }",
                hash = view.report.graph_hash
            ));
            if view.report.ok() {
                ui.label(tr!("ed-dsp-panel-no-issues", "no issues"));
            } else {
                ui.colored_label(
                    ui.visuals().error_fg_color,
                    tr!(
                        "ed-dsp-panel-issue-count",
                        "{ $count ->\n    [one] { $count } issue\n   *[other] { $count } issues\n}",
                        count = view.report.issues.len()
                    ),
                );
            }
        }
    });
    if let Some(view) = last_compile.as_ref() {
        for issue in &view.report.issues {
            ui.colored_label(
                ui.visuals().error_fg_color,
                format!("{}: {}", issue.code, issue.message),
            )
            .on_hover_text(issue.code);
        }
    }
    ui.horizontal(|ui| {
        ui.label(tr!("ed-dsp-panel-view", "View"));
        for view in [DspGraphView::Chain, DspGraphView::Free] {
            let r = ui.selectable_label(def.layout.view == view, view.as_str());
            reg(scratch, format!("view.{}", view.as_str()), &r);
            if r.clicked() && def.layout.view != view {
                actions.push(Action::Edit(DspOp::SetView(view)));
            }
        }
        ui.label(tr!("ed-dsp-panel-tick-rate", "Tick rate"));
        let mut hz = def.tick_hz;
        let r = ui.add(
            egui::DragValue::new(&mut hz)
                .range(MIN_TICK_HZ..=MAX_TICK_HZ)
                .suffix(" Hz"),
        );
        reg(scratch, "tick_hz", &r);
        if hz != def.tick_hz {
            actions.push(Action::Edit(DspOp::SetTickHz(hz)));
        }
    });

    ui.separator();
    ui.strong(tr!(
        "ed-dsp-panel-modulators",
        "Modulators ({ $count })",
        count = def.modulators.len()
    ));
    for (i, m) in def.modulators.iter().enumerate() {
        ui.horizontal(|ui| {
            ui.label(&m.name);
            ui.label(super::agent::fields_json(m).0);
            if let Some(source) = modulator_fields(ui, scratch, i, m) {
                actions.push(Action::Edit(DspOp::SetModulator(m.name.clone(), source)));
            }
            let r = ui.button(tr!("ed-dsp-panel-remove", "Remove")).on_hover_text(tr!(
                "ed-dsp-panel-remove-modulator-hover",
                "Remove the modulator and its modulations"
            ));
            reg(scratch, format!("mod{i}.remove"), &r);
            if r.clicked() {
                actions.push(Action::Edit(DspOp::RemoveModulator(m.name.clone())));
            }
        });
    }
    ui.horizontal(|ui| {
        let r = egui::ComboBox::from_id_salt("dsp_new_mod_kind")
            .selected_text(MODULATOR_KINDS[scratch.mod_kind.min(MODULATOR_KINDS.len() - 1)])
            .show_ui(ui, |ui| {
                for (k, name) in MODULATOR_KINDS.iter().enumerate() {
                    ui.selectable_value(&mut scratch.mod_kind, k, *name);
                }
            })
            .response;
        reg(scratch, "add_mod.kind", &r);
        let r = ui.add(
            crate::controls::floor_singleline(ui, &mut scratch.mod_name)
                .hint_text(tr!("ed-dsp-panel-hint-name", "name"))
                .desired_width(90.0),
        );
        reg(scratch, "add_mod.name", &r);
        let kind = MODULATOR_KINDS[scratch.mod_kind.min(MODULATOR_KINDS.len() - 1)];
        if matches!(kind, "bus_meter" | "patch_param" | "game_param") {
            let hint = match kind {
                "bus_meter" => "bus",
                "patch_param" => "patch",
                _ => "game parameter",
            };
            let r = ui.add(
                crate::controls::floor_singleline(ui, &mut scratch.mod_text_a)
                    .hint_text(hint)
                    .desired_width(90.0),
            );
            reg(scratch, "add_mod.a", &r);
        }
        if kind == "patch_param" {
            let r = ui.add(
                crate::controls::floor_singleline(ui, &mut scratch.mod_text_b)
                    .hint_text(tr!("ed-dsp-panel-hint-parameter", "parameter"))
                    .desired_width(90.0),
            );
            reg(scratch, "add_mod.b", &r);
        }
        let r = ui.button(tr!("ed-dsp-panel-add-modulator", "Add modulator"));
        reg(scratch, "add_mod", &r);
        if r.clicked() {
            let source = default_source(kind, &scratch.mod_text_a, &scratch.mod_text_b);
            actions.push(Action::Edit(DspOp::AddModulator(ModulatorDef::new(
                scratch.mod_name.trim(),
                source,
            ))));
        }
    });

    ui.separator();
    ui.strong(tr!(
        "ed-dsp-panel-modulations",
        "Modulations ({ $count })",
        count = def.modulations.len()
    ));
    for (i, m) in def.modulations.iter().enumerate() {
        ui.horizontal(|ui| {
            let mut on = m.enabled;
            let r = ui.checkbox(&mut on, "");
            reg(scratch, format!("modulation{i}.enabled"), &r);
            if on != m.enabled {
                actions.push(Action::Edit(DspOp::SetEnabled(i, on)));
            }
            ui.label(format!("{} → {}", m.from, m.target.label()));
            let mut amount = m.amount;
            let r = ui.add(egui::DragValue::new(&mut amount).speed(0.05).prefix("× "));
            reg(scratch, format!("modulation{i}.amount"), &r);
            if amount.to_bits() != m.amount.to_bits() && amount.is_finite() {
                actions.push(Action::Edit(DspOp::SetAmount(i, amount)));
            }
            if m.curve.is_some() {
                let r = ui.button(tr!("ed-dsp-panel-clear-curve", "Clear curve"));
                reg(scratch, format!("modulation{i}.clear_curve"), &r);
                if r.clicked() {
                    actions.push(Action::Edit(DspOp::SetCurve(i, None)));
                }
            }
            let r = ui.button(tr!("ed-dsp-panel-remove", "Remove"));
            reg(scratch, format!("modulation{i}.remove"), &r);
            if r.clicked() {
                actions.push(Action::Edit(DspOp::RemoveModulation(i)));
            }
        });
    }
    ui.horizontal(|ui| {
        let tk = scratch.target_kind.min(TARGET_KINDS.len() - 1);
        let r = egui::ComboBox::from_id_salt("dsp_new_target_kind")
            .selected_text(TARGET_KINDS[tk])
            .show_ui(ui, |ui| {
                for (k, name) in TARGET_KINDS.iter().enumerate() {
                    ui.selectable_value(&mut scratch.target_kind, k, *name);
                }
            })
            .response;
        reg(scratch, "add_modulation.kind", &r);
        let kind = TARGET_KINDS[scratch.target_kind.min(TARGET_KINDS.len() - 1)];
        let r = ui.add(
            crate::controls::floor_singleline(ui, &mut scratch.target_a)
                .hint_text(if kind == "patch_parameter" { "patch" } else { "bus" })
                .desired_width(90.0),
        );
        reg(scratch, "add_modulation.a", &r);
        if matches!(kind, "send_level" | "patch_parameter") {
            let r = ui.add(
                crate::controls::floor_singleline(ui, &mut scratch.target_b)
                    .hint_text(if kind == "send_level" { "send" } else { "parameter" })
                    .desired_width(90.0),
            );
            reg(scratch, "add_modulation.b", &r);
        }
        let names: Vec<&str> = def.modulators.iter().map(|m| m.name.as_str()).collect();
        let from = names.get(scratch.from).copied().unwrap_or("(none)");
        let r = egui::ComboBox::from_id_salt("dsp_new_from")
            .selected_text(from)
            .show_ui(ui, |ui| {
                for (k, name) in names.iter().enumerate() {
                    ui.selectable_value(&mut scratch.from, k, *name);
                }
            })
            .response;
        reg(scratch, "add_modulation.from", &r);
        let r = ui.add(egui::DragValue::new(&mut scratch.amount).speed(0.05).prefix("× "));
        reg(scratch, "add_modulation.amount", &r);
        let r = ui.add_enabled(
            !names.is_empty(),
            egui::Button::new(tr!("ed-dsp-panel-add-modulation", "Add modulation")),
        );
        reg(scratch, "add_modulation", &r);
        if r.clicked()
            && let Some(from) = names.get(scratch.from)
        {
            actions.push(Action::Edit(DspOp::AddModulation(ModulationDef::new(
                target_from(kind, scratch.target_a.trim(), scratch.target_b.trim()),
                *from,
                scratch.amount,
            ))));
        }
    });

    ui.separator();
    ui.horizontal(|ui| {
        ui.label(tr!(
            "ed-dsp-panel-notes",
            "Notes ({ $count })",
            count = def.layout.notes.len()
        ));
        let r = ui.add(
            crate::controls::floor_singleline(ui, &mut scratch.note)
                .hint_text(tr!("ed-dsp-panel-hint-note", "note"))
                .desired_width(160.0),
        );
        reg(scratch, "note.text", &r);
        let r = ui.button(tr!("ed-dsp-panel-add-note", "Add note"));
        reg(scratch, "note.add", &r);
        if r.clicked() && !scratch.note.trim().is_empty() {
            let at = regia_audio::dsp_graph::LayoutPos {
                x: 0.0,
                y: 40.0 * def.layout.notes.len() as f32,
            };
            actions.push(Action::Edit(DspOp::AddNote(scratch.note.trim().to_owned(), at)));
        }
    });
    world.insert_resource(panel);
    apply(world, actions);
    super::view::draw(ui, world);
}

fn set_error(world: &mut World, error: Option<PanelError>) {
    if let Some(mut panel) = world.get_resource_mut::<DspGraphPanel>() {
        panel.last_error = error;
    }
}

fn apply(world: &mut World, actions: Vec<Action>) {
    for action in actions {
        let path = world
            .get_resource::<DspGraphPanel>()
            .map(|p| p.ui.path.trim().to_owned())
            .unwrap_or_default();
        let result: Result<(), PanelError> = match action {
            Action::Open => open_graph(world, Some(&path)).and_then(|()| recompile(world).map(drop)),
            Action::New => new_graph(world, Some(&path)).and_then(|()| recompile(world).map(drop)),
            Action::Compile => compile_graph(world).map(drop),
            Action::Save => match save_graph(world) {
                Ok(_) => Ok(()),
                Err(SaveError::Panel(e)) => Err(e),
                Err(SaveError::Invalid(issues)) => Err(PanelError::new(
                    issues.first().map_or("dsp_bad_value", |i| i.code),
                    format!("nothing was written: the graph has {} issue(s)", issues.len()),
                )),
            },
            Action::Edit(op) => edit_graph(world, std::slice::from_ref(&op)).map(drop),
        };
        set_error(world, result.err());
    }
}
