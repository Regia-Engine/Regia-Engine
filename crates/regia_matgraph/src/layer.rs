// SPDX-License-Identifier: MPL-2.0
//! Reusable material layer assets (`.matlayer.ron`, format `matlayer` v1, ADR-14432) and the
//! [`MaterialLayerSlot`] entries stacked on a [`crate::format::MaterialGraph`] (MAT-10).
//!
//! A [`MaterialLayer`] encapsulates a reusable surface sub-graph (`params`, `textures`,
//! `switches`, `functions`, `nodes`, and [`SurfaceOutputs`]) so multiple materials can stack and
//! blend layers without duplicating node trees.

use std::collections::BTreeMap;

use regia_core::version;
use serde::{Deserialize, Serialize};

use crate::format::{FunctionSource, Node, ParamDecl, ParamValue, SurfaceOutputs, SwitchDecl, TextureDecl};

/// Current `.matlayer.ron` format version (v1, format batch 4, ADR-14432).
pub const MATLAYER_FORMAT_VERSION: u32 = 1;

/// Errors reading, writing, or validating a `.matlayer.ron` file.
#[derive(Debug, thiserror::Error)]
pub enum LayerError {
    /// The file is newer than this engine.
    #[error("material layer format v{found} is newer than this engine (v{expected}); upgrade the engine")]
    NewerVersion {
        /// Version in the file.
        found: u32,
        /// Newest version this build reads.
        expected: u32,
    },
    /// The file declared version 0.
    #[error("material layer format version 0 is invalid")]
    ZeroVersion,
    /// The RON did not parse or serialize.
    #[error("material layer RON: {0}")]
    Ron(String),
    /// A parameter or switch declaration failed validation.
    #[error("material layer invalid: {0}")]
    Invalid(String),
}

fn default_one() -> f32 {
    1.0
}

fn default_true() -> bool {
    true
}

fn is_one(value: &f32) -> bool {
    (*value - 1.0).abs() <= f32::EPSILON
}

fn is_true(value: &bool) -> bool {
    *value
}

/// One layer entry in a [`crate::format::MaterialGraph::layers`] stack (`.matgraph.ron` v7,
/// MAT-10). Layers apply in list order; each entry references a `.matlayer.ron` asset with an
/// optional blend mask and parameter/texture overrides.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MaterialLayerSlot {
    /// Display name of this slot within the material's layer stack.
    pub name: String,
    /// Project-relative path of the `.matlayer.ron` asset.
    pub layer: String,
    /// Optional blend function or blend asset path (empty / `None` = standard linear surface blend).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blend: Option<String>,
    /// Optional scalar node name in the owning material graph driving this layer's blend mask `[0, 1]`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mask_node: Option<String>,
    /// Scalar blend weight in `0..=1` (default `1.0`).
    #[serde(default = "default_one", skip_serializing_if = "is_one")]
    pub weight: f32,
    /// Whether this layer participates in blending (default `true`).
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    pub enabled: bool,
    /// Per-slot overrides for parameters declared by the referenced layer.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub param_overrides: BTreeMap<String, ParamValue>,
    /// Per-slot overrides for textures declared by the referenced layer.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub texture_overrides: BTreeMap<String, String>,
}

impl MaterialLayerSlot {
    /// Creates an enabled layer slot at full weight with no overrides.
    #[must_use]
    pub fn new(name: impl Into<String>, layer: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            layer: layer.into(),
            blend: None,
            mask_node: None,
            weight: 1.0,
            enabled: true,
            param_overrides: BTreeMap::new(),
            texture_overrides: BTreeMap::new(),
        }
    }
}

/// A `.matlayer.ron` document: a reusable surface layer asset (MAT-10).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MaterialLayer {
    /// Format version ([`MATLAYER_FORMAT_VERSION`]).
    pub format_version: u32,
    /// Display name.
    #[serde(default)]
    pub name: String,
    /// Library category shown in the editor browser.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub category: String,
    /// Short description shown in the editor browser.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    /// Parameters exposed to slots that instantiate this layer.
    #[serde(default)]
    pub params: Vec<ParamDecl>,
    /// Textures sampled by this layer.
    #[serde(default)]
    pub textures: Vec<TextureDecl>,
    /// Static switches of this layer.
    #[serde(default)]
    pub switches: Vec<SwitchDecl>,
    /// Functions used inside this layer.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub functions: BTreeMap<String, FunctionSource>,
    /// Nodes by name.
    pub nodes: BTreeMap<String, Node>,
    /// Surface outputs produced by this layer.
    pub output: SurfaceOutputs,
}

