// SPDX-License-Identifier: MPL-2.0
//! Export assets with their dependencies as a package, and import a package (spec addendum § 8.9,
//! ADR-7788, `book/agents/asset-packages.md`).
//!
//! **Export with dependencies…** writes the picked assets and every asset they reach into a folder,
//! at the same project-relative paths and with their `.meta` sidecars (so asset ids stay), plus the
//! manifest `.regia_assetpkg.ron` v1 ([`regia_asset_pipeline::asset_package`]), or into one `.fpak`
//! archive file holding the same files (ADR-15234). The export window lists every file with an
//! include box. Another Regia project imports the folder or the archive with **Import package…**:
//! the import window lists every packaged file next to the path it lands at, with an include box,
//! and marks a file whose path or asset id the project already has; each such clash takes
//! overwrite, skip or rename. A clash left without a choice refuses the import as a whole, with the
//! list of clashes, and nothing is copied (the agent default, [`import_package`]).
//!
//! The dependency closure ([`dependency_closure`]) is a breadth-first walk (Cormen et al.,
//! *Introduction to Algorithms*, "Breadth-first search") over the references the project's text
//! assets make: a RON asset (level, prefab, material, ...) references another asset by naming its
//! path (with or without `assets/`) or its asset id from the `.meta`; a `.gltf` references its
//! external buffers and images by relative `uri`. Binary assets reference nothing.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};

use regia_agent::protocol::RpcError;
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_asset_pipeline::asset_package::{
    ASSET_PACKAGE_FORMAT_VERSION, ASSET_PACKAGE_MANIFEST, AssetPackageEntry, AssetPackageManifest,
    PackageArchive, encode_package_archive, is_archive_path, package_hash,
};
use serde_json::{Value, json};

use crate::engine::ecs::prelude::*;
use crate::viewport_agent::Handler;

/// Largest file a text reference scan reads (bytes); larger files are treated as binary.
const MAX_SCAN_BYTES: u64 = 8 << 20;

/// A package failure with its protocol code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageError {
    /// Lowercase code (`pkg_*`), listed in `book/agents/asset-packages.md`.
    pub code: &'static str,
    /// What went wrong.
    pub message: String,
}

impl PackageError {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    fn rpc(&self) -> RpcError {
        let mut error = RpcError::invalid_params(self.message.clone());
        if let Some(data) = error.data.as_mut() {
            data["pkg_error"] = json!(self.code);
        }
        error
    }
}

/// Every asset under `<root>/assets` (project-relative, `/`-separated, sorted), `.meta` sidecars and
/// dot files excluded.
#[must_use]
pub fn project_assets(root: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let mut stack = vec![root.join("assets")];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.filter_map(Result::ok) {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') {
                continue;
            }
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                stack.push(path);
            } else if kind.is_file()
                && !name.ends_with(".meta")
                && let Ok(rel) = path.strip_prefix(root)
            {
                out.push(crate::content::slash_path(rel));
            }
        }
    }
    out.sort();
    out
}

/// The asset id in the `.meta` sidecar of `root/rel`, if it has one.
#[must_use]
pub fn asset_id(root: &Path, rel: &str) -> Option<String> {
    let bytes = regia_agent::confined_fs::read(regia_asset::meta_path_for(&root.join(rel))).ok()?;
    regia_asset::MetaSidecar::from_ron(&bytes)
        .ok()
        .map(|meta| meta.id.to_string())
}

/// Whether `text` names `needle` as a whole path (not as part of a longer one).
fn names_path(text: &str, needle: &str) -> bool {
    let is_path_char = |c: char| c.is_alphanumeric() || matches!(c, '_' | '-' | '.' | '/' | '\\');
    !needle.is_empty()
        && text.match_indices(needle).any(|(at, _)| {
            let before = text[..at].strip_suffix("assets/").unwrap_or(&text[..at]);
            let left = before.chars().next_back().is_none_or(|c| !is_path_char(c));
            let right = text[at + needle.len()..]
                .chars()
                .next()
                .is_none_or(|c| !is_path_char(c));
            left && right
        })
}

/// The project's reference index: every asset, its id, and the direct dependencies of each.
#[derive(Debug, Clone, Default)]
pub struct ReferenceIndex {
    /// Asset → its id.
    pub ids: BTreeMap<String, String>,
    /// Asset → the assets it references directly.
    pub deps: BTreeMap<String, BTreeSet<String>>,
}

impl ReferenceIndex {
    /// Builds the index of the project at `root`.
    #[must_use]
    pub fn build(root: &Path) -> Self {
        let _span = tracing::info_span!(target: "regia_editor", "asset_package_index").entered();
        let assets = project_assets(root);
        let ids: BTreeMap<String, String> = assets
            .iter()
            .filter_map(|rel| asset_id(root, rel).map(|id| (rel.clone(), id)))
            .collect();
        let mut deps = BTreeMap::new();
        for rel in &assets {
            let full = root.join(rel);
            let lower = rel.to_ascii_lowercase();
            let mut found = BTreeSet::new();
            let small = std::fs::metadata(&full).is_ok_and(|m| m.len() <= MAX_SCAN_BYTES);
            if small && lower.ends_with(".ron") {
                if let Ok(text) = regia_agent::confined_fs::read_to_string(&full) {
                    for other in assets.iter().filter(|other| *other != rel) {
                        let needle = other.strip_prefix("assets/").unwrap_or(other);
                        let by_id = ids.get(other).is_some_and(|id| text.contains(id.as_str()));
                        if by_id || names_path(&text, needle) {
                            found.insert(other.clone());
                        }
                    }
                }
            } else if small && lower.ends_with(".gltf") {
                found.extend(gltf_uris(root, rel));
            }
            deps.insert(rel.clone(), found);
        }
        Self { ids, deps }
    }
}

/// The project assets a `.gltf` names by relative `uri` (buffers and images; `data:` URIs skipped).
fn gltf_uris(root: &Path, rel: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let Ok(text) = regia_agent::confined_fs::read_to_string(root.join(rel)) else {
        return out;
    };
    let Ok(json) = serde_json::from_str::<Value>(&text) else {
        return out;
    };
    let base = Path::new(rel).parent().unwrap_or(Path::new(""));
    for list in ["buffers", "images"] {
        for item in json[list].as_array().into_iter().flatten() {
            let Some(uri) = item["uri"].as_str() else {
                continue;
            };
            if uri.starts_with("data:") || uri.contains("://") {
                continue;
            }
            let joined = crate::content::slash_path(&base.join(uri));
            // Resolve `..` inside the project only.
            let mut parts: Vec<&str> = Vec::new();
            for part in joined.split('/') {
                match part {
                    ".." => {
                        parts.pop();
                    }
                    "." | "" => {}
                    other => parts.push(other),
                }
            }
            let resolved = parts.join("/");
            if resolved.starts_with("assets/") && root.join(&resolved).is_file() {
                out.insert(resolved);
            }
        }
    }
    out
}

