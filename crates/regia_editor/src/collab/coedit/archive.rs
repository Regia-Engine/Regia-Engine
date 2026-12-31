// SPDX-License-Identifier: MPL-2.0
//! Session archives (spec 127 § 11.1): the opt-in session-log export read back as a read-only view.
//!
//! The archive is the `collab-session-log` v1 file itself; nothing new is written. Listing reads the
//! sessions directory's file names, opening parses one file by epoch with [`files::parse_export`],
//! and the rows are paged like the live log. The open archive is view state: it never replays an
//! edit, never opens a session and never touches the undo stack.

use std::path::Path;

use regia_agent::protocol::RpcError;
use regia_ecs::prelude::*;
use serde_json::{Value, json};

use super::agent::{error, fields, project_root};
use super::files::{self, ExportHeader};
use super::{LOG_ROWS, host::LogRow};

/// Refusal code: no archive has that epoch.
pub const ARCHIVE_MISSING: &str = "collab_archive_missing";
/// Refusal code: the file is not a readable session-log export of this version.
pub const ARCHIVE_INVALID: &str = "collab_archive_invalid";
/// Refusal code: the file is larger than [`MAX_ARCHIVE_BYTES`].
pub const ARCHIVE_TOO_LARGE: &str = "collab_archive_too_large";
/// Refusal code: `rows` was asked with no archive open.
pub const ARCHIVE_CLOSED: &str = "collab_archive_closed";

/// Largest archive file opened (bytes); the live log's 16,384 rows fit with room to spare.
pub const MAX_ARCHIVE_BYTES: u64 = 64 * 1024 * 1024;
/// Archives one listing names at most.
pub const MAX_LISTED: usize = 256;
/// Rows one `rows` call returns at most.
const MAX_PAGE: u64 = 256;
/// Rows returned when `count` is omitted.
const DEFAULT_PAGE: u64 = 64;

/// One listed archive.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArchiveEntry {
    /// Session epoch (the file stem).
    pub epoch: u64,
    /// File size in bytes.
    pub bytes: u64,
}

/// An opened archive: the export's header and rows, as read.
#[derive(Clone, Debug, PartialEq)]
pub struct OpenArchive {
    /// Header line.
    pub header: ExportHeader,
    /// Every row, in file order.
    pub rows: Vec<LogRow>,
    /// Whether formatting `header` and `rows` again gives the file's exact bytes.
    pub canonical: bool,
}

/// The editor's archive view: the last listing and the open archive. View state only.
#[derive(Resource, Debug, Default)]
pub struct ArchiveView {
    /// Archives named by the last listing, newest first.
    pub listing: Vec<ArchiveEntry>,
    /// Whether the last listing stopped at [`MAX_LISTED`].
    pub truncated: bool,
    /// Whether a listing has been read since the view was created.
    pub listed: bool,
    /// The open archive.
    pub open: Option<OpenArchive>,
}

fn sessions_dir(project: &Path) -> std::path::PathBuf {
    files::collab_dir(project).join("sessions")
}

/// The archives under `<project>/.regia/collab/sessions/`: decimal-`u64` stems with the `jsonl`
/// extension, newest epoch first, at most [`MAX_LISTED`]; the flag says whether more exist.
///
/// # Errors
/// `collab_io` when the directory exists but cannot be read.
pub fn list(project: &Path) -> Result<(Vec<ArchiveEntry>, bool), RpcError> {
    let dir = sessions_dir(project);
    let read = match std::fs::read_dir(&dir) {
        Ok(read) => read,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((Vec::new(), false)),
        Err(e) => return Err(error(files::IO, &format!("{}: {e}", dir.display()))),
    };
    let mut entries = Vec::new();
    for entry in read.flatten() {
        let path = entry.path();
        if path.extension().is_none_or(|ext| ext != "jsonl") {
            continue;
        }
        let Some(epoch) = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .and_then(canonical_epoch)
        else {
            continue;
        };
        // `DirEntry::metadata` may follow a link. Stat the name itself and skip links.
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_file() {
            continue;
        }
        entries.push(ArchiveEntry {
            epoch,
            bytes: meta.len(),
        });
    }
    entries.sort_by_key(|entry| std::cmp::Reverse(entry.epoch));
    let truncated = entries.len() > MAX_LISTED;
    entries.truncate(MAX_LISTED);
    Ok((entries, truncated))
}

