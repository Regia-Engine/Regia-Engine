// SPDX-License-Identifier: MPL-2.0
//! The polygon-modeling document's saved form (`.model.ron`, format `modeling-document` v2; spec 127
//! § 4, § 5.9 and § 6; ADR-10315, ADR-10789, ADR-14893).
//!
//! The editor's open modeling document (`ModelingDocument`, spec 127 § 6) holds an
//! [`EditMesh`] plus session state (connectivity cache, selection, dirty flag, revision). This
//! module is the part of it that is written to disk: the mesh, where it came from (its seed
//! provenance) and the `.glb` it last exported to. Selection, undo history and construction
//! history are never saved (spec 127 § 4 and § 12).
//!
//! The format is frozen like every content format (`docs/specs/12-assets.md` § 4a):
//! [`ModelingDocumentFile::from_ron`] peeks `format_version` before the typed parse, refuses a
//! newer or older version and refuses unknown fields (naming them); the canonical writer
//! [`ModelingDocumentFile::to_ron`] round-trips every `f32` bit. A shape change is a version bump
//! with a migrator in [`migrate_modeling_document_ron`].
//!
//! The § 5.9 seeds that need no editor live here too: [`seed_primitive`] (the `regia_gen`
//! primitives, each under [`MAX_SEED_TRIANGLES`]) and [`seed_from_gltf`] (an imported glTF's
//! triangles with one material slot per glTF material; skinned and morph-target meshes are
//! refused with [`codes::SKINNED_REFUSED`]). The "from blockout" seed runs the editor's brush bake
//! and belongs to the editor document.
//!
//! The § 10 export writes the mesh as a GLB with [`model_glb`] (one primitive per material slot,
//! the glTF material index equal to the slot, flat normals, UV0 when present), and
//! [`ModelWeldedForm`] is what an export and a re-import through [`seed_from_gltf`] keep
//! (§ 10.4: vertex sharing and normals are not part of it).
//!
//! ```
//! use regia_asset_pipeline::modeling_document::{ModelingDocumentFile, PrimitiveShape, seed_primitive};
//!
//! let doc = seed_primitive(PrimitiveShape::Box, [1.0, 2.0, 1.0])?;
//! let text = doc.to_ron()?;
//! assert_eq!(ModelingDocumentFile::from_ron(&text)?, doc);
//! # Ok::<(), regia_asset_pipeline::modeling_document::ModelingDocumentError>(())
//! ```

use std::collections::BTreeSet;
use std::fmt;
use std::path::Path;

use regia_core::math::{Mat4, Vec3};
use regia_gen::edit::{EditMesh, MAX_MATERIAL};
use regia_gen::{AnnulusOptions, CylinderOptions, Frame, GenError, MAX_VERTICES, SweepRect, TubeOptions};
use serde::{Deserialize, Serialize};

use crate::gltf_write::{GlbMaterial, GlbMesh, GlbNode, GlbPrimitive, GlbScene};

/// The format's name in `check-formats`, `format-hashes.ron` and `regia upgrade-project`.
pub const MODELING_DOCUMENT_FORMAT: &str = "modeling-document";

/// The version this build writes and reads.
pub const MODELING_DOCUMENT_FORMAT_VERSION: u32 = 2;

/// The file suffix of a saved modeling document.
pub const MODELING_DOCUMENT_SUFFIX: &str = ".model.ron";

/// The largest text [`ModelingDocumentFile::from_ron`] reads (256 MiB; a document at the kernel's
/// 4 M-vertex limit is larger and is refused with [`codes::LIMIT_REACHED`]).
pub const MAX_MODELING_DOCUMENT_TEXT_BYTES: usize = 256 << 20;

/// Every primitive seed has fewer triangles than this (spec 127 § 5.9).
pub const MAX_SEED_TRIANGLES: usize = 4096;

/// The longest seed name (blockout group, asset) or export path, in bytes; a longer one is
/// [`codes::INVALID_INPUT`].
pub const MAX_MODELING_NAME_BYTES: usize = 1024;

/// Maximum UV channels supported on a modeling document and glTF export (`TEXCOORD_0`..`TEXCOORD_7`).
pub const MAX_UV_CHANNELS: usize = 8;

/// Per-vertex `[u, v]` coordinates for one UV channel.
pub type UvChannel = Vec<[f32; 2]>;

/// One primitive's vertex count paired with its optional `TEXCOORD_0..` channels.
type PrimitiveUvParts = (usize, Vec<Option<UvChannel>>);

/// Error codes (lowercase ASCII, digits and `_`; the editor's agent surface reports them as they
/// are).
pub mod codes {
    /// The file's `format_version` is newer than this build reads.
    pub const NEWER_FORMAT: &str = "model_newer_format";
    /// The text did not read: RON syntax, a missing or unknown field, a wrong type, or a version
    /// that was never written.
    pub const PARSE_FAILED: &str = "model_parse_failed";
    /// The document read but breaks a rule: an index out of range, a slot above 255, a non-finite
    /// value, a bad seed or export path (spec 127 § 11 `model_invalid_input`).
    pub const INVALID_INPUT: &str = "model_invalid_input";
    /// A size limit: vertices, triangles, text bytes, a material slot above 255 in a seed asset
    /// (spec 127 § 11 `model_limit_reached`).
    pub const LIMIT_REACHED: &str = "model_limit_reached";
    /// A seed asset is skinned or has morph targets (spec 127 § 5.9 `model_skinned_refused`).
    pub const SKINNED_REFUSED: &str = "model_skinned_refused";
}

/// A saved modeling document (`.model.ron`, `modeling-document` v2).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelingDocumentFile {
    /// [`MODELING_DOCUMENT_FORMAT_VERSION`].
    pub format_version: u32,
    /// Where the document came from (spec 127 § 5.9).
    pub seed: ModelSeed,
    /// The project-relative `.glb` the document last exported to (`assets/…`), which autosave may
    /// rewrite (spec 127 § 6); `None` before the first explicit export.
    pub export: Option<String>,
    /// The mesh (positions, UV0, triangles, material slots).
    pub mesh: ModelMesh,
    /// Additional UV channels beyond UV0 (`TEXCOORD_1..`, up to `MAX_UV_CHANNELS - 1` extra sets).
    /// Each channel has length `mesh.positions.len()` and finite `[u, v]` coordinates; requires
    /// UV0 (`mesh.uvs`) to be populated when non-empty.
    pub extra_uvs: Vec<UvChannel>,
    /// Canonical UV seam edges as `[a, b]` vertex index pairs (`a < b`, both in range).
    pub uv_seams: Vec<[u32; 2]>,
}

