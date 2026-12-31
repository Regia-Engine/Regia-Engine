// SPDX-License-Identifier: MPL-2.0
//! Per-entity level storage options, lossless conversion with live editor tracking, and git
//! status mapping to readable entity names (`docs/specs/37-per-entity-levels-layers-instances.md`
//! § 3, ADR-14901).
//!
//! A level can live in three storage modes:
//!
//! - [`LevelStorageMode::File`]: one `<name>.level.ron` file.
//! - [`LevelStorageMode::DirReadable`]: `<name>.level.d/` with `level.ron` (`format_version: 2`,
//!   `entity_naming: Readable`) and one `<slug>-<32hex>.entity.ron` file per placed entity.
//! - [`LevelStorageMode::DirGuid`]: `<name>.level.d/` with bare `<32hex>.entity.ron` names.
//!
//! The preference [`LEVEL_ENTITY_FILES_PREF`] (`vcs.level_entity_files`) controls the default
//! storage mode for newly created `.level.d` levels. The agent methods `editor.level_storage` and
//! `editor.level_storage_set` expose inspection, git changed-entity listing, and lossless
//! conversion while keeping the open level path, dirty tracker, `.meta` sidecar, content index,
//! and revision-control status cache synchronized.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use regia_agent::protocol::{INVALID_PARAMS, NOT_FOUND, RpcError, UNSUPPORTED};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_core::id::Guid;
use regia_ecs::prelude::*;
use regia_scene::components::{EntityGuid, Name};
use regia_scene::level::LevelMember;
use regia_scene::level_dir::{
    self, EntityNaming, HEADER_FILE, LEVEL_DIR_SUFFIX, LevelDirError, LevelDirtyTracker, LevelForm,
};
use serde_json::{Value, json};

use crate::command::UndoStack;
use crate::editor_prefs::{EditorPreferences, PrefValue};
use crate::level_io::OpenLevel;
use crate::vcs::{self, EntryKind, RepoStatus, VcsState};
use crate::viewport_agent::Handler;

/// Editor preference key controlling the default level storage layout for new levels.
pub const LEVEL_ENTITY_FILES_PREF: &str = "vcs.level_entity_files";

/// Allowed choice values for [`LEVEL_ENTITY_FILES_PREF`].
pub const LEVEL_STORAGE_MODE_CHOICES: &[&str] = &["file", "dir_readable", "dir_guid"];

/// Default value for [`LEVEL_ENTITY_FILES_PREF`].
pub const DEFAULT_LEVEL_STORAGE_MODE: &str = "file";

/// Every error code returned by `editor.level_storage` and `editor.level_storage_set`.
pub const ERROR_CODES: &[&str] = &[
    "no_project",
    "no_open_level",
    "level_untitled",
    "level_dirty",
    "prefab_open",
    "prefab_in_place",
    "level_not_found",
    "ambiguous_level_form",
    "invalid_mode",
    "path_outside_project",
    "level_io_error",
    "locked_by_other",
    "naming_unknown",
];

/// How a level is stored on disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LevelStorageMode {
    /// Single-file `<name>.level.ron`.
    #[default]
    File,
    /// Directory `<name>.level.d/` with readable `<slug>-<32hex>.entity.ron` entity filenames.
    DirReadable,
    /// Directory `<name>.level.d/` with bare `<32hex>.entity.ron` entity filenames.
    DirGuid,
}

impl LevelStorageMode {
    /// The protocol and preference spelling: `"file"`, `"dir_readable"`, or `"dir_guid"`.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::File => "file",
            Self::DirReadable => "dir_readable",
            Self::DirGuid => "dir_guid",
        }
    }

    /// Parses a storage mode spelling (`"file"`, `"dir_readable"`, or `"dir_guid"`).
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim() {
            "file" => Some(Self::File),
            "dir_readable" => Some(Self::DirReadable),
            "dir_guid" => Some(Self::DirGuid),
            _ => None,
        }
    }

    /// The underlying on-disk form (`File` or `Dir`).
    #[must_use]
    pub fn form(self) -> LevelForm {
        match self {
            Self::File => LevelForm::File,
            Self::DirReadable | Self::DirGuid => LevelForm::Dir,
        }
    }

    /// The [`EntityNaming`] policy for directory modes, or `None` for single-file levels.
    #[must_use]
    pub fn entity_naming(self) -> Option<EntityNaming> {
        match self {
            Self::File => None,
            Self::DirReadable => Some(EntityNaming::Readable),
            Self::DirGuid => Some(EntityNaming::Guid),
        }
    }

    /// Builds a [`LevelStorageMode`] from a [`LevelForm`] and optional [`EntityNaming`].
    #[must_use]
    pub fn from_form_and_naming(form: LevelForm, naming: Option<EntityNaming>) -> Self {
        match form {
            LevelForm::File => Self::File,
            LevelForm::Dir => match naming.unwrap_or(EntityNaming::Guid) {
                EntityNaming::Readable => Self::DirReadable,
                EntityNaming::Guid => Self::DirGuid,
            },
        }
    }
}

/// A refused level-storage operation carrying a stable lowercase error code and message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LevelStorageError {
    /// Protocol error code from [`ERROR_CODES`].
    pub code: &'static str,
    /// Human-readable explanation.
    pub message: String,
}

impl LevelStorageError {
    /// Constructs a new error with `code` and `message`.
    #[must_use]
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    /// Converts this error into an agent protocol [`RpcError`].
    #[must_use]
    pub fn to_rpc(&self) -> RpcError {
        let (rpc_code, hint) = match self.code {
            "no_project" => (UNSUPPORTED, "open a project first (editor.open_project)"),
            "no_open_level" => (NOT_FOUND, "open a level first (editor.open_level)"),
            "level_not_found" => (NOT_FOUND, "check the project-relative level path"),
            "invalid_mode"
            | "path_outside_project"
            | "level_untitled"
            | "level_dirty"
            | "prefab_open"
            | "prefab_in_place"
            | "ambiguous_level_form" => (INVALID_PARAMS, "see book/agents/entity-per-file-levels.md"),
            "locked_by_other" => (UNSUPPORTED, "release or avoid the locked level path first"),
            _ => (UNSUPPORTED, "check file permissions and disk space"),
        };
        RpcError::new(rpc_code, self.code, self.message.clone(), hint)
    }
}

impl std::fmt::Display for LevelStorageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for LevelStorageError {}

