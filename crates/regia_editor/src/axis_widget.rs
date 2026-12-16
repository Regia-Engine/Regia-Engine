// SPDX-License-Identifier: MIT
// Portions ported from Godot Engine (https://github.com/godotengine/godot, commit ed1daf0bf0),
// editor/scene/3d/node_3d_editor_plugin.cpp (the viewport rotation control: axis ends sorted by
// view depth, a positive end drawn filled with its letter and a negative end outlined, an axis
// facing the viewer drawn at the center, hover highlight, drag to orbit, click to turn the view).
// Copyright (c) 2014-present Godot Engine contributors (see AUTHORS.md); Copyright (c) 2007-2014
// Juan Linietsky, Ariel Manzur. Licensed under the MIT licence (see docs/ported-sources.toml):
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
//
// Re-expressed for egui; the opposite-view second click, the projection center, the keyboard
// focus and the layout are this editor's own.
//
//! The axis orientation widget (`specs/19` § 3): a small disc in the top-right corner of every
//! 3D viewport pane showing the camera's world axes in the theme's axis colors.
//!
//! - A click on an axis end turns the pane to the orthographic view looking from that end; a
//!   second click on the same end turns it to the opposite view.
//! - A click on the center switches between perspective and orthographic (the center is a circle
//!   in perspective, a square in orthographic).
//! - A drag on the disc orbits the camera (an orthographic pane turns perspective first).
//! - Keyboard: the widget is one Tab stop per pane. The arrow keys move the highlight between the
//!   center and the six ends, Enter or Space clicks the highlighted part.
//!
//! The changes go through [`crate::pane_view::apply`]; agents use `editor.pane_view`, which reads
//! the same projected axes. View state only: nothing goes on the undo stack.

use regia_core::math::Vec2;

use crate::pane_view::{AxisEnd, ProjectedEnd, ViewOp};
use crate::viewport::EditorCamera;
use crate::views::{ViewCamera, ViewKind};

/// The widget's sizes, points (egui's zoom applies the interface scale).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Geometry {
    /// The disc's radius.
    pub radius: f32,
    /// An axis end's radius.
    pub end_radius: f32,
    /// The center button's radius.
    pub center_radius: f32,
}

impl Default for Geometry {
    fn default() -> Self {
        Self {
            radius: 34.0,
            end_radius: 7.5,
            center_radius: 6.0,
        }
    }
}

impl Geometry {
    /// The distance from the center to an end lying in the screen plane.
    #[must_use]
    pub fn axis_length(&self) -> f32 {
        self.radius - self.end_radius - 2.0
    }

    /// The ring around the center that clicks the end facing the viewer when it sits there.
    #[must_use]
    pub fn facing_radius(&self) -> f32 {
        self.center_radius + self.end_radius
    }
}

/// A clickable part of the widget.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Part {
    /// The center: the projection toggle.
    Center,
    /// An axis end.
    End(AxisEnd),
}

impl Part {
    /// The keyboard order: the center, then +X, −X, +Y, −Y, +Z, −Z.
    pub const ORDER: [Self; 7] = [
        Self::Center,
        Self::End(AxisEnd::PosX),
        Self::End(AxisEnd::NegX),
        Self::End(AxisEnd::PosY),
        Self::End(AxisEnd::NegY),
        Self::End(AxisEnd::PosZ),
        Self::End(AxisEnd::NegZ),
    ];

    /// The part `steps` places after this one in [`Self::ORDER`] (wrapping; negative goes back).
    #[must_use]
    pub fn step(self, steps: i32) -> Self {
        let at = Self::ORDER.iter().position(|p| *p == self).unwrap_or(0) as i32;
        let len = Self::ORDER.len() as i32;
        Self::ORDER[(at + steps).rem_euclid(len) as usize]
    }

    /// The operation a click on the part runs.
    #[must_use]
    pub fn op(self) -> ViewOp {
        match self {
            Self::Center => ViewOp::ToggleProjection,
            Self::End(end) => ViewOp::End(end),
        }
    }

