// SPDX-License-Identifier: MPL-2.0
//! Styled egui controls (`egui` feature, ADR-16115): the four button kinds (primary, secondary,
//! ghost, danger), icon buttons, a text field with a placeholder and a status banner.
//!
//! Every color comes from a [`ControlPalette`], which [`ControlPalette::brand`] reads from the brand
//! tokens and [`ControlPalette::from_resolved`] from any other token file. Fills and outlines a
//! control does not set itself ([`ButtonColors::fill`] `None`) come from the context's egui visuals.

use egui::{Color32, Response, RichText, Ui};

use crate::brand::builtin_brand_tokens;
use crate::design_tokens::{DesignTokenError, ResolvedMode};
use crate::icon_image::{icon_tinted, image, row_icon_size};
use crate::icons::Icon;
use crate::metrics::ThemeMetrics;

/// The egui color of straight-alpha sRGB bytes ([`ResolvedMode::srgb8`]).
#[must_use]
pub fn color32([r, g, b, a]: [u8; 4]) -> Color32 {
    if a == u8::MAX {
        Color32::from_rgb(r, g, b)
    } else {
        Color32::from_rgba_unmultiplied(r, g, b, a)
    }
}

/// The colors and the corner radius the controls draw with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ControlPalette {
    /// The accent: primary button fill, info banners.
    pub signal: Color32,
    /// Text and icons on a `signal` fill.
    pub on_signal: Color32,
    /// The panel the controls sit on.
    pub panel: Color32,
    /// Body text.
    pub text: Color32,
    /// Secondary text: placeholders.
    pub muted: Color32,
    /// The fill of an idle control.
    pub idle: Color32,
    /// The label of an idle button.
    pub button_text: Color32,
    /// Warnings.
    pub warn: Color32,
    /// Errors: danger button outline, error banners.
    pub error: Color32,
    /// Error text on an idle control.
    pub error_text: Color32,
    /// Passing and finished states.
    pub ok: Color32,
    /// Corner radius of a banner, in points.
    pub control_radius: u8,
}

impl ControlPalette {
    /// The palette of a resolved token mode. Each color is read from its semantic token
    /// (`accent.signal`, `surface.panel`, ...) or, when that is absent, from the game-UI token of the
    /// same meaning (`color.accent`, `color.surface`, ...).
    ///
    /// # Errors
    /// [`DesignTokenError::UnknownToken`] naming the semantic token when neither is a color.
    pub fn from_resolved(resolved: &ResolvedMode) -> Result<Self, DesignTokenError> {
        let find = |keys: &[&str]| keys.iter().find_map(|key| resolved.srgb8(key)).map(color32);
        let color = |keys: [&str; 2]| {
            find(&keys).ok_or_else(|| DesignTokenError::UnknownToken {
                theme: resolved.theme.clone(),
                mode: resolved.mode.clone(),
                key: keys[0].to_owned(),
            })
        };
        let text = color(["text.primary", "color.text"])?;
        let error = color(["status.danger", "color.danger"])?;
        Ok(Self {
            signal: color(["accent.signal", "color.accent"])?,
            on_signal: color(["accent.on_signal", "color.on-accent"])?,
            panel: color(["surface.panel", "color.surface"])?,
            text,
            muted: color(["text.muted", "color.text-muted"])?,
            idle: color(["widget.idle", "color.surface-raised"])?,
            button_text: find(&["widget.button_text"]).unwrap_or(text),
            warn: color(["status.warn", "color.warning"])?,
            error,
            error_text: find(&["status.error_text"]).unwrap_or(error),
            ok: color(["status.success", "color.success"])?,
            control_radius: ThemeMetrics::from_resolved(resolved, ThemeMetrics::brand_default())
                .control_radius,
        })
    }

    /// The palette of a brand mode (`"dark"`, `"amoled"`, `"light"`, `"high-contrast"`). It resolves
    /// the whole token table, so keep the result instead of calling this every frame.
    ///
    /// # Errors
    /// An unknown mode name.
    pub fn brand(mode: &str) -> Result<Self, DesignTokenError> {
        Self::from_resolved(&builtin_brand_tokens().resolve_mode(Some(mode))?)
    }
}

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

