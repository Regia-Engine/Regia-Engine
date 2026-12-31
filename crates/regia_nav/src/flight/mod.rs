// SPDX-License-Identifier: MPL-2.0
//! Volumetric sparse-voxel-octree flight navigation (`docs/specs/147-voxel-flight-nav.md`,
//! ADR-17305).
//!
//! Wraps the lockstep-deterministic core in [`crate::det::flight`] with meter-space [`Vec3`]
//! builders, deterministic parallel multi-thread tile construction, streaming cell load/unload
//! tracking, a pooled time-sliced [`FlightQueryQueue`], 3D ORCA local avoidance ([`orca3d`]),
//! [`FlightCrowd`] steering, and take-off/landing hand-offs ([`handoff`]) with the ground
//! [`crate::NavMesh`] and [`crate::NavCrowd`].

use std::collections::{BTreeMap, VecDeque};

use regia_app::prelude::*;
use regia_core::math::Vec3;

use crate::det::flight::{
    FlightBuildBudget, FlightBuildError, FlightBuildParams, FlightConstraints, FlightCostParams,
    FlightJobStatus, FlightOctree, FlightPath, FlightPathJob, FlightQueryError, FlightRegionRebuild,
    FlightScratch, FlightTile, FlightTileRebuild, NoFlyVolume, TileCoord,
};
use crate::det::layers::mm;

pub mod crowd;
pub mod handoff;
pub mod orca3d;

pub use crowd::{
    FlightAgent, FlightAgentId, FlightAgentParams, FlightAgentState, FlightCrowd, FlightCrowdConfig,
    FlightCrowdError, FlightCrowdStats, FlightHandoffEvent, FlightHandoffPhase, FlightNavPlugin,
    FlightNavStep, MAX_FLIGHT_CROWD_AGENTS, MAX_FLIGHT_NEIGHBOURS,
};
pub use handoff::{
    FlightHandoffGenParams, FlightHandoffKind, FlightHandoffLink, MAX_FLIGHT_HANDOFF_LINKS,
    ResolvedHandoffLink, generate_flight_handoffs, resolve_handoff_links,
};
pub use orca3d::{Orca3dPlane, Orca3dScratch, orca_velocity_3d, orca_velocity_3d_with_scratch};

/// Converts a world-space meter [`Vec3`] to integer millimeters using the deterministic rounding
/// helper [`crate::det::layers::mm`].
#[inline]
pub fn vec3_to_mm(v: Vec3) -> [i32; 3] {
    [mm(v.x), mm(v.y), mm(v.z)]
}

/// Converts integer millimeters back to a world-space meter [`Vec3`].
#[inline]
pub fn mm_to_vec3(p: [i32; 3]) -> Vec3 {
    Vec3::new(p[0] as f32 * 0.001, p[1] as f32 * 0.001, p[2] as f32 * 0.001)
}

/// Converts a meter triangle soup to integer-millimeter triangles, rejecting non-finite vertices.
fn triangles_to_mm(triangles: &[[Vec3; 3]]) -> Result<Vec<[[i32; 3]; 3]>, FlightBuildError> {
    let mut out = Vec::with_capacity(triangles.len());
    for tri in triangles {
        if !tri.iter().all(|v| v.is_finite()) {
            return Err(FlightBuildError::InvalidParams(
                "geometry contains non-finite vertices",
            ));
        }
        out.push([vec3_to_mm(tri[0]), vec3_to_mm(tri[1]), vec3_to_mm(tri[2])]);
    }
    Ok(out)
}

/// Meter-space build parameters for [`FlightTileCache`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FlightNavParams {
    /// Fine leaf voxel edge length in metres (`0.1..=10.0`; default 1.0).
    pub voxel_size: f32,
    /// Tile edge length in fine voxels (`8`, `16`, `32`, or `64`; default 32).
    pub tile_voxels: u16,
    /// Agent collision radius in metres (`0.0..=50.0`; default 0.5).
    pub agent_radius: f32,
    /// Hard memory cap in bytes (`>= 4096`; default 64 MiB).
    pub max_memory_bytes: usize,
    /// Optional explicit world minimum bound (metres).
    pub bounds_min: Option<Vec3>,
    /// Optional explicit world maximum bound (metres).
    pub bounds_max: Option<Vec3>,
    /// Extra open-sky clearance above the highest geometry when `bounds_max` is `None` (metres,
    /// default 32.0).
    pub sky_padding: f32,
}

impl Default for FlightNavParams {
    fn default() -> Self {
        Self {
            voxel_size: 1.0,
            tile_voxels: 32,
            agent_radius: 0.5,
            max_memory_bytes: crate::det::flight::DEFAULT_MAX_MEMORY_BYTES,
            bounds_min: None,
            bounds_max: None,
            sky_padding: 32.0,
        }
    }
}

impl FlightNavParams {
    /// Converts meter-space parameters to exact integer-millimeter [`FlightBuildParams`].
    pub fn to_det(&self) -> Result<FlightBuildParams, FlightBuildError> {
        if !(self.voxel_size.is_finite() && self.agent_radius.is_finite() && self.sky_padding.is_finite()) {
            return Err(FlightBuildError::InvalidParams(
                "voxel_size, agent_radius, and sky_padding must be finite",
            ));
        }
        let bounds_min_mm = match self.bounds_min {
            Some(v) if v.is_finite() => Some(vec3_to_mm(v)),
            Some(_) => {
                return Err(FlightBuildError::InvalidParams("bounds_min must be finite"));
            }
            None => None,
        };
        let bounds_max_mm = match self.bounds_max {
            Some(v) if v.is_finite() => Some(vec3_to_mm(v)),
            Some(_) => {
                return Err(FlightBuildError::InvalidParams("bounds_max must be finite"));
            }
            None => None,
        };
        let det = FlightBuildParams {
            voxel_size_mm: mm(self.voxel_size),
            tile_voxels: self.tile_voxels,
            agent_radius_mm: mm(self.agent_radius),
            max_memory_bytes: self.max_memory_bytes,
            bounds_min_mm,
            bounds_max_mm,
            sky_padding_mm: mm(self.sky_padding),
        };
        det.validate()?;
        Ok(det)
    }
}

/// Meter-space 3D no-fly volume for [`FlightQueryConstraints`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum FlightNoFlyVolume {
    /// Axis-aligned forbidden box.
    Box {
        /// One corner (metres).
        min: Vec3,
        /// Opposite corner (metres).
        max: Vec3,
    },
    /// Upright forbidden cylinder standing on `base`.
    Cylinder {
        /// Center of bottom disc (metres).
        base: Vec3,
        /// Horizontal radius (metres, `> 0`).
        radius: f32,
        /// Height above `base` (metres, `> 0`).
        height: f32,
    },
    /// Forbidden sphere centered at `center`.
    Sphere {
        /// Sphere center (metres).
        center: Vec3,
        /// Radius (metres, `> 0`).
        radius: f32,
    },
}

