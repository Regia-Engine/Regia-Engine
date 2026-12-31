// SPDX-License-Identifier: MPL-2.0
//! The project brief, `brief.md` at the project root (spec 146 § 3, ADR-16398).
//!
//! The file is plain Markdown. The engine reads ATX headings and does not interpret the body.
//! A missing file is an empty brief, not an error.

use std::io::Read;
use std::path::{Path, PathBuf};

use regia_app::prelude::*;
use serde_json::{Value, json};

use crate::protocol::{INVALID_PARAMS, RpcError};

/// Most bytes of `text` and of the heading parse `project.brief` returns.
pub const TEXT_CAP: usize = 64 * 1024;
/// Most bytes of brief text a hosted child line carries. Above this the line omits `text`.
pub const CHILD_TEXT_CAP: usize = 16 * 1024;
/// Most bytes `editor.brief_open` will show. Above this the method returns `brief_too_large`.
pub const TEXT_VIEW_LIMIT: usize = 1 << 20;
/// Most bytes read to hash a brief. A longer file is `brief_unreadable` and is not read.
pub const READ_CAP: u64 = 32 * 1024 * 1024;
/// Told to the caller when the project has no `brief.md`.
pub const CREATE_HINT: &str = "This project has no brief.md. Create one at the project root with the eight suggested headings, or press Create brief in the Agent panel.";
/// Child line sent once after `mode` when the child has accepted `brief`.
pub const KIND_BRIEF: &str = "brief";
/// Child line sent when the file's revision changes after [`KIND_BRIEF`].
pub const KIND_BRIEF_CHANGED: &str = "brief_changed";

/// One ATX heading and the text under it, up to the next ATX heading.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Section {
    /// Heading text with the surrounding spaces and a closing hash run removed.
    pub heading: String,
    /// Hash count, 1 through 6.
    pub level: u8,
    /// Body under the heading. Trailing newlines are removed.
    pub text: String,
}

/// A brief the caller can return. `exists` is false when the file is absent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BriefFile {
    /// Whether `brief.md` was read.
    pub exists: bool,
    /// The path that was opened, or the path that would have been opened.
    pub path: String,
    /// Length of the bytes that were hashed. Zero when the file is absent.
    pub bytes: u64,
    /// BLAKE3 of those bytes, hex of the first 16 bytes. Null when the file is absent.
    pub revision: Option<String>,
    /// ATX sections in the returned text.
    pub sections: Vec<Section>,
    /// File text, cut on a char boundary at the caller's cap.
    pub text: String,
    /// True when `text` is a prefix of the file.
    pub truncated: bool,
    /// Empty when the file was read. Create instructions when it is absent.
    pub hint: String,
}

impl BriefFile {
    /// The JSON object `project.brief` and `editor.brief_open` return.
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "exists": self.exists,
            "path": self.path,
            "bytes": self.bytes,
            "revision": self.revision,
            "sections": self.sections.iter().map(|section| json!({
                "heading": section.heading,
                "level": section.level,
                "text": section.text,
            })).collect::<Vec<_>>(),
            "text": self.text,
            "truncated": self.truncated,
            "hint": self.hint,
        })
    }
}

/// Why a brief could not be read. `Missing` is not a protocol error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BriefFail {
    /// No `brief.md` at the project root.
    Missing,
    /// Present, but not a regular UTF-8 file inside the read cap.
    Unreadable,
    /// Longer than the text view. Only `editor.brief_open` uses this.
    TooLarge,
}

/// The brief a hosted child line is built from. `text` is `None` when it is over [`CHILD_TEXT_CAP`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChildBody {
    /// Revision of the whole file that was hashed.
    pub revision: String,
    /// Full text when it fits in a child line. `None` means omit `text` and set `truncated`.
    pub text: Option<String>,
}

/// `project.brief`: the brief of the resolved project root.
///
/// # Errors
///
/// `brief_unreadable` when the file exists but cannot be used (see [`BriefFail::Unreadable`]).
pub fn project_brief(world: &World) -> Result<Value, RpcError> {
    read_project_brief(&crate::req_path::project_root(world))
}

/// `project.brief` for an explicit project root.
///
/// # Errors
///
/// As [`project_brief`].
pub fn read_project_brief(root: &Path) -> Result<Value, RpcError> {
    match load(root, TEXT_CAP, None) {
        Ok(file) => Ok(file.to_json()),
        Err(BriefFail::Missing) => Ok(missing(root).to_json()),
        Err(BriefFail::Unreadable | BriefFail::TooLarge) => Err(unreadable()),
    }
}

