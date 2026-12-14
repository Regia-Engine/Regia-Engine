// SPDX-License-Identifier: MPL-2.0
//! The read-only prefab an imported model generates (`docs/formats/model-prefab.md`, ADR-10191 (5),
//! ADR-12509 (5)).
//!
//! Every glTF import writes one [`ModelPrefab`], the `prefab/model` sub-asset
//! ([`MODEL_PREFAB_SUB_PATH`]) beside the `model` sub-asset. It instantiates as the model itself
//! does: one root entity, named for the source file ([`ModelPrefab::root_name_for`]), that draws the
//! whole model (`MeshSource { mesh: <source path> }`). A per-node hierarchy is not possible while the
//! cook bakes node transforms into the mesh parts.
//!
//! The prefab is read-only by origin: it is an import sub-asset, the cook rewrites it on every
//! re-import, so the prefab editor opens it read-only and never saves over it. "Create prefab from"
//! derives a user `.prefab.ron` from it instead.
//!
//! The payload names the model by its sub-asset id, never by path or file name: a moved or renamed
//! source keeps its `.meta` ids, and the path is resolved from the asset registry when the prefab is
//! instantiated.

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::cooked_header::{CookedHeader, decode_cooked_file};
use crate::id::AssetId;
use crate::loader::AssetTypeTag;

/// [`ModelPrefab::format_version`] written by this build.
pub const MODEL_PREFAB_FORMAT_VERSION: u32 = 1;

/// Reflect type path of the cooked payload (the `FCKD` header's type tag hashes it).
pub const MODEL_PREFAB_TYPE_PATH: &str = "regia_asset::ModelPrefab";

/// Sub-asset path of a glTF's generated prefab (`AssetId::sub_asset(gltf, "prefab/model")`).
pub const MODEL_PREFAB_SUB_PATH: &str = "prefab/model";

/// Most characters of a root entity name made by [`ModelPrefab::root_name_for`].
pub const MAX_MODEL_PREFAB_ROOT_NAME_CHARS: usize = 256;

/// The prefab built from an imported model.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelPrefab {
    /// [`MODEL_PREFAB_FORMAT_VERSION`].
    pub format_version: u32,
    /// Id of the `model` sub-asset of the same source, which the root entity draws (the id the
    /// import recorded in the `.meta`, which a rename-preserving re-import may keep).
    pub model: AssetId,
}

/// Why a [`ModelPrefab`] was refused.
#[derive(Debug, Error)]
pub enum ModelPrefabError {
    /// The payload does not decode.
    #[error("cooked model prefab does not decode: {0}")]
    Postcard(#[from] postcard::Error),
    /// A version this build does not read (the cooker rebuilds it).
    #[error("model prefab version {found} (this build reads {supported})")]
    UnsupportedVersion {
        /// Version in the payload.
        found: u32,
        /// [`MODEL_PREFAB_FORMAT_VERSION`].
        supported: u32,
    },
    /// A rule of the format is broken.
    #[error("model prefab: {0}")]
    Invalid(String),
    /// The file is a cooked asset of another type.
    #[error("cooked file is not a model prefab")]
    WrongType,
    /// The cooked file's framing is damaged.
    #[error("cooked file: {0}")]
    Cooked(String),
}

impl ModelPrefabError {
    /// The agent error code: lowercase ASCII, digits and `_`.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::Postcard(_) | Self::Cooked(_) => "model_prefab_corrupt",
            Self::UnsupportedVersion { .. } => "model_prefab_version",
            Self::Invalid(_) => "model_prefab_invalid",
            Self::WrongType => "model_prefab_wrong_type",
        }
    }
}

impl ModelPrefab {
    /// The prefab that draws the model sub-asset `model`.
    #[must_use]
    pub fn new(model: AssetId) -> Self {
        Self {
            format_version: MODEL_PREFAB_FORMAT_VERSION,
            model,
        }
    }

    /// The root entity's name for a source path: its file stem, `Model` when it has none.
    #[must_use]
    pub fn root_name_for(source_path: &str) -> String {
        let file = source_path.rsplit(['/', '\\']).next().unwrap_or("");
        let stem = file.split('.').next().unwrap_or("");
        if stem.is_empty() {
            "Model".to_string()
        } else {
            stem.chars().take(MAX_MODEL_PREFAB_ROOT_NAME_CHARS).collect()
        }
    }

    /// Serialize to postcard bytes.
    pub fn to_postcard(&self) -> Result<Vec<u8>, postcard::Error> {
        postcard::to_allocvec(self)
    }

    /// Deserialize and validate. The version is read and checked before the rest.
    pub fn from_postcard(bytes: &[u8]) -> Result<Self, ModelPrefabError> {
        let (version, _): (u32, _) = postcard::take_from_bytes(bytes)?;
        if version != MODEL_PREFAB_FORMAT_VERSION {
            return Err(ModelPrefabError::UnsupportedVersion {
                found: version,
                supported: MODEL_PREFAB_FORMAT_VERSION,
            });
        }
        let prefab: Self = postcard::from_bytes(bytes)?;
        prefab.validate()?;
        Ok(prefab)
    }

    /// Checks every rule of `docs/formats/model-prefab.md`: the version and a model id that is not
    /// nil.
    pub fn validate(&self) -> Result<(), ModelPrefabError> {
        if self.format_version != MODEL_PREFAB_FORMAT_VERSION {
            return Err(ModelPrefabError::UnsupportedVersion {
                found: self.format_version,
                supported: MODEL_PREFAB_FORMAT_VERSION,
            });
        }
        if self.model.is_nil() {
            return Err(ModelPrefabError::Invalid("model is the nil asset id".to_string()));
        }
        Ok(())
    }
}

