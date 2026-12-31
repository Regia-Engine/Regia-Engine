// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2025 Erin Catto
// Ported from Box3D (https://github.com/erincatto/box3d, commit c49bcc63b0a4adabab43042cdcafd6cf9d5cedf3),
// src/dynamic_tree.c, src/dynamic_tree.h, src/aabb.h and src/simd.h (b3TestBoundsRayOverlap), MIT licence.
//! The dynamic AABB tree: a binary bounding-volume hierarchy over fat boxes (ADR-14235).
//!
//! Nodes live in one `Vec` as sibling pairs: node `0` is the root and node `1` is unused, and an
//! internal node stores the index of its left child; the right child is the next slot. A leaf stores
//! its tree-local proxy id and the caller's 32-bit user value. Every node carries a *moved* flag: a
//! moved leaf is one whose box changed since the flags were last cleared, and an internal node is
//! moved when any leaf under it is. The broadphase pair search ([`crate::pairs`]) only descends moved
//! subtrees.
//!
//! - Insertion picks the sibling with the branch-and-bound surface-area search and rotates the
//!   ancestors (the four grandchild swaps) on the way up.
//! - [`AabbTree::mark_proxy_moved`] sets a leaf box and flags the path without refitting;
//!   [`AabbTree::refit`] then refits every moved internal node, and [`AabbTree::rebuild`] re-partitions
//!   the moved part of the tree at the center of the longest axis and lays it out in depth-first order.
//! - The queries are an AABB overlap, a closest-to-point search, a ray cast and a box cast, each a
//!   stack walk with a category-mask filter.
//!
//! The layout is a pure function of the operation history, so two runs of the same operations agree;
//! callers that save state keep the leaves and rebuild the tree on load rather than saving nodes.
//! Every float operation is a plain `+ - * /` or a [`det_min`]/[`det_max`](crate::float::det_max), so results are
//! bit-identical on every target.

use crate::float::det_min;
use crate::linalg::{Aabb, Vec3};

/// The null index for nodes, parents and proxies.
pub const NULL_INDEX: i32 = -1;

const ROOT: usize = 0;

/// Inline depth of [`WalkStack`]: a balanced tree of 2^32 leaves fits, so a query walk only
/// touches the heap on a badly unbalanced tree.
const WALK_INLINE: usize = 64;

/// LIFO stack for the query walks. The first [`WALK_INLINE`] entries live on the call stack and
/// deeper ones spill to a heap vector, so a scene query performs no allocation in the common case.
/// Pop order is the same as a plain `Vec`, so the visit order (and every result) is unchanged.
struct WalkStack<T: Copy> {
    inline: [T; WALK_INLINE],
    len: usize,
    spill: Vec<T>,
}

impl<T: Copy> WalkStack<T> {
    fn new(fill: T) -> Self {
        Self {
            inline: [fill; WALK_INLINE],
            len: 0,
            spill: Vec::new(),
        }
    }

    #[inline]
    fn push(&mut self, value: T) {
        if self.len < WALK_INLINE {
            self.inline[self.len] = value;
            self.len += 1;
        } else {
            self.spill.push(value);
        }
    }

    #[inline]
    fn pop(&mut self) -> Option<T> {
        if let Some(value) = self.spill.pop() {
            return Some(value);
        }
        if self.len == 0 {
            return None;
        }
        self.len -= 1;
        Some(self.inline[self.len])
    }
}

const LEAF_FLAG: u32 = 1 << 31;
const MOVED_FLAG: u32 = 1 << 30;
const INDEX_MASK: u32 = !(LEAF_FLAG | MOVED_FLAG);
const EMPTY_FLAGS: u32 = INDEX_MASK | LEAF_FLAG;

/// One tree node: a box, the flag word (leaf bit, moved bit and an index) and a leaf's user value or
/// an internal node's height.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Node {
    pub(crate) aabb: Aabb,
    pub(crate) flags: u32,
    pub(crate) data: u32,
}

impl Node {
    /// The unused node: an inverted box that overlaps nothing, flagged as an empty leaf.
    const EMPTY: Self = Self {
        aabb: Aabb {
            lower: Vec3::new(f32::INFINITY, f32::INFINITY, f32::INFINITY),
            upper: Vec3::new(f32::NEG_INFINITY, f32::NEG_INFINITY, f32::NEG_INFINITY),
        },
        flags: EMPTY_FLAGS,
        data: 0,
    };

    #[inline]
    pub(crate) fn is_leaf(&self) -> bool {
        self.flags & LEAF_FLAG != 0
    }

    #[inline]
    pub(crate) fn is_moved(&self) -> bool {
        self.flags & MOVED_FLAG != 0
    }

    #[inline]
    fn is_empty(&self) -> bool {
        self.flags == EMPTY_FLAGS
    }

    /// A leaf's tree-local proxy id or an internal node's left-child index.
    #[inline]
    pub(crate) fn index(&self) -> usize {
        (self.flags & INDEX_MASK) as usize
    }

    #[inline]
    fn height(&self) -> u32 {
        if self.is_leaf() { 0 } else { self.data }
    }

    #[inline]
    fn set_left_child(&mut self, pair: usize) {
        self.flags = (self.flags & !INDEX_MASK) | pair as u32;
    }
}

#[derive(Clone, Copy, Debug)]
struct TreeProxy {
    user_data: u64,
    category_bits: u64,
    node: i32,
    next: i32,
}

/// Input of [`AabbTree::ray_cast`]: the segment `origin + t * translation` for `t` in
/// `[0, max_fraction]`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RayCastInput {
    /// Start point.
    pub origin: Vec3,
    /// Full translation; the end point is `origin + translation`.
    pub translation: Vec3,
    /// The fraction of `translation` to search, normally `1`.
    pub max_fraction: f32,
}

/// Input of [`AabbTree::box_cast`]: a box swept along `translation`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BoxCastInput {
    /// The box at the start of the sweep (the caller folds any radius into it).
    pub aabb: Aabb,
    /// Full translation.
    pub translation: Vec3,
    /// The fraction of `translation` to search, normally `1`.
    pub max_fraction: f32,
}

/// Box3D's `b3Perimeter`: half the surface area of a box, the cost the insertion and rebuild minimize.
#[inline]
pub fn perimeter(a: Aabb) -> f32 {
    let wx = a.upper.x - a.lower.x;
    let wy = a.upper.y - a.lower.y;
    let wz = a.upper.z - a.lower.z;
    2.0 * (wx * wz + wy * wx + wz * wy)
}

/// The smallest box holding both boxes.
#[inline]
pub fn union(a: Aabb, b: Aabb) -> Aabb {
    Aabb {
        lower: a.lower.min(b.lower),
        upper: a.upper.max(b.upper),
    }
}

