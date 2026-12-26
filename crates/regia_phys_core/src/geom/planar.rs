// SPDX-License-Identifier: MPL-2.0
//! Planar (2D XY) collision geometry, analytical extruded prisms, areal mass properties,
//! deterministic convex polygon decomposition, and smooth static outlines (ADR-15433).
//!
//! Every routine stays strictly within the crate's lockstep rules: scalar arithmetic in source
//! order (`+ - * /`, IEEE comparisons, [`crate::linalg::sqrt`], [`crate::float::det_min`] and
//! [`crate::float::det_max`]), exact integer predicates (`i128`) for concave decomposition, and
//! canonical ordering with no hash containers.

use core::fmt;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use crate::constants::{FLT_MAX, FLT_MIN, PI};
use crate::float::{det_max, det_min};
use crate::geom::compound::{Compound, CompoundBuildError, CompoundChild};
use crate::geom::mesh::{Mesh, MeshData, MeshDef};
use crate::geom::shape::{MassData, Shape};
use crate::geom::tri_source::{
    CONCAVE_EDGE_2, CONCAVE_EDGE_3, COS_5_DEG, INVERSE_CONCAVE_EDGE_2, INVERSE_CONCAVE_EDGE_3,
    VERTEX_CONCAVE, VERTEX_FLAT, box3d_atan2, quantize_edge_angle,
};
use crate::linalg::{Mat3, Transform, Vec3, sqrt};
use crate::narrow::hull::{Hull, HullFace, HullHalfEdge, HullVertex};
use crate::narrow::vec_math::{Plane, dot, make_aabb, make_plane_from_normal_and_point};

/// Maximum number of vertices in a single convex planar polygon prism.
///
/// An extruded `n`-gon prism has `2n` vertices, `n + 2` faces, and `6n` half-edges. Because
/// [`Hull`] stores half-edge indices in `u8` with a ceiling of `254` half-edges, `6 * 42 = 252`
/// is the largest polygon count that fits without truncation.
pub const MAX_PLANAR_POLYGON_VERTICES: usize = 42;

/// Default Z-axis thickness (metres) for extruded planar prisms and static outlines.
///
/// Under planar narrowphase dispatch (ADR-15433), `slab` never affects contact normals, separation,
/// or areal mass; it only sets the Z half-extent `[-slab/2, +slab/2]` used by broadphase AABBs,
/// scene queries, and continuous collision sweeps.
pub const DEFAULT_PLANAR_SLAB: f32 = 1.0;

/// Fixed quantization grid unit (`2^-16` m, about 15 micrometres) used by exact integer
/// polygon decomposition. Being an exact power of two, scaling normal coordinates in
/// `[-1e6, 1e6]` preserves binary fractions bit-for-bit.
pub const PLANAR_DECOMPOSE_QUANTUM: f32 = 1.0 / 65_536.0;

/// Maximum coordinate magnitude accepted by planar constructors, keeping squared norms and
/// quantized `i128` cross products well inside representable limits.
pub const MAX_PLANAR_COORD: f32 = 1.0e6;

const DECOMPOSE_SCALE_F64: f64 = 65_536.0;
const MIN_EDGE_LEN_SQ: f32 = 1000.0 * FLT_MIN;

/// World-level configuration for planar (2D XY) simulation ([`crate::WorldDef::planar`]).
///
/// In a planar world:
/// - Bodies move in the XY plane (`position.z == 0`, pure-Z rotation, `linear_velocity.z == 0`,
///   `angular_velocity.x == angular_velocity.y == 0`, `gravity.z == 0`).
/// - Convex hulls must be built by [`Hull::from_planar_polygon`] or [`Hull::make_planar_box`].
/// - Dynamic body mass is areal (`mass = density * area`, `Izz = density * polar_second_moment`,
///   `center.z == 0`) rather than derived from the prism's Z thickness `slab`.
/// - Pair narrowphase dispatches to 2D manifold functions whose normals and contact points have
///   `z == 0.0` by construction and at most two points per manifold.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PlanarDef {
    /// Z-axis prism thickness in metres (`[-slab/2, +slab/2]`), used for AABBs, queries, and CCD.
    pub slab: f32,
}

impl Default for PlanarDef {
    fn default() -> Self {
        Self {
            slab: DEFAULT_PLANAR_SLAB,
        }
    }
}

impl PlanarDef {
    /// Create a planar world definition with explicit Z slab thickness `slab` (metres).
    #[must_use]
    pub const fn new(slab: f32) -> Self {
        Self { slab }
    }

    /// True when `slab / 2` is representable, positive, finite, and within [`MAX_PLANAR_COORD`].
    #[must_use]
    pub fn is_valid(self) -> bool {
        self.slab.is_finite() && 0.5 * self.slab > 0.0 && 0.5 * self.slab <= MAX_PLANAR_COORD
    }
}

/// Why a planar polygon, prism, mass, decomposition, or outline constructor rejected its input.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlanarPolygonError {
    /// Fewer than three vertices were provided (or fewer than two for an open outline chain).
    TooFewVertices,
    /// More than [`MAX_PLANAR_POLYGON_VERTICES`] vertices were provided for a single convex prism,
    /// or an invalid vertex limit was requested.
    TooManyVertices,
    /// Slab thickness was non-finite, non-positive, or out of range.
    InvalidSlab,
    /// A vertex coordinate, radius, or chain point was non-finite or exceeded [`MAX_PLANAR_COORD`].
    NonFinite,
    /// Two vertices coincide (directly or after grid quantization) or an edge has zero length.
    RepeatedVertex,
    /// The polygon has zero (or degenerate) area.
    ZeroArea,
    /// The polygon has clockwise winding (negative signed area); counter-clockwise is required.
    Clockwise,
    /// The polygon has a reflex or collinear corner or wraps more than once, so it is not strictly
    /// convex.
    NonConvex,
    /// Two non-adjacent polygon edges intersect or adjacent edges fold back on each other.
    SelfIntersecting,
    /// Density or radius was non-finite or non-positive.
    InvalidParameter,
    /// No valid chains or segments were provided for a static outline.
    EmptyOutline,
    /// Building the output [`Compound`] failed.
    Compound(CompoundBuildError),
}

impl fmt::Display for PlanarPolygonError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooFewVertices => f.write_str("planar polygon requires at least 3 vertices"),
            Self::TooManyVertices => write!(
                f,
                "planar convex polygon exceeds the {MAX_PLANAR_POLYGON_VERTICES}-vertex limit"
            ),
            Self::InvalidSlab => f.write_str("planar slab thickness must be finite and positive"),
            Self::NonFinite => f.write_str("planar geometry contains non-finite or out-of-range coordinates"),
            Self::RepeatedVertex => {
                f.write_str("planar polygon contains repeated vertices or a zero-length edge")
            }
            Self::ZeroArea => f.write_str("planar polygon has zero area"),
            Self::Clockwise => {
                f.write_str("planar polygon is wound clockwise; counter-clockwise is required")
            }
            Self::NonConvex => f.write_str("planar polygon is not strictly convex"),
            Self::SelfIntersecting => f.write_str("planar polygon is self-intersecting"),
            Self::InvalidParameter => {
                f.write_str("planar mass or shape parameter must be finite and positive")
            }
            Self::EmptyOutline => f.write_str("planar static outline has no chains or segments"),
            Self::Compound(err) => write!(f, "planar compound build failed: {err}"),
        }
    }
}

impl std::error::Error for PlanarPolygonError {}

/// One oriented 2D polyline or closed loop used to build a static planar outline mesh
/// ([`build_planar_outline_mesh`]).
///
/// Solid geometry lies to the **left** of each directed segment `points[i] -> points[i + 1]`, so
/// the outward contact normal pointing into open space is the right-hand perpendicular
/// `(dy, -dx) / len`. This matches counter-clockwise solid islands and clockwise room cavities.
///
/// For open chains that continue across a tile-chunk boundary, set [`PlanarChain::ghost_prev`]
/// and/or [`PlanarChain::ghost_next`] to the adjacent chunk's continuing vertex so the seam uses
/// the true dihedral angle (flat when collinear) and produces no ghost snags.
#[derive(Clone, Debug, PartialEq)]
pub struct PlanarChain {
    /// Ordered 2D XY vertices along the boundary.
    pub points: Vec<[f32; 2]>,
    /// When `true`, closes the last vertex back to the first vertex as a smooth loop.
    pub closed: bool,
    /// Optional continuing vertex before `points[0]` across a chunk boundary (open chains only).
    pub ghost_prev: Option<[f32; 2]>,
    /// Optional continuing vertex after the last point across a chunk boundary (open chains only).
    pub ghost_next: Option<[f32; 2]>,
}

impl PlanarChain {
    /// An open chain of `points` with exposed endpoints (no chunk-border ghost continuations).
    #[must_use]
    pub fn open(points: Vec<[f32; 2]>) -> Self {
        Self {
            points,
            closed: false,
            ghost_prev: None,
            ghost_next: None,
        }
    }

