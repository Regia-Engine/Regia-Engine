// SPDX-License-Identifier: MPL-2.0
//! `REGIA_DATA_DIR` (ADR-14499): with the variable set, every per-user folder helper in
//! `regia_platform::paths` answers a path under that one root, and none falls back to the OS
//! folders. The variable is process-wide, so each case runs in a child: this test binary again,
//! started with the variable set and `REGIA_DATA_DIR_CHILD` naming the case.

#![cfg(not(target_os = "android"))]

use std::path::{Path, PathBuf};
use std::process::Command;

use regia_platform::paths;

const CHILD: &str = "REGIA_DATA_DIR_CHILD";
const ROOT: &str = "REGIA_DATA_DIR";

/// Every helper that names a per-user folder, by name. `saved_games_dir` is Windows-only and
/// `None` elsewhere, so it is listed only when it answers.
fn helpers() -> Vec<(&'static str, Option<PathBuf>)> {
    let user = paths::user_dir();
    let mut out = vec![
        ("user_dir", user.clone()),
        ("cache_dir", paths::cache_dir()),
        ("local_data_dir", paths::local_data_dir()),
        ("default_log_dir", paths::default_log_dir()),
        ("pictures_dir", paths::pictures_dir()),
        ("feedback_dir_for(user_dir)", paths::feedback_dir_for(user)),
    ];
    if let Some(saves) = paths::saved_games_dir() {
        out.push(("saved_games_dir", Some(saves)));
    }
    out
}

fn assert_all_under(root: &Path) {
    for (name, dir) in helpers() {
        let dir = dir.unwrap_or_else(|| panic!("{name}: None with {ROOT} set"));
        assert!(
            dir.starts_with(root),
            "{name} = {} is not under {ROOT} = {}",
            dir.display(),
            root.display()
        );
    }
}

/// The child half: runs only when `REGIA_DATA_DIR_CHILD` is set.
#[test]
fn child_entry() {
    let Some(case) = std::env::var_os(CHILD) else {
        return;
    };
    let root = PathBuf::from(std::env::var_os(ROOT).expect("the parent sets the root"));
    match case.to_str() {
        Some("absolute") => {
            assert_all_under(&root);
            assert_eq!(paths::data_dir(), Some(root));
        }
        Some("code") => {
            // `set_data_dir` wins over the variable; clearing it falls back to the variable.
            let code_root = root.with_file_name("code-root");
            paths::set_data_dir(Some(code_root.clone()));
            assert_all_under(&code_root);
            assert!(!paths::user_dir().is_some_and(|dir| dir.starts_with(&root)));
            paths::set_data_dir(None);
            assert_all_under(&root);
        }
        Some("relative") => {
            // A relative root is resolved against the working directory once.
            let cwd = std::env::current_dir().expect("the working directory");
            assert_all_under(&cwd.join(&root));
        }
        other => panic!("unknown case {other:?}"),
    }
    println!("DATA_DIR_CHILD_OK");
}

fn run_child(case: &str, root: &Path, cwd: &Path) {
    let out = Command::new(std::env::current_exe().expect("the test binary path"))
        .args(["--exact", "child_entry", "--nocapture", "--test-threads=1"])
        .env(CHILD, case)
        .env(ROOT, root)
        .current_dir(cwd)
        .output()
        .expect("spawn the child");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success() && stdout.contains("DATA_DIR_CHILD_OK"),
        "case {case}: {}\nstdout:\n{stdout}\nstderr:\n{stderr}",
        out.status
    );
}

fn scratch(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("regia-data-dir-{tag}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

#[test]
fn every_path_helper_answers_under_the_data_dir_root() {
    if std::env::var_os(CHILD).is_some() {
        return;
    }
    let root = scratch("abs").join("partner-game");
    run_child("absolute", &root, &std::env::temp_dir());
    let _ = std::fs::remove_dir_all(root.parent().unwrap_or(&root));
}

#[test]
fn a_data_dir_set_in_code_wins_over_the_variable() {
    if std::env::var_os(CHILD).is_some() {
        return;
    }
    let root = scratch("code").join("partner-game");
    run_child("code", &root, &std::env::temp_dir());
    let _ = std::fs::remove_dir_all(root.parent().unwrap_or(&root));
}

#[test]
fn a_relative_data_dir_resolves_against_the_working_directory() {
    if std::env::var_os(CHILD).is_some() {
        return;
    }
    let cwd = scratch("rel");
    run_child("relative", Path::new("portable-data"), &cwd);
    let _ = std::fs::remove_dir_all(&cwd);
}
