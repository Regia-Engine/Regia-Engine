// SPDX-License-Identifier: MPL-2.0
//! Task docs in the logic graph editor (spec 143 § 4.3): the palette grouped by doc category,
//! rule sentences in `editor.logic_state`, and the `set_action_param` edit op through the agent.

use regia_ai::logic::{Binding, LogicEvent};
use regia_ai::logic_edit::{LogicNodeKind, LogicOp};
use regia_ai::state_tree::{Condition, Literal};
use regia_ai::{BtContext, BtStatus, BtTask, BtTaskRegistry, ParamDoc, ParamKind, TaskDoc};
use serde_json::{Value, json};

use super::*;
use crate::command::UndoStack;

struct Noop;

impl BtTask for Noop {
    fn tick(&mut self, _ctx: &mut BtContext<'_>) -> BtStatus {
        BtStatus::Success
    }
}

fn call(world: &mut World, method: &str, params: Value) -> Result<Value, regia_agent::protocol::RpcError> {
    let (_, handler) = agent::methods()
        .into_iter()
        .find(|(s, _)| s.name == method)
        .unwrap_or_else(|| panic!("no method {method}"));
    handler(world, &params)
}

fn ok(world: &mut World, method: &str, params: Value) -> Value {
    call(world, method, params).unwrap_or_else(|e| panic!("{method} failed: {e:?}"))
}

