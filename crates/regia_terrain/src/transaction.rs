// SPDX-License-Identifier: MPL-2.0
//! Transactional runtime terrain deformation (`TerrainDeformation`), cave/tunnel boundary
//! coupling (`CaveBoundary`), deterministic integer-millimeter edit journal with save/restore
//! and late-join compacted snapshots, and volume accounting (ADR-16495).
//!
//! # Overview
//!
//! Gameplay systems (sand digging, crater carving, earthmoving) open a transaction on a world
//! region with [`TerrainDeformation::begin`], queue one or more [`DeformOp`] edits with
//! [`TerrainDeformation::submit`], and apply them atomically with [`TerrainDeformation::commit`]
//! (or discard them with [`TerrainDeformation::abort`]). [`TerrainDeformation::restore`] rolls
//! the terrain back to any prior journal sequence point (`0` is the unedited base terrain).
//!
//! # Determinism across x86-64 and aarch64
//!
//! Every height mutation runs in exact integer millimeters (`i32`, `1 mm = 0.001 m`) with Q16
//! fixed-point brush weights (`0..=65_536`) and exact integer square roots (`u128`), converting
//! between `f32` meters and `i32` millimeters exclusively through
//! [`regia_world_geom::units::m_to_mm`] and [`regia_world_geom::units::mm_to_m`]. No
//! floating-point transcendentals, FMA instructions, or hash-map iteration orders appear on the
//! edit path, so heights match bit for bit on x86-64 and aarch64.
//!
//! # Exact operation order
//!
//! 1. Sample coordinates `(col, row)` map to world millimeters with the exact integer formula
//!    `origin_mm - extent_mm / 2 + (2 * i * extent_mm + (n - 1)) / (2 * (n - 1))` (matching
//!    `regia_world_geom::cooked::LatticeConstants::vertex_mm`).
//! 2. For a brush at `(cx_mm, cz_mm)` with radius `r_mm > 0`, squared distance
//!    `d2 = dx^2 + dz^2` is evaluated in `i128`; samples with `d2 >= r_mm^2` receive weight `0`.
//! 3. Inside the brush, `u_q16 = (d2 << 16) / r2` and `t_q16 = isqrt((d2 << 32) / r2)` yield the
//!    Q16 weight `w` in `0..=65_536` for [`FalloffProfile`]:
//!    - [`FalloffProfile::Flat`][]: `65_536`.
//!    - [`FalloffProfile::Linear`][]: `65_536 - t_q16`.
//!    - [`FalloffProfile::Smoothstep`][]: `65_536 - (3 * t2 - 2 * t3)` where `t2 = (t * t) >> 16`
//!      and `t3 = (t2 * t) >> 16`.
//!    - [`FalloffProfile::Quadratic`][]: `((65_536 - u_q16)^2) >> 16`.
//!    - [`FalloffProfile::Cosine`][]: `32_768 - (sin_half_pi_q30(2 * t - 1) >> 15)` using a
//!      9th-order odd integer Horner polynomial exact at endpoints and midpoint.
//! 4. Each op updates samples in ascending `(row, col)` order, clamps to the map's height bounds
//!    in millimeters, and passes the candidate through [`CaveBoundary::clamp_sample_mm`].
//! 5. Volume accounting integrates the net per-sample height change over the transaction using
//!    dual-cell trapezoidal weights (`1` interior, `1/2` edge, `1/4` corner) in exact `i128`
//!    quarter-cubic-millimeters so the sum equals the exact piecewise-linear surface integral.
//! 6. [`DeformOp::SandSlump`] is an integer Jacobi slide. Each pass computes one truncated flux
//!    per axis edge, `dn * (g - crit) * rate_q16 / (g * 65_536)`, with `dn = hi - hj` and
//!    `g = isqrt(dn^2 + dt^2)`, then adds the fluxes. The rate is at most `0.25` and is scaled per
//!    axis when the X and Z sample spacings differ. No floating-point transcendentals run on this
//!    path.
//!
//! # Cave boundary coupling
//!
//! When a [`CaveBoundary`] (built from [`regia_world_geom::WorldGeom`] via
//! [`CaveBoundary::from_world_geom`] or explicit volumes/entrances) is attached:
//! - **Never open a hole into a cave**: any sample lying over a covered cave or tunnel roof
//!   (`TriKind::Roof` or [`CaveVolumeMm`]) cannot be lowered below `roof_mm + min_cover_mm` (nor
//!   lowered further if already below it).
//! - **Never seal an entrance**: mouth-ring vertices (`ring_pins`) and cut mouth cells stay
//!   pinned (`delta == 0`) so the terrain-to-tunnel seam never tears or closes; samples inside an
//!   entrance portal apron ([`CaveEntranceMm`]) cannot be raised above
//!   `max(portal_top_mm - min_clearance_mm, floor_mm)`.
//!
//! # Terrain height consumers updated on commit and restore
//!
//! Calling [`commit_terrain_deformation`] / [`restore_terrain_deformation`] (or
//! [`TerrainDeformation::commit`] / [`TerrainDeformation::restore`] plus message emission) updates:
//! 1. **CPU height mirror & spatial pyramid**: [`Terrain::map`] and [`Terrain::minmax`] (also
//!    drives CDLOD culling and `regia_pick` / [`crate::pick::raycast_with_holes`]).
//! 2. **Render height tiles**: linked [`crate::TerrainSharedDraw`] via
//!    `TerrainHeightPatches::send_to_draw` (GPU height texture dirty rect, height mips, slope
//!    mips, shadow key, virtual texture in-place page rebake with zero full cache flush, and DDGI
//!    `height_edit_boxes`).
//! 3. **Physics heightfield collider**: [`TerrainHeightsChanged`] drives
//!    `RuntimeTerrainColliderPlugin` (and `flush_terrain_collider_rect` in `regia_framework`) on
//!    Regia's `phys_v2` stack; direct `regia_phys_core::geom::HeightField` users can apply
//!    [`TerrainDeformation::heights_mm_rect`] via `HeightField::patch_heights_mm`.
//! 4. **Navigation mesh**: [`TerrainHeightsChanged`] feeds `NavWorldPlugin`'s `NavRegionQueue` to
//!    rebuild touched `NavTileCache` tiles incrementally.
//! 5. **Scatter placement**: [`TerrainHeightsChanged`] triggers `resit_runtime_scatter` to re-sit
//!    resident scatter tiles on the new elevations.
//! 6. **Water / shore distance cache**: mutating [`Terrain`] marks it changed for
//!    `WaterPlugin::sync_terrain_water` (rebaking [`crate::water_body::WaterShore`] /
//!    [`crate::water_body::ShoreField`] on the cadence or immediately via `flush_terrain_shore`).
//! 7. **Sun cover**: mutating [`Terrain`] triggers `update_terrain_sun_cover`.
//! 8. **Editor sculpt log**: [`crate::TerrainEdits`] is notified when present on the entity.
//! 9. **Grass & footsteps**: live readers of [`Terrain::map`] / GPU height texture see the new
//!    heights immediately on the next frame.

use std::collections::BTreeMap;

use regia_app::prelude::*;
use regia_world_geom::WorldGeom;
use regia_world_geom::cooked::TriKind;
use regia_world_geom::ground::GroundLattice;
use regia_world_geom::units::{m_to_mm, mm_to_m};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::deform::DirtyRect;
use crate::gpu::GpuSandSlumpHandle;
use crate::imprint::{
    IMPRINT_Q14, ImprintCell, ImprintShapeMm, MAX_IMPRINT_EXTENT_MM, MAX_IMPRINT_SLOPE_Q16, push_to_q14,
    solve_imprint, unit_q14,
};
use crate::layer_paint::LayerWeightMap;
use crate::layers::TerrainLayers;
use crate::runtime_patch::{PatchTarget, TerrainHeightPatches, TerrainHeightsChanged};
use crate::sampler::TerrainMap;
use crate::sand_slump::{
    MAX_SLUMP_ITERATIONS, MOISTURE_MILLI_MAX, Q16_ONE, SandLawQ, SandMaterialMap, SandMaterialTable,
    SandParamError, SandRelaxRequest, SandSlumpRuntime, SandSlumpSettings, SandSlumpSolverKind,
    SandSlumpStats, SandWetnessMask, bounding_cover, expanded_radius_mm, moisture_to_milli, rate_to_q16,
    relax_height_grid_materials, sample_terrain_material_ids, sand_law_from_settings, tan_to_q16,
};
use crate::{Terrain, TerrainEdits, TerrainPaint};

/// Magic bytes prefixing a serialized [`DeformJournal`] blob.
pub const DEFORM_JOURNAL_MAGIC: &[u8; 4] = b"RGTD";

/// Magic bytes prefixing a serialized compacted [`DeformSnapshot`] blob.
pub const DEFORM_SNAPSHOT_MAGIC: &[u8; 4] = b"RGTS";

/// Current wire/storage format version for [`DeformJournal`] and [`DeformSnapshot`].
pub const DEFORM_FORMAT_VERSION: u32 = 1;

/// Maximum serialized journal or snapshot blob size accepted by `from_bytes` (128 MiB).
pub const MAX_DEFORM_BLOB_BYTES: usize = 128 << 20;

/// Maximum queued operations inside a single open transaction.
pub const MAX_OPS_PER_TRANSACTION: usize = 256;

/// Maximum smooth iterations per [`DeformOp::Smooth`] operation.
pub const MAX_SMOOTH_ITERATIONS: u32 = 16;

/// Maximum journal entries retained before refusing additional commits (hosts can compact to a
/// snapshot when exceeded).
pub const MAX_JOURNAL_ENTRIES: usize = 65_536;

/// Default minimum rock cover over a cave/tunnel roof in millimeters (0.5 m).
pub const DEFAULT_CAVE_MIN_COVER_MM: i32 = 500;

/// Default minimum vertical clearance preserved inside a cave/tunnel entrance in millimeters (2.0 m).
pub const DEFAULT_ENTRANCE_CLEARANCE_MM: i32 = 2_000;

/// Q16 unity weight (`1.0`).
const WEIGHT_ONE: u64 = 65_536;

/// Opaque identifier for an open deformation transaction returned by [`TerrainDeformation::begin`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct DeformTxId(pub u64);

/// Radial falloff profile for [`DeformOp`] brushes (exact integer Q16 evaluation).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum FalloffProfile {
    /// Constant weight `1` strictly inside the radius, `0` at and outside the radius.
    Flat,
    /// Linear cone `1 - d / r`.
    Linear,
    /// Cubic Hermite `1 - (3 t^2 - 2 t^3)` where `t = d / r`.
    #[default]
    Smoothstep,
    /// Quartic crater bowl `(1 - (d / r)^2)^2`.
    Quadratic,
    /// Raised cosine `0.5 * (1 + cos(pi * d / r))` via an exact integer odd Horner polynomial.
    Cosine,
}

/// World-space region that a transaction is confined to. Samples outside this region are never
/// modified when the transaction commits.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub enum DeformRegion {
    /// Entire terrain map.
    #[default]
    Full,
    /// Axis-aligned world XZ box `[min[0]..=max[0]] × [min[1]..=max[1]]` in meters.
    WorldBox {
        /// Minimum `[x, z]` corner, meters.
        min: [f32; 2],
        /// Maximum `[x, z]` corner, meters.
        max: [f32; 2],
    },
    /// World XZ disc around `center` with `radius_m` in meters.
    Circle {
        /// Disc center `[x, z]`, meters.
        center: [f32; 2],
        /// Disc radius, meters (`> 0`).
        radius_m: f32,
    },
}

/// Canonical integer-millimeter representation of [`DeformRegion`] stored in the journal.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum DeformRegionMm {
    /// Entire terrain map.
    Full,
    /// Axis-aligned world XZ box in integer millimeters.
    WorldBox {
        /// Minimum `[x_mm, z_mm]`.
        min_mm: [i32; 2],
        /// Maximum `[x_mm, z_mm]`.
        max_mm: [i32; 2],
    },
    /// World XZ disc in integer millimeters.
    Circle {
        /// Center `[x_mm, z_mm]`.
        center_mm: [i32; 2],
        /// Radius in millimeters (`> 0`).
        radius_mm: i32,
    },
}

impl DeformRegionMm {
    /// Whether [`canonicalize_region`] can produce this region.
    fn is_valid(&self) -> bool {
        match *self {
            Self::Full => true,
            Self::WorldBox { min_mm, max_mm } => min_mm[0] <= max_mm[0] && min_mm[1] <= max_mm[1],
            Self::Circle { radius_mm, .. } => radius_mm > 0,
        }
    }

    fn contains(&self, x_mm: i64, z_mm: i64) -> bool {
        match *self {
            Self::Full => true,
            Self::WorldBox { min_mm, max_mm } => {
                x_mm >= i64::from(min_mm[0])
                    && x_mm <= i64::from(max_mm[0])
                    && z_mm >= i64::from(min_mm[1])
                    && z_mm <= i64::from(max_mm[1])
            }
            Self::Circle { center_mm, radius_mm } => {
                let dx = i128::from(x_mm) - i128::from(center_mm[0]);
                let dz = i128::from(z_mm) - i128::from(center_mm[1]);
                let r = i128::from(radius_mm);
                dx * dx + dz * dz <= r * r
            }
        }
    }

    fn world_bounds_mm(&self) -> Option<([i64; 2], [i64; 2])> {
        match *self {
            Self::Full => None,
            Self::WorldBox { min_mm, max_mm } => Some((
                [i64::from(min_mm[0]), i64::from(min_mm[1])],
                [i64::from(max_mm[0]), i64::from(max_mm[1])],
            )),
            Self::Circle { center_mm, radius_mm } => {
                let r = i64::from(radius_mm);
                Some((
                    [i64::from(center_mm[0]) - r, i64::from(center_mm[1]) - r],
                    [i64::from(center_mm[0]) + r, i64::from(center_mm[1]) + r],
                ))
            }
        }
    }
}

/// A single terrain edit queued into an open transaction via [`TerrainDeformation::submit`].
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub enum DeformOp {
    /// Remove/lower terrain within `radius_m` by up to `depth_m` (`>= 0`) with `falloff`.
    Dig {
        /// Brush center `[x, z]` in world meters.
        center: [f32; 2],
        /// Brush radius in meters (`> 0`).
        radius_m: f32,
        /// Maximum depth removed at the center in meters (`>= 0`).
        depth_m: f32,
        /// Radial falloff curve.
        falloff: FalloffProfile,
    },
    /// Add/pile terrain within `radius_m` by up to `height_m` (`>= 0`) with `falloff`.
    Add {
        /// Brush center `[x, z]` in world meters.
        center: [f32; 2],
        /// Brush radius in meters (`> 0`).
        radius_m: f32,
        /// Maximum height added at the center in meters (`>= 0`).
        height_m: f32,
        /// Radial falloff curve.
        falloff: FalloffProfile,
    },
    /// Blend terrain heights toward `target_height_m` with `strength` in `0..=1` and `falloff`.
    SetHeight {
        /// Brush center `[x, z]` in world meters.
        center: [f32; 2],
        /// Brush radius in meters (`> 0`).
        radius_m: f32,
        /// Target elevation in world meters.
        target_height_m: f32,
        /// Blend strength in `0..=1`.
        strength: f32,
        /// Radial falloff curve.
        falloff: FalloffProfile,
    },
    /// Smooth terrain heights with a deterministic 3×3 binomial Jacobi filter (`strength` in
    /// `0..=1`, `iterations` in `1..=MAX_SMOOTH_ITERATIONS`).
    Smooth {
        /// Brush center `[x, z]` in world meters.
        center: [f32; 2],
        /// Brush radius in meters (`> 0`).
        radius_m: f32,
        /// Blend strength per iteration in `0..=1`.
        strength: f32,
        /// Number of Jacobi smoothing passes (`1..=16`).
        iterations: u32,
        /// Radial falloff curve.
        falloff: FalloffProfile,
    },
    /// Lower a crater bowl by `depth_m` (using `falloff`) and raise a rim by `rim_height_m`
    /// (`sin^2(pi * t)` integer polynomial) in one deterministic fixed-point pass.
    Crater {
        /// Crater center `[x, z]` in world meters.
        center: [f32; 2],
        /// Crater radius in meters (`> 0`).
        radius_m: f32,
        /// Bowl depth at center in meters (`>= 0`).
        depth_m: f32,
        /// Raised rim height in meters (`>= 0`).
        rim_height_m: f32,
        /// Bowl radial falloff curve (typically [`FalloffProfile::Quadratic`]).
        falloff: FalloffProfile,
    },
    /// Redistribute sand inside `radius_m` toward the dry, damp, and soaked repose tangents.
    ///
    /// Heights move between samples; the unweighted sum of sample millimeters is unchanged unless
    /// a sample is clamped to the map range or to a cave boundary. Moisture is the uniform value
    /// here. A [`crate::sand_slump::SandWetnessMask`] on the controller overrides it per cell when
    /// the mask matches the terrain grid.
    SandSlump {
        /// Disc center `[x, z]` in world meters.
        center: [f32; 2],
        /// Disc radius in meters (`> 0`). Samples outside the disc stay pinned.
        radius_m: f32,
        /// Dry repose tangent (`>= 0` and `< 64`).
        dry_repose_tan: f32,
        /// Damp repose tangent (`>= 0` and `< 64`).
        wet_repose_tan: f32,
        /// Soaked repose tangent (`>= 0` and `< 64`).
        soaked_repose_tan: f32,
        /// Uniform moisture in `0..=1`.
        moisture: f32,
        /// Moisture where the tangent is `wet_repose_tan` (`0..=1`, `<= soaked_at`).
        wet_at: f32,
        /// Moisture where the tangent is `soaked_repose_tan` (`0..=1`).
        soaked_at: f32,
        /// Jacobi passes (`1..=64`).
        iterations: u32,
        /// Fraction of the excess slope moved each pass (`0..=1`).
        rate: f32,
    },
    /// Presses a body footprint down to a floor height and lays the removed height, millimeter
    /// for millimeter, in a rim around the footprint. The sum of sample heights does not change.
    Imprint {
        /// Footprint center in world XZ meters.
        center: [f32; 2],
        /// Footprint half sizes along its own axes in meters (`> 0`). A disc reads the first
        /// value as its radius.
        half_extents: [f32; 2],
        /// World XZ direction of the footprint's first axis. Any finite non-zero length; a zero
        /// vector means the world X axis.
        axis: [f32; 2],
        /// `true` for a disc footprint, `false` for a box.
        disc: bool,
        /// World height in meters of the floor at the footprint center. The samples under the
        /// footprint are lowered to the floor.
        floor_height_m: f32,
        /// Slope of the floor along world X and Z, in meters of height per meter (`-2..=2`).
        /// `[0, 0]` is a level floor.
        floor_slope: [f32; 2],
        /// Most that one sample is lowered by this operation, in meters (`>= 0`).
        max_cut_m: f32,
        /// Width of the rim ring around the footprint in meters (`> 0`).
        rim_width_m: f32,
        /// Share of the removed height laid evenly around a moving footprint (`0..=1`); the
        /// rest goes ahead of it. A footprint that does not move lays all of it evenly.
        rim_share: f32,
        /// Direction the footprint moves in world XZ, with a length in `0..=1` that says how
        /// far the rim leans that way (`0` is an even ring).
        push: [f32; 2],
    },
}

/// Canonical integer-millimeter representation of [`DeformOp`] stored in the journal so replay
/// never re-quantizes floats.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum DeformOpMm {
    /// Fixed-point [`DeformOp::Dig`].
    Dig {
        /// Center `[x_mm, z_mm]`.
        center_mm: [i32; 2],
        /// Radius in millimeters (`> 0`).
        radius_mm: i32,
        /// Depth in millimeters (`>= 0`).
        depth_mm: i32,
        /// Radial falloff curve.
        falloff: FalloffProfile,
    },
    /// Fixed-point [`DeformOp::Add`].
    Add {
        /// Center `[x_mm, z_mm]`.
        center_mm: [i32; 2],
        /// Radius in millimeters (`> 0`).
        radius_mm: i32,
        /// Height in millimeters (`>= 0`).
        height_mm: i32,
        /// Radial falloff curve.
        falloff: FalloffProfile,
    },
    /// Fixed-point [`DeformOp::SetHeight`].
    SetHeight {
        /// Center `[x_mm, z_mm]`.
        center_mm: [i32; 2],
        /// Radius in millimeters (`> 0`).
        radius_mm: i32,
        /// Target elevation in millimeters.
        target_height_mm: i32,
        /// Blend strength in Q16 (`0..=65_536`).
        strength_q16: u32,
        /// Radial falloff curve.
        falloff: FalloffProfile,
    },
    /// Fixed-point [`DeformOp::Smooth`].
    Smooth {
        /// Center `[x_mm, z_mm]`.
        center_mm: [i32; 2],
        /// Radius in millimeters (`> 0`).
        radius_mm: i32,
        /// Blend strength per iteration in Q16 (`0..=65_536`).
        strength_q16: u32,
        /// Number of Jacobi passes (`1..=16`).
        iterations: u32,
        /// Radial falloff curve.
        falloff: FalloffProfile,
    },
    /// Fixed-point [`DeformOp::Crater`].
    Crater {
        /// Center `[x_mm, z_mm]`.
        center_mm: [i32; 2],
        /// Radius in millimeters (`> 0`).
        radius_mm: i32,
        /// Bowl depth in millimeters (`>= 0`).
        depth_mm: i32,
        /// Rim height in millimeters (`>= 0`).
        rim_height_mm: i32,
        /// Bowl falloff curve.
        falloff: FalloffProfile,
    },
    /// Fixed-point [`DeformOp::SandSlump`].
    SandSlump {
        /// Center `[x_mm, z_mm]`.
        center_mm: [i32; 2],
        /// Radius in millimeters (`> 0`).
        radius_mm: i32,
        /// Dry repose tangent in Q16.
        dry_q16: u32,
        /// Damp repose tangent in Q16.
        wet_q16: u32,
        /// Soaked repose tangent in Q16.
        soaked_q16: u32,
        /// Uniform moisture in milli-units (`0..=1000`).
        moisture_milli: u16,
        /// Moisture milli where the tangent is `wet_q16`.
        wet_at_milli: u16,
        /// Moisture milli where the tangent is `soaked_q16`.
        soaked_at_milli: u16,
        /// Jacobi passes (`1..=64`).
        iterations: u32,
        /// Slide rate in Q16 (`0..=65_536`).
        rate_q16: u32,
    },
    /// Integer form of [`DeformOp::Imprint`].
    Imprint {
        /// Center `[x_mm, z_mm]`.
        center_mm: [i32; 2],
        /// Footprint half sizes in millimeters (`> 0`).
        half_extents_mm: [i32; 2],
        /// Unit direction of the first footprint axis in Q14.
        axis_q14: [i32; 2],
        /// `true` for a disc footprint.
        disc: bool,
        /// Floor height at the center in millimeters.
        floor_mm: i32,
        /// Floor slope along world X and Z in Q16 (`-131_072..=131_072`).
        floor_slope_q16: [i32; 2],
        /// Largest cut of one sample in millimeters (`>= 0`).
        max_cut_mm: i32,
        /// Rim ring width in millimeters (`> 0`).
        rim_width_mm: i32,
        /// Even-ring share in Q16 (`0..=65_536`).
        rim_share_q16: u32,
        /// Push direction in Q14, length `0..=16_384`.
        push_q14: [i32; 2],
    },
}

