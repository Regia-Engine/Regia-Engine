// SPDX-License-Identifier: MPL-2.0
//! Bounded additive terrain recipes and their shared input vocabulary.
use serde::{Deserialize, Serialize};

/// Current additive `.layerrules.ron` version.
pub const LAYER_RULES_FORMAT_VERSION: u32 = 1;
/// An invalid recipe, input raster or work budget.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("terrain rules: {0}")]
pub struct RuleError(pub String);

/// A terrain signal used by a rule range.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RuleInput {
    /// Height in meters.
    Height,
    /// Angle from up in radians.
    Slope,
    /// Downslope heading clockwise from -Z toward +X in radians; flat = 0.
    Aspect,
    /// Signed height Laplacian, inverse meters; positive in hollows.
    Curvature,
    /// R1 accumulated flow, in the source map's units.
    Flow,
    /// R1 deposited material, meters.
    Deposition,
    /// R1 remaining loose material, meters.
    LooseMaterial,
    /// R6 snow coverage, 0..1.
    SnowCoverage,
    /// R6 sand coverage, 0..1.
    SandCoverage,
    /// R6 wetness, 0..1.
    Wetness,
    /// Seeded per-sample PCG32 noise, 0..1.
    Noise,
    /// Baked material weight, 0..1; scatter rules only.
    LayerWeight(u8),
}
impl RuleInput {
    /// Stable signal id used by diagnostics and agent reports.
    #[must_use]
    pub fn name(self) -> String {
        match self {
            Self::Height => "height".into(),
            Self::Slope => "slope".into(),
            Self::Aspect => "aspect".into(),
            Self::Curvature => "curvature".into(),
            Self::Flow => "flow".into(),
            Self::Deposition => "deposition".into(),
            Self::LooseMaterial => "loose_material".into(),
            Self::SnowCoverage => "snow_coverage".into(),
            Self::SandCoverage => "sand_coverage".into(),
            Self::Wetness => "wetness".into(),
            Self::Noise => "noise".into(),
            Self::LayerWeight(i) => format!("layer_weight_{i}"),
        }
    }
}

/// A closed support with cubic falloff inside each edge.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InputRange {
    /// Signal to test.
    pub input: RuleInput,
    /// Lower support edge, in the signal's units.
    pub min: f32,
    /// Upper support edge, in the signal's units.
    pub max: f32,
    /// Width of each inside ramp; 0 is a hard range.
    pub falloff: f32,
}
impl InputRange {
    /// Mask value: the product of the two inside smoothstep ramps.
    ///
    /// Compute in f64: `a=clamp((x-min)/falloff)`, `b=clamp((max-x)/falloff)`,
    /// then `(a*a*(3-2*a))*(b*b*(3-2*b))`, rounding once to f32. Outside support
    /// is zero. A zero-width ramp gives one everywhere inside the closed support.
    /// A range reaching a natural signal endpoint omits that ramp: 0..1 for coverage,
    /// wetness, noise and weights; 0..pi/2 for slope; 0..tau for aspect.
    #[must_use]
    pub fn coverage(&self, value: f32) -> f32 {
        if !value.is_finite() || value < self.min || value > self.max {
            return 0.0;
        }
        if self.falloff == 0.0 {
            return 1.0;
        }
        let ramp = |v: f64| {
            let t = v.clamp(0.0, 1.0);
            t * t * (3.0 - 2.0 * t)
        };
        let domain = match self.input {
            RuleInput::SnowCoverage
            | RuleInput::SandCoverage
            | RuleInput::Wetness
            | RuleInput::Noise
            | RuleInput::LayerWeight(_) => Some([0.0, 1.0]),
            RuleInput::Slope => Some([0.0, std::f32::consts::FRAC_PI_2]),
            RuleInput::Aspect => Some([0.0, std::f32::consts::TAU]),
            _ => None,
        };
        let lower = if domain.is_some_and(|d| self.min <= d[0]) {
            1.0
        } else {
            ramp((f64::from(value) - f64::from(self.min)) / f64::from(self.falloff))
        };
        let upper = if domain.is_some_and(|d| self.max >= d[1]) {
            1.0
        } else {
            ramp((f64::from(self.max) - f64::from(value)) / f64::from(self.falloff))
        };
        (lower * upper) as f32
    }
    pub(super) fn validate(&self) -> Result<(), RuleError> {
        if !self.min.is_finite()
            || !self.max.is_finite()
            || self.min > self.max
            || !self.falloff.is_finite()
            || self.falloff < 0.0
        {
            return Err(RuleError(format!("invalid {} range", self.input.name())));
        }
        if matches!(self.input,RuleInput::LayerWeight(i) if usize::from(i)>=crate::MAX_LAYERS) {
            return Err(RuleError("layer weight input index exceeds 7".into()));
        }
        Ok(())
    }
}

/// One contribution to a terrain material layer.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LayerRule {
    /// Diagnostic and editor label.
    pub name: String,
    /// Existing material layer index, 0..7.
    pub target_layer: u8,
    /// Nonnegative multiplier on the product of input ranges.
    pub weight: f32,
    /// Stable evaluation order; list index breaks ties.
    pub order: i32,
    /// Conditions multiplied together; empty means everywhere.
    pub ranges: Vec<InputRange>,
}
impl Default for LayerRule {
    fn default() -> Self {
        Self {
            name: "Layer rule".into(),
            target_layer: 0,
            weight: 1.0,
            order: 0,
            ranges: Vec::new(),
        }
    }
}

