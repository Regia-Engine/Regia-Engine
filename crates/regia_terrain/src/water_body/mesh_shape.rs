// SPDX-License-Identifier: MPL-2.0
//! Water bodies shaped by an imported triangle mesh ([`super::WaterShape::Mesh`], ADR-14610): a
//! river ribbon modeled in a DCC tool, a cave pool, a set of disconnected puddles, a surface with
//! holes, or a surface a game displaces each tick.
//!
//! The mesh is stored in world space on the component, so every query stays a pure function of the
//! body with no asset lookup. A point is on the water when its plan projection `(x, z)` lies in a
//! triangle's plan projection (edges included); triangles with no area in plan (vertical walls)
//! never hold a point. Where triangles overlap in plan the highest one answers: the surface seen
//! from above. Height, flow and depth are interpolated with the barycentric weights of the plan
//! projection (Ericson, *Real-Time Collision Detection*, § 3.4).
//!
//! The scan is linear over the triangles with a box reject per triangle and allocates nothing, so
//! a query costs about 20 flops per triangle near the point. [`MAX_MESH_TRIANGLES`] bounds it.

use regia_app::prelude::*;
use regia_core::glam::{Mat4, Vec3};
use serde::{Deserialize, Serialize};

use super::{MAX_FLOW_SPEED, WaterBodyError};

/// Most vertices one mesh water body holds.
pub const MAX_MESH_VERTICES: usize = 65_536;

/// Most triangles one mesh water body holds. A query scans every triangle whose plan box holds the
/// point, so the cap bounds a query's worst case.
pub const MAX_MESH_TRIANGLES: usize = 65_536;

/// Smallest plan area (m²) a triangle needs to hold a point; thinner triangles are walls.
pub const MIN_PLAN_AREA: f32 = 1.0e-8;

/// One vertex of a mesh water body.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, Reflect)]
pub struct WaterMeshVertex {
    /// World position of the water surface at this vertex (m); y is the surface height.
    pub position: [f32; 3],
    /// Surface drift (m/s) along world x and z at this vertex; zero for still water.
    #[serde(default)]
    pub flow: [f32; 2],
    /// Water depth under this vertex (m). A point reports a depth when all three corners of its
    /// triangle carry one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub depth: Option<f32>,
}

impl WaterMeshVertex {
    /// A still vertex with no depth at `position`.
    #[must_use]
    pub const fn at(position: [f32; 3]) -> Self {
        Self {
            position,
            flow: [0.0, 0.0],
            depth: None,
        }
    }

    /// This vertex moved by `transform`: the position as a point, the flow as a direction (so a
    /// rotation turns it and a scale stretches it), the depth unchanged.
    #[must_use]
    pub fn transformed(self, transform: &Mat4) -> Self {
        let p = transform.transform_point3(Vec3::from_array(self.position));
        let f = transform.transform_vector3(Vec3::new(self.flow[0], 0.0, self.flow[1]));
        Self {
            position: p.to_array(),
            flow: [f.x, f.z],
            depth: self.depth,
        }
    }
}

/// The water of a mesh body at one point ([`sample`]).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MeshSample {
    /// Surface height (m).
    pub height: f32,
    /// Unit normal of the answering triangle, facing up.
    pub normal: [f32; 3],
    /// Surface drift (m/s) along x and z.
    pub flow: [f32; 2],
    /// Depth (m) when the triangle's three corners carry one.
    pub depth: Option<f32>,
}

/// Signed plan area (twice the area) of the triangle `a, b, c` in `(x, z)`.
fn plan_cross(a: [f32; 3], b: [f32; 3], c: [f32; 3]) -> f32 {
    (b[0] - a[0]) * (c[2] - a[2]) - (b[2] - a[2]) * (c[0] - a[0])
}

