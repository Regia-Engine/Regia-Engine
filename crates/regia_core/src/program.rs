// SPDX-License-Identifier: MPL-2.0
//! Starting other programs by full path (ADR-16852).
//!
//! `std::process::Command::new("git")` leaves the search to the system, which on Windows looks in
//! the folder of the running program before the system folders, and on every system follows
//! relative and empty `PATH` entries into the current folder. A file named `git` beside a project
//! would then run with the user's rights. [`command`] looks the name up itself, in the absolute
//! folders of `PATH` only, and hands the system a full path.
//!
//! `cargo xtask check-process-starts` finds a bare name or a script host (`sh`, `cmd`, PowerShell)
//! given to a process start in shipped code.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Why [`find_program`] has no path for a name.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ProgramError {
    /// The name is empty or holds a path separator, a drive or a `..`.
    #[error("`{0}` is not a program name")]
    BadName(String),
    /// No absolute `PATH` folder holds an executable file of that name.
    #[error("`{0}` was not found in the folders of PATH")]
    NotFound(String),
}

/// The full path of the program `name`: the first absolute folder of `PATH` that holds an
/// executable file of that name (`<name>.exe` on Windows; a `.bat` or `.cmd` file is found only when
/// the name ends so, because it runs in a script host). Relative and empty `PATH` entries are skipped.
///
/// The path keeps the name it was asked for: a link is not resolved, because a program such as
/// `cargo` can choose what it does by the name it is started with.
///
/// # Errors
///
/// [`ProgramError`].
pub fn find_program(name: &str) -> Result<PathBuf, ProgramError> {
    find_in(name, std::env::var_os("PATH").as_deref())
}

/// [`find_program`] with the folder list `path` in place of the `PATH` variable.
///
/// # Errors
///
/// [`ProgramError`].
pub fn find_in(name: &str, path: Option<&OsStr>) -> Result<PathBuf, ProgramError> {
    if !is_program_name(name) {
        return Err(ProgramError::BadName(name.to_owned()));
    }
    let file = file_name(name);
    std::env::split_paths(path.unwrap_or_default())
        .filter(|folder| folder.is_absolute())
        .map(|folder| folder.join(&file))
        .find(|candidate| is_executable(candidate))
        .ok_or_else(|| ProgramError::NotFound(name.to_owned()))
}

/// A [`Command`] for the program `name`, started by the full path [`find_program`] gives.
///
/// When there is none, the command names a file that does not exist, in a folder only an
/// administrator can create, so starting it fails with [`std::io::ErrorKind::NotFound`] as an
/// unknown name does and the caller handles one error in one place.
#[must_use]
pub fn command(name: &str) -> Command {
    Command::new(find_program(name).unwrap_or_else(|_| missing(name)))
}

/// A [`Command`] for a program that comes from a variable, a setting or another function: a path is
/// started as given, a name as [`command`] does.
#[must_use]
pub fn command_at(program: impl AsRef<OsStr>) -> Command {
    Command::new(resolve_in(program.as_ref(), std::env::var_os("PATH").as_deref()))
}

/// The path [`command_at`] starts for `program`, with the folder list `path` in place of the `PATH`
/// variable. Use it when the child gets a `PATH` of its own and the program must come from there.
#[must_use]
pub fn resolve_in(program: &OsStr, path: Option<&OsStr>) -> PathBuf {
    match program.to_str() {
        Some(name) if is_program_name(name) => find_in(name, path).unwrap_or_else(|_| missing(name)),
        _ if program.is_empty() => missing(""),
        _ => PathBuf::from(program),
    }
}

/// The full path of a Windows system program: `<system folder>\<relative>`, for example
/// `system_program("taskkill.exe")`. The system folder comes from `SystemRoot`, or is
/// `C:\Windows` when that is not an absolute path. On other systems the path names no file.
#[must_use]
pub fn system_program(relative: &str) -> PathBuf {
    windows_folder().join("System32").join(relative)
}

/// The Windows folder: `SystemRoot`, or `C:\Windows` when that is not an absolute path.
#[must_use]
pub fn windows_folder() -> PathBuf {
    std::env::var_os("SystemRoot")
        .map(PathBuf::from)
        .filter(|folder| folder.is_absolute())
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"))
}

/// How a message or a command line shows `program`: by name when it is the one a `PATH` search
/// gives (or was not found), as a user would type it; any other path in full.
#[must_use]
pub fn shown(program: &OsStr) -> String {
    let path = Path::new(program);
    let name = display_name(program);
    if path == missing(&name) || find_program(&name).is_ok_and(|found| found == path) {
        name
    } else {
        program.to_string_lossy().into_owned()
    }
}

/// The name a program is known by: its file name without the folder (and without `.exe`).
#[must_use]
pub fn display_name(program: &OsStr) -> String {
    let path = Path::new(program);
    let name = path.file_name().unwrap_or(program).to_string_lossy();
    match name.len().checked_sub(4).and_then(|at| name.split_at_checked(at)) {
        Some((stem, end)) if !stem.is_empty() && end.eq_ignore_ascii_case(".exe") => stem.to_owned(),
        _ => name.into_owned(),
    }
}

fn is_program_name(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && !name.contains(['/', '\\', ':', '\0'])
}

