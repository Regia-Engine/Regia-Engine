// SPDX-License-Identifier: MPL-2.0
//! Local → global transform and visibility propagation (`docs/specs/14-scene-and-framework.md` A1).
//!
//! Runs as an exclusive system in `PostUpdate/TransformPropagate`. The walk visits only **dirty
//! subtrees**: an entity's [`crate::GlobalTransform`] is recomputed when its own
//! [`crate::Transform`] or [`Visibility`] changed (or it was (re)parented or detached) since the
//! last run, or when its parent was recomputed; ancestors of dirty entities are flagged
//! *subtree-dirty* so the descent from the roots reaches them without recomputing them. A root
//! that is already resolved and whose subtree is clean is not visited, and a clean entity on a
//! dirty path reuses its `GlobalTransform` instead of building another affine. Ancestor marking
//! walks the cached parent up from each changed entity and stops at the first ancestor already
//! flagged, so the marking cost is proportional to the changed paths, not the tree.
//!
//! The tracked set is every entity with a `Transform`, every entity that only links the
//! hierarchy (`ChildOf` without a `Transform` — grouping nodes; reparenting one silently changes
//! its whole subtree's world transforms) and every unparented entity with a `Visibility` (its
//! visibility is inherited by its children). The cache keeps a per-entity snapshot of each tracked
//! entity's `Transform`, `Visibility` and `ChildOf`; an entity is dirty when its current values
//! differ from that snapshot. [`PropagationMode`] chooses which entities are compared:
//!
//! - [`PropagationMode::Snapshot`] (the default) compares every tracked entity that is not
//!   [`Static`] each run, read from cached queries. Writes that move no change tick
//!   (`Mut::bypass_change_detection`) are still seen. The comparison is a handful of float ops
//!   per entity, but it touches the whole non-static world every frame.
//! - [`PropagationMode::ChangeTicks`] compares only the entities whose `Transform`, `Visibility`,
//!   `ChildOf` or `Static` change tick moved since the previous run, plus the entities that lost
//!   one of those components. The cost of the diff follows what changed, not the world; a write
//!   through `bypass_change_detection` is not seen in this mode.
//!
//! In both modes a [`Static`] entity is compared only when one of its change ticks moved, so an
//! immobile subtree costs no per-frame reads. It is still recomputed when an ancestor moves.
//! Change ticks come from a cached `SystemState`, which advances its own run tick on every call,
//! so they behave the same inside App schedules and when the system is called directly (tests,
//! tools).
//!
//! A *propagation root* is a tracked entity whose parent is absent or untracked (a bare entity
//! with neither `Transform`, `ChildOf` nor `Visibility`); everything else is reached by descending
//! from its root, exactly once. Descendants without their own `Transform` pass the parent frame
//! through unchanged and still receive a `GlobalTransform` (inserted on first visit), so every
//! entity under a root has a queryable world pose. A `ChildOf` cycle (which bevy does not prevent)
//! has no root, so its entities are never visited: propagation cannot loop on a malformed
//! hierarchy, and the hierarchy helpers in [`crate::hierarchy`] refuse to create one.
//!
//! The walk and the settle pass reach [`Disabled`] entities: an enabled descendant of a disabled
//! entity still follows its ancestors, and the disabled entity itself is current when it is enabled
//! again.
//!
//! [`PreviousGlobalTransform`] holds the `GlobalTransform` of the previous run: a recomputed
//! entity gets the value from before the run, and an entity recomputed in the previous run but not
//! in this one catches up to its (unchanged) current value, so a body that stops moving reports
//! zero motion from the next frame on.
//!
//! The default is the serial walk. A host that opts in through [`PropagationParallelConfig`]
//! (`max_workers` of `None` or more than one) gets the batched walk (ADR-16261, ADR-16442): when
//! at least [`PropagationParallelConfig::min_dirty_roots`] independent propagation roots need work,
//! the walked node count is at least [`PropagationParallelConfig::min_nodes`], and the task pool
//! has more than one thread, dirty roots are packed into chunks of roughly equal descendant
//! count. Each worker computes one chunk, parent before child, into a contiguous affine buffer.
//! The calling thread writes that buffer back. Every propagation root owns a disjoint descendant
//! tree (each entity carries at most one `ChildOf`), so the values match the serial walk for any
//! worker count. Scratch buffers live in [`PropagationCache`] and are reused without steady-state
//! allocations.

use regia_core::math::Affine3A;
use regia_core::profiling::TaskFlameContext;
use regia_core::tasks::{ComputePool, TaskPool};
use regia_ecs::ecs::entity_disabling::Disabled;
use regia_ecs::ecs::query::Allow;
use regia_ecs::ecs::system::SystemState;
use regia_ecs::prelude::*;

use crate::components::{InheritedVisibility, Static, Visibility};
use crate::transform::{GlobalTransform, PreviousGlobalTransform, Transform};

/// Flag: the entity's own transform, visibility or parent link changed this run.
const SELF_DIRTY: u8 = 0b001;
/// Flag: the entity or something below it needs a visit.
const SUBTREE_DIRTY: u8 = 0b010;
/// Flag: the entity's global transform was recomputed during this run's walk.
const RECOMPUTED: u8 = 0b100;

/// Minimum number of dirty or unresolved propagation roots required before a host that opts in to
/// the parallel walk dispatches subtree walks across the compute task pool (ADR-16261).
///
/// The parallel walk is opt-in: [`PropagationParallelConfig::default`] caps the walk at one worker,
/// so this threshold only applies to a config whose `max_workers` is `None` or greater than one.
pub const DEFAULT_PARALLEL_MIN_ROOTS: usize = 16;

/// Minimum walked-node count before an opted-in parallel walk leaves the calling thread (ADR-16442).
///
/// The count is the nodes the dirty subtrees will visit, which is the descendant count when a
/// moved root dirties its whole tree. Below this the pool join costs more than the chunked
/// multiply saves, so the walk stays serial even when [`DEFAULT_PARALLEL_MIN_ROOTS`] is met.
pub const DEFAULT_PARALLEL_MIN_NODES: usize = 512;

/// How [`propagate_transforms`] finds the entities whose transform, visibility or parent link
/// changed. Insert it as a resource to choose; without one the system uses
/// [`PropagationMode::Snapshot`]. Both modes produce the same `GlobalTransform`,
/// `InheritedVisibility` and `PreviousGlobalTransform` values for the same edits.
#[derive(Resource, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PropagationMode {
    /// Compare every non-[`Static`] tracked entity with its snapshot each run. Sees every write,
    /// including ones made through `Mut::bypass_change_detection`.
    #[default]
    Snapshot,
    /// Compare only entities whose change ticks moved since the previous run (and entities that
    /// lost a tracked component). The per-run cost follows the number of changed entities. Every
    /// writer of `Transform`, `Visibility` or `ChildOf` must go through change detection: a write
    /// through `Mut::bypass_change_detection` is not propagated in this mode.
    ChangeTicks,
}

/// Controls parallel root-subtree dispatch in [`propagate_transforms`] (ADR-16261).
///
/// Insert as a resource to override the defaults. Without one, [`propagate_transforms`] uses
/// [`PropagationParallelConfig::default`], which is the serial walk (`max_workers: Some(1)`).
///
/// The parallel walk is opt-in. Dirty roots are packed into contiguous chunks by how many nodes
/// each subtree will visit, and each worker writes affines into its own slice of one buffer. The
/// calling thread writes that buffer into components. A host opts in with
/// `PropagationParallelConfig { min_dirty_roots: DEFAULT_PARALLEL_MIN_ROOTS, min_nodes: DEFAULT_PARALLEL_MIN_NODES, max_workers: None }`
/// (or `Some(n)`). The output is bit-equal to the serial walk for any worker count.
#[derive(Resource, Clone, Copy, Debug, PartialEq, Eq)]
pub struct PropagationParallelConfig {
    /// Minimum number of dirty or unresolved propagation roots required before dispatching
    /// subtree walks across the compute task pool. Below this threshold the calling thread walks
    /// the dirty roots directly without task-pool overhead.
    pub min_dirty_roots: usize,
    /// Minimum number of nodes the dirty subtrees will visit before the walk leaves the calling
    /// thread. [`DEFAULT_PARALLEL_MIN_NODES`] is the default. `1` dispatches whenever
    /// [`Self::min_dirty_roots`] and the worker count allow it.
    pub min_nodes: usize,
    /// Optional upper bound on the number of worker tasks used for parallel subtree walks
    /// (including the calling thread). `None` uses the task pool's thread count; `Some(1)` (the
    /// default) forces the single-threaded path.
    pub max_workers: Option<usize>,
}

impl Default for PropagationParallelConfig {
    /// The serial walk: one worker. The root and node thresholds keep their documented values so a
    /// host that only raises `max_workers` gets both gates.
    fn default() -> Self {
        Self {
            min_dirty_roots: DEFAULT_PARALLEL_MIN_ROOTS,
            min_nodes: DEFAULT_PARALLEL_MIN_NODES,
            max_workers: Some(1),
        }
    }
}

/// What a tracked entity looked like in the previous run. `transform` is `None` for
/// transform-less hierarchy links and visibility-only entities.
#[derive(Clone, Copy, PartialEq)]
struct Tracked {
    transform: Option<Transform>,
    visibility: Option<Visibility>,
    parent: Option<Entity>,
}

/// One tracked entity in the cache.
#[derive(Clone, Copy)]
struct Entry {
    /// The values the previous comparison saw.
    snapshot: Tracked,
    /// The run that last compared this entity.
    seen: u32,
    /// A walk has already produced its global (or its inherited visibility, for a
    /// visibility-only root). Not part of the change comparison.
    resolved: bool,
    /// The entity carried [`Static`] when last compared, so the snapshot scan skips it and only
    /// its change ticks or a removal bring it back. Not part of the change comparison: adding the
    /// marker does not move the entity.
    is_static: bool,
}

/// One slot in the dense entity-indexed tracked table. Storing the full [`Entity`] guards against
/// recycled entity indices across generations without hashing.
#[derive(Clone, Copy)]
struct TrackedSlot {
    entity: Entity,
    entry: Entry,
}

/// Dense entity-indexed replacement for `HashMap<Entity, Entry>`, giving O(1) array indexing
/// without per-lookup hashing and O(tracked) pruning in Snapshot mode.
#[derive(Default)]
struct TrackedTable {
    slots: Vec<Option<TrackedSlot>>,
    live: Vec<Entity>,
    live_pos: Vec<u32>,
    /// A parent link was added, removed or retargeted since the child index was built.
    topology_dirty: bool,
}

impl TrackedTable {
    #[inline]
    fn get(&self, entity: Entity) -> Option<&Entry> {
        let idx = entity.index_u32() as usize;
        self.slots
            .get(idx)
            .and_then(Option::as_ref)
            .filter(|slot| slot.entity == entity)
            .map(|slot| &slot.entry)
    }

    #[inline]
    fn get_mut(&mut self, entity: Entity) -> Option<&mut Entry> {
        let idx = entity.index_u32() as usize;
        self.slots
            .get_mut(idx)
            .and_then(Option::as_mut)
            .filter(|slot| slot.entity == entity)
            .map(|slot| &mut slot.entry)
    }

    #[inline]
    fn contains(&self, entity: Entity) -> bool {
        self.get(entity).is_some()
    }

    #[inline]
    fn is_resolved(&self, entity: Entity) -> bool {
        self.get(entity).is_none_or(|entry| entry.resolved)
    }

    fn upsert(&mut self, entity: Entity, current: Tracked, run: u32, is_static: bool) -> bool {
        let idx = entity.index_u32() as usize;
        if idx >= self.slots.len() {
            let new_len = idx + 1;
            self.slots.resize(new_len, None);
            self.live_pos.resize(new_len, u32::MAX);
        }
        match &mut self.slots[idx] {
            Some(slot) if slot.entity == entity => {
                let differs = slot.entry.snapshot != current;
                if slot.entry.snapshot.parent != current.parent {
                    self.topology_dirty = true;
                }
                // Equal floats can have different bits (+0/-0). Keep the actual snapshot even
                // when that equality does not trigger a propagation walk.
                slot.entry.snapshot = current;
                slot.entry.seen = run;
                slot.entry.is_static = is_static;
                if differs {
                    slot.entry.resolved = false;
                }
                differs
            }
            slot_opt => {
                let pos = self.live_pos[idx] as usize;
                if let Some(old_slot) = slot_opt
                    && pos < self.live.len()
                    && self.live[pos] == old_slot.entity
                {
                    self.live[pos] = entity;
                } else {
                    let new_pos = self.live.len() as u32;
                    self.live.push(entity);
                    self.live_pos[idx] = new_pos;
                }
                *slot_opt = Some(TrackedSlot {
                    entity,
                    entry: Entry {
                        snapshot: current,
                        seen: run,
                        resolved: false,
                        is_static,
                    },
                });
                self.topology_dirty = true;
                true
            }
        }
    }

    fn remove(&mut self, entity: Entity) -> bool {
        let idx = entity.index_u32() as usize;
        let Some(slot) = self.slots.get_mut(idx) else {
            return false;
        };
        if !slot.is_some_and(|s| s.entity == entity) {
            return false;
        }
        self.topology_dirty = true;
        *slot = None;
        let pos = self.live_pos[idx] as usize;
        self.live_pos[idx] = u32::MAX;
        if pos < self.live.len() && self.live[pos] == entity {
            self.live.swap_remove(pos);
            if let Some(&moved) = self.live.get(pos) {
                self.live_pos[moved.index_u32() as usize] = pos as u32;
            }
        }
        true
    }

    fn retain_seen_or_static(&mut self, run: u32, left: &mut Vec<Entity>) {
        let mut i = 0;
        while i < self.live.len() {
            let entity = self.live[i];
            let idx = entity.index_u32() as usize;
            let keep = self.slots[idx]
                .as_ref()
                .is_some_and(|s| s.entity == entity && (s.entry.seen == run || s.entry.is_static));
            if keep {
                i += 1;
            } else {
                self.topology_dirty = true;
                left.push(entity);
                self.slots[idx] = None;
                self.live_pos[idx] = u32::MAX;
                self.live.swap_remove(i);
                if let Some(&moved) = self.live.get(i) {
                    self.live_pos[moved.index_u32() as usize] = i as u32;
                }
            }
        }
    }
}

/// The parent frame a child inherits during the walk.
#[derive(Clone, Copy)]
struct Frame {
    affine: Affine3A,
    recomputed: bool,
    visible: bool,
}

// `Allow<Disabled>` lifts the default query filter that hides disabled entities. Skipping one would
// also drop its enabled descendants from the walk, or turn them into roots.
type TransformState = QueryState<
    (
        Entity,
        &'static Transform,
        Option<&'static Visibility>,
        Option<&'static ChildOf>,
    ),
    (Without<Static>, Allow<Disabled>),
>;
type LinkState = QueryState<
    (Entity, &'static ChildOf, Option<&'static Visibility>),
    (Without<Transform>, Without<Static>, Allow<Disabled>),