/// Checks the mesh: finite values, whole triangles, indices in range, flow and depth in range,
/// within the caps, and at least one triangle with area in plan.
///
/// # Errors
///
/// The first problem found.
pub fn validate_mesh(vertices: &[WaterMeshVertex], indices: &[u32]) -> Result<(), WaterBodyError> {
    if vertices.len() > MAX_MESH_VERTICES {
        return Err(WaterBodyError::MeshTooLarge {
            what: "vertices",
            got: vertices.len(),
            max: MAX_MESH_VERTICES,
        });
    }
    if !indices.len().is_multiple_of(3) {
        return Err(WaterBodyError::MeshIndices(
            "the index count is not a multiple of 3",
        ));
    }
    let triangles = indices.len() / 3;
    if triangles > MAX_MESH_TRIANGLES {
        return Err(WaterBodyError::MeshTooLarge {
            what: "triangles",
            got: triangles,
            max: MAX_MESH_TRIANGLES,
        });
    }
    for v in vertices {
        super::finite3("mesh.position", v.position)?;
        for f in v.flow {
            super::range("mesh.flow", f, -MAX_FLOW_SPEED, MAX_FLOW_SPEED)?;
        }
        if let Some(depth) = v.depth {
            super::range("mesh.depth", depth, 0.0, 1_000.0)?;
        }
    }
    if indices.iter().any(|&i| i as usize >= vertices.len()) {
        return Err(WaterBodyError::MeshIndices("an index is past the last vertex"));
    }
    let any_area = indices.as_chunks::<3>().0.iter().any(|t| {
        let [a, b, c] = t.map(|i| vertices[i as usize].position);
        plan_cross(a, b, c).abs() * 0.5 > MIN_PLAN_AREA
    });
    if !any_area {
        return Err(WaterBodyError::MeshDegenerate("no triangle has area in plan"));
    }
    Ok(())
}

/// The water at world `(x, z)`: the highest triangle whose plan projection holds the point, or
/// `None` off the mesh or for a non-finite point. Allocation-free. An index past the vertices
/// skips its triangle.
#[must_use]
pub fn sample(vertices: &[WaterMeshVertex], indices: &[u32], x: f32, z: f32) -> Option<MeshSample> {
    // Every comparison against NaN is false, so a NaN point would pass the box reject and the
    // barycentric test and answer a NaN height.
    if !(x.is_finite() && z.is_finite()) {
        return None;
    }
    let mut best: Option<MeshSample> = None;
    for t in indices.as_chunks::<3>().0 {
        let (Some(va), Some(vb), Some(vc)) = (
            vertices.get(t[0] as usize),
            vertices.get(t[1] as usize),
            vertices.get(t[2] as usize),
        ) else {
            continue;
        };
        let (a, b, c) = (va.position, vb.position, vc.position);
        if x < a[0].min(b[0]).min(c[0])
            || x > a[0].max(b[0]).max(c[0])
            || z < a[2].min(b[2]).min(c[2])
            || z > a[2].max(b[2]).max(c[2])
        {
            continue;
        }
        let area = plan_cross(a, b, c);
        if area.abs() * 0.5 <= MIN_PLAN_AREA {
            continue;
        }
        let p = [x, 0.0, z];
        // Barycentric weights of the plan projection; edges count as inside.
        let wa = plan_cross(p, b, c) / area;
        let wb = plan_cross(a, p, c) / area;
        let wc = 1.0 - wa - wb;
        let eps = -1.0e-6;
        if wa < eps || wb < eps || wc < eps {
            continue;
        }
        let height = wa * a[1] + wb * b[1] + wc * c[1];
        if best.is_some_and(|s| s.height >= height) {
            continue;
        }
        let e1 = Vec3::from_array(b) - Vec3::from_array(a);
        let e2 = Vec3::from_array(c) - Vec3::from_array(a);
        let mut n = e1.cross(e2).normalize_or_zero();
        if n.y < 0.0 {
            n = -n;
        }
        let depth = match (va.depth, vb.depth, vc.depth) {
            (Some(da), Some(db), Some(dc)) => Some(wa * da + wb * db + wc * dc),
            _ => None,
        };
        best = Some(MeshSample {
            height,
            normal: if n.y > 0.0 { n.to_array() } else { [0.0, 1.0, 0.0] },
            flow: [
                wa * va.flow[0] + wb * vb.flow[0] + wc * vc.flow[0],
                wa * va.flow[1] + wb * vb.flow[1] + wc * vc.flow[1],
            ],
            depth,
        });
    }
    best
}