/// `{ exists, revision }` for `project.info`. Never fails the caller.
///
/// An absent root or a missing file is `exists` false. An unreadable file is `exists` true
/// and `revision` null.
#[must_use]
pub fn info_field(root: Option<&Path>) -> Value {
    let Some(root) = root else {
        return json!({"exists": false, "revision": Value::Null});
    };
    match read_bytes(root) {
        Ok(bytes) if std::str::from_utf8(&bytes).is_ok() => {
            json!({"exists": true, "revision": revision_hex(&bytes)})
        }
        Ok(_) | Err(BriefFail::Unreadable | BriefFail::TooLarge) => {
            json!({"exists": true, "revision": Value::Null})
        }
        Err(BriefFail::Missing) => json!({"exists": false, "revision": Value::Null}),
    }
}

/// The text view for `editor.brief_open`. Files over [`TEXT_VIEW_LIMIT`] are [`BriefFail::TooLarge`].
///
/// # Errors
///
/// [`BriefFail::Missing`], [`BriefFail::Unreadable`], or [`BriefFail::TooLarge`].
pub fn load_text_view(root: &Path) -> Result<BriefFile, BriefFail> {
    load(root, TEXT_VIEW_LIMIT, Some(TEXT_VIEW_LIMIT as u64))
}

/// The brief line body, or `Ok(None)` when the file is absent.
///
/// # Errors
///
/// [`BriefFail::Unreadable`] when the file cannot be used. The caller then sends no brief line.
pub fn child_body(root: &Path) -> Result<Option<ChildBody>, BriefFail> {
    match read_bytes(root) {
        Err(BriefFail::Missing) => Ok(None),
        Err(error) => Err(error),
        Ok(bytes) => {
            let text = std::str::from_utf8(&bytes).map_err(|_| BriefFail::Unreadable)?;
            let body = if text.len() > CHILD_TEXT_CAP {
                ChildBody {
                    revision: revision_hex(&bytes),
                    text: None,
                }
            } else {
                ChildBody {
                    revision: revision_hex(&bytes),
                    text: Some(text.to_owned()),
                }
            };
            Ok(Some(body))
        }
    }
}

/// One editor-to-child brief line. `text` `None` omits the body and sets `truncated` true.
#[must_use]
pub fn child_line(kind: &str, revision: &str, text: Option<&str>) -> Value {
    match text {
        Some(text) => json!({"kind": kind, "revision": revision, "text": text}),
        None => json!({"kind": kind, "revision": revision, "truncated": true}),
    }
}

/// Absolute path of a regular `brief.md`, for `REGIA_PROJECT_BRIEF`.
///
/// A missing file, a symlink, or anything that is not a regular file yields `None`. The path
/// is not canonicalized, so a later symlink swap is not followed.
#[must_use]
pub fn brief_env_path(root: &Path) -> Option<PathBuf> {
    let path = root.join("brief.md");
    let meta = std::fs::symlink_metadata(&path).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return None;
    }
    std::path::absolute(&path).ok()
}

fn missing(root: &Path) -> BriefFile {
    BriefFile {
        exists: false,
        path: root.join("brief.md").display().to_string(),
        bytes: 0,
        revision: None,
        sections: Vec::new(),
        text: String::new(),
        truncated: false,
        hint: CREATE_HINT.to_owned(),
    }
}

fn load(root: &Path, text_cap: usize, hard_limit: Option<u64>) -> Result<BriefFile, BriefFail> {
    let bytes = read_bytes_limited(root, hard_limit)?;
    let full = std::str::from_utf8(&bytes).map_err(|_| BriefFail::Unreadable)?;
    let (text, truncated) = prefix(full, text_cap);
    Ok(BriefFile {
        exists: true,
        path: root.join("brief.md").display().to_string(),
        bytes: bytes.len() as u64,
        revision: Some(revision_hex(&bytes)),
        sections: parse_sections(text),
        text: text.to_owned(),
        truncated,
        hint: String::new(),
    })
}

fn read_bytes(root: &Path) -> Result<Vec<u8>, BriefFail> {
    read_bytes_limited(root, None)
}

