// SPDX-License-Identifier: MPL-2.0
//! Every sample that declares `[platforms.android]` names an Android crate that `regia package --platform
//! android` can package: the crate exists in the sample, its `[lib] name` is `main` (GameActivity loads
//! `libmain.so`, `NATIVE_LIB_NAME` in `src/android/mod.rs`) and it builds a `cdylib`. v0.7.2's vfx_lab missed
//! the name, so its APK step failed with "libmain.so was not produced" (ADR-10823).

use std::path::{Path, PathBuf};

/// The native library name the generated activity loads (`NATIVE_LIB_NAME`; the binary's `android`
/// module is private to the `regia` binary, so the test repeats it).
const NATIVE_LIB_NAME: &str = "main";

/// The `cargo_package` default of `[platforms.android]` (`AndroidPlatform::default` in `src/manifest.rs`).
const DEFAULT_CARGO_PACKAGE: &str = "android";

/// Root of this repo (the test lives in `crates/regia_cli/tests`).
fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("repo root")
}

fn read_toml(path: &Path) -> toml::Table {
    let text = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    text.parse::<toml::Table>()
        .unwrap_or_else(|e| panic!("parse {}: {e}", path.display()))
}

/// `Cargo.toml` paths under `dir` (the sample's own and its subcrates'), skipping build output.
fn cargo_manifests(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        if path.is_dir() {
            if name != "build" && name != "target" && name != ".regia" {
                cargo_manifests(&path, out);
            }
        } else if name == "Cargo.toml" {
            out.push(path);
        }
    }
}

/// The Android crate's problem, if any, as one line naming the sample.
fn check_sample(sample: &Path) -> Option<Result<String, String>> {
    let manifest = read_toml(&sample.join("Regia.toml"));
    let android = manifest.get("platforms")?.get("android")?;
    let package = android
        .get("cargo_package")
        .and_then(|v| v.as_str())
        .unwrap_or(DEFAULT_CARGO_PACKAGE);
    let label = sample
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut manifests = Vec::new();
    cargo_manifests(sample, &mut manifests);
    let Some(cargo) = manifests.iter().map(|p| (p, read_toml(p))).find(|(_, t)| {
        t.get("package")
            .and_then(|p| p.get("name"))
            .and_then(|n| n.as_str())
            == Some(package)
    }) else {
        return Some(Err(format!(
            "{label}: no crate named `{package}` (its [platforms.android] cargo_package)"
        )));
    };
    let (path, table) = cargo;
    let lib = table.get("lib");
    let name = lib.and_then(|l| l.get("name")).and_then(|n| n.as_str());
    let cdylib = lib
        .and_then(|l| l.get("crate-type"))
        .and_then(|c| c.as_array())
        .is_some_and(|types| types.iter().any(|t| t.as_str() == Some("cdylib")));
    if name != Some(NATIVE_LIB_NAME) {
        return Some(Err(format!(
            "{label}: {} has [lib] name {name:?}, `regia package` needs \"{NATIVE_LIB_NAME}\"",
            path.display()
        )));
    }
    if !cdylib {
        return Some(Err(format!(
            "{label}: {} has no cdylib crate-type",
            path.display()
        )));
    }
    Some(Ok(label))
}

#[test]
fn every_android_sample_crate_builds_libmain_as_a_cdylib() {
    let samples = repo_root().join("samples");
    let mut dirs: Vec<PathBuf> = std::fs::read_dir(&samples)
        .expect("samples dir")
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.join("Regia.toml").is_file())
        .collect();
    dirs.sort();
    let results: Vec<Result<String, String>> = dirs.iter().filter_map(|d| check_sample(d)).collect();
    let bad: Vec<&String> = results.iter().filter_map(|r| r.as_ref().err()).collect();
    assert!(
        bad.is_empty(),
        "Android sample crates `regia package` cannot package:\n{bad:#?}"
    );
    let ok: Vec<&String> = results.iter().filter_map(|r| r.as_ref().ok()).collect();
    // The arena is the Android pass's sample; finding it proves the walk reads the manifests at all.
    assert!(
        ok.iter().any(|s| s.as_str() == "arena"),
        "the walk found no arena Android crate: {ok:?}"
    );
    assert!(
        ok.iter().any(|s| s.as_str() == "vfx_lab"),
        "vfx_lab declares Android: {ok:?}"
    );
}

#[test]
fn a_crate_without_the_main_lib_name_is_reported() {
    let dir = regia_test_utils::TempDir::new("android_sample_libs");
    let sample = dir.path().join("probe");
    std::fs::create_dir_all(sample.join("android")).expect("mkdir");
    std::fs::write(
        sample.join("Regia.toml"),
        "[project]\nname = \"Probe\"\n\n[platforms.android]\ncargo_package = \"probe_android\"\n",
    )
    .expect("write Regia.toml");
    std::fs::write(
        sample.join("android/Cargo.toml"),
        "[package]\nname = \"probe_android\"\n\n[lib]\ncrate-type = [\"cdylib\"]\n",
    )
    .expect("write Cargo.toml");
    let missing_name = check_sample(&sample);
    std::fs::write(
        sample.join("android/Cargo.toml"),
        "[package]\nname = \"probe_android\"\n\n[lib]\nname = \"main\"\ncrate-type = [\"cdylib\"]\n",
    )
    .expect("rewrite Cargo.toml");
    let fixed = check_sample(&sample);
    assert!(
        matches!(&missing_name, Some(Err(e)) if e.contains("[lib] name None")),
        "{missing_name:?}"
    );
    assert_eq!(fixed, Some(Ok("probe".to_owned())));
}
