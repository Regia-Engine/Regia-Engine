// SPDX-License-Identifier: MPL-2.0
//! Atomic file writes for editor saves (`.animgraph.ron`, `.animedit.ron` sidecars,
//! procgen capture PNGs, `.matgraph.ron`, level and bake description files): write a unique
//! temp file next to the target, then rename over it.
//!
//! Network shares and Windows (`regia_core::atomic_file`, ADR-16777): a flush the volume does not
//! support is tolerated, the old file's permission bits are copied only where the volume has them,
//! and a rename refused because a viewer, an external editor or a virus scanner holds the
//! destination open is tried again for about 300 ms. On Windows a read-only destination (a
//! Perforce-style sync) is made writable first. After that the save fails: the previous document is
//! never truncated, so a failed save never tears the file. The temp file is always removed, on
//! success and on failure, so a failed save never leaves a stale `.tmp` next to the document.

// KI-ED-055 (ADR-10180): the autosave writer runs these functions, and under `panic = "abort"`
// (the shipping profile) a panic ends the editor, so recoverable failures must stay `Err`s here.
#![cfg_attr(
    not(test),
    deny(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::todo,
        clippy::unimplemented,
        clippy::unreachable
    )
)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use regia_agent::confined_fs::{self, ConfinedOps};
use regia_core::atomic_file::{self, FileOps, ReadOnlyTarget};

/// Per-process counter keeping every temp name unique (two editor processes, or two saves in
/// one process, never share one temp file).
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Files other people hold a git LFS lock on, by project root (KI-ED-061). The file-lock cache
/// ([`crate::vcs::locks`]) publishes them every time its list changes; [`write_atomic`] refuses a
/// write to one, so an asset editor's own Save button honors the lock like the guarded save paths
/// do. Keyed by root so two projects (or two test worlds) in one process never clobber each other.
static LOCKED_BY_OTHERS: std::sync::Mutex<
    std::collections::BTreeMap<PathBuf, std::collections::BTreeMap<String, String>>,
> = std::sync::Mutex::new(std::collections::BTreeMap::new());

/// Replaces the locks other people hold in the project at `root`: project path (`/` separators) →
/// owner. An empty map forgets the project.
pub fn set_locked_by_others(root: &Path, locked: std::collections::BTreeMap<String, String>) {
    let mut all = LOCKED_BY_OTHERS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if locked.is_empty() {
        all.remove(root);
    } else {
        all.insert(root.to_path_buf(), locked);
    }
}

/// The owner of the lock someone else holds on `path`, if the file lock cache published one.
#[must_use]
pub fn locked_by_other(path: &Path) -> Option<String> {
    let all = LOCKED_BY_OTHERS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    all.iter().find_map(|(root, locked)| {
        let rel = crate::path_norm::strip_prefix_fold(root, path, crate::path_norm::FOLD_CASE)?;
        locked
            .get(rel.to_string_lossy().replace('\\', "/").as_str())
            .cloned()
    })
}

/// Refuses `path` when someone else holds a git LFS lock on it.
///
/// # Errors
///
/// `cannot write <file>: locked by <owner> (locked_by_other)` when the file-lock cache
/// published a foreign lock for `path`.
pub fn guard_direct_write(path: &Path) -> Result<(), String> {
    if let Some(owner) = locked_by_other(path) {
        Err(format!(
            "cannot write {}: locked by {owner} (locked_by_other)",
            path.display()
        ))
    } else {
        Ok(())
    }
}

/// [`guard_direct_write`] for a writer that reports `std::io::Error`.
///
/// # Errors
///
/// The refusal of [`guard_direct_write`] as a `PermissionDenied` error.
pub fn guard_direct_write_io(path: &Path) -> std::io::Result<()> {
    guard_direct_write(path)
        .map_err(|message| std::io::Error::new(std::io::ErrorKind::PermissionDenied, message))
}

