// SPDX-License-Identifier: MPL-2.0
//! Water bodies in the runtime frame (ADR-1399): lakes and oceans as planes, streams and rivers as
//! sloped ribbons along a centerline, drawn by the frame renderer through the translucent-layer seam.
//!
//! This is the runtime half that ADR-1237 left open. The offscreen terrain renderer still shades
//! the shoreline plane of [`crate::WaterPlane`]. With [`crate::WaterPlugin`] and
//! [`WaterSettings::terrain_planes`] left on (the default), that plane is also a [`WaterBody`]
//! tagged [`TerrainWater`], drawn by any host that runs `regia_render`'s frame renderer.
//! `terrain_planes: false` removes those bodies. Any other [`WaterBody`] is drawn by that same
//! frame renderer over any bed: terrain, meshes, scattered pebbles. A body that is not derived
//! from a terrain plane does not need a [`crate::Terrain`].
//!
//! # Pieces
//!
//! - [`WaterBody`] (a component): the shape ([`WaterShape::Plane`], [`WaterShape::Ribbon`],
//!   [`WaterShape::Outline`] or an imported triangle mesh, [`WaterShape::Mesh`]), the look
//!   ([`WaterLook`]), obstacles that raise standing waves ([`WaterObstacle`]) and an optional thin
//!   ice shelf ([`IceShelf`]).
//! - [`mesh`]: the CPU mesh the GPU draws (a ribbon of seven columns per centerline point, or a plane
//!   grid), with the flow velocity per vertex. A ribbon's speed is authored or comes from Manning's
//!   equation ([`manning_speed`]).
//! - [`clock`]: the deterministic water clock. Every animated term is a pure function of the
//!   fixed-step tick ([`WaterClock`]), so two renders of the same tick are identical.
//! - [`normal_map`]: the tileable ripple normal map, made on the CPU from a fixed seed.
//! - [`gpu`]: [`WaterRenderer`], the GPU side, and the [`regia_render::TranslucentLayer`] that
//!   draws it.
//! - [`plugin`]: [`WaterPlugin`], the ECS bridge (clock, body upload, layer install, tier) and the
//!   runtime body of each terrain's shoreline plane ([`TerrainWater`], ADR-1620).
//! - [`swell`]: trochoidal waves on a plane or outline lake ([`Swell`], ADR-1620), the exact CPU surface the shader
//!   mirrors, and the camera-centered ring grid a swell plane is drawn on.
//! - [`shore`]: the shore bake ([`ShoreField`], spec 87, ADR-1828), a signed shoreline distance
//!   and depth over a plane's bed, and the shoaling, breaking and shore foam it drives.
//! - [`float`]: floating bodies ([`Floater`]): buoyancy and drag from the water surface; the
//!   physics bridge is `regia_framework::buoyancy::BuoyancyPlugin`.
//! - [`hull_float`]: the exact option beside it ([`ExactHullFloater`], ADR-16720): buoyancy from the
//!   submerged volume of a convex hull.
//! - [`query`]: the world surface query over every body kind ([`WaterQuery`], [`surface_at`]).
//! - [`ocean`]: the FFT ocean of a plane ([`FftOcean`], ADR-1969): a wind sea from a directional
//!   spectrum, the compute pass's CPU mirror, and the blend into the swell near a shore.
//! - [`mesh_shape`]: water shaped by an imported triangle mesh ([`WaterMeshVertex`], ADR-14610):
//!   the plan-projection point test, interpolation and validation its queries use.
//!
//! # Surface and ray queries
//!
//! [`WaterBody::surface`] answers the height, normal, velocity and crest foam of the visible
//! surface at a world `(x, z)` (on a swell plane through a fixed-count horizontal inverse);
//! [`WaterBody::raycast`] finds the first crossing of a ray by a bracketed march and bisection with
//! fixed step counts. Both are pure functions of the body and the [`WaterClock`].
//!
//! # Tiers
//!
//! [`WaterTier::Low`] (Steam Deck, mobile, Desktop Low) blends the surface over the frame with
//! fixed-function alpha: Beer–Lambert opacity from the depth buffer, sky and sun reflection, wet
//! banks, one ripple scale, no screen-space refraction or reflection, no standing waves. It needs no
//! scene copy. A Low body whose look sets [`WaterLook::low_refraction`] takes a cheap refraction
//! instead (ADR-14609): one tap of the scene copy at the pixel offset by the surface normal's
//! screen-space projection, scaled by [`WaterLook::refraction`], kept only where the scene there
//! lies behind the surface (one depth load), so nothing in front of the water is pulled into it;
//! no ray march, reflection rays, caustics or shadow test. [`WaterTier::High`] and
//! [`WaterTier::Ultra`] composite over a copy of the frame: refraction, screen-space reflection
//! with a sky fallback, standing waves, a screen-space sun shadow test and two ripple scales.
//!
//! The renderer's tier is set once ([`WaterRenderer::set_tier`]); a body's [`WaterBody::tier`]
//! pins that body to another (ADR-14609). Per pixel everything follows the body's own tier; what
//! the frame shares (the ring grid's cells, the ocean's grid, the obstacle list, the shore field
//! array) is sized for the highest tier a body draws at ([`WaterFrameStats::drawn_tier`]).

#[cfg(test)]
use std::cell::Cell;
use std::cell::RefCell;

#[cfg(test)]
thread_local! {
    #[cfg_attr(
        target_os = "android",
        expect(
            clippy::missing_const_for_thread_local,
            reason = "ADR-12692: Clippy #13422 misreads Android's const TLS expansion"
        )
    )]
    static SPEED_BUILDS: Cell<u32> = const { Cell::new(0) };
    #[cfg_attr(
        target_os = "android",
        expect(
            clippy::missing_const_for_thread_local,
            reason = "ADR-12692: Clippy #13422 misreads Android's const TLS expansion"
        )
    )]
    static RIBBON_SCANS: Cell<u32> = const { Cell::new(0) };
}

/// Cached Manning speeds for one ribbon, keyed by the point slice and a fingerprint of its fields.
struct SpeedSlot {
    ptr: usize,
    fp: u64,
    speeds: Vec<f32>,
}

/// A few ribbons per thread. The hot path is one body sampled many times.
const SPEED_CACHE_SLOTS: usize = 4;

thread_local! {
    #[cfg_attr(
        target_os = "android",
        expect(
            clippy::missing_const_for_thread_local,
            reason = "ADR-12692: Clippy #13422 misreads Android's const TLS expansion"
        )
    )]
    static SPEED_CACHE: RefCell<Vec<SpeedSlot>> = const { RefCell::new(Vec::new()) };
}

fn ribbon_fingerprint(points: &[RibbonPoint], manning: f32) -> u64 {
    let mut hash = 0xcbf29ce484222325u64;
    let mut mix = |bytes: &[u8]| {
        for byte in bytes {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x100000001b3);
        }
    };
    mix(&manning.to_le_bytes());
    mix(&(points.len() as u64).to_le_bytes());
    for point in points {
        mix(&point.position[0].to_le_bytes());
        mix(&point.position[1].to_le_bytes());
        mix(&point.position[2].to_le_bytes());
        mix(&point.width.to_le_bytes());
        mix(&point.depth.to_le_bytes());
        match point.speed {
            Some(speed) => {
                mix(&[1]);
                mix(&speed.to_le_bytes());
            }
            None => mix(&[0]),
        }
    }
    hash
}

fn build_ribbon_speeds(points: &[RibbonPoint], manning: f32) -> Vec<f32> {
    note_speed_build();
    (0..points.len())
        .map(|i| {
            let p = points[i];
            p.speed.unwrap_or_else(|| {
                let a = points[i.saturating_sub(1)].position;
                let b = points[(i + 1).min(points.len() - 1)].position;
                let run = ((b[0] - a[0]).powi(2) + (b[2] - a[2]).powi(2)).sqrt();
                let slope = if run > 0.0 { (a[1] - b[1]) / run } else { 0.0 };
                manning_speed(p.width, p.depth, slope, manning)
            })
        })
        .collect()
}

/// Runs `f` on the ribbon's speeds, rebuilding them only when the points or the roughness changed.
/// `f` must not query another ribbon: the cache borrow is held for the call.
fn with_ribbon_speeds<R>(points: &[RibbonPoint], manning: f32, f: impl FnOnce(&[f32]) -> R) -> R {
    let ptr = points.as_ptr() as usize;
    let fp = ribbon_fingerprint(points, manning);
    SPEED_CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        if let Some(i) = cache.iter().position(|slot| slot.ptr == ptr && slot.fp == fp) {
            let slot = cache.remove(i);
            cache.push(slot);
            let last = cache.len() - 1;
            return f(&cache[last].speeds);
        }
        let speeds = build_ribbon_speeds(points, manning);
        if cache.len() >= SPEED_CACHE_SLOTS {
            cache.remove(0);
        }
        cache.push(SpeedSlot { ptr, fp, speeds });
        let last = cache.len() - 1;
        f(&cache[last].speeds)
    })
}

/// `true` when `(x, z)` is outside the centerline's box expanded by the widest half-width.
fn ribbon_outside(points: &[RibbonPoint], x: f32, z: f32) -> bool {
    let mut min_x = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut min_z = f32::INFINITY;
    let mut max_z = f32::NEG_INFINITY;
    let mut half = 0.0f32;
    for point in points {
        min_x = min_x.min(point.position[0]);
        max_x = max_x.max(point.position[0]);
        min_z = min_z.min(point.position[2]);
        max_z = max_z.max(point.position[2]);
        half = half.max(point.width * 0.5);
    }
    if !min_x.is_finite() {
        return true;
    }
    let pad = 1.0e-3;
    x < min_x - half - pad || x > max_x + half + pad || z < min_z - half - pad || z > max_z + half + pad
}

/// Unit normal of a centerline segment from its slope `dy` over the plan run.
fn segment_normal(dx: f32, dy: f32, dz: f32, len2: f32) -> [f32; 3] {
    if len2 <= 1.0e-8 {
        return [0.0, 1.0, 0.0];
    }
    let sx = dy * dx / len2;
    let sz = dy * dz / len2;
    let len = (sx * sx + 1.0 + sz * sz).sqrt();
    if len.is_finite() && len > 1.0e-12 {
        [-sx / len, 1.0 / len, -sz / len]
    } else {
        [0.0, 1.0, 0.0]
    }
}

fn note_speed_build() {
    #[cfg(test)]
    SPEED_BUILDS.with(|c| c.set(c.get().saturating_add(1)));
}

fn note_ribbon_scan() {
    #[cfg(test)]
    RIBBON_SCANS.with(|c| c.set(c.get().saturating_add(1)));
}

#[cfg(test)]
fn test_reset_ribbon_counts() {
    SPEED_BUILDS.with(|c| c.set(0));
    RIBBON_SCANS.with(|c| c.set(0));
}

#[cfg(test)]
fn test_speed_builds() -> u32 {
    SPEED_BUILDS.with(|c| c.get())
}

#[cfg(test)]
fn test_ribbon_scans() -> u32 {
    RIBBON_SCANS.with(|c| c.get())
}

pub mod caustics;
mod caustics_gpu;
/// The water's Rust and WGSL struct rows (`shader_contract`): the shaft uniform (ADR-3251) and the
/// shadow tile the surface reads (ADR-10495).
pub(crate) fn shaft_contract_rows() -> Vec<regia_render::ContractRow> {
    let mut rows = caustics_gpu::contract_rows();
    rows.extend(receive::contract_rows());
    rows
}
pub mod clock;
pub mod cull;
pub mod float;
pub mod glitter;
pub mod gpu;
pub mod hull_float;
pub mod lava;
pub mod mesh;
pub mod normal_map;
pub mod ocean;
pub mod ocean_filter;
pub mod ocean_foam;
pub mod ocean_foam_look;
mod ocean_gpu;
pub mod outline;
pub mod plugin;
pub mod query;
pub mod sea_state;
pub mod shore;
pub mod swell;
pub mod wake;
// ADR-10495: the extra directional lights and their shadows on the water.
pub mod receive;
// ADR-14610: water shaped by an imported triangle mesh.
pub mod mesh_shape;
// Shore foam readings a host copies into the surf synthesizer (ADR-16501).
pub mod surf_feed;
// ADR-16505: shallow-water swash run-up solver and surf pass (look system).
pub mod swash;
pub mod swash_gpu;
// ADR-16500: convex-hull water forces, and mass/density beside a collision set.
pub mod hull_water;
pub mod tincal_physics;
// ADR-16548: render-only contact ripples. Not read by buoyancy.
pub mod contact_ripples;
// ADR-15932: off-screen water reflection policy integration and reflection-plane derivation.
pub mod reflection;

