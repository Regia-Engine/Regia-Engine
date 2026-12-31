// SPDX-License-Identifier: MIT
// Portions ported from Box3D (https://github.com/erincatto/box3d, commit
// c49bcc63b0a4adabab43042cdcafd6cf9d5cedf3), src/distance.c and the query types of
// include/box3d/types.h. SPDX-FileCopyrightText: 2026 Erin Catto. SPDX-License-Identifier: MIT
//
// Permission is hereby granted, free of charge, to any person obtaining a copy of this software
// and associated documentation files (the "Software"), to deal in the Software without
// restriction, including without limitation the rights to use, copy, modify, merge, publish,
// distribute, sublicense, and/or sell copies of the Software, and to permit persons to whom the
// Software is furnished to do so, subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all copies or
// substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING
// BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND
// NONINFRINGEMENT. IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM,
// DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
// OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.
//
// ADR-14217. Mark: adapt. Ported: b3GetProxySupport, b3GetPointSupport, the GJK simplex solver
// (b3SolveSimplex2/3/4, b3GetMetric, b3WriteCache, b3ComputeWitnessPoints), b3ShapeDistance,
// b3ShapeCast, b3GetSweepTransform, b3GetFinalSweepTransform and b3TimeOfImpact with its
// separation functions (b3UniqueCount, b3CheckFastEdges, b3MakeSeparationFunction,
// b3FindMinSeparation, b3EvaluateSeparation, b3ForceFixedAxis). Named issues, none of which moves
// a bit: a proxy borrows a point slice instead of a pointer plus count; the debug simplex array
// is an optional slice; support functions return `usize` indices; witness points and the
// min-separation indices come back as tuples instead of out parameters; the simplex region
// reductions share private helpers (same operations and order); `b3MulMV(b3Transpose(m), v)` is a
// private `transpose` then `mul_mv`; the separation function borrows the proxies; the time of
// impact hit-point block is a closure; the shape cast's non-unit-normal log is a `tracing` debug
// event; the null triangle index is a private constant.

//! GJK distance, the simplex cache, linear shape cast and conservative time of impact.

use super::vec_math::{
    FLT_EPSILON, FLT_MAX, FLT_MIN, LINEAR_SLOP, Matrix3, Quaternion, Transform, Vec3, abs_f, blend2, blend3,
    cross, distance, dot, inv_mul_transforms, inv_rotate_vector, is_normalized, length, length_squared, lerp,
    make_matrix_from_quat, max_f, mul_add, mul_mv, nlerp, normalize, rotate_vector, scalar_triple_product,
    transform_point,
};

/// A convex point cloud with an external radius (`b3ShapeProxy`). At most
/// [`super::vec_math::MAX_SHAPE_CAST_POINTS`] points.
#[derive(Clone, Copy, Debug)]
pub struct ShapeProxy<'a> {
    /// The points.
    pub points: &'a [Vec3],
    /// The external radius.
    pub radius: f32,
}

impl<'a> ShapeProxy<'a> {
    /// A proxy over `points` with `radius`.
    pub fn new(points: &'a [Vec3], radius: f32) -> Self {
        debug_assert!(!points.is_empty() && points.len() <= super::vec_math::MAX_SHAPE_CAST_POINTS);
        Self { points, radius }
    }
}

/// Warm-start cache for GJK (`b3SimplexCache`). Zero it for the first call.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SimplexCache {
    /// Length, area or volume of the cached simplex, to detect a stale cache.
    pub metric: f32,
    /// Number of cached vertices.
    pub count: u16,
    /// Vertex indices on A.
    pub index_a: [u8; 4],
    /// Vertex indices on B.
    pub index_b: [u8; 4],
}

/// Input for [`shape_distance`] (`b3DistanceInput`).
#[derive(Clone, Copy, Debug)]
pub struct DistanceInput<'a> {
    /// Shape A, in frame A.
    pub proxy_a: ShapeProxy<'a>,
    /// Shape B, in frame B.
    pub proxy_b: ShapeProxy<'a>,
    /// Frame B in frame A.
    pub transform: Transform,
    /// Whether the radii count.
    pub use_radii: bool,
}

/// Output of [`shape_distance`] (`b3DistanceOutput`), in frame A.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct DistanceOutput {
    /// Closest point on A.
    pub point_a: Vec3,
    /// Closest point on B.
    pub point_b: Vec3,
    /// Unit normal from A to B; invalid when `distance` is zero.
    pub normal: Vec3,
    /// The distance; zero when overlapped.
    pub distance: f32,
    /// GJK iterations used.
    pub iterations: i32,
    /// Simplexes written to the debug array.
    pub simplex_count: i32,
}

/// A GJK simplex vertex (`b3SimplexVertex`).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SimplexVertex {
    /// Support point on A.
    pub w_a: Vec3,
    /// Support point on B.
    pub w_b: Vec3,
    /// `w_b - w_a`.
    pub w: Vec3,
    /// Barycentric coordinate.
    pub a: f32,
    /// Index of `w_a`.
    pub index_a: i32,
    /// Index of `w_b`.
    pub index_b: i32,
}

/// A GJK simplex (`b3Simplex`).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Simplex {
    /// The vertices; the first `count` are valid.
    pub vertices: [SimplexVertex; 4],
    /// Valid vertex count.
    pub count: i32,
}

/// Input for [`shape_cast`] (`b3ShapeCastPairInput`).
#[derive(Clone, Copy, Debug)]
pub struct ShapeCastPairInput<'a> {
    /// Shape A, fixed.
    pub proxy_a: ShapeProxy<'a>,
    /// Shape B, moving.
    pub proxy_b: ShapeProxy<'a>,
    /// Frame B in frame A.
    pub transform: Transform,
    /// Translation of B in frame A.
    pub translation_b: Vec3,
    /// Fraction of the translation to consider, typically 1.
    pub max_fraction: f32,
    /// Lets rounded shapes that already touch move slightly closer.
    pub can_encroach: bool,
}

/// A cast result (`b3CastOutput`).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CastOutput {
    /// Surface normal at the hit.
    pub normal: Vec3,
    /// Hit point.
    pub point: Vec3,
    /// Fraction of the translation at the hit.
    pub fraction: f32,
    /// Iterations used.
    pub iterations: i32,
    /// Mesh or height-field triangle hit.
    pub triangle_index: i32,
    /// Compound child hit.
    pub child_index: i32,
    /// Material index, -1 for none.
    pub material_index: i32,
    /// Whether the cast hit.
    pub hit: bool,
}

/// The motion of a body over a step for time of impact (`b3Sweep`).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Sweep {
    /// Center of mass in the body frame.
    pub local_center: Vec3,
    /// Start center of mass, world.
    pub c1: Vec3,
    /// End center of mass, world.
    pub c2: Vec3,
    /// Start rotation.
    pub q1: Quaternion,
    /// End rotation.
    pub q2: Quaternion,
}

/// Input for [`time_of_impact`] (`b3TOIInput`).
#[derive(Clone, Copy, Debug)]
pub struct ToiInput<'a> {
    /// Shape A.
    pub proxy_a: ShapeProxy<'a>,
    /// Shape B.
    pub proxy_b: ShapeProxy<'a>,
    /// Motion of A.
    pub sweep_a: Sweep,
    /// Motion of B.
    pub sweep_b: Sweep,
    /// The sweep interval `[0, max_fraction]`.
    pub max_fraction: f32,
}

/// Time of impact outcome (`b3TOIState`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ToiState {
    /// Not computed.
    #[default]
    Unknown,
    /// The root finder failed.
    Failed,
    /// The shapes overlap at the start.
    Overlapped,
    /// A hit inside the interval.
    Hit,
    /// Separated over the whole interval.
    Separated,
}

/// Time of impact result (`b3TOIOutput`).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ToiOutput {
    /// The outcome.
    pub state: ToiState,
    /// Hit point, or a shared point when overlapped.
    pub point: Vec3,
    /// Hit normal; zero when overlapped.
    pub normal: Vec3,
    /// Sweep fraction of the hit; zero when overlapped.
    pub fraction: f32,
    /// Final distance; zero when overlapped.
    pub distance: f32,
    /// Outer iterations.
    pub distance_iterations: i32,
    /// Push-back iterations.
    pub push_back_iterations: i32,
    /// Root-finder iterations.
    pub root_iterations: i32,
    /// Whether the overlap fallback sphere was used.
    pub used_fallback: bool,
}

/// Most vertices in a GJK simplex.
const MAX_SIMPLEX_VERTICES: i32 = 4;

/// GJK iteration cap.
const MAX_GJK_ITERATIONS: i32 = 32;

/// Index value meaning none (`B3_NULL_INDEX`).
const NULL_INDEX: i32 = -1;

/// Index of the proxy point furthest along `axis` (`b3GetProxySupport`). The first point wins
/// ties; projections are taken relative to it for precision far from the origin.
pub fn get_proxy_support(proxy: &ShapeProxy<'_>, axis: Vec3) -> usize {
    get_point_support(proxy.points, axis)
}

/// Index of the point furthest along `axis` (`b3GetPointSupport`). The first point wins ties.
pub fn get_point_support(points: &[Vec3], axis: Vec3) -> usize {
    debug_assert!(!points.is_empty());
    let origin = points[0];
    let mut max_index = 0;
    let mut max_projection = 0.0f32;
    for (index, &point) in points.iter().enumerate().skip(1) {
        // Relative to the first point, which keeps the projections small.
        let projection = dot(axis, point - origin);
        if projection > max_projection {
            max_index = index;
            max_projection = projection;
        }
    }
    max_index
}

/// `transpose(m)` (`b3Transpose`).
#[inline]
fn transpose(m: Matrix3) -> Matrix3 {
    Matrix3 {
        cx: Vec3::new(m.cx.x, m.cy.x, m.cz.x),
        cy: Vec3::new(m.cx.y, m.cy.y, m.cz.y),
        cz: Vec3::new(m.cx.z, m.cy.z, m.cz.z),
    }
}

