// SPDX-License-Identifier: MPL-2.0
// Sources:
// - J. F. O'Brien and J. K. Hodgins, "Graphical Modeling and Animation of Brittle Fracture",
//   ACM SIGGRAPH 1999 (separation tensor and maximum principal tensile stress fracture plane).
// - T. Pfaff, R. Narain, J. M. de Joya, and J. F. O'Brien, "Adaptive Tearing and Cracking of
//   Thin Sheets", ACM Transactions on Graphics (SIGGRAPH) 33(4), 2014 (stress-guided triangle
//   splitting, sliver snapping, crack-tip propagation).
// Original code (spec 55 § 2.5, ADR-17299).

//! Stress-guided re-meshed cloth tearing on top of the XPBD cloth solver.
//!
//! Unlike per-edge tearing (which deactivates over-strained distance links and hides whole
//! triangles), re-meshed tearing evaluates the 2D deformation gradient and principal tensile
//! stress per triangle, assembles the O'Brien-Hodgins separation tensor per free vertex (with a
//! crack-tip tensile stress fallback per Pfaff et al. 2014), duplicates the fracture vertex,
//! bisects triangles straddling the orthogonal fracture plane along with their opposite neighbors
//! (maintaining a conforming mesh with zero T-junctions), interpolates UVs and pose maps,
//! conserves mass across the split neighborhood, and rebuilds local distance, membrane and
//! dihedral bending constraints.
//!
//! Per-step remeshing is bounded by [`RemeshTearParams::max_splits_per_step`] and
//! [`RemeshTearParams::max_added_particles`]; once the remesh budget for a step is spent,
//! remaining over-strained links can fall back to the shipped per-edge cut.

use regia_core::math::{Vec2, Vec3};

use super::asset::MAX_ASSET_PARTICLES;
use super::membrane::{Membrane, MembraneMaterial};
use super::{
    BendConstraint, ClothError, ClothParticle, ClothSolver, ClothTorn, Contact, DistanceConstraint, EPSILON,
    MEASURED_ONLY, PoseTarget, dihedral, finite, non_negative,
};

/// Default hard cap on particles created by remeshing on one solver.
pub const DEFAULT_MAX_ADDED_PARTICLES: u32 = 4096;
/// Minimum 2D rest area (in m^2) accepted for a child triangle produced by a remesh split.
const MIN_CHILD_AREA: f32 = 1.0e-9;
/// Mass assigned to an isolated free particle with no remaining incident visible triangles (kg).
const LONE_VERTEX_MASS: f32 = 1.0e-3;
/// Fixed cyclic Jacobi sweep count for deterministic 3x3 symmetric eigendecomposition.
const JACOBI_SWEEPS: usize = 12;

/// Configuration for stress-guided re-meshed cloth tearing (spec 55 § 2.5, ADR-17299).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RemeshTearParams {
    /// Whether stress-guided re-meshed tearing runs at the end of each fixed step.
    pub enabled: bool,
    /// Critical principal stretch ratio above which fracture initiates or propagates
    /// (finite and greater than 1.0; e.g., `1.5` corresponds to 50 % principal tensile stretch).
    pub toughness: f32,
    /// Maximum number of vertex/triangle remesh fracture splits executed per fixed step.
    /// When spent in a step (or set to 0), remaining over-strained links may fall back to
    /// per-edge cutting when [`Self::fallback_per_edge`] is true.
    pub max_splits_per_step: u32,
    /// Hard cap on total particles added by remeshing on one solver (bounds memory and prevents
    /// runaway refinement; default [`DEFAULT_MAX_ADDED_PARTICLES`]).
    pub max_added_particles: u32,
    /// Minimum rest edge length in meters permitted when bisecting an edge along a fracture plane
    /// (non-negative). For distance springs it also bounds each child triangle's shortest
    /// rest altitude so small spring errors cannot dominate the deformation gradient.
    pub min_edge_length: f32,
    /// Relative snap fraction in `[0.0, 0.5)`: when a fracture plane intersects an opposite edge
    /// within this fraction of an endpoint, the split snaps to that endpoint instead of creating
    /// a sliver triangle. On spring faces the shortest rest altitude must also clear
    /// this fraction of the longest child side.
    pub snap_fraction: f32,
    /// Whether to fall back to per-edge cuts in the same fixed step once the remesh budget
    /// (`max_splits_per_step` or `max_added_particles`) is spent.
    pub fallback_per_edge: bool,
    /// Maximum per-edge fallback cuts executed per fixed step when the remesh budget is spent
    /// (must be at least 1 when [`Self::fallback_per_edge`] is true).
    pub max_fallback_per_step: u32,
}

impl Default for RemeshTearParams {
    fn default() -> Self {
        Self {
            enabled: true,
            toughness: 1.5,
            max_splits_per_step: 4,
            max_added_particles: DEFAULT_MAX_ADDED_PARTICLES,
            min_edge_length: 0.005,
            snap_fraction: 0.15,
            fallback_per_edge: true,
            max_fallback_per_step: 4,
        }
    }
}

impl RemeshTearParams {
    /// Validates every field against its documented range.
    ///
    /// # Errors
    /// [`ClothError::NonFinite`] for NaN/infinity, [`ClothError::Negative`] for a negative
    /// `min_edge_length`, or [`ClothError::BadParam`] for any value outside its valid range.
    pub fn validate(&self) -> Result<(), ClothError> {
        if finite(self.toughness, "remesh_tear.toughness")? <= 1.0 {
            return Err(ClothError::BadParam {
                what: "remesh_tear.toughness",
            });
        }
        non_negative(self.min_edge_length, "remesh_tear.min_edge_length")?;
        let snap = finite(self.snap_fraction, "remesh_tear.snap_fraction")?;
        if !(0.0..0.5).contains(&snap) {
            return Err(ClothError::BadParam {
                what: "remesh_tear.snap_fraction",
            });
        }
        if self.fallback_per_edge && self.max_fallback_per_step == 0 {
            return Err(ClothError::BadParam {
                what: "remesh_tear.max_fallback_per_step",
            });
        }
        Ok(())
    }

    /// Feeds a canonical encoding of every field into `write` for deterministic state digests.
    pub(crate) fn encode(&self, write: &mut impl FnMut(&[u8])) {
        write(&[u8::from(self.enabled), u8::from(self.fallback_per_edge)]);
        write(&self.toughness.to_bits().to_le_bytes());
        write(&self.max_splits_per_step.to_le_bytes());
        write(&self.max_added_particles.to_le_bytes());
        write(&self.min_edge_length.to_bits().to_le_bytes());
        write(&self.snap_fraction.to_bits().to_le_bytes());
        write(&self.max_fallback_per_step.to_le_bytes());
    }
}

/// One stress-guided remesh fracture split executed during a fixed step (spec 55 § 2.5, ADR-17299).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ClothRemeshTear {
    /// Solver fixed-step count when the split occurred.
    pub step: u64,
    /// Original particle index that was split.
    pub vertex: usize,
    /// Newly created duplicate particle placed on the negative side of the fracture plane.
    pub duplicate_vertex: usize,
    /// World-space position of the fracture vertex at the moment of splitting.
    pub position: Vec3,
    /// Unit crack propagation direction in world space (orthogonal to [`Self::stress_normal`]).
    pub direction: Vec3,
    /// Unit maximum principal tensile stress direction (the fracture plane normal).
    pub stress_normal: Vec3,
    /// Peak principal stretch ratio among incident triangles that triggered the split.
    pub principal_stretch: f32,
    /// Number of triangles bisected across their interior by this fracture split.
    pub triangles_split: u32,
    /// Total particles created by this split (1 duplicate vertex plus 1 per bisected edge).
    pub added_particles: u32,
    /// Solver topology version immediately after this split.
    pub topology_version: u64,
}

/// Parent interpolation lineage of a particle added by remeshed tearing.
///
/// Both `parent_a` and `parent_b` are strictly smaller than `particle`, so a single linear pass
/// over [`ClothSolver::split_lineage`] propagates skinning targets, UVs and vertex maps to nested
/// splits deterministically.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SplitVertexLineage {
    /// Particle index created by remeshing.
    pub particle: usize,
    /// First parent particle index (`< particle`).
    pub parent_a: usize,
    /// Second parent particle index (`< particle`; equal to `parent_a` for a pure duplicate).
    pub parent_b: usize,
    /// Linear interpolation parameter in `[0.0, 1.0]`: `(1 - t) * parent_a + t * parent_b`.
    pub t: f32,
}

/// Cumulative counters for re-meshed tearing on a [`ClothSolver`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RemeshTearStats {
    /// Particle count before the first remesh split occurred.
    pub base_particles: usize,
    /// Particles created by remeshing (duplicates plus edge-bisection vertices).
    pub added_particles: usize,
    /// Monotonically increasing topology revision (0 before the first remesh split).
    pub topology_version: u64,
    /// Total stress-guided vertex/triangle fracture splits executed.
    pub remesh_splits: usize,
    /// Total triangles bisected across their interior.
    pub triangles_split: usize,
    /// Total per-edge cuts performed as fallback after the remesh budget was spent.
    pub fallback_cuts: usize,
}