impl FlightNoFlyVolume {
    /// Converts to integer-millimeter [`NoFlyVolume`].
    pub fn to_det(self) -> Result<NoFlyVolume, FlightQueryError> {
        match self {
            Self::Box { min, max } => {
                if !(min.is_finite() && max.is_finite()) {
                    return Err(FlightQueryError::InvalidInput(
                        "no-fly box corners must be finite",
                    ));
                }
                NoFlyVolume::Box {
                    min_mm: vec3_to_mm(min),
                    max_mm: vec3_to_mm(max),
                }
                .validated()
            }
            Self::Cylinder { base, radius, height } => {
                if !(base.is_finite() && radius.is_finite() && height.is_finite()) {
                    return Err(FlightQueryError::InvalidInput(
                        "no-fly cylinder parameters must be finite",
                    ));
                }
                NoFlyVolume::Cylinder {
                    base_mm: vec3_to_mm(base),
                    radius_mm: mm(radius),
                    height_mm: mm(height),
                }
                .validated()
            }
            Self::Sphere { center, radius } => {
                if !(center.is_finite() && radius.is_finite()) {
                    return Err(FlightQueryError::InvalidInput(
                        "no-fly sphere parameters must be finite",
                    ));
                }
                NoFlyVolume::Sphere {
                    center_mm: vec3_to_mm(center),
                    radius_mm: mm(radius),
                }
                .validated()
            }
        }
    }
}

/// Meter-space query constraints for [`FlightTileCache::find_path`] and [`FlightQueryQueue`].
#[derive(Debug, Clone, PartialEq)]
pub struct FlightQueryConstraints {
    /// Optional minimum altitude floor (world Y, metres).
    pub min_altitude: Option<f32>,
    /// Optional maximum altitude ceiling (world Y, metres).
    pub max_altitude: Option<f32>,
    /// Forbidden 3D volumes (inflated by the octree's `agent_radius`).
    pub no_fly: Vec<FlightNoFlyVolume>,
    /// Start/goal snap radius to nearest free voxel (metres, default 8.0).
    pub snap_radius: f32,
    /// Hard node expansion limit (default 32,768).
    pub max_expansions: u32,
    /// Node-size cost multipliers (open sky cheap, tight space dearer).
    pub cost: FlightCostParams,
    /// Apply cost-preserving string pulling and clearance-preserving smoothing.
    pub smooth: bool,
    /// Corner-smoothing passes (`0..=8`; default 2).
    pub smooth_iterations: u8,
}

impl Default for FlightQueryConstraints {
    fn default() -> Self {
        Self {
            min_altitude: None,
            max_altitude: None,
            no_fly: Vec::new(),
            snap_radius: 8.0,
            max_expansions: crate::det::flight::FLIGHT_MAX_EXPANSIONS_DEFAULT,
            cost: FlightCostParams::default(),
            smooth: true,
            smooth_iterations: 2,
        }
    }
}

impl FlightQueryConstraints {
    /// Converts meter-space constraints to exact integer-millimeter [`FlightConstraints`].
    pub fn to_det(&self) -> Result<FlightConstraints, FlightQueryError> {
        let min_altitude_mm = match self.min_altitude {
            Some(v) if v.is_finite() => Some(mm(v)),
            Some(_) => {
                return Err(FlightQueryError::InvalidInput("min_altitude must be finite"));
            }
            None => None,
        };
        let max_altitude_mm = match self.max_altitude {
            Some(v) if v.is_finite() => Some(mm(v)),
            Some(_) => {
                return Err(FlightQueryError::InvalidInput("max_altitude must be finite"));
            }
            None => None,
        };
        if !self.snap_radius.is_finite() || self.snap_radius < 0.0 {
            return Err(FlightQueryError::InvalidInput(
                "snap_radius must be finite and non-negative",
            ));
        }
        let mut no_fly = Vec::with_capacity(self.no_fly.len());
        for &v in &self.no_fly {
            no_fly.push(v.to_det()?);
        }
        FlightConstraints {
            min_altitude_mm,
            max_altitude_mm,
            no_fly,
            snap_radius_mm: mm(self.snap_radius),
            max_expansions: self.max_expansions,
            cost: self.cost,
            smooth: self.smooth,
            smooth_iterations: self.smooth_iterations,
        }
        .validated()
    }
}

/// Planned 3D flight route in meter space, alongside its exact millimeter waypoints and digest.
#[derive(Debug, Clone, PartialEq)]
pub struct FlightRoute {
    /// World-space 3D waypoints in metres (start to goal).
    pub waypoints: Vec<Vec3>,
    /// Exact integer-millimeter waypoints backing `waypoints` and `digest`.
    pub waypoints_mm: Vec<[i32; 3]>,
    /// Total geometric Euclidean length in metres.
    pub length: f32,
    /// Total node-size-weighted cost (millimeters × permille).
    pub cost: u64,
    /// Octree nodes expanded during search.
    pub expansions: u32,
    /// True if the start point was snapped to a nearby free voxel.
    pub snapped_start: bool,
    /// True if the goal point was snapped to a nearby free voxel.
    pub snapped_goal: bool,
    /// Canonical FNV-1a digest of the underlying deterministic [`FlightPath`].
    pub digest: u64,
}

impl From<FlightPath> for FlightRoute {
    fn from(path: FlightPath) -> Self {
        let digest = path.digest();
        let waypoints = path.waypoints_mm.iter().copied().map(mm_to_vec3).collect();
        let length = path.length_mm as f32 * 0.001;
        Self {
            waypoints,
            waypoints_mm: path.waypoints_mm,
            length,
            cost: path.cost,
            expansions: path.expansions,
            snapped_start: path.snapped_start,
            snapped_goal: path.snapped_goal,
            digest,
        }
    }
}

/// Runtime tiled volumetric flight navigation cache (ECS `Resource`), wrapping the deterministic
/// [`FlightOctree`] with multi-threaded deterministic builds, incremental tile/region rebuilds,
/// and streaming cell ownership tracking (ADR-17305).
#[derive(Resource, Debug, Clone)]
pub struct FlightTileCache {
    octree: FlightOctree,
    /// Loaded streaming cells mapped to the tile coordinates they own.
    cells: BTreeMap<u64, Vec<TileCoord>>,
}

impl FlightTileCache {
    /// Creates an empty flight tile cache for incremental or streamed tile loading.
    pub fn empty(params: FlightNavParams) -> Result<Self, FlightBuildError> {
        let det = params.to_det()?;
        Ok(Self {
            octree: FlightOctree::empty(det)?,
            cells: BTreeMap::new(),
        })
    }

    /// Builds a flight tile cache sequentially from collision triangle soup (the same `&[[Vec3; 3]]`
    /// input that [`crate::NavMeshBuilder`] and [`crate::NavTileCache`] take).
    pub fn build(params: FlightNavParams, triangles: &[[Vec3; 3]]) -> Result<Self, FlightBuildError> {
        Self::build_parallel(params, triangles, 1)
    }

