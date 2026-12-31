// SPDX-License-Identifier: MPL-2.0
//! `regia doctor --platform project` and the cook canary gate (ADR-14773), driven through the real
//! binary on partner-game fixtures built in a temp directory. Every run points `CARGO_HOME` at an
//! empty directory so the user's own Cargo configuration never joins the checked chain.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::Value;

fn put(dir: &Path, rel: &str, text: &str) {
    let path = dir.join(rel);
    std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
    std::fs::write(path, text).expect("write fixture");
}

/// `<root>/engine` (a path engine with `vendor/` copies) and `<root>/partner-game-bare`, a game
/// depending on it with `extra` dependency lines and nothing at its root.
fn bare_game(tag: &str, extra: &str) -> (PathBuf, PathBuf) {
    let root = regia_test_utils::unique_temp_dir(tag);
    for krate in ["regia", "regia_steam"] {
        put(
            &root,
            &format!("engine/crates/{krate}/Cargo.toml"),
            &format!("[package]\nname = \"{krate}\"\n"),
        );
    }
    for krate in ["naga", "wgpu-hal"] {
        put(
            &root,
            &format!("engine/vendor/{krate}/Cargo.toml"),
            &format!("[package]\nname = \"{krate}\"\n"),
        );
    }
    let game = root.join("partner-game-bare");
    put(&game, "Regia.toml", "[project]\nname = \"partner-game\"\n");
    put(
        &game,
        "Cargo.toml",
        &format!(
            "[package]\nname = \"partner-game\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n\
             [dependencies]\nregia = {{ path = \"../engine/crates/regia\" }}\n{extra}"
        ),
    );
    put(&game, "src/main.rs", "fn main() {}\n");
    std::fs::create_dir_all(game.join("assets")).expect("assets");
    std::fs::create_dir_all(root.join("cargo-home")).expect("cargo home");
    (root, game)
}

fn regia(root: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_regia"));
    cmd.env("CARGO_HOME", root.join("cargo-home"))
        .env_remove("RUSTFLAGS")
        .env_remove("STEAM_SDK_LOCATION");
    cmd
}

/// The `project` rows of a `--json` report as `name → status`.
fn project_rows(out: &Output) -> Vec<(String, String, String)> {
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|err| {
        panic!(
            "doctor --json did not print JSON ({err}): {}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    });
    doc["checks"]
        .as_array()
        .expect("checks")
        .iter()
        .filter(|c| c["section"] == "project")
        .map(|c| {
            let s = |k: &str| c[k].as_str().unwrap_or_default().to_owned();
            (s("name"), s("status"), s("detail"))
        })
        .collect()
}

fn status_of<'a>(rows: &'a [(String, String, String)], name: &str) -> &'a str {
    rows.iter()
        .find(|(n, _, _)| n == name)
        .map_or("absent", |(_, status, _)| status.as_str())
}

#[test]
fn doctor_platform_project_reports_a_bare_partner_game() {
    let (root, game) = bare_game("doctor-project-cli-bare", "");
    let out = regia(&root)
        .args(["doctor", "--platform", "project", "--json", "--project"])
        .arg(&game)
        .output()
        .expect("run regia");
    let rows = project_rows(&out);
    assert_eq!(status_of(&rows, "patch_table"), "fail", "{rows:?}");
    assert_eq!(status_of(&rows, "cxxflags_env"), "warn", "{rows:?}");
    assert_eq!(status_of(&rows, "path_remap"), "warn", "{rows:?}");
    // A failing check makes the run fail, after the report.
    assert!(!out.status.success());
}

#[test]
fn doctor_platform_project_names_the_missing_steam_sdk_variable() {
    let (root, game) = bare_game(
        "doctor-project-cli-steam",
        "regia_steam = { path = \"../engine/crates/regia_steam\", features = [\"steamworks\"] }\n",
    );
    let out = regia(&root)
        .args(["doctor", "--platform", "project", "--json", "--project"])
        .arg(&game)
        .output()
        .expect("run regia");
    let rows = project_rows(&out);
    let row = rows
        .iter()
        .find(|(name, _, _)| name == "feature_sdks")
        .unwrap_or_else(|| panic!("no feature_sdks row: {rows:?}"));
    assert_eq!(row.1, "fail", "{row:?}");
    assert!(row.2.contains("STEAM_SDK_LOCATION"), "{row:?}");
}

#[test]
fn a_ship_cook_refuses_a_canary_mismatch() {
    let (root, game) = bare_game("doctor-project-cli-canary", "");
    // The hook stands in for the canary's answer; 1 is not the pinned value.
    let out = regia(&root)
        .args(["cook", "--ship", "--quality", "fast", "--project"])
        .arg(&game)
        .env("REGIA_TEST_CXX_CANARY", "0x1")
        .output()
        .expect("run regia");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{stderr}");
    assert!(stderr.contains("cxx_codegen_differs"), "{stderr}");
    assert!(stderr.contains("CXXFLAGS_aarch64_unknown_linux_gnu"), "{stderr}");
}

