// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2025 Erin Catto
// Ported from Box3D (https://github.com/erincatto/box3d, commit c49bcc63b0a4adabab43042cdcafd6cf9d5cedf3),
// src/broad_phase.c, src/shape.c (b3ComputeShapeMargin, b3UpdateShapeAABBs), src/solver.c (the enlarge
// rule) and include/box3d/collision.h (b3ShouldShapesCollide), MIT licence.
//! The tree broadphase: three [`AabbTree`]s by body kind, moved-proxy marking, the pair search and the
//! persistent pair set (ADR-14235).
//!
//! Each proxy has a caller-chosen `u32` id, a fat box, a [`ProxyKind`], a [`PairFilter`] and a body id.
//! Creating or moving a proxy marks it; [`BroadPhasePairs::update_pairs`] refits the dynamic and
//! kinematic trees, collides the moved part of the dynamic tree with itself and the dynamic tree with
//! the static and kinematic trees (only moved subtrees are visited), and reports every new overlapping
//! pair that passes the filter, sorted by key. A pair stays in the set until
//! [`BroadPhasePairs::end_disjoint_pairs`] finds the fat boxes apart or a proxy is destroyed.
//!
//! **Ids.** Give proxies dense ids, `0..n`. The record table has one slot for every id up to the highest
//! one created, and [`DetState::save`] and [`StateHash`] walk the whole table, so one sparse id costs
//! memory on every step and time on every save and hash. [`BroadPhasePairs::create_proxy`] refuses an id
//! above [`MAX_PROXY_ID`] with [`ProxyError::IdTooLarge`], so a stray id is an error and never a huge
//! allocation.
//!
//! Upstream marks a new static proxy only on request; here every new proxy is marked, so a static
//! created over a sleeping body still forms its pair. The pair search is single-threaded, and the new
//! keys are sorted before they enter the set, so nothing depends on traversal order or tree layout.
//!
//! **State.** The proxies (fat box, kind, filter, body, pending mark) and the pair set are state:
//! [`DetState`] saves them and [`StateHash`] folds them in ascending id and key order. The trees are
//! derived: a load re-inserts the proxies in ascending id and fully rebuilds each tree.
//!
//! [`TreeBroadPhase`] adapts this type to [`crate::broad::BroadPhase`].

use core::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

use crate::aabb_tree::{AabbTree, Node};
use crate::broad::{BroadPhase, Proxy, can_pair};
use crate::constants::{AABB_MARGIN_FRACTION, MAX_AABB_MARGIN};
use crate::float::det_min;
use crate::hash::{Mix, StateHash};
use crate::linalg::Aabb;
use crate::solver::tasks::{SerialExecutor, TaskExecutor, block_partition_with_factor};
use crate::state::{DetReadLimits, DetReader, DetState, DetStateError, DetWriter};

/// Which tree a proxy lives in. Pairs need at least one dynamic member.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ProxyKind {
    /// Never moves on its own; pairs only with dynamic proxies.
    Static = 0,
    /// Moves by velocity; pairs only with dynamic proxies.
    Kinematic = 1,
    /// Simulated; pairs with everything.
    Dynamic = 2,
}

impl ProxyKind {
    fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Static),
            1 => Some(Self::Kinematic),
            2 => Some(Self::Dynamic),
            _ => None,
        }
    }
}

/// Box3D's collision filter: category and mask bits plus a group index.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PairFilter {
    /// The categories this proxy belongs to.
    pub category_bits: u64,
    /// The categories this proxy collides with.
    pub mask_bits: u64,
    /// Equal non-zero groups always collide when positive and never when negative; zero defers to the
    /// bits.
    pub group_index: i32,
}

impl PairFilter {
    /// Every category, every mask bit, no group.
    pub const DEFAULT: Self = Self {
        category_bits: 1,
        mask_bits: u64::MAX,
        group_index: 0,
    };

    /// Box3D's `b3ShouldShapesCollide`.
    pub fn should_collide(self, other: Self) -> bool {
        if self.group_index == other.group_index && self.group_index != 0 {
            return self.group_index > 0;
        }
        (self.mask_bits & other.category_bits) != 0 && (self.category_bits & other.mask_bits) != 0
    }
}

impl Default for PairFilter {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// A moving shape's fat-box margin from its size measure (Box3D's `b3ComputeShapeMargin`: the
/// distance from the center to the farthest point): an eighth of it, capped at [`MAX_AABB_MARGIN`].
pub fn aabb_margin(extent: f32) -> f32 {
    det_min(MAX_AABB_MARGIN, AABB_MARGIN_FRACTION * extent)
}

/// The enlarge rule: when `fat` no longer contains `aabb`, replace it with `aabb` grown by `margin` and
/// return true (the proxy must then be moved); otherwise leave it alone.
pub fn update_fat_aabb(fat: &mut Aabb, aabb: Aabb, margin: f32) -> bool {
    if fat.contains(aabb) {
        return false;
    }
    *fat = aabb.inflate(margin);
    true
}

/// The pair key: the lower id in the high word, the higher in the low word. Sorting keys sorts pairs
/// lexicographically.
pub const fn pair_key(a: u32, b: u32) -> u64 {
    if a < b {
        ((a as u64) << 32) | b as u64
    } else {
        ((b as u64) << 32) | a as u64
    }
}

/// The two ids of a key, lower first.
pub const fn pair_ids(key: u64) -> (u32, u32) {
    ((key >> 32) as u32, key as u32)
}

/// The largest proxy id [`BroadPhasePairs::create_proxy`] accepts.
///
/// The record table holds every id from `0` up to the highest one created, so the id has a bound: a
/// slot is 64 bytes, so the table is 1 GiB at the limit. The table is also one sequence of the saved
/// state, and this keeps it at or below the element count [`DetReadLimits::DEFAULT`] reads, so every
/// broadphase that can be built can also be saved and loaded.
pub const MAX_PROXY_ID: u32 = (1 << 24) - 1;

/// The record table's longest length: every id from `0` to [`MAX_PROXY_ID`].
const MAX_RECORDS: usize = MAX_PROXY_ID as usize + 1;

// The record table is one sequence of the saved state and must stay loadable under the default limits.
const _: () = assert!(MAX_RECORDS <= DetReadLimits::DEFAULT.max_len as usize);

/// A misuse of the proxy API.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProxyError {
    /// `create_proxy` with an id that is already live.
    IdInUse(u32),
    /// `move_proxy` or `destroy_proxy` with an id that is not live.
    UnknownId(u32),
    /// `create_proxy` with an id above [`MAX_PROXY_ID`]. Nothing was created.
    IdTooLarge(u32),
}

impl core::fmt::Display for ProxyError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::IdInUse(id) => write!(f, "broadphase proxy {id} already exists"),
            Self::UnknownId(id) => write!(f, "broadphase proxy {id} does not exist"),
            Self::IdTooLarge(id) => {
                write!(f, "broadphase proxy id {id} is above the limit {MAX_PROXY_ID}")
            }
        }
    }
}

impl std::error::Error for ProxyError {}

