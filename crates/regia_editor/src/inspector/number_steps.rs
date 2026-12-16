// SPDX-License-Identifier: MIT
// Portions ported from Godot Engine 4.7.2-stable
// (https://github.com/godotengine/godot, commit ed1daf0bf001b61586d9930840f2f1394092c079,
// editor/gui/editor_spin_slider.cpp),
// Copyright (c) 2014-present Godot Engine contributors (see AUTHORS.md).
// Copyright (c) 2007-2014 Juan Linietsky, Ariel Manzur.
// MIT licence:
//
// Permission is hereby granted, free of charge, to any person obtaining a copy
// of this software and associated documentation files (the "Software"), to deal
// in the Software without restriction, including without limitation the rights
// to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
// copies of the Software, and to permit persons to whom the Software is
// furnished to do so, subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all
// copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
// IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
// FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
// AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
// LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
// OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
// SOFTWARE.

//! Keyboard, wheel and pointer behavior shared by every number field in the Inspector.
//!
//! - **Keys.** With a number field focused, Up and Down step the value by [`key_step`]: Shift
//!   steps ten times finer and Alt ten times coarser (as they slow and speed a drag of the field),
//!   and Ctrl (Cmd on macOS) a hundred times coarser.
//! - **Wheel.** A field that is both hovered and focused steps once per wheel notch (a precise
//!   touchpad steps once per [`WHEEL_POINTS_PER_STEP`] points); the panel under it does not
//!   scroll meanwhile. Ctrl (Cmd) plus the wheel is left to zoom.
//! - **Scrub.** While a field is dragged the pointer is hidden, and at the window's edge it wraps
//!   to the opposite edge so a scrub is not cut short. The field's stored precise value is
//!   corrected by the jump once the moved pointer reports it; a platform that refuses to move
//!   the pointer simply keeps it at the edge. On release the pointer goes back to where the drag
//!   started.
//!
//! [`before_field`] runs just before the field is added (it consumes the keys and wheel so the
//! field and the scroll area around it do not also act on them) and [`after_field`] just after.
//! [`drag`] wraps both around a caller-built [`egui::DragValue`].

use egui::emath::Numeric;

/// Points of precise (touchpad) scrolling that make one wheel step.
pub const WHEEL_POINTS_PER_STEP: f32 = 48.0;

/// Distance in points from the window edge at which a scrub wraps.
const WRAP_MARGIN: f32 = 2.0;

/// Frames a requested pointer move may take to show up before it is given up as refused.
const WRAP_PATIENCE: u8 = 4;

/// The step Up or Down moves a field whose drag speed (or declared step) is `step`, with
/// `modifiers` held.
///
/// A fractional step that divides 1 exactly (0.1, 0.05, 0.01) steps by 1, so the keys move a
/// float in whole units while the drag stays fine; any other step is kept. Ctrl (Cmd) multiplies
/// by 100, else Alt by 10, else Shift by 0.1: Shift and Alt mean what they mean while dragging the
/// field (slower, faster). A whole-number field never steps by less than 1.
#[must_use]
pub fn key_step(step: f64, integral: bool, modifiers: egui::Modifiers) -> f64 {
    let mut base = if step > 0.0 && step.is_finite() {
        step
    } else if integral {
        1.0
    } else {
        0.1
    };
    if base < 1.0 {
        let divisor = 1.0 / base;
        // f32 speeds widen with a small error (0.05f32 is 0.0500000007), so compare relatively.
        if (divisor - divisor.round()).abs() <= divisor * 1e-6 {
            base = 1.0;
        }
    }
    let scaled = if modifiers.command {
        base * 100.0
    } else if modifiers.alt {
        base * 10.0
    } else if modifiers.shift {
        base * 0.1
    } else {
        base
    };
    if integral { scaled.round().max(1.0) } else { scaled }
}

/// Where a pointer at `pos` goes when a scrub reaches the edge of `window`, or `None` when it is
/// not at an edge. It reappears just inside the opposite edge, on each axis independently.
#[must_use]
pub fn wrap_position(pos: egui::Pos2, window: egui::Rect) -> Option<egui::Pos2> {
    let inner = window.shrink(WRAP_MARGIN);
    if !inner.is_positive() {
        return None;
    }
    let mut to = pos;
    if pos.x <= inner.min.x {
        to.x = inner.max.x - 1.0;
    } else if pos.x >= inner.max.x {
        to.x = inner.min.x + 1.0;
    }
    if pos.y <= inner.min.y {
        to.y = inner.max.y - 1.0;
    } else if pos.y >= inner.max.y {
        to.y = inner.min.y + 1.0;
    }
    (to != pos).then_some(to)
}

