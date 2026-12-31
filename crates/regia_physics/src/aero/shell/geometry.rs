// SPDX-License-Identifier: MPL-2.0
//! Lines through a triangle soup: crossings that agree on shared edges, winding along a line, and
//! a bounding-volume tree for lines in any direction.

use std::cmp::Ordering;

use glam::DVec3;
use regia_core::math::Vec3;

/// Triangles per tree leaf.
const LEAF: usize = 4;

/// Total order of vertices by x, then y, then z.
pub(super) fn vertex_order(a: Vec3, b: Vec3) -> Ordering {
    a.x.total_cmp(&b.x)
        .then_with(|| a.y.total_cmp(&b.y))
        .then_with(|| a.z.total_cmp(&b.z))
}

/// Index of the largest component of a unit vector. A later axis must win by a margin, so normals
/// between two axes do not switch on rounding.
pub(super) fn dominant_axis(n: DVec3) -> usize {
    let size = n.abs();
    let mut best = 0;
    for axis in 1..3 {
        if size[axis] > size[best] + 1e-3 {
            best = axis;
        }
    }
    best
}

/// A triangle prepared for the scan.
pub(super) struct Triangle {
    pub vertices: [DVec3; 3],
    /// Unit normal by the winding: out of the part.
    pub normal: DVec3,
    pub area: f64,
    /// The lattice axis this triangle is sampled along.
    pub axis: usize,
}

impl Triangle {
    pub fn new(vertices: [Vec3; 3]) -> Self {
        let vertices = vertices.map(|v| v.as_dvec3());
        let [a, b, c] = vertices;
        let cross = (b - a).cross(c - a);
        let length = cross.length();
        let normal = cross / length;
        Self {
            vertices,
            normal,
            area: length * 0.5,
            axis: dominant_axis(normal),
        }
    }

    pub fn centroid(&self) -> DVec3 {
        (self.vertices[0] + self.vertices[1] + self.vertices[2]) / 3.0
    }
}

/// Twice the signed area of `a`, `b`, `point` and its sign. The endpoints are used in one fixed
/// order, so two triangles sharing the edge get exactly opposite values. A point on the edge
/// counts as moved by (ε, ε²) times the signs in `shift`, so it falls on one side for both.
fn edge(a: [f64; 2], b: [f64; 2], point: [f64; 2], shift: [f64; 2]) -> (f64, i32) {
    let flipped = a[0] > b[0] || (a[0] == b[0] && a[1] > b[1]);
    let (from, to) = if flipped { (b, a) } else { (a, b) };
    let (dx, dy) = (to[0] - from[0], to[1] - from[1]);
    let value = dx * (point[1] - from[1]) - dy * (point[0] - from[0]);
    // On the edge the shift decides: its first part unless the edge runs along it.
    let (first, second) = (-dy * shift[0], dx * shift[1]);
    let sign = if value > 0.0 || (value == 0.0 && (first > 0.0 || (first == 0.0 && second > 0.0))) {
        1
    } else if value < 0.0 || first < 0.0 || second < 0.0 {
        -1
    } else {
        0
    };
    if flipped { (-value, -sign) } else { (value, sign) }
}

/// The signs of the shift that decides a line on an edge: away from `middle` on both axes, so the
/// mirrored line of the mirrored body goes to the mirrored side. A line through the middle is its
/// own mirror image and goes the same way in both; it is still shifted, because a line that is
/// left on an edge would miss both of its triangles.
pub(super) fn shift_from(middle: [f64; 2], point: [f64; 2]) -> [f64; 2] {
    [0, 1].map(|axis| if point[axis] < middle[axis] { -1.0 } else { 1.0 })
}

/// Where a line crosses a triangle given in the line's frame: `flat` is across the line, `along`
/// is along it, and the line passes through `point`. `shift` holds the signs of the shift that
/// decides a line on an edge. Returns the position along the line and the change of winding there
/// (+1 going in, −1 going out).
pub(super) fn cross_triangle(
    flat: [[f64; 2]; 3],
    along: [f64; 3],
    point: [f64; 2],
    shift: [f64; 2],
) -> Option<(f64, i32)> {
    let (c, side) = edge(flat[0], flat[1], point, shift);
    let (a, side_a) = edge(flat[1], flat[2], point, shift);
    let (b, side_b) = edge(flat[2], flat[0], point, shift);
    let sum = a + b + c;
    if side == 0 || side != side_a || side != side_b || sum == 0.0 {
        return None;
    }
    // Written from one corner so a face across the line gives its exact coordinate.
    let t = along[0] + (b * (along[1] - along[0]) + c * (along[2] - along[0])) / sum;
    Some((t, -side))
}

/// One crossing of a line with a triangle.
#[derive(Clone, Copy)]
pub(super) struct Crossing {
    pub t: f64,
    pub triangle: u32,
    /// Change of the winding number.
    pub turn: i32,
}

