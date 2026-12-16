// SPDX-License-Identifier: MPL-2.0
//! Transient event hints for new documents; only explicit use creates document nodes.

use regia_ai::logic::LogicEvent;
use regia_ai::logic_edit::{LogicGraphDoc, LogicNode, LogicNodeKind, LogicOp, NodeId, ROW_HEIGHT};
use regia_ecs::prelude::*;
use serde_json::{Value, json};

use super::LogicEditor;

pub(super) const IDS: [NodeId; 2] = [NodeId::MAX - 1, NodeId::MAX];

fn event(index: usize) -> LogicEvent {
    if index == 0 {
        LogicEvent::Start
    } else {
        LogicEvent::Timer {
            every_ticks: 1,
            jitter_ticks: 0,
        }
    }
}

pub(super) fn label(index: usize) -> String {
    if index == 0 {
        tr!("ed-logic-graph-editor-starter-start", "On start")
    } else {
        tr!("ed-logic-graph-editor-starter-tick", "Each tick")
    }
}

pub(super) fn visible(editor: &LogicEditor, index: usize) -> bool {
    editor.starter_hints
        && !editor.doc.nodes.contains_key(&IDS[index])
        && !editor.doc.rules.iter().any(|id| {
            matches!(
            editor.doc.nodes.get(id).map(|node|&node.kind),
            Some(LogicNodeKind::Event {event:arm,..}) if *arm==event(index))
        })
}

fn position(editor: &LogicEditor, index: usize) -> [f32; 2] {
    let bottom = editor
        .doc
        .nodes
        .values()
        .map(|node| node.pos[1])
        .reduce(f32::max)
        .map_or(0.0, |y| y + ROW_HEIGHT);
    [0.0, bottom + index as f32 * ROW_HEIGHT]
}

pub(super) fn state(editor: &LogicEditor) -> Vec<Value> {
    (0..2)
        .filter(|&i| visible(editor, i))
        .map(|i| {
            json!({
                "event":if i==0 {"start"} else {"tick"}, "dimmed":true, "at":position(editor,i),
            })
        })
        .collect()
}

pub(super) fn canvas_doc(editor: &LogicEditor) -> LogicGraphDoc {
    let mut doc = editor.doc.clone();
    for (index, id) in IDS.into_iter().enumerate().filter(|(i, _)| visible(editor, *i)) {
        doc.nodes.insert(
            id,
            LogicNode {
                kind: LogicNodeKind::Event {
                    rule: label(index),
                    event: event(index),
                    priority: 0,
                    cooldown_ticks: 0,
                },
                pos: position(editor, index),
            },
        );
    }
    doc
}

pub(crate) fn use_hint(
    world: &mut World,
    index: usize,
    to: Option<NodeId>,
) -> Result<NodeId, (&'static str, String)> {
    use_hint_with_node(world, index, to, None)
}

pub(crate) fn use_hint_with_node(
    world: &mut World,
    index: usize,
    to: Option<NodeId>,
    add: Option<(LogicOp, [f32; 2])>,
) -> Result<NodeId, (&'static str, String)> {
    let editor = world
        .get_resource::<LogicEditor>()
        .filter(|e| e.is_open())
        .ok_or((
            "no_graph_open",
            tr!("ed-logic-graph-editor-starter-no-graph", "No logic graph is open"),
        ))?;
    if index >= 2 || !visible(editor, index) {
        return Err((
            "hint_unavailable",
            tr!(
                "ed-logic-graph-editor-starter-unavailable",
                "This graph has no unused hint for that event"
            ),
        ));
    }
    let id = editor.doc.next_id;
    let base = if index == 0 { "on_start" } else { "each_tick" };
    let rule = (0..=editor.doc.rules.len())
        .map(|n| {
            if n == 0 {
                base.to_string()
            } else {
                format!("{base}_{n}")
            }
        })
        .find(|name| editor.doc.find_rule(name).is_none())
        .ok_or((
            "duplicate_name",
            tr!(
                "ed-logic-graph-editor-starter-no-name",
                "Cannot choose a fresh rule name"
            ),
        ))?;
    let mut ops = vec![LogicOp::AddEvent {
        rule,
        event: event(index),
        priority: 0,
        cooldown_ticks: 0,
        id: Some(id),
        at: Some(position(editor, index)),
    }];
    if let Some((mut op, at)) = add {
        let next = id.checked_add(1).ok_or((
            "edit_failed",
            tr!(
                "ed-logic-graph-editor-starter-id-limit",
                "Node identifiers are exhausted"
            ),
        ))?;
        match &mut op {
            LogicOp::AddCondition { id, at: pos, .. } | LogicOp::AddAction { id, at: pos, .. } => {
                *id = Some(next);
                *pos = Some(at);
            }
            _ => {
                return Err((
                    "bad_input",
                    tr!(
                        "ed-logic-graph-editor-starter-target",
                        "A starter output connects to a condition or action"
                    ),
                ));
            }
        }
        ops.push(op);
        ops.push(LogicOp::Connect { from: id, to: next });
    } else if let Some(to) = to {
        ops.extend(super::panel::connect_ops(&editor.doc, id, to));
    }
    super::edit(
        world,
        &tr!("ed-logic-graph-editor-starter-use-label", "Use starter event"),
        None,
        &ops,
    )
    .map_err(|e| (e.error.code, e.error.message))?;
    let mut editor = world.resource_mut::<LogicEditor>();
    editor.ui.forget_canvas();
    Ok(id)
}
