// SPDX-License-Identifier: MPL-2.0
//! A small draft/commit edit session for modal dialogs and inspectors (ADR-15264).
//!
//! A dialog that edits a value the user can apply or abandon — an import preset, a rename form,
//! a settings inspector — copies the committed value into a draft, edits the draft in place, and
//! on **Apply** hands the changed value back as one undo step, or on **Cancel** drops the draft so
//! nothing changed. [`EditSession`] is the shared shape of that pattern: it owns the committed
//! value and the working copy, reports whether the draft diverges, and converts the two outcomes
//! into the single value a caller commits (or the absence of one).

/// A modal edit session over a cloned value.
///
/// The committed value is the copy the dialog opened with; [`draft_mut`](Self::draft_mut) edits a
/// clone of it. [`commit`](Self::commit) returns the changed value (to be applied by the caller as
/// one undo step) or `None` when nothing changed; [`cancel`](Self::cancel) simply drops the draft.
#[derive(Debug, Clone)]
pub struct EditSession<T: Clone + PartialEq> {
    /// The value the dialog opened with.
    original: T,
    /// The working copy the dialog edits.
    draft: T,
}

impl<T: Clone + PartialEq> EditSession<T> {
    /// Opens a session: the draft starts equal to the committed `value`.
    #[must_use]
    pub fn new(value: T) -> Self {
        Self {
            draft: value.clone(),
            original: value,
        }
    }

    /// The working copy to edit.
    #[must_use]
    pub fn draft(&self) -> &T {
        &self.draft
    }

    /// Edits the working copy in place.
    pub fn draft_mut(&mut self) -> &mut T {
        &mut self.draft
    }

    /// The committed value the session opened with (unchanged by draft edits).
    #[must_use]
    pub fn original(&self) -> &T {
        &self.original
    }

    /// Whether the draft differs from the committed value (an Apply would change something).
    #[must_use]
    pub fn is_dirty(&self) -> bool {
        self.draft != self.original
    }

    /// Ends the session as **Apply**: the changed value to commit, or `None` when nothing changed.
    #[must_use]
    pub fn commit(self) -> Option<T> {
        self.is_dirty().then_some(self.draft)
    }

    /// Ends the session as **Cancel**: the draft is discarded and nothing changes.
    pub fn cancel(self) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, Clone, PartialEq)]
    struct Form {
        name: String,
        count: u32,
    }

    #[test]
    fn a_clean_edit_commits_the_changed_value() {
        let mut session = EditSession::new(Form {
            name: "a".into(),
            count: 1,
        });
        session.draft_mut().name = "b".into();
        session.draft_mut().count = 2;
        assert!(session.is_dirty());
        assert_eq!(
            session.commit(),
            Some(Form {
                name: "b".into(),
                count: 2
            })
        );
    }

    #[test]
    fn an_unchanged_draft_commits_nothing() {
        let session = EditSession::new(Form {
            name: "a".into(),
            count: 1,
        });
        assert!(!session.is_dirty());
        assert_eq!(session.commit(), None);
    }

    #[test]
    fn cancel_discards_the_draft() {
        let mut session = EditSession::new(Form {
            name: "a".into(),
            count: 1,
        });
        session.draft_mut().count = 99;
        assert!(session.is_dirty());
        session.cancel();
    }

    #[test]
    fn the_original_is_untouched_by_draft_edits() {
        let mut session = EditSession::new(Form {
            name: "a".into(),
            count: 1,
        });
        session.draft_mut().name = "changed".into();
        assert_eq!(session.original().name, "a");
    }
}