fn reason(e: &regia_agent::protocol::RpcError) -> String {
    e.data
        .as_ref()
        .and_then(|d| d.get("reason"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

/// A world with a task registry holding a documented game task (`game::OpenDoor`, category
/// "Doors"), an undocumented one (`game::Mystery`) and an open, empty graph.
fn world() -> World {
    let mut world = World::new();
    let mut registry = BtTaskRegistry::default();
    registry.register_factory("game::OpenDoor", || Box::new(Noop));
    registry.register_factory("game::Mystery", || Box::new(Noop));
    registry.register_doc(
        "game::OpenDoor",
        TaskDoc::new("Doors", "Open door", "Swing a door open")
            .param(
                ParamDoc::new("speed", ParamKind::Number, "How fast it swings")
                    .with_default(Literal::Float(1.0)),
            )
            .param(ParamDoc::new("locked", ParamKind::Bool, "Stay shut")),
    );
    world.insert_resource(registry);
    world.insert_resource(UndoStack::new());
    ok(&mut world, "editor.logic_open", json!({ "create": true }));
    world
}

fn edit(world: &mut World, ops: Value) -> Result<Value, regia_agent::protocol::RpcError> {
    call(world, "editor.logic_edit", json!({ "ops": ops }))
}

fn op(op: &LogicOp) -> Value {
    serde_json::to_value(op).expect("op serializes")
}

/// A rule `door` on `trigger_enter` with a `has_key` condition, then `game::OpenDoor`, then
/// `logic::PlayCue` with `cue = door_open`.
fn door_rule(world: &mut World) {
    let ops = [
        LogicOp::AddEvent {
            rule: "door".into(),
            event: LogicEvent::EntityEvent("trigger_enter".into()),
            priority: 0,
            cooldown_ticks: 0,
            id: Some(1),
            at: None,
        },
        LogicOp::AddCondition {
            condition: Condition::Key("entity/has_key".into()),
            id: Some(2),
            at: None,
        },
        LogicOp::AddAction {
            task: "game::OpenDoor".into(),
            set: Default::default(),
            id: Some(3),
            at: None,
        },
        LogicOp::AddAction {
            task: "logic::PlayCue".into(),
            set: [(
                "cue".to_string(),
                Binding::Literal(Literal::String("door_open".into())),
            )]
            .into_iter()
            .collect(),
            id: Some(4),
            at: None,
        },
        LogicOp::Connect { from: 1, to: 2 },
        LogicOp::Connect { from: 2, to: 3 },
        LogicOp::Connect { from: 3, to: 4 },
    ];
    edit(world, Value::Array(ops.iter().map(op).collect())).expect("rule builds");
}

#[test]
fn palette_groups_by_category() {
    let mut world = world();
    let state = ok(&mut world, "editor.logic_state", json!({ "palette": true }));
    let groups = state["palette"]["groups"].as_array().expect("groups").clone();
    let categories: Vec<&str> = groups
        .iter()
        .map(|g| g["category"].as_str().unwrap_or_default())
        .collect();
    assert_eq!(
        categories.last(),
        Some(&"Other"),
        "undocumented tasks come last: {categories:?}"
    );
    let group = |name: &str| {
        groups
            .iter()
            .find(|g| g["category"] == name)
            .unwrap_or_else(|| panic!("no {name} group in {categories:?}"))["tasks"]
            .clone()
    };
    assert_eq!(
        group("Doors"),
        json!([{ "task": "game::OpenDoor", "label": "Open door" }])
    );
    assert!(
        group("Other").as_array().is_some_and(|t| t
            .iter()
            .any(|t| t["task"] == "game::Mystery" && t["label"] == "game::Mystery")),
        "the undocumented task is under Other with its path as label"
    );
    assert!(
        group("Audio").as_array().is_some_and(|t| t
            .iter()
            .any(|t| t["task"] == "logic::PlayCue" && t["label"] == "Play cue")),
        "engine tasks group by their own docs"
    );
    // Every logic:: and rules:: task in the palette is documented (none fall under Other).
    for t in group("Other").as_array().into_iter().flatten() {
        let task = t["task"].as_str().unwrap_or_default();
        assert!(
            !task.starts_with("logic::") && !task.starts_with("rules::"),
            "{task} has no doc"
        );
    }
    let docs = &state["palette"]["docs"];
    assert_eq!(docs["game::OpenDoor"]["params"][0]["key"], "speed");
    assert_eq!(docs["game::OpenDoor"]["params"][0]["kind"], "number");
    assert!(
        state["palette"]["event_keys"]
            .as_array()
            .is_some_and(|k| k.iter().any(|k| k == "other")),
        "the event/ scope's keys are listed"
    );

    // The panel's grouping is the same function.
    let tasks = palette_tasks(&world);
    let docs = palette_docs(&world, &tasks);
    let groups = palette_groups(&tasks, &docs);
    assert_eq!(groups.last().map(|(c, _)| c.as_str()), Some("Other"));
}

#[test]
fn logic_state_has_sentences() {
    let mut world = world();
    door_rule(&mut world);
    let state = ok(&mut world, "editor.logic_state", json!({}));
    assert_eq!(
        state["rules"][0]["sentence"],
        "When **trigger_enter** and `entity/has_key`, then **Open door**, then **Play cue** `door_open`",
        "{state:#}"
    );
}

#[test]
fn set_action_param_through_the_agent() {
    let mut world = world();
    door_rule(&mut world);
    // The single-key op shape, on a game task's documented parameter.
    edit(
        &mut world,
        json!([{ "set_action_param": { "rule": "door", "action": 0, "key": "speed", "value": { "Float": 2.5 } } }]),
    )
    .expect("set_action_param applies");
    let set = |world: &World, id: u32| match &world.resource::<LogicEditor>().doc.nodes[&id].kind {
        LogicNodeKind::Action { set, .. } => set.clone(),
        other => panic!("not an action: {other:?}"),
    };
    assert_eq!(set(&world, 3)["speed"], Binding::Literal(Literal::Float(2.5)));
    // The tagged shape, on an engine task.
    edit(
        &mut world,
        json!([{ "op": "set_action_param", "rule": "door", "action": 1, "key": "cue", "value": { "String": "bell" } }]),
    )
    .expect("engine param applies");
    assert_eq!(
        set(&world, 4)["cue"],
        Binding::Literal(Literal::String("bell".into()))
    );

    // A wrong-typed value is refused and nothing changes.
    let before = world.resource::<LogicEditor>().revision;
    let e = edit(
        &mut world,
        json!([{ "set_action_param": { "rule": "door", "action": 0, "key": "locked", "value": { "Int": 5 } } }]),
    )
    .expect_err("an Int is not a bool");
    assert_eq!(reason(&e), "param_type", "{e:?}");
    let e = edit(
        &mut world,
        json!([{ "set_action_param": { "rule": "door", "action": 1, "key": "cue", "value": { "Bool": true } } }]),
    )
    .expect_err("a Bool is not an asset path");
    assert_eq!(reason(&e), "param_type", "{e:?}");
    let e = edit(
        &mut world,
        json!([{ "set_action_param": { "rule": "door", "action": 0, "key": "colour", "value": { "Int": 1 } } }]),
    )
    .expect_err("undocumented key");
    assert_eq!(reason(&e), "unknown_param", "{e:?}");
    assert_eq!(
        world.resource::<LogicEditor>().revision,
        before,
        "refused edits change nothing"
    );
    assert_eq!(set(&world, 3).get("locked"), None);
}
