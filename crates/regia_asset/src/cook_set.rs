// SPDX-License-Identifier: MPL-2.0
//! The cooked cache as one set of files (ADR-16777).
//!
//! A cook changes many files of `.regia/cooked/<platform>/`: the outputs, their keys, the manifest
//! that names them. It writes all of them into a staging directory inside the cache, then renames that
//! directory to [`PUBLISH_DIR`]. The rename is the switch: from then on every reader that goes through
//! [`resolve`] or [`read`] sees the new set, and before it every reader sees the old one. The cook then
//! moves the files to their usual places and removes the directory, which changes nothing a reader sees.
//!
//! Both directories have the same shape:
//!
//! - `set/<name>`: the new contents of `<name>`;
//! - `removed/<name>`: an empty marker, `<name>` is no longer part of the set.
//!
//! While a cook runs, its own thread reads its staged files through the same functions ([`enter`]).
//! Only direct children of the cache directory belong to the set; subdirectories hold per-tool caches.
//! `regia_asset_pipeline` stages, publishes and recovers; this module only finds files and never
//! repairs anything, so a shipped game or a read-only volume can use it.

use std::cell::RefCell;
use std::collections::BTreeSet;
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};

/// Directory of a set that is published and not yet moved into place.
pub const PUBLISH_DIR: &str = ".cook-publish";
/// Start of the name of a staging directory; the rest names the cook that owns it.
pub const STAGING_PREFIX: &str = ".cook-staging-";
/// Subdirectory with the new files.
pub const SET_DIR: &str = "set";
/// Subdirectory with a marker for every removed file.
pub const REMOVED_DIR: &str = "removed";

/// Start of the name of every directory of this module.
const INTERNAL_PREFIX: &str = ".cook-";

/// The staging directory this thread writes to.
#[derive(Debug, Clone)]
struct Staging {
    cache_dir: PathBuf,
    dir: PathBuf,
}

thread_local! {
    #[cfg_attr(
        target_os = "android",
        expect(
            clippy::missing_const_for_thread_local,
            reason = "ADR-12692: Clippy #13422 misreads Android's const TLS expansion"
        )
    )]
    static STAGING: RefCell<Option<Staging>> = const { RefCell::new(None) };
}

/// Ends the staging of [`enter`] when dropped and restores the one before it.
#[derive(Debug)]
#[must_use = "the staging ends when this is dropped"]
pub struct StagingGuard {
    before: Option<Staging>,
    /// The staging belongs to the thread that entered it.
    _not_send: std::marker::PhantomData<*const ()>,
}

impl Drop for StagingGuard {
    fn drop(&mut self) {
        let before = self.before.take();
        STAGING.with(|slot| *slot.borrow_mut() = before);
    }
}

/// Makes this thread write the files of `cache_dir` into `staging` ([`stage`], [`remove`]) and read them
/// from there first ([`resolve`]), until the guard is dropped. The directory is created by the first
/// change.
pub fn enter(cache_dir: &Path, staging: &Path) -> StagingGuard {
    let next = Staging {
        cache_dir: cache_dir.to_path_buf(),
        dir: staging.to_path_buf(),
    };
    StagingGuard {
        before: STAGING.with(|slot| slot.replace(Some(next))),
        _not_send: std::marker::PhantomData,
    }
}

/// Whether this thread is staging the files of `cache_dir`.
#[must_use]
pub fn is_staging(cache_dir: &Path) -> bool {
    staging_of(cache_dir).is_some()
}

fn staging_of(cache_dir: &Path) -> Option<PathBuf> {
    STAGING.with(|slot| {
        slot.borrow()
            .as_ref()
            .filter(|staging| staging.cache_dir == cache_dir)
            .map(|staging| staging.dir.clone())
    })
}

/// Where a layer (a staging or publish directory) has `name`: its file, or a path that does not exist
/// when the layer removes it. `None` when the layer does not mention it.
fn look(layer: &Path, name: &std::ffi::OsStr) -> Option<PathBuf> {
    let file = layer.join(SET_DIR).join(name);
    (file.is_file() || layer.join(REMOVED_DIR).join(name).is_file()).then_some(file)
}

