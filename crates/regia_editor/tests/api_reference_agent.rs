// SPDX-License-Identifier: MPL-2.0
//! The API reference's agent surface through the dispatcher (HLP-05, ADR-13556,
//! `book/agents/api-reference.md`): `editor.api_reference`, `editor.api_reference_search`,
//! `editor.api_reference_entry`, `editor.api_reference_find` and `editor.api_reference_copy`.

use regia_agent::protocol::{Request, RpcError};
use regia_agent::server::Inbound;
use regia_app::prelude::*;
use regia_ecs::attrs::EditorStatus;
use regia_editor::agent_ext;
use regia_editor::api_reference::ApiReference;
use regia_editor::command::UndoStack;
use regia_editor::editor_prefs::EditorConfigPaths;
use serde_json::{Value, json};

/// A component with a deprecated field, documented by its doc comments.
#[derive(Component, Reflect, Default)]
#[reflect(Component, Default)]
#[reflect(@EditorStatus::Experimental)]
struct HatchDoor {
    /// How fast the hatch swings open, in degrees per second.
    swing_speed: f32,
    /// The old latch angle.
    #[reflect(@EditorStatus::Deprecated)]
    latch_angle: f32,
}

struct Rig {
    app: App,
    inbox: crossbeam_channel::Sender<Inbound>,
    next: u64,
}

impl Rig {
    fn new() -> Self {
        let project = regia_test_utils::unique_temp_dir("api-reference-agent");
        let config = regia_test_utils::unique_temp_dir("api-reference-agent-config");
        std::fs::create_dir_all(&project).expect("project");
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        app.add_plugins(regia_scene::ScenePlugin);
        app.register_type::<HatchDoor>();
        app.init_resource::<UndoStack>();
        app.insert_resource(EditorConfigPaths::at(&config));
        app.insert_resource(regia_agent::AgentSettings {
            project_dir: Some(project),
        });
        app.add_plugins(regia_agent::AgentPlugin);
        agent_ext::install(app.world_mut());
        app.finish_plugins();
        app.update();
        let (inbox, requests) = crossbeam_channel::unbounded::<Inbound>();
        app.world_mut().insert_resource(regia_agent::AgentInbox(requests));
        let mut permissions = regia_agent::AgentPermissions::default();
        permissions.config.rate_limit_per_second = 10_000;
        app.world_mut().insert_resource(permissions);
        Self { app, inbox, next: 0 }
    }

    fn send(&mut self, method: &str, params: Value) -> Result<Value, RpcError> {
        self.next += 1;
        let (reply, answer) = crossbeam_channel::bounded(1);
        self.inbox
            .send(Inbound {
                request: Request {
                    jsonrpc: "2.0".into(),
                    id: Some(json!(self.next)),
                    method: method.into(),
                    params,
                },
                reply,
            })
            .expect("inbox");
        self.app.update();
        let response = answer.try_recv().expect("response within one frame");
        match response.error {
            Some(error) => Err(error),
            None => Ok(response.result.expect("result")),
        }
    }

    fn call(&mut self, method: &str, params: Value) -> Value {
        self.send(method, params)
            .unwrap_or_else(|err| panic!("{method}: {err:?}"))
    }

    fn refusal(&mut self, method: &str, params: Value) -> String {
        let err = self.send(method, params).expect_err("the call is refused");
        err.data
            .as_ref()
            .and_then(|d| d["code"].as_str())
            .unwrap_or("")
            .to_owned()
    }

    fn undo_revision(&self) -> u64 {
        self.app.world().resource::<UndoStack>().revision()
    }
}

fn hit_ids(result: &Value) -> Vec<String> {
    result["groups"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|g| g["entries"].as_array().cloned().unwrap_or_default())
        .filter_map(|e| e["id"].as_str().map(str::to_owned))
        .collect()
}

