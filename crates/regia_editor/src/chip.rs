// SPDX-License-Identifier: MPL-2.0
//! Filter chips (ADR-16180): small pill-shaped toggles for filter rows, with an optional leading
//! icon. An unselected chip is an outline on the panel with quiet text; a selected chip takes a
//! light `signal` tint and a `signal` outline. Text colors fall back to the theme's text color
//! wherever the preferred one would read below 4.5:1, so the contrast gate holds in every theme.

use egui::{Color32, CornerRadius, Response, RichText, Ui};

use crate::theme::ThemeTokens;

/// How far a selected chip's fill moves from the panel color toward `signal`.
pub const SELECTED_TINT: f32 = 0.18;

const TEXT_CONTRAST: f32 = 4.5;

/// The colors a chip draws with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChipColors {
    /// The fill behind the text (the panel color for an unselected chip).
    pub fill: Color32,
    /// The outline.
    pub stroke: Color32,
    /// The text color.
    pub text: Color32,
}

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

/// The colors of a chip, selected or not, under `tokens`.
#[must_use]
pub fn chip_colors(selected: bool, tokens: &ThemeTokens) -> ChipColors {
    if selected {
        let fill = tokens.panel.lerp_to_gamma(tokens.signal, SELECTED_TINT);
        ChipColors {
            fill,
            stroke: tokens.signal,
            text: readable(tokens.text, tokens, fill),
        }
    } else {
        ChipColors {
            fill: tokens.panel,
            stroke: tokens.line,
            text: readable(tokens.muted, tokens, tokens.panel),
        }
    }
}

/// Adds a chip showing `text` (and `icon` tinted `icon_color` before it), selected or not. Its
/// accessible role is a selectable label named `text`, with its selected state.
pub fn chip(
    ui: &mut Ui,
    selected: bool,
    icon: Option<(crate::icons::Icon, Color32)>,
    text: &str,
) -> Response {
    let tokens = crate::theme::ui_tokens(ui.ctx());
    let colors = chip_colors(selected, &tokens);
    let height = ui.spacing().interact_size.y.max(tokens.metrics.target_compact) - 4.0;
    let radius = (height / 2.0).round().clamp(0.0, 255.0) as u8;
    let size = crate::icons::row_icon_size(ui);
    let image = icon.and_then(|(icon, color)| crate::icons::image(ui.ctx(), icon, size, color));
    let label = RichText::new(text).color(colors.text);
    let button = match image {
        Some(image) => egui::Button::new((image, label)),
        None => egui::Button::new(label),
    }
    .fill(colors.fill)
    .stroke(egui::Stroke::new(1.0, colors.stroke))
    .corner_radius(CornerRadius::same(radius))
    .min_size(egui::vec2(height, height));
    let response = ui.add(button);
    response.widget_info(|| {
        egui::WidgetInfo::selected(egui::WidgetType::SelectableLabel, ui.is_enabled(), selected, text)
    });
    response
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

    #[test]
    fn chip_text_meets_contrast_in_every_theme() {
        for name in THEMES {
            let tokens = match crate::theme::builtin_editor_theme(name) {
                Ok((tokens, _)) => tokens,
                Err(err) => panic!("{name}: {err}"),
            };
            for selected in [false, true] {
                let c = chip_colors(selected, &tokens);
                let ratio = contrast_ratio(c.text, c.fill);
                assert!(
                    ratio >= TEXT_CONTRAST,
                    "{name} chip (selected {selected}) text {:?} on {:?} = {ratio:.2}",
                    c.text,
                    c.fill
                );
            }
            assert_ne!(chip_colors(true, &tokens), chip_colors(false, &tokens), "{name}");
        }
    }
}
