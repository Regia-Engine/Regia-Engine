// SPDX-License-Identifier: MPL-2.0
//! Editor integration tests for project-wide shared material values (MAT-07, ADR-14897):
//! - AC 2: Editing a default updates the live shared-values state with zero material graph compiles.
//! - AC 3: Renaming an entry updates all referencing material graphs (disk and open tabs) in one
//!   undo step; undo restores both.
//! - AC 4: Deleting a read entry converts reading nodes into constant nodes with the old default
//!   in one undo step; undo restores the entry and all reading nodes.
//! - Full coverage of all `editor.shared_values_*` and `editor.shared_value_refs` agent methods.

use std::collections::BTreeMap;
use std::path::Path;

use regia_agent::extension::AgentExtension;
use regia_ecs::prelude::*;
use regia_editor::command::UndoStack;
use regia_editor::matgraph_editor::MatGraphEditor;
use regia_matgraph::{
    MaterialGraph, Node, ParamValue, SharedMaterialValues, ValueType, compile_with_shared_sets,
    thread_compile_count,
};
use regia_test_utils::unique_temp_dir;
use serde_json::{Value, json};

fn setup_editor_world(root: &Path) -> World {
    std::fs::create_dir_all(root.join("assets/materials")).expect("create assets/materials");
    let mut world = World::new();
    world.insert_resource(UndoStack::default());
    world.insert_resource(SharedMaterialValues::default());
    world.insert_resource(regia_editor::agent_ext::EditorProject {
        root: Some(root.to_path_buf()),
    });
    let mut mg = MatGraphEditor::default();
    mg.root = Some(root.to_path_buf());
    world.insert_resource(mg);
    regia_editor::agent_ext::install(&mut world);
    world
}

fn call(world: &mut World, method: &str, params: Value) -> Result<Value, regia_agent::protocol::RpcError> {
    let extension = world.resource::<AgentExtension>().clone();
    let (_, handler) = extension
        .method(method)
        .unwrap_or_else(|| panic!("method `{method}` not registered"));
    handler(world, &params)
}

fn ok(world: &mut World, method: &str, params: Value) -> Value {
    call(world, method, params).unwrap_or_else(|e| panic!("{method} failed: {e:?}"))
}

fn make_graph_reading_set(name: &str, set_rel: &str, entry: &str, ty: ValueType) -> MaterialGraph {
    let mut g = MaterialGraph::new(name);
    g.shared_param_sets.insert("weather".into(), set_rel.to_string());
    g.nodes.insert(
        "shared_tint".into(),
        Node::SharedParam {
            set: "weather".into(),
            name: entry.to_string(),
            ty,
        },
    );
    g.output.base_color = Some("shared_tint".into());
    g
}

/// AC 2: Editing a default value in the shared-values editor updates the live registry immediately
/// with zero graph compiles, and coalesces consecutive edits under a shared `merge_key`.
#[test]
fn mat07_editor_live_default_edit_triggers_zero_compiles() {
    let root = unique_temp_dir("mat07_live_default");
    let mut world = setup_editor_world(&root);

    let created = ok(
        &mut world,
        "editor.shared_values_create",
        json!({
            "path": "assets/materials/weather.matparams.ron",
            "name": "Weather",
            "entries": [
                { "name": "tint", "value": { "Color": [1.0, 0.0, 0.0] } },
                { "name": "wetness", "value": 0.25 }
            ]
        }),
    );
    let key = created["key"].as_str().expect("key").to_string();

    let compiles_before = thread_compile_count();
    ok(
        &mut world,
        "editor.shared_values_edit",
        json!({
            "op": "set_default",
            "name": "tint",
            "value": [0.0, 0.5, 0.2],
            "merge_key": "drag_tint"
        }),
    );
    ok(
        &mut world,
        "editor.shared_values_edit",
        json!({
            "op": "set_default",
            "name": "tint",
            "value": [0.0, 1.0, 0.0],
            "merge_key": "drag_tint"
        }),
    );
    assert_eq!(
        thread_compile_count(),
        compiles_before,
        "editing a shared value default must not trigger any graph compile"
    );

    let live_val = world
        .resource::<SharedMaterialValues>()
        .get(&key, "tint")
        .expect("live tint");
    assert_eq!(live_val, ParamValue::Color([0.0, 1.0, 0.0]));

    // Both coalesced drag edits undo in a single step back to red.
    ok(&mut world, "editor.undo", json!({}));
    let reverted = world
        .resource::<SharedMaterialValues>()
        .get(&key, "tint")
        .expect("reverted tint");
    assert_eq!(reverted, ParamValue::Color([1.0, 0.0, 0.0]));

    let _ = std::fs::remove_dir_all(&root);
}