#[test]
fn hlp05_search_groups_agent_methods_types_and_lua_by_kind() {
    let mut rig = Rig::new();
    let found = rig.call("editor.api_reference_search", json!({ "query": "hatch" }));
    let kinds: Vec<&str> = found["groups"]
        .as_array()
        .expect("groups")
        .iter()
        .filter_map(|g| g["kind"].as_str())
        .collect();
    assert_eq!(kinds, ["component", "field"], "{found}");
    let ids = hit_ids(&found);
    let door = ids
        .iter()
        .find(|id| id.ends_with("::HatchDoor"))
        .expect("the component is listed")
        .clone();
    assert_eq!(found["best"], json!(door));
    assert!(ids.contains(&format!("{door}.swing_speed")), "{found}");

    let methods = rig.call(
        "editor.api_reference_search",
        json!({ "query": "api_reference", "kind": "agent_method", "limit": 2 }),
    );
    assert_eq!(methods["total"], 5, "{methods}");
    assert_eq!(methods["truncated"], true);
    assert_eq!(hit_ids(&methods).len(), 2);
    assert_eq!(methods["groups"][0]["count"], 5);

    let builtin = rig.call("editor.api_reference_search", json!({ "query": ".play.pause(" }));
    assert_eq!(builtin["best"], "agent:play.pause", "{builtin}");

    let lua = rig.call("editor.api_reference_search", json!({ "query": "on_update" }));
    assert_eq!(lua["best"], "lua:on_update", "{lua}");

    assert!(
        rig.send("editor.api_reference_search", json!({ "query": 3 }))
            .is_err()
    );
    assert!(
        rig.send(
            "editor.api_reference_search",
            json!({ "query": "x", "limit": -1 })
        )
        .is_err()
    );
}

#[test]
fn hlp05_entry_pages_carry_docs_badges_examples_and_members() {
    let mut rig = Rig::new();
    let found = rig.call(
        "editor.api_reference_search",
        json!({ "query": "HatchDoor", "kind": "component" }),
    );
    let door = found["best"].as_str().expect("best").to_owned();
    let page = rig.call("editor.api_reference_entry", json!({ "id": door }));
    assert_eq!(page["kind"], "component");
    assert_eq!(page["badges"], json!(["experimental"]));
    assert_eq!(page["example"], Value::Null);
    assert_eq!(page["members"].as_array().map(Vec::len), Some(2), "{page}");
    let latch = rig.call(
        "editor.api_reference_entry",
        json!({ "id": format!("{door}.latch_angle") }),
    );
    assert_eq!(latch["badges"], json!(["deprecated"]));
    assert_eq!(latch["parent"], json!(door));
    let swing = rig.call(
        "editor.api_reference_entry",
        json!({ "id": format!("{door}.swing_speed") }),
    );
    assert!(
        swing["summary"]
            .as_str()
            .unwrap_or("")
            .contains("degrees per second"),
        "{swing}"
    );

    let method = rig.call(
        "editor.api_reference_entry",
        json!({ "id": "agent:editor.api_reference_find" }),
    );
    assert_eq!(method["keywords"], json!(["editor_api_reference_find"]));
    let example: Value = serde_json::from_str(method["example"].as_str().expect("example")).expect("JSON");
    assert_eq!(example["method"], "editor.api_reference_find");
    assert!(
        method["details"]
            .as_array()
            .expect("details")
            .iter()
            .any(|d| d == "permission: edit_scene"),
        "{method}"
    );

    assert_eq!(
        rig.refusal("editor.api_reference_entry", json!({ "id": "agent:nope" })),
        "api_entry_not_found"
    );
    assert!(rig.send("editor.api_reference_entry", json!({})).is_err());
}

