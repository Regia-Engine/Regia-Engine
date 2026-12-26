//! The marked (composing) text of the `UITextInput` client, without any UIKit type.
//!
//! The client's document is the marked text alone: committed text belongs to the application, which
//! gets it through [`TextAction`]s. UIKit counts offsets in UTF-16 units; Rust strings and
//! `Ime::Preedit` cursors count bytes. The conversion lives here, and offsets from UIKit are
//! clamped to the text and to character boundaries.

use std::ops::Range;

/// What the view reports to the application after a text input call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TextAction {
    /// Composition starts to be reported (`Ime::Enabled`).
    Enabled,
    /// The marked text and its cursor in bytes (`Ime::Preedit`).
    Preedit(String, Option<(usize, usize)>),
    /// Text that leaves composition (`Ime::Commit`).
    Commit(String),
    /// Composition ended with the text input session (`Ime::Disabled`).
    Disabled,
    /// Text typed without composition: key events with text.
    Type(String),
    /// Backspace typed without composition: a key event.
    Backspace,
}

/// The marked text and the selection inside it.
#[derive(Debug, Default)]
pub(crate) struct MarkedText {
    text: String,
    /// Byte offsets into `text`, both on character boundaries.
    selection: Range<usize>,
    /// `Enabled` was reported and `Disabled` was not.
    enabled: bool,
}

impl MarkedText {
    /// The marked text; empty when nothing is composed.
    pub(crate) fn text(&self) -> &str {
        &self.text
    }

    /// Composition is in progress.
    pub(crate) fn is_marked(&self) -> bool {
        !self.text.is_empty()
    }

    /// The length of the marked text in UTF-16 units.
    pub(crate) fn len_utf16(&self) -> usize {
        self.utf16_at(self.text.len())
    }

    /// The selection in UTF-16 units.
    pub(crate) fn selection_utf16(&self) -> Range<usize> {
        self.utf16_at(self.selection.start)..self.utf16_at(self.selection.end)
    }

    /// The marked text inside a UTF-16 range.
    pub(crate) fn text_in(&self, range: Range<usize>) -> &str {
        &self.text[self.bytes(range)]
    }

    /// `setMarkedText:selectedRange:`: replaces the marked text; an empty one cancels composition.
    pub(crate) fn set_marked(&mut self, text: &str, selected: Range<usize>) -> Vec<TextAction> {
        if text.is_empty() {
            return self.clear();
        }
        self.text = text.to_owned();
        self.selection = self.bytes(selected);
        let mut actions = Vec::new();
        if !self.enabled {
            self.enabled = true;
            actions.push(TextAction::Enabled);
        }
        actions.push(self.preedit());
        actions
    }

    /// `setSelectedTextRange:`: moves the cursor inside the marked text.
    pub(crate) fn select(&mut self, selected: Range<usize>) -> Vec<TextAction> {
        let selection = self.bytes(selected);
        if !self.is_marked() || selection == self.selection {
            return Vec::new();
        }
        self.selection = selection;
        vec![self.preedit()]
    }

    /// `replaceRange:withText:`. Without marked text the document is empty, so this is typing.
    pub(crate) fn replace(&mut self, range: Range<usize>, text: &str) -> Vec<TextAction> {
        if !self.is_marked() {
            return self.insert(text);
        }
        let range = self.bytes(range);
        let cursor = range.start + text.len();
        self.text.replace_range(range, text);
        if self.text.is_empty() {
            return self.clear_reported();
        }
        self.selection = cursor..cursor;
        vec![self.preedit()]
    }

    /// `unmarkText`: the marked text is accepted as it stands.
    pub(crate) fn unmark(&mut self) -> Vec<TextAction> {
        if !self.is_marked() {
            return Vec::new();
        }
        let text = std::mem::take(&mut self.text);
        self.accept(text)
    }

    /// `insertText:`: accepts `text` in place of the marked text, or types it.
    pub(crate) fn insert(&mut self, text: &str) -> Vec<TextAction> {
        if self.is_marked() {
            self.accept(text.to_owned())
        } else if text.is_empty() {
            Vec::new()
        } else {
            vec![TextAction::Type(text.to_owned())]
        }
    }

    /// `deleteBackward`: edits the marked text, or types a backspace.
    pub(crate) fn delete_backward(&mut self) -> Vec<TextAction> {
        if !self.is_marked() {
            return vec![TextAction::Backspace];
        }
        let mut removed = self.selection.clone();
        if removed.is_empty() {
            let before = self.text[..removed.start].chars().next_back();
            removed.start -= before.map_or(0, char::len_utf8);
        }
        if removed.is_empty() {
            return Vec::new();
        }
        self.text.replace_range(removed.clone(), "");
        if self.text.is_empty() {
            return self.clear_reported();
        }
        self.selection = removed.start..removed.start;
        vec![self.preedit()]
    }

    /// The view stopped being the first responder: an unfinished composition is dropped.
    pub(crate) fn end_session(&mut self) -> Vec<TextAction> {
        let mut actions = self.clear();
        if std::mem::take(&mut self.enabled) {
            actions.push(TextAction::Disabled);
        }
        actions
    }

    /// Drops the marked text, reporting it if there was any.
    pub(crate) fn clear(&mut self) -> Vec<TextAction> {
        if self.is_marked() {
            self.clear_reported()
        } else {
            Vec::new()
        }
    }

    fn clear_reported(&mut self) -> Vec<TextAction> {
        self.text.clear();
        self.selection = 0..0;
        vec![TextAction::Preedit(String::new(), None)]
    }

    /// Ends composition with `text`. The empty preedit before the commit is the order every
    /// `Ime` consumer relies on.
    fn accept(&mut self, text: String) -> Vec<TextAction> {
        let mut actions = self.clear_reported();
        if !text.is_empty() {
            actions.push(TextAction::Commit(text));
        }
        actions
    }

    fn preedit(&self) -> TextAction {
        let cursor = (self.selection.start, self.selection.end);
        TextAction::Preedit(self.text.clone(), Some(cursor))
    }

    fn bytes(&self, utf16: Range<usize>) -> Range<usize> {
        let (start, end) = (self.byte_at(utf16.start), self.byte_at(utf16.end));
        start..end.max(start)
    }

    /// The byte offset of a UTF-16 offset: the start of the character it falls in.
    fn byte_at(&self, utf16: usize) -> usize {
        let mut units = 0;
        for (byte, c) in self.text.char_indices() {
            units += c.len_utf16();
            if units > utf16 {
                return byte;
            }
        }
        self.text.len()
    }

    fn utf16_at(&self, byte: usize) -> usize {
        self.text[..byte].chars().map(char::len_utf16).sum()
    }
}
