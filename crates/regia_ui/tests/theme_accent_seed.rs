// SPDX-License-Identifier: MPL-2.0
//! One accent seed per theme: every accent role is derived from it. The property test runs a spread
//! of seeds through every mode of the two built-in token files and checks that each derived shade's
//! ink reaches 4.5:1, that the shades keep their order, and that secondary text survives the
//! selection tint.

use std::path::Path;

use regia_ui::UiColor;
use regia_ui::design_tokens::{DesignTokenFile, ResolvedMode, UiThemeTokens};
use regia_ui::theme_color_ops::{Oklab, contrast_ratio, from_oklab, to_hex, to_oklab};
use regia_ui::theme_file::{ResolvedTheme, TokenValue};
use regia_ui::theme_lint::pair_ratio;
use regia_ui::theme_resolve::builtin_theme_set;

/// The accent role keys of one token family.
struct Family {
    seed: &'static str,
    accent: &'static str,
    hover: &'static str,
    pressed: &'static str,
    selection: &'static str,
    focus_ring: &'static str,
    /// `(fill, ink)` pairs.
    inks: [(&'static str, &'static str); 3],
    surfaces: &'static [&'static str],
    text: &'static str,
    muted: &'static str,
    /// The contrast the accent itself keeps on every surface.
    accent_ratio: f32,
}

const UI: Family = Family {
    seed: "color.accent-seed",
    accent: "color.accent",
    hover: "color.accent-hover",
    pressed: "color.accent-pressed",
    selection: "color.selection",
    focus_ring: "color.focus-ring",
    inks: [
        ("color.accent", "color.on-accent"),
        ("color.accent-hover", "color.on-accent-hover"),
        ("color.accent-pressed", "color.on-accent-pressed"),
    ],
    surfaces: &[
        "color.bg",
        "color.surface",
        "color.surface-raised",
        "color.surface-overlay",
        "color.surface-sunken",
    ],
    text: "color.text",
    muted: "color.text-muted",
    accent_ratio: 3.0,
};

const BRAND: Family = Family {
    seed: "accent.seed",
    accent: "accent.signal",
    hover: "accent.hover",
    pressed: "accent.pressed",
    selection: "accent.selection",
    focus_ring: "accent.focus_ring",
    inks: [
        ("accent.signal", "accent.on_signal"),
        ("accent.hover", "accent.on_hover"),
        ("accent.pressed", "accent.on_pressed"),
    ],
    surfaces: &[
        "surface.ground",
        "surface.panel",
        "surface.raised",
        "surface.well",
        "surface.shade",
        "surface.code",
    ],
    text: "text.primary",
    muted: "text.muted",
    accent_ratio: 4.5,
};

/// `file` with `seed` set for every mode, through the file's own text form.
fn seeded(file: &DesignTokenFile, key: &str, seed: &str) -> DesignTokenFile {
    let mut file = file.clone();
    file.semantic
        .insert(key.to_owned(), TokenValue::Text(seed.to_owned()));
    let text = file.to_ron_string().expect("token file text");
    DesignTokenFile::from_ron_str(&text).expect("a seeded file parses")
}

