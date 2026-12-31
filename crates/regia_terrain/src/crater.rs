// SPDX-License-Identifier: MPL-2.0
//! Runtime impact craters: heightfield deformation (parabolic bowl, raised rim, power-law ejecta
//! blanket), scorch darkening, material-layer painting, foliage removal and radial blowdown,
//! frame-budgeted carving, and deterministic aftermath save/reload (ADR-15936).
//!
//! # Profile model
//!
//! The height profile follows published simple-crater morphometry (Melosh, *Impact Cratering: A
//! Geologic Process*, 1989, ch. 8; Pike 1977 depth/rim scaling) combined with the power-law ejecta
//! thickness decay of McGetchin, Settle & Head (1973), tapered with a C¹ smoothstep over the outer
//! 40% of the blanket so both elevation and slope reach zero smoothly at `ejecta_extent`:
//!
//! - Inside the rim crest (`t = r_eff / R <= 1`): `-depth + (depth + rim_height) * t^2`, plus an
//!   optional Gaussian central peak.
//! - Outside the rim crest (`1 < t < ejecta_extent`): `rim_height * t^(-ejecta_falloff) * taper(t)`.
//! - Beyond `ejecta_extent`: exactly `0`.
//!
//! An optional azimuthal harmonic perturbation (`rim_noise_amplitude`, seeded by `seed` through
//! `det_sin_cos` and Chebyshev angle-addition polynomials) varies the effective radius cleanly
//! around the rim while staying bit-identical across architectures.
//!
//! # Budgeted runtime pipeline
//!
//! [`TerrainCraters::enqueue`] validates a crater and queues it without mutating the terrain on the
//! calling frame. Each frame, [`step_terrain_craters`] (registered by [`crate::TerrainPlugin`] right
//! before [`crate::apply_terrain_height_patches`]) evaluates at most
//! [`TerrainCraters::samples_per_frame`] samples of the active crater:
//!
//! 1. On the crater's first step, registers its scorch mark ([`TerrainScorchHandle`]), its scatter
//!    removal and radial blowdown zone ([`CraterFoliageZone`] -> [`crate::RuntimeScatter`]), and
//!    its grass clearing ([`crate::GrassDensityPaint`] and [`crate::TerrainGrassHandle`]).
//! 2. Evaluates a horizontal row band of heights and submits it to [`crate::TerrainHeightPatches`],
//!    which quantizes to the 16-bit grid, updates the ECS map, min/max pyramid, linked GPU draw
//!    (height texture, mips, slope mips, cascades, virtual texture pages), and emits
//!    [`crate::TerrainHeightsChanged`] for chunked physics collision and incremental navmesh
//!    rebuilds.
//! 3. Evaluates the same row band of crater/ejecta material paint into [`crate::TerrainPaint`] and
//!    submits a dirty-rect upload band to [`TerrainPaintPatches`].
//!
//! Because craters run strictly in FIFO order and quantize through the 16-bit grid, the resulting
//! terrain state is bit-for-bit identical regardless of `samples_per_frame`.
//!
//! # Aftermath persistence
//!
//! [`TerrainCraterState`] captures every modified height patch (quantized 16-bit samples), painted
//! material weight patch, scorch list, foliage blowdown zone, grass clear circle, and crater
//! metadata in a versioned postcard blob (`RGCR` magic, [`CRATER_STATE_FORMAT_VERSION`]). Loading
//! that blob onto the base terrain reproduces the carved surface, collision, navigation, material
//! paint, scorch marks, and foliage removal/blowdown identically so a fresh session can start
//! directly in the aftermath.

use std::collections::VecDeque;
use std::f32::consts::{FRAC_PI_2, LOG2_E, TAU};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use glam::Vec3;
use regia_app::prelude::*;
use regia_core::math::{det_powf, det_quat_from_yaw_pitch_roll, det_sin_cos};
use regia_ecs::ecs::system::SystemParam;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::deform::{DirtyRect, MAX_SCORCH_MARKS, ScorchList, ScorchMark};
use crate::grass::TerrainGrassHandle;
use crate::grass_density::{GrassDensityPaint, GrassDensityStroke};
use crate::layer_paint::LayerWeightMap;
use crate::layers::MAX_LAYERS;
use crate::runtime_patch::{HeightPatch, PatchTarget, TerrainHeightPatches, TerrainHeightsChanged};
use crate::sampler::TerrainMap;
use crate::scatter::runtime::RuntimeScatter;
use crate::{Terrain, TerrainEdits, TerrainPaint};

/// First four bytes of a serialized [`TerrainCraterState`] blob.
pub const CRATER_STATE_MAGIC: &[u8; 4] = b"RGCR";

/// Current version of [`TerrainCraterState`].
pub const CRATER_STATE_FORMAT_VERSION: u32 = 1;

/// Default samples carved per frame across height and material bands (keeps a 90 m crater below
/// 2 ms per frame on 1 m grids while finishing in a few frames).
pub const DEFAULT_CRATER_SAMPLES_PER_FRAME: u32 = 8_192;

/// Largest per-frame sample budget [`TerrainCraters::set_samples_per_frame`] accepts.
pub const MAX_CRATER_SAMPLES_PER_FRAME: u32 = 1 << 22;

/// Maximum craters retained in one [`TerrainCraters`] history / saved aftermath.
pub const MAX_RECORDED_CRATERS: usize = 64;

/// Maximum serialized aftermath file size accepted on decode (256 MiB).
pub const MAX_CRATER_STATE_BYTES: u64 = 256 << 20;

/// Maximum samples inside one saved height or paint patch (4096 × 4096).
pub const MAX_SAVED_PATCH_SAMPLES: u64 = 16_777_216;

/// Errors returned by crater validation, carving, and aftermath persistence.
///
/// [`Self::code`] returns the stable lowercase agent protocol error code documented in
/// `book/agents/terrain-crater.md`.
#[derive(Clone, Debug, Error, PartialEq)]
pub enum CraterError {
    /// Center coordinates are not finite.
    #[error("crater center must be finite, got {0:?}")]
    BadCenter([f32; 2]),
    /// Radius is not finite or not positive.
    #[error("crater radius_m must be finite and > 0, got {0}")]
    BadRadius(f32),
    /// Depth, rim height, or central peak parameters are invalid.
    #[error("crater depth/rim invalid: {0}")]
    BadDepth(String),
    /// Ejecta blanket parameters are invalid.
    #[error("crater ejecta invalid: {0}")]
    BadEjecta(String),
    /// Scorch radius or strength is invalid.
    #[error("crater scorch invalid: {0}")]
    BadScorch(String),
    /// Material layer index, radius, or strength is invalid.
    #[error("crater material invalid: {0}")]
    BadMaterial(String),
    /// Foliage clearing or blowdown parameters are invalid.
    #[error("crater foliage invalid: {0}")]
    BadFoliage(String),
    /// Grass clearing parameters are invalid.
    #[error("crater grass invalid: {0}")]
    BadGrass(String),
    /// Maximum recorded crater count reached.
    #[error("terrain already holds {MAX_RECORDED_CRATERS} craters")]
    TooMany,
    /// A carve is still in progress (cannot save an incomplete snapshot).
    #[error("crater carve still in progress ({pending} crater(s) pending)")]
    CarveInProgress {
        /// Pending craters still carving.
        pending: usize,
    },
    /// Saved aftermath blob failed to encode or decode.
    #[error("crater state decode failed: {0}")]
    Decode(String),
    /// Saved aftermath version does not match [`CRATER_STATE_FORMAT_VERSION`].
    #[error("unsupported crater state version {found} (expected {CRATER_STATE_FORMAT_VERSION})")]
    BadVersion {
        /// Version stored in the blob.
        found: u32,
    },
    /// Saved aftermath does not match the target terrain's grid or world mapping.
    #[error("crater state does not match target terrain: {0}")]
    Mismatch(String),
}

impl CraterError {
    /// Stable lowercase agent error code (`book/agents/terrain-crater.md`).
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::BadCenter(_) => "crater_bad_center",
            Self::BadRadius(_) => "crater_bad_radius",
            Self::BadDepth(_) => "crater_bad_depth",
            Self::BadEjecta(_) => "crater_bad_ejecta",
            Self::BadScorch(_) => "crater_bad_scorch",
            Self::BadMaterial(_) => "crater_bad_material",
            Self::BadFoliage(_) => "crater_bad_foliage",
            Self::BadGrass(_) => "crater_bad_grass",
            Self::TooMany => "crater_too_many",
            Self::CarveInProgress { .. } => "crater_carve_in_progress",
            Self::Decode(_) => "crater_state_decode",
            Self::BadVersion { .. } => "crater_state_version",
            Self::Mismatch(_) => "crater_state_mismatch",
        }
    }
}

/// Parameters of one runtime impact crater.
///
/// Every physical dimension and effect radius is a caller-supplied parameter. Use
/// [`ImpactCraterParams::from_diameter`] to initialize physically proportioned defaults from a
/// center point and rim-to-rim diameter, then override any field as needed.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ImpactCraterParams {
    /// World `(x, z)` impact center, meters.
    pub center: [f32; 2],
    /// Rim-crest radius, meters (> 0; diameter = `2 * radius_m`).
    pub radius_m: f32,
    /// Depth of the bowl center below pre-impact ground, meters (>= 0).
    pub depth_m: f32,
    /// Height of the raised rim crest above pre-impact ground, meters (>= 0).
    pub rim_height_m: f32,
    /// Outer extent of the ejecta blanket in multiples of `radius_m` (> 1).
    pub ejecta_extent: f32,
    /// Power-law decay exponent `k` of the ejecta blanket `(R / r)^k` (> 0).
    pub ejecta_falloff: f32,
    /// Optional Gaussian central rebound peak height above the bowl floor, meters (>= 0).
    pub central_peak_m: f32,
    /// Gaussian width of the central peak as a fraction of `radius_m` (> 0).
    pub central_peak_radius_frac: f32,
    /// Deterministic azimuthal rim-irregularity amplitude (`0..=0.5`, 0 = circular).
    pub rim_noise_amplitude: f32,
    /// Deterministic seed for rim irregularity and radial foliage blowdown jitter.
    pub seed: u64,
    /// Radius of the scorch albedo-darkening disc, meters (0 disables scorch).
    pub scorch_radius_m: f32,
    /// Peak scorch darkening strength (`0..=1`).
    pub scorch_strength: f32,
    /// Optional terrain material layer painted across the crater bowl and inner rim.
    pub crater_material_layer: Option<u32>,
    /// Radius of the interior crater material override, meters (>= 0).
    pub crater_material_radius_m: f32,
    /// Peak coverage of the interior crater material (`0..=1`).
    pub crater_material_strength: f32,
    /// Optional terrain material layer painted across the raised rim and ejecta blanket.
    pub ejecta_material_layer: Option<u32>,
    /// Outer radius of the ejecta material blend, meters (>= 0).
    pub ejecta_material_radius_m: f32,
    /// Peak coverage of the ejecta material at the rim crest (`0..=1`).
    pub ejecta_material_strength: f32,
    /// Radius inside which scatter foliage instances are completely removed, meters (>= 0).
    pub foliage_clear_radius_m: f32,
    /// Outer radius of the radial foliage blowdown ring, meters (`>= foliage_clear_radius_m`).
    pub foliage_blowdown_radius_m: f32,
    /// Fraction of `[foliage_clear_radius_m, foliage_blowdown_radius_m]` held at peak flatten
    /// tilt before smoothstep taper back to upright (`0..=1`).
    pub foliage_blowdown_full_frac: f32,
    /// Peak tilt from vertical (radians, `0..=FRAC_PI_2`) for radially flattened foliage.
    pub foliage_blowdown_tilt_rad: f32,
    /// Extra base sink as a fraction of instance height when flattened (`0..=0.5`).
    pub foliage_blowdown_sink: f32,
    /// Inner radius where grass density is cleared to zero, meters (>= 0).
    pub grass_clear_radius_m: f32,
    /// Feather width outside `grass_clear_radius_m` where grass blends back in, meters (>= 0).
    pub grass_feather_m: f32,
}

impl Default for ImpactCraterParams {
    fn default() -> Self {
        Self::from_diameter([0.0, 0.0], 20.0)
    }
}

impl ImpactCraterParams {
    /// Builds simple-crater defaults scaled proportionally from a center `(x, z)` and rim-crest
    /// diameter `diameter_m` (Melosh 1989 ch. 8; Pike 1977 `d/D = 0.2`, `h/D = 0.04`; McGetchin,
    /// Settle & Head 1973 `r^-3` ejecta blanket).
    #[must_use]
    pub fn from_diameter(center: [f32; 2], diameter_m: f32) -> Self {
        let radius_m = diameter_m * 0.5;
        Self {
            center,
            radius_m,
            depth_m: diameter_m * 0.20,
            rim_height_m: diameter_m * 0.04,
            ejecta_extent: 2.5,
            ejecta_falloff: 3.0,
            central_peak_m: 0.0,
            central_peak_radius_frac: 0.12,
            rim_noise_amplitude: 0.10,
            seed: 1,
            scorch_radius_m: radius_m * 1.40,
            scorch_strength: 0.90,
            crater_material_layer: None,
            crater_material_radius_m: radius_m * 1.10,
            crater_material_strength: 1.0,
            ejecta_material_layer: None,
            ejecta_material_radius_m: radius_m * 2.20,
            ejecta_material_strength: 0.75,
            foliage_clear_radius_m: radius_m * 1.05,
            foliage_blowdown_radius_m: radius_m * 2.50,
            foliage_blowdown_full_frac: 0.45,
            foliage_blowdown_tilt_rad: 1.42,
            foliage_blowdown_sink: 0.15,
            grass_clear_radius_m: radius_m * 1.35,
            grass_feather_m: radius_m * 0.35,
        }
    }

    /// Rim-crest diameter (`2 * radius_m`), meters.
    #[must_use]
    pub fn diameter_m(&self) -> f32 {
        self.radius_m * 2.0
    }

