// SPDX-License-Identifier: MPL-2.0
//! `cargo xtask perf-contract` (ADR-16260): runs the nine parallel engine service contract benches
//! (`crates/regia_perf_contract`) in a release build and prints one table of serial and parallel
//! median/p95 per tick, with a parity column. Exit 1 when a service's parallel output differs
//! from its serial reference, 2 on a usage or setup error.

use std::path::Path;
use std::process::{Command, ExitCode};

use anyhow::{Context, Result};
use clap::Args as ClapArgs;

/// Arguments of `cargo xtask perf-contract`.
#[derive(ClapArgs, Debug, Clone, Default)]
pub struct Args {
    /// Match sizes in units, comma-separated (counts per tick interpolate between the 200 and
    /// 400 anchors).
    #[arg(long, value_delimiter = ',', default_values_t = [200usize, 400])]
    pub units: Vec<usize>,
    /// Compute pool threads (default: every hardware thread).
    #[arg(long)]
    pub workers: Option<usize>,
    /// Measured ticks per service.
    #[arg(long, default_value_t = 60)]
    pub ticks: u32,
    /// Warm-up ticks per service (parity-checked, not timed).
    #[arg(long, default_value_t = 10)]
    pub warmup: u32,
    /// Services to run, comma-separated (scheduler, spatial, collision, lua, draw-list,
    /// transforms, audio, vfx, snapshot); default all nine.
    #[arg(long, value_delimiter = ',')]
    pub only: Vec<String>,
    /// Workload seed.
    #[arg(long)]
    pub seed: Option<u64>,
    /// JSON rows instead of the table.
    #[arg(long)]
    pub json: bool,
}

/// The `cargo` arguments that run the bench binary with `args`.
pub fn cargo_args(args: &Args) -> Vec<String> {
    let mut a: Vec<String> = [
        "run",
        "--release",
        "-p",
        "regia_perf_contract",
        "--bin",
        "perf_contract",
        "--",
    ]
    .iter()
    .map(|s| (*s).to_string())
    .collect();
    if !args.units.is_empty() {
        let units: Vec<String> = args.units.iter().map(usize::to_string).collect();
        a.extend(["--units".to_string(), units.join(",")]);
    }
    if let Some(w) = args.workers {
        a.extend(["--workers".to_string(), w.to_string()]);
    }
    a.extend(["--ticks".to_string(), args.ticks.to_string()]);
    a.extend(["--warmup".to_string(), args.warmup.to_string()]);
    if !args.only.is_empty() {
        a.extend(["--only".to_string(), args.only.join(",")]);
    }
    if let Some(s) = args.seed {
        a.extend(["--seed".to_string(), s.to_string()]);
    }
    if args.json {
        a.push("--json".into());
    }
    a
}

/// Runs the benches and passes the binary's exit code through.
///
/// # Errors
///
/// When `cargo` cannot be started.
pub fn run(root: &Path, args: &Args) -> Result<ExitCode> {
    let status = Command::new(std::env::var("CARGO").unwrap_or_else(|_| "cargo".into()))
        .current_dir(root)
        .args(cargo_args(args))
        .status()
        .context("starting cargo run -p regia_perf_contract")?;
    Ok(match status.code() {
        Some(0) => ExitCode::SUCCESS,
        Some(1) => ExitCode::from(1),
        _ => ExitCode::from(2),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_args_run_both_shapes_in_release() {
        let args = Args {
            units: vec![200, 400],
            ticks: 60,
            warmup: 10,
            ..Args::default()
        };
        let a = cargo_args(&args);
        assert_eq!(
            &a[..7],
            [
                "run",
                "--release",
                "-p",
                "regia_perf_contract",
                "--bin",
                "perf_contract",
                "--"
            ]
        );
        assert!(a.windows(2).any(|w| w == ["--units", "200,400"]));
        assert!(a.windows(2).any(|w| w == ["--ticks", "60"]));
        assert!(!a.contains(&"--workers".to_string()));
        assert!(!a.contains(&"--json".to_string()));
    }

    #[test]
    fn options_pass_through() {
        let args = Args {
            units: vec![300],
            workers: Some(6),
            ticks: 5,
            warmup: 1,
            only: vec!["spatial".into(), "lua".into()],
            seed: Some(9),
            json: true,
        };
        let a = cargo_args(&args);
        for pair in [
            ["--units", "300"],
            ["--workers", "6"],
            ["--warmup", "1"],
            ["--only", "spatial,lua"],
            ["--seed", "9"],
        ] {
            assert!(a.windows(2).any(|w| w == pair), "{pair:?} missing from {a:?}");
        }
        assert_eq!(a.last().map(String::as_str), Some("--json"));
    }
}
