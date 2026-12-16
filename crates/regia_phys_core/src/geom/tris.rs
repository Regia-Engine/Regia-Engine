// SPDX-License-Identifier: MPL-2.0
//! Static triangle sets with floor/wall/ceiling roles, terrain holes, a CSR spatial grid and
//! transform-placed mesh ground classes (spec 142 § 4.3).
//!
//! [`StaticTriSet`] indexes world triangles (`u32` ids, dense in insertion order) and even-odd
//! terrain hole polygons into a uniform XZ CSR grid whose cells list triangles in ascending id
//! order. It implements [`TriIndex`] for index-independent queries; every query also has a
//! `_with` variant that accepts any [`TriIndex`] (such as a BVH) and resolves ties by smallest
//! triangle id so results do not depend on traversal order.
//!
//! # One candidate policy
//!
//! A direct query and its `_with` form share one narrow phase and one candidate rule, so the answer
//! never depends on which index found the candidates or on the grid's cell size:
//!
//! - Column queries (`highest_floor`, `standing_floor`, `overhead`, `floors_at`, `floor_hits_at`)
//!   accept a triangle when its barycentric height exists within `LayeredGroundParams::edge_slack`.
//!   That region is the triangle scaled about its centroid by `1 + 3 * edge_slack`, so every
//!   candidate whose XZ box overlaps the square of half-width [`StaticTriSet::slack_margin`]
//!   around the point is gathered first ([`TriIndex::query_box`] with that square for `_with`).
//! - `segment_hit` gathers the exact 3-D box of the segment, and `roof_near` / `wall_near` the
//!   exact 3-D box of their band; their narrow phases take no slack.
//!
//! [`MeshGroundSet`] holds per-class local-space floor and wall triangles and emits world-space
//! placed triangles through an arbitrary 3x3 basis + translation, handling mirrored bases by
//! flipping outward winding.
//!
//! All arithmetic stays within Strict rules (`+ - * /`, IEEE comparisons, portable `det_min` /
//! `det_max`, and square roots through [`PortableTrig`]).

use core::fmt;

use crate::det_math::{DetMath, PortableTrig};
use crate::float::{det_max, det_min};
use crate::geom::mesh::BvhTriIndex;
use crate::geom::poly2::{clip_slab, polygon_contains, segment_polygon_distance};
use crate::geom::tri_index::{TriIndex, aabb_overlaps};
use crate::geom::tri_source::{SourceTriangle, TriangleSource, test_bounds_triangle_overlap};
use crate::hash::{Mix, StateHash};
use crate::linalg::{Aabb, Vec3};
use crate::state::{DetReader, DetState, DetStateError, DetWriter};

/// Standard 64-bit FNV-1a offset basis.
const FNV1A_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;

/// Standard 64-bit FNV-1a prime.
const FNV1A_PRIME: u64 = 0x0000_0100_0000_01b3;

#[inline]
fn fnv1a_extend(mut hash: u64, bytes: &[u8]) -> u64 {
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(FNV1A_PRIME);
    }
    hash
}

#[inline]
fn add3(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}

#[inline]
fn sub3(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

#[inline]
fn scale3(a: [f32; 3], s: f32) -> [f32; 3] {
    [a[0] * s, a[1] * s, a[2] * s]
}

#[inline]
fn dot3(a: [f32; 3], b: [f32; 3]) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

#[inline]
fn cross3(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

/// Rounding allowance of the column candidate margin: eight f32 epsilons relative to the
/// largest XZ extent in the set.
const SLACK_ROUNDING: f32 = 8.0 * f32::EPSILON;

/// Cells one grid axis needs so that its last cell reaches `hi`: `floor((hi - lo) / cell) + 1`,
/// or `None` when the span is not finite or the count overflows.
fn axis_cells(lo: f32, hi: f32, cell: f32) -> Option<usize> {
    let span = (hi - lo) / cell;
    if !span.is_finite() {
        return None;
    }
    (span as usize).checked_add(1)
}

/// Face normal of triangle `(a, b, c)` whose vertices are finite.
enum Normal {
    /// `(b - a) × (c - a)` scaled to unit length.
    Unit([f32; 3]),
    /// Twice the area is at most `1e-9` (a zero-area triangle or one whose cross product
    /// underflowed).
    Degenerate,
    /// An edge vector, the cross product or its squared length is not finite.
    Overflow,
}

fn face_normal(a: [f32; 3], b: [f32; 3], c: [f32; 3]) -> Normal {
    let n = cross3(sub3(b, a), sub3(c, a));
    if !n.iter().all(|v| v.is_finite()) {
        return Normal::Overflow;
    }
    let len = DetMath::sqrt(&PortableTrig, dot3(n, n));
    // A finite cross product has a finite or overflowing sum of squares, never a NaN one.
    if !len.is_finite() {
        return Normal::Overflow;
    }
    if len <= 1e-9 {
        return Normal::Degenerate;
    }
    Normal::Unit(scale3(n, 1.0 / len))
}

/// Check `holes` against `limits` and the input rules before any hole is cloned. `first` is the
/// index of `holes[0]` in the set (0 for a build, the existing hole count for a merge) and
/// `vertices` the vertices already held. Returns the total vertex count.
fn check_holes(
    holes: &[Vec<[f32; 2]>],
    limits: SurfaceLimits,
    first: usize,
    vertices: usize,
) -> Result<usize, SurfacesError> {
    let count = first.saturating_add(holes.len());
    if count > limits.max_holes {
        return Err(SurfacesError::TooManyHoles(count));
    }
    let mut total = vertices;
    for (i, p) in holes.iter().enumerate() {
        if p.len() < 3 {
            return Err(SurfacesError::BadHole(first + i));
        }
        if !p.iter().flatten().all(|v| v.is_finite()) {
            return Err(SurfacesError::NotFinite);
        }
        total = total.saturating_add(p.len());
    }
    if total > limits.max_hole_vertices {
        return Err(SurfacesError::TooManyHoleVertices(total));
    }
    Ok(total)
}

/// Three 3-D vertices (`[x, y, z]` metres) of one raw triangle.
pub type TriCorners = [[f32; 3]; 3];

/// Input class definition `(name, floors, walls)` for [`MeshGroundSet::with_walls`].
pub type MeshClassInput = (String, Vec<TriCorners>, Vec<TriCorners>);

/// One placement instance `(class_index, position, basis)` for [`MeshGroundSet::place_batch`].
pub type MeshPlacement = (usize, [f32; 3], [[f32; 3]; 3]);

/// Hard caps checked before any index allocation in [`StaticTriSet`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SurfaceLimits {
    /// Maximum triangles accepted by one [`StaticTriSet`].
    pub max_triangles: usize,
    /// Maximum cells in the dense XZ lookup grid (`nx * nz`).
    pub max_cells: usize,
    /// Maximum triangle-to-cell references across the lookup grid.
    pub max_references: usize,
    /// Maximum cells along either grid axis (`nx` or `nz`). An extent that needs more cells is
    /// refused ([`SurfacesError::TooManyAxisCells`]), never truncated: the grid of a built set
    /// covers every indexed triangle.
    pub max_axis_cells: usize,
    /// Maximum terrain hole polygons accepted by one [`StaticTriSet`].
    pub max_holes: usize,
    /// Maximum hole vertices in total (every hole of one [`StaticTriSet`] summed).
    pub max_hole_vertices: usize,
}

impl SurfaceLimits {
    /// Neutral engine limits: 1M triangles, 1M grid cells, 4M cell references, 16,384 cells per
    /// axis, 16,384 holes and 2M hole vertices.
    pub const REGIA: SurfaceLimits = SurfaceLimits {
        max_triangles: 1 << 20,
        max_cells: 1 << 20,
        max_references: 1 << 22,
        max_axis_cells: 1 << 14,
        max_holes: 1 << 14,
        max_hole_vertices: 1 << 21,
    };
}

impl StateHash for SurfaceLimits {
    fn hash_into(&self, mix: &mut Mix) {
        mix.u64(self.max_triangles as u64);
        mix.u64(self.max_cells as u64);
        mix.u64(self.max_references as u64);
        mix.u64(self.max_axis_cells as u64);
        mix.u64(self.max_holes as u64);
        mix.u64(self.max_hole_vertices as u64);
    }
}

impl Default for SurfaceLimits {
    #[inline]
    fn default() -> Self {
        Self::REGIA
    }
}

/// Parameters for static triangle classification, spatial indexing and layered ground queries.
///
/// Every tuned constant is an explicit field with a neutral Regia default; callers pass their own
/// values when matching a specific game's rules.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LayeredGroundParams {
    /// Minimum `|normal.y|` for a triangle to classify as walkable (floor or downward ceiling)
    /// rather than a wall. Neutral default: `0.70710677` (`cos(45°)`).
    pub walkable_ny: f32,
    /// Maximum height a floor may sit above a body's reference height and still count as step-up
    /// ground, metres. Neutral default: `0.5` m.
    pub step_up: f32,
    /// Vertical clearance kept below an overhead floor or ceiling, metres. Neutral default: `1.8` m.
    pub head_clearance: f32,
    /// Depth below a body's reference height where walls stop blocking it, metres. Neutral default:
    /// `0.4` m.
    pub wall_foot: f32,
    /// Minimum horizontal wall radius, metres. Neutral default: `0.25` m.
    pub wall_radius_min: f32,
    /// Maximum horizontal wall radius, metres. Neutral default: `3.0` m.
    pub wall_radius_max: f32,
    /// Edge length of one XZ CSR grid cell, metres. Must be finite and strictly positive. Neutral
    /// default: `8.0` m.
    pub cell: f32,
    /// Maximum height above a query point to search for an overhead roof, metres. Neutral default:
    /// `64.0` m.
    pub overhead_reach: f32,
    /// Depth below every surface and terrain at which a body is treated as lost, metres. Neutral
    /// default: `64.0` m.
    pub lost_depth: f32,
    /// Half-width of the ride-slope probe, metres. Neutral default: `1.5` m.
    pub ride_base: f32,
    /// Slope difference separating one smooth face from a kink. Neutral default: `0.5`.
    pub ride_kink: f32,
    /// Drop threshold beyond which a ride-slope sample is treated as a fall, metres. Neutral
    /// default: `256.0` m.
    pub ride_fall: f32,
    /// Step length for terrain ray marches, metres. Neutral default: `2.0` m.
    pub shot_step: f32,
    /// Maximum steps for a terrain ray march. Neutral default: `1024`.
    pub shot_max_steps: u32,
    /// Binary-search refinement iterations for a terrain ray march. Neutral default: `10`.
    pub shot_refine: u32,
    /// Barycentric edge slack for point-in-triangle tests, so shared edges belong to at least one
    /// adjacent triangle despite floating-point rounding. Neutral default: `1e-5`.
    pub edge_slack: f32,
    /// Vertical offset above a query height where overhead roof checks start, metres. Neutral
    /// default: `0.25` m.
    pub overhead_clearance_eps: f32,
    /// Rim slop at the top of the head band, metres. Neutral default: `1e-3` m.
    pub head_slop: f32,
    /// Minimum `|normal.y|` before a nearly vertical roof face is treated as a wall. Neutral
    /// default: `1e-5`.
    pub roof_normal_epsilon: f32,
    /// Wall push-out passes per step. Neutral default: `2`.
    pub wall_passes: u32,
    /// Allocation caps checked before indexing.
    pub limits: SurfaceLimits,
}

impl LayeredGroundParams {
    /// Neutral Regia defaults.
    pub const REGIA: LayeredGroundParams = LayeredGroundParams {
        walkable_ny: core::f32::consts::FRAC_1_SQRT_2,
        step_up: 0.5,
        head_clearance: 1.8,
        wall_foot: 0.4,
        wall_radius_min: 0.25,
        wall_radius_max: 3.0,
        cell: 8.0,
        overhead_reach: 64.0,
        lost_depth: 64.0,
        ride_base: 1.5,
        ride_kink: 0.5,
        ride_fall: 256.0,
        shot_step: 2.0,
        shot_max_steps: 1024,
        shot_refine: 10,
        edge_slack: 1e-5,
        overhead_clearance_eps: 0.25,
        head_slop: 1e-3,
        roof_normal_epsilon: 1e-5,
        wall_passes: 2,
        limits: SurfaceLimits::REGIA,
    };

