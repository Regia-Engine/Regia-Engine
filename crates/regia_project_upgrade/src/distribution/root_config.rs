// SPDX-License-Identifier: MPL-2.0
//! The engine settings a game's root `.cargo/config.toml` carries (ADR-14451): the `[env]`
//! `CXXFLAGS_<triple>` lines of cook determinism (`regia_templates::ENGINE_CXXFLAGS`, ADR-7878) and
//! the privacy path remaps (`regia_templates::PATH_REMAP_CONFIG`, ADR-10370). Cargo reads a config
//! only from the directory it runs in and its parents, so a game built in its own workspace does
//! not see the engine's.
//!
//! The edit is line based so the game's own keys, comments and order stay: missing `[env]` keys go
//! under an existing `[env]` header (or a new table is appended), and missing `[target.<triple>]`
//! remap tables are appended. A key the game set to another value is reported, never changed.

use std::path::Path;

/// The state of one [`regia_templates::ENGINE_CXXFLAGS`] key in the config.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CxxflagsStatus {
    /// The key is missing; the line is added.
    Add,
    /// The key has the engine's value.
    Current,
    /// The key has another value (`found`); it is kept and reported as `cxxflags_differs`.
    Differs {
        /// The game's value.
        found: String,
    },
}

impl CxxflagsStatus {
    /// The `--json` status: `add`, `current` or `cxxflags_differs`.
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Add => "add",
            Self::Current => "current",
            Self::Differs { .. } => "cxxflags_differs",
        }
    }
}

/// One `CXXFLAGS_<triple>` key of the plan.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CxxflagsKey {
    /// The `[env]` key (`CXXFLAGS_x86_64_unknown_linux_gnu`).
    pub key: String,
    /// The engine's value.
    pub value: String,
    /// What the config has.
    pub status: CxxflagsStatus,
}

/// The state of a block of the config: added, already there, or left for a hand edit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BlockStatus {
    /// Lines are added.
    Add,
    /// Nothing is missing.
    Current,
    /// Lines are missing that this does not write (`why`).
    Manual(String),
}

impl BlockStatus {
    /// The `--json` status: `add`, `current` or `manual`.
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Add => "add",
            Self::Current => "current",
            Self::Manual(_) => "manual",
        }
    }
}

/// What `.cargo/config.toml` needs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfigPlan {
    /// The `CXXFLAGS_*` keys, in [`regia_templates::ENGINE_CXXFLAGS`] order.
    pub cxxflags: Vec<CxxflagsKey>,
    /// Whether the missing keys are written.
    pub cxxflags_status: BlockStatus,
    /// Whether the remap tables are written.
    pub remap_status: BlockStatus,
    /// The config's full new text, when anything is added.
    pub text: Option<String>,
}

/// The project-relative path of the config this plans.
pub const CARGO_CONFIG: &str = ".cargo/config.toml";

/// The legacy config name Cargo still reads (and prefers when both exist).
const LEGACY_CARGO_CONFIG: &str = ".cargo/config";

/// The value of an `[env]` entry: a string, or the `value` of a `{ value = "…" }` table.
fn env_value(value: &toml::Value) -> Option<&str> {
    value
        .as_str()
        .or_else(|| value.get("value").and_then(toml::Value::as_str))
}

/// The index of the line that opens table `keys` (`[env]`, `[target.x86_64-unknown-linux-gnu]`).
fn header_line(lines: &[String], keys: &[&str]) -> Option<usize> {
    lines.iter().position(|line| {
        let trimmed = line.trim();
        if !trimmed.starts_with('[') || trimmed.starts_with("[[") {
            return false;
        }
        let Some(inner) = trimmed[1..].split(']').next() else {
            return false;
        };
        let found: Vec<String> = inner
            .split('.')
            .map(|key| key.trim().trim_matches(['"', '\'']).to_string())
            .collect();
        found.iter().map(String::as_str).eq(keys.iter().copied())
    })
}

