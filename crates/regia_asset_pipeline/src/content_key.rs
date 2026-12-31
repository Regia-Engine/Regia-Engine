// SPDX-License-Identifier: MPL-2.0
//! The project content key that seals a build profile's pak (`encrypt_content = true`,
//! ADR-13430, book `agents/content-encryption.md`).
//!
//! The key never lives in the project. It is found, in order:
//!
//! 1. `REGIA_CONTENT_KEY`: 64 hex digits (CI secrets).
//! 2. `REGIA_CONTENT_KEY_FILE`: the path of a key file.
//! 3. The per-user key file `<user config dir>/content-keys/<project id>.key`
//!    ([`user_key_path`]), written by [`generate_user_key`].
//!
//! A key file inside the project directory or a Git repository is refused (`content_encryption_key_in_project`), so it
//! cannot be committed or shipped. Nothing here prints or logs the key: errors and `Debug` output
//! name only the source and the key id ([`ContentKey::key_id_hex`]).

use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};

use regia_asset::pak_seal::ContentKey;
use regia_core::user_config::UserConfigError;
use zeroize::Zeroizing;

/// The environment variable holding the key as 64 hex digits.
pub const CONTENT_KEY_ENV: &str = "REGIA_CONTENT_KEY";

/// The environment variable naming a key file.
pub const CONTENT_KEY_FILE_ENV: &str = "REGIA_CONTENT_KEY_FILE";

/// The folder under the per-user configuration directory that holds one key file per project.
pub const USER_KEY_DIR: &str = "content-keys";

/// The first line of a key file written by [`generate_user_key`]. Lines starting with `#` are
/// skipped when a key file is read.
pub const KEY_FILE_HEADER: &str =
    "# Regia content key: keep it out of every repository, package and log (ADR-13430)";

/// Where a key came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeySource {
    /// [`CONTENT_KEY_ENV`].
    Env,
    /// The file named by [`CONTENT_KEY_FILE_ENV`].
    EnvFile(PathBuf),
    /// The per-user key file ([`user_key_path`]).
    UserFile(PathBuf),
}

impl KeySource {
    /// A stable label: `env`, `env_file` or `user_file`.
    #[must_use]
    pub fn label(&self) -> &'static str {
        match self {
            Self::Env => "env",
            Self::EnvFile(_) => "env_file",
            Self::UserFile(_) => "user_file",
        }
    }

    /// The key file, when the key came from one.
    #[must_use]
    pub fn path(&self) -> Option<&Path> {
        match self {
            Self::Env => None,
            Self::EnvFile(path) | Self::UserFile(path) => Some(path),
        }
    }
}

/// A key and where it came from. `Debug` shows the key id only.
#[derive(Debug, Clone)]
pub struct ResolvedKey {
    /// The key.
    pub key: ContentKey,
    /// Its source.
    pub source: KeySource,
}

/// Why no usable key was found. Every message starts with its code ([`Self::code`]) and none
/// contains key material.
#[derive(Debug, thiserror::Error)]
pub enum ContentKeyError {
    /// No source holds a key.
    #[error(
        "content_encryption_no_key: no content key: set {CONTENT_KEY_ENV} (64 hex digits) or \
         {CONTENT_KEY_FILE_ENV}, or create {user_file} (the editor's `editor.content_encryption` \
         `generate_key`)",
        user_file = .user_file.display()
    )]
    NoKey {
        /// The per-user key file that was looked for.
        user_file: PathBuf,
    },
    /// A source holds something that is not a key.
    #[error("content_encryption_bad_key: {origin}: {reason}")]
    BadKey {
        /// The source (`REGIA_CONTENT_KEY` or a file path).
        origin: String,
        /// What is wrong (never the text itself).
        reason: String,
    },
    /// The key file is inside the project directory or a Git repository.
    #[error(
        "content_encryption_key_in_project: the key file {path} is inside a project or repository directory \
         {project}; keep content keys outside every repository and package",
        path = .path.display(),
        project = .project.display()
    )]
    InProject {
        /// The key file.
        path: PathBuf,
        /// The project or repository directory containing the key file.
        project: PathBuf,
    },
    /// The key file could not be read or written.
    #[error("content_encryption_key_unreadable: {path}: {reason}", path = .path.display())]
    Unreadable {
        /// The key file.
        path: PathBuf,
        /// The OS error.
        reason: String,
    },
    /// [`generate_user_key`] found a key file already there; it is never replaced.
    #[error(
        "content_encryption_key_exists: {path} already holds a key; an existing key is never \
         replaced (paks sealed with it would no longer open)",
        path = .path.display()
    )]
    Exists {
        /// The key file.
        path: PathBuf,
    },
    /// Neither variable holds a key, and there is no per-user settings directory to look in or write to.
    #[error("{}: {}", .0.code(), .0)]
    ConfigDir(#[from] UserConfigError),
}