/// Reusable scratch buffers kept on the solver so steady-state steps and repeated fracture splits
/// reuse storage without per-event temporary heap allocations.
#[derive(Debug, Clone, Default)]
struct RemeshScratch {
    /// Precomputed inverse rest shape matrix `[m00, m01, m10, m11]` and rest area per triangle.
    tri_inv_dm: Vec<([f32; 4], f32)>,
    /// Per-triangle principal stretch ratio from the scan pass.
    tri_stretch: Vec<f32>,
    /// Per-triangle world-space principal tensile stress direction.
    tri_stress_dir: Vec<Vec3>,
    /// Per-triangle tensile internal forces on its three corners (O'Brien & Hodgins 1999).
    tri_forces: Vec<[Vec3; 3]>,
    /// Scratch per-vertex rest area accumulation for density inference.
    vertex_area: Vec<f64>,
    /// CSR degree, offsets, write cursor and triangle indices for splittable vertices.
    vertex_deg: Vec<usize>,
    incident_offsets: Vec<usize>,
    incident_cursor: Vec<usize>,
    incident_tris: Vec<usize>,
    /// Peak incident principal stretch per vertex.
    peak_stretch: Vec<f32>,
    /// Ranked `(vertex, peak_stretch)` fracture candidates.
    candidates: Vec<(usize, f32)>,
    /// Classification of each triangle incident to the candidate vertex.
    classes: Vec<(usize, TriClass)>,
    /// Dense membership mask and list of vertices affected by the current split.
    affected_mask: Vec<bool>,
    affected_verts: Vec<usize>,
    /// Edges bisected by the current split (sorted by canonical `(a.min(b), a.max(b))` key).
    bisected_edges: Vec<((usize, usize), BisectedEdge)>,
    /// Flat opposite-vertex storage indexed by `BisectedEdge::opp_start..opp_end`.
    bisected_opp_cs: Vec<(usize, f32)>,
    /// Mass transfers from bisected endpoints to new midpoints.
    edge_transfers: Vec<EdgeMassTransfer>,
    /// Sorted unique visible triangle edges touching `affected_verts`.
    visible_edges: Vec<(usize, usize)>,
    /// New distance constraints appended after updating existing links.
    new_links: Vec<DistanceConstraint>,
    /// Saved compliances of deactivated bisected distance links.
    edge_compliance: Vec<((usize, usize), f32)>,
    /// Reusable buffers for `rebuild_affected_bends`.
    old_hinge_info: Vec<((usize, usize), f32, f32)>,
    kept_hinges: Vec<(usize, usize)>,
    candidate_edges: Vec<(usize, usize)>,
    edge_wings: Vec<((usize, usize), usize)>,
    /// Running post-split vertex masses for `conserve_split_masses`.
    running_mass: Vec<(usize, f64)>,
}

impl RemeshScratch {
    fn mark_affected(&mut self, v: usize) {
        if v >= self.affected_mask.len() {
            self.affected_mask.resize(v + 1, false);
        }
        if !self.affected_mask[v] {
            self.affected_mask[v] = true;
            self.affected_verts.push(v);
        }
    }

    fn is_affected(&self, v: usize) -> bool {
        self.affected_mask.get(v).copied().unwrap_or(false)
    }

    fn clear_affected(&mut self) {
        for &v in &self.affected_verts {
            self.affected_mask[v] = false;
        }
        self.affected_verts.clear();
    }
}

/// Per-solver remesh tearing state.
#[derive(Debug, Clone, Default)]
pub(super) struct RemeshState {
    pub params: Option<RemeshTearParams>,
    pub stats: RemeshTearStats,
    pub events: Vec<ClothRemeshTear>,
    /// Per-particle UV coordinates (always matches `particles.len()`).
    pub uvs: Vec<[f32; 2]>,
    /// Lineage of every particle created by remeshing (`particle >= stats.base_particles`).
    pub lineage: Vec<SplitVertexLineage>,
    /// Rest 2D pattern coordinates for every triangle in `solver.triangles`.
    pub tri_rest_2d: Vec<[[f32; 2]; 3]>,
    /// Areal mass density (kg/m^2) for every triangle; 0.0 means not yet inferred.
    pub tri_density: Vec<f32>,
    /// Membrane material for garment triangles (`None` for plain distance-link cloth).
    pub tri_membrane: Vec<Option<MembraneMaterial>>,
    /// Garment layer index of each triangle (0 for single-layer cloth).
    pub tri_layer: Vec<u8>,
    /// Whether `tri_density` and `scratch.tri_inv_dm` are up to date for the current topology.
    pub prepared: bool,
    scratch: RemeshScratch,
}

impl RemeshState {
    /// Syncs per-triangle inverse rest shape matrices, inferred densities, and scratch lengths so
    /// subsequent non-tearing steps allocate nothing.
    pub fn prepare(
        &mut self,
        particles: &[ClothParticle],
        rest: &[Vec3],
        triangles: &[[usize; 3]],
        hidden: &[bool],
        layers: &[u8],
    ) {
        let mut scratch = std::mem::take(&mut self.scratch);
        self.prepare_with_scratch(&mut scratch, particles, rest, triangles, hidden, layers);
        self.scratch = scratch;
    }

    fn prepare_with_scratch(
        &mut self,
        scratch: &mut RemeshScratch,
        particles: &[ClothParticle],
        rest: &[Vec3],
        triangles: &[[usize; 3]],
        hidden: &[bool],
        layers: &[u8],
    ) {
        if self.stats.topology_version == 0 {
            self.stats.base_particles = particles.len();
        }
        if self.uvs.len() < particles.len() {
            for p in &rest[self.uvs.len()..] {
                self.uvs.push([p.x, p.y]);
            }
        }
        if self.tri_rest_2d.len() < triangles.len() {
            for tri in &triangles[self.tri_rest_2d.len()..] {
                let p = tri.map(|i| rest[i]);
                self.tri_rest_2d.push(flatten_triangle_3d(p));
            }
        }
        if self.tri_density.len() < triangles.len() {
            self.tri_density.resize(triangles.len(), 0.0);
        }
        if self.tri_membrane.len() < triangles.len() {
            self.tri_membrane.resize(triangles.len(), None);
        }
        if self.tri_layer.len() < triangles.len() {
            for tri in &triangles[self.tri_layer.len()..] {
                let layer = layers.get(tri[0]).copied().unwrap_or(0);
                self.tri_layer.push(layer);
            }
        }
        // Infer areal densities for triangles that were added without explicit garment density.
        if self.tri_density.iter().any(|&d| d <= 0.0) {
            infer_triangle_densities(
                particles,
                triangles,
                hidden,
                &self.tri_rest_2d,
                &mut self.tri_density,
                &mut scratch.vertex_area,
            );
        }
        let tcount = triangles.len();
        scratch.tri_inv_dm.clear();
        scratch.tri_inv_dm.reserve(tcount);
        for pat in &self.tri_rest_2d {
            scratch.tri_inv_dm.push(inverse_rest_2d(pat));
        }
        scratch.tri_stretch.resize(tcount, 1.0);
        scratch.tri_stress_dir.resize(tcount, Vec3::ZERO);
        scratch.tri_forces.resize(tcount, [Vec3::ZERO; 3]);
        self.prepared = true;
    }

    pub fn push_particle_uv(&mut self, uv: [f32; 2]) {
        self.uvs.push(uv);
    }

    pub fn push_triangle_meta(
        &mut self,
        rest_2d: [[f32; 2]; 3],
        density: f32,
        membrane: Option<MembraneMaterial>,
        layer: u8,
    ) {
        self.tri_rest_2d.push(rest_2d);
        self.tri_density.push(density);
        self.tri_membrane.push(membrane);
        self.tri_layer.push(layer);
        self.prepared = false;
    }

    pub fn truncate_particles(&mut self, len: usize) {
        self.uvs.truncate(len);
        self.lineage.retain(|e| e.particle < len);
        if self.stats.topology_version == 0 {
            self.stats.base_particles = len;
        }
        self.prepared = false;
    }

    /// Expands `base_targets` (of length `base_particles`) to cover every remesh-created particle
    /// into `dst`, reusing `dst`'s allocation.
    pub fn expand_targets(&self, base_targets: &[PoseTarget], dst: &mut Vec<PoseTarget>) {
        dst.clear();
        dst.extend(base_targets.iter().map(|t| PoseTarget {
            position: t.position,
            normal: t.normal.normalize_or_zero(),
        }));
        for entry in &self.lineage {
            let a = dst[entry.parent_a];
            let b = dst[entry.parent_b];
            let t = entry.t;
            let position = if entry.parent_a == entry.parent_b || t == 0.0 {
                a.position
            } else {
                a.position.lerp(b.position, t)
            };
            let normal = if entry.parent_a == entry.parent_b || t == 0.0 {
                a.normal
            } else {
                a.normal.lerp(b.normal, t).normalize_or_zero()
            };
            dst.push(PoseTarget { position, normal });
        }
    }
}

/// Flattens a 3D rest triangle into its own orthonormal 2D material frame.
pub(super) fn flatten_triangle_3d(p: [Vec3; 3]) -> [[f32; 2]; 3] {
    let ab = p[1] - p[0];
    let ac = p[2] - p[0];
    let base = ab.length();
    if base <= EPSILON {
        return [[0.0; 2]; 3];
    }
    let along = ac.dot(ab) / base;
    let height = ab.cross(ac).length() / base;
    [[0.0, 0.0], [base, 0.0], [along, height]]
}

/// Area of a 2D rest pattern triangle.
fn rest_2d_area(pat: &[[f32; 2]; 3]) -> f32 {
    let d1x = pat[1][0] - pat[0][0];
    let d1y = pat[1][1] - pat[0][1];
    let d2x = pat[2][0] - pat[0][0];
    let d2y = pat[2][1] - pat[0][1];
    0.5 * (d1x * d2y - d1y * d2x).abs()
}

/// Precomputes `Dm^-1 = [[m00, m01], [m10, m11]]` and rest area for a 2D pattern triangle.
/// Returns zeros when the triangle is degenerate.
fn inverse_rest_2d(pat: &[[f32; 2]; 3]) -> ([f32; 4], f32) {
    let a = f64::from(pat[1][0]) - f64::from(pat[0][0]);
    let c = f64::from(pat[1][1]) - f64::from(pat[0][1]);
    let b = f64::from(pat[2][0]) - f64::from(pat[0][0]);
    let d = f64::from(pat[2][1]) - f64::from(pat[0][1]);
    let det = a * d - b * c;
    let area = 0.5 * det.abs();
    if area <= f64::from(MIN_CHILD_AREA) * 0.1 || !det.is_finite() {
        return ([0.0; 4], 0.0);
    }
    let inv = 1.0 / det;
    (
        [
            (d * inv) as f32,
            (-b * inv) as f32,
            (-c * inv) as f32,
            (a * inv) as f32,
        ],
        area as f32,
    )
}