/// Inserts `added` after line `at`, giving that line a newline first when it has none.
fn insert_after(lines: &mut Vec<String>, at: usize, added: Vec<String>, newline: &str) {
    if !lines[at].ends_with('\n') {
        lines[at].push_str(newline);
    }
    for (offset, line) in added.into_iter().enumerate() {
        lines.insert(at + 1 + offset, line);
    }
}

/// Appends `block` (newline-terminated lines) after a blank line.
fn append_block(lines: &mut Vec<String>, block: &str, newline: &str) {
    if let Some(last) = lines.last_mut()
        && !last.ends_with('\n')
    {
        last.push_str(newline);
    }
    if !lines.is_empty() {
        lines.push(newline.to_string());
    }
    lines.extend(
        block
            .split_inclusive('\n')
            .map(|line| line.replace('\n', newline).replace("\r\r\n", "\r\n")),
    );
}

/// `(triple, rustflags lines)` for each `[target.<triple>]` table of the remap template.
type TargetTables = Vec<(String, Vec<String>)>;

/// The remap template with `home` appended, split into its leading comment block and its
/// `(triple, rustflags lines)` target tables; the `[env]` table that follows is not included.
fn remap_sections(home: &Path) -> Result<(String, TargetTables), String> {
    let config = regia_templates::with_home_path_remap(regia_templates::PATH_REMAP_CONFIG, home)?;
    let mut comment = String::new();
    let mut sections: TargetTables = Vec::new();
    let mut in_comment = true;
    for line in config.lines() {
        if in_comment {
            if line.starts_with('#') {
                comment.push_str(line);
                comment.push('\n');
                continue;
            }
            in_comment = false;
        }
        let trimmed = line.trim();
        if let Some(triple) = trimmed
            .strip_prefix("[target.")
            .and_then(|rest| rest.strip_suffix(']'))
        {
            sections.push((triple.trim_matches('"').to_string(), Vec::new()));
        } else if trimmed.starts_with('[') || trimmed.is_empty() || trimmed.starts_with('#') {
            if trimmed.starts_with('[') && !trimmed.starts_with("[target.") {
                break;
            }
        } else if let Some((_, body)) = sections.last_mut() {
            body.push(format!("{line}\n"));
        }
    }
    Ok((comment, sections))
}

/// Plans the root `.cargo/config.toml` of `project` (see the module docs). `home` is the
/// directory whose remap goes last in each list (`None`: the remaps are left for a hand edit).
///
/// Only a missing file is planned as new: a config that exists but cannot be read as UTF-8 text
/// is left for a hand edit, since writing the template over it would drop the game's settings.
#[must_use]
pub fn plan_cargo_config(project: &Path, home: Option<&Path>) -> ConfigPlan {
    let legacy = project.join(LEGACY_CARGO_CONFIG).is_file();
    match regia_core::regular_file::read(project.join(CARGO_CONFIG)) {
        Ok(bytes) => match String::from_utf8(bytes) {
            Ok(text) => plan_config_text(Some(&text), legacy, home),
            Err(_) => manual_plan(format!(
                "{CARGO_CONFIG} is not UTF-8 text; add the settings by hand"
            )),
        },
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => plan_config_text(None, legacy, home),
        Err(err) => manual_plan(format!(
            "{CARGO_CONFIG} cannot be read ({err}); add the settings by hand"
        )),
    }
}

/// A plan that writes nothing: every key is reported missing and both blocks are left for a hand
/// edit (`why`).
fn manual_plan(why: String) -> ConfigPlan {
    ConfigPlan {
        cxxflags: regia_templates::ENGINE_CXXFLAGS
            .iter()
            .map(|(triple, value)| CxxflagsKey {
                key: regia_templates::engine_cxxflags_key(triple),
                value: (*value).to_string(),
                status: CxxflagsStatus::Add,
            })
            .collect(),
        cxxflags_status: BlockStatus::Manual(why.clone()),
        remap_status: BlockStatus::Manual(why),
        text: None,
    }
}

