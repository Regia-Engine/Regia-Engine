// SPDX-License-Identifier: MPL-2.0
//! Bounding-volume hierarchy over the high mesh, shared by the CPU tracer and the GPU kernels.
//!
//! The split is the object median on the longest centroid axis, with the triangle index as the
//! tie-break, so one mesh always gives one tree. A hit does not depend on the tree: the closest
//! triangle wins and an equal distance keeps the lowest triangle index.

use super::{Aabb, BARY_EPS, DET_EPS, HighTri, Hit, RAY_EPS, cross, dot, sub};

/// Triangles per leaf.
const LEAF_TRIS: usize = 4;
/// Traversal stack. A median split halves the triangle count per level, so the depth of a
/// [`super::MAX_TRIS`] tree is about 20.
const STACK: usize = 32;
/// Ray or part group that matches every triangle.
pub(crate) const ANY_GROUP: u32 = 0;

/// One tree node, 32 bytes in the shader's layout.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Node {
    /// Box minimum.
    pub min: [f32; 3],
    /// Leaf: first slot in the leaf order. Inner node: index of the left child, and the right
    /// child follows it.
    pub first: u32,
    /// Box maximum.
    pub max: [f32; 3],
    /// Triangle count of a leaf, `0` for an inner node.
    pub count: u32,
}

/// The high mesh ready to trace.
pub(crate) struct Scene {
    /// Triangles in mesh order.
    pub tris: Vec<HighTri>,
    /// Tree nodes, the root first.
    pub nodes: Vec<Node>,
    /// Triangle indices in leaf order.
    pub order: Vec<u32>,
    /// Part group per triangle (`1..`), or empty when parts are not matched.
    pub groups: Vec<u32>,
}

impl Scene {
    /// Build the tree. `groups` is empty or holds one group per triangle.
    pub(crate) fn new(tris: Vec<HighTri>, groups: Vec<u32>) -> Self {
        let boxes: Vec<Aabb> = tris.iter().map(padded_box).collect();
        let centers: Vec<[f32; 3]> = boxes
            .iter()
            .map(|b| std::array::from_fn(|a| b.min[a] * 0.5 + b.max[a] * 0.5))
            .collect();
        let mut order: Vec<u32> = (0..u32::try_from(tris.len()).unwrap_or(u32::MAX)).collect();
        let mut nodes = vec![Node {
            min: [0.0; 3],
            first: 0,
            max: [0.0; 3],
            count: 0,
        }];
        let mut todo = vec![(0usize, 0usize, order.len())];
        while let Some((node, start, end)) = todo.pop() {
            let span = &mut order[start..end];
            let bounds = merge(span.iter().map(|&t| &boxes[t as usize]));
            nodes[node].min = bounds.min;
            nodes[node].max = bounds.max;
            if span.len() <= LEAF_TRIS {
                nodes[node].first = start as u32;
                nodes[node].count = span.len() as u32;
                continue;
            }
            let axis = widest_axis(span.iter().map(|&t| centers[t as usize]));
            let half = span.len() / 2;
            span.select_nth_unstable_by(half, |&a, &b| {
                centers[a as usize][axis]
                    .total_cmp(&centers[b as usize][axis])
                    .then(a.cmp(&b))
            });
            let left = nodes.len();
            nodes[node].first = left as u32;
            nodes.push(nodes[node]);
            nodes.push(nodes[node]);
            todo.push((left, start, start + half));
            todo.push((left + 1, start + half, end));
        }
        // Selection leaves the order inside a leaf open; the index order makes it unique.
        for node in &nodes {
            if node.count > 0 {
                let first = node.first as usize;
                order[first..first + node.count as usize].sort_unstable();
            }
        }
        Self {
            tris,
            nodes,
            order,
            groups,
        }
    }

    /// Group of one triangle, [`ANY_GROUP`] when parts are not matched.
    pub(crate) fn group(&self, tri: u32) -> u32 {
        self.groups.get(tri as usize).copied().unwrap_or(ANY_GROUP)
    }

    /// Closest double-sided hit with `RAY_EPS < t <= tmax + RAY_EPS` among the triangles of
    /// `group`, or among all triangles for [`ANY_GROUP`].
    pub(crate) fn trace(&self, origin: [f32; 3], dir: [f32; 3], tmax: f32, group: u32) -> Option<Hit> {
        self.walk::<false>(origin, dir, tmax, group)
    }

    /// `true` when [`Scene::trace`] would hit. Stops at the first hit.
    pub(crate) fn occluded(&self, origin: [f32; 3], dir: [f32; 3], tmax: f32, group: u32) -> bool {
        self.walk::<true>(origin, dir, tmax, group).is_some()
    }

