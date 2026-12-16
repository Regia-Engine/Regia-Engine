// SPDX-License-Identifier: MPL-2.0
//! `regia loc lint-text` (ADR-14449): spelling, emoji and sentence-case checks of player text.
//!
//! Reads the `.ftl` files of the source locale (or `--locale` tags) and, with `--source`, the
//! string literals of a game crate's Rust files that read as player text (see
//! [`super::text_lint::is_player_text`]). The checks live in [`super::text_lint`]. Allow-lists
//! come from `loc-lint.txt` at the project root and from flags.

use std::path::{Path, PathBuf};

use anyhow::{Result, anyhow};
use clap::Args;
use serde_json::{Value, json};

use super::loc::{ProjectArgs, read_config, read_locales};
use super::text_lint::{Check, TextRules, ftl_strings, lint_text, literal_pattern, rust_player_strings};

/// The project allow-list file, at the project root (`allow`, `proper-noun`, `acronym`,
/// `spelling` directives).
pub const PROJECT_LINT_FILE: &str = "loc-lint.txt";

/// `regia loc lint-text`.
#[derive(Debug, Args)]
#[command(after_help = "\
Examples:
    regia loc lint-text
    regia loc lint-text --source game/src --proper-noun \"North Ridge\" --json

Exit codes:
    0  no findings
    1  findings, or a usage or read error (loc_lint_text_usage, loc_lint_text_read)
")]
pub struct LintTextArgs {
    /// Project and output options.
    #[command(flatten)]
    pub common: ProjectArgs,
    /// Spelling table: `us` (UK spellings reported with their US form) or `none`.
    #[arg(long, default_value = "us", value_name = "TABLE")]
    pub spelling: String,
    /// A word accepted by every check, or one symbol character the emoji check accepts. Repeatable.
    #[arg(long, value_name = "WORD")]
    pub allow: Vec<String>,
    /// A name that stays capitalized mid-sentence (several words allowed). Repeatable.
    #[arg(long = "proper-noun", value_name = "NAME")]
    pub proper_noun: Vec<String>,
    /// Turn a check off: `spelling`, `emoji` or `case`. Repeatable.
    #[arg(long, value_name = "CHECK")]
    pub skip: Vec<String>,
    /// Locale to check (default: the source locale of `localization.ron`). Repeatable.
    #[arg(long, value_name = "TAG")]
    pub locale: Vec<String>,
    /// A Rust source file or directory whose player-text string literals are checked too.
    /// Repeatable.
    #[arg(long, value_name = "PATH")]
    pub source: Vec<PathBuf>,
}

fn usage(message: impl std::fmt::Display) -> anyhow::Error {
    anyhow!("loc_lint_text_usage: {message}")
}

fn read_error(message: impl std::fmt::Display) -> anyhow::Error {
    anyhow!("loc_lint_text_read: {message}")
}

/// The merged rules of the defaults, the project file and the flags.
fn rules(args: &LintTextArgs) -> Result<TextRules> {
    let us = match args.spelling.to_ascii_lowercase().as_str() {
        "us" => true,
        "none" => false,
        other => return Err(usage(format!("--spelling {other:?} is not `us` or `none`"))),
    };
    let mut rules = TextRules::new(us);
    let file = args.common.project.join(PROJECT_LINT_FILE);
    if file.is_file() {
        let text =
            std::fs::read_to_string(&file).map_err(|e| read_error(format!("{}: {e}", file.display())))?;
        rules.apply_file(&text).map_err(|(line, text)| {
            usage(format!("{}:{line}: unknown directive {text:?}", file.display()))
        })?;
    }
    for word in &args.allow {
        rules.allow(word);
    }
    for name in &args.proper_noun {
        rules.proper_noun(name);
    }
    for name in &args.skip {
        let check = Check::parse(name)
            .ok_or_else(|| usage(format!("--skip {name:?} is not spelling, emoji or case")))?;
        rules.skip(check);
    }
    Ok(rules)
}

/// The `.rs` files under a path, sorted, skipping `target`, hidden directories, `tests` and
/// `benches`.
fn rust_files(path: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    if path.is_file() {
        if path.extension().is_some_and(|e| e == "rs") {
            out.push(path.to_path_buf());
        }
        return Ok(());
    }
    let entries = std::fs::read_dir(path).map_err(|e| read_error(format!("{}: {e}", path.display())))?;
    let mut children: Vec<PathBuf> = entries.filter_map(|e| e.ok().map(|e| e.path())).collect();
    children.sort();
    for child in children {
        let name = child
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if child.is_dir()
            && (name.starts_with('.') || matches!(name.as_str(), "target" | "tests" | "benches"))
        {
            continue;
        }
        rust_files(&child, out)?;
    }
    Ok(())
}

