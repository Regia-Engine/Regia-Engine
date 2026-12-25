// SPDX-License-Identifier: MPL-2.0
//! Exact-predicate polygon triangulation (simple polygons with holes):
//! - Small polygons (`<= 256` points) and tolerance-based modeling faces use ear clipping
//!   (D. Eberly, "Triangulation by Ear Clipping", Geometric Tools, 2002; G. Meisters, 1975;
//!   J. O'Rourke, "Computational Geometry in C", 2nd ed., § 1.6) backed by exact
//!   [`crate::exact::orient2d_sign`] so existing byte pins hold bit-for-bit.
//! - Larger rings (up to [`MAX_RING_POINTS`], 65 536) use O(n log n) sweep-line Y-monotone
//!   decomposition and linear-time monotone triangulation (M. R. Garey, D. S. Johnson,
//!   F. P. Preparata and R. E. Tarjan, 1978; M. de Berg et al., *Computational Geometry*,
//!   3rd ed., Ch. 3) with an exact-predicate arena AVL sweep status tree (ADR-16564, KI-WD-042).

use std::cmp::Ordering;

use crate::exact::orient2d_sign;
use crate::{GenError, MAX_RING_POINTS};

type P = [f64; 2];

/// Rings at or below this total point count use the exact ear-clipping fast path (preserving
/// existing byte pins); larger rings switch to O(n log n) sweep-line monotone triangulation.
const EAR_CLIP_LIMIT: usize = 256;

fn cross(o: P, a: P, b: P) -> f64 {
    (a[0] - o[0]) * (b[1] - o[1]) - (a[1] - o[1]) * (b[0] - o[0])
}

/// Twice the signed area of a ring (positive = counter-clockwise).
pub(crate) fn signed_area2(pts: &[[f32; 2]]) -> f64 {
    let n = pts.len();
    (0..n)
        .map(|i| {
            let a = pts[i].map(f64::from);
            let b = pts[(i + 1) % n].map(f64::from);
            a[0] * b[1] - b[0] * a[1]
        })
        .sum()
}

fn in_triangle_exact(p: P, a: P, b: P, c: P) -> bool {
    orient2d_sign(a, b, p) >= 0 && orient2d_sign(b, c, p) >= 0 && orient2d_sign(c, a, p) >= 0
}

fn in_triangle_tolerant(p: P, a: P, b: P, c: P, tolerance: f64) -> bool {
    if tolerance == 0.0 {
        in_triangle_exact(p, a, b, c)
    } else {
        cross(a, b, p) >= -tolerance && cross(b, c, p) >= -tolerance && cross(c, a, p) >= -tolerance
    }
}

/// Triangulates the polygon `outer` with `holes`, returning counter-clockwise triangles as indices
/// into the concatenation `outer ++ holes[0] ++ holes[1] ++ …`.
///
/// Either winding is accepted for every ring (rings are reoriented internally). Holes must lie
/// inside the outer ring and not touch each other; a degenerate input (collinear runs, touching
/// rings) still yields a triangulation that uses every boundary edge exactly once, possibly with
/// zero-area triangles. Errors: a ring with fewer than 3 points, more than
/// [`MAX_RING_POINTS`](crate::MAX_RING_POINTS) points in all rings together, a non-finite point,
/// or zero area.
pub fn triangulate(outer: &[[f32; 2]], holes: &[Vec<[f32; 2]>]) -> Result<Vec<[u32; 3]>, GenError> {
    triangulate_with_tolerance(outer, holes, 0.0)
}

/// A modeling face may contain slide points rounded a few ulps off their source edge. Treat
/// those points as lying on an ear's boundary so clipping cannot strand a collinear remainder.
/// The profile/clip triangulator keeps its exact containment rule and output bits.
pub(crate) fn triangulate_modeling_face(outer: &[[f32; 2]]) -> Result<Vec<[u32; 3]>, GenError> {
    let mut lo = [f32::INFINITY; 2];
    let mut hi = [f32::NEG_INFINITY; 2];
    for p in outer {
        for (k, &value) in p.iter().enumerate() {
            lo[k] = lo[k].min(value);
            hi[k] = hi[k].max(value);
        }
    }
    let extent = (f64::from(hi[0]) - f64::from(lo[0])).max(f64::from(hi[1]) - f64::from(lo[1]));
    let tolerance = 8.0 * f64::from(f32::EPSILON) * extent * extent;
    triangulate_with_tolerance(outer, &[], tolerance)
}

