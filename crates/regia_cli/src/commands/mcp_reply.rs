// SPDX-License-Identifier: MPL-2.0
//! The reply cap of `regia mcp` (ADR-16775). A reply longer than the cap answers two text blocks:
//! a notice that says so and how to read on, and the first part. The adapter keeps the last few
//! long replies, so `reply_page` reads the rest without running the method again.

use std::collections::VecDeque;
use std::sync::Arc;

use serde_json::{Value, json};

/// Most replies kept for `reply_page`.
const KEPT_REPLIES: usize = 8;

/// Most bytes of kept replies together. The newest reply is kept whatever its size.
const KEPT_BYTES: usize = 64 * 1024 * 1024;

/// How the notice tells a client to read on.
#[derive(Debug, Clone)]
pub(crate) struct Cap {
    /// Most bytes of text in one reply, the notice included.
    pub max_bytes: usize,
    /// The `next` text of a part that is not the last.
    pub next: String,
}

/// Why `reply_page` has no part to answer.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum PageError {
    /// No kept reply has this id.
    UnknownReply,
    /// The offset is past the end or inside a character.
    BadOffset,
}

/// The long replies of one MCP session, oldest first.
#[derive(Debug, Default)]
pub(crate) struct ReplyStore {
    kept: VecDeque<(String, Arc<str>)>,
    count: u64,
}

impl ReplyStore {
    /// The text blocks for a JSON value: indented when that fits the cap, compact when only that
    /// does, else a notice and the first part of the compact text.
    pub(crate) fn json_blocks(&mut self, value: &Value, cap: &Cap) -> Vec<String> {
        let pretty = format!("{value:#}");
        if pretty.len() <= cap.max_bytes {
            return vec![pretty];
        }
        self.text_blocks(value.to_string(), cap)
    }

    /// The text blocks for a plain text: the text when it fits the cap, else a notice and its
    /// first part.
    pub(crate) fn text_blocks(&mut self, text: String, cap: &Cap) -> Vec<String> {
        if text.len() <= cap.max_bytes {
            return vec![text];
        }
        self.count += 1;
        let id = format!("r{}", self.count);
        let text: Arc<str> = text.into();
        let blocks = part(&id, &text, 0, cap);
        self.kept.push_back((id, text));
        while self.kept.len() > 1
            && (self.kept.len() > KEPT_REPLIES
                || self.kept.iter().map(|(_, text)| text.len()).sum::<usize>() > KEPT_BYTES)
        {
            self.kept.pop_front();
        }
        blocks
    }

    /// The notice and the part of reply `id` that starts at byte `offset`.
    pub(crate) fn page(&self, id: &str, offset: u64, cap: &Cap) -> Result<Vec<String>, PageError> {
        let (_, text) = self
            .kept
            .iter()
            .find(|(kept, _)| kept == id)
            .ok_or(PageError::UnknownReply)?;
        let offset = usize::try_from(offset).map_err(|_| PageError::BadOffset)?;
        if !text.is_char_boundary(offset) {
            return Err(PageError::BadOffset);
        }
        Ok(part(id, text, offset, cap))
    }
}

/// The notice and the text from `offset`, together at most the cap. `offset` is a character
/// boundary of `text`.
fn part(id: &str, text: &str, offset: usize, cap: &Cap) -> Vec<String> {
    let notice = |next_offset: Option<usize>| {
        json!({
            "capped": true,
            "reply": id,
            "total_bytes": text.len(),
            "offset": offset,
            "next_offset": next_offset,
            "next": if next_offset.is_some() { cap.next.as_str() } else { "this is the last part" },
        })
        .to_string()
    };
    // The notice at its longest leaves the room for the text; a character always fits.
    let room = cap
        .max_bytes
        .saturating_sub(notice(Some(text.len())).len())
        .max(4);
    let rest = &text[offset..];
    let mut end = room.min(rest.len());
    while !rest.is_char_boundary(end) {
        end -= 1;
    }
    let next = (end < rest.len()).then_some(offset + end);
    vec![notice(next), rest[..end].to_owned()]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cap(max_bytes: usize) -> Cap {
        Cap {
            max_bytes,
            next: "call reply_page with this reply and offset = next_offset".into(),
        }
    }

    #[test]
    fn a_reply_that_fits_is_one_block() {
        let mut store = ReplyStore::default();
        let value = json!({ "a": [1, 2, 3] });
        assert_eq!(store.json_blocks(&value, &cap(4096)), [format!("{value:#}")]);
        // Indentation alone does not cap a reply.
        let value = json!(vec![1; 1500]);
        assert!(format!("{value:#}").len() > 4096);
        assert_eq!(store.json_blocks(&value, &cap(4096)), [value.to_string()]);
        assert!(store.kept.is_empty());
    }

    #[test]
    fn the_parts_join_to_the_whole_text_within_the_cap() {
        let mut store = ReplyStore::default();
        let whole = "é€😀x".repeat(5000);
        let cap = cap(4096);
        let mut blocks = store.text_blocks(whole.clone(), &cap);
        let mut joined = String::new();
        loop {
            assert_eq!(blocks.len(), 2);
            assert!(blocks.iter().map(String::len).sum::<usize>() <= cap.max_bytes);
            joined.push_str(&blocks[1]);
            let notice: Value = serde_json::from_str(&blocks[0]).expect("notice");
            assert_eq!(notice["total_bytes"], whole.len());
            let Some(next) = notice["next_offset"].as_u64() else {
                break;
            };
            assert_eq!(next, joined.len() as u64);
            blocks = store.page("r1", next, &cap).expect("page");
        }
        assert_eq!(joined, whole);
    }

    #[test]
    fn a_page_needs_a_kept_reply_and_a_character_offset() {
        let mut store = ReplyStore::default();
        let cap = cap(4096);
        store.text_blocks("é".repeat(4000), &cap);
        assert_eq!(store.page("r9", 0, &cap), Err(PageError::UnknownReply));
        assert_eq!(store.page("r1", 1, &cap), Err(PageError::BadOffset));
        assert_eq!(store.page("r1", 8001, &cap), Err(PageError::BadOffset));
        assert_eq!(store.page("r1", u64::MAX, &cap), Err(PageError::BadOffset));
        // The end itself is an empty last part.
        assert_eq!(store.page("r1", 8000, &cap).expect("end")[1], "");
    }

    #[test]
    fn old_replies_make_room_and_the_newest_stays() {
        let mut store = ReplyStore::default();
        let cap = cap(4096);
        for _ in 0..KEPT_REPLIES + 2 {
            store.text_blocks("x".repeat(5000), &cap);
        }
        assert_eq!(store.kept.len(), KEPT_REPLIES);
        assert_eq!(store.page("r2", 0, &cap), Err(PageError::UnknownReply));
        store.text_blocks("x".repeat(KEPT_BYTES + 1), &cap);
        assert_eq!(store.kept.len(), 1);
        assert!(store.page("r11", 0, &cap).is_ok());
    }
}
