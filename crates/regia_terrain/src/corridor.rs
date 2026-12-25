// SPDX-License-Identifier: MPL-2.0
//! Spline cut-and-fill corridors (`docs/specs/82-terrain-editing.md` § 16, ADR-16089).
//!
//! Carves roads, rail beds, canals, levees and ramps into a [`TerrainMap`] along an existing
//! [`Spline`] centerline:
//!
//! - Cross-section profile (`<name>.corridor.ron` v1, format name `corridor`,
//!   `docs/formats/corridor-ron.md`): left/right bed half-widths, outward crown percent, optional
//!   curvature-driven superelevation with a cap, optional roadside ditch, separate cut and fill
//!   slope ratios (`H:V`), maximum cut/fill depths, optional cut benching every `N` meters of cut
//!   rise, and parabolic catch-point rounding.
//! - Horizontal alignment: reuses [`Spline`] (`TangentMode::Auto` is centripetal Catmull-Rom after
//!   Yuksel, Schaefer and Keyser 2011), projected to XZ for horizontal stationing at fixed `f64`
//!   spacing.
//! - Vertical profile: ground-following or spline-elevation grade limited under `max_grade_pct`
//!   via the exact McShane-Whitney Lipschitz envelope midpoint, with AASHTO symmetric parabolic
//!   vertical curves at grade breaks.
//! - Catch-point daylighting, clamping reports, non-destructive [`EditLayerBlend::Add`] edit-layer
//!   application, cut/fill/bank mask rasters (convertible to [`DensityMap`] and [`RegionMask`]),
//!   exact cell-sum volumes, average-end-area station volume / mass-haul table, and a derived grid
//!   discretization agreement bound.

use std::collections::BTreeMap;
use std::path::Path;

use regia_app::prelude::*;
use regia_core::math::{Affine3A, Vec3};
use regia_scene::spline::Spline;
use serde::{Deserialize, Serialize};

use crate::Terrain;
use crate::brush::RegionMask;
use crate::deform::DirtyRect;
use crate::edit_layers::{
    EditLayerBlend, EditLayerError, EditLayerLogEntry, TerrainEditLayerLog, TerrainEditLayers, install_stack,
    reconcile_world_base,
};
use crate::layers::MAX_LAYERS;
use crate::sampler::TerrainMap;
use crate::scatter::placement::DensityMap;

/// Current `format_version` of `<name>.corridor.ron` files (`check-formats` name `corridor`).
pub const CORRIDOR_FORMAT_VERSION: u32 = 1;

/// Largest `.corridor.ron` file read, bytes (1 MiB).
pub const MAX_CORRIDOR_FILE_BYTES: usize = 1 << 20;

/// Most stations sampled along one corridor alignment.
pub const MAX_CORRIDOR_STATIONS: usize = 65_536;

/// Shape fingerprint of the `corridor` format (`cargo xtask check-formats`).
#[must_use]
pub fn corridor_schema_fingerprint() -> String {
    "CorridorProfile(format_version,bed_half_width_left_m,bed_half_width_right_m,cross_fall_pct,\
     superelevation,ditch,cut_slope_hv,fill_slope_hv,max_cut_m,max_fill_m,cut_bench,\
     catch_rounding_m,vertical,sample_spacing_m,source_road);\
     Superelevation(factor_m,max_pct);\
     CorridorDitch(width_m,depth_m);\
     CutBench(interval_m,width_m);\
     VerticalProfile(mode,max_grade_pct,vertical_curve_k_m,elevation_offset_m,smooth_window_m,vpi_tolerance_m);\
     VerticalProfileMode(FollowGround|SplineY);\
     CorridorRoadSource(road_asset,road_name,station_range_m,extra_width_m,sync_cross_section)"
        .to_string()
}

/// Migration sources for `corridor` (none: version 1 is the first).
#[must_use]
pub fn corridor_migration_sources() -> Vec<u32> {
    Vec::new()
}

/// Why a corridor profile, evaluation or apply call failed. [`Self::code`] is the agent error code.
#[derive(Clone, Debug, PartialEq, thiserror::Error)]
pub enum CorridorError {
    /// The profile file exceeds [`MAX_CORRIDOR_FILE_BYTES`].
    #[error("corridor file is {bytes} bytes (max {MAX_CORRIDOR_FILE_BYTES})")]
    FileTooLarge {
        /// File size in bytes.
        bytes: usize,
    },
    /// The file's `format_version` is unsupported (0 or newer than [`CORRIDOR_FORMAT_VERSION`]).
    #[error("corridor format_version {0} is not supported (expected {CORRIDOR_FORMAT_VERSION})")]
    UnsupportedVersion(u32),
    /// Malformed RON or missing required fields.
    #[error("corridor profile parse error: {0}")]
    Parse(String),
    /// A profile setting is non-finite or outside its valid range.
    #[error("corridor profile `{field}`: {message}")]
    InvalidProfile {
        /// Offending field name.
        field: &'static str,
        /// Human-readable reason.
        message: String,
    },
    /// The spline has too few points, zero horizontal length, or non-finite coordinates.
    #[error("corridor spline: {0}")]
    InvalidSpline(String),
    /// Too many stations were requested for the spline length and sample spacing.
    #[error("corridor requires {stations} stations (max {MAX_CORRIDOR_STATIONS})")]
    TooManyStations {
        /// Requested station count.
        stations: usize,
    },
    /// An edit-layer error while applying the corridor to the world.
    #[error("corridor edit layer: {0}")]
    EditLayer(#[from] EditLayerError),
    /// A mask file could not be encoded or written.
    #[error("corridor mask I/O: {0}")]
    MaskIo(String),
}

impl CorridorError {
    /// Lowercase ASCII error code for the agent protocol (`book/agents/terrain-corridor.md`).
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::FileTooLarge { .. } => "corridor_file_too_large",
            Self::UnsupportedVersion(_) => "corridor_unsupported_version",
            Self::Parse(_) => "corridor_parse_error",
            Self::InvalidProfile { .. } => "corridor_invalid_profile",
            Self::InvalidSpline(_) => "corridor_invalid_spline",
            Self::TooManyStations { .. } => "corridor_too_many_stations",
            Self::EditLayer(e) => e.code(),
            Self::MaskIo(_) => "corridor_mask_io",
        }
    }
}

/// Optional banking across the corridor bed driven by horizontal curvature.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Superelevation {
    /// Curvature-to-slope factor, meters (`e = clamp(kappa * factor_m, -max_pct/100, max_pct/100)`).
    pub factor_m: f64,
    /// Maximum cross-slope banking magnitude, percent (`0..=50`).
    pub max_pct: f64,
}

/// Optional roadside drainage ditch placed immediately outside each bed edge.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CorridorDitch {
    /// Total horizontal width of the ditch on each side, meters (`> 0`).
    pub width_m: f64,
    /// Depth below the bed edge elevation, meters (`>= 0`).
    pub depth_m: f64,
}

/// Optional flat horizontal bench inserted in cut banks every `interval_m` of cut rise.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CutBench {
    /// Vertical cut rise between benches, meters (`> 0`).
    pub interval_m: f64,
    /// Horizontal width of each flat bench, meters (`> 0`).
    pub width_m: f64,
}

/// Source of the raw centerline elevation before grade limiting and parabolic vertical curves.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum VerticalProfileMode {
    /// Follow the terrain ground height along the centerline (plus `elevation_offset_m`).
    #[default]
    FollowGround,
    /// Follow the spline control curve's own world Y elevation (plus `elevation_offset_m`).
    SplineY,
}

/// Vertical alignment parameters: mode, longitudinal max grade, and parabolic vertical curves.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct VerticalProfile {
    /// How the raw centerline elevation is sampled.
    pub mode: VerticalProfileMode,
    /// Maximum allowed longitudinal grade, percent (`0.1..=100.0`).
    pub max_grade_pct: f64,
    /// Parabolic vertical curve rate `K`, meters per 1% algebraic grade change (`0.0` disables).
    pub vertical_curve_k_m: f64,
    /// Constant vertical shift added to the raw centerline elevation, meters (e.g. negative for a
    /// canal, positive for a levee).
    pub elevation_offset_m: f64,
    /// Optional symmetric moving-average smoothing window along stationing, meters (`0.0` disables).
    pub smooth_window_m: f64,
    /// Vertical tolerance for Ramer-Douglas-Peucker VPI extraction, meters (`0.0` keeps every
    /// slope break).
    pub vpi_tolerance_m: f64,
}

impl Default for VerticalProfile {
    fn default() -> Self {
        Self {
            mode: VerticalProfileMode::FollowGround,
            max_grade_pct: 8.0,
            vertical_curve_k_m: 15.0,
            elevation_offset_m: 0.0,
            smooth_window_m: 0.0,
            vpi_tolerance_m: 0.05,
        }
    }
}

/// Optional link from a [`CorridorProfile`] to a frozen `.road.ron` v1 asset and road spline
/// selector (`docs/specs/82-terrain-editing.md` § 16.6, ADR-16096).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CorridorRoadSource {
    /// Project-relative path to the `.road.ron` v1 profile asset (e.g. `"roads/highway.road.ron"`).
    pub road_asset: String,
    /// Optional scene entity `Name` filter (`None` matches every `RoadOf` spline using `road_asset`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub road_name: Option<String>,
    /// Optional horizontal station slice `[start_m, end_m]` along the matched road spline.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub station_range_m: Option<[f64; 2]>,
    /// Extra width added to each bed half-width beyond carriageway and shoulders, meters.
    pub extra_width_m: f64,
    /// When `true`, derives `bed_half_width_left_m`, `bed_half_width_right_m`, and `cross_fall_pct`
    /// from the linked `.road.ron` asset.
    pub sync_cross_section: bool,
}

impl Default for CorridorRoadSource {
    fn default() -> Self {
        Self {
            road_asset: String::new(),
            road_name: None,
            station_range_m: None,
            extra_width_m: 0.0,
            sync_cross_section: true,
        }
    }
}

/// Road cross-section and junction metrics extracted from a `.road.ron` v1 profile without
/// coupling `regia_terrain` to `regia_procgen` (`docs/specs/82-terrain-editing.md` § 16.6,
/// ADR-16096).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CorridorRoadMetrics {
    /// Carriageway width, meters.
    pub width_m: f64,
    /// Left and right shoulder widths, meters.
    pub shoulders_m: [f64; 2],
    /// Outward crown cross-slope, percent.
    pub cross_slope_pct: f64,
    /// Extra flattened width beyond shoulders (`RoadTerrain::flatten_extra_m`), meters.
    pub flatten_extra_m: f64,
    /// Junction cut-back margin beyond the crossing road's half-width (`RoadJunction::margin_m`),
    /// meters.
    pub junction_margin_m: f64,
}

impl Default for CorridorRoadMetrics {
    fn default() -> Self {
        Self {
            width_m: 7.0,
            shoulders_m: [0.5, 0.5],
            cross_slope_pct: 2.0,
            flatten_extra_m: 1.0,
            junction_margin_m: 1.0,
        }
    }
}

/// Cross-section and vertical grading profile for a spline cut-and-fill corridor
/// (`<name>.corridor.ron` v1, `docs/formats/corridor-ron.md`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CorridorProfile {
    /// Always [`CORRIDOR_FORMAT_VERSION`].
    pub format_version: u32,
    /// Left bed half-width from the centerline, meters (`>= 0`).
    pub bed_half_width_left_m: f64,
    /// Right bed half-width from the centerline, meters (`>= 0`).
    pub bed_half_width_right_m: f64,
    /// Outward cross-fall (crown) slope, percent (`-50..=50`; positive drops outward).
    pub cross_fall_pct: f64,
    /// Optional superelevation from horizontal curvature with a cap.
    pub superelevation: Option<Superelevation>,
    /// Optional roadside ditch outside each bed edge.
    pub ditch: Option<CorridorDitch>,
    /// Cut bank slope ratio horizontal:vertical (`H:V`, `0.05..=20.0`).
    pub cut_slope_hv: f64,
    /// Fill embankment slope ratio horizontal:vertical (`H:V`, `0.05..=20.0`).
    pub fill_slope_hv: f64,
    /// Maximum cut depth below natural ground, meters (`> 0`).
    pub max_cut_m: f64,
    /// Maximum fill height above natural ground, meters (`> 0`).
    pub max_fill_m: f64,
    /// Optional horizontal cut bench every `interval_m` meters of cut height.
    pub cut_bench: Option<CutBench>,
    /// Catch-point parabolic rounding width, meters (`0.0` for sharp daylight).
    pub catch_rounding_m: f64,
    /// Vertical profile mode, grade limit, and parabolic vertical curves.
    pub vertical: VerticalProfile,
    /// Fixed horizontal station sample spacing along the spline, meters (`0.05..=100.0`).
    pub sample_spacing_m: f64,
    /// Optional source road asset reference linking this corridor to a frozen `.road.ron` v1
    /// profile and road spline(s) (ADR-16096).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_road: Option<CorridorRoadSource>,
}

impl Default for CorridorProfile {
    fn default() -> Self {
        Self {
            format_version: CORRIDOR_FORMAT_VERSION,
            bed_half_width_left_m: 4.0,
            bed_half_width_right_m: 4.0,
            cross_fall_pct: 2.0,
            superelevation: None,
            ditch: None,
            cut_slope_hv: 1.5,
            fill_slope_hv: 2.0,
            max_cut_m: 30.0,
            max_fill_m: 30.0,
            cut_bench: None,
            catch_rounding_m: 0.0,
            vertical: VerticalProfile::default(),
            sample_spacing_m: 1.0,
            source_road: None,
        }
    }
}

fn check_range(field: &'static str, v: f64, lo: f64, hi: f64) -> Result<(), CorridorError> {
    if v.is_finite() && (lo..=hi).contains(&v) {
        Ok(())
    } else {
        Err(CorridorError::InvalidProfile {
            field,
            message: format!("must be finite in {lo}..={hi} (got {v})"),
        })
    }
}

fn check_pos(field: &'static str, v: f64, hi: f64) -> Result<(), CorridorError> {
    if v.is_finite() && v > 0.0 && v <= hi {
        Ok(())
    } else {
        Err(CorridorError::InvalidProfile {
            field,
            message: format!("must be finite in (0, {hi}] (got {v})"),
        })
    }
}

impl CorridorProfile {
    /// Parses a `.corridor.ron` text document, checking `format_version` before the typed parse.
    ///
    /// # Errors
    ///
    /// Returns [`CorridorError`] for oversize files, unsupported versions, syntax/unknown-field
    /// errors, or out-of-range settings.
    pub fn from_ron(text: &str) -> Result<Self, CorridorError> {
        if text.len() > MAX_CORRIDOR_FILE_BYTES {
            return Err(CorridorError::FileTooLarge { bytes: text.len() });
        }
        let version = regia_core::version::peek_ron_version(text).map_err(CorridorError::Parse)?;
        if version != CORRIDOR_FORMAT_VERSION {
            return Err(CorridorError::UnsupportedVersion(version));
        }
        let profile: Self = ron::from_str(text).map_err(|e| CorridorError::Parse(e.to_string()))?;
        profile.validate()?;
        Ok(profile)
    }

    /// Serializes the profile as canonical pretty RON.
    ///
    /// # Errors
    ///
    /// Returns [`CorridorError`] if the profile is invalid or serialization fails.
    pub fn to_ron(&self) -> Result<String, CorridorError> {
        self.validate()?;
        let cfg = ron::ser::PrettyConfig::new()
            .depth_limit(4)
            .separate_tuple_members(true)
            .enumerate_arrays(false)
            .new_line("\n");
        let mut s = ron::ser::to_string_pretty(self, cfg).map_err(|e| CorridorError::Parse(e.to_string()))?;
        if !s.ends_with('\n') {
            s.push('\n');
        }
        Ok(s)
    }

    /// Validates all profile fields and numeric bounds.
    ///
    /// # Errors
    ///
    /// Returns [`CorridorError::UnsupportedVersion`] or [`CorridorError::InvalidProfile`].
    pub fn validate(&self) -> Result<(), CorridorError> {
        if self.format_version != CORRIDOR_FORMAT_VERSION {
            return Err(CorridorError::UnsupportedVersion(self.format_version));
        }
        check_range("bed_half_width_left_m", self.bed_half_width_left_m, 0.0, 1000.0)?;
        check_range("bed_half_width_right_m", self.bed_half_width_right_m, 0.0, 1000.0)?;
        check_range("cross_fall_pct", self.cross_fall_pct, -50.0, 50.0)?;
        if let Some(sup) = self.superelevation {
            check_range("superelevation.factor_m", sup.factor_m, 0.0, 10_000.0)?;
            check_range("superelevation.max_pct", sup.max_pct, 0.0, 50.0)?;
        }
        if let Some(ditch) = self.ditch {
            check_pos("ditch.width_m", ditch.width_m, 500.0)?;
            check_range("ditch.depth_m", ditch.depth_m, 0.0, 500.0)?;
        }
        check_range("cut_slope_hv", self.cut_slope_hv, 0.05, 20.0)?;
        check_range("fill_slope_hv", self.fill_slope_hv, 0.05, 20.0)?;
        check_pos("max_cut_m", self.max_cut_m, 1000.0)?;
        check_pos("max_fill_m", self.max_fill_m, 1000.0)?;
        if let Some(bench) = self.cut_bench {
            check_pos("cut_bench.interval_m", bench.interval_m, 500.0)?;
            check_pos("cut_bench.width_m", bench.width_m, 200.0)?;
        }
        check_range("catch_rounding_m", self.catch_rounding_m, 0.0, 50.0)?;
        check_range("vertical.max_grade_pct", self.vertical.max_grade_pct, 0.1, 100.0)?;
        check_range(
            "vertical.vertical_curve_k_m",
            self.vertical.vertical_curve_k_m,
            0.0,
            10_000.0,
        )?;
        check_range(
            "vertical.elevation_offset_m",
            self.vertical.elevation_offset_m,
            -1000.0,
            1000.0,
        )?;
        check_range(
            "vertical.smooth_window_m",
            self.vertical.smooth_window_m,
            0.0,
            1000.0,
        )?;
        check_range(
            "vertical.vpi_tolerance_m",
            self.vertical.vpi_tolerance_m,
            0.0,
            100.0,
        )?;
        check_range("sample_spacing_m", self.sample_spacing_m, 0.05, 100.0)?;
        if let Some(src) = &self.source_road {
            let trimmed = src.road_asset.trim();
            if trimmed.is_empty() || trimmed.len() > 512 || trimmed.contains('\0') || trimmed.contains('\\') {
                return Err(CorridorError::InvalidProfile {
                    field: "source_road.road_asset",
                    message: "must be a non-empty relative path (<= 512 bytes, forward slashes)".into(),
                });
            }
            let p = Path::new(trimmed);
            if p.is_absolute()
                || p.components()
                    .any(|c| !matches!(c, std::path::Component::Normal(_)))
            {
                return Err(CorridorError::InvalidProfile {
                    field: "source_road.road_asset",
                    message: "must be a project-relative path without `..` or root prefix".into(),
                });
            }
            if let Some(name) = &src.road_name {
                let nt = name.trim();
                if nt.is_empty() || nt.len() > 256 || nt.contains('\0') {
                    return Err(CorridorError::InvalidProfile {
                        field: "source_road.road_name",
                        message: "must be non-empty (<= 256 bytes) when set".into(),
                    });
                }
            }
            if let Some([start, end]) = src.station_range_m
                && !(start.is_finite()
                    && end.is_finite()
                    && start >= 0.0
                    && end > start
                    && end <= 1_000_000.0)
            {
                return Err(CorridorError::InvalidProfile {
                    field: "source_road.station_range_m",
                    message: format!(
                        "must be finite [start, end] with 0 <= start < end <= 1e6 (got [{start}, {end}])"
                    ),
                });
            }
            check_range("source_road.extra_width_m", src.extra_width_m, 0.0, 500.0)?;
        }
        Ok(())
    }

    /// Returns a derived copy of this profile whose bed half-widths and crown cross-fall are
    /// driven by `metrics` (from a `.road.ron` v1 asset) when `source_road.sync_cross_section` is
    /// enabled (or when `source_road` is `None`).
    ///
    /// # Errors
    ///
    /// Returns [`CorridorError::InvalidProfile`] if `metrics` or the resulting profile fails
    /// validation.
    pub fn with_road_metrics(&self, metrics: &CorridorRoadMetrics) -> Result<Self, CorridorError> {
        check_pos("road.width_m", metrics.width_m, 1000.0)?;
        check_range("road.shoulders_m[0]", metrics.shoulders_m[0], 0.0, 1000.0)?;
        check_range("road.shoulders_m[1]", metrics.shoulders_m[1], 0.0, 1000.0)?;
        check_range("road.cross_slope_pct", metrics.cross_slope_pct, -50.0, 50.0)?;
        check_range("road.flatten_extra_m", metrics.flatten_extra_m, 0.0, 1000.0)?;
        check_range("road.junction_margin_m", metrics.junction_margin_m, 0.0, 1000.0)?;
        let mut out = self.clone();
        let (sync, extra) = match &self.source_road {
            Some(src) => (src.sync_cross_section, src.extra_width_m),
            None => (true, 0.0),
        };
        if sync {
            out.bed_half_width_left_m = 0.5 * metrics.width_m + metrics.shoulders_m[0] + extra;
            out.bed_half_width_right_m = 0.5 * metrics.width_m + metrics.shoulders_m[1] + extra;
            out.cross_fall_pct = metrics.cross_slope_pct;
        }
        out.validate()?;
        Ok(out)
    }

    /// Total section half-width (bed plus optional ditch) on the left (`side_sign < 0`) or right
    /// (`side_sign > 0`) side, meters.
    #[must_use]
    pub fn section_half_width(&self, right_side: bool) -> f64 {
        let bed = if right_side {
            self.bed_half_width_right_m
        } else {
            self.bed_half_width_left_m
        };
        let ditch_w = self.ditch.map_or(0.0, |d| d.width_m);
        bed + ditch_w
    }

