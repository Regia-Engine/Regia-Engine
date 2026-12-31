// SPDX-License-Identifier: MPL-2.0
//! Install, update and uninstall of out-of-process add-ons (ADR-15361).
//!
//! A package is a directory with `regia-plugin.toml`. Install runs the extension check first,
//! copies the tree into `<user dir>/extensions/<id>/`, and records the id, version, publisher
//! and package hash in `<user dir>/installed-addons.toml`. The hash and publisher are a record
//! only: this module does not check a signature. Update warns when either value changes and
//! still installs. Every path takes an explicit user directory so a test never touches the
//! real home directory.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use super::discover::{self, MANIFEST_FILE};
use super::manifest::{ExtensionManifest, ManifestError};
use super::project::ExtensionsConfig;
use super::registry::{DEFAULT_RESERVED_IDS, engine_version, host_platform};
use super::resolver::{ResolveInput, Severity, resolve};

/// The installed-add-ons record, under the user directory.
pub const RECORD_FILE: &str = "installed-addons.toml";

/// The record format this build reads and writes.
pub const RECORD_FORMAT: u32 = 1;

/// The folder under the user directory that holds installed packages.
pub const EXTENSIONS_DIR: &str = "extensions";

/// One row of the installed-add-ons record.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InstalledAddon {
    /// Extension id.
    pub id: String,
    /// Package version, as text.
    pub version: String,
    /// Publisher text. Empty when the manifest names none.
    #[serde(default)]
    pub publisher: String,
    /// BLAKE3 of the package files (see [`package_hash`]).
    pub package_hash: String,
}

/// What a successful install or update did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallReport {
    /// Extension id.
    pub id: String,
    /// Package version.
    pub version: String,
    /// Publisher text.
    pub publisher: String,
    /// Package hash that was recorded.
    pub package_hash: String,
    /// The installed directory.
    pub path: PathBuf,
    /// Publisher or hash changes from the previous record. Empty on a first install.
    pub warnings: Vec<String>,
}

/// Why an install, update or uninstall stopped.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AddonError {
    /// The package or the record is not valid.
    #[error("{0}")]
    Invalid(String),
    /// A path leaves the package or is a symlink.
    #[error("{0}")]
    PathEscape(String),
    /// A format is newer than this build reads.
    #[error("{0}")]
    TooNew(String),
    /// Install found the id already recorded, or the destination directory already exists.
    #[error("{0}")]
    AlreadyInstalled(String),
    /// Uninstall or update did not find the id in the record.
    #[error("{0}")]
    NotInstalled(String),
    /// Update's package id is not the id that was asked for.
    #[error("{0}")]
    IdMismatch(String),
    /// A file could not be read or written.
    #[error("{0}")]
    Io(String),
    /// The extension check reported an error.
    #[error("{0}")]
    CheckFailed(String),
}

impl AddonError {
    /// The lowercase protocol code.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::Invalid(_) => "manifest_invalid",
            Self::PathEscape(_) => "path_escape",
            Self::TooNew(_) => "manifest_too_new",
            Self::AlreadyInstalled(_) => "addon_already_installed",
            Self::NotInstalled(_) => "addon_not_installed",
            Self::IdMismatch(_) => "addon_id_mismatch",
            Self::Io(_) => "io_failed",
            Self::CheckFailed(_) => "addon_check_failed",
        }
    }

    /// The sentence without the protocol code.
    #[must_use]
    pub fn detail(&self) -> &str {
        match self {
            Self::Invalid(detail)
            | Self::PathEscape(detail)
            | Self::TooNew(detail)
            | Self::AlreadyInstalled(detail)
            | Self::NotInstalled(detail)
            | Self::IdMismatch(detail)
            | Self::Io(detail)
            | Self::CheckFailed(detail) => detail,
        }
    }
}

/// Whether a resolver error blocks install. An engine window outside this build, and a stale
/// generated-link warning, do not: the add-on is recorded and launch refuses it later.
#[must_use]
pub fn install_blocks(code: &str) -> bool {
    !matches!(code, "engine_incompatible" | "linked_not_enabled")
}

