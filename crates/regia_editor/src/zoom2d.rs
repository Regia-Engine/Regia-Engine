// SPDX-License-Identifier: MIT
// Portions ported from Godot (https://github.com/godotengine/godot, commit ed1daf0bf001b61586d9930840f2f1394092c079),
// editor/gui/editor_zoom_widget.cpp (the zoom step and the zoom label precision).
// Copyright (c) 2014-present Godot Engine contributors (see AUTHORS.md).
// Copyright (c) 2007-2014 Juan Linietsky, Ariel Manzur.
// MIT licence (see docs/ported-sources.toml):
//
// Permission is hereby granted, free of charge, to any person obtaining a copy of this software
// and associated documentation files (the "Software"), to deal in the Software without restriction,
// including without limitation the rights to use, copy, modify, merge, publish, distribute, sublicense,
// and/or sell copies of the Software, and to permit persons to whom the Software is furnished to do so,
// subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all copies or substantial
// portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT
// LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN
// NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY,
// WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE
// SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.
//! The 2D pane zoom (ADR-12771, `book/agents/editor-2d.md`): the zoom readout of the front
//! orthographic pane while the 2D mode is on and of the 2D tab, its steps, the digit-key presets,
//! the integer-only option for pixel art, and centering or fitting the selection.
//!
//! Zoom is screen pixels per world unit: 100 % draws one world unit (one map pixel) on one
//! physical screen pixel of the pane. The orthographic pane stores its zoom as the camera's
//! distance (`views::ViewCamera::of`: half height = distance × tan(fov / 2)), so a zoom converts
//! to a distance through the pane's height in physical pixels.
//!
//! Every change here is view state: nothing goes on the undo stack.

use regia_agent::protocol::{INVALID_PARAMS, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ecs::prelude::*;
use serde_json::{Value, json};

use crate::selection::Selection;
use crate::viewport::EditorCamera;
use crate::viewport_agent::Handler;
use crate::views::{ViewKind, ViewportLayout};

/// The smallest zoom (1/128, 0.78 %).
pub const MIN_ZOOM: f32 = 1.0 / 128.0;
/// The largest zoom (128×, 12800 %).
pub const MAX_ZOOM: f32 = 128.0;
/// One zoom step without the integer-only option: two steps double the zoom.
pub const STEP_FACTOR: f32 = std::f32::consts::SQRT_2;
/// The margin around a fitted selection (the box fills 1 / 1.1 of the pane).
pub const FIT_MARGIN: f32 = 1.1;
/// The pane size assumed before the front pane has been drawn (agent runs, tests), physical pixels.
pub const FALLBACK_PANE_PX: [f32; 2] = [1280.0, 720.0];

/// The digit-key presets of the front pane while the 2D mode is on: digit `n` (1-9) sets zoom
/// `DIGIT_PRESETS[n - 1]` (100, 200, 400, 800, 1600, 50, 25, 12.5, 6.25 %).
pub const DIGIT_PRESETS: [f32; 9] = [1.0, 2.0, 4.0, 8.0, 16.0, 0.5, 0.25, 0.125, 0.0625];

/// The palette commands of this module (`command_palette::COMMANDS` lists them).
pub const COMMAND_IDS: &[&str] = &[
    "view2d.zoom_in",
    "view2d.zoom_out",
    "view2d.zoom_reset",
    "view2d.toggle_integer_zoom",
    "view2d.center_selection",
    "view2d.fit_selection",
];

/// The 2D zoom's view state: the integer-only option and the front pane's last drawn size.
#[derive(Resource, Debug, Clone, Copy, PartialEq)]
pub struct View2dZoom {
    /// Steps visit only integer zooms above 100 % and 1/n below it (pixel art stays sharp).
    pub integer_only: bool,
    /// The front pane's size when it was last drawn in the 2D mode, physical pixels.
    pub pane_px: [f32; 2],
}

impl Default for View2dZoom {
    fn default() -> Self {
        Self {
            integer_only: false,
            pane_px: FALLBACK_PANE_PX,
        }
    }
}

/// One change of the 2D pane's camera.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Zoom2dAction {
    /// One step in.
    In,
    /// One step out.
    Out,
    /// Back to 100 %.
    Reset,
    /// A zoom factor (1.0 is 100 %), clamped to [`MIN_ZOOM`]..[`MAX_ZOOM`].
    Set(f32),
    /// Move the view to the selection's center and keep the zoom.
    CenterSelection,
    /// Move the view to the selection's center and zoom so its box fills the pane.
    FitSelection,
}

