// SPDX-License-Identifier: MPL-2.0
//! CPU linear BVH (Karras, HPG 2012) and the brute-force pair list it is checked against.
//!
//! Internal node `i` covers a contiguous run of Morton-sorted leaves. The run's direction is
//! `+1` when `delta(i, i+1) >= delta(i, i-1)`, otherwise `-1`. The other end is an exponential
//! search followed by a binary search. The split is the highest bit where the two ends differ.
//! Equal Morton codes use `32 + leading_zeros(i xor j)` so the order falls back to the sorted
//! index. The compute shader uses the same steps.

use crate::aabb::Aabb;
use crate::morton::morton_code;
use crate::scene::{DebrisBody, bounds_of, center_bounds, integrate_centers};

/// Leaf children are stored with this bit set. The low bits are the sorted-leaf slot.
pub(crate) const LEAF_BIT: i32 = 0x4000_0000;

/// Largest leaf count that fits under [`LEAF_BIT`].
const MAX_LEAVES: usize = 0x3fff_ffff;

/// The body list cannot be built, or the tree walk left its arrays.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PairError {
    /// `bodies.len()` does not fit in a 30-bit leaf index.
    TooManyBodies,
    /// A child or parent index was outside the node arrays.
    BrokenTree,
}

impl std::fmt::Display for PairError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TooManyBodies => f.write_str("body count does not fit a 30-bit LBVH leaf index"),
            Self::BrokenTree => f.write_str("LBVH index fell outside the node arrays"),
        }
    }
}

impl std::error::Error for PairError {}

#[derive(Clone, Copy)]
struct Node {
    left: i32,
    right: i32,
    parent: i32,
}

struct Built {
    pairs: Vec<(u32, u32)>,
    /// Nodes on the longest root-to-leaf path, including both ends. `0` when there is no tree.
    depth: u32,
}

/// Overlapping pairs after one integration step, as `(lo, hi)` body indices, sorted.
///
/// `dt` is applied with [`integrate_centers`] before the bounds and the Morton codes. The codes
/// use the integrated center, not the box midpoint. `n < 2` returns an empty list.
///
/// # Errors
///
/// [`PairError::TooManyBodies`] when the list does not fit a 30-bit leaf.
/// [`PairError::BrokenTree`] when a child index leaves the node arrays.
pub fn overlapping_pairs(bodies: &[DebrisBody], dt: f32) -> Result<Vec<(u32, u32)>, PairError> {
    Ok(build(bodies, dt)?.pairs)
}

/// Nodes on the longest root-to-leaf path after one step, including the root and the leaf.
///
/// `0` when there are fewer than two bodies. A two-leaf tree returns `2`.
///
/// # Errors
///
/// See [`overlapping_pairs`].
pub fn tree_depth(bodies: &[DebrisBody], dt: f32) -> Result<u32, PairError> {
    Ok(build(bodies, dt)?.depth)
}

/// Every overlapping pair of `aabbs`, brute force, as `(lo, hi)` sorted by construction.
#[must_use]
pub fn brute_pairs(aabbs: &[Aabb]) -> Vec<(u32, u32)> {
    let mut pairs = Vec::new();
    for (i, left) in aabbs.iter().enumerate() {
        for (j, right) in aabbs.iter().enumerate().skip(i + 1) {
            if left.overlaps(*right) {
                pairs.push((i as u32, j as u32));
            }
        }
    }
    pairs
}

fn build(bodies: &[DebrisBody], dt: f32) -> Result<Built, PairError> {
    if bodies.len() > MAX_LEAVES {
        return Err(PairError::TooManyBodies);
    }
    let mut moved = bodies.to_vec();
    integrate_centers(&mut moved, dt);
    let aabbs: Vec<Aabb> = moved.iter().map(bounds_of).collect();
    let n = aabbs.len();
    if n < 2 {
        return Ok(Built {
            pairs: Vec::new(),
            depth: 0,
        });
    }
    let (lo, hi) = center_bounds(&moved);
    let mut order: Vec<(u32, u32)> = moved
        .iter()
        .enumerate()
        .map(|(index, body)| (morton_code(body.center, lo, hi), index as u32))
        .collect();
    order.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));
    let codes: Vec<u32> = order.iter().map(|pair| pair.0).collect();
    let (nodes, leaf_parent, root) = build_tree(&codes)?;
    let internal = refit(&order, &nodes, &leaf_parent, &aabbs)?;
    let depth = path_nodes(root, &nodes)?;
    let pairs = traverse(&order, &nodes, &aabbs, &internal, root)?;
    Ok(Built { pairs, depth })
}