/// One changed `.entity.ron` file reported by git status, paired with its parsed entity identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangedEntityStatus {
    /// Project-relative `/`-separated path to the `.entity.ron` file.
    pub path: String,
    /// Original project-relative path when git reports a rename or copy.
    pub orig_path: Option<String>,
    /// Project-relative `/`-separated path to the owning `.level.d` directory.
    pub level_dir: String,
    /// Canonical hyphenated entity GUID.
    pub guid: Guid,
    /// Sanitized filename slug (`<slug>-<32hex>.entity.ron`), or `None` for bare-GUID files.
    pub slug: Option<String>,
    /// Display name for the entity: live world `Name` when known, else slug, else short GUID.
    pub entity_name: String,
    /// Aggregate revision badge state (`modified`, `added`, `deleted`, `renamed`, `untracked`, `conflicted`).
    pub state: String,
    /// Index change against `HEAD`.
    pub staged: String,
    /// Working-tree change against the index.
    pub unstaged: String,
}

impl ChangedEntityStatus {
    /// Serializes this entry to the agent protocol JSON shape.
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "path": self.path,
            "orig_path": self.orig_path,
            "level_dir": self.level_dir,
            "guid": self.guid.to_string(),
            "slug": self.slug,
            "entity_name": self.entity_name,
            "state": self.state,
            "staged": self.staged,
            "unstaged": self.unstaged,
        })
    }
}

/// Snapshot of a level's storage layout, dirty state, and per-entity git changes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LevelStorageInfo {
    /// Project-relative `/`-separated level path (`.level.ron` or `.level.d`).
    pub path: String,
    /// On-disk form (`File` or `Dir`).
    pub form: LevelForm,
    /// Entity filename policy for directory levels (`None` for single-file levels).
    pub entity_naming: Option<EntityNaming>,
    /// Combined storage mode (`file`, `dir_readable`, or `dir_guid`).
    pub mode: LevelStorageMode,
    /// Configured default mode from [`LEVEL_ENTITY_FILES_PREF`].
    pub default_mode: LevelStorageMode,
    /// Number of placed entities in the stored level.
    pub entities: usize,
    /// Number of level files on disk (`1` for `.level.ron`, `entities + 1` for `.level.d`).
    pub files: usize,
    /// Whether the editor dirty tracker marks `level.ron` dirty.
    pub header_dirty: bool,
    /// Entity GUIDs currently marked dirty in the editor tracker.
    pub dirty_entities: Vec<String>,
    /// Whether git status reports changes to `level.ron` inside this level directory.
    pub header_changed_in_vcs: bool,
    /// Changed entity files reported by git status for this level directory.
    pub changed_entities: Vec<ChangedEntityStatus>,
}

impl LevelStorageInfo {
    /// Serializes this report to the agent protocol JSON shape.
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "path": self.path,
            "form": self.form.as_str(),
            "entity_naming": self.entity_naming.map(EntityNaming::as_str),
            "mode": self.mode.as_str(),
            "default_mode": self.default_mode.as_str(),
            "entities": self.entities,
            "files": self.files,
            "header_dirty": self.header_dirty,
            "dirty_entities": self.dirty_entities,
            "header_changed_in_vcs": self.header_changed_in_vcs,
            "changed_entities": self
                .changed_entities
                .iter()
                .map(ChangedEntityStatus::to_json)
                .collect::<Vec<_>>(),
        })
    }
}

/// Outcome of converting a level's on-disk storage layout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConvertStorageReport {
    /// Project-relative `/`-separated path of the level after conversion.
    pub path: String,
    /// Resulting form (`File` or `Dir`).
    pub form: LevelForm,
    /// Resulting entity filename policy (`None` when `form == LevelForm::File`).
    pub entity_naming: Option<EntityNaming>,
    /// Resulting combined mode.
    pub mode: LevelStorageMode,
    /// Configured default mode from [`LEVEL_ENTITY_FILES_PREF`].
    pub default_mode: LevelStorageMode,
    /// `true` when the level's on-disk layout or entity naming changed.
    pub changed: bool,
    /// Project-relative paths written during conversion.
    pub written: Vec<String>,
    /// Project-relative paths deleted during conversion.
    pub deleted: Vec<String>,
    /// Files left untouched because their bytes were already equal.
    pub unchanged: usize,
}

impl ConvertStorageReport {
    /// Serializes this report to the agent protocol JSON shape.
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "path": self.path,
            "form": self.form.as_str(),
            "entity_naming": self.entity_naming.map(EntityNaming::as_str),
            "mode": self.mode.as_str(),
            "default_mode": self.default_mode.as_str(),
            "changed": self.changed,
            "written": self.written,
            "deleted": self.deleted,
            "unchanged": self.unchanged,
        })
    }
}

/// Reads the configured default [`LevelStorageMode`] from [`EditorPreferences`].
#[must_use]
pub fn default_storage_mode(world: &World) -> LevelStorageMode {
    world
        .get_resource::<EditorPreferences>()
        .and_then(|prefs| LevelStorageMode::parse(&prefs.text(LEVEL_ENTITY_FILES_PREF)))
        .unwrap_or_default()
}

/// Entity naming policy used when saving a brand-new `.level.d/` directory that has no header yet.
///
/// Existing directories always preserve the `entity_naming` recorded in their `level.ron` header.
#[must_use]
pub fn default_dir_naming(world: &World) -> EntityNaming {
    match default_storage_mode(world) {
        LevelStorageMode::DirReadable => EntityNaming::Readable,
        LevelStorageMode::DirGuid | LevelStorageMode::File => EntityNaming::Guid,
    }
}

/// Updates [`LEVEL_ENTITY_FILES_PREF`] in [`EditorPreferences`] and persists the config when
/// [`crate::editor_prefs::EditorConfigPaths`] is present.
pub fn set_default_storage_mode(world: &mut World, mode: LevelStorageMode) {
    let mut prefs = world.remove_resource::<EditorPreferences>().unwrap_or_default();
    let _ = prefs.set(
        LEVEL_ENTITY_FILES_PREF,
        &PrefValue::Text(mode.as_str().to_string()),
    );
    world.insert_resource(prefs);
    let _ = crate::editor_prefs::persist_prefs(world);
}

/// Extracts changed entity entries from a git [`RepoStatus`].
///
/// Runs in `O(status.files.len())` with no filesystem scans: every changed `.entity.ron` path
/// inside a `.level.d/entities/<shard>/` directory is decoded directly from its path, with live
/// display names supplied from `live_names` when available.
#[must_use]
pub fn changed_entities_from_status(
    status: &RepoStatus,
    level_filter: Option<&str>,
    live_names: &BTreeMap<Guid, String>,
) -> Vec<ChangedEntityStatus> {
    let normalized_filter = level_filter.map(|p| p.trim_end_matches('/').replace('\\', "/"));
    let mut out = Vec::new();
    for file in &status.files {
        if file.kind == EntryKind::Ignored {
            continue;
        }
        let Some(parsed) = level_dir::parse_entity_file_path(Path::new(&file.path)) else {
            continue;
        };
        let level_dir = parsed.level_dir.to_string_lossy().replace('\\', "/");
        if let Some(filter) = normalized_filter.as_deref()
            && level_dir != filter
        {
            continue;
        }
        let entity_name = live_names
            .get(&parsed.guid)
            .cloned()
            .unwrap_or_else(|| parsed.display_name());
        out.push(ChangedEntityStatus {
            path: file.path.clone(),
            orig_path: file.orig_path.clone(),
            level_dir,
            guid: parsed.guid,
            slug: parsed.slug,
            entity_name,
            state: file.state().name().to_string(),
            staged: file.staged.name().to_string(),
            unstaged: file.unstaged.name().to_string(),
        });
    }
    out
}

