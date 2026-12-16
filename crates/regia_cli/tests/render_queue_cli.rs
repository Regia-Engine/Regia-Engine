// SPDX-License-Identifier: MPL-2.0
//! SEQ-10 (Render queue): headless CLI command tests (`regia render --sequence` and
//! `regia render --queue`), verifying status lines, failure continuation, conflict refusal,
//! and bit-identical output without an editor or window.

use std::path::{Path, PathBuf};
use std::process::Command;

const SEQ_A: &str = "assets/cine/shot_a.seq.ron";
const SEQ_C: &str = "assets/cine/shot_c.seq.ron";
const SEQ_MISSING: &str = "assets/cine/missing.seq.ron";

const SEQUENCE_A: &str = r#"(version: 3, name: "shot_a", fps: 10.0, tracks: [
    (name: "camera", target: "CameraTrack", property: "transform.position",
     keys: Vec3([(time: 0.0, value: (0.0, 0.0, 2.6)), (time: 2.0, value: (1.0, 0.0, 2.6))])),
])"#;

const SEQUENCE_C: &str = r#"(version: 3, name: "shot_c", fps: 10.0, tracks: [
    (name: "camera", target: "CameraTrack", property: "transform.position",
     keys: Vec3([(time: 0.0, value: (0.3, 0.0, 2.6)), (time: 2.0, value: (-0.3, 0.0, 2.6))])),
])"#;

fn make_project(tag: &str) -> PathBuf {
    let root = regia_test_utils::unique_temp_dir(&format!("seq10-cli-{tag}"));
    let a = root.join(SEQ_A);
    let c = root.join(SEQ_C);
    std::fs::create_dir_all(a.parent().expect("parent")).expect("dir");
    regia_test_utils::write_atomic(&a, SEQUENCE_A.as_bytes()).expect("seq a");
    regia_test_utils::write_atomic(&c, SEQUENCE_C.as_bytes()).expect("seq c");
    root
}

fn count_pngs(dir: &Path) -> usize {
    let mut n = 0;
    if let Ok(entries) = std::fs::read_dir(dir) {
        for e in entries.flatten() {
            let p = e.path();
            if p.is_dir() {
                n += count_pngs(&p);
            } else if p.extension().is_some_and(|ext| ext == "png") {
                n += 1;
            }
        }
    }
    n
}

fn extract_first_hash(stdout: &str, job_prefix: &str) -> Option<String> {
    stdout.lines().find_map(|line| {
        if !line.starts_with(job_prefix) {
            return None;
        }
        line.split_whitespace()
            .find_map(|tok| tok.strip_prefix("first_hash=").map(str::to_string))
    })
}

#[test]
fn seq10_headless_cli_supports_sequence_and_queue_flags() {
    let output = Command::new(env!("CARGO_BIN_EXE_regia"))
        .args(["render", "--help"])
        .output()
        .expect("run regia render --help");
    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("--queue"),
        "expected --queue in `regia render --help`, got:\n{stdout}"
    );
    assert!(
        stdout.contains("--sequence"),
        "expected --sequence in `regia render --help`, got:\n{stdout}"
    );
}

/// Criterion 12 on CLI: two jobs writing to the same output path and pattern are refused before
/// any rendering (exit 2) and empty queues are refused (exit 2).
#[test]
fn seq10_headless_cli_refuses_conflicts_and_empty_queue_before_rendering() {
    let root = make_project("refuse");

    let empty_q = root.join("empty.render_queue.ron");
    std::fs::write(&empty_q, "(version: 1, name: \"empty\", entries: [])").expect("write empty");
    let out = Command::new(env!("CARGO_BIN_EXE_regia"))
        .args(["render", "--project"])
        .arg(&root)
        .arg("--queue")
        .arg(&empty_q)
        .output()
        .expect("run empty queue");
    assert_eq!(out.status.code(), Some(2), "{out:?}");

    let conflict_q = root.join("conflict.render_queue.ron");
    let conflict_ron = format!(
        r#"(
    version: 1,
    name: "conflict",
    entries: [
        (name: "a", enabled: true, source: Sequence("{SEQ_A}"), overrides: (out: Some("renders/same"), width: Some(48), height: Some(32), fps: Some(10), end: Some(2))),
        (name: "b", enabled: true, source: Sequence("{SEQ_C}"), overrides: (out: Some("renders/same"), width: Some(48), height: Some(32), fps: Some(10), end: Some(2))),
    ],
)"#
    );
    std::fs::write(&conflict_q, conflict_ron).expect("write conflict");
    let out = Command::new(env!("CARGO_BIN_EXE_regia"))
        .args(["render", "--project"])
        .arg(&root)
        .arg("--queue")
        .arg(&conflict_q)
        .output()
        .expect("run conflict queue");
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("render_queue_output_conflict"),
        "expected conflict error, got:\n{stderr}"
    );
    assert!(!root.join("renders").exists(), "no output created on conflict");

    let _ = std::fs::remove_dir_all(&root);
}