#[test]
fn a_ship_cook_refusal_is_the_json_error_code() {
    let (root, game) = bare_game("doctor-project-cli-canary-json", "");
    let out = regia(&root)
        .args(["cook", "--ship", "--quality", "fast", "--json", "--project"])
        .arg(&game)
        .env("REGIA_TEST_CXX_CANARY", "0x1")
        .output()
        .expect("run regia");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let last = stdout.lines().last().unwrap_or_default();
    let report: Value = serde_json::from_str(last).unwrap_or_else(|err| {
        panic!(
            "cook --json did not end with one JSON object ({err}): {stdout}\n{}",
            String::from_utf8_lossy(&out.stderr)
        )
    });
    assert_eq!(report["ok"], false, "{report}");
    assert_eq!(report["error"]["code"], "cxx_codegen_differs", "{report}");
}

#[test]
fn a_plain_cook_only_warns_on_a_canary_mismatch() {
    let (root, game) = bare_game("doctor-project-cli-canary-plain", "");
    let out = regia(&root)
        .args(["cook", "--quality", "fast", "--project"])
        .arg(&game)
        .env("REGIA_TEST_CXX_CANARY", "0x1")
        .output()
        .expect("run regia");
    // The refusing path bails without printing the warning line, so its presence shows the
    // plain cook went on past the gate (whatever the empty fixture's cook answers after it).
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("warning: cxx_codegen_differs"), "{stderr}");
}

/// `regia doctor --platform android --project <game>` on a partner-game set up for Android with
/// the signing lines still commented out: the `release signing` row warns
/// (`android_keystore_missing`) and its fix names the keys; once `keystore` names a set variable,
/// the row is ok.
#[test]
fn android_doctor_warns_about_missing_keystore_lines() {
    let (root, game) = bare_game("doctor-android-keystore", "");
    put(
        &game,
        "Regia.toml",
        "[project]\nname = \"partner-game\"\n\n[platforms.android]\nmin_sdk = 29\n\
         # keystore = \"env:REGIA_ANDROID_KEYSTORE\"\n",
    );
    let signing_row = |out: &Output| -> Option<(String, String, String)> {
        let doc: Value = serde_json::from_slice(&out.stdout).ok()?;
        doc["checks"].as_array()?.iter().find_map(|c| {
            (c["section"] == "android" && c["name"] == "release signing").then(|| {
                let s = |k: &str| c[k].as_str().unwrap_or_default().to_owned();
                (s("status"), s("code"), s("fix"))
            })
        })
    };
    let run = || {
        let mut cmd = regia(&root);
        cmd.args(["doctor", "--platform", "android", "--json", "--project"])
            .arg(&game);
        cmd.output().expect("run regia doctor")
    };
    let out = run();
    let row = signing_row(&out).unwrap_or_else(|| {
        panic!(
            "no android release signing row: {}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    });
    assert_eq!(row.0, "warn", "{row:?}");
    assert_eq!(row.1, "android_keystore_missing", "{row:?}");
    assert!(row.2.contains("REGIA_ANDROID_KEYSTORE"), "{row:?}");

    put(
        &game,
        "Regia.toml",
        "[project]\nname = \"partner-game\"\n\n[platforms.android]\nmin_sdk = 29\n\
         keystore = \"env:REGIA_TEST_DOCTOR_KEYSTORE\"\n",
    );
    let keystore = root.join("upload.jks");
    let with_env = |value: &Path| {
        let mut cmd = regia(&root);
        cmd.env("REGIA_TEST_DOCTOR_KEYSTORE", value)
            .args(["doctor", "--platform", "android", "--json", "--project"])
            .arg(&game);
        let out = cmd.output().expect("run regia doctor");
        signing_row(&out).unwrap_or_else(|| panic!("no row: {}", String::from_utf8_lossy(&out.stdout)))
    };
    let row = with_env(&keystore);
    assert_eq!(
        row.0, "warn",
        "the variable names a file that does not exist: {row:?}"
    );
    assert_eq!(row.1, "android_keystore_not_found", "{row:?}");
    std::fs::write(&keystore, b"keystore bytes").expect("write keystore");
    let row = with_env(&keystore);
    assert_eq!(row.0, "ok", "{row:?}");
    let _ = std::fs::remove_dir_all(&root);
}

/// A platform this host cannot check is `incomplete` through the real binary: exit code 3 with no
/// failed check, 1 with one, and never 0.
#[cfg(not(target_os = "macos"))]
#[test]
fn a_check_that_cannot_run_has_its_own_exit_code() {
    let root = regia_test_utils::unique_temp_dir("doctor_incomplete_exit");
    std::fs::create_dir_all(root.join("cargo-home")).expect("cargo home");
    let out = regia(&root)
        .args(["doctor", "--platform", "macos", "--json"])
        .output()
        .expect("run regia doctor");
    let report: Value = serde_json::from_slice(&out.stdout).expect("a JSON report");
    let row = report["checks"]
        .as_array()
        .expect("checks")
        .iter()
        .find(|c| c["code"] == "macos_needs_mac")
        .expect("the macOS row");
    assert_eq!(row["status"], "incomplete", "{report:#}");
    assert_eq!(report["ok"], false, "{report:#}");
    assert!(
        report["incomplete"]
            .as_array()
            .is_some_and(|codes| codes.iter().any(|c| c == "macos_needs_mac")),
        "{report:#}"
    );
    // The machine running the test may fail a host check (no GPU, little memory).
    let nothing_failed = report["failed"].as_array().is_some_and(Vec::is_empty);
    let expected = if nothing_failed { 3 } else { 1 };
    assert_eq!(out.status.code(), Some(expected), "{report:#}");
    if nothing_failed {
        let error = String::from_utf8_lossy(&out.stderr);
        assert!(error.contains("macos_needs_mac"), "{error}");
    }
}