/// Why a 2D framing command did nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Frame2dError {
    /// Nothing is selected.
    NothingSelected,
    /// No selected entity has a position.
    NoBounds,
    /// The layout has no front pane.
    NoFrontPane,
}

impl Frame2dError {
    /// The agent error code.
    #[must_use]
    pub fn code(self) -> &'static str {
        match self {
            Self::NothingSelected => "nothing_selected",
            Self::NoBounds => "no_bounds",
            Self::NoFrontPane => "no_front_pane",
        }
    }

    /// The status line text.
    #[must_use]
    pub fn message(self) -> String {
        match self {
            Self::NothingSelected => tr!("ed-zoom2d-nothing-selected", "Nothing is selected"),
            Self::NoBounds => tr!(
                "ed-zoom2d-no-selected-entity-has-a-position",
                "No selected entity has a position"
            ),
            Self::NoFrontPane => tr!(
                "ed-zoom2d-the-layout-has-no-front-pane",
                "The viewport layout has no front pane"
            ),
        }
    }
}

/// `tan(fov / 2)` of `camera`, kept away from zero.
fn half_tan(camera: &EditorCamera) -> f32 {
    (camera.fov_deg.to_radians() * 0.5).tan().max(1e-4)
}

/// The zoom of an orthographic `camera` drawn `height_px` physical pixels high.
#[must_use]
pub fn zoom_of(camera: &EditorCamera, height_px: f32) -> f32 {
    height_px.max(1.0) / (2.0 * camera.distance.max(1e-6) * half_tan(camera))
}

/// Sets `camera`'s distance so it draws at `zoom` (clamped) on a pane `height_px` high.
pub fn set_zoom(camera: &mut EditorCamera, zoom: f32, height_px: f32) {
    let zoom = clamp_zoom(zoom);
    camera.distance = height_px.max(1.0) / (2.0 * zoom * half_tan(camera));
}

/// `zoom` within [`MIN_ZOOM`]..[`MAX_ZOOM`]; a non-finite zoom is 100 %.
#[must_use]
pub fn clamp_zoom(zoom: f32) -> f32 {
    if zoom.is_finite() {
        zoom.clamp(MIN_ZOOM, MAX_ZOOM)
    } else {
        1.0
    }
}

/// `zoom` moved by `count` steps (positive zooms in), clamped.
///
/// Without `integer_only` the zoom snaps to the nearest power of [`STEP_FACTOR`] and moves
/// `count` powers from there, so 100 % is always one of the stops. With `integer_only` it visits
/// only whole factors at or above 100 % and 1/n below it; a fractional start goes to the next
/// such stop in the step's direction (190 % steps in to 200 % and out to 100 %).
#[must_use]
pub fn step_zoom(zoom: f32, count: i32, integer_only: bool) -> f32 {
    let zoom = clamp_zoom(zoom);
    if count == 0 {
        return zoom;
    }
    let n = count as f32;
    if !integer_only {
        let current = (zoom.ln() / STEP_FACTOR.ln()).round();
        return clamp_zoom(STEP_FACTOR.powf(current + n));
    }
    if zoom + n * 0.001 >= 1.0 - 1e-5 {
        // The new zoom is at or above 100 %: whole factors.
        let next = if count >= 1 {
            (zoom + n).floor()
        } else {
            (zoom + n).ceil()
        };
        return clamp_zoom(next.max(1.0));
    }
    // Below 100 %: step the denominator. Rounding can land back on the start; one more step then.
    let denominator = 1.0 / zoom;
    let mut next = if count >= 1 {
        1.0 / (denominator - n).ceil().max(1.0)
    } else {
        1.0 / (denominator - n).floor().max(1.0)
    };
    if (next - zoom).abs() <= 1e-5 * zoom.max(1.0) {
        next = if count >= 1 {
            1.0 / (denominator - n - 1.0).ceil().max(1.0)
        } else {
            1.0 / (denominator - n + 1.0).floor().max(1.0)
        };
    }
    clamp_zoom(next)
}

