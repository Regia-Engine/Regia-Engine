// SPDX-License-Identifier: MPL-2.0
//! Theme recipes: a whole UI theme's color roles and shape tokens from five inputs (base color,
//! accent, contrast, border width and corner radius), for the Theme panel's Generate section and
//! `editor.theme_panel_generate`.
//!
//! The surfaces step away from the base color in OKLab lightness by nominal multiples of `contrast`,
//! bounded to remain readable with the base's black-or-white ink, and
//! foreground roles first move in lightness ([`crate::ui_roles::fit_contrast`]). Roles that still
//! miss their WCAG 2.x contrast requirement after gamut clipping blend toward black or white,
//! so the generated tokens pass the panel lint. Hand-kept and density-specific overrides can still
//! produce findings.

use std::collections::BTreeMap;

use egui::Color32;
use regia_ui::theme_file::TokenValue;

use crate::a11y_audit::{NON_TEXT_AA, TEXT_AA, contrast_ratio};
use crate::ui_roles::{fit_contrast, lighten, min_contrast};

/// Extra contrast every fitted role gets over its requirement, so the panel lint (which measures
/// the parsed linear colors) cannot round a fitted color below the bar.
const MARGIN: f32 = 0.1;

/// Body text aims for WCAG AAA (7:1) and falls back to its best lightness when the base allows
/// less; the lint asks for 4.5:1.
const TEXT_TARGET: f32 = 7.0;

/// Valid range of [`ThemeRecipe::contrast`] (OKLab lightness per surface step).
pub const CONTRAST_RANGE: (f32, f32) = (0.0, 0.2);
/// Valid range of [`ThemeRecipe::border_width`] in UI px.
pub const BORDER_WIDTH_RANGE: (f32, f32) = (0.0, 8.0);
/// Valid range of [`ThemeRecipe::corner_radius`] in UI px.
pub const CORNER_RADIUS_RANGE: (f32, f32) = (0.0, 32.0);

/// Every token key a recipe writes.
pub const RECIPE_KEYS: [&str; 28] = [
    "color.bg",
    "color.surface",
    "color.surface-raised",
    "color.surface-overlay",
    "color.surface-sunken",
    "color.border",
    "color.border-strong",
    "color.text",
    "color.text-muted",
    "color.text-disabled",
    "color.accent",
    "color.on-accent",
    "color.focus-ring",
    "color.danger",
    "color.on-danger",
    "color.warning",
    "color.success",
    "border.width.hairline",
    "border.width.thick",
    "border.width.focus",
    "border.width.focus-inset",
    "radius.sm",
    "radius.md",
    "radius.lg",
    "radius.xl",
    "color.info",
    "color.selection",
    "color.accent-hover",
];

/// The inputs of a generated theme.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ThemeRecipe {
    /// The `color.surface` role; the other surfaces step away from it. Alpha is ignored.
    pub base: Color32,
    /// The accent hue (`color.accent`), moved in lightness until it reads on the surfaces.
    pub accent: Color32,
    /// Nominal OKLab lightness between surface levels (`0.0` flat, `0.2` widest), bounded for readability.
    pub contrast: f32,
    /// `border.width.hairline` in UI px; the thick, focus and focus-inset widths follow it.
    pub border_width: f32,
    /// `radius.md` in UI px; `radius.sm`, `radius.lg` and `radius.xl` are half, 1.5 and 2 times it.
    pub corner_radius: f32,
}

impl Default for ThemeRecipe {
    /// The default theme's inputs: its surface and accent, a 0.035 surface step, 1 px borders and
    /// 8 px corners.
    fn default() -> Self {
        Self {
            base: Color32::from_rgb(0x17, 0x1c, 0x23),
            accent: Color32::from_rgb(0x3d, 0x9d, 0xf0),
            contrast: 0.035,
            border_width: 1.0,
            corner_radius: 8.0,
        }
    }
}

/// `#rrggbb` of an opaque color.
#[must_use]
pub fn hex(c: Color32) -> String {
    format!("#{:02x}{:02x}{:02x}", c.r(), c.g(), c.b())
}

