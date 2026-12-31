// SPDX-License-Identifier: MPL-2.0
//! The file side of an undo step that writes a file: [`FileSwap`] puts one side of an edit on disk
//! while the file still holds the other side.
//!
//! The write happens when the step is prepared ([`EditorCommand::prepare_apply`],
//! [`EditorCommand::prepare_revert`]), so a file that changed on disk since the step wrote it
//! refuses the whole step before anything else changes: nothing is overwritten or deleted, and the
//! entry stays on the history. One step may write a file more than once; its commands are prepared
//! in order, so each one meets the content the one before it left.
//!
//! [`EditorCommand::prepare_apply`]: crate::command::EditorCommand::prepare_apply
//! [`EditorCommand::prepare_revert`]: crate::command::EditorCommand::prepare_revert

use std::path::{Path, PathBuf};

use crate::atomic_write::DiskBase;
use crate::command::StepFailure;

/// One file and its content before and after an edit (`None`: there is no file on that side).
#[derive(Debug, Clone)]
pub(crate) struct FileSwap {
    path: PathBuf,
    before: Option<Vec<u8>>,
    after: Option<Vec<u8>>,
    /// The step that is prepared: whether it is an undo, and whether it replaced the file.
    prepared: Option<(bool, bool)>,
}

impl FileSwap {
    /// The swap of an edit that found `before` at `path` and left `after` there.
    pub(crate) fn new(path: &Path, before: Option<Vec<u8>>, after: Option<Vec<u8>>) -> Self {
        Self {
            path: path.to_path_buf(),
            before,
            after,
            prepared: None,
        }
    }

    /// The file.
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// The text a step leaves in the file: the earlier one for an undo, else the later one (empty
    /// when there is no file on that side).
    pub(crate) fn text(&self, undo: bool) -> &str {
        let side = if undo { &self.before } else { &self.after };
        side.as_deref()
            .and_then(|bytes| std::str::from_utf8(bytes).ok())
            .unwrap_or_default()
    }

    /// Replaces the file for an undo or a redo, or refuses the step.
    ///
    /// # Errors
    /// The file holds neither side of the edit, or it cannot be read or written. It is untouched.
    pub(crate) fn prepare(&mut self, undo: bool) -> Result<(), StepFailure> {
        self.cancel();
        let moved = self.replace(undo).map_err(StepFailure::new)?;
        self.prepared = Some((undo, moved));
        Ok(())
    }

    /// Puts back what [`Self::prepare`] replaced: the step does not run.
    pub(crate) fn cancel(&mut self) {
        if let Some((undo, true)) = self.prepared.take()
            && let Err(error) = self.replace(!undo)
        {
            tracing::error!(target: "regia_editor", "a cancelled step could not restore a file: {error}");
        }
    }

    /// Runs the step: the file is already replaced after [`Self::prepare`], else it is replaced now
    /// under the same check.
    ///
    /// # Errors
    /// As [`Self::prepare`].
    pub(crate) fn step(&mut self, undo: bool) -> Result<(), String> {
        if self.prepared.is_some_and(|(direction, _)| direction == undo) {
            self.prepared = None;
            return Ok(());
        }
        self.cancel();
        self.replace(undo).map(drop)
    }

    /// Writes (or removes) the file, and says whether that changed it: a file that already holds
    /// the wanted content is left alone.
    fn replace(&self, undo: bool) -> Result<bool, String> {
        let (from, to) = if undo {
            (&self.after, &self.before)
        } else {
            (&self.before, &self.after)
        };
        let now = DiskBase::read(&self.path)?.bytes;
        if now == *to {
            return Ok(false);
        }
        if now != *from {
            return Err(format!(
                "{} changed on disk since this step; nothing was written",
                self.path.display()
            ));
        }
        match to {
            Some(bytes) => crate::atomic_write::write_atomic(&self.path, bytes),
            None => crate::guarded_save::remove_file(&self.path),
        }
        .map(|()| true)
    }
}

/// The prompt of a document whose save was refused because its file changed on disk; answers
/// whether *Keep mine* (save over the file) was clicked.
pub(crate) fn keep_mine_prompt(ui: &mut egui::Ui) -> bool {
    let accents = crate::theme::ui_tokens(ui.ctx()).accents;
    ui.horizontal_wrapped(|ui| {
        ui.colored_label(
            accents.error_text,
            tr!(
                "ed-file-swap-the-file-changed-on-disk",
                "The file changed on disk since it was opened or saved."
            ),
        );
        ui.button(tr!("ed-file-swap-keep-mine", "Keep mine")).clicked()
    })
    .inner
}

#[cfg(test)]
mod tests {
    use super::*;

    fn some(text: &str) -> Option<Vec<u8>> {
        Some(text.as_bytes().to_vec())
    }

    #[test]
    fn a_step_swaps_the_sides_and_refuses_other_content() {
        let dir = regia_test_utils::unique_temp_dir("file-swap");
        let path = dir.join("a.ron");
        let read = || std::fs::read_to_string(&path).ok();
        std::fs::write(&path, "one").expect("write");
        let mut created = FileSwap::new(&path, None, some("one"));
        let mut edited = FileSwap::new(&path, some("one"), some("two"));
        assert_eq!(edited.text(true), "one");
        assert_eq!(edited.text(false), "two");

        // A prepared step does not write again, and a cancelled one is put back.
        edited.prepare(false).expect("redo");
        assert_eq!(read().as_deref(), Some("two"));
        edited.cancel();
        assert_eq!(read().as_deref(), Some("one"));
        edited.prepare(false).expect("redo");
        edited.step(false).expect("already there");
        assert_eq!(read().as_deref(), Some("two"));

        // Two writes of one file in one step, newest first for an undo.
        edited.prepare(true).expect("undo");
        created.prepare(true).expect("undo");
        assert_eq!(read(), None);
        created.cancel();
        edited.cancel();
        assert_eq!(read().as_deref(), Some("two"));

        // Content of neither side is refused, unprepared steps too.
        std::fs::write(&path, "other").expect("write");
        assert!(edited.prepare(true).is_err());
        assert!(edited.step(true).is_err());
        assert!(created.step(true).is_err());
        edited.cancel();
        assert_eq!(read().as_deref(), Some("other"));

        // The wanted content is already there: nothing to put back on a cancel.
        std::fs::write(&path, "one").expect("write");
        edited.prepare(true).expect("nothing to do");
        edited.cancel();
        assert_eq!(read().as_deref(), Some("one"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
