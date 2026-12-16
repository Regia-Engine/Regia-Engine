// SPDX-License-Identifier: MPL-2.0
//! Change-tracking and lazy compatibility wrappers around rapier's sets (ADR-15225, ADR-15468).
//!
//! Under the default rapier backend, each wrapper delegates directly to the underlying rapier
//! container with no synchronization overhead.
//!
//! Under the `phys_v2` backend, the core `regia_phys_core::World` is the authoritative simulation
//! store. Ordinary steps do not eagerly write poses back into rapier's body/collider sets, do not
//! refresh rapier's broad-phase BVH, and do not step rapier's island manager. Instead, each
//! wrapper materializes its compatibility view lazily on demand the first time raw rapier state is
//! observed or mutated after a step, while recording every raw mutable access as a compatibility
//! barrier for the ordered facade mutation stream.

use std::ops::{Deref, DerefMut, Index, IndexMut};
#[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
use std::sync::{Mutex, OnceLock};

use rapier3d::dynamics::{
    ImpulseJointSet, IslandManager, MultibodyJointSet, RigidBody, RigidBodyHandle, RigidBodySet, SoftBodySet,
};
use rapier3d::geometry::{BroadPhaseBvh, Collider, ColliderHandle, ColliderSet};

#[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
use crate::backend::V2Handle;
#[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
use crate::backend::phys_v2::Written;

/// Below this many recorded indices the log is never compacted.
#[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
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
    #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
    indices: Vec<u32>,
    #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
    compact_at: usize,
    #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
    all: bool,
}

impl ChangeLog {
    /// Whether any raw mutable access has occurred since the last drain.
    #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
    #[inline]
    pub(crate) fn has_pending(&self) -> bool {
        self.all || !self.indices.is_empty()
    }

    /// Whether `index` (or all bodies) has a pending raw mutable access.
    #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
    #[inline]
    pub(crate) fn contains(&self, index: u32) -> bool {
        self.all || self.indices.contains(&index)
    }

    /// Records that the body at rapier index `index` changed.
    #[inline]
    pub(crate) fn mark(&mut self, index: u32) {
        #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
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
        #[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
        let _ = index;
    }

    /// Records that any body may have changed: the next step re-checks every body.
    #[inline]
    pub(crate) fn mark_all(&mut self) {
        #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
        {
            self.all = true;
            self.indices.clear();
        }
    }

    /// Clears all recorded change marks without draining them.
    #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
    pub(crate) fn clear(&mut self) {
        self.all = false;
        self.indices.clear();
        self.compact_at = 0;
    }

    /// Moves the recorded indices onto the end of `out` (unsorted, possibly repeated) and clears
    /// the log. Returns `true` when every body was marked; `out` is then left untouched.
    #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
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

/// Compatibility body storage and the last synchronized fingerprint per body slot.
#[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
#[derive(Default)]
pub(crate) struct CompatBodyStore {
    pub(crate) set: RigidBodySet,
    /// Last `Written` snapshot synchronized to each slot `(generation, written)`, used to diff
    /// raw compatibility mutations and to drive the debug full-scan verifier.
    pub(crate) written: Vec<Option<(u32, Written)>>,
}

#[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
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

/// Rapier's [`RigidBodySet`] with change tracking and lazy compatibility materialization for
/// `phys_v2` (ADR-15225, ADR-15468).
///
/// Dereferences to the rapier set for every read, materializing committed core state on demand
/// under `phys_v2`. Mutable accessors record the touched bodies and post a compatibility barrier;
/// untargeted mutable access (`iter_mut`, `&mut *bodies`) marks every body.
pub struct TrackedBodySet {
    #[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
    set: RigidBodySet,
    #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
    stale: Mutex<Option<CompatBodyStore>>,
    #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
    materialized: OnceLock<CompatBodyStore>,
    #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
    core: Option<V2Handle>,
    #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
    materializations: AtomicU64,
    changes: ChangeLog,
}

impl Default for TrackedBodySet {
    fn default() -> Self {
        Self::new()
    }
}

impl TrackedBodySet {
    /// An empty set.
    pub fn new() -> Self {
        #[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
        {
            Self {
                set: RigidBodySet::new(),
                changes: ChangeLog::default(),
            }
        }
        #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
        {
            let materialized = OnceLock::new();
            let _ = materialized.set(CompatBodyStore::default());
            Self {
                stale: Mutex::new(None),
                materialized,
                core: None,
                materializations: AtomicU64::new(0),
                changes: ChangeLog::default(),
            }
        }
    }