/// Parses `#rrggbb` (or `#rrggbbaa`, alpha ignored) into an opaque color.
///
/// # Errors
/// The text when it is not a 6- or 8-digit hex color.
pub fn parse_hex(text: &str) -> Result<Color32, String> {
    let digits = text.trim().strip_prefix('#').unwrap_or(text.trim());
    if !(digits.len() == 6 || digits.len() == 8) || !digits.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(format!("`{text}` is not a #rrggbb color"));
    }
    let byte = |i: usize| u8::from_str_radix(&digits[i..i + 2], 16).map_err(|e| e.to_string());
    Ok(Color32::from_rgb(byte(0)?, byte(2)?, byte(4)?))
}

impl ThemeRecipe {
    /// Checks the numeric inputs against their ranges.
    ///
    /// # Errors
    /// A message naming the input and its range.
    pub fn validate(&self) -> Result<(), String> {
        for (name, value, (lo, hi)) in [
            ("contrast", self.contrast, CONTRAST_RANGE),
            ("border_width", self.border_width, BORDER_WIDTH_RANGE),
            ("corner_radius", self.corner_radius, CORNER_RADIUS_RANGE),
        ] {
            if !value.is_finite() || value < lo || value > hi {
                return Err(format!("`{name}` is {lo} to {hi}, not {value}"));
            }
        }
        Ok(())
    }

    /// Whether the base is a dark surface (light text on it).
    #[must_use]
    pub fn is_dark(&self) -> bool {
        let base = opaque(self.base);
        contrast_ratio(Color32::WHITE, base) >= contrast_ratio(Color32::BLACK, base)
    }
}

fn opaque(c: Color32) -> Color32 {
    let [r, g, b, _] = c.to_srgba_unmultiplied();
    Color32::from_rgb(r, g, b)
}

/// The best of black and white on `bg`. Either reaches at least 4.58:1 on any color.
fn ink_on(bg: Color32) -> Color32 {
    if contrast_ratio(Color32::WHITE, bg) >= contrast_ratio(Color32::BLACK, bg) {
        Color32::WHITE
    } else {
        Color32::BLACK
    }
}

/// Moves `c` in lightness until it meets `required` (plus [`MARGIN`]) on every `soft` background,
/// or failing that on every `hard` one (the backgrounds the lint measures). When the margin cannot
/// be met on `hard`, the bar is `required` plus 0.01. A saturated hue clips below white or above
/// black at the end of the lightness scale and can stay under that bar, so the last step blends it
/// toward black or white, which reach the bar on one background and on backgrounds the recipe
/// keeps on one side of the foreground.
fn fit_role(c: Color32, soft: &[Color32], hard: &[Color32], required: f32) -> Color32 {
    let goal = required + MARGIN;
    let soft_fit = fit_contrast(c, soft, goal);
    if min_contrast(soft_fit, hard) >= goal {
        return soft_fit;
    }
    let hard_fit = fit_contrast(c, hard, goal);
    if min_contrast(hard_fit, hard) >= goal {
        return hard_fit;
    }
    let bar = required + 0.01;
    let fitted = fit_contrast(c, hard, bar);
    if min_contrast(fitted, hard) >= bar {
        return fitted;
    }
    let ink = if min_contrast(Color32::WHITE, hard) >= min_contrast(Color32::BLACK, hard) {
        Color32::WHITE
    } else {
        Color32::BLACK
    };
    (1..=20u8)
        .map(|step| blend(fitted, ink, f32::from(step) / 20.0))
        .find(|&m| min_contrast(m, hard) >= bar)
        .unwrap_or(ink)
}

/// `a` mixed toward `b` by `t` (0 to 1) per sRGB channel, opaque.
fn blend(a: Color32, b: Color32, t: f32) -> Color32 {
    let mix = |x: u8, y: u8| (f32::from(x) + (f32::from(y) - f32::from(x)) * t).round() as u8;
    Color32::from_rgb(mix(a.r(), b.r()), mix(a.g(), b.g()), mix(a.b(), b.b()))
}