/// The user directory add-ons install into when the caller does not pass one.
#[must_use]
pub fn default_user_dir() -> Option<PathBuf> {
    regia_platform::paths::user_dir()
}

/// The rows of `user_dir`'s record. A missing file is an empty record. A present file that
/// does not parse is an error and is left untouched.
///
/// # Errors
///
/// [`AddonError::Io`] when the file cannot be read, [`AddonError::Invalid`] or
/// [`AddonError::TooNew`] when the text is not a record this build reads.
pub fn read_record(user_dir: &Path) -> Result<Vec<InstalledAddon>, AddonError> {
    let path = user_dir.join(RECORD_FILE);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(io_err(error)),
    };
    if text.trim().is_empty() {
        return Err(AddonError::Invalid(format!("{} is empty", path.display())));
    }
    parse_record(&text).map_err(|error| match error {
        AddonError::Invalid(detail) => AddonError::Invalid(format!("{}: {detail}", path.display())),
        other => other,
    })
}

/// The rows of a record's text.
fn parse_record(text: &str) -> Result<Vec<InstalledAddon>, AddonError> {
    let file: RecordFile = toml::from_str(text).map_err(|error| AddonError::Invalid(error.to_string()))?;
    if file.format > RECORD_FORMAT {
        return Err(AddonError::TooNew(format!(
            "installed-add-ons format {} is newer than this build reads ({RECORD_FORMAT})",
            file.format
        )));
    }
    if file.format != RECORD_FORMAT {
        return Err(AddonError::Invalid(format!(
            "installed-add-ons format {} is not {RECORD_FORMAT}",
            file.format
        )));
    }
    Ok(file.addon)
}

/// BLAKE3 over the regular files under `root`, in sorted relative-path order.
///
/// Each file contributes its `/`-separated relative path, a NUL, the byte length as a
/// little-endian `u64`, then the bytes. A directory and an archive of the same files therefore
/// hash the same. A symlink is refused and is not followed.
///
/// # Errors
///
/// [`AddonError::PathEscape`] for a symlink or a non-file, [`AddonError::Io`] when a file
/// cannot be read.
pub fn package_hash(root: &Path) -> Result<String, AddonError> {
    let mut files = Vec::new();
    collect_files(root, root, &mut files)?;
    files.sort_by_key(|file| file.rel.clone());
    let mut hasher = blake3::Hasher::new();
    for file in &files {
        let bytes = std::fs::read(&file.abs).map_err(io_err)?;
        let len = u64::try_from(bytes.len())
            .map_err(|_| AddonError::Io(format!("{} is too large to hash", file.abs.display())))?;
        hasher.update(file.rel.as_bytes());
        hasher.update(b"\0");
        hasher.update(&len.to_le_bytes());
        hasher.update(&bytes);
    }
    Ok(hasher.finalize().to_hex().to_string())
}