impl ContentKeyError {
    /// The machine-readable error code (lowercase ascii, `_`).
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::NoKey { .. } => "content_encryption_no_key",
            Self::BadKey { .. } => "content_encryption_bad_key",
            Self::InProject { .. } => "content_encryption_key_in_project",
            Self::Unreadable { .. } => "content_encryption_key_unreadable",
            Self::Exists { .. } => "content_encryption_key_exists",
            Self::ConfigDir(error) => error.code(),
        }
    }
}

/// The per-user key file of a project: `<config_dir>/content-keys/<project id>.key`. Characters
/// outside `[A-Za-z0-9._-]` in the id become `_`, and a leading `.` gets a `_` in front, so the
/// id cannot leave the folder.
#[must_use]
pub fn user_key_path(config_dir: &Path, project_id: &str) -> PathBuf {
    let mut name: String = project_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if name.is_empty() || name.starts_with('.') {
        name.insert(0, '_');
    }
    config_dir.join(USER_KEY_DIR).join(format!("{name}.key"))
}

/// Resolves the project's content key from the process environment and the per-user
/// configuration directory (`regia_core::user_config::resolve_user_config_dir`).
///
/// # Errors
///
/// [`ContentKeyError`]: no key, a malformed key, a key file inside `project_dir`, an unreadable key
/// file, or no per-user directory when neither variable holds a key.
pub fn resolve_content_key(project_dir: &Path, project_id: &str) -> Result<ResolvedKey, ContentKeyError> {
    resolve_content_key_in(
        |name| regia_core::brand::env_var_os(name),
        regia_core::user_config::resolve_user_config_dir(),
        project_dir,
        project_id,
    )
}

/// [`resolve_content_key`] over an explicit environment lookup and configuration directory.
///
/// # Errors
///
/// As [`resolve_content_key`].
pub fn resolve_content_key_with(
    env: impl Fn(&str) -> Option<OsString>,
    config_dir: &Path,
    project_dir: &Path,
    project_id: &str,
) -> Result<ResolvedKey, ContentKeyError> {
    resolve_content_key_in(env, Ok(config_dir.to_path_buf()), project_dir, project_id)
}

/// [`resolve_content_key_with`] over a directory that may have failed to resolve: the variables still
/// name a key then, and its error is the answer only when they do not.
///
/// # Errors
///
/// As [`resolve_content_key`].
pub fn resolve_content_key_in(
    env: impl Fn(&str) -> Option<OsString>,
    config_dir: Result<PathBuf, UserConfigError>,
    project_dir: &Path,
    project_id: &str,
) -> Result<ResolvedKey, ContentKeyError> {
    let env = |name: &str| env(name).filter(|v| !v.is_empty());
    if let Some(value) = env(CONTENT_KEY_ENV) {
        let text = Zeroizing::new(value.into_string().map_err(|_| ContentKeyError::BadKey {
            origin: CONTENT_KEY_ENV.to_owned(),
            reason: "the value is not valid UTF-8".to_owned(),
        })?);
        let key = ContentKey::from_hex(&text).map_err(|e| ContentKeyError::BadKey {
            origin: CONTENT_KEY_ENV.to_owned(),
            reason: e.to_string(),
        })?;
        return Ok(ResolvedKey {
            key,
            source: KeySource::Env,
        });
    }
    if let Some(path) = env(CONTENT_KEY_FILE_ENV) {
        let path = PathBuf::from(path);
        let key = read_key_file(&path, project_dir)?;
        return Ok(ResolvedKey {
            key,
            source: KeySource::EnvFile(path),
        });
    }
    let path = user_key_path(&config_dir?, project_id);
    if !path.exists() {
        return Err(ContentKeyError::NoKey { user_file: path });
    }
    let key = read_key_file(&path, project_dir)?;
    Ok(ResolvedKey {
        key,
        source: KeySource::UserFile(path),
    })
}

