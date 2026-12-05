// SPDX-License-Identifier: MPL-2.0
//! `regia assets chunks --budget [--max-size <SIZE>] [--max-total <SIZE>] [--baseline <FILE>]`: the
//! chunk size-budget gate for CI (spec 40 § 11, ADR-2710, ADR-8699).
//!
//! The limits come from the project's `[content.budgets]` policy for the platform (per project,
//! per target, per chunk) with the command-line flags as explicit overrides, resolved by
//! [`regia_asset_pipeline::chunk_budgets::BudgetPolicy::resolve`], the same resolver the cook, the
//! package and the editor's Content Chunks panel use. Each chunk is measured (`--measure disk`, the
//! default: its pak's bytes, bound to the current content manifest, build id and target;
//! `--measure cooked`: its decompressed cooked bytes, which are not a resident-memory or VRAM
//! estimate) and compared with its limit, and the sum with the total limit. Any failure prints the
//! budget table (or JSON with `--json`) and exits non-zero with the first problem's code:
//! `content_size_budget` (over), `content_size_unmeasured` (no pak; never a silent zero),
//! `content_size_stale` (a pak that is not the current build's), `content_size_unknown`
//! (unreadable evidence) or `content_size_overflow` (the sum saturated).

use anyhow::{Result, bail};
use regia_asset_pipeline::chunk_budgets::{
    BudgetMeasure, BudgetOverrides, baseline_size_map, contributor_diff, diff_json,
};
use regia_asset_pipeline::cook_cache::parse_size;
use serde_json::Value;

use super::content::AssetsChunksArgs;

/// Most changed assets a contributor diff lists (counts and byte sums cover every change).
pub const MAX_DIFF_LISTED: usize = 50;

/// What a budget measures (`--measure`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum Measure {
    /// Pak bytes on disk (what a player downloads).
    #[default]
    Disk,
    /// Decompressed cooked bytes: a data size, not a resident-memory (RSS) or VRAM estimate.
    #[value(alias = "memory")]
    Cooked,
}

impl From<Measure> for BudgetMeasure {
    fn from(m: Measure) -> Self {
        match m {
            Measure::Disk => Self::Disk,
            Measure::Cooked => Self::Cooked,
        }
    }
}

/// The overrides the flags give.
///
/// # Errors
/// A size that does not parse.
pub fn overrides(args: &AssetsChunksArgs) -> Result<BudgetOverrides> {
    let parse = |flag: &str, v: &Option<String>| -> Result<Option<u64>> {
        v.as_deref()
            .map(|t| parse_size(t).map_err(|e| anyhow::anyhow!("{flag}: {e}")))
            .transpose()
    };
    Ok(BudgetOverrides {
        measure: args.measure.map(Into::into),
        max_size: parse("--max-size", &args.max_size)?,
        max_total: parse("--max-total", &args.max_total)?,
    })
}

/// Runs the gate: the text or JSON, and the failure (led by its reason code) when it fails.
///
/// # Errors
/// A size that does not parse, a malformed `[content.budgets]` (`content_budget_policy`), no
/// cooked registry, or a `--baseline` that does not read or is not comparable
/// (`content_budget_baseline`).
pub fn gate(args: &AssetsChunksArgs) -> Result<(String, Option<String>)> {
    let overrides = overrides(args)?;
    let check = super::content::budget_check(&args.project, args.platform.as_ref(), &overrides, true)?;
    let evaluation = &check.evaluation;
    let diff = match &args.baseline {
        Some(path) => {
            let text = std::fs::read_to_string(path)
                .map_err(|e| anyhow::anyhow!("content_budget_baseline: reading {}: {e}", path.display()))?;
            let report: Value = serde_json::from_str(&text).map_err(|e| {
                anyhow::anyhow!(
                    "content_budget_baseline: {} is not a JSON report: {e}",
                    path.display()
                )
            })?;
            let before = baseline_size_map(&report, &evaluation.budget.target, evaluation.budget.measure)
                .map_err(anyhow::Error::msg)?;
            Some(contributor_diff(&before, &check.size_map))
        }
        None => None,
    };
    let text = if args.json {
        let mut value = evaluation.to_json();
        value["size_map"] = serde_json::to_value(&check.size_map)?;
        value["size_map_measure"] = "cooked".into();
        value["contributor_diff"] = diff
            .as_ref()
            .map_or(Value::Null, |d| diff_json(d, MAX_DIFF_LISTED));
        serde_json::to_string_pretty(&value)?
    } else {
        let mut text = evaluation.to_text();
        if let Some(diff) = &diff {
            text.push_str(&format!(
                "\ncontributors since the baseline (cooked bytes): {} changed",
                diff.len()
            ));
            for d in diff.iter().take(MAX_DIFF_LISTED) {
                text.push_str(&format!(
                    "\n  {:>+14} {:<16} {} ({} -> {})",
                    d.delta(),
                    d.chunk,
                    d.path,
                    d.before,
                    d.after
                ));
            }
        }
        text
    };
    let problems = evaluation.problems();
    let failure = problems.first().map(|first| {
        format!(
            "{}: chunk budget check failed for {} ({} problem(s); table above)",
            first.code,
            evaluation.budget.target,
            problems.len()
        )
    });
    Ok((text, failure))
}

/// [`gate`], failing the command with the failure's message.
///
/// # Errors
/// See [`gate`], plus any budget problem.
pub fn run_gate(args: &AssetsChunksArgs) -> Result<()> {
    let (text, failure) = gate(args)?;
    println!("{text}");
    if let Some(failure) = failure {
        bail!("{failure}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_take_binary_units() {
        assert_eq!(parse_size("3MiB"), Ok(3 << 20));
        assert_eq!(parse_size("512KiB"), Ok(512 << 10));
        assert_eq!(parse_size("1048576"), Ok(1 << 20));
        assert!(parse_size("lots").is_err());
    }

    #[test]
    fn memory_is_the_old_name_of_cooked() {
        use clap::ValueEnum;
        assert_eq!(Measure::from_str("memory", false), Ok(Measure::Cooked));
        assert_eq!(BudgetMeasure::from(Measure::Cooked).label(), "cooked");
    }
}
