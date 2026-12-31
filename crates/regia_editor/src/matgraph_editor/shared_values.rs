// SPDX-License-Identifier: MPL-2.0
//! Shared material values editor model, reference finder, global-undo commands, and live
//! renderer synchronization (MAT-07, ADR-14897).
//!
//! All edits to `.matparams.ron` assets — including cross-file renames and delete-to-constant
//! refactors — run as one command on the editor's shared [`UndoStack`]. Editing a default value
//! updates [`regia_matgraph::SharedMaterialValues`] and [`regia_render::RuntimeRenderer`] directly
//! without compiling any material graph.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use regia_ecs::prelude::*;
use regia_matgraph::{
    LevelSharedParamSet, MAX_SHARED_PARAMS, MaterialGraph, MaterialParamSet, Node, ParamRange, ParamValue,
    SharedMaterialValues, SharedParamDecl, SharedParamScope, ValueType, param_value_to_constant_node,
};
use regia_render::RuntimeRenderer;
use serde_json::{Value, json};

use crate::command::{EditorCommand, UndoStack};

use super::model::{MatGraphDoc, valid_node_name};
use super::{FileWrite, MatGraphEditor, project_root, resolve_path, save_refusal, usages, write_atomic};
use crate::atomic_write::{DiskBase, save_checked};

/// One material graph node referencing a shared material value set entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SharedValueReference {
    /// Absolute path to the `.matgraph.ron` file (or empty for an unsaved tab).
    pub graph_path: PathBuf,
    /// Display/project-relative path string.
    pub graph_rel: String,
    /// Name of the [`Node::SharedParam`] node.
    pub node: String,
    /// Set alias or path stored on the node.
    pub set_alias: String,
    /// Parameter name read by the node.
    pub entry: String,
    /// Value type declared on the node.
    pub ty: ValueType,
    /// True when the reference comes from a currently open [`MatGraphEditor`] tab.
    pub open_tab: bool,
}

impl SharedValueReference {
    /// Serializes this reference for agent JSON responses.
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "graph": self.graph_rel,
            "path": self.graph_path.display().to_string(),
            "node": self.node,
            "set_alias": self.set_alias,
            "entry": self.entry,
            "ty": format!("{:?}", self.ty),
            "open_tab": self.open_tab,
        })
    }
}

/// World resource holding the currently open `.matparams.ron` asset in the editor.
#[derive(Resource, Debug)]
pub struct SharedValuesEditor {
    /// Absolute path of the open `.matparams.ron` file.
    pub path: Option<PathBuf>,
    /// Canonical project-relative key used in [`SharedMaterialValues`] and material graphs.
    pub canonical_key: Option<String>,
    /// Current in-memory document.
    pub doc: MaterialParamSet,
    /// Reset scope of the set (`Project` or `Level`).
    pub scope: SharedParamScope,
    /// Document snapshot as last opened or saved (tracks `dirty` across undo/redo).
    saved_snapshot: Option<MaterialParamSet>,
    /// The file as last read or written: a save over other bytes is refused (ADR-8691).
    disk: Option<DiskBase>,
    /// Monotonic edit counter.
    pub revision: u64,
    /// Session counter bumped on every open/create (guards undo commands).
    pub session: u64,
    /// Last session id assigned.
    sessions: u64,
    /// Cached reference scan results for the UI panel.
    pub cached_refs: Vec<SharedValueReference>,
    /// Bumped each time `cached_refs` is rebuilt. The panel copies that list only when this changes.
    refs_stamp: u64,
    /// Last status message.
    pub toast: String,
}

impl Default for SharedValuesEditor {
    fn default() -> Self {
        Self {
            path: None,
            canonical_key: None,
            doc: MaterialParamSet::new(""),
            scope: SharedParamScope::default(),
            saved_snapshot: None,
            disk: None,
            revision: 0,
            session: 0,
            sessions: 0,
            cached_refs: Vec::new(),
            refs_stamp: 0,
            toast: String::new(),
        }
    }
}

impl SharedValuesEditor {
    /// True when the in-memory document differs from the last saved snapshot.
    #[must_use]
    pub fn dirty(&self) -> bool {
        self.session > 0 && self.saved_snapshot.as_ref() != Some(&self.doc)
    }

    /// True when a `.matparams.ron` document is open.
    #[must_use]
    pub fn is_open(&self) -> bool {
        self.session > 0 && self.path.is_some()
    }

    /// Canonical key of the open set (project-relative path if inside the project).
    #[must_use]
    pub fn key(&self) -> Option<&str> {
        self.canonical_key.as_deref()
    }

    /// Stamp of [`Self::cached_refs`]. The panel copies the list only when this changes.
    #[must_use]
    pub(crate) fn refs_stamp(&self) -> u64 {
        self.refs_stamp
    }
}

/// Computes a normalized forward-slash project-relative key when `path` is under `root`.
#[must_use]
pub fn canonical_set_key(root: Option<&Path>, path: &Path) -> String {
    let norm = |p: &Path| p.to_string_lossy().replace('\\', "/");
    if let Some(root) = root {
        let abs_root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        let abs_path = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        if let Ok(rel) = abs_path.strip_prefix(&abs_root) {
            return norm(rel);
        }
        if let Ok(rel) = path.strip_prefix(root) {
            return norm(rel);
        }
    }
    norm(path)
}

