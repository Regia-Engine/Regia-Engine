// SPDX-License-Identifier: MPL-2.0
//! `.meta` sidecar format v5 (`docs/specs/12-assets.md` § 1, `docs/specs/23` § 5,
//! `docs/formats/meta.md`). v2 (ADR-7819) adds the importer setting `lossless_clips`; a v1 file
//! migrates with it off. v3 (ADR-10569) adds `support_box` and `sites` to the glTF importer's
//! `fracture` block; a v2 file migrates without them (a v2 importer ignored both). v4 (ADR-13933,
//! ADR-13956, ADR-14068) adds `lossless_clip_names` and `BvhRetarget.setup`; a v3 file migrates
//! without `lossless_clip_names` (a v3 importer ignored it). v5 (ADR-16599) adds static mesh
//! `attach_points`; a v4 file migrates without them (a v4 importer ignored the key). Every step
//! preserves every unrelated setting.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use regia_core::version::{self, VersionStep};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::id::AssetId;

/// Current `.meta` format version (v1 frozen at M4; v2 adds the `lossless_clips` importer
/// setting, ADR-7819; v3 stores fracture bias, clustering, `support_box` and `sites` inside
/// `settings`, ADR-10405, ADR-10569; v4 adds the per-clip `lossless_clip_names` list,
/// ADR-13933, ADR-13956, and the BVH retarget setup path, ADR-14068; v5 adds static mesh
/// `attach_points`, ADR-16599).
pub const META_FORMAT_VERSION: u32 = 5;

/// The importer settings key (`.meta` v2, ADR-7819) that keeps every animation clip a source
/// produces lossless at cook: `settings: "(lossless_clips: true)"`. Read by
/// [`clip_cook_lossless`]; absent means off.
pub const LOSSLESS_CLIPS_KEY: &str = "lossless_clips";

/// The importer settings key (`.meta` v4, ADR-13933, ADR-13956) that names clips cooked lossless
/// even when [`LOSSLESS_CLIPS_KEY`] is false, and skipped by import-time key reduction. Absent
/// means the source-wide bool applies and key reduction still runs. Hashed into
/// [`meta_schema_fingerprint`] so `cargo xtask check-formats` tracks the v4 step.
pub const LOSSLESS_CLIP_NAMES_KEY: &str = "lossless_clip_names";

/// The importer settings key (`.meta` v5, ADR-13598, ADR-16599) holding named
/// mesh-space attachment points on static meshes (`gltf`, `fbx`, `obj`, `ply`, `stl`, `usd`).
/// Absent means empty. Hashed into [`meta_schema_fingerprint`] so `cargo xtask check-formats`
/// tracks the schema.
pub const ATTACH_POINTS_KEY: &str = "attach_points";

/// Maximum number of static attachment points permitted on a single mesh `.meta` sidecar.
pub const MAX_ATTACH_POINTS: usize = 1024;

/// Maximum byte length of a static attachment point name.
pub const MAX_ATTACH_POINT_NAME_LEN: usize = 256;

/// The importer settings keys `.meta` v2 added on top of v1's (ADR-7819). Hashed into
/// [`meta_schema_fingerprint`], so `cargo xtask check-formats` sees a change to the list.
pub const META_V2_SETTINGS_KEYS: &[&str] = &[LOSSLESS_CLIPS_KEY];

/// Fracture keys a `.meta` v3 `settings` string may carry inside its `fracture` block: bias and
/// clustering (KI-GP-025, ADR-10405) and the box support rule and site choice (ADR-10569), one
/// v2 → v3 step. Hashed beside [`META_V2_SETTINGS_KEYS`] so the schema fingerprint changes with
/// that step. The sidecar struct itself is unchanged; the keys live in the opaque settings RON.
pub const META_V3_FRACTURE_KEYS: &[&str] =
    &["bias", "impact_at", "clusters", "spread", "support_box", "sites"];

/// The importer settings key of the glTF importer's fracture block
/// (`regia_asset_pipeline::fracture_cook::FractureCookSettings`).
pub const FRACTURE_SETTINGS_KEY: &str = "fracture";

/// The v3 fracture keys the v2 → v3 step drops from a v2 file (ADR-10569): a v2 importer ignored
/// `support_box` and `sites`, so the step keeps the cook the file had. The ADR-10405 keys stay
/// (that step left `settings` as they were).
pub const META_V3_DROPPED_FRACTURE_KEYS: &[&str] = &["support_box", "sites"];

/// The importer settings key `.meta` v4 adds inside a BVH `retarget` value: the project path of a
/// `.retarget.ron` setup file (`BvhRetarget.setup`, ADR-14068). Hashed into
/// [`meta_schema_fingerprint`]. The sidecar struct is unchanged; the key lives in the opaque
/// settings RON.
pub const META_V4_RETARGET_KEYS: &[&str] = &["setup"];

/// Whether `settings` (a `.meta` `settings` string, or the effective settings with the project's
/// import rules merged in) keeps the source's animation clips lossless at cook (ADR-7819): the
/// [`LOSSLESS_CLIPS_KEY`] field. Blank settings, settings without the field and settings that are
/// not a RON object (the importer reports those) are `false`.
///
/// # Errors
///
/// A message when the field is there but is not `true` or `false`.
pub fn clip_cook_lossless(settings: Option<&str>) -> Result<bool, String> {
    let Some(text) = settings.filter(|s| !s.trim().is_empty()) else {
        return Ok(false);
    };
    let Ok(object) = crate::import_rules::SettingsObject::parse(text) else {
        return Ok(false);
    };
    match object.get(LOSSLESS_CLIPS_KEY).map(str::trim) {
        None | Some("false") => Ok(false),
        Some("true") => Ok(true),
        Some(other) => Err(format!(
            "{LOSSLESS_CLIPS_KEY} must be true or false, got `{other}`"
        )),
    }
}

