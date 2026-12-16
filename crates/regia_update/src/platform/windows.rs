// SPDX-License-Identifier: MPL-2.0
//! Windows: no executable bit, and no folder sync.

use std::io;
use std::path::Path;

/// No-op: whether a file runs is decided by its name, not a mode bit.
pub(crate) fn set_exec(_path: &Path, _exec: bool) -> io::Result<()> {
    Ok(())
}

/// No-op: `std` cannot open a folder as a file on Windows, and NTFS records renames in its own metadata journal.
pub(crate) fn sync_dir(_dir: &Path) {}