    /// Builds a flight tile cache across `threads` worker threads (`1..=64`), assembling tiles in
    /// canonical sorted `(x, y, z)` order so the resulting octree and [`Self::content_digest`]
    /// are bit-for-bit identical for every thread count.
    pub fn build_parallel(
        params: FlightNavParams,
        triangles: &[[Vec3; 3]],
        threads: usize,
    ) -> Result<Self, FlightBuildError> {
        let _span =
            tracing::info_span!("nav_flight_build_parallel", triangles = triangles.len(), threads).entered();
        let det_params = params.to_det()?;
        let tris_mm = triangles_to_mm(triangles)?;
        let threads = threads.clamp(1, 64);

        if threads == 1 {
            let octree = FlightOctree::build(det_params, &tris_mm)?;
            return Ok(Self {
                octree,
                cells: BTreeMap::new(),
            });
        }

        let inputs = FlightOctree::tile_inputs(det_params, &tris_mm)?;
        let budget = FlightBuildBudget::new(&det_params, inputs.len())?;
        let chunk_len = inputs.len().div_ceil(threads).max(1);
        let mut built: Vec<FlightTile> = Vec::with_capacity(inputs.len());
        std::thread::scope(|scope| {
            let mut handles = Vec::new();
            for chunk in inputs.chunks(chunk_len) {
                let budget = &budget;
                handles.push(scope.spawn(move || budget.build_tiles(chunk)));
            }
            for handle in handles {
                // A failed worker must never publish a partial map.
                match handle.join() {
                    Ok(part) => built.extend(part?),
                    Err(panic) => std::panic::resume_unwind(panic),
                }
            }
            Ok::<(), FlightBuildError>(())
        })?;

        let octree = FlightOctree::from_tiles(det_params, built)?;
        Ok(Self {
            octree,
            cells: BTreeMap::new(),
        })
    }

    /// Underlying deterministic octree.
    #[inline]
    pub const fn octree(&self) -> &FlightOctree {
        &self.octree
    }

    /// Build parameters (integer millimeters).
    #[inline]
    pub const fn params(&self) -> &FlightBuildParams {
        self.octree.params()
    }

    /// Current revision counter.
    #[inline]
    pub const fn revision(&self) -> u64 {
        self.octree.revision()
    }

    /// Canonical content digest.
    #[inline]
    pub fn content_digest(&self) -> u64 {
        self.octree.content_digest()
    }

    /// Loaded tile count.
    #[inline]
    pub fn tile_count(&self) -> usize {
        self.octree.tile_count()
    }

    /// Total octree node count across loaded tiles.
    #[inline]
    pub fn node_count(&self) -> usize {
        self.octree.node_count()
    }

    /// Total 4×4×4 bitmask leaf brick count.
    #[inline]
    pub fn leaf_brick_count(&self) -> usize {
        self.octree.leaf_brick_count()
    }

    /// Total occupied fine voxels.
    #[inline]
    pub fn occupied_voxel_count(&self) -> u64 {
        self.octree.occupied_voxel_count()
    }

    /// Memory usage in bytes.
    #[inline]
    pub const fn memory_bytes(&self) -> usize {
        self.octree.memory_bytes()
    }

    /// World bounding box `(min, max)` in metres, or `None` when empty.
    pub fn bounds(&self) -> Option<(Vec3, Vec3)> {
        let (lo, hi) = self.octree.bounds_mm()?;
        Some((mm_to_vec3(lo), mm_to_vec3(hi)))
    }

    /// Whether world point `p` (metres) lies in a loaded free voxel.
    pub fn is_point_free(&self, p: Vec3) -> bool {
        p.is_finite() && self.octree.is_point_free(vec3_to_mm(p))
    }

    /// Exact clearance check along straight segment `a..b` under `constraints`.
    pub fn has_line_of_sight(&self, a: Vec3, b: Vec3, constraints: &FlightQueryConstraints) -> bool {
        if !(a.is_finite() && b.is_finite()) {
            return false;
        }
        let Ok(det) = constraints.to_det() else {
            return false;
        };
        self.octree.has_line_of_sight(vec3_to_mm(a), vec3_to_mm(b), &det)
    }

    /// Incrementally rebuilds one tile `coord` from current collision triangles overlapping its
    /// radius-inflated window.
    pub fn rebuild_tile(
        &mut self,
        coord: TileCoord,
        triangles: &[[Vec3; 3]],
    ) -> Result<FlightTileRebuild, FlightBuildError> {
        let tris_mm = triangles_to_mm(triangles)?;
        self.octree.rebuild_tile(coord, &tris_mm)
    }

    /// Incrementally rebuilds every tile overlapping world box `min..max` (inflated by agent
    /// radius). Reuses the [`crate::NavTileCache::rebuild_region`] pattern.
    pub fn rebuild_region(
        &mut self,
        min: Vec3,
        max: Vec3,
        triangles: &[[Vec3; 3]],
        create_missing: bool,
    ) -> Result<FlightRegionRebuild, FlightBuildError> {
        if !(min.is_finite() && max.is_finite()) {
            return Err(FlightBuildError::InvalidRegion("region corners must be finite"));
        }
        let tris_mm = triangles_to_mm(triangles)?;
        self.octree
            .rebuild_region(vec3_to_mm(min), vec3_to_mm(max), &tris_mm, create_missing)
    }

    /// Loads or rebuilds the octree tiles belonging to streaming cell `cell_id` from its
    /// collision triangles (matching [`crate::stream_gate::nav_cell_id`] ownership). Loading a cell again
    /// replaces its tile list: a tile it no longer names is unloaded unless another cell owns it. On an error
    /// neither the tiles nor the ownership change.
    pub fn load_cell(
        &mut self,
        cell_id: u64,
        tiles: &[TileCoord],
        triangles: &[[Vec3; 3]],
    ) -> Result<usize, FlightBuildError> {
        let tris_mm = triangles_to_mm(triangles)?;
        let mut owned = tiles.to_vec();
        owned.sort_unstable();
        owned.dedup();
        self.octree.rebuild_tiles(&owned, &tris_mm)?;
        let count = owned.len();
        if let Some(previous) = self.cells.insert(cell_id, owned) {
            self.remove_unowned(previous);
        }
        Ok(count)
    }

    /// Removes every tile of `coords` that no loaded cell owns. Returns how many were loaded.
    fn remove_unowned(&mut self, coords: Vec<TileCoord>) -> usize {
        let mut removed = 0usize;
        for coord in coords {
            let owned = self.cells.values().any(|list| list.binary_search(&coord).is_ok());
            if !owned && self.octree.remove_tile(coord) {
                removed += 1;
            }
        }
        removed
    }

    /// Unloads every tile owned by streaming cell `cell_id` (skipping tiles shared by another
    /// still-loaded cell) and relinks adjacent border tiles.
    pub fn unload_cell(&mut self, cell_id: u64) -> usize {
        let Some(owned) = self.cells.remove(&cell_id) else {
            return 0;
        };
        self.remove_unowned(owned)
    }

    /// Loaded streaming cell count.
    #[inline]
    pub fn loaded_cell_count(&self) -> usize {
        self.cells.len()
    }

    /// Plans a complete 3D path from `start` to `goal` (allocates a fresh [`FlightScratch`]).
    pub fn find_path(
        &self,
        start: Vec3,
        goal: Vec3,
        constraints: &FlightQueryConstraints,
    ) -> Result<FlightRoute, FlightQueryError> {
        let mut scratch = FlightScratch::default();
        self.find_path_with_scratch(start, goal, constraints, &mut scratch)
    }

    /// Plans a complete 3D path reusing `scratch` (zero allocations once warm).
    pub fn find_path_with_scratch(
        &self,
        start: Vec3,
        goal: Vec3,
        constraints: &FlightQueryConstraints,
        scratch: &mut FlightScratch,
    ) -> Result<FlightRoute, FlightQueryError> {
        if !(start.is_finite() && goal.is_finite()) {
            return Err(FlightQueryError::InvalidInput("start and goal must be finite"));
        }
        let det = constraints.to_det()?;
        let path = self
            .octree
            .find_path(vec3_to_mm(start), vec3_to_mm(goal), &det, scratch)?;
        Ok(FlightRoute::from(path))
    }

