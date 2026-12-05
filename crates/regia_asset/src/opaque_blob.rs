// SPDX-License-Identifier: MPL-2.0
//! Opaque blob descriptors (`.blob.ron`, `docs/formats/opaque-blob.md`): a cook input that carries
//! a project-made file into the cooked cache and a chunk pak as it is.
//!
//! The cook reads the descriptor's `source` file (a project-relative path), wraps its bytes in an
//! FCKD cooked file whose id is the descriptor's `.meta` id, and lists it in the manifest under
//! `path` (the source path when empty). A non-empty `chunk` places the entry in that chunk
//! whatever the chunk rules select, through the [`COOK_CHUNK_TAG`] registry tag. With
//! `compress: false` the entry's type path is [`OPAQUE_BLOB_STORED_TYPE_PATH`], which the pak
//! writer always stores raw, so a reader can map it without decompressing.

use std::path::Path;

use serde::{Deserialize, Serialize};

/// Current `.blob.ron` format version.
pub const OPAQUE_BLOB_FORMAT_VERSION: u32 = 1;

/// File-name suffix of a descriptor.
pub const OPAQUE_BLOB_SUFFIX: &str = ".blob.ron";

/// Importer name recorded in the asset database and the registry's `importer` tag.
pub const OPAQUE_BLOB_IMPORTER: &str = "opaque_blob";

/// Type path of an opaque entry the pak writer may lz4-compress (`compress: true`).
pub const OPAQUE_BLOB_TYPE_PATH: &str = "regia_asset::OpaqueBlob";

/// Type path of an opaque entry the pak writer always stores raw (`compress: false`).
pub const OPAQUE_BLOB_STORED_TYPE_PATH: &str = "regia_asset::OpaqueBlobStored";

/// Registry tag key naming the chunk a descriptor declares; chunk assignment places the asset in
/// that chunk before any rule is consulted.
pub const COOK_CHUNK_TAG: &str = "cook_chunk";

/// Largest descriptor file the cook reads, in bytes.
pub const MAX_DESCRIPTOR_BYTES: usize = 64 * 1024;

fn default_version() -> u32 {
    OPAQUE_BLOB_FORMAT_VERSION
}

fn default_compress() -> bool {
    true
}

/// One `.blob.ron` descriptor.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OpaqueBlobDesc {
    /// Format version ([`OPAQUE_BLOB_FORMAT_VERSION`] when omitted).
    #[serde(default = "default_version")]
    pub format_version: u32,
    /// The file to carry, relative to the project root (`/`-separated, no `..`).
    pub source: String,
    /// The manifest path of the entry; empty means the same as `source`. Must not be under
    /// `assets/` (those paths belong to cooked sources).
    #[serde(default)]
    pub path: String,
    /// Whether the pak writer may lz4-compress the entry (`true` when omitted).
    #[serde(default = "default_compress")]
    pub compress: bool,
    /// The chunk the entry ships in; empty leaves it to the chunk rules.
    #[serde(default)]
    pub chunk: String,
}

/// Why a descriptor is rejected. [`OpaqueBlobError::code`] is the stable lowercase code.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum OpaqueBlobError {
    /// The file is larger than [`MAX_DESCRIPTOR_BYTES`], not UTF-8 or not valid RON for the format.
    #[error("opaque_blob_parse: {0}")]
    Parse(String),
    /// `format_version` is 0 or newer than this build reads.
    #[error("opaque_blob_version: format_version {0} is not supported (this build reads 1)")]
    Version(u32),
    /// `source` or `path` is not a canonical project-relative path.
    #[error("opaque_blob_bad_path: {field} {value:?} {problem}")]
    BadPath {
        /// `source` or `path`.
        field: &'static str,
        /// The value as written.
        value: String,
        /// What is wrong with it.
        problem: String,
    },
    /// The manifest path is under `assets/`.
    #[error(
        "opaque_blob_path_in_assets: path {0:?} is under assets/, which holds cooked sources; use a path outside it"
    )]
    PathInAssets(String),
    /// `chunk` is not a valid chunk name.
    #[error("opaque_blob_bad_chunk: chunk {chunk:?} {problem}")]
    BadChunk {
        /// The chunk as written.
        chunk: String,
        /// What is wrong with it.
        problem: &'static str,
    },
}

