// SPDX-License-Identifier: MPL-2.0
//! Play-in-editor's per-instance multiplayer settings, per-instance output and console broadcast
//! (ADR-13432, `book/agents/pie-instances.md`).
//!
//! The `regia-pie-fixture` binary stands for the game: it prints an `instance …` line with the
//! settings it received, its server runs console commands from standard input, and its clients
//! print each console line back. Every port is ephemeral; waits are bounded counts of
//! `wait_and_pump`, which blocks on the children's output; no assert reads the wall clock.

use std::path::{Path, PathBuf};
use std::time::Duration;

use regia_app::prelude::*;
use regia_editor::agent_ext::{self, EditorProject};
use regia_editor::level_io;
use regia_editor::pie_process::{Binaries, PieProcesses};
use serde_json::{Value, json};

const FIXTURE: &str = env!("CARGO_BIN_EXE_regia-pie-fixture");

/// Most waits per phase; each blocks at most [`WAIT`] on the children's output.
const MAX_WAITS: usize = 1200;
const WAIT: Duration = Duration::from_millis(50);

fn project(tag: &str) -> PathBuf {
    let dir = regia_test_utils::unique_temp_dir(tag);
    std::fs::create_dir_all(dir.join("assets/levels")).expect("assets");
    std::fs::write(
        dir.join("Regia.toml"),
        "[project]\nname = \"Pie\"\nid = \"pie.regia.dev\"\nversion = \"1.0.0\"\n",
    )
    .expect("Regia.toml");
    dir
}

/// The edit world the editor builds, with a project and a new level open.
fn edit_app(project: &Path) -> App {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins);
    app.add_plugins(regia_scene::ScenePlugin);
    app.init_resource::<regia_editor::pie::PieRequests>()
        .init_resource::<regia_editor::pie::PieStatus>();
    let open = level_io::new_level(app.world_mut());
    app.world_mut().insert_resource(open);
    app.world_mut().insert_resource(EditorProject {
        root: Some(project.to_path_buf()),
    });
    agent_ext::install(app.world_mut());
    let mut procs = PieProcesses::default();
    procs.binaries = Some(Binaries {
        server: PathBuf::from(FIXTURE),
        client: PathBuf::from(FIXTURE),
    });
    app.world_mut().insert_resource(procs);
    app.update();
    app
}

fn call(world: &mut World, name: &str, params: Value) -> Value {
    let handler = world
        .resource::<regia_agent::extension::AgentExtension>()
        .method(name)
        .map(|(_, handler)| handler)
        .unwrap_or_else(|| panic!("{name} registered"));
    handler(world, &params).unwrap_or_else(|e| panic!("{name}: {e:?}"))
}

fn wait(world: &mut World) {
    world.resource_mut::<PieProcesses>().wait_and_pump(WAIT);
}

fn has(lines: &Value, needle: &str) -> bool {
    lines.as_array().is_some_and(|lines| {
        lines
            .iter()
            .any(|l| l.as_str().is_some_and(|l| l.contains(needle)))
    })
}

/// The kept output of `instance` (`"server"`, a client index or `"all"`).
fn log(world: &mut World, instance: Value) -> Value {
    call(
        world,
        "editor.pie_instance_log",
        json!({ "instance": instance, "limit": 2000 }),
    )
}

/// Waits until `instance`'s output holds `needle`; panics with the output otherwise.
fn wait_line(world: &mut World, instance: Value, needle: &str) -> Value {
    for _ in 0..MAX_WAITS {
        let out = log(world, instance.clone());
        if has(&out["lines"], needle) {
            return out;
        }
        wait(world);
    }
    panic!(
        "{needle:?} never reached {instance}: {:#}",
        log(world, instance.clone())
    );
}

fn wait_peers(world: &mut World, n: u64) {
    for _ in 0..MAX_WAITS {
        let state = call(world, "editor.pie_processes", json!({ "tail": 1 }));
        if state["peers"] == n {
            return;
        }
        wait(world);
    }
    panic!(
        "{n} peers never joined: {:#}",
        call(world, "editor.pie_processes", json!({ "tail": 40 }))
    );
}