    /// Starts a resumable time-sliced [`FlightPathJob`] from `start` to `goal`.
    pub fn start_path_job(
        &self,
        start: Vec3,
        goal: Vec3,
        constraints: &FlightQueryConstraints,
    ) -> Result<FlightPathJob, FlightQueryError> {
        if !(start.is_finite() && goal.is_finite()) {
            return Err(FlightQueryError::InvalidInput("start and goal must be finite"));
        }
        let det = constraints.to_det()?;
        self.octree
            .start_path_job(vec3_to_mm(start), vec3_to_mm(goal), det)
    }
}

/// Identifier of one request submitted to a [`FlightQueryQueue`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FlightQueryId(pub u64);

/// Completed outcome produced by [`FlightQueryQueue::tick`].
#[derive(Debug, Clone)]
pub struct FlightQueryOutcome {
    /// Request identifier returned by [`FlightQueryQueue::submit`].
    pub id: FlightQueryId,
    /// Caller-supplied tag (for example a [`FlightAgentId`] raw value).
    pub tag: u64,
    /// Resulting 3D route or failure reason.
    pub result: Result<FlightRoute, FlightQueryError>,
}

struct PendingFlightRequest {
    id: FlightQueryId,
    tag: u64,
    start_mm: [i32; 3],
    goal_mm: [i32; 3],
    constraints: FlightConstraints,
}

struct ActiveFlightRequest {
    id: FlightQueryId,
    tag: u64,
    job: FlightPathJob,
}

/// Pooled time-sliced query scheduler serving many flying agents under a strict per-frame
/// expansion budget so 200+ concurrent path requests do not spike frame time (ADR-17305).
#[derive(Resource)]
pub struct FlightQueryQueue {
    next_id: u64,
    max_active: usize,
    scratch_pool: Vec<FlightScratch>,
    pending: VecDeque<PendingFlightRequest>,
    active: VecDeque<ActiveFlightRequest>,
    completed: Vec<FlightQueryOutcome>,
}

impl std::fmt::Debug for FlightQueryQueue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FlightQueryQueue")
            .field("max_active", &self.max_active)
            .field("pending", &self.pending.len())
            .field("active", &self.active.len())
            .field("completed", &self.completed.len())
            .finish()
    }
}

impl Default for FlightQueryQueue {
    fn default() -> Self {
        Self::new(16, 256)
    }
}

impl FlightQueryQueue {
    /// Creates a pooled scheduler holding up to `max_active` simultaneous jobs and preallocating
    /// `scratch_nodes` capacity per pooled [`FlightScratch`].
    pub fn new(max_active: usize, scratch_nodes: usize) -> Self {
        let max_active = max_active.clamp(1, 256);
        let mut scratch_pool = Vec::with_capacity(max_active);
        for _ in 0..max_active {
            scratch_pool.push(FlightScratch::with_capacity(scratch_nodes));
        }
        Self {
            next_id: 1,
            max_active,
            scratch_pool,
            pending: VecDeque::with_capacity(256),
            active: VecDeque::with_capacity(max_active),
            completed: Vec::with_capacity(256),
        }
    }

    /// Enqueues a 3D path request for time-sliced execution.
    pub fn submit(
        &mut self,
        tag: u64,
        start: Vec3,
        goal: Vec3,
        constraints: &FlightQueryConstraints,
    ) -> Result<FlightQueryId, FlightQueryError> {
        if !(start.is_finite() && goal.is_finite()) {
            return Err(FlightQueryError::InvalidInput("start and goal must be finite"));
        }
        let det = constraints.to_det()?;
        let id = FlightQueryId(self.next_id);
        self.next_id += 1;
        self.pending.push_back(PendingFlightRequest {
            id,
            tag,
            start_mm: vec3_to_mm(start),
            goal_mm: vec3_to_mm(goal),
            constraints: det,
        });
        Ok(id)
    }

    /// Pending (not yet started) requests.
    #[inline]
    pub fn pending_len(&self) -> usize {
        self.pending.len()
    }

    /// Active (currently time-slicing) jobs.
    #[inline]
    pub fn active_len(&self) -> usize {
        self.active.len()
    }

    /// Completed results waiting to be drained.
    #[inline]
    pub fn completed_len(&self) -> usize {
        self.completed.len()
    }

    /// Advances queued queries round-robin up to `total_expansion_budget` total node expansions
    /// across the frame (`slice_per_job` expansions per turn). A request that fails before its first
    /// expansion (for example with a blocked start) counts as one. Returns how many queries finished during
    /// this tick.
    pub fn tick(
        &mut self,
        cache: &FlightTileCache,
        total_expansion_budget: u32,
        slice_per_job: u32,
    ) -> usize {
        let _span = tracing::info_span!(
            "nav_flight_query_queue_tick",
            pending = self.pending.len(),
            active = self.active.len(),
            budget = total_expansion_budget
        )
        .entered();

        let total_budget = total_expansion_budget.max(1);
        let slice = slice_per_job.clamp(1, total_budget);
        let mut spent = 0u32;
        let mut finished = 0usize;

        while spent < total_budget {
            // Fill active slots from pending queue using pooled warm scratch buffers.
            while spent < total_budget && self.active.len() < self.max_active {
                let Some(req) = self.pending.pop_front() else {
                    break;
                };
                let mut scratch = self
                    .scratch_pool
                    .pop()
                    .unwrap_or_else(|| FlightScratch::with_capacity(256));
                match FlightPathJob::start_reusing(
                    &cache.octree,
                    req.start_mm,
                    req.goal_mm,
                    req.constraints,
                    &mut scratch,
                ) {
                    Ok(job) => {
                        self.active.push_back(ActiveFlightRequest {
                            id: req.id,
                            tag: req.tag,
                            job,
                        });
                    }
                    Err(err) => {
                        // Snapping the endpoints is real work, so failures share the frame budget.
                        spent = spent.saturating_add(1);
                        self.scratch_pool.push(scratch);
                        self.completed.push(FlightQueryOutcome {
                            id: req.id,
                            tag: req.tag,
                            result: Err(err),
                        });
                        finished += 1;
                    }
                }
            }

            if spent >= total_budget {
                break;
            }
            let Some(mut item) = self.active.pop_front() else {
                break;
            };
            let rem = total_budget - spent;
            let step_budget = slice.min(rem);
            let before = item.job.expansions();
            let status = item.job.step(&cache.octree, step_budget);
            let delta = item.job.expansions().saturating_sub(before).max(1);
            spent = spent.saturating_add(delta);

            match status {
                FlightJobStatus::InProgress { .. } => {
                    self.active.push_back(item);
                }
                FlightJobStatus::Complete(path) => {
                    self.scratch_pool.push(item.job.into_scratch());
                    self.completed.push(FlightQueryOutcome {
                        id: item.id,
                        tag: item.tag,
                        result: Ok(FlightRoute::from(path)),
                    });
                    finished += 1;
                }
                FlightJobStatus::Failed(err) => {
                    self.scratch_pool.push(item.job.into_scratch());
                    self.completed.push(FlightQueryOutcome {
                        id: item.id,
                        tag: item.tag,
                        result: Err(err),
                    });
                    finished += 1;
                }
            }
        }

        finished
    }

    /// Drains all completed query outcomes in completion order.
    pub fn drain_completed(&mut self) -> std::vec::Drain<'_, FlightQueryOutcome> {
        self.completed.drain(..)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::builder::NavMeshBuilder;
    use crate::crowd::{CrowdAgentParams, NavCrowd, NavCrowdConfig};