/// A pointer move requested for a scrubbed field and not yet seen in the input.
#[derive(Clone, Copy, Debug)]
struct PendingWrap {
    /// The requested move (target minus the position it left).
    jump: egui::Vec2,
    /// Frames left before the move is given up as refused.
    frames: u8,
}

/// Where a scrub of a field started, so the pointer goes back there on release.
#[derive(Clone, Copy, Debug, Default)]
struct ScrubStart(egui::Pos2);

/// Touchpad scroll gathered toward the next wheel step on a field.
#[derive(Clone, Copy, Debug, Default)]
struct WheelCarry(f32);

fn wrap_id(id: egui::Id) -> egui::Id {
    id.with("number_steps_wrap")
}

fn start_id(id: egui::Id) -> egui::Id {
    id.with("number_steps_start")
}

fn wheel_id(id: egui::Id) -> egui::Id {
    id.with("number_steps_wheel")
}

/// Runs before the field with widget id `id` is added (for a drag value or slider, the
/// `ui.next_auto_id()` taken just before it): the value `value` stepped by the Up/Down keys and
/// the wheel, or `None` when neither applies this frame. `speed` is the field's unmodified drag
/// speed (its declared step when it has one) and sets the key step; `drag_speed` is the speed the
/// field is built with this frame (after any modifier scaling); `integral` rounds the steps to
/// whole numbers.
///
/// It also corrects the field's precise drag value for a pointer wrap that has just landed.
pub fn before_field(
    ui: &mut egui::Ui,
    id: egui::Id,
    value: f64,
    speed: f64,
    drag_speed: f64,
    integral: bool,
) -> Option<f64> {
    let _span = tracing::trace_span!("number_steps_before_field").entered();
    land_wrap(ui, id, value, drag_speed);
    let focused = ui.is_enabled() && ui.memory(|memory| memory.has_focus(id));
    if !focused {
        return None;
    }
    let mut delta = 0.0;
    ui.input_mut(|input| {
        input.events.retain(|event| match event {
            egui::Event::Key {
                key: key @ (egui::Key::ArrowUp | egui::Key::ArrowDown),
                pressed: true,
                modifiers,
                ..
            } => {
                let step = key_step(speed, integral, *modifiers);
                delta += if *key == egui::Key::ArrowUp { step } else { -step };
                false
            }
            _ => true,
        });
    });
    let hovered = ui
        .ctx()
        .read_response(id)
        .is_some_and(|response| ui.rect_contains_pointer(response.rect));
    if hovered {
        let mut carry = ui.data(|data| data.get_temp::<WheelCarry>(wheel_id(id)).unwrap_or_default());
        ui.input_mut(|input| {
            input.events.retain(|event| match event {
                egui::Event::MouseWheel {
                    unit,
                    delta: wheel,
                    modifiers,
                    ..
                } if !modifiers.command => {
                    // Shift turns a wheel into a horizontal scroll on some platforms.
                    let amount = if wheel.y == 0.0 { wheel.x } else { wheel.y };
                    let notches = match unit {
                        egui::MouseWheelUnit::Line | egui::MouseWheelUnit::Page => amount.signum(),
                        egui::MouseWheelUnit::Point => {
                            carry.0 += amount;
                            let whole = (carry.0 / WHEEL_POINTS_PER_STEP).trunc();
                            carry.0 -= whole * WHEEL_POINTS_PER_STEP;
                            whole
                        }
                    };
                    delta += f64::from(notches) * key_step(speed, integral, *modifiers);
                    false
                }
                _ => true,
            });
            // The scroll area around the field would otherwise scroll by the same wheel, and
            // smoothing spreads one notch over several frames.
            input.smooth_scroll_delta = egui::Vec2::ZERO;
        });
        ui.data_mut(|data| data.insert_temp(wheel_id(id), carry));
    }
    if delta == 0.0 {
        return None;
    }
    let stepped = value + delta;
    Some(if integral { stepped.round() } else { stepped })
}

