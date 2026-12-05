// SPDX-License-Identifier: MPL-2.0
//! `REGIA_AGENT_DIR` with no project: a session harness that starts a bare binary (no `Regia.toml`
//! above its working directory, no `REGIA_PROJECT_DIR`, `AgentSettings::project_dir: None`) must
//! find the endpoint in the directory it named, not in the per-user data directory
//! (`docs/specs/41` § 2.8).
//!
//! The override is an environment variable and the project search reads the working directory, so
//! the app runs in a child process of this test binary: the parent picks a unique agent directory, a
//! working directory with no project above it and a private home, starts itself again with
//! [`CHILD_ENV`] set, and checks where the child advertised.

use std::path::{Path, PathBuf};
use std::process::Command;

use regia_agent::{AgentEndpoint, AgentSettings, endpoint};
use regia_app::prelude::*;

/// Set in the child: the agent directory the parent expects the endpoint in.
const CHILD_ENV: &str = "REGIA_AGENT_DIR_TEST_CHILD";
/// The line the child prints the directory it advertised in on.
const DIR_MARK: &str = "ADVERTISED_IN ";

/// The child: a bare app (no project setting) with the agent plugin, finished like a real run.
fn run_child() {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins)
        .insert_resource(AgentSettings { project_dir: None })
        .add_plugins(regia_agent::AgentPlugin);
    app.finish_plugins();
    let dir = app
        .world()
        .get_resource::<AgentEndpoint>()
        .map(|endpoint| endpoint.dir.clone());
    match dir {
        Some(dir) => println!("{DIR_MARK}{}", dir.display()),
        None => println!("{DIR_MARK}<none: the agent server did not start>"),
    }
    // The child exits with the endpoint still written; the parent reads it, then removes the tree.
    std::mem::forget(app);
}

/// The relative path `name` under `base`, created.
fn sub(base: &Path, name: &str) -> PathBuf {
    let dir = base.join(name);
    std::fs::create_dir_all(&dir).unwrap_or_else(|err| panic!("creating {}: {err}", dir.display()));
    dir
}

#[test]
fn the_override_holds_the_endpoint_when_no_project_resolves() {
    if std::env::var_os(CHILD_ENV).is_some() {
        run_child();
        return;
    }
    let base = regia_test_utils::unique_temp_dir("agent-dir-no-project");
    let agent_dir = base.join("session").join("agent");
    // A working directory with no `Regia.toml` above it (the temp root has none).
    let cwd = sub(&base, "cwd");
    // A private home, so the per-user fallback (where the base wrote) never touches the real one.
    let home = sub(&base, "home");
    let exe = std::env::current_exe().expect("test binary path");
    let output = Command::new(exe)
        .args([
            "--exact",
            "the_override_holds_the_endpoint_when_no_project_resolves",
            "--nocapture",
            "--test-threads=1",
        ])
        .current_dir(&cwd)
        .env(CHILD_ENV, "1")
        .env("REGIA_AGENT_DIR", &agent_dir)
        .env_remove("REGIA_PROJECT_DIR")
        .env_remove("FERRITE_PROJECT_DIR")
        .env_remove("FERRITE_AGENT_DIR")
        .env("HOME", &home)
        .env("XDG_DATA_HOME", home.join("data"))
        .env("XDG_STATE_HOME", home.join("state"))
        .env("XDG_CACHE_HOME", home.join("cache"))
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("APPDATA", home.join("appdata"))
        .env("LOCALAPPDATA", home.join("localappdata"))
        .output()
        .expect("child test process");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "child failed: {:?}\nstdout:\n{stdout}\nstderr:\n{stderr}",
        output.status
    );
    // libtest prints `test <name> ... ` on the same line before the child's own output.
    let advertised = stdout
        .lines()
        .find_map(|line| line.find(DIR_MARK).map(|at| &line[at + DIR_MARK.len()..]))
        .unwrap_or_else(|| panic!("child printed no directory\nstdout:\n{stdout}\nstderr:\n{stderr}"));
    assert_eq!(
        Path::new(advertised),
        agent_dir.as_path(),
        "with no project the app must advertise in REGIA_AGENT_DIR, not the per-user data directory"
    );
    let (advert, token) = endpoint::read(&agent_dir)
        .unwrap_or_else(|err| panic!("endpoint.json in {}: {err}", agent_dir.display()));
    assert!(advert.url.starts_with("ws://127.0.0.1:"), "{}", advert.url);
    assert_eq!(token.len(), 64, "the token file sits beside endpoint.json");
    let _ = std::fs::remove_dir_all(&base);
}
