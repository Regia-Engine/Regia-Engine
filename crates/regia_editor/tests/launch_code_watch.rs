// SPDX-License-Identifier: MPL-2.0
//! Launched-game IDE code watch, coalesced follow-up reload, structured failure diagnostics, and
//! `editor.launch_code_watch` agent surface (COD-01, PIE-01, spec 20 § 7.1, ADR-14453).
//!
//! Uses self-contained fake `cargo` and fake game shell scripts in unique temp directories (the
//! same harness pattern as `tests/editor_launch.rs`), deterministic `Instant` steps for debounce,
//! and condition-variable waits for worker completion (no wall-clock assertions, no sleeps as sync).
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use regia_core::log::ring::{self, LogQuery};
use regia_ecs::prelude::*;
use regia_editor::launch::{CodeReloadPhase, LaunchTools, Launcher, SdkSource};
use regia_editor::launch_code_watch::{
    CodeReloadDiagnostic, LaunchCodeWatch, is_watched_code_path, parse_cargo_diagnostics,
    pump_launch_code_watch_at,
};
use serde_json::{Value, json};

/// Hang guard for worker waits (never a wall-clock performance assertion).
const HANG_GUARD: Duration = Duration::from_secs(120);

fn logging() -> bool {
    static INSTALLED: OnceLock<bool> = OnceLock::new();
    *INSTALLED.get_or_init(|| regia_core::log::init(regia_core::log::LogConfig::default()).is_ok())
}

fn call(world: &mut World, method: &str, params: Value) -> Result<Value, regia_agent::protocol::RpcError> {
    let (_, handler) = regia_editor::agent_ext::all_methods()
        .into_iter()
        .find(|(schema, _)| schema.name == method)
        .unwrap_or_else(|| panic!("{method} is installed"));
    handler(world, &params)
}

