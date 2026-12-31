// SPDX-License-Identifier: MPL-2.0
//! macOS packages and release builds carry no linker debug map (ADR-12065).
//!
//! Apple's linker writes `N_OSO` stabs into an unstripped Mach-O: the absolute path of every object
//! file and archive member (`<target>/release/deps/*.rcgu.o`, the toolchain's
//! `libcompiler_builtins-*.rlib(...)`), so the builder's home directory ships with the binary.
//! `--remap-path-prefix` does not reach them; only stripping the stabs does. This test, on a real
//! Mac, builds a game made from the `quick` template (steps 1 and 2) and one made from the `blank`
//! template (step 3: `regia package` needs the `Regia.toml` that `quick` does not write):
//!
//! 1. a `cargo build --release` with line-table debuginfo on (`CARGO_PROFILE_RELEASE_DEBUG`): the
//!    binary has a debug map, and the package hygiene gate (`check_executable_strings`) refuses it as
//!    rule `debug_map`. (With no debuginfo anywhere in the build, cargo already defaults the profile
//!    to `strip = "debuginfo"` and the linker writes no map: there would be nothing to catch.)
//! 2. the same build with `CARGO_PROFILE_RELEASE_STRIP=debuginfo` (the engine's macOS release
//!    recipe): no debug map, the gate passes, the global `_main` symbol stays;
//! 3. `regia package --platform macos --profile shipping --format app`, then `--format dmg`: the
//!    bundle's executable (and the one inside the mounted image) has no debug map, keeps `_main`,
//!    and the dSYM symbolication artifact is written beside the package.
//!
//! macOS only (the file is empty elsewhere) and ignored: it builds the engine twice in release and
//! once in the fat-LTO shipping profile. On the Mac:
//! `cargo test -p regia_cli --test macos_package_debug_map -- --ignored --nocapture`

#![cfg(target_os = "macos")]

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use regia_cli::new_project::{NewProjectRequest, create_with_engine};
use regia_cli::package_hygiene::check_executable_strings;

/// Root of this repo (the test lives in `crates/regia_cli/tests`).
fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("repo root")
}

/// The nested builds' target dir, beside this test's own target dir so reruns find them warm.
fn nested_target_dir() -> PathBuf {
    // <target>/debug/deps/macos_package_debug_map-<hash> -> <target>/macos-debug-map
    std::env::current_exe()
        .and_then(|exe| exe.canonicalize())
        .expect("test binary path")
        .ancestors()
        .nth(3)
        .expect("the test binary is under a target dir")
        .join("macos-debug-map")
}

/// The `N_OSO` lines `nm -a` prints for `binary` (the debug map's object paths).
fn debug_map_lines(binary: &Path) -> Vec<String> {
    let out = Command::new("nm")
        .arg("-a")
        .arg(binary)
        .output()
        .expect("run nm -a");
    assert!(out.status.success(), "nm -a {}: {out:?}", binary.display());
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|line| line.split_whitespace().any(|field| field == "OSO"))
        .map(str::to_owned)
        .collect()
}

/// Whether `nm -g` (global symbols only) lists `_main`: stripping the debug map keeps them.
fn has_global_main(binary: &Path) -> bool {
    let out = Command::new("nm")
        .arg("-g")
        .arg(binary)
        .output()
        .expect("run nm -g");
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .any(|line| line.split_whitespace().last() == Some("_main"))
}

/// Asserts a packaged or stripped binary has no debug map and passes the gate.
fn assert_clean(binary: &Path, what: &str) {
    let lines = debug_map_lines(binary);
    assert!(
        lines.is_empty(),
        "{what}: {} N_OSO stabs, e.g. {:?}",
        lines.len(),
        lines.first()
    );
    check_executable_strings(binary, None).unwrap_or_else(|e| panic!("{what}: the gate refused it: {e}"));
    assert!(has_global_main(binary), "{what}: the global _main symbol is gone");
}

/// A `cargo build --release` of the project with line-table debuginfo on, with or without the
/// release strip. The debuginfo matters: with none anywhere in the build, cargo resolves the
/// profile's unset `strip` to `"debuginfo"` and the linker writes no debug map at all.
fn release_build(project: &Path, target: &Path, strip: bool) {
    let mut cargo = Command::new("cargo");
    cargo
        .current_dir(project)
        .env("CARGO_TARGET_DIR", target)
        .env("CARGO_INCREMENTAL", "0")
        .env("CARGO_PROFILE_RELEASE_DEBUG", "line-tables-only")
        .env_remove("RUSTFLAGS")
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        .args(["build", "--offline", "--release"]);
    if strip {
        cargo.env("CARGO_PROFILE_RELEASE_STRIP", "debuginfo");
    } else {
        cargo.env_remove("CARGO_PROFILE_RELEASE_STRIP");
    }
    let status = cargo.status().expect("spawn cargo");
    assert!(status.success(), "cargo build --release (strip {strip})");
}

/// `regia package --platform macos --profile shipping --format <format>`: the last path it printed
/// that ends in `.<format>` (the `.app`, or the `.dmg`).
fn package(project: &Path, out: &Path, format: &str) -> PathBuf {
    let output = Command::new(env!("CARGO_BIN_EXE_regia"))
        .args([
            "package",
            "--platform",
            "macos",
            "--profile",
            "shipping",
            "--format",
            format,
        ])
        .arg("--project")
        .arg(project)
        .arg("--out")
        .arg(out)
        .env("REGIA_ENGINE_DIR", repo_root())
        // Not this test's own target dir: the outer `cargo test` may still hold its lock.
        .env("CARGO_TARGET_DIR", nested_target_dir())
        // The build's progress goes straight to the log (`--nocapture`); stdout names the package.
        .stderr(Stdio::inherit())
        .output()
        .expect("run regia package");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "regia package --format {format} failed:\n{stdout}"
    );
    let suffix = format!(".{format}");
    stdout
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| line.ends_with(&suffix))
        .map(PathBuf::from)
        .unwrap_or_else(|| panic!("regia package prints the {suffix} path:\n{stdout}"))
}

