// SPDX-License-Identifier: MPL-2.0
//! Sets up revision control for a project that has none (ADR-13415): `git init` in the project
//! directory, ignore rules for the editor's per-user state and build output, git LFS attributes that
//! store the binary source and cooked formats through LFS and mark them `lockable`, and a first
//! commit of the rest. Existing `.gitignore` and `.gitattributes` files are kept; only the missing
//! lines are appended. Every git call goes through [`GitProgram`] (argument vectors, no prompt).

use std::path::Path;

use serde_json::{Value, json};

use super::{GitDriver, GitProgram, RevisionControl as _, VcsError};

/// The message of the first commit.
pub const FIRST_COMMIT_MESSAGE: &str = "Set up revision control";

/// File extensions stored through git LFS and marked `lockable`: image, model, audio, video and
/// font sources, and the engine's binary cooked and baked formats. Lowercase, without the dot.
pub const LFS_EXTENSIONS: &[&str] = &[
    // Image sources.
    "png", "jpg", "jpeg", "tga", "bmp", "tif", "tiff", "psd", "hdr", "exr", "ktx2", "dds", "basis",
    // Model sources.
    "glb", "fbx", "blend", "spz", // Audio, video and fonts.
    "wav", "ogg", "flac", "mp3", "mp4", "webm", "ttf", "otf",
    // Binary cooked, baked and recorded formats (`docs/formats`).
    "fckd", "flmap", "fgiv", "rvm", "fmlt", "fcap", "frec", "netdemo", "r16", "raw", "bin",
];

/// The `.gitignore` lines setup makes sure of: cargo output, the editor's per-user state, the
/// build and packaging output.
#[must_use]
pub fn ignore_entries() -> Vec<String> {
    vec![
        "/target".to_string(),
        format!("/{}", regia_core::brand::PROJECT_STATE_DIR),
        "/build".to_string(),
        "/dist".to_string(),
    ]
}

/// The `.gitattributes` line of one extension.
#[must_use]
pub fn attribute_line(extension: &str) -> String {
    format!("*.{extension} filter=lfs diff=lfs merge=lfs -text lockable")
}

/// Who the first commit is by, when git has no identity configured. Written into the new
/// repository's own configuration (`user.name`, `user.email`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Identity {
    /// `user.name`.
    pub name: String,
    /// `user.email`.
    pub email: String,
}

/// What setup did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SetupReport {
    /// The repository's top directory (the project directory).
    pub root: String,
    /// `.gitignore` lines appended.
    pub ignore_added: Vec<String>,
    /// `.gitattributes` lines appended.
    pub attributes_added: Vec<String>,
    /// git LFS is installed and its filters were enabled for the repository.
    pub lfs: bool,
    /// The first commit's id.
    pub commit: String,
    /// Files in the first commit.
    pub committed: usize,
}

impl SetupReport {
    /// The protocol form.
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "root": self.root,
            "ignore_added": self.ignore_added,
            "attributes_added": self.attributes_added,
            "lfs": self.lfs,
            "commit": self.commit,
            "committed": self.committed,
        })
    }
}

/// Appends the `wanted` lines missing from `path` (compared trimmed, a trailing `/` ignored) and
/// answers them. The file is created when missing; its existing text is kept as is.
fn append_missing(path: &Path, header: &str, wanted: &[String]) -> Result<Vec<String>, VcsError> {
    let existing = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => {
            return Err(VcsError::new(
                "git_failed",
                format!("reading {}: {error}", path.display()),
            ));
        }
    };
    let norm = |line: &str| line.trim().trim_end_matches('/').to_string();
    let have: std::collections::BTreeSet<String> = existing.lines().map(norm).collect();
    let missing: Vec<String> = wanted
        .iter()
        .filter(|line| !have.contains(&norm(line)))
        .cloned()
        .collect();
    if missing.is_empty() {
        return Ok(missing);
    }
    let mut text = existing;
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    if !text.is_empty() {
        text.push('\n');
    }
    text.push_str(header);
    text.push('\n');
    for line in &missing {
        text.push_str(line);
        text.push('\n');
    }
    std::fs::write(path, text)
        .map_err(|error| VcsError::new("git_failed", format!("writing {}: {error}", path.display())))?;
    Ok(missing)
}

/// Whether `text` reads as git's "no identity" failure.
fn is_identity_failure(text: &str) -> bool {
    text.contains("tell me who you are")
        || text.contains("unable to auto-detect email")
        || text.contains("empty ident name")
}

/// Clears the read-only permission on `path` so rollback removal succeeds on read-only git object
/// files and directories.
#[cfg(unix)]
fn clear_readonly(path: &Path, meta: &std::fs::Metadata) {
    use std::os::unix::fs::PermissionsExt as _;
    let mode = meta.permissions().mode();
    if mode & 0o200 == 0 {
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode | 0o200));
    }
}