    /// The spoken name of the part in a pane showing `kind`: what a click does.
    #[must_use]
    pub fn spoken(self, kind: ViewKind) -> String {
        match self {
            Self::Center if kind.is_ortho() => {
                tr!("ed-axis-widget-to-perspective", "center: switch to perspective")
            }
            Self::Center => tr!("ed-axis-widget-to-orthographic", "center: switch to orthographic"),
            Self::End(end) => {
                let target = crate::pane_view::end_target(kind, end);
                tr!(
                    "ed-axis-widget-end",
                    "{ $end } axis: { $view } view",
                    end = end_label(end),
                    view = view_text(target),
                )
            }
        }
    }
}

/// The uppercase axis-end label for spoken names without heap allocation.
fn end_label(end: AxisEnd) -> &'static str {
    match end {
        AxisEnd::PosX => "+X",
        AxisEnd::NegX => "-X",
        AxisEnd::PosY => "+Y",
        AxisEnd::NegY => "-Y",
        AxisEnd::PosZ => "+Z",
        AxisEnd::NegZ => "-Z",
    }
}

/// The name of a view kind in the editor's language.
fn view_text(kind: ViewKind) -> String {
    match kind {
        ViewKind::Perspective => tr!("ed-axis-widget-view-perspective", "perspective"),
        ViewKind::Top => tr!("ed-axis-widget-view-top", "top"),
        ViewKind::Bottom => tr!("ed-axis-widget-view-bottom", "bottom"),
        ViewKind::Front => tr!("ed-axis-widget-view-front", "front"),
        ViewKind::Back => tr!("ed-axis-widget-view-back", "back"),
        ViewKind::Side => tr!("ed-axis-widget-view-side", "side"),
        ViewKind::OppositeSide => tr!("ed-axis-widget-view-opposite-side", "opposite side"),
    }
}

/// An end that sits at the center (an axis along the view direction).
fn at_center(end: &ProjectedEnd, geo: &Geometry) -> bool {
    end.offset.length() * geo.axis_length() < geo.end_radius
}

/// The part under `local`, the pointer's offset from the widget's center (points, y down);
/// `None` on the disc's background or outside it. `ends` come from
/// [`crate::pane_view::project_ends`] (back to front).
#[must_use]
pub fn hit(ends: &[ProjectedEnd; 6], local: Vec2, geo: &Geometry) -> Option<Part> {
    let distance = local.length();
    if distance > geo.radius {
        return None;
    }
    if distance <= geo.center_radius {
        return Some(Part::Center);
    }
    // The end facing the viewer at the center is clicked on the ring around the center button;
    // the end pointing away from the viewer hides behind it.
    if distance <= geo.facing_radius()
        && let Some(facing) = ends.iter().find(|e| at_center(e, geo) && e.depth > 0.0)
    {
        return Some(Part::End(facing.end));
    }
    ends.iter()
        .rev()
        .filter(|e| !at_center(e, geo))
        .find(|e| (local - e.offset * geo.axis_length()).length() <= geo.end_radius)
        .map(|e| Part::End(e.end))
}

/// The widget's center in a pane of `rect`, or `None` when the pane is too small to hold it
/// beside its labels.
#[must_use]
pub fn center_in(rect: egui::Rect, geo: &Geometry) -> Option<egui::Pos2> {
    let room = 2.0 * geo.radius + 60.0;
    (rect.width() >= room && rect.height() >= room)
        .then(|| rect.right_top() + egui::vec2(-(geo.radius + 6.0), 22.0 + geo.radius))
}

/// Where `end` is drawn in a pane of `rect` showing `kind` through `camera` (`None` when the pane
/// shows no widget).
#[must_use]
pub fn end_pos(rect: egui::Rect, kind: ViewKind, camera: &EditorCamera, end: AxisEnd) -> Option<egui::Pos2> {
    let geo = Geometry::default();
    let center = center_in(rect, &geo)?;
    let ends = crate::pane_view::project_ends(&ViewCamera::of(kind, camera));
    let e = ends.iter().find(|e| e.end == end)?;
    let at = e.offset * geo.axis_length();
    Some(center + egui::vec2(at.x, at.y))
}

