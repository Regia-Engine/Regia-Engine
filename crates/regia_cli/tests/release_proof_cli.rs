// SPDX-License-Identifier: MPL-2.0
//! Rust operational-tool acceptance tests (ADR-11298). Synthetic inputs, no goldens or GPU.
use serde_json::{Value, json};
use std::{
    fs,
    path::Path,
    process::{Command, Output},
};

fn run(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_regia"))
        .args(args)
        .output()
        .expect("run regia")
}
fn value(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|e| panic!("JSON: {e}; stderr {}", String::from_utf8_lossy(&output.stderr)))
}
fn path(path: &Path) -> &str {
    path.to_str().expect("UTF-8 temp path")
}

#[test]
fn crash_cli_groups_two_json_bundles_and_keeps_versions_separate() {
    let root = regia_test_utils::unique_temp_dir("crash-proof-cli");
    for (name, frame) in [
        ("a.json", "1: 0x123 regia_game::tick::h12345678 at src/a.rs:1"),
        ("b.json", "9: 0x999 regia_game::tick::habcdef01 at src/b.rs:9"),
    ] {
        fs::write(
            root.join(name),
            json!({"panic":"stack overflow","backtrace":[frame],"build":{"version":"1"}}).to_string(),
        )
        .expect("write");
    }
    let output = run(&["logs", "crash-triage", path(&root), "--json"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report = value(&output);
    assert_eq!(report["groups"][0]["count"], 2);
    assert_eq!(report["reports"][0]["panic_kind"], "stack-overflow");
    fs::write(
        root.join("b.json"),
        json!({"panic":"stack overflow","backtrace":["regia_game::tick"],"build":{"version":"2"}})
            .to_string(),
    )
    .expect("new version");
    let output = run(&["logs", "crash-triage", path(&root), "--json"]);
    assert_eq!(value(&output)["groups"].as_array().expect("groups").len(), 2);
    fs::remove_dir_all(root).expect("cleanup");
}

/// `--json` prints one object on stdout for a failure too, as `logs triage` does; the exit code of
/// bad input stays 2.
#[test]
fn a_failed_crash_triage_prints_one_json_object() {
    let root = regia_test_utils::unique_temp_dir("crash-proof-cli-error");
    let missing = root.join("missing.json");
    let output = run(&["logs", "crash-triage", path(&missing), "--json"]);
    assert_eq!(output.status.code(), Some(2));
    let body = value(&output);
    assert_eq!(body["ok"], false, "{body}");
    assert!(
        body["error"]["code"]
            .as_str()
            .is_some_and(|c| c.starts_with("logs_triage")),
        "{body}"
    );
    let output = run(&["logs", "crash-triage", path(&missing)]);
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty(), "text mode reports on stderr");
    fs::remove_dir_all(root).expect("cleanup");
}

#[test]
fn player_cli_distinguishes_clean_live_rules_dead_rules_and_forbidden_hits() {
    let root = regia_test_utils::unique_temp_dir("player-proof-cli");
    let player = root.join("player");
    let dev = root.join("dev");
    let rules = root.join("rules.txt");
    fs::write(&player, b"clean player").expect("player");
    fs::write(&dev, b"--dev-console\0regia-cheat-hook").expect("dev");
    fs::write(&rules, "# literals\n--dev-console\nregia-cheat-hook\n").expect("rules");
    let args = [
        "package",
        "parity",
        "--player-bin",
        path(&player),
        "--dev-bin",
        path(&dev),
        "--forbidden",
        path(&rules),
        "--json",
    ];
    assert!(run(&args).status.success());
    fs::write(&dev, b"--dev-console").expect("dev changed");
    let output = run(&args);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(value(&output)["dead_rules"], json!([1]));
    fs::write(&player, b"merged--dev-consolemore").expect("player changed");
    let output = run(&args);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(value(&output)["forbidden_hits"], json!([0]));
    fs::write(&rules, "duplicate\nduplicate\n").expect("invalid rules");
    let output = run(&args);
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("player_rules_invalid"));
    fs::remove_dir_all(root).expect("cleanup");
}

fn stills(dir: &Path, pixel: u8) {
    fs::create_dir_all(dir).expect("dir");
    for view in regia_agent::release_tools::VIEWS {
        image::RgbImage::from_pixel(2, 2, image::Rgb([pixel; 3]))
            .save(dir.join(format!("{view}.png")))
            .expect("PNG");
    }
}

#[test]
fn pixel_cli_covers_all_seven_pairs_and_fails_over_three_percent() {
    let root = regia_test_utils::unique_temp_dir("pixel-proof-cli");
    let dev = root.join("dev");
    let pkg = root.join("pkg");
    stills(&dev, 100);
    stills(&pkg, 107);
    let args = [
        "package",
        "parity",
        "--pixels",
        "--dev-stills",
        path(&dev),
        "--package-stills",
        path(&pkg),
        "--json",
    ];
    let output = run(&args);
    assert!(output.status.success());
    assert_eq!(value(&output)["views"].as_array().expect("views").len(), 7);
    stills(&pkg, 108);
    assert_eq!(run(&args).status.code(), Some(1));
    fs::remove_file(pkg.join("chase.png")).expect("remove");
    assert_eq!(run(&args).status.code(), Some(2));
    fs::remove_dir_all(root).expect("cleanup");
}
