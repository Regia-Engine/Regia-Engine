// SPDX-License-Identifier: MPL-2.0
//! Core-backed spatial queries for `phys_v2` (ADR-15468, ADR-17294).
//!
//! Ordinary `phys_v2` steps never maintain rapier's `BroadPhaseBvh` or refresh rapier collider
//! world poses. Instead, [`CoreQueryIndex`] owns split static and moving
//! [`regia_phys_core::aabb_tree::AabbTree`] trees plus accelerated static heightfields over live
//! facade colliders whose world poses come directly from the authoritative core body transforms
//! (plus any pending facade/raw edits). Static colliders live in a DFS-rebuilt tree, static
//! heightfields carry per-cell Y bounds for bit-identical ray culling, and moving collider pose
//! refreshes are deferred after steps until a query actually touches a moving layer.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use rapier3d::geometry::{ColliderHandle, InteractionGroups, InteractionTestMode, Ray};
use rapier3d::math::{Pose, Vector};
use rapier3d::parry::query::{RayCast as _, RayIntersection, ShapeCastOptions};
use rapier3d::parry::shape::HeightField;
use regia_core::math::{Quat, Vec3};
use regia_ecs::prelude::Entity;
use regia_phys_core::TaskExecutor;
use regia_phys_core::aabb_tree::{AabbTree, BoxCastInput, NULL_INDEX, RayCastInput, union as aabb_union};
use regia_phys_core::float::det_clamp;
use regia_phys_core::linalg::{Aabb as CoreAabb, Vec3 as CoreVec3};

use super::phys_v2::{PairKey, V2State, ckey, pair, pose_point};
use super::phys_v2_store::{OwnColliderRecord, OwnStore, compose_pose};
use super::rapier::{
    INSIDE_START, exit_normal, heightfield_vertical_hit, starts_inside_at, surface_normal_and_distance_at,
};
use super::{ColliderId, PointHitRecord, QueryOps, QueryScope, RayHitRecord, ShapeHitRecord, ShapeQuery};
use crate::components::ColliderShape;
use crate::convert::{from_rapier_pose, from_rapier_vec3, to_rapier_pose, to_rapier_vec3};
use crate::query_batch::ComputeExecutor;
use crate::step::{shape_axis_rotation, shape_to_shared_shape};
use crate::world::PhysicsWorld;
use regia_core::math::det::quat_rotate;

const FLAG_MOVING: u8 = 1 << 0;
const FLAG_DYNAMIC: u8 = 1 << 1;
const FLAG_DYNAMIC_SOLID: u8 = 1 << 2;
const FLAG_SENSOR: u8 = 1 << 3;
const FLAG_HEIGHTFIELD: u8 = 1 << 4;

/// Category bit marking colliders whose interaction test uses `InteractionTestMode::Or`, so
/// filtered queries always visit them and evaluate the full `InteractionGroups::test`.
const CATEGORY_ALWAYS_TEST: u64 = 1u64 << 32;
/// Category bit set on every collider so unfiltered (`u64::MAX`) queries visit even colliders with
/// empty membership bits (such as complex query twins or out-of-range layers).
const CATEGORY_ANY_COLLIDER: u64 = 1u64 << 33;

/// Computes the `AabbTree` category bitmask for a collider.
#[inline]
fn collider_category_bits(co: &OwnColliderRecord) -> u64 {
    let groups = co.collision_groups;
    let mut bits = u64::from(groups.memberships.bits()) | CATEGORY_ANY_COLLIDER;
    if groups.test_mode == InteractionTestMode::Or {
        bits |= CATEGORY_ALWAYS_TEST;
    }
    bits
}

/// Computes the `AabbTree` query mask for `groups` and role presence.
#[inline]
pub(super) fn query_mask_bits(groups: InteractionGroups, roles: bool) -> u64 {
    if roles || groups.test_mode == InteractionTestMode::Or {
        u64::MAX
    } else {
        u64::from(groups.filter.bits()) | CATEGORY_ALWAYS_TEST
    }
}

#[inline]
fn test_category_bits(category_bits: u64, mask_bits: u64, require_all: bool) -> bool {
    if require_all {
        category_bits & mask_bits == mask_bits
    } else {
        category_bits & mask_bits != 0
    }
}

/// One collider entry in [`CoreQueryIndex`].
#[derive(Clone, Copy)]
struct IndexedCollider {
    generation: u32,
    /// Proxy id in `static_tree` or `moving_tree`; `NULL_INDEX` for static heightfields.
    proxy_id: i32,
    pose: Pose,
    aabb: CoreAabb,
    /// Local shape AABB used to detect in-place `Collider::set_shape` edits without rescanning
    /// unchanged geometry.
    local_aabb: CoreAabb,
    category_bits: u64,
    groups: InteractionGroups,
    entity: Option<Entity>,
    flags: u8,
}

impl IndexedCollider {
    #[inline]
    fn is_moving(self) -> bool {
        self.flags & FLAG_MOVING != 0
    }

    #[inline]
    fn is_dynamic(self) -> bool {
        self.flags & FLAG_DYNAMIC != 0
    }

    #[inline]
    fn is_dynamic_solid(self) -> bool {
        self.flags & FLAG_DYNAMIC_SOLID != 0
    }

    #[inline]
    fn is_sensor(self) -> bool {
        self.flags & FLAG_SENSOR != 0
    }

    #[inline]
    fn is_heightfield(self) -> bool {
        self.flags & FLAG_HEIGHTFIELD != 0
    }
}

/// Precomputed per-cell local Y bounds for bit-identical heightfield raycast culling (ADR-17294).
///
/// Wrapped in `Arc` inside [`StaticHeightField`] so copy-on-write clones of [`CoreQueryIndex`]
/// never duplicate the cell table.
struct HeightFieldAccel {
    /// Shape allocation pointer, type tag, and local AABB bits for reusing across full syncs.
    key: [u64; 4],
    nrows: usize,
    ncols: usize,
    /// `[min_y, max_y]` in local coordinates for cell `(i, j)` at `i * ncols + j`. Removed cells
    /// store `[f32::INFINITY, f32::NEG_INFINITY]`.
    cell_y: Vec<[f32; 2]>,
}

impl HeightFieldAccel {
    fn key_of(co: &OwnColliderRecord) -> [u64; 4] {
        let shape = co.shape.shared_shape();
        let identity = Arc::as_ptr(&shape.0).cast::<()>().addr() as u64;
        let aabb = shape.compute_local_aabb();
        let bits = |a: f32, b: f32| (u64::from(a.to_bits()) << 32) | u64::from(b.to_bits());
        [
            identity ^ ((shape.shape_type() as u64) << 56),
            bits(aabb.mins.x, aabb.mins.y),
            bits(aabb.mins.z, aabb.maxs.x),
            bits(aabb.maxs.y, aabb.maxs.z),
        ]
    }

    fn build(co: &OwnColliderRecord, field: &HeightField) -> Self {
        let nrows = field.nrows();
        let ncols = field.ncols();
        let mut cell_y = Vec::with_capacity(nrows.saturating_mul(ncols));
        for i in 0..nrows {
            for j in 0..ncols {
                let (t1, t2) = field.triangles_at(i, j);
                let mut lo = f32::INFINITY;
                let mut hi = f32::NEG_INFINITY;
                let mut non_finite = false;
                for tri in [t1, t2].into_iter().flatten() {
                    for y in [tri.a.y, tri.b.y, tri.c.y] {
                        if !y.is_finite() {
                            non_finite = true;
                        } else {
                            if y < lo {
                                lo = y;
                            }
                            if y > hi {
                                hi = y;
                            }
                        }
                    }
                }
                if non_finite {
                    cell_y.push([f32::NEG_INFINITY, f32::INFINITY]);
                } else {
                    cell_y.push([lo, hi]);
                }
            }
        }
        Self {
            key: Self::key_of(co),
            nrows,
            ncols,
            cell_y,
        }
    }

    #[inline]
    fn triangle_id(&self, i: usize, j: usize, left: bool) -> u32 {
        let tid = j * self.nrows + i;
        if left {
            tid as u32
        } else {
            (tid + self.nrows * self.ncols) as u32
        }
    }

    /// Accelerated local-space heightfield ray cast matching `parry3d`'s
    /// `HeightField::cast_local_ray_and_get_normal` bit for bit.
    ///
    /// Uses the identical grid entry and single-cell stepping formulas (caching the unchanged
    /// axis's boundary crossing parameter) and skips `triangles_at` on cells whose precomputed
    /// `[min_y, max_y]` lies strictly outside the ray's conservatively padded Y span across the
    /// cell.
    fn cast_local_ray_and_get_normal(
        &self,
        field: &HeightField,
        ray: &Ray,
        max_time_of_impact: f32,
        solid: bool,
    ) -> Option<RayIntersection> {
        let nrows = self.nrows;
        let ncols = self.ncols;
        if nrows == 0
            || ncols == 0
            || !(field.scale().x > 0.0 && field.scale().z > 0.0)
            || !ray.origin.is_finite()
            || !ray.dir.is_finite()
        {
            return field.cast_local_ray_and_get_normal(ray, max_time_of_impact, solid);
        }

        let aabb = field.local_aabb();
        let (min_t, mut max_t) = aabb.clip_ray_parameters(ray)?;
        if min_t.is_finite() && max_time_of_impact.is_finite() && min_t > max_time_of_impact + 1.0e-3 {
            return None;
        }
        max_t = max_t.min(max_time_of_impact);
        if !min_t.is_finite() || !max_t.is_finite() {
            return field.cast_local_ray_and_get_normal(ray, max_time_of_impact, solid);
        }

        let clip_ray_a = ray.point_at(min_t);
        let mut cell = match field.cell_at_point(clip_ray_a) {
            Some(cell) => cell,
            None => {
                let i = if ray.origin.z > 0.0 { nrows - 1 } else { 0 };
                let j = if ray.origin.x > 0.0 { ncols - 1 } else { 0 };
                (i, j)
            }
        };

        let dir_x = ray.dir.x;
        let dir_z = ray.dir.z;
        let right = dir_x > 0.0;
        let down = dir_z > 0.0;
        let mut toi_x = if dir_x > 0.0 {
            (field.x_at(cell.1 + 1) - ray.origin.x) / dir_x
        } else if dir_x < 0.0 {
            (field.x_at(cell.1) - ray.origin.x) / dir_x
        } else {
            f32::MAX
        };
        let mut toi_z = if dir_z > 0.0 {
            (field.z_at(cell.0 + 1) - ray.origin.z) / dir_z
        } else if dir_z < 0.0 {
            (field.z_at(cell.0) - ray.origin.z) / dir_z
        } else {
            f32::MAX
        };

        let mut t_enter = min_t.max(0.0);

        loop {
            let t_step = toi_x.min(toi_z);
            let t_exit = t_step.min(max_t);
            let test_cell = if toi_x >= 0.0 && toi_z >= 0.0 && t_enter <= t_exit {
                let [cy_min, cy_max] = self.cell_y[cell.0 * ncols + cell.1];
                if cy_min > cy_max {
                    false
                } else {
                    let y0 = ray.origin.y + t_enter * ray.dir.y;
                    let y1 = ray.origin.y + t_exit * ray.dir.y;
                    let (ray_y_min, ray_y_max) = if y0 <= y1 { (y0, y1) } else { (y1, y0) };
                    let y_mag = ray_y_min.abs().max(ray_y_max.abs());
                    let t_mag = t_enter.abs().max(t_exit.abs());
                    let slack = 1.0e-3 * (1.0 + y_mag) + 1.0e-4 * ray.dir.y.abs() * (1.0 + t_mag);
                    !(ray_y_max + slack < cy_min || ray_y_min - slack > cy_max)
                }
            } else {
                true
            };

            if test_cell {
                let tris = field.triangles_at(cell.0, cell.1);
                let inter1 = tris
                    .0
                    .and_then(|tri| tri.cast_local_ray_and_get_normal(ray, max_time_of_impact, solid));
                let inter2 = tris
                    .1
                    .and_then(|tri| tri.cast_local_ray_and_get_normal(ray, max_time_of_impact, solid));

                match (inter1, inter2) {
                    (Some(mut inter1), Some(mut inter2)) => {
                        if inter1.time_of_impact < inter2.time_of_impact {
                            inter1.subshape = self.triangle_id(cell.0, cell.1, true);
                            return Some(inter1);
                        } else {
                            inter2.subshape = self.triangle_id(cell.0, cell.1, false);
                            return Some(inter2);
                        }
                    }
                    (Some(mut inter), None) => {
                        inter.subshape = self.triangle_id(cell.0, cell.1, true);
                        return Some(inter);
                    }
                    (None, Some(mut inter)) => {
                        inter.subshape = self.triangle_id(cell.0, cell.1, false);
                        return Some(inter);
                    }
                    (None, None) => {}
                }
            }

            if toi_x > max_t && toi_z > max_t {
                break;
            }

            if toi_x >= 0.0 && toi_x < toi_z {
                t_enter = toi_x;
                if right {
                    cell.1 += 1;
                } else if cell.1 > 0 {
                    cell.1 -= 1;
                } else {
                    break;
                }
                if cell.1 >= ncols {
                    break;
                }
                toi_x = if right {
                    (field.x_at(cell.1 + 1) - ray.origin.x) / dir_x
                } else {
                    (field.x_at(cell.1) - ray.origin.x) / dir_x
                };
            } else if toi_z >= 0.0 {
                t_enter = toi_z;
                if down {
                    cell.0 += 1;
                } else if cell.0 > 0 {
                    cell.0 -= 1;
                } else {
                    break;
                }
                if cell.0 >= nrows {
                    break;
                }
                toi_z = if down {
                    (field.z_at(cell.0 + 1) - ray.origin.z) / dir_z
                } else {
                    (field.z_at(cell.0) - ray.origin.z) / dir_z
                };
            } else {
                break;
            }
        }

        None
    }

