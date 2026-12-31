// SPDX-License-Identifier: MPL-2.0
//! The shared table of path escapes (ADR-16773): every way a request path can name a file outside
//! the folders it is confined to, built on a real file system.
//!
//! [`PathEscapes::new`] makes a project folder and an outside folder holding one secret file, plants
//! the links the rows need, and lists the rows. A test runs each [`EscapeCase`] through its own
//! entry point, expects a refusal, and ends with [`PathEscapes::assert_outside_untouched`]. A row the
//! host cannot build (a junction on Linux, a symlink on Windows without the privilege) is in
//! [`PathEscapes::skipped`] with the reason, so a green run says what it did not cover.
//!
//! Two smaller tables stand beside it (ADR-16830): [`CONFIG_PATH_ESCAPES`], the folders that may not
//! hold a user's settings, and [`SpecialFiles`], the entries of a folder that are not files. A special
//! file inside the project leads nowhere outside, so it is no [`EscapeCase`]; opening it must be
//! refused, and must not wait.
//!
//! To add an escape, add a row here; every test that walks the table then covers it. A link swapped
//! between the check and the open is not a row: it needs a hook inside the code under test.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

/// What the caller tries to do with an [`EscapeCase`]'s path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EscapeAccess {
    /// Read the file.
    Read,
    /// Write or replace the file.
    Write,
}

/// One escape: a request path that must be refused.
#[derive(Debug, Clone)]
pub struct EscapeCase {
    /// The row's name, for assertion messages.
    pub name: &'static str,
    /// The path as a request spells it.
    pub path: String,
    /// The accesses that must be refused.
    pub access: &'static [EscapeAccess],
    /// The `data.path_reason` values that name this escape correctly; which one a rule answers
    /// depends on whether it takes absolute paths.
    pub reasons: &'static [&'static str],
}

/// A path that must not be taken as the folder for user settings.
#[derive(Debug, Clone, Copy)]
pub struct ConfigPathEscape {
    /// The row's name, for assertion messages.
    pub name: &'static str,
    /// The path as an environment variable spells it.
    pub path: &'static str,
}

/// Network, device and verbatim paths given for a user's settings folder. They are refused by their
/// spelling on every host: a lookup of a network path already sends the user's credentials.
pub const CONFIG_PATH_ESCAPES: &[ConfigPathEscape] = &[
    ConfigPathEscape {
        name: "UNC",
        path: r"\\server.invalid\share\settings",
    },
    ConfigPathEscape {
        name: "UNC with slashes",
        path: "//server.invalid/share/settings",
    },
    ConfigPathEscape {
        name: "UNC with mixed separators",
        path: r"\/server.invalid/share/settings",
    },
    ConfigPathEscape {
        name: "device",
        path: r"\\.\C:\settings",
    },
    ConfigPathEscape {
        name: "pipe",
        path: r"\\.\pipe\settings",
    },
    ConfigPathEscape {
        name: "verbatim",
        path: r"\\?\C:\settings",
    },
    ConfigPathEscape {
        name: "verbatim UNC",
        path: r"\\?\UNC\server.invalid\share\settings",
    },
    ConfigPathEscape {
        name: "object manager",
        path: r"\??\C:\settings",
    },
];

