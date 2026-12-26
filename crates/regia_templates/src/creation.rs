// SPDX-License-Identifier: MPL-2.0
//! The new-project choices after the template (`docs/specs/143` §§ 3.1–3.2): gameplay, starter
//! content, target platforms and the agent seat.
//!
//! `regia new`, the editor's project browser and the agent methods all build a
//! [`CreationOptions`], resolve it against the template's descriptor with [`resolve_options`], and
//! write the answers into the new project's `Regia.toml` with [`write_manifest_options`]. The CLI
//! and the editor each keep a copy of the scaffolding (the two Tools crates cannot depend on each
//! other); this module is the part they share, so both front ends refuse and write the same things.

use std::path::Path;

use crate::descriptor::{
    ConstraintRule, Dimension, Gameplay, StarterDefault, TEMPLATE_PLATFORMS, TemplateDescriptor,
};

/// A target platform name, one of [`TEMPLATE_PLATFORMS`] (`linux`, `windows`, `macos`, `android`,
/// `ios`, `deck`, `web`).
pub type PlatformId = String;

/// The gameplay variant asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GameplayChoice {
    /// The template's first `gameplay` entry.
    #[default]
    TemplateDefault,
    /// Gameplay built from logic graphs and kit nodes.
    Visual,
    /// Gameplay written in the game crate's Rust.
    Rust,
}

impl GameplayChoice {
    /// Reads `visual`, `rust` or `default`.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "visual" => Some(Self::Visual),
            "rust" => Some(Self::Rust),
            "default" | "" => Some(Self::TemplateDefault),
            _ => None,
        }
    }
}

/// The starter content asked for (`docs/specs/61` § 3).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum StarterChoice {
    /// The template descriptor's `starter_default`.
    #[default]
    TemplateDefault,
    /// Starter content on: the template's default pack, or `core` (3D) / `core_2d` (2D) when the
    /// template has none.
    On,
    /// No starter content.
    None,
    /// The named pack.
    Pack(String),
}

impl StarterChoice {
    /// Reads `on`, `off`, `default` or a pack id.
    #[must_use]
    pub fn parse(text: &str) -> Self {
        match text.trim() {
            "on" | "yes" | "true" => Self::On,
            "off" | "no" | "false" | "none" => Self::None,
            "default" | "" => Self::TemplateDefault,
            pack => Self::Pack(pack.to_string()),
        }
    }
}

/// The agent seat (`docs/specs/143` § 5.1): how far an assistant may act in the project.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AgentSeat {
    /// The assistant drives: it may edit directly.
    Drive,
    /// The assistant proposes; the maker reviews.
    #[default]
    Assist,
    /// No assistant seat.
    Off,
}

impl AgentSeat {
    /// Every seat, from the most to the least access.
    pub const ALL: [Self; 3] = [Self::Drive, Self::Assist, Self::Off];

    /// The value written to `Regia.toml [agent] seat`.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Drive => "drive",
            Self::Assist => "assist",
            Self::Off => "off",
        }
    }

    /// Reads `drive`, `assist` or `off`.
    ///
    /// # Errors
    ///
    /// [`CreationError::SeatInvalid`] for anything else.
    pub fn parse(text: &str) -> Result<Self, CreationError> {
        let wanted = text.trim().to_ascii_lowercase();
        Self::ALL
            .into_iter()
            .find(|seat| seat.as_str() == wanted)
            .ok_or_else(|| CreationError::SeatInvalid(text.to_string()))
    }
}

/// The choices after the template; every field defaults, so a request with none of them creates
/// what the template always created plus the seat.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CreationOptions {
    /// Gameplay variant.
    pub gameplay: GameplayChoice,
    /// Starter content.
    pub starter: StarterChoice,
    /// Target platforms; empty means the host OS ([`host_platform`]), or the template's list when
    /// the template does not build for the host.
    pub platforms: Vec<PlatformId>,
    /// Agent seat.
    pub seat: AgentSeat,
}