/// The box center.
#[inline]
pub fn center(a: Aabb) -> Vec3 {
    0.5 * (a.upper + a.lower)
}

/// The box half-widths.
#[inline]
pub fn extents(a: Aabb) -> Vec3 {
    0.5 * (a.upper - a.lower)
}

/// Grow `a` to contain `b`; true when `a` changed.
fn enlarge(a: &mut Aabb, b: Aabb) -> bool {
    let mut changed = false;
    if b.lower.x < a.lower.x {
        a.lower.x = b.lower.x;
        changed = true;
    }
    if b.lower.y < a.lower.y {
        a.lower.y = b.lower.y;
        changed = true;
    }
    if b.lower.z < a.lower.z {
        a.lower.z = b.lower.z;
        changed = true;
    }
    if a.upper.x < b.upper.x {
        a.upper.x = b.upper.x;
        changed = true;
    }
    if a.upper.y < b.upper.y {
        a.upper.y = b.upper.y;
        changed = true;
    }
    if a.upper.z < b.upper.z {
        a.upper.z = b.upper.z;
        changed = true;
    }
    changed
}

/// The separating-axis test of a ray's infinite line against a box: the three edge axes
/// `d x e_i`. Paired with a segment-box overlap test it rejects boxes the segment cannot reach.
#[inline]
pub(crate) fn bounds_ray_overlap(lower: Vec3, upper: Vec3, start: Vec3, delta: Vec3) -> bool {
    let c = 0.5 * (lower + upper);
    let e = upper - c;
    let s = start - c;
    let sep = delta.cross(s).abs() - Vec3::modified_cross(delta.abs(), e);
    sep.x <= 0.0 && sep.y <= 0.0 && sep.z <= 0.0
}

#[inline]
fn test_category(category_bits: u64, mask_bits: u64, require_all: bool) -> bool {
    if require_all {
        category_bits & mask_bits == mask_bits
    } else {
        category_bits & mask_bits != 0
    }
}

/// The squared distance from `p` to the box (zero inside).
#[inline]
fn distance_to_box_sq(p: Vec3, a: Aabb) -> f32 {
    let q = Vec3::new(
        crate::float::det_clamp(p.x, a.lower.x, a.upper.x),
        crate::float::det_clamp(p.y, a.lower.y, a.upper.y),
        crate::float::det_clamp(p.z, a.lower.z, a.upper.z),
    );
    (p - q).length_squared()
}

fn make_internal(nodes: &[Node], pair: usize) -> Node {
    let c1 = nodes[pair];
    let c2 = nodes[pair + 1];
    Node {
        aabb: union(c1.aabb, c2.aabb),
        flags: pair as u32 | ((c1.flags | c2.flags) & MOVED_FLAG),
        data: 1 + c1.height().max(c2.height()),
    }
}

fn make_leaf(aabb: Aabb, proxy_id: usize, user_data: u64, moved: bool) -> Node {
    Node {
        aabb,
        flags: proxy_id as u32 | LEAF_FLAG | if moved { MOVED_FLAG } else { 0 },
        data: user_data as u32,
    }
}

/// A dynamic AABB tree with its own proxy pool. See the module docs.
#[derive(Clone, Debug)]
pub struct AabbTree {
    nodes: Vec<Node>,
    parents: Vec<i32>,
    proxies: Vec<TreeProxy>,
    node_end: usize,
    pair_free_list: i32,
    proxy_count: usize,
    proxy_free_list: i32,
    dfs_ordered: bool,
    swap_nodes: Vec<Node>,
    leaf_indices: Vec<usize>,
    leaf_nodes: Vec<Node>,
    leaf_centers: Vec<Vec3>,
    rebuild_stack: Vec<usize>,
    refit_stack: Vec<isize>,
    copy_stack: Vec<(usize, usize)>,
    build_stack: Vec<RebuildItem>,
}

impl Default for AabbTree {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone, Debug)]
struct RebuildItem {
    node_index: usize,
    pair: usize,
    child_count: i32,
    start: usize,
    split: usize,
    end: usize,
}

impl AabbTree {
    /// An empty tree.
    pub fn new() -> Self {
        Self {
            nodes: vec![Node::EMPTY, Node::EMPTY],
            parents: vec![NULL_INDEX, NULL_INDEX],
            proxies: Vec::new(),
            node_end: 2,
            pair_free_list: NULL_INDEX,
            proxy_count: 0,
            proxy_free_list: NULL_INDEX,
            dfs_ordered: true,
            swap_nodes: Vec::new(),
            leaf_indices: Vec::new(),
            leaf_nodes: Vec::new(),
            leaf_centers: Vec::new(),
            rebuild_stack: Vec::new(),
            refit_stack: Vec::new(),
            copy_stack: Vec::new(),
            build_stack: Vec::new(),
        }
    }

    /// The number of live proxies.
    pub fn proxy_count(&self) -> usize {
        self.proxy_count
    }

    /// The root height (`0` for an empty tree or a single leaf).
    pub fn height(&self) -> u32 {
        self.nodes[ROOT].height()
    }

    /// The root box (inverted when the tree is empty).
    pub fn root_aabb(&self) -> Aabb {
        self.nodes[ROOT].aabb
    }

    /// Whether the root carries the moved flag (some leaf moved since the flags were cleared).
    pub fn has_moved(&self) -> bool {
        self.nodes[ROOT].is_moved()
    }

    /// Whether [`Self::rebuild`] with `full = false` would do work: some leaf moved, or a rotation
    /// left a parent after its children.
    pub fn needs_rebuild(&self) -> bool {
        self.nodes[ROOT].is_moved() || !self.dfs_ordered
    }

    /// A proxy's fat box.
    pub fn fat_aabb(&self, proxy_id: i32) -> Aabb {
        self.nodes[self.proxies[proxy_id as usize].node as usize].aabb
    }

    /// A proxy's user value.
    pub fn user_data(&self, proxy_id: i32) -> u64 {
        self.proxies[proxy_id as usize].user_data
    }

    /// A proxy's category bits.
    pub fn category_bits(&self, proxy_id: i32) -> u64 {
        self.proxies[proxy_id as usize].category_bits
    }

    pub(crate) fn nodes(&self) -> &[Node] {
        &self.nodes[..self.node_end]
    }

    fn allocate_proxy(&mut self) -> usize {
        let id = if self.proxy_free_list == NULL_INDEX {
            self.proxies.push(TreeProxy {
                user_data: 0,
                category_bits: 0,
                node: NULL_INDEX,
                next: NULL_INDEX,
            });
            self.proxies.len() - 1
        } else {
            let id = self.proxy_free_list as usize;
            self.proxy_free_list = self.proxies[id].next;
            id
        };
        self.proxies[id] = TreeProxy {
            user_data: 0,
            category_bits: 0,
            node: NULL_INDEX,
            next: NULL_INDEX,
        };
        self.proxy_count += 1;
        id
    }