>;
type VisibilityRootState = QueryState<
    (Entity, &'static Visibility),
    (
        Without<Transform>,
        Without<ChildOf>,
        Without<Static>,
        Allow<Disabled>,
    ),
>;
type ReadTrackedState = QueryState<
    (
        Option<&'static Transform>,
        Option<&'static Visibility>,
        Option<&'static ChildOf>,
        Has<Static>,
    ),
    Allow<Disabled>,
>;

type WalkReadState = QueryState<
    (
        Option<&'static Transform>,
        Option<&'static ChildOf>,
        Option<&'static GlobalTransform>,
        Option<&'static Visibility>,
        Option<&'static InheritedVisibility>,
        Option<&'static Children>,
    ),
    Allow<Disabled>,
>;

type WalkWriteState = QueryState<
    (
        Option<&'static mut GlobalTransform>,
        Option<&'static mut PreviousGlobalTransform>,
        Option<&'static mut InheritedVisibility>,
    ),
    Allow<Disabled>,
>;

type SerialWalkState = QueryState<
    (
        Option<&'static Transform>,
        Option<&'static ChildOf>,
        Option<&'static mut GlobalTransform>,
        Option<&'static mut PreviousGlobalTransform>,
        Option<&'static Visibility>,
        Option<&'static mut InheritedVisibility>,
        Option<&'static Children>,
    ),
    Allow<Disabled>,
>;

type SettleState =
    QueryState<(&'static GlobalTransform, &'static mut PreviousGlobalTransform), Allow<Disabled>>;

/// The edits the tick-based comparison looks for. `Changed<Static>` also matches an added marker,
/// which takes the entity out of the snapshot scan.
type ChangeFilter = Or<(
    Changed<Transform>,
    Changed<Visibility>,
    Changed<ChildOf>,
    Changed<Static>,
)>;

/// Tick-based change sources: every changed entity (ChangeTicks mode), changed `Static` entities
/// (Snapshot mode), and the removals that can take an entity out of the tracked set.
///
/// `Allow<Disabled>` for the reason above, and because the run after the edit is the only one that
/// sees it: enabling the entity later moves none of these ticks.
type ChangeParams = (
    Query<'static, 'static, Entity, (ChangeFilter, Allow<Disabled>)>,
    Query<'static, 'static, Entity, (With<Static>, ChangeFilter, Allow<Disabled>)>,
    RemovedComponents<'static, 'static, Transform>,
    RemovedComponents<'static, 'static, Visibility>,
    RemovedComponents<'static, 'static, ChildOf>,
    RemovedComponents<'static, 'static, Static>,
);

impl Frame {
    const ROOT: Self = Self {
        affine: Affine3A::IDENTITY,
        recomputed: false,
        visible: true,
    };
}

/// Per-entity walk flags of one run, indexed densely by `Entity::index_u32()` with an order list
/// so clearing scales with the dirty set and root order is independent of hash iteration.
#[derive(Default)]
struct DirtyTable {
    flags: Vec<u8>,
    entities: Vec<Entity>,
    order: Vec<Entity>,
}

impl DirtyTable {
    fn clear(&mut self) {
        for entity in self.order.drain(..) {
            let idx = entity.index_u32() as usize;
            if let Some(flag) = self.flags.get_mut(idx) {
                *flag = 0;
            }
        }
    }

    #[inline]
    fn bits(&self, entity: Entity) -> u8 {
        let idx = entity.index_u32() as usize;
        match self.flags.get(idx).copied() {
            Some(bits) if bits != 0 && self.entities[idx] == entity => bits,
            _ => 0,
        }
    }

    #[inline]
    fn mark(&mut self, entity: Entity, bits: u8) -> u8 {
        let idx = entity.index_u32() as usize;
        if idx >= self.flags.len() {
            let new_len = idx + 1;
            self.flags.resize(new_len, 0);
            self.entities.resize(new_len, Entity::PLACEHOLDER);
        }
        // A slot still flagged for an older generation of this index is taken over: the new
        // entity joins `order` (so root discovery sees it) and the stale entry reads as clean.
        let prev = if self.flags[idx] != 0 && self.entities[idx] == entity {
            self.flags[idx]
        } else {
            self.order.push(entity);
            self.entities[idx] = entity;
            0
        };
        self.flags[idx] = prev | bits;
        prev
    }
}

/// One visited node in the contiguous walk buffer (ADR-16442). `stored` is the local affine when
/// `FLAT_PASS` is clear and the node has a transform, the world affine already on the entity
/// when `FLAT_PASS` is set, and unused otherwise. `parent` is the index of the parent node in
/// the same buffer, or `u32::MAX` for a propagation root.
#[derive(Clone, Copy)]
struct FlatNode {
    entity: Entity,
    parent: u32,
    stored: Affine3A,
    flags: u8,
    root_order: u32,
}

/// Forward the affine already stored on the node instead of `parent * local`.
const FLAT_PASS: u8 = 0b0000_0001;
/// `stored` is a local affine to multiply by the parent.
const FLAT_HAS_TRANSFORM: u8 = 0b0000_0010;
/// Write `GlobalTransform` and `PreviousGlobalTransform` for this node.
const FLAT_RECOMPUTE: u8 = 0b0000_0100;
/// Resolved visibility bit to compare with `InheritedVisibility`.
const FLAT_VISIBLE: u8 = 0b0000_1000;
/// The node is in the transform hierarchy and needs a `GlobalTransform`.
const FLAT_IN_HIERARCHY: u8 = 0b0001_0000;
/// The node is in the tracked table, so the walk marks it resolved.
const FLAT_TRACKED: u8 = 0b0010_0000;

/// `0` is the serial walk. `1` is the contiguous chunked walk.
const PATH_SERIAL: u8 = 0;
const PATH_BATCHED: u8 = 1;

/// Counters of the last propagation run, for perf tests and diagnostics: how much of the world
/// the dirty-subtree walk touched. Deterministic (no timing), so tests can assert on them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PropagationStats {
    /// Entities compared with their snapshot this run: the snapshot scan plus the entities read
    /// for a moved change tick or a removal.
    pub tracked: usize,
    /// Entities whose transform, visibility or parent link changed since the previous run.
    pub changed: usize,
    /// Propagation roots: in Snapshot mode every root of the scanned set plus each dirty
    /// [`Static`] root, in ChangeTicks mode the dirty roots the walk started from.
    pub roots: usize,
    /// Entities the walk visited (roots plus every descent into a dirty subtree).
    pub visited: usize,
    /// Entities whose `GlobalTransform` was recomputed.
    pub recomputed: usize,
    /// Entities whose `PreviousGlobalTransform` caught up after they stopped moving.
    pub settled: usize,
    /// `World::get` reads of one entity's components to compare it with its snapshot: the
    /// entities a change tick or a removal pointed at. The snapshot scan's cached queries do not
    /// increment this; a clean run stays at 0.
    pub snapshot_gets: usize,
    /// `Transform::compute_affine` calls during the walk. A clean root that already has a global
    /// does not build one.
    pub affines: usize,
}

/// Persistent state of the propagation system, kept in a resource so nothing is allocated per
/// frame: the previous-run snapshot for change detection and the walk's scratch buffers.
#[derive(Resource, Default)]
pub struct PropagationCache {
    all_transforms: Option<TransformState>,
    all_links: Option<LinkState>,
    all_visibility_roots: Option<VisibilityRootState>,
    read_tracked: Option<ReadTrackedState>,
    walk_read: Option<WalkReadState>,
    walk_write: Option<WalkWriteState>,
    serial_walk: Option<SerialWalkState>,
    settle_query: Option<SettleState>,
    changes: Option<SystemState<ChangeParams>>,
    /// Previous-run snapshot per tracked entity.
    tracked: TrackedTable,
    run: u32,
    dirty: DirtyTable,
    recomputed_last_run: Vec<Entity>,
    recomputed_this_run: Vec<Entity>,
    scratch_entities: Vec<Entity>,
    scratch_candidates: Vec<Entity>,
    scratch_left: Vec<Entity>,
    scratch_dirty: Vec<Entity>,
    scratch_roots: Vec<Entity>,
    scratch_stack: Vec<(Entity, Frame)>,
    scratch_missing_globals: Vec<(u32, Entity, Affine3A)>,
    /// Child lists copied from `Children` the last time the parent topology changed.
    /// `child_head[entity index]` is the start in `child_lists`, or `u32::MAX` when there are none.
    child_head: Vec<u32>,
    child_count: Vec<u32>,
    child_lists: Vec<Entity>,
    child_ready: bool,
    child_seen: Vec<u32>,
    child_seen_gen: u32,
    child_queue: Vec<Entity>,
    child_edges: Vec<(u32, Entity)>,
    /// Contiguous parent-before-child buffer for the batched walk, reused across frames.
    flat: Vec<FlatNode>,
    flat_stack: Vec<(Entity, Frame, u32)>,
    /// One `(start, end)` pair per dirty root, into `flat`.
    root_ranges: Vec<(u32, u32)>,
    /// One `(start, end)` pair per worker chunk, into `flat`.
    chunk_ranges: Vec<(u32, u32)>,
    /// Affine output of each chunk, parallel to `chunk_ranges` and reused across frames.
    chunk_affines: Vec<Vec<Affine3A>>,
    stats: PropagationStats,
    last_parallel: bool,
    last_workers: usize,
    last_dirty_roots: usize,
    last_path: u8,
    last_ms: f64,
    phase_mark_ms: f64,
    phase_walk_ms: f64,
    phase_settle_ms: f64,
    /// Writeback portion of `phase_walk_ms` on the batched path. `0` on the serial path, where
    /// the component writes are fused into the walk.
    phase_writeback_ms: f64,
}

impl PropagationCache {
    /// Counters of the most recent [`propagate_transforms`] run.
    pub fn last_run(&self) -> PropagationStats {
        self.stats
    }

    /// True when the most recent run dispatched root subtrees across the task pool.
    pub fn last_run_parallel(&self) -> bool {
        self.last_parallel
    }

    /// Worker count used by the most recent run (`0` when no dirty roots were walked, `1` for the
    /// serial path, `>= 2` when parallel).
    pub fn last_run_workers(&self) -> usize {
        self.last_workers
    }

    /// Number of dirty or unresolved propagation roots walked by the most recent run.
    pub fn last_run_dirty_roots(&self) -> usize {
        self.last_dirty_roots
    }

    /// Which walk produced the most recent run: `"serial"` or `"batched"`.
    ///
    /// `"batched"` means dirty roots were packed by descendant count and computed into a
    /// contiguous buffer (ADR-16442). `"serial"` is the single-threaded reference, including a
    /// run that stayed under [`PropagationParallelConfig::min_nodes`].
    pub fn last_run_path(&self) -> &'static str {
        if self.last_path == PATH_BATCHED {
            "batched"
        } else {
            "serial"
        }
    }

    /// Wall time of the most recent run, in milliseconds. This is a diagnostic, not a budget:
    /// tests compare outputs and counters, not this value.
    pub fn last_run_ms(&self) -> f64 {
        self.last_ms
    }

    /// Wall time of dirty marking in the most recent run, in milliseconds.
    pub fn last_run_mark_ms(&self) -> f64 {
        self.phase_mark_ms
    }

    /// Wall time of the subtree walk and its writeback in the most recent run, in milliseconds.
    pub fn last_run_walk_ms(&self) -> f64 {
        self.phase_walk_ms
    }

    /// Wall time of the previous-global settle pass in the most recent run, in milliseconds.
    pub fn last_run_settle_ms(&self) -> f64 {
        self.phase_settle_ms
    }

    /// Wall time spent writing the contiguous affine buffer into components, in milliseconds.
    ///
    /// `0` when the run took the serial walk: that walk writes each component as it visits the
    /// entity, so the cost sits inside [`Self::last_run_walk_ms`].
    pub fn last_run_writeback_ms(&self) -> f64 {
        self.phase_writeback_ms
    }
}

/// Computes [`GlobalTransform`] and [`InheritedVisibility`] for every dirty subtree.
///
/// Exclusive system, registered by [`crate::ScenePlugin`] in `PostUpdate/TransformPropagate`.
/// Also callable directly (tests, tools): `propagate_transforms(&mut world)`. The counters of the
/// run are readable afterwards through [`PropagationCache::last_run`]. The [`PropagationMode`]
/// resource, when present, chooses how changes are found, and [`PropagationParallelConfig`]
/// configures parallel root-subtree dispatch on the engine compute pool.
#[tracing::instrument(target = "regia_scene", level = "trace", skip_all)]
pub fn propagate_transforms(world: &mut World) {
    let config = world
        .get_resource::<PropagationParallelConfig>()
        .copied()
        .unwrap_or_default();
    propagate_transforms_inner(world, None, config);
}

/// Serial reference entry point for transform propagation: runs the exact same dirty detection,
/// hierarchy composition and settle pass on the calling thread without touching the task pool
/// (ADR-16261). Kept for benchmarks and bit-equality parity tests.
pub fn propagate_transforms_serial(world: &mut World) {
    propagate_transforms_inner(
        world,
        None,
        PropagationParallelConfig {
            min_dirty_roots: usize::MAX,
            min_nodes: usize::MAX,
            max_workers: Some(1),
        },
    );
}

/// Runs transform propagation using a caller-supplied [`TaskPool`] and parallel dispatch
/// configuration (ADR-16261). Useful for tests and benchmarks that sweep explicit worker counts.
pub fn propagate_transforms_with_pool(world: &mut World, pool: &TaskPool, config: PropagationParallelConfig) {
    propagate_transforms_inner(world, Some(pool), config);
}

fn propagate_transforms_inner(
    world: &mut World,
    explicit_pool: Option<&TaskPool>,
    config: PropagationParallelConfig,
) {
    let _span = tracing::debug_span!("propagate_transforms").entered();
    let started = std::time::Instant::now();
    let mode = world
        .get_resource::<PropagationMode>()
        .copied()
        .unwrap_or_default();
    world.init_resource::<PropagationCache>();
    let mut cache = std::mem::take(&mut *world.resource_mut::<PropagationCache>());
    cache.stats = PropagationStats::default();
    cache.phase_writeback_ms = 0.0;
    let mark_started = std::time::Instant::now();
    mark_dirty(world, &mut cache, mode);
    cache.phase_mark_ms = elapsed_ms(mark_started);
    let walk_started = std::time::Instant::now();
    propagate_from_roots(world, &mut cache, mode, explicit_pool, config);
    cache.phase_walk_ms = elapsed_ms(walk_started);
    let settle_started = std::time::Instant::now();
    settle_previous(world, &mut cache);
    cache.phase_settle_ms = elapsed_ms(settle_started);
    cache.last_ms = elapsed_ms(started);
    *world.resource_mut::<PropagationCache>() = cache;
}

#[inline]
fn elapsed_ms(started: std::time::Instant) -> f64 {
    started.elapsed().as_secs_f64() * 1000.0
}

/// Compares `current` with the entity's snapshot, stores it, and flags the entity when it
/// differs (or is new).
#[inline]
fn record(
    tracked: &mut TrackedTable,
    dirty: &mut DirtyTable,
    changed: &mut usize,
    entity: Entity,
    current: Tracked,
    run: u32,
    is_static: bool,
) {
    if tracked.upsert(entity, current, run, is_static) {
        dirty.mark(entity, SELF_DIRTY | SUBTREE_DIRTY);
        *changed += 1;
    }
}

/// Reads the components the snapshot compares, or `None` when the entity is not in the tracked
/// set (despawned, or none of `Transform`, `ChildOf` and `Visibility`). The flag is whether the
/// entity carries [`Static`].
#[inline]
fn read_tracked(world: &World, query: &ReadTrackedState, entity: Entity) -> Option<(Tracked, bool)> {
    let (transform, visibility, parent, is_static) = query.get_manual(world, entity).ok()?;
    let transform = transform.copied();
    let visibility = visibility.copied();
    let parent = parent.map(|link| link.parent());
    if transform.is_none() && parent.is_none() && visibility.is_none() {
        return None;
    }
    Some((
        Tracked {
            transform,
            visibility,
            parent,
        },
        is_static,
    ))
}

