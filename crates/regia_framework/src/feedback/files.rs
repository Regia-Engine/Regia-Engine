// SPDX-License-Identifier: MPL-2.0
//! Files the game attaches to a feedback bundle ([`BundleFiles`], set on
//! [`super::FeedbackHost`]): its newest log files, its crash files, its newest replay and a
//! SHA-256 list of its content folders. Everything is read on the bundle writer thread when the
//! archive is built, never on the frame thread.
//!
//! | Entry | From | Treatment |
//! |---|---|---|
//! | `logs/<name>` | the newest [`BundleFiles::keep_logs`] files of [`BundleFiles::log_dirs`], then [`BundleFiles::extra_logs`] | text; the last [`MAX_TEXT_BYTES`] kept from a line start; crash-report scrub |
//! | `crashes/<name>` | the newest [`BundleFiles::keep_crashes`] files of [`BundleFiles::crash_dirs`] | `.dmp` byte for byte up to [`MAX_BINARY_BYTES`]; anything else as text, scrubbed |
//! | `replay/<name>` | the newest file of [`BundleFiles::replay_dirs`] with a [`BundleFiles::replay_ext`] extension | byte for byte up to [`MAX_BINARY_BYTES`]; never scrubbed |
//! | `content.txt` | [`BundleFiles::content`] | `<sha256>  <bytes>  <path>` per file, sorted; home and account folders hidden |
//! | `README.txt` | | every part, the folder it came from (home hidden) and why anything was left out |
//!
//! Replays and minidumps are copied as they are: a game must not write secrets into them. When
//! the whole bundle would pass [`super::bundle::MAX_BUNDLE_BYTES`], the replay is dropped first,
//! then the pipeline cache, then the oldest logs, then the oldest crash files, each part drop
//! named in `README.txt` and in
//! `feedback.json` `parts.skipped`.

use std::borrow::Cow;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use regia_core::privacy::CrashSnapshot;
use serde_json::{Value, json};

/// Default number of log files kept from [`BundleFiles::log_dirs`] (newest first).
pub const KEEP_LOGS: usize = 3;
/// Default number of crash files kept from [`BundleFiles::crash_dirs`] (newest first).
pub const KEEP_CRASHES: usize = 5;
/// Most bytes of one text file (a log or a crash report); a longer file keeps its tail, cut at
/// the start of a line.
pub const MAX_TEXT_BYTES: u64 = 8 * 1024 * 1024;
/// Most bytes of one binary file (a replay or a minidump); a larger one is left out and named.
pub const MAX_BINARY_BYTES: u64 = 48 * 1024 * 1024;
/// Largest content file that is hashed; a larger one is listed as `(too large to hash)`.
pub const MAX_HASH_BYTES: u64 = 256 * 1024 * 1024;
/// Most files listed in `content.txt`, across every content folder.
pub const MAX_CONTENT_FILES: usize = 4000;
/// Deepest folder level below a content root that is listed (the root is level 0).
pub const MAX_CONTENT_DEPTH: usize = 8;

/// Most entries in `parts.skipped`; past it one line counts the rest.
const MAX_SKIPPED: usize = 100;
/// First line of a text file whose head was cut.
const TAIL_MARK: &str = "[...earlier lines left out...]\n";
/// Bytes read per hashing step.
const HASH_CHUNK: usize = 64 * 1024;

/// A file-name filter: a name matches when it starts with `prefix` and ends with `suffix`, both
/// compared in any ASCII case (Windows file names are case-insensitive). Empty parts match
/// anything.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LogPattern {
    /// Required start of the file name (empty: any).
    pub prefix: String,
    /// Required end of the file name, usually an extension such as `.log` (empty: any).
    pub suffix: String,
}

impl LogPattern {
    /// Matches every file.
    #[must_use]
    pub fn any() -> Self {
        Self::default()
    }

    /// Matches names ending with `suffix` (`".log"`).
    #[must_use]
    pub fn ending(suffix: impl Into<String>) -> Self {
        Self {
            prefix: String::new(),
            suffix: suffix.into(),
        }
    }

    /// Matches names starting with `prefix` and ending with `suffix`.
    #[must_use]
    pub fn new(prefix: impl Into<String>, suffix: impl Into<String>) -> Self {
        Self {
            prefix: prefix.into(),
            suffix: suffix.into(),
        }
    }