/// The assets `roots` reach through references (the roots included), sorted.
#[must_use]
pub fn dependency_closure(index: &ReferenceIndex, roots: &[String]) -> Vec<String> {
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut queue: VecDeque<String> = roots.iter().cloned().collect();
    while let Some(rel) = queue.pop_front() {
        if !seen.insert(rel.clone()) {
            continue;
        }
        for dep in index.deps.get(&rel).into_iter().flatten() {
            if !seen.contains(dep) {
                queue.push_back(dep.clone());
            }
        }
    }
    seen.into_iter().collect()
}

/// What an export wrote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportReport {
    /// The package folder.
    pub dest: PathBuf,
    /// The manifest written.
    pub manifest: AssetPackageManifest,
}

fn checked_root_asset(root: &Path, rel: &str) -> Result<String, PackageError> {
    let rel = rel.trim().replace('\\', "/");
    if !regia_asset_pipeline::asset_package::is_package_path(&rel) {
        return Err(PackageError::new(
            "pkg_bad_path",
            format!("{rel:?} is not a path under assets/"),
        ));
    }
    if !root.join(&rel).is_file() {
        return Err(PackageError::new("pkg_missing", format!("{rel} does not exist")));
    }
    Ok(rel)
}

fn copy_file(from: &Path, to: &Path) -> Result<(), PackageError> {
    if let Some(parent) = to.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| PackageError::new("pkg_io", format!("cannot create {}: {e}", parent.display())))?;
    }
    regia_agent::confined_fs::copy(from, to).map(|_| ()).map_err(|e| {
        PackageError::new(
            "pkg_io",
            format!("cannot copy {} to {}: {e}", from.display(), to.display()),
        )
    })
}

/// `path` with its nearest existing ancestor canonicalized and the missing tail appended (ADR-8784). A
/// destination that does not exist yet cannot canonicalize, and comparing its raw path with a canonical
/// project root missed a destination inside a project reached through a symlink (every macOS temp folder:
/// `/var` links to `/private/var`). Falls back to `path` when no ancestor resolves.
fn canonical_through_existing_ancestor(path: &Path) -> PathBuf {
    let mut tail = Vec::new();
    let mut current = path;
    loop {
        if let Ok(canonical) = current.canonicalize() {
            return tail.iter().rev().fold(canonical, |acc, part| acc.join(part));
        }
        match (current.parent(), current.file_name()) {
            (Some(parent), Some(name)) => {
                tail.push(name.to_os_string());
                current = parent;
            }
            _ => return path.to_path_buf(),
        }
    }
}

/// Writes `roots` and their dependency closure, with their `.meta` sidecars and the manifest, into
/// the folder `dest` (created; it must be missing or empty), or into one archive file when `dest`
/// ends in `.fpak` (it must not exist). [`export_package_with`] leaves files out.
///
/// # Errors
///
/// `pkg_bad_path`, `pkg_missing`, `pkg_dest_not_empty`, `pkg_bad_dest` or `pkg_io`.
pub fn export_package(root: &Path, roots: &[String], dest: &Path) -> Result<ExportReport, PackageError> {
    export_package_with(root, roots, dest, &BTreeSet::new())
}

/// The files an export of `roots` writes before any is left out: the dependency closure, sorted.
/// Scans the whole project (run it off the UI thread).
///
/// # Errors
///
/// `pkg_bad_params`, `pkg_bad_path` or `pkg_missing` for a bad root.
pub fn export_plan(root: &Path, roots: &[String]) -> Result<Vec<String>, PackageError> {
    let roots = checked_roots(root, roots)?;
    Ok(dependency_closure(&ReferenceIndex::build(root), &roots))
}

fn checked_roots(root: &Path, roots: &[String]) -> Result<Vec<String>, PackageError> {
    if roots.is_empty() {
        return Err(PackageError::new(
            "pkg_bad_params",
            "pick at least one asset to export",
        ));
    }
    roots.iter().map(|rel| checked_root_asset(root, rel)).collect()
}

/// The package-relative path of `rel`'s `.meta` sidecar.
fn meta_rel(rel: &str) -> String {
    format!("{rel}.meta")
}

/// [`export_package`] without the files in `exclude` (closure paths; a root in `exclude` is not
/// exported and not listed as a root). An exclusion is not followed: what only an excluded file
/// references stays in the package.
///
/// # Errors
///
/// As [`export_package`]; `pkg_bad_params` when `exclude` names a path outside the closure or leaves
/// no root.
pub fn export_package_with(
    root: &Path,
    roots: &[String],
    dest: &Path,
    exclude: &BTreeSet<String>,
) -> Result<ExportReport, PackageError> {
    let _span = tracing::info_span!(target: "regia_editor", "asset_package_export").entered();
    let roots = checked_roots(root, roots)?;
    let archive = is_archive_path(dest);
    if archive {
        if dest.exists() {
            return Err(PackageError::new(
                "pkg_dest_not_empty",
                format!(
                    "{} already exists: export into a new archive file",
                    dest.display()
                ),
            ));
        }
    } else if std::fs::read_dir(dest).is_ok_and(|mut entries| entries.next().is_some()) {
        return Err(PackageError::new(
            "pkg_dest_not_empty",
            format!(
                "{} is not empty: export into a new or empty folder",
                dest.display()
            ),
        ));
    }
    let dest_canonical = canonical_through_existing_ancestor(dest);
    if let Ok(project) = root.canonicalize()
        && dest_canonical.starts_with(&project)
    {
        return Err(PackageError::new(
            "pkg_bad_dest",
            "export into a folder outside the project (the package would be scanned as assets)",
        ));
    }
    let index = ReferenceIndex::build(root);
    let closure = dependency_closure(&index, &roots);
    if let Some(stray) = exclude.iter().find(|rel| !closure.contains(rel)) {
        return Err(PackageError::new(
            "pkg_bad_params",
            format!("`exclude` names {stray}, which the export does not include"),
        ));
    }
    let roots: Vec<String> = roots.into_iter().filter(|rel| !exclude.contains(rel)).collect();
    if roots.is_empty() {
        return Err(PackageError::new(
            "pkg_bad_params",
            "every picked asset is excluded: nothing to export",
        ));
    }
    let mut files: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    let mut assets = Vec::new();
    for rel in closure.iter().filter(|rel| !exclude.contains(*rel)) {
        let from = root.join(rel);
        let bytes = regia_agent::confined_fs::read(&from)
            .map_err(|e| PackageError::new("pkg_io", format!("cannot read {rel}: {e}")))?;
        let meta = regia_asset::meta_path_for(&from);
        assets.push(AssetPackageEntry {
            path: rel.clone(),
            id: index.ids.get(rel).cloned(),
            bytes: bytes.len() as u64,
            hash: package_hash(&bytes),
        });
        if archive {
            files.insert(rel.clone(), bytes);
            if meta.is_file() {
                let meta_bytes = regia_agent::confined_fs::read(&meta).map_err(|e| {
                    PackageError::new("pkg_io", format!("cannot read {}: {e}", meta.display()))
                })?;
                files.insert(meta_rel(rel), meta_bytes);
            }
        } else {
            copy_file(&from, &dest.join(rel))?;
            if meta.is_file() {
                copy_file(&meta, &regia_asset::meta_path_for(&dest.join(rel)))?;
            }
        }
    }
    let manifest = AssetPackageManifest {
        format_version: ASSET_PACKAGE_FORMAT_VERSION,
        roots,
        assets,
        created_utc: Some(crate::content::rfc3339_utc_now()),
    };
    let text = manifest
        .to_ron()
        .map_err(|e| PackageError::new("pkg_io", e.to_string()))?;
    if archive {
        files.insert(ASSET_PACKAGE_MANIFEST.to_string(), text.into_bytes());
        let bytes = encode_package_archive(&files).map_err(|e| PackageError::new(e.code(), e.to_string()))?;
        if let Some(parent) = dest.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent).map_err(|e| {
                PackageError::new("pkg_io", format!("cannot create {}: {e}", parent.display()))
            })?;
        }
        crate::atomic_write::write_atomic(dest, &bytes)
            .map_err(|message| PackageError::new("pkg_io", message))?;
    } else {
        crate::atomic_write::write_atomic(&dest.join(ASSET_PACKAGE_MANIFEST), text.as_bytes())
            .map_err(|message| PackageError::new("pkg_io", message))?;
    }
    tracing::info!(target: "regia_editor", files = manifest.assets.len(), archive, dest = %dest.display(), "asset package exported");
    Ok(ExportReport {
        dest: dest.to_path_buf(),
        manifest,
    })
}