/// Where a ray first meets the surface [`sample`] answers: `(distance, from_below)` for the
/// nearest crossing at a distance in `[0, max_distance]`, or `None`.
///
/// `dir` must be unit length. Each triangle with area in plan is intersected exactly as a plane
/// (Ericson, *Real-Time Collision Detection*, § 5.3.6), and the crossing counts when its plan
/// projection lies in the triangle (the same edge rule as [`sample`]) and no higher triangle
/// covers that point, so a ray only meets the top sheet. A ray parallel to a triangle never
/// meets it, and the gap between two pieces at different heights is not a wall. `from_below` is
/// set when the ray climbs through the surface. One pass over the triangles, allocation-free.
#[must_use]
pub fn raycast(
    vertices: &[WaterMeshVertex],
    indices: &[u32],
    origin: [f32; 3],
    dir: [f32; 3],
    max_distance: f32,
) -> Option<(f32, bool)> {
    raycast_wet(vertices, indices, origin, dir, max_distance, |_| true)
}

/// Reject dry intersections before taking the nearest, so a ray can reach a second wet sheet.
pub(super) fn raycast_wet(
    vertices: &[WaterMeshVertex],
    indices: &[u32],
    origin: [f32; 3],
    dir: [f32; 3],
    max_distance: f32,
    wet: impl Fn(Vec3) -> bool,
) -> Option<(f32, bool)> {
    if !(origin.iter().chain(&dir).all(|c| c.is_finite()) && max_distance >= 0.0) {
        return None;
    }
    let o = Vec3::from_array(origin);
    let d = Vec3::from_array(dir);
    let mut best: Option<(f32, bool)> = None;
    for t in indices.as_chunks::<3>().0 {
        let (Some(va), Some(vb), Some(vc)) = (
            vertices.get(t[0] as usize),
            vertices.get(t[1] as usize),
            vertices.get(t[2] as usize),
        ) else {
            continue;
        };
        let (a, b, c) = (va.position, vb.position, vc.position);
        let area = plan_cross(a, b, c);
        if area.abs() * 0.5 <= MIN_PLAN_AREA {
            continue;
        }
        let pa = Vec3::from_array(a);
        let mut n = (Vec3::from_array(b) - pa)
            .cross(Vec3::from_array(c) - pa)
            .normalize_or_zero();
        if n.y < 0.0 {
            n = -n;
        }
        let denom = n.dot(d);
        if denom.abs() <= 1.0e-7 {
            continue;
        }
        let hit_t = n.dot(pa - o) / denom;
        let limit = best.map_or(max_distance, |(bt, _)| bt);
        if !(hit_t >= 0.0 && hit_t <= limit) {
            continue;
        }
        let p = o + d * hit_t;
        let q = [p.x, 0.0, p.z];
        let wa = plan_cross(q, b, c) / area;
        let wb = plan_cross(a, q, c) / area;
        let wc = 1.0 - wa - wb;
        let eps = -1.0e-6;
        if wa < eps || wb < eps || wc < eps || !wet(p) {
            continue;
        }
        // Only the top sheet: a triangle higher over this point hides the crossing. The
        // tolerance absorbs the rounding between the plane hit and the barycentric height.
        let tol = 1.0e-5 * (1.0 + p.x.abs().max(p.y.abs()).max(p.z.abs()));
        if sample(vertices, indices, p.x, p.z).is_some_and(|top| top.height > p.y + tol) {
            continue;
        }
        best = Some((hit_t, denom > 0.0));
    }
    best
}

/// The box of the referenced vertices: min and max x, y, z (m); `None` for an empty mesh.
#[must_use]
pub fn mesh_bounds(vertices: &[WaterMeshVertex], indices: &[u32]) -> Option<([f32; 3], [f32; 3])> {
    let mut lo = [f32::INFINITY; 3];
    let mut hi = [f32::NEG_INFINITY; 3];
    for v in indices.iter().filter_map(|&i| vertices.get(i as usize)) {
        for ((l, h), c) in lo.iter_mut().zip(&mut hi).zip(v.position) {
            *l = l.min(c);
            *h = h.max(c);
        }
    }
    lo[0].is_finite().then_some((lo, hi))
}

/// Total plan area (m²) of the triangles; overlapping triangles count twice.
#[must_use]
pub fn mesh_plan_area(vertices: &[WaterMeshVertex], indices: &[u32]) -> f32 {
    indices
        .as_chunks::<3>()
        .0
        .iter()
        .filter_map(|t| {
            let a = vertices.get(t[0] as usize)?.position;
            let b = vertices.get(t[1] as usize)?.position;
            let c = vertices.get(t[2] as usize)?.position;
            Some(plan_cross(a, b, c).abs() * 0.5)
        })
        .sum()
}

