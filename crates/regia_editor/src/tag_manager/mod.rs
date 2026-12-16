// SPDX-License-Identifier: MPL-2.0
//! The tag manager: every gameplay tag the project's `*.tags.ron` tables declare, as one tree,
//! with add, rename (with redirects and reference fix-up), delete and comment edits as undo
//! steps, the inspector's tag picker, and the clean-up of unknown tags in the open level.
//!
//! Guide: `book/agents/tag-manager.md`. Decision: `docs/decisions.md` ADR-13416.
//!
//! - [`model`]: the merged tree and the pure edit plans (new table texts).
//! - [`command`]: the undo entries that write the files and entity tag sets.
//! - [`ops`]: the edits as the panel and the agent methods run them.
//! - [`agent`]: the `editor.tag_*` methods.
//! - [`panel`]: the Tag Manager panel and the inspector widgets for tags.

pub mod agent;
pub mod command;
pub mod model;
pub mod ops;
pub mod panel;

#[cfg(test)]
mod tests;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

pub use agent::methods;
pub use model::TagTree;
pub use panel::{TagManagerPanel, tag_container_ui, tag_manager_panel, tag_ui};

/// The cached tree of the last project asked for.
struct Slot {
    root: PathBuf,
    /// The [`command::revision`] the tree was scanned at.
    revision: u64,
    tree: Option<Arc<TagTree>>,
    /// The revision a background scan is running for.
    scanning: Option<u64>,
}

static SLOT: Mutex<Option<Slot>> = Mutex::new(None);

fn with_slot<R>(root: &Path, f: impl FnOnce(&mut Slot) -> R) -> R {
    let mut guard = SLOT.lock().unwrap_or_else(PoisonError::into_inner);
    let fresh = || Slot {
        root: root.to_path_buf(),
        revision: 0,
        tree: None,
        scanning: None,
    };
    if guard.as_ref().is_none_or(|slot| slot.root != root) {
        *guard = Some(fresh());
    }
    f(guard.get_or_insert_with(fresh))
}

fn store(root: &Path, revision: u64, tree: Arc<TagTree>) {
    let mut guard = SLOT.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(slot) = guard.as_mut()
        && slot.root == root
    {
        if slot.tree.is_none() || revision >= slot.revision {
            slot.tree = Some(tree);
            slot.revision = revision;
        }
        if slot.scanning == Some(revision) {
            slot.scanning = None;
        }
    }
}

/// The project's tag tree, scanned now when the cache is stale. Walks the project: for agent
/// methods and other one-off calls, not for per-frame UI (use [`tree_cached`]).
#[must_use]
pub fn tree_now(root: &Path) -> Arc<TagTree> {
    let revision = command::revision();
    if let Some(tree) = with_slot(root, |slot| {
        slot.tree.clone().filter(|_| slot.revision == revision)
    }) {
        return tree;
    }
    let tree = Arc::new(TagTree::scan(root));
    store(root, revision, Arc::clone(&tree));
    tree
}

/// The current cached tree, without scanning or scheduling work.
fn tree_ready(root: &Path) -> Option<Arc<TagTree>> {
    let revision = command::revision();
    with_slot(root, |slot| {
        slot.tree.clone().filter(|_| slot.revision == revision)
    })
}

/// The project's tag tree for UI: the cached tree (possibly one revision old while a rescan
/// runs), or `None` while the first scan runs. A stale or missing tree starts a background scan
/// that repaints `repaint` when done. Bounded work per call.
#[must_use]
pub fn tree_cached(root: &Path, repaint: Option<&egui::Context>) -> Option<Arc<TagTree>> {
    let revision = command::revision();
    let (tree, start) = with_slot(root, |slot| {
        let fresh = slot.tree.is_some() && slot.revision == revision;
        let start = !fresh && slot.scanning != Some(revision);
        if start {
            slot.scanning = Some(revision);
        }
        (slot.tree.clone(), start)
    });
    if start {
        let scan_root = root.to_path_buf();
        let repaint = repaint.cloned();
        let spawned = std::thread::Builder::new()
            .name("regia-tag-scan".to_owned())
            .spawn(move || {
                let tree = Arc::new(TagTree::scan(&scan_root));
                store(&scan_root, revision, tree);
                if let Some(ctx) = repaint {
                    ctx.request_repaint();
                }
            });
        if let Err(e) = spawned {
            tracing::warn!(target: "regia_editor", "tag scan thread: {e}");
            with_slot(root, |slot| slot.scanning = None);
        }
    }
    tree
}
