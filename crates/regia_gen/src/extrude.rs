// SPDX-License-Identifier: MPL-2.0
//! Extrusion of a 2D profile (with holes) along +Z, with an optional rounded bevel on both caps.
//!
//! Method: a prism sweep (side quads between rings, triangulated caps). When no topology event
//! occurs across the bevel inset, each ring uses the miter offset `(n₁ + n₂) / (1 + n₁·n₂)` along
//! a quarter circle `(w(1 − cos θ), w sin θ)` (preserving existing byte pins). When an edge
//! collapses or contours collide/merge/split, a continuous unweighted straight-skeleton wavefront
//! (Aichholzer et al., J. UCS 1995; Felkel & Obdržálek, SCCG 1998; ADR-16564, KI-WD-042) sweeps
//! from `t = 0` to `t = w`, emitting watertight quads, collapsed edge triangles, and split-edge
//! fans across every topology event and canceling antiparallel collapsed ridges.

use std::cmp::Ordering;
use std::collections::BTreeMap;

use regia_core::math::det;

use crate::build::Builder;
use crate::exact::orient2d_sign;
use crate::triangulate::{signed_area2, triangulate};
use crate::{CpuMesh, GenError, MAX_SEGMENTS, check_vertices, finite};

/// A closed 2D outline in the XY plane with optional holes. Any winding is accepted.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Profile {
    /// The outer ring.
    pub outer: Vec<[f32; 2]>,
    /// Holes, each strictly inside the outer ring and apart from the others.
    #[serde(default)]
    pub holes: Vec<Vec<[f32; 2]>>,
}

impl Profile {
    /// A profile with no holes.
    pub fn new(outer: Vec<[f32; 2]>) -> Self {
        Self {
            outer,
            holes: Vec::new(),
        }
    }

    /// Adds a hole.
    pub fn with_hole(mut self, hole: Vec<[f32; 2]>) -> Self {
        self.holes.push(hole);
        self
    }
}

/// A rounded bevel on an extrusion's cap edges.
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Bevel {
    /// Inset and height of the bevel, in profile units. `0 < width ≤ depth / 2`.
    pub width: f32,
    /// Facets along the quarter circle, `1..=MAX_SEGMENTS` (1 = a 45° chamfer).
    pub segments: u32,
}

/// Options of [`extrude`].
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ExtrudeOptions {
    /// Extrusion length along +Z (`> 0`): the back cap sits at `z = 0`, the front at `z = depth`.
    pub depth: f32,
    /// Optional bevel on the edges of both caps.
    #[serde(default)]
    pub bevel: Option<Bevel>,
}

/// One ring level of the simple-miter sweep: per-ring inset points at height `z`.
struct Level {
    z: f32,
    rings: Vec<Vec<[f32; 2]>>,
}

/// Extrudes `profile` along +Z into a closed solid.
///
/// Vertices: each side facet owns 4 vertices (flat normals, hard edges), each cap owns one vertex
/// per profile point. Without a bevel a profile with `n` points in all rings gives `6n` vertices
/// and `2n + 2(n − 2 + 2h)` triangles (`h` holes). With a bevel whose width triggers edge collapse
/// or contour merging/splitting, a straight-skeleton wavefront builds watertight bevel surfaces
/// and caps; if the bevel eliminates the entire profile, [`GenError::BevelTooWide`] is returned.
/// UVs: caps use the XY position, sides use (distance along the ring, z).
pub fn extrude(profile: &Profile, options: &ExtrudeOptions) -> Result<CpuMesh, GenError> {
    let _span = tracing::trace_span!("regia_gen::extrude").entered();
    finite("depth", &[options.depth])?;
    if options.depth <= 0.0 {
        return Err(GenError::InvalidInput("depth must be > 0".into()));
    }
    // Reorient: outer counter-clockwise, holes clockwise, so material is left of every edge.
    let mut rings: Vec<Vec<[f32; 2]>> = Vec::with_capacity(1 + profile.holes.len());
    for (r, ring) in std::iter::once(&profile.outer).chain(&profile.holes).enumerate() {
        if ring.len() < 3 {
            return Err(GenError::InvalidInput(format!(
                "ring {r} has fewer than 3 points"
            )));
        }
        finite("profile points", ring.as_flattened())?;
        let mut ring = ring.clone();
        let area = signed_area2(&ring);
        if area == 0.0 {
            return Err(GenError::InvalidInput(format!("ring {r} has zero area")));
        }
        if (r == 0) != (area > 0.0) {
            ring.reverse();
        }
        rings.push(ring);
    }

    let Some(bevel) = options.bevel else {
        return extrude_simple(&rings, options.depth, None);
    };
    finite("bevel width", &[bevel.width])?;
    if bevel.width <= 0.0 || bevel.width * 2.0 > options.depth {
        return Err(GenError::InvalidInput(
            "bevel width must be in (0, depth / 2]".into(),
        ));
    }
    if bevel.segments == 0 || bevel.segments > MAX_SEGMENTS {
        return Err(GenError::InvalidInput(format!(
            "bevel segments must be in 1..={MAX_SEGMENTS}"
        )));
    }

    // Use the exact miter fast path when no straight-skeleton topology event occurs across [0, w]
    // and every inset ring stays simple and non-overlapping (keeps byte pins bit-identical).
    if can_use_miter_fast_path(&rings, bevel.width)
        && let Ok(mesh) = extrude_simple(&rings, options.depth, Some(bevel))
    {
        return Ok(mesh);
    }

    extrude_straight_skeleton(&rings, options.depth, bevel)
}

