// SPDX-License-Identifier: MPL-2.0
//! The steps of an atomic file replace that behave differently on network shares and Windows
//! (ADR-16777).
//!
//! A save writes a temporary file next to its target, flushes it, and renames it over the target.
//! Three of those steps fail on some volumes for reasons that say nothing about the data:
//!
//! - [`sync_file`]: a share may not implement `fsync`. An "unsupported" answer is tolerated; a real
//!   write error (no space, quota, I/O) still fails, because NFS reports those here first.
//! - [`keep_mode`]: a share may have no permission bits. The copy of the old file's mode is skipped.
//! - [`rename_replace`]: another program may hold the target open for a moment. The rename is tried
//!   again with a growing pause.
//!
//! Every tolerated failure is counted ([`write_health`]) and logged once per kind as a warning, then
//! at debug level. [`FileOps`] lets a test inject the failures.

use std::fs::File;
use std::io;
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// Tries of one rename. With pauses of 10, 20, 40, 80 and 160 ms a holder has about 300 ms to let go,
/// which covers virus scanners and search indexers.
pub const RENAME_ATTEMPTS: u32 = 6;

/// The raw operating system error of a rename whose target another program holds open: Windows
/// `ERROR_SHARING_VIOLATION`, and `EBUSY` on Unix (what SMB clients report for it).
#[cfg(windows)]
pub const SHARING_VIOLATION: i32 = 32;
/// The raw operating system error of a rename whose target another program holds open: Windows
/// `ERROR_SHARING_VIOLATION`, and `EBUSY` on Unix (what SMB clients report for it).
#[cfg(not(windows))]
pub const SHARING_VIOLATION: i32 = 16;

/// The operating system calls of an atomic replace. [`HostFileOps`] makes them; a test replaces some
/// to inject failures.
pub trait FileOps {
    /// Flushes `file` to storage.
    ///
    /// # Errors
    ///
    /// The volume refused or failed the flush.
    fn sync(&self, file: &File) -> io::Result<()> {
        file.sync_all()
    }

    /// Sets the permission bits of `file`. Does nothing off Unix.
    ///
    /// # Errors
    ///
    /// The volume refused the change.
    fn set_mode(&self, file: &File, mode: u32) -> io::Result<()> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            file.set_permissions(std::fs::Permissions::from_mode(mode))
        }
        #[cfg(not(unix))]
        {
            let _ = (file, mode);
            Ok(())
        }
    }

    /// Renames `from` to `to`, replacing it.
    ///
    /// # Errors
    ///
    /// The rename failed; `to` is unchanged.
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        std::fs::rename(from, to)
    }

    /// Waits between two tries of a rename.
    fn pause(&self, pause: Duration) {
        std::thread::sleep(pause);
    }
}

/// The operating system's own calls.
#[derive(Debug, Clone, Copy, Default)]
pub struct HostFileOps;

impl FileOps for HostFileOps {}

/// What [`rename_replace`] does about a target marked read-only. It matters on Windows only, where
/// such a target refuses the rename; elsewhere the directory's permissions decide.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadOnlyTarget {
    /// Clear the mark and replace the file (a document the user saves).
    Replace,
    /// Leave the mark, so the rename fails.
    Refuse,
}

/// Flushes `file`, the temporary of a replace of `target`. `Ok(false)` when the volume does not
/// support flushing: the bytes are written, and only their survival of a power cut is not promised.
///
/// # Errors
///
/// The flush failed for any other reason; the data may not have reached the volume.
pub fn sync_file(ops: &dyn FileOps, file: &File, target: &Path) -> io::Result<bool> {
    match ops.sync(file) {
        Ok(()) => Ok(true),
        Err(e) if is_unsupported(&e) => {
            SYNC_UNSUPPORTED.record(
                target,
                &e,
                "the volume does not support flushing a file; saved without it",
            );
            Ok(false)
        }
        Err(e) => Err(e),
    }
}

