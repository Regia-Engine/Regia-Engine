// SPDX-License-Identifier: MPL-2.0
//! One accent seed per theme (`docs/specs/19-editor.md` § 10.18, ADR-16753): a theme names a single
//! color under a seed key and every accent role is derived from it. The seed is an ordinary token,
//! so `.tokens.ron` and `.theme.ron` files carry it without a format change, and a theme without one
//! resolves exactly as written.
//!
//! The derivation works in OKLab, so only lightness moves and the hue stays the seed's:
//!
//! - the accent is the seed, moved just far enough to read on every surface of the theme;
//! - the ink is the theme's own when it reaches 4.5:1 on the accent, else black or white, whichever
//!   contrasts more (one of the two always reaches 4.58:1);
//! - hover and pressed step away from the ink, so the label gains contrast. They step toward it when
//!   there is no lightness left (a white accent) or the shade would sink into a surface;
//! - selection is the accent as a wash, its alpha lowered until body and secondary text stay readable
//!   over it on every surface.
//!
//! Every color is rounded to 8 bits before it is measured, because that is what a file or the agent
//! surface carries.

use crate::color::UiColor;
use crate::color_ops::{contrast_ratio, from_oklab, over, relative_luminance, to_hex, to_oklab};
use crate::design_tokens::{WCAG_AA_ICON, WCAG_AA_NORMAL_TEXT};
use crate::tokens::{Expr, ResolveError, TokenTable, Value, parse_hex_color};

/// The seed value that switches derivation off, for a theme or mode that inherits a seed.
pub const NO_SEED: &str = "none";

/// The accent token keys of one token family.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AccentKeys {
    /// The seed.
    pub seed: &'static str,
    /// The accent fill.
    pub accent: &'static str,
    /// Text and icons on the accent fill.
    pub on_accent: &'static str,
    /// The accent fill under the pointer.
    pub hover: &'static str,
    /// Text and icons on the hovered fill.
    pub on_hover: &'static str,
    /// The accent fill while pressed.
    pub pressed: &'static str,
    /// Text and icons on the pressed fill.
    pub on_pressed: &'static str,
    /// The translucent wash behind selected text and rows.
    pub selection: &'static str,
    /// The keyboard focus ring.
    pub focus_ring: &'static str,
    /// Roles that repeat the accent.
    pub same_as_accent: &'static [&'static str],
    /// Surfaces the accent and the selection wash sit on; the first is the backdrop of the others.
    pub surfaces: &'static [&'static str],
    /// Text that has to stay readable over the selection wash.
    pub text: [&'static str; 2],
    /// The contrast the accent keeps on every surface: 4.5 where it is also link text, else 3.
    pub accent_contrast: f32,
}

/// Game UI themes (`color.*`).
pub const UI_ACCENT: AccentKeys = AccentKeys {
    seed: "color.accent-seed",
    accent: "color.accent",
    on_accent: "color.on-accent",
    hover: "color.accent-hover",
    on_hover: "color.on-accent-hover",
    pressed: "color.accent-pressed",
    on_pressed: "color.on-accent-pressed",
    selection: "color.selection",
    focus_ring: "color.focus-ring",
    same_as_accent: &[],
    surfaces: &[
        "color.bg",
        "color.surface",
        "color.surface-raised",
        "color.surface-overlay",
        "color.surface-sunken",
    ],
    text: ["color.text", "color.text-muted"],
    accent_contrast: WCAG_AA_ICON,
};

/// Editor brand themes (`accent.*`).
pub const EDITOR_ACCENT: AccentKeys = AccentKeys {
    seed: "accent.seed",
    accent: "accent.signal",
    on_accent: "accent.on_signal",
    hover: "accent.hover",
    on_hover: "accent.on_hover",
    pressed: "accent.pressed",
    on_pressed: "accent.on_pressed",
    selection: "accent.selection",
    focus_ring: "accent.focus_ring",
    same_as_accent: &["accent.active", "accent.select", "accent.link"],
    surfaces: &[
        "surface.ground",
        "surface.panel",
        "surface.raised",
        "surface.well",
        "surface.shade",
        "surface.code",
    ],
    text: ["text.primary", "text.muted"],
    accent_contrast: WCAG_AA_NORMAL_TEXT,
};