/// The only executable under `<bundle>/Contents/MacOS`.
fn bundle_executable(bundle: &Path) -> PathBuf {
    let mut entries: Vec<PathBuf> = std::fs::read_dir(bundle.join("Contents/MacOS"))
        .expect("Contents/MacOS")
        .filter_map(|e| e.ok().map(|e| e.path()))
        .collect();
    assert_eq!(entries.len(), 1, "{entries:?}");
    entries.remove(0)
}

struct Cleanup(PathBuf);
impl Drop for Cleanup {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
#[ignore = "release and shipping builds of the engine on a Mac; invoke with -- --ignored"]
fn macos_release_and_shipping_binaries_have_no_debug_map() {
    let engine = repo_root();
    let parent = regia_test_utils::unique_temp_dir("macos-debug-map");
    let _cleanup = Cleanup(parent.clone());
    let created = create_with_engine(
        &NewProjectRequest {
            name: "Debug Map Check".into(),
            template: "quick".into(),
            parent: parent.clone(),
            ..Default::default()
        },
        &engine.to_string_lossy(),
    )
    .expect("regia new");
    let seeded = regia_cli::distribution::seed_lockfile(&created.root, &engine).expect("seed lock");
    assert!(seeded || created.root.join("Cargo.lock").is_file());
    let target = nested_target_dir();

    // 1. A release build with debuginfo keeps the linker's debug map, and the gate catches it.
    release_build(&created.root, &target, false);
    let binary = target.join("release").join(&created.crate_name);
    let unstripped = parent.join("unstripped");
    std::fs::copy(&binary, &unstripped).expect("keep the unstripped binary");
    let lines = debug_map_lines(&unstripped);
    assert!(
        !lines.is_empty(),
        "an unstripped release Mach-O built with debuginfo has N_OSO stabs (the case ADR-12065 covers)"
    );
    let error = check_executable_strings(&unstripped, None).expect_err("the gate refuses a debug map");
    let report = error.report.expect("a completed report");
    assert!(
        report.findings.iter().any(|hit| hit.rule == "debug_map"),
        "{:?}",
        report.findings
    );

    // 2. The macOS release recipe: strip the debug info, keep the symbols.
    release_build(&created.root, &target, true);
    assert_clean(
        &binary,
        "release build with CARGO_PROFILE_RELEASE_STRIP=debuginfo",
    );

    // 3. The shipping package, as an .app and as a .dmg. `regia package` needs a project manifest,
    // which the one-crate `quick` template does not write, so this step packages a `blank` project.
    let shipped = create_with_engine(
        &NewProjectRequest {
            name: "Debug Map Ship".into(),
            template: "blank".into(),
            parent: parent.clone(),
            ..Default::default()
        },
        &engine.to_string_lossy(),
    )
    .expect("regia new --template blank");
    let seeded = regia_cli::distribution::seed_lockfile(&shipped.root, &engine).expect("seed lock");
    assert!(seeded || shipped.root.join("Cargo.lock").is_file());
    // The default policy's secret patterns have no bounded width, so the staged-tree scan reads a
    // file whole and refuses one over `max_memory_bytes` (32 MiB) as `unbounded_regex`; a stripped
    // shipping game is about 100 MB. That limit is not what this test checks, so the project raises
    // it (the template writes no `[package_hygiene]` table).
    let manifest = shipped.root.join("Regia.toml");
    let mut text = std::fs::read_to_string(&manifest).expect("read Regia.toml");
    assert!(!text.contains("[package_hygiene]"), "{text}");
    text.push_str("\n[package_hygiene]\nmax_memory_bytes = 268435456\n");
    std::fs::write(&manifest, text).expect("write Regia.toml");
    let out = parent.join("dist");
    let app = package(&shipped.root, &out, "app");
    let exe = bundle_executable(&app);
    assert_clean(&exe, "shipping .app");
    let dsym = out.join("symbols").join(format!(
        "{}.dSYM",
        exe.file_name().and_then(|n| n.to_str()).expect("exe name")
    ));
    assert!(
        dsym.is_dir(),
        "the dSYM symbolication artifact is kept at {}",
        dsym.display()
    );

    let dmg = package(&shipped.root, &out, "dmg");
    let mount = parent.join("mnt");
    std::fs::create_dir_all(&mount).expect("mount point");
    let attach = Command::new("hdiutil")
        .args(["attach", "-readonly", "-nobrowse", "-noautoopen", "-mountpoint"])
        .arg(&mount)
        .arg(&dmg)
        .output()
        .expect("hdiutil attach");
    assert!(attach.status.success(), "hdiutil attach: {attach:?}");
    let in_image = std::fs::read_dir(&mount)
        .expect("mounted image")
        .filter_map(|e| e.ok().map(|e| e.path()))
        .find(|p| p.extension().is_some_and(|e| e == "app"));
    let checked = std::panic::catch_unwind(|| {
        let bundle = in_image.expect("the .app in the image");
        assert_clean(&bundle_executable(&bundle), "shipping .dmg");
    });
    let detach = Command::new("hdiutil").arg("detach").arg(&mount).output();
    if let Err(panic) = checked {
        std::panic::resume_unwind(panic);
    }
    assert!(detach.is_ok_and(|d| d.status.success()), "hdiutil detach");
}
