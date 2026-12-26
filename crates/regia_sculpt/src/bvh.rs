// SPDX-License-Identifier: MPL-2.0
use std::collections::BTreeSet;

use glam::Vec3;

use crate::Mesh;

#[derive(Clone, Copy, Debug)]
pub(crate) struct Bounds {
    pub min: Vec3,
    pub max: Vec3,
}

impl Bounds {
    fn empty() -> Self {
        Self {
            min: Vec3::splat(f32::INFINITY),
            max: Vec3::splat(f32::NEG_INFINITY),
        }
    }
    pub fn point(p: Vec3) -> Self {
        Self { min: p, max: p }
    }
    fn union(self, b: Self) -> Self {
        Self {
            min: self.min.min(b.min),
            max: self.max.max(b.max),
        }
    }
    pub fn distance2(self, p: Vec3) -> f32 {
        (p - p.clamp(self.min, self.max)).length_squared()
    }
    fn center(self) -> Vec3 {
        (self.min + self.max) * 0.5
    }
}

#[derive(Clone, Debug)]
struct Node {
    bounds: Bounds,
    parent: usize,
    left: usize,
    right: usize,
    start: usize,
    end: usize,
}

/// Stable median BVH; leaves own up to 32 primitives and refits touch only their ancestors.
#[derive(Clone, Debug)]
pub(crate) struct Bvh {
    nodes: Vec<Node>,
    order: Vec<u32>,
    leaves: Vec<usize>,
}