/// Clip names in [`LOSSLESS_CLIP_NAMES_KEY`], when the key is present.
///
/// `None` when settings are blank, not a RON object, or do not name the key (the source-wide
/// [`LOSSLESS_CLIPS_KEY`] bool then applies, and import-time key reduction still runs). A present
/// key that is not a list of strings, or a list that contains an empty name, is an error.
///
/// # Errors
///
/// A message when the key is present but is not a list of non-empty clip names.
pub fn lossless_clip_names(settings: Option<&str>) -> Result<Option<Vec<String>>, String> {
    let Some(text) = settings.filter(|s| !s.trim().is_empty()) else {
        return Ok(None);
    };
    let Ok(object) = crate::import_rules::SettingsObject::parse(text) else {
        return Ok(None);
    };
    let Some(raw) = object.get(LOSSLESS_CLIP_NAMES_KEY).map(str::trim) else {
        return Ok(None);
    };
    let names: Vec<String> = ron::from_str(raw)
        .map_err(|_| format!("{LOSSLESS_CLIP_NAMES_KEY} must be a list of clip names, got `{raw}`"))?;
    if names.iter().any(|name| name.is_empty()) {
        return Err(format!(
            "{LOSSLESS_CLIP_NAMES_KEY} must not contain an empty name"
        ));
    }
    Ok(Some(names))
}

/// Whether clip `clip_name` cooks lossless: the source-wide [`LOSSLESS_CLIPS_KEY`] bool, or
/// membership in [`LOSSLESS_CLIP_NAMES_KEY`] (ADR-13933).
///
/// # Errors
///
/// The errors of [`clip_cook_lossless`] and [`lossless_clip_names`].
pub fn clip_cooks_lossless(settings: Option<&str>, clip_name: &str) -> Result<bool, String> {
    if clip_cook_lossless(settings)? {
        return Ok(true);
    }
    Ok(lossless_clip_names(settings)?.is_some_and(|names| names.iter().any(|name| name == clip_name)))
}

/// Whether import-time key reduction skips clip `clip_name`. True only when the name is in
/// [`LOSSLESS_CLIP_NAMES_KEY`]. The source-wide [`LOSSLESS_CLIPS_KEY`] bool does not skip reduction.
///
/// # Errors
///
/// The errors of [`lossless_clip_names`].
pub fn clip_skips_key_reduction(settings: Option<&str>, clip_name: &str) -> Result<bool, String> {
    Ok(lossless_clip_names(settings)?.is_some_and(|names| names.iter().any(|name| name == clip_name)))
}

/// Default unit identity quaternion `(x, y, z, w)` for [`StaticAttachPoint::rotation`].
#[must_use]
pub const fn default_attach_point_rotation() -> [f32; 4] {
    [0.0, 0.0, 0.0, 1.0]
}

/// One named attachment point on a static mesh in mesh space (`.meta` v5, ADR-13598, ADR-16599).
///
/// Stored under [`ATTACH_POINTS_KEY`] (`attach_points`) in mesh importer `.meta` settings.
/// `position` is meters in mesh space; `rotation` is a unit quaternion `(x, y, z, w)` in mesh
/// space (default identity `(0.0, 0.0, 0.0, 1.0)`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StaticAttachPoint {
    /// Unique non-empty name per mesh (no leading/trailing whitespace or control characters).
    pub name: String,
    /// Mesh-space position `(x, y, z)` in meters.
    #[serde(default)]
    pub position: [f32; 3],
    /// Mesh-space orientation quaternion `(x, y, z, w)` (unit length; default identity).
    #[serde(default = "default_attach_point_rotation")]
    pub rotation: [f32; 4],
}

impl StaticAttachPoint {
    /// Constructs a static attachment point with explicit mesh-space position and quaternion.
    #[must_use]
    pub fn new(name: impl Into<String>, position: [f32; 3], rotation: [f32; 4]) -> Self {
        Self {
            name: name.into(),
            position,
            rotation,
        }
    }

    /// Constructs a static attachment point at the mesh origin with identity rotation.
    #[must_use]
    pub fn at_origin(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            position: [0.0, 0.0, 0.0],
            rotation: default_attach_point_rotation(),
        }
    }

    /// Validates the point's name, finite position, and unit finite quaternion.
    ///
    /// # Errors
    ///
    /// A message describing the first invalid field.
    pub fn validate(&self) -> Result<(), String> {
        validate_attach_point_name(&self.name)?;
        if !self.position.iter().all(|v| v.is_finite()) {
            return Err(format!(
                "attach point {:?}: position must have finite coordinates",
                self.name
            ));
        }
        if !self.rotation.iter().all(|v| v.is_finite()) {
            return Err(format!(
                "attach point {:?}: rotation must have finite quaternion components",
                self.name
            ));
        }
        let len_sq: f32 = self.rotation.iter().map(|v| v * v).sum();
        if !len_sq.is_finite() || len_sq <= 1.0e-12 {
            return Err(format!(
                "attach point {:?}: rotation quaternion must be non-zero",
                self.name
            ));
        }
        if (len_sq - 1.0).abs() > 1.0e-2 {
            return Err(format!(
                "attach point {:?}: rotation quaternion must be unit length (got norm^2 = {len_sq})",
                self.name
            ));
        }
        Ok(())
    }

    /// Validates name, finite position, and non-zero finite quaternion, returning a copy whose
    /// quaternion is normalized to unit length.
    ///
    /// # Errors
    ///
    /// A message when the name is invalid, any coordinate is non-finite, or the quaternion has
    /// near-zero length.
    pub fn normalized(&self) -> Result<Self, String> {
        validate_attach_point_name(&self.name)?;
        if !self.position.iter().all(|v| v.is_finite()) {
            return Err(format!(
                "attach point {:?}: position must have finite coordinates",
                self.name
            ));
        }
        if !self.rotation.iter().all(|v| v.is_finite()) {
            return Err(format!(
                "attach point {:?}: rotation must have finite quaternion components",
                self.name
            ));
        }
        let len_sq: f32 = self.rotation.iter().map(|v| v * v).sum();
        if !len_sq.is_finite() || len_sq <= 1.0e-12 {
            return Err(format!(
                "attach point {:?}: rotation quaternion must be non-zero",
                self.name
            ));
        }
        let inv = len_sq.sqrt().recip();
        Ok(Self {
            name: self.name.clone(),
            position: self.position,
            rotation: [
                self.rotation[0] * inv,
                self.rotation[1] * inv,
                self.rotation[2] * inv,
                self.rotation[3] * inv,
            ],
        })
    }

    /// Column-major 4×4 mesh-space transform matrix for cooked [`crate::PrefabSocket`] output.
    #[must_use]
    pub fn to_local_matrix(&self) -> [f32; 16] {
        let q = regia_core::math::Quat::from_xyzw(
            self.rotation[0],
            self.rotation[1],
            self.rotation[2],
            self.rotation[3],
        )
        .normalize();
        regia_core::math::Mat4::from_rotation_translation(
            q,
            regia_core::math::Vec3::from_array(self.position),
        )
        .to_cols_array()
    }
}

