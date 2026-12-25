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

/// The per-user configuration directory.
///
/// The base is resolved per OS so a Windows process launched from a POSIX shell (Git Bash,
/// MSYS, some CI launchers) does not inherit that shell's `HOME`/`XDG_CONFIG_HOME` and write
/// its config next to a different base than the same program started from Explorer:
///
/// - `$REGIA_EDITOR_CONFIG_DIR` (and its pre-rename spelling) always wins.
/// - In a cargo test or bench process ([`test_harness_config_dir`]): a directory of its own under
///   the temp directory, so no test reads or writes the user's real recent-projects list,
///   preferences, keys or startup lock.
/// - On Windows: `%APPDATA%`, then `%USERPROFILE%`, then the temp directory.
/// - Elsewhere: `$XDG_CONFIG_HOME`, then `$HOME/.config`, then `%APPDATA%`, then
///   `%USERPROFILE%`, then the temp directory (the last two keep stripped-environment
///   launches that set only one of them on the pre-change location, ADR-4825).
///
/// The chosen base gets a `regia` sub-directory.
///
/// # Panics
///
/// In a debug build, when a test process resolves the real user directory (only possible when
/// `$REGIA_EDITOR_CONFIG_DIR` names it): a test must never touch the user's files.
#[must_use]
pub fn user_config_dir() -> PathBuf {
    let env = |key: &str| crate::brand::env_var_os(key);
    let isolated = test_harness_config_dir();
    let dir = match &isolated {
        Some(dir) if config_override(env).is_none() => dir.clone(),
        _ => user_config_dir_from(env, cfg!(windows)),
    };
    debug_assert!(
        isolated.is_none() || dir != real_user_config_dir(env, cfg!(windows)),
        "a test process resolved the user's real config directory {}",
        dir.display()
    );
    dir
}

/// `$REGIA_EDITOR_CONFIG_DIR` when set and not empty.
fn config_override(env: impl Fn(&str) -> Option<OsString>) -> Option<OsString> {
    env(CONFIG_DIR_ENV).filter(|value| !value.is_empty())
}

/// The platform directory [`user_config_dir_from`] picks with the override ignored.
fn real_user_config_dir(env: impl Fn(&str) -> Option<OsString>, windows: bool) -> PathBuf {
    user_config_dir_from(|key| if key == CONFIG_DIR_ENV { None } else { env(key) }, windows)
}

/// The configuration directory of a cargo test or bench process: `<temp>/regia-test-config-<pid>`,
/// or `None` in any other program.
///
/// A process counts as a test harness when its executable is named the way cargo names test and
/// bench targets, `<target name>-<16 lowercase hex digits>` ([`is_test_harness_exe`]); shipped
/// programs (`regia`, `regia-editor`, games) never are. Every config path of the desktop tools
/// resolves through [`user_config_dir`], so one check here isolates all of them, including tests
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

/// Pure resolution of [`user_config_dir`] over an `env` lookup closure (production passes
/// [`crate::brand::env_var_os`], which also reads the pre-rename spelling).
///
/// A variable that is set but empty counts as unset (the XDG rule): `PathBuf::from("")` would put
/// the files in a `regia` directory relative to wherever the program was started.
pub fn user_config_dir_from(env: impl Fn(&str) -> Option<OsString>, windows: bool) -> PathBuf {
    if let Some(dir) = config_override(&env) {
        return PathBuf::from(dir);
    }
    let env = |key: &str| env(key).filter(|value| !value.is_empty());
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
        assert_ne!(user_config_dir(), real);
        if crate::brand::env_var_os(CONFIG_DIR_ENV).is_none() {
            assert_eq!(user_config_dir(), isolated);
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