/// Flags edited/reparented entities and their ancestors as dirty.
fn mark_dirty(world: &mut World, cache: &mut PropagationCache, mode: PropagationMode) {
    let _span = tracing::trace_span!("propagate_mark_dirty").entered();
    cache.dirty.clear();
    cache.scratch_entities.clear();
    let tick_mode = mode == PropagationMode::ChangeTicks;

    let all_transforms = cache.all_transforms.get_or_insert_with(|| QueryState::new(world));
    let all_links = cache.all_links.get_or_insert_with(|| QueryState::new(world));
    let all_visibility_roots = cache
        .all_visibility_roots
        .get_or_insert_with(|| QueryState::new(world));
    let read_tracked_state = cache.read_tracked.get_or_insert_with(|| QueryState::new(world));
    let changes = cache.changes.get_or_insert_with(|| SystemState::new(world));

    cache.run = cache.run.wrapping_add(1);
    let run = cache.run;

    // Snapshot mode: stream the three disjoint non-static queries into the snapshot table. Value
    // comparisons see writes that move no change tick.
    if !tick_mode {
        let mut snapshot = |entity: Entity, current: Tracked| {
            cache.scratch_entities.push(entity);
            record(
                &mut cache.tracked,
                &mut cache.dirty,
                &mut cache.stats.changed,
                entity,
                current,
                run,
                false,
            );
        };
        for (entity, transform, visibility, parent) in all_transforms.iter(world) {
            snapshot(
                entity,
                Tracked {
                    transform: Some(*transform),
                    visibility: visibility.copied(),
                    parent: parent.map(|link| link.parent()),
                },
            );
        }
        for (entity, parent, visibility) in all_links.iter(world) {
            snapshot(
                entity,
                Tracked {
                    transform: None,
                    visibility: visibility.copied(),
                    parent: Some(parent.parent()),
                },
            );
        }
        for (entity, visibility) in all_visibility_roots.iter(world) {
            snapshot(
                entity,
                Tracked {
                    transform: None,
                    visibility: Some(*visibility),
                    parent: None,
                },
            );
        }
        cache.stats.tracked = cache.scratch_entities.len();
    }

    // Tick-based candidates. The system state is read in both modes so its run tick and removal
    // cursors stay current when the mode changes. Snapshot mode takes only the `Static` side:
    // changed `Static` entities and removals on entities the cache holds as static (the scan
    // already sees every other entity).
    cache.scratch_candidates.clear();
    if let Ok((all, statics, mut transforms, mut visibilities, mut links, mut markers)) =
        changes.get_mut(world)
    {
        let candidates = &mut cache.scratch_candidates;
        if tick_mode {
            candidates.extend(all.iter());
        } else {
            candidates.extend(statics.iter());
        }
        let tracked = &cache.tracked;
        let removed = transforms
            .read()
            .chain(visibilities.read())
            .chain(links.read())
            .chain(markers.read());
        candidates
            .extend(removed.filter(|entity| tick_mode || tracked.get(*entity).is_some_and(|e| e.is_static)));
    }
    cache.scratch_left.clear();
    if !cache.scratch_candidates.is_empty() {
        read_tracked_state.update_archetypes(world);
        for index in 0..cache.scratch_candidates.len() {
            let entity = cache.scratch_candidates[index];
            // Read each entity once per run (the scan, or an earlier candidate, already compared it).
            if cache.tracked.get(entity).is_some_and(|entry| entry.seen == run) {
                continue;
            }
            cache.stats.snapshot_gets += 1;
            match read_tracked(world, read_tracked_state, entity) {
                Some((current, is_static)) => {
                    cache.stats.tracked += 1;
                    record(
                        &mut cache.tracked,
                        &mut cache.dirty,
                        &mut cache.stats.changed,
                        entity,
                        current,
                        run,
                        is_static,
                    );
                }
                None => {
                    if cache.tracked.remove(entity) {
                        cache.scratch_left.push(entity);
                    }
                }
            }
        }
    }

    // Entities that left the tracked set (despawned, or a grouping node that lost its last
    // `ChildOf`/`Transform`/`Visibility`) are forgotten. Snapshot mode finds the non-static ones
    // by their absence from the scan; the candidate pass above already took out the rest. A live
    // one no longer passes its parent's frame or visibility down, so its children start walks of
    // their own and must recompute. A live one is a bare root now (no `Transform`, `ChildOf` or
    // `Visibility`), so it is visible: it must not keep the flag a hidden parent gave it (a
    // transform-less light taken out of a hidden group, ADR-7549). Empty, and allocation-free, on
    // a steady run.
    if !tick_mode {
        cache.tracked.retain_seen_or_static(run, &mut cache.scratch_left);
    }
    cache.scratch_dirty.clear();
    for entity in cache.scratch_left.drain(..) {
        if let Some(children) = world.get::<Children>(entity) {
            cache.scratch_dirty.extend_from_slice(children);
        }
        if let Some(mut inherited) = world.get_mut::<InheritedVisibility>(entity)
            && !inherited.0
        {
            inherited.0 = true;
        }
    }
    while let Some(child) = cache.scratch_dirty.pop() {
        cache.dirty.mark(child, SELF_DIRTY | SUBTREE_DIRTY);
        if let Some(entry) = cache.tracked.get_mut(child) {
            entry.resolved = false;
        }
    }

    // A `GlobalTransform` removed by hand from a tracked entity (it is required by `Transform`,
    // but can still be removed): the walk inserts it again, so the entity must be visited even
    // when nothing else about it changed (the clean-root skip would leave it without one). The
    // removal list is usually empty; an entity that already has its global back is skipped, so a
    // direct caller that never clears the world's trackers does not re-flag it every run.
    for entity in world.removed::<GlobalTransform>() {
        if world.get::<GlobalTransform>(entity).is_some() {
            continue;
        }
        if let Some(entry) = cache.tracked.get_mut(entity) {
            entry.resolved = false;
            cache.dirty.mark(entity, SELF_DIRTY | SUBTREE_DIRTY);
        }
    }

    // Mark ancestors subtree-dirty so the descent from the roots reaches the dirty paths. Stop at
    // the first ancestor already flagged — everything above it is already reachable. The parent
    // is the one in the snapshot. (On a `ChildOf` cycle the walk meets its own flag and stops,
    // so it is bounded too.)
    cache.scratch_dirty.clear();
    cache
        .scratch_dirty
        .extend(cache.dirty.order.iter().rev().copied());
    while let Some(mut entity) = cache.scratch_dirty.pop() {
        loop {
            let parent = cache.tracked.get(entity).and_then(|entry| entry.snapshot.parent);
            let Some(parent) = parent else { break };
            let prev = cache.dirty.mark(parent, SUBTREE_DIRTY);
            if prev & SUBTREE_DIRTY != 0 {
                break;
            }
            entity = parent;
        }
    }
}

/// True when `entity` starts a walk: it is tracked and has no parent, or its parent is not
/// tracked (a bare entity that carries no frame or visibility to inherit). A tracked parent's
/// descent reaches it instead, so every tracked entity outside a `ChildOf` cycle is visited at
/// most once.
#[inline]
fn is_propagation_root(tracked: &TrackedTable, entity: Entity) -> bool {
    match tracked.get(entity) {
        None => false,
        Some(entry) => entry
            .snapshot
            .parent
            .is_none_or(|parent| !tracked.contains(parent)),
    }
}

/// Walks every dirty subtree from its root, recomputing only what changed. Dispatches independent
/// root subtrees across the task pool when at least `config.min_dirty_roots` roots need work and
/// more than one worker is available.
fn propagate_from_roots(
    world: &mut World,
    cache: &mut PropagationCache,
    mode: PropagationMode,
    explicit_pool: Option<&TaskPool>,
    config: PropagationParallelConfig,
) {
    let tick_mode = mode == PropagationMode::ChangeTicks;
    cache.scratch_roots.clear();
    let mut total_roots = 0usize;

    if !tick_mode {
        for &entity in &cache.scratch_entities {
            if is_propagation_root(&cache.tracked, entity) {
                total_roots += 1;
                let resolved = cache.tracked.is_resolved(entity);
                let subtree_dirty = cache.dirty.bits(entity) & SUBTREE_DIRTY != 0;
                if !resolved || subtree_dirty {
                    cache.scratch_roots.push(entity);
                }
            }
        }
    }
    // Roots the scan does not list: dirty `Static` roots in Snapshot mode, every dirty root in
    // ChangeTicks mode. Each dirty entity's top ancestor is itself dirty, so this finds them all.
    for &entity in &cache.dirty.order {
        let listed = !tick_mode && cache.tracked.get(entity).is_none_or(|entry| !entry.is_static);
        if !listed && is_propagation_root(&cache.tracked, entity) {
            total_roots += 1;
            let resolved = cache.tracked.is_resolved(entity);
            let subtree_dirty = cache.dirty.bits(entity) & SUBTREE_DIRTY != 0;
            if !resolved || subtree_dirty {
                cache.scratch_roots.push(entity);
            }
        }
    }

    cache.stats.roots = total_roots;
    cache.last_dirty_roots = cache.scratch_roots.len();
    cache.recomputed_this_run.clear();

    if cache.scratch_roots.is_empty() {
        cache.last_parallel = false;
        cache.last_workers = 0;
        cache.last_path = PATH_SERIAL;
        return;
    }

    let allow_parallel =
        cache.scratch_roots.len() >= config.min_dirty_roots && !matches!(config.max_workers, Some(0 | 1));
    if allow_parallel && !dirty_roots_may_overlap(world, cache) {
        let pool: &TaskPool = match explicit_pool {
            Some(pool) => pool,
            None => ComputePool::get(),
        };
        let pool_threads = pool.thread_num().max(1);
        let worker_count = config
            .max_workers
            .map_or(pool_threads, |cap| cap.min(pool_threads))
            .max(1)
            .min(cache.scratch_roots.len());
        if worker_count > 1 && propagate_batched(world, cache, pool, worker_count, config.min_nodes) {
            cache.last_parallel = true;
            cache.last_path = PATH_BATCHED;
            return;
        }
    }

    propagate_serial(world, cache);
    cache.last_parallel = false;
    cache.last_workers = 1;
    cache.last_path = PATH_SERIAL;
}

/// True when a dirty root hangs under an untracked entity that itself has a parent. The scan tracks
/// every entity with a parent, so no current state gives this; the parallel walk writes through
/// disjoint subtrees only, and this check keeps that true if the scan ever skips an entity again.
/// Such a run takes the serial walk, whose order is fixed.
fn dirty_roots_may_overlap(world: &World, cache: &PropagationCache) -> bool {
    cache.scratch_roots.iter().any(|&root| {
        cache
            .tracked
            .get(root)
            .and_then(|entry| entry.snapshot.parent)
            .is_some_and(|parent| world.get::<ChildOf>(parent).is_some())
    })
}

/// Inserts the globals a walk found missing, ordered by root and then by entity. Insert order
/// decides archetype row order and hook order, so both walks must use the same one.
fn insert_missing_globals(world: &mut World, missing: &mut [(u32, Entity, Affine3A)]) {
    missing.sort_unstable_by_key(|&(root_order, entity, _)| (root_order, entity));
    for &(_, entity, affine) in missing.iter() {
        if let Ok(mut entity_mut) = world.get_entity_mut(entity)
            && entity_mut.get::<GlobalTransform>().is_none()
        {
            entity_mut.insert(GlobalTransform(affine));
        }
    }
}

/// Single-threaded single-pass subtree walk over `cache.scratch_roots`.
fn propagate_serial(world: &mut World, cache: &mut PropagationCache) {
    let _span =
        tracing::debug_span!("propagate_walk_serial", dirty_roots = cache.scratch_roots.len()).entered();
    cache.scratch_stack.clear();
    cache.scratch_missing_globals.clear();

    let serial_walk = cache.serial_walk.get_or_insert_with(|| QueryState::new(world));
    {
        let mut query = serial_walk.query_mut(&mut *world);
        // Last root first. The order only shows when a root is reached twice (see
        // `dirty_roots_may_overlap`): the later visit wins.
        for (root_order, &root) in cache.scratch_roots.iter().enumerate().rev() {
            cache.scratch_stack.push((root, Frame::ROOT));
            while let Some((entity, frame)) = cache.scratch_stack.pop() {
                let Ok((transform, child_of, global, prev, visibility, inherited, children)) =
                    query.get_mut(entity)
                else {
                    continue;
                };
                cache.stats.visited += 1;

                let flag_bits = cache.dirty.bits(entity);
                let recompute = flag_bits & SELF_DIRTY != 0 || frame.recomputed;
                let subtree_dirty = flag_bits & SUBTREE_DIRTY != 0;
                let has_transform = transform.is_some();
                let in_hierarchy = has_transform || child_of.is_some();
                let missing_global = in_hierarchy && global.is_none();

                // Build an affine only for a transform that this visit must write. A clean entity
                // that only forwards its frame to a dirty child reuses the global it already has.
                let affine = if has_transform && (recompute || missing_global) {
                    cache.stats.affines += 1;
                    let local = transform
                        .map(Transform::compute_affine)
                        .unwrap_or(Affine3A::IDENTITY);
                    frame.affine * local
                } else if has_transform {
                    global.as_deref().map_or(frame.affine, |g| g.0)
                } else {
                    frame.affine
                };

                if recompute {
                    cache.dirty.mark(entity, RECOMPUTED);
                    cache.recomputed_this_run.push(entity);
                    cache.stats.recomputed += 1;
                    let previous = global.as_deref().map_or(Affine3A::IDENTITY, |g| g.0);
                    if let Some(mut prev) = prev {
                        prev.0 = previous;
                    }
                }
                // Every visited entity in the transform hierarchy gets a queryable world pose, even
                // without its own `Transform` (pass-through grouping nodes, prefab-internal entities).
                // An unparented visibility-only entity is tracked for its visibility alone and gets
                // none.
                if missing_global {
                    cache
                        .scratch_missing_globals
                        .push((root_order as u32, entity, affine));
                } else if recompute && let Some(mut global) = global {
                    global.0 = affine;
                }

                let visible = match visibility.copied() {
                    Some(Visibility::Visible) => true,
                    Some(Visibility::Hidden) => false,
                    _ => frame.visible,
                };
                if let Some(mut inherited) = inherited
                    && inherited.0 != visible
                {
                    inherited.0 = visible;
                }

                if (recompute || subtree_dirty)
                    && let Some(children) = children
                {
                    let child_frame = Frame {
                        affine,
                        recomputed: recompute,
                        visible,
                    };
                    for child in children.iter() {
                        cache.scratch_stack.push((child, child_frame));
                    }
                }
                if let Some(entry) = cache.tracked.get_mut(entity) {
                    entry.resolved = true;
                }
            }
        }
    }

    insert_missing_globals(world, &mut cache.scratch_missing_globals);
}

/// Packs dirty roots into contiguous chunks of roughly equal walked-node count and computes
/// each chunk into its own affine buffer, then writes the buffers back on the calling thread.
///
/// Returns `false` without writing when the walked node count is below `min_nodes` or the roots
/// cannot be split, so the caller runs the serial walk on an untouched world. On success,
/// `cache.last_workers` is the number of chunks.
fn propagate_batched(
    world: &mut World,
    cache: &mut PropagationCache,
    pool: &TaskPool,
    worker_count: usize,
    min_nodes: usize,
) -> bool {
    if cache.walk_read.is_none() {
        cache.walk_read = Some(QueryState::new(world));
    }
    if cache.walk_write.is_none() {
        cache.walk_write = Some(QueryState::new(world));
    }
    // Owned for the rebuild and flatten so those can mutate the cache's other fields.
    let Some(mut walk_read) = cache.walk_read.take() else {
        return false;
    };
    walk_read.update_archetypes(world);
    rebuild_child_index(world, &walk_read, cache);
    let counts = flatten_dirty_roots(world, &walk_read, cache);
    cache.walk_read = Some(walk_read);
    if counts.visited < min_nodes || cache.root_ranges.len() < 2 {
        return false;
    }
    pack_root_ranges(&cache.root_ranges, worker_count, &mut cache.chunk_ranges);
    let covers_flat = cache
        .chunk_ranges
        .last()
        .is_some_and(|&(_, end)| end as usize == cache.flat.len());
    if cache.chunk_ranges.len() < 2 || !covers_flat {
        return false;
    }
    cache.last_workers = cache.chunk_ranges.len();

    if cache.chunk_affines.len() < cache.chunk_ranges.len() {
        cache
            .chunk_affines
            .resize_with(cache.chunk_ranges.len(), Vec::new);
    }
    for (index, &(start, end)) in cache.chunk_ranges.iter().enumerate() {
        cache.chunk_affines[index].resize((end - start) as usize, Affine3A::IDENTITY);
    }

    let nodes = &cache.flat;
    let chunk_ranges = &cache.chunk_ranges;
    let caller_span = tracing::Span::current();
    let flame = TaskFlameContext::capture_for_compute("propagate_transforms");
    {
        let _walk_span = tracing::debug_span!(
            "propagate_walk_parallel",
            dirty_roots = cache.scratch_roots.len(),
            nodes = counts.visited,
            workers = cache.chunk_ranges.len()
        )
        .entered();
        let outputs = &mut cache.chunk_affines[..cache.chunk_ranges.len()];
        pool.scope(|scope| {
            let Some((first, rest)) = outputs.split_first_mut() else {
                return;
            };
            for (offset, output) in rest.iter_mut().enumerate() {
                let chunk_index = offset + 1;
                let (start, end) = chunk_ranges[chunk_index];
                let caller_span = caller_span.clone();
                scope.spawn(async move {
                    let _flame = flame.enter();
                    let _span = tracing::debug_span!(
                        parent: &caller_span,
                        "propagate_worker",
                        worker = chunk_index
                    )
                    .entered();
                    compute_chunk(nodes, start, end, output);
                });
            }
            let (start, end) = chunk_ranges[0];
            compute_chunk(nodes, start, end, first);
        });
    }

    cache.stats.visited += counts.visited;
    cache.stats.recomputed += counts.recomputed;
    cache.stats.affines += counts.affines;
    write_flat_back(world, cache);
    true
}

/// Parent-before-child affines for one contiguous chunk. `out[i]` is the world affine of
/// `nodes[start + i]`. The parent of a node, when it has one, sits earlier in the same chunk.
fn compute_chunk(nodes: &[FlatNode], start: u32, end: u32, out: &mut [Affine3A]) {
    let base = start as usize;
    for (offset, index) in (start..end).enumerate() {
        let node = nodes[index as usize];
        let affine = if node.flags & FLAT_PASS != 0 {
            node.stored
        } else {
            let parent = if node.parent == u32::MAX {
                Affine3A::IDENTITY
            } else {
                out[node.parent as usize - base]
            };
            if node.flags & FLAT_HAS_TRANSFORM != 0 {
                parent * node.stored
            } else {
                parent
            }
        };
        out[offset] = affine;
    }
}

