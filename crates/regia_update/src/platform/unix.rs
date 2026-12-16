// SPDX-License-Identifier: MPL-2.0
//! Unix (Linux, Android, macOS, iOS): unpacked files get `0o755` or `0o644`, whatever mode the archive stored;
//! a folder's entries are made durable by syncing the folder itself.

use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

/// Marks `path` executable (`0o755`) or not (`0o644`).
pub(crate) fn set_exec(path: &Path, exec: bool) -> io::Result<()> {
    let mode = if exec { 0o755 } else { 0o644 };
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
}

/// Flushes `dir`'s entries (renames, new files) to disk: a rename is durable only once its folder is synced.
/// Best effort: a folder that cannot be opened or synced leaves the rename to the file system's own flush.
pub(crate) fn sync_dir(dir: &Path) {
    if let Ok(handle) = fs::File::open(dir) {
        let _ = handle.sync_all();
    }
}