/// Validates a static attachment point name.
///
/// # Errors
///
/// A message when `name` is empty, has leading/trailing whitespace, contains control characters,
/// or exceeds [`MAX_ATTACH_POINT_NAME_LEN`] bytes.
pub fn validate_attach_point_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("attach point name must not be empty".to_string());
    }
    if name.trim() != name {
        return Err(format!(
            "attach point name {name:?} must not have leading or trailing whitespace"
        ));
    }
    if name.len() > MAX_ATTACH_POINT_NAME_LEN {
        return Err(format!(
            "attach point name {name:?} exceeds {MAX_ATTACH_POINT_NAME_LEN} bytes"
        ));
    }
    if name.chars().any(char::is_control) {
        return Err(format!(
            "attach point name {name:?} must not contain control characters"
        ));
    }
    Ok(())
}

/// Validates a mesh's static attachment point list: cap, per-point fields, and per-mesh name
/// uniqueness.
///
/// # Errors
///
/// A message describing the first violation.
pub fn validate_attach_points(points: &[StaticAttachPoint]) -> Result<(), String> {
    if points.len() > MAX_ATTACH_POINTS {
        return Err(format!(
            "{ATTACH_POINTS_KEY} exceeds the cap of {MAX_ATTACH_POINTS} entries (got {})",
            points.len()
        ));
    }
    let mut seen = std::collections::BTreeSet::new();
    for point in points {
        point.validate()?;
        if !seen.insert(point.name.as_str()) {
            return Err(format!("duplicate attach point name {:?}", point.name));
        }
    }
    Ok(())
}

/// Reads and validates static mesh attachment points from a `.meta` `settings` string.
///
/// Blank settings, settings that do not parse as a RON object, or settings without
/// [`ATTACH_POINTS_KEY`] return an empty list. A present key with invalid RON, invalid fields, or
/// duplicate names returns an error.
///
/// # Errors
///
/// A message when [`ATTACH_POINTS_KEY`] is present but malformed or fails validation.
pub fn static_attach_points(settings: Option<&str>) -> Result<Vec<StaticAttachPoint>, String> {
    let Some(text) = settings.filter(|s| !s.trim().is_empty()) else {
        return Ok(Vec::new());
    };
    let Ok(object) = crate::import_rules::SettingsObject::parse(text) else {
        return Ok(Vec::new());
    };
    let Some(raw) = object.get(ATTACH_POINTS_KEY).map(str::trim) else {
        return Ok(Vec::new());
    };
    let points: Vec<StaticAttachPoint> = ron::from_str(raw)
        .map_err(|e| format!("{ATTACH_POINTS_KEY} must be a list of attachment points: {e}"))?;
    validate_attach_points(&points)?;
    Ok(points)
}

/// Formats static attachment points as canonical compact RON.
#[must_use]
pub fn format_attach_points_ron(points: &[StaticAttachPoint]) -> String {
    let quote = |s: &str| ron::ser::to_string(&s).unwrap_or_else(|_| format!("{s:?}"));
    let entries: Vec<String> = points
        .iter()
        .map(|p| {
            format!(
                "(name: {}, position: ({:?}, {:?}, {:?}), rotation: ({:?}, {:?}, {:?}, {:?}))",
                quote(&p.name),
                p.position[0],
                p.position[1],
                p.position[2],
                p.rotation[0],
                p.rotation[1],
                p.rotation[2],
                p.rotation[3],
            )
        })
        .collect();
    format!("[{}]", entries.join(", "))
}

/// Returns `settings` updated with `points` under [`ATTACH_POINTS_KEY`], preserving every
/// unrelated setting key, value text, and order.
///
/// When `points` is empty, [`ATTACH_POINTS_KEY`] is removed (returning `None` if no other fields
/// remain). Existing non-blank `settings` that fail to parse as a RON object return an error so
/// unrelated settings are never silently discarded.
///
/// # Errors
///
/// Validation errors from [`validate_attach_points`], or a parse error on existing `settings`.
pub fn with_static_attach_points(
    settings: Option<&str>,
    points: &[StaticAttachPoint],
) -> Result<Option<String>, String> {
    validate_attach_points(points)?;
    let mut object = match settings.filter(|s| !s.trim().is_empty()) {
        Some(text) => crate::import_rules::SettingsObject::parse(text)
            .map_err(|e| format!("existing settings do not parse as a RON object: {e}"))?,
        None => crate::import_rules::SettingsObject::default(),
    };
    if points.is_empty() {
        object.fields.retain(|(name, _)| name != ATTACH_POINTS_KEY);
        return Ok((!object.fields.is_empty()).then(|| object.to_ron()));
    }
    let formatted = format_attach_points_ron(points);
    if let Some((_, slot)) = object
        .fields
        .iter_mut()
        .find(|(name, _)| name == ATTACH_POINTS_KEY)
    {
        *slot = formatted;
    } else {
        object.fields.push((ATTACH_POINTS_KEY.to_string(), formatted));
    }
    Ok(Some(object.to_ron()))
}

