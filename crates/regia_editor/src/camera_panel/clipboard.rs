// SPDX-License-Identifier: MPL-2.0
//! Clipboard adapter for the ordered node lists inside camera assets.

use std::collections::{BTreeMap, BTreeSet};

use regia_ecs::prelude::*;
use regia_framework::camera::asset::{CameraAsset, Node};
use regia_framework::camera::driver::CameraAssets;

use super::{CameraPanel, camera_graph, edit, sync_doc, with_panel};
use crate::command::{EditorCommand, UndoStack};
use crate::graph_kit::clipboard::{self as kit, Action, Outcome, Point};

pub(crate) type NodeKey = (usize, Vec<usize>);

pub(super) fn picked(panel: &CameraPanel) -> BTreeSet<NodeKey> {
    kit::choose(&panel.clipboard_selection, panel.selected_node.as_ref())
}

pub(super) fn select(panel: &mut CameraPanel, nodes: BTreeSet<NodeKey>) {
    panel.selected_node = nodes.first().cloned();
    panel.clipboard_selection = nodes;
}

fn roots(nodes: &BTreeSet<NodeKey>) -> Vec<NodeKey> {
    nodes
        .iter()
        .filter(|(rig, path)| !(1..path.len()).any(|depth| nodes.contains(&(*rig, path[..depth].to_vec()))))
        .cloned()
        .collect()
}

fn capture(asset: &CameraAsset, roots: &[NodeKey]) -> Result<Vec<Node>, String> {
    kit::check_node_count(roots.len())?;
    roots
        .iter()
        .map(|(rig, path)| {
            asset
                .rigs
                .get(*rig)
                .and_then(|rig| camera_graph::node_at(rig, path))
                .cloned()
                .ok_or_else(kit::invalid_fragment)
        })
        .collect()
}

fn destination(graph: &camera_graph::RigGraph, layout: &camera_graph::GraphLayout, at: Point) -> NodeKey {
    let rig = layout
        .rig_labels
        .iter()
        .enumerate()
        .min_by(|(_, a), (_, b)| (a[1] - at[1]).abs().total_cmp(&(b[1] - at[1]).abs()))
        .map_or(0, |(rig, _)| rig);
    let distance = |node: &camera_graph::NodeBox| {
        let [x, y, width, height] = node.rect;
        let dx = (at[0] - x - width * 0.5).abs() - width * 0.5;
        let dy = (at[1] - y - height * 0.5).abs() - height * 0.5;
        dx.max(0.0).hypot(dy.max(0.0))
    };
    let closest = layout
        .nodes
        .iter()
        .filter(|node| node.rig == rig)
        .min_by(|a, b| distance(a).total_cmp(&distance(b)));
    let Some(closest) = closest else {
        return (rig, vec![0]);
    };
    let mut path = graph.rigs[rig].nodes[closest.node].path.clone();
    if at[0] >= closest.rect[0] + closest.rect[2] * 0.5
        && let Some(index) = path.last_mut()
    {
        *index += 1;
    }
    (rig, path)
}

fn insert(
    asset: &mut CameraAsset,
    (rig, path): NodeKey,
    nodes: Vec<Node>,
) -> Result<BTreeSet<NodeKey>, String> {
    kit::check_node_count(nodes.len())?;
    let rig_def = asset.rigs.get_mut(rig).ok_or_else(|| {
        tr!(
            "ed-camera-panel-clipboard-no-rig",
            "Add a camera rig before pasting nodes."
        )
    })?;
    let (index, parent) = path.split_last().ok_or_else(kit::invalid_fragment)?;
    let list = edit::list_mut(rig_def, parent).map_err(|err| err.message)?;
    if *index > list.len() {
        return Err(kit::invalid_fragment());
    }
    let end = index + nodes.len();
    list.splice(*index..*index, nodes);
    Ok((*index..end)
        .map(|index| {
            let mut path = parent.to_vec();
            path.push(index);
            (rig, path)
        })
        .collect())
}

struct ClipboardEdit {
    asset: String,
    label: String,
    before: CameraAsset,
    after: CameraAsset,
    document: String,
}

impl ClipboardEdit {
    fn set(world: &mut World, name: &str, document: &str, expected: &CameraAsset, value: &CameraAsset) {
        if let Some(panel) = world.get_resource::<CameraPanel>()
            && panel
                .docs
                .get(name)
                .is_none_or(|doc| doc.document() != document || doc.last != *expected)
        {
            return;
        }
        let Some(mut assets) = world.get_resource_mut::<CameraAssets>() else {
            return;
        };
        if assets.working(name) != Some(expected) {
            return;
        }
        assets.edit(name, |asset| asset.clone_from(value));
        if let Some(mut panel) = world.get_resource_mut::<CameraPanel>() {
            if let Some(doc) = panel.docs.get_mut(name) {
                doc.last.clone_from(value);
            }
            if panel.selected_asset.as_deref() == Some(name) {
                select(&mut panel, BTreeSet::new());
            }
        }
    }
}

impl EditorCommand for ClipboardEdit {
    fn changes_nothing(&self) -> bool {
        self.before == self.after
    }

