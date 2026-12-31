// SPDX-License-Identifier: MPL-2.0
//! Document autosave and Save all of the Utility AI editor (`crate::doc_autosave`, ADR-9770,
//! P-147): the open document as the text its save writes (or, while it is invalid, the same
//! serializer's text without the runtime check, so a half-repaired file is not lost).

use regia_ecs::prelude::*;

use super::{UtilityDoc, UtilityEditor, UtilityKind};
use crate::doc_autosave::{DocKey, DocProvider, DocSnapshot, OpenDoc, OpenProvider};

/// The provider kind.
pub(crate) const KIND: &str = "utility_ai";

/// The registry entry.
pub(crate) const PROVIDER: DocProvider = DocProvider {
    kind: KIND,
    dirty,
    snapshot,
    restore,
};

fn unsaved(world: &World) -> Option<&UtilityEditor> {
    world
        .get_resource::<UtilityEditor>()
        .filter(|e| e.is_open() && e.dirty())
}

/// The open documents of the editor, clean ones too (`editor.documents`).
pub(crate) const OPEN: OpenProvider = OpenProvider {
    kind: KIND,
    open,
    file_text: None,
};

fn open(world: &World) -> Vec<OpenDoc> {
    world
        .get_resource::<UtilityEditor>()
        .filter(|doc| doc.is_open())
        .map(|doc| OpenDoc {
            key: DocKey::new(KIND, doc.path.as_deref()),
            session: Some(doc.session),
        })
        .into_iter()
        .collect()
}

fn dirty(world: &World) -> Vec<DocKey> {
    unsaved(world)
        .map(|e| vec![DocKey::new(KIND, e.path.as_deref())])
        .unwrap_or_default()
}

fn snapshot(world: &World) -> Vec<DocSnapshot> {
    let Some(editor) = unsaved(world) else {
        return Vec::new();
    };
    let Some(doc) = editor.doc.as_ref() else {
        return Vec::new();
    };
    match doc.to_text_unchecked() {
        Ok(text) => vec![DocSnapshot {
            key: DocKey::new(KIND, editor.path.as_deref()),
            bytes: text.into_bytes(),
        }],
        Err(err) => {
            tracing::warn!(target: "regia_editor", "utility AI autosave: {err}");
            Vec::new()
        }
    }
}

/// Opens the recovered document at its original path, never saved in this session (dirty). The
/// kind comes from the path's suffix; an untitled document is tried as each format in turn.
fn restore(world: &mut World, key: &DocKey, bytes: &[u8]) -> Result<(), String> {
    let text = std::str::from_utf8(bytes).map_err(|e| format!("not text: {e}"))?;
    let kind = key
        .original
        .as_ref()
        .and_then(|p| UtilityKind::of_path(&p.to_string_lossy()));
    let doc = match kind {
        Some(kind) => UtilityDoc::parse(kind, text),
        None => UtilityDoc::parse(UtilityKind::Utility, text)
            .or_else(|_| UtilityDoc::parse(UtilityKind::DetUtility, text)),
    }
    .map_err(|(code, message)| format!("{code}: {message}"))?;
    world
        .get_resource_or_insert_with(UtilityEditor::default)
        .recover(doc, key.original.clone(), &key.label);
    Ok(())
}

/// The Save all hook (P-147, ADR-8147): the editor's Save to the document's file, conflict-checked
/// (ADR-8691): a file that changed on disk is refused with `disk_changed` and never overwritten.
pub(crate) fn save(world: &mut World, _key: &DocKey) -> Result<(), String> {
    if unsaved(world).is_none() {
        return Ok(());
    }
    super::save_document(world, None, super::SaveOptions::default())
        .map(|_| ())
        .map_err(|(reason, message)| format!("{reason}: {message}"))
}
