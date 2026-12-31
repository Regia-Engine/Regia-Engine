// SPDX-License-Identifier: MPL-2.0
//! Normalized-sum layer masks and deterministic largest-remainder byte apportionment.
use super::{MissingRule, RuleError, RuleInputs, TerrainRuleSet, mask_cancellable};
use crate::{LayerWeightMap, MAX_LAYERS, TerrainMap};

/// Baked existing weight-map data and explicit missing-input diagnostics.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LayerBake {
    /// One byte plane per layer; each texel sums to exactly 255.
    pub weights: LayerWeightMap,
    /// Rules skipped because they requested unavailable inputs.
    pub missing: Vec<MissingRule>,
}
impl LayerBake {
    /// BLAKE3 of dimensions, layer count and layer-major bytes, all integers little endian.
    #[must_use]
    pub fn hash(&self) -> String {
        let mut h = blake3::Hasher::new();
        for v in [self.weights.width(), self.weights.height(), self.weights.layers()] {
            h.update(&v.to_le_bytes());
        }
        for l in 0..self.weights.layers() {
            if let Some(plane) = self.weights.plane(l) {
                h.update(plane);
            }
        }
        h.finalize().to_hex().to_string()
    }
}
/// Bakes a normalized sum in stable `(order,list index)` order.
///
/// Products and sums use fixed-order f64. Each texel floors `255*weight/sum`, then gives
/// residual units to the largest fractional remainders, ties to the lower layer index.
/// A zero sum assigns 255 to the explicit fallback layer.
///
/// # Errors
/// Invalid recipes, inputs, target layers or allocation budgets.
pub fn bake_layers(
    map: &TerrainMap,
    rules: &TerrainRuleSet,
    layers: u32,
    inputs: RuleInputs<'_>,
) -> Result<LayerBake, RuleError> {
    bake_layers_cancellable(map, rules, layers, inputs, &|| false)
}
/// [`bake_layers`] with row-granularity cancellation and no partial output on cancel.
///
/// # Errors
/// As [`bake_layers`], or `cancelled`.
pub fn bake_layers_cancellable(
    map: &TerrainMap,
    rules: &TerrainRuleSet,
    layers: u32,
    inputs: RuleInputs<'_>,
    cancel: &dyn Fn() -> bool,
) -> Result<LayerBake, RuleError> {
    let _span = tracing::info_span!("terrain_rule_layers").entered();
    rules.validate()?;
    inputs.validate(map)?;
    if layers == 0
        || layers as usize > MAX_LAYERS
        || u32::from(rules.fallback_layer) >= layers
        || rules.layers.iter().any(|r| u32::from(r.target_layer) >= layers)
    {
        return Err(RuleError(
            "rule target or fallback exceeds material layer count".into(),
        ));
    }
    let mut weights =
        LayerWeightMap::new(map.width(), map.height(), layers).map_err(|e| RuleError(e.to_string()))?;
    let mut sums = vec![[0.0_f64; MAX_LAYERS]; map.heights().len()];
    let mut ordered: Vec<_> = rules.layers.iter().enumerate().collect();
    ordered.sort_by_key(|(index, rule)| (rule.order, *index));
    let mut missing = Vec::new();
    for (index, rule) in ordered {
        let baked = mask_cancellable(map, &rule.ranges, rules.seed, inputs, cancel)?;
        if !baked.missing.is_empty() {
            missing.push(MissingRule {
                index,
                name: rule.name.clone(),
                inputs: baked.missing,
            });
            continue;
        }
        for (sum, value) in sums.iter_mut().zip(baked.values) {
            sum[usize::from(rule.target_layer)] += f64::from(value) * f64::from(rule.weight);
        }
    }
    for (index, sum) in sums.iter().enumerate() {
        if index.is_multiple_of(map.width() as usize) && cancel() {
            return Err(RuleError("cancelled".into()));
        }
        let total: f64 = sum[..layers as usize].iter().sum();
        let mut bytes = [0_u8; MAX_LAYERS];
        if total == 0.0 {
            bytes[usize::from(rules.fallback_layer)] = 255;
        } else {
            let mut remainder = [0.0_f64; MAX_LAYERS];
            let mut assigned = 0_u32;
            for l in 0..layers as usize {
                let exact = (sum[l] / total) * 255.0;
                bytes[l] = exact.floor() as u8;
                remainder[l] = exact - f64::from(bytes[l]);
                assigned += u32::from(bytes[l]);
            }
            for _ in assigned..255 {
                let mut best = 0;
                for l in 1..layers as usize {
                    if remainder[l] > remainder[best] {
                        best = l;
                    }
                }
                bytes[best] += 1;
                remainder[best] = -1.0;
            }
        }
        for (l, byte) in bytes.into_iter().enumerate().take(layers as usize) {
            weights.set(
                l as u32,
                index as u32 % map.width(),
                index as u32 / map.width(),
                byte,
            );
        }
    }
    Ok(LayerBake { weights, missing })
}
