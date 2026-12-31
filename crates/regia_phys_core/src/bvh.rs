// SPDX-License-Identifier: MPL-2.0
//! Dynamic bounding-volume hierarchy for spatial queries (ray, shape-cast, overlap, closest-point
//! and contact queries).
//!
//! Built from published algorithms with original data layout:
//! - Sibling-pair 32-byte node layout so every internal node's two children share one 64-byte cache
//!   line, keeping parent indices and entry records out of hot traversal loops.
//! - Surface Area Heuristic (SAH) 12-bin top-down construction and rebuild (Wald 2007).
//! - Fat-AABB margin hysteresis with bounded displacement prediction, incremental branch-and-bound
//!   insertion with four-way grandchild rotations, and dirty-path bottom-up refitting (Catto 2019).
//! - Slab-clipped front-to-back ray and swept-AABB traversal with fixed inline stacks for zero
//!   steady-state heap allocations per query (Kay & Kajiya 1986; Williams et al. 2005; Majercik et
//!   al. 2018).
//! - [`crate::bvh::WorldQueryBvh`] and [`crate::bvh::BvhBodyBackend`] sync directly from
//!   [`crate::World`] body poses and AABBs without copying poses into a secondary store.
//!
//! Every arithmetic operation uses plain IEEE `f32` `+ - * /`, [`crate::linalg::sqrt`], and the
//! deterministic float helpers in [`crate::float`], so query results are bit-identical across
//! x86-64 and aarch64 and independent of BVH layout.

use core::cmp::Ordering;

use crate::body::{Body, BodyType};
use crate::capture::QueryTap;
use crate::constants::SPECULATIVE_DISTANCE;
use crate::det_math::Mode;
use crate::float::{canonical, det_clamp, det_cmp, det_max, det_min};
use crate::geom::shape::{Shape, ShapeKind};
use crate::geom::tri_source::test_bounds_overlap;
use crate::hash::{Mix, StateHash};
use crate::linalg::{Aabb, Transform, Vec3};
use crate::narrow::convex::{
    collide_capsule_and_sphere, collide_capsules, collide_hull_and_capsule, collide_hull_and_sphere,
    collide_hulls, collide_spheres,
};
use crate::narrow::distance::SimplexCache;
use crate::narrow::half_space::{
    collide_half_space_and_capsule, collide_half_space_and_hull, collide_half_space_and_sphere,
};
use crate::narrow::hull::transform_aabb;
use crate::narrow::manifold::{LocalManifold, SatCache, make_feature_id};
use crate::narrow::mesh_contact::collide_source_and_shape;
use crate::narrow::vec_math::{
    inv_mul_transforms, invert_transform, mul_transforms, rotate_vector, transform_point,
};
use crate::query::floor::FloorMotion;
use crate::query::unified::{
    BodyColumnExtent, BodyQueryBackend, ClosestPointInput, HitSource, NO_CHILD_ID, OverlapQuery, QueryFilter,
    QueryHit, RAY_AABB_PAD, RayInput, ShapeCastInput, aabb_point_distance_sq, closest_point_shape,
    fold_column_extent, inflate_aabb, overlap_shape, ray_cast_shape, shape_cast_shape, sort_hits,
    transform_is_finite,
};
use crate::world::{BodyId, World};

/// Sentinel index for missing nodes, parents, or free-list entries.
pub const INVALID_NODE: u32 = u32::MAX;

const ROOT: usize = 0;
const LEAF_BIT: u32 = 1 << 31;
const DIRTY_BIT: u32 = 1 << 30;
const INDEX_MASK: u32 = !(LEAF_BIT | DIRTY_BIT);
const EMPTY_META: u32 = LEAF_BIT | INDEX_MASK;

/// Number of spatial bins per axis during SAH top-down construction (Wald 2007).
const SAH_BINS: usize = 12;

/// Inline traversal stack capacity (covers balanced trees up to 2^128 leaves with zero heap use).
const STACK_CAP: usize = 128;

/// Relative and absolute slab-clipping safety margins preventing 1-ULP grazing misses.
const SLAB_REL_EPS: f32 = 1.0e-5;
const SLAB_ABS_EPS: f32 = 1.0e-6;

/// Bounds beyond this coordinate magnitude are treated as unbounded side-list entries in
/// [`WorldQueryBvh`] so infinite planes do not stretch the BVH root.
const UNBOUNDED_COORD_LIMIT: f32 = 5.0e4;

/// Maximum per-axis extent clamp when computing surface area, avoiding `f32` overflow on huge boxes.
const MAX_AREA_EXTENT: f32 = 1.0e15;

/// Opaque handle to a live entry in [`DynamicBvh`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BvhHandle(pub u32);

/// One 32-byte BVH node. Sibling pairs occupy `(pair, pair + 1)` so both children share one
/// 64-byte cache line.
#[derive(Clone, Copy, Debug, PartialEq)]
struct BvhNode {
    aabb: Aabb,
    /// `LEAF_BIT | DIRTY_BIT | index` (`index` is entry index for leaves, left-child pair for internals).
    meta: u32,
    /// Subtree height for internal nodes, `0` for leaves.
    height: u32,
}

const _: () = assert!(core::mem::size_of::<BvhNode>() == 32);

impl BvhNode {
    const EMPTY: Self = Self {
        aabb: Aabb {
            lower: Vec3::new(f32::INFINITY, f32::INFINITY, f32::INFINITY),
            upper: Vec3::new(f32::NEG_INFINITY, f32::NEG_INFINITY, f32::NEG_INFINITY),
        },
        meta: EMPTY_META,
        height: 0,
    };

    #[inline]
    fn is_leaf(self) -> bool {
        self.meta & LEAF_BIT != 0
    }

    #[inline]
    fn is_dirty(self) -> bool {
        self.meta & DIRTY_BIT != 0
    }

    #[inline]
    fn is_empty(self) -> bool {
        self.meta == EMPTY_META
    }

    #[inline]
    fn index(self) -> usize {
        (self.meta & INDEX_MASK) as usize
    }

    #[inline]
    fn height(self) -> u32 {
        if self.is_leaf() { 0 } else { self.height }
    }
}

/// Per-entry metadata kept out of the hot node array.
#[derive(Clone, Copy, Debug)]
struct BvhEntry {
    tight_aabb: Aabb,
    fat_aabb: Aabb,
    user_data: u64,
    category_bits: u64,
    node: u32,
    next_free: u32,
}

impl BvhEntry {
    #[inline]
    fn is_alive(self) -> bool {
        self.node != INVALID_NODE
    }
}

/// Fixed-capacity stack with heap overflow fallback so typical queries allocate nothing.
struct TraversalStack<T: Copy, const N: usize> {
    inline: [T; N],
    len: usize,
    overflow: Vec<T>,
}

impl<T: Copy, const N: usize> TraversalStack<T, N> {
    #[inline]
    fn new(zero: T) -> Self {
        Self {
            inline: [zero; N],
            len: 0,
            overflow: Vec::new(),
        }
    }

    #[inline]
    fn push(&mut self, value: T) {
        if self.len < N {
            self.inline[self.len] = value;
            self.len += 1;
        } else {
            self.overflow.push(value);
        }
    }

    #[inline]
    fn pop(&mut self) -> Option<T> {
        if let Some(v) = self.overflow.pop() {
            return Some(v);
        }
        if self.len > 0 {
            self.len -= 1;
            return Some(self.inline[self.len]);
        }
        None
    }
}

#[inline]
fn empty_aabb() -> Aabb {
    Aabb {
        lower: Vec3::new(f32::INFINITY, f32::INFINITY, f32::INFINITY),
        upper: Vec3::new(f32::NEG_INFINITY, f32::NEG_INFINITY, f32::NEG_INFINITY),
    }
}

#[inline]
fn aabb_union(a: Aabb, b: Aabb) -> Aabb {
    Aabb {
        lower: a.lower.min(b.lower),
        upper: a.upper.max(b.upper),
    }
}

#[inline]
fn aabb_center(a: Aabb) -> Vec3 {
    let c = 0.5 * (a.lower + a.upper);
    if c.is_finite() {
        c
    } else {
        Vec3::new(
            0.5 * a.lower.x + 0.5 * a.upper.x,
            0.5 * a.lower.y + 0.5 * a.upper.y,
            0.5 * a.lower.z + 0.5 * a.upper.z,
        )
    }
}

#[inline]
fn aabb_extents(a: Aabb) -> Vec3 {
    0.5 * (a.upper - a.lower)
}

#[inline]
fn surface_area(a: Aabb) -> f32 {
    let wx = det_clamp(a.upper.x - a.lower.x, 0.0, MAX_AREA_EXTENT);
    let wy = det_clamp(a.upper.y - a.lower.y, 0.0, MAX_AREA_EXTENT);
    let wz = det_clamp(a.upper.z - a.lower.z, 0.0, MAX_AREA_EXTENT);
    2.0 * (wx * wy + wy * wz + wz * wx)
}

#[inline]
fn make_internal(nodes: &[BvhNode], pair: usize) -> BvhNode {
    let left = nodes[pair];
    let right = nodes[pair + 1];
    let h = 1 + left.height().max(right.height());
    BvhNode {
        aabb: aabb_union(left.aabb, right.aabb),
        meta: (pair as u32) | ((left.meta | right.meta) & DIRTY_BIT),
        height: h,
    }
}

#[inline]
fn make_leaf(aabb: Aabb, entry_idx: usize, dirty: bool) -> BvhNode {
    BvhNode {
        aabb,
        meta: (entry_idx as u32) | LEAF_BIT | if dirty { DIRTY_BIT } else { 0 },
        height: 0,
    }
}

#[inline]
fn matches_category(category_bits: u64, mask_bits: u64, require_all: bool) -> bool {
    if require_all {
        category_bits & mask_bits == mask_bits
    } else {
        category_bits & mask_bits != 0
    }
}

#[inline]
fn point_to_aabb_dist_sq(p: Vec3, a: Aabb) -> f32 {
    let q = Vec3::new(
        det_clamp(p.x, a.lower.x, a.upper.x),
        det_clamp(p.y, a.lower.y, a.upper.y),
        det_clamp(p.z, a.lower.z, a.upper.z),
    );
    (p - q).length_squared()
}

/// Precomputed ray slab state for branchless Kay-Kajiya / Williams / Majercik ray-AABB tests.
#[derive(Clone, Copy)]
struct RaySlab {
    origin: Vec3,
    inv_dir: [f32; 3],
    parallel: [bool; 3],
}

impl RaySlab {
    #[inline]
    fn new(origin: Vec3, dir: Vec3) -> Self {
        let mut inv_dir = [0.0f32; 3];
        let mut parallel = [false; 3];
        for axis in 0..3 {
            let d = dir.get(axis);
            if d == 0.0 {
                parallel[axis] = true;
            } else {
                inv_dir[axis] = 1.0 / d;
            }
        }
        Self {
            origin,
            inv_dir,
            parallel,
        }
    }

    /// Returns a conservative lower bound `t_enter >= 0` if the ray segment `[0, max_t]` intersects
    /// `[lower, upper]`, or `None` if strictly disjoint.
    #[inline]
    fn intersect(&self, lower: Vec3, upper: Vec3, max_t: f32) -> Option<f32> {
        let mut tmin = 0.0f32;
        let mut tmax = max_t;
        for axis in 0..3 {
            let lo_b = lower.get(axis);
            let hi_b = upper.get(axis);
            let o = self.origin.get(axis);
            if self.parallel[axis] {
                let pad = det_max(lo_b.abs(), hi_b.abs()) * SLAB_REL_EPS + SLAB_ABS_EPS;
                if o < lo_b - pad || o > hi_b + pad {
                    return None;
                }
            } else {
                let inv = self.inv_dir[axis];
                let a = (lo_b - o) * inv;
                let b = (hi_b - o) * inv;
                let (s0, s1) = if a <= b { (a, b) } else { (b, a) };
                let s0_safe = s0 - s0.abs() * SLAB_REL_EPS - SLAB_ABS_EPS;
                let s1_safe = s1 + s1.abs() * SLAB_REL_EPS + SLAB_ABS_EPS;
                tmin = det_max(tmin, s0_safe);
                tmax = det_min(tmax, s1_safe);
            }
        }
        if tmin <= tmax { Some(tmin) } else { None }
    }
}