impl DeformOpMm {
    /// Whether [`canonicalize_op`] can produce this op.
    fn is_valid(&self) -> bool {
        let strength = |q16: u32| u64::from(q16) <= WEIGHT_ONE;
        // A tangent just under 64 rounds up to 64 in Q16.
        let tangent = |q16: u32| q16 <= 64 * Q16_ONE;
        let (_, radius_mm) = self.center_and_radius_mm();
        radius_mm > 0
            && match *self {
                Self::Dig { depth_mm, .. } => depth_mm >= 0,
                Self::Add { height_mm, .. } => height_mm >= 0,
                Self::SetHeight { strength_q16, .. } => strength(strength_q16),
                Self::Smooth {
                    strength_q16,
                    iterations,
                    ..
                } => strength(strength_q16) && (1..=MAX_SMOOTH_ITERATIONS).contains(&iterations),
                Self::Crater {
                    depth_mm,
                    rim_height_mm,
                    ..
                } => depth_mm >= 0 && rim_height_mm >= 0,
                Self::SandSlump {
                    dry_q16,
                    wet_q16,
                    soaked_q16,
                    moisture_milli,
                    wet_at_milli,
                    soaked_at_milli,
                    iterations,
                    rate_q16,
                    ..
                } => {
                    [dry_q16, wet_q16, soaked_q16].into_iter().all(tangent)
                        && moisture_milli <= MOISTURE_MILLI_MAX
                        && wet_at_milli <= soaked_at_milli
                        && soaked_at_milli <= MOISTURE_MILLI_MAX
                        && (1..=MAX_SLUMP_ITERATIONS).contains(&iterations)
                        && rate_q16 <= Q16_ONE
                }
                Self::Imprint {
                    half_extents_mm,
                    axis_q14,
                    floor_slope_q16,
                    max_cut_mm,
                    rim_width_mm,
                    rim_share_q16,
                    push_q14,
                    ..
                } => {
                    let extent = |mm: i32| (1..=MAX_IMPRINT_EXTENT_MM).contains(&mm);
                    let slope = |q16: i32| (-MAX_IMPRINT_SLOPE_Q16..=MAX_IMPRINT_SLOPE_Q16).contains(&q16);
                    let length2 =
                        |v: [i32; 2]| v.iter().map(|&c| i128::from(c) * i128::from(c)).sum::<i128>();
                    // Rounding each component to Q14 moves the length of a unit vector by less than one.
                    let shortest = i128::from(IMPRINT_Q14 - 1).pow(2);
                    let longest = i128::from(IMPRINT_Q14 + 1).pow(2);
                    half_extents_mm.into_iter().all(extent)
                        && extent(rim_width_mm)
                        && floor_slope_q16.into_iter().all(slope)
                        && max_cut_mm >= 0
                        && strength(rim_share_q16)
                        && (shortest..=longest).contains(&length2(axis_q14))
                        && length2(push_q14) <= longest
                }
            }
    }

    fn center_and_radius_mm(&self) -> ([i32; 2], i32) {
        match *self {
            Self::Dig {
                center_mm, radius_mm, ..
            }
            | Self::Add {
                center_mm, radius_mm, ..
            }
            | Self::SetHeight {
                center_mm, radius_mm, ..
            }
            | Self::Smooth {
                center_mm, radius_mm, ..
            }
            | Self::Crater {
                center_mm, radius_mm, ..
            }
            | Self::SandSlump {
                center_mm, radius_mm, ..
            } => (center_mm, radius_mm),
            Self::Imprint {
                center_mm,
                half_extents_mm,
                disc,
                rim_width_mm,
                ..
            } => {
                let hx = i64::from(half_extents_mm[0]);
                let hz = if disc { 0 } else { i64::from(half_extents_mm[1]) };
                let reach = isqrt_u128((hx * hx + hz * hz) as u128) as i64 + i64::from(rim_width_mm) + 1;
                (center_mm, i32::try_from(reach).unwrap_or(i32::MAX))
            }
        }
    }
}

/// Errors returned by [`TerrainDeformation`] transactions, journal persistence, and restore.
///
/// [`Self::code`] returns the stable lowercase ASCII agent protocol error code documented in
/// `book/agents/terrain-deform.md` and `book/agents/terrain-sand.md`.
#[derive(Clone, Debug, Error, PartialEq)]
pub enum DeformTxError {
    /// A transaction is already open; commit or abort it before starting another or restoring.
    #[error("a terrain deformation transaction ({0}) is already open")]
    TransactionOpen(u64),
    /// No transaction is currently open.
    #[error("no terrain deformation transaction is open")]
    NoOpenTransaction,
    /// Supplied transaction id does not match the currently open transaction.
    #[error("transaction id {got} does not match open transaction {expected}")]
    TransactionMismatch {
        /// Active transaction id.
        expected: u64,
        /// Caller-provided transaction id.
        got: u64,
    },
    /// Invalid region bounds or radius.
    #[error("invalid deformation region: {0}")]
    BadRegion(String),
    /// Brush center coordinates are not finite.
    #[error("brush center must be finite, got {0:?}")]
    BadCenter([f32; 2]),
    /// Brush radius is not finite or not strictly positive.
    #[error("brush radius_m must be finite and > 0, got {0}")]
    BadRadius(f32),
    /// Brush depth, height, rim, or target height is invalid.
    #[error("brush depth/height invalid: {0}")]
    BadDepth(String),
    /// Brush strength is not finite or outside `0..=1`.
    #[error("brush strength must be finite and in 0..=1, got {0}")]
    BadStrength(f32),
    /// Smooth iteration count is outside `1..=MAX_SMOOTH_ITERATIONS`.
    #[error("smooth iterations must be in 1..={MAX_SMOOTH_ITERATIONS}, got {0}")]
    BadIterations(u32),
    /// Transaction already holds [`MAX_OPS_PER_TRANSACTION`] queued edits.
    #[error("transaction already holds the maximum {MAX_OPS_PER_TRANSACTION} queued ops")]
    TooManyOps,
    /// Journal reached [`MAX_JOURNAL_ENTRIES`].
    #[error("deformation journal reached the maximum {MAX_JOURNAL_ENTRIES} entries")]
    JournalFull,
    /// Requested restore sequence point is past the current journal length.
    #[error("restore point {requested} is beyond current journal sequence {current}")]
    InvalidRestorePoint {
        /// Requested sequence point.
        requested: u64,
        /// Current journal sequence point.
        current: u64,
    },
    /// Map grid dimensions or world transform do not match the bound journal/snapshot target.
    #[error("terrain map mismatch: {0}")]
    MapMismatch(String),
    /// Serialized journal or snapshot blob failed magic, checksum, size, or postcard decoding.
    #[error("failed to decode deformation blob: {0}")]
    BlobDecode(String),
    /// Serialized blob uses an unsupported format version.
    #[error("unsupported deformation format version {found}, expected {expected}")]
    BlobVersion {
        /// Version stored in the blob.
        found: u32,
        /// Supported version.
        expected: u32,
    },
    /// Cannot roll back past a compacted snapshot baseline without the pre-snapshot undo log.
    #[error(
        "cannot restore to point {requested}: state was loaded from compacted snapshot at seq {baseline}"
    )]
    RestoreBeforeBaseline {
        /// Requested sequence point.
        requested: u64,
        /// Snapshot baseline sequence.
        baseline: u64,
    },
    /// A sand repose tangent is non-finite, negative, or `>= 64`.
    #[error("sand repose tangent invalid: {0}")]
    BadRepose(String),
    /// Sand moisture or the wet/soaked thresholds are out of range.
    #[error("sand moisture invalid: {0}")]
    BadMoisture(String),
    /// The sand slide rate is non-finite or outside `0..=1`.
    #[error("sand slide rate must be finite and in 0..=1, got {0}")]
    BadRate(f32),
    /// Sand slump iterations are outside `1..=64`.
    #[error("sand slump iterations must be in 1..=64, got {0}")]
    BadSlumpIterations(u32),
    /// An imprint footprint, floor, cut, rim or push value is not finite or is out of range.
    #[error("imprint: {0}")]
    BadImprint(String),
}

impl DeformTxError {
    /// Stable lowercase ASCII error code for the agent protocol (`book/agents/terrain-deform.md`,
    /// `book/agents/terrain-sand.md`).
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::TransactionOpen(_) => "deform_tx_open",
            Self::NoOpenTransaction => "deform_no_tx",
            Self::TransactionMismatch { .. } => "deform_tx_mismatch",
            Self::BadRegion(_) => "deform_bad_region",
            Self::BadCenter(_) => "deform_bad_center",
            Self::BadRadius(_) => "deform_bad_radius",
            Self::BadDepth(_) => "deform_bad_depth",
            Self::BadStrength(_) => "deform_bad_strength",
            Self::BadIterations(_) => "deform_bad_iterations",
            Self::TooManyOps => "deform_too_many_ops",
            Self::JournalFull => "deform_journal_full",
            Self::InvalidRestorePoint { .. } => "deform_bad_restore_point",
            Self::MapMismatch(_) => "deform_map_mismatch",
            Self::BlobDecode(_) => "deform_blob_decode",
            Self::BlobVersion { .. } => "deform_blob_version",
            Self::RestoreBeforeBaseline { .. } => "deform_restore_before_baseline",
            Self::BadRepose(_) => "sand_bad_angle",
            Self::BadMoisture(_) => "sand_bad_moisture",
            Self::BadRate(_) => "sand_bad_rate",
            Self::BadSlumpIterations(_) => "sand_bad_iterations",
            Self::BadImprint(_) => "deform_bad_imprint",
        }
    }
}

/// Removed and added earth volume reported by a deformation commit or cumulative journal state.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct VolumeAccounting {
    /// Volume removed (dug below pre-commit surface), cubic meters (`>= 0`).
    pub removed_m3: f64,
    /// Volume added (piled above pre-commit surface), cubic meters (`>= 0`).
    pub added_m3: f64,
    /// Net volume change (`added_m3 - removed_m3`), cubic meters.
    pub net_m3: f64,
    /// Exact integer removed volume in cubic millimeters (`>= 0`).
    pub removed_mm3: i128,
    /// Exact integer added volume in cubic millimeters (`>= 0`).
    pub added_mm3: i128,
}

impl VolumeAccounting {
    /// Builds [`VolumeAccounting`] from exact quarter-cubic-millimeter accumulators.
    #[must_use]
    pub fn from_quarter_mm3(removed_q: i128, added_q: i128) -> Self {
        let removed_mm3 = (removed_q.max(0) + 2) / 4;
        let added_mm3 = (added_q.max(0) + 2) / 4;
        Self::from_mm3(removed_mm3, added_mm3)
    }

    /// Builds [`VolumeAccounting`] from exact cubic-millimeter totals.
    #[must_use]
    pub fn from_mm3(removed_mm3: i128, added_mm3: i128) -> Self {
        let removed_m3 = removed_mm3 as f64 * 1.0e-9;
        let added_m3 = added_mm3 as f64 * 1.0e-9;
        Self {
            removed_m3,
            added_m3,
            net_m3: added_m3 - removed_m3,
            removed_mm3,
            added_mm3,
        }
    }

    /// Accumulates another volume report into `self`.
    pub fn accumulate(&mut self, other: &Self) {
        *self = Self::from_mm3(
            self.removed_mm3 + other.removed_mm3,
            self.added_mm3 + other.added_mm3,
        );
    }
}

/// A roof triangle of a cave or tunnel volume in world millimeters.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaveRoofTriMm {
    /// Three vertices `[x_mm, y_mm, z_mm]` in world millimeters.
    pub v: [[i64; 3]; 3],
    /// Precomputed XZ bounding box `[min_x, min_z, max_x, max_z]` in world millimeters.
    pub xz_bounds: [i64; 4],
}

impl CaveRoofTriMm {
    /// Constructs a roof triangle with precomputed XZ bounds.
    #[must_use]
    pub fn new(v: [[i64; 3]; 3]) -> Self {
        let min_x = v[0][0].min(v[1][0]).min(v[2][0]);
        let max_x = v[0][0].max(v[1][0]).max(v[2][0]);
        let min_z = v[0][2].min(v[1][2]).min(v[2][2]);
        let max_z = v[0][2].max(v[1][2]).max(v[2][2]);
        Self {
            v,
            xz_bounds: [min_x, min_z, max_x, max_z],
        }
    }

    /// Evaluates the roof height (rounded up to whole millimeters) at world `(x_mm, z_mm)` if the
    /// point lies inside or on the XZ projection of the triangle. Uses exact `i128` cross
    /// products; returns `None` outside or for degenerate vertical triangles.
    #[must_use]
    pub fn roof_height_at_mm(&self, x_mm: i64, z_mm: i64) -> Option<i64> {
        if x_mm < self.xz_bounds[0]
            || x_mm > self.xz_bounds[2]
            || z_mm < self.xz_bounds[1]
            || z_mm > self.xz_bounds[3]
        {
            return None;
        }
        let ax = i128::from(self.v[0][0]);
        let az = i128::from(self.v[0][2]);
        let bx = i128::from(self.v[1][0]);
        let bz = i128::from(self.v[1][2]);
        let cx = i128::from(self.v[2][0]);
        let cz = i128::from(self.v[2][2]);
        let px = i128::from(x_mm);
        let pz = i128::from(z_mm);

        let det = (bx - ax) * (cz - az) - (bz - az) * (cx - ax);
        if det == 0 {
            return None;
        }
        let w0 = (bx - px) * (cz - pz) - (bz - pz) * (cx - px);
        let w1 = (cx - px) * (az - pz) - (cz - pz) * (ax - px);
        let w2 = det - w0 - w1;
        let inside = if det > 0 {
            w0 >= 0 && w1 >= 0 && w2 >= 0
        } else {
            w0 <= 0 && w1 <= 0 && w2 <= 0
        };
        if !inside {
            return None;
        }
        // Exact rational barycentric height rounded toward +infinity (conservative roof ceiling).
        let (num, den) = if det > 0 {
            (
                w0 * i128::from(self.v[0][1]) + w1 * i128::from(self.v[1][1]) + w2 * i128::from(self.v[2][1]),
                det,
            )
        } else {
            (
                (-w0) * i128::from(self.v[0][1])
                    + (-w1) * i128::from(self.v[1][1])
                    + (-w2) * i128::from(self.v[2][1]),
                -det,
            )
        };
        Some(div_ceil_i128(num, den) as i64)
    }
}

/// An axis-aligned cave or tunnel interior volume in world millimeters.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaveVolumeMm {
    /// Minimum `[x_mm, y_mm, z_mm]` corner in world millimeters.
    pub min_mm: [i64; 3],
    /// Maximum `[x_mm, y_mm, z_mm]` corner in world millimeters (`max_mm[1]` is the roof height).
    pub max_mm: [i64; 3],
}

impl CaveVolumeMm {
    /// Builds a cave volume from world-meter `[min, max]` corners.
    #[must_use]
    pub fn from_meters(min_m: [f32; 3], max_m: [f32; 3]) -> Self {
        let lo = [
            i64::from(m_to_mm(min_m[0].min(max_m[0]))),
            i64::from(m_to_mm(min_m[1].min(max_m[1]))),
            i64::from(m_to_mm(min_m[2].min(max_m[2]))),
        ];
        let hi = [
            i64::from(m_to_mm(min_m[0].max(max_m[0]))),
            i64::from(m_to_mm(min_m[1].max(max_m[1]))),
            i64::from(m_to_mm(min_m[2].max(max_m[2]))),
        ];
        Self {
            min_mm: lo,
            max_mm: hi,
        }
    }
}

/// An entrance or portal corridor in world millimeters that terrain piling must never seal.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaveEntranceMm {
    /// Minimum `[x_mm, y_mm, z_mm]` corner of the entrance footprint and vertical span.
    pub min_mm: [i64; 3],
    /// Maximum `[x_mm, y_mm, z_mm]` corner of the entrance footprint and vertical span.
    pub max_mm: [i64; 3],
    /// Walkable entrance floor elevation in millimeters.
    pub floor_mm: i32,
    /// Vertical headroom kept clear below `max_mm[1]` in millimeters.
    pub min_clearance_mm: i32,
}

impl CaveEntranceMm {
    /// Builds an entrance corridor from world-meter bounds, floor height, and clearance.
    #[must_use]
    pub fn from_meters(min_m: [f32; 3], max_m: [f32; 3], floor_m: f32, min_clearance_m: f32) -> Self {
        let lo = [
            i64::from(m_to_mm(min_m[0].min(max_m[0]))),
            i64::from(m_to_mm(min_m[1].min(max_m[1]))),
            i64::from(m_to_mm(min_m[2].min(max_m[2]))),
        ];
        let hi = [
            i64::from(m_to_mm(min_m[0].max(max_m[0]))),
            i64::from(m_to_mm(min_m[1].max(max_m[1]))),
            i64::from(m_to_mm(min_m[2].max(max_m[2]))),
        ];
        Self {
            min_mm: lo,
            max_mm: hi,
            floor_mm: m_to_mm(floor_m),
            min_clearance_mm: m_to_mm(min_clearance_m.max(0.0)),
        }
    }

    /// Maximum elevation allowed at this entrance before terrain would encroach on clearance.
    #[must_use]
    pub fn max_allowed_y_mm(&self) -> i64 {
        (self.max_mm[1] - i64::from(self.min_clearance_mm.max(0))).max(i64::from(self.floor_mm))
    }
}

/// A mouth-ring seam vertex pinned to its exact cooked elevation so terrain edits never tear
/// the collar between a terrain heightfield and a `regia_world_geom` tunnel mouth.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaveRingPinMm {
    /// World X coordinate of the ring vertex in millimeters.
    pub x_mm: i64,
    /// World Z coordinate of the ring vertex in millimeters.
    pub z_mm: i64,
    /// Pinned height in millimeters.
    pub height_mm: i32,
    /// Half-width around `(x_mm, z_mm)` pinned to the seam, millimeters.
    pub pin_radius_mm: i64,
}

/// Coupling boundary between runtime terrain deformation and `regia_world_geom` caves/tunnels
/// (ADR-16495).
///
/// Enforces two invariants in exact integer millimeters:
/// 1. **Roof cover floor**: no edit lowers a sample over a covered cave/tunnel roof below
///    `roof_mm + min_cover_mm` (a dig never opens a hole into a cave the geometry does not have).
/// 2. **Entrance preservation**: mouth-ring pins and cut mouth cells stay frozen (`delta == 0`),
///    and entrance portal corridors cap upward edits at `max(portal_top_mm - min_clearance_mm,
///    floor_mm)` (an add/pile/set never seals an entrance).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaveBoundary {
    /// Minimum rock cover over any cave/tunnel roof in millimeters.
    pub min_cover_mm: i32,
    /// Roof triangles extracted from `regia_world_geom` (`TriKind::Roof`).
    pub roofs: Vec<CaveRoofTriMm>,
    /// Optional explicit axis-aligned cave/tunnel interior volumes.
    pub volumes: Vec<CaveVolumeMm>,
    /// Entrance corridors/portals where piling is capped to preserve headroom.
    pub entrances: Vec<CaveEntranceMm>,
    /// Mouth-ring seam vertices pinned to keep the terrain-to-tunnel collar watertight.
    pub ring_pins: Vec<CaveRingPinMm>,
    /// Cut mouth lattice cell rectangles `[min_x, min_z, max_x, max_z]` in world millimeters.
    pub cut_cells: Vec<[i64; 4]>,
}

impl CaveBoundary {
    /// Creates an empty cave boundary with the given minimum rock cover (`min_cover_mm >= 0`).
    #[must_use]
    pub fn new(min_cover_mm: i32) -> Self {
        Self {
            min_cover_mm: min_cover_mm.max(0),
            ..Self::default()
        }
    }

    /// Extracts cave/tunnel roofs, mouth-ring pins, cut mouth cells, and outdoor entrance portals
    /// directly from a cooked [`WorldGeom`].
    #[must_use]
    pub fn from_world_geom(geom: &WorldGeom) -> Self {
        let cooked = geom.cooked();
        let min_cover_mm = cooked.settings.min_cover_mm.max(0);
        let mut boundary = Self::new(min_cover_mm);

        // 1. Canonical roof triangles from every cooked tile.
        for tile in &cooked.tiles {
            let ox = i64::from(tile.origin_mm[0]);
            let oz = i64::from(tile.origin_mm[1]);
            for tri in &tile.triangles {
                if tri.kind == TriKind::Roof {
                    let v = tri
                        .v
                        .map(|p| [ox + i64::from(p[0]), i64::from(p[1]), oz + i64::from(p[2])]);
                    boundary.roofs.push(CaveRoofTriMm::new(v));
                }
            }
        }

        // 2. Mouth-ring pins from the ground lattice.
        let lattice = &cooked.lattice;
        let cells = lattice.cells().max(1);
        let cell_mm = (i64::from(lattice.width_mm) / i64::from(cells)).max(1);
        let pin_radius_mm = (cell_mm / 2).max(1);
        let n = lattice.lattice_n.max(1);
        for pin in &cooked.ring_pins {
            let col = pin.vertex % n;
            let row = pin.vertex / n;
            boundary.ring_pins.push(CaveRingPinMm {
                x_mm: lattice.vertex_mm(col),
                z_mm: lattice.vertex_mm(row),
                height_mm: pin.height_mm,
                pin_radius_mm,
            });
        }

        // 3. Cut mouth cells from the cooked cut bitmaps.
        if !cooked.cut_bitmaps.is_empty() {
            let ground = GroundLattice::new(cooked);
            let g = u32::from(lattice.ground_tile_cells.max(1));
            let per = lattice.tiles_per_side();
            for bmp in &cooked.cut_bitmaps {
                let ta = bmp.tile % per;
                let tb = bmp.tile / per;
                let (c0, c1) = lattice.tile_cells(ta);
                let (r0, r1) = lattice.tile_cells(tb);
                let _ = g;
                for cj in r0..r1 {
                    for ci in c0..c1 {
                        if ground.is_cut(ci, cj, 0) || ground.is_cut(ci, cj, 1) {
                            let x0 = lattice.vertex_mm(ci);
                            let x1 = lattice.vertex_mm(ci + 1);
                            let z0 = lattice.vertex_mm(cj);
                            let z1 = lattice.vertex_mm(cj + 1);
                            boundary.cut_cells.push([x0, z0, x1, z1]);
                        }
                    }
                }
            }
        }

        // 4. Outdoor entrance portals (sides with `None` or named mouths).
        let pad_mm = i64::from(min_cover_mm.max(cell_mm as i32));
        for portal in &cooked.portals {
            let is_outdoor = portal.sides[0].is_none() || portal.sides[1].is_none() || portal.mouth.is_some();
            if !is_outdoor || portal.polygon_mm.is_empty() {
                continue;
            }
            let mut min_x = i64::MAX;
            let mut max_x = i64::MIN;
            let mut min_y = i64::MAX;
            let mut max_y = i64::MIN;
            let mut min_z = i64::MAX;
            let mut max_z = i64::MIN;
            for p in &portal.polygon_mm {
                min_x = min_x.min(i64::from(p[0]));
                max_x = max_x.max(i64::from(p[0]));
                min_y = min_y.min(i64::from(p[1]));
                max_y = max_y.max(i64::from(p[1]));
                min_z = min_z.min(i64::from(p[2]));
                max_z = max_z.max(i64::from(p[2]));
            }
            let floor_mm = portal.nav_mm[1].min(min_y as i32);
            boundary.entrances.push(CaveEntranceMm {
                min_mm: [min_x - pad_mm, min_y, min_z - pad_mm],
                max_mm: [max_x + pad_mm, max_y, max_z + pad_mm],
                floor_mm,
                min_clearance_mm: DEFAULT_ENTRANCE_CLEARANCE_MM,
            });
        }

        boundary
    }