    /// A closed boundary loop of `points` (solid on the left of each directed edge).
    #[must_use]
    pub fn closed(points: Vec<[f32; 2]>) -> Self {
        Self {
            points,
            closed: true,
            ghost_prev: None,
            ghost_next: None,
        }
    }

    /// Attach optional chunk-border ghost continuations to an open chain.
    #[must_use]
    pub fn with_ghosts(mut self, ghost_prev: Option<[f32; 2]>, ghost_next: Option<[f32; 2]>) -> Self {
        self.ghost_prev = ghost_prev;
        self.ghost_next = ghost_next;
        self
    }
}

#[inline]
fn point_ok(p: [f32; 2]) -> bool {
    p[0].is_finite() && p[1].is_finite() && p[0].abs() <= MAX_PLANAR_COORD && p[1].abs() <= MAX_PLANAR_COORD
}

#[inline]
fn orient_f64(a: [f32; 2], b: [f32; 2], c: [f32; 2]) -> f64 {
    let ax = f64::from(a[0]);
    let ay = f64::from(a[1]);
    let bx = f64::from(b[0]);
    let by = f64::from(b[1]);
    let cx = f64::from(c[0]);
    let cy = f64::from(c[1]);
    (bx - ax) * (cy - ay) - (by - ay) * (cx - ax)
}

#[inline]
fn canon_zero(x: f32) -> f32 {
    if x == 0.0 { 0.0 } else { x }
}

/// Build an analytical convex prism [`Hull`] spanning `z in [-slab/2, +slab/2]` directly from a
/// counter-clockwise 2D convex polygon in XY, without routing through `greedy_hull`.
///
/// The resulting hull has exact canonical topology:
/// - `2n` vertices: `0..n` on the top cap (`z = +slab/2`), `n..2n` on the bottom cap (`z = -slab/2`).
/// - `n + 2` faces: `0..n` side quads with outward normal `z == 0.0` exactly, face `n` top cap
///   with normal `(0, 0, +1)`, face `n + 1` bottom cap with normal `(0, 0, -1)`.
/// - `6n` half-edges (`3n` full edges).
/// - `center.z == 0.0` exactly.
///
/// # Errors
///
/// Returns [`PlanarPolygonError`] for invalid `slab`, `n < 3`, `n > MAX_PLANAR_POLYGON_VERTICES`,
/// non-finite or out-of-range coordinates, repeated vertices, zero area, clockwise winding, or
/// non-convex input.
pub fn build_planar_prism(vertices: &[[f32; 2]], slab: f32) -> Result<Hull, PlanarPolygonError> {
    if !PlanarDef::new(slab).is_valid() {
        return Err(PlanarPolygonError::InvalidSlab);
    }
    let n = vertices.len();
    if n < 3 {
        return Err(PlanarPolygonError::TooFewVertices);
    }
    if n > MAX_PLANAR_POLYGON_VERTICES {
        return Err(PlanarPolygonError::TooManyVertices);
    }
    for &v in vertices {
        if !point_ok(v) {
            return Err(PlanarPolygonError::NonFinite);
        }
    }
    // Reject any repeated point (consecutive or non-consecutive) and zero-length edges.
    for i in 0..n {
        let a = vertices[i];
        let b = vertices[(i + 1) % n];
        let dx = b[0] - a[0];
        let dy = b[1] - a[1];
        if dx * dx + dy * dy <= MIN_EDGE_LEN_SQ {
            return Err(PlanarPolygonError::RepeatedVertex);
        }
        for &other in &vertices[(i + 1)..n] {
            if canon_zero(a[0]).to_bits() == canon_zero(other[0]).to_bits()
                && canon_zero(a[1]).to_bits() == canon_zero(other[1]).to_bits()
            {
                return Err(PlanarPolygonError::RepeatedVertex);
            }
        }
    }

    // Signed twice-area shifted to `vertices[0]` for numerical conditioning.
    let origin = vertices[0];
    let mut area2_f64 = 0.0f64;
    for i in 1..(n - 1) {
        area2_f64 += orient_f64(origin, vertices[i], vertices[i + 1]);
    }
    if !area2_f64.is_finite() || area2_f64.abs() <= 1.0e-12 {
        return Err(PlanarPolygonError::ZeroArea);
    }
    if area2_f64 < 0.0 {
        return Err(PlanarPolygonError::Clockwise);
    }

    // Strict convexity and simplicity: every turn is strictly positive and every other vertex
    // lies strictly on the interior (left) side of every directed edge.
    for i in 0..n {
        let a = vertices[i];
        let b = vertices[(i + 1) % n];
        let c = vertices[(i + 2) % n];
        if orient_f64(a, b, c) <= 0.0 {
            return Err(PlanarPolygonError::NonConvex);
        }
        for (k, &vk) in vertices.iter().enumerate() {
            if k == i || k == (i + 1) % n {
                continue;
            }
            if orient_f64(a, b, vk) <= 0.0 {
                return Err(PlanarPolygonError::NonConvex);
            }
        }
    }

    let hz = 0.5 * slab;
    let mut points = Vec::with_capacity(2 * n);
    for &v in vertices {
        points.push(Vec3::new(canon_zero(v[0]), canon_zero(v[1]), hz));
    }
    for &v in vertices {
        points.push(Vec3::new(canon_zero(v[0]), canon_zero(v[1]), -hz));
    }

    // Face planes: `0..n` side faces (`z == 0.0` exactly), `n` top cap (`+Z`), `n + 1` bottom cap (`-Z`).
    let mut planes = Vec::with_capacity(n + 2);
    for i in 0..n {
        let a = vertices[i];
        let b = vertices[(i + 1) % n];
        let ex = b[0] - a[0];
        let ey = b[1] - a[1];
        let len = sqrt(ex * ex + ey * ey);
        if !(len.is_finite() && len > 0.0) {
            return Err(PlanarPolygonError::RepeatedVertex);
        }
        let inv = 1.0 / len;
        let nx = canon_zero(ey * inv);
        let ny = canon_zero(-ex * inv);
        let normal = Vec3::new(nx, ny, 0.0);
        let off_a = nx * a[0] + ny * a[1];
        let off_b = nx * b[0] + ny * b[1];
        let offset = canon_zero(0.5 * (off_a + off_b));
        planes.push(Plane { normal, offset });
    }
    planes.push(make_plane_from_normal_and_point(Vec3::Z, Vec3::new(0.0, 0.0, hz)));
    planes.push(make_plane_from_normal_and_point(
        -Vec3::Z,
        Vec3::new(0.0, 0.0, -hz),
    ));

    // Exact half-edge layout (`6n` half-edges, twins at `2k` and `2k + 1`):
    // - `0..2n`: top ring edges (`2*i` on top cap face `n`, `2*i + 1` on side face `i`).
    // - `2n..4n`: bottom ring edges (`2*(n+i)` on side face `i`, `2*(n+i) + 1` on bottom cap face `n+1`).
    // - `4n..6n`: vertical edges (`2*(2n+i)` up on side `(i+n-1)%n`, `2*(2n+i)+1` down on side `i`).
    let mut edges = vec![HullHalfEdge::default(); 6 * n];
    for i in 0..n {
        let next_i = (i + 1) % n;
        let prev_i = (i + n - 1) % n;

        let top_cap_edge = 2 * i;
        let side_top_edge = 2 * i + 1;
        let side_bot_edge = 2 * (n + i);
        let bot_cap_edge = 2 * (n + i) + 1;
        let vert_up_edge = 2 * (2 * n + i);
        let vert_down_edge = 2 * (2 * n + i) + 1;

        let next_vert_up = 2 * (2 * n + next_i);

        // Top cap loop: V_top(i) -> V_top(i+1).
        edges[top_cap_edge] = HullHalfEdge {
            next: (2 * next_i) as u8,
            twin: side_top_edge as u8,
            origin: i as u8,
            face: n as u8,
        };
        // Side quad `i` top edge: V_top(i+1) -> V_top(i).
        edges[side_top_edge] = HullHalfEdge {
            next: vert_down_edge as u8,
            twin: top_cap_edge as u8,
            origin: next_i as u8,
            face: i as u8,
        };
        // Side quad `i` bottom edge: V_bot(i) -> V_bot(i+1).
        edges[side_bot_edge] = HullHalfEdge {
            next: next_vert_up as u8,
            twin: bot_cap_edge as u8,
            origin: (n + i) as u8,
            face: i as u8,
        };
        // Bottom cap loop (CW in XY, CCW from -Z): V_bot(i+1) -> V_bot(i).
        edges[bot_cap_edge] = HullHalfEdge {
            next: (2 * (n + prev_i) + 1) as u8,
            twin: side_bot_edge as u8,
            origin: (n + next_i) as u8,
            face: (n + 1) as u8,
        };
        // Vertical edge up at vertex `i`: V_bot(i) -> V_top(i), on side face `prev_i`.
        edges[vert_up_edge] = HullHalfEdge {
            next: (2 * prev_i + 1) as u8,
            twin: vert_down_edge as u8,
            origin: (n + i) as u8,
            face: prev_i as u8,
        };
        // Vertical edge down at vertex `i`: V_top(i) -> V_bot(i), on side face `i`.
        edges[vert_down_edge] = HullHalfEdge {
            next: side_bot_edge as u8,
            twin: vert_up_edge as u8,
            origin: i as u8,
            face: i as u8,
        };
    }

    let mut hull_vertices = Vec::with_capacity(2 * n);
    for i in 0..n {
        hull_vertices.push(HullVertex { edge: (2 * i) as u8 });
    }
    for i in 0..n {
        hull_vertices.push(HullVertex {
            edge: (2 * (n + i)) as u8,
        });
    }

    let mut faces = Vec::with_capacity(n + 2);
    for i in 0..n {
        faces.push(HullFace {
            edge: (2 * (n + i)) as u8,
        });
    }
    faces.push(HullFace { edge: 0 });
    faces.push(HullFace {
        edge: (2 * n + 1) as u8,
    });

    // Edge cosines (`3n` full edges).
    let mut edge_cosines = Vec::with_capacity(3 * n);
    // Top ring and bottom ring edges meet the caps at 90 degrees.
    edge_cosines.resize(2 * n, 0.0);
    for i in 0..n {
        let prev_i = (i + n - 1) % n;
        edge_cosines.push(dot(planes[prev_i].normal, planes[i].normal));
    }

    // Exact 2D centroid, area, and second moments about the centroid for 3D bulk properties.
    let (area, cx, cy, i_xx_2d, i_yy_2d, i_xy_2d) = polygon_area_moments(vertices);
    if !(area.is_finite() && area > 0.0) {
        return Err(PlanarPolygonError::ZeroArea);
    }
    let center = Vec3::new(canon_zero(cx), canon_zero(cy), 0.0);

    let mut inner_radius = hz;
    for plane in &planes[..n] {
        let dist = plane.offset - dot(plane.normal, center);
        inner_radius = det_min(inner_radius, dist);
    }
    if !(inner_radius.is_finite() && inner_radius > 0.0) {
        return Err(PlanarPolygonError::ZeroArea);
    }

    let volume = area * slab;
    let izz_slab = slab * (i_xx_2d + i_yy_2d);
    let slab_zz = area * slab * slab * slab / 12.0;
    let ixx_slab = slab * i_yy_2d + slab_zz;
    let iyy_slab = slab * i_xx_2d + slab_zz;
    let ixy_slab = -slab * i_xy_2d;
    let central_inertia = Mat3 {
        cx: Vec3::new(ixx_slab, ixy_slab, 0.0),
        cy: Vec3::new(ixy_slab, iyy_slab, 0.0),
        cz: Vec3::new(0.0, 0.0, izz_slab),
    };
    let aabb = make_aabb(&points, 0.0);

    Ok(Hull {
        aabb,
        inner_radius,
        center,
        vertices: hull_vertices,
        points,
        edges,
        planes,
        faces,
        edge_cosines,
        volume,
        central_inertia,
    })
}