#[derive(Clone, Copy)]
struct SahBin {
    aabb: Aabb,
    count: u32,
}

impl SahBin {
    const EMPTY: Self = Self {
        aabb: Aabb {
            lower: Vec3::new(f32::INFINITY, f32::INFINITY, f32::INFINITY),
            upper: Vec3::new(f32::NEG_INFINITY, f32::NEG_INFINITY, f32::NEG_INFINITY),
        },
        count: 0,
    };
}

#[derive(Clone, Copy)]
struct BuildTask {
    node_index: usize,
    start: usize,
    end: usize,
}

/// Dynamic bounding-volume hierarchy over fat AABBs with SAH rebuilds, incremental lazy refitting,
/// and zero-allocation spatial queries.
#[derive(Clone, Debug)]
pub struct DynamicBvh {
    nodes: Vec<BvhNode>,
    parents: Vec<u32>,
    entries: Vec<BvhEntry>,
    node_end: usize,
    pair_free_list: u32,
    free_pair_count: usize,
    entry_count: usize,
    entry_free_list: u32,
    dfs_ordered: bool,
    dirty_updates: usize,
    cumulative_refit_moves: usize,
    baseline_area_ratio: f32,
    /// Reusable build scratch buffers (never allocated during queries).
    build_items: Vec<usize>,
    build_centroids: Vec<Vec3>,
    swap_nodes: Vec<BvhNode>,
}

impl Default for DynamicBvh {
    fn default() -> Self {
        Self::new()
    }
}

impl DynamicBvh {
    /// Creates an empty BVH.
    pub fn new() -> Self {
        Self {
            nodes: vec![BvhNode::EMPTY, BvhNode::EMPTY],
            parents: vec![INVALID_NODE, INVALID_NODE],
            entries: Vec::new(),
            node_end: 2,
            pair_free_list: INVALID_NODE,
            free_pair_count: 0,
            entry_count: 0,
            entry_free_list: INVALID_NODE,
            dfs_ordered: true,
            dirty_updates: 0,
            cumulative_refit_moves: 0,
            baseline_area_ratio: 0.0,
            build_items: Vec::new(),
            build_centroids: Vec::new(),
            swap_nodes: Vec::new(),
        }
    }

    /// Resets the BVH to empty, retaining allocated vector capacity.
    pub fn clear(&mut self) {
        self.nodes.clear();
        self.nodes.push(BvhNode::EMPTY);
        self.nodes.push(BvhNode::EMPTY);
        self.parents.clear();
        self.parents.push(INVALID_NODE);
        self.parents.push(INVALID_NODE);
        self.entries.clear();
        self.node_end = 2;
        self.pair_free_list = INVALID_NODE;
        self.free_pair_count = 0;
        self.entry_count = 0;
        self.entry_free_list = INVALID_NODE;
        self.dfs_ordered = true;
        self.dirty_updates = 0;
        self.cumulative_refit_moves = 0;
        self.baseline_area_ratio = 0.0;
    }

    /// Number of live entries in the BVH.
    #[inline]
    pub fn len(&self) -> usize {
        self.entry_count
    }

