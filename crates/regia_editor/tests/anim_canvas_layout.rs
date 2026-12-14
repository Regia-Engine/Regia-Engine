// SPDX-License-Identifier: MPL-2.0
//! Exercise animation canvas layout against the registered editor agent methods.

use regia_agent::protocol::{INVALID_PARAMS, RpcError};
use regia_agent::{LocalReply, call_local};
use regia_app::prelude::World;
use regia_editor::command::UndoStack;
use serde_json::{Value, json};

fn world() -> World {
    let mut world = World::new();
    world.insert_resource(regia_app::Time::default());
    let mut permissions = regia_agent::AgentPermissions::default();
    permissions.config.rate_limit_per_second = 10_000;
    world.insert_resource(permissions);
    regia_editor::agent_ext::install(&mut world);
    world
}

fn call(world: &mut World, method: &str, params: Value) -> Result<Value, RpcError> {
    match call_local(world, method, params, None) {
        LocalReply::Done(result) => result,
        LocalReply::Pending(_) => panic!("{method} returned a deferred reply"),
    }
}

fn ok(world: &mut World, method: &str, params: Value) -> Value {
    call(world, method, params).unwrap_or_else(|error| panic!("{method}: {}", error.message))
}

fn layout(world: &mut World, params: Value) -> Value {
    ok(world, "editor.anim_canvas_layout", params)
}

#[test]
fn anim_canvas_layout_edits_preserve_undo_and_saved_graph_bytes() {
    let mut world = world();
    let dir = regia_test_utils::TempDir::new("anim-canvas-layout");
    let path = dir.path().join("test.animgraph.ron");
    ok(
        &mut world,
        "editor.anim_open",
        json!({ "create": true, "path": path }),
    );
    let clip = ok(
        &mut world,
        "editor.anim_add_node",
        json!({ "kind": "clip", "data": { "clip": "Idle" }, "pos": [10, 20] }),
    )["node"]
        .clone();
    ok(&mut world, "editor.anim_connect", json!({ "child": clip }));
    ok(&mut world, "editor.anim_save", json!({}));
    let sidecar = regia_editor::anim::layout_path(&path);
    let bytes = [
        std::fs::read(&path).expect("asset"),
        std::fs::read(&sidecar).expect("sidecar"),
    ];
    let depth = world.resource::<UndoStack>().undo_depth();

    let created = layout(
        &mut world,
        json!({ "op": "add_frame", "title": "Locomotion", "min": [0, 0], "max": [80, 80] }),
    );
    let id = &created["frame"];
    assert_eq!(
        created["frames"],
        json!([{ "id": id, "title": "Locomotion", "min": [0.0, 0.0], "max": [80.0, 80.0] }])
    );
    let updated = layout(
        &mut world,
        json!({ "op": "set_frame", "frame": id, "title": "Idle", "min": [10, 0], "max": [90, 80] }),
    );
    assert_eq!(updated["frames"][0]["title"], "Idle");
    assert_eq!(updated["frames"][0]["min"], json!([10.0, 0.0]));
    let routed = layout(
        &mut world,
        json!({ "op": "set_reroute", "wire": { "child": clip }, "points": [[30, 40], [50, 60]] }),
    );
    assert_eq!(
        routed["reroutes"][0]["points"],
        json!([[30.0, 40.0], [50.0, 60.0]])
    );
    let current = layout(&mut world, json!({ "op": "get" }));
    assert_eq!(current["reroutes"], routed["reroutes"]);
    assert_eq!(current["applied"], false);
    let schema = ok(
        &mut world,
        "agent.schema",
        json!({ "method": "editor.anim_canvas_layout" }),
    );
    let params = &schema["methods"][0]["params"];
    assert_eq!(params["required"], json!(["op"]));
    let keys = &params["properties"];
    assert_eq!(keys["scope"]["required"], json!(["machine", "state"]));
    assert_eq!(keys["wire"]["required"], json!(["child"]));
    assert_eq!(keys["points"]["items"]["maxItems"], 2);
    assert_eq!(ok(&mut world, "editor.anim_graph", json!({}))["dirty"], false);
    assert_eq!(world.resource::<UndoStack>().undo_depth(), depth);
    ok(&mut world, "editor.anim_save", json!({}));
    assert_eq!(std::fs::read(&path).expect("asset"), bytes[0]);
    assert_eq!(std::fs::read(&sidecar).expect("sidecar"), bytes[1]);

    let cleared = layout(
        &mut world,
        json!({ "op": "set_reroute", "wire": { "child": clip }, "points": [] }),
    );
    assert_eq!(cleared["reroutes"], json!([]));
    assert_eq!(
        layout(&mut world, json!({ "op": "remove_frame", "frame": id }))["frames"],
        json!([])
    );
    layout(
        &mut world,
        json!({ "op": "add_frame", "title": "Reopen", "min": [0, 0], "max": [80, 80] }),
    );
    ok(&mut world, "editor.anim_open", json!({ "path": path }));
    assert_eq!(layout(&mut world, json!({ "op": "get" }))["frames"], json!([]));
}

