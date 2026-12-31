// SPDX-License-Identifier: MPL-2.0
//! What the file system says a file *is*, apart from the path that led to it (ADR-16773): its
//! identity (device and inode, or volume serial and file index) and its hard link count.
//!
//! Two handles, or a handle and a path, with the same [`FileIdentity`] are the same file. A caller
//! that checks a path and then opens it compares the two, so a file or a link swapped in between is
//! seen.

use std::fs::File;
use std::path::Path;

/// The file system's own name for a file: equal for every path and handle that reach the same file.
///
/// The numbers mean something only to the running system and only while the file exists; a deleted
/// file's identity can be given to a new one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FileIdentity {
    /// The device (Unix) or the volume serial number (Windows).
    pub volume: u64,
    /// The inode (Unix) or the file index (Windows).
    pub index: u64,
}

/// The facts [`file_facts`] and [`path_facts`] report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileFacts {
    /// The file's identity; `None` where the platform or the file system has none.
    pub identity: Option<FileIdentity>,
    /// The number of hard links; `None` where it is unknown. A Unix directory counts its
    /// subdirectories here, so the number says something about sharing only for a regular file.
    pub links: Option<u64>,
}

impl FileFacts {
    /// Facts of a target that reports neither.
    pub const UNKNOWN: Self = Self {
        identity: None,
        links: None,
    };

    /// Whether `other` is known to be a different file. Unknown identities are not a difference.
    #[must_use]
    pub fn differs_from(&self, other: &Self) -> bool {
        matches!((self.identity, other.identity), (Some(a), Some(b)) if a != b)
    }
}

/// The facts of the open file `file`.
///
/// # Errors
/// The metadata query's I/O error.
pub fn file_facts(file: &File) -> std::io::Result<FileFacts> {
    crate::platform::file_facts(file)
}

/// The facts of what `path` names now, a final symlink followed. Works on a directory too.
///
/// # Errors
/// The I/O error of the lookup (nothing there, no permission).
pub fn path_facts(path: &Path) -> std::io::Result<FileFacts> {
    crate::platform::path_facts(path)
}

/// Makes `options` refuse a symlink in the last place of the path and not wait for a pipe's writer,
/// for a path that was canonicalised and must not have become either. A target without such flags
/// leaves `options` as they are; there the caller's comparison of [`FileIdentity`] is the guard.
pub fn refuse_final_link(options: &mut std::fs::OpenOptions) {
    crate::platform::refuse_final_link(options);
}

#[cfg(all(test, any(unix, windows)))]
mod tests {
    use super::*;

    #[test]
    fn a_hard_link_is_the_same_file_with_two_links_and_a_copy_is_not() {
        let temp = regia_test_utils::TempDir::new("file-facts");
        let dir = temp.path();
        let (a, b, c) = (dir.join("a"), dir.join("b"), dir.join("c"));
        std::fs::write(&a, "x").expect("a");
        assert_eq!(path_facts(&a).expect("facts").links, Some(1));
        std::fs::hard_link(&a, &b).expect("link");
        std::fs::copy(&a, &c).expect("copy");
        let facts = path_facts(&a).expect("facts");
        assert!(facts.identity.is_some());
        assert_eq!(facts.links, Some(2));
        assert_eq!(path_facts(&b).expect("facts"), facts);
        assert_eq!(file_facts(&File::open(&b).expect("open")).expect("facts"), facts);
        assert!(facts.differs_from(&path_facts(&c).expect("facts")));
        assert!(!facts.differs_from(&FileFacts::UNKNOWN));
        // A directory has an identity, and it is not its child's.
        assert!(path_facts(dir).expect("dir facts").differs_from(&facts));
        assert!(path_facts(&dir.join("missing")).is_err());
    }
}