/// Provenance block on a source asset (`specs/23` § 5).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Provenance {
    /// Human-readable origin string (e.g. path, generator name).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
    /// How the asset was produced.
    #[serde(default)]
    pub tool: ProvenanceTool,
    /// Generator name when `tool` is [`ProvenanceTool::Generator`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generator: Option<String>,
    /// Generator seed when applicable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seed: Option<u64>,
    /// Agent client name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client: Option<String>,
    /// Agent session id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    /// Model name reported by the client.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// UTC timestamp (RFC 3339).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_utc: Option<String>,
    /// Review state.
    #[serde(default)]
    pub reviewer: ReviewerState,
    /// Project-defined extension fields (`config/provenance.ron`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extensions: BTreeMap<String, String>,
}

/// Who created or last touched the asset.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProvenanceTool {
    /// Authored by hand in the editor or on disk.
    Hand,
    /// Created through the agent protocol.
    Agent,
    /// Produced by a declared generator.
    Generator,
    /// Imported from an external tool.
    Import,
    /// Unknown / legacy.
    #[default]
    Unknown,
}

/// Review workflow state for shipping cooks.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewerState {
    /// Waiting for owner review.
    #[default]
    Pending,
    /// Approved by the project owner.
    Owner,
    /// Approved by a named reviewer.
    Named(String),
}

/// One sub-asset exported from a compound source (glTF mesh, material, clip, ...).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubAssetEntry {
    /// Stable path inside the source (`mesh/Body`, `material/Default`, ...).
    pub path: String,
    /// Deterministic id stored in the meta file.
    pub id: AssetId,
    /// Cooked type tag string (reflect path).
    pub type_path: String,
}

/// Regia Engine `.meta` sidecar v2.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MetaSidecar {
    /// Format version; [`META_FORMAT_VERSION`] once loaded (older files migrate on load).
    pub format_version: u32,
    /// Primary asset id for this source file.
    pub id: AssetId,
    /// Importer id (`gltf`, `png`, `material_ron`, ...).
    pub importer: String,
    /// Importer settings as RON-compatible JSON value (serialized as string for stability).
    /// Since v2 every clip importer also reads [`LOSSLESS_CLIPS_KEY`] here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings: Option<String>,
    /// Sub-assets produced from this source.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sub_assets: Vec<SubAssetEntry>,
    /// Optional provenance.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provenance: Option<Provenance>,
}

impl MetaSidecar {
    /// Whether this source's own settings keep its animation clips lossless at cook
    /// ([`LOSSLESS_CLIPS_KEY`], ADR-7819). The cook reads the effective settings (folder rules
    /// merged in) through [`clip_cook_lossless`]; a malformed value reads as `false` here.
    #[must_use]
    pub fn lossless_clips(&self) -> bool {
        clip_cook_lossless(self.settings.as_deref()).unwrap_or(false)
    }

    /// New meta for a source about to be imported.
    pub fn new(importer: &str, id: AssetId) -> Self {
        Self {
            format_version: META_FORMAT_VERSION,
            id,
            importer: importer.to_string(),
            settings: None,
            sub_assets: Vec::new(),
            provenance: None,
        }
    }

    /// Parse RON from disk bytes.
    ///
    /// The `format_version` field is peeked before the full deserialise, so a *newer* version is
    /// rejected even when its body no longer matches the current struct. RON's `IMPLICIT_SOME`
    /// extension is enabled so the frozen v1 example's bare optionals (`settings: "…"` rather than
    /// `settings: Some("…")`) load.
    pub fn from_ron(bytes: &[u8]) -> Result<Self, MetaError> {
        let s = std::str::from_utf8(bytes).map_err(|e| MetaError::Ron(e.to_string()))?;
        let version = regia_core::version::peek_ron_version(s).map_err(|e| MetaError::Ron(e.to_string()))?;
        if version > META_FORMAT_VERSION {
            return Err(MetaError::UnsupportedVersion {
                found: version,
                supported: META_FORMAT_VERSION,
            });
        }
        let opts = ron::Options::default().with_default_extension(ron::extensions::Extensions::IMPLICIT_SOME);
        let mut meta: Self = opts.from_str(s).map_err(|e| MetaError::Ron(e.to_string()))?;
        meta.migrate_to_latest()?;
        meta.validate()?;
        Ok(meta)
    }

    /// Serialize to canonical RON (sorted keys via `BTreeMap` fields in provenance only).
    pub fn to_ron_string(&self) -> Result<String, MetaError> {
        self.validate()?;
        ron::ser::to_string_pretty(self, regia_core::ron_pretty()).map_err(|e| MetaError::Ron(e.to_string()))
    }

    /// Validate version and required fields.
    pub fn validate(&self) -> Result<(), MetaError> {
        if self.format_version != META_FORMAT_VERSION {
            return Err(MetaError::UnsupportedVersion {
                found: self.format_version,
                supported: META_FORMAT_VERSION,
            });
        }
        if self.id.is_nil() {
            return Err(MetaError::MissingId);
        }
        if self.importer.is_empty() {
            return Err(MetaError::MissingImporter);
        }
        Ok(())
    }

    /// Reject a newer version, or run the registered migrator chain to bring an older file up to
    /// [`META_FORMAT_VERSION`] (`docs/specs/12-assets.md` § 4a).
    pub fn migrate_to_latest(&mut self) -> Result<u32, MetaError> {
        if self.format_version > META_FORMAT_VERSION {
            return Err(MetaError::UnsupportedVersion {
                found: self.format_version,
                supported: META_FORMAT_VERSION,
            });
        }
        if self.format_version < META_FORMAT_VERSION {
            let to = version::migrate(
                self,
                self.format_version,
                builtin_migrations(),
                META_FORMAT_VERSION,
            )
            .map_err(|e| MetaError::Migration(e.to_string()))?;
            self.format_version = to;
        }
        Ok(self.format_version)
    }
}