/// One frame of a pane's widget: what [`interact`] saw, for [`paint`] to draw.
#[derive(Debug, Clone)]
pub struct AxisWidget {
    /// The disc's response (one focusable widget per pane).
    pub response: egui::Response,
    /// The disc's center.
    pub center: egui::Pos2,
    /// The sizes.
    pub geo: Geometry,
    /// The projected ends, back to front.
    pub ends: [ProjectedEnd; 6],
    /// The pane's view kind.
    pub kind: ViewKind,
    /// The part under the pointer.
    pub hovered: Option<Part>,
    /// The part the keyboard highlights.
    pub highlighted: Part,
    /// The view changes this frame asked for, in order; apply them with
    /// [`crate::pane_view::apply`] after the pane wrote its camera back.
    pub ops: Vec<ViewOp>,
}

impl AxisWidget {
    /// Whether the pointer is over the disc or drags it: the pane does not pick or navigate
    /// with that pointer.
    #[must_use]
    pub fn owns_pointer(&self) -> bool {
        self.response.dragged()
            || self.response.clicked()
            || self
                .response
                .hover_pos()
                .is_some_and(|p| (p - self.center).length() <= self.geo.radius)
    }
}

/// The rotation, radians per point, of a drag on the disc (the same as an orbit drag in the pane).
const DRAG_RADIANS_PER_POINT: f32 = 0.01;

/// Registers pane `pane`'s widget (call right after the pane's own `interact`, so the disc sits
/// over the pane for clicks and drags) and reads its pointer and keyboard input. `None` when the
/// pane is too small.
pub fn interact(
    ui: &mut egui::Ui,
    pane_id: egui::Id,
    rect: egui::Rect,
    pane: usize,
    kind: ViewKind,
    camera: &EditorCamera,
) -> Option<AxisWidget> {
    let _span = tracing::trace_span!("axis_widget_interact").entered();
    let geo = Geometry::default();
    let center = center_in(rect, &geo)?;
    let id = pane_id.with("axis-widget");
    let disc = egui::Rect::from_center_size(center, egui::vec2(2.0 * geo.radius, 2.0 * geo.radius));
    // The disc senses the pointer inside its circle only, so the square's corners still reach
    // the pane; it stays focusable either way.
    let pointer_in = ui
        .input(|i| i.pointer.hover_pos())
        .is_some_and(|p| (p - center).length() <= geo.radius);
    let sense = if pointer_in || ui.ctx().is_being_dragged(id) {
        egui::Sense::click_and_drag()
    } else {
        egui::Sense::focusable_noninteractive()
    };
    let response = ui.interact(disc, id, sense);
    let ends = crate::pane_view::project_ends(&ViewCamera::of(kind, camera));
    let local = |p: egui::Pos2| Vec2::new(p.x - center.x, p.y - center.y);
    let hovered = response.hover_pos().and_then(|p| hit(&ends, local(p), &geo));
    let highlight_id = id.with("highlight");
    let mut highlighted = ui
        .ctx()
        .data(|d| d.get_temp::<Part>(highlight_id))
        .unwrap_or(Part::Center);
    let mut ops = Vec::new();
    let mut keyboard_click = false;
    if response.has_focus() {
        // The arrows move within the widget instead of to the next widget.
        ui.memory_mut(|m| {
            m.set_focus_lock_filter(
                id,
                egui::EventFilter {
                    horizontal_arrows: true,
                    vertical_arrows: true,
                    ..Default::default()
                },
            );
        });
        let consume = |ui: &mut egui::Ui, key| ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, key));
        if consume(ui, egui::Key::ArrowRight) || consume(ui, egui::Key::ArrowDown) {
            highlighted = highlighted.step(1);
        }
        if consume(ui, egui::Key::ArrowLeft) || consume(ui, egui::Key::ArrowUp) {
            highlighted = highlighted.step(-1);
        }
        if consume(ui, egui::Key::Home) {
            highlighted = Part::Center;
        }
        if consume(ui, egui::Key::Enter) || consume(ui, egui::Key::Space) {
            keyboard_click = true;
            ops.push(highlighted.op());
        }
    }
    if !keyboard_click
        && response.clicked_by(egui::PointerButton::Primary)
        && let Some(part) = response
            .interact_pointer_pos()
            .and_then(|p| hit(&ends, local(p), &geo))
    {
        highlighted = part;
        ops.push(part.op());
    }
    if response.dragged_by(egui::PointerButton::Primary) {
        let delta = response.drag_delta();
        if delta != egui::Vec2::ZERO {
            ops.push(ViewOp::Orbit {
                yaw: -delta.x * DRAG_RADIANS_PER_POINT,
                pitch: delta.y * DRAG_RADIANS_PER_POINT,
            });
        }
    }
    ui.ctx().data_mut(|d| d.insert_temp(highlight_id, highlighted));
    let enabled = response.enabled();
    response.widget_info(|| {
        let spoken = tr!(
            "ed-axis-widget-name",
            "Axis widget, pane { $pane }: { $part }",
            pane = pane + 1,
            part = highlighted.spoken(kind),
        );
        egui::WidgetInfo::labeled(egui::WidgetType::Button, enabled, spoken)
    });
    crate::agent_parity::action_note(&crate::agent_parity::VIEWPORT_AXIS_WIDGET);
    Some(AxisWidget {
        response,
        center,
        geo,
        ends,
        kind,
        hovered,
        highlighted,
        ops,
    })
}