/// Compute `(area, cx, cy, integral_x2, integral_y2, integral_xy)` about the centroid of a CCW
/// 2D polygon, evaluated relative to `vertices[0]` in scalar `f32` to avoid cancellation.
fn polygon_area_moments(vertices: &[[f32; 2]]) -> (f32, f32, f32, f32, f32, f32) {
    let ref_p = vertices[0];
    let mut area2 = 0.0f32;
    let mut cx_sum = 0.0f32;
    let mut cy_sum = 0.0f32;
    let mut int_x2 = 0.0f32;
    let mut int_y2 = 0.0f32;
    let mut int_xy = 0.0f32;

    for i in 1..(vertices.len() - 1) {
        let e1x = vertices[i][0] - ref_p[0];
        let e1y = vertices[i][1] - ref_p[1];
        let e2x = vertices[i + 1][0] - ref_p[0];
        let e2y = vertices[i + 1][1] - ref_p[1];
        let d = e1x * e2y - e1y * e2x;
        area2 += d;
        cx_sum += d * (e1x + e2x);
        cy_sum += d * (e1y + e2y);
        int_x2 += d * (e1x * e1x + e1x * e2x + e2x * e2x);
        int_y2 += d * (e1y * e1y + e1y * e2y + e2y * e2y);
        int_xy += d * (2.0 * e1x * e1y + e1x * e2y + e2x * e1y + 2.0 * e2x * e2y);
    }

    let area = 0.5 * area2;
    if !(area > 0.0 && area.is_finite()) {
        return (0.0, ref_p[0], ref_p[1], 0.0, 0.0, 0.0);
    }
    let inv_3_area2 = 1.0 / (3.0 * area2);
    let lx = cx_sum * inv_3_area2;
    let ly = cy_sum * inv_3_area2;
    // Shift second moments from `ref_p` to the centroid `(lx, ly)` by the parallel-axis theorem.
    let i_x2 = int_x2 / 12.0 - area * lx * lx;
    let i_y2 = int_y2 / 12.0 - area * ly * ly;
    let i_xy = int_xy / 24.0 - area * lx * ly;
    (area, ref_p[0] + lx, ref_p[1] + ly, i_x2, i_y2, i_xy)
}

impl Hull {
    /// Build a convex planar prism hull analytically from a counter-clockwise 2D XY polygon and Z
    /// thickness `slab` (ADR-15433).
    ///
    /// See [`build_planar_prism`] for the exact vertex, face, plane, and half-edge layout.
    ///
    /// # Errors
    ///
    /// Returns [`PlanarPolygonError`] when `vertices` or `slab` fail validation.
    pub fn from_planar_polygon(vertices: &[[f32; 2]], slab: f32) -> Result<Self, PlanarPolygonError> {
        build_planar_prism(vertices, slab)
    }

    /// Build a centered planar box prism of half-extents `(hx, hy)` and Z thickness `slab`.
    ///
    /// # Errors
    ///
    /// Returns [`PlanarPolygonError`] when `hx`, `hy`, or `slab` are non-finite, non-positive, or
    /// exceed [`MAX_PLANAR_COORD`].
    pub fn make_planar_box(hx: f32, hy: f32, slab: f32) -> Result<Self, PlanarPolygonError> {
        if !(hx.is_finite() && hy.is_finite() && hx > 0.0 && hy > 0.0) {
            return Err(PlanarPolygonError::InvalidParameter);
        }
        let verts = [[-hx, -hy], [hx, -hy], [hx, hy], [-hx, hy]];
        build_planar_prism(&verts, slab)
    }

    /// True when this hull has the canonical analytical planar prism layout produced by
    /// [`Hull::from_planar_polygon`] or [`Hull::make_planar_box`].
    #[must_use]
    pub fn is_planar_prism(&self) -> bool {
        let pt_len = self.points.len();
        if pt_len < 6 || !pt_len.is_multiple_of(2) {
            return false;
        }
        let n = pt_len / 2;
        if !(3..=MAX_PLANAR_POLYGON_VERTICES).contains(&n)
            || self.faces.len() != n + 2
            || self.planes.len() != n + 2
            || self.edges.len() != 6 * n
            || self.center.z != 0.0
        {
            return false;
        }
        let top_plane = self.planes[n];
        let bot_plane = self.planes[n + 1];
        if top_plane.normal != Vec3::Z
            || bot_plane.normal != -Vec3::Z
            || self.faces[n].edge != 0
            || self.faces[n + 1].edge != (2 * n + 1) as u8
        {
            return false;
        }
        let hz = top_plane.offset;
        if !(hz.is_finite() && hz > 0.0) || bot_plane.offset != hz {
            return false;
        }
        for i in 0..n {
            let p_top = self.points[i];
            let p_bot = self.points[n + i];
            let p_next = self.points[(i + 1) % n];
            let ex = p_next.x - p_top.x;
            let ey = p_next.y - p_top.y;
            let pl = self.planes[i];
            if pl.normal.z != 0.0
                || self.faces[i].edge != (2 * (n + i)) as u8
                || p_top.z != hz
                || p_bot.z != -hz
                || p_top.x != p_bot.x
                || p_top.y != p_bot.y
                || ey * pl.normal.x - ex * pl.normal.y <= 0.0
            {
                return false;
            }
        }
        true
    }

    /// Number of 2D profile vertices if this hull is an analytical planar prism.
    #[must_use]
    pub fn planar_vertex_count(&self) -> Option<usize> {
        self.is_planar_prism().then_some(self.points.len() / 2)
    }

    /// The Z-axis slab thickness if this hull is an analytical planar prism.
    #[must_use]
    pub fn planar_slab(&self) -> Option<f32> {
        if !self.is_planar_prism() {
            return None;
        }
        let n = self.points.len() / 2;
        Some(2.0 * self.planes[n].offset)
    }
}

