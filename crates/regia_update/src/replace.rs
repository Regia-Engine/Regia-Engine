// SPDX-License-Identifier: MPL-2.0
//! Atomic replacement of named files in an install folder, the previous version kept for rollback (ADR-15344).
//!
//! This is the swap step of an engine or editor update: the files are the `regia` and `regia-editor` executables
//! next to each other, and the new copies come from a release archive whose hash was checked against a signed
//! `SHA256SUMS` ([`crate::sums`]). Everything lives in a work folder inside the install (`.regia-update/` for the
//! engine), on the same file system, so every move is a rename:
//!
//! | Path | What |
//! |---|---|
//! | `incoming/<name>` (`.part` while it is copied) | the new copy, hash-checked again after the copy |
//! | `previous/<name>` | the file the last update replaced, kept for [`Replacer::roll_back`] |
//! | `pending/<name>` | a new copy waiting for the next start because Windows refused to move the old one |
//! | `failed/<name>` | what a rollback moved out; removed by the next update |
//! | `journal.json` | the files being swapped; present only while renames run |
//! | `previous.json` | what the last update did, for rollback |
//! | `pending.json` | the files in `pending/` and their SHA-256 |
//!
//! Per host ([`plan`]):
//!
//! - **Unix:** the live file is hard-linked into `previous/`, then the new copy is renamed over the live name. A
//!   rename replaces a name in one step and a running process keeps the file it opened, so there is no moment where
//!   the name is missing and a running binary is never written. Where the file system has no hard links the live
//!   file is renamed aside instead.
//! - **Windows:** a running executable can be renamed but not written or deleted, so the live file is always
//!   renamed into `previous/` first and the new copy is renamed onto the then-free name; nothing is ever renamed over
//!   an existing file. When the rename aside is refused (a sharing violation: another program holds the file without
//!   delete sharing), the new copy is scheduled ([`when_refused`]): it waits in `pending/` and
//!   [`Replacer::apply_pending`] puts it in place on a later start. The old image left in `previous/` is deleted by
//!   a later update, once nothing runs it.
//!
//! The journal is on disk before the first rename. A run cut off mid-swap leaves it behind, and
//! [`Replacer::recover`] puts the old files back before anything else happens: a file whose new copy is still in its
//! staging folder was not swapped yet, any other journal entry was.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use regia_core::project_path::verbatim;
use regia_core::regular_file;

use crate::digest;
use crate::hex;
use crate::platform;
use crate::sums::safe_name;

/// Largest `journal.json`, `previous.json` or `pending.json` read, in bytes.
const MAX_STATE: u64 = 64 * 1024;
/// Most files one replacement may name.
pub const MAX_FILES: usize = 64;

/// The host rules a [`Replacer`] follows. [`Host::current`] is the build's; tests pick either on any machine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Host {
    /// Linux, macOS, the BSDs: a rename replaces an open file's name.
    Unix,
    /// Windows: a running executable may be renamed but never written or deleted.
    Windows,
}

impl Host {
    /// The rules of the platform this build targets.
    #[must_use]
    pub const fn current() -> Self {
        if cfg!(windows) { Self::Windows } else { Self::Unix }
    }
}

/// One step of replacing one file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// Hard-link the live file into `previous/` (renaming it there when hard links are not available).
    LinkAside,
    /// Rename the live file into `previous/`.
    MoveAside,
    /// Rename the new copy onto the live name.
    MoveIn,
}

/// The steps that replace one file on `host`. `live_exists` says whether the install already has the file.
#[must_use]
pub fn plan(host: Host, live_exists: bool) -> &'static [Step] {
    match (host, live_exists) {
        (_, false) => &[Step::MoveIn],
        (Host::Unix, true) => &[Step::LinkAside, Step::MoveIn],
        (Host::Windows, true) => &[Step::MoveAside, Step::MoveIn],
    }
}

/// What happens when the rename that moves a live file aside fails.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refused {
    /// Leave the live file alone and put the new copy in place on a later start.
    Schedule,
    /// Undo the files already swapped and report the error.
    Fail,
}

/// Windows error codes for a file another program holds open: `ERROR_ACCESS_DENIED`, `ERROR_SHARING_VIOLATION`,
/// `ERROR_LOCK_VIOLATION`.
const WINDOWS_IN_USE: [i32; 3] = [5, 32, 33];