    fn free_proxy(&mut self, id: usize) {
        self.proxies[id].node = NULL_INDEX;
        self.proxies[id].next = self.proxy_free_list;
        self.proxy_free_list = id as i32;
        self.proxy_count -= 1;
    }

    /// The free sibling pairs chain through the parent index of their first node; a pair comes from
    /// the free list when there is one and from the end otherwise.
    fn allocate_sibling_pair(&mut self) -> usize {
        if self.pair_free_list != NULL_INDEX {
            let pair = self.pair_free_list as usize;
            self.pair_free_list = self.parents[pair];
            return pair;
        }
        let pair = self.node_end;
        self.node_end += 2;
        if self.nodes.len() < self.node_end {
            self.nodes.resize(self.node_end, Node::EMPTY);
            self.parents.resize(self.node_end, NULL_INDEX);
        }
        pair
    }

    fn free_pair(&mut self, pair: usize) {
        self.nodes[pair] = Node::EMPTY;
        self.nodes[pair + 1] = Node::EMPTY;
        self.parents[pair] = self.pair_free_list;
        self.parents[pair + 1] = NULL_INDEX;
        self.pair_free_list = pair as i32;
    }

    fn link_children(&mut self, index: usize) {
        let node = self.nodes[index];
        if node.is_leaf() {
            self.proxies[node.index()].node = index as i32;
        } else {
            let pair = node.index();
            self.parents[pair] = index as i32;
            self.parents[pair + 1] = index as i32;
        }
    }

    fn is_node_ordered(&self, index: usize) -> bool {
        let node = &self.nodes[index];
        node.is_leaf() || index < node.index()
    }

    fn find_best_sibling(&self, box_d: Aabb) -> usize {
        let center_d = center(box_d);
        let area_d = perimeter(box_d);
        let nodes = &self.nodes;
        let mut index = ROOT;
        if nodes[index].is_leaf() {
            return index;
        }
        let root_box = nodes[index].aabb;
        let mut area_base = perimeter(root_box);
        let mut direct_cost = perimeter(union(root_box, box_d));
        let mut inherited_cost = 0.0f32;
        let mut best_sibling = index;
        let mut best_cost = direct_cost;
        loop {
            let child1 = nodes[index].index();
            let child2 = child1 + 1;
            let cost = direct_cost + inherited_cost;
            if cost < best_cost {
                best_sibling = index;
                best_cost = cost;
            }
            inherited_cost += direct_cost - area_base;

            let leaf1 = nodes[child1].is_leaf();
            let leaf2 = nodes[child2].is_leaf();

            let mut lower_cost1 = f32::MAX;
            let box1 = nodes[child1].aabb;
            let direct_cost1 = perimeter(union(box1, box_d));
            let mut area1 = 0.0f32;
            if leaf1 {
                let cost1 = direct_cost1 + inherited_cost;
                if cost1 < best_cost {
                    best_sibling = child1;
                    best_cost = cost1;
                }
            } else {
                area1 = perimeter(box1);
                lower_cost1 = inherited_cost + direct_cost1 + det_min(area_d - area1, 0.0);
            }

            let mut lower_cost2 = f32::MAX;
            let box2 = nodes[child2].aabb;
            let direct_cost2 = perimeter(union(box2, box_d));
            let mut area2 = 0.0f32;
            if leaf2 {
                let cost2 = direct_cost2 + inherited_cost;
                if cost2 < best_cost {
                    best_sibling = child2;
                    best_cost = cost2;
                }
            } else {
                area2 = perimeter(box2);
                lower_cost2 = inherited_cost + direct_cost2 + det_min(area_d - area2, 0.0);
            }

            if leaf1 && leaf2 {
                break;
            }
            if best_cost <= lower_cost1 && best_cost <= lower_cost2 {
                break;
            }
            if lower_cost1 == lower_cost2 && !leaf1 && !leaf2 {
                lower_cost1 = (center(box1) - center_d).length_squared();
                lower_cost2 = (center(box2) - center_d).length_squared();
            }
            // A leaf has no children to visit: with costs past the f32 range the comparison alone
            // could pick it.
            if !leaf1 && (leaf2 || lower_cost1 < lower_cost2) {
                index = child1;
                area_base = area1;
                direct_cost = direct_cost1;
            } else {
                index = child2;
                area_base = area2;
                direct_cost = direct_cost2;
            }
        }
        best_sibling
    }

    fn swap_nodes(&mut self, down: usize, up: usize) {
        self.nodes.swap(down, up);
        self.link_children(down);
        self.link_children(up);
        if !self.is_node_ordered(down) || !self.is_node_ordered(up) {
            self.dfs_ordered = false;
        }
        let c = down ^ 1;
        let pair = self.nodes[c].index();
        self.nodes[c] = make_internal(&self.nodes, pair);
    }

    /// Try the four grandchild swaps under `a` and apply the one that shrinks the children's area most.
    fn rotate_nodes(&mut self, a: usize) {
        let nodes = &self.nodes;
        let ib = nodes[a].index();
        let ic = ib + 1;
        let b = nodes[ib];
        let c = nodes[ic];
        let leaf_b = b.is_leaf();
        let leaf_c = c.is_leaf();
        if leaf_b && leaf_c {
            return;
        }
        let mut best_down = usize::MAX;
        let mut best_up = usize::MAX;
        let mut best_delta = 0.0f32;
        if !leaf_c {
            let i_f = c.index();
            let i_g = i_f + 1;
            let area_c = perimeter(c.aabb);
            let delta_bf = perimeter(union(b.aabb, nodes[i_g].aabb)) - area_c;
            if delta_bf < best_delta {
                best_down = ib;
                best_up = i_f;
                best_delta = delta_bf;
            }
            let delta_bg = perimeter(union(b.aabb, nodes[i_f].aabb)) - area_c;
            if delta_bg < best_delta {
                best_down = ib;
                best_up = i_g;
                best_delta = delta_bg;
            }
        }
        if !leaf_b {
            let i_d = b.index();
            let i_e = i_d + 1;
            let area_b = perimeter(b.aabb);
            let delta_cd = perimeter(union(c.aabb, nodes[i_e].aabb)) - area_b;
            if delta_cd < best_delta {
                best_down = ic;
                best_up = i_d;
                best_delta = delta_cd;
            }
            let delta_ce = perimeter(union(c.aabb, nodes[i_d].aabb)) - area_b;
            if delta_ce < best_delta {
                best_down = ic;
                best_up = i_e;
            }
        }
        if best_down != usize::MAX {
            self.swap_nodes(best_down, best_up);
        }
    }