// -------------------------------------------------------------------------------------------------
// Planar areal mass properties
// -------------------------------------------------------------------------------------------------

/// Compute areal [`MassData`] for a counter-clockwise 2D polygon at areal `density` (kg/m²).
///
/// - `mass = density * area`
/// - `center = Vec3::new(cx, cy, 0.0)`
/// - `inertia = Mat3::diagonal(Izz, Izz, Izz)` where `Izz` is `density` times the polar second
///   moment of area about `(cx, cy)`. Using an isotropic diagonal keeps the 3×3 tensor finite,
///   symmetric positive definite, invertible, and non-gyroscopic while delivering exact 2D `Izz`.
///
/// The result does not depend on any Z slab thickness.
///
/// # Errors
///
/// Returns [`PlanarPolygonError`] when `density` is non-finite or non-positive, or when `vertices`
/// do not form a positive-area CCW polygon.
pub fn planar_polygon_mass(vertices: &[[f32; 2]], density: f32) -> Result<MassData, PlanarPolygonError> {
    if !(density.is_finite() && density > 0.0) {
        return Err(PlanarPolygonError::InvalidParameter);
    }
    let n = vertices.len();
    if n < 3 {
        return Err(PlanarPolygonError::TooFewVertices);
    }
    for &v in vertices {
        if !point_ok(v) {
            return Err(PlanarPolygonError::NonFinite);
        }
    }
    let origin = vertices[0];
    let mut area2_f64 = 0.0f64;
    for i in 1..(n - 1) {
        area2_f64 += orient_f64(origin, vertices[i], vertices[i + 1]);
    }
    if !area2_f64.is_finite() || area2_f64.abs() <= 1.0e-12 {
        return Err(PlanarPolygonError::ZeroArea);
    }
    if area2_f64 < 0.0 {
        return Err(PlanarPolygonError::Clockwise);
    }

    let (area, cx, cy, i_x2, i_y2, _) = polygon_area_moments(vertices);
    if !(area.is_finite() && area > 0.0) {
        return Err(PlanarPolygonError::ZeroArea);
    }
    let mass = density * area;
    let i_zz = density * (i_x2 + i_y2);
    if !(mass.is_finite() && mass > 0.0 && i_zz.is_finite() && i_zz > 0.0) {
        return Err(PlanarPolygonError::ZeroArea);
    }
    Ok(MassData {
        mass,
        center: Vec3::new(canon_zero(cx), canon_zero(cy), 0.0),
        inertia: Mat3::diagonal(i_zz, i_zz, i_zz),
    })
}

/// Compute areal [`MassData`] for a 2D circle at `center` with `radius` and areal `density`
/// (kg/m²): `mass = density * pi * r^2`, `Izz = 0.5 * mass * r^2`, `center.z == 0.0`.
///
/// # Errors
///
/// Returns [`PlanarPolygonError`] for non-finite coordinates or non-positive `radius`/`density`.
pub fn planar_circle_mass(
    center: [f32; 2],
    radius: f32,
    density: f32,
) -> Result<MassData, PlanarPolygonError> {
    if !point_ok(center) {
        return Err(PlanarPolygonError::NonFinite);
    }
    if !(radius.is_finite() && radius > 0.0 && density.is_finite() && density > 0.0) {
        return Err(PlanarPolygonError::InvalidParameter);
    }
    let area = PI * radius * radius;
    let mass = density * area;
    let i_zz = 0.5 * mass * radius * radius;
    if !(mass.is_finite() && mass > 0.0 && i_zz.is_finite() && i_zz > 0.0) {
        return Err(PlanarPolygonError::InvalidParameter);
    }
    Ok(MassData {
        mass,
        center: Vec3::new(canon_zero(center[0]), canon_zero(center[1]), 0.0),
        inertia: Mat3::diagonal(i_zz, i_zz, i_zz),
    })
}

/// Compute areal [`MassData`] for a 2D capsule (stadium) around segment `center1..center2` with
/// `radius` and areal `density` (kg/m²), `center.z == 0.0`.
///
/// Combines the exact polar second moment of the central `L x 2r` rectangle and the two
/// semicircular endcaps shifted outward by `L / 2`:
/// `Izz = m_rect * (L^2 + 4 r^2) / 12 + m_circle * (0.5 r^2 + h^2 + (8 / (3 pi)) h r)`,
/// where `h = L / 2`.
///
/// # Errors
///
/// Returns [`PlanarPolygonError`] for non-finite coordinates or non-positive `radius`/`density`.
pub fn planar_capsule_mass(
    center1: [f32; 2],
    center2: [f32; 2],
    radius: f32,
    density: f32,
) -> Result<MassData, PlanarPolygonError> {
    if !point_ok(center1) || !point_ok(center2) {
        return Err(PlanarPolygonError::NonFinite);
    }
    if !(radius.is_finite() && radius > 0.0 && density.is_finite() && density > 0.0) {
        return Err(PlanarPolygonError::InvalidParameter);
    }
    let dx = center2[0] - center1[0];
    let dy = center2[1] - center1[1];
    let len = sqrt(dx * dx + dy * dy);
    let h = 0.5 * len;
    let r2 = radius * radius;

    let area_rect = 2.0 * radius * len;
    let mass_rect = density * area_rect;
    let i_rect = mass_rect * (len * len + 4.0 * r2) / 12.0;

    let area_circle = PI * r2;
    let mass_circle = density * area_circle;
    let i_caps = mass_circle * (0.5 * r2 + h * h + (8.0 / (3.0 * PI)) * h * radius);

    let mass = mass_rect + mass_circle;
    let i_zz = i_rect + i_caps;
    if !(mass.is_finite() && mass > 0.0 && i_zz.is_finite() && i_zz > 0.0) {
        return Err(PlanarPolygonError::InvalidParameter);
    }
    let cx = 0.5 * (center1[0] + center2[0]);
    let cy = 0.5 * (center1[1] + center2[1]);
    Ok(MassData {
        mass,
        center: Vec3::new(canon_zero(cx), canon_zero(cy), 0.0),
        inertia: Mat3::diagonal(i_zz, i_zz, i_zz),
    })
}

/// Compute areal [`MassData`] for any planar [`Shape`] at areal `density` (kg/m²).
///
/// Static-only shapes (`HalfSpace`, `Mesh`, `HeightField`), non-planar hulls, and non-positive
/// densities return zero mass and inertia. Compounds aggregate their children in 2D using the
/// planar parallel-axis theorem and preserve `center.z == 0.0`.
#[must_use]
pub fn planar_shape_mass(shape: &Shape, density: f32) -> MassData {
    let zero = MassData {
        mass: 0.0,
        center: Vec3::ZERO,
        inertia: Mat3::ZERO,
    };
    if !(density.is_finite() && density > 0.0) {
        return zero;
    }
    match shape {
        Shape::Sphere(s) => planar_circle_mass([s.center.x, s.center.y], s.radius, density).unwrap_or(zero),
        Shape::Capsule(c) => planar_capsule_mass(
            [c.center1.x, c.center1.y],
            [c.center2.x, c.center2.y],
            c.radius,
            density,
        )
        .unwrap_or(zero),
        Shape::Hull(h) => {
            if !h.is_planar_prism() {
                return zero;
            }
            let n = h.points.len() / 2;
            let mut profile = [[0.0f32; 2]; MAX_PLANAR_POLYGON_VERTICES];
            for (dst, src) in profile.iter_mut().zip(&h.points[..n]) {
                *dst = [src.x, src.y];
            }
            planar_polygon_mass(&profile[..n], density).unwrap_or(zero)
        }
        Shape::Compound(c) => {
            let mut total_mass = 0.0f32;
            let mut weighted_cx = 0.0f32;
            let mut weighted_cy = 0.0f32;
            let mut children_md = Vec::with_capacity(c.children().len());
            for child in c.children() {
                let md = planar_shape_mass(&child.shape, density);
                if !(md.mass > 0.0 && md.mass.is_finite()) {
                    continue;
                }
                let world_c = child.transform.apply(md.center);
                let cx = canon_zero(world_c.x);
                let cy = canon_zero(world_c.y);
                total_mass += md.mass;
                weighted_cx += md.mass * cx;
                weighted_cy += md.mass * cy;
                children_md.push((md.mass, cx, cy, md.inertia.cz.z));
            }
            if !(total_mass > 0.0 && total_mass.is_finite()) {
                return zero;
            }
            let cx_tot = canon_zero(weighted_cx / total_mass);
            let cy_tot = canon_zero(weighted_cy / total_mass);
            let mut total_izz = 0.0f32;
            for (m, cx, cy, izz) in children_md {
                let dx = cx - cx_tot;
                let dy = cy - cy_tot;
                total_izz += izz + m * (dx * dx + dy * dy);
            }
            if !(total_izz > 0.0 && total_izz.is_finite()) {
                return zero;
            }
            MassData {
                mass: total_mass,
                center: Vec3::new(cx_tot, cy_tot, 0.0),
                inertia: Mat3::diagonal(total_izz, total_izz, total_izz),
            }
        }
        Shape::HalfSpace(_) | Shape::Mesh(_) | Shape::HeightField(_) => zero,
    }
}