/// Whether `id` is in the range [`BroadPhasePairs::create_proxy`] accepts.
fn check_proxy_id(id: u32) -> Result<(), ProxyError> {
    if id > MAX_PROXY_ID {
        return Err(ProxyError::IdTooLarge(id));
    }
    Ok(())
}

const NULL_PAIR_LINK: u32 = u32::MAX;

#[derive(Clone, Copy, Debug, PartialEq)]
struct Record {
    kind: ProxyKind,
    tree_proxy: i32,
    fat: Aabb,
    filter: PairFilter,
    body: u32,
    pending: bool,
    /// Head index in [`FlatPairSet::entries`] of pairs touching this proxy (`NULL_PAIR_LINK` if none).
    /// Derived from the pair set and never saved or hashed.
    head_pair: u32,
}

#[derive(Clone, Copy, Debug)]
struct PairEntry {
    key: u64,
    prev: [u32; 2],
    next: [u32; 2],
}

#[inline(always)]
const fn edge_of(key: u64, proxy_id: u32) -> usize {
    let (a, _) = pair_ids(key);
    if a == proxy_id { 0 } else { 1 }
}

#[inline(always)]
const fn hash_u64_slot(key: u64, shift: u32) -> usize {
    (key.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> shift) as usize
}

/// Deterministic open-addressed pair set with dense entry storage and per-proxy intrusive lists.
///
/// Uses backward-shift linear probing (no tombstones) and zero `std::collections::HashSet`
/// iteration; sorted order is materialized on demand into a reusable scratch buffer for
/// [`StateHash`], [`DetState`] and [`BroadPhasePairs::pairs`].
#[derive(Default)]
struct FlatPairSet {
    entries: Vec<PairEntry>,
    /// Power-of-two open-addressed index table storing `entry_idx + 1` (`0` = empty).
    slots: Vec<u32>,
    shift: u32,
    /// Reusable buffer for [`Self::with_sorted_keys`] so repeated snapshots and hashes never
    /// allocate after warmup (derived, never saved or hashed).
    sorted_scratch: Mutex<Vec<u64>>,
}

impl Clone for FlatPairSet {
    fn clone(&self) -> Self {
        Self {
            entries: self.entries.clone(),
            slots: self.slots.clone(),
            shift: self.shift,
            sorted_scratch: Mutex::new(Vec::new()),
        }
    }
}

impl core::fmt::Debug for FlatPairSet {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("FlatPairSet")
            .field("len", &self.entries.len())
            .finish()
    }
}

impl FlatPairSet {
    #[inline]
    fn len(&self) -> usize {
        self.entries.len()
    }

    #[inline]
    fn contains(&self, key: u64) -> bool {
        if self.slots.is_empty() {
            return false;
        }
        let mask = self.slots.len() - 1;
        let mut slot = hash_u64_slot(key, self.shift);
        loop {
            let val = self.slots[slot];
            if val == 0 {
                return false;
            }
            if self.entries[(val - 1) as usize].key == key {
                return true;
            }
            slot = (slot + 1) & mask;
        }
    }

    fn grow(&mut self, min_entries: usize) {
        let new_slots = min_entries.saturating_mul(2).max(16).next_power_of_two();
        self.slots.clear();
        self.slots.resize(new_slots, 0);
        self.shift = 64 - new_slots.trailing_zeros();
        let mask = new_slots - 1;
        for (idx, entry) in self.entries.iter().enumerate() {
            let mut slot = hash_u64_slot(entry.key, self.shift);
            while self.slots[slot] != 0 {
                slot = (slot + 1) & mask;
            }
            self.slots[slot] = (idx + 1) as u32;
        }
    }

    fn reserve(&mut self, additional: usize) {
        let needed = self.entries.len().saturating_add(additional);
        self.entries.reserve(additional);
        if needed.saturating_mul(2) > self.slots.len() {
            self.grow(needed);
        }
    }

    fn insert(&mut self, key: u64, records: &mut [Option<Record>]) -> bool {
        if (self.entries.len() + 1).saturating_mul(2) > self.slots.len() {
            self.grow(self.entries.len() + 1);
        }
        let mask = self.slots.len() - 1;
        let mut slot = hash_u64_slot(key, self.shift);
        loop {
            let val = self.slots[slot];
            if val == 0 {
                break;
            }
            if self.entries[(val - 1) as usize].key == key {
                return false;
            }
            slot = (slot + 1) & mask;
        }

        let idx = self.entries.len() as u32;
        let (a, b) = pair_ids(key);
        let mut entry = PairEntry {
            key,
            prev: [NULL_PAIR_LINK; 2],
            next: [NULL_PAIR_LINK; 2],
        };
        for (edge, id) in [(0usize, a), (1usize, b)] {
            if let Some(Some(rec)) = records.get_mut(id as usize) {
                let old_head = rec.head_pair;
                entry.next[edge] = old_head;
                rec.head_pair = idx;
                if old_head != NULL_PAIR_LINK {
                    let oe = edge_of(self.entries[old_head as usize].key, id);
                    self.entries[old_head as usize].prev[oe] = idx;
                }
            }
        }
        self.entries.push(entry);
        self.slots[slot] = idx + 1;
        true
    }

    fn remove(&mut self, key: u64, records: &mut [Option<Record>]) -> bool {
        if self.slots.is_empty() {
            return false;
        }
        let mask = self.slots.len() - 1;
        let mut slot = hash_u64_slot(key, self.shift);
        let idx = loop {
            let val = self.slots[slot];
            if val == 0 {
                return false;
            }
            let cand = (val - 1) as usize;
            if self.entries[cand].key == key {
                break cand;
            }
            slot = (slot + 1) & mask;
        };

        // 1. Unlink `idx` from both endpoint proxy lists while all indices are still valid.
        let removed = self.entries[idx];
        let (a, b) = pair_ids(removed.key);
        for (edge, id) in [(0usize, a), (1usize, b)] {
            let prev = removed.prev[edge];
            let next = removed.next[edge];
            if prev != NULL_PAIR_LINK {
                let pe = edge_of(self.entries[prev as usize].key, id);
                self.entries[prev as usize].next[pe] = next;
            } else if let Some(Some(rec)) = records.get_mut(id as usize) {
                rec.head_pair = next;
            }
            if next != NULL_PAIR_LINK {
                let ne = edge_of(self.entries[next as usize].key, id);
                self.entries[next as usize].prev[ne] = prev;
            }
        }

        // 2. Backward-shift delete `slot` in `self.slots` before `swap_remove` mutates `entries`.
        let mut hole = slot;
        let mut cur = (hole + 1) & mask;
        loop {
            let val = self.slots[cur];
            if val == 0 {
                self.slots[hole] = 0;
                break;
            }
            let home = hash_u64_slot(self.entries[(val - 1) as usize].key, self.shift);
            let dist_cur = cur.wrapping_sub(home) & mask;
            let dist_hole = hole.wrapping_sub(home) & mask;
            if dist_hole < dist_cur {
                self.slots[hole] = val;
                hole = cur;
            }
            cur = (cur + 1) & mask;
        }

        // 3. Swap-remove `entries[idx]` and relink the moved tail entry if `idx != last`.
        let last = self.entries.len() - 1;
        self.entries.swap_remove(idx);
        if idx < last {
            let moved = self.entries[idx];
            let old_val = (last + 1) as u32;
            let mut s = hash_u64_slot(moved.key, self.shift);
            while self.slots[s] != old_val {
                s = (s + 1) & mask;
            }
            self.slots[s] = (idx + 1) as u32;

            let (ma, mb) = pair_ids(moved.key);
            for (edge, id) in [(0usize, ma), (1usize, mb)] {
                let prev = moved.prev[edge];
                let next = moved.next[edge];
                if prev != NULL_PAIR_LINK {
                    let pe = edge_of(self.entries[prev as usize].key, id);
                    self.entries[prev as usize].next[pe] = idx as u32;
                } else if let Some(Some(rec)) = records.get_mut(id as usize) {
                    rec.head_pair = idx as u32;
                }
                if next != NULL_PAIR_LINK {
                    let ne = edge_of(self.entries[next as usize].key, id);
                    self.entries[next as usize].prev[ne] = idx as u32;
                }
            }
        }
        true
    }