/// Refuses to delete `path` when someone else holds a git LFS lock on it, or, for a folder, on any
/// file inside it. The folder does not have to be on disk: the check reads the published locks only.
///
/// # Errors
///
/// `cannot delete <file>: locked by <owner> (locked_by_other)`, naming the first locked file.
pub fn guard_remove(path: &Path) -> Result<(), String> {
    let all = LOCKED_BY_OTHERS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let hit = all.iter().find_map(|(root, locked)| {
        let rel = crate::path_norm::strip_prefix_fold(root, path, crate::path_norm::FOLD_CASE)?;
        let rel = rel.to_string_lossy().replace('\\', "/");
        locked
            .iter()
            .find(|(file, _)| {
                file.strip_prefix(rel.as_str())
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
            })
            .map(|(file, owner)| (root.join(file), owner.clone()))
    });
    match hit {
        Some((file, owner)) => Err(format!(
            "cannot delete {}: locked by {owner} (locked_by_other)",
            file.display()
        )),
        None => Ok(()),
    }
}

/// [`std::fs::remove_file`] after [`guard_remove`]: undo steps and saves that delete a project
/// file use it, so a file someone else locks stays on disk.
///
/// # Errors
///
/// The lock refusal as a `PermissionDenied` error, or the removal's own error.
pub fn remove_file(path: &Path) -> std::io::Result<()> {
    guard_remove(path)
        .map_err(|message| std::io::Error::new(std::io::ErrorKind::PermissionDenied, message))?;
    std::fs::remove_file(path)
}

/// Writes `bytes` to `path` in one shot, after [`guard_direct_write`].
///
/// A caller that does not use the temp-and-rename path (an export, a one-shot tool write) uses
/// this so a file someone else locks is refused the same way [`write_atomic`] refuses it.
///
/// # Errors
///
/// The lock refusal, directory creation, or the write. A refusal leaves any existing bytes in
/// place.
pub fn write_direct(path: &Path, bytes: &[u8]) -> Result<(), String> {
    guard_direct_write(path)?;
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
    }
    confined_fs::write(path, bytes).map_err(|e| format!("cannot write {}: {e}", path.display()))
}

/// Writes `bytes` to `path` atomically: a temp file named `<file>.<pid>.<counter>.tmp` in the
/// same directory, then a rename over the target, see the module docs.
///
/// # Errors
///
/// A git LFS lock held by someone else on `path` (`locked_by_other`), directory creation, temp
/// write, or rename (after the retries while another program holds `path` open)
/// failure; the temp file is removed before the error is returned and the previous contents
/// of `path` are left untouched.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    crate::guarded_save::write_file(path, bytes)
}

/// Flushes a sibling temp and installs it, optionally refusing replacement of any existing file.
pub(crate) fn install(path: &Path, bytes: &[u8], create_only: bool) -> Result<(), String> {
    install_with(&ConfinedOps, path, bytes, create_only)
}

/// [`install`] through `ops`, so a test can inject the failures of a network share.
fn install_with(ops: &dyn FileOps, path: &Path, bytes: &[u8], create_only: bool) -> Result<(), String> {
    guard_direct_write(path)?;
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
    }
    let (tmp, mut file) = loop {
        let tmp = temp_path(path);
        match confined_fs::create_new(&tmp) {
            Ok(file) => break (tmp, file),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("cannot create {}: {e}", tmp.display())),
        }
    };
    use std::io::Write as _;
    let mode = if create_only {
        Ok(false)
    } else {
        atomic_file::keep_mode(ops, &file, path)
    };
    let flushed = mode
        .and_then(|_| file.write_all(bytes))
        .and_then(|()| atomic_file::sync_file(ops, &file, path));
    drop(file);
    let result = flushed
        .map_err(|e| format!("cannot write {}: {e}", tmp.display()))
        .and_then(|_| {
            #[cfg(test)]
            if path.ends_with(".regia/guarded/manifest.project-save.ron")
                && matches!(
                    std::env::var("REGIA_GUARD_TEST_ACTION").as_deref(),
                    Ok("interrupt" | "interrupt_bundle" | "interrupt_requirement")
                )
            {
                std::process::exit(89);
            }
            if create_only {
                std::fs::hard_link(&tmp, path).map_err(|e| format!("cannot publish {}: {e}", path.display()))
            } else {
                atomic_file::rename_replace(ops, &tmp, path, ReadOnlyTarget::Replace)
                    .map_err(|e| format!("cannot rename to {}: {e}", path.display()))
            }
        });
    if create_only || result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// Moves the finished file `src` over `dst` atomically. A rename is tried first (with the
