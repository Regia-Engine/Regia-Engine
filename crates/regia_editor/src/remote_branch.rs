// SPDX-License-Identifier: MPL-2.0
//! Branch actions of the remote world (ADR-13624): on a running game's entity, **Copy path** puts
//! the entity's path (the names from its root down, `/` between them) on the clipboard, and
//! **Save branch as prefab** writes the entity and its children as a new `.prefab.ron` through the
//! prefab writer (`crate::prefab_create::write_prefab_file`). The remote panels also show that
//! edits to a running game are lost when it stops unless they are saved this way.
//!
//! A save reads each entity of the branch with `scene.get_entity` on the connection's thread (at
//! most [`MAX_BRANCH`] entities, parents first), turns each reflected component's value back into
//! the registered type and writes it as a scene record. The branch root's `Transform` becomes the
//! identity, so the prefab places where its instance goes. Derived and identity components
//! (`GlobalTransform`, hierarchy links, guids, level membership, `Name`) are never copied: the
//! record's own name and parent carry them. A component the editor does not know, the runtime
//! did not serialize, or whose value does not fit the editor's type is left out and reported
//! (`skipped`).
//!
//! Saving writes a file and changes nothing in the edit world, so it adds no undo step; the
//! written file stays when the game stops.
//!
//! Agents call `editor.remote_copy_path` and `editor.remote_save_prefab`
//! (`book/agents/live-edit.md`).

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};

use regia_agent::protocol::{INVALID_PARAMS, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_core::id::Guid;
use regia_ecs::prelude::*;
use regia_ecs::reflect::serde::TypedReflectDeserializer;
use regia_ecs::reflect::{AppTypeRegistry, ReflectComponent, TypeRegistry};
use regia_scene::format::SceneEntity;
use regia_scene::prelude::{SceneFile, Transform};
use serde::de::DeserializeSeed as _;
use serde_json::{Value, json};

use crate::prefab_create::PREFAB_SUFFIX;
use crate::remote_world::{
    self, Answer, Job, JobKind, QueueError, RemoteError, RemoteRow, RemoteTransport, RemoteWorld,
};
use crate::viewport_agent::Handler;

/// The most entities one save reads.
pub const MAX_BRANCH: usize = 256;

/// The scene type path of `Transform` in scene files.
const TRANSFORM_KEY: &str = "regia_scene::transform::Transform";

/// Component types a live entity carries for a prefab link that the new prefab does not keep.
const LINK_TYPE_SUFFIXES: [&str; 2] = ["::PrefabLink", "::PrefabInstance"];

/// The agent error codes of the branch actions (`book/agents/live-edit.md`).
pub mod codes {
    /// The entity is not in the remote tree as last read.
    pub const NOT_LISTED: &str = "remote_branch_not_listed";

    /// Every code, for the book page and its test.
    pub const ALL: &[&str] = &[NOT_LISTED];
}

fn error(code: &'static str, message: impl Into<String>) -> RpcError {
    RpcError::new(INVALID_PARAMS, code, message, "see book/agents/live-edit.md")
}

/// The notice the remote panels show under the source banner.
#[must_use]
pub fn lost_on_stop_notice() -> String {
    tr!(
        "ed-remote-branch-edits-are-lost-on-stop",
        "Edits here are lost when the game stops, unless you save the branch as a prefab."
    )
}

/// One step of a path: the entity's name, else `Entity <id>`. A `/` in a name is written `\/`
/// so the steps stay apart.
fn step_of(row: &RemoteRow) -> String {
    match row.name.as_deref().filter(|n| !n.is_empty()) {
        Some(name) => name.replace('/', "\\/"),
        None => format!("Entity {}", row.entity),
    }
}

/// The path of `entity` in `rows`: the names from its root down, joined by `/`. `None` when the
/// entity is not listed. A parent missing from the rows ends the path there.
#[must_use]
pub fn remote_path(rows: &[RemoteRow], entity: u64) -> Option<String> {
    let by_id: HashMap<u64, &RemoteRow> = rows.iter().map(|r| (r.entity, r)).collect();
    let mut row = *by_id.get(&entity)?;
    let mut steps = Vec::new();
    let mut seen = HashSet::new();
    loop {
        if !seen.insert(row.entity) {
            break;
        }
        steps.push(step_of(row));
        match row.parent.and_then(|p| by_id.get(&p)) {
            Some(parent) => row = parent,
            None => break,
        }
    }
    steps.reverse();
    Some(steps.join("/"))
}

/// The entities of the branch under `root` in `rows`, parents first, at most [`MAX_BRANCH`];
/// the flag says the branch had more.
#[must_use]
pub fn branch(rows: &[RemoteRow], root: u64) -> (Vec<u64>, bool) {
    let mut children: HashMap<u64, Vec<u64>> = HashMap::new();
    for row in rows {
        if let Some(parent) = row.parent {
            children.entry(parent).or_default().push(row.entity);
        }
    }
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut queue = VecDeque::from([root]);
    while let Some(entity) = queue.pop_front() {
        if !seen.insert(entity) {
            continue;
        }
        if out.len() == MAX_BRANCH {
            return (out, true);
        }
        out.push(entity);
        if let Some(kids) = children.get(&entity) {
            queue.extend(kids.iter().copied());
        }
    }
    (out, false)
}

/// One component as the runtime answered it.
#[derive(Debug, Clone)]
struct ReadComponent {
    short: String,
    /// The type path (empty when the runtime did not name one).
    path: String,
    /// The serialized value; `Err` holds why there is none.
    value: Result<Value, String>,
}

/// One entity of a branch as read.
#[derive(Debug, Clone)]
struct ReadEntity {
    entity: u64,
    name: Option<String>,
    /// Its parent inside the branch (`None` for the root).
    parent: Option<u64>,
    components: Vec<ReadComponent>,
}

/// A branch read for a save: what to write where, and what the runtime answered.
pub(crate) struct BranchRead {
    root: u64,
    target: PathBuf,
    entities: Vec<ReadEntity>,
    truncated: bool,
    error: Option<RemoteError>,
}

/// A component left out of the prefab.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skipped {
    /// The runtime entity.
    pub entity: u64,
    /// The component's short name.
    pub component: String,
    /// Why it was left out.
    pub reason: String,
}