// -------------------------------------------------------------------------------------------------
// Exact integer-predicate concave polygon decomposition
// -------------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct GridPoint {
    x: i64,
    y: i64,
}

#[inline]
fn quantize_coord(x: f32) -> i64 {
    let scaled = f64::from(x) * DECOMPOSE_SCALE_F64;
    if scaled >= 0.0 {
        (scaled + 0.5) as i64
    } else {
        -((-scaled + 0.5) as i64)
    }
}

#[inline]
fn dequantize_point(p: GridPoint) -> [f32; 2] {
    [
        canon_zero((p.x as f64 / DECOMPOSE_SCALE_F64) as f32),
        canon_zero((p.y as f64 / DECOMPOSE_SCALE_F64) as f32),
    ]
}

#[inline]
fn orient128(a: GridPoint, b: GridPoint, c: GridPoint) -> i128 {
    let abx = i128::from(b.x) - i128::from(a.x);
    let aby = i128::from(b.y) - i128::from(a.y);
    let acx = i128::from(c.x) - i128::from(a.x);
    let acy = i128::from(c.y) - i128::from(a.y);
    abx * acy - aby * acx
}

#[inline]
fn dot128(a: GridPoint, b: GridPoint, c: GridPoint) -> i128 {
    let abx = i128::from(b.x) - i128::from(a.x);
    let aby = i128::from(b.y) - i128::from(a.y);
    let bcx = i128::from(c.x) - i128::from(b.x);
    let bcy = i128::from(c.y) - i128::from(b.y);
    abx * bcx + aby * bcy
}

#[inline]
fn dist_sq128(a: GridPoint, b: GridPoint) -> i128 {
    let dx = i128::from(b.x) - i128::from(a.x);
    let dy = i128::from(b.y) - i128::from(a.y);
    dx * dx + dy * dy
}

#[inline]
fn point_on_segment_closed(a: GridPoint, b: GridPoint, p: GridPoint) -> bool {
    if orient128(a, b, p) != 0 {
        return false;
    }
    let min_x = a.x.min(b.x);
    let max_x = a.x.max(b.x);
    let min_y = a.y.min(b.y);
    let max_y = a.y.max(b.y);
    p.x >= min_x && p.x <= max_x && p.y >= min_y && p.y <= max_y
}

fn segments_intersect_closed(a: GridPoint, b: GridPoint, c: GridPoint, d: GridPoint) -> bool {
    // Bounding-box quick reject.
    if a.x.max(b.x) < c.x.min(d.x)
        || c.x.max(d.x) < a.x.min(b.x)
        || a.y.max(b.y) < c.y.min(d.y)
        || c.y.max(d.y) < a.y.min(b.y)
    {
        return false;
    }
    let o1 = orient128(a, b, c);
    let o2 = orient128(a, b, d);
    let o3 = orient128(c, d, a);
    let o4 = orient128(c, d, b);

    if ((o1 > 0 && o2 < 0) || (o1 < 0 && o2 > 0)) && ((o3 > 0 && o4 < 0) || (o3 < 0 && o4 > 0)) {
        return true;
    }
    (o1 == 0 && point_on_segment_closed(a, b, c))
        || (o2 == 0 && point_on_segment_closed(a, b, d))
        || (o3 == 0 && point_on_segment_closed(c, d, a))
        || (o4 == 0 && point_on_segment_closed(c, d, b))
}

#[inline]
fn point_in_triangle_closed(a: GridPoint, b: GridPoint, c: GridPoint, p: GridPoint) -> bool {
    orient128(a, b, p) >= 0 && orient128(b, c, p) >= 0 && orient128(c, a, p) >= 0
}

fn canonicalize_index_ring(ring: &mut [usize], pts: &[GridPoint]) {
    if ring.is_empty() {
        return;
    }
    let mut best_pos = 0usize;
    let mut best_pt = pts[ring[0]];
    for (pos, &idx) in ring.iter().enumerate().skip(1) {
        let p = pts[idx];
        if p < best_pt {
            best_pt = p;
            best_pos = pos;
        }
    }
    ring.rotate_left(best_pos);
}

/// Decompose a simple (convex or concave) counter-clockwise 2D polygon into deterministic convex
/// 2D pieces, each having at most `max_vertices` vertices (where `3 <= max_vertices <=
/// MAX_PLANAR_POLYGON_VERTICES`).
///
/// The algorithm quantizes input points to [`PLANAR_DECOMPOSE_QUANTUM`], rotates the ring to the
/// lexicographically smallest grid point, validates simplicity with exact `i128` predicates,
/// triangulates by deterministic shortest-diagonal ear clipping, and merges triangles across
/// internal diagonals (Hertel-Mehlhorn) in longest-diagonal order while the union remains strictly
/// convex and within `max_vertices`.
///
/// # Errors
///
/// Returns [`PlanarPolygonError`] for invalid `max_vertices`, fewer than 3 vertices, non-finite
/// coordinates, repeated vertices, self-intersections, zero area, or clockwise winding.
pub fn decompose_planar_polygon_2d(
    vertices: &[[f32; 2]],
    max_vertices: usize,
) -> Result<Vec<Vec<[f32; 2]>>, PlanarPolygonError> {
    if !(3..=MAX_PLANAR_POLYGON_VERTICES).contains(&max_vertices) {
        return Err(PlanarPolygonError::TooManyVertices);
    }
    let n = vertices.len();
    if n < 3 {
        return Err(PlanarPolygonError::TooFewVertices);
    }
    let mut raw_pts = Vec::with_capacity(n);
    let mut seen = BTreeSet::new();
    for &v in vertices {
        if !point_ok(v) {
            return Err(PlanarPolygonError::NonFinite);
        }
        let gp = GridPoint {
            x: quantize_coord(v[0]),
            y: quantize_coord(v[1]),
        };
        if !seen.insert(gp) {
            return Err(PlanarPolygonError::RepeatedVertex);
        }
        raw_pts.push(gp);
    }

    // If all vertices are collinear on a single line, the ring has zero area.
    if raw_pts[2..]
        .iter()
        .all(|&p| orient128(raw_pts[0], raw_pts[1], p) == 0)
    {
        return Err(PlanarPolygonError::ZeroArea);
    }

    // Check adjacent foldbacks and all non-adjacent edge intersections with exact `i128` predicates.
    for i in 0..n {
        let a = raw_pts[i];
        let b = raw_pts[(i + 1) % n];
        let c = raw_pts[(i + 2) % n];
        if orient128(a, b, c) == 0 && dot128(a, b, c) < 0 {
            return Err(PlanarPolygonError::SelfIntersecting);
        }
        for j in (i + 2)..n {
            if i == 0 && j == n - 1 {
                continue;
            }
            let p = raw_pts[j];
            let q = raw_pts[(j + 1) % n];
            if segments_intersect_closed(a, b, p, q) {
                return Err(PlanarPolygonError::SelfIntersecting);
            }
        }
    }

    // Exact signed twice-area.
    let mut area2 = 0i128;
    for i in 0..n {
        let a = raw_pts[i];
        let b = raw_pts[(i + 1) % n];
        area2 += i128::from(a.x) * i128::from(b.y) - i128::from(b.x) * i128::from(a.y);
    }
    if area2 == 0 {
        return Err(PlanarPolygonError::ZeroArea);
    }
    if area2 < 0 {
        return Err(PlanarPolygonError::Clockwise);
    }

    // Remove redundant collinear vertices (strictly forward continuation) so all convex pieces
    // have strictly positive edge turns, then rotate to the unique lexicographically smallest
    // vertex so cyclic rotations of the input produce identical pieces.
    let mut cleaned = Vec::with_capacity(n);
    for i in 0..n {
        let prev = raw_pts[(i + n - 1) % n];
        let cur = raw_pts[i];
        let next = raw_pts[(i + 1) % n];
        if orient128(prev, cur, next) != 0 {
            cleaned.push(cur);
        }
    }
    if cleaned.len() < 3 {
        return Err(PlanarPolygonError::ZeroArea);
    }
    let mut min_idx = 0usize;
    for i in 1..cleaned.len() {
        if cleaned[i] < cleaned[min_idx] {
            min_idx = i;
        }
    }
    cleaned.rotate_left(min_idx);
    let pts = cleaned;

    // Deterministic ear clipping using exact `i128` predicates.
    let mut ring: Vec<usize> = (0..pts.len()).collect();
    let mut polys: Vec<Vec<usize>> = Vec::with_capacity(pts.len().saturating_sub(2));

    while ring.len() > 3 {
        let m = ring.len();
        let mut best_ear: Option<(usize, i128, (usize, usize, usize))> = None;

        for k in 0..m {
            let ia = ring[(k + m - 1) % m];
            let ib = ring[k];
            let ic = ring[(k + 1) % m];
            let (a, b, c) = (pts[ia], pts[ib], pts[ic]);
            if orient128(a, b, c) <= 0 {
                continue;
            }
            let mut blocked = false;
            for &idx in &ring {
                if idx == ia || idx == ib || idx == ic {
                    continue;
                }
                if point_in_triangle_closed(a, b, c, pts[idx]) {
                    blocked = true;
                    break;
                }
            }
            if blocked {
                continue;
            }
            let diag_sq = dist_sq128(a, c);
            let tie = (ia, ib, ic);
            if best_ear
                .is_none_or(|(_, best_d, best_tie)| diag_sq < best_d || (diag_sq == best_d && tie < best_tie))
            {
                best_ear = Some((k, diag_sq, tie));
            }
        }

        let Some((ear_pos, _, _)) = best_ear else {
            return Err(PlanarPolygonError::SelfIntersecting);
        };
        let ia = ring[(ear_pos + m - 1) % m];
        let ib = ring[ear_pos];
        let ic = ring[(ear_pos + 1) % m];
        let mut tri = vec![ia, ib, ic];
        canonicalize_index_ring(&mut tri, &pts);
        polys.push(tri);
        ring.remove(ear_pos);
    }

    if ring.len() == 3 {
        if orient128(pts[ring[0]], pts[ring[1]], pts[ring[2]]) <= 0 {
            return Err(PlanarPolygonError::ZeroArea);
        }
        canonicalize_index_ring(&mut ring, &pts);
        polys.push(ring);
    }

    // Hertel-Mehlhorn convex merging across shared internal diagonals.
    struct MergeCandidate {
        diag_sq: i128,
        key: (usize, usize),
        pi: usize,
        pj: usize,
        merged: Vec<usize>,
    }
    loop {
        // Map directed edge `(u, v)` -> `(poly_index, edge_position_in_poly)`.
        let mut dir_edges: BTreeMap<(usize, usize), (usize, usize)> = BTreeMap::new();
        for (pi, poly) in polys.iter().enumerate() {
            let plen = poly.len();
            for e in 0..plen {
                dir_edges.insert((poly[e], poly[(e + 1) % plen]), (pi, e));
            }
        }

        let mut best_merge: Option<MergeCandidate> = None;

        for (&(u, v), &(pi, ei)) in &dir_edges {
            if u >= v {
                continue;
            }
            let Some(&(pj, ej)) = dir_edges.get(&(v, u)) else {
                continue;
            };
            if pi == pj {
                continue;
            }
            let Some(merged) = try_merge_convex(&polys[pi], ei, &polys[pj], ej, &pts, max_vertices) else {
                continue;
            };
            let diag_sq = dist_sq128(pts[u], pts[v]);
            let key = (u, v);
            let better = match &best_merge {
                None => true,
                Some(best) => diag_sq > best.diag_sq || (diag_sq == best.diag_sq && key < best.key),
            };
            if better {
                best_merge = Some(MergeCandidate {
                    diag_sq,
                    key,
                    pi,
                    pj,
                    merged,
                });
            }
        }

        let Some(mut best) = best_merge else {
            break;
        };
        canonicalize_index_ring(&mut best.merged, &pts);
        let (lo, hi) = if best.pi < best.pj {
            (best.pi, best.pj)
        } else {
            (best.pj, best.pi)
        };
        polys[lo] = best.merged;
        polys.remove(hi);
    }

    // Canonical piece order: sort by canonical vertex index sequence.
    polys.sort();

    let mut out = Vec::with_capacity(polys.len());
    for poly in polys {
        let mut verts = Vec::with_capacity(poly.len());
        for idx in poly {
            verts.push(dequantize_point(pts[idx]));
        }
        out.push(verts);
    }
    Ok(out)
}