/// Parses `dir`, checks `[[editor_tool]]` files exist, and runs the extension resolver against
/// a scratch project that enables the package. `engine_incompatible` does not fail the check.
///
/// # Errors
///
/// The manifest error, a missing editor-tool file, or a blocking resolver diagnostic.
pub fn check_package(dir: &Path) -> Result<ExtensionManifest, AddonError> {
    let manifest = load_manifest(dir)?;
    for relative in &manifest.editor_tools {
        let path = dir.join(relative);
        match std::fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(AddonError::PathEscape(format!(
                    "editor_tool `{relative}` is a symlink"
                )));
            }
            Ok(meta) if meta.is_file() => {}
            Ok(_) => {
                return Err(AddonError::Invalid(format!(
                    "editor_tool `{relative}` is not a file"
                )));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(AddonError::Invalid(format!(
                    "editor_tool `{relative}` is missing"
                )));
            }
            Err(error) => return Err(io_err(error)),
        }
    }
    if let Some(message) = layer_violation(&manifest, dir) {
        return Err(AddonError::CheckFailed(message));
    }
    let scratch = Scratch::new("addon-check")?;
    let ext_dir = scratch.0.join(EXTENSIONS_DIR).join(&manifest.id);
    copy_tree(dir, &ext_dir)?;
    let mut config = ExtensionsConfig::default();
    config.enabled.push(manifest.id.clone());
    let project_text = config
        .to_project_toml()
        .map_err(|error| AddonError::Invalid(error.0))?;
    std::fs::write(scratch.0.join("Regia.toml"), project_text).map_err(io_err)?;
    let discovery = discover::discover(&[scratch.0.join(EXTENSIONS_DIR)]);
    let (enabled, disabled) = config.effective_lists(host_platform());
    let grants = config.grant_map();
    let engine = engine_version();
    let reserved: Vec<String> = DEFAULT_RESERVED_IDS.iter().map(|id| (*id).to_owned()).collect();
    let resolved = resolve(&ResolveInput {
        discovered: &discovery.manifests,
        enabled: &enabled,
        disabled: &disabled,
        grants: &grants,
        engine_version: &engine,
        platform: host_platform(),
        profile: "dev",
        dynamic_code: !cfg!(target_os = "android"),
        reserved_ids: &reserved,
    });
    let mut problems = Vec::new();
    for diagnostic in discovery.diagnostics.iter().chain(resolved.diagnostics.iter()) {
        if diagnostic.severity == Severity::Error && install_blocks(diagnostic.code) {
            problems.push(format!("{}: {}", diagnostic.code, diagnostic.message));
        }
    }
    if !problems.is_empty() {
        return Err(AddonError::CheckFailed(problems.join("; ")));
    }
    Ok(manifest)
}

/// Checks `package_dir`, copies it to `<user_dir>/extensions/<id>/` and appends a record row.
/// An id that is already recorded, or a destination directory that already exists, is refused
/// so a manual copy is not overwritten.
///
/// # Errors
///
/// The check error, [`AddonError::AlreadyInstalled`], or a copy or record write that failed
/// (the destination is removed again when the record cannot be written).
pub fn install(user_dir: &Path, package_dir: &Path) -> Result<InstallReport, AddonError> {
    let manifest = check_package(package_dir)?;
    let dest = user_dir.join(EXTENSIONS_DIR).join(&manifest.id);
    if dest.exists() {
        return Err(AddonError::AlreadyInstalled(format!(
            "`{}` already has a directory at {}",
            manifest.id,
            dest.display()
        )));
    }
    let mut rows = read_record(user_dir)?;
    if rows.iter().any(|row| row.id == manifest.id) {
        return Err(AddonError::AlreadyInstalled(format!(
            "`{}` is already installed",
            manifest.id
        )));
    }
    let package_hash = package_hash(package_dir)?;
    place_tree(package_dir, &dest)?;
    rows.push(row_of(&manifest, &package_hash));
    if let Err(error) = write_record(user_dir, &rows) {
        let _ = std::fs::remove_dir_all(&dest);
        return Err(error);
    }
    Ok(report_of(&manifest, &package_hash, dest, Vec::new()))
}

/// Removes `id` from the record and deletes its directory. A missing id is an error and
/// nothing is deleted.
///
/// # Errors
///
/// [`AddonError::NotInstalled`] or a record that cannot be read or written. A failed record
/// write puts the directory back.
pub fn uninstall(user_dir: &Path, id: &str) -> Result<(), AddonError> {
    let mut rows = read_record(user_dir)?;
    let Some(pos) = rows.iter().position(|row| row.id == id) else {
        return Err(AddonError::NotInstalled(format!("`{id}` is not installed")));
    };
    rows.remove(pos);
    let dest = user_dir.join(EXTENSIONS_DIR).join(id);
    let backup = if symlink_exists(&dest)? {
        let backup = dest.with_file_name(staging_name(id, "removing"));
        std::fs::rename(&dest, &backup).map_err(io_err)?;
        Some(backup)
    } else {
        None
    };
    if let Err(error) = write_record(user_dir, &rows) {
        if let Some(backup) = backup {
            let _ = std::fs::rename(&backup, &dest);
        }
        return Err(error);
    }
    if let Some(backup) = backup {
        let _ = std::fs::remove_dir_all(backup);
    }
    Ok(())
}