/// The readout's number: whole percent at 10× and above, one decimal from 10 % (12.5 %), two below
/// (6.25 %), without trailing zeros.
#[must_use]
pub fn zoom_percent_text(zoom: f32) -> String {
    let percent = f64::from(clamp_zoom(zoom)) * 100.0;
    let decimals = if zoom >= 10.0 {
        0
    } else if zoom >= 0.1 {
        1
    } else {
        2
    };
    let text = format!("{percent:.decimals$}");
    if text.contains('.') {
        text.trim_end_matches('0').trim_end_matches('.').to_owned()
    } else {
        text
    }
}

/// The readout label (`100 %`).
#[must_use]
pub fn zoom_label(zoom: f32) -> String {
    tr!(
        "ed-zoom2d-percent",
        "{ $value } %",
        value = zoom_percent_text(zoom)
    )
}

/// The world box (x and y) around the top-level selected entities, from their meshes or their
/// translations.
fn selection_box(world: &World) -> Result<(regia_core::math::Vec3, regia_core::math::Vec3), Frame2dError> {
    let selection = world
        .get_resource::<Selection>()
        .ok_or(Frame2dError::NothingSelected)?;
    if selection.is_empty() {
        return Err(Frame2dError::NothingSelected);
    }
    let roots = crate::hierarchy_ops::top_level(world, selection.entities());
    crate::overlays::selection_aabb(world, &roots).ok_or(Frame2dError::NoBounds)
}

/// Applies `action` to the front pane `camera`, drawn `pane_px` physical pixels large.
///
/// # Errors
///
/// [`Frame2dError::NothingSelected`] or [`Frame2dError::NoBounds`] for the two framing actions;
/// the camera is unchanged then.
pub fn apply(
    world: &World,
    camera: &mut EditorCamera,
    action: Zoom2dAction,
    pane_px: [f32; 2],
    integer_only: bool,
) -> Result<(), Frame2dError> {
    let [width, height] = pane_px.map(|v| v.max(1.0));
    let zoom = zoom_of(camera, height);
    match action {
        Zoom2dAction::In => set_zoom(camera, step_zoom(zoom, 1, integer_only), height),
        Zoom2dAction::Out => set_zoom(camera, step_zoom(zoom, -1, integer_only), height),
        Zoom2dAction::Reset => set_zoom(camera, 1.0, height),
        Zoom2dAction::Set(zoom) => set_zoom(camera, zoom, height),
        Zoom2dAction::CenterSelection => {
            let (min, max) = selection_box(world)?;
            camera.target = (min + max) * 0.5;
        }
        Zoom2dAction::FitSelection => {
            let (min, max) = selection_box(world)?;
            camera.target = (min + max) * 0.5;
            let size = max - min;
            // A point or a line has no area to fit: it is centered at the current zoom then.
            if size.x > 1e-4 || size.y > 1e-4 {
                let fit_x = if size.x > 1e-4 {
                    width / (size.x * FIT_MARGIN)
                } else {
                    f32::MAX
                };
                let fit_y = if size.y > 1e-4 {
                    height / (size.y * FIT_MARGIN)
                } else {
                    f32::MAX
                };
                let mut fit = fit_x.min(fit_y);
                if integer_only {
                    // The largest integer-only stop that still fits.
                    fit = if fit >= 1.0 {
                        fit.floor()
                    } else {
                        1.0 / (1.0 / fit).ceil()
                    };
                }
                set_zoom(camera, fit, height);
            }
        }
    }
    Ok(())
}

/// The main viewport's layout (its default before the viewport first drew).
fn main_layout(world: &World) -> ViewportLayout {
    world
        .get_resource::<ViewportLayout>()
        .cloned()
        .unwrap_or_default()
}

/// The first front pane of the main viewport's layout.
fn front_pane(world: &World) -> Option<usize> {
    main_layout(world)
        .panes
        .iter()
        .position(|p| p.kind == ViewKind::Front)
}

/// Applies `action` to the main viewport's front pane (the palette, the 2D tab and the agent).
///
/// # Errors
///
/// [`Frame2dError::NoFrontPane`] when no pane looks to the front, else as [`apply`].
pub fn apply_to_front_pane(world: &mut World, action: Zoom2dAction) -> Result<EditorCamera, Frame2dError> {
    let index = front_pane(world).ok_or(Frame2dError::NoFrontPane)?;
    let state = *world.get_resource_or_insert_with(View2dZoom::default);
    let mut layout = main_layout(world);
    let (_, mut camera) = layout.pane_camera(world, index);
    apply(world, &mut camera, action, state.pane_px, state.integer_only)?;
    layout.set_pane_camera(world, index, camera.clone());
    world.insert_resource(layout);
    Ok(camera)
}

