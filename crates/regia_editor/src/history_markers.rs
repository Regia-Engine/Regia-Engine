// SPDX-License-Identifier: MPL-2.0
//! Project-wide named history markers (`.regia/history/markers.ron`, spec 146 § 2.5–2.6,
//! ADR-16448).
//!
//! A marker captures `marker` versions of every open level (host and beside-host) and every dirty
//! or open asset document in `.regia/history/`, together with the current undo entry id, author
//! and timestamp. Restoring a marker requires owner authority (never a hosted caller or
//! co-editing guest) and explicit confirmation (`confirm: true`), keeps each document's unsaved
//! edits as a `before_restore` version, and applies every restored document inside one undo
//! transaction so one Undo brings all of them back.

#![cfg_attr(
    not(test),
    deny(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::todo,
        clippy::unimplemented,
        clippy::unreachable
    )
)]

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use regia_agent::protocol::{INVALID_PARAMS, NOT_FOUND, PERMISSION_DENIED, RpcError, UNSUPPORTED};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ecs::prelude::*;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::atomic_write::write_atomic;
use crate::command::{HistoryError, UndoStack};
use crate::history_author::{HistoryAuthor, HistoryAuthorKind, now_unix_ms};
use crate::version_history::{self, HistoryPolicy, VERSION_EXTENSION, VersionTarget};
use crate::viewport_agent::Handler;

/// Current version of `.regia/history/markers.ron`.
pub const HISTORY_MARKERS_FORMAT_VERSION: u32 = 1;
/// File name inside `.regia/history/`.
pub const MARKERS_FILE: &str = "markers.ron";
/// Maximum byte length of a marker name.
pub const MAX_MARKER_NAME_BYTES: usize = 64;
/// Maximum byte length of an optional marker note.
pub const MAX_MARKER_NOTE_BYTES: usize = 512;
/// Maximum markers stored per project.
pub const MAX_MARKERS: usize = 512;
/// Maximum byte size of `markers.ron` accepted on load.
const MAX_MARKERS_FILE_BYTES: u64 = 4 * 1024 * 1024;
/// Preference key controlling automatic marker creation on hosted plan approval.
pub const PREF_MARK_BEFORE_PLAN: &str = "agents.mark_before_plan";

static NEXT_MARKER_SEQ: AtomicU64 = AtomicU64::new(1);

/// Path to `<project>/.regia/history/markers.ron`.
#[must_use]
pub fn markers_path(project_root: &Path) -> PathBuf {
    version_history::history_dir(project_root).join(MARKERS_FILE)
}

/// One named project history marker stored in `.regia/history/markers.ron`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MarkerRecord {
    /// Stable project-local marker identifier.
    pub id: String,
    /// User-chosen display name (1–64 bytes, no control characters; duplicates allowed).
    pub name: String,
    /// Optional human or agent note (up to 512 bytes).
    #[serde(default)]
    pub note: Option<String>,
    /// Creation time, UTC Unix milliseconds.
    pub utc_unix_ms: u64,
    /// Top applied undo entry id at mark time, when the stack was non-empty.
    #[serde(default)]
    pub undo_entry: Option<u64>,
    /// Who created this marker.
    pub author: HistoryAuthor,
    /// Relative paths under `.regia/history/` (`<target_id>/<stem>.version`) captured by this
    /// marker.
    #[serde(default)]
    pub versions: Vec<String>,
}

/// Version 1 of `.regia/history/markers.ron`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MarkersFileV1 {
    /// Format version (`1`). Also accepts `version` as an alias when reading.
    #[serde(default = "crate::editor_prefs::version_missing", alias = "version")]
    pub format_version: u32,
    /// Recorded markers, chronological by creation.
    #[serde(default)]
    pub markers: Vec<MarkerRecord>,
}

/// Why parsing `.regia/history/markers.ron` failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum MarkersParseError {
    /// Syntax or deserialization error.
    #[error("cannot parse history markers: {0}")]
    Syntax(String),
    /// Missing or zero version field.
    #[error("history-markers file is missing version (expected version {HISTORY_MARKERS_FORMAT_VERSION})")]
    MissingVersion,
    /// A version newer (or other) than [`HISTORY_MARKERS_FORMAT_VERSION`].
    #[error(
        "unsupported history-markers version {0} (this editor supports version {HISTORY_MARKERS_FORMAT_VERSION})"
    )]
    UnsupportedVersion(u32),
    /// A record contained an invalid id, name, note, or version path.
    #[error("invalid history-markers record: {0}")]
    InvalidRecord(String),
}

/// Serde shape fingerprint of `.regia/history/markers.ron` for `cargo xtask check-formats`.
#[must_use]
pub fn history_markers_schema_fingerprint() -> String {
    regia_core::schema::join_field_lists(&[
        regia_core::schema::serde_field_names::<MarkersFileV1>(),
        regia_core::schema::serde_field_names::<MarkerRecord>(),
        regia_core::schema::serde_field_names::<HistoryAuthor>(),
        regia_core::schema::serde_variant_names::<HistoryAuthorKind>(),
    ])
}

/// Migration source versions (`[]`: version 1 is the first version).
#[must_use]
pub fn history_markers_migration_sources() -> Vec<u32> {
    Vec::new()
}

/// Validates a marker name: 1–64 bytes, non-blank, no control characters.
pub fn validate_name(name: &str) -> Result<(), String> {
    if name.is_empty() || name.len() > MAX_MARKER_NAME_BYTES {
        return Err(format!("marker name must be 1..={MAX_MARKER_NAME_BYTES} bytes"));
    }
    if name.trim().is_empty() {
        return Err("marker name must not be blank".to_string());
    }
    if name.chars().any(char::is_control) {
        return Err("marker name must not contain control characters".to_string());
    }
    Ok(())
}

fn validate_note(note: &str) -> Result<(), String> {
    if note.len() > MAX_MARKER_NOTE_BYTES {
        return Err(format!(
            "marker note must be at most {MAX_MARKER_NOTE_BYTES} bytes"
        ));
    }
    if note.chars().any(|c| c.is_control() && c != '\n' && c != '\t') {
        return Err("marker note contains control characters".to_string());
    }
    Ok(())
}