/// What a save wrote.
#[derive(Debug, Clone)]
pub struct SavedBranch {
    /// The runtime entity at the branch root.
    pub root: u64,
    /// The written `.prefab.ron`.
    pub path: PathBuf,
    /// The prefab's asset id.
    pub asset: Guid,
    /// Entity records in the file.
    pub entities: usize,
    /// Components left out.
    pub skipped: Vec<Skipped>,
    /// The branch had more than [`MAX_BRANCH`] entities; the rest were not saved.
    pub truncated: bool,
}

/// The job that reads `ids` (a branch, parents first; `parents` maps each to its parent in the
/// branch) for a save to `target`.
fn read_job(root: u64, ids: Vec<u64>, rows: &[RemoteRow], truncated: bool, target: PathBuf) -> Job {
    let inside: HashSet<u64> = ids.iter().copied().collect();
    let meta: HashMap<u64, (Option<String>, Option<u64>)> = rows
        .iter()
        .filter(|r| inside.contains(&r.entity))
        .map(|r| {
            let parent = r.parent.filter(|p| inside.contains(p) && r.entity != root);
            (r.entity, (r.name.clone(), parent))
        })
        .collect();
    Box::new(move |transport: &mut dyn RemoteTransport| -> Answer {
        let _span =
            tracing::debug_span!(target: "regia_editor", "remote_branch_read", n = ids.len()).entered();
        let mut read = BranchRead {
            root,
            target,
            entities: Vec::new(),
            truncated,
            error: None,
        };
        for entity in ids {
            let answer = match transport.call("scene.get_entity", json!({ "entity": entity })) {
                Ok(answer) => answer,
                Err(err) => {
                    read.error = Some(err);
                    break;
                }
            };
            let (name, parent) = meta.get(&entity).cloned().unwrap_or((None, None));
            let mut components = Vec::new();
            if let Some(listed) = answer.get("components").and_then(Value::as_object) {
                for (short, entry) in listed {
                    let path = entry.get("type").and_then(Value::as_str).unwrap_or_default();
                    let value = match (entry.get("value"), entry.get("error").and_then(Value::as_str)) {
                        (Some(value), _) => Ok(value.clone()),
                        (None, Some(why)) => Err(why.to_owned()),
                        (None, None) => Err("the runtime does not reflect it".to_owned()),
                    };
                    components.push(ReadComponent {
                        short: short.clone(),
                        path: path.to_owned(),
                        value,
                    });
                }
            }
            read.entities.push(ReadEntity {
                entity,
                name,
                parent,
                components,
            });
        }
        Box::new(read)
    })
}