/// One reason an import was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Clash {
    /// The packaged asset.
    pub path: String,
    /// `path` (the project already has a file there) or `id` (a project asset already uses the id).
    pub kind: &'static str,
    /// For an id clash, the project asset that has the id.
    pub existing: Option<String>,
}

/// What to do with a packaged file whose path or asset id the project already has.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ClashChoice {
    /// Replace the project file at the same path (and its `.meta` when the package has one). Not
    /// allowed when another project asset uses the packaged asset id.
    Overwrite,
    /// Leave the file out; the report lists it as skipped.
    Skip,
    /// Write the file at a free path beside its listed one (`crate_2.prefab.ron`), with a new
    /// asset id when the packaged id is in use. References to it inside the package keep naming the
    /// listed path.
    Rename,
}

impl ClashChoice {
    /// Every choice, in menu order.
    pub const ALL: [Self; 3] = [Self::Overwrite, Self::Skip, Self::Rename];

    /// The protocol name (`overwrite`, `skip`, `rename`).
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Overwrite => "overwrite",
            Self::Skip => "skip",
            Self::Rename => "rename",
        }
    }

    /// Parses a protocol name.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|choice| choice.as_str() == name)
    }
}

/// How an import treats each packaged file ([`import_package_with`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ImportOptions {
    /// Packaged paths left out (reported as skipped, reason `excluded`).
    pub exclude: BTreeSet<String>,
    /// The choice for each clashing packaged path.
    pub choices: BTreeMap<String, ClashChoice>,
    /// The choice for a clash `choices` does not name; `None` refuses the import on such a clash.
    pub on_clash: Option<ClashChoice>,
}

/// A packaged file an import did not write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skipped {
    /// The packaged path.
    pub path: String,
    /// `excluded` (its include box was off) or `clash` (its clash choice was skip).
    pub reason: &'static str,
}

/// A packaged file an import wrote at another path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Renamed {
    /// The packaged path.
    pub from: String,
    /// The project path written.
    pub to: String,
    /// The new asset id in its `.meta`, when the packaged id was in use.
    pub new_id: Option<String>,
}

/// What an import did (or why it refused).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ImportPackageReport {
    /// Project paths written (a renamed file under its new path).
    pub imported: Vec<String>,
    /// Clashes without a choice that refused the import (nothing was copied when this is not empty).
    pub clashes: Vec<Clash>,
    /// Packaged files to be written whose bytes do not match the manifest, or whose `.meta` does
    /// not parse when the file needs a new id (refused as well).
    pub damaged: Vec<String>,
    /// Assets cooked after the copy.
    pub cooked: usize,
    /// Packaged files left out, with the reason.
    pub skipped: Vec<Skipped>,
    /// Project paths replaced by the packaged file.
    pub overwritten: Vec<String>,
    /// Packaged files written at a free path.
    pub renamed: Vec<Renamed>,
}

impl ImportPackageReport {
    /// Whether the import was refused (nothing was copied).
    #[must_use]
    pub fn refused(&self) -> bool {
        !self.clashes.is_empty() || !self.damaged.is_empty()
    }

    /// One status line.
    #[must_use]
    pub fn summary(&self) -> String {
        if self.refused() {
            let first = self
                .clashes
                .first()
                .map(|clash| format!("{} ({} clash)", clash.path, clash.kind))
                .or_else(|| self.damaged.first().map(|path| format!("{path} (damaged)")))
                .unwrap_or_default();
            return format!(
                "package refused: {} clash(es), {} damaged file(s), first {first}; nothing was imported",
                self.clashes.len(),
                self.damaged.len()
            );
        }
        let mut line = format!(
            "imported {} packaged asset(s), cooked {}",
            self.imported.len(),
            self.cooked
        );
        if let Some(first) = self.skipped.first() {
            line.push_str(&format!(
                "; skipped {} (first {} ({}))",
                self.skipped.len(),
                first.path,
                first.reason
            ));
        }
        if !self.overwritten.is_empty() {
            line.push_str(&format!("; overwrote {}", self.overwritten.len()));
        }
        if !self.renamed.is_empty() {
            line.push_str(&format!("; renamed {}", self.renamed.len()));
        }
        line
    }

    /// The agent reply.
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "imported": self.imported,
            "refused": self.refused(),
            "clashes": self
                .clashes
                .iter()
                .map(|clash| json!({ "path": clash.path, "kind": clash.kind, "existing": clash.existing }))
                .collect::<Vec<_>>(),
            "damaged": self.damaged,
            "cooked": self.cooked,
            "skipped": self
                .skipped
                .iter()
                .map(|skip| json!({ "path": skip.path, "reason": skip.reason }))
                .collect::<Vec<_>>(),
            "overwritten": self.overwritten,
            "renamed": self
                .renamed
                .iter()
                .map(|renamed| json!({ "from": renamed.from, "to": renamed.to, "new_id": renamed.new_id }))
                .collect::<Vec<_>>(),
        })
    }
}

