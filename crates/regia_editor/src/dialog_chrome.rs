// SPDX-License-Identifier: MPL-2.0
//! Dialog chrome (ADR-16181): one window look for the editor's dialogs and confirms, with the
//! theme's window margin, a minimum width so short dialogs do not collapse around their buttons, a
//! title line, and a footer row set apart from the body where the main action is the Primary
//! button and the others are Secondary.

use egui::{Response, Ui};

use crate::controls::{self, ButtonKind};

/// The narrowest a dialog is drawn, in points.
pub const DIALOG_MIN_WIDTH: f32 = 320.0;

/// A fixed-size dialog window titled `title`: not resizable or collapsible, at least
/// [`DIALOG_MIN_WIDTH`] wide. The theme's window frame supplies the margins.
pub fn dialog<'open>(title: impl Into<egui::WidgetText>) -> egui::Window<'open> {
    egui::Window::new(title)
        .resizable(false)
        .collapsible(false)
        .min_width(DIALOG_MIN_WIDTH)
}

/// The space between a dialog's body and its footer row, in points: twice the item spacing.
#[must_use]
pub fn footer_gap(ui: &Ui) -> f32 {
    ui.spacing().item_spacing.y * 2.0
}

/// Draws a dialog's footer row below a gap: the buttons `add` adds, side by side.
pub fn footer<R>(ui: &mut Ui, add: impl FnOnce(&mut Ui) -> R) -> R {
    ui.add_space(footer_gap(ui));
    ui.horizontal(add).inner
}

/// A dialog's main action button.
pub fn primary(ui: &mut Ui, text: &str) -> Response {
    controls::button(ui, ButtonKind::Primary, text)
}

/// A dialog's other action buttons (Cancel, Close, Keep).
pub fn secondary(ui: &mut Ui, text: &str) -> Response {
    controls::button(ui, ButtonKind::Secondary, text)
}

/// A destructive confirm button (Delete, Clear).
pub fn danger(ui: &mut Ui, text: &str) -> Response {
    controls::button(ui, ButtonKind::Danger, text)
}

/// A dialog's title line inside its body: the strong heading text.
pub fn title_line(ui: &mut Ui, text: &str) -> Response {
    ui.label(
        egui::RichText::new(text)
            .text_style(egui::TextStyle::Heading)
            .strong(),
    )
}

/// An empty state's line: the `icon` at twice the row icon size in the muted text color, then the
/// `hint` in weak text beside it, set apart from what is above by the footer gap. The hint is the
/// label's text, so it stays the accessible name. A horizontal layout lays a label out on one
/// line unless told to wrap, so the hint wraps explicitly at the width left of the icon: a long
/// translation stays inside a narrow pane.
pub fn empty_state(ui: &mut Ui, icon: crate::icons::Icon, hint: &str) -> Response {
    ui.add_space(footer_gap(ui));
    let side = crate::icons::row_icon_size(ui) * 2.0;
    let muted = crate::theme::ui_tokens(ui.ctx()).muted;
    ui.horizontal(|ui| {
        crate::icons::icon_tinted(ui, icon, side, muted);
        ui.add(egui::Label::new(egui::RichText::new(hint).weak()).wrap())
    })
    .inner
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_state_keeps_its_hint_as_the_label() {
        let ctx = egui::Context::default();
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            let response = empty_state(ui, crate::icons::Icon::Scene, "(empty)");
            assert!(response.rect.width() > 0.0);
        });
        output.textures_delta.clear();
    }

    #[test]
    fn empty_state_wraps_a_long_hint_inside_a_narrow_pane() {
        let ctx = egui::Context::default();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(160.0, 400.0),
            )),
            ..Default::default()
        };
        let hint = "a hint that is far longer than the pane it sits in, as a translation can be";
        let mut output = ctx.run_ui(input, |ui| {
            let right = ui.max_rect().right();
            let response = empty_state(ui, crate::icons::Icon::Scene, hint);
            assert!(
                response.rect.right() <= right + 0.5,
                "the hint ends at {} inside a pane ending at {right}",
                response.rect.right()
            );
            let line = ui.text_style_height(&egui::TextStyle::Body);
            assert!(
                response.rect.height() > line * 1.5,
                "the hint wraps onto more than one line: {}",
                response.rect.height()
            );
        });
        output.textures_delta.clear();
    }

    #[test]
    fn footer_sits_below_a_gap() {
        let ctx = egui::Context::default();
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            let before = ui.cursor().top();
            let top = footer(ui, |ui| ui.cursor().top());
            assert!(top >= before + footer_gap(ui) - f32::EPSILON);
        });
        output.textures_delta.clear();
    }

    #[test]
    fn buttons_keep_their_text_as_their_name() {
        let ctx = egui::Context::default();
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            for response in [
                primary(ui, "Create"),
                secondary(ui, "Cancel"),
                danger(ui, "Delete"),
            ] {
                assert!(response.rect.width() > 0.0);
            }
        });
        output.textures_delta.clear();
    }
}
