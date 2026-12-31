// SPDX-License-Identifier: MPL-2.0
//! Contact for learned cloth: pair extraction, the 2-ring exclusion table, and the contact and friction
//! gradients against cloth, a body mesh, and analytic body proxies (spec 55 §§ 11.3, 11.5).
//!
//! Five pair sets come out of the broad phase, each in a fixed order (queries ascending, candidates in the
//! tree's left-before-right traversal order):
//!
//! | Set | Query | Target | Pair |
//! |---|---|---|---|
//! | cloth vertex-triangle | cloth vertex | cloth triangle | `[vertex, triangle]` |
//! | cloth edge-edge | cloth edge `e` | cloth edge `f > e` | `[e, f]` |
//! | body vertex-triangle | cloth vertex | body triangle | `[vertex, body triangle]` |
//! | body edge-edge | cloth edge | body edge | `[edge, body edge]` |
//! | body triangle-vertex | body vertex | cloth triangle | `[body vertex, triangle]` |
//!
//! A candidate is kept when its exact distance is within `query_radius * PAIR_DISTANCE_MARGIN`. Cloth
//! pairs whose vertices are within [`FILTER_RINGS`] edges of each other are rejected before the distance
//! test and never count toward [`MAX_PAIRS_PER_QUERY`]. Pairs beyond a buffer's capacity are dropped from
//! the tail and counted in [`ContactStats::dropped_contact_pairs`].
//!
//! The functions of this file are the CPU `f64` references. With the `cloth-gpu` feature, `GpuContact`
//! runs the same steps as `wgpu` compute passes that add into the gradient accumulator of the energy
//! evaluator.

use glam::{DVec3, Vec3};

use super::lbvh::{Aabb, Lbvh, MAX_LBVH_PRIMITIVES};
use super::{
    DEFAULT_CONTACT_RADIUS, DEFAULT_CONTACT_STIFFNESS, DEFAULT_DT, DEFAULT_FRICTION, DEFAULT_FRICTION_EPS,
    DEFAULT_QUERY_RADIUS, LearnedEnergyError, LearnedEnergyMesh, MAX_LEARNED_VERTICES,
};

/// Cloth pairs whose vertices are within this many edges of each other are never contact pairs.
pub const FILTER_RINGS: u32 = 2;

/// Most pairs one query (a vertex or an edge) keeps per pair set.
pub const MAX_PAIRS_PER_QUERY: u32 = 64;

/// Default pair capacity per cloth vertex, for the vertex-triangle sets and for the edge-edge sets.
pub const DEFAULT_PAIRS_PER_VERTEX: u32 = 16;

/// Factor on the query radius of the exact distance test and of the box inflation.
///
/// The margin keeps a pair at exactly the query radius inside the list whatever the rounding of the
/// single-precision distance test.
pub const PAIR_DISTANCE_MARGIN: f32 = 1.01;

/// Most analytic body proxies per cloth instance.
pub const MAX_BODY_PROXIES: usize = 64;

/// Most triangles of a body mesh.
pub const MAX_BODY_TRIANGLES: usize = 16_384;

/// Default extra contact distance between vertices of different garment layers, in meters.
pub const DEFAULT_LAYER_GAP: f32 = 0.004;

/// Default contact radius of the body mesh surface, in meters.
pub const DEFAULT_BODY_RADIUS: f32 = DEFAULT_CONTACT_RADIUS;

/// Distances below this are treated as degenerate by the `f64` references (no usable normal).
const MIN_DISTANCE: f64 = 1e-9;

/// `(file name, WGSL source)` of every contact compute shader, for shader checks.
pub const CONTACT_SHADERS: &[(&str, &str)] = &[
    ("contact-pairs.wgsl", include_str!("shaders/contact-pairs.wgsl")),
    ("contact-prefix.wgsl", include_str!("shaders/contact-prefix.wgsl")),
    ("contact-proxy.wgsl", include_str!("shaders/contact-proxy.wgsl")),
    ("contact-vt.wgsl", include_str!("shaders/contact-vt.wgsl")),
    ("contact-ee.wgsl", include_str!("shaders/contact-ee.wgsl")),
];

// ---------------------------------------------------------------------------------------------------------
// 2-ring exclusion table
// ---------------------------------------------------------------------------------------------------------

/// Sorted per-vertex lists of the vertices within a fixed number of edges, in compressed sparse rows.
///
/// Built once from the mesh topology; stitches count as edges. A vertex is not listed among its own
/// neighbors.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TwoRingTable {
    offsets: Vec<u32>,
    neighbors: Vec<u32>,
}

impl TwoRingTable {
    /// Builds the table of every vertex pair at most `rings` edges apart.
    ///
    /// Triangle and stitch indices at or beyond `vertex_count` are ignored.
    #[must_use]
    pub fn build(vertex_count: usize, triangles: &[[u32; 3]], stitches: &[[u32; 2]], rings: u32) -> Self {
        let mut adjacency: Vec<Vec<u32>> = vec![Vec::new(); vertex_count];
        let mut link = |a: u32, b: u32| {
            if a != b && (a as usize) < vertex_count && (b as usize) < vertex_count {
                adjacency[a as usize].push(b);
                adjacency[b as usize].push(a);
            }
        };
        for t in triangles {
            link(t[0], t[1]);
            link(t[1], t[2]);
            link(t[2], t[0]);
        }
        for s in stitches {
            link(s[0], s[1]);
        }
        for list in &mut adjacency {
            list.sort_unstable();
            list.dedup();
        }

        let mut offsets = Vec::with_capacity(vertex_count + 1);
        let mut neighbors: Vec<u32> = Vec::new();
        // `stamp[w] == v` marks `w` as already reached from `v`.
        let mut stamp = vec![u32::MAX; vertex_count];
        let mut frontier: Vec<u32> = Vec::new();
        let mut next: Vec<u32> = Vec::new();
        offsets.push(0);
        for v in 0..vertex_count as u32 {
            let begin = neighbors.len();
            stamp[v as usize] = v;
            frontier.clear();
            frontier.push(v);
            for _ in 0..rings {
                next.clear();
                for &from in &frontier {
                    for &to in &adjacency[from as usize] {
                        if stamp[to as usize] != v {
                            stamp[to as usize] = v;
                            next.push(to);
                            neighbors.push(to);
                        }
                    }
                }
                core::mem::swap(&mut frontier, &mut next);
            }
            neighbors[begin..].sort_unstable();
            offsets.push(neighbors.len() as u32);
        }
        Self { offsets, neighbors }
    }

    /// Whether `a` and `b` are the same vertex or within the table's ring count of each other.
    #[must_use]
    pub fn within(&self, a: u32, b: u32) -> bool {
        if a == b {
            return true;
        }
        let (Some(&lo), Some(&hi)) = (self.offsets.get(a as usize), self.offsets.get(a as usize + 1)) else {
            return false;
        };
        self.neighbors
            .get(lo as usize..hi as usize)
            .is_some_and(|list| list.binary_search(&b).is_ok())
    }

    /// Number of vertices the table covers.
    #[must_use]
    pub fn vertex_count(&self) -> usize {
        self.offsets.len().saturating_sub(1)
    }

    /// The table as one `u32` array for the GPU: `vertex_count + 1` row offsets, then the neighbor lists.
    ///
    /// Row offsets are absolute word indices into the returned array, so row `v` is
    /// `words[words[v]..words[v + 1]]`.
    #[must_use]
    pub fn gpu_words(&self) -> Vec<u32> {
        let base = self.offsets.len().max(1) as u32;
        let mut words = Vec::with_capacity(self.offsets.len().max(1) + self.neighbors.len());
        if self.offsets.is_empty() {
            words.push(base);
        }
        words.extend(self.offsets.iter().map(|offset| offset + base));
        words.extend_from_slice(&self.neighbors);
        words
    }
}

// ---------------------------------------------------------------------------------------------------------
// Topology, parameters, and state
// ---------------------------------------------------------------------------------------------------------

/// Contact topology of one cloth instance and its body mesh.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ContactMesh {
    /// Number of cloth vertices.
    pub vertex_count: usize,
    /// Cloth triangles as vertex indices.
    pub triangles: Vec<[u32; 3]>,
    /// Garment layer of each cloth triangle.
    pub triangle_layers: Vec<u32>,
    /// Unique cloth edges `[a, b]` with `a < b`, sorted.
    pub edges: Vec<[u32; 2]>,
    /// Contact radius of each cloth vertex in meters.
    pub vertex_radius: Vec<f32>,
    /// Friction coefficient of each cloth vertex.
    pub vertex_friction: Vec<f32>,
    /// Garment layer of each cloth vertex.
    pub vertex_layer: Vec<u32>,
    /// Whether each cloth vertex is pinned to its pose target.
    pub vertex_pinned: Vec<bool>,
    /// Vertex pairs within [`FILTER_RINGS`] edges, which never form contact pairs.
    pub two_ring: TwoRingTable,
    /// Number of body mesh vertices.
    pub body_vertex_count: usize,
    /// Body mesh triangles as body vertex indices.
    pub body_triangles: Vec<[u32; 3]>,
    /// Unique body mesh edges `[a, b]` with `a < b`, sorted.
    pub body_edges: Vec<[u32; 2]>,
}

/// Unique undirected edges of a triangle list, each as `[low, high]`, sorted.
fn unique_edges(triangles: &[[u32; 3]]) -> Vec<[u32; 2]> {
    let mut edges = Vec::with_capacity(triangles.len() * 3);
    for t in triangles {
        for (a, b) in [(t[0], t[1]), (t[1], t[2]), (t[2], t[0])] {
            if a != b {
                edges.push([a.min(b), a.max(b)]);
            }
        }
    }
    edges.sort_unstable();
    edges.dedup();
    edges
}

impl ContactMesh {
    /// Derives the contact topology of an energy mesh and a body mesh of `body_vertex_count` vertices.
    ///
    /// # Errors
    ///
    /// Returns [`LearnedEnergyError::InvalidMesh`] when the cloth has more than [`MAX_LEARNED_VERTICES`]
    /// vertices, the body has more than [`MAX_BODY_TRIANGLES`] triangles, or a triangle or stitch index
    /// is out of range.
    pub fn from_energy_mesh(
        mesh: &LearnedEnergyMesh,
        body_vertex_count: usize,
        body_triangles: &[[u32; 3]],
    ) -> Result<Self, LearnedEnergyError> {
        let vertex_count = mesh.vertices.len();
        if vertex_count > MAX_LEARNED_VERTICES {
            return Err(LearnedEnergyError::InvalidMesh(format!(
                "{vertex_count} cloth vertices exceed {MAX_LEARNED_VERTICES}"
            )));
        }
        if body_triangles.len() > MAX_BODY_TRIANGLES {
            return Err(LearnedEnergyError::InvalidMesh(format!(
                "{} body triangles exceed {MAX_BODY_TRIANGLES}",
                body_triangles.len()
            )));
        }
        let triangles: Vec<[u32; 3]> = mesh.triangles.iter().map(|t| t.indices).collect();
        let stitches: Vec<[u32; 2]> = mesh.stitches.iter().map(|s| [s.u, s.v]).collect();
        let contact = Self {
            vertex_count,
            triangle_layers: mesh.triangles.iter().map(|t| u32::from(t.layer)).collect(),
            edges: unique_edges(&triangles),
            vertex_radius: mesh.vertices.iter().map(|v| v.contact_radius).collect(),
            vertex_friction: mesh.vertices.iter().map(|v| v.friction).collect(),
            vertex_layer: mesh.vertices.iter().map(|v| u32::from(v.layer)).collect(),
            vertex_pinned: mesh.vertices.iter().map(|v| v.pin).collect(),
            two_ring: TwoRingTable::build(vertex_count, &triangles, &stitches, FILTER_RINGS),
            triangles,
            body_vertex_count,
            body_triangles: body_triangles.to_vec(),
            body_edges: unique_edges(body_triangles),
        };
        if stitches
            .iter()
            .any(|s| s.iter().any(|&i| i as usize >= vertex_count))
        {
            return Err(LearnedEnergyError::InvalidMesh(
                "stitch index out of range".to_owned(),
            ));
        }
        contact.validate()?;
        Ok(contact)
    }

