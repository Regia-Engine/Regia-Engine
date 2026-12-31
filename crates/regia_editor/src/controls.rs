// SPDX-License-Identifier: MPL-2.0
//! Styled editor controls drawn from the theme tokens (ADR-16115): [`regia_style::controls`] with
//! the palette of the active theme. Dialogs show errors and warnings in a [`banner`] instead of
//! loose colored text.
//!
//! Every color comes from the [`ThemeTokens`] that [`crate::theme::apply`] last gave the context,
//! so the controls follow the active look (Piercing Graphite, AMOLED Night, Paper, high contrast,
//! the built-in UI themes) and the contrast gate covers their text on fill pairs (see the tests).

use egui::{Color32, Response, RichText, Ui};
pub use regia_style::controls::{BANNER_TINT, BannerKind, ButtonColors, ButtonKind, ControlPalette};

use crate::theme::ThemeTokens;

impl From<&ThemeTokens> for ControlPalette {
    fn from(tokens: &ThemeTokens) -> Self {
        Self {
            signal: tokens.signal,
            on_signal: tokens.on_signal,
            panel: tokens.panel,
            text: tokens.text,
            muted: tokens.muted,
            idle: tokens.widgets.idle,
            button_text: tokens.widgets.button_text,
            warn: tokens.warn,
            error: tokens.error,
            error_text: tokens.accents.error_text,
            ok: tokens.accents.ok,
            control_radius: tokens.metrics.control_radius,
        }
    }
}

/// The control palette of the theme `ui` draws with.
pub(crate) fn ui_palette(ui: &Ui) -> ControlPalette {
    ControlPalette::from(&*crate::theme::ui_tokens(ui.ctx()))
}

/// The idle colors of a `kind` button under `tokens`.
#[must_use]
pub fn button_colors(kind: ButtonKind, tokens: &ThemeTokens) -> ButtonColors {
    regia_style::controls::button_colors(kind, &tokens.into())
}

/// An egui button for `kind` with `atoms` as its content (text, or an image and text), colored
/// from `tokens`. Add it with `ui.add(..)`.
pub fn styled_button<'a>(
    kind: ButtonKind,
    atoms: impl egui::IntoAtoms<'a>,
    tokens: &ThemeTokens,
) -> egui::Button<'a> {
    regia_style::controls::styled_button(kind, atoms, &tokens.into())
}

/// Adds a `kind` button labeled `text` and returns its response.
pub fn button(ui: &mut Ui, kind: ButtonKind, text: &str) -> Response {
    let palette = ui_palette(ui);
    regia_style::controls::button(ui, &palette, kind, text)
}

/// A button at least [`crate::brand_motion::MIN_TARGET_POINTS`] tall (or the style's interact
/// size, when that is taller). `Button::small` drops the interact-size floor, so callers add this
/// instead of `Ui::small_button`.
pub fn floor_button<'a>(ui: &Ui, atoms: impl egui::IntoAtoms<'a>) -> egui::Button<'a> {
    let height = ui
        .spacing()
        .interact_size
        .y
        .max(crate::brand_motion::MIN_TARGET_POINTS);
    egui::Button::new(atoms).min_size(egui::vec2(0.0, height))
}

/// A single-line [`egui::TextEdit`] at least [`crate::brand_motion::MIN_TARGET_POINTS`] tall (or
/// the style's interact size). `TextEdit::singleline` defaults its minimum size to zero and does
/// not read the interact size, so the height is set here.
pub fn floor_singleline<'t>(ui: &Ui, text: &'t mut dyn egui::TextBuffer) -> egui::TextEdit<'t> {
    let height = ui
        .spacing()
        .interact_size
        .y
        .max(crate::brand_motion::MIN_TARGET_POINTS);
    egui::TextEdit::singleline(text).min_size(egui::vec2(0.0, height))
}

/// [`floor_singleline`] for a `text_edit_singleline` call site (`ui.add(floor_text_line(ui, text))`).
pub fn floor_text_line<'t>(ui: &Ui, text: &'t mut dyn egui::TextBuffer) -> egui::TextEdit<'t> {
    floor_singleline(ui, text)
}