    /// Whether the BVH holds no live entries.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.entry_count == 0
    }

    /// Height of the tree (`0` when empty or holding a single leaf).
    #[inline]
    pub fn height(&self) -> u32 {
        self.nodes[ROOT].height()
    }

    /// Root bounding box (inverted when empty).
    #[inline]
    pub fn root_aabb(&self) -> Aabb {
        self.nodes[ROOT].aabb
    }

    /// Fat bounding box stored for `handle`.
    #[inline]
    pub fn fat_aabb(&self, handle: BvhHandle) -> Aabb {
        self.entries[handle.0 as usize].fat_aabb
    }

    /// Last tight bounding box passed for `handle`.
    #[inline]
    pub fn tight_aabb(&self, handle: BvhHandle) -> Aabb {
        self.entries[handle.0 as usize].tight_aabb
    }

    /// Caller user data stored for `handle`.
    #[inline]
    pub fn user_data(&self, handle: BvhHandle) -> u64 {
        self.entries[handle.0 as usize].user_data
    }

    /// Category bitmask stored for `handle`.
    #[inline]
    pub fn category_bits(&self, handle: BvhHandle) -> u64 {
        self.entries[handle.0 as usize].category_bits
    }

    /// Updates the category bitmask of `handle`.
    #[inline]
    pub fn set_category_bits(&mut self, handle: BvhHandle, category_bits: u64) {
        self.entries[handle.0 as usize].category_bits = category_bits;
    }

    /// Ratio of the sum of internal-node surface areas to the root surface area (lower is better).
    pub fn area_ratio(&self) -> f32 {
        if self.entry_count <= 1 {
            return 0.0;
        }
        let root_area = surface_area(self.nodes[ROOT].aabb);
        if root_area <= 0.0 || !root_area.is_finite() {
            return 0.0;
        }
        let mut sum = 0.0f32;
        for node in &self.nodes[2..self.node_end] {
            if !node.is_leaf() {
                sum += surface_area(node.aabb);
            }
        }
        sum / root_area
    }

    #[inline]
    fn allocate_entry(&mut self) -> usize {
        let idx = if self.entry_free_list == INVALID_NODE {
            self.entries.push(BvhEntry {
                tight_aabb: empty_aabb(),
                fat_aabb: empty_aabb(),
                user_data: 0,
                category_bits: 0,
                node: INVALID_NODE,
                next_free: INVALID_NODE,
            });
            self.entries.len() - 1
        } else {
            let idx = self.entry_free_list as usize;
            self.entry_free_list = self.entries[idx].next_free;
            idx
        };
        self.entry_count += 1;
        idx
    }

    #[inline]
    fn free_entry(&mut self, idx: usize) {
        self.entries[idx].node = INVALID_NODE;
        self.entries[idx].next_free = self.entry_free_list;
        self.entry_free_list = idx as u32;
        self.entry_count -= 1;
    }

    #[inline]
    fn allocate_pair(&mut self) -> usize {
        if self.pair_free_list != INVALID_NODE {
            let pair = self.pair_free_list as usize;
            self.pair_free_list = self.parents[pair];
            self.free_pair_count -= 1;
            return pair;
        }
        let pair = self.node_end;
        self.node_end += 2;
        if self.nodes.len() < self.node_end {
            self.nodes.resize(self.node_end, BvhNode::EMPTY);
            self.parents.resize(self.node_end, INVALID_NODE);
        }
        pair
    }

    #[inline]
    fn free_pair(&mut self, pair: usize) {
        self.nodes[pair] = BvhNode::EMPTY;
        self.nodes[pair + 1] = BvhNode::EMPTY;
        self.parents[pair] = self.pair_free_list;
        self.parents[pair + 1] = INVALID_NODE;
        self.pair_free_list = pair as u32;
        self.free_pair_count += 1;
    }

    #[inline]
    fn link_children(&mut self, node_index: usize) {
        let node = self.nodes[node_index];
        if node.is_leaf() {
            if !node.is_empty() {
                self.entries[node.index()].node = node_index as u32;
            }
        } else {
            let pair = node.index();
            self.parents[pair] = node_index as u32;
            self.parents[pair + 1] = node_index as u32;
        }
    }

    #[inline]
    fn is_ordered(&self, node_index: usize) -> bool {
        let node = self.nodes[node_index];
        node.is_leaf() || node_index < node.index()
    }

    /// Branch-and-bound SAH sibling selection (Catto 2019).
    fn find_best_sibling(&self, leaf_box: Aabb) -> usize {
        let nodes = &self.nodes;
        if nodes[ROOT].is_leaf() {
            return ROOT;
        }
        let leaf_area = surface_area(leaf_box);
        let leaf_center = aabb_center(leaf_box);
        let mut best_sibling = ROOT;
        let mut best_cost = surface_area(aabb_union(nodes[ROOT].aabb, leaf_box));

        let mut stack: TraversalStack<(usize, f32), STACK_CAP> = TraversalStack::new((0, 0.0));
        let root_inherited = best_cost - surface_area(nodes[ROOT].aabb);
        let root_pair = nodes[ROOT].index();
        stack.push((root_pair, root_inherited));

        while let Some((pair, inherited)) = stack.pop() {
            let mut next = [(0usize, f32::INFINITY, 0.0f32); 2];
            let mut next_count = 0usize;

            for i in 0..2 {
                let child = pair + i;
                let node = nodes[child];
                let combined_area = surface_area(aabb_union(node.aabb, leaf_box));
                let direct_cost = combined_area + inherited;
                if direct_cost < best_cost {
                    best_cost = direct_cost;
                    best_sibling = child;
                }
                if !node.is_leaf() {
                    let child_inherited = inherited + combined_area - surface_area(node.aabb);
                    let lower_bound = leaf_area + child_inherited;
                    if lower_bound < best_cost {
                        next[next_count] = (node.index(), lower_bound, child_inherited);
                        next_count += 1;
                    }
                }
            }

            if next_count == 2 {
                let c0 = next[0].1;
                let c1 = next[1].1;
                let prefer_first = if c0 == c1 {
                    let d0 = (aabb_center(nodes[pair].aabb) - leaf_center).length_squared();
                    let d1 = (aabb_center(nodes[pair + 1].aabb) - leaf_center).length_squared();
                    d0 < d1
                } else {
                    c0 < c1
                };
                // Push the cheaper lower bound last so it is explored first.
                if prefer_first {
                    stack.push((next[1].0, next[1].2));
                    stack.push((next[0].0, next[0].2));
                } else {
                    stack.push((next[0].0, next[0].2));
                    stack.push((next[1].0, next[1].2));
                }
            } else if next_count == 1 {
                stack.push((next[0].0, next[0].2));
            }
        }
        best_sibling
    }

    /// Four-way grandchild surface-area rotation under internal node `a` (Catto 2019).
    fn rotate_node(&mut self, a: usize) {
        let ib = self.nodes[a].index();
        let ic = ib + 1;
        let b = self.nodes[ib];
        let c = self.nodes[ic];
        if b.is_leaf() && c.is_leaf() {
            return;
        }
        let mut best_down = usize::MAX;
        let mut best_up = usize::MAX;
        let mut best_delta = 0.0f32;

        if !c.is_leaf() {
            let i_f = c.index();
            let i_g = i_f + 1;
            let area_c = surface_area(c.aabb);
            let delta_bf = surface_area(aabb_union(b.aabb, self.nodes[i_g].aabb)) - area_c;
            if delta_bf < best_delta {
                best_delta = delta_bf;
                best_down = ib;
                best_up = i_f;
            }
            let delta_bg = surface_area(aabb_union(b.aabb, self.nodes[i_f].aabb)) - area_c;
            if delta_bg < best_delta {
                best_delta = delta_bg;
                best_down = ib;
                best_up = i_g;
            }
        }
        if !b.is_leaf() {
            let i_d = b.index();
            let i_e = i_d + 1;
            let area_b = surface_area(b.aabb);
            let delta_cd = surface_area(aabb_union(c.aabb, self.nodes[i_e].aabb)) - area_b;
            if delta_cd < best_delta {
                best_delta = delta_cd;
                best_down = ic;
                best_up = i_d;
            }
            let delta_ce = surface_area(aabb_union(c.aabb, self.nodes[i_d].aabb)) - area_b;
            if delta_ce < best_delta {
                best_down = ic;
                best_up = i_e;
            }
        }

        if best_down != usize::MAX {
            self.nodes.swap(best_down, best_up);
            self.link_children(best_down);
            self.link_children(best_up);
            if !self.is_ordered(best_down) || !self.is_ordered(best_up) {
                self.dfs_ordered = false;
            }
            let affected = best_down ^ 1;
            let child_pair = self.nodes[affected].index();
            self.nodes[affected] = make_internal(&self.nodes, child_pair);
        }
    }

    fn insert_leaf(&mut self, fat_aabb: Aabb, entry_idx: usize) {
        let leaf = make_leaf(fat_aabb, entry_idx, false);
        if self.nodes[ROOT].is_empty() {
            self.nodes[ROOT] = leaf;
            self.parents[ROOT] = INVALID_NODE;
            self.entries[entry_idx].node = ROOT as u32;
            return;
        }
        let sibling = self.find_best_sibling(fat_aabb);
        let pair = self.allocate_pair();
        self.nodes[pair] = self.nodes[sibling];
        self.nodes[pair + 1] = leaf;
        self.parents[pair] = sibling as u32;
        self.parents[pair + 1] = sibling as u32;
        self.link_children(pair);
        self.entries[entry_idx].node = (pair + 1) as u32;
        self.nodes[sibling] = make_internal(&self.nodes, pair);
        if !self.is_ordered(sibling) || !self.is_ordered(pair) {
            self.dfs_ordered = false;
        }
        let mut cursor = sibling as u32;
        while cursor != INVALID_NODE {
            let idx = cursor as usize;
            self.rotate_node(idx);
            let child_pair = self.nodes[idx].index();
            self.nodes[idx] = make_internal(&self.nodes, child_pair);
            cursor = self.parents[idx];
        }
    }

    fn remove_leaf(&mut self, entry_idx: usize) {
        let leaf = self.entries[entry_idx].node as usize;
        if leaf == ROOT {
            self.nodes[ROOT] = BvhNode::EMPTY;
            return;
        }
        let parent = self.parents[leaf] as usize;
        let sibling = leaf ^ 1;
        self.nodes[parent] = self.nodes[sibling];
        self.link_children(parent);
        if !self.is_ordered(parent) {
            self.dfs_ordered = false;
        }
        self.free_pair(leaf & !1);
        let mut cursor = self.parents[parent];
        while cursor != INVALID_NODE {
            let idx = cursor as usize;
            let child_pair = self.nodes[idx].index();
            self.nodes[idx] = make_internal(&self.nodes, child_pair);
            cursor = self.parents[idx];
        }
    }

    /// Inserts a new entry with `tight_aabb`, inflated by `margin` into its fat bounding box.
    pub fn insert(&mut self, tight_aabb: Aabb, margin: f32, category_bits: u64, user_data: u64) -> BvhHandle {
        let m = det_max(margin, 0.0);
        let fat = tight_aabb.inflate(m);
        let idx = self.allocate_entry();
        self.entries[idx] = BvhEntry {
            tight_aabb,
            fat_aabb: fat,
            user_data,
            category_bits,
            node: INVALID_NODE,
            next_free: INVALID_NODE,
        };
        self.insert_leaf(fat, idx);
        BvhHandle(idx as u32)
    }

    /// Bulk-builds a fresh 12-bin SAH tree from `(tight_aabb, margin, category_bits, user_data)`
    /// tuples, replacing any previous contents and returning the handle for each item in order.
    pub fn build_sah_from_entries(&mut self, items: &[(Aabb, f32, u64, u64)]) -> Vec<BvhHandle> {
        self.clear();
        let mut handles = Vec::with_capacity(items.len());
        if items.is_empty() {
            return handles;
        }
        self.entries.reserve(items.len());
        for (i, &(tight, margin, category_bits, user_data)) in items.iter().enumerate() {
            let m = det_max(margin, 0.0);
            let fat = tight.inflate(m);
            self.entries.push(BvhEntry {
                tight_aabb: tight,
                fat_aabb: fat,
                user_data,
                category_bits,
                node: ROOT as u32,
                next_free: INVALID_NODE,
            });
            handles.push(BvhHandle(i as u32));
        }
        self.entry_count = items.len();
        self.rebuild_sah();
        handles
    }

    /// Updates `handle`'s tight bounding box. Returns `false` with zero tree writes when the new
    /// tight box remains inside the entry's fat box; otherwise updates the leaf with a
    /// velocity-predicted fat box and marks its ancestor path dirty for [`Self::refit`].
    pub fn update(&mut self, handle: BvhHandle, tight_aabb: Aabb, margin: f32) -> bool {
        let idx = handle.0 as usize;
        let entry = &mut self.entries[idx];
        if entry.fat_aabb.contains(tight_aabb) {
            entry.tight_aabb = tight_aabb;
            return false;
        }
        let m = det_max(margin, 0.0);
        let old_center = aabb_center(entry.tight_aabb);
        let new_center = aabb_center(tight_aabb);
        let mut fat = tight_aabb.inflate(m);
        let disp = new_center - old_center;
        if disp.is_finite() {
            let ext = aabb_extents(tight_aabb);
            let cap_x = det_max(m * 2.0, ext.x);
            let cap_y = det_max(m * 2.0, ext.y);
            let cap_z = det_max(m * 2.0, ext.z);
            let dx = det_clamp(disp.x * 2.0, -cap_x, cap_x);
            let dy = det_clamp(disp.y * 2.0, -cap_y, cap_y);
            let dz = det_clamp(disp.z * 2.0, -cap_z, cap_z);
            if dx < 0.0 {
                fat.lower.x += dx;
            } else {
                fat.upper.x += dx;
            }
            if dy < 0.0 {
                fat.lower.y += dy;
            } else {
                fat.upper.y += dy;
            }
            if dz < 0.0 {
                fat.lower.z += dz;
            } else {
                fat.upper.z += dz;
            }
        }
        entry.tight_aabb = tight_aabb;
        entry.fat_aabb = fat;
        let leaf_idx = entry.node as usize;
        self.nodes[leaf_idx].aabb = fat;
        self.nodes[leaf_idx].meta |= DIRTY_BIT;
        self.dirty_updates += 1;
        let mut parent = self.parents[leaf_idx];
        while parent != INVALID_NODE {
            let p = parent as usize;
            if self.nodes[p].is_dirty() {
                break;
            }
            self.nodes[p].meta |= DIRTY_BIT;
            parent = self.parents[p];
        }
        true
    }

    /// Removes `handle` from the BVH and returns its slot to the free list.
    pub fn remove(&mut self, handle: BvhHandle) {
        let idx = handle.0 as usize;
        if !self.entries[idx].is_alive() {
            return;
        }
        self.remove_leaf(idx);
        self.free_entry(idx);
    }

    /// Recomputes every dirty internal node's bounding box bottom-up and clears dirty flags.
    pub fn refit(&mut self) {
        if !self.nodes[ROOT].is_dirty() {
            self.dirty_updates = 0;
            return;
        }
        self.cumulative_refit_moves = self.cumulative_refit_moves.saturating_add(self.dirty_updates);
        if self.nodes[ROOT].is_leaf() {
            self.nodes[ROOT].meta &= !DIRTY_BIT;
            self.dirty_updates = 0;
            return;
        }

        // Dense dirty updates on a DFS-ordered tree run as one cache-linear backward pass.
        if self.dfs_ordered && self.dirty_updates * 4 >= self.entry_count {
            let mut pair = self.node_end - 2;
            loop {
                for slot in [pair, pair + 1] {
                    let meta = self.nodes[slot].meta;
                    if meta & DIRTY_BIT != 0 {
                        if meta & LEAF_BIT != 0 {
                            self.nodes[slot].meta = meta & !DIRTY_BIT;
                        } else {
                            let child_pair = (meta & INDEX_MASK) as usize;
                            self.nodes[slot].aabb =
                                aabb_union(self.nodes[child_pair].aabb, self.nodes[child_pair + 1].aabb);
                            self.nodes[slot].meta = meta & !DIRTY_BIT;
                        }
                    }
                }
                if pair == 0 {
                    break;
                }
                pair -= 2;
            }
            self.dirty_updates = 0;
            return;
        }

        // Sparse dirty updates visit only dirty subtrees in post-order using an inline stack.
        let mut stack: TraversalStack<i32, STACK_CAP> = TraversalStack::new(0);
        let root_pair = self.nodes[ROOT].index() as i32;
        stack.push(!(ROOT as i32));
        stack.push(root_pair);
        stack.push(root_pair + 1);

        while let Some(token) = stack.pop() {
            if token < 0 {
                let idx = !token as usize;
                let pair = self.nodes[idx].index();
                self.nodes[idx].aabb = aabb_union(self.nodes[pair].aabb, self.nodes[pair + 1].aabb);
                self.nodes[idx].meta &= !DIRTY_BIT;
                continue;
            }
            let idx = token as usize;
            let node = self.nodes[idx];
            if !node.is_dirty() {
                continue;
            }
            if node.is_leaf() {
                self.nodes[idx].meta &= !DIRTY_BIT;
                continue;
            }
            let pair = node.index() as i32;
            stack.push(!token);
            stack.push(pair);
            stack.push(pair + 1);
        }
        self.dirty_updates = 0;
    }

    /// Rebuilds the entire BVH top-down in DFS order using 12-bin Surface Area Heuristic splits
    /// (Wald 2007).
    pub fn rebuild_sah(&mut self) {
        if self.entry_count == 0 {
            self.nodes.truncate(2);
            self.nodes[0] = BvhNode::EMPTY;
            self.nodes[1] = BvhNode::EMPTY;
            self.parents.truncate(2);
            self.parents[0] = INVALID_NODE;
            self.parents[1] = INVALID_NODE;
            self.node_end = 2;
            self.pair_free_list = INVALID_NODE;
            self.free_pair_count = 0;
            self.dfs_ordered = true;
            self.dirty_updates = 0;
            self.cumulative_refit_moves = 0;
            self.baseline_area_ratio = 0.0;
            return;
        }

        let mut items = core::mem::take(&mut self.build_items);
        let mut centroids = core::mem::take(&mut self.build_centroids);
        items.clear();
        centroids.clear();
        items.reserve(self.entry_count);
        centroids.reserve(self.entries.len());
        centroids.resize(self.entries.len(), Vec3::ZERO);

        for (i, entry) in self.entries.iter().enumerate() {
            if entry.is_alive() {
                items.push(i);
                centroids[i] = aabb_center(entry.fat_aabb);
            }
        }

        let needed_nodes = 2 * items.len().max(1);
        let mut out_nodes = core::mem::take(&mut self.swap_nodes);
        if out_nodes.len() < needed_nodes {
            out_nodes.resize(needed_nodes, BvhNode::EMPTY);
        }
        if self.parents.len() < needed_nodes {
            self.parents.resize(needed_nodes, INVALID_NODE);
        }
        out_nodes[ROOT] = BvhNode::EMPTY;
        out_nodes[ROOT + 1] = BvhNode::EMPTY;
        self.parents[ROOT] = INVALID_NODE;
        self.parents[ROOT + 1] = INVALID_NODE;
        let mut cursor = 2usize;

        if items.len() == 1 {
            let entry_idx = items[0];
            out_nodes[ROOT] = make_leaf(self.entries[entry_idx].fat_aabb, entry_idx, false);
            self.entries[entry_idx].node = ROOT as u32;
        } else {
            let mut stack: Vec<BuildTask> = Vec::with_capacity(64);
            stack.push(BuildTask {
                node_index: ROOT,
                start: 0,
                end: items.len(),
            });
            while let Some(task) = stack.pop() {
                let count = task.end - task.start;
                if count == 1 {
                    let entry_idx = items[task.start];
                    out_nodes[task.node_index] =
                        make_leaf(self.entries[entry_idx].fat_aabb, entry_idx, false);
                    self.entries[entry_idx].node = task.node_index as u32;
                    continue;
                }
                let split =
                    task.start + partition_sah(&mut items[task.start..task.end], &self.entries, &centroids);
                let pair = cursor;
                cursor += 2;
                out_nodes[task.node_index] = BvhNode {
                    aabb: empty_aabb(),
                    meta: pair as u32,
                    height: 0,
                };
                self.parents[pair] = task.node_index as u32;
                self.parents[pair + 1] = task.node_index as u32;
                // Push right first so left is laid out immediately after parent in DFS order.
                stack.push(BuildTask {
                    node_index: pair + 1,
                    start: split,
                    end: task.end,
                });
                stack.push(BuildTask {
                    node_index: pair,
                    start: task.start,
                    end: split,
                });
            }

            // Bottom-up pass computes internal AABBs and heights; DFS order guarantees children > parent.
            let mut pair = cursor - 2;
            loop {
                for slot in [pair, pair + 1] {
                    if !out_nodes[slot].is_leaf() {
                        let child_pair = out_nodes[slot].index();
                        out_nodes[slot] = make_internal(&out_nodes, child_pair);
                    }
                }
                if pair == 0 {
                    break;
                }
                pair -= 2;
            }
        }

        core::mem::swap(&mut self.nodes, &mut out_nodes);
        self.swap_nodes = out_nodes;
        self.build_items = items;
        self.build_centroids = centroids;
        self.node_end = cursor;
        self.pair_free_list = INVALID_NODE;
        self.free_pair_count = 0;
        self.dfs_ordered = true;
        self.dirty_updates = 0;
        self.cumulative_refit_moves = 0;
        self.baseline_area_ratio = self.area_ratio();
    }

    /// Rebuilds the BVH with SAH splits only when accumulated refit churn or node fragmentation
    /// materially degrades surface-area quality. Returns `true` if a rebuild ran.
    pub fn optimize_if_needed(&mut self) -> bool {
        if self.entry_count < 64 {
            return false;
        }
        let fragmented = self.free_pair_count * 2 > self.entry_count;
        if !fragmented && self.cumulative_refit_moves < self.entry_count * 2 {
            return false;
        }
        let ratio = self.area_ratio();
        let threshold = if self.baseline_area_ratio > 0.0 {
            self.baseline_area_ratio * 1.5 + 2.0
        } else {
            self.baseline_area_ratio = ratio;
            self.cumulative_refit_moves = 0;
            return false;
        };
        if fragmented || ratio > threshold {
            self.rebuild_sah();
            true
        } else {
            self.cumulative_refit_moves = 0;
            false
        }
    }

    /// Validates every structural invariant: free lists, parent links, leaf back-pointers, dirty
    /// flag propagation, heights, and AABB containment.
    pub fn validate(&self) -> Result<(), &'static str> {
        let mut free_pairs = 0usize;
        let mut f = self.pair_free_list;
        while f != INVALID_NODE {
            let p = f as usize;
            if !self.nodes[p].is_empty() || !self.nodes[p + 1].is_empty() {
                return Err("free pair contains live node");
            }
            free_pairs += 1;
            if free_pairs > self.node_end {
                return Err("free pair list loops");
            }
            f = self.parents[p];
        }
        if free_pairs != self.free_pair_count {
            return Err("free pair count mismatch");
        }
        let mut free_entries = 0usize;
        let mut ef = self.entry_free_list;
        while ef != INVALID_NODE {
            free_entries += 1;
            if free_entries > self.entries.len() {
                return Err("entry free list loops");
            }
            ef = self.entries[ef as usize].next_free;
        }
        if self.entry_count + free_entries != self.entries.len() {
            return Err("entry count and free list disagree");
        }
        if self.node_end != 2 * self.entry_count.max(1) + 2 * free_pairs {
            return Err("node count does not match entry count");
        }
        if self.nodes[ROOT].is_empty() {
            return if self.entry_count == 0 {
                Ok(())
            } else {
                Err("empty root with live entries")
            };
        }
        if self.parents[ROOT] != INVALID_NODE {
            return Err("root has a parent");
        }
        let mut leaves = 0usize;
        let mut stack = vec![ROOT];
        while let Some(i) = stack.pop() {
            let node = self.nodes[i];
            if node.is_leaf() {
                leaves += 1;
                if self.entries[node.index()].node != i as u32 {
                    return Err("entry back-pointer mismatch");
                }
                continue;
            }
            let pair = node.index();
            if self.dfs_ordered && pair <= i {
                return Err("dfs_ordered set on unordered node");
            }
            let (c1, c2) = (self.nodes[pair], self.nodes[pair + 1]);
            if self.parents[pair] != i as u32 || self.parents[pair + 1] != i as u32 {
                return Err("child parent index mismatch");
            }
            if node.is_dirty() != (c1.is_dirty() || c2.is_dirty()) {
                return Err("internal dirty flag disagrees with children");
            }
            if node.height != 1 + c1.height().max(c2.height()) {
                return Err("internal height mismatch");
            }
            if !node.is_dirty() && (!node.aabb.contains(c1.aabb) || !node.aabb.contains(c2.aabb)) {
                return Err("parent AABB does not contain children");
            }
            stack.push(pair);
            stack.push(pair + 1);
        }
        if leaves != self.entry_count {
            return Err("visited leaf count disagrees with entry_count");
        }
        Ok(())
    }

    /// Visits every leaf whose fat box overlaps `aabb` and whose category matches `mask_bits`.
    /// Returning `false` from `callback` terminates the walk immediately.
    pub fn query_aabb(
        &self,
        aabb: Aabb,
        mask_bits: u64,
        require_all: bool,
        mut callback: impl FnMut(BvhHandle, u64) -> bool,
    ) {
        let root = self.nodes[ROOT];
        if root.is_empty() || !root.aabb.overlaps(aabb) {
            return;
        }
        if root.is_leaf() {
            let idx = root.index();
            let entry = &self.entries[idx];
            if matches_category(entry.category_bits, mask_bits, require_all) {
                let _ = callback(BvhHandle(idx as u32), entry.user_data);
            }
            return;
        }
        let mut stack: TraversalStack<usize, STACK_CAP> = TraversalStack::new(0);
        stack.push(root.index());
        while let Some(pair) = stack.pop() {
            for i in 0..2 {
                let node = self.nodes[pair + i];
                if !node.aabb.overlaps(aabb) {
                    continue;
                }
                if node.is_leaf() {
                    let idx = node.index();
                    let entry = &self.entries[idx];
                    if !matches_category(entry.category_bits, mask_bits, require_all) {
                        continue;
                    }
                    if !callback(BvhHandle(idx as u32), entry.user_data) {
                        return;
                    }
                } else {
                    stack.push(node.index());
                }
            }
        }
    }

    /// Casts a ray `origin + t * dir` for `t` in `[0, max_t]` through the BVH, visiting nearer
    /// subtrees first.
    ///
    /// For each leaf whose fat box is hit at `t_enter <= current_max_t`, calls
    /// `callback(current_max_t, handle, user_data)`:
    /// - return `0.0` to abort traversal immediately;
    /// - return a finite value in `(0.0, current_max_t]` to tighten `current_max_t`;
    /// - return any negative value (e.g. `-1.0`) to keep `current_max_t` unchanged.
    pub fn ray_cast(
        &self,
        origin: Vec3,
        dir: Vec3,
        max_t: f32,
        mask_bits: u64,
        require_all: bool,
        mut callback: impl FnMut(f32, BvhHandle, u64) -> f32,
    ) {
        let root = self.nodes[ROOT];
        if root.is_empty() || max_t.is_nan() || max_t < 0.0 {
            return;
        }
        let slab = RaySlab::new(origin, dir);
        let mut current_max = max_t;
        if slab
            .intersect(root.aabb.lower, root.aabb.upper, current_max)
            .is_none()
        {
            return;
        }
        if root.is_leaf() {
            let idx = root.index();
            let entry = &self.entries[idx];
            if matches_category(entry.category_bits, mask_bits, require_all) {
                let _ = callback(current_max, BvhHandle(idx as u32), entry.user_data);
            }
            return;
        }

        let mut stack: TraversalStack<(usize, f32), STACK_CAP> = TraversalStack::new((0, 0.0));
        stack.push((root.index(), 0.0));

        while let Some((pair, pair_t)) = stack.pop() {
            if pair_t > current_max {
                continue;
            }
            let c0 = self.nodes[pair];
            let c1 = self.nodes[pair + 1];
            let h0 = slab.intersect(c0.aabb.lower, c0.aabb.upper, current_max);
            let h1 = slab.intersect(c1.aabb.lower, c1.aabb.upper, current_max);

            match (h0, h1) {
                (Some(t0), Some(t1)) => {
                    // Visit the nearer child first (push farther first onto LIFO stack).
                    let order = if t0 <= t1 {
                        [(c0, t0), (c1, t1)]
                    } else {
                        [(c1, t1), (c0, t0)]
                    };
                    // Handle leaves inline before pushing internals, or push farther first.
                    let (first_n, first_t) = order[0];
                    let (second_n, second_t) = order[1];
                    if first_n.is_leaf() && second_n.is_leaf() {
                        if first_t <= current_max
                            && !self.visit_ray_leaf(
                                first_n,
                                &mut current_max,
                                mask_bits,
                                require_all,
                                &mut callback,
                            )
                        {
                            return;
                        }
                        if second_t <= current_max
                            && !self.visit_ray_leaf(
                                second_n,
                                &mut current_max,
                                mask_bits,
                                require_all,
                                &mut callback,
                            )
                        {
                            return;
                        }
                    } else if first_n.is_leaf() {
                        if first_t <= current_max
                            && !self.visit_ray_leaf(
                                first_n,
                                &mut current_max,
                                mask_bits,
                                require_all,
                                &mut callback,
                            )
                        {
                            return;
                        }
                        if second_t <= current_max {
                            stack.push((second_n.index(), second_t));
                        }
                    } else if second_n.is_leaf() {
                        // Second is leaf; visit nearer internal first by pushing second leaf? No,
                        // stack holds pairs: visit second leaf only if nearer or push first then
                        // test second after. Wait: if second is leaf, test second leaf now if we
                        // want zero extra stack states, or push first_n and wait — testing the leaf
                        // first can only tighten `current_max` (it never causes false pruning!).
                        if second_t <= current_max
                            && !self.visit_ray_leaf(
                                second_n,
                                &mut current_max,
                                mask_bits,
                                require_all,
                                &mut callback,
                            )
                        {
                            return;
                        }
                        if first_t <= current_max {
                            stack.push((first_n.index(), first_t));
                        }
                    } else {
                        stack.push((second_n.index(), second_t));
                        stack.push((first_n.index(), first_t));
                    }
                }
                (Some(t0), None) => {
                    if c0.is_leaf() {
                        if !self.visit_ray_leaf(c0, &mut current_max, mask_bits, require_all, &mut callback) {
                            return;
                        }
                    } else {
                        stack.push((c0.index(), t0));
                    }
                }
                (None, Some(t1)) => {
                    if c1.is_leaf() {
                        if !self.visit_ray_leaf(c1, &mut current_max, mask_bits, require_all, &mut callback) {
                            return;
                        }
                    } else {
                        stack.push((c1.index(), t1));
                    }
                }
                (None, None) => {}
            }
        }
    }

    #[inline]
    fn visit_ray_leaf(
        &self,
        node: BvhNode,
        current_max: &mut f32,
        mask_bits: u64,
        require_all: bool,
        callback: &mut impl FnMut(f32, BvhHandle, u64) -> f32,
    ) -> bool {
        let idx = node.index();
        let entry = &self.entries[idx];
        if !matches_category(entry.category_bits, mask_bits, require_all) {
            return true;
        }
        let res = callback(*current_max, BvhHandle(idx as u32), entry.user_data);
        if res == 0.0 {
            return false;
        }
        if res > 0.0 && res <= *current_max {
            *current_max = res;
        }
        true
    }

    /// Sweeps `start_aabb` along `dir` for `t` in `[0, max_t]` through the BVH, visiting nearer
    /// subtrees first using Minkowski-inflated slab tests.
    ///
    /// Callback contract matches [`Self::ray_cast`].
    pub fn box_cast(
        &self,
        start_aabb: Aabb,
        dir: Vec3,
        max_t: f32,
        mask_bits: u64,
        require_all: bool,
        mut callback: impl FnMut(f32, BvhHandle, u64) -> f32,
    ) {
        let root = self.nodes[ROOT];
        if root.is_empty() || max_t.is_nan() || max_t < 0.0 {
            return;
        }
        let origin = aabb_center(start_aabb);
        let ext = aabb_extents(start_aabb);
        let slab = RaySlab::new(origin, dir);
        let mut current_max = max_t;
        if slab
            .intersect(root.aabb.lower - ext, root.aabb.upper + ext, current_max)
            .is_none()
        {
            return;
        }
        if root.is_leaf() {
            let idx = root.index();
            let entry = &self.entries[idx];
            if matches_category(entry.category_bits, mask_bits, require_all) {
                let _ = callback(current_max, BvhHandle(idx as u32), entry.user_data);
            }
            return;
        }

        let mut stack: TraversalStack<(usize, f32), STACK_CAP> = TraversalStack::new((0, 0.0));
        stack.push((root.index(), 0.0));

        while let Some((pair, pair_t)) = stack.pop() {
            if pair_t > current_max {
                continue;
            }
            let c0 = self.nodes[pair];
            let c1 = self.nodes[pair + 1];
            let h0 = slab.intersect(c0.aabb.lower - ext, c0.aabb.upper + ext, current_max);
            let h1 = slab.intersect(c1.aabb.lower - ext, c1.aabb.upper + ext, current_max);

            match (h0, h1) {
                (Some(t0), Some(t1)) => {
                    let (first_n, first_t, second_n, second_t) = if t0 <= t1 {
                        (c0, t0, c1, t1)
                    } else {
                        (c1, t1, c0, t0)
                    };
                    if first_n.is_leaf() && second_n.is_leaf() {
                        if first_t <= current_max
                            && !self.visit_ray_leaf(
                                first_n,
                                &mut current_max,
                                mask_bits,
                                require_all,
                                &mut callback,
                            )
                        {
                            return;
                        }
                        if second_t <= current_max
                            && !self.visit_ray_leaf(
                                second_n,
                                &mut current_max,
                                mask_bits,
                                require_all,
                                &mut callback,
                            )
                        {
                            return;
                        }
                    } else if first_n.is_leaf() {
                        if first_t <= current_max
                            && !self.visit_ray_leaf(
                                first_n,
                                &mut current_max,
                                mask_bits,
                                require_all,
                                &mut callback,
                            )
                        {
                            return;
                        }
                        if second_t <= current_max {
                            stack.push((second_n.index(), second_t));
                        }
                    } else if second_n.is_leaf() {
                        if second_t <= current_max
                            && !self.visit_ray_leaf(
                                second_n,
                                &mut current_max,
                                mask_bits,
                                require_all,
                                &mut callback,
                            )
                        {
                            return;
                        }
                        if first_t <= current_max {
                            stack.push((first_n.index(), first_t));
                        }
                    } else {
                        stack.push((second_n.index(), second_t));
                        stack.push((first_n.index(), first_t));
                    }
                }
                (Some(t0), None) => {
                    if c0.is_leaf() {
                        if !self.visit_ray_leaf(c0, &mut current_max, mask_bits, require_all, &mut callback) {
                            return;
                        }
                    } else {
                        stack.push((c0.index(), t0));
                    }
                }
                (None, Some(t1)) => {
                    if c1.is_leaf() {
                        if !self.visit_ray_leaf(c1, &mut current_max, mask_bits, require_all, &mut callback) {
                            return;
                        }
                    } else {
                        stack.push((c1.index(), t1));
                    }
                }
                (None, None) => {}
            }
        }
    }

    /// Visits leaves whose fat box is within `max_dist_sq` (inclusive) of `point`, nearer subtree
    /// first. `callback(min_sq, handle, user_data)` returns an updated squared distance bound.
    pub fn query_closest(
        &self,
        point: Vec3,
        max_dist_sq: f32,
        mask_bits: u64,
        require_all: bool,
        mut callback: impl FnMut(f32, BvhHandle, u64) -> f32,
    ) -> f32 {
        let mut min_sq = max_dist_sq;
        let root = self.nodes[ROOT];
        if root.is_empty() || max_dist_sq.is_nan() || max_dist_sq < 0.0 {
            return min_sq;
        }
        let root_d2 = point_to_aabb_dist_sq(point, root.aabb);
        if root_d2 > min_sq {
            return min_sq;
        }
        if root.is_leaf() {
            let idx = root.index();
            let entry = &self.entries[idx];
            if matches_category(entry.category_bits, mask_bits, require_all) {
                let dd = callback(min_sq, BvhHandle(idx as u32), entry.user_data);
                if dd < min_sq {
                    min_sq = dd;
                }
            }
            return min_sq;
        }

        let mut stack: TraversalStack<(usize, f32), STACK_CAP> = TraversalStack::new((0, 0.0));
        let push_pair = |stack: &mut TraversalStack<(usize, f32), STACK_CAP>, pair: usize, bound: f32| {
            let d0 = point_to_aabb_dist_sq(point, self.nodes[pair].aabb);
            let d1 = point_to_aabb_dist_sq(point, self.nodes[pair + 1].aabb);
            if d0 <= d1 {
                if d1 <= bound {
                    stack.push((pair + 1, d1));
                }
                if d0 <= bound {
                    stack.push((pair, d0));
                }
            } else {
                if d0 <= bound {
                    stack.push((pair, d0));
                }
                if d1 <= bound {
                    stack.push((pair + 1, d1));
                }
            }
        };
        push_pair(&mut stack, root.index(), min_sq);

        while let Some((node_idx, dist_sq)) = stack.pop() {
            if dist_sq > min_sq {
                continue;
            }
            let node = self.nodes[node_idx];
            if node.is_leaf() {
                let idx = node.index();
                let entry = &self.entries[idx];
                if !matches_category(entry.category_bits, mask_bits, require_all) {
                    continue;
                }
                let dd = callback(min_sq, BvhHandle(idx as u32), entry.user_data);
                if dd < min_sq {
                    min_sq = dd;
                }
            } else {
                push_pair(&mut stack, node.index(), min_sq);
            }
        }
        min_sq
    }
}