/// Format version 1 of `.model.ron` (no `extra_uvs` or `uv_seams`), migrated transparently to v2
/// on load (ADR-14893).
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
struct ModelingDocumentFileV1 {
    format_version: u32,
    seed: ModelSeed,
    export: Option<String>,
    mesh: ModelMesh,
}

/// The saved mesh: the fields of [`EditMesh`], frozen here so a kernel change cannot change the
/// saved bytes without a version bump (the conversions name every field).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelMesh {
    /// Vertex positions in object space, metres.
    pub positions: Vec<[f32; 3]>,
    /// UV0 per vertex; empty when the document has no UVs.
    pub uvs: Vec<[f32; 2]>,
    /// Triangles as index triples, counter-clockwise seen from outside.
    pub triangles: Vec<[u32; 3]>,
    /// Material slot per triangle (`0..=255`).
    pub materials: Vec<u32>,
}

impl From<EditMesh> for ModelMesh {
    fn from(mesh: EditMesh) -> Self {
        let EditMesh {
            positions,
            uvs,
            triangles,
            materials,
        } = mesh;
        Self {
            positions,
            uvs,
            triangles,
            materials,
        }
    }
}

impl From<ModelMesh> for EditMesh {
    fn from(mesh: ModelMesh) -> Self {
        let ModelMesh {
            positions,
            uvs,
            triangles,
            materials,
        } = mesh;
        Self {
            positions,
            uvs,
            triangles,
            materials,
        }
    }
}

/// Where a document came from (spec 127 § 5.9). Provenance only: the mesh is the document; a seed
/// is never re-run on load.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum ModelSeed {
    /// No seed: an empty document.
    Empty,
    /// A `regia_gen` primitive ([`seed_primitive`]).
    Primitive {
        /// Which primitive.
        shape: PrimitiveShape,
        /// Its full extents along X, Y and Z, metres (each finite and `> 0`).
        size: [f32; 3],
    },
    /// The editor's brush blockout bake of one group (ADR-7809).
    Blockout {
        /// The blockout group's name.
        group: String,
    },
    /// An imported glTF asset ([`seed_from_gltf`]).
    Asset {
        /// The asset's project path or id.
        asset: String,
    },
}

/// The primitive seeds of spec 127 § 5.9.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PrimitiveShape {
    /// A box (`regia_gen::rounded_box` with radius 0, one quad per face).
    Box,
    /// A box with rounded edges (radius a quarter of the smallest half extent, 8 quads per face
    /// edge).
    RoundedBox,
    /// A closed cylinder along Z (32 sides, both caps).
    Cylinder,
    /// A flat ring in the XY plane (inner radius half the outer, 32 sides).
    Annulus,
    /// An open tube along Z (16 sides, 8 steps).
    Tube,
    /// A rounded rectangle swept along Z (4 segments per corner, 8 steps).
    SweepRoundedRect,
}

impl PrimitiveShape {
    /// Every shape, in declaration order.
    pub const ALL: [Self; 6] = [
        Self::Box,
        Self::RoundedBox,
        Self::Cylinder,
        Self::Annulus,
        Self::Tube,
        Self::SweepRoundedRect,
    ];

    /// The snake-case name the editor's `seed` parameter uses (`box`, `rounded_box`, …).
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Box => "box",
            Self::RoundedBox => "rounded_box",
            Self::Cylinder => "cylinder",
            Self::Annulus => "annulus",
            Self::Tube => "tube",
            Self::SweepRoundedRect => "sweep_rounded_rect",
        }
    }

    /// The shape named `name` ([`PrimitiveShape::name`]).
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|s| s.name() == name)
    }
}

/// Why a document did not read, write, validate or seed.
#[derive(Clone, Debug, PartialEq, thiserror::Error)]
pub enum ModelingDocumentError {
    /// The text is larger than [`MAX_MODELING_DOCUMENT_TEXT_BYTES`].
    #[error("modeling-document text is {bytes} bytes, more than the {max}-byte cap")]
    TextTooLarge {
        /// The text's size.
        bytes: usize,
        /// The cap.
        max: usize,
    },
    /// `format_version` is newer than this build reads.
    #[error(
        "modeling-document format_version {found} is newer than this build reads (version {supported}): upgrade the engine"
    )]
    NewerFormat {
        /// The file's version.
        found: u32,
        /// [`MODELING_DOCUMENT_FORMAT_VERSION`].
        supported: u32,
    },
    /// `format_version` is below version 1 (never written).
    #[error(
        "modeling-document format_version {found} is not a version this build reads (version {supported})"
    )]
    UnsupportedVersion {
        /// The file's version.
        found: u32,
        /// [`MODELING_DOCUMENT_FORMAT_VERSION`].
        supported: u32,
    },
    /// A field the format does not have. The error names it.
    #[error("modeling-document field `{field}` is unknown{}", in_context(.context))]
    UnknownField {
        /// The unknown field's name.
        field: String,
        /// The struct or variant it appeared in, when the reader knows it.
        context: Option<String>,
        /// The reader's full message.
        detail: String,
    },
    /// Any other reader failure: RON syntax, a missing field, a wrong type.
    #[error("modeling-document parse failed: {0}")]
    Parse(String),
    /// The document read but breaks a rule; `code` is [`codes::INVALID_INPUT`] or
    /// [`codes::LIMIT_REACHED`].
    #[error("modeling-document is invalid: {message}")]
    Invalid {
        /// [`codes::INVALID_INPUT`] or [`codes::LIMIT_REACHED`].
        code: &'static str,
        /// What is wrong.
        message: String,
    },
    /// A seed asset is skinned or has morph targets: an edited skinned mesh cannot round-trip
    /// (spec 127 § 5.9).
    #[error("model seed refused: {0}")]
    SkinnedRefused(String),
    /// The writer failed.
    #[error("modeling-document write failed: {0}")]
    Write(String),
}

