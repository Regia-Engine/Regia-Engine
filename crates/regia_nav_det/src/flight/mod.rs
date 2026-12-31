// SPDX-License-Identifier: MPL-2.0
//! Deterministic sparse voxel octree (SVO) volumetric flight navigation (ADR-17305).
//!
//! Builds a tiled 3D sparse voxel octree with 4×4×4 (`u64`) bitmask leaves, conservative
//! per-agent radius inflation, 6-direction neighbor links across levels and across tile borders,
//! incremental single-tile/region rebuilds, bounded memory reporting, and any-angle Lazy Theta*
//! pathfinding with time-sliced resumable jobs.
//!
//! Everything in this module uses exact integer coordinates (millimeters and integer voxel
//! indices), fixed iteration order (`BTreeMap` / sorted slices, zero `HashMap` iteration), and
//! integer `u64::isqrt` distances, producing bit-identical octrees, paths, and digests across
//! thread counts and CPU architectures (`x86_64` and `aarch64`).

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use serde::{Deserialize, Serialize};

pub mod query;
mod solid;
mod voxelize;

pub use query::{
    FLIGHT_MAX_EXPANSIONS_DEFAULT, FLIGHT_MAX_NO_FLY_VOLUMES, FLIGHT_SNAP_RADIUS_DEFAULT_MM,
    FlightConstraints, FlightCostParams, FlightJobStatus, FlightPath, FlightPathJob, FlightQueryError,
    FlightScratch, NoFlyVolume,
};
pub(crate) use voxelize::leaf_bit;

/// Version of the deterministic flight navigation answer bits (ADR-17305). Bumped whenever any
/// change alters the canonical octree or path digest for the same inputs.
pub const FLIGHT_NAV_BITS_VERSION: u32 = 2;

/// Default fine voxel edge length in millimeters (1.0 m).
pub const DEFAULT_VOXEL_MM: i32 = 1_000;

/// Default tile edge length in fine voxels (32 → 32 m cube at 1 m voxel, 16 m cube at 0.5 m).
pub const DEFAULT_TILE_VOXELS: u16 = 32;

/// Smallest supported tile edge length in fine voxels (2 octree levels: 8×8×8 = 2×2×2 leaf bricks).
pub const MIN_TILE_VOXELS: u16 = 8;

/// Largest supported tile edge length in fine voxels (5 octree levels: 64×64×64 = 16×16×16 bricks).
pub const MAX_TILE_VOXELS: u16 = 64;

/// Default memory ceiling for a [`FlightOctree`] in bytes (64 MiB).
pub const DEFAULT_MAX_MEMORY_BYTES: usize = 64 * 1024 * 1024;

/// Maximum tiles allowed in a single [`FlightOctree`].
pub const MAX_FLIGHT_TILES: usize = 1_048_576;

/// Maximum `(triangle, tile)` pairs one build bins, about 256 MiB of indices. A triangle takes one pair for
/// every tile its radius-inflated box touches, so real maps stay near a few pairs per triangle.
pub const MAX_FLIGHT_BIN_ENTRIES: usize = 1 << 26;

/// Six face directions in fixed canonical order: `-X, +X, -Y, +Y, -Z, +Z`.
pub(crate) const FACE_DELTAS: [[i32; 3]; 6] = [
    [-1, 0, 0],
    [1, 0, 0],
    [0, -1, 0],
    [0, 1, 0],
    [0, 0, -1],
    [0, 0, 1],
];

/// Narrow a world millimeter coordinate to `i32`. The tiles at the edge of the range reach past it.
#[inline]
pub(crate) fn clamp_mm(v: i64) -> i32 {
    v.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32
}

/// Opposite face index for each of the 6 directions.
#[inline]
pub(crate) const fn opposite_face(dir: usize) -> usize {
    dir ^ 1
}

/// Build parameters for a [`FlightOctree`] (all coordinates and sizes in integer millimeters).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FlightBuildParams {
    /// Fine leaf voxel edge length in millimeters (`100..=10_000`; default 1000 mm = 1 m).
    pub voxel_size_mm: i32,
    /// Tile edge length in fine voxels: must be `8`, `16`, `32`, or `64` (default 32).
    pub tile_voxels: u16,
    /// Agent collision radius in millimeters (`0..=50_000`; default 500 mm = 0.5 m).
    /// Every triangle is conservatively inflated by this radius when marking occupied voxels.
    pub agent_radius_mm: i32,
    /// Hard memory ceiling in bytes (`>= 4096`; default 64 MiB). Builds or incremental updates
    /// that would exceed this limit return [`FlightBuildError::MemoryBudgetExceeded`].
    pub max_memory_bytes: usize,
    /// Optional explicit minimum world bound in millimeters (snapped down to tile borders).
    /// When `None`, derived from the input triangles with one tile of open-sky padding.
    pub bounds_min_mm: Option<[i32; 3]>,
    /// Optional explicit maximum world bound in millimeters (snapped up to tile borders).
    /// When `None`, derived from the input triangles with one tile of open-sky padding.
    pub bounds_max_mm: Option<[i32; 3]>,
    /// Extra open-sky clearance added above the highest triangle when `bounds_max_mm` is `None`,
    /// in millimeters (default 32_000 mm = 32 m).
    pub sky_padding_mm: i32,
}

impl Default for FlightBuildParams {
    fn default() -> Self {
        Self {
            voxel_size_mm: DEFAULT_VOXEL_MM,
            tile_voxels: DEFAULT_TILE_VOXELS,
            agent_radius_mm: 500,
            max_memory_bytes: DEFAULT_MAX_MEMORY_BYTES,
            bounds_min_mm: None,
            bounds_max_mm: None,
            sky_padding_mm: 32_000,
        }
    }
}

impl FlightBuildParams {
    /// Validates every parameter before building.
    pub fn validate(&self) -> Result<(), FlightBuildError> {
        if !(100..=10_000).contains(&self.voxel_size_mm) {
            return Err(FlightBuildError::InvalidParams(
                "voxel_size_mm must be within 100..=10000",
            ));
        }
        if !matches!(self.tile_voxels, 8 | 16 | 32 | 64) {
            return Err(FlightBuildError::InvalidParams(
                "tile_voxels must be one of 8, 16, 32, or 64",
            ));
        }
        if !(0..=50_000).contains(&self.agent_radius_mm) {
            return Err(FlightBuildError::InvalidParams(
                "agent_radius_mm must be within 0..=50000",
            ));
        }
        if self.max_memory_bytes < 4096 {
            return Err(FlightBuildError::InvalidParams(
                "max_memory_bytes must be at least 4096",
            ));
        }
        if self.sky_padding_mm < 0 {
            return Err(FlightBuildError::InvalidParams(
                "sky_padding_mm must be non-negative",
            ));
        }
        if let (Some(lo), Some(hi)) = (self.bounds_min_mm, self.bounds_max_mm)
            && (lo[0] > hi[0] || lo[1] > hi[1] || lo[2] > hi[2])
        {
            return Err(FlightBuildError::InvalidParams(
                "bounds_min_mm must not exceed bounds_max_mm on any axis",
            ));
        }
        Ok(())
    }

