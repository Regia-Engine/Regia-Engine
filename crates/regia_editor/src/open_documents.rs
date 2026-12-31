// SPDX-License-Identifier: MPL-2.0
//! The open documents as agent resources (ADR-16904): `editor.documents` lists the levels and asset
//! documents that are open, and `editor.document_read` returns one as the text a save would write,
//! unsaved edits included. The MCP server serves the same two as `regia://documents/<id>`.
//!
//! An id (`d1`, `d2`, ...) belongs to one document until the editor closes: it is given when the
//! document is first listed, a closed document's id is never given to another, and the same document
//! opened again has its old one. A tab keeps its id when it is saved to another file.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use regia_agent::protocol::{NOT_FOUND, RpcError, UNSUPPORTED};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ecs::prelude::{Resource, World, bevy_ecs};
use regia_scene::prelude::LevelId;
use serde_json::{Value, json};

use crate::doc_autosave::{self, DocAutosaveRegistry, DocKey};
use crate::prefab_edit::PrefabEditMode;
use crate::viewport_agent::Handler;

/// The error code of an id no open document has.
pub const OPEN_DOCUMENT_UNKNOWN: &str = "open_document_unknown";
/// The error code of a document with no text to return.
pub const OPEN_DOCUMENT_UNREADABLE: &str = "open_document_unreadable";
/// The error code of a document past [`MAX_DOCUMENT_BYTES`].
pub const OPEN_DOCUMENT_TOO_LARGE: &str = "open_document_too_large";

/// The largest document one read returns.
pub const MAX_DOCUMENT_BYTES: usize = 16 * 1024 * 1024;

/// The ids given so far, by what identifies a document.
#[derive(Resource, Debug, Default)]
struct DocumentIds {
    ids: BTreeMap<String, u64>,
}

impl DocumentIds {
    fn id(&mut self, identity: String) -> String {
        let next = self.ids.len() as u64 + 1;
        format!("d{}", self.ids.entry(identity).or_insert(next))
    }
}

/// Where a document's text comes from.
#[derive(Debug, Clone)]
enum Source {
    /// A level loaded in the world.
    Level(LevelId),
    /// The level set aside while a prefab is edited.
    SetAsideLevel,
    /// An asset editor's document.
    Asset(DocKey),
}

/// One listed document.
#[derive(Debug, Clone)]
struct Document {
    id: String,
    kind: String,
    label: String,
    file: Option<PathBuf>,
    shown_path: Option<String>,
    dirty: bool,
    source: Source,
}

impl Document {
    fn row(&self) -> Value {
        json!({
            "id": self.id,
            "kind": self.kind,
            "label": self.label,
            "path": self.shown_path,
            "dirty": self.dirty,
        })
    }
}

/// Every open document: the levels, then the asset editors' documents.
fn collect(world: &mut World) -> Vec<Document> {
    let _span = tracing::info_span!("open_documents").entered();
    doc_autosave::install(world);
    let root = crate::mesh_source::project_root(world);
    let mut found: Vec<(String, Document)> = Vec::new();
    let level = |id: LevelId, path: Option<PathBuf>, dirty: bool, source: Source| {
        let label = path.as_deref().and_then(Path::file_name).map_or_else(
            || "untitled level".to_owned(),
            |name| name.to_string_lossy().into_owned(),
        );
        let document = Document {
            id: String::new(),
            kind: "level".to_owned(),
            label,
            shown_path: None,
            file: path,
            dirty,
            source,
        };
        (format!("level\0{id}"), document)
    };

    // While a prefab is edited the world holds a scratch level; the person's own level is set aside.
    let set_aside = world
        .get_resource::<PrefabEditMode>()
        .filter(|_| crate::prefab_edit::in_prefab_mode(world))
        .map(|mode| (mode.stashed_open_level().cloned(), mode.has_dirty_stashed_level()));
    if let Some((open, dirty)) = set_aside {
        found.extend(open.map(|open| level(open.id, open.path, dirty, Source::SetAsideLevel)));
    } else {
        crate::level_io::sync_open_levels(world);
        let host = world.get_resource::<crate::level_io::OpenLevel>().cloned();
        let beside = world
            .get_resource::<crate::level_io::OpenLevels>()
            .map(|levels| levels.extra.clone())
            .unwrap_or_default();
        if let Some(open) = &host {
            let dirty = world
                .get_resource::<crate::command::UndoStack>()
                .is_some_and(crate::command::UndoStack::is_dirty);
            found.push(level(open.id, open.path.clone(), dirty, Source::Level(open.id)));
        }
        for (id, path) in beside {
            if host.as_ref().is_some_and(|open| open.id == id) {
                continue;
            }
            let dirty = crate::level_io::level_has_unsaved_documents(world, id);
            found.push(level(id, Some(path), dirty, Source::Level(id)));
        }
    }

    let unsaved: std::collections::BTreeSet<String> = doc_autosave::dirty_documents(world)
        .iter()
        .map(DocKey::id)
        .collect();
    for open in doc_autosave::open_documents(world) {
        let identity = match open.session {
            Some(session) => format!("{}\0tab {session}", open.key.kind),
            None => format!("{}\0{}", open.key.kind, open.key.id()),
        };
        let document = Document {
            id: String::new(),
            kind: open.key.kind.clone(),
            label: open.key.label.clone(),
            file: open
                .key
                .original
                .as_deref()
                .map(|path| located(root.as_deref(), path)),
            shown_path: None,
            dirty: unsaved.contains(&open.key.id()),
            source: Source::Asset(open.key),
        };
        found.push((identity, document));
    }

    let mut ids = world.get_resource_or_insert_with(DocumentIds::default);
    found
        .into_iter()
        .map(|(identity, mut document)| {
            document.id = ids.id(identity);
            document.shown_path = document
                .file
                .as_deref()
                .map(|path| crate::save_all_dialog::display_path(root.as_deref(), path));
            document
        })
        .collect()
}

