// SPDX-License-Identifier: MPL-2.0
//! Comment-preserving writes of RON documents (ADR-10209, KI-ED-084).
//!
//! The editor's forms edit a parsed value and write its canonical RON text, which has no comments.
//! [`carry_comments`] takes the text the file had (with its `//` and `/* */` comments) and the
//! canonical text of the edited value, and returns the canonical text with the old comments put back
//! where they were: each comment is anchored to the token it followed on its line (a trailing
//! comment) or the token it preceded (a comment on its own line or in front of a value), the two
//! token streams are aligned (a longest-common-subsequence diff of the tokens, after the shared
//! prefix and suffix are trimmed), and the comment is written next to its anchor's place in the new
//! text. A comment whose anchor the edit removed or changed is not dropped: it moves to the nearest
//! surviving token in the direction it was attached (the next one for a leading comment, the
//! previous one for a trailing comment) and is counted in [`Carried::moved`].
//!
//! The comments are text the user wrote, so none is ever discarded; the layout is the canonical
//! layout of the new text, with a comment on its own line indented like the line it precedes.
//! Everything here is deterministic (no clock, no randomness); a pair of documents too large for the
//! diff table ([`MAX_DIFF_CELLS`] cells, after trimming) falls back to carrying every comment of the
//! unaligned middle to the nearest aligned token, with the same counts.
//!
//! Provenance: a token-level diff with a dynamic-programming longest common subsequence is the
//! textbook algorithm (Hunt and McIlroy, "An Algorithm for Differential File Comparison", 1976;
//! Wagner and Fischer, 1974); the anchoring rules are this module's own (`docs/provenance.md`).

/// The most cells (`original tokens × canonical tokens` of the part left after the shared prefix and
/// suffix) the alignment table may have. Edits of a form touch a few tokens, so the middle part is
/// small; beyond the limit the middle is treated as unaligned (every comment in it is `moved`).
pub const MAX_DIFF_CELLS: usize = 4_000_000;

/// The result of [`carry_comments`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Carried {
    /// The canonical text with the original's comments put back.
    pub text: String,
    /// How many comments the original had (all of them are in `text`).
    pub comments: usize,
    /// How many of those sat on text the edit removed or changed and now stand next to the nearest
    /// surviving text instead.
    pub moved: usize,
}

/// A token of a RON text: a word (identifier or number), a string or character literal, or one
/// punctuation character.
#[derive(Debug, Clone, Copy)]
struct Tok<'a> {
    text: &'a str,
    start: usize,
    end: usize,
}

/// A comment and where it sits among the tokens.
#[derive(Debug, Clone, Copy)]
struct Comment<'a> {
    text: &'a str,
    /// A `//` comment (it ends at its line's end); `false` for `/* */`.
    line: bool,
    /// A line break (or the start of the text) lies between the previous element and this one.
    newline_before: bool,
    /// A line break (or the end of the text) follows this comment before the next token.
    newline_after: bool,
    /// The token before the comment.
    prev: Option<usize>,
    /// The token after the comment.
    next: Option<usize>,
}

