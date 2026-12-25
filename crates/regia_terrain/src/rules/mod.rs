// SPDX-License-Identifier: MPL-2.0
//! Offline terrain rule masks and normalized material baking (spec 26 § 10).
//!
//! Recipes use an additive `.layerrules.ron` format; their outputs use the existing
//! [`crate::LayerWeightMap`] and [`crate::scatter::placement::PlacedInstance`] data.
mod bake;
mod definition;
mod mask;

pub use bake::{LayerBake, bake_layers, bake_layers_cancellable};
pub use definition::{
    InputRange, LAYER_RULES_FORMAT_VERSION, LayerRule, RuleError, RuleInput, ScatterRule, TerrainRuleSet,
    rules_schema_fingerprint,
};
pub use mask::{MaskBake, MissingRule, RuleInputs, mask, mask_cancellable};

/// Largest aligned terrain raster accepted by a rule bake.
pub const MAX_RULE_SAMPLES: usize = 4_194_304;
