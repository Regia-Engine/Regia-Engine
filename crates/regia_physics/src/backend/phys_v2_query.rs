// SPDX-License-Identifier: MPL-2.0
//! Core-backed spatial queries for `phys_v2` (ADR-15468).
//!
//! Ordinary `phys_v2` steps never maintain rapier's `BroadPhaseBvh` or refresh rapier collider
//! world poses. Instead, [`CoreQueryIndex`] owns a lazy [`regia_phys_core::aabb_tree::AabbTree`]
//! over live facade colliders whose world poses are derived directly from the authoritative core
//! body transforms (plus any pending facade/raw edits). It is synchronized only on demand when a
//! query or sensor overlap check actually runs after a step or topology/pose edit.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use rapier3d::geometry::{Collider, ColliderHandle, ColliderSet, InteractionGroups, Ray};
use rapier3d::math::{Pose, Vector};
use rapier3d::parry::query::ShapeCastOptions;
use regia_core::math::{Quat, Vec3};
use regia_ecs::prelude::Entity;
use regia_phys_core::TaskExecutor;
use regia_phys_core::aabb_tree::{AabbTree, BoxCastInput, RayCastInput};
use regia_phys_core::linalg::{Aabb as CoreAabb, Vec3 as CoreVec3};

use super::phys_v2::{PairKey, V2State, ckey, pair, pose_compose, pose_point};
use super::rapier::{
    INSIDE_START, exit_normal, heightfield_vertical_hit, starts_inside_at, surface_normal_and_distance_at,
};
use super::{ColliderId, PointHitRecord, QueryOps, QueryScope, RayHitRecord, ShapeHitRecord, ShapeQuery};
use crate::components::ColliderShape;
use crate::convert::{from_rapier_vec3, to_rapier_pose, to_rapier_vec3};
use crate::query_batch::ComputeExecutor;
use crate::step::{shape_axis_rotation, shape_to_shared_shape};
use crate::world::PhysicsWorld;
use regia_core::math::det::quat_rotate;

const FLAG_MOVING: u8 = 1 << 0;
const FLAG_DYNAMIC: u8 = 1 << 1;
const FLAG_DYNAMIC_SOLID: u8 = 1 << 2;
const FLAG_SENSOR: u8 = 1 << 3;

/// One collider entry in [`CoreQueryIndex`].
#[derive(Clone, Copy)]
struct IndexedCollider {
    generation: u32,
    proxy_id: i32,
    pose: Pose,
    aabb: CoreAabb,
    /// Local shape AABB used to detect in-place `Collider::set_shape` edits without rescanning
    /// unchanged geometry.
    local_aabb: CoreAabb,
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
}

