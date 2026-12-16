// SPDX-License-Identifier: MPL-2.0
//! `regia package --steam` through the real binary on a game whose build lacks the Steamworks
//! client (`tests/fixtures/partner-game`, depending on `regia` with only `steam`): refused with
//! `steam_without_steamworks` and the `features = ["steamworks"]` fix, passed with
//! `--allow-steam-stub`, and with `steamworks` on refused while `STEAM_SDK_LOCATION` is unset.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// A fresh copy of the fixture game, so cargo's lockfile and target never land in the source tree.
fn partner_game(name: &str) -> PathBuf {
    let dir = regia_test_utils::unique_temp_dir(name);
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/partner-game");
    copy_dir(&fixture, &dir);
    dir
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).expect("mkdir");
    for entry in std::fs::read_dir(from).expect("read fixture dir") {
        let entry = entry.expect("fixture entry");
        let target = to.join(entry.file_name());
        if entry.file_type().expect("file type").is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), &target).expect("copy fixture file");
        }
    }
}

/// `regia package --platform linux --steam --dry-run --json` on `dir` plus `extra`, with
/// `STEAM_SDK_LOCATION` set to `sdk` (unset for `None`).
fn package_steam(dir: &Path, extra: &[&str], sdk: Option<&Path>) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_regia"));
    cmd.args([
        "package",
        "--platform",
        "linux",
        "--steam",
        "--dry-run",
        "--json",
        "--project",
    ])
    .arg(dir)
    .args(extra)
    .env("REGIA_LOG", "warn")
    .env("CARGO_TARGET_DIR", dir.join("target"))
    .env_remove("STEAM_SDK_LOCATION");
    if let Some(sdk) = sdk {
        cmd.env("STEAM_SDK_LOCATION", sdk);
    }
    cmd.output().expect("run regia")
}

/// The `error.code` of the one JSON object on stdout, if any.
fn error_code(out: &Output) -> Option<String> {
    let stdout = String::from_utf8_lossy(&out.stdout);
    let line = stdout.lines().rfind(|l| !l.trim().is_empty())?;
    let value: serde_json::Value = serde_json::from_str(line).ok()?;
    value["error"]["code"].as_str().map(str::to_owned)
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[test]
fn steam_package_without_steamworks_is_refused_with_the_fix() {
    let dir = partner_game("steam-pkg-stub-refused");
    let out = package_steam(&dir, &[], None);
    assert!(
        !out.status.success(),
        "stub Steam package must be refused:\n{}",
        stderr(&out)
    );
    assert_eq!(
        error_code(&out).as_deref(),
        Some("steam_without_steamworks"),
        "{}",
        stderr(&out)
    );
    let err = stderr(&out);
    assert!(err.contains(r#"features = ["steamworks"]"#), "{err}");
    assert!(err.contains("--allow-steam-stub"), "{err}");
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn allow_steam_stub_passes_the_steamworks_check() {
    let dir = partner_game("steam-pkg-stub-allowed");
    let out = package_steam(&dir, &["--allow-steam-stub"], None);
    let err = stderr(&out);
    assert_ne!(
        error_code(&out).as_deref(),
        Some("steam_without_steamworks"),
        "{err}"
    );
    assert!(!err.contains("steam_without_steamworks"), "{err}");
    assert!(
        out.status.success(),
        "dry run with --allow-steam-stub failed:\n{err}"
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn steamworks_without_the_sdk_location_is_refused() {
    let dir = partner_game("steam-pkg-sdk-unset");
    let manifest = dir.join("Cargo.toml");
    let text = std::fs::read_to_string(&manifest).expect("read fixture Cargo.toml");
    let text = text.replace(r#"features = ["steam"]"#, r#"features = ["steamworks"]"#);
    std::fs::write(&manifest, text).expect("write fixture Cargo.toml");

    let unset = package_steam(&dir, &[], None);
    assert!(!unset.status.success(), "{}", stderr(&unset));
    assert_eq!(
        error_code(&unset).as_deref(),
        Some("steam_sdk_location_unset"),
        "{}",
        stderr(&unset)
    );

    let set = package_steam(&dir, &[], Some(&dir));
    let err = stderr(&set);
    assert!(
        !err.contains("steam_sdk_location_unset") && !err.contains("steam_without_steamworks"),
        "{err}"
    );
    assert!(
        set.status.success(),
        "dry run with steamworks and the SDK set failed:\n{err}"
    );
    let _ = std::fs::remove_dir_all(dir);
}