/// The tokens and comments of `text`.
fn scan(text: &str) -> (Vec<Tok<'_>>, Vec<Comment<'_>>) {
    let b = text.as_bytes();
    let mut toks: Vec<Tok> = Vec::new();
    let mut comments: Vec<Comment> = Vec::new();
    let mut i = 0;
    // Whether a line break was seen since the last token or comment (true at the start).
    let mut nl = true;
    let is_word = |c: u8| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'.' | b'+' | b'-') || c >= 0x80;
    while i < b.len() {
        let c = b[i];
        if c == b'\n' {
            nl = true;
            i += 1;
        } else if c.is_ascii_whitespace() {
            i += 1;
        } else if c == b'/' && b.get(i + 1) == Some(&b'/') {
            let end = text[i..].find('\n').map_or(b.len(), |n| i + n);
            let end = if end > i && b[end - 1] == b'\r' {
                end - 1
            } else {
                end
            };
            comments.push(Comment {
                text: &text[i..end],
                line: true,
                newline_before: nl,
                newline_after: true,
                prev: toks.len().checked_sub(1),
                next: Some(toks.len()),
            });
            i = end;
            nl = false;
        } else if c == b'/' && b.get(i + 1) == Some(&b'*') {
            let mut depth = 1;
            let mut j = i + 2;
            while j < b.len() && depth > 0 {
                if b[j] == b'/' && b.get(j + 1) == Some(&b'*') {
                    depth += 1;
                    j += 2;
                } else if b[j] == b'*' && b.get(j + 1) == Some(&b'/') {
                    depth -= 1;
                    j += 2;
                } else {
                    j += 1;
                }
            }
            let mut k = j;
            while k < b.len() && matches!(b[k], b' ' | b'\t' | b'\r') {
                k += 1;
            }
            comments.push(Comment {
                text: &text[i..j],
                line: false,
                newline_before: nl,
                newline_after: k >= b.len() || b[k] == b'\n',
                prev: toks.len().checked_sub(1),
                next: Some(toks.len()),
            });
            i = j;
            nl = false;
        } else {
            let start = i;
            if c == b'"' {
                i = skip_string(b, i);
            } else if c == b'r' && raw_string_hashes(b, i).is_some() {
                let hashes = raw_string_hashes(b, i).unwrap_or(0);
                i = skip_raw_string(b, i + 1 + hashes + 1, hashes);
            } else if c == b'\'' {
                i = skip_char(b, i);
            } else if is_word(c) {
                while i < b.len() && is_word(b[i]) {
                    i += 1;
                }
            } else {
                i += 1;
            }
            toks.push(Tok {
                text: &text[start..i],
                start,
                end: i,
            });
            nl = false;
        }
    }
    let total = toks.len();
    for c in &mut comments {
        c.next = c.next.filter(|n| *n < total);
    }
    (toks, comments)
}

/// The index after the string literal that starts at `i` (a `"`).
fn skip_string(b: &[u8], mut i: usize) -> usize {
    i += 1;
    while i < b.len() && b[i] != b'"' {
        i += if b[i] == b'\\' { 2 } else { 1 };
    }
    (i + 1).min(b.len())
}

/// The number of `#` of a raw string literal `r#"..."#` that starts at `i`, or `None`.
fn raw_string_hashes(b: &[u8], i: usize) -> Option<usize> {
    let mut j = i + 1;
    while b.get(j) == Some(&b'#') {
        j += 1;
    }
    (b.get(j) == Some(&b'"')).then_some(j - i - 1)
}

/// The index after a raw string whose content starts at `i`, closed by `"` and `hashes` `#`.
fn skip_raw_string(b: &[u8], mut i: usize, hashes: usize) -> usize {
    while i < b.len() {
        if b[i] == b'"' && (1..=hashes).all(|k| b.get(i + k) == Some(&b'#')) {
            return i + 1 + hashes;
        }
        i += 1;
    }
    b.len()
}

/// The index after the character literal that starts at `i` (a `'`), or just the quote when it does
/// not close within a character's length.
fn skip_char(b: &[u8], i: usize) -> usize {
    let mut j = i + 1;
    if b.get(j) == Some(&b'\\') {
        j += 2;
    }
    while j < b.len() && j < i + 12 && b[j] != b'\'' {
        j += 1;
    }
    if b.get(j) == Some(&b'\'') { j + 1 } else { i + 1 }
}

/// How many `//` and `/* */` comments `text` has outside strings.
#[must_use]
pub fn comment_count(text: &str) -> usize {
    scan(text).1.len()
}

/// For each token of `a`, the token of `b` it lines up with (or `None`): shared prefix and suffix,
/// then a longest-common-subsequence diff of the middle.
fn align(a: &[&str], b: &[&str]) -> Vec<Option<usize>> {
    let mut map = vec![None; a.len()];
    let mut pre = 0;
    while pre < a.len() && pre < b.len() && a[pre] == b[pre] {
        map[pre] = Some(pre);
        pre += 1;
    }
    let mut suf = 0;
    while suf < a.len() - pre && suf < b.len() - pre && a[a.len() - 1 - suf] == b[b.len() - 1 - suf] {
        map[a.len() - 1 - suf] = Some(b.len() - 1 - suf);
        suf += 1;
    }
    let (am, bm) = (&a[pre..a.len() - suf], &b[pre..b.len() - suf]);
    let (n, m) = (am.len(), bm.len());
    if n == 0 || m == 0 || n.saturating_mul(m) > MAX_DIFF_CELLS {
        return map;
    }
    // lcs[i][j]: the common subsequence length of am[i..] and bm[j..].
    let w = m + 1;
    let mut lcs = vec![0u32; (n + 1) * w];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            lcs[i * w + j] = if am[i] == bm[j] {
                lcs[(i + 1) * w + j + 1] + 1
            } else {
                lcs[(i + 1) * w + j].max(lcs[i * w + j + 1])
            };
        }
    }
    let (mut i, mut j) = (0, 0);
    while i < n && j < m {
        if am[i] == bm[j] {
            map[pre + i] = Some(pre + j);
            i += 1;
            j += 1;
        } else if lcs[(i + 1) * w + j] >= lcs[i * w + j + 1] {
            i += 1;
        } else {
            j += 1;
        }
    }
    map
}