/// Longest 3D boundary of a mesh, with a flag for a closed loop. Coincident seams
/// cancel even with split vertices or inconsistent winding. Index order breaks ties.
#[must_use]
pub fn primary_boundary(vertices: &[WaterMeshVertex], indices: &[u32]) -> Option<(Vec<[f32; 3]>, bool)> {
    use std::collections::HashMap;

    let _span = tracing::debug_span!("water_mesh_boundary").entered();
    let mut ids = HashMap::new();
    let mut positions = Vec::new();
    let mut intern = |p: [f32; 3]| {
        let key = p.map(|x| if x == 0.0 { 0 } else { x.to_bits() });
        *ids.entry(key).or_insert_with(|| {
            positions.push(p);
            positions.len() - 1
        })
    };
    let mut edges = HashMap::new();
    for &[a, b, c] in indices.as_chunks::<3>().0 {
        let [Some(a), Some(b), Some(c)] = [a, b, c].map(|i| vertices.get(i as usize).map(|v| v.position))
        else {
            continue;
        };
        let area = plan_cross(a, b, c);
        if !area.is_finite() || area.abs() * 0.5 <= MIN_PLAN_AREA {
            continue;
        }
        let [a, b, c] = if area > 0.0 { [a, b, c] } else { [a, c, b] }.map(&mut intern);
        for (u, v) in [(a, b), (b, c), (c, a)] {
            edges
                .entry((u.min(v), u.max(v)))
                .and_modify(|edge| *edge = None)
                .or_insert(Some((u, v)));
        }
    }
    // Sort the remaining outgoing edges so the hash table seed cannot change the walk.
    let mut next = vec![Vec::new(); positions.len()];
    for (u, v) in edges.into_values().flatten() {
        next[u].push(v);
    }
    for out in &mut next {
        out.sort_unstable_by(|a, b| b.cmp(a));
    }
    let mut longest = 0.0;
    let mut primary = None;
    for start in 0..next.len() {
        while !next[start].is_empty() {
            let mut at = start;
            let mut line = vec![positions[start]];
            let mut length = 0.0;
            while let Some(to) = next[at].pop() {
                length += Vec3::from_array(positions[at]).distance(Vec3::from_array(positions[to]));
                at = to;
                if at == start {
                    break;
                }
                line.push(positions[at]);
            }
            if length > longest {
                longest = length;
                primary = Some((line, at == start));
            }
        }
    }
    primary
}

#[cfg(test)]
mod tests {
    use super::*;

    fn square() -> (Vec<WaterMeshVertex>, Vec<u32>) {
        let v = [[0.0, 0.0], [2.0, 0.0], [2.0, 2.0], [0.0, 2.0]]
            .map(|[x, z]| WaterMeshVertex::at([x, x * 0.5, z]))
            .to_vec();
        (v, vec![0, 1, 2, 0, 2, 3])
    }

    #[test]
    fn sample_interpolates_height_and_rejects_outside() {
        let (v, i) = square();
        let s = sample(&v, &i, 1.0, 1.5);
        assert!(s.is_some_and(|s| (s.height - 0.5).abs() < 1.0e-6), "{s:?}");
        // Edges and corners are inside.
        assert!(sample(&v, &i, 2.0, 2.0).is_some());
        assert!(sample(&v, &i, 0.0, 1.0).is_some());
        assert!(sample(&v, &i, 2.001, 1.0).is_none());
        assert!(sample(&v, &i, -0.5, -0.5).is_none());
    }

    #[test]
    fn non_finite_points_are_off_the_mesh() {
        let (v, i) = square();
        for (x, z) in [
            (f32::NAN, 1.0),
            (1.0, f32::NAN),
            (f32::INFINITY, 1.0),
            (1.0, f32::NEG_INFINITY),
        ] {
            assert_eq!(sample(&v, &i, x, z), None, "({x}, {z})");
        }
    }

