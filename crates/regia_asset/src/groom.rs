// SPDX-License-Identifier: MPL-2.0
//! `.groom.ron` v1 hair groom format (`docs/formats/groom.md`, ADR-15803).
//!
//! A groom describes strand-based hair or fur as a set of root-to-tip guide curves with per-point
//! widths, optional root bindings onto a skinned mesh's triangles (triangle index plus barycentric
//! weights), deterministic strand-interpolation settings, and physically based fiber shading
//! parameters (Marschner 2003, d'Eon et al. 2011, Chiang et al. 2016) with root/tip color
//! multipliers matching `HairFactors` naming.
//!
//! Runtime GPU and simulation buffers are derived at load from the validated [`GroomAsset`]
//! ([`GroomDerivedData::from_groom`], ADR-15803); `regia cook` validates and stores the canonical
//! RON bytes under [`GROOM_TYPE_PATH`].

use std::collections::BTreeSet;
use std::path::Path;

use serde::{Deserialize, Serialize};

/// Format registry name in `docs/formats/format-hashes.ron` and `regia upgrade-project`.
pub const GROOM_FORMAT: &str = "groom";

/// Current `.groom.ron` format version.
pub const GROOM_FORMAT_VERSION: u32 = 1;

/// File-name suffix of a groom asset (matched case-insensitively).
pub const GROOM_SUFFIX: &str = ".groom.ron";

/// Importer name recorded in `.meta` and the asset database.
pub const GROOM_IMPORTER: &str = "groom";

/// Type path of a cooked groom FCKD entry (`regia cook` stores canonical validated RON).
pub const GROOM_TYPE_PATH: &str = "regia_asset::GroomAsset";

/// Maximum accepted `.groom.ron` input size in bytes (32 MiB).
pub const MAX_GROOM_BYTES: usize = 32 * 1024 * 1024;

/// Maximum number of guide curves in one groom asset.
pub const MAX_GROOM_GUIDES: usize = 65_536;

/// Maximum number of control points in a single guide curve.
pub const MAX_POINTS_PER_GUIDE: usize = 256;

/// Maximum total control points across all guide curves in one groom asset.
pub const MAX_GROOM_TOTAL_POINTS: usize = 524_288;

/// Maximum interpolated strands generated per guide curve.
pub const MAX_STRANDS_PER_GUIDE: u32 = 256;

/// Maximum single-point strand diameter in meters.
pub const MAX_POINT_WIDTH_M: f32 = 1.0;

/// Default strand diameter at the root when an imported curve carries no width attribute (1 mm).
pub const DEFAULT_ROOT_WIDTH_M: f32 = 0.001;

/// Default strand diameter at the tip when an imported curve carries no width attribute (0.2 mm).
pub const DEFAULT_TIP_WIDTH_M: f32 = 0.0002;

/// Tolerance for barycentric weight sum `w0 + w1 + w2 == 1.0`.
const BARYCENTRIC_SUM_EPS: f32 = 1e-3;

/// Minimum non-degenerate total curve arc length in meters.
const MIN_CURVE_LENGTH_M: f32 = 1e-6;

/// Root binding of one guide curve onto a triangle of a skinned binding mesh.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GroomRootBinding {
    /// Zero-based triangle index in the bound mesh's triangle list (`indices[3*id .. 3*id+3]`).
    pub triangle_id: u32,
    /// Barycentric coordinates `[w0, w1, w2]` for the triangle's three vertices (`w_i >= 0`, sum `1`).
    pub barycentric: [f32; 3],
    /// Primitive / submesh index within the bound mesh (default `0`).
    #[serde(default)]
    pub submesh: u32,
}

/// One authored root-to-tip guide curve in groom-local (bind-pose) space.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GroomGuideCurve {
    /// Logical group name (for example `"hair"`, `"bangs"`, `"brow"`). Empty means default group.
    #[serde(default)]
    pub group: String,
    /// Ordered control points from root (`points[0]`) to tip (`points[len - 1]`), in meters.
    pub points: Vec<[f32; 3]>,
    /// Per-point strand diameter in meters (`widths.len() == points.len()`, strictly positive).
    pub widths: Vec<f32>,
    /// Optional root attachment onto the bound skinned mesh.
    #[serde(default)]
    pub root_binding: Option<GroomRootBinding>,
}

impl GroomGuideCurve {
    /// Cumulative arc length along the guide curve, in meters.
    #[must_use]
    pub fn arc_length(&self) -> f32 {
        self.points
            .windows(2)
            .map(|seg| segment_len(seg[0], seg[1]))
            .sum()
    }