    fn push_box_m(tris: &mut Vec<[Vec3; 3]>, lo: Vec3, hi: Vec3) {
        let v = [
            Vec3::new(lo.x, lo.y, lo.z),
            Vec3::new(hi.x, lo.y, lo.z),
            Vec3::new(hi.x, hi.y, lo.z),
            Vec3::new(lo.x, hi.y, lo.z),
            Vec3::new(lo.x, lo.y, hi.z),
            Vec3::new(hi.x, lo.y, hi.z),
            Vec3::new(hi.x, hi.y, hi.z),
            Vec3::new(lo.x, hi.y, hi.z),
        ];
        let faces = [
            [0, 1, 2, 3],
            [5, 4, 7, 6],
            [4, 0, 3, 7],
            [1, 5, 6, 2],
            [4, 5, 1, 0],
            [3, 2, 6, 7],
        ];
        for f in faces {
            tris.push([v[f[0]], v[f[1]], v[f[2]]]);
            tris.push([v[f[0]], v[f[2]], v[f[3]]]);
        }
    }

    #[test]
    fn oversized_build_is_refused_for_every_thread_count() {
        let mut tris = Vec::new();
        push_box_m(&mut tris, Vec3::ZERO, Vec3::new(6400.0, 1.0, 32.0));
        let params = FlightNavParams {
            max_memory_bytes: 1024 * 1024,
            ..Default::default()
        };
        for threads in [1, 4] {
            let err = FlightTileCache::build_parallel(params, &tris, threads)
                .expect_err("6.4 km of floor does not fit 1 MiB");
            assert_eq!(err.code(), "nav_flight_memory_budget", "{threads} threads");
        }
    }

    #[test]
    fn parallel_build_matches_single_thread_digest_across_thread_counts() {
        let mut tris = Vec::new();
        push_box_m(&mut tris, Vec3::new(0.0, 0.0, 0.0), Vec3::new(96.0, 1.0, 96.0));
        for bx in 0..3 {
            for bz in 0..3 {
                let x = 10.0 + bx as f32 * 28.0;
                let z = 10.0 + bz as f32 * 28.0;
                push_box_m(
                    &mut tris,
                    Vec3::new(x, 1.0, z),
                    Vec3::new(x + 12.0, 18.0 + (bx + bz) as f32 * 4.0, z + 12.0),
                );
            }
        }
        let params = FlightNavParams {
            voxel_size: 1.0,
            tile_voxels: 32,
            agent_radius: 0.5,
            bounds_min: Some(Vec3::ZERO),
            bounds_max: Some(Vec3::new(95.0, 63.0, 95.0)),
            ..Default::default()
        };

        let t1 = FlightTileCache::build_parallel(params, &tris, 1).expect("1 thread");
        let constraints = FlightQueryConstraints::default();
        let p1 = t1
            .find_path(Vec3::new(4.0, 4.0, 4.0), Vec3::new(90.0, 8.0, 90.0), &constraints)
            .expect("path");

        for threads in [2, 4, 8] {
            let tn = FlightTileCache::build_parallel(params, &tris, threads).expect("n threads");
            assert_eq!(
                tn.content_digest(),
                t1.content_digest(),
                "octree digest differed for {threads} threads"
            );
            let pn = tn
                .find_path(Vec3::new(4.0, 4.0, 4.0), Vec3::new(90.0, 8.0, 90.0), &constraints)
                .expect("path");
            assert_eq!(pn.digest, p1.digest, "path digest differed for {threads} threads");
        }
    }

    #[test]
    fn generated_handoff_uses_the_walkable_height_above_ground() {
        let a = Vec3::new(2.0, 8.0, 4.0);
        let b = Vec3::new(2.0, 8.0, 24.0);
        let c = Vec3::new(16.0, 8.0, 24.0);
        let d = Vec3::new(16.0, 8.0, 4.0);
        let tris = [[a, b, c], [a, c, d]];
        let mesh = NavMeshBuilder::default().build(&tris).expect("elevated platform");
        let cache = FlightTileCache::build(
            FlightNavParams {
                bounds_min: Some(Vec3::ZERO),
                bounds_max: Some(Vec3::splat(31.0)),
                ..Default::default()
            },
            &tris,
        )
        .expect("flight cache");
        let params = FlightHandoffGenParams::default();
        let pads = generate_flight_handoffs(&mesh, &cache, &params);
        let pad = pads.first().expect("elevated pad");
        let poly = &mesh.polys[0];
        let center = poly.center_xz();
        assert!(poly.height() > 7.0);
        assert_eq!(pad.surface_pos, Vec3::new(center.x, poly.height(), center.z));
        assert_eq!(pad.hover_pos, pad.surface_pos + Vec3::Y * params.hover_clearance);
    }

    #[test]
    fn takeoff_fly_and_land_handoff_integrates_with_ground_navmesh_and_crowd() {
        let mut tris = Vec::new();
        // Flat ground floor at y = 0..0.2, 64 m x 64 m, plus a central wall obstacle.
        push_box_m(
            &mut tris,
            Vec3::new(-32.0, -0.5, -32.0),
            Vec3::new(32.0, 0.0, 32.0),
        );
        push_box_m(&mut tris, Vec3::new(-2.0, 0.0, -32.0), Vec3::new(2.0, 8.0, 32.0));

        let mesh = NavMeshBuilder::default().build(&tris).expect("ground navmesh");
        let cache = FlightTileCache::build(
            FlightNavParams {
                voxel_size: 1.0,
                tile_voxels: 32,
                agent_radius: 0.5,
                bounds_min: Some(Vec3::new(-32.0, -2.0, -32.0)),
                bounds_max: Some(Vec3::new(31.0, 30.0, 31.0)),
                ..Default::default()
            },
            &tris,
        )
        .expect("flight cache");

        let handoffs = generate_flight_handoffs(&mesh, &cache, &FlightHandoffGenParams::default());
        assert!(
            !handoffs.is_empty(),
            "must generate surface<->volume handoff pads"
        );

        let mut ground = NavCrowd::new(NavCrowdConfig::default()).expect("ground crowd");
        let g_id = ground
            .add_agent(&mesh, Vec3::new(-16.0, 0.0, 0.0), CrowdAgentParams::default())
            .expect("ground agent");

        let mut flight = FlightCrowd::new(FlightCrowdConfig::default()).expect("flight crowd");
        flight.set_handoff_links(handoffs);

        // 1. Take off from ground crowd over the wall.
        let f_id = flight
            .takeoff_from_crowd(
                &mut ground,
                g_id,
                &mesh,
                &cache,
                FlightAgentParams::default(),
                4.0,
            )
            .expect("takeoff");
        assert!(
            ground.agent(g_id).is_none(),
            "removed from ground crowd on takeoff"
        );
        assert_eq!(
            flight.agent(f_id).expect("flyer").state(),
            FlightAgentState::TakingOff
        );

        // Ascend until takeoff completes.
        for _ in 0..120 {
            flight.step_with_ground(&cache, &mut ground, &mesh);
            if flight.agent(f_id).expect("flyer").state() != FlightAgentState::TakingOff {
                break;
            }
        }
        assert_eq!(flight.stats().takeoffs, 1);
        assert_eq!(flight.agent(f_id).expect("flyer").state(), FlightAgentState::Idle);

        // 2. Request landing on the east side of the 8 m wall (unreachable on foot!).
        let landing_surface = flight
            .request_landing(
                f_id,
                &mesh,
                &cache,
                Some(Vec3::new(16.0, 0.0, 0.0)),
                4.0,
                &FlightQueryConstraints::default(),
            )
            .expect("landing planned over wall");
        assert!(
            landing_surface.x > 10.0,
            "landing on east side: {landing_surface:?}"
        );

        let mut landed = false;
        for _ in 0..600 {
            flight.step_with_ground(&cache, &mut ground, &mesh);
            if flight.agent(f_id).expect("flyer").state() == FlightAgentState::Landed {
                landed = true;
                break;
            }
        }
        assert!(landed, "flyer must fly over wall and land on east navmesh");
        assert_eq!(flight.stats().landings, 1);
        let new_ground_id = flight
            .agent(f_id)
            .expect("flyer")
            .ground_agent()
            .expect("handed off to NavCrowd");
        let handed = ground.agent(new_ground_id).expect("back in ground crowd");
        assert!(
            handed.position().x > 10.0,
            "ground agent spawned at landing pad: {:?}",
            handed.position()
        );
    }