    /// Whether `name` (a bare file name) matches.
    #[must_use]
    pub fn matches(&self, name: &str) -> bool {
        let (name, prefix, suffix) = (name.as_bytes(), self.prefix.as_bytes(), self.suffix.as_bytes());
        name.len() >= prefix.len() + suffix.len()
            && name[..prefix.len()].eq_ignore_ascii_case(prefix)
            && name[name.len() - suffix.len()..].eq_ignore_ascii_case(suffix)
    }
}

/// A folder of game content (base game, a mod, a downloaded pack) listed in `content.txt`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContentFolder {
    /// The section name in `content.txt` (`base`, `mods`, a pack's name).
    pub label: String,
    /// The folder.
    pub root: PathBuf,
}

impl ContentFolder {
    /// A labelled content folder.
    #[must_use]
    pub fn new(label: impl Into<String>, root: impl Into<PathBuf>) -> Self {
        Self {
            label: label.into(),
            root: root.into(),
        }
    }
}

/// One kind of host-supplied part (`feedback.capture` `include`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum FilePart {
    /// `logs/<name>`.
    Logs,
    /// `crashes/<name>`.
    Crashes,
    /// `replay/<name>`.
    Replay,
    /// `content.txt`.
    Content,
}

impl FilePart {
    /// Every kind, in bundle order.
    pub const ALL: [Self; 4] = [Self::Logs, Self::Crashes, Self::Replay, Self::Content];

    /// The name used in `feedback.json` and by the agent: `logs`, `crashes`, `replay`, `content`.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Logs => "logs",
            Self::Crashes => "crashes",
            Self::Replay => "replay",
            Self::Content => "content",
        }
    }

    /// The kind named `name` ([`Self::as_str`]).
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|p| p.as_str() == name)
    }
}

/// The files a game attaches to its feedback bundles. Every list defaults to empty; a game that
/// sets nothing gets the bundle without any of these entries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BundleFiles {
    /// Log folders and the file names that count as logs there. The newest [`Self::keep_logs`]
    /// matching files across all of them go in, newest first.
    pub log_dirs: Vec<(PathBuf, LogPattern)>,
    /// How many files [`Self::log_dirs`] contributes (default [`KEEP_LOGS`]).
    pub keep_logs: usize,
    /// Log files always attached (a launcher log, a server log), after the folder logs.
    pub extra_logs: Vec<PathBuf>,
    /// Folders of crash files. The newest [`Self::keep_crashes`] files matching
    /// [`Self::crash_names`] go in.
    pub crash_dirs: Vec<PathBuf>,
    /// How many crash files go in (default [`KEEP_CRASHES`]).
    pub keep_crashes: usize,
    /// Which names in [`Self::crash_dirs`] are crash files (default: Regia's own `crash-*.txt`
    /// reports and `*.dmp` minidumps). A name ending in `.dmp` is copied byte for byte; any other
    /// is read as text and scrubbed.
    pub crash_names: Vec<LogPattern>,
    /// Folders the game saves replays in; the newest replay of all of them goes in.
    pub replay_dirs: Vec<PathBuf>,
    /// Replay extensions, with or without the dot (`"rpl"`, `".rpl"`); empty: any file.
    pub replay_ext: Vec<String>,
    /// Content folders listed with SHA-256 hashes in `content.txt`.
    pub content: Vec<ContentFolder>,
}

impl Default for BundleFiles {
    fn default() -> Self {
        Self {
            log_dirs: Vec::new(),
            keep_logs: KEEP_LOGS,
            extra_logs: Vec::new(),
            crash_dirs: Vec::new(),
            keep_crashes: KEEP_CRASHES,
            crash_names: vec![
                LogPattern::new(
                    regia_platform::crash::CRASH_PREFIX,
                    regia_platform::crash::CRASH_SUFFIX,
                ),
                LogPattern::ending(".dmp"),
            ],
            replay_dirs: Vec::new(),
            replay_ext: Vec::new(),
            content: Vec::new(),
        }
    }
}

