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
    // Projected layout: the branch and its child are at x = 0; the root and the idle sibling are not.
    let selected = client.call(
        "editor.graph_clipboard",
        json!({
            "kind": "behavior_tree", "action": "box_select", "rect": [-1.0, 50.0, 40.0, 130.0],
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

#[test]
fn mat17_editable_key_click_places_at_cursor_and_undoes() {
    let project = regia_test_utils::unique_temp_dir("mat17_key_click");
    let mut c = Client::new(&project);
    c.call("editor.matgraph_open", json!({"create":true}));
    let depth = c.app.world().resource::<UndoStack>().undo_depth();
    c.call("editor.matgraph_key_click", json!({"key":"Q", "kind":"Add"}));
    assert_eq!(c.app.world().resource::<UndoStack>().undo_depth(), depth);
    let placed = c.call(
        "editor.matgraph_key_click",
        json!({"key":"Q", "at":[123.0,-45.0]}),
    );
    let name = placed["node"].as_str().expect("placed node");
    let e = c
        .app
        .world()
        .resource::<regia_editor::matgraph_editor::MatGraphEditor>();
    assert_eq!(e.doc.positions().get(name), Some(&[123.0, -45.0]));
    assert_eq!(c.app.world().resource::<UndoStack>().undo_depth(), depth + 1);
    c.call("editor.undo", json!({}));
    assert!(
        !c.app
            .world()
            .resource::<regia_editor::matgraph_editor::MatGraphEditor>()
            .doc
            .graph
            .nodes
            .contains_key(name)
    );
    let _ = std::fs::remove_dir_all(project);
}

#[test]
fn log12_variable_read_write_placement_and_input_promotion_are_single_undo_steps() {
    let project = regia_test_utils::unique_temp_dir("log12_variables");
    let mut c = Client::new(&project);
    c.call("editor.logic_open", json!({"create":true}));
    c.call(
        "editor.logic_variable_set",
        json!({"scope":"local", "name":"count", "default":7}),
    );
    let before = c.app.world().resource::<UndoStack>().undo_depth();
    let read = c.call(
        "editor.logic_variable_node",
        json!({"scope":"local","name":"count","mode":"read","at":[11.0,22.0]}),
    );
    let write = c.call(
        "editor.logic_variable_node",
        json!({"scope":"local","name":"count","mode":"write","at":[33.0,44.0]}),
    );
    assert_ne!(read["node"], write["node"]);
    assert_eq!(c.app.world().resource::<UndoStack>().undo_depth(), before + 2);
    let node = write["node"].as_u64().expect("write id");
    let promoted = c.call(
        "editor.logic_promote_input",
        json!({"node":node,"input":"value","name":"amount"}),
    );
    assert_eq!(promoted["key"], "local/amount");
    let e = c
        .app
        .world()
        .resource::<regia_editor::logic_graph_editor::LogicEditor>();
    assert_eq!(
        e.doc
            .locals
            .iter()
            .find(|v| v.name == "amount")
            .expect("local")
            .default,
        regia_ai::state_tree::Literal::Int(7)
    );
    assert_eq!(c.app.world().resource::<UndoStack>().undo_depth(), before + 3);
    c.call("editor.undo", json!({}));
    assert!(
        !c.app
            .world()
            .resource::<regia_editor::logic_graph_editor::LogicEditor>()
            .doc
            .locals
            .iter()
            .any(|v| v.name == "amount")
    );
    c.call("editor.undo", json!({}));
    c.call("editor.undo", json!({}));
    assert!(
        c.app
            .world()
            .resource::<regia_editor::logic_graph_editor::LogicEditor>()
            .doc
            .nodes
            .is_empty()
    );
    let _ = std::fs::remove_dir_all(project);
}

#[test]
fn log13_new_graph_hints_disappear_on_save_and_used_event_survives() {
    let project = regia_test_utils::unique_temp_dir("log13_starters");
    let mut c = Client::new(&project);
    c.call(
        "editor.logic_open",
        json!({"create":true,"path":"hints.logic.ron"}),
    );
    let state = c.call("editor.logic_state", json!({}));
    assert_eq!(state["starters"].as_array().expect("starter hints").len(), 2);
    assert!(state["nodes"].as_array().expect("authored nodes").is_empty());
    c.call("editor.logic_starter", json!({"event":"start"}));
    c.call("editor.logic_save", json!({}));
    let state = c.call("editor.logic_state", json!({}));
    assert!(state["starters"].as_array().expect("hints hidden").is_empty());
    let def =
        LogicGraphDef::from_ron(&std::fs::read_to_string(project.join("hints.logic.ron")).expect("saved"))
            .expect("parse");
    assert_eq!(def.rules.len(), 1);
    assert_eq!(def.rules[0].event, regia_ai::logic::LogicEvent::Start);
    c.call("editor.logic_open", json!({"path":"hints.logic.ron"}));
    assert!(
        c.call("editor.logic_state", json!({}))["starters"]
            .as_array()
            .expect("no new hints")
            .is_empty()
    );
    let _ = std::fs::remove_dir_all(project);
}

#[test]
fn log12_promotion_preserves_each_literal_type_and_rejects_atomically() {
    use regia_ai::logic::{Binding, LocalDef};
    use regia_ai::logic_edit::{LogicNodeKind, LogicOp};
    use regia_ai::state_tree::Literal;
    use regia_editor::logic_graph_editor::LogicEditor;
    let project = regia_test_utils::unique_temp_dir("log12_promote_types");
    let mut c = Client::new(&project);
    c.call("editor.logic_open", json!({"create":true}));
    for (index, value) in [
        Literal::Bool(true),
        Literal::Int(-9),
        Literal::Float(2.5),
        Literal::String("open".into()),
    ]
    .into_iter()
    .enumerate()
    {
        let add = LogicOp::AddAction {
            task: "logic::SetBlackboard".into(),
            set: std::collections::BTreeMap::from([("value".into(), Binding::Literal(value.clone()))]),
            id: None,
            at: None,
        };
        let added = c.call(
            "editor.logic_edit",
            json!({"ops":[serde_json::to_value(add).expect("op")]}),
        );
        let node = added["created"][0].as_u64().expect("node") as u32;
        let name = format!("value_{index}");
        let depth = c.app.world().resource::<UndoStack>().undo_depth();
        c.call(
            "editor.logic_promote_input",
            json!({"node":node,"input":"value","name":name}),
        );
        let e = c.app.world().resource::<LogicEditor>();
        assert!(e.doc.locals.contains(&LocalDef {
            name: name.clone(),
            default: value.clone()
        }));
        assert!(
            matches!(&e.doc.nodes[&node].kind,LogicNodeKind::Action{set,..} if set["value"]==Binding::BbRef(format!("local/{name}")))
        );
        assert_eq!(c.app.world().resource::<UndoStack>().undo_depth(), depth + 1);
        let before = c.app.world().resource::<LogicEditor>().doc.clone();
        assert_eq!(
            reason(
                &c.try_call(
                    "editor.logic_promote_input",
                    json!({"node":node,"input":"value","name":name})
                )
                .expect_err("collision")
            ),
            "duplicate_name"
        );
        assert_eq!(c.app.world().resource::<LogicEditor>().doc, before);
        assert_eq!(c.app.world().resource::<UndoStack>().undo_depth(), depth + 1);
        c.call("editor.undo", json!({}));
        assert!(
            matches!(&c.app.world().resource::<LogicEditor>().doc.nodes[&node].kind,LogicNodeKind::Action{set,..} if set["value"]==Binding::Literal(value))
        );
    }
    let before = c.app.world().resource::<LogicEditor>().doc.clone();
    let depth = c.app.world().resource::<UndoStack>().undo_depth();
    for params in [
        json!({"node":999999,"input":"value"}),
        json!({"node":1,"input":"flow"}),
        json!({"node":1,"input":"value","name":"bad/name"}),
    ] {
        assert!(c.try_call("editor.logic_promote_input", params).is_err());
        assert_eq!(c.app.world().resource::<LogicEditor>().doc, before);
        assert_eq!(c.app.world().resource::<UndoStack>().undo_depth(), depth);
    }
    let _ = std::fs::remove_dir_all(project);
}

#[test]
fn mat17_invalid_bindings_and_positions_leave_map_and_history_unchanged() {
    let project = regia_test_utils::unique_temp_dir("mat17_refusals");
    let mut c = Client::new(&project);
    c.call("editor.matgraph_open", json!({"create":true}));
    let before = c.call("editor.matgraph_key_click", json!({}));
    let depth = c.app.world().resource::<UndoStack>().undo_depth();
    for (params, code) in [
        (json!({"key":"Ctrl+A","kind":"Add"}), "bad_key"),
        (json!({"key":"Q","kind":"NoSuchKind"}), "bad_kind"),
        (json!({"key":"Q","at":[1.0,2.0]}), "unbound_key"),
        (json!({"key":"A","at":[1e100,0.0]}), "bad_position"),
        (json!({"key":"A","kind":"Add","at":[0.0,0.0]}), "bad_params"),
    ] {
        assert_eq!(
            reason(
                &c.try_call("editor.matgraph_key_click", params)
                    .expect_err("refused")
            ),
            code
        );
        assert_eq!(c.call("editor.matgraph_key_click", json!({})), before);
        assert_eq!(c.app.world().resource::<UndoStack>().undo_depth(), depth);
    }
    let _ = std::fs::remove_dir_all(project);
}

#[test]
fn log13_unused_hints_never_serialize_and_failed_saves_keep_them() {
    let project = regia_test_utils::unique_temp_dir("log13_unused");
    let mut c = Client::new(&project);
    c.call("editor.logic_open", json!({"create":true}));
    assert!(c.try_call("editor.logic_save", json!({})).is_err());
    assert_eq!(
        c.call("editor.logic_state", json!({}))["starters"]
            .as_array()
            .expect("hints")
            .len(),
        2
    );
    let depth = c.app.world().resource::<UndoStack>().undo_depth();
    c.call("editor.logic_save", json!({"path":"unused.logic.ron"}));
    assert_eq!(
        c.app.world().resource::<UndoStack>().undo_depth(),
        depth,
        "hiding hints is view state"
    );
    let saved =
        LogicGraphDef::from_ron(&std::fs::read_to_string(project.join("unused.logic.ron")).expect("saved"))
            .expect("parse");
    assert!(saved.rules.is_empty());
    assert!(
        c.call("editor.logic_state", json!({}))["starters"]
            .as_array()
            .expect("no hints")
            .is_empty()
    );
    assert_eq!(
        reason(
            &c.try_call("editor.logic_starter", json!({"event":"tick"}))
                .expect_err("no hint")
        ),
        "hint_unavailable"
    );
    let _ = std::fs::remove_dir_all(project);
}

#[test]
fn log12_variable_gestures_save_reopen_and_execute_the_authored_rule() {
    let project = regia_test_utils::unique_temp_dir("log12_runtime");
    let mut c = Client::new(&project);
    c.call(
        "editor.logic_open",
        json!({"create":true,"path":"variables.logic.ron"}),
    );
    c.call(
        "editor.logic_variable_set",
        json!({"scope":"local","name":"count","default":7}),
    );
    let read = c.call(
        "editor.logic_variable_node",
        json!({"scope":"local","name":"count","mode":"read","at":[240.0,0.0]}),
    )["node"]
        .clone();
    let write = c.call(
        "editor.logic_variable_node",
        json!({"scope":"local","name":"count","mode":"write","at":[480.0,0.0]}),
    )["node"]
        .clone();
    c.call(
        "editor.logic_promote_input",
        json!({"node":write,"input":"value","name":"amount"}),
    );
    c.call(
        "editor.logic_variable_set",
        json!({"scope":"local","name":"amount","default":9}),
    );
    let start = c.call("editor.logic_starter", json!({"event":"start"}))["node"].clone();
    c.call(
        "editor.logic_edit",
        json!({"ops":[{"op":"connect","from":start,"to":read},{"op":"connect","from":read,"to":write}]}),
    );
    assert_eq!(c.call("editor.logic_validate", json!({}))["valid"], true);
    c.call("editor.logic_save", json!({}));
    c.call("editor.logic_open", json!({"path":"variables.logic.ron"}));
    let def = LogicGraphDef::from_ron(
        &std::fs::read_to_string(project.join("variables.logic.ron")).expect("saved"),
    )
    .expect("parse");
    assert_eq!(def.rules.len(), 1);
    let graph = LogicGraph::compile(&def, &BtTaskRegistry::default()).expect("compile");
    let entity = c
        .app
        .world_mut()
        .spawn((graph, Blackboard::new(), LogicInbox::default()))
        .id();
    c.app.world_mut().run_schedule(FixedUpdate);
    let status = c.call("logic.status", json!({"entity":entity.to_bits()}));
    assert_eq!(status["locals"]["count"], 9, "{status}");
    assert_eq!(status["rules"][0]["fires"], 1, "{status}");
    let _ = std::fs::remove_dir_all(project);
}

#[test]
fn log12_promotes_referenced_entity_defaults_and_sanitizes_automatic_names() {
    use regia_ai::logic::Binding;
    use regia_ai::logic_edit::LogicOp;
    let project = regia_test_utils::unique_temp_dir("log12_reference");
    let mut c = Client::new(&project);
    c.call("editor.logic_open", json!({"create":true}));
    c.call(
        "editor.logic_variable_set",
        json!({"scope":"entity","name":"speed","type":"float","default":2.5}),
    );
    let op = LogicOp::AddAction {
        task: "custom::Task".into(),
        set: std::collections::BTreeMap::from([("move/speed".into(), Binding::BbRef("entity/speed".into()))]),
        id: None,
        at: None,
    };
    let node = c.call(
        "editor.logic_edit",
        json!({"ops":[serde_json::to_value(op).expect("op")]}),
    )["created"][0]
        .clone();
    let promoted = c.call(
        "editor.logic_promote_input",
        json!({"node":node,"input":"move/speed"}),
    );
    assert_eq!(promoted["key"], "local/move_speed");
    let vars = c.call("editor.logic_variables", json!({}));
    assert!(
        vars["variables"]
            .as_array()
            .expect("variables")
            .iter()
            .any(|v| v["name"] == "move_speed" && v["type"] == "float" && v["default"] == 2.5)
    );
    let _ = std::fs::remove_dir_all(project);
}

#[test]
fn log13_agent_hint_connections_and_palette_targets_are_single_undo_steps() {
    use regia_editor::logic_graph_editor::LogicEditor;
    let project = regia_test_utils::unique_temp_dir("log13_connections");
    let mut c = Client::new(&project);
    c.call("editor.logic_open", json!({"create":true}));
    let target = c.call("editor.logic_edit", json!({"ops":[{"op":"add_condition"}]}))["created"][0].clone();
    let depth = c.app.world().resource::<UndoStack>().undo_depth();
    let linked = c.call("editor.logic_starter", json!({"event":"tick","to":target}));
    assert_eq!(linked["target"], target);
    assert_eq!(c.app.world().resource::<LogicEditor>().doc.wires.len(), 1);
    assert_eq!(c.app.world().resource::<UndoStack>().undo_depth(), depth + 1);
    c.call("editor.undo", json!({}));
    assert_eq!(c.app.world().resource::<LogicEditor>().doc.nodes.len(), 1);
    assert!(c.app.world().resource::<LogicEditor>().doc.wires.is_empty());
    let added = c.call(
        "editor.logic_starter",
        json!({"event":"tick","add":{"op":"add_action","task":"logic::SetBlackboard"},"at":[480.0,160.0]}),
    );
    assert_ne!(added["node"], added["target"]);
    assert_eq!(c.app.world().resource::<LogicEditor>().doc.nodes.len(), 3);
    assert_eq!(c.app.world().resource::<UndoStack>().undo_depth(), depth + 1);
    c.call("editor.undo", json!({}));
    assert_eq!(c.app.world().resource::<LogicEditor>().doc.nodes.len(), 1);
    let before = c.app.world().resource::<LogicEditor>().doc.clone();
    assert_eq!(
        reason(
            &c.try_call(
                "editor.logic_starter",
                json!({"event":"tick","to":target,"add":{"op":"add_condition"},"at":[0.0,0.0]})
            )
            .expect_err("exclusive targets")
        ),
        "bad_params"
    );
    assert_eq!(c.app.world().resource::<LogicEditor>().doc, before);
    assert_eq!(c.app.world().resource::<UndoStack>().undo_depth(), depth);
    let _ = std::fs::remove_dir_all(project);
}

#[test]
fn log12_variable_drops_resolve_each_scope_and_refuse_world_containers() {
    use regia_ai::logic::Binding;
    use regia_ai::logic_edit::LogicNodeKind;
    use regia_ai::state_tree::{Condition, Literal};
    use regia_editor::logic_graph_editor::LogicEditor;
    let project = regia_test_utils::unique_temp_dir("log12_drop_scopes");
    let mut c = Client::new(&project);
    c.call("editor.logic_open", json!({"create":true}));
    for (scope, name, key) in [
        ("local", "count", "local/count"),
        ("entity", "count", "count"),
        ("world", "shared/count", "world/shared/count"),
    ] {
        c.call(
            "editor.logic_variable_set",
            json!({"scope":scope,"name":name,"type":"int","default":11}),
        );
        for mode in ["read", "write"] {
            let before = c.app.world().resource::<LogicEditor>().doc.clone();
            let depth = c.app.world().resource::<UndoStack>().undo_depth();
            let added = c.call(
                "editor.logic_variable_node",
                json!({"scope":scope,"name":name,"mode":mode,"at":[15.0,25.0]}),
            );
            let id = added["node"].as_u64().expect("node") as u32;
            let node = &c.app.world().resource::<LogicEditor>().doc.nodes[&id];
            assert_eq!(node.pos, [15.0, 25.0]);
            if mode == "read" {
                assert_eq!(
                    node.kind,
                    LogicNodeKind::Condition {
                        condition: Condition::Has(key.into())
                    }
                );
            } else {
                assert!(matches!(&node.kind, LogicNodeKind::Action {set,..}
                    if set["key"] == Binding::Literal(Literal::String(key.into()))
                    && set["value"] == Binding::Literal(Literal::Int(11))));
            }
            assert_eq!(c.app.world().resource::<UndoStack>().undo_depth(), depth + 1);
            c.call("editor.undo", json!({}));
            assert_eq!(c.app.world().resource::<LogicEditor>().doc, before);
        }
    }
    let before = c.app.world().resource::<LogicEditor>().doc.clone();
    let depth = c.app.world().resource::<UndoStack>().undo_depth();
    let error = c
        .try_call(
            "editor.logic_variable_node",
            json!({
                "scope":"world","name":"shared","mode":"read","at":[0.0,0.0]
            }),
        )
        .expect_err("board is not a variable");
    assert_eq!(reason(&error), "bad_variable");
    assert_eq!(c.app.world().resource::<LogicEditor>().doc, before);
    assert_eq!(c.app.world().resource::<UndoStack>().undo_depth(), depth);
    let _ = std::fs::remove_dir_all(project);
}

#[test]
fn mat17_default_keys_place_each_common_kind_with_global_undo_and_redo() {
    use regia_editor::matgraph_editor::MatGraphEditor;
    let project = regia_test_utils::unique_temp_dir("mat17_default_kinds");
    let mut c = Client::new(&project);
    c.call("editor.matgraph_open", json!({"create":true}));
    for (key, kind) in [("V", "Float"), ("A", "Add"), ("M", "Mul"), ("T", "Sample")] {
        let before = c.app.world().resource::<UndoStack>().undo_depth();
        let added = c.call("editor.matgraph_key_click", json!({"key":key,"at":[64.0,-32.0]}));
        let name = added["node"].as_str().expect("node");
        let e = c.app.world().resource::<MatGraphEditor>();
        assert_eq!(e.doc.graph.nodes[name].kind(), kind);
        assert_eq!(e.doc.positions().get(name), Some(&[64.0, -32.0]));
        assert_eq!(c.app.world().resource::<UndoStack>().undo_depth(), before + 1);
        c.call("editor.undo", json!({}));
        assert!(
            !c.app
                .world()
                .resource::<MatGraphEditor>()
                .doc
                .graph
                .nodes
                .contains_key(name)
        );
        c.call("editor.redo", json!({}));
        assert_eq!(
            c.app.world().resource::<MatGraphEditor>().doc.graph.nodes[name].kind(),
            kind
        );
        c.call("editor.undo", json!({}));
    }
    let _ = std::fs::remove_dir_all(project);
}

#[test]
fn behavior_tree_canvas_projects_ordered_cards_and_modifier_stacks() {
    let dir = regia_test_utils::TempDir::new("regia-bt-canvas");
    let mut client = Client::new(&dir);
    client.call("editor.bt_open", json!({ "create": true }));
    client.call(
        "editor.bt_edit",
        json!({ "ops": [
            { "op": "add_node", "kind": "sequence" },
            { "op": "add_node", "kind": "timeout", "parent": 0 },
            { "op": "add_node", "kind": "repeat", "parent": 1 },
            { "op": "add_node", "kind": "condition", "parent": 0, "index": 0, "key": "ready" },
            { "op": "add_node", "kind": "compare", "parent": 0, "index": 1, "key": "health" },
            { "op": "add_node", "kind": "leaf", "parent": 2 },
            { "op": "add_node", "kind": "condition", "parent": 0, "key": "finished" },
            { "op": "add_node", "kind": "selector" },
            { "op": "add_node", "kind": "leaf", "parent": 7 }
        ] }),
    );

    let before = client.call("editor.bt_state", json!({ "ron": true }));
    let canvas = client.call("editor.bt_canvas", json!({}));
    assert_eq!(canvas["revision"], before["revision"]);
    assert_eq!(canvas["root"], 0);
    assert_eq!(
        canvas["cards"],
        json!([
            { "node": 0, "order": 1, "parent": null, "row": 0, "column": 1, "modifiers": [] },
            { "node": 5, "order": 6, "parent": 0, "row": 1, "column": 0, "modifiers": [
                { "node": 3, "order": 2 }, { "node": 4, "order": 3 },
                { "node": 1, "order": 4 }, { "node": 2, "order": 5 }
            ] },
            { "node": 6, "order": 7, "parent": 0, "row": 1, "column": 2, "modifiers": [] },
            { "node": 7, "order": null, "parent": null, "row": 0, "column": 4, "modifiers": [] },
            { "node": 8, "order": null, "parent": 7, "row": 1, "column": 4, "modifiers": [] }
        ])
    );
    assert_eq!(client.call("editor.bt_state", json!({ "ron": true })), before);

    client.call(
        "editor.bt_edit",
        json!({ "ops": [{ "op": "reorder", "parent": 0, "from": 1, "to": 0 }] }),
    );
    let reordered = client.call("editor.bt_canvas", json!({}));
    assert_eq!(
        reordered["cards"][1]["modifiers"][0],
        json!({ "node": 4, "order": 2 })
    );
    client.call("editor.undo", json!({}));
    assert_eq!(
        client.call("editor.bt_canvas", json!({}))["cards"],
        canvas["cards"]
    );
}

#[test]
fn behavior_tree_canvas_declared_key_pick_rejects_unknown_keys_and_undoes() {
    let dir = regia_test_utils::TempDir::new("regia-bt-keys");
    let mut client = Client::new(&dir);
    client.call("editor.bt_open", json!({ "create": true }));
    client.call(
        "editor.bt_edit",
        json!({ "ops": [
            { "op": "add_node", "kind": "condition", "key": "legacy" },
            { "op": "add_node", "kind": "compare", "key": "health", "literal": { "bool": true } }
        ] }),
    );

    let params = json!({ "node": 0, "field": "key", "key": "ready" });
    let before = client.call("editor.bt_state", json!({ "ron": true }));
    let depth = client.app.world().resource::<UndoStack>().undo_depth();
    let err = client
        .try_call("editor.bt_set_key", params.clone())
        .expect_err("undeclared key");
    assert_eq!(reason(&err), "unknown_blackboard_key");

    let catalog = client.call(
        "editor.bt_key_catalog",
        json!({ "keys": ["ready", "minimum", "ready"] }),
    );
    assert_eq!(catalog, json!({ "keys": ["minimum", "ready"], "applied": false }));
    assert_eq!(
        client.call("editor.bt_canvas", json!({}))["keys"],
        catalog["keys"]
    );
    assert_eq!(client.call("editor.bt_state", json!({ "ron": true })), before);
    assert_eq!(client.app.world().resource::<UndoStack>().undo_depth(), depth);
    let err = client
        .try_call("editor.bt_key_catalog", json!({ "keys": [""] }))
        .expect_err("empty declaration");
    assert_eq!(reason(&err), "bad_blackboard_keys");
    assert_eq!(
        client.call("editor.bt_canvas", json!({}))["keys"],
        catalog["keys"]
    );

    let changed = client.call("editor.bt_set_key", params.clone());
    let repeated = client.call("editor.bt_set_key", params);
    assert_eq!(changed["applied"], true);
    assert_eq!(repeated["applied"], false);
    assert_eq!(repeated["revision"], changed["revision"]);
    assert_eq!(client.app.world().resource::<UndoStack>().undo_depth(), depth + 1);
    assert_eq!(
        client.call("editor.bt_state", json!({}))["nodes"][0]["key"],
        "ready"
    );
    let err = client
        .try_call(
            "editor.bt_set_key",
            json!({ "node": 0, "field": "key", "key": "Ready" }),
        )
        .expect_err("key names are case sensitive");
    assert_eq!(reason(&err), "unknown_blackboard_key");
    assert_eq!(client.app.world().resource::<UndoStack>().undo_depth(), depth + 1);

    client.call("editor.undo", json!({}));
    assert_eq!(
        client.call("editor.bt_state", json!({ "ron": true }))["ron"],
        before["ron"]
    );
    assert_eq!(
        client.call("editor.bt_canvas", json!({}))["keys"],
        catalog["keys"]
    );
    client.call("editor.redo", json!({}));
    assert_eq!(
        client.call("editor.bt_state", json!({}))["nodes"][0]["key"],
        "ready"
    );

    let rhs = |key| json!({ "node": 1, "field": "rhs_key", "key": key });
    client.call("editor.bt_set_key", rhs("minimum"));
    let assigned = client.call("editor.bt_state", json!({}));
    assert_eq!(assigned["nodes"][1]["rhs_key"], "minimum");
    assert!(assigned["nodes"][1]["literal"].is_null());
    client.call("editor.undo", json!({}));
    let restored = client.call("editor.bt_state", json!({}));
    assert_eq!(restored["nodes"][1]["rhs_key"], "");
    assert_eq!(restored["nodes"][1]["literal"], json!({ "bool": true }));
    client.call("editor.redo", json!({}));
    client.call("editor.bt_set_key", rhs(""));
    assert_eq!(
        client.call("editor.bt_state", json!({}))["nodes"][1]["rhs_key"],
        ""
    );

    let schema = client.call("agent.schema", json!({ "method": "editor.bt_set_key" }));
    let params = &schema["methods"][0]["params"];
    assert_eq!(params["required"], json!(["node", "field", "key"]));
    assert_eq!(params["properties"]["field"]["enum"], json!(["key", "rhs_key"]));
    let schema = client.call("agent.schema", json!({ "method": "editor.bt_key_catalog" }));
    assert_eq!(
        schema["methods"][0]["params"]["properties"]["keys"]["items"]["type"],
        "string"
    );
    let guide = client.call("agent.guide", json!({ "topic": "behavior-tree-editor" }));
    let text = guide["text"].as_str().expect("guide text");
    for method in ["editor.bt_canvas", "editor.bt_key_catalog", "editor.bt_set_key"] {
        assert!(
            text.contains(method),
            "{method} must be discoverable in the guide"
        );
    }

    let path = "keys.bt.ron";
    client.call("editor.bt_save", json!({ "path": path }));
    client.call("editor.bt_open", json!({ "path": path }));
    assert_eq!(
        client.call("editor.bt_state", json!({}))["nodes"][0]["key"],
        "ready"
    );
    assert_eq!(client.call("editor.bt_canvas", json!({}))["keys"], json!([]));
}
