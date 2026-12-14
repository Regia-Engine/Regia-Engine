// SPDX-License-Identifier: MPL-2.0
//! Session leases that exclude writers/retention while allowing external log readers.

#[cfg(target_os = "windows")]
mod windows;
#[cfg(target_os = "windows")]
pub(super) use windows::{create, try_open};

#[cfg(not(target_os = "windows"))]
use std::{
    fs::{File, OpenOptions, TryLockError},
    io,
    path::Path,
};

#[cfg(not(target_os = "windows"))]
/// Creates and leases a session file.
pub(super) fn create(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new().write(true).create_new(true).open(path)?;
    file.try_lock().map_err(io::Error::other)?;
    Ok(file)
}

#[cfg(not(target_os = "windows"))]
/// Tries to lease an inactive session file.
pub(super) fn try_open(path: &Path) -> io::Result<Option<File>> {
    let file = OpenOptions::new().read(true).write(true).open(path)?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(error)) => Err(error),
    }
}
