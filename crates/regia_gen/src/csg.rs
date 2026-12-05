// SPDX-License-Identifier: MPL-2.0
//! Union, difference and intersection of two overlapping closed solids (KI-WD-042, ADR-10235).
//!
//! Method: binary space partitioning (BSP) trees as in W. Thibault and B. Naylor, "Set operations on
//! polyhedra using binary space partitioning trees", SIGGRAPH 1987, and B. Naylor, J. Amanatides and
//! W. Thibault, "Merging BSP trees yields polyhedral set operations", SIGGRAPH 1990. Each solid's
//! triangles build a tree whose splitting planes are the triangles' planes; the other solid's
//! polygons are clipped against it, and the kept pieces of both solids form the result. The code
//! is written from those papers' description of the clip and invert operations; trees live in an
//! arena and every walk uses an explicit stack, so a deep tree (a convex solid is a chain as long
//! as its triangle count) cannot overflow the stack.
//!
//! Numbers: polygons are held in `f64` (an `f32` mesh converts exactly), classified against a plane
//! with a tolerance scaled to the operands' size, and a cut point is computed from the edge's two
//! end points in a canonical order, so the two polygons that share an edge cut it at the same bits.
//! BSP clipping leaves two kinds of flaws: the cut points where the two solids' surfaces meet are
//! computed on each side by different expressions (a crack of rounding size), and some polygons
//! are cut at a point their neighbor across the edge is not (a T-junction). A final pass welds
//! corners closer than a tolerance (`WELD_TOLERANCE`, relative to the size) and splits every
//! triangle edge a welded corner lies on, so a closed pair of operands gives a closed result.
//! Only `+ - * /` and `sqrt` are used, with fixed iteration orders, so the bytes match on every
//! platform.
//!
//! Normals and UVs are carried through the cuts (interpolated along the cut edge); the normals of
//! a subtracted solid are flipped with its faces. Vertex colors, tangents, skins and morph targets
//! are not carried (the result has none).

use std::collections::{BTreeMap, HashMap};

use crate::{CpuMesh, GenError, check_vertices, mesh_stats};

/// The most triangles one operand may have (the tree of a convex solid is a chain, so the work grows
/// with the square of this).
pub const MAX_CSG_TRIANGLES: usize = 12_000;

/// Plane-side tolerance, as a fraction of the larger operand's longest bounding-box edge.
const SIDE_TOLERANCE: f64 = 1.0e-6;

/// Weld and T-junction tolerance, as a fraction of the same size.
const WELD_TOLERANCE: f64 = 2.0e-5;

/// Most passes of the T-junction repair.
const REPAIR_PASSES: usize = 16;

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
/// has a non-finite position; [`GenError::TooLarge`] past [`MAX_CSG_TRIANGLES`] per operand or
/// [`crate::MAX_VERTICES`] in the result.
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

/// A polygon corner: position, normal and UV.
#[derive(Clone, Copy)]
struct Corner {
    p: V3,
    n: V3,
    uv: [f64; 2],
}

impl Corner {
    /// The corner `t` of the way from `self` to `to` (normals renormalized later, in the output).
    fn lerp(&self, to: &Self, t: f64) -> Self {
        let mix = |a: f64, b: f64| a + (b - a) * t;
        Self {
            p: [
                mix(self.p[0], to.p[0]),
                mix(self.p[1], to.p[1]),
                mix(self.p[2], to.p[2]),
            ],
            n: [
                mix(self.n[0], to.n[0]),
                mix(self.n[1], to.n[1]),
                mix(self.n[2], to.n[2]),
            ],
            uv: [mix(self.uv[0], to.uv[0]), mix(self.uv[1], to.uv[1])],
        }
    }
}

/// A plane `normal · p = w` with a unit normal.
#[derive(Clone, Copy)]
struct Plane {
    n: V3,
    w: f64,
}

