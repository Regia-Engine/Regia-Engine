// SPDX-License-Identifier: MPL-2.0
//! iOS build rung, selected from the architecture table (spec 140, ADR-10921).
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Result, bail};
use serde_json::{Value, json};

/// Apple's supported Rust targets, device then Simulator.
pub const TARGETS: [&str; 2] = ["aarch64-apple-ios", "aarch64-apple-ios-sim"];
/// Runtime crates whose warnings are errors in IOS-01.
pub const LINT_PACKAGES: [&str; 12] = [
    "regia_platform",
    "regia_input",
    "regia_audio",
    "regia_render",
    "regia_agent",
    "regia_agent_content",
    "regia_agent_core",
    "regia_agent_play",
    "regia_agent_render",
    "regia_agent_sim",
    "regia_agent_world",
    "regia",
];

/// Options for the build rung.
#[derive(Debug, clap::Args)]
pub struct Args {
    /// Artifact directory (logs and summary.json).
    #[arg(long, default_value = "target/ios-check")]
    pub out: PathBuf,
    /// Print the package selection without invoking Apple tools.
    #[arg(long)]
    pub dry_run: bool,
}

/// Select runtime crates, excluding the unsupported SDK and dynamic-code crates in spec 140 § 11.
pub fn supported_package(name: &str) -> bool {
    crate::layers::layer_of(name).is_some_and(|layer| layer.is_runtime())
        && !matches!(
            name,
            "regia_steam"
                | "regia_dlss"
                | "regia_xess"
                | "regia_dylib"
                | "regia_dylib_platform"
                | "regia_xr"
                | "regia_media"
        )
}

/// Refuse Apple commands on other hosts before invoking Cargo or modifying artifacts.
pub fn require_macos() -> Result<()> {
    if !cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        bail!("ios_needs_macos: run on an Apple Silicon Mac with Xcode and both iOS targets");
    }
    Ok(())
}

/// Run both target checks and the warnings-denied lint rung, retaining every outcome.
pub fn run(args: &Args, root: &Path) -> Result<()> {
    if !args.dry_run {
        require_macos()?;
    }
    let metadata = Command::new("cargo")
        .current_dir(root)
        .args(["metadata", "--no-deps", "--format-version", "1"])
        .output()?;
    if !metadata.status.success() {
        bail!("ios_metadata_failed");
    }
    let metadata: Value = serde_json::from_slice(&metadata.stdout)?;
    let mut packages: Vec<&str> = metadata["packages"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|p| p["name"].as_str())
        .filter(|name| supported_package(name))
        .collect();
    packages.sort_unstable();
    if packages.is_empty() {
        bail!("ios_no_packages");
    }
    let out = root.join(&args.out);
    std::fs::create_dir_all(&out)?;
    let mut rows = Vec::new();
    super::ios_test_runner::write_json(
        &out.join("summary.json"),
        &json!({"row":"IOS-01","dry_run":args.dry_run,"results":rows,"complete":false}),
    )?;
    for target in TARGETS {
        for (verb, selected) in [
            ("check", packages.as_slice()),
            ("clippy", LINT_PACKAGES.as_slice()),
        ] {
            let mut command = Command::new("cargo");
            command
                .current_dir(root)
                .env("IPHONEOS_DEPLOYMENT_TARGET", "16.0")
                .args([verb, "--target", target]);
            for package in selected {
                command.args(["-p", package]);
            }
            if verb == "clippy" {
                command.args(["--", "-D", "warnings"]);
            }
            println!("{command:?}");
            let passed = if args.dry_run {
                None
            } else {
                let log = out.join(format!("{target}-{verb}.log"));
                Some(super::ios_test_runner::execute(&mut command, &log, 7200)?.success)
            };
            rows.push(json!({"target":target,"command":verb,"passed":passed,"packages":selected}));
            super::ios_test_runner::write_json(
                &out.join("summary.json"),
                &json!({"row":"IOS-01","dry_run":args.dry_run,"results":rows,"complete":false}),
            )?;
        }
    }
    super::ios_test_runner::write_json(
        &out.join("summary.json"),
        &json!({"row":"IOS-01","dry_run":args.dry_run,"results":rows,"complete":true}),
    )?;
    if rows.iter().any(|r| r["passed"] == false) {
        bail!("ios_check_failed: see summary.json");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn ios_selection_follows_layers_and_explicit_sdk_exclusions() {
        for name in super::LINT_PACKAGES {
            assert!(super::supported_package(name), "{name}");
        }
        for name in [
            "xtask",
            "regia_editor",
            "regia_asset_pipeline",
            "regia_steam",
            "regia_xr",
            "regia_media",
            "regia_dylib",
            "regia_dylib_platform",
            "hello_window",
            "unknown",
        ] {
            assert!(!super::supported_package(name), "{name}");
        }
        assert!(super::supported_package("regia_rules"));
    }
}
