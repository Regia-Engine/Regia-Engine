// SPDX-License-Identifier: MIT
// Ported from Swash (https://github.com/Zicore/swash, commit 339d120, MIT),
// src/sim/water.wgsl, src/sim/Water.ts, src/sim/surf.wgsl, src/shaders/foam.wgsl,
// src/shaders/noise.wgsl, lab/water/tests.ts, and lab/sea/homma.ts.
// Copyright (c) 2026 Zicore.
//
// Permission is hereby granted, free of charge, to any person obtaining a copy of this software
// and associated documentation files (the "Software"), to deal in the Software without restriction,
// including without limitation the rights to use, copy, modify, merge, publish, distribute, sublicense,
// and/or sell copies of the Software, and to permit persons to whom the Software is furnished to do so,
// subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all copies or substantial
// portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT
// LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN
// NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY,
// WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE
// SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.
//! Shallow-water swash run-up solver and surf pass (ADR-16505).
//!
//! # Look system, not a deterministic simulation path
//!
//! This module is a **visual look system** for living shorelines (waves running up a beach slope,
//! receding, shedding surf foam, flooding dug hollows, and exporting a shoreline wetness mask).
//! It is **not** a deterministic gameplay simulation path (`det_math`, physics v2, netcode sim,
//! or replay): the runtime solver runs in `f32` on the GPU compute queue ([`super::swash_gpu`])
//! while [`SwashSim`] provides a matching `f32` CPU reference for unit tests, analytic checks,
//! and offline inspection. Gameplay buoyancy and raycasts continue to read the deterministic CPU
//! [`super::WaterBody`] and [`super::ShoreField`] surface.
//!
//! # Formulation
//!
//! - **Shallow-water solver (B1):** staggered-grid momentum-conserving upwind advection and
//!   upwinded face depth after Stelling & Duinmeijer (2003), with adaptive Courant substepping,
//!   implicit Manning bottom friction, short-wave convergence damping, and an offshore relaxation
//!   rim.
//! - **Surf pass (B2):** bore-front detection and face redistribution (preserving solver mass by
//!   never feeding faces back into the shallow-water state), turbulent roller tracking driven by
//!   McCowan's [`super::shore::BREAKING_INDEX`], semi-Lagrangian foam advection and shedding,
//!   dual-phase 2.4 s raft drift with strain relaxation, and a wetness / last-wet-time mask
//!   ([`SwashWetnessMask`]) for wet-sand shading.

use std::sync::Arc;

use regia_app::prelude::*;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use super::GRAVITY;
use super::shore::{BREAKER_ONSET, BREAKING_INDEX, ShoreField};
use crate::sampler::TerrainMap;

/// Water depth (m) below which a cell is treated as dry in momentum updates.
pub const SWASH_DRY: f32 = 0.0004;

/// Gravity-wave Courant ceiling for the forward-backward staggered scheme (`< 1 / sqrt(2)`).
pub const SWASH_WAVE_COURANT: f32 = 0.66;

/// Flow Courant cap in thin swash water (cells per substep).
pub const SWASH_FLOW_COURANT_THIN: f32 = 0.45;

/// Flow Courant cap in deeper water (cells per substep).
pub const SWASH_FLOW_COURANT_DEEP: f32 = 0.30;

/// Period (s) between resets of each foam drift phase; the two phases are half a period apart.
pub const SWASH_DRIFT_PERIOD: f32 = 2.4;

/// Share of the smoothed raft velocity followed by drifting foam pattern coordinates.
pub const SWASH_RAFT_FOLLOW: f32 = 0.8;

/// Maximum shallow-water substeps executed in a single frame.
pub const SWASH_MAX_SUBSTEPS: u32 = 20;

/// Default Manning roughness coefficient for wet beach sand.
pub const SWASH_DEFAULT_MANNING: f32 = 0.021;

/// Default short-wave convergence damping viscosity (`m^2 / s`).
pub const SWASH_DEFAULT_CALM: f32 = 0.01;

/// Default offshore relaxation rim width (m).
pub const SWASH_DEFAULT_RIM: f32 = 6.0;

/// Default along-shore fade margin (m) blending the swash strip smoothly into the base water.
pub const SWASH_DEFAULT_EDGE_MARGIN_X: f32 = 20.0;

/// Default cross-shore fade margin (m) blending the swash strip smoothly into the base water.
pub const SWASH_DEFAULT_EDGE_MARGIN_Z: f32 = 8.0;

/// Default along-shore wave-maker variation strength (`0.0` uniform, `1.0` strongly broken surf).
pub const SWASH_DEFAULT_WAVE_VARIATION: f32 = 0.45;

/// Default deterministic seed for along-shore wave-maker phases and directional harmonics.
pub const SWASH_DEFAULT_WAVE_SEED: u32 = 1;

/// Temporal fade-in duration (s) when enabling or jumping the swash strip without overlap.
pub const SWASH_FADE_IN_SECONDS: f32 = 0.6;

/// Default breaking-foam production multiplier.
pub const SWASH_DEFAULT_FOAM_GAIN: f32 = 1.0;

/// Default foam persistence timescale (s).
pub const SWASH_DEFAULT_FOAM_LIFE: f32 = 5.5;

/// Default wet-sand drying timescale (s) for the exported wetness mask.
pub const SWASH_WETNESS_DRY_SECONDS: f32 = 300.0;

/// Minimum water depth (m) that marks a sand cell wet in [`SwashWetnessMask`].
pub const SWASH_WETNESS_THRESHOLD: f32 = 0.0005;

/// Maximum cells allowed along either axis of a swash shore strip.
pub const SWASH_MAX_GRID_SIDE: u32 = 2048;

/// Largest number of samples along one side of a [`SwashBedGrid`].
pub const SWASH_BED_GRID_MAX_SIDE: u32 = 4096;

/// Beach slope (m/m, rising toward world +Z from the strip origin) of the bed used by
/// [`SwashBed::Terrain`] in a scene without a [`crate::Terrain`] entity.
pub const SWASH_DEFAULT_BED_SLOPE: f32 = 0.08;

/// Smallest allowed cell spacing (m).
pub const SWASH_MIN_CELL_SIZE: f32 = 0.05;

/// Largest allowed cell spacing (m).
pub const SWASH_MAX_CELL_SIZE: f32 = 4.0;

/// Bitmask: apply offshore swell forcing along the `-X` edge of the strip.
pub const RIM_EDGE_NEG_X: u32 = 1 << 0;
/// Bitmask: apply offshore swell forcing along the `+X` edge of the strip.
pub const RIM_EDGE_POS_X: u32 = 1 << 1;
/// Bitmask: apply offshore swell forcing along the `-Z` edge of the strip.
pub const RIM_EDGE_NEG_Z: u32 = 1 << 2;
/// Bitmask: apply offshore swell forcing along the `+Z` edge of the strip.
pub const RIM_EDGE_POS_Z: u32 = 1 << 3;
/// Bitmask: apply offshore swell forcing along every wet border of the strip.
pub const RIM_EDGE_ALL: u32 = RIM_EDGE_NEG_X | RIM_EDGE_POS_X | RIM_EDGE_NEG_Z | RIM_EDGE_POS_Z;

/// Minimum water depth (m) for bore-front detection.
const FRONT_WET: f32 = 0.004;
/// Minimum surface slope (m/m) counted as a steep bore drop.
const FRONT_SLOPE: f32 = 0.2;
/// Widest reconstructed bore face (m).
const FRONT_REACH: f32 = 1.1;

/// Validation errors for [`SwashConfig`].
#[derive(Debug, Clone, PartialEq, Error)]
pub enum SwashError {
    /// A numeric parameter is NaN or infinite.
    #[error("{0} is not finite")]
    NotFinite(&'static str),
    /// A parameter lies outside its valid bounds.
    #[error("{name} = {value} is outside {min}..={max}")]
    OutOfRange {
        /// Field name.
        name: &'static str,
        /// Supplied value.
        value: f32,
        /// Lower bound.
        min: f32,
        /// Upper bound.
        max: f32,
    },
    /// The wave travel direction has zero length.
    #[error("wave_dir must have non-zero length")]
    ZeroWaveDir,
    /// The computed grid dimensions exceed [`SWASH_MAX_GRID_SIDE`].
    #[error("strip grid {grid:?} exceeds {SWASH_MAX_GRID_SIDE} cells per side")]
    GridTooLarge {
        /// Requested `[nx, nz]` cell counts.
        grid: [u32; 2],
    },
    /// A [`SwashBedGrid`] is not `size[0] * size[1]` heights with 2 to [`SWASH_BED_GRID_MAX_SIDE`]
    /// samples per side.
    #[error(
        "bed grid {size:?} with {heights} heights needs 2..={SWASH_BED_GRID_MAX_SIDE} samples per side \
         and one height per sample"
    )]
    BedGridSize {
        /// Requested `[nx, nz]` sample counts.
        size: [u32; 2],
        /// Number of heights supplied.
        heights: usize,
    },
}

fn default_edge_margin() -> [f32; 2] {
    [SWASH_DEFAULT_EDGE_MARGIN_X, SWASH_DEFAULT_EDGE_MARGIN_Z]
}

fn default_wave_variation() -> f32 {
    SWASH_DEFAULT_WAVE_VARIATION
}

fn default_wave_seed() -> u32 {
    SWASH_DEFAULT_WAVE_SEED
}

/// Configuration of a shallow-water swash shore strip (ADR-16505, ADR-16528).
///
/// The strip covers a rectangle `strip_size[0]` (along local X, e.g. 256 m along-shore)
/// by `strip_size[1]` (along local Z, e.g. 48 m cross-shore), centered at `origin`, rotated by
/// `yaw` radians around the world Y axis, and discretized into square cells of side `cell_size`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct SwashConfig {
    /// World center `(x, z)` of the shore strip (m).
    pub origin: [f32; 2],
    /// Physical size `[length_x, width_z]` of the shore strip (m).
    pub strip_size: [f32; 2],
    /// Square cell size `dx` (m).
    pub cell_size: f32,
    /// Rotation angle (radians) of the strip around world Y (`0.0` = axis-aligned).
    #[serde(default)]
    pub yaw: f32,
    /// Fade margins `[along_x, cross_z]` (m) over which the swash look blends to base water at all
    /// four strip edges (ADR-16528).
    #[serde(default = "default_edge_margin")]
    pub edge_margin: [f32; 2],
    /// Still-water sea level (m).
    pub sea_level: f32,
    /// Gravitational acceleration (`m / s^2`).
    pub gravity: f32,
    /// Manning bed roughness coefficient `n`.
    pub manning: f32,
    /// Short-wave convergence viscosity (`m^2 / s`).
    pub calm: f32,
    /// Width of the open-sea relaxation zone at enabled borders (m; `0.0` disables forcing).
    pub rim_width: f32,
    /// Bitmask of strip borders carrying open-sea swell forcing (`RIM_EDGE_*`).
    pub rim_edges: u32,
    /// Surf foam generation gain.
    pub foam_gain: f32,
    /// Surf foam persistence timescale (s).
    pub foam_life: f32,
    /// Drying timescale (s) for the exported wet-sand mask.
    pub wet_dry_seconds: f32,
    /// Incident swell amplitude at the offshore rim (m).
    pub wave_amplitude: f32,
    /// Incident swell period (s).
    pub wave_period: f32,
    /// Unit horizontal travel direction `[dx, dz]` of the incident swell in world XZ.
    pub wave_dir: [f32; 2],
    /// Along-shore periodic directional/phase/amplitude variation in `0.0..=1.0` (ADR-16528).
    #[serde(default = "default_wave_variation")]
    pub wave_variation: f32,
    /// Deterministic seed controlling along-shore wave-maker phases and oblique harmonics.
    #[serde(default = "default_wave_seed")]
    pub wave_seed: u32,
    /// Breaking height-to-depth index `gamma = H / h` (defaults to [`BREAKING_INDEX`]).
    pub breaking_index: f32,
}

impl Default for SwashConfig {
    fn default() -> Self {
        Self {
            origin: [0.0, 0.0],
            strip_size: [256.0, 48.0],
            cell_size: 0.25,
            yaw: 0.0,
            edge_margin: [SWASH_DEFAULT_EDGE_MARGIN_X, SWASH_DEFAULT_EDGE_MARGIN_Z],
            sea_level: 0.0,
            gravity: GRAVITY,
            manning: SWASH_DEFAULT_MANNING,
            calm: SWASH_DEFAULT_CALM,
            rim_width: SWASH_DEFAULT_RIM,
            rim_edges: RIM_EDGE_NEG_Z,
            foam_gain: SWASH_DEFAULT_FOAM_GAIN,
            foam_life: SWASH_DEFAULT_FOAM_LIFE,
            wet_dry_seconds: SWASH_WETNESS_DRY_SECONDS,
            wave_amplitude: 0.35,
            wave_period: 7.0,
            wave_dir: [0.0, 1.0],
            wave_variation: SWASH_DEFAULT_WAVE_VARIATION,
            wave_seed: SWASH_DEFAULT_WAVE_SEED,
            breaking_index: BREAKING_INDEX,
        }
    }
}

fn check_range(name: &'static str, value: f32, min: f32, max: f32) -> Result<(), SwashError> {
    if !value.is_finite() {
        return Err(SwashError::NotFinite(name));
    }
    if !(min..=max).contains(&value) {
        return Err(SwashError::OutOfRange {
            name,
            value,
            min,
            max,
        });
    }
    Ok(())
}

impl SwashConfig {
    /// Validates every parameter and checks that the resulting grid fits within
    /// [`SWASH_MAX_GRID_SIDE`].
    ///
    /// # Errors
    ///
    /// Returns [`SwashError`] on any non-finite, out-of-range, or oversized parameter.
    pub fn validate(&self) -> Result<(), SwashError> {
        if !self.origin[0].is_finite() || !self.origin[1].is_finite() {
            return Err(SwashError::NotFinite("swash.origin"));
        }
        check_range("swash.strip_size[0]", self.strip_size[0], 1.0, 4096.0)?;
        check_range("swash.strip_size[1]", self.strip_size[1], 1.0, 4096.0)?;
        check_range(
            "swash.cell_size",
            self.cell_size,
            SWASH_MIN_CELL_SIZE,
            SWASH_MAX_CELL_SIZE,
        )?;
        if !self.yaw.is_finite() {
            return Err(SwashError::NotFinite("swash.yaw"));
        }
        check_range("swash.edge_margin[0]", self.edge_margin[0], 0.0, 2048.0)?;
        check_range("swash.edge_margin[1]", self.edge_margin[1], 0.0, 2048.0)?;
        if !self.sea_level.is_finite() {
            return Err(SwashError::NotFinite("swash.sea_level"));
        }
        check_range("swash.gravity", self.gravity, 0.1, 100.0)?;
        check_range("swash.manning", self.manning, 0.0, 0.5)?;
        check_range("swash.calm", self.calm, 0.0, 1.0)?;
        check_range("swash.rim_width", self.rim_width, 0.0, 512.0)?;
        check_range("swash.foam_gain", self.foam_gain, 0.0, 8.0)?;
        check_range("swash.foam_life", self.foam_life, 0.25, 120.0)?;
        check_range("swash.wet_dry_seconds", self.wet_dry_seconds, 1.0, 3600.0)?;
        check_range("swash.wave_amplitude", self.wave_amplitude, 0.0, 10.0)?;
        check_range("swash.wave_period", self.wave_period, 0.5, 60.0)?;
        check_range("swash.wave_variation", self.wave_variation, 0.0, 1.0)?;
        check_range("swash.breaking_index", self.breaking_index, 0.2, 2.0)?;
        if !self.wave_dir[0].is_finite() || !self.wave_dir[1].is_finite() {
            return Err(SwashError::NotFinite("swash.wave_dir"));
        }
        let dir_len2 = self.wave_dir[0] * self.wave_dir[0] + self.wave_dir[1] * self.wave_dir[1];
        if dir_len2 < 1.0e-12 {
            return Err(SwashError::ZeroWaveDir);
        }
        let grid = self.raw_grid_size();
        if grid[0] > SWASH_MAX_GRID_SIDE || grid[1] > SWASH_MAX_GRID_SIDE {
            return Err(SwashError::GridTooLarge { grid });
        }
        Ok(())
    }

    fn raw_grid_size(&self) -> [u32; 2] {
        let nx = (self.strip_size[0] / self.cell_size).round().max(4.0) as u32;
        let nz = (self.strip_size[1] / self.cell_size).round().max(4.0) as u32;
        [nx, nz]
    }

    /// Grid cell counts `[nx, nz]`, clamped to `4..=SWASH_MAX_GRID_SIDE`.
    #[must_use]
    pub fn grid_size(&self) -> [u32; 2] {
        let [nx, nz] = self.raw_grid_size();
        [nx.clamp(4, SWASH_MAX_GRID_SIDE), nz.clamp(4, SWASH_MAX_GRID_SIDE)]
    }

    /// Unit incident wave direction `[dx, dz]`.
    #[must_use]
    pub fn unit_wave_dir(&self) -> [f32; 2] {
        let len = (self.wave_dir[0] * self.wave_dir[0] + self.wave_dir[1] * self.wave_dir[1]).sqrt();
        if len > 1.0e-6 {
            [self.wave_dir[0] / len, self.wave_dir[1] / len]
        } else {
            [0.0, 1.0]
        }
    }

    /// Orthonormal horizontal axes `(axis_x, axis_z)` of the strip in world XZ.
    ///
    /// `axis_x` runs along-shore (`+i` direction) and `axis_z` runs cross-shore (`+j` direction).
    #[must_use]
    pub fn strip_axes(&self) -> ([f32; 2], [f32; 2]) {
        let (s, c) = self.yaw.sin_cos();
        ([c, s], [-s, c])
    }

    /// Projects world `(x, z)` into strip-local meters `[lx, lz]` relative to `origin`.
    #[must_use]
    pub fn local_coords(&self, x: f32, z: f32) -> [f32; 2] {
        let dx = x - self.origin[0];
        let dz = z - self.origin[1];
        let (ax, az) = self.strip_axes();
        [dx * ax[0] + dz * ax[1], dx * az[0] + dz * az[1]]
    }

    /// World `(x, z)` center of cell `(i, j)`.
    #[must_use]
    pub fn cell_center(&self, i: u32, j: u32) -> [f32; 2] {
        let [nx, nz] = self.grid_size();
        let lx = (i as f32 + 0.5 - 0.5 * nx as f32) * self.cell_size;
        let lz = (j as f32 + 0.5 - 0.5 * nz as f32) * self.cell_size;
        let (ax, az) = self.strip_axes();
        [
            self.origin[0] + lx * ax[0] + lz * az[0],
            self.origin[1] + lx * ax[1] + lz * az[1],
        ]
    }