/// Validates a relative version path under `.regia/history/`: `<16 lowercase hex>/<stem>.version`.
#[must_use]
pub fn is_valid_version_rel_path(path: &str) -> bool {
    if path.is_empty() || path.len() > 256 || path.contains('\0') || path.contains('\\') {
        return false;
    }
    let Some(id) = path.strip_suffix(&format!(".{VERSION_EXTENSION}")) else {
        return false;
    };
    let Some((target_id, stem)) = id.split_once('/') else {
        return false;
    };
    if target_id.len() != 16 || !target_id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return false;
    }
    if stem.is_empty() || stem.contains('/') || stem.contains("..") {
        return false;
    }
    let mut parts = stem.splitn(3, '-');
    let (Some(ms), Some(seq), Some(source)) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    !ms.is_empty()
        && ms.bytes().all(|b| b.is_ascii_digit())
        && !seq.is_empty()
        && seq.bytes().all(|b| b.is_ascii_digit())
        && !source.is_empty()
        && source.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// Parses and validates `.regia/history/markers.ron` text.
///
/// # Errors
///
/// Returns [`MarkersParseError`] on syntax errors, missing or unsupported versions, or invalid
/// marker fields.
pub fn parse_markers_text(text: &str) -> Result<MarkersFileV1, MarkersParseError> {
    let file: MarkersFileV1 = ron::from_str(text).map_err(|e| MarkersParseError::Syntax(e.to_string()))?;
    if file.format_version == 0 {
        return Err(MarkersParseError::MissingVersion);
    }
    if file.format_version != HISTORY_MARKERS_FORMAT_VERSION {
        return Err(MarkersParseError::UnsupportedVersion(file.format_version));
    }
    if file.markers.len() > MAX_MARKERS {
        return Err(MarkersParseError::InvalidRecord(format!(
            "at most {MAX_MARKERS} markers are allowed"
        )));
    }
    let mut seen_ids = BTreeSet::new();
    for marker in &file.markers {
        if marker.id.is_empty()
            || marker.id.len() > 64
            || marker.id.chars().any(char::is_control)
            || !seen_ids.insert(marker.id.as_str())
        {
            return Err(MarkersParseError::InvalidRecord(format!(
                "invalid or duplicate marker id `{}`",
                marker.id
            )));
        }
        validate_name(&marker.name).map_err(MarkersParseError::InvalidRecord)?;
        if let Some(note) = &marker.note {
            validate_note(note).map_err(MarkersParseError::InvalidRecord)?;
        }
        for path in &marker.versions {
            if !is_valid_version_rel_path(path) {
                return Err(MarkersParseError::InvalidRecord(format!(
                    "invalid version path `{path}`"
                )));
            }
        }
    }
    Ok(file)
}

/// Encodes `file` as canonical pretty RON.
///
/// # Errors
///
/// Serialization error.
pub fn markers_to_text(file: &MarkersFileV1) -> Result<String, String> {
    ron::ser::to_string_pretty(file, regia_core::ron_pretty())
        .map_err(|e| format!("cannot encode history markers: {e}"))
}

/// Result of reading a project's `.regia/history/markers.ron`.
#[derive(Debug, Clone, Default)]
pub struct LoadedMarkers {
    /// Loaded markers (empty when missing or skipped).
    pub markers: Vec<MarkerRecord>,
    /// Set when the file on disk has an unknown/newer version and was skipped with a warning.
    pub skipped_newer_version: Option<u32>,
    /// Non-version read or parse error, if any.
    pub read_error: Option<String>,
}

/// Loads `.regia/history/markers.ron` for `project_root`. An unknown version is skipped with a
/// warning and reported in [`LoadedMarkers::skipped_newer_version`] without modifying the file.
#[must_use]
pub fn load_markers(project_root: &Path) -> LoadedMarkers {
    let path = markers_path(project_root);
    let meta = match std::fs::symlink_metadata(&path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return LoadedMarkers::default(),
        Err(err) => {
            tracing::warn!(target: "regia_editor", "history markers: {}: {err}", path.display());
            return LoadedMarkers {
                read_error: Some(err.to_string()),
                ..Default::default()
            };
        }
    };
    if !meta.is_file() || meta.len() > MAX_MARKERS_FILE_BYTES {
        let msg = "history markers file is not a regular file within the size limit".to_string();
        tracing::warn!(target: "regia_editor", "history markers: {}: {msg}", path.display());
        return LoadedMarkers {
            read_error: Some(msg),
            ..Default::default()
        };
    }
    let text = match regia_agent::confined_fs::read_to_string(&path) {
        Ok(text) => text,
        Err(err) => {
            tracing::warn!(target: "regia_editor", "history markers: {}: {err}", path.display());
            return LoadedMarkers {
                read_error: Some(err.to_string()),
                ..Default::default()
            };
        }
    };
    match parse_markers_text(&text) {
        Ok(file) => LoadedMarkers {
            markers: file.markers,
            skipped_newer_version: None,
            read_error: None,
        },
        Err(MarkersParseError::UnsupportedVersion(version)) => {
            tracing::warn!(
                target: "regia_editor",
                version,
                "skipping .regia/history/markers.ron: unsupported version {version} (editor supports v{HISTORY_MARKERS_FORMAT_VERSION})"
            );
            LoadedMarkers {
                markers: Vec::new(),
                skipped_newer_version: Some(version),
                read_error: None,
            }
        }
        Err(err) => {
            tracing::warn!(target: "regia_editor", "history markers: {}: {err}", path.display());
            LoadedMarkers {
                markers: Vec::new(),
                skipped_newer_version: None,
                read_error: Some(err.to_string()),
            }
        }
    }
}

fn save_markers(project_root: &Path, markers: &[MarkerRecord]) -> Result<(), String> {
    let file = MarkersFileV1 {
        format_version: HISTORY_MARKERS_FORMAT_VERSION,
        markers: markers.to_vec(),
    };
    let text = markers_to_text(&file)?;
    write_atomic(&markers_path(project_root), text.as_bytes())
}

/// Checks whether a marker's referenced version files are all still present on disk.
#[must_use]
pub fn is_incomplete(project_root: &Path, marker: &MarkerRecord) -> bool {
    let history = version_history::history_dir(project_root);
    marker.versions.iter().any(|rel| !history.join(rel).is_file())
}

fn version_id_of_rel(rel: &str) -> Option<&str> {
    rel.strip_suffix(&format!(".{VERSION_EXTENSION}"))
}

