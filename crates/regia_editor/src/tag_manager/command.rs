// SPDX-License-Identifier: MPL-2.0
//! The undo entries of the tag manager: table and data-file rewrites, and entity tag sets.

use std::sync::atomic::{AtomicU64, Ordering};

use regia_ecs::prelude::*;
use regia_framework::tags::TagContainer;

use super::model::FileChange;
use crate::command::{CommandTouch, EditorCommand};

/// Bumped after every tag file write (apply, undo or redo): cached trees older than it rescan.
static REVISION: AtomicU64 = AtomicU64::new(0);

/// The tag file revision: it changes whenever the tag manager writes a file.
#[must_use]
pub fn revision() -> u64 {
    REVISION.load(Ordering::Relaxed)
}

/// Marks every cached tree stale (a file changed outside the tag manager).
pub fn bump_revision() {
    REVISION.fetch_add(1, Ordering::Relaxed);
}

fn write_text(change: &FileChange, text: Option<&String>) -> Result<(), String> {
    match text {
        Some(text) => crate::atomic_write::write_atomic(&change.path, text.as_bytes()),
        None => match crate::atomic_write::remove_file(&change.path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(format!("cannot remove {}: {e}", change.path.display())),
        },
    }
}

/// Writes the `after` text of every change; on a failure, restores the files already written and
/// returns the error.
///
/// # Errors
/// The first write that failed.
pub fn write_all(changes: &[FileChange]) -> Result<(), String> {
    let _span =
        tracing::info_span!(target: "regia_editor", "tag_write_files", files = changes.len()).entered();
    for (index, change) in changes.iter().enumerate() {
        if let Err(e) = write_text(change, change.after.as_ref()) {
            for done in changes[..index].iter().rev() {
                if let Err(undo) = write_text(done, done.before.as_ref()) {
                    tracing::warn!(target: "regia_editor", "{undo}");
                }
            }
            bump_revision();
            return Err(e);
        }
    }
    bump_revision();
    Ok(())
}

/// One undo step of tag table (and data file) rewrites: applying writes each file's `after`,
/// reverting writes each `before` (removing a file that did not exist). File-only: the level is
/// not dirtied.
#[derive(Debug, Clone)]
pub struct TagFileEdit {
    label: String,
    changes: Vec<FileChange>,
}

impl TagFileEdit {
    /// An entry for changes already written.
    #[must_use]
    pub fn new(label: impl Into<String>, changes: Vec<FileChange>) -> Self {
        Self {
            label: label.into(),
            changes,
        }
    }

    fn write(&self, after: bool) {
        let order: Box<dyn Iterator<Item = &FileChange>> = if after {
            Box::new(self.changes.iter())
        } else {
            Box::new(self.changes.iter().rev())
        };
        for change in order {
            let text = if after {
                change.after.as_ref()
            } else {
                change.before.as_ref()
            };
            if let Err(e) = write_text(change, text) {
                tracing::warn!(target: "regia_editor", "{e}");
            }
        }
        bump_revision();
    }
}

impl EditorCommand for TagFileEdit {
    fn apply(&mut self, _world: &mut World) {
        self.write(true);
    }
    fn revert(&mut self, _world: &mut World) {
        self.write(false);
    }
    fn merge(&mut self, _next: &dyn EditorCommand) -> bool {
        false
    }
    fn changes_level_state(&self) -> bool {
        // Tag tables and data files are their own documents; the open level is not changed.
        false
    }
    fn touched(&self) -> Vec<CommandTouch> {
        self.changes
            .iter()
            .map(|change| CommandTouch::asset(change.file.clone(), None))
            .collect()
    }
    fn description(&self) -> String {
        self.label.clone()
    }
}

/// Sets (or removes, with `None`) the [`TagContainer`] of one entity. Records names so an undo
/// restores exactly what was held, unknown names included.
#[derive(Debug, Clone)]
pub struct SetEntityTags {
    entity: u64,
    before: Option<Vec<String>>,
    after: Option<Vec<String>>,
}

impl SetEntityTags {
    /// An entry that changes `entity` from `before` to `after` (already applied).
    #[must_use]
    pub fn new(entity: u64, before: Option<Vec<String>>, after: Option<Vec<String>>) -> Self {
        Self {
            entity,
            before,
            after,
        }
    }

    fn write(&self, world: &mut World, names: Option<&Vec<String>>) {
        let Some(entity) = crate::command::resolve_entity(world, self.entity) else {
            return;
        };
        let Ok(mut entity) = world.get_entity_mut(entity) else {
            return;
        };
        match names {
            Some(names) => match TagContainer::from_names(names.iter().map(String::as_str)) {
                Ok(container) => {
                    entity.insert(container);
                }
                Err(e) => tracing::warn!(target: "regia_editor", "tag set: {e}"),
            },
            None => {
                entity.remove::<TagContainer>();
            }
        }
    }
}

/// The names a container holds, or `None` when the entity has none.
#[must_use]
pub fn held_names(world: &World, entity: Entity) -> Option<Vec<String>> {
    world
        .get::<TagContainer>(entity)
        .map(|c| c.names().into_iter().map(str::to_owned).collect())
}

impl EditorCommand for SetEntityTags {
    fn changes_nothing(&self) -> bool {
        self.before == self.after
    }

    fn apply(&mut self, world: &mut World) {
        self.write(world, self.after.as_ref());
    }
    fn revert(&mut self, world: &mut World) {
        self.write(world, self.before.as_ref());
    }
    fn merge(&mut self, _next: &dyn EditorCommand) -> bool {
        false
    }
    fn touched(&self) -> Vec<CommandTouch> {
        vec![CommandTouch::entity(self.entity, Some("TagContainer".to_owned()))]
    }
    fn description(&self) -> String {
        "Edit tags".to_owned()
    }
}

/// Applies `command`'s state already, then puts it on the undo stack as one sealed step.
pub fn push_undo(world: &mut World, command: Box<dyn EditorCommand>) {
    if let Some(mut stack) = world.get_resource_mut::<crate::command::UndoStack>() {
        stack.seal();
        stack.push(command);
        stack.seal();
    }
}
