// SPDX-License-Identifier: MPL-2.0
//! Paints the presenter: the target outline, the agent pointer with its click pulse, the empty
//! corner region, and the caption card with the step list and the pacing controls.
//!
//! The outline is drawn on the target's own layer so it sits with the control (inside a panel's
//! edge, outside a control's), the pointer on the tooltip layer above everything, and the card
//! as a foreground area anchored to the bottom centre of the screen, above a corner region it would
//! cover.

use egui::{
    Align2, Area, Color32, Context, CornerRadius, Frame, Id, LayerId, Order, Rect, RichText, Shape, Stroke,
    StrokeKind, Vec2, vec2,
};

use crate::registry::TargetKind;
use crate::stage::{SPEED_RANGE, View};

/// Outline width of the highlighted target in points.
const HIGHLIGHT_STROKE_WIDTH: f32 = 2.5;
/// Corner radius of the outline in points.
const HIGHLIGHT_RADIUS: u8 = 4;
/// Height of the pointer arrow in points.
const POINTER_SIZE: f32 = 18.0;
/// Gap between the card and the bottom of the screen in points.
const CARD_MARGIN: f32 = 24.0;
/// Text size of the key display in points.
const KEYS_SIZE: f32 = 22.0;
/// Gap between the key display and the caption card in points.
const KEYS_GAP: f32 = 8.0;
/// Width of the caption card in points.
const CARD_WIDTH: f32 = 420.0;
/// Room for the card's frame on each side of [`CARD_WIDTH`] in points.
const CARD_PADDING: f32 = 12.0;
/// Step list rows shown on the card.
const STEPS_SHOWN: usize = 5;

/// A control on the card the user pressed this frame.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Action {
    /// Pause (`true`) or resume (`false`).
    Pause(bool),
    /// Single step.
    Step,
    /// New speed factor.
    Speed(f32),
    /// Turn the presenter off.
    Stop,
}

/// Paints `view`; answers the card control pressed, if any.
pub(crate) fn paint(ctx: &Context, view: &View) -> Option<Action> {
    let accent = ctx.global_style().visuals.selection.bg_fill;
    if let Some(target) = view.highlight {
        let kind = match target.kind {
            TargetKind::Panel => StrokeKind::Inside,
            TargetKind::Control => StrokeKind::Outside,
        };
        ctx.layer_painter(target.layer).rect_stroke(
            target.rect,
            CornerRadius::same(HIGHLIGHT_RADIUS),
            Stroke::new(HIGHLIGHT_STROKE_WIDTH, accent),
            kind,
        );
    }
    if let Some(corner) = view.corner {
        let visuals = &ctx.global_style().visuals;
        ctx.layer_painter(LayerId::new(Order::Foreground, Id::new("regia_presenter.corner")))
            .rect(
                corner,
                CornerRadius::same(HIGHLIGHT_RADIUS),
                visuals.extreme_bg_color.to_opaque(),
                visuals.window_stroke,
                StrokeKind::Inside,
            );
    }
    if let Some(at) = view.pointer {
        let painter = ctx.layer_painter(LayerId::new(Order::Tooltip, Id::new("regia_presenter.pointer")));
        if let Some((radius, alpha)) = view.pulse {
            painter.circle_stroke(at, radius, Stroke::new(2.0, accent.gamma_multiply(alpha)));
        }
        // An arrow whose tip is the pointer position.
        let s = POINTER_SIZE;
        let arrow = vec![
            at,
            at + vec2(0.0, s),
            at + vec2(s * 0.28, s * 0.75),
            at + vec2(s * 0.62, s * 0.72),
        ];
        painter.add(Shape::convex_polygon(
            arrow,
            Color32::WHITE,
            Stroke::new(1.5, Color32::BLACK),
        ));
    }
    card(ctx, view)
}

