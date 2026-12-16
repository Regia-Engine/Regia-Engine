// SPDX-License-Identifier: MPL-2.0
//! `regia assets fix-redirects`: rewrites the project's own path references that still name a
//! moved asset's old path, so they stop relying on `assets/.redirects.ron`
//! (`book/agents/asset-redirects.md`). The table is kept: references outside the project still
//! need it.

use std::path::PathBuf;

use anyhow::Result;
use clap::Args;
use regia_asset::project_ops::{FixRedirectsReport, fix_redirect_references};
use regia_asset::redirects::{Redirects, RedirectsError};
use serde_json::json;

/// `regia assets fix-redirects` arguments.
#[derive(Debug, Args)]
pub struct AssetsFixRedirectsArgs {
    /// Project directory (contains `assets/` and `Regia.toml`).
    #[arg(long, default_value = ".")]
    pub project: PathBuf,
    /// Report what would be rewritten without writing.
    #[arg(long, default_value_t = false)]
    pub dry_run: bool,
    /// Print a JSON summary on stdout (agents and CI).
    #[arg(long, default_value_t = false)]
    pub json: bool,
}

/// `anyhow` error carrying the stable code first (`redirects_invalid: ...`).
fn coded(code: &str, error: &RedirectsError) -> anyhow::Error {
    anyhow::anyhow!("{code}: {error}")
}

/// The report as JSON (`dry_run` echoes the flag).
fn report_json(report: &FixRedirectsReport, dry_run: bool) -> serde_json::Value {
    json!({
        "dry_run": dry_run,
        "redirects": report.redirects,
        "rewritten": report
            .rewritten
            .iter()
            .map(|r| json!({ "file": r.file, "from": r.from, "to": r.to }))
            .collect::<Vec<_>>(),
        "shadowed": report.shadowed,
        "missing_target": report.missing_target,
    })
}

/// Runs `regia assets fix-redirects` and returns what to print.
///
/// # Errors
///
/// The redirect table does not read or parse (`redirects_invalid`), or a file cannot be written
/// (`redirects_write_failed`).
pub fn run(args: &AssetsFixRedirectsArgs) -> Result<String> {
    // The table is read first so a table that does not read or parse is `redirects_invalid`
    // (as in the agent methods); an I/O error after that is a failed rewrite.
    Redirects::load(&args.project).map_err(|e| coded("redirects_invalid", &e))?;
    let report = fix_redirect_references(&args.project, args.dry_run).map_err(|e| match e {
        RedirectsError::Parse(_) => coded("redirects_invalid", &e),
        RedirectsError::Io { .. } => coded("redirects_write_failed", &e),
    })?;
    if args.json {
        return Ok(serde_json::to_string_pretty(&report_json(&report, args.dry_run))?);
    }
    let files: std::collections::BTreeSet<&str> = report.rewritten.iter().map(|r| r.file.as_str()).collect();
    let mut text = format!(
        "redirects: {} in the table (kept); {} reference(s) in {} file(s) {}",
        report.redirects,
        report.rewritten.len(),
        files.len(),
        if args.dry_run {
            "to rewrite (dry run)"
        } else {
            "rewritten"
        }
    );
    for r in &report.rewritten {
        text.push_str(&format!("\n  {}: {} -> {}", r.file, r.from, r.to));
    }
    for from in &report.shadowed {
        text.push_str(&format!("\n  skipped {from}: a real file is there again"));
    }
    for from in &report.missing_target {
        text.push_str(&format!("\n  skipped {from}: its target is not on disk"));
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fix_redirects_prints_and_rewrites() {
        let root = regia_test_utils::unique_temp_dir("cli-fix-redirects");
        let assets = root.join("assets");
        std::fs::create_dir_all(assets.join("props")).expect("props");
        std::fs::write(assets.join("props/boulder.glb"), b"glb").expect("target");
        std::fs::write(assets.join("one.scene.ron"), "(mesh: \"old/rock.glb\")\n").expect("scene");
        let mut table = regia_asset::redirects::Redirects::new();
        table.insert(
            "assets/old/rock.glb",
            regia_asset::AssetId::NIL,
            "assets/props/boulder.glb",
        );
        table.save(&root).expect("save table");
        let mut args = AssetsFixRedirectsArgs {
            project: root.clone(),
            dry_run: true,
            json: true,
        };
        let dry: serde_json::Value = serde_json::from_str(&run(&args).expect("dry run")).expect("json");
        assert_eq!(dry["dry_run"], true);
        assert_eq!(dry["redirects"], 1);
        assert_eq!(dry["rewritten"][0]["file"], "assets/one.scene.ron");
        args.dry_run = false;
        args.json = false;
        let text = run(&args).expect("fix");
        assert!(text.contains("1 reference(s) in 1 file(s) rewritten"), "{text}");
        assert_eq!(
            std::fs::read_to_string(assets.join("one.scene.ron")).expect("read"),
            "(mesh: \"props/boulder.glb\")\n"
        );
        std::fs::write(
            regia_asset::redirects::Redirects::path_in(&root),
            b"(format_version: 1, redirects: [",
        )
        .expect("corrupt");
        let error = run(&args).expect_err("corrupt table");
        assert!(error.to_string().starts_with("redirects_invalid: "), "{error}");
        let _ = std::fs::remove_dir_all(root);
    }
}
