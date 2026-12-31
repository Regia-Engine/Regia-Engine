// SPDX-License-Identifier: MPL-2.0
//! Change-tracking and lazy compatibility wrappers around rapier's sets (ADR-15225, ADR-15468,
//! ADR-15736).
//!
//! Under the legacy rapier backend, each wrapper delegates directly to the underlying rapier
//! container with no synchronization overhead.
//!
//! Under the `phys_v2` backend, `OwnStore` and `regia_phys_core::World` are the authoritative
//! handle, descriptor, and simulation stores. Ordinary steps, spawns, removals,
//! `len`/`is_empty`/`contains`, ECS syncs, spatial queries, stats, and digests never allocate or
//! materialize rapier's `RigidBodySet`, `ColliderSet`, `IslandManager`, or `BroadPhaseBvh`.
//! Compatibility rapier views are allocated and populated lazily only when a caller explicitly
//! invokes raw rapier access (`Deref`, `DerefMut`, `get`, `get_mut`, `query_pipeline`).

use std::ops::{Deref, DerefMut, Index, IndexMut};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use rapier3d::dynamics::{
    ImpulseJointSet, IslandManager, MultibodyJointSet, RigidBody, RigidBodyHandle, RigidBodySet, SoftBodySet,
};
use rapier3d::geometry::{BroadPhaseBvh, Collider, ColliderHandle, ColliderSet};

use crate::backend::V2Handle;
use crate::backend::phys_v2::Written;
use crate::backend::phys_v2_store::{
    OwnBodyRecord, OwnBodyType, OwnColliderRecord, replay_topo_into_bodies, replay_topo_into_colliders,
};

/// Below this many recorded indices the log is never compacted.
const COMPACT_MIN: usize = 1024;

/// The rapier body indices changed by raw mutable access since the last `phys_v2` step, or "all
/// of them".
///
/// Indices are appended as they are recorded (consecutive repeats skipped) and sorted and
/// de-duplicated when the step drains them. When many records arrive without a step in between
/// (a paused simulation edited every frame) the log compacts itself once it reaches twice its
/// last compacted length, so it stays bounded by about twice the number of distinct bodies.
#[derive(Debug, Default)]
pub(crate) struct ChangeLog {
    indices: Vec<u32>,
    compact_at: usize,
    all: bool,
}

impl ChangeLog {
    /// Whether any raw mutable access has occurred since the last drain.
    #[inline]
    pub(crate) fn has_pending(&self) -> bool {
        self.all || !self.indices.is_empty()
    }

    /// Whether `index` (or all bodies) has a pending raw mutable access.
    #[inline]
    pub(crate) fn contains(&self, index: u32) -> bool {
        self.all || self.indices.contains(&index)
    }

    /// Records that the body at rapier index `index` changed.
    #[inline]
    pub(crate) fn mark(&mut self, index: u32) {
        if !self.all && self.indices.last() != Some(&index) {
            if self.indices.capacity() == 0 {
                self.indices.reserve(COMPACT_MIN);
            }
            self.indices.push(index);
            if self.indices.len() >= self.compact_at.max(COMPACT_MIN) {
                self.indices.sort_unstable();
                self.indices.dedup();
                self.compact_at = self.indices.len() * 2;
            }
        }
    }

    /// Records that any body may have changed: the next step re-checks every body.
    #[inline]
    pub(crate) fn mark_all(&mut self) {
        {
            self.all = true;
            self.indices.clear();
        }
    }

    /// Clears all recorded change marks without draining them.
    pub(crate) fn clear(&mut self) {
        self.all = false;
        self.indices.clear();
        self.compact_at = 0;
    }

    /// Moves the recorded indices onto the end of `out` (unsorted, possibly repeated) and clears
    /// the log. Returns `true` when every body was marked; `out` is then left untouched.
    pub(crate) fn drain_into(&mut self, out: &mut Vec<u32>) -> bool {
        let all = std::mem::take(&mut self.all);
        if !all {
            out.extend_from_slice(&self.indices);
        }
        self.indices.clear();
        self.compact_at = 0;
        all
    }
}

// ---------------------------------------------------------------------------
// Bodies
// ---------------------------------------------------------------------------

/// Lazily allocated compatibility body storage and the last synchronized fingerprint per body slot.
#[derive(Default)]
pub(crate) struct CompatBodyStore {
    pub(crate) set: RigidBodySet,
    /// Lightweight shadow collider set used solely to keep `RigidBody::colliders()` and mass
    /// recomputation exact when replaying [`OwnStore`](crate::backend::phys_v2_store::OwnStore)
    /// topology into `set`.
    pub(crate) shadow_colliders: ColliderSet,
    /// Cursor into `OwnStore::topo_log` already applied to `set`.
    pub(crate) topo_cursor: usize,
    /// Last `OwnStore::meta_epoch` synchronized into `set`.
    pub(crate) meta_epoch: u64,
    /// Last `Written` snapshot synchronized to each slot `(generation, written)`, used to diff
    /// raw compatibility mutations and to drive the debug full-scan verifier.
    pub(crate) written: Vec<Option<(u32, Written)>>,
    /// Slots mutated directly on `self.set` (via `get_mut`, `index_mut`, `iter_mut`, `DerefMut`)
    /// that have not yet been absorbed back into [`OwnStore`](crate::backend::phys_v2_store::OwnStore).
    pub(crate) dirty: ChangeLog,
}

impl CompatBodyStore {
    /// Returns the last synchronized fingerprint for `handle`, when generations match.
    pub(crate) fn written_of(&self, handle: RigidBodyHandle) -> Option<Written> {
        let (index, generation) = handle.into_raw_parts();
        let (stored_gen, written) = (*self.written.get(index as usize)?)?;
        (stored_gen == generation).then_some(written)
    }

    /// Alias of [`Self::written_of`].
    #[inline]
    pub(crate) fn get_written(&self, handle: RigidBodyHandle) -> Option<Written> {
        self.written_of(handle)
    }

    /// Whether `rb`'s current fields differ from the last synchronized [`Written`] snapshot.
    #[inline]
    pub(crate) fn written_differs(&self, handle: RigidBodyHandle, rb: &RigidBody) -> bool {
        self.written_of(handle).is_none_or(|w| Written::of(rb) != w)
    }

    /// Records `written` as the synchronized fingerprint for `handle`.
    pub(crate) fn set_written(&mut self, handle: RigidBodyHandle, written: Written) {
        let (index, generation) = handle.into_raw_parts();
        let slot = index as usize;
        if slot >= self.written.len() {
            self.written.resize(slot + 1, None);
        }
        self.written[slot] = Some((generation, written));
    }

    /// Clears any fingerprint stored at `handle`'s slot when the generation matches.
    pub(crate) fn clear_written(&mut self, handle: RigidBodyHandle) {
        let (index, generation) = handle.into_raw_parts();
        if let Some(slot) = self.written.get_mut(index as usize)
            && slot.is_some_and(|(g, _)| g == generation)
        {
            *slot = None;
        }
    }
}

/// Rapier's [`RigidBodySet`] compatibility facade over the authoritative `phys_v2` own store
/// (ADR-15225, ADR-15468, ADR-15736).
///
/// Direct metadata queries (`len`, `is_empty`, `contains`) and handle mutations (`insert`,
/// `remove`) operate on the Regia-owned store in O(1) without allocating or materializing a
/// rapier `RigidBodySet`. Dereferencing (`&RigidBodySet`, `get`, `get_mut`, `iter`, `DerefMut`)
/// lazily allocates and synchronizes a compatibility view on demand.
pub struct TrackedBodySet {
    stale: Mutex<Option<CompatBodyStore>>,
    materialized: OnceLock<CompatBodyStore>,
    core: Option<V2Handle>,
    compat_allocated: AtomicBool,
    materializations: AtomicU64,
    raw_deref_mut: bool,
    changes: ChangeLog,
}

impl Default for TrackedBodySet {
    fn default() -> Self {
        Self::new()
    }
}

impl TrackedBodySet {
    /// An empty standalone set (without a `phys_v2` core store attached).
    pub fn new() -> Self {
        {
            let materialized = OnceLock::new();
            let _ = materialized.set(CompatBodyStore::default());
            Self {
                stale: Mutex::new(None),
                materialized,
                core: None,
                compat_allocated: AtomicBool::new(true),
                materializations: AtomicU64::new(0),
                raw_deref_mut: false,
                changes: ChangeLog::default(),
            }
        }
    }

    /// Creates a `phys_v2`-backed body set with no compatibility rapier storage allocated.
    pub(crate) fn new_with_core(core: V2Handle) -> Self {
        Self {
            stale: Mutex::new(None),
            materialized: OnceLock::new(),
            core: Some(core),
            compat_allocated: AtomicBool::new(false),
            materializations: AtomicU64::new(0),
            raw_deref_mut: false,
            changes: ChangeLog::default(),
        }
    }

    /// Number of live rigid bodies without materializing compatibility storage under `phys_v2`.
    #[inline]
    pub fn len(&self) -> usize {
        {
            if let Some(core) = &self.core
                && !self.raw_deref_mut
            {
                return core.read().store.bodies.len();
            }
            self.ensure_materialized().set.len()
        }
    }

    /// Whether there are no live rigid bodies, without materializing compatibility storage.
    #[inline]
    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Whether `handle` refers to a live rigid body, without materializing compatibility storage.
    #[inline]
    pub fn contains(&self, handle: RigidBodyHandle) -> bool {
        {
            if let Some(core) = &self.core
                && !self.raw_deref_mut
            {
                return core.read().store.bodies.contains(handle.into_raw_parts());
            }
            self.ensure_materialized().set.contains(handle)
        }
    }

    /// Marks the compatibility body view stale without copying or allocating.
    pub(crate) fn invalidate_compat(&mut self) {
        if let Some(store) = self.materialized.take() {
            *self.stale.get_mut().unwrap_or_else(|e| e.into_inner()) = Some(store);
        }
    }

    /// Whether a compatibility rapier `RigidBodySet` has ever been allocated for this set.
    #[cfg(test)]
    pub(crate) fn compat_allocated(&self) -> bool {
        self.compat_allocated.load(Ordering::Relaxed)
    }

    /// Number of times the compatibility body view has been materialized from core state.
    #[cfg(test)]
    pub(crate) fn compat_materializations(&self) -> u64 {
        self.materializations.load(Ordering::Relaxed)
    }

    /// Whether `DerefMut` was invoked since the last `phys_v2` absorb pass.
    #[inline]
    pub(crate) fn has_raw_deref_mut(&self) -> bool {
        self.raw_deref_mut
    }

