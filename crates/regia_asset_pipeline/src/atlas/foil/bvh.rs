// SPDX-License-Identifier: MIT
// Portions ported from foil (https://github.com/codepawl/foil, commit 3a525785a230),
// crates/foil-core/src/bvh.rs (median-split triangle tree and its any-hit ray query).
// Copyright (c) 2026 CodePawl.
// MIT licence (see docs/ported-sources.toml):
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

//! Any-hit ray queries against the surface, for edge visibility.

use regia_core::glam::{DVec3, Vec3};

/// Triangles per leaf.
const LEAF_TRIANGLES: usize = 4;

#[derive(Clone, Copy, Debug)]
struct Bounds {
    lo: Vec3,
    hi: Vec3,
}

impl Bounds {
    const EMPTY: Self = Self {
        lo: Vec3::INFINITY,
        hi: Vec3::NEG_INFINITY,
    };

    fn with_point(self, p: Vec3) -> Self {
        Self {
            lo: self.lo.min(p),
            hi: self.hi.max(p),
        }
    }

    fn union(self, other: Self) -> Self {
        Self {
            lo: self.lo.min(other.lo),
            hi: self.hi.max(other.hi),
        }
    }

    /// Whether the ray enters the box between `t_min` and `t_max`.
    fn hit(&self, origin: Vec3, inverse: Vec3, t_min: f32, t_max: f32) -> bool {
        let a = (self.lo - origin) * inverse;
        let b = (self.hi - origin) * inverse;
        a.min(b).max_element().max(t_min) <= a.max(b).min_element().min(t_max)
    }
}

#[derive(Clone, Copy, Debug)]
enum Node {
    Leaf { start: usize, end: usize },
    Branch { left: usize, right: usize },
}

#[derive(Clone, Copy, Debug)]
struct Triangle {
    corner: Vec3,
    edge_ab: Vec3,
    edge_ac: Vec3,
}

impl Triangle {
    /// Möller-Trumbore intersection, either side.
    fn hit(&self, origin: Vec3, direction: Vec3, t_min: f32, t_max: f32) -> bool {
        let p = direction.cross(self.edge_ac);
        let determinant = self.edge_ab.dot(p);
        if determinant.abs() < 1e-8 {
            return false;
        }
        let inverse = 1.0 / determinant;
        let to_origin = origin - self.corner;
        let u = to_origin.dot(p) * inverse;
        if !(0.0..=1.0).contains(&u) {
            return false;
        }
        let q = to_origin.cross(self.edge_ab);
        let v = direction.dot(q) * inverse;
        if v < 0.0 || u + v > 1.0 {
            return false;
        }
        let t = self.edge_ac.dot(q) * inverse;
        t > t_min && t < t_max
    }
}

/// A bounding volume tree over triangles.
#[derive(Clone, Debug)]
pub(super) struct TriangleBvh {
    nodes: Vec<(Bounds, Node)>,
    triangles: Vec<Triangle>,
}

struct Builder<'a> {
    nodes: Vec<(Bounds, Node)>,
    bounds: &'a [Bounds],
    centers: &'a [Vec3],
}

impl Builder<'_> {
    /// Adds the tree over `order[start..end]` and returns its root node.
    fn build(&mut self, order: &mut [usize], start: usize, end: usize) -> usize {
        let mut bounds = Bounds::EMPTY;
        let mut centers = Bounds::EMPTY;
        for &t in &order[start..end] {
            bounds = bounds.union(self.bounds[t]);
            centers = centers.with_point(self.centers[t]);
        }
        let index = self.nodes.len();
        self.nodes.push((bounds, Node::Leaf { start, end }));
        let extent = centers.hi - centers.lo;
        let axis = extent.max_position();
        if end - start <= LEAF_TRIANGLES || extent[axis] <= 1e-8 {
            return index;
        }
        let middle = (end - start) / 2;
        order[start..end].select_nth_unstable_by(middle, |&a, &b| {
            self.centers[a][axis]
                .total_cmp(&self.centers[b][axis])
                .then(a.cmp(&b))
        });
        let left = self.build(order, start, start + middle);
        let right = self.build(order, start + middle, end);
        self.nodes[index].1 = Node::Branch { left, right };
        index
    }
}

