// SPDX-License-Identifier: MPL-2.0
//! Builds one report ZIP (spec 28 § 10.2): only allowlisted file names from the given log folders
//! (no subfolders, no symlinks), plus `doctor.txt` when the CLI supplies it, plus `manifest.json`.
//! Every file is scrubbed before it is added. When the set is over the size limit the oldest lines
//! go first: the oldest file loses lines from its top, and a file whose every line is gone is
//! left out. A crash report's end stays while any other line can still go.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use super::Reason;
use super::scrub::Scrubber;
use super::zip::{END_BYTES, ZipWriter, entry_overhead};
use crate::reporter::{open_no_follow, opened_directly};

/// The only extra (non-log-folder) entries a report may hold.
pub const EXTRA_NAMES: [&str; 1] = ["doctor.txt"];

/// The manifest entry's name.
pub const MANIFEST_NAME: &str = "manifest.json";

/// Most bytes read from one log file (its newest end).
pub const PER_FILE_CAP: u64 = 16 * 1024 * 1024;

/// Most files one report reads (the newest are kept).
pub const MAX_FILES: usize = 200;

/// Bytes kept free for `manifest.json`.
const MANIFEST_RESERVE: u64 = 64 * 1024;

/// Whether `name` is a file a report may carry from a log folder: a session log
/// (`YYYY-MM-DD_HH-MM-SS.log` or `..._N.log`) or a crash report (`crash-*.txt`, which hang and
/// device-lost reports share). Nothing else: no feedback bundle, screenshot, save or asset.
#[must_use]
pub fn allowed_name(name: &str) -> bool {
    is_session_log(name) || is_crash_report(name)
}

/// `crash-<anything safe>.txt`.
#[must_use]
pub fn is_crash_report(name: &str) -> bool {
    name.strip_prefix("crash-")
        .and_then(|rest| rest.strip_suffix(".txt"))
        .is_some_and(|stem| {
            !stem.is_empty()
                && stem
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        })
}

/// `YYYY-MM-DD_HH-MM-SS.log` or `YYYY-MM-DD_HH-MM-SS_N.log` (`regia_core::log::file` names).
#[must_use]
pub fn is_session_log(name: &str) -> bool {
    const STAMP: &[u8; 19] = b"dddd-dd-dd_dd-dd-dd";
    let Some(stem) = name.strip_suffix(".log") else {
        return false;
    };
    let Some((stamp, rest)) = stem.as_bytes().split_at_checked(STAMP.len()) else {
        return false;
    };
    let stamp_ok = stamp.iter().zip(STAMP).all(|(&b, &want)| {
        if want == b'd' {
            b.is_ascii_digit()
        } else {
            b == want
        }
    });
    let rest_ok = rest.is_empty()
        || (rest.len() >= 2
            && rest.len() <= 5
            && rest[0] == b'_'
            && rest[1..].iter().all(u8::is_ascii_digit));
    stamp_ok && rest_ok
}

/// One file in a report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BundleFile {
    /// The entry name (`<folder label>/<file name>`, or `doctor.txt`).
    pub name: String,
    /// Bytes after scrubbing and trimming.
    pub bytes: u64,
    /// Whether old lines were cut to fit the limit.
    pub trimmed: bool,
}

/// What goes into a report.
#[derive(Debug, Clone)]
pub struct BundleInput<'a> {
    /// Log folders to read (the CLI's and the editor's `logs`).
    pub log_dirs: &'a [PathBuf],
    /// Extra text entries `(name, text)`; only names in [`EXTRA_NAMES`] are taken.
    pub extras: &'a [(String, String)],
    /// Why the report is made.
    pub reason: Reason,
    /// The largest ZIP to build (the relay's limit is [`super::MAX_ZIP_BYTES`]).
    pub max_bytes: u64,
    /// The scrubber every file goes through.
    pub scrubber: &'a Scrubber,
}

/// A built report.
#[derive(Debug, Clone)]
pub struct Bundle {
    /// The ZIP bytes.
    pub zip: Vec<u8>,
    /// The files it holds besides `manifest.json`, in archive order.
    pub files: Vec<BundleFile>,
    /// Folder entries that were not allowlisted (never read).
    pub skipped: usize,
    /// Bytes cut from the oldest lines to fit.
    pub trimmed_bytes: u64,
    /// The oldest and newest modification time of the files read, in Unix seconds.
    pub time_range: Option<(u64, u64)>,
}

