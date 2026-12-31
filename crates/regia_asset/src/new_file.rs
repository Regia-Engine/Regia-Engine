// SPDX-License-Identifier: MPL-2.0
//! Creating a file that must not exist yet: whole or not at all, never over another writer's.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// A temporary name next to `path`, unique per process and call.
pub(crate) fn tmp_beside(path: &Path) -> PathBuf {
    static NEXT_TMP: AtomicU64 = AtomicU64::new(0);
    let n = NEXT_TMP.fetch_add(1, Ordering::Relaxed);
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".{}-{n}.tmp", std::process::id()));
    path.with_file_name(name)
}

/// Creates `path` with `bytes`, never replacing a file that exists: `Ok(false)` when one does (or
/// appeared meanwhile). The bytes go to a temporary file that is then hard-linked into place, so a
/// reader sees either no file or the whole file. A volume without hard links gets a checked rename
/// instead, with the same promise.
pub(crate) fn write_new_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<bool> {
    let tmp = tmp_beside(path);
    if let Err(error) = std::fs::write(&tmp, bytes) {
        let _ = std::fs::remove_file(&tmp);
        return Err(error);
    }
    // Windows: a no-replace move, not a hard link, so the new file stays replaceable at once
    // (the hard link's unlinked temp stays delete-pending while a scanner reads it, ADR-8504).
    // It needs no hard links.
    #[cfg(windows)]
    let published = regia_platform::rename_no_replace(&tmp, path).map(|()| true);
    #[cfg(not(windows))]
    let published = match hard_link(&tmp, path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Err(e),
        Err(_) => publish_without_links(&tmp, path),
    };
    if cfg!(not(windows)) || published.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    match published {
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
        other => other,
    }
}

/// Publishes the fully written `tmp` as `path` on a volume without hard links: `Ok(false)` when
/// `path` exists. The check and the rename run under an exclusive lock on the folder, which every
/// writer that comes through here takes and the system drops when its process dies, so nothing is
/// ever left behind that stops a later writer. A volume that has no locks either still never shows
/// a short file; two processes creating one name at the same moment then keep the later file.
#[cfg(not(windows))]
fn publish_without_links(tmp: &Path, path: &Path) -> std::io::Result<bool> {
    // One lock per process as well, for systems whose file locks belong to the process.
    static IN_PROCESS: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _in_process = IN_PROCESS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let folder = path.parent().filter(|p| !p.as_os_str().is_empty());
    let folder = std::fs::File::open(folder.unwrap_or(Path::new("."))).ok();
    let _locked = folder.as_ref().map(std::fs::File::lock);
    match std::fs::symlink_metadata(path) {
        Ok(_) => return Ok(false),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    #[cfg(test)]
    tests::before_publish();
    std::fs::rename(tmp, path).map(|()| true)
}

/// [`std::fs::hard_link`]; a test can stand for a volume without hard links.
#[cfg(not(windows))]
fn hard_link(from: &Path, to: &Path) -> std::io::Result<()> {
    #[cfg(test)]
    if tests::BEFORE_PUBLISH.with_borrow(Option::is_some) {
        return Err(std::io::ErrorKind::Unsupported.into());
    }
    std::fs::hard_link(from, to)
}

#[cfg(all(test, not(windows)))]
mod tests {
    use super::*;

    type Hook = Box<dyn FnMut()>;

    thread_local! {
        /// Set: this thread's volume has no hard links, and this runs just before a new file
        /// appears.
        pub(super) static BEFORE_PUBLISH: std::cell::RefCell<Option<Hook>> =
            const { std::cell::RefCell::new(None) };
    }

    pub(super) fn before_publish() {
        BEFORE_PUBLISH.with_borrow_mut(|hook| {
            if let Some(hook) = hook {
                hook();
            }
        });
    }

    /// On a volume without hard links a process killed while it creates a file leaves no short one
    /// under the final name, a taken name stays taken, and no temporary file is left.
    #[test]
    fn a_volume_without_hard_links_never_shows_a_short_file() {
        let dir = regia_test_utils::unique_temp_dir("new-file-no-links");
        let path = dir.join("a.png.meta");
        let seen = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let (log, watched) = (seen.clone(), path.clone());
        BEFORE_PUBLISH.set(Some(Box::new(move || {
            log.borrow_mut().push(std::fs::read(&watched).ok());
        })));
        assert!(write_new_atomic(&path, b"first").expect("publish"));
        assert!(!write_new_atomic(&path, b"second").expect("taken"));
        BEFORE_PUBLISH.set(None);
        assert_eq!(*seen.borrow(), [None], "a kill here leaves a short file");
        assert_eq!(std::fs::read(&path).expect("file"), b"first");
        assert_eq!(
            std::fs::read_dir(&dir).expect("dir").count(),
            1,
            "a temporary file stays"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