/// Glyph plus `text` for a [`crate::theme::Tone`] status, keeping the theme color at the call
/// site. The glyph is the same signal as [`crate::brand_motion::tone_text`].
#[must_use]
pub fn status_line(tone: crate::theme::Tone, text: impl AsRef<str>) -> String {
    let brand = match tone {
        crate::theme::Tone::Error => crate::brand_motion::Tone::Error,
        crate::theme::Tone::Warn => crate::brand_motion::Tone::Warn,
        crate::theme::Tone::Ok => crate::brand_motion::Tone::Ok,
    };
    crate::brand_motion::tone_text(brand, text.as_ref())
}

/// Adds a single-line text field editing `text` that shows `hint` while empty, sized to the
/// available width. The focus ring is the theme's (`theme::paint_focus_ring`,
/// `focus_visible::paint`).
pub fn text_field(ui: &mut Ui, text: &mut String, hint: &str) -> Response {
    let palette = ui_palette(ui);
    ui.add(
        floor_singleline(ui, text)
            .hint_text(RichText::new(hint).color(palette.muted))
            .desired_width(f32::INFINITY),
    )
}

/// The fill of a `kind` banner: the kind's color laid over the panel at [`BANNER_TINT`], so the
/// banner reads as a tinted panel rather than a solid block.
#[must_use]
pub fn banner_fill(kind: BannerKind, tokens: &ThemeTokens) -> Color32 {
    regia_style::controls::banner_fill(kind, &tokens.into())
}

/// Adds a full-width status banner: a tinted, outlined frame with the kind's icon and `text` in
/// the theme's text color. Dialogs show validation errors and warnings with it.
pub fn banner(ui: &mut Ui, kind: BannerKind, text: &str) -> Response {
    let palette = ui_palette(ui);
    regia_style::controls::banner(ui, &palette, kind, text)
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

    fn theme(name: &str) -> ThemeTokens {
        match crate::theme::builtin_editor_theme(name) {
            Ok((tokens, _)) => tokens,
            Err(err) => panic!("{name}: {err}"),
        }
    }

    #[test]
    fn every_button_kind_meets_text_contrast_in_every_theme() {
        for name in THEMES {
            let tokens = theme(name);
            for kind in ButtonKind::ALL {
                let c = button_colors(kind, &tokens);
                let ratio = contrast_ratio(c.text, c.backdrop);
                assert!(
                    ratio >= 4.5,
                    "{name} {} button text {:?} on {:?} = {ratio:.2}",
                    kind.name(),
                    c.text,
                    c.backdrop
                );
            }
        }
    }

    #[test]
    fn banner_text_meets_contrast_in_every_theme() {
        for name in THEMES {
            let tokens = theme(name);
            for kind in BannerKind::ALL {
                let fill = banner_fill(kind, &tokens);
                let ratio = contrast_ratio(tokens.text, fill);
                assert!(ratio >= 4.5, "{name} {kind:?} banner text = {ratio:.2}");
            }
        }
    }

    #[test]
    fn primary_uses_signal_and_danger_uses_error() {
        let tokens = theme("default");
        assert_eq!(
            button_colors(ButtonKind::Primary, &tokens).fill,
            Some(tokens.signal)
        );
        assert_eq!(
            button_colors(ButtonKind::Danger, &tokens).stroke,
            Some(tokens.error)
        );
        assert_eq!(button_colors(ButtonKind::Ghost, &tokens).fill, None);
    }

    #[test]
    fn the_brand_palette_is_the_editor_theme_in_every_mode() {
        for mode in crate::design_tokens::builtin_brand_tokens().mode_names() {
            let editor = ControlPalette::from(&crate::design_tokens::resolve_brand_mode(&mode));
            match ControlPalette::brand(&mode) {
                Ok(brand) => assert_eq!(brand, editor, "{mode}"),
                Err(err) => panic!("{mode}: {err}"),
            }
        }
    }
}