/// Partitions `items` in place using 12-bin SAH splits across all three axes (Wald 2007).
/// Always returns a split index in `1..items.len()`.
fn partition_sah(items: &mut [usize], entries: &[BvhEntry], centroids: &[Vec3]) -> usize {
    let count = items.len();
    if count <= 2 {
        return count / 2;
    }

    let mut c_lo = centroids[items[0]];
    let mut c_hi = c_lo;
    for &idx in &items[1..] {
        let c = centroids[idx];
        c_lo = c_lo.min(c);
        c_hi = c_hi.max(c);
    }

    let mut best_cost = f32::INFINITY;
    let mut best_axis = 3usize;
    let mut best_pivot = 0.0f32;

    for axis in 0..3 {
        let lo = c_lo.get(axis);
        let hi = c_hi.get(axis);
        let extent = hi - lo;
        if !(extent.is_finite() && extent > 1.0e-6) {
            continue;
        }
        let scale = (SAH_BINS as f32) / extent;
        let mut bins = [SahBin::EMPTY; SAH_BINS];

        for &idx in items.iter() {
            let raw = ((centroids[idx].get(axis) - lo) * scale) as i32;
            let bin = raw.clamp(0, (SAH_BINS - 1) as i32) as usize;
            bins[bin].count += 1;
            bins[bin].aabb = aabb_union(bins[bin].aabb, entries[idx].fat_aabb);
        }

        let mut left_area = [0.0f32; SAH_BINS - 1];
        let mut left_count = [0u32; SAH_BINS - 1];
        let mut acc_box = empty_aabb();
        let mut acc_cnt = 0u32;
        for i in 0..(SAH_BINS - 1) {
            acc_cnt += bins[i].count;
            if bins[i].count > 0 {
                acc_box = aabb_union(acc_box, bins[i].aabb);
            }
            left_count[i] = acc_cnt;
            left_area[i] = if acc_cnt > 0 { surface_area(acc_box) } else { 0.0 };
        }

        acc_box = empty_aabb();
        acc_cnt = 0;
        for i in (0..(SAH_BINS - 1)).rev() {
            let r = i + 1;
            acc_cnt += bins[r].count;
            if bins[r].count > 0 {
                acc_box = aabb_union(acc_box, bins[r].aabb);
            }
            if left_count[i] == 0 || acc_cnt == 0 {
                continue;
            }
            let right_area = surface_area(acc_box);
            let cost = left_area[i] * (left_count[i] as f32) + right_area * (acc_cnt as f32);
            if cost < best_cost {
                best_cost = cost;
                best_axis = axis;
                best_pivot = lo + ((i + 1) as f32) * (extent / (SAH_BINS as f32));
            }
        }
    }

    if best_axis >= 3 {
        return count / 2;
    }

    let mut i = 0usize;
    let mut j = count;
    while i < j {
        while i < j && centroids[items[i]].get(best_axis) < best_pivot {
            i += 1;
        }
        while i < j && centroids[items[j - 1]].get(best_axis) >= best_pivot {
            j -= 1;
        }
        if i < j {
            items.swap(i, j - 1);
            i += 1;
            j -= 1;
        }
    }
    if i > 0 && i < count { i } else { count / 2 }
}