    fn sorted_keys_into(&self, out: &mut Vec<u64>) {
        out.clear();
        out.reserve(self.entries.len());
        out.extend(self.entries.iter().map(|e| e.key));
        out.sort_unstable();
    }

    fn sorted_keys(&self) -> Vec<u64> {
        let mut out = Vec::with_capacity(self.entries.len());
        self.sorted_keys_into(&mut out);
        out
    }

    fn with_sorted_keys(&self, mut visit: impl FnMut(&[u64])) {
        if self.entries.is_empty() {
            visit(&[]);
            return;
        }
        let mut scratch = match self.sorted_scratch.lock() {
            Ok(guard) => guard,
            Err(poison) => poison.into_inner(),
        };
        self.sorted_keys_into(&mut scratch);
        visit(&scratch);
    }
}

/// Independent AABB-tree search task executed during parallel `update_pairs_with`.
#[derive(Clone, Copy, Debug)]
enum TreeTask {
    Cross { kind_b: u8, a: Node, b: Node },
    SelfSubtree(usize),
}

/// Reusable traversal stacks for [`BroadPhasePairs::update_pairs`] (derived, never saved or hashed).
#[derive(Clone, Debug, Default)]
struct WalkScratch {
    pair_stack: Vec<(usize, usize)>,
    proxy_stack: Vec<usize>,
    subtree_stack: Vec<usize>,
}

/// The tree broadphase. See the module docs.
#[derive(Clone, Debug, Default)]
pub struct BroadPhasePairs {
    trees: [AabbTree; 3],
    records: Vec<Option<Record>>,
    pairs: FlatPairSet,
    pending: Vec<u32>,
    candidates: Vec<u64>,
    walk: WalkScratch,
    /// Proxy ids whose fat box moved since the last `end_disjoint_pairs` call (derived).
    dirty_disjoint: Vec<u32>,
    /// Force a full pair-set scan on the next `end_disjoint_pairs` call (e.g. after `DetState::load`).
    dirty_disjoint_full: bool,
}

impl BroadPhasePairs {
    /// An empty broadphase.
    pub fn new() -> Self {
        Self::default()
    }

    /// The tree holding proxies of `kind`. Its user values are the proxy ids.
    pub fn tree(&self, kind: ProxyKind) -> &AabbTree {
        &self.trees[kind as usize]
    }

    /// The number of live proxies.
    pub fn proxy_count(&self) -> usize {
        self.trees.iter().map(AabbTree::proxy_count).sum()
    }

    /// The number of pairs in the set.
    pub fn pair_count(&self) -> usize {
        self.pairs.len()
    }