/// Draws the widget with the theme's axis colors.
pub fn paint(ui: &egui::Ui, tokens: &crate::theme::ThemeTokens, widget: &AxisWidget) {
    let _span = tracing::trace_span!("axis_widget_paint").entered();
    let painter = ui.painter();
    let geo = &widget.geo;
    let center = widget.center;
    let focused = widget.response.has_focus();
    let active = widget.hovered.is_some() || widget.owns_pointer() || focused;
    if active {
        painter.circle_filled(center, geo.radius, tokens.shade.gamma_multiply(0.5));
    }
    let color = |end: AxisEnd| match end.axis() {
        0 => tokens.overlay.gizmo_x,
        1 => tokens.overlay.gizmo_y,
        _ => tokens.overlay.gizmo_z,
    };
    let letter = |end: AxisEnd| match end.axis() {
        0 => "X",
        1 => "Y",
        _ => "Z",
    };
    let font = egui::FontId::proportional(crate::brand_motion::MIN_TEXT_POINTS * 0.85);
    let marked = |part: Part| {
        if focused && widget.highlighted == part {
            Some(egui::Stroke::new(2.0, tokens.signal))
        } else if widget.hovered == Some(part) {
            Some(egui::Stroke::new(1.5, tokens.strong))
        } else {
            None
        }
    };
    for e in &widget.ends {
        let hidden = at_center(e, geo) && e.depth <= 0.0;
        if hidden {
            continue;
        }
        let c = color(e.end);
        let at = e.offset * geo.axis_length();
        let pos = center + egui::vec2(at.x, at.y);
        if e.end.positive() && !at_center(e, geo) {
            painter.line_segment([center, pos], egui::Stroke::new(2.0, c));
        }
        if e.end.positive() {
            painter.circle_filled(pos, geo.end_radius, c);
            painter.text(
                pos,
                egui::Align2::CENTER_CENTER,
                letter(e.end),
                font.clone(),
                tokens.ground,
            );
        } else {
            painter.circle(
                pos,
                geo.end_radius,
                c.gamma_multiply(0.35),
                egui::Stroke::new(1.5, c),
            );
        }
        if let Some(stroke) = marked(Part::End(e.end)) {
            painter.circle_stroke(pos, geo.end_radius + 2.0, stroke);
        }
    }
    // The center: a circle in perspective, a square in orthographic.
    let fill = if widget.hovered == Some(Part::Center) {
        tokens.raised
    } else {
        tokens.panel.gamma_multiply(0.8)
    };
    let stroke = marked(Part::Center).unwrap_or(egui::Stroke::new(1.0, tokens.text));
    if widget.kind.is_ortho() {
        let square = egui::Rect::from_center_size(
            center,
            egui::vec2(geo.center_radius * 1.6, geo.center_radius * 1.6),
        );
        painter.rect(square, 1.0, fill, stroke, egui::StrokeKind::Middle);
    } else {
        painter.circle(center, geo.center_radius * 0.8, fill, stroke);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pane_view::project_ends;

    fn ends(kind: ViewKind, camera: &EditorCamera) -> [ProjectedEnd; 6] {
        project_ends(&ViewCamera::of(kind, camera))
    }

    #[test]
    fn hits_find_the_center_the_facing_end_and_the_end_under_the_pointer() {
        let geo = Geometry::default();
        let front = ends(ViewKind::Front, &EditorCamera::default());
        assert_eq!(hit(&front, Vec2::ZERO, &geo), Some(Part::Center));
        // +Z faces the viewer in the front view: the ring around the center clicks it.
        assert_eq!(
            hit(&front, Vec2::new(geo.center_radius + 2.0, 0.0), &geo),
            Some(Part::End(AxisEnd::PosZ))
        );
        let l = geo.axis_length();
        assert_eq!(
            hit(&front, Vec2::new(l, 0.0), &geo),
            Some(Part::End(AxisEnd::PosX))
        );
        assert_eq!(
            hit(&front, Vec2::new(-l, 0.0), &geo),
            Some(Part::End(AxisEnd::NegX))
        );
        assert_eq!(
            hit(&front, Vec2::new(0.0, -l), &geo),
            Some(Part::End(AxisEnd::PosY)),
            "up is +Y"
        );
        assert_eq!(hit(&front, Vec2::new(l * 0.7, l * 0.7), &geo), None, "background");
        assert_eq!(
            hit(&front, Vec2::new(geo.radius + 1.0, 0.0), &geo),
            None,
            "outside"
        );
    }

    #[test]
    fn the_front_end_wins_where_two_ends_overlap() {
        let geo = Geometry::default();
        let camera = EditorCamera::default();
        let e = ends(ViewKind::Perspective, &camera);
        for end in &e {
            if at_center(end, &geo) {
                continue;
            }
            let at = end.offset * geo.axis_length();
            let Some(Part::End(got)) = hit(&e, at, &geo) else {
                continue;
            };
            let winner = e.iter().find(|x| x.end == got).map(|x| x.depth);
            assert!(
                winner.is_some_and(|d| d >= end.depth),
                "{got:?} over {:?}",
                end.end
            );
        }
    }

    #[test]
    fn keyboard_order_visits_every_part_and_wraps() {
        let mut part = Part::Center;
        let mut seen = Vec::new();
        for _ in 0..Part::ORDER.len() {
            seen.push(part);
            part = part.step(1);
        }
        assert_eq!(part, Part::Center);
        assert_eq!(seen, Part::ORDER.to_vec());
        assert_eq!(Part::Center.step(-1), Part::End(AxisEnd::NegZ));
        assert_eq!(Part::Center.op(), ViewOp::ToggleProjection);
    }

    #[test]
    fn the_widget_sits_in_the_top_right_corner_and_skips_small_panes() {
        let geo = Geometry::default();
        let rect = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(400.0, 300.0));
        let center = center_in(rect, &geo);
        assert!(center.is_some_and(|c| c.x > 300.0 && c.y < 100.0));
        let small = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(100.0, 300.0));
        assert_eq!(center_in(small, &geo), None);
        let pos = end_pos(rect, ViewKind::Front, &EditorCamera::default(), AxisEnd::PosX);
        assert!(
            pos.zip(center)
                .is_some_and(|(p, c)| p.x > c.x && (p.y - c.y).abs() < 0.5)
        );
    }
}