    /// Elevation relative to centerline `design_y` inside the bed or ditch section for signed
    /// lateral offset `offset_m` (negative = left, positive = right) and superelevation slope `e`
    /// (dimensionless rise/run; positive raises left, lowers right).
    #[must_use]
    pub fn section_relative_y(&self, offset_m: f64, superelevation: f64) -> f64 {
        self.section_relative_y_scaled(offset_m, superelevation, 1.0)
    }

    /// Like [`Self::section_relative_y`], scaling crown, superelevation and ditch depth by
    /// `cross_scale` (`0.0` produces a level, ditch-free junction table; `1.0` is full section).
    #[must_use]
    pub fn section_relative_y_scaled(&self, offset_m: f64, superelevation: f64, cross_scale: f64) -> f64 {
        let scale = cross_scale.clamp(0.0, 1.0);
        if scale == 0.0 {
            return 0.0;
        }
        let right = offset_m >= 0.0;
        let bed_w = if right {
            self.bed_half_width_right_m
        } else {
            self.bed_half_width_left_m
        };
        let abs_o = offset_m.abs();
        let crown = self.cross_fall_pct * 0.01 * scale;
        let sup = superelevation * scale;
        let bed_y = |signed_o: f64| -> f64 {
            let normal_crown = -crown * signed_o.abs();
            if sup == 0.0 {
                normal_crown
            } else {
                let bank = -sup * signed_o;
                let t = if crown.abs() > 1.0e-9 {
                    (sup.abs() / crown.abs()).min(1.0)
                } else {
                    1.0
                };
                (1.0 - t) * normal_crown + t * bank
            }
        };
        if abs_o <= bed_w {
            bed_y(offset_m)
        } else {
            let edge_o = if right { bed_w } else { -bed_w };
            let edge_y = bed_y(edge_o);
            if let Some(ditch) = self.ditch {
                let depth = ditch.depth_m * scale;
                let u = (abs_o - bed_w).clamp(0.0, ditch.width_m);
                let half = 0.5 * ditch.width_m;
                if u <= half && half > 0.0 {
                    edge_y - depth * (u / half)
                } else {
                    edge_y - depth
                }
            } else {
                edge_y
            }
        }
    }

    /// Vertical rise of the cut bank above the section edge at horizontal distance `d >= 0` past
    /// the section edge, accounting for optional cut benching.
    #[must_use]
    pub fn cut_bank_rise(&self, d: f64) -> f64 {
        if d <= 0.0 {
            return 0.0;
        }
        let s = self.cut_slope_hv;
        match self.cut_bench {
            None => d / s,
            Some(bench) => {
                let slope_run = bench.interval_m * s;
                let pitch = slope_run + bench.width_m;
                let k = (d / pitch).floor();
                let rem = d - k * pitch;
                let rise = (rem / s).min(bench.interval_m);
                k * bench.interval_m + rise
            }
        }
    }

    /// Vertical drop of the fill slope below the section edge at horizontal distance `d >= 0` past
    /// the section edge.
    #[must_use]
    pub fn fill_bank_drop(&self, d: f64) -> f64 {
        if d <= 0.0 { 0.0 } else { d / self.fill_slope_hv }
    }
}

/// Whether a bank side at a station is in cut, fill, or flush with the ground.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum BankKind {
    /// Section edge sits below natural ground; cut slope rises to daylight.
    Cut,
    /// Section edge sits above natural ground; fill slope descends to daylight.
    Fill,
    /// Section edge meets natural ground at zero bank distance.
    Flush,
}

/// One sampled station along the horizontal and vertical corridor alignment.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CorridorStation {
    /// Cumulative horizontal station distance from spline start, meters.
    pub station_m: f64,
    /// Centerline world XZ position, meters.
    pub xz: [f64; 2],
    /// Unit horizontal tangent vector in XZ.
    pub tangent: [f64; 2],
    /// Unit horizontal right vector in XZ (`[-tangent.z, tangent.x]`).
    pub right: [f64; 2],
    /// Signed horizontal curvature `kappa` (`1/m`, positive turning right).
    pub curvature: f64,
    /// Natural ground height at the centerline, meters.
    pub ground_y: f64,
    /// Design centerline elevation after vertical grading, meters.
    pub design_y: f64,
    /// Effective superelevation slope (dimensionless rise/run; positive raises left).
    pub superelevation: f64,
    /// Left bank classification at this station.
    pub left_kind: BankKind,
    /// Horizontal distance from left section edge to left catch point, meters.
    pub left_catch_run_m: f64,
    /// Total lateral distance from centerline to left catch point, meters.
    pub left_catch_offset_m: f64,
    /// World XZ of the left catch point.
    pub left_catch_xz: [f64; 2],
    /// Right bank classification at this station.
    pub right_kind: BankKind,
    /// Horizontal distance from right section edge to right catch point, meters.
    pub right_catch_run_m: f64,
    /// Total lateral distance from centerline to right catch point, meters.
    pub right_catch_offset_m: f64,
    /// World XZ of the right catch point.
    pub right_catch_xz: [f64; 2],
}

/// Which depth clamp fired at a station.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ClampKind {
    /// Cut depth exceeded `max_cut_m`.
    Cut,
    /// Fill height exceeded `max_fill_m`.
    Fill,
}

/// A station where one or more cells were clamped by `max_cut_m` or `max_fill_m`.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct ClampedStation {
    /// Nearest station distance along the corridor, meters.
    pub station_m: f64,
    /// Whether cut or fill was clamped.
    pub kind: ClampKind,
    /// Maximum unclamped depth beyond the profile limit at this station, meters.
    pub max_excess_m: f64,
    /// Number of heightfield cells clamped at this station.
    pub cell_count: u64,
}

/// Average-end-area earthwork entry at one station.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct StationVolume {
    /// Station distance along the corridor, meters.
    pub station_m: f64,
    /// Cross-sectional cut area at this station, m².
    pub cut_area_m2: f64,
    /// Cross-sectional fill area at this station, m².
    pub fill_area_m2: f64,
    /// Cumulative average-end-area cut volume from station 0 through this station, m³.
    pub cumulative_cut_m3: f64,
    /// Cumulative average-end-area fill volume from station 0 through this station, m³.
    pub cumulative_fill_m3: f64,
    /// Mass-haul ordinate (`cumulative_cut_m3 - cumulative_fill_m3`), m³.
    pub mass_haul_ordinate_m3: f64,
}

/// Complete earthwork volume report comparing exact cell-sum and average-end-area volumes.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CorridorVolumes {
    /// Exact grid cell-sum cut volume (`sum(-delta * cell_area)`), m³.
    pub cell_cut_m3: f64,
    /// Exact grid cell-sum fill volume (`sum(+delta * cell_area)`), m³.
    pub cell_fill_m3: f64,
    /// Net cell-sum earthwork (`cell_cut_m3 - cell_fill_m3`), m³.
    pub cell_net_m3: f64,
    /// Total average-end-area cut volume, m³.
    pub aea_cut_m3: f64,
    /// Total average-end-area fill volume, m³.
    pub aea_fill_m3: f64,
    /// Net average-end-area earthwork (`aea_cut_m3 - aea_fill_m3`), m³.
    pub aea_net_m3: f64,
    /// Derived grid discretization upper bound on `|cell - aea|`, m³.
    pub discretization_bound_m3: f64,
    /// Per-station cross-section areas, cumulative volumes, and mass-haul ordinates.
    pub stations: Vec<StationVolume>,
}

/// Cut, fill and bank mask rasters aligned 1:1 with the terrain heightfield grid.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CorridorMasks {
    /// Grid columns.
    pub width: u32,
    /// Grid rows.
    pub height: u32,
    /// Cut mask (`0..=255`), row-major; non-zero where the corridor cuts below ground.
    pub cut_mask: Vec<u8>,
    /// Fill mask (`0..=255`), row-major; non-zero where the corridor fills above ground.
    pub fill_mask: Vec<u8>,
    /// Bank mask (`0..=255`), row-major; non-zero on cut/fill embankment slopes outside the bed.
    pub bank_mask: Vec<u8>,
}

impl CorridorMasks {
    /// Converts the cut mask into a scatter [`DensityMap`] (`0.0..=1.0`).
    #[must_use]
    pub fn cut_density_map(&self) -> Option<DensityMap> {
        let vals = self.cut_mask.iter().map(|&b| f32::from(b) / 255.0).collect();
        DensityMap::new(self.width, self.height, vals).ok()
    }

    /// Converts the fill mask into a scatter [`DensityMap`] (`0.0..=1.0`).
    #[must_use]
    pub fn fill_density_map(&self) -> Option<DensityMap> {
        let vals = self.fill_mask.iter().map(|&b| f32::from(b) / 255.0).collect();
        DensityMap::new(self.width, self.height, vals).ok()
    }

    /// Converts the bank mask into a scatter [`DensityMap`] (`0.0..=1.0`).
    #[must_use]
    pub fn bank_density_map(&self) -> Option<DensityMap> {
        let vals = self.bank_mask.iter().map(|&b| f32::from(b) / 255.0).collect();
        DensityMap::new(self.width, self.height, vals).ok()
    }

    /// Converts the cut mask into a [`RegionMask`].
    #[must_use]
    pub fn cut_region_mask(&self) -> Option<RegionMask> {
        RegionMask::from_bytes(self.width, self.height, self.cut_mask.clone())
    }

    /// Converts the fill mask into a [`RegionMask`].
    #[must_use]
    pub fn fill_region_mask(&self) -> Option<RegionMask> {
        RegionMask::from_bytes(self.width, self.height, self.fill_mask.clone())
    }

    /// Converts the bank mask into a [`RegionMask`].
    #[must_use]
    pub fn bank_region_mask(&self) -> Option<RegionMask> {
        RegionMask::from_bytes(self.width, self.height, self.bank_mask.clone())
    }

    /// Counts non-zero cells in `(cut, fill, bank)`.
    #[must_use]
    pub fn nonzero_counts(&self) -> (u64, u64, u64) {
        let count = |v: &[u8]| v.iter().filter(|&&b| b > 0).count() as u64;
        (
            count(&self.cut_mask),
            count(&self.fill_mask),
            count(&self.bank_mask),
        )
    }

    /// Writes `cut`, `fill` and `bank` masks as 8-bit grayscale PNG files atomically into `dir`
    /// with file names `<prefix>_cut.png`, `<prefix>_fill.png`, `<prefix>_bank.png`.
    ///
    /// # Errors
    ///
    /// Returns [`CorridorError::MaskIo`] on directory creation, PNG encoding or file I/O failure.
    pub fn write_pngs(&self, dir: &Path, prefix: &str) -> Result<[std::path::PathBuf; 3], CorridorError> {
        std::fs::create_dir_all(dir).map_err(|e| CorridorError::MaskIo(e.to_string()))?;
        let p_cut = dir.join(format!("{prefix}_cut.png"));
        let p_fill = dir.join(format!("{prefix}_fill.png"));
        let p_bank = dir.join(format!("{prefix}_bank.png"));
        write_gray8_png(&p_cut, self.width, self.height, &self.cut_mask)?;
        write_gray8_png(&p_fill, self.width, self.height, &self.fill_mask)?;
        write_gray8_png(&p_bank, self.width, self.height, &self.bank_mask)?;
        Ok([p_cut, p_fill, p_bank])
    }
}

fn write_gray8_png(path: &Path, width: u32, height: u32, data: &[u8]) -> Result<(), CorridorError> {
    let mut bytes = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut bytes, width, height);
        encoder.set_color(png::ColorType::Grayscale);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder
            .write_header()
            .map_err(|e| CorridorError::MaskIo(e.to_string()))?;
        writer
            .write_image_data(data)
            .map_err(|e| CorridorError::MaskIo(e.to_string()))?;
        writer
            .finish()
            .map_err(|e| CorridorError::MaskIo(e.to_string()))?;
    }
    let tmp = path.with_extension(format!("png.tmp.{}", std::process::id()));
    std::fs::write(&tmp, &bytes).map_err(|e| CorridorError::MaskIo(e.to_string()))?;
    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        CorridorError::MaskIo(e.to_string())
    })
}

/// ECS component stored on a [`Terrain`] entity holding the latest cut/fill/bank mask rasters per
/// corridor edit-layer name, ready for materials and scatter consumers.
#[derive(Component, Clone, Debug, Default)]
pub struct TerrainCorridorMasks {
    /// Mask rasters keyed by corridor edit-layer name (ordered deterministically).
    pub layers: BTreeMap<String, CorridorMasks>,
}

/// One branch in a multi-corridor / road-network evaluation
/// (`docs/specs/82-terrain-editing.md` § 16.7, ADR-16096).
#[derive(Clone, Debug)]
pub struct CorridorBranch<'a> {
    /// Centerline spline of this branch.
    pub spline: &'a Spline,
    /// Optional world transform of the spline entity.
    pub transform: Option<&'a Affine3A>,
    /// Effective corridor profile for this branch.
    pub profile: &'a CorridorProfile,
    /// Junction cut-back margin beyond the crossing road's half-width, meters (e.g. from
    /// `RoadJunction::margin_m`).
    pub junction_margin_m: f64,
}

/// One detected road junction and its measured cut-and-fill blend diagnostics
/// (`docs/specs/82-terrain-editing.md` § 16.7, ADR-16096).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CorridorJunction {
    /// World XZ center of the junction cluster, meters.
    pub center_xz: [f64; 2],
    /// Common section-width-weighted junction table elevation, meters.
    pub elevation_y: f64,
    /// Junction core radius around `center_xz`, meters.
    pub core_radius_m: f64,
    /// Sorted indices of participating branches in the network.
    pub branch_indices: Vec<usize>,
    /// Maximum height step between 4-adjacent roadbed cells inside the junction core, meters.
    pub max_bed_step_m: f64,
    /// Maximum excess height step above the natural grid design slope across 4-adjacent footprint
    /// cells inside the junction blend zone, meters.
    pub max_excess_step_m: f64,
}

/// Per-branch preview polylines for multi-branch viewport overlays.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CorridorBranchPreview {
    /// Centerline polyline in world XZ, meters.
    pub centerline: Vec<[f64; 2]>,
    /// Left catch-line polyline in world XZ, meters.
    pub left_catch_line: Vec<[f64; 2]>,
    /// Right catch-line polyline in world XZ, meters.
    pub right_catch_line: Vec<[f64; 2]>,
}

/// Preview geometry of a corridor: sampled stations, footprint bounds, and catch lines.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CorridorPreview {
    /// Total horizontal corridor length, meters.
    pub length_m: f64,
    /// Sampled stations with centerline, design elevation, and left/right catch points.
    pub stations: Vec<CorridorStation>,
    /// Left catch-line polyline in world XZ, meters.
    pub left_catch_line: Vec<[f64; 2]>,
    /// Right catch-line polyline in world XZ, meters.
    pub right_catch_line: Vec<[f64; 2]>,
    /// World XZ bounding box `[min_x, min_z, max_x, max_z]` of the footprint.
    pub footprint_bounds_xz: [f64; 4],
    /// Count of terrain cells inside the footprint that will change.
    pub modified_cells: u64,
    /// Grid dirty rectangle `[col_start, row_start, col_end, row_end]` when at least one cell
    /// changes.
    pub dirty_rect: Option<[u32; 4]>,
    /// Stations where `max_cut_m` or `max_fill_m` clamped cells.
    pub clamped_stations: Vec<ClampedStation>,
    /// Earthwork volume report.
    pub volumes: CorridorVolumes,
    /// Deterministic BLAKE3 digest (64 hex chars) of the evaluated corridor.
    pub determinism_hash: String,
    /// Detected road junctions and their measured step diagnostics (empty for single corridors).
    #[serde(default)]
    pub junctions: Vec<CorridorJunction>,
    /// Per-branch polylines for multi-branch viewport overlays.
    #[serde(default)]
    pub branch_previews: Vec<CorridorBranchPreview>,
}

/// Full result of evaluating a corridor against a [`TerrainMap`] without mutating it.
#[derive(Clone, Debug)]
pub struct CorridorEvaluation {
    /// Sparse modified cells `(row_major_index, height_delta_m)` in ascending index order.
    pub deltas: Vec<(usize, f32)>,
    /// Cut, fill and bank mask rasters.
    pub masks: CorridorMasks,
    /// Preview summary, catch lines, clamping report, volumes and determinism hash.
    pub preview: CorridorPreview,
}

/// Options for applying an evaluated corridor to a [`Terrain`] entity in a [`World`].
#[derive(Clone, Debug)]
pub struct CorridorApplyOptions {
    /// Name of the `EditLayerBlend::Add` edit layer to create (or overwrite when
    /// `reuse_existing_layer` is true).
    pub layer_name: String,
    /// Optional material layer channel (`0..MAX_LAYERS`) painted where `bank_mask > 0` inside the
    /// corridor's edit layer.
    pub bank_material_layer: Option<usize>,
}

impl Default for CorridorApplyOptions {
    fn default() -> Self {
        Self {
            layer_name: "corridor".to_owned(),
            bank_material_layer: None,
        }
    }
}

/// Outcome of applying a corridor to a [`Terrain`] entity.
#[derive(Clone, Debug)]
pub struct CorridorApplyOutcome {
    /// Id of the created edit layer in [`TerrainEditLayers`].
    pub layer_id: u32,
    /// Name of the created edit layer.
    pub layer_name: String,
    /// Number of terrain samples recomputed.
    pub recomputed_samples: usize,
    /// Full evaluation result (deltas, masks, preview, volumes, hash).
    pub evaluation: CorridorEvaluation,
}

/// Evaluates `terrain`'s height in `f64` by exact bilinear interpolation at world `(x, z)`.
fn sample_bilinear_f64(map: &TerrainMap, x: f64, z: f64) -> f64 {
    let w = map.width();
    let h = map.height();
    let ww = f64::from(map.world_width());
    let wd = f64::from(map.world_depth());
    let origin = map.grid_origin();
    let x_min = f64::from(origin[0]) - 0.5 * ww;
    let z_min = f64::from(origin[1]) - 0.5 * wd;
    let u = ((x - x_min) / ww * f64::from(w - 1)).clamp(0.0, f64::from(w - 1));
    let v = ((z - z_min) / wd * f64::from(h - 1)).clamp(0.0, f64::from(h - 1));
    let c0 = (u.floor() as i64).clamp(0, i64::from(w - 1));
    let r0 = (v.floor() as i64).clamp(0, i64::from(h - 1));
    let c1 = (c0 + 1).min(i64::from(w - 1));
    let r1 = (r0 + 1).min(i64::from(h - 1));
    let fu = u - c0 as f64;
    let fv = v - r0 as f64;
    let h00 = f64::from(map.height_at_sample(c0, r0));
    let h10 = f64::from(map.height_at_sample(c1, r0));
    let h01 = f64::from(map.height_at_sample(c0, r1));
    let h11 = f64::from(map.height_at_sample(c1, r1));
    let top = h00 + (h10 - h00) * fu;
    let bot = h01 + (h11 - h01) * fu;
    top + (bot - top) * fv
}

struct SampledAlignment {
    stations_m: Vec<f64>,
    xz: Vec<[f64; 2]>,
    spline_y: Vec<f64>,
    closed: bool,
}

/// Samples `spline` (transformed by optional `transform`) into horizontal stations at fixed `f64`
/// spacing, optionally restricted to horizontal station slice `station_range_m`.
fn sample_horizontal_alignment_range(
    spline: &Spline,
    transform: Option<&Affine3A>,
    spacing_m: f64,
    station_range_m: Option<[f64; 2]>,
) -> Result<SampledAlignment, CorridorError> {
    if spline.points.len() < 2 {
        return Err(CorridorError::InvalidSpline(
            "spline must have at least 2 control points".into(),
        ));
    }
    if spline.points.iter().any(|p| !p.position.is_finite()) {
        return Err(CorridorError::InvalidSpline(
            "spline contains non-finite control points".into(),
        ));
    }
    let curve3d = match transform {
        Some(tf) => spline.world_curve(tf),
        None => spline.curve(),
    };
    let len3d = curve3d.length_f64();
    if !(len3d.is_finite() && len3d > 1.0e-4) {
        return Err(CorridorError::InvalidSpline("spline has zero length".into()));
    }
    // Dense oversampling of the 3D curve to re-parameterize by exact horizontal XZ arc length.
    let dense_steps = ((len3d / (spacing_m * 0.25)).ceil() as usize).clamp(16, MAX_CORRIDOR_STATIONS * 4);
    let mut raw_s = Vec::with_capacity(dense_steps + 1);
    let mut raw_xz: Vec<[f64; 2]> = Vec::with_capacity(dense_steps + 1);
    let mut raw_y = Vec::with_capacity(dense_steps + 1);
    let mut accum = 0.0_f64;
    for i in 0..=dense_steps {
        let d = len3d * (i as f64) / (dense_steps as f64);
        let sample = curve3d.at_distance_f64(d);
        let p = sample.position;
        if !p.is_finite() {
            return Err(CorridorError::InvalidSpline(
                "evaluated spline point is non-finite".into(),
            ));
        }
        let xz = [f64::from(p.x), f64::from(p.z)];
        if let Some(&prev) = raw_xz.last() {
            let dx = xz[0] - prev[0];
            let dz = xz[1] - prev[1];
            accum += (dx * dx + dz * dz).sqrt();
        }
        raw_s.push(accum);
        raw_xz.push(xz);
        raw_y.push(f64::from(p.y));
    }
    let total_h_len = accum;
    if !(total_h_len.is_finite() && total_h_len > 1.0e-4) {
        return Err(CorridorError::InvalidSpline(
            "spline has zero horizontal length in XZ".into(),
        ));
    }
    let (range_start, range_end, closed) = match station_range_m {
        None => (0.0, total_h_len, spline.closed),
        Some([start_m, end_m]) => {
            if start_m >= total_h_len - 1.0e-4 {
                return Err(CorridorError::InvalidSpline(format!(
                    "station_range_m start {start_m} exceeds spline horizontal length {total_h_len:.3}"
                )));
            }
            let clamped_end = end_m.min(total_h_len);
            if clamped_end - start_m <= 1.0e-4 {
                return Err(CorridorError::InvalidSpline(format!(
                    "station_range_m [{start_m}, {end_m}] has zero overlap with spline length {total_h_len:.3}"
                )));
            }
            (start_m, clamped_end, false)
        }
    };
    let span_len = range_end - range_start;
    let n_intervals = ((span_len / spacing_m).ceil() as usize).max(1);
    if n_intervals + 1 > MAX_CORRIDOR_STATIONS {
        return Err(CorridorError::TooManyStations {
            stations: n_intervals + 1,
        });
    }
    let mut stations_m = Vec::with_capacity(n_intervals + 1);
    let mut xz = Vec::with_capacity(n_intervals + 1);
    let mut spline_y = Vec::with_capacity(n_intervals + 1);
    let mut cursor = 0usize;
    for i in 0..=n_intervals {
        let local_s = span_len * (i as f64) / (n_intervals as f64);
        let target = range_start + local_s;
        while cursor + 1 < raw_s.len() && raw_s[cursor + 1] < target {
            cursor += 1;
        }
        let (px, pz, py) = if cursor + 1 >= raw_s.len() {
            let last = raw_xz.len() - 1;
            (raw_xz[last][0], raw_xz[last][1], raw_y[last])
        } else {
            let s0 = raw_s[cursor];
            let s1 = raw_s[cursor + 1];
            let t = if s1 > s0 {
                ((target - s0) / (s1 - s0)).clamp(0.0, 1.0)
            } else {
                0.0
            };
            (
                raw_xz[cursor][0] + (raw_xz[cursor + 1][0] - raw_xz[cursor][0]) * t,
                raw_xz[cursor][1] + (raw_xz[cursor + 1][1] - raw_xz[cursor][1]) * t,
                raw_y[cursor] + (raw_y[cursor + 1] - raw_y[cursor]) * t,
            )
        };
        stations_m.push(local_s);
        xz.push([px, pz]);
        spline_y.push(py);
    }
    Ok(SampledAlignment {
        stations_m,
        xz,
        spline_y,
        closed,
    })
}