/// Crossings at one place on a line, with the winding on both sides.
#[derive(Clone, Copy)]
pub(super) struct Group {
    pub first: f64,
    pub last: f64,
    pub start: usize,
    pub end: usize,
    pub before: i32,
    pub after: i32,
}

/// Sorts one line's crossings and joins those within `tolerance` into groups. `offset` is added to
/// the stored crossing positions. Returns false when the winding does not return to zero, which
/// means that the line cannot be trusted.
pub(super) fn group_crossings(
    crossings: &mut [Crossing],
    offset: usize,
    tolerance: f64,
    groups: &mut Vec<Group>,
) -> bool {
    crossings.sort_unstable_by(|a, b| a.t.total_cmp(&b.t).then(a.triangle.cmp(&b.triangle)));
    let begin = groups.len();
    let mut winding = 0;
    for (i, crossing) in crossings.iter().enumerate() {
        match groups[begin..].last_mut() {
            Some(group) if crossing.t - group.first <= tolerance => {
                group.last = crossing.t;
                group.end = offset + i + 1;
                group.after += crossing.turn;
            }
            _ => groups.push(Group {
                first: crossing.t,
                last: crossing.t,
                start: offset + i,
                end: offset + i + 1,
                before: winding,
                after: winding + crossing.turn,
            }),
        }
        winding += crossing.turn;
    }
    if winding != 0 {
        groups.truncate(begin);
    }
    winding == 0
}

struct Node {
    /// Box center `(min + max) * 0.5`.
    center: DVec3,
    /// Box half-extents `(max - min) * 0.5 + margin`.
    half: DVec3,
    /// First child (the second follows it) or first entry of `leaves`.
    first: u32,
    /// Triangles in a leaf; zero for an inner node.
    count: u32,
}

/// A bounding-volume tree over triangles.
pub(super) struct Tree {
    nodes: Vec<Node>,
    /// Leaf triangle indices paired with their vertices in leaf order for contiguous traversal.
    leaves: Vec<(u32, [DVec3; 3])>,
}

impl Tree {
    /// Builds by splitting at the middle triangle along the longest axis of the centroids.
    pub fn new(triangles: &[Triangle], diagonal: f64) -> Self {
        let margin = DVec3::splat(diagonal * 1e-9);
        let centroids: Vec<DVec3> = triangles.iter().map(Triangle::centroid).collect();
        let mut order: Vec<u32> = (0..triangles.len() as u32).collect();
        let mut nodes = vec![Node {
            center: DVec3::ZERO,
            half: DVec3::ZERO,
            first: 0,
            count: 0,
        }];
        let mut pending = vec![(0_usize, 0_usize, order.len())];
        while let Some((node, start, end)) = pending.pop() {
            let (mut min, mut max) = (DVec3::INFINITY, DVec3::NEG_INFINITY);
            let (mut low, mut high) = (min, max);
            for &index in &order[start..end] {
                for vertex in triangles[index as usize].vertices {
                    min = min.min(vertex);
                    max = max.max(vertex);
                }
                low = low.min(centroids[index as usize]);
                high = high.max(centroids[index as usize]);
            }
            nodes[node].center = (max + min) * 0.5;
            nodes[node].half = (max - min) * 0.5 + margin;
            if end - start <= LEAF {
                nodes[node].first = start as u32;
                nodes[node].count = (end - start) as u32;
                continue;
            }
            let size = high - low;
            let mut axis = 0;
            for other in 1..3 {
                if size[other] > size[axis] {
                    axis = other;
                }
            }
            let middle = start + (end - start) / 2;
            order[start..end].select_nth_unstable_by(middle - start, |&a, &b| {
                centroids[a as usize][axis]
                    .total_cmp(&centroids[b as usize][axis])
                    .then(a.cmp(&b))
            });
            let child = nodes.len();
            for _ in 0..2 {
                nodes.push(Node {
                    center: DVec3::ZERO,
                    half: DVec3::ZERO,
                    first: 0,
                    count: 0,
                });
            }
            nodes[node].first = child as u32;
            pending.push((child, start, middle));
            pending.push((child + 1, middle, end));
        }
        let leaves = order
            .into_iter()
            .map(|idx| (idx, triangles[idx as usize].vertices))
            .collect();
        Self { nodes, leaves }
    }