    fn is_valid(&self) -> bool {
        self.cell.is_finite()
            && self.cell > 0.0
            && self.walkable_ny.is_finite()
            && self.walkable_ny >= 0.0
            && self.edge_slack.is_finite()
            && self.edge_slack >= 0.0
            && self.overhead_clearance_eps.is_finite()
            && self.limits.max_axis_cells > 0
    }
}

impl Default for LayeredGroundParams {
    #[inline]
    fn default() -> Self {
        Self::REGIA
    }
}

/// Why a [`StaticTriSet`] could not be built.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SurfacesError {
    /// A triangle or hole coordinate is not finite (`NaN` or infinite).
    NotFinite,
    /// One or more [`LayeredGroundParams`] fields are invalid (e.g. `cell <= 0.0` or non-finite).
    InvalidParams,
    /// Input triangle count exceeds `SurfaceLimits::max_triangles`.
    TooManyTriangles(usize),
    /// Dense XZ lookup grid exceeds `SurfaceLimits::max_cells`.
    TooManyCells,
    /// Triangle-to-cell references exceed `SurfaceLimits::max_references`.
    TooManyReferences,
    /// Grid cells along one axis exceed `SurfaceLimits::max_axis_cells`. The payload is the cell
    /// count that axis needs (`usize::MAX` when the extent overflowed).
    TooManyAxisCells(usize),
    /// Terrain hole polygons exceed `SurfaceLimits::max_holes`.
    TooManyHoles(usize),
    /// Total hole vertices exceed `SurfaceLimits::max_hole_vertices`.
    TooManyHoleVertices(usize),
    /// Hole polygon at the given index has fewer than three vertices.
    BadHole(usize),
    /// A triangle with finite vertices has no finite face normal: an edge vector, its cross
    /// product or the squared length of that product overflowed.
    NormalOverflow,
}

impl fmt::Display for SurfacesError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SurfacesError::NotFinite => write!(f, "a surface coordinate is not finite"),
            SurfacesError::InvalidParams => write!(f, "surface parameters are not valid"),
            SurfacesError::TooManyTriangles(n) => write!(f, "{n} surface triangles exceeds limit"),
            SurfacesError::TooManyCells => write!(f, "surface lookup exceeds cell limit"),
            SurfacesError::TooManyReferences => write!(f, "surface lookup exceeds reference limit"),
            SurfacesError::TooManyAxisCells(n) => {
                write!(f, "surface extent needs {n} cells along one axis, over the limit")
            }
            SurfacesError::TooManyHoles(n) => write!(f, "{n} terrain holes exceeds limit"),
            SurfacesError::TooManyHoleVertices(n) => write!(f, "{n} terrain hole vertices exceeds limit"),
            SurfacesError::BadHole(i) => write!(f, "hole {i} has fewer than three points"),
            SurfacesError::NormalOverflow => write!(f, "a surface triangle has no finite face normal"),
        }
    }
}

impl std::error::Error for SurfacesError {}

/// Semantic role of an indexed triangle in [`StaticTriSet`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TriRole {
    /// Walkable floor triangle (may serve as ground and as a roof from underneath).
    Floor,
    /// Non-walkable wall triangle (blocks lateral motion).
    Wall,
    /// Solid downward-facing ceiling triangle (never ground; stops upward motion).
    Ceiling,
}

impl StateHash for TriRole {
    fn hash_into(&self, mix: &mut Mix) {
        let tag = match self {
            TriRole::Floor => 0u64,
            TriRole::Wall => 1u64,
            TriRole::Ceiling => 2u64,
        };
        mix.u64(tag);
    }
}

/// One indexed triangle in a [`StaticTriSet`], with its cached unit normal, role flags and AABB.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct StaticTri {
    a: [f32; 3],
    b: [f32; 3],
    c: [f32; 3],
    n: [f32; 3],
    walkable: bool,
    floor: bool,
    lo: [f32; 3],
    hi: [f32; 3],
}

impl StaticTri {
    /// First vertex (`[x, y, z]`, metres).
    #[inline]
    #[must_use]
    pub fn a(&self) -> [f32; 3] {
        self.a
    }

    /// Second vertex (`[x, y, z]`, metres).
    #[inline]
    #[must_use]
    pub fn b(&self) -> [f32; 3] {
        self.b
    }

    /// Third vertex (`[x, y, z]`, metres).
    #[inline]
    #[must_use]
    pub fn c(&self) -> [f32; 3] {
        self.c
    }

    /// All three vertices in winding order.
    #[inline]
    #[must_use]
    pub fn corners(&self) -> [[f32; 3]; 3] {
        [self.a, self.b, self.c]
    }

    /// Cached unit normal from `(b - a) × (c - a)`.
    #[inline]
    #[must_use]
    pub fn normal(&self) -> [f32; 3] {
        self.n
    }

    /// Whether the triangle meets the walkable slope threshold (either a floor or a solid ceiling).
    #[inline]
    #[must_use]
    pub fn is_walkable(&self) -> bool {
        self.walkable
    }

    /// Whether the triangle may serve as ground (a walkable floor, never a solid wall/ceiling).
    #[inline]
    #[must_use]
    pub fn is_floor(&self) -> bool {
        self.floor
    }

    /// Classified [`TriRole`] of this triangle.
    #[inline]
    #[must_use]
    pub fn role(&self) -> TriRole {
        if self.floor {
            TriRole::Floor
        } else if self.walkable {
            TriRole::Ceiling
        } else {
            TriRole::Wall
        }
    }

    /// Minimum corner `[min_x, min_y, min_z]` of the triangle's AABB.
    #[inline]
    #[must_use]
    pub fn lo(&self) -> [f32; 3] {
        self.lo
    }

    /// Maximum corner `[max_x, max_y, max_z]` of the triangle's AABB.
    #[inline]
    #[must_use]
    pub fn hi(&self) -> [f32; 3] {
        self.hi
    }
}

/// Result of a ground query over static triangles and terrain heightfields.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GroundHit {
    /// Height of the ground surface, metres.
    pub height: f32,
    /// Unit normal pointing upward (`normal[1] >= 0`).
    pub normal: [f32; 3],
    /// `true` if the hit came from the terrain heightfield, `false` if from a static triangle.
    pub terrain: bool,
}

impl StateHash for GroundHit {
    fn hash_into(&self, mix: &mut Mix) {
        self.height.hash_into(mix);
        self.normal.hash_into(mix);
        self.terrain.hash_into(mix);
    }
}

impl DetState for GroundHit {
    const STATE_TAG: [u8; 8] = *b"grndhit\0";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        w.f32(self.height);
        w.f32(self.normal[0]);
        w.f32(self.normal[1]);
        w.f32(self.normal[2]);
        w.bool(self.terrain);
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Ok(GroundHit {
            height: r.f32()?,
            normal: [r.f32()?, r.f32()?, r.f32()?],
            terrain: r.bool()?,
        })
    }
}

#[derive(Clone, Debug, PartialEq)]
struct HolePoly {
    pts: Vec<[f32; 2]>,
    lo: [f32; 2],
    hi: [f32; 2],
}

/// Height of triangle `(a, b, c)` at `(x, z)` if `(x, z)` lies inside it within `edge_slack`
/// (in barycentric units).
///
/// Returns `None` when the triangle is degenerate in XZ (`|det| < 1e-9`) or `(x, z)` lies outside
/// the expanded barycentric triangle.
#[must_use]
pub fn height_on_tri(a: [f32; 3], b: [f32; 3], c: [f32; 3], x: f32, z: f32, edge_slack: f32) -> Option<f32> {
    let det = (b[0] - a[0]) * (c[2] - a[2]) - (c[0] - a[0]) * (b[2] - a[2]);
    if det.is_nan() || det.abs() < 1e-9 {
        return None;
    }
    let la = ((b[0] - x) * (c[2] - z) - (c[0] - x) * (b[2] - z)) / det;
    let lb = ((c[0] - x) * (a[2] - z) - (a[0] - x) * (c[2] - z)) / det;
    let lc = 1.0 - la - lb;
    if !(la >= -edge_slack && lb >= -edge_slack && lc >= -edge_slack) {
        return None;
    }
    Some(la * a[1] + lb * b[1] + lc * c[1])
}

/// Static world triangles with floor, wall and ceiling roles, even-odd terrain hole polygons, and
/// a CSR XZ spatial grid whose cells list candidate triangle ids in ascending order.
///
/// Triangle ids are dense `u32` values in insertion order (after degenerate zero-area triangles
/// are dropped).
#[derive(Clone, Debug)]
pub struct StaticTriSet {
    tris: Vec<StaticTri>,
    holes: Vec<HolePoly>,
    params: LayeredGroundParams,
    x0: f32,
    z0: f32,
    nx: usize,
    nz: usize,
    start: Vec<u32>,
    items: Vec<u32>,
    low_y: f32,
    fingerprint: u64,
    /// Half-width of the square every column query gathers its candidates from; derived from the
    /// triangles and `edge_slack`, rebuilt on load and never hashed.
    slack_margin: f32,
}

impl StaticTriSet {
    /// Index `triangles` (corners `[x, y, z]` in world metres) and `holes` (`[x, z]` polygons,
    /// cut by the even-odd rule) using [`LayeredGroundParams::default`].
    ///
    /// Zero-area triangles are omitted from the index.
    ///
    /// # Errors
    ///
    /// Returns [`SurfacesError`] on non-finite coordinates, a triangle without a finite face
    /// normal, violated limits or holes with fewer than three vertices.
    pub fn new(triangles: &[[[f32; 3]; 3]], holes: &[Vec<[f32; 2]>]) -> Result<Self, SurfacesError> {
        Self::build(triangles, &[], holes, LayeredGroundParams::default())
    }

    /// Index `triangles` and `holes` with explicit `params`.
    ///
    /// # Errors
    ///
    /// Returns [`SurfacesError`] on invalid parameters, non-finite coordinates, a triangle without
    /// a finite face normal, violated limits or holes with fewer than three vertices.
    pub fn new_with(
        triangles: &[[[f32; 3]; 3]],
        holes: &[Vec<[f32; 2]>],
        params: LayeredGroundParams,
    ) -> Result<Self, SurfacesError> {
        Self::build(triangles, &[], holes, params)
    }

    /// Index `triangles` (floors and level walls) followed by `solid` triangles (structure walls
    /// and downward-facing ceilings, wound so `(b - a) × (c - a)` points outward) and `holes`.
    ///
    /// Solid triangles are never classified as ground; they become ceilings when `normal.y <=
    /// -params.walkable_ny`, and walls otherwise.
    ///
    /// # Errors
    ///
    /// Returns [`SurfacesError`] on invalid parameters, non-finite coordinates, a triangle without
    /// a finite face normal, violated limits or holes with fewer than three vertices. Every cap is
    /// checked before the buffer it bounds is allocated.
    pub fn build(
        triangles: &[[[f32; 3]; 3]],
        solid: &[[[f32; 3]; 3]],
        holes: &[Vec<[f32; 2]>],
        params: LayeredGroundParams,
    ) -> Result<Self, SurfacesError> {
        if !params.is_valid() {
            return Err(SurfacesError::InvalidParams);
        }
        let total = triangles.len().saturating_add(solid.len());
        if total > params.limits.max_triangles {
            return Err(SurfacesError::TooManyTriangles(total));
        }
        let mut h = FNV1A_OFFSET;
        let mut tris = Vec::with_capacity(total);
        let given = triangles
            .iter()
            .map(|t| (t, true))
            .chain(solid.iter().map(|t| (t, false)));
        for (t, can_floor) in given {
            if !t.iter().flatten().all(|v| v.is_finite()) {
                return Err(SurfacesError::NotFinite);
            }
            for v in t.iter().flatten() {
                h = fnv1a_extend(h, &v.to_bits().to_le_bytes());
            }
            let (a, b, c) = (t[0], t[1], t[2]);
            let n = match face_normal(a, b, c) {
                Normal::Unit(n) => n,
                Normal::Degenerate => continue,
                Normal::Overflow => return Err(SurfacesError::NormalOverflow),
            };
            let mut lo = [f32::MAX; 3];
            let mut hi = [f32::MIN; 3];
            for p in t {
                for ((lo_i, hi_i), &val) in lo.iter_mut().zip(&mut hi).zip(p) {
                    *lo_i = det_min(*lo_i, val);
                    *hi_i = det_max(*hi_i, val);
                }
            }
            let walkable = if can_floor {
                n[1].abs() >= params.walkable_ny
            } else {
                n[1] <= -params.walkable_ny
            };
            tris.push(StaticTri {
                a,
                b,
                c,
                n,
                walkable,
                floor: can_floor && walkable,
                lo,
                hi,
            });
        }
        // Holes are validated and counted before the first one is cloned, so hole memory never
        // exceeds the caps.
        check_holes(holes, params.limits, 0, 0)?;
        h = fnv1a_extend(h, &(holes.len() as u64).to_le_bytes());
        let mut polys = Vec::with_capacity(holes.len());
        for p in holes {
            let mut lo = [f32::MAX; 2];
            let mut hi = [f32::MIN; 2];
            h = fnv1a_extend(h, &(p.len() as u64).to_le_bytes());
            for q in p {
                for ((lo_k, hi_k), &val) in lo.iter_mut().zip(&mut hi).zip(q) {
                    *lo_k = det_min(*lo_k, val);
                    *hi_k = det_max(*hi_k, val);
                    h = fnv1a_extend(h, &val.to_bits().to_le_bytes());
                }
            }
            polys.push(HolePoly {
                pts: p.clone(),
                lo,
                hi,
            });
        }
        Self::finish_index(tris, polys, params, h)
    }