impl BundleFiles {
    /// Whether no part is configured (the bundle gets no `README.txt` and no part entries).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.configured().is_empty()
    }

    /// The kinds with at least one source set, in bundle order.
    #[must_use]
    pub fn configured(&self) -> Vec<FilePart> {
        FilePart::ALL
            .into_iter()
            .filter(|part| match part {
                FilePart::Logs => !self.log_dirs.is_empty() || !self.extra_logs.is_empty(),
                FilePart::Crashes => !self.crash_dirs.is_empty(),
                FilePart::Replay => !self.replay_dirs.is_empty(),
                FilePart::Content => !self.content.is_empty(),
            })
            .collect()
    }

    /// A copy keeping only the sources of `parts`.
    #[must_use]
    pub fn only(&self, parts: &[FilePart]) -> Self {
        let mut out = self.clone();
        if !parts.contains(&FilePart::Logs) {
            out.log_dirs.clear();
            out.extra_logs.clear();
        }
        if !parts.contains(&FilePart::Crashes) {
            out.crash_dirs.clear();
        }
        if !parts.contains(&FilePart::Replay) {
            out.replay_dirs.clear();
        }
        if !parts.contains(&FilePart::Content) {
            out.content.clear();
        }
        out
    }
}

/// A part left out of the bundle and why (`feedback.json` `parts.skipped`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkippedPart {
    /// The kind.
    pub part: FilePart,
    /// What was left out and why (folder missing, unreadable, too large, a cap reached), with
    /// the home folder hidden.
    pub why: String,
}

/// What a bundle holds of the host-supplied parts (`feedback.json` `parts`, `BundleInfo::parts`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BundleParts {
    /// `logs/<name>` entries, folder logs newest first, then the extra logs.
    pub logs: Vec<String>,
    /// `crashes/<name>` entries, newest first.
    pub crashes: Vec<String>,
    /// The `replay/<name>` entry.
    pub replay: Option<String>,
    /// Files listed in `content.txt`.
    pub content_files: usize,
    /// What was left out.
    pub skipped: Vec<SkippedPart>,
}

impl BundleParts {
    /// The `feedback.json` `parts` object.
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "logs": self.logs,
            "crashes": self.crashes,
            "replay": self.replay,
            "content_files": self.content_files,
            "skipped": self
                .skipped
                .iter()
                .map(|s| json!({ "part": s.part.as_str(), "why": s.why }))
                .collect::<Vec<_>>(),
        })
    }
}

/// One file read into the bundle.
#[derive(Debug, Clone)]
pub(crate) struct Attached {
    /// The archive entry name.
    pub(crate) entry: String,
    pub(crate) data: Vec<u8>,
    /// The folder it came from, home hidden.
    source: String,
    /// What was done to it (`last 8 MiB kept`), for the README.
    note: Option<&'static str>,
    modified: SystemTime,
}

/// The host parts of one bundle, read and scrubbed once; size drops edit this before the archive
/// is encoded again.
#[derive(Debug, Default)]
pub(crate) struct Prepared {
    active: bool,
    logs: Vec<Attached>,
    crashes: Vec<Attached>,
    replay: Option<Attached>,
    content_text: String,
    content_files: usize,
    skipped: Vec<SkippedPart>,
    skipped_more: usize,
}

/// Index of the oldest attached file; on equal times the name that sorts last, the reverse of
/// the newest-first order the files were kept in.
fn oldest(files: &[Attached]) -> Option<usize> {
    files
        .iter()
        .enumerate()
        .min_by(|(_, a), (_, b)| a.modified.cmp(&b.modified).then_with(|| b.entry.cmp(&a.entry)))
        .map(|(i, _)| i)
}

/// A candidate file found in a folder.
struct Found {
    path: PathBuf,
    name: String,
    modified: SystemTime,
}