/// A value of the registered type `path` from the runtime's JSON, as scene files store it.
fn record_value(
    registry: &TypeRegistry,
    path: &str,
    value: &Value,
) -> Result<Box<ron::value::RawValue>, String> {
    let registration = registry
        .get_with_type_path(path)
        .ok_or_else(|| "the editor does not know this type".to_owned())?;
    if registration.data::<ReflectComponent>().is_none() {
        return Err("not a reflected component in the editor".to_owned());
    }
    let parsed = TypedReflectDeserializer::new(registration, registry)
        .deserialize(value)
        .map_err(|e| format!("the value does not fit the editor's type: {e}"))?;
    let concrete = regia_ecs::serialize::into_concrete(parsed, registration).map_err(|e| e.to_string())?;
    let text = regia_ecs::serialize::ReflectCodec::new(registry)
        .to_ron_typed(concrete.as_partial_reflect())
        .map_err(|e| e.to_string())?;
    ron::value::RawValue::from_ron(text.trim_end())
        .map(|raw| raw.to_owned())
        .map_err(|e| e.to_string())
}

/// The prefab file of a branch read: one record per entity (fresh guids, parents mapped), the
/// root's `Transform` the identity. Answers the components left out.
fn branch_scene_file(
    registry: &TypeRegistry,
    read: &BranchRead,
) -> Result<(SceneFile, Vec<Skipped>), String> {
    let guids: HashMap<u64, Guid> = read
        .entities
        .iter()
        .map(|e| (e.entity, Guid::new_random()))
        .collect();
    let identity = {
        let text = regia_ecs::serialize::ReflectCodec::new(registry)
            .to_ron_typed(Transform::default().as_partial_reflect())
            .map_err(|e| format!("transform: {e}"))?;
        ron::value::RawValue::from_ron(text.trim_end())
            .map(|raw| raw.to_owned())
            .map_err(|e| format!("transform: {e}"))?
    };
    let mut skipped = Vec::new();
    let mut file = SceneFile::new();
    for entity in &read.entities {
        let mut components = BTreeMap::new();
        for component in &entity.components {
            let path = component.path.as_str();
            if crate::pie_keep::SKIPPED_TYPE_SUFFIXES
                .iter()
                .any(|suffix| path.ends_with(suffix))
            {
                continue;
            }
            let mut skip = |reason: String| {
                skipped.push(Skipped {
                    entity: entity.entity,
                    component: component.short.clone(),
                    reason,
                });
            };
            if LINK_TYPE_SUFFIXES.iter().any(|suffix| path.ends_with(suffix)) {
                skip("a prefab link is not kept in a new prefab".to_owned());
                continue;
            }
            if entity.entity == read.root && path == TRANSFORM_KEY {
                components.insert(TRANSFORM_KEY.to_owned(), identity.clone());
                continue;
            }
            let value = match &component.value {
                Ok(value) => value,
                Err(why) => {
                    skip(why.clone());
                    continue;
                }
            };
            match record_value(registry, path, value) {
                Ok(raw) => {
                    components.insert(path.to_owned(), raw);
                }
                Err(why) => skip(why),
            }
        }
        file.entities.push(SceneEntity {
            guid: guids[&entity.entity],
            name: entity.name.clone(),
            parent: entity.parent.and_then(|p| guids.get(&p).copied()),
            components,
            prefab_instance: None,
        });
    }
    Ok((file, skipped))
}

/// Writes a branch read as a prefab through the prefab writer.
fn save_read(world: &mut World, read: &BranchRead) -> Result<SavedBranch, RpcError> {
    if let Some(err) = &read.error {
        return Err(err.rpc());
    }
    crate::prefab_create::new_prefab_stem(&read.target)
        .map_err(|e| crate::prefab_create::create_prefab_rpc_error(&e))?;
    let registry = world.resource::<AppTypeRegistry>().clone();
    let (file, skipped) = branch_scene_file(&registry.read(), read).map_err(|e| {
        crate::prefab_create::create_prefab_rpc_error(&crate::prefab_create::CreatePrefabError::Scene(e))
    })?;
    let asset = crate::prefab_create::write_prefab_file(world, &file, &read.target)
        .map_err(|e| crate::prefab_create::create_prefab_rpc_error(&e))?;
    Ok(SavedBranch {
        root: read.root,
        path: read.target.clone(),
        asset,
        entities: file.entities.len(),
        skipped,
        truncated: read.truncated,
    })
}

