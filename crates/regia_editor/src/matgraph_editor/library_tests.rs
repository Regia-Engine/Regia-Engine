// SPDX-License-Identifier: MPL-2.0
//! Acceptance tests of named reroutes (MAT-11) and the function library metadata (MAT-14,
//! ADR-14967): each through the document operation, the agent method and the undo stack.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use regia_ecs::prelude::*;
use regia_matgraph::{FunctionSource, MaterialGraph, Node, ParamValue};
use serde_json::{Value, json};

use super::function_library::{self as lib, PaletteFilter};
use super::model::diagnose;
use super::named_reroutes::{self as nr, DeleteMode, WireEnd};
use super::*;
use crate::command::UndoStack;

fn call(world: &mut World, method: &str, params: Value) -> Result<Value, regia_agent::protocol::RpcError> {
    let (_, handler) = agent::methods()
        .into_iter()
        .find(|(s, _)| s.name == method)
        .unwrap_or_else(|| panic!("no method {method}"));
    handler(world, &params)
}

fn ok(world: &mut World, method: &str, params: Value) -> Value {
    call(world, method, params).unwrap_or_else(|e| panic!("{method}: {} ({:?})", e.message, e.data))
}

fn code(world: &mut World, method: &str, params: Value) -> String {
    let error = call(world, method, params)
        .err()
        .unwrap_or_else(|| panic!("{method} must fail"));
    error
        .data
        .as_ref()
        .and_then(|d| d.get("code"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

/// `t` feeds three readers directly: `a` (Mul), `b` (Add, second input) and `c` (Saturate).
const DIRECT: &str = r#"(
    format_version: 7,
    name: "direct",
    nodes: {
        "t": Vec3((0.8, 0.2, 0.1)),
        "k": Float(2.0),
        "a": Mul("t", "k"),
        "b": Add("a", "t"),
        "c": Saturate("t"),
    },
    output: (base_color: Some("b"), emissive: Some("c")),
)"#;

/// Exposed under two categories (one with stray spaces and an empty entry).
const NOISE: &str = r#"(
    format_version: 6,
    name: "cell_noise",
    category: " Texturing / Noise ;; Utility ; ",
    description: "Cellular noise of a position.",
    expose_to_library: true,
    inputs: [(name: "p", ty: Vec3), (name: "scale", ty: Float, optional: true, default: Some(Float(4.0)))],
    nodes: { "p": Input("p"), "scale": Input("scale"), "out": Mul("p", "scale") },
    outputs: { "out": "out" },
)"#;

/// Not exposed: the library search never lists it.
const HIDDEN: &str = r#"(
    format_version: 6,
    name: "hidden_helper",
    category: "Utility",
    inputs: [(name: "x", ty: Float)],
    nodes: { "x": Input("x") },
    outputs: { "out": "x" },
)"#;

fn project(label: &str) -> (PathBuf, World) {
    let dir = regia_test_utils::unique_temp_dir(label);
    let folder = dir.join("assets");
    std::fs::create_dir_all(folder.join("fx")).expect("folder");
    std::fs::write(folder.join("direct.matgraph.ron"), DIRECT).expect("graph");
    std::fs::write(folder.join("fx/cell_noise.matfunc.ron"), NOISE).expect("function");
    std::fs::write(folder.join("hidden.matfunc.ron"), HIDDEN).expect("function");
    let mut world = World::new();
    world.insert_resource(UndoStack::new());
    world.insert_resource(crate::agent_ext::EditorProject {
        root: Some(dir.clone()),
    });
    (dir, world)
}

fn doc(world: &World) -> &MatGraphDoc {
    &world.resource::<MatGraphEditor>().doc
}

fn compiled_key(world: &mut World) -> (Option<u64>, Option<u64>) {
    let mut editor = world.resource_mut::<MatGraphEditor>();
    let d = editor.diagnostics();
    assert!(d.ok, "compiles: {:?}", d.errors);
    (d.key, d.graph_hash)
}