// ---------------------------------------------------------------------------
// Zero-copy WorldQueryBvh and BvhBodyBackend
// ---------------------------------------------------------------------------

/// One exact contact point returned by [`WorldQueryBvh::contact_shape`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ShapeContact {
    /// Core body touched by the query shape.
    pub body: BodyId,
    /// Contact point on the body in world coordinates.
    pub point: Vec3,
    /// Unit normal pointing from the body toward the query shape.
    pub normal: Vec3,
    /// Signed separation along `normal` (negative when penetrating).
    pub separation: f32,
    /// Narrowphase feature identifier (or triangle index for meshes/heightfields).
    pub feature_id: u32,
    /// Compound child index on the target body, or [`NO_CHILD_ID`].
    pub child_id: u32,
}

impl ShapeContact {
    /// Canonical deterministic total order: `(body, child_id, feature_id, separation)`.
    #[inline]
    #[must_use]
    pub fn cmp_order(&self, other: &Self) -> Ordering {
        self.body
            .raw()
            .cmp(&other.body.raw())
            .then_with(|| self.child_id.cmp(&other.child_id))
            .then_with(|| self.feature_id.cmp(&other.feature_id))
            .then_with(|| det_cmp(self.separation, other.separation))
    }

    #[inline]
    fn canonicalize(mut self) -> Self {
        self.point = Vec3::new(
            canonical(self.point.x),
            canonical(self.point.y),
            canonical(self.point.z),
        );
        self.normal = Vec3::new(
            canonical(self.normal.x),
            canonical(self.normal.y),
            canonical(self.normal.z),
        );
        self.separation = canonical(self.separation);
        self
    }
}

impl StateHash for ShapeContact {
    fn hash_into(&self, mix: &mut Mix) {
        self.body.hash_into(mix);
        self.point.hash_into(mix);
        self.normal.hash_into(mix);
        mix.f32(self.separation);
        mix.u64(u64::from(self.feature_id));
        mix.u64(u64::from(self.child_id));
    }
}

#[derive(Clone, Copy, Debug)]
enum SlotPlacement {
    Bvh(BvhHandle),
    Unbounded,
}

#[derive(Clone, Copy, Debug)]
struct WorldSlot {
    generation: u16,
    placement: SlotPlacement,
}

#[inline]
fn is_unbounded_body(body: &Body, bounds: Aabb) -> bool {
    if matches!(*body.shape.geometry, Shape::HalfSpace(_)) {
        return true;
    }
    if let Some(Shape::HalfSpace(_)) = body.shape.query_geometry.as_deref() {
        return true;
    }
    if let Shape::Compound(c) = &*body.shape.geometry
        && c.children()
            .iter()
            .any(|ch| matches!(ch.shape, Shape::HalfSpace(_)))
    {
        return true;
    }
    !(bounds.lower.is_finite()
        && bounds.upper.is_finite()
        && bounds.lower.x.abs() < UNBOUNDED_COORD_LIMIT
        && bounds.lower.y.abs() < UNBOUNDED_COORD_LIMIT
        && bounds.lower.z.abs() < UNBOUNDED_COORD_LIMIT
        && bounds.upper.x.abs() < UNBOUNDED_COORD_LIMIT
        && bounds.upper.y.abs() < UNBOUNDED_COORD_LIMIT
        && bounds.upper.z.abs() < UNBOUNDED_COORD_LIMIT)
}

/// Conservative world AABB covering both simple and complex query geometry of `body`.
#[inline]
fn body_query_bounds(body: &Body) -> Aabb {
    let simple = body.shape.aabb;
    match &body.shape.query_geometry {
        Some(complex) => aabb_union(
            simple,
            complex.compute_aabb(body.transform).inflate(SPECULATIVE_DISTANCE),
        ),
        None => simple,
    }
}

#[inline]
fn body_margin(body: &Body) -> f32 {
    if body.body_type == BodyType::Static {
        0.0
    } else {
        det_max(body.shape.aabb_margin, SPECULATIVE_DISTANCE)
    }
}

/// Dynamic query BVH fed directly from [`World`] body poses and bounds without copying poses.
///
/// Tracks [`World`] epochs so unchanged frames skip sync in O(1), single-step advances update only
/// moved bodies from `World::body_events()`, and topology changes / multi-step jumps reconcile
/// cleanly. Unbounded shapes (such as half-spaces) live in a side list so the BVH root stays tight.
#[derive(Clone, Debug, Default)]
pub struct WorldQueryBvh {
    bvh: DynamicBvh,
    slots: Vec<Option<WorldSlot>>,
    unbounded: Vec<u32>,
    synced_world_id: u64,
    synced_epoch: u64,
    synced_full_epoch: u64,
    synced_step_count: u64,
}