    /// Normalized cumulative arc-length parameter `t` in `0.0..=1.0` for each control point.
    #[must_use]
    pub fn normalized_arc_params(&self) -> Vec<f32> {
        let n = self.points.len();
        if n == 0 {
            return Vec::new();
        }
        if n == 1 {
            return vec![0.0];
        }
        let mut cumulative = Vec::with_capacity(n);
        cumulative.push(0.0f32);
        let mut total = 0.0f32;
        for seg in self.points.windows(2) {
            total += segment_len(seg[0], seg[1]);
            cumulative.push(total);
        }
        if total > 0.0 {
            for t in &mut cumulative {
                *t /= total;
            }
            if let Some(last) = cumulative.last_mut() {
                *last = 1.0;
            }
        } else {
            let denom = (n - 1) as f32;
            for (i, t) in cumulative.iter_mut().enumerate() {
                *t = i as f32 / denom;
            }
        }
        cumulative
    }

    /// Unit tangents along the guide curve (forward difference at root, backward at tip, central
    /// difference on interior points). Degenerate local segments inherit the nearest non-zero
    /// segment tangent, falling back to `[0.0, -1.0, 0.0]`.
    #[must_use]
    pub fn tangents(&self) -> Vec<[f32; 3]> {
        let n = self.points.len();
        if n == 0 {
            return Vec::new();
        }
        if n == 1 {
            return vec![[0.0, -1.0, 0.0]];
        }
        let mut out = Vec::with_capacity(n);
        let mut last_valid = [0.0f32, -1.0, 0.0];
        for i in 0..n {
            let raw = if i == 0 {
                sub3(self.points[1], self.points[0])
            } else if i + 1 == n {
                sub3(self.points[n - 1], self.points[n - 2])
            } else {
                sub3(self.points[i + 1], self.points[i - 1])
            };
            let t = normalize3_or(raw, last_valid);
            last_valid = t;
            out.push(t);
        }
        // Back-fill if the first segment was degenerate and a later segment yielded a real tangent.
        if let Some(first_real) = out.iter().copied().find(|&t| {
            let d = sub3(self.points[1], self.points[0]);
            dot3(d, d) <= 1e-12 && t != [0.0, -1.0, 0.0]
        }) {
            let mut idx = 0;
            while idx + 1 < n {
                let d = sub3(self.points[idx + 1], self.points[idx]);
                if dot3(d, d) > 1e-12 {
                    break;
                }
                out[idx] = first_real;
                idx += 1;
            }
        }
        out
    }
}

/// Deterministic strand interpolation parameters around the authored guides.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct GroomInterpolation {
    /// Render strands generated per guide curve (`1..=256`, default `16`).
    pub strands_per_guide: u32,
    /// Tip clumping pull toward the guide curve (`0.0..=1.0`, default `0.35`).
    pub clumping: f32,
    /// Deterministic PRNG seed for strand root scatter, clumping and shading jitter.
    pub seed: u64,
    /// Root scatter radius around each guide root in meters (`0.0..=1.0`, default `0.005`).
    pub root_radius_m: f32,
}

impl Default for GroomInterpolation {
    fn default() -> Self {
        Self {
            strands_per_guide: 16,
            clumping: 0.35,
            seed: 1,
            root_radius_m: 0.005,
        }
    }
}

/// Per-groom fiber shading parameters (Marschner 2003, d'Eon et al. 2011, Chiang et al. 2016)
/// plus linear root/tip multipliers consistent with card shading (`HairFactors`).
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct GroomShading {
    /// Eumelanin concentration (`0.0..=1.0`, default `0.5`): blonde to black absorption.
    pub melanin: f32,
    /// Pheomelanin redness (`0.0..=1.0`, default `0.15`): warm / auburn absorption shift.
    pub red_melanin: f32,
    /// Longitudinal fiber roughness (`0.01..=1.0`, default `0.3`).
    pub roughness: f32,
    /// Azimuthal fiber roughness (`0.01..=1.0`, default `0.3`).
    pub azimuthal_roughness: f32,
    /// Cuticle scale tilt angle in radians (`-0.5..=0.5`, default `0.05` rad ≈ 2.86°).
    pub cuticle_tilt: f32,
    /// Seeded per-strand melanin, roughness and lobe-shift variation (`0.0..=1.0`, default `0.15`).
    pub per_strand_variation: f32,
    /// Linear RGB root color multiplier (`0.0..=4.0` per channel, default `[1.0, 1.0, 1.0]`).
    pub root_color: [f32; 3],
    /// Linear RGB tip color multiplier (`0.0..=4.0` per channel, default `[1.0, 1.0, 1.0]`).
    pub tip_color: [f32; 3],
}

impl Default for GroomShading {
    fn default() -> Self {
        Self {
            melanin: 0.5,
            red_melanin: 0.15,
            roughness: 0.3,
            azimuthal_roughness: 0.3,
            cuticle_tilt: 0.05,
            per_strand_variation: 0.15,
            root_color: [1.0, 1.0, 1.0],
            tip_color: [1.0, 1.0, 1.0],
        }
    }
}