/// Every token family a seed can restyle.
pub const ACCENT_FAMILIES: [AccentKeys; 2] = [EDITOR_ACCENT, UI_ACCENT];

impl AccentKeys {
    /// Every key the seed derives.
    pub fn roles(&self) -> impl Iterator<Item = &'static str> {
        [
            self.accent,
            self.on_accent,
            self.hover,
            self.on_hover,
            self.pressed,
            self.on_pressed,
            self.selection,
            self.focus_ring,
        ]
        .into_iter()
        .chain(self.same_as_accent.iter().copied())
    }
}

/// The colors derived from one seed.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AccentShades {
    /// The accent fill.
    pub accent: UiColor,
    /// Ink on [`Self::accent`].
    pub on_accent: UiColor,
    /// The accent under the pointer.
    pub hover: UiColor,
    /// Ink on [`Self::hover`].
    pub on_hover: UiColor,
    /// The accent while pressed.
    pub pressed: UiColor,
    /// Ink on [`Self::pressed`].
    pub on_pressed: UiColor,
    /// The selection wash (translucent).
    pub selection: UiColor,
    /// The focus ring.
    pub focus_ring: UiColor,
}

/// What a derived accent has to read against.
#[derive(Debug, Clone, Copy)]
pub struct AccentGround<'a> {
    /// Opaque surfaces; the last-resort scheme test uses their mean luminance.
    pub surfaces: &'a [UiColor],
    /// Text drawn over the selection wash.
    pub text: &'a [UiColor],
    /// The ink the theme prefers on its accent.
    pub ink: Option<UiColor>,
    /// The contrast the accent keeps on every surface.
    pub accent_contrast: f32,
}

/// `c` as a file or the agent surface would carry it: sRGB, 8 bits per channel.
fn rounded(c: UiColor) -> UiColor {
    parse_hex_color(&to_hex(c)).unwrap_or(c)
}

fn at_lightness(c: UiColor, l: f32) -> UiColor {
    let mut lab = to_oklab(c);
    lab.l = l.clamp(0.0, 1.0);
    rounded(from_oklab(lab))
}

/// The lowest contrast of `c` over `grounds` (infinite when there are none).
fn weakest(c: UiColor, grounds: &[UiColor]) -> f32 {
    grounds
        .iter()
        .map(|g| contrast_ratio(c, *g))
        .fold(f32::INFINITY, f32::min)
}

/// `seed` with its lightness moved the least that reaches `required` on every surface: up in a dark
/// scheme, down in a light one. Mid-gray surfaces can make that impossible; the end of the range is
/// then the best there is.
fn fitted(seed: UiColor, surfaces: &[UiColor], required: f32, dark: bool) -> UiColor {
    let seed = rounded(seed);
    if weakest(seed, surfaces) >= required {
        return seed;
    }
    let (mut fails, mut passes) = (to_oklab(seed).l, if dark { 1.0 } else { 0.0 });
    for _ in 0..16 {
        let mid = 0.5 * (fails + passes);
        if weakest(at_lightness(seed, mid), surfaces) >= required {
            passes = mid;
        } else {
            fails = mid;
        }
    }
    at_lightness(seed, passes)
}

/// `preferred` when it reads on `fill`, else black or white, whichever contrasts more.
pub fn ink_on(fill: UiColor, preferred: Option<UiColor>) -> UiColor {
    if let Some(ink) = preferred
        && contrast_ratio(ink, fill) >= WCAG_AA_NORMAL_TEXT
    {
        return ink;
    }
    if contrast_ratio(UiColor::BLACK, fill) >= contrast_ratio(UiColor::WHITE, fill) {
        UiColor::BLACK
    } else {
        UiColor::WHITE
    }
}

/// OKLab lightness of the hover step; pressed is twice as far.
const HOVER_STEP: f32 = 0.05;
/// The smallest lightness difference between neighboring shades that still shows.
const MIN_STEP: f32 = 0.02;

