// SPDX-License-Identifier: MPL-2.0
//! Inspector rows and the preview strip for named effect inputs.
//!
//! A placed write is queued and applied after the panel is back in the edit world, so it uses
//! the same undo command as `editor.vfx_input_set`. A runtime write updates the open panel
//! during the frame and is not an undo step. The strip runs before the preview definition is
//! built, so that frame's image uses the values just written.

use regia_vfx::format::{RangeDef, VfxParamValue, VfxSystemDef};
use regia_vfx::inputs::{EffectInputState, InputStage, OverrideLayer, target_stage};

use super::VfxEditorPanel;
use super::input_agent::{clear_placed_layer, commit_placed_input};
use crate::data_panels::PanelError;

/// One placed-layer edit queued by the inspector. Applied after the panel is reinserted.
#[derive(Clone, Debug)]
pub(crate) enum PlacedInputOp {
    /// Write `value` on the placed layer. Consecutive writes of `name` coalesce.
    Set {
        /// Input name.
        name: String,
        /// The override.
        value: VfxParamValue,
    },
    /// Drop one placed override, or every placed override when `name` is `None`.
    /// A whole-layer clear does not coalesce with a single-name edit.
    Clear {
        /// Input name, or every placed override.
        name: Option<String>,
    },
}

/// Applies one queued placed edit. A no-op write (the layer already holds that value) is not
/// an undo step.
///
/// # Errors
///
/// The effect-input refusal, prefixed `vfx_editor_`.
pub(crate) fn apply_placed(
    world: &mut regia_ecs::prelude::World,
    op: PlacedInputOp,
) -> Result<(), PanelError> {
    match op {
        PlacedInputOp::Set { name, value } => {
            let key = Some(name.clone());
            commit_placed_input(world, key, move |state| state.set_placed(&name, value))
        }
        PlacedInputOp::Clear { name } => {
            let key = name.clone();
            commit_placed_input(world, key, move |state| {
                clear_placed_layer(state, name.as_deref())
            })
        }
    }
}

/// The preview strip: runtime values for this preview only. Not an undo step and not saved.
/// `accept` is false on a discarded egui pass and on the second pass of a frame that already
/// applied these edits.
pub(crate) fn preview_strip(ui: &mut egui::Ui, panel: &mut VfxEditorPanel, accept: bool) {
    let _span = tracing::info_span!("vfx_editor.input_strip").entered();
    ui.label(tr!("ed-vfx-editor-input-preview", "Preview inputs"));
    let count = panel.inputs.defaults().len();
    if count == 0 {
        ui.weak(tr!("ed-vfx-editor-input-none", "No effect inputs"));
    }
    for index in 0..count {
        let name = panel.inputs.defaults()[index].name.clone();
        let range = panel.inputs.defaults()[index].range;
        let current = resolved_view(&panel.inputs, &name);
        ui.push_id(("vfx-preview-input", &name), |ui| {
            let spoken = tr!(
                "ed-vfx-editor-input-preview-value",
                "Preview { $name }",
                name = name.as_str()
            );
            if let Some(next) = value_control(ui, &name, &spoken, &current, range, true)
                && accept
            {
                write_runtime(&mut panel.inputs, &name, next);
            }
        });
    }
    let reset = ui.button(tr!("ed-vfx-editor-input-preview-reset", "Reset preview inputs"));
    if accept && reset.clicked() {
        panel.inputs.clear_all_runtime();
    }
}

/// Inspector rows for placed overrides. Edits are queued on `placed` when `accept` is set.
pub(crate) fn inspector(
    ui: &mut egui::Ui,
    panel: &mut VfxEditorPanel,
    placed: &mut Vec<PlacedInputOp>,
    def: &VfxSystemDef,
    accept: bool,
) {
    let _span = tracing::info_span!("vfx_editor.input_inspector").entered();
    ui.separator();
    ui.label(tr!("ed-vfx-editor-input-heading", "Effect inputs"));
    let count = panel.inputs.defaults().len();
    let orphan_count = panel.inputs.orphans().len();
    if count == 0 && orphan_count == 0 {
        ui.weak(tr!("ed-vfx-editor-input-none", "No effect inputs"));
        return;
    }
    for index in 0..count {
        let name = panel.inputs.defaults()[index].name.clone();
        ui.push_id(("vfx-input", &name), |ui| {
            input_row(ui, panel, placed, def, &name, accept);
        });
    }
    for index in 0..orphan_count {
        let name = panel.inputs.orphans()[index].name.clone();
        let layer = panel.inputs.orphans()[index].layer;
        orphan_row(ui, panel, placed, &name, layer, accept);
    }
    let reset_all = ui.button(tr!("ed-vfx-editor-input-reset-all", "Reset all overrides"));
    if accept && reset_all.clicked() {
        placed.push(PlacedInputOp::Clear { name: None });
    }
}