impl Prepared {
    /// Reads every configured part. Runs on the bundle writer thread.
    pub(crate) fn gather(files: &BundleFiles, secrets: &CrashSnapshot) -> Self {
        let mut out = Self {
            active: !files.is_empty(),
            ..Self::default()
        };
        if !out.active {
            return out;
        }
        let _span = tracing::debug_span!("feedback.bundle_parts").entered();
        let mut names = Vec::new();

        let mut logs = Vec::new();
        for (dir, pattern) in &files.log_dirs {
            match list_dir(dir, |name| pattern.matches(name)) {
                Ok(found) => logs.extend(found),
                Err(why) => out.skip(FilePart::Logs, format!("{}: {why}", shown(dir, secrets))),
            }
        }
        for found in newest(logs, files.keep_logs) {
            out.attach_text(FilePart::Logs, &found, secrets, &mut names);
        }
        for path in &files.extra_logs {
            match found_file(path) {
                Ok(found) => out.attach_text(FilePart::Logs, &found, secrets, &mut names),
                Err(why) => out.skip(FilePart::Logs, format!("{}: {why}", shown(path, secrets))),
            }
        }

        let mut crashes = Vec::new();
        for dir in &files.crash_dirs {
            match list_dir(dir, |name| files.crash_names.iter().any(|p| p.matches(name))) {
                Ok(found) => crashes.extend(found),
                Err(why) => out.skip(FilePart::Crashes, format!("{}: {why}", shown(dir, secrets))),
            }
        }
        for found in newest(crashes, files.keep_crashes) {
            if LogPattern::ending(".dmp").matches(&found.name) {
                out.attach_binary(FilePart::Crashes, &found, secrets, &mut names);
            } else {
                out.attach_text(FilePart::Crashes, &found, secrets, &mut names);
            }
        }

        let mut replays = Vec::new();
        for dir in &files.replay_dirs {
            match list_dir(dir, |name| replay_name(name, &files.replay_ext)) {
                Ok(found) => replays.extend(found),
                Err(why) => out.skip(FilePart::Replay, format!("{}: {why}", shown(dir, secrets))),
            }
        }
        match newest(replays, 1).into_iter().next() {
            Some(found) => out.attach_binary(FilePart::Replay, &found, secrets, &mut names),
            None if !files.replay_dirs.is_empty() => {
                out.skip(FilePart::Replay, "no replay file found".into());
            }
            None => {}
        }

        out.content_text = out.content_list(&files.content, secrets);
        out
    }

    /// The `feedback.json` `parts` summary.
    pub(crate) fn parts(&self) -> BundleParts {
        let mut skipped = self.skipped.clone();
        if self.skipped_more > 0 {
            skipped.push(SkippedPart {
                part: skipped.last().map_or(FilePart::Content, |s| s.part),
                why: format!("{} more not listed", self.skipped_more),
            });
        }
        BundleParts {
            logs: self.logs.iter().map(|a| a.entry.clone()).collect(),
            crashes: self.crashes.iter().map(|a| a.entry.clone()).collect(),
            replay: self.replay.as_ref().map(|a| a.entry.clone()),
            content_files: self.content_files,
            skipped,
        }
    }

    /// The archive entries, in order: `README.txt`, logs, crashes, the replay, `content.txt`.
    /// Empty when no part is configured.
    pub(crate) fn entries(&self) -> Vec<(&str, Cow<'_, [u8]>)> {
        if !self.active {
            return Vec::new();
        }
        let mut out = vec![("README.txt", Cow::Owned(self.readme().into_bytes()))];
        for a in self.logs.iter().chain(&self.crashes).chain(&self.replay) {
            out.push((a.entry.as_str(), Cow::Borrowed(a.data.as_slice())));
        }
        out.push(("content.txt", Cow::Borrowed(self.content_text.as_bytes())));
        out
    }

    /// Whether the bundle still holds a replay.
    pub(crate) fn has_replay(&self) -> bool {
        self.replay.is_some()
    }

    /// Drops the replay, or else the oldest log, or else the oldest crash file, to bring the
    /// bundle under its byte cap. Returns a lower bound of the bytes saved, or `None` when nothing
    /// is left to drop.
    pub(crate) fn drop_for_size(&mut self) -> Option<u64> {
        let dropped = if let Some(replay) = self.replay.take() {
            (FilePart::Replay, replay)
        } else if let Some(oldest) = oldest(&self.logs) {
            (FilePart::Logs, self.logs.remove(oldest))
        } else {
            // Up to `KEEP_CRASHES` minidumps of `MAX_BINARY_BYTES` each can pass the cap alone.
            (FilePart::Crashes, self.crashes.remove(oldest(&self.crashes)?))
        };
        let (part, attached) = dropped;
        self.skip(
            part,
            format!("{}: left out, the bundle size cap was reached", attached.entry),
        );
        Some(attached.data.len() as u64)
    }

    fn skip(&mut self, part: FilePart, why: String) {
        if self.skipped.len() < MAX_SKIPPED {
            self.skipped.push(SkippedPart { part, why });
        } else {
            self.skipped_more += 1;
        }
    }