/// The path that holds the current contents of `file`, a cooked file named by its usual place
/// (`<cache dir>/<name>`). A file the current set does not have resolves to a path that does not exist.
///
/// A set can be moved into place between this call and the open; [`read`] covers that.
#[must_use]
pub fn resolve(file: &Path) -> PathBuf {
    let (Some(cache_dir), Some(name)) = (file.parent(), file.file_name()) else {
        return file.to_path_buf();
    };
    if let Some(found) = staging_of(cache_dir).and_then(|dir| look(&dir, name)) {
        return found;
    }
    let publish = cache_dir.join(PUBLISH_DIR);
    if publish.is_dir()
        && let Some(found) = look(&publish, name)
    {
        return found;
    }
    file.to_path_buf()
}

/// Whether the current set has `file`.
#[must_use]
pub fn is_file(file: &Path) -> bool {
    let found = resolve(file);
    // Moved into place since: the usual path has it now.
    found.is_file() || (found != file && resolve(file).is_file())
}

/// Calls `open` with the path that holds the current contents of `file`, once more when the set was
/// moved into place in between.
///
/// # Errors
///
/// What `open` answers.
pub fn with_resolved<T>(file: &Path, mut open: impl FnMut(&Path) -> io::Result<T>) -> io::Result<T> {
    let found = resolve(file);
    match open(&found) {
        Err(error) if error.kind() == io::ErrorKind::NotFound && found != file => open(&resolve(file)),
        other => other,
    }
}

/// Reads the current contents of `file`.
///
/// # Errors
///
/// The current set does not have the file, or it cannot be read.
pub fn read(file: &Path) -> io::Result<Vec<u8>> {
    with_resolved(file, |path| regia_core::regular_file::read(path))
}

/// The names of the files in the current set of `cache_dir`, sorted.
///
/// # Errors
///
/// The directory cannot be listed.
pub fn names(cache_dir: &Path) -> io::Result<BTreeSet<OsString>> {
    // The layers first: a file moved into place meanwhile is then in one of the two lists.
    let layers: Vec<PathBuf> = [Some(cache_dir.join(PUBLISH_DIR)), staging_of(cache_dir)]
        .into_iter()
        .flatten()
        .collect();
    let changes: Vec<_> = layers
        .iter()
        .map(|layer| (files_in(&layer.join(SET_DIR)), files_in(&layer.join(REMOVED_DIR))))
        .collect();
    let mut names = BTreeSet::new();
    for entry in std::fs::read_dir(cache_dir)? {
        let entry = entry?;
        if entry.path().is_file() {
            names.insert(entry.file_name());
        }
    }
    for (set, removed) in changes {
        names.retain(|name| !removed.contains(name));
        names.extend(set);
    }
    Ok(names)
}

/// The names in `dir`; empty when it is not there.
fn files_in(dir: &Path) -> BTreeSet<OsString> {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.file_name())
        .collect()
}

/// Whether `path` lies in a staging or publish directory. A watcher of the cache ignores those: the
/// file is announced when it reaches its usual place.
#[must_use]
pub fn is_internal(path: &Path) -> bool {
    path.ancestors().skip(1).take(2).any(|dir| {
        dir.file_name()
            .is_some_and(|name| name.to_string_lossy().starts_with(INTERNAL_PREFIX))
    })
}

/// Where to write the new contents of `file` while this thread stages its cache directory; `None` when it
/// does not, and the caller writes `file` itself.
///
/// # Errors
///
/// The staging directory cannot be created.
pub fn stage(file: &Path) -> io::Result<Option<PathBuf>> {
    let (Some(cache_dir), Some(name)) = (file.parent(), file.file_name()) else {
        return Ok(None);
    };
    let Some(staging) = staging_of(cache_dir) else {
        return Ok(None);
    };
    let set = staging.join(SET_DIR);
    std::fs::create_dir_all(&set)?;
    match std::fs::remove_file(staging.join(REMOVED_DIR).join(name)) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(Some(set.join(name))),
    }
}