/// A new `assets/prefabs/<name>.prefab.ron` under `root` named after `name` (`_2`, `_3`, … when
/// taken).
#[must_use]
pub fn unique_prefab_path(root: &Path, name: &str) -> PathBuf {
    let slug = crate::prefab_create::prefab_slug(name);
    let dir = root.join("assets").join("prefabs");
    let taken = |path: &Path| path.exists() || regia_asset::meta_path_for(path).exists();
    let first = dir.join(format!("{slug}{PREFAB_SUFFIX}"));
    if !taken(&first) {
        return first;
    }
    (2..10_000)
        .map(|n| dir.join(format!("{slug}_{n}{PREFAB_SUFFIX}")))
        .find(|path| !taken(path))
        .unwrap_or(first)
}

/// The rows of the shown runtime, and its agent directory; refuses when no runtime is shown.
fn shown_runtime(world: &World) -> Result<(Vec<RemoteRow>, Option<PathBuf>), RpcError> {
    let shown = remote_world::current(world);
    if !shown.is_remote() {
        return Err(RpcError::new(
            INVALID_PARAMS,
            remote_world::codes::NO_SELECTION,
            "the branch actions work on a running game: select one with editor.remote_select first",
            "see book/agents/live-edit.md",
        ));
    }
    let rows = world
        .get_resource::<RemoteWorld>()
        .map(|r| r.rows.clone())
        .unwrap_or_default();
    Ok((rows, shown.dir))
}

/// The entity's row in the shown runtime's tree, reading the tree again when it is not listed.
fn listed_rows(world: &mut World, entity: u64) -> Result<(Vec<RemoteRow>, Option<PathBuf>), RpcError> {
    let (rows, dir) = shown_runtime(world)?;
    if rows.iter().any(|r| r.entity == entity) {
        return Ok((rows, dir));
    }
    remote_world::refresh(world, true);
    let (rows, dir) = shown_runtime(world)?;
    if rows.iter().any(|r| r.entity == entity) {
        return Ok((rows, dir));
    }
    if let Some(err) = world.get_resource::<RemoteWorld>().and_then(|r| r.error.clone()) {
        return Err(RpcError::new(
            INVALID_PARAMS,
            remote_world::codes::NOT_CONNECTED,
            err,
            "see book/agents/live-edit.md",
        ));
    }
    Err(error(
        codes::NOT_LISTED,
        format!("entity {entity} is not in the running game's tree (see editor.remote_select)"),
    ))
}

/// The panel's save in flight and the last outcome (an edit-world resource; view state).
#[derive(Resource, Debug, Default)]
pub struct BranchActions {
    /// A save is queued and not answered yet.
    pub saving: bool,
    /// The last save's or copy's outcome, shown under the tree.
    pub status: Option<Result<String, String>>,
    saving_generation: Option<u64>,
}

/// Queues the panel's save of the branch under `entity` (no waiting); [`pump`] writes it when
/// the read answers.
pub fn queue_save(world: &mut World, entity: u64) {
    let outcome = (|| -> Result<u64, String> {
        let (rows, dir) = shown_runtime(world).map_err(|e| e.message)?;
        let dir = dir.ok_or_else(|| "this runtime has no agent directory".to_owned())?;
        let root = crate::agent_ext::project_root(world).map_err(|e| e.message)?;
        let name = rows
            .iter()
            .find(|r| r.entity == entity)
            .and_then(|r| r.name.clone())
            .unwrap_or_else(|| format!("entity_{entity}"));
        let target = unique_prefab_path(&root, &name);
        let (ids, truncated) = branch(&rows, entity);
        let job = read_job(entity, ids, &rows, truncated, target);
        let mut remote = world.get_resource_or_insert_with(RemoteWorld::default);
        match remote.try_queue(&dir, JobKind::Branch, job) {
            Ok(_) => Ok(remote.generation()),
            Err(QueueError::Full) => Err("the connection is busy; try again".to_owned()),
            Err(QueueError::Closed(err)) => Err(err.to_string()),
        }
    })();
    let mut actions = world.get_resource_or_insert_with(BranchActions::default);
    match outcome {
        Ok(generation) => {
            actions.saving = true;
            actions.saving_generation = Some(generation);
            actions.status = None;
        }
        Err(err) => actions.status = Some(Err(err)),
    }
}

