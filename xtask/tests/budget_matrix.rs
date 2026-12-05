// SPDX-License-Identifier: MPL-2.0
//! The agreed performance budget matrix (`docs/perf-budgets.md`, ADR-10119, v0.8 exit bar 4) is complete: every
//! (device, metric) cell has a row with a bar, a source, a command or a named tool gap, and a status; no farm device
//! is "not measured"; every cargo command it cites names a real package, target or xtask subcommand.

use std::path::Path;

use xtask::budget_matrix;

#[test]
fn the_budget_matrix_is_complete() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let report = match budget_matrix::check(&root) {
        Ok(r) => r,
        Err(e) => panic!("{e:#}"),
    };
    let lines: Vec<String> = report
        .findings
        .iter()
        .map(|f| {
            format!(
                "{}:{}: {}: {}",
                budget_matrix::MATRIX_PATH,
                f.line,
                f.code,
                f.message
            )
        })
        .collect();
    assert!(lines.is_empty(), "budget matrix problems:\n{}", lines.join("\n"));
    let farm = report.matrix.devices.iter().filter(|d| d.farm).count();
    assert!(
        farm >= 10,
        "the matrix lists {farm} farm devices; the brief's set is 10"
    );
    assert!(
        report.matrix.metrics.len() >= 7,
        "the matrix lists {} metrics",
        report.matrix.metrics.len()
    );
}