/// Removes `file` from the set this thread stages, or from the disk when it stages none.
///
/// # Errors
///
/// `NotFound` when the current set does not have the file; another error when it cannot be removed.
pub fn remove(file: &Path) -> io::Result<()> {
    let staging = file.parent().and_then(staging_of).zip(file.file_name());
    let Some((staging, name)) = staging else {
        return std::fs::remove_file(file);
    };
    if !is_file(file) {
        return Err(io::ErrorKind::NotFound.into());
    }
    // The marker before the staged file goes, so a failure in between never brings the old file back.
    let removed = staging.join(REMOVED_DIR);
    std::fs::create_dir_all(&removed)?;
    std::fs::write(removed.join(name), [])?;
    match std::fs::remove_file(staging.join(SET_DIR).join(name)) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cache(tag: &str) -> PathBuf {
        let dir = regia_test_utils::unique_temp_dir(tag);
        for (name, bytes) in [("a", "old a"), ("b", "old b")] {
            std::fs::write(dir.join(name), bytes).expect("write");
        }
        dir
    }

    fn list(dir: &Path) -> Vec<String> {
        names(dir)
            .expect("names")
            .into_iter()
            .map(|n| n.to_string_lossy().into_owned())
            .collect()
    }

    fn write(file: &Path, bytes: &str) {
        let target = stage(file).expect("stage").expect("staging");
        std::fs::write(target, bytes).expect("write");
    }

    #[test]
    fn a_staged_set_shows_on_its_thread_and_everywhere_once_published() {
        let dir = cache("cook-set-layers");
        let staging = dir.join(".cook-staging-1");
        let guard = enter(&dir, &staging);
        write(&dir.join("a"), "new a");
        write(&dir.join("c"), "new c");
        remove(&dir.join("b")).expect("remove");
        let gone = remove(&dir.join("b")).expect_err("already removed");
        assert_eq!(gone.kind(), io::ErrorKind::NotFound);
        assert_eq!(read(&dir.join("a")).expect("a"), b"new a");
        assert!(!is_file(&dir.join("b")));
        assert_eq!(list(&dir), ["a", "c"]);

        let elsewhere = dir.clone();
        std::thread::spawn(move || {
            assert_eq!(read(&elsewhere.join("a")).expect("a"), b"old a");
            assert_eq!(list(&elsewhere), ["a", "b"]);
        })
        .join()
        .expect("another reader sees the old set");

        drop(guard);
        assert_eq!(list(&dir), ["a", "b"]);
        std::fs::rename(&staging, dir.join(PUBLISH_DIR)).expect("publish");
        assert_eq!(read(&dir.join("a")).expect("a"), b"new a");
        let b = read(&dir.join("b")).expect_err("b is removed");
        assert_eq!(b.kind(), io::ErrorKind::NotFound);
        assert_eq!(list(&dir), ["a", "c"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_file_moved_into_place_during_the_open_is_still_read() {
        let dir = cache("cook-set-race");
        let set = dir.join(PUBLISH_DIR).join(SET_DIR);
        std::fs::create_dir_all(&set).expect("set");
        std::fs::write(set.join("a"), "new a").expect("write");
        let mut first = true;
        let read = with_resolved(&dir.join("a"), |path| {
            if std::mem::take(&mut first) {
                std::fs::rename(path, dir.join("a"))?;
            }
            std::fs::read(path)
        });
        assert_eq!(read.expect("read"), b"new a");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_removed_file_written_again_is_part_of_the_set() {
        let dir = cache("cook-set-rewrite");
        let _guard = enter(&dir, &dir.join(".cook-staging-1"));
        remove(&dir.join("a")).expect("remove");
        write(&dir.join("a"), "again");
        assert_eq!(read(&dir.join("a")).expect("a"), b"again");
        // Another directory is not staged, and neither is a subdirectory.
        assert!(stage(&dir.join("sub/a")).expect("sub").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_watcher_can_tell_internal_paths() {
        assert!(is_internal(Path::new("/p/linux/.cook-publish/set/x.fckd")));
        assert!(is_internal(Path::new("/p/linux/.cook-staging-1-0/set")));
        assert!(!is_internal(Path::new("/p/linux/x.fckd")));
    }
}