    /// Validates all parameters against finite and physical bounds.
    ///
    /// # Errors
    ///
    /// Returns [`CraterError`] naming the first invalid parameter.
    pub fn validate(&self) -> Result<(), CraterError> {
        if !self.center[0].is_finite() || !self.center[1].is_finite() {
            return Err(CraterError::BadCenter(self.center));
        }
        if !self.radius_m.is_finite() || self.radius_m <= 0.0 {
            return Err(CraterError::BadRadius(self.radius_m));
        }
        if !self.depth_m.is_finite() || self.depth_m < 0.0 {
            return Err(CraterError::BadDepth(format!(
                "depth_m must be finite and >= 0, got {}",
                self.depth_m
            )));
        }
        if !self.rim_height_m.is_finite() || self.rim_height_m < 0.0 {
            return Err(CraterError::BadDepth(format!(
                "rim_height_m must be finite and >= 0, got {}",
                self.rim_height_m
            )));
        }
        if !self.central_peak_m.is_finite() || self.central_peak_m < 0.0 {
            return Err(CraterError::BadDepth(format!(
                "central_peak_m must be finite and >= 0, got {}",
                self.central_peak_m
            )));
        }
        if !self.central_peak_radius_frac.is_finite() || self.central_peak_radius_frac <= 0.0 {
            return Err(CraterError::BadDepth(format!(
                "central_peak_radius_frac must be finite and > 0, got {}",
                self.central_peak_radius_frac
            )));
        }
        if !self.ejecta_extent.is_finite() || self.ejecta_extent <= 1.0 {
            return Err(CraterError::BadEjecta(format!(
                "ejecta_extent must be finite and > 1, got {}",
                self.ejecta_extent
            )));
        }
        if !self.ejecta_falloff.is_finite() || self.ejecta_falloff <= 0.0 {
            return Err(CraterError::BadEjecta(format!(
                "ejecta_falloff must be finite and > 0, got {}",
                self.ejecta_falloff
            )));
        }
        if !self.rim_noise_amplitude.is_finite() || !(0.0..=0.5).contains(&self.rim_noise_amplitude) {
            return Err(CraterError::BadEjecta(format!(
                "rim_noise_amplitude must be in 0..=0.5, got {}",
                self.rim_noise_amplitude
            )));
        }
        if !self.scorch_radius_m.is_finite() || self.scorch_radius_m < 0.0 {
            return Err(CraterError::BadScorch(format!(
                "scorch_radius_m must be finite and >= 0, got {}",
                self.scorch_radius_m
            )));
        }
        if !self.scorch_strength.is_finite() || !(0.0..=1.0).contains(&self.scorch_strength) {
            return Err(CraterError::BadScorch(format!(
                "scorch_strength must be in 0..=1, got {}",
                self.scorch_strength
            )));
        }
        for (name, layer) in [
            ("crater_material_layer", self.crater_material_layer),
            ("ejecta_material_layer", self.ejecta_material_layer),
        ] {
            if let Some(idx) = layer
                && idx as usize >= MAX_LAYERS
            {
                return Err(CraterError::BadMaterial(format!(
                    "{name} {idx} exceeds max layers ({MAX_LAYERS})"
                )));
            }
        }
        if !self.crater_material_radius_m.is_finite() || self.crater_material_radius_m < 0.0 {
            return Err(CraterError::BadMaterial(format!(
                "crater_material_radius_m must be finite and >= 0, got {}",
                self.crater_material_radius_m
            )));
        }
        if !self.crater_material_strength.is_finite() || !(0.0..=1.0).contains(&self.crater_material_strength)
        {
            return Err(CraterError::BadMaterial(format!(
                "crater_material_strength must be in 0..=1, got {}",
                self.crater_material_strength
            )));
        }
        if !self.ejecta_material_radius_m.is_finite() || self.ejecta_material_radius_m < 0.0 {
            return Err(CraterError::BadMaterial(format!(
                "ejecta_material_radius_m must be finite and >= 0, got {}",
                self.ejecta_material_radius_m
            )));
        }
        if !self.ejecta_material_strength.is_finite() || !(0.0..=1.0).contains(&self.ejecta_material_strength)
        {
            return Err(CraterError::BadMaterial(format!(
                "ejecta_material_strength must be in 0..=1, got {}",
                self.ejecta_material_strength
            )));
        }
        if !self.foliage_clear_radius_m.is_finite() || self.foliage_clear_radius_m < 0.0 {
            return Err(CraterError::BadFoliage(format!(
                "foliage_clear_radius_m must be finite and >= 0, got {}",
                self.foliage_clear_radius_m
            )));
        }
        if !self.foliage_blowdown_radius_m.is_finite()
            || self.foliage_blowdown_radius_m < self.foliage_clear_radius_m
        {
            return Err(CraterError::BadFoliage(format!(
                "foliage_blowdown_radius_m ({}) must be finite and >= foliage_clear_radius_m ({})",
                self.foliage_blowdown_radius_m, self.foliage_clear_radius_m
            )));
        }
        if !self.foliage_blowdown_full_frac.is_finite()
            || !(0.0..=1.0).contains(&self.foliage_blowdown_full_frac)
        {
            return Err(CraterError::BadFoliage(format!(
                "foliage_blowdown_full_frac must be in 0..=1, got {}",
                self.foliage_blowdown_full_frac
            )));
        }
        if !self.foliage_blowdown_tilt_rad.is_finite()
            || !(0.0..=FRAC_PI_2).contains(&self.foliage_blowdown_tilt_rad)
        {
            return Err(CraterError::BadFoliage(format!(
                "foliage_blowdown_tilt_rad must be in 0..=PI/2, got {}",
                self.foliage_blowdown_tilt_rad
            )));
        }
        if !self.foliage_blowdown_sink.is_finite() || !(0.0..=0.5).contains(&self.foliage_blowdown_sink) {
            return Err(CraterError::BadFoliage(format!(
                "foliage_blowdown_sink must be in 0..=0.5, got {}",
                self.foliage_blowdown_sink
            )));
        }
        if !self.grass_clear_radius_m.is_finite() || self.grass_clear_radius_m < 0.0 {
            return Err(CraterError::BadGrass(format!(
                "grass_clear_radius_m must be finite and >= 0, got {}",
                self.grass_clear_radius_m
            )));
        }
        if !self.grass_feather_m.is_finite() || self.grass_feather_m < 0.0 {
            return Err(CraterError::BadGrass(format!(
                "grass_feather_m must be finite and >= 0, got {}",
                self.grass_feather_m
            )));
        }
        Ok(())
    }

    /// Maximum world radius over which the heightfield changes, meters (accounting for rim noise).
    #[must_use]
    pub fn height_reach_m(&self) -> f32 {
        let base = if self.rim_height_m > 0.0 {
            self.radius_m * self.ejecta_extent
        } else {
            self.radius_m
        };
        base * (1.0 + self.rim_noise_amplitude)
    }

    /// Maximum world radius over which material paint changes, meters.
    #[must_use]
    pub fn material_reach_m(&self) -> f32 {
        let mut reach = 0.0f32;
        if self.crater_material_layer.is_some() && self.crater_material_strength > 0.0 {
            reach = reach.max(self.crater_material_radius_m * (1.0 + self.rim_noise_amplitude));
        }
        if self.ejecta_material_layer.is_some() && self.ejecta_material_strength > 0.0 {
            reach = reach.max(self.ejecta_material_radius_m * (1.0 + self.rim_noise_amplitude));
        }
        reach
    }

    /// Maximum world radius over which heights or material paint change, meters.
    #[must_use]
    pub fn grid_reach_m(&self) -> f32 {
        self.height_reach_m().max(self.material_reach_m())
    }

    /// Sample rectangle on `map` covering [`Self::grid_reach_m`], clamped to the map.
    #[must_use]
    pub fn dirty_rect(&self, map: &TerrainMap) -> DirtyRect {
        let reach = self.grid_reach_m();
        if reach <= 0.0 {
            return DirtyRect {
                col_start: 0,
                col_end: 0,
                row_start: 0,
                row_end: 0,
            };
        }
        let min = [self.center[0] - reach, self.center[1] - reach];
        let max = [self.center[0] + reach, self.center[1] + reach];
        map.sample_rect(min, max)
    }

    /// Height delta (meters, negative inside the bowl, positive on the rim and ejecta blanket) at
    /// world `(x, z)`.
    #[must_use]
    pub fn displacement_at(&self, x: f32, z: f32) -> f32 {
        let prepared = PreparedCrater::new(*self);
        let dx = x - self.center[0];
        let dz = z - self.center[1];
        let dist_sq = dx * dx + dz * dz;
        if dist_sq >= prepared.height_reach_sq {
            return 0.0;
        }
        let dist = dist_sq.sqrt();
        let inv_dist = if dist > 1e-6 { 1.0 / dist } else { 0.0 };
        let scale = prepared.radius_scale_dir(dx, dz, inv_dist);
        prepared.displacement_with_scale(dist, scale)
    }

    /// Evaluates the crater interior and ejecta material layer coverages (`0..=1`) at world `(x, z)`.
    ///
    /// Returns `(interior_coverage, ejecta_coverage)`.
    #[must_use]
    pub fn material_coverage_at(&self, x: f32, z: f32) -> (f32, f32) {
        let prepared = PreparedCrater::new(*self);
        let dx = x - self.center[0];
        let dz = z - self.center[1];
        let dist_sq = dx * dx + dz * dz;
        if dist_sq >= prepared.material_reach_sq {
            return (0.0, 0.0);
        }
        let dist = dist_sq.sqrt();
        let inv_dist = if dist > 1e-6 { 1.0 / dist } else { 0.0 };
        let scale = prepared.radius_scale_dir(dx, dz, inv_dist);
        prepared.material_with_scale(dist, scale)
    }

    /// Builds the [`ScorchMark`] for this crater, or `None` when scorch is disabled.
    #[must_use]
    pub fn scorch_mark(&self) -> Option<ScorchMark> {
        (self.scorch_radius_m > 0.0 && self.scorch_strength > 0.0).then_some(ScorchMark {
            center: self.center,
            radius: self.scorch_radius_m,
            strength: self.scorch_strength,
        })
    }

    /// Builds the [`CraterFoliageZone`] for this crater, or `None` when both clearing and blowdown
    /// are zero.
    #[must_use]
    pub fn foliage_zone(&self) -> Option<CraterFoliageZone> {
        let active = self.foliage_clear_radius_m > 0.0
            || (self.foliage_blowdown_radius_m > self.foliage_clear_radius_m
                && self.foliage_blowdown_tilt_rad > 0.0);
        active.then_some(CraterFoliageZone {
            center: self.center,
            clear_radius_m: self.foliage_clear_radius_m,
            blowdown_radius_m: self.foliage_blowdown_radius_m,
            full_frac: self.foliage_blowdown_full_frac,
            max_tilt_rad: self.foliage_blowdown_tilt_rad,
            blowdown_sink: self.foliage_blowdown_sink,
            seed: self.seed,
        })
    }

    /// Builds the [`CraterGrassClear`] for this crater, or `None` when grass clearing is disabled.
    #[must_use]
    pub fn grass_clear(&self) -> Option<CraterGrassClear> {
        let total = self.grass_clear_radius_m + self.grass_feather_m;
        (total > 0.0).then_some(CraterGrassClear {
            center: self.center,
            clear_radius_m: self.grass_clear_radius_m,
            feather_m: self.grass_feather_m,
        })
    }

    /// Computes the world pose for a box-shaped body of dimensions `[length, width, height]`
    /// resting inside the crater floor buried by `burial_fraction` (`0.5` = half-buried).
    ///
    /// `floor_y` is the carved terrain height at [`Self::center`] (for example
    /// `map.sample_bilinear(params.center[0], params.center[1])` after carving, or
    /// `pre_impact_y - depth_m + central_peak_m`). Orientation uses deterministic Euler angles
    /// (`det_quat_from_yaw_pitch_roll`) so poses match across platforms.
    #[must_use]
    pub fn buried_body_pose(
        &self,
        floor_y: f32,
        body_size_m: [f32; 3],
        burial_fraction: f32,
        pitch_rad: f32,
        roll_rad: f32,
        yaw_rad: f32,
    ) -> BuriedBodyPose {
        let burial = burial_fraction.clamp(0.0, 1.0);
        let height = body_size_m[2].max(0.0);
        let half_h = height * 0.5;
        // burial = 0.0 => bottom sits on floor_y; burial = 0.5 => center sits on floor_y;
        // burial = 1.0 => top sits flush with floor_y.
        let center_y = floor_y + half_h * (1.0 - 2.0 * burial);
        let rotation = det_quat_from_yaw_pitch_roll(yaw_rad, pitch_rad, roll_rad);
        BuriedBodyPose {
            translation: [self.center[0], center_y, self.center[1]],
            rotation: rotation.to_array(),
            body_size_m,
            burial_fraction: burial,
            crater_floor_y: floor_y,
            body_bottom_y: center_y - half_h,
            body_top_y: center_y + half_h,
            protruding_height_m: (center_y + half_h - floor_y).max(0.0),
        }
    }
}

/// Resting pose of an impactor body embedded in a crater floor ([`ImpactCraterParams::buried_body_pose`]).
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct BuriedBodyPose {
    /// World center position `[x, y, z]`, meters.
    pub translation: [f32; 3],
    /// Orientation quaternion `[x, y, z, w]`.
    pub rotation: [f32; 4],
    /// Body dimensions `[length, width, height]`, meters.
    pub body_size_m: [f32; 3],
    /// Fraction of body height buried below `crater_floor_y` (`0..=1`).
    pub burial_fraction: f32,
    /// Terrain height at the crater floor center, meters.
    pub crater_floor_y: f32,
    /// Unrotated bottom elevation of the body, meters.
    pub body_bottom_y: f32,
    /// Unrotated top elevation of the body, meters.
    pub body_top_y: f32,
    /// Height protruding above `crater_floor_y`, meters.
    pub protruding_height_m: f32,
}

/// One crater's effect on scatter foliage (removal inside the inner radius and radial outward
/// flattening across the blowdown ring).
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct CraterFoliageZone {
    /// World XZ impact center, meters.
    pub center: [f32; 2],
    /// Instances at distance `<= clear_radius_m` are removed, meters.
    pub clear_radius_m: f32,
    /// Outer radius of the radial blowdown ring, meters.
    pub blowdown_radius_m: f32,
    /// Fraction of `[clear_radius_m, blowdown_radius_m]` held at peak flatten tilt before taper.
    pub full_frac: f32,
    /// Peak tilt from vertical (radians, `0..=FRAC_PI_2`).
    pub max_tilt_rad: f32,
    /// Extra base sink fraction of instance height when flattened (`0..=0.5`).
    pub blowdown_sink: f32,
    /// Deterministic seed for per-instance azimuthal/tilt variation.
    pub seed: u64,
}