    /// Log2 of `tile_voxels` (`3` for 8, `4` for 16, `5` for 32, `6` for 64).
    #[inline]
    pub const fn root_size_log2(&self) -> u8 {
        self.tile_voxels.trailing_zeros() as u8
    }

    /// Edge length of one tile in millimeters.
    #[inline]
    pub const fn tile_size_mm(&self) -> i64 {
        (self.tile_voxels as i64) * (self.voxel_size_mm as i64)
    }
}

/// Why a flight octree build or incremental update failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum FlightBuildError {
    /// No geometry and no explicit bounds were given.
    #[error("flight octree build received no geometry and no explicit bounds")]
    NoGeometry,
    /// One or more build parameters are out of range.
    #[error("invalid flight octree parameters: {0}")]
    InvalidParams(&'static str),
    /// The build or update would exceed [`FlightBuildParams::max_memory_bytes`].
    #[error("flight octree memory budget exceeded: needed {needed} bytes, limit {limit} bytes")]
    MemoryBudgetExceeded {
        /// Bytes the octree needs at least: a build stops at the first tile over the limit.
        needed: usize,
        /// Configured budget limit.
        limit: usize,
    },
    /// Too many tiles requested for one octree.
    #[error("flight octree tile count {count} exceeds maximum {max}")]
    TooManyTiles {
        /// Requested tile count.
        count: usize,
        /// Maximum permitted tiles.
        max: usize,
    },
    /// Invalid region bounds passed to an incremental rebuild.
    #[error("invalid flight rebuild region: {0}")]
    InvalidRegion(&'static str),
}

impl FlightBuildError {
    /// Stable lowercase reason code for the agent protocol.
    pub fn code(&self) -> &'static str {
        match self {
            Self::NoGeometry => "nav_flight_no_geometry",
            Self::InvalidParams(_) => "nav_flight_invalid_params",
            Self::MemoryBudgetExceeded { .. } => "nav_flight_memory_budget",
            Self::TooManyTiles { .. } => "nav_flight_too_many_tiles",
            Self::InvalidRegion(_) => "nav_flight_invalid_region",
        }
    }
}

/// Integer 3D tile coordinate in a [`FlightOctree`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize)]
pub struct TileCoord {
    /// Tile X index.
    pub x: i32,
    /// Tile Y index (vertical).
    pub y: i32,
    /// Tile Z index.
    pub z: i32,
}

impl TileCoord {
    /// Creates a tile coordinate.
    #[inline]
    pub const fn new(x: i32, y: i32, z: i32) -> Self {
        Self { x, y, z }
    }

    /// Returns the adjacent tile coordinate across face `dir` (`0..6`).
    #[inline]
    pub const fn step(self, dir: usize) -> Self {
        let d = FACE_DELTAS[dir];
        Self {
            x: self.x + d[0],
            y: self.y + d[1],
            z: self.z + d[2],
        }
    }
}

/// Occupancy classification of one octree node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[repr(u8)]
pub enum NodeKind {
    /// Entire node volume is free of obstacles (inflated by agent radius).
    Free = 0,
    /// Entire node volume is occupied.
    Occupied = 1,
    /// Interior node subdivided into 8 contiguous children at `payload..payload + 8`.
    Mixed = 2,
    /// 4×4×4 fine voxel leaf brick (`size_log2 == 2`); `payload` indexes `FlightTile::leaf_masks`.
    LeafMask = 3,
}

/// Directed link from an octree node face to an equal-size or coarser node in this or an adjacent
/// tile.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct NodeLink {
    /// Dense slot index in [`FlightOctree`] (`u32::MAX` when no neighbor exists).
    pub tile: u32,
    /// Node index inside that tile's node array.
    pub node: u32,
}

impl NodeLink {
    /// Sentinel indicating no neighbor (outside loaded tiles).
    pub const NONE: Self = Self {
        tile: u32::MAX,
        node: u32::MAX,
    };

    /// Whether this link targets a loaded node.
    #[inline]
    pub const fn is_some(self) -> bool {
        self.tile != u32::MAX
    }
}

/// One node in a [`FlightTile`]'s sparse voxel octree.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct OctreeNode {
    /// Log2 of node edge length in fine voxels (`2` = 4³ leaf brick, up to `6` = 64³ root).
    pub size_log2: u8,
    /// Node occupancy kind.
    pub kind: NodeKind,
    /// Parent node index within this tile (`u32::MAX` for root).
    pub parent: u32,
    /// Child base index for [`NodeKind::Mixed`], or leaf mask index for [`NodeKind::LeafMask`].
    pub payload: u32,
    /// Tile-local minimum corner in fine voxel units `(0..tile_voxels)`.
    pub voxel_min: [u16; 3],
    /// Precomputed 6-direction face links `[-X, +X, -Y, +Y, -Z, +Z]`, across levels and across
    /// tile borders.
    pub neighbors: [NodeLink; 6],
}

/// Compact identifier for any navigable free volume in a [`FlightOctree`], from a single fine
/// voxel (`size_log2 == 0`) up to a whole open-sky tile (`size_log2 == 6`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct FlightNodeId(pub u64);

impl FlightNodeId {
    /// Packs `(tile_slot, size_log2, vx, vy, vz)` into a unique 64-bit identifier.
    /// `vx, vy, vz` must lie in `0..64` and `size_log2` in `0..=6`.
    #[inline]
    pub const fn pack(tile_slot: u32, size_log2: u8, vx: u8, vy: u8, vz: u8) -> Self {
        let low = ((size_log2 as u64 & 0xF) << 18)
            | ((vz as u64 & 0x3F) << 12)
            | ((vy as u64 & 0x3F) << 6)
            | (vx as u64 & 0x3F);
        Self(((tile_slot as u64) << 24) | low)
    }

    /// Tile slot index.
    #[inline]
    pub const fn tile_slot(self) -> u32 {
        (self.0 >> 24) as u32
    }

    /// Log2 edge length in fine voxels (`0..=6`).
    #[inline]
    pub const fn size_log2(self) -> u8 {
        ((self.0 >> 18) & 0xF) as u8
    }

    /// Tile-local fine voxel minimum X (`0..64`).
    #[inline]
    pub const fn vx(self) -> u8 {
        (self.0 & 0x3F) as u8
    }

    /// Tile-local fine voxel minimum Y (`0..64`).
    #[inline]
    pub const fn vy(self) -> u8 {
        ((self.0 >> 6) & 0x3F) as u8
    }

    /// Tile-local fine voxel minimum Z (`0..64`).
    #[inline]
    pub const fn vz(self) -> u8 {
        ((self.0 >> 12) & 0x3F) as u8
    }
}

/// Refuse a tile whose own or neighboring voxel indices do not fit in `i32`. Tiles derived from
/// millimeter bounds always fit.
fn check_tile_coord(params: &FlightBuildParams, coord: TileCoord) -> Result<(), FlightBuildError> {
    let limit = i32::MAX / i32::from(params.tile_voxels) - 1;
    if [coord.x, coord.y, coord.z]
        .iter()
        .all(|v| (-limit..limit).contains(v))
    {
        Ok(())
    } else {
        Err(FlightBuildError::InvalidRegion(
            "tile coordinate is outside the voxel index range",
        ))
    }
}