    /// `true` when no cave roofs, volumes, entrances, ring pins, or cut cells are registered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.roofs.is_empty()
            && self.volumes.is_empty()
            && self.entrances.is_empty()
            && self.ring_pins.is_empty()
            && self.cut_cells.is_empty()
    }

    /// Highest cave/tunnel roof elevation in millimeters under `(x_mm, z_mm)` at or below
    /// `pre_op_mm + min_cover_mm`, or `None` when no cave roof lies beneath this sample.
    #[must_use]
    pub fn roof_under_mm(&self, x_mm: i64, z_mm: i64, pre_op_mm: i32) -> Option<i64> {
        let ceiling_cutoff = i64::from(pre_op_mm) + i64::from(self.min_cover_mm.max(0));
        let mut highest: Option<i64> = None;
        for tri in &self.roofs {
            if let Some(y_mm) = tri.roof_height_at_mm(x_mm, z_mm)
                && y_mm <= ceiling_cutoff
            {
                highest = Some(highest.map_or(y_mm, |h| h.max(y_mm)));
            }
        }
        for vol in &self.volumes {
            if x_mm >= vol.min_mm[0]
                && x_mm <= vol.max_mm[0]
                && z_mm >= vol.min_mm[2]
                && z_mm <= vol.max_mm[2]
                && vol.max_mm[1] <= ceiling_cutoff
            {
                let y_mm = vol.max_mm[1];
                highest = Some(highest.map_or(y_mm, |h| h.max(y_mm)));
            }
        }
        highest
    }

    /// Whether `(x_mm, z_mm)` lies on a pinned mouth-ring vertex or inside a cut mouth cell.
    #[must_use]
    pub fn is_mouth_pinned(&self, x_mm: i64, z_mm: i64) -> bool {
        for pin in &self.ring_pins {
            if (x_mm - pin.x_mm).abs() <= pin.pin_radius_mm && (z_mm - pin.z_mm).abs() <= pin.pin_radius_mm {
                return true;
            }
        }
        for cell in &self.cut_cells {
            if x_mm >= cell[0] && x_mm <= cell[2] && z_mm >= cell[1] && z_mm <= cell[3] {
                return true;
            }
        }
        false
    }

    /// Clamps a candidate height `candidate_mm` at `(x_mm, z_mm)` (whose pre-op height is
    /// `pre_op_mm`) against cave roof cover and entrance clearance rules. Returns
    /// `(clamped_mm, was_clamped)`.
    #[must_use]
    pub fn clamp_sample_mm(&self, x_mm: i64, z_mm: i64, pre_op_mm: i32, candidate_mm: i32) -> (i32, bool) {
        if self.is_empty() {
            return (candidate_mm, false);
        }
        // Step A: Mouth-ring pins and cut mouth cells stay frozen to preserve seam and opening.
        if self.is_mouth_pinned(x_mm, z_mm) {
            return (pre_op_mm, candidate_mm != pre_op_mm);
        }

        let mut value = i64::from(candidate_mm);
        let mut clamped = false;

        // Step B: Entrance corridor clearance cap (never seal an entrance by piling/raising).
        if value > i64::from(pre_op_mm) {
            for ent in &self.entrances {
                if x_mm >= ent.min_mm[0]
                    && x_mm <= ent.max_mm[0]
                    && z_mm >= ent.min_mm[2]
                    && z_mm <= ent.max_mm[2]
                {
                    let cap = ent.max_allowed_y_mm().max(i64::from(pre_op_mm));
                    if value > cap {
                        value = cap;
                        clamped = true;
                    }
                }
            }
        }

        // Step C: Roof overburden floor (never dig through a cave/tunnel ceiling).
        if value < i64::from(pre_op_mm)
            && let Some(roof_mm) = self.roof_under_mm(x_mm, z_mm, pre_op_mm)
        {
            let floor_limit = (roof_mm + i64::from(self.min_cover_mm.max(0))).min(i64::from(pre_op_mm));
            if value < floor_limit {
                value = floor_limit;
                clamped = true;
            }
        }

        let out = value.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
        (out, clamped)
    }
}

/// Grid geometry and height range bound to a [`TerrainDeformation`] journal or snapshot.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeformTargetMeta {
    /// Columns along X.
    pub width: u32,
    /// Rows along Z.
    pub height: u32,
    /// World width along X, millimeters.
    pub world_width_mm: i32,
    /// World depth along Z, millimeters.
    pub world_depth_mm: i32,
    /// Grid origin `[x_mm, z_mm]`, millimeters.
    pub grid_origin_mm: [i32; 2],
    /// Minimum allowed height, millimeters.
    pub min_height_mm: i32,
    /// Maximum allowed height, millimeters.
    pub max_height_mm: i32,
}

impl DeformTargetMeta {
    /// Captures the deterministic integer-millimeter descriptor of `map`.
    #[must_use]
    pub fn of(map: &TerrainMap) -> Self {
        let lo = m_to_mm(map.height_offset());
        let hi = m_to_mm(map.height_offset() + map.height_scale());
        Self {
            width: map.width(),
            height: map.height(),
            world_width_mm: m_to_mm(map.world_width()),
            world_depth_mm: m_to_mm(map.world_depth()),
            grid_origin_mm: [m_to_mm(map.grid_origin()[0]), m_to_mm(map.grid_origin()[1])],
            min_height_mm: lo.min(hi),
            max_height_mm: lo.max(hi),
        }
    }

    fn check_matches(&self, map: &TerrainMap) -> Result<(), DeformTxError> {
        let other = Self::of(map);
        if *self != other {
            return Err(DeformTxError::MapMismatch(format!(
                "expected {}x{} ({}x{} mm, origin {:?}, y {:?}..={:?}), got {}x{} ({}x{} mm, origin {:?}, y {:?}..={:?})",
                self.width,
                self.height,
                self.world_width_mm,
                self.world_depth_mm,
                self.grid_origin_mm,
                self.min_height_mm,
                self.max_height_mm,
                other.width,
                other.height,
                other.world_width_mm,
                other.world_depth_mm,
                other.grid_origin_mm,
                other.min_height_mm,
                other.max_height_mm,
            )));
        }
        Ok(())
    }

    #[inline]
    pub(crate) fn sample_x_mm(&self, col: u32) -> i64 {
        axis_sample_mm(
            col,
            self.width,
            i64::from(self.world_width_mm),
            i64::from(self.grid_origin_mm[0]),
        )
    }

    #[inline]
    pub(crate) fn sample_z_mm(&self, row: u32) -> i64 {
        axis_sample_mm(
            row,
            self.height,
            i64::from(self.world_depth_mm),
            i64::from(self.grid_origin_mm[1]),
        )
    }

    /// Cell spacing along X and Z in integer millimeters (at least 1 mm for valid grids).
    #[inline]
    pub(crate) fn spacing_mm(&self) -> (i128, i128) {
        let dx = if self.width >= 2 {
            i128::from(self.world_width_mm.max(1)) / i128::from(self.width - 1)
        } else {
            1000
        };
        let dz = if self.height >= 2 {
            i128::from(self.world_depth_mm.max(1)) / i128::from(self.height - 1)
        } else {
            1000
        };
        (dx.max(1), dz.max(1))
    }

    /// Exact sample-index rectangle covering `[min_x_mm, max_x_mm] × [min_z_mm, max_z_mm]`.
    pub(crate) fn rect_for_world_box_mm(&self, min_mm: [i64; 2], max_mm: [i64; 2]) -> DirtyRect {
        let empty = DirtyRect {
            col_start: 0,
            col_end: 0,
            row_start: 0,
            row_end: 0,
        };
        if self.width < 2
            || self.height < 2
            || self.world_width_mm <= 0
            || self.world_depth_mm <= 0
            || min_mm[0] > max_mm[0]
            || min_mm[1] > max_mm[1]
        {
            return empty;
        }
        let cols = axis_span(
            min_mm[0],
            max_mm[0],
            self.width,
            i64::from(self.world_width_mm),
            i64::from(self.grid_origin_mm[0]),
        );
        let rows = axis_span(
            min_mm[1],
            max_mm[1],
            self.height,
            i64::from(self.world_depth_mm),
            i64::from(self.grid_origin_mm[1]),
        );
        match (cols, rows) {
            (Some((col_start, col_end)), Some((row_start, row_end))) => DirtyRect {
                col_start,
                col_end,
                row_start,
                row_end,
            },
            _ => empty,
        }
    }

    fn mix_into(&self, mut h: u64) -> u64 {
        h = fnv1a_u64(h, u64::from(self.width));
        h = fnv1a_u64(h, u64::from(self.height));
        h = fnv1a_u64(h, self.world_width_mm as i64 as u64);
        h = fnv1a_u64(h, self.world_depth_mm as i64 as u64);
        h = fnv1a_u64(h, self.grid_origin_mm[0] as i64 as u64);
        h = fnv1a_u64(h, self.grid_origin_mm[1] as i64 as u64);
        h = fnv1a_u64(h, self.min_height_mm as i64 as u64);
        fnv1a_u64(h, self.max_height_mm as i64 as u64)
    }
}

/// Serializable half-open sample rectangle stored in journal entries.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedDirtyRect {
    /// First affected sample column.
    pub col_start: u32,
    /// One past the last affected sample column.
    pub col_end: u32,
    /// First affected sample row.
    pub row_start: u32,
    /// One past the last affected sample row.
    pub row_end: u32,
}

impl From<DirtyRect> for SavedDirtyRect {
    fn from(r: DirtyRect) -> Self {
        Self {
            col_start: r.col_start,
            col_end: r.col_end,
            row_start: r.row_start,
            row_end: r.row_end,
        }
    }
}

impl From<SavedDirtyRect> for DirtyRect {
    fn from(r: SavedDirtyRect) -> Self {
        Self {
            col_start: r.col_start,
            col_end: r.col_end,
            row_start: r.row_start,
            row_end: r.row_end,
        }
    }
}

/// One committed transaction recorded in the deterministic edit journal.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct JournalEntry {
    /// 1-based monotonically increasing commit sequence number.
    pub seq: u64,
    /// Region that bounded this transaction.
    pub region: DeformRegionMm,
    /// Canonical integer-millimeter edits executed in submission order.
    pub ops: Vec<DeformOpMm>,
    /// Union sample rectangle modified by this commit.
    pub dirty_rect: SavedDirtyRect,
    /// Number of samples whose heights were written by this commit.
    pub samples_changed: u32,
    /// Number of sample updates clamped by [`CaveBoundary`].
    pub cave_clamped_samples: u32,
    /// Net volume removed and added by this commit.
    pub volume: VolumeAccounting,
    /// Canonical height-state digest after this commit.
    pub post_digest: u64,
}

/// Result returned by [`TerrainDeformation::commit`].
#[derive(Clone, Debug, PartialEq)]
pub struct DeformCommit {
    /// Transaction identifier that was committed.
    pub tx_id: DeformTxId,
    /// Assigned 1-based journal sequence number.
    pub seq: u64,
    /// Union sample rectangle modified by this commit.
    pub dirty_rect: DirtyRect,
    /// Number of samples written.
    pub samples_changed: u32,
    /// Number of sample updates clamped by [`CaveBoundary`].
    pub cave_clamped_samples: u32,
    /// World-space `[min_x, min_y, min_z]` of the modified surface (pre- and post-commit).
    pub world_min: [f32; 3],
    /// World-space `[max_x, max_y, max_z]` of the modified surface (pre- and post-commit).
    pub world_max: [f32; 3],
    /// Removed and added volume in cubic meters and exact cubic millimeters.
    pub volume: VolumeAccounting,
    /// Canonical state digest after this commit.
    pub digest: u64,
}

/// Result returned by [`TerrainDeformation::restore`].
#[derive(Clone, Debug, PartialEq)]
pub struct DeformRestore {
    /// Target journal sequence restored to (`0` = unedited base terrain).
    pub point: u64,
    /// Number of journal commits rolled back.
    pub entries_rolled_back: u64,
    /// Union sample rectangle touched by the rollback.
    pub dirty_rect: DirtyRect,
    /// Number of samples restored.
    pub samples_changed: u32,
    /// World-space `[min_x, min_y, min_z]` of the restored surface.
    pub world_min: [f32; 3],
    /// World-space `[max_x, max_y, max_z]` of the restored surface.
    pub world_max: [f32; 3],
    /// Cumulative volume remaining after rollback.
    pub remaining_volume: VolumeAccounting,
    /// Canonical state digest after rollback.
    pub digest: u64,
}

/// Result returned when applying a saved journal or compacted snapshot onto a terrain (late-join
/// restore).
#[derive(Clone, Debug, PartialEq)]
pub struct DeformApplyReport {
    /// Journal sequence reached after applying the journal or snapshot.
    pub seq: u64,
    /// Number of journal entries replayed (or `0` when loaded from a compacted snapshot).
    pub entries_replayed: usize,
    /// Number of samples written into the terrain map.
    pub samples_written: usize,
    /// Union dirty rectangle across all written samples.
    pub dirty_rect: DirtyRect,
    /// World-space minimum corner of the updated region.
    pub world_min: [f32; 3],
    /// World-space maximum corner of the updated region.
    pub world_max: [f32; 3],
    /// Cumulative volume accounting of the restored state.
    pub total_volume: VolumeAccounting,
    /// Canonical state digest after apply.
    pub digest: u64,
}

/// Serializable full edit journal (`RGTD` v1) for save/restore and late-join replay.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DeformJournal {
    /// Format version ([`DEFORM_FORMAT_VERSION`]).
    pub version: u32,
    /// Map grid descriptor verified before replay.
    pub target: DeformTargetMeta,
    /// Ordered list of committed transactions (`seq = 1..=N`).
    pub entries: Vec<JournalEntry>,
    /// Expected canonical state digest after replaying all entries.
    pub digest: u64,
}

impl DeformJournal {
    /// Encodes the journal into a versioned `RGTD` binary blob with trailing 64-bit FNV-1a checksum.
    ///
    /// # Errors
    ///
    /// Returns [`DeformTxError::BlobDecode`] if serialization fails or exceeds
    /// [`MAX_DEFORM_BLOB_BYTES`].
    pub fn to_bytes(&self) -> Result<Vec<u8>, DeformTxError> {
        encode_checked_blob(DEFORM_JOURNAL_MAGIC, self.version, self)
    }

    /// Decodes and validates a versioned `RGTD` binary blob.
    ///
    /// # Errors
    ///
    /// Returns [`DeformTxError::BlobVersion`] for an unsupported version or
    /// [`DeformTxError::BlobDecode`] for corrupt, truncated, or oversized input, and for an entry
    /// a submitted transaction could not have produced: more than [`MAX_OPS_PER_TRANSACTION`]
    /// ops, or an op or region outside the ranges [`TerrainDeformation::submit`] accepts.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, DeformTxError> {
        let journal: Self = decode_checked_blob(DEFORM_JOURNAL_MAGIC, bytes)?;
        journal.validate_entries()?;
        Ok(journal)
    }

    /// Checks every entry against the limits of a submitted transaction.
    fn validate_entries(&self) -> Result<(), DeformTxError> {
        if self.entries.len() > MAX_JOURNAL_ENTRIES {
            return Err(DeformTxError::JournalFull);
        }
        for (index, entry) in self.entries.iter().enumerate() {
            let bad = |what: &str| {
                Err(DeformTxError::BlobDecode(format!(
                    "journal entry {index}: {what}"
                )))
            };
            if entry.ops.len() > MAX_OPS_PER_TRANSACTION {
                return bad(&format!(
                    "{} ops, over the {MAX_OPS_PER_TRANSACTION} op limit",
                    entry.ops.len()
                ));
            }
            if !entry.region.is_valid() {
                return bad("the region is empty or inverted");
            }
            if let Some(op) = entry.ops.iter().position(|op| !op.is_valid()) {
                return bad(&format!("op {op} is out of range"));
            }
        }
        Ok(())
    }
}

/// Serializable compacted height-override snapshot (`RGTS` v1) for fast late-join sync.
///
/// Contains only the final net `(sample_index, height_mm)` overrides in ascending index order so
/// a late-joining client arrives at bit-identical heights without replaying thousands of edits.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DeformSnapshot {
    /// Format version ([`DEFORM_FORMAT_VERSION`]).
    pub version: u32,
    /// Map grid descriptor verified before apply.
    pub target: DeformTargetMeta,
    /// Journal sequence number this snapshot represents.
    pub seq: u64,
    /// Sorted `(row * width + col, height_mm)` overrides.
    pub overrides_mm: Vec<(u32, i32)>,
    /// Cumulative volume accounting at `seq`.
    pub total_volume: VolumeAccounting,
    /// Canonical state digest matching [`TerrainDeformation::state_digest`].
    pub digest: u64,
}

impl DeformSnapshot {
    /// Encodes the snapshot into a versioned `RGTS` binary blob with trailing 64-bit FNV-1a checksum.
    ///
    /// # Errors
    ///
    /// Returns [`DeformTxError::BlobDecode`] if serialization fails or exceeds
    /// [`MAX_DEFORM_BLOB_BYTES`].
    pub fn to_bytes(&self) -> Result<Vec<u8>, DeformTxError> {
        encode_checked_blob(DEFORM_SNAPSHOT_MAGIC, self.version, self)
    }

    /// Decodes and validates a versioned `RGTS` binary blob.
    ///
    /// # Errors
    ///
    /// Returns [`DeformTxError::BlobVersion`] for an unsupported version or
    /// [`DeformTxError::BlobDecode`] for corrupt, truncated, or oversized input.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, DeformTxError> {
        let snap: Self = decode_checked_blob(DEFORM_SNAPSHOT_MAGIC, bytes)?;
        let total = u64::from(snap.target.width) * u64::from(snap.target.height);
        let mut prev: Option<u32> = None;
        for &(idx, _) in &snap.overrides_mm {
            if u64::from(idx) >= total {
                return Err(DeformTxError::BlobDecode(format!(
                    "snapshot override index {idx} exceeds sample count {total}"
                )));
            }
            if let Some(p) = prev
                && idx <= p
            {
                return Err(DeformTxError::BlobDecode(
                    "snapshot overrides are not strictly sorted by sample index".into(),
                ));
            }
            prev = Some(idx);
        }
        Ok(snap)
    }
}

/// Active un-committed transaction state.
#[derive(Clone, Debug)]
struct OpenTx {
    id: DeformTxId,
    region: DeformRegionMm,
    ops: Vec<DeformOpMm>,
}

/// Per-commit undo record stored in memory to power O(dirty) [`TerrainDeformation::restore`].
#[derive(Clone, Debug)]
struct UndoRecord {
    /// `(sample_index, prev_override_mm, prev_f32_bits)` for every sample written by the commit.
    samples: Vec<(u32, Option<i32>, u32)>,
    /// Cumulative volume before the commit.
    prev_total_volume: VolumeAccounting,
}

/// The [`TerrainDeformation`] fields that describe the applied edits, kept while a load runs.
struct DeformHistory {
    target: Option<DeformTargetMeta>,
    baseline_seq: u64,
    current_seq: u64,
    journal: Vec<JournalEntry>,
    undo: Vec<UndoRecord>,
    overrides_mm: BTreeMap<u32, i32>,
    zobrist: u64,
    last_commit_volume: Option<VolumeAccounting>,
    total_volume: VolumeAccounting,
    generation: u64,
    last_edit_bounds: Option<([f32; 3], [f32; 3])>,
    last_slump: Option<SandSlumpStats>,
    last_slump_solver: SandSlumpSolverKind,
    last_slump_gpu_ms: Option<f64>,
    slump_count: u64,
    last_op_dirty: Vec<Option<DirtyRect>>,
    last_imprint_deltas: Vec<(u32, i32)>,
}

/// Transactional runtime terrain deformation controller and deterministic edit journal
/// (ADR-16495).
///
/// Installed as an ECS resource by [`crate::TerrainPlugin`] and also usable standalone against
/// any [`Terrain`] or [`TerrainMap`].
#[derive(Resource, Clone, Debug, Default)]
pub struct TerrainDeformation {
    target: Option<DeformTargetMeta>,
    cave_boundary: Option<CaveBoundary>,
    next_tx_id: u64,
    open: Option<OpenTx>,
    /// Sequence number of the baseline (`0` for a fresh terrain, or `snapshot.seq` when loaded
    /// from a compacted snapshot).
    baseline_seq: u64,
    /// Current journal sequence number (`baseline_seq + journal.len() as u64`).
    current_seq: u64,
    journal: Vec<JournalEntry>,
    undo: Vec<UndoRecord>,
    /// Sparse map of `(row * width + col) -> committed height_mm`.
    overrides_mm: BTreeMap<u32, i32>,
    /// Incremental Zobrist XOR accumulator over `overrides_mm` (`O(1)` per sample edit).
    zobrist: u64,
    /// Last committed transaction's volume report.
    last_commit_volume: Option<VolumeAccounting>,
    /// Cumulative volume across all active commits.
    total_volume: VolumeAccounting,
    /// Monotonic generation bumped on every commit, restore, or late-join apply.
    generation: u64,
    /// World AABB of the last edit that wrote samples. `None` until then, and after a reset.
    last_edit_bounds: Option<([f32; 3], [f32; 3])>,
    /// Bounding rectangle of the samples each operation of the last commit changed, in
    /// operation order (`None` for an operation that changed nothing).
    last_op_dirty: Vec<Option<DirtyRect>>,
    /// `(sample index, height change in millimeters)` for every sample the imprint operations
    /// of the last commit changed.
    last_imprint_deltas: Vec<(u32, i32)>,
    /// Automatic slump after dig and crater commits. Disabled until a host enables it.
    slump: SandSlumpSettings,
    /// Optional per-cell moisture. Ignored when its dimensions differ from the bound grid.
    wetness: Option<SandWetnessMask>,
    /// Per-material repose angle table (defaults to global [`SandSlumpSettings`]).
    materials: SandMaterialTable,
    /// Optional per-cell material slot grid. Ignored when its dimensions differ from the terrain.
    material_map: Option<SandMaterialMap>,
    /// Stats from the most recent sand slump applied by this controller.
    last_slump: Option<SandSlumpStats>,
    /// Solver backend used by the most recent sand slump on this controller.
    last_slump_solver: SandSlumpSolverKind,
    /// Last GPU compute pass duration in milliseconds from a synchronous slump commit, if any.
    last_slump_gpu_ms: Option<f64>,
    /// Monotonic counter incremented each time a sand slump runs on this controller.
    slump_count: u64,
}

/// Optional terrain layer/GPU context passed into sand slump commits.
#[derive(Clone, Copy, Default)]
struct SlumpContext<'a> {
    layers: Option<&'a TerrainLayers>,
    paint: Option<&'a LayerWeightMap>,
    gpu: Option<&'a GpuSandSlumpHandle>,
}

/// Mutable outputs of one sand-slump apply, kept together so the apply function stays under
/// the argument limit.
struct SandSlumpWrite<'a> {
    map: &'a mut TerrainMap,
    pre_tx: &'a mut BTreeMap<u32, (i32, Option<i32>, u32)>,
    dirty: &'a mut Option<crate::deform::DirtyRect>,
    cave_clamped_samples: &'a mut u32,
    ctx: SlumpContext<'a>,
}

impl TerrainDeformation {
    /// Creates an empty deformation controller with no open transaction or journal entries.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Attaches a [`CaveBoundary`] that clamps subsequent commits against cave roofs and
    /// entrance clearances.
    #[must_use]
    pub fn with_cave_boundary(mut self, boundary: CaveBoundary) -> Self {
        self.cave_boundary = Some(boundary);
        self
    }

    /// Replaces or clears the attached [`CaveBoundary`].
    pub fn set_cave_boundary(&mut self, boundary: Option<CaveBoundary>) {
        self.cave_boundary = boundary;
    }