fn triangulate_with_tolerance(
    outer: &[[f32; 2]],
    holes: &[Vec<[f32; 2]>],
    tolerance: f64,
) -> Result<Vec<[u32; 3]>, GenError> {
    let total = outer.len() + holes.iter().map(Vec::len).sum::<usize>();
    if total > MAX_RING_POINTS {
        return Err(GenError::TooLarge {
            what: "profile points",
            value: total,
            limit: MAX_RING_POINTS,
        });
    }
    let mut pts: Vec<P> = Vec::with_capacity(total);
    let mut rings: Vec<Vec<u32>> = Vec::with_capacity(1 + holes.len());
    for (r, ring) in std::iter::once(outer)
        .chain(holes.iter().map(Vec::as_slice))
        .enumerate()
    {
        if ring.len() < 3 {
            return Err(GenError::InvalidInput(format!(
                "ring {r} has fewer than 3 points"
            )));
        }
        crate::finite("profile points", ring.as_flattened())?;
        let area = signed_area2(ring);
        if area == 0.0 {
            return Err(GenError::InvalidInput(format!("ring {r} has zero area")));
        }
        let base = pts.len() as u32;
        pts.extend(ring.iter().map(|p| p.map(f64::from)));
        let mut idx: Vec<u32> = (0..ring.len() as u32).map(|i| base + i).collect();
        // Outer counter-clockwise, holes clockwise.
        if (r == 0) != (area > 0.0) {
            idx.reverse();
        }
        rings.push(idx);
    }
    if tolerance == 0.0
        && total > EAR_CLIP_LIMIT
        && let Some(tris) = triangulate_monotone(&pts, &rings)
    {
        return Ok(tris);
    }
    Ok(triangulate_ear_clip(&pts, rings, tolerance))
}

fn triangulate_ear_clip(pts: &[P], mut rings: Vec<Vec<u32>>, tolerance: f64) -> Vec<[u32; 3]> {
    let mut ring = rings.remove(0);
    // Holes by rightmost x, descending (ties: lower ring index first), so each bridge sees only
    // holes already merged to its right.
    let mut order: Vec<(usize, u32)> = rings
        .iter()
        .enumerate()
        .map(|(h, r)| (h, rightmost(pts, r)))
        .collect();
    order.sort_by(|a, b| {
        pts[b.1 as usize][0]
            .total_cmp(&pts[a.1 as usize][0])
            .then(a.0.cmp(&b.0))
    });
    for (h, m) in order {
        bridge(pts, &mut ring, &rings[h], m);
    }
    clip_ears(pts, ring, tolerance)
}

fn rightmost(pts: &[P], ring: &[u32]) -> u32 {
    let mut best = ring[0];
    for &i in ring {
        let (p, b) = (pts[i as usize], pts[best as usize]);
        if p[0] > b[0] || (p[0] == b[0] && p[1] < b[1]) {
            best = i;
        }
    }
    best
}

/// O'Rourke's in-cone test: is the direction from ring vertex `cur` to `q` inside the interior
/// angle at `cur` (neighbors `prev`, `next`, counter-clockwise ring)?
fn in_cone(prev: P, cur: P, next: P, q: P) -> bool {
    if orient2d_sign(cur, next, prev) >= 0 {
        // Convex vertex.
        orient2d_sign(cur, q, prev) > 0 && orient2d_sign(q, cur, next) > 0
    } else {
        !(orient2d_sign(cur, q, next) >= 0 && orient2d_sign(cur, q, prev) >= 0)
    }
}

/// Joins `hole` (clockwise, rightmost vertex `m`) into `ring` with a two-way bridge.
fn bridge(pts: &[P], ring: &mut Vec<u32>, hole: &[u32], m: u32) {
    let mp = pts[m as usize];
    let n = ring.len();
    // Nearest edge hit by the ray from M toward +x. A counter-clockwise ring's edges seen from
    // inside going right point upward.
    let mut best: Option<(f64, usize)> = None;
    for k in 0..n {
        let a = pts[ring[k] as usize];
        let b = pts[ring[(k + 1) % n] as usize];
        if !(a[1] <= mp[1] && mp[1] <= b[1] && a[1] < b[1]) {
            continue;
        }
        let x = a[0] + (mp[1] - a[1]) * (b[0] - a[0]) / (b[1] - a[1]);
        if x >= mp[0] && best.is_none_or(|(bx, _)| x < bx) {
            best = Some((x, k));
        }
    }
    let target = match best {
        None => 0,
        Some((x, k)) => {
            let ka = k;
            let kb = (k + 1) % n;
            let (a, b) = (pts[ring[ka] as usize], pts[ring[kb] as usize]);
            let i = [x, mp[1]];
            let mut pk = if a[0] > b[0] { ka } else { kb };
            if i == a {
                pk = ka;
            } else if i == b {
                pk = kb;
            } else {
                // A reflex vertex inside triangle (M, I, P) blocks P: take the one closest in angle
                // to the ray (ties: the nearer).
                let p = pts[ring[pk] as usize];
                let (t0, t1, t2) = if orient2d_sign(mp, i, p) >= 0 {
                    (mp, i, p)
                } else {
                    (mp, p, i)
                };
                let mut best_r: Option<(f64, f64, usize)> = None;
                for r in 0..n {
                    if r == pk {
                        continue;
                    }
                    let q = pts[ring[r] as usize];
                    let prev = pts[ring[(r + n - 1) % n] as usize];
                    let next = pts[ring[(r + 1) % n] as usize];
                    let reflex = orient2d_sign(prev, q, next) <= 0;
                    if !reflex || !in_triangle_exact(q, t0, t1, t2) || q == mp {
                        continue;
                    }
                    let d = [q[0] - mp[0], q[1] - mp[1]];
                    let len = (d[0] * d[0] + d[1] * d[1]).sqrt();
                    let cos = d[0] / len;
                    if best_r.is_none_or(|(bc, bl, _)| cos > bc || (cos == bc && len < bl)) {
                        best_r = Some((cos, len, r));
                    }
                }
                if let Some((_, _, r)) = best_r {
                    pk = r;
                }
            }
            pk
        }
    };
    // A vertex index may appear twice after earlier bridges: use the copy whose cone sees M.
    let index = ring[target];
    let mut pk = target;
    for (r, &v) in ring.iter().enumerate() {
        if v == index {
            let prev = pts[ring[(r + n - 1) % n] as usize];
            let next = pts[ring[(r + 1) % n] as usize];
            if in_cone(prev, pts[v as usize], next, mp) {
                pk = r;
                break;
            }
        }
    }
    let start = hole.iter().position(|&v| v == m).unwrap_or(0);
    let mut insert: Vec<u32> = Vec::with_capacity(hole.len() + 2);
    insert.extend(hole[start..].iter().chain(&hole[..start]));
    insert.push(m);
    insert.push(ring[pk]);
    ring.splice(pk + 1..pk + 1, insert);
}