fn in_context(context: &Option<String>) -> String {
    context
        .as_ref()
        .map_or_else(String::new, |c| format!(" in `{c}`"))
}

impl ModelingDocumentError {
    /// The error's code (one of [`codes`]).
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::NewerFormat { .. } => codes::NEWER_FORMAT,
            Self::TextTooLarge { .. } => codes::LIMIT_REACHED,
            Self::Invalid { code, .. } => code,
            Self::SkinnedRefused(_) => codes::SKINNED_REFUSED,
            Self::UnsupportedVersion { .. } | Self::UnknownField { .. } | Self::Parse(_) | Self::Write(_) => {
                codes::PARSE_FAILED
            }
        }
    }

    fn invalid(message: impl Into<String>) -> Self {
        Self::Invalid {
            code: codes::INVALID_INPUT,
            message: message.into(),
        }
    }

    fn limit(message: impl Into<String>) -> Self {
        Self::Invalid {
            code: codes::LIMIT_REACHED,
            message: message.into(),
        }
    }
}

impl From<GenError> for ModelingDocumentError {
    fn from(err: GenError) -> Self {
        match err {
            GenError::TooLarge { .. } => Self::limit(err.to_string()),
            other => Self::invalid(other.to_string()),
        }
    }
}

/// `Ok` at the current version; the newer or unsupported error otherwise.
fn version_check(found: u32) -> Result<(), ModelingDocumentError> {
    match found.cmp(&MODELING_DOCUMENT_FORMAT_VERSION) {
        std::cmp::Ordering::Equal => Ok(()),
        std::cmp::Ordering::Greater => Err(ModelingDocumentError::NewerFormat {
            found,
            supported: MODELING_DOCUMENT_FORMAT_VERSION,
        }),
        std::cmp::Ordering::Less => Err(ModelingDocumentError::UnsupportedVersion {
            found,
            supported: MODELING_DOCUMENT_FORMAT_VERSION,
        }),
    }
}

/// Checks a peeked on-disk version (v1 migrates to v2; v2 is current; 0 is unsupported; >2 is newer).
fn readable_version_check(found: u32) -> Result<u32, ModelingDocumentError> {
    match found {
        1 | MODELING_DOCUMENT_FORMAT_VERSION => Ok(found),
        v if v > MODELING_DOCUMENT_FORMAT_VERSION => Err(ModelingDocumentError::NewerFormat {
            found: v,
            supported: MODELING_DOCUMENT_FORMAT_VERSION,
        }),
        v => Err(ModelingDocumentError::UnsupportedVersion {
            found: v,
            supported: MODELING_DOCUMENT_FORMAT_VERSION,
        }),
    }
}

fn parse_error(err: &ron::error::SpannedError) -> ModelingDocumentError {
    let detail = err.to_string();
    match &err.code {
        ron::Error::NoSuchStructField { found, outer, .. } => ModelingDocumentError::UnknownField {
            field: found.clone(),
            context: outer.clone(),
            detail,
        },
        _ => ModelingDocumentError::Parse(detail),
    }
}

fn check_name(what: &str, value: &str) -> Result<(), ModelingDocumentError> {
    if value.trim().is_empty() {
        return Err(ModelingDocumentError::invalid(format!("{what} is blank")));
    }
    if value.len() > MAX_MODELING_NAME_BYTES {
        // A name rule, not a size limit: docs/formats/model-ron.md puts an over-long name on
        // `model_invalid_input` with the blank and control-character names.
        return Err(ModelingDocumentError::invalid(format!(
            "{what} is {} bytes, more than {MAX_MODELING_NAME_BYTES}",
            value.len()
        )));
    }
    if value.chars().any(char::is_control) {
        return Err(ModelingDocumentError::invalid(format!(
            "{what} has a control character"
        )));
    }
    Ok(())
}

/// An export path stays a project-relative `.glb` under `assets/` (spec 127 § 10).
fn check_export(path: &str) -> Result<(), ModelingDocumentError> {
    check_name("export", path)?;
    let inside = path.starts_with("assets/")
        && !path.contains('\\')
        && path
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..");
    if !inside {
        return Err(ModelingDocumentError::invalid(format!(
            "export `{path}` is not a relative path inside `assets/`"
        )));
    }
    if !path.ends_with(".glb") {
        return Err(ModelingDocumentError::invalid(format!(
            "export `{path}` is not a `.glb` file"
        )));
    }
    Ok(())
}

fn check_size(size: [f32; 3]) -> Result<(), ModelingDocumentError> {
    if size.iter().all(|v| v.is_finite() && *v > 0.0) {
        Ok(())
    } else {
        Err(ModelingDocumentError::invalid(format!(
            "seed size {size:?} must be finite and > 0 on every axis"
        )))
    }
}

impl ModelingDocumentFile {
    /// A document at the current version with no extra UV channels or seams.
    #[must_use]
    pub fn new(seed: ModelSeed, export: Option<String>, mesh: EditMesh) -> Self {
        Self::new_with_uv(seed, export, mesh, Vec::new(), Vec::new())
    }

    /// A document at the current version carrying `extra_uvs` (`TEXCOORD_1..`) and canonical
    /// `uv_seams`.
    #[must_use]
    pub fn new_with_uv(
        seed: ModelSeed,
        export: Option<String>,
        mesh: EditMesh,
        extra_uvs: Vec<UvChannel>,
        uv_seams: Vec<[u32; 2]>,
    ) -> Self {
        Self {
            format_version: MODELING_DOCUMENT_FORMAT_VERSION,
            seed,
            export,
            mesh: mesh.into(),
            extra_uvs,
            uv_seams,
        }
    }

    /// The mesh as the kernel's document ([`regia_gen::edit`] operations take it).
    #[must_use]
    pub fn edit_mesh(&self) -> EditMesh {
        self.mesh.clone().into()
    }

