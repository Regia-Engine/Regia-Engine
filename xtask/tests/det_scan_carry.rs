// SPDX-License-Identifier: MPL-2.0
//! Tests for `det-scan` typed-pass target isolation and per-target carry (ADR-15561).
//!
//! Each test uses a throwaway workspace under `regia_test_utils::TempDir` with atomic file writes
//! and no wall-clock assertions.

use std::path::{Path, PathBuf};
use std::process::Command;

use xtask::det_scan::{
    Closure, Report, TypedOptions, scan_closure, scan_typed_with_options, typed_target_directory,
};

struct Fixture {
    dir: regia_test_utils::TempDir,
    target: regia_test_utils::TempDir,
    util: bool,
}

impl Fixture {
    fn new(tag: &str, lib: &str) -> Self {
        Self::with_util(tag, lib, "")
    }

    fn with_util(tag: &str, lib: &str, util: &str) -> Self {
        let fx = Self {
            dir: regia_test_utils::TempDir::new(tag),
            target: regia_test_utils::TempDir::new(&format!("{tag}-target")),
            util: !util.is_empty(),
        };
        let members = if fx.util {
            "\"crates/sim\", \"crates/util\""
        } else {
            "\"crates/sim\""
        };
        fx.write("Cargo.toml", &format!("[workspace]\nmembers = [{members}]\n"));
        let pinned =
            std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("../rust-toolchain.toml"))
                .expect("read rust-toolchain.toml");
        let channel = pinned
            .lines()
            .find_map(|line| line.strip_prefix("channel = "))
            .expect("channel line");
        fx.write(
            "rust-toolchain.toml",
            &format!("[toolchain]\nchannel = {channel}\n"),
        );
        let target_str = fx.target.path().to_str().expect("UTF-8 target path");
        fx.write(
            ".cargo/config.toml",
            &format!(
                "[build]\ntarget-dir = {}\n",
                toml::Value::String(target_str.to_owned())
            ),
        );
        let dependency = if fx.util {
            "\n[dependencies]\nutil = { path = \"../util\" }\n"
        } else {
            ""
        };
        fx.write(
            "crates/sim/Cargo.toml",
            &format!("[package]\nname = \"sim\"\nversion = \"0.0.0\"\nedition = \"2021\"\n{dependency}"),
        );
        if fx.util {
            fx.write(
                "crates/util/Cargo.toml",
                "[package]\nname = \"util\"\nversion = \"0.0.0\"\nedition = \"2021\"\n",
            );
            fx.write("crates/util/src/lib.rs", util);
        }
        let clippy = std::fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../crates/regia_detsim/clippy.toml"),
        )
        .expect("read lockstep clippy.toml");
        fx.write("crates/sim/clippy.toml", &clippy);
        fx.write("crates/sim/src/lib.rs", lib);
        fx
    }

    fn write(&self, rel: &str, text: &str) {
        let path = self.dir.join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create parent dir");
        }
        regia_test_utils::write_atomic(&path, text.as_bytes()).expect("write fixture file");
    }

    fn closure(&self) -> Closure {
        let exempt = if self.util {
            "[[exempt]]\nname = \"util\"\nwhy = \"fixture dependency\"\n"
        } else {
            ""
        };
        toml::from_str(&format!(
            "math_module = \"crates/sim/src/math.rs\"\n\
             [[crate]]\npath = \"crates/sim\"\nwhy = \"fixture\"\n{exempt}"
        ))
        .expect("parse closure")
    }

    fn root(&self) -> &Path {
        self.dir.path()
    }

    fn target_dir(&self) -> &Path {
        self.target.path()
    }

    fn run_typed(&self, carry: bool) -> Report {
        let closure = self.closure();
        let mut report = scan_closure(self.root(), &closure).expect("lexical scan");
        assert!(
            report.problems.is_empty(),
            "lexical problems: {:?}",
            report.problems
        );
        let opts = TypedOptions {
            carry,
            target_dir: Some(self.target.path().to_path_buf()),
        };
        scan_typed_with_options(self.root(), &closure, &mut report, &opts).expect("typed scan");
        report
    }
}

