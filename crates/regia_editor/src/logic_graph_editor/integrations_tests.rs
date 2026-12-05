// SPDX-License-Identifier: MPL-2.0
//! The Logic Graph palette's sequencer, audio, input and net nodes (KI-GP-027 part 1, ADR-10294,
//! and part 2): the `OnSequenceMarker`, `InputAction` and `OnNetMessage` arms and the
//! `logic::PlaySequence`, `logic::StopSequence` and `logic::PlayCue` actions with their starting
//! parameters, through the panel's palette and the agent's `editor.logic_palette_search` /
//! `editor.logic_edit` path. Counters only.

use regia_ai::logic::{Binding, LogicEvent};
use regia_ai::logic_edit::{LogicNodeKind, LogicOp};
use regia_ai::state_tree::Literal;
use serde_json::{Value, json};

use super::panel;
use super::*;
use crate::command::UndoStack;

/// An empty project with `assets/logic/door.logic.ron` (no rules) open in the editor.
fn project(tag: &str) -> World {
    let root = regia_test_utils::unique_temp_dir(tag);
    let path = root.join("assets/logic/door.logic.ron");
    std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, "(format_version: 1, rules: [])").expect("write");
    std::fs::rename(&tmp, &path).expect("rename");
    let mut world = World::new();
    world.insert_resource(UndoStack::new());
    world.insert_resource(crate::agent_ext::EditorProject { root: Some(root) });
    world
        .get_resource_or_insert_with(LogicEditor::default)
        .open(&path)
        .expect("opens");
    world
}

fn ok(world: &mut World, method: &str, params: Value) -> Value {
    let (_, handler) = crate::agent_ext::all_methods()
        .into_iter()
        .find(|(s, _)| s.name == method)
        .unwrap_or_else(|| panic!("no method {method}"));
    handler(world, &params).unwrap_or_else(|e| panic!("{method} failed: {e:?}"))
}

/// A stand-in for the bridge's task (the editor does not link it).
struct Succeed;

impl regia_ai::BtTask for Succeed {
    fn tick(&mut self, _ctx: &mut regia_ai::BtContext<'_>) -> regia_ai::BtStatus {
        regia_ai::BtStatus::Success
    }
}

fn string(value: &str) -> Binding {
    Binding::Literal(Literal::String(value.to_string()))
}

/// Rule 8 (AGENTS.md): the agent-guide page's Palette (editor) section documents every palette
/// arm the agent's `editor.logic_palette_search` can reach, including the `Net message` arm with
/// its `"net message"` search label. This reads the checked-in guide, so it fails if the product
/// grows a palette arm the how-to under-enumerates.
#[test]
fn the_guide_lists_every_palette_event_arm_the_agent_searches() {
    let root = regia_test_utils::book::workspace_root();
    let guide = std::fs::read_to_string(root.join("book/agents/logic-graph.md"))
        .expect("book/agents/logic-graph.md at the workspace root");
    // The Palette (editor) section: from its heading to the next `## ` section heading.
    let palette = guide
        .split_once("### Palette (editor)")
        .map(|(_, rest)| {
            rest.split_once("\n## ")
                .map(|(section, _)| section)
                .unwrap_or(rest)
        })
        .unwrap_or_else(|| panic!("no `### Palette (editor)` section in the guide"));
    for (label, search) in [
        ("Sequence marker", "sequence marker"),
        ("Input action", "input action"),
        ("Net message", "net message"),
    ] {
        assert!(
            palette.contains(label),
            "the Palette (editor) section does not list the `{label}` arm:\n{palette}"
        );
        assert!(
            palette.contains(&format!("\"{search}\"")),
            "the Palette (editor) section does not give the `{label}` arm's `\"{search}\"` search label"
        );
    }
}