pub use caustics::WaterCaustics;
pub use caustics_gpu::{
    CausticStats, SHAFT_HISTORY_FRAMES, SHAFT_SHADOW_BIAS, WaterSunShadow, shaft_jitter_offset,
};
pub use clock::{WaterClock, flow_phases};
pub use contact_ripples::{
    CONTACT_HALF_M, CONTACT_MAP_SIZE, CONTACT_RIPPLE_CAPACITY, ContactRippleField, HULL_CONTACT_SPACING,
    HULL_SPEED_MIN, RIPPLE_GROWTH_PER_SEC, RIPPLE_LIFETIME_SECS, RippleParamError, SPLASH_SPEED_MIN,
    WADING_SPACING, Wading, WaterSplash, apply_contact_slope, blend_normal, hull_contact_emit,
    put_water_ripple, splash_emit, sprite_slope, tick_contact_ripples, wading_emit,
};
pub use float::{
    FloatForces, FloatPoint, FloatPose, Floater, FloaterState, SEA_WATER_DENSITY, float_forces,
    with_world_displacement,
};
pub use glitter::{
    SPARK_CHANGES, SPARK_DENSITY, SPARK_FACET, SUN_DISC_RADIUS, catching_share, cox_munk_total,
    glitter_share, slope_covariance, slope_covariance_isotropic, spark_ratio, unresolved_variance,
};
pub use gpu::{WaterDebug, WaterFrameStats, WaterRenderer, WaterSky};
pub use hull_float::{HullFloater as ExactHullFloater, MAX_HULL_TRIANGLES, MAX_HULL_VERTICES, hull_forces};
pub use hull_water::{
    HullFloatBody, HullFloatState, HullFloater, HullFloaterState, HullMesh, HullMeshError, HullPose,
    HullWaterForces, HullWaterPlane, box_equilibrium_y, hull_float_step, hull_float_steps,
    hull_force_cost_ns, hull_state_hash, hull_water_forces, solid_box_inv_inertia,
};
pub use lava::{LAVA_CYCLE_SECS, LavaLook, LavaPhases, lava_phases};
pub use lava::{LavaCrustLight, LavaHooks};
pub use mesh::{WaterMesh, WaterVertex, build_mesh};
pub use mesh_shape::{MAX_MESH_TRIANGLES, MAX_MESH_VERTICES, MeshSample, WaterMeshVertex, validate_mesh};
pub use ocean::{FftOcean, OceanFrame, OceanSpectrum, OceanTables, WaveMode};
pub use ocean_gpu::{
    OCEAN_PASS_NAME, OceanCost, OceanGridError, OceanMaps, check_ocean_grid, ocean_binding_bytes,
};
pub use outline::{
    MAX_OUTLINE_HOLES, MAX_OUTLINE_POINTS, OutlineTriangulation, triangulate_outline, validate_outline,
};
pub use plugin::{
    TerrainWater, WaterPlugin, WaterRendererWarm, WaterSettings, WaterState, terrain_plane_body,
};
pub use query::{
    BodyRef, DrawnWaterCache, VisualWaterQuery, WaterDrawnOceans, WaterQuery, cache_drawn_water,
    drawn_cache_rebuilds, raycast_all, surface_at,
};
pub use query::{lava_raycast_all, lava_surface_at};
pub use reflection::{
    MIN_REFLECTION_PLANE_NORMAL_Y, WaterOffscreenReflection, WaterReflector, water_reflection_plane,
    water_reflection_request, water_shape_name,
};
pub use sea_state::{
    MIN_FETCH, SEA_TABLE, SeaRow, SeaState, SeaWind, WeatherSea, apply_weather_sea, quantize_wind,
};
pub use shore::{
    ShoreBakeDesc, ShoreError, ShoreField, ShoreRefraction, ShoreSample, ShoreStats, ShoreTravel, WaterShore,
};
pub use swash::{
    AnalyticBed, DeformedBed, HommaSolution, RIM_EDGE_ALL, RIM_EDGE_NEG_X, RIM_EDGE_NEG_Z, RIM_EDGE_POS_X,
    RIM_EDGE_POS_Z, SWASH_BED_GRID_MAX_SIDE, SWASH_DEFAULT_BED_SLOPE, SWASH_DEFAULT_CALM,
    SWASH_DEFAULT_FOAM_GAIN, SWASH_DEFAULT_FOAM_LIFE, SWASH_DEFAULT_MANNING, SWASH_DEFAULT_RIM,
    SWASH_DRIFT_PERIOD, SWASH_DRY, SWASH_MAX_CELL_SIZE, SWASH_MAX_GRID_SIDE, SWASH_MAX_SUBSTEPS,
    SWASH_MIN_CELL_SIZE, SWASH_WETNESS_DRY_SECONDS, SWASH_WETNESS_THRESHOLD, SwashBed, SwashBedFunction,
    SwashBedGrid, SwashBedSource, SwashConfig, SwashError, SwashSettings, SwashSim, SwashStats,
    SwashWetnessMask, SwashWetnessSample, swash_strip_overlaps,
};
pub use swash_gpu::{
    SWASH_DRAW_SHADER, SWASH_PASS_NAME, SWASH_SHADER, SwashCost, SwashDrawUniform, SwashGpu, SwashReadback,
};
pub use swell::{Swell, SwellWave};
pub use tincal_physics::{
    ImportWarning, ImportedBody, ImportedHull, ImportedPhysics, MASS_DENSITY_GAP, TincalError,
    WARN_MASS_DENSITY, floats_in_sea, import_str, import_value,
};
pub use wake::{
    MAX_WAKE_PATCHES, WAKE_AMPLITUDE, WAKE_DECAY_SECS, WAKE_MAX_AGE_SECS, WAKE_MAX_SPEED, WAKE_REF_SPEED,
    WAKE_SPACING, WakeField, WakePatch, WakeSample, WakeTrail, should_inject,
};

use regia_app::prelude::*;
use serde::{Deserialize, Serialize};

/// Standard gravity (m/s²), for Manning's equation and the standing-wave length.
pub const GRAVITY: f32 = 9.81;

/// Most water bodies the GPU draws in one frame (uniform array size in `water_body.wgsl`).
pub const MAX_BODIES: usize = 16;

/// Most obstacles the GPU evaluates per frame (uniform array size in `water_body.wgsl`). The host
/// keeps the ones nearest the camera ([`gpu::WaterRenderer::set_bodies`]).
pub const MAX_OBSTACLES: usize = 64;

/// Slowest ribbon speed (m/s) Manning's equation is allowed to give: still pools.
pub const MIN_FLOW_SPEED: f32 = 0.02;

/// Fastest ribbon speed (m/s): a steep mountain chute.
pub const MAX_FLOW_SPEED: f32 = 6.0;

/// Smallest centerline slope used by Manning's equation (a flat reach still drains).
pub const MIN_SLOPE: f32 = 1.0e-4;

/// Steepest centerline slope used by Manning's equation (beyond it the water is a fall).
pub const MAX_SLOPE: f32 = 0.25;