    /// Checks array lengths, index ranges, and primitive counts.
    ///
    /// # Errors
    ///
    /// Returns [`LearnedEnergyError::InvalidMesh`] naming the first inconsistency.
    pub fn validate(&self) -> Result<(), LearnedEnergyError> {
        let invalid = |what: &str| Err(LearnedEnergyError::InvalidMesh(what.to_owned()));
        let n = self.vertex_count;
        if self.vertex_radius.len() != n
            || self.vertex_friction.len() != n
            || self.vertex_layer.len() != n
            || self.vertex_pinned.len() != n
        {
            return invalid("per-vertex contact arrays do not match the vertex count");
        }
        if self.triangle_layers.len() != self.triangles.len() {
            return invalid("triangle layer array does not match the triangle count");
        }
        if self.two_ring.vertex_count() != n {
            return invalid("exclusion table does not match the vertex count");
        }
        let in_cloth = |i: &u32| (*i as usize) < n;
        if !self.triangles.iter().all(|t| t.iter().all(in_cloth))
            || !self.edges.iter().all(|e| e.iter().all(in_cloth))
        {
            return invalid("cloth triangle or edge index out of range");
        }
        let in_body = |i: &u32| (*i as usize) < self.body_vertex_count;
        if !self.body_triangles.iter().all(|t| t.iter().all(in_body))
            || !self.body_edges.iter().all(|e| e.iter().all(in_body))
        {
            return invalid("body triangle or edge index out of range");
        }
        let most = MAX_LBVH_PRIMITIVES as usize;
        if self.triangles.len() > most || self.edges.len() > most || self.body_edges.len() > most {
            return invalid("too many triangles or edges for the broad-phase tree");
        }
        if self.body_triangles.len() > MAX_BODY_TRIANGLES {
            return invalid("too many body triangles");
        }
        Ok(())
    }
}

/// Contact material and pair buffer sizes.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ContactParams {
    /// Contact stiffness in N/m.
    pub k_contact: f32,
    /// Extra contact distance between different garment layers, in meters.
    pub layer_gap: f32,
    /// Distance within which pairs are listed, in meters.
    pub query_radius: f32,
    /// Slip speed below which friction is smoothed, in m/s.
    pub friction_eps: f32,
    /// Substep length in seconds.
    pub dt: f32,
    /// Contact radius of the body mesh surface, in meters.
    pub body_radius: f32,
    /// Friction coefficient of the body mesh.
    pub body_friction: f32,
    /// Capacity of each vertex-triangle pair set.
    pub max_vt_pairs: u32,
    /// Capacity of each edge-edge pair set.
    pub max_ee_pairs: u32,
}

impl ContactParams {
    /// Default material with [`DEFAULT_PAIRS_PER_VERTEX`] pairs per vertex in every pair set.
    #[must_use]
    pub fn for_vertex_count(vertex_count: usize) -> Self {
        let capacity = u32::try_from(vertex_count)
            .unwrap_or(u32::MAX)
            .saturating_mul(DEFAULT_PAIRS_PER_VERTEX);
        Self {
            k_contact: DEFAULT_CONTACT_STIFFNESS,
            layer_gap: DEFAULT_LAYER_GAP,
            query_radius: DEFAULT_QUERY_RADIUS,
            friction_eps: DEFAULT_FRICTION_EPS,
            dt: DEFAULT_DT,
            body_radius: DEFAULT_BODY_RADIUS,
            body_friction: DEFAULT_FRICTION,
            max_vt_pairs: capacity,
            max_ee_pairs: capacity,
        }
    }

    /// Slip distance below which friction is smoothed: `friction_eps * dt`, kept above zero.
    #[must_use]
    pub fn slip_epsilon(&self) -> f32 {
        (self.friction_eps * self.dt).max(1e-12)
    }
}

/// An analytic body collider: a sphere, or a capsule around the segment from `a` to `b`.
///
/// A proxy with a negative radius is inactive.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BodyProxy {
    /// First end of the segment (the center of a sphere).
    pub a: Vec3,
    /// Second end of the segment (the center again for a sphere).
    pub b: Vec3,
    /// Radius in meters.
    pub radius: f32,
    /// Friction coefficient.
    pub friction: f32,
    /// `a` at the start of the substep.
    pub a_start: Vec3,
    /// `b` at the start of the substep.
    pub b_start: Vec3,
}

impl BodyProxy {
    /// A sphere at rest.
    #[must_use]
    pub fn sphere(center: Vec3, radius: f32, friction: f32) -> Self {
        Self::capsule(center, center, radius, friction)
    }

    /// A capsule at rest.
    #[must_use]
    pub fn capsule(a: Vec3, b: Vec3, radius: f32, friction: f32) -> Self {
        Self {
            a,
            b,
            radius,
            friction,
            a_start: a,
            b_start: b,
        }
    }

    /// The same proxy with the given segment ends at the start of the substep.
    #[must_use]
    pub fn with_start(self, a_start: Vec3, b_start: Vec3) -> Self {
        Self {
            a_start,
            b_start,
            ..self
        }
    }

    /// Packs the proxy into its GPU storage layout.
    #[must_use]
    pub fn to_gpu(&self) -> GpuBodyProxy {
        GpuBodyProxy {
            a_radius: [self.a.x, self.a.y, self.a.z, self.radius],
            b_friction: [self.b.x, self.b.y, self.b.z, self.friction],
            a_start: [self.a_start.x, self.a_start.y, self.a_start.z, 0.0],
            b_start: [self.b_start.x, self.b_start.y, self.b_start.z, 0.0],
        }
    }
}

/// A body proxy in GPU storage (WGSL `BodyProxy`).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
#[cfg_attr(feature = "cloth-gpu", derive(bytemuck::Pod, bytemuck::Zeroable))]
pub struct GpuBodyProxy {
    /// `[a.x, a.y, a.z, radius]`; a negative radius ends the proxy list.
    pub a_radius: [f32; 4],
    /// `[b.x, b.y, b.z, friction]`.
    pub b_friction: [f32; 4],
    /// `[a_start.x, a_start.y, a_start.z, 0.0]`.
    pub a_start: [f32; 4],
    /// `[b_start.x, b_start.y, b_start.z, 0.0]`.
    pub b_start: [f32; 4],
}

const _: () = assert!(core::mem::size_of::<GpuBodyProxy>() == 64);

/// Uniform block of the pair extraction passes of one pair set (WGSL `PairParams`).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
#[cfg_attr(feature = "cloth-gpu", derive(bytemuck::Pod, bytemuck::Zeroable))]
pub struct GpuPairParams {
    /// `[query_count, prim_count, pair_capacity, mode (0 = vertex-triangle, 1 = edge-edge)]`.
    pub counts: [u32; 4],
    /// `[target_base, flags, stats_slot, query_base]`. Flag bit 0: target points are cloth positions;
    /// bit 1: query points come from the auxiliary point buffer; bit 2: both sides are the cloth itself.
    pub bases: [u32; 4],
    /// `[query box half extent, exact distance limit, 0.0, 0.0]`.
    pub radii: [f32; 4],
}

const _: () = assert!(core::mem::size_of::<GpuPairParams>() == 48);

/// Uniform block of the contact gradient passes of one pair set (WGSL `ContactParams`).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
#[cfg_attr(feature = "cloth-gpu", derive(bytemuck::Pod, bytemuck::Zeroable))]
pub struct GpuContactParams {
    /// `[vertex_count, pair_capacity, 0, flags]`. Flag bit 0: the pair's point (or first edge) is a body
    /// primitive; bit 1: the pair's triangle (or second edge) is a body primitive.
    pub counts: [u32; 4],
    /// `[start_base, body_base, body_start_base, 0]`, offsets into the auxiliary point buffer.
    pub bases: [u32; 4],
    /// `[k_contact, layer_gap, body_radius, body_friction]`.
    pub material: [f32; 4],
    /// `[slip epsilon, 0.0, 0.0, 0.0]`.
    pub friction: [f32; 4],
}

const _: () = assert!(core::mem::size_of::<GpuContactParams>() == 64);

/// Pair counts and overflow counters of one broad-phase refresh.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ContactStats {
    /// Kept cloth vertex-triangle pairs.
    pub vt_pairs: u32,
    /// Kept cloth edge-edge pairs.
    pub ee_pairs: u32,
    /// Kept cloth vertex against body triangle pairs.
    pub body_vt_pairs: u32,
    /// Kept cloth edge against body edge pairs.
    pub body_ee_pairs: u32,
    /// Kept body vertex against cloth triangle pairs.
    pub body_tv_pairs: u32,
    /// Pairs that were within range but did not fit a query's or a set's capacity.
    pub dropped_contact_pairs: u32,
    /// Queries whose tree traversal passed its fixed depth limit and skipped part of the tree (the
    /// stack of the CPU walk, the 64 recorded levels of the stackless compute walk).
    pub traversal_stack_overflows: u32,
}

impl ContactStats {
    /// Kept pairs over all five sets.
    #[must_use]
    pub fn pair_count(&self) -> u32 {
        self.vt_pairs + self.ee_pairs + self.body_vt_pairs + self.body_ee_pairs + self.body_tv_pairs
    }
}

/// The pair sets of one broad-phase refresh.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ContactPairs {
    /// Cloth `[vertex, triangle]` pairs.
    pub vt: Vec<[u32; 2]>,
    /// Cloth `[edge, edge]` pairs, the second index above the first.
    pub ee: Vec<[u32; 2]>,
    /// `[cloth vertex, body triangle]` pairs.
    pub body_vt: Vec<[u32; 2]>,
    /// `[cloth edge, body edge]` pairs.
    pub body_ee: Vec<[u32; 2]>,
    /// `[body vertex, cloth triangle]` pairs.
    pub body_tv: Vec<[u32; 2]>,
    /// Counts of the lists above and the overflow counters.
    pub stats: ContactStats,
}

impl ContactPairs {
    /// Copies the list lengths into the pair counts of `stats`.
    fn with_counts(mut self) -> Self {
        self.stats.vt_pairs = self.vt.len() as u32;
        self.stats.ee_pairs = self.ee.len() as u32;
        self.stats.body_vt_pairs = self.body_vt.len() as u32;
        self.stats.body_ee_pairs = self.body_ee.len() as u32;
        self.stats.body_tv_pairs = self.body_tv.len() as u32;
        self
    }
}