/// Computes the cached motion/sensor flags for an enabled collider.
fn collider_flags(physics: &PhysicsWorld, state: &V2State, co: &Collider) -> u8 {
    let mut flags = 0u8;
    let is_sensor = co.is_sensor();
    if is_sensor {
        flags |= FLAG_SENSOR;
    }
    if let Some(parent) = co.parent() {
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

/// Lazy core `AabbTree` spatial index over live facade colliders.
#[derive(Clone, Default)]
pub(crate) struct CoreQueryIndex {
    pub(super) tree: AabbTree,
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

/// One changed or newly added collider prepared by [`sync_if_dirty_parallel`].
struct ColliderUpdate {
    seq: usize,
    handle: ColliderHandle,
    world_pose: Pose,
    local_aabb: CoreAabb,
    aabb: CoreAabb,
    flags: u8,
}

impl CoreQueryIndex {
    /// Clears all cached proxies (e.g. after a rollback restore).
    pub(crate) fn clear(&mut self) {
        self.tree = AabbTree::new();
        self.entries.clear();
        self.moving.clear();
        self.stale_scratch.clear();
        self.geometry.clear();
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

    fn insert_entry(&mut self, handle: ColliderHandle, entry: IndexedCollider) {
        let (index, _) = ckey(handle);
        let idx = index as usize;
        if idx >= self.entries.len() {
            self.entries.resize(idx + 1, None);
        }
        if let Some(old) = self.entries[idx].replace(entry) {
            self.tree.destroy_proxy(old.proxy_id);
        }
    }

    fn remove_entry(&mut self, handle: ColliderHandle) -> Option<IndexedCollider> {
        let (index, generation) = ckey(handle);
        let slot = self.entries.get_mut(index as usize)?;
        if slot.is_some_and(|e| e.generation == generation) {
            let entry = slot.take()?;
            self.tree.destroy_proxy(entry.proxy_id);
            self.geometry.remove(handle);
            Some(entry)
        } else {
            None
        }
    }

    fn rebuild_moving(&mut self) {
        self.moving.clear();
        for (index, slot) in self.entries.iter().enumerate() {
            if let Some(entry) = slot
                && entry.is_moving()
            {
                self.moving
                    .push(ColliderHandle::from_raw_parts(index as u32, entry.generation));
            }
        }
    }

    fn remove_stale(&mut self, colliders: &ColliderSet) {
        self.stale_scratch.clear();
        for (index, slot) in self.entries.iter().enumerate() {
            if let Some(entry) = slot {
                let handle = ColliderHandle::from_raw_parts(index as u32, entry.generation);
                if !colliders.get(handle).is_some_and(Collider::is_enabled) {
                    self.stale_scratch.push(handle);
                }
            }
        }
        for handle in self.stale_scratch.drain(..) {
            let (index, _) = ckey(handle);
            if let Some(entry) = self.entries[index as usize].take() {
                self.tree.destroy_proxy(entry.proxy_id);
            }
            self.geometry.remove(handle);
        }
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
            let entries = &self.entries;
            self.moving.retain(|&h| {
                let (index, generation) = ckey(h);
                entries
                    .get(index as usize)
                    .and_then(Option::as_ref)
                    .is_some_and(|e| e.generation == generation && e.is_moving())
            });
        }
    }

    fn apply_full_updates(&mut self, colliders: &ColliderSet, updates: &[ColliderUpdate]) {
        self.remove_stale(colliders);
        for u in updates {
            if let Some(entry) = self.entry_mut(u.handle) {
                entry.pose = u.world_pose;
                entry.aabb = u.aabb;
                entry.local_aabb = u.local_aabb;
                entry.flags = u.flags;
                let proxy_id = entry.proxy_id;
                self.tree.move_proxy(proxy_id, u.aabb, false);
            } else {
                let proxy_id = self.tree.create_proxy(u.aabb, 1, pack_collider(u.handle), false);
                let (_, generation) = ckey(u.handle);
                self.insert_entry(
                    u.handle,
                    IndexedCollider {
                        generation,
                        proxy_id,
                        pose: u.world_pose,
                        aabb: u.aabb,
                        local_aabb: u.local_aabb,
                        flags: u.flags,
                    },
                );
            }
        }
        self.rebuild_moving();
    }

    fn apply_incremental_updates(&mut self, removed: &[ColliderHandle], updates: &[ColliderUpdate]) {
        self.remove_handles(removed);
        let mut moving_added = false;
        for u in updates {
            if let Some(entry) = self.entry_mut(u.handle) {
                let was_moving = entry.is_moving();
                entry.pose = u.world_pose;
                entry.aabb = u.aabb;
                entry.local_aabb = u.local_aabb;
                entry.flags = u.flags;
                let proxy_id = entry.proxy_id;
                if was_moving != entry.is_moving() {
                    moving_added = true;
                }
                self.tree.move_proxy(proxy_id, u.aabb, false);
            } else {
                let proxy_id = self.tree.create_proxy(u.aabb, 1, pack_collider(u.handle), false);
                let (_, generation) = ckey(u.handle);
                let entry = IndexedCollider {
                    generation,
                    proxy_id,
                    pose: u.world_pose,
                    aabb: u.aabb,
                    local_aabb: u.local_aabb,
                    flags: u.flags,
                };
                self.insert_entry(u.handle, entry);
                if entry.is_moving() {
                    moving_added = true;
                }
            }
        }
        if moving_added {
            self.rebuild_moving();
        }
    }

    /// Synchronizes the tree with every enabled collider's authoritative pose and AABB.
    fn sync_full(&mut self, physics: &PhysicsWorld, state: &V2State, colliders: &ColliderSet) {
        let _span = tracing::trace_span!("phys_v2.query_index").entered();
        #[cfg(test)]
        {
            self.full_syncs += 1;
        }
        self.remove_stale(colliders);
        for (handle, co) in colliders.iter() {
            if !co.is_enabled() {
                continue;
            }
            let world_pose = collider_world_pose(physics, state, co);
            let local_pose = co.position_wrt_parent().copied().unwrap_or(Pose::IDENTITY);
            let local_aabb = rapier_aabb_to_core(co.shape().compute_aabb(&local_pose));
            let flags = collider_flags(physics, state, co);
            if let Some(entry) = self.entry_mut(handle) {
                entry.flags = flags;
                if entry.pose == world_pose && entry.local_aabb == local_aabb {
                    continue;
                }
                let aabb = rapier_aabb_to_core(co.shape().compute_aabb(&world_pose));
                entry.pose = world_pose;
                entry.aabb = aabb;
                entry.local_aabb = local_aabb;
                let proxy_id = entry.proxy_id;
                self.tree.move_proxy(proxy_id, aabb, false);
            } else {
                let aabb = rapier_aabb_to_core(co.shape().compute_aabb(&world_pose));
                let proxy_id = self.tree.create_proxy(aabb, 1, pack_collider(handle), false);
                let (_, generation) = ckey(handle);
                self.insert_entry(
                    handle,
                    IndexedCollider {
                        generation,
                        proxy_id,
                        pose: world_pose,
                        aabb,
                        local_aabb,
                        flags,
                    },
                );
            }
        }
        self.rebuild_moving();
    }

    /// Applies an incremental facade/step delta without scanning unchanged static colliders.
    fn sync_incremental(
        &mut self,
        physics: &PhysicsWorld,
        state: &V2State,
        colliders: &ColliderSet,
        delta: &super::phys_v2::QueryIndexDelta,
    ) {
        let _span = tracing::trace_span!("phys_v2.query_index").entered();
        #[cfg(test)]
        {
            self.incremental_syncs += 1;
        }
        self.remove_handles(&delta.removed);
        let mut moving_changed = false;
        if delta.stepped {
            let moving = std::mem::take(&mut self.moving);
            for &handle in &moving {
                let Some(co) = colliders.get(handle) else {
                    continue;
                };
                if !co.is_enabled() {
                    continue;
                }
                let world_pose = collider_world_pose(physics, state, co);
                if let Some(entry) = self.entry_mut(handle) {
                    if entry.pose == world_pose {
                        continue;
                    }
                    let aabb = rapier_aabb_to_core(co.shape().compute_aabb(&world_pose));
                    entry.pose = world_pose;
                    entry.aabb = aabb;
                    let proxy_id = entry.proxy_id;
                    self.tree.move_proxy(proxy_id, aabb, false);
                    #[cfg(test)]
                    {
                        self.incremental_updated_colliders += 1;
                    }
                }
            }
            self.moving = moving;
        }
        if !delta.added.is_empty() {
            let mut added = delta.added.clone();
            added.sort_unstable_by_key(|&h| ckey(h));
            added.dedup();
            for handle in added {
                let Some(co) = colliders.get(handle) else {
                    continue;
                };
                if !co.is_enabled() {
                    continue;
                }
                let world_pose = collider_world_pose(physics, state, co);
                let local_pose = co.position_wrt_parent().copied().unwrap_or(Pose::IDENTITY);
                let local_aabb = rapier_aabb_to_core(co.shape().compute_aabb(&local_pose));
                let flags = collider_flags(physics, state, co);
                if let Some(entry) = self.entry_mut(handle) {
                    let was_moving = entry.is_moving();
                    entry.flags = flags;
                    if was_moving != entry.is_moving() {
                        moving_changed = true;
                    }
                    if entry.pose == world_pose && entry.local_aabb == local_aabb {
                        continue;
                    }
                    let aabb = rapier_aabb_to_core(co.shape().compute_aabb(&world_pose));
                    entry.pose = world_pose;
                    entry.aabb = aabb;
                    entry.local_aabb = local_aabb;
                    let proxy_id = entry.proxy_id;
                    self.tree.move_proxy(proxy_id, aabb, false);
                    #[cfg(test)]
                    {
                        self.incremental_updated_colliders += 1;
                    }
                } else {
                    let aabb = rapier_aabb_to_core(co.shape().compute_aabb(&world_pose));
                    let proxy_id = self.tree.create_proxy(aabb, 1, pack_collider(handle), false);
                    let (_, generation) = ckey(handle);
                    let entry = IndexedCollider {
                        generation,
                        proxy_id,
                        pose: world_pose,
                        aabb,
                        local_aabb,
                        flags,
                    };
                    self.insert_entry(handle, entry);
                    if entry.is_moving() {
                        moving_changed = true;
                    }
                }
            }
        }
        if moving_changed {
            self.rebuild_moving();
        }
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

/// Authoritative world pose of `co` from the core state (plus any pending facade/raw edit),
/// never materializing `PhysicsWorld::bodies` or `PhysicsWorld::colliders`.
pub(crate) fn collider_world_pose(physics: &PhysicsWorld, state: &V2State, co: &Collider) -> Pose {
    let Some(parent) = co.parent() else {
        return *co.position();
    };
    let local = co.position_wrt_parent().copied().unwrap_or(Pose::IDENTITY);
    if let Some(body_pose) = body_pose_for_query(physics, state, parent) {
        pose_compose(&body_pose, &local)
    } else {
        *co.position()
    }
}

/// Authoritative world pose of `handle` for queries and contact views.
pub(crate) fn body_pose_for_query(
    physics: &PhysicsWorld,
    state: &V2State,
    handle: rapier3d::dynamics::RigidBodyHandle,
) -> Option<Pose> {
    if physics.bodies.has_pending_change_for(handle)
        && let Some(pose) = physics.bodies.with_untracked(|store| {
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
    physics
        .bodies
        .with_untracked(|store| store.set.get(handle).map(|rb| *rb.position()))
}

/// What a query reads: the world, its synchronized index and its collider set. Every query function
/// below is a pure read of this view, so any number of threads may run queries over one view.
#[derive(Clone, Copy)]
pub(crate) struct QueryView<'a> {
    physics: &'a PhysicsWorld,
    index: &'a CoreQueryIndex,
    colliders: &'a ColliderSet,
}

/// Brings the index up to date when a step or an edit marked it dirty.
///
/// The index is shared by `Arc` so that a batch can keep reading it after the lock is released.
/// `Arc::make_mut` copies it only when such a reader is still alive, which needs a dirty mark during
/// the batch; otherwise the sync updates it in place.
fn sync_if_dirty(
    physics: &PhysicsWorld,
    state: &V2State,
    colliders: &ColliderSet,
    index: &mut Arc<CoreQueryIndex>,
) {
    if state.query_index_is_dirty() {
        let delta = state.take_query_index_delta();
        if delta.full_sync {
            Arc::make_mut(index).sync_full(physics, state, colliders);
        } else {
            Arc::make_mut(index).sync_incremental(physics, state, colliders, &delta);
        }
    }
}

/// Runs `f` over the synchronized [`CoreQueryIndex`] and the untracked [`ColliderSet`].
///
/// `f` runs with the index lock held: never enter a task pool from it. Batches use
/// [`SharedIndex`].
pub(crate) fn with_query_index<R>(physics: &PhysicsWorld, f: impl FnOnce(QueryView<'_>) -> R) -> R {
    let state = physics.backend.v2.read();
    physics.colliders.with_untracked(|colliders| {
        let mut index = state.lock_query_index();
        sync_if_dirty(physics, &state, colliders, &mut index);
        f(QueryView {
            physics,
            index: &index,
            colliders,
        })
    })
}

/// Runs `f` over the committed state, the synchronized [`CoreQueryIndex`] and the untracked
/// [`ColliderSet`], for sweeps that also read body motion. The index lock is held, as in
/// [`with_query_index`].
pub(super) fn with_query_index_state<R>(
    physics: &PhysicsWorld,
    f: impl FnOnce(&V2State, &CoreQueryIndex, &ColliderSet) -> R,
) -> R {
    let state = physics.backend.v2.read();
    physics.colliders.with_untracked(|colliders| {
        let mut index = state.lock_query_index();
        sync_if_dirty(physics, &state, colliders, &mut index);
        f(&state, &index, colliders)
    })
}

/// Runs `f` with the synchronized [`CoreQueryIndex`] (mutable, for its geometry cache) and
/// untracked [`ColliderSet`].
pub(super) fn with_query_index_mut<R>(
    physics: &PhysicsWorld,
    f: impl FnOnce(&mut CoreQueryIndex, &ColliderSet) -> R,
) -> R {
    let state = physics.backend.v2.read();
    physics.colliders.with_untracked(|colliders| {
        let mut index = state.lock_query_index();
        sync_if_dirty(physics, &state, colliders, &mut index);
        f(Arc::make_mut(&mut index), colliders)
    })
}

/// Runs `serial` with the synchronized [`CoreQueryIndex`] (mutable, for its geometry cache) and the
/// untracked [`ColliderSet`] under the index lock, then `parallel` over a shared handle to the same
/// index with every lock released, so `parallel` may enter a task pool (see [`SharedIndex`]).
pub(super) fn with_query_index_split<W, R>(
    physics: &PhysicsWorld,
    serial: impl FnOnce(&mut CoreQueryIndex, &ColliderSet) -> W,
    parallel: impl FnOnce(&CoreQueryIndex, W) -> R,
) -> R {
    let (index, work) = {
        let state = physics.backend.v2.read();
        physics.colliders.with_untracked(|colliders| {
            let mut index = state.lock_query_index();
            sync_if_dirty(physics, &state, colliders, &mut index);
            let work = serial(Arc::make_mut(&mut index), colliders);
            (Arc::clone(&index), work)
        })
    };
    parallel(&index, work)
}

/// The synchronized index held without any lock, for queries on many threads at once.
///
/// A thread that waits for a task pool may run unrelated pool tasks meanwhile. If one of those
/// queried this world while the waiting thread held the index lock, it would wait on itself. So a
/// batch synchronizes once, releases every lock, and only then starts its workers.
pub(crate) struct SharedIndex<'a> {
    physics: &'a PhysicsWorld,
    index: Arc<CoreQueryIndex>,
    colliders: &'a ColliderSet,
}

/// Brings the index up to date when a step or an edit marked it dirty, fanning out the read-only
/// pose and AABB pass across workers when `physics.execution` allows it.
///
/// No lock on the query index is held while workers run, and removals/updates apply to the tree
/// in deterministic index order so the resulting [`AabbTree`] matches the serial sync bit for bit.
fn sync_if_dirty_parallel(physics: &PhysicsWorld, state: &V2State, colliders: &ColliderSet) {
    if !state.query_index_is_dirty() {
        return;
    }
    let workers = physics.execution.resolved().workers;
    if workers <= 1 || colliders.len() < 128 {
        let mut index = state.lock_query_index();
        sync_if_dirty(physics, state, colliders, &mut index);
        return;
    }
    let (prev, delta) = {
        let mut index = state.lock_query_index();
        if !state.query_index_is_dirty() {
            return;
        }
        let delta = state.peek_query_index_delta();
        let work_estimate = if delta.full_sync {
            colliders.len()
        } else {
            (if delta.stepped { index.moving.len() } else { 0 }) + delta.added.len()
        };
        if work_estimate < 128 {
            let delta = state.take_query_index_delta();
            if delta.full_sync {
                Arc::make_mut(&mut index).sync_full(physics, state, colliders);
            } else {
                Arc::make_mut(&mut index).sync_incremental(physics, state, colliders, &delta);
            }
            return;
        }
        (Arc::clone(&index), delta)
    };
    let _span = tracing::trace_span!("phys_v2.query_index").entered();
    let updates = if delta.full_sync {
        let enabled: Vec<(ColliderHandle, &Collider)> =
            colliders.iter().filter(|(_, co)| co.is_enabled()).collect();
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
                    let world_pose = collider_world_pose(physics, state, co);
                    let local_pose = co.position_wrt_parent().copied().unwrap_or(Pose::IDENTITY);
                    let local_aabb = rapier_aabb_to_core(co.shape().compute_aabb(&local_pose));
                    let flags = collider_flags(physics, state, co);
                    if prev.entry_of(handle).is_some_and(|e| {
                        e.pose == world_pose && e.local_aabb == local_aabb && e.flags == flags
                    }) {
                        continue;
                    }
                    let aabb = rapier_aabb_to_core(co.shape().compute_aabb(&world_pose));
                    local.push(ColliderUpdate {
                        seq: start + offset,
                        handle,
                        world_pose,
                        local_aabb,
                        aabb,
                        flags,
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
        // Incremental parallel pass: moving colliders (when stepped) plus newly added colliders.
        // `(handle, is_new)`: newly added colliders compute their `local_aabb` and `flags`;
        // moving colliders only refresh `world_pose` and world `aabb` when moved.
        let mut candidates: Vec<(ColliderHandle, bool)> =
            Vec::with_capacity((if delta.stepped { prev.moving.len() } else { 0 }) + delta.added.len());
        if delta.stepped {
            candidates.extend(prev.moving.iter().map(|&h| (h, false)));
        }
        if !delta.added.is_empty() {
            let mut added = delta.added.clone();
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
                    let Some(co) = colliders.get(handle) else {
                        continue;
                    };
                    if !co.is_enabled() {
                        continue;
                    }
                    let world_pose = collider_world_pose(physics, state, co);
                    if !is_new {
                        let Some(entry) = prev.entry_of(handle) else {
                            continue;
                        };
                        if entry.pose == world_pose {
                            continue;
                        }
                        let aabb = rapier_aabb_to_core(co.shape().compute_aabb(&world_pose));
                        local.push(ColliderUpdate {
                            seq: start + offset,
                            handle,
                            world_pose,
                            local_aabb: entry.local_aabb,
                            aabb,
                            flags: entry.flags,
                        });
                    } else {
                        let local_pose = co.position_wrt_parent().copied().unwrap_or(Pose::IDENTITY);
                        let local_aabb = rapier_aabb_to_core(co.shape().compute_aabb(&local_pose));
                        let flags = collider_flags(physics, state, co);
                        if prev.entry_of(handle).is_some_and(|e| {
                            e.pose == world_pose && e.local_aabb == local_aabb && e.flags == flags
                        }) {
                            continue;
                        }
                        let aabb = rapier_aabb_to_core(co.shape().compute_aabb(&world_pose));
                        local.push(ColliderUpdate {
                            seq: start + offset,
                            handle,
                            world_pose,
                            local_aabb,
                            aabb,
                            flags,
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
    if !state.query_index_is_dirty() {
        return;
    }
    let final_delta = state.take_query_index_delta();
    if final_delta.full_sync {
        if delta.full_sync {
            Arc::make_mut(&mut index).apply_full_updates(colliders, &updates);
        } else {
            Arc::make_mut(&mut index).sync_full(physics, state, colliders);
        }
    } else {
        Arc::make_mut(&mut index).apply_incremental_updates(&final_delta.removed, &updates);
    }
}

impl<'a> SharedIndex<'a> {
    /// Synchronizes the index of `physics` and shares it.
    pub(crate) fn new(physics: &'a PhysicsWorld) -> Self {
        // The plain set reference is lock-free; `with_untracked` may hold a lock for its closure.
        let colliders: &ColliderSet = &physics.colliders;
        let state = physics.backend.v2.read();
        sync_if_dirty_parallel(physics, &state, colliders);
        let index = state.lock_query_index();
        Self {
            physics,
            index: Arc::clone(&index),
            colliders,
        }
    }

    /// The view the query functions read.
    pub(crate) fn view(&self) -> QueryView<'_> {
        QueryView {
            physics: self.physics,
            index: &self.index,
            colliders: self.colliders,
        }
    }
}

impl QueryOps for SharedIndex<'_> {
    fn ray_closest(&self, scope: &QueryScope<'_>, origin: Vec3, dir: Vec3, max: f32) -> Option<RayHitRecord> {
        ray_closest(self.view(), scope, origin, dir, max)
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
pub(super) fn finite_tree_distance(tree: &AabbTree, origin: CoreVec3, max_distance: f32) -> f32 {
    if max_distance.is_finite() {
        return max_distance;
    }
    let root = tree.root_aabb();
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
    colliders: &ColliderSet,
    scope: &QueryScope<'_>,
    handle: ColliderHandle,
    co: &Collider,
    groups: InteractionGroups,
    roles: bool,
) -> Option<(ColliderHandle, Entity)> {
    let owner = if roles {
        physics.query_role_test_in(
            colliders,
            handle,
            co,
            groups,
            scope.complex,
            scope.exclude_sensors,
        )?
    } else {
        if scope.exclude_sensors && co.is_sensor() {
            return None;
        }
        if !co.collision_groups().test(groups) {
            return None;
        }
        handle
    };
    let entity = physics.entity_of_collider(owner)?;
    (scope.allow)(entity).then_some((owner, entity))
}

pub(super) fn scope_groups(scope: &QueryScope<'_>) -> InteractionGroups {
    match scope.layers {
        Some(layers) => layers.query_groups(scope.from_layer, scope.layer_mask),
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
        colliders,
    } = view;
    let ray = Ray::new(to_rapier_vec3(origin), to_rapier_vec3(dir));
    let groups = scope_groups(scope);
    let roles = !physics.query_only.is_empty() || !physics.query_twins.is_empty();
    let core_origin = core_vec(origin);
    let core_dir = core_vec(dir);

    let tree_dist = finite_tree_distance(&index.tree, core_origin, max_distance);
    let cast_pass = |solid: bool| -> Option<(ColliderHandle, ColliderHandle, Entity, f32, Vec3)> {
        let mut best: Option<(ColliderHandle, ColliderHandle, Entity, f32, Vec3)> = None;
        let input = RayCastInput {
            origin: core_origin,
            translation: core_dir,
            max_fraction: tree_dist,
        };
        index.tree.ray_cast(&input, u64::MAX, false, |_, _, packed| {
            let handle = unpack_collider(packed);
            let Some(co) = colliders.get(handle) else {
                return -1.0;
            };
            let Some((owner, entity)) =
                filter_candidate(physics, colliders, scope, handle, co, groups, roles)
            else {
                return -1.0;
            };
            let Some(pose) = index.pose_of(handle) else {
                return -1.0;
            };
            let current_max = best.map_or(max_distance, |b| b.3);
            let Some(hit) = co
                .shape()
                .cast_ray_and_get_normal(&pose, &ray, current_max, solid)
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
                    hit.time_of_impact.next_up()
                } else {
                    -1.0
                }
            } else {
                -1.0
            }
        });
        best
    };

    let mut best = cast_pass(true);
    let mut exit = false;
    if let Some((handle, _, _, toi, _)) = best
        && toi <= INSIDE_START
        && let (Some(co), Some(pose)) = (colliders.get(handle), index.pose_of(handle))
        && starts_inside_at(co.shape(), &pose, origin)
    {
        best = cast_pass(false);
        if let Some((h2, _, _, _, _)) = best
            && let (Some(co2), Some(pose2)) = (colliders.get(h2), index.pose_of(h2))
        {
            exit = starts_inside_at(co2.shape(), &pose2, origin);
        }
    }

    // ADR-8715: vertical ray exactly on a heightfield cell line.
    for (handle, owner, entity, toi, normal) in heightfield_line_hits_core(
        physics,
        index,
        colliders,
        scope,
        groups,
        roles,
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
        colliders,
    } = view;
    let ray = Ray::new(to_rapier_vec3(origin), to_rapier_vec3(dir));
    let groups = scope_groups(scope);
    let roles = !physics.query_only.is_empty() || !physics.query_twins.is_empty();
    let core_origin = core_vec(origin);
    let core_dir = core_vec(dir);

    let tree_dist = finite_tree_distance(&index.tree, core_origin, max_distance);
    let input = RayCastInput {
        origin: core_origin,
        translation: core_dir,
        max_fraction: tree_dist,
    };
    let mut out = Vec::new();
    index.tree.ray_cast(&input, u64::MAX, false, |_, _, packed| {
        let handle = unpack_collider(packed);
        let Some(co) = colliders.get(handle) else {
            return -1.0;
        };
        let Some((owner, entity)) = filter_candidate(physics, colliders, scope, handle, co, groups, roles)
        else {
            return -1.0;
        };
        let Some(pose) = index.pose_of(handle) else {
            return -1.0;
        };
        let Some(hit) = co
            .shape()
            .cast_ray_and_get_normal(&pose, &ray, max_distance, true)
        else {
            return -1.0;
        };
        let (toi, normal) =
            if hit.time_of_impact <= INSIDE_START && starts_inside_at(co.shape(), &pose, origin) {
                let Some(exit) = co
                    .shape()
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
    for (_, owner, entity, toi, normal) in heightfield_line_hits_core(
        physics,
        index,
        colliders,
        scope,
        groups,
        roles,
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
    colliders: &ColliderSet,
    scope: &QueryScope<'_>,
    groups: InteractionGroups,
    roles: bool,
    ray: &Ray,
    max_toi: f32,
) -> Vec<(ColliderHandle, ColliderHandle, Entity, f32, Vector)> {
    let (o, d) = (ray.origin, ray.dir);
    if d.x != 0.0 || d.z != 0.0 || d.y == 0.0 {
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
    index.tree.query(aabb, u64::MAX, false, |_, packed| {
        let handle = unpack_collider(packed);
        let Some(co) = colliders.get(handle) else {
            return true;
        };
        let Some(field) = co.shape().as_heightfield() else {
            return true;
        };
        let Some((owner, entity)) = filter_candidate(physics, colliders, scope, handle, co, groups, roles)
        else {
            return true;
        };
        let Some(pose) = index.pose_of(handle) else {
            return true;
        };
        if co.shape().cast_ray(&pose, ray, max_toi, true).is_some() {
            return true;
        }
        if let Some((toi, normal)) = heightfield_vertical_hit(field, &pose, ray, max_toi) {
            out.push((handle, owner, entity, toi, normal));
        }
        true
    });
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
        colliders,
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
    let core_dir = core_vec(dir);

    let tree_dist = finite_tree_distance(&index.tree, core_vec(pose.0), max_distance);
    let input = BoxCastInput {
        aabb: start_aabb,
        translation: core_dir,
        max_fraction: tree_dist,
    };
    let mut best: Option<(ColliderHandle, ShapeHitRecord)> = None;
    index.tree.box_cast(&input, u64::MAX, false, |_, _, packed| {
        let handle = unpack_collider(packed);
        let Some(co) = colliders.get(handle) else {
            return -1.0;
        };
        let Some((_, entity)) = filter_candidate(physics, colliders, scope, handle, co, groups, roles) else {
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
            co.shape(),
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
        colliders,
    } = view;
    let Some(shared) = shape_to_shared_shape(shape) else {
        return ShapeQuery::InvalidShape;
    };
    let axis_rot = shape_axis_rotation(shape);
    let rapier_pose = to_rapier_pose(pose.0, pose.1 * axis_rot);
    let query_aabb = rapier_aabb_to_core(shared.compute_aabb(&rapier_pose));
    let groups = scope_groups(scope);
    let roles = !physics.query_only.is_empty() || !physics.query_twins.is_empty();

    let mut out = Vec::new();
    index.tree.query(query_aabb, u64::MAX, false, |_, packed| {
        let handle = unpack_collider(packed);
        let Some(co) = colliders.get(handle) else {
            return true;
        };
        let Some((owner, entity)) = filter_candidate(physics, colliders, scope, handle, co, groups, roles)
        else {
            return true;
        };
        let Some(world_pose) = index.pose_of(handle) else {
            return true;
        };
        if rapier3d::parry::query::intersection_test(&world_pose, co.shape(), &rapier_pose, &*shared)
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
        colliders,
    } = view;
    let query_aabb = CoreAabb {
        lower: core_vec(min),
        upper: core_vec(max),
    };
    let groups = scope_groups(scope);
    let roles = !physics.query_only.is_empty() || !physics.query_twins.is_empty();

    let mut out = Vec::new();
    index.tree.query(query_aabb, u64::MAX, false, |_, packed| {
        let handle = unpack_collider(packed);
        let Some(co) = colliders.get(handle) else {
            return true;
        };
        let Some((owner, entity)) = filter_candidate(physics, colliders, scope, handle, co, groups, roles)
        else {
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
        colliders,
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

    let mut best: Option<(ColliderHandle, f32, PointHitRecord)> = None;
    index
        .tree
        .query_closest(core_point, max_sq, u64::MAX, false, |min_sq, _, packed| {
            let handle = unpack_collider(packed);
            let Some(co) = colliders.get(handle) else {
                return min_sq;
            };
            let Some((_, entity)) = filter_candidate(physics, colliders, scope, handle, co, groups, roles)
            else {
                return min_sq;
            };
            let Some(world_pose) = index.pose_of(handle) else {
                return min_sq;
            };
            let projection = co.shape().project_point(&world_pose, q, true);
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
                let (normal, distance) = surface_normal_and_distance_at(co.shape(), &world_pose, point);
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
    (sensor, co, sensor_pose, moves): (ColliderHandle, &Collider, &Pose, bool),
    other: ColliderHandle,
    other_co: &Collider,
) -> Option<PairKey> {
    if other == sensor || other_co.is_sensor() || !other_co.is_enabled() {
        return None;
    }
    if !other_co.collision_groups().test(co.collision_groups()) {
        return None;
    }
    let sensor_parent = co.parent();
    if sensor_parent.is_some() && other_co.parent() == sensor_parent {
        return None;
    }
    let other_entry = index.entry_of(other)?;
    if !(moves || other_entry.is_dynamic()) {
        return None;
    }
    let other_pose = other_entry.pose;
    if !rapier3d::parry::query::intersection_test(sensor_pose, co.shape(), &other_pose, other_co.shape())
        .is_ok_and(|i| i.intersecting)
    {
        return None;
    }
    let key = pair(sensor, other);
    if !prev_sensing.contains(&key)
        && rapier3d::parry::query::contact(sensor_pose, co.shape(), &other_pose, other_co.shape(), 0.0)
            .is_ok_and(|hit| hit.is_none_or(|contact| contact.dist > 0.0))
    {
        return None;
    }
    Some(key)
}

/// Computes active sensor overlaps for `emit_events` directly on [`CoreQueryIndex`] without
/// touching rapier's `broad_phase` or materializing `bodies`/`colliders`.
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
    colliders: &ColliderSet,
    sensors: &[ColliderHandle],
    prev_sensing: &BTreeSet<PairKey>,
) -> BTreeSet<PairKey> {
    let mut sensing = BTreeSet::new();
    if sensors.is_empty() {
        return sensing;
    }
    debug_assert!(sensors.windows(2).all(|w| ckey(w[0]) < ckey(w[1])));
    sync_if_dirty_parallel(physics, state, colliders);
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
        let Some(co) = colliders.get(sensor) else {
            return;
        };
        let sensor_pose = entry.pose;
        let sensor_aabb = entry.aabb;
        index.tree.query(sensor_aabb, u64::MAX, false, |_, packed| {
            let other = unpack_collider(packed);
            if let Some(other_co) = colliders.get(other)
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
        let query_mover =
            |other: ColliderHandle, other_co: &Collider, other_aabb: CoreAabb, out: &mut Vec<PairKey>| {
                index.tree.query(other_aabb, u64::MAX, false, |_, packed| {
                    let sensor = unpack_collider(packed);
                    let Some(se) = index.entry_of(sensor) else {
                        return true;
                    };
                    if !se.is_sensor() || se.is_moving() {
                        return true;
                    }
                    if sensors.binary_search_by_key(&ckey(sensor), |&s| ckey(s)).is_err() {
                        return true;
                    }
                    let Some(co) = colliders.get(sensor) else {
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
            let movers: Vec<(ColliderHandle, &Collider, CoreAabb)> = index
                .moving
                .iter()
                .filter_map(|&h| {
                    let entry = index.entry_of(h)?;
                    if !entry.is_dynamic_solid() {
                        return None;
                    }
                    let co = colliders.get(h)?;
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
                let Some(other_co) = colliders.get(other) else {
                    continue;
                };
                query_mover(other, other_co, entry.aabb, &mut local);
            }
            sensing.extend(local);
        }
    }
    sensing
}
