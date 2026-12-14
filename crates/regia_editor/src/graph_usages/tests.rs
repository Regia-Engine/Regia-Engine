// SPDX-License-Identifier: MPL-2.0
//! Find usages per graph kind: the search names each hit's node, and opening a hit opens the file
//! in its editor at that node (selected, and the view pans to it); the agent twin answers the same.

use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use super::*;

fn write(path: &Path, text: &str) {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).expect("dir");
    }
    std::fs::write(path, text).expect("write");
}

const TURRET: &str = r#"(
    format_version: 3,
    parameters: [
        ("AimTarget", Vec3((0.0, 0.2, -3.0))),
        ("Unused", Float(0.0)),
    ],
    root: LookAt((
        inner: Clip((clip: "Idle", looping: true, speed: 1.0, sync_group: None)),
        joint: "barrel",
        target: Param("AimTarget"),
        max_yaw: 1.4,
        max_pitch: 0.8,
        weight_param: None,
    )),
)"#;

const IDLE_ONLY: &str = r#"(
    format_version: 3,
    parameters: [],
    root: Clip((clip: "Idle", looping: true, speed: 1.0, sync_group: None)),
)"#;

const BUSH: &str = r#"ProcGraph(
    format_version: 1,
    description: "bush",
    params: [
        (name: "growth_steps", ty: Int, default: 8, min: Some(1.0), max: Some(64.0), doc: "Growth steps"),
    ],
    inputs: [],
    outputs: [],
    nodes: {
        1: (ty: "gen.grid", settings: { "count": (3.0, 1.0, 2.0), "step_m": (0.25, 1.0, 0.25) }, at: (0.0, 0.0)),
        4: (ty: "plant.grow", settings: { "growth_steps": Bind("growth_steps"), "apical": 0.4 }, at: (220.0, 0.0)),
    },
    edges: [],
)"#;

const CALLER: &str = r#"ProcGraph(
    format_version: 1,
    description: "caller",
    params: [],
    inputs: [],
    outputs: [],
    nodes: {
        7: (ty: "graph.call", settings: { "graph": "tools/rocks.pgraph.ron" }, at: (0.0, 0.0)),
    },
    edges: [],
)"#;

const GUARD: &str = r#"(
    format_version: 1,
    description: "guard",
    root: "Guard",
    seed: 7,
    state_key: "guard_mode",
    states: [
        (name: "Guard", children: ["Idle", "Alert"]),
        (name: "Idle", transitions: [
            (trigger: Event("heard"), target: State("Alert")),
            (trigger: Tick, condition: Key("sees_player"), priority: 10, target: State("Alert")),
        ]),
        (name: "Alert", tasks: ["game::Investigate"], transitions: [
            (trigger: Completed, target: State("Idle")),
        ]),
    ],
)"#;

const PATROL: &str = r#"(
    root: 0,
    nodes: [
        (name: "root", kind: selector, children: [1, 2], key: "", seconds: 0.0, times: None, task: "", policy: require_all),
        (name: "sees", kind: condition, children: [], key: "sees_player", seconds: 0.0, times: None, task: "", policy: require_all),
        (name: "walk", kind: leaf, children: [], key: "", seconds: 0.0, times: None, task: "game::Patrol", policy: require_all),
    ],
)"#;

fn project(name: &str) -> PathBuf {
    let root = regia_test_utils::unique_temp_dir(name);
    write(&root.join("assets/anim/turret.animgraph.ron"), TURRET);
    write(&root.join("assets/anim/idle.animgraph.ron"), IDLE_ONLY);
    write(&root.join("assets/gen/bush.pgraph.ron"), BUSH);
    write(&root.join("assets/gen/caller.pgraph.ron"), CALLER);
    write(&root.join("assets/ai/guard.statetree.ron"), GUARD);
    write(&root.join("assets/ai/patrol.bt.ron"), PATROL);
    root
}

