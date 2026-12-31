// SPDX-License-Identifier: MPL-2.0
//! Windows executable-suffix discovery with explicit environment inputs.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

/// Finds a Windows program in directory order using the supplied executable extensions.
pub(crate) fn find_windows_program(
    program: &str,
    path: Option<&OsStr>,
    pathext: Option<&OsStr>,
) -> Option<PathBuf> {
    let mut directories = std::env::split_paths(path?);
    if Path::new(program).extension().is_some() {
        return directories
            .map(|dir| dir.join(program))
            .find(|candidate| super::is_executable_file(candidate));
    }
    let pathext = pathext
        .unwrap_or_else(|| OsStr::new(".COM;.EXE;.BAT;.CMD"))
        .to_string_lossy();
    let extensions: Vec<_> = pathext
        .split(';')
        .map(str::trim)
        .filter(|extension| {
            extension.starts_with('.') && extension.len() > 1 && !extension.contains(['/', '\\', ':', '\0'])
        })
        .map(str::to_ascii_lowercase)
        .collect();
    directories.find_map(|dir| {
        extensions
            .iter()
            .map(|extension| dir.join(format!("{program}{extension}")))
            .find(|candidate| super::is_executable_file(candidate))
    })
}