    #[inline]
    fn cast_ray_and_get_normal(
        &self,
        field: &HeightField,
        pose: &Pose,
        ray: &Ray,
        max_time_of_impact: f32,
        solid: bool,
    ) -> Option<RayIntersection> {
        let ls_ray = ray.inverse_transform_by(pose);
        self.cast_local_ray_and_get_normal(field, &ls_ray, max_time_of_impact, solid)
            .map(|inter| inter.transform_by(pose))
    }

    /// Accelerated local-space heightfield occlusion cast returning the first hit TOI (matching
    /// [`Self::cast_local_ray_and_get_normal`]'s hit/miss decision bit for bit while skipping
    /// normal transformation and subshape id computation).
    fn cast_local_ray_toi(
        &self,
        field: &HeightField,
        ray: &Ray,
        max_time_of_impact: f32,
        solid: bool,
    ) -> Option<f32> {
        let nrows = self.nrows;
        let ncols = self.ncols;
        if nrows == 0
            || ncols == 0
            || !(field.scale().x > 0.0 && field.scale().z > 0.0)
            || !ray.origin.is_finite()
            || !ray.dir.is_finite()
        {
            return field.cast_local_ray(ray, max_time_of_impact, solid);
        }

        let aabb = field.local_aabb();
        let (min_t, mut max_t) = aabb.clip_ray_parameters(ray)?;
        if min_t.is_finite() && max_time_of_impact.is_finite() && min_t > max_time_of_impact + 1.0e-3 {
            return None;
        }
        max_t = max_t.min(max_time_of_impact);
        if !min_t.is_finite() || !max_t.is_finite() {
            return field.cast_local_ray(ray, max_time_of_impact, solid);
        }

        let clip_ray_a = ray.point_at(min_t);
        let mut cell = match field.cell_at_point(clip_ray_a) {
            Some(cell) => cell,
            None => {
                let i = if ray.origin.z > 0.0 { nrows - 1 } else { 0 };
                let j = if ray.origin.x > 0.0 { ncols - 1 } else { 0 };
                (i, j)
            }
        };

        let dir_x = ray.dir.x;
        let dir_z = ray.dir.z;
        let right = dir_x > 0.0;
        let down = dir_z > 0.0;
        let mut toi_x = if dir_x > 0.0 {
            (field.x_at(cell.1 + 1) - ray.origin.x) / dir_x
        } else if dir_x < 0.0 {
            (field.x_at(cell.1) - ray.origin.x) / dir_x
        } else {
            f32::MAX
        };
        let mut toi_z = if dir_z > 0.0 {
            (field.z_at(cell.0 + 1) - ray.origin.z) / dir_z
        } else if dir_z < 0.0 {
            (field.z_at(cell.0) - ray.origin.z) / dir_z
        } else {
            f32::MAX
        };

        let mut t_enter = min_t.max(0.0);

        loop {
            let t_step = toi_x.min(toi_z);
            let t_exit = t_step.min(max_t);
            let test_cell = if toi_x >= 0.0 && toi_z >= 0.0 && t_enter <= t_exit {
                let [cy_min, cy_max] = self.cell_y[cell.0 * ncols + cell.1];
                if cy_min > cy_max {
                    false
                } else {
                    let y0 = ray.origin.y + t_enter * ray.dir.y;
                    let y1 = ray.origin.y + t_exit * ray.dir.y;
                    let (ray_y_min, ray_y_max) = if y0 <= y1 { (y0, y1) } else { (y1, y0) };
                    let y_mag = ray_y_min.abs().max(ray_y_max.abs());
                    let t_mag = t_enter.abs().max(t_exit.abs());
                    let slack = 1.0e-3 * (1.0 + y_mag) + 1.0e-4 * ray.dir.y.abs() * (1.0 + t_mag);
                    !(ray_y_max + slack < cy_min || ray_y_min - slack > cy_max)
                }
            } else {
                true
            };

            if test_cell {
                let tris = field.triangles_at(cell.0, cell.1);
                let t1 = tris
                    .0
                    .and_then(|tri| tri.cast_local_ray(ray, max_time_of_impact, solid));
                let t2 = tris
                    .1
                    .and_then(|tri| tri.cast_local_ray(ray, max_time_of_impact, solid));
                match (t1, t2) {
                    (Some(a), Some(b)) => return Some(if a < b { a } else { b }),
                    (Some(a), None) => return Some(a),
                    (None, Some(b)) => return Some(b),
                    (None, None) => {}
                }
            }

            if toi_x > max_t && toi_z > max_t {
                break;
            }

            if toi_x >= 0.0 && toi_x < toi_z {
                t_enter = toi_x;
                if right {
                    cell.1 += 1;
                } else if cell.1 > 0 {
                    cell.1 -= 1;
                } else {
                    break;
                }
                if cell.1 >= ncols {
                    break;
                }
                toi_x = if right {
                    (field.x_at(cell.1 + 1) - ray.origin.x) / dir_x
                } else {
                    (field.x_at(cell.1) - ray.origin.x) / dir_x
                };
            } else if toi_z >= 0.0 {
                t_enter = toi_z;
                if down {
                    cell.0 += 1;
                } else if cell.0 > 0 {
                    cell.0 -= 1;
                } else {
                    break;
                }
                if cell.0 >= nrows {
                    break;
                }
                toi_z = if down {
                    (field.z_at(cell.0 + 1) - ray.origin.z) / dir_z
                } else {
                    (field.z_at(cell.0) - ray.origin.z) / dir_z
                };
            } else {
                break;
            }
        }

        None
    }

    #[inline]
    fn cast_ray_toi(
        &self,
        field: &HeightField,
        pose: &Pose,
        ray: &Ray,
        max_time_of_impact: f32,
        solid: bool,
    ) -> Option<f32> {
        let ls_ray = ray.inverse_transform_by(pose);
        self.cast_local_ray_toi(field, &ls_ray, max_time_of_impact, solid)
    }
}

/// Static heightfield collider tracked separately from `static_tree` so giant terrain bounds never
/// inflate the static prop BVH and prop hits shrink `max_toi` before walking the terrain.
#[derive(Clone)]
struct StaticHeightField {
    handle: ColliderHandle,
    pose: Pose,
    aabb: CoreAabb,
    category_bits: u64,
    groups: InteractionGroups,
    entity: Option<Entity>,
    is_sensor: bool,
    accel: Arc<HeightFieldAccel>,
}

/// Computes the cached motion, sensor, and shape flags for an enabled collider.
fn collider_flags(physics: &PhysicsWorld, state: &V2State, co: &OwnColliderRecord) -> u8 {
    let mut flags = 0u8;
    let is_sensor = co.sensor;
    if is_sensor {
        flags |= FLAG_SENSOR;
    }
    if co.shape.is_heightfield() {
        flags |= FLAG_HEIGHTFIELD;
    }
    if let Some(parent) = co.parent {
        let is_dynamic = state.is_body_dynamic_or_untracked(physics, parent);
        let is_moving = is_dynamic || !state.is_body_static_or_untracked(physics, parent);
        if is_moving {
            flags |= FLAG_MOVING;
        }
        if is_dynamic {
            flags |= FLAG_DYNAMIC;
            if !is_sensor {
                flags |= FLAG_DYNAMIC_SOLID;
            }
        }
    }
    flags
}

/// Lazy core `AabbTree` spatial index over live facade colliders, split into static props,
/// static heightfields, and moving colliders (ADR-17294).
#[derive(Clone, Default)]
pub(crate) struct CoreQueryIndex {
    static_tree: AabbTree,
    moving_tree: AabbTree,
    static_heightfields: Vec<StaticHeightField>,
    /// Bitwise OR of `category_bits` across all colliders currently in `moving_tree`.
    moving_layer_mask: u64,
    /// Whether `moving_tree` currently contains any heightfield collider.
    moving_has_heightfield: bool,
    /// Set when `static_tree` topology or boxes changed and needs a DFS `rebuild(true)`.
    static_tree_dirty: bool,
    /// Number of moving-tree pose refresh passes executed (inspected by unit tests).
    moving_sync_count: u64,
    /// Dense collider table indexed by `ckey(handle).0`.
    entries: Vec<Option<IndexedCollider>>,
    /// Indexed colliders whose parent body is dynamic or kinematic, kept sorted by index.
    moving: Vec<ColliderHandle>,
    /// Reusable scratch buffer for full-sync stale removal.
    stale_scratch: Vec<ColliderHandle>,
    /// Core narrow-phase shapes of each collider in its own frame, built on first use by the
    /// contact queries (ADR-16082).
    pub(super) geometry: super::phys_v2_contacts::GeometryCache,
    /// Full reconciliations over every collider.
    #[cfg(test)]
    pub(super) full_syncs: usize,
    /// Syncs that applied only a recorded delta.
    #[cfg(test)]
    pub(super) incremental_syncs: usize,
    /// Colliders whose proxy an incremental sync moved.
    #[cfg(test)]
    pub(super) incremental_updated_colliders: usize,
}

/// Authoritative per-collider metadata sampled during index synchronization.
#[derive(Clone, Copy)]
struct ColliderSnapshot {
    world_pose: Pose,
    local_aabb: CoreAabb,
    aabb: CoreAabb,
    category_bits: u64,
    groups: InteractionGroups,
    entity: Option<Entity>,
    flags: u8,
}

/// One changed or newly added collider prepared by [`sync_if_dirty_parallel_masked`].
struct ColliderUpdate {
    seq: usize,
    handle: ColliderHandle,
    snap: ColliderSnapshot,
}

impl CoreQueryIndex {
    /// Clears all cached proxies (e.g. after a rollback restore).
    pub(crate) fn clear(&mut self) {
        self.static_tree = AabbTree::new();
        self.moving_tree = AabbTree::new();
        self.static_heightfields.clear();
        self.moving_layer_mask = 0;
        self.moving_has_heightfield = false;
        self.static_tree_dirty = false;
        self.entries.clear();
        self.moving.clear();
        self.stale_scratch.clear();
        self.geometry.clear();
    }

    #[cfg(test)]
    pub(crate) fn moving_sync_count(&self) -> u64 {
        self.moving_sync_count
    }

    #[inline]
    fn entry_of(&self, handle: ColliderHandle) -> Option<&IndexedCollider> {
        let (index, generation) = ckey(handle);
        self.entries
            .get(index as usize)
            .and_then(Option::as_ref)
            .filter(|e| e.generation == generation)
    }

    #[inline]
    fn entry_mut(&mut self, handle: ColliderHandle) -> Option<&mut IndexedCollider> {
        let (index, generation) = ckey(handle);
        self.entries
            .get_mut(index as usize)
            .and_then(Option::as_mut)
            .filter(|e| e.generation == generation)
    }

    fn take_static_hf(&mut self, handle: ColliderHandle) -> Option<StaticHeightField> {
        let pos = self
            .static_heightfields
            .iter()
            .position(|hf| hf.handle == handle)?;
        Some(self.static_heightfields.remove(pos))
    }

    fn insert_static_hf(&mut self, hf: StaticHeightField) {
        let k = ckey(hf.handle);
        let pos = self
            .static_heightfields
            .partition_point(|existing| ckey(existing.handle) < k);
        self.static_heightfields.insert(pos, hf);
    }

    fn remove_from_spatial(
        &mut self,
        handle: ColliderHandle,
        entry: IndexedCollider,
    ) -> Option<Arc<HeightFieldAccel>> {
        if entry.is_moving() {
            if entry.proxy_id != NULL_INDEX {
                self.moving_tree.destroy_proxy(entry.proxy_id);
            }
            None
        } else if entry.is_heightfield() {
            self.take_static_hf(handle).map(|hf| hf.accel)
        } else {
            if entry.proxy_id != NULL_INDEX {
                self.static_tree.destroy_proxy(entry.proxy_id);
                self.static_tree_dirty = true;
            }
            None
        }
    }

    fn insert_into_spatial(
        &mut self,
        handle: ColliderHandle,
        co: &OwnColliderRecord,
        entry: &mut IndexedCollider,
        prev_accel: Option<Arc<HeightFieldAccel>>,
    ) {
        if entry.is_moving() {
            entry.proxy_id =
                self.moving_tree
                    .create_proxy(entry.aabb, entry.category_bits, pack_collider(handle), false);
        } else if entry.is_heightfield() {
            entry.proxy_id = NULL_INDEX;
            if let Some(field) = co.shape.shared_shape().as_heightfield() {
                let key = HeightFieldAccel::key_of(co);
                let accel = match prev_accel {
                    Some(existing) if existing.key == key => existing,
                    _ => Arc::new(HeightFieldAccel::build(co, field)),
                };
                self.insert_static_hf(StaticHeightField {
                    handle,
                    pose: entry.pose,
                    aabb: entry.aabb,
                    category_bits: entry.category_bits,
                    groups: entry.groups,
                    entity: entry.entity,
                    is_sensor: entry.is_sensor(),
                    accel,
                });
            }
        } else {
            entry.proxy_id =
                self.static_tree
                    .create_proxy(entry.aabb, entry.category_bits, pack_collider(handle), false);
            self.static_tree_dirty = true;
        }
    }