struct FlatCounts {
    visited: usize,
    recomputed: usize,
    affines: usize,
}

/// Copies `Children` into the cache when a parent link changed. Steady frames reuse the lists,
/// so the walk does not re-read the hierarchy component.
fn rebuild_child_index(world: &World, walk_read: &WalkReadState, cache: &mut PropagationCache) {
    if cache.child_ready && !cache.tracked.topology_dirty {
        return;
    }
    cache.tracked.topology_dirty = false;
    cache.child_ready = true;
    cache.child_head.clear();
    cache.child_count.clear();
    cache.child_lists.clear();
    cache.child_edges.clear();
    cache.child_queue.clear();
    cache.child_queue.extend_from_slice(&cache.tracked.live);

    cache.child_seen_gen = cache.child_seen_gen.wrapping_add(1);
    if cache.child_seen_gen == 0 {
        cache.child_seen.fill(0);
        cache.child_seen_gen = 1;
    }
    let stamp = cache.child_seen_gen;
    let mut max_index = 0usize;
    let mut queue_index = 0usize;
    while queue_index < cache.child_queue.len() {
        let entity = cache.child_queue[queue_index];
        queue_index += 1;
        let idx = entity.index_u32() as usize;
        if idx >= cache.child_seen.len() {
            cache.child_seen.resize(idx + 1, 0);
        }
        if cache.child_seen[idx] == stamp {
            continue;
        }
        cache.child_seen[idx] = stamp;
        max_index = max_index.max(idx);
        if let Ok((_, _, _, _, _, children)) = walk_read.get_manual(world, entity)
            && let Some(children) = children
        {
            for child in children.iter() {
                cache.child_edges.push((idx as u32, child));
                cache.child_queue.push(child);
            }
        }
    }
    if max_index == 0 && cache.child_edges.is_empty() && cache.tracked.live.is_empty() {
        return;
    }
    let width = max_index + 1;
    cache.child_head.resize(width, u32::MAX);
    cache.child_count.resize(width, 0);
    for &(parent, _) in &cache.child_edges {
        let parent = parent as usize;
        if parent < cache.child_count.len() {
            cache.child_count[parent] += 1;
        }
    }
    let mut cursor = 0u32;
    for index in 0..width {
        let count = cache.child_count[index];
        if count > 0 {
            cache.child_head[index] = cursor;
            cursor += count;
        }
    }
    cache.child_lists.resize(cursor as usize, Entity::PLACEHOLDER);
    cache.child_seen[..width].fill(0);
    for &(parent, child) in &cache.child_edges {
        let parent = parent as usize;
        let at = cache.child_head[parent] + cache.child_seen[parent];
        cache.child_seen[parent] += 1;
        cache.child_lists[at as usize] = child;
    }
    // The fill cursor must not survive. The next generation stamp is a small integer, and a
    // leftover child count equal to that stamp skips the parent and drops its children.
    cache.child_seen.fill(0);
}

/// Walks each dirty root into `cache.flat` using the cached child lists and the snapshot taken
/// by dirty marking. A clean transform forwards the global it already has; everything else stores
/// the local affine for `compute_chunk`.
fn flatten_dirty_roots(world: &World, walk_read: &WalkReadState, cache: &mut PropagationCache) -> FlatCounts {
    cache.flat.clear();
    cache.root_ranges.clear();
    cache.flat_stack.clear();
    let mut recomputed = 0usize;
    let mut affines = 0usize;
    // Index the root list. `push_children` borrows the cache, so an iterator over
    // `scratch_roots` cannot stay live across that call.
    let root_count = cache.scratch_roots.len();
    for root_order in 0..root_count {
        let root = cache.scratch_roots[root_order];
        let start = cache.flat.len() as u32;
        cache.flat_stack.push((root, Frame::ROOT, u32::MAX));
        while let Some((entity, frame, parent_index)) = cache.flat_stack.pop() {
            let Some(inputs) = node_inputs(world, walk_read, cache, entity) else {
                continue;
            };
            let flag_bits = cache.dirty.bits(entity);
            let recompute = flag_bits & SELF_DIRTY != 0 || frame.recomputed;
            let subtree_dirty = flag_bits & SUBTREE_DIRTY != 0;
            let my_index = cache.flat.len() as u32;
            let mut flags = 0u8;
            if inputs.tracked {
                flags |= FLAT_TRACKED;
            }
            if inputs.in_hierarchy {
                flags |= FLAT_IN_HIERARCHY;
            }
            let stored = if inputs.has_transform && !recompute {
                match existing_global(world, walk_read, entity) {
                    Some(global) => {
                        flags |= FLAT_PASS;
                        global
                    }
                    None => {
                        affines += 1;
                        flags |= FLAT_HAS_TRANSFORM;
                        local_affine(inputs.transform)
                    }
                }
            } else if inputs.has_transform {
                affines += 1;
                flags |= FLAT_HAS_TRANSFORM;
                local_affine(inputs.transform)
            } else {
                Affine3A::IDENTITY
            };
            if recompute {
                flags |= FLAT_RECOMPUTE;
                recomputed += 1;
            }
            let visible = match inputs.visibility {
                Some(Visibility::Visible) => true,
                Some(Visibility::Hidden) => false,
                _ => frame.visible,
            };
            if visible {
                flags |= FLAT_VISIBLE;
            }
            cache.flat.push(FlatNode {
                entity,
                parent: parent_index,
                stored,
                flags,
                root_order: root_order as u32,
            });
            if recompute || subtree_dirty {
                push_children(
                    cache,
                    entity,
                    Frame {
                        affine: Affine3A::IDENTITY,
                        recomputed: recompute,
                        visible,
                    },
                    my_index,
                );
            }
        }
        let end = cache.flat.len() as u32;
        if end > start {
            cache.root_ranges.push((start, end));
        }
    }
    FlatCounts {
        visited: cache.flat.len(),
        recomputed,
        affines,
    }
}

struct NodeInputs {
    has_transform: bool,
    in_hierarchy: bool,
    transform: Option<Transform>,
    visibility: Option<Visibility>,
    tracked: bool,
}

/// Local affine of a stored transform. Called only for a node whose local is actually composed,
/// so a clean node that forwards its existing global does not build one.
fn local_affine(transform: Option<Transform>) -> Affine3A {
    transform.map_or(Affine3A::IDENTITY, |transform| transform.compute_affine())
}

fn node_inputs(
    world: &World,
    walk_read: &WalkReadState,
    cache: &PropagationCache,
    entity: Entity,
) -> Option<NodeInputs> {
    if let Some(entry) = cache.tracked.get(entity) {
        let transform = entry.snapshot.transform;
        let has_transform = transform.is_some();
        return Some(NodeInputs {
            has_transform,
            in_hierarchy: has_transform || entry.snapshot.parent.is_some(),
            transform,
            visibility: entry.snapshot.visibility,
            tracked: true,
        });
    }
    let (transform, child_of, _, visibility, _, _) = walk_read.get_manual(world, entity).ok()?;
    let transform = transform.copied();
    let has_transform = transform.is_some();
    Some(NodeInputs {
        has_transform,
        in_hierarchy: has_transform || child_of.is_some(),
        transform,
        visibility: visibility.copied(),
        tracked: false,
    })
}

fn existing_global(world: &World, walk_read: &WalkReadState, entity: Entity) -> Option<Affine3A> {
    let (_, _, global, _, _, _) = walk_read.get_manual(world, entity).ok()?;
    global.map(|global| global.0)
}

/// Pushes the entity's children in reverse so the first child is visited first. Child ids are
/// copied out before the stack grows, because both live on `cache`.
fn push_children(cache: &mut PropagationCache, entity: Entity, frame: Frame, parent_index: u32) {
    let idx = entity.index_u32() as usize;
    let head = cache.child_head.get(idx).copied().unwrap_or(u32::MAX);
    let count = cache.child_count.get(idx).copied().unwrap_or(0);
    if head == u32::MAX || count == 0 {
        return;
    }
    let start = head as usize;
    let end = start + count as usize;
    for offset in (start..end).rev() {
        let Some(&child) = cache.child_lists.get(offset) else {
            break;
        };
        cache.flat_stack.push((child, frame, parent_index));
    }
}

/// Writes the contiguous affine buffer into components, in buffer order. Missing globals are
/// inserted afterwards in root order, the same order as the serial walk.
fn write_flat_back(world: &mut World, cache: &mut PropagationCache) {
    let _wb_span = tracing::debug_span!("propagate_writeback").entered();
    let started = std::time::Instant::now();
    cache.scratch_missing_globals.clear();
    let walk_write = cache.walk_write.get_or_insert_with(|| QueryState::new(world));
    {
        let mut query = walk_write.query_mut(&mut *world);
        let chunks = cache.chunk_ranges.len();
        for chunk in 0..chunks {
            let (start, end) = cache.chunk_ranges[chunk];
            for (offset, index) in (start..end).enumerate() {
                let node = cache.flat[index as usize];
                let affine = cache.chunk_affines[chunk][offset];
                let recompute = node.flags & FLAT_RECOMPUTE != 0;
                let Ok((global, prev, inherited)) = query.get_mut(node.entity) else {
                    continue;
                };
                if recompute {
                    cache.dirty.mark(node.entity, RECOMPUTED);
                    cache.recomputed_this_run.push(node.entity);
                    let previous = global.as_deref().map_or(Affine3A::IDENTITY, |global| global.0);
                    if let Some(mut prev) = prev {
                        prev.0 = previous;
                    }
                }
                let missing = node.flags & FLAT_IN_HIERARCHY != 0 && global.is_none();
                if missing {
                    cache
                        .scratch_missing_globals
                        .push((node.root_order, node.entity, affine));
                } else if recompute && let Some(mut global) = global {
                    global.0 = affine;
                }
                let visible = node.flags & FLAT_VISIBLE != 0;
                if let Some(mut inherited) = inherited
                    && inherited.0 != visible
                {
                    inherited.0 = visible;
                }
                if node.flags & FLAT_TRACKED != 0
                    && let Some(entry) = cache.tracked.get_mut(node.entity)
                {
                    entry.resolved = true;
                }
            }
        }
    }
    insert_missing_globals(world, &mut cache.scratch_missing_globals);
    cache.phase_writeback_ms = elapsed_ms(started);
}

/// Splits `ranges` into `workers` contiguous groups. Each group keeps whole roots. Later groups
/// keep at least one root, and earlier groups stop once they hold their share of nodes.
fn pack_root_ranges(ranges: &[(u32, u32)], workers: usize, out: &mut Vec<(u32, u32)>) {
    out.clear();
    if ranges.is_empty() {
        return;
    }
    let workers = workers.max(1).min(ranges.len());
    let mut index = 0usize;
    for worker in 0..workers {
        let start_root = index;
        let mut nodes = 0usize;
        let nodes_left: usize = ranges[index..]
            .iter()
            .map(|(start, end)| (end - start) as usize)
            .sum();
        let workers_left = workers - worker;
        let share = nodes_left.div_ceil(workers_left);
        loop {
            if index >= ranges.len() {
                break;
            }
            nodes += (ranges[index].1 - ranges[index].0) as usize;
            index += 1;
            if worker + 1 == workers {
                if index == ranges.len() {
                    break;
                }
                continue;
            }
            let roots_after = ranges.len() - index;
            let workers_after = workers - (worker + 1);
            if roots_after == workers_after || (nodes >= share && roots_after >= workers_after) {
                break;
            }
        }
        if index == start_root {
            break;
        }
        out.push((ranges[start_root].0, ranges[index - 1].1));
    }
}

