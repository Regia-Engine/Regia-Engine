// SPDX-License-Identifier: MPL-2.0
//! Hosts that are neither Unix nor Windows: no executable bit and no folder sync.

use std::io;
use std::path::Path;

/// No-op: there is no mode bit to set.
pub(crate) fn set_exec(_path: &Path, _exec: bool) -> io::Result<()> {
    Ok(())
}

/// No-op: the host offers no folder sync.
pub(crate) fn sync_dir(_dir: &Path) {}