fn marker_error(code: &str, message: impl Into<String>) -> RpcError {
    RpcError::new(
        INVALID_PARAMS,
        code,
        message,
        "See book/agents/history-markers.md",
    )
}

fn marker_not_found(id: &str) -> RpcError {
    RpcError::new(
        NOT_FOUND,
        "marker_not_found",
        format!("No history marker `{id}`"),
        "List markers with editor.history_markers { action: \"list\" }",
    )
}

fn owner_only(message: &str) -> RpcError {
    RpcError::new(
        PERMISSION_DENIED,
        "session_owner_only",
        message,
        "Only the local editor owner may rename, delete, or restore history markers",
    )
}

fn no_project() -> RpcError {
    RpcError::new(
        UNSUPPORTED,
        "no_project",
        "no project is open",
        "open a project first (editor.open_project)",
    )
}

/// Collects every currently open level (host + beside-host extra levels) as `(level_id, path)`.
fn open_levels(world: &mut World) -> Vec<(regia_scene::prelude::LevelId, Option<PathBuf>)> {
    crate::level_io::sync_open_levels(world);
    let mut out = Vec::new();
    if let Some(host) = world.get_resource::<crate::level_io::OpenLevel>().cloned() {
        out.push((host.id, host.path));
    }
    if let Some(extra) = world.get_resource::<crate::level_io::OpenLevels>() {
        for (id, path) in &extra.extra {
            if !out.iter().any(|(existing, _)| existing == id) {
                out.push((*id, Some(path.clone())));
            }
        }
    }
    out
}

/// Collects snapshots of every dirty document across all registered autosave providers plus every
/// open (clean or dirty) material graph tab and inline asset document, deduplicated by document id.
fn collect_open_and_dirty_docs(world: &mut World) -> Vec<crate::doc_autosave::DocSnapshot> {
    crate::doc_autosave::install(world);
    crate::doc_autosave::prepare_snapshots(world);
    let mut seen = BTreeSet::new();
    let mut snapshots = Vec::new();
    for snap in crate::doc_autosave::take_snapshots(world) {
        if seen.insert(snap.key.id()) {
            snapshots.push(snap);
        }
    }
    for snap in crate::matgraph_editor::autosave::snapshot_all_open(world) {
        if seen.insert(snap.key.id()) {
            snapshots.push(snap);
        }
    }
    for snap in crate::inspector::inline_asset::snapshot_all_open(world) {
        if seen.insert(snap.key.id()) {
            snapshots.push(snap);
        }
    }
    snapshots
}

fn current_author(world: &World) -> HistoryAuthor {
    if let Some(author) = world
        .get_resource::<UndoStack>()
        .and_then(|stack| stack.active_author().cloned())
    {
        return author;
    }
    if world
        .get_resource::<UndoStack>()
        .is_some_and(UndoStack::agent_request)
        || crate::agent_turns::is_hosted_or_scoped_caller(world)
    {
        return crate::agent_turns::resolve_request_author(world);
    }
    HistoryAuthor::user()
}

/// Creates a named history marker capturing every open level and every dirty or open asset
/// document.
///
/// # Errors
///
/// Returns an [`RpcError`] when no project is open, `name`/`note` is invalid, `markers.ron`
/// belongs to a newer editor version, or a document snapshot cannot be written.
pub fn create_marker(world: &mut World, name: &str, note: Option<String>) -> Result<MarkerRecord, RpcError> {
    validate_name(name).map_err(|msg| marker_error("marker_bad_name", msg))?;
    if let Some(note) = &note {
        validate_note(note).map_err(|msg| marker_error("marker_bad_name", msg))?;
    }
    let root = crate::matgraph_editor::project_root(world).ok_or_else(no_project)?;
    let loaded = load_markers(&root);
    if let Some(version) = loaded.skipped_newer_version {
        return Err(marker_error(
            "marker_version_unsupported",
            format!(
                ".regia/history/markers.ron is version {version}; this editor supports version {HISTORY_MARKERS_FORMAT_VERSION} and will not overwrite it"
            ),
        ));
    }
    let policy = HistoryPolicy::of_world(world);
    let mut versions: Vec<String> = Vec::new();
    for (level_id, path) in open_levels(world) {
        crate::level_io::adopt_runtime_spawns(world, level_id);
        let mut level = crate::level_io::snapshot_saved_level(world, level_id)
            .map_err(|e| RpcError::internal(format!("cannot snapshot open level: {e}")))?;
        crate::level_io::keep_layer_binding(world, level_id, &mut level.scene);
        let ron = level
            .to_ron_string()
            .map_err(|e| RpcError::internal(format!("cannot encode open level: {e}")))?;
        let target = VersionTarget::level(&root, path.as_deref());
        let recorded = version_history::record_marker_version(&root, &target, ron.as_bytes(), &policy)
            .map_err(RpcError::internal)?;
        versions.push(format!("{}.{VERSION_EXTENSION}", recorded.id));
    }
    for snap in collect_open_and_dirty_docs(world) {
        let target = VersionTarget::doc(&root, &snap.key);
        let recorded = version_history::record_marker_version(&root, &target, &snap.bytes, &policy)
            .map_err(RpcError::internal)?;
        versions.push(format!("{}.{VERSION_EXTENSION}", recorded.id));
    }
    let ms = now_unix_ms();
    let seq = NEXT_MARKER_SEQ.fetch_add(1, Ordering::Relaxed);
    let id = format!("m-{ms}-{seq}");
    let undo_entry = world
        .get_resource::<UndoStack>()
        .and_then(UndoStack::top_entry_id);
    let author = current_author(world);
    let record = MarkerRecord {
        id,
        name: name.to_string(),
        note,
        utc_unix_ms: ms,
        undo_entry,
        author,
        versions,
    };
    let mut markers = loaded.markers;
    markers.push(record.clone());
    while markers.len() > MAX_MARKERS {
        markers.remove(0);
    }
    save_markers(&root, &markers).map_err(RpcError::internal)?;
    Ok(record)
}

