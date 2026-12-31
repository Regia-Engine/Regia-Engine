// SPDX-License-Identifier: MPL-2.0
//! Noticing that a file changed when its modification time did not (ADR-16777).
//!
//! Hot reload and the editor's file caches ask one question: is this still the file I read? Size and
//! modification time alone answer it wrongly when a save replaces the file inside the file system's
//! time resolution, or when a tool restores the old time after writing. Two answers live here:
//!
//! - [`FileIdentity`]: a cheap, copyable key of one `metadata` call. On Unix it also holds the inode
//!   and the change time, which a replace always moves and no tool can set back. Fit for caches of
//!   large files.
//! - [`FileStamp`]: the identity plus a digest of the contents. The contents are read again only
//!   while the metadata cannot be trusted. Fit for the text files hot reload watches.

use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// How long before a read a file must have last changed for unchanged metadata to prove unchanged
/// contents. It covers the coarsest common time resolution (2 s on FAT and exFAT).
const SETTLE: Duration = Duration::from_secs(3);

/// Files up to this size are digested. A larger file is judged by its [`FileIdentity`] alone, so a
/// poll never reads it.
const DIGEST_MAX: u64 = 16 * 1024 * 1024;

/// What one `metadata` call says about which version of a file is on disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FileIdentity {
    len: u64,
    modified: Option<SystemTime>,
    /// Device, inode, and change time in seconds and nanoseconds. `None` where the standard library
    /// has no stable file id (Windows, browsers).
    unix: Option<(u64, u64, i64, i64)>,
}

impl FileIdentity {
    /// The identity of the file at `path` now, following links; `None` when it cannot be examined.
    #[must_use]
    pub fn of(path: &Path) -> Option<Self> {
        std::fs::metadata(path).ok().map(|meta| Self::of_metadata(&meta))
    }

    /// The identity `meta` describes.
    #[must_use]
    pub fn of_metadata(meta: &std::fs::Metadata) -> Self {
        #[cfg(unix)]
        let unix = {
            use std::os::unix::fs::MetadataExt as _;
            Some((meta.dev(), meta.ino(), meta.ctime(), meta.ctime_nsec()))
        };
        #[cfg(not(unix))]
        let unix = None;
        Self {
            len: meta.len(),
            modified: meta.modified().ok(),
            unix,
        }
    }

    /// The file's size in bytes.
    #[must_use]
    pub fn len(&self) -> u64 {
        self.len
    }

    /// Whether the file holds no bytes.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The file's modification time, where the file system keeps one.
    #[must_use]
    pub fn modified(&self) -> Option<SystemTime> {
        self.modified
    }

    /// Whether equal metadata proves equal contents for a file read at `read_at_ns`: the metadata
    /// carries a change time, and that time is far enough before the read that a later write would
    /// have moved it.
    fn settled(&self, read_at_ns: u64) -> bool {
        let Some((_, _, seconds, nanos)) = self.unix else {
            return false;
        };
        let changed = u64::try_from(seconds)
            .unwrap_or(0)
            .saturating_mul(1_000_000_000)
            .saturating_add(u64::try_from(nanos).unwrap_or(0));
        changed.saturating_add(nanos_of(SETTLE)) < read_at_ns
    }
}

/// Which version of a file was read, or that there was none.
///
/// ```
/// use regia_core::file_stamp::FileStamp;
///
/// let path = std::env::temp_dir().join(format!("regia-stamp-doc-{}.ron", std::process::id()));
/// let missing = FileStamp::of(&path);
/// assert!(missing.is_current(&path));
/// std::fs::write(&path, "(a: 1)").unwrap();
/// assert!(!missing.is_current(&path));
/// let stamp = FileStamp::of(&path);
/// assert!(stamp.is_current(&path));
/// std::fs::write(&path, "(a: 2)").unwrap();
/// assert!(!stamp.is_current(&path));
/// std::fs::remove_file(&path).unwrap();
/// ```
#[derive(Debug, Default)]
pub struct FileStamp {
    seen: Option<Seen>,
}

#[derive(Debug)]
struct Seen {
    identity: FileIdentity,
    /// `None` for a file over [`DIGEST_MAX`].
    digest: Option<u64>,
    /// When the contents were last known to match `digest`, in nanoseconds since the Unix epoch.
    /// Atomic so that a check through a shared reference can settle the stamp.
    read_at_ns: AtomicU64,
}

impl Clone for FileStamp {
    fn clone(&self) -> Self {
        Self {
            seen: self.seen.as_ref().map(|seen| Seen {
                identity: seen.identity,
                digest: seen.digest,
                read_at_ns: AtomicU64::new(seen.read_at_ns.load(Ordering::Relaxed)),
            }),
        }
    }
}

/// Equal when both saw the same version of the file (or none); when they looked does not matter.
impl PartialEq for FileStamp {
    fn eq(&self, other: &Self) -> bool {
        match (&self.seen, &other.seen) {
            (Some(a), Some(b)) => a.identity == b.identity && a.digest == b.digest,
            (None, None) => true,
            _ => false,
        }
    }
}

impl Eq for FileStamp {}

impl FileStamp {
    /// The stamp of the file at `path` now. A file that is missing or cannot be read gets the stamp
    /// of no file, which stays current until it can be read.
    ///
    /// Take the stamp before reading the file for use: a save between the two then shows as a change
    /// at the next check instead of being missed.
    #[must_use]
    pub fn of(path: &Path) -> Self {
        Self { seen: see(path) }
    }

