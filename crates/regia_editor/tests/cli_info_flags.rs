// SPDX-License-Identifier: MPL-2.0
//! `regia-editor --version`, `-V`, `--help` and `-h` print and exit 0 without starting the
//! editor: no window, no startup lock, nothing in the config folder.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// A hang guard only: an information flag returns at once, an editor that starts never does.
const HANG_GUARD: Duration = Duration::from_secs(120);

fn files_under(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return out;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            out.extend(files_under(&path));
        } else {
            out.push(path);
        }
    }
    out
}

/// Runs the editor binary with `flag`, its config folders all inside a fresh sentinel folder,
/// and returns its standard output after checking it exited 0 and wrote nothing there.
fn run(flag: &str) -> String {
    let sentinel = regia_test_utils::unique_temp_dir("cli-info-flags");
    let mut child = Command::new(env!("CARGO_BIN_EXE_regia-editor"))
        .arg(flag)
        .env("REGIA_EDITOR_CONFIG_DIR", sentinel.join("config"))
        .env("REGIA_CONFIG_DIR", sentinel.join("config"))
        .env("HOME", sentinel.join("home"))
        .env("XDG_CONFIG_HOME", sentinel.join("xdg"))
        .env("XDG_DATA_HOME", sentinel.join("data"))
        .env("XDG_CACHE_HOME", sentinel.join("cache"))
        .env("APPDATA", sentinel.join("appdata"))
        .env("LOCALAPPDATA", sentinel.join("localappdata"))
        .env("USERPROFILE", sentinel.join("profile"))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("the editor binary starts");
    let deadline = Instant::now() + HANG_GUARD;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                panic!("`regia-editor {flag}` did not exit: it started the editor");
            }
            Err(err) => panic!("waiting for `regia-editor {flag}`: {err}"),
        }
    }
    let output = child.wait_with_output().expect("the editor's output");
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(
        output.status.success(),
        "`regia-editor {flag}` exited {:?}:\n{stdout}\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    let written = files_under(&sentinel);
    assert!(
        written.is_empty(),
        "`regia-editor {flag}` wrote config, data or lock files: {written:#?}"
    );
    let _ = std::fs::remove_dir_all(&sentinel);
    stdout
}

/// `regia-editor <version> (<short commit>)`, one line.
fn assert_version_line(stdout: &str) {
    let line = stdout.trim_end();
    assert_eq!(line.lines().count(), 1, "{stdout}");
    let rest = line
        .strip_prefix(&format!("regia-editor {} (", env!("CARGO_PKG_VERSION")))
        .unwrap_or_else(|| panic!("not `regia-editor <version> (<commit>)`: {line}"));
    let commit = rest.strip_suffix(')').unwrap_or_else(|| panic!("{line}"));
    assert!(
        commit == "unknown" || (!commit.is_empty() && commit.chars().all(|c| c.is_ascii_hexdigit())),
        "{line}"
    );
}

#[test]
fn version_flags_print_the_version_and_exit() {
    assert_version_line(&run("--version"));
    assert_version_line(&run("-V"));
}

#[test]
fn help_flags_print_the_usage_and_exit() {
    for flag in ["--help", "-h"] {
        let stdout = run(flag);
        assert!(stdout.starts_with("regia-editor "), "{stdout}");
        assert!(stdout.contains("Usage: regia-editor"), "{stdout}");
        for option in ["--project", "--headless", "--version", "--help"] {
            assert!(stdout.contains(option), "{option} missing:\n{stdout}");
        }
    }
}
