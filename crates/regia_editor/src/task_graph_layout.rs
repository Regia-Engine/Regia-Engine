// SPDX-License-Identifier: MIT
// Portions ported from rust-sugiyama 0.4.0 (https://github.com/paddison/rust-sugiyama, commit 75f31ef9ab7082950ef2f709d3aa05150c0515df), MIT licence.
// Copyright (c) 2024 paddison.
// src/algorithm/p1_layering/mod.rs (earliest feasible / up rank) and
// src/algorithm/p2_reduce_crossings/mod.rs (dummy vertices, barycenter, median,
// bilayer sweep, adjacent transposition). See docs/ported-sources.toml.
//
// Permission is hereby granted, free of charge, to any person obtaining a copy of this software
// and associated documentation files (the "Software"), to deal in the Software without restriction,
// including without limitation the rights to use, copy, modify, merge, publish, distribute, sublicense,
// and/or sell copies of the Software, and to permit persons to whom the Software is furnished to do so,
// subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all copies or substantial
// portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT
// LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN
// NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY,
// WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE
// SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.
//! Layer and order for a task graph (ADR-15118).
//!
//! Ranks are earliest feasible: a node with no dependency predecessor is layer 0, and every
//! other node is one past its highest predecessor. Edges that skip a layer receive internal
//! dummy vertices so the crossing sweeps see only adjacent layers. Dummies are dropped before
//! `order` is numbered. The network-simplex ranker from the upstream crate is not used.

use std::collections::HashMap;

/// Where one real node sits: its layer, and its left-to-right index among the real nodes of that layer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NodePlace {
    /// Earliest feasible rank. Zero when the node has no dependency predecessor.
    pub layer: u32,
    /// Dense index among the real nodes of [`Self::layer`], left to right.
    pub order: u32,
}

/// Assigns a [`NodePlace`] to each node of a directed graph.
///
/// `edges` are `(from, to)` dependency indexes into `0..node_count`. An edge that would close a
/// cycle is dropped, repeating until the remainder is a DAG, so every node still receives a
/// place. Indexes outside `0..node_count` and self-edges are ignored.
#[must_use]
pub fn place_nodes(node_count: usize, edges: &[(usize, usize)]) -> Vec<NodePlace> {
    if node_count == 0 {
        return Vec::new();
    }
    let (edges, _cycle) = without_closing_edges(node_count, edges);
    let layer = ranks(node_count, &edges);
    let (mut layers, adjacent) = with_dummies(node_count, &layer, &edges);
    for row in &mut layers {
        row.sort_unstable();
    }
    let mut by_bary = layers.clone();
    sweep(&mut by_bary, &adjacent, true);
    let mut by_median = layers;
    sweep(&mut by_median, &adjacent, false);
    // Adjacent transposition is the last reduction. It is skipped once the edge list is large
    // enough that a pair walk would dominate the agent call; the sweeps above still ran.
    let mut chosen = if total_crossings(&by_median, &adjacent) < total_crossings(&by_bary, &adjacent) {
        by_median
    } else {
        by_bary
    };
    if adjacent.len() <= 4_096 {
        transpose(&mut chosen, &adjacent);
    }
    let mut places = vec![NodePlace { layer: 0, order: 0 }; node_count];
    for (li, row) in chosen.iter().enumerate() {
        let mut order = 0u32;
        for &id in row {
            if let Some(place) = places.get_mut(id) {
                *place = NodePlace {
                    layer: u32::try_from(li).unwrap_or(u32::MAX),
                    order,
                };
                order = order.saturating_add(1);
            }
        }
    }
    places
}

/// Drops one depth-first back edge per remaining cycle. A self-edge is a closing edge.
/// Edges that do not close a cycle stay, so a chain beside a cycle keeps its ranks.
pub(crate) fn without_closing_edges(
    node_count: usize,
    edges: &[(usize, usize)],
) -> (Vec<(usize, usize)>, bool) {
    let mut kept = Vec::new();
    let mut dropped = false;
    for &(from, to) in edges {
        if from == to || from >= node_count || to >= node_count {
            if from < node_count && from == to {
                dropped = true;
            }
            continue;
        }
        kept.push((from, to));
    }
    let mut guard = kept.len().saturating_add(1);
    while guard > 0 {
        guard -= 1;
        let Some(back) = back_edge(node_count, &kept) else {
            return (kept, dropped);
        };
        dropped = true;
        let Some(index) = kept.iter().position(|&edge| edge == back) else {
            break;
        };
        kept.swap_remove(index);
    }
    (kept, true)
}