    fn upsert_collider(
        &mut self,
        handle: ColliderHandle,
        co: &OwnColliderRecord,
        snap: ColliderSnapshot,
    ) -> bool {
        let ColliderSnapshot {
            world_pose,
            local_aabb,
            aabb,
            category_bits,
            groups,
            entity,
            flags,
        } = snap;
        let (index, generation) = ckey(handle);
        let idx = index as usize;
        if idx >= self.entries.len() {
            self.entries.resize(idx + 1, None);
        }
        let new_moving = flags & FLAG_MOVING != 0;
        let new_hf = flags & FLAG_HEIGHTFIELD != 0;
        let mut moving_changed = false;

        if let Some(existing) = self.entries[idx] {
            if existing.generation == generation
                && existing.is_moving() == new_moving
                && existing.is_heightfield() == new_hf
                && existing.category_bits == category_bits
            {
                let aabb_changed = existing.aabb != aabb;
                let proxy_id = existing.proxy_id;
                let updated = IndexedCollider {
                    generation,
                    proxy_id,
                    pose: world_pose,
                    aabb,
                    local_aabb,
                    category_bits,
                    groups,
                    entity,
                    flags,
                };
                self.entries[idx] = Some(updated);
                if new_moving {
                    if aabb_changed && proxy_id != NULL_INDEX {
                        self.moving_tree.move_proxy(proxy_id, aabb, false);
                    }
                } else if new_hf {
                    if let Some(hf) = self.static_heightfields.iter_mut().find(|h| h.handle == handle) {
                        hf.pose = world_pose;
                        hf.aabb = aabb;
                        hf.groups = groups;
                        hf.entity = entity;
                        hf.is_sensor = updated.is_sensor();
                        let key = HeightFieldAccel::key_of(co);
                        if hf.accel.key != key
                            && let Some(field) = co.shape.shared_shape().as_heightfield()
                        {
                            hf.accel = Arc::new(HeightFieldAccel::build(co, field));
                        }
                    }
                } else if aabb_changed && proxy_id != NULL_INDEX {
                    self.static_tree.move_proxy(proxy_id, aabb, false);
                    self.static_tree_dirty = true;
                }
                return false;
            }
            // Generation, bucket, or category bits changed: detach old spatial entry and reinsert.
            let old_handle = ColliderHandle::from_raw_parts(index, existing.generation);
            let prev_accel = self.remove_from_spatial(old_handle, existing);
            if existing.is_moving() != new_moving || (new_moving && existing.category_bits != category_bits) {
                moving_changed = true;
            }
            let mut entry = IndexedCollider {
                generation,
                proxy_id: NULL_INDEX,
                pose: world_pose,
                aabb,
                local_aabb,
                category_bits,
                groups,
                entity,
                flags,
            };
            self.insert_into_spatial(handle, co, &mut entry, prev_accel);
            self.entries[idx] = Some(entry);
            return moving_changed;
        }

        let mut entry = IndexedCollider {
            generation,
            proxy_id: NULL_INDEX,
            pose: world_pose,
            aabb,
            local_aabb,
            category_bits,
            groups,
            entity,
            flags,
        };
        self.insert_into_spatial(handle, co, &mut entry, None);
        self.entries[idx] = Some(entry);
        new_moving
    }

    fn remove_entry(&mut self, handle: ColliderHandle) -> Option<IndexedCollider> {
        let (index, generation) = ckey(handle);
        let slot = self.entries.get_mut(index as usize)?;
        if slot.is_some_and(|e| e.generation == generation) {
            let entry = slot.take()?;
            let _ = self.remove_from_spatial(handle, entry);
            self.geometry.remove(handle);
            Some(entry)
        } else {
            None
        }
    }

    fn rebuild_moving(&mut self) {
        self.moving.clear();
        let mut mask = 0u64;
        let mut has_hf = false;
        for (index, slot) in self.entries.iter().enumerate() {
            if let Some(entry) = slot
                && entry.is_moving()
            {
                self.moving
                    .push(ColliderHandle::from_raw_parts(index as u32, entry.generation));
                mask |= entry.category_bits;
                if entry.is_heightfield() {
                    has_hf = true;
                }
            }
        }
        self.moving_layer_mask = mask;
        self.moving_has_heightfield = has_hf;
    }

    fn finish_static_tree(&mut self) {
        if self.static_tree_dirty {
            self.static_tree.rebuild(true);
            self.static_tree_dirty = false;
        }
    }

    fn remove_stale(&mut self, store: &OwnStore) {
        self.stale_scratch.clear();
        for (index, slot) in self.entries.iter().enumerate() {
            if let Some(entry) = slot {
                let handle = ColliderHandle::from_raw_parts(index as u32, entry.generation);
                if !store.collider(handle).is_some_and(|co| co.enabled) {
                    self.stale_scratch.push(handle);
                }
            }
        }
        let stale = std::mem::take(&mut self.stale_scratch);
        for handle in &stale {
            let _ = self.remove_entry(*handle);
        }
        self.stale_scratch = stale;
        self.stale_scratch.clear();
    }

    fn remove_handles(&mut self, handles: &[ColliderHandle]) {
        if handles.is_empty() {
            return;
        }
        let mut removed_moving = false;
        for &handle in handles {
            if let Some(entry) = self.remove_entry(handle)
                && entry.is_moving()
            {
                removed_moving = true;
            }
        }
        if removed_moving {
            self.rebuild_moving();
        }
    }

    fn apply_full_updates(&mut self, store: &OwnStore, updates: &[ColliderUpdate]) {
        self.remove_stale(store);
        for u in updates {
            let Some(co) = store.collider(u.handle) else {
                continue;
            };
            let _ = self.upsert_collider(u.handle, co, u.snap);
        }
        self.rebuild_moving();
        self.finish_static_tree();
    }

    fn apply_incremental_updates(
        &mut self,
        store: &OwnStore,
        removed: &[ColliderHandle],
        updates: &[ColliderUpdate],
        counted_moving_sync: bool,
    ) {
        self.remove_handles(removed);
        let mut moving_changed = false;
        for u in updates {
            let Some(co) = store.collider(u.handle) else {
                continue;
            };
            if self.upsert_collider(u.handle, co, u.snap) {
                moving_changed = true;
            }
        }
        if moving_changed {
            self.rebuild_moving();
        }
        if counted_moving_sync {
            self.moving_sync_count += 1;
        }
        self.finish_static_tree();
    }

    fn apply_moving_updates(&mut self, updates: &[ColliderUpdate]) {
        for u in updates {
            if let Some(entry) = self.entry_mut(u.handle) {
                entry.pose = u.snap.world_pose;
                entry.aabb = u.snap.aabb;
                let proxy_id = entry.proxy_id;
                if proxy_id != NULL_INDEX {
                    self.moving_tree.move_proxy(proxy_id, u.snap.aabb, false);
                }
            }
        }
        self.moving_sync_count += 1;
    }

    /// Synchronizes every enabled collider's authoritative pose, AABB, category bits, and entity.
    fn sync_full(&mut self, physics: &PhysicsWorld, state: &V2State, store: &OwnStore) {
        let _span = tracing::trace_span!("phys_v2.query_index").entered();
        #[cfg(test)]
        {
            self.full_syncs += 1;
        }
        self.remove_stale(store);
        for (handle, co) in store.colliders_iter() {
            if !co.enabled {
                continue;
            }
            let world_pose_vq = collider_world_pose_own(physics, state, co);
            let world_pose = to_rapier_pose(world_pose_vq.0, world_pose_vq.1);
            let local_aabb = co.local_aabb_in_parent();
            let flags = collider_flags(physics, state, co);
            let category_bits = collider_category_bits(co);
            let groups = co.collision_groups;
            let entity = physics.entity_of_collider_raw(handle);
            if let Some(existing) = self.entry_of(handle)
                && existing.pose == world_pose
                && existing.local_aabb == local_aabb
                && existing.flags == flags
                && existing.category_bits == category_bits
                && existing.groups == groups
                && existing.entity == entity
            {
                continue;
            }
            let aabb = co.shape.compute_aabb(world_pose_vq);
            let _ = self.upsert_collider(
                handle,
                co,
                ColliderSnapshot {
                    world_pose,
                    local_aabb,
                    aabb,
                    category_bits,
                    groups,
                    entity,
                    flags,
                },
            );
        }
        self.rebuild_moving();
        self.finish_static_tree();
    }

    /// Applies incremental topology additions and removals without refreshing existing moving
    /// colliders (which stay lazy until a query's mask overlaps `moving_layer_mask`).
    fn sync_incremental_topology(
        &mut self,
        physics: &PhysicsWorld,
        state: &V2State,
        store: &OwnStore,
        delta: &super::phys_v2::QueryIndexDelta,
    ) {
        if delta.removed.is_empty() && delta.added.is_empty() {
            return;
        }
        let _span = tracing::trace_span!("phys_v2.query_index").entered();
        #[cfg(test)]
        {
            self.incremental_syncs += 1;
        }
        self.remove_handles(&delta.removed);
        let mut moving_changed = false;
        if !delta.added.is_empty() {
            let mut added = delta.added.clone();
            added.sort_unstable_by_key(|&h| ckey(h));
            added.dedup();
            for handle in added {
                let Some(co) = store.collider(handle) else {
                    continue;
                };
                if !co.enabled {
                    continue;
                }
                let world_pose_vq = collider_world_pose_own(physics, state, co);
                let world_pose = to_rapier_pose(world_pose_vq.0, world_pose_vq.1);
                let local_aabb = co.local_aabb_in_parent();
                let flags = collider_flags(physics, state, co);
                let category_bits = collider_category_bits(co);
                let groups = co.collision_groups;
                let entity = physics.entity_of_collider_raw(handle);
                if let Some(existing) = self.entry_of(handle)
                    && existing.pose == world_pose
                    && existing.local_aabb == local_aabb
                    && existing.flags == flags
                    && existing.category_bits == category_bits
                    && existing.groups == groups
                    && existing.entity == entity
                {
                    continue;
                }
                #[cfg(test)]
                if self.entry_of(handle).is_some() {
                    self.incremental_updated_colliders += 1;
                }
                let aabb = co.shape.compute_aabb(world_pose_vq);
                if self.upsert_collider(
                    handle,
                    co,
                    ColliderSnapshot {
                        world_pose,
                        local_aabb,
                        aabb,
                        category_bits,
                        groups,
                        entity,
                        flags,
                    },
                ) {
                    moving_changed = true;
                }
            }
        }
        if moving_changed {
            self.rebuild_moving();
        }
        self.finish_static_tree();
    }

    /// Refreshes poses and AABBs of all moving colliders in `moving_tree` on the calling thread.
    fn sync_moving_serial(&mut self, physics: &PhysicsWorld, state: &V2State, store: &OwnStore) {
        let _span = tracing::trace_span!("phys_v2.query_index").entered();
        #[cfg(test)]
        {
            self.incremental_syncs += 1;
        }
        let moving = std::mem::take(&mut self.moving);
        for &handle in &moving {
            let Some(co) = store.collider(handle) else {
                continue;
            };
            if !co.enabled {
                continue;
            }
            let world_pose_vq = collider_world_pose_own(physics, state, co);
            let world_pose = to_rapier_pose(world_pose_vq.0, world_pose_vq.1);
            if let Some(entry) = self.entry_mut(handle) {
                if entry.pose == world_pose {
                    continue;
                }
                let aabb = co.shape.compute_aabb(world_pose_vq);
                entry.pose = world_pose;
                entry.aabb = aabb;
                let proxy_id = entry.proxy_id;
                if proxy_id != NULL_INDEX {
                    self.moving_tree.move_proxy(proxy_id, aabb, false);
                }
                #[cfg(test)]
                {
                    self.incremental_updated_colliders += 1;
                }
            }
        }
        self.moving = moving;
        self.moving_sync_count += 1;
    }

    /// Cached authoritative pose of an indexed collider.
    #[inline]
    pub(super) fn pose_of(&self, handle: ColliderHandle) -> Option<Pose> {
        self.entry_of(handle).map(|e| e.pose)
    }

    /// Cached world AABB of an indexed collider.
    #[inline]
    pub(super) fn aabb_of(&self, handle: ColliderHandle) -> Option<CoreAabb> {
        self.entry_of(handle).map(|e| e.aabb)
    }

    /// Union of the static tree, moving tree, and static heightfield world bounds.
    pub(super) fn root_aabb(&self) -> CoreAabb {
        let mut box_ = aabb_union(self.static_tree.root_aabb(), self.moving_tree.root_aabb());
        for hf in &self.static_heightfields {
            box_ = aabb_union(box_, hf.aabb);
        }
        box_
    }

    /// Queries static props, optionally moving colliders, and static heightfields overlapping `aabb`.
    pub(super) fn query_aabb(
        &self,
        aabb: CoreAabb,
        mask_bits: u64,
        require_all: bool,
        include_moving: bool,
        mut cb: impl FnMut(ColliderHandle) -> bool,
    ) {
        let mut stopped = false;
        self.static_tree.query(aabb, mask_bits, require_all, |_, packed| {
            let keep = cb(unpack_collider(packed));
            if !keep {
                stopped = true;
            }
            keep
        });
        if stopped {
            return;
        }
        if include_moving && (self.moving_layer_mask & mask_bits) != 0 {
            self.moving_tree.query(aabb, mask_bits, require_all, |_, packed| {
                let keep = cb(unpack_collider(packed));
                if !keep {
                    stopped = true;
                }
                keep
            });
            if stopped {
                return;
            }
        }
        for hf in &self.static_heightfields {
            if !test_category_bits(hf.category_bits, mask_bits, require_all) {
                continue;
            }
            if hf.aabb.overlaps(aabb) && !cb(hf.handle) {
                return;
            }
        }
    }