fn input_row(
    ui: &mut egui::Ui,
    panel: &VfxEditorPanel,
    placed: &mut Vec<PlacedInputOp>,
    def: &VfxSystemDef,
    name: &str,
    accept: bool,
) {
    let range = panel.inputs.param(name).and_then(|param| param.range);
    let mut on = panel.inputs.placed(name).is_some();
    let locked =
        panel.inputs.runtime(name).is_some() || panel.inputs.blends().iter().any(|blend| blend.input == name);
    ui.horizontal(|ui| {
        let toggle = tr!("ed-vfx-editor-input-override", "Override { $name }", name = name);
        if ui.checkbox(&mut on, toggle).changed() && accept {
            if on {
                if let Some(value) = panel.inputs.param(name).map(|param| param.default.clone()) {
                    placed.push(PlacedInputOp::Set {
                        name: name.to_owned(),
                        value,
                    });
                }
            } else {
                placed.push(PlacedInputOp::Clear {
                    name: Some(name.to_owned()),
                });
            }
        }
        if ui
            .button(tr!("ed-vfx-editor-input-reset", "Reset { $name }", name = name))
            .clicked()
            && accept
        {
            placed.push(PlacedInputOp::Clear {
                name: Some(name.to_owned()),
            });
        }
    });
    let shown = placed_view(&panel.inputs, name);
    let spoken = tr!("ed-vfx-editor-input-placed", "Placed { $name }", name = name);
    // The placed number stays visible and greyed until Override is on, and while a runtime
    // value is driving the input, so the keyboard can still land on it.
    if let Some(next) = value_control(ui, name, &spoken, &shown, range, on && !locked)
        && accept
    {
        placed.push(PlacedInputOp::Set {
            name: name.to_owned(),
            value: next,
        });
    }
    stage_labels(ui, def, name);
    if locked {
        ui.label(tr!("ed-vfx-editor-input-runtime", "Runtime value"));
    }
}

fn orphan_row(
    ui: &mut egui::Ui,
    panel: &mut VfxEditorPanel,
    placed: &mut Vec<PlacedInputOp>,
    name: &str,
    layer: OverrideLayer,
    accept: bool,
) {
    ui.horizontal(|ui| {
        let text = tr!(
            "ed-vfx-editor-input-orphan",
            "Override { $name } no longer matches an input",
            name = name
        );
        let warn = crate::theme::tone(ui.ctx(), crate::theme::Tone::Warn, ui.visuals().warn_fg_color);
        crate::a11y_audit::warning_glyph(ui, warn, &text);
        if ui
            .button(tr!(
                "ed-vfx-editor-input-remove-orphan",
                "Remove override { $name }",
                name = name
            ))
            .clicked()
            && accept
        {
            match layer {
                OverrideLayer::Placed => placed.push(PlacedInputOp::Clear {
                    name: Some(name.to_owned()),
                }),
                OverrideLayer::Runtime => {
                    let _ = panel.inputs.clear_runtime(name);
                }
            }
        }
    });
}

fn stage_labels(ui: &mut egui::Ui, def: &VfxSystemDef, name: &str) {
    let mut birth = false;
    let mut live = false;
    for binding in &def.system.param_bindings {
        if binding.param != name {
            continue;
        }
        match target_stage(&binding.target) {
            Some(InputStage::Spawn | InputStage::Init) => birth = true,
            Some(InputStage::Update | InputStage::Render) => live = true,
            None => {}
        }
    }
    if birth {
        ui.weak(tr!(
            "ed-vfx-editor-input-new-particles",
            "Applies to new particles"
        ));
    }
    if live {
        ui.weak(tr!(
            "ed-vfx-editor-input-all-particles",
            "Applies to every live particle"
        ));
    }
}

/// Returns the edited value when the control changed. A curve shows its key count and is
/// overridden as a whole from the checkbox, not key by key.
/// A row's visible value. Floats and colors are copied; a curve keeps only its key count so a
/// steady frame does not clone the key list.
#[derive(Clone, Copy)]
enum Shown {
    Float(f32),
    Color([f32; 4]),
    Curve(usize),
}

