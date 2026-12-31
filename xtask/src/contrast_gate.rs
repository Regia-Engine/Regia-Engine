// SPDX-License-Identifier: MPL-2.0
//! `cargo xtask contrast-gate`: WCAG 2.x contrast gate over every design token theme and every mode
//! (ADR-15346).
//!
//! Reads every `.tokens.ron` theme under the workspace's theme directories
//! (`crates/regia_style/assets/themes` and `crates/regia_ui/assets/themes`, or explicit `--path`
//! files/directories) plus the built-in game-UI `.theme.ron` set projected through
//! [`UiThemeTokens::from_ui_theme_set`]. Resolves every mode, verifies there are no dangling
//! aliases or reference cycles, and computes WCAG 2.x contrast ratios for every semantic
//! foreground/background pair. Any normal-text pair below `4.5:1` or large-text/icon pair below
//! `3.0:1` (`7.0:1` / `4.5:1` / `3.0:1` under `--level aaa`) fails the gate with a non-zero exit
//! code.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context, Result};
use clap::Args as ClapArgs;
use regia_ui::design_tokens::{
    ContrastCheckRow, ContrastLevel, ContrastReport, DESIGN_TOKENS_SUFFIX, DesignTokenFile, UiThemeTokens,
};
use regia_ui::theme_resolve::builtin_theme_set;
use serde_json::json;

/// Default directories scanned for workspace `.tokens.ron` theme files.
pub const DEFAULT_TOKEN_DIRS: [&str; 2] = [
    "crates/regia_style/assets/themes",
    "crates/regia_ui/assets/themes",
];

/// Command-line options for `cargo xtask contrast-gate`.
#[derive(ClapArgs, Clone, Debug, Default)]
pub struct Args {
    /// Specific `.tokens.ron` file(s) or directory(ies) to check instead of the default workspace
    /// theme directories.
    #[arg(long)]
    pub path: Vec<PathBuf>,
    /// WCAG level (`aa` default: 4.5:1 text / 3:1 large text & icons; `aaa`: 7:1 / 4.5:1 / 3:1).
    #[arg(long, default_value = "aa")]
    pub level: String,
    /// Print machine-readable JSON to stdout.
    #[arg(long)]
    pub json: bool,
    /// Skip checking the built-in game-UI `.theme.ron` set when `--path` is not set.
    #[arg(long)]
    pub skip_ui_themes: bool,
}

/// Aggregated result of running the contrast gate across one or more token themes.
#[derive(Debug, Clone)]
pub struct GateOutcome {
    /// Target WCAG level.
    pub level: ContrastLevel,
    /// Reports per checked theme.
    pub reports: Vec<ContrastReport>,
    /// Parse or alias-resolution errors encountered before contrast evaluation.
    pub load_errors: Vec<String>,
}

impl GateOutcome {
    /// True when no load errors occurred, at least one report was checked, and every pair passed.
    #[must_use]
    pub fn passed(&self) -> bool {
        self.load_errors.is_empty() && !self.reports.is_empty() && self.reports.iter().all(|r| r.passed)
    }

    /// Total number of contrast pairs measured across all reports.
    #[must_use]
    pub fn total_pairs(&self) -> usize {
        self.reports.iter().map(|r| r.total).sum()
    }

    /// Total number of failing pairs across all reports.
    #[must_use]
    pub fn total_failures(&self) -> usize {
        self.reports.iter().map(|r| r.failing).sum()
    }

    /// Iterator over every failing row across all reports.
    pub fn failures(&self) -> impl Iterator<Item = &ContrastCheckRow> {
        self.reports.iter().flat_map(ContrastReport::failures)
    }
}

/// Discovers every `*.tokens.ron` file under `paths` (each may be a file or directory), sorted.
pub fn collect_token_files(paths: &[PathBuf]) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    for p in paths {
        if p.is_file() {
            out.push(p.clone());
        } else if p.is_dir() {
            let entries = std::fs::read_dir(p).with_context(|| format!("reading {}", p.display()))?;
            for entry in entries {
                let entry = entry.with_context(|| format!("iterating {}", p.display()))?;
                let child = entry.path();
                if child.is_file()
                    && child
                        .file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.ends_with(DESIGN_TOKENS_SUFFIX))
                {
                    out.push(child);
                }
            }
        }
    }
    out.sort();
    out.dedup();
    Ok(out)
}

/// Runs the WCAG 2.x contrast gate over `files` (and optionally the built-in game-UI `.theme.ron`
/// set) at `level`.
#[must_use]
pub fn evaluate_files(files: &[PathBuf], include_builtin_ui_set: bool, level: ContrastLevel) -> GateOutcome {
    let mut reports = Vec::new();
    let mut load_errors = Vec::new();

    for path in files {
        match DesignTokenFile::load_file(path) {
            Ok(file) => match file.contrast_report(None, level) {
                Ok(report) => reports.push(report),
                Err(err) => load_errors.push(format!("{}: {err}", path.display())),
            },
            Err(err) => load_errors.push(format!("{}: {err}", path.display())),
        }
    }

    if include_builtin_ui_set {
        let set = builtin_theme_set();
        match DesignTokenFile::from_ui_theme_set("builtin-ui-theme-set", &set)
            .and_then(|file| file.contrast_report(None, level))
        {
            Ok(report) => reports.push(report),
            Err(err) => load_errors.push(format!("builtin-ui-theme-set: {err}")),
        }
    }

    GateOutcome {
        level,
        reports,
        load_errors,
    }
}