/// The `[env]` keys `cc` reads for every target when no `CXXFLAGS_<triple>` key is set; a
/// per-target key replaces them for its target.
const PLAIN_CXXFLAGS: &[&str] = &["CXXFLAGS", "TARGET_CXXFLAGS", "HOST_CXXFLAGS"];

/// [`plan_cargo_config`] on the config text (`None`: no file). `legacy`: a `.cargo/config` also
/// exists, which Cargo reads instead, so nothing is written.
#[must_use]
pub fn plan_config_text(existing: Option<&str>, legacy: bool, home: Option<&Path>) -> ConfigPlan {
    let base = existing.unwrap_or("");
    if legacy {
        return manual_plan(format!(
            "{LEGACY_CARGO_CONFIG} exists and Cargo reads it instead of {CARGO_CONFIG}; rename it to \
             {CARGO_CONFIG} and run again"
        ));
    }
    let parsed: toml::Table = match base.parse() {
        Ok(table) => table,
        Err(err) => return manual_plan(format!("{CARGO_CONFIG} does not parse: {}", err.message())),
    };
    let newline = if base.contains("\r\n") { "\r\n" } else { "\n" };
    let mut lines: Vec<String> = base.split_inclusive('\n').map(str::to_string).collect();

    // Remaps first, so appended tables come in the template's order (remaps, then `[env]`).
    let remap_status = if base.contains("--remap-path-prefix") {
        BlockStatus::Current
    } else if parsed.get("build").and_then(|b| b.get("rustflags")).is_some() {
        BlockStatus::Manual(format!(
            "{CARGO_CONFIG} sets [build] rustflags, which Cargo ignores once [target.<triple>] rustflags \
             exist; add the --remap-path-prefix flags to it by hand"
        ))
    } else {
        match home.map(remap_sections) {
            None => BlockStatus::Manual(
                "HOME (or USERPROFILE) is unset, so the home path remap cannot be written".into(),
            ),
            Some(Err(why)) => BlockStatus::Manual(why),
            Some(Ok((comment, sections))) => {
                let targets = parsed.get("target").and_then(toml::Value::as_table);
                let mut conflict = None;
                let mut appended = String::new();
                let mut inserts: TargetTables = Vec::new();
                for (triple, body) in sections {
                    match targets.and_then(|t| t.get(&triple)) {
                        None => {
                            appended.push_str(&format!("[target.{triple}]\n"));
                            appended.extend(body.iter().map(String::as_str));
                            appended.push('\n');
                        }
                        Some(table) if table.get("rustflags").is_some() => {
                            conflict = Some(format!(
                                "[target.{triple}] already sets rustflags; add the --remap-path-prefix \
                                 flags to it by hand"
                            ));
                        }
                        Some(_) => inserts.push((triple, body)),
                    }
                }
                if let Some(why) = conflict {
                    BlockStatus::Manual(why)
                } else {
                    let mut missing_header = None;
                    for (triple, body) in inserts {
                        match header_line(&lines, &["target", &triple]) {
                            Some(at) => insert_after(
                                &mut lines,
                                at,
                                body.iter().map(|l| l.replace('\n', newline)).collect(),
                                newline,
                            ),
                            None => missing_header = Some(triple),
                        }
                    }
                    if let Some(triple) = missing_header {
                        BlockStatus::Manual(format!(
                            "target.{triple} is not a [target.{triple}] table; add the \
                             --remap-path-prefix flags to it by hand"
                        ))
                    } else {
                        if !appended.is_empty() {
                            let block = format!("{comment}\n{}", appended.trim_end_matches('\n'));
                            append_block(&mut lines, &format!("{block}\n"), newline);
                        }
                        BlockStatus::Add
                    }
                }
            }
        }
    };
    if matches!(remap_status, BlockStatus::Manual(_)) {
        // A partial remap edit is never written.
        lines = base.split_inclusive('\n').map(str::to_string).collect();
    }

    let env = parsed.get("env").and_then(toml::Value::as_table);
    let cxxflags: Vec<CxxflagsKey> = regia_templates::ENGINE_CXXFLAGS
        .iter()
        .map(|(triple, value)| {
            // `cc` reads `CXXFLAGS_<triple>` (hyphens) before the underscore form, so a game's
            // hyphen-form key is its setting for the target and the one compared.
            let hyphen = format!("CXXFLAGS_{triple}");
            let key = if env.is_some_and(|e| e.contains_key(&hyphen)) {
                hyphen
            } else {
                regia_templates::engine_cxxflags_key(triple)
            };
            let status = match env.and_then(|e| e.get(&key)) {
                None => CxxflagsStatus::Add,
                Some(found) => match env_value(found) {
                    Some(text) if text == *value => CxxflagsStatus::Current,
                    Some(text) => CxxflagsStatus::Differs {
                        found: text.to_string(),
                    },
                    None => CxxflagsStatus::Differs {
                        found: found.to_string(),
                    },
                },
            };
            CxxflagsKey {
                key,
                value: (*value).to_string(),
                status,
            }
        })
        .collect();
    let missing: Vec<&CxxflagsKey> = cxxflags
        .iter()
        .filter(|k| k.status == CxxflagsStatus::Add)
        .collect();
    let plain = PLAIN_CXXFLAGS
        .iter()
        .find(|name| env.is_some_and(|e| e.contains_key(**name)));
    let cxxflags_status = if missing.is_empty() {
        BlockStatus::Current
    } else if let Some(name) = plain {
        BlockStatus::Manual(format!(
            "{CARGO_CONFIG} sets [env] {name}, which cc stops reading for a target once \
             CXXFLAGS_<triple> is set; merge the engine's CXXFLAGS_<triple> values with it by hand"
        ))
    } else if parsed.get("env").is_none() {
        append_block(&mut lines, &regia_templates::engine_cxxflags_env_table(), newline);
        BlockStatus::Add
    } else if let Some(at) = header_line(&lines, &["env"]) {
        let added = missing
            .iter()
            .map(|k| format!("{} = \"{}\"{newline}", k.key, k.value))
            .collect();
        insert_after(&mut lines, at, added, newline);
        BlockStatus::Add
    } else {
        BlockStatus::Manual(format!(
            "{CARGO_CONFIG} writes env as dotted keys or an inline table; add the CXXFLAGS lines to it \
             by hand"
        ))
    };

    let text = lines.concat();
    if text == base && existing.is_some() {
        return ConfigPlan {
            cxxflags,
            cxxflags_status,
            remap_status,
            text: None,
        };
    }
    if let Err(err) = text.parse::<toml::Table>() {
        return manual_plan(format!(
            "the added lines would not parse in {CARGO_CONFIG} ({}); add them by hand",
            err.message()
        ));
    }
    ConfigPlan {
        cxxflags,
        cxxflags_status,
        remap_status,
        text: (text != base || existing.is_none()).then_some(text),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOME: &str = "/home/player";

    fn plan(existing: Option<&str>) -> ConfigPlan {
        plan_config_text(existing, false, Some(Path::new(HOME)))
    }

    /// A missing config gets the template's remaps (home last) and `[env]` table.
    #[test]
    fn a_missing_config_gets_the_template_settings() {
        let plan = plan(None);
        assert_eq!(plan.cxxflags_status, BlockStatus::Add);
        assert_eq!(plan.remap_status, BlockStatus::Add);
        let text = plan.text.expect("text");
        let expected =
            regia_templates::with_home_path_remap(regia_templates::PATH_REMAP_CONFIG, Path::new(HOME))
                .expect("remap");
        assert_eq!(text, expected, "a new config is the template's");
        assert!(plan.cxxflags.iter().all(|k| k.status == CxxflagsStatus::Add));
    }

    /// The game's own keys stay; a differing CXXFLAGS value is kept and reported.
    #[test]
    fn own_keys_stay_and_a_differing_value_is_reported() {
        let own = "[build]\njobs = 4\n\n[env]\nMY_KEY = \"1\"\nCXXFLAGS_x86_64_unknown_linux_gnu = \"-O3\"\n";
        let plan = plan(Some(own));
        let text = plan.text.expect("text");
        let parsed: toml::Table = text.parse().expect("TOML");
        assert_eq!(parsed["build"]["jobs"].as_integer(), Some(4));
        assert_eq!(parsed["env"]["MY_KEY"].as_str(), Some("1"));
        assert_eq!(
            parsed["env"]["CXXFLAGS_x86_64_unknown_linux_gnu"].as_str(),
            Some("-O3")
        );
        let linux = &plan.cxxflags[0];
        assert_eq!(linux.status, CxxflagsStatus::Differs { found: "-O3".into() });
        for key in &plan.cxxflags[1..] {
            assert_eq!(parsed["env"][&key.key].as_str(), Some(key.value.as_str()));
        }
        assert!(
            text.starts_with("[build]\njobs = 4\n\n[env]\n"),
            "the game's text comes first: {text}"
        );
        assert!(
            text.contains("MY_KEY = \"1\"\nCXXFLAGS_x86_64_unknown_linux_gnu = \"-O3\"\n"),
            "{text}"
        );
        // A second plan on the written text adds nothing.
        let again = plan_config_text(Some(&text), false, Some(Path::new(HOME)));
        assert_eq!(again.text, None);
        assert_eq!(again.cxxflags_status, BlockStatus::Current);
        assert_eq!(again.remap_status, BlockStatus::Current);
    }

    /// A target table without rustflags (a linker setting) gains the remaps under its header; one
    /// with rustflags, or a `[build] rustflags`, is left for a hand edit.
    #[test]
    fn target_tables_and_build_rustflags() {
        let linker = "[target.x86_64-pc-windows-gnu]\nlinker = \"x86_64-w64-mingw32-gcc\"\n";
        let plan = plan(Some(linker));
        assert_eq!(plan.remap_status, BlockStatus::Add);
        let parsed: toml::Table = plan.text.expect("text").parse().expect("TOML");
        let table = &parsed["target"]["x86_64-pc-windows-gnu"];
        assert_eq!(table["linker"].as_str(), Some("x86_64-w64-mingw32-gcc"));
        let flags = table["rustflags"].as_array().expect("rustflags");
        let home = regia_templates::home_remap_flag(Path::new(HOME)).expect("flag");
        assert_eq!(flags.last().and_then(toml::Value::as_str), Some(home.as_str()));

        let own = "[target.x86_64-unknown-linux-gnu]\nrustflags = [\"-Ctarget-cpu=native\"]\n";
        let plan = plan_config_text(Some(own), false, Some(Path::new(HOME)));
        assert!(matches!(plan.remap_status, BlockStatus::Manual(_)), "{plan:?}");
        assert_eq!(plan.cxxflags_status, BlockStatus::Add, "[env] is still added");
        assert!(!plan.text.expect("text").contains("remap-path-prefix"));

        let build = "[build]\nrustflags = [\"-Dwarnings\"]\n";
        let plan = plan_config_text(Some(build), false, Some(Path::new(HOME)));
        assert!(matches!(plan.remap_status, BlockStatus::Manual(_)), "{plan:?}");
    }

    /// No home directory, a legacy `.cargo/config`, or an unparsable config write nothing unsafe.
    #[test]
    fn manual_cases() {
        let plan = plan_config_text(None, false, None);
        assert!(matches!(plan.remap_status, BlockStatus::Manual(_)));
        assert_eq!(plan.cxxflags_status, BlockStatus::Add);
        let plan = plan_config_text(None, true, Some(Path::new(HOME)));
        assert_eq!(plan.text, None);
        assert!(matches!(plan.cxxflags_status, BlockStatus::Manual(_)));
        let plan = plan_config_text(Some("[env\n"), false, Some(Path::new(HOME)));
        assert_eq!(plan.text, None);
        assert!(matches!(plan.remap_status, BlockStatus::Manual(_)));
        let dotted = "env.MY_KEY = \"1\"\n";
        let plan = plan_config_text(Some(dotted), false, Some(Path::new(HOME)));
        assert!(matches!(plan.cxxflags_status, BlockStatus::Manual(_)), "{plan:?}");
    }

    /// A config that exists but cannot be read as text (not UTF-8, or a directory at the path) is
    /// never planned as missing: replacing it with the template would drop the game's settings.
    #[test]
    fn an_unreadable_config_is_left_alone() {
        let dir = regia_test_utils::unique_temp_dir("root-config-unreadable");
        std::fs::create_dir_all(dir.join(".cargo")).expect(".cargo");
        std::fs::write(dir.join(CARGO_CONFIG), b"[env]\nNAME = \"\xff\xfe\"\n").expect("config");
        let plan = plan_cargo_config(&dir, Some(Path::new(HOME)));
        assert_eq!(plan.text, None, "{plan:?}");
        assert!(matches!(plan.cxxflags_status, BlockStatus::Manual(_)), "{plan:?}");
        assert!(matches!(plan.remap_status, BlockStatus::Manual(_)), "{plan:?}");

        std::fs::remove_file(dir.join(CARGO_CONFIG)).expect("remove");
        std::fs::create_dir_all(dir.join(CARGO_CONFIG)).expect("directory");
        let plan = plan_cargo_config(&dir, Some(Path::new(HOME)));
        assert_eq!(plan.text, None, "{plan:?}");
        assert!(matches!(plan.cxxflags_status, BlockStatus::Manual(_)), "{plan:?}");

        std::fs::remove_dir_all(dir.join(".cargo")).expect("remove");
        let plan = plan_cargo_config(&dir, Some(Path::new(HOME)));
        assert!(plan.text.is_some(), "a missing config is still created");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// `cc` reads `CXXFLAGS_<triple with hyphens>` before the underscore form, so a game's
    /// hyphen-form key is its own setting for that target: it is compared, never duplicated.
    #[test]
    fn a_hyphen_form_key_is_the_games_own() {
        let own = "[env]\nCXXFLAGS_x86_64-unknown-linux-gnu = \"-O2\"\n\
CXXFLAGS_aarch64-linux-android = \"-ffp-contract=off -UASTCENC_NO_INVARIANCE\"\n";
        let plan = plan(Some(own));
        let linux = plan
            .cxxflags
            .iter()
            .find(|k| k.key == "CXXFLAGS_x86_64-unknown-linux-gnu")
            .expect("the game's key is reported");
        assert_eq!(linux.status, CxxflagsStatus::Differs { found: "-O2".into() });
        let android = plan
            .cxxflags
            .iter()
            .find(|k| k.key == "CXXFLAGS_aarch64-linux-android")
            .expect("the game's key is reported");
        assert_eq!(android.status, CxxflagsStatus::Current);
        let text = plan.text.expect("the other keys are added");
        assert!(!text.contains("CXXFLAGS_x86_64_unknown_linux_gnu"), "{text}");
        assert!(!text.contains("CXXFLAGS_aarch64_linux_android"), "{text}");
        assert!(text.contains("CXXFLAGS_aarch64_apple_darwin"), "{text}");
    }

    /// `cc` stops reading a plain `CXXFLAGS`, `TARGET_CXXFLAGS` or `HOST_CXXFLAGS` for a target once
    /// `CXXFLAGS_<triple>` is set, so adding the engine's keys would silently drop the game's
    /// flags: the CXXFLAGS block is left for a hand edit instead.
    #[test]
    fn a_plain_cxxflags_is_never_shadowed() {
        for name in ["CXXFLAGS", "TARGET_CXXFLAGS", "HOST_CXXFLAGS"] {
            let own = format!("[env]\n{name} = \"-march=x86-64-v3\"\n");
            let plan = plan(Some(&own));
            assert!(
                matches!(&plan.cxxflags_status, BlockStatus::Manual(why) if why.contains(name)),
                "{name}: {plan:?}"
            );
            let text = plan.text.unwrap_or_default();
            assert!(!text.contains("CXXFLAGS_"), "{name}: {text}");
        }
    }
}