/// Where an inserted comment goes, relative to the canonical text.
#[derive(Debug, Clone, Copy)]
enum Place {
    /// On its own line above the line that holds the token.
    Above(usize),
    /// Right before the token, on its line.
    Before(usize),
    /// At the end of the line that holds the token.
    Eol(usize),
    /// On its own line at the end of the text.
    End,
}

/// `canonical` (the canonical text of an edited document) with the comments of `original` (the text
/// the file had) put back next to the text they were attached to. With no comment in `original` the
/// result is `canonical` unchanged.
#[must_use]
pub fn carry_comments(original: &str, canonical: &str) -> Carried {
    let (otoks, comments) = scan(original);
    if comments.is_empty() {
        return Carried {
            text: canonical.to_owned(),
            comments: 0,
            moved: 0,
        };
    }
    let (ctoks, _) = scan(canonical);
    let a: Vec<&str> = otoks.iter().map(|t| t.text).collect();
    let b: Vec<&str> = ctoks.iter().map(|t| t.text).collect();
    let map = align(&a, &b);
    let mut moved = 0;
    // (offset in `canonical`, rank at that offset, sequence, text to insert)
    let mut inserts: Vec<(usize, u8, usize, String)> = Vec::new();
    for (seq, c) in comments.iter().enumerate() {
        let trailing = !c.newline_before && c.prev.is_some();
        let inline = !c.line && !c.newline_after && c.next.is_some();
        // The anchor: the original token and the way the comment hangs on it.
        let (place, exact) = if inline {
            resolve_forward(c.next, &map, &ctoks, Place::Before)
        } else if trailing {
            resolve_backward(c.prev, &map, Place::Eol)
        } else {
            resolve_forward(c.next, &map, &ctoks, Place::Above)
        };
        if !exact {
            moved += 1;
        }
        match place {
            Place::Above(t) => {
                let at = line_start(canonical, ctoks[t].start);
                let indent = line_indent(canonical, at);
                inserts.push((at, 0, seq, format!("{indent}{}\n", c.text)));
            }
            Place::Before(t) => inserts.push((ctoks[t].start, 1, seq, format!("{} ", c.text))),
            Place::Eol(t) => {
                let at = line_end(canonical, ctoks[t].end);
                // Block comments first, `//` comments last (each swallows the rest of its line).
                if c.line {
                    inserts.push((at, 3, seq, c.text.to_owned()));
                } else {
                    inserts.push((at, 2, seq, format!(" {}", c.text)));
                }
            }
            Place::End => {
                let lead = if canonical.is_empty() || canonical.ends_with('\n') {
                    ""
                } else {
                    "\n"
                };
                inserts.push((canonical.len(), 4, seq, format!("{lead}{}\n", c.text)));
            }
        }
    }
    inserts.sort_by_key(|(at, rank, seq, _)| (*at, *rank, *seq));
    let mut text =
        String::with_capacity(canonical.len() + inserts.iter().map(|i| i.3.len() + 1).sum::<usize>());
    let mut done = 0;
    let mut last_eol_line: Option<usize> = None;
    for (at, rank, _, s) in &inserts {
        text.push_str(&canonical[done..*at]);
        if *rank == 3 {
            // Only the first `//` at an end-of-line offset stays inline; each additional `//` at
            // that offset starts on its own indented line so it is not swallowed by the first
            // (ADR-13951).
            if last_eol_line == Some(*at) {
                let indent = line_indent(canonical, line_start(canonical, *at));
                text.push('\n');
                text.push_str(indent);
                text.push_str(s);
            } else {
                text.push(' ');
                text.push_str(s);
                last_eol_line = Some(*at);
            }
        } else {
            text.push_str(s);
        }
        done = *at;
    }
    text.push_str(&canonical[done..]);
    Carried {
        text,
        comments: comments.len(),
        moved,
    }
}