/// Opens DIRECT and converts each of `t`'s three wires to a named reroute through the agent.
fn rerouted(label: &str) -> (PathBuf, World, (Option<u64>, Option<u64>)) {
    let (dir, mut world) = project(label);
    ok(
        &mut world,
        "editor.matgraph_open",
        json!({ "path": "assets/direct.matgraph.ron" }),
    );
    let direct_key = compiled_key(&mut world);
    let first = ok(
        &mut world,
        "editor.matgraph_named_reroute",
        json!({ "op": "convert", "to": "a", "slot": "a" }),
    );
    assert_eq!(first["name"], "t", "the default name comes from the source");
    assert_eq!(first["declared"], true);
    let second = ok(
        &mut world,
        "editor.matgraph_named_reroute",
        json!({ "op": "convert", "to": "b", "slot": "b" }),
    );
    assert_eq!(
        second["declared"], false,
        "the declaration carrying `t` is reused"
    );
    ok(
        &mut world,
        "editor.matgraph_named_reroute",
        json!({ "op": "convert", "to": "c", "slot": "x" }),
    );
    (dir, world, direct_key)
}

/// MAT-11 criterion 1: a declaration with three usages compiles to the same shader as the
/// directly wired graph.
#[test]
fn mat_11_three_usages_compile_like_direct_wires() {
    let (_dir, mut world, direct_key) = rerouted("matgraph-nr-hash");
    let list = ok(&mut world, "editor.matgraph_named_reroutes", json!({}));
    assert_eq!(list["declarations"].as_array().map(Vec::len), Some(1));
    assert_eq!(list["declarations"][0]["name"], "t");
    assert_eq!(list["declarations"][0]["input"], "t");
    assert_eq!(
        list["declarations"][0]["usages"].as_array().map(Vec::len),
        Some(3)
    );
    for (node, slot) in [("a", "a"), ("b", "b"), ("c", "x")] {
        let from = doc(&world).graph.nodes[node]
            .input_slots()
            .into_iter()
            .find(|(s, _)| s == slot)
            .and_then(|(_, f)| f.map(str::to_string))
            .unwrap_or_default();
        assert!(
            matches!(doc(&world).graph.nodes.get(&from), Some(Node::NamedRerouteUse(n)) if n == "t"),
            "{node}.{slot} reads a usage, not `{from}`"
        );
    }
    // The pipeline key hashes the generated code, so equal keys mean the same shader. The
    // structural `graph_hash` hashes the source nodes, which now include the reroute nodes.
    let (key, graph_hash) = compiled_key(&mut world);
    assert_eq!(key, direct_key.0, "same pipeline key: the same shader");
    assert_ne!(
        graph_hash, direct_key.1,
        "the source graph differs by its reroute nodes"
    );
}

/// MAT-11 criterion 2: a rename updates the declaration and every usage in one undo step; a
/// name another declaration has (ignoring case) or a bad name is refused and changes nothing.
#[test]
fn mat_11_rename_updates_usages_and_refuses_taken_names() {
    let (_dir, mut world, _) = rerouted("matgraph-nr-rename");
    ok(
        &mut world,
        "editor.matgraph_named_reroute",
        json!({ "op": "declare", "from": "k", "name": "gain" }),
    );
    let depth = world.resource::<UndoStack>().undo_depth();
    let out = ok(
        &mut world,
        "editor.matgraph_named_reroute",
        json!({ "op": "rename", "name": "t", "new_name": "tint" }),
    );
    assert_eq!(out["renamed"], 3);
    assert_eq!(
        world.resource::<UndoStack>().undo_depth(),
        depth + 1,
        "one undo step"
    );
    assert_eq!(nr::usages_of(doc(&world), "tint").len(), 3);
    assert!(nr::usages_of(doc(&world), "t").is_empty());
    assert!(nr::declaration_node(doc(&world), "tint").is_some());
    let before = doc(&world).clone();
    for taken in ["gain", "GAIN"] {
        assert_eq!(
            code(
                &mut world,
                "editor.matgraph_named_reroute",
                json!({ "op": "rename", "name": "tint", "new_name": taken }),
            ),
            "matgraph_reroute_name",
            "`{taken}` is taken"
        );
    }
    assert_eq!(
        code(
            &mut world,
            "editor.matgraph_named_reroute",
            json!({ "op": "rename", "name": "tint", "new_name": "has space" }),
        ),
        "matgraph_reroute_name"
    );
    assert_eq!(doc(&world), &before, "a refused rename changes nothing");
    // A case-only change of the same declaration is not a clash.
    ok(
        &mut world,
        "editor.matgraph_named_reroute",
        json!({ "op": "rename", "name": "tint", "new_name": "Tint" }),
    );
    assert!(crate::command::undo_world(&mut world));
    assert!(crate::command::undo_world(&mut world));
    assert_eq!(
        nr::usages_of(doc(&world), "t").len(),
        3,
        "undo brings the old name back everywhere"
    );
}