/// Whether `status` lists a non-ignored git change to `level.ron` inside `level_dir`.
#[must_use]
pub fn header_changed_in_status(status: &RepoStatus, level_dir: &str) -> bool {
    let header = format!("{}/{HEADER_FILE}", level_dir.trim_end_matches('/'));
    status
        .file(&header)
        .is_some_and(|file| file.kind != EntryKind::Ignored)
}

/// Builds a map from entity [`Guid`] to git revision state name for every non-ignored `.entity.ron`
/// file inside `level_dir`. Called once per VCS poll in [`crate::vcs`] so Outliner revision cells
/// resolve in `O(log n)` per entity without scanning the filesystem.
#[must_use]
pub fn entity_revision_states_for_level(status: &RepoStatus, level_dir: &str) -> BTreeMap<Guid, String> {
    let target = level_dir.trim_end_matches('/').replace('\\', "/");
    let mut out: BTreeMap<Guid, String> = BTreeMap::new();
    for file in &status.files {
        if file.kind == EntryKind::Ignored {
            continue;
        }
        let Some(parsed) = level_dir::parse_entity_file_path(Path::new(&file.path)) else {
            continue;
        };
        if parsed.level_dir.to_string_lossy().replace('\\', "/") != target {
            continue;
        }
        let state = file.state().name().to_string();
        match out.get(&parsed.guid).map(String::as_str) {
            None => {
                out.insert(parsed.guid, state);
            }
            Some("deleted") if state != "deleted" => {
                // When an entity was renamed without git staging both sides yet, the old slug is
                // deleted and the new slug is untracked or added; prefer the live file's state.
                out.insert(parsed.guid, state);
            }
            Some(_) => {}
        }
    }
    out
}

/// Collects `EntityGuid -> Name` for the open level when it matches `target_path`.
fn live_entity_names(world: &mut World, target_path: &Path) -> BTreeMap<Guid, String> {
    let Some(open) = world.get_resource::<OpenLevel>().cloned() else {
        return BTreeMap::new();
    };
    let same_level = open
        .path
        .as_deref()
        .is_some_and(|p| level_dir::level_paths(p).1 == level_dir::level_paths(target_path).1);
    if !same_level {
        return BTreeMap::new();
    }
    let mut query = world.query::<(&EntityGuid, &Name, &LevelMember)>();
    let mut names = BTreeMap::new();
    for (guid, name, member) in query.iter(world) {
        if member.level() == open.id && !name.as_str().is_empty() {
            names.insert(guid.0, name.as_str().to_string());
        }
    }
    names
}

fn project_root(world: &World) -> Result<PathBuf, LevelStorageError> {
    vcs::project_root(world)
        .ok_or_else(|| LevelStorageError::new("no_project", "no project is open in the editor"))
}