    /// Sweeps a box across static props, optionally moving colliders, and static heightfields.
    pub(super) fn box_cast(
        &self,
        input: &BoxCastInput,
        mask_bits: u64,
        require_all: bool,
        include_moving: bool,
        mut cb: impl FnMut(&BoxCastInput, ColliderHandle) -> f32,
    ) {
        let mut max_fraction = input.max_fraction;
        let mut stopped = false;
        let mut sub_input = *input;
        self.static_tree
            .box_cast(&sub_input, mask_bits, require_all, |cur, _, packed| {
                let value = cb(cur, unpack_collider(packed));
                if value == 0.0 {
                    stopped = true;
                } else if 0.0 < value && value < max_fraction {
                    max_fraction = value;
                }
                value
            });
        if stopped {
            return;
        }
        sub_input.max_fraction = max_fraction;
        if include_moving && (self.moving_layer_mask & mask_bits) != 0 {
            self.moving_tree
                .box_cast(&sub_input, mask_bits, require_all, |cur, _, packed| {
                    let value = cb(cur, unpack_collider(packed));
                    if value == 0.0 {
                        stopped = true;
                    } else if 0.0 < value && value < max_fraction {
                        max_fraction = value;
                    }
                    value
                });
            if stopped {
                return;
            }
            sub_input.max_fraction = max_fraction;
        }
        if self.static_heightfields.is_empty() {
            return;
        }
        let origin_box = input.aabb;
        let d = input.translation;
        let total = |f: f32| {
            let t = f * d;
            CoreAabb {
                lower: origin_box.lower.min(origin_box.lower + t),
                upper: origin_box.upper.max(origin_box.upper + t),
            }
        };
        let mut total_box = total(max_fraction);
        for hf in &self.static_heightfields {
            if !test_category_bits(hf.category_bits, mask_bits, require_all) {
                continue;
            }
            if !hf.aabb.overlaps(total_box) {
                continue;
            }
            sub_input.max_fraction = max_fraction;
            let value = cb(&sub_input, hf.handle);
            if value == 0.0 {
                return;
            }
            if 0.0 < value && value < max_fraction {
                max_fraction = value;
                total_box = total(max_fraction);
            }
        }
    }

    /// Visits colliders nearest to `point` across static props, optionally moving colliders, and
    /// static heightfields.
    fn query_closest(
        &self,
        point: CoreVec3,
        max_distance_sq: f32,
        mask_bits: u64,
        require_all: bool,
        include_moving: bool,
        mut cb: impl FnMut(f32, ColliderHandle) -> f32,
    ) -> f32 {
        let mut min_sq = self.static_tree.query_closest(
            point,
            max_distance_sq,
            mask_bits,
            require_all,
            |ms, _, packed| cb(ms, unpack_collider(packed)),
        );
        if include_moving && (self.moving_layer_mask & mask_bits) != 0 {
            min_sq =
                self.moving_tree
                    .query_closest(point, min_sq, mask_bits, require_all, |ms, _, packed| {
                        cb(ms, unpack_collider(packed))
                    });
        }
        for hf in &self.static_heightfields {
            if !test_category_bits(hf.category_bits, mask_bits, require_all) {
                continue;
            }
            if distance_to_box_sq(point, hf.aabb) < min_sq {
                let dd = cb(min_sq, hf.handle);
                if dd < min_sq {
                    min_sq = dd;
                }
            }
        }
        min_sq
    }
}

#[inline]
fn distance_to_box_sq(p: CoreVec3, a: CoreAabb) -> f32 {
    let q = CoreVec3::new(
        det_clamp(p.x, a.lower.x, a.upper.x),
        det_clamp(p.y, a.lower.y, a.upper.y),
        det_clamp(p.z, a.lower.z, a.upper.z),
    );
    (p - q).length_squared()
}

#[inline]
fn pack_collider(handle: ColliderHandle) -> u64 {
    let (index, generation) = ckey(handle);
    (u64::from(index) << 32) | u64::from(generation)
}

#[inline]
pub(super) fn unpack_collider(packed: u64) -> ColliderHandle {
    ColliderHandle::from_raw_parts((packed >> 32) as u32, packed as u32)
}

#[inline]
pub(super) fn core_vec(v: Vec3) -> CoreVec3 {
    CoreVec3::new(v.x, v.y, v.z)
}

#[inline]
pub(super) fn rapier_aabb_to_core(aabb: rapier3d::parry::bounding_volume::Aabb) -> CoreAabb {
    CoreAabb {
        lower: CoreVec3::new(aabb.mins.x, aabb.mins.y, aabb.mins.z),
        upper: CoreVec3::new(aabb.maxs.x, aabb.maxs.y, aabb.maxs.z),
    }
}

/// Authoritative world pose of `co` from [`OwnStore`] and the core world (plus any pending
/// facade/raw edit), never materializing `PhysicsWorld::bodies` or `PhysicsWorld::colliders`.
pub(crate) fn collider_world_pose_own(
    physics: &PhysicsWorld,
    state: &V2State,
    co: &OwnColliderRecord,
) -> (Vec3, Quat) {
    let local = co.local_pose();
    let Some(parent) = co.parent else {
        return local;
    };
    if let Some(body_pose) = body_pose_for_query(physics, state, parent) {
        compose_pose(from_rapier_pose(&body_pose), local)
    } else {
        local
    }
}

/// Authoritative world pose of `handle` for queries and contact views.
pub(crate) fn body_pose_for_query(
    physics: &PhysicsWorld,
    state: &V2State,
    handle: rapier3d::dynamics::RigidBodyHandle,
) -> Option<Pose> {
    if physics.bodies.has_pending_change_for(handle)
        && let Some(Some(pose)) = physics.bodies.with_existing_compat(|store| {
            let rb = store.set.get(handle)?;
            let changed = store.written_of(handle).is_none_or(|w| {
                let now = super::phys_v2::Written::of(rb);
                now.pose != w.pose
            });
            changed.then_some(*rb.position())
        })
    {
        return Some(pose);
    }
    if let Some(pose) = state.authoritative_body_pose(handle) {
        return Some(pose);
    }
    state
        .store
        .body(handle)
        .map(|rec| to_rapier_pose(rec.translation, rec.rotation))
}

/// What a query reads: the world, its synchronized index and its collider store. Every query
/// function below is a pure read of this view, so any number of threads may run queries over one
/// view.
#[derive(Clone, Copy)]
pub(crate) struct QueryView<'a> {
    physics: &'a PhysicsWorld,
    index: &'a CoreQueryIndex,
    store: &'a OwnStore,
}

/// Brings the index up to date on the calling thread for queries matching `mask_bits`.
///
/// Moving-collider pose refreshes after steps are deferred while `(moving_layer_mask & mask_bits)`
/// is zero, so static-only queries (such as line-of-fire rays) pay O(1) after a step and moving
/// queries refresh `moving_tree` on demand (ADR-17294).
fn sync_if_dirty_masked(
    physics: &PhysicsWorld,
    state: &V2State,
    store: &OwnStore,
    index: &mut Arc<CoreQueryIndex>,
    mask_bits: u64,
) {
    let dirty = state.query_index_is_dirty();
    let moving_dirty = state.query_index_moving_dirty();
    if !dirty && (!moving_dirty || (index.moving_layer_mask & mask_bits) == 0) {
        return;
    }
    if dirty {
        let peek = state.peek_query_index_delta();
        if !peek.full_sync && peek.added.is_empty() && peek.removed.is_empty() {
            if peek.stepped {
                // Store `moving_dirty` before clearing `query_index_dirty` so concurrent lock-free
                // readers checking `dirty` then `moving_dirty` never miss the pending refresh.
                state.set_query_index_moving_dirty(true);
                let _ = state.take_query_index_delta();
                if (index.moving_layer_mask & mask_bits) == 0 {
                    return;
                }
            } else {
                let _ = state.take_query_index_delta();
                if !state.query_index_moving_dirty() || (index.moving_layer_mask & mask_bits) == 0 {
                    return;
                }
            }
        } else {
            if peek.stepped && !peek.full_sync {
                state.set_query_index_moving_dirty(true);
            }
            let delta = state.take_query_index_delta();
            if delta.full_sync {
                Arc::make_mut(index).sync_full(physics, state, store);
                state.set_query_index_moving_dirty(false);
                state.set_query_index_moving_mask(index.moving_layer_mask);
                return;
            }
            Arc::make_mut(index).sync_incremental_topology(physics, state, store, &delta);
        }
    }
    if state.query_index_moving_dirty() && (index.moving_layer_mask & mask_bits) != 0 {
        Arc::make_mut(index).sync_moving_serial(physics, state, store);
        state.set_query_index_moving_dirty(false);
    }
    state.set_query_index_moving_mask(index.moving_layer_mask);
}

/// Runs `f` over the synchronized [`CoreQueryIndex`] and [`OwnStore`], only
/// refreshing moving colliders when `scope`'s layers can hit them.
///
/// `f` runs with the index lock held: never enter a task pool from it. Batches use
/// [`SharedIndex`].
pub(crate) fn with_query_index_for_scope<R>(
    physics: &PhysicsWorld,
    scope: &QueryScope<'_>,
    f: impl FnOnce(QueryView<'_>) -> R,
) -> R {
    let groups = scope_groups(scope);
    let roles = !physics.query_only.is_empty() || !physics.query_twins.is_empty();
    let mask_bits = query_mask_bits(groups, roles);
    let state = physics.backend.v2.read();
    let mut index = state.lock_query_index();
    sync_if_dirty_masked(physics, &state, &state.store, &mut index, mask_bits);
    f(QueryView {
        physics,
        index: &index,
        store: &state.store,
    })
}

/// Runs `f` over the committed state, the fully synchronized [`CoreQueryIndex`] and
/// [`OwnStore`], for sweeps that also read body motion. The index lock is held, as in
/// [`with_query_index_for_scope`].
pub(super) fn with_query_index_state<R>(
    physics: &PhysicsWorld,
    f: impl FnOnce(&V2State, &CoreQueryIndex, &OwnStore) -> R,
) -> R {
    let state = physics.backend.v2.read();
    let mut index = state.lock_query_index();
    sync_if_dirty_masked(physics, &state, &state.store, &mut index, u64::MAX);
    f(&state, &index, &state.store)
}

/// Runs `f` with the fully synchronized [`CoreQueryIndex`] (mutable, for its geometry cache) and
/// [`OwnStore`].
pub(super) fn with_query_index_mut<R>(
    physics: &PhysicsWorld,
    f: impl FnOnce(&mut CoreQueryIndex, &OwnStore) -> R,
) -> R {
    let state = physics.backend.v2.read();
    let mut index = state.lock_query_index();
    sync_if_dirty_masked(physics, &state, &state.store, &mut index, u64::MAX);
    f(Arc::make_mut(&mut index), &state.store)
}

/// Runs `serial` with the fully synchronized [`CoreQueryIndex`] (mutable, for its geometry cache)
/// and [`OwnStore`] under the index lock, then `parallel` over a shared handle to
/// the same index with every lock released, so `parallel` may enter a task pool (see
/// [`SharedIndex`]).
pub(super) fn with_query_index_split<W, R>(
    physics: &PhysicsWorld,
    serial: impl FnOnce(&mut CoreQueryIndex, &OwnStore) -> W,
    parallel: impl FnOnce(&CoreQueryIndex, W) -> R,
) -> R {
    let (index, work) = {
        let state = physics.backend.v2.read();
        let mut index = state.lock_query_index();
        sync_if_dirty_masked(physics, &state, &state.store, &mut index, u64::MAX);
        let work = serial(Arc::make_mut(&mut index), &state.store);
        (Arc::clone(&index), work)
    };
    parallel(&index, work)
}

/// The synchronized index held without any index lock, for queries on many threads at once.
///
/// A thread that waits for a task pool may run unrelated pool tasks meanwhile. If one of those
/// queried this world while the waiting thread held the index lock, it would wait on itself. So a
/// batch synchronizes once, releases the index lock, and only then starts its workers.
pub(crate) struct SharedIndex<'a> {
    physics: &'a PhysicsWorld,
    state: std::sync::RwLockReadGuard<'a, V2State>,
    index: Arc<CoreQueryIndex>,
}