impl AssetTypeTag {
    /// Tag for [`ModelPrefab`].
    pub fn model_prefab() -> Self {
        Self(regia_core::id::TypePathHash::of(MODEL_PREFAB_TYPE_PATH))
    }
}

/// Decodes a cooked model prefab file (`FCKD` header plus payload) and validates it.
pub fn load_model_prefab_bytes(bytes: &[u8]) -> Result<(CookedHeader, ModelPrefab), ModelPrefabError> {
    let (header, payload) = decode_cooked_file(bytes).map_err(|e| ModelPrefabError::Cooked(e.to_string()))?;
    if header.type_tag != AssetTypeTag::model_prefab().0 {
        return Err(ModelPrefabError::WrongType);
    }
    let prefab = ModelPrefab::from_postcard(payload)?;
    Ok((header, prefab))
}

/// The version of a cooked model prefab file, `Ok(None)` for a cooked file of another type
/// (`regia upgrade-project` probe; `.fckd` is shared by every cooked type).
pub fn model_prefab_file_version(bytes: &[u8]) -> Result<Option<u32>, String> {
    let (header, payload) = decode_cooked_file(bytes).map_err(|e| e.to_string())?;
    if header.type_tag != AssetTypeTag::model_prefab().0 {
        return Ok(None);
    }
    postcard::take_from_bytes::<u32>(payload)
        .map(|(version, _)| Some(version))
        .map_err(|e| e.to_string())
}

/// The `from` versions with a registered migration step (none: version 1 is the first).
#[must_use]
pub fn model_prefab_migration_sources() -> Vec<u32> {
    Vec::new()
}

/// The format's field names, for the frozen-format gate (`docs/formats/format-hashes.ron`).
#[must_use]
pub fn model_prefab_schema_fingerprint() -> String {
    use regia_core::schema::{join_field_lists, serde_field_names};
    join_field_lists(&[serde_field_names::<ModelPrefab>()])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prefab() -> ModelPrefab {
        ModelPrefab::new(AssetId::new_random())
    }

    #[test]
    fn round_trips_through_postcard() {
        let prefab = prefab();
        let bytes = prefab.to_postcard().expect("encode");
        assert_eq!(ModelPrefab::from_postcard(&bytes).expect("decode"), prefab);
    }

    #[test]
    fn the_root_name_is_the_file_stem() {
        assert_eq!(ModelPrefab::root_name_for("props/crate.glb"), "crate");
        assert_eq!(ModelPrefab::root_name_for("props\\Barrel.v2.gltf"), "Barrel");
        assert_eq!(ModelPrefab::root_name_for("props/.glb"), "Model");
        assert_eq!(ModelPrefab::root_name_for(""), "Model");
    }

    #[test]
    fn refuses_another_version_before_the_body() {
        let mut newer = prefab();
        newer.format_version = MODEL_PREFAB_FORMAT_VERSION + 1;
        let bytes = newer.to_postcard().expect("encode");
        let error = ModelPrefab::from_postcard(&bytes).expect_err("newer");
        assert_eq!(error.code(), "model_prefab_version");
        // A lone version varint of another version is refused by number, not as a short body.
        let error = ModelPrefab::from_postcard(&[0]).expect_err("version 0");
        assert!(matches!(
            error,
            ModelPrefabError::UnsupportedVersion { found: 0, .. }
        ));
        let error = ModelPrefab::from_postcard(&[MODEL_PREFAB_FORMAT_VERSION as u8]).expect_err("short");
        assert_eq!(error.code(), "model_prefab_corrupt");
    }

    #[test]
    fn refuses_a_nil_model() {
        let nil = ModelPrefab::new(AssetId::default());
        assert_eq!(nil.validate().expect_err("nil").code(), "model_prefab_invalid");
        let bytes = nil.to_postcard().expect("encode");
        assert_eq!(
            ModelPrefab::from_postcard(&bytes).expect_err("nil").code(),
            "model_prefab_invalid"
        );
    }

    #[test]
    fn the_file_version_probe_skips_other_types() {
        let bytes = prefab().to_postcard().expect("encode");
        let header = CookedHeader {
            format_version: crate::COOKED_FORMAT_VERSION,
            type_tag: AssetTypeTag::model_prefab().0,
            asset_id: AssetId::new_random(),
            importer_version: crate::pack_importer_version(1, 13, 0),
            dependencies: vec![],
            payload_len: bytes.len() as u64,
        };
        let file = crate::encode_cooked_file(&header, &bytes).expect("file");
        assert_eq!(
            model_prefab_file_version(&file).expect("probe"),
            Some(MODEL_PREFAB_FORMAT_VERSION)
        );
        assert!(load_model_prefab_bytes(&file).is_ok());
        let other = CookedHeader {
            type_tag: AssetTypeTag::prefab_instances().0,
            ..header
        };
        let file = crate::encode_cooked_file(&other, &bytes).expect("file");
        assert_eq!(model_prefab_file_version(&file).expect("probe"), None);
        assert_eq!(
            load_model_prefab_bytes(&file).expect_err("wrong").code(),
            "model_prefab_wrong_type"
        );
    }

    #[test]
    fn the_fingerprint_names_the_fields() {
        let print = model_prefab_schema_fingerprint();
        for name in ["format_version", "model"] {
            assert!(print.contains(name), "{name} missing from {print}");
        }
    }
}