fn rel_string(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

/// Resolves an optional project-relative `path` parameter (confined to `root`), or falls back to
/// the open level's path.
fn resolve_target_level(
    world: &World,
    root: &Path,
    path_param: Option<&str>,
) -> Result<PathBuf, LevelStorageError> {
    if let Some(raw) = path_param {
        let resolved = regia_agent::req_path::project_path_in(root, "path", raw)
            .map_err(|err| LevelStorageError::new("path_outside_project", err.message))?;
        let (file, dir) = level_dir::level_paths(&resolved);
        regia_agent::req_path::check_derived(root, "path", &file)
            .map_err(|err| LevelStorageError::new("path_outside_project", err.message))?;
        regia_agent::req_path::check_derived(root, "path", &dir)
            .map_err(|err| LevelStorageError::new("path_outside_project", err.message))?;
        return Ok(resolved);
    }
    let open = world
        .get_resource::<OpenLevel>()
        .ok_or_else(|| LevelStorageError::new("no_open_level", "no level is open in the editor"))?;
    open.path.clone().ok_or_else(|| {
        LevelStorageError::new(
            "level_untitled",
            "save the open level first, or pass `path` for an existing level",
        )
    })
}

fn map_level_dir_error(err: &LevelDirError) -> LevelStorageError {
    let code = match err {
        LevelDirError::AmbiguousLevelForm { .. } => "ambiguous_level_form",
        LevelDirError::NotFound(_) => "level_not_found",
        _ => "level_io_error",
    };
    LevelStorageError::new(code, err.to_string())
}

fn open_level_matches(world: &World, path: &Path) -> Option<OpenLevel> {
    let open = world.get_resource::<OpenLevel>()?.clone();
    let open_path = open.path.as_deref()?;
    (level_dir::level_paths(open_path).1 == level_dir::level_paths(path).1).then_some(open)
}

fn dirty_set_for(world: &World, path: &Path) -> level_dir::LevelDirtySet {
    let (file, dir) = level_dir::level_paths(path);
    world
        .get_resource::<LevelDirtyTracker>()
        .and_then(|tracker| tracker.get(&file).or_else(|| tracker.get(&dir)).cloned())
        .unwrap_or_default()
}

/// Inspects the storage layout, entity naming, dirty set, and git changed entities of `path`
/// (or the open level when `path` is `None`).
///
/// # Errors
/// Returns a [`LevelStorageError`] when no project/level is available, `path` escapes the
/// project, or the level cannot be read.
pub fn inspect_level_storage(
    world: &mut World,
    path_param: Option<&str>,
    refresh_vcs: bool,
) -> Result<LevelStorageInfo, LevelStorageError> {
    let _span = tracing::info_span!(target: "regia_editor", "level_storage_inspect").entered();
    let root = project_root(world)?;
    let target = resolve_target_level(world, &root, path_param)?;
    let form = level_dir::level_form(&target).map_err(|e| map_level_dir_error(&e))?;
    let (file, dir) = level_dir::level_paths(&target);
    let (canonical_path, entity_naming, entities, files) = match form {
        LevelForm::Dir => {
            let naming = level_dir::read_level_dir_naming(&dir).map_err(|e| map_level_dir_error(&e))?;
            let (scene, report) = level_dir::read_level_dir(&dir).map_err(|e| map_level_dir_error(&e))?;
            (dir.clone(), Some(naming), scene.entities.len(), report.files_read)
        }
        LevelForm::File => {
            let scene = level_dir::read_level_source(&file).map_err(|e| map_level_dir_error(&e))?;
            (file.clone(), None, scene.entities.len(), 1)
        }
    };
    let rel_path = rel_string(&root, &canonical_path);
    let dirty = dirty_set_for(world, &canonical_path);
    let mode = LevelStorageMode::from_form_and_naming(form, entity_naming);
    let default_mode = default_storage_mode(world);

    let vcs_status = if refresh_vcs {
        match vcs::refresh_now(world) {
            VcsState::Ready(status) => Some(status),
            _ => None,
        }
    } else {
        vcs::cached(world)
    };
    let live_names = live_entity_names(world, &canonical_path);
    let (header_changed_in_vcs, changed_entities) = match (form, vcs_status.as_deref()) {
        (LevelForm::Dir, Some(status)) => (
            header_changed_in_status(status, &rel_path),
            changed_entities_from_status(status, Some(&rel_path), &live_names),
        ),
        _ => (false, Vec::new()),
    };

    Ok(LevelStorageInfo {
        path: rel_path,
        form,
        entity_naming,
        mode,
        default_mode,
        entities,
        files,
        header_dirty: dirty.header,
        dirty_entities: dirty.entities.iter().map(Guid::to_string).collect(),
        header_changed_in_vcs,
        changed_entities,
    })
}

/// Moves `<from>.meta` to `<to>.meta` when converting between `.level.ron` and `.level.d`,
/// keeping the level's asset GUID intact.
fn move_meta_sidecar(
    from: &Path,
    to: &Path,
) -> Result<(Option<PathBuf>, Option<PathBuf>), LevelStorageError> {
    let old_meta = regia_asset::meta_path_for(from);
    let new_meta = regia_asset::meta_path_for(to);
    if !old_meta.is_file() || old_meta == new_meta {
        return Ok((None, None));
    }
    regia_agent::confined_fs::rename(&old_meta, &new_meta).map_err(|err| {
        LevelStorageError::new(
            "level_io_error",
            format!("moving {} to {}: {err}", old_meta.display(), new_meta.display()),
        )
    })?;
    Ok((Some(new_meta), Some(old_meta)))
}

/// Removes the layer files a conversion folded into its output and lists them in `deleted`: they
/// belong to the level's stem, which the output now occupies, so the next read would fold their
/// records in a second time.
fn remove_folded_layer_files(
    layer_files: Vec<PathBuf>,
    deleted: &mut Vec<PathBuf>,
) -> Result<(), LevelStorageError> {
    for path in layer_files {
        std::fs::remove_file(&path)
            .map_err(|err| LevelStorageError::new("level_io_error", format!("{}: {err}", path.display())))?;
        deleted.push(path);
    }
    Ok(())
}

/// Converts a saved level between single-file `.level.ron`, readable per-entity `.level.d/`, and
/// bare-GUID `.level.d/` layouts losslessly. Between a file and a directory, the level's layer files
/// are folded into the output and removed with the source form.
///
/// Refuses levels with unsaved editor edits (`level_dirty`) or while a prefab is open
/// (`prefab_open` / `prefab_in_place`). When the converted level is the open level, updates
/// [`OpenLevel::path`], restarts dirty tracking, invalidates the Content Browser index, and
/// refreshes revision-control status.
///
/// # Errors
/// Returns a [`LevelStorageError`] on refusal or IO failure without removing the source form.
pub fn convert_level_storage(
    world: &mut World,
    path_param: Option<&str>,
    mode: LevelStorageMode,
    set_default: bool,
) -> Result<ConvertStorageReport, LevelStorageError> {
    let _span = tracing::info_span!(
        target: "regia_editor",
        "level_storage_convert",
        mode = mode.as_str(),
    )
    .entered();
    let root = project_root(world)?;
    let target = resolve_target_level(world, &root, path_param)?;
    let is_open_level = open_level_matches(world, &target);

    if is_open_level.is_some()
        && let Some((reason, message)) = crate::prefab_edit::level_save_refusal_reason(world)
    {
        return Err(LevelStorageError::new(reason, message));
    }

    let form = level_dir::level_form(&target).map_err(|e| map_level_dir_error(&e))?;
    let (file, dir) = level_dir::level_paths(&target);

    // Check authoritative unsaved editor state via `UndoStack::is_dirty()`. `LevelDirtyTracker`
    // over-approximates with runtime-only ECS components (such as `PreviousGlobalTransform`
    // settling on the frame after a save), so it is used only for incremental writes, never as a
    // dirty refusal gate.
    let target_dir = dir.as_path();
    let is_extra_open = is_open_level.is_none()
        && crate::level_io::documents(world).into_iter().any(|doc| {
            doc.path
                .as_deref()
                .is_some_and(|p| level_dir::level_paths(p).1 == target_dir)
        });
    let undo_dirty = (is_open_level.is_some() || is_extra_open)
        && world.get_resource::<UndoStack>().is_some_and(UndoStack::is_dirty);
    if undo_dirty {
        return Err(LevelStorageError::new(
            "level_dirty",
            "save the level before changing its storage layout",
        ));
    }

    let current_path = match form {
        LevelForm::File => file.as_path(),
        LevelForm::Dir => dir.as_path(),
    };
    vcs::locks::guard_save(world, current_path)
        .map_err(|err| LevelStorageError::new("locked_by_other", err.message))?;

    let current_naming = match form {
        LevelForm::File => None,
        LevelForm::Dir => Some(level_dir::read_level_dir_naming(&dir).map_err(|e| map_level_dir_error(&e))?),
    };
    let current_mode = LevelStorageMode::from_form_and_naming(form, current_naming);

    if set_default {
        set_default_storage_mode(world, mode);
    }
    let default_mode = default_storage_mode(world);

    if current_mode == mode {
        return Ok(ConvertStorageReport {
            path: rel_string(&root, current_path),
            form,
            entity_naming: current_naming,
            mode,
            default_mode,
            changed: false,
            written: Vec::new(),
            deleted: Vec::new(),
            unchanged: 0,
        });
    }

    // A conversion replaces every file of the old form, so a lock on one entity file blocks it too.
    crate::atomic_write::guard_remove(current_path)
        .map_err(|message| LevelStorageError::new("locked_by_other", message))?;
    // Listed before the conversion: these are the files it folds into its output.
    let layer_files: Vec<PathBuf> = regia_scene::layer_file::list_layer_files(&target)
        .map_err(|e| map_level_dir_error(&e))?
        .into_iter()
        .map(|(_, path)| path)
        .collect();
    // They are deleted after the fold, so a lock on one of them blocks the conversion as well.
    if form != LevelForm::Dir || mode == LevelStorageMode::File {
        for path in &layer_files {
            crate::atomic_write::guard_remove(path)
                .map_err(|message| LevelStorageError::new("locked_by_other", message))?;
        }
    }

    let (new_path, written_paths, deleted_paths, unchanged) = match (form, mode) {
        (LevelForm::File, LevelStorageMode::DirReadable | LevelStorageMode::DirGuid) => {
            let naming = mode.entity_naming().unwrap_or(EntityNaming::Guid);
            let report = level_dir::split_level_file_with_naming(&file, &dir, naming)
                .map_err(|e| map_level_dir_error(&e))?;
            let (meta_written, meta_deleted) = move_meta_sidecar(&file, &dir)?;
            std::fs::remove_file(&file).map_err(|err| {
                LevelStorageError::new("level_io_error", format!("{}: {err}", file.display()))
            })?;
            let mut written = report.written;
            if let Some(meta) = meta_written {
                written.push(meta);
            }
            let mut deleted = report.deleted;
            deleted.push(file.clone());
            if let Some(meta) = meta_deleted {
                deleted.push(meta);
            }
            remove_folded_layer_files(layer_files, &mut deleted)?;
            (dir.clone(), written, deleted, report.unchanged)
        }
        (LevelForm::Dir, LevelStorageMode::DirReadable | LevelStorageMode::DirGuid) => {
            let naming = mode.entity_naming().unwrap_or(EntityNaming::Guid);
            let (scene, _) = level_dir::read_level_dir(&dir).map_err(|e| map_level_dir_error(&e))?;
            let report = level_dir::write_level_dir_with_naming(&dir, &scene, naming)
                .map_err(|e| map_level_dir_error(&e))?;
            (dir.clone(), report.written, report.deleted, report.unchanged)
        }
        (LevelForm::Dir, LevelStorageMode::File) => {
            level_dir::merge_level_dir(&dir, &file).map_err(|e| map_level_dir_error(&e))?;
            let (meta_written, meta_deleted) = move_meta_sidecar(&dir, &file)?;
            std::fs::remove_dir_all(&dir).map_err(|err| {
                LevelStorageError::new("level_io_error", format!("{}: {err}", dir.display()))
            })?;
            let mut written = vec![file.clone()];
            if let Some(meta) = meta_written {
                written.push(meta);
            }
            let mut deleted = vec![dir.clone()];
            if let Some(meta) = meta_deleted {
                deleted.push(meta);
            }
            remove_folded_layer_files(layer_files, &mut deleted)?;
            (file.clone(), written, deleted, 0)
        }
        (LevelForm::File, LevelStorageMode::File) => (file.clone(), Vec::new(), Vec::new(), 0),
    };

    if let Some(mut open) = is_open_level {
        open.path = Some(new_path.clone());
        let id = open.id;
        world.insert_resource(open);
        crate::level_io::sync_open_levels(world);
        crate::level_dirty::resync_documents(world);
        crate::level_dirty::begin_tracking(world, id, &new_path);
    }
    crate::content_index::invalidate(world);
    vcs::request_refresh(world);
    bump_storage_revision(world);

    // Deduplicate deterministically while preserving sorted order.
    let written_set: BTreeSet<String> = written_paths.iter().map(|p| rel_string(&root, p)).collect();
    let deleted_set: BTreeSet<String> = deleted_paths.iter().map(|p| rel_string(&root, p)).collect();

    Ok(ConvertStorageReport {
        path: rel_string(&root, &new_path),
        form: mode.form(),
        entity_naming: mode.entity_naming(),
        mode,
        default_mode,
        changed: true,
        written: written_set.into_iter().collect(),
        deleted: deleted_set.into_iter().collect(),
        unchanged,
    })
}

/// Agent methods for entity-per-file level storage (`editor.level_storage` and
/// `editor.level_storage_set`).
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![
        (
            MethodSchema {
                name: "editor.level_storage",
                tool: "level_storage",
                description: "Inspect a level's storage layout (file, dir_readable, or dir_guid), entity naming policy, dirty set, and per-entity git status entries.",
                params: &[
                    ParamSchema {
                        name: "path",
                        kind: "string",
                        required: false,
                        description: "Project-relative level path (.level.ron or .level.d); omit for the open level.",
                    },
                    ParamSchema {
                        name: "refresh_vcs",
                        kind: "boolean",
                        required: false,
                        description: "Run git status synchronously before reading changed_entities (default false: use cached VCS status).",
                    },
                ],
                result: "{ path, form, entity_naming, mode, default_mode, entities, files, header_dirty, dirty_entities, header_changed_in_vcs, changed_entities: [{ path, orig_path, level_dir, guid, slug, entity_name, state, staged, unstaged }] }",
                mutating: false,
                permission: Permission::Read,
            },
            storage_method as Handler,
        ),
        (
            MethodSchema {
                name: "editor.level_storage_set",
                tool: "level_storage_set",
                description: "Convert a saved level between single-file (.level.ron) and per-entity directory (.level.d with readable or bare-guid names) layouts losslessly, keeping the open level path and .meta sidecar in sync.",
                params: &[
                    ParamSchema {
                        name: "mode",
                        kind: "string",
                        required: true,
                        description: "Target layout: \"file\", \"dir_readable\", or \"dir_guid\".",
                    },
                    ParamSchema {
                        name: "path",
                        kind: "string",
                        required: false,
                        description: "Project-relative level path (.level.ron or .level.d); omit for the open level.",
                    },
                    ParamSchema {
                        name: "set_default",
                        kind: "boolean",
                        required: false,
                        description: "Also set the vcs.level_entity_files default preference to mode (default false).",
                    },
                ],
                result: "{ path, form, entity_naming, mode, default_mode, changed, written: [path], deleted: [path], unchanged }",
                mutating: true,
                permission: Permission::Assets,
            },
            storage_set_method as Handler,
        ),
    ]
}

