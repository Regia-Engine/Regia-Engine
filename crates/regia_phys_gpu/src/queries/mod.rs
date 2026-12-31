// SPDX-License-Identifier: MPL-2.0
//! Batched non-authoritative GPU queries (ray, shape cast, overlap) with one-frame-late token
//! results, plus deterministic CPU core routing for hashed rays
//! (`docs/specs/146-gpu-physics.md` §§ 1, 6, 8; ADR-15690, ADR-16922).
//!
//! # One-frame-late token contract
//!
//! - `cast_rays`, `shape_cast_batch`, and `overlap_batch` validate inputs, enqueue the query
//!   batch against the latest completed BVH, and return a [`QueryToken`] immediately.
//! - Calling `take_results` on the same simulation frame (`current_frame < ready_frame`) returns
//!   [`GpuPhysicsError::ResultsNotReady`] without consuming the token.
//! - After the world advances by at least one frame (`current_frame >= ready_frame`),
//!   `take_results` consumes the token and returns [`QueryResults`].
//! - Passing a forged or already-consumed token returns [`GpuPhysicsError::UnknownToken`].
//! - On any lockstep world (`Mode::Strict`, `regia_detsim`, or partner-game authoritative sim),
//!   every batched query method returns [`GpuPhysicsError::LockstepRefused`] before allocating any
//!   GPU buffer. Hashed / authoritative rays stay on the CPU core via [`cast_ray_on_cpu_core`].

#[cfg(feature = "experimental_gpu_physics")]
pub(crate) mod gpu;
pub mod oracle;

use std::collections::HashMap;
use std::fmt;

use regia_phys_core::World;
use regia_phys_core::linalg::Vec3;
use regia_phys_core::query::unified::{
    BruteForceBodyBackend, EmptyStaticBackend, QueryFilter, QueryHit, RayInput, UnifiedQueryWorld,
};

use crate::error::GpuPhysicsError;
use crate::layout::{BodyKey, GpuShapeRecord, SHAPE_KIND_BOX, SHAPE_KIND_CAPSULE, SHAPE_KIND_SPHERE};
use crate::narrow_solve::SolverTimingSource;

/// Default per-query maximum slot cap for overlap queries when omitted.
pub const DEFAULT_MAX_OVERLAP_HITS: u32 = 64;
/// Hard upper bound on `max_hits` per overlap query to keep GPU output buffers bounded.
pub const MAX_OVERLAP_HITS_CAP: u32 = 1024;
/// Maximum retained unread query tokens before oldest unconsumed tokens are evicted.
pub const MAX_PENDING_QUERY_TOKENS: usize = 256;

/// Byte stride of [`GpuQueryBody`] (5 × `vec4`, 80 bytes).
pub const QUERY_BODY_STRIDE: usize = 80;
/// Byte stride of [`GpuRayQuery`] (2 × `vec4`, 32 bytes).
pub const RAY_QUERY_STRIDE: usize = 32;
/// Byte stride of [`GpuShapeCastQuery`] (4 × `vec4`, 64 bytes).
pub const SHAPE_CAST_QUERY_STRIDE: usize = 64;
/// Byte stride of [`GpuOverlapQuery`] (3 × `vec4`, 48 bytes).
pub const OVERLAP_QUERY_STRIDE: usize = 48;
/// Byte stride of [`GpuRayHit`] (2 × `vec4`, 32 bytes).
pub const RAY_HIT_STRIDE: usize = 32;

/// Opaque string token identifying one submitted batched GPU query (spec 146 § 6, § 8).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct QueryToken(String);

impl QueryToken {
    /// Construct a token from a monotonic numeric identifier.
    #[must_use]
    pub fn from_id(id: u64) -> Self {
        Self(format!("q_{id}"))
    }

    /// Borrow the wire token string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for QueryToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<&str> for QueryToken {
    fn from(s: &str) -> Self {
        Self(s.to_owned())
    }
}

impl From<String> for QueryToken {
    fn from(s: String) -> Self {
        Self(s)
    }
}

