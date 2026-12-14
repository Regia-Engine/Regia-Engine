// SPDX-License-Identifier: MPL-2.0
//! Cargo-deny-style enforcement of the sim-data JSON parser policy (ADR-8194).
//! Run separately in each host workspace: Cargo features unify only within that workspace/build.

use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

const VERSION: &str = "1.0.157";
const FEATURES: &str = "alloc,default,float_roundtrip,raw_value,std";

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn cargo(args: &[&str]) -> String {
    let output = Command::new(env!("CARGO"))
        .args(args)
        .current_dir(root())
        .output()
        .expect("run Cargo's read-only dependency inspection");
    assert!(
        output.status.success(),
        "cargo {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("Cargo UTF-8 output")
}

/// This policy reader deliberately accepts only literal paths in the repository-owned closure
/// list. A new TOML spelling must extend this reader, never silently omit a closure member.
/// Every `[[crate]]` row is a member; a `[[planned]]` row is one once `landed` says its crate has a
/// `Cargo.toml`, the same promotion det-scan applies, so a Strict crate that lands before its row
/// moves to `[[crate]]` still gets the per-crate parser checks.
fn closure_paths(text: &str, landed: impl Fn(&str) -> bool) -> Vec<String> {
    let mut paths = Vec::new();
    for section in text.split("[[").skip(1) {
        let (kind, body) = section.split_once("]]").expect("closure table header");
        let planned = match kind.trim() {
            "crate" => false,
            "planned" => true,
            _ => continue,
        };
        let path = body
            .lines()
            .find_map(|line| {
                let (key, value) = line.split_once('=')?;
                if key.trim() != "path" {
                    return None;
                }
                let value = value.trim().strip_prefix('"').expect("literal closure path");
                let (path, rest) = value.split_once('"').expect("closed closure path");
                assert!(rest.trim().is_empty() || rest.trim().starts_with('#'));
                assert!(!path.contains('\\') && !path.is_empty());
                Some(path.to_owned())
            })
            .expect("every closure crate has a literal path");
        if planned && (!landed(&path) || paths.contains(&path)) {
            continue;
        }
        paths.push(path);
    }
    assert!(!paths.is_empty(), "the lockstep closure must not be empty");
    paths
}

fn parser_rows(tree: &str) -> Result<usize, String> {
    let mut count = 0;
    let expected = format!("{VERSION}|{FEATURES}");
    for line in tree.lines() {
        let Some(row) = line.strip_prefix("serde_json v") else {
            continue;
        };
        let row = row.strip_suffix(" (*)").unwrap_or(row);
        count += 1;
        if row != expected {
            return Err(format!(
                "sim-data serde_json must resolve {VERSION}|{FEATURES}, found {row}"
            ));
        }
    }
    Ok(count)
}

#[test]
fn every_workspace_json_consumer_inherits_the_exact_parser_policy() {
    let text = cargo(&[
        "metadata",
        "--locked",
        "--offline",
        "--no-deps",
        "--format-version",
        "1",
    ]);
    let metadata: Value = serde_json::from_str(&text).expect("Cargo metadata");
    let mut consumers = 0;
    for package in metadata["packages"].as_array().expect("packages") {
        for dep in package["dependencies"].as_array().expect("dependencies") {
            if dep["name"] != "serde_json" {
                continue;
            }
            consumers += 1;
            assert_eq!(
                dep["req"],
                format!("={VERSION}"),
                "{}: exact parser pin",
                package["name"]
            );
            assert_eq!(
                dep["uses_default_features"], true,
                "{}: parser defaults",
                package["name"]
            );
            let mut features: Vec<_> = dep["features"]
                .as_array()
                .expect("dependency features")
                .iter()
                .map(|f| f.as_str().expect("feature name"))
                .collect();
            features.sort_unstable();
            features.dedup();
            assert_eq!(
                features,
                ["alloc", "float_roundtrip", "raw_value"],
                "{}: inherited parser features",
                package["name"]
            );
        }
    }
    assert!(consumers > 0);
}

#[test]
fn lockstep_runtime_closure_resolves_one_json_version_and_feature_set() {
    let text = std::fs::read_to_string(root().join("docs/ci/lockstep-closure.toml")).expect("closure list");
    let metadata: Value = serde_json::from_str(&cargo(&[
        "metadata",
        "--locked",
        "--offline",
        "--no-deps",
        "--format-version",
        "1",
    ]))
    .expect("Cargo metadata");
    let mut total = 0;
    let landed = |path: &str| root().join(path).join("Cargo.toml").is_file();
    for path in closure_paths(&text, landed) {
        let manifest = root()
            .join(&path)
            .join("Cargo.toml")
            .canonicalize()
            .expect("closure manifest");
        let package = metadata["packages"]
            .as_array()
            .expect("packages")
            .iter()
            .find(|p| {
                Path::new(p["manifest_path"].as_str().expect("manifest path"))
                    .canonicalize()
                    .expect("workspace manifest")
                    == manifest
            })
            .expect("every closure member belongs to the workspace");
        let name = package["name"].as_str().expect("package name");
        // `--target all` alone can unify a feature supplied only by another platform's edge.
        // Inspect actual target graphs too; these read-only commands need no installed target SDK.
        for target in [
            "all",
            "x86_64-unknown-linux-gnu",
            "x86_64-pc-windows-gnu",
            "x86_64-pc-windows-msvc",
            "aarch64-linux-android",
            "aarch64-apple-darwin",
            "x86_64-apple-darwin",
        ] {
            for all_features in [false, true] {
                // Normal edges exclude separately compiled proc-macro/build-tool parsers. Target `all`
                // includes conditional runtime edges; manifest checks above forbid disabling the feature
                // on any direct consumer, including target-specific/renamed dependencies.
                let mut args = vec![
                    "tree",
                    "--locked",
                    "--offline",
                    "-p",
                    name,
                    "--target",
                    target,
                    "--edges",
                    "normal,no-proc-macro",
                    "--prefix",
                    "none",
                    "--format",
                    "{p}|{f}",
                    "--no-dedupe",
                ];
                if all_features {
                    args.push("--all-features");
                }
                total += parser_rows(&cargo(&args))
                    .unwrap_or_else(|error| panic!("{name}/{target}, all_features={all_features}: {error}"));
            }
        }
    }

    // Also inspect feature unification with host/editor crates selected. Do not expand duplicate
    // subtrees here: the whole workspace graph is large, and repeated nodes share their features.
    for all_features in [false, true] {
        let mut args = vec![
            "tree",
            "--locked",
            "--offline",
            "--workspace",
            "--target",
            "all",
            "--edges",
            "normal,no-proc-macro",
            "--prefix",
            "none",
            "--format",
            "{p}|{f}",
        ];
        if all_features {
            args.push("--all-features");
        }
        let count = parser_rows(&cargo(&args)).expect("combined workspace parser policy");
        assert!(count > 0);
    }
    assert!(
        total > 0,
        "the runtime parser must be present in the inspected graph"
    );
}

#[test]
fn dependency_policy_rejects_version_feature_and_duplicate_drift() {
    let good = format!("serde_json v{VERSION}|{FEATURES}\n");
    assert_eq!(parser_rows(&good), Ok(1));
    assert_eq!(
        parser_rows(&format!("serde_json v{VERSION}|{FEATURES} (*)\n")),
        Ok(1)
    );
    for bad in [
        "serde_json v1.0.149|alloc,default,float_roundtrip,raw_value,std\n",
        "serde_json v1.0.151|alloc,default,raw_value,std\n",
        "serde_json v1.0.151|alloc,arbitrary_precision,default,float_roundtrip,raw_value,std\n",
        "serde_json v1.0.151|default,float_roundtrip,raw_value,std\n",
    ] {
        assert!(parser_rows(bad).is_err(), "{bad}");
        assert!(
            parser_rows(&format!("{good}{bad}")).is_err(),
            "second instance: {bad}"
        );
    }
    assert_eq!(
        closure_paths(
            "[[crate]]\npath = \"crates/a\"\nwhy = \"tick\"\n[[pin]]\npath = \"src/ignored.rs\"\n[[crate]]\npath=\"crates/b\" # tick\n",
            |_| true
        ),
        ["crates/a", "crates/b"]
    );
    // A planned row counts once its crate has landed, and only once if a crate row lists it too.
    let planned = "[[crate]]\npath = \"crates/a\"\n[[planned]]\npath = \"crates/core\"\nwhy = \"Strict\"\n[[planned]]\npath = \"crates/a\"\nwhy = \"x\"\n";
    assert_eq!(closure_paths(planned, |_| false), ["crates/a"]);
    assert_eq!(closure_paths(planned, |_| true), ["crates/a", "crates/core"]);
}