/// Computes unit horizontal tangents, unit right normals, and signed horizontal curvature `kappa`.
fn compute_horizontal_frames(
    stations_m: &[f64],
    xz: &[[f64; 2]],
    closed: bool,
) -> (Vec<[f64; 2]>, Vec<[f64; 2]>, Vec<f64>) {
    let n = xz.len();
    let mut tangents = Vec::with_capacity(n);
    let mut rights = Vec::with_capacity(n);
    for i in 0..n {
        let (a, b) = if n == 1 {
            (xz[0], [xz[0][0] + 1.0, xz[0][1]])
        } else if i == 0 {
            if closed && n > 2 {
                (xz[n - 2], xz[1])
            } else {
                (xz[0], xz[1])
            }
        } else if i + 1 == n {
            if closed && n > 2 {
                (xz[n - 2], xz[1])
            } else {
                (xz[n - 2], xz[n - 1])
            }
        } else {
            (xz[i - 1], xz[i + 1])
        };
        let dx = b[0] - a[0];
        let dz = b[1] - a[1];
        let len = (dx * dx + dz * dz).sqrt();
        let t = if len > 1.0e-12 {
            [dx / len, dz / len]
        } else if let Some(&prev) = tangents.last() {
            prev
        } else {
            [1.0, 0.0]
        };
        let r = [-t[1], t[0]];
        tangents.push(t);
        rights.push(r);
    }
    let mut curvatures = vec![0.0_f64; n];
    if n >= 3 {
        for i in 0..n {
            let (i_prev, i_next, ds) = if i == 0 {
                if closed {
                    let ds_back = stations_m[n - 1] - stations_m[n - 2];
                    let ds_fwd = stations_m[1] - stations_m[0];
                    (n - 2, 1, ds_back + ds_fwd)
                } else {
                    (0, 1, stations_m[1] - stations_m[0])
                }
            } else if i + 1 == n {
                if closed {
                    let ds_back = stations_m[n - 1] - stations_m[n - 2];
                    let ds_fwd = stations_m[1] - stations_m[0];
                    (n - 2, 1, ds_back + ds_fwd)
                } else {
                    (n - 2, n - 1, stations_m[n - 1] - stations_m[n - 2])
                }
            } else {
                (i - 1, i + 1, stations_m[i + 1] - stations_m[i - 1])
            };
            if ds > 1.0e-9 {
                let dt = [
                    tangents[i_next][0] - tangents[i_prev][0],
                    tangents[i_next][1] - tangents[i_prev][1],
                ];
                curvatures[i] = (dt[0] * rights[i][0] + dt[1] * rights[i][1]) / ds;
            }
        }
    }
    (tangents, rights, curvatures)
}

/// Optional symmetric moving-average smoothing that preserves linear ramps and flat planes exactly.
fn smooth_profile(stations_m: &[f64], raw: &[f64], window_m: f64) -> Vec<f64> {
    let n = raw.len();
    if window_m <= 0.0 || n < 3 {
        return raw.to_vec();
    }
    let ds = if n > 1 {
        (stations_m[n - 1] - stations_m[0]) / ((n - 1) as f64)
    } else {
        1.0
    };
    let half = ((0.5 * window_m) / ds.max(1.0e-6)).round() as usize;
    if half == 0 {
        return raw.to_vec();
    }
    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        let span = half.min(i).min(n - 1 - i);
        let lo = i - span;
        let hi = i + span;
        let mut sum = 0.0_f64;
        for &val in &raw[lo..=hi] {
            sum += val;
        }
        out.push(sum / ((hi - lo + 1) as f64));
    }
    out
}

/// Exact `O(N)` McShane-Whitney Lipschitz envelope midpoint enforcing `|dz/ds| <= g_max`.
fn enforce_max_grade(stations_m: &[f64], z: &[f64], g_max: f64) -> Vec<f64> {
    let n = z.len();
    if n < 2 {
        return z.to_vec();
    }
    let mut lower = z.to_vec();
    for i in 1..n {
        let ds = (stations_m[i] - stations_m[i - 1]).max(0.0);
        lower[i] = lower[i].min(lower[i - 1] + g_max * ds);
    }
    for i in (0..n - 1).rev() {
        let ds = (stations_m[i + 1] - stations_m[i]).max(0.0);
        lower[i] = lower[i].min(lower[i + 1] + g_max * ds);
    }
    let mut upper = z.to_vec();
    for i in 1..n {
        let ds = (stations_m[i] - stations_m[i - 1]).max(0.0);
        upper[i] = upper[i].max(upper[i - 1] - g_max * ds);
    }
    for i in (0..n - 1).rev() {
        let ds = (stations_m[i + 1] - stations_m[i]).max(0.0);
        upper[i] = upper[i].max(upper[i + 1] - g_max * ds);
    }
    lower
        .iter()
        .zip(&upper)
        .map(|(&lo, &hi)| 0.5 * (lo + hi))
        .collect()
}

/// Ramer-Douglas-Peucker simplification on `(station, elevation)` preserving `|G| <= g_max` on
/// every chord.
fn extract_vpis(stations_m: &[f64], z: &[f64], tolerance_m: f64) -> Vec<usize> {
    let n = stations_m.len();
    if n <= 2 {
        return (0..n).collect();
    }
    let mut keep = vec![false; n];
    keep[0] = true;
    keep[n - 1] = true;
    let mut stack = vec![(0usize, n - 1)];
    while let Some((lo, hi)) = stack.pop() {
        if hi <= lo + 1 {
            continue;
        }
        let s0 = stations_m[lo];
        let s1 = stations_m[hi];
        let z0 = z[lo];
        let z1 = z[hi];
        let span = s1 - s0;
        let mut worst_idx = None;
        let mut worst_err = tolerance_m;
        for i in (lo + 1)..hi {
            let t = if span > 1.0e-12 {
                (stations_m[i] - s0) / span
            } else {
                0.0
            };
            let z_lin = z0 + (z1 - z0) * t;
            let err = (z[i] - z_lin).abs();
            if err > worst_err {
                worst_err = err;
                worst_idx = Some(i);
            }
        }
        if let Some(mid) = worst_idx {
            keep[mid] = true;
            stack.push((lo, mid));
            stack.push((mid, hi));
        }
    }
    keep.into_iter()
        .enumerate()
        .filter_map(|(i, k)| k.then_some(i))
        .collect()
}

/// Applies AASHTO symmetric parabolic vertical curves at VPI grade breaks.
fn apply_parabolic_vertical_curves(
    stations_m: &[f64],
    z_graded: &[f64],
    k_m: f64,
    vpi_tolerance_m: f64,
) -> Vec<f64> {
    let n = stations_m.len();
    if n < 3 || k_m <= 0.0 {
        return z_graded.to_vec();
    }
    let vpi_idx = extract_vpis(stations_m, z_graded, vpi_tolerance_m);
    let m = vpi_idx.len();
    if m < 3 {
        return z_graded.to_vec();
    }
    let vpi_s: Vec<f64> = vpi_idx.iter().map(|&i| stations_m[i]).collect();
    let vpi_z: Vec<f64> = vpi_idx.iter().map(|&i| z_graded[i]).collect();
    let mut seg_g = Vec::with_capacity(m - 1);
    for j in 0..(m - 1) {
        let ds = (vpi_s[j + 1] - vpi_s[j]).max(1.0e-12);
        seg_g.push((vpi_z[j + 1] - vpi_z[j]) / ds);
    }
    // Requested half-length of each interior vertical curve: L/2 = 0.5 * K * |G2 - G1| * 100.
    let mut half_l = vec![0.0_f64; m];
    for j in 1..(m - 1) {
        let a_pct = (seg_g[j] - seg_g[j - 1]).abs() * 100.0;
        let want_half = 0.5 * k_m * a_pct;
        let max_left = 0.5 * (vpi_s[j] - vpi_s[j - 1]);
        let max_right = 0.5 * (vpi_s[j + 1] - vpi_s[j]);
        half_l[j] = want_half.min(max_left).min(max_right);
    }
    // Evaluate the piecewise-tangent + parabolic vertical alignment at every station.
    let mut out = Vec::with_capacity(n);
    let mut seg = 0usize;
    for &s in stations_m {
        while seg + 1 < m - 1 && s > vpi_s[seg + 1] {
            seg += 1;
        }
        // Check if `s` falls inside the parabolic vertical curve centered at `seg` or `seg + 1`.
        let mut evaluated = None;
        for cand in [seg, seg + 1] {
            if cand > 0 && cand < m - 1 && half_l[cand] > 1.0e-9 {
                let hl = half_l[cand];
                let s_pvc = vpi_s[cand] - hl;
                let s_pvt = vpi_s[cand] + hl;
                if s >= s_pvc && s <= s_pvt {
                    let g1 = seg_g[cand - 1];
                    let g2 = seg_g[cand];
                    let z_pvc = vpi_z[cand] - g1 * hl;
                    let x = s - s_pvc;
                    let len = 2.0 * hl;
                    evaluated = Some(z_pvc + g1 * x + ((g2 - g1) / (2.0 * len)) * x * x);
                    break;
                }
            }
        }
        let y = evaluated.unwrap_or_else(|| {
            let s0 = vpi_s[seg];
            vpi_z[seg] + seg_g[seg] * (s - s0)
        });
        out.push(y);
    }
    out
}

/// Evaluates the vertical design elevations at every sampled station.
fn solve_vertical_profile(
    stations_m: &[f64],
    ground_y: &[f64],
    spline_y: &[f64],
    vp: &VerticalProfile,
) -> Vec<f64> {
    let raw: Vec<f64> = match vp.mode {
        VerticalProfileMode::FollowGround => ground_y.iter().map(|&g| g + vp.elevation_offset_m).collect(),
        VerticalProfileMode::SplineY => spline_y.iter().map(|&y| y + vp.elevation_offset_m).collect(),
    };
    let smoothed = smooth_profile(stations_m, &raw, vp.smooth_window_m);
    let g_max = vp.max_grade_pct * 0.01;
    let graded = enforce_max_grade(stations_m, &smoothed, g_max);
    apply_parabolic_vertical_curves(stations_m, &graded, vp.vertical_curve_k_m, vp.vpi_tolerance_m)
}

struct CatchRay {
    center_xz: [f64; 2],
    right_xz: [f64; 2],
    design_y: f64,
    superelevation: f64,
    cross_scale: f64,
    right_side: bool,
    step_m: f64,
    max_search_m: f64,
}

/// Computes the exact catch-point distance past the section edge along one side's cross-section
/// ray using stepping plus 32 iterations of `f64` bisection.
fn find_catch_point(map: &TerrainMap, profile: &CorridorProfile, ray: &CatchRay) -> (BankKind, f64) {
    let sign = if ray.right_side { 1.0 } else { -1.0 };
    let sec_w = profile.section_half_width(ray.right_side);
    let hinge_y =
        ray.design_y + profile.section_relative_y_scaled(sign * sec_w, ray.superelevation, ray.cross_scale);
    let ground_at = |d: f64| -> f64 {
        let dist = sec_w + d;
        let x = ray.center_xz[0] + sign * ray.right_xz[0] * dist;
        let z = ray.center_xz[1] + sign * ray.right_xz[1] * dist;
        sample_bilinear_f64(map, x, z)
    };
    let g0 = ground_at(0.0);
    let eps = 1.0e-9;
    if (g0 - hinge_y).abs() <= eps {
        return (BankKind::Flush, 0.0);
    }
    let is_cut = g0 > hinge_y;
    let kind = if is_cut { BankKind::Cut } else { BankKind::Fill };
    // Signed clearance: positive while still inside the bank, <= 0 once daylighted.
    let clearance = |d: f64| -> f64 {
        let g = ground_at(d);
        if is_cut {
            g - (hinge_y + profile.cut_bank_rise(d))
        } else {
            (hinge_y - profile.fill_bank_drop(d)) - g
        }
    };
    let step = ray.step_m.max(0.05);
    let mut prev_d = 0.0_f64;
    let mut d = step;
    while d <= ray.max_search_m {
        if clearance(d) <= 0.0 {
            let mut lo = prev_d;
            let mut hi = d;
            for _ in 0..32 {
                let mid = 0.5 * (lo + hi);
                if clearance(mid) > 0.0 {
                    lo = mid;
                } else {
                    hi = mid;
                }
            }
            return (kind, 0.5 * (lo + hi));
        }
        prev_d = d;
        d += step;
    }
    (kind, ray.max_search_m)
}

struct SectionQuery<'a> {
    profile: &'a CorridorProfile,
    design_y: f64,
    superelevation: f64,
    cross_scale: f64,
    ground_y: f64,
    offset_m: f64,
    bank_kind: BankKind,
    catch_run_m: f64,
    ground_at_d0: f64,
}

struct SectionEval {
    delta: f64,
    cut_w: f64,
    fill_w: f64,
    bank_w: f64,
    clamp_info: Option<(ClampKind, f64)>,
}

/// Computes the exact height delta `y_design - y_ground` (clamped by `max_cut_m` / `max_fill_m`)
/// and mask weights for a point at signed lateral offset `offset_m` relative to interpolated
/// station parameters.
fn eval_cross_section_delta(q: &SectionQuery<'_>) -> Option<SectionEval> {
    let profile = q.profile;
    let design_y = q.design_y;
    let superelevation = q.superelevation;
    let cross_scale = q.cross_scale;
    let ground_y = q.ground_y;
    let offset_m = q.offset_m;
    let bank_kind = q.bank_kind;
    let catch_run_m = q.catch_run_m;
    let ground_at_d0 = q.ground_at_d0;
    let right_side = offset_m >= 0.0;
    let abs_o = offset_m.abs();
    let bed_w = if right_side {
        profile.bed_half_width_right_m
    } else {
        profile.bed_half_width_left_m
    };
    let sec_w = profile.section_half_width(right_side);

    let (raw_delta, round_weight, is_bank) = if abs_o <= sec_w {
        let target = design_y + profile.section_relative_y_scaled(offset_m, superelevation, cross_scale);
        (target - ground_y, 1.0_f64, abs_o > bed_w && cross_scale > 1.0e-6)
    } else {
        let d = abs_o - sec_w;
        if bank_kind == BankKind::Flush || catch_run_m <= 1.0e-9 {
            return None;
        }
        let h_r = (0.5 * profile.catch_rounding_m).min(catch_run_m);
        if d > catch_run_m + h_r {
            return None;
        }
        let sign = if right_side { 1.0 } else { -1.0 };
        let hinge_y = design_y + profile.section_relative_y_scaled(sign * sec_w, superelevation, cross_scale);
        let slope_y_at = |dist: f64| -> f64 {
            match bank_kind {
                BankKind::Cut => hinge_y + profile.cut_bank_rise(dist),
                BankKind::Fill => hinge_y - profile.fill_bank_drop(dist),
                BankKind::Flush => hinge_y,
            }
        };
        if h_r > 1.0e-9 && d >= catch_run_m - h_r {
            let d0 = catch_run_m - h_r;
            let raw0 = slope_y_at(d0) - ground_at_d0;
            let valid_sign = match bank_kind {
                BankKind::Cut => raw0 < 0.0,
                BankKind::Fill => raw0 > 0.0,
                BankKind::Flush => false,
            };
            if !valid_sign {
                return None;
            }
            let t = ((d - d0) / (2.0 * h_r)).clamp(0.0, 1.0);
            let w = (1.0 - t) * (1.0 - t);
            if w <= 1.0e-12 {
                return None;
            }
            (raw0 * w, w, true)
        } else {
            let target = slope_y_at(d);
            let delta = target - ground_y;
            match bank_kind {
                BankKind::Cut if delta >= 0.0 => return None,
                BankKind::Fill if delta <= 0.0 => return None,
                BankKind::Flush => return None,
                _ => (delta, 1.0_f64, true),
            }
        }
    };

    let (clamped_delta, clamp_info) = if raw_delta < -profile.max_cut_m {
        (
            -profile.max_cut_m,
            Some((ClampKind::Cut, -raw_delta - profile.max_cut_m)),
        )
    } else if raw_delta > profile.max_fill_m {
        (
            profile.max_fill_m,
            Some((ClampKind::Fill, raw_delta - profile.max_fill_m)),
        )
    } else {
        (raw_delta, None)
    };
    let cut_w = if clamped_delta < -1.0e-9 {
        round_weight
    } else {
        0.0
    };
    let fill_w = if clamped_delta > 1.0e-9 { round_weight } else { 0.0 };
    let bank_w = if is_bank && (cut_w > 0.0 || fill_w > 0.0) {
        round_weight
    } else {
        0.0
    };
    Some(SectionEval {
        delta: clamped_delta,
        cut_w,
        fill_w,
        bank_w,
        clamp_info,
    })
}

/// Integrates cross-sectional `(cut_area_m2, fill_area_m2)` at one station using exact breakpoints
/// plus sub-cell composite trapezoidal quadrature in `f64`.
fn integrate_station_areas(
    map: &TerrainMap,
    profile: &CorridorProfile,
    st: &CorridorStation,
    cell_step: f64,
) -> (f64, f64) {
    let left_hr = (0.5 * profile.catch_rounding_m).min(st.left_catch_run_m);
    let right_hr = (0.5 * profile.catch_rounding_m).min(st.right_catch_run_m);
    let left_sec = profile.section_half_width(false);
    let right_sec = profile.section_half_width(true);
    let left_lim = -(left_sec + st.left_catch_run_m + left_hr);
    let right_lim = right_sec + st.right_catch_run_m + right_hr;

    // Collect all exact cross-section breakpoints (bed edges, ditch edges, catch points, benches).
    let mut knots = vec![
        left_lim,
        -(left_sec + st.left_catch_run_m),
        -(left_sec + (st.left_catch_run_m - left_hr).max(0.0)),
        -left_sec,
        -profile.bed_half_width_left_m,
        0.0,
        profile.bed_half_width_right_m,
        right_sec,
        right_sec + (st.right_catch_run_m - right_hr).max(0.0),
        right_sec + st.right_catch_run_m,
        right_lim,
    ];
    if let Some(ditch) = profile.ditch {
        let half = 0.5 * ditch.width_m;
        knots.push(-(profile.bed_half_width_left_m + half));
        knots.push(profile.bed_half_width_right_m + half);
    }
    if let Some(bench) = profile.cut_bench {
        let slope_run = bench.interval_m * profile.cut_slope_hv;
        let pitch = slope_run + bench.width_m;
        for &(kind, run, sec, sign) in &[
            (st.left_kind, st.left_catch_run_m, left_sec, -1.0),
            (st.right_kind, st.right_catch_run_m, right_sec, 1.0),
        ] {
            if kind == BankKind::Cut && pitch > 1.0e-6 {
                let mut k = 0usize;
                loop {
                    let d1 = k as f64 * pitch + slope_run;
                    let d2 = (k + 1) as f64 * pitch;
                    if d1 < run {
                        knots.push(sign * (sec + d1));
                    } else {
                        break;
                    }
                    if d2 < run {
                        knots.push(sign * (sec + d2));
                    }
                    k += 1;
                    if k > 256 {
                        break;
                    }
                }
            }
        }
    }
    knots.sort_by(f64::total_cmp);
    knots.dedup_by(|a, b| (*a - *b).abs() < 1.0e-9);

    let g_left_d0 = {
        let dist = left_sec + (st.left_catch_run_m - left_hr).max(0.0);
        sample_bilinear_f64(map, st.xz[0] - st.right[0] * dist, st.xz[1] - st.right[1] * dist)
    };
    let g_right_d0 = {
        let dist = right_sec + (st.right_catch_run_m - right_hr).max(0.0);
        sample_bilinear_f64(map, st.xz[0] + st.right[0] * dist, st.xz[1] + st.right[1] * dist)
    };
    let eval_at = |o: f64| -> (f64, f64) {
        let x = st.xz[0] + st.right[0] * o;
        let z = st.xz[1] + st.right[1] * o;
        let g = sample_bilinear_f64(map, x, z);
        let (kind, run, g_d0) = if o >= 0.0 {
            (st.right_kind, st.right_catch_run_m, g_right_d0)
        } else {
            (st.left_kind, st.left_catch_run_m, g_left_d0)
        };
        match eval_cross_section_delta(&SectionQuery {
            profile,
            design_y: st.design_y,
            superelevation: st.superelevation,
            cross_scale: 1.0,
            ground_y: g,
            offset_m: o,
            bank_kind: kind,
            catch_run_m: run,
            ground_at_d0: g_d0,
        }) {
            Some(ev) => ((-ev.delta).max(0.0), ev.delta.max(0.0)),
            None => (0.0, 0.0),
        }
    };

    let sub_step = (0.25 * cell_step).clamp(0.05, 0.5);
    let mut cut_area = 0.0_f64;
    let mut fill_area = 0.0_f64;
    for pair in knots.windows(2) {
        let o0 = pair[0];
        let o1 = pair[1];
        let span = o1 - o0;
        if span <= 1.0e-12 {
            continue;
        }
        let n_sub = ((span / sub_step).ceil() as usize).clamp(1, 512);
        let do_step = span / (n_sub as f64);
        let (mut prev_c, mut prev_f) = eval_at(o0);
        for j in 1..=n_sub {
            let o = o0 + do_step * (j as f64);
            let (cur_c, cur_f) = eval_at(o);
            cut_area += 0.5 * (prev_c + cur_c) * do_step;
            fill_area += 0.5 * (prev_f + cur_f) * do_step;
            prev_c = cur_c;
            prev_f = cur_f;
        }
    }
    (cut_area, fill_area)
}