/// A minimum-spacing placement recipe for an existing scatter class.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ScatterRule {
    /// Diagnostic and editor label.
    pub name: String,
    /// Name of the existing scatter class supplying meshes and transforms.
    pub class: String,
    /// Horizontal minimum spacing in meters, at least 0.01.
    pub min_spacing: f32,
    /// Disk radius against other rules and supplied scatter sets, meters.
    pub exclusion_radius: f32,
    /// Keep probability at a full mask, 0..1; not an exact count per square meter.
    pub density: f32,
    /// Stable evaluation order; list index breaks ties.
    pub order: i32,
    /// Input mask conditions; may read baked layer weights.
    pub ranges: Vec<InputRange>,
}
impl Default for ScatterRule {
    fn default() -> Self {
        Self {
            name: "Scatter rule".into(),
            class: "stones".into(),
            min_spacing: 2.0,
            exclusion_radius: 0.0,
            density: 1.0,
            order: 0,
            ranges: Vec::new(),
        }
    }
}

/// Additive terrain layer/scatter recipe; output formats stay unchanged.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TerrainRuleSet {
    /// Exactly [`LAYER_RULES_FORMAT_VERSION`].
    pub version: u32,
    /// Seed for per-sample masks and per-cell scatter streams.
    pub seed: u64,
    /// Material layer used where no contribution survives.
    pub fallback_layer: u8,
    /// Material contributions, resolved as a normalized sum.
    pub layers: Vec<LayerRule>,
    /// Placement rules, evaluated in stable order.
    pub scatter: Vec<ScatterRule>,
}
impl Default for TerrainRuleSet {
    fn default() -> Self {
        Self {
            version: LAYER_RULES_FORMAT_VERSION,
            seed: 0,
            fallback_layer: 0,
            layers: Vec::new(),
            scatter: Vec::new(),
        }
    }
}
impl TerrainRuleSet {
    /// Checks finite ranges, indices and bounded recipe complexity.
    ///
    /// # Errors
    /// [`RuleError`] for another version, invalid fields, more than 64 rules of either kind,
    /// or more than 16 conditions per rule. Layer rules cannot read baked weights.
    pub fn validate(&self) -> Result<(), RuleError> {
        if self.version != LAYER_RULES_FORMAT_VERSION {
            return Err(RuleError(format!(
                "unsupported layerrules version {}",
                self.version
            )));
        }
        if usize::from(self.fallback_layer) >= crate::MAX_LAYERS
            || self.layers.len() > 64
            || self.scatter.len() > 64
        {
            return Err(RuleError("invalid fallback layer or more than 64 rules".into()));
        }
        let ranges = |name: &str, ranges: &[InputRange]| -> Result<(), RuleError> {
            if name.is_empty() || name.len() > 256 || ranges.len() > 16 {
                return Err(RuleError(
                    "rule needs a name <=256 bytes and at most 16 ranges".into(),
                ));
            }
            for range in ranges {
                range.validate()?;
            }
            Ok(())
        };
        for rule in &self.layers {
            ranges(&rule.name, &rule.ranges)?;
            if usize::from(rule.target_layer) >= crate::MAX_LAYERS
                || !rule.weight.is_finite()
                || rule.weight < 0.0
            {
                return Err(RuleError(format!(
                    "invalid layer target or weight: {}",
                    rule.name
                )));
            }
            if rule
                .ranges
                .iter()
                .any(|r| matches!(r.input, RuleInput::LayerWeight(_)))
            {
                return Err(RuleError("layer rules cannot read baked layer weights".into()));
            }
        }
        for rule in &self.scatter {
            ranges(&rule.name, &rule.ranges)?;
            if rule.class.is_empty()
                || rule.class.len() > 256
                || !rule.min_spacing.is_finite()
                || rule.min_spacing < 0.01
                || !rule.exclusion_radius.is_finite()
                || rule.exclusion_radius < 0.0
                || !(0.0..=1.0).contains(&rule.density)
            {
                return Err(RuleError(format!("invalid scatter settings: {}", rule.name)));
            }
        }
        Ok(())
    }
    /// Serializes canonical RON with LF line endings.
    ///
    /// # Errors
    /// Invalid recipe or serialization failure.
    pub fn to_ron(&self) -> Result<String, RuleError> {
        self.validate()?;
        ron::ser::to_string_pretty(self, regia_core::ron_pretty()).map_err(|e| RuleError(e.to_string()))
    }
    /// Parses at most 1 MiB of RON, refusing unknown versions and fields.
    ///
    /// # Errors
    /// Invalid or unsupported data; see [`Self::validate`].
    pub fn from_ron(text: &str) -> Result<Self, RuleError> {
        if text.len() > 1 << 20 {
            return Err(RuleError("recipe exceeds 1 MiB".into()));
        }
        let version = regia_core::version::peek_ron_version(text).map_err(|e| RuleError(e.to_string()))?;
        if version != LAYER_RULES_FORMAT_VERSION {
            return Err(RuleError(format!("unsupported layerrules version {version}")));
        }
        let value: Self = ron::from_str(text).map_err(|e| RuleError(e.to_string()))?;
        value.validate()?;
        Ok(value)
    }
}
/// Ordered serde field and enum shape fingerprint of `.layerrules.ron` v1.
#[must_use]
pub fn rules_schema_fingerprint() -> String {
    use regia_core::schema::{serde_field_names as f, serde_variant_names as v, serde_variant_shapes as s};
    regia_core::schema::join_field_lists(&[
        f::<TerrainRuleSet>(),
        f::<LayerRule>(),
        f::<ScatterRule>(),
        f::<InputRange>(),
        v::<RuleInput>(),
        s::<RuleInput>(),
    ])
}
