// SPDX-License-Identifier: MPL-2.0
//! Document autosave and Save All support for the sprite clip editor (`crate::doc_autosave`,
//! ADR-9770, ADR-13688): every open dirty [`ClipDoc`] is snapshotted in its `.data.ron` envelope
//! and saved through [`save_clip_at`].

use std::path::{Path, PathBuf};

use regia_ecs::prelude::*;

use super::{ClipDoc, SpriteClipEditor, activate, clip_from_ron, clip_to_ron, open_clip, save_clip_at};
use crate::doc_autosave::{DocKey, DocProvider, DocSnapshot, OpenDoc, OpenProvider};

/// The document autosave provider kind for sprite frame clips.
pub(crate) const KIND: &str = "sprite_clip";

/// The registry entry for `crate::doc_autosave_providers`.
pub(crate) const PROVIDER: DocProvider = DocProvider {
    kind: KIND,
    dirty,
    snapshot,
    restore,
};

/// The open documents of the editor, clean ones too (`editor.documents`).
pub(crate) const OPEN: OpenProvider = OpenProvider {
    kind: KIND,
    open,
    file_text: None,
};

fn open(world: &World) -> Vec<OpenDoc> {
    let Some(editor) = world.get_resource::<SpriteClipEditor>() else {
        return Vec::new();
    };
    editor
        .docs
        .values()
        .map(|doc| OpenDoc {
            key: DocKey::new(KIND, Some(Path::new(&doc.path))),
            session: None,
        })
        .collect()
}

fn dirty(world: &World) -> Vec<DocKey> {
    let Some(editor) = world.get_resource::<SpriteClipEditor>() else {
        return Vec::new();
    };
    editor
        .docs
        .values()
        .filter(|doc| doc.dirty())
        .map(|doc| DocKey::new(KIND, Some(Path::new(&doc.path))))
        .collect()
}

fn snapshot(world: &World) -> Vec<DocSnapshot> {
    let Some(editor) = world.get_resource::<SpriteClipEditor>() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for doc in editor.docs.values().filter(|doc| doc.dirty()) {
        match clip_to_ron(&doc.clip) {
            Ok(text) => out.push(DocSnapshot {
                key: DocKey::new(KIND, Some(Path::new(&doc.path))),
                bytes: text.into_bytes(),
            }),
            Err(err) => {
                tracing::warn!(target: "regia_editor", "sprite clip autosave ({}): {}", doc.path, err.message);
            }
        }
    }
    out
}

fn relative_path(world: &World, original: &Path) -> String {
    let root: Option<PathBuf> = crate::mesh_source::project_root(world);
    root.as_deref()
        .and_then(|root| original.strip_prefix(root).ok())
        .unwrap_or(original)
        .to_string_lossy()
        .replace('\\', "/")
}

/// Restores a sprite clip snapshot into the editor as a dirty document.
fn restore(world: &mut World, key: &DocKey, bytes: &[u8]) -> Result<(), String> {
    let original = key
        .original
        .as_deref()
        .ok_or_else(|| "a sprite clip autosave needs its file path".to_string())?;
    let rel = relative_path(world, original);
    let text = std::str::from_utf8(bytes).map_err(|e| format!("not UTF-8 text: {e}"))?;
    let clip = clip_from_ron(text).map_err(|e| e.message)?;
    // If the file exists on disk, open it first so `saved` reflects the on-disk baseline;
    // otherwise keep `saved: None` so the restored unsaved clip stays dirty.
    if open_clip(world, &rel).is_ok() {
        let mut editor = world.get_resource_or_insert_with(SpriteClipEditor::default);
        if let Some(doc) = editor.docs.get_mut(&rel) {
            doc.clip = clip;
        }
    } else {
        activate(
            world,
            ClipDoc {
                path: rel,
                saved: None,
                clip,
            },
        );
    }
    Ok(())
}

/// The Save All hook for sprite clips (`crate::save_all_dialog`).
pub(crate) fn save(world: &mut World, key: &DocKey) -> Result<(), String> {
    let original = key
        .original
        .as_deref()
        .ok_or_else(|| "sprite clip has no path".to_string())?;
    let rel = relative_path(world, original);
    save_clip_at(world, &rel)
        .map(|_| ())
        .map_err(|e| format!("{} ({})", e.message, e.code))
}