/// One cubic tile of a [`FlightOctree`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FlightTile {
    /// World tile coordinate.
    pub coord: TileCoord,
    /// Octree nodes (`nodes[0]` is always the tile root).
    pub nodes: Vec<OctreeNode>,
    /// 4×4×4 fine-voxel occupancy bitmasks (1 = occupied, 0 = free), indexed by
    /// `OctreeNode::payload` when `kind == NodeKind::LeafMask`.
    pub leaf_masks: Vec<u64>,
    /// Count of occupied fine voxels in this tile.
    pub occupied_voxels: u32,
}

impl FlightTile {
    /// Approximate heap + struct memory footprint of this tile in bytes.
    pub fn memory_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + self.nodes.len() * std::mem::size_of::<OctreeNode>()
            + self.leaf_masks.len() * std::mem::size_of::<u64>()
    }

    /// Walks down from root to the node containing tile-local voxel `(lx, ly, lz)`, stopping at
    /// either a non-`Mixed` node or a node whose `size_log2 == stop_size_log2`.
    pub(crate) fn descend(&self, lx: u16, ly: u16, lz: u16, stop_size_log2: u8) -> u32 {
        let mut idx = 0u32;
        loop {
            let n = &self.nodes[idx as usize];
            if n.kind != NodeKind::Mixed || n.size_log2 <= stop_size_log2 {
                return idx;
            }
            let half = 1u16 << (n.size_log2 - 1);
            let ox = u32::from(lx >= n.voxel_min[0] + half);
            let oy = u32::from(ly >= n.voxel_min[1] + half);
            let oz = u32::from(lz >= n.voxel_min[2] + half);
            let oct = ox | (oy << 1) | (oz << 2);
            idx = n.payload + oct;
        }
    }

    /// Whether tile-local fine voxel `(lx, ly, lz)` is occupied.
    pub fn is_local_voxel_occupied(&self, lx: u16, ly: u16, lz: u16) -> bool {
        let idx = self.descend(lx, ly, lz, 2);
        let n = &self.nodes[idx as usize];
        match n.kind {
            NodeKind::Free => false,
            NodeKind::Occupied => true,
            NodeKind::LeafMask => {
                let mask = self.leaf_masks[n.payload as usize];
                let bit = leaf_bit(
                    (lx - n.voxel_min[0]) as u8,
                    (ly - n.voxel_min[1]) as u8,
                    (lz - n.voxel_min[2]) as u8,
                );
                ((mask >> bit) & 1) != 0
            }
            NodeKind::Mixed => false,
        }
    }
}

/// One pre-binned tile and the shared closed collision surfaces for a parallel build.
#[derive(Debug)]
pub struct FlightTileInput {
    params: FlightBuildParams,
    coord: TileCoord,
    /// The whole input soup, shared by every tile.
    soup: Arc<[[[i32; 3]; 3]]>,
    /// Indices into `soup` of the triangles whose inflated box touches this tile.
    triangles: Vec<u32>,
    shells: Arc<[solid::Shell]>,
}

impl FlightTileInput {
    /// Voxelizes this tile independently. Assemble the results with [`FlightOctree::from_tiles`].
    pub fn build(&self) -> FlightTile {
        let triangles: Vec<_> = self.triangles.iter().map(|&i| self.soup[i as usize]).collect();
        voxelize::build_prepared(&self.params, self.coord, &triangles, &self.shells)
    }
}

/// Bookkeeping bytes one loaded tile costs beside its own nodes and masks.
const TILE_ENTRY_BYTES: usize = std::mem::size_of::<Option<FlightTile>>() + TILE_MAP_BYTES;

/// The part of [`TILE_ENTRY_BYTES`] that unloading a tile gives back. Its slot stays allocated for reuse.
const TILE_MAP_BYTES: usize = std::mem::size_of::<(TileCoord, u32)>() + 24;

/// Running memory total of one build, shared by every worker that voxelizes part of it.
///
/// Tile sizes only add up, so whether a build is refused does not depend on the worker count or on
/// the order in which tiles finish. Only the reported `needed` bytes can differ between runs.
#[derive(Debug)]
pub struct FlightBuildBudget {
    used: AtomicUsize,
    limit: usize,
}

impl FlightBuildBudget {
    /// Starts the budget of a build of `tiles` tiles. Fails when the tiles alone, all of them empty
    /// sky, are already over [`FlightBuildParams::max_memory_bytes`].
    pub fn new(params: &FlightBuildParams, tiles: usize) -> Result<Self, FlightBuildError> {
        let limit = params.max_memory_bytes;
        let empty_tile = std::mem::size_of::<FlightTile>() + std::mem::size_of::<OctreeNode>();
        let base = std::mem::size_of::<FlightOctree>().saturating_add(tiles.saturating_mul(TILE_ENTRY_BYTES));
        let needed = base.saturating_add(tiles.saturating_mul(empty_tile));
        if needed > limit {
            return Err(FlightBuildError::MemoryBudgetExceeded { needed, limit });
        }
        Ok(Self {
            used: AtomicUsize::new(base),
            limit,
        })
    }

    /// Voxelizes `inputs` in order and stops at the first tile that takes the build over its limit.
    pub fn build_tiles(&self, inputs: &[FlightTileInput]) -> Result<Vec<FlightTile>, FlightBuildError> {
        let mut built = Vec::with_capacity(inputs.len());
        for input in inputs {
            let tile = input.build();
            let bytes = tile.memory_bytes();
            let needed = self
                .used
                .fetch_add(bytes, Ordering::Relaxed)
                .saturating_add(bytes);
            if needed > self.limit {
                return Err(FlightBuildError::MemoryBudgetExceeded {
                    needed,
                    limit: self.limit,
                });
            }
            built.push(tile);
        }
        Ok(built)
    }
}

/// Summary of an incremental single-tile rebuild.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FlightTileRebuild {
    /// Coordinate of the rebuilt tile.
    pub coord: TileCoord,
    /// Octree node count after rebuild.
    pub nodes: usize,
    /// Leaf brick count after rebuild.
    pub leaf_bricks: usize,
    /// Occupied fine voxels in the tile after rebuild.
    pub occupied_voxels: u32,
    /// Total octree memory bytes after rebuild.
    pub memory_bytes: usize,
    /// Octree revision after rebuild.
    pub revision: u64,
}

/// Summary of an incremental multi-tile region rebuild.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FlightRegionRebuild {
    /// Tile coordinates rebuilt in canonical sorted order.
    pub rebuilt: Vec<TileCoord>,
    /// Total octree memory bytes after rebuild.
    pub memory_bytes: usize,
    /// Octree revision after rebuild.
    pub revision: u64,
}

/// Tiled sparse voxel octree for 3D flying-agent navigation (ADR-17305).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlightOctree {
    params: FlightBuildParams,
    tiles: Vec<Option<FlightTile>>,
    tile_map: BTreeMap<TileCoord, u32>,
    free_slots: Vec<u32>,
    revision: u64,
    // Clones share this token until a tile changes. Independent builds can have equal revision
    // counters but different slot layouts. The token never participates in ordering or hashing.
    snapshot: Arc<()>,
    memory_bytes: usize,
}