fn opt_str<'a>(params: &'a Value, key: &str) -> Result<Option<&'a str>, LevelStorageError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.as_str())),
        Some(_) => Err(LevelStorageError::new(
            "invalid_mode",
            format!("`{key}` must be a string"),
        )),
    }
}

fn opt_bool(params: &Value, key: &str) -> Result<bool, LevelStorageError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(flag)) => Ok(*flag),
        Some(_) => Err(LevelStorageError::new(
            "invalid_mode",
            format!("`{key}` must be a boolean"),
        )),
    }
}

fn storage_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let path = opt_str(params, "path").map_err(|e| e.to_rpc())?;
    let refresh_vcs = opt_bool(params, "refresh_vcs").map_err(|e| e.to_rpc())?;
    inspect_level_storage(world, path, refresh_vcs)
        .map(|info| info.to_json())
        .map_err(|e| e.to_rpc())
}

fn storage_set_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let mode_text = params.get("mode").and_then(Value::as_str).ok_or_else(|| {
        LevelStorageError::new(
            "invalid_mode",
            "`mode` must be \"file\", \"dir_readable\", or \"dir_guid\"",
        )
        .to_rpc()
    })?;
    let mode = LevelStorageMode::parse(mode_text).ok_or_else(|| {
        LevelStorageError::new(
            "invalid_mode",
            format!("unknown storage mode `{mode_text}`; expected file, dir_readable, or dir_guid"),
        )
        .to_rpc()
    })?;
    let path = opt_str(params, "path").map_err(|e| e.to_rpc())?;
    let set_default = opt_bool(params, "set_default").map_err(|e| e.to_rpc())?;
    convert_level_storage(world, path, mode, set_default)
        .map(|report| report.to_json())
        .map_err(|e| e.to_rpc())
}