/// Automatically creates a history marker before approving a hosted agent's plan when
/// `agents.mark_before_plan` (default `true`) is enabled. Best-effort: logs on failure and never
/// blocks plan approval.
pub(crate) fn maybe_mark_before_plan(world: &mut World, first_step: &str) {
    let enabled = world
        .get_resource::<crate::editor_prefs::EditorPreferences>()
        .is_none_or(|prefs| prefs.bool(PREF_MARK_BEFORE_PLAN));
    if !enabled || crate::matgraph_editor::project_root(world).is_none() {
        return;
    }
    let cleaned: String = first_step.chars().filter(|c| !c.is_control()).collect();
    let trimmed = cleaned.trim();
    let name = if trimmed.is_empty() {
        "Before plan".to_string()
    } else if trimmed.len() <= MAX_MARKER_NAME_BYTES {
        trimmed.to_string()
    } else {
        let mut end = MAX_MARKER_NAME_BYTES;
        while end > 0 && !trimmed.is_char_boundary(end) {
            end -= 1;
        }
        let slice = trimmed[..end].trim();
        if slice.is_empty() {
            "Before plan".to_string()
        } else {
            slice.to_string()
        }
    };
    if let Err(err) = create_marker(
        world,
        &name,
        Some("Automatic marker before plan approval".to_string()),
    ) {
        tracing::warn!(target: "regia_editor", "auto marker before plan failed: {}", err.message);
    }
}

fn marker_json(project_root: &Path, marker: &MarkerRecord) -> Value {
    json!({
        "id": marker.id,
        "name": marker.name,
        "note": marker.note,
        "utc_unix_ms": marker.utc_unix_ms,
        "undo_entry": marker.undo_entry,
        "author": marker.author,
        "versions": marker.versions,
        "incomplete": is_incomplete(project_root, marker),
    })
}

fn require_edit_permission(world: &World) -> Result<(), RpcError> {
    if let Some(perms) = world.get_resource::<regia_agent::AgentPermissions>()
        && !perms.allows(Permission::EditScene)
    {
        return Err(perms.denied_error(Permission::EditScene));
    }
    Ok(())
}

/// `editor.history_mark { name, note? }`.
fn editor_history_mark(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| marker_error("marker_bad_name", "`name` (1..=64 bytes) is required"))?;
    let note = match params.get("note") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => return Err(RpcError::wrong_type("note", "a string")),
    };
    let record = create_marker(world, name, note)?;
    Ok(json!({
        "id": record.id,
        "name": record.name,
        "note": record.note,
        "utc_unix_ms": record.utc_unix_ms,
        "undo_entry": record.undo_entry,
        "author": record.author,
        "versions": record.versions,
        "documents": record.versions.len(),
    }))
}

/// `editor.history_markers { action: "list" | "rename" | "delete" | "restore", marker?, name?, confirm? }`.
pub fn editor_history_markers(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let action = params.get("action").and_then(Value::as_str).unwrap_or("list");
    let root = crate::matgraph_editor::project_root(world).ok_or_else(no_project)?;
    let git_available = root.join(".git").exists();
    match action {
        "list" => {
            let loaded = load_markers(&root);
            let mut markers = loaded.markers;
            markers.sort_by(|a, b| b.utc_unix_ms.cmp(&a.utc_unix_ms).then_with(|| b.id.cmp(&a.id)));
            let rows: Vec<Value> = markers.iter().map(|m| marker_json(&root, m)).collect();
            Ok(json!({
                "markers": rows,
                "skipped_newer_version": loaded.skipped_newer_version,
                "read_error": loaded.read_error,
                "git_available": git_available,
            }))
        }
        "rename" => {
            if crate::agent_turns::is_hosted_or_scoped_caller(world) {
                return Err(owner_only("Hosted callers cannot rename history markers"));
            }
            require_edit_permission(world)?;
            let marker_id = params
                .get("marker")
                .and_then(Value::as_str)
                .ok_or_else(|| marker_not_found(""))?;
            let new_name = params
                .get("name")
                .and_then(Value::as_str)
                .ok_or_else(|| marker_error("marker_bad_name", "`name` (1..=64 bytes) is required"))?;
            validate_name(new_name).map_err(|msg| marker_error("marker_bad_name", msg))?;
            let mut loaded = load_markers(&root);
            if let Some(version) = loaded.skipped_newer_version {
                return Err(marker_error(
                    "marker_version_unsupported",
                    format!("markers.ron is version {version} and cannot be modified"),
                ));
            }
            let Some(marker) = loaded.markers.iter_mut().find(|m| m.id == marker_id) else {
                return Err(marker_not_found(marker_id));
            };
            marker.name = new_name.to_string();
            let updated = marker.clone();
            save_markers(&root, &loaded.markers).map_err(RpcError::internal)?;
            Ok(marker_json(&root, &updated))
        }
        "delete" => {
            if crate::agent_turns::is_hosted_or_scoped_caller(world) {
                return Err(owner_only("Hosted callers cannot delete history markers"));
            }
            require_edit_permission(world)?;
            let marker_id = params
                .get("marker")
                .and_then(Value::as_str)
                .ok_or_else(|| marker_not_found(""))?;
            let mut loaded = load_markers(&root);
            if let Some(version) = loaded.skipped_newer_version {
                return Err(marker_error(
                    "marker_version_unsupported",
                    format!("markers.ron is version {version} and cannot be modified"),
                ));
            }
            let Some(pos) = loaded.markers.iter().position(|m| m.id == marker_id) else {
                return Err(marker_not_found(marker_id));
            };
            let removed = loaded.markers.remove(pos);
            save_markers(&root, &loaded.markers).map_err(RpcError::internal)?;
            let still_referenced: BTreeSet<&str> = loaded
                .markers
                .iter()
                .flat_map(|m| m.versions.iter().map(String::as_str))
                .collect();
            let mut removed_versions = 0usize;
            for rel in &removed.versions {
                if !still_referenced.contains(rel.as_str())
                    && version_history::remove_version_rel_path(&root, rel)
                {
                    removed_versions += 1;
                }
            }
            Ok(json!({
                "deleted": removed.id,
                "name": removed.name,
                "removed_versions": removed_versions,
            }))
        }
        "restore" => {
            if crate::agent_turns::is_hosted_or_scoped_caller(world) {
                return Err(owner_only("Hosted callers cannot restore history markers"));
            }
            if crate::collab::is_coedit_guest(world) {
                return Err(owner_only(
                    "Only the co-editing host may restore a history marker",
                ));
            }
            require_edit_permission(world)?;
            let confirm = params.get("confirm").and_then(Value::as_bool).unwrap_or(false);
            if !confirm {
                return Err(marker_error(
                    "marker_confirm_required",
                    "Restoring a marker replaces several open documents; pass confirm: true to proceed",
                ));
            }
            let marker_id = params
                .get("marker")
                .and_then(Value::as_str)
                .ok_or_else(|| marker_not_found(""))?;
            let loaded = load_markers(&root);
            let Some(marker) = loaded.markers.into_iter().find(|m| m.id == marker_id) else {
                return Err(marker_not_found(marker_id));
            };
            restore_marker(world, &root, &marker, git_available)
        }
        _ => Err(marker_error(
            "marker_bad_action",
            "action must be list, rename, delete, or restore",
        )),
    }
}