/// Moves the field's precise drag value back by a pointer wrap the input now shows, so the jump
/// does not count as a drag; gives the wrap up after [`WRAP_PATIENCE`] frames. `speed` is the
/// field's drag speed this frame.
fn land_wrap(ui: &mut egui::Ui, id: egui::Id, value: f64, speed: f64) {
    let Some(mut pending) = ui.data(|data| data.get_temp::<PendingWrap>(wrap_id(id))) else {
        return;
    };
    if !ui.ctx().is_being_dragged(id) {
        ui.data_mut(|data| data.remove::<PendingWrap>(wrap_id(id)));
        return;
    }
    let moved = ui.input(|input| input.pointer.delta());
    if (moved - pending.jump).length() <= pending.jump.length() * 0.5 {
        // The field adds (x - y) * speed per point (a tenth with Shift held).
        let slow = ui.input(|input| input.modifiers.shift_only());
        let speed = if slow { speed / 10.0 } else { speed };
        let correction = f64::from(pending.jump.x - pending.jump.y) * speed;
        ui.data_mut(|data| {
            let precise = data.get_temp::<f64>(id).unwrap_or(value);
            data.insert_temp::<f64>(id, precise - correction);
            data.remove::<PendingWrap>(wrap_id(id));
        });
        return;
    }
    pending.frames = pending.frames.saturating_sub(1);
    ui.data_mut(|data| {
        if pending.frames == 0 {
            data.remove::<PendingWrap>(wrap_id(id));
        } else {
            data.insert_temp(wrap_id(id), pending);
        }
    });
}

/// Runs after the field is added with `response`: hides the pointer while the field is
/// scrubbed, wraps it at the window edge and puts it back where the scrub started on release.
pub fn after_field(ui: &egui::Ui, response: &egui::Response) {
    let _span = tracing::trace_span!("number_steps_after_field").entered();
    let ctx = ui.ctx();
    let id = response.id;
    if response.drag_started()
        && let Some(pos) = ctx.input(|input| input.pointer.press_origin())
    {
        ctx.data_mut(|data| data.insert_temp(start_id(id), ScrubStart(pos)));
    }
    if response.dragged() {
        hide_pointer_while_scrubbed(ui, response);
        let pending = ctx.data(|data| data.get_temp::<PendingWrap>(wrap_id(id)).is_some());
        if !pending
            && let Some(pos) = ctx.input(|input| input.pointer.latest_pos())
            && let Some(to) = wrap_position(pos, ctx.content_rect())
        {
            ctx.send_viewport_cmd(egui::ViewportCommand::CursorPosition(to));
            ctx.data_mut(|data| {
                data.insert_temp(
                    wrap_id(id),
                    PendingWrap {
                        jump: to - pos,
                        frames: WRAP_PATIENCE,
                    },
                );
            });
            ctx.request_repaint();
        }
    }
    if response.drag_stopped() {
        ctx.data_mut(|data| data.remove::<PendingWrap>(wrap_id(id)));
        if let Some(ScrubStart(pos)) = ctx.data_mut(|data| data.remove_temp::<ScrubStart>(start_id(id))) {
            ctx.send_viewport_cmd(egui::ViewportCommand::CursorPosition(pos));
        }
    }
}

/// Hides the pointer while `response` is dragged.
///
/// A slider rail maps the pointer's position onto the value, so it must not wrap. The number
/// beside the rail uses [`after_field`], which hides the pointer and wraps it. The rail calls
/// this on its own.
pub(crate) fn hide_pointer_while_scrubbed(ui: &egui::Ui, response: &egui::Response) {
    if response.dragged() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::None);
    }
}

