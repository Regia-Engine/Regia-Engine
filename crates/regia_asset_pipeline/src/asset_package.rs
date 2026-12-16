// SPDX-License-Identifier: MPL-2.0
//! The manifest of an asset package: `.regia_assetpkg.ron` v1 (spec addendum § 8.9, ADR-7788,
//! `docs/formats/assetpkg-ron.md`).
//!
//! An asset package is a folder that holds some assets of a project with their dependencies, at the
//! same project-relative paths (`assets/...`) and with their `.meta` sidecars (so the asset ids stay),
//! plus this manifest at its top. The editor writes it (Export with dependencies…) and reads it
//! (Import package…), refusing to import over an existing path or an asset id the project already
//! uses. The manifest only lists; the files are the assets themselves.

use serde::{Deserialize, Serialize};

/// The manifest's file name at the top of a package folder.
pub const ASSET_PACKAGE_MANIFEST: &str = ".regia_assetpkg.ron";

/// The current manifest version.
pub const ASSET_PACKAGE_FORMAT_VERSION: u32 = 1;

/// Largest manifest the loader reads (bytes).
pub const MAX_MANIFEST_BYTES: usize = 16 << 20;

/// `.regia_assetpkg.ron` v1.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssetPackageManifest {
    /// Always [`ASSET_PACKAGE_FORMAT_VERSION`] when written.
    pub format_version: u32,
    /// The assets the user picked (project-relative); the rest of [`Self::assets`] is their closure.
    pub roots: Vec<String>,
    /// Every packaged asset, sorted by path.
    pub assets: Vec<AssetPackageEntry>,
    /// When the package was written (RFC 3339, UTC), if known.
    #[serde(default)]
    pub created_utc: Option<String>,
}

/// One packaged asset.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssetPackageEntry {
    /// Project-relative path, `/`-separated, under `assets/`.
    pub path: String,
    /// The asset id from its `.meta` (`None`: the asset has no sidecar).
    #[serde(default)]
    pub id: Option<String>,
    /// File length in bytes.
    pub bytes: u64,
    /// FNV-1a 64-bit hash of the file, 16 lowercase hex digits (a transfer check, not a signature).
    pub hash: String,
}

/// Why a manifest did not load.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AssetPackageError {
    /// Not RON of the v1 shape.
    #[error("the package manifest does not parse: {0}")]
    Parse(String),
    /// A version this build does not read.
    #[error("package manifest version {0} is newer than this build reads ({ASSET_PACKAGE_FORMAT_VERSION})")]
    Version(u32),
    /// A path that is not a plain path under `assets/`.
    #[error("the package lists {0:?}, which is not a path under assets/")]
    BadPath(String),
    /// Over [`MAX_MANIFEST_BYTES`].
    #[error("the package manifest is larger than {MAX_MANIFEST_BYTES} bytes")]
    TooLarge,
}

impl AssetPackageError {
    /// Stable lowercase code for the agent protocol.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::Parse(_) => "pkg_bad_manifest",
            Self::Version(_) => "pkg_version",
            Self::BadPath(_) => "pkg_bad_path",
            Self::TooLarge => "pkg_too_large",
        }
    }
}

/// Whether `path` is a plain project-relative path under `assets/` (no `..`, no drive or root, `/` only).
#[must_use]
pub fn is_package_path(path: &str) -> bool {
    path.starts_with("assets/")
        && !path.contains('\\')
        && !path.contains(':')
        && path
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..")
}

impl AssetPackageManifest {
    /// Parses and checks a manifest.
    ///
    /// # Errors
    ///
    /// See [`AssetPackageError`].
    pub fn from_ron(text: &str) -> Result<Self, AssetPackageError> {
        if text.len() > MAX_MANIFEST_BYTES {
            return Err(AssetPackageError::TooLarge);
        }
        let manifest: Self = ron::from_str(text).map_err(|e| AssetPackageError::Parse(e.to_string()))?;
        if manifest.format_version > ASSET_PACKAGE_FORMAT_VERSION || manifest.format_version == 0 {
            return Err(AssetPackageError::Version(manifest.format_version));
        }
        for path in manifest
            .assets
            .iter()
            .map(|entry| &entry.path)
            .chain(&manifest.roots)
        {
            if !is_package_path(path) {
                return Err(AssetPackageError::BadPath(path.clone()));
            }
        }
        Ok(manifest)
    }