/// Clears the Windows read-only attribute on `path` so rollback removal succeeds after `git add`
/// writes read-only loose objects under `.git/objects`.
#[cfg(windows)]
fn clear_readonly(path: &Path, meta: &std::fs::Metadata) {
    if meta.permissions().readonly() {
        let mut perms = meta.permissions();
        // On Windows `set_readonly(false)` clears FILE_ATTRIBUTE_READONLY only (ADR-5959).
        #[expect(
            clippy::permissions_set_readonly_false,
            reason = "Windows only: clears FILE_ATTRIBUTE_READONLY, no Unix mode bits (ADR-5959)"
        )]
        perms.set_readonly(false);
        let _ = std::fs::set_permissions(path, perms);
    }
}

#[cfg(not(any(unix, windows)))]
fn clear_readonly(_path: &Path, _meta: &std::fs::Metadata) {}

/// Removes a directory tree without following symlinks and without touching anything outside `dir`.
fn remove_dir_tree_no_follow(dir: &Path) -> std::io::Result<()> {
    let dir_meta = std::fs::symlink_metadata(dir)?;
    clear_readonly(dir, &dir_meta);
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let meta = std::fs::symlink_metadata(&path)?;
        if meta.file_type().is_dir() {
            remove_dir_tree_no_follow(&path)?;
        } else {
            if !meta.file_type().is_symlink() {
                clear_readonly(&path, &meta);
            }
            if let Err(err) = std::fs::remove_file(&path) {
                // A Windows directory symlink cannot be removed with `remove_file`.
                if meta.file_type().is_symlink() {
                    std::fs::remove_dir(&path)?;
                } else {
                    return Err(err);
                }
            }
        }
    }
    std::fs::remove_dir(dir)
}

/// Removes a `.git` directory created by [`set_up`] without following symlinks or touching any
/// user files outside `git_dir`.
fn remove_git_dir(git_dir: &Path) -> std::io::Result<()> {
    let meta = match std::fs::symlink_metadata(git_dir) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    if !meta.file_type().is_dir() {
        return Err(std::io::Error::other(format!(
            "{} is not a directory",
            git_dir.display()
        )));
    }
    remove_dir_tree_no_follow(git_dir)
}

struct InitializedCommit {
    driver: GitDriver,
    ignore_added: Vec<String>,
    attributes_added: Vec<String>,
    lfs: bool,
    committed: usize,
}

fn init_and_commit(
    project: &Path,
    program: &GitProgram,
    identity: Option<&Identity>,
) -> Result<InitializedCommit, VcsError> {
    program.run(project, &["init", "-q"], None)?;
    if let Some(identity) = identity {
        program.run(
            project,
            &["config", "--local", "--", "user.name", identity.name.trim()],
            None,
        )?;
        program.run(
            project,
            &["config", "--local", "--", "user.email", identity.email.trim()],
            None,
        )?;
    }
    let ignore_added = append_missing(
        &project.join(".gitignore"),
        "# Build output and per-user editor state",
        &ignore_entries(),
    )?;
    let attributes: Vec<String> = LFS_EXTENSIONS.iter().map(|ext| attribute_line(ext)).collect();
    let attributes_added = append_missing(
        &project.join(".gitattributes"),
        "# Binary assets: stored with git LFS, lockable",
        &attributes,
    )?;
    // LFS is optional: without it the attributes still mark the files lockable and binary, and
    // the files are stored as ordinary blobs until LFS is installed.
    let lfs = program.run(project, &["lfs", "version"], None).is_ok()
        && program.run(project, &["lfs", "install", "--local"], None).is_ok();
    let driver = GitDriver::open(project, program.clone())?;
    program.run(driver.top(), &["add", "-A", "--", "."], None)?;
    let committed = String::from_utf8_lossy(&program.run(
        driver.top(),
        &["diff", "--cached", "--name-only", "-z"],
        None,
    )?)
    .split('\0')
    .filter(|name| !name.is_empty())
    .count();
    let mut message = FIRST_COMMIT_MESSAGE.to_string();
    message.push('\n');
    program.run(
        driver.top(),
        &["commit", "-q", "--allow-empty", "--cleanup=strip", "-F", "-"],
        Some(message.as_bytes()),
    )?;
    Ok(InitializedCommit {
        driver,
        ignore_added,
        attributes_added,
        lfs,
        committed,
    })
}