/// MAT-11 criterion 3: go to declaration from a usage selects and frames the declaration;
/// select usages selects exactly the three usages.
#[test]
fn mat_11_go_to_declaration_and_select_usages() {
    let (_dir, mut world, _) = rerouted("matgraph-nr-navigate");
    let usages = nr::usages_of(doc(&world), "t");
    let decl = nr::declaration_node(doc(&world), "t").expect("declared");
    let out = ok(
        &mut world,
        "editor.matgraph_named_reroute",
        json!({ "op": "go_to_declaration", "node": usages[1] }),
    );
    assert_eq!(out["declaration"], decl.as_str());
    {
        let editor = world.resource::<MatGraphEditor>();
        assert_eq!(editor.ui.selected.as_deref(), Some(decl.as_str()));
        assert_eq!(
            editor.ui.frame_node.as_deref(),
            Some(decl.as_str()),
            "the canvas frames it"
        );
    }
    let out = ok(
        &mut world,
        "editor.matgraph_named_reroute",
        json!({ "op": "select_usages", "name": "t" }),
    );
    assert_eq!(out["selected"].as_array().map(Vec::len), Some(3));
    let picked: BTreeSet<String> = world.resource::<MatGraphEditor>().ui.multi.clone();
    assert_eq!(
        picked,
        usages.into_iter().collect::<BTreeSet<_>>(),
        "exactly the usages"
    );
}

/// MAT-11 criterion 4: convert to wires rewires every consumer straight to the source (a
/// plain reroute point where each usage sat) and removes the reroute; one undo returns it.
#[test]
fn mat_11_convert_to_wires_restores_direct_wires_and_undoes() {
    let (_dir, mut world, direct_key) = rerouted("matgraph-nr-wires");
    let named = doc(&world).clone();
    let out = ok(
        &mut world,
        "editor.matgraph_named_reroute",
        json!({ "op": "to_wires", "name": "t" }),
    );
    assert_eq!(out["inputs"].as_array().map(Vec::len), Some(3));
    let direct = MaterialGraph::from_ron(DIRECT).expect("direct");
    assert_eq!(
        doc(&world).graph.nodes,
        direct.nodes,
        "direct wires, no reroute nodes"
    );
    assert_eq!(
        doc(&world).notes.reroutes.len(),
        3,
        "a reroute point per former usage"
    );
    assert_eq!(compiled_key(&mut world), direct_key);
    assert!(crate::command::undo_world(&mut world));
    assert_eq!(doc(&world), &named, "one undo returns the named reroute");
}

