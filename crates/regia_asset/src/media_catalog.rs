// SPDX-License-Identifier: MPL-2.0
//! The media catalog (`config/media_catalog.ron`, format `media-catalog` v1;
//! `docs/formats/media-catalog-ron.md`, ADR-16868): what media a project has, and where a file that
//! was moved outside the editor went.
//!
//! For each media file under the project's watched folders the catalog records the path, the
//! content key (BLAKE3 of the bytes) and the size. A [`scan_project`] brings it up to date: new
//! files are added, files that are gone are marked missing and stay listed. [`relink_project`] then
//! looks for each missing file among the present ones, by content key first and by name and size
//! second, and points the old path at the file it finds.
//!
//! - **Paths are checked twice.** A catalog that names a path the project path rules refuse
//!   ([`regia_core::project_path`]) does not load at all; a scan resolves links, so one that leads
//!   out of the project is reported and never read.
//! - **A scan never relinks.** It only writes the catalog. Relinking edits references and is always
//!   asked for.
//! - **Name and size are weak evidence.** Two uncompressed images of one resolution have one size.
//!   A match by name and size must therefore be a file that turned up after the loss
//!   ([`Media::after_loss`]) and must be the only one. A copy with another name and other bytes is
//!   never taken.
//!
//! These content keys identify bytes. The content keys of the asset pipeline that seal a pak are a
//! different thing.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use regia_core::project_path::{self, ProjectPathError};
use regia_core::regular_file;
use serde::{Deserialize, Serialize};

mod relink;
mod scan;
#[cfg(all(feature = "dev-assets", not(target_os = "android")))]
pub mod watch;

pub use relink::{
    AmbiguousMedia, MatchBy, MediaMatch, RelinkReport, RelinkRequest, RelinkedMedia, SidecarOutcome,
    forget_media, relink_project,
};
pub use scan::{MovedMedia, RefusedMedia, ScanReport, scan_project, scan_project_until};

/// Project-relative path of the catalog.
pub const MEDIA_CATALOG_PATH: &str = "config/media_catalog.ron";

/// The `media-catalog` format version this build reads and writes.
pub const MEDIA_CATALOG_FORMAT_VERSION: u32 = 1;

/// The largest catalog this build reads or writes, in bytes.
pub const MAX_MEDIA_CATALOG_BYTES: usize = 64 * 1024 * 1024;

/// The folder every project reference starts in; watched folders are this folder or inside it.
const ASSETS: &str = "assets";

/// File extensions the catalog calls media, lowercase: images, models, audio, video, fonts and
/// light data. Text assets the engine itself writes are not media.
pub const MEDIA_EXTENSIONS: &[&str] = &[
    "png", "jpg", "jpeg", "tga", "bmp", "dds", "ktx2", "hdr", "exr", "webp", "tif", "tiff", "psd", "svg",
    "glb", "gltf", "fbx", "obj", "usd", "usda", "usdc", "usdz", "vdb", "wav", "ogg", "flac", "mp3", "opus",
    "webm", "mp4", "mkv", "mov", "ivf", "ttf", "otf", "ies", "cube",
];

/// Whether `path` names a media file, by its extension (case is ignored).
#[must_use]
pub fn is_media(path: &Path) -> bool {
    path.extension().and_then(|e| e.to_str()).is_some_and(|ext| {
        MEDIA_EXTENSIONS
            .iter()
            .any(|known| ext.eq_ignore_ascii_case(known))
    })
}

/// One media file as stored on disk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MediaEntry {
    /// Project-relative path (`assets/…`).
    pub path: String,
    /// The content key: BLAKE3 of the file's bytes, 64 lowercase hex digits.
    pub key: String,
    /// Length in bytes.
    pub size: u64,
    /// The last scan did not find the file.
    #[serde(default, skip_serializing_if = "is_false")]
    pub missing: bool,
    /// See [`Media::after_loss`].
    #[serde(default, skip_serializing_if = "is_false")]
    pub after_loss: bool,
}

