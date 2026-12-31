// SPDX-License-Identifier: MPL-2.0
//! Session leases that exclude writers/retention while allowing external log readers.

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub(super) use windows::{create, try_open};

#[cfg(not(windows))]
use std::{
    fs::{File, OpenOptions, TryLockError},
    io,
    path::Path,
};

#[cfg(not(windows))]
/// Creates and leases a session file.
pub(super) fn create(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new().write(true).create_new(true).open(path)?;
    file.try_lock().map_err(io::Error::other)?;
    Ok(file)
}

#[cfg(not(windows))]
/// Tries to lease an inactive session file.
pub(super) fn try_open(path: &Path) -> io::Result<Option<File>> {
    let file = OpenOptions::new().read(true).write(true).open(path)?;
    match try_lease(&file) {
        Ok(()) => Ok(Some(file)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(error)) => Err(error),
    }
}

/// Tries to take the lease lock of an open file.
#[cfg(not(test))]
pub(super) fn try_lease(file: &std::fs::File) -> Result<(), std::fs::TryLockError> {
    file.try_lock()
}

/// Tries to take the lease lock of an open file, waiting briefly for a lock that is about to go.
///
/// Tests run in parallel in one program and some of them start child processes. Between fork and
/// exec such a child holds a copy of every open file, so a lease its owner has released can stay
/// locked for a moment. A lease that is really held is still reported as held.
#[cfg(test)]
pub(super) fn try_lease(file: &std::fs::File) -> Result<(), std::fs::TryLockError> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(100);
    loop {
        match file.try_lock() {
            Err(std::fs::TryLockError::WouldBlock) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            result => return result,
        }
    }
}