/// The main viewport front pane's zoom (100 % when the layout has no front pane).
#[must_use]
pub fn front_pane_zoom(world: &World) -> f32 {
    let height = world
        .get_resource::<View2dZoom>()
        .map_or(FALLBACK_PANE_PX[1], |s| s.pane_px[1]);
    front_pane(world).map_or(1.0, |index| {
        zoom_of(&main_layout(world).pane_camera(world, index).1, height)
    })
}

/// The action of a palette command of [`COMMAND_IDS`] (`None` for the integer-only toggle and
/// other ids).
#[must_use]
pub fn command_action(id: &str) -> Option<Zoom2dAction> {
    Some(match id {
        "view2d.zoom_in" => Zoom2dAction::In,
        "view2d.zoom_out" => Zoom2dAction::Out,
        "view2d.zoom_reset" => Zoom2dAction::Reset,
        "view2d.center_selection" => Zoom2dAction::CenterSelection,
        "view2d.fit_selection" => Zoom2dAction::FitSelection,
        _ => return None,
    })
}

/// Flips the integer-only option; returns the new value.
pub fn toggle_integer_only(world: &mut World) -> bool {
    let mut state = world.get_resource_or_insert_with(View2dZoom::default);
    state.integer_only = !state.integer_only;
    state.integer_only
}

/// Runs one of [`COMMAND_IDS`]; returns the status line, `None` for another id.
pub fn run_command(world: &mut World, id: &str) -> Option<String> {
    if id == "view2d.toggle_integer_zoom" {
        return Some(if toggle_integer_only(world) {
            tr!("ed-zoom2d-integer-zoom-on", "Integer zoom on")
        } else {
            tr!("ed-zoom2d-integer-zoom-off", "Integer zoom off")
        });
    }
    let action = command_action(id)?;
    Some(match apply_to_front_pane(world, action) {
        Ok(_) => tr!(
            "ed-zoom2d-zoom-status",
            "2D zoom { $label }",
            label = zoom_label(front_pane_zoom(world))
        ),
        Err(err) => err.message(),
    })
}

/// The bare digit key pressed this frame (1-9) that maps to a zoom preset, consumed so the view
/// presets do not see it. Ctrl and Shift digits stay with the camera bookmarks.
pub fn take_digit_preset(ui: &egui::Ui) -> Option<f32> {
    const KEYS: [egui::Key; 9] = [
        egui::Key::Num1,
        egui::Key::Num2,
        egui::Key::Num3,
        egui::Key::Num4,
        egui::Key::Num5,
        egui::Key::Num6,
        egui::Key::Num7,
        egui::Key::Num8,
        egui::Key::Num9,
    ];
    let mut preset = None;
    for (slot, key) in KEYS.into_iter().enumerate() {
        if ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, key)) {
            preset = Some(DIGIT_PRESETS[slot]);
        }
    }
    preset
}

/// What the readout's controls asked for this frame.
fn readout_controls(ui: &mut egui::Ui, zoom: f32, integer_only: bool) -> (Option<Zoom2dAction>, bool) {
    use crate::agent_parity::{
        VIEW2D_INTEGER_ZOOM, VIEW2D_ZOOM_IN, VIEW2D_ZOOM_OUT, VIEW2D_ZOOM_RESET, action_button_text,
        action_toggle,
    };
    let mut action = None;
    let minus = action_button_text(ui, &VIEW2D_ZOOM_OUT, "−").on_hover_text(VIEW2D_ZOOM_OUT.label_text());
    if crate::a11y_audit::spoken_only(minus, egui::WidgetType::Button, &VIEW2D_ZOOM_OUT.label_text())
        .clicked()
    {
        action = Some(Zoom2dAction::Out);
    }
    let label = zoom_label(zoom);
    let reset = action_button_text(ui, &VIEW2D_ZOOM_RESET, label.as_str())
        .on_hover_text(tr!("ed-zoom2d-reset-to-100", "Reset the zoom to 100 %"));
    let spoken = tr!(
        "ed-zoom2d-zoom-spoken",
        "Zoom { $label }, reset to 100 %",
        label = label
    );
    if crate::a11y_audit::spoken_only(reset, egui::WidgetType::Button, &spoken).clicked() {
        action = Some(Zoom2dAction::Reset);
    }
    let plus = action_button_text(ui, &VIEW2D_ZOOM_IN, "+").on_hover_text(VIEW2D_ZOOM_IN.label_text());
    if crate::a11y_audit::spoken_only(plus, egui::WidgetType::Button, &VIEW2D_ZOOM_IN.label_text()).clicked()
    {
        action = Some(Zoom2dAction::In);
    }
    let mut integer = integer_only;
    let toggle = action_toggle(ui, &VIEW2D_INTEGER_ZOOM, &mut integer)
        .on_hover_text(tr!(
            "ed-zoom2d-integer-hint",
            "Zoom steps visit only whole factors and 1/n, for pixel art"
        ))
        .changed();
    (action, toggle)
}

