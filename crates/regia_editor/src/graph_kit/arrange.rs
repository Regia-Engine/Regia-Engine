// SPDX-License-Identifier: MPL-2.0
//! Deterministic layered placement for host-owned graph nodes (spec 80 § 16).

use std::collections::{BTreeMap, BTreeSet};

/// Canvas-space geometry and an arrangement pin supplied by the graph host.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ArrangeNode {
    /// Top-left corner before arranging.
    pub position: [f32; 2],
    /// Width and height, including any expanded node controls.
    pub size: [f32; 2],
    /// Keeps this node at its current position, including when its frame is pinned.
    pub pinned: bool,
}

/// A refused arrangement leaves the host document unchanged.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ArrangeError {
    /// Geometry or spacing is non-finite, negative, or would overflow canvas coordinates.
    #[error("invalid arrangement geometry")]
    InvalidGeometry,
    /// An interactive request exceeds 4,096 nodes or 65,536 wires.
    #[error("arrangement exceeds interactive graph limits")]
    GraphLimit,
    /// A requested selection ID is absent from the graph.
    #[error("arrangement selection contains a missing node")]
    MissingNode,
}

/// Arranges `selected` nodes, or all nodes for an empty selection, in source-to-consumer
/// columns. Returns only movable nodes; frame bounds and pins remain host-owned.
///
/// Strongly connected components share a column. A longest-path ranking of their acyclic
/// condensation follows wire direction. Old vertical position and then stable ID order
/// determine rows. Each column and row accounts for node dimensions plus `gap`.
/// The algorithm uses iterative graph walks, O(V + E) storage and O((V + E) log V) work.
///
/// # Errors
///
/// Rejects non-finite coordinates, nonpositive sizes, negative spacing, absent selection
/// IDs, coordinate overflow, or inputs larger than the documented interactive limits.
#[tracing::instrument(target = "regia_editor", skip_all, name = "graph_auto_arrange")]
pub fn auto_arrange<K: Clone + Ord>(
    nodes: &BTreeMap<K, ArrangeNode>,
    wires: &[(K, K)],
    selected: &BTreeSet<K>,
    gap: [f32; 2],
) -> Result<BTreeMap<K, [f32; 2]>, ArrangeError> {
    if nodes.len() > 4096 || wires.len() > 65_536 {
        return Err(ArrangeError::GraphLimit);
    }
    if !gap.into_iter().all(|v| v.is_finite() && v >= 0.0)
        || nodes.values().any(|n| {
            !n.position.into_iter().all(f32::is_finite)
                || !n.size.into_iter().all(|v| v.is_finite() && v > 0.0)
        })
    {
        return Err(ArrangeError::InvalidGeometry);
    }
    if selected.iter().any(|key| !nodes.contains_key(key)) {
        return Err(ArrangeError::MissingNode);
    }
    let keys: Vec<_> = nodes
        .iter()
        .filter(|(key, n)| !n.pinned && (selected.is_empty() || selected.contains(*key)))
        .map(|(key, _)| key.clone())
        .collect();
    let index: BTreeMap<_, _> = keys.iter().enumerate().map(|(i, key)| (key, i)).collect();
    let mut edges = vec![BTreeSet::new(); keys.len()];
    let mut reverse = vec![BTreeSet::new(); keys.len()];
    for (from, to) in wires {
        if let (Some(&a), Some(&b)) = (index.get(from), index.get(to)) {
            edges[a].insert(b);
            reverse[b].insert(a);
        }
    }
    let components = components(&edges, &reverse);
    let count = components.iter().max().map_or(0, |n| n + 1);
    let mut dag = vec![BTreeSet::new(); count];
    let mut incoming = vec![0; count];
    for (from, next) in edges.iter().enumerate() {
        for &to in next {
            let (a, b) = (components[from], components[to]);
            if a != b && dag[a].insert(b) {
                incoming[b] += 1;
            }
        }
    }
    let mut ready: BTreeSet<_> = incoming
        .iter()
        .enumerate()
        .filter_map(|(id, &n)| (n == 0).then_some(id))
        .collect();
    let mut rank = vec![0; count];
    while let Some(id) = ready.pop_first() {
        for &next in &dag[id] {
            rank[next] = rank[next].max(rank[id] + 1);
            incoming[next] -= 1;
            if incoming[next] == 0 {
                ready.insert(next);
            }
        }
    }
    let mut columns: BTreeMap<usize, Vec<&K>> = BTreeMap::new();
    for (i, key) in keys.iter().enumerate() {
        columns.entry(rank[components[i]]).or_default().push(key);
    }
    let origin = keys.iter().fold([f32::INFINITY; 2], |p, key| {
        let at = nodes[key].position;
        [p[0].min(at[0]), p[1].min(at[1])]
    });
    let mut x = origin[0];
    let mut out = BTreeMap::new();
    for column in columns.values_mut() {
        column.sort_by(|a, b| {
            nodes[*a].position[1]
                .total_cmp(&nodes[*b].position[1])
                .then_with(|| a.cmp(b))
        });
        let width = column.iter().map(|key| nodes[*key].size[0]).fold(0.0, f32::max);
        let mut y = origin[1];
        for &key in column.iter() {
            if ![x, y, x + nodes[key].size[0], y + nodes[key].size[1]]
                .into_iter()
                .all(f32::is_finite)
            {
                return Err(ArrangeError::InvalidGeometry);
            }
            out.insert(key.clone(), [x, y]);
            y += nodes[key].size[1] + gap[1];
        }
        x += width + gap[0];
    }
    Ok(out)
}