/// A `.groom.ron` v1 hair groom asset.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GroomAsset {
    /// Must be [`GROOM_FORMAT_VERSION`] (`1`).
    pub format_version: u32,
    /// Human-readable groom identifier (optional).
    #[serde(default)]
    pub name: String,
    /// Optional project-relative path (`/`-separated) to the skinned mesh that guide roots bind to.
    #[serde(default)]
    pub binding_mesh: Option<String>,
    /// Authored guide curves (`1..=MAX_GROOM_GUIDES`).
    pub guides: Vec<GroomGuideCurve>,
    /// Strand interpolation settings.
    #[serde(default)]
    pub interpolation: GroomInterpolation,
    /// Per-groom fiber shading parameters.
    #[serde(default)]
    pub shading: GroomShading,
}

/// Why a `.groom.ron` file failed to parse, migrate or validate.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum GroomError {
    /// Input is oversized, not UTF-8, invalid RON, or contains unknown fields.
    #[error("groom_parse: {0}")]
    Parse(String),
    /// `format_version` is 0 or newer than this build supports.
    #[error("groom_version: format_version {found} is not supported (this build reads version {expected})")]
    Version {
        /// Version found in the input.
        found: u32,
        /// Version supported by this build.
        expected: u32,
    },
    /// `binding_mesh` is not a canonical project-relative path.
    #[error("groom_bad_path: binding_mesh {value:?} {problem}")]
    BadPath {
        /// The authored path value.
        value: String,
        /// What is wrong with it.
        problem: String,
    },
    /// A structural or parameter range validation rule failed.
    #[error("groom_invalid: {0}")]
    Invalid(String),
}

impl GroomError {
    /// Stable lowercase protocol error code.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::Parse(_) => "groom_parse",
            Self::Version { .. } => "groom_version",
            Self::BadPath { .. } => "groom_bad_path",
            Self::Invalid(_) => "groom_invalid",
        }
    }
}

/// Summary metrics computed from a validated [`GroomAsset`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GroomSummary {
    /// Format version stamped on the groom.
    pub format_version: u32,
    /// Groom name.
    pub name: String,
    /// Optional bound mesh path.
    pub binding_mesh: Option<String>,
    /// Number of guide curves.
    pub guide_count: usize,
    /// Total control points across all guide curves.
    pub total_points: usize,
    /// Number of guide curves carrying a [`GroomRootBinding`].
    pub bound_guide_count: usize,
    /// Total rendered strands (`guide_count * interpolation.strands_per_guide`).
    pub total_strands: u64,
    /// Shortest guide arc length in meters.
    pub min_length_m: f32,
    /// Longest guide arc length in meters.
    pub max_length_m: f32,
    /// Mean guide arc length in meters.
    pub mean_length_m: f32,
    /// Narrowest point width in meters.
    pub min_width_m: f32,
    /// Widest point width in meters.
    pub max_width_m: f32,
    /// Sorted unique non-empty group names.
    pub groups: Vec<String>,
    /// Axis-aligned bounding box minimum corner in meters.
    pub bounds_min: [f32; 3],
    /// Axis-aligned bounding box maximum corner in meters.
    pub bounds_max: [f32; 3],
}

/// Flat load-time buffers derived from a [`GroomAsset`] for rendering and simulation passes.
#[derive(Clone, Debug, PartialEq)]
pub struct GroomDerivedData {
    /// Flat control-point positions for all guides in guide order.
    pub positions: Vec<[f32; 3]>,
    /// Unit tangents corresponding 1:1 with [`Self::positions`].
    pub tangents: Vec<[f32; 3]>,
    /// Per-point widths (diameters in meters) corresponding 1:1 with [`Self::positions`].
    pub widths: Vec<f32>,
    /// Normalized cumulative arc-length parameter (`0.0..=1.0`) per control point.
    pub arc_params: Vec<f32>,
    /// Prefix-sum offsets into the flat arrays (`guide_offsets.len() == guide_count + 1`).
    pub guide_offsets: Vec<u32>,
    /// Total arc length of each guide curve in meters.
    pub guide_lengths: Vec<f32>,
    /// Optional root triangle binding for each guide curve.
    pub bindings: Vec<Option<GroomRootBinding>>,
}

impl GroomDerivedData {
    /// Derives flat runtime buffers from a validated [`GroomAsset`].
    ///
    /// # Errors
    /// Returns [`GroomError`] if the groom fails validation.
    pub fn from_groom(groom: &GroomAsset) -> Result<Self, GroomError> {
        groom.validate()?;
        let total_points: usize = groom.guides.iter().map(|g| g.points.len()).sum();
        let mut positions = Vec::with_capacity(total_points);
        let mut tangents = Vec::with_capacity(total_points);
        let mut widths = Vec::with_capacity(total_points);
        let mut arc_params = Vec::with_capacity(total_points);
        let mut guide_offsets = Vec::with_capacity(groom.guides.len() + 1);
        let mut guide_lengths = Vec::with_capacity(groom.guides.len());
        let mut bindings = Vec::with_capacity(groom.guides.len());

        guide_offsets.push(0);
        for guide in &groom.guides {
            positions.extend_from_slice(&guide.points);
            tangents.extend(guide.tangents());
            widths.extend_from_slice(&guide.widths);
            arc_params.extend(guide.normalized_arc_params());
            guide_offsets.push(positions.len() as u32);
            guide_lengths.push(guide.arc_length());
            bindings.push(guide.root_binding);
        }

        Ok(Self {
            positions,
            tangents,
            widths,
            arc_params,
            guide_offsets,
            guide_lengths,
            bindings,
        })
    }
}