/// Gives `file`, the temporary of a replace of `target`, the permission bits `target` has now.
/// `Ok(false)` when there was nothing to copy or the volume keeps no permission bits. Call it before
/// writing the contents, so they are never readable by more users than the old file was.
///
/// # Errors
///
/// The bits could not be set for a reason other than missing support.
pub fn keep_mode(ops: &dyn FileOps, file: &File, target: &Path) -> io::Result<bool> {
    let Some(mode) = mode_of(target) else {
        return Ok(false);
    };
    match ops.set_mode(file, mode) {
        Ok(()) => Ok(true),
        // `PermissionDenied`: shares that present every file as another user's refuse `chmod` so.
        Err(e) if is_unsupported(&e) || e.kind() == io::ErrorKind::PermissionDenied => {
            MODE_SKIPPED.record(
                target,
                &e,
                "the volume keeps no permission bits; saved without copying them",
            );
            Ok(false)
        }
        Err(e) => Err(e),
    }
}

#[cfg(unix)]
fn mode_of(target: &Path) -> Option<u32> {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::metadata(target)
        .ok()
        .filter(std::fs::Metadata::is_file)
        .map(|meta| meta.permissions().mode() & 0o777)
}

#[cfg(not(unix))]
fn mode_of(_target: &Path) -> Option<u32> {
    None
}

/// Renames `from` over `to`, trying again while another program holds `to` open. `to` always holds
/// either its old contents or the new ones.
///
/// # Errors
///
/// The rename failed for another reason, or the holder did not let go in [`RENAME_ATTEMPTS`] tries.
pub fn rename_replace(
    ops: &dyn FileOps,
    from: &Path,
    to: &Path,
    read_only: ReadOnlyTarget,
) -> io::Result<()> {
    let mut attempt = 1;
    loop {
        match ops.rename(from, to) {
            Err(e) if attempt < RENAME_ATTEMPTS && is_sharing_violation(&e) => {
                RENAME_RETRIED.record(to, &e, "the target is in use; trying the rename again");
                #[cfg(windows)]
                if attempt == 1 && read_only == ReadOnlyTarget::Replace {
                    clear_read_only(to);
                }
                #[cfg(not(windows))]
                let _ = read_only;
                ops.pause(Duration::from_millis(5 << attempt));
                attempt += 1;
            }
            other => return other,
        }
    }
}

/// Whether `error` says the volume does not implement the call, rather than that it failed.
#[must_use]
pub fn is_unsupported(error: &io::Error) -> bool {
    // Windows: invalid function, not supported, call not implemented.
    #[cfg(windows)]
    let code = matches!(error.raw_os_error(), Some(1 | 50 | 120));
    // `EINVAL` is what `fsync` answers for a file that does not support it; `ENOTTY` is a FUSE file
    // system without the operation.
    #[cfg(unix)]
    let code = error.raw_os_error().is_some_and(|code| {
        [
            libc::EINVAL,
            libc::ENOSYS,
            libc::ENOTTY,
            libc::ENOTSUP,
            libc::EOPNOTSUPP,
        ]
        .contains(&code)
    });
    #[cfg(not(any(unix, windows)))]
    let code = false;
    code || error.kind() == io::ErrorKind::Unsupported
}

/// Whether `error` is a rename refused because another program holds the target open, which clears
/// once it closes the file.
#[must_use]
pub fn is_sharing_violation(error: &io::Error) -> bool {
    // Windows: access denied (a scanner or a delete in progress), sharing violation, lock violation.
    #[cfg(windows)]
    {
        matches!(error.raw_os_error(), Some(5 | SHARING_VIOLATION | 33))
    }
    // `ETXTBSY` (26) is the other spelling SMB clients use.
    #[cfg(not(windows))]
    {
        matches!(error.raw_os_error(), Some(SHARING_VIOLATION | 26))
    }
}