    /// The manifest as pretty RON.
    ///
    /// # Errors
    ///
    /// The serializer failed (does not happen for this shape).
    pub fn to_ron(&self) -> Result<String, AssetPackageError> {
        ron::ser::to_string_pretty(self, regia_core::ron_pretty())
            .map_err(|e| AssetPackageError::Parse(e.to_string()))
    }
}

/// The serde shape of `.regia_assetpkg.ron` for `cargo xtask check-formats`.
#[must_use]
pub fn asset_package_schema_fingerprint() -> String {
    use regia_core::schema::{join_field_lists, serde_field_names};
    join_field_lists(&[
        serde_field_names::<AssetPackageManifest>(),
        serde_field_names::<AssetPackageEntry>(),
    ])
}

/// `.regia_assetpkg.ron` is at its first version: no migration steps.
#[must_use]
pub fn asset_package_migration_sources() -> Vec<u32> {
    Vec::new()
}

/// FNV-1a 64-bit of `bytes` as 16 lowercase hex digits (Fowler, Noll and Vo; public domain).
#[must_use]
pub fn package_hash(bytes: &[u8]) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

// ---------------------------------------------------------------------------------------------
// Package archives: the package folder as one `.fpak` file (ADR-15234)
// ---------------------------------------------------------------------------------------------

/// The file extension of a package archive. The archive is an FPAK v2 file (`regia_asset::pak`,
/// the container mods already use for plain files): one entry per file of the package folder,
/// keyed by its folder-relative path in the table of contents' manifest, so no new on-disk format.
pub const ASSET_PACKAGE_ARCHIVE_EXT: &str = "fpak";

/// The type tag and type path every archive entry carries: a plain file, not a cooked asset.
const ARCHIVE_BLOB_TYPE: &str = "regia_asset::Blob";

/// Whether `path` names a package archive (a `.fpak` file) rather than a package folder.
#[must_use]
pub fn is_archive_path(path: &std::path::Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case(ASSET_PACKAGE_ARCHIVE_EXT))
}

/// Whether `path` may be stored in a package archive: the manifest at the top, or a plain path
/// under `assets/` (an asset or its `.meta` sidecar).
#[must_use]
pub fn is_archive_entry_path(path: &str) -> bool {
    path == ASSET_PACKAGE_MANIFEST || is_package_path(path)
}

/// The id an archive entry is stored under: the first 16 bytes of the blake3 hash of its path.
/// Only the archive's own table of contents uses it; the assets keep the ids in their `.meta`.
#[must_use]
pub fn archive_entry_id(path: &str) -> regia_asset::AssetId {
    let digest = blake3::hash(path.as_bytes());
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest.as_bytes()[..16]);
    regia_asset::AssetId(regia_core::id::Guid(u128::from_le_bytes(bytes)))
}

/// Why a package archive did not encode or read.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PackageArchiveError {
    /// The archive does not open as an FPAK file, an entry does not read, or the table of contents
    /// lists a path that is neither the manifest nor a plain path under `assets/`, or lists a path
    /// twice.
    #[error("the package archive is not readable: {0}")]
    Bad(String),
    /// The archive has no `.regia_assetpkg.ron` entry.
    #[error("the package archive has no {ASSET_PACKAGE_MANIFEST}")]
    NoManifest,
    /// Encoding failed.
    #[error("the package archive could not be written: {0}")]
    Write(String),
}

impl PackageArchiveError {
    /// Stable lowercase code for the agent protocol.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::Bad(_) => "pkg_bad_archive",
            Self::NoManifest => "pkg_no_manifest",
            Self::Write(_) => "pkg_io",
        }
    }
}

