// SPDX-License-Identifier: MPL-2.0
//! The session log survives every way a process ends (v08-po-windows-log-flush, PO-389 / PO-410).
//!
//! Each test starts a child process (this binary, filtered to [`child_entry`]) that installs the
//! engine's logging with a file sink in a fresh directory, logs a marker line, and then ends one
//! way. The parent reads the child's session log file (and its stderr, which is a pipe, so the
//! engine's non-blocking console carries it) and looks for the marker.
//!
//! - `returning_from_main_keeps_the_log`: the guard drops at the end of `main` (the control).
//! - `process_exit_keeps_the_log`: `std::process::exit` with the guard alive; no destructor runs.
//! - `flushed_process_exit_keeps_stderr_too`: `regia_core::log::flush()`, then `process::exit`.
//! - `fast_exit_keeps_the_log_and_its_summary`: `poll_fast_exit` ends the process with `_exit` /
//!   `TerminateProcess`; the marker and the `regia fast exit: code=0` summary reach the file and
//!   stderr.
//! - `a_headless_runner_ends_a_fast_exit_the_fast_way`: `run_headless_with_fast_exit` (the
//!   headless showcase's runner) ends an agent-style fast quit (one frame of delay) through the
//!   fast path with its summary in the log and on stdout, not through a clean `AppExit` (PO-410).
//! - `exit_watchdog_keeps_the_log`: the exit watchdog ends a stuck process with its code.
//! - `a_foreign_subscriber_is_named_in_the_log_file`: a host that set its own global `tracing`
//!   subscriber first gets a session log that says why it holds no engine lines (vfx_lab's
//!   `tracing_subscriber::fmt::init()` left a 0-byte file).
//!
//! No wall clock: the parent waits for the child's end and reads what it left.
//!
//! `cargo test -p regia_platform --test log_flush_on_exit`

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::Duration;

use regia_app::prelude::*;
use regia_platform::{
    FastExitSettings, arm_exit_watchdog, fast_exit_requested, poll_fast_exit, request_fast_exit,
    run_headless_with_fast_exit,
};
use regia_test_utils::temp::unique_temp_dir;

const CHILD_MODE: &str = "REGIA_LOG_FLUSH_CHILD";
const CHILD_DIR: &str = "REGIA_LOG_FLUSH_DIR";

/// The exit watchdog's code in the `watchdog` mode (not 0, not a crash code).
const WATCHDOG_CODE: i32 = 9;

/// The marker the child logs before it ends with `mode`.
fn marker(mode: &str) -> String {
    format!("log-flush-marker mode={mode}")
}

/// Runs [`child_entry`] alone in a child process with `mode`, its logs under `dir/logs`.
fn run_child(mode: &str, dir: &Path) -> Output {
    let exe = std::env::current_exe().expect("test executable");
    Command::new(exe)
        .args(["--exact", "child_entry", "--nocapture", "--test-threads=1"])
        .env(CHILD_MODE, mode)
        .env(CHILD_DIR, dir)
        // The engine filter reads this first; pin it so a developer's setting cannot hide `info`.
        .env("REGIA_LOG", "info")
        .env_remove("REGIA_JSON_LOG")
        .output()
        .expect("run the child")
}

fn text(out: &Output) -> String {
    format!(
        "status {:?}\nstdout:\n{}\nstderr:\n{}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

/// The one session log the child wrote in `dir/logs`, as text.
fn session_log(dir: &Path) -> String {
    let logs = dir.join("logs");
    let files: Vec<PathBuf> = std::fs::read_dir(&logs)
        .unwrap_or_else(|err| panic!("no log directory {}: {err}", logs.display()))
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|ext| ext == "log"))
        .collect();
    assert_eq!(files.len(), 1, "one session log in {}: {files:?}", logs.display());
    std::fs::read_to_string(&files[0]).expect("read the session log")
}