    /// Every pair in the set, in key order.
    pub fn pairs(&self) -> impl Iterator<Item = u64> + '_ {
        self.pairs.sorted_keys().into_iter()
    }

    /// Visit every live pair key without allocating (unspecified order).
    #[cfg(debug_assertions)]
    pub(crate) fn visit_pairs(&self, mut visit: impl FnMut(u64)) {
        for entry in &self.pairs.entries {
            visit(entry.key);
        }
    }

    /// Whether the set holds the pair of `a` and `b`.
    pub fn contains_pair(&self, a: u32, b: u32) -> bool {
        self.pairs.contains(pair_key(a, b))
    }

    fn for_each_pair_of(&self, id: u32, mut visit: impl FnMut(u64)) {
        let Some(rec) = self.record(id) else {
            return;
        };
        let mut cur = rec.head_pair;
        while cur != NULL_PAIR_LINK {
            let entry = self.pairs.entries[cur as usize];
            visit(entry.key);
            cur = entry.next[edge_of(entry.key, id)];
        }
    }

    fn record(&self, id: u32) -> Option<&Record> {
        self.records.get(id as usize).and_then(Option::as_ref)
    }

    /// A live proxy's fat box.
    pub fn fat_aabb(&self, id: u32) -> Option<Aabb> {
        self.record(id).map(|r| r.fat)
    }

    /// A live proxy's kind.
    pub fn kind(&self, id: u32) -> Option<ProxyKind> {
        self.record(id).map(|r| r.kind)
    }

    /// A live proxy's filter.
    pub fn filter(&self, id: u32) -> Option<PairFilter> {
        self.record(id).map(|r| r.filter)
    }

    /// Add a proxy. It is marked, so the next [`Self::update_pairs`] pairs it with everything it
    /// overlaps. Proxies sharing a `body` never pair. An id above [`MAX_PROXY_ID`] or one that is
    /// already live is refused, and nothing changes.
    pub fn create_proxy(
        &mut self,
        id: u32,
        fat_aabb: Aabb,
        kind: ProxyKind,
        filter: PairFilter,
        body: u32,
    ) -> Result<(), ProxyError> {
        check_proxy_id(id)?;
        let slot = id as usize;
        if self.records.len() <= slot {
            self.records.resize(slot + 1, None);
        }
        if self.records[slot].is_some() {
            return Err(ProxyError::IdInUse(id));
        }
        let tree_proxy =
            self.trees[kind as usize].create_proxy(fat_aabb, filter.category_bits, id as u64, true);
        self.records[slot] = Some(Record {
            kind,
            tree_proxy,
            fat: fat_aabb,
            filter,
            body,
            pending: true,
            head_pair: NULL_PAIR_LINK,
        });
        self.pending.push(id);
        Ok(())
    }

    /// Give a proxy a new fat box and mark it. Dynamic and kinematic proxies keep their leaf and only
    /// flag the path (the next update refits); a static proxy is removed and reinserted.
    pub fn move_proxy(&mut self, id: u32, fat_aabb: Aabb) -> Result<(), ProxyError> {
        let Some(record) = self.records.get_mut(id as usize).and_then(Option::as_mut) else {
            return Err(ProxyError::UnknownId(id));
        };
        record.fat = fat_aabb;
        let tree = &mut self.trees[record.kind as usize];
        match record.kind {
            ProxyKind::Static => tree.move_proxy(record.tree_proxy, fat_aabb, true),
            ProxyKind::Kinematic | ProxyKind::Dynamic => tree.mark_proxy_moved(record.tree_proxy, fat_aabb),
        }
        if !record.pending {
            record.pending = true;
            self.pending.push(id);
        }
        if !self.dirty_disjoint_full {
            self.dirty_disjoint.push(id);
        }
        Ok(())
    }

    /// Remove a proxy and every pair it is in; the removed keys are appended to `ended` in key order.
    pub fn destroy_proxy(&mut self, id: u32, ended: &mut Vec<u64>) -> Result<(), ProxyError> {
        let Some(record) = self.records.get_mut(id as usize).and_then(Option::take) else {
            return Err(ProxyError::UnknownId(id));
        };
        self.trees[record.kind as usize].destroy_proxy(record.tree_proxy);
        if record.pending {
            self.pending.retain(|&p| p != id);
        }
        let start = ended.len();
        let mut cur = record.head_pair;
        while cur != NULL_PAIR_LINK {
            let entry = self.pairs.entries[cur as usize];
            ended.push(entry.key);
            cur = entry.next[edge_of(entry.key, id)];
        }
        ended[start..].sort_unstable();
        for &key in &ended[start..] {
            self.pairs.remove(key, &mut self.records);
        }
        Ok(())
    }

    /// Refit the dynamic and kinematic trees so queries see the marked proxies' boxes. The pair
    /// update does this itself.
    pub fn refit_trees(&mut self) {
        self.trees[ProxyKind::Kinematic as usize].refit();
        self.trees[ProxyKind::Dynamic as usize].refit();
    }

    /// Find the new pairs: every overlapping pair with at least one marked member and one dynamic
    /// member that passes the filter and is not in the set yet. They join the set and are appended to
    /// `begun` in key order. Then the marks are cleared and the moved part of the dynamic and
    /// kinematic trees is rebuilt.
    pub fn update_pairs(&mut self, begun: &mut Vec<u64>) {
        self.update_pairs_with(&SerialExecutor, 1, begun);
    }

    /// Parallel-capable variant of [`Self::update_pairs`]: expands top-level tree cross-pair tasks
    /// across `workers` threads on `executor` when enough proxies moved, producing bit-identical
    /// sorted `begun` keys.
    pub(crate) fn update_pairs_with(
        &mut self,
        executor: &dyn TaskExecutor,
        workers: usize,
        begun: &mut Vec<u64>,
    ) {
        let _span = tracing::trace_span!("phys_broadphase_update_pairs").entered();
        self.refit_trees();

        let mut candidates = core::mem::take(&mut self.candidates);
        candidates.clear();

        let run_parallel = workers > 1 && self.pending.len() >= 1024;
        if run_parallel {
            let trees = &self.trees;
            let dn = trees[ProxyKind::Dynamic as usize].nodes();
            let target_tasks = workers.saturating_mul(16).max(32);
            let mut seeds: Vec<TreeTask> = Vec::with_capacity(target_tasks * 2);
            let mut ready: Vec<TreeTask> = Vec::with_capacity(target_tasks * 2);
            for kind in [ProxyKind::Static, ProxyKind::Kinematic] {
                let on = trees[kind as usize].nodes();
                if test_pair(&dn[0], &on[0]) {
                    seeds.push(TreeTask::Cross {
                        kind_b: kind as u8,
                        a: dn[0],
                        b: on[0],
                    });
                }
            }
            if dn[0].is_moved() && !dn[0].is_leaf() {
                seeds.push(TreeTask::SelfSubtree(dn[0].index()));
            }
            let mut head = 0usize;
            while head < seeds.len() && (seeds.len() - head + ready.len()) < target_tasks {
                let task = seeds[head];
                head += 1;
                match task {
                    TreeTask::SelfSubtree(pair) => {
                        let left = dn[pair];
                        let right = dn[pair + 1];
                        if test_pair(&left, &right) {
                            seeds.push(TreeTask::Cross {
                                kind_b: ProxyKind::Dynamic as u8,
                                a: left,
                                b: right,
                            });
                        }
                        if left.is_moved() && !left.is_leaf() {
                            seeds.push(TreeTask::SelfSubtree(left.index()));
                        }
                        if right.is_moved() && !right.is_leaf() {
                            seeds.push(TreeTask::SelfSubtree(right.index()));
                        }
                    }
                    TreeTask::Cross { kind_b, a, b } => {
                        if !a.is_leaf() && !b.is_leaf() {
                            let nb = trees[kind_b as usize].nodes();
                            let pa = a.index();
                            let pb = b.index();
                            for i in 0..2 {
                                for j in 0..2 {
                                    let na = dn[pa + i];
                                    let nb_node = nb[pb + j];
                                    if test_pair(&na, &nb_node) {
                                        seeds.push(TreeTask::Cross {
                                            kind_b,
                                            a: na,
                                            b: nb_node,
                                        });
                                    }
                                }
                            }
                        } else {
                            ready.push(task);
                        }
                    }
                }
            }
            ready.extend_from_slice(&seeds[head..]);

            if ready.len() >= 2 {
                let task_count = workers.min(ready.len());
                let next_task = AtomicUsize::new(0);
                let collected: Mutex<Vec<Vec<u64>>> = Mutex::new(Vec::with_capacity(task_count));
                let pairs_ref = &self.pairs;
                let records_ref = &self.records;
                let ready_ref = &ready;
                executor.run_workers(task_count, &|_| {
                    let mut walk = WalkScratch::default();
                    let mut local: Vec<u64> = Vec::new();
                    let mut push = |a: u32, b: u32| {
                        let key = pair_key(a, b);
                        if !pairs_ref.contains(key) && pair_passes_filter(records_ref, key) {
                            local.push(key);
                        }
                    };
                    loop {
                        let idx = next_task.fetch_add(1, Ordering::Relaxed);
                        if idx >= ready_ref.len() {
                            break;
                        }
                        match ready_ref[idx] {
                            TreeTask::Cross { kind_b, a, b } => {
                                let nb = trees[kind_b as usize].nodes();
                                collide_cross_pairs(dn, nb, a, b, &mut walk, &mut push);
                            }
                            TreeTask::SelfSubtree(root_pair) => {
                                walk.subtree_stack.clear();
                                walk.subtree_stack.push(root_pair);
                                while let Some(pair) = walk.subtree_stack.pop() {
                                    let left = dn[pair];
                                    let right = dn[pair + 1];
                                    collide_cross_pairs(dn, dn, left, right, &mut walk, &mut push);
                                    if left.is_moved() && !left.is_leaf() {
                                        walk.subtree_stack.push(left.index());
                                    }
                                    if right.is_moved() && !right.is_leaf() {
                                        walk.subtree_stack.push(right.index());
                                    }
                                }
                            }
                        }
                    }
                    if !local.is_empty() {
                        local.sort_unstable();
                        local.dedup();
                        let mut guard = collected.lock().unwrap_or_else(|e| e.into_inner());
                        guard.push(local);
                    }
                });
                let batches = collected.into_inner().unwrap_or_else(|e| e.into_inner());
                let total: usize = batches.iter().map(Vec::len).sum();
                candidates.reserve(total);
                for batch in batches {
                    candidates.extend_from_slice(&batch);
                }
            } else if let Some(&task) = ready.first() {
                let mut walk = core::mem::take(&mut self.walk);
                let pairs_ref = &self.pairs;
                let records_ref = &self.records;
                let mut push = |a: u32, b: u32| {
                    let key = pair_key(a, b);
                    if !pairs_ref.contains(key) && pair_passes_filter(records_ref, key) {
                        candidates.push(key);
                    }
                };
                match task {
                    TreeTask::Cross { kind_b, a, b } => {
                        let nb = trees[kind_b as usize].nodes();
                        collide_cross_pairs(dn, nb, a, b, &mut walk, &mut push);
                    }
                    TreeTask::SelfSubtree(root_pair) => {
                        walk.subtree_stack.clear();
                        walk.subtree_stack.push(root_pair);
                        while let Some(pair) = walk.subtree_stack.pop() {
                            let left = dn[pair];
                            let right = dn[pair + 1];
                            collide_cross_pairs(dn, dn, left, right, &mut walk, &mut push);
                            if left.is_moved() && !left.is_leaf() {
                                walk.subtree_stack.push(left.index());
                            }
                            if right.is_moved() && !right.is_leaf() {
                                walk.subtree_stack.push(right.index());
                            }
                        }
                    }
                }
                self.walk = walk;
            }
        } else {
            let mut walk = core::mem::take(&mut self.walk);
            {
                let dynamic = &self.trees[ProxyKind::Dynamic as usize];
                let dn = dynamic.nodes();
                let pairs_ref = &self.pairs;
                let records_ref = &self.records;
                let mut push = |a: u32, b: u32| {
                    let key = pair_key(a, b);
                    if !pairs_ref.contains(key) && pair_passes_filter(records_ref, key) {
                        candidates.push(key);
                    }
                };
                for kind in [ProxyKind::Static, ProxyKind::Kinematic] {
                    let on = self.trees[kind as usize].nodes();
                    collide_cross_pairs(dn, on, dn[0], on[0], &mut walk, &mut push);
                }
                if dn[0].is_moved() && !dn[0].is_leaf() {
                    walk.subtree_stack.clear();
                    walk.subtree_stack.push(dn[0].index());
                    while let Some(pair) = walk.subtree_stack.pop() {
                        let left = dn[pair];
                        let right = dn[pair + 1];
                        collide_cross_pairs(dn, dn, left, right, &mut walk, &mut push);
                        if left.is_moved() && !left.is_leaf() {
                            walk.subtree_stack.push(left.index());
                        }
                        if right.is_moved() && !right.is_leaf() {
                            walk.subtree_stack.push(right.index());
                        }
                    }
                }
            }
            self.walk = walk;
        }

        candidates.sort_unstable();
        candidates.dedup();
        if !candidates.is_empty() {
            begun.extend_from_slice(&candidates);
            self.pairs.reserve(candidates.len());
            for &key in &candidates {
                self.pairs.insert(key, &mut self.records);
            }
        }
        self.candidates = candidates;

        self.trees[ProxyKind::Static as usize].clear_moved();
        self.trees[ProxyKind::Dynamic as usize].rebuild(false);
        self.trees[ProxyKind::Kinematic as usize].rebuild(false);
        for id in self.pending.drain(..) {
            if let Some(Some(record)) = self.records.get_mut(id as usize) {
                record.pending = false;
            }
        }
    }

    /// Remove every pair whose fat boxes no longer overlap; the removed keys are appended to `ended`
    /// in key order.
    pub fn end_disjoint_pairs(&mut self, ended: &mut Vec<u64>) {
        self.end_disjoint_pairs_with(&SerialExecutor, 1, true, ended);
    }

    /// Parallel-capable variant of [`Self::end_disjoint_pairs`]: scans the contiguous pair table in
    /// parallel on full scans when the pair set is large; sorts `ended` when `sort_output` is true.
    pub(crate) fn end_disjoint_pairs_with(
        &mut self,
        executor: &dyn TaskExecutor,
        workers: usize,
        sort_output: bool,
        ended: &mut Vec<u64>,
    ) {
        let _span = tracing::trace_span!("phys_broadphase_end_pairs").entered();
        if !self.dirty_disjoint_full && self.dirty_disjoint.is_empty() {
            return;
        }
        let start = ended.len();
        let dirty_threshold = 64usize.saturating_mul(workers.max(1));
        let use_dirty = !self.dirty_disjoint_full
            && self.dirty_disjoint.len() < 4096
            && self.dirty_disjoint.len().saturating_mul(dirty_threshold) < self.pairs.len();
        if use_dirty {
            self.dirty_disjoint.sort_unstable();
            self.dirty_disjoint.dedup();
            for &id in &self.dirty_disjoint {
                let Some(rid) = self.record(id) else {
                    continue;
                };
                let fat = rid.fat;
                let mut cur = rid.head_pair;
                while cur != NULL_PAIR_LINK {
                    let entry = self.pairs.entries[cur as usize];
                    let (a, b) = pair_ids(entry.key);
                    let other = if a == id { b } else { a };
                    let apart = self.record(other).is_none_or(|ro| !fat.overlaps(ro.fat));
                    if apart {
                        ended.push(entry.key);
                    }
                    cur = entry.next[usize::from(a != id)];
                }
            }
            ended[start..].sort_unstable();
            let mut write = start;
            for read in start..ended.len() {
                if write == start || ended[read] != ended[write - 1] {
                    ended[write] = ended[read];
                    write += 1;
                }
            }
            ended.truncate(write);
            self.dirty_disjoint.clear();
        } else {
            let entries = &self.pairs.entries;
            let records = &self.records;
            if workers > 1 && entries.len() >= 16_384 {
                let (block_size, block_count, task_count) =
                    block_partition_with_factor(entries.len(), 2048, workers, 4);
                let next_block = AtomicUsize::new(0);
                let collected: Mutex<Vec<Vec<u64>>> = Mutex::new(Vec::with_capacity(task_count));
                executor.run_workers(task_count, &|_| {
                    let mut local = Vec::new();
                    loop {
                        let block = next_block.fetch_add(1, Ordering::Relaxed);
                        if block >= block_count {
                            break;
                        }
                        let bstart = block * block_size;
                        let bend = (bstart + block_size).min(entries.len());
                        for entry in &entries[bstart..bend] {
                            let (a, b) = pair_ids(entry.key);
                            let apart = match (
                                records.get(a as usize).and_then(Option::as_ref),
                                records.get(b as usize).and_then(Option::as_ref),
                            ) {
                                (Some(ra), Some(rb)) => !ra.fat.overlaps(rb.fat),
                                _ => true,
                            };
                            if apart {
                                local.push(entry.key);
                            }
                        }
                    }
                    if !local.is_empty() {
                        let mut guard = collected.lock().unwrap_or_else(|e| e.into_inner());
                        guard.push(local);
                    }
                });
                let batches = collected.into_inner().unwrap_or_else(|e| e.into_inner());
                let total: usize = batches.iter().map(Vec::len).sum();
                ended.reserve(total);
                for batch in batches {
                    ended.extend_from_slice(&batch);
                }
            } else {
                for entry in entries {
                    let (a, b) = pair_ids(entry.key);
                    let apart = match (
                        records.get(a as usize).and_then(Option::as_ref),
                        records.get(b as usize).and_then(Option::as_ref),
                    ) {
                        (Some(ra), Some(rb)) => !ra.fat.overlaps(rb.fat),
                        _ => true,
                    };
                    if apart {
                        ended.push(entry.key);
                    }
                }
            }
            if sort_output {
                ended[start..].sort_unstable();
            }
            self.dirty_disjoint.clear();
            self.dirty_disjoint_full = false;
        }
        for &key in &ended[start..] {
            self.pairs.remove(key, &mut self.records);
        }
    }

    /// Rebuild the static tree from scratch (after many static moves or a level load).
    pub fn rebuild_static_tree(&mut self) {
        self.trees[ProxyKind::Static as usize].rebuild(true);
    }
}