    /// World-space axis-aligned bounding box `[min_x, min_z, max_x, max_z]` enclosing the strip.
    #[must_use]
    pub fn world_bounds(&self) -> [f32; 4] {
        let [nx, nz] = self.grid_size();
        let hx = 0.5 * nx as f32 * self.cell_size;
        let hz = 0.5 * nz as f32 * self.cell_size;
        let (ax, az) = self.strip_axes();
        let rx = hx * ax[0].abs() + hz * az[0].abs();
        let rz = hx * ax[1].abs() + hz * az[1].abs();
        [
            self.origin[0] - rx,
            self.origin[1] - rz,
            self.origin[0] + rx,
            self.origin[1] + rz,
        ]
    }

    /// Maps a world `(x, z)` coordinate into continuous grid coordinates `[u, v]`, or `None` if
    /// outside the strip bounds.
    #[must_use]
    pub fn world_to_grid(&self, x: f32, z: f32) -> Option<[f32; 2]> {
        let [nx, nz] = self.grid_size();
        let [lx, lz] = self.local_coords(x, z);
        let u = lx / self.cell_size + 0.5 * nx as f32;
        let v = lz / self.cell_size + 0.5 * nz as f32;
        if u >= 0.0 && u <= nx as f32 && v >= 0.0 && v <= nz as f32 {
            Some([u, v])
        } else {
            None
        }
    }

    /// Effective fade margins `[neg_x, pos_x, neg_z, pos_z]` in meters for all four strip edges
    /// (ADR-16528).
    ///
    /// Each margin is clamped to `[min(2 * cell_size, 0.45 * span), 0.45 * span]` and widened to
    /// at least `rim_width + 2 * cell_size` on any edge carrying active offshore wave forcing so
    /// the relaxation rim transitions invisibly into the base water.
    #[must_use]
    pub fn effective_edge_margins(&self) -> [f32; 4] {
        let [nx, nz] = self.grid_size();
        let span_x = nx as f32 * self.cell_size;
        let span_z = nz as f32 * self.cell_size;
        let usable_x = (span_x - self.cell_size).max(self.cell_size);
        let usable_z = (span_z - self.cell_size).max(self.cell_size);
        let min_x = (2.0 * self.cell_size).min(0.45 * usable_x);
        let min_z = (2.0 * self.cell_size).min(0.45 * usable_z);
        let max_x = (0.45 * usable_x).max(min_x);
        let max_z = (0.45 * usable_z).max(min_z);
        let rim_pad = if self.rim_width > 0.0 {
            self.rim_width + 2.0 * self.cell_size
        } else {
            0.0
        };
        let mx = self.edge_margin[0].clamp(min_x, max_x);
        let mz = self.edge_margin[1].clamp(min_z, max_z);
        let m_neg_x = if (self.rim_edges & RIM_EDGE_NEG_X) != 0 {
            mx.max(rim_pad).min(max_x)
        } else {
            mx
        };
        let m_pos_x = if (self.rim_edges & RIM_EDGE_POS_X) != 0 {
            mx.max(rim_pad).min(max_x)
        } else {
            mx
        };
        let m_neg_z = if (self.rim_edges & RIM_EDGE_NEG_Z) != 0 {
            mz.max(rim_pad).min(max_z)
        } else {
            mz
        };
        let m_pos_z = if (self.rim_edges & RIM_EDGE_POS_Z) != 0 {
            mz.max(rim_pad).min(max_z)
        } else {
            mz
        };
        [m_neg_x, m_pos_x, m_neg_z, m_pos_z]
    }

    /// Side-edge wave-maker taper width in meters along unforced along-shore edges on wide strips
    /// (ADR-16528).
    ///
    /// Returns `0.0` on narrow 1D lab flumes (`span_along < 40 m`) or when all edges carry forcing.
    /// On wide shore strips, tapering the incident wave amplitude and applying a gentle outer side
    /// sponge across this width ensures waves subside smoothly to calm sea level before reaching
    /// the side edges, eliminating any oblique-angle wave step.
    #[must_use]
    pub fn side_taper_width(&self) -> f32 {
        let [nx, nz] = self.grid_size();
        let span_x = nx as f32 * self.cell_size;
        let span_z = nz as f32 * self.cell_size;
        let margins = self.effective_edge_margins();
        let forces_x = (self.rim_edges & (RIM_EDGE_NEG_X | RIM_EDGE_POS_X)) != 0;
        let forces_z = (self.rim_edges & (RIM_EDGE_NEG_Z | RIM_EDGE_POS_Z)) != 0;
        if forces_z && !forces_x && span_x >= 40.0 {
            (0.65 * margins[0].min(margins[1])).min(0.25 * span_x)
        } else if forces_x && !forces_z && span_z >= 40.0 {
            (0.65 * margins[2].min(margins[3])).min(0.25 * span_z)
        } else {
            0.0
        }
    }

    /// Evaluates the C2-continuous four-edge blend weight in `0.0..=1.0` at world `(x, z)`
    /// (ADR-16528).
    ///
    /// Returns `0.0` at and beyond all four outer mesh edges (the outer cell centers) and ramps
    /// smoothly to `1.0` across [`Self::effective_edge_margins`] with zero first and second
    /// derivatives at every boundary. Matches `swash_strip_weight` in `water_body.wgsl` and
    /// `water_swash_draw.wgsl` identically.
    #[must_use]
    pub fn edge_fade(&self, x: f32, z: f32) -> f32 {
        if !x.is_finite() || !z.is_finite() {
            return 0.0;
        }
        let [nx, nz] = self.grid_size();
        let eps = 1.0e-4 * self.cell_size;
        let hx = 0.5 * (nx as f32 - 1.0) * self.cell_size - eps;
        let hz = 0.5 * (nz as f32 - 1.0) * self.cell_size - eps;
        if hx <= 0.0 || hz <= 0.0 {
            return 0.0;
        }
        let [lx, lz] = self.local_coords(x, z);
        if lx.abs() >= hx || lz.abs() >= hz {
            return 0.0;
        }
        let [m_nx, m_px, m_nz, m_pz] = self.effective_edge_margins();
        let wx = smootherstep((lx + hx) / m_nx.max(1.0e-4)) * smootherstep((hx - lx) / m_px.max(1.0e-4));
        let wz = smootherstep((lz + hz) / m_nz.max(1.0e-4)) * smootherstep((hz - lz) / m_pz.max(1.0e-4));
        wx * wz
    }

    /// Orients `yaw`, `wave_dir`, and `rim_edges` along the local shoreward normal of `field` at
    /// `self.origin` (ADR-16528).
    ///
    /// Uses [`ShoreField::travel`] when offshore, falling back to the negative gradient of the
    /// signed shoreline distance near the waterline. Returns `true` if a valid shore direction was
    /// found and applied.
    pub fn align_to_shore_field(&mut self, field: &ShoreField) -> bool {
        let [ox, oz] = self.origin;
        let mut dir = field.travel(ox, oz).map_or([0.0, 0.0], |t| t.dir);
        let len2 = dir[0] * dir[0] + dir[1] * dir[1];
        if len2 < 1.0e-6 {
            let eps = field.cell.max(1.0);
            if let (Some(xp), Some(xm), Some(zp), Some(zm)) = (
                field.sample(ox + eps, oz),
                field.sample(ox - eps, oz),
                field.sample(ox, oz + eps),
                field.sample(ox, oz - eps),
            ) {
                // Signed distance decreases toward land, so -grad(distance) points shoreward.
                let gx = -(xp.distance - xm.distance) / (2.0 * eps);
                let gz = -(zp.distance - zm.distance) / (2.0 * eps);
                let g_len = (gx * gx + gz * gz).sqrt();
                if g_len > 1.0e-4 {
                    dir = [gx / g_len, gz / g_len];
                }
            }
        }
        let len = (dir[0] * dir[0] + dir[1] * dir[1]).sqrt();
        if len < 1.0e-4 || !dir[0].is_finite() || !dir[1].is_finite() {
            return false;
        }
        let sx = dir[0] / len;
        let sz = dir[1] / len;
        // Local +Z axis is [-sin(yaw), cos(yaw)] == [sx, sz].
        self.yaw = (-sx).atan2(sz);
        self.wave_dir = [sx, sz];
        self.rim_edges = RIM_EDGE_NEG_Z;
        true
    }
}

/// Host and agent controls for the shallow-water swash solver (ECS resource, ADR-16505).
///
/// Off by default so scenes without a swash strip allocate no GPU state and keep identical output.
#[derive(Resource, Debug, Clone, PartialEq, Default)]
pub struct SwashSettings {
    /// Enable the GPU swash compute pass and shoreline rendering.
    pub enabled: bool,
    /// Strip geometry and solver parameters.
    pub config: SwashConfig,
    /// Monotonic counter incremented on configuration changes or resets.
    pub generation: u64,
    /// Set to `true` to reset the water state to still sea level on the next step.
    pub reset_requested: bool,
    /// Pause stepping while keeping the current swash state visible.
    pub paused: bool,
    /// Where the strip reads its bed heights from.
    pub bed: SwashBed,
    /// Monotonic counter incremented when `bed`, or the data behind it, changes
    /// ([`Self::set_bed`], [`Self::refresh_bed`]).
    pub bed_revision: u64,
}

impl SwashSettings {
    /// Replaces the bed source and bumps [`Self::bed_revision`]. An enabled strip rebuilds on its
    /// next sync: it samples the new bed and starts again from still sea level.
    pub fn set_bed(&mut self, bed: SwashBed) {
        self.bed = bed;
        self.refresh_bed();
    }

    /// Bumps [`Self::bed_revision`] so the strip samples the current source again, for a
    /// [`SwashBed::Function`] whose underlying data moved.
    pub fn refresh_bed(&mut self) {
        self.bed_revision = self.bed_revision.wrapping_add(1);
    }
}

/// Source of the bed heights under the swash strip ([`SwashSettings::bed`]).
///
/// A scene whose sand is a mesh gives the strip its real bed with [`SwashBed::Grid`] or
/// [`SwashBed::function`]. With any source other than [`SwashBed::Terrain`], terrain edits leave
/// the strip's bed alone. A cell whose height is not finite sits at sea level.
#[derive(Debug, Clone, PartialEq, Default)]
pub enum SwashBed {
    /// The first [`crate::Terrain`] entity, following its edits; without one, a plain beach of
    /// slope [`SWASH_DEFAULT_BED_SLOPE`].
    #[default]
    Terrain,
    /// A plain beach at height 0 on the strip origin, rising toward world +Z.
    Slope {
        /// Rise over run (m/m); negative falls toward +Z.
        slope: f32,
    },
    /// Heights computed by the host.
    Function(SwashBedFunction),
    /// Heights sampled by the host on a regular world-space grid.
    Grid(SwashBedGrid),
}

impl SwashBed {
    /// A [`SwashBed::Function`] calling `func(x, z)` for the bed height at world `(x, z)` (m).
    #[must_use]
    pub fn function(func: impl Fn(f32, f32) -> f32 + Send + Sync + 'static) -> Self {
        Self::Function(SwashBedFunction(Arc::new(func)))
    }

    /// Short lower-case name of the source: `terrain`, `slope`, `function` or `grid`.
    #[must_use]
    pub const fn kind(&self) -> &'static str {
        match self {
            Self::Terrain => "terrain",
            Self::Slope { .. } => "slope",
            Self::Function(_) => "function",
            Self::Grid(_) => "grid",
        }
    }
}

/// Host function behind [`SwashBed::Function`]. Two are equal when they share one function object.
#[derive(Clone)]
pub struct SwashBedFunction(Arc<dyn Fn(f32, f32) -> f32 + Send + Sync>);

impl std::fmt::Debug for SwashBedFunction {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SwashBedFunction(..)")
    }
}

impl PartialEq for SwashBedFunction {
    fn eq(&self, other: &Self) -> bool {
        // Data address only: one closure type can have several vtables across codegen units.
        std::ptr::addr_eq(Arc::as_ptr(&self.0), Arc::as_ptr(&other.0))
    }
}

/// Bed heights on a regular grid aligned to the world axes ([`SwashBed::Grid`]).
///
/// Heights between samples are bilinear; past the border the nearest border height holds. Clones
/// share the samples.
#[derive(Debug, Clone)]
pub struct SwashBedGrid {
    origin: [f32; 2],
    spacing: [f32; 2],
    size: [u32; 2],
    heights: Arc<[f32]>,
}

impl SwashBedGrid {
    /// Builds a grid of `size` `[nx, nz]` samples whose sample `(0, 0)` is at world `origin`
    /// `[x, z]`, `spacing` `[dx, dz]` meters apart, from row-major world `heights` (`x` fastest).
    ///
    /// # Errors
    ///
    /// Returns [`SwashError`] if a value is not finite, a spacing is not positive, a side is
    /// outside `2..=`[`SWASH_BED_GRID_MAX_SIDE`], or the height count is not `nx * nz`.
    pub fn new(
        origin: [f32; 2],
        spacing: [f32; 2],
        size: [u32; 2],
        heights: impl Into<Arc<[f32]>>,
    ) -> Result<Self, SwashError> {
        let heights = heights.into();
        if !origin.iter().all(|v| v.is_finite()) {
            return Err(SwashError::NotFinite("bed grid origin"));
        }
        for step in spacing {
            check_range("bed grid spacing", step, 1.0e-3, 1.0e4)?;
        }
        let sides = 2..=SWASH_BED_GRID_MAX_SIDE;
        if !size.iter().all(|side| sides.contains(side))
            || heights.len() != size[0] as usize * size[1] as usize
        {
            return Err(SwashError::BedGridSize {
                size,
                heights: heights.len(),
            });
        }
        if !heights.iter().all(|h| h.is_finite()) {
            return Err(SwashError::NotFinite("bed grid height"));
        }
        Ok(Self {
            origin,
            spacing,
            size,
            heights,
        })
    }

    /// World `[x, z]` of sample `(0, 0)`.
    #[must_use]
    pub const fn origin(&self) -> [f32; 2] {
        self.origin
    }

    /// Sample spacing `[dx, dz]` (m).
    #[must_use]
    pub const fn spacing(&self) -> [f32; 2] {
        self.spacing
    }

    /// Sample counts `[nx, nz]`.
    #[must_use]
    pub const fn size(&self) -> [u32; 2] {
        self.size
    }

    /// Row-major heights (`x` fastest, m).
    #[must_use]
    pub fn heights(&self) -> &[f32] {
        &self.heights
    }
}

impl PartialEq for SwashBedGrid {
    fn eq(&self, other: &Self) -> bool {
        // The strip compares its source every frame, and clones share the samples, so the shared
        // pointer answers before the samples are walked.
        self.origin == other.origin
            && self.spacing == other.spacing
            && self.size == other.size
            && (Arc::ptr_eq(&self.heights, &other.heights) || self.heights == other.heights)
    }
}

impl SwashBedSource for SwashBedGrid {
    fn bed_height(&self, x: f32, z: f32) -> f32 {
        let u = (x - self.origin[0]) / self.spacing[0];
        let v = (z - self.origin[1]) / self.spacing[1];
        let nx = self.size[0] as usize;
        crate::sampler::bilinear_grid(self.size[0], self.size[1], u, v, |col, row| {
            self.heights[row * nx + col]
        })
    }
}

/// A [`SwashBed`] bound to the scene's terrain and the strip origin, ready to sample.
pub(crate) struct ResolvedBed<'a> {
    pub(crate) bed: &'a SwashBed,
    pub(crate) terrain: Option<&'a TerrainMap>,
    /// Strip origin `[x, z]`, the zero line of the plain slopes.
    pub(crate) origin: [f32; 2],
}

impl SwashBedSource for ResolvedBed<'_> {
    fn bed_height(&self, x: f32, z: f32) -> f32 {
        match (self.bed, self.terrain) {
            (SwashBed::Terrain, Some(map)) => map.sample_bilinear(x, z),
            (SwashBed::Terrain, None) => (z - self.origin[1]) * SWASH_DEFAULT_BED_SLOPE,
            (SwashBed::Slope { slope }, _) => (z - self.origin[1]) * slope,
            (SwashBed::Function(func), _) => (func.0)(x, z),
            (SwashBed::Grid(grid), _) => grid.bed_height(x, z),
        }
    }
}

/// Seam trait supplying bed heights to the swash solver (ADR-16505).
///
/// Implemented directly for [`TerrainMap`] (mutated by [`crate::apply_crater`] and
/// [`crate::TerrainHeightPatches`]) and for closures via [`AnalyticBed`]. [`DeformedBed`] stamps
/// a [`TerrainMap`] with a deformation generation so a commit inside the strip can call
/// [`SwashSim::sync_bed`] without changing stored water depth.
pub trait SwashBedSource {
    /// Bed elevation `b(x, z)` in world meters at `(x, z)`.
    fn bed_height(&self, x: f32, z: f32) -> f32;

    /// Monotonic revision number; when it advances, callers re-sample the bed into the solver.
    fn bed_revision(&self) -> u64 {
        0
    }

    /// Depth of water that the ground at world meters `(x, z)` soaks up per second (m/s). `None` leaves it to
    /// the solver's own setting.
    fn soak_rate(&self, _x: f32, _z: f32) -> Option<f32> {
        None
    }

    /// Ground material for shallow water. `None` uses the window's default.
    fn sediment_material(&self, _x: f32, _z: f32) -> Option<crate::shallow_water::SedimentMaterial> {
        None
    }
}

impl SwashBedSource for TerrainMap {
    fn bed_height(&self, x: f32, z: f32) -> f32 {
        self.sample_bilinear(x, z)
    }
}

/// Analytic or procedural [`SwashBedSource`] backed by a closure `Fn(f32, f32) -> f32`.
#[derive(Debug, Clone, Copy)]
pub struct AnalyticBed<F> {
    /// Height function `bed(x, z)` in meters.
    pub func: F,
    /// Revision number returned by [`SwashBedSource::bed_revision`].
    pub revision: u64,
}

impl<F: Fn(f32, f32) -> f32> AnalyticBed<F> {
    /// Wraps a bed height function with revision 0.
    #[must_use]
    pub const fn new(func: F) -> Self {
        Self { func, revision: 0 }
    }
}

impl<F: Fn(f32, f32) -> f32> SwashBedSource for AnalyticBed<F> {
    fn bed_height(&self, x: f32, z: f32) -> f32 {
        (self.func)(x, z)
    }

    fn bed_revision(&self) -> u64 {
        self.revision
    }
}

/// A [`TerrainMap`] plus the deformation generation that last wrote it (ADR-16534).
///
/// `bed_height` is [`TerrainMap::sample_bilinear`]. `bed_revision` is the generation passed in,
/// so a swash sync can tell a new dig from a repeat sample of the same map.
#[derive(Debug, Clone, Copy)]
pub struct DeformedBed<'a> {
    map: &'a TerrainMap,
    revision: u64,
}

impl<'a> DeformedBed<'a> {
    /// Pairs `map` with the deformation `revision` that produced it.
    #[must_use]
    pub const fn new(map: &'a TerrainMap, revision: u64) -> Self {
        Self { map, revision }
    }
}