/// Outcome of evaluating active [`CraterFoliageZone`]s at one scatter instance.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum CraterFoliageEffect {
    /// Instance is untouched by any crater zone.
    None,
    /// Instance lies inside a crater's removal radius and must be omitted.
    Remove,
    /// Instance lies inside a radial blowdown ring and is flattened outward.
    Flatten {
        /// Unit horizontal outward fall direction `[dx, dz]`.
        outward_xz: [f32; 2],
        /// Tilt angle away from vertical/normal, radians (`0..=FRAC_PI_2`).
        tilt_rad: f32,
        /// Normalized blowdown strength (`0..=1`).
        weight: f32,
        /// Extra base sink fraction of instance height.
        extra_sink: f32,
    },
}

impl CraterFoliageZone {
    /// World radius touched by this zone (`clear_radius_m.max(blowdown_radius_m)`).
    #[must_use]
    pub fn reach_m(&self) -> f32 {
        self.clear_radius_m.max(self.blowdown_radius_m)
    }
}

/// Evaluates all active [`CraterFoliageZone`]s at world `(x, z)` for an instance with stable key
/// `instance_key`.
///
/// Removal takes precedence over flattening. Multiple overlapping blowdown rings combine via
/// vector sum of outward tilt impulses clamped to the strongest zone's maximum tilt, keeping the
/// result smooth and deterministic.
#[must_use]
pub fn evaluate_crater_foliage(
    zones: &[CraterFoliageZone],
    x: f32,
    z: f32,
    instance_key: u64,
) -> CraterFoliageEffect {
    if zones.is_empty() {
        return CraterFoliageEffect::None;
    }
    let mut vec_x = 0.0f32;
    let mut vec_z = 0.0f32;
    let mut max_tilt_cap = 0.0f32;
    let mut max_weight = 0.0f32;
    let mut max_sink = 0.0f32;
    let mut any_blowdown = false;

    for zone in zones {
        let dx = x - zone.center[0];
        let dz = z - zone.center[1];
        let dist_sq = dx * dx + dz * dz;
        if zone.clear_radius_m > 0.0 && dist_sq <= zone.clear_radius_m * zone.clear_radius_m {
            return CraterFoliageEffect::Remove;
        }
        if zone.blowdown_radius_m <= zone.clear_radius_m || zone.max_tilt_rad <= 0.0 {
            continue;
        }
        if dist_sq >= zone.blowdown_radius_m * zone.blowdown_radius_m {
            continue;
        }
        let dist = dist_sq.sqrt();
        let span = (zone.blowdown_radius_m - zone.clear_radius_m).max(1e-4);
        let u = ((dist - zone.clear_radius_m) / span).clamp(0.0, 1.0);
        let w = if u <= zone.full_frac {
            1.0
        } else {
            let t = (u - zone.full_frac) / (1.0 - zone.full_frac).max(1e-4);
            1.0 - smoothstep_f32(0.0, 1.0, t)
        };
        if w <= 1e-4 {
            continue;
        }
        let (base_dx, base_dz) = if dist > 1e-4 {
            (dx / dist, dz / dist)
        } else {
            (1.0, 0.0)
        };
        // Small deterministic per-instance angular and tilt jitter (±7° azimuth, ±6% tilt).
        let h = splitmix64(zone.seed ^ instance_key ^ 0x517c_c1b7_2722_0a95);
        let u_ang = ((h & 0xFFFF) as f32 / 65535.0) * 2.0 - 1.0;
        let u_tilt = (((h >> 16) & 0xFFFF) as f32 / 65535.0) * 2.0 - 1.0;
        let (js, jc) = det_sin_cos(u_ang * 0.12);
        let dir_x = base_dx * jc - base_dz * js;
        let dir_z = base_dx * js + base_dz * jc;
        let tilt = (w * zone.max_tilt_rad * (1.0 + 0.06 * u_tilt)).clamp(0.0, FRAC_PI_2);
        vec_x += dir_x * tilt;
        vec_z += dir_z * tilt;
        max_tilt_cap = max_tilt_cap.max(zone.max_tilt_rad);
        max_weight = max_weight.max(w);
        max_sink = max_sink.max(w * zone.blowdown_sink);
        any_blowdown = true;
    }

    if !any_blowdown {
        return CraterFoliageEffect::None;
    }
    let mag = (vec_x * vec_x + vec_z * vec_z).sqrt();
    if mag <= 1e-4 {
        return CraterFoliageEffect::None;
    }
    CraterFoliageEffect::Flatten {
        outward_xz: [vec_x / mag, vec_z / mag],
        tilt_rad: mag.min(max_tilt_cap).min(FRAC_PI_2),
        weight: max_weight,
        extra_sink: max_sink,
    }
}

/// Computes the flattened instance up axis aligned along the local ground surface tangent in the
/// outward radial direction `outward_xz`.
#[must_use]
pub fn flattened_up_axis(ground_normal: [f32; 3], outward_xz: [f32; 2], tilt_rad: f32) -> [f32; 3] {
    let n = Vec3::from_array(ground_normal).normalize_or(Vec3::Y);
    let raw_out = Vec3::new(outward_xz[0], 0.0, outward_xz[1]);
    let proj = raw_out - n * raw_out.dot(n);
    let tangent = proj.normalize_or(Vec3::new(outward_xz[0], 0.0, outward_xz[1]).normalize_or(Vec3::X));
    let (s, c) = det_sin_cos(tilt_rad.clamp(0.0, FRAC_PI_2));
    (n * c + tangent * s).normalize_or(tangent).to_array()
}

/// One crater's grass-density clearing zone.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct CraterGrassClear {
    /// World XZ impact center, meters.
    pub center: [f32; 2],
    /// Inner radius cleared to density 0, meters.
    pub clear_radius_m: f32,
    /// Outer smooth feather width, meters.
    pub feather_m: f32,
}

impl CraterGrassClear {
    /// Applies this clearing circle to an optional persistent [`GrassDensityPaint`] and live
    /// [`TerrainGrassHandle`].
    pub fn apply(
        &self,
        world_width: f32,
        paint: Option<&mut GrassDensityPaint>,
        handle: Option<&TerrainGrassHandle>,
    ) {
        let total_radius = self.clear_radius_m + self.feather_m;
        if total_radius <= 0.0 {
            return;
        }
        if let Some(paint) = paint {
            let hardness = (self.clear_radius_m / total_radius).clamp(0.0, 1.0);
            let stroke = GrassDensityStroke {
                path: vec![self.center],
                radius_m: total_radius,
                hardness,
                strength: 1.0,
                target: 0.0,
            };
            let _ = paint.stroke(&stroke, world_width);
        }
        if let Some(handle) = handle {
            if self.clear_radius_m > 0.0 {
                handle.scale_density(self.center[0], self.center[1], self.clear_radius_m, 0.0);
            }
            if self.feather_m > 0.0 {
                handle.scale_density(
                    self.center[0],
                    self.center[1],
                    self.clear_radius_m + self.feather_m * 0.5,
                    0.35,
                );
            }
        }
    }
}

/// Metadata recorded once a crater is enqueued/applied.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AppliedCraterRecord {
    /// Stable monotonically increasing crater id (1-based).
    pub id: u64,
    /// Parameters used to carve the crater.
    pub params: ImpactCraterParams,
    /// Sample rectangle `[col_start, row_start, col_end, row_end)` touched on the height/paint grid.
    pub rect: [u32; 4],
    /// Pre-impact terrain height at `params.center`, meters.
    pub pre_impact_y: f32,
    /// Expected post-impact floor height at `params.center`, meters.
    pub floor_y: f32,
    /// Expected post-impact rim crest elevation (`pre_impact_y + rim_height_m`), meters.
    pub rim_y: f32,
}

/// Shared handle connecting gameplay / [`TerrainCraters`] to a boxed [`crate::TerrainSharedDraw`]'s
/// GPU scorch uniform (ADR-15936).
#[derive(Resource, Clone, Debug, Default)]
pub struct TerrainScorchHandle(Arc<Mutex<ScorchShared>>);

#[derive(Debug, Default)]
struct ScorchShared {
    list: ScorchList,
    generation: u64,
    linked: bool,
}

impl TerrainScorchHandle {
    pub(crate) fn linked() -> Self {
        let handle = Self::default();
        handle.lock().linked = true;
        handle
    }

    fn lock(&self) -> MutexGuard<'_, ScorchShared> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether a [`crate::TerrainSharedDraw`] polls this handle.
    #[must_use]
    pub fn is_linked(&self) -> bool {
        self.lock().linked
    }

    /// Appends one scorch mark (dropping the oldest past [`MAX_SCORCH_MARKS`]) and bumps the
    /// generation so the draw uploads it on its next prepare.
    pub fn push(&self, mark: ScorchMark) {
        let mut shared = self.lock();
        shared.list.push(mark);
        shared.generation += 1;
    }

    /// Replaces the full scorch list and bumps the generation.
    pub fn set_list(&self, list: ScorchList) {
        let mut shared = self.lock();
        shared.list = list;
        shared.generation += 1;
    }

    /// Clears all scorch marks and bumps the generation.
    pub fn clear(&self) {
        let mut shared = self.lock();
        if !shared.list.marks.is_empty() {
            shared.list.marks.clear();
            shared.generation += 1;
        }
    }

    /// Current scorch list snapshot.
    #[must_use]
    pub fn list(&self) -> ScorchList {
        self.lock().list.clone()
    }

    /// Current generation counter.
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.lock().generation
    }

    pub(crate) fn snapshot(&self) -> (u64, ScorchList) {
        let shared = self.lock();
        (shared.generation, shared.list.clone())
    }
}

/// One dirty-rect paint band queued for [`crate::TerrainSharedDraw`]'s GPU splat textures.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PaintPatchOp {
    /// Partial update over `rect` using the supplied layer-weight map snapshot's rectangle.
    Rect {
        /// Map width in samples.
        map_width: u32,
        /// Map height in samples.
        map_height: u32,
        /// Layer count in the weight map.
        layers: u32,
        /// Dirty rectangle `[col_start, col_end) × [row_start, row_end)`.
        rect: DirtyRect,
        /// Packed RGBA8 weights for layers 0..4 over `rect`, row-major.
        pack0: Vec<[u8; 4]>,
        /// Packed RGBA8 weights for layers 4..8 over `rect`, row-major.
        pack1: Vec<[u8; 4]>,
    },
    /// Replaces the entire painted weight map (`None` removes authored paint).
    Replace(Option<LayerWeightMap>),
}

/// Shared handle queueing runtime painted material-layer dirty rects (or full replacements) to a
/// boxed [`crate::TerrainSharedDraw`] (ADR-15936).
#[derive(Resource, Clone, Debug, Default)]
pub struct TerrainPaintPatches(Arc<Mutex<PaintPatchShared>>);

#[derive(Debug, Default)]
struct PaintPatchShared {
    pending: Vec<PaintPatchOp>,
    generation: u64,
    linked: bool,
}

impl TerrainPaintPatches {
    pub(crate) fn linked() -> Self {
        let handle = Self::default();
        handle.lock().linked = true;
        handle
    }

    fn lock(&self) -> MutexGuard<'_, PaintPatchShared> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether a [`crate::TerrainSharedDraw`] polls this handle.
    #[must_use]
    pub fn is_linked(&self) -> bool {
        self.lock().linked
    }

    /// Queues a dirty rectangle of `paint` for incremental GPU splat upload on the next prepare.
    pub fn push_rect(&self, paint: &LayerWeightMap, rect: DirtyRect) {
        if rect.is_empty() || rect.col_end > paint.width() || rect.row_end > paint.height() {
            return;
        }
        let w = (rect.col_end - rect.col_start) as usize;
        let h = (rect.row_end - rect.row_start) as usize;
        let mut pack0 = Vec::with_capacity(w * h);
        let mut pack1 = Vec::with_capacity(w * h);
        let layers = paint.layers().min(MAX_LAYERS as u32);
        for row in rect.row_start..rect.row_end {
            for col in rect.col_start..rect.col_end {
                let mut p0 = [0u8; 4];
                let mut p1 = [0u8; 4];
                for layer in 0..layers {
                    let v = paint.get(layer, col, row);
                    if layer < 4 {
                        p0[layer as usize] = v;
                    } else {
                        p1[(layer - 4) as usize] = v;
                    }
                }
                pack0.push(p0);
                pack1.push(p1);
            }
        }
        let mut shared = self.lock();
        shared.pending.push(PaintPatchOp::Rect {
            map_width: paint.width(),
            map_height: paint.height(),
            layers: paint.layers(),
            rect,
            pack0,
            pack1,
        });
        shared.generation += 1;
    }

    /// Queues a full replacement of the GPU painted weights (`None` removes them).
    pub fn replace(&self, paint: Option<LayerWeightMap>) {
        let mut shared = self.lock();
        shared.pending.clear();
        shared.pending.push(PaintPatchOp::Replace(paint));
        shared.generation += 1;
    }

    /// Number of queued paint operations waiting for the next draw prepare.
    #[must_use]
    pub fn pending_len(&self) -> usize {
        self.lock().pending.len()
    }

    /// Current generation counter.
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.lock().generation
    }

    pub(crate) fn take_ops(&self) -> Vec<PaintPatchOp> {
        let mut shared = self.lock();
        if shared.pending.is_empty() {
            return Vec::new();
        }
        std::mem::take(&mut shared.pending)
    }
}

/// Active crater carve job being processed in row bands across frames.
#[derive(Clone, Debug)]
struct ActiveCraterJob {
    id: u64,
    params: ImpactCraterParams,
    rect: DirtyRect,
    next_row: u32,
    side_effects_applied: bool,
}