/// Sets up revision control in `project`: initializes a repository there, appends the missing
/// [`ignore_entries`] to `.gitignore` and the missing [`attribute_line`]s to `.gitattributes`,
/// enables git LFS for the repository when it is installed, stages everything that is not ignored
/// and makes the first commit. `identity`, when given, is written to the repository's own
/// configuration first.
///
/// # Errors
/// `no_project` (not a directory), `already_set_up` (the project is already in a git work tree or
/// already has a `.git` entry), `invalid_identity`, `no_identity` (git has no user name or email),
/// `git_not_found` or `git_failed`. When any step from initialization through the first commit
/// fails, the `.git` directory this call created is removed again without touching user files so
/// setup can be run once more; any `.gitignore` and `.gitattributes` lines already appended stay.
pub fn set_up(
    project: &Path,
    program: &GitProgram,
    identity: Option<&Identity>,
) -> Result<SetupReport, VcsError> {
    let _span = tracing::info_span!("vcs_setup").entered();
    match GitDriver::open(project, program.clone()) {
        Ok(driver) => {
            return Err(VcsError::new(
                "already_set_up",
                format!(
                    "the project is already in the git repository at {}",
                    driver.top().display()
                ),
            ));
        }
        Err(error) if error.code == "no_revision_control" => {}
        Err(error) => return Err(error),
    }
    let git_dir = project.join(".git");
    if git_dir.symlink_metadata().is_ok() {
        return Err(VcsError::new(
            "already_set_up",
            format!("the project already has a .git entry at {}", git_dir.display()),
        ));
    }
    if let Some(identity) = identity {
        let bad = |value: &str| value.trim().is_empty() || value.contains(['\n', '\r', '\0']);
        if bad(&identity.name) || bad(&identity.email) {
            return Err(VcsError::new(
                "invalid_identity",
                "the author name and email must both be one non-empty line",
            ));
        }
    }
    let initialized = match init_and_commit(project, program, identity) {
        Ok(initialized) => initialized,
        Err(error) => {
            // The `.git` entry did not exist before this call (checked above), so removing only
            // `project/.git` rolls back git/LFS initialization without touching user files.
            let removed = remove_git_dir(&git_dir);
            let mut error = if is_identity_failure(&error.message) {
                VcsError::new(
                    "no_identity",
                    "git has no author name and email: give them in the setup form (or set git's \
                     user.name and user.email) and set up again",
                )
            } else {
                error
            };
            if let Err(io) = removed {
                error.message = format!("{}; the new repository could not be removed: {io}", error.message);
            }
            return Err(error);
        }
    };
    let commit =
        String::from_utf8_lossy(&program.run(initialized.driver.top(), &["rev-parse", "HEAD"], None)?)
            .trim()
            .to_string();
    // The status call checks the repository answers as the panel will read it.
    initialized.driver.status()?;
    Ok(SetupReport {
        root: initialized.driver.top().display().to_string(),
        ignore_added: initialized.ignore_added,
        attributes_added: initialized.attributes_added,
        lfs: initialized.lfs,
        commit,
        committed: initialized.committed,
    })
}

#[cfg(test)]
mod unit {
    use super::*;

    #[test]
    fn attribute_lines_mark_lfs_and_lockable() {
        assert_eq!(
            attribute_line("png"),
            "*.png filter=lfs diff=lfs merge=lfs -text lockable"
        );
        assert!(
            LFS_EXTENSIONS
                .iter()
                .all(|ext| ext.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit()))
        );
    }

    #[test]
    fn append_missing_keeps_existing_lines() {
        let dir = regia_test_utils::TempDir::new("vcs-setup-append");
        let path = dir.join(".gitignore");
        std::fs::write(&path, "/target/\nnotes.txt").expect("write");
        let added = append_missing(&path, "# header", &ignore_entries()).expect("append");
        assert!(!added.contains(&"/target".to_string()), "{added:?}");
        assert!(added.contains(&"/build".to_string()), "{added:?}");
        let text = std::fs::read_to_string(&path).expect("read");
        assert!(text.starts_with("/target/\nnotes.txt\n\n# header\n"), "{text}");
        let again = append_missing(&path, "# header", &ignore_entries()).expect("append");
        assert!(again.is_empty(), "{again:?}");
    }

    #[test]
    fn remove_git_dir_clears_readonly_objects_and_keeps_siblings() {
        let dir = regia_test_utils::TempDir::new("vcs-setup-rm-readonly");
        let git_dir = dir.join(".git");
        let obj_dir = git_dir.join("objects/ab");
        std::fs::create_dir_all(&obj_dir).expect("mkdir");
        let object = obj_dir.join("cdef01");
        std::fs::write(&object, b"loose object").expect("write object");
        let mut perms = std::fs::metadata(&object).expect("meta").permissions();
        perms.set_readonly(true);
        std::fs::set_permissions(&object, perms).expect("set readonly");
        let user_file = dir.join("user.txt");
        std::fs::write(&user_file, b"keep").expect("write user");

        remove_git_dir(&git_dir).expect("remove .git with read-only object");
        assert!(!git_dir.exists());
        assert_eq!(std::fs::read_to_string(&user_file).expect("read user"), "keep");
    }

    #[cfg(unix)]
    #[test]
    fn remove_git_dir_refuses_symlink_target() {
        let dir = regia_test_utils::TempDir::new("vcs-setup-rm-symlink");
        let real = dir.join("user-data");
        std::fs::create_dir_all(&real).expect("mkdir");
        std::fs::write(real.join("keep.txt"), b"important").expect("write");
        let git_link = dir.join(".git");
        std::os::unix::fs::symlink(&real, &git_link).expect("symlink");

        assert!(remove_git_dir(&git_link).is_err());
        assert_eq!(
            std::fs::read_to_string(real.join("keep.txt")).expect("read"),
            "important"
        );
    }
}