/// The tokens of `recipe`, keyed as [`RECIPE_KEYS`]: colors as `#rrggbb` text, widths and radii
/// as numbers, and `color.info`, `color.selection` and `color.accent-hover` as expressions over
/// the accent. Derived surfaces remain readable with the base's black-or-white ink; foregrounds
/// fit all five surfaces. Runs bounded lightness searches; callers cache the result per recipe.
#[must_use]
pub fn generate(recipe: &ThemeRecipe) -> BTreeMap<String, TokenValue> {
    let _span = tracing::info_span!("theme_recipe_generate").entered();
    let base = opaque(recipe.base);
    let step = recipe.contrast;
    let dark = recipe.is_dark();
    // Text and borders move toward the far end of the lightness scale.
    let toward_text = if dark { 1.0 } else { -1.0 };
    // Raised surfaces step lighter, except on a mid-tone dark base where lighter would take them
    // toward the text; the sunken ones step the other way.
    let up = if dark && contrast_ratio(Color32::WHITE, base) < TEXT_TARGET {
        -1.0
    } else {
        1.0
    };
    let ink = ink_on(base);
    let surface_target = contrast_ratio(ink, base).min(TEXT_AA + MARGIN);
    let fit_surface = |color| {
        let fitted = fit_contrast(color, &[ink], surface_target);
        if contrast_ratio(ink, fitted) >= surface_target {
            fitted
        } else {
            base
        }
    };
    let surface = base;
    let raised = fit_surface(lighten(base, up * step));
    let overlay = fit_surface(lighten(base, up * 2.0 * step));
    let bg = fit_surface(lighten(base, -up * step));
    let sunken = fit_surface(lighten(base, -up * 1.5 * step));
    let surfaces = [bg, surface, raised, overlay, sunken];
    let mut text = fit_contrast(lighten(base, toward_text * 0.85), &surfaces, TEXT_TARGET);
    if min_contrast(text, &surfaces) < TEXT_AA + MARGIN {
        text = fit_role(text, &surfaces, &surfaces, TEXT_AA);
    }
    let fit_text = |c: Color32| fit_role(c, &surfaces, &surfaces, TEXT_AA);
    let muted = fit_text(lighten(base, toward_text * 0.45));
    let disabled = lighten(base, toward_text * 0.3);
    let border = lighten(base, toward_text * 0.12);
    let border_strong = fit_role(
        lighten(base, toward_text * 0.3),
        &surfaces,
        &surfaces,
        NON_TEXT_AA,
    );
    let accent = fit_role(opaque(recipe.accent), &surfaces, &surfaces, NON_TEXT_AA);
    let on_accent = ink_on(accent);
    let focus = fit_role(
        lighten(accent, toward_text * 0.15),
        &surfaces,
        &surfaces,
        NON_TEXT_AA,
    );
    let (danger, warning, success) = if dark {
        (
            Color32::from_rgb(0xe5, 0x53, 0x4b),
            Color32::from_rgb(0xe0, 0xa3, 0x3a),
            Color32::from_rgb(0x3f, 0xb9, 0x50),
        )
    } else {
        (
            Color32::from_rgb(0xc4, 0x37, 0x2f),
            Color32::from_rgb(0x97, 0x5a, 0x00),
            Color32::from_rgb(0x1f, 0x7a, 0x35),
        )
    };
    let danger = fit_text(danger);
    let on_danger = ink_on(danger);
    let colors = [
        ("color.bg", bg),
        ("color.surface", surface),
        ("color.surface-raised", raised),
        ("color.surface-overlay", overlay),
        ("color.surface-sunken", sunken),
        ("color.border", border),
        ("color.border-strong", border_strong),
        ("color.text", text),
        ("color.text-muted", muted),
        ("color.text-disabled", disabled),
        ("color.accent", accent),
        ("color.on-accent", on_accent),
        ("color.focus-ring", focus),
        ("color.danger", danger),
        ("color.on-danger", on_danger),
        ("color.warning", fit_text(warning)),
        ("color.success", fit_text(success)),
    ];
    let mut out: BTreeMap<String, TokenValue> = colors
        .into_iter()
        .map(|(key, c)| (key.to_owned(), TokenValue::Text(hex(c))))
        .collect();
    let width = recipe.border_width;
    let focus_width = (width + 1.0).max(2.0);
    let radius = recipe.corner_radius;
    for (key, value) in [
        ("border.width.hairline", width),
        ("border.width.thick", 2.0 * width),
        ("border.width.focus", focus_width),
        ("border.width.focus-inset", -focus_width),
        ("radius.sm", (radius / 2.0).round()),
        ("radius.md", radius),
        ("radius.lg", (radius * 1.5).round()),
        ("radius.xl", radius * 2.0),
    ] {
        out.insert(key.to_owned(), TokenValue::Number(value));
    }
    for (key, expr) in [
        ("color.info", "@color.accent"),
        ("color.selection", "alpha(@color.accent, 0.28)"),
        ("color.accent-hover", "lighten(@color.accent, 0.06)"),
    ] {
        out.insert(key.to_owned(), TokenValue::Text(expr.to_owned()));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generate_writes_exactly_the_recipe_keys() {
        let tokens = generate(&ThemeRecipe::default());
        let mut keys: Vec<&str> = tokens.keys().map(String::as_str).collect();
        let mut want = RECIPE_KEYS.to_vec();
        keys.sort_unstable();
        want.sort_unstable();
        assert_eq!(keys, want);
    }

    #[test]
    fn shape_inputs_scale_the_width_and_radius_tokens() {
        let recipe = ThemeRecipe {
            border_width: 2.0,
            corner_radius: 12.0,
            ..ThemeRecipe::default()
        };
        let t = generate(&recipe);
        let n = |k: &str| match t.get(k) {
            Some(TokenValue::Number(n)) => *n,
            other => panic!("{k}: {other:?}"),
        };
        assert_eq!(n("border.width.hairline"), 2.0);
        assert_eq!(n("border.width.thick"), 4.0);
        assert_eq!(n("border.width.focus"), 3.0);
        assert_eq!(n("border.width.focus-inset"), -3.0);
        assert_eq!(n("radius.sm"), 6.0);
        assert_eq!(n("radius.md"), 12.0);
        assert_eq!(n("radius.lg"), 18.0);
        assert_eq!(n("radius.xl"), 24.0);
    }

    #[test]
    fn validate_names_the_input_out_of_range() {
        let bad = ThemeRecipe {
            corner_radius: 40.0,
            ..ThemeRecipe::default()
        };
        let e = bad.validate().expect_err("out of range");
        assert!(e.contains("corner_radius"), "{e}");
        let nan = ThemeRecipe {
            contrast: f32::NAN,
            ..ThemeRecipe::default()
        };
        assert!(nan.validate().is_err());
        assert!(ThemeRecipe::default().validate().is_ok());
    }

    #[test]
    fn parse_hex_reads_six_and_eight_digits_and_rejects_the_rest() {
        assert_eq!(parse_hex("#3d9df0"), Ok(Color32::from_rgb(0x3d, 0x9d, 0xf0)));
        assert_eq!(parse_hex("3d9df0ff"), Ok(Color32::from_rgb(0x3d, 0x9d, 0xf0)));
        assert!(parse_hex("#12345").is_err());
        assert!(parse_hex("#zzzzzz").is_err());
    }

    #[test]
    fn the_accent_keeps_its_hue_and_reads_on_the_surfaces() {
        let recipe = ThemeRecipe {
            base: Color32::from_rgb(0xf4, 0xf1, 0xe8),
            accent: Color32::from_rgb(0x8c, 0xd8, 0xff),
            ..ThemeRecipe::default()
        };
        assert!(!recipe.is_dark());
        let t = generate(&recipe);
        let Some(TokenValue::Text(accent)) = t.get("color.accent") else {
            panic!("accent");
        };
        let accent = parse_hex(accent).expect("hex");
        assert!(contrast_ratio(accent, recipe.base) >= NON_TEXT_AA, "{accent:?}");
        // A light-blue accent on a light base is darkened, keeping blue the strongest channel.
        assert!(accent.b() > accent.r() && accent.b() > accent.g(), "{accent:?}");
    }
}