#[cfg(windows)]
fn clear_read_only(path: &Path) {
    if let Ok(meta) = std::fs::metadata(path)
        && meta.permissions().readonly()
    {
        let mut permissions = meta.permissions();
        #[expect(
            clippy::permissions_set_readonly_false,
            reason = "Windows only: clears the read-only attribute, no Unix mode bits (ADR-5959)"
        )]
        permissions.set_readonly(false);
        if let Err(e) = std::fs::set_permissions(path, permissions) {
            tracing::debug!(
                "could not clear the read-only attribute on {}: {e}",
                path.display()
            );
        }
    }
}

/// One kind of tolerated failure.
struct Tolerated {
    count: AtomicU64,
    last: Mutex<Option<ToleratedFailure>>,
}

impl Tolerated {
    const fn new() -> Self {
        Self {
            count: AtomicU64::new(0),
            last: Mutex::new(None),
        }
    }

    fn record(&self, path: &Path, error: &io::Error, what: &str) {
        let first = self.count.fetch_add(1, Ordering::Relaxed) == 0;
        if first {
            tracing::warn!(target: "regia_core", "{}: {what} ({error}); logged once", path.display());
        } else {
            tracing::debug!(target: "regia_core", "{}: {what} ({error})", path.display());
        }
        *self
            .last
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(ToleratedFailure {
            path: path.to_string_lossy().into_owned(),
            error: error.to_string(),
        });
    }

    fn read(&self) -> ToleratedCount {
        ToleratedCount {
            count: self.count.load(Ordering::Relaxed),
            last: self
                .last
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone(),
        }
    }
}

static SYNC_UNSUPPORTED: Tolerated = Tolerated::new();
static MODE_SKIPPED: Tolerated = Tolerated::new();
static RENAME_RETRIED: Tolerated = Tolerated::new();

/// The file and error of a tolerated failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToleratedFailure {
    /// The file being replaced.
    pub path: String,
    /// The operating system's error.
    pub error: String,
}

/// How often one kind of failure was tolerated in this process.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ToleratedCount {
    /// Times since the process started.
    pub count: u64,
    /// The most recent one.
    pub last: Option<ToleratedFailure>,
}

/// What atomic replaces in this process tolerated so far.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WriteHealth {
    /// Flushes the volume does not support.
    pub sync_unsupported: ToleratedCount,
    /// Permission bits not copied.
    pub mode_skipped: ToleratedCount,
    /// Renames tried again because the target was in use, counted per try.
    pub rename_retried: ToleratedCount,
}