/// Unnormalized barycentric weights of the origin on edge `ab`; the last element is the divisor.
fn barycentric_coords_edge(a: Vec3, b: Vec3) -> [f32; 3] {
    let ab = b - a;
    let divisor = dot(ab, ab);
    [dot(b, ab), -dot(a, ab), divisor]
}

/// Unnormalized barycentric weights of the origin on triangle `abc`; the last element is the
/// divisor.
fn barycentric_coords_tri(a: Vec3, b: Vec3, c: Vec3) -> [f32; 4] {
    let ab = b - a;
    let ac = c - a;

    let b_x_c = cross(b, c);
    let c_x_a = cross(c, a);
    let a_x_b = cross(a, b);

    let ab_x_ac = cross(ab, ac);

    let divisor = dot(ab_x_ac, ab_x_ac);
    [
        dot(b_x_c, ab_x_ac),
        dot(c_x_a, ab_x_ac),
        dot(a_x_b, ab_x_ac),
        divisor,
    ]
}

/// Unnormalized barycentric weights of the origin in tetrahedron `abcd`; the last element is the
/// divisor, forced positive.
fn barycentric_coords_tet(a: Vec3, b: Vec3, c: Vec3, d: Vec3) -> [f32; 5] {
    let ab = b - a;
    let ac = c - a;
    let ad = d - a;

    let divisor = scalar_triple_product(ab, ac, ad);

    let sign = if divisor < 0.0 { -1.0 } else { 1.0 };
    [
        sign * scalar_triple_product(b, c, d),
        sign * scalar_triple_product(a, d, c),
        sign * scalar_triple_product(a, b, d),
        sign * scalar_triple_product(a, c, b),
        sign * divisor,
    ]
}

/// Length, area or volume of the simplex (`b3GetMetric`).
fn get_metric(simplex: &Simplex) -> f32 {
    let vertices = &simplex.vertices;
    match simplex.count {
        1 => 0.0,
        2 => distance(vertices[0].w, vertices[1].w),
        3 => {
            let a = vertices[0].w;
            let b = vertices[1].w;
            let c = vertices[2].w;
            length(cross(b - a, c - a)) / 2.0
        }
        4 => {
            let a = vertices[0].w;
            let b = vertices[1].w;
            let c = vertices[2].w;
            let d = vertices[3].w;
            scalar_triple_product(b - a, c - a, d - a) / 6.0
        }
        _ => {
            debug_assert!(false, "simplex count out of range");
            0.0
        }
    }
}

/// Stores the simplex vertex indices and metric (`b3WriteCache`).
fn write_cache(cache: &mut SimplexCache, simplex: &Simplex) {
    let count = simplex.count;
    cache.metric = get_metric(simplex);
    cache.count = count as u16;
    for index in 0..count as usize {
        cache.index_a[index] = simplex.vertices[index].index_a as u8;
        cache.index_b[index] = simplex.vertices[index].index_b as u8;
    }
}

/// Closest point of a segment simplex to the origin (`b3SolveSimplex2`). False when degenerate.
fn solve_simplex2(simplex: &mut Simplex) -> bool {
    debug_assert_eq!(simplex.count, 2);
    let vs = &mut simplex.vertices;

    let a = vs[0].w;
    let b = vs[1].w;
    let ab = b - a;

    let divisor = dot(ab, ab);

    let u = dot(b, ab);
    let v = -dot(a, ab);

    // V(A)
    if v <= 0.0 {
        simplex.count = 1;
        vs[0].a = 1.0;
        return true;
    }

    // V(B)
    if u <= 0.0 {
        simplex.count = 1;
        vs[0] = vs[1];
        vs[0].a = 1.0;
        return true;
    }

    // Edge region.
    if divisor <= 0.0 {
        return false;
    }

    // VR(AB)
    let denominator = 1.0 / divisor;
    if denominator.is_finite() {
        vs[0].a = denominator * u;
        vs[1].a = denominator * v;
    } else {
        // The reciprocal of a subnormal length overflows; the ratios do not.
        vs[0].a = u / divisor;
        vs[1].a = v / divisor;
    }
    true
}

/// Reduces the simplex to an edge `(v1, v2)` with weights from `w` (`[u, v, divisor]`); false
/// when the divisor is not positive.
fn reduce_to_edge(simplex: &mut Simplex, v1: SimplexVertex, v2: SimplexVertex, w: [f32; 3]) -> bool {
    simplex.count = 2;
    simplex.vertices[0] = v1;
    simplex.vertices[1] = v2;
    let divisor = w[2];
    if divisor <= 0.0 {
        return false;
    }
    simplex.vertices[0].a = w[0] / divisor;
    simplex.vertices[1].a = w[1] / divisor;
    true
}

/// Reduces the simplex to a triangle `(v1, v2, v3)` with weights from `w`; false when the divisor
/// is not positive.
fn reduce_to_triangle(
    simplex: &mut Simplex,
    v1: SimplexVertex,
    v2: SimplexVertex,
    v3: SimplexVertex,
    w: [f32; 4],
) -> bool {
    simplex.count = 3;
    simplex.vertices[0] = v1;
    simplex.vertices[1] = v2;
    simplex.vertices[2] = v3;
    let divisor = w[3];
    if divisor <= 0.0 {
        return false;
    }
    simplex.vertices[0].a = w[0] / divisor;
    simplex.vertices[1].a = w[1] / divisor;
    simplex.vertices[2].a = w[2] / divisor;
    true
}

/// Reduces the simplex to the single vertex `v`.
fn reduce_to_vertex(simplex: &mut Simplex, v: SimplexVertex) -> bool {
    simplex.count = 1;
    simplex.vertices[0] = v;
    simplex.vertices[0].a = 1.0;
    true
}

/// Closest point of a triangle simplex to the origin (`b3SolveSimplex3`).
fn solve_simplex3(simplex: &mut Simplex) -> bool {
    debug_assert_eq!(simplex.count, 3);
    // Copies: the reductions below overwrite the array.
    let v1 = simplex.vertices[0];
    let v2 = simplex.vertices[1];
    let v3 = simplex.vertices[2];

    // Vertex regions.
    let w_ab = barycentric_coords_edge(v1.w, v2.w);
    let w_bc = barycentric_coords_edge(v2.w, v3.w);
    let w_ca = barycentric_coords_edge(v3.w, v1.w);

    // VR(A)
    if w_ab[1] <= 0.0 && w_ca[0] <= 0.0 {
        return reduce_to_vertex(simplex, v1);
    }

    // VR(B)
    if w_bc[1] <= 0.0 && w_ab[0] <= 0.0 {
        return reduce_to_vertex(simplex, v2);
    }

    // VR(C)
    if w_ca[1] <= 0.0 && w_bc[0] <= 0.0 {
        return reduce_to_vertex(simplex, v3);
    }

    // Edge regions.
    let w_abc = barycentric_coords_tri(v1.w, v2.w, v3.w);

    // VR(AB)
    if w_abc[2] <= 0.0 && w_ab[0] > 0.0 && w_ab[1] > 0.0 {
        return reduce_to_edge(simplex, v1, v2, w_ab);
    }

    // VR(BC)
    if w_abc[0] <= 0.0 && w_bc[0] > 0.0 && w_bc[1] > 0.0 {
        return reduce_to_edge(simplex, v2, v3, w_bc);
    }

    // VR(CA)
    if w_abc[1] <= 0.0 && w_ca[0] > 0.0 && w_ca[1] > 0.0 {
        return reduce_to_edge(simplex, v3, v1, w_ca);
    }

    // Face region.
    let divisor = w_abc[3];
    if divisor <= 0.0 {
        return false;
    }

    // VR(ABC)
    let vs = &mut simplex.vertices;
    vs[0].a = w_abc[0] / divisor;
    vs[1].a = w_abc[1] / divisor;
    vs[2].a = w_abc[2] / divisor;
    true
}