/// Runtime crater manager resource (inserted by [`crate::TerrainPlugin`]).
///
/// Tracks queued frame-budgeted crater carve jobs, completed crater records, scorch marks,
/// foliage zones, and grass clear zones so runtime craters carve without frame hitches and can
/// be saved/reloaded identically via [`TerrainCraterState`].
#[derive(Resource, Debug, Clone)]
pub struct TerrainCraters {
    samples_per_frame: u32,
    next_id: u64,
    queue: VecDeque<ActiveCraterJob>,
    records: Vec<AppliedCraterRecord>,
    scorches: ScorchList,
    foliage_zones: Vec<CraterFoliageZone>,
    grass_clears: Vec<CraterGrassClear>,
    last_frame_samples: u32,
}

impl Default for TerrainCraters {
    fn default() -> Self {
        Self {
            samples_per_frame: DEFAULT_CRATER_SAMPLES_PER_FRAME,
            next_id: 1,
            queue: VecDeque::new(),
            records: Vec::new(),
            scorches: ScorchList::default(),
            foliage_zones: Vec::new(),
            grass_clears: Vec::new(),
            last_frame_samples: 0,
        }
    }
}

impl TerrainCraters {
    /// Sets the maximum height/material samples evaluated per frame (clamped to
    /// `1..=`[`MAX_CRATER_SAMPLES_PER_FRAME`]).
    pub fn set_samples_per_frame(&mut self, samples: u32) {
        self.samples_per_frame = samples.clamp(1, MAX_CRATER_SAMPLES_PER_FRAME);
    }

    /// Maximum samples evaluated per frame.
    #[must_use]
    pub fn samples_per_frame(&self) -> u32 {
        self.samples_per_frame
    }

    /// Number of craters currently queued or mid-carve.
    #[must_use]
    pub fn pending_craters(&self) -> usize {
        self.queue.len()
    }

    /// Total height/paint samples still remaining across queued craters.
    #[must_use]
    pub fn pending_samples(&self) -> u64 {
        self.queue
            .iter()
            .map(|job| {
                let w = u64::from(job.rect.col_end.saturating_sub(job.rect.col_start));
                let rows = u64::from(job.rect.row_end.saturating_sub(job.next_row));
                w * rows
            })
            .sum()
    }

    /// `true` when no crater carve is pending.
    #[must_use]
    pub fn is_idle(&self) -> bool {
        self.queue.is_empty()
    }

    /// Samples evaluated on the most recent frame.
    #[must_use]
    pub fn last_frame_samples(&self) -> u32 {
        self.last_frame_samples
    }

    /// Recorded craters (completed and in-flight, in application order).
    #[must_use]
    pub fn records(&self) -> &[AppliedCraterRecord] {
        &self.records
    }

    /// Active scorch list maintained by runtime craters.
    #[must_use]
    pub fn scorches(&self) -> &ScorchList {
        &self.scorches
    }

    /// Active scatter foliage removal and radial blowdown zones.
    #[must_use]
    pub fn foliage_zones(&self) -> &[CraterFoliageZone] {
        &self.foliage_zones
    }

    /// Active grass clearing circles.
    #[must_use]
    pub fn grass_clears(&self) -> &[CraterGrassClear] {
        &self.grass_clears
    }

    /// Validates `params` against `terrain` and enqueues a runtime crater carve job.
    ///
    /// Returns the created [`AppliedCraterRecord`]. The terrain itself is carved incrementally by
    /// [`step_terrain_craters`] (or immediately by [`carve_crater_immediate`]).
    ///
    /// # Errors
    ///
    /// Returns [`CraterError`] if `params` is invalid, references a material layer outside
    /// `terrain.layers`, or exceeds [`MAX_RECORDED_CRATERS`].
    pub fn enqueue(
        &mut self,
        terrain: &Terrain,
        params: ImpactCraterParams,
    ) -> Result<AppliedCraterRecord, CraterError> {
        params.validate()?;
        validate_material_layers(&params, terrain.layers.count())?;
        if self.records.len() >= MAX_RECORDED_CRATERS {
            return Err(CraterError::TooMany);
        }
        let rect = params.dirty_rect(&terrain.map);
        let pre_impact_y = terrain.map.sample_bilinear(params.center[0], params.center[1]);
        let floor_y = pre_impact_y - params.depth_m + params.central_peak_m;
        let rim_y = pre_impact_y + params.rim_height_m;
        let id = self.next_id;
        self.next_id += 1;
        let record = AppliedCraterRecord {
            id,
            params,
            rect: [rect.col_start, rect.row_start, rect.col_end, rect.row_end],
            pre_impact_y,
            floor_y,
            rim_y,
        };
        self.records.push(record.clone());
        self.queue.push_back(ActiveCraterJob {
            id,
            params,
            rect,
            next_row: rect.row_start,
            side_effects_applied: false,
        });
        Ok(record)
    }

    /// Captures the complete aftermath state of `terrain` and optional `paint` into a deterministic,
    /// serializable [`TerrainCraterState`].
    ///
    /// # Errors
    ///
    /// Returns [`CraterError::CarveInProgress`] while any crater carve is still pending.
    pub fn snapshot_state(
        &self,
        terrain: &Terrain,
        paint: Option<&LayerWeightMap>,
    ) -> Result<TerrainCraterState, CraterError> {
        if !self.queue.is_empty() {
            return Err(CraterError::CarveInProgress {
                pending: self.queue.len(),
            });
        }
        let map = &terrain.map;
        let target = PatchTarget::of(map);
        let mut height_patches = Vec::with_capacity(self.records.len());
        let mut paint_patches = Vec::new();
        let layer_count = paint.map_or(terrain.layers.count() as u32, LayerWeightMap::layers);

        for rec in &self.records {
            let rect = DirtyRect {
                col_start: rec.rect[0],
                row_start: rec.rect[1],
                col_end: rec.rect[2],
                row_end: rec.rect[3],
            };
            if rect.is_empty() || rect.col_end > map.width() || rect.row_end > map.height() {
                continue;
            }
            let w = rect.col_end - rect.col_start;
            let h = rect.row_end - rect.row_start;
            let mut samples = Vec::with_capacity((w * h) as usize);
            let stride = map.width() as usize;
            for row in rect.row_start..rect.row_end {
                let base = row as usize * stride;
                for col in rect.col_start..rect.col_end {
                    samples.push(target.quantize(map.height_at_index(base + col as usize)));
                }
            }
            height_patches.push(SavedHeightPatch {
                col: rect.col_start,
                row: rect.row_start,
                width: w,
                height: h,
                samples,
            });

            if let Some(paint) = paint {
                let mut weights = Vec::with_capacity((w * h * paint.layers()) as usize);
                for layer in 0..paint.layers() {
                    for row in rect.row_start..rect.row_end {
                        for col in rect.col_start..rect.col_end {
                            weights.push(paint.get(layer, col, row));
                        }
                    }
                }
                paint_patches.push(SavedPaintPatch {
                    col: rect.col_start,
                    row: rect.row_start,
                    width: w,
                    height: h,
                    layers: paint.layers(),
                    weights,
                });
            }
        }

        Ok(TerrainCraterState {
            version: CRATER_STATE_FORMAT_VERSION,
            map_width: map.width(),
            map_height: map.height(),
            world_width: map.world_width(),
            world_depth: map.world_depth(),
            height_scale: map.height_scale(),
            height_offset: map.height_offset(),
            grid_origin: map.grid_origin(),
            height_patches,
            layer_count,
            paint_patches,
            scorches: self.scorches.clone(),
            foliage_zones: self.foliage_zones.clone(),
            grass_clears: self.grass_clears.clone(),
            craters: self.records.clone(),
        })
    }

    /// Resets recorded crater history and pending jobs (used before restoring a saved state).
    pub fn clear(&mut self) {
        self.queue.clear();
        self.records.clear();
        self.scorches.marks.clear();
        self.foliage_zones.clear();
        self.grass_clears.clear();
        self.last_frame_samples = 0;
        self.next_id = 1;
    }
}

/// One saved 16-bit quantized height rectangle inside [`TerrainCraterState`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedHeightPatch {
    /// First sample column.
    pub col: u32,
    /// First sample row.
    pub row: u32,
    /// Columns in the patch.
    pub width: u32,
    /// Rows in the patch.
    pub height: u32,
    /// `width × height` quantized 16-bit samples, row-major.
    pub samples: Vec<u16>,
}

/// One saved material-layer weight rectangle inside [`TerrainCraterState`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedPaintPatch {
    /// First sample column.
    pub col: u32,
    /// First sample row.
    pub row: u32,
    /// Columns in the patch.
    pub width: u32,
    /// Rows in the patch.
    pub height: u32,
    /// Layer planes stored (`1..=MAX_LAYERS`).
    pub layers: u32,
    /// `layers` planes of `width × height` weights (`0..=255`), layer-major then row-major.
    pub weights: Vec<u8>,
}

/// Complete serialized aftermath of one or more runtime impact craters (ADR-15936).
///
/// Reloading this state onto the same base terrain restores heights, painted material weights,
/// scorch marks, scatter foliage clearing/blowdown zones, and grass clearing bit-for-bit.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TerrainCraterState {
    /// Format version ([`CRATER_STATE_FORMAT_VERSION`]).
    pub version: u32,
    /// Target heightfield sample columns.
    pub map_width: u32,
    /// Target heightfield sample rows.
    pub map_height: u32,
    /// Target world width along X, meters.
    pub world_width: f32,
    /// Target world depth along Z, meters.
    pub world_depth: f32,
    /// Target height scale, meters.
    pub height_scale: f32,
    /// Target height offset, meters.
    pub height_offset: f32,
    /// Target grid origin `[x, z]`, meters.
    pub grid_origin: [f32; 2],
    /// Quantized 16-bit height patches, in application order.
    pub height_patches: Vec<SavedHeightPatch>,
    /// Material layer count of the terrain.
    pub layer_count: u32,
    /// Painted material layer weight patches, in application order.
    pub paint_patches: Vec<SavedPaintPatch>,
    /// Active scorch marks.
    pub scorches: ScorchList,
    /// Active scatter foliage removal and radial blowdown zones.
    pub foliage_zones: Vec<CraterFoliageZone>,
    /// Active grass clearing circles.
    pub grass_clears: Vec<CraterGrassClear>,
    /// Full crater records in application order.
    pub craters: Vec<AppliedCraterRecord>,
}

impl TerrainCraterState {
    /// Encodes the aftermath state with magic header and versioned postcard body.
    ///
    /// # Errors
    ///
    /// Returns [`CraterError::Decode`] if serialization fails.
    pub fn to_bytes(&self) -> Result<Vec<u8>, CraterError> {
        let mut out = Vec::with_capacity(8);
        out.extend_from_slice(CRATER_STATE_MAGIC);
        out.extend_from_slice(&self.version.to_le_bytes());
        let body = postcard::to_allocvec(self).map_err(|e| CraterError::Decode(e.to_string()))?;
        out.extend_from_slice(&body);
        Ok(out)
    }