    /// Wires the authoritative core handle so reads and raw writes materialize lazily.
    #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
    pub(crate) fn attach_core(&mut self, core: V2Handle) {
        self.core = Some(core);
    }

    /// Marks the compatibility body view stale without copying or allocating.
    #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
    pub(crate) fn invalidate_compat(&mut self) {
        if let Some(store) = self.materialized.take() {
            *self.stale.get_mut().unwrap_or_else(|e| e.into_inner()) = Some(store);
        }
    }

    /// Number of times the compatibility body view has been materialized from core state.
    #[cfg(all(feature = "phys_v2", not(feature = "rapier"), test))]
    pub(crate) fn compat_materializations(&self) -> u64 {
        self.materializations.load(Ordering::Relaxed)
    }

    #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
    fn ensure_materialized(&self) -> &CompatBodyStore {
        self.materialized.get_or_init(|| {
            let mut guard = self.stale.lock().unwrap_or_else(|e| e.into_inner());
            let mut store = guard.take().unwrap_or_default();
            if let Some(core) = &self.core {
                let state = core.read();
                crate::backend::phys_v2::materialize_bodies(&state, &mut store, &self.changes);
                self.materializations.fetch_add(1, Ordering::Relaxed);
            }
            store
        })
    }

    #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
    fn ensure_materialized_mut(&mut self) -> &mut CompatBodyStore {
        if self.materialized.get().is_none() {
            let mut store = self
                .stale
                .get_mut()
                .unwrap_or_else(|e| e.into_inner())
                .take()
                .unwrap_or_default();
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
    #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
    fn record_raw_barrier(&self, body: Option<u32>) {
        if let Some(core) = &self.core {
            core.write().record_raw_barrier(body);
        }
    }

    /// Mutable access to the underlying compatibility store without materializing or recording.
    #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
    pub(crate) fn store_mut_untracked(&mut self) -> &mut CompatBodyStore {
        if let Some(store) = self.materialized.get_mut() {
            return store;
        }
        self.stale
            .get_mut()
            .unwrap_or_else(|e| e.into_inner())
            .get_or_insert_with(CompatBodyStore::default)
    }

    /// Reads the underlying compatibility store without triggering materialization.
    #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
    pub(crate) fn with_untracked<R>(&self, f: impl FnOnce(&CompatBodyStore) -> R) -> R {
        if let Some(store) = self.materialized.get() {
            return f(store);
        }
        let guard = self.stale.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(store) = guard.as_ref() {
            return f(store);
        }
        drop(guard);
        f(self.ensure_materialized())
    }

    /// [`RigidBodySet::get_mut`], materializing and recording the body as changed.
    #[inline]
    pub fn get_mut(&mut self, handle: RigidBodyHandle) -> Option<&mut RigidBody> {
        let index = handle.into_raw_parts().0;
        #[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
        {
            self.changes.mark(index);
            self.set.get_mut(handle)
        }
        #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
        {
            // Materialize before marking `index` so this body receives committed core state while
            // any previously edited body already in `self.changes` keeps its pending raw edits.
            let has = self.ensure_materialized_mut().set.contains(handle);
            self.changes.mark(index);
            if has {
                self.record_raw_barrier(Some(index));
            }
            self.ensure_materialized_mut().set.get_mut(handle)
        }
    }

    /// [`RigidBodySet::get_unknown_gen_mut`], materializing and recording the body as changed.
    #[inline]
    pub fn get_unknown_gen_mut(&mut self, index: u32) -> Option<(&mut RigidBody, RigidBodyHandle)> {
        #[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
        {
            self.changes.mark(index);
            self.set.get_unknown_gen_mut(index)
        }
        #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
        {
            let _ = self.ensure_materialized_mut();
            self.changes.mark(index);
            self.record_raw_barrier(Some(index));
            self.ensure_materialized_mut().set.get_unknown_gen_mut(index)
        }
    }

    /// [`RigidBodySet::get_pair_mut`], materializing and recording both bodies as changed.
    pub fn get_pair_mut(
        &mut self,
        handle1: RigidBodyHandle,
        handle2: RigidBodyHandle,
    ) -> (Option<&mut RigidBody>, Option<&mut RigidBody>) {
        let i1 = handle1.into_raw_parts().0;
        let i2 = handle2.into_raw_parts().0;
        #[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
        {
            self.changes.mark(i1);
            self.changes.mark(i2);
            self.set.get_pair_mut(handle1, handle2)
        }
        #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
        {
            let _ = self.ensure_materialized_mut();
            self.changes.mark(i1);
            self.changes.mark(i2);
            self.record_raw_barrier(Some(i1));
            self.record_raw_barrier(Some(i2));
            self.ensure_materialized_mut().set.get_pair_mut(handle1, handle2)
        }
    }

    /// [`RigidBodySet::iter_mut`]; every body is re-checked on the next `phys_v2` step.
    pub fn iter_mut(&mut self) -> impl Iterator<Item = (RigidBodyHandle, &mut RigidBody)> {
        #[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
        {
            self.changes.mark_all();
            self.set.iter_mut()
        }
        #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
        {
            let _ = self.ensure_materialized_mut();
            self.changes.mark_all();
            self.record_raw_barrier(None);
            self.ensure_materialized_mut().set.iter_mut()
        }
    }

    /// [`RigidBodySet::insert`], recording the new body.
    pub fn insert(&mut self, rb: impl Into<RigidBody>) -> RigidBodyHandle {
        #[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
        {
            let handle = self.set.insert(rb);
            self.changes.mark(handle.into_raw_parts().0);
            handle
        }
        #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
        {
            let rb = rb.into();
            let written = Written::of(&rb);
            let store = self.store_mut_untracked();
            let handle = store.set.insert(rb);
            store.set_written(handle, written);
            let index = handle.into_raw_parts().0;
            self.changes.mark(index);
            self.record_raw_barrier(Some(index));
            handle
        }
    }

    /// Facade-internal body insertion without materializing existing bodies or posting a raw
    /// barrier (the caller queues `FacadeMutation::InsertBody`).
    #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
    pub(crate) fn insert_for_facade(&mut self, rb: RigidBody) -> RigidBodyHandle {
        let written = Written::of(&rb);
        let store = self.store_mut_untracked();
        let handle = store.set.insert(rb);
        store.set_written(handle, written);
        handle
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
        #[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
        {
            if self.set.get(handle).is_some_and(|rb| rb.soft_body().is_some()) {
                self.changes.mark_all();
            }
            if !remove_attached_colliders && let Some(rb) = self.set.get(handle) {
                for &co in rb.colliders() {
                    colliders.orphan_changes.mark(co.into_raw_parts().0);
                }
            }
            self.changes.mark(handle.into_raw_parts().0);
            self.set.remove(
                handle,
                islands,
                &mut colliders.set,
                impulse_joints,
                multibody_joints,
                soft_bodies,
                remove_attached_colliders,
            )
        }
        #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
        {
            let index = handle.into_raw_parts().0;
            let is_soft = self
                .store_mut_untracked()
                .set
                .get(handle)
                .is_some_and(|rb| rb.soft_body().is_some());
            if is_soft {
                self.changes.mark_all();
                self.record_raw_barrier(None);
            } else {
                self.changes.mark(index);
                self.record_raw_barrier(Some(index));
            }
            let store = self.store_mut_untracked();
            if !remove_attached_colliders && let Some(rb) = store.set.get(handle) {
                for &co in rb.colliders() {
                    colliders.orphan_changes.mark(co.into_raw_parts().0);
                }
            }
            store.clear_written(handle);
            let colliders_set = colliders.untracked_mut();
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

    /// Facade-internal body removal without materializing existing bodies or posting a raw barrier
    /// (the caller queues `FacadeMutation::RemoveBody`).
    #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn remove_for_facade(
        &mut self,
        handle: RigidBodyHandle,
        islands: &mut IslandManager,
        colliders: &mut TrackedColliderSet,
        impulse_joints: &mut ImpulseJointSet,
        multibody_joints: &mut MultibodyJointSet,
        soft_bodies: &mut SoftBodySet,
        remove_attached_colliders: bool,
    ) -> Option<RigidBody> {
        let store = self.store_mut_untracked();
        if !remove_attached_colliders && let Some(rb) = store.set.get(handle) {
            for &co in rb.colliders() {
                colliders.orphan_changes.mark(co.into_raw_parts().0);
            }
        }
        store.clear_written(handle);
        let colliders_set = colliders.untracked_mut();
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

    /// The rapier set without materializing or recording anything: only for `phys_v2` internal
    /// bookkeeping (mass recomputation, planted untracked-write verification).
    #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
    #[inline]
    pub(crate) fn untracked_mut(&mut self) -> &mut RigidBodySet {
        &mut self.store_mut_untracked().set
    }

    /// The change log the next `phys_v2` step drains.
    #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
    #[inline]
    pub(crate) fn changes_mut(&mut self) -> &mut ChangeLog {
        &mut self.changes
    }

    /// Pending raw compatibility edits take precedence over the last committed core state.
    #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
    #[inline]
    pub(crate) fn has_pending_changes(&self) -> bool {
        self.changes.has_pending()
    }

    /// Whether `handle`'s slot (or all bodies) has a pending raw compatibility edit.
    #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
    #[inline]
    pub(crate) fn has_pending_change_for(&self, handle: RigidBodyHandle) -> bool {
        self.changes.contains(handle.into_raw_parts().0)
    }
}

impl Deref for TrackedBodySet {
    type Target = RigidBodySet;

    #[inline]
    fn deref(&self) -> &RigidBodySet {
        #[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
        {
            &self.set
        }
        #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
        {
            &self.ensure_materialized().set
        }
    }
}

impl DerefMut for TrackedBodySet {
    /// Untargeted mutable access: every body is re-checked on the next `phys_v2` step.
    #[inline]
    fn deref_mut(&mut self) -> &mut RigidBodySet {
        #[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
        {
            self.changes.mark_all();
            &mut self.set
        }
        #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
        {
            let _ = self.ensure_materialized_mut();
            self.changes.mark_all();
            self.record_raw_barrier(None);
            &mut self.ensure_materialized_mut().set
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
        #[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
        {
            self.changes.mark(index);
            &mut self.set[handle]
        }
        #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
        {
            let _ = self.ensure_materialized_mut();
            self.changes.mark(index);
            self.record_raw_barrier(Some(index));
            &mut self.ensure_materialized_mut().set[handle]
        }
    }
}

// ---------------------------------------------------------------------------
// Colliders
// ---------------------------------------------------------------------------

/// Rapier's [`ColliderSet`] with change tracking and lazy compatibility materialization for
/// `phys_v2` (ADR-15225, ADR-15468).
///
/// Dereferences to the rapier set for every read, materializing collider world poses from
/// committed core body poses on demand under `phys_v2`. Mutable accessors record the parent body
/// as changed and post a compatibility barrier; untargeted mutable access marks every body.
pub struct TrackedColliderSet {
    #[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
    set: ColliderSet,
    #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
    stale: Mutex<Option<ColliderSet>>,
    #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
    materialized: OnceLock<ColliderSet>,
    #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
    core: Option<V2Handle>,
    #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
    removed_for_bp: Mutex<Vec<ColliderHandle>>,
    #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
    materializations: AtomicU64,
    changes: ChangeLog,
    orphan_changes: ChangeLog,
}

impl Default for TrackedColliderSet {
    fn default() -> Self {
        Self::new()
    }
}

impl TrackedColliderSet {
    /// An empty set.
    pub fn new() -> Self {
        #[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
        {
            Self {
                set: ColliderSet::new(),
                changes: ChangeLog::default(),
                orphan_changes: ChangeLog::default(),
            }
        }
        #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
        {
            let materialized = OnceLock::new();
            let _ = materialized.set(ColliderSet::new());
            Self {
                stale: Mutex::new(None),
                materialized,
                core: None,
                removed_for_bp: Mutex::new(Vec::new()),
                materializations: AtomicU64::new(0),
                changes: ChangeLog::default(),
                orphan_changes: ChangeLog::default(),
            }
        }
    }

    /// Wires the authoritative core handle so reads materialize attached collider poses lazily.
    #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
    pub(crate) fn attach_core(&mut self, core: V2Handle) {
        self.core = Some(core);
    }

    /// Marks the compatibility collider view stale without copying or allocating.
    #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
    pub(crate) fn invalidate_compat(&mut self) {
        if let Some(set) = self.materialized.take() {
            *self.stale.get_mut().unwrap_or_else(|e| e.into_inner()) = Some(set);
        }
    }

    /// Number of times the compatibility collider view has been materialized from core state.
    #[cfg(all(feature = "phys_v2", not(feature = "rapier"), test))]
    pub(crate) fn compat_materializations(&self) -> u64 {
        self.materializations.load(Ordering::Relaxed)
    }

    /// Drains collider handles removed since the last compatibility broad-phase refresh.
    #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
    pub(crate) fn drain_removed_for_bp(&self, out: &mut Vec<ColliderHandle>) {
        let mut guard = self.removed_for_bp.lock().unwrap_or_else(|e| e.into_inner());
        out.append(&mut *guard);
    }

    #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
    fn ensure_materialized(&self) -> &ColliderSet {
        self.materialized.get_or_init(|| {
            let mut guard = self.stale.lock().unwrap_or_else(|e| e.into_inner());
            let mut set = guard.take().unwrap_or_default();
            if let Some(core) = &self.core {
                let state = core.read();
                let mut removed = self.removed_for_bp.lock().unwrap_or_else(|e| e.into_inner());
                crate::backend::phys_v2::materialize_colliders(&state, &mut set, &mut removed);
                self.materializations.fetch_add(1, Ordering::Relaxed);
            }
            set
        })
    }

    #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
    fn ensure_materialized_mut(&mut self) -> &mut ColliderSet {
        if self.materialized.get().is_none() {
            let mut set = self
                .stale
                .get_mut()
                .unwrap_or_else(|e| e.into_inner())
                .take()
                .unwrap_or_default();
            if let Some(core) = &self.core {
                let state = core.read();
                let mut removed = self.removed_for_bp.lock().unwrap_or_else(|e| e.into_inner());
                crate::backend::phys_v2::materialize_colliders(&state, &mut set, &mut removed);
                self.materializations.fetch_add(1, Ordering::Relaxed);
            }
            let _ = self.materialized.set(set);
        }
        self.materialized
            .get_mut()
            .expect("materialized collider set initialized")
    }

    #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
    fn record_raw_barrier(&self, body: Option<u32>) {
        if let Some(core) = &self.core {
            let mut state = core.write();
            state.record_raw_barrier(body);
            state.mark_colliders_meta_dirty();
            state.mark_query_index_dirty();
        }
    }

    /// Pending raw compatibility edits on colliders.
    #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
    #[inline]
    pub(crate) fn has_pending_changes(&self) -> bool {
        self.changes.has_pending()
    }

    /// Reads the underlying collider set without triggering world-pose materialization (safe for
    /// static metadata: shape, local offset, parent, role, groups, event flags).
    #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
    pub(crate) fn with_untracked<R>(&self, f: impl FnOnce(&ColliderSet) -> R) -> R {
        if let Some(set) = self.materialized.get() {
            return f(set);
        }
        let guard = self.stale.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(set) = guard.as_ref() {
            return f(set);
        }
        drop(guard);
        f(self.ensure_materialized())
    }

    /// Records the parent body of collider `handle`, or the collider itself when it has no parent.
    #[inline]
    fn mark_parent_of(&mut self, handle: ColliderHandle) {
        #[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
        {
            if let Some(collider) = self.set.get(handle) {
                if let Some(parent) = collider.parent() {
                    self.changes.mark(parent.into_raw_parts().0);
                } else {
                    self.orphan_changes.mark(handle.into_raw_parts().0);
                }
            }
        }
        #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
        {
            let parent = self
                .untracked_mut()
                .get(handle)
                .map(|co| co.parent().map(|p| p.into_raw_parts().0));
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
        self.mark_parent_of(handle);
        #[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
        {
            self.set.get_mut(handle)
        }
        #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
        {
            self.ensure_materialized_mut().get_mut(handle)
        }
    }

    /// [`ColliderSet::get_unknown_gen_mut`], recording the collider's parent body (or the
    /// parentless collider itself) as changed.
    pub fn get_unknown_gen_mut(&mut self, index: u32) -> Option<(&mut Collider, ColliderHandle)> {
        #[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
        {
            let (collider, handle) = self.set.get_unknown_gen_mut(index)?;
            if let Some(parent) = collider.parent() {
                self.changes.mark(parent.into_raw_parts().0);
            } else {
                self.orphan_changes.mark(handle.into_raw_parts().0);
            }
            Some((collider, handle))
        }
        #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
        {
            let found = self
                .untracked_mut()
                .get_unknown_gen(index)
                .map(|(co, _)| co.parent().map(|p| p.into_raw_parts().0));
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
            self.ensure_materialized_mut().get_unknown_gen_mut(index)
        }
    }

    /// [`ColliderSet::get_pair_mut`], recording both colliders' parent bodies (or parentless
    /// colliders) as changed.
    pub fn get_pair_mut(
        &mut self,
        handle1: ColliderHandle,
        handle2: ColliderHandle,
    ) -> (Option<&mut Collider>, Option<&mut Collider>) {
        self.mark_parent_of(handle1);
        self.mark_parent_of(handle2);
        #[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
        {
            self.set.get_pair_mut(handle1, handle2)
        }
        #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
        {
            self.ensure_materialized_mut().get_pair_mut(handle1, handle2)
        }
    }

    /// [`ColliderSet::iter_mut`]; every body and parentless collider is re-checked on the next
    /// `phys_v2` step.
    pub fn iter_mut(&mut self) -> impl Iterator<Item = (ColliderHandle, &mut Collider)> {
        self.changes.mark_all();
        self.orphan_changes.mark_all();
        #[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
        {
            self.set.iter_mut()
        }
        #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
        {
            self.record_raw_barrier(None);
            self.ensure_materialized_mut().iter_mut()
        }
    }

    /// [`ColliderSet::iter_enabled_mut`]; every body and parentless collider is re-checked on the
    /// next `phys_v2` step.
    pub fn iter_enabled_mut(&mut self) -> impl Iterator<Item = (ColliderHandle, &mut Collider)> {
        self.changes.mark_all();
        self.orphan_changes.mark_all();
        #[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
        {
            self.set.iter_enabled_mut()
        }
        #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
        {
            self.record_raw_barrier(None);
            self.ensure_materialized_mut().iter_enabled_mut()
        }
    }

    /// [`ColliderSet::insert`], recording the new parentless collider as changed.
    pub fn insert(&mut self, coll: impl Into<Collider>) -> ColliderHandle {
        #[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
        {
            let handle = self.set.insert(coll);
            self.orphan_changes.mark(handle.into_raw_parts().0);
            handle
        }
        #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
        {
            if let Some(core) = &self.core {
                let mut state = core.write();
                state.mark_colliders_meta_dirty();
                state.mark_query_index_dirty();
            }
            let handle = self.untracked_mut().insert(coll);
            self.orphan_changes.mark(handle.into_raw_parts().0);
            handle
        }
    }

    /// [`ColliderSet::insert_with_parent`], recording the parent body as changed.
    pub fn insert_with_parent(
        &mut self,
        coll: impl Into<Collider>,
        parent_handle: RigidBodyHandle,
        bodies: &mut TrackedBodySet,
    ) -> ColliderHandle {
        let index = parent_handle.into_raw_parts().0;
        self.changes.mark(index);
        #[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
        {
            self.set.insert_with_parent(coll, parent_handle, &mut bodies.set)
        }
        #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
        {
            self.record_raw_barrier(Some(index));
            self.untracked_mut()
                .insert_with_parent(coll, parent_handle, bodies.untracked_mut())
        }
    }

    /// Facade-internal collider insertion without materializing or posting a raw barrier (the
    /// caller queues `FacadeMutation::AttachCollider`).
    #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
    pub(crate) fn insert_with_parent_for_facade(
        &mut self,
        coll: Collider,
        parent_handle: RigidBodyHandle,
        bodies: &mut TrackedBodySet,
    ) -> ColliderHandle {
        self.untracked_mut()
            .insert_with_parent(coll, parent_handle, bodies.untracked_mut())
    }

    /// [`ColliderSet::set_parent`], recording the old and the new parent body (or the collider
    /// itself when leaving or entering the parentless state) as changed.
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
            #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
            self.record_raw_barrier(Some(index));
        } else {
            self.orphan_changes.mark(handle.into_raw_parts().0);
        }
        #[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
        {
            self.set.set_parent(handle, new_parent_handle, &mut bodies.set);
        }
        #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
        {
            self.untracked_mut()
                .set_parent(handle, new_parent_handle, bodies.untracked_mut());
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
        #[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
        {
            self.set
                .remove(handle, islands, &mut bodies.set, soft_bodies, wake_up)
        }
        #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
        {
            self.removed_for_bp
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(handle);
            self.untracked_mut()
                .remove(handle, islands, bodies.untracked_mut(), soft_bodies, wake_up)
        }
    }

    /// Facade-internal collider removal without materializing or posting a raw barrier (the
    /// caller queues `FacadeMutation::RemoveCollider`).
    #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
    pub(crate) fn remove_for_facade(
        &mut self,
        handle: ColliderHandle,
        islands: &mut IslandManager,
        bodies: &mut TrackedBodySet,
        soft_bodies: &mut SoftBodySet,
        wake_up: bool,
    ) -> Option<Collider> {
        self.removed_for_bp
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(handle);
        self.untracked_mut()
            .remove(handle, islands, bodies.untracked_mut(), soft_bodies, wake_up)
    }

    /// The rapier set without materializing or recording anything.
    #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
    #[inline]
    pub(crate) fn untracked_mut(&mut self) -> &mut ColliderSet {
        if let Some(set) = self.materialized.get_mut() {
            return set;
        }
        self.stale
            .get_mut()
            .unwrap_or_else(|e| e.into_inner())
            .get_or_insert_with(ColliderSet::new)
    }

    /// The parent-body change log the next `phys_v2` step drains.
    #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
    #[inline]
    pub(crate) fn changes_mut(&mut self) -> &mut ChangeLog {
        &mut self.changes
    }

    /// The parentless-collider change log the next `phys_v2` step drains.
    #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
    #[inline]
    pub(crate) fn orphan_changes_mut(&mut self) -> &mut ChangeLog {
        &mut self.orphan_changes
    }
}

impl Deref for TrackedColliderSet {
    type Target = ColliderSet;

    #[inline]
    fn deref(&self) -> &ColliderSet {
        #[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
        {
            &self.set
        }
        #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
        {
            self.ensure_materialized()
        }
    }
}

impl DerefMut for TrackedColliderSet {
    /// Untargeted mutable access: every body and parentless collider is re-checked on the next
    /// `phys_v2` step.
    #[inline]
    fn deref_mut(&mut self) -> &mut ColliderSet {
        self.changes.mark_all();
        self.orphan_changes.mark_all();
        #[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
        {
            &mut self.set
        }
        #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
        {
            self.record_raw_barrier(None);
            self.ensure_materialized_mut()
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
        self.mark_parent_of(handle);
        #[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
        {
            &mut self.set[handle]
        }
        #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
        {
            &mut self.ensure_materialized_mut()[handle]
        }
    }
}

// ---------------------------------------------------------------------------
// Islands
// ---------------------------------------------------------------------------

/// Lazily materialized island view derived from committed core state under `phys_v2`.
#[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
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
    #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
    view: OnceLock<CompatIslandView>,
    #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
    core: Option<V2Handle>,
    #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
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
            #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
            view: OnceLock::new(),
            #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
            core: self.core.clone(),
            #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
            materializations: AtomicU64::new(0),
        }
    }
}

impl TrackedIslandManager {
    /// An empty island manager.
    pub fn new() -> Self {
        Self {
            inner: IslandManager::new(),
            #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
            view: OnceLock::new(),
            #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
            core: None,
            #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
            materializations: AtomicU64::new(0),
        }
    }

    /// Wires the authoritative core handle so active-body queries materialize lazily.
    #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
    pub(crate) fn attach_core(&mut self, core: V2Handle) {
        self.core = Some(core);
    }

    /// Marks the cached core island view stale without allocating.
    #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
    pub(crate) fn invalidate_compat(&mut self) {
        let _ = self.view.take();
    }

    /// Number of times the compatibility island view has been materialized from core state.
    #[cfg(all(feature = "phys_v2", not(feature = "rapier"), test))]
    pub(crate) fn compat_materializations(&self) -> u64 {
        self.materializations.load(Ordering::Relaxed)
    }

    #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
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
        #[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
        {
            Box::new(self.inner.active_bodies())
        }
        #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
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
        #[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
        {
            self.inner.num_active_bodies()
        }
        #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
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
        #[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
        {
            self.inner.persistent_island_of(bodies, handle)
        }
        #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
        {
            if let Some(view) = self.ensure_view() {
                view.islands.get(&handle).copied()
            } else {
                self.inner.persistent_island_of(bodies, handle)
            }
        }
    }

    /// Wakes `handle` in the island manager (and records a raw wake barrier under `phys_v2`).
    pub fn wake_up(&mut self, bodies: &mut RigidBodySet, handle: RigidBodyHandle, strong: bool) {
        self.inner.wake_up(bodies, handle, strong);
        #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
        {
            let _ = self.view.take();
            if let Some(core) = &self.core {
                core.write().record_raw_barrier(Some(handle.into_raw_parts().0));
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
        #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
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
    #[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
    inner: BroadPhaseBvh,
    #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
    stale: Mutex<Option<BroadPhaseBvh>>,
    #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
    materialized: OnceLock<BroadPhaseBvh>,
    #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
    materializations: AtomicU64,
}

impl Default for TrackedBroadPhase {
    fn default() -> Self {
        Self::new()
    }
}

impl Clone for TrackedBroadPhase {
    fn clone(&self) -> Self {
        #[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
        {
            Self {
                inner: self.inner.clone(),
            }
        }
        #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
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
        #[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
        {
            Self {
                inner: BroadPhaseBvh::new(),
            }
        }
        #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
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
    #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
    pub(crate) fn invalidate_compat(&mut self) {
        if let Some(bp) = self.materialized.take() {
            *self.stale.get_mut().unwrap_or_else(|e| e.into_inner()) = Some(bp);
        }
    }

    /// Number of times the compatibility broad-phase tree has been refreshed on demand.
    #[cfg(all(feature = "phys_v2", not(feature = "rapier"), test))]
    pub(crate) fn compat_materializations(&self) -> u64 {
        self.materializations.load(Ordering::Relaxed)
    }

    /// Refreshes rapier's broad-phase tree on demand for an explicit compatibility query pipeline.
    #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
    pub(crate) fn ensure_materialized(
        &self,
        bodies: &RigidBodySet,
        colliders: &TrackedColliderSet,
    ) -> &BroadPhaseBvh {
        let colliders_ref: &ColliderSet = colliders;
        self.materialized.get_or_init(|| {
            let mut guard = self.stale.lock().unwrap_or_else(|e| e.into_inner());
            let mut bp = guard.take().unwrap_or_default();
            let mut removed = Vec::new();
            colliders.drain_removed_for_bp(&mut removed);
            let modified: Vec<ColliderHandle> = colliders_ref.iter().map(|(h, _)| h).collect();
            let params = rapier3d::dynamics::IntegrationParameters::default();
            let mut events = Vec::new();
            bp.update(&params, colliders_ref, bodies, &modified, &removed, &mut events);
            self.materializations.fetch_add(1, Ordering::Relaxed);
            bp
        })
    }

    /// Mutable reference to the materialized compatibility broad-phase tree (refreshes first).
    #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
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
        #[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
        {
            &self.inner
        }
        #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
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
        #[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
        {
            &mut self.inner
        }
        #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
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

#[cfg(all(test, feature = "phys_v2", not(feature = "rapier")))]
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
}
