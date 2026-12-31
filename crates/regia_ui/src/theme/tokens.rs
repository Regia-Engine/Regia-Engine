// SPDX-License-Identifier: MPL-2.0
//! Theme token values and the expression grammar (`docs/specs/ui-default-design.md` § 6.2), from
//! [`regia_style::tokens`], and the named token slots the runtime widgets read.

pub use regia_style::tokens::{
    Easing, Expr, Op, ResolveError, TokenTable, Value, parse_duration, parse_hex_color,
};

/// One theme token slot a widget reads by name (ADR-7208): the scrollbar colors and the caption
/// `subtitle` style (`docs/specs/36-localization-exchange-dialogue-subtitles.md` § 8.3). A slot
/// a theme leaves unset falls back to the engine look described in [`TokenSlot::fallback`].
/// `ui.theme_list` lists them with the active theme's values (`book/agents/ui-theme.md`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TokenSlot {
    /// Token key.
    pub key: &'static str,
    /// Value kind: `color`, `number` or `text`.
    pub kind: &'static str,
    /// What reads the slot.
    pub used_by: &'static str,
    /// What is drawn when the theme leaves the slot unset.
    pub fallback: &'static str,
}

/// The named token slots widgets read (ADR-7208, ADR-9340, ADR-16753). The accent and scrollbar slots
/// are optional (no built-in theme sets them, so the default look is unchanged); the `subtitle` slots are set by
/// `regia-dark` (and so every built-in theme) except `subtitle.font` (the UI font) and
/// `subtitle.plate-opacity`, which the high-contrast themes set to make the plate opaque.
pub const TOKEN_SLOTS: [TokenSlot; 14] = [
    TokenSlot {
        key: "color.accent-seed",
        kind: "color",
        used_by: "the accent derivation: every accent role of the theme comes from this one color",
        fallback: "the accent roles as the theme writes them (also with the text `none`)",
    },
    TokenSlot {
        key: "color.on-accent-hover",
        kind: "color",
        used_by: "themes that style ink on the hovered accent (derived from color.accent-seed)",
        fallback: "color.on-accent",
    },
    TokenSlot {
        key: "color.on-accent-pressed",
        kind: "color",
        used_by: "themes that style ink on the pressed accent (derived from color.accent-seed)",
        fallback: "color.on-accent",
    },
    TokenSlot {
        key: "color.scrollbar-track",
        kind: "color",
        used_by: "Scrollbars presets with a track (classic)",
        fallback: "color.text at the preset alpha (8 %)",
    },
    TokenSlot {
        key: "color.scrollbar-thumb",
        kind: "color",
        used_by: "the scroll view's built-in thumb and the Scrollbars preset thumb",
        fallback: "white at 35 % (built-in thumb); color.text at the preset alpha",
    },
    TokenSlot {
        key: "color.scrollbar-thumb-hover",
        kind: "color",
        used_by: "the Scrollbars preset thumb under the pointer",
        fallback: "color.text at the preset alpha",
    },
    TokenSlot {
        key: "color.scrollbar-thumb-active",
        kind: "color",
        used_by: "the Scrollbars preset thumb while pressed or dragged",
        fallback: "color.text at the preset alpha",
    },
    TokenSlot {
        key: "subtitle.text",
        kind: "color",
        used_by: "caption text while the player keeps the default text color (white)",
        fallback: "white",
    },
    TokenSlot {
        key: "subtitle.plate",
        kind: "color",
        used_by: "the caption box plate (its alpha multiplies the player's box opacity)",
        fallback: "black",
    },
    TokenSlot {
        key: "subtitle.plate-opacity",
        kind: "number",
        used_by: "the lowest caption box opacity (1 in the high-contrast themes)",
        fallback: "the player's box opacity",
    },
    TokenSlot {
        key: "subtitle.font",
        kind: "text",
        used_by: "the caption font family (rows are measured and drawn in it)",
        fallback: "the UI font",
    },
    TokenSlot {
        key: "subtitle.size",
        kind: "number",
        used_by: "multiplies the caption text size on top of the player's text scale (0.25 to 4)",
        fallback: "1",
    },
    TokenSlot {
        key: "subtitle.outline",
        kind: "color",
        used_by: "the stroke around caption glyphs with the Outline background",
        fallback: "black",
    },
    TokenSlot {
        key: "subtitle.outline-width",
        kind: "number",
        used_by: "the caption outline width in UI px (at most 8 physical px)",
        fallback: "2",
    },
];