/// Errors from [`WaterBody::validate`].
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum WaterBodyError {
    /// A ribbon needs at least two centerline points.
    #[error("a ribbon needs at least 2 points, got {0}")]
    TooFewPoints(usize),
    /// A point, size or color is NaN or infinite.
    #[error("{0} is not finite")]
    NotFinite(&'static str),
    /// A size that must be positive is not.
    #[error("{0} must be positive")]
    NotPositive(&'static str),
    /// A value is outside its documented range.
    #[error("{name} = {value} is outside {min}..={max}")]
    OutOfRange {
        /// Field name.
        name: &'static str,
        /// The value given.
        value: f32,
        /// Smallest allowed.
        min: f32,
        /// Largest allowed.
        max: f32,
    },
    /// Two consecutive ribbon points sit at the same place.
    #[error("ribbon points {0} and {1} coincide")]
    DuplicatePoint(usize, usize),
    /// A swell holds more waves than [`swell::MAX_SWELL_WAVES`].
    #[error("a swell holds at most {max} waves, got {got}")]
    TooManyWaves {
        /// Waves given.
        got: usize,
        /// Most allowed.
        max: usize,
    },
    /// The swell's fold sum `Σ steepness · k · A` is above [`swell::MAX_FOLD`]: crests would fold
    /// over themselves.
    #[error("swell fold sum {0} is above 1: lower the steepness or the heights")]
    SwellFolds(f32),
    /// A swell was given to a ribbon; only planes carry one.
    #[error("only a plane body carries a swell")]
    SwellNeedsPlane,
    /// An ocean was given to a ribbon; only planes carry one.
    #[error("only a plane body carries an ocean")]
    OceanNeedsPlane,
    /// The ocean's tiles do not fall by at least a factor of two.
    #[error("ocean tiles must run longest first, each at least twice the next")]
    OceanTiles,
    /// The ocean's grid is not 0 (the tier chooses) or one of [`ocean::OCEAN_GRIDS`].
    #[error("ocean grid must be 0 (the tier chooses), 128, 256, 512 or 1024, got {0}")]
    OceanGrid(u32),
    /// `caustics.tier_cost` is `low`: the caustic pass is compiled out of Low (ADR-2432).
    #[error("caustics.tier_cost must be high or ultra: the pass is compiled out of low")]
    CausticsTier,
    /// `caustics.shaft_steps` is not 0 or 8 to 16 (ADR-2432).
    #[error("caustics.shaft_steps must be 0 or 8 to 16, got {0}")]
    ShaftSteps(u32),
    /// An outline lake needs at least three boundary points (ADR-11579).
    #[error("an outline lake needs at least 3 points, got {0}")]
    OutlineTooFewPoints(usize),
    /// An outline lake exceeds [`outline::MAX_OUTLINE_POINTS`] vertices across outer and holes.
    #[error("outline lake has {got} vertices (at most {max})")]
    OutlineTooManyPoints {
        /// Vertices given.
        got: usize,
        /// Most allowed.
        max: usize,
    },
    /// An outline lake exceeds [`outline::MAX_OUTLINE_HOLES`] island holes.
    #[error("outline lake has {got} holes (at most {max})")]
    OutlineTooManyHoles {
        /// Holes given.
        got: usize,
        /// Most allowed.
        max: usize,
    },
    /// An outline lake is degenerate (coincident points, zero area or untriangulable).
    #[error("degenerate lake outline: {0}")]
    OutlineDegenerate(&'static str),
    /// An outline lake's outer boundary crosses or touches itself.
    #[error("lake outline self-intersects")]
    OutlineSelfIntersects,
    /// An island hole of an outline lake is invalid.
    #[error("lake outline hole {index} is invalid: {reason}")]
    OutlineInvalidHole {
        /// Zero-based index of the hole.
        index: usize,
        /// Why it was refused.
        reason: &'static str,
    },
    /// A mesh water body's index list is malformed (ADR-14610).
    #[error("water mesh indices are invalid: {0}")]
    MeshIndices(&'static str),
    /// A mesh water body has nothing to hold water (ADR-14610).
    #[error("degenerate water mesh: {0}")]
    MeshDegenerate(&'static str),
    /// A mesh water body exceeds [`mesh_shape::MAX_MESH_VERTICES`] or
    /// [`mesh_shape::MAX_MESH_TRIANGLES`] (ADR-14610).
    #[error("water mesh has {got} {what} (at most {max})")]
    MeshTooLarge {
        /// `vertices` or `triangles`.
        what: &'static str,
        /// Count given.
        got: usize,
        /// Most allowed.
        max: usize,
    },
}

/// One centerline point of a ribbon water body.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, Reflect)]
pub struct RibbonPoint {
    /// World position of the water surface on the centerline (y is the surface height).
    pub position: [f32; 3],
    /// Water width at this point, bank to bank (m).
    pub width: f32,
    /// Water depth on the centerline (m), used for the flow speed.
    pub depth: f32,
    /// Surface speed on the centerline (m/s). `None`: Manning's equation from the slope, width and
    /// depth ([`manning_speed`]).
    #[serde(default)]
    pub speed: Option<f32>,
}

/// The shape of a water body.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Reflect)]
#[serde(rename_all = "snake_case")]
pub enum WaterShape {
    /// A level surface: a lake, a pond or the sea. The plane is a rectangle the terrain clips.
    Plane {
        /// Center of the rectangle; y is the water level.
        center: [f32; 3],
        /// Half its size along x and z (m).
        half_extent: [f32; 2],
        /// Surface drift (m/s) along x and z; zero for still water.
        #[serde(default)]
        flow: [f32; 2],
    },
    /// A stream or river: a surface that follows its centerline, sloped where the points fall.
    Ribbon {
        /// Centerline points from the source downstream. The water flows from the first to the last.
        points: Vec<RibbonPoint>,
    },
    /// A level lake or pond bounded by a closed horizontal outline and optional island holes
    /// (ADR-11579).
    Outline {
        /// Water surface height (m).
        level: f32,
        /// Closed outer shoreline in world `(x, z)` coordinates (m), at least 3 vertices, non-self-intersecting.
        outline: Vec<[f32; 2]>,
        /// Optional island holes inside the outer shoreline, each a closed `(x, z)` ring.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        holes: Vec<Vec<[f32; 2]>>,
        /// Surface drift (m/s) along x and z; zero for still water.
        #[serde(default)]
        flow: [f32; 2],
    },
    /// Any surface given as triangles in world space (ADR-14610): a modeled river, a cave pool,
    /// disconnected pieces, a surface with holes, a displaced surface. A point is on the water
    /// when its plan `(x, z)` lies in a triangle's plan projection; where triangles overlap the
    /// highest answers. Drawn from both sides.
    Mesh {
        /// Surface vertices in world space, with optional per-vertex flow and depth.
        vertices: Vec<WaterMeshVertex>,
        /// Triangle list: three indices into `vertices` per triangle, either winding.
        indices: Vec<u32>,
    },
}

/// How a body of water looks. Absorption and scattering are per meter of water crossed.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, Reflect)]
#[serde(default)]
pub struct WaterLook {
    /// Beer–Lambert absorption coefficient per channel (1/m). Pure water absorbs red most.
    pub absorption: [f32; 3],
    /// Scattering coefficient (1/m): how fast suspended matter turns the body opaque.
    pub scattering: f32,
    /// Color of the light scattered back by suspended matter (linear albedo, 0..1).
    pub scatter_color: [f32; 3],
    /// Surface roughness (GGX alpha is its square), 0.02..=1.
    pub roughness: f32,
    /// Ripple slope scale; 1 is the default chop, 0 is a mirror.
    pub normal_strength: f32,
    /// Ripple tile length (m): the wavelength of the finest ripple scale is about 1/8 of it.
    pub ripple_scale: f32,
    /// Screen-space refraction strength, 0..=1: High and Ultra always, Low with
    /// [`Self::low_refraction`] on.
    pub refraction: f32,
    /// Low tier: refract what lies under the surface with one screen-space offset tap of the
    /// scene copy, the offset the surface normal scaled by [`Self::refraction`] (ADR-14609). Off
    /// by default (Low blends without a scene copy) and left out of a save while it is; High and
    /// Ultra refract regardless.
    #[serde(skip_serializing_if = "is_false")]
    pub low_refraction: bool,
    /// Height above the water a bank stays wet (m).
    pub wet_height: f32,
    /// Width of the wet band beside a ribbon (m).
    pub wet_width: f32,
    /// How much darker a wet bank is (0 none, 1 black).
    pub wet_darkening: f32,
    /// Whitewater intensity around obstacles, 0..=4.
    pub foam: f32,
    /// Scale on the sun glint (1 is physical).
    pub glint: f32,
    /// Sub-pixel sun glitter (ADR-16306, ADR-16318, ADR-16468): the Cox–Munk slope distribution
    /// spreads the sun's reflection into the long glitter path, and Poisson sparks over
    /// world-space cells add the discrete shimmer. 0 draws none. [`Self::ocean`] and
    /// [`Self::lake`] start at 0.25; [`Self::clear_stream`] and [`Default`] stay at 0 (a stream
    /// or a river). A strength scales the glitter's share, added to the GGX glint on the High
    /// and Ultra tiers only (the Low tier skips it entirely). An explicit value, including 0,
    /// is what is stored and drawn.
    pub glitter: f32,
    /// Caustics on what lies below the surface and sun shafts under it (ADR-2432). Off by
    /// default and left out of a save while it is.
    #[serde(skip_serializing_if = "WaterCaustics::is_default")]
    pub caustics: WaterCaustics,
    /// Draw the body as lava (ADR-14606): opaque, self-lit molten rock with drifting crust, and
    /// none of the water's optics. `None` (the default, left out of a save) is water.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lava: Option<LavaLook>,
}

#[allow(clippy::trivially_copy_pass_by_ref)] // serde's `skip_serializing_if` passes a reference
fn is_false(value: &bool) -> bool {
    !*value
}

impl Default for WaterLook {
    fn default() -> Self {
        Self::clear_stream()
    }
}

impl WaterLook {
    /// Applies fitted spectral absorption and scattering (`regia_render::WaterOptics`) onto this
    /// look so surface rendering, refraction, underside and underwater medium share the same water
    /// color. Existing defaults (`WaterLook::default()`) are untouched unless this is called.
    pub fn apply_optics(&mut self, optics: regia_render::WaterOptics) {
        self.absorption = optics.absorption;
        let peak = optics.scattering[0]
            .max(optics.scattering[1])
            .max(optics.scattering[2]);
        self.scattering = peak.clamp(0.0, 4.0);
        if peak > 1e-5 {
            self.scatter_color = [
                (optics.scattering[0] / peak).clamp(0.0, 1.0),
                (optics.scattering[1] / peak).clamp(0.0, 1.0),
                (optics.scattering[2] / peak).clamp(0.0, 1.0),
            ];
        } else {
            self.scatter_color = [0.0; 3];
        }
    }

    /// Builds a look from fitted spectral optics (Swash D2, ADR-16507), keeping surface roughness,
    /// ripples and refraction at clean open-water defaults.
    #[must_use]
    pub fn from_optics(optics: regia_render::WaterOptics) -> Self {
        let mut look = Self::clear_stream();
        look.apply_optics(optics);
        look
    }

    /// Builds a look from a fitted [`regia_render::WaterOpticsPreset`] and clarity (`0.0..=1.0`).
    #[must_use]
    pub fn from_optics_preset(preset: regia_render::WaterOpticsPreset, clarity: f32) -> Self {
        Self::from_optics(regia_render::water_optics(preset, clarity))
    }

    /// A clear mountain stream over pebbles: little scattering, a faint brown-green tint.
    #[must_use]
    pub fn clear_stream() -> Self {
        Self {
            // Pope & Fry (1997) pure-water absorption is about 0.35, 0.06 and 0.015 1/m at 650,
            // 550 and 450 nm; stream water carries some humic matter, which absorbs blue.
            absorption: [0.3, 0.1, 0.09],
            scattering: 0.05,
            scatter_color: [0.28, 0.3, 0.24],
            roughness: 0.06,
            normal_strength: 1.0,
            ripple_scale: 1.5,
            refraction: 0.6,
            wet_height: 0.12,
            wet_width: 0.6,
            wet_darkening: 0.45,
            foam: 1.0,
            glint: 1.0,
            glitter: 0.0,
            low_refraction: false,
            caustics: WaterCaustics::default(),
            lava: None,
        }
    }

    /// A lake: deeper green-blue body, broader ripples. Sun glitter starts at 0.25 (ADR-16468).
    #[must_use]
    pub fn lake() -> Self {
        Self {
            absorption: [0.5, 0.18, 0.16],
            scattering: 0.25,
            scatter_color: [0.12, 0.3, 0.3],
            roughness: 0.05,
            normal_strength: 0.7,
            ripple_scale: 6.0,
            refraction: 0.5,
            wet_height: 0.08,
            wet_width: 1.5,
            wet_darkening: 0.4,
            foam: 0.5,
            glint: 1.0,
            glitter: 0.25,
            low_refraction: false,
            caustics: WaterCaustics::default(),
            lava: None,
        }
    }

    /// A sheltered sandy cove: turquoise over shallow sand, deep blue past the reef.
    ///
    /// The colour is the Beer–Lambert of [`Self::absorption`] and [`Self::scattering`], not a
    /// painted tint. A thin column (centimetres deep) keeps the bed nearly unchanged; a path of
    /// half a metre adds a light turquoise tint over sand; depths of 5 m and beyond swallow red
    /// and reach deep cove blue. `wet_width` is kept narrow (`0.8` m) so shoreline foam stays near
    /// the waterline instead of blanketing shallow flats. [`Self::clear_stream`], [`Self::lake`]
    /// and [`Self::ocean`] are unchanged.
    #[must_use]
    pub fn cove() -> Self {
        Self {
            absorption: [0.45, 0.06, 0.02],
            scattering: 0.04,
            scatter_color: [0.05, 0.38, 0.45],
            roughness: 0.05,
            ripple_scale: 12.0,
            wet_width: 0.8,
            foam: 0.7,
            ..Self::ocean()
        }
    }

    /// Two-way optical path (m) through a water column `depth_m` deep viewed at surface cosine
    /// `cos_view`, mirroring `water_body.wgsl` (`path = depth / max(cos_t, 0.2) + depth`, capped
    /// at `1e4`, zero at non-positive depth).
    #[must_use]
    pub fn optical_path(&self, depth_m: f32, cos_view: f32) -> f32 {
        let d = if depth_m.is_finite() {
            depth_m.max(0.0)
        } else {
            0.0
        };
        if d <= 0.0 {
            return 0.0;
        }
        let cos_v = if cos_view.is_finite() {
            cos_view.clamp(1.0e-3, 1.0)
        } else {
            1.0
        };
        let ior = crate::water::WATER_IOR;
        let cos_t = (1.0 - (1.0 - cos_v * cos_v) / (ior * ior)).max(0.0).sqrt();
        (d / cos_t.max(0.2) + d).min(1.0e4)
    }

    /// Per-channel Beer–Lambert transmittance `exp(-(absorption + scattering) * path)` through a
    /// water column `depth_m` deep viewed at cosine `cos_view`, mirroring `water_body.wgsl`.
    #[must_use]
    pub fn transmittance(&self, depth_m: f32, cos_view: f32) -> [f32; 3] {
        let path = self.optical_path(depth_m, cos_view);
        let s = self.scattering.max(0.0);
        [0, 1, 2].map(|c| (-((self.absorption[c].max(0.0) + s) * path)).exp())
    }

    /// Homogeneous single-scattering reflectance of the water column (`scatter_color * (sigma_s /
    /// sigma_t) * (1 - transmittance)`), scaling with optical thickness so zero depth adds zero
    /// veil (ADR-16552).
    #[must_use]
    pub fn column_inscatter(&self, depth_m: f32, cos_view: f32) -> [f32; 3] {
        let trans = self.transmittance(depth_m, cos_view);
        let s = self.scattering.max(0.0);
        [0, 1, 2].map(|c| {
            let sigma_t = (self.absorption[c].max(0.0) + s).max(1.0e-4);
            self.scatter_color[c] * (s / sigma_t) * (1.0 - trans[c])
        })
    }

    /// Transmitted bed colour plus column in-scatter (`bed_albedo * transmittance + inscatter`)
    /// for unit surface irradiance, matching the `(1 - f)` underwater term of `water_body.wgsl`
    /// without sediment tint (ADR-16552).
    #[must_use]
    pub fn transmitted_bed(&self, bed_albedo: [f32; 3], depth_m: f32, cos_view: f32) -> [f32; 3] {
        let trans = self.transmittance(depth_m, cos_view);
        let inscatter = self.column_inscatter(depth_m, cos_view);
        [0, 1, 2].map(|c| bed_albedo[c] * trans[c] + inscatter[c])
    }

    /// Open sea: blue body, longer ripples. Sun glitter starts at 0.25 (ADR-16468).
    #[must_use]
    pub fn ocean() -> Self {
        Self {
            absorption: [0.42, 0.07, 0.03],
            scattering: 0.12,
            scatter_color: [0.05, 0.22, 0.32],
            roughness: 0.07,
            normal_strength: 1.0,
            ripple_scale: 18.0,
            refraction: 0.4,
            wet_height: 0.3,
            wet_width: 3.0,
            wet_darkening: 0.4,
            foam: 0.5,
            glint: 1.0,
            glitter: 0.25,
            low_refraction: false,
            caustics: WaterCaustics::default(),
            lava: None,
        }
    }

    /// A lava body with `lava`'s molten look (ADR-14606). The water fields keep their
    /// [`Self::clear_stream`] values; the lava draw does not read them.
    #[must_use]
    pub fn lava(lava: LavaLook) -> Self {
        Self {
            lava: Some(lava),
            ..Self::clear_stream()
        }
    }

    /// `true` when the body draws as lava.
    #[must_use]
    pub fn is_lava(&self) -> bool {
        self.lava.is_some()
    }

    /// Checks every field is finite and inside its range.
    ///
    /// # Errors
    ///
    /// The first field that is not.
    pub fn validate(&self) -> Result<(), WaterBodyError> {
        for (name, v) in [
            ("look.absorption", self.absorption),
            ("look.scatter_color", self.scatter_color),
        ] {
            for c in v {
                range(name, c, 0.0, if name == "look.absorption" { 100.0 } else { 1.0 })?;
            }
        }
        range("look.scattering", self.scattering, 0.0, 100.0)?;
        range("look.roughness", self.roughness, 0.02, 1.0)?;
        range("look.normal_strength", self.normal_strength, 0.0, 8.0)?;
        range("look.ripple_scale", self.ripple_scale, 0.1, 1000.0)?;
        range("look.refraction", self.refraction, 0.0, 1.0)?;
        range("look.wet_height", self.wet_height, 0.0, 10.0)?;
        range("look.wet_width", self.wet_width, 0.0, 50.0)?;
        range("look.wet_darkening", self.wet_darkening, 0.0, 1.0)?;
        range("look.foam", self.foam, 0.0, 4.0)?;
        range("look.glint", self.glint, 0.0, 8.0)?;
        range("look.glitter", self.glitter, 0.0, 8.0)?;
        self.caustics.validate()?;
        if let Some(lava) = &self.lava {
            lava.validate()?;
        }
        Ok(())
    }
}

/// A rock or post that breaks the flow: the surface stands in waves upstream of it and trails a
/// V-shaped wake downstream. Applies to every body it sits in.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, Reflect)]
pub struct WaterObstacle {
    /// World position; x and z place it (y is ignored).
    pub position: [f32; 3],
    /// Radius at the waterline (m).
    pub radius: f32,
    /// Wave height scale, 0..=4 (1 is the velocity head `v² / 2g`).
    #[serde(default = "one")]
    pub strength: f32,
}

fn one() -> f32 {
    1.0
}

/// A thin shelf of ice along the edges, where the water is shallow and slow.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, Reflect)]
#[serde(default)]
pub struct IceShelf {
    /// How far the shelf reaches in from a ribbon's bank (m).
    pub width: f32,
    /// Water shallower than this freezes on a plane or a ribbon (m).
    pub max_depth: f32,
    /// Ice albedo (linear).
    pub color: [f32; 3],
    /// How much of the bed shows through the ice, 0..=1.
    pub clarity: f32,
}

impl Default for IceShelf {
    fn default() -> Self {
        Self {
            width: 0.35,
            max_depth: 0.06,
            color: [0.7, 0.75, 0.8],
            clarity: 0.55,
        }
    }
}

impl IceShelf {
    /// Checks every field is finite and inside its range.
    ///
    /// # Errors
    ///
    /// The first field that is not.
    pub fn validate(&self) -> Result<(), WaterBodyError> {
        range("ice.width", self.width, 0.0, 100.0)?;
        range("ice.max_depth", self.max_depth, 0.0, 10.0)?;
        for c in self.color {
            range("ice.color", c, 0.0, 1.0)?;
        }
        range("ice.clarity", self.clarity, 0.0, 1.0)
    }
}

/// A body of water drawn by the runtime frame (ADR-1399). Its shape is in world space; it is a
/// reflected scene component (scene format v16, ADR-12507), so a level saves the bodies placed in
/// the editor. The default is a still 10 x 10 m plane at the world origin with the default
/// [`WaterLook`].
#[derive(Component, Debug, Clone, PartialEq, Serialize, Deserialize, Reflect)]
#[reflect(Component, Default, Clone)]
pub struct WaterBody {
    /// Plane, ribbon, outline or mesh.
    pub shape: WaterShape,
    /// Optics and surface.
    #[serde(default)]
    pub look: WaterLook,
    /// Obstacles that raise standing waves.
    #[serde(default)]
    pub obstacles: Vec<WaterObstacle>,
    /// Optional ice along the edges.
    #[serde(default)]
    pub ice: Option<IceShelf>,
    /// Manning roughness coefficient of the channel for [`manning_speed`] (0.03 for a clean
    /// natural stream, 0.05 for a weedy or bouldery one).
    #[serde(default = "default_manning")]
    pub manning_n: f32,
    /// Trochoidal swell of a plane or outline lake (ADR-1620, ADR-17351).
    #[serde(default)]
    pub swell: Option<Swell>,
    /// FFT ocean of a plane or outline lake (ADR-1969, ADR-17351), drawn on High and Ultra and
    /// blended into the swell near a shore.
    #[serde(default)]
    pub ocean: Option<FftOcean>,
    /// The ocean set aside by [`Self::set_wave_mode`] while the body runs its swell.
    /// The spectrum becomes active again with [`WaveMode::Fft`] (ADR-2126).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parked_ocean: Option<FftOcean>,
    /// Pins this body's tier (ADR-14609): `None` (the default) follows the renderer's tier, a tier
    /// draws this body at that tier whatever the renderer's is ([`Self::drawn_tier`]). Left out
    /// of a save while `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier: Option<WaterTier>,
}

fn default_manning() -> f32 {
    0.035
}

/// Half the side of the default [`WaterBody`] plane (m).
pub const DEFAULT_WATER_HALF_EXTENT: f32 = 5.0;

impl Default for WaterBody {
    fn default() -> Self {
        Self::plane([0.0; 3], [DEFAULT_WATER_HALF_EXTENT; 2], WaterLook::default())
    }
}

#[cfg(test)]
thread_local! {
    /// How many times [`WaterBody::surface_on`] ran on this thread (unit tests). Per thread on
    /// purpose: the harness runs the binary's tests in parallel, and a process-wide counter also
    /// counted the calls of every test beside the one that reads it (it read 11 for 1 once in a
    /// loaded run).
    #[cfg_attr(
        target_os = "android",
        expect(
            clippy::missing_const_for_thread_local,
            reason = "ADR-12692: Clippy #13422 misreads Android's const TLS expansion"
        )
    )]
    pub(crate) static SURFACE_ON_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn mesh_bed(field: &ShoreField, x: f32, y: f32, z: f32) -> Option<ShoreSample> {
    let mut bed = field.sample(x, z)?;
    bed.depth += y - field.level;
    Some(bed)
}

/// The rest domain shared by plane and outline waves. A polygon's shoreline is fixed.
#[derive(Clone, Copy)]
struct WavePlane {
    center: [f32; 3],
    half_extent: [f32; 2],
    flow: [f32; 2],
    fixed_edge: bool,
}

impl WavePlane {
    fn rest(
        self,
        x: f32,
        z: f32,
        sample: impl Fn([f32; 2]) -> swell::SwellSample,
    ) -> Option<([f32; 2], f32)> {
        if self.fixed_edge {
            return Some(([x, z], 0.0));
        }
        let (rest, miss) = swell::rest_point_by(x, z, sample);
        ((rest[0] - self.center[0]).abs() <= self.half_extent[0]
            && (rest[1] - self.center[2]).abs() <= self.half_extent[1])
            .then_some((rest, miss))
    }
}

impl WaterBody {
    /// The tier this body draws at while the renderer runs `tier`: its pin ([`Self::tier`]),
    /// else `tier`.
    #[must_use]
    pub fn drawn_tier(&self, tier: WaterTier) -> WaterTier {
        self.tier.unwrap_or(tier)
    }

    /// Whether this body takes the Low tier's one-tap refraction while the renderer runs `tier`:
    /// it draws at Low and its look asks for a refraction above 0.
    #[must_use]
    pub fn low_refraction_at(&self, tier: WaterTier) -> bool {
        self.drawn_tier(tier) == WaterTier::Low && self.look.low_refraction && self.look.refraction > 0.0
    }

    /// Whether this body reads the frame's scene copy while the renderer runs `tier`: it
    /// composites (High, Ultra) or takes the Low one-tap refraction.
    #[must_use]
    pub fn reads_scene_at(&self, tier: WaterTier) -> bool {
        self.drawn_tier(tier).composites() || self.low_refraction_at(tier)
    }

    /// Derives a planar reflection plane for this water body (plane, outline, level or gently
    /// sloped ribbon stream, or triangle mesh) as viewed from `eye`. Returns `None` for lava or
    /// surfaces steeper than 60 degrees (ADR-15932).
    #[must_use]
    pub fn reflection_plane_for(&self, eye: [f32; 3]) -> Option<regia_render::ReflectionPlane> {
        reflection::water_reflection_plane(self, eye, [0.0; 3])
    }

    /// Derives a [`regia_render::PlanarReflectionRequest`] for this water body as viewed from
    /// `eye`, using `settings` (ADR-15932).
    #[must_use]
    pub fn reflection_request_for(
        &self,
        id: u64,
        eye: [f32; 3],
        settings: regia_render::PlanarReflectionSettings,
    ) -> Option<regia_render::PlanarReflectionRequest> {
        reflection::water_reflection_request(self, id, eye, [0.0; 3], settings)
    }

    /// A still lake or the sea: a level rectangle.
    #[must_use]
    pub fn plane(center: [f32; 3], half_extent: [f32; 2], look: WaterLook) -> Self {
        Self {
            shape: WaterShape::Plane {
                center,
                half_extent,
                flow: [0.0, 0.0],
            },
            look,
            obstacles: Vec::new(),
            ice: None,
            manning_n: default_manning(),
            swell: None,
            ocean: None,
            parked_ocean: None,
            tier: None,
        }
    }

    /// A stream along `points`, flowing from the first point to the last.
    #[must_use]
    pub fn ribbon(points: Vec<RibbonPoint>, look: WaterLook) -> Self {
        Self {
            shape: WaterShape::Ribbon { points },
            look,
            obstacles: Vec::new(),
            ice: None,
            manning_n: default_manning(),
            swell: None,
            ocean: None,
            parked_ocean: None,
            tier: None,
        }
    }

    /// A level lake or pond bounded by a closed horizontal outline (ADR-11579).
    #[must_use]
    pub fn outline(level: f32, outline: Vec<[f32; 2]>, look: WaterLook) -> Self {
        Self::outline_with_holes(level, outline, Vec::new(), look)
    }

    /// A level lake or pond bounded by a closed outer outline and optional island `holes`
    /// (ADR-11579).
    #[must_use]
    pub fn outline_with_holes(
        level: f32,
        outline: Vec<[f32; 2]>,
        holes: Vec<Vec<[f32; 2]>>,
        look: WaterLook,
    ) -> Self {
        Self {
            shape: WaterShape::Outline {
                level,
                outline,
                holes,
                flow: [0.0, 0.0],
            },
            look,
            obstacles: Vec::new(),
            ice: None,
            manning_n: default_manning(),
            swell: None,
            ocean: None,
            parked_ocean: None,
            tier: None,
        }
    }

    /// A body shaped by a triangle mesh (ADR-14610): `vertices` in the mesh's own space, moved to
    /// world space by `transform` ([`WaterMeshVertex::transformed`]), and a triangle list of
    /// `indices`. Holes, disconnected pieces and either winding are kept as given.
    ///
    /// # Errors
    ///
    /// The first problem [`Self::validate`] finds in the moved mesh or the look.
    pub fn mesh(
        vertices: Vec<WaterMeshVertex>,
        indices: Vec<u32>,
        transform: regia_core::glam::Mat4,
        look: WaterLook,
    ) -> Result<Self, WaterBodyError> {
        let vertices = if transform == regia_core::glam::Mat4::IDENTITY {
            vertices
        } else {
            vertices.into_iter().map(|v| v.transformed(&transform)).collect()
        };
        let body = Self {
            shape: WaterShape::Mesh { vertices, indices },
            look,
            obstacles: Vec::new(),
            ice: None,
            manning_n: default_manning(),
            swell: None,
            ocean: None,
            parked_ocean: None,
            tier: None,
        };
        body.validate()?;
        Ok(body)
    }

    /// Replaces the shape with the world-space triangle mesh `vertices` and `indices`, for a
    /// surface displaced each tick; queries and the next upload follow it (ADR-14610). The look,
    /// obstacles and ice are kept. On an error the body is unchanged.
    ///
    /// # Errors
    ///
    /// The first problem in the mesh, or [`WaterBodyError::SwellNeedsPlane`] /
    /// [`WaterBodyError::OceanNeedsPlane`] when the body carries a swell or an ocean.
    pub fn set_surface_mesh(
        &mut self,
        vertices: Vec<WaterMeshVertex>,
        indices: Vec<u32>,
    ) -> Result<(), WaterBodyError> {
        mesh_shape::validate_mesh(&vertices, &indices)?;
        if self.swell.is_some() {
            return Err(WaterBodyError::SwellNeedsPlane);
        }
        if self.ocean.is_some() {
            return Err(WaterBodyError::OceanNeedsPlane);
        }
        self.shape = WaterShape::Mesh { vertices, indices };
        Ok(())
    }

    /// Checks the shape, the look, the obstacles and the ice under the original plane-only
    /// wave contract. Use [`Self::validate_for_surface`] for the current renderer and queries.
    ///
    /// # Errors
    ///
    /// The first problem found.
    pub fn validate(&self) -> Result<(), WaterBodyError> {
        self.validate_shape(false)
    }

    /// Checks a body for the surface query and renderer, including waves on outline lakes.
    ///
    /// # Errors
    ///
    /// Returns the first invalid shape, appearance or wave parameter.
    pub fn validate_for_surface(&self) -> Result<(), WaterBodyError> {
        self.validate_shape(true)
    }

    fn validate_shape(&self, outline_waves: bool) -> Result<(), WaterBodyError> {
        match &self.shape {
            WaterShape::Plane {
                center,
                half_extent,
                flow,
            } => {
                finite3("plane.center", *center)?;
                for e in half_extent {
                    if !e.is_finite() {
                        return Err(WaterBodyError::NotFinite("plane.half_extent"));
                    }
                    if *e <= 0.0 {
                        return Err(WaterBodyError::NotPositive("plane.half_extent"));
                    }
                }
                for f in flow {
                    range("plane.flow", *f, -MAX_FLOW_SPEED, MAX_FLOW_SPEED)?;
                }
            }
            WaterShape::Ribbon { points } => {
                if points.len() < 2 {
                    return Err(WaterBodyError::TooFewPoints(points.len()));
                }
                for (i, p) in points.iter().enumerate() {
                    finite3("ribbon.position", p.position)?;
                    range("ribbon.width", p.width, 0.01, 10_000.0)?;
                    range("ribbon.depth", p.depth, 0.0, 1_000.0)?;
                    if let Some(speed) = p.speed {
                        range("ribbon.speed", speed, 0.0, MAX_FLOW_SPEED)?;
                    }
                    if i > 0 {
                        let a = points[i - 1].position;
                        let dx = p.position[0] - a[0];
                        let dz = p.position[2] - a[2];
                        if dx * dx + dz * dz < 1.0e-8 {
                            return Err(WaterBodyError::DuplicatePoint(i - 1, i));
                        }
                    }
                }
            }
            WaterShape::Outline {
                level,
                outline,
                holes,
                flow,
            } => {
                if !level.is_finite() {
                    return Err(WaterBodyError::NotFinite("outline.level"));
                }
                for f in flow {
                    range("outline.flow", *f, -MAX_FLOW_SPEED, MAX_FLOW_SPEED)?;
                }
                outline::validate_outline(outline, holes)?;
            }
            WaterShape::Mesh { vertices, indices } => {
                mesh_shape::validate_mesh(vertices, indices)?;
            }
        }
        self.look.validate()?;
        for o in &self.obstacles {
            finite3("obstacle.position", o.position)?;
            range("obstacle.radius", o.radius, 0.01, 100.0)?;
            range("obstacle.strength", o.strength, 0.0, 4.0)?;
        }
        if let Some(ice) = &self.ice {
            ice.validate()?;
        }
        let waves = matches!(self.shape, WaterShape::Plane { .. })
            || (outline_waves && matches!(self.shape, WaterShape::Outline { .. }));
        if let Some(swell) = &self.swell {
            if !waves {
                return Err(WaterBodyError::SwellNeedsPlane);
            }
            swell.validate()?;
        }
        if let Some(ocean) = &self.ocean {
            if !waves {
                return Err(WaterBodyError::OceanNeedsPlane);
            }
            ocean.validate()?;
        }
        range("manning_n", self.manning_n, 0.005, 0.5)
    }

    fn wave_plane(&self) -> Option<WavePlane> {
        match &self.shape {
            WaterShape::Plane {
                center,
                half_extent,
                flow,
            } => Some(WavePlane {
                center: *center,
                half_extent: *half_extent,
                flow: *flow,
                fixed_edge: false,
            }),
            WaterShape::Outline {
                level, outline, flow, ..
            } => {
                let [x, z, u, v] = outline::outline_bounds_xz(outline)?;
                Some(WavePlane {
                    center: [0.5 * (x + u), *level, 0.5 * (z + v)],
                    half_extent: [0.5 * (u - x), 0.5 * (v - z)],
                    flow: *flow,
                    fixed_edge: true,
                })
            }
            _ => None,
        }
    }

    /// The non-empty [`Swell`] on a plane or outline lake.
    #[must_use]
    pub fn active_swell(&self) -> Option<&Swell> {
        match (&self.shape, &self.swell) {
            (WaterShape::Plane { .. } | WaterShape::Outline { .. }, Some(swell))
                if !swell.waves.is_empty() =>
            {
                Some(swell)
            }
            _ => None,
        }
    }

    /// The visible surface at world `(x, z)` at the clock's tick: `None` outside the body.
    ///
    /// On a swell plane the rest point under `(x, z)` is found by [`swell::INVERSE_ITERATIONS`]
    /// Newton steps, so the height is the displaced surface's there (every wave, whatever the
    /// tier draws); the body holds the point when its rest point is inside the rectangle. A level
    /// plane answers its level; a ribbon its sloped surface ([`Self::probe`]) with the normal of
    /// that slope.
    #[must_use]
    pub fn surface(&self, x: f32, z: f32, clock: &WaterClock) -> Option<WaterSurface> {
        self.surface_on(x, z, clock, None)
    }

    /// [`Self::surface`] over a baked bed (spec 87 § 3): with `shore`, a plane's swell is shoaled
    /// and capped by the depth at each rest point, a point whose bed is above the level misses
    /// (dry land), and the answer carries the depth, the shoreline distance, the breaker foam
    /// and the shore foam. A ribbon uses its banks. A mesh uses the bed under its actual
    /// triangle height, falling back to vertex depth outside the field.
    #[must_use]
    pub fn surface_on(
        &self,
        x: f32,
        z: f32,
        clock: &WaterClock,
        shore: Option<&ShoreField>,
    ) -> Option<WaterSurface> {
        self.surface_bed(x, z, clock, query::ShoreMode::Shoal.bed(shore))
    }

    fn surface_bed(
        &self,
        x: f32,
        z: f32,
        clock: &WaterClock,
        query: query::BedQuery<'_>,
    ) -> Option<WaterSurface> {
        let shore = query.field;
        #[cfg(test)]
        SURFACE_ON_CALLS.with(|calls| calls.set(calls.get() + 1));
        let plane_shore = if matches!(self.shape, WaterShape::Plane { .. } | WaterShape::Outline { .. }) {
            shore
        } else {
            None
        };
        if let WaterShape::Outline { outline, holes, .. } = &self.shape
            && (self.active_ocean().is_some() || self.active_swell().is_some())
            && !outline::contains(outline, holes, x, z)
        {
            return None;
        }
        if let Some(ocean) = self.active_ocean() {
            return self.ocean_surface(ocean, x, z, clock, query);
        }
        if let Some(swell) = self.active_swell() {
            let plane = self.wave_plane()?;
            let WavePlane {
                center,
                half_extent,
                flow,
                ..
            } = plane;
            let grow = if plane_shore.is_some() {
                shore::SHOAL_MAX
            } else {
                1.0
            };
            let shift = swell.max_shift() * grow;
            let pad = 1.0e-3;
            // No rest point inside the rectangle can reach a query this far out.
            if (x - center[0]).abs() > half_extent[0] + shift + pad
                || (z - center[2]).abs() > half_extent[1] + shift + pad
            {
                return None;
            }
            let instant = swell.instant(clock.seconds(), [f64::from(x), f64::from(z)], usize::MAX);
            let (rest, miss) = plane.rest(x, z, |r| instant.sample_bed(r, query.at(r)).0)?;
            let (sample, ratio) = instant.sample_bed(rest, query.at(rest));
            let sample = sample.on_plane(plane.fixed_edge);
            let under = self.wet_bed(query, rest, [x, z], sample.offset[1])?;
            let v = sample.velocity;
            return Some(WaterSurface {
                height: center[1] + sample.offset[1],
                normal: sample.normal(),
                velocity: [v[0] + flow[0], v[1], v[2] + flow[1]],
                crest_foam: instant.foam_at(&sample),
                rest,
                miss,
                depth: under.map(|b| b.depth),
                shore_distance: self.shore_distance(under, x, z),
                breaking: if under.is_some() {
                    shore::breaker_foam(ratio)
                } else {
                    0.0
                },
                shore_foam: under.map_or(0.0, |b| {
                    shore::shore_foam(b.distance.max(0.0), self.look.wet_width)
                }),
            });
        }
        if matches!(self.shape, WaterShape::Ribbon { .. }) {
            // One walk: the normal is the winning segment's slope. A joint used to take a
            // finite difference that straddled both segments.
            let (p, normal) = self.ribbon_at(x, z)?;
            return Some(WaterSurface {
                height: p.surface_height,
                normal,
                velocity: [p.flow[0], 0.0, p.flow[1]],
                crest_foam: 0.0,
                rest: [x, z],
                miss: 0.0,
                depth: p.depth,
                shore_distance: Some(p.half_width - p.lateral.abs()),
                breaking: 0.0,
                shore_foam: 0.0,
            });
        }
        if let WaterShape::Mesh { vertices, indices } = &self.shape {
            let m = mesh_shape::sample(vertices, indices, x, z)?;
            let bed = shore.and_then(|field| mesh_bed(field, x, m.height + query.lift, z));
            if bed.is_some_and(|b| b.depth <= 0.0) {
                return None;
            }
            return Some(WaterSurface {
                height: m.height,
                normal: m.normal,
                velocity: [m.flow[0], 0.0, m.flow[1]],
                crest_foam: 0.0,
                rest: [x, z],
                miss: 0.0,
                depth: bed.map(|b| b.depth).or(m.depth),
                shore_distance: bed.map(|b| b.distance.max(0.0)),
                breaking: 0.0,
                shore_foam: bed.map_or(0.0, |b| {
                    shore::shore_foam(b.distance.max(0.0), self.look.wet_width)
                }),
            });
        }
        let p = self.column_at(x, z)?;
        let under = plane_shore.and_then(|_| query.under(x, z));
        if under.is_some_and(|b| b.depth <= 0.0) {
            return None;
        }
        let depth = under.map(|b| b.depth);
        let shore_distance = self.shore_distance(under, x, z);
        Some(WaterSurface {
            height: p.surface_height,
            normal: [0.0, 1.0, 0.0],
            velocity: [p.flow[0], 0.0, p.flow[1]],
            crest_foam: 0.0,
            rest: [x, z],
            miss: 0.0,
            depth,
            shore_distance,
            breaking: 0.0,
            shore_foam: under.map_or(0.0, |b| {
                shore::shore_foam(b.distance.max(0.0), self.look.wet_width)
            }),
        })
    }

    /// The first point where the ray from `origin` along `direction` (any length) crosses this
    /// body's surface within `max_distance` meters (at most [`swell::MAX_RAY_DISTANCE`]), at the
    /// clock's tick; `None` when it does not.
    ///
    /// The ray is clipped to the body's box (its rectangle or the ribbon's bounds, between the
    /// lowest trough and the highest crest), marched in [`swell::RAY_MARCH_STEPS`] equal steps on
    /// the height above the surface, and the first sign change is bisected
    /// [`swell::RAY_BISECTIONS`] times. A crest thinner than one step can be stepped over on a
    /// long grazing ray; [`WaterHit::step`] says how long the step was. A mesh body is not
    /// marched: the ray meets the top sheet of its triangles exactly, and `step` is 0.
    #[must_use]
    pub fn raycast(
        &self,
        origin: [f32; 3],
        direction: [f32; 3],
        max_distance: f32,
        clock: &WaterClock,
    ) -> Option<WaterHit> {
        self.raycast_on(origin, direction, max_distance, clock, None)
    }

    fn shore_distance(&self, under: Option<ShoreSample>, x: f32, z: f32) -> Option<f32> {
        let baked = under.map(|b| b.distance.max(0.0));
        if let WaterShape::Outline { outline, holes, .. } = &self.shape {
            let d = outline::distance_to_boundary(outline, holes, x, z);
            Some(baked.map_or(d, |b| b.min(d)))
        } else {
            baked
        }
    }

    /// A turned crest can wet sand or leave it bare. Compare the surface to the bed
    /// directly below its displaced position. Shoaling alone uses the rest depth.
    fn wet_bed(
        &self,
        query: query::BedQuery<'_>,
        rest: [f32; 2],
        world: [f32; 2],
        rise: f32,
    ) -> Option<Option<ShoreSample>> {
        let [x, z] = if query.turn { world } else { rest };
        let mut under = query.under(x, z);
        if let Some(b) = &mut under {
            if query.turn {
                b.depth += rise;
            }
            if b.depth <= 0.0 {
                return None;
            }
        }
        Some(under)
    }

    /// [`Self::raycast`] against the surface [`Self::surface_on`] answers over `shore` (shoaled
    /// waves; no hit over dry land).
    #[must_use]
    pub fn raycast_on(
        &self,
        origin: [f32; 3],
        direction: [f32; 3],
        max_distance: f32,
        clock: &WaterClock,
        shore: Option<&ShoreField>,
    ) -> Option<WaterHit> {
        self.raycast_bed(
            origin,
            direction,
            max_distance,
            clock,
            query::ShoreMode::Shoal.bed(shore),
        )
    }

    fn raycast_bed(
        &self,
        origin: [f32; 3],
        direction: [f32; 3],
        max_distance: f32,
        clock: &WaterClock,
        query: query::BedQuery<'_>,
    ) -> Option<WaterHit> {
        let shore = query.field;
        let len = (direction[0].powi(2) + direction[1].powi(2) + direction[2].powi(2)).sqrt();
        if !(len.is_finite() && len > 1.0e-9) || !origin.iter().all(|c| c.is_finite()) {
            return None;
        }
        let dir = [direction[0] / len, direction[1] / len, direction[2] / len];
        let max_distance = if max_distance.is_finite() {
            max_distance.clamp(0.0, swell::MAX_RAY_DISTANCE)
        } else {
            swell::MAX_RAY_DISTANCE
        };
        // A mesh is piecewise planar: intersect its triangles exactly instead of marching, which
        // would scan every triangle per sample and report a step between two pieces as a hit.
        if let WaterShape::Mesh { vertices, indices } = &self.shape {
            let (t, from_below) =
                mesh_shape::raycast_wet(vertices, indices, origin, dir, max_distance, |p| {
                    shore
                        .and_then(|field| mesh_bed(field, p.x, p.y, p.z))
                        .is_none_or(|b| b.depth > 0.0)
                })?;
            let point = [
                origin[0] + dir[0] * t,
                origin[1] + dir[1] * t,
                origin[2] + dir[2] * t,
            ];
            return self.hit_at(point, t, from_below, 0.0, clock, query);
        }
        let (lo, hi) = self.bounds_at(shore.is_some(), clock);
        // Slab clip against the box.
        let mut t0 = 0.0f32;
        let mut t1 = max_distance;
        for (((o, d), l), h) in origin.iter().zip(&dir).zip(&lo).zip(&hi) {
            if d.abs() < 1.0e-9 {
                if o < l || o > h {
                    return None;
                }
            } else {
                let a = (l - o) / d;
                let b = (h - o) / d;
                t0 = t0.max(a.min(b));
                t1 = t1.min(a.max(b));
            }
        }
        if t0 > t1 {
            return None;
        }
        let at = |t: f32| {
            [
                origin[0] + dir[0] * t,
                origin[1] + dir[1] * t,
                origin[2] + dir[2] * t,
            ]
        };
        let above = |t: f32| {
            let p = at(t);
            self.surface_bed(p[0], p[2], clock, query)
                .map(|s| p[1] - s.height)
        };
        let step = (t1 - t0) / swell::RAY_MARCH_STEPS as f32;
        let mut prev: Option<(f32, f32)> = above(t0).map(|f| (t0, f));
        for i in 1..=swell::RAY_MARCH_STEPS {
            let t = t0 + step * i as f32;
            let cur = above(t).map(|f| (t, f));
            if let (Some((ta, fa)), Some((tb, fb))) = (prev, cur)
                && (fa > 0.0) != (fb > 0.0)
            {
                let (mut a, mut b) = (ta, tb);
                for _ in 0..swell::RAY_BISECTIONS {
                    let m = 0.5 * (a + b);
                    match above(m) {
                        Some(fm) if (fm > 0.0) == (fa > 0.0) => a = m,
                        _ => b = m,
                    }
                }
                let t = 0.5 * (a + b);
                return self.hit_at(at(t), t, fa <= 0.0, step, clock, query);
            }
            prev = cur;
        }
        None
    }

    fn hit_at(
        &self,
        point: [f32; 3],
        distance: f32,
        from_below: bool,
        step: f32,
        clock: &WaterClock,
        query: query::BedQuery<'_>,
    ) -> Option<WaterHit> {
        let surface = self.surface_bed(point[0], point[2], clock, query)?;
        Some(WaterHit {
            distance,
            point: [point[0], surface.height, point[2]],
            normal: surface.normal,
            from_below,
            step,
            surface,
        })
    }

    /// Whether world `(x, z)` can lie on this body after the surface shifts sideways.
    ///
    /// The box is at least the XZ of `bounds_on`: a plane grows by its swell shift and, for an
    /// ocean, by the larger of the spectrum's shift bound and the stand-in swell's shift
    /// (shoaled by `shore::SHOAL_MAX` when a shore field is in use) plus a millimeter. A ribbon
    /// uses the box of its banks. A point outside is not wet, so a world query skips
    /// `surface_on`.
    fn may_contain_xz(&self, x: f32, z: f32, shoaled: bool) -> bool {
        let grow = if shoaled { shore::SHOAL_MAX } else { 1.0 };
        let pad = 1.0e-3;
        match &self.shape {
            WaterShape::Plane {
                center, half_extent, ..
            } => {
                let mut shift = self.active_swell().map_or(0.0, |swell| swell.max_shift() * grow);
                if let Some(ocean) = self.active_ocean() {
                    let tables = ocean::tables_for(ocean, ocean::OCEAN_QUERY_SIZE);
                    let ocean_shift = tables.shift_bound.max(tables.stand_in.max_shift() * grow);
                    shift = shift.max(ocean_shift);
                }
                (x - center[0]).abs() <= half_extent[0] + shift + pad
                    && (z - center[2]).abs() <= half_extent[1] + shift + pad
            }
            WaterShape::Ribbon { points } => {
                let mut lo_x = f32::INFINITY;
                let mut hi_x = f32::NEG_INFINITY;
                let mut lo_z = f32::INFINITY;
                let mut hi_z = f32::NEG_INFINITY;
                for point in points {
                    let half = 0.5 * point.width + pad;
                    lo_x = lo_x.min(point.position[0] - half);
                    hi_x = hi_x.max(point.position[0] + half);
                    lo_z = lo_z.min(point.position[2] - half);
                    hi_z = hi_z.max(point.position[2] + half);
                }
                x >= lo_x && x <= hi_x && z >= lo_z && z <= hi_z
            }
            WaterShape::Outline { outline, .. } => {
                outline::outline_bounds_xz(outline).is_some_and(|[lo_x, lo_z, hi_x, hi_z]| {
                    x >= lo_x - pad && x <= hi_x + pad && z >= lo_z - pad && z <= hi_z + pad
                })
            }
            WaterShape::Mesh { vertices, indices } => {
                mesh_shape::mesh_bounds(vertices, indices).is_some_and(|(lo, hi)| {
                    x >= lo[0] - pad && x <= hi[0] + pad && z >= lo[2] - pad && z <= hi[2] + pad
                })
            }
        }
    }

    /// The box the surface stays in: min and max x, y, z (m).
    #[must_use]
    pub fn bounds(&self) -> ([f32; 3], [f32; 3]) {
        self.bounds_on(false)
    }

    /// [`Self::bounds_on`] at the clock's tick: an ocean's reach at that instant, not its bound
    /// over all time, so a ray marches a tight box.
    #[must_use]
    pub fn bounds_at(&self, shoaled: bool, clock: &WaterClock) -> ([f32; 3], [f32; 3]) {
        let reach = self.active_ocean().map(|o| {
            let frame = ocean::frame_at(o, clock.seconds());
            (frame.max_rise(), frame.max_shift())
        });
        self.bounds_with(shoaled, reach)
    }

    /// [`Self::bounds`], widened by [`shore::SHOAL_MAX`] when the swell may be shoaled.
    #[must_use]
    pub fn bounds_on(&self, shoaled: bool) -> ([f32; 3], [f32; 3]) {
        let reach = self.active_ocean().map(|o| {
            let tables = ocean::tables_for(o, ocean::OCEAN_QUERY_SIZE);
            (tables.rise_bound, tables.shift_bound)
        });
        self.bounds_with(shoaled, reach)
    }

    /// The box with an ocean's reach `(rise, shift)` taken in: a blend of the ocean and the swell
    /// stays under the larger of the two.
    fn bounds_with(&self, shoaled: bool, ocean: Option<(f32, f32)>) -> ([f32; 3], [f32; 3]) {
        let grow = if shoaled { shore::SHOAL_MAX } else { 1.0 };
        match &self.shape {
            WaterShape::Plane {
                center, half_extent, ..
            } => {
                let (rise, shift) = self
                    .fallback_swell()
                    .map_or((0.0, 0.0), |s| (grow * s.max_rise(), grow * s.max_shift()));
                let (rise, shift) = ocean.map_or((rise, shift), |o| (rise.max(o.0), shift.max(o.1)));
                let pad = 1.0e-3;
                (
                    [
                        center[0] - half_extent[0] - shift - pad,
                        center[1] - rise - pad,
                        center[2] - half_extent[1] - shift - pad,
                    ],
                    [
                        center[0] + half_extent[0] + shift + pad,
                        center[1] + rise + pad,
                        center[2] + half_extent[1] + shift + pad,
                    ],
                )
            }
            WaterShape::Ribbon { points } => {
                let mut lo = [f32::INFINITY; 3];
                let mut hi = [f32::NEG_INFINITY; 3];
                for p in points {
                    let half = 0.5 * p.width;
                    let pad = [half, 1.0e-3, half];
                    for (((l, h), c), pad) in lo.iter_mut().zip(&mut hi).zip(p.position).zip(pad) {
                        *l = l.min(c - pad);
                        *h = h.max(c + pad);
                    }
                }
                (lo, hi)
            }
            WaterShape::Outline { level, outline, .. } => {
                let pad = 1.0e-3;
                let rise = self
                    .fallback_swell()
                    .map_or(0.0, |s| grow * s.max_rise())
                    .max(ocean.map_or(0.0, |o| o.0));
                match outline::outline_bounds_xz(outline) {
                    Some([lo_x, lo_z, hi_x, hi_z]) => (
                        [lo_x - pad, *level - rise - pad, lo_z - pad],
                        [hi_x + pad, *level + rise + pad, hi_z + pad],
                    ),
                    None => ([f32::INFINITY; 3], [f32::NEG_INFINITY; 3]),
                }
            }
            WaterShape::Mesh { vertices, indices } => {
                let pad = 1.0e-3;
                match mesh_shape::mesh_bounds(vertices, indices) {
                    Some((lo, hi)) => (lo.map(|c| c - pad), hi.map(|c| c + pad)),
                    None => ([f32::INFINITY; 3], [f32::NEG_INFINITY; 3]),
                }
            }
        }
    }

    /// Surface speed at each ribbon point (m/s): the authored speed, or [`manning_speed`] from the
    /// local slope (central difference over the neighbors). Empty for a plane.
    #[must_use]
    pub fn point_speeds(&self) -> Vec<f32> {
        let WaterShape::Ribbon { points } = &self.shape else {
            return Vec::new();
        };
        with_ribbon_speeds(points, self.manning_n, <[f32]>::to_vec)
    }

    /// Length of a ribbon's centerline in plan (m); 0 for a plane.
    #[must_use]
    pub fn length(&self) -> f32 {
        let WaterShape::Ribbon { points } = &self.shape else {
            return 0.0;
        };
        points
            .windows(2)
            .map(|w| {
                ((w[1].position[0] - w[0].position[0]).powi(2)
                    + (w[1].position[2] - w[0].position[2]).powi(2))
                .sqrt()
            })
            .sum()
    }

    /// What the water is at `(x, z)`: `None` when the point is outside this body, and `None` when
    /// the body is lava ([`Self::lava_probe`] answers lava).
    #[must_use]
    pub fn probe(&self, x: f32, z: f32) -> Option<WaterPoint> {
        if self.look.is_lava() {
            return None;
        }
        self.column_at(x, z)
    }

    /// What the lava is at `(x, z)`: `None` when this body is water or the point is outside it.
    #[must_use]
    pub fn lava_probe(&self, x: f32, z: f32) -> Option<WaterPoint> {
        if !self.look.is_lava() {
            return None;
        }
        self.column_at(x, z)
    }

    /// The geometric column at `(x, z)`, including a lava body. Water queries use [`Self::probe`].
    fn column_at(&self, x: f32, z: f32) -> Option<WaterPoint> {
        match &self.shape {
            WaterShape::Plane {
                center,
                half_extent,
                flow,
            } => {
                let inside =
                    (x - center[0]).abs() <= half_extent[0] && (z - center[2]).abs() <= half_extent[1];
                inside.then(|| WaterPoint {
                    surface_height: center[1],
                    flow: *flow,
                    lateral: 0.0,
                    half_width: f32::INFINITY,
                    depth: None,
                    distance_along: 0.0,
                })
            }
            WaterShape::Ribbon { .. } => self.ribbon_at(x, z).map(|(point, _)| point),
            WaterShape::Outline {
                level,
                outline,
                holes,
                flow,
            } => outline::contains(outline, holes, x, z).then_some(WaterPoint {
                surface_height: *level,
                flow: *flow,
                lateral: 0.0,
                half_width: f32::INFINITY,
                depth: None,
                distance_along: 0.0,
            }),
            WaterShape::Mesh { vertices, indices } => {
                mesh_shape::sample(vertices, indices, x, z).map(|m| WaterPoint {
                    surface_height: m.height,
                    flow: m.flow,
                    lateral: 0.0,
                    half_width: f32::INFINITY,
                    depth: m.depth,
                    distance_along: 0.0,
                })
            }
        }
    }

    /// The ribbon sample at `(x, z)` and the normal of the winning segment.
    ///
    /// A point outside the centerline box is `None` without walking segments or building speeds.
    fn ribbon_at(&self, x: f32, z: f32) -> Option<(WaterPoint, [f32; 3])> {
        let WaterShape::Ribbon { points } = &self.shape else {
            return None;
        };
        // Fewer than two points has no segment (audit v033b: the subtraction underflowed).
        if points.len() < 2 || ribbon_outside(points, x, z) {
            return None;
        }
        note_ribbon_scan();
        with_ribbon_speeds(points, self.manning_n, |speeds| {
            let mut best: Option<(f32, WaterPoint, [f32; 3])> = None;
            let mut along = 0.0f32;
            for i in 0..points.len() - 1 {
                let a = points[i];
                let b = points[i + 1];
                let dx = b.position[0] - a.position[0];
                let dy = b.position[1] - a.position[1];
                let dz = b.position[2] - a.position[2];
                let len2 = dx * dx + dz * dz;
                let len = len2.sqrt();
                let px = x - a.position[0];
                let pz = z - a.position[2];
                let t = ((px * dx + pz * dz) / len2).clamp(0.0, 1.0);
                let cx = a.position[0] + dx * t;
                let cz = a.position[2] + dz * t;
                let dist2 = (x - cx).powi(2) + (z - cz).powi(2);
                let half = 0.5 * (a.width + (b.width - a.width) * t);
                if dist2 <= half * half && best.as_ref().is_none_or(|(d, _, _)| dist2 < *d) {
                    let (tx, tz) = (dx / len, dz / len);
                    // Right of the flow (looking downstream with +y up): `(-tz, tx)`.
                    let lateral = (x - cx) * -tz + (z - cz) * tx;
                    let speed = speeds[i] + (speeds[i + 1] - speeds[i]) * t;
                    let profile = mesh::lateral_profile(lateral / half.max(1.0e-4));
                    best = Some((
                        dist2,
                        WaterPoint {
                            surface_height: a.position[1] + dy * t,
                            flow: [tx * speed * profile, tz * speed * profile],
                            lateral,
                            half_width: half,
                            depth: Some(a.depth + (b.depth - a.depth) * t),
                            distance_along: along + len * t,
                        },
                        segment_normal(dx, dy, dz, len2),
                    ));
                }
                along += len;
            }
            best.map(|(_, point, normal)| (point, normal))
        })
    }
}

/// The visible surface of a [`WaterBody`] at one point ([`WaterBody::surface`]).
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct WaterSurface {
    /// Height of the surface (m).
    pub height: f32,
    /// Unit surface normal.
    pub normal: [f32; 3],
    /// Velocity of the surface water (m/s): the swell's orbital motion plus the drift or flow.
    pub velocity: [f32; 3],
    /// Crest foam coverage, 0..=1, before the look's foam scale and noise (0 without a swell).
    pub crest_foam: f32,
    /// The rest point (x, z) on the still plane whose displaced position is this point.
    pub rest: [f32; 2],
    /// Horizontal distance (m) between the displaced rest point and the query point after the
    /// inverse (0 without a swell).
    pub miss: f32,
    /// Water depth (m): a plane's baked bed under the rest point ([`ShoreField`]), a ribbon's
    /// authored depth; `None` when unknown.
    pub depth: Option<f32>,
    /// Horizontal distance to the shoreline (m): a plane's baked field, a ribbon's bank;
    /// `None` when unknown.
    pub shore_distance: Option<f32>,
    /// Breaker foam, 0..=1, where shoaled waves near their breaking height (0 without a field).
    pub breaking: f32,
    /// Shore foam, 0..=1, over the look's `wet_width` band out from the shoreline (0 without a
    /// field).
    pub shore_foam: f32,
}

/// Where a ray meets a [`WaterBody`] ([`WaterBody::raycast`]).
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct WaterHit {
    /// Distance along the ray (m).
    pub distance: f32,
    /// The hit point on the surface.
    pub point: [f32; 3],
    /// Unit surface normal there.
    pub normal: [f32; 3],
    /// The ray started under the surface and crossed it going up.
    pub from_below: bool,
    /// Length of one march step (m): crests thinner than this may be stepped over. 0 for a mesh
    /// body, whose triangles are intersected exactly.
    pub step: f32,
    /// The full surface answer at the hit.
    pub surface: WaterSurface,
}

/// What a [`WaterBody`] is at one point ([`WaterBody::probe`]).
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct WaterPoint {
    /// Water surface height (m).
    pub surface_height: f32,
    /// Surface velocity along x and z (m/s), slower toward a ribbon's banks.
    pub flow: [f32; 2],
    /// Signed distance from a ribbon's centerline (m, positive to the right looking downstream); 0
    /// on a plane.
    pub lateral: f32,
    /// Half the water width there (m); infinite on a plane.
    pub half_width: f32,
    /// Authored centerline depth of a ribbon (m); `None` on a plane (the bed decides).
    pub depth: Option<f32>,
    /// Distance from the ribbon's source along the centerline (m); 0 on a plane.
    pub distance_along: f32,
}

impl WaterPoint {
    /// Flow speed (m/s).
    #[must_use]
    pub fn speed(&self) -> f32 {
        (self.flow[0] * self.flow[0] + self.flow[1] * self.flow[1]).sqrt()
    }

    /// Wavelength (m) of the waves that stand still against this flow: the deep-water wave whose
    /// phase speed equals the flow speed, `2π v² / g`, kept within 0.15..=3 m.
    #[must_use]
    pub fn standing_wavelength(&self) -> f32 {
        standing_wavelength(self.speed())
    }

    /// Froude number `v / sqrt(g·h)` from the authored depth (`None` on a plane).
    #[must_use]
    pub fn froude(&self) -> Option<f32> {
        self.depth
            .filter(|d| *d > 0.0)
            .map(|d| self.speed() / (GRAVITY * d).sqrt())
    }
}

/// Mean flow speed of an open channel by Manning's equation, `v = R^(2/3) · S^(1/2) / n`, for a
/// rectangular section `width × depth` (hydraulic radius `R = w·d / (w + 2d)`), slope `S` (rise
/// over run, clamped to [`MIN_SLOPE`]..=[`MAX_SLOPE`]) and roughness `n`. The result is clamped
/// to [`MIN_FLOW_SPEED`]..=[`MAX_FLOW_SPEED`].
#[must_use]
pub fn manning_speed(width: f32, depth: f32, slope: f32, n: f32) -> f32 {
    let w = width.max(1.0e-3);
    let d = depth.max(1.0e-3);
    let radius = w * d / (w + 2.0 * d);
    let s = if slope.is_finite() {
        slope.clamp(MIN_SLOPE, MAX_SLOPE)
    } else {
        MIN_SLOPE
    };
    let v = radius.powf(2.0 / 3.0) * s.sqrt() / n.max(0.005);
    if v.is_finite() {
        v.clamp(MIN_FLOW_SPEED, MAX_FLOW_SPEED)
    } else {
        MIN_FLOW_SPEED
    }
}

/// Wavelength (m) of a deep-water wave whose phase speed is `speed`: `2π v² / g`, clamped to
/// 0.15..=3 m (shorter is capillary, longer is not a "small" standing wave).
#[must_use]
pub fn standing_wavelength(speed: f32) -> f32 {
    (std::f32::consts::TAU * speed * speed / GRAVITY).clamp(0.15, 3.0)
}

/// Picks the water tier for a render preset: Low on Steam Deck, mobile and Desktop Low (the cheap
/// fallback), High on Desktop High, Ultra on Desktop Ultra and Cinematic (offline, ADR-1403).
#[must_use]
pub fn tier_for_preset(preset: regia_render::RenderProfilePreset) -> WaterTier {
    use regia_render::RenderProfilePreset as P;
    match preset {
        P::MobileLow | P::MobileHigh | P::DesktopLow | P::Deck => WaterTier::Low,
        P::DesktopHigh => WaterTier::High,
        P::DesktopUltra | P::Cinematic => WaterTier::Ultra,
    }
}

/// How much work the water does per pixel. Ordered by cost: `Low < High < Ultra`.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize, Reflect,
)]
#[serde(rename_all = "snake_case")]
pub enum WaterTier {
    /// Alpha-blended over the frame: absorption from depth, sky and sun reflection, wet banks, one
    /// ripple scale. No scene copy, no screen-space rays, unless a body's look asks for the one-tap
    /// refraction ([`WaterLook::low_refraction`]). Deck, mobile, Desktop Low.
    Low,
    /// Composited over a scene copy: refraction, screen-space reflection (24 steps), standing
    /// waves (32 obstacles), screen-space sun shadow, two ripple scales.
    #[default]
    High,
    /// High with 48 reflection steps, a finer hit search and 64 obstacles.
    Ultra,
}

impl WaterTier {
    /// Screen-space reflection march steps (0 = sky only).
    #[must_use]
    pub fn ssr_steps(self) -> u32 {
        match self {
            Self::Low => 0,
            Self::High => 24,
            Self::Ultra => 48,
        }
    }

    /// Obstacles evaluated per pixel.
    #[must_use]
    pub fn obstacle_budget(self) -> usize {
        match self {
            Self::Low => 0,
            Self::High => 32,
            Self::Ultra => MAX_OBSTACLES,
        }
    }

    /// `true` when the tier composites over a copy of the frame (refraction, reflection rays).
    #[must_use]
    pub fn composites(self) -> bool {
        !matches!(self, Self::Low)
    }

    /// Most swell waves the tier draws per body (queries always use all of them).
    #[must_use]
    pub fn swell_waves(self) -> usize {
        match self {
            Self::Low => 8,
            Self::High => 16,
            Self::Ultra => swell::MAX_SWELL_WAVES,
        }
    }

    /// Most cells across the half of a swell plane's inner ring-grid square
    /// ([`swell::RingGrid::for_view`]); narrow views use up to this many.
    #[must_use]
    pub fn ring_cells(self) -> u32 {
        match self {
            Self::Low => 16,
            Self::High => 32,
            Self::Ultra => 48,
        }
    }

    /// The tier's protocol name.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::High => "high",
            Self::Ultra => "ultra",
        }
    }

    /// Parses a protocol name.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "low" => Some(Self::Low),
            "high" => Some(Self::High),
            "ultra" => Some(Self::Ultra),
            _ => None,
        }
    }
}