/// Positions the contact references evaluate at.
#[derive(Debug, Clone, Copy)]
pub struct ContactState<'a> {
    /// Current cloth positions.
    pub positions: &'a [DVec3],
    /// Cloth positions at the start of the substep, the reference of friction slip.
    pub start: &'a [DVec3],
    /// Current body mesh positions.
    pub body: &'a [DVec3],
    /// Body mesh positions at the start of the substep.
    pub body_start: &'a [DVec3],
    /// Analytic body proxies.
    pub proxies: &'a [BodyProxy],
}

// ---------------------------------------------------------------------------------------------------------
// Closest points
// ---------------------------------------------------------------------------------------------------------

/// Squared sine of the angle between two segments at or below which they count as parallel.
///
/// The compute shaders use the same bound: it is the smallest one `f32` can tell from zero with a
/// margin, and a smaller bound here would put the contact force of a near-parallel pair on other
/// vertices than the shaders do.
pub const PARALLEL_SEGMENTS: f64 = 1e-6;

/// `n / d`, or `0.0` when `d` is too small to divide by.
fn safe_div(n: f64, d: f64) -> f64 {
    if d.abs() > 1e-300 { n / d } else { 0.0 }
}

/// Barycentric weights `[u, v, w]` of the point of triangle `(a, b, c)` closest to `p`.
///
/// Voronoi region walk of Ericson, Real-Time Collision Detection, § 5.1.5.
#[must_use]
pub fn point_triangle_barycentric(p: DVec3, a: DVec3, b: DVec3, c: DVec3) -> [f64; 3] {
    let ab = b - a;
    let ac = c - a;
    let ap = p - a;
    let d1 = ab.dot(ap);
    let d2 = ac.dot(ap);
    if d1 <= 0.0 && d2 <= 0.0 {
        return [1.0, 0.0, 0.0];
    }
    let bp = p - b;
    let d3 = ab.dot(bp);
    let d4 = ac.dot(bp);
    if d3 >= 0.0 && d4 <= d3 {
        return [0.0, 1.0, 0.0];
    }
    let vc = d1 * d4 - d3 * d2;
    if vc <= 0.0 && d1 >= 0.0 && d3 <= 0.0 {
        let v = safe_div(d1, d1 - d3);
        return [1.0 - v, v, 0.0];
    }
    let cp = p - c;
    let d5 = ab.dot(cp);
    let d6 = ac.dot(cp);
    if d6 >= 0.0 && d5 <= d6 {
        return [0.0, 0.0, 1.0];
    }
    let vb = d5 * d2 - d1 * d6;
    if vb <= 0.0 && d2 >= 0.0 && d6 <= 0.0 {
        let w = safe_div(d2, d2 - d6);
        return [1.0 - w, 0.0, w];
    }
    let va = d3 * d6 - d5 * d4;
    if va <= 0.0 && (d4 - d3) >= 0.0 && (d5 - d6) >= 0.0 {
        let w = safe_div(d4 - d3, (d4 - d3) + (d5 - d6));
        return [0.0, 1.0 - w, w];
    }
    let sum = va + vb + vc;
    let v = safe_div(vb, sum);
    let w = safe_div(vc, sum);
    [1.0 - v - w, v, w]
}

/// Distance from point `p` to triangle `(a, b, c)`.
#[must_use]
pub fn point_triangle_distance(p: DVec3, a: DVec3, b: DVec3, c: DVec3) -> f64 {
    let [u, v, w] = point_triangle_barycentric(p, a, b, c);
    (p - (u * a + v * b + w * c)).length()
}

/// Parameters `(s, t)` of the closest points `p1 + s (q1 - p1)` and `p2 + t (q2 - p2)` of two segments.
///
/// Ericson, Real-Time Collision Detection, § 5.1.9. Segments whose squared sine is at or below
/// [`PARALLEL_SEGMENTS`] count as parallel and take `s = 0` before clamping.
#[must_use]
pub fn segment_segment_parameters(p1: DVec3, q1: DVec3, p2: DVec3, q2: DVec3) -> (f64, f64) {
    const DEGENERATE: f64 = 1e-24;
    let d1 = q1 - p1;
    let d2 = q2 - p2;
    let r = p1 - p2;
    let a = d1.dot(d1);
    let e = d2.dot(d2);
    let f = d2.dot(r);
    if a <= DEGENERATE && e <= DEGENERATE {
        return (0.0, 0.0);
    }
    if a <= DEGENERATE {
        return (0.0, (f / e).clamp(0.0, 1.0));
    }
    let c = d1.dot(r);
    if e <= DEGENERATE {
        return ((-c / a).clamp(0.0, 1.0), 0.0);
    }
    let b = d1.dot(d2);
    let denom = a * e - b * b;
    let mut s = if denom > PARALLEL_SEGMENTS * a * e {
        ((b * f - c * e) / denom).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let mut t = (b * s + f) / e;
    if t < 0.0 {
        t = 0.0;
        s = (-c / a).clamp(0.0, 1.0);
    } else if t > 1.0 {
        t = 1.0;
        s = ((b - c) / a).clamp(0.0, 1.0);
    }
    (s, t)
}

/// Distance between segments `(p1, q1)` and `(p2, q2)`.
#[must_use]
pub fn segment_segment_distance(p1: DVec3, q1: DVec3, p2: DVec3, q2: DVec3) -> f64 {
    let (s, t) = segment_segment_parameters(p1, q1, p2, q2);
    ((p1 + s * (q1 - p1)) - (p2 + t * (q2 - p2))).length()
}

/// Parameter in `[0, 1]` of the point of segment `(a, b)` closest to `x`.
pub(in crate::cloth::learned) fn segment_parameter(x: DVec3, a: DVec3, b: DVec3) -> f64 {
    let ab = b - a;
    let length_squared = ab.dot(ab);
    if length_squared < 1e-24 {
        return 0.0;
    }
    ((x - a).dot(ab) / length_squared).clamp(0.0, 1.0)
}

// ---------------------------------------------------------------------------------------------------------
// Pair extraction
// ---------------------------------------------------------------------------------------------------------

/// The exact pair tests shared by the tree extraction and the all-pairs oracle.
struct PairTests<'a> {
    mesh: &'a ContactMesh,
    cloth: Vec<DVec3>,
    body: Vec<DVec3>,
    limit: f64,
}

impl PairTests<'_> {
    fn cloth_triangle(&self, t: u32) -> [DVec3; 3] {
        self.mesh.triangles[t as usize].map(|i| self.cloth[i as usize])
    }

    fn cloth_edge(&self, e: u32) -> [DVec3; 2] {
        self.mesh.edges[e as usize].map(|i| self.cloth[i as usize])
    }

    fn body_triangle(&self, t: u32) -> [DVec3; 3] {
        self.mesh.body_triangles[t as usize].map(|i| self.body[i as usize])
    }

    fn body_edge(&self, e: u32) -> [DVec3; 2] {
        self.mesh.body_edges[e as usize].map(|i| self.body[i as usize])
    }

    fn cloth_vt(&self, v: u32, t: u32) -> bool {
        let ring = &self.mesh.two_ring;
        if self.mesh.triangles[t as usize].iter().any(|&i| ring.within(v, i)) {
            return false;
        }
        let [a, b, c] = self.cloth_triangle(t);
        point_triangle_distance(self.cloth[v as usize], a, b, c) <= self.limit
    }

    fn cloth_ee(&self, e: u32, f: u32) -> bool {
        if f <= e {
            return false;
        }
        let ring = &self.mesh.two_ring;
        let (ea, fa) = (self.mesh.edges[e as usize], self.mesh.edges[f as usize]);
        if ea.iter().any(|&i| fa.iter().any(|&j| ring.within(i, j))) {
            return false;
        }
        let ([a, b], [c, d]) = (self.cloth_edge(e), self.cloth_edge(f));
        segment_segment_distance(a, b, c, d) <= self.limit
    }

    fn body_vt(&self, v: u32, t: u32) -> bool {
        let [a, b, c] = self.body_triangle(t);
        point_triangle_distance(self.cloth[v as usize], a, b, c) <= self.limit
    }

    fn body_ee(&self, e: u32, f: u32) -> bool {
        let ([a, b], [c, d]) = (self.cloth_edge(e), self.body_edge(f));
        segment_segment_distance(a, b, c, d) <= self.limit
    }

    fn body_tv(&self, v: u32, t: u32) -> bool {
        let [a, b, c] = self.cloth_triangle(t);
        point_triangle_distance(self.body[v as usize], a, b, c) <= self.limit
    }
}

/// The pair tests of `mesh` at the given positions, or `None` when the inputs do not fit the mesh.
fn pair_tests<'a>(
    mesh: &'a ContactMesh,
    limit: f64,
    positions: &[Vec3],
    body: &[Vec3],
) -> Option<PairTests<'a>> {
    if mesh.validate().is_err() || positions.len() < mesh.vertex_count || body.len() < mesh.body_vertex_count
    {
        return None;
    }
    Some(PairTests {
        mesh,
        cloth: positions.iter().map(|p| p.as_dvec3()).collect(),
        body: body.iter().map(|p| p.as_dvec3()).collect(),
        limit,
    })
}

/// Accepted pairs of one set and what did not fit.
#[derive(Default)]
struct PairSet {
    pairs: Vec<[u32; 2]>,
    dropped: u32,
    overflows: u32,
}

/// Runs every query of one pair set against `tree`: per query at most [`MAX_PAIRS_PER_QUERY`] accepted
/// candidates in traversal order, then at most `capacity` pairs overall in query order.
fn collect_pair_set(
    query_count: usize,
    capacity: u32,
    tree: &Lbvh,
    query_box: impl Fn(usize) -> Aabb,
    accept: impl Fn(u32, u32) -> bool,
) -> PairSet {
    let mut set = PairSet::default();
    let mut candidates = [0_u32; MAX_PAIRS_PER_QUERY as usize];
    for q in 0..query_count {
        let mut kept = 0_usize;
        let mut local_dropped = 0_u32;
        let overflowed = tree.query(&query_box(q), |prim| {
            if accept(q as u32, prim) {
                if kept < candidates.len() {
                    candidates[kept] = prim;
                    kept += 1;
                } else {
                    local_dropped += 1;
                }
            }
        });
        set.overflows += u32::from(overflowed);
        set.dropped += local_dropped;
        for &prim in &candidates[..kept] {
            if (set.pairs.len() as u64) < u64::from(capacity) {
                set.pairs.push([q as u32, prim]);
            } else {
                set.dropped += 1;
            }
        }
    }
    set
}

