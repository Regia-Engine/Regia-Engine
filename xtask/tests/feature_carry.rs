// SPDX-License-Identifier: MPL-2.0
//! Real Cargo checks in a dependency-free temporary workspace exercise persisted row passes.

use std::path::Path;

use regia_test_utils::TempDir;
use xtask::feature_matrix::{Args, FeatureSet, Needs, RowOutcome, execute_rows};

fn write(root: &Path, path: &str, contents: &str) {
    let path = root.join(path);
    std::fs::create_dir_all(path.parent().expect("parent")).expect("create directory");
    std::fs::write(path, contents).expect("write fixture");
}

fn workspace(root: &Path) {
    write(
        root,
        "Cargo.toml",
        "[workspace]\nmembers = ['subject', 'leaf', 'outside', 'optional']\nresolver = '3'\n",
    );
    write(
        root,
        "Cargo.lock",
        "version = 4\n[[package]]\nname = 'subject'\nversion = '0.1.0'\ndependencies = ['leaf', 'optional', 'outside']\n[[package]]\nname = 'leaf'\nversion = '0.1.0'\n[[package]]\nname = 'outside'\nversion = '0.1.0'\n[[package]]\nname = 'optional'\nversion = '0.1.0'\n",
    );
    for name in ["leaf", "outside", "optional"] {
        write(
            root,
            &format!("{name}/Cargo.toml"),
            &format!("[package]\nname = '{name}'\nversion = '0.1.0'\nedition = '2024'\n"),
        );
        write(root, &format!("{name}/src/lib.rs"), "pub const VALUE: u8 = 1;\n");
    }
    write(root, "leaf/build-input.bin", "a");
    write(
        root,
        "leaf/build.rs",
        "fn main() { println!(\"cargo::rerun-if-changed=build-input.bin\"); let bytes = include_bytes!(\"build-input.bin\"); println!(\"cargo::rustc-env=CARRY_BYTES={}\", bytes.len()); }\n",
    );
    write(
        root,
        "subject/Cargo.toml",
        "[package]\nname = 'subject'\nversion = '0.1.0'\nedition = '2024'\n[features]\nextra = ['dep:optional']\n[dependencies]\nleaf = { path = '../leaf' }\noptional = { path = '../optional', optional = true }\n[target.'cfg(target_os = \"none\")'.dependencies]\noutside = { path = '../outside' }\n",
    );
    write(root, "subject/src/lib.rs", "pub const VALUE: u8 = leaf::VALUE;\n");
}

fn row() -> FeatureSet {
    FeatureSet {
        name: "fixture",
        package: "subject",
        features: &[],
        no_default: false,
        all_targets: false,
        needs: Needs::Nothing,
        env: &[("CARGO_TARGET_DIR", "{root}/target")],
        why: "carry integration fixture",
    }
}

fn outcome(root: &Path, args: &Args, row: &FeatureSet) -> RowOutcome {
    execute_rows(root, args, &[row])[0].0.clone()
}

#[test]
fn feature_matrix_second_unchanged_run_skips_and_leaf_edits_rerun() {
    let temp = TempDir::new("feature-carry-integration");
    let root = temp.path();
    workspace(root);
    let args = Args {
        check: true,
        carry: Some(root.join("target/carry.json")),
        ..Args::default()
    };
    let row = row();
    assert_eq!(outcome(root, &args, &row), RowOutcome::Passed);
    assert!(matches!(outcome(root, &args, &row), RowOutcome::Carried(_)));
    write(
        root,
        "outside/src/lib.rs",
        "compile_error!(\"outside closure\");\n",
    );
    write(
        root,
        "optional/src/lib.rs",
        "compile_error!(\"disabled optional\");\n",
    );
    assert!(matches!(outcome(root, &args, &row), RowOutcome::Carried(_)));
    write(root, "leaf/build-input.bin", "b");
    assert_eq!(outcome(root, &args, &row), RowOutcome::Passed);
    write(root, "leaf/src/lib.rs", "compile_error!(\"must fail\");\n");
    assert!(matches!(outcome(root, &args, &row), RowOutcome::Failed(_)));
    assert!(matches!(outcome(root, &args, &row), RowOutcome::Failed(_)));
    write(root, "leaf/src/lib.rs", "pub const VALUE: u8 = 1;\n");
    assert_eq!(outcome(root, &args, &row), RowOutcome::Passed);
    std::fs::write(args.carry.as_ref().expect("carry"), "corrupt").expect("corrupt carry");
    assert_eq!(outcome(root, &args, &row), RowOutcome::Passed);
    assert!(matches!(outcome(root, &args, &row), RowOutcome::Carried(_)));
    let unavailable = FeatureSet {
        needs: Needs::HostOs("feature-carry-unavailable"),
        ..row
    };
    assert!(matches!(
        outcome(root, &args, &unavailable),
        RowOutcome::Skipped(_)
    ));
    let carry_file = args.carry.as_ref().expect("carry path");
    std::fs::remove_file(carry_file).expect("remove carry file");
    std::fs::create_dir(carry_file).expect("unreadable as file");
    assert_eq!(outcome(root, &args, &row), RowOutcome::Passed);
    std::fs::remove_dir(carry_file).expect("restore carry path");
    let enabled = FeatureSet {
        features: &["extra"],
        ..row
    };
    assert!(matches!(outcome(root, &args, &enabled), RowOutcome::Failed(_)));
}