    #[test]
    fn overlapping_triangles_answer_the_highest() {
        let (mut v, mut i) = square();
        let base = v.len() as u32;
        v.extend([[0.0, 0.0], [2.0, 0.0], [0.0, 2.0]].map(|[x, z]| WaterMeshVertex::at([x, 3.0, z])));
        i.extend([base, base + 1, base + 2]);
        assert!(sample(&v, &i, 0.5, 0.5).is_some_and(|s| s.height == 3.0));
        assert!(sample(&v, &i, 1.8, 1.8).is_some_and(|s| s.height < 1.0));
    }

    #[test]
    fn depth_needs_all_three_corners() {
        let (mut v, i) = square();
        v[0].depth = Some(1.0);
        v[1].depth = Some(1.0);
        v[2].depth = Some(3.0);
        // Triangle 0-1-2 has depths; 0-2-3 does not.
        assert!(sample(&v, &i, 1.9, 0.1).is_some_and(|s| s.depth.is_some()));
        assert!(sample(&v, &i, 0.1, 1.9).is_some_and(|s| s.depth.is_none()));
    }

    #[test]
    fn raycast_meets_the_plane_of_the_triangle_exactly() {
        let (v, i) = square();
        // Straight down onto the slope y = x / 2 at x = 1.
        let hit = raycast(&v, &i, [1.0, 5.0, 1.0], [0.0, -1.0, 0.0], 10.0);
        assert!(
            hit.is_some_and(|(t, up)| (t - 4.5).abs() < 1.0e-5 && !up),
            "{hit:?}"
        );
        // Up from below, and out of reach.
        let hit = raycast(&v, &i, [1.0, -2.0, 1.0], [0.0, 1.0, 0.0], 10.0);
        assert!(
            hit.is_some_and(|(t, up)| (t - 2.5).abs() < 1.0e-5 && up),
            "{hit:?}"
        );
        assert_eq!(raycast(&v, &i, [1.0, 5.0, 1.0], [0.0, -1.0, 0.0], 4.0), None);
        // Off the mesh, and away from it.
        assert_eq!(raycast(&v, &i, [3.0, 5.0, 1.0], [0.0, -1.0, 0.0], 10.0), None);
        assert_eq!(raycast(&v, &i, [1.0, 5.0, 1.0], [0.0, 1.0, 0.0], 10.0), None);
        assert_eq!(
            raycast(&v, &i, [f32::NAN, 5.0, 1.0], [0.0, -1.0, 0.0], 10.0),
            None
        );
    }

    #[test]
    fn raycast_skips_a_sheet_hidden_under_a_higher_one() {
        let (mut v, mut i) = square();
        let base = v.len() as u32;
        v.extend([[0.0, 0.0], [2.0, 0.0], [0.0, 2.0]].map(|[x, z]| WaterMeshVertex::at([x, 3.0, z])));
        i.extend([base, base + 1, base + 2]);
        // From below, the slope at 0.25 is hidden under the sheet at 3, which is what `sample` answers.
        let hit = raycast(&v, &i, [0.5, -1.0, 0.5], [0.0, 1.0, 0.0], 10.0);
        assert!(
            hit.is_some_and(|(t, up)| (t - 4.0).abs() < 1.0e-5 && up),
            "{hit:?}"
        );
    }

    #[test]
    fn transform_moves_positions_and_turns_flow() {
        let v = WaterMeshVertex {
            position: [1.0, 0.0, 0.0],
            flow: [1.0, 0.0],
            depth: Some(2.0),
        };
        let quarter = Mat4::from_rotation_y(std::f32::consts::FRAC_PI_2);
        let t = v.transformed(&(Mat4::from_translation(Vec3::new(0.0, 4.0, 0.0)) * quarter));
        assert!((t.position[1] - 4.0).abs() < 1.0e-6 && (t.position[2] + 1.0).abs() < 1.0e-6);
        assert!(t.flow[0].abs() < 1.0e-6 && (t.flow[1] + 1.0).abs() < 1.0e-6);
        assert_eq!(t.depth, Some(2.0));
    }

    #[test]
    fn bounds_and_area() {
        let (v, i) = square();
        assert_eq!(mesh_bounds(&v, &i), Some(([0.0, 0.0, 0.0], [2.0, 1.0, 2.0])));
        assert!((mesh_plan_area(&v, &i) - 4.0).abs() < 1.0e-6);
        assert_eq!(mesh_bounds(&v, &[]), None);
    }
}