    /// Clears and returns the `raw_deref_mut` flag when `phys_v2` absorbs raw mutations.
    #[inline]
    pub(crate) fn take_raw_deref_mut(&mut self) -> bool {
        std::mem::take(&mut self.raw_deref_mut)
    }

    fn ensure_materialized(&self) -> &CompatBodyStore {
        self.materialized.get_or_init(|| {
            let mut guard = self.stale.lock().unwrap_or_else(|e| e.into_inner());
            let mut store = guard.take().unwrap_or_default();
            self.compat_allocated.store(true, Ordering::Relaxed);
            if let Some(core) = &self.core {
                let state = core.read();
                crate::backend::phys_v2::materialize_bodies(&state, &mut store, &self.changes);
                self.materializations.fetch_add(1, Ordering::Relaxed);
            }
            store
        })
    }

    fn ensure_materialized_mut(&mut self) -> &mut CompatBodyStore {
        if self.materialized.get().is_none() {
            let mut store = self
                .stale
                .get_mut()
                .unwrap_or_else(|e| e.into_inner())
                .take()
                .unwrap_or_default();
            self.compat_allocated.store(true, Ordering::Relaxed);
            if let Some(core) = &self.core {
                let state = core.read();
                crate::backend::phys_v2::materialize_bodies(&state, &mut store, &self.changes);
                self.materializations.fetch_add(1, Ordering::Relaxed);
            }
            let _ = self.materialized.set(store);
        }
        self.materialized
            .get_mut()
            .expect("materialized body store initialized")
    }

    /// Records a raw compatibility mutation barrier in the core's ordered mutation stream.
    fn record_raw_barrier(&self, body: Option<u32>) {
        if let Some(core) = &self.core {
            core.write().record_raw_barrier(body);
        }
    }

    /// Reads an already-allocated compatibility store without triggering allocation or
    /// materialization. Returns `None` when compatibility storage has never been allocated.
    pub(crate) fn with_existing_compat<R>(&self, f: impl FnOnce(&CompatBodyStore) -> R) -> Option<R> {
        if let Some(store) = self.materialized.get() {
            return Some(f(store));
        }
        let guard = self.stale.lock().unwrap_or_else(|e| e.into_inner());
        guard.as_ref().map(f)
    }

    /// Mutably accesses an already-allocated compatibility store without triggering allocation or
    /// materialization. Returns `None` when compatibility storage has never been allocated.
    pub(crate) fn with_existing_compat_mut<R>(
        &mut self,
        f: impl FnOnce(&mut CompatBodyStore) -> R,
    ) -> Option<R> {
        if let Some(store) = self.materialized.get_mut() {
            return Some(f(store));
        }
        self.stale
            .get_mut()
            .unwrap_or_else(|e| e.into_inner())
            .as_mut()
            .map(f)
    }

    /// The compatibility store for replaying the topology log, allocated empty when it does not
    /// exist yet. Does not synchronize poses or metadata.
    pub(crate) fn compat_for_replay(&mut self) -> &mut CompatBodyStore {
        if self.materialized.get().is_some() {
            return self.materialized.get_mut().expect("just checked");
        }
        self.compat_allocated.store(true, Ordering::Relaxed);
        self.stale
            .get_mut()
            .unwrap_or_else(|e| e.into_inner())
            .get_or_insert_with(CompatBodyStore::default)
    }

    /// Reconciles any raw `DerefMut` topology/field mutations back into [`OwnStore`] before an
    /// own-store handle mutation runs.
    fn absorb_raw_deref_if_needed(&mut self) {
        if !self.raw_deref_mut {
            return;
        }
        self.raw_deref_mut = false;
        let Some(core) = self.core.clone() else {
            return;
        };
        let mut state = core.write();
        self.with_existing_compat_mut(|compat| {
            crate::backend::phys_v2::absorb_raw_bodies_into_own_store(&mut state.store, compat);
        });
    }

    /// [`RigidBodySet::get_mut`], materializing and recording the body as changed.
    #[inline]
    pub fn get_mut(&mut self, handle: RigidBodyHandle) -> Option<&mut RigidBody> {
        let index = handle.into_raw_parts().0;
        {
            // Materialize before marking `index` so this body receives committed core state while
            // any previously edited body already in `self.changes` keeps its pending raw edits.
            let has = self.ensure_materialized_mut().set.contains(handle);
            self.changes.mark(index);
            if has {
                self.record_raw_barrier(Some(index));
            }
            let store = self.ensure_materialized_mut();
            if has {
                store.dirty.mark(index);
            }
            store.set.get_mut(handle)
        }
    }

    /// [`RigidBodySet::get_unknown_gen_mut`], materializing and recording the body as changed.
    #[inline]
    #[cfg(test)]
    pub fn get_unknown_gen_mut(&mut self, index: u32) -> Option<(&mut RigidBody, RigidBodyHandle)> {
        {
            let _ = self.ensure_materialized_mut();
            self.changes.mark(index);
            self.record_raw_barrier(Some(index));
            let store = self.ensure_materialized_mut();
            store.dirty.mark(index);
            store.set.get_unknown_gen_mut(index)
        }
    }

    /// [`RigidBodySet::get_pair_mut`], materializing and recording both bodies as changed.
    #[cfg(test)]
    pub fn get_pair_mut(
        &mut self,
        handle1: RigidBodyHandle,
        handle2: RigidBodyHandle,
    ) -> (Option<&mut RigidBody>, Option<&mut RigidBody>) {
        let i1 = handle1.into_raw_parts().0;
        let i2 = handle2.into_raw_parts().0;
        {
            let _ = self.ensure_materialized_mut();
            self.changes.mark(i1);
            self.changes.mark(i2);
            self.record_raw_barrier(Some(i1));
            self.record_raw_barrier(Some(i2));
            let store = self.ensure_materialized_mut();
            store.dirty.mark(i1);
            store.dirty.mark(i2);
            store.set.get_pair_mut(handle1, handle2)
        }
    }

    /// [`RigidBodySet::iter_mut`]; every body is re-checked on the next `phys_v2` step.
    pub fn iter_mut(&mut self) -> impl Iterator<Item = (RigidBodyHandle, &mut RigidBody)> {
        {
            let _ = self.ensure_materialized_mut();
            self.changes.mark_all();
            self.record_raw_barrier(None);
            let store = self.ensure_materialized_mut();
            store.dirty.mark_all();
            store.set.iter_mut()
        }
    }

    /// [`RigidBodySet::insert`], storing directly in the Regia-owned store under `phys_v2`
    /// without allocating compatibility storage.
    pub fn insert(&mut self, rb: impl Into<RigidBody>) -> RigidBodyHandle {
        {
            let rb = rb.into();
            if let Some(core) = self.core.clone() {
                self.absorb_raw_deref_if_needed();
                let written = Written::of(&rb);
                let rec = OwnBodyRecord::from_rapier(&rb);
                let handle = {
                    let mut state = core.write();
                    let h = state.store.insert_body(rec);
                    let index = h.into_raw_parts().0;
                    state.record_raw_barrier(Some(index));
                    if self.materialized.get().is_none() && state.is_unstepped() {
                        let store = self
                            .stale
                            .get_mut()
                            .unwrap_or_else(|e| e.into_inner())
                            .take()
                            .unwrap_or_default();
                        self.compat_allocated.store(true, Ordering::Relaxed);
                        let _ = self.materialized.set(store);
                    }
                    if let Some(compat) = self.materialized.get_mut() {
                        replay_topo_into_bodies(
                            &state.store,
                            &mut compat.set,
                            &mut compat.shadow_colliders,
                            &mut compat.topo_cursor,
                        );
                        compat.set_written(h, written);
                    }
                    h
                };
                self.changes.mark(handle.into_raw_parts().0);
                return handle;
            }
            let written = Written::of(&rb);
            let store = self.ensure_materialized_mut();
            let handle = store.set.insert(rb);
            store.set_written(handle, written);
            self.changes.mark(handle.into_raw_parts().0);
            handle
        }
    }

    /// Facade-internal body insertion straight into [`OwnStore`] without constructing a rapier
    /// `RigidBody` or allocating compatibility storage.
    pub(crate) fn insert_for_facade(&mut self, rec: OwnBodyRecord) -> RigidBodyHandle {
        self.absorb_raw_deref_if_needed();
        let core = self.core.clone().expect("phys_v2 TrackedBodySet has core");
        let mut state = core.write();
        let h = state.store.insert_body(rec);
        if let Some(compat) = self.materialized.get_mut() {
            replay_topo_into_bodies(
                &state.store,
                &mut compat.set,
                &mut compat.shadow_colliders,
                &mut compat.topo_cursor,
            );
        }
        h
    }

    /// [`RigidBodySet::remove`], recording the removal (and, for a soft-body proxy whose removal
    /// dissolves a cluster of other bodies, every body).
    #[allow(clippy::too_many_arguments)] // ADR-15225: mirrors rapier's `RigidBodySet::remove`.
    pub fn remove(
        &mut self,
        handle: RigidBodyHandle,
        islands: &mut IslandManager,
        colliders: &mut TrackedColliderSet,
        impulse_joints: &mut ImpulseJointSet,
        multibody_joints: &mut MultibodyJointSet,
        soft_bodies: &mut SoftBodySet,
        remove_attached_colliders: bool,
    ) -> Option<RigidBody> {
        {
            if let Some(core) = self.core.clone() {
                self.absorb_raw_deref_if_needed();
                colliders.absorb_raw_deref_if_needed();
                let _ = (islands, soft_bodies);
                let (removed_rb, attached, is_soft) = {
                    let mut state = core.write();
                    let world_pose = state
                        .authoritative_body_pose(handle)
                        .map(|p| crate::convert::from_rapier_pose(&p));
                    let (mut rec, attached) =
                        state
                            .store
                            .remove_body(handle, remove_attached_colliders, world_pose)?;
                    if let Some((t, r)) = world_pose {
                        rec.translation = t;
                        rec.rotation = r;
                    }
                    let is_soft = rec.body_type == OwnBodyType::SoftFrame;
                    let index = handle.into_raw_parts().0;
                    if is_soft {
                        state.record_raw_barrier(None);
                    } else {
                        state.record_raw_barrier(Some(index));
                    }
                    state.mark_colliders_meta_dirty();
                    state.mark_query_index_dirty();
                    if let Some(compat) = self.materialized.get_mut() {
                        compat.clear_written(handle);
                        replay_topo_into_bodies(
                            &state.store,
                            &mut compat.set,
                            &mut compat.shadow_colliders,
                            &mut compat.topo_cursor,
                        );
                    }
                    if let Some(compat_c) = colliders.materialized.get_mut() {
                        replay_topo_into_colliders(
                            &state.store,
                            &mut compat_c.set,
                            &mut compat_c.shadow_bodies,
                            &mut compat_c.topo_cursor,
                        );
                    }
                    (rec.to_rapier(), attached, is_soft)
                };
                let _ = impulse_joints.remove_joints_attached_to_rigid_body(handle);
                multibody_joints.remove_joints_attached_to_rigid_body(handle);
                if is_soft {
                    self.changes.mark_all();
                } else {
                    self.changes.mark(handle.into_raw_parts().0);
                }
                if remove_attached_colliders {
                    if colliders.compat_allocated.load(Ordering::Relaxed) {
                        colliders
                            .removed_for_bp
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .extend(attached);
                    }
                } else {
                    for ch in attached {
                        colliders.orphan_changes.mark(ch.into_raw_parts().0);
                    }
                }
                return Some(removed_rb);
            }
            // Standalone (core: None) path.
            let index = handle.into_raw_parts().0;
            let is_soft = self
                .ensure_materialized_mut()
                .set
                .get(handle)
                .is_some_and(|rb| rb.soft_body().is_some());
            if is_soft {
                self.changes.mark_all();
            } else {
                self.changes.mark(index);
            }
            let store = self.ensure_materialized_mut();
            if !remove_attached_colliders && let Some(rb) = store.set.get(handle) {
                for &co in rb.colliders() {
                    colliders.orphan_changes.mark(co.into_raw_parts().0);
                }
            }
            store.clear_written(handle);
            let colliders_set = &mut colliders.ensure_materialized_mut().set;
            store.set.remove(
                handle,
                islands,
                colliders_set,
                impulse_joints,
                multibody_joints,
                soft_bodies,
                remove_attached_colliders,
            )
        }
    }