    #[test]
    fn streaming_cell_load_and_unload_updates_octree_tiles() {
        let mut cache = FlightTileCache::empty(FlightNavParams {
            voxel_size: 1.0,
            tile_voxels: 32,
            agent_radius: 0.5,
            ..Default::default()
        })
        .expect("empty");
        let mut tris = Vec::new();
        push_box_m(&mut tris, Vec3::new(4.0, 4.0, 4.0), Vec3::new(10.0, 10.0, 10.0));
        let loaded = cache
            .load_cell(42, &[TileCoord::new(0, 0, 0), TileCoord::new(1, 0, 0)], &tris)
            .expect("load cell");
        assert_eq!(loaded, 2);
        assert_eq!(cache.tile_count(), 2);
        assert!(!cache.is_point_free(Vec3::new(7.0, 7.0, 7.0)));
        assert!(cache.is_point_free(Vec3::new(40.0, 16.0, 16.0)));

        let unloaded = cache.unload_cell(42);
        assert_eq!(unloaded, 2);
        assert_eq!(cache.tile_count(), 0);
    }

    #[test]
    fn query_queue_time_slices_many_concurrent_requests() {
        let mut tris = Vec::new();
        push_box_m(&mut tris, Vec3::new(0.0, 0.0, 0.0), Vec3::new(64.0, 1.0, 64.0));
        push_box_m(&mut tris, Vec3::new(28.0, 1.0, 0.0), Vec3::new(34.0, 16.0, 44.0));
        let cache = FlightTileCache::build(
            FlightNavParams {
                voxel_size: 1.0,
                tile_voxels: 32,
                agent_radius: 0.5,
                bounds_min: Some(Vec3::ZERO),
                bounds_max: Some(Vec3::new(63.0, 31.0, 63.0)),
                ..Default::default()
            },
            &tris,
        )
        .expect("builds");

        let mut queue = FlightQueryQueue::new(8, 256);
        let constraints = FlightQueryConstraints::default();
        for k in 0..40u64 {
            let z = 4.0 + (k % 20) as f32 * 2.5;
            queue
                .submit(
                    k,
                    Vec3::new(4.0, 6.0, z),
                    Vec3::new(58.0, 6.0, 60.0 - z),
                    &constraints,
                )
                .expect("submit");
        }
        let mut completed = 0usize;
        for _ in 0..200 {
            completed += queue.tick(&cache, 64, 16);
            for item in queue.drain_completed() {
                assert!(item.result.is_ok(), "tag {} failed: {:?}", item.tag, item.result);
            }
            if completed == 40 {
                break;
            }
        }
        assert_eq!(completed, 40);
    }

    /// A 32 m flat floor with its navmesh and flight cache, 0.5 m flight radius.
    fn flat_pad() -> (Vec<[Vec3; 3]>, crate::NavMesh, FlightTileCache) {
        let mut tris = Vec::new();
        push_box_m(
            &mut tris,
            Vec3::new(-16.0, -0.5, -16.0),
            Vec3::new(16.0, 0.0, 16.0),
        );
        let mesh = NavMeshBuilder::default().build(&tris).expect("ground navmesh");
        let cache = pad_cache(&tris);
        (tris, mesh, cache)
    }

    fn pad_cache(tris: &[[Vec3; 3]]) -> FlightTileCache {
        FlightTileCache::build(
            FlightNavParams {
                bounds_min: Some(Vec3::new(-32.0, -2.0, -32.0)),
                bounds_max: Some(Vec3::new(31.0, 30.0, 31.0)),
                ..Default::default()
            },
            tris,
        )
        .expect("flight cache")
    }

    /// A flyer at the hover point over the pad with a landing under way.
    fn landing_flyer(mesh: &crate::NavMesh, cache: &FlightTileCache) -> (FlightCrowd, FlightAgentId) {
        let mut flight = FlightCrowd::default();
        let id = flight
            .add_agent(Vec3::new(0.0, 6.0, 0.0), FlightAgentParams::default())
            .expect("flyer");
        flight
            .request_landing(
                id,
                mesh,
                cache,
                Some(Vec3::ZERO),
                6.0,
                &FlightQueryConstraints::default(),
            )
            .expect("landing planned");
        (flight, id)
    }

    #[test]
    fn a_landing_the_ground_crowd_refuses_waits_and_retries() {
        let (_, mesh, cache) = flat_pad();
        let mut ground = NavCrowd::new(NavCrowdConfig {
            max_agents: 1,
            ..NavCrowdConfig::default()
        })
        .expect("ground crowd");
        let blocker = ground
            .add_agent(&mesh, Vec3::new(8.0, 0.0, 8.0), CrowdAgentParams::default())
            .expect("fills the crowd");
        let (mut flight, id) = landing_flyer(&mesh, &cache);
        for _ in 0..600 {
            flight.step_with_ground(&cache, &mut ground, &mesh);
            assert!(
                flight
                    .handoff_events()
                    .iter()
                    .all(|e| e.phase != FlightHandoffPhase::Landed),
                "no ground agent exists yet"
            );
        }
        let flyer = flight.agent(id).expect("flyer");
        assert_eq!(flyer.state(), FlightAgentState::Landing);
        assert!(
            flyer.position().y < 1.0,
            "waits at the pad: {:?}",
            flyer.position()
        );
        assert_eq!((ground.len(), flight.stats().landings), (1, 0));

        ground.remove_agent(blocker).expect("the blocker is there");
        flight.step_with_ground(&cache, &mut ground, &mesh);
        let flyer = flight.agent(id).expect("flyer");
        assert_eq!(flyer.state(), FlightAgentState::Landed);
        assert!(ground.agent(flyer.ground_agent().expect("handed off")).is_some());
        assert_eq!(flight.stats().landings, 1);
    }