/// Replaces the recorded package `id` with `package_dir`. The package's own id must equal `id`.
/// A publisher change and a hash change are warnings; the update still completes.
///
/// # Errors
///
/// [`AddonError::NotInstalled`], [`AddonError::IdMismatch`], the check error, or a copy or
/// record write that failed (the previous tree is put back when the record cannot be written).
pub fn update(user_dir: &Path, id: &str, package_dir: &Path) -> Result<InstallReport, AddonError> {
    let manifest = check_package(package_dir)?;
    if manifest.id != id {
        return Err(AddonError::IdMismatch(format!(
            "package id is `{}`, not `{id}`",
            manifest.id
        )));
    }
    let mut rows = read_record(user_dir)?;
    let Some(pos) = rows.iter().position(|row| row.id == id) else {
        return Err(AddonError::NotInstalled(format!("`{id}` is not installed")));
    };
    let previous = rows[pos].clone();
    let package_hash = package_hash(package_dir)?;
    let mut warnings = Vec::new();
    if previous.publisher != manifest.publisher {
        warnings.push(format!(
            "publisher changed from `{}` to `{}`",
            previous.publisher, manifest.publisher
        ));
    }
    if previous.package_hash != package_hash {
        warnings.push(format!(
            "package hash changed from `{}` to `{}`",
            previous.package_hash, package_hash
        ));
    }
    let dest = user_dir.join(EXTENSIONS_DIR).join(id);
    let backup = swap_tree(package_dir, &dest)?;
    rows[pos] = row_of(&manifest, &package_hash);
    if let Err(error) = write_record(user_dir, &rows) {
        restore_tree(&dest, backup.as_deref());
        return Err(error);
    }
    if let Some(backup) = backup {
        let _ = std::fs::remove_dir_all(backup);
    }
    Ok(report_of(&manifest, &package_hash, dest, warnings))
}

fn row_of(manifest: &ExtensionManifest, package_hash: &str) -> InstalledAddon {
    InstalledAddon {
        id: manifest.id.clone(),
        version: manifest.version.to_string(),
        publisher: manifest.publisher.clone(),
        package_hash: package_hash.to_owned(),
    }
}

fn report_of(
    manifest: &ExtensionManifest,
    package_hash: &str,
    path: PathBuf,
    warnings: Vec<String>,
) -> InstallReport {
    InstallReport {
        id: manifest.id.clone(),
        version: manifest.version.to_string(),
        publisher: manifest.publisher.clone(),
        package_hash: package_hash.to_owned(),
        path,
        warnings,
    }
}

fn load_manifest(dir: &Path) -> Result<ExtensionManifest, AddonError> {
    let path = dir.join(MANIFEST_FILE);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(AddonError::Invalid(format!(
                "{} is missing {}",
                dir.display(),
                MANIFEST_FILE
            )));
        }
        Err(error) => return Err(io_err(error)),
    };
    ExtensionManifest::parse(&text).map_err(manifest_err)
}

fn manifest_err(error: ManifestError) -> AddonError {
    match error {
        ManifestError::TooNew { found } => {
            AddonError::TooNew(format!("format_version {found} is newer than this build reads"))
        }
        ManifestError::PathEscape { field, path } => {
            AddonError::PathEscape(format!("{field}: `{path}` leaves the package"))
        }
        ManifestError::Invalid(message) => AddonError::Invalid(message),
    }
}