    /// Decodes and validates a blob written by [`Self::to_bytes`].
    ///
    /// # Errors
    ///
    /// Returns [`CraterError::Decode`] or [`CraterError::BadVersion`] for malformed, oversized,
    /// or unsupported blobs.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, CraterError> {
        if bytes.len() as u64 > MAX_CRATER_STATE_BYTES {
            return Err(CraterError::Decode(format!(
                "blob size {} exceeds {MAX_CRATER_STATE_BYTES} byte limit",
                bytes.len()
            )));
        }
        if bytes.len() < 8 || &bytes[0..4] != CRATER_STATE_MAGIC {
            return Err(CraterError::Decode("missing RGCR magic header".into()));
        }
        let header_version = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
        if header_version != CRATER_STATE_FORMAT_VERSION {
            return Err(CraterError::BadVersion {
                found: header_version,
            });
        }
        let state: Self =
            postcard::from_bytes(&bytes[8..]).map_err(|e| CraterError::Decode(e.to_string()))?;
        if state.version != CRATER_STATE_FORMAT_VERSION {
            return Err(CraterError::BadVersion { found: state.version });
        }
        state.validate_self()?;
        Ok(state)
    }

    /// Checks internal structural consistency before applying to any terrain.
    fn validate_self(&self) -> Result<(), CraterError> {
        if self.map_width < 2 || self.map_height < 2 {
            return Err(CraterError::Decode(format!(
                "invalid map size {}x{}",
                self.map_width, self.map_height
            )));
        }
        if ![
            self.world_width,
            self.world_depth,
            self.height_scale,
            self.height_offset,
            self.grid_origin[0],
            self.grid_origin[1],
        ]
        .iter()
        .all(|v| v.is_finite())
            || self.world_width <= 0.0
            || self.world_depth <= 0.0
        {
            return Err(CraterError::Decode(
                "non-finite or non-positive map mapping".into(),
            ));
        }
        if self.craters.len() > MAX_RECORDED_CRATERS {
            return Err(CraterError::Decode(format!(
                "crater count {} exceeds limit {MAX_RECORDED_CRATERS}",
                self.craters.len()
            )));
        }
        if self.scorches.marks.len() > MAX_SCORCH_MARKS {
            return Err(CraterError::Decode(format!(
                "scorch count {} exceeds limit {MAX_SCORCH_MARKS}",
                self.scorches.marks.len()
            )));
        }
        for hp in &self.height_patches {
            let count = u64::from(hp.width) * u64::from(hp.height);
            if count == 0 || count > MAX_SAVED_PATCH_SAMPLES {
                return Err(CraterError::Decode(format!(
                    "height patch {}x{} outside 1..={MAX_SAVED_PATCH_SAMPLES}",
                    hp.width, hp.height
                )));
            }
            if u64::from(hp.col) + u64::from(hp.width) > u64::from(self.map_width)
                || u64::from(hp.row) + u64::from(hp.height) > u64::from(self.map_height)
            {
                return Err(CraterError::Decode("height patch exceeds map bounds".into()));
            }
            if hp.samples.len() as u64 != count {
                return Err(CraterError::Decode(format!(
                    "height patch expected {count} samples, got {}",
                    hp.samples.len()
                )));
            }
        }
        for pp in &self.paint_patches {
            if pp.layers == 0 || pp.layers as usize > MAX_LAYERS {
                return Err(CraterError::Decode(format!(
                    "paint patch layer count {} invalid",
                    pp.layers
                )));
            }
            let samples = u64::from(pp.width) * u64::from(pp.height);
            if samples == 0 || samples > MAX_SAVED_PATCH_SAMPLES {
                return Err(CraterError::Decode(format!(
                    "paint patch {}x{} outside 1..={MAX_SAVED_PATCH_SAMPLES}",
                    pp.width, pp.height
                )));
            }
            if u64::from(pp.col) + u64::from(pp.width) > u64::from(self.map_width)
                || u64::from(pp.row) + u64::from(pp.height) > u64::from(self.map_height)
            {
                return Err(CraterError::Decode("paint patch exceeds map bounds".into()));
            }
            let expected = samples.saturating_mul(u64::from(pp.layers));
            if pp.weights.len() as u64 != expected {
                return Err(CraterError::Decode(format!(
                    "paint patch expected {expected} weights, got {}",
                    pp.weights.len()
                )));
            }
        }
        for rec in &self.craters {
            rec.params.validate()?;
        }
        Ok(())
    }

    /// Checks whether this aftermath state matches `map`'s grid dimensions and world mapping.
    ///
    /// # Errors
    ///
    /// Returns [`CraterError::Mismatch`] if any dimension or mapping parameter differs.
    pub fn check_matches_map(&self, map: &TerrainMap) -> Result<(), CraterError> {
        if self.map_width != map.width() || self.map_height != map.height() {
            return Err(CraterError::Mismatch(format!(
                "saved {}x{} vs terrain {}x{}",
                self.map_width,
                self.map_height,
                map.width(),
                map.height()
            )));
        }
        let close = |a: f32, b: f32| (a - b).abs() <= 1e-4 * (1.0 + a.abs().max(b.abs()));
        if !close(self.world_width, map.world_width())
            || !close(self.world_depth, map.world_depth())
            || !close(self.height_scale, map.height_scale())
            || !close(self.height_offset, map.height_offset())
            || !close(self.grid_origin[0], map.grid_origin()[0])
            || !close(self.grid_origin[1], map.grid_origin()[1])
        {
            return Err(CraterError::Mismatch(
                "world extent, height scale/offset, or grid origin differs from saved state".into(),
            ));
        }
        Ok(())
    }

    /// Deterministic FNV-1a 64-bit digest over the entire aftermath state.
    #[must_use]
    pub fn digest(&self) -> u64 {
        let mut h = 0xcbf2_9ce4_8422_2325u64;
        let mix = |h: &mut u64, bytes: &[u8]| {
            for &b in bytes {
                *h ^= u64::from(b);
                *h = h.wrapping_mul(0x0000_0100_0000_01b3);
            }
        };
        mix(&mut h, CRATER_STATE_MAGIC);
        mix(&mut h, &self.version.to_le_bytes());
        mix(&mut h, &self.map_width.to_le_bytes());
        mix(&mut h, &self.map_height.to_le_bytes());
        for v in [
            self.world_width,
            self.world_depth,
            self.height_scale,
            self.height_offset,
            self.grid_origin[0],
            self.grid_origin[1],
        ] {
            mix(&mut h, &v.to_bits().to_le_bytes());
        }
        mix(&mut h, &(self.height_patches.len() as u64).to_le_bytes());
        for hp in &self.height_patches {
            for v in [hp.col, hp.row, hp.width, hp.height] {
                mix(&mut h, &v.to_le_bytes());
            }
            for &s in &hp.samples {
                mix(&mut h, &s.to_le_bytes());
            }
        }
        mix(&mut h, &self.layer_count.to_le_bytes());
        mix(&mut h, &(self.paint_patches.len() as u64).to_le_bytes());
        for pp in &self.paint_patches {
            for v in [pp.col, pp.row, pp.width, pp.height, pp.layers] {
                mix(&mut h, &v.to_le_bytes());
            }
            mix(&mut h, &pp.weights);
        }
        mix(&mut h, &(self.scorches.marks.len() as u64).to_le_bytes());
        for s in &self.scorches.marks {
            for v in [s.center[0], s.center[1], s.radius, s.strength] {
                mix(&mut h, &v.to_bits().to_le_bytes());
            }
        }
        mix(&mut h, &(self.foliage_zones.len() as u64).to_le_bytes());
        for f in &self.foliage_zones {
            for v in [
                f.center[0],
                f.center[1],
                f.clear_radius_m,
                f.blowdown_radius_m,
                f.full_frac,
                f.max_tilt_rad,
                f.blowdown_sink,
            ] {
                mix(&mut h, &v.to_bits().to_le_bytes());
            }
            mix(&mut h, &f.seed.to_le_bytes());
        }
        mix(&mut h, &(self.grass_clears.len() as u64).to_le_bytes());
        for g in &self.grass_clears {
            for v in [g.center[0], g.center[1], g.clear_radius_m, g.feather_m] {
                mix(&mut h, &v.to_bits().to_le_bytes());
            }
        }
        h
    }
}

/// Applies `state` onto the first terrain entity (lowest entity id) in `world`.
///
/// When `immediate` is `true`, height patches are written directly to the terrain map, pyramid,
/// linked draw, and `TerrainHeightsChanged` messages right away (ready for a fresh demo starting
/// in the aftermath). When `immediate` is `false`, height patches are queued through
/// [`TerrainHeightPatches`] to stream over frames.
///
/// # Errors
///
/// Returns [`CraterError::Mismatch`] if no `Terrain` exists or the saved state's grid/mapping
/// does not match the terrain.
pub fn apply_crater_state(
    world: &mut World,
    state: &TerrainCraterState,
    immediate: bool,
) -> Result<(), CraterError> {
    let _span = tracing::info_span!(
        target: "regia_terrain",
        "terrain.apply_crater_state",
        craters = state.craters.len(),
        immediate
    )
    .entered();
    let entity = {
        let mut q = world.query_filtered::<Entity, With<Terrain>>();
        q.iter(world).min_by_key(|e| e.to_bits())
    }
    .ok_or_else(|| CraterError::Mismatch("no Terrain entity in world".into()))?;

    let (world_width, map_width, map_height, terrain_layers) = {
        let terrain = world
            .get::<Terrain>(entity)
            .ok_or_else(|| CraterError::Mismatch("no Terrain entity in world".into()))?;
        state.check_matches_map(&terrain.map)?;
        (
            terrain.map.world_width(),
            terrain.map.width(),
            terrain.map.height(),
            terrain.layers.count() as u32,
        )
    };

    // 1. Restore material paint patches.
    if !state.paint_patches.is_empty() {
        let layers = state.layer_count.max(terrain_layers).clamp(1, MAX_LAYERS as u32);
        let mut paint = match world
            .get::<TerrainPaint>(entity)
            .map(|p| p.0.clone())
            .filter(|m| m.width() == map_width && m.height() == map_height && m.layers() >= layers)
        {
            Some(existing) => existing,
            None => LayerWeightMap::new(map_width, map_height, layers)
                .map_err(|e| CraterError::Decode(e.to_string()))?,
        };
        for pp in &state.paint_patches {
            let plane_len = pp.width as usize * pp.height as usize;
            let use_layers = pp.layers.min(paint.layers());
            for layer in 0..use_layers {
                let plane = &pp.weights[layer as usize * plane_len..(layer as usize + 1) * plane_len];
                for r in 0..pp.height {
                    for c in 0..pp.width {
                        let w = plane[r as usize * pp.width as usize + c as usize];
                        paint.set(layer, pp.col + c, pp.row + r, w);
                    }
                }
            }
        }
        if let Some(handle) = world.get_resource::<TerrainPaintPatches>().cloned() {
            handle.replace(Some(paint.clone()));
        }
        world.entity_mut(entity).insert(TerrainPaint(paint));
    }

    // 2. Restore scorch marks.
    if let Some(handle) = world.get_resource::<TerrainScorchHandle>().cloned() {
        handle.set_list(state.scorches.clone());
    }

    // 3. Restore grass clearing.
    if !state.grass_clears.is_empty() {
        let grass_handle = world.get_resource::<TerrainGrassHandle>().cloned();
        let mut grass_paint = world.get_mut::<GrassDensityPaint>(entity);
        for gc in &state.grass_clears {
            gc.apply(world_width, grass_paint.as_deref_mut(), grass_handle.as_ref());
        }
    }

    // 5. Restore heights (either immediately or via the runtime patch queue).
    let patches_handle = world.get_resource::<TerrainHeightPatches>().cloned();
    if immediate {
        if let Some(handle) = &patches_handle {
            let saved_budget = handle.budget();
            if handle.target().is_none()
                && let Some(terrain) = world.get::<Terrain>(entity)
            {
                handle.set_target(PatchTarget::of(&terrain.map));
            }
            handle.set_budget(crate::MAX_PATCH_BUDGET);
            for hp in &state.height_patches {
                handle
                    .request_samples(hp.col, hp.row, hp.width, hp.height, hp.samples.clone())
                    .map_err(|e| CraterError::Decode(e.to_string()))?;
            }
            // Apply every queued band immediately to ECS map, pyramid, linked draw, and messages.
            while !handle.is_idle() {
                apply_one_frame_patches_immediate(world, entity, handle);
            }
            handle.set_budget(saved_budget);
        } else {
            // Headless world without TerrainHeightPatches resource: mutate map and pyramid directly.
            let mut changed_msgs = Vec::new();
            let mut generation = 0u64;
            if let Some(mut terrain) = world.get_mut::<Terrain>(entity) {
                let terrain = &mut *terrain;
                let target = PatchTarget::of(&terrain.map);
                for (idx, hp) in state.height_patches.iter().enumerate() {
                    let rect = DirtyRect {
                        col_start: hp.col,
                        col_end: hp.col + hp.width,
                        row_start: hp.row,
                        row_end: hp.row + hp.height,
                    };
                    let band = crate::HeightBand {
                        patch: (idx + 1) as u64,
                        rect,
                        samples: Arc::from(hp.samples.as_slice()),
                        target,
                    };
                    if let Some((lo, hi)) = band.apply(&mut terrain.map) {
                        terrain.minmax.update_region(&terrain.map, &rect);
                        let ([x0, z0], [x1, z1]) = target.footprint(&rect);
                        generation += 1;
                        changed_msgs.push(TerrainHeightsChanged {
                            entity: Some(entity),
                            patch: band.patch,
                            rect,
                            world_min: [x0, lo, z0],
                            world_max: [x1, hi, z1],
                            generation,
                        });
                    }
                }
            }
            if let Some(mut messages) = world.get_resource_mut::<Messages<TerrainHeightsChanged>>() {
                for msg in changed_msgs {
                    messages.write(msg);
                }
            }
        }
    } else if let Some(handle) = &patches_handle {
        if handle.target().is_none()
            && let Some(terrain) = world.get::<Terrain>(entity)
        {
            handle.set_target(PatchTarget::of(&terrain.map));
        }
        for hp in &state.height_patches {
            handle
                .request_samples(hp.col, hp.row, hp.width, hp.height, hp.samples.clone())
                .map_err(|e| CraterError::Decode(e.to_string()))?;
        }
    } else {
        return Err(CraterError::Mismatch(
            "no TerrainHeightPatches resource for streamed reload".into(),
        ));
    }

    // 5. Sync TerrainCraters resource metadata.
    if !world.contains_resource::<TerrainCraters>() {
        world.insert_resource(TerrainCraters::default());
    }
    if let Some(mut craters) = world.get_resource_mut::<TerrainCraters>() {
        craters.clear();
        craters.records = state.craters.clone();
        craters.next_id = state.craters.iter().map(|c| c.id).max().unwrap_or(0) + 1;
        craters.scorches = state.scorches.clone();
        craters.foliage_zones = state.foliage_zones.clone();
        craters.grass_clears = state.grass_clears.clone();
    }

    // 6. Restore foliage zones after height restoration so every re-sat tile sees both new
    //    heights and new blowdown/removal zones in one pass.
    if world.contains_resource::<RuntimeScatter>() {
        let map_snapshot = world.get::<Terrain>(entity).map(|t| t.map.clone());
        if let (Some(map), Some(mut scatter)) = (map_snapshot, world.get_resource_mut::<RuntimeScatter>()) {
            if immediate {
                for hp in &state.height_patches {
                    let rect = DirtyRect {
                        col_start: hp.col,
                        col_end: hp.col + hp.width,
                        row_start: hp.row,
                        row_end: hp.row + hp.height,
                    };
                    scatter.field_mut().heights_changed(&map, &rect);
                }
            }
            scatter
                .field_mut()
                .set_crater_foliage_zones(state.foliage_zones.clone());
            if immediate {
                scatter.field_mut().finish_resit();
            }
        }
    }

    Ok(())
}

/// Immediately carves a crater on the first `Terrain` in `world`, applying all rows, material paint,
/// scorch marks, foliage zones, and grass clears in one synchronous step. Height patches already
/// waiting in [`TerrainHeightPatches`] are applied first, so the crater starts from their ground.
///
/// # Errors
///
/// Returns [`CraterError`] on invalid parameters, missing terrain, or a patch queue bound to a map
/// of another size.
pub fn carve_crater_immediate(
    world: &mut World,
    params: ImpactCraterParams,
) -> Result<AppliedCraterRecord, CraterError> {
    let entity = {
        let mut q = world.query_filtered::<Entity, With<Terrain>>();
        q.iter(world).min_by_key(|e| e.to_bits())
    }
    .ok_or_else(|| CraterError::Mismatch("no Terrain entity in world".into()))?;

    let patches = world.get_resource::<TerrainHeightPatches>().cloned();
    if let Some(target) = patches.as_ref().and_then(TerrainHeightPatches::target)
        && let Some(terrain) = world.get::<Terrain>(entity)
        && [target.width, target.height] != [terrain.map.width(), terrain.map.height()]
    {
        return Err(CraterError::Mismatch(format!(
            "the height patch queue is bound to a {}x{} map, the terrain is {}x{}",
            target.width,
            target.height,
            terrain.map.width(),
            terrain.map.height()
        )));
    }
    if !world.contains_resource::<TerrainCraters>() {
        world.insert_resource(TerrainCraters::default());
    }
    let record = world.resource_scope(|world, mut craters: Mut<TerrainCraters>| {
        let terrain = world
            .get::<Terrain>(entity)
            .ok_or_else(|| CraterError::Mismatch("no Terrain entity in world".into()))?;
        craters.enqueue(terrain, params)
    })?;
    let saved_budget = world.resource::<TerrainCraters>().samples_per_frame();
    world
        .resource_mut::<TerrainCraters>()
        .set_samples_per_frame(MAX_CRATER_SAMPLES_PER_FRAME);

    let saved_patch_budget = patches.as_ref().map(TerrainHeightPatches::budget);
    if let Some(patches) = &patches {
        patches.set_budget(crate::MAX_PATCH_BUDGET);
    }
    let carved = finish_carves(world, entity, patches.as_ref());
    if let (Some(patches), Some(budget)) = (&patches, saved_patch_budget) {
        patches.set_budget(budget);
    }
    world
        .resource_mut::<TerrainCraters>()
        .set_samples_per_frame(saved_budget);
    carved?;

    // Finish any scatter resit tiles queued during the immediate carve.
    if world.contains_resource::<RuntimeScatter>() {
        let map_snapshot = world.get::<Terrain>(entity).map(|t| t.map.clone());
        if let (Some(map), Some(mut scatter)) = (map_snapshot, world.get_resource_mut::<RuntimeScatter>()) {
            let rect = DirtyRect {
                col_start: record.rect[0],
                row_start: record.rect[1],
                col_end: record.rect[2],
                row_end: record.rect[3],
            };
            scatter.field_mut().heights_changed(&map, &rect);
            scatter.field_mut().finish_resit();
        }
    }

    Ok(record)
}