fn restore_marker(
    world: &mut World,
    root: &Path,
    marker: &MarkerRecord,
    git_available: bool,
) -> Result<Value, RpcError> {
    if world
        .get_resource::<UndoStack>()
        .is_some_and(|stack| stack.transaction_label().is_some())
    {
        return Err(crate::undo_agent::history_error(HistoryError::Active));
    }
    let mut versions = Vec::with_capacity(marker.versions.len());
    for rel in &marker.versions {
        let Some(id) = version_id_of_rel(rel) else {
            return Err(marker_error(
                "marker_incomplete",
                format!("Marker `{}` references an invalid version `{rel}`", marker.id),
            ));
        };
        let Some(version) = version_history::find(root, id) else {
            return Err(marker_error(
                "marker_incomplete",
                format!(
                    "Marker `{}` is incomplete: version `{rel}` was pruned or removed",
                    marker.id
                ),
            ));
        };
        versions.push(version);
    }
    let marker_targets: BTreeSet<String> = versions.iter().map(|v| v.target.id()).collect();
    let mut not_in_marker: Vec<String> = Vec::new();
    for (_, path) in open_levels(world) {
        let target = VersionTarget::level(root, path.as_deref());
        if !marker_targets.contains(&target.id()) {
            not_in_marker.push(target.original.unwrap_or(target.label));
        }
    }
    for snap in collect_open_and_dirty_docs(world) {
        let target = VersionTarget::doc(root, &snap.key);
        if !marker_targets.contains(&target.id()) {
            not_in_marker.push(target.original.unwrap_or(target.label));
        }
    }
    not_in_marker.sort();
    not_in_marker.dedup();

    let label = format!("Restore marker \"{}\"", marker.name);
    crate::procgen::undo::drain(world);
    world
        .get_resource_or_insert_with(UndoStack::new)
        .transaction_begin(label.clone())
        .map_err(crate::undo_agent::history_error)?;

    let mut restored_docs = Vec::with_capacity(versions.len());
    for version in &versions {
        match version_history::restore_in_transaction(world, root, version) {
            Ok(outcome) => {
                restored_docs.push(json!({
                    "id": outcome.version.id,
                    "kind": outcome.version.target.kind,
                    "original": outcome.version.target.original,
                    "label": outcome.version.target.label,
                    "kept": outcome.kept,
                }));
            }
            Err(err) => {
                let mut stack = world.remove_resource::<UndoStack>().unwrap_or_default();
                let _ = stack.transaction_abort(world);
                world.insert_resource(stack);
                return Err(marker_error(err.code, err.message));
            }
        }
    }

    crate::procgen::undo::drain(world);
    world
        .get_resource_or_insert_with(UndoStack::new)
        .transaction_commit()
        .map_err(crate::undo_agent::history_error)?;

    Ok(json!({
        "restored": marker.id,
        "name": marker.name,
        "undo": label,
        "documents_restored": restored_docs,
        "not_in_marker": not_in_marker,
        "outside_history": true,
        "git_available": git_available,
        "vcs_hint": git_available.then_some("editor.vcs_*"),
    }))
}

