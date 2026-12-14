// SPDX-License-Identifier: MPL-2.0
//! `web_runtime_has_no_native_edges` (spec 141 §§ 2.1, 11, plan W01, ADR-11334).
//!
//! Audits the selected browser graph (`regia_web_game` resolved for `wasm32-unknown-unknown`, normal and
//! build edges) for editor/pipeline crates, dylib loading, blocking sockets and file watchers, the native
//! launcher and native C/assembly build chains, and proves the diagnostics name the reaching chain on a
//! real graph that has such edges (the all-features `regia` umbrella). The compile half of the row (a
//! `cargo check`/`build --target wasm32-unknown-unknown` of this graph) is a separate build
//! step; Cargo's build lock forbids running it from inside a test.

use std::path::{Path, PathBuf};
use std::process::Command;

use regia_web_game::edges::{EdgeKind, TreeRow, audit, parse_tree};

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// `cargo tree` of `package` for wasm32 (read-only; uses the checked-in lock file).
fn wasm_tree(package: &str, extra: &[&str]) -> Vec<TreeRow> {
    let output = Command::new(env!("CARGO"))
        .arg("tree")
        .args(extra)
        .args([
            "--locked",
            "-p",
            package,
            "--target",
            "wasm32-unknown-unknown",
            "-e",
            "normal,build",
            "--prefix",
            "depth",
            "--charset",
            "ascii",
            "--color",
            "never",
        ])
        .current_dir(root())
        .output();
    let output = match output {
        Ok(output) => output,
        Err(error) => panic!("run cargo tree: {error}"),
    };
    assert!(
        output.status.success(),
        "cargo tree -p {package}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = String::from_utf8_lossy(&output.stdout);
    match parse_tree(&text) {
        Ok(rows) => rows,
        Err(error) => panic!("{error}"),
    }
}

#[test]
fn web_runtime_has_no_native_edges() {
    let rows = wasm_tree("regia_web_game", &[]);
    let names: Vec<&str> = rows.iter().map(|row| row.name.as_str()).collect();
    // The real core graph, not a stand-in: the ECS/app/platform crates and Bevy's task pools.
    for required in [
        "regia_core",
        "regia_ecs",
        "regia_app",
        "regia_platform",
        "bevy_ecs",
        "bevy_tasks",
        "wasm-bindgen",
    ] {
        assert!(names.contains(&required), "the browser graph lost `{required}`");
    }
    // Nothing window- or desktop-specific in the P0 graph (the render work item adds the canvas surface).
    for absent in [
        "winit",
        "arboard",
        "regia_render",
        "regia_audio",
        "regia_asset",
        "regia_web",
    ] {
        assert!(
            !names.contains(&absent),
            "`{absent}` entered the core browser graph"
        );
    }
    let findings = audit(&rows);
    let report: Vec<String> = findings.iter().map(ToString::to_string).collect();
    assert!(
        findings.is_empty(),
        "native edges in the browser graph:\n{}",
        report.join("\n")
    );
}

#[test]
fn the_audit_names_the_chain_of_a_real_native_edge() {
    // The all-features umbrella resolved for wasm still reaches native-only crates (the OpenXR loader,
    // Steamworks, the Lua C runtime): the audit must find them and name a chain from the umbrella to each.
    let rows = wasm_tree("regia", &["--all-features"]);
    let findings = audit(&rows);
    assert!(
        findings
            .iter()
            .any(|finding| matches!(finding.kind, EdgeKind::DylibLoading | EdgeKind::NativeBuild)),
        "expected dylib-loading or native-build edges in the all-features umbrella: {findings:?}"
    );
    for finding in &findings {
        assert_eq!(finding.chain.first().map(String::as_str), Some("regia"));
        assert_eq!(finding.chain.last(), Some(&finding.krate));
        assert!(finding.to_string().contains(" -> "), "{finding}");
    }
}
