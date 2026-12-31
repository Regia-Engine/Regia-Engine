// SPDX-License-Identifier: MPL-2.0
//! The per-user configuration directory that every desktop tool shares (spec 125 § 6.3, ADR-10187).
//!
//! The editor keeps `editor_prefs.ron` here and `regia setup` keeps `setup-state.json` here, so the
//! editor, the command-line tool, the editor's `setup.status` method and uninstall always agree on
//! the folder. The resolver used to live in `regia_editor`; it moved here unchanged so the CLI,
//! which does not depend on the editor, resolves the same path.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// The environment variable that overrides the directory everywhere (tests, portable installs).
pub const CONFIG_DIR_ENV: &str = "REGIA_EDITOR_CONFIG_DIR";

/// Why there is no per-user configuration folder. Nothing is written in that case: not to the working
/// directory, not to the temp directory and not to the root of a drive (ADR-16830).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum UserConfigError {
    /// No variable that names the folder holds a full path.
    #[error(
        "no folder for user settings: none of the variables that name it holds a full path; set \
         {} to a folder",
        CONFIG_DIR_ENV
    )]
    Unresolved,
    /// The variable that names the folder holds a network (`\\server\share`), device (`\\.\C:`) or
    /// verbatim (`\\?\C:`) path.
    #[error(
        "{variable} holds a network, device or verbatim path; user settings need a path on a drive of \
         this computer"
    )]
    Remote {
        /// The environment variable that holds the path.
        variable: &'static str,
    },
}

impl UserConfigError {
    /// The stable code of the error: `config_dir_unresolved` or `config_dir_remote`.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::Unresolved => "config_dir_unresolved",
            Self::Remote { .. } => "config_dir_remote",
        }
    }
}

/// The per-user configuration directory, or why there is none.
///
/// The base is resolved per OS so a Windows process launched from a POSIX shell (Git Bash,
/// MSYS, some CI launchers) does not inherit that shell's `HOME`/`XDG_CONFIG_HOME` and write
/// its config next to a different base than the same program started from Explorer:
///
/// - `$REGIA_EDITOR_CONFIG_DIR` (and its pre-rename spelling) always wins.
/// - In a cargo test or bench process ([`test_harness_config_dir`]): a directory of its own under
///   the temp directory, so no test reads or writes the user's real recent-projects list,
///   preferences, keys or startup lock.
/// - On Windows: `%APPDATA%`, then `%USERPROFILE%`.
/// - Elsewhere: `$XDG_CONFIG_HOME`, then `$HOME/.config`, then `%APPDATA%`, then
///   `%USERPROFILE%` (the last two keep stripped-environment launches that set only one of them
///   on the pre-change location, ADR-4825).
///
/// The chosen base gets a `regia` sub-directory.
///
/// # Errors
/// [`UserConfigError`]. The caller then writes no per-user file and says why.
///
/// # Panics
///
/// In a debug build, when a test process resolves the real user directory (only possible when
/// `$REGIA_EDITOR_CONFIG_DIR` names it): a test must never touch the user's files.
pub fn resolve_user_config_dir() -> Result<PathBuf, UserConfigError> {
    let env = |key: &str| crate::brand::env_var_os(key);
    let isolated = test_harness_config_dir();
    let dir = match &isolated {
        Some(dir) if config_override(env).is_none() => Ok(dir.clone()),
        _ => resolve_user_config_dir_from(env, cfg!(windows)),
    };
    debug_assert!(
        isolated.is_none() || dir.is_err() || dir != real_user_config_dir(env, cfg!(windows)),
        "a test process resolved the user's real config directory {dir:?}"
    );
    dir
}

/// [`resolve_user_config_dir`] with the temp directory in place of an error.
#[must_use]
#[deprecated(
    since = "0.9.5",
    note = "use `resolve_user_config_dir`, and write no per-user file when it answers an error"
)]
pub fn user_config_dir() -> PathBuf {
    resolve_user_config_dir().unwrap_or_else(|_| std::env::temp_dir().join("regia"))
}

/// `$REGIA_EDITOR_CONFIG_DIR` when set and not empty.
fn config_override(env: impl Fn(&str) -> Option<OsString>) -> Option<OsString> {
    env(CONFIG_DIR_ENV).filter(|value| !value.is_empty())
}

/// The platform directory [`resolve_user_config_dir_from`] picks with the override ignored.
fn real_user_config_dir(
    env: impl Fn(&str) -> Option<OsString>,
    windows: bool,
) -> Result<PathBuf, UserConfigError> {
    resolve_user_config_dir_from(|key| if key == CONFIG_DIR_ENV { None } else { env(key) }, windows)
}