    fn scopes(&self) -> Vec<crate::command::HistoryScope> {
        vec![crate::command::HistoryScope::path(
            crate::command::scope::CAMERA,
            &self.asset,
        )]
    }
    fn touched(&self) -> Vec<crate::command::CommandTouch> {
        vec![crate::command::CommandTouch::asset(&self.document, None)]
    }
    fn apply(&mut self, world: &mut World) {
        Self::set(world, &self.asset, &self.document, &self.before, &self.after);
    }

    fn revert(&mut self, world: &mut World) {
        Self::set(world, &self.asset, &self.document, &self.after, &self.before);
    }

    fn merge(&mut self, _next: &dyn EditorCommand) -> bool {
        false
    }

    fn changes_level_state(&self) -> bool {
        false
    }

    fn description(&self) -> String {
        format!("{}: {}", self.asset, self.label)
    }
}

fn commit(
    panel: &mut CameraPanel,
    world: &mut World,
    name: &str,
    label: String,
    after: CameraAsset,
) -> Result<(), String> {
    let doc = sync_doc(panel, world, name).ok_or_else(kit::invalid_fragment)?;
    if doc.last == after {
        return Ok(());
    }
    let before = doc.last.clone();
    doc.clipboard_saved.get_or_insert_with(|| before.clone());
    let mut command = ClipboardEdit {
        asset: name.to_owned(),
        label,
        before,
        after,
        document: doc.document(),
    };
    command.apply_or_unwind(world);
    doc.last.clone_from(&command.after);
    world
        .get_resource_or_insert_with(UndoStack::new)
        .push(Box::new(command));
    Ok(())
}

pub(super) fn run(
    panel: &mut CameraPanel,
    world: &mut World,
    action: Action,
) -> Result<Outcome<NodeKey>, String> {
    let name = panel.selected_asset.clone().ok_or_else(kit::no_document)?;
    let asset = world
        .get_resource::<CameraAssets>()
        .and_then(|assets| assets.working(&name))
        .ok_or_else(kit::no_document)?;
    let mut text = None;
    let update_selection = !matches!(action, Action::Copy | Action::Selection);
    let selected = match action {
        Action::Selection => picked(panel),
        Action::Select(_) | Action::SelectAll | Action::BoxSelect(_) => {
            let graph = camera_graph::rig_graph(asset);
            let layout = camera_graph::layout_graph(&graph);
            let positions: BTreeMap<_, _> = layout
                .nodes
                .iter()
                .map(|node| {
                    (
                        (node.rig, graph.rigs[node.rig].nodes[node.node].path.clone()),
                        [node.rect[0], node.rect[1]],
                    )
                })
                .collect();
            match action {
                Action::BoxSelect(rect) => kit::inside(positions, rect),
                Action::Select(nodes) => kit::explicit_selection(nodes, &positions)?,
                _ => positions.into_keys().collect(),
            }
        }
        Action::Copy | Action::Cut => {
            let picked = picked(panel);
            let roots = roots(&picked);
            let nodes = capture(asset, &roots)?;
            let encoded = kit::encode("camera", nodes)?;
            let selected = if matches!(action, Action::Cut) {
                let mut after = asset.clone();
                for (rig, path) in roots.iter().rev() {
                    let name = &asset.rigs[*rig].name;
                    edit::remove_node(&mut after, name, path).map_err(|err| err.message)?;
                }
                commit(panel, world, &name, kit::cut_label(), after)?;
                BTreeSet::new()
            } else {
                picked
            };
            kit::remember(world, &encoded);
            text = Some(encoded);
            selected
        }
        Action::Paste { text, at } => {
            let input = match text.as_deref() {
                Some(text) => text,
                None => kit::recalled(world)?,
            };
            let nodes = kit::decode("camera", input)?;
            let graph = camera_graph::rig_graph(asset);
            let destination = super::canvas::clipboard_destination(world, &name, at)
                .unwrap_or_else(|| destination(&graph, &camera_graph::layout_graph(&graph), at));
            let mut after = asset.clone();
            let added = insert(&mut after, destination, nodes)?;
            commit(panel, world, &name, kit::paste_label(), after)?;
            added
        }
        Action::AutoArrange => {
            return Err(tr!(
                "ed-camera-panel-fixed-layout",
                "The camera diagram uses a fixed layout from pipeline order."
            ));
        }
        Action::Duplicate => {
            let roots = roots(&picked(panel));
            let nodes = capture(asset, &roots)?;
            let (rig, mut path) = roots.last().cloned().ok_or_else(kit::empty_selection)?;
            if let Some(index) = path.last_mut() {
                *index += 1;
            }
            let mut after = asset.clone();
            let added = insert(&mut after, (rig, path), nodes)?;
            commit(panel, world, &name, kit::duplicate_label(), after)?;
            added
        }
    };
    if update_selection {
        select(panel, selected.clone());
    }
    Ok(Outcome {
        selected,
        text,
        positions: None,
    })
}

pub(crate) fn clipboard_action(world: &mut World, action: Action) -> Result<Outcome<NodeKey>, String> {
    with_panel(world, |panel, world| run(panel, world, action))
}
