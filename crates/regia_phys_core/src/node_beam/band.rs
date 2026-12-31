// SPDX-License-Identifier: MPL-2.0
//! The linear solve of the node-beam step: a symmetric positive definite band matrix in `f64`,
//! factored as `L D Lᵀ` in a fixed order, and the node ordering that keeps the band narrow.

/// Farthest apart any two beam-joined nodes sit in the order `place`.
pub(super) fn spread(place: &[u16], beams: impl Iterator<Item = (usize, usize)>) -> usize {
    let mut spread = 0;
    for (a, b) in beams {
        spread = core::cmp::max(spread, usize::from(place[a].abs_diff(place[b])));
    }
    spread
}

/// Node order that keeps beam-joined nodes close together: the narrower of the frame's own node
/// numbering and the Cuthill-McKee order, the numbering on a tie. A grid numbered layer by layer
/// along its longest side is already narrow, and the walk's levels from a corner are wider than
/// its layers; a frame numbered in any other way gains from the walk. Returns each node's place.
pub(super) fn node_order<I>(node_count: usize, beams: I) -> Vec<u16>
where
    I: Iterator<Item = (usize, usize)> + Clone,
{
    let own: Vec<u16> = (0..node_count).map(|node| node as u16).collect();
    let walked = cuthill_mckee(node_count, beams.clone());
    if spread(&walked, beams.clone()) < spread(&own, beams) {
        walked
    } else {
        own
    }
}

/// The Cuthill-McKee order: a breadth-first walk from a node far out on the graph, visiting
/// neighbors by ascending degree, then index. Returns each node's place in the order.
fn cuthill_mckee(node_count: usize, beams: impl Iterator<Item = (usize, usize)>) -> Vec<u16> {
    let mut neighbors: Vec<Vec<usize>> = vec![Vec::new(); node_count];
    for (a, b) in beams {
        if a != b && a < node_count && b < node_count && !neighbors[a].contains(&b) {
            neighbors[a].push(b);
            neighbors[b].push(a);
        }
    }
    let degree: Vec<usize> = neighbors.iter().map(Vec::len).collect();
    for list in &mut neighbors {
        list.sort_unstable_by_key(|&node| (degree[node], node));
    }

    let mut place = vec![u16::MAX; node_count];
    let mut placed = 0_usize;
    let mut level = vec![usize::MAX; node_count];
    let mut queue: Vec<usize> = Vec::with_capacity(node_count);
    for first in 0..node_count {
        if place[first] != u16::MAX {
            continue;
        }
        // Walk to a node far out on this component: repeat the breadth-first walk from the
        // lowest-degree node of the last level while the walk gets deeper.
        let mut root = first;
        let mut depth = 0;
        for _ in 0..8 {
            let (far, far_depth) = farthest(root, &neighbors, &degree, &mut level, &mut queue);
            if far_depth <= depth {
                break;
            }
            depth = far_depth;
            root = far;
        }
        queue.clear();
        queue.push(root);
        place[root] = placed as u16;
        placed += 1;
        let mut head = 0;
        while head < queue.len() {
            let node = queue[head];
            head += 1;
            for &next in &neighbors[node] {
                if place[next] == u16::MAX {
                    place[next] = placed as u16;
                    placed += 1;
                    queue.push(next);
                }
            }
        }
    }
    place
}

/// Breadth-first walk from `root`: the lowest-degree (then lowest-index) node of the last level,
/// and that level's depth.
fn farthest(
    root: usize,
    neighbors: &[Vec<usize>],
    degree: &[usize],
    level: &mut [usize],
    queue: &mut Vec<usize>,
) -> (usize, usize) {
    queue.clear();
    queue.push(root);
    level[root] = 0;
    let mut head = 0;
    while head < queue.len() {
        let node = queue[head];
        head += 1;
        for &next in &neighbors[node] {
            if level[next] == usize::MAX {
                level[next] = level[node] + 1;
                queue.push(next);
            }
        }
    }
    let depth = queue.last().map_or(0, |&node| level[node]);
    let best = queue
        .iter()
        .copied()
        .filter(|&node| level[node] == depth)
        .min_by_key(|&node| (degree[node], node))
        .unwrap_or(root);
    for &node in queue.iter() {
        level[node] = usize::MAX;
    }
    (best, depth)
}

/// A symmetric band matrix: row `r` holds the entries `(r, r)..=(r, r + half_band)`.
#[derive(Debug, Clone, Default)]
pub(super) struct Band {
    size: usize,
    half_band: usize,
    data: Vec<f64>,
}

impl Band {
    /// A zero matrix of `size` rows with `half_band` entries right of the diagonal.
    pub(super) fn new(size: usize, half_band: usize) -> Self {
        let half_band = core::cmp::min(half_band, size.saturating_sub(1));
        Self {
            size,
            half_band,
            data: vec![0.0; size * (half_band + 1)],
        }
    }

    /// Entries right of the diagonal held per row.
    pub(super) fn half_band(&self) -> usize {
        self.half_band
    }

    /// Sets every entry to zero.
    pub(super) fn clear(&mut self) {
        self.data.fill(0.0);
    }

    /// Adds `value` at `(row, column)`; `column` is at or right of the diagonal, inside the band.
    #[inline]
    pub(super) fn add(&mut self, row: usize, column: usize, value: f64) {
        debug_assert!(column >= row && column - row <= self.half_band);
        self.data[row * (self.half_band + 1) + (column - row)] += value;
    }