/// Kind of batched query associated with a [`QueryToken`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum QueryBatchKind {
    /// Closest-hit ray batch (`gpu_physics.cast_rays`).
    Ray,
    /// Closest-hit shape-cast batch (`gpu_physics.shape_cast_batch`).
    ShapeCast,
    /// Capped overlap batch (`gpu_physics.overlap_batch`).
    Overlap,
}

impl QueryBatchKind {
    /// Wire string representation used in `gpu_physics.take_results`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ray => "ray",
            Self::ShapeCast => "shape_cast",
            Self::Overlap => "overlap",
        }
    }
}

/// Routing policy distinguishing hashed/authoritative queries from non-authoritative GPU queries.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum QueryRouting {
    /// Deterministic / hashed query that must ALWAYS run on `regia_phys_core` on the CPU.
    AuthoritativeHashed,
    /// Non-authoritative presentation/effect query eligible for the GPU tier on `Mode::Fast`.
    NonAuthoritativeGpu,
}

/// Source of a ray or shape-cast hit.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum QueryHitSource {
    /// Dynamic or kinematic body slot in the GPU SoA store.
    GpuBody,
    /// Static world geometry primitive from the uploaded static BVH.
    Static,
}

impl QueryHitSource {
    /// Wire string used in `gpu_physics.take_results`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::GpuBody => "gpu_body",
            Self::Static => "static",
        }
    }
}

/// Single ray query entry in a batched `cast_rays` request (spec 146 § 6, § 8).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RayQuery {
    /// World-space ray origin.
    pub origin: [f32; 3],
    /// World-space ray direction (normalized during submission; must be finite and non-zero).
    pub direction: [f32; 3],
    /// Maximum ray travel distance in meters (`>= 0.0`, finite).
    pub max_distance: f32,
    /// 32-bit body category bitmask (`u32::MAX` matches all non-zero body categories).
    pub mask: u32,
}

impl RayQuery {
    /// Construct a ray query matching all default body categories (`mask = u32::MAX`).
    #[must_use]
    pub const fn new(origin: [f32; 3], direction: [f32; 3], max_distance: f32) -> Self {
        Self {
            origin,
            direction,
            max_distance,
            mask: u32::MAX,
        }
    }

    /// Validate and normalize this ray query into a 32-byte GPU record.
    ///
    /// # Errors
    ///
    /// Returns [`GpuPhysicsError::BadParams`] if any coordinate is non-finite, `max_distance < 0`,
    /// or `direction` has near-zero length.
    pub fn to_gpu_record(self) -> Result<GpuRayQuery, GpuPhysicsError> {
        if !all_finite_3(self.origin)
            || !all_finite_3(self.direction)
            || !self.max_distance.is_finite()
            || self.max_distance < 0.0
        {
            return Err(GpuPhysicsError::BadParams);
        }
        let len_sq = self.direction[0] * self.direction[0]
            + self.direction[1] * self.direction[1]
            + self.direction[2] * self.direction[2];
        if !len_sq.is_finite() || len_sq <= 1.0e-12 {
            return Err(GpuPhysicsError::BadParams);
        }
        let inv = 1.0 / len_sq.sqrt();
        Ok(GpuRayQuery {
            origin_max_dist: [self.origin[0], self.origin[1], self.origin[2], self.max_distance],
            dir_mask: [
                self.direction[0] * inv,
                self.direction[1] * inv,
                self.direction[2] * inv,
                f32::from_bits(self.mask),
            ],
        })
    }
}

/// Supported primitive shape for a batched shape cast (`gpu_physics.shape_cast_batch`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum QueryShape {
    /// Sphere centered on the query transform origin.
    Sphere {
        /// Positive radius in meters.
        radius: f32,
    },
    /// Capsule aligned along the query transform's local Y axis.
    Capsule {
        /// Positive radius in meters.
        radius: f32,
        /// Non-negative half-height along local Y in meters.
        half_height: f32,
    },
    /// Oriented box centered on the query transform origin.
    Box {
        /// Positive half-extents `[hx, hy, hz]` in meters.
        half_extents: [f32; 3],
    },
}