impl Plane {
    /// The plane of the polygon `a b c ...` (counter-clockwise front): its first corners that are
    /// not collinear. `None` for a polygon with no area.
    fn of(corners: &[Corner]) -> Option<Self> {
        let a = corners.first()?.p;
        for k in 1..corners.len().saturating_sub(1) {
            let n = cross3(sub3(corners[k].p, a), sub3(corners[k + 1].p, a));
            let len = dot3(n, n).sqrt();
            if len > 0.0 && len.is_finite() {
                let n = [n[0] / len, n[1] / len, n[2] / len];
                return Some(Self { n, w: dot3(n, a) });
            }
        }
        None
    }

    fn flip(&mut self) {
        self.n = [-self.n[0], -self.n[1], -self.n[2]];
        self.w = -self.w;
    }
}

#[derive(Clone)]
struct Poly {
    corners: Vec<Corner>,
    plane: Plane,
}

impl Poly {
    fn flip(&mut self) {
        self.corners.reverse();
        for c in &mut self.corners {
            c.n = [-c.n[0], -c.n[1], -c.n[2]];
        }
        self.plane.flip();
    }
}

const COPLANAR: u8 = 0;
const FRONT: u8 = 1;
const BACK: u8 = 2;
const SPANNING: u8 = 3;

/// Where a polygon lies against a plane, sorted into the four lists. A polygon that spans the
/// plane is cut; each cut point is computed from the edge's end points in a canonical order.
struct Sides {
    coplanar_front: Vec<Poly>,
    coplanar_back: Vec<Poly>,
    front: Vec<Poly>,
    back: Vec<Poly>,
}

impl Sides {
    fn new() -> Self {
        Self {
            coplanar_front: Vec::new(),
            coplanar_back: Vec::new(),
            front: Vec::new(),
            back: Vec::new(),
        }
    }
}

fn position_key(p: V3) -> [u64; 3] {
    // `+ 0.0` folds -0.0 into 0.0; the order only has to be the same for both ends of an edge.
    p.map(|c| {
        let bits = (c + 0.0).to_bits();
        // Orders f64 bit patterns as numbers.
        if bits >> 63 == 1 { !bits } else { bits | (1 << 63) }
    })
}

/// Classifies every corner of `poly` against `plane` into `kinds` and `dists`; returns the
/// polygon's kind (the corners' kinds combined).
fn classify(plane: &Plane, poly: &Poly, eps: f64, kinds: &mut [u8], dists: &mut [f64]) -> u8 {
    let mut poly_kind = COPLANAR;
    for (i, c) in poly.corners.iter().enumerate() {
        let t = dot3(plane.n, c.p) - plane.w;
        dists[i] = t;
        let kind = if t < -eps {
            BACK
        } else if t > eps {
            FRONT
        } else {
            COPLANAR
        };
        kinds[i] = kind;
        poly_kind |= kind;
    }
    poly_kind
}

fn split(plane: &Plane, poly: &Poly, eps: f64, out: &mut Sides) {
    let n = poly.corners.len();
    if n <= 16 {
        let (mut kinds, mut dists) = ([COPLANAR; 16], [0.0f64; 16]);
        let kind = classify(plane, poly, eps, &mut kinds[..n], &mut dists[..n]);
        sort_polygon(plane, poly, kind, &kinds[..n], &dists[..n], out);
    } else {
        // Never made by the triangles' own cuts (a cut adds at most two corners per plane, and
        // a polygon meets few planes), but cheap to keep correct.
        let (mut kinds, mut dists) = (vec![COPLANAR; n], vec![0.0f64; n]);
        let kind = classify(plane, poly, eps, &mut kinds, &mut dists);
        sort_polygon(plane, poly, kind, &kinds, &dists, out);
    }
}