impl FlightOctree {
    /// Creates an empty octree with validated `params` (for streaming or incremental tile loading).
    pub fn empty(params: FlightBuildParams) -> Result<Self, FlightBuildError> {
        params.validate()?;
        Ok(Self {
            params,
            tiles: Vec::new(),
            tile_map: BTreeMap::new(),
            free_slots: Vec::new(),
            revision: 0,
            snapshot: Arc::new(()),
            memory_bytes: std::mem::size_of::<Self>(),
        })
    }

    /// Computes the inclusive `(min_tile, max_tile)` range that [`Self::build`] covers for
    /// `params` and `triangles_mm`.
    pub fn tile_range_for(
        params: &FlightBuildParams,
        triangles_mm: &[[[i32; 3]; 3]],
    ) -> Result<(TileCoord, TileCoord), FlightBuildError> {
        params.validate()?;
        let (min_mm, max_mm) = match (params.bounds_min_mm, params.bounds_max_mm) {
            (Some(lo), Some(hi)) => (
                [i64::from(lo[0]), i64::from(lo[1]), i64::from(lo[2])],
                [i64::from(hi[0]), i64::from(hi[1]), i64::from(hi[2])],
            ),
            (opt_lo, opt_hi) => {
                if triangles_mm.is_empty() {
                    return Err(FlightBuildError::NoGeometry);
                }
                let mut lo = [i64::MAX; 3];
                let mut hi = [i64::MIN; 3];
                for tri in triangles_mm {
                    for v in tri {
                        for axis in 0..3 {
                            let c = i64::from(v[axis]);
                            lo[axis] = lo[axis].min(c);
                            hi[axis] = hi[axis].max(c);
                        }
                    }
                }
                let r = i64::from(params.agent_radius_mm);
                let pad = i64::from(params.voxel_size_mm);
                let auto_lo = [lo[0] - r - pad, lo[1] - r - pad, lo[2] - r - pad];
                let auto_hi = [
                    hi[0] + r + pad,
                    hi[1] + r + pad + i64::from(params.sky_padding_mm),
                    hi[2] + r + pad,
                ];
                let final_lo =
                    opt_lo.map_or(auto_lo, |b| [i64::from(b[0]), i64::from(b[1]), i64::from(b[2])]);
                let final_hi =
                    opt_hi.map_or(auto_hi, |b| [i64::from(b[0]), i64::from(b[1]), i64::from(b[2])]);
                if final_lo[0] > final_hi[0] || final_lo[1] > final_hi[1] || final_lo[2] > final_hi[2] {
                    return Err(FlightBuildError::InvalidParams("derived bounds have min > max"));
                }
                (final_lo, final_hi)
            }
        };

        let tile_mm = params.tile_size_mm();
        let min_tile = TileCoord::new(
            min_mm[0].div_euclid(tile_mm) as i32,
            min_mm[1].div_euclid(tile_mm) as i32,
            min_mm[2].div_euclid(tile_mm) as i32,
        );
        let max_tile = TileCoord::new(
            max_mm[0].div_euclid(tile_mm) as i32,
            max_mm[1].div_euclid(tile_mm) as i32,
            max_mm[2].div_euclid(tile_mm) as i32,
        );
        let nx = (i64::from(max_tile.x) - i64::from(min_tile.x) + 1).max(0);
        let ny = (i64::from(max_tile.y) - i64::from(min_tile.y) + 1).max(0);
        let nz = (i64::from(max_tile.z) - i64::from(min_tile.z) + 1).max(0);
        let total = nx.saturating_mul(ny).saturating_mul(nz);
        if total as usize > MAX_FLIGHT_TILES {
            return Err(FlightBuildError::TooManyTiles {
                count: total as usize,
                max: MAX_FLIGHT_TILES,
            });
        }
        Ok((min_tile, max_tile))
    }

    /// Builds a single standalone [`FlightTile`] for `coord`. Pure and stateless: safe for
    /// parallel callers to invoke across worker threads and assemble via [`Self::from_tiles`].
    pub fn build_single_tile(
        params: &FlightBuildParams,
        coord: TileCoord,
        triangles_mm: &[[[i32; 3]; 3]],
    ) -> FlightTile {
        voxelize::build_tile(params, coord, triangles_mm)
    }

    /// Assembles a [`FlightOctree`] from prebuilt tiles in canonical `(x, y, z)` order, enforcing
    /// [`FlightBuildParams::max_memory_bytes`] and linking all 6 neighbor directions across levels
    /// and tile borders.
    pub fn from_tiles(
        params: FlightBuildParams,
        mut built: Vec<FlightTile>,
    ) -> Result<Self, FlightBuildError> {
        let _span = tracing::info_span!("det_flight_from_tiles", tiles = built.len()).entered();
        params.validate()?;
        if built.len() > MAX_FLIGHT_TILES {
            return Err(FlightBuildError::TooManyTiles {
                count: built.len(),
                max: MAX_FLIGHT_TILES,
            });
        }
        for tile in &built {
            check_tile_coord(&params, tile.coord)?;
        }
        built.sort_by_key(|t| t.coord);
        built.dedup_by_key(|t| t.coord);

        let mut memory_bytes = std::mem::size_of::<Self>() + built.len() * TILE_ENTRY_BYTES;
        for t in &built {
            memory_bytes = memory_bytes.saturating_add(t.memory_bytes());
        }
        if memory_bytes > params.max_memory_bytes {
            return Err(FlightBuildError::MemoryBudgetExceeded {
                needed: memory_bytes,
                limit: params.max_memory_bytes,
            });
        }

        let mut tile_map = BTreeMap::new();
        let mut tiles = Vec::with_capacity(built.len());
        for (slot, tile) in built.into_iter().enumerate() {
            tile_map.insert(tile.coord, slot as u32);
            tiles.push(Some(tile));
        }

        let mut octree = Self {
            params,
            tiles,
            tile_map,
            free_slots: Vec::new(),
            revision: 1,
            snapshot: Arc::new(()),
            memory_bytes,
        };
        octree.link_all_tiles();
        Ok(octree)
    }

    /// Builds a complete [`FlightOctree`] sequentially from integer-millimeter triangles.
    pub fn build(
        params: FlightBuildParams,
        triangles_mm: &[[[i32; 3]; 3]],
    ) -> Result<Self, FlightBuildError> {
        let _span = tracing::info_span!("det_flight_build", triangles = triangles_mm.len()).entered();
        let inputs = Self::tile_inputs(params, triangles_mm)?;
        let built = FlightBuildBudget::new(&params, inputs.len())?.build_tiles(&inputs)?;
        Self::from_tiles(params, built)
    }