/// Closest point of a tetrahedron simplex to the origin (`b3SolveSimplex4`).
fn solve_simplex4(simplex: &mut Simplex) -> bool {
    debug_assert_eq!(simplex.count, 4);
    let vertex_a = simplex.vertices[0];
    let vertex_b = simplex.vertices[1];
    let vertex_c = simplex.vertices[2];
    let vertex_d = simplex.vertices[3];

    // Vertex regions.
    let w_ab = barycentric_coords_edge(vertex_a.w, vertex_b.w);
    let w_ac = barycentric_coords_edge(vertex_a.w, vertex_c.w);
    let w_ad = barycentric_coords_edge(vertex_a.w, vertex_d.w);
    let w_bc = barycentric_coords_edge(vertex_b.w, vertex_c.w);
    let w_cd = barycentric_coords_edge(vertex_c.w, vertex_d.w);
    let w_db = barycentric_coords_edge(vertex_d.w, vertex_b.w);

    // VR(A)
    if w_ab[1] <= 0.0 && w_ac[1] <= 0.0 && w_ad[1] <= 0.0 {
        return reduce_to_vertex(simplex, vertex_a);
    }

    // VR(B)
    if w_ab[0] <= 0.0 && w_db[0] <= 0.0 && w_bc[1] <= 0.0 {
        return reduce_to_vertex(simplex, vertex_b);
    }

    // VR(C)
    if w_ac[0] <= 0.0 && w_bc[0] <= 0.0 && w_cd[1] <= 0.0 {
        return reduce_to_vertex(simplex, vertex_c);
    }

    // VR(D)
    if w_ad[0] <= 0.0 && w_cd[0] <= 0.0 && w_db[1] <= 0.0 {
        return reduce_to_vertex(simplex, vertex_d);
    }

    // Edge regions.
    let w_acb = barycentric_coords_tri(vertex_a.w, vertex_c.w, vertex_b.w);
    let w_abd = barycentric_coords_tri(vertex_a.w, vertex_b.w, vertex_d.w);
    let w_adc = barycentric_coords_tri(vertex_a.w, vertex_d.w, vertex_c.w);
    let w_bcd = barycentric_coords_tri(vertex_b.w, vertex_c.w, vertex_d.w);

    // VR(AB)
    if w_abd[2] <= 0.0 && w_acb[1] <= 0.0 && w_ab[0] > 0.0 && w_ab[1] > 0.0 {
        return reduce_to_edge(simplex, vertex_a, vertex_b, w_ab);
    }

    // VR(AC)
    if w_acb[2] <= 0.0 && w_adc[1] <= 0.0 && w_ac[0] > 0.0 && w_ac[1] > 0.0 {
        return reduce_to_edge(simplex, vertex_a, vertex_c, w_ac);
    }

    // VR(AD)
    if w_adc[2] <= 0.0 && w_abd[1] <= 0.0 && w_ad[0] > 0.0 && w_ad[1] > 0.0 {
        return reduce_to_edge(simplex, vertex_a, vertex_d, w_ad);
    }

    // VR(BC)
    if w_acb[0] <= 0.0 && w_bcd[2] <= 0.0 && w_bc[0] > 0.0 && w_bc[1] > 0.0 {
        return reduce_to_edge(simplex, vertex_b, vertex_c, w_bc);
    }

    // VR(CD)
    if w_adc[0] <= 0.0 && w_bcd[0] <= 0.0 && w_cd[0] > 0.0 && w_cd[1] > 0.0 {
        return reduce_to_edge(simplex, vertex_c, vertex_d, w_cd);
    }

    // VR(DB)
    if w_abd[0] <= 0.0 && w_bcd[1] <= 0.0 && w_db[0] > 0.0 && w_db[1] > 0.0 {
        return reduce_to_edge(simplex, vertex_d, vertex_b, w_db);
    }

    // Face regions.
    let w_abcd = barycentric_coords_tet(vertex_a.w, vertex_b.w, vertex_c.w, vertex_d.w);

    // VR(ACB)
    if w_abcd[3] < 0.0 && w_acb[0] > 0.0 && w_acb[1] > 0.0 && w_acb[2] > 0.0 {
        return reduce_to_triangle(simplex, vertex_a, vertex_c, vertex_b, w_acb);
    }

    // VR(ABD)
    if w_abcd[2] < 0.0 && w_abd[0] > 0.0 && w_abd[1] > 0.0 && w_abd[2] > 0.0 {
        return reduce_to_triangle(simplex, vertex_a, vertex_b, vertex_d, w_abd);
    }

    // VR(ADC)
    if w_abcd[1] < 0.0 && w_adc[0] > 0.0 && w_adc[1] > 0.0 && w_adc[2] > 0.0 {
        return reduce_to_triangle(simplex, vertex_a, vertex_d, vertex_c, w_adc);
    }

    // VR(BCD)
    if w_abcd[0] < 0.0 && w_bcd[0] > 0.0 && w_bcd[1] > 0.0 && w_bcd[2] > 0.0 {
        return reduce_to_triangle(simplex, vertex_b, vertex_c, vertex_d, w_bcd);
    }

    // Inside the tetrahedron.
    let divisor = w_abcd[4];
    if divisor <= 0.0 {
        return false;
    }

    // VR(ABCD)
    let vs = &mut simplex.vertices;
    vs[0].a = w_abcd[0] / divisor;
    vs[1].a = w_abcd[1] / divisor;
    vs[2].a = w_abcd[2] / divisor;
    vs[3].a = w_abcd[3] / divisor;
    true
}

/// The closest points on A and B from the simplex weights (`b3ComputeWitnessPoints`).
fn compute_witness_points(simplex: &Simplex) -> (Vec3, Vec3) {
    let vs = &simplex.vertices;
    match simplex.count {
        1 => (vs[0].w_a, vs[0].w_b),
        2 => (
            blend2(vs[0].a, vs[0].w_a, vs[1].a, vs[1].w_a),
            blend2(vs[0].a, vs[0].w_b, vs[1].a, vs[1].w_b),
        ),
        3 => (
            blend3(vs[0].a, vs[0].w_a, vs[1].a, vs[1].w_a, vs[2].a, vs[2].w_a),
            blend3(vs[0].a, vs[0].w_b, vs[1].a, vs[1].w_b, vs[2].a, vs[2].w_b),
        ),
        4 => {
            // Identical points, so the distance is exactly zero.
            let sum = blend2(vs[0].a, vs[0].w_a, vs[1].a, vs[1].w_a)
                + blend2(vs[2].a, vs[2].w_a, vs[3].a, vs[3].w_a);
            (sum, sum)
        }
        _ => {
            debug_assert!(false, "simplex count out of range");
            (Vec3::ZERO, Vec3::ZERO)
        }
    }
}

/// A simplex vertex from support indices: `w_a` in frame A, `w_b` moved into frame A.
#[inline]
fn make_simplex_vertex(
    proxy_a: &ShapeProxy<'_>,
    proxy_b: &ShapeProxy<'_>,
    m: Matrix3,
    p: Vec3,
    index_a: usize,
    index_b: usize,
) -> SimplexVertex {
    let w_a = proxy_a.points[index_a];
    let w_b = mul_mv(m, proxy_b.points[index_b]) + p;
    SimplexVertex {
        w_a,
        w_b,
        w: w_b - w_a,
        a: 0.0,
        index_a: index_a as i32,
        index_b: index_b as i32,
    }
}

/// Length and direction of a finite vector whose squared length may overflow.
fn far_length_and_direction(v: Vec3) -> (f32, Vec3) {
    let largest = max_f(abs_f(v.x), max_f(abs_f(v.y), abs_f(v.z)));
    let scaled = Vec3::new(v.x / largest, v.y / largest, v.z / largest);
    let size = length(scaled);
    (
        largest * size,
        Vec3::new(scaled.x / size, scaled.y / size, scaled.z / size),
    )
}

/// [`shape_distance`] for proxies so far apart that the squared distance overflows: the support
/// points along the line between them. At that range this is exact to `f32` rounding unless the
/// shapes themselves are of the same size as the gap.
#[cold]
fn far_distance(
    input: &DistanceInput<'_>,
    m: Matrix3,
    closest_point: Vec3,
    cache: &mut SimplexCache,
) -> DistanceOutput {
    let (proxy_a, proxy_b) = (&input.proxy_a, &input.proxy_b);
    let (_, towards_b) = far_length_and_direction(closest_point);
    let index_a = get_proxy_support(proxy_a, towards_b);
    let index_b = get_proxy_support(proxy_b, mul_mv(transpose(m), -towards_b));
    let mut simplex = Simplex {
        count: 1,
        ..Simplex::default()
    };
    simplex.vertices[0] = make_simplex_vertex(proxy_a, proxy_b, m, input.transform.p, index_a, index_b);
    simplex.vertices[0].a = 1.0;
    let vertex = simplex.vertices[0];
    let (distance, normal) = far_length_and_direction(vertex.w);
    write_cache(cache, &simplex);
    let mut output = DistanceOutput {
        point_a: vertex.w_a,
        point_b: vertex.w_b,
        normal,
        distance,
        ..DistanceOutput::default()
    };
    if input.use_radii {
        output.distance = max_f(0.0, distance - proxy_a.radius - proxy_b.radius);
        output.point_a += proxy_a.radius * normal;
        output.point_b -= proxy_b.radius * normal;
    }
    output
}

/// Whether the closest point of a simplex is off the origin by more than the rounding of its
/// vertices.
fn closest_point_is_clear(simplex: &Simplex, closest_point: Vec3, distance_sq: f32) -> bool {
    let mut size = 0.0f32;
    for v in &simplex.vertices[..simplex.count as usize] {
        for p in [v.w_a, v.w_b] {
            size = max_f(size, max_f(abs_f(p.x), max_f(abs_f(p.y), abs_f(p.z))));
        }
    }
    let rounding = 16.0 * FLT_EPSILON * size;
    closest_point.is_finite() && distance_sq > 1000.0 * FLT_MIN && distance_sq > rounding * rounding
}