/// The file a program name stands for on this system.
fn file_name(name: &str) -> String {
    let runs = Path::new(name).extension().is_some_and(|extension| {
        ["exe", "com", "cmd", "bat"]
            .iter()
            .any(|known| extension.eq_ignore_ascii_case(known))
    });
    if cfg!(windows) && !runs {
        format!("{name}.exe")
    } else {
        name.to_owned()
    }
}

/// The path [`command`] uses for a program that was not found.
fn missing(name: &str) -> PathBuf {
    #[cfg(windows)]
    let folder = system_program("regia-program-not-found");
    #[cfg(not(windows))]
    let folder = PathBuf::from("/.regia-program-not-found");
    // A name with a separator in it must not lead out of the folder.
    let name = if is_program_name(name) { name } else { "bad-name" };
    folder.join(file_name(name))
}

/// Whether `path` is a file this process may run, as far as its mode says.
fn is_executable(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::metadata(path).is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
    }
    // The start aliases of Windows store apps (`wt.exe`) are links that cannot be followed, so the
    // entry itself is asked.
    #[cfg(not(unix))]
    {
        std::fs::symlink_metadata(path).is_ok_and(|meta| !meta.is_dir())
    }
}

#[cfg(test)]
mod tests {
    use regia_test_utils::TempDir;

    use super::*;

    /// Puts a file that can run into `folder`.
    fn plant(folder: &Path, name: &str) -> PathBuf {
        std::fs::create_dir_all(folder).expect("folder");
        let path = folder.join(file_name(name));
        std::fs::write(&path, b"x").expect("program");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("mode");
        }
        path
    }

    #[test]
    fn a_program_is_found_by_full_path_in_path_order() {
        let dir = TempDir::new("program-order");
        let (first, second) = (dir.path().join("a"), dir.path().join("b"));
        std::fs::create_dir_all(&first).expect("folder");
        let in_second = plant(&second, "tool");
        let path = std::env::join_paths([&first, &second]).expect("path list");
        assert_eq!(find_in("tool", Some(&path)), Ok(in_second));
        let in_first = plant(&first, "tool");
        assert_eq!(find_in("tool", Some(&path)), Ok(in_first));
        assert_eq!(
            find_in("other", Some(&path)),
            Err(ProgramError::NotFound("other".to_owned()))
        );
        assert_eq!(
            find_in("tool", None),
            Err(ProgramError::NotFound("tool".to_owned()))
        );
    }

    /// Relative entries, the empty entry (the current folder on Unix) and folders never match.
    #[test]
    fn the_current_folder_is_never_searched() {
        // A test runs in its crate's folder: `src` is a relative folder that exists.
        assert!(Path::new("src/program.rs").is_file());
        for entries in ["", ".", "src"] {
            assert!(
                find_in("program.rs", Some(OsStr::new(entries))).is_err(),
                "{entries:?}"
            );
        }
        let dir = TempDir::new("program-folder");
        std::fs::create_dir_all(dir.path().join(file_name("tool"))).expect("folder");
        assert!(find_in("tool", Some(dir.path().as_os_str())).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_file_that_cannot_run_is_skipped() {
        let dir = TempDir::new("program-mode");
        std::fs::write(dir.path().join("tool"), b"x").expect("file");
        assert!(find_in("tool", Some(dir.path().as_os_str())).is_err());
    }

    #[test]
    fn a_name_is_not_a_path() {
        let path = std::env::var_os("PATH");
        for name in ["", ".", "..", "a/b", r"a\b", "../x", "c:x", "a\0b"] {
            assert_eq!(
                find_in(name, path.as_deref()),
                Err(ProgramError::BadName(name.to_owned())),
                "{name:?}"
            );
            assert!(missing(name).is_absolute(), "{name:?}");
        }
    }

    #[test]
    fn an_unknown_program_fails_to_start_as_not_found() {
        let mut command = command("regia-no-such-program");
        let program = PathBuf::from(command.get_program());
        assert!(program.is_absolute(), "{}", program.display());
        assert_eq!(shown(program.as_os_str()), "regia-no-such-program");
        let elsewhere = program.with_file_name("folder").join("tool");
        assert_eq!(shown(elsewhere.as_os_str()), elsewhere.to_string_lossy());
        let error = command.output().expect_err("it does not exist");
        assert_eq!(error.kind(), std::io::ErrorKind::NotFound, "{error}");
    }

    #[test]
    fn a_path_is_started_as_given_and_a_name_is_looked_up() {
        let dir = TempDir::new("program-resolve");
        let tool = plant(dir.path(), "tool");
        let path = Some(dir.path().as_os_str());
        assert_eq!(resolve_in(OsStr::new("tool"), path), tool);
        assert_eq!(resolve_in(tool.as_os_str(), None), tool);
        assert_eq!(
            resolve_in(OsStr::new("./bin/tool"), path),
            PathBuf::from("./bin/tool")
        );
        assert!(resolve_in(OsStr::new("absent"), path).is_absolute());
        assert!(resolve_in(OsStr::new(""), path).is_absolute());
    }

    #[test]
    fn messages_name_the_program_not_its_folder() {
        for (program, name) in [
            ("/usr/bin/git", "git"),
            ("git", "git"),
            ("Git.EXE", "Git"),
            (".exe", ".exe"),
            ("/opt/zip-3.1", "zip-3.1"),
        ] {
            assert_eq!(display_name(OsStr::new(program)), name);
        }
    }
}
