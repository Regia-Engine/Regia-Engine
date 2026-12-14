// SPDX-License-Identifier: MPL-2.0
//! Open graph documents and stable targets for the global undo stack.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use regia_ecs::prelude::*;
use serde::Serialize;

use super::clipboard::Editor;
use crate::agent_parity::{
    GRAPH_CLOSE_TAB, GRAPH_NEW_TAB, GRAPH_SWITCH_TAB, action_button, action_selectable,
};

static NEXT_SESSION: AtomicU64 = AtomicU64::new(1);
const MAX_TABS: usize = 32;

pub(crate) fn new_session() -> u64 {
    NEXT_SESSION.fetch_add(1, Ordering::Relaxed)
}

pub(crate) trait Document: Editor + Default {
    fn session(&self) -> u64;
    fn path(&self) -> Option<&Path>;
    fn dirty(&self) -> bool;
    fn new_tab(&mut self);
    fn carry_workspace_state(&mut self, _previous: &mut Self) {}
}

struct Parked<T> {
    editor: T,
    dirty: bool,
}

#[derive(Resource)]
struct Tabs<T: Document>(BTreeMap<u64, Parked<T>>);

impl<T: Document> Default for Tabs<T> {
    fn default() -> Self {
        Self(BTreeMap::new())
    }
}