/// The zoom readout over the front pane (bottom right) while the 2D mode is on: minus, the
/// percent (click: 100 %), plus and the integer-only option. Changes `camera`, the pane's own
/// camera, which the pane stores at the end of its frame. Also records the pane's size.
pub fn pane_readout(
    ui: &mut egui::Ui,
    world: &mut World,
    camera: &mut EditorCamera,
    rect: egui::Rect,
    index: usize,
) {
    let _span = tracing::trace_span!(target: "regia_editor", "zoom2d.pane_readout").entered();
    let ppp = ui.ctx().pixels_per_point();
    let pane_px = [rect.width() * ppp, rect.height() * ppp];
    let mut state = *world.get_resource_or_insert_with(View2dZoom::default);
    if state.pane_px != pane_px {
        state.pane_px = pane_px;
        world.insert_resource(state);
    }
    let row = ui.spacing().interact_size.y + 6.0;
    let area = egui::Rect::from_min_max(
        egui::pos2(rect.left() + 4.0, rect.bottom() - 2.0 * row - 4.0),
        egui::pos2(rect.right() - 4.0, rect.bottom() - row - 4.0),
    );
    let mut child = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(area)
            .id_salt(("zoom2d-readout", index))
            .layout(egui::Layout::right_to_left(egui::Align::Center)),
    );
    // An opaque raised fill: the pane behind the row can be any color.
    let fill = crate::theme::tokens(world).raised;
    let (action, toggle) = egui::Frame::new()
        .fill(fill)
        .corner_radius(3.0)
        .inner_margin(egui::Margin::symmetric(4, 1))
        .show(&mut child, |ui| {
            ui.horizontal(|ui| readout_controls(ui, zoom_of(camera, pane_px[1]), state.integer_only))
                .inner
        })
        .inner;
    if toggle {
        toggle_integer_only(world);
    }
    if let Some(action) = action {
        let integer_only = world.get_resource::<View2dZoom>().is_some_and(|s| s.integer_only);
        // Steps and reset cannot fail; the framing actions are not on this row.
        let _ = apply(world, camera, action, pane_px, integer_only);
    }
}

/// The 2D tab's zoom row: the readout, the integer-only option and the two framing buttons, on
/// the main viewport's front pane.
pub fn tab_row(ui: &mut egui::Ui, world: &mut World) {
    let zoom = front_pane_zoom(world);
    let integer_only = world.get_resource::<View2dZoom>().is_some_and(|s| s.integer_only);
    let mut frame = None;
    let (action, toggle) = ui
        .horizontal(|ui| {
            ui.label(tr!("ed-zoom2d-zoom", "Zoom"));
            let out = readout_controls(ui, zoom, integer_only);
            if crate::agent_parity::action_button(ui, &crate::agent_parity::VIEW2D_CENTER_SELECTION)
                .on_hover_text(tr!(
                    "ed-zoom2d-center-selection-hint",
                    "Move the front pane to the selection and keep the zoom"
                ))
                .clicked()
            {
                frame = Some(Zoom2dAction::CenterSelection);
            }
            if crate::agent_parity::action_button(ui, &crate::agent_parity::VIEW2D_FIT_SELECTION)
                .on_hover_text(tr!(
                    "ed-zoom2d-fit-selection-hint",
                    "Move the front pane to the selection and zoom to fit it"
                ))
                .clicked()
            {
                frame = Some(Zoom2dAction::FitSelection);
            }
            out
        })
        .inner;
    if toggle {
        toggle_integer_only(world);
    }
    if let Some(action) = action.or(frame)
        && let Err(err) = apply_to_front_pane(world, action)
    {
        tracing::info!(target: "regia_editor", code = err.code(), "2D zoom: {}", err.message());
    }
}

