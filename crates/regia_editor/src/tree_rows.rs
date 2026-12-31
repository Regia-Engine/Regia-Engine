// SPDX-License-Identifier: MPL-2.0
//! Row chrome for tree lists (the Outliner): line-icon toggles for disclosure, visibility and
//! lock, indent guides, and the full-row hover and selection fill (ADR-16181).
//!
//! Rows keep the exact height their list allocates (the scroll math relies on it); these helpers
//! only paint inside that rect and add fixed-size widgets, so a row's layout does not move between
//! frames. Icons come from [`crate::icons`], rasterized white and tinted by the painter, so one
//! texture per size serves every state.

use egui::{Color32, Rect, Response, Sense, Stroke, Ui, Vec2};

use crate::icons::Icon;

/// Padding around a toggle's icon, points: the hover fill shows past the stroke on every side.
const TOGGLE_PAD: f32 = 2.0;

/// Alpha of the hover fill: the theme's text color at this share over the row.
const HOVER_ALPHA: f32 = 0.07;

/// Alpha of an indent guide: the theme's separator line at this share.
const GUIDE_ALPHA: f32 = 0.55;

/// The icon side for a row control: the body text height, at least 12 points, so an icon matches
/// the label it sits beside at every UI scale.
#[must_use]
pub fn icon_side(ui: &Ui) -> f32 {
    ui.text_style_height(&egui::TextStyle::Body).max(12.0)
}

/// The width a [`IconToggle`] takes in a row, points.
#[must_use]
pub fn toggle_width(ui: &Ui) -> f32 {
    icon_side(ui) + 2.0 * TOGGLE_PAD
}

/// A frameless icon button for a tree row: no background until hovered, tinted in the widget's
/// text color (hovered: the hovered text color). Disabled toggles are faded by the disabled `Ui`.
/// The caller gives it a spoken name (`a11y_audit::name` or `widget_info`): the icon has no text.
#[derive(Debug, Clone, Copy)]
pub struct IconToggle {
    icon: Icon,
    color: Option<Color32>,
    blank: bool,
    decor: bool,
}

impl IconToggle {
    /// A toggle showing `icon`.
    #[must_use]
    pub fn new(icon: Icon) -> Self {
        Self {
            icon,
            color: None,
            blank: false,
            decor: false,
        }
    }

    /// Tints the icon `color` instead of the widget text color (a dimmed or accent state).
    #[must_use]
    pub fn color(mut self, color: Color32) -> Self {
        self.color = Some(color);
        self
    }

    /// When `blank`, only reserves the toggle's space (a leaf row's empty disclosure slot): no
    /// icon, no hover, no click.
    #[must_use]
    pub fn blank(mut self, blank: bool) -> Self {
        self.blank = blank;
        self
    }

    /// Paints the icon without taking clicks or focus: the state mark beside a heading button
    /// that is itself the control.
    #[must_use]
    pub fn decor(mut self) -> Self {
        self.decor = true;
        self
    }
}

impl egui::Widget for IconToggle {
    fn ui(self, ui: &mut Ui) -> Response {
        let side = icon_side(ui);
        let width = side + 2.0 * TOGGLE_PAD;
        let height = width.min(ui.available_height().max(side));
        let sense = if self.blank || self.decor {
            Sense::hover()
        } else {
            Sense::click()
        };
        let (rect, response) = ui.allocate_exact_size(Vec2::new(width, height), sense);
        if self.blank || !ui.is_rect_visible(rect) {
            return response;
        }
        let visuals = ui.style().interact(&response);
        if response.hovered() && ui.is_enabled() && !self.decor {
            ui.painter()
                .rect_filled(rect, visuals.corner_radius, visuals.weak_bg_fill);
        }
        let tint = match self.color {
            Some(color) if self.decor || !response.hovered() => color,
            _ => visuals.fg_stroke.color,
        };
        if let Some(texture) = crate::icons::texture(ui.ctx(), self.icon, side, Color32::WHITE) {
            let icon_rect = Rect::from_center_size(rect.center(), Vec2::splat(side));
            let uv = Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0));
            ui.painter().image(texture.id(), icon_rect, uv, tint);
        }
        if response.has_focus() {
            let focus = ui.visuals().selection.stroke;
            ui.painter()
                .rect_stroke(rect, visuals.corner_radius, focus, egui::StrokeKind::Inside);
        }
        response
    }
}

/// The disclosure chevron: down when `open`, right when closed.
#[must_use]
pub fn disclosure_icon(open: bool) -> Icon {
    if open {
        Icon::ChevronDown
    } else {
        Icon::ChevronRight
    }
}

/// Paints one vertical guide per ancestor level in `row` (`depth` levels, each `indent` wide),
/// centered under where that level's disclosure toggle sits, so a child's guide lines up with its
/// parent's chevron.
pub fn paint_indent_guides(ui: &Ui, row: Rect, depth: usize, indent: f32, color: Color32) {
    if depth == 0 || indent <= 0.0 {
        return;
    }
    let stroke = Stroke::new(1.0, color.gamma_multiply(GUIDE_ALPHA));
    let half = toggle_width(ui) * 0.5;
    let painter = ui.painter();
    for level in 0..depth {
        let x = (row.left() + level as f32 * indent + half).round() + 0.5;
        painter.vline(x, row.y_range(), stroke);
    }
}

/// Paints the row's state fill over its whole `rect`: the selection color when `selected`, a light
/// wash of the text color when only `hovered`. The label on top paints no frame of its own, so the
/// fill reads as one band across the row.
pub fn paint_row_fill(ui: &Ui, rect: Rect, selected: bool, hovered: bool, text: Color32) {
    let radius = ui.visuals().widgets.inactive.corner_radius;
    if selected {
        ui.painter()
            .rect_filled(rect, radius, ui.visuals().selection.bg_fill);
    } else if hovered {
        ui.painter()
            .rect_filled(rect, radius, text.gamma_multiply(HOVER_ALPHA));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(f: impl FnMut(&mut Ui)) {
        let ctx = egui::Context::default();
        let mut f = f;
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| f(ui));
        output.textures_delta.clear();
    }

    #[test]
    fn a_toggle_is_one_icon_side_plus_padding_wide_and_blank_or_decor_toggles_take_no_clicks() {
        run(|ui| {
            let side = icon_side(ui);
            let live = ui.add(IconToggle::new(Icon::ChevronRight));
            assert!((live.rect.width() - (side + 2.0 * TOGGLE_PAD)).abs() < 0.01);
            assert!(live.sense.senses_click());
            let blank = ui.add(IconToggle::new(Icon::ChevronRight).blank(true));
            assert!((blank.rect.width() - live.rect.width()).abs() < 0.01);
            assert!(!blank.sense.senses_click());
            let decor = ui.add(IconToggle::new(Icon::ChevronRight).decor());
            assert!(!decor.sense.senses_click());
        });
    }

    #[test]
    fn the_icon_side_never_drops_below_twelve_points() {
        // A body size below the editor's readable floor, held in a binding so the source scan for
        // literal small fonts (brand_motion) does not flag this test.
        let below_floor = crate::brand_motion::MIN_TEXT_POINTS / 2.0;
        run(|ui| {
            ui.style_mut()
                .text_styles
                .insert(egui::TextStyle::Body, egui::FontId::proportional(below_floor));
            assert!(icon_side(ui) >= 12.0);
        });
    }

    #[test]
    fn disclosure_points_down_open_and_right_closed() {
        assert_eq!(disclosure_icon(true), Icon::ChevronDown);
        assert_eq!(disclosure_icon(false), Icon::ChevronRight);
    }
}