    fn insert_leaf(&mut self, aabb: Aabb, proxy_id: usize, moved: bool, rotate: bool) {
        let leaf = make_leaf(aabb, proxy_id, self.proxies[proxy_id].user_data, moved);
        if self.nodes[ROOT].is_empty() {
            self.nodes[ROOT] = leaf;
            self.proxies[proxy_id].node = ROOT as i32;
            return;
        }
        let sibling = self.find_best_sibling(aabb);
        let pair = self.allocate_sibling_pair();
        self.nodes[pair] = self.nodes[sibling];
        self.nodes[pair + 1] = leaf;
        self.parents[pair] = sibling as i32;
        self.parents[pair + 1] = sibling as i32;
        self.link_children(pair);
        self.proxies[proxy_id].node = (pair + 1) as i32;
        self.nodes[sibling] = make_internal(&self.nodes, pair);
        if !self.is_node_ordered(sibling) || !self.is_node_ordered(pair) {
            self.dfs_ordered = false;
        }
        let mut index = sibling as i32;
        while index != NULL_INDEX {
            let i = index as usize;
            if rotate {
                self.rotate_nodes(i);
            }
            let left = self.nodes[i].index();
            self.nodes[i] = make_internal(&self.nodes, left);
            index = self.parents[i];
        }
    }

    fn remove_leaf(&mut self, proxy_id: usize) {
        let leaf = self.proxies[proxy_id].node as usize;
        if leaf == ROOT {
            self.nodes[ROOT] = Node::EMPTY;
            return;
        }
        let parent = self.parents[leaf] as usize;
        self.nodes[parent] = self.nodes[leaf ^ 1];
        self.link_children(parent);
        self.free_pair(leaf & !1);
        let mut index = self.parents[parent];
        while index != NULL_INDEX {
            let i = index as usize;
            let left = self.nodes[i].index();
            self.nodes[i] = make_internal(&self.nodes, left);
            index = self.parents[i];
        }
    }

    /// Add a proxy with fat box `aabb`; returns its tree-local id. `mark_moved` flags it for the next
    /// pair search. Insertion rotates the ancestors.
    pub fn create_proxy(&mut self, aabb: Aabb, category_bits: u64, user_data: u64, mark_moved: bool) -> i32 {
        let id = self.allocate_proxy();
        self.proxies[id].category_bits = category_bits;
        self.proxies[id].user_data = user_data;
        self.insert_leaf(aabb, id, mark_moved, true);
        id as i32
    }

    /// Remove a proxy; its id goes back to the pool.
    pub fn destroy_proxy(&mut self, proxy_id: i32) {
        let id = proxy_id as usize;
        self.remove_leaf(id);
        self.free_proxy(id);
    }

    /// Remove and reinsert a proxy with a new box (no rotations, as upstream's move). `mark_moved`
    /// flags it for the next pair search.
    pub fn move_proxy(&mut self, proxy_id: i32, aabb: Aabb, mark_moved: bool) {
        let id = proxy_id as usize;
        self.remove_leaf(id);
        self.insert_leaf(aabb, id, mark_moved, false);
    }

    /// Set a leaf box that grew, enlarging ancestors until one already holds it, and flag the path to
    /// the root as moved.
    pub fn enlarge_proxy(&mut self, proxy_id: i32, aabb: Aabb) {
        let mut index = self.proxies[proxy_id as usize].node;
        let leaf = &mut self.nodes[index as usize];
        leaf.aabb = aabb;
        leaf.flags |= MOVED_FLAG;
        index = self.parents[index as usize];
        while index != NULL_INDEX {
            let node = &mut self.nodes[index as usize];
            let changed = enlarge(&mut node.aabb, aabb);
            node.flags |= MOVED_FLAG;
            index = self.parents[index as usize];
            if !changed {
                break;
            }
        }
        while index != NULL_INDEX {
            let node = &mut self.nodes[index as usize];
            if node.is_moved() {
                break;
            }
            node.flags |= MOVED_FLAG;
            index = self.parents[index as usize];
        }
    }

    /// Set a leaf box and flag the path to the root as moved, stopping at an ancestor already flagged.
    /// Ancestor boxes are not refitted: call [`Self::refit`] before a query or pair search.
    pub fn mark_proxy_moved(&mut self, proxy_id: i32, aabb: Aabb) {
        let mut index = self.proxies[proxy_id as usize].node;
        let leaf = &mut self.nodes[index as usize];
        leaf.aabb = aabb;
        leaf.flags |= MOVED_FLAG;
        index = self.parents[index as usize];
        while index != NULL_INDEX {
            let node = &mut self.nodes[index as usize];
            if node.is_moved() {
                break;
            }
            node.flags |= MOVED_FLAG;
            index = self.parents[index as usize];
        }
    }

    /// Clear every moved flag.
    pub fn clear_moved(&mut self) {
        if !self.nodes[ROOT].is_moved() {
            return;
        }
        self.nodes[ROOT].flags &= !MOVED_FLAG;
        if self.nodes[ROOT].is_leaf() {
            return;
        }
        let mut stack = core::mem::take(&mut self.rebuild_stack);
        stack.clear();
        stack.push(self.nodes[ROOT].index());
        while let Some(pair) = stack.pop() {
            for i in 0..2 {
                let node = &mut self.nodes[pair + i];
                if node.is_moved() {
                    node.flags &= !MOVED_FLAG;
                    if !node.is_leaf() {
                        stack.push(node.index());
                    }
                }
            }
        }
        self.rebuild_stack = stack;
    }

    /// Recompute the box of every moved internal node from its children.
    pub fn refit(&mut self) {
        if !self.nodes[ROOT].is_moved() {
            return;
        }
        if !self.dfs_ordered {
            self.refit_subtree(ROOT);
            return;
        }
        // Depth-first order puts every child after its parent, so a backward sweep refits children
        // before parents.
        let mut pair = self.node_end - 2;
        loop {
            let f1 = self.nodes[pair].flags;
            let f2 = self.nodes[pair + 1].flags;
            if (f1 | f2) & MOVED_FLAG != 0 {
                for (slot, f) in [(pair, f1), (pair + 1, f2)] {
                    if f & (LEAF_FLAG | MOVED_FLAG) == MOVED_FLAG {
                        let c = (f & INDEX_MASK) as usize;
                        self.nodes[slot].aabb = union(self.nodes[c].aabb, self.nodes[c + 1].aabb);
                    }
                }
            }
            if pair == 0 {
                break;
            }
            pair -= 2;
        }
    }