/// The hover and pressed fills of `accent`, one lightness ramp in one direction.
fn stepped(accent: UiColor, ink: UiColor, surfaces: &[UiColor]) -> (UiColor, UiColor) {
    let l = to_oklab(accent).l;
    let away = if relative_luminance(ink) <= relative_luminance(accent) {
        1.0
    } else {
        -1.0
    };
    let ramp = |step: f32| {
        (
            at_lightness(accent, l + step),
            at_lightness(accent, l + 2.0 * step),
        )
    };
    let reads = |(hover, pressed): (UiColor, UiColor)| {
        let (first, second) = (to_oklab(hover).l - l, to_oklab(pressed).l - to_oklab(hover).l);
        first.signum() == second.signum()
            && first.abs().min(second.abs()) >= MIN_STEP
            && weakest(ink, &[hover, pressed]) >= WCAG_AA_NORMAL_TEXT
    };
    // Near black an 8-bit color cannot show the normal step, so a doubled one is tried last.
    let ramps = [1.0, 0.6, 2.0]
        .into_iter()
        .flat_map(|scale| [away, -away].map(|direction| ramp(direction * scale * HOVER_STEP)));
    let mut readable = ramps.filter(|r| reads(*r)).peekable();
    let first = readable.peek().copied();
    readable
        .find(|(hover, pressed)| weakest(*hover, surfaces).min(weakest(*pressed, surfaces)) >= WCAG_AA_ICON)
        .or(first)
        .unwrap_or_else(|| ramp(away * HOVER_STEP))
}

/// The strongest wash of `accent`, up to `alpha`, over which all of `text` reads on every surface.
fn wash(accent: UiColor, ground: &AccentGround<'_>, alpha: f32) -> UiColor {
    let steps = (alpha * 255.0).round() as u8;
    let tint = |step: u8| accent.with_alpha(f32::from(step) / 255.0);
    let reads = |tint: &UiColor| {
        ground
            .surfaces
            .iter()
            .all(|s| weakest(over(*tint, *s), ground.text) >= WCAG_AA_NORMAL_TEXT)
    };
    (1..=steps).rev().map(tint).find(reads).unwrap_or_else(|| tint(1))
}

/// Derives every accent color from `seed` (its alpha is ignored).
pub fn derive(seed: UiColor, ground: &AccentGround<'_>) -> AccentShades {
    let count = ground.surfaces.len().max(1) as f32;
    let mean = ground
        .surfaces
        .iter()
        .map(|s| relative_luminance(*s))
        .sum::<f32>()
        / count;
    // The luminance black and white contrast with equally: sqrt(1.05 * 0.05) - 0.05.
    let dark = mean < 0.179;
    let accent = fitted(
        seed.with_alpha(1.0),
        ground.surfaces,
        ground.accent_contrast,
        dark,
    );
    let on_accent = ink_on(accent, ground.ink);
    let (hover, pressed) = stepped(accent, on_accent, ground.surfaces);
    AccentShades {
        accent,
        on_accent,
        hover,
        on_hover: ink_on(hover, Some(on_accent)),
        pressed,
        on_pressed: ink_on(pressed, Some(on_accent)),
        selection: wash(accent, ground, if dark { 0.28 } else { 0.2 }),
        focus_ring: accent,
    }
}

/// Derives the accent roles of every family whose seed key `table` holds, replacing the role
/// expressions, and returns `(role, seed)` keys. Tokens that refer to a role follow it.
///
/// # Errors
/// [`ResolveError`] when a seed does not resolve to a color or [`NO_SEED`].
pub fn apply_seeds(table: &mut TokenTable) -> Result<Vec<(&'static str, &'static str)>, ResolveError> {
    let mut derived = Vec::new();
    for keys in &ACCENT_FAMILIES {
        if table.get(keys.seed).is_none() {
            continue;
        }
        let seed = match table.resolve(keys.seed)? {
            Value::Color(seed) => seed,
            Value::Text(text) if text == NO_SEED => continue,
            other => {
                return Err(ResolveError::Type {
                    key: keys.seed.to_owned(),
                    expected: "color",
                    found: other.kind(),
                });
            }
        };
        let ink = color(table, keys.on_accent);
        table.insert(keys.accent, Expr::Literal(Value::Color(seed)));
        // A surface may be mixed from the accent, so the second round measures the surfaces the
        // first round's accent gives.
        for _ in 0..2 {
            let backdrop = keys.surfaces.first().and_then(|k| color(table, k));
            let base = over(backdrop.unwrap_or(UiColor::BLACK), UiColor::BLACK);
            let surfaces: Vec<UiColor> = keys
                .surfaces
                .iter()
                .filter_map(|k| color(table, k))
                .map(|s| over(s, base))
                .collect();
            let text: Vec<UiColor> = keys.text.iter().filter_map(|k| color(table, k)).collect();
            let shades = derive(
                seed,
                &AccentGround {
                    surfaces: &surfaces,
                    text: &text,
                    ink,
                    accent_contrast: keys.accent_contrast,
                },
            );
            for (key, value) in [
                (keys.accent, shades.accent),
                (keys.on_accent, shades.on_accent),
                (keys.hover, shades.hover),
                (keys.on_hover, shades.on_hover),
                (keys.pressed, shades.pressed),
                (keys.on_pressed, shades.on_pressed),
                (keys.selection, shades.selection),
                (keys.focus_ring, shades.focus_ring),
            ] {
                table.insert(key, Expr::Literal(Value::Color(value)));
            }
        }
        for key in keys.same_as_accent {
            table.insert(*key, Expr::Ref(keys.accent.to_owned()));
        }
        derived.extend(keys.roles().map(|role| (role, keys.seed)));
    }
    Ok(derived)
}