/// Windows transient-lock retries); when it fails, for example because `src` sits on another
/// device, `src` is streamed into a synced temp next to `dst` and that temp is renamed over
/// `dst`, so the file is never held in memory and `dst` is never seen half written. `src` is
/// removed on success.
///
/// # Errors
///
/// Directory creation, the copy, or the final rename failed; the temp is removed and `dst` keeps
/// its previous contents. `src` is left in place.
pub(crate) fn publish_file(src: &Path, dst: &Path) -> Result<(), String> {
    if let Some(parent) = dst.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
    }
    let replace = |from: &Path| {
        atomic_file::rename_replace(&ConfinedOps, from, dst, ReadOnlyTarget::Replace)
            .map_err(|e| format!("cannot rename to {}: {e}", dst.display()))
    };
    let Err(rename_err) = replace(src) else {
        return Ok(());
    };
    let tmp = temp_path(dst);
    if let Err(e) = copy_synced(src, &tmp, dst) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("{rename_err}; cannot copy to {}: {e}", tmp.display()));
    }
    if let Err(e) = replace(&tmp) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    let _ = std::fs::remove_file(src);
    Ok(())
}

/// Streams `src` into a new file at `tmp` and flushes it to the device; `dst` names the file in the logs.
fn copy_synced(src: &Path, tmp: &Path, dst: &Path) -> std::io::Result<()> {
    let mut from = confined_fs::open(src)?;
    let mut file = confined_fs::create(tmp)?;
    std::io::copy(&mut from, &mut file)?;
    atomic_file::sync_file(&ConfinedOps, &file, dst).map(drop)
}

/// The unique temp path for one `write_atomic` call, next to the target.
fn temp_path(path: &Path) -> PathBuf {
    let n = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".{}.{}.tmp", std::process::id(), n));
    path.with_file_name(name)
}

/// The error code of a save refused because the file changed on disk since the editor read or
/// last wrote it ([`save_checked`], ADR-8691).
pub const DISK_CHANGED: &str = "disk_changed";

/// The bytes a document panel read from its file, or last wrote to it: the base of the conflict
/// check in [`save_checked`] (ADR-8691). Panels keep one per open document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiskBase {
    /// The file.
    pub path: PathBuf,
    /// Its bytes when the panel read or wrote them (`None`: there was no file).
    pub bytes: Option<Vec<u8>>,
}

impl DiskBase {
    /// The file's current bytes as a base (`None` bytes when it does not exist).
    ///
    /// # Errors
    ///
    /// The file exists but cannot be read.
    pub fn read(path: &Path) -> Result<Self, String> {
        Ok(Self {
            path: path.to_path_buf(),
            bytes: read_current(path)?,
        })
    }

    /// A base for bytes the caller already holds (what it just read or wrote).
    #[must_use]
    pub fn new(path: &Path, bytes: Vec<u8>) -> Self {
        Self {
            path: path.to_path_buf(),
            bytes: Some(bytes),
        }
    }

    /// Whether the file on disk differs from the base now. A file that cannot be read counts as
    /// changed.
    #[must_use]
    pub fn changed_on_disk(&self) -> bool {
        !matches!(read_current(&self.path), Ok(now) if now == self.bytes)
    }
}

/// Why [`save_checked`] did not write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckedSaveError {
    /// The file changed on disk since the base (code [`DISK_CHANGED`]). Nothing was written.
    Conflict {
        /// The file.
        path: PathBuf,
    },
    /// Nothing to write: the document is unchanged and its base holds no bytes.
    NothingToWrite,
    /// Reading the current file or the atomic write failed (code `save_failed`).
    Io(String),
}

impl CheckedSaveError {
    /// The agent error code: [`DISK_CHANGED`] or `save_failed`.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::Conflict { .. } => DISK_CHANGED,
            Self::NothingToWrite | Self::Io(_) => "save_failed",
        }
    }
}

impl std::fmt::Display for CheckedSaveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Conflict { path } => write!(
                f,
                "{} changed on disk since it was opened or saved; nothing was written (reload it, keep \
                 yours with overwrite, or save as another path)",
                path.display()
            ),
            Self::NothingToWrite => f.write_str("the document is unchanged and has no file bytes to write"),
            Self::Io(message) => f.write_str(message),
        }
    }
}