impl WorldQueryBvh {
    /// Creates an empty, unsynchronized query BVH.
    pub fn new() -> Self {
        Self::default()
    }

    /// Clears all indexed bodies and resets sync epochs.
    pub fn clear(&mut self) {
        self.bvh.clear();
        self.slots.clear();
        self.unbounded.clear();
        self.synced_world_id = 0;
        self.synced_epoch = 0;
        self.synced_full_epoch = 0;
        self.synced_step_count = 0;
    }

    /// Underlying [`DynamicBvh`] for inspection and validation.
    #[inline]
    pub fn bvh(&self) -> &DynamicBvh {
        &self.bvh
    }

    /// Synchronizes the BVH directly from `world` without copying poses.
    pub fn sync(&mut self, world: &World) {
        self.sync_inner(world, true);
    }

    /// Synchronizes using incremental insertions only (skipping bulk SAH construction), useful for
    /// verifying query layout-independence.
    pub fn sync_incremental_only(&mut self, world: &World) {
        self.sync_inner(world, false);
    }

    fn sync_inner(&mut self, world: &World, allow_bulk_sah: bool) {
        let world_id = world.query_world_id();
        let epoch = world.query_epoch();
        let full_epoch = world.query_full_epoch();
        let step_count = world.step_count();

        if self.synced_world_id == world_id && self.synced_epoch == epoch && self.synced_epoch != 0 {
            return;
        }

        // Fast incremental path: same world instance, exactly one step, zero topology edits.
        if self.synced_world_id == world_id
            && self.synced_epoch != 0
            && self.synced_full_epoch == full_epoch
            && step_count == self.synced_step_count.wrapping_add(1)
            && self.slots.len() == world.bodies.len()
        {
            for ev in world.body_events().moved {
                let idx = ev.body_id.index();
                let Some(body) = world.bodies.get(idx) else {
                    continue;
                };
                if !body.alive {
                    continue;
                }
                if let Some(slot) = self.slots[idx]
                    && let SlotPlacement::Bvh(handle) = slot.placement
                {
                    let bounds = body_query_bounds(body);
                    self.bvh.update(handle, bounds, body_margin(body));
                }
            }
            self.bvh.refit();
            self.bvh.optimize_if_needed();
            self.synced_epoch = epoch;
            self.synced_step_count = step_count;
            return;
        }

        // Cold bulk SAH build when starting empty or switching to a freshly restored world.
        if allow_bulk_sah
            && ((self.bvh.is_empty() && self.unbounded.is_empty()) || self.synced_world_id != world_id)
            && world.bodies.len() >= 16
        {
            self.rebuild_cold(world);
            self.synced_world_id = world_id;
            self.synced_epoch = epoch;
            self.synced_full_epoch = full_epoch;
            self.synced_step_count = step_count;
            return;
        }

        // Full reconciliation against `world.bodies`.
        if self.slots.len() > world.bodies.len() {
            for idx in world.bodies.len()..self.slots.len() {
                self.remove_slot(idx);
            }
            self.slots.truncate(world.bodies.len());
        } else if self.slots.len() < world.bodies.len() {
            self.slots.resize(world.bodies.len(), None);
        }

        for (idx, body) in world.bodies.iter().enumerate() {
            if !body.alive {
                self.remove_slot(idx);
                continue;
            }
            let bounds = body_query_bounds(body);
            let unbounded = is_unbounded_body(body, bounds);
            let generation = body.shape.generation;

            match self.slots[idx] {
                Some(slot) if slot.generation == generation => match (slot.placement, unbounded) {
                    (SlotPlacement::Bvh(handle), false) => {
                        self.bvh.update(handle, bounds, body_margin(body));
                        self.bvh
                            .set_category_bits(handle, body.shape.filter.category_bits);
                    }
                    (SlotPlacement::Unbounded, true) => {}
                    _ => {
                        self.remove_slot(idx);
                        self.insert_slot(idx, body, bounds, unbounded);
                    }
                },
                Some(_) => {
                    self.remove_slot(idx);
                    self.insert_slot(idx, body, bounds, unbounded);
                }
                None => {
                    self.insert_slot(idx, body, bounds, unbounded);
                }
            }
        }

        self.bvh.refit();
        self.bvh.optimize_if_needed();
        self.synced_world_id = world_id;
        self.synced_epoch = epoch;
        self.synced_full_epoch = full_epoch;
        self.synced_step_count = step_count;
    }

    fn rebuild_cold(&mut self, world: &World) {
        self.bvh.clear();
        self.slots.clear();
        self.slots.resize(world.bodies.len(), None);
        self.unbounded.clear();

        let mut entries: Vec<(Aabb, f32, u64, u64)> = Vec::with_capacity(world.bodies.len());
        let mut entry_body_indices: Vec<usize> = Vec::with_capacity(world.bodies.len());

        for (idx, body) in world.bodies.iter().enumerate() {
            if !body.alive {
                continue;
            }
            let bounds = body_query_bounds(body);
            if is_unbounded_body(body, bounds) {
                self.unbounded.push(idx as u32);
                self.slots[idx] = Some(WorldSlot {
                    generation: body.shape.generation,
                    placement: SlotPlacement::Unbounded,
                });
            } else {
                entries.push((
                    bounds,
                    body_margin(body),
                    body.shape.filter.category_bits,
                    idx as u64,
                ));
                entry_body_indices.push(idx);
            }
        }

        let handles = self.bvh.build_sah_from_entries(&entries);
        for (&idx, handle) in entry_body_indices.iter().zip(handles) {
            self.slots[idx] = Some(WorldSlot {
                generation: world.bodies[idx].shape.generation,
                placement: SlotPlacement::Bvh(handle),
            });
        }
    }

    fn insert_slot(&mut self, idx: usize, body: &Body, bounds: Aabb, unbounded: bool) {
        if unbounded {
            self.unbounded.push(idx as u32);
            self.slots[idx] = Some(WorldSlot {
                generation: body.shape.generation,
                placement: SlotPlacement::Unbounded,
            });
        } else {
            let handle = self.bvh.insert(
                bounds,
                body_margin(body),
                body.shape.filter.category_bits,
                idx as u64,
            );
            self.slots[idx] = Some(WorldSlot {
                generation: body.shape.generation,
                placement: SlotPlacement::Bvh(handle),
            });
        }
    }

    fn remove_slot(&mut self, idx: usize) {
        let Some(slot) = self.slots[idx].take() else {
            return;
        };
        match slot.placement {
            SlotPlacement::Bvh(handle) => self.bvh.remove(handle),
            SlotPlacement::Unbounded => {
                if let Some(pos) = self.unbounded.iter().position(|&id| id == idx as u32) {
                    self.unbounded.swap_remove(pos);
                }
            }
        }
    }

    #[inline]
    fn body_layer(layers: Option<&[u32]>, idx: usize) -> u32 {
        layers.and_then(|l| l.get(idx).copied()).unwrap_or(u32::MAX)
    }

    /// Appends every ray hit against bodies in `world`, sorted in canonical [`QueryHit::cmp_order`].
    pub fn ray_cast_all(&self, world: &World, ray: RayInput, filter: &QueryFilter, out: &mut Vec<QueryHit>) {
        let start = out.len();
        self.ray_cast_unsorted(world, ray, filter, None, out);
        sort_hits(&mut out[start..]);
    }

    /// Returns the first ray hit along `ray` in canonical [`QueryHit::cmp_order`].
    pub fn ray_cast_closest(&self, world: &World, ray: RayInput, filter: &QueryFilter) -> Option<QueryHit> {
        self.ray_cast_closest_with_layers(world, ray, filter, None)
    }

    fn ray_cast_closest_with_layers(
        &self,
        world: &World,
        ray: RayInput,
        filter: &QueryFilter,
        layers: Option<&[u32]>,
    ) -> Option<QueryHit> {
        if !ray.is_valid() || !filter.include_bodies {
            return None;
        }
        let ray_aabb = inflate_aabb(ray.aabb(), RAY_AABB_PAD);
        let mut best: Option<QueryHit> = None;
        let mut local_hits = Vec::new();

        let test_body =
            |idx: usize, cur_max: f32, best: &mut Option<QueryHit>, local_hits: &mut Vec<QueryHit>| -> f32 {
                let Some(body) = world.bodies.get(idx) else {
                    return -1.0;
                };
                if !body.alive {
                    return -1.0;
                }
                let id = idx as u64;
                if !filter.accepts_body(id, body.body_type, Self::body_layer(layers, idx)) {
                    return -1.0;
                }
                let body_aabb = body.shape.query_aabb(body.transform, filter.geometry);
                if !test_bounds_overlap(ray_aabb.lower, ray_aabb.upper, body_aabb.lower, body_aabb.upper) {
                    return -1.0;
                }
                let clipped_ray = RayInput {
                    origin: ray.origin,
                    translation: ray.translation,
                    max_fraction: cur_max,
                };
                local_hits.clear();
                ray_cast_shape(
                    body.shape.query_shape(filter.geometry).0,
                    body.transform,
                    clipped_ray,
                    HitSource::Body,
                    id,
                    local_hits,
                );
                let mut improved = false;
                for hit in local_hits.drain(..) {
                    if best.is_none_or(|b| hit.cmp_order(&b) == Ordering::Less) {
                        *best = Some(hit);
                        improved = true;
                    }
                }
                if improved
                    && let Some(b) = *best
                    && b.fraction > 0.0
                {
                    return b.fraction;
                }
                -1.0
            };

        for &u in &self.unbounded {
            let cur_max = best.map_or(ray.max_fraction, |b| {
                if b.fraction > 0.0 {
                    b.fraction
                } else {
                    ray.max_fraction
                }
            });
            let _ = test_body(u as usize, cur_max, &mut best, &mut local_hits);
        }

        let start_max = best.map_or(ray.max_fraction, |b| {
            if b.fraction > 0.0 {
                b.fraction
            } else {
                ray.max_fraction
            }
        });
        self.bvh.ray_cast(
            ray.origin,
            ray.translation,
            start_max,
            0,
            true,
            |cur_max, _, packed| test_body(packed as usize, cur_max, &mut best, &mut local_hits),
        );
        best
    }

    fn ray_cast_unsorted(
        &self,
        world: &World,
        ray: RayInput,
        filter: &QueryFilter,
        layers: Option<&[u32]>,
        out: &mut Vec<QueryHit>,
    ) {
        if !ray.is_valid() || !filter.include_bodies {
            return;
        }
        let ray_aabb = inflate_aabb(ray.aabb(), RAY_AABB_PAD);
        let mut visit = |idx: usize| {
            let Some(body) = world.bodies.get(idx) else {
                return;
            };
            if !body.alive {
                return;
            }
            let id = idx as u64;
            if !filter.accepts_body(id, body.body_type, Self::body_layer(layers, idx)) {
                return;
            }
            let body_aabb = body.shape.query_aabb(body.transform, filter.geometry);
            if !test_bounds_overlap(ray_aabb.lower, ray_aabb.upper, body_aabb.lower, body_aabb.upper) {
                return;
            }
            ray_cast_shape(
                body.shape.query_shape(filter.geometry).0,
                body.transform,
                ray,
                HitSource::Body,
                id,
                out,
            );
        };
        for &u in &self.unbounded {
            visit(u as usize);
        }
        self.bvh.ray_cast(
            ray.origin,
            ray.translation,
            ray.max_fraction,
            0,
            true,
            |_, _, packed| {
                visit(packed as usize);
                -1.0
            },
        );
    }

    /// Appends every shape-cast hit against bodies in `world`, sorted in canonical order.
    pub fn shape_cast_all(
        &self,
        world: &World,
        cast: &ShapeCastInput<'_>,
        filter: &QueryFilter,
        out: &mut Vec<QueryHit>,
    ) {
        let start = out.len();
        self.shape_cast_unsorted(world, cast, filter, None, out);
        sort_hits(&mut out[start..]);
    }