/// MAT-11 criterion 5: usages pasted into a graph without their declaration are unbound and
/// the compile error names them; create declaration fixes it.
#[test]
fn mat_11_pasted_usages_are_unbound_until_declared() {
    let (_dir, world, _) = rerouted("matgraph-nr-paste");
    let usages: BTreeSet<String> = nr::usages_of(doc(&world), "t").into_iter().collect();
    let text = clipboard::copy_nodes(doc(&world), &usages).expect("copy");
    let target = MaterialGraph::from_ron(
        r#"(format_version: 7, name: "other", nodes: { "red": Vec3((1.0, 0.0, 0.0)) }, output: (base_color: Some("red")))"#,
    )
    .expect("graph");
    let mut other = MatGraphDoc::new(target, BTreeMap::new());
    let pasted = clipboard::paste_nodes(&mut other, &text, [0.0, 0.0]).expect("paste");
    let unbound = nr::unbound_usages(&other);
    assert_eq!(unbound.keys().collect::<Vec<_>>(), vec!["t"]);
    assert_eq!(unbound["t"].len(), 3);
    let first = pasted.values().next().cloned().expect("pasted");
    other.set_output("base_color", Some(&first)).expect("wire");
    let d = diagnose(&other.graph, None, None);
    assert!(!d.ok);
    assert!(
        d.errors
            .iter()
            .any(|e| e.message.contains("`t`") && e.message.contains("named reroute")),
        "the error names the reroute: {:?}",
        d.errors
    );
    nr::create_declaration(&mut other, "t", Some("red"), None).expect("declare");
    assert!(nr::unbound_usages(&other).is_empty());
    let d = diagnose(&other.graph, None, None);
    assert!(d.ok, "{:?}", d.errors);
}

/// Pasting a declaration whose name the target already declares renames the pasted copy, and
/// the usages pasted with it follow, so the two reroutes stay apart.
#[test]
fn mat_11_pasted_declaration_gets_a_free_name() {
    let (_dir, world, _) = rerouted("matgraph-nr-paste-decl");
    let mut picked: BTreeSet<String> = nr::usages_of(doc(&world), "t").into_iter().collect();
    picked.insert(nr::declaration_node(doc(&world), "t").expect("declared"));
    picked.insert("t".into());
    let text = clipboard::copy_nodes(doc(&world), &picked).expect("copy");
    let mut same = doc(&world).clone();
    clipboard::paste_nodes(&mut same, &text, [500.0, 0.0]).expect("paste");
    let names: Vec<String> = nr::declarations(&same).into_iter().map(|d| d.name).collect();
    assert_eq!(names, vec!["t", "t_2"]);
    assert_eq!(nr::usages_of(&same, "t").len(), 3);
    assert_eq!(nr::usages_of(&same, "t_2").len(), 3);
}

/// Deleting a declaration: with its usages, back to wires, or keeping the usages unbound.
#[test]
fn mat_11_delete_declaration_modes() {
    let (_dir, world, _) = rerouted("matgraph-nr-delete");
    let named = doc(&world).clone();
    let mut a = named.clone();
    let removed = nr::delete_declaration(&mut a, "t", DeleteMode::WithUsages).expect("delete");
    assert_eq!(removed.len(), 4);
    assert!(
        a.graph
            .nodes
            .values()
            .all(|n| !matches!(n, Node::NamedRerouteUse(_)))
    );
    let mut b = named.clone();
    nr::delete_declaration(&mut b, "t", DeleteMode::ToWires).expect("delete");
    assert_eq!(
        b.graph.nodes,
        MaterialGraph::from_ron(DIRECT).expect("direct").nodes
    );
    let mut c = named;
    nr::delete_declaration(&mut c, "t", DeleteMode::KeepUsages).expect("delete");
    assert_eq!(nr::unbound_usages(&c)["t"].len(), 3);
    assert_eq!(DeleteMode::parse("to_wires"), Ok(DeleteMode::ToWires));
    assert!(DeleteMode::parse("drop").is_err());
}

/// A wire that would make a declaration read its own usage is refused; a declaration with no
/// usages is not an error.
#[test]
fn mat_11_reroute_loops_are_refused() {
    let (_dir, world, _) = rerouted("matgraph-nr-cycle");
    let mut d = doc(&world).clone();
    // `acc` carries `a`; wiring a usage of `acc` back into `a` would make `a` read itself.
    let decl = nr::declare(&mut d, "a", Some("acc"), None).expect("declare");
    let use_acc = nr::add_usage(&mut d, "acc", None).expect("usage");
    let err = d.connect(&use_acc, "a", "b").expect_err("loop refused");
    assert!(err.contains("acc"), "{err}");
    assert!(
        matches!(&d.graph.nodes["a"], Node::Mul(_, k) if k == "k"),
        "the refused wire is undone"
    );
    // An unused declaration compiles.
    d.remove_node(&use_acc).expect("remove");
    assert!(diagnose(&d.graph, None, None).ok);
    assert!(d.graph.nodes.contains_key(&decl));
}