/// The bytes of a package archive holding `files` (folder-relative path → bytes). Entries are lz4
/// block-compressed where that saves space; the output depends only on `files`.
///
/// # Errors
///
/// [`PackageArchiveError::Bad`] for a path [`is_archive_entry_path`] refuses;
/// [`PackageArchiveError::Write`] when the table of contents does not encode.
pub fn encode_package_archive(
    files: &std::collections::BTreeMap<String, Vec<u8>>,
) -> Result<Vec<u8>, PackageArchiveError> {
    let tag = regia_core::id::TypePathHash::of(ARCHIVE_BLOB_TYPE);
    let mut by_id = std::collections::HashMap::with_capacity(files.len());
    let mut entries = Vec::with_capacity(files.len());
    let mut manifest = Vec::with_capacity(files.len());
    for path in files.keys() {
        if !is_archive_entry_path(path) {
            return Err(PackageArchiveError::Bad(format!(
                "{path:?} is not a package path"
            )));
        }
        let id = archive_entry_id(path);
        if by_id.insert(id, path.as_str()).is_some() {
            return Err(PackageArchiveError::Bad(format!(
                "two paths share the entry id of {path:?}"
            )));
        }
        entries.push((id, tag));
        manifest.push(regia_asset::ManifestEntry {
            path: path.clone(),
            id,
            type_path: ARCHIVE_BLOB_TYPE.to_string(),
        });
    }
    let manifest = regia_asset::AssetManifest { entries: manifest };
    let options = crate::pak_writer::PakWriteOptions {
        compress: true,
        chunk_name: "assetpkg".to_string(),
        ..crate::pak_writer::PakWriteOptions::default()
    };
    crate::pak_writer::encode_pak_with(&entries, &manifest, &options, false, |id| {
        by_id
            .get(&id)
            .and_then(|path| files.get(*path))
            .cloned()
            .ok_or_else(|| crate::pak_writer::PakWriteError::Manifest(format!("no file for {id}")))
    })
    .map_err(|e| PackageArchiveError::Write(e.to_string()))
}

/// An opened package archive: its file list and a reader for each file.
pub struct PackageArchive {
    reader: regia_asset::PakReader,
    paths: std::collections::BTreeMap<String, regia_asset::AssetId>,
}

impl std::fmt::Debug for PackageArchive {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PackageArchive")
            .field("paths", &self.paths.len())
            .finish_non_exhaustive()
    }
}

impl PackageArchive {
    /// Opens the archive at `path` and checks its file list (every path a package path, each once,
    /// the manifest present). Reads go through the file handle, not a memory mapping, so an archive
    /// rewritten in place while it is read is an error, not a fault.
    ///
    /// # Errors
    ///
    /// See [`PackageArchiveError`].
    pub fn open(path: &std::path::Path) -> Result<Self, PackageArchiveError> {
        let reader = regia_asset::PakReader::open(path)
            .map_err(|e| PackageArchiveError::Bad(format!("{}: {e}", path.display())))?;
        reader.set_zero_copy(false);
        let mut paths = std::collections::BTreeMap::new();
        for entry in reader.manifest() {
            if !is_archive_entry_path(&entry.path) {
                return Err(PackageArchiveError::Bad(format!(
                    "the archive lists {:?}, which is not a package path",
                    entry.path
                )));
            }
            if !reader.contains(entry.id) {
                return Err(PackageArchiveError::Bad(format!(
                    "{} is listed but not stored",
                    entry.path
                )));
            }
            if paths.insert(entry.path.clone(), entry.id).is_some() {
                return Err(PackageArchiveError::Bad(format!(
                    "the archive lists {} twice",
                    entry.path
                )));
            }
        }
        if !paths.contains_key(ASSET_PACKAGE_MANIFEST) {
            return Err(PackageArchiveError::NoManifest);
        }
        Ok(Self { reader, paths })
    }

    /// Every stored path (the manifest, the assets and their sidecars), sorted.
    pub fn paths(&self) -> impl Iterator<Item = &str> {
        self.paths.keys().map(String::as_str)
    }

    /// Whether the archive stores `path`.
    #[must_use]
    pub fn contains(&self, path: &str) -> bool {
        self.paths.contains_key(path)
    }

    /// The bytes of `path` (`None`: not stored).
    ///
    /// # Errors
    ///
    /// [`PackageArchiveError::Bad`] when the entry does not read or fails its hash check.
    pub fn read(&self, path: &str) -> Option<Result<Vec<u8>, PackageArchiveError>> {
        let id = *self.paths.get(path)?;
        Some(
            self.reader
                .read_decompressed(id)
                .map_err(|e| PackageArchiveError::Bad(format!("{path}: {e}"))),
        )
    }
}