impl QueryShape {
    /// Validate dimensions and encode into `(shape_kind, GpuShapeRecord)`.
    ///
    /// # Errors
    ///
    /// Returns [`GpuPhysicsError::BadParams`] for non-finite or non-positive dimensions.
    pub fn encode(self) -> Result<(u32, GpuShapeRecord), GpuPhysicsError> {
        match self {
            Self::Sphere { radius } => {
                if !radius.is_finite() || radius <= 0.0 {
                    return Err(GpuPhysicsError::BadParams);
                }
                Ok((SHAPE_KIND_SPHERE, GpuShapeRecord::sphere(radius, [0.0; 3])))
            }
            Self::Capsule { radius, half_height } => {
                if !radius.is_finite() || radius <= 0.0 || !half_height.is_finite() || half_height < 0.0 {
                    return Err(GpuPhysicsError::BadParams);
                }
                Ok((SHAPE_KIND_CAPSULE, GpuShapeRecord::capsule(radius, half_height)))
            }
            Self::Box { half_extents } => {
                if !all_finite_3(half_extents)
                    || half_extents[0] <= 0.0
                    || half_extents[1] <= 0.0
                    || half_extents[2] <= 0.0
                {
                    return Err(GpuPhysicsError::BadParams);
                }
                Ok((
                    SHAPE_KIND_BOX,
                    GpuShapeRecord::box_extents(half_extents[0], half_extents[1], half_extents[2]),
                ))
            }
        }
    }
}

/// Single shape-cast entry in a batched `shape_cast_batch` request (spec 146 § 6, § 8).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ShapeCastQuery {
    /// Swept shape geometry.
    pub shape: QueryShape,
    /// Starting world-space center position.
    pub position: [f32; 3],
    /// Starting unit orientation quaternion `[x, y, z, w]`.
    pub orientation: [f32; 4],
    /// World-space sweep displacement vector (hit `fraction` lies in `[0.0, 1.0]`).
    pub displacement: [f32; 3],
    /// 32-bit body category bitmask (`u32::MAX` matches all non-zero categories).
    pub mask: u32,
}

impl ShapeCastQuery {
    /// Convenience constructor for a sphere shape cast with identity orientation and default mask.
    #[must_use]
    pub const fn sphere(radius: f32, position: [f32; 3], displacement: [f32; 3]) -> Self {
        Self {
            shape: QueryShape::Sphere { radius },
            position,
            orientation: [0.0, 0.0, 0.0, 1.0],
            displacement,
            mask: u32::MAX,
        }
    }

    /// Validate and encode into a 64-byte [`GpuShapeCastQuery`].
    ///
    /// # Errors
    ///
    /// Returns [`GpuPhysicsError::BadParams`] if shape, transform, or displacement is invalid.
    pub fn to_gpu_record(self) -> Result<GpuShapeCastQuery, GpuPhysicsError> {
        let (kind, shape_rec) = self.shape.encode()?;
        if !all_finite_3(self.position)
            || !all_finite_3(self.displacement)
            || !self.orientation.iter().all(|v| v.is_finite())
        {
            return Err(GpuPhysicsError::BadParams);
        }
        let q_len_sq = self.orientation[0] * self.orientation[0]
            + self.orientation[1] * self.orientation[1]
            + self.orientation[2] * self.orientation[2]
            + self.orientation[3] * self.orientation[3];
        if !q_len_sq.is_finite() || q_len_sq <= 1.0e-12 {
            return Err(GpuPhysicsError::BadParams);
        }
        let inv_q = 1.0 / q_len_sq.sqrt();
        Ok(GpuShapeCastQuery {
            pos_kind: [
                self.position[0],
                self.position[1],
                self.position[2],
                f32::from_bits(kind),
            ],
            orientation: [
                self.orientation[0] * inv_q,
                self.orientation[1] * inv_q,
                self.orientation[2] * inv_q,
                self.orientation[3] * inv_q,
            ],
            shape: shape_rec.words,
            disp_mask: [
                self.displacement[0],
                self.displacement[1],
                self.displacement[2],
                f32::from_bits(self.mask),
            ],
        })
    }
}

/// Overlap volume tested by a batched `overlap_batch` query (spec 146 § 6).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum OverlapVolume {
    /// World-space axis-aligned bounding box `[min, max]`.
    Aabb {
        /// Lower corner `[min_x, min_y, min_z]`.
        min: [f32; 3],
        /// Upper corner `[max_x, max_y, max_z]`.
        max: [f32; 3],
    },
    /// World-space sphere `(center, radius)`.
    Sphere {
        /// Sphere center `[x, y, z]`.
        center: [f32; 3],
        /// Positive radius in meters.
        radius: f32,
    },
}