/// The configuration directory of a cargo test or bench process: `<temp>/regia-test-config-<pid>`,
/// or `None` in any other program.
///
/// A process counts as a test harness when its executable is named the way cargo names test and
/// bench targets, `<target name>-<16 lowercase hex digits>` ([`is_test_harness_exe`]); shipped
/// programs (`regia`, `regia-editor`, games) never are. Every config path of the desktop tools
/// resolves through [`resolve_user_config_dir`], so one check here isolates all of them, including tests
/// that set no environment and threads a test spawns.
#[must_use]
pub fn test_harness_config_dir() -> Option<PathBuf> {
    static DIR: OnceLock<Option<PathBuf>> = OnceLock::new();
    DIR.get_or_init(|| {
        let exe = std::env::current_exe().ok()?;
        is_test_harness_exe(&exe)
            .then(|| std::env::temp_dir().join(format!("regia-test-config-{}", std::process::id())))
    })
    .clone()
}

/// Whether `exe` is named like a cargo test or bench executable: the file stem ends in `-`
/// followed by 16 lowercase hex digits (`regia_editor-0123456789abcdef`, `.exe` on Windows).
#[must_use]
pub fn is_test_harness_exe(exe: &Path) -> bool {
    let Some(stem) = exe.file_stem().and_then(|stem| stem.to_str()) else {
        return false;
    };
    let Some((name, hash)) = stem.rsplit_once('-') else {
        return false;
    };
    !name.is_empty()
        && hash.len() == 16
        && hash
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Pure resolution of [`resolve_user_config_dir`] over an `env` lookup closure (production passes
/// [`crate::brand::env_var_os`], which also reads the pre-rename spelling). `windows` picks the order
/// and the rule for a full path, so every host can test both.
///
/// A variable that is set but empty counts as unset (the XDG rule), and so does a relative path in a
/// variable of the OS (the XDG rule as well; on Windows also `C:folder`): either would put the files
/// wherever the program was started. `$REGIA_EDITOR_CONFIG_DIR` may be relative, because the person
/// who starts the program chose it. A network, device or verbatim path is refused rather than
/// skipped, so the settings never move to another folder without a word.
///
/// # Errors
/// [`UserConfigError`].
pub fn resolve_user_config_dir_from(
    env: impl Fn(&str) -> Option<OsString>,
    windows: bool,
) -> Result<PathBuf, UserConfigError> {
    if let Some(dir) = config_override(&env) {
        return local(CONFIG_DIR_ENV, dir);
    }
    let order: &[&'static str] = if windows {
        &["APPDATA", "USERPROFILE"]
    } else {
        &["XDG_CONFIG_HOME", "HOME", "APPDATA", "USERPROFILE"]
    };
    for &variable in order {
        let Some(value) = env(variable).filter(|value| !value.is_empty()) else {
            continue;
        };
        let base = local(variable, value)?;
        if !is_full_path(&base.to_string_lossy(), windows) {
            continue;
        }
        let base = if variable == "HOME" {
            base.join(".config")
        } else {
            base
        };
        return Ok(base.join("regia"));
    }
    Err(UserConfigError::Unresolved)
}

/// [`resolve_user_config_dir_from`] with the temp directory in place of an error.
#[deprecated(
    since = "0.9.5",
    note = "use `resolve_user_config_dir_from`, and write no per-user file when it answers an error"
)]
pub fn user_config_dir_from(env: impl Fn(&str) -> Option<OsString>, windows: bool) -> PathBuf {
    resolve_user_config_dir_from(env, windows).unwrap_or_else(|_| std::env::temp_dir().join("regia"))
}

/// A per-user file that a variable of its own names (`REGIA_RECENT_PROJECTS`), under the same rule as
/// the folder: a path on a drive, looked at by its spelling alone.
///
/// # Errors
/// [`UserConfigError::Remote`] for a network, device or verbatim path.
pub fn local(variable: &'static str, value: OsString) -> Result<PathBuf, UserConfigError> {
    let text = value.to_string_lossy();
    if crate::project_path::is_remote_form(&text) || crate::regular_file::names_a_device(&text) {
        return Err(UserConfigError::Remote { variable });
    }
    Ok(PathBuf::from(value))
}