    /// Facade-internal body removal directly on `OwnStore` without constructing a rapier
    /// `RigidBody` or allocating compatibility storage.
    pub(crate) fn remove_for_facade(
        &mut self,
        handle: RigidBodyHandle,
        colliders: &mut TrackedColliderSet,
        impulse_joints: &mut ImpulseJointSet,
        multibody_joints: &mut MultibodyJointSet,
        remove_attached_colliders: bool,
    ) -> Vec<ColliderHandle> {
        self.absorb_raw_deref_if_needed();
        colliders.absorb_raw_deref_if_needed();
        let core = self.core.clone().expect("phys_v2 TrackedBodySet has core");
        let attached = {
            let mut state = core.write();
            let world_pose = state
                .authoritative_body_pose(handle)
                .map(|p| crate::convert::from_rapier_pose(&p));
            let Some((_, attached)) = state
                .store
                .remove_body(handle, remove_attached_colliders, world_pose)
            else {
                return Vec::new();
            };
            if let Some(compat) = self.materialized.get_mut() {
                compat.clear_written(handle);
                replay_topo_into_bodies(
                    &state.store,
                    &mut compat.set,
                    &mut compat.shadow_colliders,
                    &mut compat.topo_cursor,
                );
            }
            if let Some(compat_c) = colliders.materialized.get_mut() {
                replay_topo_into_colliders(
                    &state.store,
                    &mut compat_c.set,
                    &mut compat_c.shadow_bodies,
                    &mut compat_c.topo_cursor,
                );
            }
            attached
        };
        let _ = impulse_joints.remove_joints_attached_to_rigid_body(handle);
        multibody_joints.remove_joints_attached_to_rigid_body(handle);
        if remove_attached_colliders {
            if colliders.compat_allocated.load(Ordering::Relaxed) {
                colliders
                    .removed_for_bp
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .extend(attached.iter().copied());
            }
        } else {
            for &ch in &attached {
                colliders.orphan_changes.mark(ch.into_raw_parts().0);
            }
        }
        attached
    }

    /// Compatibility rapier set without recording a change: only for the debug planted-write
    /// backstop test.
    #[cfg(test)]
    #[inline]
    pub(crate) fn untracked_mut(&mut self) -> &mut RigidBodySet {
        &mut self.ensure_materialized_mut().set
    }

    /// The change log the next `phys_v2` step drains.
    #[inline]
    pub(crate) fn changes_mut(&mut self) -> &mut ChangeLog {
        &mut self.changes
    }

    /// Pending raw compatibility edits take precedence over the last committed core state.
    #[inline]
    pub(crate) fn has_pending_changes(&self) -> bool {
        self.changes.has_pending()
    }

    /// Whether `handle`'s slot (or all bodies) has a pending raw compatibility edit.
    #[inline]
    pub(crate) fn has_pending_change_for(&self, handle: RigidBodyHandle) -> bool {
        self.changes.contains(handle.into_raw_parts().0)
    }
}

impl Deref for TrackedBodySet {
    type Target = RigidBodySet;

    #[inline]
    fn deref(&self) -> &RigidBodySet {
        &self.ensure_materialized().set
    }
}

impl DerefMut for TrackedBodySet {
    /// Untargeted mutable access: every body is re-checked on the next `phys_v2` step.
    #[inline]
    fn deref_mut(&mut self) -> &mut RigidBodySet {
        {
            let _ = self.ensure_materialized_mut();
            self.changes.mark_all();
            self.raw_deref_mut = true;
            self.record_raw_barrier(None);
            let store = self.ensure_materialized_mut();
            store.dirty.mark_all();
            &mut store.set
        }
    }
}

impl Index<RigidBodyHandle> for TrackedBodySet {
    type Output = RigidBody;

    #[inline]
    fn index(&self, handle: RigidBodyHandle) -> &RigidBody {
        &(**self)[handle]
    }
}

impl IndexMut<RigidBodyHandle> for TrackedBodySet {
    #[inline]
    fn index_mut(&mut self, handle: RigidBodyHandle) -> &mut RigidBody {
        let index = handle.into_raw_parts().0;
        {
            let _ = self.ensure_materialized_mut();
            self.changes.mark(index);
            self.record_raw_barrier(Some(index));
            let store = self.ensure_materialized_mut();
            store.dirty.mark(index);
            &mut store.set[handle]
        }
    }
}

// ---------------------------------------------------------------------------
// Colliders
// ---------------------------------------------------------------------------

/// Lazily allocated compatibility collider storage and topology cursor.
#[derive(Default)]
pub(crate) struct CompatColliderStore {
    pub(crate) set: ColliderSet,
    /// Lightweight shadow body set used solely so `Collider::parent()` stays exact when replaying
    /// [`OwnStore`](crate::backend::phys_v2_store::OwnStore) topology into `set`.
    pub(crate) shadow_bodies: RigidBodySet,
    /// Cursor into `OwnStore::topo_log` already applied to `set`.
    pub(crate) topo_cursor: usize,
    /// Last `OwnStore::meta_epoch` synchronized into `set`.
    pub(crate) meta_epoch: u64,
    /// Parent body indices whose attached colliders were mutated directly on `self.set`.
    pub(crate) dirty_parented: ChangeLog,
    /// Parentless collider indices mutated directly on `self.set`.
    pub(crate) dirty_orphans: ChangeLog,
}

/// Most collider removals kept for the compatibility broad phase between two compatibility
/// queries. Past it the list is dropped and the next query rebuilds the tree from the live
/// colliders, so a world that never queries it again holds a fixed amount of memory.
const MAX_REMOVED_FOR_BP: usize = 4096;

/// Colliders removed since the compatibility broad phase last took them, at most
/// [`MAX_REMOVED_FOR_BP`].
#[derive(Default)]
struct RemovedForBroadPhase {
    handles: Vec<ColliderHandle>,
    /// More removals than the list holds happened; `handles` is empty from then on.
    overflowed: bool,
}

impl RemovedForBroadPhase {
    fn push(&mut self, handle: ColliderHandle) {
        if self.overflowed {
            return;
        }
        if self.handles.len() == MAX_REMOVED_FOR_BP {
            self.handles = Vec::new();
            self.overflowed = true;
            return;
        }
        self.handles.push(handle);
    }

    /// The removed handles, or `None` when some were dropped.
    fn into_handles(self) -> Option<Vec<ColliderHandle>> {
        (!self.overflowed).then_some(self.handles)
    }
}

impl Extend<ColliderHandle> for RemovedForBroadPhase {
    fn extend<T: IntoIterator<Item = ColliderHandle>>(&mut self, handles: T) {
        for handle in handles {
            self.push(handle);
        }
    }
}

/// Rapier's [`ColliderSet`] compatibility facade over the authoritative `phys_v2` own store
/// (ADR-15225, ADR-15468, ADR-15736).
///
/// Direct metadata queries (`len`, `is_empty`, `contains`) and handle mutations (`insert`,
/// `insert_with_parent`, `set_parent`, `remove`) operate on the Regia-owned store in O(1) without
/// allocating or materializing a rapier `ColliderSet`. Dereferencing (`&ColliderSet`, `get`,
/// `get_mut`, `iter`, `DerefMut`) lazily allocates and synchronizes a compatibility view on demand.
pub struct TrackedColliderSet {
    stale: Mutex<Option<CompatColliderStore>>,
    materialized: OnceLock<CompatColliderStore>,
    core: Option<V2Handle>,
    removed_for_bp: Mutex<RemovedForBroadPhase>,
    compat_allocated: AtomicBool,
    materializations: AtomicU64,
    raw_deref_mut: bool,
    changes: ChangeLog,
    orphan_changes: ChangeLog,
}

impl Default for TrackedColliderSet {
    fn default() -> Self {
        Self::new()
    }
}

impl TrackedColliderSet {
    /// An empty standalone set (without a `phys_v2` core store attached).
    pub fn new() -> Self {
        {
            let materialized = OnceLock::new();
            let _ = materialized.set(CompatColliderStore::default());
            Self {
                stale: Mutex::new(None),
                materialized,
                core: None,
                removed_for_bp: Mutex::new(RemovedForBroadPhase::default()),
                compat_allocated: AtomicBool::new(true),
                materializations: AtomicU64::new(0),
                raw_deref_mut: false,
                changes: ChangeLog::default(),
                orphan_changes: ChangeLog::default(),
            }
        }
    }

    /// Creates a `phys_v2`-backed collider set with no compatibility rapier storage allocated.
    pub(crate) fn new_with_core(core: V2Handle) -> Self {
        Self {
            stale: Mutex::new(None),
            materialized: OnceLock::new(),
            core: Some(core),
            removed_for_bp: Mutex::new(RemovedForBroadPhase::default()),
            compat_allocated: AtomicBool::new(false),
            materializations: AtomicU64::new(0),
            raw_deref_mut: false,
            changes: ChangeLog::default(),
            orphan_changes: ChangeLog::default(),
        }
    }

    /// Number of live colliders without materializing compatibility storage under `phys_v2`.
    #[inline]
    pub fn len(&self) -> usize {
        {
            if let Some(core) = &self.core
                && !self.raw_deref_mut
            {
                return core.read().store.colliders.len();
            }
            self.ensure_materialized().set.len()
        }
    }