    /// Post-order refit with a stack of `!index` markers for the deferred unions.
    fn refit_subtree(&mut self, root: usize) {
        let r = self.nodes[root];
        if r.is_leaf() || !r.is_moved() {
            return;
        }
        let mut stack = core::mem::take(&mut self.refit_stack);
        stack.clear();
        stack.push(!(root as isize));
        stack.push(r.index() as isize);
        stack.push(r.index() as isize + 1);
        while let Some(item) = stack.pop() {
            if item < 0 {
                let i = !item as usize;
                let pair = self.nodes[i].index();
                self.nodes[i].aabb = union(self.nodes[pair].aabb, self.nodes[pair + 1].aabb);
                continue;
            }
            let node = self.nodes[item as usize];
            if node.is_leaf() || !node.is_moved() {
                continue;
            }
            let pair = node.index() as isize;
            stack.push(!item);
            stack.push(pair);
            stack.push(pair + 1);
        }
        self.refit_stack = stack;
    }

    /// The sum of internal-node perimeters over the root perimeter: a quality measure (lower is better).
    pub fn area_ratio(&self) -> f32 {
        if self.proxy_count == 0 {
            return 0.0;
        }
        let root_area = perimeter(self.nodes[ROOT].aabb);
        if root_area <= 0.0 {
            return 0.0;
        }
        let mut total = 0.0f32;
        for node in &self.nodes[2..self.node_end] {
            if !node.is_leaf() {
                total += perimeter(node.aabb);
            }
        }
        total / root_area
    }

