// SPDX-License-Identifier: MPL-2.0
//! LOG-11 (KI-ED-077) and COD-03, ADR-13127: the binding catalog checks action tasks against the
//! game crate's code, and New handler writes a task stub, points the action at it in one undo step
//! and registers it in the catalog.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use regia_ai::logic::LogicEvent;
use regia_ai::logic_edit::{LogicNodeKind, LogicOp};
use regia_ai::state_tree::Literal;
use serde_json::{Value, json};

use super::panel::{self, PanelEdit};
use super::*;
use crate::command::{UndoStack, undo_world};

fn write_file(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
    std::fs::write(path, text).expect("write");
}

const LIB: &str = "use regia::prelude::*;\n\
                   \n\
                   pub mod doors;\n\
                   \n\
                   pub struct Game;\n\
                   \n\
                   impl Plugin for Game {\n\
                   \x20   fn build(&self, _app: &mut App) {}\n\
                   }\n\
                   \n\
                   // REGIA:SCRIPTS\n";

const DOORS: &str = "use regia::prelude::*;\n\
                     \n\
                     #[derive(Default, regia::ai::BtTask)]\n\
                     pub struct OpenDoor;\n\
                     \n\
                     fn ring(inbox: &mut LogicInbox) {\n\
                     \x20   inbox.push(\"door_opened\");\n\
                     }\n";