/// Extracts the five pair sets with the broad-phase tree, the CPU reference of the GPU extraction.
///
/// `positions` are the cloth vertices and `body` the body mesh vertices. The result is empty when the
/// inputs do not fit `mesh`.
#[must_use]
pub fn extract_pairs_cpu(
    mesh: &ContactMesh,
    params: &ContactParams,
    positions: &[Vec3],
    body: &[Vec3],
) -> ContactPairs {
    let reach = params.query_radius * PAIR_DISTANCE_MARGIN;
    let Some(tests) = pair_tests(mesh, f64::from(reach), positions, body) else {
        return ContactPairs::default();
    };
    let half = 0.5 * reach;
    let point_box = |p: Vec3| Aabb { min: p, max: p }.inflated(half);
    let triangle_box =
        |points: &[Vec3], t: &[u32; 3]| Aabb::from_points(&t.map(|i| points[i as usize])).inflated(half);
    let edge_box =
        |points: &[Vec3], e: &[u32; 2]| Aabb::from_points(&e.map(|i| points[i as usize])).inflated(half);

    let cloth_triangle_boxes: Vec<Aabb> = mesh
        .triangles
        .iter()
        .map(|t| triangle_box(positions, t))
        .collect();
    let cloth_edge_boxes: Vec<Aabb> = mesh.edges.iter().map(|e| edge_box(positions, e)).collect();
    let body_triangle_boxes: Vec<Aabb> = mesh
        .body_triangles
        .iter()
        .map(|t| triangle_box(body, t))
        .collect();
    let body_edge_boxes: Vec<Aabb> = mesh.body_edges.iter().map(|e| edge_box(body, e)).collect();
    let cloth_triangle_tree = Lbvh::build(&cloth_triangle_boxes);
    let cloth_edge_tree = Lbvh::build(&cloth_edge_boxes);
    let body_triangle_tree = Lbvh::build(&body_triangle_boxes);
    let body_edge_tree = Lbvh::build(&body_edge_boxes);

    let (vt_capacity, ee_capacity) = (params.max_vt_pairs, params.max_ee_pairs);
    let vt = collect_pair_set(
        mesh.vertex_count,
        vt_capacity,
        &cloth_triangle_tree,
        |v| point_box(positions[v]),
        |v, t| tests.cloth_vt(v, t),
    );
    let ee = collect_pair_set(
        mesh.edges.len(),
        ee_capacity,
        &cloth_edge_tree,
        |e| cloth_edge_boxes[e],
        |e, f| tests.cloth_ee(e, f),
    );
    let body_vt = collect_pair_set(
        mesh.vertex_count,
        vt_capacity,
        &body_triangle_tree,
        |v| point_box(positions[v]),
        |v, t| tests.body_vt(v, t),
    );
    let body_ee = collect_pair_set(
        mesh.edges.len(),
        ee_capacity,
        &body_edge_tree,
        |e| cloth_edge_boxes[e],
        |e, f| tests.body_ee(e, f),
    );
    let body_tv = collect_pair_set(
        mesh.body_vertex_count,
        vt_capacity,
        &cloth_triangle_tree,
        |v| point_box(body[v]),
        |v, t| tests.body_tv(v, t),
    );

    let sets = [&vt, &ee, &body_vt, &body_ee, &body_tv];
    let stats = ContactStats {
        dropped_contact_pairs: sets.iter().map(|set| set.dropped).sum(),
        traversal_stack_overflows: sets.iter().map(|set| set.overflows).sum(),
        ..ContactStats::default()
    };
    ContactPairs {
        vt: vt.pairs,
        ee: ee.pairs,
        body_vt: body_vt.pairs,
        body_ee: body_ee.pairs,
        body_tv: body_tv.pairs,
        stats,
    }
    .with_counts()
}

/// Every pair of the five sets within `radius`, by testing all combinations: the oracle of the extraction.
///
/// Applies the same 2-ring exclusion and edge ordering as the extraction, and no capacity. The result is
/// empty when the inputs do not fit `mesh`.
#[must_use]
pub fn brute_force_pairs(mesh: &ContactMesh, radius: f64, positions: &[Vec3], body: &[Vec3]) -> ContactPairs {
    let Some(tests) = pair_tests(mesh, radius, positions, body) else {
        return ContactPairs::default();
    };
    let all = |queries: usize, prims: usize, accept: &dyn Fn(u32, u32) -> bool| {
        let mut pairs = Vec::new();
        for q in 0..queries as u32 {
            for prim in 0..prims as u32 {
                if accept(q, prim) {
                    pairs.push([q, prim]);
                }
            }
        }
        pairs
    };
    let (vertices, edges, triangles) = (mesh.vertex_count, mesh.edges.len(), mesh.triangles.len());
    ContactPairs {
        vt: all(vertices, triangles, &|v, t| tests.cloth_vt(v, t)),
        ee: all(edges, edges, &|e, f| tests.cloth_ee(e, f)),
        body_vt: all(vertices, mesh.body_triangles.len(), &|v, t| tests.body_vt(v, t)),
        body_ee: all(edges, mesh.body_edges.len(), &|e, f| tests.body_ee(e, f)),
        body_tv: all(mesh.body_vertex_count, triangles, &|v, t| tests.body_tv(v, t)),
        stats: ContactStats::default(),
    }
    .with_counts()
}

// ---------------------------------------------------------------------------------------------------------
// Contact stencils
// ---------------------------------------------------------------------------------------------------------

/// The four points of one contact pair with its contact distance and friction coefficient.
#[derive(Debug, Clone, Copy)]
pub(in crate::cloth::learned) struct Stencil {
    /// Point then triangle vertices, or the two ends of the first edge then of the second.
    pub ids: [u32; 4],
    /// Whether each point is a body vertex (which takes no gradient and no step).
    pub body: [bool; 4],
    /// Whether the pair is edge-edge rather than point-triangle.
    pub edge_edge: bool,
    /// Distance below which the pair is in contact.
    pub d_hat: f64,
    /// Friction coefficient of the pair.
    pub mu: f64,
}

impl Stencil {
    /// The stencil's points, cloth points from `cloth` and body points from `body`.
    pub(in crate::cloth::learned) fn gather(&self, cloth: &[DVec3], body: &[DVec3]) -> Option<[DVec3; 4]> {
        let mut points = [DVec3::ZERO; 4];
        for (point, (&id, &is_body)) in points.iter_mut().zip(self.ids.iter().zip(&self.body)) {
            let source = if is_body { body } else { cloth };
            *point = *source.get(id as usize)?;
        }
        Some(points)
    }
}

/// Signed weights of the stencil's points and the vector between the closest points.
///
/// Point-triangle: weights `(1, -u, -v, -w)`; edge-edge: `(1 - s, s, -(1 - t), -t)`. The returned vector
/// is the weighted sum of the points: it runs from the closest point of the triangle (or second edge) to
/// the point (or the closest point of the first edge).
pub(in crate::cloth::learned) fn stencil_weights(edge_edge: bool, x: &[DVec3; 4]) -> ([f64; 4], DVec3) {
    let weights = if edge_edge {
        let (s, t) = segment_segment_parameters(x[0], x[1], x[2], x[3]);
        [1.0 - s, s, -(1.0 - t), -t]
    } else {
        let [u, v, w] = point_triangle_barycentric(x[0], x[1], x[2], x[3]);
        [1.0, -u, -v, -w]
    };
    let delta = weights[0] * x[0] + weights[1] * x[1] + weights[2] * x[2] + weights[3] * x[3];
    (weights, delta)
}

/// Contact distance and friction rules of the five pair sets.
struct StencilRules<'a> {
    mesh: &'a ContactMesh,
    layer_gap: f64,
    body_radius: f64,
    body_friction: f64,
}

impl StencilRules<'_> {
    fn radius(&self, ids: &[u32]) -> Option<f64> {
        let mut sum = 0.0;
        for &i in ids {
            sum += f64::from(*self.mesh.vertex_radius.get(i as usize)?);
        }
        Some(sum / ids.len() as f64)
    }

    fn friction(&self, ids: &[u32]) -> Option<f64> {
        let mut sum = 0.0;
        for &i in ids {
            sum += f64::from(*self.mesh.vertex_friction.get(i as usize)?);
        }
        Some(sum / ids.len() as f64)
    }

    fn cloth_vt(&self, v: u32, t: u32) -> Option<Stencil> {
        let tri = self.mesh.triangles.get(t as usize)?;
        let same_layer =
            self.mesh.vertex_layer.get(v as usize)? == self.mesh.triangle_layers.get(t as usize)?;
        Some(Stencil {
            ids: [v, tri[0], tri[1], tri[2]],
            body: [false; 4],
            edge_edge: false,
            d_hat: self.radius(&[v])? + self.radius(tri)? + if same_layer { 0.0 } else { self.layer_gap },
            mu: 0.5 * (self.friction(&[v])? + self.friction(tri)?),
        })
    }

    fn cloth_ee(&self, e: u32, f: u32) -> Option<Stencil> {
        let (ea, fa) = (self.mesh.edges.get(e as usize)?, self.mesh.edges.get(f as usize)?);
        let layers = &self.mesh.vertex_layer;
        let same_layer = layers.get(ea[0] as usize)? == layers.get(fa[0] as usize)?;
        Some(Stencil {
            ids: [ea[0], ea[1], fa[0], fa[1]],
            body: [false; 4],
            edge_edge: true,
            d_hat: self.radius(ea)? + self.radius(fa)? + if same_layer { 0.0 } else { self.layer_gap },
            mu: 0.5 * (self.friction(ea)? + self.friction(fa)?),
        })
    }

    fn body_vt(&self, v: u32, t: u32) -> Option<Stencil> {
        let tri = self.mesh.body_triangles.get(t as usize)?;
        Some(Stencil {
            ids: [v, tri[0], tri[1], tri[2]],
            body: [false, true, true, true],
            edge_edge: false,
            d_hat: self.radius(&[v])? + self.body_radius,
            mu: 0.5 * (self.friction(&[v])? + self.body_friction),
        })
    }

    fn body_ee(&self, e: u32, f: u32) -> Option<Stencil> {
        let (ea, fa) = (
            self.mesh.edges.get(e as usize)?,
            self.mesh.body_edges.get(f as usize)?,
        );
        Some(Stencil {
            ids: [ea[0], ea[1], fa[0], fa[1]],
            body: [false, false, true, true],
            edge_edge: true,
            d_hat: self.radius(ea)? + self.body_radius,
            mu: 0.5 * (self.friction(ea)? + self.body_friction),
        })
    }

    fn body_tv(&self, v: u32, t: u32) -> Option<Stencil> {
        let tri = self.mesh.triangles.get(t as usize)?;
        Some(Stencil {
            ids: [v, tri[0], tri[1], tri[2]],
            body: [true, false, false, false],
            edge_edge: false,
            d_hat: self.body_radius + self.radius(tri)?,
            mu: 0.5 * (self.body_friction + self.friction(tri)?),
        })
    }
}

/// Calls `visit` with the stencil of every pair, set by set in list order.
///
/// Pairs that name a vertex, edge or triangle outside `mesh` are skipped.
pub(in crate::cloth::learned) fn for_each_stencil(
    mesh: &ContactMesh,
    params: &ContactParams,
    pairs: &ContactPairs,
    mut visit: impl FnMut(&Stencil),
) {
    let rules = StencilRules {
        mesh,
        layer_gap: f64::from(params.layer_gap),
        body_radius: f64::from(params.body_radius),
        body_friction: f64::from(params.body_friction),
    };
    let stencils = (pairs.vt.iter().filter_map(|&[v, t]| rules.cloth_vt(v, t)))
        .chain(pairs.ee.iter().filter_map(|&[e, f]| rules.cloth_ee(e, f)))
        .chain(pairs.body_vt.iter().filter_map(|&[v, t]| rules.body_vt(v, t)))
        .chain(pairs.body_ee.iter().filter_map(|&[e, f]| rules.body_ee(e, f)))
        .chain(pairs.body_tv.iter().filter_map(|&[v, t]| rules.body_tv(v, t)));
    for stencil in stencils {
        visit(&stencil);
    }
}