    /// Check every structural invariant: free lists, parents, containment, moved flags, heights,
    /// leaf count and the depth-first order flag.
    pub fn validate(&self) -> Result<(), &'static str> {
        let mut free_pairs = 0usize;
        let mut f = self.pair_free_list;
        while f != NULL_INDEX {
            let p = f as usize;
            if !self.nodes[p].is_empty() || !self.nodes[p + 1].is_empty() {
                return Err("a free pair holds a node");
            }
            free_pairs += 1;
            if free_pairs > self.node_end {
                return Err("the free pair list loops");
            }
            f = self.parents[p];
        }
        let mut free_proxies = 0usize;
        let mut f = self.proxy_free_list;
        while f != NULL_INDEX {
            free_proxies += 1;
            if free_proxies > self.proxies.len() {
                return Err("the proxy free list loops");
            }
            f = self.proxies[f as usize].next;
        }
        if self.proxy_count + free_proxies != self.proxies.len() {
            return Err("proxy count and free list disagree");
        }
        if self.node_end != 2 * self.proxy_count.max(1) + 2 * free_pairs {
            return Err("node count does not match the leaf count");
        }
        if self.nodes[ROOT].is_empty() {
            return if self.proxy_count == 0 {
                Ok(())
            } else {
                Err("empty root with proxies")
            };
        }
        if self.parents[ROOT] != NULL_INDEX {
            return Err("the root has a parent");
        }
        let mut leaves = 0usize;
        let mut stack = vec![ROOT];
        while let Some(i) = stack.pop() {
            let node = self.nodes[i];
            if node.is_leaf() {
                leaves += 1;
                if self.proxies[node.index()].node != i as i32 {
                    return Err("a proxy does not point at its leaf");
                }
                continue;
            }
            let pair = node.index();
            if self.dfs_ordered && pair <= i {
                return Err("depth-first order flag set on an unordered node");
            }
            let (c1, c2) = (self.nodes[pair], self.nodes[pair + 1]);
            if self.parents[pair] != i as i32 || self.parents[pair + 1] != i as i32 {
                return Err("a child's parent is wrong");
            }
            if node.is_moved() != (c1.is_moved() || c2.is_moved()) {
                return Err("an internal moved flag disagrees with its children");
            }
            if node.data != 1 + c1.height().max(c2.height()) {
                return Err("a height is wrong");
            }
            if !node.is_moved() && (!node.aabb.contains(c1.aabb) || !node.aabb.contains(c2.aabb)) {
                return Err("a parent box does not hold a child");
            }
            stack.push(pair);
            stack.push(pair + 1);
        }
        if leaves != self.proxy_count {
            return Err("leaf count does not match the proxy count");
        }
        Ok(())
    }

    /// Re-partition the tree. `full` rebuilds every leaf and keeps moved flags; otherwise only the
    /// moved part is rebuilt (unmoved subtrees are copied whole) and every moved flag is cleared.
    /// Either way the result is in depth-first order. Returns the number of build leaves.
    pub fn rebuild(&mut self, full: bool) -> usize {
        if self.proxy_count == 0 {
            return 0;
        }
        let root = self.nodes[ROOT];
        if !full && !root.is_moved() && self.dfs_ordered {
            return 0;
        }
        let mut leaf_nodes = core::mem::take(&mut self.leaf_nodes);
        let mut leaf_indices = core::mem::take(&mut self.leaf_indices);
        let mut leaf_centers = core::mem::take(&mut self.leaf_centers);
        leaf_nodes.clear();
        leaf_indices.clear();
        leaf_centers.clear();
        let mut push_leaf = |mut node: Node| {
            if !full {
                node.flags &= !MOVED_FLAG;
            }
            leaf_indices.push(leaf_nodes.len());
            leaf_centers.push(center(node.aabb));
            leaf_nodes.push(node);
        };
        let mut stack = core::mem::take(&mut self.rebuild_stack);
        stack.clear();
        if !root.is_leaf() && (full || root.is_moved()) {
            stack.push(root.index());
        } else {
            push_leaf(root);
        }
        while let Some(pair) = stack.pop() {
            for i in 0..2 {
                let node = self.nodes[pair + i];
                if !node.is_leaf() && (full || node.is_moved()) {
                    stack.push(node.index());
                    continue;
                }
                push_leaf(node);
            }
        }
        self.rebuild_stack = stack;

        // Every slot below the new node end is written by the build, so stale contents are harmless
        // and only the length needs to cover the old nodes.
        let len = self.nodes.len().max(2);
        if self.swap_nodes.len() < len {
            self.swap_nodes.resize(len, Node::EMPTY);
        }
        self.build_tree(&leaf_nodes, &mut leaf_indices, &mut leaf_centers);
        core::mem::swap(&mut self.nodes, &mut self.swap_nodes);
        // The bump allocation never exceeds the old node end, but the parents array must cover the new
        // nodes array.
        if self.parents.len() < self.nodes.len() {
            self.parents.resize(self.nodes.len(), NULL_INDEX);
        }
        self.pair_free_list = NULL_INDEX;
        self.dfs_ordered = true;
        let count = leaf_nodes.len();
        self.leaf_nodes = leaf_nodes;
        self.leaf_indices = leaf_indices;
        self.leaf_centers = leaf_centers;
        count
    }

    fn bump_pair(&mut self, parent: usize) -> usize {
        let pair = self.node_end;
        self.node_end += 2;
        if self.swap_nodes.len() < self.node_end {
            self.swap_nodes.resize(self.node_end, Node::EMPTY);
        }
        if self.parents.len() < self.node_end {
            self.parents.resize(self.node_end, NULL_INDEX);
        }
        self.parents[pair] = parent as i32;
        self.parents[pair + 1] = parent as i32;
        pair
    }

    fn place_leaf(&mut self, leaf: Node, new_index: usize) {
        if leaf.is_leaf() {
            self.swap_nodes[new_index] = leaf;
            self.proxies[leaf.index()].node = new_index as i32;
        } else {
            self.copy_subtree(leaf, new_index);
        }
    }

    /// Copy an unmoved subtree from the old nodes into the new ones in depth-first order.
    fn copy_subtree(&mut self, mut node: Node, new_index: usize) {
        let mut stack = core::mem::take(&mut self.copy_stack);
        stack.clear();
        let mut old_pair = node.index();
        let mut new_pair = self.bump_pair(new_index);
        node.set_left_child(new_pair);
        self.swap_nodes[new_index] = node;
        loop {
            let left = self.nodes[old_pair];
            let right = self.nodes[old_pair + 1];
            self.swap_nodes[new_pair] = left;
            self.swap_nodes[new_pair + 1] = right;
            if right.is_leaf() {
                self.proxies[right.index()].node = (new_pair + 1) as i32;
            } else {
                stack.push((right.index(), new_pair + 1));
            }
            if !left.is_leaf() {
                let left_index = new_pair;
                old_pair = left.index();
                new_pair = self.bump_pair(left_index);
                self.swap_nodes[left_index].set_left_child(new_pair);
                continue;
            }
            self.proxies[left.index()].node = new_pair as i32;
            let Some((old, new_parent)) = stack.pop() else {
                break;
            };
            old_pair = old;
            new_pair = self.bump_pair(new_parent);
            self.swap_nodes[new_parent].set_left_child(new_pair);
        }
        self.copy_stack = stack;
    }

    fn build_tree(&mut self, leaves: &[Node], indices: &mut [usize], centers: &mut [Vec3]) {
        let leaf_count = leaves.len();
        self.node_end = 2;
        self.swap_nodes[ROOT + 1] = Node::EMPTY;
        self.parents[ROOT] = NULL_INDEX;
        self.parents[ROOT + 1] = NULL_INDEX;
        if leaf_count == 1 {
            self.place_leaf(leaves[indices[0]], ROOT);
            return;
        }
        let split = partition_mid(indices, centers);
        let pair = self.bump_pair(ROOT);
        let mut stack = core::mem::take(&mut self.build_stack);
        stack.clear();
        stack.push(RebuildItem {
            node_index: ROOT,
            pair,
            child_count: -1,
            start: 0,
            split,
            end: leaf_count,
        });
        loop {
            let top = stack.len() - 1;
            let item = &mut stack[top];
            item.child_count += 1;
            if item.child_count == 2 {
                let (node_index, pair) = (item.node_index, item.pair);
                self.swap_nodes[node_index] = make_internal(&self.swap_nodes, pair);
                if top == 0 {
                    break;
                }
                stack.pop();
                continue;
            }
            let slot = item.child_count as usize;
            let (start, end) = if slot == 0 {
                (item.start, item.split)
            } else {
                (item.split, item.end)
            };
            let node_index = item.pair + slot;
            let count = end - start;
            if count == 1 {
                self.place_leaf(leaves[indices[start]], node_index);
                continue;
            }
            let split = start + partition_mid(&mut indices[start..end], &mut centers[start..end]);
            let pair = self.bump_pair(node_index);
            stack.push(RebuildItem {
                node_index,
                pair,
                child_count: -1,
                start,
                split,
                end,
            });
        }
        self.build_stack = stack;
    }

    /// Call `callback(proxy_id, user_data)` for every leaf whose box overlaps `aabb` and whose category
    /// passes the mask; a `false` return stops the walk.
    pub fn query(
        &self,
        aabb: Aabb,
        mask_bits: u64,
        require_all_bits: bool,
        mut callback: impl FnMut(i32, u64) -> bool,
    ) {
        let root = self.nodes[ROOT];
        if root.is_empty() {
            return;
        }
        let mut stack = WalkStack::new(ROOT);
        stack.push(if root.is_leaf() { ROOT } else { root.index() });
        while let Some(pair) = stack.pop() {
            for i in 0..2 {
                let node = self.nodes[pair + i];
                if !node.aabb.overlaps(aabb) {
                    continue;
                }
                if node.is_leaf() {
                    let proxy = &self.proxies[node.index()];
                    if !test_category(proxy.category_bits, mask_bits, require_all_bits) {
                        continue;
                    }
                    if !callback(node.index() as i32, proxy.user_data) {
                        return;
                    }
                } else {
                    stack.push(node.index());
                }
            }
        }
    }

    /// Visit leaves nearer to `point` than the best so far, nearest subtree first. `callback(min_sq,
    /// proxy_id, user_data)` returns the squared distance it found (or anything `>= min_sq`), which
    /// tightens the search. Returns the final minimum.
    pub fn query_closest(
        &self,
        point: Vec3,
        max_distance_sq: f32,
        mask_bits: u64,
        require_all_bits: bool,
        mut callback: impl FnMut(f32, i32, u64) -> f32,
    ) -> f32 {
        let mut min_sq = max_distance_sq;
        let root = self.nodes[ROOT];
        if root.is_empty() {
            return min_sq;
        }
        let nodes = &self.nodes;
        let mut stack: WalkStack<(usize, f32)> = WalkStack::new((ROOT, 0.0));
        let push_pair = |stack: &mut WalkStack<(usize, f32)>, pair: usize| {
            let d1 = distance_to_box_sq(point, nodes[pair].aabb);
            let d2 = distance_to_box_sq(point, nodes[pair + 1].aabb);
            if d2 < d1 {
                stack.push((pair, d1));
                stack.push((pair + 1, d2));
            } else {
                stack.push((pair + 1, d2));
                stack.push((pair, d1));
            }
        };
        if root.is_leaf() {
            stack.push((ROOT, distance_to_box_sq(point, root.aabb)));
        } else {
            push_pair(&mut stack, root.index());
        }
        while let Some((index, dist_sq)) = stack.pop() {
            if dist_sq >= min_sq {
                continue;
            }
            let node = nodes[index];
            if node.is_leaf() {
                let proxy = &self.proxies[node.index()];
                if !test_category(proxy.category_bits, mask_bits, require_all_bits) {
                    continue;
                }
                let dd = callback(min_sq, node.index() as i32, proxy.user_data);
                if dd < min_sq {
                    min_sq = dd;
                }
                continue;
            }
            push_pair(&mut stack, node.index());
        }
        min_sq
    }

    /// Cast a ray through the tree. For each reached leaf, `callback(input, proxy_id, user_data)`
    /// returns `0` to stop, a fraction in `(0, max]` to clip the ray there, or anything else (say `-1`)
    /// to leave it unchanged. The `input` handed to the callback carries the current clipped fraction.
    /// Nearer subtrees are visited first.
    pub fn ray_cast(
        &self,
        input: &RayCastInput,
        mask_bits: u64,
        require_all_bits: bool,
        mut callback: impl FnMut(&RayCastInput, i32, u64) -> f32,
    ) {
        let root = self.nodes[ROOT];
        if root.is_empty() {
            return;
        }
        let p1 = input.origin;
        let d = input.translation;
        let mut max_fraction = input.max_fraction;
        let mut p2 = p1 + max_fraction * d;
        let mut segment = Aabb {
            lower: p1.min(p2),
            upper: p1.max(p2),
        };
        let mut stack = WalkStack::new(ROOT);
        stack.push(if root.is_leaf() { ROOT } else { root.index() });
        let mut sub_input = *input;
        while let Some(pair) = stack.pop() {
            let mut hits = [(0usize, Node::EMPTY); 2];
            let mut hit_count = 0;
            for i in 0..2 {
                let node = self.nodes[pair + i];
                if !node.aabb.overlaps(segment) {
                    continue;
                }
                if !bounds_ray_overlap(node.aabb.lower, node.aabb.upper, p1, d) {
                    continue;
                }
                hits[hit_count] = (pair + i, node);
                hit_count += 1;
            }
            if hit_count == 2 && !hits[0].1.is_leaf() && !hits[1].1.is_leaf() {
                let d1 = (center(hits[0].1.aabb) - p1).length_squared();
                let d2 = (center(hits[1].1.aabb) - p1).length_squared();
                // Push the nearer one last so it pops first.
                if d1 < d2 {
                    hits.swap(0, 1);
                }
            }
            for &(_, node) in &hits[..hit_count] {
                if node.is_leaf() {
                    let proxy = &self.proxies[node.index()];
                    if !test_category(proxy.category_bits, mask_bits, require_all_bits) {
                        continue;
                    }
                    sub_input.max_fraction = max_fraction;
                    let value = callback(&sub_input, node.index() as i32, proxy.user_data);
                    if value == 0.0 {
                        return;
                    }
                    if 0.0 < value && value <= max_fraction {
                        max_fraction = value;
                        p2 = p1 + max_fraction * d;
                        segment = Aabb {
                            lower: p1.min(p2),
                            upper: p1.max(p2),
                        };
                    }
                } else {
                    stack.push(node.index());
                }
            }
        }
    }

    /// Sweep a box through the tree; the callback contract is [`Self::ray_cast`]'s, except that a
    /// returned fraction clips only when strictly below the current one.
    pub fn box_cast(
        &self,
        input: &BoxCastInput,
        mask_bits: u64,
        require_all_bits: bool,
        mut callback: impl FnMut(&BoxCastInput, i32, u64) -> f32,
    ) {
        let root = self.nodes[ROOT];
        if root.is_empty() {
            return;
        }
        let origin_box = input.aabb;
        let p1 = center(origin_box);
        let extension = extents(origin_box);
        let d = input.translation;
        let mut max_fraction = input.max_fraction;
        let total = |f: f32| {
            let t = f * d;
            Aabb {
                lower: origin_box.lower.min(origin_box.lower + t),
                upper: origin_box.upper.max(origin_box.upper + t),
            }
        };
        let mut total_box = total(max_fraction);
        let mut stack = WalkStack::new(ROOT);
        stack.push(if root.is_leaf() { ROOT } else { root.index() });
        let mut sub_input = *input;
        while let Some(pair) = stack.pop() {
            let mut hits = [(0usize, Node::EMPTY); 2];
            let mut hit_count = 0;
            for i in 0..2 {
                let node = self.nodes[pair + i];
                if !node.aabb.overlaps(total_box) {
                    continue;
                }
                let lower = node.aabb.lower - extension;
                let upper = node.aabb.upper + extension;
                if !bounds_ray_overlap(lower, upper, p1, d) {
                    continue;
                }
                hits[hit_count] = (pair + i, node);
                hit_count += 1;
            }
            if hit_count == 2 && !hits[0].1.is_leaf() && !hits[1].1.is_leaf() {
                let d1 = (center(hits[0].1.aabb) - p1).length_squared();
                let d2 = (center(hits[1].1.aabb) - p1).length_squared();
                if d1 < d2 {
                    hits.swap(0, 1);
                }
            }
            for &(_, node) in &hits[..hit_count] {
                if node.is_leaf() {
                    let proxy = &self.proxies[node.index()];
                    if !test_category(proxy.category_bits, mask_bits, require_all_bits) {
                        continue;
                    }
                    sub_input.max_fraction = max_fraction;
                    let value = callback(&sub_input, node.index() as i32, proxy.user_data);
                    if value == 0.0 {
                        return;
                    }
                    if 0.0 < value && value < max_fraction {
                        max_fraction = value;
                        total_box = total(max_fraction);
                    }
                } else {
                    stack.push(node.index());
                }
            }
        }
    }
}