impl CreationOptions {
    /// Options from their text spellings (`regia new` flags, agent params); `None` takes the default.
    ///
    /// # Errors
    ///
    /// [`CreationError::GameplayInvalid`] for a gameplay word other than `visual`, `rust` or
    /// `default`; [`CreationError::SeatInvalid`] for a seat other than `drive`, `assist` or `off`.
    pub fn parse(
        gameplay: Option<&str>,
        starter: Option<&str>,
        platforms: Option<&str>,
        seat: Option<&str>,
    ) -> Result<Self, CreationError> {
        let gameplay = match gameplay {
            Some(text) => {
                GameplayChoice::parse(text).ok_or_else(|| CreationError::GameplayInvalid(text.to_string()))?
            }
            None => GameplayChoice::TemplateDefault,
        };
        Ok(Self {
            gameplay,
            starter: starter.map(StarterChoice::parse).unwrap_or_default(),
            platforms: platforms.map(split_platforms).unwrap_or_default(),
            seat: seat.map(AgentSeat::parse).transpose()?.unwrap_or_default(),
        })
    }
}

/// [`CreationOptions`] resolved against one template.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedOptions {
    /// The gameplay variant the project is created with.
    pub gameplay: Gameplay,
    /// The starter pack id, or `None` for no starter content.
    pub starter: Option<String>,
    /// The enabled platforms, in [`TEMPLATE_PLATFORMS`] order.
    pub platforms: Vec<PlatformId>,
    /// The agent seat.
    pub seat: AgentSeat,
}

/// Why a choice was refused. [`CreationError::code`] is the agent error code (`docs/specs/143`
/// § 3.7).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CreationError {
    /// The template has no such gameplay variant.
    #[error("gameplay_unavailable: template `{template}` has no {asked} gameplay (it offers {offered})")]
    GameplayUnavailable {
        /// Template id.
        template: String,
        /// The variant asked for.
        asked: &'static str,
        /// The variants the template offers, comma separated.
        offered: String,
    },
    /// The gameplay word is not `visual` or `rust`.
    #[error("gameplay_unavailable: `{0}` is not a gameplay variant (visual or rust)")]
    GameplayInvalid(String),
    /// A platform name is not one the engine knows, or the template does not build for it.
    #[error("platform_unknown: {0}")]
    PlatformUnknown(String),
    /// The seat is not `drive`, `assist` or `off`.
    #[error("seat_invalid: `{0}` is not a seat (drive, assist or off)")]
    SeatInvalid(String),
    /// The starter pack is not in the engine's `starter-content/` folder.
    #[error("starter_pack_missing: starter pack `{0}` is not in this engine's starter-content folder")]
    StarterPackMissing(String),
}

impl CreationError {
    /// The lowercase error code.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::GameplayUnavailable { .. } | Self::GameplayInvalid(_) => "gameplay_unavailable",
            Self::PlatformUnknown(_) => "platform_unknown",
            Self::SeatInvalid(_) => "seat_invalid",
            Self::StarterPackMissing(_) => "starter_pack_missing",
        }
    }
}

/// The platform this process runs on, as a [`TEMPLATE_PLATFORMS`] name: the wizard's default
/// target (`docs/specs/143` § 3.2).
#[must_use]
pub fn host_platform() -> &'static str {
    if cfg!(target_os = "windows") {
        "windows"
    } else if cfg!(target_os = "macos") {
        "macos"
    } else {
        "linux"
    }
}

/// Splits `linux,android` into platform names (trimmed, empty parts dropped).
#[must_use]
pub fn split_platforms(text: &str) -> Vec<PlatformId> {
    text.split(',')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(|part| part.to_ascii_lowercase())
        .collect()
}

/// The value a descriptor constraint forces on `option`, when it forces one.
fn forced<'a>(descriptor: &'a TemplateDescriptor, option: &str) -> Option<&'a str> {
    descriptor
        .constraints
        .iter()
        .find(|c| c.option == option)
        .and_then(|c| match &c.rule {
            ConstraintRule::Force(value) => Some(value.as_str()),
            ConstraintRule::Hidden => None,
        })
}

/// Whether `id` can be a starter pack folder name: lowercase letters, digits and `_`.
fn is_pack_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