/// A project with the game crate `my-game` (`my_game::doors::OpenDoor` derived, the event
/// `door_opened` pushed from code) and an open graph: Start (1) wired to an action on the
/// derived task (2), which feeds an action on an undeclared task (3), with a local `health`.
fn binding_project(tag: &str) -> (PathBuf, World) {
    let root = regia_test_utils::unique_temp_dir(tag);
    write_file(&root.join("Regia.toml"), "[project]\nname = \"g\"\n");
    write_file(
        &root.join("game/Cargo.toml"),
        "[package]\nname = \"my-game\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    );
    write_file(&root.join("game/src/lib.rs"), LIB);
    write_file(&root.join("game/src/doors.rs"), DOORS);
    let mut world = World::new();
    world.insert_resource(UndoStack::new());
    world.insert_resource(crate::agent_ext::EditorProject {
        root: Some(root.clone()),
    });
    world
        .get_resource_or_insert_with(LogicEditor::default)
        .new_graph(Some(root.join("assets/logic/door.logic.ron")));
    let action = |task: &str, id| LogicOp::AddAction {
        task: task.into(),
        set: BTreeMap::new(),
        id: Some(id),
        at: None,
    };
    let ops = vec![
        LogicOp::SetLocal {
            name: "health".into(),
            default: Some(Literal::Int(3)),
        },
        LogicOp::AddEvent {
            rule: "open".into(),
            event: LogicEvent::Start,
            priority: 0,
            cooldown_ticks: 0,
            id: Some(1),
            at: None,
        },
        action("my_game::doors::OpenDoor", 2),
        action("my_game::Nope", 3),
        LogicOp::Connect { from: 1, to: 2 },
        LogicOp::Connect { from: 2, to: 3 },
    ];
    panel::apply(&mut world, vec![PanelEdit::Ops("build".into(), None, ops)], false);
    let editor = world.resource::<LogicEditor>();
    assert_eq!(editor.doc.nodes.len(), 3, "build refused: {}", editor.toast);
    (root, world)
}

fn call(world: &mut World, method: &str, params: Value) -> Result<Value, regia_agent::protocol::RpcError> {
    let (_, handler) = crate::agent_ext::all_methods()
        .into_iter()
        .find(|(s, _)| s.name == method)
        .unwrap_or_else(|| panic!("no method {method}"));
    handler(world, &params)
}

/// `(code, severity, node)` of each issue `editor.logic_state` lists.
fn issues(world: &mut World) -> Vec<(String, String, Option<u64>)> {
    let state = call(world, "editor.logic_state", json!({})).expect("logic_state");
    state["issues"]
        .as_array()
        .expect("issues")
        .iter()
        .map(|i| {
            (
                i["code"].as_str().unwrap_or_default().to_string(),
                i["severity"].as_str().unwrap_or_default().to_string(),
                i["node"].as_u64(),
            )
        })
        .collect()
}

fn task_of(world: &World, node: u32) -> String {
    match &world.resource::<LogicEditor>().doc.nodes[&node].kind {
        LogicNodeKind::Action { task, .. } => task.clone(),
        other => panic!("node {node} is a {}", other.name()),
    }
}

/// LOG-11 (KI-ED-077): with the game crate scanned, an action on a task path nothing declares is
/// an `unknown_task` error (before: a warning the graph still saved with), the derived game task
/// is no issue, and `editor.logic_binding_catalog` lists the code's task and event, the graph's
/// typed variable and a built-in task's parameters.
#[test]
fn ki_ed_077_an_unknown_task_is_an_error_once_the_game_crate_is_scanned() {
    let (root, mut world) = binding_project("logic-binding-unknown-task");
    let found = issues(&mut world);
    assert!(
        found.contains(&("unknown_task".into(), "error".into(), Some(3))),
        "an undeclared task is an error: {found:?}"
    );
    assert!(
        !found
            .iter()
            .any(|(code, _, node)| code == "unknown_task" && *node == Some(2)),
        "the derived game task is known: {found:?}"
    );
    let err = super::save(&mut world, None).expect_err("an unknown task blocks the save");
    assert_eq!(err.code, "invalid_graph");

    let catalog = call(&mut world, "editor.logic_binding_catalog", json!({})).expect("catalog");
    assert_eq!(catalog["authoritative"], true);
    assert_eq!(catalog["game_crate"]["name"], "my_game");
    let task = catalog["tasks"]
        .as_array()
        .expect("tasks")
        .iter()
        .find(|t| t["path"] == "my_game::doors::OpenDoor")
        .expect("the derived task is listed");
    assert_eq!(task["source"], "code");
    assert_eq!(task["file"], "game/src/doors.rs");
    assert_eq!(task["line"], 4);
    assert!(
        catalog["tasks"]
            .as_array()
            .expect("tasks")
            .iter()
            .any(|t| t["path"] == "logic::SetBlackboard" && t["source"] == "builtin")
    );
    assert!(
        catalog["events"]
            .as_array()
            .expect("events")
            .contains(&json!("door_opened"))
    );
    assert!(
        catalog["variables"]
            .as_array()
            .expect("variables")
            .contains(&json!({ "key": "local/health", "type": "int", "scope": "local" }))
    );

    // Pointing the action at a listed task clears the error.
    panel::apply(
        &mut world,
        vec![PanelEdit::Ops(
            "task".into(),
            None,
            vec![LogicOp::SetTask {
                node: 3,
                task: "logic::SetBlackboard".into(),
            }],
        )],
        false,
    );
    let catalog = call(&mut world, "editor.logic_binding_catalog", json!({ "node": 3 })).expect("catalog");
    let names: Vec<&str> = catalog["params"]
        .as_array()
        .expect("params")
        .iter()
        .filter_map(|p| p["name"].as_str())
        .collect();
    assert_eq!(names, ["key", "op", "value"]);
    assert_eq!(
        catalog["params"][1]["choices"],
        json!(["set", "increment", "append"])
    );
    let found = issues(&mut world);
    assert!(
        !found.iter().any(|(code, _, _)| code == "unknown_task"),
        "{found:?}"
    );
    let wrong =
        call(&mut world, "editor.logic_binding_catalog", json!({ "node": 1 })).expect_err("an event node");
    assert_eq!(
        wrong.data.as_ref().map(|d| d["reason"].clone()),
        Some(json!("not_an_action"))
    );
    let _ = std::fs::remove_dir_all(root);
}

/// Without a game crate the task list is not complete: an undeclared task stays a warning.
#[test]
fn an_unknown_task_stays_a_warning_without_a_game_crate() {
    let (root, mut world) = binding_project("logic-binding-no-crate");
    std::fs::remove_file(root.join("game/Cargo.toml")).expect("remove the crate manifest");
    // Without the crate the derived task (2) is unknown too; the rule reports its first unknown task.
    let found = issues(&mut world);
    assert!(
        found.contains(&("unknown_task".into(), "warning".into(), Some(2))),
        "{found:?}"
    );
    assert!(
        !found.iter().any(|(_, severity, _)| severity == "error"),
        "{found:?}"
    );
    let catalog = call(&mut world, "editor.logic_binding_catalog", json!({})).expect("catalog");
    assert_eq!(catalog["authoritative"], false);
    let _ = std::fs::remove_dir_all(root);
}

/// COD-03: New handler writes `game/src/logic_handlers.rs` with a registered `BtTask` stub, adds
/// the module to `lib.rs` above the scripts marker, points the action at the new task in one undo
/// step (undo restores the old task and leaves the code), and the catalog knows the task so the
/// graph has no `unknown_task` issue. A second handler appends to the same file; a taken name is
/// refused.
#[test]
fn cod_03_new_handler_writes_a_registered_stub_and_sets_the_task_in_one_undo_step() {
    let (root, mut world) = binding_project("logic-new-handler");
    let dry = call(
        &mut world,
        "editor.logic_new_handler",
        json!({ "node": 3, "name": "RingBell", "dry_run": true }),
    )
    .expect("dry run");
    assert_eq!(dry["task"], "my_game::logic_handlers::RingBell");
    assert!(
        !root.join("game/src/logic_handlers.rs").exists(),
        "a dry run writes nothing"
    );
    assert_eq!(task_of(&world, 3), "my_game::Nope");

    let out = call(
        &mut world,
        "editor.logic_new_handler",
        json!({ "node": 3, "name": "RingBell" }),
    )
    .expect("new handler");
    assert_eq!(out["task"], "my_game::logic_handlers::RingBell");
    assert_eq!(out["path"], "game/src/logic_handlers.rs");
    assert_eq!(out["created_file"], true);
    assert_eq!(out["module_added"], true);
    assert_eq!(out["wired"], false);
    assert_eq!(out["opened"], false);
    let text = std::fs::read_to_string(root.join("game/src/logic_handlers.rs")).expect("handlers file");
    assert!(text.contains(
        "registry.register_factory(\"my_game::logic_handlers::RingBell\", || Box::new(RingBell));\n    // REGIA:LOGIC_HANDLERS"
    ));
    assert!(text.contains("pub struct RingBell;"));
    assert!(text.contains("impl BtTask for RingBell {"));
    let line = usize::try_from(out["line"].as_u64().expect("line")).expect("line fits");
    assert_eq!(
        text.lines().nth(line - 1).map(str::trim),
        Some("BtStatus::Success")
    );
    let lib = std::fs::read_to_string(root.join("game/src/lib.rs")).expect("lib.rs");
    assert!(lib.contains("pub mod logic_handlers;\n// REGIA:SCRIPTS"), "{lib}");

    assert_eq!(task_of(&world, 3), "my_game::logic_handlers::RingBell");
    let found = issues(&mut world);
    assert!(
        !found.iter().any(|(code, _, _)| code == "unknown_task"),
        "{found:?}"
    );
    // A rescan finds the stub through its registration line.
    let catalog = call(
        &mut world,
        "editor.logic_binding_catalog",
        json!({ "refresh": true }),
    )
    .expect("catalog");
    assert!(
        catalog["tasks"]
            .as_array()
            .expect("tasks")
            .iter()
            .any(|t| t["path"] == "my_game::logic_handlers::RingBell" && t["source"] == "code")
    );

    assert!(undo_world(&mut world), "one undo step");
    assert_eq!(task_of(&world, 3), "my_game::Nope", "undo restores the old task");
    assert!(
        root.join("game/src/logic_handlers.rs").exists(),
        "undo leaves the code"
    );

    let second = call(
        &mut world,
        "editor.logic_new_handler",
        json!({ "node": 2, "name": "LockDoor" }),
    )
    .expect("second handler");
    assert_eq!(second["created_file"], false);
    assert_eq!(second["module_added"], false);
    let text = std::fs::read_to_string(root.join("game/src/logic_handlers.rs")).expect("handlers file");
    assert!(text.contains("pub struct RingBell;") && text.contains("pub struct LockDoor;"));
    assert_eq!(text.matches("// REGIA:LOGIC_HANDLERS").count(), 1);
    let lib = std::fs::read_to_string(root.join("game/src/lib.rs")).expect("lib.rs");
    assert_eq!(lib.matches("pub mod logic_handlers;").count(), 1);

    for (params, reason) in [
        (json!({ "node": 3, "name": "LockDoor" }), "handler_exists"),
        (json!({ "node": 3, "name": "lock_door" }), "bad_name"),
        (json!({ "node": 1, "name": "Other" }), "not_an_action"),
        (json!({ "node": 99, "name": "Other" }), "unknown_node"),
    ] {
        let err = call(&mut world, "editor.logic_new_handler", params).expect_err(reason);
        assert_eq!(
            err.data.as_ref().map(|d| d["reason"].clone()),
            Some(json!(reason))
        );
    }
    let _ = std::fs::remove_dir_all(root);
}