#[inline(always)]
fn pair_passes_filter(records: &[Option<Record>], key: u64) -> bool {
    let (a, b) = pair_ids(key);
    let (Some(ra), Some(rb)) = (
        records.get(a as usize).and_then(Option::as_ref),
        records.get(b as usize).and_then(Option::as_ref),
    ) else {
        return false;
    };
    ra.body != rb.body && ra.filter.should_collide(rb.filter)
}

/// Box3D's `b3TestPair`: either node moved and the boxes overlap.
#[inline]
fn test_pair(a: &Node, b: &Node) -> bool {
    (a.is_moved() || b.is_moved()) && a.aabb.overlaps(b.aabb)
}

/// Every moved-or-against-moved leaf under `pair`'s two nodes that overlaps `proxy`.
fn collide_proxy_and_subtree(
    proxy: &Node,
    nodes: &[Node],
    pair: usize,
    stack: &mut Vec<usize>,
    push: &mut impl FnMut(u32, u32),
) {
    let proxy_moved = proxy.is_moved();
    stack.clear();
    stack.push(pair);
    while let Some(pair) = stack.pop() {
        for node in &nodes[pair..pair + 2] {
            if !(node.is_moved() || proxy_moved) || !node.aabb.overlaps(proxy.aabb) {
                continue;
            }
            if node.is_leaf() {
                push(proxy.data, node.data);
            } else {
                stack.push(node.index());
            }
        }
    }
}