/// Common-prefix length. Out of range is `-1`. Equal codes add 32 and the index prefix.
fn delta(codes: &[u32], i: i64, j: i64) -> i32 {
    if j < 0 || j >= codes.len() as i64 {
        return -1;
    }
    let a = codes[i as usize];
    let b = codes[j as usize];
    if a == b {
        let mixed = (i as u32) ^ (j as u32);
        32 + mixed.leading_zeros() as i32
    } else {
        (a ^ b).leading_zeros() as i32
    }
}

/// `(other end, length in leaves minus one, direction)`.
fn range_end(codes: &[u32], i: i64) -> (i64, i64, i64) {
    let d = if delta(codes, i, i + 1) >= delta(codes, i, i - 1) {
        1
    } else {
        -1
    };
    let delta_min = delta(codes, i, i - d);
    let mut l_max = 2i64;
    let mut guard = 0;
    while delta(codes, i, i + l_max * d) > delta_min {
        if l_max > codes.len() as i64 {
            break;
        }
        l_max = l_max.saturating_mul(2);
        guard += 1;
        if guard > 32 {
            break;
        }
    }
    let mut len = 0i64;
    let mut step = l_max / 2;
    while step >= 1 {
        if delta(codes, i, i + (len + step) * d) > delta_min {
            len += step;
        }
        step /= 2;
    }
    (i + len * d, len, d)
}

fn split_gamma(codes: &[u32], i: i64, j: i64, len: i64, d: i64) -> i64 {
    let delta_node = delta(codes, i, j);
    let mut s = 0i64;
    let mut t = len;
    loop {
        t = (t + 1) >> 1;
        if delta(codes, i, i + (s + t) * d) > delta_node {
            s += t;
        }
        if t <= 1 {
            break;
        }
    }
    i + s * d + d.min(0)
}

fn encode_child(gamma: i64, leaf: bool) -> i32 {
    if leaf {
        LEAF_BIT | (gamma as i32)
    } else {
        gamma as i32
    }
}

fn link_parent(enc: i32, parent: i32, nodes: &mut [Node], leaf_parent: &mut [i32]) -> Result<(), PairError> {
    if enc & LEAF_BIT != 0 {
        let slot = (enc & 0x3fff_ffff) as usize;
        let Some(cell) = leaf_parent.get_mut(slot) else {
            return Err(PairError::BrokenTree);
        };
        *cell = parent;
        return Ok(());
    }
    let Some(node) = nodes.get_mut(enc as usize) else {
        return Err(PairError::BrokenTree);
    };
    node.parent = parent;
    Ok(())
}

fn build_tree(codes: &[u32]) -> Result<(Vec<Node>, Vec<i32>, i32), PairError> {
    let n = codes.len();
    let n_internal = n - 1;
    let mut nodes = vec![
        Node {
            left: -1,
            right: -1,
            parent: -1
        };
        n_internal
    ];
    let mut leaf_parent = vec![-1i32; n];
    for i in 0..n_internal {
        let (j, len, d) = range_end(codes, i as i64);
        let gamma = split_gamma(codes, i as i64, j, len, d);
        let lo = (i as i64).min(j);
        let hi = (i as i64).max(j);
        let left = encode_child(gamma, gamma == lo);
        let right = encode_child(gamma + 1, gamma + 1 == hi);
        {
            let Some(node) = nodes.get_mut(i) else {
                return Err(PairError::BrokenTree);
            };
            node.left = left;
            node.right = right;
        }
        let parent = i as i32;
        link_parent(left, parent, &mut nodes, &mut leaf_parent)?;
        link_parent(right, parent, &mut nodes, &mut leaf_parent)?;
    }
    let mut root = None;
    for (index, node) in nodes.iter().enumerate() {
        if node.parent < 0 {
            if root.is_some() {
                return Err(PairError::BrokenTree);
            }
            root = Some(index as i32);
        }
    }
    let Some(root) = root else {
        return Err(PairError::BrokenTree);
    };
    Ok((nodes, leaf_parent, root))
}

fn child_aabb(
    enc: i32,
    order: &[(u32, u32)],
    body_aabbs: &[Aabb],
    internal: &[Aabb],
) -> Result<Aabb, PairError> {
    if enc & LEAF_BIT != 0 {
        let slot = (enc & 0x3fff_ffff) as usize;
        let Some((_, body)) = order.get(slot) else {
            return Err(PairError::BrokenTree);
        };
        return body_aabbs
            .get(*body as usize)
            .copied()
            .ok_or(PairError::BrokenTree);
    }
    internal.get(enc as usize).copied().ok_or(PairError::BrokenTree)
}