/// The built-in game UI tokens and the editor's brand tokens, with their families.
fn files() -> [(DesignTokenFile, &'static Family); 2] {
    let brand =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../regia_style/assets/themes/regia-brand.tokens.ron");
    [
        (DesignTokenFile::builtin_ui().clone(), &UI),
        (
            DesignTokenFile::load_file(&brand).expect("the brand token file"),
            &BRAND,
        ),
    ]
}

/// Sixteen hues at four lightnesses and two chromas, plus the corners of the sRGB cube and grays.
fn seeds() -> Vec<String> {
    let mut out: Vec<String> = [
        "#000000", "#ffffff", "#ff0000", "#00ff00", "#0000ff", "#ffff00", "#00ffff", "#ff00ff", "#808080",
        "#767676", "#3d9df0", "#1d6fc4",
    ]
    .map(str::to_owned)
    .to_vec();
    for hue in 0..16_u8 {
        let angle = f32::from(hue) * std::f32::consts::TAU / 16.0;
        for l in [0.25, 0.45, 0.65, 0.85] {
            for chroma in [0.05, 0.16] {
                out.push(to_hex(from_oklab(Oklab {
                    l,
                    a: chroma * angle.cos(),
                    b: chroma * angle.sin(),
                    alpha: 1.0,
                })));
            }
        }
    }
    out
}

fn color(mode: &ResolvedMode, key: &str) -> Result<UiColor, String> {
    mode.color(key).ok_or_else(|| format!("no `{key}`"))
}

/// Every rule a derived accent set keeps, as a list of what broke.
fn broken(mode: &ResolvedMode, family: &Family, seed: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut check = |result: Result<Option<String>, String>| match result {
        Ok(None) => {}
        Ok(Some(problem)) | Err(problem) => {
            out.push(format!("{} {} seed {seed}: {problem}", mode.theme, mode.mode));
        }
    };
    let need = |label: String, ratio: f32, required: f32| {
        (ratio < required).then(|| format!("{label} {ratio:.2} < {required}"))
    };
    for (fill, ink) in family.inks {
        check((|| {
            let ratio = contrast_ratio(color(mode, ink)?, color(mode, fill)?);
            Ok(need(format!("{ink} on {fill}"), ratio, 4.5))
        })());
    }
    // A button keeps one label color across its states, so the base ink has to hold on all three.
    for fill in [family.hover, family.pressed] {
        check((|| {
            let ink = family.inks[0].1;
            let ratio = contrast_ratio(color(mode, ink)?, color(mode, fill)?);
            Ok(need(format!("{ink} on {fill}"), ratio, 4.5))
        })());
    }
    check((|| {
        let l = |key: &str| Ok::<f32, String>(to_oklab(color(mode, key)?).l);
        let (accent, hover, pressed) = (l(family.accent)?, l(family.hover)?, l(family.pressed)?);
        let (first, second) = (hover - accent, pressed - hover);
        let ordered = first.signum() == second.signum() && first.abs().min(second.abs()) >= 0.02;
        Ok((!ordered).then(|| {
            format!("shades out of order: accent {accent:.3}, hover {hover:.3}, pressed {pressed:.3}")
        }))
    })());
    for surface in family.surfaces {
        check((|| {
            let ground = color(mode, surface)?;
            let ratio = contrast_ratio(color(mode, family.accent)?, ground);
            Ok(need(
                format!("{} on {surface}", family.accent),
                ratio,
                family.accent_ratio,
            ))
        })());
        check((|| {
            let ratio = contrast_ratio(color(mode, family.focus_ring)?, color(mode, surface)?);
            Ok(need(format!("{} on {surface}", family.focus_ring), ratio, 3.0))
        })());
        for text in [family.text, family.muted] {
            check((|| {
                let wash = color(mode, family.selection)?;
                let ratio = pair_ratio(color(mode, text)?, wash, Some(color(mode, surface)?));
                Ok(need(
                    format!("{text} on {} over {surface}", family.selection),
                    ratio,
                    4.5,
                ))
            })());
        }
    }
    out
}

#[test]
fn every_seed_gives_readable_ordered_shades_in_every_mode() {
    let mut problems = Vec::new();
    for (file, family) in files() {
        for seed in seeds() {
            let file = seeded(&file, family.seed, &seed);
            for mode in file.mode_names() {
                let resolved = file.resolve_mode(Some(&mode)).expect("a seeded mode resolves");
                problems.extend(broken(&resolved, family, &seed));
            }
        }
    }
    assert!(
        problems.is_empty(),
        "{} problems, first: {:#?}",
        problems.len(),
        &problems[..problems.len().min(12)]
    );
}

#[test]
fn a_seed_that_already_reads_is_the_accent_unchanged() {
    for (file, family) in files() {
        for (mode, seed) in [("dark", "#ff9f43"), ("light", "#7a2f9e")] {
            let resolved = seeded(&file, family.seed, seed)
                .resolve_mode(Some(mode))
                .expect("resolve");
            assert_eq!(
                resolved.color(family.accent).map(to_hex).as_deref(),
                Some(seed),
                "{} {mode}",
                file.name
            );
        }
    }
}

#[test]
fn a_theme_file_seed_restyles_the_accent_roles_and_lints_clean() {
    let mut set = builtin_theme_set();
    let before = set.resolve("regia-dark", None).expect("regia-dark");
    set.load_ron(
        r##"(format_version: 2, name: "mine", extends: Some("regia-dark"),
            tokens: {"color.accent-seed": "#e0487a"})"##,
        "mine.theme.ron",
    )
    .expect("theme file");
    assert_eq!(set.unknown_token_keys("mine"), Vec::<String>::new());
    let after = set.resolve("mine", None).expect("mine");
    let hex = |theme: &ResolvedTheme, key: &str| theme.color(key).map(to_hex);
    assert_eq!(hex(&after, "color.accent").as_deref(), Some("#e0487a"));
    for key in [
        "color.accent-hover",
        "color.accent-pressed",
        "color.selection",
        "color.focus-ring",
        "color.info",
    ] {
        assert_ne!(hex(&after, key), hex(&before, key), "{key} follows the seed");
    }
    assert_eq!(hex(&after, "color.surface"), hex(&before, "color.surface"));
}

#[test]
fn a_seed_that_is_not_a_color_is_an_error() {
    let file = seeded(DesignTokenFile::builtin_ui(), UI.seed, "12px wide");
    assert!(file.resolve_mode(Some("dark")).is_err());
}
