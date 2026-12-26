// SPDX-License-Identifier: MPL-2.0
//! Styled editor controls drawn from the theme tokens (ADR-16115): the four button kinds
//! (primary, secondary, ghost, danger), a text field with a placeholder, and the status banner
//! that dialogs use for errors and warnings instead of loose colored text.
//!
//! Every color comes from the [`ThemeTokens`] that [`crate::theme::apply`] last gave the context,
//! so the controls follow the active look (Piercing Graphite, AMOLED Night, Paper, high contrast,
//! the built-in UI themes) and the contrast gate covers their text on fill pairs (see the tests).

use egui::{Color32, Response, RichText, Ui};

use crate::theme::ThemeTokens;

/// The role of a button, which picks its fill, text and outline colors.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ButtonKind {
    /// The one main action of a screen or dialog: Signal fill with `on_signal` text.
    Primary,
    /// An ordinary action: the theme's idle control fill and button text.
    Secondary,
    /// A low-weight action in a toolbar or list row: no fill or outline until hovered.
    Ghost,
    /// An action that deletes or discards: error-colored text and outline on the idle fill.
    Danger,
}

impl ButtonKind {
    /// Every kind, in declaration order.
    pub const ALL: [Self; 4] = [Self::Primary, Self::Secondary, Self::Ghost, Self::Danger];

    /// The kind's lowercase name (`primary`, `secondary`, `ghost`, `danger`).
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Primary => "primary",
            Self::Secondary => "secondary",
            Self::Ghost => "ghost",
            Self::Danger => "danger",
        }
    }
}

/// The colors a button of one kind draws with when idle under one theme.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ButtonColors {
    /// Fill behind the label (`None`: the egui widget fill, or none for a ghost button).
    pub fill: Option<Color32>,
    /// The label and icon color.
    pub text: Color32,
    /// Outline color (`None`: the theme's control outline).
    pub stroke: Option<Color32>,
    /// The color the label sits on, for contrast checks: `fill`, or the panel behind a ghost
    /// button.
    pub backdrop: Color32,
}

/// The idle colors of a `kind` button under `tokens`.
#[must_use]
pub fn button_colors(kind: ButtonKind, tokens: &ThemeTokens) -> ButtonColors {
    match kind {
        ButtonKind::Primary => ButtonColors {
            fill: Some(tokens.signal),
            text: tokens.on_signal,
            stroke: Some(tokens.signal),
            backdrop: tokens.signal,
        },
        ButtonKind::Secondary => ButtonColors {
            fill: None,
            text: tokens.widgets.button_text,
            stroke: None,
            backdrop: tokens.widgets.idle,
        },
        ButtonKind::Ghost => ButtonColors {
            fill: None,
            text: tokens.widgets.button_text,
            stroke: None,
            backdrop: tokens.panel,
        },
        ButtonKind::Danger => ButtonColors {
            fill: Some(tokens.widgets.idle),
            text: tokens.accents.error_text,
            stroke: Some(tokens.error),
            backdrop: tokens.widgets.idle,
        },
    }
}

/// An egui button for `kind` with `atoms` as its content (text, or an image and text), colored
/// from `tokens`. Add it with `ui.add(..)`.
pub fn styled_button<'a>(
    kind: ButtonKind,
    atoms: impl egui::IntoAtoms<'a>,
    tokens: &ThemeTokens,
) -> egui::Button<'a> {
    let colors = button_colors(kind, tokens);
    let mut button = egui::Button::new(atoms).image_tint_follows_text_color(true);
    if let Some(fill) = colors.fill {
        button = button.fill(fill);
    }
    if let Some(stroke) = colors.stroke {
        button = button.stroke(egui::Stroke::new(1.0, stroke));
    }
    if kind == ButtonKind::Ghost {
        button = button.frame_when_inactive(false);
    }
    button
}

/// Adds a `kind` button labeled `text` and returns its response.
pub fn button(ui: &mut Ui, kind: ButtonKind, text: &str) -> Response {
    let tokens = crate::theme::ui_tokens(ui.ctx());
    let colors = button_colors(kind, &tokens);
    ui.add(styled_button(
        kind,
        RichText::new(text).color(colors.text),
        &tokens,
    ))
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
    let tokens = crate::theme::ui_tokens(ui.ctx());
    ui.add(
        floor_singleline(ui, text)
            .hint_text(RichText::new(hint).color(tokens.muted))
            .desired_width(f32::INFINITY),
    )
}

/// The meaning of a [`banner`], which picks its edge color and icon.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BannerKind {
    /// A refusal or a failed check (`error`, error icon).
    Error,
    /// Something to look at before going on (`warn`, warning icon).
    Warning,
    /// Neutral information (`signal`, info icon).
    Info,
    /// A passing or finished state (`accents.ok`, check icon).
    Success,
}

impl BannerKind {
    /// Every kind, in declaration order.
    pub const ALL: [Self; 4] = [Self::Error, Self::Warning, Self::Info, Self::Success];

    /// The edge and icon color of this kind under `tokens`.
    #[must_use]
    pub const fn color(self, tokens: &ThemeTokens) -> Color32 {
        match self {
            Self::Error => tokens.error,
            Self::Warning => tokens.warn,
            Self::Info => tokens.signal,
            Self::Success => tokens.accents.ok,
        }
    }

    /// The icon drawn at the start of the banner.
    #[must_use]
    pub const fn icon(self) -> crate::icons::Icon {
        match self {
            Self::Error => crate::icons::Icon::Error,
            Self::Warning => crate::icons::Icon::Warn,
            Self::Info => crate::icons::Icon::Info,
            Self::Success => crate::icons::Icon::Ok,
        }
    }
}

/// How far a banner's fill moves from the panel color toward its kind's color.
pub const BANNER_TINT: f32 = 0.12;

/// The fill of a `kind` banner: the kind's color laid over the panel at [`BANNER_TINT`], so the
/// banner reads as a tinted panel rather than a solid block.
#[must_use]
pub fn banner_fill(kind: BannerKind, tokens: &ThemeTokens) -> Color32 {
    tokens.panel.lerp_to_gamma(kind.color(tokens), BANNER_TINT)
}

/// Adds a full-width status banner: a tinted, outlined frame with the kind's icon and `text` in
/// the theme's text color. Dialogs show validation errors and warnings with it.
pub fn banner(ui: &mut Ui, kind: BannerKind, text: &str) -> Response {
    let tokens = crate::theme::ui_tokens(ui.ctx());
    let edge = kind.color(&tokens);
    egui::Frame::new()
        .fill(banner_fill(kind, &tokens))
        .stroke(egui::Stroke::new(1.0, edge))
        .corner_radius(egui::CornerRadius::same(tokens.metrics.control_radius))
        .inner_margin(egui::Margin::symmetric(10, 6))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                let size = ui.text_style_height(&egui::TextStyle::Body);
                crate::icons::icon_tinted(ui, kind.icon(), size, edge);
                ui.add(egui::Label::new(RichText::new(text).color(tokens.text)).wrap());
            });
        })
        .response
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
    fn kind_names_are_distinct_lowercase() {
        let names: std::collections::BTreeSet<_> = ButtonKind::ALL.iter().map(|k| k.name()).collect();
        assert_eq!(names.len(), ButtonKind::ALL.len());
        assert!(names.iter().all(|n| n.bytes().all(|b| b.is_ascii_lowercase())));
    }
}