/// Resolves the [`EntityNaming`] a save to `path` should use: an existing level directory keeps
/// its recorded naming (from its `level.ron` header, or inferred from the existing entity file
/// names when that header is unreadable), while a brand-new `.level.d/` follows the configured
/// default.
///
/// # Errors
/// Returns a [`LevelStorageError`] when `path` is an existing level directory whose `level.ron`
/// header is unreadable and whose entity file names cannot reveal the layout. Guessing would
/// rewrite a possibly-readable layout into bare-GUID names — a mixed, data-losing layout
/// (ADR-15111).
pub(crate) fn naming_for_level_dir_save(
    world: &World,
    path: &Path,
) -> Result<EntityNaming, LevelStorageError> {
    if path.join(HEADER_FILE).is_file() {
        level_dir::resolve_existing_naming(path)
            .map_err(|e| LevelStorageError::new(e.reason(), e.to_string()))?
            .map_or_else(
                || {
                    Err(LevelStorageError::new(
                        "naming_unknown",
                        format!(
                            "{} has an unreadable level.ron header and no entity files name the layout; refusing to guess",
                            path.display()
                        ),
                    ))
                },
                Ok,
            )
    } else {
        Ok(default_dir_naming(world))
    }
}

/// Returns whether `rel_path` ends with the level directory suffix (`.level.d`).
#[must_use]
pub(crate) fn is_level_dir_rel(rel_path: &str) -> bool {
    rel_path.trim_end_matches('/').ends_with(LEVEL_DIR_SUFFIX)
}

/// All storage modes in UI display order.
pub const ALL_STORAGE_MODES: [LevelStorageMode; 3] = [
    LevelStorageMode::File,
    LevelStorageMode::DirReadable,
    LevelStorageMode::DirGuid,
];

/// Localized UI label for a [`LevelStorageMode`].
#[must_use]
pub fn mode_label(mode: LevelStorageMode) -> String {
    match mode {
        LevelStorageMode::File => tr!("ed-level-storage-mode-file", "Single file (.level.ron)"),
        LevelStorageMode::DirReadable => tr!(
            "ed-level-storage-mode-dir-readable",
            "One file per entity (readable names)"
        ),
        LevelStorageMode::DirGuid => tr!(
            "ed-level-storage-mode-dir-guid",
            "One file per entity (GUID names)"
        ),
    }
}

/// Localized label for a [`LEVEL_ENTITY_FILES_PREF`] choice value (`file`, `dir_readable`,
/// `dir_guid`).
#[must_use]
pub fn choice_label_for_pref(value: &str) -> Option<String> {
    LevelStorageMode::parse(value).map(mode_label)
}

/// Suggested filename for the "Save level as…" dialog, honoring `vcs.level_entity_files`.
///
/// Explicit `.level.ron` typing in the save dialog continues to write a single file; this only
/// sets the initial pre-filled name.
#[must_use]
pub fn default_save_level_filename(world: &World) -> &'static str {
    match default_storage_mode(world) {
        LevelStorageMode::File => "untitled.level.ron",
        LevelStorageMode::DirReadable | LevelStorageMode::DirGuid => "untitled.level.d",
    }
}

/// Extracts the level stem (`"arena"`) from a `.level.d` directory path (`"assets/levels/arena.level.d"`).
fn level_dir_stem(level_dir: &Path) -> String {
    let raw = level_dir.file_name().and_then(|n| n.to_str()).unwrap_or_default();
    raw.strip_suffix(LEVEL_DIR_SUFFIX).unwrap_or(raw).to_string()
}

/// Display label and optional hover detail for a path shown in the Revision Control panel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VcsRowPresentation {
    /// Human-readable label shown in the list row (and used as the checkbox's accessible name).
    pub label: String,
    /// Optional hover detail carrying the short GUID and full underlying project-relative path.
    pub tooltip: Option<String>,
}

/// Formats a git status path for display in the Revision Control panel without touching disk.
///
/// - `.entity.ron` files inside `<level>.level.d/entities/<shard>/` display as
///   `<entity_name> (<level>)`, preferring live world `Name` from `live_names`, then the readable
///   filename slug, then the short GUID, with a hover tooltip carrying the short GUID and full path.
/// - `<level>.level.d/level.ron` displays as `Level header (<level>)` with the full path in the
///   hover tooltip.
/// - All other paths display unchanged.
#[must_use]
pub fn format_vcs_row(path: &str, live_names: &BTreeMap<Guid, String>) -> VcsRowPresentation {
    let as_path = Path::new(path);
    if let Some(parsed) = level_dir::parse_entity_file_path(as_path) {
        let entity_name = live_names
            .get(&parsed.guid)
            .cloned()
            .unwrap_or_else(|| parsed.display_name());
        let level_stem = level_dir_stem(&parsed.level_dir);
        let label = format!("{entity_name} ({level_stem})");
        let tooltip = tr!(
            "ed-level-storage-vcs-entity-tooltip",
            "{ $name } [{ $guid }]\n{ $path }",
            name = entity_name,
            guid = parsed.short_guid(),
            path = path
        );
        return VcsRowPresentation {
            label,
            tooltip: Some(tooltip),
        };
    }
    if as_path.file_name().and_then(|n| n.to_str()) == Some(HEADER_FILE)
        && let Some(parent) = as_path.parent()
        && is_level_dir_rel(&parent.to_string_lossy())
    {
        let level_stem = level_dir_stem(parent);
        let label = tr!(
            "ed-level-storage-vcs-header-row",
            "Level header ({ $level })",
            level = level_stem
        );
        return VcsRowPresentation {
            label,
            tooltip: Some(path.to_string()),
        };
    }
    VcsRowPresentation {
        label: path.to_string(),
        tooltip: None,
    }
}

/// Monotonic revision bumped whenever a level storage conversion completes so UI caches refresh
/// without polling disk per frame.
#[derive(Resource, Debug, Clone, Copy, Default)]
struct LevelStorageRevision(u64);