fn sort_polygon(plane: &Plane, poly: &Poly, kind: u8, kinds: &[u8], dists: &[f64], out: &mut Sides) {
    match kind {
        COPLANAR => {
            if dot3(plane.n, poly.plane.n) > 0.0 {
                out.coplanar_front.push(poly.clone());
            } else {
                out.coplanar_back.push(poly.clone());
            }
        }
        FRONT => out.front.push(poly.clone()),
        BACK => out.back.push(poly.clone()),
        _ => {
            debug_assert_eq!(kind, SPANNING);
            let n = poly.corners.len();
            let mut f: Vec<Corner> = Vec::with_capacity(n + 2);
            let mut b: Vec<Corner> = Vec::with_capacity(n + 2);
            for i in 0..n {
                let j = (i + 1) % n;
                let (ti, tj) = (kinds[i], kinds[j]);
                let (ci, cj) = (poly.corners[i], poly.corners[j]);
                if ti != BACK {
                    f.push(ci);
                }
                if ti != FRONT {
                    b.push(ci);
                }
                if (ti | tj) == SPANNING {
                    // From the canonically lower end point, so the neighbor across this edge
                    // (which visits it the other way round) computes the same bits.
                    let (lo, hi, dlo, dhi) = if position_key(ci.p) <= position_key(cj.p) {
                        (ci, cj, dists[i], dists[j])
                    } else {
                        (cj, ci, dists[j], dists[i])
                    };
                    let t = dlo / (dlo - dhi);
                    let cut = lo.lerp(&hi, t);
                    f.push(cut);
                    b.push(cut);
                }
            }
            // The pieces keep the parent's plane: they lie exactly on it, and a plane recomputed
            // from a sliver's corners can tilt by more than the tolerance.
            if let Some(p) = make_poly(f, poly.plane) {
                out.front.push(p);
            }
            if let Some(p) = make_poly(b, poly.plane) {
                out.back.push(p);
            }
        }
    }
}

fn make_poly(corners: Vec<Corner>, plane: Plane) -> Option<Poly> {
    if corners.len() < 3 {
        return None;
    }
    Some(Poly { corners, plane })
}

/// One node of a BSP tree in an arena.
struct Node {
    plane: Option<Plane>,
    front: Option<usize>,
    back: Option<usize>,
    polygons: Vec<Poly>,
}

/// A BSP tree: nodes in an arena, node 0 the root.
struct Tree {
    nodes: Vec<Node>,
    eps: f64,
}

impl Tree {
    fn new(eps: f64) -> Self {
        Self {
            nodes: vec![Node {
                plane: None,
                front: None,
                back: None,
                polygons: Vec::new(),
            }],
            eps,
        }
    }

    fn from_polygons(polygons: Vec<Poly>, eps: f64) -> Self {
        let mut tree = Self::new(eps);
        tree.build(polygons);
        tree
    }

    fn new_node(&mut self) -> usize {
        self.nodes.push(Node {
            plane: None,
            front: None,
            back: None,
            polygons: Vec::new(),
        });
        self.nodes.len() - 1
    }

    /// Adds `polygons` to the tree: each node keeps the polygons on its plane, the rest go on to
    /// the front or back child.
    fn build(&mut self, polygons: Vec<Poly>) {
        let mut stack = vec![(0usize, polygons)];
        while let Some((at, polys)) = stack.pop() {
            if polys.is_empty() {
                continue;
            }
            let plane = match self.nodes[at].plane {
                Some(p) => p,
                None => {
                    let p = polys[0].plane;
                    self.nodes[at].plane = Some(p);
                    p
                }
            };
            let mut sides = Sides::new();
            for poly in &polys {
                split(&plane, poly, self.eps, &mut sides);
            }
            let Sides {
                coplanar_front,
                coplanar_back,
                front,
                back,
            } = sides;
            self.nodes[at].polygons.extend(coplanar_front);
            self.nodes[at].polygons.extend(coplanar_back);
            // Back first, then front, so the front child is built first (a fixed order).
            if !back.is_empty() {
                let child = match self.nodes[at].back {
                    Some(c) => c,
                    None => {
                        let c = self.new_node();
                        self.nodes[at].back = Some(c);
                        c
                    }
                };
                stack.push((child, back));
            }
            if !front.is_empty() {
                let child = match self.nodes[at].front {
                    Some(c) => c,
                    None => {
                        let c = self.new_node();
                        self.nodes[at].front = Some(c);
                        c
                    }
                };
                stack.push((child, front));
            }
        }
    }

