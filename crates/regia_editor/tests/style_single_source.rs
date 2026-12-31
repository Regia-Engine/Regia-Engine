// SPDX-License-Identifier: MPL-2.0
//! The style crate is the only definition of a theme value (ADR-16640): the editor's sources are
//! scanned for color and metric literals that repeat a value `regia_style` owns, and for public
//! types and constants of the theme modules that share a name with one of the crate's.
//!
//! A repeated value is read from the crate instead (`ThemeTokens::piercing_graphite()`,
//! `ThemeMetrics::egui_stock()`), so an edit of the brand token file reaches every user. Values that
//! repeat a brand color without meaning it are listed in [`ALLOWED`] with the reason.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use regia_style::brand::builtin_brand_tokens;
use regia_style::metrics::ThemeMetrics;
use regia_style::tokens::TokenValue;

/// `(file under src, item, reason)`: items that may hold a literal equal to a value of the crate.
const ALLOWED: &[(&str, &str, &str)] = &[
    (
        "theme.rs",
        "regia_default",
        "the classic look: what absent keys of a version 1 theme file mean, so it must not follow the brand",
    ),
    (
        "theme.rs",
        "DATA_KIND_DEFAULTS",
        "the classic look's pin colors, for the same reason",
    ),
    ("viewport.rs", "GRID_MAJOR", CLASSIC_OVERLAY),
    ("viewport.rs", "GRID_MINOR", CLASSIC_OVERLAY),
    ("viewport.rs", "GIZMO_X", CLASSIC_OVERLAY),
    ("viewport.rs", "GIZMO_Y", CLASSIC_OVERLAY),
    ("viewport.rs", "GIZMO_Z", CLASSIC_OVERLAY),
    ("viewport.rs", "GIZMO_RING", CLASSIC_OVERLAY),
    ("overlays.rs", "SELECTION_OUTLINE", CLASSIC_OVERLAY),
    ("overlays.rs", "BOUNDS", CLASSIC_OVERLAY),
    ("overlays.rs", "ICON_LIGHT", CLASSIC_OVERLAY),
    ("overlays.rs", "ICON_CAMERA", CLASSIC_OVERLAY),
    ("overlays.rs", "ICON_DECAL", CLASSIC_OVERLAY),
    ("overlays.rs", "ICON_AUDIO", CLASSIC_OVERLAY),
    ("audio_gizmo.rs", "AUDIO_MIN", CLASSIC_OVERLAY),
    ("audio_gizmo.rs", "AUDIO_MAX", CLASSIC_OVERLAY),
    ("audio_gizmo.rs", "AUDIO_CONE", CLASSIC_OVERLAY),
    ("audio_gizmo.rs", "REVERB_ZONE", CLASSIC_OVERLAY),
    (
        "asset_viewer.rs",
        "waveform_image",
        "the waveform picture's own color, not a theme color",
    ),
    (
        "kit_view.rs",
        "SOCKET",
        "the kit socket marker's own color, not a theme color",
    ),
    (
        "canvas_keys.rs",
        "FOCUS_RING_WIDTH",
        "the ring of a painted canvas item, not of a widget",
    ),
];

const CLASSIC_OVERLAY: &str = "names one color of the classic look's overlay table";

/// The modules that make up the editor's theme and icon surface.
const THEME_MODULES: &[&str] = &["theme.rs", "design_tokens.rs", "icons.rs", "controls.rs"];

/// A literal in the editor that repeats a value of the crate.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Repeat {
    file: String,
    line: usize,
    item: String,
    value: String,
    owner: String,
}

/// The values `regia_style` owns: brand colors by `rrggbb` and metrics by field name.
struct Owned {
    colors: BTreeMap<String, String>,
    metrics: Vec<(String, f64)>,
}

impl Owned {
    fn read() -> Self {
        let mut colors = BTreeMap::new();
        for (key, value) in &builtin_brand_tokens().primitives {
            // Pure white and black are not brand values: any code may use them.
            if let TokenValue::Text(text) = value
                && let Some(hex) = hex_literal(text)
                && hex != "ffffff"
                && hex != "000000"
            {
                colors.entry(hex).or_insert_with(|| key.clone());
            }
        }
        // The derived `Debug` text lists every field, so a new metric is covered without an edit here.
        let metrics = [ThemeMetrics::brand_default(), ThemeMetrics::egui_stock()]
            .iter()
            .flat_map(|metrics| {
                format!("{metrics:?}")
                    .trim_start_matches("ThemeMetrics { ")
                    .trim_end_matches(" }")
                    .split(", ")
                    .filter_map(|field| {
                        let (name, value) = field.split_once(": ")?;
                        Some((name.to_owned(), value.parse().ok()?))
                    })
                    .collect::<Vec<_>>()
            })
            .collect();
        Self { colors, metrics }
    }

