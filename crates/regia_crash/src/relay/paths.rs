// SPDX-License-Identifier: MPL-2.0
//! Where log sharing keeps its files: the consent in the user's Regia config, the outbox under the
//! user data folder, and the two log folders a report may read (spec 28 § 10.1, § 10.2, § 10.6).

use std::ffi::OsString;
use std::path::PathBuf;

use regia_core::user_config;

/// Overrides the user config base (the folder that holds `log-sharing.txt`).
pub const CONFIG_DIR_ENV: &str = "REGIA_CONFIG_DIR";

/// The editor's own config override; honored second so both tools read one consent.
pub const EDITOR_CONFIG_DIR_ENV: &str = "REGIA_EDITOR_CONFIG_DIR";

/// Overrides the outbox folder's parent (`log-relay`), for tests.
pub const RELAY_DIR_ENV: &str = "REGIA_LOG_RELAY_DIR";

/// Overrides the list of log folders a report reads (paths joined like `PATH`), for tests.
pub const LOG_DIRS_ENV: &str = "REGIA_LOG_SHARING_DIRS";

/// The user's Regia config folder: `REGIA_CONFIG_DIR`, then `REGIA_EDITOR_CONFIG_DIR`, then
/// `%APPDATA%\regia` on Windows and `$XDG_CONFIG_HOME/regia` or `~/.config/regia` elsewhere (the
/// editor's `user_config_dir`). `None` when none of those is known, or when the one that counts names a
/// network or device path (ADR-16830): sharing then stays off, and nothing is written. A cargo
/// test process with neither override set uses its own temporary folder
/// ([`regia_core::user_config::test_harness_config_dir`]), never the user's.
#[must_use]
pub fn config_dir() -> Option<PathBuf> {
    let env = |key: &str| std::env::var_os(key);
    let overridden = [CONFIG_DIR_ENV, EDITOR_CONFIG_DIR_ENV]
        .iter()
        .any(|key| env(key).is_some_and(|value| !value.is_empty()));
    match regia_core::user_config::test_harness_config_dir() {
        Some(dir) if !overridden => Some(dir),
        _ => config_dir_from(env, cfg!(windows)),
    }
}

/// [`config_dir`] over an explicit environment lookup (tests). A set but empty variable counts as unset.
#[must_use]
pub fn config_dir_from(env: impl Fn(&str) -> Option<OsString>, windows: bool) -> Option<PathBuf> {
    // The first variable that is set decides. A refused one ends the search: the consent in another
    // folder may be another answer.
    let first = |keys: &[&'static str]| {
        keys.iter()
            .find_map(|key| Some((*key, env(key).filter(|value| !value.is_empty())?)))
    };
    if let Some((key, dir)) = first(&[CONFIG_DIR_ENV, EDITOR_CONFIG_DIR_ENV]) {
        return user_config::local(key, dir).ok();
    }
    let (key, base) = first(if windows {
        &["APPDATA", "USERPROFILE"]
    } else {
        &["XDG_CONFIG_HOME", "HOME"]
    })?;
    let base = user_config::local(key, base).ok()?;
    Some(match key {
        "HOME" => base.join(".config").join("regia"),
        _ => base.join("regia"),
    })
}

/// The folder that holds the outbox and `sent.txt`: `REGIA_LOG_RELAY_DIR`, else
/// `<root>/log-relay` under a `REGIA_DATA_DIR` root, else `<user data>/RegiaEngine/log-relay`.
/// `None` on platforms without one.
#[must_use]
pub fn relay_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os(RELAY_DIR_ENV).filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(dir));
    }
    if let Some(root) = regia_platform::paths::data_dir() {
        return Some(root.join("log-relay"));
    }
    engine_data_dir().map(|dir| dir.join("log-relay"))
}

/// The log folders a report may read: `REGIA_LOG_SHARING_DIRS` when set, else `<root>/logs` under
/// a `REGIA_DATA_DIR` root (one app per root), else the `regia` CLI's and the editor's `logs`
/// folders under `<user data>/RegiaEngine`.
#[must_use]
pub fn log_dirs() -> Vec<PathBuf> {
    if let Some(list) = std::env::var_os(LOG_DIRS_ENV).filter(|v| !v.is_empty()) {
        return std::env::split_paths(&list).collect();
    }
    if let Some(root) = regia_platform::paths::data_dir() {
        return vec![root.join("logs")];
    }
    engine_data_dir()
        .map(|dir| {
            ["regia", "regia-editor"]
                .into_iter()
                .map(|app| dir.join(app).join("logs"))
                .collect()
        })
        .unwrap_or_default()
}

/// `<user data>/RegiaEngine`: the parent of every Regia tool's `user://` folder.
fn engine_data_dir() -> Option<PathBuf> {
    #[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
    {
        regia_platform::paths::user_dir().and_then(|dir| dir.parent().map(PathBuf::from))
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
    {
        None
    }
}