    /// Bins surface triangles by tile and identifies closed components before partitioning.
    /// Both serial and worker builds use this canonical order and the same solid interiors.
    ///
    /// More than [`MAX_FLIGHT_BIN_ENTRIES`] triangle and tile pairs are refused with
    /// [`FlightBuildError::MemoryBudgetExceeded`] before any pair is stored.
    pub fn tile_inputs(
        params: FlightBuildParams,
        triangles_mm: &[[[i32; 3]; 3]],
    ) -> Result<Vec<FlightTileInput>, FlightBuildError> {
        let (min_tile, max_tile) = Self::tile_range_for(&params, triangles_mm)?;

        // Spatial binning of triangles into touched tiles (inflated by agent_radius_mm) so
        // per-tile build does not scan unrelated geometry across the whole map.
        let tile_mm = params.tile_size_mm();
        let radius_mm = i64::from(params.agent_radius_mm);
        let nx = (max_tile.x - min_tile.x + 1) as usize;
        let ny = (max_tile.y - min_tile.y + 1) as usize;
        let nz = (max_tile.z - min_tile.z + 1) as usize;
        let total = nx * ny * nz;
        // Refuse a range that cannot fit before allocating one bucket per tile.
        FlightBuildBudget::new(&params, total)?;
        // Inclusive tile box a triangle touches, clipped to the build range. Empty when it misses it.
        let touched = |tri: &[[i32; 3]; 3]| {
            let mut tmin = [i64::MAX; 3];
            let mut tmax = [i64::MIN; 3];
            for v in tri {
                for a in 0..3 {
                    let c = i64::from(v[a]);
                    tmin[a] = tmin[a].min(c);
                    tmax[a] = tmax[a].max(c);
                }
            }
            let first = [min_tile.x, min_tile.y, min_tile.z];
            let last = [max_tile.x, max_tile.y, max_tile.z];
            std::array::from_fn::<_, 3, _>(|a| {
                let lo = ((tmin[a] - radius_mm).div_euclid(tile_mm) as i32).max(first[a]);
                let hi = ((tmax[a] + radius_mm).div_euclid(tile_mm) as i32).min(last[a]);
                (lo, hi)
            })
        };
        let entries = triangles_mm.iter().fold(0usize, |sum, tri| {
            let tiles = touched(tri)
                .iter()
                .map(|&(lo, hi)| (i64::from(hi) - i64::from(lo) + 1).max(0) as usize)
                .fold(1usize, usize::saturating_mul);
            sum.saturating_add(tiles)
        });
        let index_bytes = std::mem::size_of::<u32>();
        if entries > MAX_FLIGHT_BIN_ENTRIES || u32::try_from(triangles_mm.len()).is_err() {
            return Err(FlightBuildError::MemoryBudgetExceeded {
                needed: entries.max(triangles_mm.len()).saturating_mul(index_bytes),
                limit: MAX_FLIGHT_BIN_ENTRIES * index_bytes,
            });
        }

        let mut buckets: Vec<Vec<u32>> = vec![Vec::new(); total];
        for (index, tri) in triangles_mm.iter().enumerate() {
            let [(x0, x1), (y0, y1), (z0, z1)] = touched(tri);
            for tx in x0..=x1 {
                for ty in y0..=y1 {
                    for tz in z0..=z1 {
                        let idx = ((tx - min_tile.x) as usize * ny + (ty - min_tile.y) as usize) * nz
                            + (tz - min_tile.z) as usize;
                        buckets[idx].push(index as u32);
                    }
                }
            }
        }

        let soup: Arc<[[[i32; 3]; 3]]> = triangles_mm.into();
        let shells: Arc<[solid::Shell]> = solid::closed_shells(triangles_mm).into();
        let mut inputs = Vec::with_capacity(total);
        for (i, triangles) in buckets.into_iter().enumerate() {
            let coord = TileCoord::new(
                min_tile.x + (i / (ny * nz)) as i32,
                min_tile.y + ((i / nz) % ny) as i32,
                min_tile.z + (i % nz) as i32,
            );
            inputs.push(FlightTileInput {
                params,
                coord,
                soup: Arc::clone(&soup),
                triangles,
                shells: Arc::clone(&shells),
            });
        }
        Ok(inputs)
    }

    /// World millimeter box `[min, max]` that affects `coord` (expanded by `agent_radius_mm`).
    pub fn tile_window_mm(&self, coord: TileCoord) -> ([i32; 3], [i32; 3]) {
        let tile_mm = self.params.tile_size_mm();
        let r = i64::from(self.params.agent_radius_mm);
        let lo = [
            (i64::from(coord.x) * tile_mm - r).clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32,
            (i64::from(coord.y) * tile_mm - r).clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32,
            (i64::from(coord.z) * tile_mm - r).clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32,
        ];
        let hi = [
            ((i64::from(coord.x) + 1) * tile_mm + r).clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32,
            ((i64::from(coord.y) + 1) * tile_mm + r).clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32,
            ((i64::from(coord.z) + 1) * tile_mm + r).clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32,
        ];
        (lo, hi)
    }

    /// Incrementally builds or replaces one tile `coord` from `triangles_mm`, relinking only
    /// `coord` and its up to 6 face-adjacent neighbor tiles.
    pub fn rebuild_tile(
        &mut self,
        coord: TileCoord,
        triangles_mm: &[[[i32; 3]; 3]],
    ) -> Result<FlightTileRebuild, FlightBuildError> {
        let _span = tracing::info_span!(
            "det_flight_rebuild_tile",
            tx = coord.x,
            ty = coord.y,
            tz = coord.z,
            triangles = triangles_mm.len()
        )
        .entered();
        let (new_tile, projected) = self.plan_tile(coord, triangles_mm, self.memory_bytes, 0)?;
        let nodes = new_tile.nodes.len();
        let leaf_bricks = new_tile.leaf_masks.len();
        let occupied_voxels = new_tile.occupied_voxels;
        self.commit_tile(new_tile);
        self.memory_bytes = projected;

        Ok(FlightTileRebuild {
            coord,
            nodes,
            leaf_bricks,
            occupied_voxels,
            memory_bytes: self.memory_bytes,
            revision: self.revision,
        })
    }

    /// Voxelizes `coord` without touching the octree. `memory_bytes` and `added` describe the octree after
    /// the tiles planned before this one. Returns the tile and the memory total once it is in place.
    fn plan_tile(
        &self,
        coord: TileCoord,
        triangles_mm: &[[[i32; 3]; 3]],
        memory_bytes: usize,
        added: usize,
    ) -> Result<(FlightTile, usize), FlightBuildError> {
        check_tile_coord(&self.params, coord)?;
        let new_tile = voxelize::build_tile(&self.params, coord, triangles_mm);
        let new_bytes = new_tile.memory_bytes();
        let old_bytes = self.tile(coord).map_or(0, FlightTile::memory_bytes);
        let extra_slot = if self.tile_map.contains_key(&coord) {
            0
        } else {
            let count = self.tile_map.len() + added + 1;
            if count > MAX_FLIGHT_TILES {
                return Err(FlightBuildError::TooManyTiles {
                    count,
                    max: MAX_FLIGHT_TILES,
                });
            }
            if added < self.free_slots.len() {
                TILE_MAP_BYTES
            } else {
                TILE_ENTRY_BYTES
            }
        };
        let projected = memory_bytes
            .saturating_sub(old_bytes)
            .saturating_add(new_bytes)
            .saturating_add(extra_slot);
        if projected > self.params.max_memory_bytes {
            return Err(FlightBuildError::MemoryBudgetExceeded {
                needed: projected,
                limit: self.params.max_memory_bytes,
            });
        }
        Ok((new_tile, projected))
    }