/// Attempt to merge CCW convex polygon `p` (sharing directed edge `u -> v` at `ei`) with CCW
/// convex polygon `q` (sharing reverse edge `v -> u` at `ej`). Returns the strictly convex merged
/// ring when all turns are non-negative, collinear diagonal endpoints are stripped, and the result
/// has `3..=max_vertices` vertices.
fn try_merge_convex(
    p: &[usize],
    ei: usize,
    q: &[usize],
    ej: usize,
    pts: &[GridPoint],
    max_vertices: usize,
) -> Option<Vec<usize>> {
    let pn = p.len();
    let qn = q.len();
    let u = p[ei];
    let v = p[(ei + 1) % pn];
    debug_assert_eq!(q[ej], v);
    debug_assert_eq!(q[(ej + 1) % qn], u);

    let prev_u_p = p[(ei + pn - 1) % pn];
    let next_u_q = q[(ej + 2) % qn];
    let turn_u = orient128(pts[prev_u_p], pts[u], pts[next_u_q]);
    if turn_u < 0 {
        return None;
    }

    let prev_v_q = q[(ej + qn - 1) % qn];
    let next_v_p = p[(ei + 2) % pn];
    let turn_v = orient128(pts[prev_v_q], pts[v], pts[next_v_p]);
    if turn_v < 0 {
        return None;
    }

    // Walk around `p` from `v` (skipping `u -> v`) and around `q` from `u` (skipping `v -> u`),
    // omitting `u` or `v` when the merged boundary is collinear through that endpoint.
    let mut merged = Vec::with_capacity(pn + qn - 2);
    if turn_v > 0 {
        merged.push(v);
    }
    for k in 2..pn {
        let idx = p[(ei + k) % pn];
        if idx == u {
            break;
        }
        merged.push(idx);
    }
    if turn_u > 0 {
        merged.push(u);
    }
    for k in 2..qn {
        let idx = q[(ej + k) % qn];
        if idx == v {
            break;
        }
        merged.push(idx);
    }

    let m = merged.len();
    if m < 3 || m > max_vertices {
        return None;
    }
    // Verify strict convexity of every corner of the merged ring.
    for i in 0..m {
        let a = pts[merged[i]];
        let b = pts[merged[(i + 1) % m]];
        let c = pts[merged[(i + 2) % m]];
        if orient128(a, b, c) <= 0 {
            return None;
        }
    }
    Some(merged)
}

/// Decompose a simple counter-clockwise 2D polygon into convex planar prisms wrapped in a
/// [`Compound`] (at most [`MAX_PLANAR_POLYGON_VERTICES`] vertices per piece).
///
/// # Errors
///
/// Returns [`PlanarPolygonError`] on invalid `slab`, self-intersection, zero area, clockwise
/// winding, repeated vertices, or non-finite coordinates.
pub fn decompose_planar_polygon(vertices: &[[f32; 2]], slab: f32) -> Result<Compound, PlanarPolygonError> {
    decompose_planar_polygon_with_limit(vertices, slab, MAX_PLANAR_POLYGON_VERTICES)
}

/// Like [`decompose_planar_polygon`], with an explicit per-piece vertex ceiling
/// (`3 <= max_vertices <= MAX_PLANAR_POLYGON_VERTICES`).
///
/// # Errors
///
/// Returns [`PlanarPolygonError`] on invalid inputs.
pub fn decompose_planar_polygon_with_limit(
    vertices: &[[f32; 2]],
    slab: f32,
    max_vertices: usize,
) -> Result<Compound, PlanarPolygonError> {
    if !PlanarDef::new(slab).is_valid() {
        return Err(PlanarPolygonError::InvalidSlab);
    }
    let pieces = decompose_planar_polygon_2d(vertices, max_vertices)?;
    let mut children = Vec::with_capacity(pieces.len());
    for piece in pieces {
        let hull = build_planar_prism(&piece, slab)?;
        children.push(CompoundChild::new(Shape::Hull(hull), Transform::IDENTITY));
    }
    Compound::new(children).map_err(PlanarPolygonError::Compound)
}

// -------------------------------------------------------------------------------------------------
// Static planar outline mesh with smooth internal & chunk-border Voronoi adjacency
// -------------------------------------------------------------------------------------------------

