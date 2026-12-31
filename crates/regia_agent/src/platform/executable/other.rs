// SPDX-License-Identifier: MPL-2.0
//! Regular-file checks on targets without Unix execute-permission bits.

use std::path::Path;

/// A regular file; the caller selects the executable suffix on targets that require one.
pub(crate) fn is_executable_file(path: &Path) -> bool {
    path.is_file()
}