/// Reads a package folder's manifest.
///
/// # Errors
///
/// `pkg_no_manifest` or the manifest's own code (`pkg_bad_manifest`, `pkg_version`, `pkg_bad_path`,
/// `pkg_too_large`).
pub fn read_manifest(package: &Path) -> Result<AssetPackageManifest, PackageError> {
    let file = package.join(ASSET_PACKAGE_MANIFEST);
    let text = regia_agent::confined_fs::read_to_string(&file).map_err(|e| {
        PackageError::new(
            "pkg_no_manifest",
            format!(
                "{} has no readable {ASSET_PACKAGE_MANIFEST}: {e}",
                package.display()
            ),
        )
    })?;
    AssetPackageManifest::from_ron(&text).map_err(|e| PackageError::new(e.code(), e.to_string()))
}

/// Where a package's files come from: a package folder or a `.fpak` package archive.
enum PackageSource {
    Folder(PathBuf),
    Archive(Box<PackageArchive>),
}

impl PackageSource {
    fn open(package: &Path) -> Result<Self, PackageError> {
        if is_archive_path(package) && !package.is_dir() {
            if !package.is_file() {
                return Err(PackageError::new(
                    "pkg_no_manifest",
                    format!("{} does not exist", package.display()),
                ));
            }
            PackageArchive::open(package)
                .map(|archive| Self::Archive(Box::new(archive)))
                .map_err(|e| PackageError::new(e.code(), e.to_string()))
        } else {
            Ok(Self::Folder(package.to_path_buf()))
        }
    }

    fn is_archive(&self) -> bool {
        matches!(self, Self::Archive(_))
    }

    fn manifest(&self) -> Result<AssetPackageManifest, PackageError> {
        match self {
            Self::Folder(dir) => read_manifest(dir),
            Self::Archive(_) => {
                let bytes = self.read(ASSET_PACKAGE_MANIFEST)?;
                let text = String::from_utf8(bytes).map_err(|_| {
                    PackageError::new(
                        "pkg_bad_manifest",
                        format!("{ASSET_PACKAGE_MANIFEST} is not UTF-8"),
                    )
                })?;
                AssetPackageManifest::from_ron(&text).map_err(|e| PackageError::new(e.code(), e.to_string()))
            }
        }
    }

    /// Whether the folder package's `rel` passes through a symlink (the entry itself or any parent
    /// directory under the root). A package folder must hold plain files: the archive source stores
    /// bytes keyed by id and has no filesystem links, so only a folder can hide a link that, if
    /// read, follows to a path outside the package and lets that target's bytes into the project.
    /// Every component is checked because `symlink_metadata` of the full path follows a symlinked
    /// parent directory, so a link one level up (`pkg/sub -> /etc`) would otherwise escape. A
    /// missing component is not a symlink, so it is `Ok(false)`: the caller decides whether a
    /// missing file is an error, and a package without `.meta` sidecars must not fail on the
    /// absent sidecar.
    fn folder_symlink(dir: &Path, rel: &str) -> Result<bool, PackageError> {
        let mut path = PathBuf::from(dir);
        for part in rel.split('/') {
            path.push(part);
            match std::fs::symlink_metadata(&path) {
                Ok(meta) => {
                    if meta.file_type().is_symlink() {
                        return Ok(true);
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
                Err(e) => {
                    return Err(PackageError::new(
                        "pkg_io",
                        format!("cannot inspect {rel} in the package: {e}"),
                    ));
                }
            }
        }
        Ok(false)
    }

    /// The bytes of the packaged file `rel`.
    fn read(&self, rel: &str) -> Result<Vec<u8>, PackageError> {
        match self {
            Self::Folder(dir) => {
                if Self::folder_symlink(dir, rel)? {
                    return Err(PackageError::new(
                        "pkg_bad_archive",
                        format!("{rel} is a symlink; a package folder must hold plain files"),
                    ));
                }
                regia_agent::confined_fs::read(dir.join(rel))
                    .map_err(|e| PackageError::new("pkg_io", format!("cannot read {rel}: {e}")))
            }
            Self::Archive(archive) => match archive.read(rel) {
                Some(result) => result.map_err(|e| PackageError::new(e.code(), e.to_string())),
                None => Err(PackageError::new(
                    "pkg_io",
                    format!("the archive does not hold {rel}"),
                )),
            },
        }
    }

    /// The bytes of `rel`'s `.meta` sidecar, `None` when the package has none.
    fn read_meta(&self, rel: &str) -> Result<Option<Vec<u8>>, PackageError> {
        let meta = meta_rel(rel);
        let present = match self {
            Self::Folder(dir) => {
                let path = dir.join(&meta);
                if Self::folder_symlink(dir, &meta)? {
                    Err(PackageError::new(
                        "pkg_bad_archive",
                        format!("{meta} is a symlink; a package folder must hold plain files"),
                    ))
                } else {
                    Ok(path.is_file())
                }
            }
            Self::Archive(archive) => Ok(archive.contains(&meta)),
        }?;
        if present {
            self.read(&meta).map(Some)
        } else {
            Ok(None)
        }
    }
}

/// The project's asset ids (id → project path). Scans the whole project.
fn project_ids(root: &Path) -> BTreeMap<String, String> {
    project_assets(root)
        .into_iter()
        .filter_map(|rel| asset_id(root, &rel).map(|id| (id, rel)))
        .collect()
}

/// The clashes of one packaged file with the project.
fn clashes_of(root: &Path, entry: &AssetPackageEntry, ids: &BTreeMap<String, String>) -> Vec<Clash> {
    let mut clashes = Vec::new();
    if root.join(&entry.path).exists() {
        clashes.push(Clash {
            path: entry.path.clone(),
            kind: "path",
            existing: None,
        });
    }
    if let Some(id) = &entry.id
        && let Some(owner) = ids.get(id)
    {
        clashes.push(Clash {
            path: entry.path.clone(),
            kind: "id",
            existing: Some(owner.clone()),
        });
    }
    clashes
}

/// Whether `bytes` match the manifest's size and hash for `entry`.
fn intact(entry: &AssetPackageEntry, bytes: &[u8]) -> bool {
    bytes.len() as u64 == entry.bytes && package_hash(bytes) == entry.hash
}

/// One packaged file in an import plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanRow {
    /// The packaged path, which is also the project path it lands at.
    pub path: String,
    /// The asset id in its `.meta`, from the manifest.
    pub id: Option<String>,
    /// Its size in bytes.
    pub bytes: u64,
    /// Its path and id clashes with the project (empty: it imports as listed).
    pub clashes: Vec<Clash>,
    /// Its bytes do not match the manifest.
    pub damaged: bool,
}

/// What an import of a package would do before any choice: every packaged file with its clashes.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ImportPlan {
    /// The package is a `.fpak` archive (else a folder).
    pub archive: bool,
    /// The manifest's roots.
    pub roots: Vec<String>,
    /// One row per packaged file, in manifest order.
    pub rows: Vec<PlanRow>,
}