    /// Puts a planned tile in its slot, advances the revision and relinks it. The caller sets
    /// `memory_bytes`.
    fn commit_tile(&mut self, new_tile: FlightTile) {
        let coord = new_tile.coord;
        let slot = if let Some(&existing) = self.tile_map.get(&coord) {
            self.tiles[existing as usize] = Some(new_tile);
            existing
        } else if let Some(reused) = self.free_slots.pop() {
            self.tiles[reused as usize] = Some(new_tile);
            self.tile_map.insert(coord, reused);
            reused
        } else {
            let slot = self.tiles.len() as u32;
            self.tiles.push(Some(new_tile));
            self.tile_map.insert(coord, slot);
            slot
        };
        self.advance_revision();
        self.relink_tile_and_neighbors(coord, slot);
    }

    /// Incrementally builds or replaces every tile of `coords` from `triangles_mm`, in slice order. Either
    /// every tile is replaced, or the call returns an error and the octree is unchanged.
    pub fn rebuild_tiles(
        &mut self,
        coords: &[TileCoord],
        triangles_mm: &[[[i32; 3]; 3]],
    ) -> Result<FlightRegionRebuild, FlightBuildError> {
        let mut rebuilt = coords.to_vec();
        let mut seen = std::collections::BTreeSet::new();
        rebuilt.retain(|&coord| seen.insert(coord));
        let mut planned = Vec::with_capacity(rebuilt.len());
        let mut memory_bytes = self.memory_bytes;
        let mut added = 0usize;
        for &coord in &rebuilt {
            let (tile, projected) = self.plan_tile(coord, triangles_mm, memory_bytes, added)?;
            memory_bytes = projected;
            added += usize::from(!self.tile_map.contains_key(&coord));
            planned.push(tile);
        }
        for tile in planned {
            self.commit_tile(tile);
        }
        self.memory_bytes = memory_bytes;
        Ok(FlightRegionRebuild {
            rebuilt,
            memory_bytes: self.memory_bytes,
            revision: self.revision,
        })
    }

    /// Incrementally rebuilds every tile whose radius-inflated window overlaps `min_mm..max_mm`.
    /// When `create_missing` is false, only already-loaded tiles in the region are rebuilt.
    /// On an error the octree is unchanged.
    pub fn rebuild_region(
        &mut self,
        min_mm: [i32; 3],
        max_mm: [i32; 3],
        triangles_mm: &[[[i32; 3]; 3]],
        create_missing: bool,
    ) -> Result<FlightRegionRebuild, FlightBuildError> {
        let _span =
            tracing::info_span!("det_flight_rebuild_region", triangles = triangles_mm.len()).entered();
        let lo = [
            i64::from(min_mm[0].min(max_mm[0])),
            i64::from(min_mm[1].min(max_mm[1])),
            i64::from(min_mm[2].min(max_mm[2])),
        ];
        let hi = [
            i64::from(min_mm[0].max(max_mm[0])),
            i64::from(min_mm[1].max(max_mm[1])),
            i64::from(min_mm[2].max(max_mm[2])),
        ];
        let tile_mm = self.params.tile_size_mm();
        let r = i64::from(self.params.agent_radius_mm);
        let tx0 = (lo[0] - r).div_euclid(tile_mm) as i32;
        let tx1 = (hi[0] + r).div_euclid(tile_mm) as i32;
        let ty0 = (lo[1] - r).div_euclid(tile_mm) as i32;
        let ty1 = (hi[1] + r).div_euclid(tile_mm) as i32;
        let tz0 = (lo[2] - r).div_euclid(tile_mm) as i32;
        let tz1 = (hi[2] + r).div_euclid(tile_mm) as i32;

        let nx = (i64::from(tx1) - i64::from(tx0) + 1).max(0);
        let ny = (i64::from(ty1) - i64::from(ty0) + 1).max(0);
        let nz = (i64::from(tz1) - i64::from(tz0) + 1).max(0);
        let span = nx.saturating_mul(ny).saturating_mul(nz);
        if span as usize > MAX_FLIGHT_TILES {
            return Err(FlightBuildError::InvalidRegion(
                "region spans more tiles than MAX_FLIGHT_TILES",
            ));
        }

        let mut coords = Vec::new();
        for tx in tx0..=tx1 {
            for ty in ty0..=ty1 {
                for tz in tz0..=tz1 {
                    let coord = TileCoord::new(tx, ty, tz);
                    if create_missing || self.tile_map.contains_key(&coord) {
                        coords.push(coord);
                    }
                }
            }
        }
        self.rebuild_tiles(&coords, triangles_mm)
    }

    /// Removes tile `coord` (for streaming cell unload) and relinks its adjacent tiles.
    pub fn remove_tile(&mut self, coord: TileCoord) -> bool {
        let Some(slot) = self.tile_map.remove(&coord) else {
            return false;
        };
        if let Some(old) = self.tiles[slot as usize].take() {
            self.memory_bytes = self
                .memory_bytes
                .saturating_sub(old.memory_bytes().saturating_add(TILE_MAP_BYTES))
                .max(std::mem::size_of::<Self>());
        }
        self.free_slots.push(slot);
        self.advance_revision();
        for dir in 0..6 {
            let ncoord = coord.step(dir);
            if let Some(&nslot) = self.tile_map.get(&ncoord) {
                self.link_tile(nslot);
            }
        }
        true
    }

    /// Links every node in every loaded tile across all 6 faces.
    fn link_all_tiles(&mut self) {
        let slots: Vec<u32> = self.tile_map.values().copied().collect();
        for slot in slots {
            self.link_tile(slot);
        }
    }

    /// Relinks `slot` and its up to 6 face-adjacent loaded tiles.
    fn relink_tile_and_neighbors(&mut self, coord: TileCoord, slot: u32) {
        self.link_tile(slot);
        for dir in 0..6 {
            let ncoord = coord.step(dir);
            if let Some(&nslot) = self.tile_map.get(&ncoord) {
                self.link_tile(nslot);
            }
        }
    }