/// The built-in migration chain for `.meta`: `v1 → v2` (ADR-7819), `v2 → v3` (ADR-10405 and
/// ADR-10569), `v3 → v4` (ADR-13933, ADR-13956), and `v4 → v5` (ADR-16599). The same chain runs in
/// `regia upgrade-project`.
fn builtin_migrations() -> &'static [VersionStep<MetaSidecar>] {
    &[
        VersionStep {
            from: 1,
            to: 2,
            migrate: migrate_v1_to_v2,
        },
        VersionStep {
            from: 2,
            to: 3,
            migrate: migrate_v2_to_v3,
        },
        VersionStep {
            from: 3,
            to: 4,
            migrate: migrate_v3_to_v4,
        },
        VersionStep {
            from: 4,
            to: 5,
            migrate: migrate_v4_to_v5,
        },
    ]
}

/// `.meta` v4 → v5: v5 mesh importers read [`ATTACH_POINTS_KEY`] from `settings`, while v4 ones
/// ignored it. The step drops the key so an upgraded v4 file keeps the cook and the empty
/// attachment list it had (ADR-16599). Every other field keeps its value text and order;
/// unparseable settings are left alone.
fn migrate_v4_to_v5(meta: &mut MetaSidecar) -> Result<(), String> {
    meta.settings = settings_without_key(meta.settings.take(), ATTACH_POINTS_KEY);
    Ok(())
}

/// `.meta` v3 → v4: v4 importers read [`LOSSLESS_CLIP_NAMES_KEY`] from `settings`, while v3 ones
/// ignored it. The step drops the key so an upgraded v3 file keeps the cook it had (ADR-13933,
/// ADR-13956). Every other field keeps its value text and order; unparseable settings are left
/// alone.
fn migrate_v3_to_v4(meta: &mut MetaSidecar) -> Result<(), String> {
    meta.settings = settings_without_key(meta.settings.take(), LOSSLESS_CLIP_NAMES_KEY);
    Ok(())
}

/// `.meta` v2 → v3: v3 glTF importers read [`META_V3_DROPPED_FRACTURE_KEYS`] from the `fracture`
/// block, v2 ones ignored them (the block's struct took unknown fields silently). The step drops
/// them, so a v2 file migrates to the cook it had (ADR-10569); the ADR-10405 bias and clustering
/// keys are left as they are. Every other field keeps its value text and order. Settings or a
/// block that do not parse as a RON object are left alone (no v2 importer read the keys from them).
fn migrate_v2_to_v3(meta: &mut MetaSidecar) -> Result<(), String> {
    meta.settings = settings_without_v3_fracture_keys(meta.settings.take());
    Ok(())
}

/// `settings` with [`META_V3_FRACTURE_KEYS`] removed from its `fracture: Some((...))` block (or a
/// bare `fracture: (...)`): unchanged when there is nothing to remove or a part does not parse.
fn settings_without_v3_fracture_keys(settings: Option<String>) -> Option<String> {
    let text = settings?;
    let Ok(mut object) = crate::import_rules::SettingsObject::parse(&text) else {
        return Some(text);
    };
    let Some(slot) = object
        .fields
        .iter_mut()
        .find(|(name, _)| name == FRACTURE_SETTINGS_KEY)
        .map(|(_, value)| value)
    else {
        return Some(text);
    };
    let value = slot.trim();
    let (prefix, inner, suffix) = match value.strip_prefix("Some(").and_then(|v| v.strip_suffix(')')) {
        Some(inner) => ("Some(", inner.trim(), ")"),
        None => ("", value, ""),
    };
    let Ok(mut block) = crate::import_rules::SettingsObject::parse(inner) else {
        return Some(text);
    };
    let before = block.fields.len();
    block
        .fields
        .retain(|(name, _)| !META_V3_DROPPED_FRACTURE_KEYS.contains(&name.as_str()));
    if block.fields.len() == before {
        return Some(text);
    }
    *slot = format!("{prefix}{}{suffix}", block.to_ron());
    Some(object.to_ron())
}

/// `settings` with the field `key` removed: unchanged when it has none or does not parse, `None`
/// when it was the only field.
fn settings_without_key(settings: Option<String>, key: &str) -> Option<String> {
    let text = settings?;
    let Ok(mut object) = crate::import_rules::SettingsObject::parse(&text) else {
        return Some(text);
    };
    let before = object.fields.len();
    object.fields.retain(|(name, _)| name != key);
    if object.fields.len() == before {
        Some(text)
    } else if object.fields.is_empty() {
        None
    } else {
        Some(object.to_ron())
    }
}

/// `.meta` v1 → v2: v2 importers read [`LOSSLESS_CLIPS_KEY`] from `settings`, v1 ones did not (the
/// glTF importer ignored the key with a warning, the BVH importer refused it). The step drops the
/// key, so a v1 file migrates with the switch off and cooks as it did; every other field keeps its
/// value text and order. Settings that do not parse as a RON object are left alone (no v1 importer
/// read the key from them either).
fn migrate_v1_to_v2(meta: &mut MetaSidecar) -> Result<(), String> {
    meta.settings = settings_without_key(meta.settings.take(), LOSSLESS_CLIPS_KEY);
    Ok(())
}

/// The versions a built-in migration step leaves (`from` side), for `cargo xtask check-formats`
/// to verify a version bump ships with a migrator from the previous version.
pub fn meta_migration_sources() -> Vec<u32> {
    builtin_migrations().iter().map(|s| s.from).collect()
}

