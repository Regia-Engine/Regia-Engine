// SPDX-License-Identifier: MPL-2.0
//! Reading and writing the files that request paths name (ADR-16773).
//!
//! `req_path` checks a path when a request arrives; the file is opened later, usually in a function
//! that only has the path. In between, a process that can write in the project can put a symlink
//! where the checked file or one of its folders was. The functions here have the signatures of
//! `std::fs` and close that gap for a path the running call resolved (and for files beside or below
//! it, such as a temp file or a sidecar):
//!
//! - an open checks the roots again, notes which file the path names, opens it, and compares the open
//!   file's identity (`regia_platform::file_facts`) with that note before a byte is read or written;
//! - a write refuses a file with more than one hard link, because its other names can lie outside
//!   every root. A read of one is allowed: an overlay publishes its files into the project that way;
//! - a rename checks its target's folder before and after.
//!
//! A refusal is an I/O error, so a handler needs no code for it. It is also noted, and the dispatcher
//! answers the call with `F0002`, `data.reason` `path_outside_project` and `data.path_reason`
//! `path_swapped`, `path_hard_link` or `path_escapes`, whatever text the handler made of the error.
//!
//! Every open is of a regular file and never waits: a pipe, a socket, a device or a folder is refused
//! before and after the open ([`regia_core::regular_file`], ADR-16830).
//!
//! Outside an agent call, and for a path no resolver of the call accepted, that is the only check
//! that each function adds to its `std::fs` namesake: a person saving a document from the editor's
//! own UI is not confined. Work a call hands to a later frame or another thread is outside the call
//! too; code that writes there asks [`refuse_hard_link`] itself.

use std::cell::RefCell;
use std::fs::{File, OpenOptions};
use std::io::{Error, ErrorKind, Read as _, Result, Write as _};
use std::path::{Path, PathBuf};

use regia_core::project_path::{ProjectPathError, ResolveScope, recheck, recheck_folder};
use regia_core::regular_file;
use regia_platform::{file_facts, path_facts, refuse_final_link};

use crate::protocol::RpcError;

/// Why a file was not opened or replaced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Refusal {
    Swapped,
    HardLink,
    Escapes,
}

impl Refusal {
    const fn reason(self) -> &'static str {
        match self {
            Self::Swapped => "path_swapped",
            Self::HardLink => "path_hard_link",
            Self::Escapes => "path_escapes",
        }
    }

    const fn detail(self) -> &'static str {
        match self {
            Self::Swapped => "the file or one of its folders was replaced while the call was opening it",
            Self::HardLink => {
                "the file has more than one hard link, so a write could change a file elsewhere"
            }
            Self::Escapes => "the path now leads outside the allowed folders",
        }
    }

    const fn hint(self) -> &'static str {
        match self {
            Self::Swapped => {
                "call again when no other program is changing the folder; see book/agents/safety.md \
                 (Request paths)"
            }
            Self::HardLink => {
                "replace the file with a copy of itself, then write again; see book/agents/safety.md \
                 (Request paths)"
            }
            Self::Escapes => {
                "use a project-relative path without a link that leads out; see book/agents/safety.md \
                 (Request paths)"
            }
        }
    }
}

thread_local! {
    /// The last refusal of each call running on this thread, the innermost last.
    #[cfg_attr(
        target_os = "android",
        expect(
            clippy::missing_const_for_thread_local,
            reason = "ADR-12692: Clippy #13422 misreads Android's const TLS expansion"
        )
    )]
    static CALLS: RefCell<Vec<Option<Refusal>>> = const { RefCell::new(Vec::new()) };
}

/// One agent call on this thread. While it lives, the paths its resolvers accept are confined.
#[derive(Debug)]
#[must_use = "the call ends when this is dropped"]
#[doc(hidden)]
pub struct ConfinedCall {
    _scope: ResolveScope,
}

/// Starts a call. A call made from within a call has its own paths and its own refusal.
#[doc(hidden)]
pub fn enter_call() -> ConfinedCall {
    CALLS.with_borrow_mut(|calls| calls.push(None));
    ConfinedCall {
        _scope: ResolveScope::enter(),
    }
}

