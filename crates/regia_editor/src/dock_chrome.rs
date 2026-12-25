// SPDX-License-Identifier: MPL-2.0
//! Dock tab chrome from the theme tokens (ADR-16180): the tab strip sits on the `well` color,
//! inactive tabs blend into it with quiet text, the active tab joins its panel body and carries a
//! thin `signal` indicator along its top edge, hovered tabs take the widget hover fill, keyboard
//! focus is outlined in `signal`, and the close cross is drawn in the quiet text color until the
//! pointer is on it.
//!
//! The close cross stays visible on every closeable tab instead of appearing on hover: the dock
//! sizes a tab from whether it shows a close button before the pointer position is known, so a
//! hover-only cross would make tab widths jump as the pointer crosses the strip.

use egui::{Color32, CornerRadius, Rect};

use crate::theme::ThemeTokens;

/// The smallest text contrast the tab labels keep (WCAG AA for normal text).
const TEXT_CONTRAST: f32 = 4.5;

/// Height of the active tab's indicator line, in points.
pub const INDICATOR_HEIGHT: f32 = 2.0;

/// `preferred` when it reads on `backdrop` at [`TEXT_CONTRAST`], otherwise whichever of `text`
/// and `strong` reads better there.
fn readable(preferred: Color32, tokens: &ThemeTokens, backdrop: Color32) -> Color32 {
    use crate::a11y_audit::contrast_ratio;
    if contrast_ratio(preferred, backdrop) >= TEXT_CONTRAST {
        return preferred;
    }
    if contrast_ratio(tokens.text, backdrop) >= contrast_ratio(tokens.strong, backdrop) {
        tokens.text
    } else {
        tokens.strong
    }
}

/// Restyles `dock` (from [`crate::theme::dock_style`]) with the tokens' tab chrome. The tab body
/// keeps its fill, margin and stroke, so panel contents look the same.
pub fn apply(dock: &mut egui_dock::Style, tokens: &ThemeTokens) {
    let radius = tokens.metrics.control_radius;
    let top = CornerRadius {
        nw: radius,
        ne: radius,
        sw: 0,
        se: 0,
    };
    let bar = tokens.well;
    let body = dock.tab.tab_body.bg_fill;

    dock.tab_bar.bg_fill = bar;
    dock.tab_bar.hline_color = tokens.line;
    dock.tab_bar.corner_radius = top;

    let active = egui_dock::TabInteractionStyle {
        outline_color: tokens.line,
        corner_radius: top,
        bg_fill: body,
        text_color: readable(tokens.text, tokens, body),
    };
    let inactive = egui_dock::TabInteractionStyle {
        outline_color: bar,
        bg_fill: bar,
        text_color: readable(tokens.muted, tokens, bar),
        ..active.clone()
    };
    let hover_fill = tokens.widgets.hover;
    let hovered = egui_dock::TabInteractionStyle {
        outline_color: tokens.widgets.hover_line,
        bg_fill: hover_fill,
        text_color: readable(tokens.widgets.hover_text, tokens, hover_fill),
        ..active.clone()
    };
    let focused = egui_dock::TabInteractionStyle {
        text_color: readable(tokens.strong, tokens, body),
        ..active.clone()
    };
    let with_focus = |state: &egui_dock::TabInteractionStyle| egui_dock::TabInteractionStyle {
        outline_color: tokens.signal,
        ..state.clone()
    };
    dock.tab.active_with_kb_focus = with_focus(&active);
    dock.tab.inactive_with_kb_focus = with_focus(&inactive);
    dock.tab.focused_with_kb_focus = with_focus(&focused);
    dock.tab.active = active;
    dock.tab.inactive = inactive;
    dock.tab.hovered = hovered;
    dock.tab.focused = focused;
    // The painted indicator replaces the dock's underline below the active title.
    dock.tab.hline_below_active_tab_name = false;

    dock.buttons.close_tab_color = tokens.muted;
    dock.buttons.close_tab_active_color = tokens.widgets.hover_text;
    dock.buttons.close_tab_bg_fill = hover_fill;
    dock.buttons.close_all_tabs_color = tokens.muted;
    dock.buttons.close_all_tabs_active_color = tokens.widgets.hover_text;
    dock.buttons.close_all_tabs_bg_fill = hover_fill;
    dock.buttons.add_tab_color = tokens.muted;
    dock.buttons.add_tab_active_color = tokens.widgets.hover_text;
    dock.buttons.add_tab_bg_fill = hover_fill;
    dock.buttons.add_tab_border_color = bar;

    dock.separator.color_idle = tokens.line;
    dock.separator.color_hovered = tokens.signal;
    dock.separator.color_dragged = tokens.signal;
}

