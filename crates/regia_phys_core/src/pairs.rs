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

use std::collections::BTreeSet;

use crate::aabb_tree::{AabbTree, Node};
use crate::broad::{BroadPhase, Proxy, can_pair};
use crate::constants::{AABB_MARGIN_FRACTION, MAX_AABB_MARGIN};
use crate::float::det_min;
use crate::hash::{Mix, StateHash};
use crate::linalg::Aabb;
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

#[derive(Clone, Copy, Debug, PartialEq)]
struct Record {
    kind: ProxyKind,
    tree_proxy: i32,
    fat: Aabb,
    filter: PairFilter,
    body: u32,
    pending: bool,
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
    pairs: BTreeSet<u64>,
    /// The pair set keyed by (higher id, lower id), so a destroy finds the pairs where the id is the
    /// higher member. Derived from `pairs`.
    reverse: BTreeSet<u64>,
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
        self.pairs.iter().copied()
    }

    /// Whether the set holds the pair of `a` and `b`.
    pub fn contains_pair(&self, a: u32, b: u32) -> bool {
        self.pairs.contains(&pair_key(a, b))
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
        let lo = (id as u64) << 32;
        let hi = lo | u32::MAX as u64;
        // Pairs where `id` is the lower member, then (through the reverse set) the higher member.
        ended.extend(self.pairs.range(lo..=hi).copied());
        ended.extend(
            self.reverse
                .range(lo..=hi)
                .map(|&r| pair_key(r as u32, (r >> 32) as u32)),
        );
        ended[start..].sort_unstable();
        for &key in &ended[start..] {
            let (a, b) = pair_ids(key);
            self.pairs.remove(&key);
            self.reverse.remove(&reverse_key(a, b));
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
        let _span = tracing::trace_span!("phys_broadphase_update_pairs").entered();
        self.refit_trees();

        let mut candidates = core::mem::take(&mut self.candidates);
        let mut walk = core::mem::take(&mut self.walk);
        candidates.clear();
        {
            let dynamic = &self.trees[ProxyKind::Dynamic as usize];
            let dn = dynamic.nodes();
            let mut push = |a: u32, b: u32| candidates.push(pair_key(a, b));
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
        candidates.sort_unstable();
        candidates.dedup();
        let start = begun.len();
        for &key in &candidates {
            if self.pairs.contains(&key) {
                continue;
            }
            let (a, b) = pair_ids(key);
            let (Some(ra), Some(rb)) = (self.record(a), self.record(b)) else {
                continue;
            };
            if ra.body == rb.body || !ra.filter.should_collide(rb.filter) {
                continue;
            }
            begun.push(key);
        }
        for &key in &begun[start..] {
            let (a, b) = pair_ids(key);
            self.pairs.insert(key);
            self.reverse.insert(reverse_key(a, b));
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
        let _span = tracing::trace_span!("phys_broadphase_end_pairs").entered();
        if !self.dirty_disjoint_full && self.dirty_disjoint.is_empty() {
            return;
        }
        let start = ended.len();
        if !self.dirty_disjoint_full && self.dirty_disjoint.len().saturating_mul(8) < self.pairs.len() {
            self.dirty_disjoint.sort_unstable();
            self.dirty_disjoint.dedup();
            for &id in &self.dirty_disjoint {
                let Some(rid) = self.record(id) else {
                    continue;
                };
                let fat = rid.fat;
                let lo = (id as u64) << 32;
                let hi = lo | u32::MAX as u64;
                for &key in self.pairs.range(lo..=hi) {
                    let (_, b) = pair_ids(key);
                    let apart = self.record(b).is_none_or(|rb| !fat.overlaps(rb.fat));
                    if apart {
                        ended.push(key);
                    }
                }
                for &rev in self.reverse.range(lo..=hi) {
                    let a = rev as u32;
                    let apart = self.record(a).is_none_or(|ra| !fat.overlaps(ra.fat));
                    if apart {
                        ended.push(pair_key(a, id));
                    }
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
            for &key in &self.pairs {
                let (a, b) = pair_ids(key);
                let apart = match (self.record(a), self.record(b)) {
                    (Some(ra), Some(rb)) => !ra.fat.overlaps(rb.fat),
                    _ => true,
                };
                if apart {
                    ended.push(key);
                }
            }
            self.dirty_disjoint.clear();
            self.dirty_disjoint_full = false;
        }
        for &key in &ended[start..] {
            let (a, b) = pair_ids(key);
            self.pairs.remove(&key);
            self.reverse.remove(&reverse_key(a, b));
        }
    }

    /// Rebuild the static tree from scratch (after many static moves or a level load).
    pub fn rebuild_static_tree(&mut self) {
        self.trees[ProxyKind::Static as usize].rebuild(true);
    }
}

const fn reverse_key(a: u32, b: u32) -> u64 {
    let (lo, hi) = if a < b { (a, b) } else { (b, a) };
    ((hi as u64) << 32) | lo as u64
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
        mix.u64(self.pairs.len() as u64);
        for &key in &self.pairs {
            mix.u64(key);
        }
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
        w.length(self.pairs.len());
        for &key in &self.pairs {
            w.u64(key);
        }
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
            });
            if s.pending {
                out.pending.push(id as u32);
            }
        }
        for tree in &mut out.trees {
            tree.rebuild(true);
        }
        let n = r.length()?;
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
            out.pairs.insert(key);
            out.reverse.insert(reverse_key(a, b));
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

    fn finish_find_pairs(&mut self, proxies: &[Proxy], full_scan: bool, out: &mut Vec<(i32, i32)>) {
        self.scratch.clear();
        self.inner.update_pairs(&mut self.scratch);
        self.ended_scratch.clear();
        self.inner.end_disjoint_pairs(&mut self.ended_scratch);
        out.clear();
        if full_scan {
            for key in self.inner.pairs() {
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
                    let lo = (id as u64) << 32;
                    let hi = lo | u32::MAX as u64;
                    for &key in self.inner.pairs.range(lo..=hi) {
                        let (a, b) = pair_ids(key);
                        if can_pair(&proxies[a as usize], &proxies[b as usize]) {
                            out.push((a as i32, b as i32));
                        }
                    }
                    for &rev in self.inner.reverse.range(lo..=hi) {
                        let a = rev as u32;
                        let b = id;
                        if can_pair(&proxies[a as usize], &proxies[b as usize]) {
                            out.push((a as i32, b as i32));
                        }
                    }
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
    pub(crate) fn update_and_find_pairs(
        &mut self,
        proxies: &[Proxy],
        full_scan: bool,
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
        self.finish_find_pairs(proxies, full_scan, out);
    }

    /// Synchronize only the `dirty` proxy indices when `self.known` already matches `proxies` length,
    /// then populate `out` identically to [`Self::update_and_find_pairs`].
    pub(crate) fn update_dirty_and_find_pairs(
        &mut self,
        proxies: &[Proxy],
        dirty: &[i32],
        full_scan: bool,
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
        self.finish_find_pairs(proxies, full_scan, out);
    }
}

impl BroadPhase for TreeBroadPhase {
    fn find_pairs(&mut self, proxies: &[Proxy], out: &mut Vec<(i32, i32)>) {
        self.update_and_find_pairs(proxies, true, out);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The id check accepts the limit itself and refuses the first id above it.
    #[test]
    fn proxy_id_limit_is_inclusive() {
        assert_eq!(check_proxy_id(0), Ok(()));
        assert_eq!(check_proxy_id(MAX_PROXY_ID), Ok(()));
        let above = MAX_PROXY_ID + 1;
        assert_eq!(check_proxy_id(above), Err(ProxyError::IdTooLarge(above)));
        assert_eq!(check_proxy_id(u32::MAX), Err(ProxyError::IdTooLarge(u32::MAX)));
    }
}