/// A stem that is the canonical decimal spelling of a `u64` (`"12"`, `"0"`, not `"0012"`).
fn canonical_epoch(stem: &str) -> Option<u64> {
    if stem.is_empty() || !stem.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    // "0" is canonical. "00" and "0012" are not the file name `open` reads.
    if stem.len() > 1 && stem.as_bytes()[0] == b'0' {
        return None;
    }
    stem.parse().ok()
}

fn too_large(len: u64) -> RpcError {
    error(
        ARCHIVE_TOO_LARGE,
        &format!("The archive is {len} bytes; at most {MAX_ARCHIVE_BYTES} are read."),
    )
}

fn missing(epoch: u64) -> RpcError {
    error(ARCHIVE_MISSING, &format!("No archive for epoch {epoch}."))
}

/// The regular file `<project>/.regia/collab/sessions/<epoch>.jsonl`.
///
/// A symbolic link is refused before its target is opened, and the resolved path has to stay
/// inside the sessions directory. Callers pass an epoch, never a path.
///
/// # Errors
/// `collab_archive_missing`, `collab_archive_too_large`, `collab_archive_invalid` or `collab_io`.
fn regular_archive(project: &Path, epoch: u64) -> Result<std::path::PathBuf, RpcError> {
    let dir = sessions_dir(project);
    let path = dir.join(format!("{epoch}.jsonl"));
    let meta = match std::fs::symlink_metadata(&path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(error(ARCHIVE_INVALID, "The archive file is a symbolic link."));
        }
        Ok(meta) if meta.is_file() => meta,
        Ok(_) => return Err(missing(epoch)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(missing(epoch)),
        Err(e) => return Err(error(files::IO, &format!("{}: {e}", path.display()))),
    };
    if meta.len() > MAX_ARCHIVE_BYTES {
        return Err(too_large(meta.len()));
    }
    let file = path
        .canonicalize()
        .map_err(|e| error(files::IO, &format!("{}: {e}", path.display())))?;
    let root = dir
        .canonicalize()
        .map_err(|e| error(files::IO, &format!("{}: {e}", dir.display())))?;
    if file.parent() != Some(root.as_path()) {
        return Err(error(
            ARCHIVE_INVALID,
            "The archive path leaves the sessions directory.",
        ));
    }
    let confirmed = std::fs::symlink_metadata(&file)
        .map_err(|e| error(files::IO, &format!("{}: {e}", file.display())))?;
    if confirmed.file_type().is_symlink() || !confirmed.is_file() {
        return Err(error(ARCHIVE_INVALID, "The archive file is a symbolic link."));
    }
    if confirmed.len() > MAX_ARCHIVE_BYTES {
        return Err(too_large(confirmed.len()));
    }
    Ok(file)
}

/// Reads and checks the archive of `epoch`.
///
/// # Errors
/// `collab_archive_missing`, `collab_archive_too_large`, `collab_archive_invalid` or `collab_io`.
pub fn open(project: &Path, epoch: u64) -> Result<OpenArchive, RpcError> {
    let path = regular_archive(project, epoch)?;
    let bytes = std::fs::read(&path).map_err(|e| error(files::IO, &format!("{}: {e}", path.display())))?;
    let read_len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    if read_len > MAX_ARCHIVE_BYTES {
        return Err(too_large(read_len));
    }
    let text =
        String::from_utf8(bytes).map_err(|_| error(ARCHIVE_INVALID, "The archive is not UTF-8 text."))?;
    let (header, rows) = files::parse_export(&text).map_err(|e| error(ARCHIVE_INVALID, &e))?;
    if header.epoch != epoch {
        return Err(error(
            ARCHIVE_INVALID,
            &format!("The archive file of epoch {epoch} holds epoch {}.", header.epoch),
        ));
    }
    if rows.len() > LOG_ROWS {
        return Err(error(
            ARCHIVE_INVALID,
            &format!(
                "The archive holds {} rows; a session log holds at most {LOG_ROWS}.",
                rows.len()
            ),
        ));
    }
    let canonical = files::format_export(&header, &rows) == text;
    Ok(OpenArchive {
        header,
        rows,
        canonical,
    })
}