impl TriangleBvh {
    /// Builds the tree over `faces`.
    pub fn new(positions: &[DVec3], faces: &[[usize; 3]]) -> Self {
        let corners: Vec<[Vec3; 3]> = faces.iter().map(|f| f.map(|v| positions[v].as_vec3())).collect();
        let bounds: Vec<Bounds> = corners
            .iter()
            .map(|c| c.iter().fold(Bounds::EMPTY, |b, &p| b.with_point(p)))
            .collect();
        let centers: Vec<Vec3> = corners.iter().map(|[a, b, c]| (*a + *b + *c) / 3.0).collect();
        let mut order: Vec<usize> = (0..faces.len()).collect();
        let mut builder = Builder {
            nodes: Vec::with_capacity(faces.len()),
            bounds: &bounds,
            centers: &centers,
        };
        if !faces.is_empty() {
            builder.build(&mut order, 0, faces.len());
        }
        let triangles = order
            .iter()
            .map(|&t| {
                let [a, b, c] = corners[t];
                Triangle {
                    corner: a,
                    edge_ab: b - a,
                    edge_ac: c - a,
                }
            })
            .collect();
        Self {
            nodes: builder.nodes,
            triangles,
        }
    }

    /// Whether the ray hits any triangle between `t_min` and `t_max`.
    pub fn hits_any(&self, origin: Vec3, direction: Vec3, t_min: f32, t_max: f32) -> bool {
        // A zero component gets a large finite slope, which keeps the slab test free of NaN.
        let inverse = Vec3::from_array(direction.to_array().map(|d| {
            if d.abs() > 1e-8 {
                1.0 / d
            } else {
                1e8f32.copysign(d)
            }
        }));
        let mut stack = Vec::with_capacity(64);
        if !self.nodes.is_empty() {
            stack.push(0);
        }
        while let Some(index) = stack.pop() {
            let (bounds, node) = self.nodes[index];
            if !bounds.hit(origin, inverse, t_min, t_max) {
                continue;
            }
            match node {
                Node::Leaf { start, end } => {
                    if self.triangles[start..end]
                        .iter()
                        .any(|t| t.hit(origin, direction, t_min, t_max))
                    {
                        return true;
                    }
                }
                Node::Branch { left, right } => {
                    stack.push(right);
                    stack.push(left);
                }
            }
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_a_brute_force_search() {
        let mut positions = Vec::new();
        let mut faces = Vec::new();
        for i in 0..60 {
            let t = f64::from(i);
            let base = DVec3::new((t * 0.37).fract(), (t * 0.61).fract(), (t * 0.83).fract());
            faces.push([positions.len(), positions.len() + 1, positions.len() + 2]);
            positions.extend([base, base + DVec3::X * 0.2, base + DVec3::new(0.0, 0.2, 0.1)]);
        }
        let bvh = TriangleBvh::new(&positions, &faces);
        let mut hits = 0;
        for i in 0..200u8 {
            let t = f32::from(i);
            let origin = Vec3::new((t * 0.29).fract(), (t * 0.47).fract(), -0.5);
            let direction = Vec3::new((t * 0.13).fract() - 0.5, (t * 0.19).fract() - 0.5, 1.0).normalize();
            let expected = bvh.triangles.iter().any(|t| t.hit(origin, direction, 1e-4, 4.0));
            assert_eq!(bvh.hits_any(origin, direction, 1e-4, 4.0), expected, "ray {i}");
            hits += usize::from(expected);
        }
        assert!((10..190).contains(&hits), "{hits} of 200 rays hit");
    }
}