fn range(name: &'static str, value: f32, min: f32, max: f32) -> Result<(), WaterBodyError> {
    if !value.is_finite() {
        return Err(WaterBodyError::NotFinite(name));
    }
    if value < min || value > max {
        return Err(WaterBodyError::OutOfRange {
            name,
            value,
            min,
            max,
        });
    }
    Ok(())
}

fn finite3(name: &'static str, v: [f32; 3]) -> Result<(), WaterBodyError> {
    if v.iter().all(|c| c.is_finite()) {
        Ok(())
    } else {
        Err(WaterBodyError::NotFinite(name))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Audit v033b (Low): a ribbon built with fewer than two points underflowed `len() - 1` in
    /// `probe` (a panic in debug, an out-of-bounds index in release). It reports no water.
    #[test]
    fn a_ribbon_without_a_segment_has_no_water() {
        for points in [Vec::new(), stream_points().into_iter().take(1).collect()] {
            let body = WaterBody::ribbon(points, WaterLook::default());
            assert!(body.probe(0.0, 0.0).is_none());
        }
    }

    fn stream_points() -> Vec<RibbonPoint> {
        match stream().shape {
            WaterShape::Ribbon { points } => points,
            _ => Vec::new(),
        }
    }

    fn stream() -> WaterBody {
        let points = (0..6)
            .map(|i| RibbonPoint {
                position: [i as f32 * 2.0, 10.0 - i as f32 * 0.05, 0.0],
                width: 1.4,
                depth: 0.12,
                speed: None,
            })
            .collect();
        WaterBody::ribbon(points, WaterLook::clear_stream())
    }

    /// An ocean and a lake start at sun glitter 0.25. A stream (and [`WaterLook::default`],
    /// which is the stream, also the look a river is built with) stays at 0. An explicit 0
    /// on an ocean or a lake is stored and reloads as 0 (ADR-16468).
    #[test]
    fn ocean_and_lake_start_at_glitter_025_and_a_stream_stays_off() {
        assert_eq!(WaterLook::ocean().glitter, 0.25);
        assert_eq!(WaterLook::lake().glitter, 0.25);
        assert_eq!(WaterLook::clear_stream().glitter, 0.0);
        assert_eq!(WaterLook::default().glitter, 0.0);
        let stream = WaterBody::ribbon(stream_points(), WaterLook::clear_stream());
        assert_eq!(stream.look.glitter, 0.0);
        // A shoreline plane spreads `..ocean()`, so it takes the ocean strength.
        assert_eq!(
            crate::water_body::plugin::look_from_plane(&crate::WaterPlane::default()).glitter,
            0.25
        );
        for make in [WaterLook::ocean, WaterLook::lake] {
            let mut look = make();
            look.glitter = 0.0;
            let text = ron::to_string(&look).expect("serialize");
            assert!(text.contains("glitter:"), "{text}");
            let back: WaterLook = ron::from_str(&text).expect("parse");
            assert_eq!(back.glitter, 0.0);
            let body = WaterBody::plane([0.0, 1.0, 0.0], [10.0, 10.0], look);
            let saved = ron::to_string(&body).expect("serialize body");
            let loaded: WaterBody = ron::from_str(&saved).expect("parse body");
            assert_eq!(loaded.look.glitter, 0.0);
        }
        // A saved look that omits the field keeps the serde default, which is the stream's 0.
        let omitted: WaterLook = ron::from_str("(roughness: 0.2)").expect("parse");
        assert_eq!(omitted.glitter, 0.0);
        assert!((omitted.roughness - 0.2).abs() < 1.0e-6);
    }

    /// The showcase stream (1.4 m wide, 12 cm deep, 2.5 % fall) runs at under 1 m/s: a riffle,
    /// not a torrent. Deeper water at the same slope runs faster; a rougher bed runs slower.
    #[test]
    fn manning_speed_is_plausible_and_monotonic() {
        let v = manning_speed(1.4, 0.12, 0.025, 0.035);
        assert!((0.4..1.2).contains(&v), "{v}");
        assert!(manning_speed(1.4, 0.5, 0.025, 0.035) > v);
        assert!(manning_speed(1.4, 0.12, 0.025, 0.07) < v);
        assert!(manning_speed(1.4, 0.12, 0.1, 0.035) > v);
        // Flat and uphill reaches still drain at the floor; NaN does not propagate.
        assert!(manning_speed(1.4, 0.12, -0.3, 0.035) >= MIN_FLOW_SPEED);
        assert!(manning_speed(1.4, 0.12, f32::NAN, 0.035).is_finite());
        assert!(manning_speed(1.0e6, 1.0e6, 1.0, 0.005) <= MAX_FLOW_SPEED);
    }

    #[test]
    fn standing_wavelength_follows_deep_water_dispersion() {
        // 1 m/s: 2π / 9.81 ≈ 0.64 m.
        assert!((standing_wavelength(1.0) - 0.6405).abs() < 1.0e-3);
        assert_eq!(standing_wavelength(0.0), 0.15);
        // 6 m/s is 2π·36/9.81 ≈ 23 m before the 0.15..=3 clamp the probe and the rings use.
        assert_eq!(standing_wavelength(6.0), 3.0);
        assert_eq!(standing_wavelength(10.0), 3.0);
    }

    /// A point far from a ribbon builds no speeds and does not walk segments. A hit walks once
    /// and takes its normal from that segment's slope, and a second hit reuses the speeds.
    #[test]
    fn a_far_ribbon_misses_without_a_scan_and_a_hit_scans_once() {
        let mut points = Vec::new();
        for i in 0..32 {
            points.push(RibbonPoint {
                position: [i as f32 * 4.0, 8.0 - i as f32 * 0.1, 0.0],
                width: 2.0,
                depth: 0.3,
                speed: None,
            });
        }
        let body = WaterBody::ribbon(points, WaterLook::clear_stream());
        let clock = WaterClock::default();
        test_reset_ribbon_counts();
        assert!(body.surface(10_000.0, 10_000.0, &clock).is_none());
        assert_eq!(
            test_ribbon_scans(),
            0,
            "a bounds miss must not walk the centerline"
        );
        assert_eq!(test_speed_builds(), 0, "a bounds miss must not build speeds");
        test_reset_ribbon_counts();
        let hit = body.surface(10.0, 0.2, &clock).expect("on the ribbon");
        assert_eq!(test_ribbon_scans(), 1, "a hit walks the centerline once");
        assert_eq!(test_speed_builds(), 1, "speeds are built once");
        let _ = body.surface(14.0, -0.2, &clock).expect("still on the ribbon");
        assert_eq!(test_speed_builds(), 1, "the next sample reuses the speeds");
        assert_eq!(test_ribbon_scans(), 2);
        // Straight run along +x, falling 0.1 m per 4 m. Interior of a segment, so the
        // slope is dh/dx = -0.025, dh/dz = 0.
        let sx = -0.025f32;
        let len = (sx * sx + 1.0).sqrt();
        let want = [-sx / len, 1.0 / len, 0.0];
        for (got, exp) in hit.normal.iter().zip(want) {
            assert!((got - exp).abs() < 1.0e-4, "{:?} vs {want:?}", hit.normal);
        }
    }

    #[test]
    fn ribbon_probe_finds_center_banks_and_outside() {
        let body = stream();
        let center = body.probe(3.0, 0.0).expect("on the centerline");
        assert!((center.surface_height - (10.0 - 0.075)).abs() < 1.0e-4);
        assert!(center.lateral.abs() < 1.0e-5);
        assert!(
            center.flow[0] > 0.3 && center.flow[1].abs() < 1.0e-5,
            "{center:?}"
        );
        assert!((center.distance_along - 3.0).abs() < 1.0e-4);
        // Flowing +x with +y up, the right bank is +z.
        let right = body.probe(3.0, 0.6).expect("inside the right bank");
        assert!(right.lateral > 0.55, "{right:?}");
        assert!(right.speed() < center.speed(), "slower near the bank");
        assert!(body.probe(3.0, -0.9).is_none(), "outside the 1.4 m width");
        assert!(body.probe(-1.0, 0.0).is_none(), "upstream of the source");
        assert!(center.froude().is_some_and(|f| f > 0.0 && f < 1.5));
    }

    #[test]
    fn plane_probe_is_level_and_bounded() {
        let body = WaterBody::plane([0.0, 2.0, 0.0], [10.0, 5.0], WaterLook::lake());
        let p = body.probe(9.0, -4.0).expect("inside");
        assert_eq!(p.surface_height, 2.0);
        assert_eq!(p.speed(), 0.0);
        assert!(body.probe(11.0, 0.0).is_none());
    }

    #[test]
    fn outline_lake_covers_the_polygon() {
        // Right triangle (0, 0)-(8.5, 0)-(0, 8.5) at level 4. Cell centers sit on a 1 m grid at
        // half-integer coordinates, so x + z is a whole number and no center lies on an edge.
        let body = WaterBody::outline(4.0, vec![[0.0, 0.0], [8.5, 0.0], [0.0, 8.5]], WaterLook::lake());
        assert!(body.validate().is_ok());
        let mut wet = 0u32;
        let mut dry = 0u32;
        for i in -1..9 {
            for j in -1..9 {
                let x = i as f32 + 0.5;
                let z = j as f32 + 0.5;
                let inside = x >= 0.0 && z >= 0.0 && x + z <= 8.5;
                match body.probe(x, z) {
                    Some(point) => {
                        assert!(inside, "cell ({x}, {z}) is wet outside the triangle");
                        assert_eq!(point.surface_height, 4.0);
                        wet += 1;
                    }
                    None => {
                        assert!(!inside, "cell ({x}, {z}) is dry inside the triangle");
                        dry += 1;
                    }
                }
            }
        }
        assert!(wet > 0 && dry > 0, "wet {wet} dry {dry}");
    }

    #[test]
    fn outline_l_shape_surface_probe_raycast_and_ron_round_trip() {
        let outer = vec![
            [0.0, 0.0],
            [12.0, 0.0],
            [12.0, 6.0],
            [6.0, 6.0],
            [6.0, 12.0],
            [0.0, 12.0],
        ];
        let island = vec![[1.5, 1.5], [4.5, 1.5], [4.5, 4.5], [1.5, 4.5]];
        let mut body = WaterBody::outline_with_holes(3.0, outer, vec![island], WaterLook::lake());
        if let WaterShape::Outline { flow, .. } = &mut body.shape {
            *flow = [0.2, -0.1];
        }
        assert!(body.validate().is_ok());
        let clock = WaterClock::default();

        // Wet arm hits probe, surface and raycast.
        let s = body.surface(9.0, 3.0, &clock).expect("wet arm");
        assert_eq!(s.height, 3.0);
        assert_eq!(s.normal, [0.0, 1.0, 0.0]);
        assert_eq!(s.velocity, [0.2, 0.0, -0.1]);
        assert!(s.shore_distance.is_some_and(|d| (d - 3.0).abs() < 1.0e-4));
        let hit = body
            .raycast([9.0, 8.0, 3.0], [0.0, -1.0, 0.0], 20.0, &clock)
            .expect("raycast hits wet arm");
        assert!((hit.point[1] - 3.0).abs() < 1.0e-3);

        // Concave bay (inside AABB, outside outline) misses probe, surface and raycast.
        assert!(body.probe(9.0, 9.0).is_none());
        assert!(body.surface(9.0, 9.0, &clock).is_none());
        assert!(
            body.raycast([9.0, 8.0, 9.0], [0.0, -1.0, 0.0], 20.0, &clock)
                .is_none()
        );

        // Island hole misses probe, surface and raycast.
        assert!(body.probe(3.0, 3.0).is_none());
        assert!(body.surface(3.0, 3.0, &clock).is_none());
        assert!(
            body.raycast([3.0, 8.0, 3.0], [0.0, -1.0, 0.0], 20.0, &clock)
                .is_none()
        );

        // Swell and ocean are refused on outline lakes (plane-only).
        let mut with_swell = body.clone();
        with_swell.swell = Some(Swell::open_sea([1.0, 0.0], 0.5, 10.0, 2));
        assert_eq!(with_swell.validate(), Err(WaterBodyError::SwellNeedsPlane));
        let mut with_ocean = body.clone();
        with_ocean.ocean = Some(FftOcean::default());
        assert_eq!(with_ocean.validate(), Err(WaterBodyError::OceanNeedsPlane));

        // RON round-trip preserves exact shape and holes.
        let text = ron::to_string(&body).expect("serialize outline body");
        let back: WaterBody = ron::from_str(&text).expect("deserialize outline body");
        assert_eq!(back, body);
    }

    #[test]
    fn validation_refuses_bad_bodies() {
        assert!(stream().validate().is_ok());
        let mut body = stream();
        if let WaterShape::Ribbon { points } = &mut body.shape {
            points.truncate(1);
        }
        assert_eq!(body.validate(), Err(WaterBodyError::TooFewPoints(1)));
        let mut body = stream();
        if let WaterShape::Ribbon { points } = &mut body.shape {
            points[2].position = points[1].position;
        }
        assert_eq!(body.validate(), Err(WaterBodyError::DuplicatePoint(1, 2)));
        let mut body = stream();
        body.look.roughness = f32::NAN;
        assert_eq!(body.validate(), Err(WaterBodyError::NotFinite("look.roughness")));
        let mut body = stream();
        body.obstacles.push(WaterObstacle {
            position: [1.0, 0.0, 0.0],
            radius: -1.0,
            strength: 1.0,
        });
        assert!(matches!(
            body.validate(),
            Err(WaterBodyError::OutOfRange {
                name: "obstacle.radius",
                ..
            })
        ));
        let mut body = WaterBody::plane([0.0; 3], [0.0, 1.0], WaterLook::ocean());
        assert_eq!(
            body.validate(),
            Err(WaterBodyError::NotPositive("plane.half_extent"))
        );
        body.shape = WaterShape::Plane {
            center: [0.0; 3],
            half_extent: [1.0, 1.0],
            flow: [0.0, 0.0],
        };
        body.ice = Some(IceShelf {
            clarity: 2.0,
            ..IceShelf::default()
        });
        assert!(body.validate().is_err());
    }

    #[test]
    fn body_round_trips_through_ron() {
        let mut body = stream();
        body.ice = Some(IceShelf::default());
        body.obstacles.push(WaterObstacle {
            position: [4.0, 0.0, 0.1],
            radius: 0.2,
            strength: 1.0,
        });
        let text = ron::to_string(&body).expect("serialize");
        let back: WaterBody = ron::from_str(&text).expect("parse");
        assert_eq!(back, body);
        // Missing look and obstacles take the defaults.
        let minimal: WaterBody =
            ron::from_str("(shape: plane(center: (0.0, 1.0, 0.0), half_extent: (5.0, 5.0)))").expect("parse");
        assert_eq!(minimal.look, WaterLook::default());
        assert!(minimal.validate().is_ok());
    }

    fn swell_sea() -> WaterBody {
        let mut sea = WaterBody::plane([10.0, 3.0, -5.0], [150.0, 150.0], WaterLook::ocean());
        sea.swell = Some(Swell::open_sea([1.0, 0.4], 1.5, 25.0, 10));
        sea
    }

    /// A ray hits the swell sea where the surface query says the surface is; a ray straight
    /// down hits at the queried height; from under the water the hit is flagged; rays outside the
    /// body or pointing away miss; a ribbon refuses a swell.
    #[test]
    fn raycast_agrees_with_the_surface_query() {
        let sea = swell_sea();
        assert!(sea.validate().is_ok(), "{:?}", sea.validate());
        let clock = WaterClock {
            tick: 9_000,
            ..WaterClock::default()
        };
        for (origin, dir) in [
            ([0.0f32, 20.0, 0.0], [0.3f32, -1.0, 0.2]),
            ([-40.0, 8.0, 12.0], [1.0, -0.12, -0.3]),
            ([25.0, 30.0, -60.0], [0.0, -1.0, 0.0]),
        ] {
            let hit = sea.raycast(origin, dir, 500.0, &clock).expect("hit");
            assert!(!hit.from_below);
            let q = sea.surface(hit.point[0], hit.point[2], &clock).expect("surface");
            assert!((q.height - hit.point[1]).abs() < 1.0e-4);
            // The hit lies on the ray.
            let len = (dir[0] * dir[0] + dir[1] * dir[1] + dir[2] * dir[2]).sqrt();
            let y = origin[1] + dir[1] / len * hit.distance;
            assert!((y - q.height).abs() < 2.0e-3, "{y} vs {}", q.height);
        }
        let down = sea
            .raycast([25.0, 30.0, -60.0], [0.0, -1.0, 0.0], 500.0, &clock)
            .expect("hit");
        let q = sea.surface(25.0, -60.0, &clock).expect("surface");
        assert!((30.0 - down.distance - q.height).abs() < 2.0e-3);
        let up = sea
            .raycast([25.0, -10.0, -60.0], [0.0, 1.0, 0.0], 500.0, &clock)
            .expect("hit");
        assert!(up.from_below);
        assert!(
            sea.raycast([25.0, 30.0, -60.0], [0.0, 1.0, 0.0], 500.0, &clock)
                .is_none()
        );
        assert!(
            sea.raycast([500.0, 30.0, 0.0], [0.0, -1.0, 0.0], 500.0, &clock)
                .is_none()
        );
        assert!(
            sea.raycast([0.0, 30.0, 0.0], [0.0, 0.0, 0.0], 500.0, &clock)
                .is_none()
        );
        let mut ribbon = stream();
        ribbon.swell = sea.swell.clone();
        assert_eq!(ribbon.validate(), Err(WaterBodyError::SwellNeedsPlane));
        assert!(ribbon.active_swell().is_none());
    }

    /// The swell body round-trips through RON and an old body (no `swell`) still parses.
    #[test]
    fn swell_round_trips_through_ron() {
        let sea = swell_sea();
        let text = ron::to_string(&sea).expect("serialize");
        let back: WaterBody = ron::from_str(&text).expect("parse");
        assert_eq!(back, sea);
        let old: WaterBody =
            ron::from_str("(shape: plane(center: (0.0, 1.0, 0.0), half_extent: (5.0, 5.0)))").expect("parse");
        assert_eq!(old.swell, None);
        let wave: SwellWave =
            ron::from_str("(wavelength: 10.0, height: 1.0, direction: (1.0, 0.0))").expect("parse");
        assert_eq!(wave.steepness, 0.5);
        assert_eq!(wave.phase, 0.0);
    }

    #[test]
    fn tiers_follow_presets() {
        use regia_render::RenderProfilePreset as P;
        assert_eq!(tier_for_preset(P::Deck), WaterTier::Low);
        assert_eq!(tier_for_preset(P::MobileHigh), WaterTier::Low);
        assert_eq!(tier_for_preset(P::DesktopHigh), WaterTier::High);
        assert_eq!(tier_for_preset(P::DesktopUltra), WaterTier::Ultra);
        assert!(!WaterTier::Low.composites());
        assert_eq!(WaterTier::Low.ssr_steps(), 0);
        for tier in [WaterTier::Low, WaterTier::High, WaterTier::Ultra] {
            assert_eq!(WaterTier::from_name(tier.name()), Some(tier));
            assert!(tier.obstacle_budget() <= MAX_OBSTACLES);
        }
    }

    /// The caps `docs/specs/water.md` names: 16 bodies a frame (§ 1), at most 8 / 16 / 32 swell
    /// waves per body by tier and 128 in the frame's table, inner ring-grid half widths capped at
    /// 16 / 32 / 48 cells (§ 3), and the ocean's map size by tier (`water-ocean.md` § 3).
    #[test]
    fn tier_caps_follow_the_spec() {
        assert_eq!(MAX_BODIES, 16);
        assert_eq!(swell::MAX_SWELL_WAVES, 32);
        assert_eq!(swell::MAX_SWELL_TABLE, 128);
        let caps = |t: WaterTier| (t.swell_waves(), t.ring_cells(), t.ocean_size());
        assert_eq!(caps(WaterTier::Low), (8, 16, 0));
        assert_eq!(caps(WaterTier::High), (16, 32, 128));
        assert_eq!(caps(WaterTier::Ultra), (32, 48, 256));
        assert_eq!(WaterTier::default(), WaterTier::High);
    }

    /// A body with no tier pin and no Low refraction serializes without either field, so saves
    /// written before them load and re-save unchanged; set, both survive a round trip.
    #[test]
    fn an_unpinned_body_serializes_as_before() {
        let body = WaterBody::plane([0.0; 3], [4.0; 2], WaterLook::default());
        let text = ron::to_string(&body).expect("serialize");
        assert!(!text.contains("tier:"), "{text}");
        assert!(!text.contains("low_refraction:"), "{text}");
        let back: WaterBody = ron::from_str(&text).expect("parse");
        assert_eq!(back, body);

        let mut pinned = body.clone();
        pinned.tier = Some(WaterTier::Ultra);
        pinned.look.low_refraction = true;
        let text = ron::to_string(&pinned).expect("serialize");
        assert!(text.contains("tier:"), "{text}");
        assert!(text.contains("low_refraction:"), "{text}");
        let back: WaterBody = ron::from_str(&text).expect("parse");
        assert_eq!(back, pinned);
        assert_eq!(back.drawn_tier(WaterTier::Low), WaterTier::Ultra);
        assert!(!back.low_refraction_at(WaterTier::Low));
        assert!(back.reads_scene_at(WaterTier::Low));
    }

    #[test]
    fn shore_swell_mesh_honors_baked_shore_field() {
        let vertices = [
            [0.0, 0.0, -5.0],
            [20.0, 0.0, -5.0],
            [20.0, 0.0, 5.0],
            [0.0, 0.0, 5.0],
        ]
        .map(WaterMeshVertex::at)
        .to_vec();
        let body = WaterBody::mesh(
            vertices,
            vec![0, 1, 2, 0, 2, 3],
            regia_core::glam::Mat4::IDENTITY,
            WaterLook::lake(),
        )
        .expect("mesh body");
        // Wet for x < 10, dry for x >= 10.
        let field = shore::ShoreField::bake(
            &shore::ShoreBakeDesc {
                level: 0.0,
                min: [-2.0, -6.0],
                max: [22.0, 6.0],
                cell: 0.5,
                period: 8.0,
            },
            |x, _| (x - 10.0) * 0.2,
        )
        .expect("bake mesh shore");
        let clock = WaterClock::default();
        let wet = body
            .surface_on(5.0, 0.0, &clock, Some(&field))
            .expect("wet half of mesh");
        assert!(
            wet.depth.is_some_and(|d| (d - 1.0).abs() < 0.05),
            "mesh depth from shore field: {wet:?}"
        );
        assert!(
            wet.shore_distance.is_some_and(|d| (d - 5.0).abs() < 0.6),
            "mesh shore distance from shore field: {wet:?}"
        );
        let near_shore = body
            .surface_on(9.7, 0.0, &clock, Some(&field))
            .expect("near shore");
        assert!(
            near_shore.shore_foam > 0.0,
            "mesh near baked shoreline must produce shore foam: {near_shore:?}"
        );
        assert!(
            body.surface_on(15.0, 0.0, &clock, Some(&field)).is_none(),
            "dry bank under mesh must return None"
        );
        assert!(
            body.raycast_on([15.0, 5.0, 0.0], [0.0, -1.0, 0.0], 20.0, &clock, Some(&field))
                .is_none(),
            "raycast onto dry bank of mesh must miss"
        );
    }

    #[test]
    fn shore_swell_floater_samples_sphere_footprint() {
        let floater = Floater::sphere(1.0);
        let pose = float::FloatPose {
            position: regia_core::glam::Vec3::ZERO,
            rotation: regia_core::glam::Quat::IDENTITY,
            center_of_mass: regia_core::glam::Vec3::ZERO,
            linear_velocity: regia_core::glam::Vec3::ZERO,
            angular_velocity: regia_core::glam::Vec3::ZERO,
        };
        let make_surface = |height: f32| WaterSurface {
            height,
            normal: [0.0, 1.0, 0.0],
            velocity: [0.0; 3],
            crest_foam: 0.0,
            rest: [0.0, 0.0],
            miss: 0.0,
            depth: Some(5.0),
            shore_distance: None,
            breaking: 0.0,
            shore_foam: 0.0,
        };
        // 1. Sharp local spike at center: multipoint must see lower flanks, not treat entire sphere at +0.5.
        let uniform_high = float::float_forces(&floater, &pose, |_, _| Some(make_surface(0.5)), GRAVITY);
        let sharp_crest = float::float_forces(
            &floater,
            &pose,
            |x, z| {
                let r2 = x * x + z * z;
                Some(make_surface(if r2 < 0.1 { 0.5 } else { -0.2 }))
            },
            GRAVITY,
        );
        assert!(
            sharp_crest.submerged_fraction < uniform_high.submerged_fraction - 0.1,
            "multipoint sampling must reflect flanks on a sharp crest: sharp={}, uniform={}",
            sharp_crest.submerged_fraction,
            uniform_high.submerged_fraction
        );
        // 2. Sloped water surface y = 0.4 * x: deeper on +x produces positive Z torque on a single sphere.
        let sloped = float::float_forces(&floater, &pose, |x, _| Some(make_surface(0.4 * x)), GRAVITY);
        assert!(
            sloped.torque[2] > 1.0,
            "sloped water across sphere footprint must generate wave-slope torque: {:?}",
            sloped.torque
        );
        // 3. Shoreline edge: center at x=0 is dry, +x flank (x >= 0.3) is wet.
        let edge = float::float_forces(
            &floater,
            &pose,
            |x, _| (x >= 0.3).then(|| make_surface(0.0)),
            GRAVITY,
        );
        assert_eq!(edge.wet_points, 1, "wet flank counts sphere as wet");
        assert!(
            edge.force[1] > 0.0 && edge.submerged_fraction > 0.0 && edge.submerged_fraction < 0.5,
            "sphere straddling shoreline must receive partial buoyancy: {edge:?}"
        );
    }
}