fn visit_pair(
    nodes_a: &[Node],
    nodes_b: &[Node],
    a: &Node,
    b: &Node,
    walk: &mut WalkScratch,
    push: &mut impl FnMut(u32, u32),
) {
    if !test_pair(a, b) {
        return;
    }
    match (a.is_leaf(), b.is_leaf()) {
        (true, true) => push(a.data, b.data),
        (true, false) => collide_proxy_and_subtree(a, nodes_b, b.index(), &mut walk.proxy_stack, push),
        (false, true) => collide_proxy_and_subtree(b, nodes_a, a.index(), &mut walk.proxy_stack, push),
        (false, false) => walk.pair_stack.push((a.index(), b.index())),
    }
}

/// Collide two subtrees (possibly of the same tree) against each other: only pairs with one member
/// under each, so self-collision through sibling pairs never repeats a pair.
fn collide_cross_pairs(
    nodes_a: &[Node],
    nodes_b: &[Node],
    subtree_a: Node,
    subtree_b: Node,
    walk: &mut WalkScratch,
    push: &mut impl FnMut(u32, u32),
) {
    walk.pair_stack.clear();
    visit_pair(nodes_a, nodes_b, &subtree_a, &subtree_b, walk, push);
    while let Some((pa, pb)) = walk.pair_stack.pop() {
        for i in 0..2 {
            for j in 0..2 {
                visit_pair(nodes_a, nodes_b, &nodes_a[pa + i], &nodes_b[pb + j], walk, push);
            }
        }
    }
}

impl StateHash for BroadPhasePairs {
    fn hash_into(&self, mix: &mut Mix) {
        mix.u64(self.records.len() as u64);
        for record in &self.records {
            match record {
                None => mix.u64(0),
                Some(r) => {
                    mix.u64(1);
                    mix.u64(r.kind as u64);
                    r.fat.hash_into(mix);
                    mix.u64(r.filter.category_bits);
                    mix.u64(r.filter.mask_bits);
                    mix.u64(r.filter.group_index as u32 as u64);
                    mix.u64(r.body as u64);
                    r.pending.hash_into(mix);
                }
            }
        }
        self.pairs.with_sorted_keys(|sorted| {
            mix.u64(sorted.len() as u64);
            for &key in sorted {
                mix.u64(key);
            }
        });
    }
}

impl DetState for BroadPhasePairs {
    const STATE_TAG: [u8; 8] = *b"bphase\0\0";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        w.seq(&self.records, |w, record| match record {
            None => w.bool(false),
            Some(r) => {
                w.bool(true);
                w.u8(r.kind as u8);
                r.fat.save(w);
                w.u64(r.filter.category_bits);
                w.u64(r.filter.mask_bits);
                w.i32(r.filter.group_index);
                w.u32(r.body);
                w.bool(r.pending);
            }
        });
        self.pairs.with_sorted_keys(|sorted| {
            w.length(sorted.len());
            for &key in sorted {
                w.u64(key);
            }
        });
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        struct Saved {
            kind: ProxyKind,
            fat: Aabb,
            filter: PairFilter,
            body: u32,
            pending: bool,
        }
        let saved = r.seq(|r| {
            if !r.bool()? {
                return Ok(None);
            }
            let kind = ProxyKind::from_u8(r.u8()?).ok_or_else(|| DetStateError::bad_value("proxy kind"))?;
            let fat = Aabb::load(r)?;
            let filter = PairFilter {
                category_bits: r.u64()?,
                mask_bits: r.u64()?,
                group_index: r.i32()?,
            };
            Ok(Some(Saved {
                kind,
                fat,
                filter,
                body: r.u32()?,
                pending: r.bool()?,
            }))
        })?;
        // Ids above the limit can never be created, so a longer table is not a saved broadphase.
        if saved.len() > MAX_RECORDS {
            return Err(DetStateError::bad_value("proxy id range"));
        }
        let mut out = Self::new();
        out.records = vec![None; saved.len()];
        for (id, s) in saved.iter().enumerate() {
            let Some(s) = s else { continue };
            let tree_proxy =
                out.trees[s.kind as usize].create_proxy(s.fat, s.filter.category_bits, id as u64, s.pending);
            out.records[id] = Some(Record {
                kind: s.kind,
                tree_proxy,
                fat: s.fat,
                filter: s.filter,
                body: s.body,
                pending: s.pending,
                head_pair: NULL_PAIR_LINK,
            });
            if s.pending {
                out.pending.push(id as u32);
            }
        }
        for tree in &mut out.trees {
            tree.rebuild(true);
        }
        let n = r.length()?;
        out.pairs.reserve(n);
        let mut previous = None;
        for _ in 0..n {
            let key = r.u64()?;
            let (a, b) = pair_ids(key);
            if previous.is_some_and(|p| p >= key) {
                return Err(DetStateError::bad_value("pair keys out of order"));
            }
            previous = Some(key);
            let (Some(ra), Some(rb)) = (out.record(a), out.record(b)) else {
                return Err(DetStateError::bad_value("pair names a missing proxy"));
            };
            if a >= b || (ra.kind != ProxyKind::Dynamic && rb.kind != ProxyKind::Dynamic) {
                return Err(DetStateError::bad_value("pair is not a dynamic pair"));
            }
            out.pairs.insert(key, &mut out.records);
        }
        out.dirty_disjoint_full = true;
        Ok(out)
    }
}

