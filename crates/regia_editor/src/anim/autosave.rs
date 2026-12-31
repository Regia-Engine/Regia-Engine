// SPDX-License-Identifier: MPL-2.0
//! Document autosave of the animation graph editor (`crate::doc_autosave`, ADR-9770). The bytes
//! are the editor's `GraphModel` as RON, not the validated `.animgraph.ron` a save writes: a save
//! drops unreachable nodes and refuses an invalid graph, and recovery must keep both.

use regia_ecs::prelude::*;

use super::AnimEditor;
use super::model::GraphModel;
use crate::doc_autosave::{DocKey, DocProvider, DocSnapshot, OpenDoc, OpenProvider};
use crate::graph_kit::tabs::{self, Document};

/// The provider kind.
pub(crate) const KIND: &str = "anim_graph";

/// The registry entry.
pub(crate) const PROVIDER: DocProvider = DocProvider {
    kind: KIND,
    dirty,
    snapshot,
    restore,
};

fn unsaved(world: &World) -> impl Iterator<Item = &AnimEditor> {
    tabs::documents::<AnimEditor>(world).filter(|editor| editor.graph_dirty() && has_content(editor))
}

/// Whether the tab holds a graph: an untitled one with nothing in it is only an empty panel.
fn has_content(editor: &AnimEditor) -> bool {
    editor.graph_path.is_some()
        || !editor.docs.graph.nodes.is_empty()
        || !editor.docs.graph.parameters.is_empty()
}

/// The open documents of the editor, clean ones too (`editor.documents`).
pub(crate) const OPEN: OpenProvider = OpenProvider {
    kind: KIND,
    open,
    file_text: Some(file_text),
};

fn open(world: &World) -> Vec<OpenDoc> {
    tabs::documents::<AnimEditor>(world)
        .filter(|editor| has_content(editor))
        .map(|editor| OpenDoc {
            key: tabs::autosave_key(KIND, editor),
            session: Some(Document::session(editor)),
        })
        .collect()
}

/// The snapshot is the canvas model, unfinished graphs included; the file is the compiled graph.
fn file_text(snapshot: &str) -> Result<String, String> {
    let model: GraphModel = ron::from_str(snapshot).map_err(|e| e.to_string())?;
    let compiled = model.compile_validated()?;
    compiled.graph.to_ron_string().map_err(|e| e.to_string())
}

fn dirty(world: &World) -> Vec<DocKey> {
    unsaved(world)
        .map(|editor| tabs::autosave_key(KIND, editor))
        .collect()
}

fn snapshot(world: &World) -> Vec<DocSnapshot> {
    unsaved(world)
        .filter_map(
            |editor| match ron::ser::to_string_pretty(&editor.docs.graph, regia_core::ron_pretty()) {
                Ok(text) => Some(DocSnapshot {
                    key: tabs::autosave_key(KIND, editor),
                    bytes: text.into_bytes(),
                }),
                Err(err) => {
                    tracing::warn!(target: "regia_editor", "anim autosave: {err}");
                    None
                }
            },
        )
        .collect()
}

/// Opens the original graph when it exists (it is the saved copy), then puts the recovered model
/// over it: dirty until a save.
fn restore(world: &mut World, key: &DocKey, bytes: &[u8]) -> Result<(), String> {
    let text = std::str::from_utf8(bytes).map_err(|e| format!("not text: {e}"))?;
    let model: GraphModel = ron::from_str(text).map_err(|e| format!("cannot read the autosave: {e}"))?;
    let mut editor = AnimEditor::default();
    match key.original.as_deref().filter(|path| path.is_file()) {
        Some(path) => editor.open_graph(path)?,
        None => editor.new_graph(key.original.clone()),
    }
    editor.docs.graph = model;
    editor.revision += 1;
    editor.toast = format!("recovered {}", key.label);
    tabs::activate(world, editor);
    Ok(())
}

/// The Save all hook (P-147, ADR-8147): the animation graph editor's Save of the graph file (an
/// invalid graph is refused, as its Save refuses it).
pub(crate) fn save(world: &mut World, key: &DocKey) -> Result<(), String> {
    tabs::save::<AnimEditor>(world, key, |world| {
        world.resource_mut::<AnimEditor>().save_graph(None).map(|_| ())
    })
}