/// Resolves `options` against `descriptor`: defaults filled in, the template's forced values
/// applied, and every choice checked.
///
/// # Errors
///
/// [`CreationError::GameplayUnavailable`] when the template lacks the variant,
/// [`CreationError::PlatformUnknown`] for a platform the engine does not know or the template does
/// not build for, [`CreationError::StarterPackMissing`] for a pack id that cannot be a folder name.
pub fn resolve_options(
    descriptor: &TemplateDescriptor,
    options: &CreationOptions,
) -> Result<ResolvedOptions, CreationError> {
    let offered = || {
        descriptor
            .gameplay
            .iter()
            .map(|g| g.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    };
    let asked = match forced(descriptor, "gameplay").map(GameplayChoice::parse) {
        Some(Some(value)) => value,
        _ => options.gameplay,
    };
    let gameplay = match asked {
        GameplayChoice::TemplateDefault => descriptor.gameplay.first().copied().unwrap_or(Gameplay::Rust),
        GameplayChoice::Visual | GameplayChoice::Rust => {
            let wanted = if asked == GameplayChoice::Visual {
                Gameplay::Visual
            } else {
                Gameplay::Rust
            };
            if !descriptor.gameplay.contains(&wanted) {
                return Err(CreationError::GameplayUnavailable {
                    template: descriptor.id.clone(),
                    asked: wanted.as_str(),
                    offered: offered(),
                });
            }
            wanted
        }
    };
    let starter_choice = match forced(descriptor, "starter") {
        Some(value) => StarterChoice::parse(value),
        None => options.starter.clone(),
    };
    let template_pack = match &descriptor.starter_default {
        StarterDefault::None => None,
        StarterDefault::Pack(id) => Some(id.clone()),
    };
    let starter = match starter_choice {
        StarterChoice::TemplateDefault => template_pack,
        StarterChoice::None => None,
        StarterChoice::On => Some(template_pack.unwrap_or_else(|| match descriptor.dimension {
            Dimension::TwoD => "core_2d".to_string(),
            Dimension::ThreeD => crate::starter::CORE_PACK_ID.to_string(),
        })),
        StarterChoice::Pack(id) => {
            if !is_pack_id(&id) {
                return Err(CreationError::StarterPackMissing(id));
            }
            Some(id)
        }
    };
    let asked_platforms = match forced(descriptor, "platforms") {
        Some(value) => split_platforms(value),
        None => options.platforms.clone(),
    };
    let platforms = if asked_platforms.is_empty() {
        let host = host_platform();
        if descriptor.platforms.iter().any(|p| p == host) {
            vec![host.to_string()]
        } else {
            descriptor.platforms.clone()
        }
    } else {
        for platform in &asked_platforms {
            if !TEMPLATE_PLATFORMS.contains(&platform.as_str()) {
                return Err(CreationError::PlatformUnknown(format!(
                    "`{platform}` is not a platform (expected one of {})",
                    TEMPLATE_PLATFORMS.join(", ")
                )));
            }
            if !descriptor.platforms.contains(platform) {
                return Err(CreationError::PlatformUnknown(format!(
                    "template `{}` does not build for `{platform}` (it builds for {})",
                    descriptor.id,
                    descriptor.platforms.join(", ")
                )));
            }
        }
        TEMPLATE_PLATFORMS
            .iter()
            .filter(|p| asked_platforms.iter().any(|a| a == *p))
            .map(|p| (*p).to_string())
            .collect()
    };
    Ok(ResolvedOptions {
        gameplay,
        starter,
        platforms,
        seat: options.seat,
    })
}

/// Checks that starter pack `id` exists under `engine_root/starter-content/`.
///
/// # Errors
///
/// [`CreationError::StarterPackMissing`] when its `pack.ron` is absent.
pub fn check_starter_pack(engine_root: &Path, id: &str) -> Result<(), CreationError> {
    if crate::starter::pack_dir(engine_root, id)
        .join(crate::starter::PACK_FILE)
        .is_file()
    {
        Ok(())
    } else {
        Err(CreationError::StarterPackMissing(id.to_string()))
    }
}

/// The index of the line after the last key line of table `header` (`[project]`), skipping the
/// trailing blank and comment lines; `None` when the table is absent.
fn table_end(lines: &[String], header: &str) -> Option<usize> {
    let start = lines.iter().position(|line| line.trim() == header)?;
    let next = lines
        .iter()
        .enumerate()
        .skip(start + 1)
        .find(|(_, line)| line.trim_start().starts_with('['))
        .map_or(lines.len(), |(i, _)| i);
    let mut end = next;
    while end > start + 1 {
        let line = lines[end - 1].trim();
        if line.is_empty() || line.starts_with('#') {
            end -= 1;
        } else {
            break;
        }
    }
    Some(end)
}

/// Sets `key = value` (value already in TOML form) in table `header`, appending the table when
/// it is missing. A key the table already has is left as written.
fn set_key(lines: &mut Vec<String>, header: &str, key: &str, value: &str) {
    let entry = format!("{key} = {value}");
    match table_end(lines, header) {
        Some(end) => {
            let start = lines.iter().position(|line| line.trim() == header).unwrap_or(0);
            let present = lines[start + 1..end]
                .iter()
                .any(|line| line.split('=').next().is_some_and(|k| k.trim() == key));
            if !present {
                lines.insert(end, entry);
            }
        }
        None => {
            if lines.last().is_some_and(|line| !line.trim().is_empty()) {
                lines.push(String::new());
            }
            lines.push(header.to_string());
            lines.push(entry);
        }
    }
}

/// Writes the resolved choices into a new project's `Regia.toml` text: `[project] gameplay`,
/// `[starter] pack` (when starter content is on), `[platforms.<name>] enabled` for every platform
/// the template builds for, and `[agent] seat`.
#[must_use]
pub fn write_manifest_options(
    regia_toml: &str,
    descriptor: &TemplateDescriptor,
    resolved: &ResolvedOptions,
) -> String {
    let mut lines: Vec<String> = regia_toml.lines().map(str::to_string).collect();
    set_key(
        &mut lines,
        "[project]",
        "gameplay",
        &format!("\"{}\"", resolved.gameplay.as_str()),
    );
    for platform in TEMPLATE_PLATFORMS.iter().filter(|p| {
        descriptor.platforms.iter().any(|d| d == *p) || resolved.platforms.iter().any(|r| r == *p)
    }) {
        let enabled = resolved.platforms.iter().any(|r| r == platform);
        set_key(
            &mut lines,
            &format!("[platforms.{platform}]"),
            "enabled",
            if enabled { "true" } else { "false" },
        );
    }
    if let Some(pack) = &resolved.starter {
        set_key(&mut lines, "[starter]", "pack", &format!("\"{pack}\""));
    }
    set_key(
        &mut lines,
        "[agent]",
        "seat",
        &format!("\"{}\"", resolved.seat.as_str()),
    );
    let mut text = lines.join("\n");
    text.push('\n');
    text
}

/// The project manifest's path in a template's file list.
pub const MANIFEST_FILE: &str = "Regia.toml";

/// What [`apply_options`] decided: the resolved choices and the warnings to show with the result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppliedOptions {
    /// The resolved choices.
    pub resolved: ResolvedOptions,
    /// Non-fatal notes for the maker (a choice the template cannot record, a pack not checked).
    pub warnings: Vec<String>,
}

