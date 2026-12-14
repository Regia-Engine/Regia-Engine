// SPDX-License-Identifier: MIT
// Portions ported from Godot Engine (https://github.com/godotengine/godot),
// editor/themes/editor_color_map.cpp and editor/themes/editor_icons.cpp.
// Copyright (c) 2014-present Godot Engine contributors (see AUTHORS.md).
// Copyright (c) 2007-2014 Juan Linietsky, Ariel Manzur.
// MIT licence (see docs/ported-sources.toml).
//
// Permission is hereby granted, free of charge, to any person obtaining a copy of this software
// and associated documentation files (the "Software"), to deal in the Software without restriction,
// including without limitation the rights to use, copy, modify, merge, publish, distribute, sublicense,
// and/or sell copies of the Software, and to permit persons to whom the Software is furnished to do so,
// subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all copies or substantial
// portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT
// LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN
// NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY,
// WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE
// SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.
//! Icon color rules of the editor icon set ([`crate::icon_set`]).
//!
//! Icon colors are authored for dark themes. On a light theme each authored color is swapped for
//! its light partner by an exact-match table ([`LIGHT_PAIRS`]); a color with no partner is kept.
//! Icons drawn over the viewport keep their dark colors, since the viewport stays dark under every
//! theme. The icon saturation preference scales each color's distance from its channel average
//! (0 is gray, 1 the authored color, 2 twice as vivid).
//!
//! Regia additions: the palette values are Regia's own, and [`readable_on`] mixes a color toward
//! the theme's body text until it reaches [`MIN_ICON_CONTRAST`] against the panel, so a custom or
//! UI-bridged theme stays readable too.

use egui::Color32;

use crate::a11y_audit::contrast_ratio;

/// The least contrast an icon keeps against its panel: the WCAG 2.x non-text contrast floor
/// (graphical objects, 3:1).
pub const MIN_ICON_CONTRAST: f32 = 3.0;

/// The dark-theme family colors and their light-theme partners (`#rrggbb`), in
/// [`crate::icon_set::IconFamily::ALL`] order after `neutral` (which uses the theme's text color).
pub const LIGHT_PAIRS: &[([u8; 3], [u8; 3])] = &[
    // 2D
    ([0x7a, 0xa2, 0xf7], [0x2f, 0x5f, 0xd0]),
    // 3D
    ([0xf2, 0x8b, 0x82], [0xc0, 0x39, 0x2b]),
    // UI
    ([0x81, 0xd9, 0x8a], [0x23, 0x85, 0x3a]),
    // Audio
    ([0xf2, 0xc9, 0x4c], [0x8f, 0x6a, 0x00]),
    // Data
    ([0x5f, 0xd4, 0xc8], [0x0e, 0x7c, 0x72]),
    // Animation
    ([0xc7, 0x92, 0xea], [0x8a, 0x3f, 0xc4]),
];

/// The light-theme partner of a dark-theme icon color; a color without one is returned as is.
#[must_use]
pub fn light_variant(dark: Color32) -> Color32 {
    let rgb = [dark.r(), dark.g(), dark.b()];
    LIGHT_PAIRS
        .iter()
        .find(|(from, _)| *from == rgb)
        .map_or(dark, |(_, to)| {
            Color32::from_rgba_unmultiplied(to[0], to[1], to[2], dark.a())
        })
}

/// `color` with its saturation scaled by `saturation`: each channel moves from the channel
/// average by that factor (0 gray, 1 unchanged, 2 twice as far), clamped to 0..=255.
#[must_use]
pub fn saturate(color: Color32, saturation: f32) -> Color32 {
    if (saturation - 1.0).abs() <= f32::EPSILON || !saturation.is_finite() {
        return color;
    }
    let [r, g, b] = [color.r(), color.g(), color.b()].map(f32::from);
    let center = (r + g + b) / 3.0;
    let channel = |c: f32| (center + (c - center) * saturation).round().clamp(0.0, 255.0) as u8;
    Color32::from_rgba_unmultiplied(channel(r), channel(g), channel(b), color.a())
}

/// `color` made readable on `panel`: unchanged when it already has [`MIN_ICON_CONTRAST`] against
/// it, else mixed toward `text` (the theme's body text) in tenths until it does, else `text`.
#[must_use]
pub fn readable_on(color: Color32, panel: Color32, text: Color32) -> Color32 {
    if contrast_ratio(color, panel) >= MIN_ICON_CONTRAST {
        return color;
    }
    for step in 1..=10_u8 {
        let mixed = mix(color, text, f32::from(step) / 10.0);
        if contrast_ratio(mixed, panel) >= MIN_ICON_CONTRAST {
            return mixed;
        }
    }
    text
}

/// `a` moved toward `b` by `t` (0..=1), per channel, opaque.
fn mix(a: Color32, b: Color32, t: f32) -> Color32 {
    let lerp = |x: u8, y: u8| (f32::from(x) + (f32::from(y) - f32::from(x)) * t).round() as u8;
    Color32::from_rgb(lerp(a.r(), b.r()), lerp(a.g(), b.g()), lerp(a.b(), b.b()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_family_color_swaps_to_its_light_partner_and_others_are_kept() {
        let dark = Color32::from_rgb(0x7a, 0xa2, 0xf7);
        assert_eq!(light_variant(dark), Color32::from_rgb(0x2f, 0x5f, 0xd0));
        let other = Color32::from_rgb(1, 2, 3);
        assert_eq!(light_variant(other), other);
    }

    #[test]
    fn saturation_zero_is_gray_one_is_unchanged_two_is_more_vivid() {
        let c = Color32::from_rgb(0xf2, 0x8b, 0x82);
        assert_eq!(saturate(c, 1.0), c);
        let gray = saturate(c, 0.0);
        assert_eq!(gray.r(), gray.g());
        assert_eq!(gray.g(), gray.b());
        let vivid = saturate(c, 2.0);
        let spread = |c: Color32| i32::from(c.r()) - i32::from(c.b());
        assert!(spread(vivid) > spread(c), "{vivid:?} vs {c:?}");
        assert_eq!(saturate(c, f32::NAN), c);
    }

    #[test]
    fn a_low_contrast_color_is_mixed_toward_the_text_until_readable() {
        let panel = Color32::from_rgb(0xec, 0xe7, 0xdb);
        let text = Color32::from_rgb(0x1a, 0x1a, 0x1a);
        let pale = Color32::from_rgb(0xf2, 0xc9, 0x4c);
        assert!(contrast_ratio(pale, panel) < MIN_ICON_CONTRAST);
        let fixed = readable_on(pale, panel, text);
        assert!(contrast_ratio(fixed, panel) >= MIN_ICON_CONTRAST, "{fixed:?}");
        let fine = Color32::from_rgb(0x2f, 0x5f, 0xd0);
        assert_eq!(readable_on(fine, panel, text), fine);
    }
}
