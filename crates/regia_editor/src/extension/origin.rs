// SPDX-License-Identifier: MPL-2.0
//! Whose code makes an edit (ADR-16856).
//!
//! The editor runs every callback of an extension that can change the world inside
//! [`with_extension`]: actions, asset tools, component actions, panels, overlays, viewport tools,
//! event handlers, startup entries, dialog answers and document hooks. Edits pushed on the undo
//! stack in there are that extension's own, and the event bus does not deliver them back to it
//! ([`super::events::EditorEvent::PropertiesChanged`]).
//!
//! An inspector customization draws a widget for a value the Inspector then writes, so what it
//! changes is the user's edit. An undo or redo is the edit of whoever asks for it.

use std::sync::Arc;

use regia_ecs::prelude::*;

use crate::command::UndoStack;

/// Runs `run` as code of the extension `owner`: the edits it pushes are the extension's own.
/// Scopes nest, and the innermost one counts. A panic ends the scope and goes on.
///
/// Extension code calls this only for work the editor does not start for it, for example a system
/// it added to the edit world.
pub fn with_extension<R>(world: &mut World, owner: &str, run: impl FnOnce(&mut World) -> R) -> R {
    let before = swap(world, Some(Arc::from(owner)));
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(world)));
    swap(world, before);
    match result {
        Ok(value) => value,
        Err(payload) => std::panic::resume_unwind(payload),
    }
}

/// The extension whose code runs now, `None` outside [`with_extension`].
#[must_use]
pub fn active_extension(world: &World) -> Option<Arc<str>> {
    world.get_resource::<UndoStack>()?.active_extension().cloned()
}

fn swap(world: &mut World, extension: Option<Arc<str>>) -> Option<Arc<str>> {
    // Not an edit: a panel draws on every frame, and that is no change of the history.
    world
        .get_resource_or_insert_with::<UndoStack>(UndoStack::new)
        .bypass_change_detection()
        .swap_active_extension(extension)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scopes_nest_and_a_panic_ends_its_scope() {
        let mut world = World::new();
        assert_eq!(active_extension(&world), None);
        with_extension(&mut world, "outer", |world| {
            assert_eq!(active_extension(world).as_deref(), Some("outer"));
            let inner = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                with_extension(world, "inner", |world| {
                    assert_eq!(active_extension(world).as_deref(), Some("inner"));
                    panic!("fixture");
                });
            }));
            assert!(inner.is_err());
            assert_eq!(active_extension(world).as_deref(), Some("outer"));
        });
        assert_eq!(active_extension(&world), None);
    }
}