/// The typed pass sets `RUSTC_BOOTSTRAP=1` and must compile inside `<target>/det-scan-typed` so
/// crates whose build scripts watch `RUSTC_BOOTSTRAP` (such as `proc-macro2` and `thiserror`) do
/// not churn in the workspace's main target directory.
#[test]
fn typed_pass_isolates_rustc_bootstrap_from_main_target() {
    let fx = Fixture::with_util(
        "det-scan-iso",
        "pub fn add(a: f32, b: f32) -> f32 {\n    util::add(a, b)\n}\n",
        "pub fn add(a: f32, b: f32) -> f32 {\n    a + b\n}\n",
    );
    let log_dir = regia_test_utils::TempDir::new("det-scan-iso-log");
    let log_file = log_dir.join("build-runs.log");
    let log_escaped = log_file.to_str().expect("UTF-8 log path").replace('\\', "\\\\");
    fx.write(
        "crates/util/build.rs",
        &format!(
            "use std::io::Write;\n\
             fn main() {{\n\
                 println!(\"cargo:rerun-if-changed=build.rs\");\n\
                 println!(\"cargo:rerun-if-env-changed=RUSTC_BOOTSTRAP\");\n\
                 let out = std::env::var(\"OUT_DIR\").unwrap_or_default();\n\
                 let boot = std::env::var(\"RUSTC_BOOTSTRAP\").unwrap_or_else(|_| \"unset\".into());\n\
                 let mut f = std::fs::OpenOptions::new().create(true).append(true).open(\"{log_escaped}\").expect(\"open log\");\n\
                 writeln!(f, \"{{boot}}|{{out}}\").expect(\"write log\");\n\
             }}\n"
        ),
    );

    let check = |root: &Path| {
        let out = Command::new("cargo")
            .args(["check", "--offline", "-p", "sim"])
            .current_dir(root)
            .env("CARGO_TARGET_DIR", fx.target_dir())
            .env_remove("RUSTC_BOOTSTRAP")
            .output()
            .expect("run cargo check");
        assert!(
            out.status.success(),
            "cargo check failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };

    check(fx.root());
    let after_first = std::fs::read_to_string(&log_file).expect("read log after first check");
    assert_eq!(
        after_first.lines().count(),
        1,
        "first check runs build.rs once: {after_first}"
    );

    let report = fx.run_typed(false);
    assert!(report.is_clean(), "{:?} {:?}", report.findings, report.problems);
    let typed_dir = typed_target_directory(fx.root()).expect("typed target dir");
    assert_eq!(
        typed_dir.file_name().and_then(|n| n.to_str()),
        Some("det-scan-typed")
    );

    check(fx.root());
    let after_second = std::fs::read_to_string(&log_file).expect("read log after second check");
    let main_runs: Vec<&str> = after_second
        .lines()
        .filter(|line| !line.contains("det-scan-typed"))
        .collect();
    assert_eq!(
        main_runs.len(),
        1,
        "typed pass must not invalidate main target build.rs: {after_second}"
    );
}

/// An unchanged clean workspace carries its typed-pass result with matching stats; `--no-carry`
/// forces a fresh compiler pass.
#[test]
fn typed_carry_reuses_clean_pass_and_no_carry_bypasses_it() {
    let fx = Fixture::new(
        "det-scan-carry-reuse",
        "pub fn sum(a: f32, b: f32) -> f32 {\n    a + b\n}\n",
    );
    let first = fx.run_typed(true);
    assert!(first.is_clean(), "{:?} {:?}", first.findings, first.problems);
    assert_eq!(first.typed.targets, 1);
    assert_eq!(first.typed.carried_targets, 0);
    assert!(first.typed.bodies >= 1);

    let second = fx.run_typed(true);
    assert!(second.is_clean(), "{:?} {:?}", second.findings, second.problems);
    assert_eq!(second.typed.targets, first.typed.targets);
    assert_eq!(second.typed.carried_targets, 1);
    assert_eq!(second.typed.bodies, first.typed.bodies);
    assert_eq!(second.typed.expressions, first.typed.expressions);
    assert_eq!(second.typed.calls, first.typed.calls);
    assert_eq!(second.typed.packages, first.typed.packages);

    let forced = fx.run_typed(false);
    assert!(forced.is_clean());
    assert_eq!(forced.typed.carried_targets, 0);
    assert_eq!(forced.typed.bodies, first.typed.bodies);
}

/// Editing a source file inside the crate invalidates carry and catches the new finding.
#[test]
fn typed_carry_invalidates_on_crate_source_edit() {
    let fx = Fixture::new(
        "det-scan-carry-src-edit",
        "pub fn pick(a: f32, b: f32) -> f32 {\n    if a < b { b } else { a }\n}\n",
    );
    assert!(fx.run_typed(true).is_clean());
    assert_eq!(fx.run_typed(true).typed.carried_targets, 1);

    fx.write(
        "crates/sim/src/lib.rs",
        "pub fn pick(a: f32, b: f32) -> f32 {\n    a.max(b)\n}\n",
    );
    let after = fx.run_typed(true);
    assert_eq!(after.typed.carried_targets, 0);
    assert_eq!(after.findings.len(), 1, "{:?}", after.findings);
    assert_eq!(after.findings[0].rule, "std_float_fn");
}

/// Editing a transitive local dependency crate invalidates carry even when the closure crate's own
/// source files are unchanged, catching newly introduced macro-expanded violations.
#[test]
fn typed_carry_invalidates_on_dependency_edit() {
    let fx = Fixture::with_util(
        "det-scan-carry-dep-edit",
        "pub fn pick(a: f32, b: f32) -> f32 {\n    util::choose!(a, b)\n}\n",
        "#[macro_export]\nmacro_rules! choose {\n    ($a:expr, $b:expr) => { if $a < $b { $b } else { $a } };\n}\n",
    );
    assert!(fx.run_typed(true).is_clean());
    assert_eq!(fx.run_typed(true).typed.carried_targets, 1);

    // Edit only the dependency crate (`sim/src/lib.rs` stays byte-identical).
    fx.write(
        "crates/util/src/lib.rs",
        "#[macro_export]\nmacro_rules! choose {\n    ($a:expr, $b:expr) => { ($a).max($b) };\n}\n",
    );
    let after = fx.run_typed(true);
    assert_eq!(after.typed.carried_targets, 0);
    assert!(
        after.findings.iter().any(|f| f.rule == "std_float_fn"),
        "{:?}",
        after.findings
    );
}

/// Editing a `#[path = "..."]` module outside any package directory invalidates carry via recorded
/// THIR span files.
#[test]
fn typed_carry_invalidates_on_external_path_module_edit() {
    let fx = Fixture::new(
        "det-scan-carry-ext-path",
        "#[path = \"../../../shared/rules.rs\"]\nmod rules;\n\
         pub fn pick(a: f32, b: f32) -> f32 {\n    rules::pick(a, b)\n}\n",
    );
    fx.write(
        "shared/rules.rs",
        "pub fn pick(a: f32, b: f32) -> f32 {\n    if a < b { b } else { a }\n}\n",
    );
    assert!(fx.run_typed(true).is_clean());
    assert_eq!(fx.run_typed(true).typed.carried_targets, 1);

    fx.write(
        "shared/rules.rs",
        "pub fn pick(a: f32, b: f32) -> f32 {\n    a.max(b)\n}\n",
    );
    let after = fx.run_typed(true);
    assert_eq!(after.typed.carried_targets, 0);
    assert_eq!(after.findings.len(), 1, "{:?}", after.findings);
    assert_eq!(after.findings[0].rule, "std_float_fn");
}

/// Editing an input file outside the crate watched by `build.rs` invalidates carry via recorded
/// `rerun-if-changed` directives even when `src/lib.rs` is unchanged.
#[test]
fn typed_carry_invalidates_on_build_script_input_edit() {
    let fx = Fixture::new(
        "det-scan-carry-build-input",
        "include!(concat!(env!(\"OUT_DIR\"), \"/table.rs\"));\n\
         pub fn from_table(a: f32, b: f32) -> f32 {\n    table_pick(a, b)\n}\n",
    );
    fx.write(
        "shared/table.in",
        "pub fn table_pick(a: f32, b: f32) -> f32 {\n    if a < b { b } else { a }\n}\n",
    );
    fx.write(
        "crates/sim/build.rs",
        "fn main() {\n\
             let out = std::env::var_os(\"OUT_DIR\").expect(\"OUT_DIR\");\n\
             std::fs::copy(\"../../shared/table.in\", std::path::Path::new(&out).join(\"table.rs\")).expect(\"copy\");\n\
             println!(\"cargo:rerun-if-changed=../../shared/table.in\");\n\
             println!(\"cargo:rerun-if-changed=build.rs\");\n\
         }\n",
    );
    assert!(fx.run_typed(true).is_clean());
    assert_eq!(fx.run_typed(true).typed.carried_targets, 1);

    fx.write(
        "shared/table.in",
        "pub fn table_pick(a: f32, b: f32) -> f32 {\n    a.max(b)\n}\n",
    );
    let after = fx.run_typed(true);
    assert_eq!(after.typed.carried_targets, 0);
    assert_eq!(after.findings.len(), 1, "{:?}", after.findings);
    assert_eq!(after.findings[0].rule, "std_float_fn");
}

/// Corrupted or unsealed cache files fail closed, `.cargo/config.toml` changes invalidate carry,
/// and failing runs are never cached.
#[test]
fn typed_carry_fails_closed_on_corruption_config_change_and_failures() {
    let fx = Fixture::new(
        "det-scan-carry-fail-closed",
        "pub fn sum(a: f32, b: f32) -> f32 {\n    a + b\n}\n",
    );
    assert!(fx.run_typed(true).is_clean());
    assert_eq!(fx.run_typed(true).typed.carried_targets, 1);

    let cache_path: PathBuf = fx.target_dir().join("det-scan-typed").join("carry-v1.json");
    assert!(
        cache_path.is_file(),
        "carry cache written: {}",
        cache_path.display()
    );
    // Tampering with a field in valid JSON without updating the BLAKE3 seal must fail closed.
    let mut store: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&cache_path).expect("read carry store"))
            .expect("parse carry store");
    if let Some(entries) = store["entries"].as_object_mut() {
        for entry in entries.values_mut() {
            entry["bodies"] = serde_json::json!(999_999);
        }
    }
    regia_test_utils::write_atomic(
        &cache_path,
        &serde_json::to_vec_pretty(&store).expect("serialize tampered store"),
    )
    .expect("write tampered store");
    let after_tamper = fx.run_typed(true);
    assert!(after_tamper.is_clean());
    assert_eq!(
        after_tamper.typed.carried_targets, 0,
        "tampered seal must fail closed"
    );

    regia_test_utils::write_atomic(&cache_path, b"{corrupt json").expect("corrupt cache");
    let after_corrupt = fx.run_typed(true);
    assert!(after_corrupt.is_clean());
    assert_eq!(
        after_corrupt.typed.carried_targets, 0,
        "corrupt cache must fail closed"
    );

    // Changing `.cargo/config.toml` invalidates the carry key.
    let target_str = fx.target_dir().to_str().expect("UTF-8 target path");
    fx.write(
        ".cargo/config.toml",
        &format!(
            "[build]\ntarget-dir = {}\nrustflags = [\"--cfg\", \"det_scan_carry_probe\"]\n",
            toml::Value::String(target_str.to_owned())
        ),
    );
    let after_cfg = fx.run_typed(true);
    assert!(after_cfg.is_clean());
    assert_eq!(
        after_cfg.typed.carried_targets, 0,
        "cargo config change must invalidate carry"
    );

    // Failing runs must never be cached.
    fx.write(
        "crates/sim/src/lib.rs",
        "pub fn bad(a: f32, b: f32) -> f32 {\n    a.max(b)\n}\n",
    );
    let fail1 = fx.run_typed(true);
    assert!(!fail1.is_clean());
    assert_eq!(fail1.typed.carried_targets, 0);
    let fail2 = fx.run_typed(true);
    assert!(!fail2.is_clean());
    assert_eq!(fail2.typed.carried_targets, 0);
}
