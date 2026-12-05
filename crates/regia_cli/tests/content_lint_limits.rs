// SPDX-License-Identifier: MPL-2.0
//! Linter limits at the cook and package gate (ADR-13212): `cook: Warn` records a limit refusal as
//! an incomplete row and a `source_lint_incomplete` warning and continues; `cook: Fail` stops with
//! an error naming the policy file and the field that raises the limit; `input_limits` set in
//! `config/source_lint.ron` raise a content limit for the matching assets.
use std::path::{Path, PathBuf};

use regia_asset_pipeline::source_lint_cache::{PublishRequest, run_publish_gate};
use regia_test_utils::unique_temp_dir;
use serde_json::{Value, json};

fn write_bytes(path: &Path, bytes: &[u8]) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("parent");
    }
    std::fs::write(path, bytes).expect("write");
}

/// One triangle (three vertices, 36 buffer bytes) in `assets/props/tri.gltf`, no material.
fn triangle_gltf(project: &Path) -> PathBuf {
    let props = project.join("assets/props");
    let mut bin = Vec::new();
    for value in [0.0_f32, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0] {
        bin.extend(value.to_le_bytes());
    }
    write_bytes(&props.join("tri.bin"), &bin);
    let doc = json!({
        "asset": {"version": "2.0"},
        "scene": 0,
        "scenes": [{"nodes": [0]}],
        "nodes": [{"mesh": 0}],
        "buffers": [{"uri": "tri.bin", "byteLength": bin.len()}],
        "bufferViews": [{"buffer": 0, "byteOffset": 0, "byteLength": bin.len()}],
        "accessors": [{
            "bufferView": 0, "componentType": 5126, "count": 3, "type": "VEC3",
            "min": [0.0, 0.0, 0.0], "max": [1.0, 1.0, 0.0]
        }],
        "meshes": [{"primitives": [{"attributes": {"POSITION": 0}, "mode": 4}]}]
    });
    let path = props.join("tri.gltf");
    write_bytes(&path, &serde_json::to_vec(&doc).expect("json"));
    path
}

fn project(name: &str, policy: &str, validation: Option<&str>) -> PathBuf {
    let root = unique_temp_dir(name);
    triangle_gltf(&root);
    write_bytes(&root.join("config/source_lint.ron"), policy.as_bytes());
    if let Some(validation) = validation {
        write_bytes(&root.join("config/validation.ron"), validation.as_bytes());
    }
    root
}

/// Runs the cook gate (`package: false`); returns the gate result and whether publish ran.
fn cook(root: &Path, package: bool) -> (Result<String, String>, bool) {
    let mut published = false;
    let result = run_publish_gate(
        &PublishRequest {
            project: root.to_path_buf(),
            target: "default".to_owned(),
            package,
        },
        || {
            published = true;
            Ok::<(), String>(())
        },
    )
    .map(|(status, ())| status.status);
    (result, published)
}

fn report(root: &Path) -> Value {
    let bytes = std::fs::read(root.join("build/source-lint/report.json")).expect("report.json");
    serde_json::from_slice(&bytes).expect("report json")
}

fn incomplete_findings(report: &Value) -> Vec<Value> {
    report["findings"]
        .as_array()
        .expect("findings")
        .iter()
        .filter(|finding| finding["rule_id"] == "source_lint_incomplete")
        .cloned()
        .collect()
}

const VERTEX_BUDGET_ONE: &str = "(format_version: 1, defaults: (geometry: Some((max_vertices: Some(1)))))";

#[test]
fn warn_gate_records_a_budget_refusal_and_continues() {
    // No `config/validation.ron`: cook runs at Warn.
    let root = project("lint-limits-warn", VERTEX_BUDGET_ONE, None);
    let (result, published) = cook(&root, false);
    assert_eq!(result.as_deref(), Ok("warnings"), "{result:?}");
    assert!(published, "a Warn cook continues past the refusal");

    let report = report(&root);
    assert_eq!(
        report["complete"], false,
        "the refusal marks the report incomplete"
    );
    let row = report["sources"]
        .as_array()
        .expect("sources")
        .iter()
        .find(|row| row["path"] == "assets/props/tri.gltf")
        .cloned()
        .expect("source row");
    assert_eq!(row["support"], "incomplete");
    assert_eq!(row["reason"], "gltf_lint_limit");
    assert_eq!(
        row["metrics"]["triangles"]["known"], false,
        "a refused metric is unknown, not 0"
    );
    let findings = incomplete_findings(&report);
    assert_eq!(findings.len(), 1, "{findings:#?}");
    let finding = &findings[0];
    assert_eq!(finding["path"], "assets/props/tri.gltf");
    assert_eq!(finding["severity"], "warning");
    assert_eq!(finding["location"], "/geometry/max_vertices");
    let message = finding["message"].as_str().expect("message");
    assert!(message.contains("max_vertices"), "{message}");
    assert!(message.contains("geometry.max_vertices"), "{message}");
    assert!(message.contains("config/source_lint.ron"), "{message}");
}

#[test]
fn fail_gate_names_the_policy_file_and_field() {
    let root = project("lint-limits-fail", VERTEX_BUDGET_ONE, Some("(cook: Fail)\n"));
    let (result, published) = cook(&root, false);
    let message = result.expect_err("a Fail cook stops at the refusal");
    assert!(!published, "publish ran after a refusal");
    assert!(message.contains("assets/props/tri.gltf"), "{message}");
    assert!(message.contains("max_vertices"), "{message}");
    assert!(message.contains("config/source_lint.ron"), "{message}");
    assert!(message.contains("geometry.max_vertices"), "{message}");

    // A package step with no `cook` in config/validation.ron is Fail too.
    let package = project("lint-limits-package", VERTEX_BUDGET_ONE, None);
    let (result, published) = cook(&package, true);
    let message = result.expect_err("package stops at the refusal");
    assert!(!published);
    assert!(message.contains("geometry.max_vertices"), "{message}");
}

#[test]
fn input_limit_refusal_names_input_limits_and_a_glob_raises_it() {
    let tight = "(format_version: 2, defaults: (input_limits: Some((max_external_bytes: Some(8)))))";
    let root = project("lint-limits-input-fail", tight, Some("(cook: Fail)\n"));
    let (result, published) = cook(&root, false);
    let message = result.expect_err("36 external bytes over an 8-byte limit");
    assert!(!published);
    assert!(message.contains("max_external_bytes"), "{message}");
    assert!(message.contains("config/source_lint.ron"), "{message}");
    assert!(message.contains("input_limits.max_external_bytes"), "{message}");

    let warn = project("lint-limits-input-warn", tight, Some("(cook: Warn)\n"));
    let (result, published) = cook(&warn, false);
    assert_eq!(result.as_deref(), Ok("warnings"), "{result:?}");
    assert!(published);
    let findings = incomplete_findings(&report(&warn));
    assert!(!findings.is_empty());
    assert!(
        findings
            .iter()
            .all(|finding| finding["location"] == "/input_limits/max_external_bytes"),
        "{findings:#?}"
    );

    let raised = "(
        format_version: 2,
        defaults: (input_limits: Some((max_external_bytes: Some(8)))),
        assets: [(glob: \"assets/props/**\", input_limits: Some((max_external_bytes: Some(4096))))],
    )";
    let root = project("lint-limits-input-raised", raised, Some("(cook: Fail)\n"));
    let (result, published) = cook(&root, false);
    assert!(
        result.is_ok(),
        "the glob raises the limit for its assets: {result:?}"
    );
    assert!(published);
    assert_eq!(report(&root)["complete"], true);
    assert!(incomplete_findings(&report(&root)).is_empty());
}