/// Checks whether a graph's `Node::SharedParam.set` refers to the shared parameter set at
/// `target_abs` / `target_key`.
fn node_targets_set(
    graph: &MaterialGraph,
    node_set: &str,
    root: Option<&Path>,
    target_abs: &Path,
    target_key: &str,
) -> bool {
    let resolved_ref = graph
        .shared_param_sets
        .get(node_set)
        .map_or(node_set, String::as_str);
    let norm_ref = resolved_ref.replace('\\', "/");
    if norm_ref == target_key {
        return true;
    }
    if let Some(root) = root {
        let candidate = root.join(resolved_ref);
        let cand_key = canonical_set_key(Some(root), &candidate);
        if cand_key == target_key {
            return true;
        }
        let target_norm = target_abs.to_string_lossy().replace('\\', "/");
        if candidate.to_string_lossy().replace('\\', "/") == target_norm {
            return true;
        }
    }
    false
}

struct RefTarget<'a> {
    root: Option<&'a Path>,
    abs: &'a Path,
    key: &'a str,
    entry: Option<&'a str>,
}

/// Scans open [`MatGraphEditor`] tabs and project `.matgraph.ron` files (bounded by
/// [`usages::SCAN_LIMIT`]) for `Node::SharedParam` nodes reading `set_path` (and optionally one
/// specific `entry` name).
#[must_use]
pub fn find_references(
    world: &World,
    set_path: &Path,
    entry_filter: Option<&str>,
) -> Vec<SharedValueReference> {
    let root = project_root(world);
    let target_key = canonical_set_key(root.as_deref(), set_path);
    let target = RefTarget {
        root: root.as_deref(),
        abs: set_path,
        key: &target_key,
        entry: entry_filter,
    };
    let mut out = Vec::new();
    let mut seen_paths: BTreeSet<PathBuf> = BTreeSet::new();

    if let Some(editor) = world.get_resource::<MatGraphEditor>() {
        for (_session, tab_path, doc) in editor.open_graph_tabs() {
            let (abs, rel) = match tab_path {
                Some(p) => {
                    let canon = std::fs::canonicalize(&p).unwrap_or_else(|_| p.clone());
                    seen_paths.insert(canon);
                    let rel = canonical_set_key(root.as_deref(), &p);
                    (p, rel)
                }
                None => (PathBuf::new(), "<unsaved>".to_string()),
            };
            collect_graph_refs(&doc.graph, &abs, &rel, true, &target, &mut out);
        }
    }

    if let Some(root_path) = root.as_deref() {
        for file in usages::project_files(root_path, &[".matgraph.ron"]) {
            let canon = std::fs::canonicalize(&file).unwrap_or_else(|_| file.clone());
            if seen_paths.contains(&canon) {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(&file) else {
                continue;
            };
            let Ok(graph) = MaterialGraph::from_ron(&text) else {
                continue;
            };
            let rel = canonical_set_key(Some(root_path), &file);
            collect_graph_refs(&graph, &file, &rel, false, &target, &mut out);
        }
    }

    out.sort_by(|a, b| a.graph_rel.cmp(&b.graph_rel).then(a.node.cmp(&b.node)));
    out
}

fn collect_graph_refs(
    graph: &MaterialGraph,
    abs: &Path,
    rel: &str,
    open_tab: bool,
    target: &RefTarget<'_>,
    out: &mut Vec<SharedValueReference>,
) {
    for (node_name, node) in &graph.nodes {
        if let Node::SharedParam { set, name, ty } = node
            && target.entry.is_none_or(|e| e == name)
            && node_targets_set(graph, set, target.root, target.abs, target.key)
        {
            out.push(SharedValueReference {
                graph_path: abs.to_path_buf(),
                graph_rel: rel.to_string(),
                node: node_name.clone(),
                set_alias: set.clone(),
                entry: name.clone(),
                ty: *ty,
                open_tab,
            });
        }
    }
}

/// Syncs `doc` and `scope` into the live [`SharedMaterialValues`] resource and [`RuntimeRenderer`]
/// without compiling any material graph.
fn sync_live(
    world: &mut World,
    key: &str,
    doc: &MaterialParamSet,
    scope: SharedParamScope,
    live_rename: Option<(&str, &str)>,
) {
    {
        let mut shared = world.get_resource_or_insert_with(SharedMaterialValues::default);
        if let Some((old_name, new_name)) = live_rename {
            if shared.rename_entry_live(key, old_name, new_name).is_err() {
                let _ = shared.register_set(key, doc.clone(), scope);
            } else {
                let _ = shared.set_scope(key, scope);
            }
        } else if shared.scope(key).is_some() {
            let _ = shared.set_scope(key, scope);
            let _ = shared.apply_asset_defaults(key, doc.clone());
        } else {
            let _ = shared.register_set(key, doc.clone(), scope);
        }
    }

    if world.contains_resource::<RuntimeRenderer>() && world.contains_resource::<SharedMaterialValues>() {
        world.resource_scope(|world, mut shared: Mut<SharedMaterialValues>| {
            if let Some(mut renderer) = world.get_resource_mut::<RuntimeRenderer>() {
                let _ = shared.sync_to_renderer(&mut renderer.0);
            }
        });
    }
}

/// One undoable edit of a `.matparams.ron` asset (and any refactored referencing `.matgraph.ron`
/// files or open material graph tabs) on the editor's single global [`UndoStack`].
pub struct SharedValuesEditCmd {
    label: String,
    merge_key: Option<String>,
    session: u64,
    key: String,
    before_doc: MaterialParamSet,
    after_doc: MaterialParamSet,
    before_scope: SharedParamScope,
    after_scope: SharedParamScope,
    files: Vec<FileWrite>,
    open_tabs: Vec<(u64, MatGraphDoc, MatGraphDoc)>,
    live_rename: Option<(String, String)>,
}

impl SharedValuesEditCmd {
    fn apply_direction(&mut self, world: &mut World, undo: bool) {
        let (doc, scope, live_rename) = if undo {
            (
                &self.before_doc,
                self.before_scope,
                self.live_rename
                    .as_ref()
                    .map(|(old, new)| (new.as_str(), old.as_str())),
            )
        } else {
            (
                &self.after_doc,
                self.after_scope,
                self.live_rename
                    .as_ref()
                    .map(|(old, new)| (old.as_str(), new.as_str())),
            )
        };
        {
            let mut ed = world.get_resource_or_insert_with(SharedValuesEditor::default);
            // Identity is the set key. Opening the same file again assigns a new session; the
            // command still applies so a reload does not leave rewritten graphs behind.
            let same_set = ed.is_open() && ed.canonical_key.as_deref() == Some(self.key.as_str());
            if !same_set {
                ed.toast = "that undo step belongs to a shared-values set that is no longer open".into();
                return;
            }
            if ed.session != self.session {
                self.session = ed.session;
            }
            ed.doc = doc.clone();
            ed.scope = scope;
            ed.revision = ed.revision.wrapping_add(1);
        }

        let failed: Vec<String> = self.files.iter().filter_map(|f| f.put(undo).err()).collect();
        if !failed.is_empty() {
            let mut ed = world.get_resource_or_insert_with(SharedValuesEditor::default);
            ed.toast = failed.join("; ");
        }

        if !self.open_tabs.is_empty()
            && let Some(mut mat_ed) = world.get_resource_mut::<MatGraphEditor>()
        {
            for (tab_session, before_tab, after_tab) in &self.open_tabs {
                let target = if undo { before_tab } else { after_tab };
                mat_ed.apply_tab_doc(*tab_session, target);
            }
        }

        sync_live(world, &self.key, doc, scope, live_rename);
        sync_level_entity(world, &self.key, scope);
        // A coalesced slider drag does not change which materials read the set.
        if self.merge_key.is_none() {
            refresh_cached_refs(world);
        }
    }
}

/// Scope stored for `key`: the live registry, else a level entity that names the set, else project.
fn stored_scope(world: &mut World, key: &str) -> SharedParamScope {
    if let Some(scope) = world
        .get_resource::<SharedMaterialValues>()
        .and_then(|shared| shared.scope(key))
    {
        return scope;
    }
    let level = world
        .query::<(Entity, &LevelSharedParamSet)>()
        .iter(world)
        .any(|(_, set)| set.path == key);
    if level {
        SharedParamScope::Level
    } else {
        SharedParamScope::Project
    }
}

/// Keeps one level entity per level-scoped set. Project scope removes that entity.
///
/// The saved file has no scope field, so the entity is the only record that a reload should
/// reset this set. Returns whether the level changed.
fn sync_level_entity(world: &mut World, key: &str, scope: SharedParamScope) -> bool {
    let existing: Vec<Entity> = world
        .query::<(Entity, &LevelSharedParamSet)>()
        .iter(world)
        .filter(|(_, set)| set.path == key)
        .map(|(entity, _)| entity)
        .collect();
    match scope {
        SharedParamScope::Level if existing.is_empty() => {
            let _ = world.spawn(LevelSharedParamSet::new(key)).id();
            true
        }
        SharedParamScope::Project => {
            let changed = !existing.is_empty();
            for entity in existing {
                world.despawn(entity);
            }
            changed
        }
        SharedParamScope::Level => false,
    }
}

impl EditorCommand for SharedValuesEditCmd {
    fn apply(&mut self, world: &mut World) {
        self.apply_direction(world, false);
    }

    fn revert(&mut self, world: &mut World) {
        self.apply_direction(world, true);
    }

    fn merge(&mut self, next: &dyn EditorCommand) -> bool {
        let Some(next) = (next as &dyn std::any::Any).downcast_ref::<SharedValuesEditCmd>() else {
            return false;
        };
        if self.merge_key.is_some()
            && self.merge_key == next.merge_key
            && self.session == next.session
            && self.files.is_empty()
            && next.files.is_empty()
            && self.open_tabs.is_empty()
            && next.open_tabs.is_empty()
            && self.live_rename.is_none()
            && next.live_rename.is_none()
        {
            self.after_doc = next.after_doc.clone();
            self.after_scope = next.after_scope;
            true
        } else {
            false
        }
    }

    fn description(&self) -> String {
        format!("Shared material values: {}", self.label)
    }

    fn changes_level_state(&self) -> bool {
        // The set's file is its own document, but the level scope is an entity of the level
        // (`sync_level_entity`).
        self.before_scope != self.after_scope
    }
}

/// Creates a new `.matparams.ron` file atomically, opens it in [`SharedValuesEditor`], and
/// registers it in [`SharedMaterialValues`].
///
/// # Errors
///
/// Returns an error message if the path is invalid, the set fails validation, or disk IO fails.
pub fn create_set(
    world: &mut World,
    path_str: &str,
    name: Option<String>,
    description: Option<String>,
    entries: Vec<SharedParamDecl>,
    scope: SharedParamScope,
) -> Result<(PathBuf, String), String> {
    let abs = resolve_path(world, path_str);
    let set_name = name.unwrap_or_else(|| {
        abs.file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("shared_values")
            .trim_end_matches(".matparams")
            .to_string()
    });
    let mut doc = MaterialParamSet::new(set_name);
    if let Some(desc) = description {
        doc.description = desc;
    }
    doc.params = entries;
    doc.validate().map_err(|e| e.to_string())?;

    let ron = doc.to_ron().map_err(|e| e.to_string())?;
    write_atomic(&abs, &ron)?;

    let root = project_root(world);
    let key = canonical_set_key(root.as_deref(), &abs);
    {
        let mut ed = world.get_resource_or_insert_with(SharedValuesEditor::default);
        ed.sessions = ed.sessions.wrapping_add(1);
        ed.session = ed.sessions;
        ed.path = Some(abs.clone());
        ed.canonical_key = Some(key.clone());
        ed.doc = doc.clone();
        ed.scope = scope;
        ed.saved_snapshot = Some(doc.clone());
        ed.disk = Some(DiskBase::new(&abs, ron.into_bytes()));
        ed.revision = ed.revision.wrapping_add(1);
        ed.toast = format!("created {}", abs.display());
    }
    sync_live(world, &key, &doc, scope, None);
    if sync_level_entity(world, &key, scope)
        && let Some(mut stack) = world.get_resource_mut::<UndoStack>()
    {
        stack.mark_dirty();
    }
    refresh_cached_refs(world);
    Ok((abs, key))
}

/// Opens an existing `.matparams.ron` file into [`SharedValuesEditor`] and registers it in
/// [`SharedMaterialValues`].
///
/// # Errors
///
/// Returns an error message if the file cannot be read or parsed.
pub fn open_set(world: &mut World, path_str: &str) -> Result<(PathBuf, String), String> {
    let abs = resolve_path(world, path_str);
    let text = std::fs::read_to_string(&abs).map_err(|e| format!("cannot read {}: {e}", abs.display()))?;
    let doc = MaterialParamSet::from_ron(&text).map_err(|e| e.to_string())?;
    let root = project_root(world);
    let key = canonical_set_key(root.as_deref(), &abs);
    let scope = stored_scope(world, &key);
    {
        let mut ed = world.get_resource_or_insert_with(SharedValuesEditor::default);
        ed.sessions = ed.sessions.wrapping_add(1);
        ed.session = ed.sessions;
        ed.path = Some(abs.clone());
        ed.canonical_key = Some(key.clone());
        ed.doc = doc.clone();
        ed.scope = scope;
        ed.saved_snapshot = Some(doc.clone());
        ed.disk = Some(DiskBase::new(&abs, text.into_bytes()));
        ed.revision = ed.revision.wrapping_add(1);
        ed.toast = format!("opened {}", abs.display());
    }
    sync_live(world, &key, &doc, scope, None);
    if sync_level_entity(world, &key, scope)
        && let Some(mut stack) = world.get_resource_mut::<UndoStack>()
    {
        stack.mark_dirty();
    }
    refresh_cached_refs(world);
    Ok((abs, key))
}

/// Saves the currently open `.matparams.ron` document atomically. Saving over the open file is
/// refused while it holds other bytes than the editor read or last wrote; another path is not
/// checked.
///
/// # Errors
///
/// Returns an error message if no document is open, validation fails, the file changed on disk, or
/// disk IO fails.
pub fn save_set(world: &mut World, path_override: Option<&str>) -> Result<PathBuf, String> {
    let target = match path_override {
        Some(p) => resolve_path(world, p),
        None => world
            .get_resource::<SharedValuesEditor>()
            .and_then(|e| e.path.clone())
            .ok_or_else(|| "no shared material values set is open".to_string())?,
    };
    let (doc, scope, disk) = {
        let ed = world
            .get_resource::<SharedValuesEditor>()
            .filter(|e| e.is_open())
            .ok_or_else(|| "no shared material values set is open".to_string())?;
        (ed.doc.clone(), ed.scope, ed.disk.clone())
    };
    doc.validate().map_err(|e| e.to_string())?;
    let ron = doc.to_ron().map_err(|e| e.to_string())?;
    let disk = save_checked(&target, disk.as_ref(), Some(ron.as_bytes()), false)
        .map_err(save_refusal)?
        .base;

    let root = project_root(world);
    let key = canonical_set_key(root.as_deref(), &target);
    {
        let mut ed = world.get_resource_or_insert_with(SharedValuesEditor::default);
        ed.path = Some(target.clone());
        ed.canonical_key = Some(key.clone());
        ed.saved_snapshot = Some(doc.clone());
        ed.disk = Some(disk);
        ed.toast = format!("saved {}", target.display());
    }
    sync_live(world, &key, &doc, scope, None);
    if sync_level_entity(world, &key, scope)
        && let Some(mut stack) = world.get_resource_mut::<UndoStack>()
    {
        stack.mark_dirty();
    }
    refresh_cached_refs(world);
    Ok(target)
}

/// Rebuilds [`SharedValuesEditor::cached_refs`] for the open set. Not called on a slider tick.
pub fn refresh_cached_refs(world: &mut World) {
    let path = world
        .get_resource::<SharedValuesEditor>()
        .and_then(|editor| editor.path.clone());
    let Some(path) = path else {
        return;
    };
    let refs = find_references(world, &path, None);
    if let Some(mut editor) = world.get_resource_mut::<SharedValuesEditor>() {
        editor.cached_refs = refs;
        editor.refs_stamp = editor.refs_stamp.wrapping_add(1);
    }
}

/// Sets the open document's display name and description as one coalesced undo step.
///
/// # Errors
///
/// Returns an error if no set is open or the document fails validation.
pub fn set_header(world: &mut World, name: String, description: String) -> Result<(), String> {
    let (session, _path, key, before_doc, scope) = current_open(world)?;
    let mut after_doc = before_doc.clone();
    after_doc.name = name;
    after_doc.description = description;
    after_doc.validate().map_err(|e| e.to_string())?;
    if after_doc == before_doc {
        return Ok(());
    }
    push_edit(
        world,
        SharedValuesEditCmd {
            label: "edit set header".into(),
            merge_key: Some("shared-header".into()),
            session,
            key,
            before_doc,
            after_doc,
            before_scope: scope,
            after_scope: scope,
            files: Vec::new(),
            open_tabs: Vec::new(),
            live_rename: None,
        },
    );
    Ok(())
}

fn push_edit(world: &mut World, mut cmd: SharedValuesEditCmd) {
    cmd.apply_or_unwind(world);
    world
        .get_resource_or_insert_with(UndoStack::new)
        .push(Box::new(cmd));
}

fn current_open(world: &World) -> Result<(u64, PathBuf, String, MaterialParamSet, SharedParamScope), String> {
    let ed = world
        .get_resource::<SharedValuesEditor>()
        .filter(|e| e.is_open())
        .ok_or_else(|| "no shared material values set is open".to_string())?;
    let path = ed
        .path
        .clone()
        .ok_or_else(|| "no shared material values set path".to_string())?;
    let key = ed
        .canonical_key
        .clone()
        .unwrap_or_else(|| path.display().to_string());
    Ok((ed.session, path, key, ed.doc.clone(), ed.scope))
}

/// Adds a new entry to the open `.matparams.ron` set as one undo step.
///
/// # Errors
///
/// Returns an error if no set is open, the name is invalid/duplicate, the set is full, or the
/// default/range is invalid.
pub fn add_entry(world: &mut World, decl: SharedParamDecl) -> Result<(), String> {
    if !valid_node_name(&decl.name) {
        return Err("entry names must be 1–64 characters of [A-Za-z0-9_]".into());
    }
    let (session, _path, key, before_doc, scope) = current_open(world)?;
    if before_doc.params.len() >= MAX_SHARED_PARAMS {
        return Err(format!("set already has {MAX_SHARED_PARAMS} entries"));
    }
    let mut after_doc = before_doc.clone();
    after_doc.params.push(decl.clone());
    after_doc.validate().map_err(|e| e.to_string())?;

    push_edit(
        world,
        SharedValuesEditCmd {
            label: format!("add `{}`", decl.name),
            merge_key: None,
            session,
            key,
            before_doc,
            after_doc,
            before_scope: scope,
            after_scope: scope,
            files: Vec::new(),
            open_tabs: Vec::new(),
            live_rename: None,
        },
    );
    Ok(())
}

/// Edits an entry's default value as one (optionally coalescing) undo step and pushes the value
/// live into [`SharedMaterialValues`] and [`RuntimeRenderer`] with zero graph compilation.
///
/// # Errors
///
/// Returns an error if no set is open, the entry is missing, the value is non-finite or type
/// mismatched, or outside the entry's declared range.
pub fn set_entry_default(
    world: &mut World,
    name: &str,
    value: ParamValue,
    merge_key: Option<String>,
) -> Result<(), String> {
    if !value.is_finite() {
        return Err(format!("default for `{name}` must be finite"));
    }
    let (session, _path, key, before_doc, scope) = current_open(world)?;
    let mut after_doc = before_doc.clone();
    let decl = after_doc
        .params
        .iter_mut()
        .find(|p| p.name == name)
        .ok_or_else(|| format!("unknown entry `{name}`"))?;
    if decl.value.value_type() != value.value_type() {
        return Err(format!(
            "entry `{name}` expects {:?}, got {:?}",
            decl.value.value_type(),
            value.value_type()
        ));
    }
    decl.value = match (decl.value, value) {
        (ParamValue::Color(_), ParamValue::Vec3(rgb)) => ParamValue::Color(rgb),
        _ => value,
    };
    after_doc.validate().map_err(|e| e.to_string())?;
    if after_doc == before_doc {
        return Ok(());
    }

    push_edit(
        world,
        SharedValuesEditCmd {
            label: format!("set default `{name}`"),
            merge_key,
            session,
            key,
            before_doc,
            after_doc,
            before_scope: scope,
            after_scope: scope,
            files: Vec::new(),
            open_tabs: Vec::new(),
            live_rename: None,
        },
    );
    Ok(())
}

/// Edits an entry's metadata (`category`, `tooltip`, `range`) as one undo step.
///
/// # Errors
///
/// Returns an error if no set is open, the entry is missing, or the new range excludes the
/// current default.
pub fn set_entry_metadata(
    world: &mut World,
    name: &str,
    category: Option<String>,
    tooltip: Option<String>,
    range: Option<Option<ParamRange>>,
) -> Result<(), String> {
    let (session, _path, key, before_doc, scope) = current_open(world)?;
    let mut after_doc = before_doc.clone();
    let decl = after_doc
        .params
        .iter_mut()
        .find(|p| p.name == name)
        .ok_or_else(|| format!("unknown entry `{name}`"))?;
    if let Some(c) = category {
        decl.category = c;
    }
    if let Some(t) = tooltip {
        decl.tooltip = t;
    }
    if let Some(r) = range {
        decl.range = r;
    }
    after_doc.validate().map_err(|e| e.to_string())?;
    if after_doc == before_doc {
        return Ok(());
    }

    push_edit(
        world,
        SharedValuesEditCmd {
            label: format!("edit metadata `{name}`"),
            merge_key: None,
            session,
            key,
            before_doc,
            after_doc,
            before_scope: scope,
            after_scope: scope,
            files: Vec::new(),
            open_tabs: Vec::new(),
            live_rename: None,
        },
    );
    Ok(())
}

/// Moves an entry to `to_index` in slot order as one undo step.
///
/// # Errors
///
/// Returns an error if no set is open, the entry is missing, or `to_index` is out of bounds.
pub fn reorder_entry(world: &mut World, name: &str, to_index: usize) -> Result<(), String> {
    let (session, _path, key, before_doc, scope) = current_open(world)?;
    let mut after_doc = before_doc.clone();
    let from = after_doc
        .params
        .iter()
        .position(|p| p.name == name)
        .ok_or_else(|| format!("unknown entry `{name}`"))?;
    if to_index >= after_doc.params.len() {
        return Err(format!(
            "target index {to_index} out of bounds (len {})",
            after_doc.params.len()
        ));
    }
    if from == to_index {
        return Ok(());
    }
    let item = after_doc.params.remove(from);
    after_doc.params.insert(to_index, item);

    push_edit(
        world,
        SharedValuesEditCmd {
            label: format!("reorder `{name}`"),
            merge_key: None,
            session,
            key,
            before_doc,
            after_doc,
            before_scope: scope,
            after_scope: scope,
            files: Vec::new(),
            open_tabs: Vec::new(),
            live_rename: None,
        },
    );
    Ok(())
}

/// Changes the set's reset scope (`Project` or `Level`) as one undo step.
///
/// # Errors
///
/// Returns an error if no set is open.
pub fn set_scope(world: &mut World, new_scope: SharedParamScope) -> Result<(), String> {
    let (session, _path, key, doc, before_scope) = current_open(world)?;
    if before_scope == new_scope {
        return Ok(());
    }
    push_edit(
        world,
        SharedValuesEditCmd {
            label: format!("scope → {}", new_scope.as_str()),
            merge_key: None,
            session,
            key,
            before_doc: doc.clone(),
            after_doc: doc,
            before_scope,
            after_scope: new_scope,
            files: Vec::new(),
            open_tabs: Vec::new(),
            live_rename: None,
        },
    );
    Ok(())
}

/// Renames an entry in the open set and updates every referencing `Node::SharedParam` across open
/// material graph tabs and project `.matgraph.ron` files in ONE global undo step (AC #3).
///
/// Returns the number of referencing material graph nodes updated.
///
/// # Errors
///
/// Returns an error if no set is open, `old_name` is missing, `new_name` is invalid or duplicate,
/// or a referencing `.matgraph.ron` fails serialization.
pub fn rename_entry(world: &mut World, old_name: &str, new_name: &str) -> Result<usize, String> {
    if !valid_node_name(new_name) {
        return Err("entry names must be 1–64 characters of [A-Za-z0-9_]".into());
    }
    let (session, set_path, key, before_doc, scope) = current_open(world)?;
    let mut after_doc = before_doc.clone();
    let idx = after_doc
        .params
        .iter()
        .position(|p| p.name == old_name)
        .ok_or_else(|| format!("unknown entry `{old_name}`"))?;
    if old_name == new_name {
        return Ok(0);
    }
    if after_doc.params.iter().any(|p| p.name == new_name) {
        return Err(format!("entry `{new_name}` already exists"));
    }
    after_doc.params[idx].name = new_name.to_string();
    after_doc.validate().map_err(|e| e.to_string())?;

    let root = project_root(world);
    let mut updated_nodes = 0usize;
    let mut open_tabs = Vec::new();
    let mut touched_disk_paths = BTreeSet::new();

    if let Some(mat_ed) = world.get_resource::<MatGraphEditor>() {
        for (tab_session, tab_path, before_tab) in mat_ed.open_graph_tabs() {
            let mut after_tab = before_tab.clone();
            let mut changed = 0usize;
            for node in after_tab.graph.nodes.values_mut() {
                if let Node::SharedParam { set, name, .. } = node
                    && name == old_name
                    && node_targets_set(&before_tab.graph, set, root.as_deref(), &set_path, &key)
                {
                    *name = new_name.to_string();
                    changed += 1;
                }
            }
            if changed > 0 {
                updated_nodes += changed;
                open_tabs.push((tab_session, before_tab, after_tab));
            }
            if let Some(p) = tab_path {
                touched_disk_paths.insert(std::fs::canonicalize(&p).unwrap_or(p));
            }
        }
    }

    let mut files = Vec::new();
    if let Some(root_path) = root.as_deref() {
        for file in usages::project_files(root_path, &[".matgraph.ron"]) {
            let canon = std::fs::canonicalize(&file).unwrap_or_else(|_| file.clone());
            if touched_disk_paths.contains(&canon) {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(&file) else {
                continue;
            };
            let Ok(mut graph) = MaterialGraph::from_ron(&text) else {
                continue;
            };
            let mut changed = 0usize;
            let snapshot = graph.clone();
            for node in graph.nodes.values_mut() {
                if let Node::SharedParam { set, name, .. } = node
                    && name == old_name
                    && node_targets_set(&snapshot, set, Some(root_path), &set_path, &key)
                {
                    *name = new_name.to_string();
                    changed += 1;
                }
            }
            if changed > 0 {
                let new_ron = graph.to_ron().map_err(|e| e.to_string())?;
                files.push(FileWrite::new(file, new_ron.into_bytes()));
                updated_nodes += changed;
            }
        }
    }

    push_edit(
        world,
        SharedValuesEditCmd {
            label: format!("rename `{old_name}` → `{new_name}`"),
            merge_key: None,
            session,
            key,
            before_doc,
            after_doc,
            before_scope: scope,
            after_scope: scope,
            files,
            open_tabs,
            live_rename: Some((old_name.to_string(), new_name.to_string())),
        },
    );
    Ok(updated_nodes)
}

/// Deletes an entry from the open set and converts every referencing `Node::SharedParam` across
/// open tabs and project `.matgraph.ron` files into a constant node holding the entry's last
/// default value, in ONE global undo step (AC #4).
///
/// Undoing restores both the deleted entry and every `Node::SharedParam` node.
/// Returns the number of reading nodes converted to constants.
///
/// # Errors
///
/// Returns an error if no set is open, `name` is missing, or a referencing `.matgraph.ron` fails
/// serialization.
pub fn delete_entry(world: &mut World, name: &str) -> Result<usize, String> {
    let (session, set_path, key, before_doc, scope) = current_open(world)?;
    let mut after_doc = before_doc.clone();
    let idx = after_doc
        .params
        .iter()
        .position(|p| p.name == name)
        .ok_or_else(|| format!("unknown entry `{name}`"))?;
    let old_default = after_doc.params[idx].value;
    after_doc.params.remove(idx);

    let root = project_root(world);
    let mut converted_nodes = 0usize;
    let mut open_tabs = Vec::new();
    let mut touched_disk_paths = BTreeSet::new();

    if let Some(mat_ed) = world.get_resource::<MatGraphEditor>() {
        for (tab_session, tab_path, before_tab) in mat_ed.open_graph_tabs() {
            let mut after_tab = before_tab.clone();
            let mut changed = 0usize;
            for node in after_tab.graph.nodes.values_mut() {
                if let Node::SharedParam { set, name: pname, ty } = node
                    && pname == name
                    && node_targets_set(&before_tab.graph, set, root.as_deref(), &set_path, &key)
                {
                    *node = param_value_to_constant_node(old_default, *ty);
                    changed += 1;
                }
            }
            if changed > 0 {
                converted_nodes += changed;
                open_tabs.push((tab_session, before_tab, after_tab));
            }
            if let Some(p) = tab_path {
                touched_disk_paths.insert(std::fs::canonicalize(&p).unwrap_or(p));
            }
        }
    }

    let mut files = Vec::new();
    if let Some(root_path) = root.as_deref() {
        for file in usages::project_files(root_path, &[".matgraph.ron"]) {
            let canon = std::fs::canonicalize(&file).unwrap_or_else(|_| file.clone());
            if touched_disk_paths.contains(&canon) {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(&file) else {
                continue;
            };
            let Ok(mut graph) = MaterialGraph::from_ron(&text) else {
                continue;
            };
            let snapshot = graph.clone();
            let mut changed = 0usize;
            for node in graph.nodes.values_mut() {
                if let Node::SharedParam { set, name: pname, ty } = node
                    && pname == name
                    && node_targets_set(&snapshot, set, Some(root_path), &set_path, &key)
                {
                    *node = param_value_to_constant_node(old_default, *ty);
                    changed += 1;
                }
            }
            if changed > 0 {
                let new_ron = graph.to_ron().map_err(|e| e.to_string())?;
                files.push(FileWrite::new(file, new_ron.into_bytes()));
                converted_nodes += changed;
            }
        }
    }

    push_edit(
        world,
        SharedValuesEditCmd {
            label: format!("delete `{name}`"),
            merge_key: None,
            session,
            key,
            before_doc,
            after_doc,
            before_scope: scope,
            after_scope: scope,
            files,
            open_tabs,
            live_rename: None,
        },
    );
    Ok(converted_nodes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn world(label: &str) -> (World, PathBuf) {
        let root = regia_test_utils::unique_temp_dir(label);
        std::fs::create_dir_all(root.join("assets")).expect("assets");
        let mut world = World::new();
        world.insert_resource(UndoStack::new());
        world.insert_resource(crate::agent_ext::EditorProject {
            root: Some(root.clone()),
        });
        (world, root)
    }

    fn wetness() -> Vec<SharedParamDecl> {
        MaterialParamSet::from_ron(
            r#"(format_version: 1, name: "w", params: [(name: "wetness", value: Float(0.5))])"#,
        )
        .expect("set parses")
        .params
    }

    /// Save refuses to write over a set that changed on disk since it was read or written; the
    /// edits stay and Save as another path works.
    #[test]
    fn save_set_refuses_a_file_changed_on_disk() {
        let (mut world, root) = world("shared-values-conflict");
        let rel = "assets/w.matparams.ron";
        let (path, _) =
            create_set(&mut world, rel, None, None, wetness(), SharedParamScope::Project).expect("create");
        save_set(&mut world, None).expect("own write");
        for reopen in [false, true] {
            if reopen {
                std::fs::copy(root.join("assets/copy.matparams.ron"), &path).expect("reset");
                open_set(&mut world, rel).expect("open");
            }
            std::fs::write(&path, "// external edit\n").expect("external");
            set_header(&mut world, format!("mine {reopen}"), String::new()).expect("edit");
            let err = save_set(&mut world, None).expect_err("conflict");
            assert!(err.contains("changed on disk"), "{err}");
            assert_eq!(
                std::fs::read_to_string(&path).expect("read"),
                "// external edit\n"
            );
            assert!(world.resource::<SharedValuesEditor>().dirty());
            save_set(&mut world, Some("assets/copy.matparams.ron")).expect("save as");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Undo and redo of a rename leave a graph file that changed since alone and say so.
    #[test]
    fn undo_of_a_rename_keeps_an_external_graph_change() {
        let (mut world, root) = world("shared-values-undo");
        let rel = "assets/w.matparams.ron";
        create_set(&mut world, rel, None, None, wetness(), SharedParamScope::Project).expect("create");
        let mut graph = MaterialGraph::new("g");
        graph.nodes.insert(
            "n".into(),
            Node::SharedParam {
                set: rel.into(),
                name: "wetness".into(),
                ty: ValueType::Float,
            },
        );
        let file = root.join("assets/g.matgraph.ron");
        let original = graph.to_ron().expect("ron");
        std::fs::write(&file, &original).expect("graph");
        assert_eq!(rename_entry(&mut world, "wetness", "damp").expect("rename"), 1);
        assert!(std::fs::read_to_string(&file).expect("read").contains("damp"));
        crate::command::undo_world(&mut world);
        assert_eq!(std::fs::read_to_string(&file).expect("read"), original);
        crate::command::redo_world(&mut world);

        std::fs::write(&file, "// external edit\n").expect("external");
        crate::command::undo_world(&mut world);
        assert_eq!(
            std::fs::read_to_string(&file).expect("read"),
            "// external edit\n"
        );
        let editor = world.resource::<SharedValuesEditor>();
        assert_eq!(editor.doc.params[0].name, "wetness", "the set is undone");
        assert!(editor.toast.contains("changed on disk"), "{}", editor.toast);
        crate::command::redo_world(&mut world);
        assert_eq!(
            std::fs::read_to_string(&file).expect("read"),
            "// external edit\n"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The level scope lives in a level entity, so changing it makes the level unsaved; an edit of
    /// the set's own file does not.
    #[test]
    fn a_scope_change_marks_the_level_dirty() {
        let (mut world, root) = world("shared-values-scope");
        world.resource_mut::<UndoStack>().mark_saved();
        create_set(
            &mut world,
            "assets/w.matparams.ron",
            None,
            None,
            wetness(),
            SharedParamScope::Project,
        )
        .expect("create");
        set_header(&mut world, "other".into(), String::new()).expect("header");
        assert!(!world.resource::<UndoStack>().is_dirty());
        set_scope(&mut world, SharedParamScope::Level).expect("scope");
        assert!(world.resource::<UndoStack>().is_dirty());
        crate::command::undo_world(&mut world);
        assert!(!world.resource::<UndoStack>().is_dirty());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A set created with the level scope adds a level entity, so the level is unsaved; opening
    /// the set again changes nothing in the level.
    #[test]
    fn creating_a_level_scoped_set_marks_the_level_dirty() {
        let (mut world, root) = world("shared-values-level-create");
        world.resource_mut::<UndoStack>().mark_saved();
        let rel = "assets/w.matparams.ron";
        create_set(&mut world, rel, None, None, wetness(), SharedParamScope::Level).expect("create");
        assert!(world.resource::<UndoStack>().is_dirty());
        world.resource_mut::<UndoStack>().mark_saved();
        open_set(&mut world, rel).expect("open");
        assert!(!world.resource::<UndoStack>().is_dirty());
        let _ = std::fs::remove_dir_all(&root);
    }
}