/// The decision for a refused move aside: on Windows, a file in use is scheduled; anything else fails the update.
#[must_use]
pub fn when_refused(host: Host, err: &io::Error) -> Refused {
    let in_use = matches!(
        err.kind(),
        io::ErrorKind::PermissionDenied | io::ErrorKind::ResourceBusy
    ) || err
        .raw_os_error()
        .is_some_and(|code| WINDOWS_IN_USE.contains(&code));
    if host == Host::Windows && in_use {
        Refused::Schedule
    } else {
        Refused::Fail
    }
}

/// One file to put in place.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReplaceFile {
    /// The file name in the install folder: one plain name.
    pub name: String,
    /// Where the new copy is now (an unpacked, hash-checked release).
    pub source: PathBuf,
    /// The SHA-256 the new copy must have.
    pub sha256: [u8; 32],
    /// Mark the new copy executable (Unix).
    pub exec: bool,
}

/// What a replacement did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Outcome {
    /// Files now in place.
    pub replaced: Vec<String>,
    /// Files waiting in `pending/` for a later start (Windows, file in use).
    pub scheduled: Vec<String>,
}

/// Why a replacement or a rollback stopped. [`ReplaceError::code`] is a stable machine code.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReplaceError {
    code: &'static str,
    detail: String,
}

impl ReplaceError {
    fn new(code: &'static str, detail: impl Into<String>) -> Self {
        Self {
            code,
            detail: detail.into(),
        }
    }

    /// The stable, lowercase machine code: `bad_name`, `hash_mismatch`, `io`, `swap_failed` (the old files are
    /// back), `swap_failed_unrecovered`, `no_previous` or `rollback_failed`.
    #[must_use]
    pub fn code(&self) -> &'static str {
        self.code
    }

    /// What went wrong, for logs and `--json` output.
    #[must_use]
    pub fn detail(&self) -> &str {
        &self.detail
    }
}

impl std::fmt::Display for ReplaceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.detail)
    }
}

impl std::error::Error for ReplaceError {}

/// One file in the journal or in `previous.json`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    /// The file name.
    pub name: String,
    /// Whether the install had the file before the update.
    pub had_old: bool,
    /// Whether the new copy waits in `pending/` instead of being in place.
    pub scheduled: bool,
}

/// What the last update did: the record [`Replacer::roll_back`] undoes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Previous {
    /// The version label the install had.
    pub from: String,
    /// The version label the update installed.
    pub to: String,
    /// The files it touched.
    pub entries: Vec<Entry>,
}

#[cfg(any(test, feature = "test-support"))]
#[derive(Default)]
struct Hooks {
    refuse_aside: std::sync::Mutex<Vec<String>>,
    break_in: std::sync::Mutex<Vec<String>>,
    fail_undo: std::sync::atomic::AtomicBool,
    ops: std::sync::Mutex<Vec<String>>,
}

/// Replaces files in one install folder.
pub struct Replacer {
    root: PathBuf,
    work: PathBuf,
    host: Host,
    #[cfg(any(test, feature = "test-support"))]
    hooks: Hooks,
}

impl std::fmt::Debug for Replacer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Replacer")
            .field("root", &self.root)
            .field("work", &self.work)
            .field("host", &self.host)
            .finish_non_exhaustive()
    }
}

/// Which staging folder a swap takes its new copies from.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Source {
    Incoming,
    Pending,
}

impl Source {
    fn label(self) -> &'static str {
        match self {
            Self::Incoming => "incoming",
            Self::Pending => "pending",
        }
    }
}

impl Replacer {
    /// A replacer for the install at `root` with its work folder `root/<work_dir>`, under this build's host rules.
    ///
    /// On Windows every path is derived from the verbatim spelling of `root`
    /// ([`regia_core::project_path::verbatim`]), so a copy is checked and moved under one name however long it is.
    #[must_use]
    pub fn new(root: &Path, work_dir: &str) -> Self {
        let root = verbatim(root);
        Self {
            work: root.join(work_dir),
            root,
            host: Host::current(),
            #[cfg(any(test, feature = "test-support"))]
            hooks: Hooks::default(),
        }
    }