    /// Build the CSR XZ lookup grid over validated `tris` and `polys`.
    fn finish_index(
        tris: Vec<StaticTri>,
        polys: Vec<HolePoly>,
        params: LayeredGroundParams,
        fingerprint: u64,
    ) -> Result<Self, SurfacesError> {
        let (mut x0, mut z0, mut x1, mut z1) = (0.0f32, 0.0f32, 0.0f32, 0.0f32);
        let mut low_y = f32::MAX;
        for (i, t) in tris.iter().enumerate() {
            if i == 0 {
                (x0, z0, x1, z1) = (t.lo[0], t.lo[2], t.hi[0], t.hi[2]);
            }
            x0 = det_min(x0, t.lo[0]);
            z0 = det_min(z0, t.lo[2]);
            x1 = det_max(x1, t.hi[0]);
            z1 = det_max(z1, t.hi[2]);
            low_y = det_min(low_y, t.lo[1]);
        }
        let max_axis = params.limits.max_axis_cells;
        let cell = params.cell;
        let mut nx = axis_cells(x0, x1, cell).unwrap_or(usize::MAX);
        let mut nz = axis_cells(z0, z1, cell).unwrap_or(usize::MAX);
        // The rounded bound of the last cell can fall an ulp short of the extent it must cover.
        if nx != usize::MAX && x0 + nx as f32 * cell < x1 {
            nx += 1;
        }
        if nz != usize::MAX && z0 + nz as f32 * cell < z1 {
            nz += 1;
        }
        if nx > max_axis || nz > max_axis {
            return Err(SurfacesError::TooManyAxisCells(nx.max(nz)));
        }
        let cells = nx
            .checked_mul(nz)
            .filter(|n| *n <= params.limits.max_cells)
            .ok_or(SurfacesError::TooManyCells)?;

        let mut s = StaticTriSet {
            tris,
            holes: polys,
            params,
            x0,
            z0,
            nx,
            nz,
            start: Vec::new(),
            items: Vec::new(),
            low_y,
            fingerprint,
            slack_margin: 0.0,
        };
        s.slack_margin = s.column_slack_margin();

        // Pre-count cell references before allocating so a few huge triangles cannot OOM.
        let mut references = 0usize;
        for t in &s.tris {
            let (cx0, cz0) = s.cell(t.lo[0], t.lo[2]);
            let (cx1, cz1) = s.cell(t.hi[0], t.hi[2]);
            let count = (cx1 - cx0 + 1) * (cz1 - cz0 + 1);
            references = references
                .checked_add(count)
                .filter(|n| *n <= params.limits.max_references)
                .ok_or(SurfacesError::TooManyReferences)?;
        }

        let mut pairs: Vec<(u32, u32)> = Vec::with_capacity(references);
        for (i, t) in s.tris.iter().enumerate() {
            let (cx0, cz0) = s.cell(t.lo[0], t.lo[2]);
            let (cx1, cz1) = s.cell(t.hi[0], t.hi[2]);
            for cz in cz0..=cz1 {
                for cx in cx0..=cx1 {
                    pairs.push(((cz * s.nx + cx) as u32, i as u32));
                }
            }
        }
        pairs.sort_unstable();
        s.start = vec![0; cells + 1];
        for &(c, _) in &pairs {
            s.start[c as usize + 1] += 1;
        }
        for c in 0..cells {
            s.start[c + 1] += s.start[c];
        }
        s.items = pairs.into_iter().map(|(_, i)| i).collect();
        Ok(s)
    }

    /// Return a new [`StaticTriSet`] adding `extra` (floors/walls), `walls` (solid walls/ceilings)
    /// and `extra_holes` while keeping every existing triangle's role and preserving `self`'s base
    /// fingerprint.
    ///
    /// The combined triangle and hole counts and the new holes are checked first, so a refused
    /// merge returns before any merge buffer is allocated.
    ///
    /// # Errors
    ///
    /// Returns [`SurfacesError`] if the merged geometry violates coordinates, holes or limits.
    pub fn merged_with_holes(
        &self,
        extra: &[[[f32; 3]; 3]],
        walls: &[[[f32; 3]; 3]],
        extra_holes: &[Vec<[f32; 2]>],
    ) -> Result<Self, SurfacesError> {
        let limits = self.params.limits;
        let total = self
            .tris
            .len()
            .saturating_add(extra.len())
            .saturating_add(walls.len());
        if total > limits.max_triangles {
            return Err(SurfacesError::TooManyTriangles(total));
        }
        let existing_vertices = self
            .holes
            .iter()
            .fold(0usize, |n, h| n.saturating_add(h.pts.len()));
        check_holes(extra_holes, limits, self.holes.len(), existing_vertices)?;
        let solid_of = |t: &&StaticTri| t.walkable && !t.floor;
        let mut tris: Vec<[[f32; 3]; 3]> = Vec::with_capacity(self.tris.len() + extra.len());
        tris.extend(self.tris.iter().filter(|t| !solid_of(t)).map(StaticTri::corners));
        tris.extend_from_slice(extra);
        let mut solid: Vec<[[f32; 3]; 3]> = Vec::with_capacity(walls.len());
        solid.extend(self.tris.iter().filter(solid_of).map(StaticTri::corners));
        solid.extend_from_slice(walls);
        let mut holes: Vec<Vec<[f32; 2]>> = Vec::with_capacity(self.holes.len() + extra_holes.len());
        holes.extend(self.holes.iter().map(|h| h.pts.clone()));
        holes.extend(extra_holes.iter().cloned());
        let mut s = StaticTriSet::build(&tris, &solid, &holes, self.params)?;
        s.fingerprint = self.fingerprint;
        Ok(s)
    }

    /// Half-width of the square a column query gathers its candidates from, metres (`0.0` for a
    /// set without triangles).
    ///
    /// A point within `edge_slack` of a triangle, in barycentric units, lies in that triangle
    /// scaled about its centroid by `1 + 3 * edge_slack`, which leaves the triangle's XZ box by at
    /// most `3 * edge_slack` times the box's larger extent. The margin is that bound plus a
    /// rounding allowance, taken over the largest extent in the set. Column queries apply this
    /// box filter before barycentric evaluation, including when borrowing a grid cell's list;
    /// arithmetic cancellation outside the box cannot add a candidate.
    #[inline]
    #[must_use]
    pub fn slack_margin(&self) -> f32 {
        self.slack_margin
    }

    /// [`StaticTriSet::slack_margin`] over the indexed triangles.
    fn column_slack_margin(&self) -> f32 {
        let mut extent = 0.0f32;
        for t in &self.tris {
            extent = det_max(extent, det_max(t.hi[0] - t.lo[0], t.hi[2] - t.lo[2]));
        }
        (3.0 * self.params.edge_slack + SLACK_ROUNDING) * extent
    }

    /// Parameters this set was built with.
    #[inline]
    #[must_use]
    pub fn params(&self) -> LayeredGroundParams {
        self.params
    }

    /// 64-bit FNV-1a fingerprint of the base triangle and hole inputs.
    #[inline]
    #[must_use]
    pub fn fingerprint(&self) -> u64 {
        self.fingerprint
    }

    /// Lowest `y` coordinate of any indexed triangle (`f32::MAX` when empty).
    #[inline]
    #[must_use]
    pub fn low_y(&self) -> f32 {
        self.low_y
    }

    /// All indexed triangles, dense in insertion order (`id = index as u32`).
    #[inline]
    #[must_use]
    pub fn triangles(&self) -> &[StaticTri] {
        &self.tris
    }

    /// Triangle by dense `u32` id.
    #[inline]
    #[must_use]
    pub fn triangle(&self, id: u32) -> Option<&StaticTri> {
        self.tris.get(id as usize)
    }

    /// Number of indexed triangles.
    #[inline]
    #[must_use]
    pub fn triangle_count(&self) -> usize {
        self.tris.len()
    }

    /// Number of terrain hole polygons.
    #[inline]
    #[must_use]
    pub fn hole_count(&self) -> usize {
        self.holes.len()
    }

    /// Iterator over the hole polygon vertex slices.
    pub fn holes(&self) -> impl Iterator<Item = &[[f32; 2]]> {
        self.holes.iter().map(|h| h.pts.as_slice())
    }

    /// Origin `[x0, z0]` of the CSR XZ grid, metres.
    #[inline]
    #[must_use]
    pub fn grid_origin(&self) -> [f32; 2] {
        [self.x0, self.z0]
    }

    /// Dimensions `(nx, nz)` of the CSR XZ grid in cells.
    #[inline]
    #[must_use]
    pub fn grid_dims(&self) -> (usize, usize) {
        (self.nx, self.nz)
    }

    /// CSR cell start offsets (`len = nx * nz + 1`).
    #[inline]
    #[must_use]
    pub fn csr_starts(&self) -> &[u32] {
        &self.start
    }

    /// CSR cell triangle-id array (ascending triangle id within each cell).
    #[inline]
    #[must_use]
    pub fn csr_items(&self) -> &[u32] {
        &self.items
    }

    /// Whether `self` and `previous` share the exact same spatial grid origin, dimensions and cell
    /// size.
    #[must_use]
    pub fn same_query_grid(&self, previous: &Self) -> bool {
        self.x0.to_bits() == previous.x0.to_bits()
            && self.z0.to_bits() == previous.z0.to_bits()
            && self.nx == previous.nx
            && self.nz == previous.nz
            && self.params.cell.to_bits() == previous.params.cell.to_bits()
    }

    /// Whether the spatial grid covers every indexed triangle.
    ///
    /// Always `true`: an extent that needs more cells than `SurfaceLimits::max_axis_cells` is
    /// refused when the set is built or restored, never truncated, and the last cell of each axis
    /// reaches the extent it covers.
    #[must_use]
    pub fn complete_query_grid(&self) -> bool {
        let cell = self.params.cell;
        let (x1, z1) = (self.x0 + self.nx as f32 * cell, self.z0 + self.nz as f32 * cell);
        self.tris
            .iter()
            .all(|t| t.lo[0] >= self.x0 && t.lo[2] >= self.z0 && t.hi[0] <= x1 && t.hi[2] <= z1)
    }