/// PIE-09: the multiplayer options list one row per instance; each row set through the agent twin
/// is saved per user, and a start hands each process its own row (arguments on its command line,
/// the rest in its environment) and no other process's.
#[test]
fn per_instance_settings_are_saved_and_reach_only_their_process() {
    let dir = project("pie-inst-settings");
    let mut app = edit_app(&dir);
    let world = app.world_mut();
    call(
        world,
        "editor.pie_net_config",
        json!({ "mode": "dedicated", "clients": 2, "separate_processes": true }),
    );
    let rows = call(world, "editor.pie_instances", json!({}));
    let labels: Vec<&str> = rows["instances"]
        .as_array()
        .expect("instances")
        .iter()
        .filter_map(|r| r["label"].as_str())
        .collect();
    assert_eq!(labels, ["[server]", "[client 0]", "[client 1]"], "{rows:#}");

    let server = call(
        world,
        "editor.pie_instance_set",
        json!({ "instance": "server", "extra_args": ["--name", "pie-tinted"], "tags": ["host"], "debug_tint": [255, 0, 0, 255] }),
    );
    assert_eq!(server["saved"], true, "{server:#}");
    let client = call(
        world,
        "editor.pie_instance_set",
        json!({
            "instance": 1,
            "tags": ["blue", "bot"],
            "window_size": [800, 600],
            "window_pos": [10, 20],
            "gamepad": 1,
            "audio_device": "off",
            "fixed_fps": 30
        }),
    );
    assert_eq!(client["saved"], true, "{client:#}");
    assert!(
        dir.join(".regia/pie_instances.ron").is_file(),
        "saved per user under .regia"
    );

    call(world, "editor.pie_net_run", json!({ "action": "start" }));
    wait_peers(world, 2);
    let out = wait_line(world, json!("server"), "server instance");
    assert!(has(&out["lines"], "--console --name pie-tinted]"), "{out:#}");
    assert!(has(&out["lines"], "tags host"), "{out:#}");
    assert!(has(&out["lines"], "tint 255,0,0,255"), "{out:#}");
    let out = wait_line(world, json!(1), "client1 instance");
    assert!(
        has(
            &out["lines"],
            "tags blue,bot size 800x600 pos 10,20 gamepad 1 audio off fps 30 tint -"
        ),
        "{out:#}"
    );
    // A Game-tab client with no audio row keeps its sound device and starts muted
    // (`game_tab_client`), so `REGIA_AUDIO` is unset: `audio -`, not client 1's `audio off`.
    let out = wait_line(world, json!(0), "client0 instance");
    assert!(
        has(
            &out["lines"],
            "client0 instance args [] tags - size - pos - gamepad - audio - fps - tint -"
        ),
        "client 0 got no other row: {out:#}"
    );
    call(world, "editor.pie_net_run", json!({ "action": "stop" }));
    let _ = std::fs::remove_dir_all(&dir);
}

/// PRF-15: a separate-process session keeps one output per instance (and one with every line), and
/// one console line reaches every instance at once: the server runs it as a console command, each
/// client reads it.
#[test]
fn each_instance_has_its_own_output_and_a_console_line_reaches_all() {
    let dir = project("pie-inst-broadcast");
    let mut app = edit_app(&dir);
    let world = app.world_mut();
    call(
        world,
        "editor.pie_net_config",
        json!({ "mode": "dedicated", "clients": 2, "separate_processes": true }),
    );
    call(world, "editor.pie_net_run", json!({ "action": "start" }));
    wait_peers(world, 2);
    let c0 = wait_line(world, json!(0), "client0 state in_game");
    assert!(
        !has(&c0["lines"], "client1"),
        "client 0's tab holds only its lines: {c0:#}"
    );
    assert_eq!(c0["label"], "[client 0]");
    assert_eq!(c0["running"], true);
    let c1 = wait_line(world, json!(1), "client1 state in_game");
    assert!(!has(&c1["lines"], "client0"), "{c1:#}");
    let server = wait_line(world, json!("server"), "listening");
    assert!(!has(&server["lines"], "client0 state"), "{server:#}");
    let all = log(world, json!("all"));
    assert!(has(&all["lines"], "[client 0] client0 state in_game"), "{all:#}");
    assert!(has(&all["lines"], "[client 1] client1 state in_game"), "{all:#}");
    assert!(has(&all["lines"], "[server] "), "{all:#}");
    assert_eq!(all["running"], true, "{all:#}");
    assert_eq!(all["capacity"], regia_editor::pie_process::ALL_LOG_LINES);

    let sent = call(world, "editor.pie_console_broadcast", json!({ "line": "status" }));
    assert_eq!(
        sent["reached"],
        json!(["[server]", "[client 0]", "[client 1]"]),
        "{sent:#}"
    );
    assert_eq!(sent["failed"], json!([]), "{sent:#}");
    wait_line(world, json!("server"), "players=2/");
    wait_line(world, json!(0), "client0 console status");
    wait_line(world, json!(1), "client1 console status");

    // Paging: `from` and `limit` read a window of the numbered lines.
    let page = call(
        world,
        "editor.pie_instance_log",
        json!({ "instance": 0, "from": 0, "limit": 1 }),
    );
    assert_eq!(page["lines"].as_array().map(Vec::len), Some(1), "{page:#}");
    assert_eq!(page["from"], 0);

    call(world, "editor.pie_net_run", json!({ "action": "stop" }));
    let stopped = log(world, json!(0));
    assert_eq!(
        stopped["running"], false,
        "the output stays after stop: {stopped:#}"
    );
    let stopped_all = log(world, json!("all"));
    assert_eq!(stopped_all["running"], false, "{stopped_all:#}");
    assert!(has(&stopped_all["lines"], "[client 0] client0 console status"));
    let _ = std::fs::remove_dir_all(&dir);
}

