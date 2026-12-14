// SPDX-License-Identifier: MPL-2.0
//! Windows sharing-mode leases. Byte-range locks would prevent readers and inherited stdin.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::fs::OpenOptionsExt;
use std::path::Path;

// Public CreateFileW sharing flags: FILE_SHARE_READ | FILE_SHARE_DELETE. Omitting
// FILE_SHARE_WRITE excludes another writer or pruning lease without blocking log readers.
const SHARE_READ_DELETE: u32 = 0x0000_0001 | 0x0000_0004;

fn busy(error: &io::Error) -> bool {
    // ERROR_SHARING_VIOLATION / ERROR_LOCK_VIOLATION.
    matches!(error.raw_os_error(), Some(32 | 33))
}

/// Creates a session with a sharing lease that permits readers.
pub(in crate::log) fn create(path: &Path) -> io::Result<File> {
    match OpenOptions::new()
        .write(true)
        .create_new(true)
        .share_mode(SHARE_READ_DELETE)
        .open(path)
    {
        Err(error) if busy(&error) && path.try_exists()? => {
            Err(io::Error::new(io::ErrorKind::AlreadyExists, error))
        }
        result => result,
    }
}

/// Tries to lease an inactive file without denying readers.
pub(in crate::log) fn try_open(path: &Path) -> io::Result<Option<File>> {
    match OpenOptions::new()
        .read(true)
        .write(true)
        .share_mode(SHARE_READ_DELETE)
        .open(path)
    {
        Ok(file) => Ok(Some(file)),
        Err(error) if busy(&error) => Ok(None),
        Err(error) => Err(error),
    }
}