    /// The plugin steps without a navmesh for a frame while one is swapped. The ground crowd still exists,
    /// so the flyer must wait for it.
    #[test]
    fn the_plugin_holds_a_landing_while_the_navmesh_is_missing() {
        let (_, mesh, cache) = flat_pad();
        let (flight, id) = landing_flyer(&mesh, &cache);
        let mut world = World::new();
        world.insert_resource(cache);
        world.insert_resource(flight);
        world.insert_resource(NavCrowd::new(NavCrowdConfig::default()).expect("ground crowd"));
        let mut schedule = Schedule::default();
        schedule.add_systems(crowd::step_flight_crowd_system);
        for _ in 0..600 {
            schedule.run(&mut world);
        }
        let state = |world: &World| world.resource::<FlightCrowd>().agent(id).expect("flyer").state();
        assert_eq!(state(&world), FlightAgentState::Landing);
        world.insert_resource(mesh);
        schedule.run(&mut world);
        assert_eq!(state(&world), FlightAgentState::Landed);
        assert_eq!(world.resource::<NavCrowd>().len(), 1);
    }

    /// Without any ground crowd `Landed` with no ground agent is the documented end state.
    #[test]
    fn a_landing_without_a_ground_crowd_still_completes() {
        let (_, mesh, cache) = flat_pad();
        let (mut flight, id) = landing_flyer(&mesh, &cache);
        for _ in 0..600 {
            flight.step(&cache);
        }
        let flyer = flight.agent(id).expect("flyer");
        assert_eq!(flyer.state(), FlightAgentState::Landed);
        assert_eq!(flyer.ground_agent(), None);
    }

    #[test]
    fn invalid_ground_params_are_refused_when_the_flyer_is_added() {
        let params = FlightAgentParams {
            ground_params: CrowdAgentParams {
                radius: 0.0,
                ..CrowdAgentParams::default()
            },
            ..FlightAgentParams::default()
        };
        let err = FlightCrowd::default()
            .add_agent(Vec3::ZERO, params)
            .expect_err("it could never land");
        assert_eq!(err.code(), "nav_flight_invalid_agent_params");
    }

    #[test]
    fn failed_starts_spend_the_tick_budget_and_keep_the_scratch_pool() {
        let empty = FlightTileCache::empty(FlightNavParams::default()).expect("empty");
        let mut queue = FlightQueryQueue::new(4, 256);
        for tag in 0..100 {
            queue
                .submit(tag, Vec3::ZERO, Vec3::ONE, &FlightQueryConstraints::default())
                .expect("submit");
        }
        assert_eq!(queue.tick(&empty, 8, 4), 8);
        assert_eq!((queue.completed_len(), queue.pending_len()), (8, 92));
        assert_eq!(queue.scratch_pool.len(), 4, "every buffer is back in the pool");
        let mut ticks = 1;
        while queue.pending_len() > 0 {
            assert!(queue.tick(&empty, 8, 4) > 0);
            ticks += 1;
        }
        assert_eq!((ticks, queue.completed_len()), (13, 100));
        assert!(
            queue
                .drain_completed()
                .enumerate()
                .all(|(i, o)| o.tag == i as u64 && o.result == Err(FlightQueryError::EmptyOctree))
        );
    }

    /// Two flyers on a head-on course, 29 m apart, in a crowd with the given grid cell.
    fn head_on(grid_cell_size: f32) -> FlightCrowd {
        let mut flight = FlightCrowd::new(FlightCrowdConfig {
            grid_cell_size,
            ..FlightCrowdConfig::default()
        })
        .expect("crowd");
        let params = FlightAgentParams {
            neighbor_range: 30.0,
            time_horizon: 4.0,
            avoid_walls: false,
            ..FlightAgentParams::default()
        };
        let (a, b) = (Vec3::new(5.9, 0.0, 0.0), Vec3::new(34.9, 0.0, 0.0));
        for (from, to) in [(a, b), (b, a)] {
            let id = flight.add_agent(from, params).expect("flyer");
            let route = FlightRoute {
                waypoints: vec![from, to],
                waypoints_mm: vec![vec3_to_mm(from), vec3_to_mm(to)],
                length: 29.0,
                cost: 0,
                expansions: 0,
                snapped_start: false,
                snapped_goal: false,
                digest: 0,
            };
            flight.set_route(id, &route).expect("route");
        }
        flight
    }

    /// The grid cell size is a speed setting: it must not change which neighbors a flyer sees.
    #[test]
    fn neighbors_in_range_are_seen_for_every_grid_cell_size() {
        let empty = FlightTileCache::empty(FlightNavParams::default()).expect("empty");
        let mut wide = head_on(30.0);
        let mut fine = head_on(6.0);
        let mut finest = head_on(0.1);
        for step in 0..60 {
            for crowd in [&mut wide, &mut fine, &mut finest] {
                crowd.step(&empty);
            }
            assert_eq!(fine.state_digest(), wide.state_digest(), "step {step}");
            assert_eq!(finest.state_digest(), wide.state_digest(), "step {step}");
        }
        assert_eq!(
            fine.stats().orca_solves,
            120,
            "both flyers avoid from the first step"
        );
    }

    #[test]
    fn flyers_past_the_grid_index_range_step_without_overflow() {
        let mut flight = FlightCrowd::default();
        for x in [12_884_901_888.0, -12_884_901_888.0] {
            for _ in 0..2 {
                flight
                    .add_agent(Vec3::new(x, 0.0, 0.0), FlightAgentParams::default())
                    .expect("finite positions are accepted");
            }
        }
        flight.step(&FlightTileCache::empty(FlightNavParams::default()).expect("empty"));
        assert_eq!(flight.stats().orca_solves, 4, "each flyer sees its one neighbor");
        // The wall probe divides by the voxel size first, so a saturated position stays in range.
        let mut far = FlightCrowd::default();
        far.add_agent(Vec3::new(2_200_000.0, 0.0, 0.0), FlightAgentParams::default())
            .expect("flyer");
        let sky = FlightTileCache::build(
            FlightNavParams {
                bounds_min: Some(Vec3::ZERO),
                bounds_max: Some(Vec3::splat(31.0)),
                ..Default::default()
            },
            &[],
        )
        .expect("one tile");
        far.step(&sky);
        assert_eq!(far.stats().steps, 1);
    }

    #[test]
    fn reloading_a_cell_drops_the_tiles_it_no_longer_names() {
        let mut cache = FlightTileCache::empty(FlightNavParams::default()).expect("empty");
        let [a, b, c] = [0, 1, 2].map(|x| TileCoord::new(x, 0, 0));
        cache.load_cell(1, &[a, b, c], &[]).expect("load");
        cache.load_cell(2, &[c], &[]).expect("a second owner of c");
        assert_eq!(cache.load_cell(1, &[b], &[]).expect("reload"), 1);
        assert!(cache.octree().tile(a).is_none(), "a has no owner left");
        assert!(cache.octree().tile(b).is_some() && cache.octree().tile(c).is_some());
        assert_eq!(cache.unload_cell(1), 1);
        assert_eq!(cache.unload_cell(2), 1);
        assert_eq!(cache.tile_count(), 0);
    }

    #[test]
    fn a_refused_cell_load_changes_neither_tiles_nor_owners() {
        let [a, b] = [0, 1].map(|x| TileCoord::new(x, 0, 0));
        let mut one = FlightTileCache::empty(FlightNavParams::default()).expect("empty");
        one.load_cell(1, &[a], &[]).expect("load");
        let mut cache = FlightTileCache::empty(FlightNavParams {
            max_memory_bytes: one.memory_bytes().max(4096),
            ..Default::default()
        })
        .expect("empty");
        let mut tris = Vec::new();
        for x in [36.0, 42.0, 48.0, 54.0] {
            push_box_m(&mut tris, Vec3::new(x, 4.0, 4.0), Vec3::new(x + 1.0, 28.0, 28.0));
        }
        let digest = cache.content_digest();
        let err = cache.load_cell(1, &[a, b], &tris).expect_err("b does not fit");
        assert_eq!(err.code(), "nav_flight_memory_budget");
        assert_eq!((cache.tile_count(), cache.loaded_cell_count()), (0, 0));
        assert_eq!(cache.content_digest(), digest);
    }