impl OpaqueBlobError {
    /// Stable lowercase error code.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::Parse(_) => "opaque_blob_parse",
            Self::Version(_) => "opaque_blob_version",
            Self::BadPath { .. } => "opaque_blob_bad_path",
            Self::PathInAssets(_) => "opaque_blob_path_in_assets",
            Self::BadChunk { .. } => "opaque_blob_bad_chunk",
        }
    }
}

/// Checks that `value` is a canonical project-relative path: what
/// [`regia_core::project_path::check_relative`] accepts, written with `/` separators, without `.`
/// or empty segments, and without `#` (the sub-asset separator of manifest paths).
fn check_path(field: &'static str, value: &str) -> Result<(), OpaqueBlobError> {
    let bad = |problem: String| OpaqueBlobError::BadPath {
        field,
        value: value.to_string(),
        problem,
    };
    regia_core::project_path::check_relative(value).map_err(|e| bad(e.to_string()))?;
    if value.contains('\\') {
        return Err(bad("must use `/` separators".into()));
    }
    if value.contains('#') {
        return Err(bad("must not contain `#`".into()));
    }
    if value.split('/').any(|seg| seg.is_empty() || seg == ".") {
        return Err(bad("must not have empty or `.` segments".into()));
    }
    Ok(())
}

impl OpaqueBlobDesc {
    /// Parses and validates a descriptor.
    ///
    /// # Errors
    /// [`OpaqueBlobError`] for an oversized, unreadable or invalid descriptor.
    pub fn from_ron(bytes: &[u8]) -> Result<Self, OpaqueBlobError> {
        if bytes.len() > MAX_DESCRIPTOR_BYTES {
            return Err(OpaqueBlobError::Parse(format!(
                "descriptor is {} bytes; the limit is {MAX_DESCRIPTOR_BYTES}",
                bytes.len()
            )));
        }
        let text =
            std::str::from_utf8(bytes).map_err(|e| OpaqueBlobError::Parse(format!("not UTF-8: {e}")))?;
        // A newer descriptor may have a shape this build cannot parse: name its version first.
        // Without the key the full parse decides (`format_version` defaults to 1).
        if let Ok(version) = regia_core::version::peek_ron_version(text)
            && version > OPAQUE_BLOB_FORMAT_VERSION
        {
            return Err(OpaqueBlobError::Version(version));
        }
        let desc: Self = ron::from_str(text).map_err(|e| OpaqueBlobError::Parse(e.to_string()))?;
        desc.validate()?;
        Ok(desc)
    }

    /// Checks the version, both paths and the chunk name.
    ///
    /// # Errors
    /// The first rule the descriptor breaks.
    pub fn validate(&self) -> Result<(), OpaqueBlobError> {
        if self.format_version == 0 || self.format_version > OPAQUE_BLOB_FORMAT_VERSION {
            return Err(OpaqueBlobError::Version(self.format_version));
        }
        check_path("source", &self.source)?;
        if !self.path.is_empty() {
            check_path("path", &self.path)?;
        }
        let path = self.manifest_path();
        let first = path.split('/').next().unwrap_or(path);
        if first.eq_ignore_ascii_case("assets") {
            return Err(OpaqueBlobError::PathInAssets(path.to_string()));
        }
        if !self.chunk.is_empty() {
            crate::content::validate_chunk_name(&self.chunk).map_err(|problem| {
                OpaqueBlobError::BadChunk {
                    chunk: self.chunk.clone(),
                    problem,
                }
            })?;
        }
        Ok(())
    }

    /// The manifest path of the entry: `path`, or `source` when `path` is empty.
    #[must_use]
    pub fn manifest_path(&self) -> &str {
        if self.path.is_empty() {
            &self.source
        } else {
            &self.path
        }
    }

    /// The entry's type path: [`OPAQUE_BLOB_TYPE_PATH`], or [`OPAQUE_BLOB_STORED_TYPE_PATH`] with
    /// `compress: false`.
    #[must_use]
    pub fn type_path(&self) -> &'static str {
        if self.compress {
            OPAQUE_BLOB_TYPE_PATH
        } else {
            OPAQUE_BLOB_STORED_TYPE_PATH
        }
    }

    /// The declared chunk, if any.
    #[must_use]
    pub fn chunk(&self) -> Option<&str> {
        (!self.chunk.is_empty()).then_some(self.chunk.as_str())
    }
}