// ---------------------------------------------------------------------------------------------------------
// Contact potential and friction
// ---------------------------------------------------------------------------------------------------------

/// Smoothed friction potential per unit normal force at slip distance `y` (spec 55 § 11.3).
fn friction_f0(y: f64, eps: f64) -> f64 {
    if y < eps {
        y * y / eps - y * y * y / (3.0 * eps * eps)
    } else {
        y - eps / 3.0
    }
}

/// `f0'(y) / y`, finite at `y = 0`.
fn friction_f1_over_y(y: f64, eps: f64) -> f64 {
    if y < eps { (2.0 - y / eps) / eps } else { 1.0 / y }
}

/// The lagged contact frame of one stencil for friction: weights, unit normal, and normal force.
struct LaggedContact {
    weights: [f64; 4],
    normal: DVec3,
    force: f64,
}

/// The friction frame of a stencil at the lagged points, or `None` when it is not in contact there.
fn lagged_contact(stencil: &Stencil, lag: &[DVec3; 4], stiffness: f64) -> Option<LaggedContact> {
    let (weights, delta) = stencil_weights(stencil.edge_edge, lag);
    let distance = delta.length();
    if !(distance > MIN_DISTANCE && distance < stencil.d_hat) {
        return None;
    }
    Some(LaggedContact {
        weights,
        normal: delta / distance,
        force: stiffness * (stencil.d_hat - distance),
    })
}

/// Tangential slip of a stencil since the start of the substep in the lagged frame.
fn tangential_slip(frame: &LaggedContact, now: &[DVec3; 4], start: &[DVec3; 4]) -> DVec3 {
    let mut slip = DVec3::ZERO;
    for ((weight, now), start) in frame.weights.iter().zip(now).zip(start) {
        slip += *weight * (*now - *start);
    }
    slip - frame.normal * frame.normal.dot(slip)
}

/// A proxy's segment ends, radius and friction in `f64`.
struct ProxyFrame {
    a: DVec3,
    b: DVec3,
    a_start: DVec3,
    b_start: DVec3,
    radius: f64,
    friction: f64,
}

impl ProxyFrame {
    /// The frame of an active proxy.
    fn new(proxy: &BodyProxy) -> Option<Self> {
        (proxy.radius >= 0.0).then(|| Self {
            a: proxy.a.as_dvec3(),
            b: proxy.b.as_dvec3(),
            a_start: proxy.a_start.as_dvec3(),
            b_start: proxy.b_start.as_dvec3(),
            radius: f64::from(proxy.radius),
            friction: f64::from(proxy.friction),
        })
    }

    /// Gap to the proxy surface and the unit direction away from its axis at `x`, with the axis parameter.
    fn gap(&self, x: DVec3) -> Option<(f64, DVec3, f64)> {
        let t = segment_parameter(x, self.a, self.b);
        let offset = x - (self.a + t * (self.b - self.a));
        let distance = offset.length();
        (distance > MIN_DISTANCE).then(|| (distance - self.radius, offset / distance, t))
    }

    /// Motion of the axis point at parameter `t` since the start of the substep.
    fn motion(&self, t: f64) -> DVec3 {
        (self.a + t * (self.b - self.a)) - (self.a_start + t * (self.b_start - self.a_start))
    }
}

/// Contact and friction energy of every pair and proxy, and its gradient with respect to the cloth
/// positions (spec 55 § 11.3): the CPU `f64` reference of the GPU contact passes.
///
/// `grad` is overwritten. The contact potential `0.5 k (d_hat - d)^2` is evaluated at
/// `state.positions`. Friction is lagged: its normal, closest-point weights and normal force come from
/// `lag` (the cloth positions at the start of the solver iteration) and stay fixed while the slip
/// follows `state.positions`. Body vertices and proxies take no gradient. Gradients of pinned vertices
/// are not zeroed here.
///
/// Returns the total energy in joules. Stencils whose points fall outside the given slices are skipped.
pub fn contact_energy_and_grad(
    mesh: &ContactMesh,
    params: &ContactParams,
    pairs: &ContactPairs,
    state: &ContactState<'_>,
    lag: &[DVec3],
    grad: &mut [DVec3],
) -> f64 {
    grad.fill(DVec3::ZERO);
    let stiffness = f64::from(params.k_contact);
    let eps = f64::from(params.slip_epsilon());
    let mut energy = 0.0;

    for_each_stencil(mesh, params, pairs, |stencil| {
        let Some(now) = stencil.gather(state.positions, state.body) else {
            return;
        };
        let (weights, delta) = stencil_weights(stencil.edge_edge, &now);
        let distance = delta.length();
        if distance > MIN_DISTANCE && distance < stencil.d_hat {
            let depth = stencil.d_hat - distance;
            energy += 0.5 * stiffness * depth * depth;
            let push = -stiffness * depth * (delta / distance);
            for ((&id, &is_body), weight) in stencil.ids.iter().zip(&stencil.body).zip(weights) {
                if let (false, Some(g)) = (is_body, grad.get_mut(id as usize)) {
                    *g += weight * push;
                }
            }
        }
        if stencil.mu <= 0.0 {
            return;
        }
        let (Some(lagged), Some(start)) = (
            stencil.gather(lag, state.body),
            stencil.gather(state.start, state.body_start),
        ) else {
            return;
        };
        let Some(frame) = lagged_contact(stencil, &lagged, stiffness) else {
            return;
        };
        let slip = tangential_slip(&frame, &now, &start);
        let y = slip.length();
        energy += stencil.mu * frame.force * friction_f0(y, eps);
        let drag = stencil.mu * frame.force * friction_f1_over_y(y, eps) * slip;
        for ((&id, &is_body), weight) in stencil.ids.iter().zip(&stencil.body).zip(frame.weights) {
            if let (false, Some(g)) = (is_body, grad.get_mut(id as usize)) {
                *g += weight * drag;
            }
        }
    });

    for proxy in state.proxies.iter().filter_map(ProxyFrame::new) {
        for (i, g) in grad.iter_mut().enumerate().take(mesh.vertex_count) {
            let (Some(&x), Some(&x_lag), Some(&x_start), Some(&radius), Some(&friction)) = (
                state.positions.get(i),
                lag.get(i),
                state.start.get(i),
                mesh.vertex_radius.get(i),
                mesh.vertex_friction.get(i),
            ) else {
                continue;
            };
            let d_hat = f64::from(radius);
            if let Some((gap, normal, _)) = proxy.gap(x)
                && gap < d_hat
            {
                let depth = d_hat - gap;
                energy += 0.5 * stiffness * depth * depth;
                *g -= stiffness * depth * normal;
            }
            let mu = 0.5 * (f64::from(friction) + proxy.friction);
            if mu <= 0.0 {
                continue;
            }
            if let Some((gap, normal, t)) = proxy.gap(x_lag)
                && gap < d_hat
            {
                let force = stiffness * (d_hat - gap);
                let relative = (x - x_start) - proxy.motion(t);
                let slip = relative - normal * normal.dot(relative);
                let y = slip.length();
                energy += mu * force * friction_f0(y, eps);
                *g += mu * force * friction_f1_over_y(y, eps) * slip;
            }
        }
    }
    energy
}

/// A per-vertex upper bound of the contact and friction curvature at `state.positions`, in N/m.
///
/// Each contact in range adds `h |w_i| sum_j |w_j|` to its cloth points, with `h = k + mu f_n f0'(y) / y`
/// and `j` over the cloth points of the stencil: the absolute row sum of the contact's Gauss-Newton
/// curvature. A step of `-grad / diagonal` therefore does not overshoot a contact. Friction is lagged
/// at `state.positions`.
#[must_use]
pub fn contact_diagonal(
    mesh: &ContactMesh,
    params: &ContactParams,
    pairs: &ContactPairs,
    state: &ContactState<'_>,
) -> Vec<f64> {
    let stiffness = f64::from(params.k_contact);
    let eps = f64::from(params.slip_epsilon());
    let mut diagonal = vec![0.0_f64; mesh.vertex_count];

    for_each_stencil(mesh, params, pairs, |stencil| {
        let (Some(now), Some(start)) = (
            stencil.gather(state.positions, state.body),
            stencil.gather(state.start, state.body_start),
        ) else {
            return;
        };
        let Some(frame) = lagged_contact(stencil, &now, stiffness) else {
            return;
        };
        let y = tangential_slip(&frame, &now, &start).length();
        let curvature = stiffness + stencil.mu * frame.force * friction_f1_over_y(y, eps);
        let cloth_weight: f64 = frame
            .weights
            .iter()
            .zip(&stencil.body)
            .filter(|(_, is_body)| !**is_body)
            .map(|(weight, _)| weight.abs())
            .sum();
        for ((&id, &is_body), weight) in stencil.ids.iter().zip(&stencil.body).zip(frame.weights) {
            if let (false, Some(d)) = (is_body, diagonal.get_mut(id as usize)) {
                *d += curvature * weight.abs() * cloth_weight;
            }
        }
    });

    for proxy in state.proxies.iter().filter_map(ProxyFrame::new) {
        for (i, d) in diagonal.iter_mut().enumerate() {
            let (Some(&x), Some(&x_start), Some(&radius), Some(&friction)) = (
                state.positions.get(i),
                state.start.get(i),
                mesh.vertex_radius.get(i),
                mesh.vertex_friction.get(i),
            ) else {
                continue;
            };
            let d_hat = f64::from(radius);
            if let Some((gap, normal, t)) = proxy.gap(x)
                && gap < d_hat
            {
                let force = stiffness * (d_hat - gap);
                let relative = (x - x_start) - proxy.motion(t);
                let y = (relative - normal * normal.dot(relative)).length();
                let mu = 0.5 * (f64::from(friction) + proxy.friction);
                *d += stiffness + mu * force * friction_f1_over_y(y, eps);
            }
        }
    }
    diagonal
}

// ---------------------------------------------------------------------------------------------------------
// Triangle intersection counter
// ---------------------------------------------------------------------------------------------------------

/// Whether the open segment `(p, q)` passes through triangle `tri`.
fn segment_pierces_triangle(p: DVec3, q: DVec3, tri: &[DVec3; 3]) -> bool {
    let normal = (tri[1] - tri[0]).cross(tri[2] - tri[0]);
    let side_p = normal.dot(p - tri[0]);
    let side_q = normal.dot(q - tri[0]);
    if !((side_p > 0.0 && side_q < 0.0) || (side_p < 0.0 && side_q > 0.0)) {
        return false;
    }
    // Signed volumes of the segment with each triangle edge: all of one sign when the line passes inside.
    let dir = q - p;
    let s0 = dir.dot((tri[0] - p).cross(tri[1] - p));
    let s1 = dir.dot((tri[1] - p).cross(tri[2] - p));
    let s2 = dir.dot((tri[2] - p).cross(tri[0] - p));
    (s0 >= 0.0 && s1 >= 0.0 && s2 >= 0.0) || (s0 <= 0.0 && s1 <= 0.0 && s2 <= 0.0)
}

