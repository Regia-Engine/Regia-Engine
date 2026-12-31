// SPDX-License-Identifier: MPL-2.0
//! The environment and the shell program a stage runs in.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// The `sh` program for one stage: strict mode, the session's directory, the fence commands
/// echoed as they run, and a trap that saves the environment and directory the commands leave.
#[must_use]
pub fn stage_program(cwd: &Path, scripts: &[String], env_out: &Path, cwd_out: &Path) -> String {
    let mut program = String::new();
    let on_exit = format!(
        "__rc=$?; env -0 > {}; pwd > {}; exit $__rc",
        shell_quote(&env_out.to_string_lossy()),
        shell_quote(&cwd_out.to_string_lossy())
    );
    program.push_str(&format!("trap {} EXIT\n", shell_quote(&on_exit)));
    // `pipefail` is in POSIX 2024 and the FreeBSD `sh`; an older `dash` refuses the option.
    program.push_str("set -eu; if (set -o pipefail) 2>/dev/null; then set -o pipefail; fi\n");
    program.push_str(&format!("cd -- {}\n", shell_quote(&cwd.to_string_lossy())));
    program.push_str("set -x\n");
    for script in scripts {
        program.push_str(script);
        if !script.ends_with('\n') {
            program.push('\n');
        }
    }
    program
}

/// `text` in single quotes for the shell.
#[must_use]
pub fn shell_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

/// Variables the shell sets by itself, never carried from one stage to the next.
const SHELL_OWN: &[&str] = &["_", "SHLVL", "PWD", "OLDPWD"];

/// Parses `env -0` output into a map, dropping the shell's own variables.
#[must_use]
pub fn parse_env_dump(bytes: &[u8]) -> BTreeMap<String, String> {
    bytes
        .split(|b| *b == 0)
        .filter_map(|entry| {
            let text = String::from_utf8_lossy(entry);
            let (key, value) = text.split_once('=')?;
            (!key.is_empty() && !SHELL_OWN.contains(&key)).then(|| (key.to_owned(), value.to_owned()))
        })
        .collect()
}

/// Variables passed from the caller to the stranger's environment, when set: the display, the
/// Vulkan driver choice, the locale, the build-job limits of the host, and the Android SDK the
/// install page tells the reader to set.
pub const PASS_THROUGH: &[&str] = &[
    "DISPLAY",
    "XAUTHORITY",
    "VK_ICD_FILENAMES",
    "VK_DRIVER_FILES",
    "LANG",
    "LC_ALL",
    "TERM",
    "USER",
    "LOGNAME",
    "TMPDIR",
    "ANDROID_HOME",
    "ANDROID_SDK_ROOT",
    "ANDROID_NDK_HOME",
    "ANDROID_NDK_ROOT",
    "JAVA_HOME",
    "CARGO_BUILD_JOBS",
    "CARGO_INCREMENTAL",
    "CARGO_PROFILE_DEV_DEBUG",
];

/// What separates two `PATH` entries on this platform, as [`std::env::split_paths`] reads them.
const PATH_SEPARATOR: &str = if cfg!(windows) { ";" } else { ":" };

/// The stranger's starting environment, built from the caller's `env`: a new `HOME`, `CARGO_HOME`
/// and `RUSTUP_HOME` kept at the caller's toolchain (so the run does not download Rust again; listed
/// as a difference), `PATH` without any entry under `exclude`, and [`PASS_THROUGH`]. Every other
/// variable, `REGIA_*` and `FERRITE_*` among them, is dropped.
#[must_use]
pub fn stranger_env(
    caller: &BTreeMap<String, String>,
    home: &Path,
    exclude: &[PathBuf],
) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    let caller_home = caller.get("HOME").map(PathBuf::from);
    let cargo_home = caller
        .get("CARGO_HOME")
        .map(PathBuf::from)
        .or_else(|| caller_home.as_ref().map(|h| h.join(".cargo")));
    let rustup_home = caller
        .get("RUSTUP_HOME")
        .map(PathBuf::from)
        .or_else(|| caller_home.as_ref().map(|h| h.join(".rustup")));
    let mut path: Vec<PathBuf> = caller
        .get("PATH")
        .map(|p| {
            std::env::split_paths(p)
                .filter(|entry| !exclude.iter().any(|ex| entry.starts_with(ex)))
                .collect()
        })
        .unwrap_or_default();
    if let Some(cargo_home) = &cargo_home {
        let bin = cargo_home.join("bin");
        if !path.contains(&bin) {
            path.insert(0, bin);
        }
        env.insert("CARGO_HOME".to_owned(), cargo_home.to_string_lossy().into_owned());
    }
    if let Some(rustup_home) = rustup_home {
        env.insert(
            "RUSTUP_HOME".to_owned(),
            rustup_home.to_string_lossy().into_owned(),
        );
    }
    let entries: Vec<_> = path.iter().map(|entry| entry.to_string_lossy()).collect();
    env.insert("PATH".to_owned(), entries.join(PATH_SEPARATOR));
    env.insert("HOME".to_owned(), home.to_string_lossy().into_owned());
    for key in PASS_THROUGH {
        if let Some(value) = caller.get(*key) {
            env.insert((*key).to_owned(), value.clone());
        }
    }
    env
}

/// Replaces every [`PASS_THROUGH`] variable of a saved session `env` with the caller's value, or
/// removes it when the caller has none.
pub fn refresh_pass_through(env: &mut BTreeMap<String, String>, caller: &BTreeMap<String, String>) {
    for key in PASS_THROUGH {
        match caller.get(*key) {
            Some(value) => {
                env.insert((*key).to_owned(), value.clone());
            }
            None => {
                env.remove(*key);
            }
        }
    }
}

/// The differences between this run and a clean machine, written into the report.
#[must_use]
pub fn differences(target_dir: &Path) -> Vec<String> {
    vec![
        format!(
            "One CARGO_TARGET_DIR ({}) is shared by every generated project, so the engine is compiled for the \
             projects once; a clean machine compiles it once per project.",
            target_dir.display()
        ),
        "CARGO_HOME and RUSTUP_HOME point at the host's: the pinned toolchain and the crate downloads come from \
         its caches, not from the network."
            .to_owned(),
        "The host already has the system packages, the Vulkan driver (lavapipe here), xvfb and the Android NDK; \
         the walkthrough checks the book's list of them, not their installation."
            .to_owned(),
        "The engine archive is made from this checkout by `regia engine package` (with `--allow-dirty`), not \
         downloaded from a release channel (project question Q15)."
            .to_owned(),
        "Variables passed through from the host: DISPLAY, XAUTHORITY, VK_ICD_FILENAMES, VK_DRIVER_FILES, the \
         locale, TMPDIR, the Android SDK variables, JAVA_HOME and the cargo job and debug-info limits."
            .to_owned(),
    ]
}