    /// The metric field a constant repeats: every word of the field is in the name and the value is
    /// one of the crate's two tables.
    fn metric(&self, constant: &str, value: f64) -> Option<&str> {
        let name = constant.to_lowercase();
        let words: BTreeSet<&str> = name.split('_').collect();
        self.metrics
            .iter()
            .find(|(field, owned)| {
                (owned - value).abs() < f64::EPSILON && field.split('_').all(|w| words.contains(w))
            })
            .map(|(field, _)| field.as_str())
    }
}

/// The first `#rrggbb` in `text`, lower case.
fn hex_literal(text: &str) -> Option<String> {
    let start = text.find('#')? + 1;
    let hex = text.get(start..start + 6)?;
    let ends = text[start + 6..]
        .chars()
        .next()
        .is_none_or(|c| !c.is_ascii_hexdigit());
    (ends && hex.chars().all(|c| c.is_ascii_hexdigit())).then(|| hex.to_lowercase())
}

/// An integer literal (`253`, `0xfd`, `0xff_8f_b1`).
fn integer(text: &str) -> Option<u32> {
    let text = text.trim().replace('_', "");
    match text.strip_prefix("0x") {
        Some(hex) => u32::from_str_radix(hex, 16).ok(),
        None => text.parse().ok(),
    }
}

/// Every color literal of a line as `rrggbb`: `from_rgb(r, g, b)`, `0xRRGGBB` and `"#rrggbb"`.
fn color_literals(line: &str) -> Vec<String> {
    let mut found = Vec::new();
    for call in line.split("from_rgb(").skip(1) {
        let channels: Vec<u32> = call
            .split(')')
            .next()
            .unwrap_or_default()
            .split(',')
            .filter_map(integer)
            .collect();
        if let [r, g, b] = channels[..] {
            found.push(format!("{r:02x}{g:02x}{b:02x}"));
        }
    }
    for number in line.split("0x").skip(1) {
        let digits: String = number
            .chars()
            .take_while(|c| c.is_ascii_hexdigit() || *c == '_')
            .filter(|c| *c != '_')
            .collect();
        if digits.len() == 6 {
            found.push(digits.to_lowercase());
        }
    }
    for text in line.split("\"#").skip(1) {
        found.extend(hex_literal(&format!("#{text}")));
    }
    found
}

/// The name of the function, constant or static a line starts, without its visibility.
fn item_name(line: &str) -> Option<&str> {
    let mut rest = line.trim_start();
    if let Some(after) = rest.strip_prefix("pub") {
        rest = after.trim_start();
        if rest.starts_with('(') {
            rest = rest.split_once(')')?.1.trim_start();
        }
    }
    let rest = ["const fn ", "fn ", "const ", "static "]
        .iter()
        .find_map(|keyword| rest.strip_prefix(keyword))?;
    rest.split(|c: char| !c.is_alphanumeric() && c != '_').next()
}

/// The literals of one source file that repeat a value of the crate. The scan stops at the file's
/// test module: a test states the values it expects.
fn repeats(owned: &Owned, file: &str, source: &str) -> Vec<Repeat> {
    let code = source.split("#[cfg(test)]\nmod ").next().unwrap_or(source);
    let mut item = String::new();
    let mut found = Vec::new();
    for (index, line) in code.lines().enumerate() {
        if line.trim_start().starts_with("//") {
            continue;
        }
        if let Some(name) = item_name(line) {
            item = name.to_owned();
        }
        let mut push = |value: String, owner: &str| {
            found.push(Repeat {
                file: file.to_owned(),
                line: index + 1,
                item: item.clone(),
                value,
                owner: owner.to_owned(),
            });
        };
        for color in color_literals(line) {
            if let Some(owner) = owned.colors.get(&color) {
                push(format!("#{color}"), owner);
            }
        }
        if let Some((head, value)) = line.split_once(" = ")
            && head.contains("const ")
            && let Ok(value) = value.trim_end_matches(';').parse::<f64>()
            && let Some(owner) = item_name(line).and_then(|name| owned.metric(name, value))
        {
            push(value.to_string(), owner);
        }
    }
    found
}

/// Every non-test source file under `dir`, with its path below `root`.
fn sources(root: &Path, dir: &Path, out: &mut Vec<(String, String)>) {
    let mut entries: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("{}: {e}", dir.display()))
        .map(|entry| entry.expect("directory entry").path())
        .collect();
    entries.sort();
    for path in entries {
        let stem = path
            .file_stem()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        if stem == "tests" || stem.ends_with("_tests") {
            continue;
        }
        if path.is_dir() {
            sources(root, &path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            let name = path
                .strip_prefix(root)
                .expect("below the root")
                .to_string_lossy()
                .replace('\\', "/");
            let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
            out.push((name, text.replace("\r\n", "\n")));
        }
    }
}