/// Reads a key file: one line of 64 hex digits; blank lines and lines starting with `#` are
/// skipped.
///
/// # Errors
///
/// [`ContentKeyError::InProject`], [`ContentKeyError::Unreadable`] or
/// [`ContentKeyError::BadKey`].
pub fn read_key_file(path: &Path, project_dir: &Path) -> Result<ContentKey, ContentKeyError> {
    refuse_inside_project(path, project_dir)?;
    let text = Zeroizing::new(regia_core::regular_file::read_to_string(path).map_err(|e| {
        ContentKeyError::Unreadable {
            path: path.to_path_buf(),
            reason: e.to_string(),
        }
    })?);
    let mut lines = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'));
    let bad = |reason: &str| ContentKeyError::BadKey {
        origin: path.display().to_string(),
        reason: reason.to_owned(),
    };
    let Some(line) = lines.next() else {
        return Err(bad("the file holds no key line"));
    };
    if lines.next().is_some() {
        return Err(bad("the file holds more than one key line"));
    }
    ContentKey::from_hex(line).map_err(|e| bad(&e.to_string()))
}

/// Writes a new random key to the per-user key file of `project_id`, readable only by its owner
/// (`regia_net::private_file::create_private`). An existing file is never replaced.
///
/// # Errors
///
/// [`ContentKeyError::InProject`] when the configuration directory is inside the project,
/// [`ContentKeyError::Exists`], or [`ContentKeyError::Unreadable`] for a write failure or a
/// failed system random source.
pub fn generate_user_key(
    config_dir: &Path,
    project_dir: &Path,
    project_id: &str,
) -> Result<ResolvedKey, ContentKeyError> {
    use std::io::Write as _;
    generate_user_key_with_writer(config_dir, project_dir, project_id, |file, bytes| {
        file.write_all(bytes).and_then(|()| file.sync_all())
    })
}

fn generate_user_key_with_writer(
    config_dir: &Path,
    project_dir: &Path,
    project_id: &str,
    write_key: impl FnOnce(&mut std::fs::File, &[u8]) -> std::io::Result<()>,
) -> Result<ResolvedKey, ContentKeyError> {
    let path = user_key_path(config_dir, project_id);
    refuse_inside_project(&path, project_dir)?;
    let unwritable = |reason: String| ContentKeyError::Unreadable {
        path: path.clone(),
        reason,
    };
    if path.exists() {
        return Err(ContentKeyError::Exists { path });
    }
    let mut bytes = Zeroizing::new([0u8; 32]);
    getrandom::fill(bytes.as_mut_slice())
        .map_err(|e| unwritable(format!("the system random source failed: {e}")))?;
    let key = ContentKey::from_bytes(*bytes);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| unwritable(e.to_string()))?;
    }
    let mut file = regia_net::private_file::create_private(&path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::AlreadyExists {
            ContentKeyError::Exists { path: path.clone() }
        } else {
            unwritable(e.to_string())
        }
    })?;
    let text = Zeroizing::new(format!("{KEY_FILE_HEADER}\n{}\n", key.reveal_hex().as_str()));
    if let Err(e) = write_key(&mut file, text.as_bytes()) {
        drop(file);
        let _ = std::fs::remove_file(&path);
        return Err(unwritable(e.to_string()));
    }
    Ok(ResolvedKey {
        key,
        source: KeySource::UserFile(path),
    })
}

/// Refuses a key file inside `project_dir` or a Git repository (symlinks resolved through every
/// existing ancestor).
///
/// # Errors
///
/// [`ContentKeyError::InProject`], or [`ContentKeyError::Unreadable`] when a path cannot be
/// resolved.
pub fn refuse_inside_project(path: &Path, project_dir: &Path) -> Result<(), ContentKeyError> {
    let unresolved = |p: &Path, reason: String| ContentKeyError::Unreadable {
        path: p.to_path_buf(),
        reason,
    };
    let project = resolve(project_dir).map_err(|r| unresolved(project_dir, r))?;
    let key = resolve(path).map_err(|r| unresolved(path, r))?;
    if key.starts_with(&project) {
        return Err(ContentKeyError::InProject { path: key, project });
    }
    for ancestor in key.ancestors().skip(1) {
        let marker = ancestor.join(".git");
        if marker
            .try_exists()
            .map_err(|e| unresolved(&marker, e.to_string()))?
        {
            return Err(ContentKeyError::InProject {
                path: key.clone(),
                project: ancestor.to_path_buf(),
            });
        }
    }
    Ok(())
}

