// SPDX-License-Identifier: MPL-2.0
//! Clipboard adapter for pose nodes and the state subgraphs owned by a copied machine.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use regia_ecs::prelude::*;

use super::model::ModelNode;
use super::{AnimEditor, GraphModel, NodeId, NodeKind, Scope};
use crate::graph_kit::{clipboard as kit, tabs};

impl kit::Editor for AnimEditor {
    type Id = NodeId;
    type Clip = kit::Fragment<NodeId, ModelNode>;
    const KIND: &'static str = "anim";

    fn is_open(&self) -> bool {
        self.graph_session != 0 || !self.docs.graph.nodes.is_empty()
    }

    fn positions(&self) -> BTreeMap<NodeId, kit::Point> {
        let scope = self.ui.scope.as_ref().unwrap_or(&Scope::Root);
        self.docs
            .graph
            .nodes_in(scope)
            .map(|(id, node)| (id, node.pos))
            .collect()
    }

    fn connections(&self) -> Vec<(NodeId, NodeId)> {
        let scope = self.ui.scope.as_ref().unwrap_or(&Scope::Root);
        self.docs
            .graph
            .nodes_in(scope)
            .flat_map(|(id, node)| node.inputs.iter().flatten().map(move |&child| (child, id)))
            .collect()
    }

    fn arrange_nodes(&self) -> BTreeMap<NodeId, crate::graph_kit::arrange::ArrangeNode> {
        let scope = self.ui.scope.as_ref().unwrap_or(&Scope::Root);
        self.positions()
            .into_iter()
            .map(|(id, position)| {
                let node = &self.docs.graph.nodes[&id];
                let pinned = self
                    .ui
                    .canvas_layout
                    .get(scope)
                    .is_some_and(|l| l.position_is_pinned(position));
                (
                    id,
                    crate::graph_kit::arrange::ArrangeNode {
                        position,
                        size: [240.0, 160.0 + node.inputs.len() as f32 * 32.0],
                        pinned,
                    },
                )
            })
            .collect()
    }

    fn move_nodes(world: &mut World, positions: BTreeMap<NodeId, kit::Point>) -> Result<(), String> {
        super::edit(world, &kit::arrange_label(), None, |docs| {
            for (id, at) in positions {
                docs.graph.move_node(id, at)?;
            }
            Ok(())
        })
    }

    fn primary_selection(&self) -> Option<NodeId> {
        self.ui.selected_node
    }

    fn restore_primary_selection(&mut self, primary: Option<NodeId>) {
        self.ui.selected_node = primary;
    }

    fn selected(&self) -> BTreeSet<NodeId> {
        let scope = self.ui.scope.as_ref().unwrap_or(&Scope::Root);
        let mut picked = kit::choose(&self.ui.clipboard_selection, self.ui.selected_node.as_ref());
        picked.retain(|id| {
            self.docs
                .graph
                .nodes
                .get(id)
                .is_some_and(|node| &node.scope == scope)
        });
        picked
    }

    fn select(&mut self, nodes: BTreeSet<NodeId>) {
        self.ui.selected_node = nodes.first().copied();
        self.ui.clipboard_selection = nodes;
    }

    fn capture(&self, selected: &BTreeSet<NodeId>) -> Result<(Self::Clip, kit::Point), String> {
        let graph = &self.docs.graph;
        let scope = self.ui.scope.as_ref().unwrap_or(&Scope::Root);
        let owned = owned_nodes(graph, selected);
        let mut nodes = BTreeMap::new();
        for id in &owned {
            let mut node = graph.node(*id)?.clone();
            node.inputs.iter_mut().for_each(|input| {
                *input = input.filter(|child| owned.contains(child));
            });
            if let NodeKind::StateMachine(machine) = &mut node.kind {
                for state in &mut machine.states {
                    state.output = state.output.filter(|output| owned.contains(output));
                }
            }
            nodes.insert(*id, node);
        }
        let anchor = kit::origin(
            nodes
                .values()
                .filter(|node| &node.scope == scope)
                .map(|node| node.pos),
        );
        let positions = nodes
            .iter()
            .map(|(&id, node)| {
                let origin = if &node.scope == scope { anchor } else { [0.0, 0.0] };
                kit::offset(node.pos, origin).map(|relative| (id, relative))
            })
            .collect::<Result<_, _>>()?;
        kit::check_node_count(nodes.len())?;
        Ok((
            kit::Fragment {
                nodes,
                offsets: positions,
            },
            anchor,
        ))
    }

    fn remove(world: &mut World, selected: &BTreeSet<NodeId>) -> Result<(), String> {
        super::edit(world, &kit::cut_label(), None, |docs| {
            let owned = owned_nodes(&docs.graph, selected);
            docs.graph.nodes.retain(|id, _| !owned.contains(id));
            docs.graph.clear_references(|id| owned.contains(&id));
            Ok(())
        })
    }