impl ImportPlan {
    /// The agent reply.
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "kind": "import",
            "archive": self.archive,
            "roots": self.roots,
            "files": self
                .rows
                .iter()
                .map(|row| json!({
                    "path": row.path,
                    "dest": row.path,
                    "id": row.id,
                    "bytes": row.bytes,
                    "damaged": row.damaged,
                    "clashes": row
                        .clashes
                        .iter()
                        .map(|clash| json!({ "kind": clash.kind, "existing": clash.existing }))
                        .collect::<Vec<_>>(),
                }))
                .collect::<Vec<_>>(),
        })
    }
}

/// Reads the package folder or archive `package` and lists each file with its clashes in the project
/// at `root`. Reads every packaged file and scans the project (run it off the UI thread).
///
/// # Errors
///
/// The package does not open or its manifest does not read.
pub fn plan_import(root: &Path, package: &Path) -> Result<ImportPlan, PackageError> {
    let _span = tracing::info_span!(target: "regia_editor", "asset_package_plan").entered();
    let source = PackageSource::open(package)?;
    let manifest = source.manifest()?;
    let ids = project_ids(root);
    let rows = manifest
        .assets
        .iter()
        .map(|entry| PlanRow {
            path: entry.path.clone(),
            id: entry.id.clone(),
            bytes: entry.bytes,
            clashes: clashes_of(root, entry, &ids),
            damaged: !source.read(&entry.path).is_ok_and(|bytes| intact(entry, &bytes)),
        })
        .collect();
    Ok(ImportPlan {
        archive: source.is_archive(),
        roots: manifest.roots,
        rows,
    })
}

/// A free project path for a renamed copy of `rel`: `_<n>` before the first dot of the file name
/// (`assets/props/crate_2.prefab.ron`), not on disk with or without `.meta`, and not in `reserved`.
fn free_path(root: &Path, rel: &str, reserved: &BTreeSet<String>) -> Result<String, PackageError> {
    let (dir, name) = rel.rsplit_once('/').unwrap_or(("", rel));
    let split = name
        .char_indices()
        .skip(1)
        .find(|(_, c)| *c == '.')
        .map_or(name.len(), |(at, _)| at);
    let (stem, rest) = name.split_at(split);
    for n in 2..10_000u32 {
        let candidate = if dir.is_empty() {
            format!("{stem}_{n}{rest}")
        } else {
            format!("{dir}/{stem}_{n}{rest}")
        };
        if !reserved.contains(&candidate)
            && !root.join(&candidate).exists()
            && !root.join(meta_rel(&candidate)).exists()
        {
            return Ok(candidate);
        }
    }
    Err(PackageError::new(
        "pkg_io",
        format!("no free path to rename {rel} to"),
    ))
}

/// One file an import writes.
struct ImportStep {
    from: String,
    to: String,
    meta: Option<Vec<u8>>,
    choice: Option<ClashChoice>,
    new_id: Option<String>,
}

/// Imports the package folder `package` (or the `.fpak` package archive) into the project at `root`:
/// refuses as a whole on any path or id clash (or a damaged file), else copies every file with its
/// `.meta` and cooks. [`import_package_with`] takes per-file choices.
///
/// # Errors
///
/// The manifest cannot be read, or a copy fails (`pkg_io`; files copied so far are removed).
pub fn import_package(root: &Path, package: &Path, cook: bool) -> Result<ImportPackageReport, PackageError> {
    import_package_with(root, package, &ImportOptions::default(), cook)
}

/// [`import_package`] with per-file choices: files in `options.exclude` are left out, and a clashing
/// file takes its choice from `options.choices`, else `options.on_clash`. A clash with no choice, or
/// a damaged file that would be written, refuses the import as a whole and nothing is copied. A
/// failed write restores every file written so far (an overwritten file gets its old bytes back).
///
/// # Errors
///
/// The package or manifest cannot be read; `pkg_bad_params` when `exclude` or `choices` names a path
/// the package does not list; `pkg_bad_choice` for overwrite on a file whose asset id another project
/// asset uses; `pkg_io` when a write fails.
pub fn import_package_with(
    root: &Path,
    package: &Path,
    options: &ImportOptions,
    cook: bool,
) -> Result<ImportPackageReport, PackageError> {
    let _span = tracing::info_span!(target: "regia_editor", "asset_package_import").entered();
    let source = PackageSource::open(package)?;
    let manifest = source.manifest()?;
    let listed: BTreeSet<&str> = manifest.assets.iter().map(|entry| entry.path.as_str()).collect();
    if let Some(stray) = options
        .exclude
        .iter()
        .chain(options.choices.keys())
        .find(|path| !listed.contains(path.as_str()))
    {
        return Err(PackageError::new(
            "pkg_bad_params",
            format!("{stray} is not in the package"),
        ));
    }
    let ids = project_ids(root);
    let mut reserved: BTreeSet<String> = listed.iter().map(|path| (*path).to_string()).collect();
    let mut report = ImportPackageReport::default();
    let mut steps: Vec<ImportStep> = Vec::new();
    for entry in &manifest.assets {
        if options.exclude.contains(&entry.path) {
            report.skipped.push(Skipped {
                path: entry.path.clone(),
                reason: "excluded",
            });
            continue;
        }
        let clashes = clashes_of(root, entry, &ids);
        let choice = if clashes.is_empty() {
            None
        } else {
            match options.choices.get(&entry.path).copied().or(options.on_clash) {
                Some(choice) => Some(choice),
                None => {
                    report.clashes.extend(clashes);
                    continue;
                }
            }
        };
        if choice == Some(ClashChoice::Skip) {
            report.skipped.push(Skipped {
                path: entry.path.clone(),
                reason: "clash",
            });
            continue;
        }
        if choice == Some(ClashChoice::Overwrite)
            && let Some(owner) = clashes
                .iter()
                .filter(|clash| clash.kind == "id")
                .filter_map(|clash| clash.existing.as_deref())
                .find(|owner| *owner != entry.path)
        {
            return Err(PackageError::new(
                "pkg_bad_choice",
                format!(
                    "{} uses the asset id of {owner}: overwrite replaces only the file at the same path; \
                     rename or skip it",
                    entry.path
                ),
            ));
        }
        if !source.read(&entry.path).is_ok_and(|bytes| intact(entry, &bytes)) {
            report.damaged.push(entry.path.clone());
            continue;
        }
        let mut meta = source.read_meta(&entry.path)?;
        let mut to = entry.path.clone();
        let mut new_id = None;
        if choice == Some(ClashChoice::Rename) {
            to = free_path(root, &entry.path, &reserved)?;
            reserved.insert(to.clone());
            if entry.id.as_ref().is_some_and(|id| ids.contains_key(id))
                && let Some(bytes) = meta.as_mut()
            {
                match regia_asset::MetaSidecar::from_ron(bytes) {
                    Ok(mut sidecar) => {
                        sidecar.id = regia_asset::AssetId::new_random();
                        new_id = Some(sidecar.id.to_string());
                        match sidecar.to_ron_string() {
                            Ok(text) => *bytes = text.into_bytes(),
                            Err(_) => {
                                report.damaged.push(meta_rel(&entry.path));
                                continue;
                            }
                        }
                    }
                    Err(_) => {
                        report.damaged.push(meta_rel(&entry.path));
                        continue;
                    }
                }
            }
        }
        steps.push(ImportStep {
            from: entry.path.clone(),
            to,
            meta,
            choice,
            new_id,
        });
    }
    if report.refused() {
        tracing::warn!(target: "regia_editor", "{}", report.summary());
        return Ok(report);
    }
    // (path, bytes it had before the import; `None`: it did not exist).
    let mut written: Vec<(PathBuf, Option<Vec<u8>>)> = Vec::new();
    for step in &steps {
        let to = root.join(&step.to);
        let mut write = |path: &Path, bytes: &[u8]| -> Result<(), PackageError> {
            let before = regia_agent::confined_fs::read(path).ok();
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).map_err(|e| {
                    PackageError::new("pkg_io", format!("cannot create {}: {e}", parent.display()))
                })?;
            }
            crate::atomic_write::write_atomic(path, bytes)
                .map_err(|message| PackageError::new("pkg_io", message))?;
            written.push((path.to_path_buf(), before));
            Ok(())
        };
        let result = source.read(&step.from).and_then(|bytes| {
            write(&to, &bytes)?;
            match &step.meta {
                Some(meta) => write(&regia_asset::meta_path_for(&to), meta),
                None => Ok(()),
            }
        });
        if let Err(err) = result {
            for (path, before) in written.iter().rev() {
                match before {
                    Some(bytes) => {
                        let _ = crate::atomic_write::write_atomic(path, bytes);
                    }
                    None => {
                        let _ = std::fs::remove_file(path);
                    }
                }
            }
            return Err(err);
        }
        report.imported.push(step.to.clone());
        match step.choice {
            Some(ClashChoice::Overwrite) => report.overwritten.push(step.to.clone()),
            Some(ClashChoice::Rename) => report.renamed.push(Renamed {
                from: step.from.clone(),
                to: step.to.clone(),
                new_id: step.new_id.clone(),
            }),
            _ => {}
        }
    }
    if cook {
        match regia_asset_pipeline::cook_project(regia_asset_pipeline::CookOptions::for_host(
            root.to_path_buf(),
        )) {
            Ok(cooked) => {
                report.cooked = cooked.cooked;
                for (path, message) in cooked.errors {
                    tracing::warn!(target: "regia_editor", "cook {path}: {message}");
                }
            }
            Err(e) => tracing::warn!(target: "regia_editor", "cook after the package import: {e}"),
        }
    }
    tracing::info!(target: "regia_editor", "{}", report.summary());
    Ok(report)
}

