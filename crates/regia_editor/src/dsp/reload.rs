// SPDX-License-Identifier: MPL-2.0
//! Classify a disk change against an open DSP or audio-patch document.
//!
//! The decision is pure: the caller supplies whether the editor holds unwritten edits and whether
//! the bytes it was shown differ from the baseline it last loaded or wrote. Nothing here sleeps
//! or reads a clock. A clean document takes the disk bytes with no undo entry. An unsaved edit
//! becomes a conflict the user resolves with one undoable replace, or by keeping the editor copy.

/// How a disk snapshot relates to the open document.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReloadClass {
    /// The bytes match the baseline.
    Unchanged,
    /// The document has no unwritten edit, so the disk copy can replace memory.
    Silent,
    /// The document has an unwritten edit and the disk copy differs.
    Conflict,
}

/// `Silent` when the disk changed and the document is clean, `Conflict` when it also has
/// unwritten edits, otherwise `Unchanged`.
#[must_use]
pub(crate) fn classify(dirty: bool, disk_changed: bool) -> ReloadClass {
    if !disk_changed {
        ReloadClass::Unchanged
    } else if dirty {
        ReloadClass::Conflict
    } else {
        ReloadClass::Silent
    }
}

/// The conflict flag for one open document. View state: resolving it is not itself a write.
#[derive(Clone, Debug, Default)]
pub(crate) struct ReloadPrompt {
    conflict: bool,
}

impl ReloadPrompt {
    /// Records the latest classification. Only a [`ReloadClass::Conflict`] raises the prompt.
    pub(crate) fn observe(&mut self, class: ReloadClass) {
        self.conflict = matches!(class, ReloadClass::Conflict);
    }

    /// Whether the user still has to choose between the editor copy and the disk copy.
    #[must_use]
    pub(crate) fn conflict(&self) -> bool {
        self.conflict
    }

    /// Drops the prompt. The caller keeps the editor copy and does not write.
    pub(crate) fn keep_mine(&mut self) {
        self.conflict = false;
    }

    /// Drops the prompt and reports that the caller should install the disk copy.
    #[cfg(test)]
    pub(crate) fn take_theirs(&mut self) -> bool {
        if self.conflict {
            self.conflict = false;
            true
        } else {
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_is_unchanged_silent_or_conflict() {
        assert_eq!(classify(false, false), ReloadClass::Unchanged);
        assert_eq!(classify(true, false), ReloadClass::Unchanged);
        assert_eq!(classify(false, true), ReloadClass::Silent);
        assert_eq!(classify(true, true), ReloadClass::Conflict);
    }

    #[test]
    fn the_prompt_tracks_only_a_conflict() {
        let mut prompt = ReloadPrompt::default();
        prompt.observe(ReloadClass::Silent);
        assert!(!prompt.conflict());
        prompt.observe(ReloadClass::Conflict);
        assert!(prompt.conflict());
        prompt.keep_mine();
        assert!(!prompt.conflict());
        assert!(!prompt.take_theirs());
        prompt.observe(ReloadClass::Conflict);
        assert!(prompt.take_theirs());
        assert!(!prompt.conflict());
    }
}
