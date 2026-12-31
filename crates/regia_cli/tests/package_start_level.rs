// SPDX-License-Identifier: MPL-2.0
//! A packaged game starts like its project (Linux, ADR-17809): generates a project with
//! `regia new`, packages it with `regia package`, moves the package away, deletes the project, runs
//! the game without a window from an empty folder and asks it over the agent protocol which level is
//! open. The level can then only come from the package's `build_info.json`.
//!
//! Ignored by default (a full engine build, several minutes); run with
//! `cargo test -p regia_cli --test package_start_level -- --ignored --nocapture`.
#![cfg(target_os = "linux")]

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// A folder of this test inside its own target dir: a dev package is hundreds of megabytes.
fn scratch(name: &str) -> PathBuf {
    // <target>/debug/deps/package_start_level-<hash> -> <target>/package-start
    std::env::current_exe()
        .expect("test binary path")
        .ancestors()
        .nth(3)
        .expect("the test binary is under a target dir")
        .join("package-start")
        .join(name)
}

/// The packaged game, ended when dropped (also on a failed assertion).
struct Game(Child);
impl Drop for Game {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Runs `command` to its end; its stdout.
fn run(command: &mut Command) -> String {
    let out = command.stderr(Stdio::inherit()).output().expect("start");
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(out.status.success(), "{command:?}: {}\n{stdout}", out.status);
    stdout
}

fn regia() -> Command {
    Command::new(env!("CARGO_BIN_EXE_regia"))
}

/// One agent call to the game whose agent folder is under `agent`.
fn call(agent: &Path, method: &str, params: &str) -> serde_json::Value {
    let text = run(regia()
        .args(["agent", "call", method, params, "--project"])
        .arg(agent));
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("{method}: {e}: {text}"))
}

/// Packages a project of `template` and runs the moved package; `expected` is an entity of the
/// project's `levels/main.level.ron`.
fn a_packaged_project_opens_its_start_level(template: &str, expected: &str) {
    let work = scratch(template);
    let _ = std::fs::remove_dir_all(&work);
    for dir in ["empty", "home", "agent/.regia/agent"] {
        std::fs::create_dir_all(work.join(dir)).expect("dirs");
    }
    let project = work.join("start_pkg");
    run(regia()
        .args(["new", "start_pkg", "--template", template, "--path"])
        .arg(&work));
    // The project is a workspace of its own; the repo's lockfile keeps the tested versions.
    let lock = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../Cargo.lock");
    std::fs::copy(lock, project.join("Cargo.lock")).expect("Cargo.lock");
    run(regia()
        .args([
            "package",
            "--platform",
            "linux",
            "--format",
            "dir",
            "--profile",
            "dev",
            "--project",
        ])
        .arg(&project)
        .arg("--out")
        .arg(work.join("out"))
        .env("CARGO_TARGET_DIR", scratch("build")));

    // Only the moved package is left.
    let staged = std::fs::read_dir(work.join("out"))
        .expect("out")
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .find(|path| path.join("build_info.json").is_file())
        .expect("a packaged game");
    let game = work.join("moved");
    std::fs::rename(staged, &game).expect("move the package");
    std::fs::remove_dir_all(&project).expect("delete the project");
    assert!(!game.join("Regia.toml").exists());
    let info = std::fs::read_to_string(game.join("build_info.json")).expect("build info");
    println!("{template} build_info.json: {info}");

    let agent = work.join("agent");
    let log = std::fs::File::create(work.join("run.log")).expect("log");
    let running = Game(
        Command::new(game.join("start_pkg"))
            .current_dir(work.join("empty"))
            .env_remove("REGIA_PROJECT")
            .env_remove("REGIA_ASSETS")
            .env_remove("CARGO_MANIFEST_DIR")
            .env("HOME", work.join("home"))
            .env("XDG_DATA_HOME", work.join("home/data"))
            .env("XDG_CACHE_HOME", work.join("home/cache"))
            .env("REGIA_SESSION_RENDER", "0")
            .env("REGIA_AGENT_DIR", agent.join(".regia/agent"))
            .stdout(log.try_clone().expect("log"))
            .stderr(log)
            .spawn()
            .expect("start the packaged game"),
    );
    let deadline = Instant::now() + Duration::from_secs(60);
    let run_log = || std::fs::read_to_string(work.join("run.log")).unwrap_or_default();
    while !agent.join(".regia/agent/endpoint.json").is_file() {
        assert!(Instant::now() < deadline, "no agent server:\n{}", run_log());
        std::thread::sleep(Duration::from_millis(100));
    }
    let status = loop {
        let status = call(&agent, "level.status", "{}");
        if status["current"].is_string() {
            break status;
        }
        assert!(Instant::now() < deadline, "no level: {status}\n{}", run_log());
        std::thread::sleep(Duration::from_millis(200));
    };
    println!("{template} level.status: {status}");
    assert_eq!(status["levels"][0]["state"], "active", "{status}");
    let found = call(
        &agent,
        "scene.query_entities",
        &serde_json::json!({ "name": expected }).to_string(),
    );
    println!("{template} {expected}: {found}");
    assert!(found.to_string().contains(&format!("\"{expected}\"")), "{found}");
    drop(running);
    let _ = std::fs::remove_dir_all(&work);
}

#[test]
#[ignore = "full engine build of a generated project; invoke with -- --ignored"]
fn a_packaged_blank_project_opens_its_start_level() {
    a_packaged_project_opens_its_start_level("blank", "Marker");
}

#[test]
#[ignore = "full engine build of a generated project; invoke with -- --ignored"]
fn a_packaged_third_person_project_opens_its_start_level() {
    a_packaged_project_opens_its_start_level("third_person", "Marker");
}