    /// Whether there are no live colliders, without materializing compatibility storage.
    #[inline]
    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Whether `handle` refers to a live collider, without materializing compatibility storage.
    #[inline]
    pub fn contains(&self, handle: ColliderHandle) -> bool {
        {
            if let Some(core) = &self.core
                && !self.raw_deref_mut
            {
                return core.read().store.colliders.contains(handle.into_raw_parts());
            }
            self.ensure_materialized().set.contains(handle)
        }
    }

    /// Marks the compatibility collider view stale without copying or allocating.
    pub(crate) fn invalidate_compat(&mut self) {
        if let Some(store) = self.materialized.take() {
            *self.stale.get_mut().unwrap_or_else(|e| e.into_inner()) = Some(store);
        }
    }

    /// Whether a compatibility rapier `ColliderSet` has ever been allocated for this set.
    #[cfg(test)]
    pub(crate) fn compat_allocated(&self) -> bool {
        self.compat_allocated.load(Ordering::Relaxed)
    }

    /// Number of times the compatibility collider view has been materialized from core state.
    #[cfg(test)]
    pub(crate) fn compat_materializations(&self) -> u64 {
        self.materializations.load(Ordering::Relaxed)
    }

    /// Whether `DerefMut` was invoked since the last `phys_v2` absorb pass.
    #[inline]
    pub(crate) fn has_raw_deref_mut(&self) -> bool {
        self.raw_deref_mut
    }

    /// Clears and returns the `raw_deref_mut` flag when `phys_v2` absorbs raw mutations.
    #[inline]
    pub(crate) fn take_raw_deref_mut(&mut self) -> bool {
        std::mem::take(&mut self.raw_deref_mut)
    }