/// Resolves `options` against `descriptor`, checks the starter pack in `engine_root` (when the
/// engine is a local folder) and writes the choices into the rendered `Regia.toml` of `files`.
/// A template without a `Regia.toml` (the single-crate `quick`) records nothing and says so in a
/// warning when a choice other than the default was made.
///
/// # Errors
///
/// As [`resolve_options`], plus [`CreationError::StarterPackMissing`] when the engine folder has
/// no such pack.
pub fn apply_options(
    descriptor: &TemplateDescriptor,
    options: &CreationOptions,
    engine_root: Option<&Path>,
    files: &mut [(&str, String)],
) -> Result<AppliedOptions, CreationError> {
    let resolved = resolve_options(descriptor, options)?;
    let mut warnings = Vec::new();
    if let Some(pack) = &resolved.starter {
        match engine_root {
            Some(root) => check_starter_pack(root, pack)?,
            None => warnings.push(format!(
                "starter pack `{pack}` was not checked: the engine is not a local folder"
            )),
        }
    }
    match files.iter_mut().find(|(rel, _)| *rel == MANIFEST_FILE) {
        Some((_, text)) => *text = write_manifest_options(text, descriptor, &resolved),
        None if *options != CreationOptions::default() => warnings.push(format!(
            "template `{}` writes no {MANIFEST_FILE}, so the gameplay, starter, platform and seat \
             choices are not recorded",
            descriptor.id
        )),
        None => {}
    }
    Ok(AppliedOptions { resolved, warnings })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn blank() -> &'static TemplateDescriptor {
        crate::descriptor("blank").expect("blank descriptor")
    }

    /// Spec 143 § 3.1–3.2: no options gives the template's first gameplay, its starter default,
    /// the host OS as the one platform, and the assist seat.
    #[test]
    fn defaults_follow_the_descriptor() {
        let resolved = resolve_options(blank(), &CreationOptions::default()).expect("resolve");
        assert_eq!(resolved.gameplay, Gameplay::Rust);
        assert_eq!(resolved.starter, None);
        assert_eq!(resolved.platforms, [host_platform()]);
        assert_eq!(resolved.seat, AgentSeat::Assist);
        let fp = crate::descriptor("first_person").expect("fp");
        let resolved = resolve_options(fp, &CreationOptions::default()).expect("resolve");
        assert_eq!(resolved.starter.as_deref(), Some("core"));
    }

    /// Spec 143 § 3.7 `gameplay_unavailable`: Visual on a Rust-only template is refused.
    #[test]
    fn visual_on_a_rust_only_template_is_refused() {
        let options = CreationOptions {
            gameplay: GameplayChoice::Visual,
            ..CreationOptions::default()
        };
        let err = resolve_options(blank(), &options).expect_err("refused");
        assert_eq!(err.code(), "gameplay_unavailable");
        assert!(err.to_string().contains("rust"), "{err}");
    }

    /// Unknown platforms and platforms the template does not build for are `platform_unknown`;
    /// the kept list is in the canonical order.
    #[test]
    fn platforms_are_checked_and_ordered() {
        let mut options = CreationOptions {
            platforms: split_platforms("android, linux"),
            ..CreationOptions::default()
        };
        let resolved = resolve_options(blank(), &options).expect("resolve");
        assert_eq!(resolved.platforms, ["linux", "android"]);
        options.platforms = vec!["amiga".into()];
        let err = resolve_options(blank(), &options).expect_err("amiga");
        assert_eq!(err.code(), "platform_unknown");
        let quick = crate::descriptor("quick").expect("quick");
        options.platforms = vec!["android".into()];
        let err = resolve_options(quick, &options).expect_err("quick has no android");
        assert_eq!(err.code(), "platform_unknown");
        assert!(err.to_string().contains("quick"), "{err}");
    }

    #[test]
    fn seats_and_starter_answers_parse() {
        assert_eq!(AgentSeat::parse("Drive"), Ok(AgentSeat::Drive));
        assert_eq!(
            AgentSeat::parse("pilot").map_err(|e| e.code()),
            Err("seat_invalid")
        );
        assert_eq!(StarterChoice::parse("on"), StarterChoice::On);
        assert_eq!(StarterChoice::parse("off"), StarterChoice::None);
        assert_eq!(StarterChoice::parse("core"), StarterChoice::Pack("core".into()));
        let on = CreationOptions {
            starter: StarterChoice::On,
            ..CreationOptions::default()
        };
        assert_eq!(
            resolve_options(blank(), &on).expect("on").starter.as_deref(),
            Some("core")
        );
        let bad = CreationOptions {
            starter: StarterChoice::Pack("../x".into()),
            ..CreationOptions::default()
        };
        assert_eq!(
            resolve_options(blank(), &bad).map_err(|e| e.code()),
            Err("starter_pack_missing")
        );
    }

    /// The written keys parse as TOML, land in their tables, and leave existing keys alone.
    #[test]
    fn manifest_keys_are_written_into_their_tables() {
        let text = "[project]\nname = \"G\"\n\n[platforms.android]\nmin_sdk = 29\n# note\n\n[platforms.linux]\nformats = [\"tar\"]\n";
        let resolved = ResolvedOptions {
            gameplay: Gameplay::Rust,
            starter: Some("core".into()),
            platforms: vec!["linux".into()],
            seat: AgentSeat::Drive,
        };
        let out = write_manifest_options(text, blank(), &resolved);
        let value: toml::Value = toml::from_str(&out).expect("toml");
        assert_eq!(value["project"]["gameplay"].as_str(), Some("rust"));
        assert_eq!(value["project"]["name"].as_str(), Some("G"));
        assert_eq!(value["platforms"]["linux"]["enabled"].as_bool(), Some(true));
        assert_eq!(value["platforms"]["linux"]["formats"][0].as_str(), Some("tar"));
        assert_eq!(value["platforms"]["android"]["enabled"].as_bool(), Some(false));
        assert_eq!(value["platforms"]["android"]["min_sdk"].as_integer(), Some(29));
        assert_eq!(value["platforms"]["windows"]["enabled"].as_bool(), Some(false));
        assert!(value["platforms"].get("web").is_none(), "{out}");
        assert_eq!(value["starter"]["pack"].as_str(), Some("core"));
        assert_eq!(value["agent"]["seat"].as_str(), Some("drive"));
        assert!(out.contains("min_sdk = 29\nenabled = false\n# note"), "{out}");
        assert_eq!(write_manifest_options(&out, blank(), &resolved), out);
    }
}