fn layer_violation(manifest: &ExtensionManifest, dir: &Path) -> Option<String> {
    for entry in &manifest.code {
        let runtime = entry
            .audience
            .iter()
            .any(|audience| audience == "game" || audience == "server");
        if !runtime {
            continue;
        }
        let Some(name) = entry.crate_name.as_deref() else {
            continue;
        };
        let cargo_dir = [dir.to_path_buf(), dir.join(name)]
            .into_iter()
            .find(|candidate| candidate.join("Cargo.toml").is_file());
        let Some(cargo_dir) = cargo_dir else {
            continue;
        };
        let Ok(text) = std::fs::read_to_string(cargo_dir.join("Cargo.toml")) else {
            continue;
        };
        let Ok(table) = text.parse::<toml::Table>() else {
            continue;
        };
        let dependencies = table.get("dependencies").and_then(toml::Value::as_table);
        for forbidden in ["regia_editor", "regia_asset_pipeline"] {
            if dependencies.is_some_and(|deps| deps.contains_key(forbidden)) {
                return Some(format!(
                    "layer_violation: crate `{name}` has a game or server audience and depends on {forbidden}"
                ));
            }
        }
    }
    None
}

struct ListedFile {
    rel: String,
    abs: PathBuf,
}

fn collect_files(root: &Path, dir: &Path, out: &mut Vec<ListedFile>) -> Result<(), AddonError> {
    let entries = std::fs::read_dir(dir).map_err(io_err)?;
    for entry in entries {
        let entry = entry.map_err(io_err)?;
        let path = entry.path();
        let meta = std::fs::symlink_metadata(&path).map_err(io_err)?;
        if meta.file_type().is_symlink() {
            return Err(AddonError::PathEscape(format!("{} is a symlink", path.display())));
        }
        if meta.is_dir() {
            collect_files(root, &path, out)?;
        } else if meta.is_file() {
            let rel = path.strip_prefix(root).map_err(|_| {
                AddonError::PathEscape(format!("{} is outside {}", path.display(), root.display()))
            })?;
            let rel = rel
                .components()
                .map(|component| component.as_os_str().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("/");
            out.push(ListedFile { rel, abs: path });
        } else {
            return Err(AddonError::PathEscape(format!(
                "{} is not a regular file",
                path.display()
            )));
        }
    }
    Ok(())
}

fn copy_tree(src: &Path, dest: &Path) -> Result<(), AddonError> {
    let meta = std::fs::symlink_metadata(src).map_err(io_err)?;
    if meta.file_type().is_symlink() {
        return Err(AddonError::PathEscape(format!("{} is a symlink", src.display())));
    }
    if meta.is_dir() {
        std::fs::create_dir_all(dest).map_err(io_err)?;
        let mut names = Vec::new();
        for entry in std::fs::read_dir(src).map_err(io_err)? {
            names.push(entry.map_err(io_err)?.file_name());
        }
        names.sort();
        for name in names {
            copy_tree(&src.join(&name), &dest.join(&name))?;
        }
        Ok(())
    } else if meta.is_file() {
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent).map_err(io_err)?;
        }
        std::fs::copy(src, dest).map(|_| ()).map_err(io_err)
    } else {
        Err(AddonError::PathEscape(format!(
            "{} is not a regular file",
            src.display()
        )))
    }
}

fn place_tree(src: &Path, dest: &Path) -> Result<(), AddonError> {
    let parent = dest
        .parent()
        .ok_or_else(|| AddonError::Io(format!("{} has no parent", dest.display())))?;
    std::fs::create_dir_all(parent).map_err(io_err)?;
    let name = dest.file_name().and_then(|n| n.to_str()).unwrap_or("addon");
    let staging = parent.join(staging_name(name, "installing"));
    if staging.exists() {
        std::fs::remove_dir_all(&staging).map_err(io_err)?;
    }
    if let Err(error) = copy_tree(src, &staging) {
        let _ = std::fs::remove_dir_all(&staging);
        return Err(error);
    }
    if let Err(error) = std::fs::rename(&staging, dest) {
        let _ = std::fs::remove_dir_all(&staging);
        return Err(io_err(error));
    }
    Ok(())
}