    /// Follows `host`'s rules instead of this build's (feature `test-support`), so the Windows rules are tested on
    /// every machine.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn with_host(mut self, host: Host) -> Self {
        self.host = host;
        self
    }

    /// Makes every later move aside of `name` fail as a Windows sharing violation does (feature `test-support`).
    #[cfg(any(test, feature = "test-support"))]
    pub fn refuse_move_aside(&self, name: &str) {
        if let Ok(mut names) = self.hooks.refuse_aside.lock() {
            names.push(name.to_owned());
        }
    }

    /// Makes every rename that undoes a swap fail, or work again (feature `test-support`).
    #[cfg(any(test, feature = "test-support"))]
    pub fn fail_undo(&self, fail: bool) {
        self.hooks
            .fail_undo
            .store(fail, std::sync::atomic::Ordering::SeqCst);
    }

    #[cfg(any(test, feature = "test-support"))]
    fn undo_rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        if self.hooks.fail_undo.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(io::Error::other("injected undo failure"));
        }
        fs::rename(from, to)
    }

    #[cfg(not(any(test, feature = "test-support")))]
    fn undo_rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        fs::rename(from, to)
    }

    /// Lets `name` move aside again (feature `test-support`).
    #[cfg(any(test, feature = "test-support"))]
    pub fn allow_move_aside(&self, name: &str) {
        if let Ok(mut names) = self.hooks.refuse_aside.lock() {
            names.retain(|held| held != name);
        }
    }

    /// Makes every later move in of `name` fail with an error that is not a file in use (feature
    /// `test-support`).
    #[cfg(any(test, feature = "test-support"))]
    pub fn break_move_in(&self, name: &str) {
        if let Ok(mut names) = self.hooks.break_in.lock() {
            names.push(name.to_owned());
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    fn move_in_broken(&self, staged: &Path) -> bool {
        let name = staged
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        self.hooks
            .break_in
            .lock()
            .is_ok_and(|names| names.contains(&name))
    }

    #[cfg(not(any(test, feature = "test-support")))]
    fn move_in_broken(&self, _staged: &Path) -> bool {
        false
    }

    /// The file operations run so far, as `<op> <name>` lines (feature `test-support`).
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn operations(&self) -> Vec<String> {
        self.hooks.ops.lock().map(|ops| ops.clone()).unwrap_or_default()
    }

    #[cfg(any(test, feature = "test-support"))]
    fn note(&self, op: &str, name: &str) {
        if let Ok(mut ops) = self.hooks.ops.lock() {
            ops.push(format!("{op} {name}"));
        }
    }

    #[cfg(not(any(test, feature = "test-support")))]
    fn note(&self, _op: &str, _name: &str) {}

    #[cfg(any(test, feature = "test-support"))]
    fn aside_refused(&self, name: &str) -> bool {
        self.hooks
            .refuse_aside
            .lock()
            .is_ok_and(|names| names.iter().any(|held| held == name))
    }

    #[cfg(not(any(test, feature = "test-support")))]
    fn aside_refused(&self, _name: &str) -> bool {
        false
    }

    /// The install folder, in its verbatim spelling on Windows.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The work folder.
    #[must_use]
    pub fn work(&self) -> &Path {
        &self.work
    }

    fn dir(&self, name: &str) -> PathBuf {
        self.work.join(name)
    }

    /// Copies each new file into `incoming/`, checks the copy's SHA-256, then swaps every file in. Each file's old
    /// version goes to `previous/`; on Windows a file in use is scheduled instead (see the module docs).
    ///
    /// Nothing in the install changes until every copy has its SHA-256. On an error during the swap the old files
    /// are put back.
    ///
    /// # Errors
    /// A bad or repeated name, a copy with the wrong SHA-256, a disk error, or a swap that failed (the code says
    /// whether the old files are back).
    pub fn replace(&self, files: &[ReplaceFile], from: &str, to: &str) -> Result<Outcome, ReplaceError> {
        if files.is_empty() || files.len() > MAX_FILES {
            return Err(ReplaceError::new(
                "bad_name",
                format!("1 to {MAX_FILES} files, got {}", files.len()),
            ));
        }
        for (index, file) in files.iter().enumerate() {
            if !safe_name(&file.name) || files[..index].iter().any(|other| other.name == file.name) {
                return Err(ReplaceError::new(
                    "bad_name",
                    format!("`{}` is not one plain, unique file name", file.name),
                ));
            }
        }
        if let Some(Err(err)) = self.recover() {
            return Err(err);
        }
        let incoming = self.dir("incoming");
        self.clear(&incoming)?;
        fs::create_dir_all(&incoming).map_err(|err| io_error("create incoming/", &err))?;
        for file in files {
            if let Err(err) = self.stage_copy(file, &incoming) {
                self.clear_quietly(&incoming);
                return Err(err);
            }
        }
        // A rollback restores exactly what `previous/` holds, so the earlier update's leftovers go first. The record
        // goes before the files: a `previous/` that is only partly cleared (an old image still running on Windows)
        // must not be offered for a rollback that would mix versions.
        let _ = fs::remove_file(self.dir("previous.json"));
        for leftover in ["previous", "failed"] {
            self.clear(&self.dir(leftover))?;
        }
        // A copy still waiting from an earlier update is superseded, and a leftover would read as "scheduled" to
        // the undo rule.
        for file in files {
            let _ = fs::remove_file(self.dir("pending").join(&file.name));
        }
        let mut entries: Vec<Entry> = files
            .iter()
            .map(|file| Entry {
                name: file.name.clone(),
                had_old: fs::symlink_metadata(self.root.join(&file.name)).is_ok(),
                scheduled: false,
            })
            .collect();
        let mut outcome = self.swap(Source::Incoming, &mut entries, from, to)?;
        // An entry already waiting from an earlier update is superseded by this one.
        let mut pending = self.read_pending();
        pending.retain(|(name, _)| !entries.iter().any(|entry| &entry.name == name));
        for entry in entries.iter().filter(|entry| entry.scheduled) {
            if let Some(file) = files.iter().find(|file| file.name == entry.name) {
                pending.push((entry.name.clone(), file.sha256));
            }
        }
        self.write_pending(&pending)?;
        self.write_previous(&Previous {
            from: from.to_owned(),
            to: to.to_owned(),
            entries,
        })?;
        let _ = fs::remove_file(self.dir("journal.json"));
        self.clear_quietly(&incoming);
        outcome.replaced.sort();
        outcome.scheduled.sort();
        Ok(outcome)
    }

    fn stage_copy(&self, file: &ReplaceFile, incoming: &Path) -> Result<(), ReplaceError> {
        let part = incoming.join(format!("{}.part", file.name));
        regular_file::copy(&file.source, &part)
            .map_err(|err| io_error(&format!("copy {}", file.source.display()), &err))?;
        if let Ok(handle) = fs::OpenOptions::new().write(true).open(&part) {
            let _ = handle.sync_all();
        }
        let copied = regular_file::open(&part).map_err(|err| io_error("read the copy", &err))?;
        let (sum, size) = digest::sha256_reader(copied).map_err(|err| io_error("read the copy", &err))?;
        if sum != file.sha256 {
            return Err(ReplaceError::new(
                "hash_mismatch",
                format!(
                    "{} is {} ({size} bytes), expected {}",
                    file.name,
                    hex::encode(&sum),
                    hex::encode(&file.sha256)
                ),
            ));
        }
        platform::set_exec(&part, file.exec).map_err(|err| io_error("mark the copy executable", &err))?;
        fs::rename(&part, incoming.join(&file.name)).map_err(|err| io_error("finish the copy", &err))?;
        Ok(())
    }

    /// Swaps `entries` in from `source`, recording scheduled ones in place.
    fn swap(
        &self,
        source: Source,
        entries: &mut [Entry],
        from: &str,
        to: &str,
    ) -> Result<Outcome, ReplaceError> {
        let staged_dir = self.dir(source.label());
        let previous = self.dir("previous");
        fs::create_dir_all(&previous).map_err(|err| io_error("create previous/", &err))?;
        self.write_journal(source, entries, from, to)?;
        let mut outcome = Outcome::default();
        for index in 0..entries.len() {
            let name = entries[index].name.clone();
            let live = self.root.join(&name);
            let staged = staged_dir.join(&name);
            let aside = previous.join(&name);
            let mut scheduled = false;
            for step in plan(self.host, fs::symlink_metadata(&live).is_ok()) {
                let done = match step {
                    Step::LinkAside => {
                        self.note("link_aside", &name);
                        fs::hard_link(&live, &aside).or_else(|_| {
                            self.note("move_aside", &name);
                            self.move_aside(&name, &live, &aside)
                        })
                    }
                    Step::MoveAside => {
                        self.note("move_aside", &name);
                        self.move_aside(&name, &live, &aside)
                    }
                    Step::MoveIn => {
                        self.note("move_in", &name);
                        self.move_in(&staged, &live)
                    }
                };
                let Err(err) = done else { continue };
                if *step != Step::MoveIn && when_refused(self.host, &err) == Refused::Schedule {
                    scheduled = true;
                    break;
                }
                let undo = self.undo_swap(source, &entries[..=index]);
                return Err(swap_failed(&format!("{name}: {err}"), undo));
            }
            if scheduled {
                if source == Source::Incoming {
                    let pending = self.dir("pending");
                    let moved =
                        fs::create_dir_all(&pending).and_then(|()| fs::rename(&staged, pending.join(&name)));
                    if let Err(err) = moved {
                        let undo = self.undo_swap(source, &entries[..=index]);
                        return Err(swap_failed(&format!("schedule {name}: {err}"), undo));
                    }
                }
                self.note("schedule", &name);
                entries[index].scheduled = true;
                outcome.scheduled.push(name);
            } else {
                entries[index].scheduled = false;
                outcome.replaced.push(name);
            }
        }
        for dir in [&self.root, &previous, &staged_dir] {
            platform::sync_dir(dir);
        }
        Ok(outcome)
    }

    fn move_aside(&self, name: &str, live: &Path, aside: &Path) -> io::Result<()> {
        if self.aside_refused(name) {
            return Err(io::Error::from(io::ErrorKind::PermissionDenied));
        }
        fs::rename(live, aside)
    }

    fn move_in(&self, staged: &Path, live: &Path) -> io::Result<()> {
        if self.move_in_broken(staged) {
            return Err(io::Error::other("injected move-in failure"));
        }
        // Windows never renames onto an existing name: the file there may be a running image.
        if self.host == Host::Windows && fs::symlink_metadata(live).is_ok() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "the old file is still in place; it is never written over",
            ));
        }
        fs::rename(staged, live)
    }

    /// [`Replacer::undo`], then removes the journal. After an error the journal stays: the files it names are still
    /// in `previous/`, and the next [`Replacer::recover`] moves back the ones that are left.
    fn undo_swap(&self, source: Source, entries: &[Entry]) -> Result<(), String> {
        self.undo(source, entries)?;
        let _ = fs::remove_file(self.dir("journal.json"));
        Ok(())
    }

    /// Puts back the old files for `entries` after a swap from `source` that stopped. A file whose new copy is
    /// still staged was not swapped; a scheduled file's live copy was never touched. Running it again after it
    /// failed part way goes on with the files it did not reach.
    fn undo(&self, source: Source, entries: &[Entry]) -> Result<(), String> {
        let staged_dir = self.dir(source.label());
        let previous = self.dir("previous");
        let failed = self.dir("failed");
        let mut first_error = None;
        for entry in entries.iter().rev() {
            let live = self.root.join(&entry.name);
            let old = previous.join(&entry.name);
            let staged = staged_dir.join(&entry.name);
            let old_saved = fs::symlink_metadata(&old).is_ok();
            let swapped = fs::symlink_metadata(&staged).is_err()
                && !(source == Source::Incoming
                    && fs::symlink_metadata(self.dir("pending").join(&entry.name)).is_ok());
            if swapped {
                // The old file always leaves the install before the new one comes in, so without its old copy in
                // `previous/` the live file is the old one: an earlier try at this undo put it back.
                if entry.had_old && !old_saved {
                    if fs::symlink_metadata(&live).is_err() {
                        first_error.get_or_insert(format!("{}: the old copy is gone", entry.name));
                    }
                    continue;
                }
                if fs::symlink_metadata(&live).is_ok() {
                    let _ = fs::create_dir_all(&failed);
                    if let Err(err) = self.undo_rename(&live, &failed.join(&entry.name)) {
                        first_error.get_or_insert(format!("{}: {err}", entry.name));
                        continue;
                    }
                }
                if entry.had_old
                    && let Err(err) = self.undo_rename(&old, &live)
                {
                    first_error.get_or_insert(format!("{}: {err}", entry.name));
                }
            } else if fs::symlink_metadata(&live).is_err() && old_saved {
                // Moved aside, not yet replaced.
                if let Err(err) = self.undo_rename(&old, &live) {
                    first_error.get_or_insert(format!("{}: {err}", entry.name));
                }
            } else if source == Source::Incoming {
                // Hard-linked aside or scheduled only: the live file is the old one.
                let _ = fs::remove_file(&old);
                let _ = fs::remove_file(self.dir("pending").join(&entry.name));
            }
        }
        platform::sync_dir(&self.root);
        first_error.map_or(Ok(()), Err)
    }

    /// A swap cut off by a crash or a killed process: puts the old files back. `None` when there was none.
    pub fn recover(&self) -> Option<Result<(), ReplaceError>> {
        let text = read_state(&self.dir("journal.json"))?;
        let Some((source, entries)) = parse_journal(&text) else {
            let _ = fs::rename(self.dir("journal.json"), self.dir("journal.json.bad"));
            return Some(Err(ReplaceError::new(
                "swap_failed_unrecovered",
                "the update journal is unreadable (kept as journal.json.bad); previous/ holds the old files",
            )));
        };
        let undone = self.undo_swap(source, &entries);
        Some(undone.map_err(|err| ReplaceError::new("swap_failed_unrecovered", err)))
    }

    /// Puts scheduled files in place (Windows, after the program holding them closed). `None` when nothing is
    /// pending; a file still in use stays scheduled.
    pub fn apply_pending(&self) -> Option<Result<Outcome, ReplaceError>> {
        let pending = self.read_pending();
        if pending.is_empty() {
            return None;
        }
        Some(self.apply_pending_entries(pending))
    }

    fn apply_pending_entries(&self, pending: Vec<(String, [u8; 32])>) -> Result<Outcome, ReplaceError> {
        if let Some(Err(err)) = self.recover() {
            return Err(err);
        }
        let staged_dir = self.dir("pending");
        let mut ready = Vec::new();
        let mut bad = None;
        for (name, sha) in &pending {
            let staged = staged_dir.join(name);
            let matches = fs::File::open(&staged)
                .and_then(digest::sha256_reader)
                .is_ok_and(|(sum, _)| sum == *sha);
            if matches {
                ready.push(Entry {
                    name: name.clone(),
                    had_old: fs::symlink_metadata(self.root.join(name)).is_ok(),
                    scheduled: false,
                });
            } else {
                // A pending copy that changed on disk is never put in place.
                let _ = fs::remove_file(&staged);
                bad.get_or_insert_with(|| name.clone());
            }
        }
        let record = self.previous();
        let (from, to) = record.as_ref().map_or_else(
            || (String::new(), String::new()),
            |r| (r.from.clone(), r.to.clone()),
        );
        let outcome = if ready.is_empty() {
            Outcome::default()
        } else {
            self.swap(Source::Pending, &mut ready, &from, &to)?
        };
        let still: Vec<(String, [u8; 32])> = pending
            .into_iter()
            .filter(|(name, _)| ready.iter().any(|entry| &entry.name == name && entry.scheduled))
            .collect();
        self.write_pending(&still)?;
        if let Some(mut record) = record {
            for entry in &mut record.entries {
                if let Some(done) = ready
                    .iter()
                    .find(|done| done.name == entry.name && !done.scheduled)
                {
                    entry.scheduled = false;
                    entry.had_old = done.had_old;
                }
            }
            self.write_previous(&record)?;
        }
        let _ = fs::remove_file(self.dir("journal.json"));
        match bad {
            Some(name) => Err(ReplaceError::new(
                "hash_mismatch",
                format!("the pending copy of {name} changed on disk and was dropped; run the update again"),
            )),
            None => Ok(outcome),
        }
    }

    /// The names waiting in `pending/`.
    #[must_use]
    pub fn pending(&self) -> Vec<String> {
        self.read_pending().into_iter().map(|(name, _)| name).collect()
    }

    /// What the last update did, when its record is readable.
    #[must_use]
    pub fn previous(&self) -> Option<Previous> {
        parse_previous(&read_state(&self.dir("previous.json"))?)
    }

    /// Puts back the files the last update replaced; a file it only scheduled has its pending copy dropped. The
    /// record is removed, so a second rollback reports [`ReplaceError::code`] `no_previous`.
    ///
    /// # Errors
    /// `no_previous` when there is no record, `rollback_failed` when a file could not be moved.
    pub fn roll_back(&self) -> Result<Previous, ReplaceError> {
        if let Some(Err(err)) = self.recover() {
            return Err(err);
        }
        let record = self
            .previous()
            .ok_or_else(|| ReplaceError::new("no_previous", "no earlier version is kept"))?;
        let previous = self.dir("previous");
        let failed = self.dir("failed");
        fs::create_dir_all(&failed).map_err(|err| io_error("create failed/", &err))?;
        let mut pending = self.read_pending();
        let mut first_error = None;
        // The entries that are not back yet: the record of a rollback that is tried again.
        let mut left = Vec::new();
        for entry in record.entries.iter().rev() {
            let live = self.root.join(&entry.name);
            if entry.scheduled {
                pending.retain(|(name, _)| name != &entry.name);
                let _ = fs::remove_file(self.dir("pending").join(&entry.name));
                continue;
            }
            let old = previous.join(&entry.name);
            if entry.had_old && fs::symlink_metadata(&old).is_err() {
                first_error.get_or_insert(format!("{}: the old copy is gone from previous/", entry.name));
                left.push(entry.clone());
                continue;
            }
            if fs::symlink_metadata(&live).is_ok() {
                let aside = failed.join(&entry.name);
                let _ = fs::remove_file(&aside);
                self.note("move_aside", &entry.name);
                if let Err(err) = self.move_aside(&entry.name, &live, &aside) {
                    first_error.get_or_insert(format!("{}: {err}", entry.name));
                    left.push(entry.clone());
                    continue;
                }
            }
            if entry.had_old {
                self.note("move_in", &entry.name);
                if let Err(err) = fs::rename(&old, &live) {
                    first_error.get_or_insert(format!("{}: {err}", entry.name));
                    left.push(entry.clone());
                }
            }
        }
        platform::sync_dir(&self.root);
        self.write_pending(&pending)?;
        if let Some(mut err) = first_error {
            left.reverse();
            let record = Previous {
                entries: left,
                ..record
            };
            if let Err(write) = self.write_previous(&record) {
                err.push_str(&format!("; {write}"));
            }
            return Err(ReplaceError::new("rollback_failed", err));
        }
        let _ = fs::remove_file(self.dir("previous.json"));
        Ok(record)
    }

    fn clear(&self, path: &Path) -> Result<(), ReplaceError> {
        self.clear_quietly(path);
        if fs::symlink_metadata(path).is_ok() {
            return Err(ReplaceError::new(
                "io",
                format!(
                    "{} is left from an earlier update and could not be removed",
                    path.display()
                ),
            ));
        }
        Ok(())
    }

    /// Removes `path`; when that fails (Windows keeps running executables), renames it to a `trash-*` name that a
    /// later update removes.
    fn clear_quietly(&self, path: &Path) {
        use std::sync::atomic::{AtomicU32, Ordering};
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let Ok(meta) = fs::symlink_metadata(path) else {
            return;
        };
        let removed = if meta.is_dir() {
            fs::remove_dir_all(path)
        } else {
            fs::remove_file(path)
        };
        if removed.is_err() {
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let _ = fs::rename(path, self.work.join(format!("trash-{}-{n}", std::process::id())));
        }
        if let Ok(entries) = fs::read_dir(&self.work) {
            for entry in entries.flatten() {
                if entry.file_name().to_string_lossy().starts_with("trash-") {
                    let _ = fs::remove_dir_all(entry.path()).or_else(|_| fs::remove_file(entry.path()));
                }
            }
        }
    }

    fn write_journal(
        &self,
        source: Source,
        entries: &[Entry],
        from: &str,
        to: &str,
    ) -> Result<(), ReplaceError> {
        let text = serde_json::json!({
            "format": 1,
            "source": source.label(),
            "from": from,
            "to": to,
            "entries": entries_json(entries),
        })
        .to_string();
        write_atomic(&self.dir("journal.json"), text.as_bytes())
            .map_err(|err| io_error("write journal.json", &err))
    }

    fn write_previous(&self, record: &Previous) -> Result<(), ReplaceError> {
        let text = serde_json::json!({
            "format": 1,
            "from": record.from,
            "to": record.to,
            "entries": entries_json(&record.entries),
        })
        .to_string();
        write_atomic(&self.dir("previous.json"), text.as_bytes())
            .map_err(|err| io_error("write previous.json", &err))
    }

    fn read_pending(&self) -> Vec<(String, [u8; 32])> {
        let Some(text) = read_state(&self.dir("pending.json")) else {
            return Vec::new();
        };
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
            return Vec::new();
        };
        value
            .get("entries")
            .and_then(serde_json::Value::as_array)
            .map(|entries| {
                entries
                    .iter()
                    .filter_map(|entry| {
                        let name = entry.get("name")?.as_str()?;
                        let sha = hex::decode::<32>(entry.get("sha256")?.as_str()?)?;
                        safe_name(name).then(|| (name.to_owned(), sha))
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    fn write_pending(&self, pending: &[(String, [u8; 32])]) -> Result<(), ReplaceError> {
        let path = self.dir("pending.json");
        if pending.is_empty() {
            let _ = fs::remove_file(&path);
            return Ok(());
        }
        let entries: Vec<serde_json::Value> = pending
            .iter()
            .map(|(name, sha)| serde_json::json!({ "name": name, "sha256": hex::encode(sha) }))
            .collect();
        let text = serde_json::json!({ "format": 1, "entries": entries }).to_string();
        write_atomic(&path, text.as_bytes()).map_err(|err| io_error("write pending.json", &err))
    }
}

fn swap_failed(detail: &str, undo: Result<(), String>) -> ReplaceError {
    match undo {
        Ok(()) => ReplaceError::new("swap_failed", format!("{detail}; the old files are back")),
        Err(undo) => ReplaceError::new(
            "swap_failed_unrecovered",
            format!("{detail}; putting the old files back failed: {undo}"),
        ),
    }
}

fn io_error(what: &str, err: &io::Error) -> ReplaceError {
    ReplaceError::new("io", format!("{what}: {err}"))
}

fn entries_json(entries: &[Entry]) -> Vec<serde_json::Value> {
    entries
        .iter()
        .map(|entry| serde_json::json!({ "name": entry.name, "had_old": entry.had_old, "scheduled": entry.scheduled }))
        .collect()
}

fn parse_entries(value: &serde_json::Value) -> Option<Vec<Entry>> {
    let entries = value.get("entries")?.as_array()?;
    if entries.len() > MAX_FILES {
        return None;
    }
    entries
        .iter()
        .map(|entry| {
            let name = entry.get("name")?.as_str()?;
            safe_name(name).then_some(())?;
            Some(Entry {
                name: name.to_owned(),
                had_old: entry.get("had_old")?.as_bool()?,
                scheduled: entry.get("scheduled")?.as_bool()?,
            })
        })
        .collect()
}

fn parse_journal(text: &str) -> Option<(Source, Vec<Entry>)> {
    let value: serde_json::Value = serde_json::from_str(text).ok()?;
    (value.get("format")?.as_u64()? == 1).then_some(())?;
    let source = match value.get("source")?.as_str()? {
        "incoming" => Source::Incoming,
        "pending" => Source::Pending,
        _ => return None,
    };
    Some((source, parse_entries(&value)?))
}

fn parse_previous(text: &str) -> Option<Previous> {
    let value: serde_json::Value = serde_json::from_str(text).ok()?;
    (value.get("format")?.as_u64()? == 1).then_some(())?;
    Some(Previous {
        from: value.get("from")?.as_str()?.to_owned(),
        to: value.get("to")?.as_str()?.to_owned(),
        entries: parse_entries(&value)?,
    })
}

/// Reads a state file; `None` when it is absent, unreadable, not UTF-8 or over [`MAX_STATE`].
pub(crate) fn read_state(path: &Path) -> Option<String> {
    use std::io::Read;
    let file = regular_file::open(path).ok()?;
    let mut text = String::new();
    file.take(MAX_STATE + 1).read_to_string(&mut text).ok()?;
    (text.len() as u64 <= MAX_STATE).then_some(text)
}

/// Writes `bytes` to `path` through a synced temporary file and a rename.
pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let tmp = path.with_extension("tmp");
    {
        let mut file = fs::File::create(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
    }
    fs::rename(&tmp, path)?;
    if let Some(dir) = path.parent() {
        platform::sync_dir(dir);
    }
    Ok(())
}

#[cfg(test)]
mod tests;