/// AC 3: Renaming an entry keeps both materials (one on disk, one open in the graph editor)
/// reading it, and a single undo restores both.
#[test]
fn mat07_editor_rename_updates_all_referencing_materials_and_undo_restores() {
    let root = unique_temp_dir("mat07_rename_refs");
    let mut world = setup_editor_world(&root);
    let set_rel = "assets/materials/weather.matparams.ron";

    ok(
        &mut world,
        "editor.shared_values_create",
        json!({
            "path": set_rel,
            "name": "Weather",
            "entries": [{ "name": "tint", "value": { "Color": [0.2, 0.6, 0.9] } }]
        }),
    );

    let disk_path = root.join("assets/materials/mat_disk.matgraph.ron");
    let open_path = root.join("assets/materials/mat_open.matgraph.ron");
    std::fs::write(
        &disk_path,
        make_graph_reading_set("mat_disk", set_rel, "tint", ValueType::Vec3)
            .to_ron()
            .expect("ron"),
    )
    .expect("write disk graph");
    std::fs::write(
        &open_path,
        make_graph_reading_set("mat_open", set_rel, "tint", ValueType::Vec3)
            .to_ron()
            .expect("ron"),
    )
    .expect("write open graph");

    ok(
        &mut world,
        "editor.matgraph_open",
        json!({ "path": "assets/materials/mat_open.matgraph.ron" }),
    );

    let refs = ok(
        &mut world,
        "editor.shared_value_refs",
        json!({ "set": set_rel, "entry": "tint" }),
    );
    assert_eq!(refs["count"], 2, "both materials found: {refs}");

    let renamed = ok(
        &mut world,
        "editor.shared_values_edit",
        json!({ "op": "rename", "name": "tint", "to": "season_tint" }),
    );
    assert_eq!(renamed["updated_nodes"], 2);

    // Verify both graphs now read `season_tint` and compile against the updated set.
    let sets_map = world.resource::<SharedMaterialValues>().param_sets_map();
    let disk_graph =
        MaterialGraph::from_ron(&std::fs::read_to_string(&disk_path).expect("read disk")).expect("parse");
    assert_eq!(
        disk_graph.nodes.get("shared_tint"),
        Some(&Node::SharedParam {
            set: "weather".into(),
            name: "season_tint".into(),
            ty: ValueType::Vec3,
        })
    );
    compile_with_shared_sets(&disk_graph, &Default::default(), &sets_map)
        .expect("renamed disk graph compiles");

    let open_graph = &world.resource::<MatGraphEditor>().doc.graph;
    assert_eq!(
        open_graph.nodes.get("shared_tint"),
        Some(&Node::SharedParam {
            set: "weather".into(),
            name: "season_tint".into(),
            ty: ValueType::Vec3,
        })
    );
    compile_with_shared_sets(open_graph, &Default::default(), &sets_map)
        .expect("renamed open graph compiles");

    // One undo restores both materials and the set entry name back to `tint`.
    ok(&mut world, "editor.undo", json!({}));
    let disk_reverted =
        MaterialGraph::from_ron(&std::fs::read_to_string(&disk_path).expect("read disk")).expect("parse");
    assert_eq!(
        disk_reverted.nodes.get("shared_tint"),
        Some(&Node::SharedParam {
            set: "weather".into(),
            name: "tint".into(),
            ty: ValueType::Vec3,
        })
    );
    assert_eq!(
        world
            .resource::<MatGraphEditor>()
            .doc
            .graph
            .nodes
            .get("shared_tint"),
        Some(&Node::SharedParam {
            set: "weather".into(),
            name: "tint".into(),
            ty: ValueType::Vec3,
        })
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// AC 4: Deleting a read entry converts reading nodes into constant nodes with the old default;
/// undo restores the entry and every reading `SharedParam` node.
#[test]
fn mat07_editor_delete_converts_readers_to_constants_and_undo_restores() {
    let root = unique_temp_dir("mat07_delete_to_const");
    let mut world = setup_editor_world(&root);
    let set_rel = "assets/materials/weather.matparams.ron";

    ok(
        &mut world,
        "editor.shared_values_create",
        json!({
            "path": set_rel,
            "name": "Weather",
            "entries": [{ "name": "tint", "value": { "Color": [0.2, 0.8, 0.4] } }]
        }),
    );

    let disk_path = root.join("assets/materials/mat_a.matgraph.ron");
    let open_path = root.join("assets/materials/mat_b.matgraph.ron");
    std::fs::write(
        &disk_path,
        make_graph_reading_set("mat_a", set_rel, "tint", ValueType::Vec3)
            .to_ron()
            .expect("ron"),
    )
    .expect("write mat_a");
    std::fs::write(
        &open_path,
        make_graph_reading_set("mat_b", set_rel, "tint", ValueType::Vec3)
            .to_ron()
            .expect("ron"),
    )
    .expect("write mat_b");

    ok(
        &mut world,
        "editor.matgraph_open",
        json!({ "path": "assets/materials/mat_b.matgraph.ron" }),
    );

    let deleted = ok(
        &mut world,
        "editor.shared_values_edit",
        json!({ "op": "delete", "name": "tint" }),
    );
    assert_eq!(deleted["converted_nodes"], 2);
    assert_eq!(deleted["entries"].as_array().expect("entries").len(), 0);

    // Both graphs now have constant Vec3([0.2, 0.8, 0.4]) and compile cleanly (no broken graph).
    let disk_after =
        MaterialGraph::from_ron(&std::fs::read_to_string(&disk_path).expect("read")).expect("parse");
    assert_eq!(
        disk_after.nodes.get("shared_tint"),
        Some(&Node::Vec3([0.2, 0.8, 0.4]))
    );
    regia_matgraph::compile_unvalidated(&disk_after).expect("converted disk graph compiles");

    let open_after = &world.resource::<MatGraphEditor>().doc.graph;
    assert_eq!(
        open_after.nodes.get("shared_tint"),
        Some(&Node::Vec3([0.2, 0.8, 0.4]))
    );
    regia_matgraph::compile_unvalidated(open_after).expect("converted open graph compiles");

    // Undo restores the set entry and both SharedParam nodes.
    ok(&mut world, "editor.undo", json!({}));
    let state = ok(&mut world, "editor.shared_values_state", json!({}));
    assert_eq!(state["entries"].as_array().expect("entries").len(), 1);
    assert_eq!(state["entries"][0]["name"], "tint");

    let disk_restored =
        MaterialGraph::from_ron(&std::fs::read_to_string(&disk_path).expect("read")).expect("parse");
    assert_eq!(
        disk_restored.nodes.get("shared_tint"),
        Some(&Node::SharedParam {
            set: "weather".into(),
            name: "tint".into(),
            ty: ValueType::Vec3,
        })
    );
    assert_eq!(
        world
            .resource::<MatGraphEditor>()
            .doc
            .graph
            .nodes
            .get("shared_tint"),
        Some(&Node::SharedParam {
            set: "weather".into(),
            name: "tint".into(),
            ty: ValueType::Vec3,
        })
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// Exercises every `editor.shared_values_*` method, `editor.shared_value_refs`, and
/// `editor.matgraph_edit { op: "shared_sets" }` end to end.
#[test]
fn mat07_editor_agent_methods_full_roundtrip() {
    let root = unique_temp_dir("mat07_agent_roundtrip");
    let mut world = setup_editor_world(&root);
    let set_rel = "assets/materials/globals.matparams.ron";

    ok(
        &mut world,
        "editor.shared_values_create",
        json!({ "path": set_rel, "name": "Globals", "scope": "level" }),
    );
    ok(
        &mut world,
        "editor.shared_values_edit",
        json!({
            "op": "add",
            "name": "wind_strength",
            "value": 0.4,
            "category": "Weather",
            "tooltip": "Global wind amplitude",
            "range": { "min": 0.0, "max": 2.0, "step": 0.05 }
        }),
    );
    ok(
        &mut world,
        "editor.shared_values_edit",
        json!({ "op": "add", "name": "fog_tint", "value": { "Color": [0.7, 0.8, 0.9] } }),
    );
    ok(
        &mut world,
        "editor.shared_values_edit",
        json!({ "op": "set_meta", "name": "fog_tint", "category": "Atmosphere" }),
    );
    ok(
        &mut world,
        "editor.shared_values_edit",
        json!({ "op": "reorder", "name": "fog_tint", "index": 0 }),
    );
    ok(
        &mut world,
        "editor.shared_values_edit",
        json!({ "op": "set_scope", "scope": "project" }),
    );
    let saved = ok(&mut world, "editor.shared_values_save", json!({}));
    assert_eq!(saved["dirty"], false);

    let reopened = ok(
        &mut world,
        "editor.shared_values_open",
        json!({ "path": set_rel }),
    );
    assert_eq!(reopened["entries"][0]["name"], "fog_tint");
    assert_eq!(reopened["entries"][1]["name"], "wind_strength");

    let state = ok(&mut world, "editor.shared_values_state", json!({ "ron": true }));
    assert!(state["ron"].as_str().is_some_and(|r| r.contains("wind_strength")));

    // Wire a graph via `editor.matgraph_edit` using `op: "shared_sets"` and `SharedParam`.
    ok(
        &mut world,
        "editor.matgraph_open",
        json!({ "path": "assets/materials/test.matgraph.ron", "create": true }),
    );
    ok(
        &mut world,
        "editor.matgraph_edit",
        json!({ "op": "shared_sets", "shared_param_sets": { "g": set_rel } }),
    );
    ok(
        &mut world,
        "editor.matgraph_edit",
        json!({
            "op": "add",
            "name": "fog",
            "node": { "SharedParam": { "set": "g", "name": "fog_tint", "ty": "Vec3" } }
        }),
    );
    ok(
        &mut world,
        "editor.matgraph_edit",
        json!({ "op": "output", "slot": "base_color", "from": "fog" }),
    );
    let compiled = ok(&mut world, "editor.matgraph_compile", json!({}));
    assert_eq!(compiled["ok"], true);
    assert_eq!(compiled["shared_param_sets"].as_array().expect("sets").len(), 1);

    let refs = ok(&mut world, "editor.shared_value_refs", json!({}));
    assert_eq!(refs["count"], 1);
    assert_eq!(refs["references"][0]["node"], "fog");

    let _ = std::fs::remove_dir_all(&root);
}

/// Two materials read one shared entry. Compiling each once records a shared slot. Editing the
/// default afterwards changes the live value both graphs read and does not compile again.
#[test]
fn mat07_two_graphs_update_live_without_a_second_compile() {
    let root = unique_temp_dir("mat07_two_graphs");
    let mut world = setup_editor_world(&root);
    let set_rel = "assets/materials/weather.matparams.ron";
    let created = ok(
        &mut world,
        "editor.shared_values_create",
        json!({
            "path": set_rel,
            "name": "Weather",
            "entries": [{ "name": "tint", "value": { "Color": [1.0, 0.0, 0.0] } }]
        }),
    );
    let key = created["key"].as_str().expect("key").to_string();
    for name in ["mat_a", "mat_b"] {
        let path = root.join(format!("assets/materials/{name}.matgraph.ron"));
        std::fs::write(
            &path,
            make_graph_reading_set(name, set_rel, "tint", ValueType::Vec3)
                .to_ron()
                .expect("ron"),
        )
        .expect("write graph");
    }
    let sets = world.resource::<SharedMaterialValues>().param_sets_map();
    let load = |name: &str| {
        let path = root.join(format!("assets/materials/{name}.matgraph.ron"));
        MaterialGraph::from_ron(&std::fs::read_to_string(&path).expect("read")).expect("parse")
    };
    let before = thread_compile_count();
    let compiled_a = compile_with_shared_sets(&load("mat_a"), &BTreeMap::new(), &sets).expect("compile a");
    let compiled_b = compile_with_shared_sets(&load("mat_b"), &BTreeMap::new(), &sets).expect("compile b");
    assert!(
        compiled_a.shared_params.iter().any(|slot| slot.entry == "tint"),
        "graph a reads tint"
    );
    assert!(
        compiled_b.shared_params.iter().any(|slot| slot.entry == "tint"),
        "graph b reads tint"
    );
    let after_compile = thread_compile_count();
    assert!(after_compile > before, "each graph compiled");
    ok(
        &mut world,
        "editor.shared_values_edit",
        json!({
            "op": "set_default",
            "name": "tint",
            "value": [0.0, 1.0, 0.0]
        }),
    );
    assert_eq!(
        thread_compile_count(),
        after_compile,
        "a live default edit must not compile either graph"
    );
    let live = world
        .resource::<SharedMaterialValues>()
        .get(&key, "tint")
        .expect("live tint");
    assert_eq!(live, ParamValue::Color([0.0, 1.0, 0.0]));
    let _ = std::fs::remove_dir_all(&root);
}

fn write_graph(root: &Path, file: &str, alias: &str, set_rel: &str, entry: &str) {
    let mut graph = MaterialGraph::new(file);
    graph
        .shared_param_sets
        .insert(alias.to_string(), set_rel.to_string());
    graph.nodes.insert(
        "shared_tint".into(),
        Node::SharedParam {
            set: alias.to_string(),
            name: entry.to_string(),
            ty: ValueType::Vec3,
        },
    );
    let path = root.join(file);
    std::fs::write(&path, graph.to_ron().expect("ron")).expect("write graph");
}

fn entry_name_on_disk(root: &Path, file: &str) -> String {
    let graph =
        MaterialGraph::from_ron(&std::fs::read_to_string(root.join(file)).expect("read")).expect("parse");
    match graph.nodes.get("shared_tint") {
        Some(Node::SharedParam { name, .. }) => name.clone(),
        other => panic!("shared node: {other:?}"),
    }
}

/// A rename onto a name that already exists is refused and does not rewrite readers.
#[test]
fn mat07_rename_collision_leaves_readers_and_live_names() {
    let root = unique_temp_dir("mat07_rename_collision");
    let mut world = setup_editor_world(&root);
    let set_rel = "assets/materials/weather.matparams.ron";
    ok(
        &mut world,
        "editor.shared_values_create",
        json!({
            "path": set_rel,
            "name": "Weather",
            "entries": [
                { "name": "tint", "value": { "Color": [0.2, 0.4, 0.6] } },
                { "name": "wetness", "value": 0.5 }
            ]
        }),
    );
    write_graph(
        &root,
        "assets/materials/mat_tint.matgraph.ron",
        "weather",
        set_rel,
        "tint",
    );
    let depth = world.resource::<UndoStack>().undo_depth();
    let err = call(
        &mut world,
        "editor.shared_values_edit",
        json!({ "op": "rename", "name": "tint", "to": "wetness" }),
    )
    .expect_err("duplicate name");
    assert_eq!(err.code, regia_agent::protocol::INVALID_PARAMS);
    assert_eq!(
        err.data.as_ref().and_then(|data| data["code"].as_str()),
        Some("shared_values_edit_refused")
    );
    assert_eq!(
        entry_name_on_disk(&root, "assets/materials/mat_tint.matgraph.ron"),
        "tint"
    );
    let names: Vec<_> = world
        .resource::<regia_editor::matgraph_editor::shared_values::SharedValuesEditor>()
        .doc
        .params
        .iter()
        .map(|param| param.name.clone())
        .collect();
    assert_eq!(names, ["tint", "wetness"]);
    assert_eq!(world.resource::<UndoStack>().undo_depth(), depth);
    let _ = std::fs::remove_dir_all(&root);
}

/// Renaming one set does not rewrite readers of another set that uses the same entry name.
/// Project scope and level scope are both covered.
#[test]
fn mat07_rename_does_not_cross_project_and_level_sets() {
    let root = unique_temp_dir("mat07_rename_scope");
    let mut world = setup_editor_world(&root);
    let project_rel = "assets/materials/project_weather.matparams.ron";
    let level_rel = "assets/materials/level_fog.matparams.ron";
    ok(
        &mut world,
        "editor.shared_values_create",
        json!({
            "path": project_rel,
            "name": "Weather",
            "scope": "project",
            "entries": [{ "name": "tint", "value": { "Color": [1.0, 0.0, 0.0] } }]
        }),
    );
    write_graph(
        &root,
        "assets/materials/mat_project.matgraph.ron",
        "project",
        project_rel,
        "tint",
    );
    ok(
        &mut world,
        "editor.shared_values_create",
        json!({
            "path": level_rel,
            "name": "Fog",
            "scope": "level",
            "entries": [{ "name": "tint", "value": { "Color": [0.0, 0.0, 1.0] } }]
        }),
    );
    write_graph(
        &root,
        "assets/materials/mat_level.matgraph.ron",
        "level",
        level_rel,
        "tint",
    );
    let renamed = ok(
        &mut world,
        "editor.shared_values_edit",
        json!({ "op": "rename", "name": "tint", "to": "mist" }),
    );
    assert_eq!(renamed["updated_nodes"], 1);
    assert_eq!(
        entry_name_on_disk(&root, "assets/materials/mat_project.matgraph.ron"),
        "tint",
        "the project set's reader keeps its own name"
    );
    assert_eq!(
        entry_name_on_disk(&root, "assets/materials/mat_level.matgraph.ron"),
        "mist"
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// Reopening the same set assigns a new session. Undo of a rename still restores the entry
/// and every reader.
#[test]
fn mat07_rename_undo_after_reload_restores_readers() {
    let root = unique_temp_dir("mat07_rename_reload");
    let mut world = setup_editor_world(&root);
    let set_rel = "assets/materials/weather.matparams.ron";
    let created = ok(
        &mut world,
        "editor.shared_values_create",
        json!({
            "path": set_rel,
            "name": "Weather",
            "entries": [{ "name": "tint", "value": { "Color": [0.2, 0.6, 0.9] } }]
        }),
    );
    let key = created["key"].as_str().expect("key").to_string();
    write_graph(
        &root,
        "assets/materials/mat_disk.matgraph.ron",
        "weather",
        set_rel,
        "tint",
    );
    ok(
        &mut world,
        "editor.shared_values_edit",
        json!({ "op": "rename", "name": "tint", "to": "damp" }),
    );
    assert_eq!(
        entry_name_on_disk(&root, "assets/materials/mat_disk.matgraph.ron"),
        "damp"
    );
    ok(&mut world, "editor.shared_values_save", json!({}));
    ok(
        &mut world,
        "editor.shared_values_open",
        json!({ "path": set_rel }),
    );
    ok(&mut world, "editor.undo", json!({}));
    let names: Vec<_> = world
        .resource::<regia_editor::matgraph_editor::shared_values::SharedValuesEditor>()
        .doc
        .params
        .iter()
        .map(|param| param.name.clone())
        .collect();
    assert_eq!(names, ["tint"], "reload must not drop the rename undo");
    assert_eq!(
        entry_name_on_disk(&root, "assets/materials/mat_disk.matgraph.ron"),
        "tint"
    );
    assert!(world.resource::<SharedMaterialValues>().get(&key, "tint").is_ok());
    assert!(
        world
            .resource::<SharedMaterialValues>()
            .get(&key, "damp")
            .is_err()
    );
    let _ = std::fs::remove_dir_all(&root);
}