/// An editor's own path as a file: some keep it relative to the project, some to its `assets/`.
fn located(root: Option<&Path>, path: &Path) -> PathBuf {
    let Some(root) = root.filter(|_| path.is_relative()) else {
        return path.to_path_buf();
    };
    let in_project = root.join(path);
    let in_assets = root.join("assets").join(path);
    if !in_project.exists() && in_assets.exists() {
        in_assets
    } else {
        in_project
    }
}

/// The text of `document` and where it came from (`file` or `editor`).
fn text_of(world: &mut World, document: &Document) -> Result<(String, &'static str), RpcError> {
    let on_disk = document.file.as_deref().filter(|path| path.is_file());
    if !document.dirty
        && let Some(path) = on_disk
    {
        // The size is checked before the read, so a huge file is never loaded to be refused.
        let size = std::fs::metadata(path)
            .map_err(|e| unreadable(document, &e.to_string()))?
            .len();
        within_limit(document, usize::try_from(size).unwrap_or(usize::MAX))?;
        let text = std::fs::read_to_string(path).map_err(|e| unreadable(document, &e.to_string()))?;
        return Ok((text, "file"));
    }
    let text = match &document.source {
        Source::Level(id) => level_text(world, *id, document.file.as_deref()),
        Source::SetAsideLevel => set_aside_text(world, document.file.as_deref()),
        Source::Asset(key) => asset_text(world, key),
    }
    .map_err(|reason| unreadable(document, &reason))?;
    within_limit(document, text.len())?;
    Ok((text, "editor"))
}

fn is_variant(path: Option<&Path>) -> bool {
    path.is_some_and(regia_scene::level_variant::is_level_variant_path)
}

/// The level as a save writes it. Unlike the autosave this leaves the level untouched: it adopts no
/// runtime spawns and stamps no creation order.
fn level_text(world: &mut World, id: LevelId, path: Option<&Path>) -> Result<String, String> {
    let host = world
        .get_resource::<crate::level_io::OpenLevel>()
        .is_some_and(|open| open.id == id);
    if is_variant(path) {
        if !host {
            return Err("an edited level variant is read while it is the main level".to_owned());
        }
        let (file, _) = crate::level_variant::current_diff(world).map_err(|e| e.to_string())?;
        return file.to_ron_string().map_err(|e| e.to_string());
    }
    let mut level = crate::seq_tracks::with_preview_lifted(world, |world| {
        crate::level_io::snapshot_saved_level(world, id)
    })
    .map_err(|e| e.to_string())?;
    crate::level_io::keep_layer_binding(world, id, &mut level.scene);
    if host {
        crate::level_io::keep_nav_cook(world, id, &mut level.scene);
    }
    level.to_ron_string().map_err(|e| e.to_string())
}