/// Second arriver unions the children and walks up. One thread, same arrival rule as `atomicAdd`.
fn refit(
    order: &[(u32, u32)],
    nodes: &[Node],
    leaf_parent: &[i32],
    body_aabbs: &[Aabb],
) -> Result<Vec<Aabb>, PairError> {
    let n_internal = nodes.len();
    let mut internal = vec![
        Aabb {
            min: [0.0; 3],
            max: [0.0; 3],
        };
        n_internal
    ];
    let mut visits = vec![0u32; n_internal];
    for &parent0 in leaf_parent {
        let mut node = parent0;
        let mut guard = 0u32;
        loop {
            if node < 0 {
                break;
            }
            let idx = node as usize;
            let Some(visits_at) = visits.get_mut(idx) else {
                return Err(PairError::BrokenTree);
            };
            let prev = *visits_at;
            *visits_at = prev + 1;
            if prev == 0 {
                break;
            }
            let Some(item) = nodes.get(idx) else {
                return Err(PairError::BrokenTree);
            };
            let left = child_aabb(item.left, order, body_aabbs, &internal)?;
            let right = child_aabb(item.right, order, body_aabbs, &internal)?;
            internal[idx] = left.union(right);
            node = item.parent;
            guard += 1;
            if guard > n_internal as u32 + 2 {
                return Err(PairError::BrokenTree);
            }
        }
    }
    Ok(internal)
}

fn path_nodes(root: i32, nodes: &[Node]) -> Result<u32, PairError> {
    let mut best = 0u32;
    let mut stack = vec![(root, 1u32)];
    let mut guard = 0usize;
    while let Some((enc, depth)) = stack.pop() {
        best = best.max(depth);
        if enc & LEAF_BIT != 0 {
            continue;
        }
        let Some(node) = nodes.get(enc as usize) else {
            return Err(PairError::BrokenTree);
        };
        stack.push((node.left, depth + 1));
        stack.push((node.right, depth + 1));
        guard += 1;
        if guard > nodes.len().saturating_mul(4) {
            return Err(PairError::BrokenTree);
        }
    }
    Ok(best)
}

fn traverse(
    order: &[(u32, u32)],
    nodes: &[Node],
    body_aabbs: &[Aabb],
    internal: &[Aabb],
    root: i32,
) -> Result<Vec<(u32, u32)>, PairError> {
    let mut pairs = Vec::new();
    for &(_, body) in order {
        let Some(self_box) = body_aabbs.get(body as usize).copied() else {
            return Err(PairError::BrokenTree);
        };
        let mut stack = vec![root];
        let mut guard = 0usize;
        while let Some(enc) = stack.pop() {
            guard += 1;
            if guard > order.len().saturating_mul(8) {
                return Err(PairError::BrokenTree);
            }
            if enc & LEAF_BIT != 0 {
                let other_slot = (enc & 0x3fff_ffff) as usize;
                let Some(&(_, other)) = order.get(other_slot) else {
                    return Err(PairError::BrokenTree);
                };
                if other > body {
                    let Some(other_box) = body_aabbs.get(other as usize) else {
                        return Err(PairError::BrokenTree);
                    };
                    if self_box.overlaps(*other_box) {
                        pairs.push((body, other));
                    }
                }
            } else {
                let Some(node_box) = internal.get(enc as usize) else {
                    return Err(PairError::BrokenTree);
                };
                if self_box.overlaps(*node_box) {
                    let Some(node) = nodes.get(enc as usize) else {
                        return Err(PairError::BrokenTree);
                    };
                    stack.push(node.left);
                    stack.push(node.right);
                }
            }
        }
    }
    pairs.sort_unstable();
    Ok(pairs)
}

#[cfg(test)]
mod tests {
    use super::{brute_pairs, overlapping_pairs, tree_depth};
    use crate::scene::{DebrisBody, bounds_of, integrate_centers, scattered};

    fn body(center: [f32; 3], extent: [f32; 3], velocity: [f32; 3], kind: u32) -> DebrisBody {
        DebrisBody {
            center,
            extent,
            velocity,
            kind,
        }
    }

    fn assert_matches(bodies: &[DebrisBody], dt: f32) {
        let mut moved = bodies.to_vec();
        integrate_centers(&mut moved, dt);
        let boxes: Vec<_> = moved.iter().map(bounds_of).collect();
        let want = brute_pairs(&boxes);
        let got = match overlapping_pairs(bodies, dt) {
            Ok(pairs) => pairs,
            Err(err) => panic!("{err}"),
        };
        assert_eq!(got, want, "n={} dt={dt}", bodies.len());
    }