// ---- Agent methods (`book/agents/editor-2d.md`) -------------------------------------------

fn bad(code: &str, message: impl Into<String>) -> RpcError {
    RpcError::new(INVALID_PARAMS, code, message, "see book/agents/editor-2d.md")
}

fn frame_error(err: Frame2dError) -> RpcError {
    RpcError::new(
        INVALID_PARAMS,
        err.code(),
        err.message(),
        "see book/agents/editor-2d.md",
    )
}

fn view_json(world: &World, camera: &EditorCamera) -> Value {
    let state = world.get_resource::<View2dZoom>().copied().unwrap_or_default();
    let zoom = zoom_of(camera, state.pane_px[1]);
    json!({
        "zoom": zoom,
        "label": zoom_percent_text(zoom),
        "integer_only": state.integer_only,
        "target": camera.target.to_array(),
        "distance": camera.distance,
        "pane_px": state.pane_px,
    })
}

/// `editor.view2d_zoom {step?, zoom?, preset?, reset?, integer_only?}`: reads or changes the
/// front pane's 2D zoom; with no parameter it only reads.
fn view2d_zoom(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    if let Some(value) = params.get("integer_only").filter(|v| !v.is_null()) {
        let on = value
            .as_bool()
            .ok_or_else(|| bad("bad_integer_only", "`integer_only` must be a boolean"))?;
        world
            .get_resource_or_insert_with(View2dZoom::default)
            .integer_only = on;
    }
    let given = ["reset", "zoom", "preset", "step"]
        .into_iter()
        .filter(|key| params.get(*key).is_some_and(|v| !v.is_null()))
        .count();
    if given > 1 {
        return Err(bad(
            "bad_params",
            "give at most one of `reset`, `zoom`, `preset` or `step`",
        ));
    }
    let mut actions = Vec::new();
    if params.get("reset").and_then(Value::as_bool) == Some(true) {
        actions.push(Zoom2dAction::Reset);
    }
    if let Some(value) = params.get("zoom").filter(|v| !v.is_null()) {
        let zoom = value
            .as_f64()
            .map(|z| z as f32)
            .filter(|z| z.is_finite() && *z > 0.0)
            .ok_or_else(|| bad("bad_zoom", "`zoom` must be a positive number (1.0 is 100 %)"))?;
        actions.push(Zoom2dAction::Set(zoom));
    }
    if let Some(value) = params.get("preset").filter(|v| !v.is_null()) {
        let digit = value
            .as_u64()
            .filter(|d| (1..=9).contains(d))
            .ok_or_else(|| bad("bad_preset", "`preset` must be a digit key from 1 to 9"))?;
        actions.push(Zoom2dAction::Set(DIGIT_PRESETS[(digit - 1) as usize]));
    }
    if let Some(value) = params.get("step").filter(|v| !v.is_null()) {
        let step = value
            .as_i64()
            .filter(|s| (-64..=64).contains(s))
            .ok_or_else(|| bad("bad_step", "`step` must be an integer from -64 to 64"))?;
        for _ in 0..step.unsigned_abs() {
            actions.push(if step > 0 {
                Zoom2dAction::In
            } else {
                Zoom2dAction::Out
            });
        }
    }
    let mut camera = None;
    for action in actions {
        camera = Some(apply_to_front_pane(world, action).map_err(frame_error)?);
    }
    let camera = match camera {
        Some(camera) => camera,
        None => {
            let index = front_pane(world).ok_or_else(|| frame_error(Frame2dError::NoFrontPane))?;
            main_layout(world).pane_camera(world, index).1
        }
    };
    Ok(view_json(world, &camera))
}

/// `editor.view2d_frame {fit?}`: centers the front pane on the selection, keeping the zoom, or
/// with `fit: true` also zooms so the selection fills the pane.
fn view2d_frame(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let fit = match params.get("fit") {
        None | Some(Value::Null) => false,
        Some(value) => value
            .as_bool()
            .ok_or_else(|| bad("bad_fit", "`fit` must be a boolean"))?,
    };
    let action = if fit {
        Zoom2dAction::FitSelection
    } else {
        Zoom2dAction::CenterSelection
    };
    let camera = apply_to_front_pane(world, action).map_err(frame_error)?;
    Ok(view_json(world, &camera))
}