/// Writes the branch reads that came back (the panel's saves).
pub fn pump(world: &mut World) {
    let (answers, generation) = match world.get_resource_mut::<RemoteWorld>() {
        Some(mut remote) => (remote.take_branch_answers(), remote.generation()),
        None => return,
    };
    for answer in answers {
        let Ok(read) = answer.downcast::<BranchRead>() else {
            continue;
        };
        let root = crate::agent_ext::project_root(world).ok();
        let outcome = save_read(world, &read)
            .map(|saved| {
                let shown = root
                    .as_deref()
                    .and_then(|r| saved.path.strip_prefix(r).ok())
                    .unwrap_or(&saved.path)
                    .to_string_lossy()
                    .replace('\\', "/");
                tr!(
                    "ed-remote-branch-saved",
                    "Saved { $path } ({ $entities } entities, { $skipped } components left out)",
                    path = shown,
                    entities = saved.entities,
                    skipped = saved.skipped.len()
                )
            })
            .map_err(|e| e.message);
        let mut actions = world.get_resource_or_insert_with(BranchActions::default);
        actions.saving = false;
        actions.saving_generation = None;
        actions.status = Some(outcome);
    }
    if let Some(mut actions) = world.get_resource_mut::<BranchActions>()
        && actions.saving_generation.is_some_and(|g| g != generation)
    {
        actions.saving = false;
        actions.saving_generation = None;
    }
}

/// Copies the path of `entity` to the clipboard (the panel's Copy path).
pub fn copy_path(ui: &egui::Ui, world: &mut World, entity: u64) {
    let rows = world
        .get_resource::<RemoteWorld>()
        .map(|r| r.rows.clone())
        .unwrap_or_default();
    let status = match remote_path(&rows, entity) {
        Some(path) => {
            ui.ctx().copy_text(path.clone());
            Ok(tr!("ed-remote-branch-copied", "Copied { $path }", path = path))
        }
        None => Err(tr!(
            "ed-remote-branch-not-listed",
            "The entity is no longer in the tree."
        )),
    };
    world.get_resource_or_insert_with(BranchActions::default).status = Some(status);
}

/// A branch action the panel asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BranchAction {
    /// Save branch as prefab.
    Save(u64),
    /// Copy path.
    CopyPath(u64),
}

/// The branch actions' menu items (a row's context menu): answers the one clicked.
pub fn menu_items(ui: &mut egui::Ui, entity: u64) -> Option<BranchAction> {
    let mut chosen = None;
    if crate::agent_parity::action_menu_item(ui, &crate::agent_parity::REMOTE_SAVE_PREFAB).clicked() {
        chosen = Some(BranchAction::Save(entity));
    }
    if crate::agent_parity::action_menu_item(ui, &crate::agent_parity::REMOTE_COPY_PATH).clicked() {
        chosen = Some(BranchAction::CopyPath(entity));
    }
    if chosen.is_some() {
        ui.close();
    }
    chosen
}

/// The branch actions' buttons on the selected row (the keyboard path), and the last outcome.
pub fn buttons(ui: &mut egui::Ui, world: &World, selected: Option<u64>) -> Option<BranchAction> {
    let saving = world.get_resource::<BranchActions>().is_some_and(|a| a.saving);
    let mut chosen = None;
    ui.horizontal_wrapped(|ui| {
        let save = crate::agent_parity::action_enabled(
            ui,
            selected.is_some() && !saving,
            &crate::agent_parity::REMOTE_SAVE_PREFAB,
            None,
        );
        if save.clicked() {
            chosen = selected.map(BranchAction::Save);
        }
        let copy = crate::agent_parity::action_enabled(
            ui,
            selected.is_some(),
            &crate::agent_parity::REMOTE_COPY_PATH,
            None,
        );
        if copy.clicked() {
            chosen = selected.map(BranchAction::CopyPath);
        }
    });
    if saving {
        ui.label(tr!("ed-remote-branch-saving", "Saving the branch…"));
    }
    if let Some(status) = world
        .get_resource::<BranchActions>()
        .and_then(|a| a.status.clone())
    {
        let tokens = crate::theme::tokens(world);
        match status {
            Ok(text) => ui.colored_label(tokens.muted, text),
            Err(text) => ui.colored_label(tokens.error, text),
        };
    }
    chosen
}

/// Runs a branch action the panel asked for.
pub fn run(ui: &egui::Ui, world: &mut World, action: BranchAction) {
    match action {
        BranchAction::Save(entity) => queue_save(world, entity),
        BranchAction::CopyPath(entity) => copy_path(ui, world, entity),
    }
}

/// The `entity` parameter.
fn entity_param(params: &Value) -> Result<u64, RpcError> {
    params
        .get("entity")
        .and_then(Value::as_u64)
        .ok_or_else(|| RpcError::wrong_type("entity", "a runtime entity id"))
}