    /// Checks the rules: the version, the kernel's document rules ([`EditMesh::validate`]: limits,
    /// lengths, index range, slots `0..=255`, finite values), extra UV channels, seam indices, the
    /// seed (a finite positive size, a non-blank group or asset) and the export path.
    ///
    /// # Errors
    ///
    /// [`ModelingDocumentError::NewerFormat`], [`ModelingDocumentError::UnsupportedVersion`] or
    /// [`ModelingDocumentError::Invalid`].
    pub fn validate(&self) -> Result<(), ModelingDocumentError> {
        version_check(self.format_version)?;
        match &self.seed {
            ModelSeed::Empty => {}
            ModelSeed::Primitive { size, .. } => check_size(*size)?,
            ModelSeed::Blockout { group } => check_name("blockout group", group)?,
            ModelSeed::Asset { asset } => check_name("asset", asset)?,
        }
        if let Some(path) = &self.export {
            check_export(path)?;
        }
        self.edit_mesh().validate()?;
        let has_uv0 = !self.mesh.uvs.is_empty();
        if !self.extra_uvs.is_empty() && !has_uv0 {
            return Err(ModelingDocumentError::invalid(
                "extra_uvs requires UV channel 0 (`mesh.uvs`) to be populated",
            ));
        }
        let total_channels = usize::from(has_uv0) + self.extra_uvs.len();
        if total_channels > MAX_UV_CHANNELS {
            return Err(ModelingDocumentError::limit(format!(
                "{total_channels} UV channels exceeds the limit of {MAX_UV_CHANNELS}"
            )));
        }
        let v_count = self.mesh.positions.len();
        for (i, ch) in self.extra_uvs.iter().enumerate() {
            if ch.len() != v_count {
                return Err(ModelingDocumentError::invalid(format!(
                    "extra UV channel {} has {} entries for {} positions",
                    i + 1,
                    ch.len(),
                    v_count
                )));
            }
            if ch.iter().flatten().any(|v| !v.is_finite()) {
                return Err(ModelingDocumentError::invalid(format!(
                    "extra UV channel {} contains a non-finite coordinate",
                    i + 1
                )));
            }
        }
        for &[a, b] in &self.uv_seams {
            if a as usize >= v_count || b as usize >= v_count || a == b {
                return Err(ModelingDocumentError::invalid(format!(
                    "UV seam [{a}, {b}] is invalid for {v_count} positions"
                )));
            }
        }
        Ok(())
    }

    /// Reads and validates `text`. The version is peeked first (ADR-8553): a newer or unsupported
    /// version is refused whatever the rest of the text holds. Version 1 files migrate
    /// transparently to version 2 (empty `extra_uvs` and `uv_seams`, ADR-14893). Unknown fields
    /// are refused, and the error names the field.
    ///
    /// # Errors
    ///
    /// [`ModelingDocumentError::TextTooLarge`], [`ModelingDocumentError::NewerFormat`],
    /// [`ModelingDocumentError::UnsupportedVersion`], [`ModelingDocumentError::UnknownField`],
    /// [`ModelingDocumentError::Parse`] or [`ModelingDocumentError::Invalid`].
    pub fn from_ron(text: &str) -> Result<Self, ModelingDocumentError> {
        let _span = tracing::debug_span!("regia_asset_pipeline::modeling_document::from_ron").entered();
        if text.len() > MAX_MODELING_DOCUMENT_TEXT_BYTES {
            return Err(ModelingDocumentError::TextTooLarge {
                bytes: text.len(),
                max: MAX_MODELING_DOCUMENT_TEXT_BYTES,
            });
        }
        // A peek that fails (not a map, no version) falls through to the typed parse, whose error
        // is the precise one.
        let version = match regia_core::version::peek_ron_version(text) {
            Ok(found) => Some(readable_version_check(found)?),
            Err(_) => None,
        };
        let doc = if version == Some(1) {
            let v1: ModelingDocumentFileV1 = ron::from_str(text).map_err(|e| parse_error(&e))?;
            if v1.format_version != 1 {
                return Err(ModelingDocumentError::UnsupportedVersion {
                    found: v1.format_version,
                    supported: MODELING_DOCUMENT_FORMAT_VERSION,
                });
            }
            Self {
                format_version: MODELING_DOCUMENT_FORMAT_VERSION,
                seed: v1.seed,
                export: v1.export,
                mesh: v1.mesh,
                extra_uvs: Vec::new(),
                uv_seams: Vec::new(),
            }
        } else {
            ron::from_str(text).map_err(|e| parse_error(&e))?
        };
        doc.validate()?;
        Ok(doc)
    }

    /// The canonical text (pretty RON, LF line ends). [`ModelingDocumentFile::from_ron`] of it
    /// returns an equal document to the bit, and writing that again gives the same bytes.
    ///
    /// # Errors
    ///
    /// [`ModelingDocumentError::Write`] when the serializer fails.
    pub fn to_ron(&self) -> Result<String, ModelingDocumentError> {
        let _span = tracing::debug_span!("regia_asset_pipeline::modeling_document::to_ron").entered();
        ron::ser::to_string_pretty(self, regia_core::ron_pretty())
            .map_err(|e| ModelingDocumentError::Write(e.to_string()))
    }
}