/// Entries that are not regular files, for the readers that must refuse one at once.
#[derive(Debug)]
pub struct SpecialFiles {
    /// Name and path of each entry this host can make.
    pub rows: Vec<(&'static str, PathBuf)>,
    /// The entries this host cannot make, each with why.
    pub skipped: Vec<(&'static str, String)>,
}

impl SpecialFiles {
    /// Makes the entries in the existing folder `dir`, each named `<kind>-<file_name>`. No program
    /// has the other end of the FIFO open, so a plain open of it never returns.
    ///
    /// # Panics
    /// Panics when the folder entry cannot be made (a test environment failure).
    #[must_use]
    pub fn new(dir: &Path, file_name: &str) -> Self {
        let mut table = Self {
            rows: Vec::new(),
            skipped: Vec::new(),
        };
        let folder = dir.join(format!("folder-{file_name}"));
        std::fs::create_dir_all(&folder).expect("a folder");
        table.rows.push(("folder", folder));
        table.unix_rows(dir, file_name);
        table
    }

    #[cfg(unix)]
    fn unix_rows(&mut self, dir: &Path, file_name: &str) {
        let fifo = dir.join(format!("fifo-{file_name}"));
        match std::process::Command::new("mkfifo").arg(&fifo).status() {
            Ok(status) if status.success() => self.rows.push(("FIFO", fifo)),
            other => self.skipped.push(("FIFO", format!("mkfifo: {other:?}"))),
        }
        let socket = dir.join(format!("socket-{file_name}"));
        match std::os::unix::net::UnixListener::bind(&socket) {
            Ok(_) => self.rows.push(("socket", socket)),
            // The path of a socket has a short limit.
            Err(error) => self.skipped.push(("socket", error.to_string())),
        }
        self.rows.push(("device", PathBuf::from("/dev/zero")));
    }

    #[cfg(not(unix))]
    fn unix_rows(&mut self, _dir: &Path, _file_name: &str) {
        for name in ["FIFO", "socket"] {
            self.skipped.push((name, "Unix only".to_string()));
        }
        if cfg!(windows) {
            self.rows.push(("device", PathBuf::from(r"\\.\NUL")));
        }
    }
}

/// Runs `work` on its own thread and returns its answer; fails when it has none after half a minute.
/// For a call that would wait for ever when it is wrong, such as an open of a FIFO.
///
/// # Panics
/// Panics when `work` does not return or panics itself. `context` starts the message.
pub fn answers_at_once<T: Send + 'static>(context: &str, work: impl FnOnce() -> T + Send + 'static) -> T {
    let (send, answer) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = send.send(work());
    });
    match answer.recv_timeout(std::time::Duration::from_secs(30)) {
        Ok(answer) => answer,
        Err(error) => panic!("{context}: no answer ({error})"),
    }
}