    /// Currently attached [`CaveBoundary`], if any.
    #[must_use]
    pub fn cave_boundary(&self) -> Option<&CaveBoundary> {
        self.cave_boundary.as_ref()
    }

    /// Sand slump settings. The default leaves automatic slump off.
    #[must_use]
    pub fn slump_settings(&self) -> SandSlumpSettings {
        self.slump
    }

    /// Replaces the sand slump settings after validating tangents, moisture, rate, and iterations.
    ///
    /// # Errors
    ///
    /// Returns [`DeformTxError::BadRepose`], [`DeformTxError::BadMoisture`], [`DeformTxError::BadRate`],
    /// or [`DeformTxError::BadSlumpIterations`].
    pub fn set_slump_settings(&mut self, settings: SandSlumpSettings) -> Result<(), DeformTxError> {
        sand_law_from_settings(&settings).map_err(map_sand_error)?;
        rate_to_q16(settings.rate).map_err(map_sand_error)?;
        if settings.iterations == 0 || settings.iterations > MAX_SLUMP_ITERATIONS {
            return Err(DeformTxError::BadSlumpIterations(settings.iterations));
        }
        self.slump = settings;
        Ok(())
    }

    /// Installed wetness mask, if any.
    #[must_use]
    pub fn wetness_mask(&self) -> Option<&SandWetnessMask> {
        self.wetness.as_ref()
    }

    /// Replaces or clears the wetness mask. A mask that does not match the terrain grid is stored
    /// and ignored while slumping; the uniform moisture on the slump operation is used instead.
    pub fn set_wetness_mask(&mut self, mask: Option<SandWetnessMask>) {
        self.wetness = mask;
    }

    /// Stats from the most recent sand slump, if one has run on this controller.
    #[must_use]
    pub fn last_slump(&self) -> Option<SandSlumpStats> {
        self.last_slump
    }

    /// Bounding rectangle of the samples each operation of the most recent commit or replayed
    /// entry changed, in operation order. `None` marks an operation that changed no sample.
    #[must_use]
    pub fn last_op_dirty(&self) -> &[Option<DirtyRect>] {
        &self.last_op_dirty
    }

    /// `(sample index, height change in millimeters)` for each sample the imprint operations of
    /// the most recent commit or replayed entry changed, in write order.
    #[must_use]
    pub fn last_imprint_deltas(&self) -> &[(u32, i32)] {
        &self.last_imprint_deltas
    }

    /// Canonical integer-millimeter height of sample `idx` (the override, or the map height).
    #[must_use]
    pub fn sample_mm(&self, map: &TerrainMap, idx: u32) -> i32 {
        self.current_mm(map, idx)
    }

    /// Per-material repose angle table used during slump operations.
    #[must_use]
    pub fn material_table(&self) -> &SandMaterialTable {
        &self.materials
    }

    /// Replaces the per-material repose angle table.
    pub fn set_material_table(&mut self, table: SandMaterialTable) {
        self.materials = table;
    }

    /// Optional per-cell material slot grid.
    #[must_use]
    pub fn material_map(&self) -> Option<&SandMaterialMap> {
        self.material_map.as_ref()
    }

    /// Replaces or clears the per-cell material slot grid.
    pub fn set_material_map(&mut self, map: Option<SandMaterialMap>) {
        self.material_map = map;
    }

    /// Solver backend used by the most recent sand slump on this controller.
    #[must_use]
    pub const fn last_slump_solver(&self) -> SandSlumpSolverKind {
        self.last_slump_solver
    }

    /// GPU pass time in milliseconds recorded by the most recent GPU slump on this controller.
    #[must_use]
    pub const fn last_slump_gpu_ms(&self) -> Option<f64> {
        self.last_slump_gpu_ms
    }

    /// Opens a new atomic deformation transaction clipped to `region`.
    ///
    /// # Errors
    ///
    /// Returns [`DeformTxError::TransactionOpen`] if a transaction is already open, or
    /// [`DeformTxError::BadRegion`] if `region` contains non-finite or inverted bounds.
    pub fn begin(&mut self, region: DeformRegion) -> Result<DeformTxId, DeformTxError> {
        if let Some(open) = &self.open {
            return Err(DeformTxError::TransactionOpen(open.id.0));
        }
        let region_mm = canonicalize_region(region)?;
        self.next_tx_id = self.next_tx_id.wrapping_add(1).max(1);
        let id = DeformTxId(self.next_tx_id);
        self.open = Some(OpenTx {
            id,
            region: region_mm,
            ops: Vec::new(),
        });
        Ok(id)
    }

    /// Queues one validated [`DeformOp`] into the open transaction `tx`. Does not mutate any
    /// terrain height until [`Self::commit`]. Returns the total number of queued ops in `tx`.
    ///
    /// # Errors
    ///
    /// Returns [`DeformTxError::NoOpenTransaction`], [`DeformTxError::TransactionMismatch`],
    /// [`DeformTxError::TooManyOps`], or a parameter validation error.
    pub fn submit(&mut self, tx: DeformTxId, op: DeformOp) -> Result<usize, DeformTxError> {
        let Some(open) = self.open.as_mut() else {
            return Err(DeformTxError::NoOpenTransaction);
        };
        if open.id != tx {
            return Err(DeformTxError::TransactionMismatch {
                expected: open.id.0,
                got: tx.0,
            });
        }
        if open.ops.len() >= MAX_OPS_PER_TRANSACTION {
            return Err(DeformTxError::TooManyOps);
        }
        let op_mm = canonicalize_op(op)?;
        open.ops.push(op_mm);
        Ok(open.ops.len())
    }

    /// Queues an operation that is already in its integer form, as the journal stores it. The
    /// caller keeps every value inside the ranges [`Self::submit`] enforces.
    pub(crate) fn submit_canonical(
        &mut self,
        tx: DeformTxId,
        op: DeformOpMm,
    ) -> Result<usize, DeformTxError> {
        let Some(open) = self.open.as_mut() else {
            return Err(DeformTxError::NoOpenTransaction);
        };
        if open.id != tx {
            return Err(DeformTxError::TransactionMismatch {
                expected: open.id.0,
                got: tx.0,
            });
        }
        if open.ops.len() >= MAX_OPS_PER_TRANSACTION {
            return Err(DeformTxError::TooManyOps);
        }
        open.ops.push(op);
        Ok(open.ops.len())
    }

    /// Discards the open transaction `tx` without modifying terrain heights or the journal.
    ///
    /// # Errors
    ///
    /// Returns [`DeformTxError::NoOpenTransaction`] or [`DeformTxError::TransactionMismatch`].
    pub fn abort(&mut self, tx: DeformTxId) -> Result<(), DeformTxError> {
        let Some(open) = &self.open else {
            return Err(DeformTxError::NoOpenTransaction);
        };
        if open.id != tx {
            return Err(DeformTxError::TransactionMismatch {
                expected: open.id.0,
                got: tx.0,
            });
        }
        self.open = None;
        Ok(())
    }

    /// Atomically applies all ops queued in `tx` onto `terrain`, refreshes `terrain.minmax`, and
    /// forwards the dirty rectangle to any linked [`TerrainHeightPatches`] draw handle.
    ///
    /// Callers inside an ECS world should also emit [`TerrainHeightsChanged`] (or use
    /// [`commit_terrain_deformation`]) so physics colliders, navigation tiles, and scatter
    /// instances update on the same frame.
    ///
    /// # Errors
    ///
    /// Returns [`DeformTxError::NoOpenTransaction`], [`DeformTxError::TransactionMismatch`],
    /// [`DeformTxError::JournalFull`], or [`DeformTxError::MapMismatch`].
    #[tracing::instrument(skip_all, target = "regia_terrain")]
    pub fn commit(
        &mut self,
        tx: DeformTxId,
        terrain: &mut Terrain,
        patches: Option<&TerrainHeightPatches>,
    ) -> Result<DeformCommit, DeformTxError> {
        self.commit_with_context(tx, terrain, None, patches, None)
    }

    pub(crate) fn commit_with_context(
        &mut self,
        tx: DeformTxId,
        terrain: &mut Terrain,
        paint: Option<&LayerWeightMap>,
        patches: Option<&TerrainHeightPatches>,
        gpu: Option<&GpuSandSlumpHandle>,
    ) -> Result<DeformCommit, DeformTxError> {
        let report = self.commit_map_with_context(tx, &mut terrain.map, Some(&terrain.layers), paint, gpu)?;
        if !report.dirty_rect.is_empty() {
            terrain.minmax.update_region(&terrain.map, &report.dirty_rect);
            if let Some(patches) = patches
                && patches.draw_is_linked()
            {
                patches.send_to_draw(&terrain.map, report.dirty_rect);
            }
        }
        Ok(report)
    }

    /// Atomically applies all ops queued in `tx` directly onto `map` (headless/standalone path).
    ///
    /// # Errors
    ///
    /// See [`Self::commit`].
    #[tracing::instrument(skip_all, target = "regia_terrain")]
    pub fn commit_map(
        &mut self,
        tx: DeformTxId,
        map: &mut TerrainMap,
    ) -> Result<DeformCommit, DeformTxError> {
        self.commit_map_with_context(tx, map, None, None, None)
    }

    /// [`Self::commit_map`] with the terrain layers and paint a slump reads materials from.
    pub(crate) fn commit_map_with_layers(
        &mut self,
        tx: DeformTxId,
        map: &mut TerrainMap,
        layers: Option<(&TerrainLayers, Option<&LayerWeightMap>)>,
    ) -> Result<DeformCommit, DeformTxError> {
        let (layers, paint) = match layers {
            Some((layers, paint)) => (Some(layers), paint),
            None => (None, None),
        };
        self.commit_map_with_context(tx, map, layers, paint, None)
    }

    fn commit_map_with_context(
        &mut self,
        tx: DeformTxId,
        map: &mut TerrainMap,
        layers: Option<&TerrainLayers>,
        paint: Option<&LayerWeightMap>,
        gpu: Option<&GpuSandSlumpHandle>,
    ) -> Result<DeformCommit, DeformTxError> {
        let Some(open) = &self.open else {
            return Err(DeformTxError::NoOpenTransaction);
        };
        if open.id != tx {
            return Err(DeformTxError::TransactionMismatch {
                expected: open.id.0,
                got: tx.0,
            });
        }
        if self.journal.len() >= MAX_JOURNAL_ENTRIES {
            return Err(DeformTxError::JournalFull);
        }
        let target = self.bind_or_check_target(map)?;
        let mut open = self.open.take().ok_or(DeformTxError::NoOpenTransaction)?;
        let (cell_x, cell_z) = target.spacing_mm();
        let cell_mm = i32::try_from(cell_x.min(cell_z).max(1)).unwrap_or(i32::MAX);
        self.append_auto_slump(&mut open.ops, cell_mm);
        let (entry, commit) = self.apply_ops_with_context(
            open.id,
            open.region,
            open.ops,
            target,
            map,
            true,
            SlumpContext { layers, paint, gpu },
        );
        self.journal.push(entry);
        Ok(commit)
    }

    /// Rolls the terrain back to journal sequence `point` (`0` is the unedited base terrain),
    /// refreshes `terrain.minmax`, and forwards the dirty rectangle to any linked
    /// [`TerrainHeightPatches`] draw handle.
    ///
    /// # Errors
    ///
    /// Returns [`DeformTxError::TransactionOpen`], [`DeformTxError::InvalidRestorePoint`],
    /// [`DeformTxError::RestoreBeforeBaseline`], or [`DeformTxError::MapMismatch`].
    #[tracing::instrument(skip_all, target = "regia_terrain")]
    pub fn restore(
        &mut self,
        point: u64,
        terrain: &mut Terrain,
        patches: Option<&TerrainHeightPatches>,
    ) -> Result<DeformRestore, DeformTxError> {
        let report = self.restore_map(point, &mut terrain.map)?;
        if !report.dirty_rect.is_empty() {
            terrain.minmax.update_region(&terrain.map, &report.dirty_rect);
            if let Some(patches) = patches
                && patches.draw_is_linked()
            {
                patches.send_to_draw(&terrain.map, report.dirty_rect);
            }
        }
        Ok(report)
    }

    /// Rolls `map` back to journal sequence `point` without ECS wrappers.
    ///
    /// # Errors
    ///
    /// See [`Self::restore`].
    #[tracing::instrument(skip_all, target = "regia_terrain")]
    pub fn restore_map(&mut self, point: u64, map: &mut TerrainMap) -> Result<DeformRestore, DeformTxError> {
        if let Some(open) = &self.open {
            return Err(DeformTxError::TransactionOpen(open.id.0));
        }
        if point > self.current_seq {
            return Err(DeformTxError::InvalidRestorePoint {
                requested: point,
                current: self.current_seq,
            });
        }
        if point < self.baseline_seq {
            return Err(DeformTxError::RestoreBeforeBaseline {
                requested: point,
                baseline: self.baseline_seq,
            });
        }
        let target = self.bind_or_check_target(map)?;
        let to_roll_back = (self.current_seq - point) as usize;
        if to_roll_back == 0 {
            return Ok(DeformRestore {
                point,
                entries_rolled_back: 0,
                dirty_rect: empty_dirty_rect(),
                samples_changed: 0,
                world_min: [0.0; 3],
                world_max: [0.0; 3],
                remaining_volume: self.total_volume,
                digest: self.state_digest(),
            });
        }

        let width = target.width;
        let mut dirty: Option<DirtyRect> = None;
        let mut lo_y = f32::INFINITY;
        let mut hi_y = f32::NEG_INFINITY;
        let mut restored_samples = 0u32;

        for _ in 0..to_roll_back {
            let _entry = self.journal.pop();
            if let Some(undo) = self.undo.pop() {
                self.total_volume = undo.prev_total_volume;
                for &(idx, prev_override, prev_bits) in undo.samples.iter().rev() {
                    let old_f32 = map.height_at_index(idx as usize);
                    let new_f32 = f32::from_bits(prev_bits);
                    lo_y = lo_y.min(old_f32).min(new_f32);
                    hi_y = hi_y.max(old_f32).max(new_f32);
                    map.set_height(idx as usize, new_f32);
                    match prev_override {
                        Some(mm) => self.set_override(idx, mm),
                        None => self.remove_override(idx),
                    }
                    let col = idx % width;
                    let row = idx / width;
                    dirty = Some(DirtyRect::include(dirty, col, row));
                    restored_samples = restored_samples.saturating_add(1);
                }
            }
        }
        self.current_seq = point;
        self.last_commit_volume = self.journal.last().map(|e| e.volume);
        self.generation = self.generation.wrapping_add(1);

        let dirty_rect = dirty.unwrap_or_else(empty_dirty_rect);
        let (world_min, world_max) = dirty_world_bounds(map, &dirty_rect, lo_y, hi_y);
        self.note_edit_bounds(&dirty_rect, world_min, world_max);
        Ok(DeformRestore {
            point,
            entries_rolled_back: to_roll_back as u64,
            dirty_rect,
            samples_changed: restored_samples,
            world_min,
            world_max,
            remaining_volume: self.total_volume,
            digest: self.state_digest(),
        })
    }

    /// Exports the ordered edit journal for save/restore or late-join replay.
    #[must_use]
    pub fn export_journal(&self, map: &TerrainMap) -> DeformJournal {
        let target = self.target.unwrap_or_else(|| DeformTargetMeta::of(map));
        DeformJournal {
            version: DEFORM_FORMAT_VERSION,
            target,
            entries: self.journal.clone(),
            digest: self.state_digest(),
        }
    }

    /// Exports a compacted height-override snapshot for fast late-join synchronization.
    #[must_use]
    pub fn export_snapshot(&self, map: &TerrainMap) -> DeformSnapshot {
        let target = self.target.unwrap_or_else(|| DeformTargetMeta::of(map));
        let overrides_mm: Vec<(u32, i32)> = self.overrides_mm.iter().map(|(&k, &v)| (k, v)).collect();
        DeformSnapshot {
            version: DEFORM_FORMAT_VERSION,
            target,
            seq: self.current_seq,
            overrides_mm,
            total_volume: self.total_volume,
            digest: self.state_digest(),
        }
    }

    /// Replays a saved [`DeformJournal`] onto a base `terrain` (for save/load or late-join
    /// clients), leaving bit-identical heights, journal history, and undo records.
    ///
    /// # Errors
    ///
    /// Returns [`DeformTxError::TransactionOpen`], [`DeformTxError::BlobVersion`],
    /// [`DeformTxError::MapMismatch`], [`DeformTxError::JournalFull`] past
    /// [`MAX_JOURNAL_ENTRIES`], or [`DeformTxError::BlobDecode`] for an entry
    /// [`DeformJournal::from_bytes`] refuses or when the replayed digest disagrees with
    /// `journal.digest`. On an error the terrain and this controller's history are unchanged.
    #[tracing::instrument(skip_all, target = "regia_terrain")]
    pub fn apply_journal(
        &mut self,
        journal: &DeformJournal,
        terrain: &mut Terrain,
        patches: Option<&TerrainHeightPatches>,
    ) -> Result<DeformApplyReport, DeformTxError> {
        let report = self.apply_journal_map(journal, &mut terrain.map)?;
        if !report.dirty_rect.is_empty() {
            terrain.minmax.update_region(&terrain.map, &report.dirty_rect);
            if let Some(patches) = patches
                && patches.draw_is_linked()
            {
                patches.send_to_draw(&terrain.map, report.dirty_rect);
            }
        }
        Ok(report)
    }

    /// Replays a saved [`DeformJournal`] directly onto a base `map`.
    ///
    /// # Errors
    ///
    /// See [`Self::apply_journal`].
    #[tracing::instrument(skip_all, target = "regia_terrain")]
    pub fn apply_journal_map(
        &mut self,
        journal: &DeformJournal,
        map: &mut TerrainMap,
    ) -> Result<DeformApplyReport, DeformTxError> {
        if let Some(open) = &self.open {
            return Err(DeformTxError::TransactionOpen(open.id.0));
        }
        if journal.version != DEFORM_FORMAT_VERSION {
            return Err(DeformTxError::BlobVersion {
                found: journal.version,
                expected: DEFORM_FORMAT_VERSION,
            });
        }
        journal.target.check_matches(map)?;
        journal.validate_entries()?;

        // Reset to clean state on this base map while preserving the cave boundary.
        let prior = self.take_history();
        self.reset_state_for_target(journal.target);

        let mut union_dirty: Option<DirtyRect> = None;
        let mut lo_y = f32::INFINITY;
        let mut hi_y = f32::NEG_INFINITY;
        let mut samples_written = 0usize;

        for entry in &journal.entries {
            let (applied_entry, commit) = self.apply_ops_internal(
                DeformTxId(entry.seq),
                entry.region,
                entry.ops.clone(),
                journal.target,
                map,
                true,
            );
            if !commit.dirty_rect.is_empty() {
                union_dirty = Some(match union_dirty {
                    None => commit.dirty_rect,
                    Some(prev) => union_rect(prev, commit.dirty_rect),
                });
                lo_y = lo_y.min(commit.world_min[1]);
                hi_y = hi_y.max(commit.world_max[1]);
                samples_written += commit.samples_changed as usize;
            }
            self.journal.push(applied_entry);
        }

        let digest = self.state_digest();
        if digest != journal.digest {
            for undo in self.undo.iter().rev() {
                for &(idx, _, prev_bits) in undo.samples.iter().rev() {
                    map.set_height(idx as usize, f32::from_bits(prev_bits));
                }
            }
            self.put_history(prior);
            return Err(DeformTxError::BlobDecode(format!(
                "journal replay digest {digest:#018x} does not match expected {:#018x} (base map or cave boundary differs)",
                journal.digest
            )));
        }

        let dirty_rect = union_dirty.unwrap_or_else(empty_dirty_rect);
        let (world_min, world_max) = dirty_world_bounds(map, &dirty_rect, lo_y, hi_y);
        self.note_edit_bounds(&dirty_rect, world_min, world_max);
        Ok(DeformApplyReport {
            seq: self.current_seq,
            entries_replayed: self.journal.len(),
            samples_written,
            dirty_rect,
            world_min,
            world_max,
            total_volume: self.total_volume,
            digest,
        })
    }

    /// Applies a compacted [`DeformSnapshot`] onto a base `terrain` (fast late-join path).
    ///
    /// # Errors
    ///
    /// Returns [`DeformTxError::TransactionOpen`], [`DeformTxError::BlobVersion`],
    /// [`DeformTxError::MapMismatch`], or [`DeformTxError::BlobDecode`] when the overrides are out
    /// of bounds or not strictly sorted, or on digest mismatch. On an error the terrain and this
    /// controller's history are unchanged.
    #[tracing::instrument(skip_all, target = "regia_terrain")]
    pub fn apply_snapshot(
        &mut self,
        snapshot: &DeformSnapshot,
        terrain: &mut Terrain,
        patches: Option<&TerrainHeightPatches>,
    ) -> Result<DeformApplyReport, DeformTxError> {
        let report = self.apply_snapshot_map(snapshot, &mut terrain.map)?;
        if !report.dirty_rect.is_empty() {
            terrain.minmax.update_region(&terrain.map, &report.dirty_rect);
            if let Some(patches) = patches
                && patches.draw_is_linked()
            {
                patches.send_to_draw(&terrain.map, report.dirty_rect);
            }
        }
        Ok(report)
    }

    /// Applies a compacted [`DeformSnapshot`] directly onto a base `map`.
    ///
    /// # Errors
    ///
    /// See [`Self::apply_snapshot`].
    #[tracing::instrument(skip_all, target = "regia_terrain")]
    pub fn apply_snapshot_map(
        &mut self,
        snapshot: &DeformSnapshot,
        map: &mut TerrainMap,
    ) -> Result<DeformApplyReport, DeformTxError> {
        if let Some(open) = &self.open {
            return Err(DeformTxError::TransactionOpen(open.id.0));
        }
        if snapshot.version != DEFORM_FORMAT_VERSION {
            return Err(DeformTxError::BlobVersion {
                found: snapshot.version,
                expected: DEFORM_FORMAT_VERSION,
            });
        }
        snapshot.target.check_matches(map)?;
        let total_samples = u64::from(snapshot.target.width) * u64::from(snapshot.target.height);
        let mut zobrist = 0u64;
        let mut prev: Option<u32> = None;
        for &(idx, mm) in &snapshot.overrides_mm {
            if u64::from(idx) >= total_samples {
                return Err(DeformTxError::BlobDecode(format!(
                    "snapshot override index {idx} out of bounds for {total_samples} samples"
                )));
            }
            if prev.is_some_and(|p| idx <= p) {
                return Err(DeformTxError::BlobDecode(
                    "snapshot overrides are not strictly sorted by sample index".into(),
                ));
            }
            prev = Some(idx);
            zobrist ^= zobrist_term(idx, mm);
        }
        let digest = fnv1a_u64(snapshot.target.mix_into(FNV1A_OFFSET), zobrist);
        if digest != snapshot.digest {
            return Err(DeformTxError::BlobDecode(format!(
                "snapshot digest {digest:#018x} does not match expected {:#018x}",
                snapshot.digest
            )));
        }

        self.reset_state_for_target(snapshot.target);
        self.baseline_seq = snapshot.seq;
        self.current_seq = snapshot.seq;
        self.total_volume = snapshot.total_volume;
        self.last_commit_volume = (snapshot.seq > 0).then_some(snapshot.total_volume);

        let width = snapshot.target.width;
        let mut dirty: Option<DirtyRect> = None;
        let mut lo_y = f32::INFINITY;
        let mut hi_y = f32::NEG_INFINITY;

        for &(idx, mm) in &snapshot.overrides_mm {
            let old_h = map.height_at_index(idx as usize);
            let new_h = mm_to_m(0, mm);
            lo_y = lo_y.min(old_h).min(new_h);
            hi_y = hi_y.max(old_h).max(new_h);
            map.set_height(idx as usize, new_h);
            self.set_override(idx, mm);
            dirty = Some(DirtyRect::include(dirty, idx % width, idx / width));
        }

        debug_assert_eq!(digest, self.state_digest());
        self.generation = self.generation.wrapping_add(1);

        let dirty_rect = dirty.unwrap_or_else(empty_dirty_rect);
        let (world_min, world_max) = dirty_world_bounds(map, &dirty_rect, lo_y, hi_y);
        self.note_edit_bounds(&dirty_rect, world_min, world_max);
        Ok(DeformApplyReport {
            seq: self.current_seq,
            entries_replayed: 0,
            samples_written: snapshot.overrides_mm.len(),
            dirty_rect,
            world_min,
            world_max,
            total_volume: self.total_volume,
            digest,
        })
    }