    /// Turns the solid inside out: every polygon and plane flips, front and back swap.
    fn invert(&mut self) {
        for node in &mut self.nodes {
            for poly in &mut node.polygons {
                poly.flip();
            }
            if let Some(p) = &mut node.plane {
                p.flip();
            }
            std::mem::swap(&mut node.front, &mut node.back);
        }
    }

    /// The parts of `polygons` outside this tree's solid.
    fn clip_polygons(&self, polygons: Vec<Poly>) -> Vec<Poly> {
        let mut out = Vec::new();
        let mut stack = vec![(0usize, polygons)];
        while let Some((at, polys)) = stack.pop() {
            let node = &self.nodes[at];
            let Some(plane) = node.plane else {
                out.extend(polys);
                continue;
            };
            let mut sides = Sides::new();
            for poly in &polys {
                split(&plane, poly, self.eps, &mut sides);
            }
            let mut front = sides.front;
            front.extend(sides.coplanar_front);
            let mut back = sides.back;
            back.extend(sides.coplanar_back);
            // The back list of a leaf is inside the solid and is dropped; the front of a leaf is kept.
            match node.back {
                Some(child) => stack.push((child, back)),
                None => drop(back),
            }
            match node.front {
                Some(child) => stack.push((child, front)),
                None => out.extend(front),
            }
        }
        out
    }

    /// Removes from this tree's polygons every part inside `other`'s solid.
    fn clip_to(&mut self, other: &Tree) {
        for node in &mut self.nodes {
            if node.polygons.is_empty() {
                continue;
            }
            let polys = std::mem::take(&mut node.polygons);
            node.polygons = other.clip_polygons(polys);
        }
    }

    /// Every polygon, node by node, in a fixed depth-first order.
    fn all_polygons(&self) -> Vec<Poly> {
        let mut out = Vec::new();
        let mut stack = vec![0usize];
        while let Some(at) = stack.pop() {
            let node = &self.nodes[at];
            out.extend(node.polygons.iter().cloned());
            if let Some(b) = node.back {
                stack.push(b);
            }
            if let Some(f) = node.front {
                stack.push(f);
            }
        }
        out
    }
}

fn polygons_of(mesh: &CpuMesh) -> Vec<Poly> {
    let corner = |i: u32| {
        let i = i as usize;
        Corner {
            p: mesh.positions[i].map(f64::from),
            n: mesh.normals.get(i).copied().unwrap_or([0.0; 3]).map(f64::from),
            uv: mesh.uvs.get(i).copied().unwrap_or([0.0; 2]).map(f64::from),
        }
    };
    let mut out = Vec::with_capacity(mesh.indices.len() / 3);
    for t in mesh.indices.as_chunks::<3>().0 {
        let corners = vec![corner(t[0]), corner(t[1]), corner(t[2])];
        if let Some(plane) = Plane::of(&corners) {
            out.push(Poly { corners, plane });
        }
    }
    out
}

fn check_operand(name: &str, mesh: &CpuMesh) -> Result<(), GenError> {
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
    // The tolerances scale with the operands' size.
    let mut size = 0.0f64;
    for mesh in [a, b] {
        let mut lo = [f64::INFINITY; 3];
        let mut hi = [f64::NEG_INFINITY; 3];
        for p in &mesh.positions {
            lo = std::array::from_fn(|k| lo[k].min(f64::from(p[k])));
            hi = std::array::from_fn(|k| hi[k].max(f64::from(p[k])));
        }
        size = lo.iter().zip(&hi).fold(size, |size, (lo, hi)| size.max(hi - lo));
    }
    let size = size.max(f64::MIN_POSITIVE);
    let eps = SIDE_TOLERANCE * size;
    let mut ta = Tree::from_polygons(polygons_of(a), eps);
    let mut tb = Tree::from_polygons(polygons_of(b), eps);
    match op {
        Op::Union => {
            ta.clip_to(&tb);
            tb.clip_to(&ta);
            tb.invert();
            tb.clip_to(&ta);
            tb.invert();
            ta.build(tb.all_polygons());
        }
        Op::Difference => {
            ta.invert();
            ta.clip_to(&tb);
            tb.clip_to(&ta);
            tb.invert();
            tb.clip_to(&ta);
            tb.invert();
            ta.build(tb.all_polygons());
            ta.invert();
        }
        Op::Intersection => {
            ta.invert();
            tb.clip_to(&ta);
            tb.invert();
            ta.clip_to(&tb);
            tb.clip_to(&ta);
            ta.build(tb.all_polygons());
            ta.invert();
        }
    }
    let polys = ta.all_polygons();
    let mesh = finish(&polys, WELD_TOLERANCE * size)?;
    // Two operands that are each closed give a closed result unless their surfaces meet in a
    // singular way (equal curved surfaces crossing along a curve through shared tangent points
    // leave a fan of slivers the weld cannot pair up). An open mesh is never returned silently.
    let stats = mesh_stats(&mesh);
    if !stats.watertight {
        return Err(GenError::InvalidInput(format!(
            "the result is not closed ({} open and {} shared-by-more-than-two edges): the two surfaces meet in a \
             singular way; move or resize one operand slightly",
            stats.boundary_edges, stats.non_manifold_edges
        )));
    }
    Ok(mesh)
}