/// One edge from a node back to itself or to an ancestor still on the depth-first stack.
fn back_edge(node_count: usize, edges: &[(usize, usize)]) -> Option<(usize, usize)> {
    let mut succ = vec![Vec::new(); node_count];
    for &(from, to) in edges {
        if from < node_count && to < node_count {
            succ[from].push(to);
        }
    }
    // 0 unseen, 1 on the stack, 2 finished.
    let mut color = vec![0u8; node_count];
    let mut stack: Vec<(usize, usize)> = Vec::new();
    for start in 0..node_count {
        if color[start] != 0 {
            continue;
        }
        color[start] = 1;
        stack.push((start, 0));
        while let Some((node, next_edge)) = stack.last().copied() {
            if next_edge < succ[node].len() {
                let to = succ[node][next_edge];
                if let Some(top) = stack.last_mut() {
                    top.1 = next_edge.saturating_add(1);
                }
                if color[to] == 1 {
                    return Some((node, to));
                }
                if color[to] == 0 {
                    color[to] = 1;
                    stack.push((to, 0));
                }
            } else {
                color[node] = 2;
                stack.pop();
            }
        }
    }
    None
}

/// Earliest feasible rank. Predecessors are finished before a node is released, so the stored
/// rank is one past the highest of them.
fn ranks(node_count: usize, edges: &[(usize, usize)]) -> Vec<u32> {
    let mut indegree = vec![0u32; node_count];
    let mut succ = vec![Vec::new(); node_count];
    for &(from, to) in edges {
        indegree[to] = indegree[to].saturating_add(1);
        succ[from].push(to);
    }
    let mut layer = vec![0u32; node_count];
    let mut queue: Vec<usize> = (0..node_count).filter(|&node| indegree[node] == 0).collect();
    while let Some(node) = queue.pop() {
        let next_layer = layer[node].saturating_add(1);
        for &to in &succ[node] {
            if next_layer > layer[to] {
                layer[to] = next_layer;
            }
            indegree[to] = indegree[to].saturating_sub(1);
            if indegree[to] == 0 {
                queue.push(to);
            }
        }
    }
    layer
}

/// Splits edges that skip a layer into adjacent hops through fresh dummy vertex ids.
/// Dummy ids start at `node_count`, so a real node's id is unchanged.
fn with_dummies(
    node_count: usize,
    layer: &[u32],
    edges: &[(usize, usize)],
) -> (Vec<Vec<usize>>, Vec<(usize, usize)>) {
    let mut vertex_layer = vec![0u32; node_count];
    for (index, &rank) in layer.iter().enumerate().take(node_count) {
        vertex_layer[index] = rank;
    }
    let mut adjacent = Vec::new();
    for &(from, to) in edges {
        let Some(&from_layer) = layer.get(from) else {
            continue;
        };
        let Some(&to_layer) = layer.get(to) else {
            continue;
        };
        if from_layer >= to_layer {
            continue;
        }
        let mut prev = from;
        let mut current = from_layer;
        while current.saturating_add(1) < to_layer {
            current = current.saturating_add(1);
            let dummy = vertex_layer.len();
            vertex_layer.push(current);
            adjacent.push((prev, dummy));
            prev = dummy;
        }
        adjacent.push((prev, to));
    }
    let max_layer = vertex_layer.iter().copied().max().unwrap_or(0);
    let rows = usize::try_from(max_layer).unwrap_or(0).saturating_add(1);
    let mut layers = vec![Vec::new(); rows];
    for (id, &rank) in vertex_layer.iter().enumerate() {
        if let Some(row) = usize::try_from(rank).ok().and_then(|index| layers.get_mut(index)) {
            row.push(id);
        }
    }
    (layers, adjacent)
}

fn sweep(layers: &mut [Vec<usize>], edges: &[(usize, usize)], barycenter: bool) {
    for _ in 0..4 {
        let len = layers.len();
        for index in 1..len {
            let prev = layers[index - 1].clone();
            order_row(&mut layers[index], &prev, edges, true, barycenter);
        }
        for index in (0..len.saturating_sub(1)).rev() {
            let next = layers[index + 1].clone();
            order_row(&mut layers[index], &next, edges, false, barycenter);
        }
    }
}

/// Reorders `row` by the mean or median position of its neighbors in `adjacent`.
fn order_row(
    row: &mut [usize],
    adjacent: &[usize],
    edges: &[(usize, usize)],
    incoming: bool,
    barycenter: bool,
) {
    let positions = positions_of(adjacent);
    let snapshot: Vec<usize> = row.to_vec();
    let mut keyed: Vec<(usize, f64, usize)> = snapshot
        .iter()
        .enumerate()
        .map(|(index, &node)| {
            let neighbors = neighbor_positions(node, &positions, edges, incoming);
            let key = if barycenter {
                barycenter_key(&neighbors, index)
            } else {
                median_key(&neighbors, index)
            };
            (node, key, index)
        })
        .collect();
    keyed.sort_by(|left, right| left.1.total_cmp(&right.1).then(left.2.cmp(&right.2)));
    for (slot, (node, _, _)) in keyed.into_iter().enumerate() {
        row[slot] = node;
    }
}