impl Bvh {
    pub fn vertices(mesh: &Mesh) -> Self {
        Self::build(
            &mesh
                .positions
                .iter()
                .map(|&p| Bounds::point(Vec3::from_array(p)))
                .collect::<Vec<_>>(),
        )
    }
    pub fn faces(mesh: &Mesh) -> Self {
        Self::build(
            &(0..mesh.triangles.len())
                .map(|i| face_bounds(mesh, i))
                .collect::<Vec<_>>(),
        )
    }
    fn build(bounds: &[Bounds]) -> Self {
        let mut tree = Self {
            nodes: Vec::new(),
            order: (0..bounds.len() as u32).collect(),
            leaves: vec![0; bounds.len()],
        };
        tree.partition(bounds, 0, bounds.len(), usize::MAX);
        tree
    }
    fn partition(&mut self, bounds: &[Bounds], start: usize, end: usize, parent: usize) -> usize {
        let node = self.nodes.len();
        let b = self.order[start..end]
            .iter()
            .fold(Bounds::empty(), |b, &i| b.union(bounds[i as usize]));
        self.nodes.push(Node {
            bounds: b,
            parent,
            left: usize::MAX,
            right: usize::MAX,
            start,
            end,
        });
        if end - start <= 32 {
            for &i in &self.order[start..end] {
                self.leaves[i as usize] = node;
            }
        } else {
            let size = b.max - b.min;
            let axis = if size.x >= size.y && size.x >= size.z {
                0
            } else if size.y >= size.z {
                1
            } else {
                2
            };
            let mid = (start + end) / 2;
            self.order[start..end].select_nth_unstable_by(mid - start, |&a, &b| {
                bounds[a as usize].center()[axis]
                    .total_cmp(&bounds[b as usize].center()[axis])
                    .then(a.cmp(&b))
            });
            let left = self.partition(bounds, start, mid, node);
            let right = self.partition(bounds, mid, end, node);
            self.nodes[node].left = left;
            self.nodes[node].right = right;
        }
        node
    }
    pub fn query(&self, p: Vec3, radius: f32) -> Vec<u32> {
        let mut out = Vec::new();
        let mut pending = vec![0];
        let r2 = radius * radius;
        while let Some(i) = pending.pop() {
            let n = &self.nodes[i];
            if n.bounds.distance2(p) > r2 {
                continue;
            }
            if n.left == usize::MAX {
                out.extend_from_slice(&self.order[n.start..n.end]);
            } else {
                pending.extend([n.right, n.left]);
            }
        }
        out.sort_unstable();
        out
    }
    pub fn refit(&mut self, changed: &[u32], bounds: impl Fn(usize) -> Bounds) {
        let mut dirty = BTreeSet::new();
        for &i in changed {
            dirty.insert(self.leaves[i as usize]);
        }
        let leaves: Vec<_> = dirty.iter().copied().collect();
        for i in leaves {
            let n = &self.nodes[i];
            self.nodes[i].bounds = self.order[n.start..n.end]
                .iter()
                .fold(Bounds::empty(), |b, &j| b.union(bounds(j as usize)));
            let mut parent = self.nodes[i].parent;
            while parent != usize::MAX {
                if !dirty.insert(parent) {
                    break;
                }
                parent = self.nodes[parent].parent;
            }
        }
        for i in dirty.into_iter().rev() {
            let n = &self.nodes[i];
            if n.left != usize::MAX {
                self.nodes[i].bounds = self.nodes[n.left].bounds.union(self.nodes[n.right].bounds);
            }
        }
    }
    pub fn closest(&self, mesh: &Mesh, p: Vec3) -> (Vec3, usize) {
        let mut best = f32::INFINITY;
        let mut result = (Vec3::ZERO, 0);
        let mut pending = vec![0];
        while let Some(i) = pending.pop() {
            let n = &self.nodes[i];
            if n.bounds.distance2(p) > best {
                continue;
            }
            if n.left != usize::MAX {
                let a = self.nodes[n.left].bounds.distance2(p);
                let b = self.nodes[n.right].bounds.distance2(p);
                if a < b {
                    pending.extend([n.right, n.left]);
                } else {
                    pending.extend([n.left, n.right]);
                }
            } else {
                for &f in &self.order[n.start..n.end] {
                    let q = closest_triangle(p, mesh.triangles[f as usize].map(|v| mesh.point(v)));
                    let d = p.distance_squared(q);
                    if d < best || (d == best && (f as usize) < result.1) {
                        best = d;
                        result = (q, f as usize);
                    }
                }
            }
        }
        result
    }
    pub fn x_ray_candidates(&self, y: f32, z: f32) -> Vec<u32> {
        let mut out = Vec::new();
        let mut pending = vec![0];
        while let Some(i) = pending.pop() {
            let n = &self.nodes[i];
            if y < n.bounds.min.y || y > n.bounds.max.y || z < n.bounds.min.z || z > n.bounds.max.z {
                continue;
            }
            if n.left == usize::MAX {
                out.extend_from_slice(&self.order[n.start..n.end]);
            } else {
                pending.extend([n.right, n.left]);
            }
        }
        out.sort_unstable();
        out
    }
}

pub(crate) fn face_bounds(mesh: &Mesh, i: usize) -> Bounds {
    mesh.triangles[i]
        .iter()
        .fold(Bounds::empty(), |b, &v| b.union(Bounds::point(mesh.point(v))))
}

/// Closest point from a plane projection when inside, otherwise from the three segments.
pub(crate) fn closest_triangle(p: Vec3, [a, b, c]: [Vec3; 3]) -> Vec3 {
    let normal = (b - a).cross(c - a);
    let n2 = normal.length_squared();
    if n2 > 1e-24 {
        let q = p - normal * ((p - a).dot(normal) / n2);
        if (b - a).cross(q - a).dot(normal) >= 0.0
            && (c - b).cross(q - b).dot(normal) >= 0.0
            && (a - c).cross(q - c).dot(normal) >= 0.0
        {
            return q;
        }
    }
    let mut best = a;
    let mut distance = f32::INFINITY;
    for (u, v) in [(a, b), (b, c), (c, a)] {
        let d = v - u;
        let t = if d.length_squared() > 0.0 {
            ((p - u).dot(d) / d.length_squared()).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let q = u + d * t;
        let d2 = p.distance_squared(q);
        if d2 < distance {
            distance = d2;
            best = q;
        }
    }
    best
}