/// Registers `editor.history_mark` and `editor.history_markers`.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![
        (
            MethodSchema {
                name: "editor.history_mark",
                tool: "history_mark",
                description: "Create a named project history marker in .regia/history/markers.ron, capturing marker versions of every open level and every dirty or open asset document plus the current undo entry id.",
                params: &[
                    ParamSchema {
                        name: "name",
                        kind: "string",
                        required: true,
                        description: "Marker name (1..=64 bytes, no control characters; duplicate names are allowed).",
                    },
                    ParamSchema {
                        name: "note",
                        kind: "string",
                        required: false,
                        description: "Optional note describing the point (up to 512 bytes).",
                    },
                ],
                result: "{ id, name, note, utc_unix_ms, undo_entry, author, versions, documents }",
                mutating: true,
                permission: Permission::EditScene,
            },
            editor_history_mark as Handler,
        ),
        (
            MethodSchema {
                name: "editor.history_markers",
                tool: "history_markers",
                description: "List, rename, delete, or restore named project history markers. list is read-only; rename, delete and restore are owner-only (and host-only in co-editing); restore requires confirm: true and restores every marker document in one undo transaction.",
                params: &[
                    ParamSchema {
                        name: "action",
                        kind: "string",
                        required: false,
                        description: "\"list\" (default), \"rename\", \"delete\", or \"restore\".",
                    },
                    ParamSchema {
                        name: "marker",
                        kind: "string",
                        required: false,
                        description: "Marker id for rename, delete, or restore.",
                    },
                    ParamSchema {
                        name: "name",
                        kind: "string",
                        required: false,
                        description: "New marker name for rename (1..=64 bytes).",
                    },
                    ParamSchema {
                        name: "confirm",
                        kind: "boolean",
                        required: false,
                        description: "Required (true) for restore because it replaces several open documents.",
                    },
                ],
                result: "{ markers: [{ id, name, note, utc_unix_ms, undo_entry, author, versions, incomplete }], skipped_newer_version, read_error, git_available } for list; { restored, name, undo, documents_restored, not_in_marker, outside_history, git_available, vcs_hint } for restore",
                mutating: true,
                permission: Permission::Read,
            },
            editor_history_markers as Handler,
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::editor_prefs::EditorPreferences;
    use crate::selection::Selection;
    use regia_agent::protocol::{Request, Response};
    use regia_agent::scope::{ToolScope, ToolTokens};
    use regia_app::prelude::*;
    use regia_scene::prelude::{Level, LevelId, LevelLibrary, LoadMode, SceneFile};

    struct MarkerHarness {
        app: App,
        root: PathBuf,
    }

    impl MarkerHarness {
        fn new(label: &str) -> Self {
            let root = regia_test_utils::unique_drive_project(label);
            std::fs::create_dir_all(root.join("assets/levels")).expect("levels dir");
            std::fs::create_dir_all(root.join("assets/materials")).expect("materials dir");
            let mut app = App::new();
            app.add_plugins(MinimalPlugins);
            app.init_resource::<Selection>();
            app.insert_resource(crate::agent_ext::EditorProject {
                root: Some(root.clone()),
            });
            app.insert_resource(regia_agent::AgentSettings {
                project_dir: Some(root.clone()),
            });
            app.insert_resource(EditorPreferences::default());
            app.add_plugins(regia_scene::ScenePlugin);
            app.add_plugins(regia_agent::AgentPlugin);
            app.finish_plugins();
            app.update();
            let mut permissions = regia_agent::AgentPermissions::default();
            permissions.config.permissions.insert("edit_scene".into());
            permissions.config.permissions.insert("assets".into());
            permissions.config.permissions.insert("tools".into());
            permissions.config.rate_limit_per_second = 10_000;
            app.insert_resource(permissions);
            crate::agent_ext::install(app.world_mut());
            let host_path = root.join("assets/levels/main.level.ron");
            let open = crate::level_io::new_level(app.world_mut());
            let open = crate::level_io::OpenLevel {
                id: open.id,
                path: Some(host_path),
            };
            app.world_mut().insert_resource(open);
            Self { app, root }
        }

        fn call(&mut self, method: &str, params: Value) -> Response {
            let (tx, rx) = crossbeam_channel::bounded(1);
            let (reply, answer) = crossbeam_channel::bounded(1);
            tx.send(regia_agent::server::Inbound {
                request: Request {
                    jsonrpc: "2.0".into(),
                    id: Some(json!(1)),
                    method: method.into(),
                    params,
                },
                reply,
            })
            .expect("send");
            self.app.world_mut().insert_resource(regia_agent::AgentInbox(rx));
            self.app.update();
            answer.recv().expect("response")
        }

        fn call_ok(&mut self, method: &str, params: Value) -> Value {
            let resp = self.call(method, params);
            assert!(resp.error.is_none(), "{method} failed: {:?}", resp.error);
            resp.result.expect("result")
        }

        fn snapshot_level_ron(&mut self, id: LevelId) -> String {
            crate::level_io::adopt_runtime_spawns(self.app.world_mut(), id);
            let mut level =
                crate::level_io::snapshot_saved_level(self.app.world_mut(), id).expect("snapshot level");
            crate::level_io::keep_layer_binding(self.app.world_mut(), id, &mut level.scene);
            level.to_ron_string().expect("encode level")
        }
    }

    impl Drop for MarkerHarness {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn mark_edit_two_levels_and_material_restore_and_single_undo() {
        let mut h = MarkerHarness::new("markers-multi-doc");
        let host_id = h.app.world().resource::<crate::level_io::OpenLevel>().id;

        // Open a second level additively beside the host.
        let extra_path = h.root.join("assets/levels/courtyard.level.ron");
        let extra_id = LevelId(regia_core::id::Guid::new_random());
        let extra_level = Level::from_scene_file(extra_id, SceneFile::new());
        h.app
            .world_mut()
            .get_resource_or_insert_with(LevelLibrary::new)
            .insert(extra_level);
        regia_scene::level::open_level(h.app.world_mut(), extra_id, LoadMode::Additive)
            .expect("open extra level");
        h.app
            .world_mut()
            .get_resource_or_insert_with(crate::level_io::OpenLevels::default)
            .extra
            .push((extra_id, extra_path.clone()));

        // Seed an entity in host level and an entity in extra level.
        h.call_ok(
            "editor.spawn",
            json!({"name": "HostLamp", "translation": [1.0, 2.0, 3.0]}),
        );
        h.app
            .world_mut()
            .resource_mut::<crate::level_io::OpenLevels>()
            .active = Some(extra_id);
        h.call_ok(
            "editor.spawn",
            json!({"name": "YardStatue", "translation": [4.0, 0.0, 0.0]}),
        );
        h.app
            .world_mut()
            .resource_mut::<crate::level_io::OpenLevels>()
            .active = None;

        // Open a material asset inline (`.material.ron`).
        let mat_path = h.root.join("assets/materials/stone.material.ron");
        let mat_initial = regia_asset::MaterialAssetRon::default_standard();
        let mat_initial_text =
            ron::ser::to_string_pretty(&mat_initial, regia_core::ron_pretty()).expect("ron");
        std::fs::write(&mat_path, &mat_initial_text).expect("write material");
        h.call_ok(
            "editor.inspect_asset_inline",
            json!({"path": "assets/materials/stone.material.ron"}),
        );

        // Capture baseline states before creating marker.
        let host_at_mark = h.snapshot_level_ron(host_id);
        let extra_at_mark = h.snapshot_level_ron(extra_id);
        let mat_at_mark = crate::inspector::inline_asset::snapshot_all_open(h.app.world())
            .into_iter()
            .next()
            .expect("open material")
            .bytes;

        let marked = h.call_ok(
            "editor.history_mark",
            json!({"name": "Before big edit", "note": "Two levels + material"}),
        );
        let marker_id = marked["id"].as_str().expect("id").to_string();
        assert_eq!(marked["documents"], 3, "two levels and one material");

        // Edit host level, extra level, and material.
        h.call_ok("editor.spawn", json!({"name": "HostExtra"}));
        h.app
            .world_mut()
            .resource_mut::<crate::level_io::OpenLevels>()
            .active = Some(extra_id);
        h.call_ok("editor.spawn", json!({"name": "YardExtra"}));
        h.app
            .world_mut()
            .resource_mut::<crate::level_io::OpenLevels>()
            .active = None;
        h.call_ok(
            "editor.asset_inline_set",
            json!({
                "path": "assets/materials/stone.material.ron",
                "field": "base.roughness",
                "value": 0.91
            }),
        );

        let host_edited = h.snapshot_level_ron(host_id);
        let extra_edited = h.snapshot_level_ron(extra_id);
        let mat_edited = crate::inspector::inline_asset::snapshot_all_open(h.app.world())
            .into_iter()
            .next()
            .expect("edited material")
            .bytes;
        assert_ne!(host_edited, host_at_mark);
        assert_ne!(extra_edited, extra_at_mark);
        assert_ne!(mat_edited, mat_at_mark);

        // Restore without confirm fails with marker_confirm_required.
        let unconfirmed = h.call(
            "editor.history_markers",
            json!({"action": "restore", "marker": marker_id}),
        );
        assert_eq!(
            unconfirmed.error.expect("must refuse").data.expect("data")["code"],
            "marker_confirm_required"
        );

        // Restore with confirm: true restores all three byte-equally in ONE undo entry.
        let undo_depth_before = h.app.world().resource::<UndoStack>().undo_depth();
        let restored = h.call_ok(
            "editor.history_markers",
            json!({"action": "restore", "marker": marker_id, "confirm": true}),
        );
        assert_eq!(restored["restored"], marker_id);
        assert_eq!(restored["outside_history"], true);
        assert_eq!(
            h.app.world().resource::<UndoStack>().undo_depth(),
            undo_depth_before + 1,
            "marker restore is exactly one undo entry"
        );
        assert_eq!(h.snapshot_level_ron(host_id), host_at_mark);
        assert_eq!(h.snapshot_level_ron(extra_id), extra_at_mark);
        assert_eq!(
            crate::inspector::inline_asset::snapshot_all_open(h.app.world())[0].bytes,
            mat_at_mark
        );

        // One Undo returns all three documents to the pre-restore state!
        h.call_ok("editor.undo", json!({}));
        assert_eq!(h.snapshot_level_ron(host_id), host_edited);
        assert_eq!(h.snapshot_level_ron(extra_id), extra_edited);
        assert_eq!(
            crate::inspector::inline_asset::snapshot_all_open(h.app.world())[0].bytes,
            mat_edited
        );
    }

    #[test]
    fn hosted_caller_can_mark_and_list_but_cannot_delete_rename_or_restore() {
        let mut h = MarkerHarness::new("markers-permissions");
        let tokens = ToolTokens::default();
        let (_, scope) = tokens.issue(ToolScope::new(
            "hosted-agent:Assistant",
            [Permission::Read, Permission::EditScene, Permission::Assets],
            vec!["*".into()],
        ));
        let hosted_call = |app: &mut App, method: &str, params: Value| -> Response {
            let (reply, answer) = crossbeam_channel::bounded(1);
            app.world_mut()
                .insert_resource(crate::agent_turns::ActiveHostedCaller(std::sync::Arc::clone(
                    &scope,
                )));
            regia_agent::process_hosted_request(
                app.world_mut(),
                regia_agent::scope::ScopedInbound {
                    request: Request {
                        jsonrpc: "2.0".into(),
                        id: Some(json!(1)),
                        method: method.into(),
                        params,
                    },
                    reply,
                    scope: std::sync::Arc::clone(&scope),
                },
                None,
                |_| Ok(()),
            );
            app.world_mut()
                .remove_resource::<crate::agent_turns::ActiveHostedCaller>();
            crate::undo_agent::request_idle(app.world_mut());
            answer.recv().expect("response")
        };

        let created = hosted_call(&mut h.app, "editor.history_mark", json!({"name": "Agent mark"}));
        assert!(created.error.is_none(), "hosted caller may create marker");
        let marker_id = created.result.expect("res")["id"]
            .as_str()
            .expect("id")
            .to_string();

        let listed = hosted_call(&mut h.app, "editor.history_markers", json!({"action": "list"}));
        assert!(listed.error.is_none(), "hosted caller may list markers");

        for req in [
            json!({"action": "delete", "marker": marker_id}),
            json!({"action": "rename", "marker": marker_id, "name": "Nope"}),
            json!({"action": "restore", "marker": marker_id, "confirm": true}),
        ] {
            let resp = hosted_call(&mut h.app, "editor.history_markers", req);
            assert_eq!(
                resp.error.expect("owner only").data.expect("data")["code"],
                "session_owner_only"
            );
        }
    }

    #[test]
    fn retention_prunes_non_markers_first_and_flags_pruned_marker_incomplete() {
        let mut h = MarkerHarness::new("markers-retention");
        let marked = h.call_ok("editor.history_mark", json!({"name": "Keep me"}));
        let marker_id = marked["id"].as_str().expect("id").to_string();
        let marker_rel = marked["versions"][0].as_str().expect("ver").to_string();

        // Write 3 autosaves and 3 saves under tight per-target limits (keep=1 each).
        let target = VersionTarget::level(
            &h.root,
            h.app
                .world()
                .resource::<crate::level_io::OpenLevel>()
                .path
                .as_deref(),
        );
        let tight = HistoryPolicy {
            keep_autosaves: 1,
            keep_saves: 1,
            max_bytes: 0,
        };
        for i in 0..3 {
            let _ = version_history::record(
                &h.root,
                &version_history::VersionWrite {
                    target: target.clone(),
                    source: version_history::VersionSource::Autosave,
                    bytes: version_history::VersionBytes::Bytes(format!("auto-{i}").into_bytes()),
                },
                &tight,
            );
            let _ = version_history::record(
                &h.root,
                &version_history::VersionWrite {
                    target: target.clone(),
                    source: version_history::VersionSource::Save,
                    bytes: version_history::VersionBytes::Bytes(format!("save-{i}").into_bytes()),
                },
                &tight,
            );
        }
        assert!(
            version_history::history_dir(&h.root).join(&marker_rel).is_file(),
            "marker version survives per-target autosave/save pruning"
        );

        // Under a tight byte cap that fits the marker but not the extra autosave/save copies,
        // autosaves and saves are pruned BEFORE the marker version.
        let marker_size = std::fs::metadata(version_history::history_dir(&h.root).join(&marker_rel))
            .expect("meta")
            .len();
        let cap_policy = HistoryPolicy {
            keep_autosaves: 10,
            keep_saves: 10,
            max_bytes: marker_size,
        };
        version_history::prune(&h.root, &cap_policy, None);
        assert!(
            version_history::history_dir(&h.root).join(&marker_rel).is_file(),
            "marker version survives while non-markers are pruned first"
        );

        // When even the marker exceeds the budget (cap=1 byte), it is finally pruned and marked
        // incomplete.
        let tiny_policy = HistoryPolicy {
            keep_autosaves: 10,
            keep_saves: 10,
            max_bytes: 1,
        };
        version_history::prune(&h.root, &tiny_policy, None);
        let listed = h.call_ok("editor.history_markers", json!({"action": "list"}));
        assert_eq!(listed["markers"][0]["incomplete"], true);
        let refused = h.call(
            "editor.history_markers",
            json!({"action": "restore", "marker": marker_id, "confirm": true}),
        );
        assert_eq!(
            refused.error.expect("incomplete").data.expect("data")["code"],
            "marker_incomplete"
        );
    }

    #[test]
    fn not_in_marker_git_hint_and_unknown_version_and_source_tolerance() {
        let mut h = MarkerHarness::new("markers-extras");
        std::fs::create_dir_all(h.root.join(".git")).expect(".git");
        let marked = h.call_ok("editor.history_mark", json!({"name": "Baseline"}));
        let marker_id = marked["id"].as_str().expect("id").to_string();

        // Open a new document AFTER the marker.
        let new_mat = h.root.join("assets/materials/later.material.ron");
        let text = ron::ser::to_string_pretty(
            &regia_asset::MaterialAssetRon::default_standard(),
            regia_core::ron_pretty(),
        )
        .expect("ron");
        std::fs::write(&new_mat, &text).expect("write");
        h.call_ok(
            "editor.inspect_asset_inline",
            json!({"path": "assets/materials/later.material.ron"}),
        );

        let restored = h.call_ok(
            "editor.history_markers",
            json!({"action": "restore", "marker": marker_id, "confirm": true}),
        );
        assert_eq!(restored["outside_history"], true);
        assert_eq!(restored["git_available"], true);
        assert_eq!(restored["vcs_hint"], "editor.vcs_*");
        let not_in = restored["not_in_marker"].as_array().expect("not_in_marker");
        assert!(
            not_in
                .iter()
                .any(|p| p.as_str().is_some_and(|s| s.contains("later.material.ron"))),
            "new document listed in not_in_marker: {not_in:?}"
        );

        // Unknown future version source token is tolerated and listed as-is.
        let target = VersionTarget::level(
            &h.root,
            h.app
                .world()
                .resource::<crate::level_io::OpenLevel>()
                .path
                .as_deref(),
        );
        let dir = version_history::history_dir(&h.root).join(target.id());
        std::fs::write(dir.join("1734700099999-000001-future_source.version"), b"hello")
            .expect("write future version");
        let versions = version_history::versions_of(&h.root, &target);
        assert!(
            versions.iter().any(|v| v.source_token() == "future_source"),
            "unknown source listed verbatim"
        );

        // Unknown future markers.ron version is rejected by strict parse and skipped cleanly on load.
        let future_ron = "(version: 99, markers: [])";
        let err = parse_markers_text(future_ron).expect_err("reject future version");
        assert!(err.to_string().contains("99"));
        std::fs::write(markers_path(&h.root), future_ron).expect("write future markers.ron");
        let loaded = load_markers(&h.root);
        assert_eq!(loaded.skipped_newer_version, Some(99));
        let create_err = h.call("editor.history_mark", json!({"name": "Should not overwrite"}));
        assert!(create_err.error.is_some());
        assert_eq!(
            std::fs::read_to_string(markers_path(&h.root)).expect("read"),
            future_ron,
            "future markers.ron untouched"
        );
    }

    #[test]
    fn dogfood_mark_apply_edits_restore_restores_entity_count() {
        let mut h = MarkerHarness::new("markers-dogfood");
        h.call_ok("editor.spawn", json!({"name": "Hero"}));
        let named_names = |h: &mut MarkerHarness| -> Vec<String> {
            h.call_ok("scene.query_entities", json!({}))["entities"]
                .as_array()
                .expect("entities")
                .iter()
                .filter_map(|e| e["name"].as_str().map(str::to_string))
                .collect()
        };
        let before = named_names(&mut h);
        assert!(before.iter().any(|n| n == "Hero"));
        let marked = h.call_ok("editor.history_mark", json!({"name": "Before edits"}));
        let marker_id = marked["id"].as_str().expect("id").to_string();

        h.call_ok(
            "scene.apply_edits",
            json!({
                "edits": [
                    {"op": "spawn", "name": "TempA", "translation": [1.0, 0.0, 0.0]},
                    {"op": "spawn", "name": "TempB", "translation": [2.0, 0.0, 0.0]}
                ]
            }),
        );
        let during = named_names(&mut h);
        assert_eq!(during.len(), before.len() + 2);

        h.call_ok(
            "editor.history_markers",
            json!({"action": "restore", "marker": marker_id, "confirm": true}),
        );
        let after = named_names(&mut h);
        assert_eq!(after, before, "named level entities restored identically");
    }

    #[test]
    fn bad_names_rename_and_delete_cleanup() {
        let mut h = MarkerHarness::new("markers-crud");
        for bad in ["", "   ", "bad\nname", &"a".repeat(65)] {
            let err = h.call("editor.history_mark", json!({"name": bad}));
            assert_eq!(
                err.error.expect("bad name").data.expect("data")["code"],
                "marker_bad_name"
            );
        }
        let m1 = h.call_ok("editor.history_mark", json!({"name": "Point"}));
        let m2 = h.call_ok("editor.history_mark", json!({"name": "Point"}));
        let id1 = m1["id"].as_str().expect("id1").to_string();
        let id2 = m2["id"].as_str().expect("id2").to_string();
        let ver1 = m1["versions"][0].as_str().expect("v1").to_string();
        assert_ne!(id1, id2, "duplicate names allowed with distinct ids");

        let renamed = h.call_ok(
            "editor.history_markers",
            json!({"action": "rename", "marker": id1, "name": "Point A"}),
        );
        assert_eq!(renamed["name"], "Point A");

        let deleted = h.call_ok(
            "editor.history_markers",
            json!({"action": "delete", "marker": id1}),
        );
        assert_eq!(deleted["deleted"], id1);
        assert_eq!(deleted["removed_versions"], 1);
        assert!(!version_history::history_dir(&h.root).join(&ver1).is_file());

        let missing = h.call(
            "editor.history_markers",
            json!({"action": "delete", "marker": id1}),
        );
        assert_eq!(
            missing.error.expect("missing").data.expect("data")["code"],
            "marker_not_found"
        );
    }
}
