// SPDX-License-Identifier: MPL-2.0
//! The type scale and the brand faces for egui (`egui` feature).

use crate::fonts::{GEIST_MEDIUM, GEIST_MEDIUM_WEIGHT, brand_font};
use crate::metrics::ThemeMetrics;

/// Name of the caption text style (`egui::TextStyle::Name`): the type scale's caption size in the
/// proportional family (same size as `TextStyle::Small`).
pub const CAPTION_STYLE: &str = "caption";
/// Name of the label text style: the type scale's label size in the proportional family (same
/// size as `TextStyle::Button`; buttons, menus, tabs, field labels).
pub const LABEL_STYLE: &str = "label";
/// Name of the title text style: the type scale's title size in the display family (screen
/// titles), like `TextStyle::Heading` one size up.
pub const TITLE_STYLE: &str = "title";

/// Every egui text style of the type scale and the type-scale size it gets from `m` (ADR-16115):
/// `Small` and `caption` the caption size, `Body` the body size, `Button` and `label` the label
/// size, `Monospace` the monospace size, `Heading` the heading size and `title` the title size.
#[must_use]
pub fn type_scale(m: &ThemeMetrics) -> [(egui::TextStyle, f32); 8] {
    let named = |name: &str| egui::TextStyle::Name(name.into());
    [
        (egui::TextStyle::Small, m.type_small),
        (named(CAPTION_STYLE), m.type_small),
        (egui::TextStyle::Body, m.type_body),
        (egui::TextStyle::Button, m.type_button),
        (named(LABEL_STYLE), m.type_button),
        (egui::TextStyle::Monospace, m.type_monospace),
        (egui::TextStyle::Heading, m.type_heading),
        (named(TITLE_STYLE), m.type_title),
    ]
}

/// Sets spacing and the type scale of every egui style from `m`. A named style the context lacks is
/// added in the proportional family. Text sizes are floored at `m.min_text_points`.
pub fn apply_metrics(ctx: &egui::Context, m: &ThemeMetrics) {
    let scale = type_scale(m);
    // Numbers in value fields are set in the monospace face so digits line up in columns; egui's
    // stock measurements (the classic look) keep egui's own button style for them.
    let drag_value_style = if *m == ThemeMetrics::egui_stock() {
        egui::TextStyle::Button
    } else {
        egui::TextStyle::Monospace
    };
    ctx.all_styles_mut(|style| {
        style.spacing.item_spacing = egui::vec2(m.item_spacing_x, m.item_spacing_y);
        style.spacing.button_padding = egui::vec2(m.button_padding_x, m.button_padding_y);
        style.spacing.window_margin = egui::Margin::same(m.window_margin);
        style.drag_value_text_style = drag_value_style.clone();
        for (text_style, size) in &scale {
            let size = size.max(m.min_text_points);
            match style.text_styles.get_mut(text_style) {
                Some(font) => font.size = size,
                None => {
                    let family = if matches!(text_style, egui::TextStyle::Monospace) {
                        egui::FontFamily::Monospace
                    } else {
                        egui::FontFamily::Proportional
                    };
                    style
                        .text_styles
                        .insert(text_style.clone(), egui::FontId::new(size, family));
                }
            }
        }
    });
}

/// The egui face of a [`BRAND_FONTS`](crate::fonts::BRAND_FONTS) entry, or `None` for another name.
/// [`GEIST_MEDIUM`] is the Geist variable face with its `wght` axis at [`GEIST_MEDIUM_WEIGHT`]; every
/// other face renders at its default instance.
#[must_use]
pub fn brand_font_data(name: &str) -> Option<egui::FontData> {
    let data = egui::FontData::from_static(brand_font(name)?);
    Some(if name == GEIST_MEDIUM {
        data.tweak(egui::FontTweak {
            coords: egui::epaint::text::VariationCoords::new([(*b"wght", GEIST_MEDIUM_WEIGHT)]),
            ..Default::default()
        })
    } else {
        data
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metrics_set_every_style_of_the_type_scale() {
        let ctx = egui::Context::default();
        let m = ThemeMetrics::brand_default();
        apply_metrics(&ctx, &m);
        let style = ctx.global_style();
        for (text_style, size) in type_scale(&m) {
            let got = style.text_styles.get(&text_style).map(|f| f.size);
            assert_eq!(got, Some(size.max(m.min_text_points)), "{text_style:?}");
        }
        assert_eq!(style.spacing.item_spacing.y, m.item_spacing_y);
        assert_eq!(style.drag_value_text_style, egui::TextStyle::Monospace);
    }

    #[test]
    fn only_geist_medium_moves_the_weight_axis() {
        let plain = egui::FontTweak::default();
        for (name, _) in crate::fonts::BRAND_FONTS {
            let data = brand_font_data(name).expect("a brand face");
            assert_eq!(data.tweak != plain, name == GEIST_MEDIUM, "{name}");
        }
        assert!(brand_font_data("no such face").is_none());
    }
}