impl SwashBedSource for DeformedBed<'_> {
    fn bed_height(&self, x: f32, z: f32) -> f32 {
        self.map.sample_bilinear(x, z)
    }

    fn bed_revision(&self) -> u64 {
        self.revision
    }
}

/// Whether the swash strip `[min_x, min_z, max_x, max_z]` meets the world XZ box of an edit.
///
/// Y is ignored. Touching edges count as an overlap so a dig on the strip boundary still syncs.
#[must_use]
pub fn swash_strip_overlaps(bounds: [f32; 4], world_min: [f32; 3], world_max: [f32; 3]) -> bool {
    let [min_x, min_z, max_x, max_z] = bounds;
    let (ax0, ax1) = if world_min[0] <= world_max[0] {
        (world_min[0], world_max[0])
    } else {
        (world_max[0], world_min[0])
    };
    let (az0, az1) = if world_min[2] <= world_max[2] {
        (world_min[2], world_max[2])
    } else {
        (world_max[2], world_min[2])
    };
    ax0 <= max_x && ax1 >= min_x && az0 <= max_z && az1 >= min_z
}

/// One sampled point from [`SwashWetnessMask`].
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct SwashWetnessSample {
    /// Wetness intensity in `0.0..=1.0` (`1.0` while submerged, decaying when exposed).
    pub wetness: f32,
    /// Simulation timestamp (s) when the cell was last submerged; `-1.0` if never wet.
    pub last_wet_time_s: f32,
    /// Seconds elapsed since last submerged (`None` if never wet).
    pub seconds_since_wet: Option<f32>,
}

/// Exported shoreline wetness and last-wet-time mask (ECS resource, ADR-16505).
///
/// Designed as the handoff contract for wet-sand shading:
///
/// - **GPU texture format:** [`wgpu::TextureFormat::Rg32Float`], dimensions `grid_size = [nx, nz]`,
///   row-major `(x, z)` (`x` fastest).
/// - **Channel R (`.r`):** `wetness` in `0.0..=1.0`. Set to `1.0` whenever cell depth
///   `h >= SWASH_WETNESS_THRESHOLD` (0.5 mm), decaying over `wet_dry_seconds` by the nonlinear
///   pore-emptying law `v' = max(0, v - dt * (0.45 + 0.55 * v) * 1.45 / T_dry)` when exposed.
/// - **Channel G (`.g`):** `last_wet_time_s` in simulation seconds (exact `f32` timestamp when
///   last submerged; `-1.0` if never wet since reset).
/// - **World mapping:** texel `(i, j)` covers the square cell centered at
///   `x = origin[0] + (i + 0.5 - 0.5 * nx) * cell_size`,
///   `z = origin[1] + (j + 0.5 - 0.5 * nz) * cell_size`.
///   Because `Rg32Float` is non-filterable without optional features, shaders read it with
///   `textureLoad` (and optional manual bilinear filtering).
#[derive(Resource, Debug, Clone)]
pub struct SwashWetnessMask {
    /// World center `(x, z)` of the shore strip (m).
    pub origin: [f32; 2],
    /// Rotation angle (radians) of the strip around world Y (`0.0` = axis-aligned).
    pub yaw: f32,
    /// Texture dimensions `[nx, nz]` in texels.
    pub grid_size: [u32; 2],
    /// Cell spacing `dx` (m).
    pub cell_size: f32,
    /// Current swash simulation clock time (s).
    pub sim_time_s: f32,
    /// GPU texture format (always [`wgpu::TextureFormat::Rg32Float`]).
    pub format: wgpu::TextureFormat,
    /// GPU texture view (`Rg32Float`), present when the GPU swash pass is active.
    pub texture_view: Option<wgpu::TextureView>,
    /// Optional CPU mirror (`[wetness, last_wet_time_s]` per cell, row-major) for tests and tools.
    pub cpu_cells: Option<Arc<[[f32; 2]]>>,
}

impl Default for SwashWetnessMask {
    fn default() -> Self {
        Self {
            origin: [0.0, 0.0],
            yaw: 0.0,
            grid_size: [0, 0],
            cell_size: 0.25,
            sim_time_s: 0.0,
            format: wgpu::TextureFormat::Rg32Float,
            texture_view: None,
            cpu_cells: None,
        }
    }
}

impl SwashWetnessMask {
    /// Maps world `(x, z)` to normalized texture UV `[u, v]` in `0..=1`, or `None` outside.
    #[must_use]
    pub fn world_to_uv(&self, x: f32, z: f32) -> Option<[f32; 2]> {
        if self.grid_size[0] == 0
            || self.grid_size[1] == 0
            || !self.cell_size.is_finite()
            || self.cell_size <= 0.0
        {
            return None;
        }
        let span_x = self.grid_size[0] as f32 * self.cell_size;
        let span_z = self.grid_size[1] as f32 * self.cell_size;
        let dx = x - self.origin[0];
        let dz = z - self.origin[1];
        let (s, c) = self.yaw.sin_cos();
        let lx = dx * c + dz * s;
        let lz = -dx * s + dz * c;
        let u = lx / span_x + 0.5;
        let v = lz / span_z + 0.5;
        if (0.0..=1.0).contains(&u) && (0.0..=1.0).contains(&v) {
            Some([u, v])
        } else {
            None
        }
    }

    /// Nearest-cell wetness sample from the CPU mirror at world `(x, z)`, if available.
    #[must_use]
    pub fn sample_cpu(&self, x: f32, z: f32) -> Option<SwashWetnessSample> {
        let cells = self.cpu_cells.as_ref()?;
        let [u, v] = self.world_to_uv(x, z)?;
        let nx = self.grid_size[0] as usize;
        let nz = self.grid_size[1] as usize;
        let i = ((u * nx as f32).floor() as isize).clamp(0, nx as isize - 1) as usize;
        let j = ((v * nz as f32).floor() as isize).clamp(0, nz as isize - 1) as usize;
        let [wetness, last_wet_time_s] = *cells.get(j * nx + i)?;
        let seconds_since_wet = if last_wet_time_s >= 0.0 {
            Some((self.sim_time_s - last_wet_time_s).max(0.0))
        } else {
            None
        };
        Some(SwashWetnessSample {
            wetness,
            last_wet_time_s,
            seconds_since_wet,
        })
    }
}

/// Summary telemetry of the swash solver (returned by `water.swash_stats`).
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize)]
pub struct SwashStats {
    /// Whether the swash solver is active.
    pub enabled: bool,
    /// Grid dimensions `[nx, nz]`.
    pub grid_size: [u32; 2],
    /// Strip extent `[length_x, width_z]` (m).
    pub strip_size: [f32; 2],
    /// Cell spacing `dx` (m).
    pub cell_size: f32,
    /// Total frames stepped since last reset.
    pub frames_stepped: u64,
    /// Substeps executed on the most recent frame.
    pub last_substeps: u32,
    /// Elapsed simulation time (s).
    pub sim_time_s: f32,
    /// Dual-phase drift blend weight `weight_b` in `0..=1`.
    pub drift_mix: f32,
    /// Total water volume across the strip (`m^3`), when read back or computed on CPU.
    pub water_volume_m3: f64,
    /// Deepest water column across the strip (m).
    pub max_depth_m: f32,
    /// Fastest horizontal flow speed across the strip (m/s).
    pub max_speed_m_s: f32,
    /// Number of cells with water depth above [`SWASH_DRY`].
    pub wet_cells: u32,
    /// Number of cells whose wetness mask exceeds `0.05`.
    pub damp_cells: u32,
    /// Peak surf foam density across the strip.
    pub max_foam: f32,
    /// Mean surf foam density across wet cells.
    pub mean_foam: f32,
    /// Cells currently carrying an active breaking bore roller.
    pub bore_cells: u32,
    /// GPU compute memory footprint in bytes (0 if GPU pass is inactive).
    pub gpu_bytes: u64,
    /// Last GPU compute pass duration in milliseconds (`None` if unmeasured).
    pub last_gpu_ms: Option<f64>,
}