    /// Drains collider handles removed since the last compatibility broad-phase refresh. `None`
    /// when more than [`MAX_REMOVED_FOR_BP`] were removed: the old tree cannot be updated then.
    fn drain_removed_for_bp(&self) -> Option<Vec<ColliderHandle>> {
        let mut guard = self.removed_for_bp.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut *guard).into_handles()
    }

    fn ensure_materialized(&self) -> &CompatColliderStore {
        self.materialized.get_or_init(|| {
            let mut guard = self.stale.lock().unwrap_or_else(|e| e.into_inner());
            let mut store = guard.take().unwrap_or_default();
            self.compat_allocated.store(true, Ordering::Relaxed);
            if let Some(core) = &self.core {
                let state = core.read();
                let mut removed = self.removed_for_bp.lock().unwrap_or_else(|e| e.into_inner());
                crate::backend::phys_v2::materialize_colliders(&state, &mut store, &mut *removed);
                self.materializations.fetch_add(1, Ordering::Relaxed);
            }
            store
        })
    }

    fn ensure_materialized_mut(&mut self) -> &mut CompatColliderStore {
        if self.materialized.get().is_none() {
            let mut store = self
                .stale
                .get_mut()
                .unwrap_or_else(|e| e.into_inner())
                .take()
                .unwrap_or_default();
            self.compat_allocated.store(true, Ordering::Relaxed);
            if let Some(core) = &self.core {
                let state = core.read();
                let mut removed = self.removed_for_bp.lock().unwrap_or_else(|e| e.into_inner());
                crate::backend::phys_v2::materialize_colliders(&state, &mut store, &mut *removed);
                self.materializations.fetch_add(1, Ordering::Relaxed);
            }
            let _ = self.materialized.set(store);
        }
        self.materialized
            .get_mut()
            .expect("materialized collider store initialized")
    }

    /// Reads an already-allocated compatibility store without triggering allocation or
    /// materialization.
    pub(crate) fn with_existing_compat<R>(&self, f: impl FnOnce(&CompatColliderStore) -> R) -> Option<R> {
        if let Some(store) = self.materialized.get() {
            return Some(f(store));
        }
        let guard = self.stale.lock().unwrap_or_else(|e| e.into_inner());
        guard.as_ref().map(f)
    }

    /// Mutably accesses an already-allocated compatibility store without triggering allocation or
    /// materialization.
    pub(crate) fn with_existing_compat_mut<R>(
        &mut self,
        f: impl FnOnce(&mut CompatColliderStore) -> R,
    ) -> Option<R> {
        if let Some(store) = self.materialized.get_mut() {
            return Some(f(store));
        }
        self.stale
            .get_mut()
            .unwrap_or_else(|e| e.into_inner())
            .as_mut()
            .map(f)
    }

    /// The compatibility store for replaying the topology log, allocated empty when it does not
    /// exist yet. Does not synchronize poses or metadata.
    pub(crate) fn compat_for_replay(&mut self) -> &mut CompatColliderStore {
        if self.materialized.get().is_some() {
            return self.materialized.get_mut().expect("just checked");
        }
        self.compat_allocated.store(true, Ordering::Relaxed);
        self.stale
            .get_mut()
            .unwrap_or_else(|e| e.into_inner())
            .get_or_insert_with(CompatColliderStore::default)
    }

    fn absorb_raw_deref_if_needed(&mut self) {
        if !self.raw_deref_mut {
            return;
        }
        self.raw_deref_mut = false;
        let Some(core) = self.core.clone() else {
            return;
        };
        let mut state = core.write();
        self.with_existing_compat_mut(|compat| {
            crate::backend::phys_v2::absorb_raw_colliders_into_own_store(&mut state.store, compat);
        });
    }

    fn record_raw_barrier(&self, body: Option<u32>) {
        if let Some(core) = &self.core {
            let mut state = core.write();
            state.record_raw_barrier(body);
            state.mark_colliders_meta_dirty();
            state.mark_query_index_dirty();
        }
    }

    /// Pending raw compatibility edits on parented colliders.
    #[inline]
    pub(crate) fn has_pending_changes(&self) -> bool {
        self.changes.has_pending()
    }

    /// Pending raw compatibility edits on parentless colliders.
    #[inline]
    pub(crate) fn has_pending_orphan_changes(&self) -> bool {
        self.orphan_changes.has_pending()
    }

    /// Records the parent body of collider `handle`, or the collider itself when it has no parent.
    #[inline]
    fn mark_parent_of(&mut self, handle: ColliderHandle) {
        {
            let parent = if let Some(core) = &self.core
                && !self.raw_deref_mut
            {
                core.read()
                    .store
                    .collider(handle)
                    .map(|co| co.parent.map(|p| p.into_raw_parts().0))
            } else {
                self.ensure_materialized_mut()
                    .set
                    .get(handle)
                    .map(|co| co.parent().map(|p| p.into_raw_parts().0))
            };
            if parent == Some(None) {
                self.orphan_changes.mark(handle.into_raw_parts().0);
            }
            if let Some(Some(index)) = parent {
                self.changes.mark(index);
                self.record_raw_barrier(Some(index));
            } else if let Some(core) = &self.core {
                let mut state = core.write();
                state.mark_colliders_meta_dirty();
                state.mark_query_index_dirty();
            }
        }
    }

    /// [`ColliderSet::get_mut`], recording the collider's parent body (or the parentless collider
    /// itself) as changed.
    #[inline]
    pub fn get_mut(&mut self, handle: ColliderHandle) -> Option<&mut Collider> {
        {
            let _ = self.ensure_materialized_mut();
            self.mark_parent_of(handle);
            let store = self.ensure_materialized_mut();
            if let Some(co) = store.set.get(handle) {
                if let Some(p) = co.parent() {
                    store.dirty_parented.mark(p.into_raw_parts().0);
                } else {
                    store.dirty_orphans.mark(handle.into_raw_parts().0);
                }
            }
            store.set.get_mut(handle)
        }
    }

    /// Applies `edit` to collider `handle` through [`Self::get_mut`] and copies the edited
    /// collider into the authoritative store at once, so a query made before the next step reads
    /// the new shape, pose, flags and groups. Returns `false` when the collider does not exist.
    ///
    /// The change records of [`Self::get_mut`] stay in place. The next step absorbs the same
    /// collider again, which is a no-op, and rebuilds the core shapes by comparing the store with
    /// what the core world holds.
    pub(crate) fn edit(&mut self, handle: ColliderHandle, edit: impl FnOnce(&mut Collider)) -> bool {
        let Some(co) = self.get_mut(handle) else {
            return false;
        };
        edit(co);
        self.write_through(handle);
        true
    }

    /// Copies collider `handle` from the compatibility view into the authoritative store and
    /// refreshes the mass of its parent body. A collider the store does not hold yet (a raw
    /// insertion not absorbed so far) is left to the next step.
    fn write_through(&mut self, handle: ColliderHandle) {
        let Some(core) = self.core.clone() else {
            return;
        };
        let mut state = core.write();
        self.with_existing_compat_mut(|compat| {
            let Some(co) = compat.set.get(handle) else {
                return;
            };
            let Some(rec) = state.store.collider_mut(handle) else {
                return;
            };
            if !rec.absorb_from_rapier(co) {
                return;
            }
            if let Some(parent) = rec.parent {
                state.store.recompute_body_mass(parent);
            }
            let current = compat.meta_epoch == state.store.meta_epoch;
            state.store.touch_collider_meta(handle);
            if current {
                compat.meta_epoch = state.store.meta_epoch;
            }
        });
    }

    /// [`ColliderSet::get_unknown_gen_mut`], recording the collider's parent body (or the
    /// parentless collider itself) as changed.
    #[cfg(test)]
    pub fn get_unknown_gen_mut(&mut self, index: u32) -> Option<(&mut Collider, ColliderHandle)> {
        {
            let _ = self.ensure_materialized_mut();
            let found = if let Some(core) = &self.core
                && !self.raw_deref_mut
            {
                core.read()
                    .store
                    .colliders
                    .get_unknown_gen(index)
                    .map(|(co, _)| co.parent.map(|p| p.into_raw_parts().0))
            } else {
                self.ensure_materialized_mut()
                    .set
                    .get_unknown_gen(index)
                    .map(|(co, _)| co.parent().map(|p| p.into_raw_parts().0))
            };
            if found == Some(None) {
                self.orphan_changes.mark(index);
            }
            if let Some(Some(body_idx)) = found {
                self.changes.mark(body_idx);
                self.record_raw_barrier(Some(body_idx));
            } else if let Some(core) = &self.core {
                let mut state = core.write();
                state.mark_colliders_meta_dirty();
                state.mark_query_index_dirty();
            }
            let store = self.ensure_materialized_mut();
            match found {
                Some(Some(body_idx)) => store.dirty_parented.mark(body_idx),
                Some(None) => store.dirty_orphans.mark(index),
                None => {}
            }
            store.set.get_unknown_gen_mut(index)
        }
    }

    /// [`ColliderSet::iter_mut`]; every body and parentless collider is re-checked on the next
    /// `phys_v2` step.
    pub fn iter_mut(&mut self) -> impl Iterator<Item = (ColliderHandle, &mut Collider)> {
        {
            let _ = self.ensure_materialized_mut();
            self.changes.mark_all();
            self.orphan_changes.mark_all();
            self.record_raw_barrier(None);
            let store = self.ensure_materialized_mut();
            store.dirty_parented.mark_all();
            store.dirty_orphans.mark_all();
            store.set.iter_mut()
        }
    }

    /// [`ColliderSet::insert`], storing directly in the Regia-owned store under `phys_v2` without
    /// allocating compatibility storage.
    pub fn insert(&mut self, coll: impl Into<Collider>) -> ColliderHandle {
        {
            let coll = coll.into();
            if let Some(core) = self.core.clone() {
                self.absorb_raw_deref_if_needed();
                let rec = OwnColliderRecord::from_rapier_orphan(&coll);
                let handle = {
                    let mut state = core.write();
                    let h = state.store.insert_collider(rec);
                    state.mark_colliders_meta_dirty();
                    state.mark_query_index_dirty();
                    if self.materialized.get().is_none() && state.is_unstepped() {
                        let store = self
                            .stale
                            .get_mut()
                            .unwrap_or_else(|e| e.into_inner())
                            .take()
                            .unwrap_or_default();
                        self.compat_allocated.store(true, Ordering::Relaxed);
                        let _ = self.materialized.set(store);
                    }
                    if let Some(compat) = self.materialized.get_mut() {
                        replay_topo_into_colliders(
                            &state.store,
                            &mut compat.set,
                            &mut compat.shadow_bodies,
                            &mut compat.topo_cursor,
                        );
                    }
                    h
                };
                self.orphan_changes.mark(handle.into_raw_parts().0);
                return handle;
            }
            let handle = self.ensure_materialized_mut().set.insert(coll);
            self.orphan_changes.mark(handle.into_raw_parts().0);
            handle
        }
    }

    /// [`ColliderSet::insert_with_parent`], storing directly in the Regia-owned store under
    /// `phys_v2` without allocating compatibility storage.
    pub fn insert_with_parent(
        &mut self,
        coll: impl Into<Collider>,
        parent_handle: RigidBodyHandle,
        bodies: &mut TrackedBodySet,
    ) -> ColliderHandle {
        let index = parent_handle.into_raw_parts().0;
        self.changes.mark(index);
        {
            let coll = coll.into();
            if let Some(core) = self.core.clone() {
                self.absorb_raw_deref_if_needed();
                bodies.absorb_raw_deref_if_needed();
                let rec = OwnColliderRecord::from_rapier(&coll);
                let mut state = core.write();
                let handle = state.store.insert_collider_with_parent(rec, parent_handle);
                state.record_raw_barrier(Some(index));
                state.mark_colliders_meta_dirty();
                state.mark_query_index_dirty();
                if bodies.materialized.get().is_none() && state.is_unstepped() {
                    let store = bodies
                        .stale
                        .get_mut()
                        .unwrap_or_else(|e| e.into_inner())
                        .take()
                        .unwrap_or_default();
                    bodies.compat_allocated.store(true, Ordering::Relaxed);
                    let _ = bodies.materialized.set(store);
                }
                if let Some(compat_b) = bodies.materialized.get_mut() {
                    replay_topo_into_bodies(
                        &state.store,
                        &mut compat_b.set,
                        &mut compat_b.shadow_colliders,
                        &mut compat_b.topo_cursor,
                    );
                }
                if self.materialized.get().is_none() && state.is_unstepped() {
                    let store = self
                        .stale
                        .get_mut()
                        .unwrap_or_else(|e| e.into_inner())
                        .take()
                        .unwrap_or_default();
                    self.compat_allocated.store(true, Ordering::Relaxed);
                    let _ = self.materialized.set(store);
                }
                if let Some(compat_c) = self.materialized.get_mut() {
                    replay_topo_into_colliders(
                        &state.store,
                        &mut compat_c.set,
                        &mut compat_c.shadow_bodies,
                        &mut compat_c.topo_cursor,
                    );
                }
                return handle;
            }
            self.ensure_materialized_mut().set.insert_with_parent(
                coll,
                parent_handle,
                &mut bodies.ensure_materialized_mut().set,
            )
        }
    }

    /// Facade-internal collider insertion straight into [`OwnStore`] without constructing a rapier
    /// `Collider` or parry `SharedShape`.
    pub(crate) fn insert_with_parent_for_facade(
        &mut self,
        rec: OwnColliderRecord,
        parent_handle: RigidBodyHandle,
        bodies: &mut TrackedBodySet,
    ) -> ColliderHandle {
        self.absorb_raw_deref_if_needed();
        bodies.absorb_raw_deref_if_needed();
        let core = self.core.clone().expect("phys_v2 TrackedColliderSet has core");
        let mut state = core.write();
        let h = state.store.insert_collider_with_parent(rec, parent_handle);
        if let Some(compat_b) = bodies.materialized.get_mut() {
            replay_topo_into_bodies(
                &state.store,
                &mut compat_b.set,
                &mut compat_b.shadow_colliders,
                &mut compat_b.topo_cursor,
            );
        }
        if let Some(compat_c) = self.materialized.get_mut() {
            replay_topo_into_colliders(
                &state.store,
                &mut compat_c.set,
                &mut compat_c.shadow_bodies,
                &mut compat_c.topo_cursor,
            );
        }
        h
    }

    /// [`ColliderSet::set_parent`], recording the old and the new parent body (or the collider
    /// itself when leaving or entering the parentless state) as changed.
    #[cfg(test)]
    pub fn set_parent(
        &mut self,
        handle: ColliderHandle,
        new_parent_handle: Option<RigidBodyHandle>,
        bodies: &mut TrackedBodySet,
    ) {
        self.mark_parent_of(handle);
        if let Some(parent) = new_parent_handle {
            let index = parent.into_raw_parts().0;
            self.changes.mark(index);
            self.record_raw_barrier(Some(index));
        } else {
            self.orphan_changes.mark(handle.into_raw_parts().0);
        }
        {
            if let Some(core) = self.core.clone() {
                self.absorb_raw_deref_if_needed();
                bodies.absorb_raw_deref_if_needed();
                let mut state = core.write();
                let old_parent_pose = state
                    .store
                    .collider(handle)
                    .and_then(|co| co.parent)
                    .and_then(|p| {
                        state
                            .authoritative_body_pose(p)
                            .map(|pose| crate::convert::from_rapier_pose(&pose))
                            .or_else(|| state.store.body(p).map(|b| (b.translation, b.rotation)))
                    });
                let _ = state
                    .store
                    .set_collider_parent(handle, new_parent_handle, old_parent_pose);
                state.mark_colliders_meta_dirty();
                state.mark_query_index_dirty();
                if let Some(compat_b) = bodies.materialized.get_mut() {
                    replay_topo_into_bodies(
                        &state.store,
                        &mut compat_b.set,
                        &mut compat_b.shadow_colliders,
                        &mut compat_b.topo_cursor,
                    );
                }
                if let Some(compat_c) = self.materialized.get_mut() {
                    replay_topo_into_colliders(
                        &state.store,
                        &mut compat_c.set,
                        &mut compat_c.shadow_bodies,
                        &mut compat_c.topo_cursor,
                    );
                }
                return;
            }
            self.ensure_materialized_mut().set.set_parent(
                handle,
                new_parent_handle,
                &mut bodies.ensure_materialized_mut().set,
            );
        }
    }

    /// [`ColliderSet::remove`], recording the collider's parent body (or the parentless collider
    /// itself) as changed.
    pub fn remove(
        &mut self,
        handle: ColliderHandle,
        islands: &mut IslandManager,
        bodies: &mut TrackedBodySet,
        soft_bodies: &mut SoftBodySet,
        wake_up: bool,
    ) -> Option<Collider> {
        self.mark_parent_of(handle);
        {
            if let Some(core) = self.core.clone() {
                self.absorb_raw_deref_if_needed();
                bodies.absorb_raw_deref_if_needed();
                let _ = (islands, soft_bodies);
                if self.compat_allocated.load(Ordering::Relaxed) {
                    self.removed_for_bp
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(handle);
                }
                let mut state = core.write();
                let removed = state.store.remove_collider(handle)?;
                if wake_up && let Some(parent) = removed.parent {
                    state.wake_for_collider_removal(parent);
                }
                state.mark_colliders_meta_dirty();
                state.mark_query_index_dirty();
                if let Some(compat_b) = bodies.materialized.get_mut() {
                    replay_topo_into_bodies(
                        &state.store,
                        &mut compat_b.set,
                        &mut compat_b.shadow_colliders,
                        &mut compat_b.topo_cursor,
                    );
                }
                if let Some(compat_c) = self.materialized.get_mut() {
                    replay_topo_into_colliders(
                        &state.store,
                        &mut compat_c.set,
                        &mut compat_c.shadow_bodies,
                        &mut compat_c.topo_cursor,
                    );
                }
                return Some(removed.to_rapier());
            }
            self.removed_for_bp
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(handle);
            self.ensure_materialized_mut().set.remove(
                handle,
                islands,
                &mut bodies.ensure_materialized_mut().set,
                soft_bodies,
                wake_up,
            )
        }
    }

    /// Facade-internal collider removal directly on [`OwnStore`] without constructing a rapier
    /// `Collider` or allocating compatibility storage.
    pub(crate) fn remove_for_facade(
        &mut self,
        handle: ColliderHandle,
        bodies: &mut TrackedBodySet,
    ) -> Option<OwnColliderRecord> {
        self.absorb_raw_deref_if_needed();
        bodies.absorb_raw_deref_if_needed();
        if self.compat_allocated.load(Ordering::Relaxed) {
            self.removed_for_bp
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(handle);
        }
        let core = self.core.clone().expect("phys_v2 TrackedColliderSet has core");
        let mut state = core.write();
        let removed = state.store.remove_collider(handle)?;
        if let Some(compat_b) = bodies.materialized.get_mut() {
            replay_topo_into_bodies(
                &state.store,
                &mut compat_b.set,
                &mut compat_b.shadow_colliders,
                &mut compat_b.topo_cursor,
            );
        }
        if let Some(compat_c) = self.materialized.get_mut() {
            replay_topo_into_colliders(
                &state.store,
                &mut compat_c.set,
                &mut compat_c.shadow_bodies,
                &mut compat_c.topo_cursor,
            );
        }
        Some(removed)
    }

    /// The parent-body change log the next `phys_v2` step drains.
    #[inline]
    pub(crate) fn changes_mut(&mut self) -> &mut ChangeLog {
        &mut self.changes
    }

    /// The parentless-collider change log the next `phys_v2` step drains.
    #[inline]
    pub(crate) fn orphan_changes_mut(&mut self) -> &mut ChangeLog {
        &mut self.orphan_changes
    }
}

