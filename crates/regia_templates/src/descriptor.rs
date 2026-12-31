// SPDX-License-Identifier: MPL-2.0
//! The template descriptor, `template.ron` (`docs/specs/143` § 3.4, `docs/specs/61` § 2.2).
//!
//! Every template folder holds one `template.ron`: its id and spellings, the title and summary the
//! gallery and `regia new --list-templates` show, whether it is 2D or 3D, the gameplay variants it can
//! create, the thumbnail path, the platforms and the smoke test. The crate compiles the files in
//! (see [`crate::descriptors`]); the text form is `docs/formats/template-ron.md`.

use serde::{Deserialize, Serialize};

/// The format name `cargo xtask check-formats` lists `template.ron` under.
pub const TEMPLATE_DESCRIPTOR_FORMAT: &str = "template-descriptor";

/// The current `template.ron` format version.
pub const TEMPLATE_DESCRIPTOR_FORMAT_VERSION: u32 = 1;

/// The largest `template.ron` text the parser reads; a descriptor is a few hundred bytes.
pub const MAX_TEMPLATE_DESCRIPTOR_BYTES: usize = 64 * 1024;

/// The platform names a descriptor may list (the `regia package --platform` names plus `deck` and
/// `web`).
pub const TEMPLATE_PLATFORMS: &[&str] = &["linux", "windows", "macos", "android", "ios", "deck", "web"];

/// One template's descriptor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TemplateDescriptor {
    /// The format version, [`TEMPLATE_DESCRIPTOR_FORMAT_VERSION`].
    pub format_version: u32,
    /// The canonical id `regia new --template` takes (snake_case).
    pub id: String,
    /// Other spellings that resolve to this template (`first-person`, `empty`); unique across
    /// every descriptor and never equal to an id.
    #[serde(default)]
    pub aliases: Vec<String>,
    /// The gallery card title.
    pub title: String,
    /// One line: what `regia new --list-templates` prints and what an assistant reads to the user.
    pub summary: String,
    /// What sort of template this is.
    pub kind: TemplateKind,
    /// 2D or 3D (the tag `docs/specs/86` § 20.3 uses).
    pub dimension: Dimension,
    /// The gameplay variants this template can create; the first is the default.
    pub gameplay: Vec<Gameplay>,
    /// `true`: shown in the gallery's main row; `false`: listed under "More".
    pub gallery: bool,
    /// The gallery thumbnail, a 512x288 PNG, relative to the template folder.
    pub thumbnail: String,
    /// The platforms a project from this template builds for, from [`TEMPLATE_PLATFORMS`].
    pub platforms: Vec<String>,
    /// Feature tags the gallery can filter on (`3d`, `character`, `net`).
    #[serde(default)]
    pub features: Vec<String>,
    /// The starter content a new project gets unless the user picks otherwise.
    pub starter_default: StarterDefault,
    /// Creation options this template forces or hides.
    #[serde(default)]
    pub constraints: Vec<TemplateConstraint>,
    /// The smoke test, relative to the project root; `None` when the smoke is the default run of
    /// the template's executable for a few frames.
    #[serde(default)]
    pub smoke: Option<String>,
    /// The oldest engine version that can create this template (`major.minor.patch`).
    pub min_engine: String,
}

/// What sort of template a descriptor describes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TemplateKind {
    /// An empty project: a level, a camera, no gameplay.
    Blank,
    /// A small playable game.
    Game,
    /// The smallest app: one crate, one `main.rs`, no editor.
    Minimal,
    /// A dedicated server and a client of one shared simulation.
    Networked,
}

/// Whether a template is 2D or 3D.
///
/// Written as the string `"2d"` or `"3d"`: a RON identifier cannot start with a digit, so a plain
/// unit variant would only read and write as the raw identifier `r#3d`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub enum Dimension {
    /// A 2D template (orthographic camera, sprites and tilemaps).
    TwoD,
    /// A 3D template.
    ThreeD,
}

impl TryFrom<String> for Dimension {
    type Error = String;

    fn try_from(tag: String) -> Result<Self, String> {
        Self::ALL
            .into_iter()
            .find(|d| d.as_str() == tag)
            .ok_or_else(|| format!("dimension `{tag}` is not \"2d\" or \"3d\""))
    }
}

impl From<Dimension> for String {
    fn from(dimension: Dimension) -> Self {
        dimension.as_str().to_string()
    }
}

impl Dimension {
    /// Every dimension, in tag order.
    pub const ALL: [Self; 2] = [Self::TwoD, Self::ThreeD];