    /// Computes all 6 face neighbor links for every node in tile `slot`.
    fn link_tile(&mut self, slot: u32) {
        let Some(tile) = self.tiles[slot as usize].as_ref() else {
            return;
        };
        let coord = tile.coord;
        let tv = i32::from(self.params.tile_voxels);
        let node_count = tile.nodes.len();
        let mut links: Vec<[NodeLink; 6]> = vec![[NodeLink::NONE; 6]; node_count];

        let adj_slots: [Option<u32>; 6] = [
            self.tile_map.get(&coord.step(0)).copied(),
            self.tile_map.get(&coord.step(1)).copied(),
            self.tile_map.get(&coord.step(2)).copied(),
            self.tile_map.get(&coord.step(3)).copied(),
            self.tile_map.get(&coord.step(4)).copied(),
            self.tile_map.get(&coord.step(5)).copied(),
        ];

        for (i, node) in tile.nodes.iter().enumerate() {
            let size = 1i32 << node.size_log2;
            let vx = i32::from(node.voxel_min[0]);
            let vy = i32::from(node.voxel_min[1]);
            let vz = i32::from(node.voxel_min[2]);

            for (dir, delta) in FACE_DELTAS.iter().enumerate() {
                // Step by 1 voxel across the boundary face to locate the neighbor octant.
                let nx = if delta[0] < 0 {
                    vx - 1
                } else if delta[0] > 0 {
                    vx + size
                } else {
                    vx
                };
                let ny = if delta[1] < 0 {
                    vy - 1
                } else if delta[1] > 0 {
                    vy + size
                } else {
                    vy
                };
                let nz = if delta[2] < 0 {
                    vz - 1
                } else if delta[2] > 0 {
                    vz + size
                } else {
                    vz
                };

                let (target_slot, lx, ly, lz) = if nx < 0 {
                    let Some(s) = adj_slots[0] else { continue };
                    (s, (nx + tv) as u16, ny as u16, nz as u16)
                } else if nx >= tv {
                    let Some(s) = adj_slots[1] else { continue };
                    (s, (nx - tv) as u16, ny as u16, nz as u16)
                } else if ny < 0 {
                    let Some(s) = adj_slots[2] else { continue };
                    (s, nx as u16, (ny + tv) as u16, nz as u16)
                } else if ny >= tv {
                    let Some(s) = adj_slots[3] else { continue };
                    (s, nx as u16, (ny - tv) as u16, nz as u16)
                } else if nz < 0 {
                    let Some(s) = adj_slots[4] else { continue };
                    (s, nx as u16, ny as u16, (nz + tv) as u16)
                } else if nz >= tv {
                    let Some(s) = adj_slots[5] else { continue };
                    (s, nx as u16, ny as u16, (nz - tv) as u16)
                } else {
                    (slot, nx as u16, ny as u16, nz as u16)
                };

                if let Some(target_tile) = self.tiles[target_slot as usize].as_ref() {
                    let target_node = target_tile.descend(lx, ly, lz, node.size_log2);
                    links[i][dir] = NodeLink {
                        tile: target_slot,
                        node: target_node,
                    };
                }
            }
        }

        if let Some(tile) = self.tiles[slot as usize].as_mut() {
            for (node, nl) in tile.nodes.iter_mut().zip(links) {
                node.neighbors = nl;
            }
        }
    }

    /// Build parameters.
    #[inline]
    pub const fn params(&self) -> &FlightBuildParams {
        &self.params
    }

    /// Current revision counter (increments on every build, rebuild, or unload).
    #[inline]
    pub const fn revision(&self) -> u64 {
        self.revision
    }

    fn advance_revision(&mut self) {
        self.revision = self.revision.saturating_add(1);
        // Detach only when a clone or a running job still refers to the previous layout.
        Arc::make_mut(&mut self.snapshot);
    }

