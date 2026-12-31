// SPDX-License-Identifier: MPL-2.0
//! Text typed in a field and not committed yet becomes an undo step of its own before another
//! command runs (`docs/specs/19-editor.md` § 1, ADR-16776).
//!
//! A text field commits when the keyboard focus leaves it, which covers a click elsewhere. A
//! keyboard shortcut or an agent request runs while the field still has the focus: without this
//! module the command would come first in the history and the typing after it.
//!
//! A field reports its draft with [`note`] on every frame in which the draft differs from the
//! stored value. [`flush`] commits it.

use regia_ecs::prelude::{Resource, World, bevy_ecs};

use super::UndoStack;

type Commit = Box<dyn FnOnce(&mut World) + Send + Sync>;

/// The field being typed in (only one has the keyboard focus).
#[derive(Resource)]
struct PendingText {
    field: egui::Id,
    commit: Commit,
}

/// Notes that `field` holds text that `commit` would store.
///
/// `commit` takes the draft out of the field's own state and does nothing when it is gone (the
/// field committed or cancelled it since), so a note never has to be withdrawn.
pub(crate) fn note(
    world: &mut World,
    field: egui::Id,
    commit: impl FnOnce(&mut World) + Send + Sync + 'static,
) {
    world.insert_resource(PendingText {
        field,
        commit: Box::new(commit),
    });
}

/// Commits the text being typed as its own undo step. Returns whether a field had a note.
///
/// Must not run while egui's data is locked: the commit reads the draft from it.
pub(crate) fn flush(world: &mut World) -> bool {
    let Some(PendingText { field, commit }) = world.remove_resource::<PendingText>() else {
        return false;
    };
    seal(world);
    // The typing is a request of its own: when storing it panics, the command that follows still
    // runs on the document as it was before the typing.
    let stored = super::guarded(world, "store typed text", |world| {
        commit(world);
        Ok::<(), std::convert::Infallible>(())
    });
    if let Err(failure) = stored {
        tracing::error!(
            target: "regia_editor",
            "the text typed in field {field:?} was not stored: {}",
            failure.reason
        );
    }
    seal(world);
    true
}

fn seal(world: &mut World) {
    if let Some(mut stack) = world.get_resource_mut::<UndoStack>() {
        stack.seal();
    }
}
