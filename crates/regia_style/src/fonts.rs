// SPDX-License-Identifier: MPL-2.0
//! The brand faces as embedded font files: JetBrains Mono, Space Mono, Geist (at two weights) and
//! PXX Glyphs. The bytes suit any text library; with the `egui` feature,
//! `text_styles::brand_font_data` turns a face into egui font data.

/// JetBrains Mono (variable, rendered at its default weight 400).
pub const JETBRAINS_MONO: &str = "JetBrains Mono";
/// Space Mono Regular.
pub const SPACE_MONO: &str = "Space Mono";
/// Geist (variable, rendered at its default weight 400).
pub const GEIST: &str = "Geist";
/// Geist at weight 500: the same variable face as [`GEIST`] with its `wght` axis set to
/// [`GEIST_MEDIUM_WEIGHT`] (egui draws no synthetic bold, so the weight comes from the axis).
pub const GEIST_MEDIUM: &str = "Geist Medium";
/// The `wght` axis value of [`GEIST_MEDIUM`].
pub const GEIST_MEDIUM_WEIGHT: f32 = 500.0;

/// The brand faces by name (`crates/regia_style/assets/fonts`, SIL OFL 1.1; the licence texts
/// ship beside them).
pub const BRAND_FONTS: [(&str, &[u8]); 4] = [
    (
        JETBRAINS_MONO,
        include_bytes!("../assets/fonts/JetBrainsMono-wght.ttf"),
    ),
    (
        SPACE_MONO,
        include_bytes!("../assets/fonts/SpaceMono-Regular.ttf"),
    ),
    (GEIST, GEIST_TTF),
    (GEIST_MEDIUM, GEIST_TTF),
];

/// The Geist variable face, shared by [`GEIST`] and [`GEIST_MEDIUM`].
const GEIST_TTF: &[u8] = include_bytes!("../assets/fonts/Geist-wght.ttf");

/// The key of PXX Glyphs in a font table.
pub const PXX_GLYPHS_KEY: &str = "brand:PXX Glyphs";

/// PXX Glyphs 1.000 (`crates/regia_style/assets/fonts/PXXGlyphs-Regular.ttf`, SIL OFL 1.1, a
/// Modified Version of JetBrains Mono; licence `OFL-PXXGlyphs.txt` beside it): the brand's status
/// glyphs `✓ ✗ → ⚠` (JetBrains Mono's outlines), `✦` and the braille block U+2800-28FF the spinner
/// draws with (ADR-8705). Put it second in a font family, after the primary face, whose metrics set
/// the row height.
pub const PXX_GLYPHS: &[u8] = include_bytes!("../assets/fonts/PXXGlyphs-Regular.ttf");

/// The house glyphs (BRAND-GUIDE 8.6, the kit's tone set) and the braille spinner frames: every
/// built-in brand look draws them with a brand face (JetBrains Mono or [`PXX_GLYPHS`]).
pub const HOUSE_GLYPHS: [char; 15] = [
    '✓', '✗', '→', '⚠', '✦', '⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏',
];

/// The bytes of a brand face by name.
#[must_use]
pub fn brand_font(name: &str) -> Option<&'static [u8]> {
    BRAND_FONTS
        .iter()
        .find(|(n, _)| *n == name)
        .map(|(_, bytes)| *bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_brand_face_is_found_by_name_and_is_a_truetype_file() {
        for (name, bytes) in BRAND_FONTS {
            assert_eq!(brand_font(name), Some(bytes));
            assert_eq!(&bytes[..4], [0, 1, 0, 0], "{name}");
        }
        assert_eq!(&PXX_GLYPHS[..4], [0, 1, 0, 0]);
        assert_eq!(brand_font("no such face"), None);
    }
}