/// Single overlap entry in a batched `overlap_batch` request (spec 146 § 6, § 8).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OverlapQuery {
    /// World-space AABB or sphere volume.
    pub volume: OverlapVolume,
    /// Maximum overlapping slots returned for this query (`1..=MAX_OVERLAP_HITS_CAP`).
    pub max_hits: u32,
    /// 32-bit body category bitmask (`u32::MAX` matches all non-zero categories).
    pub mask: u32,
}

impl OverlapQuery {
    /// Convenience constructor for an AABB overlap query with default mask.
    #[must_use]
    pub const fn aabb(min: [f32; 3], max: [f32; 3], max_hits: u32) -> Self {
        Self {
            volume: OverlapVolume::Aabb { min, max },
            max_hits,
            mask: u32::MAX,
        }
    }

    /// Convenience constructor for a sphere overlap query with default mask.
    #[must_use]
    pub const fn sphere(center: [f32; 3], radius: f32, max_hits: u32) -> Self {
        Self {
            volume: OverlapVolume::Sphere { center, radius },
            max_hits,
            mask: u32::MAX,
        }
    }

    /// Validate and encode into a 48-byte [`GpuOverlapQuery`] starting at output slice `out_offset`.
    ///
    /// # Errors
    ///
    /// Returns [`GpuPhysicsError::BadParams`] if coordinates, bounds, radius, or `max_hits` are invalid.
    pub fn to_gpu_record(self, out_offset: u32) -> Result<GpuOverlapQuery, GpuPhysicsError> {
        if self.max_hits == 0 || self.max_hits > MAX_OVERLAP_HITS_CAP {
            return Err(GpuPhysicsError::BadParams);
        }
        match self.volume {
            OverlapVolume::Aabb { min, max } => {
                if !all_finite_3(min)
                    || !all_finite_3(max)
                    || min[0] > max[0]
                    || min[1] > max[1]
                    || min[2] > max[2]
                {
                    return Err(GpuPhysicsError::BadParams);
                }
                Ok(GpuOverlapQuery {
                    min_or_center_kind: [min[0], min[1], min[2], f32::from_bits(0u32)],
                    max_or_radius_mask: [max[0], max[1], max[2], f32::from_bits(self.mask)],
                    meta: [out_offset, self.max_hits, 0, 0],
                })
            }
            OverlapVolume::Sphere { center, radius } => {
                if !all_finite_3(center) || !radius.is_finite() || radius < 0.0 {
                    return Err(GpuPhysicsError::BadParams);
                }
                Ok(GpuOverlapQuery {
                    min_or_center_kind: [center[0], center[1], center[2], f32::from_bits(1u32)],
                    max_or_radius_mask: [radius, 0.0, 0.0, f32::from_bits(self.mask)],
                    meta: [out_offset, self.max_hits, 0, 0],
                })
            }
        }
    }
}

/// Closest hit returned for one ray or shape cast in a batch (spec 146 § 6).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RayHit {
    /// Whether the hit struck a GPU body slot or static BVH geometry.
    pub source: QueryHitSource,
    /// Hit GPU body slot when `source == QueryHitSource::GpuBody`.
    pub slot: Option<u32>,
    /// Owning `(BodyId, generation)` when `source == QueryHitSource::GpuBody` and mapped in side table.
    pub body: Option<BodyKey>,
    /// Owning static `BodyId` index when `source == QueryHitSource::Static`.
    pub static_id: Option<u32>,
    /// Normalized hit fraction in `[0.0, 1.0]`.
    pub fraction: f32,
    /// World-space outward unit surface normal at the hit point.
    pub normal: [f32; 3],
}

/// Overlap result for one query in an `overlap_batch` (spec 146 § 6).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OverlapHit {
    /// Ascending sorted list of overlapping GPU body slots (capped at `max_hits`).
    pub slots: Vec<u32>,
    /// True if more than `max_hits` bodies overlapped and the list was capped.
    pub truncated: bool,
}