    /// Reads the current canonical integer-millimeter heights over `rect` in row-major order
    /// (`row * width + col`), ready to hand directly to
    /// `regia_phys_core::geom::HeightField::patch_heights_mm`.
    #[must_use]
    pub fn heights_mm_rect(&self, map: &TerrainMap, rect: &DirtyRect) -> Vec<i32> {
        if rect.is_empty() {
            return Vec::new();
        }
        let map_w = map.width() as usize;
        let cols = (rect.col_end - rect.col_start) as usize;
        let rows = (rect.row_end - rect.row_start) as usize;
        let mut out = Vec::with_capacity(cols * rows);
        for row in rect.row_start..rect.row_end {
            for col in rect.col_start..rect.col_end {
                let idx = (row as usize * map_w + col as usize) as u32;
                let mm = self
                    .overrides_mm
                    .get(&idx)
                    .copied()
                    .unwrap_or_else(|| m_to_mm(map.height_at_index(idx as usize)));
                out.push(mm);
            }
        }
        out
    }

    /// Number of committed entries in the active journal.
    #[must_use]
    pub fn journal_len(&self) -> usize {
        self.journal.len()
    }

    /// Current journal sequence number (`0` before any commit).
    #[must_use]
    pub fn journal_seq(&self) -> u64 {
        self.current_seq
    }

    /// Baseline sequence number (`0` unless restored from a compacted snapshot).
    #[must_use]
    pub fn baseline_seq(&self) -> u64 {
        self.baseline_seq
    }

    /// Ordered slice of committed journal entries.
    #[must_use]
    pub fn journal(&self) -> &[JournalEntry] {
        &self.journal
    }

    /// Currently open transaction id, if any.
    #[must_use]
    pub fn open_tx(&self) -> Option<DeformTxId> {
        self.open.as_ref().map(|o| o.id)
    }

    /// Number of operations queued in the currently open transaction (`0` if none is open).
    #[must_use]
    pub fn queued_ops(&self) -> usize {
        self.open.as_ref().map_or(0, |o| o.ops.len())
    }

    /// Number of distinct samples currently holding committed millimeter overrides.
    #[must_use]
    pub fn override_count(&self) -> usize {
        self.overrides_mm.len()
    }

    /// Volume report of the most recent commit, if any.
    #[must_use]
    pub fn last_commit_volume(&self) -> Option<VolumeAccounting> {
        self.last_commit_volume
    }

    /// Cumulative volume removed and added across all active commits.
    #[must_use]
    pub fn total_volume(&self) -> VolumeAccounting {
        self.total_volume
    }

    /// Monotonic generation bumped on every commit, restore, or late-join apply.
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// World AABB of the last commit, restore, or snapshot apply that wrote samples.
    #[must_use]
    pub fn last_edit_bounds(&self) -> Option<([f32; 3], [f32; 3])> {
        self.last_edit_bounds
    }

    /// Whether `strip` (`[min_x, min_z, max_x, max_z]`) meets [`Self::last_edit_bounds`].
    #[must_use]
    pub fn edit_intersects_swash(&self, strip: [f32; 4]) -> bool {
        match self.last_edit_bounds {
            Some((min, max)) => crate::water_body::swash_strip_overlaps(strip, min, max),
            None => false,
        }
    }

    /// Bed heights of `map` stamped with this controller's [`Self::generation`].
    #[must_use]
    pub fn bed_source<'a>(&'a self, map: &'a TerrainMap) -> crate::water_body::DeformedBed<'a> {
        crate::water_body::DeformedBed::new(map, self.generation)
    }

    fn note_edit_bounds(&mut self, rect: &DirtyRect, world_min: [f32; 3], world_max: [f32; 3]) {
        self.last_edit_bounds = if rect.is_empty() {
            None
        } else {
            Some((world_min, world_max))
        };
    }

    /// Canonical 64-bit state digest covering the bound map descriptor and every committed height
    /// override. Independent of edit order or history compaction (`O(1)`).
    #[must_use]
    pub fn state_digest(&self) -> u64 {
        let mut h = FNV1A_OFFSET;
        if let Some(target) = self.target {
            h = target.mix_into(h);
        }
        fnv1a_u64(h, self.zobrist)
    }

    fn bind_or_check_target(&mut self, map: &TerrainMap) -> Result<DeformTargetMeta, DeformTxError> {
        let meta = DeformTargetMeta::of(map);
        if let Some(existing) = self.target {
            existing.check_matches(map)?;
            Ok(existing)
        } else {
            self.target = Some(meta);
            Ok(meta)
        }
    }

    /// Takes the fields a load replaces, for [`Self::put_history`] when the load is refused.
    fn take_history(&mut self) -> DeformHistory {
        DeformHistory {
            target: self.target,
            baseline_seq: self.baseline_seq,
            current_seq: self.current_seq,
            journal: std::mem::take(&mut self.journal),
            undo: std::mem::take(&mut self.undo),
            overrides_mm: std::mem::take(&mut self.overrides_mm),
            zobrist: self.zobrist,
            last_commit_volume: self.last_commit_volume,
            total_volume: self.total_volume,
            generation: self.generation,
            last_edit_bounds: self.last_edit_bounds,
            last_slump: self.last_slump,
            last_slump_solver: self.last_slump_solver,
            last_slump_gpu_ms: self.last_slump_gpu_ms,
            slump_count: self.slump_count,
            last_op_dirty: std::mem::take(&mut self.last_op_dirty),
            last_imprint_deltas: std::mem::take(&mut self.last_imprint_deltas),
        }
    }

    fn put_history(&mut self, history: DeformHistory) {
        self.target = history.target;
        self.baseline_seq = history.baseline_seq;
        self.current_seq = history.current_seq;
        self.journal = history.journal;
        self.undo = history.undo;
        self.overrides_mm = history.overrides_mm;
        self.zobrist = history.zobrist;
        self.last_commit_volume = history.last_commit_volume;
        self.total_volume = history.total_volume;
        self.generation = history.generation;
        self.last_edit_bounds = history.last_edit_bounds;
        self.last_slump = history.last_slump;
        self.last_slump_solver = history.last_slump_solver;
        self.last_slump_gpu_ms = history.last_slump_gpu_ms;
        self.slump_count = history.slump_count;
        self.last_op_dirty = history.last_op_dirty;
        self.last_imprint_deltas = history.last_imprint_deltas;
    }

    fn reset_state_for_target(&mut self, target: DeformTargetMeta) {
        self.target = Some(target);
        self.baseline_seq = 0;
        self.current_seq = 0;
        self.journal.clear();
        self.undo.clear();
        self.overrides_mm.clear();
        self.zobrist = 0;
        self.last_commit_volume = None;
        self.total_volume = VolumeAccounting::default();
        self.last_edit_bounds = None;
    }

    #[inline]
    fn set_override(&mut self, idx: u32, new_mm: i32) {
        if let Some(old_mm) = self.overrides_mm.insert(idx, new_mm) {
            self.zobrist ^= zobrist_term(idx, old_mm);
        }
        self.zobrist ^= zobrist_term(idx, new_mm);
    }

    #[inline]
    fn remove_override(&mut self, idx: u32) {
        if let Some(old_mm) = self.overrides_mm.remove(&idx) {
            self.zobrist ^= zobrist_term(idx, old_mm);
        }
    }

    #[inline]
    fn current_mm(&self, map: &TerrainMap, idx: u32) -> i32 {
        self.overrides_mm
            .get(&idx)
            .copied()
            .unwrap_or_else(|| m_to_mm(map.height_at_index(idx as usize)))
    }

    /// Appends one slump covering every dig and crater when automatic slump is enabled.
    ///
    /// A transaction that already contains a slump, or that is already at the op cap, is left
    /// unchanged. Invalid stored settings skip the append rather than failing the dig.
    fn append_auto_slump(&self, ops: &mut Vec<DeformOpMm>, cell_mm: i32) {
        if !self.slump.enabled || ops.len() >= MAX_OPS_PER_TRANSACTION {
            return;
        }
        if ops.iter().any(|op| matches!(op, DeformOpMm::SandSlump { .. })) {
            return;
        }
        let Ok(law) = sand_law_from_settings(&self.slump) else {
            return;
        };
        let Ok(rate_q16) = rate_to_q16(self.slump.rate) else {
            return;
        };
        let Ok(moisture_milli) = moisture_to_milli(self.slump.moisture) else {
            return;
        };
        if self.slump.iterations == 0 || self.slump.iterations > MAX_SLUMP_ITERATIONS {
            return;
        }
        let mut circles = Vec::new();
        for op in ops.iter() {
            match *op {
                DeformOpMm::Dig {
                    center_mm,
                    radius_mm,
                    depth_mm,
                    ..
                }
                | DeformOpMm::Crater {
                    center_mm,
                    radius_mm,
                    depth_mm,
                    ..
                } => {
                    let cover = expanded_radius_mm(radius_mm, depth_mm, cell_mm, law);
                    circles.push((center_mm, cover));
                }
                _ => {}
            }
        }
        let Some((center_mm, radius_mm)) = bounding_cover(&circles) else {
            return;
        };
        ops.push(DeformOpMm::SandSlump {
            center_mm,
            radius_mm,
            dry_q16: law.dry_q16,
            wet_q16: law.wet_q16,
            soaked_q16: law.soaked_q16,
            moisture_milli,
            wet_at_milli: law.wet_at_milli,
            soaked_at_milli: law.soaked_at_milli,
            iterations: self.slump.iterations,
            rate_q16,
        });
    }

    /// Relaxes live samples inside the slump disc and writes them through the same undo path as
    /// the other ops. The outer halo is read for the cross-slope and is not live.
    fn apply_sand_slump(
        &mut self,
        op: DeformOpMm,
        target: &DeformTargetMeta,
        region: DeformRegionMm,
        rect: crate::deform::DirtyRect,
        write: &mut SandSlumpWrite<'_>,
    ) {
        let map = &mut *write.map;
        let pre_tx = &mut *write.pre_tx;
        let dirty = &mut *write.dirty;
        let cave_clamped_samples = &mut *write.cave_clamped_samples;
        let DeformOpMm::SandSlump {
            dry_q16,
            wet_q16,
            soaked_q16,
            moisture_milli,
            wet_at_milli,
            soaked_at_milli,
            iterations,
            rate_q16,
            ..
        } = op
        else {
            return;
        };
        if rect.is_empty() {
            self.last_slump = Some(SandSlumpStats::default());
            return;
        }
        let span = tracing::debug_span!(target: "regia_terrain", "terrain.sand_slump", iterations);
        let _entered = span.enter();
        let (center_mm, radius_mm) = op.center_and_radius_mm();
        let width = target.width;
        let height = target.height;
        let pad_c0 = rect.col_start.saturating_sub(1);
        let pad_c1 = (rect.col_end + 1).min(width);
        let pad_r0 = rect.row_start.saturating_sub(1);
        let pad_r1 = (rect.row_end + 1).min(height);
        let pad_w = pad_c1 - pad_c0;
        let pad_h = pad_r1 - pad_r0;
        let pad_n = (pad_w as usize).saturating_mul(pad_h as usize);
        let mut buf = vec![0i32; pad_n];
        let mut live = vec![0u8; pad_n];
        let r2 = i128::from(radius_mm) * i128::from(radius_mm);
        for row in pad_r0..pad_r1 {
            for col in pad_c0..pad_c1 {
                let local = ((row - pad_r0) * pad_w + (col - pad_c0)) as usize;
                let idx = row * width + col;
                buf[local] = self.current_mm(map, idx);
                if col < rect.col_start || col >= rect.col_end || row < rect.row_start || row >= rect.row_end
                {
                    continue;
                }
                let x_mm = target.sample_x_mm(col);
                let z_mm = target.sample_z_mm(row);
                if !region.contains(x_mm, z_mm) {
                    continue;
                }
                let dx = i128::from(x_mm) - i128::from(center_mm[0]);
                let dz = i128::from(z_mm) - i128::from(center_mm[1]);
                if dx * dx + dz * dz < r2 {
                    live[local] = 1;
                }
            }
        }
        let moisture = self
            .wetness
            .as_ref()
            .filter(|mask| mask.matches_grid(width, height))
            .map(|mask| {
                let mut samples = Vec::with_capacity(pad_n);
                for row in pad_r0..pad_r1 {
                    for col in pad_c0..pad_c1 {
                        samples.push(mask.moisture_milli[(row * width + col) as usize]);
                    }
                }
                samples
            });
        let original = buf.clone();
        let (sx, sz) = target.spacing_mm();
        let spacing_x = i32::try_from(sx.max(1)).unwrap_or(i32::MAX);
        let spacing_z = i32::try_from(sz.max(1)).unwrap_or(i32::MAX);
        let global_law = SandLawQ {
            dry_q16,
            wet_q16,
            soaked_q16,
            wet_at_milli,
            soaked_at_milli,
        };
        let laws = self.materials.resolve_laws(global_law, write.ctx.layers);
        let pad_rect = crate::deform::DirtyRect {
            col_start: pad_c0,
            col_end: pad_c1,
            row_start: pad_r0,
            row_end: pad_r1,
        };
        let material_ids = if let Some(mat_map) = self
            .material_map
            .as_ref()
            .filter(|m| m.matches_grid(width, height))
        {
            let mut ids = Vec::with_capacity(pad_n);
            for row in pad_r0..pad_r1 {
                for col in pad_c0..pad_c1 {
                    ids.push(mat_map.material_ids[(row * width + col) as usize]);
                }
            }
            ids
        } else if !self.materials.is_default()
            && let Some(layers) = write.ctx.layers
        {
            sample_terrain_material_ids(map, layers, write.ctx.paint, pad_rect)
        } else {
            Vec::new()
        };

        let (solver, used_solver, gpu_ms) = if let Some(gpu_handle) = write.ctx.gpu {
            let mut runner = gpu_handle.lock();
            match runner.relax(
                SandRelaxRequest {
                    heights: &mut buf,
                    width: pad_w,
                    height: pad_h,
                    live: &live,
                    moisture_milli: moisture.as_deref().unwrap_or(&[]),
                    uniform_moisture_milli: moisture_milli,
                    spacing_x_mm: spacing_x,
                    spacing_z_mm: spacing_z,
                    law: global_law,
                    rate_q16,
                    iterations,
                    min_mm: target.min_height_mm,
                    max_mm: target.max_height_mm,
                },
                &material_ids,
                &laws,
            ) {
                Ok(out) => (out.stats, SandSlumpSolverKind::Gpu, out.gpu_time_ms),
                Err(err) => {
                    tracing::warn!(
                        target: "regia_terrain",
                        "GPU sand slump commit pass failed ({err}); falling back to CPU"
                    );
                    let stats = relax_height_grid_materials(
                        SandRelaxRequest {
                            heights: &mut buf,
                            width: pad_w,
                            height: pad_h,
                            live: &live,
                            moisture_milli: moisture.as_deref().unwrap_or(&[]),
                            uniform_moisture_milli: moisture_milli,
                            spacing_x_mm: spacing_x,
                            spacing_z_mm: spacing_z,
                            law: global_law,
                            rate_q16,
                            iterations,
                            min_mm: target.min_height_mm,
                            max_mm: target.max_height_mm,
                        },
                        &material_ids,
                        &laws,
                    );
                    (stats, SandSlumpSolverKind::Cpu, None)
                }
            }
        } else {
            let stats = relax_height_grid_materials(
                SandRelaxRequest {
                    heights: &mut buf,
                    width: pad_w,
                    height: pad_h,
                    live: &live,
                    moisture_milli: moisture.as_deref().unwrap_or(&[]),
                    uniform_moisture_milli: moisture_milli,
                    spacing_x_mm: spacing_x,
                    spacing_z_mm: spacing_z,
                    law: global_law,
                    rate_q16,
                    iterations,
                    min_mm: target.min_height_mm,
                    max_mm: target.max_height_mm,
                },
                &material_ids,
                &laws,
            );
            (stats, SandSlumpSolverKind::Cpu, None)
        };
        self.last_slump_solver = used_solver;
        self.last_slump_gpu_ms = gpu_ms;
        for row in rect.row_start..rect.row_end {
            let z_mm = target.sample_z_mm(row);
            for col in rect.col_start..rect.col_end {
                let local = ((row - pad_r0) * pad_w + (col - pad_c0)) as usize;
                if live[local] == 0 {
                    continue;
                }
                let x_mm = target.sample_x_mm(col);
                let idx = row * width + col;
                let cur_mm = self.current_mm(map, idx);
                let raw_next = buf[local];
                let (clamped_mm, was_clamped) = match &self.cave_boundary {
                    Some(cb) => cb.clamp_sample_mm(x_mm, z_mm, cur_mm, raw_next),
                    None => (raw_next, false),
                };
                if was_clamped {
                    *cave_clamped_samples = cave_clamped_samples.saturating_add(1);
                }
                buf[local] = clamped_mm;
                if clamped_mm != cur_mm {
                    pre_tx.entry(idx).or_insert_with(|| {
                        (
                            cur_mm,
                            self.overrides_mm.get(&idx).copied(),
                            map.height_at_index(idx as usize).to_bits(),
                        )
                    });
                    self.set_override(idx, clamped_mm);
                    map.set_height(idx as usize, mm_to_m(0, clamped_mm));
                    *dirty = Some(crate::deform::DirtyRect::include(*dirty, col, row));
                }
            }
        }
        let before = original.iter().fold(0i64, |acc, h| acc + i64::from(*h));
        let after = buf.iter().fold(0i64, |acc, h| acc + i64::from(*h));
        let mut samples_moved = 0u32;
        for (now, was) in buf.iter().zip(original.iter()) {
            if now != was {
                samples_moved = samples_moved.saturating_add(1);
            }
        }
        self.last_slump = Some(SandSlumpStats {
            samples_moved,
            mass_error_mm: after - before,
            max_axis_drop_mm: crate::sand_slump::max_live_axis_drop(&buf, pad_w, pad_h, &live),
            iterations_run: solver.iterations_run,
        });
        self.slump_count = self.slump_count.saturating_add(1);
    }

    fn apply_ops_internal(
        &mut self,
        tx_id: DeformTxId,
        region: DeformRegionMm,
        ops: Vec<DeformOpMm>,
        target: DeformTargetMeta,
        map: &mut TerrainMap,
        record_undo: bool,
    ) -> (JournalEntry, DeformCommit) {
        self.apply_ops_with_context(
            tx_id,
            region,
            ops,
            target,
            map,
            record_undo,
            SlumpContext::default(),
        )
    }