    /// The tag as written in `template.ron` and in the `--list-templates --json` rows.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::TwoD => "2d",
            Self::ThreeD => "3d",
        }
    }
}

/// A gameplay variant a template can create (`docs/specs/143` § 4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Gameplay {
    /// Gameplay built from logic graphs and kit nodes.
    Visual,
    /// Gameplay written in the game crate's Rust.
    Rust,
}

impl Gameplay {
    /// The lowercase name used in the `--list-templates --json` rows and on the command line.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Visual => "visual",
            Self::Rust => "rust",
        }
    }
}

/// The starter content a new project gets by default.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum StarterDefault {
    /// No starter content.
    None,
    /// The named starter pack class (`core`, `core_2d`).
    Pack(String),
}

/// A creation option the template forces to one value or hides.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TemplateConstraint {
    /// The option name (`starter`, `platforms`, `gameplay`).
    pub option: String,
    /// What the template does with it.
    pub rule: ConstraintRule,
}

/// What a template does with one creation option.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ConstraintRule {
    /// The option always takes this value.
    Force(String),
    /// The option is not offered.
    Hidden,
}

/// Why a `template.ron` text was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TemplateDescriptorError {
    /// The text is longer than [`MAX_TEMPLATE_DESCRIPTOR_BYTES`].
    #[error("template.ron is {0} bytes, more than the {MAX_TEMPLATE_DESCRIPTOR_BYTES}-byte limit")]
    TooLarge(usize),
    /// The text is not a `TemplateDescriptor(...)` of this format.
    #[error("template.ron does not parse: {0}")]
    Parse(String),
    /// The file was written by a newer engine.
    #[error(
        "template.ron format_version {0} is newer than this engine reads ({TEMPLATE_DESCRIPTOR_FORMAT_VERSION})"
    )]
    NewerVersion(u32),
    /// The format version is not one this engine knows.
    #[error("template.ron format_version {0} is not supported")]
    UnsupportedVersion(u32),
    /// The descriptor parsed but breaks a rule of the format.
    #[error("template.ron is invalid: {0}")]
    Invalid(String),
    /// The descriptor could not be written as RON.
    #[error("template.ron could not be written: {0}")]
    Encode(String),
}

/// Whether `id` is a canonical template id: non-empty lowercase ASCII letters, digits and `_`,
/// starting with a letter.
fn is_snake_id(id: &str) -> bool {
    id.chars().next().is_some_and(|c| c.is_ascii_lowercase())
        && id
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

/// Whether `alias` is an acceptable spelling: non-empty lowercase ASCII letters, digits, `_` and `-`.
fn is_alias(alias: &str) -> bool {
    !alias.is_empty()
        && alias
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
}

/// Whether `path` is a relative path with `/` separators and no `..` component.
fn is_relative_path(path: &str) -> bool {
    !path.is_empty()
        && !path.starts_with('/')
        && !path.contains('\\')
        && path.as_bytes().get(1) != Some(&b':')
        && path.split('/').all(|part| !part.is_empty() && part != "..")
}

/// Whether `version` is `major.minor.patch` with decimal parts.
fn is_engine_version(version: &str) -> bool {
    let parts: Vec<&str> = version.split('.').collect();
    parts.len() == 3
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()))
}

/// The rule checks of one parsed descriptor: an empty list means it is valid.
#[must_use]
pub fn descriptor_problems(descriptor: &TemplateDescriptor) -> Vec<String> {
    let mut problems = Vec::new();
    if !is_snake_id(&descriptor.id) {
        problems.push(format!("id `{}` is not snake_case", descriptor.id));
    }
    for alias in &descriptor.aliases {
        if !is_alias(alias) {
            problems.push(format!(
                "alias `{alias}` is not lowercase letters, digits, `_` or `-`"
            ));
        }
        if *alias == descriptor.id {
            problems.push(format!("alias `{alias}` repeats the id"));
        }
    }
    if descriptor.title.trim().is_empty() {
        problems.push("title is empty".into());
    }
    if descriptor.summary.trim().is_empty() || descriptor.summary.contains('\n') {
        problems.push("summary must be one non-empty line".into());
    }
    if descriptor.gameplay.is_empty() {
        problems.push("gameplay lists no variant".into());
    }
    for (i, variant) in descriptor.gameplay.iter().enumerate() {
        if descriptor.gameplay[..i].contains(variant) {
            problems.push(format!("gameplay lists `{}` twice", variant.as_str()));
        }
    }
    if !is_relative_path(&descriptor.thumbnail) {
        problems.push(format!(
            "thumbnail `{}` is not a relative path",
            descriptor.thumbnail
        ));
    } else if !descriptor.thumbnail.ends_with(".png") {
        problems.push(format!("thumbnail `{}` is not a .png", descriptor.thumbnail));
    }
    if descriptor.platforms.is_empty() {
        problems.push("platforms is empty".into());
    }
    for platform in &descriptor.platforms {
        if !TEMPLATE_PLATFORMS.contains(&platform.as_str()) {
            problems.push(format!(
                "platform `{platform}` is not one of {TEMPLATE_PLATFORMS:?}"
            ));
        }
    }
    if let Some(smoke) = &descriptor.smoke
        && !is_relative_path(smoke)
    {
        problems.push(format!("smoke `{smoke}` is not a relative path"));
    }
    if !is_engine_version(&descriptor.min_engine) {
        problems.push(format!(
            "min_engine `{}` is not major.minor.patch",
            descriptor.min_engine
        ));
    }
    problems
}

