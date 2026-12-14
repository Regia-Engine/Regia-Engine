// SPDX-License-Identifier: MPL-2.0
//! The Logic Graph panel over the agent protocol (spec 102 § 13 P2, rule 8): an agent builds a graph
//! with `editor.logic_edit`, saves it with `editor.logic_save`, reopens and validates it, and the
//! phase-1 runtime runs the saved file, driven by `logic.emit` and read back by `logic.status`. Every
//! call goes through the real dispatcher (registration, parameter schema, permissions), fed from an
//! in-process inbox so each one is answered within one frame. Fixed steps only.

use crossbeam_channel::Sender;
use regia_agent::protocol::{Request, RpcError};
use regia_agent::server::Inbound;
use regia_ai::logic::{LogicGraph, LogicGraphDef, LogicInbox};
use regia_ai::{Blackboard, BtTaskRegistry};
use regia_app::prelude::*;
use regia_editor::command::UndoStack;
use regia_editor::selection::Selection;
use serde_json::{Value, json};

struct Client {
    app: App,
    inbox: Sender<Inbound>,
    next_id: u64,
}

impl Client {
    /// The editor's world with the agent plugin, the editor's extension methods and the AI runtime.
    fn new(project: &std::path::Path) -> Self {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        app.add_plugins(regia_scene::ScenePlugin);
        app.insert_resource(regia_agent::AgentSettings {
            project_dir: Some(project.to_path_buf()),
        });
        app.add_plugins(regia_agent::AgentPlugin);
        app.add_plugins(regia_ai::AiPlugin);
        app.init_resource::<UndoStack>()
            .init_resource::<Selection>()
            .init_resource::<regia_editor::viewport::EditorCamera>()
            .init_resource::<regia_editor::viewport::GizmoState>()
            .init_resource::<regia_editor::viewport::ViewportSettings>();
        regia_editor::agent_ext::install(app.world_mut());
        app.finish_plugins();
        app.update();
        let (inbox, requests) = crossbeam_channel::unbounded::<Inbound>();
        app.world_mut().insert_resource(regia_agent::AgentInbox(requests));
        let mut permissions = regia_agent::AgentPermissions::default();
        permissions.config.rate_limit_per_second = 10_000;
        app.world_mut().insert_resource(permissions);
        Self {
            app,
            inbox,
            next_id: 0,
        }
    }

    fn try_call(&mut self, method: &str, params: Value) -> Result<Value, RpcError> {
        self.next_id += 1;
        let (reply, answer) = crossbeam_channel::bounded(1);
        let request = Request {
            jsonrpc: "2.0".into(),
            id: Some(json!(self.next_id)),
            method: method.into(),
            params,
        };
        self.inbox.send(Inbound { request, reply }).expect("inbox open");
        self.app.update();
        let response = answer
            .try_recv()
            .expect("the dispatcher answers within the frame");
        match (response.result, response.error) {
            (_, Some(error)) => Err(error),
            (Some(value), None) => Ok(value),
            (None, None) => panic!("{method}: empty response"),
        }
    }

    fn call(&mut self, method: &str, params: Value) -> Value {
        match self.try_call(method, params.clone()) {
            Ok(value) => value,
            Err(err) => panic!("{method} {params}: {err:?}"),
        }
    }
}

