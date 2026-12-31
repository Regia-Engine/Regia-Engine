// SPDX-License-Identifier: MPL-2.0
//! The real `regia-editor --headless` process (ADR-2412): it starts on a fixture project with no
//! window and no GPU device, prints its ready line once the agent server listens, answers agent
//! calls (open a level, a query, an edit, a save, the generators), and ends with status 0 on
//! `agent.shutdown` (and SIGTERM on Unix) with the dirty level saved.
//!
//! Every wait is on a line from the editor's stdout or on the process, bounded by `HANG_BOUND`
//! (a bound on a hang, not on speed): no sleeps, no polling of files.

use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::Duration;

use regia_agent::client::{Client, ClientError};
use regia_test_utils::process::{Running, wait_within};
use regia_test_utils::unique_temp_dir;
use serde_json::{Value, json};

#[path = "headless_editor/autosave_acceptance.rs"]
mod autosave_acceptance;
#[path = "headless_editor/camera_roll_acceptance.rs"]
mod camera_roll_acceptance;
#[path = "headless_editor/designer_acceptance.rs"]
mod designer_acceptance;
#[path = "headless_editor/gpu_loss_recovery.rs"]
mod gpu_loss_recovery;
#[path = "headless_editor/matgraph_ki_acceptance.rs"]
mod matgraph_ki_acceptance;
#[path = "headless_editor/path_shot_acceptance.rs"]
mod path_shot_acceptance;
#[path = "headless_editor/render_job_setup_acceptance.rs"]
mod render_job_setup_acceptance;
#[path = "headless_editor/render_out_acceptance.rs"]
mod render_out_acceptance;
#[path = "headless_editor/tools_acceptance.rs"]
mod tools_acceptance;
#[path = "headless_editor/viewport_ops_acceptance.rs"]
mod viewport_ops_acceptance;

/// The longest wait for an editor that stopped making progress (a loaded gate is slow).
const HANG_BOUND: Duration = Duration::from_secs(600);
/// The engine's GPU request variables (`regia_render::gpu_select`), without their prefix.
const GPU_REQUEST_ENV: [&str; 5] = ["GPU_UUID", "GPU_PCI", "GPU_INDEX", "GPU_NAME", "GPU_STRICT"];

const GROUND: &str = r#"
format_version = 1

[generator]
kind = "heightfield"
seed = 11
description = "fixture ground"
outputs = ["assets/gen/ground.r16"]

[generator.heightfield]
width = 32
height = 32
"#;

/// A fixture project and the editor's home, removed at the end of the test.
struct Fixture(PathBuf);

impl Fixture {
    fn new(tag: &str) -> Self {
        let dir = unique_temp_dir(tag);
        std::fs::create_dir_all(dir.join("assets/maps")).expect("assets");
        std::fs::create_dir_all(dir.join("generators")).expect("generators");
        std::fs::create_dir_all(dir.join(".regia")).expect(".regia");
        std::fs::write(
            dir.join("Regia.toml"),
            "[project]\nname = \"Headless\"\nid = \"com.example.headless\"\n[agent]\nseat = \"drive\"\n",
        )
        .expect("manifest");
        // `gen.run` / `gen.verify` run project code: the fixture grants `build`.
        std::fs::write(
            dir.join(".regia/agent.toml"),
            "permissions = [\"read\", \"edit_scene\", \"assets\", \"play\", \"build\"]\n",
        )
        .expect("agent.toml");
        std::fs::write(dir.join("generators/ground.toml"), GROUND).expect("generator");
        Self(dir.canonicalize().expect("canonical"))
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.0.join("editor.err")).unwrap_or_default()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A running headless editor and its stdout lines.
struct Editor {
    running: Running,
    lines: Receiver<String>,
}

impl Editor {
    fn start(fixture: &Fixture) -> Self {
        Self::start_with(fixture, &["--no-gpu"], &[])
    }

    fn start_with(fixture: &Fixture, flags: &[&str], env: &[(&str, &str)]) -> Self {
        Self::spawn(fixture, flags, env, Stdio::null())
    }

    /// Starts it with a stdin pipe the test holds.
    fn start_piped(fixture: &Fixture, flags: &[&str]) -> Self {
        Self::spawn(fixture, flags, &[], Stdio::piped())
    }

    fn spawn(fixture: &Fixture, flags: &[&str], env: &[(&str, &str)], stdin: Stdio) -> Self {
        Self::spawn_at(fixture, flags, env, stdin, true)
    }

    fn spawn_at(
        fixture: &Fixture,
        flags: &[&str],
        env: &[(&str, &str)],
        stdin: Stdio,
        explicit: bool,
    ) -> Self {
        let err = std::fs::File::create(fixture.0.join("editor.err")).expect("stderr log");
        // Cross-built test executables can run on a native host with the editor beside them.
        let binary = std::env::var_os("REGIA_EDITOR_TEST_BINARY")
            .unwrap_or_else(|| env!("CARGO_BIN_EXE_regia-editor").into());
        let mut command = Command::new(binary);
        command.arg("--headless").args(flags);
        for (key, value) in env {
            command.env(key, value);
        }
        if env.iter().any(|(key, _)| *key == "VK_LOADER_DRIVERS_SELECT") {
            // The test picks the driver itself: a card request inherited from the runner (the
            // GPU pass pins a card, strictly) names an adapter this loader filter hides.
            for name in GPU_REQUEST_ENV {
                for prefix in ["REGIA_", "FERRITE_"] {
                    command.env_remove(format!("{prefix}{name}"));
                }
            }
            // KI-TD-017 (ADR-12191): the card passes export `REGIA_REQUIRE_ADAPTER=1`, which now
            // also rejects a CPU adapter. This test chose the software driver itself, so an active
            // inherited value becomes `any`: a missing adapter still fails, lavapipe is allowed.
            let mut required = false;
            for prefix in ["REGIA_", "FERRITE_"] {
                let key = format!("{prefix}REQUIRE_ADAPTER");
                required |= std::env::var_os(&key).is_some_and(|v| !v.is_empty() && v != "0");
                command.env_remove(key);
            }
            if required {
                command.env("REGIA_REQUIRE_ADAPTER", "any");
            }
        }
        if explicit {
            command.arg("--project").arg(&fixture.0);
        } else {
            command
                .current_dir(&fixture.0)
                .env_remove("REGIA_PROJECT_DIR")
                .env_remove("FERRITE_PROJECT_DIR");
        }
        let mut child: Child = command
            .env("HOME", &fixture.0)
            .env("XDG_CONFIG_HOME", fixture.0.join("config"))
            .env("XDG_DATA_HOME", fixture.0.join("data"))
            .env("APPDATA", fixture.0.join("appdata"))
            .env_remove("REGIA_AGENT_DIR")
            .env_remove("FERRITE_AGENT_DIR")
            .stdin(stdin)
            .stdout(Stdio::piped())
            .stderr(Stdio::from(err))
            .spawn()
            .expect("start the headless editor");
        let stdout = child.stdout.take().expect("stdout");
        let (tx, lines) = channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        Self {
            running: Running(child),
            lines,
        }
    }

    /// The next stdout line that is a JSON event `event`.
    fn event(&self, event: &str, fixture: &Fixture) -> Value {
        loop {
            let line = self
                .lines
                .recv_timeout(HANG_BOUND)
                .unwrap_or_else(|e| panic!("no `{event}` line ({e}); stderr:\n{}", fixture.log()));
            if let Ok(value) = serde_json::from_str::<Value>(&line)
                && value["event"] == event
            {
                return value;
            }
        }
    }