    /// Factors the matrix in place as `L D Lᵀ`: afterwards each row holds its pivot and the entries
    /// of `Lᵀ` right of it. A pivot that is not positive (only reachable from a non-finite state) is
    /// replaced by one so the arithmetic stays defined.
    pub(super) fn factor(&mut self) {
        let width = self.half_band + 1;
        for k in 0..self.size {
            let reach = core::cmp::min(self.half_band, self.size - 1 - k);
            let (head, tail) = self.data.split_at_mut((k + 1) * width);
            let row = &mut head[k * width..k * width + reach + 1];
            if row[0].is_nan() || row[0] <= 0.0 {
                row[0] = 1.0;
            }
            let inverse = 1.0 / row[0];
            for i in 1..=reach {
                let entry = row[i];
                if entry == 0.0 {
                    continue;
                }
                let factor = entry * inverse;
                let target = &mut tail[(i - 1) * width..(i - 1) * width + reach + 1 - i];
                for (t, s) in target.iter_mut().zip(&row[i..]) {
                    *t -= factor * *s;
                }
            }
            for entry in &mut row[1..] {
                *entry *= inverse;
            }
        }
    }

    /// Solves with the factors from [`Band::factor`], overwriting `rhs` with the solution.
    pub(super) fn solve(&self, rhs: &mut [f64]) {
        let width = self.half_band + 1;
        for k in 0..self.size {
            let reach = core::cmp::min(self.half_band, self.size - 1 - k);
            let pivot = rhs[k];
            if pivot != 0.0 {
                let row = &self.data[k * width + 1..k * width + reach + 1];
                for (x, l) in rhs[k + 1..k + 1 + reach].iter_mut().zip(row) {
                    *x -= *l * pivot;
                }
            }
        }
        for (x, row) in rhs.iter_mut().zip(self.data.chunks_exact(width)) {
            *x /= row[0];
        }
        for k in (0..self.size).rev() {
            let reach = core::cmp::min(self.half_band, self.size - 1 - k);
            let row = &self.data[k * width + 1..k * width + reach + 1];
            let mut sum = rhs[k];
            for (x, l) in rhs[k + 1..k + 1 + reach].iter().zip(row) {
                sum -= *l * *x;
            }
            rhs[k] = sum;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn band_solve_matches_the_dense_product() {
        // A diagonally dominant matrix with half-band 3.
        let size = 9;
        let entry = |r: usize, c: usize| -> f64 {
            let (lo, hi) = if r <= c { (r, c) } else { (c, r) };
            match hi - lo {
                0 => 10.0 + lo as f64,
                1 => -1.5 + 0.1 * lo as f64,
                2 => 0.75,
                3 => -0.3 - 0.05 * lo as f64,
                _ => 0.0,
            }
        };
        let mut band = Band::new(size, 3);
        for r in 0..size {
            for c in r..core::cmp::min(size, r + 4) {
                band.add(r, c, entry(r, c));
            }
        }
        let x: Vec<f64> = (0..size).map(|i| 0.5 * i as f64 - 1.7).collect();
        let mut rhs: Vec<f64> = (0..size)
            .map(|r| (0..size).map(|c| entry(r, c) * x[c]).sum())
            .collect();
        band.factor();
        band.solve(&mut rhs);
        for (solved, expected) in rhs.iter().zip(&x) {
            assert!((solved - expected).abs() < 1.0e-12, "{solved} vs {expected}");
        }
    }

    #[test]
    fn order_keeps_a_shuffled_chain_narrow() {
        // A chain visited in a scrambled node numbering: the order puts neighbors side by side.
        let chain = [5_usize, 0, 7, 2, 9, 4, 1, 8, 3, 6];
        let beams: Vec<(usize, usize)> = chain.windows(2).map(|w| (w[0], w[1])).collect();
        let place = node_order(10, beams.iter().copied());
        let mut seen = [false; 10];
        for &p in &place {
            seen[usize::from(p)] = true;
        }
        assert!(seen.iter().all(|&s| s));
        for &(a, b) in &beams {
            assert_eq!(place[a].abs_diff(place[b]), 1);
        }
    }

    #[test]
    fn order_keeps_a_layered_grid_numbering() {
        // A 3 by 3 by 6 grid numbered layer by layer, joined along edges and layer-to-layer
        // diagonals: the numbering spans one layer plus a row and a node, and no order is chosen
        // that is wider.
        let index = |i: usize, j: usize, k: usize| i + 3 * (j + 3 * k);
        let mut beams = Vec::new();
        for k in 0..6 {
            for j in 0..3 {
                for i in 0..3 {
                    if i + 1 < 3 {
                        beams.push((index(i, j, k), index(i + 1, j, k)));
                    }
                    if j + 1 < 3 {
                        beams.push((index(i, j, k), index(i, j + 1, k)));
                    }
                    if k + 1 < 6 {
                        beams.push((index(i, j, k), index(i, j, k + 1)));
                    }
                    if i + 1 < 3 && j + 1 < 3 && k + 1 < 6 {
                        beams.push((index(i, j, k), index(i + 1, j + 1, k + 1)));
                    }
                }
            }
        }
        let place = node_order(54, beams.iter().copied());
        assert!(spread(&place, beams.iter().copied()) <= 13);
        let mut seen = [false; 54];
        for &p in &place {
            seen[usize::from(p)] = true;
        }
        assert!(seen.iter().all(|&s| s));
    }

    #[test]
    fn order_covers_separate_parts_and_lone_nodes() {
        let place = node_order(6, [(0, 3), (4, 5)].into_iter());
        let mut sorted = place.clone();
        sorted.sort_unstable();
        assert_eq!(sorted, vec![0, 1, 2, 3, 4, 5]);
    }
}
