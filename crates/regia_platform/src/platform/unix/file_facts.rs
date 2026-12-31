// SPDX-License-Identifier: MPL-2.0
//! File identity and link count on Unix (Linux, Android, macOS, iOS, FreeBSD): `stat`'s device,
//! inode and link count.

use std::fs::{File, Metadata};
use std::os::unix::fs::MetadataExt as _;
use std::path::Path;

use crate::file_facts::{FileFacts, FileIdentity};

fn from_metadata(meta: &Metadata) -> FileFacts {
    FileFacts {
        identity: Some(FileIdentity {
            volume: meta.dev(),
            index: meta.ino(),
        }),
        links: Some(meta.nlink()),
    }
}

/// `fstat` of an open file.
pub(crate) fn file_facts(file: &File) -> std::io::Result<FileFacts> {
    file.metadata().map(|meta| from_metadata(&meta))
}

/// `stat` of a path, a final symlink followed.
pub(crate) fn path_facts(path: &Path) -> std::io::Result<FileFacts> {
    std::fs::metadata(path).map(|meta| from_metadata(&meta))
}

/// `O_NOFOLLOW` and `O_NONBLOCK`.
pub(crate) fn refuse_final_link(options: &mut std::fs::OpenOptions) {
    use std::os::unix::fs::OpenOptionsExt as _;
    options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
}