/// Bundled ECS handles polled by [`step_terrain_craters`].
#[derive(SystemParam)]
pub struct CraterStepHandles<'w> {
    craters: Option<ResMut<'w, TerrainCraters>>,
    patches: Option<Res<'w, TerrainHeightPatches>>,
    scorch: Option<Res<'w, TerrainScorchHandle>>,
    paint: Option<Res<'w, TerrainPaintPatches>>,
    grass: Option<Res<'w, TerrainGrassHandle>>,
    scatter: Option<ResMut<'w, RuntimeScatter>>,
}

/// `Update` (chained before [`crate::apply_terrain_height_patches`]): advances queued runtime
/// craters by up to [`TerrainCraters::samples_per_frame`] samples, queuing height bands into
/// [`TerrainHeightPatches`], writing dirty material-paint bands into [`TerrainPaint`] and
/// [`TerrainPaintPatches`], and applying scorch, foliage blowdown, and grass clearing.
///
/// A band is worked out from the terrain's current heights, so it waits while a queued height
/// patch still has samples to write inside it. A host that queues such patches every frame holds
/// the crater back.
#[tracing::instrument(skip_all, target = "regia_terrain")]
pub fn step_terrain_craters(
    mut commands: Commands,
    mut handles: CraterStepHandles<'_>,
    mut terrains: Query<(
        Entity,
        &mut Terrain,
        Option<&mut TerrainPaint>,
        Option<&mut GrassDensityPaint>,
    )>,
) {
    let Some(mut craters) = handles.craters else {
        return;
    };
    if craters.queue.is_empty() {
        craters.last_frame_samples = 0;
        return;
    }
    let Some(target) = terrains.iter().map(|(e, ..)| e).min_by_key(|e| e.to_bits()) else {
        return;
    };
    let Ok((_, mut terrain, mut paint, mut grass_paint)) = terrains.get_mut(target) else {
        return;
    };
    if let Some(patches) = handles.patches.as_deref()
        && patches.target().is_none()
    {
        patches.set_target(PatchTarget::of(&terrain.map));
    }

    let mut budget_left = u64::from(craters.samples_per_frame);
    let mut written_total = 0u32;
    let mut created_paint: Option<LayerWeightMap> = None;

    while let Some(mut job) = craters.queue.pop_front() {
        // Apply once-per-crater side effects on the first frame this crater advances.
        if !job.side_effects_applied {
            apply_crater_side_effects(
                &job.params,
                terrain.map.world_width(),
                &mut craters,
                SideEffectTargets {
                    scorch: handles.scorch.as_deref(),
                    scatter: handles.scatter.as_deref_mut(),
                    grass_paint: grass_paint.as_deref_mut(),
                    grass: handles.grass.as_deref(),
                },
            );
            job.side_effects_applied = true;
        }

        if job.rect.is_empty() || job.next_row >= job.rect.row_end {
            continue;
        }
        let width = job.rect.col_end - job.rect.col_start;
        let rows_left = job.rect.row_end - job.next_row;
        let fit = (budget_left / u64::from(width)).min(u64::from(rows_left)) as u32;
        let rows = if fit == 0 && written_total == 0 { 1 } else { fit };
        if rows == 0 {
            craters.queue.push_front(job);
            break;
        }

        let band_rect = DirtyRect {
            col_start: job.rect.col_start,
            col_end: job.rect.col_end,
            row_start: job.next_row,
            row_end: job.next_row + rows,
        };
        // Painting blends into the live weights, so a band is painted only once its heights are
        // sure to be taken.
        if let Some(patches) = handles.patches.as_deref() {
            let refused = patches.accepts(&band_rect).err();
            if let Some(err) = &refused {
                tracing::warn!(target: "regia_terrain", crater = job.id, "crater height patch refused: {err}");
            }
            if refused.is_some() || patches.overlaps_queued(&band_rect) {
                craters.queue.push_front(job);
                break;
            }
        }
        let wants_paint =
            job.params.crater_material_layer.is_some() || job.params.ejecta_material_layer.is_some();
        let mut paint_map = if wants_paint {
            let layer_count = terrain.layers.count().clamp(1, MAX_LAYERS) as u32;
            if let Some(p) = paint.as_deref_mut() {
                Some(&mut p.0)
            } else {
                if created_paint.is_none() {
                    match LayerWeightMap::new(terrain.map.width(), terrain.map.height(), layer_count) {
                        Ok(map) => created_paint = Some(map),
                        Err(err) => {
                            tracing::warn!(target: "regia_terrain", crater = job.id, "crater paint allocation skipped: {err}");
                        }
                    }
                }
                created_paint.as_mut()
            }
        } else {
            None
        };
        let (band_heights, paint_changed) =
            evaluate_height_and_material_band(&terrain.map, paint_map.as_deref_mut(), &job.params, band_rect);

        if let Some(patches) = handles.patches.as_deref() {
            let patch = HeightPatch {
                col: band_rect.col_start,
                row: band_rect.row_start,
                width,
                height: rows,
                heights: band_heights,
            };
            if let Err(err) = patches.request(patch) {
                tracing::warn!(target: "regia_terrain", crater = job.id, "crater height patch refused: {err}");
                craters.queue.push_front(job);
                break;
            }
        } else {
            let terrain = &mut *terrain;
            let target_map = PatchTarget::of(&terrain.map);
            let stride = terrain.map.width() as usize;
            for (r, row) in (band_rect.row_start..band_rect.row_end).enumerate() {
                for (c, col) in (band_rect.col_start..band_rect.col_end).enumerate() {
                    let q = target_map.quantize(band_heights[r * width as usize + c]);
                    terrain
                        .map
                        .set_height(row as usize * stride + col as usize, target_map.dequantize(q));
                }
            }
            terrain.minmax.update_region(&terrain.map, &band_rect);
        }

        if paint_changed && let (Some(pm), Some(handle)) = (paint_map.as_deref(), handles.paint.as_deref()) {
            handle.push_rect(pm, band_rect);
        }

        job.next_row += rows;
        let samples = rows * width;
        written_total = written_total.saturating_add(samples);
        budget_left = budget_left.saturating_sub(u64::from(samples));
        if job.next_row < job.rect.row_end {
            craters.queue.push_front(job);
            break;
        }
    }

    if let Some(new_paint) = created_paint {
        commands.entity(target).insert(TerrainPaint(new_paint));
    }
    craters.last_frame_samples = written_total;
}

/// Precomputed per-crater trigonometric phases and squared reach bounds so band evaluation avoids
/// per-sample `atan2` and `sin_cos` calls while remaining deterministic across architectures.
#[derive(Clone, Copy)]
struct PreparedCrater {
    params: ImpactCraterParams,
    sp1: f32,
    cp1: f32,
    sp2: f32,
    cp2: f32,
    sp3: f32,
    cp3: f32,
    height_reach_sq: f32,
    material_reach_sq: f32,
    max_reach_sq: f32,
    taper_start: f32,
    inv_radius: f32,
}

impl PreparedCrater {
    #[inline]
    fn new(params: ImpactCraterParams) -> Self {
        let (sp1, cp1, sp2, cp2, sp3, cp3) = if params.rim_noise_amplitude > 0.0 {
            let (s1, c1) = det_sin_cos(phase_from_seed(params.seed, 1));
            let (s2, c2) = det_sin_cos(phase_from_seed(params.seed, 2));
            let (s3, c3) = det_sin_cos(phase_from_seed(params.seed, 3));
            (s1, c1, s2, c2, s3, c3)
        } else {
            (0.0, 1.0, 0.0, 1.0, 0.0, 1.0)
        };
        let hr = params.height_reach_m();
        let mr = params.material_reach_m();
        let height_reach_sq = hr * hr;
        let material_reach_sq = mr * mr;
        Self {
            params,
            sp1,
            cp1,
            sp2,
            cp2,
            sp3,
            cp3,
            height_reach_sq,
            material_reach_sq,
            max_reach_sq: height_reach_sq.max(material_reach_sq),
            taper_start: 1.0 + 0.6 * (params.ejecta_extent - 1.0),
            inv_radius: 1.0 / params.radius_m.max(1e-6),
        }
    }

    #[inline]
    fn radius_scale_dir(&self, dx: f32, dz: f32, inv_dist: f32) -> f32 {
        if self.params.rim_noise_amplitude <= 0.0 || inv_dist <= 0.0 {
            return 1.0;
        }
        // Derive harmonics 2*theta, 3*theta, 5*theta directly from (cos theta, sin theta) via
        // Chebyshev angle-addition identities, eliminating per-sample atan2 and sin_cos calls.
        let c = dx * inv_dist;
        let s = dz * inv_dist;
        let c2 = c * c - s * s;
        let s2 = 2.0 * c * s;
        let c3 = c2 * c - s2 * s;
        let s3 = s2 * c + c2 * s;
        let c5 = c3 * c2 - s3 * s2;
        let s5 = s3 * c2 + c3 * s2;
        let h1 = s2 * self.cp1 + c2 * self.sp1;
        let h2 = s3 * self.cp2 + c3 * self.sp2;
        let h3 = s5 * self.cp3 + c5 * self.sp3;
        (1.0 + self.params.rim_noise_amplitude * (0.50 * h1 + 0.32 * h2 + 0.18 * h3)).max(0.25)
    }

    #[inline]
    fn displacement_with_scale(&self, dist: f32, scale: f32) -> f32 {
        let t = (dist * self.inv_radius) / scale;
        if t >= self.params.ejecta_extent {
            return 0.0;
        }
        let mut delta = if t <= 1.0 {
            -self.params.depth_m + (self.params.depth_m + self.params.rim_height_m) * t * t
        } else if self.params.rim_height_m > 0.0 {
            let taper = 1.0 - smoothstep_f32(self.taper_start, self.params.ejecta_extent, t);
            let k = self.params.ejecta_falloff;
            let decay = if k == 3.0 {
                let inv = 1.0 / t;
                inv * inv * inv
            } else if k == 2.0 {
                let inv = 1.0 / t;
                inv * inv
            } else {
                det_powf(t, -k)
            };
            self.params.rim_height_m * decay * taper
        } else {
            0.0
        };
        if self.params.central_peak_m > 0.0 && t <= 1.0 {
            let q = t / self.params.central_peak_radius_frac.max(1e-3);
            delta += self.params.central_peak_m * det_powf(2.0, -q * q * LOG2_E);
        }
        delta
    }

    #[inline]
    fn material_with_scale(&self, dist: f32, scale: f32) -> (f32, f32) {
        let eff_dist = dist / scale;
        let interior = if self.params.crater_material_layer.is_some()
            && self.params.crater_material_strength > 0.0
            && self.params.crater_material_radius_m > 0.0
        {
            let r_in = self.params.crater_material_radius_m;
            if eff_dist >= r_in {
                0.0
            } else {
                let w = 1.0 - smoothstep_f32(r_in * 0.70, r_in, eff_dist);
                (w * self.params.crater_material_strength).clamp(0.0, 1.0)
            }
        } else {
            0.0
        };
        let ejecta = if self.params.ejecta_material_layer.is_some()
            && self.params.ejecta_material_strength > 0.0
            && self.params.ejecta_material_radius_m > 0.0
        {
            let r_out = self.params.ejecta_material_radius_m;
            if eff_dist >= r_out {
                0.0
            } else {
                let inner_ramp = smoothstep_f32(self.params.radius_m * 0.65, self.params.radius_m, eff_dist);
                let outer_fade = 1.0 - smoothstep_f32(self.params.radius_m, r_out, eff_dist);
                (inner_ramp * outer_fade * self.params.ejecta_material_strength).clamp(0.0, 1.0)
            }
        } else {
            0.0
        };
        (interior, ejecta)
    }
}