/// `editor.remote_copy_path { entity }`.
fn editor_remote_copy_path(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let entity = entity_param(params)?;
    let (rows, _) = listed_rows(world, entity)?;
    let path = remote_path(&rows, entity).ok_or_else(|| {
        error(
            codes::NOT_LISTED,
            format!("entity {entity} is not in the running game's tree"),
        )
    })?;
    Ok(json!({ "entity": entity, "path": path }))
}

/// `editor.remote_save_prefab { entity, path? }`.
fn editor_remote_save_prefab(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let entity = entity_param(params)?;
    let project = crate::agent_ext::project_root(world)?;
    let (rows, dir) = listed_rows(world, entity)?;
    let dir =
        dir.ok_or_else(|| RemoteError::Connection("this runtime has no agent directory".into()).rpc())?;
    let target = match params.get("path") {
        None | Some(Value::Null) => {
            let name = rows
                .iter()
                .find(|r| r.entity == entity)
                .and_then(|r| r.name.clone())
                .unwrap_or_else(|| format!("entity_{entity}"));
            unique_prefab_path(&project, &name)
        }
        Some(Value::String(path)) => crate::prefab_create::confined_prefab_path(&project, path)?,
        Some(_) => {
            return Err(RpcError::wrong_type(
                "path",
                "a project path under assets/ ending in .prefab.ron",
            ));
        }
    };
    crate::prefab_create::new_prefab_stem(&target)
        .map_err(|e| crate::prefab_create::create_prefab_rpc_error(&e))?;
    let (ids, truncated) = branch(&rows, entity);
    let job = read_job(entity, ids, &rows, truncated, target);
    let answer = world
        .get_resource_or_insert_with(RemoteWorld::default)
        .queue_and_wait(&dir, JobKind::Call, job)
        .map_err(|e| e.rpc())?;
    let read = answer
        .downcast::<BranchRead>()
        .map_err(|_| RemoteError::Connection("a branch read answered the wrong type".into()).rpc())?;
    let saved = save_read(world, &read)?;
    let rel = saved
        .path
        .strip_prefix(&project)
        .unwrap_or(&saved.path)
        .to_string_lossy()
        .replace('\\', "/");
    Ok(json!({
        "entity": saved.root,
        "path": rel,
        "asset": saved.asset.to_string(),
        "entities": saved.entities,
        "skipped": saved.skipped.iter().map(|s| json!({
            "entity": s.entity, "component": s.component, "reason": s.reason,
        })).collect::<Vec<_>>(),
        "truncated": saved.truncated,
    }))
}

/// The branch actions' methods.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![
        (
            MethodSchema {
                name: "editor.remote_copy_path",
                tool: "remote_copy_path",
                description: "The remote Outliner's Copy path: the path of a running game's entity (its name and \
                    its parents' names from the root down, joined by `/`; an unnamed entity is `Entity <id>`). \
                    remote_no_selection, remote_not_connected, remote_branch_not_listed.",
                params: &[ParamSchema {
                    name: "entity",
                    kind: "integer",
                    required: true,
                    description: "The runtime entity id (editor.remote_select lists them).",
                }],
                result: "{ entity, path }",
                mutating: false,
                permission: Permission::Read,
            },
            editor_remote_copy_path as Handler,
        ),
        (
            MethodSchema {
                name: "editor.remote_save_prefab",
                tool: "remote_save_prefab",
                description: "The remote Outliner's Save branch as prefab: reads a running game's entity and its \
                    children (at most 256, parents first) and writes them as a new .prefab.ron through the \
                    prefab writer, the root's Transform the identity. Components the editor cannot rebuild \
                    are left out and listed in `skipped`. Writes a file only: no undo step. \
                    remote_no_selection, remote_not_connected, remote_call_failed, remote_branch_not_listed, \
                    prefab_create_bad_path, prefab_create_exists, path_outside_project.",
                params: &[
                    ParamSchema {
                        name: "entity",
                        kind: "integer",
                        required: true,
                        description: "The runtime entity at the branch root.",
                    },
                    ParamSchema {
                        name: "path",
                        kind: "string",
                        required: false,
                        description: "A new project path under assets/ ending in .prefab.ron (default \
                            assets/prefabs/<name>.prefab.ron, numbered when taken).",
                    },
                ],
                result: "{ entity, path, asset, entities, skipped: [{ entity, component, reason }], truncated }",
                mutating: true,
                permission: Permission::EditScene,
            },
            editor_remote_save_prefab as Handler,
        ),
    ]
}

#[cfg(test)]
mod tests;
