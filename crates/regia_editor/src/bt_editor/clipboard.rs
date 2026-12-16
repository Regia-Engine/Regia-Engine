// SPDX-License-Identifier: MPL-2.0
//! Clipboard adapter for the behavior tree node arena.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use regia_ai::{
    DefNode,
    bt_edit::{self, BtOp, MAX_BT_NODES, is_childless, is_decorator},
};
use regia_ecs::prelude::*;
use serde::{Deserialize, Serialize};

use super::BtEditor;
use crate::graph_kit::{clipboard as kit, tabs};

#[derive(Serialize, Deserialize)]
pub(crate) struct Clip {
    fragment: kit::Fragment<usize, DefNode>,
    root: Option<usize>,
}

impl kit::Editor for BtEditor {
    type Id = usize;
    type Clip = Clip;
    const KIND: &'static str = "behavior_tree";

    fn is_open(&self) -> bool {
        BtEditor::is_open(self)
    }

    fn positions(&self) -> BTreeMap<usize, kit::Point> {
        super::panel::node_positions(self)
    }

    fn connections(&self) -> Vec<(usize, usize)> {
        self.doc
            .nodes
            .iter()
            .enumerate()
            .flat_map(|(id, node)| node.children.iter().map(move |&child| (id, child)))
            .collect()
    }

    fn move_nodes(world: &mut World, positions: BTreeMap<usize, kit::Point>) -> Result<(), String> {
        let editor = world.resource::<Self>();
        let mut layout = editor.ui.clipboard_layout.clone();
        layout.extend(positions);
        let after = editor.doc.clone();
        super::commit_clipboard(world, &kit::arrange_label(), after, layout);
        Ok(())
    }

    fn primary_selection(&self) -> Option<usize> {
        self.selected
    }

    fn restore_primary_selection(&mut self, primary: Option<usize>) {
        self.selected = primary;
    }

    fn selected(&self) -> BTreeSet<usize> {
        kit::choose(&self.ui.clipboard_selection, self.selected.as_ref())
    }

    fn select(&mut self, nodes: BTreeSet<usize>) {
        self.selected = nodes.first().copied();
        self.ui.clipboard_selection = nodes;
    }

    fn capture(&self, nodes: &BTreeSet<usize>) -> Result<(Clip, kit::Point), String> {
        let mut copied: BTreeMap<_, _> = nodes
            .iter()
            .filter_map(|&id| self.doc.nodes.get(id).map(|node| (id, node.clone())))
            .collect();
        let picked: BTreeSet<_> = copied.keys().copied().collect();
        for node in copied.values_mut() {
            node.children.retain(|id| picked.contains(id));
        }
        let root = copied.contains_key(&self.doc.root).then_some(self.doc.root);
        let (fragment, anchor) = kit::Fragment::capture(copied, &self.positions())?;
        Ok((Clip { fragment, root }, anchor))
    }

    fn remove(world: &mut World, nodes: &BTreeSet<usize>) -> Result<(), String> {
        let editor = world.resource::<Self>();
        let mut after = editor.doc.clone();
        let ids: BTreeMap<_, _> = (0..after.nodes.len())
            .filter(|id| !nodes.contains(id))
            .enumerate()
            .map(|(new, old)| (old, new))
            .collect();
        let mut layout = BTreeMap::new();
        after.nodes = after
            .nodes
            .into_iter()
            .enumerate()
            .filter_map(|(old, mut node)| {
                let new = *ids.get(&old)?;
                if let Some(pos) = editor.ui.clipboard_layout.get(&old) {
                    layout.insert(new, *pos);
                }
                node.children = node
                    .children
                    .into_iter()
                    .filter_map(|child| ids.get(&child).copied())
                    .collect();
                Some(node)
            })
            .collect();
        after.root = ids.get(&after.root).copied().unwrap_or_default();
        super::commit_clipboard(world, &kit::cut_label(), after, layout);
        Ok(())
    }

    fn insert(world: &mut World, label: &str, clip: Clip, at: kit::Point) -> Result<BTreeSet<usize>, String> {
        let editor = world.resource::<Self>();
        let positions = clip.fragment.positions(at)?;
        let mut after = editor.doc.clone();
        let start = after.nodes.len();
        if start + clip.fragment.nodes.len() > MAX_BT_NODES {
            return Err(tr!(
                "ed-bt-editor-clipboard-node-limit",
                "The pasted nodes exceed the node limit."
            ));
        }
        let ids: BTreeMap<_, _> = clip
            .fragment
            .nodes
            .keys()
            .copied()
            .enumerate()
            .map(|(offset, id)| (id, start + offset))
            .collect();
        let mut layout = editor.ui.clipboard_layout.clone();
        let mut children = BTreeMap::new();
        for (old, mut node) in clip.fragment.nodes {
            let id = ids[&old];
            node.children = node
                .children
                .iter()
                .map(|child| ids.get(child).copied().ok_or_else(kit::invalid_fragment))
                .collect::<Result<_, _>>()?;
            if (!node.children.is_empty() && is_childless(node.kind))
                || (node.children.len() > 1 && is_decorator(node.kind))
            {
                return Err(kit::invalid_fragment());
            }
            children.insert(id, node.children.clone());
            after.nodes.push(node);
            layout.insert(id, positions[&old]);
        }
        let roots = kit::tree_roots(&children, regia_ai::MAX_BT_DEPTH)?;
        let root = if start == 0 {
            clip.root
                .and_then(|id| ids.get(&id).copied())
                .filter(|id| roots.contains(id))
                .or_else(|| roots.first().copied())
                .ok_or_else(kit::invalid_fragment)?
        } else {
            after.root
        };
        bt_edit::apply_op(&mut after, &BtOp::SetRoot { node: root }).map_err(|err| err.message)?;
        super::commit_clipboard(world, label, after, layout);
        Ok(ids.into_values().collect())
    }
}

impl tabs::Document for BtEditor {
    fn session(&self) -> u64 {
        self.session
    }

    fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    fn dirty(&self) -> bool {
        self.has_unsaved_work()
    }

    fn new_tab(&mut self) {
        self.new_tree(None);
    }
}