/// The on-disk shape of [`MEDIA_CATALOG_PATH`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MediaCatalogFile {
    /// [`MEDIA_CATALOG_FORMAT_VERSION`].
    pub format_version: u32,
    /// The watched folders (`assets` or folders under it), sorted.
    #[serde(default)]
    pub folders: Vec<String>,
    /// The media, sorted by path.
    #[serde(default)]
    pub media: Vec<MediaEntry>,
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// Why a catalog could not be read, changed or saved. [`MediaCatalogError::code`] is a stable
/// lowercase code.
#[derive(Debug, thiserror::Error)]
pub enum MediaCatalogError {
    /// The text is not a catalog this build reads.
    #[error("media catalog: {0}")]
    Invalid(String),
    /// A path fails the project path rules.
    #[error("media catalog path {path:?}: {reason}")]
    Path {
        /// The path as given.
        path: String,
        /// The rule it breaks.
        reason: ProjectPathError,
    },
    /// A path is well formed but not under `assets/`.
    #[error("media catalog path {path:?}: only assets/ and folders under it hold media")]
    OutsideAssets {
        /// The path as given.
        path: String,
    },
    /// A file could not be read.
    #[error("cannot read {path}: {message}")]
    Read {
        /// The file.
        path: String,
        /// The OS error.
        message: String,
    },
    /// A file could not be written.
    #[error("cannot write {path}: {message}")]
    Write {
        /// The file.
        path: String,
        /// The OS error.
        message: String,
    },
    /// The redirect table does not load, so a relink could not be recorded.
    #[error(transparent)]
    Redirects(crate::redirects::RedirectsError),
    /// Another scan or relink of the project is running in this process.
    #[error("the project's media is being scanned; try again when the scan is done")]
    Busy,
    /// The scan was stopped before it finished; nothing was written.
    #[error("the scan was stopped")]
    Stopped,
    /// The path is not in the catalog.
    #[error("{path:?} is not in the media catalog")]
    Unknown {
        /// The path.
        path: String,
    },
    /// The path is in the catalog and its file is there.
    #[error("{path:?} is not missing")]
    NotMissing {
        /// The path.
        path: String,
    },
    /// The file to relink to is not a present file of the catalog.
    #[error("{path:?} is not a present file of the media catalog")]
    Target {
        /// The path.
        path: String,
    },
}

impl MediaCatalogError {
    /// A stable lowercase protocol code.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::Invalid(_) => "media_catalog_invalid",
            Self::Path { .. } | Self::OutsideAssets { .. } => "media_path_refused",
            Self::Read { .. } => "media_catalog_unreadable",
            Self::Write { .. } => "media_write_failed",
            Self::Redirects(_) => "redirects_invalid",
            Self::Busy | Self::Stopped => "media_catalog_busy",
            Self::Unknown { .. } => "media_unknown",
            Self::NotMissing { .. } => "media_not_missing",
            Self::Target { .. } => "media_target_unknown",
        }
    }

    /// For a refused path, the rule it breaks: a [`ProjectPathError::code`], or
    /// `path_outside_assets`.
    #[must_use]
    pub fn path_reason(&self) -> Option<&'static str> {
        match self {
            Self::Path { reason, .. } => Some(reason.code()),
            Self::OutsideAssets { .. } => Some("path_outside_assets"),
            _ => None,
        }
    }
}

/// One media file of a [`MediaCatalog`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Media {
    /// The content key: BLAKE3 of the file's bytes.
    pub key: blake3::Hash,
    /// Length in bytes.
    pub size: u64,
    /// The last scan did not find the file; key and size are those it had.
    pub missing: bool,
    /// The file turned up while media of the same name and size was missing. Only such a file is
    /// taken for the missing one by name and size: a file that was there before the loss is a
    /// different asset.
    pub after_loss: bool,
}

/// The media catalog of one project. See the module docs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MediaCatalog {
    folders: BTreeSet<String>,
    media: BTreeMap<String, Media>,
}