fn read_bytes_limited(root: &Path, hard_limit: Option<u64>) -> Result<Vec<u8>, BriefFail> {
    let path = root.join("brief.md");
    let meta = match std::fs::symlink_metadata(&path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Err(BriefFail::Missing),
        Err(_) => return Err(BriefFail::Unreadable),
    };
    let kind = meta.file_type();
    if kind.is_symlink() || !kind.is_file() {
        return Err(BriefFail::Unreadable);
    }
    let len = meta.len();
    if hard_limit.is_some_and(|limit| len > limit) {
        return Err(BriefFail::TooLarge);
    }
    if len > READ_CAP {
        return Err(BriefFail::Unreadable);
    }
    let file = crate::confined_fs::open(&path).map_err(|_| BriefFail::Unreadable)?;
    let mut limited = file.take(READ_CAP.saturating_add(1));
    let mut buf = Vec::new();
    limited.read_to_end(&mut buf).map_err(|_| BriefFail::Unreadable)?;
    if buf.len() as u64 != len || buf.len() as u64 > READ_CAP {
        return Err(BriefFail::Unreadable);
    }
    Ok(buf)
}

fn unreadable() -> RpcError {
    RpcError {
        code: INVALID_PARAMS,
        message: "brief.md cannot be read".to_owned(),
        data: Some(json!({
            "code": "F0002",
            "reason": "brief_unreadable",
            "hint": "see book/agents/project-brief.md",
        })),
    }
}

/// BLAKE3 of `bytes`, lowercase hex of the first 16 bytes.
#[must_use]
pub fn revision_hex(bytes: &[u8]) -> String {
    let hash = blake3::hash(bytes);
    let raw = hash.as_bytes();
    const NIBBLE: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(32);
    for byte in &raw[..16] {
        out.push(NIBBLE[(byte >> 4) as usize] as char);
        out.push(NIBBLE[(byte & 0x0f) as usize] as char);
    }
    out
}

/// The prefix of `text` of at most `cap` bytes, cut back to a char boundary.
fn prefix(text: &str, cap: usize) -> (&str, bool) {
    if text.len() <= cap {
        return (text, false);
    }
    let mut end = cap;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    (&text[..end], true)
}

/// ATX headings in `text`. Setext underlines stay in the body. Lines before the first
/// heading are not a section.
fn parse_sections(text: &str) -> Vec<Section> {
    let mut sections = Vec::new();
    let mut current: Option<Section> = None;
    let mut body = String::new();
    for line in text.split_inclusive('\n') {
        let bare = line.trim_end_matches(['\n', '\r']);
        if let Some((level, heading)) = atx_heading(bare) {
            if let Some(mut section) = current.take() {
                section.text = trim_newlines(&body);
                sections.push(section);
                body.clear();
            }
            current = Some(Section {
                heading,
                level,
                text: String::new(),
            });
        } else if current.is_some() {
            body.push_str(line);
        }
    }
    if let Some(mut section) = current {
        section.text = trim_newlines(&body);
        sections.push(section);
    }
    sections
}

fn trim_newlines(text: &str) -> String {
    text.trim_end_matches(['\n', '\r']).to_owned()
}

/// An ATX heading: 0 to 3 leading spaces, 1 to 6 hashes, then a space, a tab, or the end
/// of the line. A closing hash run counts only when a space precedes it.
fn atx_heading(line: &str) -> Option<(u8, String)> {
    let bytes = line.as_bytes();
    let mut index = 0;
    while index < bytes.len() && index < 3 && bytes[index] == b' ' {
        index += 1;
    }
    if index >= bytes.len() || bytes[index] != b'#' {
        return None;
    }
    let mut hashes: u8 = 0;
    while index < bytes.len() && bytes[index] == b'#' {
        if hashes == 6 {
            return None;
        }
        hashes += 1;
        index += 1;
    }
    if index == bytes.len() {
        return Some((hashes, String::new()));
    }
    if bytes[index] != b' ' && bytes[index] != b'\t' {
        return None;
    }
    Some((hashes, strip_closing(line[index..].trim())))
}