fn components(edges: &[BTreeSet<usize>], reverse: &[BTreeSet<usize>]) -> Vec<usize> {
    let mut seen = vec![false; edges.len()];
    let mut order = Vec::with_capacity(edges.len());
    for root in 0..edges.len() {
        let mut pending = vec![(root, false)];
        while let Some((id, done)) = pending.pop() {
            if done {
                order.push(id);
            } else if !std::mem::replace(&mut seen[id], true) {
                pending.push((id, true));
                pending.extend(edges[id].iter().rev().map(|&next| (next, false)));
            }
        }
    }
    let mut component = vec![usize::MAX; edges.len()];
    let mut number = 0;
    for &root in order.iter().rev() {
        if component[root] != usize::MAX {
            continue;
        }
        let mut pending = vec![root];
        while let Some(id) = pending.pop() {
            if component[id] == usize::MAX {
                component[id] = number;
                pending.extend(reverse[id].iter().copied());
            }
        }
        number += 1;
    }
    component
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(position: [f32; 2], size: [f32; 2]) -> ArrangeNode {
        ArrangeNode {
            position,
            size,
            pinned: false,
        }
    }

    #[test]
    fn mat_04_layers_follow_longest_paths_and_respect_node_bounds() {
        let nodes = BTreeMap::from([
            (1, node([600.0, 600.0], [400.0, 300.0])),
            (2, node([0.0, 0.0], [200.0, 90.0])),
            (3, node([0.0, 10.0], [200.0, 60.0])),
            (4, node([90.0, 0.0], [100.0, 100.0])),
            (5, node([0.0, 0.0], [100.0, 100.0])),
        ]);
        let wires = [(1, 2), (1, 3), (2, 4), (3, 4), (1, 4)];
        let out = auto_arrange(&nodes, &wires, &BTreeSet::new(), [50.0, 30.0]).expect("layout");
        assert_eq!(
            out,
            auto_arrange(&nodes, &wires, &BTreeSet::new(), [50.0, 30.0]).expect("repeat")
        );
        assert!(out[&1][0] + 400.0 + 50.0 <= out[&2][0]);
        assert_eq!(out[&2][0], out[&3][0]);
        assert!(out[&2][1] + 90.0 + 30.0 <= out[&3][1]);
        assert!(out[&2][0] + 200.0 + 50.0 <= out[&4][0]);
        assert_eq!(out[&1][0], out[&5][0]);
        assert!(out[&5][1] + 100.0 + 30.0 <= out[&1][1]);
    }

    #[test]
    fn mat_04_cycles_self_wires_selection_and_pins_are_deterministic() {
        let mut nodes: BTreeMap<_, _> = (0..6)
            .map(|id| (id, node([id as f32, 0.0], [80.0, 90.0])))
            .collect();
        nodes.get_mut(&5).expect("pinned node").pinned = true;
        let wires = [(0, 1), (1, 2), (2, 0), (2, 3), (3, 3), (4, 5)];
        let selected = BTreeSet::from([0, 1, 2, 3, 5]);
        let out = auto_arrange(&nodes, &wires, &selected, [10.0; 2]).expect("cycle");
        assert_eq!(out.len(), 4);
        assert!(!out.contains_key(&4));
        assert!(!out.contains_key(&5));
        assert_eq!(out[&0][0], out[&1][0]);
        assert_eq!(out[&1][0], out[&2][0]);
        assert!(out[&2][0] < out[&3][0]);
        let mut reversed = wires.to_vec();
        reversed.reverse();
        assert_eq!(
            out,
            auto_arrange(&nodes, &reversed, &selected, [10.0; 2]).expect("reordered wires")
        );
    }

    #[test]
    fn mat_04_empty_invalid_and_deep_graphs_are_bounded() {
        assert!(
            auto_arrange::<u32>(&BTreeMap::new(), &[], &BTreeSet::new(), [1.0; 2])
                .expect("empty")
                .is_empty()
        );
        let mut nodes: BTreeMap<_, _> = (0..4096).map(|id| (id, node([0.0; 2], [10.0; 2]))).collect();
        let wires: Vec<_> = (1..4096).map(|id| (id - 1, id)).collect();
        let out =
            auto_arrange(&nodes, &wires, &BTreeSet::new(), [1.0; 2]).expect("deep graph without recursion");
        assert_eq!(out[&4095][0], 4095.0 * 11.0);
        assert_eq!(
            auto_arrange(&nodes, &[], &BTreeSet::from([5000]), [1.0; 2]),
            Err(ArrangeError::MissingNode)
        );
        nodes.insert(4096, node([0.0; 2], [1.0; 2]));
        assert_eq!(
            auto_arrange(&nodes, &[], &BTreeSet::new(), [1.0; 2]),
            Err(ArrangeError::GraphLimit)
        );
        let invalid = BTreeMap::from([(0, node([f32::NAN, 0.0], [1.0; 2]))]);
        assert_eq!(
            auto_arrange(&invalid, &[], &BTreeSet::new(), [1.0; 2]),
            Err(ArrangeError::InvalidGeometry)
        );
    }
}