    #[allow(clippy::too_many_arguments)] // `apply_ops_internal`'s inputs plus the slump context.
    fn apply_ops_with_context(
        &mut self,
        tx_id: DeformTxId,
        region: DeformRegionMm,
        ops: Vec<DeformOpMm>,
        target: DeformTargetMeta,
        map: &mut TerrainMap,
        record_undo: bool,
        ctx: SlumpContext<'_>,
    ) -> (JournalEntry, DeformCommit) {
        let width = target.width;
        let height = target.height;
        // Track pre-commit state for every sample modified in this transaction:
        // idx -> (pre_commit_mm, prev_override_mm, prev_f32_bits).
        let mut pre_tx: BTreeMap<u32, (i32, Option<i32>, u32)> = BTreeMap::new();
        let mut cave_clamped_samples = 0u32;
        let mut dirty: Option<DirtyRect> = None;

        let region_rect = region
            .world_bounds_mm()
            .map(|(lo, hi)| target.rect_for_world_box_mm(lo, hi));

        self.last_op_dirty.clear();
        self.last_imprint_deltas.clear();
        // Samples changed by the operations already applied; `dirty` holds only the current one
        // while it runs, so each operation's own rectangle can be recorded.
        let mut dirty_before: Option<DirtyRect> = None;

        for &op in &ops {
            if let Some(done) = dirty.take() {
                dirty_before = Some(extend_rect(dirty_before, done));
            }
            self.last_op_dirty.push(None);
            let (center_mm, radius_mm) = op.center_and_radius_mm();
            let op_lo = [
                i64::from(center_mm[0]) - i64::from(radius_mm),
                i64::from(center_mm[1]) - i64::from(radius_mm),
            ];
            let op_hi = [
                i64::from(center_mm[0]) + i64::from(radius_mm),
                i64::from(center_mm[1]) + i64::from(radius_mm),
            ];
            let mut rect = target.rect_for_world_box_mm(op_lo, op_hi);
            if let Some(rr) = region_rect {
                rect = intersect_rect(rect, rr);
            }
            if rect.is_empty() {
                continue;
            }

            let cx = i64::from(center_mm[0]);
            let cz = i64::from(center_mm[1]);
            let r2 = i128::from(radius_mm) * i128::from(radius_mm);

            match op {
                DeformOpMm::Smooth {
                    strength_q16,
                    iterations,
                    falloff,
                    ..
                } => {
                    // Pad snapshot by 1 sample on each side for the 3x3 binomial Jacobi kernel.
                    let pad_c0 = rect.col_start.saturating_sub(1);
                    let pad_c1 = (rect.col_end + 1).min(width);
                    let pad_r0 = rect.row_start.saturating_sub(1);
                    let pad_r1 = (rect.row_end + 1).min(height);
                    let pad_w = (pad_c1 - pad_c0) as usize;
                    let pad_h = (pad_r1 - pad_r0) as usize;
                    let mut buf = vec![0i32; pad_w * pad_h];
                    let mut next_buf = vec![0i32; pad_w * pad_h];
                    for r in pad_r0..pad_r1 {
                        for c in pad_c0..pad_c1 {
                            let idx = r * width + c;
                            buf[(r - pad_r0) as usize * pad_w + (c - pad_c0) as usize] =
                                self.current_mm(map, idx);
                        }
                    }
                    for _ in 0..iterations {
                        next_buf.copy_from_slice(&buf);
                        for row in rect.row_start..rect.row_end {
                            let z_mm = target.sample_z_mm(row);
                            let dz = i128::from(z_mm) - i128::from(cz);
                            let dz2 = dz * dz;
                            for col in rect.col_start..rect.col_end {
                                let x_mm = target.sample_x_mm(col);
                                if !region.contains(x_mm, z_mm) {
                                    continue;
                                }
                                let dx = i128::from(x_mm) - i128::from(cx);
                                let d2 = dx * dx + dz2;
                                if d2 >= r2 {
                                    continue;
                                }
                                let w = eval_falloff_q16(falloff, d2, r2);
                                if w == 0 {
                                    continue;
                                }
                                let eff_w = (w * u64::from(strength_q16)) >> 16;
                                if eff_w == 0 {
                                    continue;
                                }
                                let lc = (col - pad_c0) as usize;
                                let lr = (row - pad_r0) as usize;
                                let at = |c_i: usize, r_i: usize| -> i64 {
                                    let cc = c_i.min(pad_w - 1);
                                    let rr = r_i.min(pad_h - 1);
                                    i64::from(buf[rr * pad_w + cc])
                                };
                                let cm = lc.saturating_sub(1);
                                let cp = (lc + 1).min(pad_w - 1);
                                let rm = lr.saturating_sub(1);
                                let rp = (lr + 1).min(pad_h - 1);
                                let weighted = at(cm, rm)
                                    + 2 * at(lc, rm)
                                    + at(cp, rm)
                                    + 2 * at(cm, lr)
                                    + 4 * at(lc, lr)
                                    + 2 * at(cp, lr)
                                    + at(cm, rp)
                                    + 2 * at(lc, rp)
                                    + at(cp, rp);
                                let avg = (weighted + 8).div_euclid(16);
                                let cur = buf[lr * pad_w + lc];
                                let delta = ((i128::from(avg - i64::from(cur)) * i128::from(eff_w))
                                    / i128::from(WEIGHT_ONE))
                                    as i64;
                                let raw_next = (i64::from(cur) + delta)
                                    .clamp(i64::from(target.min_height_mm), i64::from(target.max_height_mm))
                                    as i32;
                                let (clamped_mm, was_clamped) = match &self.cave_boundary {
                                    Some(cb) => cb.clamp_sample_mm(x_mm, z_mm, cur, raw_next),
                                    None => (raw_next, false),
                                };
                                if was_clamped {
                                    cave_clamped_samples = cave_clamped_samples.saturating_add(1);
                                }
                                next_buf[lr * pad_w + lc] = clamped_mm;
                            }
                        }
                        std::mem::swap(&mut buf, &mut next_buf);
                    }
                    // Commit smoothed buffer back to overrides and map.
                    for row in rect.row_start..rect.row_end {
                        let z_mm = target.sample_z_mm(row);
                        let dz = i128::from(z_mm) - i128::from(cz);
                        let dz2 = dz * dz;
                        for col in rect.col_start..rect.col_end {
                            let x_mm = target.sample_x_mm(col);
                            if !region.contains(x_mm, z_mm) {
                                continue;
                            }
                            let dx = i128::from(x_mm) - i128::from(cx);
                            if dx * dx + dz2 >= r2 {
                                continue;
                            }
                            let idx = row * width + col;
                            let new_mm = buf[(row - pad_r0) as usize * pad_w + (col - pad_c0) as usize];
                            let cur_mm = self.current_mm(map, idx);
                            if new_mm != cur_mm {
                                pre_tx.entry(idx).or_insert_with(|| {
                                    (
                                        cur_mm,
                                        self.overrides_mm.get(&idx).copied(),
                                        map.height_at_index(idx as usize).to_bits(),
                                    )
                                });
                                self.set_override(idx, new_mm);
                                map.set_height(idx as usize, mm_to_m(0, new_mm));
                                dirty = Some(DirtyRect::include(dirty, col, row));
                            }
                        }
                    }
                }
                DeformOpMm::Dig {
                    depth_mm, falloff, ..
                }
                | DeformOpMm::Add {
                    height_mm: depth_mm,
                    falloff,
                    ..
                } => {
                    let is_dig = matches!(op, DeformOpMm::Dig { .. });
                    for row in rect.row_start..rect.row_end {
                        let z_mm = target.sample_z_mm(row);
                        let dz = i128::from(z_mm) - i128::from(cz);
                        let dz2 = dz * dz;
                        for col in rect.col_start..rect.col_end {
                            let x_mm = target.sample_x_mm(col);
                            if !region.contains(x_mm, z_mm) {
                                continue;
                            }
                            let dx = i128::from(x_mm) - i128::from(cx);
                            let d2 = dx * dx + dz2;
                            if d2 >= r2 {
                                continue;
                            }
                            let w = eval_falloff_q16(falloff, d2, r2);
                            if w == 0 {
                                continue;
                            }
                            let mag = ((i128::from(depth_mm) * i128::from(w)) >> 16) as i64;
                            let delta = if is_dig { -mag } else { mag };
                            let idx = row * width + col;
                            let cur_mm = self.current_mm(map, idx);
                            let raw_next = (i64::from(cur_mm) + delta)
                                .clamp(i64::from(target.min_height_mm), i64::from(target.max_height_mm))
                                as i32;
                            let (clamped_mm, was_clamped) = match &self.cave_boundary {
                                Some(cb) => cb.clamp_sample_mm(x_mm, z_mm, cur_mm, raw_next),
                                None => (raw_next, false),
                            };
                            if was_clamped {
                                cave_clamped_samples = cave_clamped_samples.saturating_add(1);
                            }
                            if clamped_mm != cur_mm {
                                pre_tx.entry(idx).or_insert_with(|| {
                                    (
                                        cur_mm,
                                        self.overrides_mm.get(&idx).copied(),
                                        map.height_at_index(idx as usize).to_bits(),
                                    )
                                });
                                self.set_override(idx, clamped_mm);
                                map.set_height(idx as usize, mm_to_m(0, clamped_mm));
                                dirty = Some(DirtyRect::include(dirty, col, row));
                            }
                        }
                    }
                }
                DeformOpMm::SetHeight {
                    target_height_mm,
                    strength_q16,
                    falloff,
                    ..
                } => {
                    for row in rect.row_start..rect.row_end {
                        let z_mm = target.sample_z_mm(row);
                        let dz = i128::from(z_mm) - i128::from(cz);
                        let dz2 = dz * dz;
                        for col in rect.col_start..rect.col_end {
                            let x_mm = target.sample_x_mm(col);
                            if !region.contains(x_mm, z_mm) {
                                continue;
                            }
                            let dx = i128::from(x_mm) - i128::from(cx);
                            let d2 = dx * dx + dz2;
                            if d2 >= r2 {
                                continue;
                            }
                            let w = eval_falloff_q16(falloff, d2, r2);
                            let eff_w = (w * u64::from(strength_q16)) >> 16;
                            if eff_w == 0 {
                                continue;
                            }
                            let idx = row * width + col;
                            let cur_mm = self.current_mm(map, idx);
                            let diff = i128::from(target_height_mm) - i128::from(cur_mm);
                            let delta = ((diff * i128::from(eff_w)) / i128::from(WEIGHT_ONE)) as i64;
                            let raw_next = (i64::from(cur_mm) + delta)
                                .clamp(i64::from(target.min_height_mm), i64::from(target.max_height_mm))
                                as i32;
                            let (clamped_mm, was_clamped) = match &self.cave_boundary {
                                Some(cb) => cb.clamp_sample_mm(x_mm, z_mm, cur_mm, raw_next),
                                None => (raw_next, false),
                            };
                            if was_clamped {
                                cave_clamped_samples = cave_clamped_samples.saturating_add(1);
                            }
                            if clamped_mm != cur_mm {
                                pre_tx.entry(idx).or_insert_with(|| {
                                    (
                                        cur_mm,
                                        self.overrides_mm.get(&idx).copied(),
                                        map.height_at_index(idx as usize).to_bits(),
                                    )
                                });
                                self.set_override(idx, clamped_mm);
                                map.set_height(idx as usize, mm_to_m(0, clamped_mm));
                                dirty = Some(DirtyRect::include(dirty, col, row));
                            }
                        }
                    }
                }
                DeformOpMm::Crater {
                    depth_mm,
                    rim_height_mm,
                    falloff,
                    ..
                } => {
                    for row in rect.row_start..rect.row_end {
                        let z_mm = target.sample_z_mm(row);
                        let dz = i128::from(z_mm) - i128::from(cz);
                        let dz2 = dz * dz;
                        for col in rect.col_start..rect.col_end {
                            let x_mm = target.sample_x_mm(col);
                            if !region.contains(x_mm, z_mm) {
                                continue;
                            }
                            let dx = i128::from(x_mm) - i128::from(cx);
                            let d2 = dx * dx + dz2;
                            if d2 >= r2 {
                                continue;
                            }
                            let bowl_w = eval_falloff_q16(falloff, d2, r2);
                            let rim_w = if rim_height_mm > 0 {
                                eval_sin_sq_pi_q16(d2, r2)
                            } else {
                                0
                            };
                            let delta = -(((i128::from(depth_mm) * i128::from(bowl_w)) >> 16) as i64)
                                + (((i128::from(rim_height_mm) * i128::from(rim_w)) >> 16) as i64);
                            let idx = row * width + col;
                            let cur_mm = self.current_mm(map, idx);
                            let raw_next = (i64::from(cur_mm) + delta)
                                .clamp(i64::from(target.min_height_mm), i64::from(target.max_height_mm))
                                as i32;
                            let (clamped_mm, was_clamped) = match &self.cave_boundary {
                                Some(cb) => cb.clamp_sample_mm(x_mm, z_mm, cur_mm, raw_next),
                                None => (raw_next, false),
                            };
                            if was_clamped {
                                cave_clamped_samples = cave_clamped_samples.saturating_add(1);
                            }
                            if clamped_mm != cur_mm {
                                pre_tx.entry(idx).or_insert_with(|| {
                                    (
                                        cur_mm,
                                        self.overrides_mm.get(&idx).copied(),
                                        map.height_at_index(idx as usize).to_bits(),
                                    )
                                });
                                self.set_override(idx, clamped_mm);
                                map.set_height(idx as usize, mm_to_m(0, clamped_mm));
                                dirty = Some(DirtyRect::include(dirty, col, row));
                            }
                        }
                    }
                }
                DeformOpMm::SandSlump { .. } => {
                    self.apply_sand_slump(
                        op,
                        &target,
                        region,
                        rect,
                        &mut SandSlumpWrite {
                            map,
                            pre_tx: &mut pre_tx,
                            dirty: &mut dirty,
                            cave_clamped_samples: &mut cave_clamped_samples,
                            ctx,
                        },
                    );
                }
                DeformOpMm::Imprint {
                    center_mm,
                    half_extents_mm,
                    axis_q14,
                    disc,
                    floor_mm,
                    floor_slope_q16,
                    max_cut_mm,
                    rim_width_mm,
                    rim_share_q16,
                    push_q14,
                } => {
                    let shape = ImprintShapeMm {
                        center_mm,
                        half_extents_mm,
                        axis_q14,
                        disc,
                        floor_mm,
                        floor_slope_q16,
                        max_cut_mm,
                        rim_width_mm,
                        rim_share_q16,
                        push_q14,
                    };
                    let mut cells = Vec::new();
                    for row in rect.row_start..rect.row_end {
                        let z_mm = target.sample_z_mm(row);
                        for col in rect.col_start..rect.col_end {
                            let x_mm = target.sample_x_mm(col);
                            if !region.contains(x_mm, z_mm) {
                                continue;
                            }
                            let idx = row * width + col;
                            cells.push(ImprintCell::new(idx, x_mm, z_mm, self.current_mm(map, idx)));
                        }
                    }
                    let cave = self.cave_boundary.as_ref();
                    let mut clamped_now = 0u32;
                    solve_imprint(&shape, &mut cells, |cell, candidate_mm| {
                        let raw_next = candidate_mm.clamp(target.min_height_mm, target.max_height_mm);
                        match cave {
                            Some(cb) => {
                                let (next, was_clamped) =
                                    cb.clamp_sample_mm(cell.x_mm, cell.z_mm, cell.cur_mm, raw_next);
                                if was_clamped {
                                    clamped_now = clamped_now.saturating_add(1);
                                }
                                next
                            }
                            None => raw_next,
                        }
                    });
                    cave_clamped_samples = cave_clamped_samples.saturating_add(clamped_now);
                    for cell in &cells {
                        if cell.delta_mm == 0 {
                            continue;
                        }
                        let idx = cell.idx;
                        let next_mm = cell.cur_mm + cell.delta_mm;
                        pre_tx.entry(idx).or_insert_with(|| {
                            (
                                cell.cur_mm,
                                self.overrides_mm.get(&idx).copied(),
                                map.height_at_index(idx as usize).to_bits(),
                            )
                        });
                        self.set_override(idx, next_mm);
                        map.set_height(idx as usize, mm_to_m(0, next_mm));
                        dirty = Some(DirtyRect::include(dirty, idx % width, idx / width));
                        self.last_imprint_deltas.push((idx, cell.delta_mm));
                    }
                }
            }
            if let Some(last) = self.last_op_dirty.last_mut() {
                *last = dirty;
            }
        }
        if let Some(done) = dirty.take() {
            dirty_before = Some(extend_rect(dirty_before, done));
        }
        let dirty = dirty_before;

        // Compute exact net volume accounting and vertical bounds over the committed delta.
        let (dx_mm, dz_mm) = target.spacing_mm();
        let mut removed_q: i128 = 0;
        let mut added_q: i128 = 0;
        let mut lo_y = f32::INFINITY;
        let mut hi_y = f32::NEG_INFINITY;
        let mut undo_samples = if record_undo {
            Vec::with_capacity(pre_tx.len())
        } else {
            Vec::new()
        };

        for (&idx, &(pre_mm, prev_override, prev_bits)) in &pre_tx {
            let final_mm = self.overrides_mm.get(&idx).copied().unwrap_or(pre_mm);
            let old_f32 = f32::from_bits(prev_bits);
            let new_f32 = map.height_at_index(idx as usize);
            lo_y = lo_y.min(old_f32).min(new_f32);
            hi_y = hi_y.max(old_f32).max(new_f32);

            let net_mm = i128::from(final_mm) - i128::from(pre_mm);
            if net_mm != 0 {
                let col = idx % width;
                let row = idx / width;
                let wx: i128 = if col == 0 || col + 1 == width { 1 } else { 2 };
                let wz: i128 = if row == 0 || row + 1 == height { 1 } else { 2 };
                let w4 = wx * wz; // 1 (corner), 2 (edge), 4 (interior)
                let cell_vol_q = net_mm.abs() * dx_mm * dz_mm * w4;
                if net_mm < 0 {
                    removed_q += cell_vol_q;
                } else {
                    added_q += cell_vol_q;
                }
            }
            if record_undo {
                undo_samples.push((idx, prev_override, prev_bits));
            }
        }

        let volume = VolumeAccounting::from_quarter_mm3(removed_q, added_q);
        let prev_total = self.total_volume;
        self.total_volume.accumulate(&volume);
        self.last_commit_volume = Some(volume);
        self.current_seq += 1;
        self.generation = self.generation.wrapping_add(1);
        if record_undo {
            self.undo.push(UndoRecord {
                samples: undo_samples,
                prev_total_volume: prev_total,
            });
        }

        let dirty_rect = dirty.unwrap_or_else(empty_dirty_rect);
        let (world_min, world_max) = dirty_world_bounds(map, &dirty_rect, lo_y, hi_y);
        self.note_edit_bounds(&dirty_rect, world_min, world_max);
        let digest = self.state_digest();
        let samples_changed = pre_tx.len() as u32;

        let entry = JournalEntry {
            seq: self.current_seq,
            region,
            ops,
            dirty_rect: dirty_rect.into(),
            samples_changed,
            cave_clamped_samples,
            volume,
            post_digest: digest,
        };
        let commit = DeformCommit {
            tx_id,
            seq: self.current_seq,
            dirty_rect,
            samples_changed,
            cave_clamped_samples,
            world_min,
            world_max,
            volume,
            digest,
        };
        (entry, commit)
    }
}

/// Atomically commits `tx` on the first [`Terrain`] entity in `world`, updating:
/// - `Terrain.map` and `Terrain.minmax`,
/// - `TerrainEdits` (when present),
/// - any linked `TerrainSharedDraw` via `TerrainHeightPatches::send_to_draw`,
/// - and emits [`TerrainHeightsChanged`] so physics colliders, navigation, and scatter update.
///
/// # Errors
///
/// Returns [`DeformTxError`] if the transaction fails or no `Terrain` entity exists.
#[tracing::instrument(skip_all, target = "regia_terrain")]
pub fn commit_terrain_deformation(world: &mut World, tx: DeformTxId) -> Result<DeformCommit, DeformTxError> {
    let entity = first_terrain_entity(world)
        .ok_or_else(|| DeformTxError::MapMismatch("no Terrain entity in world".into()))?;
    let patches = world.get_resource::<TerrainHeightPatches>().cloned();
    let allow_gpu = world
        .get_resource::<SandSlumpRuntime>()
        .is_none_or(|rt| rt.use_gpu() && !rt.deterministic_sim());
    let gpu = allow_gpu
        .then(|| world.get_resource::<GpuSandSlumpHandle>().cloned())
        .flatten();
    let paint = world.get::<TerrainPaint>(entity).map(|p| p.0.clone());
    let mut result = Err(DeformTxError::NoOpenTransaction);
    let mut recorded_slump = None;
    world.resource_scope(|world, mut deform: Mut<TerrainDeformation>| {
        if let Some(settings) = world.get_resource::<SandSlumpSettings>().copied() {
            let _ = deform.set_slump_settings(settings);
        }
        if let Some(mask) = world.get_resource::<SandWetnessMask>().cloned() {
            deform.set_wetness_mask(Some(mask));
        }
        if let Some(materials) = world.get_resource::<SandMaterialTable>().cloned() {
            deform.set_material_table(materials);
        }
        if let Some(mat_map) = world.get_resource::<SandMaterialMap>().cloned() {
            deform.set_material_map(Some(mat_map));
        }
        let prev_slump_count = deform.slump_count;
        if let Some(mut terrain) = world.get_mut::<Terrain>(entity) {
            result =
                deform.commit_with_context(tx, &mut terrain, paint.as_ref(), patches.as_ref(), gpu.as_ref());
        }
        if result.is_ok()
            && deform.slump_count != prev_slump_count
            && let Some(stats) = deform.last_slump()
        {
            recorded_slump = Some((deform.last_slump_solver(), deform.last_slump_gpu_ms(), stats));
        }
    });
    let commit = result?;
    if let Some((solver, gpu_ms, stats)) = recorded_slump
        && let Some(mut runtime) = world.get_resource_mut::<SandSlumpRuntime>()
    {
        runtime.record_external_slump(solver, gpu_ms, stats);
    }
    notify_ecs_after_deform(
        world,
        entity,
        commit.seq,
        commit.dirty_rect,
        commit.world_min,
        commit.world_max,
    );
    Ok(commit)
}

/// Atomically rolls back the first [`Terrain`] entity in `world` to journal sequence `point`,
/// updating `Terrain.map`, `Terrain.minmax`, `TerrainEdits`, any linked draw, and emitting
/// [`TerrainHeightsChanged`].
///
/// # Errors
///
/// Returns [`DeformTxError`] if `point` is invalid, a transaction is open, or no `Terrain` exists.
#[tracing::instrument(skip_all, target = "regia_terrain")]
pub fn restore_terrain_deformation(world: &mut World, point: u64) -> Result<DeformRestore, DeformTxError> {
    let entity = first_terrain_entity(world)
        .ok_or_else(|| DeformTxError::MapMismatch("no Terrain entity in world".into()))?;
    let patches = world.get_resource::<TerrainHeightPatches>().cloned();
    let mut result = Err(DeformTxError::NoOpenTransaction);
    world.resource_scope(|world, mut deform: Mut<TerrainDeformation>| {
        if let Some(mut terrain) = world.get_mut::<Terrain>(entity) {
            result = deform.restore(point, &mut terrain, patches.as_ref());
        }
    });
    let restore = result?;
    notify_ecs_after_deform(
        world,
        entity,
        restore.point,
        restore.dirty_rect,
        restore.world_min,
        restore.world_max,
    );
    Ok(restore)
}

/// Applies a [`DeformJournal`] onto the first [`Terrain`] entity in `world` and notifies all ECS
/// terrain height consumers.
///
/// # Errors
///
/// See [`TerrainDeformation::apply_journal`].
#[tracing::instrument(skip_all, target = "regia_terrain")]
pub fn apply_deformation_journal(
    world: &mut World,
    journal: &DeformJournal,
) -> Result<DeformApplyReport, DeformTxError> {
    let entity = first_terrain_entity(world)
        .ok_or_else(|| DeformTxError::MapMismatch("no Terrain entity in world".into()))?;
    let patches = world.get_resource::<TerrainHeightPatches>().cloned();
    let mut result = Err(DeformTxError::NoOpenTransaction);
    world.resource_scope(|world, mut deform: Mut<TerrainDeformation>| {
        if let Some(mut terrain) = world.get_mut::<Terrain>(entity) {
            result = deform.apply_journal(journal, &mut terrain, patches.as_ref());
        }
    });
    let report = result?;
    notify_ecs_after_deform(
        world,
        entity,
        report.seq,
        report.dirty_rect,
        report.world_min,
        report.world_max,
    );
    Ok(report)
}

/// Applies a compacted [`DeformSnapshot`] onto the first [`Terrain`] entity in `world` and
/// notifies all ECS terrain height consumers.
///
/// # Errors
///
/// See [`TerrainDeformation::apply_snapshot`].
#[tracing::instrument(skip_all, target = "regia_terrain")]
pub fn apply_deformation_snapshot(
    world: &mut World,
    snapshot: &DeformSnapshot,
) -> Result<DeformApplyReport, DeformTxError> {
    let entity = first_terrain_entity(world)
        .ok_or_else(|| DeformTxError::MapMismatch("no Terrain entity in world".into()))?;
    let patches = world.get_resource::<TerrainHeightPatches>().cloned();
    let mut result = Err(DeformTxError::NoOpenTransaction);
    world.resource_scope(|world, mut deform: Mut<TerrainDeformation>| {
        if let Some(mut terrain) = world.get_mut::<Terrain>(entity) {
            result = deform.apply_snapshot(snapshot, &mut terrain, patches.as_ref());
        }
    });
    let report = result?;
    notify_ecs_after_deform(
        world,
        entity,
        report.seq,
        report.dirty_rect,
        report.world_min,
        report.world_max,
    );
    Ok(report)
}

fn first_terrain_entity(world: &mut World) -> Option<Entity> {
    let mut q = world.query_filtered::<Entity, With<Terrain>>();
    q.iter(world).min_by_key(|e| e.to_bits())
}

fn notify_ecs_after_deform(
    world: &mut World,
    entity: Entity,
    patch_id: u64,
    rect: DirtyRect,
    world_min: [f32; 3],
    world_max: [f32; 3],
) {
    if rect.is_empty() {
        return;
    }
    let mut edited = world.query::<(&mut Terrain, &mut TerrainEdits)>();
    if let Ok((mut terrain, mut edits)) = edited.get_mut(world, entity) {
        let terrain = &mut *terrain;
        edits.note(
            &terrain.map,
            &mut terrain.minmax,
            rect,
            &edit_cells_for_rect(&rect),
        );
        edits.take_draw_dirty();
    }
    let generation = world
        .get_resource::<TerrainDeformation>()
        .map_or(patch_id, TerrainDeformation::generation);
    if let Some(mut messages) = world.get_resource_mut::<Messages<TerrainHeightsChanged>>() {
        messages.write(TerrainHeightsChanged {
            entity: Some(entity),
            patch: patch_id,
            rect,
            world_min,
            world_max,
            generation,
        });
    }
    sync_swash_bed_after_deform(world, world_min, world_max);
}