/// A v1 manifest for tests, fuzzing and the format corpus.
#[must_use]
pub fn fixture_manifest() -> AssetPackageManifest {
    AssetPackageManifest {
        format_version: ASSET_PACKAGE_FORMAT_VERSION,
        roots: vec!["assets/props/crate.prefab.ron".to_string()],
        assets: vec![
            AssetPackageEntry {
                path: "assets/props/crate.glb".to_string(),
                id: Some("5f1d3c9a-0b7e-4c1a-9d0e-2a6b8c4f1e30".to_string()),
                bytes: 1024,
                hash: package_hash(b"crate"),
            },
            AssetPackageEntry {
                path: "assets/props/crate.prefab.ron".to_string(),
                id: None,
                bytes: 96,
                hash: package_hash(b"prefab"),
            },
        ],
        created_utc: Some("2026-11-15T00:00:00Z".to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest_round_trips_and_checks_paths_and_versions() {
        let manifest = fixture_manifest();
        let text = manifest.to_ron().expect("ron");
        assert_eq!(AssetPackageManifest::from_ron(&text).expect("parse"), manifest);
        let newer = text.replace("format_version: 1", "format_version: 2");
        assert_eq!(
            AssetPackageManifest::from_ron(&newer).map_err(|e| e.code()),
            Err("pkg_version")
        );
        for bad in [
            "assets/../secret.ron",
            "/etc/passwd",
            "props/crate.glb",
            "assets/a\\\\b.png", // RON text `a\\b`: one backslash in the parsed path
            "C:/x",
        ] {
            let edited = text.replace("assets/props/crate.glb", bad);
            assert_eq!(
                AssetPackageManifest::from_ron(&edited).map_err(|e| e.code()),
                Err("pkg_bad_path"),
                "{bad}"
            );
        }
        assert_eq!(
            AssetPackageManifest::from_ron("(nonsense").map_err(|e| e.code()),
            Err("pkg_bad_manifest")
        );
        assert!(asset_package_schema_fingerprint().contains("format_version"));
        assert_eq!(package_hash(b""), "cbf29ce484222325");
    }

    /// Cut and byte-flipped manifests are refused with an error, never a panic (the fuzz coverage of
    /// the `assetpkg` format; `regia_agent/tests/fuzz_targets.rs` names this test).
    #[test]
    fn manifest_survives_mutation() {
        let text = fixture_manifest().to_ron().expect("ron");
        let bytes = text.as_bytes();
        let mut state: u64 = 0x5eed_7788;
        for round in 0..2000 {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            let mut mutated = bytes.to_vec();
            let at = (state as usize) % mutated.len();
            match round % 3 {
                0 => mutated.truncate(at),
                1 => mutated[at] = (state >> 32) as u8,
                _ => mutated.insert(at, b'"'),
            }
            if let Ok(text) = std::str::from_utf8(&mutated) {
                let _ = AssetPackageManifest::from_ron(text);
            }
        }
    }

    #[test]
    fn package_archive_round_trips_every_file_and_refuses_foreign_paths() {
        let mut files = std::collections::BTreeMap::new();
        files.insert(
            ASSET_PACKAGE_MANIFEST.to_string(),
            fixture_manifest().to_ron().expect("ron").into_bytes(),
        );
        files.insert("assets/props/crate.glb".to_string(), vec![7u8; 300_000]);
        files.insert("assets/props/crate.glb.meta".to_string(), b"(id: 1)".to_vec());
        files.insert("assets/empty.bin".to_string(), Vec::new());
        let bytes = encode_package_archive(&files).expect("encode");
        assert_eq!(encode_package_archive(&files).expect("again"), bytes);
        let dir = regia_test_utils::unique_temp_dir("pkg-archive");
        let path = dir.join("props.assetpkg.fpak");
        std::fs::write(&path, &bytes).expect("write");
        assert!(is_archive_path(&path));
        assert!(!is_archive_path(&dir));
        let archive = PackageArchive::open(&path).expect("open");
        assert_eq!(
            archive.paths().collect::<Vec<_>>(),
            files.keys().map(String::as_str).collect::<Vec<_>>()
        );
        for (rel, data) in &files {
            assert_eq!(&archive.read(rel).expect("stored").expect("read"), data, "{rel}");
        }
        assert!(archive.read("assets/missing.png").is_none());

        let mut foreign = files.clone();
        foreign.insert("../escape.txt".to_string(), b"x".to_vec());
        assert_eq!(
            encode_package_archive(&foreign).map_err(|e| e.code()),
            Err("pkg_bad_archive")
        );
        let mut no_manifest = files.clone();
        no_manifest.remove(ASSET_PACKAGE_MANIFEST);
        let path = dir.join("bare.fpak");
        std::fs::write(&path, encode_package_archive(&no_manifest).expect("encode")).expect("write");
        assert_eq!(
            PackageArchive::open(&path).map(|_| ()).map_err(|e| e.code()),
            Err("pkg_no_manifest")
        );
        let path = dir.join("junk.fpak");
        std::fs::write(&path, b"not an archive").expect("write");
        assert_eq!(
            PackageArchive::open(&path).map(|_| ()).map_err(|e| e.code()),
            Err("pkg_bad_archive")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