    /// XZ dirty rectangles `([min_x, min_z], [max_x, max_z])` covering geometry and holes whose
    /// exact inputs differ between `previous` and `self`.
    #[must_use]
    pub fn changed_bounds(&self, previous: &Self) -> Vec<([f32; 2], [f32; 2])> {
        fn key(t: &StaticTri) -> [u32; 10] {
            [
                t.a[0].to_bits(),
                t.a[1].to_bits(),
                t.a[2].to_bits(),
                t.b[0].to_bits(),
                t.b[1].to_bits(),
                t.b[2].to_bits(),
                t.c[0].to_bits(),
                t.c[1].to_bits(),
                t.c[2].to_bits(),
                u32::from(t.floor),
            ]
        }
        let mut old: Vec<_> = previous.tris.iter().map(|t| (key(t), t)).collect();
        let mut new: Vec<_> = self.tris.iter().map(|t| (key(t), t)).collect();
        old.sort_unstable_by_key(|t| t.0);
        new.sort_unstable_by_key(|t| t.0);
        // Wall queries are existential, and equal finite floor heights merge in a column. Bound
        // coordinates so barycentric interpolation cannot overflow; extreme floors keep
        // multiplicity conservatively.
        let bounded_grid = |s: &Self| {
            let cell = s.params.cell;
            [s.x0, s.z0, s.x0 + s.nx as f32 * cell, s.z0 + s.nz as f32 * cell]
                .iter()
                .all(|v| v.abs() <= 1e6 + cell)
        };
        let bounded_queries = bounded_grid(self) && bounded_grid(previous);
        let redundant = |t: &StaticTri| {
            !t.floor || bounded_queries && [t.a, t.b, t.c].iter().all(|p| p.iter().all(|v| v.abs() <= 1e6))
        };
        old.dedup_by(|a, b| a.0 == b.0 && redundant(a.1));
        new.dedup_by(|a, b| a.0 == b.0 && redundant(a.1));
        let mut bounds = Vec::new();
        let (mut i, mut j) = (0, 0);
        while i < old.len() || j < new.len() {
            let changed = match (old.get(i), new.get(j)) {
                (Some(a), Some(b)) if a.0 == b.0 => {
                    i += 1;
                    j += 1;
                    continue;
                }
                (Some(a), Some(b)) if a.0 < b.0 => {
                    i += 1;
                    a.1
                }
                (Some(a), None) => {
                    i += 1;
                    a.1
                }
                (_, Some(b)) => {
                    j += 1;
                    b.1
                }
                (None, None) => break,
            };
            bounds.push(([changed.lo[0], changed.lo[2]], [changed.hi[0], changed.hi[2]]));
        }
        if !self.same_query_grid(previous) {
            for t in &previous.tris {
                bounds.extend([
                    ([t.lo[0], t.lo[2]], [t.lo[0], t.hi[2]]),
                    ([t.hi[0], t.lo[2]], [t.hi[0], t.hi[2]]),
                    ([t.lo[0], t.lo[2]], [t.hi[0], t.lo[2]]),
                    ([t.lo[0], t.hi[2]], [t.hi[0], t.hi[2]]),
                ]);
            }
        }
        let hole_keys = |s: &Self| {
            s.holes
                .iter()
                .map(|h| {
                    h.pts
                        .iter()
                        .map(|p| [p[0].to_bits(), p[1].to_bits()])
                        .collect::<Vec<_>>()
                })
                .collect::<Vec<_>>()
        };
        if hole_keys(self) != hole_keys(previous) {
            bounds.extend(previous.holes.iter().chain(&self.holes).map(|h| (h.lo, h.hi)));
        }
        bounds
    }

    /// Whether `(x, z)` is inside any terrain hole polygon (even-odd rule).
    ///
    /// Holes suppress only the terrain heightfield candidate, never static surface triangles.
    #[must_use]
    pub fn in_hole(&self, x: f32, z: f32) -> bool {
        self.holes.iter().any(|h| {
            x >= h.lo[0] && x <= h.hi[0] && z >= h.lo[1] && z <= h.hi[1] && polygon_contains(&h.pts, x, z)
        })
    }

    /// Grid cell `(cx, cz)` containing `(x, z)`, clamped to the grid.
    #[inline]
    fn cell(&self, x: f32, z: f32) -> (usize, usize) {
        let fx = det_max((x - self.x0) / self.params.cell, 0.0);
        let fz = det_max((z - self.z0) / self.params.cell, 0.0);
        let cx_raw = fx as usize;
        let cz_raw = fz as usize;
        let max_cx = self.nx - 1;
        let max_cz = self.nz - 1;
        (cx_raw.min(max_cx), cz_raw.min(max_cz))
    }

    #[inline]
    fn outside(&self, x: f32, z: f32) -> bool {
        let cell = self.params.cell;
        self.tris.is_empty()
            || x < self.x0
            || z < self.z0
            || x > self.x0 + self.nx as f32 * cell
            || z > self.z0 + self.nz as f32 * cell
    }

    /// Triangle ids listed in the CSR cell covering `(x, z)`, in ascending id order.
    ///
    /// A raw cell scan: the set's own queries gather candidates by the rule the module docs
    /// describe, not through this.
    #[inline]
    #[must_use]
    pub fn at(&self, x: f32, z: f32) -> &[u32] {
        if self.outside(x, z) {
            return &[];
        }
        let (cx, cz) = self.cell(x, z);
        let c = cz * self.nx + cx;
        &self.items[self.start[c] as usize..self.start[c + 1] as usize]
    }

    /// Triangle ids in every CSR cell touched by `[x0, x1] x [z0, z1]`, sorted ascending and
    /// deduplicated. A raw cell scan, like [`Self::at`].
    pub fn within(&self, x0: f32, z0: f32, x1: f32, z1: f32, out: &mut Vec<u32>) {
        out.clear();
        let cell = self.params.cell;
        if self.tris.is_empty()
            || x1 < self.x0
            || z1 < self.z0
            || x0 > self.x0 + self.nx as f32 * cell
            || z0 > self.z0 + self.nz as f32 * cell
        {
            return;
        }
        let (cx0, cz0) = self.cell(x0, z0);
        let (cx1, cz1) = self.cell(x1, z1);
        for cz in cz0..=cz1 {
            for cx in cx0..=cx1 {
                let c = cz * self.nx + cx;
                out.extend_from_slice(&self.items[self.start[c] as usize..self.start[c + 1] as usize]);
            }
        }
        out.sort_unstable();
        out.dedup();
    }

    /// Existential CSR cell scan: returns `true` as soon as `test` returns `true` for any triangle
    /// in the cells touched by `[x0, x1] x [z0, z1]`. A raw cell scan, like [`Self::at`].
    pub fn any_within(
        &self,
        x0: f32,
        z0: f32,
        x1: f32,
        z1: f32,
        mut test: impl FnMut(&StaticTri) -> bool,
    ) -> bool {
        let cell = self.params.cell;
        if self.tris.is_empty()
            || x1 < self.x0
            || z1 < self.z0
            || x0 > self.x0 + self.nx as f32 * cell
            || z0 > self.z0 + self.nz as f32 * cell
        {
            return false;
        }
        let (cx0, cz0) = self.cell(x0, z0);
        let (cx1, cz1) = self.cell(x1, z1);
        for cz in cz0..=cz1 {
            for cx in cx0..=cx1 {
                let c = cz * self.nx + cx;
                for &i in &self.items[self.start[c] as usize..self.start[c + 1] as usize] {
                    if test(&self.tris[i as usize]) {
                        return true;
                    }
                }
            }
        }
        false
    }

    /// Height of `tri` at `(x, z)` using this set's `edge_slack`.
    #[inline]
    #[must_use]
    pub fn height_on(&self, tri: &StaticTri, x: f32, z: f32) -> Option<f32> {
        height_on_tri(tri.a, tri.b, tri.c, x, z, self.params.edge_slack)
    }