/// [`BroadPhasePairs`] behind [`BroadPhase`]: proxy `i` is body `i`, dynamic proxies go in the dynamic
/// tree and the rest in the static tree, query-only proxies in no tree, and the pair set is filtered
/// by [`can_pair`] (so sleeping pairs stay in the set and come back when a member wakes). Matches
/// [`crate::broad::AllPairs`].
#[derive(Clone, Debug, Default)]
pub struct TreeBroadPhase {
    inner: BroadPhasePairs,
    known: Vec<Proxy>,
    scratch: Vec<u64>,
    ended_scratch: Vec<u64>,
    woke_scratch: Vec<u32>,
}

impl TreeBroadPhase {
    /// An empty adapter.
    pub fn new() -> Self {
        Self::default()
    }

    /// The broadphase underneath (for its trees and pair set). Query-only proxies are not in its trees,
    /// so scene queries that must see them use a [`BroadPhasePairs`] that holds every proxy.
    pub fn inner(&self) -> &BroadPhasePairs {
        &self.inner
    }

    fn kind(p: &Proxy) -> ProxyKind {
        if p.dynamic {
            ProxyKind::Dynamic
        } else {
            ProxyKind::Static
        }
    }

    fn add(&mut self, id: u32, p: &Proxy) {
        // Ids are dense and created in order here, so the slot is always free.
        let filter = PairFilter::DEFAULT;
        if self
            .inner
            .create_proxy(id, p.fat_aabb, Self::kind(p), filter, id)
            .is_err()
        {
            debug_assert!(false, "adapter proxy {id} was refused");
        }
    }

    fn remove(&mut self, id: u32) {
        self.scratch.clear();
        if self.inner.destroy_proxy(id, &mut self.scratch).is_err() {
            debug_assert!(false, "adapter proxy {id} does not exist");
        }
    }
    fn sync_proxy(&mut self, i: usize, p: Proxy, full_scan: bool) {
        let id = i as u32;
        match self.known.get(i).copied() {
            None => {
                if !p.query_only {
                    self.add(id, &p);
                }
                self.known.push(p);
            }
            Some(old) if old.dynamic != p.dynamic || old.query_only != p.query_only => {
                if !old.query_only {
                    self.remove(id);
                }
                if !p.query_only {
                    self.add(id, &p);
                }
                self.known[i] = p;
            }
            Some(old) => {
                if !p.query_only {
                    if old.fat_aabb != p.fat_aabb && self.inner.move_proxy(id, p.fat_aabb).is_err() {
                        debug_assert!(false, "adapter proxy {id} does not exist");
                    }
                    if !full_scan && !old.awake && p.awake {
                        self.woke_scratch.push(id);
                    }
                }
                self.known[i] = p;
            }
        }
    }

    fn finish_find_pairs(
        &mut self,
        proxies: &[Proxy],
        full_scan: bool,
        executor: &dyn TaskExecutor,
        workers: usize,
        out: &mut Vec<(i32, i32)>,
    ) {
        self.scratch.clear();
        self.inner.update_pairs_with(executor, workers, &mut self.scratch);
        self.ended_scratch.clear();
        self.inner
            .end_disjoint_pairs_with(executor, workers, false, &mut self.ended_scratch);
        out.clear();
        if full_scan {
            self.inner.pairs.sorted_keys_into(&mut self.scratch);
            for &key in &self.scratch {
                let (a, b) = pair_ids(key);
                if can_pair(&proxies[a as usize], &proxies[b as usize]) {
                    out.push((a as i32, b as i32));
                }
            }
        } else {
            for &key in &self.scratch {
                let (a, b) = pair_ids(key);
                if can_pair(&proxies[a as usize], &proxies[b as usize]) {
                    out.push((a as i32, b as i32));
                }
            }
            if !self.woke_scratch.is_empty() {
                for &id in &self.woke_scratch {
                    self.inner.for_each_pair_of(id, |key| {
                        let (a, b) = pair_ids(key);
                        if can_pair(&proxies[a as usize], &proxies[b as usize]) {
                            out.push((a as i32, b as i32));
                        }
                    });
                }
                out.sort_unstable();
                out.dedup();
            }
        }
    }

    /// Synchronize the broadphase with `proxies` and populate `out` in ascending `(i, j)` order.
    ///
    /// When `full_scan` is `true`, `out` receives every live pair matching [`can_pair`] (identical to
    /// [`BroadPhase::find_pairs`]). When `full_scan` is `false`, `out` receives every newly begun
    /// pair plus every live pair touching a proxy that transitioned from asleep to awake.
    pub(crate) fn update_and_find_pairs_with(
        &mut self,
        proxies: &[Proxy],
        full_scan: bool,
        executor: &dyn TaskExecutor,
        workers: usize,
        out: &mut Vec<(i32, i32)>,
    ) {
        let _span = tracing::trace_span!("phys_tree_broadphase_find_pairs", n = proxies.len()).entered();
        self.woke_scratch.clear();
        // Query-only proxies never pair, so they stay out of the trees: they cost the tree walk nothing.
        for id in (proxies.len()..self.known.len()).rev() {
            if !self.known[id].query_only {
                self.remove(id as u32);
            }
        }
        self.known.truncate(proxies.len());
        for (i, &p) in proxies.iter().enumerate() {
            self.sync_proxy(i, p, full_scan);
        }
        self.finish_find_pairs(proxies, full_scan, executor, workers, out);
    }

    /// Synchronize only the `dirty` proxy indices when `self.known` already matches `proxies` length,
    /// then populate `out` identically to [`Self::update_and_find_pairs_with`].
    pub(crate) fn update_dirty_and_find_pairs_with(
        &mut self,
        proxies: &[Proxy],
        dirty: &[i32],
        full_scan: bool,
        executor: &dyn TaskExecutor,
        workers: usize,
        out: &mut Vec<(i32, i32)>,
    ) {
        let _span = tracing::trace_span!(
            "phys_tree_broadphase_find_pairs_dirty",
            n = proxies.len(),
            dirty = dirty.len()
        )
        .entered();
        debug_assert_eq!(self.known.len(), proxies.len());
        self.woke_scratch.clear();
        for &raw in dirty {
            let i = raw as usize;
            if let Some(&p) = proxies.get(i) {
                self.sync_proxy(i, p, full_scan);
            }
        }
        self.finish_find_pairs(proxies, full_scan, executor, workers, out);
    }
}

