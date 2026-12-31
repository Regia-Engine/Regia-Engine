// SPDX-License-Identifier: MPL-2.0
//! What the edits since the last read touched, one note per origin (ADR-16856).
//!
//! The undo stack sees every edit of the editor: a panel, a gizmo, an agent call, an undo step. It
//! notes what each one touched and which extension's code made it, and the event bus reads the notes
//! once no pointer button is held (`crate::extension::events::observe`). A drag that merges a new
//! value into its undo entry on every frame therefore gives one note, read once, after the release.
//!
//! The journal is bounded without a reader: one note per origin, at most [`MAX_TOUCHES`] places in
//! each. A note that ran past the limit says so and reads no more commands.

use std::sync::Arc;

use super::{CommandTouch, EditorCommand};

/// Most places one note names; a note over the limit is [`ChangeNote::truncated`].
pub(crate) const MAX_TOUCHES: usize = 256;

/// What the edits of one origin touched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ChangeNote {
    /// The extension whose code made the edits; `None` for the user, an agent or the editor.
    pub(crate) origin: Option<Arc<str>>,
    /// The places, each once, in the order they were first touched.
    pub(crate) touches: Vec<CommandTouch>,
    /// More than [`MAX_TOUCHES`] places were touched.
    pub(crate) truncated: bool,
}

/// The notes since the last read.
#[derive(Debug, Default)]
pub(crate) struct ChangeJournal {
    settled: Vec<ChangeNote>,
    /// Edits of the open transaction: they count when it commits, and never when it aborts.
    open: Vec<ChangeNote>,
}

impl ChangeJournal {
    /// Notes an applied, reverted or re-applied `command`.
    pub(super) fn note(
        &mut self,
        command: &dyn EditorCommand,
        origin: Option<&Arc<str>>,
        in_transaction: bool,
    ) {
        let list = if in_transaction {
            &mut self.open
        } else {
            &mut self.settled
        };
        let known = list.iter().position(|note| note.origin.as_ref() == origin);
        if known.is_some_and(|at| list[at].truncated) {
            return;
        }
        let mut touches = command.touched();
        if touches.is_empty() {
            // A file-only command without details changed no property: the asset events tell it.
            if !command.changes_level_state() {
                return;
            }
            touches.push(CommandTouch {
                document: "level".into(),
                entity: None,
                guid: None,
                asset: None,
                property: None,
            });
        }
        let at = known.unwrap_or_else(|| {
            list.push(ChangeNote {
                origin: origin.cloned(),
                touches: Vec::new(),
                truncated: false,
            });
            list.len() - 1
        });
        list[at].add(touches);
    }

    /// The open transaction committed: its edits count.
    pub(super) fn commit_open(&mut self) {
        for note in std::mem::take(&mut self.open) {
            match self.settled.iter_mut().find(|known| known.origin == note.origin) {
                Some(known) => {
                    known.add(note.touches);
                    known.truncated |= note.truncated;
                }
                None => self.settled.push(note),
            }
        }
    }

    /// The open transaction was reverted: its edits never happened.
    pub(super) fn discard_open(&mut self) {
        self.open.clear();
    }

    /// Whether [`take`](Self::take) has something to give.
    pub(super) fn is_empty(&self) -> bool {
        self.settled.is_empty()
    }

    /// Takes the notes, in the order their origins first edited.
    pub(super) fn take(&mut self) -> Vec<ChangeNote> {
        std::mem::take(&mut self.settled)
    }
}

impl ChangeNote {
    fn add(&mut self, touches: Vec<CommandTouch>) {
        for (index, touch) in touches.into_iter().enumerate() {
            // A drag touches the same places in the same order on every frame.
            if self.touches.get(index) == Some(&touch) || self.touches.contains(&touch) {
                continue;
            }
            if self.touches.len() >= MAX_TOUCHES {
                self.truncated = true;
                return;
            }
            self.touches.push(touch);
        }
    }
}

#[cfg(test)]
mod tests {
    use regia_ecs::prelude::World;

    use super::*;

    struct Touching(Vec<CommandTouch>, bool);

    impl EditorCommand for Touching {
        fn apply(&mut self, _world: &mut World) {}
        fn revert(&mut self, _world: &mut World) {}
        fn merge(&mut self, _next: &dyn EditorCommand) -> bool {
            false
        }
        fn changes_level_state(&self) -> bool {
            self.1
        }
        fn touched(&self) -> Vec<CommandTouch> {
            self.0.clone()
        }
        fn description(&self) -> String {
            "touching".into()
        }
    }

    fn entity(bits: u64) -> CommandTouch {
        CommandTouch::entity(bits, Some("Transform".into()))
    }

    #[test]
    fn repeated_edits_give_one_note_per_origin() {
        let mut journal = ChangeJournal::default();
        let origin: Arc<str> = Arc::from("kit");
        for _ in 0..60 {
            journal.note(&Touching(vec![entity(1), entity(2)], true), None, false);
            journal.note(&Touching(vec![entity(2)], true), Some(&origin), false);
        }
        let notes = journal.take();
        assert_eq!(notes.len(), 2);
        assert_eq!((notes[0].origin.as_deref(), notes[0].touches.len()), (None, 2));
        assert_eq!(
            (notes[1].origin.as_deref(), notes[1].touches.len()),
            (Some("kit"), 1)
        );
        assert!(journal.is_empty());
    }

    #[test]
    fn a_transaction_counts_when_it_commits_and_not_when_it_aborts() {
        let mut journal = ChangeJournal::default();
        journal.note(&Touching(vec![entity(1)], true), None, true);
        assert!(journal.is_empty());
        journal.discard_open();
        journal.commit_open();
        assert!(journal.is_empty(), "aborted");
        journal.note(&Touching(vec![entity(1)], true), None, true);
        journal.commit_open();
        assert_eq!(journal.take()[0].touches, [entity(1)]);
    }

    #[test]
    fn a_note_stops_at_its_limit_and_says_so() {
        let mut journal = ChangeJournal::default();
        let exact: Vec<CommandTouch> = (0..MAX_TOUCHES as u64).map(entity).collect();
        journal.note(&Touching(exact, true), None, false);
        assert!(!journal.settled[0].truncated, "the limit itself fits");
        journal.note(&Touching(vec![entity(u64::MAX)], true), None, false);
        let notes = journal.take();
        assert_eq!(notes[0].touches.len(), MAX_TOUCHES);
        assert!(notes[0].truncated);
    }

    #[test]
    fn a_command_without_details_is_a_level_edit_unless_it_only_writes_files() {
        let mut journal = ChangeJournal::default();
        journal.note(&Touching(Vec::new(), false), None, false);
        assert!(journal.is_empty(), "a file command");
        journal.note(&Touching(Vec::new(), true), None, false);
        let notes = journal.take();
        assert_eq!(notes[0].touches.len(), 1);
        assert_eq!(notes[0].touches[0].document, "level");
    }
}