/// The palette lists the two arms and the three actions, each action with its starting
/// parameters, and every task path once even when a registry also has them.
#[test]
fn the_palette_offers_the_sequencer_audio_and_input_nodes() {
    let mut world = World::new();
    let mut registry = regia_ai::BtTaskRegistry::default();
    registry.register_factory("logic::PlaySequence", || Box::new(Succeed));
    world.insert_resource(registry);
    let tasks = palette_tasks(&world);
    for task in ["logic::PlaySequence", "logic::StopSequence", "logic::PlayCue"] {
        assert_eq!(
            tasks.iter().filter(|t| *t == task).count(),
            1,
            "{task} once in {tasks:?}"
        );
    }
    let palette = panel::palette(&tasks);
    let entry = |group: &str, label: &str| {
        palette
            .iter()
            .find(|(g, l, _)| *g == group && l == label)
            .map(|(_, _, op)| op.clone())
            .unwrap_or_else(|| panic!("{group}: {label} in the palette"))
    };
    match entry("Events", "Sequence marker") {
        LogicOp::AddEvent {
            event: LogicEvent::OnSequenceMarker { sequence, marker },
            ..
        } => assert_eq!(
            (sequence.as_str(), marker.as_str()),
            ("sequence.seq.ron", "marker")
        ),
        other => panic!("{other:?}"),
    }
    match entry("Events", "Input action") {
        LogicOp::AddEvent {
            event: LogicEvent::InputAction { action },
            ..
        } => assert_eq!(action, "action"),
        other => panic!("{other:?}"),
    }
    match entry("Events", "Net message") {
        LogicOp::AddEvent {
            event: LogicEvent::OnNetMessage { message },
            ..
        } => assert_eq!(message, "message"),
        other => panic!("{other:?}"),
    }
    for (task, key, value) in [
        ("logic::PlaySequence", "sequence", "sequence.seq.ron"),
        ("logic::StopSequence", "sequence", "sequence.seq.ron"),
        ("logic::PlayCue", "cue", "cue.cue.ron"),
    ] {
        match entry("Actions", task) {
            LogicOp::AddAction { set, .. } => {
                assert_eq!(set.len(), 1, "{task}: {set:?}");
                assert_eq!(set.get(key), Some(&string(value)), "{task}");
            }
            other => panic!("{other:?}"),
        }
    }
}

/// The agent finds the nodes by fuzzy search, adds them with the hits' ops (one undo step each),
/// names and wires a sequence-marker rule to a cue and an input rule to a sequence, and the graph
/// validates and saves as the arms the runtime bridge raises.
#[test]
fn the_agent_builds_a_sequencer_audio_and_input_graph_from_the_palette() {
    let mut world = project("logic-p3-palette");
    let add = |world: &mut World, query: &str, label: &str| -> u32 {
        let found = ok(world, "editor.logic_palette_search", json!({ "query": query }));
        let hit = found["hits"]
            .as_array()
            .and_then(|h| h.iter().find(|h| h["label"] == label))
            .cloned()
            .unwrap_or_else(|| panic!("{query}: {label} in {found}"));
        let next = editor(world).doc.next_id;
        let undo = world.resource::<UndoStack>().undo_depth();
        ok(world, "editor.logic_edit", json!({ "ops": hit["ops"] }));
        assert_eq!(world.resource::<UndoStack>().undo_depth(), undo + 1, "{label}");
        next
    };
    let marker = add(&mut world, "sequence marker", "Sequence marker");
    let cue = add(&mut world, "play cue", "logic::PlayCue");
    let input = add(&mut world, "input action", "Input action");
    let play = add(&mut world, "play sequence", "logic::PlaySequence");
    let stop = add(&mut world, "stop sequence", "logic::StopSequence");
    // A palette event starts unnamed, as every palette arm does: the agent names the two rules.
    let edited = ok(
        &mut world,
        "editor.logic_edit",
        json!({ "ops": [
            { "op": "set_event", "node": marker, "rule": "creaked" },
            { "op": "set_event", "node": input, "rule": "open" },
            { "op": "connect", "from": marker, "to": cue },
            { "op": "connect", "from": input, "to": play },
            { "op": "connect", "from": play, "to": stop },
        ] }),
    );
    assert_eq!(edited["valid"], true, "{edited}");
    let doc = &editor(&world).doc;
    assert!(matches!(
        doc.nodes.get(&cue).map(|n| &n.kind),
        Some(LogicNodeKind::Action { task, set }) if task == "logic::PlayCue" && set.get("cue") == Some(&string("cue.cue.ron"))
    ));
    let def = doc.to_def();
    let events: Vec<&LogicEvent> = def.rules.iter().map(|r| &r.event).collect();
    assert_eq!(
        events,
        vec![
            &LogicEvent::OnSequenceMarker {
                sequence: "sequence.seq.ron".into(),
                marker: "marker".into()
            },
            &LogicEvent::InputAction {
                action: "action".into()
            },
        ]
    );
    let tasks: Vec<Vec<&str>> = def
        .rules
        .iter()
        .map(|r| r.actions.iter().map(|a| a.task.as_str()).collect())
        .collect();
    assert_eq!(
        tasks,
        vec![
            vec!["logic::PlayCue"],
            vec!["logic::PlaySequence", "logic::StopSequence"]
        ]
    );
    let validated = ok(&mut world, "editor.logic_validate", json!({}));
    assert_eq!(validated["issues"], json!([]), "{validated}");
    assert_eq!(
        regia_ai::logic::LogicEvent::InputAction {
            action: "action".into()
        }
        .inbox_name()
        .as_deref(),
        Some("input_action:action"),
        "the arm the input route raises"
    );
}

fn editor(world: &World) -> &LogicEditor {
    world.resource::<LogicEditor>()
}