fn strip_closing(text: &str) -> String {
    let trimmed = text.trim_end();
    let without = trimmed.trim_end_matches('#');
    if without.len() < trimmed.len() && (without.ends_with(' ') || without.ends_with('\t')) {
        return without.trim_end().to_owned();
    }
    trimmed.to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_test_utils::TempDir;

    fn write_brief(dir: &Path, bytes: &[u8]) {
        regia_test_utils::write_atomic(&dir.join("brief.md"), bytes).expect("brief");
    }

    #[test]
    fn project_brief_of_a_missing_file_is_empty_and_names_the_hint() {
        let dir = TempDir::new("brief-missing");
        let value = read_project_brief(dir.path()).expect("missing is not an error");
        assert_eq!(value["exists"], false);
        assert!(value["revision"].is_null());
        assert_eq!(value["text"], "");
        assert_eq!(value["truncated"], false);
        assert_eq!(value["sections"].as_array().map(Vec::len), Some(0));
        assert_eq!(value["hint"], CREATE_HINT);
        let info = info_field(Some(dir.path()));
        assert_eq!(info["exists"], false);
        assert!(info["revision"].is_null());
        assert!(
            crate::schema::method("project.brief")
                .expect("schema")
                .result
                .contains("hint")
        );
    }

    #[test]
    fn headings_become_sections_and_the_revision_is_sixteen_bytes_of_hex() {
        let dir = TempDir::new("brief-sections");
        let text = "## Goal\n\nReach the gate.\n\n##Not a heading\n\nstays in the body\n\n=== \n\n## How the player wins\n\nOpen it.\n";
        write_brief(dir.path(), text.as_bytes());
        let value = read_project_brief(dir.path()).expect("read");
        assert_eq!(value["exists"], true);
        assert_eq!(value["hint"], "");
        assert_eq!(value["truncated"], false);
        assert_eq!(value["bytes"], text.len() as u64);
        let revision = value["revision"].as_str().expect("revision");
        assert_eq!(revision.len(), 32);
        assert!(revision.chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(revision, revision_hex(text.as_bytes()));
        let sections = value["sections"].as_array().expect("sections");
        assert_eq!(sections.len(), 2);
        assert_eq!(sections[0]["heading"], "Goal");
        assert_eq!(sections[0]["level"], 2);
        assert_eq!(
            sections[0]["text"],
            "\nReach the gate.\n\n##Not a heading\n\nstays in the body\n\n=== "
        );
        assert_eq!(sections[1]["heading"], "How the player wins");
        assert_eq!(sections[1]["text"], "\nOpen it.");
        let info = info_field(Some(dir.path()));
        assert_eq!(info["exists"], true);
        assert_eq!(info["revision"], revision);
    }

    #[test]
    fn a_hash_run_without_a_space_is_not_a_heading() {
        let sections = parse_sections("##Goal\n\n## Goal\n\nbody\n#### \n\nempty\n");
        assert_eq!(sections.len(), 2);
        assert_eq!(sections[0].heading, "Goal");
        assert_eq!(sections[0].text, "\nbody");
        assert_eq!(sections[1].heading, "");
        assert_eq!(sections[1].level, 4);
        assert_eq!(sections[1].text, "\nempty");
        let closed = parse_sections("## Goal ##\n\n## C#\n\nx\n");
        assert_eq!(closed[0].heading, "Goal");
        assert_eq!(closed[1].heading, "C#");
    }

    #[test]
    fn text_over_the_cap_is_cut_on_a_char_boundary() {
        let dir = TempDir::new("brief-cut");
        let mut text = "a".repeat(TEXT_CAP - 1);
        text.push('😀');
        write_brief(dir.path(), text.as_bytes());
        let value = read_project_brief(dir.path()).expect("read");
        assert_eq!(value["truncated"], true);
        assert_eq!(value["bytes"], text.len() as u64);
        let shown = value["text"].as_str().expect("text");
        assert!(shown.is_char_boundary(shown.len()));
        assert!(!shown.contains('😀'));
        assert_eq!(shown.len(), TEXT_CAP - 1);
        assert_eq!(value["revision"], revision_hex(text.as_bytes()));
    }

    #[test]
    fn a_directory_and_invalid_utf8_are_unreadable() {
        let dir = TempDir::new("brief-bad");
        std::fs::create_dir(dir.path().join("brief.md")).expect("dir");
        let error = read_project_brief(dir.path()).expect_err("directory");
        assert_eq!(
            error.data.as_ref().and_then(|d| d["reason"].as_str()),
            Some("brief_unreadable")
        );
        assert_eq!(info_field(Some(dir.path()))["exists"], true);
        assert!(info_field(Some(dir.path()))["revision"].is_null());
        std::fs::remove_dir(dir.path().join("brief.md")).expect("remove");
        write_brief(dir.path(), &[0xff, 0xfe]);
        assert!(read_project_brief(dir.path()).is_err());
        assert!(info_field(Some(dir.path()))["revision"].is_null());
    }

    #[test]
    fn a_file_over_the_read_cap_is_not_loaded() {
        let dir = TempDir::new("brief-huge");
        let file = std::fs::File::create(dir.path().join("brief.md")).expect("create");
        file.set_len(READ_CAP + 1).expect("len");
        let error = read_project_brief(dir.path()).expect_err("cap");
        assert_eq!(
            error.data.as_ref().and_then(|d| d["reason"].as_str()),
            Some("brief_unreadable")
        );
        assert_eq!(info_field(Some(dir.path()))["exists"], true);
        assert!(load_text_view(dir.path()).is_err());
        assert!(matches!(load_text_view(dir.path()), Err(BriefFail::TooLarge)));
    }

    #[test]
    fn the_text_view_rejects_over_one_mebibyte_and_returns_the_rest_whole() {
        let dir = TempDir::new("brief-view");
        let text = "b".repeat(TEXT_CAP + 8);
        write_brief(dir.path(), text.as_bytes());
        let view = load_text_view(dir.path()).expect("under the view limit");
        assert!(!view.truncated);
        assert_eq!(view.text, text);
        let file = std::fs::File::create(dir.path().join("brief.md")).expect("create");
        file.set_len((TEXT_VIEW_LIMIT as u64) + 1).expect("len");
        assert!(matches!(load_text_view(dir.path()), Err(BriefFail::TooLarge)));
        let agent = read_project_brief(dir.path()).expect("agent still hashes under the read cap");
        assert_eq!(agent["truncated"], true);
        assert_eq!(agent["bytes"], (TEXT_VIEW_LIMIT as u64) + 1);
    }

    #[test]
    fn a_child_line_omits_text_over_sixteen_kibibytes() {
        let small = child_line(KIND_BRIEF, "ab", Some("hello"));
        assert_eq!(small["text"], "hello");
        assert!(small.get("truncated").is_none());
        let dir = TempDir::new("brief-child");
        let text = "c".repeat(CHILD_TEXT_CAP + 1);
        write_brief(dir.path(), text.as_bytes());
        let body = child_body(dir.path()).expect("read").expect("present");
        assert!(body.text.is_none());
        let line = child_line(KIND_BRIEF_CHANGED, &body.revision, body.text.as_deref());
        assert_eq!(line["truncated"], true);
        assert!(line.get("text").is_none());
        assert_eq!(line["kind"], KIND_BRIEF_CHANGED);
    }

    #[test]
    fn the_env_path_is_absolute_only_for_a_regular_file() {
        let dir = TempDir::new("brief-env");
        assert!(brief_env_path(dir.path()).is_none());
        write_brief(dir.path(), b"# \n");
        let path = brief_env_path(dir.path()).expect("regular");
        assert!(path.is_absolute());
        assert!(path.ends_with("brief.md"));
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_is_unreadable_and_is_not_an_env_path() {
        let dir = TempDir::new("brief-link");
        write_brief(dir.path(), b"## Goal\n\nx\n");
        let linked = TempDir::new("brief-link-root");
        std::os::unix::fs::symlink(dir.path().join("brief.md"), linked.path().join("brief.md"))
            .expect("symlink");
        assert!(read_project_brief(linked.path()).is_err());
        assert!(brief_env_path(linked.path()).is_none());
        assert_eq!(info_field(Some(linked.path()))["exists"], true);
    }

    #[test]
    fn an_empty_file_has_a_revision_and_no_sections() {
        let dir = TempDir::new("brief-empty");
        write_brief(dir.path(), b"");
        let value = read_project_brief(dir.path()).expect("empty");
        assert_eq!(value["exists"], true);
        assert_eq!(value["bytes"], 0);
        assert_eq!(value["text"], "");
        assert_eq!(value["sections"].as_array().map(Vec::len), Some(0));
        assert_eq!(value["revision"], revision_hex(b""));
        let body = child_body(dir.path()).expect("child").expect("present");
        assert_eq!(body.text.as_deref(), Some(""));
    }
}