    fn walk<const ANY: bool>(&self, origin: [f32; 3], dir: [f32; 3], tmax: f32, group: u32) -> Option<Hit> {
        let inv = dir.map(|d| {
            1.0 / if d.abs() < 1.0e-20 {
                1.0e-20_f32.copysign(d)
            } else {
                d
            }
        });
        let mut best: Option<Hit> = None;
        let mut limit = tmax + RAY_EPS;
        let mut stack = [0u32; STACK];
        let mut depth = 1usize;
        while depth > 0 {
            depth -= 1;
            let node = &self.nodes[stack[depth] as usize];
            if enter(node, origin, inv, limit).is_none() {
                continue;
            }
            if node.count == 0 {
                let (left, right) = (node.first, node.first + 1);
                let near_left = enter(&self.nodes[left as usize], origin, inv, limit);
                let near_right = enter(&self.nodes[right as usize], origin, inv, limit);
                // The nearer child is visited first, so it is pushed last.
                let (far, near) = match (near_left, near_right) {
                    (Some(l), Some(r)) if r < l => (Some(left), Some(right)),
                    (l, r) => (r.map(|_| right), l.map(|_| left)),
                };
                for child in [far, near].into_iter().flatten() {
                    if depth < STACK {
                        stack[depth] = child;
                        depth += 1;
                    }
                }
                continue;
            }
            let first = node.first as usize;
            for &ti in &self.order[first..first + node.count as usize] {
                if group != ANY_GROUP && self.group(ti) != group {
                    continue;
                }
                let Some((u, v, t)) = intersect(&self.tris[ti as usize], origin, dir) else {
                    continue;
                };
                if t <= RAY_EPS || t > limit {
                    continue;
                }
                if ANY {
                    return Some(Hit { tri: ti, u, v, t });
                }
                if best.as_ref().is_none_or(|h| t < h.t || (t == h.t && ti < h.tri)) {
                    best = Some(Hit { tri: ti, u, v, t });
                    limit = limit.min(t);
                }
            }
        }
        best
    }
}

/// Möller–Trumbore (1997), double-sided. `u` and `v` are the weights of vertices 1 and 2.
fn intersect(tri: &HighTri, origin: [f32; 3], dir: [f32; 3]) -> Option<(f32, f32, f32)> {
    let e1 = sub(tri.pos[1], tri.pos[0]);
    let e2 = sub(tri.pos[2], tri.pos[0]);
    let p = cross(dir, e2);
    let det = dot(e1, p);
    if det.abs() < DET_EPS {
        return None;
    }
    let inv = 1.0 / det;
    let tvec = sub(origin, tri.pos[0]);
    let u = dot(tvec, p) * inv;
    if !(-BARY_EPS..=1.0 + BARY_EPS).contains(&u) {
        return None;
    }
    let q = cross(tvec, e1);
    let v = dot(dir, q) * inv;
    if v < -BARY_EPS || u + v > 1.0 + BARY_EPS {
        return None;
    }
    Some((u, v, dot(e2, q) * inv))
}

/// Distance at which the ray enters the box, `None` when it misses it or enters past `limit`.
fn enter(node: &Node, origin: [f32; 3], inv: [f32; 3], limit: f32) -> Option<f32> {
    let mut near = 0.0f32;
    let mut far = limit;
    for a in 0..3 {
        let t0 = (node.min[a] - origin[a]) * inv[a];
        let t1 = (node.max[a] - origin[a]) * inv[a];
        near = near.max(t0.min(t1));
        far = far.min(t0.max(t1));
    }
    (near <= far).then_some(near)
}

/// Triangle box grown by more than the hit test's edge slack ([`BARY_EPS`]) and by the rounding
/// of the slab test, so the tree never culls a triangle the hit test accepts.
fn padded_box(tri: &HighTri) -> Aabb {
    let mut b = Aabb {
        min: tri.pos[0],
        max: tri.pos[0],
    };
    for p in &tri.pos[1..] {
        for (a, &c) in p.iter().enumerate() {
            b.min[a] = b.min[a].min(c);
            b.max[a] = b.max[a].max(c);
        }
    }
    for a in 0..3 {
        let size = b.min[a].abs().max(b.max[a].abs());
        let pad = (b.max[a] - b.min[a]) * (4.0 * BARY_EPS) + size * 1.0e-5 + 1.0e-6;
        b.min[a] -= pad;
        b.max[a] += pad;
    }
    b
}

