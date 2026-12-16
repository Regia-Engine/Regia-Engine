// SPDX-License-Identifier: MPL-2.0
//! Clipboard adapter for logic rule chains.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use regia_ai::logic_edit::{LogicGraphDoc, LogicNodeKind, LogicOp, NodeId};
use regia_ecs::prelude::*;
use serde::{Deserialize, Serialize};

use super::LogicEditor;
use crate::graph_kit::{clipboard as kit, tabs};

#[derive(Deserialize, Serialize)]
pub(crate) struct Clip {
    fragment: kit::Fragment<NodeId, LogicNodeKind>,
    rules: Vec<NodeId>,
    wires: BTreeMap<NodeId, NodeId>,
}

impl kit::Editor for LogicEditor {
    type Id = NodeId;
    type Clip = Clip;
    const KIND: &'static str = "logic";

    fn is_open(&self) -> bool {
        LogicEditor::is_open(self)
    }

    fn positions(&self) -> BTreeMap<NodeId, kit::Point> {
        self.doc.nodes.iter().map(|(&id, node)| (id, node.pos)).collect()
    }

    fn connections(&self) -> Vec<(NodeId, NodeId)> {
        self.doc.wires.iter().map(|(&from, &to)| (from, to)).collect()
    }

    fn move_nodes(world: &mut World, positions: BTreeMap<NodeId, kit::Point>) -> Result<(), String> {
        let ops: Vec<_> = positions
            .into_iter()
            .map(|(node, at)| LogicOp::MoveNode { node, at })
            .collect();
        super::edit(world, &kit::arrange_label(), None, &ops)
            .map(|_| ())
            .map_err(|err| err.error.message)
    }

    fn primary_selection(&self) -> Option<NodeId> {
        self.selected
    }

    fn restore_primary_selection(&mut self, primary: Option<NodeId>) {
        self.selected = primary;
    }

    fn selected(&self) -> BTreeSet<NodeId> {
        kit::choose(&self.ui.clipboard_selection, self.selected.as_ref())
    }

    fn select(&mut self, mut nodes: BTreeSet<NodeId>) {
        nodes.retain(|id| self.doc.nodes.contains_key(id));
        self.selected = nodes.first().copied();
        self.ui.clipboard_selection = nodes;
    }

    fn capture(&self, nodes: &BTreeSet<NodeId>) -> Result<(Clip, kit::Point), String> {
        let copied: BTreeMap<_, _> = nodes
            .iter()
            .filter_map(|id| self.doc.nodes.get(id).map(|node| (*id, node.kind.clone())))
            .collect();
        let wires = self
            .doc
            .wires
            .iter()
            .filter(|(from, to)| copied.contains_key(from) && copied.contains_key(to))
            .map(|(&from, &to)| (from, to))
            .collect();
        let rules = self
            .doc
            .rules
            .iter()
            .copied()
            .filter(|id| copied.contains_key(id))
            .collect();
        let (fragment, anchor) = kit::Fragment::capture(copied, &self.positions())?;
        Ok((
            Clip {
                fragment,
                rules,
                wires,
            },
            anchor,
        ))
    }

    fn remove(world: &mut World, nodes: &BTreeSet<NodeId>) -> Result<(), String> {
        let ops: Vec<_> = nodes.iter().map(|&node| LogicOp::RemoveNode { node }).collect();
        super::edit(world, &kit::cut_label(), None, &ops)
            .map(|_| ())
            .map_err(|err| err.error.message)
    }

    fn insert(
        world: &mut World,
        label: &str,
        clip: Clip,
        at: kit::Point,
    ) -> Result<BTreeSet<NodeId>, String> {
        let doc = &world.resource::<Self>().doc;
        let ops = paste_ops(doc, clip, at)?;
        super::edit(world, label, None, &ops)
            .map(|created| created.into_iter().collect())
            .map_err(|err| err.error.message)
    }
}

fn paste_ops(doc: &LogicGraphDoc, mut clip: Clip, at: kit::Point) -> Result<Vec<LogicOp>, String> {
    let positions = clip.fragment.positions(at)?;
    let mut ids = BTreeMap::new();
    let mut used_names: BTreeSet<String> = doc
        .rules
        .iter()
        .filter_map(|&id| doc.rule_name(id))
        .map(str::to_owned)
        .collect();
    let mut next = doc.next_id;
    // Event order is semantic, so allocate IDs in source order but add rules in declaration order.
    for old in clip.fragment.nodes.keys().copied() {
        if next == 0 || doc.nodes.contains_key(&next) {
            return Err(kit::id_limit());
        }
        ids.insert(old, next);
        next = next.checked_add(1).ok_or_else(kit::id_limit)?;
    }
    let mut add = |old, kind| {
        let id = ids.get(&old).copied();
        let at = positions.get(&old).copied();
        match kind {
            LogicNodeKind::Event {
                rule,
                event,
                priority,
                cooldown_ticks,
            } => {
                let rule = kit::free_name(&rule, &used_names, |s| !s.is_empty(), 56, "rule");
                used_names.insert(rule.clone());
                LogicOp::AddEvent {
                    rule,
                    event,
                    priority,
                    cooldown_ticks,
                    id,
                    at,
                }
            }
            LogicNodeKind::Condition { condition } => LogicOp::AddCondition { condition, id, at },
            LogicNodeKind::Action { task, set } => LogicOp::AddAction { task, set, id, at },
        }
    };
    let mut ops = Vec::new();
    for old in clip.rules {
        let Some(kind @ LogicNodeKind::Event { .. }) = clip.fragment.nodes.remove(&old) else {
            return Err(kit::invalid_fragment());
        };
        ops.push(add(old, kind));
    }
    for (old, kind) in clip.fragment.nodes {
        if matches!(kind, LogicNodeKind::Event { .. }) {
            return Err(kit::invalid_fragment());
        }
        ops.push(add(old, kind));
    }
    for (from, to) in clip.wires {
        let from = ids.get(&from).copied();
        let to = ids.get(&to).copied();
        match (from, to) {
            (Some(from), Some(to)) => ops.push(LogicOp::Connect { from, to }),
            _ => return Err(kit::invalid_fragment()),
        }
    }
    Ok(ops)
}

impl tabs::Document for LogicEditor {
    fn session(&self) -> u64 {
        self.session
    }

    fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    fn dirty(&self) -> bool {
        (self.path.is_some() || self.doc != LogicGraphDoc::new()) && self.dirty()
    }

    fn carry_workspace_state(&mut self, previous: &mut Self) {
        std::mem::swap(&mut self.breakpoints, &mut previous.breakpoints);
    }

    fn new_tab(&mut self) {
        self.new_graph(None);
    }
}