/// Copies `src` onto `dest`. Returns the previous tree's path when `dest` existed.
fn swap_tree(src: &Path, dest: &Path) -> Result<Option<PathBuf>, AddonError> {
    let parent = dest
        .parent()
        .ok_or_else(|| AddonError::Io(format!("{} has no parent", dest.display())))?;
    std::fs::create_dir_all(parent).map_err(io_err)?;
    let name = dest.file_name().and_then(|n| n.to_str()).unwrap_or("addon");
    let staging = parent.join(staging_name(name, "installing"));
    let backup = parent.join(staging_name(name, "backup"));
    if staging.exists() {
        std::fs::remove_dir_all(&staging).map_err(io_err)?;
    }
    if let Err(error) = copy_tree(src, &staging) {
        let _ = std::fs::remove_dir_all(&staging);
        return Err(error);
    }
    let had_dest = symlink_exists(dest)?;
    if had_dest && let Err(error) = std::fs::rename(dest, &backup) {
        let _ = std::fs::remove_dir_all(&staging);
        return Err(io_err(error));
    }
    if let Err(error) = std::fs::rename(&staging, dest) {
        if had_dest {
            let _ = std::fs::rename(&backup, dest);
        }
        let _ = std::fs::remove_dir_all(&staging);
        return Err(io_err(error));
    }
    Ok(had_dest.then_some(backup))
}

fn restore_tree(dest: &Path, backup: Option<&Path>) {
    let _ = std::fs::remove_dir_all(dest);
    if let Some(backup) = backup {
        let _ = std::fs::rename(backup, dest);
    }
}

fn symlink_exists(path: &Path) -> Result<bool, AddonError> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(io_err(error)),
    }
}

fn write_record(user_dir: &Path, rows: &[InstalledAddon]) -> Result<(), AddonError> {
    std::fs::create_dir_all(user_dir).map_err(io_err)?;
    let path = user_dir.join(RECORD_FILE);
    let file = RecordFile {
        format: RECORD_FORMAT,
        addon: rows.to_vec(),
    };
    let text = toml::to_string(&file).map_err(|error| AddonError::Io(error.to_string()))?;
    let tmp = user_dir.join(staging_name(RECORD_FILE, "tmp"));
    std::fs::write(&tmp, text).map_err(io_err)?;
    if let Err(error) = std::fs::rename(&tmp, &path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(io_err(error));
    }
    Ok(())
}

fn staging_name(name: &str, kind: &str) -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    format!(".{name}.{kind}-{}-{n}", std::process::id())
}

