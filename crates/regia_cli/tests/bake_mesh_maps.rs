// SPDX-License-Identifier: MPL-2.0
//! Runs `regia bake-mesh-maps` on a small manifest: files, report, failed items and refusals.

use std::path::Path;
use std::process::{Command, Output};

use regia_test_utils::unique_temp_dir;
use serde_json::Value;

/// A unit quad in the XY plane at height `z`.
fn quad(z: f32) -> String {
    format!(
        "v 0 0 {z}\nv 1 0 {z}\nv 1 1 {z}\nv 0 1 {z}\nvt 0 0\nvt 1 0\nvt 1 1\nvt 0 1\n\
         f 1/1 2/2 3/3\nf 1/1 3/3 4/4\n"
    )
}

fn regia(manifest: &Path, report: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_regia"))
        .arg("bake-mesh-maps")
        .arg(manifest)
        .arg("--report")
        .arg(report)
        .arg("--json")
        .output()
        .expect("run regia")
}

fn text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

#[test]
fn a_manifest_bakes_and_two_runs_write_the_same_report() {
    let dir = unique_temp_dir("bake-mesh-maps-cli");
    std::fs::write(dir.join("low.obj"), quad(0.0)).expect("low");
    std::fs::write(dir.join("high.obj"), quad(0.02)).expect("high");
    let manifest = dir.join("bake.json");
    std::fs::write(
        &manifest,
        r#"{"format":"meshbakebatch","version":1,"out_dir":"out",
            "defaults":{"maps":["normal","height"],"resolution":16,"format":"unorm16"},
            "items":[{"name":"panel","low_path":"low.obj","high_path":"high.obj"}]}"#,
    )
    .expect("manifest");

    let first = regia(&manifest, &dir.join("first.json"));
    assert!(first.status.success(), "{}", text(&first));
    let report: Value = serde_json::from_slice(&first.stdout).expect("JSON report");
    assert_eq!(report["baked"], 1);
    assert_eq!(report["failed"], 0);
    let item = &report["items"][0];
    assert_eq!(item["status"], "baked");
    assert_eq!(item["missed_texels"], 0);
    let outputs = item["outputs"].as_array().expect("outputs");
    assert_eq!(outputs.len(), 2);
    for output in outputs {
        let path = output["path"].as_str().expect("path");
        assert!(dir.join("out").join(path).is_file(), "{path}");
    }

    let second = regia(&manifest, &dir.join("second.json"));
    assert!(second.status.success(), "{}", text(&second));
    assert_eq!(
        std::fs::read(dir.join("first.json")).expect("first report"),
        std::fs::read(dir.join("second.json")).expect("second report")
    );
}

#[test]
fn a_failed_item_is_reported_and_ends_the_command_with_an_error() {
    let dir = unique_temp_dir("bake-mesh-maps-cli-failed");
    std::fs::write(dir.join("low.obj"), quad(0.0)).expect("low");
    std::fs::write(dir.join("high.obj"), quad(0.02)).expect("high");
    let manifest = dir.join("bake.json");
    std::fs::write(
        &manifest,
        r#"{"format":"meshbakebatch","version":1,"out_dir":"out",
            "defaults":{"maps":["normal"],"resolution":8},
            "items":[{"name":"absent","low_path":"no_such.obj","high_path":"high.obj"},
                     {"name":"panel","low_path":"low.obj","high_path":"high.obj"}]}"#,
    )
    .expect("manifest");
    let output = regia(&manifest, &dir.join("report.json"));
    assert!(!output.status.success(), "{}", text(&output));
    let report: Value = serde_json::from_slice(&output.stdout).expect("JSON report");
    assert_eq!(report["failed"], 1);
    assert_eq!(report["baked"], 1);
    assert_eq!(report["items"][0]["code"], "mesh_bake_io");
    assert_eq!(report["items"][1]["status"], "baked");
    assert!(dir.join("report.json").is_file());
}

#[test]
fn a_manifest_of_a_later_version_is_refused() {
    let dir = unique_temp_dir("bake-mesh-maps-cli-version");
    let manifest = dir.join("bake.json");
    std::fs::write(
        &manifest,
        r#"{"format":"meshbakebatch","version":2,"out_dir":"out","items":[]}"#,
    )
    .expect("manifest");
    let output = regia(&manifest, &dir.join("report.json"));
    assert!(!output.status.success(), "{}", text(&output));
    assert!(
        text(&output).contains("mesh_bake_bad_params"),
        "{}",
        text(&output)
    );
    assert!(!dir.join("report.json").exists());
}