fn shown(project: &Path, path: &Path) -> String {
    path.strip_prefix(project)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

/// The report of a run: `(ok, JSON document)`.
fn lint_report(args: &LintTextArgs) -> Result<(bool, Value)> {
    let project = &args.common.project;
    let rules = rules(args)?;
    let config = read_config(project).map_err(read_error)?;
    let locales = read_locales(project, &config).map_err(read_error)?;
    let wanted: Vec<String> = if args.locale.is_empty() {
        vec![config.source.clone()]
    } else {
        args.locale.clone()
    };
    for tag in &wanted {
        if !locales.iter().any(|(parsed, _)| &parsed.locale == tag) && args.locale.contains(tag) {
            return Err(usage(format!(
                "no locale {tag:?} under {}",
                regia_asset_pipeline::loc_exchange::LOCALIZATION_DIR
            )));
        }
    }
    let mut findings = Vec::new();
    let mut strings = 0usize;
    let mut push = |file: &str, line: usize, id: Option<&str>, text: &str| {
        strings += 1;
        for finding in lint_text(text, &rules) {
            findings.push(json!({
                "file": file,
                "line": line,
                "id": id,
                "check": finding.check.code(),
                "word": finding.word,
                "suggestion": finding.suggestion,
                "message": finding.message,
                "text": text,
            }));
        }
    };
    for (parsed, files) in &locales {
        if !wanted.contains(&parsed.locale) {
            continue;
        }
        for (rel, text) in files {
            for string in ftl_strings(text) {
                push(rel, string.line, Some(&string.id), &string.text);
            }
        }
    }
    let pattern = literal_pattern().map_err(usage)?;
    let mut sources = Vec::new();
    for path in &args.source {
        let path = if path.is_absolute() {
            path.clone()
        } else {
            project.join(path)
        };
        if !path.exists() {
            return Err(read_error(format!("--source {} does not exist", path.display())));
        }
        rust_files(&path, &mut sources)?;
    }
    for path in &sources {
        let text =
            std::fs::read_to_string(path).map_err(|e| read_error(format!("{}: {e}", path.display())))?;
        let file = shown(project, path);
        for (line, literal) in rust_player_strings(&text, &pattern) {
            push(&file, line, None, &literal);
        }
    }
    let ok = findings.is_empty();
    let doc = json!({
        "command": "loc lint-text",
        "ok": ok,
        "locales": wanted,
        "source_files": sources.len(),
        "strings": strings,
        "findings": findings,
    });
    Ok((ok, doc))
}

/// Runs `regia loc lint-text`; `false` when there are findings.
///
/// # Errors
/// A usage error (`loc_lint_text_usage`) or an unreadable project file (`loc_lint_text_read`).
pub fn lint_text_command(args: &LintTextArgs) -> Result<bool> {
    let (ok, doc) = lint_report(args)?;
    if args.common.json {
        println!("{doc}");
        return Ok(ok);
    }
    for finding in doc["findings"].as_array().into_iter().flatten() {
        let id = finding["id"]
            .as_str()
            .map(|id| format!(" [{id}]"))
            .unwrap_or_default();
        println!(
            "{}:{}{id}: {}: {}",
            finding["file"].as_str().unwrap_or_default(),
            finding["line"],
            finding["check"].as_str().unwrap_or_default(),
            finding["message"].as_str().unwrap_or_default()
        );
    }
    println!(
        "loc lint-text: {} strings, {} findings",
        doc["strings"],
        doc["findings"].as_array().map_or(0, Vec::len)
    );
    Ok(ok)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn project(tag: &str) -> PathBuf {
        let dir = regia_test_utils::unique_temp_dir(tag);
        let en = dir.join("assets/localization/en");
        std::fs::create_dir_all(&en).expect("locale dir");
        std::fs::write(
            en.join("main.ftl"),
            "# The colour picker\nmenu-title = Main Menu\ncolour-label = Pick a colour.\nwelcome = Welcome to the Iron Gate.\n",
        )
        .expect("write ftl");
        // Pseudo and other locales are not checked by default.
        let xa = dir.join("assets/localization/en-XA");
        std::fs::create_dir_all(&xa).expect("locale dir");
        std::fs::write(xa.join("main.ftl"), "colour-label = [Pîçk á çôlôûr.]\n").expect("write ftl");
        dir
    }

    fn args(dir: &Path) -> LintTextArgs {
        LintTextArgs {
            common: ProjectArgs {
                project: dir.to_path_buf(),
                json: true,
            },
            spelling: "us".into(),
            allow: Vec::new(),
            proper_noun: Vec::new(),
            skip: Vec::new(),
            locale: Vec::new(),
            source: Vec::new(),
        }
    }

    fn found(doc: &Value) -> Vec<(String, u64, String, String)> {
        doc["findings"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|f| {
                (
                    f["file"].as_str().unwrap_or_default().to_string(),
                    f["line"].as_u64().unwrap_or_default(),
                    f["check"].as_str().unwrap_or_default().to_string(),
                    f["word"].as_str().unwrap_or_default().to_string(),
                )
            })
            .collect()
    }

    #[test]
    fn lint_text_flags_uk_spelling_in_player_text() {
        let dir = project("lint-text-uk");
        std::fs::create_dir_all(dir.join("game/src")).expect("src dir");
        std::fs::write(
            dir.join("game/src/hud.rs"),
            "pub fn label() -> &'static str {\n    \"Armour repaired.\"\n}\n",
        )
        .expect("write rs");
        let mut a = args(&dir);
        a.source.push(PathBuf::from("game/src"));
        let (ok, doc) = lint_report(&a).expect("report");
        assert!(!ok);
        assert_eq!(
            found(&doc),
            [
                (
                    "assets/localization/en/main.ftl".to_string(),
                    3,
                    "spelling".to_string(),
                    "colour".to_string()
                ),
                (
                    "assets/localization/en/main.ftl".to_string(),
                    4,
                    "case".to_string(),
                    "Iron".to_string()
                ),
                (
                    "assets/localization/en/main.ftl".to_string(),
                    4,
                    "case".to_string(),
                    "Gate".to_string()
                ),
                (
                    "game/src/hud.rs".to_string(),
                    2,
                    "spelling".to_string(),
                    "Armour".to_string()
                ),
            ],
            "{doc}"
        );
        assert_eq!(doc["findings"][0]["suggestion"], "color");
        assert_eq!(doc["findings"][0]["id"], "colour-label");
        assert_eq!(doc["findings"][3]["suggestion"], "Armor");
        assert_eq!(doc["locales"], json!(["en"]));

        // An explicit locale is checked; an unknown one is a usage error.
        let mut a = args(&dir);
        a.locale.push("en-XA".into());
        let (ok, _) = lint_report(&a).expect("report");
        assert!(ok, "the pseudo text has no ASCII UK words");
        a.locale.push("fr".into());
        let err = lint_report(&a).expect_err("unknown locale");
        assert!(err.to_string().starts_with("loc_lint_text_usage"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn lint_text_respects_allow_and_proper_noun() {
        let dir = project("lint-text-allow");
        let mut a = args(&dir);
        a.allow.push("colour".into());
        a.proper_noun.push("Iron Gate".into());
        let (ok, doc) = lint_report(&a).expect("report");
        assert!(ok, "{doc}");

        // The project file carries the same lists.
        std::fs::write(
            dir.join(PROJECT_LINT_FILE),
            "# project words\nallow colour\nproper-noun Iron Gate\n",
        )
        .expect("write lint file");
        let (ok, doc) = lint_report(&args(&dir)).expect("report");
        assert!(ok, "{doc}");

        // Skipping a check drops only its findings.
        std::fs::remove_file(dir.join(PROJECT_LINT_FILE)).expect("remove lint file");
        let mut a = args(&dir);
        a.skip.push("case".into());
        let (_, doc) = lint_report(&a).expect("report");
        assert_eq!(found(&doc).len(), 1, "{doc}");

        std::fs::write(dir.join(PROJECT_LINT_FILE), "allow colour\nignore grey\n").expect("write lint file");
        let err = lint_report(&args(&dir)).expect_err("bad directive");
        assert!(err.to_string().starts_with("loc_lint_text_usage"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn lint_text_skips_non_player_strings() {
        let dir = project("lint-text-skip");
        std::fs::write(
            dir.join("assets/localization/en/main.ftl"),
            "menu-title = Main Menu\n",
        )
        .expect("write ftl");
        std::fs::create_dir_all(dir.join("game/src")).expect("src dir");
        let source = r#"// A comment about the "Colour wheel is grey."
#[doc = "Colour wheel is grey."]
pub fn setup(world: &mut World) {
    let key = "colour_key";
    let path = "assets/ui/colour.png";
    let id = "colour-wheel";
    let word = "colour";
    let fmt = format!("Colour {}", 3);
    let module = "hud::colour";
    let title = loc!("colour-title");
    assert!(ok, "Colour must be set.");
    tracing::info!("Colour updated.");
    let n = value.expect("Colour wheel is grey.");
}

#[cfg(test)]
mod tests {
    #[test]
    fn colours() {
        let shown = "Colour wheel is grey.";
    }
}
"#;
        std::fs::write(dir.join("game/src/setup.rs"), source).expect("write rs");
        std::fs::create_dir_all(dir.join("game/tests")).expect("tests dir");
        std::fs::write(
            dir.join("game/tests/it.rs"),
            "const S: &str = \"Colour me grey.\";\n",
        )
        .expect("write rs");
        let mut a = args(&dir);
        a.source.push(PathBuf::from("game"));
        let (ok, doc) = lint_report(&a).expect("report");
        assert!(ok, "{doc}");
        assert_eq!(doc["source_files"], 1);
        assert_eq!(doc["strings"], 1, "only the ftl message is player text: {doc}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