impl ConfinedCall {
    /// `error` as the call's answer: the uniform path refusal when the last confined file operation
    /// of the call was refused, else `error` itself.
    #[doc(hidden)]
    pub fn name_refusal(&self, error: RpcError) -> RpcError {
        let Some(refusal) = CALLS.with_borrow(|calls| calls.last().copied().flatten()) else {
            return error;
        };
        let already = error
            .data
            .as_ref()
            .and_then(|data| data.get("reason"))
            .is_some_and(|reason| reason == "path_outside_project");
        if already {
            return error;
        }
        let message = if error.message.contains(refusal.detail()) {
            error.message
        } else {
            format!("{}: {}", error.message, refusal.detail())
        };
        crate::req_path::refused_with(message, refusal.reason(), refusal.hint())
    }
}

impl Drop for ConfinedCall {
    fn drop(&mut self) {
        // `try_with`: a call may be dropped while the thread's storage goes away.
        let _ = CALLS.try_with(|calls| calls.borrow_mut().pop());
    }
}

/// Notes the refusal for the running call and answers it as an I/O error.
fn refuse(refusal: Refusal) -> Error {
    note(Some(refusal));
    Error::new(
        ErrorKind::PermissionDenied,
        format!("{}: {}", refusal.reason(), refusal.detail()),
    )
}

/// A later confined operation that succeeds takes the note back: the call's error is then about
/// something else.
fn note(refusal: Option<Refusal>) {
    CALLS.with_borrow_mut(|calls| {
        if let Some(call) = calls.last_mut() {
            *call = refusal;
        }
    });
}

fn unresolved(error: ProjectPathError) -> Error {
    match error {
        ProjectPathError::Io(why) => Error::other(why),
        _ => refuse(Refusal::Escapes),
    }
}

#[cfg(any(test, feature = "test-support"))]
type Swap = Box<dyn FnOnce()>;

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    static SWAP: RefCell<Option<Swap>> = const { RefCell::new(None) };
}

/// Runs `swap` once, after the next check on this thread and before the open or rename it guards.
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn swap_after_check(swap: impl FnOnce() + 'static) {
    SWAP.with(|slot| *slot.borrow_mut() = Some(Box::new(swap)));
}

fn after_check() {
    #[cfg(any(test, feature = "test-support"))]
    if let Some(swap) = SWAP.with(|slot| slot.borrow_mut().take()) {
        swap();
    }
}

/// Whether `path` still resolves to `canonical` and names the open file `file` there. Unknown
/// identities (a file system or a target without them) leave the comparison of the paths.
fn still_names(path: &Path, canonical: &Path, file: &File) -> bool {
    matches!(recheck(path), Some(Ok(now)) if now == canonical)
        && match (path_facts(canonical), file_facts(file)) {
            (Ok(there), Ok(opened)) => !there.differs_from(&opened),
            _ => false,
        }
}

/// Opens the existing file `path`, whose recheck answered `canonical`.
fn open_existing(path: &Path, canonical: &Path, options: &mut OpenOptions) -> Result<File> {
    // A missing file rechecks as its deepest folder; this answers "not found" for it.
    std::fs::symlink_metadata(path)?;
    regular_file::check_path(canonical)?;
    let checked = path_facts(canonical)?;
    after_check();
    refuse_final_link(options);
    let file = match options.open(canonical) {
        Ok(file) => file,
        Err(error) => {
            let same = matches!(recheck(path), Some(Ok(now)) if now == canonical);
            return Err(if same { error } else { refuse(Refusal::Swapped) });
        }
    };
    if checked.differs_from(&file_facts(&file)?) || !still_names(path, canonical, &file) {
        return Err(refuse(Refusal::Swapped));
    }
    // Asked of the open file too, for a target that cannot tell two files apart.
    regular_file::check_open(&file)?;
    Ok(file)
}