fn shown_of(value: &VfxParamValue) -> Shown {
    match value {
        VfxParamValue::Float(value) => Shown::Float(*value),
        VfxParamValue::Color(color) => Shown::Color(*color),
        VfxParamValue::Curve(keys) => Shown::Curve(keys.len()),
    }
}

/// Runtime, then placed, then the asset default. An in-flight blend wins, as `resolved` does.
fn resolved_view(state: &EffectInputState, name: &str) -> Shown {
    if let Some(blend) = state.blends().iter().find(|blend| blend.input == name) {
        return Shown::Float(blend.sample());
    }
    if let Some(value) = state.runtime(name).or_else(|| state.placed(name)) {
        return shown_of(value);
    }
    state
        .param(name)
        .map(|param| shown_of(&param.default))
        .unwrap_or(Shown::Float(0.0))
}

/// The placed number, or the asset default when that layer has no override.
fn placed_view(state: &EffectInputState, name: &str) -> Shown {
    if let Some(value) = state.placed(name) {
        return shown_of(value);
    }
    state
        .param(name)
        .map(|param| shown_of(&param.default))
        .unwrap_or(Shown::Float(0.0))
}

fn value_control(
    ui: &mut egui::Ui,
    name: &str,
    spoken: &str,
    value: &Shown,
    range: Option<RangeDef>,
    enabled: bool,
) -> Option<VfxParamValue> {
    match *value {
        Shown::Float(value) => {
            let (min, max) = float_limits(value, range);
            float_drag(ui, spoken, value, min, max, enabled).map(VfxParamValue::Float)
        }
        Shown::Color(color) => color_drags(ui, name, spoken, color, enabled).map(VfxParamValue::Color),
        Shown::Curve(keys) => {
            ui.label(tr!("ed-vfx-editor-input-curve", "Curve, { $n } keys", n = keys));
            None
        }
    }
}

fn float_drag(ui: &mut egui::Ui, spoken: &str, value: f32, min: f32, max: f32, enabled: bool) -> Option<f32> {
    let mut shown = value;
    let response = ui.add_enabled(
        enabled,
        egui::DragValue::new(&mut shown).range(min..=max).speed(1.0),
    );
    let response = crate::a11y_audit::named_drag_value(response, spoken, f64::from(shown));
    (response.changed() && shown.is_finite() && shown != value).then_some(shown)
}

fn color_drags(
    ui: &mut egui::Ui,
    name: &str,
    spoken: &str,
    color: [f32; 4],
    enabled: bool,
) -> Option<[f32; 4]> {
    let (min, max) = color_limits(color);
    let mut next = color;
    let mut changed = false;
    ui.horizontal(|ui| {
        for (index, channel) in ["R", "G", "B", "A"].into_iter().enumerate() {
            let label = tr!(
                "ed-vfx-editor-input-channel",
                "{ $name } { $channel }",
                name = spoken,
                channel = channel
            );
            ui.push_id((name, channel), |ui| {
                if let Some(value) = float_drag(ui, &label, color[index], min, max, enabled) {
                    next[index] = value;
                    changed = true;
                }
            });
        }
    });
    changed.then_some(next)
}

fn write_runtime(state: &mut EffectInputState, name: &str, value: VfxParamValue) {
    if state.runtime(name) == Some(&value) && !state.blends().iter().any(|blend| blend.input == name) {
        return;
    }
    if let Err(error) = state.set_runtime(name, value) {
        tracing::debug!(
            target: "regia_editor",
            "effect input runtime write refused: {}",
            error.message()
        );
    }
}

fn float_limits(shown: f32, range: Option<RangeDef>) -> (f32, f32) {
    if let Some(range) = range {
        return ordered(range.min, range.max);
    }
    // No saved range: a span around the shown value, wide enough for a negative gravity.
    let span = shown.abs().max(1.0) * 4.0;
    ordered(shown - span, shown + span)
}

fn color_limits(color: [f32; 4]) -> (f32, f32) {
    let mut lo: f32 = 0.0;
    let mut hi: f32 = 1.0;
    for channel in color {
        if channel.is_finite() {
            lo = lo.min(channel);
            hi = hi.max(channel);
        }
    }
    if hi > 1.0 {
        hi = hi.max(8.0);
    }
    ordered(lo, hi)
}

fn ordered(min: f32, max: f32) -> (f32, f32) {
    if min <= max { (min, max) } else { (max, min) }
}