/// Clips ears from a counter-clockwise ring (indices may repeat at bridges).
fn clip_ears(pts: &[P], ring: Vec<u32>, tolerance: f64) -> Vec<[u32; 3]> {
    let n = ring.len();
    let mut out = Vec::with_capacity(n.saturating_sub(2));
    let mut prev: Vec<usize> = (0..n).map(|i| (i + n - 1) % n).collect();
    let mut next: Vec<usize> = (0..n).map(|i| (i + 1) % n).collect();
    let mut live = n;
    let mut cur = 0usize;
    let mut misses = 0usize;
    let p = |k: usize| pts[ring[k] as usize];
    while live > 3 {
        let (a, c) = (prev[cur], next[cur]);
        let ear = misses < live && is_ear(pts, &ring, &next, [a, cur, c], tolerance);
        let forced = misses >= live && (misses >= 2 * live || orient2d_sign(p(a), p(cur), p(c)) >= 0);
        if ear || forced {
            out.push([ring[a], ring[cur], ring[c]]);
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
    out.push([ring[a], ring[cur], ring[c]]);
    out
}

fn is_ear(pts: &[P], ring: &[u32], next: &[usize], [a, b, c]: [usize; 3], tolerance: f64) -> bool {
    let (pa, pb, pc) = (
        pts[ring[a] as usize],
        pts[ring[b] as usize],
        pts[ring[c] as usize],
    );
    if orient2d_sign(pa, pb, pc) <= 0 {
        return false;
    }
    let skip = [ring[a], ring[b], ring[c]];
    let mut k = next[c];
    while k != a {
        let v = ring[k];
        let q = pts[v as usize];
        if !skip.contains(&v)
            && q != pa
            && q != pb
            && q != pc
            && in_triangle_tolerant(q, pa, pb, pc, tolerance)
        {
            return false;
        }
        k = next[k];
    }
    true
}

// ---------------------------------------------------------------------------------------------
// O(n log n) sweep-line Y-monotone decomposition and triangulation (de Berg et al., Ch. 3)
// ---------------------------------------------------------------------------------------------

/// Strict top-to-bottom sweep order: larger `y` first, then smaller `x`, then smaller index.
fn cmp_sweep(pts: &[P], u: u32, v: u32) -> Ordering {
    let (pu, pv) = (pts[u as usize], pts[v as usize]);
    pv[1]
        .total_cmp(&pu[1])
        .then_with(|| pu[0].total_cmp(&pv[0]))
        .then_with(|| u.cmp(&v))
}

fn is_above(pts: &[P], u: u32, v: u32) -> bool {
    cmp_sweep(pts, u, v) == Ordering::Less
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum VertexKind {
    Start,
    End,
    Split,
    Merge,
    RegularLeft,
    RegularRight,
}

#[derive(Clone, Copy)]
struct SweepEdge {
    top: u32,
    bot: u32,
    helper: u32,
    helper_is_merge: bool,
}

const NIL: usize = usize::MAX;

struct AvlNode {
    edge_id: usize,
    left: usize,
    right: usize,
    parent: usize,
    height: i32,
}

/// Arena-backed AVL tree storing active downward edges ordered left-to-right at the current sweep
/// line, with O(log n) deletion by stored node handle (no geometric lookup needed on delete).
struct SweepStatus {
    nodes: Vec<AvlNode>,
    root: usize,
}

impl SweepStatus {
    fn new(cap: usize) -> Self {
        Self {
            nodes: Vec::with_capacity(cap),
            root: NIL,
        }
    }

    fn height(&self, idx: usize) -> i32 {
        if idx == NIL { 0 } else { self.nodes[idx].height }
    }

    fn update_height(&mut self, idx: usize) {
        let lh = self.height(self.nodes[idx].left);
        let rh = self.height(self.nodes[idx].right);
        self.nodes[idx].height = 1 + lh.max(rh);
    }

    fn balance(&self, idx: usize) -> i32 {
        self.height(self.nodes[idx].left) - self.height(self.nodes[idx].right)
    }

    fn rotate_left(&mut self, x: usize) -> usize {
        let y = self.nodes[x].right;
        let b = self.nodes[y].left;
        let p = self.nodes[x].parent;
        self.nodes[y].left = x;
        self.nodes[x].parent = y;
        self.nodes[x].right = b;
        if b != NIL {
            self.nodes[b].parent = x;
        }
        self.nodes[y].parent = p;
        if p == NIL {
            self.root = y;
        } else if self.nodes[p].left == x {
            self.nodes[p].left = y;
        } else {
            self.nodes[p].right = y;
        }
        self.update_height(x);
        self.update_height(y);
        y
    }

    fn rotate_right(&mut self, y: usize) -> usize {
        let x = self.nodes[y].left;
        let b = self.nodes[x].right;
        let p = self.nodes[y].parent;
        self.nodes[x].right = y;
        self.nodes[y].parent = x;
        self.nodes[y].left = b;
        if b != NIL {
            self.nodes[b].parent = y;
        }
        self.nodes[x].parent = p;
        if p == NIL {
            self.root = x;
        } else if self.nodes[p].left == y {
            self.nodes[p].left = x;
        } else {
            self.nodes[p].right = x;
        }
        self.update_height(y);
        self.update_height(x);
        x
    }

    fn rebalance_up(&mut self, mut cur: usize) {
        while cur != NIL {
            self.update_height(cur);
            let bal = self.balance(cur);
            if bal > 1 {
                let left = self.nodes[cur].left;
                if self.balance(left) < 0 {
                    self.rotate_left(left);
                }
                cur = self.rotate_right(cur);
            } else if bal < -1 {
                let right = self.nodes[cur].right;
                if self.balance(right) > 0 {
                    self.rotate_right(right);
                }
                cur = self.rotate_left(cur);
            }
            cur = self.nodes[cur].parent;
        }
    }

    /// Inserts `edge_id` (whose top vertex is the current sweep vertex) and returns its node handle.
    fn insert(&mut self, edge_id: usize, edges: &[SweepEdge], pts: &[P]) -> usize {
        let idx = self.nodes.len();
        self.nodes.push(AvlNode {
            edge_id,
            left: NIL,
            right: NIL,
            parent: NIL,
            height: 1,
        });
        if self.root == NIL {
            self.root = idx;
            return idx;
        }
        let new_edge = edges[edge_id];
        let mut cur = self.root;
        loop {
            let cur_edge = edges[self.nodes[cur].edge_id];
            let ord = cmp_new_edge_against_active(new_edge, edge_id, cur_edge, self.nodes[cur].edge_id, pts);
            if ord == Ordering::Less {
                let next = self.nodes[cur].left;
                if next == NIL {
                    self.nodes[cur].left = idx;
                    self.nodes[idx].parent = cur;
                    break;
                }
                cur = next;
            } else {
                let next = self.nodes[cur].right;
                if next == NIL {
                    self.nodes[cur].right = idx;
                    self.nodes[idx].parent = cur;
                    break;
                }
                cur = next;
            }
        }
        self.rebalance_up(cur);
        idx
    }

    /// Removes node `z` from the tree in O(log n) using its stored handle.
    fn remove(&mut self, z: usize) {
        if z == NIL {
            return;
        }
        let target = if self.nodes[z].left != NIL && self.nodes[z].right != NIL {
            // Find in-order successor of z (minimum in right subtree) and swap their payloads
            // by relinking the successor node into z's spot, preserving all other node handles.
            let mut s = self.nodes[z].right;
            while self.nodes[s].left != NIL {
                s = self.nodes[s].left;
            }
            // Detach s from its current position, then replace z with s.
            let s_right = self.nodes[s].right;
            let s_parent = self.nodes[s].parent;
            let rebal_start = if s_parent == z {
                s
            } else {
                self.nodes[s_parent].left = s_right;
                if s_right != NIL {
                    self.nodes[s_right].parent = s_parent;
                }
                let zr = self.nodes[z].right;
                self.nodes[s].right = zr;
                self.nodes[zr].parent = s;
                s_parent
            };
            let zl = self.nodes[z].left;
            let zp = self.nodes[z].parent;
            self.nodes[s].left = zl;
            self.nodes[zl].parent = s;
            self.nodes[s].parent = zp;
            if zp == NIL {
                self.root = s;
            } else if self.nodes[zp].left == z {
                self.nodes[zp].left = s;
            } else {
                self.nodes[zp].right = s;
            }
            self.nodes[z].left = NIL;
            self.nodes[z].right = NIL;
            self.nodes[z].parent = NIL;
            self.rebalance_up(rebal_start);
            return;
        } else {
            z
        };
        let child = if self.nodes[target].left != NIL {
            self.nodes[target].left
        } else {
            self.nodes[target].right
        };
        let parent = self.nodes[target].parent;
        if child != NIL {
            self.nodes[child].parent = parent;
        }
        if parent == NIL {
            self.root = child;
        } else if self.nodes[parent].left == target {
            self.nodes[parent].left = child;
        } else {
            self.nodes[parent].right = child;
        }
        self.nodes[target].left = NIL;
        self.nodes[target].right = NIL;
        self.nodes[target].parent = NIL;
        self.rebalance_up(parent);
    }

    /// Finds the rightmost active edge strictly to the left of vertex `v`.
    fn find_left_of(&self, v: u32, edges: &[SweepEdge], pts: &[P]) -> Option<usize> {
        let pv = pts[v as usize];
        let mut cur = self.root;
        let mut best = None;
        while cur != NIL {
            let eid = self.nodes[cur].edge_id;
            let e = edges[eid];
            if edge_is_left_of_point(e, pv, pts) {
                best = Some(eid);
                cur = self.nodes[cur].right;
            } else {
                cur = self.nodes[cur].left;
            }
        }
        best
    }
}

/// Returns `true` when active downward edge `e = (top -> bot)` lies strictly to the left of `q`
/// at `q`'s sweep height.
fn edge_is_left_of_point(e: SweepEdge, q: P, pts: &[P]) -> bool {
    let a = pts[e.top as usize];
    let b = pts[e.bot as usize];
    if a[1] > b[1] {
        orient2d_sign(a, b, q) > 0
    } else {
        // Horizontal edge: top.x < bot.x, active only at sweep_y == a[1].
        b[0] <= q[0]
    }
}

/// Compares a newly inserted edge `new_e` (starting at current sweep vertex `new_e.top`) against
/// an already-active edge `old_e` at `sweep_y = new_e.top.y`.
fn cmp_new_edge_against_active(
    new_e: SweepEdge,
    new_id: usize,
    old_e: SweepEdge,
    old_id: usize,
    pts: &[P],
) -> Ordering {
    let a = pts[old_e.top as usize];
    let b = pts[old_e.bot as usize];
    let v = pts[new_e.top as usize];
    let nb = pts[new_e.bot as usize];
    if a[1] > b[1] {
        match orient2d_sign(a, b, v) {
            1 => Ordering::Greater,
            -1 => Ordering::Less,
            _ => match orient2d_sign(a, b, nb) {
                1 => Ordering::Greater,
                -1 => Ordering::Less,
                _ => new_id.cmp(&old_id),
            },
        }
    } else {
        // Horizontal old edge at the same y: compare x of new top against old bot, then slope.
        match v[0].total_cmp(&a[0]) {
            Ordering::Equal => match orient2d_sign(a, b, nb) {
                1 => Ordering::Greater,
                -1 => Ordering::Less,
                _ => new_id.cmp(&old_id),
            },
            ord => ord,
        }
    }
}

/// Exact CCW angular comparison of two outgoing rays `o -> a` and `o -> b` around origin `o`.
fn cmp_ray_ccw(o: P, a: P, b: P) -> Ordering {
    let ha = (a[1] < o[1]) || (a[1] == o[1] && a[0] < o[0]);
    let hb = (b[1] < o[1]) || (b[1] == o[1] && b[0] < o[0]);
    match ha.cmp(&hb) {
        Ordering::Equal => match orient2d_sign(o, a, b) {
            1 => Ordering::Less,
            -1 => Ordering::Greater,
            _ => {
                // Collinear in the same direction: shorter first.
                let da = (a[0] - o[0]) * (a[0] - o[0]) + (a[1] - o[1]) * (a[1] - o[1]);
                let db = (b[0] - o[0]) * (b[0] - o[0]) + (b[1] - o[1]) * (b[1] - o[1]);
                da.total_cmp(&db)
            }
        },
        ord => ord,
    }
}

/// O(n log n) sweep-line monotone triangulation of a simple polygon with holes.
/// Returns `None` only if the input is topologically invalid (e.g., self-intersecting), so the
/// caller can fall back safely.
pub(crate) fn triangulate_monotone(pts: &[P], rings: &[Vec<u32>]) -> Option<Vec<[u32; 3]>> {
    let n = pts.len();
    if n < 3 {
        return Some(Vec::new());
    }
    let mut prev_v = vec![0u32; n];
    let mut next_v = vec![0u32; n];
    let mut edges: Vec<SweepEdge> = vec![
        SweepEdge {
            top: 0,
            bot: 0,
            helper: 0,
            helper_is_merge: false,
        };
        n
    ];
    for ring in rings {
        let m = ring.len();
        for i in 0..m {
            let p = ring[(i + m - 1) % m];
            let v = ring[i];
            let q = ring[(i + 1) % m];
            prev_v[v as usize] = p;
            next_v[v as usize] = q;
            edges[v as usize] = SweepEdge {
                top: v,
                bot: q,
                helper: v,
                helper_is_merge: false,
            };
        }
    }

    let mut kinds = vec![VertexKind::RegularLeft; n];
    for v in 0..n as u32 {
        let p = prev_v[v as usize];
        let q = next_v[v as usize];
        let p_above = is_above(pts, p, v);
        let q_above = is_above(pts, q, v);
        let turn = orient2d_sign(pts[p as usize], pts[v as usize], pts[q as usize]);
        kinds[v as usize] = match (p_above, q_above) {
            (false, false) => {
                if turn >= 0 {
                    VertexKind::Start
                } else {
                    VertexKind::Split
                }
            }
            (true, true) => {
                if turn >= 0 {
                    VertexKind::End
                } else {
                    VertexKind::Merge
                }
            }
            (true, false) => VertexKind::RegularLeft,
            (false, true) => VertexKind::RegularRight,
        };
    }

    let mut order: Vec<u32> = (0..n as u32).collect();
    order.sort_by(|&a, &b| cmp_sweep(pts, a, b));

    let mut status = SweepStatus::new(n);
    let mut edge_node = vec![NIL; n];
    let mut diagonals: Vec<(u32, u32)> = Vec::new();

    for &v in &order {
        let vi = v as usize;
        let e_prev = prev_v[vi] as usize;
        let e_next = vi;
        match kinds[vi] {
            VertexKind::Start => {
                edges[e_next].helper = v;
                edges[e_next].helper_is_merge = false;
                edge_node[e_next] = status.insert(e_next, &edges, pts);
            }
            VertexKind::End => {
                if edges[e_prev].helper_is_merge {
                    diagonals.push((v, edges[e_prev].helper));
                }
                status.remove(edge_node[e_prev]);
                edge_node[e_prev] = NIL;
            }
            VertexKind::Split => {
                let left = status.find_left_of(v, &edges, pts)?;
                diagonals.push((v, edges[left].helper));
                edges[left].helper = v;
                edges[left].helper_is_merge = false;
                edges[e_next].helper = v;
                edges[e_next].helper_is_merge = false;
                edge_node[e_next] = status.insert(e_next, &edges, pts);
            }
            VertexKind::Merge => {
                if edges[e_prev].helper_is_merge {
                    diagonals.push((v, edges[e_prev].helper));
                }
                status.remove(edge_node[e_prev]);
                edge_node[e_prev] = NIL;
                let left = status.find_left_of(v, &edges, pts)?;
                if edges[left].helper_is_merge {
                    diagonals.push((v, edges[left].helper));
                }
                edges[left].helper = v;
                edges[left].helper_is_merge = true;
            }
            VertexKind::RegularLeft => {
                if edges[e_prev].helper_is_merge {
                    diagonals.push((v, edges[e_prev].helper));
                }
                status.remove(edge_node[e_prev]);
                edge_node[e_prev] = NIL;
                edges[e_next].helper = v;
                edges[e_next].helper_is_merge = false;
                edge_node[e_next] = status.insert(e_next, &edges, pts);
            }
            VertexKind::RegularRight => {
                let left = status.find_left_of(v, &edges, pts)?;
                if edges[left].helper_is_merge {
                    diagonals.push((v, edges[left].helper));
                }
                edges[left].helper = v;
                edges[left].helper_is_merge = false;
            }
        }
    }

    // Build interior half-edges: original ring edges (interior on left) + both directions of each
    // diagonal.
    let mut half_edges: Vec<(u32, u32)> = Vec::with_capacity(n + 2 * diagonals.len());
    for ring in rings {
        let m = ring.len();
        for i in 0..m {
            half_edges.push((ring[i], ring[(i + 1) % m]));
        }
    }
    for &(u, v) in &diagonals {
        if u != v {
            half_edges.push((u, v));
            half_edges.push((v, u));
        }
    }

    // Outgoing half-edges per vertex, sorted CCW around the vertex, plus reverse-edge entries so
    // turning CW from (v -> u) lands on the exact next edge bounding the interior face on the left.
    let mut adj: Vec<Vec<(u32, usize, bool)>> = vec![Vec::new(); n];
    for (he_idx, &(u, v)) in half_edges.iter().enumerate() {
        adj[u as usize].push((v, he_idx, true)); // outgoing
        adj[v as usize].push((u, he_idx, false)); // incoming reverse ray
    }
    for (v, list) in adj.iter_mut().enumerate() {
        let ov = pts[v];
        // Sort by CCW ray angle; at identical direction (twin half-edges of a diagonal), place
        // outgoing before incoming so stepping CW from an incoming ray picks the next edge, not
        // its own twin unless degree is 1.
        list.sort_by(|a, b| {
            cmp_ray_ccw(ov, pts[a.0 as usize], pts[b.0 as usize])
                .then_with(|| b.2.cmp(&a.2))
                .then_with(|| a.1.cmp(&b.1))
        });
    }

    // For each half-edge `u -> v`, find `next_he` = the outgoing half-edge from `v` immediately
    // clockwise of the incoming ray `v -> u`.
    let mut next_he = vec![usize::MAX; half_edges.len()];
    for (v, list) in adj.iter().enumerate() {
        let m = list.len();
        if m == 0 {
            continue;
        }
        for (i, &(_, in_he, is_out)) in list.iter().enumerate() {
            if is_out {
                continue;
            }
            // Walk clockwise (decreasing index) to find the first outgoing half-edge that is not
            // the twin of `in_he` (same target vertex).
            let src_u = half_edges[in_he].0;
            let mut chosen = usize::MAX;
            for step in 1..=m {
                let (dst, cand_he, cand_out) = list[(i + m - step) % m];
                if cand_out && (dst != src_u || m <= 2) {
                    chosen = cand_he;
                    break;
                }
            }
            if chosen == usize::MAX {
                let _ = v;
                return None;
            }
            next_he[in_he] = chosen;
        }
    }

    let expected_tris = n + 2 * (rings.len() - 1) - 2;
    let mut tris = Vec::with_capacity(expected_tris);
    let mut visited = vec![false; half_edges.len()];
    for start in 0..half_edges.len() {
        if visited[start] {
            continue;
        }
        let mut poly: Vec<u32> = Vec::new();
        let mut cur = start;
        let mut guard = 0usize;
        while !visited[cur] {
            visited[cur] = true;
            poly.push(half_edges[cur].0);
            cur = next_he[cur];
            guard += 1;
            if cur == usize::MAX || guard > half_edges.len() {
                return None;
            }
        }
        if cur != start || poly.len() < 3 {
            return None;
        }
        triangulate_single_monotone(pts, &poly, &mut tris);
    }

    if tris.len() != expected_tris {
        return None;
    }
    Some(tris)
}

/// Linear-time triangulation of one CCW Y-monotone polygon (de Berg et al., § 3.3).
fn triangulate_single_monotone(pts: &[P], poly: &[u32], out: &mut Vec<[u32; 3]>) {
    let k = poly.len();
    if k == 3 {
        out.push([poly[0], poly[1], poly[2]]);
        return;
    }
    let mut top = 0usize;
    let mut bot = 0usize;
    for i in 1..k {
        if is_above(pts, poly[i], poly[top]) {
            top = i;
        }
        if is_above(pts, poly[bot], poly[i]) {
            bot = i;
        }
    }
    // Left chain: forward (CCW) from top to bot (exclusive of bot).
    // Right chain: backward (CW) from top to bot (exclusive of top and bot).
    let mut left_chain: Vec<u32> = Vec::new();
    let mut i = top;
    while i != bot {
        left_chain.push(poly[i]);
        i = (i + 1) % k;
    }
    let mut right_chain: Vec<u32> = Vec::new();
    let mut j = (top + k - 1) % k;
    while j != bot {
        right_chain.push(poly[j]);
        j = (j + k - 1) % k;
    }
    // Merge left and right chains into top-to-bottom order; tag `true` = left chain.
    let mut sorted: Vec<(u32, bool)> = Vec::with_capacity(k);
    let (mut li, mut ri) = (0usize, 0usize);
    while li < left_chain.len() && ri < right_chain.len() {
        if is_above(pts, left_chain[li], right_chain[ri]) {
            sorted.push((left_chain[li], true));
            li += 1;
        } else {
            sorted.push((right_chain[ri], false));
            ri += 1;
        }
    }
    while li < left_chain.len() {
        sorted.push((left_chain[li], true));
        li += 1;
    }
    while ri < right_chain.len() {
        sorted.push((right_chain[ri], false));
        ri += 1;
    }
    sorted.push((poly[bot], true));

    let mut stack: Vec<(u32, bool)> = Vec::with_capacity(k);
    stack.push(sorted[0]);
    stack.push(sorted[1]);

    for &(u, u_left) in &sorted[2..k - 1] {
        let prev_top = stack[stack.len() - 1];
        if u_left != prev_top.1 {
            while stack.len() > 1 {
                let (a, _) = stack.pop().unwrap_or(prev_top);
                let (b, _) = stack[stack.len() - 1];
                if u_left {
                    out.push([a, b, u]);
                } else {
                    out.push([b, a, u]);
                }
            }
            stack.pop();
            stack.push(prev_top);
            stack.push((u, u_left));
        } else {
            let mut last = stack.pop().unwrap_or(prev_top);
            while let Some(&(prev, _)) = stack.last() {
                let turn = orient2d_sign(pts[prev as usize], pts[last.0 as usize], pts[u as usize]);
                let inside = if u_left { turn > 0 } else { turn < 0 };
                if inside {
                    if u_left {
                        out.push([prev, last.0, u]);
                    } else {
                        out.push([last.0, prev, u]);
                    }
                    last = stack.pop().unwrap_or(last);
                } else {
                    break;
                }
            }
            stack.push(last);
            stack.push((u, u_left));
        }
    }

    let u_bot = sorted[k - 1].0;
    if let Some(mut last) = stack.pop() {
        while let Some(prev) = stack.pop() {
            // Orient CCW using exact orient2d; fall back to chain side on collinear 0-area triangles.
            let o = orient2d_sign(pts[prev.0 as usize], pts[last.0 as usize], pts[u_bot as usize]);
            if o > 0 || (o == 0 && last.1) {
                out.push([prev.0, last.0, u_bot]);
            } else {
                out.push([last.0, prev.0, u_bot]);
            }
            last = prev;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn area(pts: &[[f32; 2]], tris: &[[u32; 3]]) -> f64 {
        tris.iter()
            .map(|t| {
                let [a, b, c] = t.map(|i| pts[i as usize].map(f64::from));
                cross(a, b, c) / 2.0
            })
            .sum()
    }

    #[test]
    fn a_square_is_two_counter_clockwise_triangles_either_winding() {
        let sq = [[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]];
        let t = triangulate(&sq, &[]).expect("square");
        assert_eq!(t.len(), 2);
        assert_eq!(area(&sq, &t), 1.0);
        let mut cw = sq;
        cw.reverse();
        let t = triangulate(&cw, &[]).expect("clockwise square");
        assert_eq!(area(&cw, &t), 1.0);
    }

    #[test]
    fn a_concave_l_and_a_square_with_a_hole_cover_their_area() {
        let l = [
            [0.0, 0.0],
            [2.0, 0.0],
            [2.0, 1.0],
            [1.0, 1.0],
            [1.0, 2.0],
            [0.0, 2.0],
        ];
        let t = triangulate(&l, &[]).expect("L");
        assert_eq!(t.len(), 4);
        assert_eq!(area(&l, &t), 3.0);
        let outer = vec![[0.0, 0.0], [4.0, 0.0], [4.0, 4.0], [0.0, 4.0]];
        let hole = vec![[1.0, 1.0], [3.0, 1.0], [3.0, 3.0], [1.0, 3.0]];
        let t = triangulate(&outer, std::slice::from_ref(&hole)).expect("frame");
        // n + 2h - 2 triangles for n total vertices and h holes.
        assert_eq!(t.len(), 8 + 2 - 2);
        let all: Vec<[f32; 2]> = outer.iter().chain(&hole).copied().collect();
        assert_eq!(area(&all, &t), 12.0);
        assert!(t.iter().all(|t| {
            let [a, b, c] = t.map(|i| all[i as usize].map(f64::from));
            cross(a, b, c) > 0.0
        }));
    }

    #[test]
    fn two_holes_side_by_side_bridge_through_each_other() {
        let outer = vec![[0.0, 0.0], [10.0, 0.0], [10.0, 4.0], [0.0, 4.0]];
        let h1 = vec![[1.0, 1.0], [3.0, 1.0], [3.0, 3.0], [1.0, 3.0]];
        let h2 = vec![[5.0, 1.0], [7.0, 1.5], [7.0, 3.0], [5.0, 3.0]];
        let t = triangulate(&outer, &[h1.clone(), h2.clone()]).expect("two holes");
        let all: Vec<[f32; 2]> = outer.iter().chain(&h1).chain(&h2).copied().collect();
        assert_eq!(t.len(), 12 + 4 - 2);
        let expect = 40.0 - 4.0 - (2.0 * 2.0 - 0.5 * 2.0 * 0.5);
        assert!((area(&all, &t) - expect).abs() < 1e-9, "{}", area(&all, &t));
    }

    #[test]
    fn monotone_triangulator_matches_area_on_concave_and_multi_hole_polygons() {
        let outer = vec![
            [0.0f64, 0.0],
            [10.0, 0.0],
            [10.0, 6.0],
            [7.0, 6.0],
            [5.0, 4.0],
            [3.0, 6.0],
            [0.0, 6.0],
        ];
        let h1 = vec![[1.0, 1.0], [1.0, 3.0], [3.0, 3.0], [3.0, 1.0]]; // CW
        let h2 = vec![[6.0, 1.0], [6.0, 3.0], [8.5, 2.5], [8.5, 1.0]]; // CW
        let mut pts = Vec::new();
        let mut rings = Vec::new();
        for r in [&outer, &h1, &h2] {
            let base = pts.len() as u32;
            pts.extend(r.iter().copied());
            rings.push((0..r.len() as u32).map(|i| base + i).collect());
        }
        let tris = triangulate_monotone(&pts, &rings).expect("monotone");
        assert_eq!(tris.len(), pts.len() + 2 * 2 - 2);
        let got: f64 = tris
            .iter()
            .map(|t| cross(pts[t[0] as usize], pts[t[1] as usize], pts[t[2] as usize]) / 2.0)
            .sum();
        let expect = (60.0 - 4.0) - 4.0 - (2.5 * 1.5 + 0.5 * 2.5 * 0.5);
        assert!((got - expect).abs() < 1e-9, "{got} vs {expect}");
    }

    #[test]
    fn the_point_limit_counts_every_ring_together() {
        let ngon = |n: usize, r: f32| -> Vec<[f32; 2]> {
            (0..n)
                .map(|i| {
                    let (s, c) = regia_core::math::det::sin_cos(std::f32::consts::TAU * i as f32 / n as f32);
                    [r * c, r * s]
                })
                .collect()
        };
        let half = MAX_RING_POINTS / 2;
        let outer = ngon(half, 10.0);
        let hole = ngon(MAX_RING_POINTS - half + 1, 1.0);
        assert!(triangulate(&outer, &[]).is_ok());
        let err = triangulate(&outer, &[hole]).expect_err("over MAX_RING_POINTS");
        assert!(
            matches!(
                err,
                GenError::TooLarge {
                    value,
                    limit: MAX_RING_POINTS,
                    ..
                } if value == MAX_RING_POINTS + 1
            ),
            "{err:?}"
        );
    }

    #[test]
    fn bad_rings_are_errors() {
        assert!(triangulate(&[[0.0, 0.0], [1.0, 0.0]], &[]).is_err());
        assert!(triangulate(&[[0.0, 0.0], [1.0, 0.0], [2.0, 0.0]], &[]).is_err());
        assert!(triangulate(&[[0.0, 0.0], [f32::NAN, 0.0], [1.0, 1.0]], &[]).is_err());
    }
}