/// The idle colors of a `kind` button under `palette`.
#[must_use]
pub fn button_colors(kind: ButtonKind, palette: &ControlPalette) -> ButtonColors {
    match kind {
        ButtonKind::Primary => ButtonColors {
            fill: Some(palette.signal),
            text: palette.on_signal,
            stroke: Some(palette.signal),
            backdrop: palette.signal,
        },
        ButtonKind::Secondary => ButtonColors {
            fill: None,
            text: palette.button_text,
            stroke: None,
            backdrop: palette.idle,
        },
        ButtonKind::Ghost => ButtonColors {
            fill: None,
            text: palette.button_text,
            stroke: None,
            backdrop: palette.panel,
        },
        ButtonKind::Danger => ButtonColors {
            fill: Some(palette.idle),
            text: palette.error_text,
            stroke: Some(palette.error),
            backdrop: palette.idle,
        },
    }
}

/// An egui button for `kind` with `atoms` as its content (text, or an image and text), colored
/// from `palette`. Add it with `ui.add(..)`.
pub fn styled_button<'a>(
    kind: ButtonKind,
    atoms: impl egui::IntoAtoms<'a>,
    palette: &ControlPalette,
) -> egui::Button<'a> {
    let colors = button_colors(kind, palette);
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
pub fn button(ui: &mut Ui, palette: &ControlPalette, kind: ButtonKind, text: &str) -> Response {
    let colors = button_colors(kind, palette);
    ui.add(styled_button(
        kind,
        RichText::new(text).color(colors.text),
        palette,
    ))
}

/// Adds a `kind` button with `icon` before `label`. The icon takes the button's text color,
/// including its hover and disabled colors.
pub fn icon_button(
    ui: &mut Ui,
    palette: &ControlPalette,
    kind: ButtonKind,
    icon: Icon,
    label: &str,
) -> Response {
    let size = row_icon_size(ui);
    let text = label_text(kind, label, palette);
    match image(ui.ctx(), icon, size, Color32::WHITE) {
        Some(image) => ui.add(styled_button(kind, (image, text), palette)),
        None => ui.add(styled_button(kind, text, palette)),
    }
}

/// Adds a `kind` button showing only `icon`, with `tooltip` on hover (and as its accessible
/// label).
pub fn icon_only_button(
    ui: &mut Ui,
    palette: &ControlPalette,
    kind: ButtonKind,
    icon: Icon,
    tooltip: &str,
) -> Response {
    let size = row_icon_size(ui);
    let response = match image(ui.ctx(), icon, size, Color32::WHITE) {
        Some(image) => ui.add(styled_button(kind, image, palette)),
        None => ui.add(styled_button(kind, tooltip, palette)),
    };
    let label = tooltip.to_owned();
    response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, &label));
    response.on_hover_text(tooltip)
}

/// The label of a `kind` button: colored for the kinds with their own text color, plain for the
/// others so egui's hover text color still applies.
fn label_text(kind: ButtonKind, label: &str, palette: &ControlPalette) -> RichText {
    match kind {
        ButtonKind::Primary | ButtonKind::Danger => {
            RichText::new(label).color(button_colors(kind, palette).text)
        }
        ButtonKind::Secondary | ButtonKind::Ghost => RichText::new(label),
    }
}