// ---------------------------------------------------------------------------------------------
// UI: Export with dependencies… (asset menu) and Import package… (browser toolbar)
// ---------------------------------------------------------------------------------------------

/// A package action asked for by a menu, run when the browser releases the world.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PackageRequest {
    /// Export these assets (with dependencies) into the folder.
    Export(Vec<String>, PathBuf),
    /// Import the package folder or archive, refusing on any clash.
    Import(PathBuf),
    /// Export these assets (with dependencies) into the folder or `.fpak` archive, leaving out the
    /// closure paths in the set.
    ExportWith(Vec<String>, PathBuf, BTreeSet<String>),
    /// Import the package folder or archive with per-file choices.
    ImportWith(PathBuf, ImportOptions),
}

/// The pending package request.
#[derive(Resource, Debug, Clone, Default)]
pub struct PendingPackageRequest(pub Option<PackageRequest>);

/// The egui frame whose package or thumbnail menu click already acted.
#[derive(Resource, Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MenuClickFrame(pub Option<u64>);

/// Whether a package or thumbnail click in egui frame `frame` may act (it then stamps the frame):
/// egui's second UI pass of a frame sees the same click, and must not open the folder dialog again
/// or queue a second import of the same package.
pub fn first_click_in_frame(world: &mut World, frame: u64) -> bool {
    let mut stamp = world.get_resource_or_insert_with(MenuClickFrame::default);
    if stamp.0 == Some(frame) {
        return false;
    }
    stamp.0 = Some(frame);
    true
}

/// The asset menu's "Export with dependencies…" item: opens the export window, which lists the files
/// with include boxes and picks a folder or an archive file.
pub fn export_menu_item(ui: &mut egui::Ui, world: &mut World, rel: &str) {
    if ui
        .button(tr!(
            "ed-asset-package-export-with-dependencies",
            "Export with dependencies…"
        ))
        .on_hover_text(tr!(
            "ed-asset-package-write-this-asset-everything-it",
            "Write this asset, everything it uses and their .meta files into a package folder"
        ))
        .clicked()
        && first_click_in_frame(world, ui.ctx().cumulative_frame_nr())
    {
        ui.close();
        preview::open_export_window(world, vec![rel.to_string()]);
    }
}

/// Queues one export of every path in `paths` into `dest` (one package, one manifest whose roots
/// are the paths in order, duplicates dropped): what the selection's **Export selection with
/// dependencies…** does once the folder is picked (P-145, ADR-8147). [`run_pending`] runs it.
pub fn request_export(world: &mut World, paths: &[String], dest: PathBuf) {
    let mut roots: Vec<String> = Vec::with_capacity(paths.len());
    for path in paths {
        if !roots.contains(path) {
            roots.push(path.clone());
        }
    }
    world.insert_resource(PendingPackageRequest(Some(PackageRequest::Export(roots, dest))));
}

/// The Content Browser selection's "Export selection with dependencies…" (menu item and selection
/// bar button): opens the export window for the whole selection (one package). Agent route:
/// `editor.export_package { paths, dest, exclude? }`.
pub fn export_selection_item(ui: &mut egui::Ui, world: &mut World, paths: &[String]) {
    let action = &crate::agent_parity::CONTENT_BULK_EXPORT;
    if crate::agent_parity::action_menu_item(ui, action)
        .on_hover_text(tr!(
            "ed-asset-package-write-the-selected-assets-everything",
            "Write the selected assets, everything they use and their .meta files into one package folder"
        ))
        .clicked()
        && first_click_in_frame(world, ui.ctx().cumulative_frame_nr())
    {
        ui.close();
        preview::open_export_window(world, paths.to_vec());
    }
}