/// The place for a comment attached to the original token `from` and the ones after it: the first of
/// them that lines up with a canonical token, else the end of the text. `exact` is whether it is
/// `from` itself.
fn resolve_forward(
    from: Option<usize>,
    map: &[Option<usize>],
    ctoks: &[Tok<'_>],
    place: impl Fn(usize) -> Place,
) -> (Place, bool) {
    let Some(from) = from else {
        return (Place::End, true);
    };
    match map
        .iter()
        .enumerate()
        .skip(from)
        .find_map(|(q, m)| m.map(|m| (q, m)))
    {
        Some((q, m)) if m < ctoks.len() => (place(m), q == from),
        _ => (Place::End, false),
    }
}

/// The place for a comment attached to the original token `from` and the ones before it: the last of
/// them that lines up with a canonical token, else the top of the text.
fn resolve_backward(
    from: Option<usize>,
    map: &[Option<usize>],
    place: impl Fn(usize) -> Place,
) -> (Place, bool) {
    let Some(from) = from else {
        return (Place::End, true);
    };
    match (0..=from).rev().find_map(|q| map[q].map(|m| (q, m))) {
        Some((q, m)) => (place(m), q == from),
        // Nothing before it survived: the comment leads the first token that did.
        None => match map.iter().find_map(|m| *m) {
            Some(m) => (Place::Above(m), false),
            None => (Place::End, false),
        },
    }
}

/// What the forms say while a save would move comments (never that it drops them).
pub const MOVED_WARNING: &str = "Some of this file's comments sit on text an edit removed: a save keeps them beside the \
    nearest remaining text.";

/// What writing `canonical` over the file at `path` produces: `canonical` with the comments of the
/// file's current text carried (a file that cannot be read has none).
#[must_use]
pub fn carry_over_file(path: &std::path::Path, canonical: &str) -> Carried {
    match std::fs::read_to_string(path) {
        Ok(old) => carry_comments(&old, canonical),
        Err(_) => carry_comments("", canonical),
    }
}

/// How many comments of the file at `path` a save of `canonical` would move (see
/// [`Carried::moved`]).
#[must_use]
pub fn pending_moved(path: &std::path::Path, canonical: &str) -> usize {
    carry_over_file(path, canonical).moved
}

/// The offset of the start of the line that holds `at`.
fn line_start(text: &str, at: usize) -> usize {
    text[..at].rfind('\n').map_or(0, |n| n + 1)
}

/// The leading spaces and tabs of the line starting at `start`.
fn line_indent(text: &str, start: usize) -> &str {
    let bytes = text.as_bytes();
    let mut end = start;
    while end < bytes.len() && matches!(bytes[end], b' ' | b'\t') {
        end += 1;
    }
    &text[start..end]
}

/// The offset of the end of the line that holds `at` (before its `\r\n` or `\n`).
fn line_end(text: &str, at: usize) -> usize {
    let end = text[at..].find('\n').map_or(text.len(), |n| at + n);
    if end > at && text.as_bytes()[end - 1] == b'\r' {
        end - 1
    } else {
        end
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CANON: &str =
        "(\n    name: \"oak\",\n    height: 2.5,\n    items: [\n        1,\n        2,\n    ],\n)\n";

    #[test]
    fn no_comments_leaves_the_canonical_text_alone() {
        let r = carry_comments("(name: \"a\")", CANON);
        assert_eq!(r.text, CANON);
        assert_eq!((r.comments, r.moved), (0, 0));
    }

    #[test]
    fn an_unchanged_document_gets_its_comments_back_byte_for_byte() {
        let original = "// the oak\n(\n    name: \"oak\", // a tree\n    /* tall */ height: 2.5,\n    items: [\n        1,\n        // two comes next\n        2,\n    ],\n)\n// the end\n";
        let r = carry_comments(original, CANON);
        assert_eq!(r.text, original);
        assert_eq!((r.comments, r.moved), (5, 0));
    }

    #[test]
    fn a_value_edit_keeps_every_comment_beside_its_field() {
        let original = "// the oak\n(\n    name: \"oak\", // a tree\n    height: 2.5, // meters\n    items: [\n        1,\n        // two comes next\n        2,\n    ],\n)\n";
        let edited = CANON.replace("2.5", "9.75");
        let r = carry_comments(original, &edited);
        assert_eq!(
            r.text,
            "// the oak\n(\n    name: \"oak\", // a tree\n    height: 9.75, // meters\n    items: [\n        1,\n        // two comes next\n        2,\n    ],\n)\n"
        );
        assert_eq!(r.moved, 0);
    }

    #[test]
    fn an_added_list_entry_leaves_the_comments_where_they_were() {
        let original = "(\n    name: \"oak\",\n    height: 2.5,\n    items: [\n        1,\n        // two comes next\n        2,\n    ], // the list\n)\n";
        let edited = CANON.replace("        2,\n", "        2,\n        3,\n");
        let r = carry_comments(original, &edited);
        assert!(
            r.text
                .contains("        // two comes next\n        2,\n        3,\n"),
            "{}",
            r.text
        );
        assert!(r.text.contains("], // the list\n"), "{}", r.text);
        assert_eq!(r.moved, 0);
    }

    #[test]
    fn a_comment_on_a_removed_field_is_kept_next_to_what_remains() {
        let original = "(\n    name: \"oak\",\n    // how tall\n    height: 2.5, // meters\n    items: [\n        1,\n        2,\n    ],\n)\n";
        let edited = "(\n    name: \"oak\",\n    items: [\n        1,\n        2,\n    ],\n)\n";
        let r = carry_comments(original, edited);
        assert_eq!(comment_count(&r.text), 2, "{}", r.text);
        assert!(r.text.contains("// how tall"), "{}", r.text);
        assert!(r.text.contains("// meters"), "{}", r.text);
        // The text itself is the canonical text plus the comments.
        let without: String = r
            .text
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(without.contains("items: ["));
        assert_eq!(
            r.moved, 2,
            "both anchors (`height` and its comma) are gone: {}",
            r.text
        );
    }

    #[test]
    fn comment_markers_inside_strings_are_not_comments() {
        assert_eq!(
            comment_count("(a: \"x // y /* z\", b: r#\"// raw \"#, c: '/')"),
            0
        );
        assert_eq!(comment_count("(a: 1) /* /* nested */ still */ // tail"), 2);
    }

    #[test]
    fn the_carried_text_parses_the_same_value() {
        let original = "/* head */\n(name: \"oak\", /* a */ height: 2.5, // b\n items: [1, 2])\n";
        let edited = "(\n    name: \"elm\",\n    height: 2.5,\n    items: [\n        1,\n        2,\n        3,\n    ],\n)\n";
        let r = carry_comments(original, edited);
        let strip = |s: &str| {
            let (toks, _) = scan(s);
            toks.iter().map(|t| t.text.to_owned()).collect::<Vec<_>>()
        };
        assert_eq!(strip(&r.text), strip(edited), "{}", r.text);
        assert_eq!(comment_count(&r.text), 3);
    }

    #[test]
    fn a_trailing_comment_on_a_changed_value_stays_on_its_line() {
        let original = "(\n    a: 1, // one\n    b: 2, // two\n)\n";
        let edited = "(\n    a: 5,\n    b: 2,\n)\n";
        let r = carry_comments(original, edited);
        assert_eq!(r.text, "(\n    a: 5, // one\n    b: 2, // two\n)\n");
        assert_eq!(r.moved, 0);
    }

    #[test]
    fn a_huge_middle_falls_back_without_losing_comments() {
        let mut original = String::from("// top\n(\n");
        let mut edited = String::from("(\n");
        for i in 0..2500 {
            original.push_str(&format!("    a{i}: {i},\n"));
            edited.push_str(&format!("    b{i}: {i},\n"));
        }
        original.push_str(")\n// tail\n");
        edited.push_str(")\n");
        // The prefix `(` and suffix `)` match; the 2,500-line middles are 10,000 tokens each, so the
        // table limit is exceeded and the middle is unaligned.
        let r = carry_comments(&original, &edited);
        assert_eq!(comment_count(&r.text), 2);
        assert_eq!(r.comments, 2);
    }

    /// ADR-10209: a comment whose anchor an edit removed is kept as its own comment, not folded into
    /// another `//` comment. Both notes here are trailing line comments. Removing `height` leaves
    /// `// meters` with no surviving anchor, so it moves to the comma on the `name` line, which
    /// already carries `// the name`. A `//` comment runs to the end of the line, so the second
    /// marker has to be written on its own line or the next save no longer sees it.
    #[test]
    fn two_trailing_line_comments_stay_separate_when_a_field_is_removed() {
        let original = "(\n    name: \"oak\", // the name\n    height: 2.5, // meters\n)\n";
        let edited = "(\n    name: \"oak\",\n)\n";
        let r = carry_comments(original, edited);
        assert!(r.text.contains("// the name"), "{}", r.text);
        assert!(r.text.contains("// meters"), "{}", r.text);
        assert_eq!(
            comment_count(&r.text),
            r.comments,
            "a moved // comment was written into another // comment:\n{}",
            r.text
        );
        assert_eq!(
            r.text.lines().filter(|line| line.contains("//")).count(),
            2,
            "each // comment stays on its own line:\n{}",
            r.text
        );
        let again = carry_comments(&r.text, edited);
        assert_eq!(
            comment_count(&again.text),
            2,
            "the next save still has both comments:\n{}",
            again.text
        );
    }

    #[test]
    fn block_comment_stays_inline_while_colliding_line_comments_split() {
        let original = "(\n    name: \"oak\", // the name\n    height: 2.5, /* tall */\n    weight: 10.0, // kg\n    age: 40, // years\n)\n";
        let edited = "(\n    name: \"oak\",\n)\n";
        let r = carry_comments(original, edited);
        assert_eq!(r.comments, 4);
        assert_eq!(comment_count(&r.text), 4, "{}", r.text);
        assert!(
            r.text
                .lines()
                .any(|line| line.contains("name: \"oak\", /* tall */ // the name")),
            "block comment should stay inline before the first // comment:\n{}",
            r.text
        );
        assert!(r.text.contains("\n    // kg\n"), "{}", r.text);
        assert!(r.text.contains("\n    // years\n"), "{}", r.text);
        assert_eq!(
            r.text.lines().filter(|line| line.contains("//")).count(),
            3,
            "each // comment stays on its own line:\n{}",
            r.text
        );
        let again = carry_comments(&r.text, edited);
        assert_eq!(comment_count(&again.text), 4, "{}", again.text);
    }

    #[test]
    fn huge_unaligned_middle_keeps_every_trailing_line_comment_separate() {
        let mut original = String::from("(\n");
        let mut edited = String::from("(\n");
        for i in 0..2500 {
            let suffix = match i {
                0 => " // first",
                1250 => " // middle",
                2499 => " // last",
                _ => "",
            };
            original.push_str(&format!("    a{i}: {i},{suffix}\n"));
            edited.push_str(&format!("    b{i}: {i},\n"));
        }
        original.push_str(")\n");
        edited.push_str(")\n");
        let r = carry_comments(&original, &edited);
        assert_eq!(r.comments, 3);
        assert_eq!(comment_count(&r.text), 3, "{}", &r.text[..r.text.len().min(300)]);
        assert_eq!(
            r.text.lines().filter(|line| line.contains("//")).count(),
            3,
            "every trailing // comment in an unaligned middle stays on its own line"
        );
        let again = carry_comments(&r.text, &edited);
        assert_eq!(comment_count(&again.text), 3);
    }

    #[test]
    fn colliding_line_comments_without_trailing_newline_stay_separate() {
        let original = "(a: 1, // one\n b: 2, // two\n)\n// end\n";
        let edited = "(a: 1)";
        let r = carry_comments(original, edited);
        assert_eq!(r.comments, 3);
        assert_eq!(comment_count(&r.text), 3, "{}", r.text);
        assert_eq!(
            r.text.lines().filter(|line| line.contains("//")).count(),
            3,
            "{}",
            r.text
        );
        let strip = |s: &str| {
            let (toks, _) = scan(s);
            toks.iter().map(|t| t.text.to_owned()).collect::<Vec<_>>()
        };
        assert_eq!(strip(&r.text), strip(edited), "{}", r.text);
        let again = carry_comments(&r.text, edited);
        assert_eq!(comment_count(&again.text), 3, "{}", again.text);
    }
}