/// Completed results returned by `take_results` on frame N+1.
#[derive(Clone, Debug, PartialEq)]
pub enum QueryResults {
    /// Results for a `cast_rays` batch (1-to-1 with input rays).
    Rays(Vec<Option<RayHit>>),
    /// Results for a `shape_cast_batch` (1-to-1 with input shape casts).
    ShapeCasts(Vec<Option<RayHit>>),
    /// Results for an `overlap_batch` (1-to-1 with input overlap volumes).
    Overlaps(Vec<OverlapHit>),
}

impl QueryResults {
    /// Batch kind for this result set.
    #[must_use]
    pub const fn kind(&self) -> QueryBatchKind {
        match self {
            Self::Rays(_) => QueryBatchKind::Ray,
            Self::ShapeCasts(_) => QueryBatchKind::ShapeCast,
            Self::Overlaps(_) => QueryBatchKind::Overlap,
        }
    }
}

/// GPU benchmark timing report for a ray batch (readback excluded from `gpu_ms` and reported
/// separately per spec 146 § 9 / coupling-queries speed bar).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct QueryTimingReport {
    /// Pure GPU compute-pass timestamp duration (ms), readback excluded.
    pub gpu_ms: f32,
    /// Separate staging copy + map readback duration (ms).
    pub readback_ms: f32,
    /// Number of queries in the timed batch.
    pub query_count: u32,
    /// Clock source for `gpu_ms`.
    pub source: SolverTimingSource,
}

/// 80-byte packed GPU body geometry record consumed by query shaders (stays within 8 storage
/// buffers per WebGPU baseline compute stage).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct GpuQueryBody {
    /// `[com.x, com.y, com.z, f32::from_bits(shape_kind)]`.
    pub pos_kind: [f32; 4],
    /// Unit quaternion `[x, y, z, w]`.
    pub orientation: [f32; 4],
    /// Raw [`GpuShapeRecord::words`].
    pub shape: [u32; 4],
    /// `[aabb_min.x, aabb_min.y, aabb_min.z, f32::from_bits(query_mask)]`.
    pub aabb_min_mask: [f32; 4],
    /// `[aabb_max.x, aabb_max.y, aabb_max.z, f32::from_bits(body_type)]`.
    pub aabb_max_type: [f32; 4],
}

/// 32-byte GPU ray query input record.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct GpuRayQuery {
    /// `[origin.x, origin.y, origin.z, max_distance]`.
    pub origin_max_dist: [f32; 4],
    /// `[dir.x, dir.y, dir.z, f32::from_bits(mask)]`.
    pub dir_mask: [f32; 4],
}

/// 64-byte GPU shape-cast query input record.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct GpuShapeCastQuery {
    /// `[pos.x, pos.y, pos.z, f32::from_bits(shape_kind)]`.
    pub pos_kind: [f32; 4],
    /// Starting orientation unit quaternion `[x, y, z, w]`.
    pub orientation: [f32; 4],
    /// Raw [`GpuShapeRecord::words`].
    pub shape: [u32; 4],
    /// `[disp.x, disp.y, disp.z, f32::from_bits(mask)]`.
    pub disp_mask: [f32; 4],
}

/// 48-byte GPU overlap query input record.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct GpuOverlapQuery {
    /// AABB `[min.xyz, bits(0)]` or sphere `[center.xyz, bits(1)]`.
    pub min_or_center_kind: [f32; 4],
    /// AABB `[max.xyz, bits(mask)]` or sphere `[radius, 0, 0, bits(mask)]`.
    pub max_or_radius_mask: [f32; 4],
    /// `[out_offset, max_hits, 0, 0]`.
    pub meta: [u32; 4],
}

/// 32-byte GPU ray or shape-cast closest-hit output record.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct GpuRayHit {
    /// `[normal.x, normal.y, normal.z, fraction]` (`fraction == 2.0` on miss).
    pub normal_fraction: [f32; 4],
    /// `[hit_flag, source_kind (0=GpuBody, 1=Static), slot_or_static_body, primitive_or_proxy]`.
    pub hit_slot_source: [u32; 4],
}

