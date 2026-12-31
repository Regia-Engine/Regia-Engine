// SPDX-License-Identifier: MPL-2.0
//! The source scanner the editor-localization tests share (`docs/specs/126-editor-localization.md`
//! §§ 6.1 and 13): it reads the non-test code of `crates/regia_editor/src` through the agent parity
//! scan's [`non_test_sources`] (comments and `#[cfg(test)]` items blanked, offsets kept), then reads
//! literals from the original text.

#![allow(dead_code)] // each test target uses its own half

use std::path::Path;

use regia_editor::agent_parity::{SourceFile, non_test_sources};

/// One `tr!` or `ed_str!` call.
#[derive(Debug, Clone)]
pub struct KeyedCall {
    /// File relative to `src`.
    pub file: String,
    /// 1-based line of the call.
    pub line: usize,
    /// The key.
    pub key: String,
    /// The English source text.
    pub en: String,
    /// Translator notes (`// l10n-note: …` lines directly above the call's line).
    pub notes: Vec<String>,
}

/// One text call whose text argument is a literal (a site the ratchet counts).
#[derive(Debug, Clone)]
pub struct Unkeyed {
    /// File relative to `src`.
    pub file: String,
    /// 1-based line.
    pub line: usize,
    /// Byte offset of the argument in the file.
    pub start: usize,
    /// Byte offset just after the literal (or after the `format!("…"` literal).
    pub end: usize,
    /// The call name.
    pub call: String,
    /// Whether the argument is `format!("…"…)` (arguments follow the literal).
    pub format: bool,
    /// The literal's value.
    pub literal: String,
    /// A trailing `// l10n: verbatim` comment is on the line.
    pub verbatim: bool,
}

/// The top-level module a file belongs to: `anim/graph.rs` → `anim`, `outliner.rs` → `outliner`.
pub fn module_of(file: &str) -> String {
    let first = file.split('/').next().unwrap_or(file);
    first.strip_suffix(".rs").unwrap_or(first).to_owned()
}

/// The key prefix of a module: `ed-` + the module with `_` → `-`.
pub fn module_prefix(module: &str) -> String {
    format!("ed-{}-", module.replace('_', "-"))
}

fn skip_ws(text: &[u8], mut i: usize) -> usize {
    while i < text.len() && text[i].is_ascii_whitespace() {
        i += 1;
    }
    i
}

/// Parses a string literal starting at `text[i]` (`"…"`, `r"…"`, `r#"…"#`). Returns the value and
/// the offset after it.
pub fn parse_literal(text: &str, i: usize) -> Option<(String, usize)> {
    let bytes = text.as_bytes();
    if bytes.get(i) == Some(&b'r') {
        let mut j = i + 1;
        let mut hashes = 0;
        while bytes.get(j) == Some(&b'#') {
            hashes += 1;
            j += 1;
        }
        if bytes.get(j) != Some(&b'"') {
            return None;
        }
        let closer = format!("\"{}", "#".repeat(hashes));
        let body = j + 1;
        let end = body + text[body..].find(&closer)?;
        return Some((text[body..end].to_owned(), end + closer.len()));
    }
    if bytes.get(i) != Some(&b'"') {
        return None;
    }
    let mut out = String::new();
    let mut j = i + 1;
    while j < bytes.len() {
        match bytes[j] {
            b'"' => return Some((out, j + 1)),
            b'\\' => {
                let next = *bytes.get(j + 1)?;
                match next {
                    b'n' => out.push('\n'),
                    b't' => out.push('\t'),
                    b'r' => out.push('\r'),
                    b'0' => out.push('\0'),
                    b'\\' => out.push('\\'),
                    b'"' => out.push('"'),
                    b'\'' => out.push('\''),
                    b'x' => {
                        let hex = text.get(j + 2..j + 4)?;
                        out.push(char::from(u8::from_str_radix(hex, 16).ok()?));
                        j += 2;
                    }
                    b'u' => {
                        let close = j + text[j..].find('}')?;
                        let hex = text.get(j + 3..close)?;
                        out.push(char::from_u32(
                            u32::from_str_radix(&hex.replace('_', ""), 16).ok()?,
                        )?);
                        j = close - 1;
                    }
                    b'\n' | b'\r' => {
                        let mut k = j + 2;
                        while k < bytes.len() && bytes[k].is_ascii_whitespace() {
                            k += 1;
                        }
                        j = k - 2;
                    }
                    _ => return None,
                }
                j += 2;
            }
            _ => {
                let c = text[j..].chars().next()?;
                out.push(c);
                j += c.len_utf8();
            }
        }
    }
    None
}