/// One triangle of a binding mesh in groom-local (bind-pose) space.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GroomBindingMeshTriangle {
    /// Primitive / submesh index within the mesh.
    pub submesh: u32,
    /// Zero-based triangle index within that submesh.
    pub triangle_id: u32,
    /// Triangle corner positions `[v0, v1, v2]` in meters.
    pub vertices: [[f32; 3]; 3],
}

impl GroomAsset {
    /// Parses, migrates (v1 baseline) and validates a `.groom.ron` text document.
    ///
    /// # Errors
    /// Returns [`GroomError`] on parse, version, path or range failure.
    pub fn from_ron(text: &str) -> Result<Self, GroomError> {
        if text.len() > MAX_GROOM_BYTES {
            return Err(GroomError::Parse(format!(
                "groom document is {} bytes; limit is {MAX_GROOM_BYTES}",
                text.len()
            )));
        }
        let migrated = migrate_groom(text)?;
        let groom: Self = ron::from_str(&migrated).map_err(|e| GroomError::Parse(e.to_string()))?;
        groom.validate()?;
        Ok(groom)
    }

    /// Parses and validates raw `.groom.ron` bytes (enforcing [`MAX_GROOM_BYTES`] and UTF-8).
    ///
    /// # Errors
    /// Returns [`GroomError`] if the bytes exceed the limit, are not UTF-8, or fail parse/validation.
    pub fn from_ron_bytes(bytes: &[u8]) -> Result<Self, GroomError> {
        if bytes.len() > MAX_GROOM_BYTES {
            return Err(GroomError::Parse(format!(
                "groom document is {} bytes; limit is {MAX_GROOM_BYTES}",
                bytes.len()
            )));
        }
        let text =
            std::str::from_utf8(bytes).map_err(|e| GroomError::Parse(format!("not valid UTF-8: {e}")))?;
        Self::from_ron(text)
    }

    /// Serializes this groom to canonical pretty RON (with normalized `\n` line endings and a
    /// single trailing newline).
    ///
    /// # Errors
    /// Returns [`GroomError`] if validation or RON encoding fails.
    pub fn to_ron(&self) -> Result<String, GroomError> {
        self.validate()?;
        let mut text = ron::ser::to_string_pretty(self, regia_core::ron_pretty())
            .map_err(|e| GroomError::Parse(e.to_string()))?;
        if !text.ends_with('\n') {
            text.push('\n');
        }
        Ok(text)
    }