fn extrude_simple(rings: &[Vec<[f32; 2]>], depth: f32, bevel: Option<Bevel>) -> Result<CpuMesh, GenError> {
    let total: usize = rings.iter().map(Vec::len).sum();
    let levels = levels(rings, depth, bevel)?;
    let strips = levels.len() - 1;
    check_vertices(total.saturating_mul(4 * strips + 2))?;

    let mut b = Builder::default();
    // Caps first (back, then front), then the side strips from back to front.
    let back = &levels[0];
    let front = &levels[levels.len() - 1];
    cap(&mut b, back, false)?;
    cap(&mut b, front, true)?;
    for pair in levels.windows(2) {
        let (lo, hi) = (&pair[0], &pair[1]);
        for (r, (ra, rb)) in lo.rings.iter().zip(&hi.rings).enumerate() {
            let n = ra.len();
            let mut along = 0.0f32;
            for k in 0..n {
                let k1 = (k + 1) % n;
                let (a0, a1, b0, b1) = (ra[k], ra[k1], rb[k], rb[k1]);
                let dx = rings[r][k1][0] - rings[r][k][0];
                let dy = rings[r][k1][1] - rings[r][k][1];
                let len = (dx * dx + dy * dy).sqrt();
                let (u0, u1) = (along, along + len);
                along = u1;
                b.quad(
                    [
                        [a0[0], a0[1], lo.z],
                        [a1[0], a1[1], lo.z],
                        [b1[0], b1[1], hi.z],
                        [b0[0], b0[1], hi.z],
                    ],
                    [[u0, lo.z], [u1, lo.z], [u1, hi.z], [u0, hi.z]],
                );
            }
        }
    }
    Ok(b.finish())
}

/// Quarter-circle bevel profile steps `(inset, rise)` for `j = 0..=k`, exact at both ends.
fn quarter_circle_steps(w: f32, k: u32) -> Vec<(f32, f32)> {
    (0..=k)
        .map(|j| {
            if j == 0 {
                (0.0, 0.0)
            } else if j == k {
                (w, w)
            } else {
                let theta = std::f32::consts::FRAC_PI_2 * (j as f32 / k as f32);
                let (s, c) = det::sin_cos(theta);
                (w * (1.0 - c), w * s)
            }
        })
        .collect()
}

/// The ring levels from the back cap to the front cap (simple miter path).
fn levels(rings: &[Vec<[f32; 2]>], depth: f32, bevel: Option<Bevel>) -> Result<Vec<Level>, GenError> {
    let Some(bevel) = bevel else {
        return Ok(vec![
            Level {
                z: 0.0,
                rings: rings.to_vec(),
            },
            Level {
                z: depth,
                rings: rings.to_vec(),
            },
        ]);
    };
    let w = bevel.width;
    let k = bevel.segments;
    let steps = quarter_circle_steps(w, k);
    let mut inset_rings = Vec::with_capacity(steps.len());
    for &(inset, _) in &steps {
        inset_rings.push(inset_all(rings, inset, w)?);
    }
    let mut out = Vec::with_capacity(2 * steps.len());
    for j in (0..=k as usize).rev() {
        out.push(Level {
            z: w - steps[j].1,
            rings: inset_rings[j].clone(),
        });
    }
    let wall_top = depth - w;
    if wall_top == w {
        // No straight wall: the two j = 0 levels coincide.
        out.pop();
    }
    for (j, (_, rise)) in steps.iter().enumerate() {
        out.push(Level {
            z: if j == k as usize { depth } else { wall_top + rise },
            rings: inset_rings[j].clone(),
        });
    }
    Ok(out)
}

/// Every ring moved `inset` toward the material (left of each edge).
fn inset_all(rings: &[Vec<[f32; 2]>], inset: f32, width: f32) -> Result<Vec<Vec<[f32; 2]>>, GenError> {
    if inset == 0.0 {
        return Ok(rings.to_vec());
    }
    let mut out = Vec::with_capacity(rings.len());
    for (r, ring) in rings.iter().enumerate() {
        let n = ring.len();
        // Outward (right-hand) unit normals of each edge k → k+1.
        let normals: Vec<[f32; 2]> = (0..n)
            .map(|k| {
                let a = ring[k];
                let b = ring[(k + 1) % n];
                let (dx, dy) = (b[0] - a[0], b[1] - a[1]);
                let len = (dx * dx + dy * dy).sqrt();
                if len > 0.0 {
                    [dy / len, -dx / len]
                } else {
                    [0.0, 0.0]
                }
            })
            .collect();
        let mut moved = Vec::with_capacity(n);
        for k in 0..n {
            let n1 = normals[(k + n - 1) % n];
            let n2 = normals[k];
            let denom = 1.0 + n1[0] * n2[0] + n1[1] * n2[1];
            if denom <= 1e-4 {
                return Err(GenError::BevelTooWide {
                    width,
                    ring: r,
                    edge: k,
                });
            }
            let m = [(n1[0] + n2[0]) / denom, (n1[1] + n2[1]) / denom];
            moved.push([ring[k][0] - inset * m[0], ring[k][1] - inset * m[1]]);
        }
        // No edge may turn around.
        for k in 0..n {
            let k1 = (k + 1) % n;
            let e0 = [ring[k1][0] - ring[k][0], ring[k1][1] - ring[k][1]];
            let e1 = [moved[k1][0] - moved[k][0], moved[k1][1] - moved[k][1]];
            if e0[0] * e1[0] + e0[1] * e1[1] <= 0.0 {
                return Err(GenError::BevelTooWide {
                    width,
                    ring: r,
                    edge: k,
                });
            }
        }
        out.push(moved);
    }
    Ok(out)
}