fn io_err(error: impl std::fmt::Display) -> AddonError {
    AddonError::Io(error.to_string())
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RecordFile {
    format: u32,
    #[serde(default)]
    addon: Vec<InstalledAddon>,
}

struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Result<Self, AddonError> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("regia-{tag}-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).map_err(io_err)?;
        Ok(Self(dir))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;

    fn write_package(dir: &Path, version: &str, publisher: &str, extra: &str) {
        std::fs::create_dir_all(dir.join("tools")).expect("tools dir");
        std::fs::write(
            dir.join(MANIFEST_FILE),
            format!(
                "format_version = 1\nid = \"sample_pack\"\nversion = \"{version}\"\npublisher = \"{publisher}\"\n{extra}\n[[editor_tool]]\nmanifest = \"tools/sample_pack.tool.toml\"\n"
            ),
        )
        .expect("manifest");
        std::fs::write(
            dir.join("tools/sample_pack.tool.toml"),
            "format = 1\nid = \"sample_pack\"\n[launch]\nprogram = \"true\"\n",
        )
        .expect("tool manifest");
    }

    #[test]
    fn install_uninstall_round_trip_uses_the_temp_user_dir() {
        let root = regia_test_utils::unique_temp_dir("addon-round");
        let user = root.join("user");
        let package = root.join("package");
        write_package(&package, "1.2.3", "Ada", "");
        let report = install(&user, &package).expect("install");
        assert_eq!(report.id, "sample_pack");
        assert_eq!(report.version, "1.2.3");
        assert_eq!(report.publisher, "Ada");
        assert!(report.warnings.is_empty());
        assert!(report.path.join(MANIFEST_FILE).is_file());
        let rows = read_record(&user).expect("record");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].version, "1.2.3");
        assert_eq!(rows[0].package_hash, report.package_hash);
        let again = install(&user, &package).expect_err("second install");
        assert_eq!(again.code(), "addon_already_installed");
        uninstall(&user, "sample_pack").expect("uninstall");
        assert!(read_record(&user).expect("empty record").is_empty());
        assert!(!report.path.exists());
        let missing = uninstall(&user, "sample_pack").expect_err("gone");
        assert_eq!(missing.code(), "addon_not_installed");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_same_files_hash_the_same_and_a_byte_change_does_not() {
        let root = regia_test_utils::unique_temp_dir("addon-hash");
        let first = root.join("a");
        let second = root.join("b");
        write_package(&first, "1.0.0", "Ada", "");
        write_package(&second, "1.0.0", "Ada", "");
        let hash = package_hash(&first).expect("hash");
        assert_eq!(package_hash(&second).expect("hash"), hash);
        std::fs::write(second.join("tools/sample_pack.tool.toml"), "changed\n").expect("edit");
        assert_ne!(package_hash(&second).expect("hash"), hash);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn update_warns_when_the_publisher_or_the_hash_changes() {
        let root = regia_test_utils::unique_temp_dir("addon-update");
        let user = root.join("user");
        let package = root.join("package");
        write_package(&package, "1.0.0", "Ada", "");
        let first = install(&user, &package).expect("install");
        let same = update(&user, "sample_pack", &package).expect("same bytes");
        assert!(same.warnings.is_empty(), "{:?}", same.warnings);
        write_package(&package, "1.1.0", "Bea", "");
        let changed = update(&user, "sample_pack", &package).expect("update");
        assert!(
            changed
                .warnings
                .iter()
                .any(|w| w.contains("publisher changed from `Ada` to `Bea`")),
            "{:?}",
            changed.warnings
        );
        assert!(
            changed
                .warnings
                .iter()
                .any(|w| w.contains("package hash changed from `") && w.contains(&first.package_hash)),
            "{:?}",
            changed.warnings
        );
        let rows = read_record(&user).expect("record");
        assert_eq!(rows[0].version, "1.1.0");
        assert_eq!(rows[0].publisher, "Bea");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn update_refuses_a_different_id_without_replacing() {
        let root = regia_test_utils::unique_temp_dir("addon-mismatch");
        let user = root.join("user");
        let package = root.join("package");
        let other = root.join("other");
        write_package(&package, "1.0.0", "Ada", "");
        install(&user, &package).expect("install");
        std::fs::create_dir_all(other.join("tools")).expect("dir");
        std::fs::write(
            other.join(MANIFEST_FILE),
            "format_version = 1\nid = \"other_pack\"\nversion = \"9.0.0\"\npublisher = \"Cy\"\n",
        )
        .expect("manifest");
        let error = update(&user, "sample_pack", &other).expect_err("mismatch");
        assert_eq!(error.code(), "addon_id_mismatch");
        let rows = read_record(&user).expect("record");
        assert_eq!(rows[0].version, "1.0.0");
        assert_eq!(rows[0].publisher, "Ada");
        let installed =
            std::fs::read_to_string(user.join(EXTENSIONS_DIR).join("sample_pack").join(MANIFEST_FILE))
                .expect("still there");
        assert!(installed.contains("sample_pack"), "{installed}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_directory_without_a_record_is_not_overwritten() {
        let root = regia_test_utils::unique_temp_dir("addon-manual");
        let user = root.join("user");
        let package = root.join("package");
        write_package(&package, "1.0.0", "Ada", "");
        let dest = user.join(EXTENSIONS_DIR).join("sample_pack");
        std::fs::create_dir_all(&dest).expect("manual");
        std::fs::write(dest.join("keep.txt"), "manual\n").expect("marker");
        let error = install(&user, &package).expect_err("refused");
        assert_eq!(error.code(), "addon_already_installed");
        assert_eq!(
            std::fs::read_to_string(dest.join("keep.txt")).expect("kept"),
            "manual\n"
        );
        assert!(read_record(&user).expect("no record").is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_corrupt_record_is_not_overwritten() {
        let root = regia_test_utils::unique_temp_dir("addon-corrupt");
        let user = root.join("user");
        std::fs::create_dir_all(&user).expect("user");
        let text = "this is not a record\n";
        std::fs::write(user.join(RECORD_FILE), text).expect("corrupt");
        let package = root.join("package");
        write_package(&package, "1.0.0", "Ada", "");
        let error = install(&user, &package).expect_err("corrupt");
        assert_eq!(error.code(), "manifest_invalid");
        assert_eq!(
            std::fs::read_to_string(user.join(RECORD_FILE)).expect("untouched"),
            text
        );
        assert!(!user.join(EXTENSIONS_DIR).join("sample_pack").exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_missing_dependency_fails_the_check_and_installs_nothing() {
        let root = regia_test_utils::unique_temp_dir("addon-dep");
        let user = root.join("user");
        let package = root.join("package");
        std::fs::create_dir_all(&package).expect("dir");
        std::fs::write(
            package.join(MANIFEST_FILE),
            "format_version = 1\nid = \"sample_pack\"\nversion = \"1.0.0\"\n[[dependency]]\nid = \"missing_dep\"\n",
        )
        .expect("manifest");
        let error = install(&user, &package).expect_err("check");
        assert_eq!(error.code(), "addon_check_failed");
        assert!(
            error.detail().contains("missing_dependency"),
            "{}",
            error.detail()
        );
        assert!(!user.join(RECORD_FILE).exists());
        assert!(!user.join(EXTENSIONS_DIR).exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_engine_window_outside_this_build_does_not_block_install() {
        let root = regia_test_utils::unique_temp_dir("addon-engine");
        let user = root.join("user");
        let package = root.join("package");
        write_package(
            &package,
            "1.0.0",
            "Ada",
            "[engine]\nmin_version = \"9.0.0\"\nmax_version = \"9.9.0\"\n",
        );
        let report = install(&user, &package).expect("engine window is not an install error");
        assert_eq!(report.version, "1.0.0");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The record sits in the user's folder: any text gives rows or an error.
    #[test]
    fn mutated_records_never_panic() {
        let text = "format = 1\n\n[[addon]]\nid = \"sample_pack\"\nversion = \"1.0.0\"\n\
            publisher = \"Ada\"\npackage_hash = \"00ff\"\n";
        assert_eq!(parse_record(text).expect("the record reads").len(), 1);
        let newer = parse_record(&text.replace("format = 1", "format = 2")).expect_err("newer");
        assert!(matches!(newer, AddonError::TooNew(_)), "{newer:?}");
        let bytes = text.as_bytes();
        for cut in 0..bytes.len() {
            let _ = parse_record(&text[..cut]);
        }
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        for _ in 0..2000 {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            let mut copy = bytes.to_vec();
            let at = (state % copy.len() as u64) as usize;
            let pool = b"[]{}\"=,.-0129aZ\\ \n";
            copy[at] = pool[(state >> 32) as usize % pool.len()];
            if let Ok(text) = std::str::from_utf8(&copy) {
                let _ = parse_record(text);
            }
        }
    }

    #[test]
    fn a_missing_record_reads_as_empty() {
        let root = regia_test_utils::unique_temp_dir("addon-empty");
        assert!(read_record(&root).expect("missing").is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_is_refused() {
        let root = regia_test_utils::unique_temp_dir("addon-link");
        let package = root.join("package");
        write_package(&package, "1.0.0", "Ada", "");
        let outside = root.join("outside.txt");
        std::fs::write(&outside, "secret\n").expect("outside");
        std::os::unix::fs::symlink(&outside, package.join("linked.txt")).expect("symlink");
        let error = package_hash(&package).expect_err("symlink");
        assert_eq!(error.code(), "path_escape");
        let _ = std::fs::remove_dir_all(&root);
    }
}
