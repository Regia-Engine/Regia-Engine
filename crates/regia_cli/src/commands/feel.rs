// SPDX-License-Identifier: MPL-2.0
//! `regia feel`: compare two feel recordings, record a built-in feel scenario (ADR-14443,
//! ADR-14792, `book/how-to/play/check-vehicle-feel.md`).
//!
//! - `regia feel compare BEFORE.feelrec AFTER.feelrec --tol T.feeltol.ron [--json]` prints the
//!   report (failing metrics and channels first) and exits 1 when the comparison fails; a file that
//!   does not parse is an error with its stable `feel_*` code.
//! - `regia feel record --scenario <name> --out FILE` runs one of
//!   `regia_physics::feel::SCENARIOS` with the default hull or car and writes the `.feelrec`.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use clap::{Args, Subcommand};
use regia_feel::{FeelError, FeelReport, FeelTolerance, Recording, compare};
use regia_physics::feel::{SCENARIOS, run_scenario, write_recording};

/// Largest `.feeltol.ron` read; the format's own reader refuses more.
const MAX_TOLERANCE_BYTES: u64 = 1 << 20;
/// Largest `.feelrec` read: 10 million rows of a few channels is far below this.
const MAX_RECORDING_BYTES: u64 = 2 << 30;

/// `regia feel` subcommands.
#[derive(Debug, Subcommand)]
pub enum FeelCommand {
    /// Compare two `.feelrec` recordings under a `.feeltol.ron` tolerance; exits 1 when it fails.
    Compare(CompareArgs),
    /// Run a built-in feel scenario and write its `.feelrec`.
    Record(RecordArgs),
}

/// `regia feel compare`.
#[derive(Debug, Args)]
pub struct CompareArgs {
    /// The baseline recording.
    pub before: PathBuf,
    /// The recording to check against it.
    pub after: PathBuf,
    /// The tolerance spec.
    #[arg(long = "tol")]
    pub tolerance: PathBuf,
    /// Print the report as JSON (`feel-report` v1) instead of text.
    #[arg(long)]
    pub json: bool,
}

/// `regia feel record`.
#[derive(Debug, Args)]
pub struct RecordArgs {
    /// The scenario: `hover-accel`, `hover-coast`, `hover-turn`, `car-accel`, `car-skidpad` or
    /// `car-bump-strip`.
    #[arg(long)]
    pub scenario: String,
    /// The `.feelrec` file to write.
    #[arg(long)]
    pub out: PathBuf,
    /// The `build` meta value stamped into the recording.
    #[arg(long, default_value = "local")]
    pub build: String,
}

/// The comparison failed: at least one metric or channel is outside its tolerance.
#[derive(Debug)]
pub struct FeelFailed {
    /// Failing metric names, then failing channel names.
    pub failing: Vec<String>,
}

impl std::fmt::Display for FeelFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "feel moved: {}", self.failing.join(", "))
    }
}

impl std::error::Error for FeelFailed {}

fn read_capped(path: &Path, cap: u64) -> Result<String> {
    let len = std::fs::metadata(path)
        .with_context(|| format!("[feel_io] {}", path.display()))?
        .len();
    if len > cap {
        bail!(
            "[feel_io] {}: {len} bytes, over the {cap} byte limit",
            path.display()
        );
    }
    std::fs::read_to_string(path).with_context(|| format!("[feel_io] {}", path.display()))
}

fn coded(path: &Path, e: FeelError) -> anyhow::Error {
    anyhow::anyhow!("[{}] {}: {e}", e.code(), path.display())
}

/// Reads and parses a `.feelrec`.
///
/// # Errors
///
/// `[feel_io]` when the file cannot be read; the format's code when it does not parse.
pub fn load_recording(path: &Path) -> Result<Recording> {
    Recording::parse(&read_capped(path, MAX_RECORDING_BYTES)?).map_err(|e| coded(path, e))
}

/// Reads and parses a `.feeltol.ron`.
///
/// # Errors
///
/// `[feel_io]` when the file cannot be read; the format's code when it does not parse.
pub fn load_tolerance(path: &Path) -> Result<FeelTolerance> {
    FeelTolerance::from_ron_str(&read_capped(path, MAX_TOLERANCE_BYTES)?).map_err(|e| coded(path, e))
}

/// The report of `before` against `after` under `tolerance` (the three files as paths).
///
/// # Errors
///
/// As [`load_recording`] and [`load_tolerance`]; `[feel_compare_invalid]` when the recordings
/// cannot be compared under the spec (a missing channel, a unit mismatch).
pub fn compare_files(before: &Path, after: &Path, tolerance: &Path) -> Result<FeelReport> {
    let b = load_recording(before)?;
    let a = load_recording(after)?;
    let tol = load_tolerance(tolerance)?;
    compare(&b, &a, &tol).map_err(|e| coded(after, e))
}

/// Run `regia feel`.
///
/// # Errors
///
/// [`FeelFailed`] when a comparison fails (after printing the report); a file or scenario error.
pub fn run(command: &FeelCommand) -> Result<()> {
    match command {
        FeelCommand::Compare(args) => {
            let report = compare_files(&args.before, &args.after, &args.tolerance)?;
            if args.json {
                println!("{}", report.to_json());
            } else {
                print!("{}", report.to_text());
            }
            if !report.pass {
                let failing = report
                    .failing_metrics()
                    .into_iter()
                    .chain(report.failing_channels())
                    .map(str::to_string)
                    .collect();
                return Err(FeelFailed { failing }.into());
            }
            Ok(())
        }
        FeelCommand::Record(args) => {
            if !SCENARIOS.contains(&args.scenario.as_str()) {
                bail!(
                    "unknown feel scenario {:?}; the built-in scenarios are {}",
                    args.scenario,
                    SCENARIOS.join(", ")
                );
            }
            let recording = run_scenario(&args.scenario, &args.build)
                .with_context(|| format!("feel scenario {}", args.scenario))?;
            write_recording(&recording, &args.out).map_err(|e| coded(&args.out, e))?;
            println!(
                "wrote {} ({} rows, {} channels)",
                args.out.display(),
                recording.rows.len(),
                recording.channels.len()
            );
            Ok(())
        }
    }
}