/// Brings `PreviousGlobalTransform` up to date for entities that moved in the previous run but
/// not in this one: their global value did not change this run, so the previous frame's value is
/// the current one. Cost is proportional to what moved, not to the world.
fn settle_previous(world: &mut World, cache: &mut PropagationCache) {
    if !cache.recomputed_last_run.is_empty() {
        let _span = tracing::trace_span!("propagate_settle").entered();
        let mut settle_query = cache
            .settle_query
            .get_or_insert_with(|| QueryState::new(world))
            .query_mut(&mut *world);
        for &entity in &cache.recomputed_last_run {
            if cache.dirty.bits(entity) & RECOMPUTED != 0 {
                continue;
            }
            if let Ok((current, mut prev)) = settle_query.get_mut(entity)
                && prev.0 != current.0
            {
                prev.0 = current.0;
                cache.stats.settled += 1;
            }
        }
    }
    std::mem::swap(&mut cache.recomputed_last_run, &mut cache.recomputed_this_run);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::components::ViewVisibility;
    use regia_core::math::{Quat, Vec3};

    fn translation_of(world: &World, entity: Entity) -> Vec3 {
        world
            .get::<GlobalTransform>(entity)
            .expect("global")
            .translation()
    }

    #[test]
    fn composes_hierarchy() {
        let mut world = World::new();
        let root = world
            .spawn(Transform {
                translation: Vec3::new(10.0, 0.0, 0.0),
                rotation: Quat::from_rotation_y(std::f32::consts::FRAC_PI_2),
                ..Transform::IDENTITY
            })
            .with_children(|p| {
                p.spawn(Transform::from_translation(Vec3::new(1.0, 0.0, 0.0)))
                    .with_children(|p| {
                        p.spawn(Transform::from_translation(Vec3::new(0.0, 2.0, 0.0)));
                    });
            })
            .id();
        propagate_transforms(&mut world);

        // +90° about Y maps +X to -Z: child (1,0,0) sits at (10,0,-1).
        let mid = world.get::<Children>(root).expect("children")[0];
        assert!((translation_of(&world, mid) - Vec3::new(10.0, 0.0, -1.0)).length() < 1e-5);
        let leaf = world.get::<Children>(mid).expect("children")[0];
        assert!((translation_of(&world, leaf) - Vec3::new(10.0, 2.0, -1.0)).length() < 1e-5);
    }

    #[test]
    fn uniform_scale_composes() {
        let mut world = World::new();
        let root = world
            .spawn(Transform::from_scale(2.0))
            .with_children(|p| {
                p.spawn(Transform::from_translation(Vec3::new(1.0, 0.0, 0.0)));
            })
            .id();
        propagate_transforms(&mut world);
        let child = world.get::<Children>(root).expect("children")[0];
        assert!((translation_of(&world, child) - Vec3::new(2.0, 0.0, 0.0)).length() < 1e-5);
    }

    #[test]
    fn dirty_subtree_only_updates_what_changed() {
        let mut world = World::new();
        let root = world
            .spawn(Transform::from_translation(Vec3::new(1.0, 0.0, 0.0)))
            .with_children(|p| {
                p.spawn(Transform::from_translation(Vec3::new(0.0, 1.0, 0.0)));
            })
            .id();
        let other = world
            .spawn(Transform::from_translation(Vec3::new(100.0, 0.0, 0.0)))
            .with_children(|p| {
                p.spawn(Transform::from_translation(Vec3::new(0.0, 100.0, 0.0)));
            })
            .id();
        propagate_transforms(&mut world);
        // A settle run: everything was recomputed by the first run, so this one only brings the
        // previous-frame values up to the (unchanged) spawn pose (ADR-876).
        propagate_transforms(&mut world);

        let child = world.get::<Children>(root).expect("children")[0];
        let other_child = world.get::<Children>(other).expect("children")[0];
        assert_eq!(translation_of(&world, child), Vec3::new(1.0, 1.0, 0.0));

        // Move `child` only: the clean sibling subtree must be untouched.
        let root_global_before = world.get::<GlobalTransform>(root).expect("g").0;
        let other_global_before = world.get::<GlobalTransform>(other).expect("g").0;
        let other_child_global_before = world.get::<GlobalTransform>(other_child).expect("g").0;
        let other_child_prev_before = world.get::<PreviousGlobalTransform>(other_child).expect("p").0;
        world.get_mut::<Transform>(child).expect("t").translation = Vec3::new(0.0, 1.0, 5.0);

        propagate_transforms(&mut world);

        assert_eq!(translation_of(&world, child), Vec3::new(1.0, 1.0, 5.0));
        assert_eq!(
            world.get::<GlobalTransform>(root).expect("g").0,
            root_global_before
        );
        assert_eq!(
            world.get::<GlobalTransform>(other).expect("g").0,
            other_global_before
        );
        assert_eq!(
            world.get::<GlobalTransform>(other_child).expect("g").0,
            other_child_global_before
        );
        // The clean entity's previous-frame value is equally untouched.
        assert_eq!(
            world.get::<PreviousGlobalTransform>(other_child).expect("p").0,
            other_child_prev_before
        );
        // ...while the moved entity's previous frame holds the value from before this run.
        assert_eq!(
            Vec3::from(
                world
                    .get::<PreviousGlobalTransform>(child)
                    .expect("p")
                    .0
                    .translation
            ),
            Vec3::new(1.0, 1.0, 0.0)
        );
    }

    #[test]
    fn previous_global_tracks_last_frame() {
        let mut world = World::new();
        let entity = world
            .spawn(Transform::from_translation(Vec3::new(1.0, 0.0, 0.0)))
            .id();
        propagate_transforms(&mut world);
        world.get_mut::<Transform>(entity).expect("t").translation = Vec3::new(2.0, 0.0, 0.0);
        propagate_transforms(&mut world);
        let prev = world.get::<PreviousGlobalTransform>(entity).expect("prev");
        assert_eq!(Vec3::from(prev.0.translation), Vec3::new(1.0, 0.0, 0.0));
        assert_eq!(translation_of(&world, entity), Vec3::new(2.0, 0.0, 0.0));
    }

    #[test]
    fn transformless_intermediate_passes_frame_through() {
        let mut world = World::new();
        let root = world
            .spawn(Transform::from_translation(Vec3::new(1.0, 2.0, 3.0)))
            .with_children(|p| {
                p.spawn_empty().with_children(|p| {
                    p.spawn(Transform::from_translation(Vec3::new(0.0, 0.0, 0.0)));
                });
            })
            .id();
        propagate_transforms(&mut world);
        let mid = world.get::<Children>(root).expect("children")[0];
        let leaf = world.get::<Children>(mid).expect("children")[0];
        assert!((translation_of(&world, leaf) - Vec3::new(1.0, 2.0, 3.0)).length() < 1e-6);
    }

    #[test]
    fn visibility_inherits_and_overrides() {
        let mut world = World::new();
        let root = world
            .spawn((Transform::default(), Visibility::Hidden))
            .with_children(|p| {
                p.spawn((Transform::default(), Visibility::Inherited))
                    .with_children(|p| {
                        p.spawn((Transform::default(), Visibility::Visible));
                    });
            })
            .id();
        propagate_transforms(&mut world);
        let child = world.get::<Children>(root).expect("children")[0];
        let grandchild = world.get::<Children>(child).expect("children")[0];
        assert!(!world.get::<InheritedVisibility>(root).expect("v").0);
        assert!(!world.get::<InheritedVisibility>(child).expect("v").0);
        assert!(world.get::<InheritedVisibility>(grandchild).expect("v").0);
    }

    /// An entity carrying only `InheritedVisibility` (a required component of a light or a mesh)
    /// under a hidden parent resolves hidden; detached, it leaves the tracked set (no
    /// `Transform`, `ChildOf` or `Visibility`) and is a bare root again, so it must not keep the
    /// hidden parent's flag (w6-post05b-fixes, ADR-7549).
    #[test]
    fn an_entity_leaving_the_tracked_set_drops_its_hidden_parents_visibility() {
        let mut world = World::new();
        let parent = world.spawn((Transform::default(), Visibility::Hidden)).id();
        let child = world
            .spawn((InheritedVisibility::default(), ChildOf(parent)))
            .id();
        propagate_transforms(&mut world);
        assert!(
            !world.get::<InheritedVisibility>(child).expect("v").0,
            "hidden with its parent"
        );
        world.entity_mut(child).remove::<ChildOf>();
        propagate_transforms(&mut world);
        assert!(
            world.get::<InheritedVisibility>(child).expect("v").0,
            "a bare root is visible"
        );
        // A despawned entity is simply forgotten.
        let gone = world
            .spawn((InheritedVisibility::default(), ChildOf(parent)))
            .id();
        propagate_transforms(&mut world);
        world.despawn(gone);
        propagate_transforms(&mut world);
    }

    #[test]
    fn detached_and_reparented_entities_recompute() {
        let mut world = World::new();
        let a = world
            .spawn(Transform::from_translation(Vec3::new(10.0, 0.0, 0.0)))
            .id();
        let child = world
            .spawn(Transform::from_translation(Vec3::new(1.0, 0.0, 0.0)))
            .id();
        world.entity_mut(child).insert(ChildOf(a));
        propagate_transforms(&mut world);
        assert_eq!(translation_of(&world, child), Vec3::new(11.0, 0.0, 0.0));

        // Detach: now a root at its local (1,0,0).
        world.entity_mut(child).remove::<ChildOf>();
        propagate_transforms(&mut world);
        assert_eq!(translation_of(&world, child), Vec3::new(1.0, 0.0, 0.0));
    }

    #[test]
    fn required_components_are_inserted() {
        let mut world = World::new();
        let e = world
            .spawn(Transform::from_translation(Vec3::new(1.0, 0.0, 0.0)))
            .id();
        assert!(world.get::<GlobalTransform>(e).is_some());
        assert!(world.get::<PreviousGlobalTransform>(e).is_some());
        let v = world.spawn(Visibility::default()).id();
        assert!(world.get::<InheritedVisibility>(v).is_some());
        assert!(world.get::<ViewVisibility>(v).is_some());
    }

    /// A transform-less parent must not be visited as a false root: the child's world pose comes
    /// from the real root through the pass-through chain, regardless of entity spawn order.
    #[test]
    fn transformless_parent_is_not_a_root() {
        let mut world = World::new();
        // Spawn the child FIRST so entity order would visit it before its root (the old
        // single-level root check double-visited it and overwrote the pose with identity).
        let leaf = world
            .spawn(Transform::from_translation(Vec3::new(0.0, 1.0, 0.0)))
            .id();
        let mid = world.spawn_empty().id();
        let root = world
            .spawn(Transform::from_translation(Vec3::new(10.0, 0.0, 0.0)))
            .id();
        world.entity_mut(leaf).insert(ChildOf(mid));
        world.entity_mut(mid).insert(ChildOf(root));
        propagate_transforms(&mut world);
        assert!(
            (translation_of(&world, leaf) - Vec3::new(10.0, 1.0, 0.0)).length() < 1e-5,
            "leaf must inherit through the transform-less intermediate"
        );
        // Stable across further runs (nothing dirty).
        propagate_transforms(&mut world);
        assert!(
            (translation_of(&world, leaf) - Vec3::new(10.0, 1.0, 0.0)).length() < 1e-5,
            "clean run must not disturb the pose"
        );
    }

    /// Reparenting a transform-less intermediate changes its descendants' world poses; the
    /// parent-link diff must catch it even though no `Transform` changed.
    #[test]
    fn reparenting_a_transformless_intermediate_propagates() {
        let mut world = World::new();
        let a = world
            .spawn(Transform::from_translation(Vec3::new(10.0, 0.0, 0.0)))
            .id();
        let b = world
            .spawn(Transform::from_translation(Vec3::new(50.0, 0.0, 0.0)))
            .id();
        let mid = world.spawn_empty().id();
        let leaf = world
            .spawn(Transform::from_translation(Vec3::new(0.0, 2.0, 0.0)))
            .id();
        world.entity_mut(mid).insert(ChildOf(a));
        world.entity_mut(leaf).insert(ChildOf(mid));
        propagate_transforms(&mut world);
        assert_eq!(translation_of(&world, leaf), Vec3::new(10.0, 2.0, 0.0));

        world.entity_mut(mid).insert(ChildOf(b));
        propagate_transforms(&mut world);
        assert_eq!(translation_of(&world, leaf), Vec3::new(50.0, 2.0, 0.0));
    }

    /// Entities under a transform root get a `GlobalTransform` even without their own
    /// `Transform` (pass-through grouping nodes, prefab-internal entities).
    #[test]
    fn transformless_entities_receive_a_global_transform() {
        let mut world = World::new();
        let root = world
            .spawn(Transform::from_translation(Vec3::new(4.0, 0.0, 0.0)))
            .with_children(|p| {
                p.spawn_empty();
            })
            .id();
        let mid = world.get::<Children>(root).expect("children")[0];
        propagate_transforms(&mut world);
        assert_eq!(
            world.get::<GlobalTransform>(mid).expect("global").translation(),
            Vec3::new(4.0, 0.0, 0.0)
        );
    }

    /// A `Visibility` edit with no transform change still reaches the children (the diff tracks
    /// visibility; before ADR-876 only the root's own `InheritedVisibility` updated).
    #[test]
    fn visibility_edit_alone_reaches_descendants() {
        let mut world = World::new();
        let root = world
            .spawn((Transform::default(), Visibility::Inherited))
            .with_children(|p| {
                p.spawn((Transform::default(), Visibility::Inherited))
                    .with_children(|p| {
                        p.spawn((Transform::default(), Visibility::Inherited));
                    });
            })
            .id();
        let child = world.get::<Children>(root).expect("children")[0];
        let grandchild = world.get::<Children>(child).expect("children")[0];
        propagate_transforms(&mut world);
        assert!(world.get::<InheritedVisibility>(grandchild).expect("v").0);

        *world.get_mut::<Visibility>(root).expect("vis") = Visibility::Hidden;
        propagate_transforms(&mut world);
        assert!(!world.get::<InheritedVisibility>(root).expect("v").0);
        assert!(!world.get::<InheritedVisibility>(child).expect("v").0);
        assert!(!world.get::<InheritedVisibility>(grandchild).expect("v").0);

        *world.get_mut::<Visibility>(root).expect("vis") = Visibility::Inherited;
        propagate_transforms(&mut world);
        assert!(world.get::<InheritedVisibility>(grandchild).expect("v").0);

        // Hiding the middle entity hides only its subtree.
        *world.get_mut::<Visibility>(child).expect("vis") = Visibility::Hidden;
        propagate_transforms(&mut world);
        assert!(world.get::<InheritedVisibility>(root).expect("v").0);
        assert!(!world.get::<InheritedVisibility>(grandchild).expect("v").0);
    }

    /// Visibility-only entities resolve too: a hidden one without a `Transform` reads hidden, and
    /// a transform-less hidden parent hides its transform children. Neither gets a
    /// `GlobalTransform` it did not have.
    #[test]
    fn visibility_only_entities_resolve_and_hide_their_children() {
        let mut world = World::new();
        let lone = world.spawn(Visibility::Hidden).id();
        let group = world
            .spawn(Visibility::Hidden)
            .with_children(|p| {
                p.spawn((
                    Transform::from_translation(Vec3::new(2.0, 0.0, 0.0)),
                    Visibility::Inherited,
                ));
            })
            .id();
        let member = world.get::<Children>(group).expect("children")[0];
        propagate_transforms(&mut world);

        assert!(!world.get::<InheritedVisibility>(lone).expect("v").0);
        assert!(!world.get::<InheritedVisibility>(member).expect("v").0);
        assert!(world.get::<GlobalTransform>(lone).is_none());
        assert!(world.get::<GlobalTransform>(group).is_none());
        assert_eq!(translation_of(&world, member), Vec3::new(2.0, 0.0, 0.0));

        *world.get_mut::<Visibility>(group).expect("vis") = Visibility::Visible;
        propagate_transforms(&mut world);
        assert!(world.get::<InheritedVisibility>(member).expect("v").0);
    }

    /// After an entity stops moving, its previous-frame transform catches up on the next run, so
    /// motion vectors read zero instead of repeating the last motion forever.
    #[test]
    fn previous_global_settles_when_an_entity_stops() {
        let mut world = World::new();
        let entity = world
            .spawn(Transform::from_translation(Vec3::new(1.0, 0.0, 0.0)))
            .id();
        let prev_of = |world: &World| {
            Vec3::from(
                world
                    .get::<PreviousGlobalTransform>(entity)
                    .expect("prev")
                    .0
                    .translation,
            )
        };
        propagate_transforms(&mut world);
        // First frame after spawn: identity, by definition.
        assert_eq!(prev_of(&world), Vec3::ZERO);
        propagate_transforms(&mut world);
        assert_eq!(prev_of(&world), Vec3::new(1.0, 0.0, 0.0));

        world.get_mut::<Transform>(entity).expect("t").translation = Vec3::new(3.0, 0.0, 0.0);
        propagate_transforms(&mut world);
        assert_eq!(prev_of(&world), Vec3::new(1.0, 0.0, 0.0), "moving frame");
        assert_eq!(translation_of(&world, entity), Vec3::new(3.0, 0.0, 0.0));

        // Stopped: the next run reports no motion, and the one after touches nothing.
        propagate_transforms(&mut world);
        assert_eq!(prev_of(&world), Vec3::new(3.0, 0.0, 0.0), "stopped frame");
        let stats = world.resource::<PropagationCache>().last_run();
        assert_eq!((stats.recomputed, stats.settled), (0, 1), "{stats:?}");
        propagate_transforms(&mut world);
        let stats = world.resource::<PropagationCache>().last_run();
        assert_eq!((stats.recomputed, stats.settled), (0, 0), "{stats:?}");
    }

    /// Children of a moving parent settle as well (they were recomputed through the parent).
    #[test]
    fn previous_global_settles_for_descendants() {
        let mut world = World::new();
        let root = world
            .spawn(Transform::default())
            .with_children(|p| {
                p.spawn(Transform::from_translation(Vec3::new(0.0, 1.0, 0.0)));
            })
            .id();
        let child = world.get::<Children>(root).expect("children")[0];
        propagate_transforms(&mut world);
        propagate_transforms(&mut world);
        world.get_mut::<Transform>(root).expect("t").translation = Vec3::new(5.0, 0.0, 0.0);
        propagate_transforms(&mut world);
        propagate_transforms(&mut world);
        let prev = world.get::<PreviousGlobalTransform>(child).expect("prev").0;
        let global = world.get::<GlobalTransform>(child).expect("global").0;
        assert_eq!(prev, global);
        assert_eq!(Vec3::from(global.translation), Vec3::new(5.0, 1.0, 0.0));
    }

    /// A `ChildOf` cycle (bevy does not refuse one) must not hang the walk; the rest of the world
    /// still propagates.
    #[test]
    fn a_hierarchy_cycle_does_not_hang_propagation() {
        let mut world = World::new();
        let a = world
            .spawn(Transform::from_translation(Vec3::new(1.0, 0.0, 0.0)))
            .id();
        let b = world
            .spawn(Transform::from_translation(Vec3::new(0.0, 1.0, 0.0)))
            .id();
        world.entity_mut(b).insert(ChildOf(a));
        world.entity_mut(a).insert(ChildOf(b));
        // A transform-less cycle with a transform child: the old root search walked up through
        // transform-less parents and never returned.
        let c = world.spawn_empty().id();
        let d = world.spawn_empty().insert(ChildOf(c)).id();
        world.entity_mut(c).insert(ChildOf(d));
        world
            .spawn(Transform::from_translation(Vec3::new(0.0, 0.0, 3.0)))
            .insert(ChildOf(d));
        let healthy = world
            .spawn(Transform::from_translation(Vec3::new(7.0, 0.0, 0.0)))
            .id();
        propagate_transforms(&mut world);
        assert_eq!(translation_of(&world, healthy), Vec3::new(7.0, 0.0, 0.0));
        // A second run (with the cycle members now in the tracked map) terminates as well.
        world.get_mut::<Transform>(a).expect("t").translation = Vec3::new(2.0, 0.0, 0.0);
        propagate_transforms(&mut world);
        world.get_mut::<Transform>(healthy).expect("t").translation = Vec3::new(8.0, 0.0, 0.0);
        propagate_transforms(&mut world);
        assert_eq!(translation_of(&world, healthy), Vec3::new(8.0, 0.0, 0.0));
    }

    /// The dirty-subtree walk's cost, measured in visits (deterministic): a clean world visits
    /// nothing, and moving one leaf of a 1 + 100 + 1000 tree visits the root, its 100
    /// children and the 10 grandchildren under the moved leaf's parent, recomputing exactly one.
    #[test]
    fn walk_cost_follows_the_dirty_path() {
        let mut world = World::new();
        let root = world
            .spawn(Transform::default())
            .with_children(|p| {
                for i in 0..100 {
                    p.spawn(Transform::from_translation(Vec3::new(i as f32, 0.0, 0.0)))
                        .with_children(|p| {
                            for j in 0..10 {
                                p.spawn(Transform::from_translation(Vec3::new(0.0, j as f32, 0.0)));
                            }
                        });
                }
            })
            .id();
        propagate_transforms(&mut world);
        let stats = world.resource::<PropagationCache>().last_run();
        assert_eq!(stats.tracked, 1101);
        assert_eq!((stats.changed, stats.recomputed), (1101, 1101), "{stats:?}");

        propagate_transforms(&mut world); // settle
        propagate_transforms(&mut world);
        let stats = world.resource::<PropagationCache>().last_run();
        assert_eq!(
            (stats.roots, stats.visited, stats.recomputed, stats.settled),
            (1, 0, 0, 0),
            "clean run: {stats:?}"
        );

        let mid = world.get::<Children>(root).expect("children")[42];
        let leaf = world.get::<Children>(mid).expect("children")[7];
        world.get_mut::<Transform>(leaf).expect("t").translation.z = 9.0;
        propagate_transforms(&mut world);
        let stats = world.resource::<PropagationCache>().last_run();
        assert_eq!(
            (stats.changed, stats.visited, stats.recomputed),
            (1, 1 + 100 + 10, 1),
            "{stats:?}"
        );
        assert_eq!(
            translation_of(&world, leaf),
            Vec3::new(42.0, 7.0, 9.0),
            "the moved leaf composes with its parent"
        );
    }

    /// Detaching a transform-less grouping node takes it out of the hierarchy: its children no
    /// longer inherit the old parent's frame (they used to keep the stale pose, since nothing they
    /// carry changed). Removing a hiding group's `Visibility` likewise un-hides its children.
    #[test]
    fn entities_leaving_the_hierarchy_recompute_their_children() {
        let mut world = World::new();
        let root = world
            .spawn(Transform::from_translation(Vec3::new(10.0, 0.0, 0.0)))
            .id();
        let group = world.spawn_empty().insert(ChildOf(root)).id();
        let leaf = world
            .spawn(Transform::from_translation(Vec3::new(0.0, 1.0, 0.0)))
            .insert(ChildOf(group))
            .id();
        propagate_transforms(&mut world);
        assert_eq!(translation_of(&world, leaf), Vec3::new(10.0, 1.0, 0.0));

        world.entity_mut(group).remove::<ChildOf>();
        propagate_transforms(&mut world);
        assert_eq!(translation_of(&world, leaf), Vec3::new(0.0, 1.0, 0.0));

        let hider = world
            .spawn(Visibility::Hidden)
            .with_children(|p| {
                p.spawn((Transform::default(), Visibility::Inherited));
            })
            .id();
        let hidden = world.get::<Children>(hider).expect("children")[0];
        propagate_transforms(&mut world);
        assert!(!world.get::<InheritedVisibility>(hidden).expect("v").0);
        world.entity_mut(hider).remove::<Visibility>();
        propagate_transforms(&mut world);
        assert!(world.get::<InheritedVisibility>(hidden).expect("v").0);
    }

    /// `ChildOf` does not reject cycles. A cycle has no entry from outside (each entity has one
    /// parent), so the descent never reaches it: propagation terminates, and a normal tree
    /// beside the cycle still resolves.
    #[test]
    fn a_child_of_cycle_terminates_and_leaves_other_trees_alone() {
        let mut world = World::new();
        let a = world.spawn(Transform::from_translation(Vec3::X)).id();
        let b = world
            .spawn((Transform::from_translation(Vec3::Y), ChildOf(a)))
            .id();
        world.spawn((Transform::default(), ChildOf(b)));
        world.entity_mut(a).insert(ChildOf(b));
        let bare_a = world.spawn_empty().id();
        let bare_b = world.spawn(ChildOf(bare_a)).id();
        world.entity_mut(bare_a).insert(ChildOf(bare_b));
        let root = world
            .spawn(Transform::from_translation(Vec3::new(5.0, 0.0, 0.0)))
            .id();
        let leaf = world
            .spawn((Transform::from_translation(Vec3::Z), ChildOf(root)))
            .id();
        for _ in 0..3 {
            propagate_transforms(&mut world);
        }
        assert_eq!(translation_of(&world, leaf), Vec3::new(5.0, 0.0, 1.0));
    }

    #[test]
    fn visibility_edit_after_first_run_reaches_descendants() {
        let mut world = World::new();
        let root = world
            .spawn((Transform::default(), Visibility::Visible))
            .with_children(|p| {
                // `Visibility` brings the `InheritedVisibility` the edit must reach.
                p.spawn((Transform::default(), Visibility::Inherited))
                    .with_children(|p| {
                        p.spawn((Transform::default(), Visibility::Inherited));
                    });
            })
            .id();
        propagate_transforms(&mut world);
        let child = world.get::<Children>(root).expect("children")[0];
        let grandchild = world.get::<Children>(child).expect("children")[0];
        assert!(world.get::<InheritedVisibility>(grandchild).expect("v").0);

        world.entity_mut(root).insert(Visibility::Hidden);
        propagate_transforms(&mut world);
        assert!(!world.get::<InheritedVisibility>(child).expect("v").0);
        assert!(!world.get::<InheritedVisibility>(grandchild).expect("v").0);
    }

    /// A flat level of parentless props with nothing moved must not diff by random `World::get`,
    /// visit the roots, or build an affine. The first run still fills every global.
    #[test]
    fn clean_flat_world_skips_unchanged_roots() {
        let mut world = World::new();
        let mut ids = Vec::with_capacity(1000);
        for i in 0..1000 {
            ids.push(
                world
                    .spawn(Transform::from_translation(Vec3::new(i as f32, 1.0, 0.0)))
                    .id(),
            );
        }
        propagate_transforms(&mut world);
        propagate_transforms(&mut world);
        let stats = world.resource::<PropagationCache>().last_run();
        assert_eq!(stats.tracked, 1000, "{stats:?}");
        assert_eq!(
            (
                stats.changed,
                stats.visited,
                stats.recomputed,
                stats.snapshot_gets,
                stats.affines
            ),
            (0, 0, 0, 0, 0),
            "clean flat run: {stats:?}"
        );
        assert_eq!(translation_of(&world, ids[42]), Vec3::new(42.0, 1.0, 0.0));

        world.get_mut::<Transform>(ids[42]).expect("t").translation.x = 7.0;
        propagate_transforms(&mut world);
        let stats = world.resource::<PropagationCache>().last_run();
        assert_eq!(
            (stats.changed, stats.visited, stats.recomputed),
            (1, 1, 1),
            "one moved prop: {stats:?}"
        );
        assert_eq!(translation_of(&world, ids[42]), Vec3::new(7.0, 1.0, 0.0));
        assert_eq!(translation_of(&world, ids[43]), Vec3::new(43.0, 1.0, 0.0));
    }

    /// A `GlobalTransform` removed by hand from a clean, resolved entity comes back on the next
    /// run. The clean-root skip alone would never visit the root again, so it would stay without
    /// one until its `Transform` changed.
    #[test]
    fn a_removed_global_transform_comes_back_on_a_clean_entity() {
        let mut world = World::new();
        let root = world
            .spawn(Transform::from_translation(Vec3::new(1.0, 0.0, 0.0)))
            .id();
        let child = world
            .spawn((
                Transform::from_translation(Vec3::new(0.0, 2.0, 0.0)),
                ChildOf(root),
            ))
            .id();
        propagate_transforms(&mut world);
        propagate_transforms(&mut world);
        world.entity_mut(root).remove::<GlobalTransform>();
        world.entity_mut(child).remove::<GlobalTransform>();
        propagate_transforms(&mut world);
        assert_eq!(translation_of(&world, root), Vec3::new(1.0, 0.0, 0.0));
        assert_eq!(translation_of(&world, child), Vec3::new(1.0, 2.0, 0.0));
        // Restored once: later runs are clean again.
        propagate_transforms(&mut world);
        let stats = world.resource::<PropagationCache>().last_run();
        assert_eq!((stats.visited, stats.recomputed), (0, 0), "{stats:?}");
    }

    #[test]
    fn transformless_parent_cycle_terminates() {
        let mut world = World::new();
        let a = world.spawn_empty().id();
        let b = world.spawn(ChildOf(a)).id();
        world.entity_mut(a).insert(ChildOf(b));
        propagate_transforms(&mut world);
        assert!(world.entities().contains(a));
    }
    #[test]
    fn a_clean_snapshot_keeps_the_current_signed_zero_bits() {
        let mut world = World::new();
        let entity = world.spawn(Transform::IDENTITY).id();
        propagate_transforms(&mut world);
        world
            .get_mut::<Transform>(entity)
            .expect("transform")
            .translation
            .x = -0.0;
        propagate_transforms(&mut world);
        let cache = world.resource::<PropagationCache>();
        assert_eq!(cache.last_run().changed, 0, "PartialEq still controls dirtiness");
        let transform = cache
            .tracked
            .get(entity)
            .and_then(|entry| entry.snapshot.transform)
            .expect("snapshot");
        assert_eq!(transform.translation.x.to_bits(), (-0.0f32).to_bits());
    }

    fn change_ticks_world(mode: PropagationMode) -> (World, Vec<Entity>, Vec<Vec<Entity>>) {
        let mut world = World::new();
        world.insert_resource(mode);
        let mut parents = Vec::new();
        let mut children = Vec::new();
        for i in 0..100 {
            let parent = world
                .spawn(Transform::from_translation(Vec3::new(i as f32, 0.0, 0.0)))
                .id();
            let mut row = Vec::new();
            for j in 0..100 {
                row.push(
                    world
                        .spawn((
                            Transform::from_translation(Vec3::new(0.0, j as f32, 0.0)),
                            Static,
                            ChildOf(parent),
                        ))
                        .id(),
                );
            }
            parents.push(parent);
            children.push(row);
        }
        (world, parents, children)
    }

    /// ChangeTicks mode over 10 000 static children: moving one parent reads only that parent
    /// and walks only its subtree.
    #[test]
    fn change_ticks_mode_reads_only_the_moved_subtree() {
        let (mut world, parents, children) = change_ticks_world(PropagationMode::ChangeTicks);
        propagate_transforms(&mut world);
        let stats = world.resource::<PropagationCache>().last_run();
        assert_eq!((stats.changed, stats.recomputed), (10_100, 10_100), "{stats:?}");
        propagate_transforms(&mut world); // settle
        propagate_transforms(&mut world);
        let stats = world.resource::<PropagationCache>().last_run();
        assert_eq!(
            (
                stats.snapshot_gets,
                stats.tracked,
                stats.visited,
                stats.recomputed
            ),
            (0, 0, 0, 0),
            "clean run: {stats:?}"
        );

        world.get_mut::<Transform>(parents[42]).expect("t").translation.z = 5.0;
        propagate_transforms(&mut world);
        let stats = world.resource::<PropagationCache>().last_run();
        let subtree = 1 + children[42].len();
        assert!(stats.snapshot_gets <= subtree, "{stats:?}");
        assert_eq!(stats.snapshot_gets, 1, "only the moved parent is read: {stats:?}");
        assert_eq!(
            (stats.changed, stats.roots, stats.visited, stats.recomputed),
            (1, 1, subtree, subtree),
            "{stats:?}"
        );
        assert_eq!(translation_of(&world, children[42][7]), Vec3::new(42.0, 7.0, 5.0));
        assert_eq!(translation_of(&world, children[43][7]), Vec3::new(43.0, 7.0, 0.0));
    }

    /// Snapshot mode skips `Static` entities in its per-run scan, yet a moved static entity and
    /// the children of a moved parent still propagate.
    #[test]
    fn snapshot_mode_skips_static_entities_in_the_scan() {
        let (mut world, parents, children) = change_ticks_world(PropagationMode::Snapshot);
        propagate_transforms(&mut world);
        propagate_transforms(&mut world);
        propagate_transforms(&mut world);
        let stats = world.resource::<PropagationCache>().last_run();
        assert_eq!(
            (stats.tracked, stats.snapshot_gets, stats.visited),
            (100, 0, 0),
            "only the parents are scanned: {stats:?}"
        );

        world.get_mut::<Transform>(parents[3]).expect("t").translation.z = 2.0;
        world
            .get_mut::<Transform>(children[9][4])
            .expect("t")
            .translation
            .x = 1.0;
        propagate_transforms(&mut world);
        let stats = world.resource::<PropagationCache>().last_run();
        assert_eq!((stats.changed, stats.snapshot_gets), (2, 1), "{stats:?}");
        assert_eq!(stats.recomputed, 1 + 100 + 1, "{stats:?}");
        assert_eq!(translation_of(&world, children[3][5]), Vec3::new(3.0, 5.0, 2.0));
        assert_eq!(translation_of(&world, children[9][4]), Vec3::new(10.0, 4.0, 0.0));
    }

    /// Both modes give the same results for the same edits, including entities that gain or
    /// lose `Static`, leave the tracked set, or lose their `GlobalTransform`.
    #[test]
    fn both_modes_agree_on_a_scripted_edit_sequence() {
        fn build(mode: PropagationMode) -> (World, Vec<Entity>) {
            let mut world = World::new();
            world.insert_resource(mode);
            let root = world
                .spawn(Transform::from_translation(Vec3::new(1.0, 0.0, 0.0)))
                .id();
            let group = world.spawn(ChildOf(root)).id();
            let a = world
                .spawn((
                    Transform::from_translation(Vec3::new(0.0, 1.0, 0.0)),
                    ChildOf(group),
                ))
                .id();
            let b = world
                .spawn((
                    Transform::from_translation(Vec3::new(0.0, 0.0, 1.0)),
                    Static,
                    ChildOf(a),
                ))
                .id();
            let c = world
                .spawn((Transform::from_translation(Vec3::new(2.0, 0.0, 0.0)), Static))
                .id();
            let d = world
                .spawn((Transform::from_translation(Vec3::new(0.0, 3.0, 0.0)), ChildOf(c)))
                .id();
            let hider = world.spawn(Visibility::Hidden).id();
            let e = world
                .spawn((
                    Transform::from_translation(Vec3::new(0.0, 0.0, 4.0)),
                    ChildOf(hider),
                ))
                .id();
            (world, vec![root, group, a, b, c, d, hider, e])
        }
        type Step = fn(&mut World, &[Entity]);
        let steps: [Step; 11] = [
            |_, _| {},
            |w, e| w.get_mut::<Transform>(e[0]).expect("t").translation.y = 2.0,
            |w, e| w.get_mut::<Transform>(e[4]).expect("t").translation.x = 5.0,
            |w, e| {
                w.entity_mut(e[3]).remove::<Static>();
                w.entity_mut(e[2]).insert(Static);
            },
            |w, e| {
                w.entity_mut(e[5]).insert(ChildOf(e[3]));
            },
            |w, e| {
                w.entity_mut(e[1]).remove::<ChildOf>();
            },
            |w, e| {
                w.entity_mut(e[6]).insert(Visibility::Visible);
            },
            |w, e| {
                w.entity_mut(e[6]).remove::<Visibility>();
            },
            |w, e| {
                w.entity_mut(e[4]).remove::<GlobalTransform>();
            },
            |w, e| {
                w.entity_mut(e[2]).despawn();
            },
            |w, e| w.get_mut::<Transform>(e[4]).expect("t").translation.z = -1.0,
        ];
        let (mut snapshot, ids) = build(PropagationMode::Snapshot);
        let (mut ticks, tick_ids) = build(PropagationMode::ChangeTicks);
        assert_eq!(ids, tick_ids);
        for (index, step) in steps.iter().enumerate() {
            step(&mut snapshot, &ids);
            step(&mut ticks, &ids);
            propagate_transforms(&mut snapshot);
            propagate_transforms(&mut ticks);
            for entity in &ids {
                let state = |world: &World| {
                    world.get_entity(*entity).ok().map(|e| {
                        (
                            e.get::<GlobalTransform>().map(|g| g.0),
                            e.get::<PreviousGlobalTransform>().map(|g| g.0),
                            e.get::<InheritedVisibility>().map(|v| v.0),
                        )
                    })
                };
                assert_eq!(state(&snapshot), state(&ticks), "step {index}, entity {entity:?}");
            }
        }
    }

    /// Bit pattern of every propagation output of `entity`, or `None` once it is despawned.
    type OutputBits = Option<(Option<[u32; 12]>, Option<[u32; 12]>, Option<bool>)>;

    fn affine_bits(affine: Affine3A) -> [u32; 12] {
        affine.to_cols_array().map(f32::to_bits)
    }

    fn output_bits(world: &World, entity: Entity) -> OutputBits {
        world.get_entity(entity).ok().map(|e| {
            (
                e.get::<GlobalTransform>().map(|g| affine_bits(g.0)),
                e.get::<PreviousGlobalTransform>().map(|g| affine_bits(g.0)),
                e.get::<InheritedVisibility>().map(|v| v.0),
            )
        })
    }

    /// A vehicle-like forest: `roots` roots of 17 nodes (root, 4 sub-assemblies, 3 leaves each),
    /// with a transform-less grouping node, a hidden assembly and a `Static` leaf mixed in so
    /// every walk branch runs. Returns the world and all spawned entities, roots first per tree.
    fn parity_forest(mode: PropagationMode, roots: usize) -> (World, Vec<Entity>) {
        let mut world = World::new();
        world.insert_resource(mode);
        let mut ids = Vec::with_capacity(roots * 18);
        for i in 0..roots {
            let root = world
                .spawn((
                    Transform {
                        translation: Vec3::new(i as f32 * 3.1, 0.25, -(i as f32) * 0.7),
                        rotation: Quat::from_rotation_y(i as f32 * 0.137),
                        scale: Vec3::splat(1.0 + (i % 3) as f32 * 0.5),
                    },
                    Visibility::Inherited,
                ))
                .id();
            ids.push(root);
            let group = world.spawn(ChildOf(root)).id();
            ids.push(group);
            for sub in 0..4usize {
                let parent = if sub == 3 { group } else { root };
                let mut assembly = world.spawn((
                    Transform {
                        translation: Vec3::new(sub as f32 * 0.75 - 1.1, 0.5, 0.3),
                        rotation: Quat::from_rotation_x(sub as f32 * 0.29 + 0.01),
                        scale: Vec3::ONE,
                    },
                    ChildOf(parent),
                ));
                if sub == 2 && i % 4 == 0 {
                    assembly.insert(Visibility::Hidden);
                }
                let assembly = assembly.id();
                ids.push(assembly);
                for leaf in 0..3usize {
                    let mut child = world.spawn((
                        Transform {
                            translation: Vec3::new(0.1, leaf as f32 * 0.33, -0.2),
                            rotation: Quat::from_rotation_z(leaf as f32 * 0.41 + 0.07),
                            scale: Vec3::splat(0.9),
                        },
                        ChildOf(assembly),
                    ));
                    if leaf == 2 && sub == 1 {
                        child.insert(Static);
                    }
                    ids.push(child.id());
                }
            }
        }
        (world, ids)
    }

    /// One scripted frame of edits: moves a fraction of the roots and some leaves, and from the
    /// third frame on makes structural edits (reparenting across trees, detaching, despawning a
    /// subtree, visibility flips, a removed `GlobalTransform`, a new child).
    fn parity_edit(world: &mut World, ids: &mut Vec<Entity>, frame: usize) {
        let per_tree = 18;
        let trees = ids.len() / per_tree;
        let alive = |world: &World, e: Entity| world.get_entity(e).is_ok();
        let stride = [10, 2, 1][frame % 3];
        for tree in (frame % stride..trees).step_by(stride) {
            let root = ids[tree * per_tree];
            if alive(world, root)
                && let Some(mut transform) = world.get_mut::<Transform>(root)
            {
                transform.translation.x += 0.01 * (frame as f32 + 1.0);
                transform.rotation *= Quat::from_rotation_y(0.003);
            }
        }
        let leaf = ids[(frame * 7) % ids.len()];
        if alive(world, leaf)
            && let Some(mut transform) = world.get_mut::<Transform>(leaf)
        {
            transform.translation.y -= 0.5;
        }
        match frame {
            3 => {
                // Reparent an assembly into another tree, and detach a whole tree's group.
                let (a, b) = (ids[2], ids[per_tree * 5]);
                world.entity_mut(a).insert(ChildOf(b));
                world.entity_mut(ids[per_tree + 1]).remove::<ChildOf>();
            }
            4 => {
                // Despawn a subtree and unhide a hidden assembly.
                world.entity_mut(ids[per_tree * 2 + 6]).despawn();
                world.entity_mut(ids[10]).insert(Visibility::Visible);
            }
            5 => {
                world.entity_mut(ids[per_tree * 3]).insert(Visibility::Hidden);
                world
                    .entity_mut(ids[per_tree * 7 + 3])
                    .remove::<GlobalTransform>();
                world.entity_mut(ids[per_tree * 9 + 7]).insert(Static);
            }
            6 => {
                let parent = ids[per_tree * 4 + 2];
                let child = world
                    .spawn((
                        Transform::from_translation(Vec3::new(0.0, 0.0, 9.0)),
                        ChildOf(parent),
                    ))
                    .id();
                ids.push(child);
                world.entity_mut(ids[per_tree * 3]).remove::<Visibility>();
            }
            7 => {
                // Despawn a whole tree; another root becomes a child of a leaf.
                world.entity_mut(ids[per_tree * 6]).despawn();
                let (leaf, root) = (ids[per_tree * 8 + 4], ids[per_tree * 10]);
                world.entity_mut(root).insert(ChildOf(leaf));
            }
            _ => {}
        }
    }

    fn worker_pool(threads: usize) -> TaskPool {
        bevy_tasks::TaskPoolBuilder::new().num_threads(threads).build()
    }

    /// The parallel walk gives bit-equal outputs and equal counters to the serial walk for 1, 2,
    /// 4 and 8 workers, in both modes, over moving roots and structural edits between runs.
    #[test]
    fn parallel_walk_is_bit_equal_to_serial_for_every_worker_count() {
        let pool = worker_pool(8);
        for mode in [PropagationMode::Snapshot, PropagationMode::ChangeTicks] {
            let (mut serial, mut serial_ids) = parity_forest(mode, 40);
            let mut parallel: Vec<(usize, World, Vec<Entity>)> = [1, 2, 4, 8]
                .into_iter()
                .map(|workers| {
                    let (world, ids) = parity_forest(mode, 40);
                    (workers, world, ids)
                })
                .collect();
            for frame in 0..12 {
                parity_edit(&mut serial, &mut serial_ids, frame);
                propagate_transforms_serial(&mut serial);
                let reference = serial.resource::<PropagationCache>();
                let (ref_stats, ref_parallel) = (reference.last_run(), reference.last_run_parallel());
                assert!(!ref_parallel);
                for (workers, world, ids) in &mut parallel {
                    parity_edit(world, ids, frame);
                    propagate_transforms_with_pool(
                        world,
                        &pool,
                        PropagationParallelConfig {
                            min_dirty_roots: 1,
                            min_nodes: 1,
                            max_workers: Some(*workers),
                        },
                    );
                    assert_eq!(*ids, serial_ids, "{mode:?} frame {frame}");
                    let cache = world.resource::<PropagationCache>();
                    assert_eq!(
                        cache.last_run(),
                        ref_stats,
                        "{mode:?} frame {frame} workers {workers}"
                    );
                    let dirty_roots = cache.last_run_dirty_roots();
                    if *workers > 1 && dirty_roots > 1 {
                        assert!(cache.last_run_parallel(), "{mode:?} frame {frame}");
                        assert_eq!(cache.last_run_path(), "batched", "{mode:?} frame {frame}");
                        assert_eq!(cache.last_run_workers(), (*workers).min(dirty_roots));
                    }
                    for &entity in ids.iter() {
                        assert_eq!(
                            output_bits(world, entity),
                            output_bits(&serial, entity),
                            "{mode:?} frame {frame} workers {workers} entity {entity:?}"
                        );
                    }
                }
            }
        }
    }

    /// Only dirty subtrees are walked on the parallel path: moving 4 of 40 roots visits and
    /// recomputes exactly those 4 trees.
    #[test]
    fn parallel_walk_touches_only_dirty_subtrees() {
        let pool = worker_pool(4);
        let config = PropagationParallelConfig {
            min_dirty_roots: 2,
            min_nodes: 1,
            max_workers: Some(4),
        };
        let (mut world, ids) = parity_forest(PropagationMode::Snapshot, 40);
        for _ in 0..3 {
            propagate_transforms_with_pool(&mut world, &pool, config);
        }
        assert_eq!(world.resource::<PropagationCache>().last_run().visited, 0);
        for tree in [0, 9, 17, 33] {
            world
                .get_mut::<Transform>(ids[tree * 18])
                .expect("root")
                .translation
                .z += 1.0;
        }
        let untouched = ids[5 * 18 + 3];
        let before = output_bits(&world, untouched);
        propagate_transforms_with_pool(&mut world, &pool, config);
        let cache = world.resource::<PropagationCache>();
        assert!(cache.last_run_parallel());
        assert_eq!(cache.last_run_dirty_roots(), 4);
        let stats = cache.last_run();
        assert_eq!((stats.visited, stats.recomputed), (4 * 18, 4 * 18), "{stats:?}");
        assert_eq!(output_bits(&world, untouched), before);
    }

    /// Below the root threshold, or with one worker, the walk stays on the calling thread.
    #[test]
    fn parallel_dispatch_respects_threshold_and_worker_cap() {
        let pool = worker_pool(4);
        let (mut world, _) = parity_forest(PropagationMode::Snapshot, 8);
        propagate_transforms_with_pool(
            &mut world,
            &pool,
            PropagationParallelConfig {
                min_dirty_roots: 9,
                min_nodes: 1,
                max_workers: None,
            },
        );
        let cache = world.resource::<PropagationCache>();
        assert_eq!((cache.last_run_parallel(), cache.last_run_workers()), (false, 1));
        assert_eq!(cache.last_run_dirty_roots(), 8);

        let (mut world, _) = parity_forest(PropagationMode::Snapshot, 8);
        propagate_transforms_with_pool(
            &mut world,
            &pool,
            PropagationParallelConfig {
                min_dirty_roots: 1,
                min_nodes: 1,
                max_workers: Some(1),
            },
        );
        assert!(!world.resource::<PropagationCache>().last_run_parallel());

        let (mut world, _) = parity_forest(PropagationMode::Snapshot, 8);
        propagate_transforms_with_pool(
            &mut world,
            &pool,
            PropagationParallelConfig {
                min_dirty_roots: 1,
                min_nodes: 1,
                max_workers: None,
            },
        );
        let cache = world.resource::<PropagationCache>();
        assert!(cache.last_run_parallel());
        assert!((2..=4).contains(&cache.last_run_workers()));
    }

    /// The default config is the serial walk even when the pool has several threads and the dirty
    /// roots exceed `DEFAULT_PARALLEL_MIN_ROOTS`; opting in with `max_workers: None` at the default
    /// threshold dispatches in parallel (ADR-16261).
    #[test]
    fn default_config_walks_serially_and_parallel_is_opt_in() {
        let default = PropagationParallelConfig::default();
        assert_eq!(default.max_workers, Some(1));
        assert_eq!(default.min_dirty_roots, DEFAULT_PARALLEL_MIN_ROOTS);
        assert_eq!(default.min_nodes, DEFAULT_PARALLEL_MIN_NODES);

        let pool = worker_pool(4);
        let roots = DEFAULT_PARALLEL_MIN_ROOTS * 2;
        let (mut world, _) = parity_forest(PropagationMode::Snapshot, roots);
        propagate_transforms_with_pool(&mut world, &pool, default);
        let cache = world.resource::<PropagationCache>();
        assert_eq!((cache.last_run_parallel(), cache.last_run_workers()), (false, 1));
        assert_eq!(cache.last_run_path(), "serial");
        assert_eq!(cache.last_run_dirty_roots(), roots);

        // Without a config resource the system uses the default: serial, no pool dispatch.
        let (mut world, _) = parity_forest(PropagationMode::ChangeTicks, roots);
        propagate_transforms(&mut world);
        let cache = world.resource::<PropagationCache>();
        assert_eq!((cache.last_run_parallel(), cache.last_run_workers()), (false, 1));

        let (mut world, _) = parity_forest(PropagationMode::Snapshot, roots);
        propagate_transforms_with_pool(
            &mut world,
            &pool,
            PropagationParallelConfig {
                max_workers: None,
                ..default
            },
        );
        let cache = world.resource::<PropagationCache>();
        assert!(cache.last_run_parallel());
        assert!((2..=4).contains(&cache.last_run_workers()));

        let (mut world, _) = parity_forest(PropagationMode::Snapshot, DEFAULT_PARALLEL_MIN_ROOTS - 1);
        propagate_transforms_with_pool(
            &mut world,
            &pool,
            PropagationParallelConfig {
                max_workers: None,
                ..default
            },
        );
        assert!(!world.resource::<PropagationCache>().last_run_parallel());
    }

    /// A walked-node count under `min_nodes` stays on the serial walk even when the root count
    /// and the worker cap would otherwise dispatch, and the outputs match the serial reference.
    #[test]
    fn min_nodes_keeps_a_small_forest_on_the_serial_walk() {
        let pool = worker_pool(4);
        let config = PropagationParallelConfig {
            min_dirty_roots: 1,
            min_nodes: 10_000,
            max_workers: None,
        };
        let (mut serial, ids) = parity_forest(PropagationMode::Snapshot, 8);
        let (mut gated, ids_gated) = parity_forest(PropagationMode::Snapshot, 8);
        propagate_transforms_serial(&mut serial);
        propagate_transforms_with_pool(&mut gated, &pool, config);
        let cache = gated.resource::<PropagationCache>();
        assert_eq!(
            (
                cache.last_run_parallel(),
                cache.last_run_workers(),
                cache.last_run_path()
            ),
            (false, 1, "serial")
        );
        assert_eq!(cache.last_run(), serial.resource::<PropagationCache>().last_run());
        for (&entity, &other) in ids.iter().zip(ids_gated.iter()) {
            assert_eq!(output_bits(&gated, other), output_bits(&serial, entity));
        }
    }

    /// Whole roots stay together, and every root is covered. Chunk count matches the worker cap
    /// when there are at least that many roots.
    #[test]
    fn pack_root_ranges_balances_by_descendant_count() {
        let ranges = |sizes: &[u32]| -> Vec<(u32, u32)> {
            let mut cursor = 0u32;
            sizes
                .iter()
                .map(|&size| {
                    let start = cursor;
                    cursor += size;
                    (start, cursor)
                })
                .collect()
        };
        let pack = |sizes: &[u32], workers: usize| -> Vec<(u32, u32)> {
            let input = ranges(sizes);
            let mut out = Vec::new();
            pack_root_ranges(&input, workers, &mut out);
            let covered: u32 = out.iter().map(|(start, end)| end - start).sum();
            assert_eq!(covered, sizes.iter().sum::<u32>());
            assert_eq!(out.len(), workers.min(sizes.len()));
            out
        };
        assert_eq!(pack(&[10, 10, 10, 10], 4).len(), 4);
        assert_eq!(
            pack(&[10, 10, 10, 10, 10], 4),
            vec![(0, 20), (20, 30), (30, 40), (40, 50)]
        );
        assert_eq!(pack(&[100, 1, 1], 2), vec![(0, 100), (100, 102)]);
        let even: Vec<u32> = vec![1; 40];
        let chunks = pack(&even, 8);
        assert!(chunks.iter().all(|(start, end)| end - start == 5));
    }

    /// Seeded random hierarchies, both modes, several worker counts. The batched walk matches
    /// the serial walk's counters and component bits.
    #[test]
    fn random_hierarchies_match_the_serial_walk() {
        let pool = worker_pool(8);
        for seed in [0xA5A5_F00D_1234_5678u64, 0x0D15_EA5E_u64, 0xC0FF_EE00_u64, 7u64] {
            for mode in [PropagationMode::Snapshot, PropagationMode::ChangeTicks] {
                let (mut serial, mut serial_ids) = random_hierarchy(mode, seed);
                let mut parallel: Vec<(usize, World, Vec<Entity>)> = [1usize, 2, 4, 8]
                    .into_iter()
                    .map(|workers| {
                        let (world, ids) = random_hierarchy(mode, seed);
                        (workers, world, ids)
                    })
                    .collect();
                for frame in 0..6 {
                    random_edit(&mut serial, &mut serial_ids, frame, seed);
                    propagate_transforms_serial(&mut serial);
                    let reference = serial.resource::<PropagationCache>().last_run();
                    for (workers, world, ids) in &mut parallel {
                        random_edit(world, ids, frame, seed);
                        propagate_transforms_with_pool(
                            world,
                            &pool,
                            PropagationParallelConfig {
                                min_dirty_roots: 1,
                                min_nodes: 1,
                                max_workers: Some(*workers),
                            },
                        );
                        let cache = world.resource::<PropagationCache>();
                        assert_eq!(
                            cache.last_run(),
                            reference,
                            "seed {seed:x} {mode:?} frame {frame} workers {workers}"
                        );
                        let dirty_roots = cache.last_run_dirty_roots();
                        if *workers > 1 && dirty_roots > 1 {
                            assert!(cache.last_run_parallel());
                            assert_eq!(cache.last_run_path(), "batched");
                        } else {
                            assert_eq!(cache.last_run_path(), "serial");
                        }
                        for (&entity, &other) in ids.iter().zip(serial_ids.iter()) {
                            assert_eq!(
                                output_bits(world, entity),
                                output_bits(&serial, other),
                                "seed {seed:x} {mode:?} frame {frame} workers {workers}"
                            );
                        }
                    }
                }
            }
        }
    }

    fn xorshift64(state: &mut u64) -> u64 {
        let mut x = *state;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        *state = if x == 0 { 0x9E37_79B9_7F4A_7C15 } else { x };
        *state
    }

    /// A forest of 6 to 15 roots, depth 1 to 4, with transform-less groups, hidden nodes, static
    /// leaves and a few disabled leaves. The same seed builds the same hierarchy.
    fn random_hierarchy(mode: PropagationMode, seed: u64) -> (World, Vec<Entity>) {
        let mut world = World::new();
        world.insert_resource(mode);
        let mut rng = seed | 1;
        let mut ids = Vec::new();
        let roots = 6 + (xorshift64(&mut rng) % 10) as usize;
        for root_index in 0..roots {
            let root = world
                .spawn((
                    Transform::from_translation(Vec3::new(root_index as f32 * 1.7, 0.2, 0.0)),
                    Visibility::Inherited,
                ))
                .id();
            ids.push(root);
            let mut frontier = vec![root];
            let depth = 1 + (xorshift64(&mut rng) % 4) as usize;
            for _level in 0..depth {
                let mut next = Vec::new();
                for parent in frontier {
                    let child_count = (xorshift64(&mut rng) % 4) as usize;
                    for child_index in 0..child_count {
                        let roll = xorshift64(&mut rng) % 8;
                        let entity = if roll == 0 {
                            world.spawn(ChildOf(parent)).id()
                        } else {
                            let mut spawned = world.spawn((
                                Transform {
                                    translation: Vec3::new(child_index as f32 * 0.3, 0.4, roll as f32 * 0.05),
                                    rotation: Quat::from_rotation_y(roll as f32 * 0.17),
                                    scale: Vec3::splat(1.0),
                                },
                                ChildOf(parent),
                            ));
                            if roll == 1 {
                                spawned.insert(Visibility::Hidden);
                            }
                            if roll == 2 {
                                spawned.insert(Static);
                            }
                            spawned.id()
                        };
                        if roll == 3 {
                            world.entity_mut(entity).insert(Disabled);
                        }
                        ids.push(entity);
                        // A disabled node is a leaf. The snapshot scan does not track it, so a
                        // child of it would be a second root under a parent that still has
                        // `ChildOf`, and overlapping roots stay on the serial walk.
                        if roll != 3 {
                            next.push(entity);
                        }
                    }
                }
                if next.is_empty() {
                    break;
                }
                frontier = next;
            }
        }
        (world, ids)
    }

    /// Moves a deterministic subset and, on later frames, reparents one leaf onto another root
    /// and spawns one new child. Edits that would target a despawned entity are skipped.
    fn random_edit(world: &mut World, ids: &mut Vec<Entity>, frame: usize, seed: u64) {
        let mut rng = seed.wrapping_add(frame as u64).wrapping_mul(0x9E37_79B9);
        let step = 1 + (xorshift64(&mut rng) % 5) as usize;
        for index in (frame % step..ids.len()).step_by(step) {
            let entity = ids[index];
            if world.get_entity(entity).is_err() {
                continue;
            }
            if let Some(mut transform) = world.get_mut::<Transform>(entity) {
                transform.translation.x += 0.02 * (frame as f32 + 1.0);
            }
        }
        if frame == 2 && ids.len() > 4 {
            let leaf = ids[ids.len() - 1];
            let root = ids[0];
            if world.get_entity(leaf).is_ok() && world.get_entity(root).is_ok() && leaf != root {
                world.entity_mut(leaf).insert(ChildOf(root));
            }
        }
        if frame == 3 {
            let parent = ids[0];
            if world.get_entity(parent).is_ok() {
                let child = world
                    .spawn((
                        Transform::from_translation(Vec3::new(0.0, 2.0, frame as f32)),
                        ChildOf(parent),
                    ))
                    .id();
                ids.push(child);
            }
        }
    }

    /// Number of trees the disabled-entity tests build: more than one, so two workers dispatch.
    const DISABLED_TREES: usize = 8;

    /// The serial walk, or the parallel walk on two workers when a pool is given.
    fn run_walk(world: &mut World, pool: Option<&TaskPool>) {
        let Some(pool) = pool else {
            propagate_transforms_serial(world);
            assert!(!world.resource::<PropagationCache>().last_run_parallel());
            return;
        };
        propagate_transforms_with_pool(
            world,
            pool,
            PropagationParallelConfig {
                min_dirty_roots: 1,
                min_nodes: 1,
                max_workers: Some(2),
            },
        );
    }

    /// `DISABLED_TREES` chains of parent, middle and child, offset along x, y and z, after one
    /// propagation run. `middle_static` marks the middle entity [`Static`].
    fn disabled_chains(
        mode: PropagationMode,
        middle_static: bool,
        pool: Option<&TaskPool>,
    ) -> (World, Vec<[Entity; 3]>) {
        let mut world = World::new();
        world.insert_resource(mode);
        let chains = (0..DISABLED_TREES)
            .map(|_| {
                let parent = world
                    .spawn(Transform::from_translation(Vec3::new(1.0, 0.0, 0.0)))
                    .id();
                let middle = world
                    .spawn((
                        Transform::from_translation(Vec3::new(0.0, 2.0, 0.0)),
                        Visibility::Inherited,
                        ChildOf(parent),
                    ))
                    .id();
                if middle_static {
                    world.entity_mut(middle).insert(Static);
                }
                let child = world
                    .spawn((
                        Transform::from_translation(Vec3::new(0.0, 0.0, 3.0)),
                        ChildOf(middle),
                    ))
                    .id();
                [parent, middle, child]
            })
            .collect();
        run_walk(&mut world, pool);
        (world, chains)
    }

    /// Moves every parent while the middle entity is disabled and checks that the walk passes
    /// through it, then enables it again and checks that nothing is stale.
    fn check_child_below_disabled_follows(mode: PropagationMode, middle_static: bool) {
        let workers = worker_pool(2);
        for pool in [None, Some(&workers)] {
            let label = format!("{mode:?} parallel {}", pool.is_some());
            let (mut world, chains) = disabled_chains(mode, middle_static, pool);
            for &[_, middle, _] in &chains {
                world.entity_mut(middle).insert(Disabled);
            }
            run_walk(&mut world, pool);
            for &[parent, ..] in &chains {
                world.get_mut::<Transform>(parent).expect("parent").translation.x = 10.0;
            }
            run_walk(&mut world, pool);
            let cache = world.resource::<PropagationCache>();
            assert_eq!(cache.last_run_parallel(), pool.is_some(), "{label}");
            for &[_, middle, child] in &chains {
                assert_eq!(
                    translation_of(&world, child),
                    Vec3::new(10.0, 2.0, 3.0),
                    "{label}"
                );
                assert_eq!(
                    translation_of(&world, middle),
                    Vec3::new(10.0, 2.0, 0.0),
                    "{label}"
                );
                world.entity_mut(middle).remove::<Disabled>();
            }
            run_walk(&mut world, pool);
            for &[_, middle, child] in &chains {
                assert_eq!(
                    translation_of(&world, child),
                    Vec3::new(10.0, 2.0, 3.0),
                    "{label}"
                );
                assert_eq!(
                    translation_of(&world, middle),
                    Vec3::new(10.0, 2.0, 0.0),
                    "{label}"
                );
            }
        }
    }

    #[test]
    fn change_ticks_walk_passes_through_a_disabled_entity() {
        check_child_below_disabled_follows(PropagationMode::ChangeTicks, false);
    }

    #[test]
    fn snapshot_walk_passes_through_a_disabled_static_entity() {
        check_child_below_disabled_follows(PropagationMode::Snapshot, true);
    }

    #[test]
    fn snapshot_walk_passes_through_a_disabled_entity() {
        check_child_below_disabled_follows(PropagationMode::Snapshot, false);
    }

    /// Disabling an entity moves nothing: its enabled child keeps the world pose it had.
    #[test]
    fn disabling_a_parent_leaves_its_child_in_place() {
        let workers = worker_pool(2);
        for mode in [PropagationMode::Snapshot, PropagationMode::ChangeTicks] {
            for pool in [None, Some(&workers)] {
                let (mut world, chains) = disabled_chains(mode, false, pool);
                run_walk(&mut world, pool);
                for &[_, middle, _] in &chains {
                    world.entity_mut(middle).insert(Disabled);
                }
                for _ in 0..2 {
                    run_walk(&mut world, pool);
                    for &[_, _, child] in &chains {
                        assert_eq!(
                            translation_of(&world, child),
                            Vec3::new(1.0, 2.0, 3.0),
                            "{mode:?}"
                        );
                    }
                }
            }
        }
    }

    /// A component removed from a disabled entity is compared like one removed from an enabled
    /// entity: the entity stays tracked and its child keeps the parent frame.
    #[test]
    fn a_removal_on_a_disabled_entity_keeps_it_tracked() {
        let workers = worker_pool(2);
        for pool in [None, Some(&workers)] {
            let (mut world, chains) = disabled_chains(PropagationMode::ChangeTicks, false, pool);
            for &[_, middle, _] in &chains {
                world.entity_mut(middle).insert(Disabled).remove::<Visibility>();
            }
            run_walk(&mut world, pool);
            for &[_, _, child] in &chains {
                assert_eq!(translation_of(&world, child), Vec3::new(1.0, 2.0, 3.0));
            }
        }
    }

    /// An entity that moved in one run and is disabled before the next one still settles its
    /// previous global, so it shows no motion when it is enabled again.
    #[test]
    fn previous_global_settles_for_an_entity_disabled_after_it_moved() {
        let workers = worker_pool(2);
        for mode in [PropagationMode::Snapshot, PropagationMode::ChangeTicks] {
            for pool in [None, Some(&workers)] {
                let label = format!("{mode:?} parallel {}", pool.is_some());
                let (mut world, chains) = disabled_chains(mode, false, pool);
                run_walk(&mut world, pool);
                for &[_, middle, _] in &chains {
                    world.get_mut::<Transform>(middle).expect("middle").translation.y = 5.0;
                }
                run_walk(&mut world, pool);
                for &[_, middle, _] in &chains {
                    let previous = world.get::<PreviousGlobalTransform>(middle).expect("previous");
                    assert_eq!(previous.0.translation.y, 2.0, "{label}");
                    world.entity_mut(middle).insert(Disabled);
                }
                run_walk(&mut world, pool);
                for &[_, middle, _] in &chains {
                    let previous = world.get::<PreviousGlobalTransform>(middle).expect("previous");
                    assert_eq!(previous.0.translation.y, 5.0, "{label}");
                }
            }
        }
    }

    /// Disabling a non-static middle entity in Snapshot mode does not make its child a root: only the
    /// moved tops are walked, in parallel where asked, and both configs give the same bits.
    #[test]
    fn a_child_below_a_disabled_entity_is_no_dirty_root() {
        let workers = worker_pool(2);
        let run = |pool: Option<&TaskPool>| {
            let (mut world, chains) = disabled_chains(PropagationMode::Snapshot, false, pool);
            for &[parent, middle, _] in &chains {
                world.entity_mut(middle).insert(Disabled);
                world.get_mut::<Transform>(parent).expect("parent").translation.x = 10.0;
            }
            run_walk(&mut world, pool);
            let cache = world.resource::<PropagationCache>();
            assert_eq!(cache.last_run_parallel(), pool.is_some());
            assert_eq!(cache.last_run_dirty_roots(), DISABLED_TREES);
            for &[_, _, child] in &chains {
                assert_eq!(translation_of(&world, child), Vec3::new(10.0, 2.0, 3.0));
            }
            chains
                .iter()
                .flatten()
                .map(|&entity| output_bits(&world, entity))
                .collect::<Vec<_>>()
        };
        assert_eq!(run(None), run(Some(&workers)));
    }

    /// Globals a run has to add are inserted in the same order by both walks, so the archetype
    /// rows (and with them query order) match.
    #[test]
    fn missing_globals_are_inserted_in_the_same_order_by_both_walks() {
        let workers = worker_pool(2);
        let order = |pool: Option<&TaskPool>| {
            let mut world = World::new();
            for _ in 0..DISABLED_TREES {
                let root = world.spawn(Transform::IDENTITY).id();
                for _ in 0..3 {
                    world.spawn(ChildOf(root));
                }
            }
            run_walk(&mut world, pool);
            assert_eq!(
                world.resource::<PropagationCache>().last_run_parallel(),
                pool.is_some()
            );
            let mut groups = world.query_filtered::<Entity, (With<GlobalTransform>, Without<Transform>)>();
            groups.iter(&world).collect::<Vec<_>>()
        };
        let serial = order(None);
        assert_eq!(serial.len(), 3 * DISABLED_TREES);
        assert_eq!(serial, order(Some(&workers)));
    }

    /// Edits made while an entity is disabled are seen: the run after the edit brings its global up
    /// to date, so it is current when it is enabled again and its enabled child is placed by it, with
    /// both walks.
    #[test]
    fn an_edit_on_a_disabled_entity_is_seen_by_both_walks() {
        let workers = worker_pool(2);
        for (mode, middle_static) in [
            (PropagationMode::ChangeTicks, false),
            (PropagationMode::ChangeTicks, true),
            (PropagationMode::Snapshot, false),
            (PropagationMode::Snapshot, true),
        ] {
            for pool in [None, Some(&workers)] {
                let label = format!("{mode:?} static {middle_static} parallel {}", pool.is_some());
                let (mut world, chains) = disabled_chains(mode, middle_static, pool);
                for &[_, middle, _] in &chains {
                    world.entity_mut(middle).insert(Disabled);
                    world.get_mut::<Transform>(middle).expect("middle").translation.y = 7.0;
                }
                run_walk(&mut world, pool);
                for &[_, _, child] in &chains {
                    assert_eq!(translation_of(&world, child), Vec3::new(1.0, 7.0, 3.0), "{label}");
                }
                // A second edit together with a move of the parent: both walks read the live value.
                for &[parent, middle, _] in &chains {
                    world.get_mut::<Transform>(middle).expect("middle").translation.y = 8.0;
                    world.get_mut::<Transform>(parent).expect("parent").translation.x = 4.0;
                }
                run_walk(&mut world, pool);
                for &[_, middle, child] in &chains {
                    assert_eq!(translation_of(&world, child), Vec3::new(4.0, 8.0, 3.0), "{label}");
                    world.entity_mut(middle).remove::<Disabled>();
                }
                run_walk(&mut world, pool);
                for &[_, middle, _] in &chains {
                    assert_eq!(
                        translation_of(&world, middle),
                        Vec3::new(4.0, 8.0, 0.0),
                        "{label}"
                    );
                }
            }
        }
    }

    /// A disabled entity that joins, changes parent or leaves after the child index was built moves
    /// with its parent in both walks.
    #[test]
    fn a_disabled_child_linked_after_the_first_run_is_walked_by_both() {
        let workers = worker_pool(2);
        for mode in [PropagationMode::Snapshot, PropagationMode::ChangeTicks] {
            let run = |pool: Option<&TaskPool>| {
                let (mut world, chains) = disabled_chains(mode, false, pool);
                let late: Vec<Entity> = chains
                    .iter()
                    .map(|&[parent, ..]| {
                        world
                            .spawn((Transform::from_translation(Vec3::Z), ChildOf(parent), Disabled))
                            .id()
                    })
                    .collect();
                let step = |world: &mut World, x: f32| {
                    for &[parent, ..] in &chains {
                        world.get_mut::<Transform>(parent).expect("parent").translation.x = x;
                    }
                    run_walk(world, pool);
                    late.iter().map(|e| translation_of(world, *e)).collect::<Vec<_>>()
                };
                let joined = step(&mut world, 5.0);
                // Under the middle entity (2 m up) from here on.
                for (entity, &[_, middle, _]) in late.iter().zip(&chains) {
                    world.entity_mut(*entity).insert(ChildOf(middle));
                }
                let moved = step(&mut world, 6.0);
                for entity in &late {
                    world.entity_mut(*entity).remove::<ChildOf>();
                }
                let left = step(&mut world, 7.0);
                (joined, moved, left)
            };
            let serial = run(None);
            assert_eq!(
                serial.0,
                vec![Vec3::new(5.0, 0.0, 1.0); DISABLED_TREES],
                "{mode:?}"
            );
            assert_eq!(
                serial.1,
                vec![Vec3::new(6.0, 2.0, 1.0); DISABLED_TREES],
                "{mode:?}"
            );
            assert_eq!(serial, run(Some(&workers)), "{mode:?}");
        }
    }
}