fn positions_of(row: &[usize]) -> HashMap<usize, u32> {
    row.iter()
        .enumerate()
        .filter_map(|(index, &node)| u32::try_from(index).ok().map(|position| (node, position)))
        .collect()
}

fn neighbor_positions(
    node: usize,
    adjacent: &HashMap<usize, u32>,
    edges: &[(usize, usize)],
    incoming: bool,
) -> Vec<u32> {
    let mut found = Vec::new();
    for &(from, to) in edges {
        let (source, target) = if incoming { (from, to) } else { (to, from) };
        if target == node
            && let Some(&position) = adjacent.get(&source)
        {
            found.push(position);
        }
    }
    found
}

fn barycenter_key(neighbors: &[u32], fallback: usize) -> f64 {
    if neighbors.is_empty() {
        return f64::from(u32::try_from(fallback).unwrap_or(u32::MAX));
    }
    let sum = neighbors
        .iter()
        .fold(0u32, |acc, position| acc.saturating_add(*position));
    let len = u32::try_from(neighbors.len()).unwrap_or(1).max(1);
    f64::from(sum) / f64::from(len)
}

fn median_key(neighbors: &[u32], fallback: usize) -> f64 {
    if neighbors.is_empty() {
        // Same fallback as the barycenter: keep the vertex's current index.
        return f64::from(u32::try_from(fallback).unwrap_or(u32::MAX));
    }
    let mut sorted = neighbors.to_vec();
    sorted.sort_unstable();
    let len = sorted.len();
    let mid = len / 2;
    if !len.is_multiple_of(2) {
        f64::from(sorted[mid])
    } else if len == 2 {
        f64::from(sorted[0].saturating_add(sorted[1])) / 2.0
    } else {
        // rust-sugiyama 0.4.0 `median`: weight the two central positions by the gaps
        // from them out to the ends. A zero gap (repeated positions) falls back to
        // the plain average of those two positions.
        let left_gap = sorted[mid - 1].saturating_sub(sorted[0]);
        let right_gap = sorted[len - 1].saturating_sub(sorted[mid]);
        let gap_sum = left_gap.saturating_add(right_gap);
        if gap_sum == 0 {
            f64::from(sorted[mid - 1].saturating_add(sorted[mid])) / 2.0
        } else {
            (f64::from(sorted[mid - 1]) * f64::from(right_gap) + f64::from(sorted[mid]) * f64::from(left_gap))
                / f64::from(gap_sum)
        }
    }
}

fn total_crossings(layers: &[Vec<usize>], edges: &[(usize, usize)]) -> u64 {
    layers.windows(2).fold(0u64, |acc, pair| {
        acc.saturating_add(layer_crossings(&pair[0], &pair[1], edges))
    })
}

fn layer_crossings(upper: &[usize], lower: &[usize], edges: &[(usize, usize)]) -> u64 {
    let up = positions_of(upper);
    let down = positions_of(lower);
    let mut pairs = Vec::new();
    for &(from, to) in edges {
        if let (Some(&source), Some(&target)) = (up.get(&from), down.get(&to)) {
            pairs.push((source, target));
        }
    }
    pairs.sort_by(|left, right| left.0.cmp(&right.0).then(left.1.cmp(&right.1)));
    let mut crossings = 0u64;
    for (index, &(_, left_target)) in pairs.iter().enumerate() {
        for &(_, right_target) in pairs.iter().skip(index + 1) {
            if right_target < left_target {
                crossings = crossings.saturating_add(1);
            }
        }
    }
    crossings
}

/// Swaps adjacent real-or-dummy vertices while the swap removes crossings with either neighbor layer.
fn transpose(layers: &mut [Vec<usize>], edges: &[(usize, usize)]) {
    // Counting crossings of one adjacent pair is quadratic in that pair's edges. Past this
    // count the barycenter and median sweeps are the placement.
    if edges.len() > 4096 {
        return;
    }
    for _ in 0..8 {
        let mut improved = false;
        for index in 0..layers.len() {
            let mut slot = 0;
            while slot + 1 < layers[index].len() {
                let before = pair_touching(layers, edges, index, slot);
                layers[index].swap(slot, slot + 1);
                let after = pair_touching(layers, edges, index, slot);
                if after < before {
                    improved = true;
                } else {
                    layers[index].swap(slot, slot + 1);
                }
                slot += 1;
            }
        }
        if !improved {
            break;
        }
    }
}