    /// Validates version, paths, guide geometry, root bindings, interpolation and shading ranges.
    ///
    /// # Errors
    /// Returns the first [`GroomError`] encountered.
    pub fn validate(&self) -> Result<(), GroomError> {
        if self.format_version != GROOM_FORMAT_VERSION {
            return Err(GroomError::Version {
                found: self.format_version,
                expected: GROOM_FORMAT_VERSION,
            });
        }
        if self.name.chars().any(|c| c.is_control()) {
            return Err(GroomError::Invalid(
                "name must not contain control characters".to_string(),
            ));
        }
        if let Some(mesh) = &self.binding_mesh {
            check_project_path(mesh)?;
        }
        if self.guides.is_empty() {
            return Err(GroomError::Invalid(
                "groom must contain at least one guide curve".to_string(),
            ));
        }
        if self.guides.len() > MAX_GROOM_GUIDES {
            return Err(GroomError::Invalid(format!(
                "guide count {} exceeds limit {MAX_GROOM_GUIDES}",
                self.guides.len()
            )));
        }

        let mut total_points = 0usize;
        for (gi, guide) in self.guides.iter().enumerate() {
            if guide.group.chars().any(|c| c.is_control()) {
                return Err(GroomError::Invalid(format!(
                    "guide {gi}: group must not contain control characters"
                )));
            }
            if guide.points.len() < 2 {
                return Err(GroomError::Invalid(format!(
                    "guide {gi}: needs at least 2 points (got {})",
                    guide.points.len()
                )));
            }
            if guide.points.len() > MAX_POINTS_PER_GUIDE {
                return Err(GroomError::Invalid(format!(
                    "guide {gi}: {} points exceeds limit {MAX_POINTS_PER_GUIDE}",
                    guide.points.len()
                )));
            }
            total_points = total_points.saturating_add(guide.points.len());
            if total_points > MAX_GROOM_TOTAL_POINTS {
                return Err(GroomError::Invalid(format!(
                    "total control points exceeds limit {MAX_GROOM_TOTAL_POINTS}"
                )));
            }
            if guide.widths.len() != guide.points.len() {
                return Err(GroomError::Invalid(format!(
                    "guide {gi}: widths length {} does not match points length {}",
                    guide.widths.len(),
                    guide.points.len()
                )));
            }
            for (pi, pt) in guide.points.iter().enumerate() {
                if !pt.iter().all(|c| c.is_finite()) {
                    return Err(GroomError::Invalid(format!(
                        "guide {gi} point {pi}: coordinates must be finite"
                    )));
                }
            }
            for (pi, &w) in guide.widths.iter().enumerate() {
                if !(w.is_finite() && w > 0.0 && w <= MAX_POINT_WIDTH_M) {
                    return Err(GroomError::Invalid(format!(
                        "guide {gi} width {pi} ({w}): must be finite and in (0, {MAX_POINT_WIDTH_M}]"
                    )));
                }
            }
            let len = guide.arc_length();
            if !(len.is_finite() && len >= MIN_CURVE_LENGTH_M) {
                return Err(GroomError::Invalid(format!(
                    "guide {gi}: arc length {len} m is below minimum {MIN_CURVE_LENGTH_M} m"
                )));
            }
            if let Some(binding) = guide.root_binding {
                let b = binding.barycentric;
                if !b.iter().all(|w| w.is_finite() && (0.0..=1.0).contains(w)) {
                    return Err(GroomError::Invalid(format!(
                        "guide {gi}: root_binding barycentric weights must each be in 0..=1"
                    )));
                }
                let sum = b[0] + b[1] + b[2];
                if (sum - 1.0).abs() > BARYCENTRIC_SUM_EPS {
                    return Err(GroomError::Invalid(format!(
                        "guide {gi}: root_binding barycentric sum {sum} must be 1.0 (±{BARYCENTRIC_SUM_EPS})"
                    )));
                }
            }
        }

        let interp = &self.interpolation;
        if interp.strands_per_guide == 0 || interp.strands_per_guide > MAX_STRANDS_PER_GUIDE {
            return Err(GroomError::Invalid(format!(
                "interpolation.strands_per_guide {} outside 1..={MAX_STRANDS_PER_GUIDE}",
                interp.strands_per_guide
            )));
        }
        check_range("interpolation.clumping", interp.clumping, 0.0, 1.0)?;
        check_range("interpolation.root_radius_m", interp.root_radius_m, 0.0, 1.0)?;

        let s = &self.shading;
        check_range("shading.melanin", s.melanin, 0.0, 1.0)?;
        check_range("shading.red_melanin", s.red_melanin, 0.0, 1.0)?;
        check_range("shading.roughness", s.roughness, 0.01, 1.0)?;
        check_range("shading.azimuthal_roughness", s.azimuthal_roughness, 0.01, 1.0)?;
        check_range("shading.cuticle_tilt", s.cuticle_tilt, -0.5, 0.5)?;
        check_range("shading.per_strand_variation", s.per_strand_variation, 0.0, 1.0)?;
        check_color("shading.root_color", s.root_color)?;
        check_color("shading.tip_color", s.tip_color)?;

        Ok(())
    }

    /// Binds every guide curve's root point (`points[0]`) to the closest triangle in `triangles`.
    /// Returns the maximum root-to-surface binding distance in meters, or `None` when `triangles`
    /// or `guides` is empty.
    pub fn bind_roots_to_triangles(&mut self, triangles: &[GroomBindingMeshTriangle]) -> Option<f32> {
        if triangles.is_empty() || self.guides.is_empty() {
            return None;
        }
        let mut max_dist = 0.0f32;
        for guide in &mut self.guides {
            let Some(&root) = guide.points.first() else {
                continue;
            };
            if let Some((binding, dist)) = bind_point_to_triangles(root, triangles) {
                guide.root_binding = Some(binding);
                max_dist = max_dist.max(dist);
            }
        }
        Some(max_dist)
    }