/// Whether `path` names the same folder whatever the working directory is, up to the drive of a
/// Windows path that starts with a separator.
fn is_full_path(path: &str, windows: bool) -> bool {
    let separator = |byte: Option<&u8>| matches!(byte, Some(b'/' | b'\\'));
    let bytes = path.as_bytes();
    let drive =
        bytes.len() > 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && separator(bytes.get(2));
    drive
        || if windows {
            separator(bytes.first())
        } else {
            bytes.first() == Some(&b'/')
        }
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
    fn cargo_test_executables_are_recognized_and_shipped_programs_are_not() {
        assert!(is_test_harness_exe(Path::new(
            "/t/debug/deps/regia_editor-0123456789abcdef"
        )));
        assert!(is_test_harness_exe(Path::new(
            r"C:\t\debug\deps\samples_browser-fedcba9876543210.exe"
        )));
        for shipped in [
            "/usr/bin/regia-editor",
            "/usr/bin/regia",
            "/opt/game/my-game",
            "/t/debug/deps/regia_editor-0123456789ABCDEF",
            "/t/debug/deps/regia_editor-0123456789abcde",
            "/t/debug/deps/-0123456789abcdef",
        ] {
            assert!(!is_test_harness_exe(Path::new(shipped)), "{shipped}");
        }
    }

    #[test]
    fn this_test_process_never_resolves_the_real_user_directory() {
        let isolated = test_harness_config_dir().expect("a cargo test executable is recognized");
        assert!(
            isolated.starts_with(std::env::temp_dir()),
            "{}",
            isolated.display()
        );
        let real = real_user_config_dir(|key| crate::brand::env_var_os(key), cfg!(windows));
        assert_ne!(resolve_user_config_dir(), real);
        if crate::brand::env_var_os(CONFIG_DIR_ENV).is_none() {
            assert_eq!(resolve_user_config_dir(), Ok(isolated));
        }
    }

    #[test]
    fn the_override_wins_then_the_platform_order() {
        let env = env_map(&[("REGIA_EDITOR_CONFIG_DIR", "/override"), ("HOME", "/home/dev")]);
        assert_eq!(
            resolve_user_config_dir_from(env, false),
            Ok(PathBuf::from("/override"))
        );
        let env = env_map(&[("HOME", "/home/dev")]);
        assert_eq!(
            resolve_user_config_dir_from(env, false),
            Ok(PathBuf::from("/home/dev/.config/regia"))
        );
        let env = env_map(&[("XDG_CONFIG_HOME", "/x"), ("HOME", "/home/dev")]);
        assert_eq!(
            resolve_user_config_dir_from(env, false),
            Ok(PathBuf::from("/x/regia"))
        );
        let env = env_map(&[("APPDATA", r"C:\A"), ("HOME", r"C:\H")]);
        assert_eq!(
            resolve_user_config_dir_from(env, true),
            Ok(PathBuf::from(r"C:\A").join("regia"))
        );
        let env = env_map(&[("REGIA_EDITOR_CONFIG_DIR", ""), ("HOME", "/home/dev")]);
        assert_eq!(
            resolve_user_config_dir_from(env, false),
            Ok(PathBuf::from("/home/dev/.config/regia"))
        );
    }

    /// With nothing to name the folder there is no folder: not the temp directory, not the working
    /// directory and not the root of a drive.
    #[test]
    fn an_unresolved_folder_is_an_error_and_never_another_folder() {
        for windows in [false, true] {
            assert_eq!(
                resolve_user_config_dir_from(|_| None, windows),
                Err(UserConfigError::Unresolved)
            );
            assert_eq!(
                resolve_user_config_dir_from(|_| Some(OsString::new()), windows),
                Err(UserConfigError::Unresolved)
            );
            assert_eq!(
                resolve_user_config_dir_from(
                    |key| (key != CONFIG_DIR_ENV).then(|| "relative".into()),
                    windows
                ),
                Err(UserConfigError::Unresolved)
            );
        }
        let env = env_map(&[("APPDATA", "C:folder")]);
        assert_eq!(
            resolve_user_config_dir_from(env, true),
            Err(UserConfigError::Unresolved)
        );
        assert_eq!(UserConfigError::Unresolved.code(), "config_dir_unresolved");
        // A relative variable is skipped, and the next one counts.
        let env = env_map(&[("XDG_CONFIG_HOME", "x"), ("HOME", "/home/dev")]);
        assert_eq!(
            resolve_user_config_dir_from(env, false),
            Ok(PathBuf::from("/home/dev/.config/regia"))
        );
    }

    /// Every row of the shared table, in every variable that names the folder, on both rules.
    #[test]
    fn network_device_and_verbatim_folders_are_refused() {
        for case in regia_test_utils::path_escapes::CONFIG_PATH_ESCAPES {
            for windows in [false, true] {
                for variable in [
                    CONFIG_DIR_ENV,
                    "APPDATA",
                    "USERPROFILE",
                    "XDG_CONFIG_HOME",
                    "HOME",
                ] {
                    if windows && matches!(variable, "XDG_CONFIG_HOME" | "HOME") {
                        continue;
                    }
                    let env = |key: &str| (key == variable).then(|| OsString::from(case.path));
                    let refused = resolve_user_config_dir_from(env, windows).expect_err(case.name);
                    assert_eq!(refused, UserConfigError::Remote { variable }, "{}", case.name);
                    assert_eq!(refused.code(), "config_dir_remote");
                    assert!(refused.to_string().contains(variable), "{refused}");
                }
            }
        }
    }
}