impl Deref for TrackedColliderSet {
    type Target = ColliderSet;

    #[inline]
    fn deref(&self) -> &ColliderSet {
        &self.ensure_materialized().set
    }
}

impl DerefMut for TrackedColliderSet {
    /// Untargeted mutable access: every body and parentless collider is re-checked on the next
    /// `phys_v2` step.
    #[inline]
    fn deref_mut(&mut self) -> &mut ColliderSet {
        {
            let _ = self.ensure_materialized_mut();
            self.changes.mark_all();
            self.orphan_changes.mark_all();
            self.raw_deref_mut = true;
            self.record_raw_barrier(None);
            let store = self.ensure_materialized_mut();
            store.dirty_parented.mark_all();
            store.dirty_orphans.mark_all();
            &mut store.set
        }
    }
}

impl Index<ColliderHandle> for TrackedColliderSet {
    type Output = Collider;

    #[inline]
    fn index(&self, handle: ColliderHandle) -> &Collider {
        &(**self)[handle]
    }
}

impl IndexMut<ColliderHandle> for TrackedColliderSet {
    #[inline]
    fn index_mut(&mut self, handle: ColliderHandle) -> &mut Collider {
        {
            let _ = self.ensure_materialized_mut();
            self.mark_parent_of(handle);
            let store = self.ensure_materialized_mut();
            if let Some(co) = store.set.get(handle) {
                if let Some(p) = co.parent() {
                    store.dirty_parented.mark(p.into_raw_parts().0);
                } else {
                    store.dirty_orphans.mark(handle.into_raw_parts().0);
                }
            }
            &mut store.set[handle]
        }
    }
}

// ---------------------------------------------------------------------------
// Islands
// ---------------------------------------------------------------------------

/// Lazily materialized island view derived from committed core state under `phys_v2`.
#[derive(Default)]
pub(crate) struct CompatIslandView {
    /// Active (awake dynamic and kinematic) body handles in deterministic handle order.
    pub(crate) active: Vec<RigidBodyHandle>,
    /// Live body handle → persistent core island id.
    pub(crate) islands: std::collections::HashMap<RigidBodyHandle, u32>,
}

/// Rapier's [`IslandManager`] with a lazy committed-core active-body and island view under
/// `phys_v2` (ADR-15468).
///
/// Dereferences to [`IslandManager`] for full compatibility with callers taking `&IslandManager`
/// or `&mut IslandManager`. Under `phys_v2`, [`Self::active_bodies`], [`Self::num_active_bodies`]
/// and [`Self::persistent_island_of`] read the core world's committed awake and island state on
/// demand without stepping rapier's solver or paying per-step mirror work.
pub struct TrackedIslandManager {
    inner: IslandManager,
    view: OnceLock<CompatIslandView>,
    core: Option<V2Handle>,
    materializations: AtomicU64,
}

impl Default for TrackedIslandManager {
    fn default() -> Self {
        Self::new()
    }
}

impl Clone for TrackedIslandManager {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
            view: OnceLock::new(),
            core: self.core.clone(),
            materializations: AtomicU64::new(0),
        }
    }
}

impl TrackedIslandManager {
    /// An empty island manager.
    pub fn new() -> Self {
        Self {
            inner: IslandManager::new(),
            view: OnceLock::new(),
            core: None,
            materializations: AtomicU64::new(0),
        }
    }

    /// Wires the authoritative core handle so active-body queries materialize lazily.
    pub(crate) fn attach_core(&mut self, core: V2Handle) {
        self.core = Some(core);
    }

    /// Marks the cached core island view stale without allocating.
    pub(crate) fn invalidate_compat(&mut self) {
        let _ = self.view.take();
    }

    /// Number of times the compatibility island view has been materialized from core state.
    #[cfg(test)]
    pub(crate) fn compat_materializations(&self) -> u64 {
        self.materializations.load(Ordering::Relaxed)
    }

    fn ensure_view(&self) -> Option<&CompatIslandView> {
        let core = self.core.as_ref()?;
        Some(self.view.get_or_init(|| {
            let state = core.read();
            let view = crate::backend::phys_v2::materialize_islands(&state);
            self.materializations.fetch_add(1, Ordering::Relaxed);
            view
        }))
    }

    /// Handles of dynamic and kinematic rigid bodies that are currently active (not sleeping),
    /// in deterministic handle order under `phys_v2`.
    #[inline]
    pub fn active_bodies(&self) -> Box<dyn Iterator<Item = RigidBodyHandle> + '_> {
        {
            if let Some(view) = self.ensure_view() {
                Box::new(view.active.iter().copied())
            } else {
                Box::new(self.inner.active_bodies())
            }
        }
    }

    /// Number of currently active (non-sleeping) dynamic and kinematic bodies.
    #[inline]
    pub fn num_active_bodies(&self) -> usize {
        {
            if let Some(view) = self.ensure_view() {
                view.active.len()
            } else {
                self.inner.num_active_bodies()
            }
        }
    }

    /// The persistent island a body belongs to (`None` for fixed, disabled or removed bodies).
    #[doc(hidden)]
    pub fn persistent_island_of(&self, bodies: &RigidBodySet, handle: RigidBodyHandle) -> Option<u32> {
        {
            if let Some(view) = self.ensure_view() {
                view.islands.get(&handle).copied()
            } else {
                self.inner.persistent_island_of(bodies, handle)
            }
        }
    }
}

impl Deref for TrackedIslandManager {
    type Target = IslandManager;

    #[inline]
    fn deref(&self) -> &IslandManager {
        &self.inner
    }
}

impl DerefMut for TrackedIslandManager {
    #[inline]
    fn deref_mut(&mut self) -> &mut IslandManager {
        {
            let _ = self.view.take();
        }
        &mut self.inner
    }
}

// ---------------------------------------------------------------------------
// Broad phase (compatibility query tree)
// ---------------------------------------------------------------------------

/// Rapier's [`BroadPhaseBvh`] with lazy compatibility refresh under `phys_v2` (ADR-15468).
///
/// Ordinary `phys_v2` steps do not update rapier's broad-phase tree; explicit callers of
/// [`PhysicsWorld::query_pipeline`](crate::PhysicsWorld::query_pipeline) materialize it on demand.
pub struct TrackedBroadPhase {
    stale: Mutex<Option<BroadPhaseBvh>>,
    materialized: OnceLock<BroadPhaseBvh>,
    materializations: AtomicU64,
}

impl Default for TrackedBroadPhase {
    fn default() -> Self {
        Self::new()
    }
}

impl Clone for TrackedBroadPhase {
    fn clone(&self) -> Self {
        {
            let bp = if let Some(m) = self.materialized.get() {
                m.clone()
            } else {
                self.stale
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone()
                    .unwrap_or_default()
            };
            let materialized = OnceLock::new();
            let _ = materialized.set(bp);
            Self {
                stale: Mutex::new(None),
                materialized,
                materializations: AtomicU64::new(0),
            }
        }
    }
}

impl TrackedBroadPhase {
    /// An empty broad-phase BVH.
    pub fn new() -> Self {
        {
            let materialized = OnceLock::new();
            let _ = materialized.set(BroadPhaseBvh::new());
            Self {
                stale: Mutex::new(None),
                materialized,
                materializations: AtomicU64::new(0),
            }
        }
    }

    /// Marks the compatibility broad-phase tree stale without copying or allocating.
    pub(crate) fn invalidate_compat(&mut self) {
        if let Some(bp) = self.materialized.take() {
            *self.stale.get_mut().unwrap_or_else(|e| e.into_inner()) = Some(bp);
        }
    }

    /// Number of times the compatibility broad-phase tree has been refreshed on demand.
    #[cfg(test)]
    pub(crate) fn compat_materializations(&self) -> u64 {
        self.materializations.load(Ordering::Relaxed)
    }

    /// Refreshes rapier's broad-phase tree on demand for an explicit compatibility query pipeline.
    pub(crate) fn ensure_materialized(
        &self,
        bodies: &RigidBodySet,
        colliders: &TrackedColliderSet,
    ) -> &BroadPhaseBvh {
        let colliders_ref: &ColliderSet = colliders;
        self.materialized.get_or_init(|| {
            let mut guard = self.stale.lock().unwrap_or_else(|e| e.into_inner());
            let mut bp = guard.take().unwrap_or_default();
            let removed = colliders.drain_removed_for_bp().unwrap_or_else(|| {
                // Too many removals to replay: every live collider is inserted below, so a new
                // tree needs none of them.
                bp = BroadPhaseBvh::new();
                Vec::new()
            });
            let modified: Vec<ColliderHandle> = colliders_ref.iter().map(|(h, _)| h).collect();
            let params = rapier3d::dynamics::IntegrationParameters::default();
            let mut events = Vec::new();
            bp.update(&params, colliders_ref, bodies, &modified, &removed, &mut events);
            self.materializations.fetch_add(1, Ordering::Relaxed);
            bp
        })
    }

    /// Mutable reference to the materialized compatibility broad-phase tree (refreshes first).
    pub(crate) fn ensure_materialized_mut(
        &mut self,
        bodies: &RigidBodySet,
        colliders: &TrackedColliderSet,
    ) -> &mut BroadPhaseBvh {
        let _ = self.ensure_materialized(bodies, colliders);
        self.materialized
            .get_mut()
            .expect("materialized broad phase initialized")
    }
}

impl Deref for TrackedBroadPhase {
    type Target = BroadPhaseBvh;

    #[inline]
    fn deref(&self) -> &BroadPhaseBvh {
        {
            self.materialized.get_or_init(|| {
                self.stale
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take()
                    .unwrap_or_default()
            })
        }
    }
}