/// Closest points between two proxies in frame A (`b3ShapeDistance`). `cache` is read and written;
/// `simplexes`, when given, receives the simplex of each iteration for debugging.
pub fn shape_distance(
    input: &DistanceInput<'_>,
    cache: &mut SimplexCache,
    mut simplexes: Option<&mut [Simplex]>,
) -> DistanceOutput {
    // The query runs in frame A using the pose of B in A.
    let xf = input.transform;

    let m = make_matrix_from_quat(xf.q);
    let mt = transpose(m);

    let proxy_a = &input.proxy_a;
    let proxy_b = &input.proxy_b;

    // Initial simplex from the cache.
    debug_assert!(cache.count as i32 <= MAX_SIMPLEX_VERTICES);

    let mut simplex = Simplex {
        count: cache.count as i32,
        ..Simplex::default()
    };
    for i in 0..cache.count as usize {
        let index1 = cache.index_a[i] as usize;
        let index2 = cache.index_b[i] as usize;
        debug_assert!(index1 < proxy_a.points.len() && index2 < proxy_b.points.len());
        simplex.vertices[i] = make_simplex_vertex(proxy_a, proxy_b, m, xf.p, index1, index2);
    }

    // Flush the simplex when its metric changed a lot.
    if simplex.count > 0 {
        let metric1 = cache.metric;
        let metric2 = get_metric(&simplex);
        // The tetrahedron metric can be negative.
        if 2.0 * metric1 < metric2 || metric2 < 0.5 * metric1 || metric2 < FLT_EPSILON {
            simplex.count = 0;
        }
    }

    // Invalid or empty cache.
    if simplex.count == 0 {
        simplex.count = 1;
        simplex.vertices[0] = make_simplex_vertex(proxy_a, proxy_b, m, xf.p, 0, 0);
    }

    let mut backup = Simplex::default();

    let mut simplex_index = 0usize;
    if let Some(s) = simplexes.as_deref_mut()
        && simplex_index < s.len()
    {
        s[simplex_index] = simplex;
        simplex_index += 1;
    }

    let mut distance_output = DistanceOutput::default();

    // Squared distance of the previous iteration.
    let mut distance_sq = FLT_MAX;

    let mut normal = Vec3::ZERO;

    let mut iteration = 0;
    while iteration < MAX_GJK_ITERATIONS {
        let solved = match simplex.count {
            1 => {
                simplex.vertices[0].a = 1.0;
                true
            }
            2 => solve_simplex2(&mut simplex),
            3 => solve_simplex3(&mut simplex),
            4 => solve_simplex4(&mut simplex),
            _ => {
                debug_assert!(false, "simplex count out of range");
                false
            }
        };

        if !solved {
            // No progress: restore the last simplex.
            debug_assert!(backup.count != 0);
            simplex = backup;
            break;
        }

        if let Some(s) = simplexes.as_deref_mut()
            && simplex_index < s.len()
        {
            s[simplex_index] = simplex;
            simplex_index += 1;
            distance_output.iterations = iteration;
            distance_output.simplex_count = simplex_index as i32;
        }

        if simplex.count == MAX_SIMPLEX_VERTICES {
            // Overlap.
            let (local_point_a, local_point_b) = compute_witness_points(&simplex);
            distance_output.point_a = local_point_a;
            distance_output.point_b = local_point_b;
            distance_output.normal = Vec3::ZERO;
            distance_output.distance = 0.0;
            distance_output.iterations = iteration;
            distance_output.simplex_count = simplex_index as i32;
            return distance_output;
        }

        // Ensure the distance decreases.
        let old_distance_sq = distance_sq;

        let vs = &simplex.vertices;
        let closest_point = match simplex.count {
            1 => vs[0].w,
            2 => blend2(vs[0].a, vs[0].w, vs[1].a, vs[1].w),
            3 => blend3(vs[0].a, vs[0].w, vs[1].a, vs[1].w, vs[2].a, vs[2].w),
            4 => blend2(vs[0].a, vs[0].w, vs[1].a, vs[1].w) + blend2(vs[2].a, vs[2].w, vs[3].a, vs[3].w),
            _ => Vec3::ZERO,
        };

        distance_sq = dot(closest_point, closest_point);

        if distance_sq >= FLT_MAX {
            // The squared distance left the f32 range.
            return far_distance(input, m, closest_point, cache);
        }

        if distance_sq >= old_distance_sq {
            // No progress: restore the last simplex.
            debug_assert!(backup.count != 0);
            simplex = backup;
            break;
        }

        // The new search direction, towards the origin.
        let mut search_direction = match simplex.count {
            1 => -vs[0].w,
            2 => {
                // (AB x AO) x AB
                let a = vs[0].w;
                let b = vs[1].w;
                let ab = b - a;
                cross(cross(ab, -a), ab)
            }
            3 => {
                // AB x AC or AC x AB
                let a = vs[0].w;
                let b = vs[1].w;
                let c = vs[2].w;
                let ab = b - a;
                let ac = c - a;
                let n = cross(ab, ac);
                if dot(n, a) < 0.0 { n } else { -n }
            }
            _ => {
                debug_assert!(false, "simplex count out of range");
                Vec3::ZERO
            }
        };

        let search_sq = length_squared(search_direction);
        if (search_sq < 1000.0 * FLT_MIN || !search_sq.is_finite())
            && closest_point_is_clear(&simplex, closest_point, distance_sq)
        {
            // The products over the edges of a tiny or huge simplex left the f32 range. The closest
            // point gives the same direction.
            search_direction = -closest_point;
        }

        if length_squared(search_direction) < 1000.0 * FLT_MIN {
            // The origin is on a segment or triangle: the shapes overlap.
            let (local_point_a, local_point_b) = compute_witness_points(&simplex);
            distance_output.point_a = local_point_a;
            distance_output.point_b = local_point_b;
            distance_output.normal = Vec3::ZERO;
            distance_output.distance = 0.0;
            distance_output.iterations = iteration;
            distance_output.simplex_count = simplex_index as i32;
            return distance_output;
        }

        normal = -search_direction;

        // New support points.
        let index_a = get_proxy_support(proxy_a, -search_direction);
        let search_direction2 = mul_mv(mt, search_direction);
        let index_b = get_proxy_support(proxy_b, search_direction2);

        // Save the simplex before adding a vertex, in case of cycling.
        backup = simplex;

        // A repeated support pair is the main termination test.
        let count = simplex.count as usize;
        let duplicate = simplex.vertices[..count]
            .iter()
            .any(|v| v.index_a == index_a as i32 && v.index_b == index_b as i32);
        if duplicate {
            break;
        }

        simplex.vertices[count] = make_simplex_vertex(proxy_a, proxy_b, m, xf.p, index_a, index_b);
        simplex.count += 1;

        iteration += 1;
    }

    // Witness points.
    let (local_point_a, local_point_b) = compute_witness_points(&simplex);

    distance_output.point_a = local_point_a;
    distance_output.point_b = local_point_b;
    distance_output.iterations = iteration;
    distance_output.simplex_count = simplex_index as i32;

    let normal = normalize(normal);
    if !is_normalized(normal) {
        // Treat as overlap.
        distance_output.distance = 0.0;
        distance_output.normal = Vec3::ZERO;
        return distance_output;
    }

    // Results stay in frame A.
    distance_output.distance = distance(local_point_a, local_point_b);
    distance_output.normal = normal;

    if input.use_radii {
        let r_a = proxy_a.radius;
        let r_b = proxy_b.radius;
        distance_output.distance = max_f(0.0, distance_output.distance - r_a - r_b);

        // Keep the points on the surfaces even when overlapped, so they move smoothly.
        distance_output.point_a += r_a * normal;
        distance_output.point_b -= r_b * normal;
    }

    // The simplex is useful: cache it.
    write_cache(cache, &simplex);

    distance_output
}

/// Linear cast of B against fixed A in frame A (`b3ShapeCast`). Initial touching is a miss.
pub fn shape_cast(input: &ShapeCastPairInput<'_>) -> CastOutput {
    let linear_slop = LINEAR_SLOP;
    let total_radius = input.proxy_a.radius + input.proxy_b.radius;
    let mut target = max_f(linear_slop, total_radius - linear_slop);
    let tolerance = 0.25 * linear_slop;
    debug_assert!(target > tolerance);

    let mut cache = SimplexCache::default();

    let mut alpha = 0.0f32;

    // The cast runs in frame A, advancing the pose of B each iteration.
    let mut distance_input = DistanceInput {
        proxy_a: input.proxy_a,
        proxy_b: input.proxy_b,
        transform: input.transform,
        use_radii: false,
    };

    let delta2 = input.translation_b;
    let mut output = CastOutput {
        triangle_index: NULL_INDEX,
        ..CastOutput::default()
    };

    let max_iterations = 20;
    let mut iteration = 0;
    while iteration < max_iterations {
        output.iterations += 1;

        let distance_output = shape_distance(&distance_input, &mut cache, None);

        if distance_output.distance < target + tolerance {
            if iteration == 0 {
                if input.can_encroach && distance_output.distance > 2.0 * linear_slop {
                    target = distance_output.distance - linear_slop;
                } else if input.can_encroach && distance_output.distance > 0.0 {
                    // Near-target start without overlap: advance by first order while keeping a
                    // rest separation. Sweeps that cannot use up the free gap miss.
                    let retained = 0.5 * linear_slop;
                    let needed = distance_output.distance - retained;
                    let approach = -dot(delta2, distance_output.normal);
                    if approach <= max_f(needed, 0.0) {
                        // Moving away.
                        return output;
                    }

                    let fraction = if needed > 0.0 { needed / approach } else { 0.0 };
                    if fraction >= input.max_fraction {
                        return output;
                    }

                    output.fraction = fraction;
                    output.point = mul_add(
                        distance_output.point_a,
                        input.proxy_a.radius,
                        distance_output.normal,
                    );
                    output.normal = distance_output.normal;
                    output.hit = true;
                    return output;
                } else {
                    // Initial overlap: report a common point.
                    output.hit = true;
                    let c1 = mul_add(
                        distance_output.point_a,
                        input.proxy_a.radius,
                        distance_output.normal,
                    );
                    let c2 = mul_add(
                        distance_output.point_b,
                        -input.proxy_b.radius,
                        distance_output.normal,
                    );
                    output.point = lerp(c1, c2, 0.5);
                    return output;
                }
            } else {
                if distance_output.distance > 0.0 && !is_normalized(distance_output.normal) {
                    // Numerical problem, likely extreme input.
                    tracing::debug!(
                        target: "regia_phys_core::narrow",
                        distance = distance_output.distance,
                        "shape cast stopped on a non-unit normal"
                    );
                    return output;
                }

                output.fraction = alpha;
                output.point = mul_add(
                    distance_output.point_a,
                    input.proxy_a.radius,
                    distance_output.normal,
                );
                output.normal = distance_output.normal;
                output.hit = true;
                return output;
            }
        }

        debug_assert!(distance_output.distance > 0.0);

        // Approaching?
        let denominator = dot(delta2, distance_output.normal);
        if denominator >= 0.0 {
            // Miss.
            return output;
        }

        // Advance the sweep.
        alpha += (target - distance_output.distance) / denominator;
        if alpha >= input.max_fraction {
            // No hit inside the interval.
            return output;
        }

        distance_input.transform.p = mul_add(input.transform.p, alpha, delta2);
        iteration += 1;
    }

    // Out of iterations.
    output
}

/// The body transform of `sweep` at `time` in `[0, 1]` (`b3GetSweepTransform`).
pub fn get_sweep_transform(sweep: &Sweep, time: f32) -> Transform {
    let q = nlerp(sweep.q1, sweep.q2, time);
    let p = lerp(sweep.c1, sweep.c2, time) - rotate_vector(q, sweep.local_center);
    Transform { p, q }
}