    /// Candidate ids of the column query at `(x, z)` through this set's own grid: the square of
    /// half-width [`Self::slack_margin`] around the point. The square lies in one grid cell unless
    /// the point is within the margin of a cell boundary; that cell's list is borrowed and lazily
    /// filtered by the exact box predicate, without allocating a candidate buffer.
    /// Otherwise the candidates are the exact [`TriIndex::query_box`] result, collected in `scratch`.
    fn slack_column<'a>(
        &'a self,
        x: f32,
        z: f32,
        scratch: &'a mut Vec<u32>,
    ) -> impl Iterator<Item = u32> + 'a {
        let m = self.slack_margin;
        let lo = [x - m, f32::NEG_INFINITY, z - m];
        let hi = [x + m, f32::INFINITY, z + m];
        let ids: &[u32] = if self.tris.is_empty() || !x.is_finite() || !z.is_finite() {
            &[]
        } else {
            let (cx0, cz0) = self.cell(lo[0], lo[2]);
            let (cx1, cz1) = self.cell(hi[0], hi[2]);
            if cx0 == cx1 && cz0 == cz1 {
                let c = cz0 * self.nx + cx0;
                &self.items[self.start[c] as usize..self.start[c + 1] as usize]
            } else {
                self.query_box(lo, hi, scratch);
                scratch
            }
        };
        ids.iter().copied().filter(move |&id| {
            let tri = &self.tris[id as usize];
            aabb_overlaps(tri.lo, tri.hi, lo, hi)
        })
    }

    /// `index.query_box` with the slack column square of `(x, z)`, unbounded in `y`.
    fn slack_column_of<I: TriIndex>(&self, index: &I, x: f32, z: f32, scratch: &mut Vec<u32>) {
        let m = self.slack_margin;
        index.query_box(
            [x - m, f32::NEG_INFINITY, z - m],
            [x + m, f32::INFINITY, z + m],
            scratch,
        );
    }

    /// Highest floor triangle at `(x, z)` at or below `reach`: returns `(height, upward_normal)`.
    ///
    /// Ties at identical height go to the smallest triangle id. Candidates come from the square of
    /// half-width [`Self::slack_margin`] around the point, so the result is the same as
    /// [`Self::highest_floor_with`] gives with any [`TriIndex`].
    #[must_use]
    pub fn highest_floor(&self, x: f32, z: f32, reach: f32) -> Option<(f32, [f32; 3])> {
        let mut scratch = Vec::new();
        self.highest_floor_ids(self.slack_column(x, z, &mut scratch), x, z, reach)
            .map(|(h, n, _)| (h, n))
    }

    /// Highest floor triangle at `(x, z)` at or below `reach`, also returning its triangle id:
    /// `(height, upward_normal, tri_id)`.
    ///
    /// Ties at identical height go to the smallest triangle id.
    #[must_use]
    pub fn highest_floor_hit(&self, x: f32, z: f32, reach: f32) -> Option<(f32, [f32; 3], u32)> {
        let mut scratch = Vec::new();
        self.highest_floor_ids(self.slack_column(x, z, &mut scratch), x, z, reach)
    }

    /// [`StaticTriSet::highest_floor`] driven by any [`TriIndex`], order-independent via
    /// smallest-id tie-breaking.
    ///
    /// The index is asked for the square of half-width [`Self::slack_margin`] around `(x, z)`, not
    /// for the exact column: a point just outside a triangle's XZ box can still be within
    /// `edge_slack` of it, and every index must deliver that triangle to the narrow phase.
    #[must_use]
    pub fn highest_floor_with<I: TriIndex>(
        &self,
        index: &I,
        x: f32,
        z: f32,
        reach: f32,
        scratch: &mut Vec<u32>,
    ) -> Option<(f32, [f32; 3])> {
        self.highest_floor_hit_with(index, x, z, reach, scratch)
            .map(|(h, n, _)| (h, n))
    }

    /// [`StaticTriSet::highest_floor_hit`] driven by any [`TriIndex`], order-independent via
    /// smallest-id tie-breaking. Candidates come from the [`Self::slack_margin`] square, as
    /// [`Self::highest_floor_with`] describes.
    #[must_use]
    pub fn highest_floor_hit_with<I: TriIndex>(
        &self,
        index: &I,
        x: f32,
        z: f32,
        reach: f32,
        scratch: &mut Vec<u32>,
    ) -> Option<(f32, [f32; 3], u32)> {
        self.slack_column_of(index, x, z, scratch);
        self.highest_floor_ids(scratch.iter().copied(), x, z, reach)
    }

    fn highest_floor_ids(
        &self,
        ids: impl Iterator<Item = u32>,
        x: f32,
        z: f32,
        reach: f32,
    ) -> Option<(f32, [f32; 3], u32)> {
        let mut best: Option<(f32, [f32; 3], u32)> = None;
        for i in ids {
            let Some(t) = self.tris.get(i as usize) else {
                continue;
            };
            if !t.floor || t.lo[1] > reach {
                continue;
            }
            if let Some(h) = self.height_on(t, x, z)
                && h <= reach
                && best.is_none_or(|b| h > b.0 || (h == b.0 && i < b.2))
            {
                let n = if t.n[1] < 0.0 { scale3(t.n, -1.0) } else { t.n };
                best = Some((h, n, i));
            }
        }
        best
    }

    /// Highest upward-facing (`normal.y > 0`) floor triangle at `(x, z)` at or below `reach`.
    ///
    /// Ties at identical height go to the smallest triangle id. Candidates come from the
    /// [`Self::slack_margin`] square, as [`Self::highest_floor`] describes.
    #[must_use]
    pub fn standing_floor(&self, x: f32, z: f32, reach: f32) -> Option<f32> {
        let mut scratch = Vec::new();
        self.standing_floor_ids(self.slack_column(x, z, &mut scratch), x, z, reach)
    }

    /// [`StaticTriSet::standing_floor`] driven by any [`TriIndex`], order-independent via
    /// smallest-id tie-breaking.
    #[must_use]
    pub fn standing_floor_with<I: TriIndex>(
        &self,
        index: &I,
        x: f32,
        z: f32,
        reach: f32,
        scratch: &mut Vec<u32>,
    ) -> Option<f32> {
        self.slack_column_of(index, x, z, scratch);
        self.standing_floor_ids(scratch.iter().copied(), x, z, reach)
    }

    fn standing_floor_ids(&self, ids: impl Iterator<Item = u32>, x: f32, z: f32, reach: f32) -> Option<f32> {
        let mut best: Option<(f32, u32)> = None;
        for i in ids {
            let Some(t) = self.tris.get(i as usize) else {
                continue;
            };
            if !t.floor || t.n[1] <= 0.0 || t.lo[1] > reach {
                continue;
            }
            if let Some(h) = self.height_on(t, x, z)
                && h <= reach
                && best.is_none_or(|b| h > b.0 || (h == b.0 && i < b.1))
            {
                best = Some((h, i));
            }
        }
        best.map(|(h, _)| h)
    }

    /// Lowest roof (floor or downward-facing solid ceiling) above `y + overhead_clearance_eps`
    /// and at or below `y + reach`.
    ///
    /// Ties at identical height go to the smallest triangle id. Candidates come from the
    /// [`Self::slack_margin`] square, as [`Self::highest_floor`] describes.
    #[must_use]
    pub fn overhead(&self, x: f32, z: f32, y: f32, reach: f32) -> Option<f32> {
        let mut scratch = Vec::new();
        self.overhead_ids(self.slack_column(x, z, &mut scratch), x, z, y, reach)
    }

    /// [`StaticTriSet::overhead`] driven by any [`TriIndex`], order-independent via smallest-id
    /// tie-breaking.
    #[must_use]
    pub fn overhead_with<I: TriIndex>(
        &self,
        index: &I,
        x: f32,
        z: f32,
        y: f32,
        reach: f32,
        scratch: &mut Vec<u32>,
    ) -> Option<f32> {
        self.slack_column_of(index, x, z, scratch);
        self.overhead_ids(scratch.iter().copied(), x, z, y, reach)
    }

    fn overhead_ids(
        &self,
        ids: impl Iterator<Item = u32>,
        x: f32,
        z: f32,
        y: f32,
        reach: f32,
    ) -> Option<f32> {
        let (lo, hi) = (y + self.params.overhead_clearance_eps, y + reach);
        let mut best: Option<(f32, u32)> = None;
        for i in ids {
            let Some(t) = self.tris.get(i as usize) else {
                continue;
            };
            let roof = t.floor || (t.walkable && t.n[1] < 0.0);
            if !roof || t.hi[1] < lo || t.lo[1] > hi {
                continue;
            }
            if let Some(h) = self.height_on(t, x, z)
                && h > lo
                && h <= hi
                && best.is_none_or(|b| h < b.0 || (h == b.0 && i < b.1))
            {
                best = Some((h, i));
            }
        }
        best.map(|(h, _)| h)
    }

    /// Earliest parameter `s` in `[0, 1]` where the segment `p0 + s * d` intersects any triangle
    /// from either side (Moller-Trumbore).
    ///
    /// Ties at identical `s` go to the smallest triangle id. Candidates are the triangles whose
    /// 3-D box overlaps the segment's box, so the result is the same as
    /// [`Self::segment_hit_with`] gives with any [`TriIndex`].
    pub fn segment_hit(&self, p0: [f32; 3], d: [f32; 3], scratch: &mut Vec<u32>) -> Option<f32> {
        self.segment_hit_with(self, p0, d, scratch)
    }

    /// [`StaticTriSet::segment_hit`] driven by any [`TriIndex`], order-independent via smallest-id
    /// tie-breaking.
    pub fn segment_hit_with<I: TriIndex>(
        &self,
        index: &I,
        p0: [f32; 3],
        d: [f32; 3],
        scratch: &mut Vec<u32>,
    ) -> Option<f32> {
        let p1 = add3(p0, d);
        let lo = [
            det_min(p0[0], p1[0]),
            det_min(p0[1], p1[1]),
            det_min(p0[2], p1[2]),
        ];
        let hi = [
            det_max(p0[0], p1[0]),
            det_max(p0[1], p1[1]),
            det_max(p0[2], p1[2]),
        ];
        index.query_box(lo, hi, scratch);
        self.segment_hit_ids(scratch, p0, d, p1)
    }

    fn segment_hit_ids(&self, ids: &[u32], p0: [f32; 3], d: [f32; 3], p1: [f32; 3]) -> Option<f32> {
        let (lo_y, hi_y) = (det_min(p0[1], p1[1]), det_max(p0[1], p1[1]));
        let mut best: Option<(f32, u32)> = None;
        for &i in ids {
            let Some(t) = self.tris.get(i as usize) else {
                continue;
            };
            if t.hi[1] < lo_y || t.lo[1] > hi_y {
                continue;
            }
            let (e1, e2) = (sub3(t.b, t.a), sub3(t.c, t.a));
            let pv = cross3(d, e2);
            let det = dot3(e1, pv);
            if det.is_nan() || det.abs() < 1e-12 {
                continue;
            }
            let inv = 1.0 / det;
            let tv = sub3(p0, t.a);
            let u = dot3(tv, pv) * inv;
            if !(0.0..=1.0).contains(&u) {
                continue;
            }
            let qv = cross3(tv, e1);
            let v = dot3(d, qv) * inv;
            if !(v >= 0.0 && u + v <= 1.0) {
                continue;
            }
            let s = dot3(e2, qv) * inv;
            if (0.0..=1.0).contains(&s) && best.is_none_or(|b| s < b.0 || (s == b.0 && i < b.1)) {
                best = Some((s, i));
            }
        }
        best.map(|(s, _)| s)
    }

    /// Ground-plane bounding boxes `([min_x, min_z], [max_x, max_z])` of every triangle followed
    /// by every hole, in index order.
    #[must_use]
    pub fn footprints(&self) -> Vec<([f32; 2], [f32; 2])> {
        let tris = self.tris.iter().map(|t| ([t.lo[0], t.lo[2]], [t.hi[0], t.hi[2]]));
        tris.chain(self.holes.iter().map(|h| (h.lo, h.hi))).collect()
    }

    /// Heights of every roof over `(x, z)`, in ascending triangle-id order.
    ///
    /// A roof is a floor triangle or a walkable triangle whose normal faces down, the same test
    /// as [`Self::overhead`]. Candidates come from the [`Self::slack_margin`] square, so this
    /// matches [`Self::roof_heights_at_with`] for every [`TriIndex`].
    pub(crate) fn roof_heights_at(&self, x: f32, z: f32, out: &mut Vec<f32>) {
        out.clear();
        let mut scratch = Vec::new();
        for i in self.slack_column(x, z, &mut scratch) {
            self.push_roof_height(i, x, z, out);
        }
    }

    /// [`StaticTriSet::roof_heights_at`] driven by any [`TriIndex`].
    ///
    /// Candidate ids are sorted and deduplicated so the heights stay in ascending triangle-id
    /// order. The index is queried with the slack square, not the exact column: a point just
    /// outside a triangle's XZ box can still lie within `edge_slack` of that roof.
    pub(crate) fn roof_heights_at_with<I: TriIndex>(
        &self,
        index: &I,
        x: f32,
        z: f32,
        scratch: &mut Vec<u32>,
        out: &mut Vec<f32>,
    ) {
        out.clear();
        self.slack_column_of(index, x, z, scratch);
        scratch.sort_unstable();
        scratch.dedup();
        for &i in scratch.iter() {
            self.push_roof_height(i, x, z, out);
        }
    }

    fn push_roof_height(&self, id: u32, x: f32, z: f32, out: &mut Vec<f32>) {
        let Some(t) = self.tris.get(id as usize) else {
            return;
        };
        let roof = t.floor || (t.walkable && t.n[1] < 0.0);
        if roof && let Some(h) = self.height_on(t, x, z) {
            out.push(h);
        }
    }

    /// Heights of all floor triangles over `(x, z)`, in ascending triangle-id order. Candidates
    /// come from the [`Self::slack_margin`] square, as [`Self::highest_floor`] describes.
    pub fn floors_at(&self, x: f32, z: f32, out: &mut Vec<f32>) {
        out.clear();
        let mut scratch = Vec::new();
        for i in self.slack_column(x, z, &mut scratch) {
            let t = &self.tris[i as usize];
            if t.floor
                && let Some(h) = self.height_on(t, x, z)
            {
                out.push(h);
            }
        }
    }

    /// [`StaticTriSet::floors_at`] driven by any [`TriIndex`]: sorts and deduplicates candidate
    /// ids so output heights are always in ascending triangle-id order regardless of index order.
    pub fn floors_at_with<I: TriIndex>(
        &self,
        index: &I,
        x: f32,
        z: f32,
        scratch: &mut Vec<u32>,
        out: &mut Vec<f32>,
    ) {
        out.clear();
        self.slack_column_of(index, x, z, scratch);
        scratch.sort_unstable();
        scratch.dedup();
        for &i in scratch.iter() {
            let Some(t) = self.tris.get(i as usize) else {
                continue;
            };
            if t.floor
                && let Some(h) = self.height_on(t, x, z)
            {
                out.push(h);
            }
        }
    }

    /// Heights, upward normals and triangle ids of all floor triangles over `(x, z)`, in ascending
    /// triangle-id order. Candidates come from the [`Self::slack_margin`] square, as
    /// [`Self::highest_floor`] describes.
    pub fn floor_hits_at(&self, x: f32, z: f32, out: &mut Vec<(f32, [f32; 3], u32)>) {
        out.clear();
        let mut scratch = Vec::new();
        for i in self.slack_column(x, z, &mut scratch) {
            let t = &self.tris[i as usize];
            if t.floor
                && let Some(h) = self.height_on(t, x, z)
            {
                let n = if t.n[1] < 0.0 { scale3(t.n, -1.0) } else { t.n };
                out.push((h, n, i));
            }
        }
    }

    /// [`StaticTriSet::floor_hits_at`] driven by any [`TriIndex`]: sorts and deduplicates candidate
    /// ids so output hits are always in ascending triangle-id order regardless of index order.
    pub fn floor_hits_at_with<I: TriIndex>(
        &self,
        index: &I,
        x: f32,
        z: f32,
        scratch: &mut Vec<u32>,
        out: &mut Vec<(f32, [f32; 3], u32)>,
    ) {
        out.clear();
        self.slack_column_of(index, x, z, scratch);
        scratch.sort_unstable();
        scratch.dedup();
        for &i in scratch.iter() {
            let Some(t) = self.tris.get(i as usize) else {
                continue;
            };
            if t.floor
                && let Some(h) = self.height_on(t, x, z)
            {
                let n = if t.n[1] < 0.0 { scale3(t.n, -1.0) } else { t.n };
                out.push((h, n, i));
            }
        }
    }

    /// Whether any roof (floor or downward-facing ceiling) enters the cylinder of radius `radius`
    /// centered at `(at[0], at[2])` across heights `[at[1] + overhead_clearance_eps, at[1] + height]`.
    ///
    /// Candidates are the triangles whose 3-D box overlaps the query band, so the result is the
    /// same as [`Self::roof_near_with`] gives with any [`TriIndex`].
    #[must_use]
    pub fn roof_near(&self, at: [f32; 3], height: f32, radius: f32) -> bool {
        self.roof_near_with(self, at, height, radius)
    }

    /// [`StaticTriSet::roof_near`] driven by any [`TriIndex`] (existential; order-independent).
    #[must_use]
    pub fn roof_near_with<I: TriIndex>(&self, index: &I, at: [f32; 3], height: f32, radius: f32) -> bool {
        let eps = self.params.overhead_clearance_eps;
        let lo = [at[0] - radius, at[1] + eps, at[2] - radius];
        let hi = [at[0] + radius, at[1] + height, at[2] + radius];
        index.any_in_box(lo, hi, &mut |id| {
            let Some(t) = self.tris.get(id as usize) else {
                return false;
            };
            if !(t.floor || (t.walkable && t.n[1] < 0.0)) {
                return false;
            }
            let poly = clip_slab(&t.corners(), at[1] + eps, at[1] + height);
            poly.len() >= 2 && segment_polygon_distance(&poly, (at[0], at[2]), (at[0], at[2])) < radius
        })
    }

    /// Whether the portion between heights `y0` and `y1` of any wall or ceiling comes closer than
    /// `r` to the XZ segment `a..b` (a point when `a == b`).
    ///
    /// Candidates are the triangles whose 3-D box overlaps the query band, so the result is the
    /// same as [`Self::wall_near_with`] gives with any [`TriIndex`].
    #[must_use]
    pub fn wall_near(&self, a: (f32, f32), b: (f32, f32), y0: f32, y1: f32, r: f32) -> bool {
        self.wall_near_with(self, a, b, y0, y1, r)
    }

    /// [`StaticTriSet::wall_near`] driven by any [`TriIndex`] (existential; order-independent).
    #[must_use]
    pub fn wall_near_with<I: TriIndex>(
        &self,
        index: &I,
        a: (f32, f32),
        b: (f32, f32),
        y0: f32,
        y1: f32,
        r: f32,
    ) -> bool {
        let lo = [det_min(a.0, b.0) - r, y0, det_min(a.1, b.1) - r];
        let hi = [det_max(a.0, b.0) + r, y1, det_max(a.1, b.1) + r];
        index.any_in_box(lo, hi, &mut |id| {
            let Some(t) = self.tris.get(id as usize) else {
                return false;
            };
            if t.floor || t.hi[1] < y0 || t.lo[1] > y1 {
                return false;
            }
            let poly = clip_slab(&t.corners(), y0, y1);
            poly.len() >= 2 && segment_polygon_distance(&poly, a, b) < r
        })
    }
}

