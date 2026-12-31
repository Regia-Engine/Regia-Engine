// SPDX-License-Identifier: MPL-2.0
//! The clean environment of the programs a tutorial run starts.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// The caller's environment as a map.
#[must_use]
pub fn caller_env() -> BTreeMap<String, String> {
    std::env::vars_os()
        .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
        .collect()
}

/// Variables that name the user's own settings, data and cache folders, and the folder of the tutorial's
/// home each one names instead.
const USER_FOLDERS: &[(&str, &str)] = &[
    ("HOME", ""),
    ("USERPROFILE", ""),
    ("APPDATA", "AppData/Roaming"),
    ("LOCALAPPDATA", "AppData/Local"),
    ("XDG_CONFIG_HOME", ".config"),
    ("XDG_DATA_HOME", ".local/share"),
    ("XDG_STATE_HOME", ".local/state"),
    ("XDG_CACHE_HOME", ".cache"),
    // Windows answers the data folders from the account, not from these variables, so the engine's own
    // overrides are set as well.
    ("REGIA_DATA_DIR", "regia-data"),
    ("REGIA_EDITOR_CONFIG_DIR", "regia-config"),
];
/// The user's desktop session. Dropped, so that no program of a tutorial can open a window.
const SESSION: &[&str] = &[
    "DISPLAY",
    "WAYLAND_DISPLAY",
    "WAYLAND_SOCKET",
    "XAUTHORITY",
    "XDG_RUNTIME_DIR",
    "HOMEDRIVE",
    "HOMEPATH",
];
/// Lists of folders that lose their entries inside the workspace.
const SEARCH_PATHS: &[&str] = &[
    "PATH",
    "LD_LIBRARY_PATH",
    "DYLD_LIBRARY_PATH",
    "DYLD_FALLBACK_LIBRARY_PATH",
];

/// The environment of the programs a tutorial run starts, built from the caller's `env`: every
/// settings, data and cache folder is under `home`, and no `REGIA_*` or `FERRITE_*` variable, display,
/// cargo-set variable or search-path entry under `exclude` (the workspace, where there is one) is left. The rest (the
/// Vulkan driver choice, the locale, the system's own variables) is the caller's, and `CARGO_HOME` and
/// `RUSTUP_HOME` name the caller's toolchain and crate cache, so a page that builds a game finds them.
/// `ignore_case` is how the platform compares variable names (`cfg!(windows)`).
#[must_use]
pub fn clean_env(
    caller: &BTreeMap<String, String>,
    home: &Path,
    exclude: Option<&Path>,
    ignore_case: bool,
) -> BTreeMap<String, String> {
    let same = |a: &str, b: &str| {
        if ignore_case {
            a.eq_ignore_ascii_case(b)
        } else {
            a == b
        }
    };
    let starts = |key: &str, prefix: &str| key.get(..prefix.len()).is_some_and(|head| same(head, prefix));
    let mut env: BTreeMap<String, String> = caller
        .iter()
        .filter(|(key, _)| {
            !(starts(key, "REGIA_")
                || starts(key, "FERRITE_")
                || (starts(key, "CARGO") && !same(key, "CARGO_HOME"))
                || SESSION.iter().any(|s| same(key, s))
                || USER_FOLDERS.iter().any(|(s, _)| same(key, s)))
        })
        .map(|(key, value)| {
            if !SEARCH_PATHS.iter().any(|s| same(key, s)) {
                return (key.clone(), value.clone());
            }
            let kept: Vec<PathBuf> = std::env::split_paths(value)
                .filter(|entry| !exclude.is_some_and(|exclude| entry.starts_with(exclude)))
                .collect();
            let joined = std::env::join_paths(kept)
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default();
            (key.clone(), joined)
        })
        .collect();
    let caller_home = ["HOME", "USERPROFILE"].iter().find_map(|name| {
        caller
            .iter()
            .find(|(key, value)| same(key, name) && !value.is_empty())
    });
    if let Some((_, caller_home)) = caller_home {
        for (key, folder) in [("CARGO_HOME", ".cargo"), ("RUSTUP_HOME", ".rustup")] {
            if !env.keys().any(|k| same(k, key)) {
                let path = Path::new(caller_home).join(folder);
                env.insert(key.to_owned(), path.to_string_lossy().into_owned());
            }
        }
    }
    for (key, folder) in USER_FOLDERS {
        let mut path = home.to_path_buf();
        path.extend(folder.split('/').filter(|part| !part.is_empty()));
        env.insert((*key).to_owned(), path.to_string_lossy().into_owned());
    }
    env
}