/// Reroute names: 1-64 characters of letters, digits and `_`; defaults from the source node.
#[test]
fn mat_11_reroute_names() {
    assert!(nr::valid_name("x_2"));
    assert!(!nr::valid_name(""));
    assert!(!nr::valid_name("a-b"));
    assert!(!nr::valid_name(&"a".repeat(65)));
    assert!(nr::valid_name(&"a".repeat(64)));
    let mut d = MatGraphDoc::new(MaterialGraph::from_ron(DIRECT).expect("direct"), BTreeMap::new());
    nr::declare(&mut d, "t", None, None).expect("declare");
    assert_eq!(nr::free_name(&d, "t"), "t_2");
    assert_eq!(nr::free_name(&d, "T"), "T_2", "unique ignoring case");
    assert!(nr::declare(&mut d, "a", Some("T"), None).is_err());
    let end = WireEnd::Output("emissive".into());
    let done = nr::convert_wire(&mut d, &end, None).expect("convert");
    assert_eq!(done.name, "c");
    assert_eq!(d.sink_get("emissive"), Some(done.usage.as_str()));
    assert!(nr::color_index("Tint", 8) == nr::color_index("tint", 8));
}

/// MAT-14 criterion 6: a function with two categories is listed under both groups with its
/// description; an unexposed function is not listed.
#[test]
fn mat_14_library_groups_by_category_and_hides_unexposed() {
    let (dir, mut world) = project("matgraph-lib-groups");
    let entries = lib::scan(&dir);
    assert_eq!(entries.len(), 2, "every function file is scanned");
    let groups = lib::search(&entries, "");
    let cats: Vec<&str> = groups.iter().map(|g| g.category.as_str()).collect();
    assert_eq!(cats, vec!["Texturing/Noise", "Utility"]);
    for g in &groups {
        let names: Vec<&str> = g.entries.iter().map(|i| entries[*i].name.as_str()).collect();
        assert_eq!(
            names,
            vec!["cell_noise"],
            "only the exposed function, in {}",
            g.category
        );
    }
    assert!(lib::search(&entries, "hidden").is_empty());
    assert_eq!(
        lib::search(&entries, "cellular").len(),
        2,
        "the description matches"
    );
    ok(
        &mut world,
        "editor.matgraph_open",
        json!({ "path": "assets/direct.matgraph.ron" }),
    );
    let out = ok(
        &mut world,
        "editor.matgraph_library",
        json!({ "filter": "functions" }),
    );
    assert_eq!(out["groups"].as_array().map(Vec::len), Some(2));
    assert_eq!(
        out["groups"][0]["functions"][0]["description"],
        "Cellular noise of a position."
    );
    assert_eq!(out["groups"][1]["category"], "Utility");
    assert_eq!(out["nodes"].as_array().map(Vec::len), Some(0), "functions only");
    let nodes = ok(
        &mut world,
        "editor.matgraph_library",
        json!({ "filter": "nodes", "query": "mul" }),
    );
    assert_eq!(nodes["groups"].as_array().map(Vec::len), Some(0));
    assert!(
        nodes["nodes"]
            .as_array()
            .is_some_and(|n| n.iter().any(|k| k == "Mul"))
    );
    let added = ok(
        &mut world,
        "editor.matgraph_library_add",
        json!({ "path": "assets/fx/cell_noise.matfunc.ron", "pos": [10.0, 20.0] }),
    );
    let node = added["node"].as_str().expect("node").to_string();
    assert!(matches!(doc(&world).graph.nodes[&node], Node::Call { .. }));
    assert!(matches!(
        doc(&world).graph.functions.get("cell_noise"),
        Some(FunctionSource::File(p)) if p == "assets/fx/cell_noise.matfunc.ron"
    ));
    assert_eq!(PaletteFilter::parse("nodes"), Ok(PaletteFilter::Nodes));
}