/// The body transform at the end of `sweep` (`b3GetFinalSweepTransform`).
#[inline]
fn get_final_sweep_transform(sweep: &Sweep) -> Transform {
    let q = sweep.q2;
    let p = sweep.c2 - rotate_vector(q, sweep.local_center);
    Transform { p, q }
}

/// Number of distinct indices among the first `vertex_count` (`b3UniqueCount`).
fn unique_count(vertex_count: usize, vertices: [usize; 3]) -> usize {
    match vertex_count {
        1 => 1,
        2 => {
            if vertices[0] != vertices[1] {
                2
            } else {
                1
            }
        }
        3 => {
            if vertices[0] != vertices[1] && vertices[0] != vertices[2] && vertices[1] != vertices[2] {
                return 3;
            }
            if vertices[0] == vertices[1] && vertices[0] == vertices[2] && vertices[1] == vertices[2] {
                return 1;
            }
            2
        }
        _ => {
            debug_assert!(false, "vertex count out of range");
            0
        }
    }
}

/// True when the cross product of the two edges at the end pose points against `axis0`, so the
/// edge-edge axis flips during the sweep (`b3CheckFastEdges`).
#[inline]
fn check_fast_edges(
    xf_a: Transform,
    local_edge_a: Vec3,
    xf_b: Transform,
    local_edge_b: Vec3,
    axis0: Vec3,
) -> bool {
    // Local witness axes keep the orientation even if an axis was flipped.
    let edge_a = rotate_vector(xf_a.q, local_edge_a);
    let edge_b = rotate_vector(xf_b.q, local_edge_b);
    let axis = cross(edge_a, edge_b);
    dot(axis, axis0) < 0.0
}

/// What a separation function measures (`b3SeparationType`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SeparationType {
    Unknown,
    Vertices,
    Edges,
    FaceA,
    FaceB,
}

/// Separation along one axis as a function of sweep time (`b3SeparationFunction`). The witnesses
/// belong to different bodies depending on the type.
struct SeparationFunction<'p, 'a> {
    proxy_a: &'p ShapeProxy<'a>,
    proxy_b: &'p ShapeProxy<'a>,
    sweep_a: Sweep,
    sweep_b: Sweep,
    witness1: Vec3,
    witness2: Vec3,
    kind: SeparationType,
}

/// The separating axis for the cached GJK simplex at time `t1` (`b3MakeSeparationFunction`).
fn make_separation_function<'p, 'a>(
    cache: &SimplexCache,
    proxy_a: &'p ShapeProxy<'a>,
    sweep_a: &Sweep,
    proxy_b: &'p ShapeProxy<'a>,
    sweep_b: &Sweep,
    world_normal: Vec3,
    t1: f32,
) -> SeparationFunction<'p, 'a> {
    debug_assert!(1 <= cache.count && cache.count <= 3);

    let mut fcn = SeparationFunction {
        proxy_a,
        proxy_b,
        sweep_a: *sweep_a,
        sweep_b: *sweep_b,
        witness1: Vec3::ZERO,
        witness2: Vec3::ZERO,
        kind: SeparationType::Unknown,
    };

    let mut index_a = [
        cache.index_a[0] as usize,
        cache.index_a[1] as usize,
        cache.index_a[2] as usize,
    ];
    let mut index_b = [
        cache.index_b[0] as usize,
        cache.index_b[1] as usize,
        cache.index_b[2] as usize,
    ];

    let count = cache.count as usize;
    let unique_count_a = unique_count(count, index_a);
    let unique_count_b = unique_count(count, index_b);

    let xf_a1 = get_sweep_transform(sweep_a, t1);
    let xf_b1 = get_sweep_transform(sweep_b, t1);

    let q_a = xf_a1.q;
    let q_b = xf_b1.q;

    // Minimize round-off.
    let delta_p = xf_b1.p - xf_a1.p;

    match count {
        1 => {
            // The witness is the world direction.
            fcn.kind = SeparationType::Vertices;
            fcn.witness1 = world_normal;
        }
        2 => {
            if unique_count_a == 2 && unique_count_b == 2 {
                // Edge against edge.
                let v_a1 = proxy_a.points[index_a[0]];
                let local_edge_a = normalize(proxy_a.points[index_a[1]] - v_a1);
                let edge_a = rotate_vector(q_a, local_edge_a);

                let v_b1 = proxy_b.points[index_b[0]];
                let mut local_edge_b = normalize(proxy_b.points[index_b[1]] - v_b1);
                let edge_b = rotate_vector(q_b, local_edge_b);

                let mut axis = cross(edge_a, edge_b);
                let length_sq = length_squared(axis);

                // Skip near-parallel edges: |e1 x e2| = sin(alpha) |e1| |e2|.
                let tolerance_squared = 0.05f32 * 0.05;
                if length_sq < tolerance_squared {
                    // Not safe to normalize: use the world axis.
                    fcn.kind = SeparationType::Vertices;
                    fcn.witness1 = world_normal;
                } else {
                    let delta = rotate_vector(q_b, v_b1) - rotate_vector(q_a, v_a1) + delta_p;
                    if dot(delta, axis) < 0.0 {
                        // Point the axis from A to B.
                        axis = -axis;
                        local_edge_b = -local_edge_b;
                    }

                    // The edge cross product may change sign during the sweep.
                    let xf_a2 = get_final_sweep_transform(sweep_a);
                    let xf_b2 = get_final_sweep_transform(sweep_b);
                    if check_fast_edges(xf_a2, local_edge_a, xf_b2, local_edge_b, axis) {
                        // Not safe to use the local edges: fix the initial world axis.
                        fcn.kind = SeparationType::Vertices;
                        fcn.witness1 = normalize(axis);
                    } else {
                        // The edge cross product converges faster than a fixed axis.
                        fcn.kind = SeparationType::Edges;
                        fcn.witness1 = local_edge_a;
                        fcn.witness2 = local_edge_b;
                    }
                }
            } else {
                // Vertex against edge: use the world axis.
                fcn.kind = SeparationType::Vertices;
                fcn.witness1 = world_normal;
            }
        }
        3 => {
            if unique_count_a == 3 {
                let v_a1 = proxy_a.points[index_a[0]];
                let v_a2 = proxy_a.points[index_a[1]];
                let v_a3 = proxy_a.points[index_a[2]];
                let mut local_axis_a = normalize(cross(v_a2 - v_a1, v_a3 - v_a1));
                let axis_a = rotate_vector(q_a, local_axis_a);

                let local_point_a = (1.0 / 3.0) * (v_a1 + v_a2 + v_a3);
                let local_point_b = proxy_b.points[index_b[0]];
                let delta = rotate_vector(q_b, local_point_b) - rotate_vector(q_a, local_point_a) + delta_p;

                if dot(delta, axis_a) < 0.0 {
                    // Point the axis from A to B.
                    local_axis_a = -local_axis_a;
                }

                // The witness is the local plane of face A.
                fcn.kind = SeparationType::FaceA;
                fcn.witness1 = local_axis_a;
                fcn.witness2 = local_point_a;
            } else if unique_count_b == 3 {
                let v_b1 = proxy_b.points[index_b[0]];
                let v_b2 = proxy_b.points[index_b[1]];
                let v_b3 = proxy_b.points[index_b[2]];
                let mut local_axis_b = normalize(cross(v_b2 - v_b1, v_b3 - v_b1));
                let axis_b = rotate_vector(q_b, local_axis_b);

                let local_point_a = proxy_a.points[index_a[0]];
                let local_point_b = (1.0 / 3.0) * (v_b1 + v_b2 + v_b3);
                let delta = rotate_vector(q_a, local_point_a) - rotate_vector(q_b, local_point_b) - delta_p;

                if dot(delta, axis_b) < 0.0 {
                    // Point the axis from B to A.
                    local_axis_b = -local_axis_b;
                }

                // The witness is the local plane of face B.
                fcn.kind = SeparationType::FaceB;
                fcn.witness1 = local_axis_b;
                fcn.witness2 = local_point_b;
            } else {
                debug_assert!(unique_count_a == 2 && unique_count_b == 2);

                if index_a[0] == index_a[1] {
                    // Make the first two indices distinct.
                    index_a[1] = index_a[2];
                }

                let v_a1 = proxy_a.points[index_a[0]];
                let v_a2 = proxy_a.points[index_a[1]];
                let local_edge_a = normalize(v_a2 - v_a1);
                let edge_a = rotate_vector(q_a, local_edge_a);

                if index_b[0] == index_b[1] {
                    // Make the first two indices distinct.
                    index_b[1] = index_b[2];
                }

                let v_b1 = proxy_b.points[index_b[0]];
                let v_b2 = proxy_b.points[index_b[1]];
                let mut local_edge_b = normalize(v_b2 - v_b1);
                let edge_b = rotate_vector(q_b, local_edge_b);

                let mut axis = cross(edge_a, edge_b);
                let length_sq = length_squared(axis);

                // Skip near-parallel edges: |e1 x e2| = sin(alpha) |e1| |e2|.
                let tolerance_squared = 0.005f32 * 0.005;
                if length_sq < tolerance_squared {
                    // Not safe to normalize: use the world axis.
                    fcn.kind = SeparationType::Vertices;
                    fcn.witness1 = world_normal;
                } else {
                    let delta = rotate_vector(q_b, v_b1) - rotate_vector(q_a, v_a1) + delta_p;
                    if dot(delta, axis) < 0.0 {
                        // Point the axis from A to B.
                        axis = -axis;
                        local_edge_b = -local_edge_b;
                    }

                    // The edge cross product may change sign during the sweep.
                    let xf_a2 = get_final_sweep_transform(sweep_a);
                    let xf_b2 = get_final_sweep_transform(sweep_b);
                    if check_fast_edges(xf_a2, local_edge_a, xf_b2, local_edge_b, axis) {
                        // Not safe to use the local edges: fix the initial world axis.
                        fcn.kind = SeparationType::Vertices;
                        fcn.witness1 = normalize(axis);
                    } else {
                        // The edge cross product converges faster than a fixed axis.
                        fcn.kind = SeparationType::Edges;
                        fcn.witness1 = local_edge_a;
                        fcn.witness2 = local_edge_b;
                    }
                }
            }
        }
        _ => debug_assert!(false, "cache count out of range"),
    }

    fcn
}