/// A triangle corner of the output before welding.
#[derive(Clone, Copy)]
struct Tc {
    /// Welded position id.
    id: usize,
    n: V3,
    uv: [f64; 2],
}

/// Fans the polygons into triangles, welds corners closer than `tol`, splits the edges a welded
/// corner lies on, and builds the mesh.
fn finish(polys: &[Poly], tol: f64) -> Result<CpuMesh, GenError> {
    // Weld: first fit in corner order against a grid of `tol`-sized cells.
    let mut reps: Vec<V3> = Vec::new();
    let mut grid: HashMap<[i64; 3], Vec<usize>> = HashMap::new();
    let cell = |p: V3| -> [i64; 3] { p.map(|c| (c / tol).floor() as i64) };
    let mut weld = |p: V3| -> usize {
        let at = cell(p);
        for dz in -1..=1 {
            for dy in -1..=1 {
                for dx in -1..=1 {
                    if let Some(list) = grid.get(&[at[0] + dx, at[1] + dy, at[2] + dz]) {
                        for &r in list {
                            let d = sub3(reps[r], p);
                            if dot3(d, d) <= tol * tol {
                                return r;
                            }
                        }
                    }
                }
            }
        }
        reps.push(p);
        grid.entry(at).or_default().push(reps.len() - 1);
        reps.len() - 1
    };
    let mut tris: Vec<[Tc; 3]> = Vec::new();
    // A polygon that welded onto the same corners twice (a sliver with many nearly collinear
    // corners) would otherwise fan into copies of one triangle, which pair up with nothing.
    let mut seen: std::collections::HashSet<[usize; 3]> = std::collections::HashSet::new();
    for poly in polys {
        let mut c: Vec<Tc> = Vec::with_capacity(poly.corners.len());
        for corner in &poly.corners {
            let id = weld(corner.p);
            if c.last().is_none_or(|last| last.id != id) {
                c.push(Tc {
                    id,
                    n: corner.n,
                    uv: corner.uv,
                });
            }
        }
        while c.len() > 1 && c[0].id == c[c.len() - 1].id {
            c.pop();
        }
        if c.len() < 3 {
            continue;
        }
        for k in 1..c.len() - 1 {
            let t = [c[0], c[k], c[k + 1]];
            if t[0].id != t[1].id && t[1].id != t[2].id && t[0].id != t[2].id {
                // The same triangle by rotation counts once.
                let ids = [t[0].id, t[1].id, t[2].id];
                let first = (0..3).min_by_key(|&r| ids[r]).unwrap_or(0);
                if seen.insert([ids[first], ids[(first + 1) % 3], ids[(first + 2) % 3]]) {
                    tris.push(t);
                }
            }
        }
    }
    drop_slivers(&mut tris, &reps, tol);
    repair_t_junctions(&mut tris, &reps, tol);
    let corners = tris.len() * 3;
    check_vertices(corners)?;
    let mut mesh = CpuMesh::default();
    for t in &tris {
        let base = mesh.positions.len() as u32;
        for c in t {
            mesh.positions.push(reps[c.id].map(|v| v as f32));
            let len = dot3(c.n, c.n).sqrt();
            let n = if len > 0.0 {
                [c.n[0] / len, c.n[1] / len, c.n[2] / len]
            } else {
                // A source without normals: this triangle's own face normal.
                let nn = cross3(
                    sub3(reps[t[1].id], reps[t[0].id]),
                    sub3(reps[t[2].id], reps[t[0].id]),
                );
                let l = dot3(nn, nn).sqrt();
                if l > 0.0 {
                    [nn[0] / l, nn[1] / l, nn[2] / l]
                } else {
                    [0.0; 3]
                }
            };
            mesh.normals.push(n.map(|v| v as f32));
            mesh.uvs.push(c.uv.map(|v| v as f32));
        }
        mesh.indices.extend_from_slice(&[base, base + 1, base + 2]);
    }
    Ok(mesh)
}