struct Candidate {
    name: String,
    modified: u64,
    text: String,
    trimmed: bool,
}

/// The allowlisted files of `dir`, without reading them: `(file name, path, modified unix)`, and
/// how many other entries there were.
fn list_dir(dir: &Path) -> (Vec<(String, PathBuf, u64)>, usize) {
    let mut found = Vec::new();
    let mut skipped = 0;
    let Ok(entries) = std::fs::read_dir(dir) else {
        return (found, 0);
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Ok(meta) = std::fs::symlink_metadata(entry.path()) else {
            skipped += 1;
            continue;
        };
        if !meta.is_file() || !allowed_name(&name) {
            skipped += 1;
            continue;
        }
        let modified = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_secs());
        found.push((name, entry.path(), modified));
    }
    (found, skipped)
}

/// The label a folder's entries carry: the name of the folder above `logs` (`regia`,
/// `regia-editor`), else `logs<N>`.
fn folder_label(dir: &Path, index: usize) -> String {
    let parent = if dir.file_name().is_some_and(|n| n == "logs") {
        dir.parent().and_then(Path::file_name)
    } else {
        dir.file_name()
    };
    parent
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|n| {
            !n.is_empty()
                && n.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        })
        .unwrap_or_else(|| format!("logs{index}"))
}

/// Reads at most `cap` bytes from the end of `path` (lossy UTF-8; a cut first line is dropped, and so are
/// the lines of a private-key block whose BEGIN line was cut off).
/// Symlinks are not followed.
pub(super) fn read_tail(path: &Path, cap: u64) -> Option<String> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let mut file = open_no_follow(path).ok()?;
    if !opened_directly(path, &file) {
        return None;
    }
    let len = file.metadata().ok()?.len();
    let start = len.saturating_sub(cap);
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut bytes = Vec::new();
    file.take(cap).read_to_end(&mut bytes).ok()?;
    let text = String::from_utf8_lossy(&bytes).into_owned();
    Some(if start > 0 {
        let rest = text.split_once('\n').map_or("", |(_, rest)| rest);
        crate::outbox::skip_cut_key_block(rest).to_owned()
    } else {
        text
    })
}

/// Builds the report ZIP for `input`.
#[must_use]
pub fn build(input: &BundleInput<'_>) -> Bundle {
    let mut skipped = 0;
    let mut listed = Vec::new();
    let mut labels = BTreeSet::new();
    for (index, dir) in input.log_dirs.iter().enumerate() {
        let mut label = folder_label(dir, index);
        while !labels.insert(label.clone()) {
            label.push('_');
        }
        let (files, other) = list_dir(dir);
        skipped += other;
        listed.extend(
            files
                .into_iter()
                .map(|(name, path, modified)| (format!("{label}/{name}"), path, modified)),
        );
    }
    // Newest first, so the file cap drops the oldest.
    listed.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| a.0.cmp(&b.0)));
    if listed.len() > MAX_FILES {
        skipped += listed.len() - MAX_FILES;
        listed.truncate(MAX_FILES);
    }
    let mut candidates: Vec<Candidate> = listed
        .into_iter()
        .filter_map(|(name, path, modified)| {
            read_tail(&path, PER_FILE_CAP).map(|text| Candidate {
                name,
                modified,
                text: input.scrubber.scrub(&text),
                trimmed: false,
            })
        })
        .collect();
    let time_range = candidates
        .iter()
        .map(|c| c.modified)
        .fold(None, |range: Option<(u64, u64)>, t| {
            Some(range.map_or((t, t), |(lo, hi)| (lo.min(t), hi.max(t))))
        });
    for (name, text) in input.extras {
        if EXTRA_NAMES.contains(&name.as_str()) {
            candidates.push(Candidate {
                name: name.clone(),
                // Extras are made now: they are the newest and are trimmed last.
                modified: u64::MAX,
                text: input.scrubber.scrub(text),
                trimmed: false,
            });
        } else {
            skipped += 1;
        }
    }
    let trimmed_bytes = fit(&mut candidates, input.max_bytes);
    candidates.retain(|c| !c.text.is_empty());
    candidates.sort_by(|a, b| a.name.cmp(&b.name));
    let files: Vec<BundleFile> = candidates
        .iter()
        .map(|c| BundleFile {
            name: c.name.clone(),
            bytes: c.text.len() as u64,
            trimmed: c.trimmed,
        })
        .collect();
    let manifest = manifest_json(input, &files, skipped, trimmed_bytes, time_range);
    let mut zip = ZipWriter::default();
    for c in &candidates {
        zip.add(&c.name, c.text.as_bytes());
    }
    zip.add(MANIFEST_NAME, input.scrubber.scrub(&manifest).as_bytes());
    Bundle {
        zip: zip.finish(),
        files,
        skipped,
        trimmed_bytes,
        time_range,
    }
}