/// The browser toolbar's "Import package…" menu: an OS dialog picks a package folder or a `.fpak`
/// package archive, then the import window lists its files.
pub fn import_button(ui: &mut egui::Ui, world: &mut World) {
    ui.menu_button(tr!("ed-asset-package-import-package", "Import package…"), |ui| {
        let folder = ui
            .button(tr!("ed-asset-package-import-folder", "Package folder…"))
            .on_hover_text(tr!(
                "ed-asset-package-import-a-package-folder-exported",
                "Import a package folder exported from another Regia project"
            ))
            .clicked();
        let archive = ui
            .button(tr!("ed-asset-package-import-archive", "Package archive…"))
            .on_hover_text(tr!(
                "ed-asset-package-import-an-archive-exported",
                "Import a .fpak package archive exported from another Regia project"
            ))
            .clicked();
        if (folder || archive) && first_click_in_frame(world, ui.ctx().cumulative_frame_nr()) {
            ui.close();
            let dialog = crate::file_dialog::FileDialog::new()
                .set_title(tr!("ed-asset-package-import-title", "Import package"));
            let package = if archive {
                dialog
                    .add_filter(
                        tr!("ed-asset-package-archive-filter", "Package archive"),
                        &[regia_asset_pipeline::asset_package::ASSET_PACKAGE_ARCHIVE_EXT],
                    )
                    .pick_file()
            } else {
                dialog.pick_folder()
            };
            if let Some(package) = package {
                preview::open_import_window(world, package);
            }
        }
    });
}

/// Runs a pending package request as a background `package:<n>` job (listed in Asset Jobs); returns a
/// status line.
pub fn run_pending(world: &mut World) -> Option<String> {
    let request = world.get_resource_mut::<PendingPackageRequest>()?.0.take()?;
    let root = world
        .get_resource::<crate::agent_ext::EditorProject>()
        .and_then(|project| project.root.clone())?;
    let label = match &request {
        PackageRequest::Export(roots, dest) => {
            format!("export {} asset(s) to {}", roots.len(), dest.display())
        }
        PackageRequest::Import(package) | PackageRequest::ImportWith(package, _) => {
            format!("import package {}", package.display())
        }
        PackageRequest::ExportWith(roots, dest, _) => {
            format!("export {} asset(s) to {}", roots.len(), dest.display())
        }
    };
    let (id, handle) = world
        .get_resource_or_insert_with::<regia_agent::jobs::JobRegistry>(Default::default)
        .start("package", label, false);
    handle.progress(None, "working");
    // The worker owns `handle`; this copy ends the job when the worker never starts.
    let unstarted = handle.clone();
    let spawned = std::thread::Builder::new()
        .name("regia-asset-package".into())
        .spawn(move || {
            let outcome = match request {
                PackageRequest::Export(roots, dest) => export_package(&root, &roots, &dest)
                    .map(|report| json!({ "dest": report.dest.display().to_string(), "assets": report.manifest.assets.len() })),
                PackageRequest::ExportWith(roots, dest, exclude) => export_package_with(&root, &roots, &dest, &exclude)
                    .map(|report| json!({ "dest": report.dest.display().to_string(), "assets": report.manifest.assets.len() })),
                PackageRequest::Import(package) => import_package(&root, &package, true).and_then(refused_is_error),
                PackageRequest::ImportWith(package, options) => {
                    import_package_with(&root, &package, &options, true).and_then(refused_is_error)
                }
            };
            match outcome {
                Ok(value) => handle.finish(value),
                Err(err) => {
                    tracing::error!(target: "regia_editor", "asset package: {}", err.message);
                    handle.fail(err.code, err.message);
                }
            }
        });
    crate::content_index::invalidate(world);
    Some(match spawned {
        Ok(_) => format!("{id} started (View → Asset Jobs shows it)"),
        Err(e) => spawn_failed(&unstarted, &e),
    })
}

/// A refused import as the job's `pkg_clash` failure; else the report.
fn refused_is_error(report: ImportPackageReport) -> Result<Value, PackageError> {
    if report.refused() {
        Err(PackageError::new("pkg_clash", report.summary()))
    } else {
        Ok(report.to_json())
    }
}

/// A package job whose worker thread did not start: the job fails (`pkg_io`) so Asset Jobs does
/// not list it as running for the rest of the session. Returns the
/// status line.
fn spawn_failed(handle: &regia_agent::jobs::JobHandle, err: &std::io::Error) -> String {
    let message = format!("cannot start the package job: {err}");
    tracing::error!(target: "regia_editor", "asset package: {message}");
    handle.fail("pkg_io", message.clone());
    message
}

// ---------------------------------------------------------------------------------------------
// Agent surface
// ---------------------------------------------------------------------------------------------

fn string_list(params: &Value, key: &str) -> Result<Vec<String>, RpcError> {
    params
        .get(key)
        .and_then(Value::as_array)
        .filter(|list| !list.is_empty())
        .and_then(|list| {
            list.iter()
                .map(|v| v.as_str().map(str::to_string))
                .collect::<Option<Vec<_>>>()
        })
        .ok_or_else(|| {
            PackageError::new(
                "pkg_bad_params",
                format!("`{key}` must be a non-empty array of strings"),
            )
            .rpc()
        })
}

/// An optional array of strings (`[]` when absent).
fn optional_string_set(params: &Value, key: &str) -> Result<BTreeSet<String>, RpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(BTreeSet::new()),
        Some(Value::Array(list)) => list
            .iter()
            .map(|v| v.as_str().map(|s| s.trim().replace('\\', "/")))
            .collect::<Option<BTreeSet<_>>>()
            .ok_or_else(|| {
                PackageError::new("pkg_bad_params", format!("`{key}` must be an array of strings")).rpc()
            }),
        Some(_) => {
            Err(PackageError::new("pkg_bad_params", format!("`{key}` must be an array of strings")).rpc())
        }
    }
}

fn choice_param(value: &Value, what: &str) -> Result<ClashChoice, RpcError> {
    value.as_str().and_then(ClashChoice::parse).ok_or_else(|| {
        PackageError::new(
            "pkg_bad_params",
            format!("{what} must be \"overwrite\", \"skip\" or \"rename\""),
        )
        .rpc()
    })
}

/// `exclude`, `choices` and `on_clash` of `editor.import_package`.
fn import_options_param(params: &Value) -> Result<ImportOptions, RpcError> {
    let mut options = ImportOptions {
        exclude: optional_string_set(params, "exclude")?,
        ..ImportOptions::default()
    };
    match params.get("choices") {
        None | Some(Value::Null) => {}
        Some(Value::Object(map)) => {
            for (path, choice) in map {
                let choice = choice_param(choice, &format!("`choices.{path}`"))?;
                options.choices.insert(path.trim().replace('\\', "/"), choice);
            }
        }
        Some(_) => {
            return Err(PackageError::new(
                "pkg_bad_params",
                "`choices` must be an object of packaged path → overwrite|skip|rename",
            )
            .rpc());
        }
    }
    options.on_clash = match params.get("on_clash") {
        None | Some(Value::Null) => None,
        Some(Value::String(name)) if name == "refuse" => None,
        Some(value) => Some(choice_param(value, "`on_clash` (or \"refuse\")")?),
    };
    Ok(options)
}