/// What [`save_checked`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckedSave {
    /// The new base: `path` and the bytes now on disk.
    pub base: DiskBase,
    /// Whether it wrote (`false`: the file already held exactly those bytes).
    pub wrote: bool,
    /// The bytes the write replaced (`None`: there was no file). Equal to the written bytes when
    /// it did not write.
    pub replaced: Option<Vec<u8>>,
}

/// The editor's shared document save (ADR-8691): conflict-checked and byte-preserving, then
/// [`write_atomic`].
///
/// - `base` is what the panel read or last wrote (`None` for a document that never had a file).
/// - `edited` is the new text, or `None` when the document is unchanged since `base`: then the
///   base's bytes are what is saved, byte for byte (comments, omitted defaults and field order of a
///   hand-written file survive an untouched Save; a Save as copies them).
/// - Saving to the base's own path while the file there no longer holds the base's bytes is
///   refused with [`CheckedSaveError::Conflict`] unless `overwrite` ("keep mine"). Saving to
///   another path (Save as) never checks: the user chose that file.
/// - When the file already holds exactly the bytes to save, nothing is written (no watcher event,
///   no mtime change).
///
/// # Errors
///
/// [`CheckedSaveError`]: a conflict, nothing to write, or an IO failure; the file is untouched.
pub fn save_checked(
    path: &Path,
    base: Option<&DiskBase>,
    edited: Option<&[u8]>,
    overwrite: bool,
) -> Result<CheckedSave, CheckedSaveError> {
    let bytes: &[u8] = match (edited, base.and_then(|b| b.bytes.as_deref())) {
        (Some(text), _) | (None, Some(text)) => text,
        (None, None) => return Err(CheckedSaveError::NothingToWrite),
    };
    let current = read_current(path).map_err(CheckedSaveError::Io)?;
    if !overwrite
        && let Some(base) = base
        && same_path(&base.path, path)
        && current != base.bytes
    {
        return Err(CheckedSaveError::Conflict {
            path: path.to_path_buf(),
        });
    }
    let wrote = current.as_deref() != Some(bytes);
    if wrote {
        write_atomic(path, bytes).map_err(CheckedSaveError::Io)?;
    }
    Ok(CheckedSave {
        base: DiskBase::new(path, bytes.to_vec()),
        wrote,
        replaced: current,
    })
}

/// The file's bytes (`None`: it does not exist).
fn read_current(path: &Path) -> Result<Option<Vec<u8>>, String> {
    match regia_agent::confined_fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("cannot read {}: {e}", path.display())),
    }
}

