// SPDX-License-Identifier: MPL-2.0
//! Unix executable-file permissions for host program discovery.

use std::os::unix::fs::PermissionsExt;
use std::path::Path;

/// A regular file with at least one Unix execute-permission bit.
pub(crate) fn is_executable_file(path: &Path) -> bool {
    path.metadata()
        .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
}