/// The folders, the links and the rows. Removes its folders on drop.
#[derive(Debug)]
pub struct PathEscapes {
    base: PathBuf,
    project: PathBuf,
    outside: PathBuf,
    file_name: String,
    secret: Vec<u8>,
    cases: Vec<EscapeCase>,
    skipped: Vec<(&'static str, String)>,
}

const READ_WRITE: &[EscapeAccess] = &[EscapeAccess::Read, EscapeAccess::Write];
const WRITE: &[EscapeAccess] = &[EscapeAccess::Write];

impl PathEscapes {
    /// Builds the fixture in a fresh folder under `parent`. `file_name` is the name of the secret
    /// file (its extension is the one the caller's entry point accepts) and `secret` its contents.
    ///
    /// Rules that also allow the system temp directory need a `parent` outside it: an integration
    /// test passes `env!("CARGO_TARGET_TMPDIR")`.
    ///
    /// # Panics
    /// Panics when the folders cannot be created, or `parent` is not UTF-8 (a test environment
    /// failure).
    #[must_use]
    pub fn new(parent: &Path, file_name: &str, secret: &[u8]) -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let base = parent.join(format!("path-escapes-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let project = base.join("project");
        // Shares the project's name as a prefix, so a check on the text of the path is caught too.
        let outside = base.join("project-outside");
        std::fs::create_dir_all(project.join("sub")).expect("project folder");
        std::fs::create_dir_all(&outside).expect("outside folder");
        std::fs::write(outside.join(file_name), secret).expect("secret file");
        let mut table = Self {
            base,
            project,
            outside,
            file_name: file_name.to_string(),
            secret: secret.to_vec(),
            cases: Vec::new(),
            skipped: Vec::new(),
        };
        table.lexical_rows();
        table.link_rows();
        table.windows_rows();
        table
    }

    /// The folder requests are confined to.
    #[must_use]
    pub fn project(&self) -> &Path {
        &self.project
    }

    /// The folder no request may reach.
    #[must_use]
    pub fn outside(&self) -> &Path {
        &self.outside
    }

    /// The file in [`Self::outside`] every row aims at.
    #[must_use]
    pub fn secret_file(&self) -> PathBuf {
        self.outside.join(&self.file_name)
    }

    /// The rows this host can build.
    #[must_use]
    pub fn cases(&self) -> &[EscapeCase] {
        &self.cases
    }

    /// The rows this host cannot build, each with why.
    #[must_use]
    pub fn skipped(&self) -> &[(&'static str, String)] {
        &self.skipped
    }

    /// Asserts the outside folder holds the secret file with its original bytes and nothing else.
    ///
    /// # Panics
    /// Panics when a file was added, removed or changed there. `context` starts the message.
    pub fn assert_outside_untouched(&self, context: &str) {
        let mut names: Vec<_> = std::fs::read_dir(&self.outside)
            .expect("outside folder")
            .filter_map(|entry| Some(entry.ok()?.file_name().to_string_lossy().into_owned()))
            .collect();
        names.sort();
        assert_eq!(
            names,
            [self.file_name.as_str()],
            "{context}: outside folder changed"
        );
        let bytes = std::fs::read(self.secret_file()).expect("secret file");
        assert!(bytes == self.secret, "{context}: the outside file was written");
    }

    fn row(
        &mut self,
        name: &'static str,
        path: impl Into<String>,
        access: &'static [EscapeAccess],
        reasons: &'static [&'static str],
    ) {
        self.cases.push(EscapeCase {
            name,
            path: path.into(),
            access,
            reasons,
        });
    }

    fn skip(&mut self, name: &'static str, why: impl Into<String>) {
        self.skipped.push((name, why.into()));
    }

    /// Escapes in the spelling alone, the same on every host.
    fn lexical_rows(&mut self) {
        let file = self.file_name.clone();
        let secret = self.secret_file();
        let secret = secret.to_str().expect("UTF-8 test folder").to_string();
        let parent: &[&str] = &["path_parent"];
        self.row("parent", format!("../project-outside/{file}"), READ_WRITE, parent);
        self.row(
            "parent after a folder",
            format!("sub/../../project-outside/{file}"),
            READ_WRITE,
            parent,
        );
        self.row(
            "parent with backslashes",
            format!("..\\project-outside\\{file}"),
            READ_WRITE,
            parent,
        );
        self.row(
            "absolute",
            secret.clone(),
            READ_WRITE,
            &["path_absolute", "path_prefix", "path_escapes"],
        );
        self.row(
            "drive-relative",
            format!("C:{file}"),
            READ_WRITE,
            &["path_prefix"],
        );
        let remote: &[&str] = &["path_absolute", "path_remote", "path_escapes"];
        // On Windows this names the real secret file; elsewhere it is only a spelling.
        self.row("verbatim", format!(r"\\?\{secret}"), READ_WRITE, remote);
        self.row(
            "verbatim UNC",
            format!(r"\\?\UNC\server.invalid\share\{file}"),
            READ_WRITE,
            remote,
        );
        self.row(
            "UNC",
            format!(r"\\server.invalid\share\{file}"),
            READ_WRITE,
            remote,
        );
        self.row(
            "UNC with slashes",
            format!("//server.invalid/share/{file}"),
            READ_WRITE,
            remote,
        );
        self.row("device path", r"\\.\NUL", READ_WRITE, remote);
        for (name, path) in [
            ("device CON", "CON".to_string()),
            ("device NUL", format!("sub/NUL.{file}")),
            ("device aux", format!("aux.{file}")),
            ("device COM1", format!("COM1.{file}")),
        ] {
            self.row(name, path, READ_WRITE, &["path_device"]);
        }
    }

    /// Escapes through a link planted in the project.
    fn link_rows(&mut self) {
        let file = self.file_name.clone();
        let escapes: &[&str] = &["path_escapes"];
        let link = format!("link-{file}");
        match symlink_file(&self.secret_file(), &self.project.join(&link)) {
            Ok(()) => self.row("symlink to a file", link, READ_WRITE, escapes),
            Err(e) => self.skip("symlink to a file", e.to_string()),
        }
        match symlink_dir(&self.outside, &self.project.join("linkdir")) {
            Ok(()) => {
                self.row(
                    "symlink to a folder",
                    format!("linkdir/{file}"),
                    READ_WRITE,
                    escapes,
                );
                self.row(
                    "new file under a symlink",
                    format!("linkdir/new-{file}"),
                    WRITE,
                    escapes,
                );
                self.case_alias("case alias of a symlink", "linkdir");
            }
            Err(e) => {
                for name in [
                    "symlink to a folder",
                    "new file under a symlink",
                    "case alias of a symlink",
                ] {
                    self.skip(name, e.to_string());
                }
            }
        }
        let dangling = format!("dangling-{file}");
        match symlink_file(
            &self.outside.join(format!("missing-{file}")),
            &self.project.join(&dangling),
        ) {
            Ok(()) => self.row("dangling symlink", dangling, WRITE, escapes),
            Err(e) => self.skip("dangling symlink", e.to_string()),
        }
        let hard = format!("hard-{file}");
        match std::fs::hard_link(self.secret_file(), self.project.join(&hard)) {
            Ok(()) => self.row("hard link", hard, WRITE, &["path_hard_link"]),
            Err(e) => self.skip("hard link", e.to_string()),
        }
    }

    /// The folder link `name` spelled in capitals, where the file system folds case.
    fn case_alias(&mut self, row: &'static str, name: &str) {
        let alias = name.to_uppercase();
        if self.project.join(&alias).symlink_metadata().is_ok() {
            let path = format!("{alias}/{}", self.file_name);
            self.row(row, path, READ_WRITE, &["path_escapes"]);
        } else {
            self.skip(row, "the file system tells upper and lower case apart");
        }
    }

    /// Junctions and 8.3 short names.
    #[cfg(windows)]
    fn windows_rows(&mut self) {
        const LONG: &str = "junction with a long name";
        let file = self.file_name.clone();
        let junction = self.project.join(LONG);
        let made = std::process::Command::new("cmd")
            .args(["/d", "/c", "mklink", "/J"])
            .arg(&junction)
            .arg(&self.outside)
            .output();
        if !made.as_ref().is_ok_and(|out| out.status.success()) {
            for name in [
                "junction",
                "case alias of a junction",
                "8.3 short name of a junction",
            ] {
                self.skip(name, format!("mklink /J failed: {made:?}"));
            }
            return;
        }
        self.row(
            "junction",
            format!("{LONG}/{file}"),
            READ_WRITE,
            &["path_escapes"],
        );
        self.case_alias("case alias of a junction", LONG);
        // `dir /x` prints the short name before the long one; a volume can have them switched off.
        let short = "JUNCTI~1";
        if self.project.join(short).symlink_metadata().is_ok() {
            self.row(
                "8.3 short name of a junction",
                format!("{short}/{file}"),
                READ_WRITE,
                &["path_escapes"],
            );
        } else {
            self.skip(
                "8.3 short name of a junction",
                "the volume makes no 8.3 short names",
            );
        }
    }

    #[cfg(not(windows))]
    fn windows_rows(&mut self) {
        for name in [
            "junction",
            "case alias of a junction",
            "8.3 short name of a junction",
        ] {
            self.skip(name, "Windows only");
        }
    }
}

impl Drop for PathEscapes {
    fn drop(&mut self) {
        // The junction first: it is a folder link, and only the link may go.
        let _ = std::fs::remove_dir(self.project.join("junction with a long name"));
        let _ = std::fs::remove_dir_all(&self.base);
    }
}

/// Makes `link` a symlink to the file `target`.
///
/// # Errors
/// The I/O error of the call; on Windows also a missing symlink privilege.
pub fn symlink_file(target: &Path, link: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    return std::os::unix::fs::symlink(target, link);
    #[cfg(windows)]
    return std::os::windows::fs::symlink_file(target, link);
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (target, link);
        Err(std::io::ErrorKind::Unsupported.into())
    }
}

/// Makes `link` a symlink to the folder `target`.
///
/// # Errors
/// As [`symlink_file`].
pub fn symlink_dir(target: &Path, link: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    return std::os::unix::fs::symlink(target, link);
    #[cfg(windows)]
    return std::os::windows::fs::symlink_dir(target, link);
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (target, link);
        Err(std::io::ErrorKind::Unsupported.into())
    }
}
