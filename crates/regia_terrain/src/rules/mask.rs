// SPDX-License-Identifier: MPL-2.0
//! Shared signal validation and fixed-order range evaluation.
use super::{InputRange, MAX_RULE_SAMPLES, RuleError, RuleInput};
use crate::{LayerWeightMap, TerrainMap};
use regia_core::math::{Rng, det_atan2};
use serde::Serialize;

/// Optional source rasters, aligned one-for-one with TerrainMap samples in row-major order.
/// Supply R1 values in their original units and R6 coverage/wetness in 0..1.
#[derive(Clone, Copy, Default)]
pub struct RuleInputs<'a> {
    /// R1 accumulated discharge or contributing area.
    pub flow: Option<&'a [f32]>,
    /// R1 deposition in meters.
    pub deposition: Option<&'a [f32]>,
    /// R1 loose material in meters.
    pub loose_material: Option<&'a [f32]>,
    /// R6 snow coverage in 0..1.
    pub snow_coverage: Option<&'a [f32]>,
    /// R6 sand coverage in 0..1.
    pub sand_coverage: Option<&'a [f32]>,
    /// Local wetness in 0..1.
    pub wetness: Option<&'a [f32]>,
    /// Existing baked layer weights; scatter only.
    pub layer_weights: Option<&'a LayerWeightMap>,
}
impl RuleInputs<'_> {
    pub(super) fn raster(&self, input: RuleInput) -> Option<&[f32]> {
        match input {
            RuleInput::Flow => self.flow,
            RuleInput::Deposition => self.deposition,
            RuleInput::LooseMaterial => self.loose_material,
            RuleInput::SnowCoverage => self.snow_coverage,
            RuleInput::SandCoverage => self.sand_coverage,
            RuleInput::Wetness => self.wetness,
            _ => None,
        }
    }
    /// Validates the size, finite/nonnegative values and unit ranges of all supplied maps.
    ///
    /// # Errors
    /// Mismatched rasters, non-finite values or an oversized terrain are [`RuleError`].
    pub fn validate(&self, map: &TerrainMap) -> Result<(), RuleError> {
        let len = map.heights().len();
        if len > MAX_RULE_SAMPLES {
            return Err(RuleError("terrain exceeds rule sample budget".into()));
        }
        for input in [
            RuleInput::Flow,
            RuleInput::Deposition,
            RuleInput::LooseMaterial,
            RuleInput::SnowCoverage,
            RuleInput::SandCoverage,
            RuleInput::Wetness,
        ] {
            if let Some(values) = self.raster(input) {
                let unit = matches!(
                    input,
                    RuleInput::SnowCoverage | RuleInput::SandCoverage | RuleInput::Wetness
                );
                if values.len() != len
                    || values
                        .iter()
                        .any(|v| !v.is_finite() || *v < 0.0 || (unit && *v > 1.0))
                {
                    return Err(RuleError(format!(
                        "{} must be aligned, finite and {}",
                        input.name(),
                        if unit { "in 0..1" } else { "nonnegative" }
                    )));
                }
            }
        }
        if let Some(weights) = self.layer_weights
            && (weights.width() != map.width() || weights.height() != map.height())
        {
            return Err(RuleError("layer weight grid does not match terrain".into()));
        }
        Ok(())
    }
    pub(super) fn missing(&self, ranges: &[InputRange]) -> Vec<RuleInput> {
        let mut missing = Vec::new();
        for range in ranges {
            let present = match range.input {
                RuleInput::Height
                | RuleInput::Slope
                | RuleInput::Aspect
                | RuleInput::Curvature
                | RuleInput::Noise => true,
                RuleInput::LayerWeight(i) => self.layer_weights.is_some_and(|w| u32::from(i) < w.layers()),
                input => self.raster(input).is_some(),
            };
            if !present && !missing.contains(&range.input) {
                missing.push(range.input);
            }
        }
        missing
    }
}
/// One skipped rule and every optional signal it lacked.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct MissingRule {
    /// Recipe list index before order sorting.
    pub index: usize,
    /// Diagnostic label.
    pub name: String,
    /// Missing signals in first-use order, without duplicates.
    pub inputs: Vec<RuleInput>,
}
/// One evaluated mask; nonempty `missing` means the entire rule was skipped.
#[derive(Clone, Debug, PartialEq)]
pub struct MaskBake {
    /// Row-major 0..1 values; all zero for a skipped rule.
    pub values: Vec<f32>,
    /// Optional signals the rule requested but did not receive.
    pub missing: Vec<RuleInput>,
}
/// Evaluates input ranges with a deterministic per-sample random signal.
///
/// # Errors
/// Invalid ranges, inputs or work budgets.
pub fn mask(
    map: &TerrainMap,
    ranges: &[InputRange],
    seed: u64,
    inputs: RuleInputs<'_>,
) -> Result<MaskBake, RuleError> {
    mask_cancellable(map, ranges, seed, inputs, &|| false)
}
/// [`mask`] with cooperative cancellation checked at every raster row.
///
/// # Errors
/// As [`mask`], or `cancelled` without publishing partial values.
pub fn mask_cancellable(
    map: &TerrainMap,
    ranges: &[InputRange],
    seed: u64,
    inputs: RuleInputs<'_>,
    cancel: &dyn Fn() -> bool,
) -> Result<MaskBake, RuleError> {
    inputs.validate(map)?;
    if ranges.len() > 16 {
        return Err(RuleError("more than 16 input ranges".into()));
    }
    for range in ranges {
        range.validate()?;
    }
    let missing = inputs.missing(ranges);
    let mut values = vec![0.0; map.heights().len()];
    if !missing.is_empty() {
        return Ok(MaskBake { values, missing });
    }
    let shape_needed = ranges.iter().any(|r| {
        matches!(
            r.input,
            RuleInput::Slope | RuleInput::Aspect | RuleInput::Curvature
        )
    });
    for row in 0..map.height() {
        if cancel() {
            return Err(RuleError("cancelled".into()));
        }
        for col in 0..map.width() {
            let index = (row * map.width() + col) as usize;
            let shape = shape_needed.then(|| crate::cover::shape(map, col, row));
            let mut result = 1.0_f64;
            for range in ranges {
                let value = match range.input {
                    RuleInput::Height => map.heights()[index],
                    RuleInput::Slope => shape
                        .as_ref()
                        .map_or(0.0, |s| det_atan2((s.gx * s.gx + s.gz * s.gz).sqrt() as f32, 1.0)),
                    RuleInput::Aspect => shape.as_ref().map_or(0.0, |s| {
                        if s.gx == 0.0 && s.gz == 0.0 {
                            0.0
                        } else {
                            let a = det_atan2(-s.gx as f32, s.gz as f32);
                            if a < 0.0 { a + std::f32::consts::TAU } else { a }
                        }
                    }),
                    RuleInput::Curvature => shape.as_ref().map_or(0.0, |s| s.curvature as f32),
                    RuleInput::Noise => {
                        Rng::new(crate::scatter::cell_seed(seed, col as i32, row as i32)).f32()
                    }
                    RuleInput::LayerWeight(i) => inputs
                        .layer_weights
                        .map_or(0.0, |w| f32::from(w.get(u32::from(i), col, row)) / 255.0),
                    input => inputs.raster(input).map_or(0.0, |v| v[index]),
                };
                if !value.is_finite() {
                    return Err(RuleError(format!("non-finite derived {}", range.input.name())));
                }
                result *= f64::from(range.coverage(value));
            }
            values[index] = result as f32;
        }
    }
    Ok(MaskBake { values, missing })
}