/// Infers per-triangle areal density from particle masses so mass is conserved when triangles split.
fn infer_triangle_densities(
    particles: &[ClothParticle],
    triangles: &[[usize; 3]],
    hidden: &[bool],
    rest_2d: &[[[f32; 2]; 3]],
    densities: &mut [f32],
    vertex_area: &mut Vec<f64>,
) {
    vertex_area.clear();
    vertex_area.resize(particles.len(), 0.0);
    let mut free_mass_sum = 0.0f64;
    let mut free_count = 0usize;
    for p in particles {
        if p.inv_mass > 0.0 {
            free_mass_sum += 1.0 / f64::from(p.inv_mass);
            free_count += 1;
        }
    }
    let fallback_mass = if free_count > 0 {
        free_mass_sum / free_count as f64
    } else {
        0.05
    };
    for (ti, tri) in triangles.iter().enumerate() {
        if hidden.get(ti).copied().unwrap_or(false) {
            continue;
        }
        let area = f64::from(rest_2d_area(&rest_2d[ti]));
        for &v in tri {
            vertex_area[v] += area;
        }
    }
    for (ti, tri) in triangles.iter().enumerate() {
        if densities[ti] > 0.0 {
            continue;
        }
        let area = f64::from(rest_2d_area(&rest_2d[ti]));
        if area <= 1.0e-12 {
            densities[ti] = 0.2;
            continue;
        }
        let mut tri_mass = 0.0f64;
        for &v in tri {
            let v_area = vertex_area[v];
            if v_area <= 1.0e-12 {
                continue;
            }
            let vm = if particles[v].inv_mass > 0.0 {
                1.0 / f64::from(particles[v].inv_mass)
            } else {
                fallback_mass
            };
            tri_mass += vm * (area / v_area);
        }
        let rho = (tri_mass / area) as f32;
        densities[ti] = if rho.is_finite() && rho > 0.0 { rho } else { 0.2 };
    }
}

/// Evaluates the deformation gradient `F`, principal tensile stretch `lambda_1`, world principal
/// tensile direction `w_1`, and tensile internal nodal forces (O'Brien & Hodgins 1999) for one
/// triangle.
fn triangle_stress(x: [Vec3; 3], inv_dm: [f32; 4], area: f32) -> (f32, Vec3, [Vec3; 3]) {
    if area <= MIN_CHILD_AREA * 0.1 {
        return (1.0, Vec3::ZERO, [Vec3::ZERO; 3]);
    }
    let [m00, m01, m10, m11] = inv_dm;
    let e1 = x[1] - x[0];
    let e2 = x[2] - x[0];
    // 3x2 deformation gradient F = [f0, f1].
    let f0 = e1 * m00 + e2 * m10;
    let f1 = e1 * m01 + e2 * m11;
    // Right Cauchy-Green tensor C = F^T F.
    let c00 = f0.dot(f0);
    let c01 = f0.dot(f1);
    let c11 = f1.dot(f1);

    let half_trace = 0.5 * (c00 + c11);
    let half_diff = 0.5 * (c00 - c11);
    let disc = (half_diff * half_diff + c01 * c01).sqrt();
    let mu1 = (half_trace + disc).max(0.0);
    let mu2 = (half_trace - disc).max(0.0);
    let lam1 = mu1.sqrt();
    let lam2 = mu2.sqrt();

    // Principal unit material eigenvector v1 of C corresponding to mu1 (no trig).
    let (v1x, v1y) = if c01.abs() <= 1.0e-12 * c00.max(c11).max(1.0) {
        if c00 >= c11 {
            (1.0f32, 0.0f32)
        } else {
            (0.0f32, 1.0f32)
        }
    } else {
        let a = (c01, mu1 - c00);
        let b = (mu1 - c11, c01);
        let na = a.0 * a.0 + a.1 * a.1;
        let nb = b.0 * b.0 + b.1 * b.1;
        let (vx, vy, n2) = if na >= nb { (a.0, a.1, na) } else { (b.0, b.1, nb) };
        let inv = if n2 > 1.0e-24 { 1.0 / n2.sqrt() } else { 0.0 };
        (vx * inv, vy * inv)
    };
    let (v1x, v1y) = if v1x < 0.0 || (v1x == 0.0 && v1y < 0.0) {
        (-v1x, -v1y)
    } else {
        (v1x, v1y)
    };
    let (v2x, v2y) = (-v1y, v1x);

    let w1 = (f0 * v1x + f1 * v1y).normalize_or_zero();

    // Tensile Biot stress S+ = max(lam1 - 1, 0) v1 v1^T + max(lam2 - 1, 0) v2 v2^T.
    let s1 = (lam1 - 1.0).max(0.0);
    let s2 = (lam2 - 1.0).max(0.0);
    if s1 <= 0.0 && s2 <= 0.0 {
        return (lam1, w1, [Vec3::ZERO; 3]);
    }
    let s00 = s1 * v1x * v1x + s2 * v2x * v2x;
    let s01 = s1 * v1x * v1y + s2 * v2x * v2y;
    let s11 = s1 * v1y * v1y + s2 * v2y * v2y;
    // First Piola-Kirchhoff tensile stress P+ = F S+ = [p0, p1].
    let p0 = f0 * s00 + f1 * s01;
    let p1 = f0 * s01 + f1 * s11;

    // Shape-function gradients in material coordinates are the rows of Dm^-1.
    let f_node1 = -(p0 * m00 + p1 * m01) * area;
    let f_node2 = -(p0 * m10 + p1 * m11) * area;
    let f_node0 = -(f_node1 + f_node2);
    (lam1, w1, [f_node0, f_node1, f_node2])
}

/// Symmetric 3x3 matrix stored as `[m00, m11, m22, m01, m02, m12]`.
#[derive(Debug, Clone, Copy, Default)]
struct Sym3([f32; 6]);

impl Sym3 {
    fn add_outer(&mut self, v: Vec3, scale: f32) {
        self.0[0] += scale * v.x * v.x;
        self.0[1] += scale * v.y * v.y;
        self.0[2] += scale * v.z * v.z;
        self.0[3] += scale * v.x * v.y;
        self.0[4] += scale * v.x * v.z;
        self.0[5] += scale * v.y * v.z;
    }

    /// Adds `sign * (v v^T) / |v|` (the `m(a)` operator of O'Brien & Hodgins 1999, eq. 12).
    fn add_m_op(&mut self, v: Vec3, scale: f32) {
        let len = v.length();
        if len > 1.0e-12 {
            self.add_outer(v, scale / len);
        }
    }

    fn trace(self) -> f32 {
        self.0[0] + self.0[1] + self.0[2]
    }

