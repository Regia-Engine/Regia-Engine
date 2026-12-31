// SPDX-License-Identifier: MPL-2.0
//! `regia assets kit-check`: imports a drop folder of assets in a scratch project and reports every
//! file (`regia_asset_pipeline::kit_check`, book `agents/kit-check.md`). The project and the folder
//! are only read. `--json` prints the report `kit.check` gives an agent.

use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;

use anyhow::{Result, bail};
use clap::Args;
use regia_asset_pipeline::kit_check::{KitAssetRow, KitCheckOptions, KitReport, KitResult, check_kit};
use serde_json::json;

use super::assets_validate::UsageError;

/// `regia assets kit-check` arguments.
#[derive(Debug, Args)]
pub struct AssetsKitCheckArgs {
    /// The drop folder to check.
    #[arg(value_name = "FOLDER")]
    pub folder: PathBuf,
    /// Project whose import settings and budgets (`config/validation.ron`) apply.
    #[arg(long, default_value = ".")]
    pub project: PathBuf,
    /// Platform to cook for (`linux`, `windows`, `android`, `macos`). Defaults to host.
    #[arg(long)]
    pub platform: Option<String>,
    /// List the files and their kinds without importing anything.
    #[arg(long, default_value_t = false)]
    pub dry_run: bool,
    /// Exit 1 on warnings and broken budgets too.
    #[arg(long, default_value_t = false)]
    pub strict: bool,
    /// Print the report as JSON on stdout (agents and CI).
    #[arg(long, default_value_t = false)]
    pub json: bool,
}

/// Runs the check and prints the report.
///
/// # Errors
///
/// A file that did not import (with `--strict` also a warning or a broken budget), or, as a
/// [`UsageError`] (exit 2), a folder or project configuration that cannot be used. With `--json`
/// the latter also prints `{ok: false, error: {code, message}}`.
pub fn run(args: &AssetsKitCheckArgs) -> Result<()> {
    let mut options = KitCheckOptions::new(&args.project, &args.folder);
    options.dry_run = args.dry_run;
    if let Some(platform) = &args.platform {
        options.platform.clone_from(platform);
    }
    let report = match check_kit(&options, &AtomicBool::new(false)) {
        Ok(report) => report,
        Err(e) => {
            if args.json {
                let error = json!({ "code": e.code(), "message": e.to_string() });
                println!("{}", json!({ "ok": false, "error": error }));
            }
            return Err(UsageError(format!("{}: {e}", e.code())).into());
        }
    };
    if args.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        println!("{}", text(&report));
    }
    if !report.ok {
        bail!("the kit has files that do not import");
    }
    if args.strict && !report.clean {
        bail!("the kit has warnings or files over budget (--strict)");
    }
    Ok(())
}

fn row_text(out: &mut String, row: &KitAssetRow) {
    let result = match row.result {
        None => "-",
        Some(KitResult::Ok) => "ok",
        Some(KitResult::Warning) => "warning",
        Some(KitResult::Error) => "error",
    };
    let _ = write!(
        out,
        "\n{result:<8} {:<10} {:>12}  {}",
        row.kind,
        if row.result.is_some() {
            row.cooked_bytes
        } else {
            row.source_bytes
        },
        row.path
    );
    for error in &row.errors {
        let _ = write!(out, "\n         error: {error}");
    }
    for warning in &row.warnings {
        let _ = write!(out, "\n         warning: {warning}");
    }
    for broken in &row.limits {
        let _ = write!(
            out,
            "\n         over budget: {} {} (max {})",
            broken.limit, broken.value, broken.max
        );
    }
}

/// The human form of a report: one line per file with its messages below, then the totals.
fn text(report: &KitReport) -> String {
    let mut out = format!(
        "{:<8} {:<10} {:>12}  path",
        "result",
        "kind",
        if report.dry_run {
            "source bytes"
        } else {
            "cooked bytes"
        }
    );
    for row in &report.assets {
        row_text(&mut out, row);
    }
    for error in &report.errors {
        let _ = write!(out, "\nerror: {error}");
    }
    for warning in &report.warnings {
        let _ = write!(out, "\nwarning: {warning}");
    }
    let totals = &report.totals;
    if report.dry_run {
        let _ = write!(out, "\n{} file(s); dry run, nothing was imported", totals.files);
    } else {
        let _ = write!(
            out,
            "\n{} file(s): {} ok, {} warning, {} error; {} cooked bytes for {}",
            totals.files, totals.ok, totals.warnings, totals.errors, totals.cooked_bytes, report.platform
        );
    }
    out
}
