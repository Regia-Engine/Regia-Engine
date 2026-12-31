// SPDX-License-Identifier: MPL-2.0
//! Exact-predicate mesh arrangement booleans (`union`, `difference`, `intersection`) of two
//! overlapping closed solids (KI-WD-042, ADR-10235, ADR-16564).
//!
//! Method:
//! - Broad-phase AABB BVH finds overlapping triangle pairs across the two solids (untouched
//!   triangles pass straight through without splitting).
//! - Fast exact `orient3d` filtering ([`crate::exact::orient3d_sign`], Shewchuk 1997) eliminates
//!   non-intersecting pairs; intersecting and coplanar pairs compute exact rational intersections
//!   (`BigRat` LPIs and 2D clipping) and build a per-triangle exact 2D planar straight-line graph
//!   (PSLG) arrangement (Zhou et al., SIGGRAPH 2016; Cherchi et al., SIGGRAPH Asia 2020).
//! - Triple-plane intersections on incident triangles resolve to identical canonical 3D rational
//!   coordinates and global vertex IDs, eliminating cracks and T-junctions even on singular curved
//!   crossings such as equal-radius cylinders on intersecting axes.
//! - Canonical DCEL minimal-face extraction and triangulation ensure overlapping coplanar faces
//!   produce identical conforming sub-triangles.
//! - Connected patches away from the intersection seam are classified once per patch via exact
//!   Simulation-of-Simplicity `+X` ray casting (`(C_y + ε, C_z + ε²)`, Edelsbrunner & Mücke 1990).
//! - Normals, UVs, and vertex colors (when either operand has colors) are interpolated across
//!   cuts; subtracted faces flip winding and normals. Deterministic bits on every platform.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

use crate::exact::{BigRat, cross3_rat, dot3_rat, orient2d_rat, orient3d_sign, sub3_rat};
use crate::{CpuMesh, GenError, check_vertices, mesh_stats, weld_key};

/// The most triangles one operand may have.
pub const MAX_CSG_TRIANGLES: usize = 12_000;

/// Maximum arrangement segments per single input triangle before refusing bounded exhaustion.
const MAX_SEGMENTS_PER_TRI: usize = 8_192;

/// Maximum total sub-triangles across both arranged solids before refusing bounded exhaustion.
const MAX_ARRANGEMENT_TRIS: usize = crate::MAX_VERTICES / 3;

/// Keeps the volume of `a` and of `b`: the solid whose inside is either's. Both must be closed,
/// outward-facing meshes ([`crate::mesh_stats`] `watertight` with a positive volume).
///
/// ```
/// use regia_gen::{ExtrudeOptions, Profile, extrude, mesh_stats, translate, union};
///
/// let square = |side: f32| Profile::new(vec![[0.0, 0.0], [side, 0.0], [side, side], [0.0, side]]);
/// let opts = |depth: f32| ExtrudeOptions { depth, bevel: None };
/// let a = extrude(&square(2.0), &opts(2.0))?;
/// let b = translate(&extrude(&square(2.0), &opts(2.0))?, [1.0, 1.0, 1.0]);
/// let both = union(&a, &b)?;
/// let stats = mesh_stats(&both);
/// assert!(stats.watertight);
/// assert!((stats.volume - 15.0).abs() < 1.0e-4); // 8 + 8 - 1
/// # Ok::<(), regia_gen::GenError>(())
/// ```
///
/// # Errors
///
/// [`GenError::InvalidInput`] when an operand is not a closed, outward-facing mesh, is empty, or
/// has a non-finite position; [`GenError::TooLarge`] past [`MAX_CSG_TRIANGLES`] per operand,
/// internal arrangement budgets, or [`crate::MAX_VERTICES`] in the result.
pub fn union(a: &CpuMesh, b: &CpuMesh) -> Result<CpuMesh, GenError> {
    boolean(a, b, Op::Union)
}

/// The part of `a` that is not inside `b`: the cut of `b` stays as a surface facing into the hole.
/// Both must be closed, outward-facing meshes; see [`union`] for the errors.
///
/// ```
/// use regia_gen::{ExtrudeOptions, Profile, difference, extrude, mesh_stats, translate};
///
/// let square = |side: f32| Profile::new(vec![[0.0, 0.0], [side, 0.0], [side, side], [0.0, side]]);
/// let opts = |depth: f32| ExtrudeOptions { depth, bevel: None };
/// let a = extrude(&square(2.0), &opts(2.0))?;
/// let b = translate(&extrude(&square(2.0), &opts(2.0))?, [1.0, 1.0, 1.0]);
/// let notched = difference(&a, &b)?;
/// let stats = mesh_stats(&notched);
/// assert!(stats.watertight);
/// assert!((stats.volume - 7.0).abs() < 1.0e-4); // 8 - 1
/// # Ok::<(), regia_gen::GenError>(())
/// ```
///
/// # Errors
///
/// As [`union`].
pub fn difference(a: &CpuMesh, b: &CpuMesh) -> Result<CpuMesh, GenError> {
    boolean(a, b, Op::Difference)
}