    /// A thin sheet between the pad and the hover point. The pad's own inflated voxels are contact and stay
    /// passable, the sheet is not.
    fn sheeted(tris: &[[Vec3; 3]]) -> FlightTileCache {
        let mut tris = tris.to_vec();
        push_box_m(&mut tris, Vec3::new(-8.0, 8.2, -8.0), Vec3::new(8.0, 8.4, 8.0));
        pad_cache(&tris)
    }

    #[test]
    fn a_takeoff_does_not_rise_through_a_solid_sheet() {
        let (tris, mesh, open) = flat_pad();
        let blocked = sheeted(&tris);
        assert!(blocked.is_point_free(Vec3::new(0.0, 5.0, 0.0)));
        assert!(blocked.is_point_free(Vec3::new(0.0, 14.0, 0.0)));
        let mut ground = NavCrowd::new(NavCrowdConfig::default()).expect("ground crowd");
        let walker = ground
            .add_agent(&mesh, Vec3::ZERO, CrowdAgentParams::default())
            .expect("walker");
        let mut flight = FlightCrowd::default();
        let err = flight
            .takeoff_from_crowd(
                &mut ground,
                walker,
                &mesh,
                &blocked,
                FlightAgentParams::default(),
                14.0,
            )
            .expect_err("the corridor is closed");
        assert_eq!(err.code(), "nav_flight_handoff_failed");
        assert!(
            ground.agent(walker).is_some(),
            "a refused walker stays on the ground"
        );

        // The sheet appears after the take-off was accepted.
        let id = flight
            .takeoff_from_crowd(
                &mut ground,
                walker,
                &mesh,
                &open,
                FlightAgentParams::default(),
                14.0,
            )
            .expect("open sky");
        for _ in 0..600 {
            flight.step(&blocked);
        }
        let flyer = flight.agent(id).expect("flyer");
        assert_eq!(flyer.state(), FlightAgentState::TakingOff);
        assert!(
            (4.0..8.2).contains(&flyer.position().y),
            "held under the sheet: {:?}",
            flyer.position()
        );
        assert_eq!(flyer.velocity(), Vec3::ZERO);
        for _ in 0..600 {
            flight.step(&open);
        }
        assert_eq!(flight.stats().takeoffs, 1, "it goes on once the way is free");
    }

    #[test]
    fn a_landing_does_not_sink_through_a_solid_sheet() {
        let (tris, mesh, open) = flat_pad();
        let blocked = sheeted(&tris);
        let mut flight = FlightCrowd::default();
        let id = flight
            .add_agent(Vec3::new(0.0, 14.0, 0.0), FlightAgentParams::default())
            .expect("flyer");
        let land = |flight: &mut FlightCrowd, cache: &FlightTileCache| {
            flight.request_landing(
                id,
                &mesh,
                cache,
                Some(Vec3::ZERO),
                14.0,
                &FlightQueryConstraints::default(),
            )
        };
        let err = land(&mut flight, &blocked).expect_err("the corridor is closed");
        assert_eq!(err.code(), "nav_flight_handoff_failed");
        land(&mut flight, &open).expect("open sky");
        for _ in 0..600 {
            flight.step(&blocked);
        }
        let flyer = flight.agent(id).expect("flyer");
        assert_eq!(flyer.state(), FlightAgentState::Landing);
        assert!(
            flyer.position().y > 8.4,
            "held over the sheet: {:?}",
            flyer.position()
        );
        assert_eq!(flyer.velocity(), Vec3::ZERO);
        for _ in 0..600 {
            flight.step(&open);
        }
        assert_eq!(flight.stats().landings, 1, "it goes on once the way is free");
    }

    /// Every flight radius and voxel size buries the pad itself in occupied voxels. That is contact, not an
    /// obstacle, on flat ground and on a slope.
    #[test]
    fn normal_landings_and_takeoffs_pass_for_every_radius_and_slope() {
        for rise in [0.0, 12.0] {
            let p = |x: f32, z: f32| Vec3::new(x, (x + 16.0) / 32.0 * rise, z);
            let tris = [
                [p(-16.0, -16.0), p(-16.0, 16.0), p(16.0, 16.0)],
                [p(-16.0, -16.0), p(16.0, 16.0), p(16.0, -16.0)],
            ];
            let mesh = NavMeshBuilder::default().build(&tris).expect("ground navmesh");
            for (voxel_size, agent_radius) in [(0.5, 0.0), (0.5, 0.5), (1.0, 0.5), (1.0, 3.0), (2.0, 1.0)] {
                let what = format!("rise {rise}, voxel {voxel_size}, radius {agent_radius}");
                let cache = FlightTileCache::build(
                    FlightNavParams {
                        voxel_size,
                        agent_radius,
                        bounds_min: Some(Vec3::new(-32.0, -8.0, -32.0)),
                        bounds_max: Some(Vec3::new(31.0, 40.0, 31.0)),
                        ..Default::default()
                    },
                    &tris,
                )
                .expect("flight cache");
                let mut ground = NavCrowd::new(NavCrowdConfig::default()).expect("ground crowd");
                let mut flight = FlightCrowd::default();
                let mut flyers = Vec::new();
                for x in [-9.0, -3.3, 2.7, 8.1] {
                    let walker = ground
                        .add_agent(&mesh, p(x, x * 0.7), CrowdAgentParams::default())
                        .expect("walker");
                    let id = flight
                        .takeoff_from_crowd(
                            &mut ground,
                            walker,
                            &mesh,
                            &cache,
                            FlightAgentParams::default(),
                            12.0,
                        )
                        .unwrap_or_else(|e| panic!("{what}: take-off at {x}: {e}"));
                    flyers.push((id, x));
                }
                for _ in 0..300 {
                    flight.step(&cache);
                }
                assert_eq!(flight.stats().takeoffs, 4, "{what}");
                for &(id, x) in &flyers {
                    flight
                        .request_landing(
                            id,
                            &mesh,
                            &cache,
                            Some(p(x, x * 0.7)),
                            12.0,
                            &FlightQueryConstraints::default(),
                        )
                        .unwrap_or_else(|e| panic!("{what}: landing at {x}: {e}"));
                }
                for _ in 0..600 {
                    flight.step(&cache);
                }
                assert_eq!(flight.stats().landings, 4, "{what}");
            }
        }
    }

    #[test]
    fn a_crowd_keeps_at_most_the_documented_number_of_handoff_links() {
        let mut links = vec![FlightHandoffLink::new(Vec3::ZERO, Vec3::Y); MAX_FLIGHT_HANDOFF_LINKS + 1];
        for (i, link) in links.iter_mut().enumerate() {
            link.user_id = i as u64;
        }
        let mut flight = FlightCrowd::default();
        flight.set_handoff_links(links);
        let kept = flight.handoff_links();
        assert_eq!(kept.len(), MAX_FLIGHT_HANDOFF_LINKS);
        assert!(kept.iter().enumerate().all(|(i, l)| l.user_id == i as u64));
    }
}