/// Adds a single-line text field editing `text` that shows `hint` while empty, sized to the
/// available width.
pub fn text_field(ui: &mut Ui, palette: &ControlPalette, text: &mut String, hint: &str) -> Response {
    ui.add(
        egui::TextEdit::singleline(text)
            .hint_text(RichText::new(hint).color(palette.muted))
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
    /// A passing or finished state (`ok`, check icon).
    Success,
}

impl BannerKind {
    /// Every kind, in declaration order.
    pub const ALL: [Self; 4] = [Self::Error, Self::Warning, Self::Info, Self::Success];

    /// The edge and icon color of this kind under `palette`.
    #[must_use]
    pub const fn color(self, palette: &ControlPalette) -> Color32 {
        match self {
            Self::Error => palette.error,
            Self::Warning => palette.warn,
            Self::Info => palette.signal,
            Self::Success => palette.ok,
        }
    }

    /// The icon drawn at the start of the banner.
    #[must_use]
    pub const fn icon(self) -> Icon {
        match self {
            Self::Error => Icon::Error,
            Self::Warning => Icon::Warn,
            Self::Info => Icon::Info,
            Self::Success => Icon::Ok,
        }
    }
}

/// How far a banner's fill moves from the panel color toward its kind's color.
pub const BANNER_TINT: f32 = 0.12;

/// The fill of a `kind` banner: the kind's color laid over the panel at [`BANNER_TINT`], so the
/// banner reads as a tinted panel rather than a solid block.
#[must_use]
pub fn banner_fill(kind: BannerKind, palette: &ControlPalette) -> Color32 {
    palette.panel.lerp_to_gamma(kind.color(palette), BANNER_TINT)
}

/// Adds a full-width status banner: a tinted, outlined frame with the kind's icon and `text` in
/// the theme's text color. Dialogs show validation errors and warnings with it.
pub fn banner(ui: &mut Ui, palette: &ControlPalette, kind: BannerKind, text: &str) -> Response {
    let edge = kind.color(palette);
    egui::Frame::new()
        .fill(banner_fill(kind, palette))
        .stroke(egui::Stroke::new(1.0, edge))
        .corner_radius(egui::CornerRadius::same(palette.control_radius))
        .inner_margin(egui::Margin::symmetric(10, 6))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                let size = ui.text_style_height(&egui::TextStyle::Body);
                icon_tinted(ui, kind.icon(), size, edge);
                ui.add(egui::Label::new(RichText::new(text).color(palette.text)).wrap());
            });
        })
        .response
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::color::UiColor;
    use crate::color_ops::contrast_ratio;
    use crate::design_tokens::DesignTokenFile;
    use crate::icon_image::{cached_count, icon};

    fn ratio(a: Color32, b: Color32) -> f32 {
        let c = |c: Color32| UiColor::from_srgb8(c.r(), c.g(), c.b(), c.a());
        contrast_ratio(c(a), c(b))
    }

    #[test]
    fn labels_and_banner_text_meet_contrast_in_every_brand_mode() {
        for mode in builtin_brand_tokens().mode_names() {
            let palette = ControlPalette::brand(&mode).expect("brand palette");
            for kind in ButtonKind::ALL {
                let c = button_colors(kind, &palette);
                assert!(ratio(c.text, c.backdrop) >= 4.5, "{mode} {}", kind.name());
            }
            for kind in BannerKind::ALL {
                let fill = banner_fill(kind, &palette);
                assert!(ratio(palette.text, fill) >= 4.5, "{mode} {kind:?}");
            }
        }
    }

    #[test]
    fn a_palette_names_the_missing_token_and_an_unknown_mode_is_refused() {
        assert!(ControlPalette::brand("no-such-mode").is_err());
        let file = DesignTokenFile::from_ron_str(
            r##"(format_version: 1, name: "bare", default_mode: "dark",
                primitives: { "text.primary": "#ffffff", "status.danger": "#ff0000" },
                semantic: {}, modes: { "dark": {} })"##,
        )
        .expect("parse");
        let resolved = file.resolve_mode(None).expect("resolve");
        let err = ControlPalette::from_resolved(&resolved).expect_err("no accent");
        assert!(err.to_string().contains("accent.signal"), "{err}");
    }

    #[test]
    fn icon_helpers_draw_inside_a_frame() {
        let ctx = egui::Context::default();
        let palette = ControlPalette::brand("dark").expect("dark palette");
        let mut clicked = Vec::new();
        let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
            // egui may run the closure more than once per frame.
            clicked.clear();
            let r = icon(ui, Icon::Folder, 16.0);
            assert_eq!(r.rect.size(), egui::Vec2::splat(16.0));
            for kind in ButtonKind::ALL {
                clicked.push(icon_button(ui, &palette, kind, Icon::Plus, "New").clicked());
            }
            let r = icon_only_button(ui, &palette, ButtonKind::Ghost, Icon::Settings, "Settings");
            assert!(r.rect.width() > 0.0);
        });
        // No renderer here: drop the icon and font atlas uploads.
        out.textures_delta.clear();
        assert_eq!(clicked, vec![false; 4]);
        assert!(cached_count(&ctx) >= 3);
    }

    #[test]
    fn kind_names_are_distinct_lowercase() {
        let names: std::collections::BTreeSet<_> = ButtonKind::ALL.iter().map(|k| k.name()).collect();
        assert_eq!(names.len(), ButtonKind::ALL.len());
        assert!(names.iter().all(|n| n.bytes().all(|b| b.is_ascii_lowercase())));
    }
}