fn code(err: &regia_agent::protocol::RpcError) -> String {
    err.data
        .as_ref()
        .and_then(|d| d.get("code"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

fn write_script(path: &Path, body: &str) {
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, format!("#!/bin/sh\n{body}")).expect("write script");
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    std::fs::rename(&tmp, path).expect("publish script");
}

fn make_project(root: &Path) -> PathBuf {
    let project = root.join("project");
    std::fs::create_dir_all(project.join("assets")).expect("assets");
    std::fs::create_dir_all(project.join("launcher/src")).expect("launcher/src");
    std::fs::write(
        project.join("Regia.toml"),
        "[project]\nname = \"WatchTest\"\nid = \"dev.regia.watchtest\"\nversion = \"0.1.0\"\n",
    )
    .expect("Regia.toml");
    std::fs::write(
        project.join("launcher/Cargo.toml"),
        "[package]\nname = \"watch-launcher\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .expect("Cargo.toml");
    std::fs::write(project.join("launcher/src/main.rs"), "fn main() {}\n").expect("main.rs");
    project
}

/// Writes fake `cargo` and `fake-game` scripts.
///
/// - When `<root>/cargo-json-fail` exists, fake `cargo` emits a real cargo JSON `compiler-message`
///   error on stdout plus a rendered stderr line and exits 101.
/// - When `<root>/hold-cargo` exists, fake `cargo` writes `<root>/cargo-holding` and polls until
///   `<root>/hold-cargo` is removed so tests can deterministically queue mid-build edits.
fn make_fakes(root: &Path) -> PathBuf {
    let bin = root.join("bin");
    std::fs::create_dir_all(&bin).expect("bin");
    let game = bin.join("fake-game");
    let game_str = game.display().to_string();
    let root_str = root.display().to_string();

    write_script(
        &game,
        &format!(
            r#"echo $$ > "{root_str}/game.pid"
echo "game started $$"
while true; do sleep 1; done
"#
        ),
    );

    write_script(
        &bin.join("cargo"),
        &format!(
            r#"echo "cargo $*" >> "{root_str}/cargo.log"
if [ -e "{root_str}/hold-cargo" ]; then
  echo $$ > "{root_str}/cargo-holding"
  echo "cargo holding" >&2
  while [ -e "{root_str}/hold-cargo" ]; do sleep 0.05; done
fi
if [ -e "{root_str}/cargo-json-fail" ]; then
  printf '%s\n' '{{"reason":"compiler-message","package_id":"path+file:///p#watch-launcher@0.1.0","message":{{"rendered":"error[E0308]: mismatched types\n --> launcher/src/main.rs:7:12\n","message":"mismatched types","code":{{"code":"E0308","explanation":null}},"level":"error","spans":[{{"file_name":"launcher/src/main.rs","line_start":7,"line_end":7,"column_start":12,"column_end":17,"is_primary":true}}]}}}}'
  printf '%s\n' 'error[E0308]: mismatched types' >&2
  printf '%s\n' ' --> launcher/src/main.rs:7:12' >&2
  exit 101
fi
printf '{{"reason":"compiler-artifact","package_id":"path+file:///p#watch-launcher@0.1.0","target":{{"kind":["bin"],"name":"watch-launcher"}},"executable":"{game_str}"}}\n'
printf '{{"reason":"build-finished","success":true}}\n'
"#
        ),
    );
    bin
}

fn editor_world(project: &Path, bin: &Path) -> World {
    let mut world = World::new();
    world.insert_resource(regia_editor::agent_ext::EditorProject {
        root: Some(project.to_path_buf()),
    });
    let mut path = bin.as_os_str().to_os_string();
    if let Some(rest) = std::env::var_os("PATH") {
        path.push(":");
        path.push(rest);
    }
    let mut launcher = Launcher::default();
    launcher.tools = LaunchTools {
        path_env: Some(path),
        sdk: SdkSource::None,
        stop_before_rebuild: Some(false),
        ..LaunchTools::default()
    };
    world.insert_resource(launcher);
    world
}

fn wait_running(world: &World) -> u32 {
    let ok = world.resource::<Launcher>().wait_for(
        |s| s.state == regia_editor::launch::LaunchState::Running && s.pid.is_some(),
        HANG_GUARD,
    );
    assert!(ok, "launch never reached Running");
    world
        .resource::<Launcher>()
        .status()
        .and_then(|s| s.pid)
        .expect("running pid")
}

fn wait_reload(
    world: &World,
    pred: impl Fn(&regia_editor::launch::CodeReloadStatus) -> bool,
) -> regia_editor::launch::CodeReloadStatus {
    let ok = world.resource::<Launcher>().wait_for(
        |s| s.code_reload.phase == CodeReloadPhase::Idle && pred(&s.code_reload),
        HANG_GUARD,
    );
    assert!(ok, "code reload never reached expected idle state");
    world.resource::<Launcher>().status().expect("status").code_reload
}

/// Path filter accepts Rust source and Cargo manifests and rejects build artifacts, VCS metadata,
/// project state directories, assets, and editor backup files.
#[test]
fn cod01_watched_code_path_filters_rust_and_manifests_only() {
    let root = Path::new("/tmp/regia-proj");
    assert!(is_watched_code_path(root, &root.join("launcher/src/main.rs")));
    assert!(is_watched_code_path(root, &root.join("game/src/player.rs")));
    assert!(is_watched_code_path(root, &root.join("Cargo.toml")));
    assert!(is_watched_code_path(root, &root.join("game/Cargo.toml")));

    assert!(!is_watched_code_path(root, &root.join("target/debug/main.rs")));
    assert!(!is_watched_code_path(
        root,
        &root.join(".git/hooks/pre-commit.rs")
    ));
    assert!(!is_watched_code_path(root, &root.join(".regia/hot/foo.rs")));
    assert!(!is_watched_code_path(
        root,
        &root.join("assets/levels/main.level.ron")
    ));
    assert!(!is_watched_code_path(root, &root.join("launcher/src/main.rs~")));
    assert!(!is_watched_code_path(root, &root.join("launcher/src/.#main.rs")));
    assert!(!is_watched_code_path(
        root,
        &root.join("launcher/src/main.rs.tmp")
    ));
}

/// Cargo JSON `compiler-message` records parse into structured diagnostics whose log line parses
/// as a clickable IDE file:line:col link, and plain stderr falls back cleanly.
#[test]
fn cod01_cargo_diagnostics_parse_json_and_produce_clickable_log_links() {
    let stdout = r#"{"reason":"compiler-message","message":{"message":"mismatched types","code":{"code":"E0308"},"level":"error","spans":[{"file_name":"launcher/src/main.rs","line_start":7,"column_start":12,"is_primary":true}]}}
{"reason":"compiler-message","message":{"message":"unused variable: `x`","code":{"code":"unused_variables"},"level":"warning","spans":[{"file_name":"launcher/src/main.rs","line_start":3,"column_start":9,"is_primary":true}]}}"#;
    let diags = parse_cargo_diagnostics(stdout, &[]);
    assert_eq!(diags.len(), 2, "{diags:?}");
    assert_eq!(
        diags[0],
        CodeReloadDiagnostic {
            level: "error".to_owned(),
            code: Some("E0308".to_owned()),
            message: "mismatched types".to_owned(),
            file: Some("launcher/src/main.rs".to_owned()),
            line: Some(7),
            column: Some(12),
        }
    );
    let line = diags[0].format_log_line();
    assert!(line.contains("launcher/src/main.rs:7:12"), "{line}");
    let links = regia_editor::log_links::parse_links(&line);
    assert!(
        !links.is_empty(),
        "formatted diagnostic must contain a clickable file:line:col link: {line}"
    );

    let fallback = parse_cargo_diagnostics(
        "",
        &[
            "error: could not compile `watch-launcher`".to_owned(),
            " --> launcher/src/main.rs:14:5".to_owned(),
        ],
    );
    assert!(!fallback.is_empty(), "stderr fallback should capture error lines");
    assert_eq!(fallback[0].level, "error");
}

/// COD-01 end-to-end: enabling `editor.launch_code_watch`, saving code in the IDE (debounced),
/// hitting a build failure (logged at ERROR level with clickable links & structured diagnostics
/// while keeping the running game alive), fixing and saving again (triggering reload), plus
/// mid-reload coalescing (`reload_owed`) and IDE `.regia/launch/reload-trigger` file support.
#[test]
fn cod01_ide_save_reloads_launched_game_logs_failures_and_coalesces_busy_edits() {
    let _log = logging();
    let root = regia_test_utils::unique_temp_dir("cod01-ide-watch");
    let project = make_project(&root);
    let bin = make_fakes(&root);
    let mut world = editor_world(&project, &bin);

    // Bad params and out-of-range debounce are refused with documented codes.
    let bad_debounce = call(
        &mut world,
        "editor.launch_code_watch",
        json!({ "debounce_ms": 999_999 }),
    )
    .expect_err("debounce over max");
    assert_eq!(code(&bad_debounce), "launch_watch_bad_debounce");
    let bad_type = call(
        &mut world,
        "editor.launch_code_watch",
        json!({ "enabled": "yes" }),
    )
    .expect_err("non-bool enabled");
    assert_eq!(code(&bad_type), "launch_watch_bad_params");

    // Launch standalone game.
    call(&mut world, "editor.launch", json!({ "target": "standalone" })).expect("launch");
    let pid1 = wait_running(&world);

    // Enable launched-game code watch through the agent method.
    let state = call(
        &mut world,
        "editor.launch_code_watch",
        json!({ "enabled": true, "debounce_ms": 500 }),
    )
    .expect("enable watch");
    assert_eq!(state["enabled"], true, "{state:#}");
    assert_eq!(state["watching"], true, "{state:#}");
    assert_eq!(state["debounce_ms"], 500, "{state:#}");
    assert_eq!(state["triggered_reloads"], 0, "{state:#}");

    // 1. Simulate IDE save of a `.rs` file -> debounces for 500 ms -> triggers reload.
    let t0 = Instant::now();
    {
        let mut watch = world.resource_mut::<LaunchCodeWatch>();
        assert!(watch.note_source_change(&project.join("launcher/src/main.rs"), t0));
    }
    assert!(
        !pump_launch_code_watch_at(&mut world, t0 + Duration::from_millis(499)),
        "must not reload before debounce quiet period"
    );
    assert!(
        pump_launch_code_watch_at(&mut world, t0 + Duration::from_millis(500)),
        "must queue reload once debounce quiet period elapses"
    );
    let after_first = wait_reload(&world, |r| r.reloads == 1);
    assert_eq!(after_first.failed, 0);
    assert!(after_first.error.is_none());
    let pid2 = world
        .resource::<Launcher>()
        .status()
        .and_then(|s| s.pid)
        .expect("pid2");
    assert_ne!(pid2, pid1, "reloaded game should have a new process");

    // 2. Simulate IDE save with a compile error -> old game stays alive, failure logged at ERROR
    //    level in the ring with clickable file:line:col and structured diagnostics on status.
    std::fs::write(root.join("cargo-json-fail"), b"").expect("cargo-json-fail");
    let t1 = t0 + Duration::from_secs(2);
    {
        let mut watch = world.resource_mut::<LaunchCodeWatch>();
        assert!(watch.note_source_change(&project.join("launcher/src/main.rs"), t1));
    }
    assert!(pump_launch_code_watch_at(
        &mut world,
        t1 + Duration::from_millis(500)
    ));
    let after_fail = wait_reload(&world, |r| r.failed == 1);
    assert_eq!(after_fail.reloads, 1);
    assert!(after_fail.error.is_some());
    assert!(
        after_fail
            .diagnostics
            .iter()
            .any(|d| d.code.as_deref() == Some("E0308")
                && d.file.as_deref() == Some("launcher/src/main.rs")
                && d.line == Some(7)),
        "expected structured E0308 diagnostic, got {:?}",
        after_fail.diagnostics
    );
    let status = call(&mut world, "editor.launch_status", json!({})).expect("launch_status");
    assert_eq!(
        status["pid"], pid2,
        "failed build must keep the previous game running"
    );
    assert_eq!(status["code_reload"]["diagnostics"][0]["code"], "E0308");
    let (err_entries, _) = ring::recent(&LogQuery {
        min_level: Some(tracing::Level::ERROR),
        target: Some(regia_editor::launch::LOG_TARGET.to_owned()),
        contains: Some("launcher/src/main.rs:7:12".to_owned()),
        ..LogQuery::default()
    });
    assert!(
        !err_entries.is_empty(),
        "compiler failure must be logged at ERROR level with file:line:col"
    );
    std::fs::remove_file(root.join("cargo-json-fail")).expect("clear fail");

    // 3. Mid-reload IDE save sets `reload_owed` and automatically fires one follow-up reload once
    //    the in-flight reload finishes.
    std::fs::write(root.join("hold-cargo"), b"").expect("hold-cargo");
    let trigger = LaunchCodeWatch::trigger_path(&project);
    std::fs::create_dir_all(trigger.parent().expect("parent")).expect("trigger dir");
    std::fs::write(&trigger, b"").expect("write trigger");
    let t2 = t1 + Duration::from_secs(2);
    assert!(
        pump_launch_code_watch_at(&mut world, t2),
        "trigger file should queue reload immediately"
    );
    assert!(!trigger.exists(), "trigger file must be consumed");

    // Wait on the launcher condvar until cargo has logged that it is holding inside the build step.
    assert!(
        world
            .resource::<Launcher>()
            .wait_for(|s| s.tail_contains("cargo holding"), HANG_GUARD),
        "cargo never reached hold"
    );

    // Save another edit while reload #2 is in progress -> must set reload_owed.
    let t3 = t2 + Duration::from_secs(1);
    {
        let mut watch = world.resource_mut::<LaunchCodeWatch>();
        assert!(watch.note_source_change(&project.join("launcher/src/main.rs"), t3));
    }
    assert!(
        !pump_launch_code_watch_at(&mut world, t3 + Duration::from_millis(500)),
        "busy reload should defer rather than fail"
    );
    let mid_watch = call(&mut world, "editor.launch_code_watch", json!({})).expect("watch status");
    assert_eq!(mid_watch["reload_owed"], true, "{mid_watch:#}");

    // Release cargo so reload #2 completes, then pump to dispatch the owed reload #3.
    std::fs::remove_file(root.join("hold-cargo")).expect("release cargo");
    let after_second = wait_reload(&world, |r| r.reloads == 2);
    assert_eq!(after_second.reloads, 2);
    assert!(
        pump_launch_code_watch_at(&mut world, t3 + Duration::from_secs(2)),
        "owed reload must dispatch as soon as phase returns to idle"
    );
    let after_third = wait_reload(&world, |r| r.reloads == 3);
    assert_eq!(after_third.reloads, 3);
    let end_watch = call(&mut world, "editor.launch_code_watch", json!({})).expect("watch status");
    assert_eq!(end_watch["reload_owed"], false, "{end_watch:#}");
    assert_eq!(end_watch["triggered_reloads"], 4, "{end_watch:#}");

    assert!(regia_editor::launch::stop(&mut world));
    drop(world);
    std::fs::remove_dir_all(&root).expect("cleanup");
}

/// Stopping a launched game detaches the watcher and clears pending changes so stale edits never
/// fire on a future launch.
#[test]
fn cod01_stopping_launch_drops_watcher_and_clears_pending_state() {
    let root = regia_test_utils::unique_temp_dir("cod01-stop-clears");
    let project = make_project(&root);
    let bin = make_fakes(&root);
    let mut world = editor_world(&project, &bin);

    call(&mut world, "editor.launch", json!({ "target": "standalone" })).expect("launch");
    let _pid = wait_running(&world);
    let enabled = call(
        &mut world,
        "editor.launch_code_watch",
        json!({ "enabled": true, "debounce_ms": 500 }),
    )
    .expect("enable");
    assert_eq!(enabled["watching"], true, "{enabled:#}");

    let t0 = Instant::now();
    {
        let mut watch = world.resource_mut::<LaunchCodeWatch>();
        assert!(watch.note_source_change(&project.join("launcher/src/main.rs"), t0));
    }

    assert!(regia_editor::launch::stop(&mut world));
    assert!(!pump_launch_code_watch_at(
        &mut world,
        t0 + Duration::from_secs(1)
    ));
    let after_stop = call(&mut world, "editor.launch_code_watch", json!({})).expect("status");
    assert_eq!(after_stop["watching"], false, "{after_stop:#}");
    assert_eq!(after_stop["pending_changes"], 0, "{after_stop:#}");
    assert_eq!(after_stop["reload_owed"], false, "{after_stop:#}");
    assert_eq!(after_stop["triggered_reloads"], 0, "{after_stop:#}");

    drop(world);
    std::fs::remove_dir_all(&root).expect("cleanup");
}

/// A trigger file that cannot be removed (its folder is read-only) queues one reload, not one
/// per frame: polling stops and `watch_error` says why.
#[test]
fn cod01_trigger_file_that_cannot_be_removed_reloads_once() {
    let root = regia_test_utils::unique_temp_dir("cod01-stuck-trigger");
    let project = make_project(&root);
    let bin = make_fakes(&root);
    let mut world = editor_world(&project, &bin);

    call(&mut world, "editor.launch", json!({ "target": "standalone" })).expect("launch");
    let _pid = wait_running(&world);
    call(
        &mut world,
        "editor.launch_code_watch",
        json!({ "enabled": true, "debounce_ms": 500 }),
    )
    .expect("enable");

    let trigger = LaunchCodeWatch::trigger_path(&project);
    let dir = trigger.parent().expect("trigger dir").to_path_buf();
    std::fs::create_dir_all(&dir).expect("trigger dir");
    std::fs::write(&trigger, b"").expect("write trigger");
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).expect("chmod");
    if std::fs::remove_file(&trigger).is_ok() {
        // Running as root: a read-only folder does not stop removal, so there is nothing to test.
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        assert!(regia_editor::launch::stop(&mut world));
        drop(world);
        std::fs::remove_dir_all(&root).expect("cleanup");
        return;
    }

    let t0 = Instant::now();
    assert!(
        pump_launch_code_watch_at(&mut world, t0),
        "the trigger queues a reload"
    );
    wait_reload(&world, |r| r.reloads == 1);
    for frame in 1..=5u64 {
        assert!(
            !pump_launch_code_watch_at(&mut world, t0 + Duration::from_millis(16 * frame)),
            "a trigger that cannot be consumed must not queue a reload every frame"
        );
    }
    let state = call(&mut world, "editor.launch_code_watch", json!({})).expect("status");
    assert_eq!(state["triggered_reloads"], 1, "{state:#}");
    assert_eq!(state["watch_trigger"], false, "{state:#}");
    assert!(
        state["watch_error"]
            .as_str()
            .is_some_and(|e| e.contains("reload-trigger")),
        "{state:#}"
    );

    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    assert!(regia_editor::launch::stop(&mut world));
    drop(world);
    std::fs::remove_dir_all(&root).expect("cleanup");
}

/// Rule 8 contract: `editor.launch_code_watch` requires `Permission::Build`, is mutating, and
/// every error code in `launch_code_watch::codes::ALL` is documented on `book/agents/editor-launch.md`.
#[test]
fn cod01_agent_schema_and_book_document_all_codes() {
    let (schema, _) = regia_editor::agent_ext::all_methods()
        .into_iter()
        .find(|(s, _)| s.name == "editor.launch_code_watch")
        .expect("editor.launch_code_watch registered");
    assert!(schema.mutating);
    assert_eq!(schema.permission, regia_agent::schema::Permission::Build);

    let book_path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../book/agents/editor-launch.md");
    let book = std::fs::read_to_string(&book_path).expect("read book/agents/editor-launch.md");
    assert!(
        book.contains("editor.launch_code_watch"),
        "book page must name editor.launch_code_watch"
    );
    for param in schema.params {
        assert!(
            book.contains(param.name),
            "book page must document parameter {}",
            param.name
        );
    }
    for code in regia_editor::launch_code_watch::codes::ALL {
        assert!(book.contains(code), "book page must document error code {code}");
    }
}

/// Completed and failed launched-game code reloads each post exactly once to the editor
/// notification center (`source: "launch"`), and the launch bar renders a clickable diagnostic
/// error badge whose activation opens the first failing `file:line:col` via `log_links`.
#[test]
fn cod01_notifications_post_once_per_reload_outcome_and_launch_bar_shows_error_badge() {
    let _log = logging();
    let root = regia_test_utils::unique_temp_dir("cod01-notify-badge");
    let project = make_project(&root);
    let bin = make_fakes(&root);
    let mut world = editor_world(&project, &bin);

    // Install a fake code editor command so clicking the diagnostic badge spawns it cleanly
    // without opening an external GUI editor.
    let fake_editor = bin.join("fake-editor");
    write_script(&fake_editor, "exit 0\n");
    let mut prefs = regia_editor::editor_prefs::EditorPreferences::default();
    prefs
        .set(
            regia_editor::log_links::CODE_EDITOR_PREF,
            &regia_editor::editor_prefs::PrefValue::Text(format!(
                "{} {{file}} {{line}} {{col}}",
                fake_editor.display()
            )),
        )
        .expect("set fake code editor");
    world.insert_resource(prefs);

    call(&mut world, "editor.launch", json!({ "target": "standalone" })).expect("launch");
    let _pid = wait_running(&world);
    call(
        &mut world,
        "editor.launch_code_watch",
        json!({ "enabled": true, "debounce_ms": 0 }),
    )
    .expect("enable");

    // 1. Trigger a failing build -> posts one Error notification and renders the clickable badge.
    std::fs::write(root.join("cargo-json-fail"), b"").expect("fail flag");
    let t0 = Instant::now();
    {
        let mut watch = world.resource_mut::<LaunchCodeWatch>();
        assert!(watch.note_source_change(&project.join("launcher/src/main.rs"), t0));
    }
    assert!(pump_launch_code_watch_at(&mut world, t0));
    wait_reload(&world, |r| r.failed == 1);

    regia_editor::notifications::adopt_panel_toasts(&mut world);
    regia_editor::notifications::adopt_panel_toasts(&mut world);
    {
        let center = world.resource::<regia_editor::notifications::Notifications>();
        let launch_notes: Vec<_> = center.history().filter(|n| n.source == "launch").collect();
        assert_eq!(
            launch_notes.len(),
            1,
            "failed reload must post exactly once: {launch_notes:?}"
        );
        assert_eq!(
            launch_notes[0].level,
            regia_editor::notifications::NotificationLevel::Error
        );
        assert!(
            launch_notes[0].text.contains("launcher/src/main.rs:7:12"),
            "error notification should carry the first diagnostic: {}",
            launch_notes[0].text
        );
    }

    // Draw the launch bar: verify the diagnostic badge is visible, accessible, and clicking via
    // keyboard opens `launcher/src/main.rs:7:12` in our fake code editor.
    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    let run_bar = |world: &mut World, events: Vec<egui::Event>| {
        let raw = egui::RawInput {
            events,
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1600.0, 200.0),
            )),
            ..Default::default()
        };
        let mut out = ctx.run_ui(raw, |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                regia_editor::launch::launch_bar(ui, world);
            });
        });
        out.textures_delta.clear();
        let texts: Vec<String> = out
            .shapes
            .iter()
            .filter_map(|s| match &s.shape {
                egui::Shape::Text(t) => Some(t.galley.text().to_owned()),
                _ => None,
            })
            .collect();
        (out.platform_output.accesskit_update.expect("accesskit"), texts)
    };
    let (update, texts) = run_bar(&mut world, vec![]);
    assert!(
        texts.iter().any(|t| t.contains("Code reload failed (1)")),
        "launch bar should render diagnostic error badge: {texts:?}"
    );
    let unnamed = regia_editor::a11y_audit::unnamed_widgets(&update);
    assert!(
        unnamed.is_empty(),
        "launch bar with error badge must have no unnamed widgets: {unnamed:?} names={:?}",
        regia_editor::a11y_audit::widget_names(&update)
    );

    // Tab to the error badge button and press Enter to open the first failing diagnostic.
    let mut reached = false;
    for _ in 0..30 {
        run_bar(
            &mut world,
            vec![egui::Event::Key {
                key: egui::Key::Tab,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        let (u, _) = run_bar(&mut world, vec![]);
        let label = u
            .nodes
            .iter()
            .find(|(id, _)| *id == u.focus)
            .and_then(|(_, n)| n.label());
        if label.is_some_and(|l| l.contains("Code reload failed (1)")) {
            reached = true;
            break;
        }
    }
    assert!(reached, "Tab must reach the diagnostic error badge button");
    run_bar(
        &mut world,
        vec![egui::Event::Key {
            key: egui::Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }],
    );
    let (_, after_open_texts) = run_bar(&mut world, vec![]);
    assert!(
        after_open_texts
            .iter()
            .any(|t| t.contains("Opened") && t.contains("launcher/src/main.rs")),
        "badge click must open first diagnostic through log_links: {after_open_texts:?}"
    );

    // 2. Fix the build and trigger a clean reload -> posts one Info notification (and badge clears).
    std::fs::remove_file(root.join("cargo-json-fail")).expect("clear fail");
    let t1 = t0 + Duration::from_secs(1);
    {
        let mut watch = world.resource_mut::<LaunchCodeWatch>();
        assert!(watch.note_source_change(&project.join("launcher/src/main.rs"), t1));
    }
    assert!(pump_launch_code_watch_at(&mut world, t1));
    wait_reload(&world, |r| r.reloads == 1);

    regia_editor::notifications::adopt_panel_toasts(&mut world);
    regia_editor::notifications::adopt_panel_toasts(&mut world);
    {
        let center = world.resource::<regia_editor::notifications::Notifications>();
        let launch_notes: Vec<_> = center.history().filter(|n| n.source == "launch").collect();
        assert_eq!(
            launch_notes.len(),
            2,
            "clean reload must post one Info notification after the Error: {launch_notes:?}"
        );
        assert_eq!(
            launch_notes[0].level,
            regia_editor::notifications::NotificationLevel::Info
        );
    }

    let (_, after_texts) = run_bar(&mut world, vec![]);
    assert!(
        !after_texts.iter().any(|t| t.contains("Code reload failed")),
        "error badge must clear after a clean reload: {after_texts:?}"
    );

    assert!(regia_editor::launch::stop(&mut world));
    drop(world);
    std::fs::remove_dir_all(&root).expect("cleanup");
}