/// The agent methods of this module.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![
        (
            MethodSchema {
                name: "editor.view2d_zoom",
                tool: "regia_view2d_zoom",
                description: "Read or change the front pane's 2D zoom (1.0 is 100 %: one world unit per screen pixel); view state, not undoable",
                params: &[
                    ParamSchema {
                        name: "step",
                        kind: "integer",
                        required: false,
                        description: "Zoom steps, positive zooms in (two steps double the zoom; integer-only stops when that option is on)",
                    },
                    ParamSchema {
                        name: "zoom",
                        kind: "number",
                        required: false,
                        description: "Zoom factor, clamped to 1/128..128",
                    },
                    ParamSchema {
                        name: "preset",
                        kind: "integer",
                        required: false,
                        description: "Digit key preset 1-9: 100, 200, 400, 800, 1600, 50, 25, 12.5, 6.25 %",
                    },
                    ParamSchema {
                        name: "reset",
                        kind: "boolean",
                        required: false,
                        description: "true: back to 100 %",
                    },
                    ParamSchema {
                        name: "integer_only",
                        kind: "boolean",
                        required: false,
                        description: "Steps visit only whole factors and 1/n (pixel art)",
                    },
                ],
                result: "{ zoom, label, integer_only, target, distance, pane_px }",
                mutating: false,
                permission: Permission::Read,
            },
            view2d_zoom as Handler,
        ),
        (
            MethodSchema {
                name: "editor.view2d_frame",
                tool: "regia_view2d_frame",
                description: "Center the front pane on the selection keeping the zoom, or with fit also zoom so the selection fills the pane; view state, not undoable",
                params: &[ParamSchema {
                    name: "fit",
                    kind: "boolean",
                    required: false,
                    description: "true: also zoom to fit the selection",
                }],
                result: "{ zoom, label, integer_only, target, distance, pane_px }",
                mutating: false,
                permission: Permission::Read,
            },
            view2d_frame as Handler,
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: f32, b: f32) -> bool {
        (a - b).abs() <= 1e-4 * b.abs().max(1.0)
    }

    #[test]
    fn zoom_and_distance_round_trip_through_the_pane_height() {
        let mut camera = EditorCamera::default();
        set_zoom(&mut camera, 4.0, 600.0);
        assert!(close(zoom_of(&camera, 600.0), 4.0));
        // Half the pane height shows half the zoom at the same distance.
        assert!(close(zoom_of(&camera, 300.0), 2.0));
    }

    #[test]
    fn steps_double_every_two_steps_and_land_on_100_percent() {
        assert!(close(step_zoom(1.0, 2, false), 2.0));
        assert!(close(step_zoom(1.0, -2, false), 0.5));
        // An off-stop zoom snaps to the nearest stop first.
        assert!(close(step_zoom(1.05, 0, false), 1.05));
        assert!(close(step_zoom(1.05, 1, false), STEP_FACTOR));
        assert!(close(step_zoom(MAX_ZOOM, 1, false), MAX_ZOOM));
        assert!(close(step_zoom(MIN_ZOOM, -1, false), MIN_ZOOM));
    }

    #[test]
    fn integer_steps_visit_whole_factors_and_unit_fractions() {
        assert!(close(step_zoom(1.0, 1, true), 2.0));
        assert!(close(step_zoom(1.9, 1, true), 2.0));
        assert!(close(step_zoom(1.9, -1, true), 1.0));
        assert!(close(step_zoom(1.0, -1, true), 0.5));
        assert!(close(step_zoom(0.5, -1, true), 1.0 / 3.0));
        assert!(close(step_zoom(1.0 / 3.0, 1, true), 0.5));
        assert!(close(step_zoom(0.5, 1, true), 1.0));
        assert!(close(step_zoom(0.4, 1, true), 0.5));
        assert!(close(step_zoom(0.4, -1, true), 1.0 / 3.0));
    }

    #[test]
    fn the_label_keeps_the_precision_of_its_range() {
        assert_eq!(zoom_percent_text(1.0), "100");
        assert_eq!(zoom_percent_text(0.125), "12.5");
        assert_eq!(zoom_percent_text(0.0625), "6.25");
        assert_eq!(zoom_percent_text(16.0), "1600");
        assert_eq!(zoom_percent_text(STEP_FACTOR), "141.4");
    }
}