fn set_aside_text(world: &World, path: Option<&Path>) -> Result<String, String> {
    // The copy set aside is the whole level, which is not what a variant's save writes.
    if is_variant(path) {
        return Err("an edited level variant is read after prefab editing ends".to_owned());
    }
    world
        .get_resource::<PrefabEditMode>()
        .and_then(PrefabEditMode::stashed_level)
        .ok_or_else(|| "no level is set aside".to_owned())?
        .to_ron_string()
        .map_err(|e| e.to_string())
}

fn asset_text(world: &mut World, key: &DocKey) -> Result<String, String> {
    let id = key.id();
    // A material tab that was never saved nor edited has no file, but its editor can write it.
    let snapshot = doc_autosave::snapshot_document(world, key).or_else(|| {
        (key.kind == crate::matgraph_editor::autosave::KIND)
            .then(|| crate::matgraph_editor::autosave::snapshot_all_open(world))
            .into_iter()
            .flatten()
            .find(|snapshot| snapshot.key.id() == id)
    });
    let snapshot =
        snapshot.ok_or_else(|| "it has no file yet and its editor has no text for it".to_owned())?;
    let text = String::from_utf8(snapshot.bytes).map_err(|_| "it is not text".to_owned())?;
    let file_text = world
        .get_resource::<DocAutosaveRegistry>()
        .and_then(|registry| registry.open_provider(&key.kind))
        .and_then(|provider| provider.file_text);
    match file_text {
        Some(file_text) => file_text(&text),
        None => Ok(text),
    }
}

fn within_limit(document: &Document, bytes: usize) -> Result<(), RpcError> {
    if bytes <= MAX_DOCUMENT_BYTES {
        return Ok(());
    }
    Err(RpcError::new(
        UNSUPPORTED,
        OPEN_DOCUMENT_TOO_LARGE,
        format!(
            "{} is {bytes} bytes; one read returns at most {MAX_DOCUMENT_BYTES}",
            document.label
        ),
        "read the parts you need with the document's own methods (for a level, editor.hierarchy)",
    ))
}

fn unreadable(document: &Document, reason: &str) -> RpcError {
    RpcError::new(
        UNSUPPORTED,
        OPEN_DOCUMENT_UNREADABLE,
        format!("{} cannot be read: {reason}", document.label),
        "use the document's own methods, or save it and read it again",
    )
}

/// `editor.documents`.
fn documents(world: &mut World, _params: &Value) -> Result<Value, RpcError> {
    let rows: Vec<Value> = collect(world).iter().map(Document::row).collect();
    Ok(json!({ "count": rows.len(), "documents": rows }))
}

/// `editor.document_read { id }`.
fn document_read(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let id = params
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::wrong_type("id", "a document id from editor.documents"))?;
    let document = collect(world)
        .into_iter()
        .find(|document| document.id == id)
        .ok_or_else(|| {
            RpcError::new(
                NOT_FOUND,
                OPEN_DOCUMENT_UNKNOWN,
                format!("no open document has the id {id:?}"),
                "list the open documents with editor.documents",
            )
        })?;
    let (text, source) = text_of(world, &document)?;
    Ok(json!({
        "id": document.id,
        "kind": document.kind,
        "path": document.shown_path,
        "dirty": document.dirty,
        "source": source,
        "bytes": text.len(),
        "text": text,
    }))
}

/// The agent methods of this module (`book/agents/agent-resources.md`).
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![
        (
            MethodSchema {
                name: "editor.documents",
                tool: "documents",
                description: "List the open documents: the levels, then every asset editor's documents, clean and \
                    edited. An id stays with its document until the editor closes. Read one with \
                    editor.document_read or as the MCP resource regia://documents/<id>.",
                params: &[],
                result: "{ count, documents: [{ id, kind, label, path (null while untitled), dirty }] }",
                mutating: false,
                permission: Permission::Read,
            },
            documents as Handler,
        ),
        (
            MethodSchema {
                name: "editor.document_read",
                tool: "document_read",
                description: "Read one open document as the text a save would write, unsaved edits included, \
                    without saving it. source is file (no unsaved edits, read from disk) or editor.",
                params: &[ParamSchema {
                    name: "id",
                    kind: "string",
                    required: true,
                    description: "The document's id from editor.documents.",
                }],
                result: "{ id, kind, path, dirty, source, bytes, text }",
                mutating: false,
                permission: Permission::Read,
            },
            document_read as Handler,
        ),
    ]
}

#[cfg(test)]
mod tests;