/// How far above the bottom of the screen the card sits: clear of a corner region in a bottom
/// corner that is wide enough to reach under it.
fn card_lift(screen: Rect, corner: Option<Rect>) -> f32 {
    match corner {
        Some(corner)
            if corner.center().y > screen.center().y
                && corner.left() < screen.center().x + CARD_WIDTH / 2.0 + CARD_PADDING
                && corner.right() > screen.center().x - CARD_WIDTH / 2.0 - CARD_PADDING =>
        {
            screen.bottom() - corner.top() + KEYS_GAP
        }
        _ => CARD_MARGIN,
    }
}

/// The bottom stack: the keys, and under them the caption card.
fn card(ctx: &Context, view: &View) -> Option<Action> {
    let mut action = None;
    if view.keys.is_none() && !view.overlay.captions {
        return None;
    }
    Area::new(Id::new("regia_presenter.card"))
        .order(Order::Foreground)
        .anchor(
            Align2::CENTER_BOTTOM,
            Vec2::new(0.0, -card_lift(ctx.content_rect(), view.corner)),
        )
        .show(ctx, |ui| {
            if let Some(chord) = &view.keys {
                keys(ui, chord);
            }
            if !view.overlay.captions {
                return;
            }
            Frame::popup(ui.style()).show(ui, |ui| {
                ui.set_width(CARD_WIDTH);
                match &view.caption {
                    Some(caption) => {
                        ui.label(RichText::new(caption.line()).strong());
                        if let Some(why) = &caption.why {
                            ui.label(RichText::new(format!("Why: {why}")).weak());
                        }
                    }
                    None => {
                        ui.label(RichText::new("Waiting for the agent").weak());
                    }
                }
                if !view.overlay.controls {
                    return;
                }
                let shown = view.steps.len().saturating_sub(STEPS_SHOWN);
                if view.steps.len() > 1 {
                    ui.separator();
                    for record in &view.steps[shown..] {
                        let mark = if record.done { "done" } else { "now" };
                        ui.label(RichText::new(format!("{mark}  {}", record.caption.line())).small());
                    }
                }
                ui.separator();
                ui.horizontal(|ui| {
                    let pause_label = if view.paused { "Resume" } else { "Pause" };
                    if ui.button(pause_label).clicked() {
                        action = Some(Action::Pause(!view.paused));
                    }
                    if ui.button("Step").clicked() {
                        action = Some(Action::Step);
                    }
                    let mut speed = view.speed;
                    let slider = egui::Slider::new(&mut speed, SPEED_RANGE).text("Speed");
                    if ui.add(slider).changed() {
                        action = Some(Action::Speed(speed));
                    }
                    if ui.button("Stop").clicked() {
                        action = Some(Action::Stop);
                    }
                });
            });
        });
    action
}

/// The key display: the chord in one frame, centred over the card.
fn keys(ui: &mut egui::Ui, chord: &str) {
    ui.vertical_centered(|ui| {
        Frame::popup(ui.style()).show(ui, |ui| {
            ui.label(RichText::new(chord).monospace().size(KEYS_SIZE).strong());
        });
    });
    ui.add_space(KEYS_GAP);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stage::{Corner, CornerPlace};
    use egui::pos2;

    #[test]
    fn the_card_stays_clear_of_the_corner_region() {
        let wide = Rect::from_min_size(pos2(0.0, 0.0), vec2(1280.0, 720.0));
        let tall = Rect::from_min_size(pos2(0.0, 0.0), vec2(540.0, 960.0));
        let lift = |screen: Rect, at, percent| card_lift(screen, Some(Corner { at, percent }.rect(screen)));
        assert_eq!(card_lift(wide, None), CARD_MARGIN);
        assert_eq!(lift(wide, CornerPlace::BottomRight, 25), CARD_MARGIN);
        assert_eq!(lift(tall, CornerPlace::TopLeft, 25), CARD_MARGIN);
        for (screen, percent) in [(wide, 40), (tall, 25)] {
            for at in [CornerPlace::BottomLeft, CornerPlace::BottomRight] {
                let corner = Corner { at, percent }.rect(screen);
                assert!(screen.contains_rect(corner));
                assert!(screen.bottom() - lift(screen, at, percent) < corner.top());
            }
        }
    }
}