impl TriIndex for StaticTriSet {
    /// Candidate triangle ids overlapping `[lo, hi]`, in ascending triangle-id order.
    fn query_box(&self, lo: [f32; 3], hi: [f32; 3], out: &mut Vec<u32>) {
        out.clear();
        if self.tris.is_empty()
            || lo[0] > hi[0]
            || lo[1] > hi[1]
            || lo[2] > hi[2]
            || lo.iter().any(|v| v.is_nan())
            || hi.iter().any(|v| v.is_nan())
        {
            return;
        }
        let cell = self.params.cell;
        if hi[0] < self.x0
            || hi[2] < self.z0
            || lo[0] > self.x0 + self.nx as f32 * cell
            || lo[2] > self.z0 + self.nz as f32 * cell
        {
            return;
        }
        let (cx0, cz0) = self.cell(lo[0], lo[2]);
        let (cx1, cz1) = self.cell(hi[0], hi[2]);
        for cz in cz0..=cz1 {
            for cx in cx0..=cx1 {
                let c = cz * self.nx + cx;
                for &id in &self.items[self.start[c] as usize..self.start[c + 1] as usize] {
                    let t = &self.tris[id as usize];
                    if aabb_overlaps(t.lo, t.hi, lo, hi) {
                        out.push(id);
                    }
                }
            }
        }
        out.sort_unstable();
        out.dedup();
    }

    /// Candidate triangle ids whose XZ bounding box contains `(x, z)`, in ascending triangle-id
    /// order.
    fn query_column(&self, x: f32, z: f32, out: &mut Vec<u32>) {
        out.clear();
        if x.is_nan() || z.is_nan() {
            return;
        }
        for &id in self.at(x, z) {
            let t = &self.tris[id as usize];
            if t.lo[0] <= x && x <= t.hi[0] && t.lo[2] <= z && z <= t.hi[2] {
                out.push(id);
            }
        }
    }

    fn any_in_box(&self, lo: [f32; 3], hi: [f32; 3], visit: &mut dyn FnMut(u32) -> bool) -> bool {
        if self.tris.is_empty()
            || lo[0] > hi[0]
            || lo[1] > hi[1]
            || lo[2] > hi[2]
            || lo.iter().any(|v| v.is_nan())
            || hi.iter().any(|v| v.is_nan())
        {
            return false;
        }
        let cell = self.params.cell;
        if hi[0] < self.x0
            || hi[2] < self.z0
            || lo[0] > self.x0 + self.nx as f32 * cell
            || lo[2] > self.z0 + self.nz as f32 * cell
        {
            return false;
        }
        let (cx0, cz0) = self.cell(lo[0], lo[2]);
        let (cx1, cz1) = self.cell(hi[0], hi[2]);
        for cz in cz0..=cz1 {
            for cx in cx0..=cx1 {
                let c = cz * self.nx + cx;
                for &id in &self.items[self.start[c] as usize..self.start[c + 1] as usize] {
                    let t = &self.tris[id as usize];
                    if aabb_overlaps(t.lo, t.hi, lo, hi) && visit(id) {
                        return true;
                    }
                }
            }
        }
        false
    }
}

impl StaticTriSet {
    /// An empty triangle set with [`LayeredGroundParams::default`] and no triangles or holes.
    #[must_use]
    pub fn empty() -> Self {
        Self {
            tris: Vec::new(),
            holes: Vec::new(),
            params: LayeredGroundParams::default(),
            x0: 0.0,
            z0: 0.0,
            nx: 0,
            nz: 0,
            start: vec![0],
            items: Vec::new(),
            low_y: f32::MAX,
            fingerprint: fnv1a_extend(FNV1A_OFFSET, &0u64.to_le_bytes()),
            slack_margin: 0.0,
        }
    }

    /// Whether this set contains no triangles.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.tris.is_empty()
    }

    /// Convert triangle `id` to a [`SourceTriangle`] in the shared triangle id space (`material`:
    /// `0` = floor, `1` = wall, `2` = ceiling). Returns `None` if `id` is out of range.
    #[must_use]
    pub fn source_triangle(&self, id: u32) -> Option<SourceTriangle> {
        let t = self.tris.get(id as usize)?;
        let material = match t.role() {
            TriRole::Floor => 0,
            TriRole::Wall => 1,
            TriRole::Ceiling => 2,
        };
        Some(SourceTriangle {
            id,
            vertices: [
                Vec3::new(t.a[0], t.a[1], t.a[2]),
                Vec3::new(t.b[0], t.b[1], t.b[2]),
                Vec3::new(t.c[0], t.c[1], t.c[2]),
            ],
            edge_flags: 0,
            material,
        })
    }

    /// Axis-aligned bounding box of all stored triangles (zero box when empty).
    #[must_use]
    pub fn bounds_aabb(&self) -> Aabb {
        if self.tris.is_empty() {
            return Aabb {
                lower: Vec3::ZERO,
                upper: Vec3::ZERO,
            };
        }
        let mut lo = self.tris[0].lo;
        let mut hi = self.tris[0].hi;
        for t in &self.tris[1..] {
            for k in 0..3 {
                lo[k] = det_min(lo[k], t.lo[k]);
                hi[k] = det_max(hi[k], t.hi[k]);
            }
        }
        Aabb {
            lower: Vec3::new(lo[0], lo[1], lo[2]),
            upper: Vec3::new(hi[0], hi[1], hi[2]),
        }
    }

    /// Build a deterministic [`BvhTriIndex`] over this set's triangle list with every `u32` id
    /// preserved unchanged.
    #[must_use]
    pub fn build_bvh_index(&self) -> BvhTriIndex {
        let bounds: Vec<([f32; 3], [f32; 3])> = self.tris.iter().map(|t| (t.lo, t.hi)).collect();
        BvhTriIndex::from_aabbs(&bounds, false)
    }

    /// Expose this triangle set as a [`TriangleSource`] driven by an arbitrary [`TriIndex`] (such
    /// as [`BvhTriIndex`] or a cell index) over the same `u32` triangle ids.
    #[must_use]
    pub fn as_triangle_source_with<'a, I: TriIndex>(&'a self, index: &'a I) -> IndexedTriSource<'a, I> {
        IndexedTriSource { store: self, index }
    }
}

/// A [`StaticTriSet`] exposed through [`TriangleSource`] using an external [`TriIndex`] over its
/// triangle list.
///
/// Visits triangles in `index`'s pinned traversal order, testing exact SAT AABB-triangle overlap
/// before yielding each [`SourceTriangle`].
#[derive(Clone, Copy, Debug)]
pub struct IndexedTriSource<'a, I: TriIndex> {
    store: &'a StaticTriSet,
    index: &'a I,
}

impl<I: TriIndex> TriangleSource for IndexedTriSource<'_, I> {
    fn visit_overlaps(&self, aabb: Aabb, visit: &mut dyn FnMut(SourceTriangle) -> bool) {
        let mut ids = Vec::new();
        self.index.query_box(
            [aabb.lower.x, aabb.lower.y, aabb.lower.z],
            [aabb.upper.x, aabb.upper.y, aabb.upper.z],
            &mut ids,
        );
        let center = (aabb.lower + aabb.upper).scale(0.5);
        let extent = aabb.upper - center;
        for id in ids {
            let Some(tri) = self.store.source_triangle(id) else {
                continue;
            };
            if test_bounds_triangle_overlap(center, extent, tri.vertices[0], tri.vertices[1], tri.vertices[2])
                && !visit(tri)
            {
                return;
            }
        }
    }

    fn triangle_by_id(&self, id: u32) -> Option<SourceTriangle> {
        self.store.source_triangle(id)
    }

    fn bounds(&self) -> Aabb {
        self.store.bounds_aabb()
    }
}

impl TriangleSource for StaticTriSet {
    fn visit_overlaps(&self, aabb: Aabb, visit: &mut dyn FnMut(SourceTriangle) -> bool) {
        self.as_triangle_source_with(self).visit_overlaps(aabb, visit);
    }

    fn triangle_by_id(&self, id: u32) -> Option<SourceTriangle> {
        self.source_triangle(id)
    }

    fn bounds(&self) -> Aabb {
        self.bounds_aabb()
    }
}

/// Persistent geometry hash: folds the base fingerprint, every parameter that changes what the
/// set does, the triangles (vertices and role flags) and the holes.
///
/// The parameters fold in `LayeredGroundParams` declaration order: `walkable_ny` (which triangles
/// are floors), the query tolerances `edge_slack` and `overhead_clearance_eps`, the layered-ground
/// and ray-march settings the set carries for its callers, and the whole of `SurfaceLimits` (what
/// a build, a restore or a merge accepts). Only `cell` is left out: it shapes the derived CSR
/// grid and no answer depends on it. The CSR arrays and the slack margin are derived and never
/// hashed.
impl StateHash for StaticTriSet {
    fn hash_into(&self, mix: &mut Mix) {
        self.fingerprint.hash_into(mix);
        let p = self.params;
        p.walkable_ny.hash_into(mix);
        p.step_up.hash_into(mix);
        p.head_clearance.hash_into(mix);
        p.wall_foot.hash_into(mix);
        p.wall_radius_min.hash_into(mix);
        p.wall_radius_max.hash_into(mix);
        p.overhead_reach.hash_into(mix);
        p.lost_depth.hash_into(mix);
        p.ride_base.hash_into(mix);
        p.ride_kink.hash_into(mix);
        p.ride_fall.hash_into(mix);
        p.shot_step.hash_into(mix);
        p.shot_max_steps.hash_into(mix);
        p.shot_refine.hash_into(mix);
        p.edge_slack.hash_into(mix);
        p.overhead_clearance_eps.hash_into(mix);
        p.head_slop.hash_into(mix);
        p.roof_normal_epsilon.hash_into(mix);
        p.wall_passes.hash_into(mix);
        p.limits.hash_into(mix);
        mix.u64(self.tris.len() as u64);
        for t in &self.tris {
            t.a.hash_into(mix);
            t.b.hash_into(mix);
            t.c.hash_into(mix);
            t.walkable.hash_into(mix);
            t.floor.hash_into(mix);
        }
        mix.u64(self.holes.len() as u64);
        for h in &self.holes {
            h.pts.hash_into(mix);
        }
    }
}