/// Adds a number field built by `add` (which must add exactly one [`egui::DragValue`] on `value`
/// as the next widget) with the keys, wheel and scrub behavior above. `speed` is the drag speed
/// the field is built with. The response is marked changed when a key or wheel step moved the
/// value.
pub fn drag<T: Numeric>(
    ui: &mut egui::Ui,
    value: &mut T,
    speed: f64,
    add: impl FnOnce(&mut egui::Ui, &mut T) -> egui::Response,
) -> egui::Response {
    let id = ui.next_auto_id();
    let before = value.to_f64();
    if let Some(stepped) = before_field(ui, id, before, speed, speed, T::INTEGRAL) {
        *value = T::from_f64(stepped);
    }
    let mut response = add(ui, value);
    after_field(ui, &response);
    if value.to_f64() != before && !response.changed() {
        response.mark_changed();
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mods(shift: bool, alt: bool, command: bool) -> egui::Modifiers {
        egui::Modifiers {
            alt,
            ctrl: command,
            shift,
            mac_cmd: false,
            command,
        }
    }

    #[test]
    fn a_step_that_divides_one_moves_by_whole_units() {
        let none = egui::Modifiers::NONE;
        assert_eq!(key_step(0.01, false, none), 1.0);
        assert_eq!(key_step(f64::from(0.05f32), false, none), 1.0);
        assert_eq!(key_step(0.25, false, none), 1.0);
        assert!(
            (key_step(0.3, false, none) - 0.3).abs() < 1e-12,
            "0.3 does not divide 1"
        );
        assert_eq!(key_step(5.0, false, none), 5.0);
        assert_eq!(key_step(0.0, true, none), 1.0);
    }

    #[test]
    fn modifiers_scale_the_key_step() {
        assert!((key_step(0.1, false, mods(true, false, false)) - 0.1).abs() < 1e-12);
        assert_eq!(key_step(0.1, false, mods(false, true, false)), 10.0);
        assert_eq!(key_step(0.1, false, mods(false, false, true)), 100.0);
        // Ctrl wins over Alt, Alt over Shift.
        assert_eq!(key_step(1.0, false, mods(true, true, true)), 100.0);
        assert_eq!(key_step(1.0, false, mods(true, true, false)), 10.0);
        // A whole-number field never steps by less than one.
        assert_eq!(key_step(1.0, true, mods(true, false, false)), 1.0);
    }

    #[test]
    fn a_scrub_wraps_only_at_the_window_edge() {
        let window = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0));
        assert_eq!(wrap_position(egui::pos2(400.0, 300.0), window), None);
        let right = wrap_position(egui::pos2(799.0, 300.0), window).expect("right edge wraps");
        assert!(right.x < 10.0 && (right.y - 300.0).abs() < f32::EPSILON);
        let left = wrap_position(egui::pos2(0.0, 300.0), window).expect("left edge wraps");
        assert!(left.x > 790.0);
        let top = wrap_position(egui::pos2(400.0, 1.0), window).expect("top edge wraps");
        assert!(top.y > 590.0);
    }

    /// One frame drawing a default number field on `value`; returns the field's id, whether it
    /// reported a change and the frame's output.
    fn field_frame(
        ctx: &egui::Context,
        value: &mut f32,
        events: Vec<egui::Event>,
    ) -> (egui::Id, bool, egui::FullOutput) {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(900.0, 600.0),
            )),
            events,
            ..Default::default()
        };
        let mut id = egui::Id::NULL;
        let mut changed = false;
        let mut output = ctx.run_ui(input, |ui| {
            id = ui.next_auto_id();
            changed = super::super::impls::display_number(
                value,
                &super::super::options::NumberOptions::default(),
                ui,
            );
        });
        output.textures_delta.clear();
        (id, changed, output)
    }

    fn key(key: egui::Key, modifiers: egui::Modifiers) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers,
        }
    }

    fn wheel(unit: egui::MouseWheelUnit, y: f32) -> egui::Event {
        egui::Event::MouseWheel {
            unit,
            delta: egui::vec2(0.0, y),
            phase: egui::TouchPhase::Move,
            modifiers: egui::Modifiers::NONE,
        }
    }

    fn button(pos: egui::Pos2, pressed: bool) -> egui::Event {
        egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        }
    }

    fn cursor_moves(output: &egui::FullOutput) -> Vec<egui::Pos2> {
        output
            .viewport_output
            .get(&egui::ViewportId::ROOT)
            .map(|viewport| {
                viewport
                    .commands
                    .iter()
                    .filter_map(|command| match command {
                        egui::ViewportCommand::CursorPosition(pos) => Some(*pos),
                        _ => None,
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    #[test]
    fn up_and_down_step_a_focused_number_field_with_modifier_scales() {
        let ctx = egui::Context::default();
        let mut value = 0.0f32;
        let (id, _, _) = field_frame(&ctx, &mut value, Vec::new());
        // Unfocused, the keys belong to whatever else has them.
        let (_, changed, _) = field_frame(
            &ctx,
            &mut value,
            vec![key(egui::Key::ArrowUp, egui::Modifiers::NONE)],
        );
        assert!(!changed && value == 0.0, "an unfocused field ignores Up");
        ctx.memory_mut(|memory| memory.request_focus(id));
        field_frame(&ctx, &mut value, Vec::new());
        let (_, changed, _) = field_frame(
            &ctx,
            &mut value,
            vec![key(egui::Key::ArrowUp, egui::Modifiers::NONE)],
        );
        assert!(changed, "Up reports a change");
        assert!(
            (value - 1.0).abs() < 1e-6,
            "Up steps a 0.05-speed float by 1, got {value}"
        );
        field_frame(
            &ctx,
            &mut value,
            vec![key(egui::Key::ArrowUp, egui::Modifiers::ALT)],
        );
        assert!((value - 11.0).abs() < 1e-5, "Alt+Up steps by 10, got {value}");
        field_frame(
            &ctx,
            &mut value,
            vec![key(egui::Key::ArrowDown, egui::Modifiers::SHIFT)],
        );
        assert!(
            (value - 10.9).abs() < 1e-5,
            "Shift+Down steps by 0.1, got {value}"
        );
        field_frame(
            &ctx,
            &mut value,
            vec![key(egui::Key::ArrowDown, egui::Modifiers::COMMAND)],
        );
        assert!((value + 89.1).abs() < 1e-4, "Ctrl+Down steps by 100, got {value}");
        assert!(
            ctx.memory(|memory| memory.has_focus(id)),
            "stepping keeps the focus"
        );
    }

    #[test]
    fn the_wheel_steps_a_number_field_only_while_hovered_and_focused() {
        let ctx = egui::Context::default();
        let mut value = 0.0f32;
        let (id, _, _) = field_frame(&ctx, &mut value, Vec::new());
        let center = ctx.read_response(id).expect("field drawn").rect.center();
        field_frame(
            &ctx,
            &mut value,
            vec![
                egui::Event::PointerMoved(center),
                wheel(egui::MouseWheelUnit::Line, 1.0),
            ],
        );
        assert_eq!(
            value, 0.0,
            "a hovered field that is not focused does not take the wheel"
        );
        ctx.memory_mut(|memory| memory.request_focus(id));
        field_frame(&ctx, &mut value, Vec::new());
        let (_, changed, _) = field_frame(&ctx, &mut value, vec![wheel(egui::MouseWheelUnit::Line, 1.0)]);
        assert!(
            changed && (value - 1.0).abs() < 1e-6,
            "one notch up steps by 1, got {value}"
        );
        field_frame(&ctx, &mut value, vec![wheel(egui::MouseWheelUnit::Line, -1.0)]);
        assert!(value.abs() < 1e-6, "one notch down steps back, got {value}");
        // A touchpad steps once per WHEEL_POINTS_PER_STEP points, keeping the remainder.
        field_frame(&ctx, &mut value, vec![wheel(egui::MouseWheelUnit::Point, 30.0)]);
        assert!(value.abs() < 1e-6, "30 points are not yet a step");
        field_frame(&ctx, &mut value, vec![wheel(egui::MouseWheelUnit::Point, 30.0)]);
        assert!((value - 1.0).abs() < 1e-6, "60 points make one step, got {value}");
        // Moved away, the focused field leaves the wheel to the panel.
        field_frame(
            &ctx,
            &mut value,
            vec![
                egui::Event::PointerMoved(egui::pos2(600.0, 500.0)),
                wheel(egui::MouseWheelUnit::Line, 1.0),
            ],
        );
        assert!((value - 1.0).abs() < 1e-6, "an unhovered field ignores the wheel");
    }

    #[test]
    fn scrubbing_a_number_field_hides_the_pointer_and_wraps_it_at_the_edge() {
        let ctx = egui::Context::default();
        let mut value = 0.0f32;
        let (id, _, _) = field_frame(&ctx, &mut value, Vec::new());
        let start = ctx.read_response(id).expect("field drawn").rect.center();
        field_frame(
            &ctx,
            &mut value,
            vec![egui::Event::PointerMoved(start), button(start, true)],
        );
        let mut pos = start;
        let mut hidden = false;
        for _ in 0..4 {
            pos.x += 20.0;
            let (_, _, output) = field_frame(&ctx, &mut value, vec![egui::Event::PointerMoved(pos)]);
            hidden |= output.platform_output.cursor_icon == egui::CursorIcon::None;
        }
        assert!(ctx.is_being_dragged(id), "the field is scrubbed");
        assert!(hidden, "the pointer is hidden while the field is scrubbed");
        assert!(value > 0.0, "dragging right raised the value");
        // Reaching the right edge asks for the pointer at the left edge.
        let edge = egui::pos2(899.5, pos.y);
        let (_, _, output) = field_frame(&ctx, &mut value, vec![egui::Event::PointerMoved(edge)]);
        let moves = cursor_moves(&output);
        assert_eq!(moves.len(), 1, "one wrap request: {moves:?}");
        let wrapped = moves[0];
        assert!(
            wrapped.x < 10.0 && (wrapped.y - edge.y).abs() < 1e-3,
            "wrapped to {wrapped:?}"
        );
        let at_edge = value;
        // The moved pointer shows up as a jump left; it must not count as a drag.
        field_frame(&ctx, &mut value, vec![egui::Event::PointerMoved(wrapped)]);
        assert!(
            (value - at_edge).abs() < 1.0,
            "the wrap's jump is not a drag: {at_edge} became {value}"
        );
        // Releasing puts the pointer back where the scrub started.
        let (_, _, output) = field_frame(&ctx, &mut value, vec![button(wrapped, false)]);
        assert_eq!(
            cursor_moves(&output),
            vec![start],
            "the pointer returns to the scrub's start"
        );
    }

    /// One frame of a slider number field. The rail does not paint the value; the number beside
    /// it does.
    fn slider_frame(ctx: &egui::Context, value: &mut f32, events: Vec<egui::Event>) -> egui::FullOutput {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(900.0, 600.0),
            )),
            events,
            ..Default::default()
        };
        let mut options = super::super::options::NumberOptions::between(0.0, 10.0);
        options.display = super::super::options::NumberDisplay::Slider;
        let mut output = ctx.run_ui(input, |ui| {
            super::super::impls::display_number(value, &options, ui);
        });
        output.textures_delta.clear();
        output
    }

    fn painted_number(output: &egui::FullOutput, value: f32) -> Option<egui::Rect> {
        fn walk(shape: &egui::Shape, value: f32, found: &mut Option<egui::Rect>) {
            match shape {
                egui::Shape::Text(text) => {
                    if text
                        .galley
                        .text()
                        .trim()
                        .parse::<f32>()
                        .is_ok_and(|parsed| (parsed - value).abs() < 1e-3)
                    {
                        *found = Some(egui::Rect::from_min_size(text.pos, text.galley.size()));
                    }
                }
                egui::Shape::Vec(shapes) => shapes.iter().for_each(|shape| walk(shape, value, found)),
                _ => {}
            }
        }
        let mut found = None;
        for clipped in &output.shapes {
            walk(&clipped.shape, value, &mut found);
        }
        found
    }

    /// A slider whose step divides 1 (range 0..=10, step 0.1) moves its focused number by 1 on
    /// Up. Dragging the rail hides the pointer and does not ask to wrap it.
    #[test]
    fn up_on_a_slider_number_steps_by_one_and_the_rail_hides_without_wrapping() {
        let ctx = egui::Context::default();
        let mut value = 0.0f32;
        slider_frame(&ctx, &mut value, Vec::new());
        let output = slider_frame(&ctx, &mut value, Vec::new());
        let number = painted_number(&output, 0.0).expect("the slider paints its number");
        let at = number.center();
        slider_frame(&ctx, &mut value, vec![egui::Event::PointerMoved(at)]);
        slider_frame(&ctx, &mut value, vec![button(at, true)]);
        slider_frame(&ctx, &mut value, vec![button(at, false)]);
        slider_frame(&ctx, &mut value, Vec::new());
        slider_frame(
            &ctx,
            &mut value,
            vec![key(egui::Key::ArrowUp, egui::Modifiers::NONE)],
        );
        assert!(
            (value - 1.0).abs() < 1e-4,
            "Up on a 0..=10 slider number steps by 1, got {value}"
        );

        value = 0.0;
        let output = slider_frame(&ctx, &mut value, Vec::new());
        let number = painted_number(&output, 0.0).expect("the number is still painted");
        let rail = egui::pos2(number.min.x - 30.0, number.center().y);
        slider_frame(
            &ctx,
            &mut value,
            vec![egui::Event::PointerMoved(rail), button(rail, true)],
        );
        let mut pos = rail;
        let mut hidden = false;
        let mut wrapped = false;
        for _ in 0..4 {
            pos.x += 15.0;
            let output = slider_frame(&ctx, &mut value, vec![egui::Event::PointerMoved(pos)]);
            hidden |= output.platform_output.cursor_icon == egui::CursorIcon::None;
            wrapped |= !cursor_moves(&output).is_empty();
        }
        assert!(value > 0.0, "dragging the rail changed the value, got {value}");
        assert!(hidden, "the pointer is hidden while the rail is dragged");
        assert!(!wrapped, "the rail does not wrap the pointer");
    }
}