/// The serde field-list fingerprint of the `.meta` format (hashed by `cargo xtask check-formats`).
///
/// The root struct *and* every nested struct are listed, so a shape change anywhere in the tree
/// changes the hash; the enums' variant names (canonical + alias spellings) cover wire renames.
pub fn meta_schema_fingerprint() -> String {
    regia_core::schema::join_field_lists(&[
        regia_core::schema::serde_field_names::<MetaSidecar>(),
        regia_core::schema::serde_field_names::<SubAssetEntry>(),
        regia_core::schema::serde_field_names::<Provenance>(),
        regia_core::schema::serde_variant_names::<ProvenanceTool>(),
        regia_core::schema::serde_variant_names::<ReviewerState>(),
        META_V2_SETTINGS_KEYS
            .iter()
            .chain(META_V3_FRACTURE_KEYS)
            .chain(std::iter::once(&LOSSLESS_CLIP_NAMES_KEY))
            .chain(META_V4_RETARGET_KEYS)
            .chain(std::iter::once(&ATTACH_POINTS_KEY))
            .map(|key| (*key).to_string())
            .collect(),
        META_V3_FRACTURE_KEYS
            .iter()
            .map(|key| format!("{FRACTURE_SETTINGS_KEY}.{key}"))
            .collect(),
        META_V4_RETARGET_KEYS
            .iter()
            .map(|key| format!("retarget.{key}"))
            .collect(),
        regia_core::schema::serde_field_names::<StaticAttachPoint>()
            .into_iter()
            .map(|field| format!("{ATTACH_POINTS_KEY}.{field}"))
            .collect(),
    ])
}

/// Path to the sidecar for a source asset.
pub fn meta_path_for(source: &Path) -> PathBuf {
    let mut buf = source.to_path_buf();
    let file_name = source
        .file_name()
        .map(|f| f.to_string_lossy().to_string())
        .unwrap_or_default();
    buf.set_file_name(format!("{file_name}.meta"));
    buf
}

/// Errors working with `.meta` files.
#[derive(Debug, Error)]
pub enum MetaError {
    /// RON parse/serialize failure.
    #[error("meta ron error: {0}")]
    Ron(String),

    /// Unsupported `format_version`.
    #[error("unsupported meta format version {found} (supported: {supported})")]
    UnsupportedVersion {
        /// Version in file.
        found: u32,
        /// Supported version.
        supported: u32,
    },

    /// Missing asset id.
    #[error("meta is missing id")]
    MissingId,

    /// Missing importer name.
    #[error("meta is missing importer")]
    MissingImporter,

    /// A migration step failed or is missing.
    #[error("meta migration failed: {0}")]
    Migration(String),

    /// IO error.
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

#[cfg(test)]
mod v3_tests {
    use super::*;

    #[test]
    fn the_v2_to_v3_step_drops_only_the_v3_fracture_keys() {
        let named = Some(
            "(meshlets: true, fracture: Some((chunks: 8, support_box: Some((min: (0.0, 0.0, 0.0), max: (1.0, 1.0, \
             1.0))), seed: 2, sites: Some(impact(at: (0.0, 0.0, 0.0), bias: 1.0)))))"
                .to_string(),
        );
        assert_eq!(
            settings_without_v3_fracture_keys(named).as_deref(),
            Some("(meshlets: true, fracture: Some((chunks: 8, seed: 2)))")
        );
        let bare = Some("(fracture: (sites: None))".to_string());
        assert_eq!(
            settings_without_v3_fracture_keys(bare).as_deref(),
            Some("(fracture: ())")
        );
        for kept in [
            "(meshlets: true)",
            "(fracture: Some((chunks: 8)))",
            "(fracture: None)",
            "not ron (",
        ] {
            assert_eq!(
                settings_without_v3_fracture_keys(Some(kept.to_string())).as_deref(),
                Some(kept),
                "{kept}"
            );
        }
        assert_eq!(settings_without_v3_fracture_keys(None), None);
    }

    /// ADR-10705: `.meta` v3 is one step for two lanes. The v2 -> v3 step drops ADR-10569's
    /// `support_box` and `sites` and leaves ADR-10405's `bias`, `impact_at`, `clusters` and
    /// `spread` as that step did; the fingerprint lists all six keys.
    #[test]
    fn the_one_v3_step_keeps_the_adr_10405_keys_and_drops_the_adr_10569_keys() {
        let v2 = Some(
            "(fracture: Some((chunks: 8, bias: 1.5, impact_at: Some((0.0, 1.0, 0.0)), support_box: Some((min: \
             (0.0, 0.0, 0.0), max: (1.0, 1.0, 1.0))), clusters: Some(3), spread: Some(0.2), sites: None)))"
                .to_string(),
        );
        assert_eq!(
            settings_without_v3_fracture_keys(v2).as_deref(),
            Some(
                "(fracture: Some((chunks: 8, bias: 1.5, impact_at: Some((0.0, 1.0, 0.0)), clusters: Some(3), spread: Some(0.2))))"
            )
        );
        for key in META_V3_DROPPED_FRACTURE_KEYS {
            assert!(META_V3_FRACTURE_KEYS.contains(key), "{key}");
        }
        for key in ["bias", "impact_at", "clusters", "spread"] {
            assert!(META_V3_FRACTURE_KEYS.contains(&key), "{key}");
            assert!(!META_V3_DROPPED_FRACTURE_KEYS.contains(&key), "{key}");
        }
        assert!(
            meta_schema_fingerprint().contains("support_box")
                && meta_schema_fingerprint().contains("clusters")
        );
    }
}

/// Terrain importer's optional WGS84 grid-center anchor inside `.meta` v3 settings.
pub const GEOREFERENCE_SETTINGS_KEY: &str = "georeference";

/// WGS84 ellipsoidal anchor of a meter-spaced terrain grid (spec 137).
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TerrainGeoreference {
    /// Geodetic latitude, degrees in [-90, 90].
    pub latitude_deg: f64,
    /// Longitude, degrees in [-180, 180].
    pub longitude_deg: f64,
    /// Ellipsoidal altitude, meters in [-12000, 100000].
    pub altitude_m: f64,
}

impl TerrainGeoreference {
    /// Checks coordinate ranges and rejects nonfinite values.
    ///
    /// # Errors
    /// A message identifying an invalid coordinate.
    pub fn validate(&self) -> Result<(), String> {
        if !self.latitude_deg.is_finite() || !(-90.0..=90.0).contains(&self.latitude_deg) {
            return Err("latitude_deg must be finite in [-90, 90]".into());
        }
        if !self.longitude_deg.is_finite() || !(-180.0..=180.0).contains(&self.longitude_deg) {
            return Err("longitude_deg must be finite in [-180, 180]".into());
        }
        if !self.altitude_m.is_finite() || !(-12000.0..=100000.0).contains(&self.altitude_m) {
            return Err("altitude_m must be finite in [-12000, 100000]".into());
        }
        Ok(())
    }