/// Brings the index up to date for queries matching `mask_bits`, fanning out the read-only pose
/// and AABB pass across workers when `physics.execution` allows it.
///
/// No lock on the query index is held while workers run, and removals/updates apply to the trees
/// in deterministic index order so the resulting trees match the serial sync bit for bit.
fn sync_if_dirty_parallel_masked(physics: &PhysicsWorld, state: &V2State, store: &OwnStore, mask_bits: u64) {
    let dirty = state.query_index_is_dirty();
    let moving_dirty = state.query_index_moving_dirty();
    if !dirty && (!moving_dirty || (state.query_index_moving_mask() & mask_bits) == 0) {
        return;
    }
    let workers = physics.execution.resolved().workers;
    if workers <= 1 || store.colliders.len() < 128 {
        let mut index = state.lock_query_index();
        sync_if_dirty_masked(physics, state, store, &mut index, mask_bits);
        return;
    }
    let (prev, want_full, want_moving, added_list) = {
        let mut index = state.lock_query_index();
        let dirty = state.query_index_is_dirty();
        let moving_dirty = state.query_index_moving_dirty();
        if !dirty && (!moving_dirty || (index.moving_layer_mask & mask_bits) == 0) {
            return;
        }
        let delta = if dirty {
            state.peek_query_index_delta()
        } else {
            super::phys_v2::QueryIndexDelta::default()
        };
        if dirty && !delta.full_sync && delta.added.is_empty() && delta.removed.is_empty() {
            if delta.stepped {
                state.set_query_index_moving_dirty(true);
                let _ = state.take_query_index_delta();
                if (index.moving_layer_mask & mask_bits) == 0 {
                    return;
                }
            } else {
                let _ = state.take_query_index_delta();
                if !state.query_index_moving_dirty() || (index.moving_layer_mask & mask_bits) == 0 {
                    return;
                }
            }
        }
        let want_full = dirty && delta.full_sync;
        let need_moving_now = (index.moving_layer_mask & mask_bits) != 0;
        let want_moving =
            !want_full && need_moving_now && ((dirty && delta.stepped) || state.query_index_moving_dirty());
        let work_estimate = if want_full {
            store.colliders.len()
        } else {
            (if want_moving { index.moving.len() } else { 0 }) + delta.added.len()
        };
        if work_estimate < 128 {
            sync_if_dirty_masked(physics, state, store, &mut index, mask_bits);
            return;
        }
        (Arc::clone(&index), want_full, want_moving, delta.added)
    };
    let _span = tracing::trace_span!("phys_v2.query_index").entered();
    let updates = if want_full {
        let enabled: Vec<(ColliderHandle, &OwnColliderRecord)> =
            store.colliders_iter().filter(|(_, co)| co.enabled).collect();
        const CHUNK: usize = 32;
        let next = AtomicUsize::new(0);
        let collected: Mutex<Vec<Vec<ColliderUpdate>>> = Mutex::new(Vec::with_capacity(workers));
        ComputeExecutor.run_workers(workers, &|_| {
            let mut local = Vec::new();
            loop {
                let start = next.fetch_add(CHUNK, Ordering::Relaxed);
                if start >= enabled.len() {
                    break;
                }
                let end = (start + CHUNK).min(enabled.len());
                for (offset, &(handle, co)) in enabled[start..end].iter().enumerate() {
                    let world_pose_vq = collider_world_pose_own(physics, state, co);
                    let world_pose = to_rapier_pose(world_pose_vq.0, world_pose_vq.1);
                    let local_aabb = co.local_aabb_in_parent();
                    let flags = collider_flags(physics, state, co);
                    let category_bits = collider_category_bits(co);
                    let groups = co.collision_groups;
                    let entity = physics.entity_of_collider_raw(handle);
                    if prev.entry_of(handle).is_some_and(|e| {
                        e.pose == world_pose
                            && e.local_aabb == local_aabb
                            && e.flags == flags
                            && e.category_bits == category_bits
                            && e.groups == groups
                            && e.entity == entity
                    }) {
                        continue;
                    }
                    let aabb = co.shape.compute_aabb(world_pose_vq);
                    local.push(ColliderUpdate {
                        seq: start + offset,
                        handle,
                        snap: ColliderSnapshot {
                            world_pose,
                            local_aabb,
                            aabb,
                            category_bits,
                            groups,
                            entity,
                            flags,
                        },
                    });
                }
            }
            if !local.is_empty() {
                collected
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(local);
            }
        });
        let mut updates = Vec::new();
        for part in collected.into_inner().unwrap_or_else(PoisonError::into_inner) {
            updates.extend(part);
        }
        updates.sort_unstable_by_key(|u| u.seq);
        updates
    } else {
        let mut candidates: Vec<(ColliderHandle, bool)> =
            Vec::with_capacity((if want_moving { prev.moving.len() } else { 0 }) + added_list.len());
        if want_moving {
            candidates.extend(prev.moving.iter().map(|&h| (h, false)));
        }
        if !added_list.is_empty() {
            let mut added = added_list;
            added.sort_unstable_by_key(|&h| ckey(h));
            added.dedup();
            candidates.extend(added.into_iter().map(|h| (h, true)));
        }
        const CHUNK: usize = 32;
        let next = AtomicUsize::new(0);
        let collected: Mutex<Vec<Vec<ColliderUpdate>>> = Mutex::new(Vec::with_capacity(workers));
        ComputeExecutor.run_workers(workers, &|_| {
            let mut local = Vec::new();
            loop {
                let start = next.fetch_add(CHUNK, Ordering::Relaxed);
                if start >= candidates.len() {
                    break;
                }
                let end = (start + CHUNK).min(candidates.len());
                for (offset, &(handle, is_new)) in candidates[start..end].iter().enumerate() {
                    let Some(co) = store.collider(handle) else {
                        continue;
                    };
                    if !co.enabled {
                        continue;
                    }
                    let world_pose_vq = collider_world_pose_own(physics, state, co);
                    let world_pose = to_rapier_pose(world_pose_vq.0, world_pose_vq.1);
                    if !is_new {
                        let Some(entry) = prev.entry_of(handle) else {
                            continue;
                        };
                        if entry.pose == world_pose {
                            continue;
                        }
                        let aabb = co.shape.compute_aabb(world_pose_vq);
                        local.push(ColliderUpdate {
                            seq: start + offset,
                            handle,
                            snap: ColliderSnapshot {
                                world_pose,
                                local_aabb: entry.local_aabb,
                                aabb,
                                category_bits: entry.category_bits,
                                groups: entry.groups,
                                entity: entry.entity,
                                flags: entry.flags,
                            },
                        });
                    } else {
                        let local_aabb = co.local_aabb_in_parent();
                        let flags = collider_flags(physics, state, co);
                        let category_bits = collider_category_bits(co);
                        let groups = co.collision_groups;
                        let entity = physics.entity_of_collider_raw(handle);
                        if prev.entry_of(handle).is_some_and(|e| {
                            e.pose == world_pose
                                && e.local_aabb == local_aabb
                                && e.flags == flags
                                && e.category_bits == category_bits
                                && e.groups == groups
                                && e.entity == entity
                        }) {
                            continue;
                        }
                        let aabb = co.shape.compute_aabb(world_pose_vq);
                        local.push(ColliderUpdate {
                            seq: start + offset,
                            handle,
                            snap: ColliderSnapshot {
                                world_pose,
                                local_aabb,
                                aabb,
                                category_bits,
                                groups,
                                entity,
                                flags,
                            },
                        });
                    }
                }
            }
            if !local.is_empty() {
                collected
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(local);
            }
        });
        let mut updates = Vec::new();
        for part in collected.into_inner().unwrap_or_else(PoisonError::into_inner) {
            updates.extend(part);
        }
        updates.sort_unstable_by_key(|u| u.seq);
        updates
    };
    // Release our snapshot before locking so `Arc::make_mut` mutates the sole instance in place.
    drop(prev);
    let mut index = state.lock_query_index();
    let still_dirty = state.query_index_is_dirty();
    let still_moving_dirty = state.query_index_moving_dirty();
    if !still_dirty && (!still_moving_dirty || (index.moving_layer_mask & mask_bits) == 0) {
        return;
    }
    if still_dirty {
        let peek = state.peek_query_index_delta();
        if peek.stepped && !peek.full_sync {
            state.set_query_index_moving_dirty(true);
        }
        let final_delta = state.take_query_index_delta();
        if final_delta.full_sync {
            if want_full {
                Arc::make_mut(&mut index).apply_full_updates(store, &updates);
            } else {
                Arc::make_mut(&mut index).sync_full(physics, state, store);
            }
            state.set_query_index_moving_dirty(false);
        } else {
            let applied_moving = want_moving;
            Arc::make_mut(&mut index).apply_incremental_updates(
                store,
                &final_delta.removed,
                &updates,
                applied_moving,
            );
            if applied_moving {
                state.set_query_index_moving_dirty(false);
            } else if state.query_index_moving_dirty() && (index.moving_layer_mask & mask_bits) != 0 {
                Arc::make_mut(&mut index).sync_moving_serial(physics, state, store);
                state.set_query_index_moving_dirty(false);
            }
        }
    } else if still_moving_dirty && (index.moving_layer_mask & mask_bits) != 0 {
        if want_moving {
            Arc::make_mut(&mut index).apply_moving_updates(&updates);
        } else {
            Arc::make_mut(&mut index).sync_moving_serial(physics, state, store);
        }
        state.set_query_index_moving_dirty(false);
    }
    state.set_query_index_moving_mask(index.moving_layer_mask);
}

impl<'a> SharedIndex<'a> {
    /// Synchronizes the index of `physics` for batches whose layer filter is `groups` and shares it.
    pub(crate) fn new_for_groups(physics: &'a PhysicsWorld, groups: InteractionGroups) -> Self {
        let roles = !physics.query_only.is_empty() || !physics.query_twins.is_empty();
        let mask_bits = query_mask_bits(groups, roles);
        let state = physics.backend.v2.read();
        sync_if_dirty_parallel_masked(physics, &state, &state.store, mask_bits);
        let shared = {
            let index = state.lock_query_index();
            Arc::clone(&index)
        };
        Self {
            physics,
            state,
            index: shared,
        }
    }

    /// The view the query functions read.
    pub(crate) fn view(&self) -> QueryView<'_> {
        QueryView {
            physics: self.physics,
            index: &self.index,
            store: &self.state.store,
        }
    }
}

impl QueryOps for SharedIndex<'_> {
    fn ray_closest(&self, scope: &QueryScope<'_>, origin: Vec3, dir: Vec3, max: f32) -> Option<RayHitRecord> {
        ray_closest(self.view(), scope, origin, dir, max)
    }

    fn ray_any(&self, scope: &QueryScope<'_>, origin: Vec3, dir: Vec3, max: f32) -> bool {
        ray_any(self.view(), scope, origin, dir, max)
    }

    fn ray_all(&self, scope: &QueryScope<'_>, origin: Vec3, dir: Vec3, max: f32) -> Vec<RayHitRecord> {
        ray_all(self.view(), scope, origin, dir, max)
    }

    fn shape_cast(
        &self,
        scope: &QueryScope<'_>,
        shape: &ColliderShape,
        pose: (Vec3, Quat),
        dir: Vec3,
        max: f32,
    ) -> ShapeQuery<Option<ShapeHitRecord>> {
        shape_cast(self.view(), scope, shape, pose, dir, max)
    }

    fn overlap_shape(
        &self,
        scope: &QueryScope<'_>,
        shape: &ColliderShape,
        pose: (Vec3, Quat),
    ) -> ShapeQuery<Vec<(ColliderId, Entity)>> {
        overlap_shape(self.view(), scope, shape, pose)
    }

    fn overlap_box(&self, scope: &QueryScope<'_>, min: Vec3, max: Vec3) -> Vec<(ColliderId, Entity)> {
        overlap_box(self.view(), scope, min, max)
    }

    fn closest_point(&self, scope: &QueryScope<'_>, point: Vec3, max: f32) -> Option<PointHitRecord> {
        closest_point(self.view(), scope, point, max)
    }
}

/// Finite traversal distance for `AabbTree::ray_cast` / `box_cast`: avoids `0.0 * inf = NaN` when
/// the caller passes `max_distance = f32::INFINITY` while still passing exact `max_distance` to
/// per-shape tests.
pub(super) fn finite_tree_distance(index: &CoreQueryIndex, origin: CoreVec3, max_distance: f32) -> f32 {
    if max_distance.is_finite() {
        return max_distance;
    }
    let root = index.root_aabb();
    let diag = (root.upper - root.lower).length();
    let to_lo = (root.lower - origin).length();
    let to_hi = (root.upper - origin).length();
    let reach = diag + to_lo.max(to_hi) + 1.0;
    if reach.is_finite() && reach > 0.0 {
        reach
    } else {
        1.0e18
    }
}

/// Tests whether `handle` passes `scope` (layer mask, sensor exclusion, query-only/complex twin
/// rules, entity predicate) and returns its reported owner `(owner_handle, entity)`.
pub(super) fn filter_candidate(
    physics: &PhysicsWorld,
    store: &OwnStore,
    scope: &QueryScope<'_>,
    handle: ColliderHandle,
    co: &OwnColliderRecord,
    groups: InteractionGroups,
    roles: bool,
) -> Option<(ColliderHandle, Entity)> {
    let owner = if roles {
        physics.query_role_test_own(store, handle, co, groups, scope.complex, scope.exclude_sensors)?
    } else {
        if scope.exclude_sensors && co.sensor {
            return None;
        }
        if !co.collision_groups.test(groups) {
            return None;
        }
        handle
    };
    let entity = physics.entity_of_collider_raw(owner)?;
    (scope.allow)(entity).then_some((owner, entity))
}

/// Fast candidate filter when no query-only or complex-twin roles are present: reads cached
/// `groups`, `is_sensor`, and `entity` directly from `IndexedCollider` without hashing
/// `physics.collider_entities`.
#[inline]
fn filter_entry_fast(
    entry: &IndexedCollider,
    scope: &QueryScope<'_>,
    groups: InteractionGroups,
) -> Option<Entity> {
    if scope.exclude_sensors && entry.is_sensor() {
        return None;
    }
    if !entry.groups.test(groups) {
        return None;
    }
    let entity = entry.entity?;
    (scope.allow)(entity).then_some(entity)
}

#[inline]
fn filter_static_hf_fast(
    hf: &StaticHeightField,
    scope: &QueryScope<'_>,
    groups: InteractionGroups,
) -> Option<Entity> {
    if scope.exclude_sensors && hf.is_sensor {
        return None;
    }
    if !hf.groups.test(groups) {
        return None;
    }
    let entity = hf.entity?;
    (scope.allow)(entity).then_some(entity)
}

pub(super) fn scope_groups(scope: &QueryScope<'_>) -> InteractionGroups {
    match scope.layers {
        Some(layers) => layers.rapier_query_groups(scope.from_layer, scope.layer_mask),
        None => InteractionGroups::all(),
    }
}