fn rpc(
    app: &mut App,
    inbox: &crossbeam_channel::Sender<regia_agent::server::Inbound>,
    method: &str,
    params: Value,
) -> Result<Value, regia_agent::protocol::RpcError> {
    let request = serde_json::from_value(json!({
        "jsonrpc": "2.0", "id": method, "method": method, "params": params
    }))
    .expect("JSON-RPC request");
    let (reply, answer) = crossbeam_channel::bounded(1);
    inbox
        .send(regia_agent::server::Inbound { request, reply })
        .expect("agent inbox");
    for _ in 0..32 {
        app.update();
        if let Ok(response) = answer.try_recv() {
            assert_eq!(response.id, json!(method));
            return match (response.result, response.error) {
                (_, Some(error)) => Err(error),
                (Some(value), None) => Ok(value),
                _ => panic!("missing JSON-RPC result for {method}"),
            };
        }
    }
    panic!("no JSON-RPC response for {method}");
}

#[test]
fn instance_methods_use_json_rpc_dispatch_and_permissions() {
    let dir = project("pie-instances-rpc");
    let mut app = App::new();
    app.add_plugins(MinimalPlugins);
    app.add_plugins(regia_scene::ScenePlugin);
    app.add_plugins(regia_agent::AgentPlugin);
    app.world_mut().insert_resource(EditorProject {
        root: Some(dir.clone()),
    });
    agent_ext::install(app.world_mut());
    app.finish_plugins();
    app.update();
    let (inbox, requests) = crossbeam_channel::unbounded();
    app.world_mut().insert_resource(regia_agent::AgentInbox(requests));
    app.world_mut()
        .insert_resource(regia_agent::AgentPermissions::default());
    call(
        app.world_mut(),
        "editor.pie_net_config",
        json!({ "mode": "dedicated", "clients": 2 }),
    );
    let rows = rpc(&mut app, &inbox, "editor.pie_instances", json!({})).expect("list");
    assert_eq!(rows["instances"].as_array().map(Vec::len), Some(3));
    let set = rpc(
        &mut app,
        &inbox,
        "editor.pie_instance_set",
        json!({ "instance": 0, "tags": ["rpc"] }),
    )
    .expect("set through dispatcher");
    assert_eq!(set["saved"], true);
    let log = rpc(&mut app, &inbox, "editor.pie_instance_log", json!({})).expect("all log");
    assert_eq!(log["lines"], json!([]));
    assert_eq!(log["running"], false);
    let error = rpc(
        &mut app,
        &inbox,
        "editor.pie_console_broadcast",
        json!({ "line": "status" }),
    )
    .expect_err("no child process");
    assert_eq!(
        error.data.as_ref().and_then(|data| data.get("code")),
        Some(&json!("pie_broadcast_no_instances"))
    );
    app.world_mut()
        .resource_mut::<regia_agent::AgentPermissions>()
        .config
        .read_only = true;
    let error = rpc(
        &mut app,
        &inbox,
        "editor.pie_instance_set",
        json!({ "instance": 0, "tags": ["denied"] }),
    )
    .expect_err("read-only profile");
    assert_eq!(error.code, regia_agent::protocol::PERMISSION_DENIED);
    let rows = rpc(&mut app, &inbox, "editor.pie_instances", json!({})).expect("read still allowed");
    assert_eq!(rows["instances"][1]["tags"], json!(["rpc"]));
    drop(app);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_started_instance_has_an_output_tab_before_its_first_line() {
    let dir = project("pie-instance-empty-output");
    let mut app = edit_app(&dir);
    call(
        app.world_mut(),
        "editor.pie_net_config",
        json!({ "mode": "dedicated", "clients": 2, "separate_processes": true }),
    );
    regia_editor::pie_process::start(app.world_mut()).expect("start server");
    // Reader threads may queue output, but no pump has consumed a line yet.
    let logs: Vec<_> = app
        .world()
        .resource::<PieProcesses>()
        .instance_logs()
        .map(|(role, log)| (role, log.total()))
        .collect();
    regia_editor::pie_process::stop(app.world_mut());
    drop(app);
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(logs, [(regia_editor::pie_process::ProcessRole::Server, 0)]);
}
