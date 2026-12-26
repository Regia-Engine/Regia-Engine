// SPDX-License-Identifier: MPL-2.0
//! `regia bake-mesh-maps <manifest>` (ADR-16813): bakes the mesh maps of a `meshbakebatch`
//! manifest with `regia_asset_pipeline::mesh_map_bake`. Relative paths in the manifest start at
//! its directory.
//!
//! The report has no time and no absolute path, so two runs of one manifest write the same bytes.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use clap::Args;
use regia_asset_pipeline::mesh_map_bake::{parse_batch_manifest, run_batch};

/// `regia bake-mesh-maps` arguments.
#[derive(Debug, Args)]
pub struct BakeMeshMapsArgs {
    /// The batch manifest (JSON, format `meshbakebatch`).
    pub manifest: PathBuf,
    /// Also write the JSON report to this file.
    #[arg(long, value_name = "FILE")]
    pub report: Option<PathBuf>,
    /// Print the JSON report instead of one line per item.
    #[arg(long, default_value_t = false)]
    pub json: bool,
}

/// Runs the batch. An item that fails does not stop the others; the command then ends with an
/// error after the report.
///
/// # Errors
/// An unreadable or invalid manifest, a report that cannot be written, or any failed item.
pub fn run(args: &BakeMeshMapsArgs) -> Result<()> {
    let text = std::fs::read_to_string(&args.manifest)
        .with_context(|| format!("read {}", args.manifest.display()))?;
    let manifest = parse_batch_manifest(&text).map_err(|e| anyhow!("{}: {}", e.code, e.message))?;
    let base = args.manifest.parent().unwrap_or(Path::new(""));
    let report = run_batch(&manifest, base, None).map_err(|e| anyhow!("{}: {}", e.code, e.message))?;
    if let Some(path) = &args.report {
        report
            .write(path)
            .map_err(|e| anyhow!("{}: {}", e.code, e.message))?;
    }
    if args.json {
        println!("{}", report.to_json());
    } else {
        for item in &report.items {
            match (&item.code, &item.message) {
                (Some(code), message) => {
                    println!("{} failed {code} {}", item.name, message.as_deref().unwrap_or(""));
                }
                _ => println!(
                    "{} baked {} files, {} of {} texels missed",
                    item.name,
                    item.outputs.len(),
                    item.missed_texels,
                    item.covered_texels
                ),
            }
        }
        println!("{} baked, {} failed", report.baked, report.failed);
    }
    if report.failed > 0 {
        bail!("{} of {} bakes failed", report.failed, report.items.len());
    }
    Ok(())
}