/// Evaluates a spline cut-and-fill corridor over `map` without modifying `map`.
///
/// Pure and deterministic in `f64`: identical inputs produce bit-identical heights, masks,
/// volumes and [`CorridorPreview::determinism_hash`].
///
/// # Errors
///
/// Returns [`CorridorError`] if `profile` or `spline` is invalid.
pub fn evaluate_corridor(
    map: &TerrainMap,
    spline: &Spline,
    transform: Option<&Affine3A>,
    profile: &CorridorProfile,
) -> Result<CorridorEvaluation, CorridorError> {
    let _span = tracing::info_span!(target: "regia_terrain", "terrain.corridor.evaluate").entered();
    profile.validate()?;
    let SampledAlignment {
        stations_m,
        xz,
        spline_y,
        closed,
    } = sample_horizontal_alignment_range(
        spline,
        transform,
        profile.sample_spacing_m,
        profile.source_road.as_ref().and_then(|s| s.station_range_m),
    )?;
    let (tangents, rights, curvatures) = compute_horizontal_frames(&stations_m, &xz, closed);
    let ground_y: Vec<f64> = xz.iter().map(|&[x, z]| sample_bilinear_f64(map, x, z)).collect();
    let design_y = solve_vertical_profile(&stations_m, &ground_y, &spline_y, &profile.vertical);

    let dx = f64::from(map.world_width()) / f64::from(map.width() - 1);
    let dz = f64::from(map.world_depth()) / f64::from(map.height() - 1);
    let cell_min = dx.min(dz);
    let map_diag = (f64::from(map.world_width()).powi(2) + f64::from(map.world_depth()).powi(2)).sqrt();
    let cut_bench_mult = profile
        .cut_bench
        .map_or(1.0, |b| 1.0 + b.width_m / (b.interval_m * profile.cut_slope_hv));
    let nominal_reach = (profile.max_cut_m * profile.cut_slope_hv * cut_bench_mult)
        .max(profile.max_fill_m * profile.fill_slope_hv);
    let max_search_m = (nominal_reach * 4.0).clamp(1.0, map_diag.max(1.0));

    let n_st = stations_m.len();
    let mut stations = Vec::with_capacity(n_st);
    let mut left_catch_line = Vec::with_capacity(n_st);
    let mut right_catch_line = Vec::with_capacity(n_st);
    let mut min_x = f64::INFINITY;
    let mut min_z = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_z = f64::NEG_INFINITY;

    let left_sec = profile.section_half_width(false);
    let right_sec = profile.section_half_width(true);

    for i in 0..n_st {
        let sup = profile.superelevation.map_or(0.0, |s| {
            let max_s = s.max_pct * 0.01;
            (curvatures[i] * s.factor_m).clamp(-max_s, max_s)
        });
        let (left_kind, left_run) = find_catch_point(
            map,
            profile,
            &CatchRay {
                center_xz: xz[i],
                right_xz: rights[i],
                design_y: design_y[i],
                superelevation: sup,
                cross_scale: 1.0,
                right_side: false,
                step_m: 0.5 * cell_min,
                max_search_m,
            },
        );
        let (right_kind, right_run) = find_catch_point(
            map,
            profile,
            &CatchRay {
                center_xz: xz[i],
                right_xz: rights[i],
                design_y: design_y[i],
                superelevation: sup,
                cross_scale: 1.0,
                right_side: true,
                step_m: 0.5 * cell_min,
                max_search_m,
            },
        );
        let left_off = left_sec + left_run;
        let right_off = right_sec + right_run;
        let left_hr = (0.5 * profile.catch_rounding_m).min(left_run);
        let right_hr = (0.5 * profile.catch_rounding_m).min(right_run);

        let left_xz = [
            xz[i][0] - rights[i][0] * left_off,
            xz[i][1] - rights[i][1] * left_off,
        ];
        let right_xz = [
            xz[i][0] + rights[i][0] * right_off,
            xz[i][1] + rights[i][1] * right_off,
        ];
        for p in [
            xz[i],
            left_xz,
            right_xz,
            [
                xz[i][0] - rights[i][0] * (left_off + left_hr),
                xz[i][1] - rights[i][1] * (left_off + left_hr),
            ],
            [
                xz[i][0] + rights[i][0] * (right_off + right_hr),
                xz[i][1] + rights[i][1] * (right_off + right_hr),
            ],
        ] {
            min_x = min_x.min(p[0]);
            min_z = min_z.min(p[1]);
            max_x = max_x.max(p[0]);
            max_z = max_z.max(p[1]);
        }
        left_catch_line.push(left_xz);
        right_catch_line.push(right_xz);
        stations.push(CorridorStation {
            station_m: stations_m[i],
            xz: xz[i],
            tangent: tangents[i],
            right: rights[i],
            curvature: curvatures[i],
            ground_y: ground_y[i],
            design_y: design_y[i],
            superelevation: sup,
            left_kind,
            left_catch_run_m: left_run,
            left_catch_offset_m: left_off,
            left_catch_xz: left_xz,
            right_kind,
            right_catch_run_m: right_run,
            right_catch_offset_m: right_off,
            right_catch_xz: right_xz,
        });
    }

    // Build per-segment bounding boxes for fast deterministic nearest-segment lookup.
    struct SegInfo {
        a: [f64; 2],
        ab: [f64; 2],
        ab_len2: f64,
        reach: f64,
        min_x: f64,
        min_z: f64,
        max_x: f64,
        max_z: f64,
    }
    let n_seg = n_st.saturating_sub(1);
    let mut segs = Vec::with_capacity(n_seg);
    for i in 0..n_seg {
        let a = stations[i].xz;
        let b = stations[i + 1].xz;
        let ab = [b[0] - a[0], b[1] - a[1]];
        let ab_len2 = ab[0] * ab[0] + ab[1] * ab[1];
        let r0 = (stations[i].left_catch_offset_m
            + (0.5 * profile.catch_rounding_m).min(stations[i].left_catch_run_m))
        .max(
            stations[i].right_catch_offset_m
                + (0.5 * profile.catch_rounding_m).min(stations[i].right_catch_run_m),
        );
        let r1 = (stations[i + 1].left_catch_offset_m
            + (0.5 * profile.catch_rounding_m).min(stations[i + 1].left_catch_run_m))
        .max(
            stations[i + 1].right_catch_offset_m
                + (0.5 * profile.catch_rounding_m).min(stations[i + 1].right_catch_run_m),
        );
        let reach = r0.max(r1);
        segs.push(SegInfo {
            a,
            ab,
            ab_len2,
            reach,
            min_x: a[0].min(b[0]) - reach,
            min_z: a[1].min(b[1]) - reach,
            max_x: a[0].max(b[0]) + reach,
            max_z: a[1].max(b[1]) + reach,
        });
    }

    let w = map.width();
    let h = map.height();
    let total_cells = (w as usize) * (h as usize);
    let mut cut_mask = vec![0u8; total_cells];
    let mut fill_mask = vec![0u8; total_cells];
    let mut bank_mask = vec![0u8; total_cells];
    let mut delta_grid = vec![0.0_f64; total_cells];
    let mut touched_grid = vec![false; total_cells];
    let mut deltas: Vec<(usize, f32)> = Vec::new();
    let mut clamp_map: BTreeMap<(usize, u8), (f64, u64)> = BTreeMap::new();

    let origin = map.grid_origin();
    let ww = f64::from(map.world_width());
    let wd = f64::from(map.world_depth());
    let x_min = f64::from(origin[0]) - 0.5 * ww;
    let z_min = f64::from(origin[1]) - 0.5 * wd;

    let col_lo = (((min_x - x_min) / dx).floor() as i64).clamp(0, i64::from(w - 1)) as u32;
    let col_hi = (((max_x - x_min) / dx).ceil() as i64).clamp(0, i64::from(w - 1)) as u32;
    let row_lo = (((min_z - z_min) / dz).floor() as i64).clamp(0, i64::from(h - 1)) as u32;
    let row_hi = (((max_z - z_min) / dz).ceil() as i64).clamp(0, i64::from(h - 1)) as u32;

    let mut dirty: Option<DirtyRect> = None;
    let mut cell_cut_m3 = 0.0_f64;
    let mut cell_fill_m3 = 0.0_f64;

    for row in row_lo..=row_hi {
        let z = z_min + f64::from(row) * dz;
        let wz = if row == 0 || row + 1 == h { 0.5 } else { 1.0 };
        for col in col_lo..=col_hi {
            let x = x_min + f64::from(col) * dx;
            // Nearest point on sampled centerline polyline, deterministic tie-breaking by index.
            let mut best: Option<(usize, f64, f64, [f64; 2])> = None;
            for (seg_idx, seg) in segs.iter().enumerate() {
                if x < seg.min_x || x > seg.max_x || z < seg.min_z || z > seg.max_z {
                    continue;
                }
                let ap = [x - seg.a[0], z - seg.a[1]];
                let t = if seg.ab_len2 > 1.0e-18 {
                    ((ap[0] * seg.ab[0] + ap[1] * seg.ab[1]) / seg.ab_len2).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                let q = [seg.a[0] + seg.ab[0] * t, seg.a[1] + seg.ab[1] * t];
                let ddx = x - q[0];
                let ddz = z - q[1];
                let d2 = ddx * ddx + ddz * ddz;
                if d2 > seg.reach * seg.reach {
                    continue;
                }
                let better = match best {
                    None => true,
                    Some((_, _, best_d2, _)) => d2 < best_d2,
                };
                if better {
                    best = Some((seg_idx, t, d2, q));
                }
            }
            let Some((seg_idx, t, d2, q)) = best else {
                continue;
            };
            // Reject cells strictly past the open start or end of an open spline.
            if !closed {
                if seg_idx == 0 && t <= 1.0e-12 {
                    let s0 = &stations[0];
                    let along = (x - s0.xz[0]) * s0.tangent[0] + (z - s0.xz[1]) * s0.tangent[1];
                    if along < -1.0e-9 {
                        continue;
                    }
                }
                if seg_idx + 1 == n_seg && t >= 1.0 - 1.0e-12 {
                    let sn = &stations[n_st - 1];
                    let along = (x - sn.xz[0]) * sn.tangent[0] + (z - sn.xz[1]) * sn.tangent[1];
                    if along > 1.0e-9 {
                        continue;
                    }
                }
            }
            let st0 = &stations[seg_idx];
            let st1 = &stations[seg_idx + 1];
            let rx = st0.right[0] + (st1.right[0] - st0.right[0]) * t;
            let rz = st0.right[1] + (st1.right[1] - st0.right[1]) * t;
            let rlen = (rx * rx + rz * rz).sqrt();
            let right_vec = if rlen > 1.0e-12 {
                [rx / rlen, rz / rlen]
            } else {
                st0.right
            };
            let rel = [x - q[0], z - q[1]];
            let dot_r = rel[0] * right_vec[0] + rel[1] * right_vec[1];
            // Use exact Euclidean distance with sign from `right_vec` so convex bends wrap cleanly.
            let dist = d2.sqrt();
            let offset_m = if dot_r >= 0.0 { dist } else { -dist };

            let interp_design = st0.design_y + (st1.design_y - st0.design_y) * t;
            let interp_sup = st0.superelevation + (st1.superelevation - st0.superelevation) * t;
            let right_side = offset_m >= 0.0;
            let (kind, catch_run) = if right_side {
                let kind = if t < 0.5 { st0.right_kind } else { st1.right_kind };
                let run = st0.right_catch_run_m + (st1.right_catch_run_m - st0.right_catch_run_m) * t;
                (kind, run)
            } else {
                let kind = if t < 0.5 { st0.left_kind } else { st1.left_kind };
                let run = st0.left_catch_run_m + (st1.left_catch_run_m - st0.left_catch_run_m) * t;
                (kind, run)
            };
            let h_r = (0.5 * profile.catch_rounding_m).min(catch_run);
            let sec_w = profile.section_half_width(right_side);
            let ground_at_d0 = if h_r > 1.0e-9 && offset_m.abs() > sec_w {
                let sign = if right_side { 1.0 } else { -1.0 };
                let d0 = sec_w + (catch_run - h_r).max(0.0);
                sample_bilinear_f64(
                    map,
                    q[0] + sign * right_vec[0] * d0,
                    q[1] + sign * right_vec[1] * d0,
                )
            } else {
                0.0
            };
            let cell_ground = f64::from(map.height_at_sample(i64::from(col), i64::from(row)));
            let Some(SectionEval {
                delta,
                cut_w,
                fill_w,
                bank_w,
                clamp_info,
            }) = eval_cross_section_delta(&SectionQuery {
                profile,
                design_y: interp_design,
                superelevation: interp_sup,
                cross_scale: 1.0,
                ground_y: cell_ground,
                offset_m,
                bank_kind: kind,
                catch_run_m: catch_run,
                ground_at_d0,
            })
            else {
                continue;
            };
            let idx = (row as usize) * (w as usize) + (col as usize);
            touched_grid[idx] = true;
            delta_grid[idx] = delta;

            let delta_f32 = delta as f32;
            if delta_f32 != 0.0 {
                deltas.push((idx, delta_f32));
                dirty = Some(match dirty {
                    None => DirtyRect {
                        col_start: col,
                        col_end: col + 1,
                        row_start: row,
                        row_end: row + 1,
                    },
                    Some(d) => DirtyRect {
                        col_start: d.col_start.min(col),
                        col_end: d.col_end.max(col + 1),
                        row_start: d.row_start.min(row),
                        row_end: d.row_end.max(row + 1),
                    },
                });
            }
            let wx = if col == 0 || col + 1 == w { 0.5 } else { 1.0 };
            let area = wx * wz * dx * dz;
            if delta < 0.0 {
                cell_cut_m3 += (-delta) * area;
            } else if delta > 0.0 {
                cell_fill_m3 += delta * area;
            }
            cut_mask[idx] = (cut_w * 255.0).round().clamp(0.0, 255.0) as u8;
            fill_mask[idx] = (fill_w * 255.0).round().clamp(0.0, 255.0) as u8;
            bank_mask[idx] = (bank_w * 255.0).round().clamp(0.0, 255.0) as u8;

            if let Some((ckind, excess)) = clamp_info {
                let nearest_st = if t < 0.5 { seg_idx } else { seg_idx + 1 };
                let tag = match ckind {
                    ClampKind::Cut => 0u8,
                    ClampKind::Fill => 1u8,
                };
                let entry = clamp_map.entry((nearest_st, tag)).or_insert((0.0, 0));
                if excess > entry.0 {
                    entry.0 = excess;
                }
                entry.1 += 1;
            }
        }
    }

    // Average-end-area volume table and mass-haul ordinate.
    let mut station_volumes = Vec::with_capacity(n_st);
    let mut cum_cut = 0.0_f64;
    let mut cum_fill = 0.0_f64;
    let mut prev_cut_area = 0.0_f64;
    let mut prev_fill_area = 0.0_f64;
    let mut curv_bound = 0.0_f64;
    for (i, st) in stations.iter().enumerate() {
        let (cut_a, fill_a) = integrate_station_areas(map, profile, st, cell_min);
        if i > 0 {
            let ds = st.station_m - stations[i - 1].station_m;
            cum_cut += 0.5 * (prev_cut_area + cut_a) * ds;
            cum_fill += 0.5 * (prev_fill_area + fill_a) * ds;
            let avg_k = 0.5 * (st.curvature.abs() + stations[i - 1].curvature.abs());
            let w_max = st
                .left_catch_offset_m
                .max(st.right_catch_offset_m)
                .max(stations[i - 1].left_catch_offset_m)
                .max(stations[i - 1].right_catch_offset_m);
            curv_bound +=
                0.5 * avg_k * w_max * (0.5 * (prev_cut_area + cut_a + prev_fill_area + fill_a)) * ds;
        }
        station_volumes.push(StationVolume {
            station_m: st.station_m,
            cut_area_m2: cut_a,
            fill_area_m2: fill_a,
            cumulative_cut_m3: cum_cut,
            cumulative_fill_m3: cum_fill,
            mass_haul_ordinate_m3: cum_cut - cum_fill,
        });
        prev_cut_area = cut_a;
        prev_fill_area = fill_a;
    }

    // Derived discretization bound between exact cell-sum and average-end-area.
    let h_diag = (dx * dx + dz * dz).sqrt();
    let end_bound = if closed || station_volumes.is_empty() {
        0.0
    } else {
        let a0 = station_volumes[0].cut_area_m2 + station_volumes[0].fill_area_m2;
        let an = station_volumes[n_st - 1].cut_area_m2 + station_volumes[n_st - 1].fill_area_m2;
        h_diag * (a0 + an)
    };
    let mut boundary_delta_sum = 0.0_f64;
    let w_usize = w as usize;
    for row in row_lo..=row_hi {
        for col in col_lo..=col_hi {
            let idx = (row as usize) * w_usize + (col as usize);
            if !touched_grid[idx] {
                continue;
            }
            let on_edge = col == 0
                || col + 1 == w
                || row == 0
                || row + 1 == h
                || !touched_grid[idx - 1]
                || !touched_grid[idx + 1]
                || !touched_grid[idx - w_usize]
                || !touched_grid[idx + w_usize];
            if on_edge {
                boundary_delta_sum += delta_grid[idx].abs();
            }
        }
    }
    let total_len = stations.last().map_or(0.0, |s| s.station_m);
    let m_slope = (1.0 / profile.cut_slope_hv).max(1.0 / profile.fill_slope_hv) + 1.0;
    let discretization_bound_m3 = end_bound
        + 0.5 * dx * dz * boundary_delta_sum
        + curv_bound
        + 0.25 * h_diag * h_diag * total_len * m_slope;

    let volumes = CorridorVolumes {
        cell_cut_m3,
        cell_fill_m3,
        cell_net_m3: cell_cut_m3 - cell_fill_m3,
        aea_cut_m3: cum_cut,
        aea_fill_m3: cum_fill,
        aea_net_m3: cum_cut - cum_fill,
        discretization_bound_m3,
        stations: station_volumes,
    };

    let clamped_stations: Vec<ClampedStation> = clamp_map
        .into_iter()
        .map(|((st_idx, tag), (max_excess_m, cell_count))| ClampedStation {
            station_m: stations[st_idx].station_m,
            kind: if tag == 0 { ClampKind::Cut } else { ClampKind::Fill },
            max_excess_m,
            cell_count,
        })
        .collect();

    let masks = CorridorMasks {
        width: w,
        height: h,
        cut_mask,
        fill_mask,
        bank_mask,
    };

    let determinism_hash = compute_determinism_hash(&deltas, &masks, &volumes, &clamped_stations);
    let bounds = if min_x.is_finite() {
        [min_x, min_z, max_x, max_z]
    } else {
        [0.0; 4]
    };

    let branch_previews = vec![CorridorBranchPreview {
        centerline: stations.iter().map(|s| s.xz).collect(),
        left_catch_line: left_catch_line.clone(),
        right_catch_line: right_catch_line.clone(),
    }];
    let preview = CorridorPreview {
        length_m: total_len,
        stations,
        left_catch_line,
        right_catch_line,
        footprint_bounds_xz: bounds,
        modified_cells: deltas.len() as u64,
        dirty_rect: dirty.map(|d| [d.col_start, d.row_start, d.col_end, d.row_end]),
        clamped_stations,
        volumes,
        determinism_hash,
        junctions: Vec::new(),
        branch_previews,
    };

    Ok(CorridorEvaluation {
        deltas,
        masks,
        preview,
    })
}

fn compute_determinism_hash(
    deltas: &[(usize, f32)],
    masks: &CorridorMasks,
    volumes: &CorridorVolumes,
    clamped: &[ClampedStation],
) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(&(deltas.len() as u64).to_le_bytes());
    for &(idx, d) in deltas {
        hasher.update(&(idx as u64).to_le_bytes());
        hasher.update(&d.to_bits().to_le_bytes());
    }
    hasher.update(&masks.width.to_le_bytes());
    hasher.update(&masks.height.to_le_bytes());
    hasher.update(&masks.cut_mask);
    hasher.update(&masks.fill_mask);
    hasher.update(&masks.bank_mask);
    for v in [
        volumes.cell_cut_m3,
        volumes.cell_fill_m3,
        volumes.aea_cut_m3,
        volumes.aea_fill_m3,
        volumes.discretization_bound_m3,
    ] {
        hasher.update(&v.to_bits().to_le_bytes());
    }
    hasher.update(&(clamped.len() as u64).to_le_bytes());
    for c in clamped {
        hasher.update(&c.station_m.to_bits().to_le_bytes());
        hasher.update(&[u8::from(c.kind == ClampKind::Fill)]);
        hasher.update(&c.max_excess_m.to_bits().to_le_bytes());
        hasher.update(&c.cell_count.to_le_bytes());
    }
    hasher.finalize().to_hex().to_string()
}