/// The deepest points along the function's axis at time `t` and their separation
/// (`b3FindMinSeparation`). Returns `(separation, index_a, index_b)`; an index is -1 when the
/// side is a face witness.
fn find_min_separation(fcn: &SeparationFunction<'_, '_>, t: f32) -> (f32, i32, i32) {
    let xf_a = get_sweep_transform(&fcn.sweep_a, t);
    let xf_b = get_sweep_transform(&fcn.sweep_b, t);
    let points_a = fcn.proxy_a.points;
    let points_b = fcn.proxy_b.points;

    match fcn.kind {
        SeparationType::Vertices => {
            let axis = fcn.witness1;

            let local_axis_a = inv_rotate_vector(xf_a.q, axis);
            let local_axis_b = inv_rotate_vector(xf_b.q, -axis);

            let index_a = get_point_support(points_a, local_axis_a);
            let index_b = get_point_support(points_b, local_axis_b);

            let delta_p = xf_b.p - xf_a.p;
            let local_point_a = points_a[index_a];
            let local_point_b = points_b[index_b];
            let delta = rotate_vector(xf_b.q, local_point_b) - rotate_vector(xf_a.q, local_point_a) + delta_p;
            (dot(delta, axis), index_a as i32, index_b as i32)
        }
        SeparationType::Edges => {
            let edge_a = rotate_vector(xf_a.q, fcn.witness1);
            let edge_b = rotate_vector(xf_b.q, fcn.witness2);
            let axis = normalize(cross(edge_a, edge_b));

            let axis_a = inv_rotate_vector(xf_a.q, axis);
            let index_a = get_point_support(points_a, axis_a);

            let axis_b = inv_rotate_vector(xf_b.q, axis);
            let index_b = get_point_support(points_b, -axis_b);

            let delta_p = xf_b.p - xf_a.p;
            let local_point_a = points_a[index_a];
            let local_point_b = points_b[index_b];
            let delta = rotate_vector(xf_b.q, local_point_b) - rotate_vector(xf_a.q, local_point_a) + delta_p;
            (dot(delta, axis), index_a as i32, index_b as i32)
        }
        SeparationType::FaceA => {
            let normal = rotate_vector(xf_a.q, fcn.witness1);
            let point_a = transform_point(xf_a, fcn.witness2);

            let axis_b = inv_rotate_vector(xf_b.q, normal);
            let index_b = get_point_support(points_b, -axis_b);
            let point_b = transform_point(xf_b, points_b[index_b]);

            (dot(point_b - point_a, normal), -1, index_b as i32)
        }
        SeparationType::FaceB => {
            let normal = rotate_vector(xf_b.q, fcn.witness1);

            let axis_a = inv_rotate_vector(xf_a.q, normal);
            let index_a = get_point_support(points_a, -axis_a);
            let point_a = transform_point(xf_a, points_a[index_a]);

            let point_b = transform_point(xf_b, fcn.witness2);

            (dot(point_a - point_b, normal), index_a as i32, -1)
        }
        SeparationType::Unknown => {
            debug_assert!(false, "separation function not set");
            (0.0, -1, -1)
        }
    }
}

/// The separation of the given witness points along the function's axis at time `beta`
/// (`b3EvaluateSeparation`).
fn evaluate_separation(fcn: &SeparationFunction<'_, '_>, index1: i32, index2: i32, beta: f32) -> f32 {
    let transform1 = get_sweep_transform(&fcn.sweep_a, beta);
    let transform2 = get_sweep_transform(&fcn.sweep_b, beta);
    let points_a = fcn.proxy_a.points;
    let points_b = fcn.proxy_b.points;

    match fcn.kind {
        SeparationType::Vertices => {
            let axis = fcn.witness1;
            let point1 = transform_point(transform1, points_a[index1 as usize]);
            let point2 = transform_point(transform2, points_b[index2 as usize]);
            dot(point2 - point1, axis)
        }
        SeparationType::Edges => {
            let edge1 = rotate_vector(transform1.q, fcn.witness1);
            let edge2 = rotate_vector(transform2.q, fcn.witness2);
            let axis = normalize(cross(edge1, edge2));
            let point1 = transform_point(transform1, points_a[index1 as usize]);
            let point2 = transform_point(transform2, points_b[index2 as usize]);
            dot(point2 - point1, axis)
        }
        SeparationType::FaceA => {
            let axis = rotate_vector(transform1.q, fcn.witness1);
            let point1 = transform_point(transform1, fcn.witness2);
            let point2 = transform_point(transform2, points_b[index2 as usize]);
            dot(point2 - point1, axis)
        }
        SeparationType::FaceB => {
            let axis = rotate_vector(transform2.q, fcn.witness1);
            let point1 = transform_point(transform1, points_a[index1 as usize]);
            let point2 = transform_point(transform2, fcn.witness2);
            dot(point1 - point2, axis)
        }
        SeparationType::Unknown => {
            debug_assert!(false, "separation function not set");
            0.0
        }
    }
}

/// Replaces an edge-edge function by the fixed world axis it has at time `beta`
/// (`b3ForceFixedAxis`).
fn force_fixed_axis(fcn: &mut SeparationFunction<'_, '_>, beta: f32) {
    debug_assert_eq!(fcn.kind, SeparationType::Edges);

    let transform1 = get_sweep_transform(&fcn.sweep_a, beta);
    let transform2 = get_sweep_transform(&fcn.sweep_b, beta);

    let edge1 = rotate_vector(transform1.q, fcn.witness1);
    let edge2 = rotate_vector(transform2.q, fcn.witness2);
    let axis = normalize(cross(edge1, edge2));

    fcn.kind = SeparationType::Vertices;
    fcn.witness1 = axis;
    fcn.witness2 = Vec3::ZERO;
}