/// Core-backed `QueryOps::ray_closest`.
pub(crate) fn ray_closest(
    view: QueryView<'_>,
    scope: &QueryScope<'_>,
    origin: Vec3,
    dir: Vec3,
    max_distance: f32,
) -> Option<RayHitRecord> {
    let QueryView {
        physics,
        index,
        store,
    } = view;
    let ray = Ray::new(to_rapier_vec3(origin), to_rapier_vec3(dir));
    let groups = scope_groups(scope);
    let roles = !physics.query_only.is_empty() || !physics.query_twins.is_empty();
    let mask_bits = query_mask_bits(groups, roles);
    let core_origin = core_vec(origin);
    let core_dir = core_vec(dir);

    let tree_dist = finite_tree_distance(index, core_origin, max_distance);
    let check_moving = (index.moving_layer_mask & mask_bits) != 0;

    let cast_pass = |solid: bool| -> Option<(ColliderHandle, ColliderHandle, Entity, f32, Vec3)> {
        let mut best: Option<(ColliderHandle, ColliderHandle, Entity, f32, Vec3)> = None;
        let mut cur_tree_dist = tree_dist;

        let mut visit_tree = |tree: &AabbTree| {
            let input = RayCastInput {
                origin: core_origin,
                translation: core_dir,
                max_fraction: cur_tree_dist,
            };
            tree.ray_cast(&input, mask_bits, false, |_, _, packed| {
                let handle = unpack_collider(packed);
                let Some(entry) = index.entry_of(handle) else {
                    return -1.0;
                };
                let (owner, entity, co) = if !roles {
                    let Some(entity) = filter_entry_fast(entry, scope, groups) else {
                        return -1.0;
                    };
                    let Some(co) = store.collider(handle) else {
                        return -1.0;
                    };
                    (handle, entity, co)
                } else {
                    let Some(co) = store.collider(handle) else {
                        return -1.0;
                    };
                    let Some((owner, entity)) =
                        filter_candidate(physics, store, scope, handle, co, groups, true)
                    else {
                        return -1.0;
                    };
                    (owner, entity, co)
                };
                let current_max = best.map_or(max_distance, |b| b.3);
                let Some(hit) =
                    co.shape
                        .shared_shape()
                        .cast_ray_and_get_normal(&entry.pose, &ray, current_max, solid)
                else {
                    return -1.0;
                };
                if !hit.time_of_impact.is_finite() {
                    return -1.0;
                }
                let better = best.is_none_or(|b| {
                    hit.time_of_impact
                        .total_cmp(&b.3)
                        .then_with(|| ckey(handle).cmp(&ckey(b.0)))
                        .is_lt()
                });
                if better {
                    best = Some((
                        handle,
                        owner,
                        entity,
                        hit.time_of_impact,
                        from_rapier_vec3(hit.normal),
                    ));
                    if hit.time_of_impact > 0.0 && hit.time_of_impact.is_finite() {
                        let next = hit.time_of_impact.next_up();
                        if next < cur_tree_dist {
                            cur_tree_dist = next;
                        }
                        next
                    } else {
                        -1.0
                    }
                } else {
                    -1.0
                }
            });
        };

        // Cast against static props and (when layers overlap) moving bodies first so prop hits
        // shrink `current_max` before walking the terrain heightfields.
        visit_tree(&index.static_tree);
        if check_moving {
            visit_tree(&index.moving_tree);
        }

        for hf in &index.static_heightfields {
            if !test_category_bits(hf.category_bits, mask_bits, false) {
                continue;
            }
            let (owner, entity, co) = if !roles {
                let Some(entity) = filter_static_hf_fast(hf, scope, groups) else {
                    continue;
                };
                let Some(co) = store.collider(hf.handle) else {
                    continue;
                };
                (hf.handle, entity, co)
            } else {
                let Some(co) = store.collider(hf.handle) else {
                    continue;
                };
                let Some((owner, entity)) =
                    filter_candidate(physics, store, scope, hf.handle, co, groups, true)
                else {
                    continue;
                };
                (owner, entity, co)
            };
            let current_max = best.map_or(max_distance, |b| b.3);
            let Some(field) = co.shape.shared_shape().as_heightfield() else {
                continue;
            };
            let Some(hit) = hf
                .accel
                .cast_ray_and_get_normal(field, &hf.pose, &ray, current_max, solid)
            else {
                continue;
            };
            if !hit.time_of_impact.is_finite() {
                continue;
            }
            let better = best.is_none_or(|b| {
                hit.time_of_impact
                    .total_cmp(&b.3)
                    .then_with(|| ckey(hf.handle).cmp(&ckey(b.0)))
                    .is_lt()
            });
            if better {
                best = Some((
                    hf.handle,
                    owner,
                    entity,
                    hit.time_of_impact,
                    from_rapier_vec3(hit.normal),
                ));
            }
        }
        best
    };

    let mut best = cast_pass(true);
    let mut exit = false;
    if let Some((handle, _, _, toi, _)) = best
        && toi <= INSIDE_START
        && let (Some(co), Some(pose)) = (store.collider(handle), index.pose_of(handle))
        && starts_inside_at(co.shape.shared_shape().as_ref(), &pose, origin)
    {
        best = cast_pass(false);
        if let Some((h2, _, _, _, _)) = best
            && let (Some(co2), Some(pose2)) = (store.collider(h2), index.pose_of(h2))
        {
            exit = starts_inside_at(co2.shape.shared_shape().as_ref(), &pose2, origin);
        }
    }

    // ADR-8715: vertical ray exactly on a heightfield cell line.
    for (handle, owner, entity, toi, normal) in heightfield_line_hits_core(
        physics,
        index,
        store,
        scope,
        groups,
        roles,
        mask_bits,
        &ray,
        max_distance,
    ) {
        let better = best.is_none_or(|b| toi < b.3);
        if better {
            best = Some((handle, owner, entity, toi, from_rapier_vec3(normal)));
            exit = false;
        }
    }

    let (_, owner, entity, toi, mut normal) = best?;
    if exit {
        normal = exit_normal(normal, dir);
    }
    Some(RayHitRecord {
        collider: ColliderId::from_rapier(owner),
        entity,
        toi,
        normal,
    })
}

/// Core-backed `QueryOps::ray_any`: stops immediately on the first hit with `toi > INSIDE_START`
/// (skipping remaining static props and terrain heightfields as well as normal transforms) and
/// falls back to [`ray_closest`] when a hit lies within `INSIDE_START` so exit-ray semantics stay
/// bit-identical (ADR-17294).
pub(crate) fn ray_any(
    view: QueryView<'_>,
    scope: &QueryScope<'_>,
    origin: Vec3,
    dir: Vec3,
    max_distance: f32,
) -> bool {
    let QueryView {
        physics,
        index,
        store,
    } = view;
    let ray = Ray::new(to_rapier_vec3(origin), to_rapier_vec3(dir));
    let groups = scope_groups(scope);
    let roles = !physics.query_only.is_empty() || !physics.query_twins.is_empty();
    let mask_bits = query_mask_bits(groups, roles);
    let core_origin = core_vec(origin);
    let core_dir = core_vec(dir);
    let tree_dist = finite_tree_distance(index, core_origin, max_distance);
    let input = RayCastInput {
        origin: core_origin,
        translation: core_dir,
        max_fraction: tree_dist,
    };

    let mut saw_near_start = false;
    let mut visit_tree = |tree: &AabbTree| -> bool {
        let mut hit_far = false;
        tree.ray_cast(&input, mask_bits, false, |_, _, packed| {
            let handle = unpack_collider(packed);
            let Some(entry) = index.entry_of(handle) else {
                return -1.0;
            };
            let co = if !roles {
                if filter_entry_fast(entry, scope, groups).is_none() {
                    return -1.0;
                }
                let Some(co) = store.collider(handle) else {
                    return -1.0;
                };
                co
            } else {
                let Some(co) = store.collider(handle) else {
                    return -1.0;
                };
                if filter_candidate(physics, store, scope, handle, co, groups, true).is_none() {
                    return -1.0;
                }
                co
            };
            let Some(toi) = co
                .shape
                .shared_shape()
                .cast_ray(&entry.pose, &ray, max_distance, true)
            else {
                return -1.0;
            };
            if !toi.is_finite() {
                return -1.0;
            }
            if toi > INSIDE_START {
                hit_far = true;
                0.0
            } else {
                saw_near_start = true;
                -1.0
            }
        });
        hit_far
    };

    if visit_tree(&index.static_tree) {
        return true;
    }
    if (index.moving_layer_mask & mask_bits) != 0 && visit_tree(&index.moving_tree) {
        return true;
    }

    for hf in &index.static_heightfields {
        if !test_category_bits(hf.category_bits, mask_bits, false) {
            continue;
        }
        let co = if !roles {
            if filter_static_hf_fast(hf, scope, groups).is_none() {
                continue;
            }
            let Some(co) = store.collider(hf.handle) else {
                continue;
            };
            co
        } else {
            let Some(co) = store.collider(hf.handle) else {
                continue;
            };
            if filter_candidate(physics, store, scope, hf.handle, co, groups, true).is_none() {
                continue;
            }
            co
        };
        let Some(field) = co.shape.shared_shape().as_heightfield() else {
            continue;
        };
        let Some(toi) = hf.accel.cast_ray_toi(field, &hf.pose, &ray, max_distance, true) else {
            continue;
        };
        if !toi.is_finite() {
            continue;
        }
        if toi > INSIDE_START {
            return true;
        }
        saw_near_start = true;
    }

    if saw_near_start {
        return ray_closest(view, scope, origin, dir, max_distance).is_some();
    }

    if ray.dir.x == 0.0 && ray.dir.z == 0.0 && ray.dir.y != 0.0 {
        return !heightfield_line_hits_core(
            physics,
            index,
            store,
            scope,
            groups,
            roles,
            mask_bits,
            &ray,
            max_distance,
        )
        .is_empty();
    }

    false
}

/// Core-backed `QueryOps::ray_all`.
pub(crate) fn ray_all(
    view: QueryView<'_>,
    scope: &QueryScope<'_>,
    origin: Vec3,
    dir: Vec3,
    max_distance: f32,
) -> Vec<RayHitRecord> {
    let QueryView {
        physics,
        index,
        store,
    } = view;
    let ray = Ray::new(to_rapier_vec3(origin), to_rapier_vec3(dir));
    let groups = scope_groups(scope);
    let roles = !physics.query_only.is_empty() || !physics.query_twins.is_empty();
    let mask_bits = query_mask_bits(groups, roles);
    let core_origin = core_vec(origin);
    let core_dir = core_vec(dir);

    let tree_dist = finite_tree_distance(index, core_origin, max_distance);
    let input = RayCastInput {
        origin: core_origin,
        translation: core_dir,
        max_fraction: tree_dist,
    };
    let mut out = Vec::new();
    let mut visit_tree = |tree: &AabbTree| {
        tree.ray_cast(&input, mask_bits, false, |_, _, packed| {
            let handle = unpack_collider(packed);
            let Some(co) = store.collider(handle) else {
                return -1.0;
            };
            let Some((owner, entity)) = filter_candidate(physics, store, scope, handle, co, groups, roles)
            else {
                return -1.0;
            };
            let Some(pose) = index.pose_of(handle) else {
                return -1.0;
            };
            let Some(hit) = co
                .shape
                .shared_shape()
                .cast_ray_and_get_normal(&pose, &ray, max_distance, true)
            else {
                return -1.0;
            };
            let (toi, normal) = if hit.time_of_impact <= INSIDE_START
                && starts_inside_at(co.shape.shared_shape().as_ref(), &pose, origin)
            {
                let Some(exit) =
                    co.shape
                        .shared_shape()
                        .cast_ray_and_get_normal(&pose, &ray, max_distance, false)
                else {
                    return -1.0;
                };
                (
                    exit.time_of_impact,
                    exit_normal(from_rapier_vec3(exit.normal), dir),
                )
            } else {
                (hit.time_of_impact, from_rapier_vec3(hit.normal))
            };
            let point = origin + dir * toi;
            if toi.is_finite() && normal.is_finite() && point.is_finite() {
                out.push(RayHitRecord {
                    collider: ColliderId::from_rapier(owner),
                    entity,
                    toi,
                    normal,
                });
            }
            -1.0
        });
    };
    visit_tree(&index.static_tree);
    if (index.moving_layer_mask & mask_bits) != 0 {
        visit_tree(&index.moving_tree);
    }
    for hf in &index.static_heightfields {
        if !test_category_bits(hf.category_bits, mask_bits, false) {
            continue;
        }
        let Some(co) = store.collider(hf.handle) else {
            continue;
        };
        let Some((owner, entity)) = filter_candidate(physics, store, scope, hf.handle, co, groups, roles)
        else {
            continue;
        };
        let Some(field) = co.shape.shared_shape().as_heightfield() else {
            continue;
        };
        let Some(hit) = hf
            .accel
            .cast_ray_and_get_normal(field, &hf.pose, &ray, max_distance, true)
        else {
            continue;
        };
        let (toi, normal) = if hit.time_of_impact <= INSIDE_START
            && starts_inside_at(co.shape.shared_shape().as_ref(), &hf.pose, origin)
        {
            let Some(exit) = hf
                .accel
                .cast_ray_and_get_normal(field, &hf.pose, &ray, max_distance, false)
            else {
                continue;
            };
            (
                exit.time_of_impact,
                exit_normal(from_rapier_vec3(exit.normal), dir),
            )
        } else {
            (hit.time_of_impact, from_rapier_vec3(hit.normal))
        };
        let point = origin + dir * toi;
        if toi.is_finite() && normal.is_finite() && point.is_finite() {
            out.push(RayHitRecord {
                collider: ColliderId::from_rapier(owner),
                entity,
                toi,
                normal,
            });
        }
    }
    for (_, owner, entity, toi, normal) in heightfield_line_hits_core(
        physics,
        index,
        store,
        scope,
        groups,
        roles,
        mask_bits,
        &ray,
        max_distance,
    ) {
        let normal = from_rapier_vec3(normal);
        let point = origin + dir * toi;
        if toi.is_finite() && normal.is_finite() && point.is_finite() {
            out.push(RayHitRecord {
                collider: ColliderId::from_rapier(owner),
                entity,
                toi,
                normal,
            });
        }
    }
    out
}