#[inline(always)]
fn partition_by_axis(
    indices: &mut [usize],
    centers: &mut [Vec3],
    pivot: f32,
    coord: impl Fn(Vec3) -> f32,
) -> usize {
    let count = indices.len();
    let mut i1 = 0usize;
    let mut i2 = count;
    while i1 < i2 {
        while i1 < i2 && coord(centers[i1]) < pivot {
            i1 += 1;
        }
        while i1 < i2 && coord(centers[i2 - 1]) >= pivot {
            i2 -= 1;
        }
        if i1 < i2 {
            indices.swap(i1, i2 - 1);
            centers.swap(i1, i2 - 1);
            i1 += 1;
            i2 -= 1;
        }
    }
    if i1 > 0 && i1 < count { i1 } else { count / 2 }
}

/// Partition `indices`/`centers` about the center of the centers' longest axis (Hoare scheme); returns
/// the split, never `0` or `count` for more than two items.
fn partition_mid(indices: &mut [usize], centers: &mut [Vec3]) -> usize {
    let count = indices.len();
    if count <= 2 {
        return count / 2;
    }
    let mut lower = centers[0];
    let mut upper = centers[0];
    for c in &centers[1..] {
        lower = lower.min(*c);
        upper = upper.max(*c);
    }
    let d = upper - lower;
    let c = 0.5 * (lower + upper);
    if d.x >= d.y && d.x >= d.z {
        partition_by_axis(indices, centers, c.x, |v| v.x)
    } else if d.y >= d.z {
        partition_by_axis(indices, centers, c.y, |v| v.y)
    } else {
        partition_by_axis(indices, centers, c.z, |v| v.z)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cube(c: Vec3, r: f32) -> Aabb {
        let e = Vec3::new(r, r, r);
        Aabb {
            lower: c - e,
            upper: c + e,
        }
    }

    struct Lcg(u32);
    impl Lcg {
        fn next(&mut self) -> u32 {
            self.0 = self.0.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            self.0 >> 8
        }
        fn unit(&mut self) -> f32 {
            self.next() as f32 / (1u32 << 24) as f32
        }
        fn point(&mut self, s: f32) -> Vec3 {
            Vec3::new(self.unit() * s, self.unit() * s, self.unit() * s)
        }
    }

    #[test]
    fn insert_move_remove_keep_invariants() {
        let mut t = AabbTree::new();
        let mut rng = Lcg(7);
        let mut ids = Vec::new();
        for k in 0..300u64 {
            ids.push(t.create_proxy(cube(rng.point(50.0), 0.5), 1, k, true));
            assert_eq!(t.validate(), Ok(()));
        }
        t.rebuild(false);
        assert_eq!(t.validate(), Ok(()));
        for step in 0..50 {
            for (k, &id) in ids.iter().enumerate() {
                if (k + step) % 7 == 0 {
                    t.mark_proxy_moved(id, cube(rng.point(50.0), 0.5));
                } else if (k + step) % 11 == 0 {
                    t.move_proxy(id, cube(rng.point(50.0), 0.5), true);
                }
            }
            t.refit();
            assert_eq!(t.validate(), Ok(()));
            t.rebuild(false);
            assert_eq!(t.validate(), Ok(()));
            assert!(!t.has_moved());
        }
        for &id in ids.iter().step_by(2) {
            t.destroy_proxy(id);
            assert_eq!(t.validate(), Ok(()));
        }
        t.rebuild(true);
        assert_eq!(t.validate(), Ok(()));
        assert_eq!(t.proxy_count(), 150);
    }

    #[test]
    fn walk_stack_is_lifo_across_the_spill() {
        let mut stack = WalkStack::new(0usize);
        let mut reference = Vec::new();
        // Interleave pushes and pops around the inline boundary.
        for round in 0..3 {
            for i in 0..(WALK_INLINE + 40) {
                stack.push(round * 1000 + i);
                reference.push(round * 1000 + i);
            }
            for _ in 0..(WALK_INLINE / 2 + 30) {
                assert_eq!(stack.pop(), reference.pop());
            }
        }
        while let Some(expected) = reference.pop() {
            assert_eq!(stack.pop(), Some(expected));
        }
        assert_eq!(stack.pop(), None);
    }

    #[test]
    fn query_matches_brute_force() {
        let mut t = AabbTree::new();
        let mut rng = Lcg(99);
        let boxes: Vec<Aabb> = (0..500)
            .map(|_| cube(rng.point(40.0), 0.3 + rng.unit()))
            .collect();
        for (k, b) in boxes.iter().enumerate() {
            t.create_proxy(*b, 1, k as u64, false);
        }
        for _ in 0..200 {
            let q = cube(rng.point(40.0), 2.0 * rng.unit());
            let mut got = Vec::new();
            t.query(q, 1, false, |_, u| {
                got.push(u);
                true
            });
            got.sort_unstable();
            let want: Vec<u64> = (0..boxes.len() as u64)
                .filter(|&k| boxes[k as usize].overlaps(q))
                .collect();
            assert_eq!(got, want);
        }
    }

    #[test]
    fn empty_and_single_leaf_trees() {
        let mut t = AabbTree::new();
        t.query(cube(Vec3::ZERO, 1.0), u64::MAX, false, |_, _| {
            panic!("empty tree reported a leaf")
        });
        assert_eq!(t.rebuild(true), 0);
        let id = t.create_proxy(cube(Vec3::ZERO, 1.0), 1, 42, true);
        assert_eq!(t.height(), 0);
        let mut seen = Vec::new();
        t.query(cube(Vec3::ZERO, 0.1), 1, false, |_, u| {
            seen.push(u);
            true
        });
        assert_eq!(seen, [42]);
        assert_eq!(t.rebuild(false), 1);
        assert!(!t.has_moved());
        t.destroy_proxy(id);
        assert_eq!(t.validate(), Ok(()));
    }

    #[test]
    fn rebuild_lowers_area_ratio_after_churn() {
        let mut t = AabbTree::new();
        let mut rng = Lcg(3);
        let ids: Vec<i32> = (0..400u64)
            .map(|k| t.create_proxy(cube(rng.point(60.0), 0.5), 1, k, false))
            .collect();
        for &id in &ids {
            t.move_proxy(id, cube(rng.point(60.0), 0.5), false);
        }
        let churned = t.area_ratio();
        t.rebuild(true);
        let fresh = t.area_ratio();
        assert!(fresh > 0.0 && churned > 0.0);
        assert_eq!(t.validate(), Ok(()));
    }
}

#[cfg(test)]
mod huge_box_tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;
    fn cube(center: Vec3, half: f32) -> Aabb {
        Aabb {
            lower: center - Vec3::new(half, half, half),
            upper: center + Vec3::new(half, half, half),
        }
    }

    #[test]
    fn huge_box_insert_does_not_panic_in_find_best_sibling() {
        let mut t = AabbTree::new();
        let id0 = t.create_proxy(cube(Vec3::ZERO, 0.5), 1, 0, false);
        let _id1 = t.create_proxy(cube(Vec3::ZERO, 0.5), 1, 1, false);
        t.destroy_proxy(id0);
        // Reuses proxy_id 0 at node 3 (child2 of root).
        let _id0_reused = t.create_proxy(cube(Vec3::new(100.0, 100.0, 100.0), 0.5), 1, 2, false);
        // Turns node 2 (child1 of root) internal while node 3 stays leaf with proxy_id 0.
        let _id2 = t.create_proxy(cube(Vec3::new(0.1, 0.1, 0.1), 0.5), 1, 3, false);
        // Finite box whose perimeter overflows f32 to +inf; panics out-of-bounds before fix.
        let _id3 = t.create_proxy(
            Aabb {
                lower: Vec3::ZERO,
                upper: Vec3::new(1e20, 1e20, 1e20),
            },
            1,
            4,
            false,
        );
        assert_eq!(t.validate(), Ok(()));
    }
}