    /// Deterministic fixed-sweep cyclic Jacobi eigensolver (no trigonometry).
    /// Returns `(largest_eigenvalue, canonical_unit_eigenvector)`.
    fn principal_eigenpair(self) -> (f32, Vec3) {
        let mut a = [
            [self.0[0], self.0[3], self.0[4]],
            [self.0[3], self.0[1], self.0[5]],
            [self.0[4], self.0[5], self.0[2]],
        ];
        let mut v = [[1.0f32, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];
        const PAIRS: [(usize, usize); 3] = [(0, 1), (0, 2), (1, 2)];

        for _ in 0..JACOBI_SWEEPS {
            for &(p, q) in &PAIRS {
                let apq = a[p][q];
                if apq.abs() <= 1.0e-20 {
                    continue;
                }
                let tau = (a[q][q] - a[p][p]) / (2.0 * apq);
                let t = if tau >= 0.0 {
                    1.0 / (tau + (1.0 + tau * tau).sqrt())
                } else {
                    -1.0 / (-tau + (1.0 + tau * tau).sqrt())
                };
                let c = 1.0 / (1.0 + t * t).sqrt();
                let s = t * c;

                let app = a[p][p];
                let aqq = a[q][q];
                a[p][p] = app - t * apq;
                a[q][q] = aqq + t * apq;
                a[p][q] = 0.0;
                a[q][p] = 0.0;

                let r = 3 - p - q;
                let arp = a[r][p];
                let arq = a[r][q];
                a[r][p] = c * arp - s * arq;
                a[p][r] = a[r][p];
                a[r][q] = s * arp + c * arq;
                a[q][r] = a[r][q];

                for row in &mut v {
                    let vp = row[p];
                    let vq = row[q];
                    row[p] = c * vp - s * vq;
                    row[q] = s * vp + c * vq;
                }
            }
        }

        let mut best = 0usize;
        if a[1][1] > a[best][best] {
            best = 1;
        }
        if a[2][2] > a[best][best] {
            best = 2;
        }
        let eig = Vec3::new(v[0][best], v[1][best], v[2][best]).normalize_or_zero();
        (a[best][best], canonicalize_dir(eig))
    }
}

/// Fixes the sign ambiguity of a unit eigenvector deterministically by making its dominant
/// component positive.
fn canonicalize_dir(d: Vec3) -> Vec3 {
    let ax = d.x.abs();
    let ay = d.y.abs();
    let az = d.z.abs();
    let neg = if ax >= ay && ax >= az {
        d.x < 0.0
    } else if ay >= az {
        d.y < 0.0
    } else {
        d.z < 0.0
    };
    if neg { -d } else { d }
}

/// Rotates a triangle `[i0, i1, i2]` cyclically so `v` is at corner 0, preserving winding.
fn rotate_to_first(tri: [usize; 3], pat: [[f32; 2]; 3], v: usize) -> Option<([usize; 3], [[f32; 2]; 3])> {
    if tri[0] == v {
        Some((tri, pat))
    } else if tri[1] == v {
        Some(([tri[1], tri[2], tri[0]], [pat[1], pat[2], pat[0]]))
    } else if tri[2] == v {
        Some(([tri[2], tri[0], tri[1]], [pat[2], pat[0], pat[1]]))
    } else {
        None
    }
}

#[derive(Debug, Clone, Copy)]
enum TriClass {
    Positive,
    Negative,
    Split {
        a: usize,
        b: usize,
        alpha: f32,
        a_is_pos: bool,
    },
}

/// Runs stress-guided re-meshed tearing (and optional per-edge fallback when the remesh budget is
/// spent) at the end of a fixed step on `solver`.
pub(super) fn run_remesh_tear(solver: &mut ClothSolver) {
    let Some(params) = solver.remesh.params else {
        return;
    };
    if !params.enabled || solver.triangles.is_empty() {
        return;
    }
    let mut scratch = std::mem::take(&mut solver.remesh.scratch);
    run_remesh_tear_with_scratch(solver, &mut scratch, params);
    solver.remesh.scratch = scratch;
}

fn run_remesh_tear_with_scratch(
    solver: &mut ClothSolver,
    scratch: &mut RemeshScratch,
    params: RemeshTearParams,
) {
    if !solver.remesh.prepared {
        solver.remesh.prepare_with_scratch(
            scratch,
            &solver.particles,
            &solver.rest,
            &solver.triangles,
            &solver.hidden,
            &solver.layers,
        );
    }

    // Zero-allocation fast scan: compute principal stretch for every visible triangle and bail out
    // immediately if none exceeds `params.toughness`.
    let mut any_over = false;
    let tcount = solver.triangles.len();
    for ti in 0..tcount {
        if solver.hidden[ti] {
            scratch.tri_stretch[ti] = 1.0;
            continue;
        }
        let tri = solver.triangles[ti];
        let x = tri.map(|i| solver.particles[i].position);
        let (inv_dm, area) = scratch.tri_inv_dm[ti];
        let (lam1, w1, forces) = triangle_stress(x, inv_dm, area);
        scratch.tri_stretch[ti] = lam1;
        scratch.tri_stress_dir[ti] = w1;
        scratch.tri_forces[ti] = forces;
        if lam1 > params.toughness {
            any_over = true;
        }
    }
    if !any_over {
        return;
    }

    let mut splits_this_step = 0u32;
    let mut budget_spent = false;

    while splits_this_step < params.max_splits_per_step {
        if solver.remesh.stats.added_particles >= params.max_added_particles as usize
            || solver.particles.len() + 2 > MAX_ASSET_PARTICLES
        {
            budget_spent = true;
            break;
        }
        if splits_this_step > 0 {
            // Refresh triangle stresses after the previous split modified local topology.
            if !solver.remesh.prepared {
                solver.remesh.prepare_with_scratch(
                    scratch,
                    &solver.particles,
                    &solver.rest,
                    &solver.triangles,
                    &solver.hidden,
                    &solver.layers,
                );
            }
            let mut still_over = false;
            for ti in 0..solver.triangles.len() {
                if solver.hidden[ti] {
                    scratch.tri_stretch[ti] = 1.0;
                    continue;
                }
                let tri = solver.triangles[ti];
                let x = tri.map(|i| solver.particles[i].position);
                let (inv_dm, area) = scratch.tri_inv_dm[ti];
                let (lam1, w1, forces) = triangle_stress(x, inv_dm, area);
                scratch.tri_stretch[ti] = lam1;
                scratch.tri_stress_dir[ti] = w1;
                scratch.tri_forces[ti] = forces;
                if lam1 > params.toughness {
                    still_over = true;
                }
            }
            if !still_over {
                break;
            }
        }

        // Gather candidate free vertices incident to at least one over-strained visible triangle
        // into reusable flat CSR scratch arrays (zero per-vertex heap allocations).
        let pcount = solver.particles.len();
        scratch.vertex_deg.clear();
        scratch.vertex_deg.resize(pcount, 0);
        scratch.peak_stretch.clear();
        scratch.peak_stretch.resize(pcount, 0.0);
        let mut any_peak = false;
        for (ti, tri) in solver.triangles.iter().enumerate() {
            if solver.hidden[ti] {
                continue;
            }
            let lam1 = scratch.tri_stretch[ti];
            for &v in tri {
                if !is_splittable_vertex(solver, v) {
                    continue;
                }
                scratch.vertex_deg[v] += 1;
                if lam1 > params.toughness && lam1 > scratch.peak_stretch[v] {
                    scratch.peak_stretch[v] = lam1;
                    any_peak = true;
                }
            }
        }

        if !any_peak {
            break;
        }

        scratch.incident_offsets.clear();
        scratch.incident_offsets.reserve(pcount + 1);
        let mut total_inc = 0usize;
        for &deg in &scratch.vertex_deg {
            scratch.incident_offsets.push(total_inc);
            total_inc += deg;
        }
        scratch.incident_offsets.push(total_inc);
        scratch.incident_tris.clear();
        scratch.incident_tris.resize(total_inc, 0);
        scratch.incident_cursor.clear();
        scratch
            .incident_cursor
            .extend_from_slice(&scratch.incident_offsets[..pcount]);
        for (ti, tri) in solver.triangles.iter().enumerate() {
            if solver.hidden[ti] {
                continue;
            }
            for &v in tri {
                if !is_splittable_vertex(solver, v) {
                    continue;
                }
                let pos = scratch.incident_cursor[v];
                scratch.incident_tris[pos] = ti;
                scratch.incident_cursor[v] = pos + 1;
            }
        }

        // Deterministic ranking: highest peak principal stretch first, ties by lowest vertex index.
        scratch.candidates.clear();
        for (v, &stretch) in scratch.peak_stretch.iter().enumerate() {
            if stretch > 0.0 {
                scratch.candidates.push((v, stretch));
            }
        }
        scratch
            .candidates
            .sort_by(|&(va, sa), &(vb, sb)| sb.total_cmp(&sa).then_with(|| va.cmp(&vb)));

        let mut split_done = false;
        for ci in 0..scratch.candidates.len() {
            let (v, stretch) = scratch.candidates[ci];
            let inc_start = scratch.incident_offsets[v];
            let inc_end = scratch.incident_offsets[v + 1];
            if inc_start == inc_end {
                continue;
            }
            let (n_sep, crack_dir) = vertex_fracture_frame(solver, scratch, v, inc_start..inc_end);
            if n_sep.length_squared() < 0.5 {
                continue;
            }
            let candidate = FractureCandidate {
                vertex: v,
                stress_normal: n_sep,
                crack_dir,
                principal_stretch: stretch,
                incident_start: inc_start,
                incident_end: inc_end,
            };
            match try_split_vertex(solver, scratch, candidate, &params) {
                SplitOutcome::Split => {
                    splits_this_step += 1;
                    split_done = true;
                    break;
                }
                SplitOutcome::BudgetExhausted => {
                    budget_spent = true;
                    break;
                }
                SplitOutcome::NotSeparable => continue,
            }
        }
        if !split_done {
            break;
        }
    }

    if splits_this_step >= params.max_splits_per_step
        || solver.remesh.stats.added_particles >= params.max_added_particles as usize
    {
        budget_spent = true;
    }

    // Fallback to per-edge cuts when the remesh budget for this step was spent.
    if budget_spent && params.fallback_per_edge && params.max_fallback_per_step > 0 {
        let threshold = solver
            .tuning
            .tear
            .map_or(params.toughness, |t| t.strain.min(params.toughness));
        let cuts = run_per_edge_fallback(solver, threshold, params.max_fallback_per_step);
        solver.remesh.stats.fallback_cuts += cuts;
    }

    // Re-sync inverse rest matrices and scratch lengths immediately after any topology change so
    // the very next non-tearing step executes with zero heap allocations.
    if splits_this_step > 0 || !solver.remesh.prepared {
        solver.remesh.prepare_with_scratch(
            scratch,
            &solver.particles,
            &solver.rest,
            &solver.triangles,
            &solver.hidden,
            &solver.layers,
        );
    }
}

/// Whether particle `v` is free and eligible for fracture splitting (pinned and zero-reach
/// vertices never tear, matching spec 55 § 2.5).
fn is_splittable_vertex(solver: &ClothSolver, v: usize) -> bool {
    if solver.particles[v].inv_mass <= 0.0 {
        return false;
    }
    if let Some(maps) = &solver.pose.maps
        && maps.reach_of(v) == 0.0
    {
        return false;
    }
    true
}

/// Computes `(stress_normal, crack_direction)` at vertex `v` using the O'Brien & Hodgins 1999
/// separation tensor with a Pfaff et al. 2014 area-weighted tensile stress fallback at boundaries
/// and crack tips.
fn vertex_fracture_frame(
    solver: &ClothSolver,
    scratch: &RemeshScratch,
    v: usize,
    incident_range: std::ops::Range<usize>,
) -> (Vec3, Vec3) {
    let mut sum_f = Vec3::ZERO;
    let mut sep = Sym3::default();
    let mut stress_tensor = Sym3::default();
    let mut surf_normal = Vec3::ZERO;

    for &ti in &scratch.incident_tris[incident_range] {
        let tri = solver.triangles[ti];
        let p = tri.map(|i| solver.particles[i].position);
        surf_normal += (p[1] - p[0]).cross(p[2] - p[0]);

        let corner = if tri[0] == v {
            0
        } else if tri[1] == v {
            1
        } else {
            2
        };
        let f_vt = scratch.tri_forces[ti][corner];
        sum_f += f_vt;
        sep.add_m_op(f_vt, 0.5);

        let lam1 = scratch.tri_stretch[ti];
        let w1 = scratch.tri_stress_dir[ti];
        let area = scratch.tri_inv_dm[ti].1;
        if lam1 > 1.0 && w1.length_squared() > 0.5 {
            stress_tensor.add_outer(w1, area * (lam1 - 1.0));
        }
    }
    sep.add_m_op(sum_f, -0.5);

    let (sep_eig, sep_dir) = sep.principal_eigenpair();
    let (_, stress_dir) = stress_tensor.principal_eigenpair();
    let raw_normal =
        if sep_eig > 1.0e-6 * stress_tensor.trace().max(1.0e-12) && sep_dir.length_squared() > 0.5 {
            sep_dir
        } else {
            stress_dir
        };

    let surf = surf_normal.normalize_or_zero();
    let stress_normal = if surf.length_squared() > 0.5 {
        let tangent = (raw_normal - surf * raw_normal.dot(surf)).normalize_or_zero();
        if tangent.length_squared() > 0.5 {
            canonicalize_dir(tangent)
        } else {
            raw_normal
        }
    } else {
        raw_normal
    };
    let crack_dir = if surf.length_squared() > 0.5 && stress_normal.length_squared() > 0.5 {
        canonicalize_dir(surf.cross(stress_normal).normalize_or_zero())
    } else {
        let up = if stress_normal.y.abs() < 0.9 {
            Vec3::Y
        } else {
            Vec3::X
        };
        canonicalize_dir(up.cross(stress_normal).normalize_or_zero())
    };
    (stress_normal, crack_dir)
}

enum SplitOutcome {
    Split,
    NotSeparable,
    BudgetExhausted,
}

#[derive(Debug, Clone, Copy)]
struct FractureCandidate {
    vertex: usize,
    stress_normal: Vec3,
    crack_dir: Vec3,
    principal_stretch: f32,
    incident_start: usize,
    incident_end: usize,
}

#[derive(Debug, Clone, Copy)]
struct BisectedEdge {
    midpoint: usize,
    a: usize,
    b: usize,
    alpha: f32,
    rest_ab: f32,
    rest_vm: f32,
    opp_start: usize,
    opp_end: usize,
}

#[derive(Debug, Clone, Copy)]
struct EdgeMassTransfer {
    a: usize,
    b: usize,
    midpoint: usize,
    want_a: f64,
    want_b: f64,
}

/// Attempts to split `cand.vertex` along the fracture plane through `x_v` with normal `cand.stress_normal`.
fn try_split_vertex(
    solver: &mut ClothSolver,
    scratch: &mut RemeshScratch,
    cand: FractureCandidate,
    params: &RemeshTearParams,
) -> SplitOutcome {
    let v = cand.vertex;
    let n_sep = cand.stress_normal;
    let crack_dir = cand.crack_dir;
    let principal_stretch = cand.principal_stretch;
    let x_v = solver.particles[v].position;

    scratch.classes.clear();
    let mut split_count = 0usize;
    let mut pos_count = 0usize;
    let mut neg_count = 0usize;

    for &ti in &scratch.incident_tris[cand.incident_start..cand.incident_end] {
        let Some((rot, pat)) = rotate_to_first(solver.triangles[ti], solver.remesh.tri_rest_2d[ti], v) else {
            continue;
        };
        let a = rot[1];
        let b = rot[2];
        let d_a = (solver.particles[a].position - x_v).dot(n_sep);
        let d_b = (solver.particles[b].position - x_v).dot(n_sep);

        let straddles = (d_a > EPSILON && d_b < -EPSILON) || (d_a < -EPSILON && d_b > EPSILON);
        let class = if straddles {
            let alpha = (d_a / (d_a - d_b)).clamp(0.0, 1.0);
            let du = pat[2][0] - pat[1][0];
            let dv = pat[2][1] - pat[1][1];
            let rest_len = (du * du + dv * dv).sqrt();
            let area = rest_2d_area(&pat);
            let both_clamped = !is_splittable_vertex(solver, a) && !is_splittable_vertex(solver, b);
            let near_a = alpha < params.snap_fraction
                || alpha * rest_len < params.min_edge_length
                || alpha * area < MIN_CHILD_AREA;
            let near_b = (1.0 - alpha) < params.snap_fraction
                || (1.0 - alpha) * rest_len < params.min_edge_length
                || (1.0 - alpha) * area < MIN_CHILD_AREA;
            if both_clamped {
                // Never bisect an edge clamped between two pinned/zero-reach vertices: creating a
                // pinned midpoint leaves an orphaned pin that callers cannot move or release.
                if (d_a + d_b) >= 0.0 {
                    TriClass::Positive
                } else {
                    TriClass::Negative
                }
            } else if near_a {
                if d_b >= 0.0 {
                    TriClass::Positive
                } else {
                    TriClass::Negative
                }
            } else if near_b {
                if d_a >= 0.0 {
                    TriClass::Positive
                } else {
                    TriClass::Negative
                }
            } else if bisection_is_resolved(solver, a, b, alpha, params) {
                TriClass::Split {
                    a,
                    b,
                    alpha,
                    a_is_pos: d_a > 0.0,
                }
            } else if (d_a + d_b) >= 0.0 {
                TriClass::Positive
            } else {
                TriClass::Negative
            }
        } else if (d_a + d_b) >= 0.0 {
            TriClass::Positive
        } else {
            TriClass::Negative
        };

        match class {
            TriClass::Positive => pos_count += 1,
            TriClass::Negative => neg_count += 1,
            TriClass::Split { .. } => split_count += 1,
        }
        scratch.classes.push((ti, class));
    }

    let has_pos = split_count > 0 || pos_count > 0;
    let has_neg = split_count > 0 || neg_count > 0;
    if !has_pos || !has_neg {
        return SplitOutcome::NotSeparable;
    }

    let needed = 1 + split_count;
    if solver.remesh.stats.added_particles + needed > params.max_added_particles as usize
        || solver.particles.len() + needed > MAX_ASSET_PARTICLES
    {
        return SplitOutcome::BudgetExhausted;
    }

    // 1. Duplicate vertex v -> v_dup (negative side).
    let v_dup = append_interpolated_particle(solver, v, v, 0.0);
    scratch.clear_affected();
    scratch.mark_affected(v);
    scratch.mark_affected(v_dup);

    let default_stretch_compliance = structural_compliance_of(solver, v);
    let default_bend_compliance = mean_bend_compliance(solver);

    // Track edges bisected during this split so distance, shear, and mass updates are exact.
    scratch.bisected_edges.clear();
    scratch.bisected_opp_cs.clear();
    scratch.edge_transfers.clear();
    let mut triangles_split_now = 0u32;

    // 2. Process every classified incident triangle.
    for ci in 0..scratch.classes.len() {
        let (ti, class) = scratch.classes[ci];
        match class {
            TriClass::Positive => {
                for u in solver.triangles[ti] {
                    scratch.mark_affected(u);
                }
            }
            TriClass::Negative => {
                let tri = &mut solver.triangles[ti];
                for corner in tri.iter_mut() {
                    if *corner == v {
                        *corner = v_dup;
                    }
                }
                for u in solver.triangles[ti] {
                    scratch.mark_affected(u);
                }
                for m in &mut solver.membranes {
                    if m.triangle == ti {
                        for corner in &mut m.ids {
                            if *corner == v {
                                *corner = v_dup;
                            }
                        }
                    }
                }
            }
            TriClass::Split {
                a,
                b,
                alpha,
                a_is_pos,
            } => {
                let Some((_, pat)) = rotate_to_first(solver.triangles[ti], solver.remesh.tri_rest_2d[ti], v)
                else {
                    continue;
                };
                let density = solver.remesh.tri_density[ti];
                let mat = solver.remesh.tri_membrane[ti];
                let layer = solver.remesh.tri_layer[ti];

                // Create midpoint vertex m along edge (a, b) at parameter alpha.
                let m = append_interpolated_particle(solver, a, b, alpha);
                scratch.mark_affected(a);
                scratch.mark_affected(b);
                scratch.mark_affected(m);

                let u_v = pat[0];
                let u_a = pat[1];
                let u_b = pat[2];
                let u_m = [
                    u_a[0] + (u_b[0] - u_a[0]) * alpha,
                    u_a[1] + (u_b[1] - u_a[1]) * alpha,
                ];
                let rest_ab = ((u_b[0] - u_a[0]).powi(2) + (u_b[1] - u_a[1]).powi(2)).sqrt();
                let rest_vm = ((u_m[0] - u_v[0]).powi(2) + (u_m[1] - u_v[1]).powi(2)).sqrt();

                let tri_corner_mass = f64::from(rest_2d_area(&pat)) * f64::from(density) / 3.0;
                let mut want_a = f64::from(1.0 - alpha) * tri_corner_mass;
                let mut want_b = f64::from(alpha) * tri_corner_mass;

                // Winding of original triangle is (v, a, b).
                // Child 1 is (v_for_a, a, m), Child 2 is (v_for_b, m, b).
                let (v_for_a, v_for_b) = if a_is_pos { (v, v_dup) } else { (v_dup, v) };
                solver.hidden[ti] = true;

                let _c1 = push_child_triangle(solver, [v_for_a, a, m], [u_v, u_a, u_m], density, mat, layer);
                let _c2 = push_child_triangle(solver, [v_for_b, m, b], [u_v, u_m, u_b], density, mat, layer);
                triangles_split_now += 1;

                // Split every visible neighbor triangle sharing edge (a, b) to avoid T-junctions.
                // Child triangles `_c1` and `_c2` contain `v` or `v_dup`, so checking
                // `!ot.contains(&v) && !ot.contains(&v_dup)` excludes them while still splitting
                // opposite children from an earlier bisection in the same fan if needed.
                let opp_start = scratch.bisected_opp_cs.len();
                let existing_tcount = solver.triangles.len();
                for oi in 0..existing_tcount {
                    if oi == ti || solver.hidden[oi] {
                        continue;
                    }
                    let ot = solver.triangles[oi];
                    if ot.contains(&a) && ot.contains(&b) && !ot.contains(&v) && !ot.contains(&v_dup) {
                        let Some(c) = ot.iter().copied().find(|&u| u != a && u != b) else {
                            continue;
                        };
                        let Some((orot, opat)) = rotate_to_first(ot, solver.remesh.tri_rest_2d[oi], c) else {
                            continue;
                        };
                        let p = orot[1];
                        let q = orot[2];
                        let t_pq = if p == a { alpha } else { 1.0 - alpha };
                        let u_p = opat[1];
                        let u_q = opat[2];
                        let u_om = [
                            u_p[0] + (u_q[0] - u_p[0]) * t_pq,
                            u_p[1] + (u_q[1] - u_p[1]) * t_pq,
                        ];
                        let rest_cm =
                            ((u_om[0] - opat[0][0]).powi(2) + (u_om[1] - opat[0][1]).powi(2)).sqrt();
                        let odens = solver.remesh.tri_density[oi];
                        let omat = solver.remesh.tri_membrane[oi];
                        let olayer = solver.remesh.tri_layer[oi];
                        let o_corner_mass = f64::from(rest_2d_area(&opat)) * f64::from(odens) / 3.0;
                        want_a += f64::from(1.0 - alpha) * o_corner_mass;
                        want_b += f64::from(alpha) * o_corner_mass;

                        solver.hidden[oi] = true;

                        let _oc1 =
                            push_child_triangle(solver, [c, p, m], [opat[0], u_p, u_om], odens, omat, olayer);
                        let _oc2 =
                            push_child_triangle(solver, [c, m, q], [opat[0], u_om, u_q], odens, omat, olayer);
                        scratch.mark_affected(c);
                        scratch.bisected_opp_cs.push((c, rest_cm));
                    }
                }
                let opp_end = scratch.bisected_opp_cs.len();

                scratch.edge_transfers.push(EdgeMassTransfer {
                    a,
                    b,
                    midpoint: m,
                    want_a,
                    want_b,
                });

                let key = (a.min(b), a.max(b));
                let entry = BisectedEdge {
                    midpoint: m,
                    a,
                    b,
                    alpha,
                    rest_ab,
                    rest_vm,
                    opp_start,
                    opp_end,
                };
                if let Some((_, slot)) = scratch.bisected_edges.iter_mut().find(|(k, _)| *k == key) {
                    *slot = entry;
                } else {
                    scratch.bisected_edges.push((key, entry));
                }
            }
        }
    }
    scratch.bisected_edges.sort_by_key(|&(k, _)| k);

    // 3. Build local visible edge lookup for affected vertices so distance & bend rebuild is exact.
    scratch.visible_edges.clear();
    for (ti, tri) in solver.triangles.iter().enumerate() {
        if solver.hidden[ti] {
            continue;
        }
        if !tri.iter().any(|&u| scratch.is_affected(u)) {
            continue;
        }
        for k in 0..3 {
            let ea = tri[k];
            let eb = tri[(k + 1) % 3];
            scratch.visible_edges.push((ea.min(eb), ea.max(eb)));
        }
    }
    scratch.visible_edges.sort_unstable();
    scratch.visible_edges.dedup();

    // 4. Update existing distance constraints (bisected edges, edges on v, stitches, cross-crack shear).
    scratch.new_links.clear();
    scratch.edge_compliance.clear();
    for c in &mut solver.distance {
        if !c.active {
            continue;
        }
        let key = (c.a.min(c.b), c.a.max(c.b));
        if c.tears
            && scratch
                .bisected_edges
                .binary_search_by_key(&key, |&(k, _)| k)
                .is_ok()
        {
            if let Some((_, comp)) = scratch.edge_compliance.iter_mut().find(|(k, _)| *k == key) {
                *comp = c.compliance;
            } else {
                scratch.edge_compliance.push((key, c.compliance));
            }
            c.active = false;
            continue;
        }
        // Deactivate non-triangle shear links bridging directly across the newly opened crack
        // (either across a bisected edge or across the fracture plane between affected vertices).
        if c.tears && scratch.visible_edges.binary_search(&key).is_err() {
            let crosses_bisected = scratch.bisected_edges.iter().any(|&(_, edge)| {
                scratch.bisected_opp_cs[edge.opp_start..edge.opp_end]
                    .iter()
                    .any(|&(opp_c, _)| (c.a == v && c.b == opp_c) || (c.b == v && c.a == opp_c))
            });
            let crosses_plane = c.a != v
                && c.b != v
                && c.a != v_dup
                && c.b != v_dup
                && scratch.is_affected(c.a)
                && scratch.is_affected(c.b)
                && {
                    let da = (solver.particles[c.a].position - x_v).dot(n_sep);
                    let db = (solver.particles[c.b].position - x_v).dot(n_sep);
                    (da > EPSILON && db < -EPSILON) || (da < -EPSILON && db > EPSILON)
                };
            if crosses_bisected || crosses_plane {
                c.active = false;
                continue;
            }
        }
        if c.a == v || c.b == v {
            let other = if c.a == v { c.b } else { c.a };
            if !c.tears {
                // Stitch: never torn; attach to whichever side of the fracture plane `other` lies on.
                if (solver.particles[other].position - x_v).dot(n_sep) < 0.0 {
                    if c.a == v {
                        c.a = v_dup;
                    } else {
                        c.b = v_dup;
                    }
                }
                continue;
            }
            let has_v = scratch
                .visible_edges
                .binary_search(&(v.min(other), v.max(other)))
                .is_ok();
            let has_dup = scratch
                .visible_edges
                .binary_search(&(v_dup.min(other), v_dup.max(other)))
                .is_ok();
            match (has_v, has_dup) {
                (true, true) => {
                    // Edge lies along the crack plane and belongs to triangles on both sides: duplicate it.
                    scratch.new_links.push(DistanceConstraint {
                        a: v_dup,
                        b: other,
                        rest: c.rest,
                        compliance: c.compliance,
                        lambda: 0.0,
                        active: true,
                        tears: true,
                    });
                }
                (true, false) => {}
                (false, true) => {
                    if c.a == v {
                        c.a = v_dup;
                    } else {
                        c.b = v_dup;
                    }
                }
                (false, false) => {
                    // Shear diagonal touching v (not a triangle edge). Reassign if clearly on one
                    // side, or deactivate if it bridges across the newly opened crack.
                    let d_other = (solver.particles[other].position - x_v).dot(n_sep);
                    if d_other < -EPSILON {
                        if c.a == v {
                            c.a = v_dup;
                        } else {
                            c.b = v_dup;
                        }
                    } else if d_other.abs() <= EPSILON {
                        c.active = false;
                    }
                }
            }
        }
    }

    // Add child distance links for every bisected edge and new crack/interior edge.
    let edge_comp_for_new = if solver.membranes.is_empty() {
        default_stretch_compliance
    } else {
        MEASURED_ONLY
    };
    let new_links = &mut scratch.new_links;
    for &(key, edge) in &scratch.bisected_edges {
        let comp = scratch
            .edge_compliance
            .iter()
            .find(|&&(k, _)| k == key)
            .map_or(edge_comp_for_new, |&(_, c)| c);
        let mut add_link = |p: usize, q: usize, rest: f32, link_comp: f32| {
            if rest > EPSILON {
                new_links.push(DistanceConstraint {
                    a: p,
                    b: q,
                    rest,
                    compliance: link_comp,
                    lambda: 0.0,
                    active: true,
                    tears: true,
                });
            }
        };
        // The two segments act in series. Scaling compliance by rest fraction keeps
        // their tension equal under uniform strain and preserves the parent energy.
        // Membrane edges only measure strain, so keep their sentinel intact.
        for (a, b, fraction) in [
            (edge.a, edge.midpoint, edge.alpha),
            (edge.midpoint, edge.b, 1.0 - edge.alpha),
        ] {
            let compliance = if comp == MEASURED_ONLY {
                MEASURED_ONLY
            } else {
                comp * fraction
            };
            add_link(a, b, edge.rest_ab * fraction, compliance);
        }
        add_link(v, edge.midpoint, edge.rest_vm, edge_comp_for_new);
        add_link(v_dup, edge.midpoint, edge.rest_vm, edge_comp_for_new);
        for &(c, rest_cm) in &scratch.bisected_opp_cs[edge.opp_start..edge.opp_end] {
            add_link(edge.midpoint, c, rest_cm, edge_comp_for_new);
        }
    }
    solver.distance.extend_from_slice(new_links);

    // 5. Rebuild dihedral bending constraints touching the affected neighborhood.
    rebuild_affected_bends(solver, scratch, default_bend_compliance);

    // 6. Conserve masses across the split vertex pair and every bisected edge neighborhood.
    conserve_split_masses(solver, scratch, v, v_dup);

    // 7. Record stats, event, and invalidate derived acceleration structures.
    let added_now = needed as u32;
    solver.remesh.stats.added_particles += needed;
    solver.remesh.stats.topology_version += 1;
    solver.remesh.stats.remesh_splits += 1;
    solver.remesh.stats.triangles_split += triangles_split_now as usize;
    solver.remesh.prepared = false;

    solver.remesh.events.push(ClothRemeshTear {
        step: solver.steps,
        vertex: v,
        duplicate_vertex: v_dup,
        position: x_v,
        direction: crack_dir,
        stress_normal: n_sep,
        principal_stretch,
        triangles_split: triangles_split_now,
        added_particles: added_now,
        topology_version: solver.remesh.stats.topology_version,
    });
    solver.topology_changed();
    SplitOutcome::Split
}

/// Checks the incident face and every visible neighbor before inserting a shared midpoint.
/// A distance spring constrains its own length. Three nearly collinear springs can all
/// satisfy their targets while a small transverse motion produces a large principal stretch.
/// The shortest altitude of each child is twice its rest area divided by its longest edge.
fn bisection_is_resolved(
    solver: &ClothSolver,
    a: usize,
    b: usize,
    alpha: f32,
    params: &RemeshTearParams,
) -> bool {
    for (ti, tri) in solver.triangles.iter().enumerate() {
        if solver.hidden[ti] {
            continue;
        }
        let Some(i) = tri.iter().position(|&v| v == a) else {
            continue;
        };
        let Some(j) = tri.iter().position(|&v| v == b) else {
            continue;
        };
        let pat = solver.remesh.tri_rest_2d[ti];
        let area = rest_2d_area(&pat);
        if alpha * area < MIN_CHILD_AREA || (1.0 - alpha) * area < MIN_CHILD_AREA {
            return false;
        }
        // A membrane solves its three elongations together with shape-dependent compliance.
        if solver.remesh.tri_membrane[ti].is_some() {
            continue;
        }
        let p = pat.map(Vec2::from_array);
        // Corner indices sum to three. The remaining corner is opposite (a, b).
        let tip = p[3 - i - j];
        let mid = p[i] + (p[j] - p[i]) * alpha;
        let spoke = tip.distance(mid);
        for (end, fraction) in [(p[i], alpha), (p[j], 1.0 - alpha)] {
            let longest = spoke.max(tip.distance(end)).max(mid.distance(end));
            let min_height = params.min_edge_length.max(params.snap_fraction * longest);
            if 2.0 * area * fraction < min_height * longest {
                return false;
            }
        }
    }
    true
}

/// Appends a new particle interpolated between `parent_a` and `parent_b` at weight `t`, keeping all
/// parallel per-particle arrays (positions, previous, rest, UVs, layers, pose maps, pose targets,
/// contacts, wind, lineage) in sync.
fn append_interpolated_particle(solver: &mut ClothSolver, parent_a: usize, parent_b: usize, t: f32) -> usize {
    let idx = solver.particles.len();
    let (pa, pb) = (solver.particles[parent_a], solver.particles[parent_b]);
    let lerp_v3 = |va: Vec3, vb: Vec3| if parent_a == parent_b { va } else { va.lerp(vb, t) };
    let lerp_f32 = |fa: f32, fb: f32| {
        if parent_a == parent_b {
            fa
        } else {
            fa + (fb - fa) * t
        }
    };

    let position = lerp_v3(pa.position, pb.position);
    let velocity = lerp_v3(pa.velocity, pb.velocity);
    let previous = lerp_v3(solver.previous[parent_a], solver.previous[parent_b]);
    let rest = lerp_v3(solver.rest[parent_a], solver.rest[parent_b]);
    let inv_mass = if parent_a == parent_b {
        pa.inv_mass
    } else if pa.inv_mass == 0.0 && pb.inv_mass == 0.0 {
        0.0
    } else if pa.inv_mass > 0.0 && pb.inv_mass > 0.0 {
        lerp_f32(pa.inv_mass, pb.inv_mass)
    } else {
        pa.inv_mass.max(pb.inv_mass)
    };

    solver.particles.push(ClothParticle {
        position,
        velocity,
        inv_mass,
    });
    solver.previous.push(previous);
    solver.rest.push(rest);
    solver.contacts.push(Contact::default());
    solver.wind_accel.push(Vec3::ZERO);
    if !solver.step_start.is_empty() {
        let s = lerp_v3(solver.step_start[parent_a], solver.step_start[parent_b]);
        solver.step_start.push(s);
    }
    if !solver.layers.is_empty() {
        solver.layers.push(solver.layers[parent_a]);
    }

    let uv_a = solver.remesh.uvs[parent_a];
    let uv_b = solver.remesh.uvs[parent_b];
    solver
        .remesh
        .uvs
        .push([lerp_f32(uv_a[0], uv_b[0]), lerp_f32(uv_a[1], uv_b[1])]);
    solver.remesh.lineage.push(SplitVertexLineage {
        particle: idx,
        parent_a,
        parent_b,
        t,
    });

    if let Some(maps) = &mut solver.pose.maps {
        if !maps.reach.is_empty() {
            let ra = maps.reach[parent_a];
            let rb = maps.reach[parent_b];
            // Never accidentally pin an interior edge-split vertex when only one endpoint was pinned.
            let reach = if parent_a == parent_b {
                ra
            } else if ra == 0.0 && rb == 0.0 {
                0.0
            } else if ra == 0.0 {
                rb
            } else if rb == 0.0 {
                ra
            } else if ra.is_finite() && rb.is_finite() && ra < 1.0e20 && rb < 1.0e20 {
                lerp_f32(ra, rb)
            } else {
                ra.max(rb)
            };
            maps.reach.push(reach);
        }
        if !maps.standoff.is_empty() {
            let sa = maps.standoff[parent_a];
            let sb = maps.standoff[parent_b];
            let standoff = if sa < 1.0e20 && sb < 1.0e20 {
                lerp_f32(sa, sb)
            } else {
                sa.max(sb)
            };
            maps.standoff.push(standoff);
        }
        if !maps.pose_pull.is_empty() {
            maps.pose_pull
                .push(lerp_f32(maps.pose_pull[parent_a], maps.pose_pull[parent_b]));
        }
        if !maps.sim_mix.is_empty() {
            maps.sim_mix
                .push(lerp_f32(maps.sim_mix[parent_a], maps.sim_mix[parent_b]));
        }
        if !maps.mass_scale.is_empty() {
            maps.mass_scale
                .push(lerp_f32(maps.mass_scale[parent_a], maps.mass_scale[parent_b]));
        }
    }
    if solver.pose.base_inv_mass.len() == idx {
        solver.pose.base_inv_mass.push(inv_mass);
    }
    if solver.pose.pull_lambda.len() == idx {
        solver.pose.pull_lambda.push(0.0);
    }
    if !solver.pose.slack.is_empty() {
        solver
            .pose
            .slack
            .push(lerp_f32(solver.pose.slack[parent_a], solver.pose.slack[parent_b]));
    }
    if !solver.pose.damping.is_empty() {
        solver.pose.damping.push(lerp_f32(
            solver.pose.damping[parent_a],
            solver.pose.damping[parent_b],
        ));
        solver.pose.damping_lambda.push(Vec3::ZERO);
    }
    let lerp_target = |list: &mut Vec<PoseTarget>| {
        if list.len() == idx {
            let ta = list[parent_a];
            let tb = list[parent_b];
            list.push(PoseTarget {
                position: lerp_v3(ta.position, tb.position),
                normal: lerp_v3(ta.normal, tb.normal).normalize_or_zero(),
            });
        }
    };
    lerp_target(&mut solver.pose.prev);
    lerp_target(&mut solver.pose.cur);
    lerp_target(&mut solver.pose.sub);

    idx
}

/// Appends a visible child triangle together with its rest 2D pattern, density, optional membrane
/// constraint, and layer metadata.
fn push_child_triangle(
    solver: &mut ClothSolver,
    ids: [usize; 3],
    pat: [[f32; 2]; 3],
    density: f32,
    material: Option<MembraneMaterial>,
    layer: u8,
) -> usize {
    let idx = solver.triangles.len();
    solver.triangles.push(ids);
    solver.hidden.push(false);
    solver.remesh.push_triangle_meta(pat, density, material, layer);
    if let Some(mat) = material
        && let Ok(Some(membrane)) = Membrane::new(ids, idx, pat, mat)
    {
        solver.membranes.push(membrane);
    }
    idx
}

/// Returns the typical structural compliance of links incident to `v`.
fn structural_compliance_of(solver: &ClothSolver, v: usize) -> f32 {
    for c in &solver.distance {
        if c.active && c.tears && (c.a == v || c.b == v) && c.compliance < MEASURED_ONLY * 0.5 {
            return c.compliance;
        }
    }
    0.0
}

/// Returns the mean compliance of existing bend constraints, or 1e-2 when none exist.
fn mean_bend_compliance(solver: &ClothSolver) -> f32 {
    if solver.bends.is_empty() {
        return 1.0e-2;
    }
    let mut sum = 0.0f64;
    let mut count = 0usize;
    for b in &solver.bends {
        if b.compliance.is_finite() {
            sum += f64::from(b.compliance);
            count += 1;
        }
    }
    if count > 0 {
        (sum / count as f64) as f32
    } else {
        1.0e-2
    }
}

/// Rebuilds dihedral bend constraints touching `scratch.affected_verts` from the current visible triangles.
fn rebuild_affected_bends(solver: &mut ClothSolver, scratch: &mut RemeshScratch, default_compliance: f32) {
    // Remember existing bend compliance / rest angles by hinge edge before pruning affected bends,
    // and track untouched hinge edges that remain in `solver.bends` so we never duplicate them.
    scratch.old_hinge_info.clear();
    scratch.kept_hinges.clear();
    let affected_mask = &scratch.affected_mask;
    let old_hinge_info = &mut scratch.old_hinge_info;
    let kept_hinges = &mut scratch.kept_hinges;
    solver.bends.retain(|b| {
        let key = (b.ids[0].min(b.ids[1]), b.ids[0].max(b.ids[1]));
        let touches = b
            .ids
            .iter()
            .any(|&u| affected_mask.get(u).copied().unwrap_or(false));
        if touches {
            old_hinge_info.push((key, b.rest_angle, b.compliance));
        } else {
            kept_hinges.push(key);
        }
        !touches
    });
    old_hinge_info.sort_by_key(|&(k, _, _)| k);
    old_hinge_info.dedup_by_key(|entry| entry.0);
    kept_hinges.sort_unstable();
    kept_hinges.dedup();

    // Collect every edge belonging to a visible triangle that touches `affected_verts`, then gather
    // both wings of each such edge across all visible triangles so boundary hinges of the affected
    // neighborhood are preserved intact.
    scratch.candidate_edges.clear();
    for (ti, tri) in solver.triangles.iter().enumerate() {
        if solver.hidden[ti] || !tri.iter().any(|&u| scratch.is_affected(u)) {
            continue;
        }
        for k in 0..3 {
            let ea = tri[k];
            let eb = tri[(k + 1) % 3];
            let key = (ea.min(eb), ea.max(eb));
            if scratch.kept_hinges.binary_search(&key).is_err() {
                scratch.candidate_edges.push(key);
            }
        }
    }
    scratch.candidate_edges.sort_unstable();
    scratch.candidate_edges.dedup();

    scratch.edge_wings.clear();
    for (ti, tri) in solver.triangles.iter().enumerate() {
        if solver.hidden[ti] {
            continue;
        }
        for k in 0..3 {
            let ea = tri[k];
            let eb = tri[(k + 1) % 3];
            let key = (ea.min(eb), ea.max(eb));
            if scratch.candidate_edges.binary_search(&key).is_ok() {
                scratch.edge_wings.push((key, tri[(k + 2) % 3]));
            }
        }
    }
    // Stable sort preserves ascending triangle order for the two wings of each hinge.
    scratch.edge_wings.sort_by_key(|&(k, _)| k);

    let mut i = 0usize;
    while i < scratch.edge_wings.len() {
        let key = scratch.edge_wings[i].0;
        let mut j = i + 1;
        while j < scratch.edge_wings.len() && scratch.edge_wings[j].0 == key {
            j += 1;
        }
        if j - i == 2 {
            let (ea, eb) = key;
            let c = scratch.edge_wings[i].1;
            let d = scratch.edge_wings[i + 1].1;
            if c != d && c != ea && c != eb && d != ea && d != eb {
                let ids = [ea, eb, c, d];
                let (rest_angle, compliance) =
                    match scratch.old_hinge_info.binary_search_by_key(&key, |&(k, _, _)| k) {
                        Ok(pos) => (scratch.old_hinge_info[pos].1, scratch.old_hinge_info[pos].2),
                        Err(_) => {
                            let rest_pos = ids.map(|idx| solver.rest[idx]);
                            let angle = dihedral(rest_pos).map_or(0.0, |g| g.angle);
                            (angle, default_compliance)
                        }
                    };
                solver.bends.push(BendConstraint {
                    ids,
                    rest_angle,
                    compliance,
                    lambda: 0.0,
                });
            }
        }
        i = j;
    }
}

/// Conserves cloth mass across vertex duplication (`v` -> `v`, `v_dup`) and edge bisections
/// (`a`, `b` -> midpoint `m`).
///
/// `v`'s pre-split mass is partitioned between `v` and `v_dup` in proportion to their post-split
/// incident visible triangle rest areas, and every bisected triangle transfers its corner mass
/// delta cleanly from `a` and `b` to `m`.
fn conserve_split_masses(solver: &mut ClothSolver, scratch: &mut RemeshScratch, v: usize, v_dup: usize) {
    let base_mass_of = |solver: &ClothSolver, idx: usize| -> f64 {
        let inv = solver
            .pose
            .base_inv_mass
            .get(idx)
            .copied()
            .unwrap_or(solver.particles[idx].inv_mass);
        if inv > 0.0 { 1.0 / f64::from(inv) } else { 0.0 }
    };
    let set_mass_of = |solver: &mut ClothSolver, idx: usize, mass: f64| {
        if !is_splittable_vertex(solver, idx) {
            return;
        }
        let clamped = (mass as f32).max(LONE_VERTEX_MASS);
        let base_inv = 1.0 / clamped;
        if let Some(slot) = solver.pose.base_inv_mass.get_mut(idx) {
            *slot = base_inv;
        }
        solver.particles[idx].inv_mass = solver.pose.effective_inv_mass(idx, base_inv);
    };

    // 1. Partition v's mass between v and v_dup by their post-split incident visible areas.
    let mut area_v = 0.0f64;
    let mut area_dup = 0.0f64;
    for (ti, tri) in solver.triangles.iter().enumerate() {
        if solver.hidden[ti] {
            continue;
        }
        let has_v = tri.contains(&v);
        let has_dup = tri.contains(&v_dup);
        if has_v || has_dup {
            let area = f64::from(rest_2d_area(&solver.remesh.tri_rest_2d[ti]));
            if has_v {
                area_v += area;
            }
            if has_dup {
                area_dup += area;
            }
        }
    }
    let m_v_before = base_mass_of(solver, v);
    let total_area = area_v + area_dup;
    if m_v_before > 0.0 {
        let frac_v = if total_area > 1.0e-12 {
            (area_v / total_area).clamp(0.05, 0.95)
        } else {
            0.5
        };
        set_mass_of(solver, v, m_v_before * frac_v);
        set_mass_of(solver, v_dup, m_v_before * (1.0 - frac_v));
    }

    // 2. Transfer mass from free endpoints (a, b) to each newly created edge midpoint so total
    // free cloth mass stays conserved even when bisecting an edge adjacent to a pinned vertex.
    let floor = f64::from(LONE_VERTEX_MASS);
    let running_mass = &mut scratch.running_mass;
    running_mass.clear();
    fn set_running(running: &mut Vec<(usize, f64)>, idx: usize, val: f64) {
        if let Some((_, slot)) = running.iter_mut().find(|(k, _)| *k == idx) {
            *slot = val;
        } else {
            running.push((idx, val));
        }
    }
    for &transfer in &scratch.edge_transfers {
        let mut take = |endpoint: usize, want: f64| -> f64 {
            if !is_splittable_vertex(solver, endpoint) || want <= 0.0 {
                return 0.0;
            }
            let cur = match running_mass.iter().find(|&&(k, _)| k == endpoint) {
                Some(&(_, m)) => m,
                None => {
                    let m = base_mass_of(solver, endpoint);
                    running_mass.push((endpoint, m));
                    m
                }
            };
            let avail = (cur - floor).max(0.0);
            let taken = want.min(avail);
            set_running(running_mass, endpoint, cur - taken);
            taken
        };
        let taken_a = take(transfer.a, transfer.want_a);
        let taken_b = take(transfer.b, transfer.want_b);
        if is_splittable_vertex(solver, transfer.midpoint) {
            let mid_mass = taken_a + taken_b;
            set_running(running_mass, transfer.midpoint, mid_mass);
            if mid_mass > 0.0
                && is_splittable_vertex(solver, transfer.a)
                && is_splittable_vertex(solver, transfer.b)
            {
                let va = solver.particles[transfer.a].velocity;
                let vb = solver.particles[transfer.b].velocity;
                let wa = (taken_a / mid_mass) as f32;
                let wb = (taken_b / mid_mass) as f32;
                solver.particles[transfer.midpoint].velocity = va * wa + vb * wb;
            }
        }
    }
    for &(idx, mass) in running_mass.iter() {
        set_mass_of(solver, idx, mass);
    }
}

/// Runs per-edge fallback cutting up to `max_cuts` links in ascending constraint index order when
/// the per-step remesh budget has been spent.
fn run_per_edge_fallback(solver: &mut ClothSolver, strain_threshold: f32, max_cuts: u32) -> usize {
    let mut cut = 0u32;
    for (index, c) in solver.distance.iter_mut().enumerate() {
        if cut >= max_cuts {
            break;
        }
        if !c.active || !c.tears || c.rest <= EPSILON {
            continue;
        }
        let (pa, pb) = (solver.particles[c.a], solver.particles[c.b]);
        if pa.inv_mass == 0.0 || pb.inv_mass == 0.0 {
            continue;
        }
        if let Some(maps) = &solver.pose.maps
            && (maps.reach_of(c.a) == 0.0 || maps.reach_of(c.b) == 0.0)
        {
            continue;
        }
        if (pa.position - pb.position).length() / c.rest > strain_threshold {
            c.active = false;
            cut += 1;
            solver.torn += 1;
            solver.torn_events.push(ClothTorn {
                constraint: index,
                step: solver.steps,
            });
            for (t, hidden) in solver.triangles.iter().zip(solver.hidden.iter_mut()) {
                if !*hidden && t.contains(&c.a) && t.contains(&c.b) {
                    *hidden = true;
                }
            }
        }
    }
    if cut > 0 {
        solver.tethers_valid = false;
        solver.remesh.prepared = false;
    }
    cut as usize
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spring_bisection_checks_the_crack_and_its_opposite_neighbor() {
        // The cut halves a 16 mm edge. Both halves clear the 5 mm floor even when
        // a 6 mm spoke makes a right triangle of altitude 4.8 mm (6 * 8 / 10).
        // An 80 mm spoke clears that floor but yields an altitude under 10% of
        // the longest side. Disabling relative snapping allows that cut.
        for (upper, lower, snap_fraction, expected) in [
            (0.006, 0.015, 0.15, 0),
            (0.015, 0.006, 0.15, 0),
            (0.006, 0.015, 0.0, 0),
            (0.015, 0.006, 0.0, 0),
            (0.015, 0.015, 0.15, 1),
            (0.080, 0.015, 0.15, 0),
            (0.015, 0.080, 0.15, 0),
            (0.080, 0.015, 0.0, 1),
        ] {
            let mut solver = ClothSolver::new(Default::default()).expect("config");
            let tip = solver.add_particle(Vec3::Y * upper, 1.0).expect("tip");
            let other = solver.add_particle(Vec3::NEG_Y * lower, 1.0).expect("opposite");
            let a = solver.add_particle(Vec3::NEG_X * 0.008, 1.0).expect("a");
            let b = solver.add_particle(Vec3::X * 0.008, 1.0).expect("b");
            solver.add_triangle(a, b, tip).expect("triangle");
            solver.add_triangle(b, a, other).expect("neighbor");
            solver.add_distance(a, b, 0.002).expect("base");
            solver.set_position(a, Vec3::NEG_X * 0.016).expect("pull a");
            solver.set_position(b, Vec3::X * 0.016).expect("pull b");
            solver
                .set_remesh_tear(Some(RemeshTearParams {
                    max_splits_per_step: 1,
                    snap_fraction,
                    fallback_per_edge: false,
                    ..Default::default()
                }))
                .expect("tear");
            run_remesh_tear(&mut solver);
            assert_eq!(
                solver.remesh.stats.triangles_split, expected,
                "tips {upper}, {lower}, snap {snap_fraction}"
            );
        }
    }

    #[test]
    fn bisected_distance_links_preserve_series_compliance() {
        for (parent, expected) in [
            (0.25, [0.0625, 0.1875]),
            (0.0, [0.0, 0.0]),
            (MEASURED_ONLY, [MEASURED_ONLY; 2]),
        ] {
            // Stretch the base along X. The tip at x = 0 splits it at one quarter of its length.
            let mut solver = ClothSolver::new(Default::default()).expect("config");
            let tip = solver.add_particle(Vec3::Y, 1.0).expect("tip");
            let a = solver.add_particle(Vec3::NEG_X, 1.0).expect("a");
            let b = solver.add_particle(Vec3::X * 3.0, 1.0).expect("b");
            solver.add_triangle(a, b, tip).expect("triangle");
            let link = solver.add_distance(a, b, parent).expect("base");
            solver.set_position(a, Vec3::NEG_X * 2.0).expect("pull a");
            solver.set_position(b, Vec3::X * 6.0).expect("pull b");
            solver
                .set_remesh_tear(Some(RemeshTearParams {
                    max_splits_per_step: 1,
                    fallback_per_edge: false,
                    ..Default::default()
                }))
                .expect("tear");
            run_remesh_tear(&mut solver);

            assert!(!solver.distance_active(link));
            let mid = solver
                .split_lineage()
                .iter()
                .find(|p| p.parent_a != p.parent_b)
                .expect("midpoint");
            assert_eq!(mid.t, 0.25);
            let children = [a, b].map(|end| {
                solver
                    .distance
                    .iter()
                    .find(|c| {
                        c.active
                            && ((c.a == end && c.b == mid.particle) || (c.b == end && c.a == mid.particle))
                    })
                    .expect("child link")
            });
            assert_eq!(children.map(|c| c.rest), [1.0, 3.0]);
            assert_eq!(children.map(|c| c.compliance), expected);
        }
    }

    #[test]
    fn triangle_stress_recovers_rigid_and_skewed_uniaxial_stretch() {
        let pat = [[0.0, 0.0], [0.2, 0.0], [0.0, 0.2]];
        let (inv_dm, area) = inverse_rest_2d(&pat);
        assert!((area - 0.02).abs() < 1e-6);

        // Rigid rotation: stretch = 1.0, zero tensile forces.
        let rigid = [
            Vec3::new(1.0, 2.0, 3.0),
            Vec3::new(1.0, 2.2, 3.0),
            Vec3::new(1.0, 2.0, 3.2),
        ];
        let (lam, _, forces) = triangle_stress(rigid, inv_dm, area);
        assert!((lam - 1.0).abs() < 1e-5, "rigid stretch={lam}");
        for f in forces {
            assert!(f.length() < 1e-5, "rigid force={f:?}");
        }

        // Uniaxial stretch by s = 1.6 along skewed direction (2, 1, 0) / sqrt(5).
        let dir = Vec3::new(2.0, 1.0, 0.0).normalize();
        let s = 1.6f32;
        let stretch_pt = |u: [f32; 2]| {
            let p = Vec3::new(u[0], u[1], 0.0);
            p + dir * ((s - 1.0) * p.dot(dir))
        };
        let x = pat.map(stretch_pt);
        let (lam, w1, forces) = triangle_stress(x, inv_dm, area);
        assert!((lam - s).abs() < 1e-4, "expected {s}, got {lam}");
        assert!(
            w1.dot(dir).abs() > 0.9999,
            "expected w1 parallel to {dir:?}, got {w1:?}"
        );
        // Equilibrium: internal tensile forces sum to zero.
        let sum = forces[0] + forces[1] + forces[2];
        assert!(sum.length() < 1e-5, "force sum={sum:?}");
    }

    #[test]
    fn jacobi_eigensolver_extracts_opposing_separation_direction() {
        let dir = Vec3::new(2.0, 1.0, -0.5).normalize();
        let mut sep = Sym3::default();
        // Equal and opposite tensile forces +q and -q give separation tensor (q q^T)/|q|.
        let q = dir * 3.5;
        sep.add_m_op(q, 0.5);
        sep.add_m_op(-q, 0.5);
        sep.add_m_op(q - q, -0.5);
        let (eig, vec) = sep.principal_eigenpair();
        assert!((eig - 3.5).abs() < 1e-4, "eig={eig}");
        assert!(vec.dot(dir).abs() > 0.9999, "vec={vec:?}, dir={dir:?}");
    }
}