/// Build a static planar outline [`Mesh`] from one or more oriented [`PlanarChain`] polylines or
/// closed loops extruded to `z in [-slab/2, +slab/2]`.
///
/// Each chain edge `v1 -> v2` becomes two vertical ribbon triangles with outward normal
/// `(dy, -dx, 0) / len` (solid on the left). Shared internal joints receive their exact quantized
/// dihedral angles from [`MeshData::build`]; open chain endpoints that supply
/// [`PlanarChain::ghost_prev`] or [`PlanarChain::ghost_next`] patch their vertical boundary edge's
/// dihedral angle and concavity flags so abutting chunks join seamlessly without ghost collisions.
///
/// # Errors
///
/// Returns [`PlanarPolygonError`] when `slab` is invalid, `chains` is empty, a chain has too few
/// vertices, coordinates are non-finite, or any segment or ghost continuation has zero length.
pub fn build_planar_outline_mesh(chains: &[PlanarChain], slab: f32) -> Result<Mesh, PlanarPolygonError> {
    if !PlanarDef::new(slab).is_valid() {
        return Err(PlanarPolygonError::InvalidSlab);
    }
    if chains.is_empty() {
        return Err(PlanarPolygonError::EmptyOutline);
    }

    let hz = 0.5 * slab;
    let mut vertices: Vec<Vec3> = Vec::new();
    let mut indices: Vec<u32> = Vec::new();
    let mut vert_map: BTreeMap<(u32, u32, u32), u32> = BTreeMap::new();

    let mut intern = |p: Vec3| -> u32 {
        let key = (
            canon_zero(p.x).to_bits(),
            canon_zero(p.y).to_bits(),
            canon_zero(p.z).to_bits(),
        );
        if let Some(&idx) = vert_map.get(&key) {
            idx
        } else {
            let idx = vertices.len() as u32;
            vertices.push(Vec3::new(canon_zero(p.x), canon_zero(p.y), canon_zero(p.z)));
            vert_map.insert(key, idx);
            idx
        }
    };

    // Pending ghost-boundary patches: `(edge_a_idx, edge_b_idx, v1_xy, v2_xy, ghost_normal)`.
    struct GhostPatch {
        v1_xy: [f32; 2],
        v2_xy: [f32; 2],
        at_start: bool,
        ghost_normal: Vec3,
    }
    let mut ghost_patches: Vec<GhostPatch> = Vec::new();
    let mut segment_count = 0usize;

    for chain in chains {
        let min_pts = if chain.closed { 3 } else { 2 };
        if chain.points.len() < min_pts {
            return Err(PlanarPolygonError::TooFewVertices);
        }
        for &p in &chain.points {
            if !point_ok(p) {
                return Err(PlanarPolygonError::NonFinite);
            }
        }
        let segs = if chain.closed {
            chain.points.len()
        } else {
            chain.points.len() - 1
        };
        for s in 0..segs {
            let a = chain.points[s];
            let b = chain.points[(s + 1) % chain.points.len()];
            let dx = b[0] - a[0];
            let dy = b[1] - a[1];
            if dx * dx + dy * dy <= MIN_EDGE_LEN_SQ {
                return Err(PlanarPolygonError::RepeatedVertex);
            }
            let a_bot = intern(Vec3::new(a[0], a[1], -hz));
            let b_bot = intern(Vec3::new(b[0], b[1], -hz));
            let b_top = intern(Vec3::new(b[0], b[1], hz));
            let a_top = intern(Vec3::new(a[0], a[1], hz));

            // Lower triangle: (a,-hz), (b,-hz), (b,+hz) -> outward normal (dy, -dx, 0) / len.
            // Edge 1 (`b_bot -> b_top`) is the vertical edge at `b`.
            indices.extend_from_slice(&[a_bot, b_bot, b_top]);
            // Upper triangle: (a,-hz), (b,+hz), (a,+hz) -> outward normal (dy, -dx, 0) / len.
            // Edge 2 (`a_top -> a_bot`) is the vertical edge at `a`.
            indices.extend_from_slice(&[a_bot, b_top, a_top]);
            segment_count += 1;
        }

        if !chain.closed {
            if let Some(gp) = chain.ghost_prev {
                if !point_ok(gp) {
                    return Err(PlanarPolygonError::NonFinite);
                }
                let v1 = chain.points[0];
                let v2 = chain.points[1];
                let gx = v1[0] - gp[0];
                let gy = v1[1] - gp[1];
                let glen = sqrt(gx * gx + gy * gy);
                if !(glen.is_finite() && glen * glen > MIN_EDGE_LEN_SQ) {
                    return Err(PlanarPolygonError::RepeatedVertex);
                }
                let inv = 1.0 / glen;
                let ghost_normal = Vec3::new(canon_zero(gy * inv), canon_zero(-gx * inv), 0.0);
                ghost_patches.push(GhostPatch {
                    v1_xy: v1,
                    v2_xy: v2,
                    at_start: true,
                    ghost_normal,
                });
            }
            if let Some(gn) = chain.ghost_next {
                if !point_ok(gn) {
                    return Err(PlanarPolygonError::NonFinite);
                }
                let k = chain.points.len();
                let v1 = chain.points[k - 2];
                let v2 = chain.points[k - 1];
                let gx = gn[0] - v2[0];
                let gy = gn[1] - v2[1];
                let glen = sqrt(gx * gx + gy * gy);
                if !(glen.is_finite() && glen * glen > MIN_EDGE_LEN_SQ) {
                    return Err(PlanarPolygonError::RepeatedVertex);
                }
                let inv = 1.0 / glen;
                let ghost_normal = Vec3::new(canon_zero(gy * inv), canon_zero(-gx * inv), 0.0);
                ghost_patches.push(GhostPatch {
                    v1_xy: v1,
                    v2_xy: v2,
                    at_start: false,
                    ghost_normal,
                });
            }
        }
    }

    if segment_count == 0 {
        return Err(PlanarPolygonError::EmptyOutline);
    }

    let def = MeshDef::new(&vertices, &indices);
    let mut data = MeshData::build(&def).ok_or(PlanarPolygonError::ZeroArea)?;

    // Patch ghost-boundary vertical edges with exact quantized dihedral angles and flags.
    for patch in &ghost_patches {
        let k_v1 = (
            canon_zero(patch.v1_xy[0]).to_bits(),
            canon_zero(patch.v1_xy[1]).to_bits(),
        );
        let k_v2 = (
            canon_zero(patch.v2_xy[0]).to_bits(),
            canon_zero(patch.v2_xy[1]).to_bits(),
        );

        for (tri_idx, tri) in data.triangles.iter().enumerate() {
            let p0 = data.vertices[tri.index1 as usize];
            let p1 = data.vertices[tri.index2 as usize];
            let p2 = data.vertices[tri.index3 as usize];

            if patch.at_start {
                // Upper triangle: p0=(v1,-hz), p1=(v2,+hz), p2=(v1,+hz); vertical edge 2 is p2->p0.
                let is_upper = p0.z < 0.0
                    && p1.z > 0.0
                    && p2.z > 0.0
                    && (p0.x.to_bits(), p0.y.to_bits()) == k_v1
                    && (p2.x.to_bits(), p2.y.to_bits()) == k_v1
                    && (p1.x.to_bits(), p1.y.to_bits()) == k_v2;
                if !is_upper {
                    continue;
                }
                let n1 = (p1 - p0).cross(p2 - p0).normalize();
                let edge_vec = p0 - p2;
                let outward = edge_vec.cross(n1);
                let ay = patch.ghost_normal.dot(outward);
                let ax = patch.ghost_normal.dot(n1) * sqrt(edge_vec.dot(edge_vec));
                let angle = box3d_atan2(ay, ax);
                let quantized = quantize_edge_angle(angle);
                data.edge_angles[3 * tri_idx + 2] = quantized;

                let cos_angle = n1.dot(patch.ghost_normal);
                if cos_angle > COS_5_DEG {
                    data.flags[tri_idx] |= CONCAVE_EDGE_3 | INVERSE_CONCAVE_EDGE_3;
                    if !data.vertex_flags.is_empty() {
                        data.vertex_flags[tri.index1 as usize] |= VERTEX_FLAT;
                        data.vertex_flags[tri.index3 as usize] |= VERTEX_FLAT;
                    }
                } else if quantized < 0 {
                    data.flags[tri_idx] |= CONCAVE_EDGE_3;
                    if !data.vertex_flags.is_empty() {
                        data.vertex_flags[tri.index1 as usize] |= VERTEX_CONCAVE;
                        data.vertex_flags[tri.index3 as usize] |= VERTEX_CONCAVE;
                    }
                }
                break;
            } else {
                // Lower triangle: p0=(v1,-hz), p1=(v2,-hz), p2=(v2,+hz); vertical edge 1 is p1->p2.
                let is_lower = p0.z < 0.0
                    && p1.z < 0.0
                    && p2.z > 0.0
                    && (p0.x.to_bits(), p0.y.to_bits()) == k_v1
                    && (p1.x.to_bits(), p1.y.to_bits()) == k_v2
                    && (p2.x.to_bits(), p2.y.to_bits()) == k_v2;
                if !is_lower {
                    continue;
                }
                let n1 = (p1 - p0).cross(p2 - p0).normalize();
                let edge_vec = p2 - p1;
                let outward = edge_vec.cross(n1);
                let ay = patch.ghost_normal.dot(outward);
                let ax = patch.ghost_normal.dot(n1) * sqrt(edge_vec.dot(edge_vec));
                let angle = box3d_atan2(ay, ax);
                let quantized = quantize_edge_angle(angle);
                data.edge_angles[3 * tri_idx + 1] = quantized;

                let cos_angle = n1.dot(patch.ghost_normal);
                if cos_angle > COS_5_DEG {
                    data.flags[tri_idx] |= CONCAVE_EDGE_2 | INVERSE_CONCAVE_EDGE_2;
                    if !data.vertex_flags.is_empty() {
                        data.vertex_flags[tri.index2 as usize] |= VERTEX_FLAT;
                        data.vertex_flags[tri.index3 as usize] |= VERTEX_FLAT;
                    }
                } else if quantized < 0 {
                    data.flags[tri_idx] |= CONCAVE_EDGE_2;
                    if !data.vertex_flags.is_empty() {
                        data.vertex_flags[tri.index2 as usize] |= VERTEX_CONCAVE;
                        data.vertex_flags[tri.index3 as usize] |= VERTEX_CONCAVE;
                    }
                }
                break;
            }
        }
    }

    Ok(Mesh::from_data(Arc::new(data)))
}