impl fmt::Display for PrimitiveShape {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// The `modeling-document` migrator: a file at [`MODELING_DOCUMENT_FORMAT_VERSION`] (v2) that
/// reads is returned unchanged; a v1 file migrates to canonical v2 RON (empty `extra_uvs` and
/// `uv_seams`, ADR-14893); any other version is refused (`docs/specs/12` § 4a).
///
/// # Errors
///
/// The errors of [`ModelingDocumentFile::from_ron`] and [`ModelingDocumentFile::to_ron`].
pub fn migrate_modeling_document_ron(text: &str) -> Result<String, ModelingDocumentError> {
    let doc = ModelingDocumentFile::from_ron(text)?;
    if regia_core::version::peek_ron_version(text) == Ok(MODELING_DOCUMENT_FORMAT_VERSION) {
        return Ok(text.to_owned());
    }
    doc.to_ron()
}

/// The versions [`migrate_modeling_document_ron`] rewrites from (v1 -> v2, ADR-14893).
#[must_use]
pub fn modeling_document_migration_sources() -> Vec<u32> {
    vec![1]
}

/// Serde field-list fingerprint of `modeling-document` (hashed by `cargo xtask check-formats`):
/// the fields of both structs, the seed variants and their payload shapes, the primitive names and
/// the element types of the mesh arrays.
#[must_use]
pub fn modeling_document_schema_fingerprint() -> String {
    use regia_core::schema::{
        join_field_lists, serde_field_names, serde_variant_names, serde_variant_shapes,
    };
    join_field_lists(&[
        serde_field_names::<ModelingDocumentFile>(),
        serde_field_names::<ModelMesh>(),
        serde_variant_names::<ModelSeed>(),
        serde_variant_shapes::<ModelSeed>(),
        serde_variant_names::<PrimitiveShape>(),
        vec![
            "positions:[f32;3]".to_owned(),
            "uvs:[f32;2]".to_owned(),
            "triangles:[u32;3]".to_owned(),
            "materials:u32".to_owned(),
            "size:[f32;3]".to_owned(),
            "export:Option<String>".to_owned(),
            "extra_uvs:Vec<Vec<[f32;2]>>".to_owned(),
            "uv_seams:Vec<[u32;2]>".to_owned(),
        ],
    ])
}

// ---------------------------------------------------------------------------------------------
// Seeds (spec 127 § 5.9).

/// A document seeded from a `regia_gen` primitive whose full extents are `size` (centered on the
/// origin), under [`MAX_SEED_TRIANGLES`]. The mesh has one material slot (0) and the primitive's
/// UVs.
///
/// # Errors
///
/// [`codes::INVALID_INPUT`] for a size that is not finite and `> 0` on every axis (or a size the
/// primitive refuses), [`codes::LIMIT_REACHED`] if a seed would pass the triangle cap.
pub fn seed_primitive(
    shape: PrimitiveShape,
    size: [f32; 3],
) -> Result<ModelingDocumentFile, ModelingDocumentError> {
    let _span = tracing::debug_span!("regia_asset_pipeline::modeling_document::seed_primitive").entered();
    check_size(size)?;
    let half = [size[0] * 0.5, size[1] * 0.5, size[2] * 0.5];
    let radius_xy = half[0].min(half[1]);
    let ends = [[0.0, 0.0, -half[2]], [0.0, 0.0, half[2]]];
    let mesh = match shape {
        PrimitiveShape::Box => regia_gen::rounded_box(&Frame::xyz(), half, 0.0, 1, 1.0)?,
        PrimitiveShape::RoundedBox => {
            let radius = 0.25 * half[0].min(half[1]).min(half[2]);
            regia_gen::rounded_box(&Frame::xyz(), half, radius, 8, 1.0)?
        }
        PrimitiveShape::Cylinder => {
            let frame = Frame {
                origin: [0.0, 0.0, -half[2]],
                ..Frame::xyz()
            };
            regia_gen::cylinder(
                &frame,
                &CylinderOptions {
                    radius: radius_xy,
                    length: size[2],
                    sides: 32,
                    cap: true,
                    bottom_cap: true,
                    ..CylinderOptions::default()
                },
            )?
        }
        PrimitiveShape::Annulus => regia_gen::annulus(
            &Frame::xyz(),
            &AnnulusOptions {
                inner: radius_xy * 0.5,
                outer: radius_xy,
                sides: 32,
                tile: 1.0,
            },
        )?,
        PrimitiveShape::Tube => regia_gen::tube(
            &ends,
            &TubeOptions {
                radius: radius_xy,
                sides: 16,
                steps_per_segment: 8,
                tile: 1.0,
            },
        )?,
        PrimitiveShape::SweepRoundedRect => regia_gen::sweep_rounded_rect(
            &ends,
            &SweepRect {
                half: [half[0], half[1]],
                corner: 0.25 * radius_xy,
                shift: 0.0,
                out: [0.0, 1.0, 0.0],
                corner_segments: 4,
                steps: 8,
                tile: 1.0,
            },
        )?,
    };
    let mesh = EditMesh::from_cpu_mesh(&mesh, 0)?;
    if mesh.triangles.len() >= MAX_SEED_TRIANGLES {
        return Err(ModelingDocumentError::limit(format!(
            "the {shape} seed has {} triangles, not under {MAX_SEED_TRIANGLES}",
            mesh.triangles.len()
        )));
    }
    Ok(ModelingDocumentFile::new(
        ModelSeed::Primitive { shape, size },
        None,
        mesh,
    ))
}

/// A document seeded from the glTF or GLB file at `source` (spec 127 § 5.9 "from asset"), recorded
/// as [`ModelSeed::Asset`] with `asset`.
///
/// Every triangle primitive of the default scene (or the first scene; every root node when the
/// file has no scene) is read with its node's world transform baked in (winding flipped under a
/// mirroring transform; positions under an identity transform are kept bit for bit), in node order
/// then primitive order. A triangle's material slot is its
/// primitive's glTF material index (0 when the primitive has none). UV0 is kept when any primitive
/// has it (zeros on the others). Normals, tangents and colors are dropped (normals are derived,
/// spec 127 § 4). The file is opened with the importer's checks (a hostile file is an error, not
/// a panic).
///
/// # Errors
///
/// [`codes::SKINNED_REFUSED`] when a mesh node has a skin or a primitive has `JOINTS_n`,
/// `WEIGHTS_n` or morph targets; [`codes::LIMIT_REACHED`] above the vertex or triangle limit or for
/// a material index above 255; [`codes::INVALID_INPUT`] when the file does not open, a primitive
/// is not a triangle list or has no positions, or the result breaks a document rule.
pub fn seed_from_gltf(asset: &str, source: &Path) -> Result<ModelingDocumentFile, ModelingDocumentError> {
    seed_from_gltf_with_uv_channels(asset, source).map(|(doc, _)| doc)
}

/// Like [`seed_from_gltf`], and also returns extra UV channels (`TEXCOORD_1`..`TEXCOORD_7`, up to
/// [`MAX_UV_CHANNELS`] total including UV0) parallel to the mesh's positions.
///
/// When any primitive carries a higher `TEXCOORD_k` channel, missing primitives get `[0.0, 0.0]`
/// for that channel and UV0 is zero-filled if absent so channel indices remain dense.
///
/// # Errors
///
/// As [`seed_from_gltf`], plus [`codes::INVALID_INPUT`] if an extra UV coordinate is non-finite.
pub fn seed_from_gltf_with_uv_channels(
    asset: &str,
    source: &Path,
) -> Result<(ModelingDocumentFile, Vec<UvChannel>), ModelingDocumentError> {
    let _span = tracing::debug_span!("regia_asset_pipeline::modeling_document::seed_from_gltf").entered();
    check_name("asset", asset)?;
    let (document, buffers) = crate::gltf_import::open_gltf_checked(source)
        .map_err(|e| ModelingDocumentError::invalid(format!("{}: {e}", source.display())))?;
    let roots: Vec<gltf::Node<'_>> = match document.default_scene().or_else(|| document.scenes().next()) {
        Some(scene) => scene.nodes().collect(),
        None => {
            let children: BTreeSet<usize> = document
                .nodes()
                .flat_map(|n| n.children().map(|c| c.index()))
                .collect();
            document
                .nodes()
                .filter(|n| !children.contains(&n.index()))
                .collect()
        }
    };
    // Pre-order walk in node order, each node once.
    let mut order: Vec<(gltf::Node<'_>, Mat4)> = Vec::new();
    let mut seen = BTreeSet::new();
    let mut stack: Vec<(gltf::Node<'_>, Mat4)> =
        roots.into_iter().rev().map(|n| (n, Mat4::IDENTITY)).collect();
    while let Some((node, parent)) = stack.pop() {
        if !seen.insert(node.index()) {
            continue;
        }
        let world = parent * Mat4::from_cols_array_2d(&node.transform().matrix());
        let children: Vec<gltf::Node<'_>> = node.children().collect();
        stack.extend(children.into_iter().rev().map(|c| (c, world)));
        order.push((node, world));
    }

    let mut mesh = EditMesh::default();
    // Each primitive's vertex count and its UV channels `0..MAX_UV_CHANNELS`.
    let mut uv_parts: Vec<PrimitiveUvParts> = Vec::new();
    let mut max_uv_set: Option<usize> = None;
    for (node, world) in &order {
        let Some(gmesh) = node.mesh() else {
            continue;
        };
        let label = node
            .name()
            .map_or_else(|| format!("node {}", node.index()), str::to_owned);
        if node.skin().is_some() {
            return Err(ModelingDocumentError::SkinnedRefused(format!(
                "{label} is skinned; an edited skinned mesh cannot round-trip"
            )));
        }
        let mirrored = world.determinant() < 0.0;
        for primitive in gmesh.primitives() {
            let skinned = primitive.attributes().any(|(semantic, _)| {
                matches!(semantic, gltf::Semantic::Joints(_) | gltf::Semantic::Weights(_))
            });
            if skinned {
                return Err(ModelingDocumentError::SkinnedRefused(format!(
                    "{label} has joint weights; an edited skinned mesh cannot round-trip"
                )));
            }
            if primitive.morph_targets().next().is_some() {
                return Err(ModelingDocumentError::SkinnedRefused(format!(
                    "{label} has morph targets; an edited morphing mesh cannot round-trip"
                )));
            }
            if primitive.mode() != gltf::mesh::Mode::Triangles {
                return Err(ModelingDocumentError::invalid(format!(
                    "{label}: a primitive is not a triangle list"
                )));
            }
            let slot = match primitive.material().index() {
                None => 0,
                Some(index) => u32::try_from(index)
                    .ok()
                    .filter(|&s| s <= MAX_MATERIAL)
                    .ok_or_else(|| {
                        ModelingDocumentError::limit(format!(
                            "{label}: material {index} is above slot {MAX_MATERIAL}"
                        ))
                    })?,
            };
            let reader = primitive.reader(|b| buffers.get(b.index()).map(|d| &d.0[..]));
            let positions: Vec<[f32; 3]> = reader
                .read_positions()
                .ok_or_else(|| {
                    ModelingDocumentError::invalid(format!("{label}: a primitive has no positions"))
                })?
                .collect();
            let base = mesh.positions.len();
            let count = positions.len();
            if base.saturating_add(count) > MAX_VERTICES {
                return Err(ModelingDocumentError::limit(format!(
                    "the asset has more than {MAX_VERTICES} vertices"
                )));
            }
            // An identity transform still adds `0.0 * x` terms, which turn `-0.0` into `0.0`; skip it so
            // positions under an untransformed node come back bit for bit (spec 127 § 10.4).
            if *world == Mat4::IDENTITY {
                mesh.positions.extend(positions);
            } else {
                mesh.positions.extend(
                    positions
                        .into_iter()
                        .map(|p| world.transform_point3(Vec3::from_array(p)).to_array()),
                );
            }
            let mut prim_uvs: Vec<Option<Vec<[f32; 2]>>> = Vec::with_capacity(MAX_UV_CHANNELS);
            for set in 0..MAX_UV_CHANNELS {
                let data = reader
                    .read_tex_coords(set as u32)
                    .map(|uv| uv.into_f32().take(count).collect::<Vec<[f32; 2]>>());
                if data.is_some() {
                    max_uv_set = Some(max_uv_set.map_or(set, |cur| cur.max(set)));
                }
                prim_uvs.push(data);
            }
            uv_parts.push((count, prim_uvs));
            let local: Vec<u32> = match reader.read_indices() {
                Some(i) => i.into_u32().collect(),
                None => (0..count as u32).collect(),
            };
            if !local.len().is_multiple_of(3) {
                return Err(ModelingDocumentError::invalid(format!(
                    "{label}: the index count is not a multiple of 3"
                )));
            }
            if mesh.triangles.len().saturating_add(local.len() / 3) > 2 * MAX_VERTICES {
                return Err(ModelingDocumentError::limit(format!(
                    "the asset has more than {} triangles",
                    2 * MAX_VERTICES
                )));
            }
            for tri in local.as_chunks::<3>().0 {
                if tri.iter().any(|&i| i as usize >= count) {
                    return Err(ModelingDocumentError::invalid(format!(
                        "{label}: an index is out of range"
                    )));
                }
                let [a, b, c] = tri.map(|i| (base + i as usize) as u32);
                mesh.triangles.push(if mirrored { [a, c, b] } else { [a, b, c] });
                mesh.materials.push(slot);
            }
        }
    }
    // UV channels are kept densely from 0..=max_uv_set when any primitive carries UVs; a primitive
    // without a channel (or with a short accessor) gets zeros, so every channel stays one per position.
    let mut extra_uv_channels: Vec<Vec<[f32; 2]>> = Vec::new();
    if let Some(highest) = max_uv_set {
        let vertex_count = mesh.positions.len();
        mesh.uvs.reserve(vertex_count);
        for (count, sets) in &uv_parts {
            match sets.first().and_then(Option::as_ref) {
                Some(uvs) if uvs.len() == *count => mesh.uvs.extend_from_slice(uvs),
                _ => mesh.uvs.extend(std::iter::repeat_n([0.0, 0.0], *count)),
            }
        }
        for set in 1..=highest {
            let mut channel = Vec::with_capacity(vertex_count);
            for (count, sets) in &uv_parts {
                match sets.get(set).and_then(Option::as_ref) {
                    Some(uvs) if uvs.len() == *count => channel.extend_from_slice(uvs),
                    _ => channel.extend(std::iter::repeat_n([0.0, 0.0], *count)),
                }
            }
            if channel.iter().flatten().any(|v| !v.is_finite()) {
                return Err(ModelingDocumentError::invalid(format!(
                    "TEXCOORD_{set} contains a non-finite coordinate"
                )));
            }
            extra_uv_channels.push(channel);
        }
    }
    mesh.validate()?;
    Ok((
        ModelingDocumentFile::new_with_uv(
            ModelSeed::Asset {
                asset: asset.to_owned(),
            },
            None,
            mesh,
            extra_uv_channels.clone(),
            Vec::new(),
        ),
        extra_uv_channels,
    ))
}

// ---------------------------------------------------------------------------------------------
// Export (spec 127 § 10).

/// The `asset.generator` string of a model export.
pub const MODEL_GLB_GENERATOR: &str = "regia modeling";

/// Checks an export path by the document rule (spec 127 § 10.1): project-relative, under
/// `assets/`, `/`-separated with no empty, `.` or `..` part, ending in `.glb`.
///
/// # Errors
///
/// [`codes::INVALID_INPUT`] naming the broken rule.
pub fn check_export_path(path: &str) -> Result<(), ModelingDocumentError> {
    check_export(path)
}

/// The material name a model export gives slot `slot` (a neutral name; the glTF material index is
/// the slot).
#[must_use]
pub fn model_material_name(slot: u32) -> String {
    format!("slot {slot}")
}

/// A model export corner's (position, UV, normal) bits; equal keys share one vertex in a primitive.
type CornerBits = ([u32; 3], [u32; 2], [u32; 3]);

/// A model export corner's (position, normal, UV channels) bits; equal keys share one vertex in
/// a primitive.
type MultiCornerBits = ([u32; 3], [u32; 3], Vec<[u32; 2]>);

/// The document mesh as a GLB (spec 127 § 10.1), one node named `name` with an identity
/// transform and one mesh.
///
/// The mesh has one primitive per material slot a triangle uses, in ascending slot order, each
/// holding that slot's triangles in document order. Every primitive refers to the glTF material
/// whose index is its slot: the file has one neutral material per slot from 0 to the highest slot
/// used ([`model_material_name`]), so [`seed_from_gltf`] reads every triangle back into its slot.
/// Vertices carry the position, a flat normal (the triangle's face normal, so the importer keeps
/// hard edges instead of smoothing them) and UV0 when the document has UVs; corners that agree
/// in all three by bits share one vertex within a primitive. Positions and UVs are written bit for
/// bit; vertices no triangle uses are dropped.
///
/// # Errors
///
/// [`codes::INVALID_INPUT`] when the mesh breaks a document rule or has no triangles (a glTF mesh
/// needs a primitive); [`codes::LIMIT_REACHED`] above a document limit;
/// [`ModelingDocumentError::Write`] when the GLB writer refuses.
pub fn model_glb(name: &str, mesh: &EditMesh) -> Result<Vec<u8>, ModelingDocumentError> {
    model_glb_with_uv_channels(name, mesh, &[])
}

/// Like [`model_glb`], and also writes `extra_uv_channels` as `TEXCOORD_1`, `TEXCOORD_2`, … up
/// to [`MAX_UV_CHANNELS`] total UV sets (including UV0 from `mesh.uvs`).
///
/// Corners in a primitive share one vertex only when their position, flat normal and every UV
/// channel agree by bits.
///
/// # Errors
///
/// As [`model_glb`], plus [`codes::LIMIT_REACHED`] when total channels exceed
/// [`MAX_UV_CHANNELS`] and [`codes::INVALID_INPUT`] when `extra_uv_channels` is non-empty without
/// UV0, has a length different from `mesh.positions.len()`, or holds a non-finite value.
pub fn model_glb_with_uv_channels(
    name: &str,
    mesh: &EditMesh,
    extra_uv_channels: &[UvChannel],
) -> Result<Vec<u8>, ModelingDocumentError> {
    let _span = tracing::debug_span!("regia_asset_pipeline::modeling_document::model_glb").entered();
    mesh.validate()?;
    let Some(&top) = mesh.materials.iter().max() else {
        return Err(ModelingDocumentError::invalid(
            "the document has no triangles to export",
        ));
    };
    let has_uv0 = !mesh.uvs.is_empty();
    if !extra_uv_channels.is_empty() && !has_uv0 {
        return Err(ModelingDocumentError::invalid(
            "extra UV channels require UV0 on the mesh",
        ));
    }
    let total_channels = usize::from(has_uv0) + extra_uv_channels.len();
    if total_channels > MAX_UV_CHANNELS {
        return Err(ModelingDocumentError::limit(format!(
            "{total_channels} UV channels exceeds the limit of {MAX_UV_CHANNELS}"
        )));
    }
    for (idx, ch) in extra_uv_channels.iter().enumerate() {
        if ch.len() != mesh.positions.len() {
            return Err(ModelingDocumentError::invalid(format!(
                "UV channel {} has {} entries for {} positions",
                idx + 1,
                ch.len(),
                mesh.positions.len()
            )));
        }
        if ch.iter().flatten().any(|v| !v.is_finite()) {
            return Err(ModelingDocumentError::invalid(format!(
                "UV channel {} contains a non-finite coordinate",
                idx + 1
            )));
        }
    }
    let mut by_slot: std::collections::BTreeMap<u32, Vec<usize>> = std::collections::BTreeMap::new();
    for (t, &slot) in mesh.materials.iter().enumerate() {
        by_slot.entry(slot).or_default().push(t);
    }
    let mut primitives = Vec::with_capacity(by_slot.len());
    for (slot, triangles) in &by_slot {
        let mut primitive = GlbPrimitive {
            material: Some(*slot as usize),
            ..GlbPrimitive::default()
        };
        let mut uv_sets: Vec<Vec<[f32; 2]>> = (0..total_channels).map(|_| Vec::new()).collect();
        primitive.indices.reserve(triangles.len() * 3);
        if extra_uv_channels.is_empty() {
            let mut corners: std::collections::BTreeMap<CornerBits, u32> = std::collections::BTreeMap::new();
            for &t in triangles {
                let tri = mesh.triangles[t];
                let [a, b, c] = tri.map(|i| Vec3::from_array(mesh.positions[i as usize]));
                let normal = (b - a).cross(c - a).try_normalize().unwrap_or(Vec3::Z).to_array();
                for i in tri {
                    let position = mesh.positions[i as usize];
                    let uv = if has_uv0 { mesh.uvs[i as usize] } else { [0.0; 2] };
                    let key = (
                        position.map(f32::to_bits),
                        uv.map(f32::to_bits),
                        normal.map(f32::to_bits),
                    );
                    let next = primitive.positions.len() as u32;
                    let index = *corners.entry(key).or_insert_with(|| {
                        primitive.positions.push(position);
                        primitive.normals.push(normal);
                        if has_uv0 {
                            uv_sets[0].push(uv);
                        }
                        next
                    });
                    primitive.indices.push(index);
                }
            }
        } else {
            let mut corners: std::collections::BTreeMap<MultiCornerBits, u32> =
                std::collections::BTreeMap::new();
            for &t in triangles {
                let tri = mesh.triangles[t];
                let [a, b, c] = tri.map(|i| Vec3::from_array(mesh.positions[i as usize]));
                let normal = (b - a).cross(c - a).try_normalize().unwrap_or(Vec3::Z).to_array();
                for i in tri {
                    let idx = i as usize;
                    let position = mesh.positions[idx];
                    let mut all_uvs = Vec::with_capacity(total_channels);
                    all_uvs.push(mesh.uvs[idx]);
                    for extra in extra_uv_channels {
                        all_uvs.push(extra[idx]);
                    }
                    let key = (
                        position.map(f32::to_bits),
                        normal.map(f32::to_bits),
                        all_uvs.iter().map(|uv| uv.map(f32::to_bits)).collect(),
                    );
                    let next = primitive.positions.len() as u32;
                    let index = *corners.entry(key).or_insert_with(|| {
                        primitive.positions.push(position);
                        primitive.normals.push(normal);
                        for (c, uv) in all_uvs.iter().enumerate() {
                            uv_sets[c].push(*uv);
                        }
                        next
                    });
                    primitive.indices.push(index);
                }
            }
        }
        if total_channels > 0 {
            primitive.uvs = uv_sets;
        }
        primitives.push(primitive);
    }
    let scene = GlbScene {
        generator: MODEL_GLB_GENERATOR.to_owned(),
        nodes: vec![GlbNode {
            name: name.to_owned(),
            mesh: Some(0),
            ..GlbNode::default()
        }],
        roots: vec![0],
        meshes: vec![GlbMesh {
            name: name.to_owned(),
            primitives,
            ..GlbMesh::default()
        }],
        materials: (0..=top)
            .map(|slot| GlbMaterial {
                name: model_material_name(slot),
                ..GlbMaterial::default()
            })
            .collect(),
        ..GlbScene::default()
    };
    scene
        .to_glb()
        .map_err(|e| ModelingDocumentError::Write(e.to_string()))
}

/// One triangle of a [`ModelWeldedForm`]: its material slot and its three corners, each the
/// position's and the UV's `f32` bits (`[x, y, z, u, v]`; the UV is zeros when the mesh has none).
pub type WeldedTriangle = (u32, [[u32; 5]; 3]);

/// A mesh with its vertex sharing taken out (spec 127 § 10.4): what an export and re-import keep.
///
/// Two meshes have equal welded forms when they draw the same triangles, corner for corner by
/// bits, in the same material slots, in the same order once triangles are grouped by slot
/// (ascending, document order within a slot), and both have UVs or neither has. Vertex indices,
/// vertices no triangle uses, and normals do not count.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelWeldedForm {
    /// Whether the mesh has UV0.
    pub has_uvs: bool,
    /// The triangles, grouped by slot.
    pub triangles: Vec<WeldedTriangle>,
}

impl ModelWeldedForm {
    /// The welded form of `mesh` (which should pass [`EditMesh::validate`]; an index out of range
    /// reads as a zero corner).
    #[must_use]
    pub fn of(mesh: &EditMesh) -> Self {
        let has_uvs = !mesh.uvs.is_empty();
        let corner = |i: u32| -> [u32; 5] {
            let p = mesh.positions.get(i as usize).copied().unwrap_or([0.0; 3]);
            let uv = mesh.uvs.get(i as usize).copied().unwrap_or([0.0; 2]);
            [p[0], p[1], p[2], uv[0], uv[1]].map(f32::to_bits)
        };
        let mut order: Vec<usize> = (0..mesh.triangles.len()).collect();
        order.sort_by_key(|&t| mesh.materials.get(t).copied().unwrap_or(0));
        Self {
            has_uvs,
            triangles: order
                .into_iter()
                .map(|t| {
                    (
                        mesh.materials.get(t).copied().unwrap_or(0),
                        mesh.triangles[t].map(corner),
                    )
                })
                .collect(),
        }
    }

    /// A BLAKE3 hash (hex) of the form, for reports and quick comparison.
    #[must_use]
    pub fn hash(&self) -> String {
        let mut h = blake3::Hasher::new();
        h.update(b"regia.model_welded_form.v1");
        h.update(&[u8::from(self.has_uvs)]);
        h.update(&(self.triangles.len() as u64).to_le_bytes());
        for (slot, corners) in &self.triangles {
            h.update(&slot.to_le_bytes());
            for value in corners.as_flattened() {
                h.update(&value.to_le_bytes());
            }
        }
        h.finalize().to_hex().to_string()
    }
}