#[test]
fn hlp05_panel_state_find_and_copy_stay_off_the_undo_stack() {
    let mut rig = Rig::new();
    let undo = rig.undo_revision();
    assert_eq!(
        rig.refusal("editor.api_reference_find", json!({ "text": "x" })),
        "api_page_not_open"
    );
    assert_eq!(
        rig.refusal("editor.api_reference_copy", json!({})),
        "api_page_not_open"
    );

    let state = rig.call(
        "editor.api_reference",
        json!({ "query": "spawn", "kind": "lua_function", "page": "lua:regia.spawn" }),
    );
    assert_eq!(state["open"], true);
    assert_eq!(state["kind"], "lua_function");
    assert_eq!(state["page"], "lua:regia.spawn");
    assert_eq!(state["results"]["best"], "lua:regia.spawn", "{state}");
    assert_eq!(state["find"]["label"], "hidden");

    let first = rig.call("editor.api_reference_find", json!({ "text": "Spawn" }));
    let count = first["count"].as_u64().expect("count");
    assert!(count >= 2, "{first}");
    assert_eq!(first["current"], 1);
    assert_eq!(first["label"], "match_of");
    let range = first["range"].as_array().expect("range");
    assert_eq!(range.len(), 2);
    let mut current = 1;
    for _ in 0..count {
        current = rig.call("editor.api_reference_find", json!({}))["current"]
            .as_u64()
            .expect("current");
    }
    assert_eq!(current, 1, "stepping count times wraps back to the first match");
    let back = rig.call("editor.api_reference_find", json!({ "previous": true }));
    assert_eq!(back["current"], count);
    let none = rig.call("editor.api_reference_find", json!({ "text": "zzqx" }));
    assert_eq!(none["label"], "no_match");
    assert_eq!(none["range"], Value::Null);

    let copied = rig.call("editor.api_reference_copy", json!({}));
    assert_eq!(copied["id"], "lua:regia.spawn");
    assert!(copied["text"].as_str().unwrap_or("").contains("regia.spawn("));
    let copy_call = rig.call(
        "editor.api_reference_copy",
        json!({ "id": "agent:editor.api_reference" }),
    );
    let call: Value = serde_json::from_str(copy_call["text"].as_str().expect("text")).expect("JSON");
    assert_eq!(call["method"], "editor.api_reference");
    assert_eq!(
        rig.refusal("editor.api_reference_copy", json!({ "id": "lua:nope" })),
        "api_entry_not_found"
    );
    let pending = rig.app.world_mut().resource_mut::<ApiReference>().take_copy();
    assert_eq!(pending, copy_call["text"].as_str().map(str::to_owned));

    let cleared = rig.call("editor.api_reference", json!({ "kind": null }));
    assert_eq!(cleared["kind"], Value::Null);
    assert_eq!(cleared["query"], "spawn");
    let closed = rig.call("editor.api_reference", json!({ "open": false }));
    assert_eq!(closed["open"], false);
    assert_eq!(
        rig.refusal("editor.api_reference", json!({ "page": "lua:nope" })),
        "api_entry_not_found"
    );
    assert!(
        rig.send("editor.api_reference", json!({ "kind": "class" }))
            .is_err()
    );
    assert_eq!(rig.undo_revision(), undo, "the reference is view state");
}

#[test]
fn hlp05_field_context_help_opens_the_field_page() {
    let mut rig = Rig::new();
    let undo = rig.undo_revision();
    let found = rig.call(
        "editor.api_reference_search",
        json!({ "query": "HatchDoor", "kind": "component" }),
    );
    let door = found["best"].as_str().expect("best").to_owned();
    let short = door.rsplit("::").next().unwrap_or(&door).to_owned();

    let state = rig.call(
        "editor.api_reference",
        json!({ "field": { "component": short, "path": "swing_speed" } }),
    );
    assert_eq!(state["open"], true, "{state}");
    assert_eq!(state["page"], json!(format!("{door}.swing_speed")));

    let type_path = door.strip_prefix("type:").unwrap_or(&door).to_owned();
    let component = rig.call(
        "editor.api_reference",
        json!({ "field": { "component": type_path, "path": "missing" } }),
    );
    assert_eq!(
        component["page"],
        json!(door),
        "an unknown field falls back to the component"
    );

    assert_eq!(
        rig.refusal(
            "editor.api_reference",
            json!({ "field": { "component": "NoSuchThing", "path": "x" } })
        ),
        "api_entry_not_found"
    );
    assert!(
        rig.send(
            "editor.api_reference",
            json!({ "field": "HatchDoor.swing_speed" })
        )
        .is_err()
    );
    assert!(
        rig.send("editor.api_reference", json!({ "field": { "path": "x" } }))
            .is_err()
    );
    assert_eq!(rig.undo_revision(), undo, "context help is view state");
}