impl DetState for StaticTriSet {
    const STATE_TAG: [u8; 8] = *b"stattris";
    /// Version 2 adds the `max_holes` and `max_hole_vertices` limits to the saved parameters.
    const STATE_VERSION: u32 = 2;

    fn save(&self, w: &mut DetWriter) {
        let p = self.params;
        w.f32(p.walkable_ny);
        w.f32(p.step_up);
        w.f32(p.head_clearance);
        w.f32(p.wall_foot);
        w.f32(p.wall_radius_min);
        w.f32(p.wall_radius_max);
        w.f32(p.cell);
        w.f32(p.overhead_reach);
        w.f32(p.lost_depth);
        w.f32(p.ride_base);
        w.f32(p.ride_kink);
        w.f32(p.ride_fall);
        w.f32(p.shot_step);
        w.u32(p.shot_max_steps);
        w.u32(p.shot_refine);
        w.f32(p.edge_slack);
        w.f32(p.overhead_clearance_eps);
        w.f32(p.head_slop);
        w.f32(p.roof_normal_epsilon);
        w.u32(p.wall_passes);
        w.u64(p.limits.max_triangles as u64);
        w.u64(p.limits.max_cells as u64);
        w.u64(p.limits.max_references as u64);
        w.u64(p.limits.max_axis_cells as u64);
        w.u64(p.limits.max_holes as u64);
        w.u64(p.limits.max_hole_vertices as u64);
        w.u64(self.fingerprint);

        w.length(self.tris.len());
        for t in &self.tris {
            for v in [t.a, t.b, t.c] {
                for c in v {
                    w.f32(c);
                }
            }
            // Persist role flags so `load` preserves exact triangle ids and roles while rebuilding
            // derived normals, bounds and the CSR index.
            let can_floor = !(t.walkable && !t.floor);
            w.bool(can_floor);
        }
        w.length(self.holes.len());
        for h in &self.holes {
            w.length(h.pts.len());
            for pt in &h.pts {
                w.f32(pt[0]);
                w.f32(pt[1]);
            }
        }
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let params = LayeredGroundParams {
            walkable_ny: r.f32()?,
            step_up: r.f32()?,
            head_clearance: r.f32()?,
            wall_foot: r.f32()?,
            wall_radius_min: r.f32()?,
            wall_radius_max: r.f32()?,
            cell: r.f32()?,
            overhead_reach: r.f32()?,
            lost_depth: r.f32()?,
            ride_base: r.f32()?,
            ride_kink: r.f32()?,
            ride_fall: r.f32()?,
            shot_step: r.f32()?,
            shot_max_steps: r.u32()?,
            shot_refine: r.u32()?,
            edge_slack: r.f32()?,
            overhead_clearance_eps: r.f32()?,
            head_slop: r.f32()?,
            roof_normal_epsilon: r.f32()?,
            wall_passes: r.u32()?,
            limits: SurfaceLimits {
                max_triangles: usize::try_from(r.u64()?)
                    .map_err(|_| DetStateError::bad_value("max_triangles overflow"))?,
                max_cells: usize::try_from(r.u64()?)
                    .map_err(|_| DetStateError::bad_value("max_cells overflow"))?,
                max_references: usize::try_from(r.u64()?)
                    .map_err(|_| DetStateError::bad_value("max_references overflow"))?,
                max_axis_cells: usize::try_from(r.u64()?)
                    .map_err(|_| DetStateError::bad_value("max_axis_cells overflow"))?,
                max_holes: usize::try_from(r.u64()?)
                    .map_err(|_| DetStateError::bad_value("max_holes overflow"))?,
                max_hole_vertices: usize::try_from(r.u64()?)
                    .map_err(|_| DetStateError::bad_value("max_hole_vertices overflow"))?,
            },
        };
        if !params.is_valid() {
            return Err(DetStateError::bad_value("invalid LayeredGroundParams"));
        }
        let fingerprint = r.u64()?;

        let tri_count = r.length()?;
        if tri_count > params.limits.max_triangles {
            return Err(DetStateError::bad_value("triangle count exceeds limits"));
        }
        let mut tris = Vec::with_capacity(tri_count.min(256));
        for _ in 0..tri_count {
            let a = [r.f32()?, r.f32()?, r.f32()?];
            let b = [r.f32()?, r.f32()?, r.f32()?];
            let c = [r.f32()?, r.f32()?, r.f32()?];
            let can_floor = r.bool()?;
            let raw = [a, b, c];
            if !raw.iter().flatten().all(|v| v.is_finite()) {
                return Err(DetStateError::bad_value("non-finite triangle coordinate"));
            }
            let n = match face_normal(a, b, c) {
                Normal::Unit(n) => n,
                Normal::Degenerate => {
                    return Err(DetStateError::bad_value("degenerate triangle in snapshot"));
                }
                Normal::Overflow => {
                    return Err(DetStateError::bad_value("triangle normal overflows in snapshot"));
                }
            };
            let mut lo = [f32::MAX; 3];
            let mut hi = [f32::MIN; 3];
            for p in &raw {
                for ((lo_i, hi_i), &val) in lo.iter_mut().zip(&mut hi).zip(p) {
                    *lo_i = det_min(*lo_i, val);
                    *hi_i = det_max(*hi_i, val);
                }
            }
            let walkable = if can_floor {
                n[1].abs() >= params.walkable_ny
            } else {
                n[1] <= -params.walkable_ny
            };
            tris.push(StaticTri {
                a,
                b,
                c,
                n,
                walkable,
                floor: can_floor && walkable,
                lo,
                hi,
            });
        }

        // Hole counts and vertices are capped as they are read, before a hole buffer can grow
        // past the limits the snapshot itself carries.
        let hole_count = r.length()?;
        if hole_count > params.limits.max_holes {
            return Err(DetStateError::bad_value("hole count exceeds limits"));
        }
        let mut polys = Vec::with_capacity(hole_count.min(64));
        let mut hole_vertices = 0usize;
        for _ in 0..hole_count {
            let pt_count = r.length()?;
            if pt_count < 3 {
                return Err(DetStateError::bad_value("hole polygon under 3 vertices"));
            }
            hole_vertices = hole_vertices.saturating_add(pt_count);
            if hole_vertices > params.limits.max_hole_vertices {
                return Err(DetStateError::bad_value("hole vertex count exceeds limits"));
            }
            let mut pts = Vec::with_capacity(pt_count.min(64));
            let mut lo = [f32::MAX; 2];
            let mut hi = [f32::MIN; 2];
            for _ in 0..pt_count {
                let pt = [r.f32()?, r.f32()?];
                if !pt[0].is_finite() || !pt[1].is_finite() {
                    return Err(DetStateError::bad_value("non-finite hole coordinate"));
                }
                lo[0] = det_min(lo[0], pt[0]);
                lo[1] = det_min(lo[1], pt[1]);
                hi[0] = det_max(hi[0], pt[0]);
                hi[1] = det_max(hi[1], pt[1]);
                pts.push(pt);
            }
            polys.push(HolePoly { pts, lo, hi });
        }

        Self::finish_index(tris, polys, params, fingerprint).map_err(DetStateError::bad_value)
    }
}

/// Parameters and hard caps for [`MeshGroundSet`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MeshGroundParams {
    /// Minimum world-space outward `normal.y` for a placed triangle to classify as a floor rather
    /// than a wall. Neutral default: `0.70710677` (`cos(45°)`).
    pub floor_ny: f32,
    /// Maximum number of mesh classes held in one [`MeshGroundSet`].
    pub max_classes: usize,
    /// Maximum floor triangles per class.
    pub max_class_floors: usize,
    /// Maximum wall triangles per class.
    pub max_class_walls: usize,
    /// Largest absolute local-space coordinate allowed in any class, metres.
    pub max_class_extent: f32,
    /// Maximum floor triangles emitted across all instances in [`MeshGroundSet::place_batch`].
    pub max_placed_floors: usize,
    /// Maximum wall triangles emitted across all instances in [`MeshGroundSet::place_batch`].
    pub max_placed_walls: usize,
}

impl MeshGroundParams {
    /// Neutral Regia defaults.
    pub const REGIA: MeshGroundParams = MeshGroundParams {
        floor_ny: core::f32::consts::FRAC_1_SQRT_2,
        max_classes: 256,
        max_class_floors: 4096,
        max_class_walls: 16_384,
        max_class_extent: 4096.0,
        max_placed_floors: 1 << 18,
        max_placed_walls: 1 << 18,
    };
}

impl Default for MeshGroundParams {
    #[inline]
    fn default() -> Self {
        Self::REGIA
    }
}

/// Why a [`MeshGroundSet`] could not be built.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MeshGroundError {
    /// A coordinate is non-finite or exceeds `MeshGroundParams::max_class_extent`.
    NotFinite,
    /// Class count exceeds `MeshGroundParams::max_classes`.
    TooManyClasses(usize),
    /// The named class exceeds `MeshGroundParams::max_class_floors`.
    TooManyClassTriangles(String, usize),
    /// The named class exceeds `MeshGroundParams::max_class_walls`.
    TooManyClassWalls(String, usize),
}

impl fmt::Display for MeshGroundError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MeshGroundError::NotFinite => {
                write!(f, "a mesh ground coordinate is not finite or exceeds extent")
            }
            MeshGroundError::TooManyClasses(n) => write!(f, "{n} mesh ground classes exceeds limit"),
            MeshGroundError::TooManyClassTriangles(name, n) => {
                write!(f, "mesh ground class {name:?}: {n} floor triangles exceeds limit")
            }
            MeshGroundError::TooManyClassWalls(name, n) => {
                write!(f, "mesh ground class {name:?}: {n} wall triangles exceeds limit")
            }
        }
    }
}

impl std::error::Error for MeshGroundError {}

/// World-space floor and wall triangles emitted by placing classes from [`MeshGroundSet`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PlacedTriangles {
    /// Placed floor triangles (world coordinates).
    pub floors: Vec<[[f32; 3]; 3]>,
    /// Placed solid wall/ceiling triangles (world coordinates, wound outward).
    pub walls: Vec<[[f32; 3]; 3]>,
}

#[derive(Clone, Debug, PartialEq)]
struct MeshClass {
    name: String,
    floors: Vec<[[f32; 3]; 3]>,
    walls: Vec<[[f32; 3]; 3]>,
}

/// Per-class local-space floor and wall triangle sets (x right, y up, z front, metres), wound
/// outward, placed into world space by an explicit translation and 3x3 basis.
#[derive(Clone, Debug, PartialEq)]
pub struct MeshGroundSet {
    /// Classes sorted ascending by lowercase name.
    classes: Vec<MeshClass>,
    params: MeshGroundParams,
    fingerprint: u64,
}

impl MeshGroundSet {
    /// Build a [`MeshGroundSet`] with floor triangles only using [`MeshGroundParams::default`].
    ///
    /// # Errors
    ///
    /// As [`MeshGroundSet::with_walls_and_params`].
    pub fn new(classes: Vec<(String, Vec<[[f32; 3]; 3]>)>) -> Result<Self, MeshGroundError> {
        Self::new_with(classes, MeshGroundParams::default())
    }

    /// Build a [`MeshGroundSet`] with floor triangles only and explicit `params`.
    ///
    /// # Errors
    ///
    /// As [`MeshGroundSet::with_walls_and_params`].
    pub fn new_with(
        classes: Vec<(String, Vec<[[f32; 3]; 3]>)>,
        params: MeshGroundParams,
    ) -> Result<Self, MeshGroundError> {
        Self::with_walls_and_params(
            classes.into_iter().map(|(n, t)| (n, t, Vec::new())).collect(),
            params,
        )
    }

    /// Build a [`MeshGroundSet`] with floor and wall triangles per class using
    /// [`MeshGroundParams::default`].
    ///
    /// # Errors
    ///
    /// As [`MeshGroundSet::with_walls_and_params`].
    pub fn with_walls(classes: Vec<MeshClassInput>) -> Result<Self, MeshGroundError> {
        Self::with_walls_and_params(classes, MeshGroundParams::default())
    }