    fn attach_text(
        &mut self,
        part: FilePart,
        found: &Found,
        secrets: &CrashSnapshot,
        names: &mut Vec<String>,
    ) {
        match read_tail(&found.path, MAX_TEXT_BYTES) {
            Ok((bytes, cut)) => {
                let text = String::from_utf8_lossy(&bytes);
                let mut text = secrets.scrub(&text);
                if !secrets.is_complete() {
                    text.push_str(regia_core::privacy::REGISTRY_BUSY);
                    text.push('\n');
                }
                let note = cut.then_some("the last 8 MiB, from a line start");
                self.push(part, found, text.into_bytes(), note, secrets, names);
            }
            Err(e) => self.skip(
                part,
                format!("{}: unreadable ({})", shown(&found.path, secrets), e.kind()),
            ),
        }
    }

    fn attach_binary(
        &mut self,
        part: FilePart,
        found: &Found,
        secrets: &CrashSnapshot,
        names: &mut Vec<String>,
    ) {
        match read_limited(&found.path, MAX_BINARY_BYTES) {
            Ok(Some(bytes)) => self.push(part, found, bytes, None, secrets, names),
            Ok(None) => self.skip(
                part,
                format!("{}: too large (over 48 MiB)", shown(&found.path, secrets)),
            ),
            Err(e) => self.skip(
                part,
                format!("{}: unreadable ({})", shown(&found.path, secrets), e.kind()),
            ),
        }
    }

    fn push(
        &mut self,
        part: FilePart,
        found: &Found,
        data: Vec<u8>,
        note: Option<&'static str>,
        secrets: &CrashSnapshot,
        names: &mut Vec<String>,
    ) {
        let entry = entry_name(part, &secrets.hide_secrets(&found.name), names);
        names.push(entry.clone());
        let attached = Attached {
            entry,
            data,
            source: found
                .path
                .parent()
                .map_or_else(String::new, |dir| shown(dir, secrets)),
            note,
            modified: found.modified,
        };
        match part {
            FilePart::Logs => self.logs.push(attached),
            FilePart::Crashes => self.crashes.push(attached),
            FilePart::Replay => self.replay = Some(attached),
            FilePart::Content => {}
        }
    }

    /// `content.txt`: one section per folder, `<sha256>  <bytes>  <path>` lines sorted by path.
    fn content_list(&mut self, folders: &[ContentFolder], secrets: &CrashSnapshot) -> String {
        let mut text = String::from(
            "Content and mods\n================\nSHA-256, size in bytes and path of each file.\n",
        );
        if folders.is_empty() {
            text.push_str("\n(no content folders given)\n");
            return text;
        }
        let mut walk = Walk::default();
        for folder in folders {
            text.push_str(&format!("\n[{}] {}\n", folder.label, folder.root.display()));
            if let Err(why) = dir_state(&folder.root) {
                text.push_str(&format!("({why})\n"));
                self.skip(
                    FilePart::Content,
                    format!("{}: {why}", shown(&folder.root, secrets)),
                );
                continue;
            }
            walk.dir(&folder.root, "", 0);
            let mut files = std::mem::take(&mut walk.files);
            files.sort_by(|a, b| a.0.cmp(&b.0));
            if files.is_empty() {
                text.push_str("(no files)\n");
            }
            for (rel, path, len) in &files {
                let hash = if *len > MAX_HASH_BYTES {
                    "(too large to hash)".to_owned()
                } else {
                    sha256_file(path).unwrap_or_else(|e| format!("(unreadable: {})", e.kind()))
                };
                text.push_str(&format!("{hash}  {len}  {rel}\n"));
            }
            for (rel, why) in std::mem::take(&mut walk.skipped) {
                let what = secrets.hide_secrets(&format!("{}/{rel}", folder.label));
                self.skip(FilePart::Content, format!("{what}: {why}"));
            }
        }
        self.content_files = walk.listed;
        if walk.capped {
            text.push_str("(more files not listed)\n");
            self.skip(
                FilePart::Content,
                format!("file cap of {MAX_CONTENT_FILES} reached; more files not listed"),
            );
        }
        hide_paths(&text, secrets)
    }