    /// Returns the first shape-cast hit in canonical [`QueryHit::cmp_order`].
    pub fn shape_cast_closest(
        &self,
        world: &World,
        cast: &ShapeCastInput<'_>,
        filter: &QueryFilter,
    ) -> Option<QueryHit> {
        if !cast.is_valid() || !filter.include_bodies {
            return None;
        }
        let start_aabb = cast.shape.compute_aabb(cast.transform);
        let swept = cast.swept_aabb();
        let mut best: Option<QueryHit> = None;
        let mut local_hits = Vec::new();

        let test_body =
            |idx: usize, cur_max: f32, best: &mut Option<QueryHit>, local_hits: &mut Vec<QueryHit>| -> f32 {
                let Some(body) = world.bodies.get(idx) else {
                    return -1.0;
                };
                if !body.alive {
                    return -1.0;
                }
                let id = idx as u64;
                if !filter.accepts_body(id, body.body_type, u32::MAX) {
                    return -1.0;
                }
                let body_aabb = body.shape.query_aabb(body.transform, filter.geometry);
                if !test_bounds_overlap(swept.lower, swept.upper, body_aabb.lower, body_aabb.upper) {
                    return -1.0;
                }
                let clipped = ShapeCastInput {
                    shape: cast.shape,
                    transform: cast.transform,
                    translation: cast.translation,
                    max_fraction: cur_max,
                };
                local_hits.clear();
                shape_cast_shape(
                    body.shape.query_shape(filter.geometry).0,
                    body.transform,
                    &clipped,
                    HitSource::Body,
                    id,
                    local_hits,
                );
                let mut improved = false;
                for hit in local_hits.drain(..) {
                    if best.is_none_or(|b| hit.cmp_order(&b) == Ordering::Less) {
                        *best = Some(hit);
                        improved = true;
                    }
                }
                if improved
                    && let Some(b) = *best
                    && b.fraction > 0.0
                {
                    return b.fraction;
                }
                -1.0
            };

        for &u in &self.unbounded {
            let cur_max = best.map_or(cast.max_fraction, |b| {
                if b.fraction > 0.0 {
                    b.fraction
                } else {
                    cast.max_fraction
                }
            });
            let _ = test_body(u as usize, cur_max, &mut best, &mut local_hits);
        }
        let start_max = best.map_or(cast.max_fraction, |b| {
            if b.fraction > 0.0 {
                b.fraction
            } else {
                cast.max_fraction
            }
        });
        self.bvh.box_cast(
            start_aabb,
            cast.translation,
            start_max,
            0,
            true,
            |cur_max, _, packed| test_body(packed as usize, cur_max, &mut best, &mut local_hits),
        );
        best
    }

    fn shape_cast_unsorted(
        &self,
        world: &World,
        cast: &ShapeCastInput<'_>,
        filter: &QueryFilter,
        layers: Option<&[u32]>,
        out: &mut Vec<QueryHit>,
    ) {
        if !cast.is_valid() || !filter.include_bodies {
            return;
        }
        let start_aabb = cast.shape.compute_aabb(cast.transform);
        let swept = cast.swept_aabb();
        let mut visit = |idx: usize| {
            let Some(body) = world.bodies.get(idx) else {
                return;
            };
            if !body.alive {
                return;
            }
            let id = idx as u64;
            if !filter.accepts_body(id, body.body_type, Self::body_layer(layers, idx)) {
                return;
            }
            let body_aabb = body.shape.query_aabb(body.transform, filter.geometry);
            if !test_bounds_overlap(swept.lower, swept.upper, body_aabb.lower, body_aabb.upper) {
                return;
            }
            shape_cast_shape(
                body.shape.query_shape(filter.geometry).0,
                body.transform,
                cast,
                HitSource::Body,
                id,
                out,
            );
        };
        for &u in &self.unbounded {
            visit(u as usize);
        }
        self.bvh.box_cast(
            start_aabb,
            cast.translation,
            cast.max_fraction,
            0,
            true,
            |_, _, packed| {
                visit(packed as usize);
                -1.0
            },
        );
    }

    /// Appends every live body whose query AABB overlaps `aabb`, sorted by ascending [`BodyId`].
    pub fn overlap_aabb(&self, world: &World, aabb: Aabb, filter: &QueryFilter, out: &mut Vec<BodyId>) {
        if !filter.include_bodies || !aabb.lower.is_finite() || !aabb.upper.is_finite() {
            return;
        }
        let start = out.len();
        let mut visit = |idx: usize| {
            let Some(body) = world.bodies.get(idx) else {
                return;
            };
            if !body.alive {
                return;
            }
            if !filter.accepts_body(idx as u64, body.body_type, u32::MAX) {
                return;
            }
            let body_aabb = body.shape.query_aabb(body.transform, filter.geometry);
            if test_bounds_overlap(aabb.lower, aabb.upper, body_aabb.lower, body_aabb.upper) {
                out.push(BodyId::from_raw(idx as i32));
            }
        };
        for &u in &self.unbounded {
            visit(u as usize);
        }
        self.bvh.query_aabb(aabb, 0, true, |_, packed| {
            visit(packed as usize);
            true
        });
        out[start..].sort_unstable_by_key(|id| id.raw());
    }

    /// Appends every body overlapping `query`, sorted in canonical [`QueryHit::cmp_order`].
    pub fn overlap_shape(
        &self,
        world: &World,
        query: &OverlapQuery<'_>,
        filter: &QueryFilter,
        out: &mut Vec<QueryHit>,
    ) {
        let start = out.len();
        self.overlap_unsorted(world, query, filter, None, out);
        sort_hits(&mut out[start..]);
    }

    fn overlap_unsorted(
        &self,
        world: &World,
        query: &OverlapQuery<'_>,
        filter: &QueryFilter,
        layers: Option<&[u32]>,
        out: &mut Vec<QueryHit>,
    ) {
        if !query.is_valid() || !filter.include_bodies {
            return;
        }
        let q_aabb = query.aabb();
        let mut visit = |idx: usize| {
            let Some(body) = world.bodies.get(idx) else {
                return;
            };
            if !body.alive {
                return;
            }
            let id = idx as u64;
            if !filter.accepts_body(id, body.body_type, Self::body_layer(layers, idx)) {
                return;
            }
            let body_aabb = body.shape.query_aabb(body.transform, filter.geometry);
            if !test_bounds_overlap(q_aabb.lower, q_aabb.upper, body_aabb.lower, body_aabb.upper) {
                return;
            }
            overlap_shape(
                body.shape.query_shape(filter.geometry).0,
                body.transform,
                query,
                HitSource::Body,
                id,
                out,
            );
        };
        for &u in &self.unbounded {
            visit(u as usize);
        }
        self.bvh.query_aabb(q_aabb, 0, true, |_, packed| {
            visit(packed as usize);
            true
        });
    }

    /// Appends every closest-point hit within `input.max_distance`, sorted in canonical order.
    pub fn closest_point_all(
        &self,
        world: &World,
        input: ClosestPointInput,
        filter: &QueryFilter,
        out: &mut Vec<QueryHit>,
    ) {
        let start = out.len();
        self.closest_point_unsorted(world, input, filter, None, out);
        sort_hits(&mut out[start..]);
    }

    /// Returns the nearest point on any matching body within `input.max_distance`.
    pub fn closest_point(
        &self,
        world: &World,
        input: ClosestPointInput,
        filter: &QueryFilter,
    ) -> Option<QueryHit> {
        if !input.is_valid() || !filter.include_bodies {
            return None;
        }
        let max_sq = if input.max_distance.is_finite() {
            let sq = input.max_distance * input.max_distance;
            if sq.is_finite() {
                sq.next_up()
            } else {
                f32::INFINITY
            }
        } else {
            f32::INFINITY
        };
        let mut best: Option<QueryHit> = None;
        let mut local_hits = Vec::new();

        let mut test_body = |idx: usize, cur_sq: f32| -> f32 {
            let Some(body) = world.bodies.get(idx) else {
                return cur_sq;
            };
            if !body.alive {
                return cur_sq;
            }
            let id = idx as u64;
            if !filter.accepts_body(id, body.body_type, u32::MAX) {
                return cur_sq;
            }
            let cur_dist = best.map_or(input.max_distance, |b| b.fraction);
            if cur_dist.is_finite() {
                let body_aabb = body.shape.query_aabb(body.transform, filter.geometry);
                if aabb_point_distance_sq(body_aabb, input.point) > cur_dist * cur_dist {
                    return cur_sq;
                }
            }
            let clipped = ClosestPointInput {
                point: input.point,
                max_distance: cur_dist,
            };
            local_hits.clear();
            closest_point_shape(
                body.shape.query_shape(filter.geometry).0,
                body.transform,
                clipped,
                HitSource::Body,
                id,
                &mut local_hits,
            );
            let mut next_sq = cur_sq;
            for hit in local_hits.drain(..) {
                if best.is_none_or(|b| hit.cmp_order(&b) == Ordering::Less) {
                    best = Some(hit);
                    if hit.fraction.is_finite() {
                        let sq = hit.fraction * hit.fraction;
                        if sq.is_finite() {
                            next_sq = det_min(next_sq, sq.next_up());
                        }
                    }
                }
            }
            next_sq
        };

        let mut bound_sq = max_sq;
        for &u in &self.unbounded {
            bound_sq = test_body(u as usize, bound_sq);
        }
        self.bvh
            .query_closest(input.point, bound_sq, 0, true, |cur_sq, _, packed| {
                test_body(packed as usize, cur_sq)
            });
        best
    }

    fn closest_point_unsorted(
        &self,
        world: &World,
        input: ClosestPointInput,
        filter: &QueryFilter,
        layers: Option<&[u32]>,
        out: &mut Vec<QueryHit>,
    ) {
        if !input.is_valid() || !filter.include_bodies {
            return;
        }
        let mut visit = |idx: usize| {
            let Some(body) = world.bodies.get(idx) else {
                return;
            };
            if !body.alive {
                return;
            }
            let id = idx as u64;
            if !filter.accepts_body(id, body.body_type, Self::body_layer(layers, idx)) {
                return;
            }
            if input.max_distance.is_finite() {
                let body_aabb = body.shape.query_aabb(body.transform, filter.geometry);
                if aabb_point_distance_sq(body_aabb, input.point) > input.max_distance * input.max_distance {
                    return;
                }
            }
            closest_point_shape(
                body.shape.query_shape(filter.geometry).0,
                body.transform,
                input,
                HitSource::Body,
                id,
                out,
            );
        };

        for &u in &self.unbounded {
            visit(u as usize);
        }
        if input.max_distance.is_finite() {
            let e = Vec3::new(input.max_distance, input.max_distance, input.max_distance);
            let search = Aabb {
                lower: input.point - e,
                upper: input.point + e,
            };
            self.bvh.query_aabb(search, 0, true, |_, packed| {
                visit(packed as usize);
                true
            });
        } else {
            // Unbounded `closest_point_all` visits every indexed body.
            let max_sq = f32::INFINITY;
            self.bvh
                .query_closest(input.point, max_sq, 0, true, |cur_sq, _, packed| {
                    visit(packed as usize);
                    cur_sq
                });
        }
    }

    /// Computes exact contact points between `shape` at `transform` and every matching body in
    /// `world` within `margin` (metres), sorted canonically by [`ShapeContact::cmp_order`].
    pub fn contact_shape(
        &self,
        world: &World,
        shape: &Shape,
        transform: Transform,
        margin: f32,
        filter: &QueryFilter,
        out: &mut Vec<ShapeContact>,
    ) {
        if !filter.include_bodies || !transform_is_finite(transform) || margin.is_nan() || margin < 0.0 {
            return;
        }
        let start = out.len();
        let query_aabb = shape.compute_aabb(transform).inflate(margin);
        let mut visit = |idx: usize| {
            let Some(body) = world.bodies.get(idx) else {
                return;
            };
            if !body.alive || !filter.accepts_body(idx as u64, body.body_type, u32::MAX) {
                return;
            }
            let body_aabb = body.shape.query_aabb(body.transform, filter.geometry);
            if !test_bounds_overlap(
                query_aabb.lower,
                query_aabb.upper,
                body_aabb.lower,
                body_aabb.upper,
            ) {
                return;
            }
            collide_query_vs_target(
                BodyId::from_raw(idx as i32),
                body.shape.query_shape(filter.geometry).0,
                body.transform,
                ContactQuery {
                    shape,
                    transform,
                    margin,
                },
                NO_CHILD_ID,
                out,
            );
        };
        for &u in &self.unbounded {
            visit(u as usize);
        }
        self.bvh.query_aabb(query_aabb, 0, true, |_, packed| {
            visit(packed as usize);
            true
        });
        out[start..].sort_by(ShapeContact::cmp_order);
    }