/// The indicator strip along the top edge of a tab drawn at `tab`, inset by the tab's corner
/// radius so it follows the rounded corners.
#[must_use]
pub fn indicator_rect(tab: Rect, tokens: &ThemeTokens) -> Rect {
    let inset = f32::from(tokens.metrics.control_radius).min(tab.width() / 4.0);
    Rect::from_min_max(
        egui::pos2(tab.left() + inset, tab.top()),
        egui::pos2(
            tab.right() - inset,
            tab.top() + INDICATOR_HEIGHT.min(tab.height()),
        ),
    )
}

/// Paints the active-tab indicator over the tab button `response` drew.
pub fn paint_indicator(response: &egui::Response) {
    let tokens = crate::theme::ui_tokens(&response.ctx);
    let strip = indicator_rect(response.rect, &tokens);
    let painter = response
        .ctx
        .layer_painter(response.layer_id)
        .with_clip_rect(response.rect);
    painter.rect_filled(strip, CornerRadius::same(1), tokens.signal);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::a11y_audit::contrast_ratio;

    const THEMES: [&str; 6] = [
        "default",
        "amoled-night",
        "paper",
        "high-contrast",
        "regia-dark",
        "regia-light",
    ];

    fn dock_for(name: &str) -> (ThemeTokens, egui_dock::Style) {
        let tokens = match crate::theme::builtin_editor_theme(name) {
            Ok((tokens, _)) => tokens,
            Err(err) => panic!("{name}: {err}"),
        };
        let ctx = egui::Context::default();
        crate::theme::apply(&ctx, &tokens);
        let mut dock = crate::theme::dock_style(&ctx.global_style());
        apply(&mut dock, &tokens);
        (tokens, dock)
    }

    #[test]
    fn every_tab_state_meets_text_contrast_in_every_theme() {
        for name in THEMES {
            let (_, dock) = dock_for(name);
            let t = &dock.tab;
            for (state, style) in [
                ("active", &t.active),
                ("inactive", &t.inactive),
                ("hovered", &t.hovered),
                ("focused", &t.focused),
                ("active kb", &t.active_with_kb_focus),
                ("inactive kb", &t.inactive_with_kb_focus),
                ("focused kb", &t.focused_with_kb_focus),
            ] {
                let ratio = contrast_ratio(style.text_color, style.bg_fill);
                assert!(
                    ratio >= TEXT_CONTRAST,
                    "{name} {state} tab text {:?} on {:?} = {ratio:.2}",
                    style.text_color,
                    style.bg_fill
                );
            }
        }
    }

    #[test]
    fn the_active_tab_joins_its_body_and_inactive_tabs_join_the_strip() {
        for name in THEMES {
            let (tokens, dock) = dock_for(name);
            assert_eq!(dock.tab.active.bg_fill, dock.tab.tab_body.bg_fill, "{name}");
            assert_eq!(dock.tab.inactive.bg_fill, dock.tab_bar.bg_fill, "{name}");
            assert_eq!(dock.tab_bar.bg_fill, tokens.well, "{name}");
            assert!(!dock.tab.hline_below_active_tab_name, "{name}");
            assert_eq!(
                dock.tab.active_with_kb_focus.outline_color, tokens.signal,
                "{name}"
            );
        }
    }

    #[test]
    fn the_indicator_sits_on_the_top_edge_inside_the_corners() {
        let (tokens, _) = dock_for("default");
        let tab = Rect::from_min_size(egui::pos2(10.0, 20.0), egui::vec2(80.0, 24.0));
        let strip = indicator_rect(tab, &tokens);
        assert_eq!(strip.top(), tab.top());
        assert!((strip.height() - INDICATOR_HEIGHT).abs() < f32::EPSILON);
        assert!(strip.left() >= tab.left() && strip.right() <= tab.right());
        assert!(tab.contains_rect(strip));
    }
}