/// The child half of the tests. In the parent run it does nothing.
#[test]
fn child_entry() {
    let (Ok(mode), Ok(dir)) = (std::env::var(CHILD_MODE), std::env::var(CHILD_DIR)) else {
        return;
    };
    let dir = PathBuf::from(dir);
    if mode == "foreign" {
        // A host's own subscriber, set before the engine's logging starts.
        tracing::subscriber::set_global_default(tracing::subscriber::NoSubscriber::default())
            .expect("the first global subscriber");
    }
    let config = regia_core::log::LogConfig {
        filter: "info".into(),
        file_dir: Some(dir.join("logs")),
        panic_hook: false,
        ..Default::default()
    };
    let _log = regia_core::log::init(config).expect("logging starts");
    tracing::info!(target: "log_flush_on_exit", "{}", marker(&mode));
    match mode.as_str() {
        // The guard drops here and the harness returns from `main`.
        "return" | "foreign" => {}
        "process_exit" => std::process::exit(0),
        "flushed_process_exit" => {
            regia_core::log::flush();
            std::process::exit(0)
        }
        "fast_exit" => {
            let mut app = App::new();
            // No deadline: the flush, not the watchdog, ends this child.
            app.insert_resource(FastExitSettings {
                hard_deadline: None,
                ..FastExitSettings::default()
            });
            app.update();
            request_fast_exit(app.world_mut(), 0, "log flush test", 0);
            poll_fast_exit(&mut app);
            panic!("poll_fast_exit returned on its flush frame");
        }
        "headless_fast" => {
            let mut app = App::new();
            app.add_plugins(MinimalPlugins)
                .set_runner(run_headless_with_fast_exit)
                .insert_resource(FastExitSettings {
                    hard_deadline: None,
                    ..FastExitSettings::default()
                })
                .add_systems(Update, |world: &mut World, mut frames: Local<u32>| {
                    *frames += 1;
                    // An agent's `quit.request { mode: "fast" }` on the third frame: one frame of
                    // delay so its reply can leave.
                    if *frames == 3 && !fast_exit_requested(world) {
                        request_fast_exit(world, 0, "headless test", 1);
                    }
                    assert!(*frames < 1000, "the fast exit never ended the process");
                });
            let exit = app.run();
            panic!("the headless runner returned {exit:?} instead of ending the process");
        }
        "watchdog" => {
            let _watchdog = arm_exit_watchdog(Duration::ZERO, WATCHDOG_CODE);
            // A quit stuck in a driver: blocks until the watchdog ends the process.
            let (_keep, stuck) = std::sync::mpsc::channel::<()>();
            let _ = stuck.recv();
            panic!("the watchdog did not end the process");
        }
        "zero_code_deadline" => {
            // The flush job outlives the hard deadline, whose code the host left at 0.
            let mut app = App::new();
            app.insert_resource(FastExitSettings {
                flush_budget: std::time::Duration::from_secs(60),
                hard_deadline: Some(std::time::Duration::ZERO),
                deadline_exit_code: 0,
            });
            let mut hooks = regia_platform::ExitHooks::default();
            hooks.add_flush("hung", |_| {
                Some(Box::new(|| {
                    let (_keep, stuck) = std::sync::mpsc::channel::<()>();
                    let _ = stuck.recv();
                }))
            });
            app.insert_resource(hooks);
            app.update();
            request_fast_exit(app.world_mut(), 0, "zero code test", 0);
            poll_fast_exit(&mut app);
            panic!("the hard deadline did not end the process");
        }
        "zero_code_watchdog" => {
            // A teardown stuck in a destructor, under a watchdog whose code the host left at 0.
            #[derive(Resource)]
            struct Stuck;
            impl Drop for Stuck {
                fn drop(&mut self) {
                    let (_keep, stuck) = std::sync::mpsc::channel::<()>();
                    let _ = stuck.recv();
                }
            }
            let mut app = App::new();
            app.insert_resource(regia_platform::CleanExitSettings {
                watchdog: Some(std::time::Duration::ZERO),
                watchdog_exit_code: 0,
                ..regia_platform::CleanExitSettings::default()
            });
            app.insert_resource(Stuck);
            app.update();
            let _ = regia_platform::run_clean_exit(&mut app, &[]);
            panic!("the watchdog did not end the process");
        }
        other => panic!("unknown child mode {other}"),
    }
}

