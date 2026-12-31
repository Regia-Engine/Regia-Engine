// SPDX-License-Identifier: MPL-2.0
//! File opens on Unix systems.

use std::os::unix::fs::OpenOptionsExt as _;

/// Makes the open answer at once for a FIFO or a device. The flag does nothing to a regular file.
/// It replaces other custom flags of `options`.
pub(crate) fn open_without_waiting(options: &mut std::fs::OpenOptions) {
    options.custom_flags(libc::O_NONBLOCK);
}

/// As [`open_without_waiting`], and the open fails when the last part of the path is a link.
pub(crate) fn open_without_waiting_or_link(options: &mut std::fs::OpenOptions) {
    options.custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW);
}

/// The metadata of an open file tells every kind of file apart here, so there is nothing to add.
pub(crate) fn is_on_disk(_file: &std::fs::File) -> bool {
    true
}