    /// Computes summary metrics for inspection and agent responses.
    #[must_use]
    pub fn summary(&self) -> GroomSummary {
        let mut total_points = 0usize;
        let mut bound_guide_count = 0usize;
        let mut min_length = f32::INFINITY;
        let mut max_length = 0.0f32;
        let mut sum_length = 0.0f64;
        let mut min_width = f32::INFINITY;
        let mut max_width = 0.0f32;
        let mut groups = BTreeSet::new();
        let mut bounds_min = [f32::INFINITY; 3];
        let mut bounds_max = [f32::NEG_INFINITY; 3];

        for guide in &self.guides {
            total_points += guide.points.len();
            if guide.root_binding.is_some() {
                bound_guide_count += 1;
            }
            if !guide.group.is_empty() {
                groups.insert(guide.group.clone());
            }
            let len = guide.arc_length();
            min_length = min_length.min(len);
            max_length = max_length.max(len);
            sum_length += f64::from(len);
            for &w in &guide.widths {
                min_width = min_width.min(w);
                max_width = max_width.max(w);
            }
            for p in &guide.points {
                for axis in 0..3 {
                    bounds_min[axis] = bounds_min[axis].min(p[axis]);
                    bounds_max[axis] = bounds_max[axis].max(p[axis]);
                }
            }
        }

        if self.guides.is_empty() {
            min_length = 0.0;
            min_width = 0.0;
            bounds_min = [0.0; 3];
            bounds_max = [0.0; 3];
        } else if !min_width.is_finite() {
            min_width = 0.0;
        }
        let mean_length_m = if self.guides.is_empty() {
            0.0
        } else {
            (sum_length / self.guides.len() as f64) as f32
        };

        GroomSummary {
            format_version: self.format_version,
            name: self.name.clone(),
            binding_mesh: self.binding_mesh.clone(),
            guide_count: self.guides.len(),
            total_points,
            bound_guide_count,
            total_strands: (self.guides.len() as u64)
                .saturating_mul(u64::from(self.interpolation.strands_per_guide)),
            min_length_m: min_length,
            max_length_m: max_length,
            mean_length_m,
            min_width_m: min_width,
            max_width_m: max_width,
            groups: groups.into_iter().collect(),
            bounds_min,
            bounds_max,
        }
    }
}

/// Validates a canonical project-relative path (`/`-separated, no `..`, no `#`, no empty/`.` segments).
fn check_project_path(value: &str) -> Result<(), GroomError> {
    let bad = |problem: String| GroomError::BadPath {
        value: value.to_string(),
        problem,
    };
    regia_core::project_path::check_relative(value).map_err(|e| bad(e.to_string()))?;
    if value.contains('\\') {
        return Err(bad("must use `/` separators".to_string()));
    }
    if value.contains('#') {
        return Err(bad("must not contain `#`".to_string()));
    }
    if value.split('/').any(|seg| seg.is_empty() || seg == ".") {
        return Err(bad("must not contain empty or `.` segments".to_string()));
    }
    Ok(())
}

fn check_range(field: &str, value: f32, lo: f32, hi: f32) -> Result<(), GroomError> {
    if !(value.is_finite() && (lo..=hi).contains(&value)) {
        return Err(GroomError::Invalid(format!(
            "{field} ({value}) must be finite and in {lo}..={hi}"
        )));
    }
    Ok(())
}

fn check_color(field: &str, value: [f32; 3]) -> Result<(), GroomError> {
    for (idx, c) in value.into_iter().enumerate() {
        if !(c.is_finite() && (0.0..=4.0).contains(&c)) {
            return Err(GroomError::Invalid(format!(
                "{field}[{idx}] ({c}) must be finite and in 0.0..=4.0"
            )));
        }
    }
    Ok(())
}

/// Brings an older `.groom.ron` text to the current version (v1 baseline: accepts v1 and rejects
/// every other version before full typed parsing).
///
/// # Errors
/// Returns [`GroomError::Parse`] if `format_version` is absent or malformed, or
/// [`GroomError::Version`] if the version is not [`GROOM_FORMAT_VERSION`].
pub fn migrate_groom(text: &str) -> Result<String, GroomError> {
    let version = regia_core::version::peek_ron_version(text).map_err(GroomError::Parse)?;
    if version == GROOM_FORMAT_VERSION {
        return Ok(text.to_string());
    }
    Err(GroomError::Version {
        found: version,
        expected: GROOM_FORMAT_VERSION,
    })
}

/// Validates a `.groom.ron` file for `regia upgrade-project`. At v1, version 1 must parse and
/// validate; any other version is refused with `no migrator from groom.ron vN`.
///
/// # Errors
/// Returns an error string naming the version when `from != GROOM_FORMAT_VERSION` or when a v1
/// document fails validation.
pub fn check_groom_ron(text: &str, from: u32) -> Result<(), String> {
    if from != GROOM_FORMAT_VERSION {
        return Err(format!("no migrator from groom.ron v{from}"));
    }
    GroomAsset::from_ron(text).map(|_| ()).map_err(|e| e.to_string())
}

/// Versions [`migrate_groom`] migrates below [`GROOM_FORMAT_VERSION`] (empty at v1).
#[must_use]
pub fn groom_migration_sources() -> Vec<u32> {
    Vec::new()
}