/// Vertical heightfield cell-line hits missed by parry's ray cast (ADR-8715), on [`CoreQueryIndex`].
#[allow(clippy::too_many_arguments)]
fn heightfield_line_hits_core(
    physics: &PhysicsWorld,
    index: &CoreQueryIndex,
    store: &OwnStore,
    scope: &QueryScope<'_>,
    groups: InteractionGroups,
    roles: bool,
    mask_bits: u64,
    ray: &Ray,
    max_toi: f32,
) -> Vec<(ColliderHandle, ColliderHandle, Entity, f32, Vector)> {
    let (o, d) = (ray.origin, ray.dir);
    if d.x != 0.0 || d.z != 0.0 || d.y == 0.0 {
        return Vec::new();
    }
    if index.static_heightfields.is_empty() && !index.moving_has_heightfield {
        return Vec::new();
    }
    let (lo, hi) = if d.y < 0.0 {
        (o.y - max_toi, o.y)
    } else {
        (o.y, o.y + max_toi)
    };
    let aabb = CoreAabb {
        lower: CoreVec3::new(o.x, lo, o.z),
        upper: CoreVec3::new(o.x, hi, o.z),
    };
    let mut out = Vec::new();
    for hf in &index.static_heightfields {
        if !test_category_bits(hf.category_bits, mask_bits, false) || !hf.aabb.overlaps(aabb) {
            continue;
        }
        let Some(co) = store.collider(hf.handle) else {
            continue;
        };
        let Some(field) = co.shape.shared_shape().as_heightfield() else {
            continue;
        };
        let Some((owner, entity)) = filter_candidate(physics, store, scope, hf.handle, co, groups, roles)
        else {
            continue;
        };
        if co
            .shape
            .shared_shape()
            .cast_ray(&hf.pose, ray, max_toi, true)
            .is_some()
        {
            continue;
        }
        if let Some((toi, normal)) = heightfield_vertical_hit(field, &hf.pose, ray, max_toi) {
            out.push((hf.handle, owner, entity, toi, normal));
        }
    }
    if index.moving_has_heightfield && (index.moving_layer_mask & mask_bits) != 0 {
        index.moving_tree.query(aabb, mask_bits, false, |_, packed| {
            let handle = unpack_collider(packed);
            let Some(co) = store.collider(handle) else {
                return true;
            };
            if !co.shape.is_heightfield() {
                return true;
            }
            let Some(field) = co.shape.shared_shape().as_heightfield() else {
                return true;
            };
            let Some((owner, entity)) = filter_candidate(physics, store, scope, handle, co, groups, roles)
            else {
                return true;
            };
            let Some(pose) = index.pose_of(handle) else {
                return true;
            };
            if co
                .shape
                .shared_shape()
                .cast_ray(&pose, ray, max_toi, true)
                .is_some()
            {
                return true;
            }
            if let Some((toi, normal)) = heightfield_vertical_hit(field, &pose, ray, max_toi) {
                out.push((handle, owner, entity, toi, normal));
            }
            true
        });
    }
    out
}

/// Core-backed `QueryOps::shape_cast`.
pub(crate) fn shape_cast(
    view: QueryView<'_>,
    scope: &QueryScope<'_>,
    shape: &ColliderShape,
    pose: (Vec3, Quat),
    dir: Vec3,
    max_distance: f32,
) -> ShapeQuery<Option<ShapeHitRecord>> {
    let QueryView {
        physics,
        index,
        store,
    } = view;
    let Some(shared) = shape_to_shared_shape(shape) else {
        return ShapeQuery::InvalidShape;
    };
    let axis_rot = shape_axis_rotation(shape);
    let rapier_pose = to_rapier_pose(pose.0, pose.1 * axis_rot);
    let velocity = to_rapier_vec3(dir);
    let options = ShapeCastOptions {
        max_time_of_impact: max_distance,
        target_distance: 0.0,
        stop_at_penetration: true,
        compute_impact_geometry_on_penetration: true,
    };
    let start_aabb = rapier_aabb_to_core(shared.compute_aabb(&rapier_pose));
    let groups = scope_groups(scope);
    let roles = !physics.query_only.is_empty() || !physics.query_twins.is_empty();
    let mask_bits = query_mask_bits(groups, roles);
    let core_dir = core_vec(dir);

    let tree_dist = finite_tree_distance(index, core_vec(pose.0), max_distance);
    let input = BoxCastInput {
        aabb: start_aabb,
        translation: core_dir,
        max_fraction: tree_dist,
    };
    let mut best: Option<(ColliderHandle, ShapeHitRecord)> = None;
    index.box_cast(&input, mask_bits, false, true, |_, handle| {
        let Some(co) = store.collider(handle) else {
            return -1.0;
        };
        let Some((_, entity)) = filter_candidate(physics, store, scope, handle, co, groups, roles) else {
            return -1.0;
        };
        let Some(world_pose) = index.pose_of(handle) else {
            return -1.0;
        };
        let mut local_opts = options;
        if let Some((_, b)) = best {
            local_opts.max_time_of_impact = b.toi;
        }
        let Ok(Some(hit)) = rapier3d::parry::query::cast_shapes(
            &world_pose,
            Vector::ZERO,
            co.shape.shared_shape().as_ref(),
            &rapier_pose,
            velocity,
            &*shared,
            local_opts,
        ) else {
            return -1.0;
        };
        if !hit.time_of_impact.is_finite() {
            return -1.0;
        }
        let better = best.is_none_or(|(bh, b)| {
            hit.time_of_impact
                .total_cmp(&b.toi)
                .then_with(|| ckey(handle).cmp(&ckey(bh)))
                .is_lt()
        });
        if better {
            let point = from_rapier_vec3(pose_point(&world_pose, hit.witness1));
            let normal = from_rapier_vec3(quat_rotate(world_pose.rotation, hit.normal1));
            best = Some((
                handle,
                ShapeHitRecord {
                    entity,
                    point,
                    normal,
                    toi: hit.time_of_impact,
                },
            ));
            if hit.time_of_impact > 0.0 && hit.time_of_impact.is_finite() {
                hit.time_of_impact.next_up()
            } else {
                -1.0
            }
        } else {
            -1.0
        }
    });
    ShapeQuery::Done(best.map(|(_, record)| record))
}

/// Core-backed `QueryOps::overlap_shape`.
pub(crate) fn overlap_shape(
    view: QueryView<'_>,
    scope: &QueryScope<'_>,
    shape: &ColliderShape,
    pose: (Vec3, Quat),
) -> ShapeQuery<Vec<(ColliderId, Entity)>> {
    let QueryView {
        physics,
        index,
        store,
    } = view;
    let Some(shared) = shape_to_shared_shape(shape) else {
        return ShapeQuery::InvalidShape;
    };
    let axis_rot = shape_axis_rotation(shape);
    let rapier_pose = to_rapier_pose(pose.0, pose.1 * axis_rot);
    let query_aabb = rapier_aabb_to_core(shared.compute_aabb(&rapier_pose));
    let groups = scope_groups(scope);
    let roles = !physics.query_only.is_empty() || !physics.query_twins.is_empty();
    let mask_bits = query_mask_bits(groups, roles);

    let mut out = Vec::new();
    index.query_aabb(query_aabb, mask_bits, false, true, |handle| {
        let Some(co) = store.collider(handle) else {
            return true;
        };
        let Some((owner, entity)) = filter_candidate(physics, store, scope, handle, co, groups, roles) else {
            return true;
        };
        let Some(world_pose) = index.pose_of(handle) else {
            return true;
        };
        if rapier3d::parry::query::intersection_test(
            &world_pose,
            co.shape.shared_shape().as_ref(),
            &rapier_pose,
            &*shared,
        )
        .is_ok_and(|i| i.intersecting)
        {
            out.push((ColliderId::from_rapier(owner), entity));
        }
        true
    });
    ShapeQuery::Done(out)
}

/// Core-backed `QueryOps::overlap_box`.
pub(crate) fn overlap_box(
    view: QueryView<'_>,
    scope: &QueryScope<'_>,
    min: Vec3,
    max: Vec3,
) -> Vec<(ColliderId, Entity)> {
    let QueryView {
        physics,
        index,
        store,
    } = view;
    let query_aabb = CoreAabb {
        lower: core_vec(min),
        upper: core_vec(max),
    };
    let groups = scope_groups(scope);
    let roles = !physics.query_only.is_empty() || !physics.query_twins.is_empty();
    let mask_bits = query_mask_bits(groups, roles);

    let mut out = Vec::new();
    index.query_aabb(query_aabb, mask_bits, false, true, |handle| {
        let Some(co) = store.collider(handle) else {
            return true;
        };
        let Some((owner, entity)) = filter_candidate(physics, store, scope, handle, co, groups, roles) else {
            return true;
        };
        if index.aabb_of(handle).is_some_and(|a| a.overlaps(query_aabb)) {
            out.push((ColliderId::from_rapier(owner), entity));
        }
        true
    });
    out
}

/// Core-backed `QueryOps::closest_point`.
pub(crate) fn closest_point(
    view: QueryView<'_>,
    scope: &QueryScope<'_>,
    point: Vec3,
    max_distance: f32,
) -> Option<PointHitRecord> {
    let QueryView {
        physics,
        index,
        store,
    } = view;
    let q = to_rapier_vec3(point);
    let core_point = core_vec(point);
    let max_sq = if max_distance.is_finite() {
        let sq = max_distance * max_distance;
        if sq.is_finite() {
            sq.next_up()
        } else {
            f32::INFINITY
        }
    } else {
        f32::INFINITY
    };
    let groups = scope_groups(scope);
    let roles = !physics.query_only.is_empty() || !physics.query_twins.is_empty();
    let mask_bits = query_mask_bits(groups, roles);

    let mut best: Option<(ColliderHandle, f32, PointHitRecord)> = None;
    index.query_closest(core_point, max_sq, mask_bits, false, true, |min_sq, handle| {
        let Some(co) = store.collider(handle) else {
            return min_sq;
        };
        let Some((_, entity)) = filter_candidate(physics, store, scope, handle, co, groups, roles) else {
            return min_sq;
        };
        let Some(world_pose) = index.pose_of(handle) else {
            return min_sq;
        };
        let projection = co.shape.shared_shape().project_point(&world_pose, q, true);
        let proj_pt = from_rapier_vec3(projection.point);
        let dist_sq = (point - proj_pt).length_squared();
        if !dist_sq.is_finite() || (max_distance.is_finite() && dist_sq > max_distance * max_distance) {
            return min_sq;
        }
        let better = best.is_none_or(|(bh, b_sq, _)| {
            dist_sq
                .total_cmp(&b_sq)
                .then_with(|| ckey(handle).cmp(&ckey(bh)))
                .is_lt()
        });
        if better {
            let (normal, distance) =
                surface_normal_and_distance_at(co.shape.shared_shape().as_ref(), &world_pose, point);
            if !distance.is_finite() {
                return min_sq;
            }
            best = Some((
                handle,
                dist_sq,
                PointHitRecord {
                    entity,
                    point: proj_pt,
                    is_inside: projection.is_inside,
                    normal,
                    distance,
                },
            ));
            if dist_sq > 0.0 { dist_sq.next_up() } else { min_sq }
        } else {
            min_sq
        }
    });
    best.map(|(_, _, record)| record)
}

/// The pair key when `sensor` (an enabled sensor) senses `other`, a candidate whose AABB overlaps
/// it in the index: the shared test behind both query directions of [`sensor_overlaps`].
fn sensed_pair(
    index: &CoreQueryIndex,
    prev_sensing: &BTreeSet<PairKey>,
    (sensor, co, sensor_pose, moves): (ColliderHandle, &OwnColliderRecord, &Pose, bool),
    other: ColliderHandle,
    other_co: &OwnColliderRecord,
) -> Option<PairKey> {
    if other == sensor || other_co.sensor || !other_co.enabled {
        return None;
    }
    if !other_co.collision_groups.test(co.collision_groups) {
        return None;
    }
    let sensor_parent = co.parent;
    if sensor_parent.is_some() && other_co.parent == sensor_parent {
        return None;
    }
    let other_entry = index.entry_of(other)?;
    if !(moves || other_entry.is_dynamic()) {
        return None;
    }
    let other_pose = other_entry.pose;
    let sensor_shape = co.shape.shared_shape();
    let other_shape = other_co.shape.shared_shape();
    if !rapier3d::parry::query::intersection_test(
        sensor_pose,
        sensor_shape.as_ref(),
        &other_pose,
        other_shape.as_ref(),
    )
    .is_ok_and(|i| i.intersecting)
    {
        return None;
    }
    let key = pair(sensor, other);
    if !prev_sensing.contains(&key)
        && rapier3d::parry::query::contact(
            sensor_pose,
            sensor_shape.as_ref(),
            &other_pose,
            other_shape.as_ref(),
            0.0,
        )
        .is_ok_and(|hit| hit.is_none_or(|contact| contact.dist > 0.0))
    {
        return None;
    }
    Some(key)
}