/// Most bytes of a crash report's end that trimming keeps while other lines can still go: the
/// last whole lines that fit, and always at least the last line.
pub const CRASH_END_KEEP: usize = 4 * 1024;

/// Where the protected end of a crash report starts (a line start): the last whole lines within
/// [`CRASH_END_KEEP`] bytes, or the last line when it alone is longer.
fn crash_end_start(text: &str) -> usize {
    let body = text.strip_suffix('\n').unwrap_or(text);
    let last_line = body.rfind('\n').map_or(0, |i| i + 1);
    let floor = text.len().saturating_sub(CRASH_END_KEEP);
    if floor == 0 {
        return 0;
    }
    if floor >= last_line {
        return last_line;
    }
    // The first line start at or after `floor` (`floor - 1` may be the line break itself). Bytes,
    // not `str` slicing: `floor` need not be a char boundary, a line start always is.
    text.as_bytes()[floor - 1..]
        .iter()
        .position(|&b| b == b'\n')
        .map_or(last_line, |i| (floor + i).min(last_line))
}

/// Cuts at least `want` bytes from the top of `text`, ending on a line break, and never past byte
/// `limit` (a line start, or the text's length). Returns the bytes cut.
fn cut_top(text: &mut String, want: u64, limit: usize) -> u64 {
    let limit = limit.min(text.len());
    if want == 0 || limit == 0 {
        return 0;
    }
    let mut end = usize::try_from(want).unwrap_or(usize::MAX).min(limit);
    // Already on a line start: cut exactly there.
    if end < limit && text.as_bytes()[end - 1] != b'\n' {
        while !text.is_char_boundary(end) {
            end += 1;
        }
        end = text[end..limit].find('\n').map_or(limit, |i| end + i + 1);
    }
    text.drain(..end);
    end as u64
}

/// Cuts the oldest lines until the archive fits `max_bytes`; returns how many bytes were cut.
///
/// Oldest file first, from its top (spec 28 § 10.2). A crash report keeps its end (see
/// [`CRASH_END_KEEP`]) while any other line can still go; only when every other line is gone are
/// crash report ends cut too, oldest first, so the archive always fits.
fn fit(candidates: &mut [Candidate], max_bytes: u64) -> u64 {
    let overhead: u64 = candidates
        .iter()
        .map(|c| entry_overhead(c.name.len()))
        .sum::<u64>()
        + entry_overhead(MANIFEST_NAME.len())
        + END_BYTES
        + MANIFEST_RESERVE;
    let budget = max_bytes.saturating_sub(overhead);
    let total: u64 = candidates.iter().map(|c| c.text.len() as u64).sum();
    let mut excess = total.saturating_sub(budget);
    if excess == 0 {
        return 0;
    }
    let mut order: Vec<usize> = (0..candidates.len()).collect();
    order.sort_by(|&a, &b| {
        candidates[a]
            .modified
            .cmp(&candidates[b].modified)
            .then_with(|| candidates[a].name.cmp(&candidates[b].name))
    });
    let mut cut = 0;
    // First pass: everything but crash report ends. Second pass: those ends too.
    for keep_crash_ends in [true, false] {
        for &index in &order {
            if excess == 0 {
                return cut;
            }
            let candidate = &mut candidates[index];
            let crash = candidate.name.rsplit('/').next().is_some_and(is_crash_report);
            let limit = if keep_crash_ends && crash {
                crash_end_start(&candidate.text)
            } else {
                candidate.text.len()
            };
            let n = cut_top(&mut candidate.text, excess, limit);
            if n > 0 {
                candidate.trimmed = true;
                excess = excess.saturating_sub(n);
                cut += n;
            }
        }
    }
    cut
}