#[test]
fn feature_matrix_check_pass_does_not_carry_into_clippy_and_row_environment_is_an_input() {
    let temp = TempDir::new("feature-carry-clippy");
    let root = temp.path();
    workspace(root);
    let mut args = Args {
        check: true,
        carry: Some(root.join("target/carry.json")),
        ..Args::default()
    };
    let row = row();
    write(
        root,
        "subject/src/lib.rs",
        "pub const VALUE: u8 = leaf::VALUE;\nfn unused() {}\n",
    );
    assert_eq!(outcome(root, &args, &row), RowOutcome::Passed);
    assert!(matches!(outcome(root, &args, &row), RowOutcome::Carried(_)));
    let changed_env = FeatureSet {
        env: &[
            ("CARGO_TARGET_DIR", "{root}/target"),
            ("REGIA_CARRY_TEST", "changed"),
        ],
        ..row
    };
    assert_eq!(outcome(root, &args, &changed_env), RowOutcome::Passed);
    args.check = false;
    assert!(matches!(
        outcome(root, &args, &changed_env),
        RowOutcome::Failed(_)
    ));
    let passes: serde_json::Value =
        serde_json::from_slice(&std::fs::read(args.carry.as_ref().expect("carry")).expect("read carry"))
            .expect("JSON");
    assert!(passes["rows"].as_object().expect("rows").is_empty());
}

#[test]
fn feature_matrix_timings_and_selective_leaf_invalidation() {
    let temp = TempDir::new("feature-carry-timings");
    let root = temp.path();
    workspace(root);
    let args = Args {
        check: true,
        carry: Some(root.join("target/carry.json")),
        ..Args::default()
    };
    let subject = row();
    let outside = FeatureSet {
        name: "independent",
        package: "outside",
        ..subject
    };
    let rows = [&subject, &outside];
    for phase in ["cold", "unchanged", "leaf_edit"] {
        if phase == "leaf_edit" {
            write(root, "leaf/build-input.bin", "b");
        }
        let started = std::time::Instant::now();
        let outcomes = execute_rows(root, &args, &rows);
        eprintln!(
            "feature-carry-timing {phase}: {:.6}s {:?}",
            started.elapsed().as_secs_f64(),
            outcomes
        );
        match phase {
            "cold" => assert!(outcomes.iter().all(|(o, _)| *o == RowOutcome::Passed)),
            "unchanged" => assert!(outcomes.iter().all(|(o, _)| matches!(o, RowOutcome::Carried(_)))),
            _ => {
                assert_eq!(outcomes[0].0, RowOutcome::Passed);
                assert!(matches!(outcomes[1].0, RowOutcome::Carried(_)));
            }
        }
    }
}

#[test]
fn feature_matrix_explicit_check_stub_data_outside_packages_is_hashed() {
    let temp = TempDir::new("feature-carry-stub");
    let root = temp.path();
    workspace(root);
    write(root, "stubs/oidn/input", "a");
    let args = Args {
        check: true,
        carry: Some(root.join("target/carry.json")),
        ..Args::default()
    };
    let row = FeatureSet {
        env: &[
            ("CARGO_TARGET_DIR", "{root}/target"),
            ("OIDN_DIR", "{root}/stubs/oidn"),
        ],
        ..row()
    };
    assert_eq!(outcome(root, &args, &row), RowOutcome::Passed);
    assert!(matches!(outcome(root, &args, &row), RowOutcome::Carried(_)));
    write(root, "stubs/oidn/input", "b");
    assert_eq!(outcome(root, &args, &row), RowOutcome::Passed);
}

#[cfg(unix)]
#[test]
fn feature_matrix_preserves_the_callers_root_spelling_in_row_environment() {
    let temp = TempDir::new("feature-carry-root-spelling");
    let root = temp.path();
    workspace(root);
    let args = Args {
        check: true,
        carry: Some(root.join("target/carry.json")),
        ..Args::default()
    };
    let row = row();
    assert_eq!(outcome(root, &args, &row), RowOutcome::Passed);
    let alias = root.join("workspace-alias");
    std::os::unix::fs::symlink(root, &alias).expect("workspace alias");
    // The row's expanded target-directory environment value changes with its root spelling.
    assert_eq!(outcome(&alias, &args, &row), RowOutcome::Passed);
    assert!(matches!(outcome(&alias, &args, &row), RowOutcome::Carried(_)));
}