    /// ECEF position and east/up/south unit vectors, in that order, in double precision.
    ///
    /// # Errors
    /// Invalid coordinates, as in `validate`.
    pub fn local_frame(&self) -> Result<[[f64; 3]; 4], String> {
        self.validate()?;
        let (sin_lat, cos_lat) = self.latitude_deg.to_radians().sin_cos();
        let (sin_lon, cos_lon) = self.longitude_deg.to_radians().sin_cos();
        let flattening = 1.0 / 298.257_223_563;
        let eccentricity_sq = flattening * (2.0 - flattening);
        let radius = 6_378_137.0 / (1.0 - eccentricity_sq * sin_lat * sin_lat).sqrt();
        Ok([
            [
                (radius + self.altitude_m) * cos_lat * cos_lon,
                (radius + self.altitude_m) * cos_lat * sin_lon,
                (radius * (1.0 - eccentricity_sq) + self.altitude_m) * sin_lat,
            ],
            [-sin_lon, cos_lon, 0.0],
            [cos_lat * cos_lon, cos_lat * sin_lon, sin_lat],
            [cos_lon * sin_lat, sin_lon * sin_lat, -cos_lat],
        ])
    }
}

/// Reads and validates a terrain anchor from opaque importer settings; absent means local-only.
///
/// Settings that do not parse as a RON object carry no anchor: earlier releases never read terrain
/// settings, so such text keeps the cook it had (ADR-12607).
///
/// # Errors
/// Malformed anchor fields or coordinate ranges of a present `georeference` key.
pub fn terrain_georeference(settings: Option<&str>) -> Result<Option<TerrainGeoreference>, String> {
    let Some(settings) = settings.filter(|s| !s.trim().is_empty()) else {
        return Ok(None);
    };
    let Ok(object) = crate::import_rules::SettingsObject::parse(settings) else {
        return Ok(None);
    };
    let Some(anchor) = object.get(GEOREFERENCE_SETTINGS_KEY) else {
        return Ok(None);
    };
    let anchor: TerrainGeoreference = ron::from_str(anchor).map_err(|e| e.to_string())?;
    anchor.validate()?;
    Ok(Some(anchor))
}

#[cfg(test)]
mod georeference_tests {
    use super::*;

    #[test]
    fn wgs84_frame_is_finite_and_orthonormal_at_boundaries() {
        for latitude_deg in [-90.0, 0.0, 45.0, 90.0] {
            for longitude_deg in [-180.0, 0.0, 180.0] {
                let anchor = TerrainGeoreference {
                    latitude_deg,
                    longitude_deg,
                    altitude_m: 0.0,
                };
                let frame = anchor.local_frame().expect("frame");
                assert!(frame.into_iter().flatten().all(f64::is_finite));
                for (i, a) in frame[1..].iter().enumerate() {
                    for (j, b) in frame[1..].iter().enumerate() {
                        let dot: f64 = a.iter().zip(b).map(|(x, y)| x * y).sum();
                        assert!((dot - if i == j { 1.0 } else { 0.0 }).abs() < 1e-12);
                    }
                }
            }
        }
        assert!(
            TerrainGeoreference {
                latitude_deg: f64::NAN,
                longitude_deg: 0.0,
                altitude_m: 0.0
            }
            .validate()
            .is_err()
        );
    }

    #[test]
    fn meta_v3_roundtrip_and_v2_migration_leave_terrain_settings_as_written() {
        let mut meta = MetaSidecar::new("terrain", AssetId::new_random());
        meta.settings =
            Some("(georeference:(latitude_deg:45.0,longitude_deg:-73.0,altitude_m:15.0),keep:true)".into());
        let current = MetaSidecar::from_ron(meta.to_ron_string().expect("encode").as_bytes()).expect("v3");
        assert!(
            terrain_georeference(current.settings.as_deref())
                .expect("anchor")
                .is_some()
        );
        meta.format_version = 2;
        let migrated = MetaSidecar::from_ron(
            ron::ser::to_string(&meta)
                .expect("historical v2 fixture")
                .as_bytes(),
        )
        .expect("migration");
        assert_eq!(migrated.format_version, META_FORMAT_VERSION);
        // The released v2 -> v3 step only touches the fracture block and v3 -> v4 only the
        // lossless clip names key; the anchor is an additive v3 key, so a v2 terrain sidecar keeps
        // its settings text unchanged.
        assert_eq!(migrated.settings, meta.settings);
        assert!(
            terrain_georeference(migrated.settings.as_deref())
                .expect("settings")
                .is_some()
        );
    }

    #[test]
    fn settings_without_a_valid_anchor_key_read_as_local_and_bad_anchors_refuse() {
        assert_eq!(terrain_georeference(None), Ok(None));
        assert_eq!(terrain_georeference(Some("  ")), Ok(None));
        assert_eq!(terrain_georeference(Some("not ron (")), Ok(None));
        assert_eq!(terrain_georeference(Some("(keep:true)")), Ok(None));
        assert!(terrain_georeference(Some("(georeference:\"text\")")).is_err());
        assert!(
            terrain_georeference(Some(
                "(georeference:(latitude_deg:91.0,longitude_deg:0.0,altitude_m:0.0))"
            ))
            .is_err()
        );
    }

    #[test]
    fn anchor_is_not_part_of_the_frozen_v3_schema_fingerprint() {
        let fingerprint = meta_schema_fingerprint();
        assert!(!fingerprint.contains(GEOREFERENCE_SETTINGS_KEY), "{fingerprint}");
        assert!(!fingerprint.contains("latitude_deg"), "{fingerprint}");
    }