/// The part of `a` that is also inside `b` (any two closed solids; [`crate::intersect_convex`] stays
/// the cheaper route when `b` is convex). See [`union`] for the errors.
///
/// # Errors
///
/// As [`union`].
pub fn intersection(a: &CpuMesh, b: &CpuMesh) -> Result<CpuMesh, GenError> {
    boolean(a, b, Op::Intersection)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Op {
    Union,
    Difference,
    Intersection,
}

type V3 = [f64; 3];
type ExactPt3 = [BigRat; 3];
type ExactPt2 = [BigRat; 2];

fn sub3(a: V3, b: V3) -> V3 {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

fn dot3(a: V3, b: V3) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn cross3(a: V3, b: V3) -> V3 {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

/// Canonical exact vertex table: every distinct exact rational 3D point has one unique global ID.
struct VertStore {
    pts: Vec<ExactPt3>,
    f64s: Vec<V3>,
    f32s: Vec<[f32; 3]>,
    map: BTreeMap<ExactPt3, usize>,
}

impl VertStore {
    fn new() -> Self {
        Self {
            pts: Vec::new(),
            f64s: Vec::new(),
            f32s: Vec::new(),
            map: BTreeMap::new(),
        }
    }

    fn intern_f32(&mut self, p: [f32; 3]) -> usize {
        let exact = [
            BigRat::from_f32(p[0]),
            BigRat::from_f32(p[1]),
            BigRat::from_f32(p[2]),
        ];
        if let Some(&id) = self.map.get(&exact) {
            return id;
        }
        let id = self.pts.len();
        let p_clean = p.map(|c| c + 0.0);
        self.pts.push(exact.clone());
        self.f64s.push(p_clean.map(f64::from));
        self.f32s.push(p_clean);
        self.map.insert(exact, id);
        id
    }

    fn intern_exact(&mut self, exact: ExactPt3) -> usize {
        if let Some(&id) = self.map.get(&exact) {
            return id;
        }
        let id = self.pts.len();
        let pf64 = [exact[0].to_f64(), exact[1].to_f64(), exact[2].to_f64()];
        let pf32 = [
            exact[0].to_f32() + 0.0,
            exact[1].to_f32() + 0.0,
            exact[2].to_f32() + 0.0,
        ];
        self.pts.push(exact.clone());
        self.f64s.push(pf64);
        self.f32s.push(pf32);
        self.map.insert(exact, id);
        id
    }
}

/// Exact rational supporting plane `n · p = d` of an input triangle.
#[derive(Clone)]
struct ExactPlane {
    n: ExactPt3,
    d: BigRat,
    /// Coordinate axis dropped when projecting onto 2D (`0` -> YZ, `1` -> ZX, `2` -> XY).
    drop_axis: usize,
    /// Sign of `n[drop_axis]` (`+1` means the triangle projects CCW in `(u, v)`, `-1` means CW).
    canon_sign: i8,
}

impl ExactPlane {
    fn from_tri(a: &ExactPt3, b: &ExactPt3, c: &ExactPt3) -> Option<Self> {
        let ab = sub3_rat(b, a);
        let ac = sub3_rat(c, a);
        let n = cross3_rat(&ab, &ac);
        let ax = n[0].abs();
        let ay = n[1].abs();
        let az = n[2].abs();
        let drop_axis = if az >= ay && az >= ax {
            2
        } else if ay >= ax {
            1
        } else {
            0
        };
        let canon_sign = n[drop_axis].signum();
        if canon_sign == 0 {
            return None;
        }
        let d = dot3_rat(&n, a);
        Some(Self {
            n,
            d,
            drop_axis,
            canon_sign,
        })
    }

    fn uv_axes(&self) -> (usize, usize) {
        match self.drop_axis {
            0 => (1, 2), // (y, z): e_y x e_z = +e_x
            1 => (2, 0), // (z, x): e_z x e_x = +e_y
            _ => (0, 1), // (x, y): e_x x e_y = +e_z
        }
    }

    fn project(&self, p: &ExactPt3) -> ExactPt2 {
        let (u, v) = self.uv_axes();
        [p[u].clone(), p[v].clone()]
    }

    fn project_f64(&self, p: V3) -> [f64; 2] {
        let (u, v) = self.uv_axes();
        [p[u], p[v]]
    }

    /// Lifts a 2D point `(u, v)` back onto this plane in exact 3D rational coordinates.
    fn lift(&self, uv: &ExactPt2) -> ExactPt3 {
        let (ua, va) = self.uv_axes();
        let k = self.drop_axis;
        let rhs = &(&self.d - &(&self.n[ua] * &uv[0])) - &(&self.n[va] * &uv[1]);
        let wk = &rhs / &self.n[k];
        let mut out = [BigRat::zero(), BigRat::zero(), BigRat::zero()];
        out[ua] = uv[0].clone();
        out[va] = uv[1].clone();
        out[k] = wk;
        out
    }

    fn signed_dist(&self, p: &ExactPt3) -> BigRat {
        &dot3_rat(&self.n, p) - &self.d
    }
}

#[derive(Clone, Copy)]
struct CornerAttr {
    p: V3,
    n: V3,
    uv: [f64; 2],
    color: [f64; 4],
}

#[derive(Clone, Copy)]
struct Aabb {
    lo: V3,
    hi: V3,
}

impl Aabb {
    fn from_pts(a: V3, b: V3, c: V3) -> Self {
        Self {
            lo: std::array::from_fn(|k| a[k].min(b[k]).min(c[k])),
            hi: std::array::from_fn(|k| a[k].max(b[k]).max(c[k])),
        }
    }

    fn union(self, other: Self) -> Self {
        Self {
            lo: std::array::from_fn(|k| self.lo[k].min(other.lo[k])),
            hi: std::array::from_fn(|k| self.hi[k].max(other.hi[k])),
        }
    }

    fn overlaps(self, other: Self) -> bool {
        self.lo[0] <= other.hi[0]
            && self.hi[0] >= other.lo[0]
            && self.lo[1] <= other.hi[1]
            && self.hi[1] >= other.lo[1]
            && self.lo[2] <= other.hi[2]
            && self.hi[2] >= other.lo[2]
    }

    fn center(self) -> V3 {
        std::array::from_fn(|k| 0.5 * (self.lo[k] + self.hi[k]))
    }
}

struct InputTri {
    v: [usize; 3],
    attrs: [CornerAttr; 3],
    aabb: Aabb,
    plane: Option<ExactPlane>,
}

/// Deterministic binary AABB BVH for broad-phase triangle overlap and ray-casting queries.
struct BvhNode {
    aabb: Aabb,
    left: usize,
    right: usize,
    /// Non-empty for leaves (`left == usize::MAX`).
    tris: Vec<usize>,
}

struct Bvh {
    nodes: Vec<BvhNode>,
}

impl Bvh {
    fn build(tris: &[InputTri]) -> Self {
        let mut nodes = Vec::new();
        if tris.is_empty() {
            return Self { nodes };
        }
        let mut indices: Vec<usize> = (0..tris.len()).collect();
        build_bvh_rec(tris, &mut indices, &mut nodes);
        Self { nodes }
    }

    fn query_aabb(&self, query: Aabb, out: &mut Vec<usize>) {
        if self.nodes.is_empty() {
            return;
        }
        let mut stack = vec![0usize];
        while let Some(ni) = stack.pop() {
            let node = &self.nodes[ni];
            if !node.aabb.overlaps(query) {
                continue;
            }
            if node.left == usize::MAX {
                out.extend_from_slice(&node.tris);
            } else {
                stack.push(node.right);
                stack.push(node.left);
            }
        }
    }

    /// Queries all triangles whose YZ AABB contains `(cy, cz)` (with `pad`) and `hi[0] >= cx - pad`.
    fn query_pos_x_ray(&self, c: V3, pad: f64, out: &mut Vec<usize>) {
        if self.nodes.is_empty() {
            return;
        }
        let mut stack = vec![0usize];
        while let Some(ni) = stack.pop() {
            let node = &self.nodes[ni];
            let b = node.aabb;
            if b.hi[0] < c[0] - pad
                || b.hi[1] < c[1] - pad
                || b.lo[1] > c[1] + pad
                || b.hi[2] < c[2] - pad
                || b.lo[2] > c[2] + pad
            {
                continue;
            }
            if node.left == usize::MAX {
                out.extend_from_slice(&node.tris);
            } else {
                stack.push(node.right);
                stack.push(node.left);
            }
        }
    }
}

fn build_bvh_rec(tris: &[InputTri], indices: &mut [usize], nodes: &mut Vec<BvhNode>) -> usize {
    let mut aabb = tris[indices[0]].aabb;
    for &ti in &indices[1..] {
        aabb = aabb.union(tris[ti].aabb);
    }
    let idx = nodes.len();
    if indices.len() <= 8 {
        nodes.push(BvhNode {
            aabb,
            left: usize::MAX,
            right: usize::MAX,
            tris: indices.to_vec(),
        });
        return idx;
    }
    let ext = [
        aabb.hi[0] - aabb.lo[0],
        aabb.hi[1] - aabb.lo[1],
        aabb.hi[2] - aabb.lo[2],
    ];
    let axis = if ext[2] >= ext[1] && ext[2] >= ext[0] {
        2
    } else if ext[1] >= ext[0] {
        1
    } else {
        0
    };
    indices.sort_by(|&a, &b| {
        tris[a].aabb.center()[axis]
            .total_cmp(&tris[b].aabb.center()[axis])
            .then_with(|| a.cmp(&b))
    });
    let mid = indices.len() / 2;
    nodes.push(BvhNode {
        aabb,
        left: usize::MAX,
        right: usize::MAX,
        tris: Vec::new(),
    });
    let (left_slice, right_slice) = indices.split_at_mut(mid);
    let left = build_bvh_rec(tris, left_slice, nodes);
    let right = build_bvh_rec(tris, right_slice, nodes);
    nodes[idx].left = left;
    nodes[idx].right = right;
    idx
}

#[derive(Default)]
struct TriCuts {
    points: BTreeSet<usize>,
    segments: BTreeSet<(usize, usize)>,
}

impl TriCuts {
    fn add_point(&mut self, v: usize) {
        self.points.insert(v);
    }

    fn add_segment(&mut self, a: usize, b: usize) {
        if a == b {
            self.points.insert(a);
        } else {
            self.segments.insert((a.min(b), a.max(b)));
        }
    }

    fn is_empty(&self) -> bool {
        self.points.is_empty() && self.segments.is_empty()
    }
}

#[derive(Clone, Copy)]
struct SubTri {
    v: [usize; 3],
    parent: usize,
}

fn load_triangles(mesh: &CpuMesh, verts: &mut VertStore) -> Vec<InputTri> {
    let has_colors = mesh.colors.len() == mesh.positions.len();
    let mut out = Vec::with_capacity(mesh.indices.len() / 3);
    for t in mesh.indices.as_chunks::<3>().0 {
        let ids = t.map(|i| verts.intern_f32(mesh.positions[i as usize]));
        if ids[0] == ids[1] || ids[1] == ids[2] || ids[0] == ids[2] {
            continue;
        }
        let attrs = t.map(|i| {
            let i = i as usize;
            CornerAttr {
                p: mesh.positions[i].map(f64::from),
                n: mesh.normals.get(i).copied().unwrap_or([0.0; 3]).map(f64::from),
                uv: mesh.uvs.get(i).copied().unwrap_or([0.0; 2]).map(f64::from),
                color: if has_colors {
                    mesh.colors[i].map(f64::from)
                } else {
                    [1.0; 4]
                },
            }
        });
        let aabb = Aabb::from_pts(verts.f64s[ids[0]], verts.f64s[ids[1]], verts.f64s[ids[2]]);
        out.push(InputTri {
            v: ids,
            attrs,
            aabb,
            plane: None,
        });
    }
    out
}

fn ensure_plane<'a>(tri: &'a mut InputTri, verts: &VertStore) -> Option<&'a ExactPlane> {
    if tri.plane.is_none() {
        tri.plane = ExactPlane::from_tri(&verts.pts[tri.v[0]], &verts.pts[tri.v[1]], &verts.pts[tri.v[2]]);
    }
    tri.plane.as_ref()
}

fn check_operand(name: &str, mesh: &CpuMesh) -> Result<(), GenError> {
    if !mesh.indices.len().is_multiple_of(3) {
        return Err(GenError::InvalidInput(format!(
            "{name} has an incomplete triangle"
        )));
    }
    if mesh.positions.iter().flatten().any(|c| !c.is_finite()) {
        return Err(GenError::InvalidInput(format!(
            "{name} has a non-finite position"
        )));
    }
    if mesh.indices.iter().any(|&i| i as usize >= mesh.positions.len()) {
        return Err(GenError::InvalidInput(format!(
            "{name} has an index out of range"
        )));
    }
    let triangles = mesh.indices.len() / 3;
    if triangles > MAX_CSG_TRIANGLES {
        return Err(GenError::TooLarge {
            what: "boolean operand triangles",
            value: triangles,
            limit: MAX_CSG_TRIANGLES,
        });
    }
    let stats = mesh_stats(mesh);
    if !stats.watertight || stats.volume <= 0.0 {
        return Err(GenError::InvalidInput(format!(
            "{name} must be a closed mesh facing outward (watertight: {}, volume {})",
            stats.watertight, stats.volume
        )));
    }
    Ok(())
}

fn boolean(a: &CpuMesh, b: &CpuMesh, op: Op) -> Result<CpuMesh, GenError> {
    let _span = tracing::trace_span!("regia_gen::csg").entered();
    check_operand("the first operand", a)?;
    check_operand("the second operand", b)?;

    let keep_colors = (!a.colors.is_empty() && a.colors.len() == a.positions.len())
        || (!b.colors.is_empty() && b.colors.len() == b.positions.len());

    let mut verts = VertStore::new();
    let mut tris_a = load_triangles(a, &mut verts);
    let mut tris_b = load_triangles(b, &mut verts);

    let bvh_a = Bvh::build(&tris_a);
    let bvh_b = Bvh::build(&tris_b);

    let mut cuts_a: Vec<TriCuts> = (0..tris_a.len()).map(|_| TriCuts::default()).collect();
    let mut cuts_b: Vec<TriCuts> = (0..tris_b.len()).map(|_| TriCuts::default()).collect();

    // Step 1: Broad-phase AABB overlap + exact triangle-triangle intersections.
    let mut candidates = Vec::new();
    for ia in 0..tris_a.len() {
        candidates.clear();
        bvh_b.query_aabb(tris_a[ia].aabb, &mut candidates);
        for &ib in &candidates {
            intersect_tri_pair(
                &mut tris_a[ia],
                &mut tris_b[ib],
                &mut cuts_a[ia],
                &mut cuts_b[ib],
                &mut verts,
            );
        }
    }

    // Step 2: Subdivide each intersected triangle by its exact 2D PSLG arrangement.
    let mut sub_a: Vec<SubTri> = Vec::with_capacity(tris_a.len());
    for ia in 0..tris_a.len() {
        if cuts_a[ia].is_empty() {
            sub_a.push(SubTri {
                v: tris_a[ia].v,
                parent: ia,
            });
        } else {
            let plane = ensure_plane(&mut tris_a[ia], &verts).cloned();
            if let Some(plane) = plane {
                subdivide_triangle(tris_a[ia].v, ia, &plane, &cuts_a[ia], &mut verts, &mut sub_a)?;
            }
        }
        if sub_a.len() > MAX_ARRANGEMENT_TRIS {
            return Err(GenError::TooLarge {
                what: "boolean arrangement triangles",
                value: sub_a.len(),
                limit: MAX_ARRANGEMENT_TRIS,
            });
        }
    }

    let mut sub_b: Vec<SubTri> = Vec::with_capacity(tris_b.len());
    for ib in 0..tris_b.len() {
        if cuts_b[ib].is_empty() {
            sub_b.push(SubTri {
                v: tris_b[ib].v,
                parent: ib,
            });
        } else {
            let plane = ensure_plane(&mut tris_b[ib], &verts).cloned();
            if let Some(plane) = plane {
                subdivide_triangle(tris_b[ib].v, ib, &plane, &cuts_b[ib], &mut verts, &mut sub_b)?;
            }
        }
        if sub_a.len() + sub_b.len() > MAX_ARRANGEMENT_TRIS {
            return Err(GenError::TooLarge {
                what: "boolean arrangement triangles",
                value: sub_a.len() + sub_b.len(),
                limit: MAX_ARRANGEMENT_TRIS,
            });
        }
    }

    // Step 3: Exact classification (coplanar lookup + connected-patch SoS ray casting).
    let class_a = classify_sub_triangles(&sub_a, &sub_b, &tris_b, &bvh_b, &verts);
    let class_b = classify_sub_triangles(&sub_b, &sub_a, &tris_a, &bvh_a, &verts);

    // Step 4: Boolean selection.
    let mut out_tris: Vec<([usize; 3], bool, usize, bool)> = Vec::new();
    // tuple: (vert_ids, is_from_b, parent_tri_idx, flip_winding)
    for (st, &cls) in sub_a.iter().zip(&class_a) {
        let keep = match op {
            Op::Union => matches!(cls, Side::Outside | Side::CoplanarSame),
            Op::Difference => matches!(cls, Side::Outside | Side::CoplanarOpposite),
            Op::Intersection => matches!(cls, Side::Inside | Side::CoplanarSame),
        };
        if keep {
            out_tris.push((st.v, false, st.parent, false));
        }
    }
    for (st, &cls) in sub_b.iter().zip(&class_b) {
        let (keep, flip) = match op {
            Op::Union => (matches!(cls, Side::Outside), false),
            Op::Difference => (matches!(cls, Side::Inside), true),
            Op::Intersection => (matches!(cls, Side::Inside), false),
        };
        if keep {
            out_tris.push((st.v, true, st.parent, flip));
        }
    }

    // Step 5: Emit CpuMesh with exact f32 vertex rounding, sub-ULP collapse cleanup, and
    // watertightness check.
    let mesh = build_output_mesh(&out_tris, &tris_a, &tris_b, &verts, keep_colors)?;

    if !mesh.indices.is_empty() {
        let stats = mesh_stats(&mesh);
        if !stats.watertight {
            return Err(GenError::InvalidInput(format!(
                "the result is not closed ({} open and {} shared-by-more-than-two edges)",
                stats.boundary_edges, stats.non_manifold_edges
            )));
        }
    }
    Ok(mesh)
}

// ---------------------------------------------------------------------------------------------
// Exact triangle-triangle intersection
// ---------------------------------------------------------------------------------------------

fn intersect_tri_pair(
    ta: &mut InputTri,
    tb: &mut InputTri,
    cuts_a: &mut TriCuts,
    cuts_b: &mut TriCuts,
    verts: &mut VertStore,
) {
    let pa = ta.v.map(|i| verts.f64s[i]);
    let pb = tb.v.map(|i| verts.f64s[i]);

    let sa = [
        orient3d_sign(pb[0], pb[1], pb[2], pa[0]),
        orient3d_sign(pb[0], pb[1], pb[2], pa[1]),
        orient3d_sign(pb[0], pb[1], pb[2], pa[2]),
    ];
    if (sa[0] > 0 && sa[1] > 0 && sa[2] > 0) || (sa[0] < 0 && sa[1] < 0 && sa[2] < 0) {
        return;
    }
    let sb = [
        orient3d_sign(pa[0], pa[1], pa[2], pb[0]),
        orient3d_sign(pa[0], pa[1], pa[2], pb[1]),
        orient3d_sign(pa[0], pa[1], pa[2], pb[2]),
    ];
    if (sb[0] > 0 && sb[1] > 0 && sb[2] > 0) || (sb[0] < 0 && sb[1] < 0 && sb[2] < 0) {
        return;
    }

    let Some(plane_a) = ensure_plane(ta, verts).cloned() else {
        return;
    };
    let Some(plane_b) = ensure_plane(tb, verts).cloned() else {
        return;
    };

    if sa == [0, 0, 0] {
        intersect_coplanar(ta.v, tb.v, &plane_a, cuts_a, cuts_b, verts);
        return;
    }

    // Transverse intersection: find `ta ∩ plane_b` and `tb ∩ plane_a`, then intersect the two
    // intervals along the exact intersection line `dir = n_a × n_b`.
    let seg_a = tri_plane_intersection(ta.v, sa, &plane_b, verts);
    let seg_b = tri_plane_intersection(tb.v, sb, &plane_a, verts);
    let (Some((a0, a1)), Some((b0, b1))) = (seg_a, seg_b) else {
        return;
    };

    let dir = cross3_rat(&plane_a.n, &plane_b.n);
    let ax = {
        let d0 = dir[0].abs();
        let d1 = dir[1].abs();
        let d2 = dir[2].abs();
        if d2 >= d1 && d2 >= d0 {
            2
        } else if d1 >= d0 {
            1
        } else {
            0
        }
    };
    if dir[ax].is_zero() {
        // Numerically impossible when sa != [0,0,0], guarded cleanly.
        return;
    }

    let (alo, ahi) = if a0[ax] <= a1[ax] { (a0, a1) } else { (a1, a0) };
    let (blo, bhi) = if b0[ax] <= b1[ax] { (b0, b1) } else { (b1, b0) };

    let u = if alo[ax] >= blo[ax] { alo } else { blo };
    let v = if ahi[ax] <= bhi[ax] { ahi } else { bhi };

    match u[ax].cmp(&v[ax]) {
        Ordering::Greater => {}
        Ordering::Equal => {
            let id = verts.intern_exact(u);
            cuts_a.add_point(id);
            cuts_b.add_point(id);
        }
        Ordering::Less => {
            let id_u = verts.intern_exact(u);
            let id_v = verts.intern_exact(v);
            cuts_a.add_segment(id_u, id_v);
            cuts_b.add_segment(id_u, id_v);
        }
    }
}

/// Computes the exact intersection of triangle `tri` (with vertex signs `s` against `plane`)
/// with `plane`, returning `(p0, p1)` (equal if a single point).
fn tri_plane_intersection(
    tri: [usize; 3],
    s: [i8; 3],
    plane: &ExactPlane,
    verts: &VertStore,
) -> Option<(ExactPt3, ExactPt3)> {
    let mut hits: Vec<ExactPt3> = Vec::with_capacity(2);
    for i in 0..3 {
        if s[i] == 0 {
            let p = verts.pts[tri[i]].clone();
            if !hits.contains(&p) {
                hits.push(p);
            }
        }
    }
    for i in 0..3 {
        let j = (i + 1) % 3;
        if (s[i] > 0 && s[j] < 0) || (s[i] < 0 && s[j] > 0) {
            let pi = &verts.pts[tri[i]];
            let pj = &verts.pts[tri[j]];
            let di = plane.signed_dist(pi);
            let dj = plane.signed_dist(pj);
            let t = &di / &(&di - &dj);
            let x = [
                &pi[0] + &(&t * &(&pj[0] - &pi[0])),
                &pi[1] + &(&t * &(&pj[1] - &pi[1])),
                &pi[2] + &(&t * &(&pj[2] - &pi[2])),
            ];
            if !hits.contains(&x) {
                hits.push(x);
            }
        }
    }
    match hits.len() {
        0 => None,
        1 => Some((hits[0].clone(), hits[0].clone())),
        _ => Some((hits[0].clone(), hits[1].clone())),
    }
}

/// Exact 2D clipping of two coplanar triangles against each other on their shared canonical plane.
fn intersect_coplanar(
    va: [usize; 3],
    vb: [usize; 3],
    plane: &ExactPlane,
    cuts_a: &mut TriCuts,
    cuts_b: &mut TriCuts,
    verts: &mut VertStore,
) {
    let mut pa2 = [
        plane.project(&verts.pts[va[0]]),
        plane.project(&verts.pts[va[1]]),
        plane.project(&verts.pts[va[2]]),
    ];
    if orient2d_rat(&pa2[0], &pa2[1], &pa2[2]) < 0 {
        pa2.swap(1, 2);
    }
    let mut pb2 = [
        plane.project(&verts.pts[vb[0]]),
        plane.project(&verts.pts[vb[1]]),
        plane.project(&verts.pts[vb[2]]),
    ];
    if orient2d_rat(&pb2[0], &pb2[1], &pb2[2]) < 0 {
        pb2.swap(1, 2);
    }

    // Clip every edge of `vb` against triangle `pa2`, recording on BOTH `cuts_a` and `cuts_b`.
    for i in 0..3 {
        let j = (i + 1) % 3;
        let p = plane.project(&verts.pts[vb[i]]);
        let q = plane.project(&verts.pts[vb[j]]);
        if let Some((u, v)) = clip_seg_to_ccw_tri(&p, &q, &pa2) {
            if u == v {
                let id = verts.intern_exact(plane.lift(&u));
                cuts_a.add_point(id);
                cuts_b.add_point(id);
            } else {
                let id_u = verts.intern_exact(plane.lift(&u));
                let id_v = verts.intern_exact(plane.lift(&v));
                cuts_a.add_segment(id_u, id_v);
                cuts_b.add_segment(id_u, id_v);
            }
        }
    }
    // Clip every edge of `va` against triangle `pb2`, recording on BOTH `cuts_b` and `cuts_a`.
    for i in 0..3 {
        let j = (i + 1) % 3;
        let p = plane.project(&verts.pts[va[i]]);
        let q = plane.project(&verts.pts[va[j]]);
        if let Some((u, v)) = clip_seg_to_ccw_tri(&p, &q, &pb2) {
            if u == v {
                let id = verts.intern_exact(plane.lift(&u));
                cuts_b.add_point(id);
                cuts_a.add_point(id);
            } else {
                let id_u = verts.intern_exact(plane.lift(&u));
                let id_v = verts.intern_exact(plane.lift(&v));
                cuts_b.add_segment(id_u, id_v);
                cuts_a.add_segment(id_u, id_v);
            }
        }
    }
}

/// Exact Cyrus-Beck clipping of 2D segment `[p, q]` against CCW triangle `tri`.
fn clip_seg_to_ccw_tri(p: &ExactPt2, q: &ExactPt2, tri: &[ExactPt2; 3]) -> Option<(ExactPt2, ExactPt2)> {
    let mut t_lo = BigRat::zero();
    let mut t_hi = BigRat::one();
    for i in 0..3 {
        let a = &tri[i];
        let b = &tri[(i + 1) % 3];
        let f0 = cross2_rat(a, b, p);
        let f1 = cross2_rat(a, b, q);
        let s0 = f0.signum();
        let s1 = f1.signum();
        if s0 < 0 && s1 < 0 {
            return None;
        }
        if s0 < 0 && s1 >= 0 {
            let t = &(-&f0) / &(&f1 - &f0);
            if t > t_lo {
                t_lo = t;
            }
        } else if s0 >= 0 && s1 < 0 {
            let t = &f0 / &(&f0 - &f1);
            if t < t_hi {
                t_hi = t;
            }
        }
        if t_lo > t_hi {
            return None;
        }
    }
    let lerp2 =
        |t: &BigRat| -> ExactPt2 { [&p[0] + &(t * &(&q[0] - &p[0])), &p[1] + &(t * &(&q[1] - &p[1]))] };
    Some((lerp2(&t_lo), lerp2(&t_hi)))
}

fn cross2_rat(a: &ExactPt2, b: &ExactPt2, c: &ExactPt2) -> BigRat {
    let abx = &b[0] - &a[0];
    let aby = &b[1] - &a[1];
    let acx = &c[0] - &a[0];
    let acy = &c[1] - &a[1];
    &(&abx * &acy) - &(&aby * &acx)
}

// ---------------------------------------------------------------------------------------------
// Per-triangle exact 2D PSLG arrangement, DCEL face extraction, and canonical triangulation
// ---------------------------------------------------------------------------------------------

fn subdivide_triangle(
    tri_v: [usize; 3],
    parent: usize,
    plane: &ExactPlane,
    cuts: &TriCuts,
    verts: &mut VertStore,
    out: &mut Vec<SubTri>,
) -> Result<(), GenError> {
    // 1. Collect unique initial segments (triangle boundary + intersection segments) and vertices.
    let mut seg_set: BTreeSet<(usize, usize)> = BTreeSet::new();
    for i in 0..3 {
        let a = tri_v[i];
        let b = tri_v[(i + 1) % 3];
        seg_set.insert((a.min(b), a.max(b)));
    }
    for &(a, b) in &cuts.segments {
        if a != b {
            seg_set.insert((a.min(b), a.max(b)));
        }
    }
    if seg_set.len() > MAX_SEGMENTS_PER_TRI {
        return Err(GenError::TooLarge {
            what: "triangle arrangement segments",
            value: seg_set.len(),
            limit: MAX_SEGMENTS_PER_TRI,
        });
    }
    let segs: Vec<(usize, usize)> = seg_set.into_iter().collect();

    let mut vert_set: BTreeSet<usize> = BTreeSet::new();
    vert_set.extend(tri_v);
    vert_set.extend(cuts.points.iter().copied());
    for &(a, b) in &segs {
        vert_set.insert(a);
        vert_set.insert(b);
    }

    // Cache 2D rational and f64 projections for all vertices currently in this triangle.
    let mut proj2: BTreeMap<usize, ExactPt2> = BTreeMap::new();
    let mut proj2_f64: BTreeMap<usize, [f64; 2]> = BTreeMap::new();
    for &vid in &vert_set {
        proj2.insert(vid, plane.project(&verts.pts[vid]));
        proj2_f64.insert(vid, plane.project_f64(verts.f64s[vid]));
    }

    let mut splits: Vec<Vec<usize>> = vec![Vec::new(); segs.len()];

    // Precompute f64 2D AABBs for fast pairwise rejection.
    let seg_boxes: Vec<([f64; 2], [f64; 2])> = segs
        .iter()
        .map(|&(a, b)| {
            let pa = proj2_f64[&a];
            let pb = proj2_f64[&b];
            (
                [pa[0].min(pb[0]), pa[1].min(pb[1])],
                [pa[0].max(pb[0]), pa[1].max(pb[1])],
            )
        })
        .collect();

    // 2. Pairwise exact 2D segment-segment intersections (resolves all TPIs!).
    for i in 0..segs.len() {
        let (a, b) = segs[i];
        let (lo_i, hi_i) = seg_boxes[i];
        for j in (i + 1)..segs.len() {
            let (c, d) = segs[j];
            let (lo_j, hi_j) = seg_boxes[j];
            // Generous f64 AABB pad so exact crossings are never rejected.
            let pad = 1e-6 * (hi_i[0] - lo_i[0]).abs().max((hi_i[1] - lo_i[1]).abs()).max(1.0);
            if lo_i[0] > hi_j[0] + pad
                || hi_i[0] < lo_j[0] - pad
                || lo_i[1] > hi_j[1] + pad
                || hi_i[1] < lo_j[1] - pad
            {
                continue;
            }
            let pa = &proj2[&a];
            let pb = &proj2[&b];
            let pc = &proj2[&c];
            let pd = &proj2[&d];

            let o1 = orient2d_rat(pa, pb, pc);
            let o2 = orient2d_rat(pa, pb, pd);
            let o3 = orient2d_rat(pc, pd, pa);
            let o4 = orient2d_rat(pc, pd, pb);

            if (o1 > 0 && o2 > 0) || (o1 < 0 && o2 < 0) || (o3 > 0 && o4 > 0) || (o3 < 0 && o4 < 0) {
                continue;
            }
            if o1 == 0 && o2 == 0 {
                // Collinear: interior endpoints are added by vertex-on-segment pass below.
                continue;
            }
            // Proper or T-intersection between non-collinear segments.
            if a == c || a == d || b == c || b == d {
                continue;
            }
            if o1 == 0 {
                splits[i].push(c);
                continue;
            }
            if o2 == 0 {
                splits[i].push(d);
                continue;
            }
            if o3 == 0 {
                splits[j].push(a);
                continue;
            }
            if o4 == 0 {
                splits[j].push(b);
                continue;
            }
            // Strictly proper crossing: compute exact 2D intersection, lift to 3D, intern globally.
            let d1 = [&pb[0] - &pa[0], &pb[1] - &pa[1]];
            let d2 = [&pd[0] - &pc[0], &pd[1] - &pc[1]];
            let denom = &(&d1[0] * &d2[1]) - &(&d1[1] * &d2[0]);
            if denom.is_zero() {
                continue;
            }
            let ca = [&pc[0] - &pa[0], &pc[1] - &pa[1]];
            let t = &(&(&ca[0] * &d2[1]) - &(&ca[1] * &d2[0])) / &denom;
            let w2 = [&pa[0] + &(&t * &d1[0]), &pa[1] + &(&t * &d1[1])];
            let w3 = plane.lift(&w2);
            let wid = verts.intern_exact(w3);
            proj2.entry(wid).or_insert(w2);
            proj2_f64
                .entry(wid)
                .or_insert_with(|| plane.project_f64(verts.f64s[wid]));
            vert_set.insert(wid);
            splits[i].push(wid);
            splits[j].push(wid);
        }
    }

    // 3. Vertex-on-segment splitting (catches collinear overlaps and boundary contact points).
    let all_verts: Vec<usize> = vert_set.iter().copied().collect();
    for (i, &(a, b)) in segs.iter().enumerate() {
        let (lo_i, hi_i) = seg_boxes[i];
        let pad = 1e-6 * (hi_i[0] - lo_i[0]).abs().max((hi_i[1] - lo_i[1]).abs()).max(1.0);
        let pa = &proj2[&a];
        let pb = &proj2[&b];
        for &vid in &all_verts {
            if vid == a || vid == b {
                continue;
            }
            let pv64 = proj2_f64[&vid];
            if pv64[0] < lo_i[0] - pad
                || pv64[0] > hi_i[0] + pad
                || pv64[1] < lo_i[1] - pad
                || pv64[1] > hi_i[1] + pad
            {
                continue;
            }
            let pv = &proj2[&vid];
            if orient2d_rat(pa, pb, pv) == 0 && point_strictly_between_2d(pa, pb, pv) {
                splits[i].push(vid);
            }
        }
    }

    // 4. Split segments into non-overlapping elementary undirected edges.
    let mut elem_edges: BTreeSet<(usize, usize)> = BTreeSet::new();
    for (i, &(a, b)) in segs.iter().enumerate() {
        let mut chain = std::mem::take(&mut splits[i]);
        chain.push(a);
        chain.push(b);
        let pa = &proj2[&a];
        let pb = &proj2[&b];
        let sort_axis = if (&pb[0] - &pa[0]).abs() >= (&pb[1] - &pa[1]).abs() {
            0
        } else {
            1
        };
        let asc = pb[sort_axis] >= pa[sort_axis];
        chain.sort_by(|&u, &v| {
            let ord = proj2[&u][sort_axis].cmp(&proj2[&v][sort_axis]);
            let ord = if asc { ord } else { ord.reverse() };
            ord.then_with(|| u.cmp(&v))
        });
        chain.dedup();
        for pair in chain.windows(2) {
            if pair[0] != pair[1] {
                elem_edges.insert((pair[0].min(pair[1]), pair[0].max(pair[1])));
            }
        }
    }

    // 5. Extract minimal bounded faces via exact DCEL half-edge traversal.
    let mut half_edges: Vec<(usize, usize)> = Vec::with_capacity(elem_edges.len() * 2);
    let mut out_adj: BTreeMap<usize, Vec<(usize, usize)>> = BTreeMap::new();
    for (u, v) in elem_edges {
        let he_uv = half_edges.len();
        half_edges.push((u, v));
        let he_vu = half_edges.len();
        half_edges.push((v, u));
        out_adj.entry(u).or_default().push((v, he_uv));
        out_adj.entry(v).or_default().push((u, he_vu));
    }
    for (&u, list) in &mut out_adj {
        let ou = &proj2[&u];
        list.sort_by(|&(va, _), &(vb, _)| cmp_ray_ccw_rat(ou, &proj2[&va], &proj2[&vb]));
    }

    // Map each directed half-edge (u -> v) to its next half-edge around the minimal face on its left:
    // at vertex `v`, step CLOCKWISE (index - 1 mod deg) from twin (v -> u).
    let mut next_he = vec![usize::MAX; half_edges.len()];
    for (he, &(u, v)) in half_edges.iter().enumerate() {
        let twin = he ^ 1;
        let list = &out_adj[&v];
        if let Some(pos) = list.iter().position(|&(_, h)| h == twin) {
            let prev_pos = (pos + list.len() - 1) % list.len();
            next_he[he] = list[prev_pos].1;
        }
        let _ = u;
    }

    let mut visited = vec![false; half_edges.len()];
    let mut pos_cycles: Vec<(Vec<usize>, BigRat)> = Vec::new();
    let mut neg_cycles: Vec<(Vec<usize>, BigRat)> = Vec::new();

    for start in 0..half_edges.len() {
        if visited[start] {
            continue;
        }
        let mut cyc: Vec<usize> = Vec::new();
        let mut cur = start;
        while !visited[cur] {
            visited[cur] = true;
            cyc.push(half_edges[cur].0);
            cur = next_he[cur];
            if cur == usize::MAX {
                break;
            }
        }
        if cyc.len() < 3 {
            continue;
        }
        let area2 = signed_area2_rat(&cyc, &proj2);
        match area2.signum() {
            1 => pos_cycles.push((canonical_rotate(&cyc), area2)),
            -1 => neg_cycles.push((canonical_rotate(&cyc), area2)),
            _ => {}
        }
    }

    // Discard the single unbounded exterior cycle (largest |area2| among negative-area cycles,
    // which equals the original triangle's area).
    if let Some((ext_idx, _)) = neg_cycles
        .iter()
        .enumerate()
        .max_by(|(_, a), (_, b)| a.1.abs().cmp(&b.1.abs()))
    {
        neg_cycles.swap_remove(ext_idx);
    }

    // Sort outer cycles canonically so output order is completely deterministic.
    pos_cycles.sort_by(|a, b| a.0.cmp(&b.0));

    // Assign any interior hole cycle (remaining negative-area cycles) to its smallest strictly
    // larger containing outer cycle, testing the midpoint of the hole's first edge so a hole can
    // never match itself or fail on a shared touching vertex.
    let two = BigRat::from_i64(2);
    let mut holes_of: Vec<Vec<Vec<usize>>> = vec![Vec::new(); pos_cycles.len()];
    for (hole, hole_area) in neg_cycles {
        let hole_abs = hole_area.abs();
        let p0 = &proj2[&hole[0]];
        let p1 = &proj2[&hole[1]];
        let q = [&(&p0[0] + &p1[0]) / &two, &(&p0[1] + &p1[1]) / &two];
        let owner = pos_cycles
            .iter()
            .enumerate()
            .filter(|(_, (outer, outer_area))| {
                outer_area > &hole_abs && point_in_cycle_rat(outer, &q, &proj2)
            })
            .min_by(|(ia, (_, aa)), (ib, (_, ab))| aa.cmp(ab).then_with(|| ia.cmp(ib)))
            .map(|(i, _)| i);
        if let Some(o) = owner {
            holes_of[o].push(hole);
        }
    }

    // 6. Canonically triangulate every minimal face in exact 2D rational arithmetic.
    for (idx, (outer, _)) in pos_cycles.into_iter().enumerate() {
        let mut ring = outer;
        let holes = &mut holes_of[idx];
        if !holes.is_empty() {
            // Sort holes by rightmost 2D vertex descending, ties by canonical vertex sequence.
            let mut order: Vec<(usize, usize)> = holes
                .iter()
                .enumerate()
                .map(|(hi, h)| (hi, rightmost_in_cycle_rat(h, &proj2)))
                .collect();
            order.sort_by(|&(ha, ma), &(hb, mb)| {
                proj2[&mb][0]
                    .cmp(&proj2[&ma][0])
                    .then_with(|| proj2[&ma][1].cmp(&proj2[&mb][1]))
                    .then_with(|| holes[ha].cmp(&holes[hb]))
            });
            for (hi, m) in order {
                bridge_rat(&mut ring, &holes[hi], m, &proj2);
            }
        }
        let face_tris = clip_ears_rat(ring, &proj2);
        for mut t in face_tris {
            if plane.canon_sign < 0 {
                t.swap(1, 2);
            }
            out.push(SubTri { v: t, parent });
        }
    }
    Ok(())
}

fn point_strictly_between_2d(a: &ExactPt2, b: &ExactPt2, p: &ExactPt2) -> bool {
    let ax = if (&b[0] - &a[0]).abs() >= (&b[1] - &a[1]).abs() {
        0
    } else {
        1
    };
    let (lo, hi) = if a[ax] <= b[ax] {
        (&a[ax], &b[ax])
    } else {
        (&b[ax], &a[ax])
    };
    &p[ax] > lo && &p[ax] < hi
}

fn cmp_ray_ccw_rat(o: &ExactPt2, a: &ExactPt2, b: &ExactPt2) -> Ordering {
    let ha = a[1] < o[1] || (a[1] == o[1] && a[0] < o[0]);
    let hb = b[1] < o[1] || (b[1] == o[1] && b[0] < o[0]);
    match ha.cmp(&hb) {
        Ordering::Equal => match orient2d_rat(o, a, b) {
            1 => Ordering::Less,
            -1 => Ordering::Greater,
            _ => {
                let da = dist2_rat(o, a);
                let db = dist2_rat(o, b);
                da.cmp(&db)
            }
        },
        ord => ord,
    }
}

fn dist2_rat(a: &ExactPt2, b: &ExactPt2) -> BigRat {
    let dx = &b[0] - &a[0];
    let dy = &b[1] - &a[1];
    &(&dx * &dx) + &(&dy * &dy)
}

fn signed_area2_rat(cycle: &[usize], proj2: &BTreeMap<usize, ExactPt2>) -> BigRat {
    let n = cycle.len();
    let mut sum = BigRat::zero();
    for i in 0..n {
        let a = &proj2[&cycle[i]];
        let b = &proj2[&cycle[(i + 1) % n]];
        let term = &(&a[0] * &b[1]) - &(&b[0] * &a[1]);
        sum = &sum + &term;
    }
    sum
}

/// Rotates a cyclic vertex list so it starts at its lexicographically smallest rotation.
fn canonical_rotate(cycle: &[usize]) -> Vec<usize> {
    let n = cycle.len();
    if n <= 1 {
        return cycle.to_vec();
    }
    let mut best = 0usize;
    for start in 1..n {
        for off in 0..n {
            match cycle[(start + off) % n].cmp(&cycle[(best + off) % n]) {
                Ordering::Less => {
                    best = start;
                    break;
                }
                Ordering::Greater => break,
                Ordering::Equal => {}
            }
        }
    }
    let mut out = Vec::with_capacity(n);
    out.extend_from_slice(&cycle[best..]);
    out.extend_from_slice(&cycle[..best]);
    out
}

/// Exact ray-crossing point-in-cycle test in 2D rational arithmetic.
fn point_in_cycle_rat(cycle: &[usize], q: &ExactPt2, proj2: &BTreeMap<usize, ExactPt2>) -> bool {
    let mut inside = false;
    let n = cycle.len();
    for i in 0..n {
        let a = &proj2[&cycle[i]];
        let b = &proj2[&cycle[(i + 1) % n]];
        if (a[1] > q[1]) != (b[1] > q[1]) {
            let t = &(&q[1] - &a[1]) / &(&b[1] - &a[1]);
            let x = &a[0] + &(&t * &(&b[0] - &a[0]));
            if q[0] < x {
                inside = !inside;
            }
        }
    }
    inside
}

fn rightmost_in_cycle_rat(cycle: &[usize], proj2: &BTreeMap<usize, ExactPt2>) -> usize {
    let mut best = cycle[0];
    for &v in &cycle[1..] {
        let pv = &proj2[&v];
        let pb = &proj2[&best];
        if pv[0] > pb[0] || (pv[0] == pb[0] && pv[1] < pb[1]) {
            best = v;
        }
    }
    best
}

fn in_cone_rat(prev: &ExactPt2, cur: &ExactPt2, next: &ExactPt2, q: &ExactPt2) -> bool {
    if orient2d_rat(cur, next, prev) >= 0 {
        orient2d_rat(cur, q, prev) > 0 && orient2d_rat(q, cur, next) > 0
    } else {
        !(orient2d_rat(cur, q, next) >= 0 && orient2d_rat(cur, q, prev) >= 0)
    }
}

fn in_triangle_rat(p: &ExactPt2, a: &ExactPt2, b: &ExactPt2, c: &ExactPt2) -> bool {
    orient2d_rat(a, b, p) >= 0 && orient2d_rat(b, c, p) >= 0 && orient2d_rat(c, a, p) >= 0
}

fn bridge_rat(ring: &mut Vec<usize>, hole: &[usize], m: usize, proj2: &BTreeMap<usize, ExactPt2>) {
    let mp = &proj2[&m];
    let n = ring.len();
    let mut best: Option<(BigRat, usize)> = None;
    for k in 0..n {
        let a = &proj2[&ring[k]];
        let b = &proj2[&ring[(k + 1) % n]];
        if !(a[1] <= mp[1] && mp[1] <= b[1] && a[1] < b[1]) {
            continue;
        }
        let x = &a[0] + &(&(&(&mp[1] - &a[1]) * &(&b[0] - &a[0])) / &(&b[1] - &a[1]));
        if x >= mp[0] && best.as_ref().is_none_or(|(bx, _)| &x < bx) {
            best = Some((x, k));
        }
    }
    let target = match best {
        None => 0,
        Some((x, k)) => {
            let ka = k;
            let kb = (k + 1) % n;
            let a = &proj2[&ring[ka]];
            let b = &proj2[&ring[kb]];
            let ip = [x, mp[1].clone()];
            let mut pk = if a[0] > b[0] { ka } else { kb };
            if &ip == a {
                pk = ka;
            } else if &ip == b {
                pk = kb;
            } else {
                let p = &proj2[&ring[pk]];
                let (t0, t1, t2) = if orient2d_rat(mp, &ip, p) >= 0 {
                    (mp, &ip, p)
                } else {
                    (mp, p, &ip)
                };
                // Pick reflex vertex inside (M, I, P) with smallest angle to +x ray (ties: nearer).
                let mut best_r: Option<(ExactPt2, BigRat, usize)> = None;
                for r in 0..n {
                    if r == pk {
                        continue;
                    }
                    let q = &proj2[&ring[r]];
                    let prev = &proj2[&ring[(r + n - 1) % n]];
                    let next = &proj2[&ring[(r + 1) % n]];
                    if orient2d_rat(prev, q, next) > 0 || !in_triangle_rat(q, t0, t1, t2) || q == mp {
                        continue;
                    }
                    let d = [&q[0] - &mp[0], &q[1] - &mp[1]];
                    let d2 = &(&d[0] * &d[0]) + &(&d[1] * &d[1]);
                    let better = match &best_r {
                        None => true,
                        Some((bd, bd2, _)) => {
                            // Compare cos²(angle) * sign(cos) = dx*|dx| / d2 without sqrt.
                            // Larger |dy|/dx means larger angle; compare |dy|*bdx vs |bdy|*dx.
                            let lhs = &d[1].abs() * &bd[0];
                            let rhs = &bd[1].abs() * &d[0];
                            match lhs.cmp(&rhs) {
                                Ordering::Less => true,
                                Ordering::Greater => false,
                                Ordering::Equal => &d2 < bd2,
                            }
                        }
                    };
                    if better {
                        best_r = Some((d, d2, r));
                    }
                }
                if let Some((_, _, r)) = best_r {
                    pk = r;
                }
            }
            pk
        }
    };
    let index = ring[target];
    let mut pk = target;
    for (r, &v) in ring.iter().enumerate() {
        if v == index {
            let prev = &proj2[&ring[(r + n - 1) % n]];
            let next = &proj2[&ring[(r + 1) % n]];
            if in_cone_rat(prev, &proj2[&v], next, mp) {
                pk = r;
                break;
            }
        }
    }
    let start = hole.iter().position(|&v| v == m).unwrap_or(0);
    let mut insert: Vec<usize> = Vec::with_capacity(hole.len() + 2);
    insert.extend(hole[start..].iter().chain(&hole[..start]).copied());
    insert.push(m);
    insert.push(ring[pk]);
    ring.splice(pk + 1..pk + 1, insert);
}

/// Exact canonical ear-clipping triangulation of a CCW rational cycle (may include two-way slits
/// or bridge repetitions).
fn clip_ears_rat(ring: Vec<usize>, proj2: &BTreeMap<usize, ExactPt2>) -> Vec<[usize; 3]> {
    let n = ring.len();
    let mut out = Vec::with_capacity(n.saturating_sub(2));
    if n < 3 {
        return out;
    }
    let mut prev: Vec<usize> = (0..n).map(|i| (i + n - 1) % n).collect();
    let mut next: Vec<usize> = (0..n).map(|i| (i + 1) % n).collect();
    let mut live = n;
    let mut cur = 0usize;
    let mut misses = 0usize;
    while live > 3 {
        let (a, c) = (prev[cur], next[cur]);
        let (va, vb, vc) = (ring[a], ring[cur], ring[c]);
        let (pa, pb, pc) = (&proj2[&va], &proj2[&vb], &proj2[&vc]);
        let ear = misses < live
            && va != vb
            && vb != vc
            && va != vc
            && orient2d_rat(pa, pb, pc) > 0
            && is_ear_rat(&ring, &next, [a, cur, c], proj2);
        let forced = misses >= live && (misses >= 2 * live || (va != vc && orient2d_rat(pa, pb, pc) >= 0));
        if ear || forced {
            if va != vb && vb != vc && va != vc && orient2d_rat(pa, pb, pc) > 0 {
                out.push([va, vb, vc]);
            }
            next[a] = c;
            prev[c] = a;
            live -= 1;
            misses = 0;
            cur = c;
        } else {
            misses += 1;
            cur = c;
        }
    }
    let (a, c) = (prev[cur], next[cur]);
    let (va, vb, vc) = (ring[a], ring[cur], ring[c]);
    if va != vb && vb != vc && va != vc && orient2d_rat(&proj2[&va], &proj2[&vb], &proj2[&vc]) > 0 {
        out.push([va, vb, vc]);
    }
    out
}

fn is_ear_rat(
    ring: &[usize],
    next: &[usize],
    [a, b, c]: [usize; 3],
    proj2: &BTreeMap<usize, ExactPt2>,
) -> bool {
    let (va, vb, vc) = (ring[a], ring[b], ring[c]);
    let (pa, pb, pc) = (&proj2[&va], &proj2[&vb], &proj2[&vc]);
    let mut k = next[c];
    while k != a {
        let v = ring[k];
        if v != va && v != vb && v != vc && in_triangle_rat(&proj2[&v], pa, pb, pc) {
            return false;
        }
        k = next[k];
    }
    true
}

// ---------------------------------------------------------------------------------------------
// Exact inside / outside classification via coplanar matching + Simulation-of-Simplicity rays
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum Side {
    Unknown,
    Outside,
    Inside,
    CoplanarSame,
    CoplanarOpposite,
}

fn sorted_tri_key(v: [usize; 3]) -> ([usize; 3], bool) {
    let mut s = v;
    let mut swaps = 0u8;
    if s[0] > s[1] {
        s.swap(0, 1);
        swaps ^= 1;
    }
    if s[1] > s[2] {
        s.swap(1, 2);
        swaps ^= 1;
    }
    if s[0] > s[1] {
        s.swap(0, 1);
        swaps ^= 1;
    }
    (s, swaps == 0)
}

fn classify_sub_triangles(
    mine: &[SubTri],
    other_subs: &[SubTri],
    other_orig: &[InputTri],
    other_bvh: &Bvh,
    verts: &VertStore,
) -> Vec<Side> {
    // 1. Coplanar lookup table from `other_subs` + seam edge set of `other_subs`.
    let mut other_tri_map: BTreeMap<[usize; 3], bool> = BTreeMap::new();
    let mut seam_edges: BTreeSet<(usize, usize)> = BTreeSet::new();
    for st in other_subs {
        let (key, parity) = sorted_tri_key(st.v);
        other_tri_map.insert(key, parity);
        for k in 0..3 {
            let u = st.v[k];
            let v = st.v[(k + 1) % 3];
            seam_edges.insert((u.min(v), u.max(v)));
        }
    }

    let mut sides = vec![Side::Unknown; mine.len()];
    // Map non-seam undirected edges of `mine` to incident non-coplanar sub-triangles for patch flood.
    let mut edge_to_tris: BTreeMap<(usize, usize), Vec<usize>> = BTreeMap::new();
    for (ti, st) in mine.iter().enumerate() {
        let (key, parity) = sorted_tri_key(st.v);
        if let Some(&other_parity) = other_tri_map.get(&key) {
            sides[ti] = if parity == other_parity {
                Side::CoplanarSame
            } else {
                Side::CoplanarOpposite
            };
            continue;
        }
        for k in 0..3 {
            let u = st.v[k];
            let v = st.v[(k + 1) % 3];
            let e = (u.min(v), u.max(v));
            if !seam_edges.contains(&e) {
                edge_to_tris.entry(e).or_default().push(ti);
            }
        }
    }

    // 2. Flood-fill connected patches across non-seam edges and run ONE exact SoS ray cast per patch.
    let mut stack = Vec::new();
    let mut candidates = Vec::new();
    let three = BigRat::from_i64(3);
    for start in 0..mine.len() {
        if sides[start] != Side::Unknown {
            continue;
        }
        // Collect this connected patch.
        let mut patch = vec![start];
        stack.clear();
        stack.push(start);
        // Temporarily mark with a sentinel; replaced below with the patch's exact Inside/Outside.
        sides[start] = Side::Outside;
        while let Some(cur) = stack.pop() {
            let st = mine[cur];
            for k in 0..3 {
                let u = st.v[k];
                let v = st.v[(k + 1) % 3];
                let e = (u.min(v), u.max(v));
                if let Some(neighbors) = edge_to_tris.get(&e) {
                    for &nb in neighbors {
                        if sides[nb] == Side::Unknown {
                            sides[nb] = Side::Outside;
                            patch.push(nb);
                            stack.push(nb);
                        }
                    }
                }
            }
        }

        // Compute exact rational barycenter of the patch's largest sub-triangle.
        let rep = *patch
            .iter()
            .max_by(|&&a, &&b| {
                tri_area2_f64(mine[a].v, verts)
                    .total_cmp(&tri_area2_f64(mine[b].v, verts))
                    .then_with(|| b.cmp(&a))
            })
            .unwrap_or(&start);
        let rv = mine[rep].v;
        let c = [
            &(&(&verts.pts[rv[0]][0] + &verts.pts[rv[1]][0]) + &verts.pts[rv[2]][0]) / &three,
            &(&(&verts.pts[rv[0]][1] + &verts.pts[rv[1]][1]) + &verts.pts[rv[2]][1]) / &three,
            &(&(&verts.pts[rv[0]][2] + &verts.pts[rv[1]][2]) + &verts.pts[rv[2]][2]) / &three,
        ];
        let c_f64 = [c[0].to_f64(), c[1].to_f64(), c[2].to_f64()];
        let pad = 1e-5 * c_f64.iter().fold(1.0f64, |m, v| m.max(v.abs()));

        candidates.clear();
        other_bvh.query_pos_x_ray(c_f64, pad, &mut candidates);
        let mut hits = 0usize;
        for &oi in &candidates {
            if ray_pos_x_hits_tri_sos(&c, c_f64, pad, other_orig[oi].v, verts) {
                hits += 1;
            }
        }
        let verdict = if hits % 2 == 1 {
            Side::Inside
        } else {
            Side::Outside
        };
        for &ti in &patch {
            sides[ti] = verdict;
        }
    }
    sides
}

fn tri_area2_f64(v: [usize; 3], verts: &VertStore) -> f64 {
    let a = verts.f64s[v[0]];
    let b = verts.f64s[v[1]];
    let c = verts.f64s[v[2]];
    let n = cross3(sub3(b, a), sub3(c, a));
    dot3(n, n)
}

/// Exact Simulation-of-Simplicity `+X` ray-triangle intersection test for ray starting at
/// `C' = (C_x, C_y + ε, C_z + ε²)` (Edelsbrunner & Mücke 1990).
fn ray_pos_x_hits_tri_sos(c: &ExactPt3, c_f64: V3, pad: f64, tri: [usize; 3], verts: &VertStore) -> bool {
    let f = tri.map(|i| verts.f64s[i]);
    let min_y = f[0][1].min(f[1][1]).min(f[2][1]);
    let max_y = f[0][1].max(f[1][1]).max(f[2][1]);
    let min_z = f[0][2].min(f[1][2]).min(f[2][2]);
    let max_z = f[0][2].max(f[1][2]).max(f[2][2]);
    let max_x = f[0][0].max(f[1][0]).max(f[2][0]);
    if c_f64[0] > max_x + pad
        || c_f64[1] < min_y - pad
        || c_f64[1] > max_y + pad
        || c_f64[2] < min_z - pad
        || c_f64[2] > max_z + pad
    {
        return false;
    }

    let p0 = &verts.pts[tri[0]];
    let p1 = &verts.pts[tri[1]];
    let p2 = &verts.pts[tri[2]];
    let yz0 = [p0[1].clone(), p0[2].clone()];
    let yz1 = [p1[1].clone(), p1[2].clone()];
    let yz2 = [p2[1].clone(), p2[2].clone()];
    let cyz = [c[1].clone(), c[2].clone()];

    let area_yz = orient2d_rat(&yz0, &yz1, &yz2);
    if area_yz == 0 {
        return false;
    }

    // Test perturbed point (Cy + ε, Cz + ε²) against all 3 directed edges in YZ.
    if sos_orient2d_yz(&yz0, &yz1, &cyz) != area_yz
        || sos_orient2d_yz(&yz1, &yz2, &cyz) != area_yz
        || sos_orient2d_yz(&yz2, &yz0, &cyz) != area_yz
    {
        return false;
    }

    // Check `x_hit > C_x`: dot((p1 - p0) × (p2 - p0), C - p0) = N_x * (C_x - x_hit) where
    // `sign(N_x) == area_yz`, so `x_hit > C_x` iff `area_yz * orient3d < 0`.
    let n = cross3_rat(&sub3_rat(p1, p0), &sub3_rat(p2, p0));
    let o3 = dot3_rat(&n, &sub3_rat(c, p0)).signum();
    if o3 != 0 {
        return i32::from(area_yz) * i32::from(o3) < 0;
    }
    // Symbolic tie-break `N_y * ε + N_z * ε²` if `C` ever sits on a distant triangle's plane.
    let s = if !n[1].is_zero() {
        n[1].signum()
    } else {
        n[2].signum()
    };
    i32::from(area_yz) * i32::from(s) < 0
}

/// Exact sign of `orient2d(a, b, (c_y + ε, c_z + ε²))` in YZ:
/// `(b_y - a_y)(c_z + ε² - a_z) - (b_z - a_z)(c_y + ε - a_y)`.
fn sos_orient2d_yz(a: &ExactPt2, b: &ExactPt2, c: &ExactPt2) -> i8 {
    let o = orient2d_rat(a, b, c);
    if o != 0 {
        return o;
    }
    match a[1].cmp(&b[1]) {
        Ordering::Greater => 1,
        Ordering::Less => -1,
        Ordering::Equal => match b[0].cmp(&a[0]) {
            Ordering::Greater => 1,
            Ordering::Less => -1,
            Ordering::Equal => 0,
        },
    }
}

// ---------------------------------------------------------------------------------------------
// Output mesh emission & f32 rounding cleanup
// ---------------------------------------------------------------------------------------------

struct OutTri {
    pos: [[f32; 3]; 3],
    nrm: [[f32; 3]; 3],
    uv: [[f32; 2]; 3],
    col: [[f32; 4]; 3],
    wkeys: [[u32; 3]; 3],
}

fn interpolate_on_parent(parent: &InputTri, p: V3) -> ([f32; 3], [f32; 2], [f32; 4]) {
    let a = parent.attrs[0].p;
    let b = parent.attrs[1].p;
    let c = parent.attrs[2].p;
    let v0 = sub3(b, a);
    let v1 = sub3(c, a);
    let v2 = sub3(p, a);
    let d00 = dot3(v0, v0);
    let d01 = dot3(v0, v1);
    let d11 = dot3(v1, v1);
    let d20 = dot3(v2, v0);
    let d21 = dot3(v2, v1);
    let denom = d00 * d11 - d01 * d01;
    let (w0, w1, w2) = if denom.abs() > 0.0 {
        let v = (d11 * d20 - d01 * d21) / denom;
        let w = (d00 * d21 - d01 * d20) / denom;
        (1.0 - v - w, v, w)
    } else {
        (1.0, 0.0, 0.0)
    };
    let mix3 = |k: usize| parent.attrs[0].n[k] * w0 + parent.attrs[1].n[k] * w1 + parent.attrs[2].n[k] * w2;
    let n_raw = [mix3(0), mix3(1), mix3(2)];
    let n_len = dot3(n_raw, n_raw).sqrt();
    let n = if n_len > 0.0 {
        [
            (n_raw[0] / n_len) as f32,
            (n_raw[1] / n_len) as f32,
            (n_raw[2] / n_len) as f32,
        ]
    } else {
        let fnrm = cross3(v0, v1);
        let flen = dot3(fnrm, fnrm).sqrt();
        if flen > 0.0 {
            [
                (fnrm[0] / flen) as f32,
                (fnrm[1] / flen) as f32,
                (fnrm[2] / flen) as f32,
            ]
        } else {
            [0.0; 3]
        }
    };
    let uv = [
        (parent.attrs[0].uv[0] * w0 + parent.attrs[1].uv[0] * w1 + parent.attrs[2].uv[0] * w2) as f32,
        (parent.attrs[0].uv[1] * w0 + parent.attrs[1].uv[1] * w1 + parent.attrs[2].uv[1] * w2) as f32,
    ];
    let col = std::array::from_fn(|k| {
        (parent.attrs[0].color[k] * w0 + parent.attrs[1].color[k] * w1 + parent.attrs[2].color[k] * w2) as f32
    });
    (n, uv, col)
}

fn build_output_mesh(
    selected: &[([usize; 3], bool, usize, bool)],
    tris_a: &[InputTri],
    tris_b: &[InputTri],
    verts: &VertStore,
    keep_colors: bool,
) -> Result<CpuMesh, GenError> {
    let mut emitted: Vec<OutTri> = Vec::with_capacity(selected.len());
    for &(mut vids, is_b, parent_idx, flip) in selected {
        if flip {
            vids.swap(1, 2);
        }
        let pos = vids.map(|id| verts.f32s[id]);
        let wkeys = pos.map(weld_key);
        // Drop triangles that collapsed to two identical f32 vertices under rounding.
        if wkeys[0] == wkeys[1] || wkeys[1] == wkeys[2] || wkeys[0] == wkeys[2] {
            continue;
        }
        let parent = if is_b {
            &tris_b[parent_idx]
        } else {
            &tris_a[parent_idx]
        };
        let mut nrm = [[0.0f32; 3]; 3];
        let mut uv = [[0.0f32; 2]; 3];
        let mut col = [[1.0f32; 4]; 3];
        for k in 0..3 {
            let (mut n, u, c) = interpolate_on_parent(parent, verts.f64s[vids[k]]);
            if flip {
                n = [-n[0], -n[1], -n[2]];
            }
            nrm[k] = n;
            uv[k] = u;
            col[k] = c;
        }
        emitted.push(OutTri {
            pos,
            nrm,
            uv,
            col,
            wkeys,
        });
    }

    // Cancel any opposite-wound duplicate triangle pairs produced by sub-ULP f32 vertex collapse.
    let mut active = vec![true; emitted.len()];
    let mut by_rot: BTreeMap<[[u32; 3]; 3], Vec<usize>> = BTreeMap::new();
    let canonical_rot = |w: [[u32; 3]; 3]| -> [[u32; 3]; 3] {
        let first = (0..3).min_by_key(|&r| w[r]).unwrap_or(0);
        [w[first], w[(first + 1) % 3], w[(first + 2) % 3]]
    };
    for (idx, t) in emitted.iter().enumerate() {
        let rev = canonical_rot([t.wkeys[0], t.wkeys[2], t.wkeys[1]]);
        if let Some(list) = by_rot.get_mut(&rev)
            && let Some(other) = list.pop()
        {
            active[other] = false;
            active[idx] = false;
            continue;
        }
        by_rot.entry(canonical_rot(t.wkeys)).or_default().push(idx);
    }

    let kept_count = active.iter().filter(|&&a| a).count();
    check_vertices(kept_count.saturating_mul(3))?;

    let mut mesh = CpuMesh::default();
    mesh.positions.reserve(kept_count * 3);
    mesh.normals.reserve(kept_count * 3);
    mesh.uvs.reserve(kept_count * 3);
    mesh.indices.reserve(kept_count * 3);
    if keep_colors {
        mesh.colors.reserve(kept_count * 3);
    }
    for (t, &keep) in emitted.iter().zip(&active) {
        if !keep {
            continue;
        }
        let base = mesh.positions.len() as u32;
        for k in 0..3 {
            mesh.positions.push(t.pos[k]);
            mesh.normals.push(t.nrm[k]);
            mesh.uvs.push(t.uv[k]);
            if keep_colors {
                mesh.colors.push(t.col[k]);
            }
        }
        mesh.indices.extend_from_slice(&[base, base + 1, base + 2]);
    }
    Ok(mesh)
}