impl Mesh {
    /// Build a static planar outline mesh from oriented 2D chains with smooth internal and
    /// chunk-border Voronoi adjacency (ADR-15433).
    ///
    /// # Errors
    ///
    /// Returns [`PlanarPolygonError`] on invalid chains or slab thickness.
    pub fn from_planar_outline(chains: &[PlanarChain], slab: f32) -> Result<Self, PlanarPolygonError> {
        build_planar_outline_mesh(chains, slab)
    }

    /// True when every triangle in this mesh is a vertical planar-outline ribbon triangle straddling
    /// `z = 0` (`normal.z == 0.0`, one bottom-to-top vertical edge).
    #[must_use]
    pub fn is_planar_outline(&self) -> bool {
        if self.data.triangles.is_empty() || self.data.edge_angles.len() != 3 * self.data.triangles.len() {
            return false;
        }
        if self.scale.x * self.scale.y * self.scale.z <= 0.0 {
            return false;
        }
        self.data.triangles.iter().all(|tri| {
            let a = self.data.vertices[tri.index1 as usize];
            let b = self.data.vertices[tri.index2 as usize];
            let c = self.data.vertices[tri.index3 as usize];
            let is_lower =
                a.z < 0.0 && b.z < 0.0 && c.z > 0.0 && a.z == b.z && c.z == -a.z && b.x == c.x && b.y == c.y;
            let is_upper =
                a.z < 0.0 && b.z > 0.0 && c.z > 0.0 && b.z == c.z && b.z == -a.z && a.x == c.x && a.y == c.y;
            is_lower || is_upper
        })
    }
}

impl Shape {
    /// A 2D circle in the XY plane (`Shape::Sphere` with `center.z == 0.0`).
    #[must_use]
    pub fn planar_circle(center: [f32; 2], radius: f32) -> Self {
        Self::sphere(
            Vec3::new(canon_zero(center[0]), canon_zero(center[1]), 0.0),
            radius,
        )
    }

    /// A 2D capsule in the XY plane (`Shape::Capsule` with `z == 0.0`).
    #[must_use]
    pub fn planar_capsule(center1: [f32; 2], center2: [f32; 2], radius: f32) -> Self {
        Self::capsule(
            Vec3::new(canon_zero(center1[0]), canon_zero(center1[1]), 0.0),
            Vec3::new(canon_zero(center2[0]), canon_zero(center2[1]), 0.0),
            radius,
        )
    }

    /// A centered 2D box extruded to `[-slab/2, +slab/2]` as an analytical planar prism.
    ///
    /// # Errors
    ///
    /// Returns [`PlanarPolygonError`] when dimensions or `slab` are invalid.
    pub fn planar_box(hx: f32, hy: f32, slab: f32) -> Result<Self, PlanarPolygonError> {
        Hull::make_planar_box(hx, hy, slab).map(Self::Hull)
    }

    /// A convex counter-clockwise 2D polygon extruded to `[-slab/2, +slab/2]` as an analytical
    /// planar prism.
    ///
    /// # Errors
    ///
    /// Returns [`PlanarPolygonError`] when `vertices` or `slab` fail validation.
    pub fn planar_polygon(vertices: &[[f32; 2]], slab: f32) -> Result<Self, PlanarPolygonError> {
        Hull::from_planar_polygon(vertices, slab).map(Self::Hull)
    }

    /// A simple (convex or concave) counter-clockwise 2D polygon deterministically decomposed into
    /// convex planar prisms inside a [`Shape::Compound`].
    ///
    /// # Errors
    ///
    /// Returns [`PlanarPolygonError`] on invalid, self-intersecting, zero-area, or clockwise input.
    pub fn planar_concave_polygon(vertices: &[[f32; 2]], slab: f32) -> Result<Self, PlanarPolygonError> {
        decompose_planar_polygon(vertices, slab).map(Self::Compound)
    }

    /// A static planar outline mesh built from oriented 2D chains with smooth internal and
    /// chunk-border Voronoi adjacency.
    ///
    /// # Errors
    ///
    /// Returns [`PlanarPolygonError`] on invalid chains or `slab`.
    pub fn planar_outline(chains: &[PlanarChain], slab: f32) -> Result<Self, PlanarPolygonError> {
        Mesh::from_planar_outline(chains, slab).map(Self::Mesh)
    }

    /// A 2D static half-space in the XY plane (`normal.z == 0.0`).
    ///
    /// # Errors
    ///
    /// Returns [`PlanarPolygonError`] when the squared normal length is zero, too small or
    /// non-finite, or when `offset` is non-finite or outside the coordinate bound.
    pub fn planar_half_space(normal: [f32; 2], offset: f32) -> Result<Self, PlanarPolygonError> {
        if !(normal[0].is_finite()
            && normal[1].is_finite()
            && offset.is_finite()
            && offset.abs() <= MAX_PLANAR_COORD)
        {
            return Err(PlanarPolygonError::NonFinite);
        }
        let len_sq = normal[0] * normal[0] + normal[1] * normal[1];
        if !len_sq.is_finite() || len_sq <= MIN_EDGE_LEN_SQ {
            return Err(PlanarPolygonError::InvalidParameter);
        }
        let inv = 1.0 / sqrt(len_sq);
        let n = Vec3::new(canon_zero(normal[0] * inv), canon_zero(normal[1] * inv), 0.0);
        Ok(Self::half_space(n, canon_zero(offset)))
    }
}

/// True when `shape` is valid for use in a planar world (`WorldDef::planar.is_some()`).
pub(crate) fn shape_is_planar(shape: &Shape) -> bool {
    match shape {
        Shape::Sphere(s) => s.center.z == 0.0,
        Shape::Capsule(c) => c.center1.z == 0.0 && c.center2.z == 0.0,
        Shape::Hull(h) => h.is_planar_prism(),
        Shape::HalfSpace(p) => p.normal.z == 0.0,
        Shape::Mesh(m) => m.is_planar_outline(),
        Shape::HeightField(_) => false,
        Shape::Compound(c) => c.children().iter().all(|child| {
            child.transform.p.z == 0.0
                && child.transform.q.v.x == 0.0
                && child.transform.q.v.y == 0.0
                && shape_is_planar(&child.shape)
        }),
    }
}

/// Project a quaternion onto a pure Z-axis rotation `(0, 0, qz, qs)` normalized.
#[inline]
pub(crate) fn project_planar_quat(q: crate::linalg::Quaternion) -> crate::linalg::Quaternion {
    let qz = canon_zero(q.v.z);
    let qs = canon_zero(q.s);
    let l2 = qz * qz + qs * qs;
    if l2 > MIN_EDGE_LEN_SQ {
        let inv = 1.0 / sqrt(l2);
        crate::linalg::Quaternion::new(Vec3::new(0.0, 0.0, canon_zero(qz * inv)), canon_zero(qs * inv))
    } else {
        crate::linalg::Quaternion::IDENTITY
    }
}

/// Project a linear vector onto the XY plane (`z = +0.0`).
#[inline]
pub(crate) fn project_planar_linear(v: Vec3) -> Vec3 {
    Vec3::new(v.x, v.y, 0.0)
}

/// Project an angular vector onto the Z axis (`x = +0.0, y = +0.0`).
#[inline]
pub(crate) fn project_planar_angular(w: Vec3) -> Vec3 {
    Vec3::new(0.0, 0.0, w.z)
}

/// Clamp a [`Transform`] to the XY plane (`p.z = +0.0`, pure Z rotation).
#[inline]
pub(crate) fn project_planar_transform(xf: Transform) -> Transform {
    Transform::new(project_planar_linear(xf.p), project_planar_quat(xf.q))
}

/// Helper computing the 2D signed area of a vertex ring (positive for counter-clockwise).
#[must_use]
pub fn planar_polygon_area(vertices: &[[f32; 2]]) -> f32 {
    if vertices.len() < 3 {
        return 0.0;
    }
    let origin = vertices[0];
    let mut area2 = 0.0f32;
    for i in 1..(vertices.len() - 1) {
        let e1x = vertices[i][0] - origin[0];
        let e1y = vertices[i][1] - origin[1];
        let e2x = vertices[i + 1][0] - origin[0];
        let e2y = vertices[i + 1][1] - origin[1];
        area2 += e1x * e2y - e1y * e2x;
    }
    det_max(0.5 * area2, -FLT_MAX)
}
