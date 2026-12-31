// SPDX-License-Identifier: MPL-2.0
//! The one rule for names a manifest or an upload gives to a chunk or a release file.

use crate::ChunkError;

/// Why `name` is not one plain file name on every host, or `None` when it is.
///
/// A manifest is data from another machine and its names become paths in the release folder, so a name must stay
/// in that folder and mean the same file everywhere: one component, no `/` or `\\`, no drive letter or `:`, no
/// Windows device name, no trailing dot or space, no control character and none of `<>"|?*`. The path rules are
/// [`regia_core::project_path::check_relative`]'s.
pub(crate) fn unsafe_name(name: &str) -> Option<String> {
    if name.contains(['/', '\\']) {
        return Some("it has a path separator".to_string());
    }
    if name
        .chars()
        .any(|c| c.is_control() || matches!(c, '<' | '>' | '"' | '|' | '?' | '*'))
    {
        return Some("it has a character a file name cannot hold".to_string());
    }
    match regia_core::project_path::check_relative(name) {
        Ok(path) if path.as_os_str() == name => None,
        Ok(_) => Some("it is not a file name".to_string()),
        Err(err) => Some(err.to_string()),
    }
}

/// Refuses a `what` whose name is not one plain file name ([`unsafe_name`]).
///
/// # Errors
///
/// `unsafe_path` with the name and the reason.
pub(crate) fn check_name(what: &str, name: &str) -> Result<(), ChunkError> {
    match unsafe_name(name) {
        None => Ok(()),
        Some(why) => Err(ChunkError::new(
            "unsafe_path",
            format!("{what} {name:?} is not a plain file name: {why}"),
        )),
    }
}