/// Rows of `archive` with `seq >= from`, optionally of one author, at most `count`.
#[must_use]
pub fn page(archive: &OpenArchive, from: u64, count: usize, author: Option<u64>) -> Vec<LogRow> {
    archive
        .rows
        .iter()
        .filter(|row| row.seq >= from && author.is_none_or(|author| row.author == author))
        .take(count)
        .cloned()
        .collect()
}

fn unsigned(params: &Value, key: &str) -> Result<Option<u64>, RpcError> {
    match params.get(key) {
        None => Ok(None),
        Some(value) => value.as_u64().map(Some).ok_or_else(|| {
            error(
                "collab_bad_params",
                &format!("{key} must be a non-negative integer."),
            )
        }),
    }
}

fn header_json(header: &ExportHeader) -> Value {
    serde_json::to_value(header).unwrap_or(Value::Null)
}

/// `editor.collab_archive { action: list | open | rows | close, epoch, from, count, author }`.
///
/// # Errors
/// `collab_bad_params`, `collab_no_project`, `collab_io` and the `collab_archive_*` codes.
pub fn archive(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let action = params
        .get("action")
        .and_then(Value::as_str)
        .ok_or_else(|| error("collab_bad_params", "action must be list, open, rows or close."))?;
    match action {
        "list" => {
            fields(params, &["action"])?;
            let project =
                project_root(world).ok_or_else(|| error(files::NO_PROJECT, "No project is open."))?;
            let (listing, truncated) = list(&project)?;
            let archives: Vec<Value> = listing
                .iter()
                .map(|entry| {
                    json!({
                        "epoch": entry.epoch,
                        "path": format!(".regia/collab/sessions/{}.jsonl", entry.epoch),
                        "bytes": entry.bytes,
                    })
                })
                .collect();
            let mut view = world.get_resource_or_insert_with(ArchiveView::default);
            view.listing = listing;
            view.truncated = truncated;
            view.listed = true;
            Ok(json!({"applied": false, "archives": archives, "truncated": truncated}))
        }
        "open" => {
            fields(params, &["action", "epoch"])?;
            let epoch =
                unsigned(params, "epoch")?.ok_or_else(|| error("collab_bad_params", "open needs epoch."))?;
            let project =
                project_root(world).ok_or_else(|| error(files::NO_PROJECT, "No project is open."))?;
            let opened = open(&project, epoch)?;
            let answer = json!({
                "applied": false,
                "epoch": opened.header.epoch,
                "header": header_json(&opened.header),
                "rows": opened.rows.len(),
                "canonical": opened.canonical,
            });
            world.get_resource_or_insert_with(ArchiveView::default).open = Some(opened);
            Ok(answer)
        }
        "rows" => {
            fields(params, &["action", "from", "count", "author"])?;
            let from = unsigned(params, "from")?.unwrap_or(1);
            let count = match unsigned(params, "count")? {
                None => DEFAULT_PAGE,
                Some(count) if (1..=MAX_PAGE).contains(&count) => count,
                Some(_) => return Err(error("collab_bad_params", "count must be 1 to 256.")),
            };
            let author = unsigned(params, "author")?;
            let Some(opened) = world
                .get_resource::<ArchiveView>()
                .and_then(|view| view.open.as_ref())
            else {
                return Err(error(ARCHIVE_CLOSED, "No archive is open; open one first."));
            };
            let rows = page(opened, from, usize::try_from(count).unwrap_or(usize::MAX), author);
            Ok(json!({
                "applied": false,
                "epoch": opened.header.epoch,
                "seq": opened.header.seq,
                "first": opened.header.first,
                "rows": rows,
            }))
        }
        "close" => {
            fields(params, &["action"])?;
            let closed = world
                .get_resource_mut::<ArchiveView>()
                .is_some_and(|mut view| view.open.take().is_some());
            Ok(json!({"applied": false, "closed": closed}))
        }
        _ => Err(error(
            "collab_bad_params",
            "action must be list, open, rows or close.",
        )),
    }
}