    #[test]
    fn migration_preserves_other_importers_opaque_georeference_keys() {
        let mut meta = MetaSidecar::new("custom_importer", AssetId::new_random());
        meta.format_version = 2;
        meta.settings = Some("(georeference: \"custom coordinate metadata\")".into());
        crate::import_rules::SettingsObject::parse(meta.settings.as_deref().expect("settings"))
            .expect("valid RON settings");
        let migrated = MetaSidecar::from_ron(
            ron::ser::to_string(&meta)
                .expect("historical v2 fixture")
                .as_bytes(),
        )
        .expect("migration");
        assert_eq!(migrated.format_version, META_FORMAT_VERSION);
        assert_eq!(migrated.settings, meta.settings);
    }
}

#[cfg(test)]
mod attach_points_tests {
    use super::*;

    fn sample_meta(version: u32, settings: Option<&str>) -> String {
        let id = "67e55044-10b1-426f-9247-bb680e5fe0c8";
        match settings {
            Some(text) => format!(
                "(\n    format_version: {version},\n    id: \"{id}\",\n    importer: \"gltf\",\n    settings: {text:?},\n)\n"
            ),
            None => {
                format!("(\n    format_version: {version},\n    id: \"{id}\",\n    importer: \"gltf\",\n)\n")
            }
        }
    }

    #[test]
    fn kib_static_attachment_import_meta_roundtrip_and_validation() {
        let base = Some("(forward: Keep, scale: 1.5, meshlets: true)");
        let points = vec![
            StaticAttachPoint::new("muzzle", [0.0, 0.25, -1.2], [0.0, 0.0, 0.0, 1.0]),
            StaticAttachPoint::new("scope", [0.0, 0.4, 0.1], [0.0, 0.707_106_77, 0.0, 0.707_106_77]),
        ];
        let updated = with_static_attach_points(base, &points)
            .expect("write attach_points")
            .expect("non-empty settings");
        assert!(updated.contains("forward: Keep"));
        assert!(updated.contains("scale: 1.5"));
        assert!(updated.contains("meshlets: true"));
        let decoded = static_attach_points(Some(&updated)).expect("decode attach_points");
        assert_eq!(decoded, points);

        let cleared = with_static_attach_points(Some(&updated), &[])
            .expect("clear attach_points")
            .expect("unrelated settings kept");
        assert_eq!(cleared, "(forward: Keep, scale: 1.5, meshlets: true)");
        assert!(with_static_attach_points(None, &[]).expect("empty").is_none());

        // Refusals: empty name, whitespace padding, duplicate, non-finite, zero quaternion, non-unit.
        assert!(StaticAttachPoint::at_origin("").validate().is_err());
        assert!(StaticAttachPoint::at_origin(" muzzle ").validate().is_err());
        assert!(StaticAttachPoint::at_origin("bad\nname").validate().is_err());
        assert!(
            StaticAttachPoint::new("a", [f32::NAN, 0.0, 0.0], [0.0, 0.0, 0.0, 1.0])
                .validate()
                .is_err()
        );
        assert!(
            StaticAttachPoint::new("a", [0.0, 0.0, 0.0], [0.0, 0.0, 0.0, 0.0])
                .validate()
                .is_err()
        );
        assert!(
            StaticAttachPoint::new("a", [0.0, 0.0, 0.0], [0.0, 0.0, 0.0, 2.0])
                .validate()
                .is_err()
        );
        assert!(
            validate_attach_points(&[
                StaticAttachPoint::at_origin("dup"),
                StaticAttachPoint::at_origin("dup"),
            ])
            .is_err()
        );
        // Existing unparseable settings must not be silently overwritten.
        assert!(with_static_attach_points(Some("(broken"), &points).is_err());
    }

    #[test]
    fn kib_static_attachment_import_old_versions_migrate_and_future_refuses() {
        let with_both = "(forward: Keep, attach_points: [(name: \"old\", position: (1.0, 2.0, 3.0), rotation: (0.0, 0.0, 0.0, 1.0))], meshlets: true)";
        for v in [1, 2, 3, 4] {
            let migrated = MetaSidecar::from_ron(sample_meta(v, Some(with_both)).as_bytes())
                .unwrap_or_else(|e| panic!("v{v} should migrate: {e}"));
            assert_eq!(migrated.format_version, META_FORMAT_VERSION);
            assert_eq!(
                migrated.settings.as_deref(),
                Some("(forward: Keep, meshlets: true)"),
                "v{v} migration drops attach_points and preserves unrelated settings"
            );
            assert!(
                static_attach_points(migrated.settings.as_deref())
                    .expect("empty")
                    .is_empty()
            );
        }
        // v5 keeps attach_points and unrelated settings.
        let v5 = MetaSidecar::from_ron(sample_meta(5, Some(with_both)).as_bytes()).expect("v5");
        assert_eq!(v5.format_version, META_FORMAT_VERSION);
        assert_eq!(v5.settings.as_deref(), Some(with_both));
        let pts = static_attach_points(v5.settings.as_deref()).expect("v5 attach_points");
        assert_eq!(pts.len(), 1);
        assert_eq!(pts[0].name, "old");

        // Future version refuses cleanly.
        let future = sample_meta(META_FORMAT_VERSION + 1, Some(with_both));
        assert!(matches!(
            MetaSidecar::from_ron(future.as_bytes()),
            Err(MetaError::UnsupportedVersion { found, supported })
                if found == META_FORMAT_VERSION + 1 && supported == META_FORMAT_VERSION
        ));

        // Schema fingerprint includes attach_points and its fields.
        let fp = meta_schema_fingerprint();
        assert!(fp.contains("attach_points"), "{fp}");
        assert!(fp.contains("attach_points.name"), "{fp}");
        assert!(fp.contains("attach_points.position"), "{fp}");
        assert!(fp.contains("attach_points.rotation"), "{fp}");
    }
}