impl DerefMut for TrackedBroadPhase {
    #[inline]
    fn deref_mut(&mut self) -> &mut BroadPhaseBvh {
        {
            if self.materialized.get().is_none() {
                let bp = self
                    .stale
                    .get_mut()
                    .unwrap_or_else(|e| e.into_inner())
                    .take()
                    .unwrap_or_default();
                let _ = self.materialized.set(bp);
            }
            self.materialized
                .get_mut()
                .expect("materialized broad phase initialized")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_log_skips_repeats_and_drains_everything_recorded() {
        let mut log = ChangeLog::default();
        log.mark(3);
        log.mark(3);
        log.mark(1);
        let mut out = Vec::new();
        assert!(!log.drain_into(&mut out));
        assert_eq!(out, vec![3, 1]);
        out.clear();
        assert!(!log.drain_into(&mut out));
        assert!(out.is_empty(), "a drained log is empty");
    }

    #[test]
    fn mark_all_wins_until_drained() {
        let mut log = ChangeLog::default();
        log.mark(7);
        log.mark_all();
        log.mark(9);
        let mut out = Vec::new();
        assert!(log.drain_into(&mut out));
        assert!(out.is_empty());
        log.mark(2);
        assert!(!log.drain_into(&mut out));
        assert_eq!(out, vec![2]);
    }

    #[test]
    fn an_undrained_log_stays_bounded() {
        let mut log = ChangeLog::default();
        for frame in 0..1000u32 {
            for index in 0..100u32 {
                log.mark(index + (frame % 2));
            }
        }
        assert!(log.indices.len() <= 2 * COMPACT_MIN, "{}", log.indices.len());
        let mut out = Vec::new();
        log.drain_into(&mut out);
        out.sort_unstable();
        out.dedup();
        assert_eq!(out, (0..101).collect::<Vec<u32>>());
    }

    /// A log marked every frame without a drain (a paused simulation whose systems keep writing
    /// the same bodies) keeps the capacity it took on its first record: no steady-state growth.
    #[test]
    fn an_undrained_log_does_not_grow_after_its_first_record() {
        let mut log = ChangeLog::default();
        log.mark(0);
        let capacity = log.indices.capacity();
        for _ in 0..1000u32 {
            for index in 0..40u32 {
                log.mark(index);
            }
        }
        assert_eq!(log.indices.capacity(), capacity, "the undrained log reallocated");
    }

    #[test]
    fn every_mutable_path_records_a_change() {
        use rapier3d::dynamics::RigidBodyBuilder;
        use rapier3d::geometry::ColliderBuilder;

        let mut bodies = TrackedBodySet::new();
        let mut colliders = TrackedColliderSet::new();
        let a = bodies.insert(RigidBodyBuilder::dynamic());
        let b = bodies.insert(RigidBodyBuilder::dynamic());
        let ca = colliders.insert_with_parent(ColliderBuilder::ball(0.5), a, &mut bodies);
        let ia = a.into_raw_parts().0;
        let ib = b.into_raw_parts().0;
        let drain = |log: &mut ChangeLog| {
            let mut out = Vec::new();
            let all = log.drain_into(&mut out);
            out.sort_unstable();
            out.dedup();
            (all, out)
        };
        assert_eq!(drain(bodies.changes_mut()), (false, vec![ia, ib]));
        assert_eq!(drain(colliders.changes_mut()), (false, vec![ia]));

        let _ = bodies.get_mut(b);
        assert_eq!(drain(bodies.changes_mut()), (false, vec![ib]));
        let _ = &mut bodies[a];
        assert_eq!(drain(bodies.changes_mut()), (false, vec![ia]));
        let _ = bodies.get_unknown_gen_mut(ib);
        assert_eq!(drain(bodies.changes_mut()), (false, vec![ib]));
        let _ = bodies.get_pair_mut(a, b);
        assert_eq!(drain(bodies.changes_mut()), (false, vec![ia, ib]));
        let _ = bodies.iter_mut();
        assert_eq!(drain(bodies.changes_mut()), (true, vec![]));
        let raw: &mut RigidBodySet = &mut bodies;
        let _ = raw.len();
        assert_eq!(drain(bodies.changes_mut()), (true, vec![]));

        let _ = colliders.get_mut(ca);
        assert_eq!(drain(colliders.changes_mut()), (false, vec![ia]));
        let _ = &mut colliders[ca];
        assert_eq!(drain(colliders.changes_mut()), (false, vec![ia]));
        colliders.set_parent(ca, Some(b), &mut bodies);
        assert_eq!(drain(colliders.changes_mut()), (false, vec![ia, ib]));
        let _ = colliders.iter_mut();
        assert_eq!(drain(colliders.changes_mut()), (true, vec![]));
        assert_eq!(drain(colliders.orphan_changes_mut()), (true, vec![]));
        let raw: &mut ColliderSet = &mut colliders;
        let _ = raw.len();
        assert_eq!(drain(colliders.changes_mut()), (true, vec![]));
        assert_eq!(drain(colliders.orphan_changes_mut()), (true, vec![]));

        let orphan = colliders.insert(ColliderBuilder::ball(0.5));
        let io = orphan.into_raw_parts().0;
        assert_eq!(drain(colliders.orphan_changes_mut()), (false, vec![io]));
        let _ = colliders.get_mut(orphan);
        assert_eq!(drain(colliders.orphan_changes_mut()), (false, vec![io]));
        let _ = &mut colliders[orphan];
        assert_eq!(drain(colliders.orphan_changes_mut()), (false, vec![io]));
        let _ = colliders.get_unknown_gen_mut(io);
        assert_eq!(drain(colliders.orphan_changes_mut()), (false, vec![io]));
        colliders.set_parent(orphan, Some(a), &mut bodies);
        assert_eq!(drain(colliders.orphan_changes_mut()), (false, vec![io]));
        assert_eq!(drain(colliders.changes_mut()), (false, vec![ia]));
        colliders.set_parent(orphan, None, &mut bodies);
        assert_eq!(drain(colliders.orphan_changes_mut()), (false, vec![io]));
        assert_eq!(drain(colliders.changes_mut()), (false, vec![ia]));
    }

    #[test]
    fn raw_collider_remove_wakes_a_sleeping_parent_only_when_requested() {
        use crate::backend::V2Handle;
        use crate::backend::phys_v2_store::{OwnBodyRecord, OwnColliderRecord};
        use crate::components::{BodyKind, ColliderShape};
        use rapier3d::dynamics::{IslandManager, SoftBodySet};
        use rapier3d::pipeline::ActiveHooks;
        use regia_core::math::{Quat, Vec3};

        let core = V2Handle::default();
        let (wake_body, wake_collider, keep_body, keep_collider) = {
            let mut state = core.write();
            let mut sleeping =
                OwnBodyRecord::from_legacy_kind(BodyKind::Dynamic, (Vec3::ZERO, Quat::IDENTITY));
            sleeping.sleeping = true;
            let wake_body = state.store.insert_body(sleeping.clone());
            let keep_body = state.store.insert_body(sleeping);
            let shape = OwnColliderRecord::from_bare_shape(
                &ColliderShape::Sphere { radius: 0.5 },
                ActiveHooks::empty(),
            )
            .expect("sphere");
            let wake_collider = state.store.insert_collider_with_parent(shape.clone(), wake_body);
            let keep_collider = state.store.insert_collider_with_parent(shape, keep_body);
            (wake_body, wake_collider, keep_body, keep_collider)
        };
        let mut colliders = TrackedColliderSet::new_with_core(core.clone());
        let mut bodies = TrackedBodySet::new_with_core(core.clone());
        let mut islands = IslandManager::new();
        let mut soft = SoftBodySet::new();
        assert!(
            colliders
                .remove(wake_collider, &mut islands, &mut bodies, &mut soft, true)
                .is_some()
        );
        assert!(
            colliders
                .remove(keep_collider, &mut islands, &mut bodies, &mut soft, false)
                .is_some()
        );
        let state = core.read();
        let woken = state.store.body(wake_body).expect("woken parent");
        let kept = state.store.body(keep_body).expect("still-sleeping parent");
        assert!(!woken.sleeping, "wake_up must clear the parent sleep flag");
        assert!(
            state
                .pending_overlay(wake_body)
                .is_some_and(|overlay| overlay.wake),
            "wake_up must queue a wake overlay"
        );
        assert!(kept.sleeping, "wake_up false must leave the parent asleep");
        assert!(
            state
                .pending_overlay(keep_body)
                .is_none_or(|overlay| !overlay.wake)
        );
    }

    /// Raw compatibility inserts, reparenting, detach-on-body-remove, `get`/`get_mut`, and
    /// `query_pipeline` agree with the own store on handles, poses, parent links, and hits.
    #[test]
    fn own_store_raw_compat_interop_and_query_pipeline() {
        use rapier3d::dynamics::RigidBodyBuilder;
        use rapier3d::geometry::ColliderBuilder;
        use rapier3d::pipeline::QueryFilter as RapierQueryFilter;
        use regia_core::math::Vec3;

        use crate::world::PhysicsWorld;

        let mut physics = PhysicsWorld::default();
        let b1 = physics.bodies.insert(
            RigidBodyBuilder::dynamic()
                .translation(rapier3d::math::Vector::new(0.0, 5.0, 0.0))
                .build(),
        );
        let b2 = physics.bodies.insert(
            RigidBodyBuilder::fixed()
                .translation(rapier3d::math::Vector::new(0.0, -0.5, 0.0))
                .build(),
        );
        let c1 = {
            let PhysicsWorld {
                bodies, colliders, ..
            } = &mut physics;
            colliders.insert_with_parent(ColliderBuilder::ball(0.5).build(), b1, bodies)
        };
        let c2 = {
            let PhysicsWorld {
                bodies, colliders, ..
            } = &mut physics;
            colliders.insert_with_parent(ColliderBuilder::cuboid(10.0, 0.5, 10.0).build(), b2, bodies)
        };
        let orphan = physics.colliders.insert(
            ColliderBuilder::cuboid(1.0, 1.0, 1.0)
                .translation(rapier3d::math::Vector::new(10.0, 0.0, 0.0))
                .build(),
        );

        for _ in 0..30 {
            physics.step_simulation(Vec3::new(0.0, -9.81, 0.0), 1.0 / 60.0);
        }

        // Raw read materializes compat sets on demand with exact parent/collider links.
        assert_eq!(physics.bodies.len(), 2);
        assert_eq!(physics.colliders.len(), 3);
        assert_eq!(physics.bodies.get(b1).expect("b1").colliders(), &[c1]);
        assert_eq!(physics.bodies.get(b2).expect("b2").colliders(), &[c2]);
        assert_eq!(physics.colliders.get(c1).expect("c1").parent(), Some(b1));
        assert_eq!(physics.colliders.get(orphan).expect("orphan").parent(), None);
        assert!(physics.bodies.get(b1).expect("b1 pose").translation().y < 4.5);

        // Reparent `c1` from `b1` to `b2`, then detach to orphan.
        {
            let PhysicsWorld {
                bodies, colliders, ..
            } = &mut physics;
            colliders.set_parent(c1, Some(b2), bodies);
        }
        assert_eq!(
            physics.colliders.get(c1).expect("c1 reparented").parent(),
            Some(b2)
        );
        assert!(
            physics
                .bodies
                .get(b1)
                .expect("b1 detached")
                .colliders()
                .is_empty()
        );
        assert_eq!(physics.bodies.get(b2).expect("b2 attached").colliders().len(), 2);

        // Query pipeline sees all three colliders after stepping.
        physics.step_simulation(Vec3::new(0.0, -9.81, 0.0), 1.0 / 60.0);
        let qp = physics.query_pipeline(RapierQueryFilter::default());
        let ray = rapier3d::geometry::Ray::new(
            rapier3d::math::Vector::new(10.0, 5.0, 0.0),
            rapier3d::math::Vector::new(0.0, -1.0, 0.0),
        );
        let hit = qp.cast_ray(&ray, 20.0, true);
        assert_eq!(hit.map(|(h, _)| h), Some(orphan));

        // Remove b2 without removing attached colliders: c1 and c2 become parentless orphans.
        {
            let PhysicsWorld {
                bodies,
                islands,
                colliders,
                impulse_joints,
                multibody_joints,
                soft_bodies,
                ..
            } = &mut physics;
            let removed = bodies.remove(
                b2,
                islands,
                colliders,
                impulse_joints,
                multibody_joints,
                soft_bodies,
                false,
            );
            assert!(removed.is_some());
        }
        assert_eq!(physics.bodies.len(), 1);
        assert_eq!(physics.colliders.len(), 3);
        assert_eq!(physics.colliders.get(c1).expect("c1 orphan").parent(), None);
        assert_eq!(physics.colliders.get(c2).expect("c2 orphan").parent(), None);
    }

    /// Raw `pipeline.step` without ever calling `phys_v2::step_world` preserves compat mutations.
    #[test]
    fn own_store_raw_pipeline_step_works_standalone() {
        use rapier3d::dynamics::RigidBodyBuilder;
        use rapier3d::geometry::ColliderBuilder;

        use crate::world::PhysicsWorld;

        let mut physics = PhysicsWorld::default();
        let ball = physics.bodies.insert(
            RigidBodyBuilder::dynamic()
                .translation(rapier3d::math::Vector::new(0.0, 5.0, 0.0))
                .build(),
        );
        {
            let PhysicsWorld {
                bodies, colliders, ..
            } = &mut physics;
            colliders.insert_with_parent(ColliderBuilder::ball(0.5).build(), ball, bodies);
        }
        let integration = rapier3d::dynamics::IntegrationParameters::default();
        let gravity = rapier3d::math::Vector::new(0.0, -9.81, 0.0);
        for _ in 0..20 {
            let PhysicsWorld {
                pipeline,
                islands,
                broad_phase,
                narrow_phase,
                bodies,
                colliders,
                impulse_joints,
                multibody_joints,
                soft_bodies,
                ccd_solver,
                ..
            } = &mut physics;
            pipeline.step(
                gravity,
                &integration,
                islands,
                broad_phase,
                narrow_phase,
                bodies,
                colliders,
                impulse_joints,
                multibody_joints,
                soft_bodies,
                ccd_solver,
                &(),
                &(),
            );
        }
        let y = physics.bodies.get(ball).expect("ball").translation().y;
        assert!(y < 4.5, "raw pipeline.step should drop the ball: y = {y}");
        assert_eq!(physics.bodies.len(), 1);
        assert_eq!(physics.colliders.len(), 1);
    }

    /// After raw removals the set reuses vacant slots in its own order; the own store has to hand
    /// out the same handles, and both views have to agree on parents.
    #[test]
    fn raw_removals_keep_both_views_on_the_same_handles() {
        use rapier3d::dynamics::{
            ImpulseJointSet, IslandManager, MultibodyJointSet, RigidBodyBuilder, SoftBodySet,
        };
        use rapier3d::geometry::ColliderBuilder;
        use regia_core::math::Vec3;

        use crate::backend::phys_v2_store::TopoOp;
        use crate::world::PhysicsWorld;

        for step_between in [false, true] {
            let mut physics = PhysicsWorld::default();
            let mut first = Vec::new();
            for i in 0..5 {
                let body = physics.bodies.insert(
                    RigidBodyBuilder::dynamic()
                        .translation(rapier3d::math::Vector::new(i as f32 * 3.0, 5.0, 0.0))
                        .build(),
                );
                let PhysicsWorld {
                    bodies, colliders, ..
                } = &mut physics;
                let collider = colliders.insert_with_parent(ColliderBuilder::ball(0.5).build(), body, bodies);
                first.push((body, collider));
            }
            physics.step_simulation(Vec3::new(0.0, -9.81, 0.0), 1.0 / 60.0);
            {
                let bodies: &mut RigidBodySet = &mut physics.bodies;
                let colliders: &mut ColliderSet = &mut physics.colliders;
                for victim in [1, 3, 0] {
                    let removed = bodies.remove(
                        first[victim].0,
                        &mut IslandManager::new(),
                        colliders,
                        &mut ImpulseJointSet::new(),
                        &mut MultibodyJointSet::new(),
                        &mut SoftBodySet::new(),
                        true,
                    );
                    assert!(removed.is_some());
                }
            }
            if step_between {
                physics.step_simulation(Vec3::new(0.0, -9.81, 0.0), 1.0 / 60.0);
            }
            let mut expected: Vec<_> = [first[2], first[4]].to_vec();
            for i in 0..6 {
                let body = physics.bodies.insert(
                    RigidBodyBuilder::dynamic()
                        .translation(rapier3d::math::Vector::new(i as f32 * 3.0, 20.0, 0.0))
                        .build(),
                );
                let PhysicsWorld {
                    bodies, colliders, ..
                } = &mut physics;
                let collider = colliders.insert_with_parent(ColliderBuilder::ball(0.5).build(), body, bodies);
                expected.push((body, collider));
            }
            for (body, collider) in &expected {
                assert_eq!(
                    physics
                        .bodies
                        .get(*body)
                        .expect("body in the raw view")
                        .colliders(),
                    &[*collider]
                );
                assert_eq!(
                    physics
                        .colliders
                        .get(*collider)
                        .expect("collider in the raw view")
                        .parent(),
                    Some(*body)
                );
            }
            assert_eq!(physics.bodies.len(), expected.len());
            assert_eq!(physics.colliders.len(), expected.len());
            assert!(physics.bodies.get(first[0].0).is_none());

            physics.step_simulation(Vec3::new(0.0, -9.81, 0.0), 1.0 / 60.0);
            let core = physics.bodies.core.clone().expect("own-stack core");
            {
                let state = core.read();
                assert!(
                    !state.store.topo_holds_set
                        && !state
                            .store
                            .topo_log
                            .iter()
                            .any(|op| matches!(op, TopoOp::AdoptBodies(_) | TopoOp::AdoptColliders(_))),
                    "the adopted sets were freed"
                );
                // With a step between, that step freed the sets and the later insertions are plain
                // log entries, which stay until the log is long.
                assert_eq!(state.store.topo_log.is_empty(), !step_between);
                for (body, collider) in &expected {
                    assert!(state.store.body(*body).is_some());
                    assert_eq!(
                        state.store.collider(*collider).and_then(|c| c.parent),
                        Some(*body)
                    );
                }
            }
            for (body, _) in &expected {
                assert!(physics.bodies.get(*body).is_some_and(|b| b.linvel().y < 0.0));
            }
        }
    }

    /// Creating and removing bodies for a whole session must not grow the topology log.
    #[test]
    fn the_topology_log_is_emptied_once_it_is_long() {
        use crate::backend::phys_v2_store::TOPO_LOG_COMPACT_LEN;
        use rapier3d::dynamics::RigidBodyBuilder;
        use regia_core::math::Vec3;

        use crate::world::PhysicsWorld;

        let mut physics = PhysicsWorld::default();
        let kept = physics.bodies.insert(RigidBodyBuilder::dynamic().build());
        physics.step_simulation(Vec3::ZERO, 1.0 / 60.0);
        let core = physics.bodies.core.clone().expect("own-stack core");
        {
            let mut state = core.write();
            for _ in 0..TOPO_LOG_COMPACT_LEN / 2 {
                let body = state
                    .store
                    .insert_body(OwnBodyRecord::from_rapier(&RigidBodyBuilder::fixed().build()));
                assert!(state.store.remove_body(body, true, None).is_some());
            }
            assert!(state.store.topo_log.len() >= TOPO_LOG_COMPACT_LEN);
        }
        let next = physics.bodies.insert(RigidBodyBuilder::dynamic().build());
        physics.step_simulation(Vec3::ZERO, 1.0 / 60.0);
        assert!(core.read().store.topo_log.is_empty());
        let last = physics.bodies.insert(RigidBodyBuilder::dynamic().build());
        for body in [kept, next, last] {
            assert!(physics.bodies.get(body).is_some());
        }
        assert_eq!(physics.bodies.len(), 3);
    }

    /// A world that allocated the compatibility colliders once and never runs a compatibility
    /// query again drains nothing, so the removals it records must stop at a fixed size. The
    /// next compatibility query still sees exactly the live colliders.
    #[test]
    fn undrained_removals_stay_bounded_and_the_next_query_is_right() {
        use rapier3d::pipeline::QueryFilter;
        let mut physics = crate::PhysicsWorld::default();
        let ball_at = |x: f32| {
            crate::ColliderDescriptor::ball(0.5).with_translation(regia_core::math::Vec3::new(x, 0.0, 0.0))
        };
        let query = |physics: &mut crate::PhysicsWorld| {
            physics.step_simulation(regia_core::math::Vec3::ZERO, 1.0 / 60.0);
            let everywhere = rapier3d::parry::bounding_volume::Aabb::new(
                rapier3d::math::Vector::splat(-1.0e6),
                rapier3d::math::Vector::splat(1.0e6),
            );
            let mut found: Vec<_> = physics
                .query_pipeline(QueryFilter::default())
                .intersect_aabb_conservative(everywhere)
                .map(|(handle, _)| handle.into_raw_parts())
                .collect();
            found.sort_unstable();
            found
        };
        let kept = physics.spawn_collider(&ball_at(-5.0), None).expect("ball");
        let mut last = physics.spawn_collider(&ball_at(0.0), None).expect("ball");
        let live = |last: crate::ColliderHandle| {
            let mut live = [kept, last].map(|h| h.to_handle().into_raw_parts());
            live.sort_unstable();
            live.to_vec()
        };
        assert_eq!(query(&mut physics), live(last));
        for i in 0..12_000u32 {
            let next = physics.spawn_collider(&ball_at(i as f32), None).expect("ball");
            physics.remove_collider(last);
            last = next;
        }
        let recorded = physics
            .colliders
            .removed_for_bp
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .handles
            .len();
        assert!(recorded <= 8192, "{recorded} removals recorded");
        assert_eq!(query(&mut physics), live(last));
    }
}