/// Reads only the `format_version` field, so a newer file is refused by version before its other
/// fields are judged. It carries the descriptor's struct name because RON refuses a named struct
/// whose name differs from the type being read.
#[derive(Deserialize)]
#[serde(rename = "TemplateDescriptor")]
struct VersionProbe {
    format_version: u32,
}

/// Parses and checks one `template.ron` text.
///
/// # Errors
///
/// [`TemplateDescriptorError::TooLarge`], [`TemplateDescriptorError::Parse`],
/// [`TemplateDescriptorError::NewerVersion`], [`TemplateDescriptorError::UnsupportedVersion`] or
/// [`TemplateDescriptorError::Invalid`] (every rule of [`descriptor_problems`], joined).
pub fn parse_template_descriptor(text: &str) -> Result<TemplateDescriptor, TemplateDescriptorError> {
    if text.len() > MAX_TEMPLATE_DESCRIPTOR_BYTES {
        return Err(TemplateDescriptorError::TooLarge(text.len()));
    }
    let options = ron::Options::default().with_recursion_limit(32);
    // The probe skips the other fields, so it reads a newer file's version before its shape.
    if let Ok(probe) = options.from_str::<VersionProbe>(text) {
        let version = probe.format_version;
        if version > TEMPLATE_DESCRIPTOR_FORMAT_VERSION {
            return Err(TemplateDescriptorError::NewerVersion(version));
        }
        if version != TEMPLATE_DESCRIPTOR_FORMAT_VERSION {
            return Err(TemplateDescriptorError::UnsupportedVersion(version));
        }
    }
    let descriptor: TemplateDescriptor = options
        .from_str(text)
        .map_err(|e| TemplateDescriptorError::Parse(e.to_string()))?;
    let problems = descriptor_problems(&descriptor);
    if !problems.is_empty() {
        return Err(TemplateDescriptorError::Invalid(problems.join("; ")));
    }
    Ok(descriptor)
}