#[test]
fn anim_canvas_layout_validates_scope_and_drops_stale_wires() {
    let mut world = world();
    let sm = ok(
        &mut world,
        "editor.anim_add_node",
        json!({ "kind": "state_machine" }),
    )["node"]
        .clone();
    ok(
        &mut world,
        "editor.anim_state",
        json!({ "op": "add", "machine": sm, "name": "Idle" }),
    );
    let scope = json!({ "machine": sm, "state": "Idle" });
    let clip = ok(
        &mut world,
        "editor.anim_add_node",
        json!({ "kind": "clip", "scope": scope }),
    )["node"]
        .clone();
    let blend = ok(
        &mut world,
        "editor.anim_add_node",
        json!({ "kind": "blend", "scope": scope }),
    )["node"]
        .clone();
    ok(
        &mut world,
        "editor.anim_connect",
        json!({ "child": clip, "parent": blend, "slot": "a" }),
    );
    let wire = json!({ "child": clip, "parent": blend, "input": "a" });
    layout(
        &mut world,
        json!({ "op": "set_reroute", "scope": scope, "wire": wire, "points": [[10, 20]] }),
    );
    assert_eq!(layout(&mut world, json!({ "op": "get" }))["reroutes"], json!([]));
    let before = layout(&mut world, json!({ "op": "get", "scope": scope }));
    for params in [
        json!({ "op": "get", "scope": { "machine": sm, "state": "Missing" } }),
        json!({ "op": "get", "scope": { "machine": (1u64 << 32) + sm.as_u64().expect("id"), "state": "Idle" } }),
        json!({ "op": "set_reroute", "wire": wire, "points": [[0, 0]] }),
        json!({ "op": "set_reroute", "scope": scope, "wire": wire, "points": [[10, 1e100]] }),
        json!({ "op": "set_reroute", "scope": scope, "wire": { "child": clip, "parent": blend, "input": "b" }, "points": [] }),
        json!({ "op": "add_frame", "scope": scope, "title": "Bad", "min": [80, 0], "max": [0, 80] }),
        json!({ "op": "add_frame", "scope": scope, "title": "Missing bounds" }),
        json!({ "op": "remove_frame", "scope": scope, "frame": 500 }),
    ] {
        assert_eq!(
            call(&mut world, "editor.anim_canvas_layout", params)
                .expect_err("rejected layout")
                .code,
            INVALID_PARAMS
        );
    }
    assert_eq!(layout(&mut world, json!({ "op": "get", "scope": scope })), before);

    ok(
        &mut world,
        "editor.anim_disconnect",
        json!({ "parent": blend, "slot": "a" }),
    );
    assert_eq!(
        layout(&mut world, json!({ "op": "get", "scope": scope }))["reroutes"],
        json!([])
    );
    assert!(regia_editor::command::undo_world(&mut world));
    assert_eq!(
        layout(&mut world, json!({ "op": "get", "scope": scope }))["reroutes"],
        json!([])
    );
    layout(
        &mut world,
        json!({ "op": "add_frame", "scope": scope, "title": "Idle group", "min": [0, 0], "max": [80, 80] }),
    );
    assert!(
        regia_editor::command::redo_world(&mut world),
        "layout leaves redo available"
    );
    ok(
        &mut world,
        "editor.anim_state",
        json!({ "op": "remove", "machine": sm, "name": "Idle" }),
    );
    assert!(regia_editor::command::undo_world(&mut world));
    assert_eq!(
        layout(&mut world, json!({ "op": "get", "scope": scope }))["frames"],
        json!([])
    );
}