/// The color of `key`. A missing or broken token counts as absent: the full resolve that follows
/// reports the broken ones with their paths.
fn color(table: &TokenTable, key: &str) -> Option<UiColor> {
    table.resolve(key).ok().and_then(|v| v.as_color())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(pairs: &[(&str, &str)]) -> TokenTable {
        let mut t = TokenTable::default();
        for (key, value) in pairs {
            t.insert(*key, Expr::parse(value).expect("test expression"));
        }
        t
    }

    fn hex(table: &TokenTable, key: &str) -> Option<String> {
        color(table, key).map(to_hex)
    }

    #[test]
    fn without_a_seed_the_table_is_untouched() {
        let before = table(&[("color.accent", "#3d9df0"), ("color.bg", "#0b1220")]);
        for seed in [None, Some(NO_SEED)] {
            let mut after = before.clone();
            if let Some(seed) = seed {
                after.insert(UI_ACCENT.seed, Expr::parse(seed).expect("none"));
            }
            assert_eq!(apply_seeds(&mut after), Ok(Vec::new()));
            assert_eq!(hex(&after, "color.accent").as_deref(), Some("#3d9df0"));
            assert!(after.get("color.accent-hover").is_none());
        }
    }

    #[test]
    fn dependents_and_tinted_surfaces_follow_the_seed() {
        let mut t = table(&[
            ("accent.seed", "#402060"),
            ("accent.signal", "#ffffff"),
            ("accent.link", "#00ff00"),
            ("surface.ground", "mix(#101010, @accent.signal, 0.1)"),
            ("text.primary", "#ffffff"),
            ("chrome.tab", "@accent.link"),
        ]);
        let derived = apply_seeds(&mut t).expect("seed");
        assert!(derived.contains(&("accent.link", "accent.seed")));
        let accent = color(&t, "accent.signal").expect("accent");
        let ground = color(&t, "surface.ground").expect("ground");
        assert!(
            contrast_ratio(accent, ground) >= 4.4,
            "{}",
            contrast_ratio(accent, ground)
        );
        assert_eq!(hex(&t, "chrome.tab"), hex(&t, "accent.signal"));
    }

    #[test]
    fn a_seed_that_is_not_a_color_names_its_key() {
        let mut t = table(&[("color.accent-seed", "120ms")]);
        assert!(matches!(
            apply_seeds(&mut t),
            Err(ResolveError::Type { key, expected: "color", .. }) if key == "color.accent-seed"
        ));
    }

    #[test]
    fn white_and_black_accents_step_toward_their_ink() {
        for (seed, surface, up) in [("#ffffff", "#0b0b0c", false), ("#000000", "#f7f5f0", true)] {
            let parse = |s| parse_hex_color(s).expect("hex");
            let shades = derive(
                parse(seed),
                &AccentGround {
                    surfaces: &[parse(surface)],
                    text: &[],
                    ink: None,
                    accent_contrast: 4.5,
                },
            );
            assert_eq!(to_hex(shades.accent), seed);
            let l = [shades.accent, shades.hover, shades.pressed].map(|c| to_oklab(c).l);
            assert_eq!([l[1] > l[0], l[2] > l[1]], [up, up], "{seed}: {l:?}");
        }
    }
}