impl MaterialLayer {
    /// Creates an empty material layer at [`MATLAYER_FORMAT_VERSION`].
    #[must_use]
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            format_version: MATLAYER_FORMAT_VERSION,
            name: name.into(),
            category: String::new(),
            description: String::new(),
            params: Vec::new(),
            textures: Vec::new(),
            switches: Vec::new(),
            functions: BTreeMap::new(),
            nodes: BTreeMap::new(),
            output: SurfaceOutputs::default(),
        }
    }

    /// Parses a `.matlayer.ron` document, rejecting newer or zero versions and invalid metadata.
    ///
    /// # Errors
    ///
    /// [`LayerError`] for an unsupported version, invalid RON, or invalid parameter/switch metadata.
    pub fn from_ron(text: &str) -> Result<Self, LayerError> {
        let found = version::peek_ron_version(text).map_err(LayerError::Ron)?;
        if found == 0 {
            return Err(LayerError::ZeroVersion);
        }
        if found > MATLAYER_FORMAT_VERSION {
            return Err(LayerError::NewerVersion {
                found,
                expected: MATLAYER_FORMAT_VERSION,
            });
        }
        let layer: Self = ron::from_str(text).map_err(|e| LayerError::Ron(e.to_string()))?;
        layer.validate()?;
        Ok(layer)
    }

    /// Validates parameter metadata and switch tier names.
    ///
    /// # Errors
    ///
    /// [`LayerError::Invalid`] describing the first violation found.
    pub fn validate(&self) -> Result<(), LayerError> {
        for p in &self.params {
            if let Some(err) = p.metadata_error() {
                return Err(LayerError::Invalid(format!("parameter `{}`: {err}", p.name)));
            }
        }
        for s in &self.switches {
            if let Some(tier) = s.unknown_tier() {
                return Err(LayerError::Invalid(format!(
                    "switch `{}`: unknown tier `{tier}`",
                    s.name
                )));
            }
        }
        Ok(())
    }

    /// Serializes to pretty RON.
    ///
    /// # Errors
    ///
    /// [`LayerError::Ron`] if serialization fails.
    pub fn to_ron(&self) -> Result<String, LayerError> {
        ron::ser::to_string_pretty(self, regia_core::ron_pretty()).map_err(|e| LayerError::Ron(e.to_string()))
    }
}

/// The `from` versions migrated to [`MATLAYER_FORMAT_VERSION`] (empty at v1).
#[must_use]
pub fn matlayer_migration_sources() -> Vec<u32> {
    Vec::new()
}

/// The serde schema fingerprint of `.matlayer.ron` (hashed by `cargo xtask check-formats`).
#[must_use]
pub fn matlayer_schema_fingerprint() -> String {
    use crate::format::{
        Channel, CodeInput, CodeOutput, ColorSpace, FunctionInput, MaterialFunction, NormalBlend,
        NormalSpace, ParamRange, ValueType,
    };
    use regia_core::schema::{
        join_field_lists, serde_field_names, serde_variant_names, serde_variant_shapes,
    };
    join_field_lists(&[
        serde_field_names::<MaterialLayer>(),
        serde_field_names::<ParamDecl>(),
        serde_field_names::<ParamRange>(),
        serde_field_names::<TextureDecl>(),
        serde_field_names::<SwitchDecl>(),
        serde_field_names::<MaterialFunction>(),
        serde_field_names::<FunctionInput>(),
        serde_field_names::<CodeInput>(),
        serde_field_names::<CodeOutput>(),
        serde_field_names::<SurfaceOutputs>(),
        serde_variant_names::<FunctionSource>(),
        serde_variant_names::<ValueType>(),
        serde_variant_names::<ParamValue>(),
        serde_variant_names::<ColorSpace>(),
        serde_variant_names::<Channel>(),
        serde_variant_names::<NormalBlend>(),
        serde_variant_names::<Node>(),
        serde_variant_shapes::<Node>(),
        serde_variant_names::<NormalSpace>(),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matlayer_v1_round_trips_and_rejects_newer() {
        let mut layer = MaterialLayer::new("RustOverlay");
        layer.category = "Weathering".to_string();
        layer.description = "Oxidized iron patina layer".to_string();
        layer
            .params
            .push(ParamDecl::new("rust_tint", ParamValue::Color([0.45, 0.16, 0.08])));
        layer
            .nodes
            .insert("tint".to_string(), Node::Param("rust_tint".to_string()));
        layer.output.base_color = Some("tint".to_string());

        let ron = layer.to_ron().expect("serialize");
        let parsed = MaterialLayer::from_ron(&ron).expect("parse");
        assert_eq!(parsed, layer);

        let newer = format!(
            "(format_version: {}, nodes: {{}}, output: ())",
            MATLAYER_FORMAT_VERSION + 1
        );
        assert!(matches!(
            MaterialLayer::from_ron(&newer),
            Err(LayerError::NewerVersion { .. })
        ));
    }
}