/// Whether two triangles intersect: an edge of one passes through the other.
///
/// Coplanar triangles and triangles that only touch along the plane of the other do not count.
#[must_use]
pub fn triangles_intersect(a: [DVec3; 3], b: [DVec3; 3]) -> bool {
    let edges = |t: &[DVec3; 3]| [(t[0], t[1]), (t[1], t[2]), (t[2], t[0])];
    edges(&a).iter().any(|&(p, q)| segment_pierces_triangle(p, q, &b))
        || edges(&b).iter().any(|&(p, q)| segment_pierces_triangle(p, q, &a))
}

/// Number of intersecting triangle pairs, the measure of the step truncation acceptance (spec 55 § 11.5).
///
/// Pairs that share a vertex, or have a vertex of one stitched to a vertex of the other, are adjacent and
/// not counted. Triangles that name a vertex outside `positions` are skipped.
#[must_use]
pub fn count_triangle_intersections(
    positions: &[Vec3],
    triangles: &[[u32; 3]],
    stitches: &[[u32; 2]],
) -> u32 {
    let mut links: Vec<[u32; 2]> = stitches
        .iter()
        .flat_map(|s| [[s[0], s[1]], [s[1], s[0]]])
        .collect();
    links.sort_unstable();
    let corners: Vec<Option<[DVec3; 3]>> = triangles
        .iter()
        .map(|t| {
            Some([
                positions.get(t[0] as usize)?.as_dvec3(),
                positions.get(t[1] as usize)?.as_dvec3(),
                positions.get(t[2] as usize)?.as_dvec3(),
            ])
        })
        .collect();
    let bounds: Vec<(DVec3, DVec3)> = corners
        .iter()
        .map(|c| {
            c.map_or((DVec3::ZERO, DVec3::ZERO), |c| {
                (c[0].min(c[1]).min(c[2]), c[0].max(c[1]).max(c[2]))
            })
        })
        .collect();

    let mut count = 0_u32;
    for (i, (ta, ca)) in triangles.iter().zip(&corners).enumerate() {
        let Some(ca) = ca else {
            continue;
        };
        let (min_a, max_a) = bounds[i];
        for (j, (tb, cb)) in triangles.iter().zip(&corners).enumerate().skip(i + 1) {
            let Some(cb) = cb else {
                continue;
            };
            let (min_b, max_b) = bounds[j];
            if min_a.cmpgt(max_b).any() || min_b.cmpgt(max_a).any() {
                continue;
            }
            let adjacent = ta
                .iter()
                .any(|&u| tb.iter().any(|&v| u == v || links.binary_search(&[u, v]).is_ok()));
            if !adjacent && triangles_intersect(*ca, *cb) {
                count += 1;
            }
        }
    }
    count
}

// ---------------------------------------------------------------------------------------------------------
// GPU passes
// ---------------------------------------------------------------------------------------------------------

#[cfg(feature = "cloth-gpu")]
pub use gpu::{GpuContact, read_buffer_vec3s, read_status_flags};
#[cfg(feature = "cloth-gpu")]
pub(in crate::cloth::learned) use gpu::{layout_entries, write_points};

#[cfg(feature = "cloth-gpu")]
mod gpu {
    use glam::Vec3;
    use tracing::debug_span;
    use wgpu::util::DeviceExt;

    use super::{
        BodyProxy, CONTACT_SHADERS, ContactMesh, ContactPairs, ContactParams, ContactStats, GpuBodyProxy,
        GpuContactParams, GpuPairParams, MAX_BODY_PROXIES, PAIR_DISTANCE_MARGIN,
    };
    use crate::cloth::learned::LearnedEnergyError;
    use crate::cloth::learned::gpu_energy::LearnedEnergyBuffers;
    use crate::cloth::learned::lbvh::{
        GpuLbvh, Kernels, LbvhPipelines, bind_buffers, build_kernels, dispatch, read_buffer_words,
        storage_buffer, storage_entry, uniform_buffer, uniform_entry, workgroups_1d,
    };

    /// Words of the stats buffer: five pair counts, dropped pairs, stack overflows, one spare.
    const STATS_WORDS: u64 = 8;
    /// Bytes of one `vec4<f32>` point.
    const POINT_BYTES: u64 = 16;

    /// `PairParams.counts.w`: a query is a point, a target a triangle.
    const MODE_VERTEX_TRIANGLE: u32 = 0;
    /// `PairParams.counts.w`: a query is a cloth edge, a target an edge.
    const MODE_EDGE_EDGE: u32 = 1;
    /// `PairParams.bases.y` bit: target points are cloth positions.
    const PAIR_TARGET_CLOTH: u32 = 1;
    /// `PairParams.bases.y` bit: query points come from the auxiliary point buffer.
    const PAIR_QUERY_AUX: u32 = 2;
    /// `PairParams.bases.y` bit: both sides are the cloth, so the exclusion table applies.
    const PAIR_SELF: u32 = 4;
    /// `ContactParams.counts.w` bit: the first pair index is a body vertex.
    const CONTACT_POINT_IS_BODY: u32 = 1;
    /// `ContactParams.counts.w` bit: the second pair index is a body primitive.
    const CONTACT_TARGET_IS_BODY: u32 = 2;

    /// Layout entries of a module whose bindings are one uniform buffer at 0, then `read_only`
    /// read-only storage buffers, then `read_write` writable storage buffers.
    pub(in crate::cloth::learned) fn layout_entries(
        read_only: u32,
        read_write: u32,
    ) -> Vec<wgpu::BindGroupLayoutEntry> {
        let mut entries = vec![uniform_entry(0)];
        entries.extend((1..=read_only).map(|binding| storage_entry(binding, true)));
        entries.extend((1..=read_write).map(|offset| storage_entry(read_only + offset, false)));
        entries
    }