fn crate_sources(relative: &str) -> Vec<(String, String)> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join(relative);
    let mut out = Vec::new();
    sources(&root, &root, &mut out);
    assert!(!out.is_empty(), "no sources under {}", root.display());
    out
}

fn is_allowed(repeat: &Repeat) -> bool {
    ALLOWED
        .iter()
        .any(|(file, item, _)| *file == repeat.file && *item == repeat.item)
}

#[test]
fn the_editor_repeats_no_value_of_the_style_crate() {
    let owned = Owned::read();
    let found: Vec<Repeat> = crate_sources("src")
        .iter()
        .flat_map(|(file, text)| repeats(&owned, file, text))
        .collect();
    let refused: Vec<String> = found
        .iter()
        .filter(|repeat| !is_allowed(repeat))
        .map(|r| {
            format!(
                "src/{}:{}: `{}` repeats {} = {}",
                r.file, r.line, r.item, r.owner, r.value
            )
        })
        .collect();
    assert!(
        refused.is_empty(),
        "these values are defined in regia_style, read them from there:\n{}",
        refused.join("\n")
    );
    // An entry whose literal is gone would hide a later duplicate of the same name.
    let stale: Vec<_> = ALLOWED
        .iter()
        .filter(|(file, item, _)| !found.iter().any(|r| r.file == *file && r.item == *item))
        .collect();
    assert!(stale.is_empty(), "remove these allowed entries: {stale:?}");
}

/// The scan is not passing on nothing: a constant copied back is reported, in each spelling.
#[test]
fn a_value_copied_back_into_the_editor_is_reported() {
    let owned = Owned::read();
    let source = concat!(
        "/// Color32::from_rgb(0xfd, 0xba, 0x74) in a comment is no definition.\n",
        "pub const WARN: Color32 = Color32::from_rgb(0xfd, 0xba, 0x74);\n",
        "pub(crate) const DANGER: Color32 = hex_rgb(0xff_67_67);\n",
        "fn info() -> &'static str {\n",
        "    \"#7AA2FF\"\n",
        "}\n",
        "pub const CONTROL_RADIUS: u8 = 2;\n",
        "pub const CONTAINER_RADIUS: u8 = ThemeMetrics::egui_stock().container_radius;\n",
        "pub const OWN: Color32 = Color32::from_rgb(1, 2, 3);\n",
        "#[cfg(test)]\nmod tests {\n",
        "    const WARN: Color32 = Color32::from_rgb(0xfd, 0xba, 0x74);\n",
        "}\n",
    );
    let found: Vec<(usize, String, String)> = repeats(&owned, "theme.rs", source)
        .into_iter()
        .map(|r| (r.line, r.item, r.owner))
        .collect();
    let expected = [
        (2, "WARN", "palette.status.warn.dark"),
        (3, "DANGER", "palette.status.danger.dark"),
        (5, "info", "palette.status.info.dark"),
        (7, "CONTROL_RADIUS", "control_radius"),
    ]
    .map(|(line, item, owner)| (line, item.to_owned(), owner.to_owned()));
    assert_eq!(found, expected);
}

/// The theme modules re-export the crate's types and constants and define none of the same name.
/// Functions may share a name: the editor's controls wrap the crate's with the active theme.
#[test]
fn the_theme_modules_define_no_type_or_constant_the_crate_exports() {
    let exported = |sources: &[(String, String)]| -> BTreeSet<String> {
        sources
            .iter()
            .flat_map(|(_, text)| {
                text.split("#[cfg(test)]\nmod ")
                    .next()
                    .unwrap_or_default()
                    .lines()
            })
            .filter_map(|line| {
                // Types count at any indent: a macro body defines `Icon`. An indented constant belongs to an
                // `impl` and is not an export of its own.
                let item = line.trim_start().strip_prefix("pub ")?;
                let top_level = line.starts_with("pub ");
                let rest = [
                    ("struct ", true),
                    ("enum ", true),
                    ("type ", true),
                    ("const ", top_level),
                    ("static ", top_level),
                ]
                .iter()
                .find_map(|(keyword, counts)| counts.then(|| item.strip_prefix(keyword)).flatten())?;
                let name = rest.split(|c: char| !c.is_alphanumeric() && c != '_').next()?;
                (name != "fn").then(|| name.to_owned())
            })
            .collect()
    };
    let style = exported(&crate_sources("../regia_style/src"));
    assert!(
        style.contains("ThemeMetrics") && style.contains("Icon"),
        "{style:?}"
    );
    let editor: Vec<_> = crate_sources("src")
        .into_iter()
        .filter(|(file, _)| THEME_MODULES.contains(&file.as_str()))
        .collect();
    assert_eq!(editor.len(), THEME_MODULES.len());
    let twice: Vec<_> = exported(&editor).intersection(&style).cloned().collect();
    assert!(
        twice.is_empty(),
        "defined in the editor and in regia_style: {twice:?}"
    );
}