/// Whether two paths name one file (same text, or the same canonical path).
fn same_path(a: &Path, b: &Path) -> bool {
    a == b
        || match (a.canonicalize(), b.canonicalize()) {
            (Ok(a), Ok(b)) => a == b,
            _ => false,
        }
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_core::atomic_file::HostFileOps;

    /// A volume that answers `fsync`, `chmod` and `rename` with chosen errors.
    #[derive(Default)]
    struct Share {
        sync: Option<i32>,
        mode: Option<i32>,
        /// Renames still to refuse with a sharing violation.
        busy: std::cell::Cell<u32>,
    }

    impl FileOps for Share {
        fn sync(&self, file: &std::fs::File) -> std::io::Result<()> {
            self.sync.map_or_else(
                || file.sync_all(),
                |code| Err(std::io::Error::from_raw_os_error(code)),
            )
        }

        fn set_mode(&self, file: &std::fs::File, mode: u32) -> std::io::Result<()> {
            self.mode.map_or_else(
                || HostFileOps.set_mode(file, mode),
                |code| Err(std::io::Error::from_raw_os_error(code)),
            )
        }

        fn rename(&self, from: &Path, to: &Path) -> std::io::Result<()> {
            if self.busy.get() > 0 {
                self.busy.set(self.busy.get() - 1);
                return Err(std::io::Error::from_raw_os_error(
                    regia_core::atomic_file::SHARING_VIOLATION,
                ));
            }
            std::fs::rename(from, to)
        }

        fn pause(&self, _pause: std::time::Duration) {}
    }

    /// What `fsync` answers where the volume does not implement it: `ERROR_NOT_SUPPORTED`,
    /// `EOPNOTSUPP` on Linux and Android, and on the BSDs and Apple.
    const NOT_SUPPORTED: i32 = if cfg!(windows) {
        50
    } else if cfg!(any(target_os = "linux", target_os = "android")) {
        95
    } else if cfg!(target_os = "macos") {
        102
    } else {
        45
    };

    #[test]
    fn a_volume_without_fsync_still_saves() {
        let dir = regia_test_utils::unique_temp_dir("editor-atomic-write-nosync");
        let target = dir.join("arena.level.ron");
        std::fs::write(&target, b"old").expect("seed");
        let share = Share {
            sync: Some(NOT_SUPPORTED),
            ..Share::default()
        };
        install_with(&share, &target, b"new", false).expect("the save completes without the flush");
        assert_eq!(std::fs::read(&target).expect("read"), b"new");
        assert!(residue(&dir).is_empty(), "temp residue: {:?}", residue(&dir));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_flush_that_fails_fails_the_save_and_keeps_the_old_file() {
        let dir = regia_test_utils::unique_temp_dir("editor-atomic-write-badsync");
        let target = dir.join("arena.level.ron");
        std::fs::write(&target, b"old").expect("seed");
        let share = Share {
            // ERROR_DISK_FULL, ENOSPC.
            sync: Some(if cfg!(windows) { 112 } else { 28 }),
            ..Share::default()
        };
        let error =
            install_with(&share, &target, b"new", false).expect_err("the data did not reach the volume");
        assert!(error.contains("cannot write"), "{error}");
        assert_eq!(std::fs::read(&target).expect("read"), b"old");
        assert!(residue(&dir).is_empty(), "temp residue: {:?}", residue(&dir));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_rename_refused_twice_by_a_sharing_violation_still_saves() {
        let dir = regia_test_utils::unique_temp_dir("editor-atomic-write-busy");
        let target = dir.join("arena.level.ron");
        std::fs::write(&target, b"old").expect("seed");
        let share = Share {
            busy: std::cell::Cell::new(2),
            ..Share::default()
        };
        install_with(&share, &target, b"new", false).expect("the third try succeeds");
        assert_eq!(share.busy.get(), 0);
        assert_eq!(std::fs::read(&target).expect("read"), b"new");
        assert!(residue(&dir).is_empty(), "temp residue: {:?}", residue(&dir));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_save_keeps_the_permission_bits_where_the_volume_has_them() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = regia_test_utils::unique_temp_dir("editor-atomic-write-mode");
        let target = dir.join("export.sh");
        std::fs::write(&target, b"old").expect("seed");
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o750)).expect("mode");
        let mode = || std::fs::metadata(&target).expect("metadata").permissions().mode() & 0o777;
        install_with(&HostFileOps, &target, b"new", false).expect("save");
        assert_eq!(mode(), 0o750);
        let share = Share {
            mode: Some(NOT_SUPPORTED),
            ..Share::default()
        };
        install_with(&share, &target, b"newer", false).expect("saved without the bits");
        assert_eq!(std::fs::read(&target).expect("read"), b"newer");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Temp-file residue (`*.tmp`, `*.ron.new`) left anywhere in `dir`.
    fn residue(dir: &Path) -> Vec<String> {
        std::fs::read_dir(dir)
            .expect("read dir")
            .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with(".tmp") || n.ends_with(".new"))
            .collect()
    }

    #[test]
    fn failed_write_removes_the_temp_file() {
        let dir = regia_test_utils::unique_temp_dir("editor-atomic-write-fail");
        let target = dir.join("hero.animgraph.ron");
        // A directory at the target path makes the rename fail with an error that is not a
        // transient sharing lock, exercising the "report the error, but clean up the temp"
        // arm.
        std::fs::create_dir(&target).expect("blocker dir");
        let err = write_atomic(&target, b"graph").expect_err("rename onto a directory must fail");
        assert!(err.contains("cannot rename"), "unexpected error: {err}");
        assert!(
            residue(&dir).is_empty(),
            "temp file left behind after the failed save: {:?}",
            residue(&dir)
        );
    }

    #[test]
    fn publish_file_moves_the_source_and_a_failed_publish_leaves_no_temp() {
        let dir = regia_test_utils::unique_temp_dir("editor-atomic-publish");
        let src = dir.join("staged.part");
        let target = dir.join("sub/asset.bin");
        std::fs::write(&src, b"payload").expect("staged");
        publish_file(&src, &target).expect("publish");
        assert_eq!(std::fs::read(&target).expect("target"), b"payload");
        assert!(!src.exists(), "the source is consumed");

        // A directory at the target refuses both the rename and the copied temp's rename: the
        // error is reported, the temp is removed and the staged source stays for the caller.
        let blocked = dir.join("blocked.bin");
        std::fs::create_dir(&blocked).expect("blocker dir");
        std::fs::write(&src, b"again").expect("staged again");
        let err = publish_file(&src, &blocked).expect_err("rename onto a directory must fail");
        assert!(err.contains("cannot rename"), "unexpected error: {err}");
        assert!(residue(&dir).is_empty(), "temp residue: {:?}", residue(&dir));
        assert!(src.exists());
    }

    #[test]
    fn consecutive_writes_leave_no_temp_residue_and_use_unique_names() {
        let dir = regia_test_utils::unique_temp_dir("editor-atomic-write-ok");
        let target = dir.join("hero.animgraph.ron");
        write_atomic(&target, b"one").expect("first write");
        write_atomic(&target, b"two").expect("second write");
        assert_eq!(std::fs::read(&target).expect("read target"), b"two");
        assert!(
            residue(&dir).is_empty(),
            "temp residue after successful saves: {:?}",
            residue(&dir)
        );
        assert_ne!(
            temp_path(&target),
            temp_path(&target),
            "temp names must be unique per call so two processes never share one temp file"
        );
    }

    /// A destination held open without delete
    /// sharing (a viewer or external editor) makes the rename fail with access denied; the
    /// retries must give up, the save must fail and the temp file must be removed, and the
    /// bytes the holder still sees must be the old document (the save never tears the file).
    /// Run on a Windows host: `cargo test -p regia_editor --lib atomic_write`.
    #[cfg(windows)]
    #[test]
    fn locked_destination_fails_without_tearing_or_residue() {
        use std::os::windows::fs::OpenOptionsExt;

        let dir = regia_test_utils::unique_temp_dir("editor-atomic-write-locked");
        let target = dir.join("shot.png");
        std::fs::write(&target, b"old").expect("seed");
        // Share read+write but not delete: the holder can keep reading/writing,
        // while rename fails. The safe standard-library API preserves that setup.
        let holder = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(0x1 | 0x2)
            .open(&target)
            .expect("open without delete sharing");

        let result = write_atomic(&target, b"new-bytes");

        drop(holder);

        result.expect_err("a save over a held-open destination must fail, not tear the file");
        assert_eq!(
            std::fs::read(&target).expect("read target"),
            b"old",
            "the previous document must survive the failed save"
        );
        assert!(residue(&dir).is_empty(), "temp residue: {:?}", residue(&dir));
        // Once the lock is gone the same save succeeds.
        write_atomic(&target, b"new-bytes").expect("save after the lock is released");
        assert_eq!(std::fs::read(&target).expect("read target"), b"new-bytes");
        assert!(residue(&dir).is_empty(), "temp residue: {:?}", residue(&dir));
    }

    /// A read-only destination
    /// (Perforce-style sync) refuses the replacing rename; the save succeeds after the
    /// helper clears the attribute once. Mirrors the bake-description regression test.
    /// Runs on Windows: `cargo test -p regia_editor --lib atomic_write`.
    #[cfg(windows)]
    #[test]
    fn replaces_read_only_destination() {
        let dir = regia_test_utils::unique_temp_dir("editor-atomic-write-readonly");
        let target = dir.join("arena.level.ron");
        write_atomic(&target, b"first").expect("first write");
        let mut perms = std::fs::metadata(&target).expect("meta").permissions();
        perms.set_readonly(true);
        std::fs::set_permissions(&target, perms).expect("mark read-only");
        write_atomic(&target, b"second").expect("rewrite over read-only");
        assert_eq!(std::fs::read(&target).expect("read"), b"second");
        assert!(residue(&dir).is_empty(), "temp residue: {:?}", residue(&dir));
    }

    /// A write that fails AFTER the temp
    /// file was created (disk full, quota) must remove the temp. `RLIMIT_FSIZE=0` makes the
    /// very first write fail with `EFBIG`; a resource limit can only apply to a fresh
    /// process, so this test re-executes itself under `sh -c 'ulimit -f 0; trap "" XFSZ;
    /// exec ...'` (SIGXFSZ ignored so the write returns the error instead of killing the
    /// child) and asserts the child sees the error and no residue. Removing the helper's
    /// write-error cleanup makes the child exit 1. Unix-only (no `ulimit` on Windows).
    #[cfg(unix)]
    #[test]
    fn write_failure_after_create_removes_the_temp() {
        const CHILD: &str = "REGIA_ATOMIC_WRITE_EFBIG_CHILD";
        if std::env::var_os(CHILD).is_some() {
            let dir = regia_test_utils::unique_temp_dir("editor-atomic-write-efbig-child");
            let target = dir.join("graph.animgraph.ron");
            let result = write_atomic(&target, b"some bytes");
            let violated = result.is_ok() || !residue(&dir).is_empty();
            let _ = std::fs::remove_dir_all(&dir);
            std::process::exit(if violated { 1 } else { 0 });
        }
        let exe = std::env::current_exe().expect("current test binary");
        let output = std::process::Command::new("sh")
            .arg("-c")
            .arg("ulimit -f 0; trap '' XFSZ; exec \"$@\"")
            .arg("sh")
            .arg(&exe)
            .arg("--exact")
            .arg("atomic_write::tests::write_failure_after_create_removes_the_temp")
            .env(CHILD, "1")
            // Piped, not inherited: under `ulimit -f 0` the child's own test-harness output would
            // fail with EFBIG when the parent's stdout is a regular file (a log), panicking the
            // child before it reports.
            .output()
            .expect("spawn the file-size-limited child");
        let status = output.status;
        assert!(
            status.success(),
            "child exited with {status}: a failed temp write left residue, or the save succeeded under RLIMIT_FSIZE=0; stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    /// ADR-8691: an untouched save keeps the base bytes and writes nothing; a changed file is
    /// refused (`disk_changed`) and kept; overwrite and Save as write.
    #[test]
    fn save_checked_preserves_bytes_and_refuses_a_changed_file() {
        let dir = regia_test_utils::unique_temp_dir("editor-save-checked");
        let target = dir.join("a.utility.ron");
        std::fs::write(&target, b"// hand written\n(x: 1)\n").expect("seed");
        let base = DiskBase::read(&target).expect("read");
        assert!(!base.changed_on_disk());

        let untouched = save_checked(&target, Some(&base), None, false).expect("untouched save");
        assert!(!untouched.wrote, "an untouched save writes nothing");
        assert_eq!(
            std::fs::read(&target).expect("read"),
            b"// hand written\n(x: 1)\n"
        );

        std::fs::write(&target, b"(x: 2)\n").expect("external edit");
        assert!(base.changed_on_disk());
        let err = save_checked(&target, Some(&base), Some(b"(x: 3)\n"), false).expect_err("conflict");
        assert_eq!(err.code(), DISK_CHANGED);
        assert_eq!(
            std::fs::read(&target).expect("read"),
            b"(x: 2)\n",
            "the external edit survives"
        );
        let err = save_checked(&target, Some(&base), None, false).expect_err("clean conflict");
        assert_eq!(err, CheckedSaveError::Conflict { path: target.clone() });

        let other = dir.join("b.utility.ron");
        let copy = save_checked(&other, Some(&base), None, false).expect("save as copies the base bytes");
        assert!(copy.wrote);
        assert_eq!(copy.replaced, None);
        assert_eq!(std::fs::read(&other).expect("read"), b"// hand written\n(x: 1)\n");

        let forced = save_checked(&target, Some(&base), Some(b"(x: 3)\n"), true).expect("keep mine");
        assert!(forced.wrote);
        assert_eq!(forced.replaced.as_deref(), Some(&b"(x: 2)\n"[..]));
        assert_eq!(forced.base, DiskBase::new(&target, b"(x: 3)\n".to_vec()));
        assert!(!forced.base.changed_on_disk());
        assert_eq!(
            save_checked(&dir.join("c.utility.ron"), None, None, false),
            Err(CheckedSaveError::NothingToWrite)
        );
        assert!(residue(&dir).is_empty(), "temp residue: {:?}", residue(&dir));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