    /// Whether both trees refer to the same unmodified build or clone, including
    /// the dense tile and node indices used by suspended queries.
    pub fn shares_snapshot(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.snapshot, &other.snapshot)
    }

    /// Number of loaded tiles.
    #[inline]
    pub fn tile_count(&self) -> usize {
        self.tile_map.len()
    }

    /// Total octree nodes across all loaded tiles.
    pub fn node_count(&self) -> usize {
        self.tile_map
            .values()
            .filter_map(|&s| self.tiles[s as usize].as_ref())
            .map(|t| t.nodes.len())
            .sum()
    }

    /// Total 4×4×4 bitmask leaf bricks across all loaded tiles.
    pub fn leaf_brick_count(&self) -> usize {
        self.tile_map
            .values()
            .filter_map(|&s| self.tiles[s as usize].as_ref())
            .map(|t| t.leaf_masks.len())
            .sum()
    }

    /// Total occupied fine voxels across all loaded tiles.
    pub fn occupied_voxel_count(&self) -> u64 {
        self.tile_map
            .values()
            .filter_map(|&s| self.tiles[s as usize].as_ref())
            .map(|t| u64::from(t.occupied_voxels))
            .sum()
    }

    /// Reported memory footprint in bytes (bounded by `params().max_memory_bytes`).
    #[inline]
    pub const fn memory_bytes(&self) -> usize {
        self.memory_bytes
    }

    /// World millimeter bounding box `(min_mm, max_mm)` covering all loaded tiles, or `None` when
    /// empty.
    pub fn bounds_mm(&self) -> Option<([i32; 3], [i32; 3])> {
        if self.tile_map.is_empty() {
            return None;
        }
        let mut min_t = [i32::MAX; 3];
        let mut max_t = [i32::MIN; 3];
        for c in self.tile_map.keys() {
            min_t[0] = min_t[0].min(c.x);
            min_t[1] = min_t[1].min(c.y);
            min_t[2] = min_t[2].min(c.z);
            max_t[0] = max_t[0].max(c.x);
            max_t[1] = max_t[1].max(c.y);
            max_t[2] = max_t[2].max(c.z);
        }
        let tm = self.params.tile_size_mm();
        let lo = [
            (i64::from(min_t[0]) * tm).clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32,
            (i64::from(min_t[1]) * tm).clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32,
            (i64::from(min_t[2]) * tm).clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32,
        ];
        let hi = [
            ((i64::from(max_t[0]) + 1) * tm).clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32,
            ((i64::from(max_t[1]) + 1) * tm).clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32,
            ((i64::from(max_t[2]) + 1) * tm).clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32,
        ];
        Some((lo, hi))
    }

    /// Returns a loaded tile by coordinate.
    pub fn tile(&self, coord: TileCoord) -> Option<&FlightTile> {
        let &slot = self.tile_map.get(&coord)?;
        self.tiles[slot as usize].as_ref()
    }

    /// Returns a loaded tile by dense slot index.
    #[inline]
    pub(crate) fn tile_by_slot(&self, slot: u32) -> Option<&FlightTile> {
        self.tiles.get(slot as usize).and_then(Option::as_ref)
    }

    /// Looks up the dense slot index of `coord`.
    #[inline]
    pub(crate) fn tile_slot(&self, coord: TileCoord) -> Option<u32> {
        self.tile_map.get(&coord).copied()
    }

    /// Converts a world millimeter point to global integer fine-voxel coordinates.
    #[inline]
    pub fn world_to_voxel(&self, point_mm: [i32; 3]) -> [i32; 3] {
        let v = i64::from(self.params.voxel_size_mm);
        [
            i64::from(point_mm[0]).div_euclid(v) as i32,
            i64::from(point_mm[1]).div_euclid(v) as i32,
            i64::from(point_mm[2]).div_euclid(v) as i32,
        ]
    }

    /// Splits global voxel coordinates `(gx, gy, gz)` into `(TileCoord, [lx, ly, lz])`.
    #[inline]
    pub fn split_voxel(&self, gx: i32, gy: i32, gz: i32) -> (TileCoord, [u16; 3]) {
        let tv = i32::from(self.params.tile_voxels);
        let coord = TileCoord::new(gx.div_euclid(tv), gy.div_euclid(tv), gz.div_euclid(tv));
        let local = [
            gx.rem_euclid(tv) as u16,
            gy.rem_euclid(tv) as u16,
            gz.rem_euclid(tv) as u16,
        ];
        (coord, local)
    }

    /// Whether global fine voxel `(gx, gy, gz)` is occupied (or outside loaded tiles).
    pub fn is_voxel_occupied(&self, gx: i32, gy: i32, gz: i32) -> bool {
        let (coord, local) = self.split_voxel(gx, gy, gz);
        match self.tile(coord) {
            Some(tile) => tile.is_local_voxel_occupied(local[0], local[1], local[2]),
            None => true,
        }
    }

    /// Whether `point_mm` lies inside a loaded free voxel.
    pub fn is_point_free(&self, point_mm: [i32; 3]) -> bool {
        let v = self.world_to_voxel(point_mm);
        !self.is_voxel_occupied(v[0], v[1], v[2])
    }

    /// Returns the world millimeter center of a [`FlightNodeId`], clamped to the `i32` range.
    pub fn node_center_mm(&self, id: FlightNodeId) -> Option<[i32; 3]> {
        let tile = self.tile_by_slot(id.tile_slot())?;
        let tv = i64::from(self.params.tile_voxels);
        let v = i64::from(self.params.voxel_size_mm);
        let size = 1i64 << id.size_log2();
        let gx = i64::from(tile.coord.x) * tv + i64::from(id.vx());
        let gy = i64::from(tile.coord.y) * tv + i64::from(id.vy());
        let gz = i64::from(tile.coord.z) * tv + i64::from(id.vz());
        let half_mm = (size * v) / 2;
        Some([
            clamp_mm(gx * v + half_mm),
            clamp_mm(gy * v + half_mm),
            clamp_mm(gz * v + half_mm),
        ])
    }

    /// Returns the world millimeter `[min, max]` box of a [`FlightNodeId`].
    pub fn node_bounds_mm(&self, id: FlightNodeId) -> Option<([i64; 3], [i64; 3])> {
        let tile = self.tile_by_slot(id.tile_slot())?;
        let tv = i64::from(self.params.tile_voxels);
        let v = i64::from(self.params.voxel_size_mm);
        let span = (1i64 << id.size_log2()) * v;
        let lo = [
            (i64::from(tile.coord.x) * tv + i64::from(id.vx())) * v,
            (i64::from(tile.coord.y) * tv + i64::from(id.vy())) * v,
            (i64::from(tile.coord.z) * tv + i64::from(id.vz())) * v,
        ];
        Some((lo, [lo[0] + span, lo[1] + span, lo[2] + span]))
    }

    /// Canonical global integer voxel minimum `(gx, gy, gz, size_log2)` for deterministic
    /// tie-breaking independent of tile slot numbering.
    #[inline]
    pub(crate) fn canonical_key(&self, id: FlightNodeId) -> (i32, i32, i32, u8) {
        let Some(tile) = self.tile_by_slot(id.tile_slot()) else {
            return (i32::MAX, i32::MAX, i32::MAX, 255);
        };
        let tv = i32::from(self.params.tile_voxels);
        (
            tile.coord.x * tv + i32::from(id.vx()),
            tile.coord.y * tv + i32::from(id.vy()),
            tile.coord.z * tv + i32::from(id.vz()),
            id.size_log2(),
        )
    }

    /// Locates the free [`FlightNodeId`] containing global voxel `(gx, gy, gz)`, or `None` if
    /// occupied or outside loaded tiles.
    pub fn locate_free_node(&self, gx: i32, gy: i32, gz: i32) -> Option<FlightNodeId> {
        let (coord, local) = self.split_voxel(gx, gy, gz);
        let slot = self.tile_slot(coord)?;
        let tile = self.tile_by_slot(slot)?;
        let idx = tile.descend(local[0], local[1], local[2], 2);
        let node = &tile.nodes[idx as usize];
        match node.kind {
            NodeKind::Free => Some(FlightNodeId::pack(
                slot,
                node.size_log2,
                node.voxel_min[0] as u8,
                node.voxel_min[1] as u8,
                node.voxel_min[2] as u8,
            )),
            NodeKind::LeafMask => {
                let mask = tile.leaf_masks[node.payload as usize];
                let lx = (local[0] - node.voxel_min[0]) as u8;
                let ly = (local[1] - node.voxel_min[1]) as u8;
                let lz = (local[2] - node.voxel_min[2]) as u8;
                let bit = leaf_bit(lx, ly, lz);
                if ((mask >> bit) & 1) == 0 {
                    Some(FlightNodeId::pack(
                        slot,
                        0,
                        local[0] as u8,
                        local[1] as u8,
                        local[2] as u8,
                    ))
                } else {
                    None
                }
            }
            NodeKind::Occupied | NodeKind::Mixed => None,
        }
    }

    /// Canonical 64-bit FNV-1a content digest of the octree, independent of tile load order, slot
    /// layout, thread count, and CPU architecture.
    pub fn content_digest(&self) -> u64 {
        let mut h = Fnv64::new();
        h.u32(FLIGHT_NAV_BITS_VERSION);
        h.i32(self.params.voxel_size_mm);
        h.u16(self.params.tile_voxels);
        h.i32(self.params.agent_radius_mm);
        h.u64(self.tile_map.len() as u64);

        // Iterating BTreeMap visits tiles in canonical sorted TileCoord order.
        for (&coord, &slot) in &self.tile_map {
            let Some(tile) = self.tiles[slot as usize].as_ref() else {
                continue;
            };
            h.i32(coord.x);
            h.i32(coord.y);
            h.i32(coord.z);
            h.u32(tile.occupied_voxels);
            h.u32(tile.nodes.len() as u32);
            for node in &tile.nodes {
                h.u8(node.size_log2);
                h.u8(node.kind as u8);
                h.u16(node.voxel_min[0]);
                h.u16(node.voxel_min[1]);
                h.u16(node.voxel_min[2]);
                // Hash neighbor presence and target coordinates (canonical, slot-independent).
                for link in node.neighbors {
                    if let Some(nt) = self.tile_by_slot(link.tile) {
                        let nn = &nt.nodes[link.node as usize];
                        h.u8(1);
                        h.i32(nt.coord.x);
                        h.i32(nt.coord.y);
                        h.i32(nt.coord.z);
                        h.u8(nn.size_log2);
                        h.u8(nn.kind as u8);
                        h.u16(nn.voxel_min[0]);
                        h.u16(nn.voxel_min[1]);
                        h.u16(nn.voxel_min[2]);
                    } else {
                        h.u8(0);
                    }
                }
            }
            h.u32(tile.leaf_masks.len() as u32);
            for &mask in &tile.leaf_masks {
                h.u64(mask);
            }
        }
        h.finish()
    }
}

/// Deterministic 64-bit FNV-1a hasher used for octree and path digests.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Fnv64(u64);

impl Fnv64 {
    const OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;

    #[inline]
    pub(crate) const fn new() -> Self {
        Self(Self::OFFSET)
    }

    #[inline]
    pub(crate) fn bytes(&mut self, data: &[u8]) {
        for &b in data {
            self.0 ^= u64::from(b);
            self.0 = self.0.wrapping_mul(Self::PRIME);
        }
    }

    #[inline]
    pub(crate) fn u8(&mut self, v: u8) {
        self.bytes(&[v]);
    }

    #[inline]
    pub(crate) fn u16(&mut self, v: u16) {
        self.bytes(&v.to_le_bytes());
    }

    #[inline]
    pub(crate) fn u32(&mut self, v: u32) {
        self.bytes(&v.to_le_bytes());
    }

    #[inline]
    pub(crate) fn i32(&mut self, v: i32) {
        self.bytes(&v.to_le_bytes());
    }

    #[inline]
    pub(crate) fn u64(&mut self, v: u64) {
        self.bytes(&v.to_le_bytes());
    }

    #[inline]
    pub(crate) const fn finish(self) -> u64 {
        self.0
    }
}

#[cfg(test)]
mod tests;