    /// Collects every crossing of the whole line through `origin` along the unit vector
    /// `direction`, in no fixed order.
    pub fn crossings(&self, origin: DVec3, direction: DVec3, stack: &mut Vec<u32>, out: &mut Vec<Crossing>) {
        out.clear();
        // Two axes across the line with u × v = direction.
        let helper = if direction.x.abs() < 0.6 {
            DVec3::X
        } else {
            DVec3::Y
        };
        let u = helper.cross(direction).normalize();
        let v = direction.cross(u);
        let u_abs = u.abs();
        let v_abs = v.abs();
        let outward = origin - self.nodes[0].center;
        let shift = shift_from([0.0, 0.0], [outward.dot(u), outward.dot(v)]);
        stack.clear();
        stack.push(0);
        while let Some(index) = stack.pop() {
            let node = &self.nodes[index as usize];
            // The line misses the box when it passes the center farther out than the box reaches.
            let center = node.center - origin;
            if center.dot(u).abs() > node.half.dot(u_abs) || center.dot(v).abs() > node.half.dot(v_abs) {
                continue;
            }
            if node.count == 0 {
                stack.push(node.first);
                stack.push(node.first + 1);
                continue;
            }
            let first = node.first as usize;
            for &(triangle, verts) in &self.leaves[first..first + node.count as usize] {
                let corners = verts.map(|p| p - origin);
                let flat = corners.map(|p| [p.dot(u), p.dot(v)]);
                if (flat[0][0] > 0.0 && flat[1][0] > 0.0 && flat[2][0] > 0.0)
                    || (flat[0][0] < 0.0 && flat[1][0] < 0.0 && flat[2][0] < 0.0)
                    || (flat[0][1] > 0.0 && flat[1][1] > 0.0 && flat[2][1] > 0.0)
                    || (flat[0][1] < 0.0 && flat[1][1] < 0.0 && flat[2][1] < 0.0)
                {
                    continue;
                }
                let (c, side) = edge(flat[0], flat[1], [0.0, 0.0], shift);
                if side == 0 {
                    continue;
                }
                let (a, side_a) = edge(flat[1], flat[2], [0.0, 0.0], shift);
                if side != side_a {
                    continue;
                }
                let (b, side_b) = edge(flat[2], flat[0], [0.0, 0.0], shift);
                let sum = a + b + c;
                if side != side_b || sum == 0.0 {
                    continue;
                }
                let along = corners.map(|p| p.dot(direction));
                let t = along[0] + (b * (along[1] - along[0]) + c * (along[2] - along[0])) / sum;
                out.push(Crossing {
                    t,
                    triangle,
                    turn: -side,
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A line through a shared edge or a shared corner crosses the surface exactly once.
    #[test]
    fn shared_edges_and_corners_cross_once() {
        let ring = [
            [1.0, 0.0],
            [1.0, 1.0],
            [0.0, 1.0],
            [-1.0, 1.0],
            [-1.0, 0.0],
            [-1.0, -1.0],
            [0.0, -1.0],
            [1.0, -1.0],
        ];
        for point in [
            [0.0, 0.0],
            [0.5, 0.0],
            [0.5, 0.5],
            [0.0, 0.25],
            [-0.25, 0.25],
            [-0.5, -0.5],
        ] {
            let hits = (0..8)
                .filter(|&i| {
                    cross_triangle(
                        [[0.0, 0.0], ring[i], ring[(i + 1) % 8]],
                        [0.0; 3],
                        point,
                        [1.0, 1.0],
                    )
                    .is_some()
                })
                .count();
            assert_eq!(hits, 1, "{point:?}");
        }
    }

    #[test]
    fn crossing_position_and_turn() {
        let flat = [[0.0, 0.0], [4.0, 0.0], [0.0, 4.0]];
        let (t, turn) = cross_triangle(flat, [1.0, 5.0, 9.0], [1.0, 1.0], [1.0, 1.0]).expect("inside");
        // Counter-clockwise across the line: the normal points along it, so the line goes out.
        assert_eq!(turn, -1);
        assert!((t - 4.0).abs() < 1e-12, "{t}");
        assert!(cross_triangle(flat, [0.0; 3], [3.0, 3.0], [1.0, 1.0]).is_none());
    }

    /// A line on an edge of the mirrored triangle, shifted the mirrored way, hits exactly when the
    /// line on the edge of the triangle does.
    #[test]
    fn a_line_on_an_edge_goes_to_the_mirrored_side_in_the_mirror() {
        let triangles = [
            [[0.0, 0.0], [2.0, 2.0], [0.0, 2.0]],
            [[0.0, 0.0], [2.0, 0.0], [2.0, 2.0]],
            [[0.0, 0.0], [2.0, 0.0], [0.0, 2.0]],
        ];
        for (triangle, middle) in triangles
            .into_iter()
            .flat_map(|t| [[0.25, 0.6], [1.1, 0.75], [1.2, 1.3]].map(|m| (t, m)))
        {
            for point in [
                [1.0, 1.0],
                [1.0, 0.0],
                [0.0, 1.0],
                [0.5, 0.5],
                [0.5, 1.5],
                [1.0, 2.0],
            ] {
                let hit = cross_triangle(triangle, [0.0; 3], point, shift_from(middle, point));
                for axis in 0..2 {
                    let mirror = |mut p: [f64; 2]| {
                        p[axis] = -p[axis];
                        p
                    };
                    let mirrored = cross_triangle(
                        triangle.map(mirror),
                        [0.0; 3],
                        mirror(point),
                        shift_from(mirror(middle), mirror(point)),
                    );
                    assert_eq!(hit.is_some(), mirrored.is_some(), "{triangle:?} {point:?} {axis}");
                }
            }
        }
    }
}