/// What atomic replaces in this process tolerated so far.
#[must_use]
pub fn write_health() -> WriteHealth {
    WriteHealth {
        sync_unsupported: SYNC_UNSUPPORTED.read(),
        mode_skipped: MODE_SKIPPED.read(),
        rename_retried: RENAME_RETRIED.read(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    /// Fails calls on demand; counts tries and collects the pauses instead of sleeping.
    #[derive(Default)]
    struct Faults {
        sync: Option<i32>,
        mode: Option<i32>,
        rename: Option<i32>,
        rename_failures: Cell<u32>,
        renames: Cell<u32>,
        pauses: RefCell<Vec<u128>>,
    }

    impl FileOps for Faults {
        fn sync(&self, file: &File) -> io::Result<()> {
            self.sync
                .map_or_else(|| file.sync_all(), |code| Err(io::Error::from_raw_os_error(code)))
        }

        fn set_mode(&self, file: &File, mode: u32) -> io::Result<()> {
            self.mode.map_or_else(
                || HostFileOps.set_mode(file, mode),
                |code| Err(io::Error::from_raw_os_error(code)),
            )
        }

        fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
            self.renames.set(self.renames.get() + 1);
            if let Some(code) = self.rename
                && self.rename_failures.get() > 0
            {
                self.rename_failures.set(self.rename_failures.get() - 1);
                return Err(io::Error::from_raw_os_error(code));
            }
            std::fs::rename(from, to)
        }

        fn pause(&self, pause: Duration) {
            self.pauses.borrow_mut().push(pause.as_millis());
        }
    }

    fn pair(tag: &str) -> (std::path::PathBuf, std::path::PathBuf, std::path::PathBuf) {
        let dir = regia_test_utils::unique_temp_dir(tag);
        let (from, to) = (dir.join("from"), dir.join("to"));
        std::fs::write(&from, "new").expect("write");
        std::fs::write(&to, "old").expect("write");
        (dir, from, to)
    }

    #[test]
    fn a_rename_waits_longer_after_every_sharing_violation() {
        let (dir, from, to) = pair("atomic-retry");
        let ops = Faults {
            rename: Some(SHARING_VIOLATION),
            rename_failures: Cell::new(RENAME_ATTEMPTS - 1),
            ..Faults::default()
        };
        let before = write_health().rename_retried.count;
        rename_replace(&ops, &from, &to, ReadOnlyTarget::Replace).expect("replaced");
        assert_eq!(std::fs::read(&to).expect("read"), b"new");
        assert_eq!(*ops.pauses.borrow(), [10, 20, 40, 80, 160]);
        assert!(write_health().rename_retried.count >= before + 5);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_target_that_stays_in_use_fails_and_keeps_its_contents() {
        let (dir, from, to) = pair("atomic-held");
        let ops = Faults {
            rename: Some(SHARING_VIOLATION),
            rename_failures: Cell::new(u32::MAX),
            ..Faults::default()
        };
        let error = rename_replace(&ops, &from, &to, ReadOnlyTarget::Replace).expect_err("held");
        assert_eq!(error.raw_os_error(), Some(SHARING_VIOLATION));
        assert_eq!(ops.renames.get(), RENAME_ATTEMPTS);
        assert_eq!(std::fs::read(&to).expect("read"), b"old");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn other_rename_errors_are_not_retried() {
        let (dir, from, to) = pair("atomic-missing");
        std::fs::remove_file(&from).expect("remove");
        let ops = Faults::default();
        let error = rename_replace(&ops, &from, &to, ReadOnlyTarget::Refuse).expect_err("missing");
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert_eq!(ops.renames.get(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_unsupported_flush_is_tolerated_and_a_failed_one_is_not() {
        let (dir, from, _) = pair("atomic-sync");
        let file = File::open(&from).expect("open");
        assert!(is_unsupported(&io::Error::from(io::ErrorKind::Unsupported)));
        #[cfg(unix)]
        let (tolerated, failed) = (
            vec![libc::EINVAL, libc::ENOSYS, libc::ENOTSUP, libc::EOPNOTSUPP],
            vec![libc::EIO, libc::ENOSPC, libc::EDQUOT],
        );
        // Write fault, disk full, I/O device error.
        #[cfg(windows)]
        let (tolerated, failed) = (vec![1, 50, 120], vec![29, 112, 1117]);
        #[cfg(any(unix, windows))]
        {
            let with = |code| Faults {
                sync: Some(code),
                ..Faults::default()
            };
            for code in tolerated {
                assert!(
                    !sync_file(&with(code), &file, &from).expect("tolerated"),
                    "{code}"
                );
            }
            for code in failed {
                let error = sync_file(&with(code), &file, &from).expect_err("a write error");
                assert_eq!(error.raw_os_error(), Some(code));
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn the_old_permission_bits_are_kept_or_skipped_where_there_are_none() {
        use std::os::unix::fs::PermissionsExt as _;
        let (dir, from, to) = pair("atomic-mode");
        std::fs::set_permissions(&to, std::fs::Permissions::from_mode(0o600)).expect("mode");
        let file = File::options().write(true).open(&from).expect("open");
        for code in [libc::ENOTSUP, libc::EPERM] {
            let refused = Faults {
                mode: Some(code),
                ..Faults::default()
            };
            assert!(!keep_mode(&refused, &file, &to).expect("skipped"), "{code}");
        }
        let broken = Faults {
            mode: Some(libc::EIO),
            ..Faults::default()
        };
        assert!(keep_mode(&broken, &file, &to).is_err());
        assert!(keep_mode(&HostFileOps, &file, &to).expect("copied"));
        let mode = file.metadata().expect("metadata").permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert!(!keep_mode(&HostFileOps, &file, &dir.join("absent")).expect("nothing to copy"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
