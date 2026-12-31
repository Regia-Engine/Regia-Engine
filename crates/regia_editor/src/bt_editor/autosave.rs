// SPDX-License-Identifier: MPL-2.0
//! Document autosave of the behavior tree (logic graph) editor (`crate::doc_autosave`,
//! ADR-9770): the open tree as its canonical save text.

use regia_ai::bt_edit;
use regia_ecs::prelude::*;

use super::BtEditor;
use crate::doc_autosave::{DocKey, DocProvider, DocSnapshot, OpenDoc, OpenProvider};
use crate::graph_kit::tabs::{self, Document};

/// The provider kind.
pub(crate) const KIND: &str = "behavior_tree";

/// The registry entry.
pub(crate) const PROVIDER: DocProvider = DocProvider {
    kind: KIND,
    dirty,
    snapshot,
    restore,
};

fn unsaved(world: &World) -> impl Iterator<Item = &BtEditor> {
    tabs::documents::<BtEditor>(world).filter(|editor| Document::dirty(*editor))
}

/// The open documents of the editor, clean ones too (`editor.documents`).
pub(crate) const OPEN: OpenProvider = OpenProvider {
    kind: KIND,
    open,
    file_text: None,
};

fn open(world: &World) -> Vec<OpenDoc> {
    tabs::documents::<BtEditor>(world)
        .map(|editor| OpenDoc {
            key: tabs::autosave_key(KIND, editor),
            session: Some(Document::session(editor)),
        })
        .collect()
}

fn dirty(world: &World) -> Vec<DocKey> {
    unsaved(world)
        .map(|editor| tabs::autosave_key(KIND, editor))
        .collect()
}

fn snapshot(world: &World) -> Vec<DocSnapshot> {
    unsaved(world)
        .filter_map(|editor| match bt_edit::to_canonical_ron(&editor.doc) {
            Ok(text) => Some(DocSnapshot {
                key: tabs::autosave_key(KIND, editor),
                bytes: text.into_bytes(),
            }),
            Err(err) => {
                tracing::warn!(target: "regia_editor", "bt autosave: {err}");
                None
            }
        })
        .collect()
}

/// Opens the recovered tree at its original path, never saved in this session (dirty).
fn restore(world: &mut World, key: &DocKey, bytes: &[u8]) -> Result<(), String> {
    let text = std::str::from_utf8(bytes).map_err(|e| format!("not text: {e}"))?;
    let doc = bt_edit::parse_bt_ron(text)?;
    let mut editor = BtEditor {
        doc,
        saved: None,
        disk: key
            .original
            .as_deref()
            .and_then(|path| crate::atomic_write::DiskBase::read(path).ok()),
        path: key.original.clone(),
        session: tabs::new_session(),
        ..Default::default()
    };
    editor.revision += 1;
    editor.selected = None;
    editor.toast = format!("recovered {}", key.label);
    tabs::activate(world, editor);
    Ok(())
}

/// The Save all hook (P-147, ADR-8147): the logic graph editor's Save to the tree's file.
pub(crate) fn save(world: &mut World, key: &DocKey) -> Result<(), String> {
    tabs::save::<BtEditor>(world, key, |world| {
        let valid = bt_edit::is_valid(&super::diagnose(world));
        world.resource_mut::<BtEditor>().save(None, valid).map(|_| ())
    })
}