/// Category strings: trimmed, empty entries dropped, `/` nests, repeats removed.
#[test]
fn mat_14_categories_parse() {
    assert_eq!(
        lib::parse_categories(" Texturing / Noise ;; Utility ; ;Utility"),
        vec!["Texturing/Noise", "Utility"]
    );
    assert!(lib::parse_categories(" ; / ").is_empty());
    assert_eq!(lib::format_categories(&["a /b", "", "c"]), "a/b; c");
}

/// MAT-14 criterion 7: an optional input a call leaves unwired compiles with its preview
/// default; a required one fails with an error naming the input.
#[test]
fn mat_14_optional_input_uses_preview_default() {
    let graph = |optional: bool| {
        format!(
            r#"(
    format_version: 7,
    name: "uses",
    functions: {{ "f": Inline((
        format_version: 6,
        name: "f",
        inputs: [(name: "p", ty: Vec3), (name: "scale", ty: Float, optional: {optional}, default: Some(Float(4.0)))],
        nodes: {{ "p": Input("p"), "scale": Input("scale"), "out": Mul("p", "scale") }},
        outputs: {{ "out": "out" }},
    )) }},
    nodes: {{ "c": Vec3((0.5, 0.5, 0.5)), "call": Call(function: "f", args: {{ "p": "c" }}) }},
    output: (base_color: Some("call")),
)"#
        )
    };
    let d = diagnose(&MaterialGraph::from_ron(&graph(true)).expect("graph"), None, None);
    assert!(d.ok, "{:?}", d.errors);
    let d = diagnose(
        &MaterialGraph::from_ron(&graph(false)).expect("graph"),
        None,
        None,
    );
    assert!(!d.ok);
    assert!(
        d.errors.iter().any(|e| e.message.contains("`scale`")),
        "names the input: {:?}",
        d.errors
    );
}

/// MAT-14: the open function's metadata edit is one undo step through the agent; a default
/// of the wrong type and a non-function document are refused.
#[test]
fn mat_14_function_meta_edit_is_one_undo_step() {
    let (_dir, mut world) = project("matgraph-lib-meta");
    ok(
        &mut world,
        "editor.matgraph_open",
        json!({ "path": "assets/direct.matgraph.ron" }),
    );
    assert_eq!(
        code(&mut world, "editor.matgraph_function_meta", json!({})),
        "matgraph_not_function"
    );
    ok(
        &mut world,
        "editor.matgraph_function_open",
        json!({ "path": "assets/hidden.matfunc.ron" }),
    );
    let read = ok(&mut world, "editor.matgraph_function_meta", json!({}));
    assert_eq!(read["expose"], false);
    assert_eq!(read["changed"], false);
    let depth = world.resource::<UndoStack>().undo_depth();
    let out = ok(
        &mut world,
        "editor.matgraph_function_meta",
        json!({
            "expose": true,
            "categories": ["Math / Basics", " ", "Utility"],
            "description": "Passes x through.",
            "inputs": [{ "name": "x", "optional": true, "default": 0.25 }],
        }),
    );
    assert_eq!(out["changed"], true);
    assert_eq!(out["categories"], json!(["Math/Basics", "Utility"]));
    assert_eq!(world.resource::<UndoStack>().undo_depth(), depth + 1);
    let meta = doc(&world).function_meta().cloned().expect("function");
    assert!(meta.expose_to_library);
    assert_eq!(meta.category, "Math/Basics; Utility");
    assert!(meta.inputs[0].optional);
    assert_eq!(meta.inputs[0].default, Some(ParamValue::Float(0.25)));
    let before = doc(&world).clone();
    let err = call(
        &mut world,
        "editor.matgraph_function_meta",
        json!({ "inputs": [{ "name": "x", "default": [1.0, 2.0, 3.0] }] }),
    );
    assert!(err.is_err(), "a Vec3 default for a Float input is refused");
    assert_eq!(doc(&world), &before);
    assert!(crate::command::undo_world(&mut world));
    assert!(!doc(&world).function_meta().expect("function").expose_to_library);
}
