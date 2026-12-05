// SPDX-License-Identifier: MPL-2.0
//! The per-user configuration directory that every desktop tool shares (spec 125 § 6.3, ADR-10187).
//!
//! The editor keeps `editor_prefs.ron` here and `regia setup` keeps `setup-state.json` here, so the
//! editor, the command-line tool, the editor's `setup.status` method and uninstall always agree on
//! the folder. The resolver used to live in `regia_editor`; it moved here unchanged so the CLI,
//! which does not depend on the editor, resolves the same path.

use std::ffi::OsString;
use std::path::PathBuf;

/// The environment variable that overrides the directory everywhere (tests, portable installs).
pub const CONFIG_DIR_ENV: &str = "REGIA_EDITOR_CONFIG_DIR";

/// The per-user configuration directory.
///
/// The base is resolved per OS so a Windows process launched from a POSIX shell (Git Bash,
/// MSYS, some CI launchers) does not inherit that shell's `HOME`/`XDG_CONFIG_HOME` and write
/// its config next to a different base than the same program started from Explorer:
///
/// - `$REGIA_EDITOR_CONFIG_DIR` (and its pre-rename spelling) always wins.
/// - On Windows: `%APPDATA%`, then `%USERPROFILE%`, then the temp directory.
/// - Elsewhere: `$XDG_CONFIG_HOME`, then `$HOME/.config`, then `%APPDATA%`, then
///   `%USERPROFILE%`, then the temp directory (the last two keep stripped-environment
///   launches that set only one of them on the pre-change location, ADR-4825).
///
/// The chosen base gets a `regia` sub-directory.
#[must_use]
pub fn user_config_dir() -> PathBuf {
    user_config_dir_from(|key| crate::brand::env_var_os(key), cfg!(windows))
}

/// Pure resolution of [`user_config_dir`] over an `env` lookup closure (production passes
/// [`crate::brand::env_var_os`], which also reads the pre-rename spelling).
///
/// A variable that is set but empty counts as unset (the XDG rule): `PathBuf::from("")` would put
/// the files in a `regia` directory relative to wherever the program was started.
pub fn user_config_dir_from(env: impl Fn(&str) -> Option<OsString>, windows: bool) -> PathBuf {
    let env = |key: &str| env(key).filter(|value| !value.is_empty());
    if let Some(dir) = env(CONFIG_DIR_ENV) {
        return PathBuf::from(dir);
    }
    let base = if windows {
        env("APPDATA")
            .map(PathBuf::from)
            .or_else(|| env("USERPROFILE").map(PathBuf::from))
    } else {
        env("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| env("HOME").map(|home| PathBuf::from(home).join(".config")))
            .or_else(|| env("APPDATA").map(PathBuf::from))
            .or_else(|| env("USERPROFILE").map(PathBuf::from))
    }
    .unwrap_or_else(std::env::temp_dir);
    base.join("regia")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env_map(pairs: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<OsString> {
        move |key| {
            pairs
                .iter()
                .find(|(k, _)| *k == key)
                .map(|(_, v)| OsString::from(v))
        }
    }

    #[test]
    fn the_override_wins_then_the_platform_order() {
        let env = env_map(&[("REGIA_EDITOR_CONFIG_DIR", "/override"), ("HOME", "/home/dev")]);
        assert_eq!(user_config_dir_from(env, false), PathBuf::from("/override"));
        let env = env_map(&[("HOME", "/home/dev")]);
        assert_eq!(
            user_config_dir_from(env, false),
            PathBuf::from("/home/dev/.config/regia")
        );
        let env = env_map(&[("XDG_CONFIG_HOME", "/x"), ("HOME", "/home/dev")]);
        assert_eq!(user_config_dir_from(env, false), PathBuf::from("/x/regia"));
        let env = env_map(&[("APPDATA", r"C:\A"), ("HOME", r"C:\H")]);
        assert_eq!(
            user_config_dir_from(env, true),
            PathBuf::from(r"C:\A").join("regia")
        );
        let env = env_map(&[("REGIA_EDITOR_CONFIG_DIR", ""), ("HOME", "/home/dev")]);
        assert_eq!(
            user_config_dir_from(env, false),
            PathBuf::from("/home/dev/.config/regia")
        );
    }
}