/// Removes triangles whose three corners lie within `tol` of a line (no area worth keeping). The
/// neighbors across the sliver's long edge are split at its middle corner by the repair that
/// follows; a sliver left in would be split again and again into overlapping copies.
fn drop_slivers(tris: &mut Vec<[Tc; 3]>, reps: &[V3], tol: f64) {
    tris.retain(|t| {
        let (a, b, c) = (reps[t[0].id], reps[t[1].id], reps[t[2].id]);
        let edges = [sub3(b, a), sub3(c, b), sub3(a, c)];
        let longest2 = edges.iter().map(|e| dot3(*e, *e)).fold(0.0f64, f64::max);
        let n = cross3(edges[0], sub3(c, a));
        // The height over the longest edge: twice the area over that edge's length.
        dot3(n, n) > tol * tol * longest2 * 4.0
    });
}

/// Splits every triangle edge that a welded corner of another triangle lies on (inside the edge,
/// farther than `tol` from its end points and not farther than `tol` from the segment), until
/// none is left or [`REPAIR_PASSES`] passes are done. The new corner takes the edge's interpolated
/// normal and UV.
fn repair_t_junctions(tris: &mut Vec<[Tc; 3]>, reps: &[V3], tol: f64) {
    for _ in 0..REPAIR_PASSES {
        // Corners that touch an edge used by one triangle only (an edge with no partner).
        let mut count: BTreeMap<(usize, usize), u32> = BTreeMap::new();
        for t in tris.iter() {
            for k in 0..3 {
                *count.entry((t[k].id, t[(k + 1) % 3].id)).or_insert(0) += 1;
            }
        }
        let open: Vec<(usize, usize)> = count
            .keys()
            .copied()
            .filter(|&(a, b)| !count.contains_key(&(b, a)))
            .collect();
        if open.is_empty() {
            return;
        }
        // Vertices on open edges, binned for the nearest-edge search.
        let mut ends: Vec<usize> = open.iter().flat_map(|&(a, b)| [a, b]).collect();
        ends.sort_unstable();
        ends.dedup();
        let bin = (tol * 64.0).max(f64::MIN_POSITIVE);
        let key = |p: V3| -> [i64; 3] { p.map(|c| (c / bin).floor() as i64) };
        let mut by_bin: BTreeMap<[i64; 3], Vec<usize>> = BTreeMap::new();
        for &v in &ends {
            by_bin.entry(key(reps[v])).or_default().push(v);
        }
        let mut changed = false;
        let mut next: Vec<[Tc; 3]> = Vec::with_capacity(tris.len());
        for t in tris.iter() {
            let mut pending = vec![*t];
            // Split the first open edge of each triangle at the nearest corner on it; the pieces
            // are tested again.
            let mut done: Vec<[Tc; 3]> = Vec::new();
            let mut guard = 0;
            while let Some(tri) = pending.pop() {
                guard += 1;
                if guard > 64 {
                    done.push(tri);
                    continue;
                }
                let mut split_at: Option<(usize, usize, f64)> = None;
                for k in 0..3 {
                    let (u, v) = (tri[k].id, tri[(k + 1) % 3].id);
                    if count.contains_key(&(v, u)) {
                        continue;
                    }
                    let (pu, pv) = (reps[u], reps[v]);
                    let d = sub3(pv, pu);
                    let len2 = dot3(d, d);
                    if len2 <= tol * tol {
                        continue;
                    }
                    let edge = Edge { u, v, pu, d, len2, k };
                    // Candidate corners: the bins the segment's box touches.
                    let lo = key([
                        pu[0].min(pv[0]) - tol,
                        pu[1].min(pv[1]) - tol,
                        pu[2].min(pv[2]) - tol,
                    ]);
                    let hi = key([
                        pu[0].max(pv[0]) + tol,
                        pu[1].max(pv[1]) + tol,
                        pu[2].max(pv[2]) + tol,
                    ]);
                    if (hi[0] - lo[0] + 1) * (hi[1] - lo[1] + 1) * (hi[2] - lo[2] + 1) > 4096 {
                        // A long edge in a fine grid: scan every open-edge corner instead.
                        for &w in &ends {
                            consider(w, &edge, tol, reps, &mut split_at);
                        }
                    } else {
                        for z in lo[2]..=hi[2] {
                            for y in lo[1]..=hi[1] {
                                for x in lo[0]..=hi[0] {
                                    if let Some(list) = by_bin.get(&[x, y, z]) {
                                        for &w in list {
                                            consider(w, &edge, tol, reps, &mut split_at);
                                        }
                                    }
                                }
                            }
                        }
                    }
                    if split_at.is_some() {
                        break;
                    }
                }
                match split_at {
                    None => done.push(tri),
                    Some((k, w, t_along)) => {
                        changed = true;
                        let (a, b, c) = (tri[k], tri[(k + 1) % 3], tri[(k + 2) % 3]);
                        let mid = Tc {
                            id: w,
                            n: [
                                a.n[0] + (b.n[0] - a.n[0]) * t_along,
                                a.n[1] + (b.n[1] - a.n[1]) * t_along,
                                a.n[2] + (b.n[2] - a.n[2]) * t_along,
                            ],
                            uv: [
                                a.uv[0] + (b.uv[0] - a.uv[0]) * t_along,
                                a.uv[1] + (b.uv[1] - a.uv[1]) * t_along,
                            ],
                        };
                        // Winding a b c becomes a mid c and mid b c.
                        for piece in [[a, mid, c], [mid, b, c]] {
                            if piece[0].id != piece[1].id
                                && piece[1].id != piece[2].id
                                && piece[0].id != piece[2].id
                            {
                                pending.push(piece);
                            }
                        }
                    }
                }
            }
            // Keep the pieces in a fixed order (the stack popped them last-in first-out).
            next.extend(done);
        }
        *tris = next;
        if !changed {
            return;
        }
    }
}

/// An open triangle edge `u -> v` (the `k`th of its triangle) being tested for a corner on it.
struct Edge {
    u: usize,
    v: usize,
    pu: V3,
    d: V3,
    len2: f64,
    k: usize,
}

/// Records corner `w` as the split of `edge` when it lies strictly inside the edge within `tol`;
/// keeps the one nearest the edge's start.
fn consider(w: usize, edge: &Edge, tol: f64, reps: &[V3], best: &mut Option<(usize, usize, f64)>) {
    if w == edge.u || w == edge.v {
        return;
    }
    let pw = reps[w];
    let t = dot3(sub3(pw, edge.pu), edge.d) / edge.len2;
    let len = edge.len2.sqrt();
    // Strictly inside: more than `tol` from both end points along the edge.
    if t * len <= tol || (1.0 - t) * len <= tol {
        return;
    }
    let on = [
        edge.pu[0] + edge.d[0] * t,
        edge.pu[1] + edge.d[1] * t,
        edge.pu[2] + edge.d[2] * t,
    ];
    let off = sub3(pw, on);
    if dot3(off, off) > tol * tol {
        return;
    }
    if best.is_none_or(|(_, _, b)| t < b) {
        *best = Some((edge.k, w, t));
    }
}