/// Creates the file `path`, which must not exist and whose recheck answered `folder`.
fn create_missing(path: &Path, folder: &Path) -> Result<File> {
    after_check();
    let made = OpenOptions::new().write(true).create_new(true).open(path);
    let now = recheck_folder(path);
    let same = matches!(now, Some(Ok(now)) if now == folder);
    let file = match made {
        Ok(file) if same => file,
        Ok(file) => {
            // The folder was swapped, so the new, empty file lies elsewhere. Take it away again, if
            // the path still names it.
            let ours = match (file_facts(&file), path_facts(path)) {
                (Ok(made), Ok(there)) => made.identity.is_some() && made == there,
                _ => false,
            };
            drop(file);
            if ours {
                let _ = std::fs::remove_file(path);
            }
            return Err(refuse(Refusal::Swapped));
        }
        Err(_) if !same => return Err(refuse(Refusal::Swapped)),
        Err(error) => return Err(error),
    };
    Ok(file)
}

/// The I/O error for writing `path` when it is a regular file with more than one hard link. A
/// missing file, a folder and a link pass. The other names of such a file can lie outside every root,
/// so a write in place would change them; replacing the file by a rename is refused as well, so that
/// the answer does not depend on how a method writes.
///
/// For work that finishes outside the call that asked for it (a render's last frame, a provider's
/// result); the write and rename functions here ask it themselves.
///
/// # Errors
/// `PermissionDenied` for such a file.
pub fn refuse_hard_link(path: impl AsRef<Path>) -> Result<()> {
    let path = path.as_ref();
    let shared = std::fs::symlink_metadata(path).is_ok_and(|meta| meta.is_file())
        && path_facts(path).is_ok_and(|facts| facts.links.is_some_and(|links| links > 1));
    if shared {
        return Err(refuse(Refusal::HardLink));
    }
    Ok(())
}

/// [`File::open`] with the checks of the module docs.
///
/// # Errors
/// The I/O error of the open; `PermissionDenied` for a refusal; `InvalidInput` for a pipe, a socket, a
/// device or a folder.
pub fn open(path: impl AsRef<Path>) -> Result<File> {
    let path = path.as_ref();
    let Some(checked) = recheck(path) else {
        return regular_file::open(path);
    };
    let file = open_existing(path, &checked.map_err(unresolved)?, OpenOptions::new().read(true))?;
    note(None);
    Ok(file)
}

/// [`std::fs::read`] with the checks of the module docs.
///
/// # Errors
/// As [`open`], and the I/O error of the read.
pub fn read(path: impl AsRef<Path>) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    open(path)?.read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// [`std::fs::read_to_string`] with the checks of the module docs.
///
/// # Errors
/// As [`read`]; `InvalidData` when the file is not UTF-8.
pub fn read_to_string(path: impl AsRef<Path>) -> Result<String> {
    let mut text = String::new();
    open(path)?.read_to_string(&mut text)?;
    Ok(text)
}

/// `regia_core::project_path::read_regular_capped` with the checks of the module docs: a regular file
/// of at most `max` bytes, and no symlink in its place.
///
/// # Errors
/// As [`read`]; `InvalidData` for a link, for something that is not a file, and for a file over `max`.
pub fn read_regular_capped(path: impl AsRef<Path>, max: u64) -> Result<Vec<u8>> {
    let path = path.as_ref();
    if recheck(path).is_none() {
        return regia_core::project_path::read_regular_capped(path, max);
    }
    let refused = |why: &str| Error::new(ErrorKind::InvalidData, why.to_string());
    if !std::fs::symlink_metadata(path)?.is_file() {
        return Err(refused("not a regular file"));
    }
    let mut bytes = Vec::new();
    open(path)?.take(max.saturating_add(1)).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max {
        return Err(refused("the file is larger than its limit"));
    }
    Ok(bytes)
}