fn path_param(world: &World, params: &Value, key: &str) -> Result<PathBuf, RpcError> {
    let raw = params
        .get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            PackageError::new("pkg_bad_params", format!("`{key}` (a folder path) is required")).rpc()
        })?;
    crate::agent_ext::allowed_request_path(world, key, raw)
}

/// `editor.export_package { paths, dest, exclude? }`.
fn export_package_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let root = crate::agent_ext::project_root(world)?;
    let paths = string_list(params, "paths")?;
    let dest = path_param(world, params, "dest")?;
    let exclude = optional_string_set(params, "exclude")?;
    let report = export_package_with(&root, &paths, &dest, &exclude).map_err(|e| e.rpc())?;
    Ok(json!({
        "dest": report.dest.display().to_string(),
        "archive": is_archive_path(&report.dest),
        "manifest": ASSET_PACKAGE_MANIFEST,
        "roots": report.manifest.roots,
        "assets": report
            .manifest
            .assets
            .iter()
            .map(|entry| json!({ "path": entry.path, "id": entry.id, "bytes": entry.bytes }))
            .collect::<Vec<_>>(),
    }))
}

/// `editor.import_package { package, cook?, exclude?, choices?, on_clash? }`.
fn import_package_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let root = crate::agent_ext::project_root(world)?;
    let package = path_param(world, params, "package")?;
    let cook = params.get("cook").and_then(Value::as_bool).unwrap_or(true);
    let options = import_options_param(params)?;
    let report = import_package_with(&root, &package, &options, cook).map_err(|e| e.rpc())?;
    crate::content_index::invalidate(world);
    Ok(report.to_json())
}

/// `editor.package_plan { package }` or `editor.package_plan { paths }`.
fn package_plan_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let root = crate::agent_ext::project_root(world)?;
    match (params.get("package"), params.get("paths")) {
        (Some(_), None) => {
            let package = path_param(world, params, "package")?;
            plan_import(&root, &package)
                .map(|plan| plan.to_json())
                .map_err(|e| e.rpc())
        }
        (None, Some(_)) => {
            let paths = string_list(params, "paths")?;
            let files = export_plan(&root, &paths).map_err(|e| e.rpc())?;
            let ids = |rel: &String| asset_id(&root, rel);
            Ok(json!({
                "kind": "export",
                "files": files
                    .iter()
                    .map(|rel| json!({ "path": rel, "id": ids(rel), "root": paths.contains(rel) }))
                    .collect::<Vec<_>>(),
            }))
        }
        _ => Err(PackageError::new(
            "pkg_bad_params",
            "pass `package` (an import plan) or `paths` (an export plan), not both",
        )
        .rpc()),
    }
}

/// The asset-package agent surface.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![
        (
            MethodSchema {
                name: "editor.export_package",
                tool: "export_package",
                description: "Export with dependencies (spec addendum § 8.9): write `paths` and every asset they \
                    reference (by path or asset id, and a .gltf's buffers and images) with their .meta sidecars into \
                    the folder `dest`, at the same project-relative paths, plus the manifest .regia_assetpkg.ron v1; \
                    a `dest` ending in .fpak writes the same files into one archive file instead. `dest` must be \
                    missing (or an empty folder) and outside the project. `exclude` leaves closure files out.",
                params: &[
                    ParamSchema {
                        name: "paths",
                        kind: "array",
                        required: true,
                        description: "Project-relative assets under assets/ to export.",
                    },
                    ParamSchema {
                        name: "dest",
                        kind: "string",
                        required: true,
                        description: "The package folder, or the .fpak archive file, to create (an allowed request path).",
                    },
                    ParamSchema {
                        name: "exclude",
                        kind: "array",
                        required: false,
                        description: "Closure paths to leave out (see editor.package_plan { paths }).",
                    },
                ],
                result: "{ dest, archive, manifest, roots, assets: [{ path, id, bytes }] }",
                mutating: true,
                permission: Permission::Assets,
            },
            export_package_method as Handler,
        ),
        (
            MethodSchema {
                name: "editor.import_package",
                tool: "import_package",
                description: "Import package (spec addendum § 8.9): copy a package folder's (or .fpak archive's) \
                    assets and .meta sidecars into the project at their listed paths and cook them. `exclude` leaves \
                    files out; a file whose path exists or whose asset id the project uses takes its choice from \
                    `choices`, else `on_clash` (overwrite, skip or rename). A clash without a choice, or a damaged \
                    file, refuses the import as a whole with the clash list; nothing is copied then.",
                params: &[
                    ParamSchema {
                        name: "package",
                        kind: "string",
                        required: true,
                        description: "The package folder (holds .regia_assetpkg.ron) or .fpak package archive.",
                    },
                    ParamSchema {
                        name: "cook",
                        kind: "boolean",
                        required: false,
                        description: "Cook after the copy (default true).",
                    },
                    ParamSchema {
                        name: "exclude",
                        kind: "array",
                        required: false,
                        description: "Packaged paths to leave out (reported as skipped, reason excluded).",
                    },
                    ParamSchema {
                        name: "choices",
                        kind: "object",
                        required: false,
                        description: "Packaged path → overwrite | skip | rename, for clashing files.",
                    },
                    ParamSchema {
                        name: "on_clash",
                        kind: "string",
                        required: false,
                        description: "refuse (default) | overwrite | skip | rename, for clashes `choices` does not name.",
                    },
                ],
                result: "{ imported: [paths], refused, clashes: [{ path, kind: path|id, existing }], damaged: [paths], \
                    cooked, skipped: [{ path, reason: excluded|clash }], overwritten: [paths], \
                    renamed: [{ from, to, new_id }] }",
                mutating: true,
                permission: Permission::Assets,
            },
            import_package_method as Handler,
        ),
        (
            MethodSchema {
                name: "editor.package_plan",
                tool: "package_plan",
                description: "What a package import or export would do, before it runs: with `package`, every file \
                    of a package folder or .fpak archive with the project path it lands at, its path and id clashes \
                    and whether it is damaged; with `paths`, every file an export of them writes (the dependency \
                    closure). Changes nothing.",
                params: &[
                    ParamSchema {
                        name: "package",
                        kind: "string",
                        required: false,
                        description: "A package folder or .fpak archive to plan an import of.",
                    },
                    ParamSchema {
                        name: "paths",
                        kind: "array",
                        required: false,
                        description: "Assets under assets/ to plan an export of.",
                    },
                ],
                result: "{ kind: import, archive, roots, files: [{ path, dest, id, bytes, damaged, clashes: [{ kind, \
                    existing }] }] } | { kind: export, files: [{ path, id, root }] }",
                mutating: false,
                permission: Permission::Assets,
            },
            package_plan_method as Handler,
        ),
    ]
}

pub mod preview;

#[cfg(test)]
mod tests;

#[cfg(test)]
mod first_import_tests;