fn reason(err: &RpcError) -> String {
    err.data
        .as_ref()
        .and_then(|d| d.get("reason"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

#[test]
fn an_agent_builds_saves_reopens_and_runs_a_logic_graph() {
    let project = regia_test_utils::unique_temp_dir("logic_graph_editor_e2e");
    let mut client = Client::new(&project);
    let err = client
        .try_call("editor.logic_state", json!({}))
        .expect_err("nothing open");
    assert_eq!(reason(&err), "no_graph_open");

    let opened = client.call(
        "editor.logic_open",
        json!({ "create": true, "path": "logic/counter.logic.ron" }),
    );
    assert_eq!(opened["rules"], 0);
    let built = client.call(
        "editor.logic_edit",
        json!({ "label": "build", "ops": [
            { "op": "set_local", "name": "n", "default": { "Int": 0 } },
            { "op": "add_event", "rule": "count", "event": { "EntityEvent": "go" }, "id": 1, "at": [0, 0] },
            { "op": "add_condition", "condition": { "Key": "stop" }, "id": 2, "at": [240, 0] },
            { "op": "set_condition_mode", "node": 2, "mode": "not" },
            { "op": "add_action", "task": "logic::SetBlackboard", "id": 3, "at": [480, 0], "set": {
                "key": { "Literal": { "String": "local/n" } },
                "op": { "Literal": { "String": "increment" } }
            } },
            { "op": "connect", "from": 1, "to": 2 },
            { "op": "connect", "from": 2, "to": 3 },
        ] }),
    );
    assert_eq!(built["valid"], true, "{built}");
    assert_eq!(built["created"], json!([1, 2, 3]));
    // A wire against the pin types is refused with its reason and changes nothing.
    let err = client
        .try_call(
            "editor.logic_edit",
            json!({ "ops": [{ "op": "connect", "from": 3, "to": 1 }] }),
        )
        .expect_err("pin type");
    assert_eq!(reason(&err), "pin_type");
    let state = client.call("editor.logic_state", json!({ "ron": true, "palette": true }));
    assert_eq!(state["rules"][0]["name"], "count");
    assert_eq!(state["rules"][0]["conditions"], json!([2]));
    assert_eq!(state["rules"][0]["actions"], json!([3]));
    assert_eq!(state["dirty"], true);
    assert!(
        state["palette"]["tasks"]
            .as_array()
            .is_some_and(|t| t.iter().any(|t| t == "logic::EmitEvent"))
    );

    let saved = client.call("editor.logic_save", json!({}));
    assert_eq!(saved["saves"], 1);
    let path = project.join("logic/counter.logic.ron");
    assert!(path.exists() && project.join("logic/counter.logic.layout.ron").exists());

    // Reopen from disk: same text, not dirty; validation by path agrees.
    client.call("editor.logic_open", json!({ "path": "logic/counter.logic.ron" }));
    let again = client.call("editor.logic_state", json!({ "ron": true }));
    assert_eq!(again["ron"], state["ron"]);
    assert_eq!(again["dirty"], false);
    assert_eq!(again["nodes"].as_array().map(Vec::len), Some(3));
    let validated = client.call(
        "editor.logic_validate",
        json!({ "path": "logic/counter.logic.ron" }),
    );
    assert_eq!(
        (validated["valid"].clone(), validated["rules"].clone()),
        (json!(true), json!(1))
    );

    // The phase-1 runtime runs the saved file; the agent drives and reads it.
    let text = std::fs::read_to_string(&path).expect("saved file");
    let def = LogicGraphDef::from_ron(&text).expect("parses");
    let graph = LogicGraph::compile(&def, &BtTaskRegistry::default()).expect("compiles");
    let e = client
        .app
        .world_mut()
        .spawn((graph, Blackboard::new(), LogicInbox::default()))
        .id();
    let bits = e.to_bits();
    for _ in 0..2 {
        let queued = client.call("logic.emit", json!({ "entity": bits, "event": "go" }));
        assert_eq!(queued["queued"], 1);
        client.app.world_mut().run_schedule(FixedUpdate);
    }
    let status = client.call("logic.status", json!({ "entity": bits }));
    assert_eq!(status["rules"][0]["fires"], 2, "{status}");
    assert_eq!(status["locals"]["n"], 2, "{status}");
    let _ = std::fs::remove_dir_all(&project);
}

#[test]
fn log_01_graph_clipboard_preserves_internal_wires_and_undo() {
    let project = regia_test_utils::unique_temp_dir("log_01_graph_clipboard");
    let mut client = Client::new(&project);
    client.call("editor.logic_open", json!({ "create": true }));
    client.call(
        "editor.logic_edit",
        json!({ "ops": [
            { "op": "add_event", "rule": "source", "event": "Start", "id": 1, "at": [10, 20] },
            { "op": "add_condition", "id": 2, "at": [50, 30] },
            { "op": "add_action", "task": "logic::EmitEvent", "id": 3, "at": [200, 30] },
            { "op": "connect", "from": 1, "to": 2 },
            { "op": "connect", "from": 2, "to": 3 },
        ] }),
    );
    let edit_depth = client.app.world().resource::<UndoStack>().undo_depth();
    let select = client.call(
        "editor.graph_clipboard",
        json!({ "kind": "logic", "action": "box_select", "rect": [0, 0, 100, 100] }),
    );
    assert_eq!(select["selected"], json!([1, 2]));
    let copied = client.call(
        "editor.graph_clipboard",
        json!({ "kind": "logic", "action": "copy" }),
    );
    assert_eq!(
        client.app.world().resource::<UndoStack>().undo_depth(),
        edit_depth
    );
    let cut = client.call(
        "editor.graph_clipboard",
        json!({ "kind": "logic", "action": "cut" }),
    );
    assert_eq!(copied["text"], cut["text"]);
    assert_eq!(
        client.call("editor.logic_state", json!({}))["nodes"]
            .as_array()
            .map(Vec::len),
        Some(1)
    );
    let (source, destination) = clipboard_new_tab(&mut client, "logic");
    client.call("editor.undo", json!({}));
    assert_eq!(client.call("editor.logic_state", json!({}))["nodes"], json!([]));
    clipboard_switch(&mut client, "logic", source);
    assert_eq!(
        client.call("editor.logic_state", json!({}))["wires"]
            .as_array()
            .map(Vec::len),
        Some(2)
    );
    clipboard_switch(&mut client, "logic", destination);
    client.call(
        "editor.graph_clipboard",
        json!({ "kind": "logic", "action": "paste", "at": [100, 200] }),
    );
    let pasted = client.call("editor.logic_state", json!({}));
    assert_eq!(pasted["wires"], json!([{ "from": 1, "to": 2 }]));
    assert_eq!(pasted["nodes"][0]["pos"], json!([100.0, 200.0]));
    assert_eq!(pasted["nodes"][1]["pos"], json!([140.0, 210.0]));
    client.call(
        "editor.graph_clipboard",
        json!({ "kind": "logic", "action": "duplicate" }),
    );
    assert_eq!(
        client.call("editor.logic_state", json!({}))["wires"],
        json!([{ "from": 1, "to": 2 }, { "from": 3, "to": 4 }])
    );
    client.call("editor.undo", json!({}));
    assert_eq!(
        client.call("editor.logic_state", json!({}))["nodes"],
        pasted["nodes"]
    );
    client.call("editor.undo", json!({}));
    assert_eq!(client.call("editor.logic_state", json!({}))["nodes"], json!([]));
    client.call("editor.redo", json!({}));
    assert_eq!(
        client.call("editor.logic_state", json!({}))["wires"],
        pasted["wires"]
    );
    std::fs::remove_dir_all(project).expect("remove fixture");
}

fn clipboard_new_tab(client: &mut Client, kind: &str) -> (u64, u64) {
    let out = client.call(
        "editor.graph_clipboard",
        json!({ "kind": kind, "action": "new_tab" }),
    );
    let tabs = out["tabs"].as_array().expect("tabs");
    assert_eq!(tabs.len(), 2);
    assert_eq!(tabs[0]["active"], false);
    assert_eq!(tabs[1]["active"], true);
    (
        tabs[0]["id"].as_u64().expect("source tab ID"),
        tabs[1]["id"].as_u64().expect("destination tab ID"),
    )
}

fn clipboard_switch(client: &mut Client, kind: &str, tab: u64) {
    client.call(
        "editor.graph_clipboard",
        json!({ "kind": kind, "action": "switch_tab", "tab": tab }),
    );
}

#[test]
fn log_01_animation_pastes_connected_nodes_across_open_tabs() {
    let project = regia_test_utils::unique_temp_dir("log_01_anim_clipboard");
    let mut client = Client::new(&project);
    client.call("editor.anim_open", json!({ "create": true }));
    for (kind, pos) in [("clip", [10, 20]), ("blend", [50, 30]), ("clip", [40, 300])] {
        client.call("editor.anim_add_node", json!({ "kind": kind, "pos": pos }));
    }
    client.call(
        "editor.anim_connect",
        json!({ "child": 1, "parent": 2, "slot": "a" }),
    );
    client.call(
        "editor.anim_connect",
        json!({ "child": 3, "parent": 2, "slot": "b" }),
    );
    let result = client.call(
        "editor.graph_clipboard",
        json!({
            "kind": "anim", "action": "box_select", "rect": [100, 100, 0, 0]
        }),
    );
    assert_eq!(result["selected"], json!([1, 2]));
    let clip = client.call(
        "editor.graph_clipboard",
        json!({ "kind": "anim", "action": "copy" }),
    );
    let (source, destination) = clipboard_new_tab(&mut client, "anim");
    client.call(
        "editor.graph_clipboard",
        json!({
            "kind": "anim", "action": "paste", "at": [200, 100], "text": clip["text"]
        }),
    );
    let pasted = client.call("editor.anim_graph", json!({}));
    assert_eq!(pasted["nodes"][0]["pos"], json!([200.0, 100.0]));
    assert_eq!(pasted["nodes"][1]["pos"], json!([240.0, 110.0]));
    assert_eq!(pasted["nodes"][1]["inputs"], json!({ "a": 1, "b": null }));
    assert_eq!(pasted["output"], Value::Null);
    client.call(
        "editor.graph_clipboard",
        json!({ "kind": "anim", "action": "duplicate" }),
    );
    assert_eq!(
        client.call("editor.anim_graph", json!({}))["nodes"][3]["inputs"]["a"],
        3
    );
    client.call("editor.undo", json!({}));
    assert_eq!(
        client.call("editor.anim_graph", json!({}))["nodes"],
        pasted["nodes"]
    );

    clipboard_switch(&mut client, "anim", source);
    client.call(
        "editor.graph_clipboard",
        json!({ "kind": "anim", "action": "cut" }),
    );
    assert_eq!(
        client.call("editor.anim_graph", json!({}))["nodes"]
            .as_array()
            .map(Vec::len),
        Some(1)
    );
    clipboard_switch(&mut client, "anim", destination);
    client.call("editor.undo", json!({}));
    assert_eq!(
        client.call("editor.anim_graph", json!({}))["nodes"],
        pasted["nodes"]
    );
    clipboard_switch(&mut client, "anim", source);
    assert_eq!(
        client.call("editor.anim_graph", json!({}))["nodes"][1]["inputs"]["b"],
        3
    );
    std::fs::remove_dir_all(project).expect("remove fixture");
}

#[test]
fn log_01_state_tree_remaps_hierarchy_and_transitions() {
    let project = regia_test_utils::unique_temp_dir("log_01_states_clipboard");
    let mut client = Client::new(&project);
    client.call("editor.statetree_open", json!({ "create": true }));
    client.call("editor.statetree_edit", json!({ "ops": [
        { "op": "add_state", "name": "Inside", "parent": "Root" },
        { "op": "add_state", "name": "Nested", "parent": "Inside" },
        { "op": "add_state", "name": "Outside", "parent": "Root" },
        { "op": "add_include", "prefix": "Shared", "path": "shared.statetree.ron" },
        { "op": "add_transition", "state": "Root", "trigger": { "Event": "shared" }, "target": { "State": "Shared/Entry" } },
        { "op": "add_transition", "state": "Inside", "trigger": { "Event": "enter" }, "target": { "State": "Nested" } },
        { "op": "add_transition", "state": "Inside", "trigger": { "Event": "leave" }, "target": { "State": "Outside" } },
    ] }));
    let selected = client.call(
        "editor.graph_clipboard",
        json!({
            "kind": "state_tree", "action": "box_select", "rect": [160, 30, 400, 80],
        }),
    );
    assert_eq!(selected["selected"], json!(["Inside", "Nested"]));
    client.call(
        "editor.graph_clipboard",
        json!({ "kind": "state_tree", "action": "copy" }),
    );
    client.call(
        "editor.graph_clipboard",
        json!({ "kind": "state_tree", "action": "cut" }),
    );
    let remaining = client.call("editor.statetree_state", json!({}));
    assert_eq!(remaining["states"].as_array().map(Vec::len), Some(2));
    assert_eq!(
        remaining["states"][0]["transitions"][0]["target"],
        json!({ "State": "Shared/Entry" })
    );
    client.call("editor.undo", json!({}));
    assert_eq!(
        client.call("editor.statetree_state", json!({}))["states"]
            .as_array()
            .map(Vec::len),
        Some(4)
    );
    clipboard_new_tab(&mut client, "state_tree");
    client.call(
        "editor.graph_clipboard",
        json!({ "kind": "state_tree", "action": "paste", "at": [500, 400] }),
    );
    let pasted = client.call("editor.statetree_state", json!({}));
    assert_eq!(pasted["root"], "Inside");
    assert_eq!(pasted["states"][0]["children"], json!(["Nested"]));
    assert_eq!(
        pasted["states"][0]["transitions"].as_array().map(Vec::len),
        Some(1)
    );
    assert_eq!(
        pasted["states"][0]["transitions"][0]["target"],
        json!({ "State": "Nested" })
    );
    let selected = client.call(
        "editor.graph_clipboard",
        json!({
            "kind": "state_tree", "action": "box_select", "rect": [499, 399, 700, 460],
        }),
    );
    assert_eq!(selected["selected"], json!(["Inside", "Nested"]));
    client.call(
        "editor.graph_clipboard",
        json!({ "kind": "state_tree", "action": "duplicate" }),
    );
    let duplicated = client.call("editor.statetree_state", json!({}));
    let copied = duplicated["states"]
        .as_array()
        .expect("states")
        .iter()
        .find(|state| state["name"] == "Inside_2")
        .expect("copied state");
    assert_eq!(copied["children"], json!(["Nested_2"]));
    assert_eq!(copied["transitions"][0]["target"], json!({ "State": "Nested_2" }));
    client.call("editor.undo", json!({}));
    assert_eq!(
        client.call("editor.statetree_state", json!({}))["states"],
        pasted["states"]
    );
    client.call("editor.undo", json!({}));
    assert_eq!(
        client.call("editor.statetree_state", json!({}))["states"],
        json!([])
    );
    std::fs::remove_dir_all(project).expect("remove fixture");
}

#[test]
fn log_01_behavior_tree_remaps_children_and_cut_undo() {
    let project = regia_test_utils::unique_temp_dir("log_01_behavior_clipboard");
    let mut client = Client::new(&project);
    client.call("editor.bt_open", json!({ "create": true }));
    client.call(
        "editor.bt_edit",
        json!({ "ops": [
        { "op": "add_node", "kind": "sequence", "name": "root" },
        { "op": "add_node", "kind": "selector", "name": "branch", "parent": 0 },
        { "op": "add_node", "kind": "leaf", "name": "work", "parent": 1, "task": "game::Work" },
        { "op": "add_node", "kind": "leaf", "name": "idle", "parent": 0, "task": "game::Idle" },
    ] }),
    );
    let selected = client.call(
        "editor.graph_clipboard",
        json!({
            "kind": "behavior_tree", "action": "box_select", "rect": [160, 30, 400, 80],
        }),
    );
    assert_eq!(selected["selected"], json!([1, 2]));
    client.call(
        "editor.graph_clipboard",
        json!({ "kind": "behavior_tree", "action": "copy" }),
    );
    client.call(
        "editor.graph_clipboard",
        json!({ "kind": "behavior_tree", "action": "cut" }),
    );
    let remaining = client.call("editor.bt_state", json!({}));
    assert_eq!(remaining["nodes"].as_array().map(Vec::len), Some(2));
    assert_eq!(remaining["nodes"][0]["children"], json!([1]));
    client.call("editor.undo", json!({}));
    assert_eq!(
        client.call("editor.bt_state", json!({}))["nodes"][0]["children"],
        json!([1, 3])
    );
    clipboard_new_tab(&mut client, "behavior_tree");
    client.call(
        "editor.graph_clipboard",
        json!({
            "kind": "behavior_tree", "action": "paste", "at": [500, 400],
        }),
    );
    let pasted = client.call("editor.bt_state", json!({}));
    assert_eq!(pasted["nodes"][0]["children"], json!([1]));
    assert_eq!(pasted["nodes"][1]["children"], json!([]));
    let selected = client.call(
        "editor.graph_clipboard",
        json!({
            "kind": "behavior_tree", "action": "box_select", "rect": [499, 399, 700, 460],
        }),
    );
    assert_eq!(selected["selected"], json!([0, 1]));
    client.call(
        "editor.graph_clipboard",
        json!({ "kind": "behavior_tree", "action": "duplicate" }),
    );
    assert_eq!(
        client.call("editor.bt_state", json!({}))["nodes"][2]["children"],
        json!([3])
    );
    client.call("editor.undo", json!({}));
    assert_eq!(
        client.call("editor.bt_state", json!({}))["nodes"],
        pasted["nodes"]
    );
    client.call("editor.undo", json!({}));
    assert_eq!(client.call("editor.bt_state", json!({}))["nodes"], json!([]));
    std::fs::remove_dir_all(project).expect("remove fixture");
}

#[test]
fn log_01_clipboard_refusal_leaves_the_document_and_stack_intact() {
    let project = regia_test_utils::unique_temp_dir("log_01_bad_clipboard");
    let mut client = Client::new(&project);
    client.call("editor.logic_open", json!({ "create": true }));
    client.call(
        "editor.logic_edit",
        json!({ "ops": [
        { "op": "add_condition", "id": 1, "at": [10, 20] },
    ] }),
    );
    client.call(
        "editor.graph_clipboard",
        json!({
            "kind": "logic", "action": "select", "nodes": [1]
        }),
    );
    let clipboard = client.call(
        "editor.graph_clipboard",
        json!({ "kind": "logic", "action": "copy" }),
    );
    let mut malformed: Value =
        serde_json::from_str(clipboard["text"].as_str().expect("clipboard")).expect("clipboard envelope");
    malformed["fragment"]["wires"] = json!({ "1": 99 });
    let doc_before = client.call("editor.logic_state", json!({}));
    let depth = client.app.world().resource::<UndoStack>().undo_depth();
    for bad_clip in [
        malformed.to_string(),
        json!({ "version": 1, "kind": "anim", "fragment": {} }).to_string(),
    ] {
        let rejected = client
            .try_call(
                "editor.graph_clipboard",
                json!({
                    "kind": "logic", "action": "paste", "at": [100, 200], "text": bad_clip
                }),
            )
            .expect_err("invalid clipboard is refused");
        assert_eq!(rejected.data.expect("reason")["code"], "graph_clipboard_refused");
        assert_eq!(
            client.call("editor.logic_state", json!({}))["nodes"],
            doc_before["nodes"]
        );
        assert_eq!(client.app.world().resource::<UndoStack>().undo_depth(), depth);
    }
    client.call(
        "editor.graph_clipboard",
        json!({ "kind": "logic", "action": "paste" }),
    );
    let nodes = client.call("editor.logic_state", json!({}))["nodes"].clone();
    assert_eq!(nodes.as_array().map(Vec::len), Some(2));
    std::fs::remove_dir_all(project).expect("remove fixture");
}