/// Shallow-water smoothstep helper matching WGSL `smoothstep(edge0, edge1, x)`.
#[inline]
pub(crate) fn smoothstep(edge0: f32, edge1: f32, x: f32) -> f32 {
    if (edge1 - edge0).abs() < 1.0e-12 {
        return if x >= edge1 { 1.0 } else { 0.0 };
    }
    let t = ((x - edge0) / (edge1 - edge0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// C2-continuous quintic smootherstep `6 t^5 - 15 t^4 + 10 t^3` on `0..=1` (ADR-16528).
#[inline]
pub(crate) fn smootherstep(t: f32) -> f32 {
    let s = t.clamp(0.0, 1.0);
    (s * s * s * (s * (s * 6.0 - 15.0) + 10.0)).clamp(0.0, 1.0)
}

/// Deterministic PCG output hash mapping `(seed, channel)` to `[0, 1)` (mirrors `water_swash.wgsl`).
#[inline]
pub(crate) fn swash_seed_hash(seed: u32, channel: u32) -> f32 {
    let mut v = seed.wrapping_mul(747_796_405).wrapping_add(2_891_336_453);
    v ^= channel.wrapping_mul(2_654_435_769);
    v = v.wrapping_mul(747_796_405).wrapping_add(2_891_336_453);
    v = ((v >> ((v >> 28).wrapping_add(4))) ^ v).wrapping_mul(277_803_737);
    v = (v >> 22) ^ v;
    (v >> 8) as f32 * (1.0 / 16_777_216.0)
}

#[inline]
fn mix(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

/// Smooth deep-water Courant transition (from Swash `water.wgsl` `deep_share`).
#[inline]
pub(crate) fn deep_share(h: f32) -> f32 {
    smoothstep(0.6, 1.5, h)
}

/// Upwinded face depth between adjacent cells `a` and `b` for face velocity `vel`
/// (Stelling & Duinmeijer 2003, Swash `water.wgsl`).
#[inline]
pub(crate) fn face_depth(a: [f32; 4], b: [f32; 4], vel: f32) -> f32 {
    let bed = a[3].max(b[3]);
    let za = a[0] + a[3];
    let zb = b[0] + b[3];
    let up = if vel > 0.0 {
        za
    } else if vel < 0.0 {
        zb
    } else {
        za.max(zb)
    };
    (up - bed).max(0.0)
}

/// Courant-limited effective gravity on a face (Swash `water.wgsl` `face_gravity`).
#[inline]
pub(crate) fn face_gravity(a: [f32; 4], b: [f32; 4], k: f32, g: f32) -> f32 {
    let h = ((a[0] + a[3]).max(b[0] + b[3]) - a[3].max(b[3])).max(1.0e-4);
    let cap = SWASH_WAVE_COURANT * SWASH_WAVE_COURANT / (k * k * h).max(1.0e-12);
    g.min(cap)
}

/// Nonlinear pore-emptying drying step for wet sand (Swash `surf.wgsl` `damp_dry`).
#[inline]
pub(crate) fn damp_dry(wetness: f32, dt: f32, dry_seconds: f32) -> f32 {
    let t_dry = dry_seconds.max(1.0);
    (wetness - dt * (0.45 + 0.55 * wetness) * 1.45 / t_dry).max(0.0)
}

/// Bore face profile `integral of 20 t (1 - t)^3` (Swash `surf.wgsl` `front_profile`).
#[inline]
pub(crate) fn front_profile(t: f32) -> f32 {
    let s = t.clamp(0.0, 1.0);
    s * s * (10.0 + s * (-20.0 + s * (15.0 - 4.0 * s)))
}

/// Bore face width in meters (Swash `surf.wgsl` `front_width`).
#[inline]
pub(crate) fn front_width(height: f32, strength: f32, dx: f32) -> f32 {
    let min_w = 2.5 * dx;
    let max_w = FRONT_REACH.max(min_w);
    (mix(1.5, 2.7, strength) * height + 0.05).clamp(min_w, max_w)
}

/// Strain ratio of a 2D drift Jacobian (Swash `foam.wgsl` `foam_strain`).
#[inline]
pub(crate) fn foam_strain_ratio(j00: f32, j10: f32, j01: f32, j11: f32) -> f32 {
    let det = j00 * j11 - j01 * j10;
    let sum = j00 * j00 + j10 * j10 + j01 * j01 + j11 * j11;
    let root = (sum * sum - 4.0 * det * det).max(0.0).sqrt();
    let big = (0.5 * (sum + root)).max(1.0e-4).sqrt();
    let small = (0.5 * (sum - root)).max(0.0).sqrt().max(0.05 * big);
    big / small
}

/// Incident shallow-water wave elevation and strip-local orbital velocity at world `(x, z)` and
/// time `t` (ADR-16505, ADR-16528).
///
/// When `config.wave_variation > 0` and the along-shore strip length accommodates oblique gravity
/// wave harmonics, superposes three deterministic, seedable directional sidebands whose transverse
/// wavenumbers are exact integer harmonics of `2 pi / L_along` (strictly periodic along the strip
/// and energy-preserving). Returns `(eta, [u_local, v_local])`.
#[inline]
pub(crate) fn incident_wave(
    config: &SwashConfig,
    p: [f32; 2],
    time: f32,
    still_depth: f32,
) -> (f32, [f32; 2]) {
    if config.wave_amplitude <= 0.0 || still_depth <= SWASH_DRY {
        return (0.0, [0.0, 0.0]);
    }
    let dir_w = config.unit_wave_dir();
    let perp_w = [-dir_w[1], dir_w[0]];
    let (ax, az) = config.strip_axes();
    let dir_local = [
        dir_w[0] * ax[0] + dir_w[1] * ax[1],
        dir_w[0] * az[0] + dir_w[1] * az[1],
    ];
    let [nx, nz] = config.grid_size();
    let span_x = nx as f32 * config.cell_size;
    let span_z = nz as f32 * config.cell_size;
    let l_along = if dir_local[1].abs() >= dir_local[0].abs() {
        span_x
    } else {
        span_z
    };

    let omega = std::f32::consts::TAU / config.wave_period.max(0.5);
    let c = (config.gravity * still_depth.max(0.05)).sqrt().max(0.05);
    let k = omega / c;
    let s_prop = p[0] * dir_w[0] + p[1] * dir_w[1];
    let s_along = p[0] * perp_w[0] + p[1] * perp_w[1];

    let v = config.wave_variation.clamp(0.0, 1.0);
    let m_max = if v > 0.0 && l_along > 0.0 {
        (0.50 * k * l_along / std::f32::consts::TAU).floor() as i32
    } else {
        0
    };

    let (eta, vel_w) = if m_max < 1 {
        let phase = k * s_prop - omega * time;
        let eta = config.wave_amplitude * phase.cos();
        let u_mag = (config.gravity / c) * eta;
        (eta, [u_mag * dir_w[0], u_mag * dir_w[1]])
    } else {
        let m1 = ((m_max * 2) / 5).max(1) as f32;
        let m2 = -(((m_max * 3) / 5).max(1) as f32);
        let sgn3 = if swash_seed_hash(config.wave_seed, 4) < 0.5 {
            1.0
        } else {
            -1.0
        };
        let m3 = sgn3 * (m_max as f32);

        let w0 = 1.0 - 0.35 * v;
        let w1 = 0.42 * v;
        let w2 = 0.36 * v;
        let w3 = 0.28 * v;
        let inv_rms = 1.0 / (w0 * w0 + w1 * w1 + w2 * w2 + w3 * w3).sqrt();
        let phi1 = std::f32::consts::TAU * swash_seed_hash(config.wave_seed, 1);
        let phi2 = std::f32::consts::TAU * swash_seed_hash(config.wave_seed, 2);
        let phi3 = std::f32::consts::TAU * swash_seed_hash(config.wave_seed, 3);

        let comps = [
            (0.0f32, 1.0f32, w0 * inv_rms, 0.0f32),
            (m1, 0.91f32, w1 * inv_rms, phi1),
            (m2, 1.09f32, w2 * inv_rms, phi2),
            (m3, 0.83f32, w3 * inv_rms, phi3),
        ];

        let mut eta_sum = 0.0f32;
        let mut vx_sum = 0.0f32;
        let mut vz_sum = 0.0f32;
        let k_step = std::f32::consts::TAU / l_along;
        for (m, f_scale, w, phi) in comps {
            let omega_j = omega * f_scale;
            let k_j = omega_j / c;
            let k_t = m * k_step;
            let k_n = (k_j * k_j - k_t * k_t).max(1.0e-6).sqrt();
            let phase = k_n * s_prop + k_t * s_along - omega_j * time + phi;
            let eta_j = config.wave_amplitude * w * phase.cos();
            let u_mag = (config.gravity / c) * eta_j / k_j.max(1.0e-5);
            eta_sum += eta_j;
            vx_sum += u_mag * (k_n * dir_w[0] + k_t * perp_w[0]);
            vz_sum += u_mag * (k_n * dir_w[1] + k_t * perp_w[1]);
        }
        (eta_sum, [vx_sum, vz_sum])
    };

    let vel_local = [
        vel_w[0] * ax[0] + vel_w[1] * ax[1],
        vel_w[0] * az[0] + vel_w[1] * az[1],
    ];
    (eta, vel_local)
}

/// CPU reference implementation of the B1 shallow-water swash solver and B2 surf pass (ADR-16505).
///
/// Mirrors `water_swash.wgsl` cell for cell and is used by unit tests, analytic lab checks, and
/// GPU parity checks.
#[derive(Debug, Clone)]
pub struct SwashSim {
    config: SwashConfig,
    nx: usize,
    nz: usize,
    /// Per-cell shallow-water state `[h, u, v, bed]`.
    state: Vec<[f32; 4]>,
    scratch: Vec<[f32; 4]>,
    /// Per-cell reconstructed surface `[level, depth, roller_intensity, bore_speed]`.
    surface: Vec<[f32; 4]>,
    /// Per-cell surface slope and roller `[sx, sz, roller_intensity, bore_speed]`.
    slope: Vec<[f32; 4]>,
    /// Per-cell surf foam `[density, bubbles, suspended_sand, max_climb_height]`.
    foam: Vec<[f32; 4]>,
    foam_scratch: Vec<[f32; 4]>,
    /// Per-cell dual-phase drift offsets `[dxA, dzA, dxB, dzB]`.
    drift: Vec<[f32; 4]>,
    drift_scratch: Vec<[f32; 4]>,
    /// Per-cell wetness mask `[wetness_01, last_wet_time_s]`.
    wetness: Vec<[f32; 2]>,
    sim_time: f32,
    drift_clock: f32,
    drift_mix: f32,
    frames_stepped: u64,
    last_substeps: u32,
}

impl SwashSim {
    /// Creates a new CPU swash simulation initialized to still water at `config.sea_level` over
    /// `bed`.
    ///
    /// # Errors
    ///
    /// Returns [`SwashError`] if `config` fails validation.
    pub fn new(config: SwashConfig, bed: &dyn SwashBedSource) -> Result<Self, SwashError> {
        config.validate()?;
        let [nx_u, nz_u] = config.grid_size();
        let (nx, nz) = (nx_u as usize, nz_u as usize);
        let total = nx * nz;
        let mut state = vec![[0.0; 4]; total];
        let mut wetness = vec![[0.0, -1.0]; total];
        let mut surface = vec![[0.0; 4]; total];
        let mut foam = vec![[0.0; 4]; total];
        for j in 0..nz {
            for i in 0..nx {
                let idx = j * nx + i;
                let [x, z] = config.cell_center(i as u32, j as u32);
                let b = bed.bed_height(x, z);
                let b = if b.is_finite() { b } else { config.sea_level };
                let h = (config.sea_level - b).max(0.0);
                state[idx] = [h, 0.0, 0.0, b];
                surface[idx] = [b + h, h, 0.0, 0.0];
                foam[idx] = [0.0, 0.0, 0.0, b];
                if h >= SWASH_WETNESS_THRESHOLD {
                    wetness[idx] = [1.0, 0.0];
                }
            }
        }
        Ok(Self {
            config,
            nx,
            nz,
            scratch: state.clone(),
            state,
            surface,
            slope: vec![[0.0; 4]; total],
            foam_scratch: foam.clone(),
            foam,
            drift: vec![[0.0; 4]; total],
            drift_scratch: vec![[0.0; 4]; total],
            wetness,
            sim_time: 0.0,
            drift_clock: 0.0,
            drift_mix: 0.0,
            frames_stepped: 0,
            last_substeps: 0,
        })
    }

    /// Returns the active [`SwashConfig`].
    #[must_use]
    pub const fn config(&self) -> &SwashConfig {
        &self.config
    }

    /// Grid dimensions `[nx, nz]`.
    #[must_use]
    pub const fn grid_size(&self) -> [u32; 2] {
        [self.nx as u32, self.nz as u32]
    }

    /// Current elapsed simulation time (s).
    #[must_use]
    pub const fn sim_time(&self) -> f32 {
        self.sim_time
    }

    /// Current dual-phase drift blend weight `weight_b` in `0..=1`.
    #[must_use]
    pub const fn drift_mix(&self) -> f32 {
        self.drift_mix
    }

    /// Per-cell shallow-water state `[h, u, v, bed]`, row-major (`x` fastest).
    #[must_use]
    pub fn state(&self) -> &[[f32; 4]] {
        &self.state
    }

    /// Mutable access to per-cell shallow-water state `[h, u, v, bed]` for custom test fixtures.
    pub fn state_mut(&mut self) -> &mut [[f32; 4]] {
        &mut self.state
    }

    /// Per-cell reconstructed surf surface `[level, depth, roller_intensity, bore_speed]`.
    #[must_use]
    pub fn surface(&self) -> &[[f32; 4]] {
        &self.surface
    }

    /// Per-cell surface slope and roller `[sx, sz, roller_intensity, bore_speed]`.
    #[must_use]
    pub fn slope(&self) -> &[[f32; 4]] {
        &self.slope
    }

    /// Per-cell surf foam `[density, bubbles, suspended_sand, max_climb_height]`.
    #[must_use]
    pub fn foam(&self) -> &[[f32; 4]] {
        &self.foam
    }

    /// Per-cell dual-phase drift offsets `[dxA, dzA, dxB, dzB]`.
    #[must_use]
    pub fn drift(&self) -> &[[f32; 4]] {
        &self.drift
    }

    /// Per-cell wetness mask `[wetness_01, last_wet_time_s]`.
    #[must_use]
    pub fn wetness(&self) -> &[[f32; 2]] {
        &self.wetness
    }

    /// Updates bed heights from `bed` while leaving every cell's water depth `h` unchanged.
    ///
    /// Digging a crater in dry sand lowers `bed` with `h = 0`, preserving total water volume;
    /// subsequent steps allow adjacent water to spill into the crater under the pressure gradient.
    pub fn sync_bed(&mut self, bed: &dyn SwashBedSource) {
        for j in 0..self.nz {
            for i in 0..self.nx {
                let idx = j * self.nx + i;
                let [x, z] = self.config.cell_center(i as u32, j as u32);
                let b = bed.bed_height(x, z);
                if b.is_finite() {
                    self.state[idx][3] = b;
                }
            }
        }
    }

    /// Resets water back to still sea level over the current bed.
    pub fn reset_to_sea_level(&mut self) {
        for (idx, cell) in self.state.iter_mut().enumerate() {
            let b = cell[3];
            let h = (self.config.sea_level - b).max(0.0);
            *cell = [h, 0.0, 0.0, b];
            self.surface[idx] = [b + h, h, 0.0, 0.0];
            self.slope[idx] = [0.0; 4];
            self.foam[idx] = [0.0, 0.0, 0.0, b];
            self.drift[idx] = [0.0; 4];
            self.wetness[idx] = if h >= SWASH_WETNESS_THRESHOLD {
                [1.0, 0.0]
            } else {
                [0.0, -1.0]
            };
        }
        self.sim_time = 0.0;
        self.drift_clock = 0.0;
        self.drift_mix = 0.0;
        self.frames_stepped = 0;
        self.last_substeps = 0;
    }

    /// Total water volume (`m^3`) across the strip.
    #[must_use]
    pub fn total_volume(&self) -> f64 {
        let cell_area = f64::from(self.config.cell_size) * f64::from(self.config.cell_size);
        self.state.iter().map(|s| f64::from(s[0])).sum::<f64>() * cell_area
    }

    /// Total mechanical energy (potential relative to minimum bed + kinetic, in `J / rho`)
    /// integrated over the strip.
    #[must_use]
    pub fn total_energy(&self) -> f64 {
        let cell_area = f64::from(self.config.cell_size) * f64::from(self.config.cell_size);
        let g = f64::from(self.config.gravity);
        let min_bed = self
            .state
            .iter()
            .map(|s| f64::from(s[3]))
            .fold(f64::INFINITY, f64::min);
        let mut energy = 0.0f64;
        for j in 0..self.nz {
            for i in 0..self.nx {
                let idx = j * self.nx + i;
                let c = self.state[idx];
                let h = f64::from(c[0]);
                if h <= 0.0 {
                    continue;
                }
                let b_rel = f64::from(c[3]) - min_bed;
                let pot = 0.5 * g * ((b_rel + h) * (b_rel + h) - b_rel * b_rel);
                let w = if i > 0 { self.state[idx - 1][1] } else { 0.0 };
                let n = if j > 0 { self.state[idx - self.nx][2] } else { 0.0 };
                let u_c = 0.5 * f64::from(w + c[1]);
                let v_c = 0.5 * f64::from(n + c[2]);
                let kin = 0.5 * h * (u_c * u_c + v_c * v_c);
                energy += (pot + kin) * cell_area;
            }
        }
        energy
    }

    /// Moves the strip origin to `new_origin` (snapped to the cell lattice in strip-local space),
    /// preserving all overlapping cell states (`h, u, v, bed`, surface, slope, foam, drift, and
    /// wetness) without resetting or popping (ADR-16528). Newly uncovered cells enter inside the
    /// outer fade margin initialized to still water over `bed`. Returns `true` if any cells
    /// overlapped and were carried over.
    pub fn recenter(&mut self, new_origin: [f32; 2], bed: &dyn SwashBedSource) -> bool {
        if !new_origin[0].is_finite() || !new_origin[1].is_finite() {
            return false;
        }
        let dx = self.config.cell_size;
        let [dlx, dlz] = self.config.local_coords(new_origin[0], new_origin[1]);
        let di = (dlx / dx).round() as isize;
        let dj = (dlz / dx).round() as isize;
        if di == 0 && dj == 0 {
            return true;
        }
        let (ax, az) = self.config.strip_axes();
        let snapped = [
            self.config.origin[0] + (di as f32 * dx) * ax[0] + (dj as f32 * dx) * az[0],
            self.config.origin[1] + (di as f32 * dx) * ax[1] + (dj as f32 * dx) * az[1],
        ];
        self.config.origin = snapped;

        let nx = self.nx;
        let nz = self.nz;
        let total = nx * nz;
        let mut next_state = vec![[0.0f32; 4]; total];
        let mut next_surface = vec![[0.0f32; 4]; total];
        let mut next_slope = vec![[0.0f32; 4]; total];
        let mut next_foam = vec![[0.0f32; 4]; total];
        let mut next_drift = vec![[0.0f32; 4]; total];
        let mut next_wet = vec![[0.0f32, -1.0f32]; total];
        let mut overlapped = false;

        for j in 0..nz {
            for i in 0..nx {
                let dst = j * nx + i;
                let oi = i as isize + di;
                let oj = j as isize + dj;
                if oi >= 0 && oi < nx as isize && oj >= 0 && oj < nz as isize {
                    let src = oj as usize * nx + oi as usize;
                    next_state[dst] = self.state[src];
                    next_surface[dst] = self.surface[src];
                    next_slope[dst] = self.slope[src];
                    next_foam[dst] = self.foam[src];
                    next_drift[dst] = self.drift[src];
                    next_wet[dst] = self.wetness[src];
                    overlapped = true;
                } else {
                    let [x, z] = self.config.cell_center(i as u32, j as u32);
                    let b = bed.bed_height(x, z);
                    let b = if b.is_finite() { b } else { self.config.sea_level };
                    let h = (self.config.sea_level - b).max(0.0);
                    next_state[dst] = [h, 0.0, 0.0, b];
                    next_surface[dst] = [b + h, h, 0.0, 0.0];
                    next_foam[dst] = [0.0, 0.0, 0.0, b];
                    if h >= SWASH_WETNESS_THRESHOLD {
                        next_wet[dst] = [1.0, self.sim_time];
                    }
                }
            }
        }
        self.state = next_state;
        self.surface = next_surface;
        self.slope = next_slope;
        self.foam = next_foam;
        self.drift = next_drift;
        self.wetness = next_wet;
        overlapped
    }

    /// Exports the current wetness / last-wet-time mask as a [`SwashWetnessMask`] with CPU cells.
    #[must_use]
    pub fn wetness_mask(&self) -> SwashWetnessMask {
        SwashWetnessMask {
            origin: self.config.origin,
            yaw: self.config.yaw,
            grid_size: self.grid_size(),
            cell_size: self.config.cell_size,
            sim_time_s: self.sim_time,
            format: wgpu::TextureFormat::Rg32Float,
            texture_view: None,
            cpu_cells: Some(Arc::from(self.wetness.as_slice())),
        }
    }

    /// Computes live [`SwashStats`] over the current CPU buffers.
    #[must_use]
    pub fn stats(&self) -> SwashStats {
        let mut max_depth = 0.0f32;
        let mut max_speed = 0.0f32;
        let mut wet_cells = 0u32;
        let mut damp_cells = 0u32;
        let mut max_foam = 0.0f32;
        let mut foam_sum = 0.0f64;
        let mut bore_cells = 0u32;
        for idx in 0..self.state.len() {
            let s = self.state[idx];
            if s[0] > max_depth {
                max_depth = s[0];
            }
            let speed = (s[1] * s[1] + s[2] * s[2]).sqrt();
            if speed > max_speed {
                max_speed = speed;
            }
            if s[0] > SWASH_DRY {
                wet_cells += 1;
                foam_sum += f64::from(self.foam[idx][0]);
            }
            if self.wetness[idx][0] > 0.05 {
                damp_cells += 1;
            }
            if self.foam[idx][0] > max_foam {
                max_foam = self.foam[idx][0];
            }
            if self.surface[idx][2] > 0.05 {
                bore_cells += 1;
            }
        }
        let mean_foam = if wet_cells > 0 {
            (foam_sum / f64::from(wet_cells)) as f32
        } else {
            0.0
        };
        SwashStats {
            enabled: true,
            grid_size: self.grid_size(),
            strip_size: self.config.strip_size,
            cell_size: self.config.cell_size,
            frames_stepped: self.frames_stepped,
            last_substeps: self.last_substeps,
            sim_time_s: self.sim_time,
            drift_mix: self.drift_mix,
            water_volume_m3: self.total_volume(),
            max_depth_m: max_depth,
            max_speed_m_s: max_speed,
            wet_cells,
            damp_cells,
            max_foam,
            mean_foam,
            bore_cells,
            gpu_bytes: 0,
            last_gpu_ms: None,
        }
    }

    #[inline]
    fn load_clamped(buf: &[[f32; 4]], nx: usize, nz: usize, i: isize, j: isize) -> [f32; 4] {
        let ci = i.clamp(0, nx as isize - 1) as usize;
        let cj = j.clamp(0, nz as isize - 1) as usize;
        buf[cj * nx + ci]
    }

    #[inline]
    fn sample_bilinear_vec4(buf: &[[f32; 4]], nx: usize, nz: usize, u: f32, v: f32) -> [f32; 4] {
        let px = u * nx as f32 - 0.5;
        let py = v * nz as f32 - 0.5;
        let i0 = px.floor() as isize;
        let j0 = py.floor() as isize;
        let fx = px - i0 as f32;
        let fy = py - j0 as f32;
        let t00 = Self::load_clamped(buf, nx, nz, i0, j0);
        let t10 = Self::load_clamped(buf, nx, nz, i0 + 1, j0);
        let t01 = Self::load_clamped(buf, nx, nz, i0, j0 + 1);
        let t11 = Self::load_clamped(buf, nx, nz, i0 + 1, j0 + 1);
        std::array::from_fn(|c| mix(mix(t00[c], t10[c], fx), mix(t01[c], t11[c], fx), fy))
    }

    /// Computes the adaptive Courant substep count and substep `dt` for a frame of length
    /// `frame_dt`.
    #[must_use]
    pub fn choose_substeps(&self, frame_dt: f32) -> (u32, f32) {
        let mut deepest = 0.05f32;
        let mut fastest = 0.0f32;
        for s in &self.state {
            if s[0] > deepest {
                deepest = s[0];
            }
            let fast = s[1].abs().max(s[2].abs()) * deep_share(s[0]);
            if fast > fastest {
                fastest = fast;
            }
        }
        let dx = self.config.cell_size;
        let dt_wave = (0.62 * dx) / ((self.config.gravity * deepest).sqrt() + 1.6);
        let dt_flow = (SWASH_FLOW_COURANT_DEEP * dx) / (1.1 * fastest).max(1.0e-3);
        let dt_max = dt_wave.min(dt_flow);
        let steps = ((frame_dt / dt_max).ceil() as u32).clamp(1, SWASH_MAX_SUBSTEPS);
        let dt = (frame_dt / steps as f32).min(dt_max);
        (steps, dt)
    }

    /// Advances both the B1 shallow-water solver and the B2 surf/foam/wetness pass by `frame_dt`
    /// seconds. Returns the number of B1 substeps executed.
    pub fn step(&mut self, frame_dt: f32) -> u32 {
        let _span = tracing::debug_span!("swash_cpu_step").entered();
        if !frame_dt.is_finite() || frame_dt <= 0.0 {
            return 0;
        }
        let (steps, dt) = self.choose_substeps(frame_dt);
        self.last_substeps = steps;

        // Sanitize any non-finite cell state before stepping.
        for s in &mut self.state {
            if !(s[0].is_finite() && s[1].is_finite() && s[2].is_finite() && s[3].is_finite()) {
                let b = if s[3].is_finite() {
                    s[3]
                } else {
                    self.config.sea_level
                };
                *s = [(self.config.sea_level - b).max(0.0), 0.0, 0.0, b];
            }
        }

        for s in 0..steps {
            let sub_time = self.sim_time + dt * (s + 1) as f32;
            self.step_momentum(dt);
            self.step_continuity(dt, sub_time);
        }

        // Dual-phase 2.4 s drift clock (Swash Water.ts).
        let half = SWASH_DRIFT_PERIOD * 0.5;
        let before = (self.drift_clock / half).floor() as i64;
        self.drift_clock += frame_dt;
        let now = (self.drift_clock / half).floor() as i64;
        let drift_reset: u32 = if now != before {
            if (now & 1) == 0 { 1 } else { 2 }
        } else {
            0
        };
        let phase = (self.drift_clock % SWASH_DRIFT_PERIOD) / SWASH_DRIFT_PERIOD;
        self.drift_mix = (1.0 - 2.0 * phase).abs();

        self.sim_time += dt * steps as f32;
        self.step_surf(frame_dt, drift_reset);
        self.frames_stepped += 1;
        steps
    }

    /// B1 momentum pass (Stelling & Duinmeijer 2003, Swash `water.wgsl` `momentum`).
    fn step_momentum(&mut self, dt: f32) {
        let nx = self.nx;
        let nz = self.nz;
        let dx = self.config.cell_size;
        let g = self.config.gravity;
        let manning = self.config.manning;
        let k = dt / dx;
        let calm = self.config.calm.min(0.07 * dx * dx / dt) * dt / (dx * dx);

        for j in 0..nz {
            let ji = j as isize;
            for i in 0..nx {
                let ii = i as isize;
                let idx = j * nx + i;
                let c = self.state[idx];
                let e = Self::load_clamped(&self.state, nx, nz, ii + 1, ji);
                let w = Self::load_clamped(&self.state, nx, nz, ii - 1, ji);
                let s = Self::load_clamped(&self.state, nx, nz, ii, ji + 1);
                let n = Self::load_clamped(&self.state, nx, nz, ii, ji - 1);

                if c[0] + e[0] + s[0] < SWASH_DRY {
                    self.scratch[idx] = [c[0], 0.0, 0.0, c[3]];
                    continue;
                }

                let ee = Self::load_clamped(&self.state, nx, nz, ii + 2, ji);
                let ss = Self::load_clamped(&self.state, nx, nz, ii, ji + 2);
                let se = Self::load_clamped(&self.state, nx, nz, ii + 1, ji + 1);
                let ne = Self::load_clamped(&self.state, nx, nz, ii + 1, ji - 1);
                let sw = Self::load_clamped(&self.state, nx, nz, ii - 1, ji + 1);

                let head_c = c[0] + c[3];

                let qx_w = face_depth(w, c, w[1]) * w[1];
                let h_e = face_depth(c, e, c[1]);
                let qx_c = h_e * c[1];
                let qx_e = face_depth(e, ee, e[1]) * e[1];
                let qz_n = face_depth(n, c, n[2]) * n[2];
                let h_s = face_depth(c, s, c[2]);
                let qz_c = h_s * c[2];
                let qz_s = face_depth(s, ss, s[2]) * s[2];
                let qz_e = face_depth(e, se, e[2]) * e[2];
                let qz_ne = face_depth(ne, e, ne[2]) * ne[2];
                let qx_s = face_depth(s, se, s[1]) * s[1];
                let qx_sw = face_depth(sw, s, sw[1]) * sw[1];

                let out_c = qx_c - qx_w + qz_c - qz_n;
                let out_e = qx_e - qx_c + qz_e - qz_ne;
                let out_s = qx_s - qx_sw + qz_s - qz_c;

                let mut u = 0.0f32;
                if h_e > SWASH_DRY && i + 1 < nx {
                    let hm = (0.5 * (c[0] + e[0])).max(0.5 * h_e);
                    let a = 0.5 * (qx_w + qx_c);
                    let b = 0.5 * (qx_c + qx_e);
                    let fc = 0.5 * (qz_n + qz_ne);
                    let fd = 0.5 * (qz_c + qz_e);
                    let adv = a.max(0.0) * (c[1] - w[1])
                        + b.min(0.0) * (e[1] - c[1])
                        + fc.max(0.0) * (c[1] - n[1])
                        + fd.min(0.0) * (s[1] - c[1]);
                    let head_e = e[0] + e[3];
                    u = c[1] - k * adv / hm.max(0.004) - face_gravity(c, e, k, g) * k * (head_e - head_c)
                        + calm * smoothstep(0.015, 0.12, c[0].min(e[0])) * (out_e - out_c) / hm.max(0.004);
                    let vm = 0.25 * (c[2] + e[2] + n[2] + ne[2]);
                    let speed = (u * u + vm * vm).sqrt();
                    let hf = hm.max(0.002);
                    u /= 1.0 + dt * (g * manning * manning * speed / hf.powf(4.0 / 3.0) + 3.0e-6 / (hf * hf));
                    let cap = (mix(SWASH_FLOW_COURANT_THIN, SWASH_FLOW_COURANT_DEEP, deep_share(hf)) / k)
                        .min(3.2 * (g * (hf + 0.02)).sqrt());
                    u = u.clamp(-cap, cap);
                }

                let mut v = 0.0f32;
                if h_s > SWASH_DRY && j + 1 < nz {
                    let hm = (0.5 * (c[0] + s[0])).max(0.5 * h_s);
                    let a = 0.5 * (qz_n + qz_c);
                    let b = 0.5 * (qz_c + qz_s);
                    let fc = 0.5 * (qx_w + qx_sw);
                    let fd = 0.5 * (qx_c + qx_s);
                    let adv = a.max(0.0) * (c[2] - n[2])
                        + b.min(0.0) * (s[2] - c[2])
                        + fc.max(0.0) * (c[2] - w[2])
                        + fd.min(0.0) * (e[2] - c[2]);
                    let head_s = s[0] + s[3];
                    v = c[2] - k * adv / hm.max(0.004) - face_gravity(c, s, k, g) * k * (head_s - head_c)
                        + calm * smoothstep(0.015, 0.12, c[0].min(s[0])) * (out_s - out_c) / hm.max(0.004);
                    let um = 0.25 * (c[1] + s[1] + w[1] + sw[1]);
                    let speed = (v * v + um * um).sqrt();
                    let hf = hm.max(0.002);
                    v /= 1.0 + dt * (g * manning * manning * speed / hf.powf(4.0 / 3.0) + 3.0e-6 / (hf * hf));
                    let cap = (mix(SWASH_FLOW_COURANT_THIN, SWASH_FLOW_COURANT_DEEP, deep_share(hf)) / k)
                        .min(3.2 * (g * (hf + 0.02)).sqrt());
                    v = v.clamp(-cap, cap);
                }

                self.scratch[idx] = [c[0], u, v, c[3]];
            }
        }
        std::mem::swap(&mut self.state, &mut self.scratch);
    }

    /// B1 continuity pass and offshore swell relaxation rim (Swash `water.wgsl` `continuity`).
    fn step_continuity(&mut self, dt: f32, sub_time: f32) {
        let nx = self.nx;
        let nz = self.nz;
        let dx = self.config.cell_size;
        let k = dt / dx;
        let rim = self.config.rim_width;
        let edges = self.config.rim_edges;
        let side_taper = self.config.side_taper_width();
        let forces_x = (edges & (RIM_EDGE_NEG_X | RIM_EDGE_POS_X)) != 0;
        let forces_z = (edges & (RIM_EDGE_NEG_Z | RIM_EDGE_POS_Z)) != 0;

        for j in 0..nz {
            let ji = j as isize;
            for i in 0..nx {
                let ii = i as isize;
                let idx = j * nx + i;
                let c = self.state[idx];
                let e = Self::load_clamped(&self.state, nx, nz, ii + 1, ji);
                let s = Self::load_clamped(&self.state, nx, nz, ii, ji + 1);
                let mut w = Self::load_clamped(&self.state, nx, nz, ii - 1, ji);
                let mut n = Self::load_clamped(&self.state, nx, nz, ii, ji - 1);
                if i == 0 {
                    w[1] = 0.0;
                }
                if j == 0 {
                    n[2] = 0.0;
                }
                let qx_e = if i + 1 < nx {
                    face_depth(c, e, c[1]) * c[1]
                } else {
                    0.0
                };
                let qx_w = if i > 0 { face_depth(w, c, w[1]) * w[1] } else { 0.0 };
                let qz_s = if j + 1 < nz {
                    face_depth(c, s, c[2]) * c[2]
                } else {
                    0.0
                };
                let qz_n = if j > 0 { face_depth(n, c, n[2]) * n[2] } else { 0.0 };
                let out = (qx_e - qx_w) + (qz_s - qz_n);
                let mut next = c;
                next[0] = (c[0] - k * out).max(0.0);

                let dist_neg_x = (i as f32 + 0.5) * dx;
                let dist_pos_x = ((nx - 1 - i) as f32 + 0.5) * dx;
                let dist_neg_z = (j as f32 + 0.5) * dx;
                let dist_pos_z = ((nz - 1 - j) as f32 + 0.5) * dx;
                let dist_side = if forces_z && !forces_x {
                    dist_neg_x.min(dist_pos_x)
                } else if forces_x && !forces_z {
                    dist_neg_z.min(dist_pos_z)
                } else {
                    f32::INFINITY
                };

                if rim > 0.0 && edges != 0 {
                    let mut dist = f32::INFINITY;
                    if (edges & RIM_EDGE_NEG_X) != 0 {
                        dist = dist.min(dist_neg_x);
                    }
                    if (edges & RIM_EDGE_POS_X) != 0 {
                        dist = dist.min(dist_pos_x);
                    }
                    if (edges & RIM_EDGE_NEG_Z) != 0 {
                        dist = dist.min(dist_neg_z);
                    }
                    if (edges & RIM_EDGE_POS_Z) != 0 {
                        dist = dist.min(dist_pos_z);
                    }
                    if dist < rim {
                        let q = 1.0 - dist / rim;
                        let still_depth = self.config.sea_level - c[3];
                        let f = (1.0 - (-dt * 14.0 * q * q).exp()) * smoothstep(0.1, 0.6, still_depth);
                        if f > 0.0 {
                            let p = self.config.cell_center(i as u32, j as u32);
                            let (mut eta, mut vel) = incident_wave(&self.config, p, sub_time, still_depth);
                            if side_taper > 0.0 {
                                let taper = smootherstep(dist_side / side_taper);
                                eta *= taper;
                                vel[0] *= taper;
                                vel[1] *= taper;
                            }
                            let target_h = (self.config.sea_level + eta - next[3]).max(0.0);
                            next[0] = mix(next[0], target_h, f);
                            next[1] = mix(next[1], vel[0], f);
                            next[2] = mix(next[2], vel[1], f);
                        }
                    }
                }
                if side_taper > 0.0 {
                    let sponge_w = 0.45 * side_taper;
                    if dist_side < sponge_w {
                        let qs = 1.0 - dist_side / sponge_w;
                        let still_depth = self.config.sea_level - next[3];
                        let fs = (1.0 - (-dt * 4.5 * qs * qs).exp()) * smoothstep(0.05, 0.4, still_depth);
                        if fs > 0.0 {
                            next[0] = mix(next[0], still_depth.max(0.0), fs);
                            next[1] = mix(next[1], 0.0, fs);
                            next[2] = mix(next[2], 0.0, fs);
                        }
                    }
                }

                self.scratch[idx] = next;
            }
        }
        std::mem::swap(&mut self.state, &mut self.scratch);
    }

    /// B2 surf pass: bore front detection, face redistribution, roller intensity, foam shedding
    /// and advection, dual-phase 2.4 s drift, and wetness / last-wet-time mask update.
    fn step_surf(&mut self, frame_dt: f32, drift_reset: u32) {
        let nx = self.nx;
        let nz = self.nz;
        let dx = self.config.cell_size;
        let g = self.config.gravity;
        let break_thresh = self.config.breaking_index * BREAKER_ONSET;

        // 1. Reconstruct base surface, detect bore fronts, and compute roller + face redistribution.
        for j in 0..nz {
            let ji = j as isize;
            for i in 0..nx {
                let ii = i as isize;
                let idx = j * nx + i;
                let c = self.state[idx];
                let e = Self::load_clamped(&self.state, nx, nz, ii + 1, ji);
                let w = Self::load_clamped(&self.state, nx, nz, ii - 1, ji);
                let s = Self::load_clamped(&self.state, nx, nz, ii, ji + 1);
                let n = Self::load_clamped(&self.state, nx, nz, ii, ji - 1);

                let z_c = c[0] + c[3];
                if c[0] <= SWASH_DRY {
                    self.surface[idx] = [c[3], 0.0, 0.0, 0.0];
                    continue;
                }

                // Light smoothing over wet neighbors (Swash surf.wgsl compose_cell).
                let mut z_sum = 4.0 * z_c;
                let mut h_sum = 4.0 * c[0];
                let mut w_sum = 4.0f32;
                for nb in [e, w, s, n] {
                    if nb[0] > SWASH_DRY && nb[3] <= z_c {
                        z_sum += 2.0 * (nb[0] + nb[3]);
                        h_sum += 2.0 * nb[0];
                        w_sum += 2.0;
                    }
                }
                let base_z = z_sum / w_sum;
                let base_h = h_sum / w_sum;

                // Steepness & bore-front direction (down the water drop).
                let zx = if e[0] > SWASH_DRY { e[0] + e[3] } else { z_c }
                    - if w[0] > SWASH_DRY { w[0] + w[3] } else { z_c };
                let zz = if s[0] > SWASH_DRY { s[0] + s[3] } else { z_c }
                    - if n[0] > SWASH_DRY { n[0] + n[3] } else { z_c };
                let grad = [zx / (2.0 * dx), zz / (2.0 * dx)];
                let steep = (grad[0] * grad[0] + grad[1] * grad[1]).sqrt();

                let mut roller_intensity = 0.0f32;
                let mut bore_speed = 0.0f32;
                let mut shift = 0.0f32;

                if steep >= FRONT_SLOPE && base_h >= FRONT_WET {
                    let dir = [-grad[0] / steep, -grad[1] / steep];
                    let off = 2.0;
                    let high = Self::load_clamped(
                        &self.state,
                        nx,
                        nz,
                        ii - (dir[0] * off).round() as isize,
                        ji - (dir[1] * off).round() as isize,
                    );
                    let low = Self::load_clamped(
                        &self.state,
                        nx,
                        nz,
                        ii + (dir[0] * off).round() as isize,
                        ji + (dir[1] * off).round() as isize,
                    );
                    let jump = ((high[0] + high[3]) - (low[0] + low[3])).max(0.0);
                    let h_high = high[0].max(0.01);
                    let ahead = (h_high - jump).max(0.0);
                    // Rankine-Hugoniot bore celerity (Swash surf.wgsl front_motion).
                    let u_high = [high[1], high[2]];
                    let u_low = [low[1], low[2]];
                    let speed = (u_high[0] * dir[0] + u_high[1] * dir[1])
                        + (0.5 * g * ahead * (h_high + ahead) / h_high).sqrt();
                    let conv = (u_high[0] - u_low[0]) * dir[0] + (u_high[1] - u_low[1]) * dir[1];
                    let backwash = (-(u_low[0] * dir[0] + u_low[1] * dir[1])).max(0.0);
                    let feed = low[0] + (2.0 * low[0]).min(backwash * backwash / (2.0 * g));
                    // Couple Swash's bore strength with Regia shore.rs McCowan breaking index H/h.
                    let breaker_ratio = jump / h_high.max(0.02);
                    let mccowan = smoothstep(break_thresh * 0.5, self.config.breaking_index, breaker_ratio);
                    let swash_str = smoothstep(0.05, 0.20, jump)
                        * smoothstep(0.01, 0.07, feed)
                        * smoothstep(0.12, 0.55, conv)
                        * smoothstep(0.15, 0.7, speed);
                    let strength = swash_str.max(mccowan * smoothstep(0.10, 0.45, conv));
                    bore_speed = speed.clamp(0.0, 6.0);
                    let width = front_width(jump, strength, dx);
                    let profile = front_profile(0.33);
                    roller_intensity = strength * smoothstep(0.005, 0.06, base_h);
                    // Gentle face redistribution: softens sharp solver cliffs without altering B1 state.
                    shift = (0.13 * roller_intensity * jump.min(0.45) - (1.0 - profile) * 0.02 * jump)
                        * (dx / width).min(1.0);
                }

                self.surface[idx] = [
                    base_z + shift,
                    (base_h + shift).max(0.0),
                    roller_intensity,
                    bore_speed,
                ];
            }
        }

        // 2. Sobel slope of the reconstructed surface (Swash surf.wgsl faces).
        let inv_8dx = 1.0 / (8.0 * dx);
        for j in 0..nz {
            let ji = j as isize;
            for i in 0..nx {
                let ii = i as isize;
                let idx = j * nx + i;
                let z = |ox: isize, oz: isize| Self::load_clamped(&self.surface, nx, nz, ii + ox, ji + oz)[0];
                let sx =
                    (z(1, -1) + 2.0 * z(1, 0) + z(1, 1) - z(-1, -1) - 2.0 * z(-1, 0) - z(-1, 1)) * inv_8dx;
                let sz =
                    (z(-1, 1) + 2.0 * z(0, 1) + z(1, 1) - z(-1, -1) - 2.0 * z(0, -1) - z(1, -1)) * inv_8dx;
                let surf = self.surface[idx];
                self.slope[idx] = [sx, sz, surf[2], surf[3]];
            }
        }

        // 3. Foam advection, bore/tip/breaking shedding, dual-phase 2.4 s drift, and wetness mask.
        let inv_span_x = 1.0 / (dx * nx as f32);
        let inv_span_z = 1.0 / (dx * nz as f32);
        let drift_reach = 0.094 * (frame_dt * 60.0).sqrt();
        let drift_ox = drift_reach * inv_span_x;
        let drift_oz = drift_reach * inv_span_z;

        for j in 0..nz {
            let ji = j as isize;
            for i in 0..nx {
                let ii = i as isize;
                let idx = j * nx + i;
                let c = self.state[idx];
                let e = Self::load_clamped(&self.state, nx, nz, ii + 1, ji);
                let w = Self::load_clamped(&self.state, nx, nz, ii - 1, ji);
                let s = Self::load_clamped(&self.state, nx, nz, ii, ji + 1);
                let n = Self::load_clamped(&self.state, nx, nz, ii, ji - 1);

                let h = c[0];
                let vel = [0.5 * (w[1] + c[1]), 0.5 * (n[2] + c[2])];
                let speed = (vel[0] * vel[0] + vel[1] * vel[1]).sqrt();

                let rise = -(face_depth(c, e, c[1]) * c[1] - face_depth(w, c, w[1]) * w[1]
                    + face_depth(c, s, c[2]) * c[2]
                    - face_depth(n, c, n[2]) * n[2])
                    / dx;
                let celerity = (g * h.max(0.03)).sqrt();
                let z = c[0] + c[3];
                let zx = if e[0] > SWASH_DRY { e[0] + e[3] } else { z }
                    - if w[0] > SWASH_DRY { w[0] + w[3] } else { z };
                let zz = if s[0] > SWASH_DRY { s[0] + s[3] } else { z }
                    - if n[0] > SWASH_DRY { n[0] + n[3] } else { z };
                let steep = (zx * zx + zz * zz).sqrt() / (2.0 * dx);
                let breaking = smoothstep(0.10, 0.36, rise / celerity)
                    * smoothstep(0.10, 0.34, steep)
                    * smoothstep(0.004, 0.03, h);

                let dry_near = u32::from(e[0] < SWASH_DRY)
                    + u32::from(w[0] < SWASH_DRY)
                    + u32::from(s[0] < SWASH_DRY)
                    + u32::from(n[0] < SWASH_DRY);
                let tip = if dry_near > 0 && h > SWASH_DRY && rise > 0.0 {
                    smoothstep(0.25, 0.9, speed)
                } else {
                    0.0
                };

                let surf_vel = [vel[0] * (1.0 + 0.12 * breaking), vel[1] * (1.0 + 0.12 * breaking)];
                let u = (i as f32 + 0.5) / nx as f32;
                let v = (j as f32 + 0.5) / nz as f32;
                let back_u = u - surf_vel[0] * frame_dt * inv_span_x;
                let back_v = v - surf_vel[1] * frame_dt * inv_span_z;
                let mut f = Self::sample_bilinear_vec4(&self.foam, nx, nz, back_u, back_v);
                for comp in &mut f {
                    *comp = comp.max(0.0);
                }

                let roller_intensity = self.surface[idx][2];
                let follow = 0.85 * smoothstep(0.0, 0.45, roller_intensity);
                if roller_intensity > 0.0 && h > SWASH_DRY {
                    let cap_x = 1.1 * self.config.foam_gain * roller_intensity;
                    let cap_y = 0.6 * roller_intensity;
                    let rate = 1.0 - (-frame_dt / 0.05).exp();
                    f[0] += (cap_x - f[0]).max(0.0) * rate;
                    f[1] += (cap_y - f[1]).max(0.0) * rate;
                }

                let div = ((c[1] - w[1]) + (c[2] - n[2])) / dx;
                f[0] *= 1.0 - (1.0 - follow) * (div * frame_dt).clamp(-0.10, 0.10) * smoothstep(0.0, 0.01, h);
                f[0] += (breaking * self.config.foam_gain * 9.0 + tip * 1.6) * frame_dt;
                f[1] += (breaking * 5.0) * frame_dt;
                f[2] += smoothstep(0.35, 1.5, speed)
                    * smoothstep(0.6, 0.03, h)
                    * smoothstep(SWASH_DRY, 0.01, h)
                    * 1.1
                    * frame_dt;

                let pace = (5.5 / self.config.foam_life) * mix(2.2, 1.0, smoothstep(0.0, 0.05, h));
                f[0] = f[0].min(2.0);
                f[0] = (f[0] * (-frame_dt * pace * (0.11 + 0.45 * f[0])).exp() - 0.012 * frame_dt).max(0.0);
                f[1] = (f[1].min(1.5) * (-frame_dt / 1.6).exp()).max(0.0);
                f[2] = (f[2].min(1.0) * (-frame_dt / mix(1.2, 5.0, smoothstep(0.02, 0.5, h))).exp()).max(0.0);

                let climb = (speed * speed / (2.0 * g) * 2.0 + 0.15 * breaking).min(0.7);
                let prev_line = self.foam[idx][3];
                f[3] = (prev_line - 0.004 * frame_dt).max(c[3]);
                if h > 0.004 {
                    f[3] = f[3].max(z + climb);
                }
                self.foam_scratch[idx] = f;

                // Dual-phase 2.4 s drift with strain relaxation (Swash foam.wgsl).
                let dc = Self::sample_bilinear_vec4(&self.drift, nx, nz, back_u, back_v);
                let de = Self::sample_bilinear_vec4(&self.drift, nx, nz, back_u + drift_ox, back_v);
                let dw = Self::sample_bilinear_vec4(&self.drift, nx, nz, back_u - drift_ox, back_v);
                let ds = Self::sample_bilinear_vec4(&self.drift, nx, nz, back_u, back_v + drift_oz);
                let dn = Self::sample_bilinear_vec4(&self.drift, nx, nz, back_u, back_v - drift_oz);
                let inv_2r = 1.0 / (2.0 * drift_reach).max(1.0e-4);
                let ratio_a = foam_strain_ratio(
                    1.0 - (de[0] - dw[0]) * inv_2r,
                    -(de[1] - dw[1]) * inv_2r,
                    -(ds[0] - dn[0]) * inv_2r,
                    1.0 - (ds[1] - dn[1]) * inv_2r,
                );
                let ratio_b = foam_strain_ratio(
                    1.0 - (de[2] - dw[2]) * inv_2r,
                    -(de[3] - dw[3]) * inv_2r,
                    -(ds[2] - dn[2]) * inv_2r,
                    1.0 - (ds[3] - dn[3]) * inv_2r,
                );
                let ka = 0.8 * smoothstep(1.6, 3.0, ratio_a);
                let kb = 0.8 * smoothstep(1.6, 3.0, ratio_b);
                let mut d_next = [
                    dc[0] + ka * (0.25 * (de[0] + dw[0] + ds[0] + dn[0]) - dc[0]) + surf_vel[0] * frame_dt,
                    dc[1] + ka * (0.25 * (de[1] + dw[1] + ds[1] + dn[1]) - dc[1]) + surf_vel[1] * frame_dt,
                    dc[2] + kb * (0.25 * (de[2] + dw[2] + ds[2] + dn[2]) - dc[2]) + surf_vel[0] * frame_dt,
                    dc[3] + kb * (0.25 * (de[3] + dw[3] + ds[3] + dn[3]) - dc[3]) + surf_vel[1] * frame_dt,
                ];
                if (drift_reset & 1) != 0 {
                    d_next[0] = 0.0;
                    d_next[1] = 0.0;
                }
                if (drift_reset & 2) != 0 {
                    d_next[2] = 0.0;
                    d_next[3] = 0.0;
                }
                self.drift_scratch[idx] = d_next;

                // Wetness / last-wet-time mask update.
                let [prev_wet, prev_time] = self.wetness[idx];
                if h >= SWASH_WETNESS_THRESHOLD {
                    self.wetness[idx] = [1.0, self.sim_time];
                } else {
                    let next_wet = damp_dry(prev_wet, frame_dt, self.config.wet_dry_seconds);
                    self.wetness[idx] = [next_wet, prev_time];
                }
            }
        }
        std::mem::swap(&mut self.foam, &mut self.foam_scratch);
        std::mem::swap(&mut self.drift, &mut self.drift_scratch);
    }
}

// ---------------------------------------------------------------------------
// Analytic J1 and Swash water lab reference solutions (ported from Swash lab/)
// ---------------------------------------------------------------------------

/// Green's law shallow-water shoaling amplitude ratio `(h_deep / h_shallow)^(1/4)`.
#[must_use]
pub fn greens_law_shoaling_ratio(h_deep: f32, h_shallow: f32) -> f32 {
    if h_deep <= 0.0 || h_shallow <= 0.0 {
        return 1.0;
    }
    (h_deep / h_shallow).powf(0.25)
}

/// Exact Stoker wet-bed dam-break solution at position `x` (dam at `x = 0`) and time `t > 0`.
///
/// Returns `(depth_at_x, plateau_depth_hm, shock_speed)`.
#[must_use]
pub fn stoker_wet_dam_break(hl: f64, hr: f64, g: f64, x: f64, t: f64) -> (f64, f64, f64) {
    let cl = (g * hl).sqrt();
    let residual = |hm: f64| {
        let um = 2.0 * (cl - (g * hm).sqrt());
        (hm - hr) * (0.5 * g * (1.0 / hm + 1.0 / hr)).sqrt() - um
    };
    let (mut a, mut b) = (hr, hl);
    for _ in 0..80 {
        let m = 0.5 * (a + b);
        if residual(m) > 0.0 {
            b = m;
        } else {
            a = m;
        }
    }
    let hm = 0.5 * (a + b);
    let um = 2.0 * (cl - (g * hm).sqrt());
    let shock = (hm * um) / (hm - hr);
    let xi = x / t;
    let h = if xi < -cl {
        hl
    } else if xi < um - (g * hm).sqrt() {
        ((2.0 * cl - xi) / 3.0).powi(2) / g
    } else if xi < shock {
        hm
    } else {
        hr
    };
    (h, hm, shock)
}

/// Exact Ritter dry-bed dam-break depth at position `x` (dam at `x = 0`) and time `t > 0`.
#[must_use]
pub fn ritter_dry_dam_break(h0: f64, g: f64, x: f64, t: f64) -> f64 {
    let c = (g * h0).sqrt();
    let xi = x / t;
    if xi < -c {
        h0
    } else if xi < 2.0 * c {
        (2.0 * c - xi).powi(2) / (9.0 * g)
    } else {
        0.0
    }
}

/// Exact Thacker (1981) planar oscillation surface height in a parabolic bowl
/// `bed(x, z) = h0 * ((x^2 + z^2) / a^2 - 1)` with moving shoreline.
#[must_use]
pub fn thacker_bowl_level(a: f64, h0: f64, amp_b: f64, g: f64, x: f64, t: f64) -> f64 {
    let omega = (2.0 * g * h0).sqrt() / a;
    let cos_wt = (omega * t).cos();
    (2.0 * amp_b * h0 / (a * a)) * (x * cos_wt - 0.5 * amp_b * cos_wt * cos_wt)
}

// Homma (1950) exact long-wave diffraction around a circular island on a paraboloidal shoal
// (ported from Swash lab/sea/homma.ts).

type Complex = [f64; 2];

const IPOW: [Complex; 4] = [[1.0, 0.0], [0.0, 1.0], [-1.0, 0.0], [0.0, -1.0]];

#[inline]
fn cadd(a: Complex, b: Complex) -> Complex {
    [a[0] + b[0], a[1] + b[1]]
}

#[inline]
fn csub(a: Complex, b: Complex) -> Complex {
    [a[0] - b[0], a[1] - b[1]]
}

#[inline]
fn cmul(a: Complex, b: Complex) -> Complex {
    [a[0] * b[0] - a[1] * b[1], a[0] * b[1] + a[1] * b[0]]
}

#[inline]
fn cdiv(a: Complex, b: Complex) -> Complex {
    let d = b[0] * b[0] + b[1] * b[1];
    [(a[0] * b[0] + a[1] * b[1]) / d, (a[1] * b[0] - a[0] * b[1]) / d]
}

#[inline]
fn cscale(a: Complex, s: f64) -> Complex {
    [a[0] * s, a[1] * s]
}

#[inline]
fn cexp(a: Complex) -> Complex {
    let e = a[0].exp();
    [e * a[1].cos(), e * a[1].sin()]
}

/// Bessel functions `J_0 .. J_(nmax + 1)` at `x` by Miller's backward recurrence.
#[must_use]
pub fn bessel_j(nmax: usize, x: f64) -> Vec<f64> {
    let top = nmax.max(x.ceil() as usize);
    let m = 2 * ((top as f64 + 20.0 + (40.0 * top as f64).sqrt()) / 2.0).ceil() as usize;
    let mut out = vec![0.0f64; nmax + 2];
    let mut jp = 0.0f64;
    let mut j = 1.0e-30f64;
    let mut sum = 0.0f64;
    for k in (1..=m).rev() {
        let jm = ((2 * k) as f64 / x) * j - jp;
        jp = j;
        j = jm;
        let n = k - 1;
        if n <= nmax + 1 {
            out[n] = j;
        }
        if n > 0 && n.is_multiple_of(2) {
            sum += 2.0 * j;
        }
        if j.abs() > 1.0e200 {
            j *= 1.0e-200;
            jp *= 1.0e-200;
            sum *= 1.0e-200;
            for v in &mut out {
                *v *= 1.0e-200;
            }
        }
    }
    sum += j;
    for v in &mut out {
        *v /= sum;
    }
    out
}

/// Bessel functions `Y_0 .. Y_(nmax + 1)` at `x` from `J` (Abramowitz & Stegun 9.1.11).
#[must_use]
pub fn bessel_y(nmax: usize, x: f64, j_vals: &[f64]) -> Vec<f64> {
    let q = (x * x) * 0.25;
    let mut term = 1.0f64;
    let mut harmonic = 0.0f64;
    let mut s0 = 0.0f64;
    for k in 1..400usize {
        term *= q / (k * k) as f64;
        harmonic += 1.0 / k as f64;
        let sign = if k.is_multiple_of(2) { -1.0 } else { 1.0 };
        let t = sign * harmonic * term;
        s0 += t;
        if (k as f64) > q && t.abs() < 1.0e-18 * s0.abs().max(1.0) {
            break;
        }
    }
    let y0 =
        (2.0 / std::f64::consts::PI) * (((x * 0.5).ln() + std::f64::consts::EULER_GAMMA) * j_vals[0] + s0);
    let mut s1 = 0.0f64;
    let mut tk = 1.0f64;
    let mut psi = -std::f64::consts::EULER_GAMMA;
    for k in 0..400usize {
        if k > 0 {
            tk *= -q / (k * (k + 1)) as f64;
            psi += 1.0 / k as f64;
        }
        let t = (2.0 * psi + 1.0 / (k + 1) as f64) * tk;
        s1 += t;
        if (k as f64) > q && t.abs() < 1.0e-18 * s1.abs().max(1.0) {
            break;
        }
    }
    let y1 = -2.0 / (std::f64::consts::PI * x) + (2.0 / std::f64::consts::PI) * (x * 0.5).ln() * j_vals[1]
        - (x / (2.0 * std::f64::consts::PI)) * s1;
    let mut y = vec![0.0f64; nmax + 2];
    y[0] = y0;
    y[1] = y1;
    for n in 1..=nmax {
        y[n + 1] = ((2 * n) as f64 / x) * y[n] - y[n - 1];
    }
    y
}

struct HommaCoef {
    s1: Complex,
    s2: Complex,
    c: Complex,
    d: Complex,
    b: Complex,
}

/// Exact Homma (1950) solution for long-wave refraction and diffraction around a circular island
/// of radius `a` on a paraboloidal shoal `h = h0 * (r / b)^2` for `a <= r <= b` and `h0` beyond.
pub struct HommaSolution {
    /// Far-field wavenumber `k0 = omega / sqrt(g * h0)`.
    pub k0: f64,
    /// Island wall radius `a` (m).
    pub a: f64,
    /// Outer shoal radius `b` (m).
    pub b: f64,
    terms: usize,
    coefs: Vec<HommaCoef>,
}

impl HommaSolution {
    /// Builds the exact Homma (1950) series for unit-amplitude incident wave `exp(i k0 x)`.
    #[must_use]
    pub fn new(a: f64, b: f64, h0: f64, omega: f64, g: f64) -> Self {
        let k0 = omega / (g * h0).sqrt();
        let terms = (k0 * b * 2.5 + 24.0).ceil() as usize;
        let xb = k0 * b;
        let jb = bessel_j(terms + 1, xb);
        let yb = bessel_y(terms + 1, xb, &jb);
        let ln_a = (a / b).ln();
        let mut coefs = Vec::with_capacity(terms + 1);
        for n in 0..=terms {
            let nf = n as f64;
            let disc = 1.0 + nf * nf - xb * xb;
            let s1 = if disc >= 0.0 {
                [-1.0 + disc.sqrt(), 0.0]
            } else {
                [-1.0, (-disc).sqrt()]
            };
            let s2 = if disc >= 0.0 {
                [-1.0 - disc.sqrt(), 0.0]
            } else {
                [-1.0, -(-disc).sqrt()]
            };
            let beta = cscale(cmul(cdiv(s1, s2), cexp(cscale(csub(s1, s2), ln_a))), -1.0);
            let j_n = jb[n];
            let y_n = yb[n];
            let jd = if n == 0 {
                -jb[1]
            } else {
                jb[n - 1] - (nf / xb) * jb[n]
            };
            let yd = if n == 0 {
                -yb[1]
            } else {
                yb[n - 1] - (nf / xb) * yb[n]
            };
            let one_plus = cadd([1.0, 0.0], beta);
            let sb = cadd(s1, cmul(beta, s2));
            let den = csub(
                cscale(cmul([jd, yd], one_plus), k0),
                cscale(cmul(sb, [j_n, y_n]), 1.0 / b),
            );
            let cn = cdiv([0.0, 2.0 / (std::f64::consts::PI * b)], den);
            let dn = cmul(beta, cn);
            let bn = cdiv(csub(cmul(cn, one_plus), [j_n, 0.0]), [j_n, y_n]);
            coefs.push(HommaCoef {
                s1,
                s2,
                c: cn,
                d: dn,
                b: bn,
            });
        }
        Self {
            k0,
            a,
            b,
            terms,
            coefs,
        }
    }

    /// Complex wave elevation `[re, im]` at `(x, z)`, or `[NaN, NaN]` inside the island wall.
    #[must_use]
    pub fn eta(&self, x: f64, z: f64) -> [f64; 2] {
        let r = x.hypot(z);
        if r < self.a {
            return [f64::NAN, f64::NAN];
        }
        let th = z.atan2(x);
        let outside = if r > self.b {
            let jr = bessel_j(self.terms + 1, self.k0 * r);
            let yr = bessel_y(self.terms + 1, self.k0 * r, &jr);
            Some((jr, yr))
        } else {
            None
        };
        let ln_r = (r / self.b).ln();
        let mut out = [0.0, 0.0];
        for n in 0..=self.terms {
            let c = &self.coefs[n];
            let rad = if let Some((ref jr, ref yr)) = outside {
                cadd([jr[n], 0.0], cmul(c.b, [jr[n], yr[n]]))
            } else {
                cadd(
                    cmul(c.c, cexp(cscale(c.s1, ln_r))),
                    cmul(c.d, cexp(cscale(c.s2, ln_r))),
                )
            };
            let factor = if n == 0 { 1.0 } else { 2.0 } * (n as f64 * th).cos();
            out = cadd(out, cscale(cmul(IPOW[n % 4], rad), factor));
        }
        out
    }

    /// Wave amplitude `|eta(x, z)|` at `(x, z)`.
    #[must_use]
    pub fn amplitude(&self, x: f64, z: f64) -> f64 {
        let [re, im] = self.eta(x, z);
        re.hypot(im)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Crater, apply_crater};

    fn closed_config(span: f32, cell_size: f32, sea_level: f32) -> SwashConfig {
        SwashConfig {
            origin: [0.0, 0.0],
            strip_size: [span, span],
            cell_size,
            sea_level,
            rim_width: 0.0,
            rim_edges: 0,
            manning: 0.0,
            ..SwashConfig::default()
        }
    }

    #[test]
    fn config_validation_rejects_bad_inputs() {
        assert!(SwashConfig::default().validate().is_ok());

        let bad_cell = SwashConfig {
            cell_size: 0.001,
            ..SwashConfig::default()
        };
        assert!(matches!(bad_cell.validate(), Err(SwashError::OutOfRange { .. })));

        let bad_dir = SwashConfig {
            wave_dir: [0.0, 0.0],
            ..SwashConfig::default()
        };
        assert_eq!(bad_dir.validate(), Err(SwashError::ZeroWaveDir));

        let huge_grid = SwashConfig {
            strip_size: [4000.0, 4000.0],
            cell_size: 0.25,
            ..SwashConfig::default()
        };
        assert!(matches!(
            huge_grid.validate(),
            Err(SwashError::GridTooLarge { .. })
        ));
    }

    /// Swash lab/water check 1: lake at rest over rough ground with exposed islands must remain
    /// motionless and level (well-balanced property).
    #[test]
    fn lake_at_rest_over_rough_bed_with_islands() {
        let cfg = closed_config(32.0, 0.5, -0.2);
        let bed = AnalyticBed::new(|x, z| {
            -1.0 + 0.8 * (x * 0.45).sin() * (z * 0.35).cos() + 0.6 * (x * 0.15 + z * 0.2).sin()
        });
        let mut sim = SwashSim::new(cfg, &bed).expect("valid config");
        let v0 = sim.total_volume();
        for _ in 0..120 {
            sim.step(1.0 / 60.0);
        }
        let mut max_speed = 0.0f32;
        let mut max_level_err = 0.0f32;
        for s in sim.state() {
            max_speed = max_speed.max(s[1].abs()).max(s[2].abs());
            if s[0] > 0.01 {
                max_level_err = max_level_err.max((s[0] + s[3] - cfg.sea_level).abs());
            }
        }
        let rel_vol = (sim.total_volume() - v0).abs() / v0;
        assert!(max_speed < 1.0e-3, "max speed {max_speed}");
        assert!(max_level_err < 1.0e-4, "max level err {max_level_err}");
        assert!(rel_vol < 1.0e-6, "volume drift {rel_vol}");
    }

    /// Swash lab/water check 2: 1D dam break on a wet bed matches Stoker's exact shock speed and
    /// plateau height.
    #[test]
    fn dam_break_wet_matches_stoker_solution() {
        let cfg = SwashConfig {
            origin: [0.0, 0.0],
            strip_size: [40.0, 4.0],
            cell_size: 0.25,
            sea_level: 0.0,
            rim_width: 0.0,
            rim_edges: 0,
            manning: 0.0,
            ..SwashConfig::default()
        };
        let bed = AnalyticBed::new(|_, _| -2.0);
        let mut sim = SwashSim::new(cfg, &bed).expect("valid config");
        let [nx, nz] = sim.grid_size();
        let (hl, hr) = (1.0f32, 0.2f32);
        for j in 0..nz {
            for i in 0..nx {
                let [x, _] = cfg.cell_center(i, j);
                let idx = (j * nx + i) as usize;
                sim.state_mut()[idx] = [if x < 0.0 { hl } else { hr }, 0.0, 0.0, -2.0];
            }
        }
        let t_total = 2.0f32;
        let n_steps = 240;
        let dt = t_total / n_steps as f32;
        for _ in 0..n_steps {
            sim.step(dt);
        }
        let (_, hm, shock) = stoker_wet_dam_break(
            f64::from(hl),
            f64::from(hr),
            f64::from(cfg.gravity),
            0.0,
            f64::from(t_total),
        );
        let row = (nz / 2) * nx;
        let mut sim_front = 0.0f32;
        let mut err_sum = 0.0f64;
        let mut cnt = 0usize;
        for i in 0..nx {
            let [x, _] = cfg.cell_center(i, nz / 2);
            let h = sim.state()[(row + i) as usize][0];
            if f64::from(h) > 0.5 * (hm + f64::from(hr)) {
                sim_front = x;
            }
            if x.abs() < 12.0 {
                let (exact, _, _) = stoker_wet_dam_break(
                    f64::from(hl),
                    f64::from(hr),
                    f64::from(cfg.gravity),
                    f64::from(x),
                    f64::from(t_total),
                );
                err_sum += (f64::from(h) - exact).abs();
                cnt += 1;
            }
        }
        let shock_x = (shock * f64::from(t_total)) as f32;
        let plateau_i = ((0.65 * shock_x / cfg.cell_size + 0.5 * nx as f32) as u32).min(nx - 1);
        let plateau = f64::from(sim.state()[(row + plateau_i) as usize][0]);
        let mean_err = err_sum / cnt as f64;
        assert!(
            (sim_front - shock_x).abs() < 0.6,
            "shock front {sim_front} vs exact {shock_x}"
        );
        assert!((plateau - hm).abs() < 0.03, "plateau {plateau} vs exact {hm}");
        assert!(mean_err < 0.035, "mean error {mean_err}");
    }

    /// Swash lab/water check 3: 1D dam break on a dry bed matches Ritter's solution, keeps
    /// non-negative depth everywhere, and conserves volume.
    #[test]
    fn dam_break_dry_matches_ritter_and_conserves_volume() {
        let cfg = SwashConfig {
            origin: [0.0, 0.0],
            strip_size: [40.0, 4.0],
            cell_size: 0.25,
            sea_level: 0.0,
            rim_width: 0.0,
            rim_edges: 0,
            manning: 0.0,
            ..SwashConfig::default()
        };
        let bed = AnalyticBed::new(|_, _| -2.0);
        let mut sim = SwashSim::new(cfg, &bed).expect("valid config");
        let [nx, nz] = sim.grid_size();
        for j in 0..nz {
            for i in 0..nx {
                let [x, _] = cfg.cell_center(i, j);
                let idx = (j * nx + i) as usize;
                sim.state_mut()[idx] = [if x < 0.0 { 1.0 } else { 0.0 }, 0.0, 0.0, -2.0];
            }
        }
        let v0 = sim.total_volume();
        let t_total = 1.8f32;
        let n_steps = 216;
        let dt = t_total / n_steps as f32;
        for _ in 0..n_steps {
            sim.step(dt);
        }
        let row = (nz / 2) * nx;
        let mut err_sum = 0.0f64;
        let mut cnt = 0usize;
        for i in 0..nx {
            let [x, _] = cfg.cell_center(i, nz / 2);
            let h = sim.state()[(row + i) as usize][0];
            if x.abs() < 14.0 {
                let exact =
                    ritter_dry_dam_break(1.0, f64::from(cfg.gravity), f64::from(x), f64::from(t_total));
                err_sum += (f64::from(h) - exact).abs();
                cnt += 1;
            }
        }
        let neg_cells = sim.state().iter().filter(|s| s[0] < 0.0).count();
        let vol_drift = (sim.total_volume() - v0).abs() / v0;
        let mean_err = err_sum / cnt as f64;
        assert_eq!(neg_cells, 0, "negative water depth cells found");
        assert!(vol_drift < 1.0e-4, "volume drift {vol_drift}");
        assert!(mean_err < 0.03, "Ritter mean error {mean_err}");
    }

    /// Swash lab/water check 4: Thacker parabolic bowl oscillation with moving shoreline.
    #[test]
    fn thacker_bowl_moving_shoreline_runup_and_recession() {
        let a = 10.0f64;
        let h0 = 0.8f64;
        let amp_b = 1.6f64;
        let cfg = closed_config(28.0, 0.5, 0.0);
        let bed_fn = move |x: f32, z: f32| {
            let xf = f64::from(x);
            let zf = f64::from(z);
            (h0 * ((xf * xf + zf * zf) / (a * a) - 1.0)) as f32
        };
        let bed = AnalyticBed::new(bed_fn);
        let mut sim = SwashSim::new(cfg, &bed).expect("valid config");
        let [nx, nz] = sim.grid_size();
        for j in 0..nz {
            for i in 0..nx {
                let [x, z] = cfg.cell_center(i, j);
                let b = bed_fn(x, z);
                let eta0 = thacker_bowl_level(a, h0, amp_b, f64::from(cfg.gravity), f64::from(x), 0.0) as f32;
                sim.state_mut()[(j * nx + i) as usize] = [(eta0 - b).max(0.0), 0.0, 0.0, b];
            }
        }
        let v0 = sim.total_volume();
        let omega = (2.0 * f64::from(cfg.gravity) * h0).sqrt() / a;
        let period = std::f64::consts::TAU / omega;
        let steps = (period * 60.0).round() as usize;
        let dt = (period / steps as f64) as f32;
        for _ in 0..steps {
            sim.step(dt);
        }
        let mut err_sum = 0.0f64;
        let mut cnt = 0usize;
        for j in 0..nz {
            for i in 0..nx {
                let [x, z] = cfg.cell_center(i, j);
                let b = bed_fn(x, z);
                let exact_h =
                    (thacker_bowl_level(a, h0, amp_b, f64::from(cfg.gravity), f64::from(x), 0.0) as f32 - b)
                        .max(0.0);
                if exact_h > 0.03 {
                    let h = sim.state()[(j * nx + i) as usize][0];
                    err_sum += f64::from((h - exact_h).abs());
                    cnt += 1;
                }
            }
        }
        let mean_err = err_sum / cnt as f64;
        let vol_drift = (sim.total_volume() - v0).abs() / v0;
        assert!(
            mean_err < 0.05,
            "Thacker bowl mean error after 1 period: {mean_err}"
        );
        assert!(vol_drift < 1.0e-4, "Thacker volume drift: {vol_drift}");
    }

    /// Requirement 3 & 2: Waves run up a sloped beach, form a breaking bore with surf foam and
    /// drift, recede, and leave behind a decaying wetness mask with accurate `last_wet_time_s`.
    #[test]
    fn runup_climbs_beach_recedes_and_exports_wetness_mask() {
        let cfg = SwashConfig {
            origin: [0.0, 0.0],
            strip_size: [16.0, 32.0],
            cell_size: 0.5,
            sea_level: 0.0,
            rim_width: 5.0,
            rim_edges: RIM_EDGE_NEG_Z,
            wave_amplitude: 0.40,
            wave_period: 5.0,
            wave_dir: [0.0, 1.0],
            wet_dry_seconds: 60.0,
            ..SwashConfig::default()
        };
        // Sloped beach rising from z = -16 (bed = -2.0 m) to z = +16 (bed = +1.2 m); shoreline at z = +4 m.
        let bed = AnalyticBed::new(|_, z| (z - 4.0) * 0.10);
        let mut sim = SwashSim::new(cfg, &bed).expect("valid config");
        let [nx, nz] = sim.grid_size();

        // Initially cells above z = 4.0 m (bed > 0) are dry and never wet.
        let initial_mask = sim.wetness_mask();
        let probe_above = initial_mask.sample_cpu(0.0, 6.2).expect("inside strip");
        assert_eq!(probe_above.wetness, 0.0);
        assert!(probe_above.last_wet_time_s < 0.0);
        assert!(probe_above.seconds_since_wet.is_none());

        // Step for 14 seconds (nearly three wave periods) and track the furthest wet shoreline z.
        let mut max_runup_z = 4.0f32;
        let mut saw_foam = false;
        let mut saw_drift_nonzero = false;
        for _ in 0..(14 * 30) {
            sim.step(1.0 / 30.0);
            let i = nx / 2;
            for j in 0..nz {
                let idx = (j * nx + i) as usize;
                let [_, z] = cfg.cell_center(i, j);
                if sim.state()[idx][0] >= SWASH_WETNESS_THRESHOLD && z > max_runup_z {
                    max_runup_z = z;
                }
                if sim.foam()[idx][0] > 0.02 {
                    saw_foam = true;
                }
                let d = sim.drift()[idx];
                if d[0].abs() + d[1].abs() + d[2].abs() + d[3].abs() > 1.0e-3 {
                    saw_drift_nonzero = true;
                }
            }
        }
        assert!(
            max_runup_z > 5.0,
            "expected wave run-up past shoreline z=4.0 m, got max_runup_z={max_runup_z}"
        );
        assert!(saw_foam, "expected surf pass to generate bore/swash foam");
        assert!(
            saw_drift_nonzero,
            "expected dual-phase drift coordinates to advect"
        );

        // Now turn off wave forcing so the swash recedes, and verify wetness persists then decays
        // while preserving last_wet_time_s in the upper run-up zone.
        sim.config.wave_amplitude = 0.0;
        for _ in 0..(12 * 30) {
            sim.step(1.0 / 30.0);
        }
        let after_mask = sim.wetness_mask();
        assert_eq!(after_mask.format, wgpu::TextureFormat::Rg32Float);
        let probe_z = (max_runup_z - 0.25).max(4.75);
        let swash_zone_sample = after_mask.sample_cpu(0.0, probe_z).expect("inside strip");
        assert!(
            swash_zone_sample.last_wet_time_s > 0.0,
            "swash zone at z={probe_z} must record positive last_wet_time_s: {swash_zone_sample:?}"
        );
        assert!(
            swash_zone_sample.wetness > 0.1 && swash_zone_sample.wetness < 1.0,
            "exposed swash zone at z={probe_z} must retain decaying wetness in (0.1, 1.0): {swash_zone_sample:?}"
        );
        assert!(
            swash_zone_sample.seconds_since_wet.is_some_and(|s| s > 0.5),
            "exposed cell at z={probe_z} must report positive seconds_since_wet: {swash_zone_sample:?}"
        );
    }

    /// Requirement 4: "Crater floods" — digging a crater in a TerrainMap adjacent to standing
    /// water via `apply_crater` and syncing through `SwashBedSource` floods the hole from the
    /// adjacent water while conserving total water volume within < 1e-4 relative tolerance.
    #[test]
    fn crater_flood_fills_dug_hole_and_conserves_volume() {
        // Build a 65x65 TerrainMap covering 32x32 m with a sloped beach:
        // z < 0 is under water (bed = -0.6 m), z >= 0 rises smoothly to dry sand (+0.25 m).
        let n = 65u32;
        let span = 32.0f32;
        let mut heights = Vec::with_capacity((n * n) as usize);
        for row in 0..n {
            let z = (row as f32 / (n - 1) as f32 - 0.5) * span;
            let h = if z < -1.0 {
                -0.6
            } else if z < 1.0 {
                -0.6 + (z + 1.0) * 0.425
            } else {
                0.25
            };
            for _col in 0..n {
                heights.push(h);
            }
        }
        let mut map = TerrainMap::from_heights(n, n, heights, span, 1.0, 0.0).expect("valid map");

        let cfg = closed_config(28.0, 0.5, 0.0);
        let mut sim = SwashSim::new(cfg, &map).expect("valid config");
        let vol_before = sim.total_volume();
        assert!(
            vol_before > 100.0,
            "expected substantial pool volume: {vol_before}"
        );

        // The crater center (0.0, 2.0) sits on dry sand (+0.25 m) right next to the shoreline.
        let center_grid = cfg.world_to_grid(0.0, 2.0).expect("center in strip");
        let [nx, _] = sim.grid_size();
        let center_idx = center_grid[1].floor() as usize * nx as usize + center_grid[0].floor() as usize;
        assert_eq!(sim.state()[center_idx][0], 0.0, "crater site starts dry");

        // Dig a crater connecting across the shoreline into the dry sand using Regia's crater API.
        let crater = Crater {
            center: [0.0, 1.5],
            radius: 3.5,
            depth: 1.0,
            rim_height: 0.0,
        };
        apply_crater(&mut map, &crater).expect("valid crater");
        sim.sync_bed(&map);

        // Syncing bed must not conjure water inside the dry crater.
        assert_eq!(sim.state()[center_idx][0], 0.0, "bed edit must not create water");
        assert!(
            (sim.total_volume() - vol_before).abs() / vol_before < 1.0e-7,
            "sync_bed must conserve volume exactly"
        );

        // Step the solver so adjacent water pours into the dug crater.
        for _ in 0..(12 * 30) {
            sim.step(1.0 / 30.0);
        }

        let depth_in_crater = sim.state()[center_idx][0];
        let vol_after = sim.total_volume();
        let rel_err = (vol_after - vol_before).abs() / vol_before;
        assert!(
            depth_in_crater > 0.25,
            "expected adjacent water to flood dug crater, got depth {depth_in_crater} m"
        );
        assert!(
            rel_err < 1.0e-4,
            "crater flood must conserve water volume within 1e-4, got rel_err={rel_err} (before={vol_before}, after={vol_after})"
        );
    }

    #[test]
    fn deformed_bed_samples_the_map_and_reports_revision() {
        let map = TerrainMap::from_heights(2, 2, vec![1.0; 4], 4.0, 1.0, 0.0).expect("map");
        let bed = DeformedBed::new(&map, 7);
        assert!((bed.bed_height(0.0, 0.0) - 1.0).abs() < 1.0e-5);
        assert_eq!(bed.bed_revision(), 7);
    }

    #[test]
    fn swash_strip_overlap_is_an_xz_aabb() {
        let strip = [-10.0, -4.0, 10.0, 8.0];
        assert!(swash_strip_overlaps(strip, [-1.0, 0.0, 0.0], [1.0, 1.0, 1.0]));
        assert!(!swash_strip_overlaps(strip, [20.0, 0.0, 0.0], [22.0, 1.0, 1.0]));
        assert!(!swash_strip_overlaps(strip, [0.0, 0.0, 20.0], [1.0, 1.0, 22.0]));
        assert!(swash_strip_overlaps(strip, [10.0, -2.0, -4.0], [12.0, 3.0, -2.0]));
    }

    /// Requirement 5 (J1): Green's law shoaling on a gentle plane slope.
    #[test]
    fn shoaling_on_plane_slope_follows_greens_law() {
        let cfg = SwashConfig {
            origin: [0.0, 0.0],
            strip_size: [8.0, 120.0],
            cell_size: 0.5,
            sea_level: 0.0,
            rim_width: 10.0,
            rim_edges: RIM_EDGE_NEG_Z,
            manning: 0.0,
            calm: 0.002,
            wave_amplitude: 0.04,
            wave_period: 6.0,
            wave_dir: [0.0, 1.0],
            ..SwashConfig::default()
        };
        // Deep flat shelf (h = 4.0 m) for z < -30, gentle linear slope up to h = 1.0 m at z = +30,
        // then shelf h = 1.0 m to z = +60 (long enough to read shoaled crests before reflection).
        let bed = AnalyticBed::new(|_, z| {
            if z < -30.0 {
                -4.0
            } else if z < 30.0 {
                -4.0 + 3.0 * ((z + 30.0) / 60.0)
            } else {
                -1.0
            }
        });
        let mut sim = SwashSim::new(cfg, &bed).expect("valid config");
        let [nx, nz] = sim.grid_size();
        let col = nx / 2;
        let j_deep = cfg.world_to_grid(0.0, -35.0).expect("deep")[1].floor() as u32;
        let j_shallow = cfg.world_to_grid(0.0, 26.0).expect("shallow")[1].floor() as u32;
        assert!(j_deep < nz && j_shallow < nz);

        let mut max_eta_deep = 0.0f32;
        let mut max_eta_shallow = 0.0f32;
        // Run from t = 0..24 s; sample after the leading front reaches z = 26 m (t ~ 13 s) and
        // before reflection returns from z = +60 m (t ~ 24 s).
        for step in 0..(22 * 30) {
            sim.step(1.0 / 30.0);
            if step >= 14 * 30 {
                let s_deep = sim.state()[(j_deep * nx + col) as usize];
                let s_shallow = sim.state()[(j_shallow * nx + col) as usize];
                let eta_d = (s_deep[0] + s_deep[3] - cfg.sea_level).abs();
                let eta_s = (s_shallow[0] + s_shallow[3] - cfg.sea_level).abs();
                max_eta_deep = max_eta_deep.max(eta_d);
                max_eta_shallow = max_eta_shallow.max(eta_s);
            }
        }
        let expected_ratio = greens_law_shoaling_ratio(4.0, 1.2);
        let measured_ratio = max_eta_shallow / max_eta_deep.max(1.0e-4);
        assert!(
            measured_ratio > 1.15 && (measured_ratio - expected_ratio).abs() < 0.25,
            "expected Green's law shoaling ratio ~{expected_ratio:.3}, got {measured_ratio:.3} (deep={max_eta_deep:.4}, shallow={max_eta_shallow:.4})"
        );
    }

    /// Requirement 5 (J1): Homma (1950) circular island on a paraboloidal shoal — verifies the
    /// exact Bessel solution and tests that the shallow-water solver refracts and wraps waves
    /// around the island with windward run-up amplification and leeward diffraction.
    #[test]
    fn homma_island_exact_reference_and_diffraction_wrap() {
        let a = 6.0f64;
        let b = 18.0f64;
        let h0 = 3.0f64;
        let period = 6.0f64;
        let omega = std::f64::consts::TAU / period;
        let exact = HommaSolution::new(a, b, h0, omega, f64::from(GRAVITY));

        // Exact reference sanity: NaN inside island wall, amplified on windward wall (-a, 0),
        // non-zero diffracted amplitude on the leeward wall (+a, 0) due to shoal refraction.
        assert!(exact.amplitude(0.0, 0.0).is_nan());
        let windward = exact.amplitude(-a, 0.0);
        let leeward = exact.amplitude(a, 0.0);
        let flank = exact.amplitude(0.0, a);
        assert!(
            windward > 1.4 && windward.is_finite(),
            "Homma windward amplification expected > 1.4, got {windward}"
        );
        assert!(
            leeward > 0.35 && leeward.is_finite(),
            "Homma leeward diffracted wrap expected > 0.35, got {leeward}"
        );
        assert!(flank > 0.5 && flank.is_finite(), "Homma flank amplitude {flank}");

        // Now run the B1 shallow-water solver over the same paraboloidal shoal and island wall.
        let cfg = SwashConfig {
            origin: [0.0, 0.0],
            strip_size: [64.0, 64.0],
            cell_size: 1.0,
            sea_level: 0.0,
            rim_width: 8.0,
            rim_edges: RIM_EDGE_NEG_X,
            manning: 0.0,
            calm: 0.005,
            wave_amplitude: 0.05,
            wave_period: period as f32,
            wave_dir: [1.0, 0.0],
            ..SwashConfig::default()
        };
        let bed = AnalyticBed::new(move |x, z| {
            let r = f64::from(x).hypot(f64::from(z));
            if r < a {
                1.5
            } else if r < b {
                -(h0 * (r / b).powi(2)) as f32
            } else {
                -(h0 as f32)
            }
        });
        let mut sim = SwashSim::new(cfg, &bed).expect("valid config");
        let [nx, _] = sim.grid_size();
        let probe_idx = |x: f32, z: f32| {
            let uv = cfg.world_to_grid(x, z).expect("probe inside strip");
            uv[1].floor() as usize * nx as usize + uv[0].floor() as usize
        };
        let idx_wind = probe_idx(-(a as f32) - 1.5, 0.0);
        let idx_lee = probe_idx((a as f32) + 1.5, 0.0);
        let mut amp_wind = 0.0f32;
        let mut amp_lee = 0.0f32;
        for step in 0..(14 * 20) {
            sim.step(1.0 / 20.0);
            if step >= 7 * 20 {
                let sw = sim.state()[idx_wind];
                let sl = sim.state()[idx_lee];
                amp_wind = amp_wind.max((sw[0] + sw[3]).abs());
                amp_lee = amp_lee.max((sl[0] + sl[3]).abs());
            }
        }
        // Windward shoaling+reflection amplifies above incident 0.05 m; wave refracts & diffracts
        // into the lee behind the island.
        assert!(
            amp_wind > cfg.wave_amplitude * 1.15,
            "expected windward shoaling/reflection amplification > {}, got {amp_wind}",
            cfg.wave_amplitude * 1.15
        );
        assert!(
            amp_lee > cfg.wave_amplitude * 0.20,
            "expected wave refraction/diffraction into lee > {}, got {amp_lee}",
            cfg.wave_amplitude * 0.20
        );
    }

    /// Requirement 5: Stability — long-run closed basin with steep initial splash produces zero
    /// NaN/Inf, strictly non-negative depth, conserved volume, and bounded decaying energy.
    #[test]
    fn stability_long_run_no_nan_and_bounded_energy() {
        let cfg = SwashConfig {
            origin: [0.0, 0.0],
            strip_size: [24.0, 24.0],
            cell_size: 0.5,
            sea_level: 0.0,
            rim_width: 0.0,
            rim_edges: 0,
            manning: SWASH_DEFAULT_MANNING,
            ..SwashConfig::default()
        };
        let bed = AnalyticBed::new(|x, z| -0.6 + 0.05 * x + 0.15 * (z * 0.3).sin());
        let mut sim = SwashSim::new(cfg, &bed).expect("valid config");
        let [nx, nz] = sim.grid_size();
        // Inject a steep 0.8 m column in the center to exercise bores and drying.
        for j in 0..nz {
            for i in 0..nx {
                let [x, z] = cfg.cell_center(i, j);
                if x * x + z * z < 6.0 {
                    sim.state_mut()[(j * nx + i) as usize][0] += 0.8;
                }
            }
        }
        let v0 = sim.total_volume();
        let e0 = sim.total_energy();
        let mut max_e = e0;
        for _ in 0..600 {
            sim.step(1.0 / 30.0);
            let e = sim.total_energy();
            assert!(e.is_finite(), "non-finite energy");
            max_e = max_e.max(e);
        }
        let e_end = sim.total_energy();
        for s in sim.state() {
            assert!(s.iter().all(|v| v.is_finite()), "non-finite state: {s:?}");
            assert!(s[0] >= 0.0, "negative water depth: {}", s[0]);
        }
        for f in sim.foam() {
            assert!(f.iter().all(|v| v.is_finite()), "non-finite foam: {f:?}");
            assert!(f[0] >= 0.0, "negative foam: {}", f[0]);
        }
        for w in sim.wetness() {
            assert!(
                w[0].is_finite() && (0.0..=1.0).contains(&w[0]),
                "bad wetness: {w:?}"
            );
            assert!(w[1].is_finite(), "non-finite wet time: {w:?}");
        }
        let vol_drift = (sim.total_volume() - v0).abs() / v0;
        assert!(vol_drift < 1.0e-4, "long-run volume drift {vol_drift}");
        assert!(
            max_e <= e0 * 1.02,
            "energy grew unexpectedly: e0={e0}, max_e={max_e}"
        );
        // Compute flat-lake equilibrium potential energy for volume v0 by bisection so we verify
        // dissipation of available wave energy above the un-dissipatable hydrostatic base.
        let mut lo = -2.0f64;
        let mut hi = 2.0f64;
        let cell_area = f64::from(cfg.cell_size) * f64::from(cfg.cell_size);
        for _ in 0..48 {
            let mid = 0.5 * (lo + hi);
            let vol: f64 = sim
                .state()
                .iter()
                .map(|s| (mid - f64::from(s[3])).max(0.0))
                .sum::<f64>()
                * cell_area;
            if vol < v0 {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        let eta_eq = 0.5 * (lo + hi);
        let min_bed = sim
            .state()
            .iter()
            .map(|s| f64::from(s[3]))
            .fold(f64::INFINITY, f64::min);
        let e_eq: f64 = sim
            .state()
            .iter()
            .map(|s| {
                let b = f64::from(s[3]);
                let h = (eta_eq - b).max(0.0);
                let b_rel = b - min_bed;
                0.5 * f64::from(cfg.gravity) * ((b_rel + h) * (b_rel + h) - b_rel * b_rel) * cell_area
            })
            .sum();
        let avail0 = (e0 - e_eq).max(1.0e-6);
        let avail_end = (e_end - e_eq).max(0.0);
        assert!(
            avail_end < 0.25 * avail0,
            "expected >75% of available wave energy to dissipate: avail0={avail0}, avail_end={avail_end} (e0={e0}, e_end={e_end}, e_eq={e_eq})"
        );
    }

    /// ADR-16528: The four-edge fade weight is strictly 0 on every strip edge and outside,
    /// reaches 1 in the interior, and is C2-continuous across all four margins for both
    /// axis-aligned and yaw-rotated strips.
    #[test]
    fn edge_fade_is_zero_at_all_four_edges_and_continuous() {
        for yaw in [0.0f32, 0.63, -1.17] {
            let cfg = SwashConfig {
                origin: [12.0, -7.5],
                strip_size: [128.0, 48.0],
                cell_size: 0.25,
                yaw,
                edge_margin: [18.0, 8.0],
                rim_width: 6.0,
                rim_edges: RIM_EDGE_NEG_Z,
                ..SwashConfig::default()
            };
            let [nx, nz] = cfg.grid_size();
            let hx = 0.5 * (nx as f32 - 1.0) * cfg.cell_size;
            let hz = 0.5 * (nz as f32 - 1.0) * cfg.cell_size;
            let (ax, az) = cfg.strip_axes();
            let world_of = |lx: f32, lz: f32| {
                [
                    cfg.origin[0] + lx * ax[0] + lz * az[0],
                    cfg.origin[1] + lx * ax[1] + lz * az[1],
                ]
            };

            // Center is strictly 1.0.
            assert_eq!(cfg.edge_fade(cfg.origin[0], cfg.origin[1]), 1.0);

            // Every point along all four outer cell-center edges, strip bounds, and outside is 0.0.
            let sx = 0.5 * nx as f32 * cfg.cell_size;
            let sz = 0.5 * nz as f32 * cfg.cell_size;
            for k in 0..=40 {
                let frac = -1.0 + 2.0 * k as f32 / 40.0;
                for [lx, lz] in [
                    [-hx, frac * hz],
                    [hx, frac * hz],
                    [frac * hx, -hz],
                    [frac * hx, hz],
                    [-sx, frac * sz],
                    [sx, frac * sz],
                    [frac * sx, -sz],
                    [frac * sx, sz],
                    [-(sx + 0.5), frac * sz],
                    [sx + 0.5, frac * sz],
                    [frac * sx, -(sz + 0.5)],
                    [frac * sx, sz + 0.5],
                ] {
                    let [wx, wz] = world_of(lx, lz);
                    assert_eq!(
                        cfg.edge_fade(wx, wz),
                        0.0,
                        "expected 0 at edge ({lx}, {lz}) yaw={yaw}"
                    );
                }
            }

            // Continuity & Lipschitz bound across all four edges and diagonals.
            let margins = cfg.effective_edge_margins();
            let min_margin = margins.into_iter().fold(f32::INFINITY, f32::min);
            // Max derivative of quintic smootherstep is 15/8 = 1.875 / margin (2x along diagonal).
            let step = 0.05f32;
            let max_step_delta = 3.9 * step / min_margin;

            // Sweep across -X -> +X along center lz = 0.
            let mut prev = 0.0f32;
            let n_x = ((2.0 * hx + 2.0) / step).ceil() as usize;
            for idx in 0..=n_x {
                let lx = -(hx + 1.0) + idx as f32 * step;
                let [wx, wz] = world_of(lx, 0.0);
                let w = cfg.edge_fade(wx, wz);
                assert!((0.0..=1.0).contains(&w), "weight out of range: {w} at lx={lx}");
                if idx > 0 {
                    assert!(
                        (w - prev).abs() <= max_step_delta,
                        "X continuity step exceeded: |{w} - {prev}| > {max_step_delta} at lx={lx}"
                    );
                }
                prev = w;
            }

            // Sweep across -Z -> +Z along center lx = 0.
            let mut prev_z = 0.0f32;
            let n_z = ((2.0 * hz + 2.0) / step).ceil() as usize;
            for idx in 0..=n_z {
                let lz = -(hz + 1.0) + idx as f32 * step;
                let [wx, wz] = world_of(0.0, lz);
                let w = cfg.edge_fade(wx, wz);
                assert!((0.0..=1.0).contains(&w));
                if idx > 0 {
                    assert!(
                        (w - prev_z).abs() <= max_step_delta,
                        "Z continuity step exceeded: |{w} - {prev_z}| > {max_step_delta} at lz={lz}"
                    );
                }
                prev_z = w;
            }
        }
    }

    /// ADR-16528: The offshore wave-maker varies along the shore to break uniform foam bands,
    /// stays strictly periodic over the along-shore strip length, and is deterministic/seedable.
    #[test]
    fn wave_maker_variation_is_periodic_and_seedable() {
        let cfg = SwashConfig {
            origin: [0.0, 0.0],
            strip_size: [256.0, 48.0],
            cell_size: 0.25,
            wave_amplitude: 0.40,
            wave_period: 6.0,
            wave_dir: [0.0, 1.0],
            wave_variation: 0.55,
            wave_seed: 7,
            ..SwashConfig::default()
        };
        let depth = 1.8f32;
        let t = 9.25f32;
        let z = -22.0f32;
        let span_x = cfg.grid_size()[0] as f32 * cfg.cell_size;

        let mut min_eta = f32::INFINITY;
        let mut max_eta = f32::NEG_INFINITY;
        let mut seed_diff = 0.0f32;
        let mut cfg_other = cfg;
        cfg_other.wave_seed = 42;

        for i in 0..64 {
            let x = -0.5 * span_x + span_x * i as f32 / 64.0;
            let (eta0, vel0) = incident_wave(&cfg, [x, z], t, depth);
            let (eta_p, vel_p) = incident_wave(&cfg, [x + span_x, z], t, depth);
            assert!(
                (eta0 - eta_p).abs() < 1.0e-4,
                "wave elevation not periodic at x={x}: {eta0} vs {eta_p}"
            );
            assert!(
                (vel0[0] - vel_p[0]).abs() < 1.0e-3 && (vel0[1] - vel_p[1]).abs() < 1.0e-3,
                "wave velocity not periodic at x={x}: {vel0:?} vs {vel_p:?}"
            );
            min_eta = min_eta.min(eta0);
            max_eta = max_eta.max(eta0);

            let (eta_other, _) = incident_wave(&cfg_other, [x, z], t, depth);
            seed_diff = seed_diff.max((eta0 - eta_other).abs());
        }
        assert!(
            max_eta - min_eta > 0.15 * cfg.wave_amplitude,
            "expected non-uniform along-shore wave profile, range={}",
            max_eta - min_eta
        );
        assert!(
            seed_diff > 0.05 * cfg.wave_amplitude,
            "expected different seeds to produce distinct wave profiles, diff={seed_diff}"
        );

        // Zero variation reduces to a uniform plane wave across X.
        let uniform = SwashConfig {
            wave_variation: 0.0,
            ..cfg
        };
        let (a, _) = incident_wave(&uniform, [-50.0, z], t, depth);
        let (b, _) = incident_wave(&uniform, [73.0, z], t, depth);
        assert!((a - b).abs() < 1.0e-6, "zero variation must be uniform");
    }

    /// ADR-16528: Recentering shifts overlapping simulation state cell-for-cell with no pop, and
    /// `align_to_shore_field` orients the strip along a rotated shoreline.
    #[test]
    fn recenter_preserves_overlap_and_align_to_shore_field_orients_strip() {
        use crate::water_body::shore::ShoreBakeDesc;

        // Shoreline tilted by 35 degrees: bed rises along [cos(35), sin(35)].
        let angle = 35.0f32.to_radians();
        let nx_dir = angle.cos();
        let nz_dir = angle.sin();
        let field = ShoreField::bake(
            &ShoreBakeDesc {
                level: 0.0,
                min: [-60.0, -60.0],
                max: [60.0, 60.0],
                cell: 1.0,
                period: 6.0,
            },
            |x, z| 0.10 * (x * nx_dir + z * nz_dir),
        )
        .expect("shore field");

        let mut cfg = SwashConfig {
            origin: [-4.0 * nx_dir, -4.0 * nz_dir],
            strip_size: [24.0, 16.0],
            cell_size: 0.5,
            ..SwashConfig::default()
        };
        assert!(cfg.align_to_shore_field(&field));
        let (_, axis_z) = cfg.strip_axes();
        let align_dot = axis_z[0] * nx_dir + axis_z[1] * nz_dir;
        assert!(
            align_dot > 0.98,
            "expected strip +Z aligned with shoreward normal, dot={align_dot}, axis_z={axis_z:?}"
        );

        // Step the solver, sample a world point in the overlap, recenter by 2 m, and confirm the
        // overlapped cell keeps the exact state.
        let bed = AnalyticBed::new(|x, z| 0.10 * (x * nx_dir + z * nz_dir));
        let mut sim = SwashSim::new(cfg, &bed).expect("sim");
        for _ in 0..30 {
            sim.step(1.0 / 30.0);
        }
        let [wx, wz] = sim.config().cell_center(24, 16);
        let [gx0, gz0] = sim.config().world_to_grid(wx, wz).expect("before");
        let [nx, _] = sim.grid_size();
        let before_state = sim.state()[gz0.floor() as usize * nx as usize + gx0.floor() as usize];
        let (ax, _) = sim.config().strip_axes();
        let shifted_origin = [
            sim.config().origin[0] + 2.0 * ax[0],
            sim.config().origin[1] + 2.0 * ax[1],
        ];
        assert!(sim.recenter(shifted_origin, &bed));
        let [gx1, gz1] = sim.config().world_to_grid(wx, wz).expect("after");
        let after_state = sim.state()[gz1.floor() as usize * nx as usize + gx1.floor() as usize];
        assert_eq!(before_state, after_state, "overlap cell must move without pop");
    }

    #[test]
    fn bed_grid_is_bilinear_and_holds_its_border() {
        let grid = SwashBedGrid::new(
            [10.0, -4.0],
            [2.0, 0.5],
            [3, 2],
            vec![0.0, 1.0, 2.0, 4.0, 5.0, 6.0],
        )
        .expect("grid");
        assert_eq!(grid.bed_height(10.0, -4.0), 0.0);
        assert_eq!(grid.bed_height(14.0, -3.5), 6.0);
        assert_eq!(grid.bed_height(11.0, -3.75), 2.5);
        assert_eq!(grid.bed_height(-100.0, -100.0), 0.0);
        assert_eq!(grid.bed_height(100.0, 100.0), 6.0);
    }

    #[test]
    fn bed_grid_refuses_unusable_samples() {
        let new = |spacing, size, heights: Vec<f32>| SwashBedGrid::new([0.0; 2], spacing, size, heights);
        assert_eq!(
            new([1.0; 2], [2, 2], vec![0.0; 3]),
            Err(SwashError::BedGridSize {
                size: [2, 2],
                heights: 3
            })
        );
        assert!(new([1.0; 2], [1, 4], vec![0.0; 4]).is_err());
        assert!(new([1.0; 2], [SWASH_BED_GRID_MAX_SIDE + 1, 2], vec![0.0; 8194]).is_err());
        assert!(new([0.0, 1.0], [2, 2], vec![0.0; 4]).is_err());
        assert!(new([1.0, f32::NAN], [2, 2], vec![0.0; 4]).is_err());
        assert!(new([1.0; 2], [2, 2], vec![0.0, 0.0, f32::INFINITY, 0.0]).is_err());
        assert!(SwashBedGrid::new([f32::NAN, 0.0], [1.0; 2], [2, 2], vec![0.0; 4]).is_err());
    }

    #[test]
    fn bed_sources_compare_by_content_and_function_identity() {
        let flat =
            |h: f32| SwashBed::Grid(SwashBedGrid::new([0.0; 2], [1.0; 2], [2, 2], vec![h; 4]).expect("grid"));
        assert_eq!(flat(1.0), flat(1.0));
        assert_ne!(flat(1.0), flat(2.0));
        let func = SwashBed::function(|x, _| x);
        assert_eq!(func, func.clone());
        assert_ne!(func, SwashBed::function(|x, _| x));
        assert_eq!(SwashBed::default(), SwashBed::Terrain);
    }

    #[test]
    fn setting_or_refreshing_the_bed_bumps_its_revision_only() {
        let mut settings = SwashSettings::default();
        settings.set_bed(SwashBed::Slope { slope: 0.1 });
        assert_eq!((settings.bed_revision, settings.generation), (1, 0));
        settings.refresh_bed();
        assert_eq!((settings.bed_revision, settings.generation), (2, 0));
        assert_eq!(settings.bed, SwashBed::Slope { slope: 0.1 });
    }

    /// Without a GPU this is the whole of what the strip samples: the default source is the
    /// terrain bed or the 8 % beach bit for bit, and any other source ignores the terrain.
    #[test]
    fn resolved_beds_sample_their_source() {
        let map = TerrainMap::from_heights(2, 2, vec![0.0, 0.3, 0.6, 1.0], 64.0, 10.0, -5.0).expect("map");
        let resolve = |bed: &SwashBed, terrain: Option<&TerrainMap>, x: f32, z: f32| {
            let origin = [3.0, -2.5];
            ResolvedBed { bed, terrain, origin }.bed_height(x, z).to_bits()
        };
        let slope = SwashBed::Slope { slope: 0.25 };
        let func = SwashBed::function(|x, z| x * z);
        for (x, z) in [(0.0_f32, 0.0_f32), (3.7, -11.3), (-20.1, 17.9)] {
            let default = SwashBed::default();
            assert_eq!(
                resolve(&default, Some(&map), x, z),
                map.sample_bilinear(x, z).to_bits()
            );
            assert_eq!(resolve(&default, None, x, z), ((z - -2.5) * 0.08).to_bits());
            for terrain in [None, Some(&map)] {
                assert_eq!(resolve(&slope, terrain, x, z), ((z - -2.5) * 0.25).to_bits());
                assert_eq!(resolve(&func, terrain, x, z), (x * z).to_bits());
            }
        }
    }
}