/// Uploads the deformed bed into the swash GPU strip when the edit meets the strip.
///
/// Copies the swash enable flag and bounds before borrowing the terrain, because a resource
/// and a query cannot be held together. `WaterRenderer::sync_swash_bed` is a no-op until the
/// swash pass exists.
pub(crate) fn sync_swash_bed_after_deform(world: &mut World, world_min: [f32; 3], world_max: [f32; 3]) {
    let Some(settings) = world.get_resource::<crate::water_body::SwashSettings>() else {
        return;
    };
    // A strip on a host-supplied bed does not follow the terrain.
    if !settings.enabled || settings.bed != crate::water_body::SwashBed::Terrain {
        return;
    }
    let bounds = settings.config.world_bounds();
    if !crate::water_body::swash_strip_overlaps(bounds, world_min, world_max) {
        return;
    }
    let Some(water) = world.get_resource::<crate::water_body::WaterState>().cloned() else {
        return;
    };
    let revision = world
        .get_resource::<TerrainDeformation>()
        .map_or(0, TerrainDeformation::generation);
    // The first terrain by entity, whatever order the archetypes are in.
    let mut query = world.query::<(Entity, &Terrain)>();
    if let Some((_, terrain)) = query.iter(world).min_by_key(|(entity, _)| entity.to_bits()) {
        water
            .renderer
            .sync_swash_bed(&crate::water_body::DeformedBed::new(&terrain.map, revision));
    }
}

pub(crate) fn edit_cells_for_rect(rect: &DirtyRect) -> std::collections::BTreeSet<crate::brush::TileCoord> {
    let cell = crate::EDIT_CELL_SIZE;
    let mut tiles = std::collections::BTreeSet::new();
    if rect.is_empty() {
        return tiles;
    }
    for ty in rect.row_start / cell..=(rect.row_end - 1) / cell {
        for tx in rect.col_start / cell..=(rect.col_end - 1) / cell {
            tiles.insert((tx, ty));
        }
    }
    tiles
}

// ---------------------------------------------------------------------------
// Validation & canonical integer-mm conversion
// ---------------------------------------------------------------------------

fn canonicalize_region(region: DeformRegion) -> Result<DeformRegionMm, DeformTxError> {
    match region {
        DeformRegion::Full => Ok(DeformRegionMm::Full),
        DeformRegion::WorldBox { min, max } => {
            if !min.iter().chain(&max).all(|v| v.is_finite()) {
                return Err(DeformTxError::BadRegion("box bounds must be finite".into()));
            }
            if min[0] > max[0] || min[1] > max[1] {
                return Err(DeformTxError::BadRegion(format!(
                    "box min {min:?} must be <= max {max:?}"
                )));
            }
            Ok(DeformRegionMm::WorldBox {
                min_mm: [m_to_mm(min[0]), m_to_mm(min[1])],
                max_mm: [m_to_mm(max[0]), m_to_mm(max[1])],
            })
        }
        DeformRegion::Circle { center, radius_m } => {
            if !center[0].is_finite() || !center[1].is_finite() {
                return Err(DeformTxError::BadRegion("circle center must be finite".into()));
            }
            if !radius_m.is_finite() || radius_m <= 0.0 {
                return Err(DeformTxError::BadRegion(format!(
                    "circle radius_m must be finite and > 0, got {radius_m}"
                )));
            }
            let r_mm = m_to_mm(radius_m);
            if r_mm <= 0 {
                return Err(DeformTxError::BadRegion(
                    "circle radius_m must be at least 0.001 m".into(),
                ));
            }
            Ok(DeformRegionMm::Circle {
                center_mm: [m_to_mm(center[0]), m_to_mm(center[1])],
                radius_mm: r_mm,
            })
        }
    }
}

fn check_center_radius(center: [f32; 2], radius_m: f32) -> Result<([i32; 2], i32), DeformTxError> {
    if !center[0].is_finite() || !center[1].is_finite() {
        return Err(DeformTxError::BadCenter(center));
    }
    if !radius_m.is_finite() || radius_m <= 0.0 {
        return Err(DeformTxError::BadRadius(radius_m));
    }
    let r_mm = m_to_mm(radius_m);
    if r_mm <= 0 {
        return Err(DeformTxError::BadRadius(radius_m));
    }
    Ok(([m_to_mm(center[0]), m_to_mm(center[1])], r_mm))
}

fn check_strength_q16(strength: f32) -> Result<u32, DeformTxError> {
    if !strength.is_finite() || !(0.0..=1.0).contains(&strength) {
        return Err(DeformTxError::BadStrength(strength));
    }
    Ok(((f64::from(strength) * WEIGHT_ONE as f64).round_ties_even() as u32).min(WEIGHT_ONE as u32))
}

fn canonicalize_op(op: DeformOp) -> Result<DeformOpMm, DeformTxError> {
    match op {
        DeformOp::Dig {
            center,
            radius_m,
            depth_m,
            falloff,
        } => {
            let (center_mm, radius_mm) = check_center_radius(center, radius_m)?;
            if !depth_m.is_finite() || depth_m < 0.0 {
                return Err(DeformTxError::BadDepth(format!(
                    "depth_m must be finite and >= 0, got {depth_m}"
                )));
            }
            Ok(DeformOpMm::Dig {
                center_mm,
                radius_mm,
                depth_mm: m_to_mm(depth_m),
                falloff,
            })
        }
        DeformOp::Add {
            center,
            radius_m,
            height_m,
            falloff,
        } => {
            let (center_mm, radius_mm) = check_center_radius(center, radius_m)?;
            if !height_m.is_finite() || height_m < 0.0 {
                return Err(DeformTxError::BadDepth(format!(
                    "height_m must be finite and >= 0, got {height_m}"
                )));
            }
            Ok(DeformOpMm::Add {
                center_mm,
                radius_mm,
                height_mm: m_to_mm(height_m),
                falloff,
            })
        }
        DeformOp::SetHeight {
            center,
            radius_m,
            target_height_m,
            strength,
            falloff,
        } => {
            let (center_mm, radius_mm) = check_center_radius(center, radius_m)?;
            if !target_height_m.is_finite() {
                return Err(DeformTxError::BadDepth(format!(
                    "target_height_m must be finite, got {target_height_m}"
                )));
            }
            let strength_q16 = check_strength_q16(strength)?;
            Ok(DeformOpMm::SetHeight {
                center_mm,
                radius_mm,
                target_height_mm: m_to_mm(target_height_m),
                strength_q16,
                falloff,
            })
        }
        DeformOp::Smooth {
            center,
            radius_m,
            strength,
            iterations,
            falloff,
        } => {
            let (center_mm, radius_mm) = check_center_radius(center, radius_m)?;
            let strength_q16 = check_strength_q16(strength)?;
            if iterations == 0 || iterations > MAX_SMOOTH_ITERATIONS {
                return Err(DeformTxError::BadIterations(iterations));
            }
            Ok(DeformOpMm::Smooth {
                center_mm,
                radius_mm,
                strength_q16,
                iterations,
                falloff,
            })
        }
        DeformOp::Crater {
            center,
            radius_m,
            depth_m,
            rim_height_m,
            falloff,
        } => {
            let (center_mm, radius_mm) = check_center_radius(center, radius_m)?;
            if !depth_m.is_finite() || depth_m < 0.0 {
                return Err(DeformTxError::BadDepth(format!(
                    "crater depth_m must be finite and >= 0, got {depth_m}"
                )));
            }
            if !rim_height_m.is_finite() || rim_height_m < 0.0 {
                return Err(DeformTxError::BadDepth(format!(
                    "crater rim_height_m must be finite and >= 0, got {rim_height_m}"
                )));
            }
            Ok(DeformOpMm::Crater {
                center_mm,
                radius_mm,
                depth_mm: m_to_mm(depth_m),
                rim_height_mm: m_to_mm(rim_height_m),
                falloff,
            })
        }
        DeformOp::SandSlump {
            center,
            radius_m,
            dry_repose_tan,
            wet_repose_tan,
            soaked_repose_tan,
            moisture,
            wet_at,
            soaked_at,
            iterations,
            rate,
        } => {
            let (center_mm, radius_mm) = check_center_radius(center, radius_m)?;
            let dry_q16 = tan_to_q16(dry_repose_tan).map_err(map_sand_error)?;
            let wet_q16 = tan_to_q16(wet_repose_tan).map_err(map_sand_error)?;
            let soaked_q16 = tan_to_q16(soaked_repose_tan).map_err(map_sand_error)?;
            let moisture_milli = moisture_to_milli(moisture).map_err(map_sand_error)?;
            let wet_at_milli = moisture_to_milli(wet_at).map_err(map_sand_error)?;
            let soaked_at_milli = moisture_to_milli(soaked_at).map_err(map_sand_error)?;
            if wet_at_milli > soaked_at_milli {
                return Err(DeformTxError::BadMoisture(format!(
                    "wet_at ({wet_at}) must be <= soaked_at ({soaked_at})"
                )));
            }
            let rate_q16 = rate_to_q16(rate).map_err(map_sand_error)?;
            if iterations == 0 || iterations > MAX_SLUMP_ITERATIONS {
                return Err(DeformTxError::BadSlumpIterations(iterations));
            }
            Ok(DeformOpMm::SandSlump {
                center_mm,
                radius_mm,
                dry_q16,
                wet_q16,
                soaked_q16,
                moisture_milli,
                wet_at_milli,
                soaked_at_milli,
                iterations,
                rate_q16,
            })
        }
        DeformOp::Imprint {
            center,
            half_extents,
            axis,
            disc,
            floor_height_m,
            floor_slope,
            max_cut_m,
            rim_width_m,
            rim_share,
            push,
        } => {
            let finite = |v: [f32; 2]| v[0].is_finite() && v[1].is_finite();
            if !finite(center) {
                return Err(DeformTxError::BadCenter(center));
            }
            if !finite(half_extents) || !finite(axis) || !finite(push) {
                return Err(DeformTxError::BadImprint(
                    "half_extents, axis and push must be finite".into(),
                ));
            }
            let hx_mm = m_to_mm(half_extents[0]);
            let hz_mm = if disc { hx_mm } else { m_to_mm(half_extents[1]) };
            if hx_mm <= 0 || hz_mm <= 0 || hx_mm > MAX_IMPRINT_EXTENT_MM || hz_mm > MAX_IMPRINT_EXTENT_MM {
                return Err(DeformTxError::BadImprint(format!(
                    "half_extents must be in 0.001..={} m, got {half_extents:?}",
                    MAX_IMPRINT_EXTENT_MM / 1000
                )));
            }
            if !floor_height_m.is_finite() {
                return Err(DeformTxError::BadImprint(format!(
                    "floor_height_m must be finite, got {floor_height_m}"
                )));
            }
            if !finite(floor_slope) || floor_slope.iter().any(|s| !(-2.0..=2.0).contains(s)) {
                return Err(DeformTxError::BadImprint(format!(
                    "floor_slope must be in -2..=2, got {floor_slope:?}"
                )));
            }
            let slope_q16 = |s: f32| {
                ((f64::from(s) * 65_536.0).round_ties_even() as i32)
                    .clamp(-MAX_IMPRINT_SLOPE_Q16, MAX_IMPRINT_SLOPE_Q16)
            };
            if !max_cut_m.is_finite() || max_cut_m < 0.0 {
                return Err(DeformTxError::BadImprint(format!(
                    "max_cut_m must be finite and >= 0, got {max_cut_m}"
                )));
            }
            let rim_width_mm = if rim_width_m.is_finite() {
                m_to_mm(rim_width_m)
            } else {
                0
            };
            if rim_width_mm <= 0 || rim_width_mm > MAX_IMPRINT_EXTENT_MM {
                return Err(DeformTxError::BadImprint(format!(
                    "rim_width_m must be in 0.001..={} m, got {rim_width_m}",
                    MAX_IMPRINT_EXTENT_MM / 1000
                )));
            }
            if !rim_share.is_finite() || !(0.0..=1.0).contains(&rim_share) {
                return Err(DeformTxError::BadImprint(format!(
                    "rim_share must be in 0..=1, got {rim_share}"
                )));
            }
            Ok(DeformOpMm::Imprint {
                center_mm: [m_to_mm(center[0]), m_to_mm(center[1])],
                half_extents_mm: [hx_mm, hz_mm],
                axis_q14: unit_q14(axis, [IMPRINT_Q14, 0]),
                disc,
                floor_mm: m_to_mm(floor_height_m),
                floor_slope_q16: [slope_q16(floor_slope[0]), slope_q16(floor_slope[1])],
                max_cut_mm: m_to_mm(max_cut_m),
                rim_width_mm,
                rim_share_q16: check_strength_q16(rim_share)?,
                push_q14: push_to_q14(push),
            })
        }
    }
}

fn extend_rect(acc: Option<DirtyRect>, rect: DirtyRect) -> DirtyRect {
    match acc {
        None => rect,
        Some(a) => DirtyRect {
            col_start: a.col_start.min(rect.col_start),
            col_end: a.col_end.max(rect.col_end),
            row_start: a.row_start.min(rect.row_start),
            row_end: a.row_end.max(rect.row_end),
        },
    }
}

fn map_sand_error(err: SandParamError) -> DeformTxError {
    match err {
        SandParamError::Angle(msg) | SandParamError::Material(msg) | SandParamError::Budget(msg) => {
            DeformTxError::BadRepose(msg)
        }
        SandParamError::Moisture(msg) => DeformTxError::BadMoisture(msg),
        SandParamError::Rate(rate) => DeformTxError::BadRate(rate),
        SandParamError::Iterations(n) => DeformTxError::BadSlumpIterations(n),
    }
}

// ---------------------------------------------------------------------------
// Pure-integer deterministic fixed-point math (bit-identical x86-64 / aarch64)
// ---------------------------------------------------------------------------

/// Integer coordinate of sample `i` of `n` along an axis of `extent_mm` centered at `origin_mm`.
#[inline]
fn axis_sample_mm(i: u32, n: u32, extent_mm: i64, origin_mm: i64) -> i64 {
    let cells = i64::from(n.saturating_sub(1).max(1));
    origin_mm - extent_mm.div_euclid(2) + (2 * i64::from(i) * extent_mm + cells).div_euclid(2 * cells)
}

/// Half-open sample index range whose world mm coordinates fall within `[min_mm, max_mm]`, padded
/// by one sample on each side to account for integer rounding, then clamped to `[0, n)`.
fn axis_span(min_mm: i64, max_mm: i64, n: u32, extent_mm: i64, origin_mm: i64) -> Option<(u32, u32)> {
    let cells = i128::from(n.saturating_sub(1));
    let ext = i128::from(extent_mm);
    let left_edge = i128::from(origin_mm) - i128::from(extent_mm.div_euclid(2));
    let lo_rel = i128::from(min_mm) - left_edge;
    let hi_rel = i128::from(max_mm) - left_edge;
    if hi_rel < 0 || lo_rel > ext {
        return None;
    }
    let start = ((lo_rel * cells).div_euclid(ext) - 1).clamp(0, cells) as u32;
    let end_incl = (div_ceil_i128(hi_rel * cells, ext) + 1).clamp(0, cells) as u32;
    (start <= end_incl).then_some((start, end_incl + 1))
}

#[inline]
fn div_ceil_i128(num: i128, den: i128) -> i128 {
    debug_assert!(den > 0);
    let q = num.div_euclid(den);
    let r = num.rem_euclid(den);
    if r > 0 { q + 1 } else { q }
}

/// Exact integer square root `floor(sqrt(x))` using Newton iteration on `u128`.
#[inline]
fn isqrt_u128(x: u128) -> u128 {
    if x <= 1 {
        return x;
    }
    let shift = (128 - x.leading_zeros()).div_ceil(2);
    let mut r = 1u128 << shift;
    loop {
        let next = (r + x / r) >> 1;
        if next >= r {
            return r;
        }
        r = next;
    }
}

/// Q30 approximation of `sin(pi/2 * u)` for `u` in Q30 (`[-2^30, +2^30]`).
///
/// Exact 9th-order odd Taylor/Horner polynomial with coefficients scaled by `2^30` and endpoint
/// adjusted by 1 LSB so `sin_half_pi_q30(±2^30) == ±2^30` and `sin_half_pi_q30(0) == 0` exactly.
/// Maximum error vs real `sin(pi/2 * u)` is `< 4e-7`.
#[inline]
fn sin_half_pi_q30(u_q30: i128) -> i128 {
    const ONE: i128 = 1 << 30;
    const C1: i128 = 1_686_629_713; // (pi/2) * 2^30
    const C3: i128 = -693_598_607; // -(pi/2)^3 / 6 * 2^30
    const C5: i128 = 85_569_295; // +(pi/2)^5 / 120 * 2^30
    const C7: i128 = -5_027_006; // -(pi/2)^7 / 5040 * 2^30
    // Endpoint-adjusted C9 so C1 + C3 + C5 + C7 + C9 == 2^30 exactly.
    const C9: i128 = ONE - (C1 + C3 + C5 + C7);

    let u = u_q30.clamp(-ONE, ONE);
    let u2 = (u * u) >> 30;
    let mut acc = C9;
    acc = C7 + ((acc * u2) >> 30);
    acc = C5 + ((acc * u2) >> 30);
    acc = C3 + ((acc * u2) >> 30);
    acc = C1 + ((acc * u2) >> 30);
    ((acc * u) >> 30).clamp(-ONE, ONE)
}

/// Exact integer Q16 falloff weight in `0..=65_536` for squared distance `d2 < r2`.
#[inline]
fn eval_falloff_q16(profile: FalloffProfile, d2: i128, r2: i128) -> u64 {
    if d2 >= r2 || r2 <= 0 {
        return 0;
    }
    if d2 <= 0 {
        return WEIGHT_ONE;
    }
    match profile {
        FalloffProfile::Flat => WEIGHT_ONE,
        FalloffProfile::Quadratic => {
            let u_q16 = ((d2 as u128) << 16) / (r2 as u128);
            let one_minus_u = (WEIGHT_ONE as u128).saturating_sub(u_q16);
            ((one_minus_u * one_minus_u) >> 16) as u64
        }
        FalloffProfile::Linear => {
            let t_q16 = isqrt_u128(((d2 as u128) << 32) / (r2 as u128)).min(WEIGHT_ONE as u128);
            (WEIGHT_ONE as u128 - t_q16) as u64
        }
        FalloffProfile::Smoothstep => {
            let t = isqrt_u128(((d2 as u128) << 32) / (r2 as u128)).min(WEIGHT_ONE as u128);
            let t2 = (t * t) >> 16;
            let t3 = (t2 * t) >> 16;
            let s = (3 * t2).saturating_sub(2 * t3).min(WEIGHT_ONE as u128);
            (WEIGHT_ONE as u128 - s) as u64
        }
        FalloffProfile::Cosine => {
            // 0.5 * (1 + cos(pi * t)) = 0.5 * (1 - sin(pi/2 * (2*t - 1))).
            let t_q16 = isqrt_u128(((d2 as u128) << 32) / (r2 as u128)).min(WEIGHT_ONE as u128) as i128;
            // u = 2 * t - 1 in Q30: (2 * t_q16 - 65536) << 14.
            let u_q30 = (2 * t_q16 - WEIGHT_ONE as i128) << 14;
            let s_q30 = sin_half_pi_q30(u_q30);
            // 0.5 * (1 - s) in Q16: ((2^30 - s_q30) >> 15).
            (((1i128 << 30) - s_q30) >> 15).clamp(0, WEIGHT_ONE as i128) as u64
        }
    }
}

/// Exact integer Q16 evaluation of `sin^2(pi * t)` for crater rims (`0 <= d2 < r2`).
#[inline]
fn eval_sin_sq_pi_q16(d2: i128, r2: i128) -> u64 {
    if d2 <= 0 || d2 >= r2 || r2 <= 0 {
        return 0;
    }
    let t_q16 = isqrt_u128(((d2 as u128) << 32) / (r2 as u128)).min(WEIGHT_ONE as u128) as i128;
    // sin(pi * t) = sin(pi/2 * (1 - |2*t - 1|)).
    let sym = (2 * t_q16 - WEIGHT_ONE as i128).abs();
    let u_q30 = (WEIGHT_ONE as i128 - sym) << 14;
    let s_q30 = sin_half_pi_q30(u_q30);
    let sq_q30 = (s_q30 * s_q30) >> 30;
    (sq_q30 >> 14).clamp(0, WEIGHT_ONE as i128) as u64
}

// ---------------------------------------------------------------------------
// Hashing, bounding boxes, and checked binary serialization
// ---------------------------------------------------------------------------

const FNV1A_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV1A_PRIME: u64 = 0x0000_0100_0000_01b3;

#[inline]
fn fnv1a_u64(mut h: u64, v: u64) -> u64 {
    for b in v.to_le_bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(FNV1A_PRIME);
    }
    h
}

fn fnv1a_bytes(bytes: &[u8]) -> u64 {
    let mut h = FNV1A_OFFSET;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(FNV1A_PRIME);
    }
    h
}