    /// Whether `path` still holds the contents this stamp was taken of.
    ///
    /// Costs one `metadata` call once the file has been quiet for a few seconds. Before that, and
    /// where the platform has no change time, a file of up to 16 MiB is read and compared.
    #[must_use]
    pub fn is_current(&self, path: &Path) -> bool {
        let Some(seen) = &self.seen else {
            return see(path).is_none();
        };
        let Some(now) = FileIdentity::of(path) else {
            return false;
        };
        if now != seen.identity {
            return false;
        }
        let Some(digest) = seen.digest else {
            return true;
        };
        if seen.identity.settled(seen.read_at_ns.load(Ordering::Relaxed)) {
            return true;
        }
        let read_at_ns = now_ns();
        match digest_of(path) {
            Ok(current) if current == digest => {
                seen.read_at_ns.store(read_at_ns, Ordering::Relaxed);
                true
            }
            _ => false,
        }
    }
}

fn see(path: &Path) -> Option<Seen> {
    // Metadata first: a write after it moves the identity, so the pair can never join new metadata
    // to old contents.
    let meta = std::fs::metadata(path).ok().filter(std::fs::Metadata::is_file)?;
    let identity = FileIdentity::of_metadata(&meta);
    let read_at_ns = now_ns();
    let digest = if identity.len <= DIGEST_MAX {
        Some(digest_of(path).ok()?)
    } else {
        None
    };
    Some(Seen {
        identity,
        digest,
        read_at_ns: AtomicU64::new(read_at_ns),
    })
}

fn digest_of(path: &Path) -> io::Result<u64> {
    Ok(digest(&std::fs::read(path)?))
}

/// A 64-bit digest for change detection, not for security. Every step is a bijection of the state, so
/// two inputs of one length that differ in a single 8-byte word always differ in the result.
fn digest(bytes: &[u8]) -> u64 {
    let step = |state: u64, word: u64| (state ^ word).wrapping_mul(0x9e37_79b9_7f4a_7c15).rotate_left(29);
    let mut state = step(0, bytes.len() as u64);
    for chunk in bytes.chunks(8) {
        let mut word = [0; 8];
        word[..chunk.len()].copy_from_slice(chunk);
        state = step(state, u64::from_le_bytes(word));
    }
    state
}

fn nanos_of(duration: Duration) -> u64 {
    u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX)
}

fn now_ns() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, nanos_of)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn file(tag: &str) -> (PathBuf, PathBuf) {
        let dir = regia_test_utils::unique_temp_dir(tag);
        let path = dir.join("a.ron");
        (dir, path)
    }

    /// Replaces `path` through a sibling and gives the new file the modification time `when`.
    fn replace_at(path: &Path, text: &str, when: SystemTime) {
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, text).expect("write");
        std::fs::File::options()
            .write(true)
            .open(&tmp)
            .and_then(|f| f.set_modified(when))
            .expect("time");
        std::fs::rename(&tmp, path).expect("replace");
    }

    #[test]
    fn a_replace_with_the_same_size_and_time_is_a_change() {
        let (dir, path) = file("stamp-replace");
        let when = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        replace_at(&path, "one", when);
        let first = FileStamp::of(&path);
        assert!(first.is_current(&path));
        replace_at(&path, "two", when);
        assert!(!first.is_current(&path));
        let second = FileStamp::of(&path);
        assert!(second.is_current(&path));
        replace_at(&path, "six", when);
        assert!(!second.is_current(&path));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_in_place_write_with_the_same_size_and_time_is_a_change() {
        let (dir, path) = file("stamp-inplace");
        let when = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let write = |text: &str| {
            std::fs::write(&path, text).expect("write");
            std::fs::File::options()
                .write(true)
                .open(&path)
                .and_then(|f| f.set_modified(when))
                .expect("time");
        };
        write("one");
        let stamp = FileStamp::of(&path);
        write("two");
        assert!(!stamp.is_current(&path));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_missing_file_is_current_until_it_appears_and_a_deleted_one_is_not() {
        let (dir, path) = file("stamp-missing");
        let missing = FileStamp::of(&path);
        assert!(missing.is_current(&path));
        std::fs::write(&path, "x").expect("write");
        assert!(!missing.is_current(&path));
        let stamp = FileStamp::of(&path);
        std::fs::remove_file(&path).expect("remove");
        assert!(!stamp.is_current(&path));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_a_change_time_well_before_the_read_settles_a_stamp() {
        let identity = FileIdentity {
            len: 1,
            modified: None,
            unix: Some((1, 1, 100, 0)),
        };
        assert!(!identity.settled(100_000_000_000));
        assert!(!identity.settled(103_000_000_000));
        assert!(identity.settled(103_000_000_001));
        let without_change_time = FileIdentity {
            unix: None,
            ..identity
        };
        assert!(!without_change_time.settled(u64::MAX));
    }

    #[test]
    fn the_digest_covers_length_order_and_the_tail() {
        let all = [
            digest(b""),
            digest(b"\0"),
            digest(b"\0\0"),
            digest(b"abcdefgh12345678"),
            digest(b"12345678abcdefgh"),
            digest(b"abcdefgh12345679"),
        ];
        for (i, a) in all.iter().enumerate() {
            assert!(all.iter().skip(i + 1).all(|b| a != b), "{i}");
        }
    }
}
