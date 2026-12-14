// SPDX-License-Identifier: MPL-2.0
//! Local JSON export of log records for a cook-closure consumer.
//!
//! The field names follow the OpenTelemetry log data model
//! (<https://opentelemetry.io/docs/specs/otel/logs/data-model/>): `observed_time_unix_nano`
//! is `unix_ms` times 1_000_000, `severity_number` is the table at
//! <https://opentelemetry.io/docs/specs/otel/logs/data-model/#field-severitynumber>
//! (TRACE 1, DEBUG 5, INFO 9, WARN 13, ERROR 17, unspecified 0), `level` is SeverityText,
//! `target` is the instrumentation scope name and `message` is the body. Session, peer,
//! tick and sequence are attributes the emitter stored. They are JSON null when unknown.
//! This module writes a file. It does not open a network connection and it does not
//! depend on an OpenTelemetry crate.

use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use super::ring::{LogCompleteness, LogContext, LogRecord};

/// Schema name of [`export_json`].
pub const EXPORT_SCHEMA: &str = "regia.log.records.v1";

/// OpenTelemetry SeverityNumber for a ring level name. Unknown text is 0.
#[must_use]
pub fn severity_number(level: &str) -> u32 {
    match level {
        "TRACE" => 1,
        "DEBUG" => 5,
        "INFO" => 9,
        "WARN" => 13,
        "ERROR" => 17,
        _ => 0,
    }
}

/// `unix_ms` as Unix nanoseconds, saturating at `u64::MAX`.
#[must_use]
pub fn observed_time_unix_nano(unix_ms: u64) -> u64 {
    unix_ms.saturating_mul(1_000_000)
}

/// One JSON document of `records` in a stable field order.
///
/// The body is the message string. A newline inside it stays inside that string.
/// Text fields redact local network identifiers; numeric correlation and field order remain intact.
#[must_use]
pub fn export_json(records: &[LogRecord]) -> String {
    let mut out = String::from("{\"schema\":\"");
    out.push_str(EXPORT_SCHEMA);
    out.push_str("\",\"records\":[");
    for (index, record) in records.iter().enumerate() {
        if index > 0 {
            out.push(',');
        }
        write_record(&mut out, record);
    }
    out.push_str("]}");
    out
}

/// Writes [`export_json`] to `path` by creating a sibling partial file, syncing it and renaming.
///
/// The partial name includes the process id and a counter. A failed write removes the partial.
pub fn write_export(path: &Path, records: &[LogRecord]) -> io::Result<()> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let json = export_json(records);
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let partial = parent.join(format!(
        ".regia-log-export-{}-{}.partial",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let result = write_partial(&partial, path, json.as_bytes());
    if result.is_err() {
        let _ = fs::remove_file(&partial);
    }
    result
}

fn write_partial(partial: &Path, path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut file = File::create(partial)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    fs::rename(partial, path)?;
    Ok(())
}

fn write_record(out: &mut String, record: &LogRecord) {
    out.push('{');
    write_u64_field(out, "seq", record.seq, true);
    write_u64_field(out, "unix_ms", record.unix_ms, false);
    write_u64_field(
        out,
        "observed_time_unix_nano",
        observed_time_unix_nano(record.unix_ms),
        false,
    );
    write_u64_field(
        out,
        "severity_number",
        u64::from(severity_number(&record.level)),
        false,
    );
    write_str_field(out, "level", &record.level);
    write_str_field(out, "target", &record.target);
    write_str_field(out, "message", &record.message);
    write_context(out, &record.context);
    out.push_str(",\"completeness\":");
    match &record.completeness {
        Some(completeness) => write_completeness(out, completeness),
        None => out.push_str("null"),
    }
    out.push('}');
}

fn write_context(out: &mut String, context: &LogContext) {
    out.push_str(",\"session\":");
    write_opt_str(out, context.session.as_deref());
    out.push_str(",\"peer\":");
    write_opt_u64(out, context.peer.map(u64::from));
    out.push_str(",\"tick\":");
    write_opt_u64(out, context.tick);
    out.push_str(",\"sequence\":");
    write_opt_u64(out, context.sequence);
}

fn write_completeness(out: &mut String, completeness: &LogCompleteness) {
    out.push('{');
    out.push_str("\"queued_records\":");
    write_opt_u64(out, completeness.queued_records);
    out.push_str(",\"queued_bytes\":");
    write_opt_u64(out, completeness.queued_bytes);
    out.push_str(",\"dropped_lines\":");
    write_opt_u64(out, completeness.dropped_lines);
    out.push_str(",\"dropped_bytes\":");
    write_opt_u64(out, completeness.dropped_bytes);
    out.push_str(",\"oversize_lines\":");
    write_opt_u64(out, completeness.oversize_lines);
    out.push_str(",\"errors\":");
    write_opt_u64(out, completeness.errors);
    out.push_str(",\"incomplete\":");
    out.push_str(if completeness.incomplete { "true" } else { "false" });
    out.push_str(",\"complete\":");
    out.push_str(if completeness.complete { "true" } else { "false" });
    out.push_str(",\"recovered\":");
    out.push_str(if completeness.recovered { "true" } else { "false" });
    out.push('}');
}

fn write_u64_field(out: &mut String, name: &str, value: u64, first: bool) {
    if !first {
        out.push(',');
    }
    out.push('"');
    out.push_str(name);
    out.push_str("\":");
    push_u64(out, value);
}

fn write_str_field(out: &mut String, name: &str, value: &str) {
    out.push_str(",\"");
    out.push_str(name);
    out.push_str("\":");
    push_json_str(out, &crate::privacy::redact_local_network(value));
}

fn write_opt_str(out: &mut String, value: Option<&str>) {
    match value {
        Some(text) => push_json_str(out, &crate::privacy::redact_local_network(text)),
        None => out.push_str("null"),
    }
}

fn write_opt_u64(out: &mut String, value: Option<u64>) {
    match value {
        Some(number) => push_u64(out, number),
        None => out.push_str("null"),
    }
}

fn push_u64(out: &mut String, value: u64) {
    let _ = write!(out, "{value}");
}

fn push_json_str(out: &mut String, text: &str) {
    out.push('"');
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{0008}' => out.push_str("\\b"),
            '\u{000c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => {
                let _ = write!(out, "\\u{:04x}", u32::from(c));
            }
            c => out.push(c),
        }
    }
    out.push('"');
}