    fn insert(
        world: &mut World,
        label: &str,
        clip: Self::Clip,
        at: kit::Point,
    ) -> Result<BTreeSet<NodeId>, String> {
        let scope = world.resource::<Self>().ui.scope.clone().unwrap_or(Scope::Root);
        super::edit(world, label, None, |docs| paste(&mut docs.graph, clip, scope, at))
    }
}

fn owned_nodes(graph: &GraphModel, selected: &BTreeSet<NodeId>) -> BTreeSet<NodeId> {
    let mut children: BTreeMap<_, Vec<_>> = BTreeMap::new();
    for (&id, node) in &graph.nodes {
        if let Scope::State { machine, .. } = node.scope {
            children.entry(machine).or_default().push(id);
        }
    }
    let mut owned = selected.clone();
    let mut visit: Vec<_> = selected.iter().copied().collect();
    while let Some(id) = visit.pop() {
        if let Some(children) = children.remove(&id) {
            visit.extend(children.into_iter().filter(|child| owned.insert(*child)));
        }
    }
    owned
}

fn paste(
    graph: &mut GraphModel,
    clip: kit::Fragment<NodeId, ModelNode>,
    destination: Scope,
    at: kit::Point,
) -> Result<BTreeSet<NodeId>, String> {
    graph.check_scope(&destination)?;
    // The selected canvas is the common scope of nodes whose owning machine is outside the clip.
    let is_top = |node: &ModelNode| match &node.scope {
        Scope::Root => true,
        Scope::State { machine, .. } => !clip.nodes.contains_key(machine),
    };
    let positions = clip.positions([0.0, 0.0])?;
    let mut ids = BTreeMap::new();
    let mut next = graph.next_id;
    for &id in clip.nodes.keys() {
        if next == 0 || graph.nodes.contains_key(&next) {
            return Err(kit::id_limit());
        }
        ids.insert(id, next);
        next = next.checked_add(1).ok_or_else(kit::id_limit)?;
    }
    let invalid = kit::invalid_fragment;
    let mut selected = BTreeSet::new();
    let mut links = Vec::new();
    let mut outputs = Vec::new();
    for (&old, source) in &clip.nodes {
        let id = ids[&old];
        let top = is_top(source);
        let mut node = source.clone();
        node.scope = match &node.scope {
            Scope::State { machine, state } if !top => Scope::State {
                machine: ids[machine],
                state: state.clone(),
            },
            _ => destination.clone(),
        };
        node.pos = if top {
            selected.insert(id);
            kit::place(at, positions[&old])?
        } else {
            positions[&old]
        };
        if node.inputs.len() != node.kind.input_names().len() {
            return Err(invalid());
        }
        for (slot, child) in node.inputs.iter_mut().enumerate() {
            if let Some(child) = child.take() {
                links.push((*ids.get(&child).ok_or_else(invalid)?, id, slot));
            }
        }
        if let NodeKind::StateMachine(machine) = &mut node.kind {
            for state in &mut machine.states {
                if let Some(output) = state.output.take() {
                    let scope = Scope::State {
                        machine: id,
                        state: state.name.clone(),
                    };
                    outputs.push((scope, *ids.get(&output).ok_or_else(invalid)?));
                }
            }
        }
        graph.nodes.insert(id, node);
    }
    if owned_nodes(graph, &selected).len() != ids.len() {
        return Err(invalid());
    }
    for id in ids.into_values() {
        graph.check_scope(&graph.node(id)?.scope)?;
    }
    for (child, parent, slot) in links {
        graph.connect(child, parent, &slot.to_string())?;
    }
    for (scope, output) in outputs {
        graph.set_output(&scope, Some(output))?;
    }
    graph.next_id = next;
    Ok(selected)
}

impl tabs::Document for AnimEditor {
    fn session(&self) -> u64 {
        self.graph_session
    }

    fn path(&self) -> Option<&Path> {
        self.graph_path.as_deref()
    }

    fn dirty(&self) -> bool {
        (self.graph_path.is_some()
            || !self.docs.graph.nodes.is_empty()
            || !self.docs.graph.parameters.is_empty())
            && self.graph_dirty()
    }

    fn carry_workspace_state(&mut self, previous: &mut Self) {
        std::mem::swap(&mut self.rig, &mut previous.rig);
        self.preview = Default::default();
        previous.preview = Default::default();
        std::mem::swap(&mut self.docs.edits, &mut previous.docs.edits);
        std::mem::swap(&mut self.edits_path, &mut previous.edits_path);
        std::mem::swap(&mut self.saved_edits, &mut previous.saved_edits);
    }

    fn new_tab(&mut self) {
        self.new_graph(None);
    }
}