/// SplitMix64 mixing function for order-independent Zobrist hashing of `(sample_index, height_mm)`.
#[inline]
fn zobrist_term(idx: u32, height_mm: i32) -> u64 {
    let mut z = ((u64::from(idx)) << 32) | u64::from(height_mm as u32);
    z = z.wrapping_add(0x9e37_79b9_7f4a_7c15);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

fn empty_dirty_rect() -> DirtyRect {
    DirtyRect {
        col_start: 0,
        col_end: 0,
        row_start: 0,
        row_end: 0,
    }
}

fn intersect_rect(a: DirtyRect, b: DirtyRect) -> DirtyRect {
    if a.is_empty() || b.is_empty() {
        return empty_dirty_rect();
    }
    let col_start = a.col_start.max(b.col_start);
    let col_end = a.col_end.min(b.col_end);
    let row_start = a.row_start.max(b.row_start);
    let row_end = a.row_end.min(b.row_end);
    if col_end <= col_start || row_end <= row_start {
        empty_dirty_rect()
    } else {
        DirtyRect {
            col_start,
            col_end,
            row_start,
            row_end,
        }
    }
}

fn union_rect(a: DirtyRect, b: DirtyRect) -> DirtyRect {
    if a.is_empty() {
        return b;
    }
    if b.is_empty() {
        return a;
    }
    DirtyRect {
        col_start: a.col_start.min(b.col_start),
        col_end: a.col_end.max(b.col_end),
        row_start: a.row_start.min(b.row_start),
        row_end: a.row_end.max(b.row_end),
    }
}

fn dirty_world_bounds(map: &TerrainMap, rect: &DirtyRect, lo_y: f32, hi_y: f32) -> ([f32; 3], [f32; 3]) {
    if rect.is_empty() {
        return ([0.0; 3], [0.0; 3]);
    }
    let target = PatchTarget::of(map);
    let ([x0, z0], [x1, z1]) = target.footprint(rect);
    let lo = if lo_y.is_finite() { lo_y } else { 0.0 };
    let hi = if hi_y.is_finite() { hi_y } else { lo };
    ([x0, lo, z0], [x1, hi, z1])
}

fn encode_checked_blob<T: Serialize>(
    magic: &[u8; 4],
    version: u32,
    value: &T,
) -> Result<Vec<u8>, DeformTxError> {
    let payload = postcard::to_allocvec(value).map_err(|e| DeformTxError::BlobDecode(e.to_string()))?;
    let total = 4 + 4 + payload.len() + 8;
    if total > MAX_DEFORM_BLOB_BYTES {
        return Err(DeformTxError::BlobDecode(format!(
            "encoded blob ({total} bytes) exceeds cap ({MAX_DEFORM_BLOB_BYTES})"
        )));
    }
    let mut out = Vec::with_capacity(total);
    out.extend_from_slice(magic);
    out.extend_from_slice(&version.to_le_bytes());
    out.extend_from_slice(&payload);
    let checksum = fnv1a_bytes(&out);
    out.extend_from_slice(&checksum.to_le_bytes());
    Ok(out)
}

fn decode_checked_blob<T: for<'de> Deserialize<'de>>(
    magic: &[u8; 4],
    bytes: &[u8],
) -> Result<T, DeformTxError> {
    if bytes.len() > MAX_DEFORM_BLOB_BYTES {
        return Err(DeformTxError::BlobDecode(format!(
            "blob ({} bytes) exceeds cap ({MAX_DEFORM_BLOB_BYTES})",
            bytes.len()
        )));
    }
    if bytes.len() < 16 {
        return Err(DeformTxError::BlobDecode("blob is truncated".into()));
    }
    if &bytes[0..4] != magic {
        return Err(DeformTxError::BlobDecode("bad magic header".into()));
    }
    let version = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
    if version != DEFORM_FORMAT_VERSION {
        return Err(DeformTxError::BlobVersion {
            found: version,
            expected: DEFORM_FORMAT_VERSION,
        });
    }
    let split = bytes.len() - 8;
    let stored = u64::from_le_bytes([
        bytes[split],
        bytes[split + 1],
        bytes[split + 2],
        bytes[split + 3],
        bytes[split + 4],
        bytes[split + 5],
        bytes[split + 6],
        bytes[split + 7],
    ]);
    let computed = fnv1a_bytes(&bytes[..split]);
    if stored != computed {
        return Err(DeformTxError::BlobDecode(format!(
            "checksum mismatch: stored {stored:#018x} vs computed {computed:#018x}"
        )));
    }
    postcard::from_bytes(&bytes[8..split]).map_err(|e| DeformTxError::BlobDecode(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flat_map(side: u32, world_m: f32, height_m: f32) -> TerrainMap {
        TerrainMap::from_heights(
            side,
            side,
            vec![height_m; (side * side) as usize],
            world_m,
            100.0,
            -50.0,
        )
        .expect("flat map")
    }

    /// A journal or snapshot whose digest does not match leaves the map and the controller's own
    /// history as they were, so the running session can still undo its edits.
    #[test]
    fn a_refused_load_keeps_the_map_and_the_history() {
        let base = flat_map(65, 64.0, 10.0);
        let edit = |deform: &mut TerrainDeformation, map: &mut TerrainMap, x: f32, depth_m: f32| {
            let tx = deform.begin(DeformRegion::Full).expect("begin");
            let op = DeformOp::Dig {
                center: [x, 0.0],
                radius_m: 6.0,
                depth_m,
                falloff: FalloffProfile::Quadratic,
            };
            deform.submit(tx, op).expect("submit");
            deform.commit_map(tx, map).expect("commit");
        };
        let mut other_map = base.clone();
        let mut other = TerrainDeformation::new();
        edit(&mut other, &mut other_map, 8.0, 3.0);
        let mut journal = other.export_journal(&other_map);
        journal.digest ^= 1;
        let mut snapshot = other.export_snapshot(&other_map);
        snapshot.digest ^= 1;
        let mut unsorted = other.export_snapshot(&other_map);
        unsorted.overrides_mm.reverse();

        let mut map = base.clone();
        let mut deform = TerrainDeformation::new();
        edit(&mut deform, &mut map, -4.0, 1.0);
        edit(&mut deform, &mut map, 4.0, 2.0);
        let bits = |map: &TerrainMap| map.heights().iter().map(|h| h.to_bits()).collect::<Vec<u32>>();
        deform.last_imprint_deltas = vec![(7, -3)];
        deform.last_slump_gpu_ms = Some(1.5);
        deform.slump_count = 5;
        let (heights, history) = (bits(&map), deform.export_journal(&map));
        let op_dirty = deform.last_op_dirty.clone();
        assert!(!op_dirty.is_empty());
        let check = |deform: &TerrainDeformation, map: &TerrainMap, what: &str| {
            assert_eq!(bits(map), heights, "{what}: heights");
            assert_eq!(deform.export_journal(map), history, "{what}: history");
            assert_eq!(
                deform.last_op_dirty, op_dirty,
                "{what}: rectangles of the last commit"
            );
            assert_eq!(
                deform.last_imprint_deltas,
                [(7, -3)],
                "{what}: imprint of the last commit"
            );
            assert_eq!(deform.last_slump_gpu_ms, Some(1.5), "{what}: slump time");
            assert_eq!(deform.slump_count, 5, "{what}: slump count");
        };
        let err = deform.apply_journal_map(&journal, &mut map).expect_err("journal");
        assert_eq!(err.code(), "deform_blob_decode");
        check(&deform, &map, "journal");
        let err = deform
            .apply_snapshot_map(&snapshot, &mut map)
            .expect_err("snapshot");
        assert_eq!(err.code(), "deform_blob_decode");
        check(&deform, &map, "snapshot");
        let err = deform
            .apply_snapshot_map(&unsorted, &mut map)
            .expect_err("unsorted");
        assert_eq!(err.code(), "deform_blob_decode");
        check(&deform, &map, "unsorted snapshot");
        deform.restore_map(0, &mut map).expect("undo everything");
        assert_eq!(bits(&map), bits(&base));
    }

    #[test]
    fn falloff_profiles_are_monotone_and_exact_at_endpoints() {
        let r2 = 10_000_i128 * 10_000_i128;
        for profile in [
            FalloffProfile::Flat,
            FalloffProfile::Linear,
            FalloffProfile::Smoothstep,
            FalloffProfile::Quadratic,
            FalloffProfile::Cosine,
        ] {
            assert_eq!(eval_falloff_q16(profile, 0, r2), WEIGHT_ONE, "{profile:?} center");
            assert_eq!(eval_falloff_q16(profile, r2, r2), 0, "{profile:?} edge");
            assert_eq!(eval_falloff_q16(profile, r2 + 1, r2), 0, "{profile:?} outside");
            let mut prev = WEIGHT_ONE;
            for step in 1..=100 {
                let d = step * 100_i128;
                let w = eval_falloff_q16(profile, d * d, r2);
                assert!(w <= prev, "{profile:?} not monotone at step {step}: {w} > {prev}");
                prev = w;
            }
        }
        // Cosine midpoint is exact half.
        assert_eq!(
            eval_falloff_q16(FalloffProfile::Cosine, 5_000 * 5_000, r2),
            WEIGHT_ONE / 2
        );
        // Smoothstep midpoint is exact half.
        assert_eq!(
            eval_falloff_q16(FalloffProfile::Smoothstep, 5_000 * 5_000, r2),
            WEIGHT_ONE / 2
        );
    }

    #[test]
    fn begin_submit_abort_and_region_clip_behave_atomically() {
        let mut map = flat_map(65, 64.0, 10.0);
        let base_bits: Vec<u32> = map.heights().iter().map(|h| h.to_bits()).collect();
        let mut deform = TerrainDeformation::new();

        // Queuing + abort touches nothing.
        let tx = deform.begin(DeformRegion::Full).expect("begin");
        assert!(matches!(
            deform.begin(DeformRegion::Full),
            Err(DeformTxError::TransactionOpen(_))
        ));
        deform
            .submit(
                tx,
                DeformOp::Dig {
                    center: [0.0, 0.0],
                    radius_m: 6.0,
                    depth_m: 2.0,
                    falloff: FalloffProfile::Quadratic,
                },
            )
            .expect("submit");
        assert_eq!(
            map.heights().iter().map(|h| h.to_bits()).collect::<Vec<_>>(),
            base_bits,
            "submit must not mutate before commit"
        );
        deform.abort(tx).expect("abort");
        assert_eq!(deform.journal_len(), 0);

        // Region-clipped commit leaves every sample outside WorldBox untouched.
        let tx = deform
            .begin(DeformRegion::WorldBox {
                min: [-4.0, -4.0],
                max: [4.0, 4.0],
            })
            .expect("begin box");
        deform
            .submit(
                tx,
                DeformOp::Dig {
                    center: [0.0, 0.0],
                    radius_m: 12.0,
                    depth_m: 3.0,
                    falloff: FalloffProfile::Linear,
                },
            )
            .expect("submit");
        let commit = deform.commit_map(tx, &mut map).expect("commit");
        assert!(commit.samples_changed > 0);
        assert!(commit.volume.removed_m3 > 0.0);
        assert_eq!(commit.volume.added_m3, 0.0);
        for row in 0..map.height() {
            for col in 0..map.width() {
                let [x, z] = map.sample_to_world(col, row);
                let idx = (row * map.width() + col) as usize;
                if x.abs() > 4.01 || z.abs() > 4.01 {
                    assert_eq!(
                        map.height_at_index(idx).to_bits(),
                        base_bits[idx],
                        "sample ({col}, {row}) at ({x}, {z}) mutated outside region"
                    );
                }
            }
        }
    }

    #[test]
    fn volume_accounting_matches_analytic_integral_and_conserves_mass() {
        let mut map = flat_map(129, 64.0, 10.0); // 0.5 m spacing
        let mut deform = TerrainDeformation::new();

        // Quadratic dig of radius R = 8 m, depth D = 2 m: analytic V = (pi/3) * R^2 * D = 134.041 m^3.
        let tx = deform.begin(DeformRegion::Full).expect("begin");
        deform
            .submit(
                tx,
                DeformOp::Dig {
                    center: [0.0, 0.0],
                    radius_m: 8.0,
                    depth_m: 2.0,
                    falloff: FalloffProfile::Quadratic,
                },
            )
            .expect("submit");
        let commit = deform.commit_map(tx, &mut map).expect("commit");
        let expected = std::f64::consts::PI / 3.0 * 64.0 * 2.0;
        let rel_err = (commit.volume.removed_m3 - expected).abs() / expected;
        assert!(
            rel_err < 0.01,
            "volume {} m^3 vs analytic {} m^3 (rel err {rel_err})",
            commit.volume.removed_m3,
            expected
        );
        assert_eq!(commit.volume.added_mm3, 0);

        // Move equal volume from (-12, 0) to (+12, 0) in one transaction: net volume ~ 0.
        let tx2 = deform.begin(DeformRegion::Full).expect("begin");
        deform
            .submit(
                tx2,
                DeformOp::Dig {
                    center: [-12.0, 0.0],
                    radius_m: 5.0,
                    depth_m: 1.5,
                    falloff: FalloffProfile::Smoothstep,
                },
            )
            .expect("dig");
        deform
            .submit(
                tx2,
                DeformOp::Add {
                    center: [12.0, 0.0],
                    radius_m: 5.0,
                    height_m: 1.5,
                    falloff: FalloffProfile::Smoothstep,
                },
            )
            .expect("add");
        let commit2 = deform.commit_map(tx2, &mut map).expect("commit2");
        assert!(commit2.volume.removed_m3 > 10.0);
        assert_eq!(
            commit2.volume.removed_mm3, commit2.volume.added_mm3,
            "symmetric dig+add must conserve exact integer volume"
        );
        assert_eq!(commit2.volume.net_m3, 0.0);
    }

    #[test]
    fn journal_replay_compacted_snapshot_and_restore_are_bit_identical() {
        let base = flat_map(65, 64.0, 5.0);
        let mut server_map = base.clone();
        let mut server = TerrainDeformation::new();

        // Commit 1: Dig
        let tx1 = server.begin(DeformRegion::Full).expect("tx1");
        server
            .submit(
                tx1,
                DeformOp::Dig {
                    center: [-6.0, 2.0],
                    radius_m: 7.0,
                    depth_m: 2.5,
                    falloff: FalloffProfile::Quadratic,
                },
            )
            .expect("submit1");
        let c1 = server.commit_map(tx1, &mut server_map).expect("c1");
        let after_c1_bits: Vec<u32> = server_map.heights().iter().map(|h| h.to_bits()).collect();

        // Commit 2: Add + SetHeight + Smooth
        let tx2 = server.begin(DeformRegion::Full).expect("tx2");
        server
            .submit(
                tx2,
                DeformOp::Add {
                    center: [6.0, -3.0],
                    radius_m: 8.0,
                    height_m: 3.0,
                    falloff: FalloffProfile::Cosine,
                },
            )
            .expect("add");
        server
            .submit(
                tx2,
                DeformOp::SetHeight {
                    center: [0.0, 0.0],
                    radius_m: 5.0,
                    target_height_m: 6.25,
                    strength: 0.75,
                    falloff: FalloffProfile::Linear,
                },
            )
            .expect("set");
        server
            .submit(
                tx2,
                DeformOp::Smooth {
                    center: [0.0, 0.0],
                    radius_m: 10.0,
                    strength: 0.5,
                    iterations: 2,
                    falloff: FalloffProfile::Smoothstep,
                },
            )
            .expect("smooth");
        let c2 = server.commit_map(tx2, &mut server_map).expect("c2");
        let final_server_bits: Vec<u32> = server_map.heights().iter().map(|h| h.to_bits()).collect();

        // Late-join client 1: serialized full journal replay.
        let journal_bytes = server
            .export_journal(&server_map)
            .to_bytes()
            .expect("encode journal");
        let decoded_journal = DeformJournal::from_bytes(&journal_bytes).expect("decode journal");
        let mut client1_map = base.clone();
        let mut client1 = TerrainDeformation::new();
        let rep1 = client1
            .apply_journal_map(&decoded_journal, &mut client1_map)
            .expect("apply journal");
        assert_eq!(rep1.digest, c2.digest);
        assert_eq!(
            client1_map
                .heights()
                .iter()
                .map(|h| h.to_bits())
                .collect::<Vec<_>>(),
            final_server_bits
        );

        // Late-join client 2: serialized compacted snapshot.
        let snap_bytes = server
            .export_snapshot(&server_map)
            .to_bytes()
            .expect("encode snapshot");
        let decoded_snap = DeformSnapshot::from_bytes(&snap_bytes).expect("decode snapshot");
        let mut client2_map = base.clone();
        let mut client2 = TerrainDeformation::new();
        let rep2 = client2
            .apply_snapshot_map(&decoded_snap, &mut client2_map)
            .expect("apply snapshot");
        assert_eq!(rep2.digest, c2.digest);
        assert_eq!(
            client2_map
                .heights()
                .iter()
                .map(|h| h.to_bits())
                .collect::<Vec<_>>(),
            final_server_bits
        );

        // Restore back to commit 1, then to 0.
        let r1 = server.restore_map(1, &mut server_map).expect("restore 1");
        assert_eq!(r1.digest, c1.digest);
        assert_eq!(
            server_map
                .heights()
                .iter()
                .map(|h| h.to_bits())
                .collect::<Vec<_>>(),
            after_c1_bits
        );

        let r0 = server.restore_map(0, &mut server_map).expect("restore 0");
        assert_eq!(r0.point, 0);
        assert_eq!(server.journal_len(), 0);
        assert_eq!(server.override_count(), 0);
        assert_eq!(
            server_map
                .heights()
                .iter()
                .map(|h| h.to_bits())
                .collect::<Vec<_>>(),
            base.heights().iter().map(|h| h.to_bits()).collect::<Vec<_>>()
        );
    }

    #[test]
    fn cave_boundary_prevents_roof_breakthrough_and_entrance_sealing() {
        let mut map = flat_map(65, 64.0, 10.0);
        let mut cb = CaveBoundary::new(1_000); // 1.0 m minimum cover
        // Cave box under x in [-10, 0], z in [-5, 5], roof at y = 7.0 m -> floor limit = 8.0 m.
        cb.volumes
            .push(CaveVolumeMm::from_meters([-10.0, 2.0, -5.0], [0.0, 7.0, 5.0]));
        // Entrance at x in [4, 10], z in [-3, 3], floor = 10.0 m, top = 12.0 m, clearance = 2.0 m
        // -> max allowed y = 10.0 m (piling cannot seal it).
        cb.entrances.push(CaveEntranceMm::from_meters(
            [4.0, 10.0, -3.0],
            [10.0, 12.0, 3.0],
            10.0,
            2.0,
        ));
        // Mouth ring pin at (4.0, 0.0), y = 10.0 m.
        cb.ring_pins.push(CaveRingPinMm {
            x_mm: 4_000,
            z_mm: 0,
            height_mm: 10_000,
            pin_radius_mm: 500,
        });

        let mut deform = TerrainDeformation::new().with_cave_boundary(cb);

        // Try to dig 15 m straight through the cave ceiling, and pile 8 m across the entrance.
        let tx = deform.begin(DeformRegion::Full).expect("begin");
        deform
            .submit(
                tx,
                DeformOp::Dig {
                    center: [-5.0, 0.0],
                    radius_m: 4.0,
                    depth_m: 15.0,
                    falloff: FalloffProfile::Flat,
                },
            )
            .expect("dig");
        deform
            .submit(
                tx,
                DeformOp::Add {
                    center: [7.0, 0.0],
                    radius_m: 4.0,
                    height_m: 8.0,
                    falloff: FalloffProfile::Flat,
                },
            )
            .expect("add");
        // Also dig freely away from cave and entrance at (-20, 20).
        deform
            .submit(
                tx,
                DeformOp::Dig {
                    center: [-20.0, 20.0],
                    radius_m: 3.0,
                    depth_m: 4.0,
                    falloff: FalloffProfile::Flat,
                },
            )
            .expect("free dig");
        let commit = deform.commit_map(tx, &mut map).expect("commit");
        assert!(commit.cave_clamped_samples > 0);
        // Over cave roof: clamped at roof (7.0) + min_cover (1.0) = 8.0 m.
        assert!(
            (map.sample_bilinear(-5.0, 0.0) - 8.0).abs() < 1e-3,
            "roof cover breached: {}",
            map.sample_bilinear(-5.0, 0.0)
        );
        // Inside entrance: never raised above 10.0 m.
        assert!(
            map.sample_bilinear(7.0, 0.0) <= 10.001,
            "entrance sealed: {}",
            map.sample_bilinear(7.0, 0.0)
        );
        // Ring pin stayed exact.
        assert!((map.sample_bilinear(4.0, 0.0) - 10.0).abs() < 1e-4);
        // Free dig away from cave reached full 4 m depth (10 - 4 = 6 m).
        assert!(
            (map.sample_bilinear(-20.0, 20.0) - 6.0).abs() < 1e-3,
            "free dig: {}",
            map.sample_bilinear(-20.0, 20.0)
        );
    }

    fn dig(center: [f32; 2], depth_m: f32) -> DeformOp {
        DeformOp::Dig {
            center,
            radius_m: 6.0,
            depth_m,
            falloff: FalloffProfile::Quadratic,
        }
    }

    fn commit_one(deform: &mut TerrainDeformation, map: &mut TerrainMap, op: DeformOp) {
        let tx = deform.begin(DeformRegion::Full).expect("begin");
        deform.submit(tx, op).expect("submit");
        deform.commit_map(tx, map).expect("commit");
    }

    fn map_bits(map: &TerrainMap) -> Vec<u32> {
        map.heights().iter().map(|h| h.to_bits()).collect()
    }

    /// A saved op outside the ranges a submitted op can have is refused before replay starts.
    #[test]
    fn a_journal_with_out_of_range_ops_is_refused() {
        let base = flat_map(65, 64.0, 10.0);
        let mut map = base.clone();
        let mut deform = TerrainDeformation::new();
        commit_one(&mut deform, &mut map, dig([0.0, 0.0], 2.0));
        let good = deform.export_journal(&map);
        let bad_ops = [
            DeformOpMm::Smooth {
                center_mm: [0, 0],
                radius_mm: 5_000,
                strength_q16: 65_536,
                iterations: MAX_SMOOTH_ITERATIONS + 1,
                falloff: FalloffProfile::Flat,
            },
            DeformOpMm::SetHeight {
                center_mm: [0, 0],
                radius_mm: 5_000,
                target_height_mm: 0,
                strength_q16: 65_537,
                falloff: FalloffProfile::Flat,
            },
            DeformOpMm::Dig {
                center_mm: [0, 0],
                radius_mm: 5_000,
                depth_mm: -1,
                falloff: FalloffProfile::Flat,
            },
            DeformOpMm::Add {
                center_mm: [0, 0],
                radius_mm: 0,
                height_mm: 1,
                falloff: FalloffProfile::Flat,
            },
            DeformOpMm::SandSlump {
                center_mm: [0, 0],
                radius_mm: 5_000,
                dry_q16: 40_000,
                wet_q16: 60_000,
                soaked_q16: 20_000,
                moisture_milli: 0,
                wet_at_milli: 300,
                soaked_at_milli: 900,
                iterations: MAX_SLUMP_ITERATIONS + 1,
                rate_q16: 100,
            },
            DeformOpMm::Imprint {
                center_mm: [0, 0],
                half_extents_mm: [MAX_IMPRINT_EXTENT_MM + 1, 200],
                axis_q14: [IMPRINT_Q14, 0],
                disc: false,
                floor_mm: 9_900,
                floor_slope_q16: [0, 0],
                max_cut_mm: 100,
                rim_width_mm: 50,
                rim_share_q16: 32_768,
                push_q14: [0, 0],
            },
            DeformOpMm::Imprint {
                center_mm: [0, 0],
                half_extents_mm: [200, 200],
                axis_q14: [0, 0],
                disc: false,
                floor_mm: 9_900,
                floor_slope_q16: [0, 0],
                max_cut_mm: 100,
                rim_width_mm: 50,
                rim_share_q16: 32_768,
                push_q14: [0, 0],
            },
            DeformOpMm::Imprint {
                center_mm: [0, 0],
                half_extents_mm: [200, 200],
                axis_q14: [IMPRINT_Q14, 0],
                disc: false,
                floor_mm: 9_900,
                floor_slope_q16: [0, 0],
                max_cut_mm: 100,
                rim_width_mm: 50,
                rim_share_q16: 32_768,
                push_q14: [i32::MIN, 0],
            },
        ];
        let refused = |journal: &DeformJournal, what: &str| {
            let bytes = journal.to_bytes().expect("encode");
            let err = DeformJournal::from_bytes(&bytes).expect_err(what);
            assert_eq!(err.code(), "deform_blob_decode", "{what}");
            let mut target = base.clone();
            let mut fresh = TerrainDeformation::new();
            let err = fresh.apply_journal_map(journal, &mut target).expect_err(what);
            assert!(err.to_string().contains("entry 0"), "{what}: {err}");
            assert_eq!(map_bits(&target), map_bits(&base), "{what}: map untouched");
        };
        for op in bad_ops {
            let mut journal = good.clone();
            journal.entries[0].ops = vec![op];
            refused(&journal, &format!("{op:?}"));
        }
        let mut journal = good.clone();
        journal.entries[0].ops = vec![good.entries[0].ops[0]; MAX_OPS_PER_TRANSACTION + 1];
        refused(&journal, "too many ops");
        let mut journal = good.clone();
        journal.entries[0].region = DeformRegionMm::WorldBox {
            min_mm: [1, 0],
            max_mm: [0, 0],
        };
        refused(&journal, "inverted box");

        // The widest values a submitted op can produce still load and replay.
        let mut map = base.clone();
        let mut deform = TerrainDeformation::new();
        commit_one(
            &mut deform,
            &mut map,
            DeformOp::SandSlump {
                center: [0.0, 0.0],
                radius_m: 6.0,
                dry_repose_tan: 63.999_996,
                wet_repose_tan: 63.999_996,
                soaked_repose_tan: 0.0,
                moisture: 1.0,
                wet_at: 1.0,
                soaked_at: 1.0,
                iterations: MAX_SLUMP_ITERATIONS,
                rate: 1.0,
            },
        );
        commit_one(
            &mut deform,
            &mut map,
            DeformOp::Imprint {
                center: [0.0, 0.0],
                half_extents: [64.0, 64.0],
                axis: [0.6, 0.8],
                disc: false,
                floor_height_m: 9.9,
                floor_slope: [-2.0, 2.0],
                max_cut_m: 0.1,
                rim_width_m: 64.0,
                rim_share: 1.0,
                push: [3.0, -1.0],
            },
        );
        let bytes = deform.export_journal(&map).to_bytes().expect("encode");
        let journal = DeformJournal::from_bytes(&bytes).expect("extreme but valid");
        TerrainDeformation::new()
            .apply_journal_map(&journal, &mut base.clone())
            .expect("replay");
    }
}