/// Serde field-list fingerprint of `.groom.ron` (for `cargo xtask check-formats`).
#[must_use]
pub fn groom_schema_fingerprint() -> String {
    use regia_core::schema::{join_field_lists, serde_field_names};
    join_field_lists(&[
        serde_field_names::<GroomAsset>(),
        serde_field_names::<GroomGuideCurve>(),
        serde_field_names::<GroomRootBinding>(),
        serde_field_names::<GroomInterpolation>(),
        serde_field_names::<GroomShading>(),
    ])
}

/// Returns `true` when `path` has a non-empty stem and ends with `.groom.ron` (case-insensitive).
#[must_use]
pub fn is_groom_file(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.len() > GROOM_SUFFIX.len() && n.to_ascii_lowercase().ends_with(GROOM_SUFFIX))
}

/// Closest point on triangle `(a, b, c)` to point `p`, returning
/// `(closest_point, [w_a, w_b, w_c], squared_distance)`.
///
/// Voronoi-region projection following Christer Ericson, *Real-Time Collision Detection* (2004),
/// § 5.1.5 (see `docs/provenance.md`).
#[must_use]
pub fn closest_point_on_triangle(
    p: [f32; 3],
    a: [f32; 3],
    b: [f32; 3],
    c: [f32; 3],
) -> ([f32; 3], [f32; 3], f32) {
    let ab = sub3(b, a);
    let ac = sub3(c, a);
    let ap = sub3(p, a);

    let d1 = dot3(ab, ap);
    let d2 = dot3(ac, ap);
    if d1 <= 0.0 && d2 <= 0.0 {
        return (a, [1.0, 0.0, 0.0], dist_sq3(p, a));
    }

    let bp = sub3(p, b);
    let d3 = dot3(ab, bp);
    let d4 = dot3(ac, bp);
    if d3 >= 0.0 && d4 <= d3 {
        return (b, [0.0, 1.0, 0.0], dist_sq3(p, b));
    }

    let vc = d1 * d4 - d3 * d2;
    if vc <= 0.0 && d1 >= 0.0 && d3 <= 0.0 {
        let denom = d1 - d3;
        let v = if denom > 0.0 {
            (d1 / denom).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let q = add3(a, scale3(ab, v));
        return (q, [1.0 - v, v, 0.0], dist_sq3(p, q));
    }

    let cp = sub3(p, c);
    let d5 = dot3(ab, cp);
    let d6 = dot3(ac, cp);
    if d6 >= 0.0 && d5 <= d6 {
        return (c, [0.0, 0.0, 1.0], dist_sq3(p, c));
    }

    let vb = d5 * d2 - d1 * d6;
    if vb <= 0.0 && d2 >= 0.0 && d6 <= 0.0 {
        let denom = d2 - d6;
        let w = if denom > 0.0 {
            (d2 / denom).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let q = add3(a, scale3(ac, w));
        return (q, [1.0 - w, 0.0, w], dist_sq3(p, q));
    }

    let va = d3 * d6 - d5 * d4;
    if va <= 0.0 && (d4 - d3) >= 0.0 && (d5 - d6) >= 0.0 {
        let denom = (d4 - d3) + (d5 - d6);
        let w = if denom > 0.0 {
            ((d4 - d3) / denom).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let bc = sub3(c, b);
        let q = add3(b, scale3(bc, w));
        return (q, [0.0, 1.0 - w, w], dist_sq3(p, q));
    }

    let denom_sum = va + vb + vc;
    if denom_sum <= 0.0 || !denom_sum.is_finite() {
        return (a, [1.0, 0.0, 0.0], dist_sq3(p, a));
    }
    let inv = 1.0 / denom_sum;
    let v = (vb * inv).clamp(0.0, 1.0);
    let w = (vc * inv).clamp(0.0, 1.0);
    let u = (1.0 - v - w).clamp(0.0, 1.0);
    let norm = u + v + w;
    let bary = if norm > 0.0 {
        [u / norm, v / norm, w / norm]
    } else {
        [1.0, 0.0, 0.0]
    };
    let q = [
        bary[0] * a[0] + bary[1] * b[0] + bary[2] * c[0],
        bary[0] * a[1] + bary[1] * b[1] + bary[2] * c[1],
        bary[0] * a[2] + bary[1] * b[2] + bary[2] * c[2],
    ];
    (q, bary, dist_sq3(p, q))
}

/// Finds the closest triangle in `triangles` to `root`, breaking exact distance ties by
/// `(submesh, triangle_id)` ascending. Returns `(binding, distance_m)`.
#[must_use]
pub fn bind_point_to_triangles(
    root: [f32; 3],
    triangles: &[GroomBindingMeshTriangle],
) -> Option<(GroomRootBinding, f32)> {
    let mut best: Option<(GroomRootBinding, f32)> = None;
    for tri in triangles {
        let (_, bary, d2) =
            closest_point_on_triangle(root, tri.vertices[0], tri.vertices[1], tri.vertices[2]);
        if !d2.is_finite() {
            continue;
        }
        let candidate = GroomRootBinding {
            triangle_id: tri.triangle_id,
            barycentric: bary,
            submesh: tri.submesh,
        };
        let better = match best {
            None => true,
            Some((prev, prev_d2)) => {
                d2 < prev_d2
                    || (d2 == prev_d2 && (tri.submesh, tri.triangle_id) < (prev.submesh, prev.triangle_id))
            }
        };
        if better {
            best = Some((candidate, d2));
        }
    }
    best.map(|(binding, d2)| (binding, d2.max(0.0).sqrt()))
}

fn sub3(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

fn add3(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}

fn scale3(v: [f32; 3], s: f32) -> [f32; 3] {
    [v[0] * s, v[1] * s, v[2] * s]
}

fn dot3(a: [f32; 3], b: [f32; 3]) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn dist_sq3(a: [f32; 3], b: [f32; 3]) -> f32 {
    let d = sub3(a, b);
    dot3(d, d)
}

fn segment_len(a: [f32; 3], b: [f32; 3]) -> f32 {
    dist_sq3(a, b).sqrt()
}

fn normalize3_or(v: [f32; 3], fallback: [f32; 3]) -> [f32; 3] {
    let len_sq = dot3(v, v);
    if len_sq > 1e-12 && len_sq.is_finite() {
        let inv = 1.0 / len_sq.sqrt();
        [v[0] * inv, v[1] * inv, v[2] * inv]
    } else {
        fallback
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closest_point_covers_vertices_edges_and_interior() {
        let a = [0.0, 0.0, 0.0];
        let b = [1.0, 0.0, 0.0];
        let c = [0.0, 1.0, 0.0];

        // Vertex A region.
        let (pt, bary, _) = closest_point_on_triangle([-1.0, -1.0, 0.0], a, b, c);
        assert_eq!(pt, a);
        assert_eq!(bary, [1.0, 0.0, 0.0]);

        // Vertex B region.
        let (pt, bary, _) = closest_point_on_triangle([2.0, -0.5, 0.0], a, b, c);
        assert_eq!(pt, b);
        assert_eq!(bary, [0.0, 1.0, 0.0]);

        // Vertex C region.
        let (pt, bary, _) = closest_point_on_triangle([-0.5, 2.0, 0.0], a, b, c);
        assert_eq!(pt, c);
        assert_eq!(bary, [0.0, 0.0, 1.0]);

        // Edge AB midpoint.
        let (pt, bary, _) = closest_point_on_triangle([0.5, -1.0, 0.0], a, b, c);
        assert!((pt[0] - 0.5).abs() < 1e-6 && pt[1].abs() < 1e-6);
        assert!((bary[0] - 0.5).abs() < 1e-6 && (bary[1] - 0.5).abs() < 1e-6 && bary[2] == 0.0);

        // Edge AC midpoint.
        let (pt, bary, _) = closest_point_on_triangle([-1.0, 0.5, 0.0], a, b, c);
        assert!(pt[0].abs() < 1e-6 && (pt[1] - 0.5).abs() < 1e-6);
        assert!((bary[0] - 0.5).abs() < 1e-6 && bary[1] == 0.0 && (bary[2] - 0.5).abs() < 1e-6);

        // Edge BC midpoint.
        let (pt, bary, _) = closest_point_on_triangle([1.0, 1.0, 0.0], a, b, c);
        assert!((pt[0] - 0.5).abs() < 1e-6 && (pt[1] - 0.5).abs() < 1e-6);
        assert!(bary[0] == 0.0 && (bary[1] - 0.5).abs() < 1e-6 && (bary[2] - 0.5).abs() < 1e-6);

        // Interior centroid elevated in Z.
        let (pt, bary, d2) = closest_point_on_triangle([1.0 / 3.0, 1.0 / 3.0, 2.0], a, b, c);
        assert!((pt[0] - 1.0 / 3.0).abs() < 1e-5);
        assert!((pt[1] - 1.0 / 3.0).abs() < 1e-5);
        assert!(pt[2].abs() < 1e-6);
        assert!((d2 - 4.0).abs() < 1e-5);
        assert!((bary[0] + bary[1] + bary[2] - 1.0).abs() < 1e-5);
    }

    #[test]
    fn normalized_arc_params_and_tangents_handle_multi_segment_curve() {
        let curve = GroomGuideCurve {
            group: "hair".into(),
            points: vec![[0.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 3.0, 0.0]],
            widths: vec![0.002, 0.001, 0.0005],
            root_binding: None,
        };
        assert!((curve.arc_length() - 3.0).abs() < 1e-6);
        let params = curve.normalized_arc_params();
        assert!((params[0] - 0.0).abs() < 1e-6);
        assert!((params[1] - 1.0 / 3.0).abs() < 1e-6);
        assert!((params[2] - 1.0).abs() < 1e-6);
        let tangents = curve.tangents();
        for t in tangents {
            assert!((t[1] - 1.0).abs() < 1e-6);
        }
    }
}
