// SPDX-License-Identifier: MPL-2.0
//! Clipboard adapter for state hierarchy and explicit state transitions.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use regia_ai::state_tree::{MAX_STATES, StateDef, Target};
use regia_ai::state_tree_edit;
use regia_ecs::prelude::*;
use serde::{Deserialize, Serialize};

use super::StEditor;
use crate::graph_kit::{clipboard as kit, tabs};

#[derive(Serialize, Deserialize)]
pub(crate) struct Clip {
    fragment: kit::Fragment<String, StateDef>,
    root: Option<String>,
}

fn retain_links(state: &mut StateDef, keep: impl Fn(&str) -> bool) {
    state.children.retain(|name| keep(name));
    state
        .transitions
        .retain(|transition| !matches!(&transition.target, Target::State(name) if !keep(name)));
}

impl kit::Editor for StEditor {
    type Id = String;
    type Clip = Clip;
    const KIND: &'static str = "state_tree";

    fn is_open(&self) -> bool {
        StEditor::is_open(self)
    }

    fn positions(&self) -> BTreeMap<String, kit::Point> {
        state_tree_edit::hierarchy(&self.doc)
            .into_iter()
            .enumerate()
            .map(|(row, (index, depth))| {
                let id = &self.doc.states[index].name;
                (
                    id.clone(),
                    self.ui
                        .clipboard_layout
                        .get(id)
                        .copied()
                        .unwrap_or_else(|| kit::tree_position(row, depth)),
                )
            })
            .collect()
    }

    fn connections(&self) -> Vec<(String, String)> {
        self.doc
            .states
            .iter()
            .flat_map(|state| {
                state
                    .children
                    .iter()
                    .cloned()
                    .chain(state.transitions.iter().filter_map(|transition| {
                        if let Target::State(name) = &transition.target {
                            Some(name.clone())
                        } else {
                            None
                        }
                    }))
                    .map(move |target| (state.name.clone(), target))
            })
            .collect()
    }

    fn move_nodes(world: &mut World, positions: BTreeMap<String, kit::Point>) -> Result<(), String> {
        let editor = world.resource::<Self>();
        let mut layout = editor.ui.clipboard_layout.clone();
        layout.extend(positions);
        let after = editor.doc.clone();
        super::commit_clipboard(world, &kit::arrange_label(), after, layout);
        Ok(())
    }

    fn primary_selection(&self) -> Option<String> {
        self.selected.clone()
    }

    fn restore_primary_selection(&mut self, primary: Option<String>) {
        self.selected = primary;
    }

    fn selected(&self) -> BTreeSet<String> {
        kit::choose(&self.ui.clipboard_selection, self.selected.as_ref())
    }

    fn select(&mut self, nodes: BTreeSet<String>) {
        self.selected = nodes.first().cloned();
        self.ui.clipboard_selection = nodes;
    }

    fn capture(&self, nodes: &BTreeSet<String>) -> Result<(Clip, kit::Point), String> {
        let picked: BTreeSet<_> = self
            .doc
            .states
            .iter()
            .filter(|state| nodes.contains(&state.name))
            .map(|state| state.name.clone())
            .collect();
        let copied = self
            .doc
            .states
            .iter()
            .filter(|state| picked.contains(&state.name))
            .map(|state| {
                let mut state = state.clone();
                retain_links(&mut state, |name| picked.contains(name));
                (state.name.clone(), state)
            })
            .collect();
        let root = picked.contains(&self.doc.root).then(|| self.doc.root.clone());
        let (fragment, anchor) = kit::Fragment::capture(copied, &self.positions())?;
        Ok((Clip { fragment, root }, anchor))
    }

    fn remove(world: &mut World, nodes: &BTreeSet<String>) -> Result<(), String> {
        let editor = world.resource::<Self>();
        let mut after = editor.doc.clone();
        after.states.retain(|state| !nodes.contains(&state.name));
        let remaining: BTreeSet<_> = after.states.iter().map(|state| state.name.clone()).collect();
        for state in &mut after.states {
            retain_links(state, |name| !nodes.contains(name));
        }
        if nodes.contains(&after.root) {
            let children: BTreeSet<_> = after.states.iter().flat_map(|state| &state.children).collect();
            after.root = after
                .states
                .iter()
                .find(|state| !children.contains(&state.name))
                .map_or_else(String::new, |state| state.name.clone());
        }
        let mut layout = editor.ui.clipboard_layout.clone();
        layout.retain(|name, _| remaining.contains(name));
        super::commit_clipboard(world, &kit::cut_label(), after, layout);
        Ok(())
    }

    fn insert(
        world: &mut World,
        label: &str,
        clip: Clip,
        at: kit::Point,
    ) -> Result<BTreeSet<String>, String> {
        let editor = world.resource::<Self>();
        let positions = clip.fragment.positions(at)?;
        let mut after = editor.doc.clone();
        if after.states.len() + clip.fragment.nodes.len() > MAX_STATES {
            return Err(tr!(
                "ed-state-tree-editor-clipboard-state-limit",
                "The pasted nodes exceed the state limit."
            ));
        }
        let mut taken: BTreeSet<_> = after.states.iter().map(|state| state.name.clone()).collect();
        let mut names = BTreeMap::new();
        for old in clip.fragment.nodes.keys() {
            let new = kit::free_name(old, &taken, |s| !s.is_empty(), 56, "state");
            taken.insert(new.clone());
            names.insert(old.clone(), new);
        }
        let mut layout = editor.ui.clipboard_layout.clone();
        let mut inserted = Vec::with_capacity(names.len());
        for (old, mut state) in clip.fragment.nodes {
            state.name.clone_from(&names[&old]);
            state.children = state
                .children
                .into_iter()
                .filter_map(|child| names.get(&child).cloned())
                .collect();
            state.transitions.retain_mut(|transition| {
                if let Target::State(target) = &mut transition.target {
                    let Some(new) = names.get(target) else {
                        return false;
                    };
                    target.clone_from(new);
                }
                true
            });
            layout.insert(state.name.clone(), positions[&old]);
            inserted.push(state);
        }
        let children = inserted
            .iter()
            .map(|state| (state.name.clone(), state.children.clone()))
            .collect();
        let roots = kit::tree_roots(&children, MAX_STATES)?;
        if after.states.is_empty() {
            after.root = clip
                .root
                .as_ref()
                .and_then(|old| names.get(old))
                .filter(|id| roots.contains(id))
                .or_else(|| roots.first())
                .cloned()
                .ok_or_else(kit::invalid_fragment)?;
        }
        after.states.extend(inserted);
        super::commit_clipboard(world, label, after, layout);
        Ok(names.into_values().collect())
    }
}

impl tabs::Document for StEditor {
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
        self.new_tree(None, "");
    }
}