fn world(root: &Path) -> World {
    let mut world = World::new();
    world.insert_resource(crate::agent_ext::EditorProject {
        root: Some(root.to_path_buf()),
    });
    world.insert_resource(regia_procgen::world::ProcGenSettings {
        editor: true,
        source: regia_procgen::world::ProcGraphSource::Dir(root.to_path_buf()),
        ..regia_procgen::world::ProcGenSettings::default()
    });
    world.insert_resource(crate::command::UndoStack::new());
    world
}

fn query(graph: GraphKind, term: &'static str, name: &str) -> GraphQuery {
    GraphQuery {
        graph,
        term,
        name: name.to_string(),
    }
}

fn file_name(usage: &GraphUsage) -> String {
    usage
        .path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn call(world: &mut World, params: Value) -> Result<Value, regia_agent::protocol::RpcError> {
    let handler = crate::agent_ext::all_methods()
        .into_iter()
        .find(|(schema, _)| schema.name == "editor.graph_find_usages")
        .map(|(_, handler)| handler)
        .expect("editor.graph_find_usages is registered");
    handler(world, &params)
}

fn code(err: &regia_agent::protocol::RpcError) -> String {
    err.data
        .as_ref()
        .and_then(|d| d.get("code"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

/// An anim graph parameter lists its declaration and the node that reads it; opening the read
/// opens the graph, selects that node and asks the canvas to pan to it.
#[test]
fn anim_param_usages_open_at_the_reading_node() {
    let root = project("graph-usages-anim");
    let mut world = world(&root);
    let answer = find(&mut world, &query(GraphKind::Anim, "param", "AimTarget"));
    assert_eq!(answer.files, 2, "both animation graphs are read");
    let rows: Vec<_> = answer
        .usages
        .iter()
        .map(|u| (file_name(u), u.how, u.node.is_some()))
        .collect();
    assert_eq!(
        rows,
        [
            ("turret.animgraph.ron".to_string(), "declares", false),
            ("turret.animgraph.ron".to_string(), "reads", true),
        ]
    );
    let read = answer.usages[1].clone();
    let opened = open_hit(&mut world, GraphKind::Anim, 1).expect("opens");
    assert_eq!(opened, read);
    let id: crate::anim::NodeId = read
        .node
        .as_deref()
        .and_then(|n| n.parse().ok())
        .expect("node id");
    let editor = world.resource::<AnimEditor>();
    assert!(
        editor
            .graph_path
            .as_deref()
            .is_some_and(|p| same_file(p, &read.path))
    );
    assert_eq!(editor.ui.selected_node, Some(id));
    assert_eq!(
        editor.ui.frame_node,
        Some(id),
        "the canvas pans to the node on its next draw"
    );
    assert!(
        matches!(
            editor.docs.graph.node(id).map(|n| &n.kind),
            Ok(NodeKind::LookAt(_))
        ),
        "the hit is the look-at node that reads the parameter"
    );
    assert!(
        find(&mut world, &query(GraphKind::Anim, "param", "Missing"))
            .usages
            .is_empty()
    );
}

/// The anim panel draws a pending pan: the canvas takes the node as its frame request (a fresh
/// view centered on it) and the pending pan clears.
#[test]
fn anim_canvas_frames_an_opened_hit() {
    use crate::canvas_keys::test_input::frame;
    let root = project("graph-usages-anim-frame");
    let mut world = world(&root);
    find(&mut world, &query(GraphKind::Anim, "param", "AimTarget"));
    open_hit(&mut world, GraphKind::Anim, 1).expect("opens");
    let epoch = world.resource::<AnimEditor>().ui.keys.frame_epoch;
    let ctx = egui::Context::default();
    for _ in 0..2 {
        frame(&ctx, [1200.0, 800.0], vec![], |ui| {
            crate::anim::graph_panel::anim_graph_panel(ui, &mut world, None);
        });
    }
    let editor = world.resource::<AnimEditor>();
    assert_eq!(editor.ui.frame_node, None, "the pan was handed to the canvas");
    assert!(editor.ui.keys.frame_epoch > epoch, "the canvas reframed");
}

/// The anim panel's per-parameter **Uses** button (keyboard: Tab to it, Enter) fills the Find
/// usages section and runs the search.
#[test]
fn anim_parameter_uses_button_runs_the_search() {
    use crate::canvas_keys::test_input::{frame, key, tab_to};
    let root = project("graph-usages-anim-button");
    let mut world = world(&root);
    world
        .get_resource_or_insert_with(AnimEditor::default)
        .open_graph(&root.join("assets/anim/turret.animgraph.ron"))
        .expect("open");
    let ctx = egui::Context::default();
    let size = [1200.0, 900.0];
    let mut draw = |ui: &mut egui::Ui| crate::anim::graph_panel::anim_graph_panel(ui, &mut world, None);
    frame(&ctx, size, vec![], &mut draw);
    tab_to(
        &ctx,
        size,
        "Find usages of parameter AimTarget",
        false,
        400,
        &mut draw,
    );
    frame(
        &ctx,
        size,
        vec![key(egui::Key::Enter, egui::Modifiers::NONE)],
        &mut draw,
    );
    frame(&ctx, size, vec![], &mut draw);
    drop(draw);
    let usages = world.resource::<GraphUsages>();
    let answer = usages.last.get(&GraphKind::Anim).expect("searched");
    assert_eq!(answer.query.name, "AimTarget");
    assert_eq!(answer.usages.len(), 2);
    assert_eq!(
        usages.bars.get(&GraphKind::Anim).map(|b| b.name.as_str()),
        Some("AimTarget")
    );
}

/// Procgen parameters list the binding node and its setting, called graphs the call node;
/// opening a hit selects the node and queues the canvas pan.
#[test]
fn procgen_usages_open_at_the_binding_node() {
    let root = project("graph-usages-procgen");
    let mut world = world(&root);
    let answer = find(&mut world, &query(GraphKind::Procgen, "param", "growth_steps"));
    let rows: Vec<_> = answer
        .usages
        .iter()
        .map(|u| (u.how, u.node.clone(), u.detail.clone()))
        .collect();
    assert_eq!(
        rows,
        [
            ("declares", None, "parameter".to_string()),
            ("binds", Some("4".to_string()), "growth_steps".to_string()),
        ]
    );
    let calls = find(
        &mut world,
        &query(GraphKind::Procgen, "graph", "rocks.pgraph.ron"),
    );
    assert_eq!(calls.usages.len(), 1, "a path matches by its tail");
    assert_eq!(calls.usages[0].node.as_deref(), Some("7"));

    find(&mut world, &query(GraphKind::Procgen, "param", "growth_steps"));
    open_hit(&mut world, GraphKind::Procgen, 1).expect("opens");
    let doc = world.resource::<crate::procgen::doc::ProcGraphDoc>();
    assert_eq!(doc.path.as_deref(), Some("assets/gen/bush.pgraph.ron"));
    assert_eq!(doc.selection, std::collections::BTreeSet::from([4]));
    assert_eq!(
        crate::procgen::panel::pending_frame(&world),
        Some(4),
        "the canvas pans to node 4"
    );
}

/// State tree keys, events and tasks list the state that reads, receives or runs them; opening a
/// hit selects the state and scrolls the node view to it.
#[test]
fn state_tree_usages_open_at_the_state() {
    let root = project("graph-usages-st");
    let mut world = world(&root);
    let keys = find(
        &mut world,
        &query(GraphKind::StateTree, "key", "entity/sees_player"),
    );
    assert_eq!(keys.usages.len(), 1, "keys match with and without entity/");
    assert_eq!(keys.usages[0].node.as_deref(), Some("Idle"));
    let state_key = find(&mut world, &query(GraphKind::StateTree, "key", "guard_mode"));
    assert_eq!(
        state_key.usages.iter().map(|u| u.how).collect::<Vec<_>>(),
        ["writes"]
    );
    let tasks = find(
        &mut world,
        &query(GraphKind::StateTree, "task", "game::Investigate"),
    );
    assert_eq!(tasks.usages[0].node.as_deref(), Some("Alert"));
    let events = find(&mut world, &query(GraphKind::StateTree, "event", "heard"));
    assert_eq!(events.usages.len(), 1);
    assert_eq!(events.usages[0].how, "receives");

    open_hit(&mut world, GraphKind::StateTree, 0).expect("opens");
    let editor = world.resource::<crate::state_tree_editor::StEditor>();
    assert_eq!(editor.selected.as_deref(), Some("Idle"));
    assert!(
        editor.ui.reveal,
        "the node view scrolls to the state on its next draw"
    );
}

/// Behavior tree keys and tasks list the node index; opening a hit selects the node and scrolls
/// the outline to it.
#[test]
fn behavior_tree_usages_open_at_the_node() {
    let root = project("graph-usages-bt");
    let mut world = world(&root);
    let keys = find(&mut world, &query(GraphKind::BehaviorTree, "key", "sees_player"));
    assert_eq!(keys.usages.len(), 1);
    assert_eq!(keys.usages[0].node.as_deref(), Some("1"));
    let tasks = find(
        &mut world,
        &query(GraphKind::BehaviorTree, "task", "game::Patrol"),
    );
    assert_eq!(tasks.usages[0].node.as_deref(), Some("2"));
    open_hit(&mut world, GraphKind::BehaviorTree, 0).expect("opens");
    let editor = world.resource::<crate::bt_editor::BtEditor>();
    assert_eq!(editor.selected, Some(2));
    assert!(
        editor.ui.reveal,
        "the outline scrolls to the node on its next draw"
    );
}

/// `editor.graph_find_usages` answers the search, opens a row with `open`, and refuses bad input
/// and stale rows with their documented codes.
#[test]
fn graph_find_usages_method_answers_and_opens() {
    let root = project("graph-usages-agent");
    let mut world = world(&root);
    let out = call(
        &mut world,
        json!({ "graph": "state_tree", "term": "task", "name": "game::Investigate" }),
    )
    .expect("answers");
    assert_eq!(out["graph"], "state_tree");
    assert_eq!(out["files"], 1);
    assert_eq!(out["usages"][0]["node"], "Alert");
    assert_eq!(out["usages"][0]["path"], "assets/ai/guard.statetree.ron");
    assert!(out.get("opened").is_none());

    let opened = call(
        &mut world,
        json!({ "graph": "anim", "name": "AimTarget", "open": 1 }),
    )
    .expect("opens");
    assert_eq!(opened["term"], "param", "the default term is the kind's first");
    assert_eq!(opened["opened"]["path"], "assets/anim/turret.animgraph.ron");
    assert_eq!(opened["opened"]["node"], opened["usages"][1]["node"]);
    assert!(world.resource::<AnimEditor>().ui.frame_node.is_some());

    for bad in [
        json!({ "name": "x" }),
        json!({ "graph": "sound", "name": "x" }),
        json!({ "graph": "anim", "term": "event", "name": "x" }),
        json!({ "graph": "anim", "name": " " }),
        json!({ "graph": "anim", "name": "x", "open": -1 }),
    ] {
        let err = call(&mut world, bad.clone()).expect_err("refused");
        assert_eq!(code(&err), "graph_usage_invalid", "{bad}");
    }
    let err = call(
        &mut world,
        json!({ "graph": "anim", "name": "AimTarget", "open": 9 }),
    )
    .expect_err("no row 9");
    assert_eq!(code(&err), "usage_missing");

    // An unsaved edit in the open state tree keeps another file from replacing it.
    let other = root.join("assets/ai/other.statetree.ron");
    write(&other, GUARD);
    call(
        &mut world,
        json!({ "graph": "state_tree", "term": "task", "name": "game::Investigate", "open": 0 }),
    )
    .expect("opens guard");
    world
        .resource_mut::<crate::state_tree_editor::StEditor>()
        .doc
        .description = "edited".into();
    let err = call(
        &mut world,
        json!({ "graph": "state_tree", "term": "task", "name": "game::Investigate", "open": 1 }),
    )
    .expect_err("unsaved");
    assert_eq!(code(&err), "unsaved_changes");
}

/// A row opened before the search ran is refused: `no_search`.
#[test]
fn open_without_a_search_is_refused() {
    let root = project("graph-usages-nosearch");
    let mut world = world(&root);
    let err = open_hit(&mut world, GraphKind::BehaviorTree, 0).expect_err("no search");
    assert_eq!(err.0, "no_search");
}
