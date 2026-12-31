// SPDX-License-Identifier: MPL-2.0
//! No test touches the user's real config folder (`regia_core::user_config::test_harness_config_dir`).
//!
//! The parent test runs this binary again as a child with `HOME`, `XDG_CONFIG_HOME`, `APPDATA`
//! and `USERPROFILE` pointed into a sentinel folder and every config override removed, so the
//! child's platform config folder is the sentinel. The child runs the flows that write the
//! recent-projects list, its sidecar and the preferences (a sample copy opened from the samples
//! browser, `remember_recent`, a project close); the parent then checks the sentinel is still
//! empty.

use std::path::{Path, PathBuf};
use std::process::Command;

use regia_ecs::prelude::*;
use regia_editor::samples_browser::{self, Roots};
use regia_editor::shell::EditorShell;
use regia_editor::{project, recent_meta};

/// Set in the child's environment; the child test does nothing without it.
const CHILD_ENV: &str = "REGIA_CONFIG_ISOLATION_CHILD";

/// Printed by the child once its flows ran, so a filtered-out child cannot pass silently.
const CHILD_RAN: &str = "config-isolation child ran";

/// Every variable that would point the child at a config folder other than the platform one.
const OVERRIDES: [&str; 3] = ["EDITOR_CONFIG_DIR", "CONFIG_DIR", "RECENT_PROJECTS"];

fn files_under(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return out;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            out.extend(files_under(&path));
        } else {
            out.push(path);
        }
    }
    out
}

#[test]
fn test_flows_never_write_the_platform_config_folder() {
    let sentinel = regia_test_utils::unique_temp_dir("config-isolation");
    let exe = std::env::current_exe().expect("test executable path");
    let mut child = Command::new(exe);
    child
        .args([
            "--exact",
            "config_isolation_child",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(CHILD_ENV, "1")
        .env("HOME", sentinel.join("home"))
        .env("XDG_CONFIG_HOME", sentinel.join("xdg"))
        .env("APPDATA", sentinel.join("appdata"))
        .env("USERPROFILE", sentinel.join("profile"));
    for name in OVERRIDES {
        child.env_remove(format!("REGIA_{name}"));
        child.env_remove(format!("{}{name}", regia_core::brand::LEGACY_ENV_PREFIX));
    }
    let output = child.output().expect("the child test runs");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "child failed:\n{stdout}\n{stderr}");
    assert!(
        stdout.contains(CHILD_RAN),
        "the child flows did not run:\n{stdout}\n{stderr}"
    );
    let written = files_under(&sentinel);
    assert!(
        written.is_empty(),
        "a test wrote the platform config folder: {written:#?}"
    );
    let _ = std::fs::remove_dir_all(&sentinel);
}

/// The child half of [`test_flows_never_write_the_platform_config_folder`].
#[test]
fn config_isolation_child() {
    if std::env::var_os(CHILD_ENV).is_none() {
        return;
    }
    let parent = regia_test_utils::unique_temp_dir("config-isolation-project");
    let mut world = World::new();
    let (created, _) = samples_browser::create_and_open(
        &mut world,
        &Roots::default(),
        "template/blank",
        &parent,
        Some("isolated_game"),
        true,
    )
    .expect("the template is copied and opened");
    let root = created.root.canonicalize().expect("root");
    project::remember_recent(&root);
    assert!(
        project::load_recent_list().contains(&root),
        "the list kept in the test folder holds the project"
    );
    let mut shell = EditorShell::new(None, Some(root.clone()));
    shell.exit_cleanup_with(&mut world);
    let recent = project::recent_file().expect("the recent list file");
    assert!(recent.starts_with(std::env::temp_dir()), "{}", recent.display());
    assert!(
        recent_meta::meta_file()
            .expect("the sidecar file")
            .starts_with(std::env::temp_dir())
    );
    println!("{CHILD_RAN}");
    let _ = std::fs::remove_dir_all(&parent);
}