/// Applies an already-evaluated [`CorridorEvaluation`] onto `terrain_entity` as one
/// non-destructive, undoable [`EditLayerBlend::Add`] edit layer.
fn commit_corridor_evaluation(
    world: &mut World,
    terrain_entity: Entity,
    evaluation: CorridorEvaluation,
    options: &CorridorApplyOptions,
) -> Result<CorridorApplyOutcome, CorridorError> {
    let before = world.get::<TerrainEditLayers>(terrain_entity).cloned();
    let mut stack = match &before {
        Some(existing) => existing.clone(),
        None => {
            let terrain = world.get::<Terrain>(terrain_entity).ok_or_else(|| {
                CorridorError::EditLayer(EditLayerError::NoTerrain(terrain_entity.to_bits()))
            })?;
            TerrainEditLayers::new(&terrain.map)
        }
    };
    let layer_id = stack.create(&options.layer_name, EditLayerBlend::Add)?;
    stack.set_add_deltas(layer_id, &evaluation.deltas)?;
    if let Some(channel) = options.bank_material_layer {
        let mut weights = [0.0_f32; MAX_LAYERS];
        for (idx, &b) in evaluation.masks.bank_mask.iter().enumerate() {
            if b == 0 {
                continue;
            }
            let w = f32::from(b) / 255.0;
            weights.fill(0.0);
            weights[channel] = w;
            stack.paint_weights(Some(layer_id), idx, &weights)?;
        }
    }
    let recomputed_samples = install_stack(world, terrain_entity, before.as_ref(), Some(stack.clone()))?;
    world
        .get_resource_or_insert_with::<TerrainEditLayerLog>(TerrainEditLayerLog::default)
        .push(EditLayerLogEntry::Stack {
            entity: terrain_entity,
            before: before.map(Box::new),
            after: Box::new(stack),
            label: format!("Apply corridor {}", options.layer_name),
        });
    if let Some(mut masks_comp) = world.get_mut::<TerrainCorridorMasks>(terrain_entity) {
        masks_comp
            .layers
            .insert(options.layer_name.clone(), evaluation.masks.clone());
    } else {
        let mut masks_comp = TerrainCorridorMasks::default();
        masks_comp
            .layers
            .insert(options.layer_name.clone(), evaluation.masks.clone());
        world.entity_mut(terrain_entity).insert(masks_comp);
    }
    Ok(CorridorApplyOutcome {
        layer_id,
        layer_name: options.layer_name.clone(),
        recomputed_samples,
        evaluation,
    })
}

/// Evaluates and applies a spline cut-and-fill corridor onto `terrain_entity` as a new
/// non-destructive, undoable [`EditLayerBlend::Add`] edit layer, storing cut/fill/bank masks in
/// [`TerrainCorridorMasks`] and optionally painting `bank_material_layer` weights.
///
/// # Errors
///
/// Returns [`CorridorError`] if the entity has no [`Terrain`], the profile/spline is invalid, or
/// the edit-layer stack refuses the write.
pub fn apply_corridor_to_world(
    world: &mut World,
    terrain_entity: Entity,
    spline: &Spline,
    transform: Option<&Affine3A>,
    profile: &CorridorProfile,
    options: &CorridorApplyOptions,
) -> Result<CorridorApplyOutcome, CorridorError> {
    let _span = tracing::info_span!(target: "regia_terrain", "terrain.corridor.apply").entered();
    if let Some(ch) = options.bank_material_layer
        && ch >= MAX_LAYERS
    {
        return Err(CorridorError::EditLayer(EditLayerError::BadWeight));
    }
    reconcile_world_base(world, terrain_entity)?;
    let evaluation = {
        let terrain = world
            .get::<Terrain>(terrain_entity)
            .ok_or_else(|| CorridorError::EditLayer(EditLayerError::NoTerrain(terrain_entity.to_bits())))?;
        evaluate_corridor(&terrain.map, spline, transform, profile)?
    };
    commit_corridor_evaluation(world, terrain_entity, evaluation, options)
}

/// Evaluates a corridor on a world's terrain entity without modifying the terrain.
///
/// # Errors
///
/// Returns [`CorridorError`] if the entity has no [`Terrain`] or the profile/spline is invalid.
pub fn preview_corridor_in_world(
    world: &World,
    terrain_entity: Entity,
    spline: &Spline,
    transform: Option<&Affine3A>,
    profile: &CorridorProfile,
) -> Result<CorridorEvaluation, CorridorError> {
    let terrain = world
        .get::<Terrain>(terrain_entity)
        .ok_or_else(|| CorridorError::EditLayer(EditLayerError::NoTerrain(terrain_entity.to_bits())))?;
    evaluate_corridor(&terrain.map, spline, transform, profile)
}

// ---------------------------------------------------------------------------
// Multi-branch corridor network evaluation & smooth junction blending (ADR-16096)
// ---------------------------------------------------------------------------

/// Smooth cubic Hermite falloff from `1.0` at `t = 0` to `0.0` at `t = 1`.
#[inline]
fn smoothstep_down_c1(t: f64) -> f64 {
    let u = t.clamp(0.0, 1.0);
    1.0 - u * u * (3.0 - 2.0 * u)
}

/// Smooth quintic Hermite falloff from `1.0` at `t = 0` to `0.0` at `t = 1` (zero first and second
/// derivatives at both endpoints).
#[inline]
fn smoothstep_down_c2(t: f64) -> f64 {
    let u = t.clamp(0.0, 1.0);
    1.0 - u * u * u * (10.0 - 15.0 * u + 6.0 * u * u)
}

/// Proper 2D segment intersection in XZ (`p0..p1` with `q0..q1`), returning `(t, u)` in `0..=1`.
fn cross_xz_f64(p0: [f64; 2], p1: [f64; 2], q0: [f64; 2], q1: [f64; 2]) -> Option<(f64, f64)> {
    let r = [p1[0] - p0[0], p1[1] - p0[1]];
    let s = [q1[0] - q0[0], q1[1] - q0[1]];
    let denom = r[0] * s[1] - r[1] * s[0];
    if denom.abs() <= 1.0e-12 {
        return None;
    }
    let qp = [q0[0] - p0[0], q0[1] - p0[1]];
    let t = (qp[0] * s[1] - qp[1] * s[0]) / denom;
    let u = (qp[0] * r[1] - qp[1] * r[0]) / denom;
    let eps = 1.0e-9;
    if (-eps..=1.0 + eps).contains(&t) && (-eps..=1.0 + eps).contains(&u) {
        Some((t.clamp(0.0, 1.0), u.clamp(0.0, 1.0)))
    } else {
        None
    }
}

/// Closest point on an XZ polyline `(stations_m, xz)` to `pt`, returning `(dist, along_m, near_xz)`.
fn closest_on_polyline_xz(stations_m: &[f64], xz: &[[f64; 2]], pt: [f64; 2]) -> (f64, f64, [f64; 2]) {
    let mut best_d2 = f64::INFINITY;
    let mut best_s = 0.0_f64;
    let mut best_q = xz.first().copied().unwrap_or([0.0, 0.0]);
    for i in 0..xz.len().saturating_sub(1) {
        let a = xz[i];
        let b = xz[i + 1];
        let ab = [b[0] - a[0], b[1] - a[1]];
        let l2 = ab[0] * ab[0] + ab[1] * ab[1];
        let t = if l2 > 1.0e-18 {
            (((pt[0] - a[0]) * ab[0] + (pt[1] - a[1]) * ab[1]) / l2).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let q = [a[0] + ab[0] * t, a[1] + ab[1] * t];
        let dx = pt[0] - q[0];
        let dz = pt[1] - q[1];
        let d2 = dx * dx + dz * dz;
        if d2 < best_d2 {
            best_d2 = d2;
            best_s = stations_m[i] + (stations_m[i + 1] - stations_m[i]) * t;
            best_q = q;
        }
    }
    (best_d2.sqrt(), best_s, best_q)
}

/// Linearly interpolates a per-station scalar at horizontal station `s`.
fn interp_at_station(stations_m: &[f64], values: &[f64], s: f64) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    if s <= stations_m[0] || stations_m.len() == 1 {
        return values[0];
    }
    let last = stations_m.len() - 1;
    if s >= stations_m[last] {
        return values[last];
    }
    let idx = stations_m.partition_point(|&v| v < s).saturating_sub(1);
    let s0 = stations_m[idx];
    let s1 = stations_m[idx + 1];
    let t = if s1 > s0 {
        ((s - s0) / (s1 - s0)).clamp(0.0, 1.0)
    } else {
        0.0
    };
    values[idx] + (values[idx + 1] - values[idx]) * t
}

/// Linearly interpolates and normalizes a unit XZ tangent vector at horizontal station `s`.
fn interp_tangent_at_station(stations_m: &[f64], tangents: &[[f64; 2]], s: f64) -> [f64; 2] {
    if tangents.is_empty() {
        return [1.0, 0.0];
    }
    if s <= stations_m[0] || stations_m.len() == 1 {
        return tangents[0];
    }
    let last = stations_m.len() - 1;
    if s >= stations_m[last] {
        return tangents[last];
    }
    let idx = stations_m.partition_point(|&v| v < s).saturating_sub(1);
    let s0 = stations_m[idx];
    let s1 = stations_m[idx + 1];
    let t = if s1 > s0 {
        ((s - s0) / (s1 - s0)).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let tx = tangents[idx][0] + (tangents[idx + 1][0] - tangents[idx][0]) * t;
    let tz = tangents[idx][1] + (tangents[idx + 1][1] - tangents[idx][1]) * t;
    let len = (tx * tx + tz * tz).sqrt();
    if len > 1.0e-12 {
        [tx / len, tz / len]
    } else {
        tangents[idx]
    }
}

struct PreparedBranch<'a> {
    profile: &'a CorridorProfile,
    junction_margin_m: f64,
    stations_m: Vec<f64>,
    xz: Vec<[f64; 2]>,
    spline_y: Vec<f64>,
    closed: bool,
    tangents: Vec<[f64; 2]>,
    rights: Vec<[f64; 2]>,
    curvatures: Vec<f64>,
    ground_y: Vec<f64>,
    design_y: Vec<f64>,
    washout: Vec<f64>,
    start_in_junction: bool,
    end_in_junction: bool,
}

impl PreparedBranch<'_> {
    fn sec_half_max(&self) -> f64 {
        self.profile
            .section_half_width(false)
            .max(self.profile.section_half_width(true))
    }

    fn total_section_width(&self) -> f64 {
        self.profile.section_half_width(false) + self.profile.section_half_width(true)
    }

    fn recompute_frames_and_vertical(&mut self, map: &TerrainMap) {
        let (tangents, rights, curvatures) =
            compute_horizontal_frames(&self.stations_m, &self.xz, self.closed);
        self.ground_y = self
            .xz
            .iter()
            .map(|&[x, z]| sample_bilinear_f64(map, x, z))
            .collect();
        self.design_y = solve_vertical_profile(
            &self.stations_m,
            &self.ground_y,
            &self.spline_y,
            &self.profile.vertical,
        );
        self.tangents = tangents;
        self.rights = rights;
        self.curvatures = curvatures;
        self.washout = vec![1.0_f64; self.stations_m.len()];
    }
}

#[derive(Clone, Copy, Debug)]
struct BranchMeet {
    a: usize,
    b: usize,
    along_a: f64,
    along_b: f64,
    center_xz: [f64; 2],
    gap: f64,
    /// When `Some(false)`, branch `a`'s start end met `b`; when `Some(true)`, branch `a`'s finish end met `b`.
    t_end_of_a: Option<bool>,
}