    /// Build a [`MeshGroundSet`] with floor and wall triangles per class and explicit `params`.
    ///
    /// Class names are trimmed and compared ASCII case-insensitively; empty names are skipped and
    /// duplicate names keep the first entry. Zero-area triangles (`area2 <= 1e-9`) are dropped.
    ///
    /// # Errors
    ///
    /// Returns [`MeshGroundError`] when class counts, per-class triangle caps, coordinate
    /// finiteness or `max_class_extent` are violated.
    pub fn with_walls_and_params(
        classes: Vec<MeshClassInput>,
        params: MeshGroundParams,
    ) -> Result<Self, MeshGroundError> {
        if classes.len() > params.max_classes {
            return Err(MeshGroundError::TooManyClasses(classes.len()));
        }
        let mut out: Vec<MeshClass> = Vec::with_capacity(classes.len());
        for (name, floors, walls) in classes {
            let name = name.trim().to_ascii_lowercase();
            if floors.len() > params.max_class_floors {
                return Err(MeshGroundError::TooManyClassTriangles(name, floors.len()));
            }
            if walls.len() > params.max_class_walls {
                return Err(MeshGroundError::TooManyClassWalls(name, walls.len()));
            }
            let fine = |v: &f32| v.is_finite() && v.abs() <= params.max_class_extent;
            if !floors.iter().chain(&walls).flatten().flatten().all(fine) {
                return Err(MeshGroundError::NotFinite);
            }
            if name.is_empty() || out.iter().any(|c| c.name == name) {
                continue;
            }
            let keep = |t: Vec<[[f32; 3]; 3]>| -> Vec<[[f32; 3]; 3]> {
                t.into_iter().filter(|tri| area2(tri) > 1e-9).collect()
            };
            out.push(MeshClass {
                name,
                floors: keep(floors),
                walls: keep(walls),
            });
        }
        out.sort_by(|a, b| a.name.cmp(&b.name));
        let mut h = FNV1A_OFFSET;
        h = fnv1a_extend(h, b"object-ground/2");
        h = fnv1a_extend(h, &(out.len() as u64).to_le_bytes());
        for c in &out {
            h = fnv1a_extend(h, &(c.name.len() as u64).to_le_bytes());
            h = fnv1a_extend(h, c.name.as_bytes());
            for tris in [&c.floors, &c.walls] {
                h = fnv1a_extend(h, &(tris.len() as u64).to_le_bytes());
                for v in tris.iter().flatten().flatten() {
                    h = fnv1a_extend(h, &v.to_bits().to_le_bytes());
                }
            }
        }
        Ok(MeshGroundSet {
            classes: out,
            params,
            fingerprint: h,
        })
    }

    /// Parameters this set was built with.
    #[inline]
    #[must_use]
    pub fn params(&self) -> MeshGroundParams {
        self.params
    }

    /// 64-bit FNV-1a fingerprint over sorted class names and triangle coordinates.
    #[inline]
    #[must_use]
    pub fn fingerprint(&self) -> u64 {
        self.fingerprint
    }

    /// Number of registered classes.
    #[inline]
    #[must_use]
    pub fn class_count(&self) -> usize {
        self.classes.len()
    }

    /// Total floor triangles across all classes.
    #[must_use]
    pub fn triangle_count(&self) -> usize {
        self.classes.iter().map(|c| c.floors.len()).sum()
    }

    /// Total wall triangles across all classes.
    #[must_use]
    pub fn wall_count(&self) -> usize {
        self.classes.iter().map(|c| c.walls.len()).sum()
    }

    /// Whether no class is registered.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.classes.is_empty()
    }

    /// Sorted class names.
    pub fn class_names(&self) -> impl Iterator<Item = &str> {
        self.classes.iter().map(|c| c.name.as_str())
    }

    /// `(name, floor_count, wall_count)` for every class, sorted by name.
    pub fn class_counts(&self) -> impl Iterator<Item = (&str, usize, usize)> {
        self.classes
            .iter()
            .map(|c| (c.name.as_str(), c.floors.len(), c.walls.len()))
    }

    /// Whether `name` (ASCII case-insensitive, trimmed) is registered.
    #[inline]
    #[must_use]
    pub fn carries(&self, name: &str) -> bool {
        self.index_of(name).is_some()
    }

    /// Index of class `name` (ASCII case-insensitive, trimmed).
    #[must_use]
    pub fn index_of(&self, name: &str) -> Option<usize> {
        let key = name.trim().as_bytes();
        self.classes
            .binary_search_by(|c| c.name.bytes().cmp(key.iter().map(u8::to_ascii_lowercase)))
            .ok()
    }

    /// Place class `index` at `position` with column basis `basis = [right, up, front]`, appending
    /// at most `floor_room` floor triangles and `wall_room` wall triangles into `out`.
    ///
    /// Zero-area triangles and triangles whose transformed face normal is not finite are skipped.
    /// Each other triangle whose outward `normal.y >= params.floor_ny` is emitted as a floor, and
    /// every other one as a wall wound outward (flipped when `basis` has negative determinant).
    /// Returns `(floors_added, walls_added)`. Out-of-range `index` returns `(0, 0)`.
    pub fn place(
        &self,
        index: usize,
        position: [f32; 3],
        basis: [[f32; 3]; 3],
        floor_room: usize,
        wall_room: usize,
        out: &mut PlacedTriangles,
    ) -> (usize, usize) {
        let Some(class) = self.classes.get(index) else {
            return (0, 0);
        };
        let [right, up_axis, front] = basis;
        let at = |p: [f32; 3]| -> [f32; 3] {
            add3(
                position,
                add3(
                    add3(scale3(right, p[0]), scale3(up_axis, p[1])),
                    scale3(front, p[2]),
                ),
            )
        };
        // A negative-determinant basis turns outward winding inside out.
        let mirror = dot3(cross3(right, up_axis), front) < 0.0;
        let (mut floors, mut walls) = (0, 0);
        for tri in class.floors.iter().chain(&class.walls) {
            let (a, b, c) = (at(tri[0]), at(tri[1]), at(tri[2]));
            let n = cross3(sub3(b, a), sub3(c, a));
            let len = DetMath::sqrt(&PortableTrig, dot3(n, n));
            // Zero-area triangles and triangles whose transformed normal is not finite (their
            // edges or cross product overflowed) are not placed: a later index could refuse them.
            if !n.iter().all(|v| v.is_finite()) || !len.is_finite() || len <= 1e-9 {
                continue;
            }
            let up = if mirror { -n[1] } else { n[1] };
            let ny = up / len;
            if ny >= self.params.floor_ny {
                if floors < floor_room {
                    out.floors.push([a, b, c]);
                    floors += 1;
                }
            } else if walls < wall_room {
                out.walls.push(if mirror { [a, c, b] } else { [a, b, c] });
                walls += 1;
            }
        }
        (floors, walls)
    }

    /// Place a slice of `(class_index, position, basis)` instances in order, stopping once both
    /// `params.max_placed_floors` and `params.max_placed_walls` are reached.
    pub fn place_batch(&self, placements: &[MeshPlacement], out: &mut PlacedTriangles) {
        for &(class, position, basis) in placements {
            let floor_room = self.params.max_placed_floors.saturating_sub(out.floors.len());
            let wall_room = self.params.max_placed_walls.saturating_sub(out.walls.len());
            if floor_room == 0 && wall_room == 0 {
                break;
            }
            self.place(class, position, basis, floor_room, wall_room, out);
        }
    }
}

/// Persistent hash: folds the base fingerprint, every `MeshGroundParams` field in declaration
/// order (`floor_ny` decides floor or wall, the caps decide what a build accepts and how many
/// triangles a batch emits) and the sorted classes.
impl StateHash for MeshGroundSet {
    fn hash_into(&self, mix: &mut Mix) {
        self.fingerprint.hash_into(mix);
        let p = self.params;
        p.floor_ny.hash_into(mix);
        mix.u64(p.max_classes as u64);
        mix.u64(p.max_class_floors as u64);
        mix.u64(p.max_class_walls as u64);
        p.max_class_extent.hash_into(mix);
        mix.u64(p.max_placed_floors as u64);
        mix.u64(p.max_placed_walls as u64);
        mix.u64(self.classes.len() as u64);
        for c in &self.classes {
            c.name.as_bytes().hash_into(mix);
            c.floors.hash_into(mix);
            c.walls.hash_into(mix);
        }
    }
}

impl DetState for MeshGroundSet {
    const STATE_TAG: [u8; 8] = *b"meshgrnd";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        let p = self.params;
        w.f32(p.floor_ny);
        w.u64(p.max_classes as u64);
        w.u64(p.max_class_floors as u64);
        w.u64(p.max_class_walls as u64);
        w.f32(p.max_class_extent);
        w.u64(p.max_placed_floors as u64);
        w.u64(p.max_placed_walls as u64);
        w.length(self.classes.len());
        for c in &self.classes {
            w.str(&c.name);
            w.length(c.floors.len());
            for tri in &c.floors {
                for v in tri {
                    for coord in v {
                        w.f32(*coord);
                    }
                }
            }
            w.length(c.walls.len());
            for tri in &c.walls {
                for v in tri {
                    for coord in v {
                        w.f32(*coord);
                    }
                }
            }
        }
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let params = MeshGroundParams {
            floor_ny: r.f32()?,
            max_classes: usize::try_from(r.u64()?)
                .map_err(|_| DetStateError::bad_value("max_classes overflow"))?,
            max_class_floors: usize::try_from(r.u64()?)
                .map_err(|_| DetStateError::bad_value("max_class_floors overflow"))?,
            max_class_walls: usize::try_from(r.u64()?)
                .map_err(|_| DetStateError::bad_value("max_class_walls overflow"))?,
            max_class_extent: r.f32()?,
            max_placed_floors: usize::try_from(r.u64()?)
                .map_err(|_| DetStateError::bad_value("max_placed_floors overflow"))?,
            max_placed_walls: usize::try_from(r.u64()?)
                .map_err(|_| DetStateError::bad_value("max_placed_walls overflow"))?,
        };
        let count = r.length()?;
        if count > params.max_classes {
            return Err(DetStateError::bad_value("class count exceeds max_classes"));
        }
        let mut classes = Vec::with_capacity(count.min(64));
        for _ in 0..count {
            let name = r.str()?.to_owned();
            let nf = r.length()?;
            if nf > params.max_class_floors {
                return Err(DetStateError::bad_value("class floor count exceeds limit"));
            }
            let mut floors = Vec::with_capacity(nf.min(256));
            for _ in 0..nf {
                floors.push([
                    [r.f32()?, r.f32()?, r.f32()?],
                    [r.f32()?, r.f32()?, r.f32()?],
                    [r.f32()?, r.f32()?, r.f32()?],
                ]);
            }
            let nw = r.length()?;
            if nw > params.max_class_walls {
                return Err(DetStateError::bad_value("class wall count exceeds limit"));
            }
            let mut walls = Vec::with_capacity(nw.min(256));
            for _ in 0..nw {
                walls.push([
                    [r.f32()?, r.f32()?, r.f32()?],
                    [r.f32()?, r.f32()?, r.f32()?],
                    [r.f32()?, r.f32()?, r.f32()?],
                ]);
            }
            classes.push((name, floors, walls));
        }
        Self::with_walls_and_params(classes, params).map_err(DetStateError::bad_value)
    }
}

/// Unit outward normal's `y` component for triangle `tri` (`0.0` if degenerate).
#[must_use]
pub fn outward_ny(tri: &[[f32; 3]; 3]) -> f32 {
    let n = cross3(sub3(tri[1], tri[0]), sub3(tri[2], tri[0]));
    let len = DetMath::sqrt(&PortableTrig, dot3(n, n));
    if len > 1e-9 { n[1] / len } else { 0.0 }
}

/// Twice the area of triangle `tri` (`|(b - a) × (c - a)|`).
#[must_use]
pub fn area2(tri: &[[f32; 3]; 3]) -> f32 {
    let n = cross3(sub3(tri[1], tri[0]), sub3(tri[2], tri[0]));
    DetMath::sqrt(&PortableTrig, dot3(n, n))
}

/// Fold one placed instance `(index, class, position, basis)` into a 64-bit FNV-1a placement key.
#[must_use]
pub fn extend_placement_key(
    mut key: u64,
    index: u32,
    class: usize,
    position: [f32; 3],
    basis: [[f32; 3]; 3],
) -> u64 {
    key = fnv1a_extend(key, &index.to_le_bytes());
    key = fnv1a_extend(key, &(class as u32).to_le_bytes());
    for v in [position, basis[0], basis[1], basis[2]] {
        for c in v {
            key = fnv1a_extend(key, &c.to_bits().to_le_bytes());
        }
    }
    key
}