fn bump_storage_revision(world: &mut World) {
    let next = world
        .get_resource::<LevelStorageRevision>()
        .map_or(1, |r| r.0.wrapping_add(1));
    world.insert_resource(LevelStorageRevision(next));
}

/// View state for the World Settings level-storage picker (never on the undo stack).
#[derive(Resource, Debug, Clone, Default)]
pub struct LevelStorageUiState {
    cached_path: Option<PathBuf>,
    cached_mode: Option<LevelStorageMode>,
    cached_revision: u64,
    /// Target mode waiting for Save-and-convert confirmation when the open level is dirty.
    pub pending_dirty_mode: Option<LevelStorageMode>,
    /// Last conversion result or refusal (`true`: error).
    pub notice: Option<(bool, String)>,
}

fn cached_open_level_mode(world: &World, state: &mut LevelStorageUiState) -> Option<LevelStorageMode> {
    let open_path = world
        .get_resource::<OpenLevel>()
        .and_then(|open| open.path.clone());
    let revision = world.get_resource::<LevelStorageRevision>().map_or(0, |r| r.0);
    if state.cached_path != open_path || state.cached_revision != revision {
        if state.cached_path != open_path {
            state.pending_dirty_mode = None;
            // A conversion moves the open level and bumps the revision in one step, so its notice
            // stays; a path change alone is another level opening, which the notice is not about.
            if state.cached_revision == revision {
                state.notice = None;
            }
        }
        state.cached_mode = open_path.as_deref().map(|path| {
            if crate::level_io::is_level_dir(path) {
                let naming = level_dir::read_level_dir_naming(path).unwrap_or(EntityNaming::Guid);
                LevelStorageMode::from_form_and_naming(LevelForm::Dir, Some(naming))
            } else {
                LevelStorageMode::File
            }
        });
        state.cached_path = open_path;
        state.cached_revision = revision;
    }
    state.cached_mode
}

