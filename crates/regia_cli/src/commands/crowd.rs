// SPDX-License-Identifier: MPL-2.0
//! `regia crowd check <file>...`: check crowd files (`docs/formats/crowds.md`, `book/agents/crowd-files.md`).
//!
//! Each file goes through the loader of its format, chosen by its suffix. A problem prints its stable code and
//! field path. The command exits non-zero when a file has one.

use std::path::PathBuf;

use anyhow::{Result, bail};
use clap::{Args, Subcommand};
use regia_agent::crowd_files::{CrowdFileReport, check_crowd_file};

/// `regia crowd` subcommands.
#[derive(Debug, Subcommand)]
pub enum CrowdCommand {
    /// Check crowd files with the engine's loaders; exits non-zero on errors.
    Check(CheckArgs),
}

/// `regia crowd check`.
#[derive(Debug, Args)]
pub struct CheckArgs {
    /// `.crowdbrain.ron`, `.motiontree.ron`, `.crowdplace.ron`, `.crowdarchetype.ron` or `.crowdbake.bin` files.
    #[arg(required = true)]
    pub files: Vec<PathBuf>,
    /// Print one JSON report instead of lines.
    #[arg(long)]
    pub json: bool,
}

fn line(report: &CrowdFileReport) -> String {
    let file = report.path.as_deref().unwrap_or_default();
    let Some(error) = report.errors.first() else {
        return format!(
            "ok {file}: {} v{} \"{}\"",
            report.format.unwrap_or_default(),
            report.format_version.unwrap_or_default(),
            report.name.as_deref().unwrap_or_default()
        );
    };
    let at = error
        .path
        .as_ref()
        .map(|p| format!(" at {p}"))
        .unwrap_or_default();
    format!("error {file}: {}{at}: {}", error.code, error.message)
}

/// Run `regia crowd`.
///
/// # Errors
///
/// When any file has an error (after printing every report).
pub fn run(command: &CrowdCommand) -> Result<()> {
    let CrowdCommand::Check(args) = command;
    let reports: Vec<_> = args
        .files
        .iter()
        .map(|file| check_crowd_file(file, &file.to_string_lossy(), None))
        .collect();
    if args.json {
        println!("{}", serde_json::to_string_pretty(&reports)?);
    } else {
        for report in &reports {
            println!("{}", line(report));
        }
    }
    let failed = reports.iter().filter(|r| !r.ok).count();
    if failed > 0 {
        bail!("{failed} of {} crowd files have errors", reports.len());
    }
    Ok(())
}