fn merge<'a>(boxes: impl Iterator<Item = &'a Aabb>) -> Aabb {
    let mut out = Aabb {
        min: [f32::MAX; 3],
        max: [f32::MIN; 3],
    };
    for b in boxes {
        for a in 0..3 {
            out.min[a] = out.min[a].min(b.min[a]);
            out.max[a] = out.max[a].max(b.max[a]);
        }
    }
    out
}

fn widest_axis(points: impl Iterator<Item = [f32; 3]>) -> usize {
    let (mut lo, mut hi) = ([f32::MAX; 3], [f32::MIN; 3]);
    for p in points {
        for a in 0..3 {
            lo[a] = lo[a].min(p[a]);
            hi[a] = hi[a].max(p[a]);
        }
    }
    let size: [f32; 3] = std::array::from_fn(|a| hi[a] - lo[a]);
    if size[0] >= size[1] && size[0] >= size[2] {
        0
    } else if size[1] >= size[2] {
        1
    } else {
        2
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Deterministic values in `-1..1` (SplitMix64 finalizer).
    struct Noise(u64);

    impl Noise {
        fn next(&mut self) -> f32 {
            self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^= z >> 31;
            (z >> 40) as f32 / (1u64 << 23) as f32 - 1.0
        }

        fn point(&mut self, scale: f32) -> [f32; 3] {
            [self.next() * scale, self.next() * scale, self.next() * scale]
        }
    }

    fn soup(count: usize, noise: &mut Noise) -> Vec<HighTri> {
        (0..count)
            .map(|_| {
                let c = noise.point(4.0);
                let pos = std::array::from_fn(|_| super::super::add(c, noise.point(0.6)));
                HighTri {
                    pos,
                    nrm: [[0.0, 1.0, 0.0]; 3],
                    color: [[0.0; 4]; 3],
                    material: 0,
                }
            })
            .collect()
    }

    fn brute(scene: &Scene, origin: [f32; 3], dir: [f32; 3], tmax: f32, group: u32) -> Option<Hit> {
        let mut best: Option<Hit> = None;
        for (ti, tri) in scene.tris.iter().enumerate() {
            let ti = ti as u32;
            if group != ANY_GROUP && scene.group(ti) != group {
                continue;
            }
            if let Some((u, v, t)) = intersect(tri, origin, dir)
                && t > RAY_EPS
                && t <= tmax + RAY_EPS
                && best.as_ref().is_none_or(|h| t < h.t)
            {
                best = Some(Hit { tri: ti, u, v, t });
            }
        }
        best
    }

    #[test]
    fn the_tree_returns_the_brute_force_hit() {
        let mut noise = Noise(7);
        // Most rays see a third of the soup, so it is dense enough for a good share of them to hit.
        let tris = soup(2400, &mut noise);
        let groups = (0..2400u32).map(|i| 1 + i % 3).collect();
        let scene = Scene::new(tris, groups);
        let mut hits = 0;
        for i in 0..6000u32 {
            let origin = noise.point(6.0);
            let mut dir = super::super::normalize(noise.point(1.0));
            if i % 5 == 0 {
                // Axis-parallel rays give the slab test its zero components.
                dir = [0.0; 3];
                dir[(i / 5 % 3) as usize] = if i % 2 == 0 { 1.0 } else { -1.0 };
            }
            let group = i % 4;
            let want = brute(&scene, origin, dir, 5.0, group).map(|h| (h.tri, h.t.to_bits()));
            let got = scene
                .trace(origin, dir, 5.0, group)
                .map(|h| (h.tri, h.t.to_bits()));
            assert_eq!(got, want, "ray {i}");
            hits += u32::from(want.is_some());
        }
        assert!(hits > 500, "only {hits} rays hit");
    }

    #[test]
    fn equal_distances_keep_the_first_triangle() {
        let mut noise = Noise(3);
        let one = soup(1, &mut noise).remove(0);
        let copies = (0..40)
            .map(|_| HighTri {
                pos: one.pos,
                nrm: one.nrm,
                color: one.color,
                material: 0,
            })
            .collect();
        let scene = Scene::new(copies, Vec::new());
        let center = std::array::from_fn(|a| (one.pos[0][a] + one.pos[1][a] + one.pos[2][a]) / 3.0);
        let n = super::super::normalize(cross(sub(one.pos[1], one.pos[0]), sub(one.pos[2], one.pos[0])));
        let hit = scene.trace(super::super::add(center, n), n.map(|c| -c), 4.0, ANY_GROUP);
        assert_eq!(hit.map(|h| h.tri), Some(0));
    }
}