fn pair_touching(layers: &[Vec<usize>], edges: &[(usize, usize)], layer_index: usize, slot: usize) -> u64 {
    let left = layers[layer_index][slot];
    let right = layers[layer_index][slot + 1];
    let mut crossings = 0u64;
    if layer_index > 0 {
        crossings = crossings.saturating_add(oriented_crossings(
            &layers[layer_index - 1],
            left,
            right,
            edges,
            true,
        ));
    }
    if let Some(next) = layers.get(layer_index + 1) {
        crossings = crossings.saturating_add(oriented_crossings(next, left, right, edges, false));
    }
    crossings
}

/// Crossings between the two adjacent vertices `left` (currently left of `right`) and one neighbor row.
fn oriented_crossings(
    neighbor: &[usize],
    left: usize,
    right: usize,
    edges: &[(usize, usize)],
    neighbor_is_above: bool,
) -> u64 {
    let positions = positions_of(neighbor);
    let left_pos = side_positions(left, &positions, edges, neighbor_is_above);
    let right_pos = side_positions(right, &positions, edges, neighbor_is_above);
    let mut crossings = 0u64;
    for &left_at in &left_pos {
        for &right_at in &right_pos {
            if left_at > right_at {
                crossings = crossings.saturating_add(1);
            }
        }
    }
    crossings
}

fn side_positions(
    node: usize,
    neighbor: &HashMap<usize, u32>,
    edges: &[(usize, usize)],
    neighbor_is_above: bool,
) -> Vec<u32> {
    let mut found = Vec::new();
    for &(from, to) in edges {
        let (here, other) = if neighbor_is_above { (to, from) } else { (from, to) };
        if here == node
            && let Some(&position) = neighbor.get(&other)
        {
            found.push(position);
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A crossed bipartite pair. Index order draws 0→3 and 1→2 across each other; the barycenter
    /// (and the median, which agrees for a single neighbor) puts 3 to the left of 2.
    #[test]
    fn a_crossing_pair_is_uncrossed_by_barycenter() {
        let places = place_nodes(4, &[(0, 3), (1, 2)]);
        assert_eq!(places[0].layer, 0);
        assert_eq!(places[1].layer, 0);
        assert!(places[0].order < places[1].order);
        assert_eq!(places[2].layer, 1);
        assert_eq!(places[3].layer, 1);
        assert!(
            places[3].order < places[2].order,
            "the target of the left source moves left of the target of the right source"
        );
    }

    /// An edge that skips a rank still leaves the real endpoints on that rank. The dummy used
    /// while reducing crossings is not a returned node.
    #[test]
    fn a_long_edge_keeps_real_nodes_on_their_ranks() {
        let places = place_nodes(3, &[(0, 1), (1, 2), (0, 2)]);
        assert_eq!(places.len(), 3);
        assert_eq!(places[0].layer, 0);
        assert_eq!(places[1].layer, 1);
        assert_eq!(places[2].layer, 2);
    }

    /// A cycle does not stop placement: one closing edge is dropped and the chain still ranks.
    #[test]
    fn a_cycle_still_receives_layers() {
        let places = place_nodes(2, &[(0, 1), (1, 0)]);
        assert_eq!(places.len(), 2);
        assert_ne!(places[0].layer, places[1].layer);
    }

    /// A forward chain 0→1→2 plus a back edge 2→1. Only the back edge closes a cycle,
    /// so the chain keeps ranks 0, 1, 2.
    #[test]
    fn a_chain_keeps_its_ranks_when_the_back_edge_is_dropped() {
        let places = place_nodes(3, &[(2, 1), (0, 1), (1, 2)]);
        assert_eq!(places[0].layer, 0);
        assert_eq!(places[1].layer, 1);
        assert_eq!(places[2].layer, 2);
    }

    /// Four neighbor positions. rust-sugiyama 0.4.0 weights the two central positions by the
    /// gaps out to the ends, instead of averaging them. Sorted [0, 1, 2, 100] is
    /// (1 * 98 + 2 * 1) / 99.
    #[test]
    fn median_of_four_weights_the_central_pair() {
        let key = median_key(&[100, 0, 2, 1], 0);
        let expected = (1.0 * 98.0 + 2.0 * 1.0) / 99.0;
        assert!(
            (key - expected).abs() < 1e-9,
            "weighted median of [0, 1, 2, 100] is {expected}, got {key}"
        );
    }
}