/// Computes active sensor overlaps for `emit_events` directly on [`CoreQueryIndex`] and
/// [`OwnStore`] without touching rapier's `broad_phase` or materializing `bodies`/`colliders`.
///
/// `sensors` is sorted by collider key ([`ckey`]) without repeats. A sensor that cannot move (on a
/// static body, or parentless) only senses solid colliders on dynamic bodies. When those are
/// fewer than such resting sensors (a field of dropped items around a few hundred units), each
/// of them queries the index once for the resting sensors its AABB overlaps, instead of each
/// resting sensor querying for them. AABB overlap is symmetric and every candidate pair runs the
/// same test, so the set is the same either way; it is a set, so query order does not matter.
pub(crate) fn sensor_overlaps(
    physics: &PhysicsWorld,
    state: &V2State,
    sensors: &[ColliderHandle],
    prev_sensing: &BTreeSet<PairKey>,
) -> BTreeSet<PairKey> {
    let mut sensing = BTreeSet::new();
    if sensors.is_empty() {
        return sensing;
    }
    let store = &state.store;
    debug_assert!(sensors.windows(2).all(|w| ckey(w[0]) < ckey(w[1])));
    sync_if_dirty_parallel_masked(physics, state, store, u64::MAX);
    let shared_index = {
        let index = state.lock_query_index();
        Arc::clone(&index)
    };
    let index: &CoreQueryIndex = &shared_index;
    let _span = tracing::trace_span!("phys_v2.sensor_overlaps").entered();
    let workers = physics.execution.resolved().workers;
    let mut resting = 0usize;
    let mut has_moving_sensors = false;
    for &s in sensors {
        if let Some(entry) = index.entry_of(s)
            && entry.is_sensor()
        {
            if entry.is_moving() {
                has_moving_sensors = true;
            } else {
                resting += 1;
            }
        }
    }
    let reverse = resting > 0 && {
        let movers = index
            .moving
            .iter()
            .filter(|&&h| index.entry_of(h).is_some_and(|e| e.is_dynamic_solid()))
            .take(resting)
            .count();
        movers < resting
    };
    let query_sensor = |sensor: ColliderHandle, out: &mut Vec<PairKey>| {
        let Some(entry) = index.entry_of(sensor) else {
            return;
        };
        if !entry.is_sensor() {
            return;
        }
        let moves = entry.is_moving();
        if reverse && !moves {
            return;
        }
        let Some(co) = store.collider(sensor) else {
            return;
        };
        let sensor_pose = entry.pose;
        let sensor_aabb = entry.aabb;
        index.query_aabb(sensor_aabb, u64::MAX, false, true, |other| {
            if let Some(other_co) = store.collider(other)
                && let Some(key) = sensed_pair(
                    index,
                    prev_sensing,
                    (sensor, co, &sensor_pose, moves),
                    other,
                    other_co,
                )
            {
                out.push(key);
            }
            true
        });
    };
    if !reverse || has_moving_sensors {
        if workers > 1 && !reverse && sensors.len() >= 64 {
            const CHUNK: usize = 16;
            let next = AtomicUsize::new(0);
            let collected: Mutex<Vec<Vec<PairKey>>> = Mutex::new(Vec::with_capacity(workers));
            ComputeExecutor.run_workers(workers, &|_| {
                let mut local = Vec::new();
                loop {
                    let start = next.fetch_add(CHUNK, Ordering::Relaxed);
                    if start >= sensors.len() {
                        break;
                    }
                    let end = (start + CHUNK).min(sensors.len());
                    for &sensor in &sensors[start..end] {
                        query_sensor(sensor, &mut local);
                    }
                }
                if !local.is_empty() {
                    collected
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .push(local);
                }
            });
            for batch in collected.into_inner().unwrap_or_else(PoisonError::into_inner) {
                sensing.extend(batch);
            }
        } else {
            let mut local = Vec::new();
            for &sensor in sensors {
                query_sensor(sensor, &mut local);
            }
            sensing.extend(local);
        }
    }
    if reverse {
        let query_mover = |other: ColliderHandle,
                           other_co: &OwnColliderRecord,
                           other_aabb: CoreAabb,
                           out: &mut Vec<PairKey>| {
            index.query_aabb(other_aabb, u64::MAX, false, false, |sensor| {
                let Some(se) = index.entry_of(sensor) else {
                    return true;
                };
                if !se.is_sensor() || se.is_moving() {
                    return true;
                }
                if sensors.binary_search_by_key(&ckey(sensor), |&s| ckey(s)).is_err() {
                    return true;
                }
                let Some(co) = store.collider(sensor) else {
                    return true;
                };
                let sensor_pose = se.pose;
                if let Some(key) = sensed_pair(
                    index,
                    prev_sensing,
                    (sensor, co, &sensor_pose, false),
                    other,
                    other_co,
                ) {
                    out.push(key);
                }
                true
            });
        };
        if workers > 1 {
            let movers: Vec<(ColliderHandle, &OwnColliderRecord, CoreAabb)> = index
                .moving
                .iter()
                .filter_map(|&h| {
                    let entry = index.entry_of(h)?;
                    if !entry.is_dynamic_solid() {
                        return None;
                    }
                    let co = store.collider(h)?;
                    Some((h, co, entry.aabb))
                })
                .collect();
            if movers.len() >= 32 {
                const CHUNK: usize = 16;
                let next = AtomicUsize::new(0);
                let collected: Mutex<Vec<Vec<PairKey>>> = Mutex::new(Vec::with_capacity(workers));
                ComputeExecutor.run_workers(workers, &|_| {
                    let mut local = Vec::new();
                    loop {
                        let start = next.fetch_add(CHUNK, Ordering::Relaxed);
                        if start >= movers.len() {
                            break;
                        }
                        let end = (start + CHUNK).min(movers.len());
                        for &(other, other_co, other_aabb) in &movers[start..end] {
                            query_mover(other, other_co, other_aabb, &mut local);
                        }
                    }
                    if !local.is_empty() {
                        collected
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .push(local);
                    }
                });
                for batch in collected.into_inner().unwrap_or_else(PoisonError::into_inner) {
                    sensing.extend(batch);
                }
            } else {
                let mut local = Vec::new();
                for (other, other_co, other_aabb) in movers {
                    query_mover(other, other_co, other_aabb, &mut local);
                }
                sensing.extend(local);
            }
        } else {
            let mut local = Vec::new();
            for &other in &index.moving {
                let Some(entry) = index.entry_of(other) else {
                    continue;
                };
                if !entry.is_dynamic_solid() {
                    continue;
                }
                let Some(other_co) = store.collider(other) else {
                    continue;
                };
                query_mover(other, other_co, entry.aabb, &mut local);
            }
            sensing.extend(local);
        }
    }
    sensing
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use rapier3d::geometry::ColliderBuilder;
    use rapier3d::parry::shape::HeightFieldCellStatus;
    use regia_app::{App, FixedTime, TimeUpdateStrategy};
    use regia_detsim::par::{ChunkSize, ChunkWorkers, OrderedPar};
    use regia_scene::Transform;

    use super::*;
    use crate::components::{Collider as RegiaCollider, ColliderShape, CollisionLayer, RigidBody};
    use crate::layers::PhysicsLayers;
    use crate::queries::{QueryFilter, WorldQueries};
    use crate::query_batch::{BatchOptions, OrderedRayBatch, RayQuery};

    fn unit(n: u32, salt: u32) -> f32 {
        let mixed = (n ^ salt.wrapping_mul(0x9E37_79B9)).wrapping_mul(0x85EB_CA6B);
        ((mixed ^ (mixed >> 13)).wrapping_mul(0xC2B2_AE35) >> 16) as f32 / 65_536.0
    }

    fn spread(n: u32, salt: u32, half: f32) -> f32 {
        (unit(n, salt) * 2.0 - 1.0) * half
    }

    #[test]
    fn static_layer_query_skips_moving_sync_until_moving_layer_queried() {
        let mut app = App::new();
        app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(
            1.0 / 60.0,
        )));
        let mut fixed = FixedTime::default();
        fixed.hz = 60.0;
        let mut collision_rows = [0u32; 32];
        let mut query_rows = [0u32; 32];
        collision_rows[1] = 0b110;
        collision_rows[2] = 0b110;
        query_rows[1] = 0b110;
        query_rows[2] = 0b110;
        app.insert_resource(fixed)
            .insert_resource(PhysicsLayers {
                names: vec!["default".into(), "unit".into(), "world".into()],
                collision_rows,
                query_rows,
            })
            .add_plugins(crate::PhysicsPlugin);

        let wall = app
            .world_mut()
            .spawn((
                Transform::from_translation(Vec3::new(0.0, 2.0, -8.0)),
                RigidBody::static_body(),
                RegiaCollider {
                    shape: ColliderShape::Box {
                        half_extents: Vec3::new(10.0, 4.0, 1.0),
                    },
                    layer: CollisionLayer::new(2),
                    ..RegiaCollider::default()
                },
            ))
            .id();
        for i in 0..24u32 {
            app.world_mut().spawn((
                Transform::from_translation(Vec3::new(i as f32 * 2.0, 12.0, 0.0)),
                RigidBody::dynamic(),
                RegiaCollider {
                    shape: ColliderShape::Box {
                        half_extents: Vec3::splat(0.5),
                    },
                    layer: CollisionLayer::new(1),
                    ..RegiaCollider::default()
                },
            ));
        }
        app.finish_plugins();
        app.update();

        let chunk = ChunkSize::new(8).expect("nonzero");
        let mut batch = OrderedRayBatch::new();
        let rays = [RayQuery::new(Vec3::new(0.0, 2.0, 5.0), Vec3::NEG_Z, 20.0)];
        let world_opts = BatchOptions::new()
            .from_layer(CollisionLayer::new(1))
            .layers(1 << 2);

        // First query triggers initial full_sync.
        {
            let queries = WorldQueries {
                world: app.world().resource::<PhysicsWorld>(),
                layers: Some(app.world().resource::<PhysicsLayers>()),
            };
            queries.raycast_batch_ordered(
                &rays,
                &world_opts,
                OrderedPar::new(chunk).with_workers(ChunkWorkers::Serial),
                &mut batch,
            );
            assert_eq!(batch.hits()[0].map(|h| h.entity), Some(wall));
        }
        let syncs_before = app
            .world()
            .resource::<PhysicsWorld>()
            .backend
            .v2
            .read()
            .lock_query_index()
            .moving_sync_count();

        // Ten physics steps with only static-layer queries: moving_tree must not refresh.
        for _ in 0..10 {
            app.update();
            let queries = WorldQueries {
                world: app.world().resource::<PhysicsWorld>(),
                layers: Some(app.world().resource::<PhysicsLayers>()),
            };
            queries.raycast_batch_ordered(
                &rays,
                &world_opts,
                OrderedPar::new(chunk).with_workers(ChunkWorkers::Serial),
                &mut batch,
            );
            assert_eq!(batch.hits()[0].map(|h| h.entity), Some(wall));
        }
        let syncs_after_static = app
            .world()
            .resource::<PhysicsWorld>()
            .backend
            .v2
            .read()
            .lock_query_index()
            .moving_sync_count();
        assert_eq!(
            syncs_after_static, syncs_before,
            "static-layer queries must skip moving_tree refreshes after steps"
        );

        // First moving-layer query refreshes moving_tree exactly once; a second does not.
        {
            let queries = WorldQueries {
                world: app.world().resource::<PhysicsWorld>(),
                layers: Some(app.world().resource::<PhysicsLayers>()),
            };
            let hit = queries.raycast(
                Vec3::new(0.0, 20.0, 0.0),
                Vec3::NEG_Y,
                30.0,
                QueryFilter::new().layers(1 << 1),
            );
            assert!(hit.is_some(), "moving body must be found after on-demand refresh");
        }
        let syncs_after_unit = app
            .world()
            .resource::<PhysicsWorld>()
            .backend
            .v2
            .read()
            .lock_query_index()
            .moving_sync_count();
        assert_eq!(syncs_after_unit, syncs_before + 1);

        {
            let queries = WorldQueries {
                world: app.world().resource::<PhysicsWorld>(),
                layers: Some(app.world().resource::<PhysicsLayers>()),
            };
            let _ = queries.raycast(
                Vec3::new(0.0, 20.0, 0.0),
                Vec3::NEG_Y,
                30.0,
                QueryFilter::new().layers(1 << 1),
            );
        }
        let syncs_after_second = app
            .world()
            .resource::<PhysicsWorld>()
            .backend
            .v2
            .read()
            .lock_query_index()
            .moving_sync_count();
        assert_eq!(syncs_after_second, syncs_after_unit);
    }

    #[test]
    fn heightfield_accel_matches_parry_on_removed_and_zigzag_cells() {
        let nrows = 25usize;
        let ncols = 25usize;
        let mut heights = vec![0.0f32; nrows * ncols];
        for i in 0..nrows {
            for j in 0..ncols {
                let idx = (i * ncols + j) as u32;
                heights[i * ncols + j] = spread(idx, 13, 3.0) + ((i as f32 * 0.4).sin() * 2.5);
            }
        }
        let mut field = HeightField::new(
            rapier3d::parry::utils::Array2::new(nrows, ncols, heights),
            Vector::new(100.0, 1.5, 100.0),
        );
        for i in 0..field.nrows() {
            for j in 0..field.ncols() {
                let mut status = HeightFieldCellStatus::empty();
                if (i + j) % 2 == 0 {
                    status |= HeightFieldCellStatus::ZIGZAG_SUBDIVISION;
                }
                if (i * 5 + j * 3) % 11 == 0 {
                    status |= HeightFieldCellStatus::LEFT_TRIANGLE_REMOVED;
                }
                if (i * 7 + j * 2) % 13 == 0 {
                    status |= HeightFieldCellStatus::RIGHT_TRIANGLE_REMOVED;
                }
                field.set_cell_status(i, j, status);
            }
        }
        let co = ColliderBuilder::new(rapier3d::geometry::SharedShape::new(field.clone())).build();
        let accel = HeightFieldAccel::build(&OwnColliderRecord::from_rapier_orphan(&co), &field);

        let mut hits = 0usize;
        let mut misses = 0usize;
        for k in 0..2000u32 {
            let origin = Vector::new(spread(k, 1, 70.0), -8.0 + unit(k, 2) * 20.0, spread(k, 3, 70.0));
            let dir_raw = Vector::new(spread(k, 4, 1.0), spread(k, 5, 1.2), spread(k, 6, 1.0));
            let len = dir_raw.length();
            if len < 1e-4 {
                continue;
            }
            let ray = Ray::new(origin, dir_raw / len);
            let max_toi = if k % 8 == 0 {
                f32::INFINITY
            } else {
                5.0 + unit(k, 7) * 160.0
            };
            let solid = k % 3 != 0;
            let expected = field.cast_local_ray_and_get_normal(&ray, max_toi, solid);
            let actual = accel.cast_local_ray_and_get_normal(&field, &ray, max_toi, solid);
            match (expected, actual) {
                (None, None) => misses += 1,
                (Some(e), Some(a)) => {
                    hits += 1;
                    assert_eq!(
                        e.time_of_impact.to_bits(),
                        a.time_of_impact.to_bits(),
                        "ray {k} toi"
                    );
                    assert_eq!(e.normal.x.to_bits(), a.normal.x.to_bits(), "ray {k} nx");
                    assert_eq!(e.normal.y.to_bits(), a.normal.y.to_bits(), "ray {k} ny");
                    assert_eq!(e.normal.z.to_bits(), a.normal.z.to_bits(), "ray {k} nz");
                    assert_eq!(e.feature, a.feature, "ray {k} feature");
                    assert_eq!(e.subshape, a.subshape, "ray {k} subshape");
                }
                (e, a) => panic!("ray {k} mismatch: expected={e:?} actual={a:?} ray={ray:?} max={max_toi}"),
            }
        }
        assert!(hits > 400, "expected >400 hits, got {hits}");
        assert!(misses > 100, "expected >100 misses, got {misses}");
    }
}