/// Runs `cargo xtask contrast-gate` against the repository rooted at `root`.
pub fn run(root: &Path, args: &Args) -> Result<ExitCode> {
    let level = ContrastLevel::parse(&args.level)
        .with_context(|| format!("unknown --level `{}` (expected `aa` or `aaa`)", args.level))?;
    let targets: Vec<PathBuf> = if args.path.is_empty() {
        DEFAULT_TOKEN_DIRS.iter().map(|d| root.join(d)).collect()
    } else {
        args.path
            .iter()
            .map(|p| if p.is_absolute() { p.clone() } else { root.join(p) })
            .collect()
    };
    let files = collect_token_files(&targets)?;
    let include_ui_set = args.path.is_empty() && !args.skip_ui_themes;
    let outcome = evaluate_files(&files, include_ui_set, level);

    if args.json {
        let payload = json!({
            "level": outcome.level.name(),
            "passed": outcome.passed(),
            "themes": outcome.reports.len(),
            "total_pairs": outcome.total_pairs(),
            "total_failures": outcome.total_failures(),
            "load_errors": outcome.load_errors,
            "reports": outcome.reports,
        });
        println!("{}", serde_json::to_string_pretty(&payload)?);
    } else {
        for report in &outcome.reports {
            let status = if report.passed { "PASS" } else { "FAIL" };
            println!(
                "contrast-gate [{status}] {}: {} mode(s) [{}], {}/{} pairs passing ({})",
                report.theme,
                report.modes.len(),
                report.modes.join(", "),
                report.passing,
                report.total,
                outcome.level.name(),
            );
        }
        for err in &outcome.load_errors {
            eprintln!("contrast-gate ERROR: {err}");
        }
        for row in outcome.failures() {
            if let Some(err) = &row.error {
                eprintln!(
                    "contrast-gate FAIL: {} [{}] {} ({} on {}): {err}",
                    row.theme, row.mode, row.label, row.foreground_token, row.background_token
                );
            } else {
                eprintln!(
                    "contrast-gate FAIL: {} [{}] {} ({} {} on {} {}): {:.2}:1 < {:.1}:1 ({})",
                    row.theme,
                    row.mode,
                    row.label,
                    row.foreground_token,
                    row.foreground_hex,
                    row.background_token,
                    row.background_hex,
                    row.ratio,
                    row.required,
                    row.role.name(),
                );
            }
        }
    }

    Ok(if outcome.passed() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn workspace_root() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .canonicalize()
            .expect("workspace root")
    }

    #[test]
    fn workspace_design_tokens_pass_the_contrast_gate_in_every_mode() {
        let root = workspace_root();
        let dirs: Vec<PathBuf> = DEFAULT_TOKEN_DIRS.iter().map(|d| root.join(d)).collect();
        let files = collect_token_files(&dirs).expect("collect");
        assert!(
            files.len() >= 2,
            "expected editor brand and game-UI token files, found {files:?}"
        );
        let outcome = evaluate_files(&files, true, ContrastLevel::Aa);
        assert!(
            outcome.load_errors.is_empty(),
            "load errors: {:?}",
            outcome.load_errors
        );
        let failures: Vec<&ContrastCheckRow> = outcome.failures().collect();
        assert!(outcome.passed(), "workspace contrast gate failed: {failures:#?}");
        assert!(outcome.total_pairs() > 200, "pairs={}", outcome.total_pairs());
    }

    #[test]
    fn contrast_gate_fails_on_low_contrast_text_and_icons_and_passes_large_text_above_3() {
        let dir = regia_test_utils::unique_temp_dir("xtask-contrast-gate");
        let bad_path = dir.join("low-contrast.tokens.ron");
        // #8a8a8a on #ffffff = 3.48:1 (fails 4.5:1 normal_text, passes 3:1 large_text/icon).
        // #b0b0b0 on #ffffff = 2.16:1 (fails 3:1 icon).
        let ron = r##"(
            format_version: 1,
            name: "low-contrast",
            default_mode: "light",
            primitives: {
                "bg": "#ffffff",
                "mid": "#8a8a8a",
                "faint": "#b0b0b0",
            },
            semantic: {
                "surface": "@bg",
                "text.body": "@mid",
                "text.large": "@mid",
                "icon.low": "@faint",
            },
            modes: { "light": {} },
            contrast_pairs: [
                (foreground: "text.body", background: "surface", role: normal_text, label: "body text"),
                (foreground: "text.large", background: "surface", role: large_text, label: "large text"),
                (foreground: "icon.low", background: "surface", role: icon, label: "faint icon"),
            ],
        )"##;
        std::fs::write(&bad_path, ron).expect("write");
        let outcome = evaluate_files(&[bad_path], false, ContrastLevel::Aa);
        assert!(!outcome.passed());
        assert_eq!(outcome.total_pairs(), 3);
        assert_eq!(outcome.total_failures(), 2);
        let labels: Vec<&str> = outcome.failures().map(|r| r.label.as_str()).collect();
        assert_eq!(labels, vec!["body text", "faint icon"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn contrast_gate_fails_on_dangling_alias() {
        let dir = regia_test_utils::unique_temp_dir("xtask-contrast-gate-alias");
        let bad_path = dir.join("dangling.tokens.ron");
        let ron = r##"(
            format_version: 1,
            name: "dangling",
            default_mode: "dark",
            primitives: { "bg": "#000000" },
            semantic: { "surface": "@bg", "text": "@missing" },
            modes: { "dark": {} },
            contrast_pairs: [
                (foreground: "text", background: "surface", role: normal_text, label: "body"),
            ],
        )"##;
        std::fs::write(&bad_path, ron).expect("write");
        let outcome = evaluate_files(&[bad_path], false, ContrastLevel::Aa);
        assert!(!outcome.passed());
        assert_eq!(outcome.load_errors.len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