/// `path` checked and in the form the catalog stores: `/` separators, no `.` segments, `assets` or
/// under it.
///
/// # Errors
/// [`MediaCatalogError::Path`] or [`MediaCatalogError::OutsideAssets`].
pub fn media_path(path: &str) -> Result<String, MediaCatalogError> {
    let checked = project_path::check_relative(path).map_err(|reason| MediaCatalogError::Path {
        path: path.to_string(),
        reason,
    })?;
    let parts: Vec<&str> = checked.iter().filter_map(|part| part.to_str()).collect();
    if parts.first() != Some(&ASSETS) {
        return Err(MediaCatalogError::OutsideAssets {
            path: path.to_string(),
        });
    }
    Ok(parts.join("/"))
}

/// The last part of a catalog path.
fn file_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// Whether `path` is `folder` or inside it (both in catalog form).
fn is_under(path: &str, folder: &str) -> bool {
    path.strip_prefix(folder)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

impl MediaCatalog {
    /// The catalog's file in a project.
    #[must_use]
    pub fn path_in(project_root: &Path) -> PathBuf {
        project_root.join(MEDIA_CATALOG_PATH)
    }

    /// Loads the project's catalog; a missing file is an empty catalog.
    ///
    /// # Errors
    /// The file does not read, is not a catalog of this version, or names a path that fails the
    /// project path rules. Nothing of such a catalog is used.
    pub fn load(project_root: &Path) -> Result<Self, MediaCatalogError> {
        let path = Self::path_in(project_root);
        let read = |message: String| MediaCatalogError::Read {
            path: MEDIA_CATALOG_PATH.to_string(),
            message,
        };
        match path.symlink_metadata() {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(read(e.to_string())),
            Ok(_) => {}
        }
        project_path::check_under_root(project_root, &path).map_err(|e| read(e.to_string()))?;
        let bytes = project_path::read_regular_capped(&path, MAX_MEDIA_CATALOG_BYTES as u64)
            .map_err(|e| read(e.to_string()))?;
        Self::from_ron_bytes(&bytes)
    }

    /// Parses catalog bytes.
    ///
    /// # Errors
    /// Too large, not UTF-8 RON of [`MediaCatalogFile`], another version, a key that is not 64 hex
    /// digits, a path listed twice, or a path that fails the project path rules.
    pub fn from_ron_bytes(bytes: &[u8]) -> Result<Self, MediaCatalogError> {
        let invalid = MediaCatalogError::Invalid;
        if bytes.len() > MAX_MEDIA_CATALOG_BYTES {
            return Err(invalid(format!(
                "{} bytes is over the {MAX_MEDIA_CATALOG_BYTES}-byte limit",
                bytes.len()
            )));
        }
        let text = std::str::from_utf8(bytes).map_err(|e| invalid(e.to_string()))?;
        let version = regia_core::version::peek_ron_version(text).map_err(invalid)?;
        if version != MEDIA_CATALOG_FORMAT_VERSION {
            return Err(MediaCatalogError::Invalid(format!(
                "format_version {version} is not supported (expected {MEDIA_CATALOG_FORMAT_VERSION})"
            )));
        }
        let file: MediaCatalogFile =
            ron::from_str(text).map_err(|e| MediaCatalogError::Invalid(e.to_string()))?;
        let mut catalog = Self::default();
        for folder in &file.folders {
            catalog.folders.insert(media_path(folder)?);
        }
        for entry in file.media {
            let path = media_path(&entry.path)?;
            let key = blake3::Hash::from_hex(&entry.key)
                .map_err(|e| MediaCatalogError::Invalid(format!("{path}: key is not a content key: {e}")))?;
            let media = Media {
                key,
                size: entry.size,
                missing: entry.missing,
                after_loss: entry.after_loss,
            };
            if catalog.media.insert(path.clone(), media).is_some() {
                return Err(MediaCatalogError::Invalid(format!("{path} is listed twice")));
            }
        }
        Ok(catalog)
    }

    /// The catalog as [`MediaCatalogFile`] RON, sorted, ending in a newline.
    ///
    /// # Errors
    /// Serialization failed, or the text is over [`MAX_MEDIA_CATALOG_BYTES`].
    pub fn to_ron_bytes(&self) -> Result<Vec<u8>, MediaCatalogError> {
        let file = MediaCatalogFile {
            format_version: MEDIA_CATALOG_FORMAT_VERSION,
            folders: self.folders.iter().cloned().collect(),
            media: self
                .media
                .iter()
                .map(|(path, media)| MediaEntry {
                    path: path.clone(),
                    key: media.key.to_hex().to_string(),
                    size: media.size,
                    missing: media.missing,
                    after_loss: media.after_loss,
                })
                .collect(),
        };
        let mut text = ron::ser::to_string_pretty(&file, regia_core::ron_pretty())
            .map_err(|e| MediaCatalogError::Invalid(e.to_string()))?;
        text.push('\n');
        if text.len() > MAX_MEDIA_CATALOG_BYTES {
            return Err(MediaCatalogError::Invalid(format!(
                "{} files do not fit in {MAX_MEDIA_CATALOG_BYTES} bytes; watch fewer folders",
                self.media.len()
            )));
        }
        Ok(text.into_bytes())
    }

    /// Writes the project's catalog atomically (temp file and rename). A catalog with no folder and no
    /// media removes the file.
    ///
    /// # Errors
    /// `config/` leads out of the project, or the write failed.
    pub fn save(&self, project_root: &Path) -> Result<(), MediaCatalogError> {
        let write = |message: String| MediaCatalogError::Write {
            path: MEDIA_CATALOG_PATH.to_string(),
            message,
        };
        let path = project_path::resolve_write(project_root, MEDIA_CATALOG_PATH)
            .map_err(|e| write(e.to_string()))?;
        if self.folders.is_empty() && self.media.is_empty() {
            return match std::fs::remove_file(&path) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(write(e.to_string())),
                _ => Ok(()),
            };
        }
        let bytes = self.to_ron_bytes()?;
        let tmp = path.with_extension("ron.new.tmp");
        let written = (|| -> std::io::Result<()> {
            use std::io::Write as _;
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            match std::fs::remove_file(&tmp) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
                _ => {}
            }
            // `create_new`: a link planted at the temp name is not written through.
            regular_file::open_with(&tmp, std::fs::OpenOptions::new().write(true).create_new(true))?
                .write_all(&bytes)?;
            std::fs::rename(&tmp, &path)
        })();
        written.map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            write(e.to_string())
        })
    }

    /// The watched folders, sorted.
    pub fn folders(&self) -> impl Iterator<Item = &str> {
        self.folders.iter().map(String::as_str)
    }

    /// Replaces the watched folders. Media that is under none of them any more leaves the catalog.
    ///
    /// # Errors
    /// A folder fails the path rules; the catalog is unchanged.
    pub fn set_folders<S: AsRef<str>>(&mut self, folders: &[S]) -> Result<(), MediaCatalogError> {
        let folders = folders
            .iter()
            .map(|folder| media_path(folder.as_ref()))
            .collect::<Result<BTreeSet<_>, _>>()?;
        self.media
            .retain(|path, _| folders.iter().any(|folder| is_under(path, folder)));
        self.folders = folders;
        Ok(())
    }

    /// Every media file, sorted by path.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &Media)> {
        self.media.iter().map(|(path, media)| (path.as_str(), media))
    }

    /// The missing media, sorted by path.
    pub fn missing(&self) -> impl Iterator<Item = (&str, &Media)> {
        self.iter().filter(|(_, media)| media.missing)
    }

    /// The media at a catalog path (`assets/…`).
    #[must_use]
    pub fn get(&self, path: &str) -> Option<&Media> {
        self.media.get(path)
    }

    /// How many files the catalog lists, missing ones included.
    #[must_use]
    pub fn len(&self) -> usize {
        self.media.len()
    }

    /// True when the catalog lists no file.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.media.is_empty()
    }
}

/// The serde shape of `config/media_catalog.ron` for `cargo xtask check-formats`.
#[must_use]
pub fn media_catalog_schema_fingerprint() -> String {
    regia_core::schema::join_field_lists(&[
        regia_core::schema::serde_field_names::<MediaCatalogFile>(),
        regia_core::schema::serde_field_names::<MediaEntry>(),
    ])
}

/// `config/media_catalog.ron` is at its first version: no migration steps.
#[must_use]
pub fn media_catalog_migration_sources() -> Vec<u32> {
    Vec::new()
}