/// Draws the Level Storage layout switcher row inside the World Settings panel (ADR-15014).
///
/// Reads disk only when the open level path or storage revision changes (zero per-frame disk I/O),
/// stays off the undo stack, uses theme tokens and `tr!` keys exclusively, and offers an inline
/// "Save and convert" / "Cancel" confirmation when the open level has unsaved edits.
pub fn level_storage_row(ui: &mut egui::Ui, world: &mut World) {
    let _span = tracing::trace_span!(target: "regia_editor", "level_storage_row").entered();
    let mut state = world.remove_resource::<LevelStorageUiState>().unwrap_or_default();
    let current_mode = cached_open_level_mode(world, &mut state);
    let storage_label = tr!("ed-level-storage-label", "Level storage");
    let mut picked: Option<LevelStorageMode> = None;

    ui.horizontal_wrapped(|ui| {
        ui.label(&storage_label);
        if let Some(mode) = current_mode {
            let combo = egui::ComboBox::from_id_salt("world-settings-level-storage")
                .selected_text(mode_label(mode))
                .show_ui(ui, |ui| {
                    for candidate in ALL_STORAGE_MODES {
                        if ui
                            .selectable_label(mode == candidate, mode_label(candidate))
                            .clicked()
                        {
                            picked = Some(candidate);
                            ui.close();
                        }
                    }
                });
            crate::a11y_audit::name(combo.response, egui::WidgetType::ComboBox, &storage_label);
        } else {
            let default_mode = mode_label(default_storage_mode(world));
            ui.weak(tr!(
                "ed-level-storage-save-first",
                "Save the level first to change its storage layout (new levels default to { $mode }).",
                mode = default_mode
            ));
        }
    });

    if let Some(target) = picked
        && Some(target) != current_mode
        && crate::canvas_keys::first_in_this_frame(ui, egui::Id::new("world-settings-level-storage-pick"))
    {
        match convert_level_storage(world, None, target, false) {
            Ok(report) => {
                state.pending_dirty_mode = None;
                state.notice = Some((
                    false,
                    tr!(
                        "ed-level-storage-converted",
                        "Level storage set to { $mode }",
                        mode = mode_label(report.mode)
                    ),
                ));
            }
            Err(err) if err.code == "level_dirty" => {
                state.pending_dirty_mode = Some(target);
                state.notice = None;
            }
            Err(err) => {
                state.pending_dirty_mode = None;
                state.notice = Some((true, err.message));
            }
        }
    }

    if let Some(target) = state.pending_dirty_mode {
        let mut save_and_convert = false;
        let mut cancel = false;
        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.colored_label(
                crate::theme::ui_tokens(ui.ctx()).warn,
                tr!(
                    "ed-level-storage-dirty-prompt",
                    "This level has unsaved changes. Save before converting to { $mode }?",
                    mode = mode_label(target)
                ),
            );
            ui.horizontal(|ui| {
                if crate::agent_parity::action_button(
                    ui,
                    &crate::agent_parity::LEVEL_STORAGE_SAVE_AND_CONVERT,
                )
                .clicked()
                {
                    save_and_convert = true;
                }
                if crate::agent_parity::action_button(ui, &crate::agent_parity::LEVEL_STORAGE_CANCEL_CONVERT)
                    .clicked()
                {
                    cancel = true;
                }
            });
        });
        if cancel {
            state.pending_dirty_mode = None;
        } else if save_and_convert
            && crate::canvas_keys::first_in_this_frame(ui, egui::Id::new("level-storage-save-convert"))
        {
            match crate::agent_ext::editor_save_level(world, &json!({})) {
                Ok(_) => match convert_level_storage(world, None, target, false) {
                    Ok(report) => {
                        state.pending_dirty_mode = None;
                        state.notice = Some((
                            false,
                            tr!(
                                "ed-level-storage-converted",
                                "Level storage set to { $mode }",
                                mode = mode_label(report.mode)
                            ),
                        ));
                    }
                    Err(err) => {
                        state.pending_dirty_mode = None;
                        state.notice = Some((true, err.message));
                    }
                },
                Err(err) => {
                    state.pending_dirty_mode = None;
                    state.notice = Some((true, err.message));
                }
            }
        }
    }

    if let Some((is_err, text)) = &state.notice {
        if *is_err {
            ui.colored_label(
                crate::theme::ui_tokens(ui.ctx()).accents.error_text,
                text.as_str(),
            );
        } else {
            ui.weak(text.as_str());
        }
    }

    world.insert_resource(state);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vcs::{Change, FileStatus};

    #[test]
    fn every_error_code_is_protocol_shaped() {
        for code in ERROR_CODES {
            assert!(
                code.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'),
                "{code}"
            );
        }
    }

    #[test]
    fn storage_mode_round_trips_strings_and_forms() {
        for (raw, mode, form, naming) in [
            ("file", LevelStorageMode::File, LevelForm::File, None),
            (
                "dir_readable",
                LevelStorageMode::DirReadable,
                LevelForm::Dir,
                Some(EntityNaming::Readable),
            ),
            (
                "dir_guid",
                LevelStorageMode::DirGuid,
                LevelForm::Dir,
                Some(EntityNaming::Guid),
            ),
        ] {
            assert_eq!(LevelStorageMode::parse(raw), Some(mode));
            assert_eq!(mode.as_str(), raw);
            assert_eq!(mode.form(), form);
            assert_eq!(mode.entity_naming(), naming);
            assert_eq!(LevelStorageMode::from_form_and_naming(form, naming), mode);
        }
        assert_eq!(LevelStorageMode::parse("invalid"), None);
    }

    #[test]
    fn changed_entities_from_status_filters_levels_and_resolves_names() {
        let g1 = Guid::from_u128(0xab12_0000_0000_0000_0000_0000_0000_0001);
        let g2 = Guid::from_u128(0xcd34_0000_0000_0000_0000_0000_0000_0002);
        let status = RepoStatus {
            branch: Some("main".to_string()),
            detached: false,
            head: Some("abc".to_string()),
            files: vec![
                FileStatus {
                    path: "assets/levels/arena.level.d/entities/ab/guard_tower-ab120000000000000000000000000001.entity.ron".to_string(),
                    orig_path: None,
                    staged: Change::Unmodified,
                    unstaged: Change::Modified,
                    kind: EntryKind::Tracked,
                },
                FileStatus {
                    path: "assets/levels/arena.level.d/level.ron".to_string(),
                    orig_path: None,
                    staged: Change::Unmodified,
                    unstaged: Change::Modified,
                    kind: EntryKind::Tracked,
                },
                FileStatus {
                    path: "assets/levels/other.level.d/entities/cd/cd340000000000000000000000000002.entity.ron".to_string(),
                    orig_path: None,
                    staged: Change::Unmodified,
                    unstaged: Change::Modified,
                    kind: EntryKind::Untracked,
                },
            ],
        };

        let mut live = BTreeMap::new();
        live.insert(g1, "Guard Tower #1".to_string());
        let arena = changed_entities_from_status(&status, Some("assets/levels/arena.level.d"), &live);
        assert_eq!(arena.len(), 1);
        assert_eq!(arena[0].guid, g1);
        assert_eq!(arena[0].slug.as_deref(), Some("guard_tower"));
        assert_eq!(arena[0].entity_name, "Guard Tower #1");
        assert_eq!(arena[0].state, "modified");
        assert!(header_changed_in_status(&status, "assets/levels/arena.level.d"));

        let all = changed_entities_from_status(&status, None, &BTreeMap::new());
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].entity_name, "guard_tower");
        assert_eq!(all[1].guid, g2);
        assert_eq!(all[1].entity_name, "cd340000");

        let rev_map = entity_revision_states_for_level(&status, "assets/levels/arena.level.d");
        assert_eq!(rev_map.get(&g1).map(String::as_str), Some("modified"));
        assert!(!rev_map.contains_key(&g2));
    }

    #[test]
    fn default_save_level_filename_follows_preference() {
        let mut world = World::new();
        assert_eq!(default_save_level_filename(&world), "untitled.level.ron");
        set_default_storage_mode(&mut world, LevelStorageMode::DirReadable);
        assert_eq!(default_save_level_filename(&world), "untitled.level.d");
        set_default_storage_mode(&mut world, LevelStorageMode::DirGuid);
        assert_eq!(default_save_level_filename(&world), "untitled.level.d");
        set_default_storage_mode(&mut world, LevelStorageMode::File);
        assert_eq!(default_save_level_filename(&world), "untitled.level.ron");
    }

    #[test]
    fn vcs_row_presentation_formats_readable_entity_guid_and_header_paths() {
        let g1 = Guid::from_u128(0xab12_0000_0000_0000_0000_0000_0000_0001);
        let mut live = BTreeMap::new();
        live.insert(g1, "Guard Tower #1".to_string());

        let entity_path = "assets/levels/arena.level.d/entities/ab/guard_tower_1-ab120000000000000000000000000001.entity.ron";
        let with_live = format_vcs_row(entity_path, &live);
        assert_eq!(with_live.label, "Guard Tower #1 (arena)");
        let tip = with_live.tooltip.expect("entity tooltip");
        assert!(tip.contains("ab120000") && tip.contains(entity_path), "{tip}");

        let slug_only = format_vcs_row(entity_path, &BTreeMap::new());
        assert_eq!(slug_only.label, "guard_tower_1 (arena)");

        let guid_only = format_vcs_row(
            "assets/levels/arena.level.d/entities/cd/cd340000000000000000000000000002.entity.ron",
            &BTreeMap::new(),
        );
        assert_eq!(guid_only.label, "cd340000 (arena)");

        let header = format_vcs_row("assets/levels/arena.level.d/level.ron", &live);
        assert_eq!(header.label, "Level header (arena)");
        assert_eq!(
            header.tooltip.as_deref(),
            Some("assets/levels/arena.level.d/level.ron")
        );

        let plain = format_vcs_row("assets/a.txt", &live);
        assert_eq!(plain.label, "assets/a.txt");
        assert!(plain.tooltip.is_none());
    }

    #[test]
    fn mode_labels_cover_every_storage_mode() {
        for mode in ALL_STORAGE_MODES {
            assert_eq!(choice_label_for_pref(mode.as_str()), Some(mode_label(mode)));
        }
        assert_eq!(choice_label_for_pref("unknown"), None);
    }

    #[test]
    fn opening_another_level_clears_the_storage_notice_but_a_conversion_keeps_it() {
        let open = |path: &str| OpenLevel {
            id: regia_scene::level::LevelId::default(),
            path: Some(PathBuf::from(path)),
        };
        let mut world = World::new();
        world.insert_resource(open("assets/maps/a.level.ron"));
        let mut state = LevelStorageUiState::default();
        assert_eq!(
            cached_open_level_mode(&world, &mut state),
            Some(LevelStorageMode::File)
        );

        state.notice = Some((false, "converted".into()));
        world.insert_resource(open("assets/maps/b.level.ron"));
        bump_storage_revision(&mut world);
        cached_open_level_mode(&world, &mut state);
        assert_eq!(
            state.notice,
            Some((false, "converted".into())),
            "a conversion moves the open level and bumps the revision together; its notice stays"
        );

        state.notice = Some((true, "refused".into()));
        state.pending_dirty_mode = Some(LevelStorageMode::DirGuid);
        world.insert_resource(open("assets/maps/c.level.ron"));
        cached_open_level_mode(&world, &mut state);
        assert_eq!(
            state.notice, None,
            "a notice about another level must not carry over"
        );
        assert_eq!(state.pending_dirty_mode, None);
    }
}