fn cap(b: &mut Builder, level: &Level, front: bool) -> Result<(), GenError> {
    let outer = &level.rings[0];
    let holes = &level.rings[1..];
    let tris = triangulate(outer, holes)?;
    let normal = if front { [0.0, 0.0, 1.0] } else { [0.0, 0.0, -1.0] };
    let base = b.mesh.positions.len() as u32;
    for p in level.rings.iter().flatten() {
        b.vertex([p[0], p[1], level.z], normal, *p);
    }
    for [i0, i1, i2] in tris {
        if front {
            b.tri(base + i0, base + i1, base + i2);
        } else {
            b.tri(base + i0, base + i2, base + i1);
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Straight-skeleton bevel wavefront (Aichholzer et al. 1995; Felkel & Obdržálek 1998; ADR-16564)
// ---------------------------------------------------------------------------------------------

type V2 = [f64; 2];

#[derive(Clone, Copy)]
struct WaveEdge {
    /// Current position at `t_cur` (`f64`, exact for event math).
    p: V2,
    /// Welded `f32` position emitted at `t_cur` so adjacent strips share identical bits.
    p32: [f32; 2],
    /// Outward unit normal of the edge leaving `p` (material lies toward `-normal`).
    normal: V2,
    /// Vertex miter velocity `dp / dt`.
    vel: V2,
    /// Texture u-coordinate at `p`.
    u: f64,
}

/// One emitted triangle of the top bevel surface (`z_rel ∈ [0, w]` measured from wall top).
#[derive(Clone, Copy)]
struct BevelTri {
    pos: [[f32; 3]; 3],
    uv: [[f32; 2]; 3],
}

fn dot2(a: V2, b: V2) -> f64 {
    a[0] * b[0] + a[1] * b[1]
}

fn sub2(a: V2, b: V2) -> V2 {
    [a[0] - b[0], a[1] - b[1]]
}

fn add2(a: V2, b: V2) -> V2 {
    [a[0] + b[0], a[1] + b[1]]
}

fn scale2(a: V2, s: f64) -> V2 {
    [a[0] * s, a[1] * s]
}

fn tangent_of(normal: V2) -> V2 {
    [-normal[1], normal[0]]
}

fn profile_scale(rings: &[Vec<[f32; 2]>]) -> f64 {
    let mut lo = [f64::INFINITY; 2];
    let mut hi = [f64::NEG_INFINITY; 2];
    for p in rings.iter().flatten() {
        lo[0] = lo[0].min(f64::from(p[0]));
        lo[1] = lo[1].min(f64::from(p[1]));
        hi[0] = hi[0].max(f64::from(p[0]));
        hi[1] = hi[1].max(f64::from(p[1]));
    }
    (hi[0] - lo[0]).max(hi[1] - lo[1]).max(1.0)
}

fn init_wavefront(rings: &[Vec<[f32; 2]>], width: f32) -> Result<Vec<Vec<WaveEdge>>, GenError> {
    let mut out = Vec::with_capacity(rings.len());
    for (r, ring) in rings.iter().enumerate() {
        let n = ring.len();
        let mut normals = Vec::with_capacity(n);
        let mut u_vals = Vec::with_capacity(n);
        let mut along = 0.0f64;
        for k in 0..n {
            u_vals.push(along);
            let a = ring[k].map(f64::from);
            let b = ring[(k + 1) % n].map(f64::from);
            let dx = b[0] - a[0];
            let dy = b[1] - a[1];
            let len = (dx * dx + dy * dy).sqrt();
            along += len;
            if len <= 0.0 {
                return Err(GenError::InvalidInput(format!(
                    "ring {r} has a zero-length edge at {k}"
                )));
            }
            normals.push([dy / len, -dx / len]);
        }
        let mut w_ring = Vec::with_capacity(n);
        for k in 0..n {
            let n1 = normals[(k + n - 1) % n];
            let n2 = normals[k];
            let denom = 1.0 + dot2(n1, n2);
            if denom <= 1e-8 {
                return Err(GenError::BevelTooWide {
                    width,
                    ring: r,
                    edge: k,
                });
            }
            let vel = [-(n1[0] + n2[0]) / denom, -(n1[1] + n2[1]) / denom];
            w_ring.push(WaveEdge {
                p: ring[k].map(f64::from),
                p32: ring[k],
                normal: n2,
                vel,
                u: u_vals[k],
            });
        }
        out.push(w_ring);
    }
    Ok(out)
}

/// Returns `true` when no straight-skeleton topology event occurs anywhere in `(0, width]`.
fn can_use_miter_fast_path(rings: &[Vec<[f32; 2]>], width: f32) -> bool {
    let Ok(wave) = init_wavefront(rings, width) else {
        return false;
    };
    let scale = profile_scale(rings);
    let w = f64::from(width);
    let time_eps = 1e-7 * scale;
    // Any event at or before `w + time_eps` requires the straight-skeleton path.
    next_event_dt(&wave, w + time_eps, scale).is_none()
}

/// Earliest straight-skeleton event time `dt` in `[0, dt_limit]` across all active wavefront
/// rings (edge collapses, reflex/vertex-to-edge split collisions, and antiparallel collisions).
fn next_event_dt(wave: &[Vec<WaveEdge>], dt_limit: f64, scale: f64) -> Option<f64> {
    let eps = 1e-9 * scale;
    let mut best: Option<f64> = None;
    // 1. Edge-collapse events.
    for ring in wave {
        let n = ring.len();
        for i in 0..n {
            let j = (i + 1) % n;
            let t_dir = tangent_of(ring[i].normal);
            let len = dot2(sub2(ring[j].p, ring[i].p), t_dir);
            let dlen = dot2(sub2(ring[j].vel, ring[i].vel), t_dir);
            let cand = if len <= eps {
                Some(0.0)
            } else if dlen < -1e-12 {
                Some(-len / dlen)
            } else {
                None
            };
            if let Some(dt) = cand
                && dt >= 0.0
                && dt <= dt_limit
                && best.is_none_or(|b| dt < b)
            {
                best = Some(dt);
            }
        }
    }

    // 2. Vertex-to-non-adjacent-edge collisions (split events, hole merges, parallel ridges).
    for (r1, ring1) in wave.iter().enumerate() {
        for (i, v) in ring1.iter().enumerate() {
            for (r2, ring2) in wave.iter().enumerate() {
                let n2 = ring2.len();
                for j in 0..n2 {
                    if r1 == r2 && (j == i || (j + 1) % n2 == i) {
                        continue;
                    }
                    let e_a = &ring2[j];
                    let e_b = &ring2[(j + 1) % n2];
                    let inward = [-e_a.normal[0], -e_a.normal[1]];
                    let d0 = dot2(sub2(v.p, e_a.p), inward);
                    let rate = 1.0 - dot2(v.vel, inward);
                    if d0 < -eps || rate <= 1e-12 {
                        continue;
                    }
                    let dt = (d0 / rate).max(0.0);
                    let cur_cap = best.map_or(dt_limit, |b| b + eps).min(dt_limit);
                    if dt > cur_cap {
                        continue;
                    }
                    // Verify the hit point lies on the moving segment [A(dt), B(dt)].
                    let x = add2(v.p, scale2(v.vel, dt));
                    let a_dt = add2(e_a.p, scale2(e_a.vel, dt));
                    let b_dt = add2(e_b.p, scale2(e_b.vel, dt));
                    let t_dir = tangent_of(e_a.normal);
                    let sa = dot2(a_dt, t_dir);
                    let sb = dot2(b_dt, t_dir);
                    let sx = dot2(x, t_dir);
                    if sb >= sa - eps
                        && sx >= sa - eps
                        && sx <= sb + eps
                        && dt >= 0.0
                        && dt <= dt_limit
                        && best.is_none_or(|b| dt < b)
                    {
                        best = Some(dt);
                    }
                }
            }
        }
    }
    best
}

fn rise_at(t: f64, w: f64, steps: &[(f32, f32)]) -> f32 {
    for &(st, sr) in steps {
        if (t - f64::from(st)).abs() <= 1e-12 * w.max(1.0) {
            return sr;
        }
    }
    ((t * (2.0 * w - t)).max(0.0).sqrt()) as f32
}

/// Exact CCW angular comparison of two outgoing rays `o -> a` and `o -> b` in `f64`.
fn cmp_ray_ccw(o: V2, a: V2, b: V2) -> Ordering {
    let ha = (a[1] < o[1]) || (a[1] == o[1] && a[0] < o[0]);
    let hb = (b[1] < o[1]) || (b[1] == o[1] && b[0] < o[0]);
    match ha.cmp(&hb) {
        Ordering::Equal => match orient2d_sign(o, a, b) {
            1 => Ordering::Less,
            -1 => Ordering::Greater,
            _ => {
                let da = dot2(sub2(a, o), sub2(a, o));
                let db = dot2(sub2(b, o), sub2(b, o));
                da.total_cmp(&db)
            }
        },
        ord => ord,
    }
}

/// Even-odd point-in-polygon test in `f64`.
fn contains_f64(ring: &[V2], q: V2) -> bool {
    let mut inside = false;
    let n = ring.len();
    for k in 0..n {
        let (a, b) = (ring[k], ring[(k + 1) % n]);
        if (a[1] > q[1]) != (b[1] > q[1]) {
            let x = a[0] + (q[1] - a[1]) * (b[0] - a[0]) / (b[1] - a[1]);
            if q[0] < x {
                inside = !inside;
            }
        }
    }
    inside
}

fn signed_area2_f64(pts: &[V2]) -> f64 {
    let n = pts.len();
    (0..n)
        .map(|i| {
            let a = pts[i];
            let b = pts[(i + 1) % n];
            a[0] * b[1] - b[0] * a[1]
        })
        .sum()
}

fn extrude_straight_skeleton(rings: &[Vec<[f32; 2]>], depth: f32, bevel: Bevel) -> Result<CpuMesh, GenError> {
    let w = bevel.width;
    let w64 = f64::from(w);
    let scale = profile_scale(rings);
    let weld_eps = 1e-6 * scale;
    let time_eps = 1e-9 * scale;
    let total_in: usize = rings.iter().map(Vec::len).sum();
    let max_events = total_in.saturating_mul(8).saturating_add(1024);

    let steps = quarter_circle_steps(w, bevel.segments);
    let mut wave = init_wavefront(rings, w)?;
    let mut bevel_tris: Vec<BevelTri> = Vec::new();

    let mut t_cur = 0.0f64;
    let mut next_step_idx = 1usize;
    let mut event_count = 0usize;

    while next_step_idx < steps.len() {
        let step_t = f64::from(steps[next_step_idx].0);
        let dt_to_step = (step_t - t_cur).max(0.0);
        let ev = next_event_dt(&wave, dt_to_step, scale);
        let (t_next, is_event) = match ev {
            Some(dt) if dt < dt_to_step - time_eps => (t_cur + dt, true),
            Some(_) => (step_t, true),
            None => (step_t, false),
        };
        let dt = t_next - t_cur;
        let z_lo = rise_at(t_cur, w64, &steps);
        let z_hi = rise_at(t_next, w64, &steps);

        // Advance every active vertex to `t_next` and canonically weld coincident positions.
        let mut welded_pts: Vec<V2> = Vec::new();
        let mut welded_p32: Vec<[f32; 2]> = Vec::new();
        let mut weld = |p: V2| -> usize {
            for (id, &rep) in welded_pts.iter().enumerate() {
                let d = sub2(rep, p);
                if dot2(d, d) <= weld_eps * weld_eps {
                    return id;
                }
            }
            let id = welded_pts.len();
            welded_pts.push(p);
            welded_p32.push([p[0] as f32, p[1] as f32]);
            id
        };

        let mut hi_ids: Vec<Vec<usize>> = Vec::with_capacity(wave.len());
        for ring in &wave {
            let mut ids = Vec::with_capacity(ring.len());
            for e in ring {
                let p_hi = add2(e.p, scale2(e.vel, dt));
                ids.push(weld(p_hi));
            }
            hi_ids.push(ids);
        }

        // For every active edge (u -> v), find any other welded vertex lying strictly inside
        // segment [p_hi(u), p_hi(v)] (from split events or colliding parallel edges).
        struct SubEdge {
            a: usize,
            b: usize,
            normal: V2,
            u_a: f64,
        }
        let mut next_edges: Vec<SubEdge> = Vec::new();

        for (r, ring) in wave.iter().enumerate() {
            let n = ring.len();
            for i in 0..n {
                let j = (i + 1) % n;
                let ea = &ring[i];
                let eb = &ring[j];
                let u_lo = ea.p32;
                let v_lo = eb.p32;
                let id_a = hi_ids[r][i];
                let id_b = hi_ids[r][j];
                let u_a = ea.u;
                let u_b = if j == 0 {
                    ea.u + dot2(sub2(eb.p, ea.p), tangent_of(ea.normal)).max(0.0)
                } else {
                    eb.u
                };

                if id_a == id_b {
                    // Edge collapsed to a point at `t_next`: emit one triangle closing it.
                    let w0 = welded_p32[id_a];
                    bevel_tris.push(BevelTri {
                        pos: [
                            [u_lo[0], u_lo[1], z_lo],
                            [v_lo[0], v_lo[1], z_lo],
                            [w0[0], w0[1], z_hi],
                        ],
                        uv: [
                            [u_a as f32, z_lo],
                            [u_b as f32, z_lo],
                            [((u_a + u_b) * 0.5) as f32, z_hi],
                        ],
                    });
                    continue;
                }

                let pa = welded_pts[id_a];
                let pb = welded_pts[id_b];
                let d_ab = sub2(pb, pa);
                let len2 = dot2(d_ab, d_ab);
                let len = len2.sqrt();
                let mut splits: Vec<(f64, usize)> = Vec::new();
                if is_event && len > weld_eps {
                    for (vid, &pv) in welded_pts.iter().enumerate() {
                        if vid == id_a || vid == id_b {
                            continue;
                        }
                        let t_param = dot2(sub2(pv, pa), d_ab) / len2;
                        if t_param * len <= weld_eps || (1.0 - t_param) * len <= weld_eps {
                            continue;
                        }
                        let proj = add2(pa, scale2(d_ab, t_param));
                        let off = sub2(pv, proj);
                        if dot2(off, off) <= weld_eps * weld_eps {
                            splits.push((t_param, vid));
                        }
                    }
                    splits.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
                }

                // Chain of top vertices from id_a to id_b.
                let mut chain: Vec<(f64, usize)> = Vec::with_capacity(splits.len() + 2);
                chain.push((0.0, id_a));
                chain.extend(splits);
                chain.push((1.0, id_b));

                if chain.len() == 2 {
                    // Standard unsplit quad: emit two triangles matching Builder::quad's diagonal.
                    let w0 = welded_p32[id_a];
                    let w1 = welded_p32[id_b];
                    bevel_tris.push(BevelTri {
                        pos: [
                            [u_lo[0], u_lo[1], z_lo],
                            [v_lo[0], v_lo[1], z_lo],
                            [w1[0], w1[1], z_hi],
                        ],
                        uv: [[u_a as f32, z_lo], [u_b as f32, z_lo], [u_b as f32, z_hi]],
                    });
                    bevel_tris.push(BevelTri {
                        pos: [
                            [u_lo[0], u_lo[1], z_lo],
                            [w1[0], w1[1], z_hi],
                            [w0[0], w0[1], z_hi],
                        ],
                        uv: [[u_a as f32, z_lo], [u_b as f32, z_hi], [u_a as f32, z_hi]],
                    });
                } else {
                    // Watertight fan from u_lo to (v_lo, w_m, w_{m-1}, ..., w_0).
                    let last = chain[chain.len() - 1];
                    let wm = welded_p32[last.1];
                    bevel_tris.push(BevelTri {
                        pos: [
                            [u_lo[0], u_lo[1], z_lo],
                            [v_lo[0], v_lo[1], z_lo],
                            [wm[0], wm[1], z_hi],
                        ],
                        uv: [[u_a as f32, z_lo], [u_b as f32, z_lo], [u_b as f32, z_hi]],
                    });
                    for s in (1..chain.len()).rev() {
                        let (ts, vs) = chain[s];
                        let (tp, vp) = chain[s - 1];
                        let ws = welded_p32[vs];
                        let wp = welded_p32[vp];
                        let us = u_a + (u_b - u_a) * ts;
                        let up = u_a + (u_b - u_a) * tp;
                        bevel_tris.push(BevelTri {
                            pos: [
                                [u_lo[0], u_lo[1], z_lo],
                                [ws[0], ws[1], z_hi],
                                [wp[0], wp[1], z_hi],
                            ],
                            uv: [[u_a as f32, z_lo], [us as f32, z_hi], [up as f32, z_hi]],
                        });
                    }
                }

                for pair in chain.windows(2) {
                    let (t0, a) = pair[0];
                    let (_, b) = pair[1];
                    if a != b {
                        next_edges.push(SubEdge {
                            a,
                            b,
                            normal: ea.normal,
                            u_a: u_a + (u_b - u_a) * t0,
                        });
                    }
                }
            }
        }

        // Check vertex budget as we go.
        check_vertices(bevel_tris.len().saturating_mul(6))?;

        // Update wavefront topology at `t_next`.
        if is_event {
            event_count += 1;
            if event_count > max_events {
                return Err(GenError::TooLarge {
                    what: "bevel skeleton events",
                    value: event_count,
                    limit: max_events,
                });
            }
            // Cancel antiparallel edge pairs (collapsed ridges whose panels already pair up).
            let mut active: Vec<bool> = vec![true; next_edges.len()];
            let mut buckets: BTreeMap<(usize, usize), Vec<usize>> = BTreeMap::new();
            for (idx, se) in next_edges.iter().enumerate() {
                if let Some(rev_list) = buckets.get_mut(&(se.b, se.a))
                    && let Some(rev_idx) = rev_list.pop()
                {
                    active[rev_idx] = false;
                    active[idx] = false;
                    continue;
                }
                buckets.entry((se.a, se.b)).or_default().push(idx);
            }
            let surviving: Vec<&SubEdge> = next_edges
                .iter()
                .enumerate()
                .filter(|&(i, _)| active[i])
                .map(|(_, se)| se)
                .collect();

            if surviving.is_empty() {
                return Err(GenError::BevelTooWide {
                    width: w,
                    ring: 0,
                    edge: 0,
                });
            }

            // Re-chain surviving directed edges by exact CW material-sector turns at every vertex.
            let mut adj: BTreeMap<usize, Vec<(usize, usize, bool)>> = BTreeMap::new();
            for (ei, se) in surviving.iter().enumerate() {
                adj.entry(se.a).or_default().push((se.b, ei, true));
                adj.entry(se.b).or_default().push((se.a, ei, false));
            }
            for (&vid, list) in &mut adj {
                let ov = welded_pts[vid];
                list.sort_by(|x, y| {
                    cmp_ray_ccw(ov, welded_pts[x.0], welded_pts[y.0])
                        .then_with(|| y.2.cmp(&x.2))
                        .then_with(|| x.1.cmp(&y.1))
                });
            }
            let mut next_edge_idx = vec![usize::MAX; surviving.len()];
            let mut used_out = vec![false; surviving.len()];
            for list in adj.values() {
                let m = list.len();
                for (i, &(_, in_ei, is_out)) in list.iter().enumerate() {
                    if is_out {
                        continue;
                    }
                    // Step clockwise (decreasing index in CCW order) from incoming ray to sweep
                    // through the material sector on the left of `in_ei`.
                    for step in 1..=m {
                        let (_, cand_ei, cand_out) = list[(i + m - step) % m];
                        if cand_out && !used_out[cand_ei] {
                            next_edge_idx[in_ei] = cand_ei;
                            used_out[cand_ei] = true;
                            break;
                        }
                    }
                }
            }

            let mut visited = vec![false; surviving.len()];
            let mut new_wave: Vec<Vec<WaveEdge>> = Vec::new();
            for start in 0..surviving.len() {
                if visited[start] {
                    continue;
                }
                let mut cycle: Vec<usize> = Vec::new();
                let mut cur = start;
                while !visited[cur] {
                    visited[cur] = true;
                    cycle.push(cur);
                    cur = next_edge_idx[cur];
                    if cur == usize::MAX {
                        break;
                    }
                }
                if cycle.len() < 3 {
                    continue;
                }
                let cycle_pts: Vec<V2> = cycle.iter().map(|&ei| welded_pts[surviving[ei].a]).collect();
                if signed_area2_f64(&cycle_pts).abs() <= 1e-12 * scale * scale {
                    continue;
                }
                let m = cycle.len();
                let mut new_ring = Vec::with_capacity(m);
                for k in 0..m {
                    let prev_e = surviving[cycle[(k + m - 1) % m]];
                    let cur_e = surviving[cycle[k]];
                    let n1 = prev_e.normal;
                    let n2 = cur_e.normal;
                    let denom = 1.0 + dot2(n1, n2);
                    let vel = if denom <= 1e-8 {
                        // Antiparallel cusp at an exact event: move along average normal until
                        // next cleanup, or refuse if remaining sweep distance > 0.
                        if t_next < w64 - time_eps {
                            return Err(GenError::BevelTooWide {
                                width: w,
                                ring: 0,
                                edge: k,
                            });
                        }
                        [0.0, 0.0]
                    } else {
                        [-(n1[0] + n2[0]) / denom, -(n1[1] + n2[1]) / denom]
                    };
                    new_ring.push(WaveEdge {
                        p: welded_pts[cur_e.a],
                        p32: welded_p32[cur_e.a],
                        normal: n2,
                        vel,
                        u: cur_e.u_a,
                    });
                }
                new_wave.push(new_ring);
            }
            if new_wave.is_empty() {
                return Err(GenError::BevelTooWide {
                    width: w,
                    ring: 0,
                    edge: 0,
                });
            }
            wave = new_wave;
        } else {
            // Pure step advance with unchanged topology: update positions to exact welded values.
            for (r, ring) in wave.iter_mut().enumerate() {
                for (i, e) in ring.iter_mut().enumerate() {
                    let id = hi_ids[r][i];
                    e.p = welded_pts[id];
                    e.p32 = welded_p32[id];
                }
            }
        }

        t_cur = t_next;
        if (t_cur - step_t).abs() <= time_eps {
            next_step_idx += 1;
        }
    }

    // Separate final `t = w` rings into CCW outer rings and CW holes.
    let mut outers: Vec<(Vec<[f32; 2]>, Vec<V2>, f64)> = Vec::new();
    let mut holes: Vec<(Vec<[f32; 2]>, Vec<V2>)> = Vec::new();
    for ring in &wave {
        let pts32: Vec<[f32; 2]> = ring.iter().map(|e| e.p32).collect();
        let pts64: Vec<V2> = ring.iter().map(|e| e.p).collect();
        let area = signed_area2(&pts32);
        if area > 0.0 {
            outers.push((pts32, pts64, area));
        } else if area < 0.0 {
            holes.push((pts32, pts64));
        }
    }
    if outers.is_empty() {
        return Err(GenError::BevelTooWide {
            width: w,
            ring: 0,
            edge: 0,
        });
    }

    // Assign each CW hole to its smallest containing CCW outer ring.
    let mut holes_of: Vec<Vec<Vec<[f32; 2]>>> = vec![Vec::new(); outers.len()];
    for (hole32, hole64) in holes {
        let q = hole64[0];
        let owner = (0..outers.len())
            .filter(|&o| contains_f64(&outers[o].1, q))
            .min_by(|&a, &b| outers[a].2.total_cmp(&outers[b].2).then(a.cmp(&b)));
        if let Some(o) = owner {
            holes_of[o].push(hole32);
        }
    }

    let mut b = Builder::default();

    // 1. Back cap (z = 0) and front cap (z = depth) for every surviving outer island + its holes.
    for (o, (outer32, _, _)) in outers.iter().enumerate() {
        let tris = triangulate(outer32, &holes_of[o])?;
        let emit_cap = |b: &mut Builder, z: f32, front: bool| {
            let normal = if front { [0.0, 0.0, 1.0] } else { [0.0, 0.0, -1.0] };
            let base = b.mesh.positions.len() as u32;
            for p in outer32.iter().chain(holes_of[o].iter().flatten()) {
                b.vertex([p[0], p[1], z], normal, *p);
            }
            for &[i0, i1, i2] in &tris {
                if front {
                    b.tri(base + i0, base + i1, base + i2);
                } else {
                    b.tri(base + i0, base + i2, base + i1);
                }
            }
        };
        emit_cap(&mut b, 0.0, false);
        emit_cap(&mut b, depth, true);
    }

    // 2. Bottom bevel (mirror of top bevel: z = w - z_rel, reversed triangle winding).
    for tri in &bevel_tris {
        let p = [
            [tri.pos[0][0], tri.pos[0][1], w - tri.pos[0][2]],
            [tri.pos[2][0], tri.pos[2][1], w - tri.pos[2][2]],
            [tri.pos[1][0], tri.pos[1][1], w - tri.pos[1][2]],
        ];
        let uv = [
            [tri.uv[0][0], w - tri.uv[0][1]],
            [tri.uv[2][0], w - tri.uv[2][1]],
            [tri.uv[1][0], w - tri.uv[1][1]],
        ];
        emit_flat_tri(&mut b, p, uv);
    }

    // 3. Straight middle wall when `depth > 2 * w`.
    let wall_top = depth - w;
    if wall_top > w {
        for ring in rings {
            let n = ring.len();
            let mut along = 0.0f32;
            for k in 0..n {
                let k1 = (k + 1) % n;
                let a = ring[k];
                let c = ring[k1];
                let dx = c[0] - a[0];
                let dy = c[1] - a[1];
                let len = (dx * dx + dy * dy).sqrt();
                let (u0, u1) = (along, along + len);
                along = u1;
                b.quad(
                    [
                        [a[0], a[1], w],
                        [c[0], c[1], w],
                        [c[0], c[1], wall_top],
                        [a[0], a[1], wall_top],
                    ],
                    [[u0, w], [u1, w], [u1, wall_top], [u0, wall_top]],
                );
            }
        }
    }

    // 4. Top bevel (z = depth - w + z_rel; clamp top z_rel == w to exact `depth`).
    for tri in &bevel_tris {
        let map_z = |zr: f32| if zr == w { depth } else { wall_top + zr };
        let p = [
            [tri.pos[0][0], tri.pos[0][1], map_z(tri.pos[0][2])],
            [tri.pos[1][0], tri.pos[1][1], map_z(tri.pos[1][2])],
            [tri.pos[2][0], tri.pos[2][1], map_z(tri.pos[2][2])],
        ];
        let uv = [
            [tri.uv[0][0], map_z(tri.uv[0][1])],
            [tri.uv[1][0], map_z(tri.uv[1][1])],
            [tri.uv[2][0], map_z(tri.uv[2][1])],
        ];
        emit_flat_tri(&mut b, p, uv);
    }

    let mesh = b.finish();
    check_vertices(mesh.positions.len())?;
    Ok(mesh)
}

fn emit_flat_tri(b: &mut Builder, p: [[f32; 3]; 3], uv: [[f32; 2]; 3]) {
    let n = crate::build::face_normal(p[0], p[1], p[2]);
    let base = b.mesh.positions.len() as u32;
    for i in 0..3 {
        b.vertex(p[i], n, uv[i]);
    }
    b.tri(base, base + 1, base + 2);
}

/// A rectangle `size` centered on the origin with rounded corners of `radius` (`0` = sharp),
/// each corner `segments` facets, counter-clockwise. Pair it with a bevel narrower than `radius`
/// to round every edge of a box.
pub fn rounded_rect(size: [f32; 2], radius: f32, segments: u32) -> Result<Vec<[f32; 2]>, GenError> {
    finite("rectangle", &[size[0], size[1], radius])?;
    let (hx, hy) = (size[0] / 2.0, size[1] / 2.0);
    if hx <= 0.0 || hy <= 0.0 {
        return Err(GenError::InvalidInput("rectangle size must be > 0".into()));
    }
    if radius < 0.0 || radius > hx.min(hy) {
        return Err(GenError::InvalidInput(
            "corner radius must be in [0, min(size) / 2]".into(),
        ));
    }
    if radius == 0.0 {
        return Ok(vec![[-hx, -hy], [hx, -hy], [hx, hy], [-hx, hy]]);
    }
    if segments == 0 || segments > MAX_SEGMENTS {
        return Err(GenError::InvalidInput(format!(
            "corner segments must be in 1..={MAX_SEGMENTS}"
        )));
    }
    let centers = [
        [hx - radius, -hy + radius],
        [hx - radius, hy - radius],
        [-hx + radius, hy - radius],
        [-hx + radius, -hy + radius],
    ];
    // Corner c sweeps from angle (c − 1)·90° to c·90°, starting at −90°.
    let unit: Vec<(f32, f32)> = (0..=segments)
        .map(|j| {
            if j == 0 {
                (0.0, 1.0)
            } else if j == segments {
                (1.0, 0.0)
            } else {
                det::sin_cos(std::f32::consts::FRAC_PI_2 * (j as f32 / segments as f32))
            }
        })
        .collect();
    let mut out = Vec::with_capacity(4 * (segments as usize + 1));
    for (c, center) in centers.iter().enumerate() {
        for &(s, co) in &unit {
            // Rotate (cos, sin) of the local angle by the corner's start angle (−90° + c·90°).
            let (x, y) = match c {
                0 => (s, -co),
                1 => (co, s),
                2 => (-s, co),
                _ => (-co, -s),
            };
            let p = [center[0] + radius * x, center[1] + radius * y];
            if out.last() != Some(&p) {
                out.push(p);
            }
        }
    }
    if out.first() == out.last() {
        out.pop();
    }
    Ok(out)
}