/// Evaluates one row band of crater height displacements and optional material weights in a single
/// fused pass, returning `(heights, paint_changed)`.
fn evaluate_height_and_material_band(
    map: &TerrainMap,
    mut paint: Option<&mut LayerWeightMap>,
    params: &ImpactCraterParams,
    band_rect: DirtyRect,
) -> (Vec<f32>, bool) {
    let w = (band_rect.col_end - band_rect.col_start) as usize;
    let h = (band_rect.row_end - band_rect.row_start) as usize;
    let stride = map.width() as usize;
    let prepared = PreparedCrater::new(*params);
    let mut out = Vec::with_capacity(w * h);
    let mut col_dx = Vec::with_capacity(w);
    for col in band_rect.col_start..band_rect.col_end {
        col_dx.push(map.sample_to_world(col, band_rect.row_start)[0] - params.center[0]);
    }
    let layers = paint.as_deref().map_or(0, LayerWeightMap::layers);
    let mut any_paint_changed = false;

    for row in band_rect.row_start..band_rect.row_end {
        let base = row as usize * stride;
        let dz = map.sample_to_world(band_rect.col_start, row)[1] - params.center[1];
        let dz_sq = dz * dz;
        for (c, &dx) in col_dx.iter().enumerate() {
            let col = band_rect.col_start + c as u32;
            let old = map.height_at_index(base + col as usize);
            let dist_sq = dx * dx + dz_sq;
            if dist_sq >= prepared.max_reach_sq {
                out.push(old);
                continue;
            }
            let dist = dist_sq.sqrt();
            let inv_dist = if dist > 1e-6 { 1.0 / dist } else { 0.0 };
            let scale = prepared.radius_scale_dir(dx, dz, inv_dist);
            let delta = if dist_sq < prepared.height_reach_sq {
                prepared.displacement_with_scale(dist, scale)
            } else {
                0.0
            };
            out.push(old + delta);

            if dist_sq < prepared.material_reach_sq
                && let Some(paint_map) = paint.as_deref_mut()
            {
                let (c_in, c_ej) = prepared.material_with_scale(dist, scale);
                if c_in > 0.0 || c_ej > 0.0 {
                    let total_add = (c_in + c_ej).min(1.0);
                    let keep = 1.0 - total_add;
                    for layer in 0..layers {
                        let prev_u8 = paint_map.get(layer, col, row);
                        let mut add = 0.0f32;
                        if params.crater_material_layer == Some(layer) {
                            add += c_in;
                        }
                        if params.ejecta_material_layer == Some(layer) {
                            add += c_ej;
                        }
                        let next = (f32::from(prev_u8) * keep + add.min(1.0) * 255.0)
                            .round()
                            .clamp(0.0, 255.0) as u8;
                        if next != prev_u8 {
                            paint_map.set(layer, col, row, next);
                            any_paint_changed = true;
                        }
                    }
                }
            }
        }
    }
    (out, any_paint_changed)
}

struct SideEffectTargets<'a> {
    scorch: Option<&'a TerrainScorchHandle>,
    scatter: Option<&'a mut RuntimeScatter>,
    grass_paint: Option<&'a mut GrassDensityPaint>,
    grass: Option<&'a TerrainGrassHandle>,
}

fn apply_crater_side_effects(
    params: &ImpactCraterParams,
    world_width: f32,
    craters: &mut TerrainCraters,
    targets: SideEffectTargets<'_>,
) {
    if let Some(mark) = params.scorch_mark() {
        craters.scorches.push(mark);
        if let Some(handle) = targets.scorch {
            handle.set_list(craters.scorches.clone());
        }
    }
    if let Some(zone) = params.foliage_zone() {
        craters.foliage_zones.push(zone);
        if let Some(scatter) = targets.scatter {
            scatter.field_mut().add_crater_foliage_zone(zone);
        }
    }
    if let Some(gc) = params.grass_clear() {
        craters.grass_clears.push(gc);
        gc.apply(world_width, targets.grass_paint, targets.grass);
    }
}

/// Steps every queued crater to its end, applying the height patches between the steps.
fn finish_carves(
    world: &mut World,
    entity: Entity,
    patches: Option<&TerrainHeightPatches>,
) -> Result<(), CraterError> {
    loop {
        while let Some(patches) = patches
            && !patches.is_idle()
        {
            apply_one_frame_patches_immediate(world, entity, patches);
        }
        if world.resource::<TerrainCraters>().is_idle() {
            return Ok(());
        }
        step_craters_world_once(world, entity)?;
    }
}

/// Helper used by [`carve_crater_immediate`] to advance one crater step directly on a `&mut World`:
/// as many whole rows as one height patch may hold.
fn step_craters_world_once(world: &mut World, entity: Entity) -> Result<(), CraterError> {
    let mut job = {
        let mut craters = world.resource_mut::<TerrainCraters>();
        let Some(job) = craters.queue.pop_front() else {
            return Ok(());
        };
        job
    };
    let (world_width, map_snapshot, layer_count) = {
        let Some(terrain) = world.get::<Terrain>(entity) else {
            return Ok(());
        };
        (
            terrain.map.world_width(),
            terrain.map.clone(),
            terrain.layers.count().clamp(1, MAX_LAYERS) as u32,
        )
    };
    if !job.side_effects_applied {
        let scorch_handle = world.get_resource::<TerrainScorchHandle>().cloned();
        let grass_handle = world.get_resource::<TerrainGrassHandle>().cloned();
        if let Some(mark) = job.params.scorch_mark() {
            let mut craters = world.resource_mut::<TerrainCraters>();
            craters.scorches.push(mark);
            if let Some(h) = scorch_handle.as_ref() {
                h.set_list(craters.scorches.clone());
            }
        }
        if let Some(zone) = job.params.foliage_zone() {
            world.resource_mut::<TerrainCraters>().foliage_zones.push(zone);
            if let Some(mut scatter) = world.get_resource_mut::<RuntimeScatter>() {
                scatter.field_mut().add_crater_foliage_zone(zone);
            }
        }
        if let Some(gc) = job.params.grass_clear() {
            world.resource_mut::<TerrainCraters>().grass_clears.push(gc);
            let mut grass_paint = world.get_mut::<GrassDensityPaint>(entity);
            gc.apply(world_width, grass_paint.as_deref_mut(), grass_handle.as_ref());
        }
        job.side_effects_applied = true;
    }

    if job.rect.is_empty() || job.next_row >= job.rect.row_end {
        return Ok(());
    }
    let width = job.rect.col_end - job.rect.col_start;
    let patch_rows = (crate::MAX_PATCH_SAMPLES / u64::from(width)).max(1);
    let rows = u64::from(job.rect.row_end - job.next_row).min(patch_rows) as u32;
    let band_rect = DirtyRect {
        col_start: job.rect.col_start,
        col_end: job.rect.col_end,
        row_start: job.next_row,
        row_end: job.next_row + rows,
    };
    let wants_paint =
        job.params.crater_material_layer.is_some() || job.params.ejecta_material_layer.is_some();
    if wants_paint && world.get::<TerrainPaint>(entity).is_none() {
        match LayerWeightMap::new(map_snapshot.width(), map_snapshot.height(), layer_count) {
            Ok(fresh) => {
                world.entity_mut(entity).insert(TerrainPaint(fresh));
            }
            Err(err) => {
                tracing::warn!(target: "regia_terrain", crater = job.id, "crater paint allocation skipped: {err}");
            }
        }
    }
    let (band_heights, paint_changed) = if wants_paint {
        if let Some(mut paint) = world.get_mut::<TerrainPaint>(entity) {
            evaluate_height_and_material_band(&map_snapshot, Some(&mut paint.0), &job.params, band_rect)
        } else {
            evaluate_height_and_material_band(&map_snapshot, None, &job.params, band_rect)
        }
    } else {
        evaluate_height_and_material_band(&map_snapshot, None, &job.params, band_rect)
    };
    if paint_changed
        && let Some(paint_handle) = world.get_resource::<TerrainPaintPatches>().cloned()
        && let Some(paint) = world.get::<TerrainPaint>(entity)
    {
        paint_handle.push_rect(&paint.0, band_rect);
    }

    if let Some(patches) = world.get_resource::<TerrainHeightPatches>().cloned() {
        if patches.target().is_none() {
            patches.set_target(PatchTarget::of(&map_snapshot));
        }
        patches
            .request(HeightPatch {
                col: band_rect.col_start,
                row: band_rect.row_start,
                width,
                height: rows,
                heights: band_heights,
            })
            .map_err(|e| CraterError::Mismatch(format!("the height patch was refused: {e}")))?;
    } else if let Some(mut terrain) = world.get_mut::<Terrain>(entity) {
        let terrain = &mut *terrain;
        let target_map = PatchTarget::of(&terrain.map);
        let stride = terrain.map.width() as usize;
        let (mut lo, mut hi) = (f32::INFINITY, f32::NEG_INFINITY);
        for (r, row) in (band_rect.row_start..band_rect.row_end).enumerate() {
            for (c, col) in (band_rect.col_start..band_rect.col_end).enumerate() {
                let idx = row as usize * stride + col as usize;
                let old = terrain.map.height_at_index(idx);
                let q = target_map.quantize(band_heights[r * width as usize + c]);
                let new = target_map.dequantize(q);
                lo = lo.min(old).min(new);
                hi = hi.max(old).max(new);
                terrain.map.set_height(idx, new);
            }
        }
        terrain.minmax.update_region(&terrain.map, &band_rect);
        let ([x0, z0], [x1, z1]) = target_map.footprint(&band_rect);
        if let Some(mut messages) = world.get_resource_mut::<Messages<TerrainHeightsChanged>>() {
            messages.write(TerrainHeightsChanged {
                entity: Some(entity),
                patch: job.id,
                rect: band_rect,
                world_min: [x0, lo, z0],
                world_max: [x1, hi, z1],
                generation: job.id,
            });
        }
    }
    let mut craters = world.resource_mut::<TerrainCraters>();
    craters.last_frame_samples = width * rows;
    job.next_row += rows;
    if job.next_row < job.rect.row_end {
        craters.queue.push_front(job);
    }
    Ok(())
}

/// Applies one frame's height bands immediately onto `entity` and emits `TerrainHeightsChanged`.
fn apply_one_frame_patches_immediate(world: &mut World, entity: Entity, handle: &TerrainHeightPatches) {
    let bands = handle.take_frame();
    if bands.is_empty() {
        return;
    }
    let generation_base = handle.state().generation - bands.len() as u64;
    let mut msgs = Vec::with_capacity(bands.len());
    for (i, band) in bands.iter().enumerate() {
        let mut extent = None;
        if let Some(mut terrain) = world.get_mut::<Terrain>(entity) {
            let terrain = &mut *terrain;
            extent = band.apply(&mut terrain.map);
            if extent.is_some() {
                terrain.minmax.update_region(&terrain.map, &band.rect);
            }
        }
        if let Some(mut edits) = world.get_mut::<TerrainEdits>(entity) {
            edits.take_draw_dirty();
        }
        let (lo, hi) = extent.unwrap_or((0.0, 0.0));
        let ([x0, z0], [x1, z1]) = band.target.footprint(&band.rect);
        msgs.push(TerrainHeightsChanged {
            entity: Some(entity),
            patch: band.patch,
            rect: band.rect,
            world_min: [x0, lo, z0],
            world_max: [x1, hi, z1],
            generation: generation_base + i as u64 + 1,
        });
    }
    if let Some(mut messages) = world.get_resource_mut::<Messages<TerrainHeightsChanged>>() {
        for msg in msgs {
            messages.write(msg);
        }
    }
}

fn validate_material_layers(params: &ImpactCraterParams, count: usize) -> Result<(), CraterError> {
    for (name, layer) in [
        ("crater_material_layer", params.crater_material_layer),
        ("ejecta_material_layer", params.ejecta_material_layer),
    ] {
        if let Some(idx) = layer
            && idx as usize >= count
        {
            return Err(CraterError::BadMaterial(format!(
                "{name} {idx} out of range for terrain with {count} layer(s)"
            )));
        }
    }
    Ok(())
}