pub(crate) fn update<T: Document>(world: &mut World, session: u64, change: impl FnOnce(&mut T)) -> bool {
    if let Some(mut editor) = world.get_resource_mut::<T>()
        && editor.session() == session
    {
        change(&mut editor);
        return true;
    }
    if let Some(mut tabs) = world.get_resource_mut::<Tabs<T>>()
        && let Some(tab) = tabs.0.get_mut(&session)
    {
        change(&mut tab.editor);
        tab.dirty = tab.editor.dirty();
        return true;
    }
    false
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum Action {
    List,
    New,
    Switch(u64),
    Close(u64),
}

#[derive(Serialize)]
pub(crate) struct Info {
    id: u64,
    path: Option<String>,
    active: bool,
    dirty: bool,
}

fn info<T: Document>(editor: &T, active: bool, dirty: bool) -> Info {
    Info {
        id: editor.session(),
        path: editor.path().map(|path| path.display().to_string()),
        active,
        dirty,
    }
}

fn list<T: Document>(world: &World, report_active_dirty: bool) -> Vec<Info> {
    let mut list = world
        .get_resource::<Tabs<T>>()
        .into_iter()
        .flat_map(|tabs| tabs.0.values().map(|tab| info(&tab.editor, false, tab.dirty)))
        .collect::<Vec<_>>();
    if let Some(editor) = world.get_resource::<T>().filter(|editor| editor.is_open()) {
        list.push(info(editor, true, report_active_dirty && editor.dirty()));
    }
    list.sort_by_key(|tab| tab.id);
    list
}

pub(crate) fn documents<T: Document>(world: &World) -> impl Iterator<Item = &T> {
    world
        .get_resource::<T>()
        .filter(|editor| editor.is_open())
        .into_iter()
        .chain(
            world
                .get_resource::<Tabs<T>>()
                .into_iter()
                .flat_map(|tabs| tabs.0.values().map(|tab| &tab.editor)),
        )
}

pub(crate) fn activate<T: Document>(world: &mut World, mut editor: T) {
    if let Some(mut previous) = world.remove_resource::<T>() {
        editor.carry_workspace_state(&mut previous);
        if previous.is_open() {
            park(world, previous);
        }
    }
    world.insert_resource(editor);
}

pub(crate) fn autosave_key<T: Document>(kind: &str, editor: &T) -> crate::doc_autosave::DocKey {
    let mut key = crate::doc_autosave::DocKey::new(kind, editor.path());
    if key.original.is_none() {
        key.label = format!("{} {}", key.label, editor.session());
    }
    key
}

pub(crate) fn save<T: Document>(
    world: &mut World,
    key: &crate::doc_autosave::DocKey,
    save: impl FnOnce(&mut World) -> Result<(), String>,
) -> Result<(), String> {
    let Some(id) = documents::<T>(world)
        .find(|editor| editor.dirty() && autosave_key(&key.kind, *editor).id() == key.id())
        .map(Document::session)
    else {
        return Ok(());
    };
    let previous = world
        .get_resource::<T>()
        .filter(|editor| editor.is_open())
        .map(Document::session);
    run::<T>(world, Action::Switch(id))?;
    let saved = save(world);
    if let Some(previous) = previous.filter(|previous| *previous != id) {
        run::<T>(world, Action::Switch(previous))?;
    }
    saved
}

fn park<T: Document>(world: &mut World, editor: T) {
    world.init_resource::<Tabs<T>>();
    let id = editor.session();
    let dirty = editor.dirty();
    world
        .resource_mut::<Tabs<T>>()
        .0
        .insert(id, Parked { editor, dirty });
}

pub(crate) fn run<T: Document>(world: &mut World, action: Action) -> Result<Vec<Info>, String> {
    let active = world.get_resource::<T>();
    let active_id = active.filter(|editor| editor.is_open()).map(Document::session);
    let missing = || tr!("ed-graph-kit-tab-missing", "The graph tab is closed.");
    let dirty = || tr!("ed-graph-kit-tab-dirty", "Save the graph before closing its tab.");
    match action {
        Action::List => {}
        Action::New => {
            if list::<T>(world, false).len() >= MAX_TABS {
                return Err(tr!(
                    "ed-graph-kit-tab-limit",
                    "Close a graph tab before opening another."
                ));
            }
            let mut editor = T::default();
            editor.new_tab();
            activate::<T>(world, editor);
        }
        Action::Switch(id) if active_id == Some(id) => {}
        Action::Switch(id) => {
            let editor = world
                .get_resource_mut::<Tabs<T>>()
                .and_then(|mut tabs| tabs.0.remove(&id))
                .ok_or_else(missing)?;
            activate::<T>(world, editor.editor);
        }
        Action::Close(id) if active_id == Some(id) => {
            if active.is_some_and(T::dirty) {
                return Err(dirty());
            }
            let previous = world.remove_resource::<T>();
            let mut next = world
                .get_resource_mut::<Tabs<T>>()
                .and_then(|mut tabs| tabs.0.pop_last())
                .map_or_else(T::default, |(_, tab)| tab.editor);
            if let Some(mut previous) = previous {
                next.carry_workspace_state(&mut previous);
            }
            world.insert_resource(next);
        }
        Action::Close(id) => {
            let mut tabs = world.get_resource_mut::<Tabs<T>>().ok_or_else(missing)?;
            if tabs.0.get(&id).ok_or_else(missing)?.dirty {
                return Err(dirty());
            }
            tabs.0.remove(&id);
        }
    }
    Ok(list::<T>(world, true))
}

pub(crate) fn toolbar<T: Document>(ui: &mut egui::Ui, world: &World) -> Option<Action> {
    // The document toolbar already shows the active dirty status. Parked tabs store theirs.
    let tabs = list::<T>(world, false);
    let mut selected = None;
    ui.horizontal_wrapped(|ui| {
        if action_button(ui, &GRAPH_NEW_TAB).clicked() {
            selected = Some(Action::New);
        }
        for tab in tabs {
            let title = tab.path.as_ref().map_or_else(
                || tr!("ed-graph-kit-tab-untitled", "Untitled { $id }", id = tab.id),
                |path| {
                    Path::new(path)
                        .file_name()
                        .map_or_else(|| path.clone(), |name| name.to_string_lossy().into_owned())
                },
            );
            let label = if tab.dirty { format!("{title} *") } else { title };
            ui.push_id(tab.id, |ui| {
                if action_selectable(ui, &GRAPH_SWITCH_TAB, &label, tab.active).clicked() {
                    selected = Some(Action::Switch(tab.id));
                }
                if tab.active && action_button(ui, &GRAPH_CLOSE_TAB).clicked() {
                    selected = Some(Action::Close(tab.id));
                }
            });
        }
    });
    selected.filter(|_| {
        crate::canvas_keys::first_in_frame(
            ui.ctx(),
            ui.id().with("graph-tabs-toolbar"),
            ui.ctx().cumulative_frame_nr(),
        )
    })
}