/// [`File::create`] with the checks of the module docs. An existing file is emptied only after it
/// passed them.
///
/// # Errors
/// The I/O error of the open; `PermissionDenied` for a refusal.
pub fn create(path: impl AsRef<Path>) -> Result<File> {
    let path = path.as_ref();
    let Some(checked) = recheck(path) else {
        return regular_file::create(path);
    };
    let checked = checked.map_err(unresolved)?;
    let file = if std::fs::symlink_metadata(path).is_ok() {
        let file = open_existing(path, &checked, OpenOptions::new().write(true))?;
        // Asked of the open file, so a link made after the check counts too.
        if file_facts(&file)?.links.is_some_and(|links| links > 1) {
            return Err(refuse(Refusal::HardLink));
        }
        file.set_len(0)?;
        file
    } else {
        create_missing(path, &folder_of(path)?)?
    };
    note(None);
    Ok(file)
}

/// The canonical folder of `path`, which must exist and be confined.
fn folder_of(path: &Path) -> Result<PathBuf> {
    let folder = match path.parent() {
        Some(folder) if !folder.as_os_str().is_empty() => folder,
        _ => Path::new("."),
    };
    // The recheck accepts a missing folder by its ancestor; the entry needs the folder itself.
    std::fs::metadata(folder)?;
    match recheck_folder(path) {
        Some(checked) => checked.map_err(unresolved),
        None => folder.canonicalize(),
    }
}

/// Creates `path` for writing and fails when anything is there, a link included, with the checks of
/// the module docs.
///
/// # Errors
/// `AlreadyExists`, or as [`create`].
pub fn create_new(path: impl AsRef<Path>) -> Result<File> {
    let path = path.as_ref();
    let Some(checked) = recheck_folder(path) else {
        return OpenOptions::new().write(true).create_new(true).open(path);
    };
    checked.map_err(unresolved)?;
    let file = create_missing(path, &folder_of(path)?)?;
    note(None);
    Ok(file)
}

/// [`std::fs::write`] with the checks of the module docs.
///
/// # Errors
/// As [`create`], and the I/O error of the write.
pub fn write(path: impl AsRef<Path>, bytes: impl AsRef<[u8]>) -> Result<()> {
    create(path)?.write_all(bytes.as_ref())
}

/// [`std::fs::copy`] with the checks of the module docs on both paths.
///
/// # Errors
/// As [`open`] and [`create`], and the I/O error of the copy.
pub fn copy(from: impl AsRef<Path>, to: impl AsRef<Path>) -> Result<u64> {
    let (from, to) = (from.as_ref(), to.as_ref());
    if recheck(from).is_none() && recheck(to).is_none() {
        return regular_file::copy(from, to);
    }
    let mut source = open(from)?;
    let permissions = source.metadata()?.permissions();
    let mut target = create(to)?;
    let copied = std::io::copy(&mut source, &mut target)?;
    target.set_permissions(permissions)?;
    Ok(copied)
}

/// The calls of an atomic replace (`regia_core::atomic_file`) with [`rename`] as its rename.
#[derive(Debug, Clone, Copy, Default)]
pub struct ConfinedOps;

impl regia_core::atomic_file::FileOps for ConfinedOps {
    fn rename(&self, from: &Path, to: &Path) -> Result<()> {
        rename(from, to)
    }
}

/// [`std::fs::rename`] onto a target the call resolved: the target's folder must be confined before
/// the rename and the same folder after it, what stands at the target must not lead outside, and a
/// file with more than one hard link is not replaced.
///
/// # Errors
/// The I/O error of the rename; `PermissionDenied` for a refusal.
pub fn rename(from: impl AsRef<Path>, to: impl AsRef<Path>) -> Result<()> {
    let (from, to) = (from.as_ref(), to.as_ref());
    let Some(folder) = recheck_folder(to) else {
        return std::fs::rename(from, to);
    };
    let folder = folder.map_err(unresolved)?;
    if let Some(checked) = recheck(to) {
        checked.map_err(unresolved)?;
    }
    refuse_hard_link(to)?;
    after_check();
    let renamed = std::fs::rename(from, to);
    if !matches!(recheck_folder(to), Some(Ok(now)) if now == folder) {
        return Err(refuse(Refusal::Swapped));
    }
    renamed?;
    note(None);
    Ok(())
}

#[cfg(test)]
mod tests;