/// Runs `mode` in a child and returns its output and session log; the directory is removed.
fn run_mode(mode: &str) -> (Output, String) {
    let dir = unique_temp_dir(&format!("log-flush-{mode}"));
    let out = run_child(mode, &dir);
    let log = session_log(&dir);
    let _ = std::fs::remove_dir_all(&dir);
    (out, log)
}

#[test]
fn returning_from_main_keeps_the_log() {
    let (out, log) = run_mode("return");
    assert!(out.status.success(), "{}", text(&out));
    assert!(
        log.contains(&marker("return")),
        "log file:\n{log}\n{}",
        text(&out)
    );
}

#[test]
fn process_exit_keeps_the_log() {
    let (out, log) = run_mode("process_exit");
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    assert!(
        log.contains(&marker("process_exit")),
        "std::process::exit lost the session log's tail; log file:\n{log}\n{}",
        text(&out)
    );
}

#[test]
fn flushed_process_exit_keeps_stderr_too() {
    let (out, log) = run_mode("flushed_process_exit");
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    let want = marker("flushed_process_exit");
    assert!(log.contains(&want), "log file:\n{log}\n{}", text(&out));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains(&want),
        "regia_core::log::flush() did not drain the console queue: {}",
        text(&out)
    );
}

#[test]
fn fast_exit_keeps_the_log_and_its_summary() {
    let (out, log) = run_mode("fast_exit");
    assert_eq!(out.status.code(), Some(0), "the request's code: {}", text(&out));
    for want in [marker("fast_exit").as_str(), "regia fast exit: code=0"] {
        assert!(
            log.contains(want),
            "the fast exit lost {want:?} from the session log; log file:\n{log}\n{}",
            text(&out)
        );
        assert!(
            String::from_utf8_lossy(&out.stderr).contains(want),
            "the fast exit lost {want:?} from stderr: {}",
            text(&out)
        );
    }
}

#[test]
fn a_headless_runner_ends_a_fast_exit_the_fast_way() {
    let (out, log) = run_mode("headless_fast");
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("regia fast exit: code=0 reason=\"headless test\""),
        "no fast-exit summary on stdout: {}",
        text(&out)
    );
    for want in [marker("headless_fast").as_str(), "regia fast exit: code=0"] {
        assert!(log.contains(want), "log file:\n{log}\n{}", text(&out));
    }
}

#[test]
fn exit_watchdog_keeps_the_log() {
    let (out, log) = run_mode("watchdog");
    assert_eq!(out.status.code(), Some(WATCHDOG_CODE), "{}", text(&out));
    let want = marker("watchdog");
    assert!(
        log.contains(&want),
        "the exit watchdog lost the session log's tail; log file:\n{log}\n{}",
        text(&out)
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains(&want),
        "the exit watchdog did not drain the console queue: {}",
        text(&out)
    );
}

#[test]
fn a_foreign_subscriber_is_named_in_the_log_file() {
    let (out, log) = run_mode("foreign");
    assert!(out.status.success(), "{}", text(&out));
    assert!(
        log.contains("another tracing subscriber"),
        "an empty session log does not say why; log file:\n{log}\n{}",
        text(&out)
    );
}

/// ADR-11044: a deadline that cuts an exit short never reports success, also when the host set its
/// code to 0.
#[test]
fn a_zero_deadline_code_still_reports_failure() {
    for mode in ["zero_code_deadline", "zero_code_watchdog"] {
        let (out, _) = run_mode(mode);
        assert_eq!(
            out.status.code(),
            Some(regia_platform::FAST_EXIT_DEADLINE_CODE),
            "{mode}: {}",
            text(&out)
        );
    }
}