    /// `README.txt`: every part, where it came from and what was left out.
    fn readme(&self) -> String {
        let mut s = String::from(
            "Files the game attached to this report\n\
             ======================================\n\
             Logs and text crash reports went through the same scrub as log_tail.txt (registered \
             secrets, tokens, e-mail addresses, the home folder and account names hidden).\n\
             Replays and minidumps are copied byte for byte.\n\n",
        );
        for a in self.logs.iter().chain(&self.crashes).chain(&self.replay) {
            s.push_str(&a.entry);
            if !a.source.is_empty() {
                s.push_str(&format!("  from {}", a.source));
            }
            if let Some(note) = a.note {
                s.push_str(&format!("  ({note})"));
            }
            s.push('\n');
        }
        s.push_str(&format!(
            "content.txt  {} files listed with SHA-256\n",
            self.content_files
        ));
        s.push_str("\nLeft out:\n");
        let parts = self.parts();
        if parts.skipped.is_empty() {
            s.push_str("  nothing\n");
        }
        for skip in &parts.skipped {
            s.push_str(&format!("  {}: {}\n", skip.part.as_str(), skip.why));
        }
        s
    }
}

/// The content folder walk across every folder (one file cap for all of them).
#[derive(Default)]
struct Walk {
    /// `(relative path with '/', full path, bytes)` of the folder being walked.
    files: Vec<(String, PathBuf, u64)>,
    /// Files listed so far across every folder.
    listed: usize,
    /// `(relative path, why)` for links and folders not followed in the current folder.
    skipped: Vec<(String, String)>,
    capped: bool,
}

impl Walk {
    /// Lists `dir` (`rel` below its root, `depth` levels down), entries in name order so the
    /// files kept under the cap do not depend on the directory order. Symbolic links are never
    /// followed: `DirEntry::file_type` does not traverse them.
    fn dir(&mut self, dir: &Path, rel: &str, depth: usize) {
        let entries = match std::fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(e) => {
                self.skipped
                    .push((rel.to_owned(), format!("unreadable ({})", e.kind())));
                return;
            }
        };
        let mut entries: Vec<(String, std::fs::DirEntry)> = entries
            .filter_map(Result::ok)
            .map(|e| (e.file_name().to_string_lossy().into_owned(), e))
            .collect();
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        for (name, entry) in entries {
            if self.capped {
                return;
            }
            let child = if rel.is_empty() {
                name.replace('\\', "/")
            } else {
                format!("{rel}/{}", name.replace('\\', "/"))
            };
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_symlink() {
                self.skipped
                    .push((child, "symbolic link, not followed".to_owned()));
            } else if kind.is_dir() {
                if depth + 1 > MAX_CONTENT_DEPTH {
                    self.skipped.push((
                        child,
                        format!("deeper than {MAX_CONTENT_DEPTH} folders, not listed"),
                    ));
                } else {
                    self.dir(&entry.path(), &child, depth + 1);
                }
            } else if kind.is_file() {
                if self.listed >= MAX_CONTENT_FILES {
                    self.capped = true;
                    return;
                }
                self.listed += 1;
                let len = entry.metadata().map_or(0, |m| m.len());
                self.files.push((child, entry.path(), len));
            }
        }
    }
}

/// Matching regular files in `dir` (symbolic links skipped), or why the folder could not be read.
fn list_dir(dir: &Path, wanted: impl Fn(&str) -> bool) -> Result<Vec<Found>, String> {
    let entries = std::fs::read_dir(dir).map_err(|e| folder_error(&e))?;
    let mut out = Vec::new();
    for entry in entries.filter_map(Result::ok) {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !entry.file_type().is_ok_and(|t| t.is_file()) || !wanted(&name) {
            continue;
        }
        let modified = entry
            .metadata()
            .and_then(|m| m.modified())
            .unwrap_or(SystemTime::UNIX_EPOCH);
        out.push(Found {
            path: entry.path(),
            name,
            modified,
        });
    }
    Ok(out)
}

/// One named file, or why it is not there.
fn found_file(path: &Path) -> Result<Found, String> {
    let meta = std::fs::metadata(path).map_err(|e| folder_error(&e).replace("folder ", "file "))?;
    if !meta.is_file() {
        return Err("not a file".into());
    }
    Ok(Found {
        path: path.to_path_buf(),
        name: path
            .file_name()
            .map_or_else(|| "file".to_owned(), |n| n.to_string_lossy().into_owned()),
        modified: meta.modified().unwrap_or(SystemTime::UNIX_EPOCH),
    })
}