    /// A storage buffer holding `contents`, padded to at least one `vec4`.
    pub(in crate::cloth::learned) fn storage_buffer_init(
        device: &wgpu::Device,
        label: &str,
        contents: &[u8],
    ) -> wgpu::Buffer {
        let usage = wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::COPY_SRC;
        if contents.len() >= POINT_BYTES as usize {
            return device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some(label),
                contents,
                usage,
            });
        }
        let mut padded = [0_u8; POINT_BYTES as usize];
        padded[..contents.len()].copy_from_slice(contents);
        device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some(label),
            contents: &padded,
            usage,
        })
    }

    /// Writes `points` as `vec4<f32>` elements starting at element `first` of `buffer`.
    pub(in crate::cloth::learned) fn write_points(
        queue: &wgpu::Queue,
        buffer: &wgpu::Buffer,
        first: u64,
        points: &[Vec3],
    ) {
        if points.is_empty() {
            return;
        }
        let packed: Vec<[f32; 4]> = points.iter().map(|p| [p.x, p.y, p.z, 0.0]).collect();
        queue.write_buffer(buffer, first * POINT_BYTES, bytemuck::cast_slice(&packed));
    }

    /// Reads `count` points of an `array<vec4<f32>>` buffer back to the CPU, waiting for the device.
    ///
    /// # Errors
    ///
    /// Returns [`LearnedEnergyError::ReadBack`] when the buffer cannot be mapped.
    pub fn read_buffer_vec3s(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        buffer: &wgpu::Buffer,
        count: usize,
    ) -> Result<Vec<Vec3>, LearnedEnergyError> {
        if count == 0 {
            return Ok(Vec::new());
        }
        let words = read_buffer_words(device, queue, buffer, 4 * count as u64)?;
        Ok(words
            .as_chunks::<4>()
            .0
            .iter()
            .map(|w| Vec3::new(f32::from_bits(w[0]), f32::from_bits(w[1]), f32::from_bits(w[2])))
            .collect())
    }

    /// Reads the status bitmask (`status[0]`) of the shared energy buffers, waiting for the device.
    ///
    /// # Errors
    ///
    /// Returns [`LearnedEnergyError::ReadBack`] when the buffer cannot be mapped.
    pub fn read_status_flags(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        buffers: &LearnedEnergyBuffers,
    ) -> Result<u32, LearnedEnergyError> {
        let words = read_buffer_words(device, queue, &buffers.status, 1)?;
        Ok(words.first().copied().unwrap_or(0))
    }

    fn count_u32(value: usize, what: &str) -> Result<u32, LearnedEnergyError> {
        u32::try_from(value).map_err(|_| LearnedEnergyError::InvalidMesh(format!("too many {what}")))
    }

    fn length_check(field: &'static str, expected: u32, actual: usize) -> Result<(), LearnedEnergyError> {
        if actual == expected as usize {
            return Ok(());
        }
        Err(LearnedEnergyError::StateLengthMismatch {
            field,
            expected: expected as usize,
            actual,
        })
    }

    /// One of the five pair sets on the device.
    pub(in crate::cloth::learned) struct GpuPairSet {
        /// Pair list: a header at index 0 (`x` = pair count), then `capacity` pairs.
        pub pairs: wgpu::Buffer,
        /// Primitives the second index of a pair refers to.
        pub prims: wgpu::Buffer,
        /// Most pairs the list holds.
        pub capacity: u32,
        /// Workgroups that cover `capacity` pairs.
        pub groups: u32,
        /// Whether a pair holds two edges (otherwise a point and a triangle).
        pub edge_edge: bool,
        /// Whether the first index of a pair is a body vertex.
        pub point_is_body: bool,
        /// Whether the second index of a pair is a body primitive.
        pub target_is_body: bool,
        /// Whether both sides have at least one primitive; an inactive set stays empty.
        pub active: bool,
        query_groups: u32,
        extract_group: wgpu::BindGroup,
        prefix_group: wgpu::BindGroup,
        gradient_group: wgpu::BindGroup,
    }

    /// What distinguishes one pair set from another when its buffers and bind groups are built.
    struct PairSetSpec<'a> {
        label: &'static str,
        query_count: u32,
        tree: &'a GpuLbvh,
        prims: &'a wgpu::Buffer,
        capacity: u32,
        mode: u32,
        pair_flags: u32,
        target_base: u32,
        query_base: u32,
        stats_slot: u32,
        contact_flags: u32,
    }

    /// GPU contact for one garment: broad-phase trees, the five pair lists, and the contact and
    /// friction gradient passes that add into the shared energy gradient accumulator.
    ///
    /// The object reads the cloth positions of the energy buffers it was created with. Auxiliary points
    /// (cloth positions at the substep start, body mesh positions now and at the substep start) and the
    /// analytic proxies are uploaded through the `write_*` methods.
    pub struct GpuContact {
        /// Cloth vertex count.
        pub(in crate::cloth::learned) vertex_count: u32,
        /// Workgroups that cover the cloth vertices.
        pub(in crate::cloth::learned) vertex_groups: u32,
        /// Cloth positions of the energy buffers.
        pub(in crate::cloth::learned) positions: wgpu::Buffer,
        /// Auxiliary points: cloth start, body now, body start.
        pub(in crate::cloth::learned) aux: wgpu::Buffer,
        /// Cloth positions at the last pair refresh.
        pub(in crate::cloth::learned) x_ref: wgpu::Buffer,
        /// Per-vertex contact radius, friction, layer and pin flag.
        pub(in crate::cloth::learned) contact_static: wgpu::Buffer,
        /// Analytic body proxies; the list ends at the first negative radius.
        pub(in crate::cloth::learned) proxies: wgpu::Buffer,
        /// Cloth edges as queries of the edge-edge sets.
        pub(in crate::cloth::learned) cloth_edges: wgpu::Buffer,
        /// The five pair sets in stats order.
        pub(in crate::cloth::learned) sets: Vec<GpuPairSet>,
        body_vertex_count: u32,
        stats: wgpu::Buffer,
        lbvh: LbvhPipelines,
        trees: Vec<GpuLbvh>,
        pair_kernels: Kernels,
        prefix_kernels: Kernels,
        vt_kernels: Kernels,
        ee_kernels: Kernels,
        proxy_kernels: Kernels,
        proxy_group: wgpu::BindGroup,
        body: Vec<Vec3>,
        body_at_refresh: Option<Vec<Vec3>>,
    }

    impl GpuContact {
        /// Creates the contact buffers, trees and pipelines of `mesh` next to the energy buffers.
        ///
        /// # Errors
        ///
        /// Returns [`LearnedEnergyError::InvalidMesh`] when `mesh` is inconsistent, empty, or does not
        /// match the vertex count of `energy`, and [`LearnedEnergyError::DispatchTooLarge`] when a pair
        /// capacity needs more workgroups than one dispatch allows.
        pub fn new(
            device: &wgpu::Device,
            mesh: &ContactMesh,
            params: &ContactParams,
            energy: &LearnedEnergyBuffers,
        ) -> Result<Self, LearnedEnergyError> {
            mesh.validate()?;
            let vertex_count = count_u32(mesh.vertex_count, "cloth vertices")?;
            if vertex_count == 0 || vertex_count != energy.vertex_count {
                return Err(LearnedEnergyError::InvalidMesh(format!(
                    "contact mesh has {vertex_count} vertices, the energy buffers {}",
                    energy.vertex_count
                )));
            }
            let body_vertex_count = count_u32(mesh.body_vertex_count, "body vertices")?;
            let aux_points = u64::from(vertex_count) + 2 * u64::from(body_vertex_count);
            if aux_points > u64::from(u32::MAX) {
                return Err(LearnedEnergyError::InvalidMesh(
                    "too many body vertices".to_owned(),
                ));
            }
            let edge_count = count_u32(mesh.edges.len(), "cloth edges")?;
            let vertex_groups = workgroups_1d(vertex_count)?;

            let contact_static: Vec<[f32; 4]> = (0..mesh.vertex_count)
                .map(|v| {
                    [
                        mesh.vertex_radius[v],
                        mesh.vertex_friction[v],
                        mesh.vertex_layer[v] as f32,
                        f32::from(u8::from(mesh.vertex_pinned[v])),
                    ]
                })
                .collect();
            let cloth_triangles: Vec<[u32; 4]> = mesh
                .triangles
                .iter()
                .zip(&mesh.triangle_layers)
                .map(|(t, &layer)| [t[0], t[1], t[2], layer])
                .collect();
            let cloth_edges: Vec<[u32; 4]> = mesh
                .edges
                .iter()
                .map(|e| [e[0], e[1], e[1], mesh.vertex_layer[e[0] as usize]])
                .collect();
            let body_triangles: Vec<[u32; 4]> = mesh
                .body_triangles
                .iter()
                .map(|t| [t[0], t[1], t[2], 0])
                .collect();
            let body_edges: Vec<[u32; 4]> = mesh.body_edges.iter().map(|e| [e[0], e[1], e[1], 0]).collect();
            let inactive_proxies = [GpuBodyProxy {
                a_radius: [0.0, 0.0, 0.0, -1.0],
                ..GpuBodyProxy::default()
            }; MAX_BODY_PROXIES];

            let upload = |label: &str, bytes: &[u8]| storage_buffer_init(device, label, bytes);
            let contact_static = upload("cloth_contact_static", bytemuck::cast_slice(&contact_static));
            let cloth_triangle_buffer = upload(
                "cloth_contact_cloth_triangles",
                bytemuck::cast_slice(&cloth_triangles),
            );
            let cloth_edge_buffer = upload("cloth_contact_cloth_edges", bytemuck::cast_slice(&cloth_edges));
            // The self edge-edge set binds the edges twice, as queries and as targets; a second copy
            // keeps every binding of a pass on its own buffer.
            let cloth_edge_targets = upload(
                "cloth_contact_cloth_edge_targets",
                bytemuck::cast_slice(&cloth_edges),
            );
            let body_triangle_buffer = upload(
                "cloth_contact_body_triangles",
                bytemuck::cast_slice(&body_triangles),
            );
            let body_edge_buffer = upload("cloth_contact_body_edges", bytemuck::cast_slice(&body_edges));
            let two_ring = upload(
                "cloth_contact_two_ring",
                bytemuck::cast_slice(&mesh.two_ring.gpu_words()),
            );
            let proxies = upload("cloth_contact_proxies", bytemuck::cast_slice(&inactive_proxies));
            let aux = storage_buffer(device, "cloth_contact_aux", 4 * aux_points);
            let x_ref = storage_buffer(device, "cloth_contact_x_ref", 4 * u64::from(vertex_count));
            let stats = storage_buffer(device, "cloth_contact_stats", STATS_WORDS);
            let most_queries = vertex_count.max(edge_count).max(body_vertex_count);
            let slots = storage_buffer(device, "cloth_contact_slots", 2 * u64::from(most_queries));

            let reach = params.query_radius * PAIR_DISTANCE_MARGIN;
            let half = 0.5 * reach;
            let lbvh = LbvhPipelines::new(device);
            let tree = |points: &wgpu::Buffer, prims: &wgpu::Buffer, count: usize, base: u32| {
                GpuLbvh::new(
                    device,
                    &lbvh,
                    points,
                    prims,
                    count_u32(count, "primitives")?,
                    base,
                    half,
                )
            };
            let cloth_triangle_tree = tree(
                &energy.positions,
                &cloth_triangle_buffer,
                cloth_triangles.len(),
                0,
            )?;
            let cloth_edge_tree = tree(&energy.positions, &cloth_edge_targets, cloth_edges.len(), 0)?;
            let body_triangle_tree = tree(&aux, &body_triangle_buffer, body_triangles.len(), vertex_count)?;
            let body_edge_tree = tree(&aux, &body_edge_buffer, body_edges.len(), vertex_count)?;

            let source = |index: usize| CONTACT_SHADERS[index].1;
            let pair_kernels = build_kernels(
                device,
                "cloth_contact_pairs",
                source(0),
                &["pairs_count", "pairs_write"],
                &layout_entries(6, 2),
            );
            let prefix_kernels = build_kernels(
                device,
                "cloth_contact_prefix",
                source(1),
                &["stats_clear", "prefix_main"],
                &layout_entries(0, 3),
            );
            let proxy_kernels = build_kernels(
                device,
                "cloth_contact_proxy",
                source(2),
                &["proxy_main"],
                &layout_entries(4, 2),
            );
            let vt_kernels = build_kernels(
                device,
                "cloth_contact_vt",
                source(3),
                &["vt_main"],
                &layout_entries(5, 2),
            );
            let ee_kernels = build_kernels(
                device,
                "cloth_contact_ee",
                source(4),
                &["ee_main"],
                &layout_entries(6, 2),
            );

            let contact_params = |capacity: u32, flags: u32| GpuContactParams {
                counts: [vertex_count, capacity, 0, flags],
                bases: [0, vertex_count, vertex_count + body_vertex_count, 0],
                material: [
                    params.k_contact,
                    params.layer_gap,
                    params.body_radius,
                    params.body_friction,
                ],
                friction: [params.slip_epsilon(), 0.0, 0.0, 0.0],
            };
            let specs = [
                PairSetSpec {
                    label: "cloth_contact_vt",
                    query_count: vertex_count,
                    tree: &cloth_triangle_tree,
                    prims: &cloth_triangle_buffer,
                    capacity: params.max_vt_pairs,
                    mode: MODE_VERTEX_TRIANGLE,
                    pair_flags: PAIR_TARGET_CLOTH | PAIR_SELF,
                    target_base: 0,
                    query_base: 0,
                    stats_slot: 0,
                    contact_flags: 0,
                },
                PairSetSpec {
                    label: "cloth_contact_ee",
                    query_count: edge_count,
                    tree: &cloth_edge_tree,
                    prims: &cloth_edge_targets,
                    capacity: params.max_ee_pairs,
                    mode: MODE_EDGE_EDGE,
                    pair_flags: PAIR_TARGET_CLOTH | PAIR_SELF,
                    target_base: 0,
                    query_base: 0,
                    stats_slot: 1,
                    contact_flags: 0,
                },
                PairSetSpec {
                    label: "cloth_contact_body_vt",
                    query_count: vertex_count,
                    tree: &body_triangle_tree,
                    prims: &body_triangle_buffer,
                    capacity: params.max_vt_pairs,
                    mode: MODE_VERTEX_TRIANGLE,
                    pair_flags: 0,
                    target_base: vertex_count,
                    query_base: 0,
                    stats_slot: 2,
                    contact_flags: CONTACT_TARGET_IS_BODY,
                },
                PairSetSpec {
                    label: "cloth_contact_body_ee",
                    query_count: edge_count,
                    tree: &body_edge_tree,
                    prims: &body_edge_buffer,
                    capacity: params.max_ee_pairs,
                    mode: MODE_EDGE_EDGE,
                    pair_flags: 0,
                    target_base: vertex_count,
                    query_base: 0,
                    stats_slot: 3,
                    contact_flags: CONTACT_TARGET_IS_BODY,
                },
                PairSetSpec {
                    label: "cloth_contact_body_tv",
                    query_count: body_vertex_count,
                    tree: &cloth_triangle_tree,
                    prims: &cloth_triangle_buffer,
                    capacity: params.max_vt_pairs,
                    mode: MODE_VERTEX_TRIANGLE,
                    pair_flags: PAIR_TARGET_CLOTH | PAIR_QUERY_AUX,
                    target_base: 0,
                    query_base: vertex_count,
                    stats_slot: 4,
                    contact_flags: CONTACT_POINT_IS_BODY,
                },
            ];
            let mut sets = Vec::with_capacity(specs.len());
            for spec in &specs {
                let edge_edge = spec.mode == MODE_EDGE_EDGE;
                let pairs = storage_buffer(device, spec.label, 2 * (u64::from(spec.capacity) + 1));
                let pair_params = uniform_buffer(
                    device,
                    spec.label,
                    bytemuck::bytes_of(&GpuPairParams {
                        counts: [spec.query_count, spec.tree.prim_count(), spec.capacity, spec.mode],
                        bases: [
                            spec.target_base,
                            spec.pair_flags,
                            spec.stats_slot,
                            spec.query_base,
                        ],
                        radii: [half, reach, 0.0, 0.0],
                    }),
                );
                let gradient_params = uniform_buffer(
                    device,
                    spec.label,
                    bytemuck::bytes_of(&contact_params(spec.capacity, spec.contact_flags)),
                );
                let extract_group = bind_buffers(
                    device,
                    spec.label,
                    &pair_kernels,
                    &[
                        &pair_params,
                        &energy.positions,
                        &aux,
                        &cloth_edge_buffer,
                        spec.prims,
                        spec.tree.nodes(),
                        &two_ring,
                        &slots,
                        &pairs,
                    ],
                );
                let prefix_group = bind_buffers(
                    device,
                    spec.label,
                    &prefix_kernels,
                    &[&pair_params, &slots, &pairs, &stats],
                );
                let gradient_group = if edge_edge {
                    bind_buffers(
                        device,
                        spec.label,
                        &ee_kernels,
                        &[
                            &gradient_params,
                            &energy.positions,
                            &aux,
                            &contact_static,
                            &cloth_edge_buffer,
                            spec.prims,
                            &pairs,
                            &energy.grad_acc,
                            &energy.status,
                        ],
                    )
                } else {
                    bind_buffers(
                        device,
                        spec.label,
                        &vt_kernels,
                        &[
                            &gradient_params,
                            &energy.positions,
                            &aux,
                            &contact_static,
                            spec.prims,
                            &pairs,
                            &energy.grad_acc,
                            &energy.status,
                        ],
                    )
                };
                sets.push(GpuPairSet {
                    pairs,
                    prims: spec.prims.clone(),
                    capacity: spec.capacity,
                    groups: workgroups_1d(spec.capacity)?,
                    edge_edge,
                    point_is_body: spec.contact_flags & CONTACT_POINT_IS_BODY != 0,
                    target_is_body: spec.contact_flags & CONTACT_TARGET_IS_BODY != 0,
                    active: spec.query_count > 0 && spec.tree.prim_count() > 0,
                    query_groups: workgroups_1d(spec.query_count)?,
                    extract_group,
                    prefix_group,
                    gradient_group,
                });
            }

            let proxy_params = uniform_buffer(
                device,
                "cloth_contact_proxy",
                bytemuck::bytes_of(&contact_params(0, 0)),
            );
            let proxy_group = bind_buffers(
                device,
                "cloth_contact_proxy",
                &proxy_kernels,
                &[
                    &proxy_params,
                    &energy.positions,
                    &aux,
                    &contact_static,
                    &proxies,
                    &energy.grad_acc,
                    &energy.status,
                ],
            );

            Ok(Self {
                vertex_count,
                vertex_groups,
                positions: energy.positions.clone(),
                aux,
                x_ref,
                contact_static,
                proxies,
                cloth_edges: cloth_edge_buffer,
                sets,
                body_vertex_count,
                stats,
                lbvh,
                trees: vec![
                    cloth_triangle_tree,
                    cloth_edge_tree,
                    body_triangle_tree,
                    body_edge_tree,
                ],
                pair_kernels,
                prefix_kernels,
                vt_kernels,
                ee_kernels,
                proxy_kernels,
                proxy_group,
                body: vec![Vec3::ZERO; body_vertex_count as usize],
                body_at_refresh: None,
            })
        }

        /// Uploads the cloth positions at the start of the substep, the reference of friction slip.
        ///
        /// # Errors
        ///
        /// Returns [`LearnedEnergyError::StateLengthMismatch`] when `start` is not one point per vertex.
        pub fn write_substep_start(
            &self,
            queue: &wgpu::Queue,
            start: &[Vec3],
        ) -> Result<(), LearnedEnergyError> {
            length_check("substep start", self.vertex_count, start.len())?;
            write_points(queue, &self.aux, 0, start);
            Ok(())
        }

        /// Uploads the body mesh vertices now and at the start of the substep.
        ///
        /// # Errors
        ///
        /// Returns [`LearnedEnergyError::StateLengthMismatch`] when a slice is not one point per body
        /// vertex.
        pub fn write_body(
            &mut self,
            queue: &wgpu::Queue,
            body: &[Vec3],
            body_start: &[Vec3],
        ) -> Result<(), LearnedEnergyError> {
            length_check("body", self.body_vertex_count, body.len())?;
            length_check("body start", self.body_vertex_count, body_start.len())?;
            let body_base = u64::from(self.vertex_count);
            write_points(queue, &self.aux, body_base, body);
            write_points(
                queue,
                &self.aux,
                body_base + u64::from(self.body_vertex_count),
                body_start,
            );
            self.body.clear();
            self.body.extend_from_slice(body);
            Ok(())
        }

        /// Uploads the analytic body proxies. Proxies with a negative radius are left out.
        ///
        /// # Errors
        ///
        /// Returns [`LearnedEnergyError::InvalidMesh`] for more than [`MAX_BODY_PROXIES`] proxies.
        pub fn write_proxies(
            &self,
            queue: &wgpu::Queue,
            proxies: &[BodyProxy],
        ) -> Result<(), LearnedEnergyError> {
            if proxies.len() > MAX_BODY_PROXIES {
                return Err(LearnedEnergyError::InvalidMesh(format!(
                    "{} body proxies exceed {MAX_BODY_PROXIES}",
                    proxies.len()
                )));
            }
            let mut packed = [GpuBodyProxy {
                a_radius: [0.0, 0.0, 0.0, -1.0],
                ..GpuBodyProxy::default()
            }; MAX_BODY_PROXIES];
            let active = proxies.iter().filter(|proxy| proxy.radius >= 0.0);
            for (slot, proxy) in packed.iter_mut().zip(active) {
                *slot = proxy.to_gpu();
            }
            queue.write_buffer(&self.proxies, 0, bytemuck::cast_slice(&packed));
            Ok(())
        }

        /// Encodes a pair refresh at the current cloth and body positions: stores the cloth positions
        /// as the truncation reference, rebuilds the four trees, and extracts the five pair sets.
        ///
        /// Pairs that do not fit a list are counted in [`ContactStats::dropped_contact_pairs`]; the
        /// kept pairs are the same on every run.
        ///
        /// # Errors
        ///
        /// Returns [`LearnedEnergyError::DispatchTooLarge`] when a tree pass needs more workgroups than
        /// one dispatch allows.
        pub fn encode_refresh(
            &mut self,
            encoder: &mut wgpu::CommandEncoder,
        ) -> Result<(), LearnedEnergyError> {
            let _span = debug_span!(target: "regia_physics", "cloth_learned_contact_refresh").entered();
            encoder.copy_buffer_to_buffer(
                &self.positions,
                0,
                &self.x_ref,
                0,
                u64::from(self.vertex_count) * POINT_BYTES,
            );
            for tree in &self.trees {
                tree.encode_build(&self.lbvh, encoder)?;
            }
            if let Some(first) = self.sets.first() {
                dispatch(
                    encoder,
                    "cloth_contact_stats_clear",
                    &self.prefix_kernels,
                    0,
                    &first.prefix_group,
                    1,
                );
            }
            for set in self.sets.iter().filter(|set| set.active) {
                dispatch(
                    encoder,
                    "cloth_contact_pairs_count",
                    &self.pair_kernels,
                    0,
                    &set.extract_group,
                    set.query_groups,
                );
                dispatch(
                    encoder,
                    "cloth_contact_pairs_prefix",
                    &self.prefix_kernels,
                    1,
                    &set.prefix_group,
                    1,
                );
                dispatch(
                    encoder,
                    "cloth_contact_pairs_write",
                    &self.pair_kernels,
                    1,
                    &set.extract_group,
                    set.query_groups,
                );
            }
            self.body_at_refresh = Some(self.body.clone());
            Ok(())
        }

        /// Encodes the contact and friction gradient passes of the proxies and the five pair sets.
        ///
        /// The passes add into the gradient accumulator of the energy buffers, so they belong between
        /// the energy clear and resolve passes. Friction slip is measured from the positions given to
        /// [`Self::write_substep_start`]; the friction normal and normal force use the current
        /// positions.
        ///
        /// # Errors
        ///
        /// Reserved for dispatch limits; the current passes do not fail.
        pub fn encode_contact_gradients(
            &self,
            encoder: &mut wgpu::CommandEncoder,
        ) -> Result<(), LearnedEnergyError> {
            let _span = debug_span!(target: "regia_physics", "cloth_learned_contact_gradients").entered();
            dispatch(
                encoder,
                "cloth_contact_proxy",
                &self.proxy_kernels,
                0,
                &self.proxy_group,
                self.vertex_groups,
            );
            for set in self.sets.iter().filter(|set| set.active) {
                let (label, kernels) = if set.edge_edge {
                    ("cloth_contact_ee", &self.ee_kernels)
                } else {
                    ("cloth_contact_vt", &self.vt_kernels)
                };
                dispatch(encoder, label, kernels, 0, &set.gradient_group, set.groups);
            }
            Ok(())
        }

        /// Reads the pair counts, the dropped pair count and the traversal stack overflow count of the
        /// last refresh, waiting for the device.
        ///
        /// # Errors
        ///
        /// Returns [`LearnedEnergyError::ReadBack`] when the buffer cannot be mapped.
        pub fn read_stats(
            &self,
            device: &wgpu::Device,
            queue: &wgpu::Queue,
        ) -> Result<ContactStats, LearnedEnergyError> {
            let words = read_buffer_words(device, queue, &self.stats, STATS_WORDS)?;
            let word = |index: usize| words.get(index).copied().unwrap_or(0);
            Ok(ContactStats {
                vt_pairs: word(0),
                ee_pairs: word(1),
                body_vt_pairs: word(2),
                body_ee_pairs: word(3),
                body_tv_pairs: word(4),
                dropped_contact_pairs: word(5),
                traversal_stack_overflows: word(6),
            })
        }

        /// Reads the five pair lists and the stats of the last refresh, waiting for the device.
        ///
        /// # Errors
        ///
        /// Returns [`LearnedEnergyError::ReadBack`] when a buffer cannot be mapped.
        pub fn read_pairs(
            &self,
            device: &wgpu::Device,
            queue: &wgpu::Queue,
        ) -> Result<ContactPairs, LearnedEnergyError> {
            let stats = self.read_stats(device, queue)?;
            let counts = [
                stats.vt_pairs,
                stats.ee_pairs,
                stats.body_vt_pairs,
                stats.body_ee_pairs,
                stats.body_tv_pairs,
            ];
            let mut lists: [Vec<[u32; 2]>; 5] = Default::default();
            for ((set, &count), list) in self.sets.iter().zip(&counts).zip(&mut lists) {
                let count = u64::from(count.min(set.capacity));
                if count == 0 {
                    continue;
                }
                let words = read_buffer_words(device, queue, &set.pairs, 2 * (count + 1))?;
                if let Some(body) = words.get(2..) {
                    *list = body.as_chunks::<2>().0.to_vec();
                }
            }
            let [vt, ee, body_vt, body_ee, body_tv] = lists;
            Ok(ContactPairs {
                vt,
                ee,
                body_vt,
                body_ee,
                body_tv,
                stats,
            })
        }

        /// Largest distance a body mesh vertex has moved since the last pair refresh, in meters.
        ///
        /// Infinite before the first refresh. The caller refreshes the pairs when this reaches the
        /// refresh radius, the body's share of the displacement rule of spec 55 § 11.5.
        #[must_use]
        pub fn body_displacement_since_refresh(&self) -> f32 {
            let Some(reference) = &self.body_at_refresh else {
                return f32::INFINITY;
            };
            self.body
                .iter()
                .zip(reference)
                .map(|(now, then)| now.distance(*then))
                .fold(0.0, f32::max)
        }
    }
}