/// `path` made absolute with its deepest existing ancestor canonicalized and the rest appended;
/// `..` below a missing directory is refused rather than guessed.
fn resolve(path: &Path) -> Result<PathBuf, String> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|e| format!("current directory: {e}"))?
            .join(path)
    };
    let mut existing = absolute.as_path();
    let mut rest = Vec::new();
    loop {
        if let Ok(real) = existing.canonicalize() {
            let mut out = real;
            for part in rest.iter().rev() {
                out.push(part);
            }
            return Ok(out);
        }
        if existing.components().next_back() == Some(Component::ParentDir) {
            return Err("`..` below a missing directory".to_owned());
        }
        let Some(name) = existing.file_name() else {
            return Err("no existing ancestor directory".to_owned());
        };
        rest.push(name.to_owned());
        existing = existing
            .parent()
            .ok_or_else(|| "no existing ancestor directory".to_owned())?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    const HEX: &str = "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f";

    fn env_of(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<OsString> + use<> {
        let map: HashMap<String, OsString> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), OsString::from(*v)))
            .collect();
        move |k: &str| map.get(k).cloned()
    }

    fn dirs(tag: &str) -> (PathBuf, PathBuf) {
        let root = regia_test_utils::unique_temp_dir(tag);
        let project = root.join("project");
        let config = root.join("config");
        std::fs::create_dir_all(&project).expect("project dir");
        std::fs::create_dir_all(&config).expect("config dir");
        (project, config)
    }

    #[test]
    fn env_key_wins_then_env_file_then_user_file() {
        let (project, config) = dirs("content_key_order");
        let user = generate_user_key(&config, &project, "com.example.game").expect("generate");
        let file = config.join("ci.key");
        std::fs::write(&file, format!("# comment\n\n{HEX}\n")).expect("write");
        let file_str = file.to_string_lossy().into_owned();

        let from_env = resolve_content_key_with(
            env_of(&[(CONTENT_KEY_ENV, HEX), (CONTENT_KEY_FILE_ENV, &file_str)]),
            &config,
            &project,
            "com.example.game",
        )
        .expect("env");
        assert_eq!(from_env.source, KeySource::Env);
        assert_eq!(from_env.key, ContentKey::from_hex(HEX).expect("hex"));

        let from_file = resolve_content_key_with(
            env_of(&[(CONTENT_KEY_FILE_ENV, &file_str)]),
            &config,
            &project,
            "com.example.game",
        )
        .expect("file");
        assert_eq!(from_file.source, KeySource::EnvFile(file.clone()));
        assert_eq!(from_file.key, from_env.key);

        let from_user =
            resolve_content_key_with(env_of(&[]), &config, &project, "com.example.game").expect("user");
        assert_eq!(from_user.source.label(), "user_file");
        assert_eq!(from_user.key, user.key);
        assert_ne!(from_user.key, from_env.key, "a generated key is random");
    }

    #[test]
    fn no_key_names_the_user_file() {
        let (project, config) = dirs("content_key_none");
        let err =
            resolve_content_key_with(env_of(&[]), &config, &project, "com.example.game").expect_err("no key");
        assert_eq!(err.code(), "content_encryption_no_key");
        assert!(err.to_string().contains("com.example.game.key"), "{err}");
    }

    #[test]
    fn a_key_file_inside_the_project_is_refused() {
        let (project, config) = dirs("content_key_in_project");
        let inside = project.join("secrets").join("content.key");
        std::fs::create_dir_all(inside.parent().expect("parent")).expect("dir");
        std::fs::write(&inside, HEX).expect("write");
        let err = resolve_content_key_with(
            env_of(&[(CONTENT_KEY_FILE_ENV, &inside.to_string_lossy())]),
            &config,
            &project,
            "id",
        )
        .expect_err("refused");
        assert_eq!(err.code(), "content_encryption_key_in_project");

        // A per-user configuration directory pointed inside the project is refused too, and
        // nothing is written there.
        let err = generate_user_key(&project.join("cfg"), &project, "id").expect_err("refused");
        assert_eq!(err.code(), "content_encryption_key_in_project");
        assert!(!project.join("cfg").exists());
    }

    #[test]
    fn key_files_in_a_repository_outside_the_project_are_refused() {
        let (project, config) = dirs("content_key_repository");
        let repository = project.parent().expect("fixture root");
        std::fs::create_dir(repository.join(".git")).expect("repository marker");
        let sibling = config.join("committable.key");
        std::fs::write(&sibling, HEX).expect("key file");
        let err = read_key_file(&sibling, &project).expect_err("repository key is committable");
        assert_eq!(err.code(), "content_encryption_key_in_project");
    }

    #[cfg(unix)]
    #[test]
    fn key_files_cannot_enter_the_project_through_symlinks() {
        let (project, config) = dirs("content_key_symlink");
        let inside = project.join("secret.key");
        std::fs::write(&inside, HEX).expect("key file");
        let alias = config.join("outside.key");
        std::os::unix::fs::symlink(&inside, &alias).expect("symlink");
        assert_eq!(
            read_key_file(&alias, &project)
                .expect_err("inside project")
                .code(),
            "content_encryption_key_in_project"
        );
        let alias_dir = config.join("project_alias");
        std::os::unix::fs::symlink(&project, &alias_dir).expect("directory symlink");
        let err = generate_user_key(&alias_dir.join("missing"), &project, "id")
            .expect_err("missing descendants still resolve inside project");
        assert_eq!(err.code(), "content_encryption_key_in_project");
        assert!(!project.join("missing").exists());
    }

    #[test]
    fn bad_keys_never_echo_their_text() {
        let (project, config) = dirs("content_key_bad");
        let secretish = "zz".repeat(32);
        let err = resolve_content_key_with(env_of(&[(CONTENT_KEY_ENV, &secretish)]), &config, &project, "id")
            .expect_err("bad");
        assert_eq!(err.code(), "content_encryption_bad_key");
        assert!(!err.to_string().contains(&secretish), "{err}");

        let two = config.join("two.key");
        std::fs::write(&two, format!("{HEX}\n{HEX}\n")).expect("write");
        let err = read_key_file(&two, &project).expect_err("two lines");
        assert_eq!(err.code(), "content_encryption_bad_key");
        assert!(!err.to_string().contains(HEX), "{err}");

        let missing = config.join("missing.key");
        let err = read_key_file(&missing, &project).expect_err("missing");
        assert_eq!(err.code(), "content_encryption_key_unreadable");
    }

    #[test]
    fn generated_key_is_private_and_never_replaced() {
        let (project, config) = dirs("content_key_generate");
        let first = generate_user_key(&config, &project, "com.example.game").expect("generate");
        let path = first.source.path().expect("path").to_path_buf();
        assert_eq!(path, user_key_path(&config, "com.example.game"));
        let text = std::fs::read_to_string(&path).expect("read");
        assert!(text.starts_with(KEY_FILE_HEADER));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&path).expect("meta").permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "only the owner reads the key");
        }
        let err = generate_user_key(&config, &project, "com.example.game").expect_err("exists");
        assert_eq!(err.code(), "content_encryption_key_exists");
        assert_eq!(std::fs::read_to_string(&path).expect("read"), text, "unchanged");
        let debug = format!("{first:?}");
        assert!(!debug.contains(text.lines().nth(1).expect("key line")), "{debug}");
    }

    #[test]
    fn project_ids_stay_inside_the_key_folder() {
        let config = Path::new("/cfg");
        assert_eq!(
            user_key_path(config, "com.example.game"),
            Path::new("/cfg/content-keys/com.example.game.key")
        );
        assert_eq!(
            user_key_path(config, "../../etc/x"),
            Path::new("/cfg/content-keys/_.._.._etc_x.key")
        );
        assert_eq!(user_key_path(config, ""), Path::new("/cfg/content-keys/_.key"));
    }

    #[test]
    fn generate_user_key_removes_partial_file_on_write_failure() {
        use std::io::Write as _;
        let (project, config) = dirs("content_key_partial_cleanup");
        let path = user_key_path(&config, "com.example.partial");
        let err = generate_user_key_with_writer(&config, &project, "com.example.partial", |file, _| {
            let _ = file.write_all(b"# partial");
            Err(std::io::Error::other("injected write failure"))
        })
        .expect_err("write failure must error");
        assert_eq!(err.code(), "content_encryption_key_unreadable");
        assert!(
            !path.exists(),
            "failed key generation must remove partial key file at {}",
            path.display()
        );
        // Retry must succeed rather than failing with content_encryption_key_exists.
        let retry = generate_user_key(&config, &project, "com.example.partial")
            .expect("retry after cleanup must succeed");
        assert_eq!(retry.source.path(), Some(path.as_path()));
    }
}