    fn column_extent(
        &self,
        world: &World,
        xz: [f32; 2],
        filter: &QueryFilter,
        layers: Option<&[u32]>,
    ) -> BodyColumnExtent {
        let mut acc = BodyColumnExtent::Empty;
        if !filter.include_bodies {
            return acc;
        }
        let col_aabb = Aabb {
            lower: Vec3::new(xz[0], f32::NEG_INFINITY, xz[1]),
            upper: Vec3::new(xz[0], f32::INFINITY, xz[1]),
        };
        let mut visit = |idx: usize| {
            let Some(body) = world.bodies.get(idx) else {
                return;
            };
            if !body.alive
                || !transform_is_finite(body.transform)
                || !filter.accepts_body(idx as u64, body.body_type, Self::body_layer(layers, idx))
            {
                return;
            }
            acc = fold_column_extent(acc, body.shape.query_aabb(body.transform, filter.geometry), xz);
        };
        for &u in &self.unbounded {
            visit(u as usize);
        }
        self.bvh.query_aabb(col_aabb, 0, true, |_, packed| {
            visit(packed as usize);
            true
        });
        acc
    }
}

/// BVH-accelerated [`BodyQueryBackend`] over a [`World`] and its synchronized [`WorldQueryBvh`].
///
/// Produces bit-identical results to [`crate::query::unified::BruteForceBodyBackend`] in both
/// [`Mode::Strict`] and [`Mode::Fast`].
#[derive(Clone, Copy, Debug)]
pub struct BvhBodyBackend<'a> {
    world: &'a World,
    bvh: &'a WorldQueryBvh,
    layers: Option<&'a [u32]>,
}

impl<'a> BvhBodyBackend<'a> {
    /// Wraps `world` and its synchronized `bvh` with every body on layer mask `u32::MAX`.
    #[inline]
    #[must_use]
    pub fn new(world: &'a World, bvh: &'a WorldQueryBvh) -> Self {
        Self {
            world,
            bvh,
            layers: None,
        }
    }

    /// Attaches per-body layer masks indexed by `BodyId::index()`.
    #[inline]
    #[must_use]
    pub fn with_layers(mut self, layers: &'a [u32]) -> Self {
        self.layers = Some(layers);
        self
    }
}

impl BodyQueryBackend for BvhBodyBackend<'_> {
    fn capture_tap(&self) -> Option<&dyn QueryTap> {
        Some(self.world)
    }

    fn ray_cast(&self, ray: RayInput, filter: &QueryFilter, _mode: Mode, out: &mut Vec<QueryHit>) {
        self.bvh
            .ray_cast_unsorted(self.world, ray, filter, self.layers, out);
    }

    fn shape_cast(
        &self,
        cast: &ShapeCastInput<'_>,
        filter: &QueryFilter,
        _mode: Mode,
        out: &mut Vec<QueryHit>,
    ) {
        self.bvh
            .shape_cast_unsorted(self.world, cast, filter, self.layers, out);
    }

    fn overlap(&self, query: &OverlapQuery<'_>, filter: &QueryFilter, _mode: Mode, out: &mut Vec<QueryHit>) {
        self.bvh
            .overlap_unsorted(self.world, query, filter, self.layers, out);
    }

    fn closest_point(
        &self,
        input: ClosestPointInput,
        filter: &QueryFilter,
        _mode: Mode,
        out: &mut Vec<QueryHit>,
    ) {
        self.bvh
            .closest_point_unsorted(self.world, input, filter, self.layers, out);
    }

    fn column_extent(&self, xz: [f32; 2], filter: &QueryFilter) -> BodyColumnExtent {
        self.bvh.column_extent(self.world, xz, filter, self.layers)
    }

    fn floor_motion(&self, stable_id: u64) -> FloorMotion {
        let Ok(idx) = usize::try_from(stable_id) else {
            return FloorMotion::stationary();
        };
        let Some(body) = self.world.bodies.get(idx) else {
            return FloorMotion::stationary();
        };
        if !body.alive {
            return FloorMotion::stationary();
        }
        let v = body.linear_velocity;
        FloorMotion::from_linear([v.x, v.y, v.z])
    }
}

// ---------------------------------------------------------------------------
// Shape-vs-shape contact narrowphase adapter for WorldQueryBvh::contact_shape
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct ContactQuery<'a> {
    shape: &'a Shape,
    transform: Transform,
    margin: f32,
}

fn collide_query_vs_target(
    body: BodyId,
    target: &Shape,
    target_xf: Transform,
    query: ContactQuery<'_>,
    child_id: u32,
    out: &mut Vec<ShapeContact>,
) {
    if let Shape::Compound(q_comp) = query.shape {
        for ch in q_comp.children() {
            let child_q_xf = mul_transforms(query.transform, ch.transform);
            collide_query_vs_target(
                body,
                target,
                target_xf,
                ContactQuery {
                    shape: &ch.shape,
                    transform: child_q_xf,
                    margin: query.margin,
                },
                child_id,
                out,
            );
        }
        return;
    }
    if let Shape::Compound(t_comp) = target {
        let local_q = transform_aabb(
            invert_transform(target_xf),
            query.shape.compute_aabb(query.transform).inflate(query.margin),
        );
        for c_idx in t_comp.overlapping_children(local_q) {
            if let Some(ch) = t_comp.child(c_idx) {
                let child_t_xf = mul_transforms(target_xf, ch.transform);
                collide_query_vs_target(body, &ch.shape, child_t_xf, query, c_idx as u32, out);
            }
        }
        return;
    }

    match target {
        Shape::Mesh(mesh) => {
            let xf_b_to_a = inv_mul_transforms(target_xf, query.transform);
            let manifolds = collide_source_and_shape(mesh, query.shape, xf_b_to_a, true, true);
            for m in &manifolds {
                let n = rotate_vector(target_xf.q, m.normal).normalize();
                if n == Vec3::ZERO {
                    continue;
                }
                for p in m.points() {
                    if p.separation <= query.margin {
                        out.push(
                            ShapeContact {
                                body,
                                point: transform_point(target_xf, p.anchor_a),
                                normal: n,
                                separation: p.separation,
                                feature_id: if p.triangle_index >= 0 {
                                    p.triangle_index as u32
                                } else {
                                    p.feature_id
                                },
                                child_id,
                            }
                            .canonicalize(),
                        );
                    }
                }
            }
        }
        Shape::HeightField(hf) => {
            let xf_b_to_a = inv_mul_transforms(target_xf, query.transform);
            let manifolds = collide_source_and_shape(hf, query.shape, xf_b_to_a, true, true);
            for m in &manifolds {
                let n = rotate_vector(target_xf.q, m.normal).normalize();
                if n == Vec3::ZERO {
                    continue;
                }
                for p in m.points() {
                    if p.separation <= query.margin {
                        out.push(
                            ShapeContact {
                                body,
                                point: transform_point(target_xf, p.anchor_a),
                                normal: n,
                                separation: p.separation,
                                feature_id: if p.triangle_index >= 0 {
                                    p.triangle_index as u32
                                } else {
                                    p.feature_id
                                },
                                child_id,
                            }
                            .canonicalize(),
                        );
                    }
                }
            }
        }
        _ => {
            // Convex or half-space pair: order by ShapeKind so higher kind is shape A.
            let swapped = target.kind() < query.shape.kind();
            let (shape_a, xf_a, shape_b, xf_b) = if swapped {
                (query.shape, query.transform, target, target_xf)
            } else {
                (target, target_xf, query.shape, query.transform)
            };
            let rel_xf = inv_mul_transforms(xf_a, xf_b);
            let mut local = LocalManifold::default();
            collide_ordered_pair(&mut local, shape_a, shape_b, rel_xf);
            if local.point_count == 0 {
                return;
            }
            let raw_normal = rotate_vector(xf_a.q, local.normal).normalize();
            if raw_normal == Vec3::ZERO {
                return;
            }
            let world_normal = if swapped { -raw_normal } else { raw_normal };
            for p in local.points() {
                if p.separation <= query.margin {
                    let pt_a = transform_point(xf_a, p.point);
                    let pt_on_target = if swapped {
                        pt_a + raw_normal.scale(p.separation)
                    } else {
                        pt_a
                    };
                    out.push(
                        ShapeContact {
                            body,
                            point: pt_on_target,
                            normal: world_normal,
                            separation: p.separation,
                            feature_id: make_feature_id(p.pair),
                            child_id,
                        }
                        .canonicalize(),
                    );
                }
            }
        }
    }
}

/// Dispatches ordered pairs where `a.kind() >= b.kind()` for convex and half-space shapes.
fn collide_ordered_pair(m: &mut LocalManifold, a: &Shape, b: &Shape, xf: Transform) {
    debug_assert!(a.kind() >= b.kind());
    let mut simplex = SimplexCache::default();
    let mut sat = SatCache::default();
    match (a.kind(), b.kind()) {
        (ShapeKind::Sphere, ShapeKind::Sphere) => {
            if let (Shape::Sphere(sa), Shape::Sphere(sb)) = (a, b) {
                collide_spheres(m, sa, sb, xf);
            }
        }
        (ShapeKind::Capsule, ShapeKind::Sphere) => {
            if let (Shape::Capsule(ca), Shape::Sphere(sb)) = (a, b) {
                collide_capsule_and_sphere(m, ca, sb, xf);
            }
        }
        (ShapeKind::Capsule, ShapeKind::Capsule) => {
            if let (Shape::Capsule(ca), Shape::Capsule(cb)) = (a, b) {
                collide_capsules(m, ca, cb, xf);
            }
        }
        (ShapeKind::Hull, ShapeKind::Sphere) => {
            if let (Shape::Hull(ha), Shape::Sphere(sb)) = (a, b) {
                collide_hull_and_sphere(m, ha, sb, xf, &mut simplex);
            }
        }
        (ShapeKind::Hull, ShapeKind::Capsule) => {
            if let (Shape::Hull(ha), Shape::Capsule(cb)) = (a, b) {
                collide_hull_and_capsule(m, ha, cb, xf, &mut simplex);
            }
        }
        (ShapeKind::Hull, ShapeKind::Hull) => {
            if let (Shape::Hull(ha), Shape::Hull(hb)) = (a, b) {
                collide_hulls(m, ha, hb, xf, &mut sat);
            }
        }
        (ShapeKind::HalfSpace, ShapeKind::Sphere) => {
            if let (Shape::HalfSpace(pa), Shape::Sphere(sb)) = (a, b) {
                collide_half_space_and_sphere(m, pa, sb, xf);
            }
        }
        (ShapeKind::HalfSpace, ShapeKind::Capsule) => {
            if let (Shape::HalfSpace(pa), Shape::Capsule(cb)) = (a, b) {
                collide_half_space_and_capsule(m, pa, cb, xf);
            }
        }
        (ShapeKind::HalfSpace, ShapeKind::Hull) => {
            if let (Shape::HalfSpace(pa), Shape::Hull(hb)) = (a, b) {
                collide_half_space_and_hull(m, pa, hb, xf);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod zero_category_tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;
    use crate::{BodyDef, BodyType, Shape, ShapeDef, Vec3, World, WorldDef};

    #[test]
    fn bvh_queries_find_body_with_zero_category_bits() {
        let mut world = World::new(WorldDef::default());
        let mut shape = ShapeDef::new(Shape::sphere(Vec3::ZERO, 1.0));
        shape.filter.category_bits = 0;
        shape.filter.group_index = 1;
        let id = world
            .create_body(&BodyDef::new(BodyType::Static, Vec3::ZERO, shape))
            .expect("valid body");
        let mut bvh = WorldQueryBvh::new();
        bvh.sync(&world);
        let ray = RayInput::segment(Vec3::new(-5.0, 0.0, 0.0), Vec3::new(5.0, 0.0, 0.0));
        let hit = bvh.ray_cast_closest(&world, ray, &QueryFilter::default());
        assert_eq!(hit.map(|h| h.stable_id), Some(id.raw() as u64));
    }
}