/// Writes `descriptor` as `template.ron` text that [`parse_template_descriptor`] reads back equal.
///
/// # Errors
///
/// [`TemplateDescriptorError::Encode`] when RON cannot encode it.
pub fn write_template_descriptor(descriptor: &TemplateDescriptor) -> Result<String, TemplateDescriptorError> {
    let pretty: ron::ser::PrettyConfig = Default::default();
    let mut text = ron::ser::to_string_pretty(descriptor, pretty.new_line("\n").struct_names(true))
        .map_err(|e| TemplateDescriptorError::Encode(e.to_string()))?;
    text.push('\n');
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    const GOOD: &str = r#"TemplateDescriptor(
        format_version: 1,
        id: "platformer_2d",
        aliases: ["platformer-2d"],
        title: "2D platformer",
        summary: "Run and jump across a tile level, collect coins, reach the goal.",
        kind: Game,
        dimension: "2d",
        gameplay: [Visual, Rust],
        gallery: true,
        thumbnail: "assets/thumbnail.png",
        platforms: ["linux", "windows", "macos", "android", "ios", "deck", "web"],
        features: ["2d", "logic", "kit"],
        starter_default: Pack("core_2d"),
        constraints: [(option: "starter", rule: Hidden)],
        smoke: Some("tests/smoke.functest.ron"),
        min_engine: "0.9.4",
    )"#;

    /// The spec 143 § 3.4 example parses with every field in place.
    #[test]
    fn the_spec_example_parses() {
        let d = parse_template_descriptor(GOOD).expect("parse");
        assert_eq!(d.id, "platformer_2d");
        assert_eq!(d.dimension, Dimension::TwoD);
        assert_eq!(d.gameplay, [Gameplay::Visual, Gameplay::Rust]);
        assert_eq!(d.starter_default, StarterDefault::Pack("core_2d".into()));
        assert_eq!(d.constraints[0].rule, ConstraintRule::Hidden);
        let none = GOOD.replace("Pack(\"core_2d\")", "None");
        let d = parse_template_descriptor(&none).expect("parse None");
        assert_eq!(d.starter_default, StarterDefault::None);
    }

    /// The writer's text reads back equal and writes the dimension as the quoted tag.
    #[test]
    fn written_descriptors_read_back_equal() {
        let d = parse_template_descriptor(GOOD).expect("parse");
        let text = write_template_descriptor(&d).expect("write");
        assert!(text.contains("dimension: \"2d\""), "{text}");
        assert!(text.starts_with("TemplateDescriptor("), "{text}");
        let again = parse_template_descriptor(&text).expect("read back");
        assert_eq!(again, d);
        assert_eq!(write_template_descriptor(&again).expect("write again"), text);
    }

    /// A newer file is refused by version even when it carries fields this engine does not know.
    #[test]
    fn versions_are_checked_before_the_shape() {
        let newer = GOOD
            .replace("format_version: 1", "format_version: 2")
            .replace("min_engine", "brand_new: 1, min_engine");
        assert_eq!(
            parse_template_descriptor(&newer),
            Err(TemplateDescriptorError::NewerVersion(2))
        );
        let older = GOOD.replace("format_version: 1", "format_version: 0");
        assert_eq!(
            parse_template_descriptor(&older),
            Err(TemplateDescriptorError::UnsupportedVersion(0))
        );
        let unknown_field = GOOD.replace("min_engine", "brand_new: 1, min_engine");
        assert!(matches!(
            parse_template_descriptor(&unknown_field),
            Err(TemplateDescriptorError::Parse(_))
        ));
    }

    /// Each rule of the format is enforced after a successful parse.
    #[test]
    fn rule_breaks_are_invalid() {
        for (from, to, needle) in [
            ("id: \"platformer_2d\"", "id: \"Platformer\"", "snake_case"),
            ("[\"platformer-2d\"]", "[\"platformer_2d\"]", "repeats the id"),
            ("gameplay: [Visual, Rust]", "gameplay: []", "no variant"),
            ("gameplay: [Visual, Rust]", "gameplay: [Rust, Rust]", "twice"),
            (
                "\"assets/thumbnail.png\"",
                "\"../thumbnail.png\"",
                "relative path",
            ),
            ("\"assets/thumbnail.png\"", "\"assets/thumbnail.jpg\"", ".png"),
            ("\"deck\", \"web\"", "\"deck\", \"amiga\"", "amiga"),
            ("\"0.9.4\"", "\"0.9\"", "major.minor.patch"),
            ("title: \"2D platformer\"", "title: \" \"", "title"),
        ] {
            let text = GOOD.replace(from, to);
            assert_ne!(text, GOOD, "{from}");
            match parse_template_descriptor(&text) {
                Err(TemplateDescriptorError::Invalid(why)) => assert!(why.contains(needle), "{why}"),
                other => panic!("{from} -> {to}: {other:?}"),
            }
        }
        let bad_dimension = GOOD.replace("\"2d\"", "\"4d\"");
        assert!(matches!(
            parse_template_descriptor(&bad_dimension),
            Err(TemplateDescriptorError::Parse(_))
        ));
    }

    /// Fuzz-style coverage of the frozen format: truncations, byte flips and oversized input of a
    /// valid descriptor return an error or a descriptor, never a panic.
    #[test]
    fn template_ron_never_panics() {
        let bytes = GOOD.as_bytes();
        for cut in 0..bytes.len() {
            if let Ok(text) = std::str::from_utf8(&bytes[..cut]) {
                let _ = parse_template_descriptor(text);
            }
        }
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        for _ in 0..2000 {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            let mut copy = bytes.to_vec();
            let at = (state % copy.len() as u64) as usize;
            let pool = b"()[]\":,0aZ\\ \n";
            copy[at] = pool[(state >> 32) as usize % pool.len()];
            if let Ok(text) = std::str::from_utf8(&copy) {
                let _ = parse_template_descriptor(text);
            }
        }
        let deep = format!("{}{}", "[".repeat(10_000), "]".repeat(10_000));
        assert!(parse_template_descriptor(&deep).is_err());
        let big = "x".repeat(MAX_TEMPLATE_DESCRIPTOR_BYTES + 1);
        assert_eq!(
            parse_template_descriptor(&big),
            Err(TemplateDescriptorError::TooLarge(big.len()))
        );
    }
}