impl BroadPhase for TreeBroadPhase {
    fn find_pairs(&mut self, proxies: &[Proxy], out: &mut Vec<(i32, i32)>) {
        self.update_and_find_pairs_with(proxies, true, &SerialExecutor, 1, out);
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;
    use crate::linalg::Vec3;

    struct TestScopedExecutor {
        max_workers: usize,
    }

    impl TaskExecutor for TestScopedExecutor {
        fn max_concurrency(&self) -> usize {
            self.max_workers
        }

        fn run_workers(&self, worker_count: usize, f: &(dyn Fn(usize) + Sync)) {
            let actual = worker_count.clamp(1, self.max_workers);
            if actual <= 1 {
                f(0);
                return;
            }
            std::thread::scope(|scope| {
                for worker in 1..actual {
                    scope.spawn(move || f(worker));
                }
                f(0);
            });
        }
    }

    fn box_aabb(c: Vec3, half: f32) -> Aabb {
        let e = Vec3::new(half, half, half);
        Aabb {
            lower: c - e,
            upper: c + e,
        }
    }

    /// The id check accepts the limit itself and refuses the first id above it.
    #[test]
    fn proxy_id_limit_is_inclusive() {
        assert_eq!(check_proxy_id(0), Ok(()));
        assert_eq!(check_proxy_id(MAX_PROXY_ID), Ok(()));
        let above = MAX_PROXY_ID + 1;
        assert_eq!(check_proxy_id(above), Err(ProxyError::IdTooLarge(above)));
        assert_eq!(check_proxy_id(u32::MAX), Err(ProxyError::IdTooLarge(u32::MAX)));
    }

    /// Verify backward-shift deletion, tail swap-remove relinking of intrusive proxy lists,
    /// `destroy_proxy`, and dirty-subset vs full-scan `end_disjoint_pairs` match a `BTreeSet` oracle.
    #[test]
    fn flat_pair_set_relink_swap_remove_and_destroy_match_oracle() -> Result<(), ProxyError> {
        let mut bp = BroadPhasePairs::new();
        let mut oracle: BTreeSet<u64> = BTreeSet::new();
        let mut begun = Vec::new();
        let mut ended = Vec::new();

        // Create a dense overlapping cluster so every proxy participates in many pairs.
        for id in 0..48u32 {
            let c = Vec3::new(
                (id % 6) as f32 * 0.4,
                ((id / 6) % 4) as f32 * 0.4,
                (id / 24) as f32 * 0.4,
            );
            bp.create_proxy(id, box_aabb(c, 0.55), ProxyKind::Dynamic, PairFilter::DEFAULT, id)?;
        }
        bp.update_pairs(&mut begun);
        for &k in &begun {
            assert!(oracle.insert(k));
        }
        assert_eq!(
            bp.pairs().collect::<Vec<_>>(),
            oracle.iter().copied().collect::<Vec<_>>()
        );

        // Move a subset away to exercise dirty-subset removal + tail swap-remove relinking.
        for id in (0..48u32).step_by(3) {
            bp.move_proxy(id, box_aabb(Vec3::new(100.0 + id as f32 * 5.0, 0.0, 0.0), 0.5))?;
        }
        ended.clear();
        bp.end_disjoint_pairs(&mut ended);
        assert!(
            ended.windows(2).all(|w| w[0] < w[1]),
            "ended keys must be strictly sorted"
        );
        for &k in &ended {
            assert!(oracle.remove(&k));
        }
        assert_eq!(
            bp.pairs().collect::<Vec<_>>(),
            oracle.iter().copied().collect::<Vec<_>>()
        );

        // Destroy proxies in varied order (head, middle, tail of intrusive per-proxy lists).
        for id in [1u32, 47, 13, 25, 4, 31] {
            ended.clear();
            bp.destroy_proxy(id, &mut ended)?;
            assert!(ended.windows(2).all(|w| w[0] < w[1]));
            for &k in &ended {
                assert!(oracle.remove(&k));
            }
            assert_eq!(
                bp.pairs().collect::<Vec<_>>(),
                oracle.iter().copied().collect::<Vec<_>>()
            );
        }

        // Move all remaining proxies far apart to exercise the full-scan removal path.
        for id in 0..48u32 {
            if bp.fat_aabb(id).is_some() {
                bp.move_proxy(id, box_aabb(Vec3::new(500.0 + id as f32 * 10.0, 0.0, 0.0), 0.25))?;
            }
        }
        ended.clear();
        bp.end_disjoint_pairs(&mut ended);
        assert!(ended.windows(2).all(|w| w[0] < w[1]));
        for &k in &ended {
            assert!(oracle.remove(&k));
        }
        assert!(oracle.is_empty());
        assert_eq!(bp.pair_count(), 0);
        Ok(())
    }

    /// Parallel `update_pairs_with` and `end_disjoint_pairs_with` match serial bit-for-bit across
    /// worker counts on > 1,024 moving proxies.
    #[test]
    fn parallel_update_and_end_disjoint_pairs_match_serial_bit_exact() -> Result<(), ProxyError> {
        let mut base = BroadPhasePairs::new();
        let n = 1_200u32;
        for id in 0..n {
            let x = (id % 20) as f32 * 0.85;
            let y = ((id / 20) % 12) as f32 * 0.85;
            let z = (id / 240) as f32 * 0.85;
            base.create_proxy(
                id,
                box_aabb(Vec3::new(x, y, z), 0.55),
                ProxyKind::Dynamic,
                PairFilter::DEFAULT,
                id,
            )?;
        }

        #[derive(Debug, PartialEq, Eq)]
        struct PairRunResult {
            begun1: Vec<u64>,
            begun2: Vec<u64>,
            ended: Vec<u64>,
            hash: u64,
        }

        let run = |workers: usize| -> Result<PairRunResult, ProxyError> {
            let mut bp = base.clone();
            let exec = TestScopedExecutor { max_workers: workers };
            let mut begun1 = Vec::new();
            bp.update_pairs_with(&exec, workers, &mut begun1);
            // Move all proxies so both parallel update_pairs and parallel full-scan end_disjoint_pairs run.
            for id in 0..n {
                let shift = if id.is_multiple_of(2) { 0.45 } else { -0.45 };
                let x = (id % 20) as f32 * 0.85 + shift;
                let y = ((id / 20) % 12) as f32 * 0.85;
                let z = (id / 240) as f32 * 0.85 + shift * 0.5;
                bp.move_proxy(id, box_aabb(Vec3::new(x, y, z), 0.55))?;
            }
            let mut begun2 = Vec::new();
            let mut ended = Vec::new();
            bp.update_pairs_with(&exec, workers, &mut begun2);
            bp.end_disjoint_pairs_with(&exec, workers, true, &mut ended);
            Ok(PairRunResult {
                begun1,
                begun2,
                ended,
                hash: bp.state_hash(),
            })
        };

        let ref_res = run(1)?;
        assert!(!ref_res.begun1.is_empty());
        assert!(!ref_res.ended.is_empty());
        for workers in [2usize, 4, 8] {
            let got = run(workers)?;
            assert_eq!(got, ref_res, "broadphase diverged at workers={workers}");
        }
        Ok(())
    }
}
