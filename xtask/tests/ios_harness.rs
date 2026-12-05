// SPDX-License-Identifier: MPL-2.0
//! Public command and documentation contract for the iOS harness.
use std::process::Command;

use anyhow::{Context, Result};

#[test]
fn ios_commands_are_discoverable_and_require_explicit_simulator_selection() -> Result<()> {
    for name in ["ios-check", "ios-test-runner", "ios-sim-pass"] {
        let output = Command::new(env!("CARGO_BIN_EXE_xtask"))
            .args([name, "--help"])
            .output()?;
        assert!(
            output.status.success(),
            "{name}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("--out"));
    }
    for args in [vec!["ios-test-runner", "--sim"], vec!["ios-sim-pass"]] {
        let output = Command::new(env!("CARGO_BIN_EXE_xtask")).args(args).output()?;
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("--udid"));
    }
    let output = Command::new(env!("CARGO_BIN_EXE_xtask"))
        .args([
            "ios-test-runner",
            "--udid",
            "75AB7516-1234-abcd-ABCD-0123456789AB",
        ])
        .output()?;
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("ios_test_transport_required"));
    Ok(())
}

#[test]
fn ios_harness_has_an_agent_guide_and_coverage_row() -> Result<()> {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .context("workspace root")?;
    let guide = std::fs::read_to_string(root.join("book/agents/ios-harness.md"))?;
    let coverage = std::fs::read_to_string(root.join("book/COVERAGE.md"))?;
    assert!(coverage.contains("agents/ios-harness.md"));
    for token in [
        "ios-check",
        "ios-test-runner",
        "ios-sim-pass",
        "ios_needs_macos",
        "IOS-13",
        "IOS-14",
        "summary.json",
    ] {
        assert!(guide.contains(token), "guide omits {token}");
    }
    Ok(())
}

#[test]
fn ios_check_dry_run_publishes_unmeasured_results_without_apple_tools() -> Result<()> {
    let out = regia_test_utils::unique_temp_dir("ios-check-dry-run");
    let output = Command::new(env!("CARGO_BIN_EXE_xtask"))
        .args(["ios-check", "--dry-run", "--out"])
        .arg(&out)
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let summary: serde_json::Value = serde_json::from_slice(&std::fs::read(out.join("summary.json"))?)?;
    assert_eq!(summary["dry_run"], true);
    assert_eq!(summary["complete"], true);
    let results = summary["results"].as_array().context("results array")?;
    assert_eq!(results.len(), 4, "both targets, check and clippy");
    assert!(results.iter().all(|row| row["passed"].is_null()));
    for row in results {
        let packages = row["packages"].as_array().context("package array")?;
        assert!(!packages.iter().any(|name| name == "regia_editor"));
    }
    std::fs::remove_dir_all(out)?;
    Ok(())
}