/// Whether `path` names a `.blob.ron` descriptor (suffix matched case-insensitively).
#[must_use]
pub fn is_opaque_blob(path: &Path) -> bool {
    path.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
        n.len() > OPAQUE_BLOB_SUFFIX.len() && n.to_ascii_lowercase().ends_with(OPAQUE_BLOB_SUFFIX)
    })
}

/// Versions with a registered migration step into the current one (none: version 1 is the first).
#[must_use]
pub fn opaque_blob_migration_sources() -> Vec<u32> {
    Vec::new()
}

/// Serde field-list fingerprint of `.blob.ron` (for `cargo xtask check-formats`).
#[must_use]
pub fn opaque_blob_schema_fingerprint() -> String {
    regia_core::schema::join_field_lists(&[regia_core::schema::serde_field_names::<OpaqueBlobDesc>()])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> Result<OpaqueBlobDesc, OpaqueBlobError> {
        OpaqueBlobDesc::from_ron(text.as_bytes())
    }

    #[test]
    fn defaults_fill_version_path_compress_and_chunk() {
        let d = parse(r#"(source: "data/maps/m1/terrain.tpak")"#).expect("parses");
        assert_eq!(d.format_version, 1);
        assert_eq!(d.manifest_path(), "data/maps/m1/terrain.tpak");
        assert!(d.compress);
        assert_eq!(d.chunk(), None);
        assert_eq!(d.type_path(), OPAQUE_BLOB_TYPE_PATH);
    }

    #[test]
    fn stored_entry_with_path_and_chunk() {
        let d = parse(
            r#"(format_version: 1, source: "raw/t.tpak", path: "data/maps/m1/t.tpak", compress: false, chunk: "map_m1")"#,
        )
        .expect("parses");
        assert_eq!(d.manifest_path(), "data/maps/m1/t.tpak");
        assert_eq!(d.type_path(), OPAQUE_BLOB_STORED_TYPE_PATH);
        assert_eq!(d.chunk(), Some("map_m1"));
    }

    #[test]
    fn rejections_carry_their_codes() {
        let cases = [
            (r#"(source: "a.bin", extra: 1)"#, "opaque_blob_parse"),
            (r#"(format_version: 2, source: "a.bin")"#, "opaque_blob_version"),
            (r#"(format_version: 0, source: "a.bin")"#, "opaque_blob_version"),
            (r#"(source: "../a.bin")"#, "opaque_blob_bad_path"),
            (r#"(source: "/abs/a.bin")"#, "opaque_blob_bad_path"),
            (r#"(source: "a\\b.bin")"#, "opaque_blob_bad_path"),
            (r#"(source: "a//b.bin")"#, "opaque_blob_bad_path"),
            (r#"(source: "a.bin", path: "x/./y")"#, "opaque_blob_bad_path"),
            (r#"(source: "a.bin", path: "x#y")"#, "opaque_blob_bad_path"),
            (r#"(source: "assets/a.bin")"#, "opaque_blob_path_in_assets"),
            (
                r#"(source: "a.bin", path: "Assets/x.bin")"#,
                "opaque_blob_path_in_assets",
            ),
            (r#"(source: "a.bin", chunk: "Map")"#, "opaque_blob_bad_chunk"),
        ];
        for (text, code) in cases {
            let err = parse(text).expect_err(text);
            assert_eq!(err.code(), code, "{text}: {err}");
            assert!(err.to_string().starts_with(code), "{err}");
        }
    }

    #[test]
    fn oversized_descriptor_is_a_parse_error() {
        let big = vec![b' '; MAX_DESCRIPTOR_BYTES + 1];
        assert_eq!(
            OpaqueBlobDesc::from_ron(&big).expect_err("too big").code(),
            "opaque_blob_parse"
        );
    }

    #[test]
    fn suffix_detection() {
        assert!(is_opaque_blob(Path::new("assets/maps/t.blob.ron")));
        assert!(is_opaque_blob(Path::new("assets/T.BLOB.RON")));
        assert!(!is_opaque_blob(Path::new("assets/.blob.ron")));
        assert!(!is_opaque_blob(Path::new("assets/t.ron")));
    }
}