const _: () = {
    assert!(core::mem::size_of::<GpuQueryBody>() == QUERY_BODY_STRIDE);
    assert!(core::mem::size_of::<GpuRayQuery>() == RAY_QUERY_STRIDE);
    assert!(core::mem::size_of::<GpuShapeCastQuery>() == SHAPE_CAST_QUERY_STRIDE);
    assert!(core::mem::size_of::<GpuOverlapQuery>() == OVERLAP_QUERY_STRIDE);
    assert!(core::mem::size_of::<GpuRayHit>() == RAY_HIT_STRIDE);
};

/// Casts a deterministic, hashed ray strictly on `regia_phys_core::World` on the CPU without
/// allocating any GPU buffer or touching GPU query state (spec 146 § 1, § 6).
///
/// # Errors
///
/// Returns [`GpuPhysicsError::BadParams`] if the ray origin, direction, or `max_distance` is invalid.
pub fn cast_ray_on_cpu_core(world: &World, ray: RayQuery) -> Result<Option<QueryHit>, GpuPhysicsError> {
    let gpu_ray = ray.to_gpu_record()?;
    let origin = Vec3::new(
        gpu_ray.origin_max_dist[0],
        gpu_ray.origin_max_dist[1],
        gpu_ray.origin_max_dist[2],
    );
    let max_d = gpu_ray.origin_max_dist[3];
    let translation = Vec3::new(
        gpu_ray.dir_mask[0] * max_d,
        gpu_ray.dir_mask[1] * max_d,
        gpu_ray.dir_mask[2] * max_d,
    );
    let input = RayInput {
        origin,
        translation,
        max_fraction: 1.0,
    };
    let filter = QueryFilter {
        layer_mask: ray.mask,
        ..QueryFilter::default()
    };
    let body_layers: Vec<u32> = (0..world.body_count())
        .map(|i| {
            world
                .body_at(i as u64)
                .filter(|&id| world.is_body_alive(id))
                .map_or(0, |id| world.body_filter(id).category_bits as u32)
        })
        .collect();
    let backend = BruteForceBodyBackend::new(world).with_layers(&body_layers);
    let uq = UnifiedQueryWorld::new(&EmptyStaticBackend, &backend);
    Ok(uq.ray_cast_first(input, &filter, world.def().mode))
}

pub(crate) enum PendingQueryData {
    ReadyCpu(QueryResults),
    #[cfg(feature = "experimental_gpu_physics")]
    GpuStaging(gpu::PendingGpuQuery),
}

pub(crate) struct PendingQueryEntry {
    pub(crate) ready_frame: u64,
    pub(crate) data: PendingQueryData,
}

/// Token registry storing submitted query batches until read on frame N+1.
#[derive(Default)]
pub(crate) struct QueryTokenStore {
    next_id: u64,
    entries: HashMap<String, PendingQueryEntry>,
    order: std::collections::VecDeque<String>,
}

impl QueryTokenStore {
    pub(crate) fn insert(&mut self, ready_frame: u64, data: PendingQueryData) -> QueryToken {
        self.next_id = self.next_id.saturating_add(1);
        let token = QueryToken::from_id(self.next_id);
        let key = token.as_str().to_owned();
        if self.entries.len() >= MAX_PENDING_QUERY_TOKENS
            && let Some(oldest) = self.order.pop_front()
        {
            self.entries.remove(&oldest);
        }
        self.order.push_back(key.clone());
        self.entries.insert(key, PendingQueryEntry { ready_frame, data });
        token
    }

    pub(crate) fn check_and_take(
        &mut self,
        token: &QueryToken,
        current_frame: u64,
    ) -> Result<PendingQueryData, GpuPhysicsError> {
        let Some(entry) = self.entries.get(token.as_str()) else {
            return Err(GpuPhysicsError::UnknownToken);
        };
        if current_frame < entry.ready_frame {
            return Err(GpuPhysicsError::ResultsNotReady);
        }
        let Some(removed) = self.entries.remove(token.as_str()) else {
            return Err(GpuPhysicsError::UnknownToken);
        };
        Ok(removed.data)
    }

    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }
}

fn all_finite_3(v: [f32; 3]) -> bool {
    v[0].is_finite() && v[1].is_finite() && v[2].is_finite()
}