fn line_of(text: &str, at: usize) -> usize {
    text.as_bytes()[..at].iter().filter(|b| **b == b'\n').count() + 1
}

fn is_ident(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// Every `tr!(key, en …)` and `ed_str!(key, en)` call of the non-test sources.
pub fn keyed_calls(src: &Path) -> Vec<KeyedCall> {
    let mut out = Vec::new();
    for source in non_test_sources(src).expect("read sources") {
        for name in ["tr!", "ed_str!"] {
            let mut from = 0;
            while let Some(rel) = source.masked[from..].find(name) {
                let at = from + rel;
                from = at + name.len();
                if at > 0 && is_ident(source.masked.as_bytes()[at - 1]) {
                    continue;
                }
                let bytes = source.masked.as_bytes();
                let open = skip_ws(bytes, at + name.len());
                if !matches!(bytes.get(open), Some(b'(' | b'[' | b'{')) {
                    continue;
                }
                let Some((key, after_key)) = parse_literal(&source.text, skip_ws(bytes, open + 1)) else {
                    continue;
                };
                let comma = skip_ws(bytes, after_key);
                if bytes.get(comma) != Some(&b',') {
                    continue;
                }
                let Some((en, _)) = parse_literal(&source.text, skip_ws(bytes, comma + 1)) else {
                    continue;
                };
                let line = line_of(&source.text, at);
                out.push(KeyedCall {
                    file: source.file.clone(),
                    line,
                    key,
                    en,
                    notes: notes_above(&source, line),
                });
            }
        }
    }
    out.sort_by(|a, b| (&a.file, a.line).cmp(&(&b.file, b.line)));
    out
}

fn notes_above(source: &SourceFile, line: usize) -> Vec<String> {
    let lines: Vec<&str> = source.text.lines().collect();
    let mut notes = Vec::new();
    let mut at = line.saturating_sub(1);
    while at > 0 {
        let above = lines[at - 1].trim();
        match above.strip_prefix("// l10n-note:") {
            Some(note) => notes.push(note.trim().to_owned()),
            None => break,
        }
        at -= 1;
    }
    notes.reverse();
    notes
}

/// The text calls the ratchet counts: `(call name, text argument index, is a method)`.
const METHODS: &[(&str, usize)] = &[
    ("label", 0),
    ("button", 0),
    ("small_button", 0),
    ("heading", 0),
    ("checkbox", 1),
    ("radio", 1),
    ("radio_value", 2),
    ("selectable_label", 1),
    ("selectable_value", 2),
    ("toggle_value", 1),
    ("menu_button", 0),
    ("collapsing", 0),
    ("on_hover_text", 0),
    ("on_disabled_hover_text", 0),
    ("on_hover_text_at_pointer", 0),
    ("hint_text", 0),
    ("weak", 0),
    ("strong", 0),
    ("small", 0),
    ("monospace", 0),
    ("link", 0),
    ("hyperlink_to", 0),
    ("text", 0),
    ("colored_label", 1),
    ("selected_text", 0),
];

/// Constructors and helper functions: `(path suffix before the paren, argument index)`.
const PATHS: &[(&str, usize)] = &[
    ("RichText::new", 0),
    ("Window::new", 0),
    ("CollapsingHeader::new", 0),
    ("Button::new", 0),
    ("Label::new", 0),
    ("Checkbox::new", 1),
    ("SelectableLabel::new", 1),
    ("ComboBox::from_label", 0),
    ("a11y_audit::name", 2),
    ("a11y_audit::glyph_button", 2),
    ("a11y_audit::bare_checkbox", 2),
    ("a11y_audit::spoken_only", 2),
    ("a11y_audit::warning_glyph", 2),
    ("a11y_audit::named_drag_value", 1),
    // The themed controls of `icons` and `controls`.
    ("icon_button", 3),
    ("icon_only_button", 3),
    ("controls::button", 2),
    ("controls::text_field", 2),
    // The `agent_parity` action helpers that take display text (spec 126 § 13.1, ADR-10810).
    ("action_button_text", 2),
    ("action_selectable", 2),
    ("action_bare_checkbox", 3),
];

/// Splits the argument list that opens at `open` (a `(`) into top-level argument spans in the
/// masked text. `None` when the parentheses do not balance.
fn arg_spans(masked: &str, open: usize) -> Option<Vec<(usize, usize)>> {
    let bytes = masked.as_bytes();
    let mut depth = 0usize;
    let mut spans = Vec::new();
    let mut start = open + 1;
    let mut i = open;
    while i < bytes.len() {
        match bytes[i] {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => {
                depth -= 1;
                if depth == 0 {
                    spans.push((start, i));
                    return Some(spans);
                }
            }
            b',' if depth == 1 => {
                spans.push((start, i));
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// Whether `literal` has a Unicode letter outside `{…}` placeables (a glyph-only text is exempt).
pub fn has_letter(literal: &str) -> bool {
    let mut depth = 0;
    for c in literal.chars() {
        match c {
            '{' => depth += 1,
            '}' if depth > 0 => depth -= 1,
            c if depth == 0 && c.is_alphabetic() => return true,
            _ => {}
        }
    }
    false
}

/// The un-keyed literal sites of the non-test sources (exempt glyph-only texts left out); a site
/// with a `// l10n: verbatim` comment is returned with `verbatim` set.
pub fn unkeyed_sites(src: &Path) -> Vec<Unkeyed> {
    let mut out = Vec::new();
    for source in non_test_sources(src).expect("read sources") {
        let masked = source.masked.as_str();
        let bytes = masked.as_bytes();
        let mut found: Vec<(usize, String, usize)> = Vec::new();
        for &(name, arg) in METHODS {
            let pat = format!("{name}(");
            let mut from = 0;
            while let Some(rel) = masked[from..].find(&pat) {
                let at = from + rel;
                from = at + pat.len();
                let head = masked[..at].trim_end();
                if !head.ends_with('.') {
                    continue;
                }
                found.push((at + name.len(), name.to_owned(), arg));
            }
        }
        for &(name, arg) in PATHS {
            let pat = format!("{name}(");
            let mut from = 0;
            while let Some(rel) = masked[from..].find(&pat) {
                let at = from + rel;
                from = at + pat.len();
                if at > 0 && is_ident(bytes[at - 1]) {
                    continue;
                }
                found.push((at + name.len(), name.to_owned(), arg));
            }
        }
        found.sort();
        for (open, call, arg) in found {
            let Some(spans) = arg_spans(masked, open) else {
                continue;
            };
            let Some(&(s, _)) = spans.get(arg) else { continue };
            let start = skip_ws(bytes, s);
            let mut cursor = start;
            if bytes.get(cursor) == Some(&b'&') {
                cursor = skip_ws(bytes, cursor + 1);
            }
            let mut format = false;
            if masked[cursor..].starts_with("format!(") {
                format = true;
                cursor = skip_ws(bytes, cursor + "format!(".len());
            }
            let Some((literal, end)) = parse_literal(&source.text, cursor) else {
                continue;
            };
            if !has_letter(&literal) {
                continue;
            }
            let line = line_of(&source.text, start);
            let line_text = source.text.lines().nth(line - 1).unwrap_or_default();
            out.push(Unkeyed {
                file: source.file.clone(),
                line,
                start,
                end,
                call,
                format,
                literal,
                verbatim: line_text.trim_end().ends_with("// l10n: verbatim"),
            });
        }
    }
    out.sort_by(|a, b| (&a.file, a.start).cmp(&(&b.file, b.start)));
    out.dedup_by(|a, b| a.file == b.file && a.start == b.start);
    out
}