    #[test]
    fn empty_and_singleton_have_no_pairs() {
        assert_matches(&[], 0.0);
        assert_matches(&[body([0.0; 3], [0.4, 0.0, 0.0], [0.0; 3], 0)], 0.0);
        let depth = match tree_depth(&[], 0.0) {
            Ok(depth) => depth,
            Err(err) => panic!("{err}"),
        };
        assert_eq!(depth, 0);
    }

    #[test]
    fn two_spheres_overlap_or_miss() {
        let overlap = [
            body([0.0; 3], [0.45, 0.0, 0.0], [0.0; 3], 0),
            body([0.5, 0.0, 0.0], [0.45, 0.0, 0.0], [0.0; 3], 0),
        ];
        assert_matches(&overlap, 0.0);
        let got = match overlapping_pairs(&overlap, 0.0) {
            Ok(pairs) => pairs,
            Err(err) => panic!("{err}"),
        };
        assert_eq!(got, vec![(0, 1)]);
        let depth = match tree_depth(&overlap, 0.0) {
            Ok(depth) => depth,
            Err(err) => panic!("{err}"),
        };
        assert_eq!(depth, 2);

        let apart = [
            body([0.0; 3], [0.45, 0.0, 0.0], [0.0; 3], 0),
            body([3.0, 0.0, 0.0], [0.45, 0.0, 0.0], [0.0; 3], 0),
        ];
        assert_matches(&apart, 0.0);
        let none = match overlapping_pairs(&apart, 0.0) {
            Ok(pairs) => pairs,
            Err(err) => panic!("{err}"),
        };
        assert!(none.is_empty());
    }

    #[test]
    fn touching_boxes_count_and_a_gap_does_not() {
        let touch = [
            body([0.0; 3], [0.5; 3], [0.0; 3], 1),
            body([1.0, 0.0, 0.0], [0.5; 3], [0.0; 3], 1),
        ];
        assert_matches(&touch, 0.0);
        let corner = [
            body([0.0; 3], [0.5; 3], [0.0; 3], 1),
            body([1.0; 3], [0.5; 3], [0.0; 3], 1),
        ];
        assert_matches(&corner, 0.0);
        let gap = [
            body([0.0; 3], [0.5; 3], [0.0; 3], 1),
            body([1.1; 3], [0.5; 3], [0.0; 3], 1),
        ];
        assert_matches(&gap, 0.0);
    }

    #[test]
    fn identical_positions_are_a_complete_pair_set() {
        let bodies = vec![body([1.0, 2.0, 3.0], [0.45, 0.0, 0.0], [0.0; 3], 0); 16];
        assert_matches(&bodies, 0.0);
        let got = match overlapping_pairs(&bodies, 0.0) {
            Ok(pairs) => pairs,
            Err(err) => panic!("{err}"),
        };
        assert_eq!(got.len(), 120);
    }

    #[test]
    fn motion_brings_a_separated_pair_together() {
        let bodies = [
            body([0.0; 3], [0.4, 0.0, 0.0], [0.0; 3], 0),
            body([3.0, 0.0, 0.0], [0.4, 0.0, 0.0], [-10.0, 0.0, 0.0], 0),
        ];
        assert_matches(&bodies, 0.0);
        let still = match overlapping_pairs(&bodies, 0.0) {
            Ok(pairs) => pairs,
            Err(err) => panic!("{err}"),
        };
        assert!(still.is_empty());
        assert_matches(&bodies, 0.25);
        let moved = match overlapping_pairs(&bodies, 0.25) {
            Ok(pairs) => pairs,
            Err(err) => panic!("{err}"),
        };
        assert_eq!(moved, vec![(0, 1)]);
    }

    #[test]
    fn scattered_matches_brute_force() {
        assert_matches(&scattered(64, 1), 0.0);
        assert_matches(&scattered(200, 7), 0.0);
        assert_matches(&scattered(48, 3), 0.05);
        let again = scattered(64, 1);
        let first = match overlapping_pairs(&again, 0.0) {
            Ok(pairs) => pairs,
            Err(err) => panic!("{err}"),
        };
        let second = match overlapping_pairs(&scattered(64, 1), 0.0) {
            Ok(pairs) => pairs,
            Err(err) => panic!("{err}"),
        };
        assert_eq!(first, second);
    }

    #[test]
    fn a_line_of_boxes_matches_brute_force() {
        let bodies: Vec<_> = (0..32)
            .map(|i| body([i as f32 * 0.7, 0.0, 0.0], [0.4, 0.2, 0.2], [0.0; 3], 1))
            .collect();
        assert_matches(&bodies, 0.0);
        let depth = match tree_depth(&bodies, 0.0) {
            Ok(depth) => depth,
            Err(err) => panic!("{err}"),
        };
        assert!(depth >= 2, "depth {depth}");
        assert!(depth <= 64, "depth {depth}");
    }
}