/// Criterion 10 + headless single-sequence render + deterministic hash check:
/// - `regia render --sequence` renders a single sequence headless with exit 0;
/// - `regia render --queue` runs 3 jobs where job 2 points at a missing sequence: job 1 done,
///   job 2 failed, job 3 done in order, exits non-zero (3), and job 1's hash matches the single
///   sequence headless run bit-for-bit.
#[test]
fn seq10_headless_cli_renders_single_sequence_and_three_job_queue_with_failure() {
    if regia_render::RenderDevice::headless().is_err() {
        eprintln!("SKIP: no headless GPU adapter");
        return;
    }
    let root = make_project("run");

    // 1. Single-sequence headless render.
    let single = Command::new(env!("CARGO_BIN_EXE_regia"))
        .args(["render", "--project"])
        .arg(&root)
        .args([
            "--sequence",
            SEQ_A,
            "--out-dir",
            "renders/single",
            "--format",
            "png",
            "--width",
            "48",
            "--height",
            "32",
            "--fps",
            "10",
            "--start",
            "0",
            "--end",
            "3",
        ])
        .output()
        .expect("run single sequence");
    let single_stdout = String::from_utf8_lossy(&single.stdout);
    let single_stderr = String::from_utf8_lossy(&single.stderr);
    assert_eq!(
        single.status.code(),
        Some(0),
        "single sequence failed:\nstdout:\n{single_stdout}\nstderr:\n{single_stderr}"
    );
    assert_eq!(count_pngs(&root.join("renders/single")), 3);
    let single_hash = extract_first_hash(&single_stdout, "job 1 (");
    assert!(
        single_hash.as_deref().is_some_and(|h| h != "-"),
        "missing hash in:\n{single_stdout}"
    );

    // 2. Three-job queue with missing second sequence.
    let queue_path = root.join("assets/cine/three.render_queue.ron");
    let queue_ron = format!(
        r#"(
    version: 1,
    name: "three",
    entries: [
        (name: "job1", enabled: true, source: Sequence("{SEQ_A}"), overrides: (out: Some("renders/q1"), format: Some("png"), start: Some(0), end: Some(3), width: Some(48), height: Some(32), fps: Some(10))),
        (name: "job2_missing", enabled: true, source: Sequence("{SEQ_MISSING}"), overrides: (out: Some("renders/q2"), format: Some("png"), start: Some(0), end: Some(3), width: Some(48), height: Some(32), fps: Some(10))),
        (name: "job3", enabled: true, source: Sequence("{SEQ_C}"), overrides: (out: Some("renders/q3"), format: Some("png"), start: Some(0), end: Some(3), width: Some(48), height: Some(32), fps: Some(10))),
    ],
)"#
    );
    std::fs::write(&queue_path, queue_ron).expect("write queue");

    let batch = Command::new(env!("CARGO_BIN_EXE_regia"))
        .args(["render", "--project"])
        .arg(&root)
        .arg("--queue")
        .arg(&queue_path)
        .output()
        .expect("run queue");
    let batch_stdout = String::from_utf8_lossy(&batch.stdout);
    let batch_stderr = String::from_utf8_lossy(&batch.stderr);
    assert_eq!(
        batch.status.code(),
        Some(3),
        "expected exit 3 (failed job in batch):\nstdout:\n{batch_stdout}\nstderr:\n{batch_stderr}"
    );
    assert!(
        batch_stdout.contains("job 1 (job1): done"),
        "job 1 done missing:\n{batch_stdout}"
    );
    assert!(
        batch_stdout.contains("job 2 (job2_missing): failed (render_queue_bad_sequence:"),
        "job 2 named failure missing:\n{batch_stdout}"
    );
    assert!(
        batch_stdout.contains("job 3 (job3): done"),
        "job 3 done missing:\n{batch_stdout}"
    );
    assert!(
        batch_stdout.contains("queue summary: done=2 failed=1 cancelled=0 disabled=0"),
        "summary missing:\n{batch_stdout}"
    );
    assert_eq!(count_pngs(&root.join("renders/q1")), 3);
    assert_eq!(count_pngs(&root.join("renders/q3")), 3);
    let q1_hash = extract_first_hash(&batch_stdout, "job 1 (job1): done");
    assert_eq!(
        q1_hash, single_hash,
        "headless queue job 1 and headless single sequence must render bit-identical frames"
    );

    let _ = std::fs::remove_dir_all(&root);
}