/// Conservative time of impact over `[0, max_fraction]` (`b3TimeOfImpact`): conservative
/// advancement on GJK separating axes, with a mixed bisection and false-position root finder.
/// Brings the shapes to `max(LINEAR_SLOP, radius_a + radius_b)` apart, within
/// `0.25 * LINEAR_SLOP`.
pub fn time_of_impact(input: &ToiInput<'_>) -> ToiOutput {
    // Invalid until set, so the exit can be checked.
    let mut output = ToiOutput {
        state: ToiState::Unknown,
        fraction: -1.0,
        ..ToiOutput::default()
    };

    let mut sweep_a = input.sweep_a;
    let mut sweep_b = input.sweep_b;

    // Shift to the origin.
    let origin = sweep_a.c1;
    sweep_a.c1 = Vec3::ZERO;
    sweep_a.c2 -= origin;
    sweep_b.c1 -= origin;
    sweep_b.c2 -= origin;

    let proxy_a = input.proxy_a;
    let proxy_b = input.proxy_b;

    let max_push_back_iterations = (proxy_a.points.len() + proxy_b.points.len()) as i32;
    let t_max = input.max_fraction;

    // Target distance and tolerance.
    let linear_slop = LINEAR_SLOP;
    let total_radius = proxy_a.radius + proxy_b.radius;

    // Bring the shapes to just touch; the solver keeps the contact rigid.
    let target = max_f(linear_slop, total_radius);
    let tolerance = 0.25 * linear_slop;
    debug_assert!(target > tolerance);

    let mut t1 = 0.0f32;
    let max_iterations = 25;
    let mut distance_iterations = 0;

    let mut cache = SimplexCache::default();
    let mut distance_input = DistanceInput {
        proxy_a,
        proxy_b,
        transform: Transform::IDENTITY,
        use_radii: false,
    };

    // Each outer pass finds a new separating axis; it ends when no progress is made.
    loop {
        // Distance at t1, also giving a separating axis.
        let xf_a = get_sweep_transform(&sweep_a, t1);
        let xf_b = get_sweep_transform(&sweep_b, t1);
        distance_input.transform = inv_mul_transforms(xf_a, xf_b);
        let distance_output = shape_distance(&distance_input, &mut cache, None);
        output.distance = distance_output.distance;

        // The distance query runs in frame A: move the witnesses to the shifted world.
        let world_normal = rotate_vector(xf_a.q, distance_output.normal);
        let world_point_a = transform_point(xf_a, distance_output.point_a);
        let world_point_b = transform_point(xf_a, distance_output.point_b);

        output.distance_iterations += 1;
        distance_iterations += 1;

        let hit_point = |output: &mut ToiOutput| {
            // Averaged hit point.
            let p_a = mul_add(world_point_a, proxy_a.radius, world_normal);
            let p_b = mul_add(world_point_b, -proxy_b.radius, world_normal);
            output.point = lerp(p_a, p_b, 0.5) + origin;
            output.normal = world_normal;
        };

        // Overlapped: give up on continuous collision.
        if distance_output.distance <= 0.0 {
            output.state = ToiState::Overlapped;
            output.fraction = 0.0;
            hit_point(&mut output);
            break;
        }

        if distance_output.distance <= target + tolerance {
            output.state = ToiState::Hit;
            hit_point(&mut output);
            output.fraction = t1;
            break;
        }

        if distance_iterations == max_iterations {
            // Progress too slow, as when a capsule rotates around a triangle vertex.
            output.state = ToiState::Failed;
            output.fraction = t1;
            hit_point(&mut output);
            break;
        }

        // The separating axis.
        let mut function =
            make_separation_function(&cache, &proxy_a, &sweep_a, &proxy_b, &sweep_b, world_normal, t1);

        // Resolve the deepest point on the axis until the separation reaches the target.
        let mut done = false;
        let mut t2 = t_max;
        let mut push_back_iterations = 0;
        loop {
            let (mut s2, index_a, index_b) = find_min_separation(&function, t2);

            // Separated at the end of the interval?
            if s2 - target > tolerance {
                output.state = ToiState::Separated;
                output.fraction = input.max_fraction;
                done = true;
                break;
            }

            // Within tolerance: advance the sweeps.
            if s2 >= target - tolerance {
                t1 = t2;
                break;
            }

            // Separation of the witness points at t1.
            let mut s1 = evaluate_separation(&function, index_a, index_b, t1);

            // Overlap, possible when the root finder ran out of iterations.
            if s1 < target - tolerance {
                output.state = ToiState::Failed;
                output.fraction = t1;
                done = true;
                break;
            }

            // Within tolerance at t1: t1 is the time of impact (possibly zero).
            if s1 <= target + tolerance {
                output.state = ToiState::Hit;
                output.fraction = t1;
                done = true;
                break;
            }

            // 1D root of f(x) - target = 0.
            let mut root_iteration_count = 0;
            let mut converged = false;
            let max_root_iterations = 50;
            let mut a1 = t1;
            let mut a2 = t2;
            loop {
                // Alternate false position (convergence) with bisection (progress).
                let t = if root_iteration_count & 1 != 0 {
                    a1 + (target - s1) * (a2 - a1) / (s2 - s1)
                } else {
                    0.5 * (a1 + a2)
                };

                output.root_iterations += 1;
                root_iteration_count += 1;

                let s = evaluate_separation(&function, index_a, index_b, t);

                if abs_f(s - target) <= tolerance {
                    // t2 holds a tentative value for t1.
                    t2 = t;
                    converged = true;
                    break;
                }

                // Keep the root bracketed.
                if s > target {
                    a1 = t;
                    s1 = s;
                } else {
                    a2 = t;
                    s2 = s;
                }

                if root_iteration_count == max_root_iterations {
                    break;
                }
            }

            // Restart the inner loop on a failing edge case.
            if !converged && function.kind == SeparationType::Edges {
                t2 = input.max_fraction;
                force_fixed_axis(&mut function, t1);
                debug_assert!(function.kind != SeparationType::Edges);
            }

            output.push_back_iterations += 1;
            push_back_iterations += 1;

            if push_back_iterations == max_push_back_iterations {
                break;
            }
        }

        if done {
            hit_point(&mut output);
            break;
        }
    }

    debug_assert!(output.state != ToiState::Unknown);
    debug_assert!(output.fraction >= 0.0);
    output
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::det_math::{DetMath, PinnedLibm};
    use crate::narrow::hull::Hull;
    use crate::narrow::vec_math::{PI, segment_distance, sqrt_f};

    fn close(a: f32, b: f32, tol: f32) -> bool {
        abs_f(a - b) <= tol
    }

    fn close_v(a: Vec3, b: Vec3, tol: f32) -> bool {
        close(a.x, b.x, tol) && close(a.y, b.y, tol) && close(a.z, b.z, tol)
    }

    fn finite_v(v: Vec3) -> bool {
        v.x.is_finite() && v.y.is_finite() && v.z.is_finite()
    }

    fn finite_out(o: &DistanceOutput) -> bool {
        finite_v(o.point_a) && finite_v(o.point_b) && finite_v(o.normal) && o.distance.is_finite()
    }

    fn quat_axis_angle(axis: Vec3, radians: f32) -> Quaternion {
        Quaternion::from_axis_angle(axis, radians, &PinnedLibm)
    }

    fn distance_between(
        a: &[Vec3],
        ra: f32,
        b: &[Vec3],
        rb: f32,
        transform: Transform,
        use_radii: bool,
    ) -> (DistanceOutput, SimplexCache) {
        let input = DistanceInput {
            proxy_a: ShapeProxy::new(a, ra),
            proxy_b: ShapeProxy::new(b, rb),
            transform,
            use_radii,
        };
        let mut cache = SimplexCache::default();
        let out = shape_distance(&input, &mut cache, None);
        (out, cache)
    }

    #[test]
    fn sphere_to_box_matches_the_analytic_answer() {
        let boxa = Hull::make_cube(1.0);
        let center = [Vec3::ZERO];
        let xf = Transform::from_translation(Vec3::new(3.0, 0.5, 0.2));
        let (out, _) = distance_between(&boxa.points, 0.0, &center, 0.5, xf, true);
        assert!(close(out.distance, 1.5, 1e-5), "{out:?}");
        assert!(close_v(out.point_a, Vec3::new(1.0, 0.5, 0.2), 1e-5), "{out:?}");
        assert!(close_v(out.point_b, Vec3::new(2.5, 0.5, 0.2), 1e-5), "{out:?}");
        assert!(close_v(out.normal, Vec3::X, 1e-5), "{out:?}");

        // Off a corner: the closest point is the corner.
        let xf = Transform::from_translation(Vec3::new(2.0, 2.0, 2.0));
        let (out, _) = distance_between(&boxa.points, 0.0, &center, 0.25, xf, true);
        let expect = length(Vec3::new(1.0, 1.0, 1.0)) - 0.25;
        assert!(close(out.distance, expect, 1e-5), "{out:?}");
        assert!(close_v(out.point_a, Vec3::new(1.0, 1.0, 1.0), 1e-5), "{out:?}");
    }

    #[test]
    fn box_to_box_face_and_edge_match_the_analytic_answers() {
        // Face against face along z.
        let a = Hull::make_cube(1.0);
        let b = Hull::make_cube(0.5);
        let xf = Transform::from_translation(Vec3::new(0.0, 0.0, 3.0));
        let (out, _) = distance_between(&a.points, 0.0, &b.points, 0.0, xf, false);
        assert!(close(out.distance, 1.5, 1e-5), "{out:?}");
        assert!(
            close(out.point_a.z, 1.0, 1e-5) && close(out.point_b.z, 2.5, 1e-5),
            "{out:?}"
        );
        assert!(close(out.point_a.x, out.point_b.x, 1e-5) && close(out.point_a.y, out.point_b.y, 1e-5));
        assert!(close_v(out.normal, Vec3::Z, 1e-5), "{out:?}");

        // Edge against crossed edge: A turned 45 degrees about y (top edge along y), B turned 45
        // degrees about x (bottom edge along x).
        let quarter = 0.25 * PI;
        let ta = Transform::new(Vec3::ZERO, quat_axis_angle(Vec3::Y, quarter));
        let a = Hull::make_transformed_box(1.0, 1.0, 1.0, ta);
        let xf = Transform::new(Vec3::new(0.0, 0.0, 3.0), quat_axis_angle(Vec3::X, quarter));
        let (out, _) = distance_between(&a.points, 0.0, &b.points, 0.0, xf, false);
        let r2 = sqrt_f(2.0);
        assert!(close(out.distance, 3.0 - 1.5 * r2, 1e-5), "{out:?}");
        assert!(close_v(out.point_a, Vec3::new(0.0, 0.0, r2), 1e-5), "{out:?}");
        assert!(
            close_v(out.point_b, Vec3::new(0.0, 0.0, 3.0 - 0.5 * r2), 1e-5),
            "{out:?}"
        );
        assert!(close_v(out.normal, Vec3::Z, 1e-5), "{out:?}");
    }

    #[test]
    fn segment_to_segment_matches_segment_distance() {
        let cases = [
            (
                [Vec3::new(0.0, 0.0, 0.0), Vec3::new(2.0, 0.0, 0.0)],
                [Vec3::new(1.0, -1.0, 1.0), Vec3::new(1.0, 1.0, 2.0)],
            ),
            (
                [Vec3::new(-1.0, 0.5, 0.0), Vec3::new(1.0, -0.5, 0.3)],
                [Vec3::new(3.0, 1.0, 1.0), Vec3::new(4.0, -2.0, 0.5)],
            ),
            (
                [Vec3::new(0.0, 0.0, 0.0), Vec3::new(0.0, 0.0, 1.0)],
                [Vec3::new(0.5, 0.2, 0.3), Vec3::new(0.5, 0.2, 0.9)],
            ),
        ];
        for (sa, sb) in cases {
            let (out, _) = distance_between(&sa, 0.0, &sb, 0.0, Transform::IDENTITY, false);
            let r = segment_distance(sa[0], sa[1], sb[0], sb[1]);
            let expect = distance(r.point1, r.point2);
            assert!(close(out.distance, expect, 1e-5), "{out:?} vs {expect}");
            assert!(close_v(out.point_a, r.point1, 1e-5), "{out:?} vs {r:?}");
            assert!(close_v(out.point_b, r.point2, 1e-5), "{out:?} vs {r:?}");
            assert!(
                close_v(out.normal, normalize(r.point2 - r.point1), 1e-5),
                "{out:?}"
            );
        }
    }

    #[test]
    fn degenerate_inputs_give_no_nan() {
        let origin = [Vec3::ZERO];
        let (out, _) = distance_between(&origin, 0.0, &origin, 0.0, Transform::IDENTITY, true);
        assert!(finite_out(&out) && out.distance == 0.0, "{out:?}");

        // Duplicate points in a proxy.
        let dup = [Vec3::ZERO, Vec3::ZERO, Vec3::X, Vec3::X, Vec3::Y];
        let xf = Transform::from_translation(Vec3::new(0.0, 0.0, 2.0));
        let (out, _) = distance_between(&dup, 0.0, &dup, 0.0, xf, false);
        assert!(finite_out(&out) && close(out.distance, 2.0, 1e-5), "{out:?}");

        // A zero-length segment against a box.
        let b = Hull::make_cube(1.0);
        let seg = [Vec3::new(0.0, 0.0, 3.0), Vec3::new(0.0, 0.0, 3.0)];
        let (out, _) = distance_between(&b.points, 0.0, &seg, 0.1, Transform::IDENTITY, true);
        assert!(finite_out(&out) && close(out.distance, 1.9, 1e-5), "{out:?}");

        // Identical overlapping boxes.
        let (out, _) = distance_between(&b.points, 0.0, &b.points, 0.0, Transform::IDENTITY, false);
        assert!(finite_out(&out) && out.distance == 0.0, "{out:?}");

        // A point inside a box.
        let (out, _) = distance_between(&b.points, 0.0, &origin, 0.0, Transform::IDENTITY, false);
        assert!(finite_out(&out) && out.distance == 0.0, "{out:?}");

        // Coplanar flat proxies touching edge to edge.
        let quad_a = [Vec3::ZERO, Vec3::X, Vec3::new(1.0, 1.0, 0.0), Vec3::Y];
        let xf = Transform::from_translation(Vec3::X);
        let (out, _) = distance_between(&quad_a, 0.0, &quad_a, 0.0, xf, false);
        assert!(finite_out(&out) && out.distance < 1e-5, "{out:?}");
    }

    #[test]
    fn warm_cache_gives_the_same_answer() {
        let a = Hull::make_cube(1.0);
        let b = Hull::make_box(0.5, 0.25, 0.75);
        let xf = Transform::new(
            Vec3::new(2.2, 1.1, 0.4),
            quat_axis_angle(normalize(Vec3::new(1.0, 2.0, 3.0)), 0.7),
        );
        let input = DistanceInput {
            proxy_a: ShapeProxy::new(&a.points, 0.0),
            proxy_b: ShapeProxy::new(&b.points, 0.0),
            transform: xf,
            use_radii: false,
        };
        let mut cache = SimplexCache::default();
        let first = shape_distance(&input, &mut cache, None);
        assert!(cache.count > 0);
        let cache_after_first = cache;
        let second = shape_distance(&input, &mut cache, None);
        assert_eq!(first.distance.to_bits(), second.distance.to_bits());
        assert!(close_v(first.point_a, second.point_a, 1e-6) && close_v(first.point_b, second.point_b, 1e-6));
        assert!(second.iterations <= first.iterations, "{first:?} {second:?}");
        assert_eq!(cache, cache_after_first);

        // The debug simplex array records each iteration.
        let mut simplexes = [Simplex::default(); 8];
        let mut cache = SimplexCache::default();
        let out = shape_distance(&input, &mut cache, Some(&mut simplexes));
        assert!(out.simplex_count >= 1 && simplexes[0].count == 1);
    }

    #[test]
    fn shape_cast_hits_a_box_face_and_misses_when_sideways() {
        let b = Hull::make_cube(1.0);
        let center = [Vec3::ZERO];
        let input = ShapeCastPairInput {
            proxy_a: ShapeProxy::new(&b.points, 0.0),
            proxy_b: ShapeProxy::new(&center, 0.5),
            transform: Transform::from_translation(Vec3::new(0.2, -0.3, 5.0)),
            translation_b: Vec3::new(0.0, 0.0, -10.0),
            max_fraction: 1.0,
            can_encroach: false,
        };
        let out = shape_cast(&input);
        assert!(out.hit, "{out:?}");
        // The core stops `0.5 - LINEAR_SLOP` above the face, within a quarter slop.
        let analytic = (5.0 - (1.0 + 0.5 - LINEAR_SLOP)) / 10.0;
        assert!(
            abs_f(out.fraction - analytic) * 10.0 <= 0.25 * LINEAR_SLOP,
            "{out:?} vs {analytic}"
        );
        assert!(close_v(out.normal, Vec3::Z, 1e-5), "{out:?}");
        assert!(close(out.point.z, 1.0, 1e-4), "{out:?}");

        let miss = ShapeCastPairInput {
            translation_b: Vec3::new(10.0, 0.0, 0.0),
            ..input
        };
        assert!(!shape_cast(&miss).hit);
        let short = ShapeCastPairInput {
            max_fraction: 0.2,
            ..input
        };
        assert!(!shape_cast(&short).hit);
    }

    fn still(c: Vec3) -> Sweep {
        Sweep {
            local_center: Vec3::ZERO,
            c1: c,
            c2: c,
            q1: Quaternion::IDENTITY,
            q2: Quaternion::IDENTITY,
        }
    }

    #[test]
    fn fast_box_does_not_tunnel_through_a_thin_wall() {
        // A 0.1 m box at 500 m/s over a 1/60 s step against a 0.1 m wall at x = 5.
        let wall = Hull::make_box(0.05, 2.0, 2.0);
        let body = Hull::make_cube(0.05);
        let travel = 500.0f32 / 60.0;
        let input = ToiInput {
            proxy_a: ShapeProxy::new(&wall.points, 0.0),
            proxy_b: ShapeProxy::new(&body.points, 0.0),
            sweep_a: still(Vec3::new(5.0, 0.0, 0.0)),
            sweep_b: Sweep {
                c2: Vec3::new(travel, 0.0, 0.0),
                ..still(Vec3::ZERO)
            },
            max_fraction: 1.0,
        };
        let out = time_of_impact(&input);
        assert_eq!(out.state, ToiState::Hit, "{out:?}");
        // Faces 4.95 - (x + 0.05) apart; the hit leaves LINEAR_SLOP within a quarter slop.
        let analytic = (4.9 - LINEAR_SLOP) / travel;
        let tolerance = 0.25 * LINEAR_SLOP / travel;
        assert!(
            abs_f(out.fraction - analytic) <= tolerance,
            "{out:?} vs {analytic} +- {tolerance}"
        );
        // The normal points from A (the wall) to B (the incoming box).
        assert!(close_v(out.normal, -Vec3::X, 1e-5), "{out:?}");
        assert!(
            out.distance >= LINEAR_SLOP - 0.25 * LINEAR_SLOP
                && out.distance <= LINEAR_SLOP + 0.25 * LINEAR_SLOP
        );
    }

    #[test]
    fn spinning_capsule_stops_before_the_wall() {
        // A 2 m capsule spinning a quarter turn about z while moving 6 m towards a wall at x = 3.
        let wall = Hull::make_box(0.05, 5.0, 5.0);
        let capsule = [Vec3::new(-1.0, 0.0, 0.0), Vec3::new(1.0, 0.0, 0.0)];
        let radius = 0.05;
        let sweep_b = Sweep {
            local_center: Vec3::ZERO,
            c1: Vec3::new(0.0, 0.0, 0.0),
            c2: Vec3::new(6.0, 0.0, 0.0),
            q1: Quaternion::IDENTITY,
            q2: quat_axis_angle(Vec3::Z, 0.5 * PI),
        };
        let sweep_a = still(Vec3::new(3.0, 0.0, 0.0));
        let input = ToiInput {
            proxy_a: ShapeProxy::new(&wall.points, 0.0),
            proxy_b: ShapeProxy::new(&capsule, radius),
            sweep_a,
            sweep_b,
            max_fraction: 1.0,
        };
        let out = time_of_impact(&input);
        assert_eq!(out.state, ToiState::Hit, "{out:?}");

        let target = max_f(LINEAR_SLOP, radius);
        let tolerance = 0.25 * LINEAR_SLOP;
        let gap = |t: f32| {
            let xf = inv_mul_transforms(get_sweep_transform(&sweep_a, t), get_sweep_transform(&sweep_b, t));
            let (o, _) = distance_between(&wall.points, 0.0, &capsule, 0.0, xf, false);
            o.distance
        };
        let at_hit = gap(out.fraction);
        assert!(
            at_hit >= target - tolerance && at_hit <= target + tolerance,
            "{at_hit} at {}",
            out.fraction
        );
        // No earlier time comes closer than the target: the sweep did not pass through.
        for i in 0..=400 {
            let t = out.fraction * (i as f32 / 400.0);
            assert!(gap(t) >= target - tolerance, "gap {} at {t}", gap(t));
        }
    }

    #[test]
    fn receding_and_overlapping_sweeps() {
        let wall = Hull::make_box(0.05, 2.0, 2.0);
        let body = Hull::make_cube(0.05);
        let input = ToiInput {
            proxy_a: ShapeProxy::new(&wall.points, 0.0),
            proxy_b: ShapeProxy::new(&body.points, 0.0),
            sweep_a: still(Vec3::new(5.0, 0.0, 0.0)),
            sweep_b: Sweep {
                c2: Vec3::new(-3.0, 0.0, 0.0),
                ..still(Vec3::ZERO)
            },
            max_fraction: 1.0,
        };
        let out = time_of_impact(&input);
        assert_eq!(out.state, ToiState::Separated, "{out:?}");
        assert_eq!(out.fraction, 1.0);

        let overlapped = ToiInput {
            sweep_b: still(Vec3::new(5.0, 0.0, 0.0)),
            ..input
        };
        let out = time_of_impact(&overlapped);
        assert_eq!(out.state, ToiState::Overlapped, "{out:?}");
        assert_eq!(out.fraction, 0.0);
        assert!(finite_v(out.point));
    }

    #[test]
    fn sweep_transform_interpolates() {
        let q2 = quat_axis_angle(Vec3::Z, 1.0);
        let sweep = Sweep {
            local_center: Vec3::new(0.5, 0.0, 0.0),
            c1: Vec3::ZERO,
            c2: Vec3::new(2.0, 0.0, 0.0),
            q1: Quaternion::IDENTITY,
            q2,
        };
        let start = get_sweep_transform(&sweep, 0.0);
        assert!(close_v(start.p, Vec3::new(-0.5, 0.0, 0.0), 1e-6));
        let end = get_sweep_transform(&sweep, 1.0);
        // The center of mass lands on c2.
        assert!(close_v(transform_point(end, sweep.local_center), sweep.c2, 1e-5));
        assert!(close(PinnedLibm.sin(1.0), end.q.v.z * 2.0 * end.q.s, 1e-5));
    }
}
