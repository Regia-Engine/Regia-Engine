// SPDX-License-Identifier: MPL-2.0
//! Where the operating system's input-method candidate window sits (ADR-13934).
//!
//! A text field reports two rectangles: the whole field, and the thin caret. The candidate
//! window belongs on the caret, so a composition is offered at the insertion point. A caret
//! with no height (the field has not placed one) falls back to the field rectangle.

use egui::output::IMEOutput;

/// The rectangle, in points, that the candidate window should cover.
///
/// The caret rectangle is the insertion point. A caret that was never placed has no height, and
/// the window then covers the whole field.
#[must_use]
pub fn candidate_rect(ime: &IMEOutput) -> egui::Rect {
    let caret = ime.cursor_rect;
    if caret.height() > 0.0 { caret } else { ime.rect }
}

/// `candidate_rect` in physical pixels, at least one pixel on each side, so a thin caret is
/// still a place the platform can anchor a window on.
#[must_use]
pub fn candidate_rect_px(ime: &IMEOutput, pixels_per_point: f32) -> [f32; 4] {
    let rect = pixels_per_point * candidate_rect(ime);
    [
        rect.min.x,
        rect.min.y,
        rect.width().max(1.0),
        rect.height().max(1.0),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ime(field: egui::Rect, caret: egui::Rect) -> IMEOutput {
        IMEOutput {
            purpose: egui::IMEPurpose::Normal,
            rect: field,
            cursor_rect: caret,
            should_interrupt_composition: false,
        }
    }

    /// The candidate window sits on the thin caret, scaled into physical pixels.
    #[test]
    fn a11_ime_candidate_window_uses_the_caret_rect() {
        let field = egui::Rect::from_min_max(egui::pos2(10.0, 20.0), egui::pos2(210.0, 44.0));
        let caret = egui::Rect::from_min_max(egui::pos2(48.0, 22.0), egui::pos2(49.0, 40.0));
        let output = ime(field, caret);
        assert_eq!(
            candidate_rect(&output),
            caret,
            "the window covers the caret, not the field"
        );
        assert_eq!(candidate_rect_px(&output, 2.0), [96.0, 44.0, 2.0, 36.0]);
    }

    /// A caret that was never placed (no height) leaves the window on the field.
    #[test]
    fn a11_ime_candidate_window_uses_the_field_when_the_caret_has_no_height() {
        let field = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(80.0, 24.0));
        let caret = egui::Rect::from_min_max(egui::pos2(4.0, 8.0), egui::pos2(5.0, 8.0));
        assert_eq!(candidate_rect(&ime(field, caret)), field);
    }
}