fn detect_branch_meets(prepared: &[PreparedBranch<'_>]) -> Vec<BranchMeet> {
    let mut meets = Vec::new();
    // 1. XZ crossings between ordered branch pairs a < b.
    for a in 0..prepared.len() {
        for b in (a + 1)..prepared.len() {
            let xa = &prepared[a].xz;
            let xb = &prepared[b].xz;
            for i in 0..xa.len().saturating_sub(1) {
                let p0 = xa[i];
                let p1 = xa[i + 1];
                let ax_min = p0[0].min(p1[0]);
                let ax_max = p0[0].max(p1[0]);
                let az_min = p0[1].min(p1[1]);
                let az_max = p0[1].max(p1[1]);
                for j in 0..xb.len().saturating_sub(1) {
                    let q0 = xb[j];
                    let q1 = xb[j + 1];
                    if ax_max < q0[0].min(q1[0])
                        || q0[0].max(q1[0]) < ax_min
                        || az_max < q0[1].min(q1[1])
                        || q0[1].max(q1[1]) < az_min
                    {
                        continue;
                    }
                    if let Some((t, u)) = cross_xz_f64(p0, p1, q0, q1) {
                        let along_a = prepared[a].stations_m[i]
                            + (prepared[a].stations_m[i + 1] - prepared[a].stations_m[i]) * t;
                        let along_b = prepared[b].stations_m[j]
                            + (prepared[b].stations_m[j + 1] - prepared[b].stations_m[j]) * u;
                        let center_xz = [p0[0] + (p1[0] - p0[0]) * t, p0[1] + (p1[1] - p0[1]) * t];
                        meets.push(BranchMeet {
                            a,
                            b,
                            along_a,
                            along_b,
                            center_xz,
                            gap: 0.0,
                            t_end_of_a: None,
                        });
                    }
                }
            }
        }
    }
    // 2. Open-endpoint T-junction meets and endpoint-to-endpoint meets.
    const SNAP_SLACK_M: f64 = 0.5;
    for a in 0..prepared.len() {
        if prepared[a].closed || prepared[a].xz.len() < 2 {
            continue;
        }
        let n_a = prepared[a].xz.len();
        for (end_idx, is_finish) in [(0usize, false), (n_a - 1, true)] {
            let end_xz = prepared[a].xz[end_idx];
            let along_a = prepared[a].stations_m[end_idx];
            for b in 0..prepared.len() {
                if a == b || prepared[b].xz.len() < 2 {
                    continue;
                }
                let (dist, along_b, near_xz) =
                    closest_on_polyline_xz(&prepared[b].stations_m, &prepared[b].xz, end_xz);
                let mut reach = prepared[b].sec_half_max() + prepared[a].junction_margin_m + SNAP_SLACK_M;
                let b_len = *prepared[b].stations_m.last().unwrap_or(&0.0);
                if !prepared[b].closed
                    && (along_b <= prepared[a].sec_half_max()
                        || (b_len - along_b) <= prepared[a].sec_half_max())
                {
                    reach = reach.max(
                        prepared[a].sec_half_max()
                            + prepared[b].sec_half_max()
                            + prepared[a].junction_margin_m.max(prepared[b].junction_margin_m)
                            + SNAP_SLACK_M,
                    );
                }
                if dist > reach {
                    continue;
                }
                let crossing_near = meets.iter().any(|m| {
                    let same_pair = (m.a == a && m.b == b) || (m.a == b && m.b == a);
                    if !same_pair {
                        return false;
                    }
                    let existing_a = if m.a == a { m.along_a } else { m.along_b };
                    (existing_a - along_a).abs() <= reach
                });
                if !crossing_near {
                    meets.push(BranchMeet {
                        a,
                        b,
                        along_a,
                        along_b,
                        center_xz: near_xz,
                        gap: dist,
                        t_end_of_a: Some(is_finish),
                    });
                }
            }
        }
    }
    meets
}

/// Extends any T-end branch whose open end stopped short of the met road centerline so the
/// centerlines physically join without an open notch.
fn extend_t_ends(map: &TerrainMap, prepared: &mut [PreparedBranch<'_>], meets: &mut [BranchMeet]) {
    for br in 0..prepared.len() {
        for is_finish in [false, true] {
            let best_meet = meets
                .iter()
                .enumerate()
                .filter(|(_, m)| m.a == br && m.t_end_of_a == Some(is_finish) && m.gap > 1.0e-4)
                .min_by(|(_, x), (_, y)| x.gap.total_cmp(&y.gap))
                .map(|(idx, m)| (idx, m.center_xz, m.b, m.along_b));
            let Some((_, target_xz, other_b, other_along)) = best_meet else {
                continue;
            };
            let end_idx = if is_finish { prepared[br].xz.len() - 1 } else { 0 };
            let end_xz = prepared[br].xz[end_idx];
            let dx = target_xz[0] - end_xz[0];
            let dz = target_xz[1] - end_xz[1];
            let ext_len = (dx * dx + dz * dz).sqrt();
            if ext_len <= 1.0e-4 {
                continue;
            }
            let target_y = interp_at_station(
                &prepared[other_b].stations_m,
                &prepared[other_b].spline_y,
                other_along,
            );
            let end_y = prepared[br].spline_y[end_idx];
            let spacing = prepared[br].profile.sample_spacing_m;
            let steps = ((ext_len / spacing).ceil() as usize).clamp(1, 256);
            if is_finish {
                let base_s = *prepared[br].stations_m.last().unwrap_or(&0.0);
                for k in 1..=steps {
                    let frac = (k as f64) / (steps as f64);
                    prepared[br].stations_m.push(base_s + ext_len * frac);
                    prepared[br]
                        .xz
                        .push([end_xz[0] + dx * frac, end_xz[1] + dz * frac]);
                    prepared[br].spline_y.push(end_y + (target_y - end_y) * frac);
                }
                let new_len = *prepared[br].stations_m.last().unwrap_or(&0.0);
                for m in meets.iter_mut() {
                    if m.a == br && m.t_end_of_a == Some(true) {
                        m.along_a = new_len;
                        m.gap = 0.0;
                    }
                }
            } else {
                let mut new_s = Vec::with_capacity(steps + prepared[br].stations_m.len());
                let mut new_xz = Vec::with_capacity(steps + prepared[br].xz.len());
                let mut new_y = Vec::with_capacity(steps + prepared[br].spline_y.len());
                for k in 0..steps {
                    let frac = (k as f64) / (steps as f64);
                    new_s.push(ext_len * frac);
                    new_xz.push([target_xz[0] - dx * frac, target_xz[1] - dz * frac]);
                    new_y.push(target_y + (end_y - target_y) * frac);
                }
                for (&s, (&xz, &y)) in prepared[br]
                    .stations_m
                    .iter()
                    .zip(prepared[br].xz.iter().zip(&prepared[br].spline_y))
                {
                    new_s.push(s + ext_len);
                    new_xz.push(xz);
                    new_y.push(y);
                }
                prepared[br].stations_m = new_s;
                prepared[br].xz = new_xz;
                prepared[br].spline_y = new_y;
                for m in meets.iter_mut() {
                    if m.a == br {
                        if m.t_end_of_a == Some(false) {
                            m.along_a = 0.0;
                            m.gap = 0.0;
                        } else {
                            m.along_a += ext_len;
                        }
                    } else if m.b == br {
                        m.along_b += ext_len;
                    }
                }
            }
            prepared[br].recompute_frames_and_vertical(map);
        }
    }
}

struct JunctionCluster {
    center_xz: [f64; 2],
    elevation_y: f64,
    core_radius_m: f64,
    blend_radius_m: f64,
    max_design_slope: f64,
    branch_indices: Vec<usize>,
    /// Per participating branch: `(branch_idx, meet_station_m, core_half_len_m, l_trans_m)`.
    branch_terms: Vec<(usize, f64, f64, f64)>,
}

fn build_junction_clusters(
    prepared: &mut [PreparedBranch<'_>],
    meets: &[BranchMeet],
    cell_min: f64,
) -> Vec<JunctionCluster> {
    if meets.is_empty() {
        return Vec::new();
    }
    let mut parent: Vec<usize> = (0..meets.len()).collect();
    fn uf_find(p: &mut [usize], mut i: usize) -> usize {
        while p[i] != i {
            p[i] = p[p[i]];
            i = p[i];
        }
        i
    }
    let meet_reach = |m: &BranchMeet| -> f64 {
        prepared[m.a].sec_half_max()
            + prepared[m.b].sec_half_max()
            + prepared[m.a]
                .junction_margin_m
                .max(prepared[m.b].junction_margin_m)
    };
    let meet_cut = |m: &BranchMeet, r: usize| -> f64 {
        let other = if m.a == r { m.b } else { m.a };
        prepared[other].sec_half_max() + prepared[r].junction_margin_m
    };
    let along_on = |m: &BranchMeet, r: usize| -> f64 { if m.a == r { m.along_a } else { m.along_b } };
    for i in 0..meets.len() {
        for j in (i + 1)..meets.len() {
            let dx = meets[i].center_xz[0] - meets[j].center_xz[0];
            let dz = meets[i].center_xz[1] - meets[j].center_xz[1];
            let d = (dx * dx + dz * dz).sqrt();
            let touches = [meets[i].a, meets[i].b].into_iter().any(|r| {
                (r == meets[j].a || r == meets[j].b)
                    && (along_on(&meets[i], r) - along_on(&meets[j], r)).abs()
                        <= meet_cut(&meets[i], r) + meet_cut(&meets[j], r)
            });
            if d <= meet_reach(&meets[i]).max(meet_reach(&meets[j])) || touches {
                let ra = uf_find(&mut parent, i);
                let rb = uf_find(&mut parent, j);
                parent[ra.max(rb)] = ra.min(rb);
            }
        }
    }
    let mut groups: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for i in 0..meets.len() {
        let root = uf_find(&mut parent, i);
        groups.entry(root).or_default().push(i);
    }

    let mut clusters = Vec::with_capacity(groups.len());
    for group in groups.into_values() {
        let mut cx = 0.0_f64;
        let mut cz = 0.0_f64;
        let mut branch_stations: BTreeMap<usize, Vec<f64>> = BTreeMap::new();
        for &mi in &group {
            let m = &meets[mi];
            cx += m.center_xz[0];
            cz += m.center_xz[1];
            branch_stations.entry(m.a).or_default().push(m.along_a);
            branch_stations.entry(m.b).or_default().push(m.along_b);
        }
        let inv_n = 1.0 / (group.len() as f64);
        let center_xz = [cx * inv_n, cz * inv_n];
        let mut spread = 0.0_f64;
        for &mi in &group {
            let dx = meets[mi].center_xz[0] - center_xz[0];
            let dz = meets[mi].center_xz[1] - center_xz[1];
            spread = spread.max((dx * dx + dz * dz).sqrt());
        }

        // Common elevation y_J: section-width-weighted average of participating branches.
        let mut w_sum = 0.0_f64;
        let mut wy_sum = 0.0_f64;
        let mut branch_meet_s: Vec<(usize, f64, f64, [f64; 2])> = Vec::with_capacity(branch_stations.len());
        for (&br, list) in &branch_stations {
            let avg_s = list.iter().copied().sum::<f64>() / (list.len() as f64);
            let y0 = interp_at_station(&prepared[br].stations_m, &prepared[br].design_y, avg_s);
            let tan = interp_tangent_at_station(&prepared[br].stations_m, &prepared[br].tangents, avg_s);
            let wb = prepared[br].total_section_width().max(1.0);
            w_sum += wb;
            wy_sum += wb * y0;
            branch_meet_s.push((br, avg_s, y0, tan));
        }
        let elevation_y = if w_sum > 0.0 { wy_sum / w_sum } else { 0.0 };

        let mut max_core = 0.0_f64;
        let mut max_blend = 0.0_f64;
        let mut min_free_end_dist = f64::INFINITY;
        let mut max_design_slope = 0.0_f64;
        let mut branch_terms = Vec::with_capacity(branch_meet_s.len());
        for &(br, avg_s, y0, tan_b) in &branch_meet_s {
            let wb_half = prepared[br].sec_half_max();
            let mut oblique_max = wb_half;
            for &(other, _, _, tan_o) in &branch_meet_s {
                if other == br {
                    continue;
                }
                let wo_half = prepared[other].sec_half_max();
                let cos_t = (tan_b[0] * tan_o[0] + tan_b[1] * tan_o[1]).abs().min(1.0);
                let sin_t = (1.0 - cos_t * cos_t).max(0.0).sqrt().max(0.25);
                let ob = (wo_half + wb_half * cos_t) / sin_t;
                oblique_max = oblique_max.max(ob);
            }
            let core_half = oblique_max + prepared[br].junction_margin_m + spread;
            let g_max = (prepared[br].profile.vertical.max_grade_pct * 0.01).max(1.0e-4);
            let l_trans = (2.0 * core_half)
                .max((elevation_y - y0).abs() / g_max)
                .max(4.0 * cell_min);
            let ditch_slope = prepared[br]
                .profile
                .ditch
                .map_or(0.0, |d| d.depth_m / (0.5 * d.width_m).max(1.0e-6));
            let bed_cross_slope = prepared[br].profile.cross_fall_pct.abs() * 0.01
                + prepared[br]
                    .profile
                    .superelevation
                    .map_or(0.0, |s| s.max_pct * 0.01);
            let br_slope = g_max
                .max(1.0 / prepared[br].profile.cut_slope_hv)
                .max(1.0 / prepared[br].profile.fill_slope_hv)
                .max(ditch_slope)
                .max(bed_cross_slope);
            max_design_slope = max_design_slope.max(br_slope);
            max_core = max_core.max(core_half);
            max_blend = max_blend.max(core_half + l_trans);
            // Mark endpoints participating in this junction so oblique T-ends fade smoothly;
            // keep unrelated free open endpoints out of the junction step scan radius.
            let br_len = *prepared[br].stations_m.last().unwrap_or(&0.0);
            if avg_s <= core_half + 1.0e-4 {
                prepared[br].start_in_junction = true;
            } else if !prepared[br].closed
                && let Some(&p0) = prepared[br].xz.first()
            {
                let d0 = ((p0[0] - center_xz[0]).powi(2) + (p0[1] - center_xz[1]).powi(2)).sqrt();
                min_free_end_dist = min_free_end_dist.min(d0);
            }
            if (br_len - avg_s) <= core_half + 1.0e-4 {
                prepared[br].end_in_junction = true;
            } else if !prepared[br].closed
                && let Some(&pn) = prepared[br].xz.last()
            {
                let dn = ((pn[0] - center_xz[0]).powi(2) + (pn[1] - center_xz[1]).powi(2)).sqrt();
                min_free_end_dist = min_free_end_dist.min(dn);
            }
            branch_terms.push((br, avg_s, core_half, l_trans));
        }

        let scan_radius = if min_free_end_dist.is_finite() {
            max_blend
                .min((min_free_end_dist - 2.0 * cell_min).max(0.0))
                .max(max_core)
        } else {
            max_blend
        };
        let branch_indices: Vec<usize> = branch_meet_s.iter().map(|&(br, _, _, _)| br).collect();
        clusters.push(JunctionCluster {
            center_xz,
            elevation_y,
            core_radius_m: max_core,
            blend_radius_m: scan_radius,
            max_design_slope,
            branch_indices,
            branch_terms,
        });
    }

    // Apply junction elevation table + crown/superelevation/ditch wash-out to each branch.
    for (br_idx, br) in prepared.iter_mut().enumerate() {
        let total_len = *br.stations_m.last().unwrap_or(&0.0);
        for i in 0..br.stations_m.len() {
            let s = br.stations_m[i];
            let mut beta_sum = 0.0_f64;
            let mut weighted_y = 0.0_f64;
            for cl in &clusters {
                for &(b, meet_s, core_half, l_trans) in &cl.branch_terms {
                    if b != br_idx {
                        continue;
                    }
                    let mut ds = (s - meet_s).abs();
                    if br.closed && total_len > 1.0e-6 {
                        ds = ds.min((total_len - ds).abs());
                    }
                    let beta = if ds <= core_half {
                        1.0
                    } else if ds < core_half + l_trans && l_trans > 1.0e-9 {
                        smoothstep_down_c2((ds - core_half) / l_trans)
                    } else {
                        0.0
                    };
                    if beta > 0.0 {
                        beta_sum += beta;
                        weighted_y += beta * cl.elevation_y;
                    }
                }
            }
            if beta_sum > 0.0 {
                let b_clamped = beta_sum.min(1.0);
                let target_y = weighted_y / beta_sum;
                br.design_y[i] = (1.0 - b_clamped) * br.design_y[i] + b_clamped * target_y;
                br.washout[i] = 1.0 - b_clamped;
            }
        }
    }

    clusters
}

/// Evaluates a network of one or more cut-and-fill corridor branches over `map` without modifying
/// `map`, smoothly blending every crossing and T-junction without vertical steps
/// (`docs/specs/82-terrain-editing.md` § 16.7, ADR-16096).
///
/// When `branches.len() == 1`, delegates directly to [`evaluate_corridor`] for bit-identical
/// single-corridor behavior.
///
/// # Errors
///
/// Returns [`CorridorError`] if `branches` is empty or any branch's spline, profile or margin is
/// invalid.
pub fn evaluate_corridor_network(
    map: &TerrainMap,
    branches: &[CorridorBranch<'_>],
) -> Result<CorridorEvaluation, CorridorError> {
    let _span = tracing::info_span!(target: "regia_terrain", "terrain.corridor.evaluate_network").entered();
    if branches.is_empty() {
        return Err(CorridorError::InvalidSpline(
            "at least one corridor branch is required".into(),
        ));
    }
    if branches.len() == 1 {
        let b = &branches[0];
        check_range("junction_margin_m", b.junction_margin_m, 0.0, 1000.0)?;
        return evaluate_corridor(map, b.spline, b.transform, b.profile);
    }

    let dx = f64::from(map.world_width()) / f64::from(map.width() - 1);
    let dz = f64::from(map.world_depth()) / f64::from(map.height() - 1);
    let cell_min = dx.min(dz);
    let map_diag = (f64::from(map.world_width()).powi(2) + f64::from(map.world_depth()).powi(2)).sqrt();

    // 1. Sample each branch horizontally and solve its initial vertical profile.
    let mut prepared: Vec<PreparedBranch<'_>> = Vec::with_capacity(branches.len());
    for b in branches {
        b.profile.validate()?;
        check_range("junction_margin_m", b.junction_margin_m, 0.0, 1000.0)?;
        let SampledAlignment {
            stations_m,
            xz,
            spline_y,
            closed,
        } = sample_horizontal_alignment_range(
            b.spline,
            b.transform,
            b.profile.sample_spacing_m,
            b.profile.source_road.as_ref().and_then(|s| s.station_range_m),
        )?;
        let mut pb = PreparedBranch {
            profile: b.profile,
            junction_margin_m: b.junction_margin_m,
            stations_m,
            xz,
            spline_y,
            closed,
            tangents: Vec::new(),
            rights: Vec::new(),
            curvatures: Vec::new(),
            ground_y: Vec::new(),
            design_y: Vec::new(),
            washout: Vec::new(),
            start_in_junction: false,
            end_in_junction: false,
        };
        pb.recompute_frames_and_vertical(map);
        prepared.push(pb);
    }

    // 2. Detect crossings & T-ends, extend T-end gaps, cluster junctions, and tie elevations +
    //    cross-section wash-out across junction tables.
    let mut meets = detect_branch_meets(&prepared);
    extend_t_ends(map, &mut prepared, &mut meets);
    let clusters = build_junction_clusters(&mut prepared, &meets, cell_min);

    // 3. Build per-branch stations, catch lines, and segment AABBs after junction tie-in.
    struct BranchSeg {
        a: [f64; 2],
        ab: [f64; 2],
        ab_len2: f64,
        reach: f64,
        min_x: f64,
        min_z: f64,
        max_x: f64,
        max_z: f64,
    }
    struct BuiltBranch<'a> {
        profile: &'a CorridorProfile,
        closed: bool,
        start_in_junction: bool,
        end_in_junction: bool,
        stations: Vec<CorridorStation>,
        washout: Vec<f64>,
        left_catch_line: Vec<[f64; 2]>,
        right_catch_line: Vec<[f64; 2]>,
        segs: Vec<BranchSeg>,
        bounds: [f64; 4],
    }

    let mut built: Vec<BuiltBranch<'_>> = Vec::with_capacity(prepared.len());
    let mut global_min_x = f64::INFINITY;
    let mut global_min_z = f64::INFINITY;
    let mut global_max_x = f64::NEG_INFINITY;
    let mut global_max_z = f64::NEG_INFINITY;

    for pb in &prepared {
        let profile = pb.profile;
        let cut_bench_mult = profile
            .cut_bench
            .map_or(1.0, |b| 1.0 + b.width_m / (b.interval_m * profile.cut_slope_hv));
        let nominal_reach = (profile.max_cut_m * profile.cut_slope_hv * cut_bench_mult)
            .max(profile.max_fill_m * profile.fill_slope_hv);
        let max_search_m = (nominal_reach * 4.0).clamp(1.0, map_diag.max(1.0));
        let left_sec = profile.section_half_width(false);
        let right_sec = profile.section_half_width(true);

        let n_st = pb.stations_m.len();
        let mut stations = Vec::with_capacity(n_st);
        let mut left_catch_line = Vec::with_capacity(n_st);
        let mut right_catch_line = Vec::with_capacity(n_st);
        let mut min_x = f64::INFINITY;
        let mut min_z = f64::INFINITY;
        let mut max_x = f64::NEG_INFINITY;
        let mut max_z = f64::NEG_INFINITY;

        for i in 0..n_st {
            let sup = profile.superelevation.map_or(0.0, |s| {
                let max_s = s.max_pct * 0.01;
                (pb.curvatures[i] * s.factor_m).clamp(-max_s, max_s)
            });
            let (left_kind, left_run) = find_catch_point(
                map,
                profile,
                &CatchRay {
                    center_xz: pb.xz[i],
                    right_xz: pb.rights[i],
                    design_y: pb.design_y[i],
                    superelevation: sup,
                    cross_scale: pb.washout[i],
                    right_side: false,
                    step_m: 0.5 * cell_min,
                    max_search_m,
                },
            );
            let (right_kind, right_run) = find_catch_point(
                map,
                profile,
                &CatchRay {
                    center_xz: pb.xz[i],
                    right_xz: pb.rights[i],
                    design_y: pb.design_y[i],
                    superelevation: sup,
                    cross_scale: pb.washout[i],
                    right_side: true,
                    step_m: 0.5 * cell_min,
                    max_search_m,
                },
            );
            let left_off = left_sec + left_run;
            let right_off = right_sec + right_run;
            let left_hr = (0.5 * profile.catch_rounding_m).min(left_run);
            let right_hr = (0.5 * profile.catch_rounding_m).min(right_run);
            let left_xz = [
                pb.xz[i][0] - pb.rights[i][0] * left_off,
                pb.xz[i][1] - pb.rights[i][1] * left_off,
            ];
            let right_xz = [
                pb.xz[i][0] + pb.rights[i][0] * right_off,
                pb.xz[i][1] + pb.rights[i][1] * right_off,
            ];
            for p in [
                pb.xz[i],
                left_xz,
                right_xz,
                [
                    pb.xz[i][0] - pb.rights[i][0] * (left_off + left_hr),
                    pb.xz[i][1] - pb.rights[i][1] * (left_off + left_hr),
                ],
                [
                    pb.xz[i][0] + pb.rights[i][0] * (right_off + right_hr),
                    pb.xz[i][1] + pb.rights[i][1] * (right_off + right_hr),
                ],
            ] {
                min_x = min_x.min(p[0]);
                min_z = min_z.min(p[1]);
                max_x = max_x.max(p[0]);
                max_z = max_z.max(p[1]);
            }
            left_catch_line.push(left_xz);
            right_catch_line.push(right_xz);
            stations.push(CorridorStation {
                station_m: pb.stations_m[i],
                xz: pb.xz[i],
                tangent: pb.tangents[i],
                right: pb.rights[i],
                curvature: pb.curvatures[i],
                ground_y: pb.ground_y[i],
                design_y: pb.design_y[i],
                superelevation: sup,
                left_kind,
                left_catch_run_m: left_run,
                left_catch_offset_m: left_off,
                left_catch_xz: left_xz,
                right_kind,
                right_catch_run_m: right_run,
                right_catch_offset_m: right_off,
                right_catch_xz: right_xz,
            });
        }

        let n_seg = n_st.saturating_sub(1);
        let mut segs = Vec::with_capacity(n_seg);
        let fade_pad = pb.sec_half_max().max(2.0);
        for i in 0..n_seg {
            let a = stations[i].xz;
            let b = stations[i + 1].xz;
            let ab = [b[0] - a[0], b[1] - a[1]];
            let ab_len2 = ab[0] * ab[0] + ab[1] * ab[1];
            let r0 = (stations[i].left_catch_offset_m
                + (0.5 * profile.catch_rounding_m).min(stations[i].left_catch_run_m))
            .max(
                stations[i].right_catch_offset_m
                    + (0.5 * profile.catch_rounding_m).min(stations[i].right_catch_run_m),
            );
            let r1 = (stations[i + 1].left_catch_offset_m
                + (0.5 * profile.catch_rounding_m).min(stations[i + 1].left_catch_run_m))
            .max(
                stations[i + 1].right_catch_offset_m
                    + (0.5 * profile.catch_rounding_m).min(stations[i + 1].right_catch_run_m),
            );
            let reach = r0.max(r1);
            let end_pad = if (i == 0 && pb.start_in_junction) || (i + 1 == n_seg && pb.end_in_junction) {
                fade_pad
            } else {
                0.0
            };
            let pad = reach + end_pad;
            segs.push(BranchSeg {
                a,
                ab,
                ab_len2,
                reach,
                min_x: a[0].min(b[0]) - pad,
                min_z: a[1].min(b[1]) - pad,
                max_x: a[0].max(b[0]) + pad,
                max_z: a[1].max(b[1]) + pad,
            });
        }
        let end_box_pad = if pb.start_in_junction || pb.end_in_junction {
            fade_pad
        } else {
            0.0
        };
        let b_min_x = min_x - end_box_pad;
        let b_min_z = min_z - end_box_pad;
        let b_max_x = max_x + end_box_pad;
        let b_max_z = max_z + end_box_pad;
        global_min_x = global_min_x.min(b_min_x);
        global_min_z = global_min_z.min(b_min_z);
        global_max_x = global_max_x.max(b_max_x);
        global_max_z = global_max_z.max(b_max_z);

        built.push(BuiltBranch {
            profile,
            closed: pb.closed,
            start_in_junction: pb.start_in_junction,
            end_in_junction: pb.end_in_junction,
            stations,
            washout: pb.washout.clone(),
            left_catch_line,
            right_catch_line,
            segs,
            bounds: [b_min_x, b_min_z, b_max_x, b_max_z],
        });
    }

    // 4. Per-cell evaluation and partition-of-unity surface composition.
    let w = map.width();
    let h = map.height();
    let total_cells = (w as usize) * (h as usize);
    let mut cut_mask = vec![0u8; total_cells];
    let mut fill_mask = vec![0u8; total_cells];
    let mut bank_mask = vec![0u8; total_cells];
    let mut delta_grid = vec![0.0_f64; total_cells];
    let mut touched_grid = vec![false; total_cells];
    let mut is_bed_grid = vec![false; total_cells];
    let mut deltas: Vec<(usize, f32)> = Vec::new();
    let mut clamp_map: BTreeMap<(usize, usize, u8), (f64, u64)> = BTreeMap::new();

    let origin = map.grid_origin();
    let ww = f64::from(map.world_width());
    let wd = f64::from(map.world_depth());
    let x_min = f64::from(origin[0]) - 0.5 * ww;
    let z_min = f64::from(origin[1]) - 0.5 * wd;

    let col_lo = (((global_min_x - x_min) / dx).floor() as i64).clamp(0, i64::from(w - 1)) as u32;
    let col_hi = (((global_max_x - x_min) / dx).ceil() as i64).clamp(0, i64::from(w - 1)) as u32;
    let row_lo = (((global_min_z - z_min) / dz).floor() as i64).clamp(0, i64::from(h - 1)) as u32;
    let row_hi = (((global_max_z - z_min) / dz).ceil() as i64).clamp(0, i64::from(h - 1)) as u32;

    struct CellContrib {
        branch_idx: usize,
        nearest_st: usize,
        eval: SectionEval,
        in_bed: bool,
        bed_weight: f64,
    }
    let mut contribs: Vec<CellContrib> = Vec::with_capacity(built.len());
    let mut dirty: Option<DirtyRect> = None;
    let mut cell_cut_m3 = 0.0_f64;
    let mut cell_fill_m3 = 0.0_f64;

    for row in row_lo..=row_hi {
        let z = z_min + f64::from(row) * dz;
        let wz = if row == 0 || row + 1 == h { 0.5 } else { 1.0 };
        for col in col_lo..=col_hi {
            let x = x_min + f64::from(col) * dx;
            let cell_ground = f64::from(map.height_at_sample(i64::from(col), i64::from(row)));
            contribs.clear();

            for (br_idx, br) in built.iter().enumerate() {
                if x < br.bounds[0] || x > br.bounds[2] || z < br.bounds[1] || z > br.bounds[3] {
                    continue;
                }
                let n_seg = br.segs.len();
                let n_st = br.stations.len();
                let mut best: Option<(usize, f64, f64, [f64; 2])> = None;
                for (seg_idx, seg) in br.segs.iter().enumerate() {
                    if x < seg.min_x || x > seg.max_x || z < seg.min_z || z > seg.max_z {
                        continue;
                    }
                    let ap = [x - seg.a[0], z - seg.a[1]];
                    let t = if seg.ab_len2 > 1.0e-18 {
                        ((ap[0] * seg.ab[0] + ap[1] * seg.ab[1]) / seg.ab_len2).clamp(0.0, 1.0)
                    } else {
                        0.0
                    };
                    let q = [seg.a[0] + seg.ab[0] * t, seg.a[1] + seg.ab[1] * t];
                    let ddx = x - q[0];
                    let ddz = z - q[1];
                    let d2 = ddx * ddx + ddz * ddz;
                    let allow_end_pad = (seg_idx == 0 && br.start_in_junction)
                        || (seg_idx + 1 == n_seg && br.end_in_junction);
                    let max_r = if allow_end_pad {
                        seg.reach
                            + br.profile
                                .section_half_width(false)
                                .max(br.profile.section_half_width(true))
                                .max(2.0)
                    } else {
                        seg.reach
                    };
                    if d2 > max_r * max_r {
                        continue;
                    }
                    if best.is_none_or(|(_, _, best_d2, _)| d2 < best_d2) {
                        best = Some((seg_idx, t, d2, q));
                    }
                }
                let Some((seg_idx, t, d2, q)) = best else {
                    continue;
                };

                // Handle open-end rejection or smooth T-end fade inside a junction.
                let mut end_fade = 1.0_f64;
                if !br.closed {
                    let fade_len = br
                        .profile
                        .section_half_width(false)
                        .max(br.profile.section_half_width(true))
                        .max(2.0);
                    if seg_idx == 0 && t <= 1.0e-12 {
                        let s0 = &br.stations[0];
                        let along = (x - s0.xz[0]) * s0.tangent[0] + (z - s0.xz[1]) * s0.tangent[1];
                        if along < -1.0e-9 {
                            if br.start_in_junction && -along < fade_len {
                                end_fade = smoothstep_down_c1((-along) / fade_len);
                            } else {
                                continue;
                            }
                        }
                    }
                    if seg_idx + 1 == n_seg && t >= 1.0 - 1.0e-12 {
                        let sn = &br.stations[n_st - 1];
                        let along = (x - sn.xz[0]) * sn.tangent[0] + (z - sn.xz[1]) * sn.tangent[1];
                        if along > 1.0e-9 {
                            if br.end_in_junction && along < fade_len {
                                end_fade = end_fade.min(smoothstep_down_c1(along / fade_len));
                            } else {
                                continue;
                            }
                        }
                    }
                }
                if end_fade <= 1.0e-12 {
                    continue;
                }

                let st0 = &br.stations[seg_idx];
                let st1 = &br.stations[seg_idx + 1];
                let rx = st0.right[0] + (st1.right[0] - st0.right[0]) * t;
                let rz = st0.right[1] + (st1.right[1] - st0.right[1]) * t;
                let rlen = (rx * rx + rz * rz).sqrt();
                let right_vec = if rlen > 1.0e-12 {
                    [rx / rlen, rz / rlen]
                } else {
                    st0.right
                };
                let rel = [x - q[0], z - q[1]];
                let dot_r = rel[0] * right_vec[0] + rel[1] * right_vec[1];
                let dist = d2.sqrt();
                let offset_m = if dot_r >= 0.0 { dist } else { -dist };

                let interp_design = st0.design_y + (st1.design_y - st0.design_y) * t;
                let interp_sup = st0.superelevation + (st1.superelevation - st0.superelevation) * t;
                let interp_wash = br.washout[seg_idx] + (br.washout[seg_idx + 1] - br.washout[seg_idx]) * t;
                let right_side = offset_m >= 0.0;
                let (kind, catch_run) = if right_side {
                    let k = if t < 0.5 { st0.right_kind } else { st1.right_kind };
                    let r = st0.right_catch_run_m + (st1.right_catch_run_m - st0.right_catch_run_m) * t;
                    (k, r)
                } else {
                    let k = if t < 0.5 { st0.left_kind } else { st1.left_kind };
                    let r = st0.left_catch_run_m + (st1.left_catch_run_m - st0.left_catch_run_m) * t;
                    (k, r)
                };
                let h_r = (0.5 * br.profile.catch_rounding_m).min(catch_run);
                let sec_w = br.profile.section_half_width(right_side);
                let ground_at_d0 = if h_r > 1.0e-9 && offset_m.abs() > sec_w {
                    let sign = if right_side { 1.0 } else { -1.0 };
                    let d0 = sec_w + (catch_run - h_r).max(0.0);
                    sample_bilinear_f64(
                        map,
                        q[0] + sign * right_vec[0] * d0,
                        q[1] + sign * right_vec[1] * d0,
                    )
                } else {
                    0.0
                };
                let Some(mut ev) = eval_cross_section_delta(&SectionQuery {
                    profile: br.profile,
                    design_y: interp_design,
                    superelevation: interp_sup,
                    cross_scale: interp_wash,
                    ground_y: cell_ground,
                    offset_m,
                    bank_kind: kind,
                    catch_run_m: catch_run,
                    ground_at_d0,
                }) else {
                    continue;
                };
                let abs_o = offset_m.abs();
                let in_bed = abs_o <= sec_w;
                if !in_bed && end_fade < 1.0 {
                    ev.delta *= end_fade;
                    ev.cut_w *= end_fade;
                    ev.fill_w *= end_fade;
                    ev.bank_w *= end_fade;
                }
                let bed_weight = if abs_o < sec_w && sec_w > 1.0e-9 {
                    smoothstep_down_c1(abs_o / sec_w) * end_fade
                } else {
                    0.0
                };
                let nearest_st = if t < 0.5 { seg_idx } else { seg_idx + 1 };
                contribs.push(CellContrib {
                    branch_idx: br_idx,
                    nearest_st,
                    eval: ev,
                    in_bed,
                    bed_weight,
                });
            }

            if contribs.is_empty() {
                continue;
            }
            let idx = (row as usize) * (w as usize) + (col as usize);
            touched_grid[idx] = true;
            if contribs.iter().any(|c| c.in_bed) {
                is_bed_grid[idx] = true;
            }

            let (delta, cut_w, fill_w, bank_w) = if contribs.len() == 1 {
                let c = &contribs[0];
                if let Some((ckind, excess)) = c.eval.clamp_info {
                    let tag = u8::from(ckind == ClampKind::Fill);
                    let entry = clamp_map
                        .entry((c.branch_idx, c.nearest_st, tag))
                        .or_insert((0.0, 0));
                    if excess > entry.0 {
                        entry.0 = excess;
                    }
                    entry.1 += 1;
                }
                (c.eval.delta, c.eval.cut_w, c.eval.fill_w, c.eval.bank_w)
            } else {
                let bed_sum: f64 = contribs.iter().map(|c| c.bed_weight).sum();
                let use_bed = bed_sum > 1.0e-12;
                if use_bed {
                    let mut d_sum = 0.0_f64;
                    let mut cw_sum = 0.0_f64;
                    let mut fw_sum = 0.0_f64;
                    for c in &contribs {
                        let wt = c.bed_weight / bed_sum;
                        if wt <= 0.0 {
                            continue;
                        }
                        d_sum += wt * c.eval.delta;
                        cw_sum += wt * c.eval.cut_w;
                        fw_sum += wt * c.eval.fill_w;
                        if let Some((ckind, excess)) = c.eval.clamp_info {
                            let tag = u8::from(ckind == ClampKind::Fill);
                            let entry = clamp_map
                                .entry((c.branch_idx, c.nearest_st, tag))
                                .or_insert((0.0, 0));
                            if excess > entry.0 {
                                entry.0 = excess;
                            }
                            entry.1 += 1;
                        }
                    }
                    (d_sum, cw_sum.clamp(0.0, 1.0), fw_sum.clamp(0.0, 1.0), 0.0)
                } else {
                    // Shared bank zone: lower envelope for cuts, upper envelope for fills, and
                    // their continuous sum where cut and fill banks meet. Preserves the design
                    // slope bound everywhere without steepening adjacent banks.
                    let mut min_cut = 0.0_f64;
                    let mut max_fill = 0.0_f64;
                    let mut cw_max = 0.0_f64;
                    let mut fw_max = 0.0_f64;
                    let mut bw_max = 0.0_f64;
                    for c in &contribs {
                        if c.eval.delta < min_cut {
                            min_cut = c.eval.delta;
                        }
                        if c.eval.delta > max_fill {
                            max_fill = c.eval.delta;
                        }
                        cw_max = cw_max.max(c.eval.cut_w);
                        fw_max = fw_max.max(c.eval.fill_w);
                        bw_max = bw_max.max(c.eval.bank_w);
                        if let Some((ckind, excess)) = c.eval.clamp_info {
                            let tag = u8::from(ckind == ClampKind::Fill);
                            let entry = clamp_map
                                .entry((c.branch_idx, c.nearest_st, tag))
                                .or_insert((0.0, 0));
                            if excess > entry.0 {
                                entry.0 = excess;
                            }
                            entry.1 += 1;
                        }
                    }
                    let blended = min_cut + max_fill;
                    let cw = if blended < -1.0e-9 { cw_max } else { 0.0 };
                    let fw = if blended > 1.0e-9 { fw_max } else { 0.0 };
                    let bw = if cw > 0.0 || fw > 0.0 { bw_max } else { 0.0 };
                    (blended, cw, fw, bw)
                }
            };

            delta_grid[idx] = delta;
            let delta_f32 = delta as f32;
            if delta_f32 != 0.0 {
                deltas.push((idx, delta_f32));
                dirty = Some(match dirty {
                    None => DirtyRect {
                        col_start: col,
                        col_end: col + 1,
                        row_start: row,
                        row_end: row + 1,
                    },
                    Some(d) => DirtyRect {
                        col_start: d.col_start.min(col),
                        col_end: d.col_end.max(col + 1),
                        row_start: d.row_start.min(row),
                        row_end: d.row_end.max(row + 1),
                    },
                });
            }
            let wx = if col == 0 || col + 1 == w { 0.5 } else { 1.0 };
            let area = wx * wz * dx * dz;
            if delta < 0.0 {
                cell_cut_m3 += (-delta) * area;
            } else if delta > 0.0 {
                cell_fill_m3 += delta * area;
            }
            cut_mask[idx] = (cut_w * 255.0).round().clamp(0.0, 255.0) as u8;
            fill_mask[idx] = (fill_w * 255.0).round().clamp(0.0, 255.0) as u8;
            bank_mask[idx] = (bank_w * 255.0).round().clamp(0.0, 255.0) as u8;
        }
    }

    // 5. Measure junction height-step diagnostics directly on the graded surface.
    let mut junctions = Vec::with_capacity(clusters.len());
    let w_usize = w as usize;
    for cl in &clusters {
        let mut max_bed_step_m = 0.0_f64;
        let mut max_excess_step_m = 0.0_f64;
        let r_scan = cl.blend_radius_m;
        let c0 = (((cl.center_xz[0] - r_scan - x_min) / dx).floor() as i64).clamp(0, i64::from(w - 1)) as u32;
        let c1 = (((cl.center_xz[0] + r_scan - x_min) / dx).ceil() as i64).clamp(0, i64::from(w - 1)) as u32;
        let r0 = (((cl.center_xz[1] - r_scan - z_min) / dz).floor() as i64).clamp(0, i64::from(h - 1)) as u32;
        let r1 = (((cl.center_xz[1] + r_scan - z_min) / dz).ceil() as i64).clamp(0, i64::from(h - 1)) as u32;
        let core_r2 = cl.core_radius_m * cl.core_radius_m;
        let blend_r2 = cl.blend_radius_m * cl.blend_radius_m;

        for row in r0..=r1 {
            let pz = z_min + f64::from(row) * dz;
            for col in c0..=c1 {
                let px = x_min + f64::from(col) * dx;
                let idx = (row as usize) * w_usize + (col as usize);
                if !touched_grid[idx] {
                    continue;
                }
                let d2 = (px - cl.center_xz[0]).powi(2) + (pz - cl.center_xz[1]).powi(2);
                if d2 > blend_r2 {
                    continue;
                }
                let g_p = f64::from(map.height_at_sample(i64::from(col), i64::from(row)));
                let h_p = g_p + delta_grid[idx];
                // Check +col and +row 4-neighbors to cover every undirected edge once.
                for (nc, nr, step_d) in [(col + 1, row, dx), (col, row + 1, dz)] {
                    if nc > c1 || nr > r1 {
                        continue;
                    }
                    let nidx = (nr as usize) * w_usize + (nc as usize);
                    if !touched_grid[nidx] {
                        continue;
                    }
                    let nx = x_min + f64::from(nc) * dx;
                    let nz = z_min + f64::from(nr) * dz;
                    let nd2 = (nx - cl.center_xz[0]).powi(2) + (nz - cl.center_xz[1]).powi(2);
                    if nd2 > blend_r2 {
                        continue;
                    }
                    let g_q = f64::from(map.height_at_sample(i64::from(nc), i64::from(nr)));
                    let h_q = g_q + delta_grid[nidx];
                    let step = (h_p - h_q).abs();
                    if is_bed_grid[idx] && is_bed_grid[nidx] && d2 <= core_r2 && nd2 <= core_r2 {
                        max_bed_step_m = max_bed_step_m.max(step);
                    }
                    let allowed = (cl.max_design_slope * step_d).max((g_p - g_q).abs());
                    let excess = (step - allowed).max(0.0);
                    max_excess_step_m = max_excess_step_m.max(excess);
                }
            }
        }
        junctions.push(CorridorJunction {
            center_xz: cl.center_xz,
            elevation_y: cl.elevation_y,
            core_radius_m: cl.core_radius_m,
            branch_indices: cl.branch_indices.clone(),
            max_bed_step_m,
            max_excess_step_m,
        });
    }

    // 6. Per-station AEA summary across branch 0 (and total length across all branches).
    let mut total_len = 0.0_f64;
    let mut station_volumes = Vec::new();
    let mut cum_cut = 0.0_f64;
    let mut cum_fill = 0.0_f64;
    for (br_idx, br) in built.iter().enumerate() {
        let br_len = br.stations.last().map_or(0.0, |s| s.station_m);
        let mut prev_c = 0.0_f64;
        let mut prev_f = 0.0_f64;
        for (i, st) in br.stations.iter().enumerate() {
            let (cut_a, fill_a) = integrate_station_areas(map, br.profile, st, cell_min);
            if i > 0 {
                let ds = st.station_m - br.stations[i - 1].station_m;
                cum_cut += 0.5 * (prev_c + cut_a) * ds;
                cum_fill += 0.5 * (prev_f + fill_a) * ds;
            }
            if br_idx == 0 {
                station_volumes.push(StationVolume {
                    station_m: st.station_m,
                    cut_area_m2: cut_a,
                    fill_area_m2: fill_a,
                    cumulative_cut_m3: cum_cut,
                    cumulative_fill_m3: cum_fill,
                    mass_haul_ordinate_m3: cum_cut - cum_fill,
                });
            }
            prev_c = cut_a;
            prev_f = fill_a;
        }
        total_len += br_len;
    }

    let overlap_bound = (cell_cut_m3 - cum_cut).abs().max((cell_fill_m3 - cum_fill).abs());
    let volumes = CorridorVolumes {
        cell_cut_m3,
        cell_fill_m3,
        cell_net_m3: cell_cut_m3 - cell_fill_m3,
        aea_cut_m3: cum_cut,
        aea_fill_m3: cum_fill,
        aea_net_m3: cum_cut - cum_fill,
        discretization_bound_m3: overlap_bound,
        stations: station_volumes,
    };

    let clamped_stations: Vec<ClampedStation> = clamp_map
        .into_iter()
        .map(
            |((br_idx, st_idx, tag), (max_excess_m, cell_count))| ClampedStation {
                station_m: built[br_idx].stations[st_idx].station_m,
                kind: if tag == 0 { ClampKind::Cut } else { ClampKind::Fill },
                max_excess_m,
                cell_count,
            },
        )
        .collect();

    let masks = CorridorMasks {
        width: w,
        height: h,
        cut_mask,
        fill_mask,
        bank_mask,
    };
    let determinism_hash =
        compute_network_determinism_hash(&deltas, &masks, &volumes, &clamped_stations, &junctions);

    let branch_previews: Vec<CorridorBranchPreview> = built
        .iter()
        .map(|br| CorridorBranchPreview {
            centerline: br.stations.iter().map(|s| s.xz).collect(),
            left_catch_line: br.left_catch_line.clone(),
            right_catch_line: br.right_catch_line.clone(),
        })
        .collect();
    let first = built.into_iter().next();
    let (stations, left_catch_line, right_catch_line) = match first {
        Some(f) => (f.stations, f.left_catch_line, f.right_catch_line),
        None => (Vec::new(), Vec::new(), Vec::new()),
    };
    let bounds = if global_min_x.is_finite() {
        [global_min_x, global_min_z, global_max_x, global_max_z]
    } else {
        [0.0; 4]
    };

    let preview = CorridorPreview {
        length_m: total_len,
        stations,
        left_catch_line,
        right_catch_line,
        footprint_bounds_xz: bounds,
        modified_cells: deltas.len() as u64,
        dirty_rect: dirty.map(|d| [d.col_start, d.row_start, d.col_end, d.row_end]),
        clamped_stations,
        volumes,
        determinism_hash,
        junctions,
        branch_previews,
    };
    Ok(CorridorEvaluation {
        deltas,
        masks,
        preview,
    })
}

fn compute_network_determinism_hash(
    deltas: &[(usize, f32)],
    masks: &CorridorMasks,
    volumes: &CorridorVolumes,
    clamped: &[ClampedStation],
    junctions: &[CorridorJunction],
) -> String {
    if junctions.is_empty() {
        return compute_determinism_hash(deltas, masks, volumes, clamped);
    }
    let mut hasher = blake3::Hasher::new();
    hasher.update(compute_determinism_hash(deltas, masks, volumes, clamped).as_bytes());
    hasher.update(&(junctions.len() as u64).to_le_bytes());
    for j in junctions {
        hasher.update(&j.center_xz[0].to_bits().to_le_bytes());
        hasher.update(&j.center_xz[1].to_bits().to_le_bytes());
        hasher.update(&j.elevation_y.to_bits().to_le_bytes());
        hasher.update(&j.core_radius_m.to_bits().to_le_bytes());
        hasher.update(&(j.branch_indices.len() as u64).to_le_bytes());
        for &b in &j.branch_indices {
            hasher.update(&(b as u64).to_le_bytes());
        }
    }
    hasher.finalize().to_hex().to_string()
}

/// Evaluates a multi-branch corridor network on a world's terrain entity without modifying the
/// terrain.
///
/// # Errors
///
/// Returns [`CorridorError`] if the entity has no [`Terrain`] or any branch is invalid.
pub fn preview_corridor_network_in_world(
    world: &World,
    terrain_entity: Entity,
    branches: &[CorridorBranch<'_>],
) -> Result<CorridorEvaluation, CorridorError> {
    let terrain = world
        .get::<Terrain>(terrain_entity)
        .ok_or_else(|| CorridorError::EditLayer(EditLayerError::NoTerrain(terrain_entity.to_bits())))?;
    evaluate_corridor_network(&terrain.map, branches)
}

/// Evaluates and applies a multi-branch corridor network onto `terrain_entity` as one
/// non-destructive, undoable [`EditLayerBlend::Add`] edit layer.
///
/// # Errors
///
/// Returns [`CorridorError`] if the entity has no [`Terrain`], any branch is invalid, or the
/// edit-layer stack refuses the write.
pub fn apply_corridor_network_to_world(
    world: &mut World,
    terrain_entity: Entity,
    branches: &[CorridorBranch<'_>],
    options: &CorridorApplyOptions,
) -> Result<CorridorApplyOutcome, CorridorError> {
    let _span = tracing::info_span!(target: "regia_terrain", "terrain.corridor.apply_network").entered();
    if let Some(ch) = options.bank_material_layer
        && ch >= MAX_LAYERS
    {
        return Err(CorridorError::EditLayer(EditLayerError::BadWeight));
    }
    reconcile_world_base(world, terrain_entity)?;
    let evaluation = {
        let terrain = world
            .get::<Terrain>(terrain_entity)
            .ok_or_else(|| CorridorError::EditLayer(EditLayerError::NoTerrain(terrain_entity.to_bits())))?;
        evaluate_corridor_network(&terrain.map, branches)?
    };
    commit_corridor_evaluation(world, terrain_entity, evaluation, options)
}

/// Helper to build a straight horizontal spline from `a` to `b` at constant elevation `y` for
/// tests and callers.
#[must_use]
pub fn straight_spline(a: [f32; 2], b: [f32; 2], y: f32) -> Spline {
    Spline::through([Vec3::new(a[0], y, a[1]), Vec3::new(b[0], y, b[1])])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CdlodConfig, TerrainLayers};

    fn flat_map(n: u32, world_width: f32, height: f32) -> TerrainMap {
        TerrainMap::from_heights(n, n, vec![height; (n * n) as usize], world_width, 100.0, -50.0)
            .expect("flat map")
    }

    fn tilted_map(n: u32, world_width: f32, base: f64, slope_x: f64, slope_z: f64) -> TerrainMap {
        let mut heights = Vec::with_capacity((n * n) as usize);
        let dx = f64::from(world_width) / f64::from(n - 1);
        let half = 0.5 * f64::from(world_width);
        for row in 0..n {
            let z = -half + f64::from(row) * dx;
            for col in 0..n {
                let x = -half + f64::from(col) * dx;
                heights.push((base + slope_x * x + slope_z * z) as f32);
            }
        }
        TerrainMap::from_heights(n, n, heights, world_width, 100.0, -50.0).expect("tilted map")
    }

    #[test]
    fn profile_ron_round_trip_and_version_rejection() {
        let prof = CorridorProfile {
            superelevation: Some(Superelevation {
                factor_m: 35.0,
                max_pct: 6.0,
            }),
            ditch: Some(CorridorDitch {
                width_m: 1.5,
                depth_m: 0.5,
            }),
            cut_bench: Some(CutBench {
                interval_m: 8.0,
                width_m: 2.0,
            }),
            catch_rounding_m: 1.2,
            ..CorridorProfile::default()
        };
        let ron_text = prof.to_ron().expect("serialize");
        let parsed = CorridorProfile::from_ron(&ron_text).expect("parse");
        assert_eq!(parsed, prof);
        assert_eq!(parsed.to_ron().expect("re-serialize"), ron_text);

        let future = ron_text.replace("format_version: 1", "format_version: 2");
        let err = CorridorProfile::from_ron(&future).expect_err("future version rejected");
        assert!(matches!(err, CorridorError::UnsupportedVersion(2)));
        assert!(err.to_string().contains('2'));

        let unknown = "(format_version: 1, bogus_field: 5)";
        assert!(CorridorProfile::from_ron(unknown).is_err());
    }

    #[test]
    fn straight_corridor_on_flat_plane_matches_analytic_trapezoid_prism_cut_and_fill() {
        // 161x161 map over 80 m -> 0.5 m exact cell spacing.
        let map = flat_map(161, 80.0, 10.0);
        let length = 40.0_f64;
        // Centerline along X from -20 to +20 at z = 0, flat cut 4 m deep (y = 6).
        let spline = straight_spline([-20.0, 0.0], [20.0, 0.0], 6.0);
        let mut profile = CorridorProfile {
            bed_half_width_left_m: 4.0,
            bed_half_width_right_m: 4.0,
            cross_fall_pct: 0.0,
            cut_slope_hv: 1.5,
            fill_slope_hv: 2.0,
            max_cut_m: 30.0,
            max_fill_m: 30.0,
            catch_rounding_m: 0.0,
            sample_spacing_m: 1.0,
            vertical: VerticalProfile {
                mode: VerticalProfileMode::SplineY,
                max_grade_pct: 10.0,
                vertical_curve_k_m: 0.0,
                elevation_offset_m: 0.0,
                smooth_window_m: 0.0,
                vpi_tolerance_m: 0.0,
            },
            ..CorridorProfile::default()
        };

        // Cut case: depth = 4 m, bed width = 8 m, cut slope = 1.5 H:V -> bank run = 6 m per side,
        // top width = 20 m, trapezoid area = 0.5 * (8 + 20) * 4 = 56 m^2, prism volume = 2240 m^3.
        let eval_cut = evaluate_corridor(&map, &spline, None, &profile).expect("cut eval");
        let analytic_area = 0.5 * (8.0 + 20.0) * 4.0;
        let analytic_vol = analytic_area * length;
        assert!(
            (eval_cut.preview.volumes.aea_cut_m3 - analytic_vol).abs() < 1.0e-6,
            "AEA cut {} vs analytic {analytic_vol}",
            eval_cut.preview.volumes.aea_cut_m3
        );
        assert_eq!(eval_cut.preview.volumes.aea_fill_m3, 0.0);
        assert!(
            (eval_cut.preview.volumes.cell_cut_m3 - eval_cut.preview.volumes.aea_cut_m3).abs()
                <= eval_cut.preview.volumes.discretization_bound_m3,
            "cell {} vs aea {} exceeded bound {}",
            eval_cut.preview.volumes.cell_cut_m3,
            eval_cut.preview.volumes.aea_cut_m3,
            eval_cut.preview.volumes.discretization_bound_m3
        );
        // Check exact bank slope at z = 7.0 m (3.0 m past bed edge 4.0 -> rise = 3 / 1.5 = 2.0 m -> y = 8.0, delta = -2.0).
        let col_mid = 80usize; // x = 0.0
        let row_bank = 80 + 14; // z = +7.0 m
        let bank_delta = eval_cut
            .deltas
            .iter()
            .find(|&&(i, _)| i == row_bank * 161 + col_mid)
            .map(|&(_, d)| d)
            .expect("bank cell modified");
        assert!((bank_delta - (-2.0)).abs() < 1.0e-5, "bank delta {bank_delta}");
        // Bank mask is 255 on the slope, 0 on the bed (z = 0).
        assert_eq!(eval_cut.masks.bank_mask[row_bank * 161 + col_mid], 255);
        assert_eq!(eval_cut.masks.bank_mask[80 * 161 + col_mid], 0);
        assert_eq!(eval_cut.masks.cut_mask[80 * 161 + col_mid], 255);
        assert_eq!(eval_cut.masks.fill_mask[80 * 161 + col_mid], 0);

        // Fill case: levee +3 m above ground (y = 13.0) with 2.0 H:V fill slope -> run = 6 m,
        // bottom width = 20 m, area = 0.5 * (8 + 20) * 3 = 42 m^2, volume = 1680 m^3.
        let fill_spline = straight_spline([-20.0, 0.0], [20.0, 0.0], 13.0);
        profile.vertical.mode = VerticalProfileMode::SplineY;
        let eval_fill = evaluate_corridor(&map, &fill_spline, None, &profile).expect("fill eval");
        let analytic_fill = 0.5 * (8.0 + 20.0) * 3.0 * length;
        assert!(
            (eval_fill.preview.volumes.aea_fill_m3 - analytic_fill).abs() < 1.0e-6,
            "AEA fill {} vs analytic {analytic_fill}",
            eval_fill.preview.volumes.aea_fill_m3
        );
        assert_eq!(eval_fill.preview.volumes.aea_cut_m3, 0.0);
        assert!(
            (eval_fill.preview.volumes.cell_fill_m3 - eval_fill.preview.volumes.aea_fill_m3).abs()
                <= eval_fill.preview.volumes.discretization_bound_m3
        );
        // Check fill slope at z = +8.0 m (4.0 m past bed edge 4.0 -> drop = 4 / 2.0 = 2.0 m -> y = 11.0, delta = +1.0).
        let row_fill_bank = 80 + 16; // z = +8.0 m
        let fill_delta = eval_fill
            .deltas
            .iter()
            .find(|&&(i, _)| i == row_fill_bank * 161 + col_mid)
            .map(|&(_, d)| d)
            .expect("fill bank cell modified");
        assert!((fill_delta - 1.0).abs() < 1.0e-5, "fill delta {fill_delta}");
    }

    #[test]
    fn tilted_plane_catch_points_land_at_exact_slope_plane_intersection() {
        // Plane tilted across Z: g(x, z) = 10.0 + 0.25 * z (25% cross-slope).
        // Straight corridor along X at z = 0, design height = 10.0, half-width = 4.0, crown = 0.
        // Note: along +X, right_vec = (-tz, tx) = (0, 1) (+Z is RIGHT, -Z is LEFT).
        // Right bed edge (z = +4): g(+4) = 11.0 > 10.0 -> CUT of 1.0 m into uphill plane (+0.25 z).
        // Cut slope 1:1 (1.0 H:V, rise = 1.0 * d): 10 + d = 11 + 0.25 * d => 0.75 d = 1 => d_right = 4/3 m!
        // Left bed edge (z = -4): g(-4) = 9.0 < 10.0 -> FILL of 1.0 m onto downhill plane (+0.25 z, so -0.25 in -z).
        // Fill slope 2:1 (2.0 H:V, drop = 0.5 * d): 10 - 0.5 d = 9 - 0.25 d => 0.25 d = 1 => d_left = 4.0 m!
        let map = tilted_map(161, 80.0, 10.0, 0.0, 0.25);
        let spline = straight_spline([-15.0, 0.0], [15.0, 0.0], 10.0);
        let profile = CorridorProfile {
            bed_half_width_left_m: 4.0,
            bed_half_width_right_m: 4.0,
            cross_fall_pct: 0.0,
            cut_slope_hv: 1.0,
            fill_slope_hv: 2.0,
            vertical: VerticalProfile {
                mode: VerticalProfileMode::SplineY,
                vertical_curve_k_m: 0.0,
                ..VerticalProfile::default()
            },
            ..CorridorProfile::default()
        };
        let eval = evaluate_corridor(&map, &spline, None, &profile).expect("tilted eval");
        for st in &eval.preview.stations {
            assert_eq!(st.right_kind, BankKind::Cut);
            assert_eq!(st.left_kind, BankKind::Fill);
            assert!(
                (st.right_catch_run_m - (4.0 / 3.0)).abs() < 1.0e-5,
                "right catch run {} expected 1.33333",
                st.right_catch_run_m
            );
            assert!(
                (st.left_catch_run_m - 4.0).abs() < 1.0e-5,
                "left catch run {} expected 4.0",
                st.left_catch_run_m
            );
            assert!((st.right_catch_xz[1] - (4.0 + 4.0 / 3.0)).abs() < 1.0e-5);
            assert!((st.left_catch_xz[1] - (-8.0)).abs() < 1.0e-5);
        }
    }

    #[test]
    fn outside_footprint_unchanged_bit_for_bit_and_undo_restores_exact_bits() {
        let mut world = World::new();
        let map = tilted_map(65, 64.0, 12.0, 0.05, 0.03);
        let hf = map.to_heightfield();
        let terrain = Terrain::new(
            &hf,
            64.0,
            100.0,
            -50.0,
            CdlodConfig::default(),
            4,
            TerrainLayers::default(),
        )
        .expect("terrain");
        // Capture exact post-quantization bits of the terrain.
        let before_bits: Vec<u32> = terrain.map.heights().iter().map(|h| h.to_bits()).collect();
        let entity = world.spawn(terrain).id();
        let spline = straight_spline([-12.0, 0.0], [12.0, 0.0], 8.0);
        let profile = CorridorProfile {
            bed_half_width_left_m: 3.0,
            bed_half_width_right_m: 3.0,
            cut_slope_hv: 1.5,
            fill_slope_hv: 2.0,
            vertical: VerticalProfile {
                mode: VerticalProfileMode::SplineY,
                vertical_curve_k_m: 0.0,
                ..VerticalProfile::default()
            },
            ..CorridorProfile::default()
        };
        let opts = CorridorApplyOptions {
            layer_name: "highway".into(),
            bank_material_layer: None,
        };
        let outcome =
            apply_corridor_to_world(&mut world, entity, &spline, None, &profile, &opts).expect("apply");
        assert!(outcome.evaluation.preview.modified_cells > 0);
        let after_bits: Vec<u32> = world
            .get::<Terrain>(entity)
            .expect("terrain")
            .map
            .heights()
            .iter()
            .map(|h| h.to_bits())
            .collect();
        let dirty_set: std::collections::BTreeSet<usize> =
            outcome.evaluation.deltas.iter().map(|&(i, _)| i).collect();
        for (i, (&b, &a)) in before_bits.iter().zip(&after_bits).enumerate() {
            if !dirty_set.contains(&i) {
                assert_eq!(b, a, "cell {i} outside footprint changed bits");
            }
        }
        // Undo by deleting the edit layer restores every sample bit for bit.
        crate::edit_layers::apply_op(
            &mut world,
            entity,
            &crate::edit_layers::EditLayerOp::Delete { id: outcome.layer_id },
        )
        .expect("delete corridor layer");
        let restored_bits: Vec<u32> = world
            .get::<Terrain>(entity)
            .expect("terrain")
            .map
            .heights()
            .iter()
            .map(|h| h.to_bits())
            .collect();
        assert_eq!(before_bits, restored_bits, "deleting edit layer restores bits");
    }

    #[test]
    fn clamping_reports_clamped_stations_and_limits_depth() {
        let map = flat_map(65, 64.0, 20.0);
        let spline = straight_spline([-10.0, 0.0], [10.0, 0.0], 5.0); // 15 m deep cut
        let profile = CorridorProfile {
            bed_half_width_left_m: 3.0,
            bed_half_width_right_m: 3.0,
            cross_fall_pct: 0.0,
            max_cut_m: 6.0,
            vertical: VerticalProfile {
                mode: VerticalProfileMode::SplineY,
                vertical_curve_k_m: 0.0,
                ..VerticalProfile::default()
            },
            ..CorridorProfile::default()
        };
        let eval = evaluate_corridor(&map, &spline, None, &profile).expect("clamped eval");
        assert!(
            !eval.preview.clamped_stations.is_empty(),
            "clamped stations reported"
        );
        assert!(
            eval.preview
                .clamped_stations
                .iter()
                .all(|c| c.kind == ClampKind::Cut && (c.max_excess_m - 9.0).abs() < 1.0e-5)
        );
        for &(_, d) in &eval.deltas {
            assert!(d >= -6.0 - 1.0e-5, "delta {d} exceeded -max_cut_m");
        }
    }

    #[test]
    fn vertical_profile_enforces_max_grade_and_parabolic_vertical_curves() {
        // Steep step in the ground (0 m -> 20 m over 20 m = 100% grade).
        let n = 101usize;
        let stations: Vec<f64> = (0..n).map(|i| i as f64).collect();
        let ground: Vec<f64> = stations
            .iter()
            .map(|&s| {
                if s <= 40.0 {
                    0.0
                } else if s >= 60.0 {
                    20.0
                } else {
                    s - 40.0
                }
            })
            .collect();
        let vp = VerticalProfile {
            mode: VerticalProfileMode::FollowGround,
            max_grade_pct: 10.0,
            vertical_curve_k_m: 2.0,
            elevation_offset_m: 0.0,
            smooth_window_m: 0.0,
            vpi_tolerance_m: 0.05,
        };
        let design = solve_vertical_profile(&stations, &ground, &ground, &vp);
        for i in 1..n {
            let grade = (design[i] - design[i - 1]).abs() / (stations[i] - stations[i - 1]);
            assert!(
                grade <= 0.10 + 1.0e-9,
                "station {} grade {grade} exceeded 10%",
                stations[i]
            );
        }
    }

    #[test]
    fn determinism_hash_and_benches_and_superelevation() {
        let map = flat_map(65, 64.0, 20.0);
        let spline = Spline::through([
            Vec3::new(-20.0, 8.0, -10.0),
            Vec3::new(0.0, 8.0, 10.0),
            Vec3::new(20.0, 8.0, -10.0),
        ]);
        let profile = CorridorProfile {
            bed_half_width_left_m: 3.0,
            bed_half_width_right_m: 3.0,
            superelevation: Some(Superelevation {
                factor_m: 30.0,
                max_pct: 8.0,
            }),
            ditch: Some(CorridorDitch {
                width_m: 1.0,
                depth_m: 0.5,
            }),
            cut_bench: Some(CutBench {
                interval_m: 4.0,
                width_m: 1.5,
            }),
            catch_rounding_m: 1.0,
            vertical: VerticalProfile {
                mode: VerticalProfileMode::SplineY,
                ..VerticalProfile::default()
            },
            ..CorridorProfile::default()
        };
        let a = evaluate_corridor(&map, &spline, None, &profile).expect("eval a");
        let b = evaluate_corridor(&map, &spline, None, &profile).expect("eval b");
        assert_eq!(a.preview.determinism_hash, b.preview.determinism_hash);
        assert_eq!(a.deltas, b.deltas);
        assert_eq!(a.masks, b.masks);
        // Superelevation cap is respected everywhere.
        for st in &a.preview.stations {
            assert!(st.superelevation.abs() <= 0.08 + 1.0e-12);
        }
        // Cut bench creates a flat step between 6.0 m and 7.5 m past section edge (4 * 1.5 = 6.0 m).
        assert!((profile.cut_bank_rise(6.0) - 4.0).abs() < 1.0e-12);
        assert!((profile.cut_bank_rise(7.0) - 4.0).abs() < 1.0e-12);
        assert!((profile.cut_bank_rise(7.5) - 4.0).abs() < 1.0e-12);
        assert!((profile.cut_bank_rise(9.0) - 5.0).abs() < 1.0e-12);
    }

    #[test]
    fn source_road_round_trips_and_validates_bounds() {
        let prof = CorridorProfile {
            source_road: Some(CorridorRoadSource {
                road_asset: "roads/highway.road.ron".to_owned(),
                road_name: Some("HighwayA".to_owned()),
                station_range_m: Some([10.0, 50.0]),
                extra_width_m: 0.75,
                sync_cross_section: true,
            }),
            ..CorridorProfile::default()
        };
        let ron_text = prof.to_ron().expect("serialize with source_road");
        assert!(ron_text.contains("source_road"));
        let parsed = CorridorProfile::from_ron(&ron_text).expect("parse with source_road");
        assert_eq!(parsed, prof);

        // Profiles without source_road omit the field and stay backwards-compatible with v1 fixtures.
        let plain = CorridorProfile::default();
        let plain_ron = plain.to_ron().expect("serialize plain");
        assert!(!plain_ron.contains("source_road"));
        assert_eq!(CorridorProfile::from_ron(&plain_ron).expect("parse plain"), plain);

        // Invalid road_asset paths and station ranges are rejected cleanly.
        for bad_path in ["", "/etc/passwd", "../outside.road.ron", r"roads\back.road.ron"] {
            let bad = CorridorProfile {
                source_road: Some(CorridorRoadSource {
                    road_asset: bad_path.to_owned(),
                    ..CorridorRoadSource::default()
                }),
                ..CorridorProfile::default()
            };
            assert!(bad.validate().is_err(), "path `{bad_path}` must fail");
        }
        let bad_range = CorridorProfile {
            source_road: Some(CorridorRoadSource {
                road_asset: "roads/ok.road.ron".to_owned(),
                station_range_m: Some([20.0, 10.0]),
                ..CorridorRoadSource::default()
            }),
            ..CorridorProfile::default()
        };
        assert!(bad_range.validate().is_err());

        // with_road_metrics derives left/right half-widths and crown from road metrics.
        let metrics = CorridorRoadMetrics {
            width_m: 8.0,
            shoulders_m: [1.0, 1.5],
            cross_slope_pct: 3.0,
            flatten_extra_m: 1.0,
            junction_margin_m: 1.2,
        };
        let derived = prof.with_road_metrics(&metrics).expect("derive");
        assert!((derived.bed_half_width_left_m - 5.75).abs() < 1.0e-12);
        assert!((derived.bed_half_width_right_m - 6.25).abs() < 1.0e-12);
        assert!((derived.cross_fall_pct - 3.0).abs() < 1.0e-12);
    }

    #[test]
    fn station_range_slices_horizontal_alignment() {
        let map = flat_map(129, 64.0, 10.0);
        let spline = straight_spline([-20.0, 0.0], [20.0, 0.0], 7.0); // 40 m long
        let profile = CorridorProfile {
            bed_half_width_left_m: 3.0,
            bed_half_width_right_m: 3.0,
            cross_fall_pct: 0.0,
            vertical: VerticalProfile {
                mode: VerticalProfileMode::SplineY,
                vertical_curve_k_m: 0.0,
                ..VerticalProfile::default()
            },
            source_road: Some(CorridorRoadSource {
                road_asset: "roads/main.road.ron".to_owned(),
                station_range_m: Some([10.0, 26.0]),
                ..CorridorRoadSource::default()
            }),
            ..CorridorProfile::default()
        };
        let eval = evaluate_corridor(&map, &spline, None, &profile).expect("sliced eval");
        assert!((eval.preview.length_m - 16.0).abs() < 1.0e-6);
        let first_x = eval.preview.stations.first().expect("first").xz[0];
        let last_x = eval.preview.stations.last().expect("last").xz[0];
        assert!((first_x - (-10.0)).abs() < 1.0e-6);
        assert!((last_x - 6.0).abs() < 1.0e-6);
    }

    #[test]
    fn crossing_and_t_junctions_blend_without_height_step_below_tolerance() {
        // 161x161 map over 80 m -> exact 0.5 m grid spacing.
        let map = flat_map(161, 80.0, 10.0);
        let profile = CorridorProfile {
            bed_half_width_left_m: 4.0,
            bed_half_width_right_m: 4.0,
            cross_fall_pct: 2.0,
            ditch: Some(CorridorDitch {
                width_m: 1.0,
                depth_m: 0.4,
            }),
            cut_slope_hv: 1.5,
            fill_slope_hv: 2.0,
            vertical: VerticalProfile {
                mode: VerticalProfileMode::SplineY,
                max_grade_pct: 10.0,
                vertical_curve_k_m: 0.0,
                ..VerticalProfile::default()
            },
            ..CorridorProfile::default()
        };

        // 1. Mismatched-elevation X-crossing: Road A at y=6.0, Road B at y=8.0 (raw 2.0 m cliff
        //    without blending). Tolerance: max_bed_step_m <= 0.02 m, max_excess_step_m <= 0.05 m.
        let road_a = straight_spline([-30.0, 0.0], [30.0, 0.0], 6.0);
        let road_b = straight_spline([0.0, -30.0], [0.0, 30.0], 8.0);
        let branches = [
            CorridorBranch {
                spline: &road_a,
                transform: None,
                profile: &profile,
                junction_margin_m: 1.0,
            },
            CorridorBranch {
                spline: &road_b,
                transform: None,
                profile: &profile,
                junction_margin_m: 1.0,
            },
        ];
        let eval_a = evaluate_corridor_network(&map, &branches).expect("x-crossing");
        let eval_b = evaluate_corridor_network(&map, &branches).expect("x-crossing repeat");
        assert_eq!(
            eval_a.preview.determinism_hash, eval_b.preview.determinism_hash,
            "junction evaluation must be deterministic"
        );
        assert_eq!(eval_a.preview.junctions.len(), 1);
        let j = &eval_a.preview.junctions[0];
        assert!(
            (j.elevation_y - 7.0).abs() < 1.0e-6,
            "width-weighted midpoint y=7.0"
        );
        assert!(
            j.max_bed_step_m <= 0.02,
            "X-crossing bed step {} exceeded 0.02 m tolerance",
            j.max_bed_step_m
        );
        assert!(
            j.max_excess_step_m <= 0.05,
            "X-crossing excess step {} exceeded 0.05 m tolerance",
            j.max_excess_step_m
        );

        // 2. T-junction with a 2.5 m gap (side road stops at edge of main road) and unequal widths.
        let narrow = CorridorProfile {
            bed_half_width_left_m: 2.5,
            bed_half_width_right_m: 2.5,
            ..profile.clone()
        };
        let t_stem = straight_spline([0.0, 2.5], [0.0, 28.0], 7.5);
        let t_branches = [
            CorridorBranch {
                spline: &road_a,
                transform: None,
                profile: &profile,
                junction_margin_m: 1.0,
            },
            CorridorBranch {
                spline: &t_stem,
                transform: None,
                profile: &narrow,
                junction_margin_m: 1.0,
            },
        ];
        let eval_t = evaluate_corridor_network(&map, &t_branches).expect("t-junction");
        assert_eq!(eval_t.preview.junctions.len(), 1);
        let jt = &eval_t.preview.junctions[0];
        assert!(
            jt.max_bed_step_m <= 0.02,
            "T-junction bed step {} exceeded 0.02 m tolerance",
            jt.max_bed_step_m
        );
        assert!(
            jt.max_excess_step_m <= 0.05,
            "T-junction excess step {} exceeded 0.05 m tolerance",
            jt.max_excess_step_m
        );

        // 3. Oblique 45-degree crossing on fill embankment.
        let diag_a = straight_spline([-25.0, 0.0], [25.0, 0.0], 13.0);
        let diag_b = straight_spline([-18.0, -18.0], [18.0, 18.0], 14.0);
        let diag_branches = [
            CorridorBranch {
                spline: &diag_a,
                transform: None,
                profile: &profile,
                junction_margin_m: 1.0,
            },
            CorridorBranch {
                spline: &diag_b,
                transform: None,
                profile: &profile,
                junction_margin_m: 1.0,
            },
        ];
        let eval_d = evaluate_corridor_network(&map, &diag_branches).expect("oblique crossing");
        assert_eq!(eval_d.preview.junctions.len(), 1);
        let jd = &eval_d.preview.junctions[0];
        assert!(
            jd.max_bed_step_m <= 0.02,
            "Oblique crossing bed step {} exceeded 0.02 m tolerance",
            jd.max_bed_step_m
        );
        assert!(
            jd.max_excess_step_m <= 0.05,
            "Oblique crossing excess step {} exceeded 0.05 m tolerance",
            jd.max_excess_step_m
        );
    }
}
