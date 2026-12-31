// SPDX-License-Identifier: MPL-2.0
//! Reading the definition files content names (a query template, a logic graph, a state tree and what
//! it embeds): a project path that stays in the project, and a bounded size.

use std::io;
use std::path::{Path, PathBuf};

use regia_core::project_path::{ProjectPathError, read_regular_capped, resolve_read};

/// Most bytes of one definition file. Larger files are not read.
pub(crate) const MAX_DEFINITION_BYTES: u64 = 1024 * 1024;

/// The file `rel` names under `root`, links resolved.
///
/// # Errors
/// `rel` is not a plain relative path, leads out of `root`, or names nothing
/// ([`ProjectPathError::Io`]).
pub(crate) fn locate(root: &Path, rel: &str) -> Result<PathBuf, ProjectPathError> {
    resolve_read(root, rel)?
        .canonicalize()
        .map_err(|e| ProjectPathError::Io(e.to_string()))
}

/// The text of `file`, links in the path followed.
///
/// # Errors
/// The file cannot be read, is not a regular file, is not UTF-8 or is larger than
/// [`MAX_DEFINITION_BYTES`].
pub(crate) fn read(file: &Path) -> io::Result<String> {
    let bytes = read_regular_capped(&file.canonicalize()?, MAX_DEFINITION_BYTES)?;
    String::from_utf8(bytes).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}