/// Whether `root` is a readable folder.
fn dir_state(root: &Path) -> Result<(), String> {
    match std::fs::metadata(root) {
        Ok(meta) if meta.is_dir() => Ok(()),
        Ok(_) => Err("not a folder".into()),
        Err(e) => Err(folder_error(&e)),
    }
}

fn folder_error(e: &std::io::Error) -> String {
    if e.kind() == std::io::ErrorKind::NotFound {
        "folder missing".into()
    } else {
        format!("folder unreadable ({})", e.kind())
    }
}

/// The newest `keep` files, newest first; equal times in name order, then path order so a file
/// reached through two listed folders sits next to itself for `dedup_by`.
fn newest(mut found: Vec<Found>, keep: usize) -> Vec<Found> {
    found.sort_by(|a, b| {
        b.modified
            .cmp(&a.modified)
            .then_with(|| a.name.cmp(&b.name))
            .then_with(|| a.path.cmp(&b.path))
    });
    found.dedup_by(|a, b| a.path == b.path);
    found.truncate(keep);
    found
}

/// Whether `name` has one of `exts` (with or without a leading dot, any ASCII case); an empty
/// list takes any name.
fn replay_name(name: &str, exts: &[String]) -> bool {
    exts.is_empty()
        || exts.iter().any(|ext| {
            let ext = ext.trim_start_matches('.');
            !ext.is_empty() && LogPattern::ending(format!(".{ext}")).matches(name)
        })
}

/// `part/<name>`, made unique within the bundle; path separators in the name become `_`.
fn entry_name(part: FilePart, name: &str, taken: &[String]) -> String {
    let folder = match part {
        FilePart::Logs => "logs",
        FilePart::Crashes => "crashes",
        FilePart::Replay => "replay",
        FilePart::Content => "content",
    };
    let name = name.replace(['/', '\\', ':'], "_");
    let mut entry = format!("{folder}/{name}");
    let mut n = 2;
    while taken.contains(&entry) {
        entry = format!("{folder}/{n}-{name}");
        n += 1;
    }
    entry
}

/// `path` for the README: home folder as `~`, account folder names and registered secrets hidden.
fn shown(path: &Path, secrets: &CrashSnapshot) -> String {
    hide_paths(&path.display().to_string(), secrets)
}

fn hide_paths(text: &str, secrets: &CrashSnapshot) -> String {
    let home = regia_core::privacy::scrub_home(text);
    let accounts = regia_core::privacy::hide_account_folders(&home, regia_core::privacy::account_names());
    secrets.hide_secrets(&accounts)
}

/// The file's last `max` bytes, starting after the first line break inside them when the head
/// was cut (the cut is marked with [`TAIL_MARK`]). The bool is whether anything was cut.
fn read_tail(path: &Path, max: u64) -> std::io::Result<(Vec<u8>, bool)> {
    let mut file = File::open(path)?;
    let len = file.metadata()?.len();
    if len <= max {
        let mut bytes = Vec::new();
        file.take(max).read_to_end(&mut bytes)?;
        return Ok((bytes, false));
    }
    file.seek(SeekFrom::Start(len - max))?;
    let mut tail = Vec::new();
    file.take(max).read_to_end(&mut tail)?;
    let start = tail.iter().position(|&b| b == b'\n').map_or(0, |i| i + 1);
    let mut out = Vec::with_capacity(TAIL_MARK.len() + tail.len() - start);
    out.extend_from_slice(TAIL_MARK.as_bytes());
    out.extend_from_slice(&tail[start..]);
    Ok((out, true))
}

/// The whole file, or `None` when it is larger than `max`.
fn read_limited(path: &Path, max: u64) -> std::io::Result<Option<Vec<u8>>> {
    let file = File::open(path)?;
    if file.metadata()?.len() > max {
        return Ok(None);
    }
    let mut bytes = Vec::new();
    file.take(max + 1).read_to_end(&mut bytes)?;
    Ok((bytes.len() as u64 <= max).then_some(bytes))
}

/// Lower-case hex SHA-256 of the file, read in [`HASH_CHUNK`] steps.
fn sha256_file(path: &Path) -> std::io::Result<String> {
    let mut file = File::open(path)?;
    let mut hasher = super::sha256::Sha256::new();
    let mut buf = vec![0u8; HASH_CHUNK];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(super::sha256::hex(&hasher.finish()))
}

#[cfg(test)]
#[path = "files_tests.rs"]
mod tests;