/// Escapes `text` as a JSON string (with the quotes).
#[must_use]
pub fn json_string(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn manifest_json(
    input: &BundleInput<'_>,
    files: &[BundleFile],
    skipped: usize,
    trimmed_bytes: u64,
    time_range: Option<(u64, u64)>,
) -> String {
    let mut text = String::from("{\n");
    let _ = writeln!(text, "  \"app\": {},", json_string(super::APP));
    let _ = writeln!(text, "  \"version\": {},", json_string(&super::version()));
    let _ = writeln!(
        text,
        "  \"platform\": {},",
        json_string(super::platform().unwrap_or("other"))
    );
    let _ = writeln!(text, "  \"os\": {},", json_string(std::env::consts::OS));
    let _ = writeln!(text, "  \"arch\": {},", json_string(std::env::consts::ARCH));
    let _ = writeln!(text, "  \"reason\": {},", json_string(input.reason.as_str()));
    if let Some((from, to)) = time_range {
        let _ = writeln!(text, "  \"from_unix\": {from},\n  \"to_unix\": {to},");
    }
    let _ = writeln!(text, "  \"skipped_entries\": {skipped},");
    let _ = writeln!(text, "  \"trimmed_bytes\": {trimmed_bytes},");
    text.push_str("  \"files\": [");
    for (i, file) in files.iter().enumerate() {
        let _ = write!(
            text,
            "{}\n    {{ \"name\": {}, \"bytes\": {}, \"trimmed\": {} }}",
            if i == 0 { "" } else { "," },
            json_string(&file.name),
            file.bytes,
            file.trimmed
        );
    }
    text.push_str(if files.is_empty() { "]\n}\n" } else { "\n  ]\n}\n" });
    text
}

/// The entries of a report ZIP built here (`None` when the bytes are not one).
#[must_use]
pub fn report_entries(zip: &[u8]) -> Option<Vec<(String, Vec<u8>)>> {
    super::zip::read_stored(zip)
}

/// A crash report not sent before: `(entry name, reason)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewReport {
    /// `<folder label>/<file name>`, the key kept in `sent.txt`.
    pub key: String,
    /// [`Reason::Stall`] for a hang report, else [`Reason::Crash`].
    pub reason: Reason,
}

/// The crash reports in `log_dirs` whose keys are not in `sent`, oldest first.
#[must_use]
pub fn new_reports(log_dirs: &[PathBuf], sent: &BTreeSet<String>) -> Vec<NewReport> {
    let mut labels = BTreeSet::new();
    let mut found = Vec::new();
    for (index, dir) in log_dirs.iter().enumerate() {
        let mut label = folder_label(dir, index);
        while !labels.insert(label.clone()) {
            label.push('_');
        }
        let (files, _) = list_dir(dir);
        for (name, path, modified) in files {
            let key = format!("{label}/{name}");
            if !is_crash_report(&name) || sent.contains(&key) {
                continue;
            }
            let reason = if headline_is_hang(&path) {
                Reason::Stall
            } else {
                Reason::Crash
            };
            found.push((modified, NewReport { key, reason }));
        }
    }
    found.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.key.cmp(&b.1.key)));
    found.into_iter().map(|(_, report)| report).collect()
}

/// Whether a crash report's headline (the first line that is `<kind>: …` after the title) is `hang`.
fn headline_is_hang(path: &Path) -> bool {
    let Ok(file) = std::fs::File::open(path) else {
        return false;
    };
    let mut head = Vec::new();
    if file.take(4096).read_to_end(&mut head).is_err() {
        return false;
    }
    String::from_utf8_lossy(&head)
        .lines()
        .any(|line| line.starts_with("hang: "))
}
