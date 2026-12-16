// SPDX-License-Identifier: MPL-2.0
//! Black-box tests of `regia feel` through the real binary (ADR-14792): `feel record` writes a
//! built-in scenario, `feel compare` exits 0 on the same run twice and 1 on a run with 10 % more
//! thrust, naming `time_to_cruise` first, and its `--json` report is byte-identical across runs.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use regia_physics::feel::{default_hover_params, run_scenario_with, write_recording};
use regia_physics::vehicle::VehicleConfig;
use regia_test_utils::unique_temp_dir;

fn regia(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_regia"))
        .args(args)
        .output()
        .expect("spawn the regia binary")
}

fn text(out: &Output) -> String {
    format!(
        "status {:?}\nstdout:\n{}\nstderr:\n{}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

/// The blessed hover-accel tolerance the parity test uses.
fn tolerance() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../regia_physics/tests/feel/hover-accel.feeltol.ron")
}

fn s(path: &Path) -> &str {
    path.to_str().expect("utf-8 temp path")
}

/// Records hover-accel with the CLI into `dir`, twice; returns the first file.
fn record_twice(dir: &Path) -> PathBuf {
    let a = dir.join("a.feelrec");
    let b = dir.join("b.feelrec");
    for out in [&a, &b] {
        let run = regia(&["feel", "record", "--scenario", "hover-accel", "--out", s(out)]);
        assert_eq!(run.status.code(), Some(0), "{}", text(&run));
    }
    assert_eq!(
        std::fs::read(&a).unwrap(),
        std::fs::read(&b).unwrap(),
        "the same scenario records the same bytes"
    );
    a
}

#[test]
fn compare_exits_zero_on_the_same_recording_and_one_on_more_thrust() {
    let dir = unique_temp_dir("feel-cli");
    let base = record_twice(&dir);
    let tol = tolerance();

    let same = regia(&[
        "feel",
        "compare",
        s(&base),
        s(&dir.join("b.feelrec")),
        "--tol",
        s(&tol),
    ]);
    assert_eq!(same.status.code(), Some(0), "{}", text(&same));
    assert!(
        String::from_utf8_lossy(&same.stdout).contains("PASS"),
        "{}",
        text(&same)
    );

    let mut hull = default_hover_params();
    hull.thrust_accel *= 1.1;
    let pushed = run_scenario_with("hover-accel", "local", &hull, &VehicleConfig::default()).unwrap();
    let after = dir.join("thrust.feelrec");
    write_recording(&pushed, &after).unwrap();

    let moved = regia(&["feel", "compare", s(&base), s(&after), "--tol", s(&tol)]);
    assert_eq!(moved.status.code(), Some(1), "{}", text(&moved));
    let stdout = String::from_utf8_lossy(&moved.stdout);
    // Failing metrics come first: time_to_cruise is among the FAIL lines before any PASS line.
    let metric_lines: Vec<&str> = stdout.lines().filter(|l| l.contains(" metric ")).collect();
    let failing_block: Vec<&str> = metric_lines
        .iter()
        .copied()
        .take_while(|l| l.starts_with("FAIL"))
        .collect();
    assert!(
        failing_block
            .iter()
            .any(|l| l.contains(" metric time_to_cruise (")),
        "time_to_cruise fails, listed before the passing metrics: {}",
        text(&moved)
    );
    assert!(
        metric_lines[failing_block.len()..]
            .iter()
            .all(|l| l.starts_with("PASS")),
        "{}",
        text(&moved)
    );
    assert!(
        String::from_utf8_lossy(&moved.stderr).contains("time_to_cruise"),
        "{}",
        text(&moved)
    );

    // The JSON report: one object, failing, and the same bytes on a second run.
    let json_a = regia(&["feel", "compare", s(&base), s(&after), "--tol", s(&tol), "--json"]);
    let json_b = regia(&["feel", "compare", s(&base), s(&after), "--tol", s(&tol), "--json"]);
    assert_eq!(json_a.status.code(), Some(1), "{}", text(&json_a));
    assert_eq!(
        json_a.stdout, json_b.stdout,
        "the JSON report is byte-identical across runs"
    );
    let report: serde_json::Value = serde_json::from_slice(&json_a.stdout).expect("one JSON object");
    assert_eq!(report["pass"], false);
    assert_eq!(report["format"], "feel-report");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn compare_reports_the_code_of_a_bad_file_and_record_refuses_an_unknown_scenario() {
    let dir = unique_temp_dir("feel-cli-errors");
    let base = record_twice(&dir);
    let missing = regia(&[
        "feel",
        "compare",
        s(&base),
        s(&dir.join("none.feelrec")),
        "--tol",
        s(&tolerance()),
    ]);
    assert_eq!(missing.status.code(), Some(1), "{}", text(&missing));
    assert!(
        String::from_utf8_lossy(&missing.stderr).contains("[feel_io]"),
        "{}",
        text(&missing)
    );

    let bad_tol = regia(&["feel", "compare", s(&base), s(&base), "--tol", s(&base)]);
    assert_eq!(bad_tol.status.code(), Some(1), "{}", text(&bad_tol));
    assert!(
        String::from_utf8_lossy(&bad_tol.stderr).contains("[feel_tolerance_invalid]"),
        "{}",
        text(&bad_tol)
    );

    let unknown = regia(&[
        "feel",
        "record",
        "--scenario",
        "nope",
        "--out",
        s(&dir.join("x.feelrec")),
    ]);
    assert_eq!(unknown.status.code(), Some(1), "{}", text(&unknown));
    assert!(
        String::from_utf8_lossy(&unknown.stderr).contains("hover-accel"),
        "{}",
        text(&unknown)
    );
    let _ = std::fs::remove_dir_all(&dir);
}