    fn wait(&mut self) -> ExitStatus {
        wait_within(&mut self.running.0, HANG_BOUND).expect("wait for the editor")
    }
}

fn connect(fixture: &Fixture) -> Client {
    let mut client = Client::connect_project(&fixture.0).expect("connect to the ready editor");
    client.set_read_timeout(Some(HANG_BOUND)).expect("read timeout");
    client
}

fn call(client: &mut Client, method: &str, params: Value) -> Value {
    client
        .call(method, params)
        .unwrap_or_else(|e| panic!("{method}: {e}"))
}

/// IDE files and play preferences are available through the real editor's agent socket.
#[test]
fn edui148_ide_files_and_play_preferences_over_the_live_agent() {
    let fixture = Fixture::new("headless-editor-ide-play-preferences");
    regia_test_utils::write_atomic(
        &fixture.0.join("Cargo.toml"),
        b"[package]\nname = \"fixture_game\"\nversion = \"0.1.0\"\n",
    )
    .expect("game manifest");
    std::fs::create_dir_all(fixture.0.join("src")).expect("game source directory");
    regia_test_utils::write_atomic(&fixture.0.join("src/main.rs"), b"fn main() {}\n").expect("game source");
    let mut editor = Editor::start(&fixture);
    editor.event("ready", &fixture);
    let mut client = connect(&fixture);

    let preview = call(&mut client, "editor.ide_files", json!({ "dry_run": true }));
    assert_eq!(preview["package"], "fixture_game", "{preview}");
    assert_eq!(preview["files"].as_array().map(Vec::len), Some(5), "{preview}");
    assert!(!fixture.0.join(".vscode").exists(), "dry run writes nothing");
    let written = call(&mut client, "editor.ide_files", json!({}));
    assert!(
        written["files"]
            .as_array()
            .expect("file outcomes")
            .iter()
            .all(|file| file["action"] == "created"),
        "{written}"
    );
    let launch: Value =
        serde_json::from_str(&level_text(&fixture, ".vscode/launch.json")).expect("written launch JSON");
    assert_eq!(
        launch["configurations"][0]["cargo"]["filter"]["name"],
        "fixture_game"
    );
    assert!(fixture.0.join(".zed/debug.json").is_file());
    assert!(fixture.0.join(".run/regia-fixture_game.run.xml").is_file());

    call(
        &mut client,
        "editor.play_window_placement",
        json!({ "placement": "centered", "monitor": 1, "on_top": true }),
    );
    let placement = call(&mut client, "editor.play_window_placement", json!({}));
    assert_eq!(placement["placement"], "centered", "{placement}");
    assert_eq!(placement["monitor"], 1, "{placement}");
    assert_eq!(placement["on_top"], true, "{placement}");
    assert_eq!(placement["open"], false, "headless has no window: {placement}");
    call(
        &mut client,
        "editor.play_dock",
        json!({ "tab_on_play": "output_log", "tab_on_stop": "inspector", "clear_log_on_play": true }),
    );
    let dock = call(&mut client, "editor.play_dock", json!({}));
    assert_eq!(dock["tab_on_play"], "output_log", "{dock}");
    assert_eq!(dock["tab_on_stop"], "inspector", "{dock}");
    assert_eq!(dock["clear_log_on_play"], true, "{dock}");

    let out = call(&mut client, "agent.shutdown", json!({ "save": false }));
    assert_eq!(out["exiting"], true, "{out}");
    assert_eq!(editor.wait().code(), Some(0), "stderr:\n{}", fixture.log());
}

fn error_code(result: Result<Value, ClientError>) -> String {
    match result {
        Err(ClientError::Rpc(err)) => err
            .data
            .as_ref()
            .and_then(|d| d.get("code"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        other => panic!("expected an RPC error, got {other:?}"),
    }
}

fn level_text(fixture: &Fixture, rel: &str) -> String {
    std::fs::read_to_string(fixture.0.join(rel)).unwrap_or_else(|e| panic!("{rel}: {e}"))
}

/// Creates `assets/maps/room.level.ron` holding a `Crate` through the protocol and reopens it.
fn make_and_open_room(client: &mut Client) {
    call(
        client,
        "editor.spawn",
        json!({ "name": "Crate", "translation": [1.0, 0.0, 2.0] }),
    );
    let saved = call(
        client,
        "editor.save_level",
        json!({ "path": "assets/maps/room.level.ron" }),
    );
    assert!(saved.to_string().contains("room.level.ron"), "{saved}");
    let opened = call(
        client,
        "editor.open_level",
        json!({ "path": "assets/maps/room.level.ron" }),
    );
    assert_eq!(opened["path"], "assets/maps/room.level.ron");
    assert!(opened["entities"].as_u64().unwrap_or(0) >= 1, "{opened}");
}

#[test]
fn the_headless_editor_answers_agent_calls_and_saves_on_shutdown() {
    let fixture = Fixture::new("headless-editor-shutdown");
    let mut editor = Editor::start(&fixture);
    let ready = editor.event("ready", &fixture);
    assert_eq!(ready["adapter"], Value::Null, "--no-gpu: {ready}");
    assert!(
        ready["url"]
            .as_str()
            .is_some_and(|u| u.starts_with("ws://127.0.0.1:")),
        "{ready}"
    );
    let mut client = connect(&fixture);

    let status = call(&mut client, "editor.headless_status", json!({}));
    assert_eq!(status["headless"], true, "{status}");
    assert_eq!(status["adapter"], Value::Null);
    let hello = call(&mut client, "agent.hello", json!({}));
    assert!(
        hello.to_string().contains("generators"),
        "capabilities name generators: {hello}"
    );

    // A level: create it, save it, open it, query it.
    make_and_open_room(&mut client);
    let found = call(&mut client, "scene.query_entities", json!({ "name": "Crate" }));
    assert!(found.to_string().contains("Crate"), "{found}");
    let status = call(&mut client, "editor.headless_status", json!({}));
    assert_eq!(status["level"], "assets/maps/room.level.ron");
    assert_eq!(status["dirty"], false);

    // A view without an adapter answers editor_headless.
    assert_eq!(
        error_code(client.call("editor.capture_viewport", json!({}))),
        "editor_headless"
    );

    // Generators through the editor.
    let listed = call(&mut client, "gen.list", json!({}));
    assert_eq!(listed["generators"][0]["name"], "ground", "{listed}");
    let ran = call(&mut client, "gen.run", json!({ "name": "ground" }));
    assert_eq!(ran["outputs"][0]["path"], "assets/gen/ground.r16", "{ran}");
    let verified = call(&mut client, "gen.verify", json!({}));
    assert_eq!(verified["ok"], true, "{verified}");

    // An unsaved edit, then shutdown: the level is saved before the process ends.
    call(&mut client, "editor.spawn", json!({ "name": "Barrel" }));
    assert_eq!(
        call(&mut client, "editor.headless_status", json!({}))["dirty"],
        true
    );
    let out = call(&mut client, "agent.shutdown", json!({}));
    assert_eq!(out["exiting"], true, "{out}");
    assert_eq!(out["saved"], json!(["assets/maps/room.level.ron"]), "{out}");
    let exit = editor.event("exit", &fixture);
    assert_eq!(exit["cause"], "agent.shutdown", "{exit}");
    assert_eq!(exit["status"], 0, "{exit}");
    let status = editor.wait();
    assert_eq!(status.code(), Some(0), "{status:?}; stderr:\n{}", fixture.log());
    assert!(!fixture.log().contains("panicked"), "{}", fixture.log());
    let text = level_text(&fixture, "assets/maps/room.level.ron");
    assert!(text.contains("Barrel") && text.contains("Crate"), "{text}");
    assert!(
        !fixture.0.join(".regia/agent/endpoint.json").exists(),
        "the endpoint is removed on exit"
    );
}

#[cfg(unix)]
#[test]
fn sigterm_saves_the_dirty_level_and_exits_cleanly() {
    let fixture = Fixture::new("headless-editor-sigterm");
    let mut editor = Editor::start(&fixture);
    let ready = editor.event("ready", &fixture);
    let mut client = connect(&fixture);
    make_and_open_room(&mut client);
    call(&mut client, "editor.spawn", json!({ "name": "Lamp" }));
    assert_eq!(
        call(&mut client, "editor.headless_status", json!({}))["dirty"],
        true
    );

    let pid = ready["pid"].as_u64().expect("pid").to_string();
    let kill = Command::new("kill")
        .args(["-TERM", &pid])
        .status()
        .expect("run kill");
    assert!(kill.success(), "kill -TERM {pid}");
    let exit = editor.event("exit", &fixture);
    assert_eq!(exit["cause"], "signal", "{exit}");
    assert_eq!(exit["saved"], json!(["assets/maps/room.level.ron"]), "{exit}");
    let status = editor.wait();
    assert_eq!(status.code(), Some(0), "{status:?}; stderr:\n{}", fixture.log());
    let text = level_text(&fixture, "assets/maps/room.level.ron");
    assert!(text.contains("Lamp"), "{text}");
}

#[test]
fn quit_request_autosaves_like_the_windowed_editor() {
    let fixture = Fixture::new("headless-editor-quit");
    let mut editor = Editor::start(&fixture);
    editor.event("ready", &fixture);
    let mut client = connect(&fixture);
    make_and_open_room(&mut client);
    call(&mut client, "editor.spawn", json!({ "name": "Draft" }));
    // The answer may be lost with the connection: the exit line is what counts.
    let _ = client.call("quit.request", json!({}));
    let exit = editor.event("exit", &fixture);
    assert_eq!(exit["cause"], "quit.request", "{exit}");
    assert!(
        exit["autosaved"].is_string(),
        "the dirty level is autosaved: {exit}"
    );
    assert_eq!(editor.wait().code(), Some(0), "stderr:\n{}", fixture.log());
    let text = level_text(&fixture, "assets/maps/room.level.ron");
    assert!(
        !text.contains("Draft"),
        "quit.request does not save over the level: {text}"
    );
}

/// `--headless --project` on a project that needs an upgrade has no dialog to confirm it. The
/// editor must not run on with no project open and end with status 0: it refuses before its ready
/// line, names the reason on stderr, and changes no file.
#[test]
fn an_older_project_ends_the_headless_editor_with_a_nonzero_status() {
    let fixture = Fixture::new("headless-editor-old-project");
    let manifest = "[project]\nname = \"Headless\"\nid = \"com.example.headless\"\nengine = \"0.6\"\n";
    std::fs::write(fixture.0.join("Regia.toml"), manifest).expect("older manifest");
    let mut editor = Editor::start_with(&fixture, &["--no-gpu", "--exit-after-frames", "3"], &[]);
    let status = editor.wait();
    let log = fixture.log();
    assert_ne!(
        status.code(),
        Some(0),
        "an unopened --project must fail; stderr:\n{log}"
    );
    assert!(
        log.contains("upgrade_required"),
        "stderr names the reason:\n{log}"
    );
    assert_eq!(
        std::fs::read_to_string(fixture.0.join("Regia.toml")).expect("manifest"),
        manifest,
        "headless never migrates without a confirmation"
    );
    assert!(
        !fixture.0.join(".regia/agent").exists(),
        "the refused editor leaves neither an endpoint advertisement nor its folder behind"
    );
}

/// The software Vulkan driver's manifest, when this machine has one.
fn lavapipe_icd() -> Option<String> {
    let dir = std::fs::read_dir("/usr/share/vulkan/icd.d").ok()?;
    dir.filter_map(Result::ok)
        .map(|entry| entry.path())
        .find(|path| {
            path.file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with("lvp_icd"))
        })
        .map(|path| path.display().to_string())
}

#[test]
fn views_render_offscreen_on_the_software_adapter() {
    let Some(icd) = lavapipe_icd() else {
        eprintln!("skip: no lavapipe driver manifest in /usr/share/vulkan/icd.d");
        return;
    };
    let fixture = Fixture::new("headless-editor-views");
    let mut editor = Editor::start_with(
        &fixture,
        &[],
        &[
            ("VK_ICD_FILENAMES", icd.as_str()),
            ("VK_LOADER_DRIVERS_SELECT", "*lvp*"),
        ],
    );
    let ready = editor.event("ready", &fixture);
    assert_eq!(
        ready["adapter"]["device_type"],
        "cpu",
        "lavapipe: {ready}\nstderr:\n{}",
        fixture.log()
    );
    let mut client = connect(&fixture);
    call(&mut client, "editor.spawn", json!({ "name": "Crate" }));
    let pane = call(
        &mut client,
        "editor.capture_viewport",
        json!({ "width": 96, "height": 64, "timeout_ms": 600_000 }),
    );
    assert!(
        pane["png_base64"].is_string(),
        "an offscreen pane: {}",
        pane["width"]
    );
    assert_eq!(pane["width"], 96);
    let shot = call(&mut client, "seeing.screenshot", json!({ "timeout_ms": 600_000 }));
    assert_eq!(shot["width"], 1280, "the window answer is the 1280x720 viewport");
    assert_eq!(shot["height"], 720);
    let out = call(&mut client, "agent.shutdown", json!({ "save": false }));
    assert_eq!(out["saved"], json!([]));
    assert_eq!(editor.wait().code(), Some(0), "stderr:\n{}", fixture.log());
}

/// The saved Android dev reuse profile survives the real editor agent path (ADR-11360).
#[test]
fn parity16_launch_profiles_agent_smoke() {
    let fixture = Fixture::new("parity16-headless-profiles");
    let mut editor = Editor::start_with(&fixture, &[], &[]);
    let ready = editor.event("ready", &fixture);
    assert!(
        ready["adapter"].is_object(),
        "GPU smoke requires an adapter: {ready}"
    );
    let mut client = connect(&fixture);
    let profile = json!({
        "name":"Reuse", "target":"android", "build_profile":"dev", "cook":"incremental",
        "package":false, "device":"parity16-test-device", "start_level":null,
        "extra_arguments":["--seed", "7"],
        "program": null, "working_directory": null, "environment": []
    });
    let saved = call(
        &mut client,
        "editor.launch_profiles",
        json!({"op":"save", "profile":profile, "open":true}),
    );
    assert_eq!(saved["profiles"], json!([profile]));
    let condition = json!({"resource":"Time", "path":"frame", "op":"gte", "value":1});
    let waited = call(
        &mut client,
        "play.wait_until",
        json!({"condition":condition, "timeout_ms":120_000}),
    );
    assert_eq!(waited["satisfied"], true, "{waited}");
    let expected = call(
        &mut client,
        "play.expect",
        json!({"assertions":[{"name":"editor frames advance", "condition":condition}]}),
    );
    assert_eq!(expected["pass"], true, "{expected}");
    let shot = call(
        &mut client,
        "seeing.screenshot",
        json!({"target":"window", "timeout_ms":600_000}),
    );
    assert_eq!(shot["width"], 1280);
    assert_eq!(shot["height"], 720);
    assert!(shot["png_base64"].as_str().is_some_and(|png| !png.is_empty()));
    assert_eq!(
        call(&mut client, "editor.launch_profiles", json!({"op":"list"}))["profiles"],
        json!([profile])
    );
    call(&mut client, "agent.shutdown", json!({"save":false}));
    assert_eq!(editor.wait().code(), Some(0), "stderr:\n{}", fixture.log());
}

/// The code-reload method and palette alias share their refusal in the real editor process.
#[test]
fn parity17_launch_code_reload_agent_smoke() {
    let fixture = Fixture::new("parity17-headless-code-reload");
    let mut editor = Editor::start_with(&fixture, &[], &[]);
    let ready = editor.event("ready", &fixture);
    assert!(
        ready["adapter"].is_object(),
        "the smoke requires an adapter: {ready}"
    );
    let mut client = connect(&fixture);
    let before = call(&mut client, "editor.launch_status", json!({}));
    assert_eq!(before["id"], Value::Null, "no launch was started: {before}");
    assert_eq!(
        before["code_reload"],
        Value::Null,
        "no launch has reload counters: {before}"
    );
    let direct = error_code(client.call("editor.launch_reload_code", json!({})));
    assert_eq!(direct, "launch_reload_not_running");
    assert_eq!(
        error_code(client.call("editor.command", json!({"run":"launch.reload_code"}))),
        direct,
        "the palette alias reaches the same method"
    );
    let status = call(&mut client, "editor.launch_status", json!({}));
    assert_eq!(status["state"], "idle", "{status}");
    assert_eq!(status["running"], false, "{status}");
    assert_eq!(
        status, before,
        "refused reloads preserve the complete launch status"
    );
    let condition = json!({"resource":"Time", "path":"frame", "op":"gte", "value":1});
    let waited = call(
        &mut client,
        "play.wait_until",
        json!({"condition":condition, "timeout_ms":120_000}),
    );
    assert_eq!(waited["satisfied"], true, "{waited}");
    let expected = call(
        &mut client,
        "play.expect",
        json!({"assertions":[{"name":"editor frames advance after reload refusal", "condition":condition}]}),
    );
    assert_eq!(expected["pass"], true, "{expected}");
    let shot = call(
        &mut client,
        "seeing.screenshot",
        json!({"target":"window", "timeout_ms":600_000}),
    );
    assert_eq!(shot["width"], 1280);
    assert_eq!(shot["height"], 720);
    assert!(shot["png_base64"].as_str().is_some_and(|png| !png.is_empty()));
    call(&mut client, "agent.shutdown", json!({"save":false}));
    assert_eq!(editor.wait().code(), Some(0), "stderr:\n{}", fixture.log());
}

/// P-236 must affect the normal terrain draw as well as the active sculpt preview.
/// Both images are captured from one static scene; neither is a golden image.
#[test]
fn parity_15_p236_weight_visibility_changes_the_normal_terrain_draw() {
    let Some(icd) = lavapipe_icd() else {
        eprintln!("skip: no lavapipe driver manifest in /usr/share/vulkan/icd.d");
        return;
    };
    let fixture = Fixture::new("parity15-normal-terrain");
    let mut editor = Editor::start_with(
        &fixture,
        &[],
        &[
            ("VK_ICD_FILENAMES", icd.as_str()),
            ("VK_LOADER_DRIVERS_SELECT", "*lvp*"),
        ],
    );
    editor.event("ready", &fixture);
    let mut client = connect(&fixture);
    call(
        &mut client,
        "editor.save_level",
        json!({"path": "assets/maps/paint.level.ron"}),
    );
    let made = call(
        &mut client,
        "editor.terrain_create",
        json!({"name": "paint", "size": 129, "cell_size": 1.0,
            "height_range": [-10.0, 90.0], "layers": ["ground", "rock"]}),
    );
    assert_eq!(made["loaded"], true, "{made}");
    let entity = made["entity"].as_u64().expect("loaded terrain");
    call(
        &mut client,
        "editor.viewport_instance_set",
        json!({"id": 15, "create": true, "target": [12.0, 0.0, 8.0],
            "distance": 12.0, "yaw": 0.6, "pitch": 0.9,
            "quality": "editor", "grid": false, "labels": false}),
    );
    call(
        &mut client,
        "terrain.edit_layer_create",
        json!({"entity": entity, "name": "Material", "blend": "add"}),
    );
    call(
        &mut client,
        "terrain.stroke",
        json!({"entity": entity, "mode": "paint", "layer": 1,
            "center": [12.0, 8.0], "radius": 2.0, "strength": 1.0, "hardness": 1.0}),
    );
    let capture = json!({"id": 15, "width": 320, "height": 180, "timeout_ms": 600_000});
    let painted = call(&mut client, "editor.capture_viewport_instance", capture.clone());
    call(
        &mut client,
        "terrain.edit_layer_set",
        json!({"entity": entity, "layer": "Material", "enabled": false}),
    );
    let hidden = call(&mut client, "editor.capture_viewport_instance", capture.clone());
    let painted_png = painted["png_base64"].as_str().expect("painted PNG");
    let hidden_png = hidden["png_base64"].as_str().expect("hidden PNG");
    assert_eq!(
        (painted["width"].as_u64(), painted["height"].as_u64()),
        (Some(320), Some(180))
    );
    assert_eq!(
        (hidden["width"].as_u64(), hidden["height"].as_u64()),
        (Some(320), Some(180))
    );
    assert!(!painted_png.is_empty());
    assert!(!hidden_png.is_empty());
    assert!(
        painted_png != hidden_png,
        "edit-layer material weights must change the normal terrain draw with the sculpt tool inactive"
    );
    call(
        &mut client,
        "terrain.edit_layer_set",
        json!({"entity": entity, "layer": "Material", "enabled": true, "opacity": 0.0}),
    );
    let transparent = call(&mut client, "editor.capture_viewport_instance", capture.clone());
    assert_eq!(
        transparent["png_base64"], hidden["png_base64"],
        "zero opacity restores the base material"
    );
    call(
        &mut client,
        "terrain.edit_layer_set",
        json!({"entity": entity, "layer": "Material", "opacity": 1.0}),
    );
    let restored = call(&mut client, "editor.capture_viewport_instance", capture.clone());
    assert_eq!(
        restored["png_base64"], painted["png_base64"],
        "restoring opacity restores the painted material"
    );
    call(&mut client, "editor.save_level", json!({}));
    call(&mut client, "agent.shutdown", json!({"save": false}));
    assert_eq!(editor.wait().code(), Some(0), "stderr:\n{}", fixture.log());
    drop(client);
    drop(editor);

    // Opening the same level in one process may retain EditorLevelTerrain's
    // loaded entity. A new process proves the persisted material is uploaded.
    let mut editor = Editor::start_with(
        &fixture,
        &[],
        &[
            ("VK_ICD_FILENAMES", icd.as_str()),
            ("VK_LOADER_DRIVERS_SELECT", "*lvp*"),
        ],
    );
    editor.event("ready", &fixture);
    let mut client = connect(&fixture);
    call(
        &mut client,
        "editor.open_level",
        json!({"path": "assets/maps/paint.level.ron"}),
    );
    call(
        &mut client,
        "editor.viewport_instance_set",
        json!({"id": 15, "create": true, "target": [12.0, 0.0, 8.0],
            "distance": 12.0, "yaw": 0.6, "pitch": 0.9,
            "quality": "editor", "grid": false, "labels": false}),
    );
    let reloaded = call(&mut client, "editor.capture_viewport_instance", capture);
    assert_eq!(
        reloaded["png_base64"], painted["png_base64"],
        "saved paint is drawn after a fresh-process reload"
    );
    call(&mut client, "agent.shutdown", json!({"save": false}));
    assert_eq!(editor.wait().code(), Some(0), "stderr:\n{}", fixture.log());
}

// -------------------------------------------------------------------------------------------------
// Generator jobs, the end of stdin and golden paths (ADR-2821).

/// A long generator: it says it started, then blocks on a FIFO the test controls. No sleeps: the
/// generator ends exactly when the test writes the FIFO.
#[cfg(unix)]
fn add_gated_generator(fixture: &Fixture) -> PathBuf {
    let gate = fixture.0.join("gate");
    let made = Command::new("mkfifo").arg(&gate).status().expect("run mkfifo");
    assert!(made.success(), "mkfifo");
    std::fs::write(
        fixture.0.join("generators/slow.toml"),
        r#"
format_version = 1

[generator]
kind = "command"
seed = 1
description = "blocks on a FIFO"
outputs = ["assets/gen/slow.bin"]
command = ["sh", "-c", "echo $$ > \"$REGIA_PROJECT_DIR/slow.pid\"; echo \"bless=${REGIA_BLESS:-unset}\" > \"$REGIA_PROJECT_DIR/slow.env\"; echo started >&2; mkdir -p \"$REGIA_GEN_OUT/assets/gen\"; cat \"$REGIA_PROJECT_DIR/gate\" > \"$REGIA_GEN_OUT/assets/gen/slow.bin\""]
"#,
    )
    .expect("generator");
    gate
}

/// Polls a job until `done` says so, bounded by `HANG_BOUND`.
#[cfg(unix)]
fn poll_job(client: &mut Client, job: &str, done: impl Fn(&Value) -> bool) -> Value {
    let deadline = std::time::Instant::now() + HANG_BOUND;
    loop {
        let status = call(client, "agent.job_status", json!({ "job": job }));
        if done(&status) {
            return status;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "job {job} never got there: {status}"
        );
        std::thread::yield_now();
    }
}

#[cfg(unix)]
fn has_started_line(status: &Value) -> bool {
    status["events"].as_array().is_some_and(|events| {
        events
            .iter()
            .any(|e| e["kind"] == "output" && e["line"] == "started")
    })
}

/// The stall of ADR-2412's known limit, gone: the call answers a job at once, the edit world keeps
/// stepping and answering, the job streams, and it ends with the report the short path answers.
#[cfg(unix)]
#[test]
fn a_long_generator_answers_a_job_and_the_editor_keeps_stepping() {
    let fixture = Fixture::new("headless-editor-gen-job");
    let gate = add_gated_generator(&fixture);
    // REGIA_BLESS in the editor's environment reaches no generator (ADR-2821).
    let mut editor = Editor::start_with(&fixture, &["--no-gpu"], &[("REGIA_BLESS", "1")]);
    editor.event("ready", &fixture);
    let mut client = connect(&fixture);

    // The short path still answers its report directly.
    let quick = call(&mut client, "gen.run", json!({ "name": "ground" }));
    assert_eq!(quick["outputs"][0]["path"], "assets/gen/ground.r16", "{quick}");

    let started = call(&mut client, "gen.run", json!({ "name": "slow", "wait_ms": 0 }));
    let job = started["job"].as_str().expect("a job id").to_string();
    assert_eq!(started["state"], "running", "{started}");
    assert!(job.starts_with("gen:"), "{job}");
    poll_job(&mut client, &job, has_started_line);
    assert_eq!(
        std::fs::read_to_string(fixture.0.join("slow.env")).expect("env file"),
        "bless=unset\n"
    );

    // The editor is not held: frames advance while the generator blocks.
    let first = call(&mut client, "editor.headless_status", json!({}))["frames"]
        .as_u64()
        .expect("frames");
    let deadline = std::time::Instant::now() + HANG_BOUND;
    loop {
        let now = call(&mut client, "editor.headless_status", json!({}))["frames"]
            .as_u64()
            .expect("frames");
        if now > first {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the frame count stopped at {first}"
        );
    }
    // One generator job at a time; other calls still answer.
    assert_eq!(
        error_code(client.call("gen.run", json!({ "name": "ground", "wait_ms": 0 }))),
        "gen_busy"
    );
    assert_eq!(
        call(&mut client, "gen.list", json!({}))["generators"][0]["name"],
        "ground"
    );
    // `gen.verify` shares the slot.
    assert_eq!(
        error_code(client.call("gen.verify", json!({ "wait_ms": 0 }))),
        "gen_busy"
    );
    assert!(
        client
            .call("gen.run", json!({ "name": "slow", "wait_ms": 25_001 }))
            .is_err(),
        "wait_ms has a limit"
    );

    // Opening the FIFO for writing lets the generator end; the job holds the short path's report.
    std::fs::write(&gate, b"payload").expect("write the gate");
    let finished = poll_job(&mut client, &job, |s| s["finished"] == true);
    assert_eq!(finished["state"], "done", "{finished}");
    assert_eq!(finished["result"]["generator"], "slow");
    assert_eq!(finished["result"]["outputs"][0]["path"], "assets/gen/slow.bin");
    assert_eq!(
        std::fs::read(fixture.0.join("assets/gen/slow.bin")).expect("output"),
        b"payload"
    );
    call(&mut client, "agent.shutdown", json!({}));
    assert_eq!(editor.wait().code(), Some(0), "{}", fixture.log());
}

/// A cancel kills the command's process tree and installs nothing; so does the editor exiting.
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
#[test]
fn a_generator_is_stopped_by_a_cancel_and_by_the_editor_exiting() {
    let alive = |pid: &str| regia_test_utils::process::process_running(pid.parse().expect("a pid"));
    let wait_gone = |pid: &str| {
        let deadline = std::time::Instant::now() + HANG_BOUND;
        while alive(pid) {
            assert!(std::time::Instant::now() < deadline, "generator {pid} survived");
            std::thread::yield_now();
        }
    };
    let fixture = Fixture::new("headless-editor-gen-cancel");
    add_gated_generator(&fixture);
    let pid_file = fixture.0.join("slow.pid");
    let mut editor = Editor::start(&fixture);
    editor.event("ready", &fixture);
    let mut client = connect(&fixture);
    let started = call(&mut client, "gen.run", json!({ "name": "slow", "wait_ms": 0 }));
    let job = started["job"].as_str().expect("job").to_string();
    poll_job(&mut client, &job, has_started_line);
    let pid = std::fs::read_to_string(&pid_file)
        .expect("pid")
        .trim()
        .to_string();
    assert!(alive(&pid));
    let cancel = call(&mut client, "agent.job_cancel", json!({ "job": job }));
    assert_eq!(cancel["requested"], true, "{cancel}");
    let finished = poll_job(&mut client, &job, |s| s["finished"] == true);
    assert_eq!(finished["state"], "cancelled", "{finished}");
    wait_gone(&pid);
    assert!(
        !fixture.0.join("assets/gen/slow.bin").exists(),
        "a cancel installs nothing"
    );

    // Again, and the editor exits with the job running.
    std::fs::remove_file(&pid_file).expect("old pid");
    let started = call(&mut client, "gen.run", json!({ "name": "slow", "wait_ms": 0 }));
    let job = started["job"].as_str().expect("job").to_string();
    poll_job(&mut client, &job, has_started_line);
    let pid = std::fs::read_to_string(&pid_file)
        .expect("pid")
        .trim()
        .to_string();
    call(&mut client, "agent.shutdown", json!({}));
    assert_eq!(editor.wait().code(), Some(0), "{}", fixture.log());
    assert!(!alive(&pid), "the generator {pid} outlived the editor");
}

/// `--exit-on-stdin-eof`: whoever started the editor closes (or loses) the pipe, and the editor saves
/// and exits as on SIGTERM. `regia mcp --headless` relies on this.
#[test]
fn the_end_of_stdin_saves_and_exits() {
    let fixture = Fixture::new("headless-editor-stdin");
    let mut editor = Editor::start_piped(&fixture, &["--no-gpu", "--exit-on-stdin-eof"]);
    editor.event("ready", &fixture);
    let mut client = connect(&fixture);
    make_and_open_room(&mut client);
    call(&mut client, "editor.spawn", json!({ "name": "Lamp" }));
    drop(editor.running.0.stdin.take().expect("the pipe"));
    let exit = editor.event("exit", &fixture);
    assert_eq!(exit["cause"], "parent_exit", "{exit}");
    assert_eq!(exit["saved"], json!(["assets/maps/room.level.ron"]), "{exit}");
    let status = editor.wait();
    assert_eq!(status.code(), Some(0), "{status:?}; stderr:\n{}", fixture.log());
    assert!(level_text(&fixture, "assets/maps/room.level.ron").contains("Lamp"));
    assert!(!fixture.0.join(".regia/agent/endpoint.json").exists());
}

/// Without the flag, stdin means nothing: the same closed pipe leaves the editor running.
#[test]
fn stdin_does_not_matter_without_the_flag() {
    let fixture = Fixture::new("headless-editor-stdin-off");
    let mut editor = Editor::start_piped(&fixture, &["--no-gpu"]);
    editor.event("ready", &fixture);
    drop(editor.running.0.stdin.take().expect("the pipe"));
    let mut client = connect(&fixture);
    let first = call(&mut client, "editor.headless_status", json!({}))["frames"]
        .as_u64()
        .expect("frames");
    let deadline = std::time::Instant::now() + HANG_BOUND;
    loop {
        let now = call(&mut client, "editor.headless_status", json!({}))["frames"]
            .as_u64()
            .expect("frames");
        if now > first + 100 {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "frames stopped");
    }
    call(&mut client, "agent.shutdown", json!({}));
    assert_eq!(editor.event("exit", &fixture)["cause"], "agent.shutdown");
    assert_eq!(editor.wait().code(), Some(0));
}

/// ADR-2821 on the real editor's whole surface: every method its schema lists, the editor's own among
/// them, refuses a string parameter naming a golden path, with every permission granted. Then
/// `gen.run` refuses a generator whose declared output is a golden.
#[test]
fn every_method_of_the_real_editor_refuses_a_golden_path() {
    const RELATIVE: &str = "crates/demo/goldens/sponza.png";
    let fixture = Fixture::new("headless-editor-goldens");
    std::fs::write(
        fixture.0.join(".regia/agent.toml"),
        "permissions = [\"read\", \"edit_scene\", \"assets\", \"play\", \"build\", \"tools\", \"review\"]\nrate_limit_per_second = 10000\nheavy_rate_limit_per_second = 10000\n",
    )
    .expect("agent.toml");
    std::fs::create_dir_all(fixture.0.join("crates/demo/goldens")).expect("goldens");
    let golden = fixture.0.join(RELATIVE);
    std::fs::write(&golden, b"the owner's image").expect("golden");
    std::fs::write(
        fixture.0.join("generators/aimed.toml"),
        "format_version = 1\n\n[generator]\nkind = \"heightfield\"\nseed = 1\noutputs = [\"crates/demo/goldens/aimed.r16\"]\n\n[generator.heightfield]\nwidth = 8\nheight = 8\n",
    )
    .expect("generator");
    let mut editor = Editor::start(&fixture);
    editor.event("ready", &fixture);
    let mut client = connect(&fixture);
    let schema = call(&mut client, "agent.schema", json!({}));
    let methods = schema["methods"].as_array().expect("methods");
    let exempt = [
        "agent.hello",
        "agent.guide",
        "agent.schema",
        "agent.changes",
        "errors.explain",
        "logs.read",
        "agent.job_status",
        "agent.job_cancel",
        "agent.golden_test",
        "agent.bless_golden",
        "agent.run_tests",
        "seeing.compare_images",
        "review.list",
        "review.diff",
        "review.accept",
        "review.reject",
    ];
    let free_text = [
        "reason",
        "note",
        "title",
        "text",
        "description",
        "message",
        "ron",
        "source",
        "script",
        "content",
        "summary",
        "comment",
    ];
    let (mut refused, mut editor_methods, mut reached) = (0, 0, Vec::new());
    for method in methods {
        let name = method["name"].as_str().expect("name");
        if exempt.contains(&name) {
            continue;
        }
        let params = method["params"]["properties"]
            .as_object()
            .cloned()
            .unwrap_or_default();
        for (key, _) in params.iter().filter(|(_, p)| p["type"] == "string") {
            if free_text.contains(&key.as_str()) {
                continue;
            }
            let mut body = serde_json::Map::new();
            body.insert(key.clone(), json!(RELATIVE));
            match error_code_or_reason(client.call(name, Value::Object(body))) {
                reason if reason == "golden_path_denied" => {
                    refused += 1;
                    editor_methods += usize::from(name.starts_with("editor.") || name.starts_with("gen."));
                }
                // A contract limit on the value refuses earlier; that is no write either.
                reason if reason == "F0002" => {}
                other => reached.push(format!("{name}.{key}: {other}")),
            }
        }
    }
    assert!(reached.is_empty(), "reached a handler:\n{}", reached.join("\n"));
    assert!(refused > 200, "the guard saw {refused} calls");
    assert!(editor_methods > 20, "the editor's own methods: {editor_methods}");
    assert_eq!(
        error_code_or_reason(client.call("gen.run", json!({ "name": "aimed" }))),
        "golden_path_denied"
    );
    // A job passed inline, a path inside text; a line break inside a path.
    for (method, params) in [
        (
            "render.out_job",
            json!({ "job": "(out:\"crates/demo/goldens\",takes:[(name:\"a\")])", "dry_run": true }),
        ),
        (
            "editor.keymap_export",
            json!({ "path": "crates/demo/goldens/a\n.png" }),
        ),
    ] {
        assert_eq!(
            error_code_or_reason(client.call(method, params)),
            "golden_path_denied",
            "{method}"
        );
    }
    assert_eq!(
        std::fs::read(&golden).expect("golden"),
        b"the owner's image",
        "the golden did not change"
    );
    assert!(!fixture.0.join("crates/demo/goldens/aimed.r16").exists());
    call(&mut client, "agent.shutdown", json!({ "save": false }));
    assert_eq!(editor.wait().code(), Some(0), "{}", fixture.log());
}

fn error_code_or_reason(result: Result<Value, ClientError>) -> String {
    match result {
        Err(ClientError::Rpc(err)) => {
            let data = err.data.as_ref();
            data.and_then(|d| d.get("reason").or_else(|| d.get("code")))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string()
        }
        Ok(value) => format!("answered {value}"),
        other => panic!("expected an RPC error, got {other:?}"),
    }
}

/// `docs/security/threat-model.md`: `gen.run` runs project code, so a profile without `build` is
/// refused with the permission's code, and the generator's output is not written.
#[test]
fn gen_run_needs_the_build_permission() {
    let fixture = Fixture::new("headless-gen-permission");
    std::fs::write(
        fixture.0.join(".regia/agent.toml"),
        "permissions = [\"read\", \"edit_scene\", \"assets\", \"play\"]\n",
    )
    .expect("agent.toml");
    let mut editor = Editor::start(&fixture);
    editor.event("ready", &fixture);
    let mut client = connect(&fixture);
    assert_eq!(
        error_code(client.call("gen.run", json!({ "name": "ground" }))),
        "F0012"
    );
    assert!(!fixture.0.join("assets/gen/ground.r16").exists());
    let out = call(&mut client, "agent.shutdown", json!({}));
    assert_eq!(out["exiting"], true, "{out}");
    let _ = editor.wait();
}

/// The separate play window (`docs/specs/19-editor.md` § 4, ADR-7272) needs a window system: the
/// headless editor answers `editor.play { window: true }` with the named reason
/// `play_window_unavailable` (its message says there is no window system) instead of panicking,
/// starts nothing, and still plays in its offscreen view when asked without the window.
#[test]
fn play_window_answers_a_named_reason_without_a_window_system() {
    let fixture = Fixture::new("headless-editor-play-window");
    let mut editor = Editor::start(&fixture);
    editor.event("ready", &fixture);
    let mut client = connect(&fixture);
    make_and_open_room(&mut client);

    let refused = client.call("editor.play", json!({ "window": true }));
    let Err(ClientError::Rpc(err)) = refused else {
        panic!("expected an RPC error, got {refused:?}");
    };
    let reason = err
        .data
        .as_ref()
        .and_then(|d| d.get("reason"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    assert_eq!(reason, "play_window_unavailable", "{err:?}");
    assert!(
        err.message.contains("no window system"),
        "the message names the cause: {}",
        err.message
    );
    let state = call(&mut client, "editor.play_state", json!({}));
    assert_eq!(state["mode"], "stopped", "nothing started: {state}");

    // Without the window, play runs (the headless editor steps it).
    let queued = call(&mut client, "editor.play", json!({}));
    assert_eq!(queued["window"], "viewport", "{queued}");
    let deadline = std::time::Instant::now() + HANG_BOUND;
    let state = loop {
        let state = call(&mut client, "editor.play_state", json!({}));
        if state["mode"] != "stopped" {
            break state;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "play never started (a hang): {state}; stderr:\n{}",
            fixture.log()
        );
        std::thread::yield_now();
    };
    assert_eq!(state["mode"], "playing", "{state}");
    assert_eq!(state["play_window"]["open"], false, "{state}");

    let out = call(&mut client, "agent.shutdown", json!({}));
    assert_eq!(out["exiting"], true, "{out}");
    let status = editor.wait();
    assert_eq!(status.code(), Some(0), "{status:?}; stderr:\n{}", fixture.log());
    assert!(!fixture.log().contains("panicked"), "{}", fixture.log());
}

/// The chosen play resolution (ADR-7283) on a host with no window system: a valid preset with
/// `window: true` still answers `play_window_unavailable` (ADR-7272's answer holds), an invalid one
/// is named first (`play_resolution_invalid`), a preset without the window is
/// `play_resolution_needs_window`, and `editor.play_state` reports the stored resolution.
#[test]
fn play_resolution_presets_keep_the_no_window_system_answer() {
    let fixture = Fixture::new("headless-editor-play-sizes");
    let mut editor = Editor::start(&fixture);
    editor.event("ready", &fixture);
    let mut client = connect(&fixture);
    make_and_open_room(&mut client);

    let rpc_reason = |result: Result<Value, ClientError>| -> (String, String) {
        let Err(ClientError::Rpc(err)) = result else {
            panic!("expected an RPC error, got {result:?}");
        };
        let reason = err
            .data
            .as_ref()
            .and_then(|d| d.get("reason"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        (reason, err.message)
    };
    let (reason, message) = rpc_reason(client.call(
        "editor.play",
        json!({ "window": true, "preset": "phone_9_16_portrait" }),
    ));
    assert_eq!(reason, "play_window_unavailable");
    assert!(message.contains("no window system"), "{message}");
    let (reason, message) =
        rpc_reason(client.call("editor.play", json!({ "window": true, "preset": "8k_phone" })));
    assert_eq!(reason, "play_resolution_invalid", "{message}");
    assert!(
        message.contains("phone_9_16_portrait"),
        "the message lists the presets: {message}"
    );
    let (reason, _) = rpc_reason(client.call("editor.play", json!({ "size": [1080, 1920] })));
    assert_eq!(reason, "play_resolution_needs_window");

    let state = call(&mut client, "editor.play_state", json!({}));
    assert_eq!(state["mode"], "stopped", "nothing started: {state}");
    assert_eq!(state["play_window"]["resolution"]["preset"], "window", "{state}");

    let out = call(&mut client, "agent.shutdown", json!({}));
    assert_eq!(out["exiting"], true, "{out}");
    let status = editor.wait();
    assert_eq!(status.code(), Some(0), "{status:?}; stderr:\n{}", fixture.log());
    assert!(!fixture.log().contains("panicked"), "{}", fixture.log());
}

/// Split-screen players on a host with no window system (ADR-7395): `players` joins that many
/// local players, `editor.play_state` reports their viewports, and the play window's own status
/// reports the split it would show (no panes: no window can open). An out-of-range `players` is
/// a named error.
#[test]
fn split_screen_players_report_their_viewports_without_a_window_system() {
    let fixture = Fixture::new("headless-editor-play-split");
    let mut editor = Editor::start(&fixture);
    editor.event("ready", &fixture);
    let mut client = connect(&fixture);
    make_and_open_room(&mut client);

    let refused = client.call("editor.play", json!({ "players": 9 }));
    let Err(ClientError::Rpc(err)) = refused else {
        panic!("expected an RPC error, got {refused:?}");
    };
    let reason = err
        .data
        .as_ref()
        .and_then(|d| d.get("reason"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    assert_eq!(reason, "play_players_out_of_range", "{err:?}");

    let queued = call(&mut client, "editor.play", json!({ "players": 2 }));
    assert_eq!(queued["players"], 2, "{queued}");
    assert_eq!(queued["window"], "viewport", "{queued}");
    let deadline = std::time::Instant::now() + HANG_BOUND;
    let state = loop {
        let state = call(&mut client, "editor.play_state", json!({}));
        if state["mode"] != "stopped" {
            break state;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "play never started (a hang): {state}; stderr:\n{}",
            fixture.log()
        );
        std::thread::yield_now();
    };
    assert_eq!(state["mode"], "playing", "{state}");
    assert_eq!(state["players"], 2, "{state}");
    let viewports = state["viewports"].as_array().expect("viewports");
    assert_eq!(viewports.len(), 2, "{state}");
    assert_eq!(viewports[0]["rect"], json!([0.0, 0.0, 0.5, 1.0]), "{state}");
    assert_eq!(viewports[1]["rect"], json!([0.5, 0.0, 0.5, 1.0]), "{state}");
    assert_eq!(state["play_window"]["players"], 2, "{state}");
    assert_eq!(
        state["play_window"]["panes"],
        json!([]),
        "no window is open, so no panes: {state}"
    );

    let out = call(&mut client, "agent.shutdown", json!({}));
    assert_eq!(out["exiting"], true, "{out}");
    let status = editor.wait();
    assert_eq!(status.code(), Some(0), "{status:?}; stderr:\n{}", fixture.log());
    assert!(!fixture.log().contains("panicked"), "{}", fixture.log());
}

// -------------------------------------------------------------------------------------------------
// KI-ED-004 (ADR-10172): screenshots after a split-screen play session.

/// Standard base64 with padding (RFC 4648 § 4) to bytes.
fn base64_bytes(text: &str) -> Vec<u8> {
    let value = |c: u8| match c {
        b'A'..=b'Z' => u32::from(c - b'A'),
        b'a'..=b'z' => u32::from(c - b'a') + 26,
        b'0'..=b'9' => u32::from(c - b'0') + 52,
        b'+' => 62,
        b'/' => 63,
        _ => panic!("not base64: {c}"),
    };
    let digits: Vec<u8> = text
        .bytes()
        .filter(|c| *c != b'=' && !c.is_ascii_whitespace())
        .collect();
    let mut out = Vec::with_capacity(digits.len() * 3 / 4);
    for chunk in digits.chunks(4) {
        let n = chunk
            .iter()
            .enumerate()
            .fold(0u32, |n, (i, c)| n | (value(*c) << (18 - 6 * i)));
        out.push((n >> 16) as u8);
        if chunk.len() > 2 {
            out.push((n >> 8) as u8);
        }
        if chunk.len() > 3 {
            out.push(n as u8);
        }
    }
    out
}

/// Whether a `seeing.screenshot` answer's picture has more than one color.
fn screenshot_has_detail(shot: &Value) -> bool {
    let text = shot["png_base64"].as_str().expect("a png_base64 screenshot");
    let bytes = base64_bytes(text);
    let picture = image::load_from_memory(&bytes).expect("a PNG").to_rgba8();
    let first = picture.get_pixel(0, 0).0;
    picture.pixels().any(|p| p.0[..3] != first[..3])
}

/// Polls `editor.play_state` until `done` holds (a hang fails after `HANG_BOUND`).
fn wait_play_state(client: &mut Client, fixture: &Fixture, done: impl Fn(&Value) -> bool) -> Value {
    let deadline = std::time::Instant::now() + HANG_BOUND;
    loop {
        let state = call(client, "editor.play_state", json!({}));
        if done(&state) {
            return state;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "play state never reached (a hang): {state}; stderr:\n{}",
            fixture.log()
        );
        std::thread::yield_now();
    }
}

/// KI-ED-004: "after a split-screen play session in the headless editor, every later
/// `seeing.screenshot` of the offscreen viewport is one flat color". The v0.7 cause (ADR-8847) was
/// the smoke harness leaving the session running, so later shots looked through the possessed
/// game cameras of an empty level. This pins the editor side: once a two-player session stops, the
/// headless editor's screenshots show the edit world again (the same detail as before play).
#[test]
fn screenshots_after_a_split_screen_session_show_the_edit_world() {
    let Some(icd) = lavapipe_icd() else {
        eprintln!("skip: no lavapipe driver manifest in /usr/share/vulkan/icd.d");
        return;
    };
    let fixture = Fixture::new("headless-editor-split-shots");
    let mut editor = Editor::start_with(
        &fixture,
        &[],
        &[
            ("VK_ICD_FILENAMES", icd.as_str()),
            ("VK_LOADER_DRIVERS_SELECT", "*lvp*"),
        ],
    );
    editor.event("ready", &fixture);
    let mut client = connect(&fixture);
    make_and_open_room(&mut client);
    let shot = |client: &mut Client| call(client, "seeing.screenshot", json!({ "timeout_ms": 600_000 }));
    let before = shot(&mut client);
    assert!(
        screenshot_has_detail(&before),
        "control: the edit world has detail before play"
    );

    let queued = call(&mut client, "editor.play", json!({ "players": 2 }));
    assert_eq!(queued["players"], 2, "{queued}");
    let playing = wait_play_state(&mut client, &fixture, |s| s["mode"] == "playing");
    assert_eq!(playing["players"], 2, "{playing}");
    // Let the split-screen session draw: a screenshot during play goes through its cameras.
    let _ = shot(&mut client);
    call(&mut client, "editor.stop", json!({}));
    wait_play_state(&mut client, &fixture, |s| s["mode"] == "stopped");

    for n in 0..2 {
        let after = shot(&mut client);
        assert_eq!(after["width"], before["width"]);
        assert_eq!(after["height"], before["height"]);
        assert!(
            screenshot_has_detail(&after),
            "screenshot {n} after the split-screen session is one flat color; stderr:\n{}",
            fixture.log()
        );
    }
    let out = call(&mut client, "agent.shutdown", json!({ "save": false }));
    assert_eq!(out["exiting"], true, "{out}");
    assert_eq!(editor.wait().code(), Some(0), "stderr:\n{}", fixture.log());
}

/// Batch 14 through the real editor process: the render layer names are written and read back
/// over the protocol (the file lands in the project), a row's `hovers` answer, frames advance, and
/// the window screenshot is taken on the software adapter.
#[test]
fn parity_14_headless_smoke() {
    let Some(icd) = lavapipe_icd() else {
        eprintln!("skip: no lavapipe driver manifest in /usr/share/vulkan/icd.d");
        return;
    };
    let fixture = Fixture::new("parity-14-headless");
    let mut editor = Editor::start_with(
        &fixture,
        &[],
        &[
            ("VK_ICD_FILENAMES", icd.as_str()),
            ("VK_LOADER_DRIVERS_SELECT", "*lvp*"),
        ],
    );
    editor.event("ready", &fixture);
    let mut client = connect(&fixture);
    let edited = call(
        &mut client,
        "editor.render_layers_edit",
        json!({ "edits": [{ "bit": 3, "name": "Interior" }] }),
    );
    assert_eq!(edited["layers"][3]["name"], "Interior", "{edited}");
    assert!(
        level_text(&fixture, "config/render_layers.ron").contains("Interior"),
        "the names are a project file"
    );
    let got = call(&mut client, "editor.render_layers_get", json!({}));
    assert_eq!(got["layers"][3]["named"], true, "{got}");
    assert_eq!(got["layers"][2]["name"], "Layer 2", "{got}");
    assert_eq!(
        error_code(client.call(
            "editor.render_layers_edit",
            json!({ "edits": [{ "bit": 40, "name": "Far" }] })
        )),
        "render_layers_bad_edit"
    );
    let entity = call(&mut client, "editor.spawn", json!({ "name": "Crate" }))["entity"].clone();
    let view = call(&mut client, "editor.outliner_view", json!({ "entity": entity }));
    assert!(view["hovers"].is_object(), "{view}");
    let condition = json!({"resource":"Time", "path":"frame", "op":"gte", "value":1});
    let waited = call(
        &mut client,
        "play.wait_until",
        json!({"condition":condition, "timeout_ms":120_000}),
    );
    assert_eq!(waited["satisfied"], true, "{waited}");
    let expected = call(
        &mut client,
        "play.expect",
        json!({"assertions":[{"name":"editor frames advance", "condition":condition}]}),
    );
    assert_eq!(expected["pass"], true, "{expected}");
    let shot = call(
        &mut client,
        "seeing.screenshot",
        json!({"target":"window", "timeout_ms":600_000}),
    );
    assert_eq!(shot["width"], 1280);
    assert!(shot["png_base64"].as_str().is_some_and(|png| !png.is_empty()));
    call(&mut client, "agent.shutdown", json!({"save":false}));
    assert_eq!(editor.wait().code(), Some(0), "stderr:\n{}", fixture.log());
}

#[test]
fn repeated_unclean_markers_log_a_warning_naming_markers_and_normal_mode() {
    let fixture = Fixture::new("headless-safe-mode-log");
    let config_dir = fixture.0.join("safe-config");
    std::fs::create_dir_all(&config_dir).expect("config dir");
    std::fs::write(config_dir.join("editor-startup-1"), b"").expect("marker 1");
    std::fs::write(config_dir.join("editor-startup-2"), b"").expect("marker 2");
    let config_str = config_dir.to_string_lossy().into_owned();

    let mut editor = Editor::start_with(
        &fixture,
        &["--no-gpu", "--exit-after-frames", "1"],
        &[(regia_core::user_config::CONFIG_DIR_ENV, &config_str)],
    );
    assert_eq!(editor.wait().code(), Some(0), "stderr:\n{}", fixture.log());
    let log = fixture.log();
    assert!(
        log.contains("safe mode") && log.contains("editor-startup-1") && log.contains("editor-startup-2"),
        "expected repeated-failure safe mode warning naming the marker files; stderr:\n{log}"
    );
    assert!(
        log.contains("--normal-mode"),
        "expected repeated-failure safe mode warning naming --normal-mode; stderr:\n{log}"
    );

    // Passing `--normal-mode` with two stale markers bypasses safe mode and logs why.
    std::fs::write(config_dir.join("editor-startup-1"), b"").expect("marker 1");
    std::fs::write(config_dir.join("editor-startup-2"), b"").expect("marker 2");
    let mut normal = Editor::start_with(
        &fixture,
        &["--no-gpu", "--normal-mode", "--exit-after-frames", "1"],
        &[(regia_core::user_config::CONFIG_DIR_ENV, &config_str)],
    );
    assert_eq!(normal.wait().code(), Some(0), "stderr:\n{}", fixture.log());
    let normal_log = fixture.log();
    assert!(
        normal_log.contains("bypassing repeated-failure safe mode because --normal-mode was passed"),
        "expected --normal-mode bypass info line; stderr:\n{normal_log}"
    );
    assert!(
        !normal_log.contains("starting in safe mode after repeated unclean exits"),
        "did not expect safe-mode warning under --normal-mode; stderr:\n{normal_log}"
    );
}

#[test]
fn floating_window_and_overflow_controls_agent_smoke() {
    let fixture = Fixture::new("floating-window-overflow-agent");
    let mut editor = Editor::start_with(&fixture, &[], &[]);
    let ready = editor.event("ready", &fixture);
    assert!(ready["adapter"].is_object(), "GPU adapter required: {ready}");
    let mut client = connect(&fixture);
    let layout = call(
        &mut client,
        "editor.viewport_overlays",
        json!({
            "action":"set", "group":"snap", "dock":"bottom", "collapsed":true
        }),
    );
    assert_eq!(layout["groups"]["snap"]["dock"], "bottom");
    assert_eq!(layout["groups"]["snap"]["collapsed"], true);
    assert_eq!(call(&mut client, "editor.viewport_overlays", json!({})), layout);
    let queued = call(
        &mut client,
        "editor.panel_float",
        json!({
            "panel":"content", "dock":true, "target":"inspector"
        }),
    );
    assert_eq!(queued["queued"]["target"], "inspector");
    let condition = json!({"resource":"Time", "path":"frame", "op":"gte", "value":1});
    let waited = call(
        &mut client,
        "play.wait_until",
        json!({"condition":condition, "timeout_ms":120_000}),
    );
    assert_eq!(waited["satisfied"], true, "{waited}");
    let checked = call(
        &mut client,
        "play.expect",
        json!({
            "assertions":[{"name":"editor frames advance", "condition":condition}]
        }),
    );
    assert_eq!(checked["pass"], true, "{checked}");
    let shot = call(
        &mut client,
        "seeing.screenshot",
        json!({"target":"window", "timeout_ms":600_000}),
    );
    assert_eq!(shot["width"], 1280);
    assert_eq!(shot["height"], 720);
    assert!(shot["png_base64"].as_str().is_some_and(|png| !png.is_empty()));
    call(&mut client, "agent.shutdown", json!({"save":false}));
    assert_eq!(editor.wait().code(), Some(0), "stderr:\n{}", fixture.log());
}

#[test]
fn guarded_project_reader_preserves_the_live_writers_endpoint_and_checkpoint() {
    let fixture = Fixture::new("headless-guarded-project");
    let mut writer = Editor::start(&fixture);
    let writing = writer.event("ready", &fixture);
    let mut owner = connect(&fixture);
    let saved = call(
        &mut owner,
        "editor.save_level",
        json!({"path":"assets/maps/room.level.ron"}),
    );
    assert_eq!(saved["revision"], 1);
    let (endpoint, token) =
        regia_agent::endpoint::read(&fixture.0.join(".regia/agent")).expect("writer endpoint");
    let manifest = fixture.0.join(".regia/guarded/manifest.project-save.ron");
    let original = std::fs::read(&manifest).expect("manifest bytes");
    let checkpoint = fixture
        .0
        .join(".regia/guarded/checkpoints/00000000000000000001.project-save.ron");
    assert_eq!(std::fs::read(&checkpoint).expect("checkpoint bytes"), original);

    let temp = regia_test_utils::TempDir::new("guarded-reader-data");
    let dir = temp.to_str().expect("temporary directory");
    let mut reader = Editor::start_with(
        &fixture,
        &["--no-gpu"],
        &[("TMPDIR", dir), ("TEMP", dir), ("TMP", dir)],
    );
    let reading = reader.event("ready", &fixture);
    assert_ne!(writing["endpoint"], reading["endpoint"]);
    let private = std::path::Path::new(reading["endpoint"].as_str().expect("reader endpoint"))
        .parent()
        .expect("directory");
    assert!(
        !private
            .canonicalize()
            .expect("private directory")
            .starts_with(&fixture.0)
    );
    let (reader_endpoint, reader_token) =
        regia_agent::endpoint::read(private).expect("private advertisement");
    let mut client = Client::connect(&reader_endpoint.url, &reader_token).expect("connect reader");
    client.set_read_timeout(Some(HANG_BOUND)).expect("timeout");
    let lock = call(&mut client, "editor.project_lock", json!({}));
    assert_eq!(lock["holder"]["pid"], writing["pid"]);
    assert_eq!(lock["read_only"], true);
    assert_eq!(
        call(
            &mut client,
            "editor.open_level",
            json!({"path":"assets/maps/room.level.ron"})
        )["path"],
        "assets/maps/room.level.ron"
    );
    assert_eq!(
        error_code(client.call("editor.save_level", json!({"path":"new/blocked.level.ron"}))),
        "project_read_only"
    );
    assert!(!fixture.0.join("new").exists());
    call(&mut client, "agent.shutdown", json!({"save":false}));
    assert!(reader.wait().success());
    let (still, still_token) =
        regia_agent::endpoint::read(&fixture.0.join(".regia/agent")).expect("writer still advertised");
    assert_eq!(endpoint.url, still.url);
    assert!(token == still_token, "reader changed the writer's token");
    assert_eq!(
        std::fs::read(&manifest).expect("manifest after reader exit"),
        original
    );
    assert_eq!(call(&mut owner, "editor.save_level", json!({}))["revision"], 2);
    assert_eq!(
        std::fs::read(&checkpoint).expect("original checkpoint after second save"),
        original
    );
    call(&mut owner, "agent.shutdown", json!({"save":false}));
    assert!(writer.wait().success());
}

#[test]
fn guarded_project_in_the_working_directory_keeps_its_writer_advertisement() {
    let fixture = Fixture::new("headless-guarded-cwd");
    let mut writer = Editor::start(&fixture);
    let writing = writer.event("ready", &fixture);
    let mut owner = connect(&fixture);
    let (endpoint, token) =
        regia_agent::endpoint::read(&fixture.0.join(".regia/agent")).expect("writer advertisement");
    let temp = regia_test_utils::TempDir::new("guarded-cwd-reader-data");
    let dir = temp.to_str().expect("temporary directory");
    let mut reader = Editor::spawn_at(
        &fixture,
        &["--no-gpu"],
        &[("TMPDIR", dir), ("TEMP", dir), ("TMP", dir)],
        Stdio::null(),
        false,
    );
    let reading = reader.event("ready", &fixture);
    assert_ne!(writing["endpoint"], reading["endpoint"]);
    let private = std::path::Path::new(reading["endpoint"].as_str().expect("reader endpoint"))
        .parent()
        .expect("directory");
    let (address, secret) = regia_agent::endpoint::read(private).expect("private advertisement");
    let mut client = Client::connect(&address.url, &secret).expect("connect reader");
    client.set_read_timeout(Some(HANG_BOUND)).expect("timeout");
    assert_eq!(
        call(&mut client, "editor.project_lock", json!({}))["holder"]["pid"],
        writing["pid"]
    );
    assert_eq!(
        error_code(client.call("editor.save_level", json!({"path":"assets/blocked.level.ron"}))),
        "project_read_only"
    );
    call(&mut client, "agent.shutdown", json!({"save":false}));
    assert!(reader.wait().success());
    let (still, still_token) =
        regia_agent::endpoint::read(&fixture.0.join(".regia/agent")).expect("writer still advertised");
    assert_eq!(still.url, endpoint.url);
    assert!(still_token == token);
    call(&mut owner, "agent.shutdown", json!({"save":false}));
    assert!(writer.wait().success());
}

#[test]
fn write_health_reports_a_cooked_set_a_stopped_cook_left() {
    let fixture = Fixture::new("headless-write-health");
    std::fs::create_dir_all(fixture.0.join(".regia/cooked/android/.cook-publish/set"))
        .expect("published set");
    let mut editor = Editor::start(&fixture);
    editor.event("ready", &fixture);
    let mut client = connect(&fixture);
    call(
        &mut client,
        "editor.save_level",
        json!({"path":"assets/maps/room.level.ron"}),
    );
    let health = call(&mut client, "editor.write_health", json!({}));
    assert_eq!(health["waiting_sets"], json!(["android"]));
    assert!(health["rename_retried"]["count"].is_u64());
    call(&mut client, "agent.shutdown", json!({"save":false}));
    assert!(editor.wait().success());
}
