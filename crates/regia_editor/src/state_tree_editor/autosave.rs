// SPDX-License-Identifier: MPL-2.0
//! Document autosave of the state tree editor (`crate::doc_autosave`, ADR-9770): the open tree
//! as its canonical save text.

use regia_ai::state_tree::StateTreeDef;
use regia_ai::state_tree_edit;
use regia_ecs::prelude::*;

use super::StEditor;
use crate::doc_autosave::{DocKey, DocProvider, DocSnapshot, OpenDoc, OpenProvider};
use crate::graph_kit::tabs::{self, Document};

/// The provider kind.
pub(crate) const KIND: &str = "state_tree";

/// The registry entry.
pub(crate) const PROVIDER: DocProvider = DocProvider {
    kind: KIND,
    dirty,
    snapshot,
    restore,
};

fn unsaved(world: &World) -> impl Iterator<Item = &StEditor> {
    tabs::documents::<StEditor>(world).filter(|editor| Document::dirty(*editor))
}

/// The open documents of the editor, clean ones too (`editor.documents`).
pub(crate) const OPEN: OpenProvider = OpenProvider {
    kind: KIND,
    open,
    file_text: None,
};

fn open(world: &World) -> Vec<OpenDoc> {
    tabs::documents::<StEditor>(world)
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
        .filter_map(|editor| {
            match state_tree_edit::to_canonical_ron_version(&editor.doc, super::format_to_write(editor)) {
                Ok(text) => Some(DocSnapshot {
                    key: tabs::autosave_key(KIND, editor),
                    bytes: text.into_bytes(),
                }),
                Err(err) => {
                    tracing::warn!(target: "regia_editor", "state tree autosave: {}", err.message);
                    None
                }
            }
        })
        .collect()
}

/// Opens the recovered tree at its original path, never saved in this session (dirty).
fn restore(world: &mut World, key: &DocKey, bytes: &[u8]) -> Result<(), String> {
    let text = std::str::from_utf8(bytes).map_err(|e| format!("not text: {e}"))?;
    let doc = state_tree_edit::parse_statetree_ron(text)?;
    let file_format = StateTreeDef::declared_format_version(text)?;
    let mut editor = StEditor {
        doc,
        saved: None,
        path: key.original.clone(),
        session: tabs::new_session(),
        file_format,
        ..Default::default()
    };
    editor.revision += 1;
    editor.selected = None;
    editor.reload = None;
    editor.toast = format!("recovered {}", key.label);
    tabs::activate(world, editor);
    Ok(())
}

/// The Save all hook (P-147, ADR-8147): the state tree editor's Save to the tree's file (a tree
/// with validation errors is refused, as its Save refuses it).
pub(crate) fn save(world: &mut World, key: &DocKey) -> Result<(), String> {
    tabs::save::<StEditor>(world, key, |world| {
        super::save(world, None)
            .map(|_| ())
            .map_err(|e| format!("{} ({})", e.message, e.code))
    })
}
