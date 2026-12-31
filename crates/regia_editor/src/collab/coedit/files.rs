// SPDX-License-Identifier: MPL-2.0
//! Opt-in versioned co-editing session log.
use super::{Refusal, frame::Document, host::LogRow};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
/// Session log schema version.
pub const COLLAB_SESSION_LOG_FORMAT_VERSION: u32 = 1;
/// Kind discriminator in the export header.
pub const EXPORT_KIND: &str = "regia.collab.session_log";
/// Export requires an open project.
pub const NO_PROJECT: &str = "collab_no_project";
/// A session file could not be read or written.
pub const IO: &str = "collab_io";
/// Local project directory for collaboration state.
pub fn collab_dir(project: &Path) -> PathBuf {
    project.join(".regia/collab")
}
/// First line (header) of `.regia/collab/sessions/<epoch>.jsonl` (`collab-session-log`, v1).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExportHeader {
    /// [`COLLAB_SESSION_LOG_FORMAT_VERSION`].
    pub format_version: u32,
    /// Always [`EXPORT_KIND`] (`"regia.collab.session_log"`).
    pub kind: String,
    /// Session epoch.
    pub epoch: u64,
    /// Project name.
    pub project: String,
    /// Level id.
    pub level: String,
    /// Latest commit sequence at export time.
    pub seq: u64,
    /// First held sequence in the exported rows.
    pub first: Option<u64>,
    /// Number of [`LogRow`] lines following the header.
    pub rows: usize,
}

/// `<project>/.regia/collab/sessions/<epoch>.jsonl`.
#[must_use]
pub fn export_path(project: &Path, epoch: u64) -> PathBuf {
    collab_dir(project)
        .join("sessions")
        .join(format!("{epoch}.jsonl"))
}

/// Formats a session-log export header and rows as deterministic JSONL text.
#[must_use]
pub fn format_export(header: &ExportHeader, rows: &[LogRow]) -> String {
    let mut text = serde_json::to_string(header).unwrap_or_default();
    text.push('\n');
    for row in rows {
        if let Ok(line) = serde_json::to_string(row) {
            text.push_str(&line);
            text.push('\n');
        }
    }
    text
}

/// Parses a `.regia/collab/sessions/<epoch>.jsonl` export.
///
/// # Errors
/// A JSON, version, kind or row-count mismatch error.
pub fn parse_export(text: &str) -> Result<(ExportHeader, Vec<LogRow>), String> {
    let mut lines = text.lines().filter(|line| !line.trim().is_empty());
    let Some(first_line) = lines.next() else {
        return Err("empty session-log export".into());
    };
    #[derive(Deserialize)]
    struct Version {
        format_version: u32,
    }
    if let Ok(Version { format_version }) = serde_json::from_str::<Version>(first_line)
        && format_version > COLLAB_SESSION_LOG_FORMAT_VERSION
    {
        return Err(format!(
            "format_version {format_version} is newer than {COLLAB_SESSION_LOG_FORMAT_VERSION}"
        ));
    }
    let header: ExportHeader = serde_json::from_str(first_line).map_err(|e| e.to_string())?;
    if header.format_version == 0 || header.format_version > COLLAB_SESSION_LOG_FORMAT_VERSION {
        return Err(format!(
            "format_version {} is unsupported (reads up to {COLLAB_SESSION_LOG_FORMAT_VERSION})",
            header.format_version
        ));
    }
    if header.kind != EXPORT_KIND {
        return Err(format!("unexpected session-log export kind {:?}", header.kind));
    }
    if header.rows > super::LOG_ROWS {
        return Err("too many session log rows".into());
    }
    let mut rows = Vec::new();
    for line in lines {
        if rows.len() >= header.rows {
            return Err("session log exceeds declared count".into());
        }
        let row: LogRow = serde_json::from_str(line).map_err(|e| e.to_string())?;
        rows.push(row);
    }
    if rows.len() != header.rows {
        return Err(format!(
            "session-log row count mismatch: header claims {}, found {}",
            header.rows,
            rows.len()
        ));
    }
    Ok((header, rows))
}

/// Registered migration source versions for `collab-session-log` (none at v1).
#[must_use]
pub fn session_log_migration_sources() -> Vec<u32> {
    Vec::new()
}

/// Serde schema fingerprint for `.regia/collab/sessions/<epoch>.jsonl` (`collab-session-log`).
#[must_use]
pub fn session_log_schema_fingerprint() -> String {
    regia_core::schema::join_field_lists(&[
        regia_core::schema::serde_field_names::<ExportHeader>(),
        regia_core::schema::serde_field_names::<LogRow>(),
    ])
}

/// The export's text: a header line, then one line per held log row. Rows carry sequence,
/// author, method, affected GUIDs, outcome and the compensated request id; never property
/// values or asset bytes.
#[must_use]
pub fn export_text(epoch: u64, document: &Document, seq: u64, rows: &[LogRow]) -> String {
    let header = ExportHeader {
        format_version: COLLAB_SESSION_LOG_FORMAT_VERSION,
        kind: EXPORT_KIND.to_owned(),
        epoch,
        project: document.project.clone(),
        level: document.level.clone(),
        seq,
        first: rows.first().map(|r| r.seq),
        rows: rows.len(),
    };
    format_export(&header, rows)
}

/// Writes the export atomically (temporary file, then rename) and returns its path and row
/// count.
///
/// # Errors
///
/// `collab_io` when the directory or file cannot be written.
pub fn write_export(
    project: &Path,
    epoch: u64,
    document: &Document,
    seq: u64,
    rows: &[LogRow],
) -> Result<(PathBuf, usize), Refusal> {
    let path = export_path(project, epoch);
    let text = export_text(epoch, document, seq, rows);
    crate::atomic_write::write_atomic(&path, text.as_bytes()).map_err(|e| Refusal::new(IO, e))?;
    Ok((path, rows.len()))
}