#[inline]
fn smoothstep_f32(edge0: f32, edge1: f32, x: f32) -> f32 {
    if edge1 <= edge0 {
        return if x >= edge1 { 1.0 } else { 0.0 };
    }
    let t = ((x - edge0) / (edge1 - edge0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

#[inline]
fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

#[inline]
fn phase_from_seed(seed: u64, salt: u64) -> f32 {
    let h = splitmix64(seed ^ salt.wrapping_mul(0x9e37_79b9_7f4a_7c15));
    ((h >> 40) as f32 / (1u64 << 24) as f32) * TAU
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CdlodConfig, LayerDesc, TerrainLayers};

    fn test_terrain(n: u32, world: f32) -> Terrain {
        let hf = regia_asset::Heightfield {
            width: n,
            height: n,
            samples: vec![32768; (n * n) as usize],
        };
        let layers = TerrainLayers {
            layers: vec![
                LayerDesc {
                    name: "forest".into(),
                    ..LayerDesc::ground()
                },
                LayerDesc {
                    name: "charred".into(),
                    ..LayerDesc::ground()
                },
                LayerDesc {
                    name: "ejecta".into(),
                    ..LayerDesc::ground()
                },
            ],
            ..TerrainLayers::default()
        };
        Terrain::new(&hf, world, 100.0, -50.0, CdlodConfig::default(), 4, layers).expect("terrain")
    }

    /// An immediate carve wider than one height patch is written whole.
    #[test]
    fn an_immediate_carve_larger_than_one_patch_is_written() {
        let mut world = World::new();
        world.insert_resource(TerrainHeightPatches::default());
        let entity = world.spawn(test_terrain(2_049, 100.0)).id();
        let record = carve_crater_immediate(&mut world, ImpactCraterParams::from_diameter([0.0, 0.0], 90.0))
            .expect("carve");
        assert_eq!(record.rect, [0, 0, 2_049, 2_049], "covers the whole map");
        let centre = |world: &World| {
            let map = &world.get::<Terrain>(entity).expect("terrain").map;
            map.sample_bilinear(0.0, 0.0)
        };
        assert!(centre(&world) < -10.0, "carved to {}", centre(&world));
    }

    /// An immediate carve made while height patches wait starts from the ground they leave.
    #[test]
    fn an_immediate_carve_follows_the_waiting_patches() {
        let mut world = World::new();
        let patches = TerrainHeightPatches::default();
        world.insert_resource(patches.clone());
        let terrain = test_terrain(65, 100.0);
        patches.set_target(PatchTarget::of(&terrain.map));
        patches
            .request_samples(0, 0, 65, 65, vec![45_875; 65 * 65])
            .expect("raise to 20 m");
        let entity = world.spawn(terrain).id();
        let crater = ImpactCraterParams::from_diameter([0.0, 0.0], 40.0);
        carve_crater_immediate(&mut world, crater).expect("carve");
        let map = &world.get::<Terrain>(entity).expect("terrain").map;
        let want = 20.0 + crater.displacement_at(0.0, 0.0);
        let got = map.sample_bilinear(0.0, 0.0);
        assert!((got - want).abs() < 0.01, "centre {got}, want {want}");
    }

    /// A patch queue still bound to another map refuses the carve; the call reports it and
    /// records no crater.
    #[test]
    fn an_immediate_carve_reports_a_queue_of_another_map() {
        let mut world = World::new();
        let patches = TerrainHeightPatches::default();
        patches.set_target(PatchTarget::of(&test_terrain(33, 100.0).map));
        world.insert_resource(patches);
        world.insert_resource(TerrainCraters::default());
        world.spawn(test_terrain(65, 100.0));
        let err = carve_crater_immediate(&mut world, ImpactCraterParams::from_diameter([0.0, 0.0], 40.0))
            .expect_err("wrong map");
        assert_eq!(err.code(), "crater_state_mismatch");
        let craters = world.resource::<TerrainCraters>();
        assert!(craters.is_idle() && craters.records().is_empty());
    }

    #[test]
    fn profile_has_bowl_raised_rim_and_tapered_ejecta() {
        let mut p = ImpactCraterParams::from_diameter([0.0, 0.0], 90.0);
        p.rim_noise_amplitude = 0.0;
        p.validate().expect("valid");
        assert!((p.radius_m - 45.0).abs() < 1e-5);
        assert!((p.depth_m - 18.0).abs() < 1e-5);
        assert!((p.rim_height_m - 3.6).abs() < 1e-5);
        // Center is full depth.
        assert!((p.displacement_at(0.0, 0.0) + 18.0).abs() < 1e-4);
        // Rim crest is +rim_height_m.
        assert!((p.displacement_at(45.0, 0.0) - 3.6).abs() < 1e-4);
        // Ejecta blanket is positive just outside the rim and decays smoothly to 0.
        let near_ej = p.displacement_at(55.0, 0.0);
        let mid_ej = p.displacement_at(80.0, 0.0);
        assert!(near_ej > mid_ej && mid_ej > 0.0, "{near_ej} > {mid_ej} > 0");
        // Smooth zero at ejecta_extent * radius_m = 112.5 m.
        assert_eq!(p.displacement_at(112.5, 0.0), 0.0);
        assert_eq!(p.displacement_at(200.0, 0.0), 0.0);
    }

    #[test]
    fn validation_rejects_bad_parameters_with_stable_codes() {
        let check = |mutate: fn(&mut ImpactCraterParams), code: &str| {
            let mut p = ImpactCraterParams::from_diameter([0.0, 0.0], 40.0);
            mutate(&mut p);
            assert_eq!(p.validate().expect_err("rejected").code(), code);
        };
        check(|p| p.center = [f32::NAN, 0.0], "crater_bad_center");
        check(|p| p.radius_m = 0.0, "crater_bad_radius");
        check(|p| p.depth_m = -1.0, "crater_bad_depth");
        check(|p| p.rim_height_m = f32::INFINITY, "crater_bad_depth");
        check(|p| p.ejecta_extent = 1.0, "crater_bad_ejecta");
        check(|p| p.rim_noise_amplitude = 0.8, "crater_bad_ejecta");
        check(|p| p.scorch_strength = 1.5, "crater_bad_scorch");
        check(|p| p.crater_material_layer = Some(99), "crater_bad_material");
        check(|p| p.foliage_blowdown_radius_m = 1.0, "crater_bad_foliage");
        check(|p| p.foliage_blowdown_tilt_rad = 3.0, "crater_bad_foliage");
        check(|p| p.grass_feather_m = -0.5, "crater_bad_grass");
    }

    #[test]
    fn foliage_zone_removes_inside_and_flattens_radially_outward() {
        let p = ImpactCraterParams::from_diameter([10.0, -20.0], 90.0);
        let zone = p.foliage_zone().expect("zone");
        // Inside clear radius (47.25 m): removed.
        assert_eq!(
            evaluate_crater_foliage(&[zone], 10.0, -20.0, 1),
            CraterFoliageEffect::Remove
        );
        assert_eq!(
            evaluate_crater_foliage(&[zone], 10.0 + 40.0, -20.0, 2),
            CraterFoliageEffect::Remove
        );
        // Inside radial blowdown ring (at +X = +60 m from center): flattened roughly along +X.
        match evaluate_crater_foliage(&[zone], 10.0 + 60.0, -20.0, 3) {
            CraterFoliageEffect::Flatten {
                outward_xz,
                tilt_rad,
                weight,
                ..
            } => {
                assert!(outward_xz[0] > 0.95, "points outward +X: {outward_xz:?}");
                assert!(tilt_rad > 1.2, "strongly flattened: {tilt_rad}");
                assert!((weight - 1.0).abs() < 1e-4, "full zone weight: {weight}");
            }
            other => panic!("expected Flatten, got {other:?}"),
        }
        // Tapered zone near outer ring edge has smaller tilt than inner ring.
        let outer = evaluate_crater_foliage(&[zone], 10.0 + 105.0, -20.0, 4);
        match outer {
            CraterFoliageEffect::Flatten { tilt_rad, weight, .. } => {
                assert!(weight < 0.5 && tilt_rad < 0.8, "{weight} {tilt_rad}");
            }
            other => panic!("expected tapered Flatten, got {other:?}"),
        }
        // Outside blowdown radius (112.5 m): untouched.
        assert_eq!(
            evaluate_crater_foliage(&[zone], 10.0 + 120.0, -20.0, 5),
            CraterFoliageEffect::None
        );
    }

    #[test]
    fn buried_body_pose_half_buries_parameterized_box() {
        let p = ImpactCraterParams::from_diameter([25.0, -15.0], 90.0);
        let floor_y = -18.0;
        let pose = p.buried_body_pose(floor_y, [13.0, 4.7, 5.5], 0.5, 0.1, -0.05, 0.4);
        assert_eq!(pose.translation[0], 25.0);
        assert_eq!(pose.translation[2], -15.0);
        assert!((pose.translation[1] - floor_y).abs() < 1e-5, "center at floor");
        assert!(
            (pose.protruding_height_m - 2.75).abs() < 1e-5,
            "half height protrudes"
        );
        assert!((pose.body_bottom_y - (floor_y - 2.75)).abs() < 1e-5);
    }

    #[test]
    fn budgeted_carving_matches_single_frame_bit_for_bit_and_round_trips_state() {
        let run_with_budget = |budget: u32| -> (Vec<f32>, LayerWeightMap, TerrainCraterState, usize) {
            let mut app = App::new();
            app.add_plugins(crate::TerrainPlugin);
            app.world_mut().spawn((
                test_terrain(257, 512.0),
                GrassDensityPaint::new(64).expect("grass"),
            ));
            let mut params = ImpactCraterParams::from_diameter([20.0, -10.0], 90.0);
            params.crater_material_layer = Some(1);
            params.ejecta_material_layer = Some(2);
            {
                let mut q = app.world_mut().query::<&Terrain>();
                let terrain = q.single(app.world()).expect("terrain").clone();
                let mut craters = app.world_mut().resource_mut::<TerrainCraters>();
                craters.set_samples_per_frame(budget);
                craters.enqueue(&terrain, params).expect("enqueue");
            }
            app.world_mut()
                .resource_mut::<TerrainHeightPatches>()
                .set_budget(budget);
            let mut frames = 0;
            loop {
                app.update();
                frames += 1;
                let done = app.world().resource::<TerrainCraters>().is_idle()
                    && app.world().resource::<TerrainHeightPatches>().is_idle();
                if done {
                    break;
                }
                assert!(frames < 200, "carve did not converge");
            }
            let mut q = app.world_mut().query::<(&Terrain, &TerrainPaint)>();
            let (terrain, paint) = q.single(app.world()).expect("terrain + paint");
            let state = app
                .world()
                .resource::<TerrainCraters>()
                .snapshot_state(terrain, Some(&paint.0))
                .expect("snapshot");
            (terrain.map.heights().to_vec(), paint.0.clone(), state, frames)
        };

        let (h_fast, p_fast, s_fast, f_fast) = run_with_budget(262_144);
        let (h_spread, p_spread, s_spread, f_spread) = run_with_budget(4_096);
        assert_eq!(f_fast, 1, "large budget finishes in one frame");
        assert!(f_spread > 3, "tight budget spreads over frames: {f_spread}");
        assert_eq!(h_fast, h_spread, "heights identical regardless of budget");
        assert_eq!(p_fast, p_spread, "material paint identical regardless of budget");
        assert_eq!(s_fast.digest(), s_spread.digest(), "state digest identical");

        // Binary round-trip and reload onto a fresh world.
        let bytes = s_fast.to_bytes().expect("encode");
        let decoded = TerrainCraterState::from_bytes(&bytes).expect("decode");
        assert_eq!(decoded, s_fast);

        let mut fresh = App::new();
        fresh.add_plugins(crate::TerrainPlugin);
        fresh.world_mut().spawn((
            test_terrain(257, 512.0),
            GrassDensityPaint::new(64).expect("grass"),
        ));
        apply_crater_state(fresh.world_mut(), &decoded, true).expect("reload");
        let mut q = fresh.world_mut().query::<(&Terrain, &TerrainPaint)>();
        let (reloaded_terrain, reloaded_paint) = q.single(fresh.world()).expect("reloaded");
        assert_eq!(
            reloaded_terrain.map.heights(),
            h_fast.as_slice(),
            "reloaded heights match bit for bit"
        );
        assert_eq!(
            reloaded_paint.0, p_fast,
            "reloaded material paint matches bit for bit"
        );
    }

    #[test]
    fn corrupt_and_mismatched_state_blobs_are_rejected() {
        assert_eq!(
            TerrainCraterState::from_bytes(b"NOPE")
                .expect_err("bad magic")
                .code(),
            "crater_state_decode"
        );
        let mut bad_ver = Vec::new();
        bad_ver.extend_from_slice(CRATER_STATE_MAGIC);
        bad_ver.extend_from_slice(&99u32.to_le_bytes());
        assert_eq!(
            TerrainCraterState::from_bytes(&bad_ver)
                .expect_err("bad version")
                .code(),
            "crater_state_version"
        );
        let t = test_terrain(65, 128.0);
        let state = TerrainCraters::default()
            .snapshot_state(&t, None)
            .expect("empty state");
        let other = test_terrain(33, 128.0);
        assert_eq!(
            state.check_matches_map(&other.map).expect_err("mismatch").code(),
            "crater_state_mismatch"
        );
    }

    /// Queues `craters` one after another into a fresh app at the given budgets; `together` puts
    /// them all in the queue at once.
    fn carve_all(
        craters: &[ImpactCraterParams],
        budget: u32,
        patch_budget: u32,
        together: bool,
    ) -> (Vec<u32>, LayerWeightMap) {
        let mut app = App::new();
        app.add_plugins(crate::TerrainPlugin);
        app.world_mut().spawn(test_terrain(257, 512.0));
        app.world_mut()
            .resource_mut::<TerrainCraters>()
            .set_samples_per_frame(budget);
        app.world_mut()
            .resource_mut::<TerrainHeightPatches>()
            .set_budget(patch_budget);
        for (i, params) in craters.iter().enumerate() {
            let mut q = app.world_mut().query::<&Terrain>();
            let terrain = q.single(app.world()).expect("terrain").clone();
            app.world_mut()
                .resource_mut::<TerrainCraters>()
                .enqueue(&terrain, *params)
                .expect("enqueue");
            if together && i + 1 < craters.len() {
                continue;
            }
            settle(&mut app);
        }
        let mut q = app.world_mut().query::<(&Terrain, &TerrainPaint)>();
        let (terrain, paint) = q.single(app.world()).expect("terrain + paint");
        let bits = terrain.map.heights().iter().map(|h| h.to_bits()).collect();
        (bits, paint.0.clone())
    }

    fn settle(app: &mut App) {
        for _ in 0..2_000 {
            app.update();
            if app.world().resource::<TerrainCraters>().is_idle()
                && app.world().resource::<TerrainHeightPatches>().is_idle()
            {
                return;
            }
        }
        panic!("the carve did not finish");
    }

    fn painted_crater(center: [f32; 2]) -> ImpactCraterParams {
        let mut params = ImpactCraterParams::from_diameter(center, 60.0);
        params.crater_material_layer = Some(1);
        params.ejecta_material_layer = Some(2);
        params
    }

    /// Craters whose rectangles overlap add up: each starts from the ground the earlier one left,
    /// whatever the crater and patch budgets are.
    #[test]
    fn overlapping_craters_accumulate_at_every_budget() {
        let craters = [painted_crater([0.0, 0.0]), painted_crater([18.0, 12.0])];
        let reference = carve_all(&craters, 262_144, 262_144, false);
        for (budget, patch_budget) in [
            (262_144, 262_144),
            (4_096, 4_096),
            (262_144, 4_096),
            (8_192, 1_024),
        ] {
            let got = carve_all(&craters, budget, patch_budget, true);
            let off = got.0.iter().zip(&reference.0).filter(|(a, b)| a != b).count();
            assert_eq!(off, 0, "budgets {budget}/{patch_budget}: {off} heights differ");
            assert_eq!(
                got.1, reference.1,
                "budgets {budget}/{patch_budget}: paint differs"
            );
        }
    }

    /// A height band the full patch queue refuses is retried without painting its rows twice.
    #[test]
    fn a_refused_height_band_is_painted_once() {
        let crater = painted_crater([0.0, 100.0]);
        let (_, reference) = carve_all(&[crater], 262_144, 262_144, false);
        let mut app = App::new();
        app.add_plugins(crate::TerrainPlugin);
        let terrain = test_terrain(257, 512.0);
        let patches = app.world().resource::<TerrainHeightPatches>().clone();
        patches.set_target(PatchTarget::of(&terrain.map));
        patches.set_budget(1);
        let flat = vec![32_768u16; 257 * 60];
        while patches.request_samples(0, 0, 257, 60, flat.clone()).is_ok() {}
        app.world_mut()
            .resource_mut::<TerrainCraters>()
            .set_samples_per_frame(262_144);
        app.world_mut()
            .resource_mut::<TerrainCraters>()
            .enqueue(&terrain, crater)
            .expect("enqueue");
        app.world_mut().spawn(terrain);
        for _ in 0..3 {
            app.update();
        }
        assert!(
            !app.world().resource::<TerrainCraters>().is_idle(),
            "the queue has no room yet"
        );
        patches.set_budget(crate::MAX_PATCH_BUDGET);
        settle(&mut app);
        let mut q = app.world_mut().query::<&TerrainPaint>();
        let paint = q.single(app.world()).expect("paint");
        let off = (0..3)
            .flat_map(|l| (0..257).flat_map(move |r| (0..257).map(move |c| (l, c, r))))
            .filter(|&(l, c, r)| paint.0.get(l, c, r) != reference.get(l, c, r))
            .count();
        assert_eq!(off, 0, "{off} painted texels differ from one pass");
    }
}
