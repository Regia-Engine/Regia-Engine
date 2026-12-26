// SPDX-License-Identifier: MIT
// Portions ported from CoACD (https://github.com/SarahWeiii/CoACD, commit
// 841fcd66e8720722db48abf633f59172dba5d2f8), src/cost.cpp, src/mcts.cpp, src/process.cpp; MIT licence.
// Copyright (c) 2022 Xinyue Wei, Minghua Liu
//
// Permission is hereby granted, free of charge, to any person obtaining a copy
// of this software and associated documentation files (the "Software"), to deal
// in the Software without restriction, including without limitation the rights
// to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
// copies of the Software, and to permit persons to whom the Software is
// furnished to do so, subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all
// copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
// IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
// FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
// AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
// LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
// OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
// SOFTWARE.

//! Collision-aware decomposition for cooking (ADR-15487).
//!
//! CoACD's volume radius, max-of-two concavity, worst-part tree search, minimum
//! reward backup, and merge against original parts are adapted to existing Regia
//! geometry. Upstream third-party code is not included. This is a bounded Rust
//! adaptation, not bit-compatible with the C++ implementation.
//!
//! Distances are fractions of the input's largest bounding-box extent. The surface
//! term is a **sampled estimate**, not a certified continuous Hausdorff bound.
//! Same build/platform, mesh order, parameters and seed produce identical output.
//! Runs allocate and are intended for offline cooking, never a simulation step.

use std::collections::BTreeMap;
use std::sync::Arc;

use glam::DVec3;
use regia_asset::CpuMesh;
use regia_core::fuzz::FuzzRng;
use regia_core::math::Vec3;
use regia_core::mesh_query::{TriBvh, TriMesh};
use regia_gen::Plane;
use serde::{Deserialize, Serialize};

use super::{ConvexHull, convex_hull_of_points};

/// Explicit work and quality settings; resolution counts additional area-weighted
/// samples per surface, in addition to every vertex and triangle centroid.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Params {
    /// Maximum normalized concavity, greater than zero and at most one.
    pub threshold: f32,
    /// Most output hulls (1 through 64); a cap can prevent meeting the threshold.
    pub max_hulls: u32,
    /// Additional samples per surface (32 through 16384).
    pub resolution: u32,
    /// Seed shared by sampling and shuffled cut candidates.
    pub seed: u64,
    /// MCTS expansion/rollout iterations per cut (1 through 512).
    pub mcts_iterations: u32,
    /// Positions per candidate normal (1 through 16).
    pub mcts_nodes: u32,
    /// Look-ahead cut depth (1 through 6).
    pub mcts_depth: u32,
    /// Maximum actual cuts on a path (1 through 16).
    pub max_depth: u32,
    /// Whether to try quality-preserving hull merges after cutting.
    pub merge: bool,
}

impl Default for Params {
    fn default() -> Self {
        Self {
            threshold: 0.05,
            max_hulls: 32,
            resolution: 2000,
            seed: 1234,
            mcts_iterations: 48,
            mcts_nodes: 3,
            mcts_depth: 3,
            max_depth: 12,
            merge: true,
        }
    }
}

/// Validation or geometry failure, with stable agent-facing codes.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum Error {
    /// A setting lies outside its supported finite range.
    #[error("invalid collision-aware parameter: {0}")]
    BadParams(&'static str),
    /// The mesh has no nondegenerate triangles.
    #[error("mesh has no nondegenerate triangles")]
    EmptyMesh,
    /// A closed, consistently oriented two-manifold surface is required.
    #[error("mesh must be closed with consistent winding")]
    NotClosed,
    /// The mesh has no three-dimensional convex hull.
    #[error("mesh has no volume")]
    FlatMesh,
    /// A hull or query mesh cannot be constructed.
    #[error("invalid geometry")]
    BadMesh,
    /// Input exceeds the bounded offline geometry budget.
    #[error("mesh exceeds 100000 vertices or 200000 triangles")]
    MeshLimit,
}

impl Error {
    /// Stable lowercase protocol code.
    pub fn code(&self) -> &'static str {
        match self {
            Self::BadParams(_) => "bad_params",
            Self::EmptyMesh => "empty_mesh",
            Self::NotClosed => "mesh_not_closed",
            Self::FlatMesh => "flat_mesh",
            Self::BadMesh => "bad_mesh",
            Self::MeshLimit => "mesh_limit",
        }
    }
}

impl Params {
    /// Checks ranges before doing any geometry work.
    ///
    /// # Errors
    /// Returns [`Error::BadParams`] naming the invalid field.
    pub fn validate(&self) -> Result<(), Error> {
        for (valid, field) in [
            (
                self.threshold.is_finite() && self.threshold > 0.0 && self.threshold <= 1.0,
                "threshold",
            ),
            ((1..=64).contains(&self.max_hulls), "max_hulls"),
            ((32..=16384).contains(&self.resolution), "resolution"),
            ((1..=512).contains(&self.mcts_iterations), "mcts_iterations"),
            ((1..=16).contains(&self.mcts_nodes), "mcts_nodes"),
            ((1..=6).contains(&self.mcts_depth), "mcts_depth"),
            ((1..=16).contains(&self.max_depth), "max_depth"),
        ] {
            if !valid {
                return Err(Error::BadParams(field));
            }
        }
        Ok(())
    }
}

/// Deterministic operation counts and sampled quality, without wall-clock data.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Stats {
    /// Number of output convex hulls.
    pub hull_count: usize,
    /// Maximum per-piece normalized collision-aware concavity.
    pub max_concavity: f32,
    /// Whether every output piece meets the requested sampled threshold.
    pub threshold_met: bool,
    /// Actual accepted cuts.
    pub cuts: u32,
    /// Accepted merges, each evaluated against the union of original parts.
    pub merges: u32,
    /// Candidate split evaluations, including look-ahead and invalid cuts.
    pub candidate_evaluations: u64,
    /// MCTS rollouts performed.
    pub rollouts: u64,
}

/// Output hulls in the input coordinate system, largest volume first, and quality.
#[derive(Debug, Clone, PartialEq)]
pub struct Output {
    /// Outward triangles and hull vertices, without vertex decimation.
    pub hulls: Vec<ConvexHull>,
    /// Quality and deterministic work counters.
    pub stats: Stats,
}

fn cpu(mesh: &TriMesh) -> CpuMesh {
    CpuMesh {
        positions: mesh.positions().iter().map(|p| p.to_array()).collect(),
        indices: mesh.triangles().iter().flatten().copied().collect(),
        ..Default::default()
    }
}

fn tri(mesh: &CpuMesh) -> Result<TriMesh, Error> {
    TriMesh::from_indices(
        mesh.positions.iter().copied().map(Vec3::from_array).collect(),
        &mesh.indices,
    )
    .map_err(|_| Error::BadMesh)
}

// Keep referenced positions in input order so removing unused points preserves hull tie order.
fn compact_positions(mesh: &mut CpuMesh) {
    let mut used = vec![false; mesh.positions.len()];
    for &i in &mesh.indices {
        used[i as usize] = true;
    }
    let mut remap = vec![0; mesh.positions.len()];
    let mut positions = Vec::new();
    for (index, &point) in mesh.positions.iter().enumerate() {
        if used[index] {
            remap[index] = positions.len() as u32;
            positions.push(point);
        }
    }
    for i in &mut mesh.indices {
        *i = remap[*i as usize];
    }
    mesh.positions = positions;
}

fn volume(mesh: &CpuMesh) -> f64 {
    let Some(&origin) = mesh.positions.first() else {
        return 0.0;
    };
    let origin = Vec3::from_array(origin).as_dvec3();
    mesh.indices
        .as_chunks::<3>()
        .0
        .iter()
        .map(|t| {
            let [a, b, c] = t.map(|i| Vec3::from_array(mesh.positions[i as usize]).as_dvec3() - origin);
            a.dot(b.cross(c)) / 6.0
        })
        .sum::<f64>()
        .abs()
}

// CoACD ComputeRv: volume difference expressed as the radius of a sphere, scaled by k=0.3.
fn radius_error(mesh_volume: f64, hull_volume: f64) -> f32 {
    (0.3 * (3.0 * (hull_volume - mesh_volume).abs() / (4.0 * std::f64::consts::PI)).cbrt()) as f32
}

#[derive(Clone)]
struct Piece {
    mesh: CpuMesh,
    hull: ConvexHull,
    radius: f32,
    depth: u32,
}

impl Piece {
    fn new(mesh: CpuMesh, depth: u32) -> Option<Self> {
        let points: Vec<Vec3> = mesh.positions.iter().copied().map(Vec3::from_array).collect();
        let hull = convex_hull_of_points(&points, 0)?;
        let radius = radius_error(volume(&mesh), hull.volume() as f64);
        Some(Self {
            mesh,
            hull,
            radius,
            depth,
        })
    }

    fn cost(&self, params: &Params) -> Result<f32, Error> {
        Ok(self.radius.max(surface_distance(
            &tri(&self.mesh)?,
            &hull_mesh(&self.hull)?,
            params.resolution,
            params.seed,
        )?))
    }
}

fn hull_mesh(hull: &ConvexHull) -> Result<TriMesh, Error> {
    TriMesh::new(hull.vertices.clone(), hull.triangles.clone()).map_err(|_| Error::BadMesh)
}

fn random_unit(rng: &mut FuzzRng) -> f64 {
    (rng.next_u64() >> 11) as f64 / ((1u64 << 53) as f64)
}

fn samples(mesh: &TriMesh, resolution: u32, seed: u64) -> Vec<Vec3> {
    let mut points = mesh.positions().to_vec();
    let mut areas = Vec::with_capacity(mesh.triangle_count());
    let mut total = 0.0_f64;
    for i in 0..mesh.triangle_count() as u32 {
        let [a, b, c] = mesh.triangle(i);
        points.push(((a.as_dvec3() + b.as_dvec3() + c.as_dvec3()) / 3.0).as_vec3());
        total += (b.as_dvec3() - a.as_dvec3())
            .cross(c.as_dvec3() - a.as_dvec3())
            .length();
        areas.push(total);
    }
    let mut rng = FuzzRng::new(seed);
    for _ in 0..resolution {
        let target = random_unit(&mut rng) * total;
        let i = areas.partition_point(|&area| area <= target).min(areas.len() - 1);
        let [a, b, c] = mesh.triangle(i as u32).map(|p| p.as_dvec3());
        let u = random_unit(&mut rng).sqrt();
        let v = random_unit(&mut rng);
        points.push((a * (1.0 - u) + b * (u * (1.0 - v)) + c * (u * v)).as_vec3());
    }
    points
}

fn surface_distance(a: &TriMesh, b: &TriMesh, resolution: u32, seed: u64) -> Result<f32, Error> {
    let ta = TriBvh::build(a.clone()).map_err(|_| Error::BadMesh)?;
    let tb = TriBvh::build(b.clone()).map_err(|_| Error::BadMesh)?;
    let mut distance = 0.0_f32;
    for (source, target) in [(a, &tb), (b, &ta)] {
        for p in samples(source, resolution, seed) {
            let nearest = target.closest_point(p, f32::MAX).ok_or(Error::BadMesh)?;
            distance = distance.max(nearest.distance);
        }
    }
    Ok(distance)
}

fn checked_mesh(mesh: &TriMesh) -> Result<CpuMesh, Error> {
    if mesh.positions().len() > 100000 || mesh.triangle_count() > 200000 {
        return Err(Error::MeshLimit);
    }
    if mesh.is_empty() {
        return Err(Error::EmptyMesh);
    }
    let mut out = cpu(mesh);
    out.indices.clear();
    let mut ids = BTreeMap::new();
    let mut welded = Vec::with_capacity(out.positions.len());
    for p in &out.positions {
        let key = p.map(|v| if v == 0.0 { 0 } else { v.to_bits() });
        let next = ids.len();
        welded.push(*ids.entry(key).or_insert(next));
    }
    let mut edges = BTreeMap::<(usize, usize), (u32, i32)>::new();
    for &t in mesh.triangles() {
        let [a, b, c] = t.map(|i| mesh.positions()[i as usize].as_dvec3());
        if (b - a).cross(c - a).length_squared() == 0.0 {
            continue;
        }
        out.indices.extend(t);
        for k in 0..3 {
            let (a, b) = (welded[t[k] as usize], welded[t[(k + 1) % 3] as usize]);
            let entry = edges.entry((a.min(b), a.max(b))).or_default();
            entry.0 += 1;
            entry.1 += if a < b { 1 } else { -1 };
        }
    }
    if out.indices.is_empty() {
        return Err(Error::EmptyMesh);
    }
    if edges.values().any(|&(count, balance)| count != 2 || balance != 0) {
        return Err(Error::NotClosed);
    }
    compact_positions(&mut out);
    // Orient globally inverted surfaces outward before capped clipping.
    let origin = Vec3::from_array(out.positions[0]).as_dvec3();
    let signed: f64 = out
        .indices
        .as_chunks::<3>()
        .0
        .iter()
        .map(|t| {
            let [a, b, c] = t.map(|i| Vec3::from_array(out.positions[i as usize]).as_dvec3() - origin);
            a.dot(b.cross(c))
        })
        .sum();
    if signed < 0.0 {
        for t in out.indices.as_chunks_mut::<3>().0 {
            t.swap(1, 2);
        }
    }
    Ok(out)
}

fn normalization(mesh: &TriMesh) -> Result<(Vec3, f32), Error> {
    if mesh.is_empty() {
        return Err(Error::EmptyMesh);
    }
    let bounds = mesh.bounds();
    let size = (bounds.max.as_dvec3() - bounds.min.as_dvec3()).max_element();
    if size <= 0.0 || size > f32::MAX as f64 {
        return Err(Error::BadMesh);
    }
    let center = ((bounds.min.as_dvec3() + bounds.max.as_dvec3()) * 0.5).as_vec3();
    Ok((center, size as f32))
}

fn split(piece: &Piece, plane: Plane, stats: &mut Stats) -> Option<[Arc<Piece>; 2]> {
    stats.candidate_evaluations += 1;
    let a = regia_gen::clip(&piece.mesh, plane, true).ok()?;
    let b = regia_gen::clip(
        &piece.mesh,
        Plane {
            normal: plane.normal.map(|v| -v),
            offset: -plane.offset,
        },
        true,
    )
    .ok()?;
    let a = Piece::new(a, piece.depth + 1)?;
    let b = Piece::new(b, piece.depth + 1)?;
    if volume(&a.mesh) < 1e-12 || volume(&b.mesh) < 1e-12 {
        return None;
    }
    Some([Arc::new(a), Arc::new(b)])
}

fn moves(piece: &Piece, nodes: u32, rng: &mut FuzzRng) -> Vec<Plane> {
    let mut normals = vec![Vec3::X, Vec3::Y, Vec3::Z];
    // Oblique candidates permit rotated notches and non-axis-aligned collision features.
    for _ in 0..3 {
        let v = Vec3::new(
            random_unit(rng) as f32 - 0.5,
            random_unit(rng) as f32 - 0.5,
            random_unit(rng) as f32 - 0.5,
        );
        if let Some(n) = v.try_normalize() {
            normals.push(n);
        }
    }
    let mut result = Vec::new();
    for normal in normals {
        let (mut lo, mut hi) = (f32::MAX, f32::MIN);
        for &p in &piece.mesh.positions {
            let d = normal.dot(Vec3::from_array(p));
            lo = lo.min(d);
            hi = hi.max(d);
        }
        for i in 1..=nodes {
            // Avoid planes exactly through input vertices, which create ambiguous zero-area caps.
            let offset = lo + (hi - lo) * (i as f32 / (nodes + 1) as f32 + 1e-5);
            result.push(Plane {
                normal: normal.to_array(),
                offset,
            });
        }
    }
    for i in (1..result.len()).rev() {
        let j = rng.below(i + 1);
        result.swap(i, j);
    }
    result
}

fn worst(parts: &[Arc<Piece>]) -> usize {
    parts
        .iter()
        .enumerate()
        .max_by(|(a, x), (b, y)| x.radius.total_cmp(&y.radius).then_with(|| b.cmp(a)))
        .map_or(0, |(i, _)| i)
}

struct Node {
    parts: Vec<Arc<Piece>>,
    parent: Option<usize>,
    children: Vec<usize>,
    moves: Vec<Plane>,
    visits: u32,
    quality: f32,
    depth: u32,
    cumulative: f32,
}

impl Node {
    fn new(
        parts: Vec<Arc<Piece>>,
        parent: Option<usize>,
        depth: u32,
        cumulative: f32,
        p: &Params,
        rng: &mut FuzzRng,
    ) -> Self {
        let available = moves(&parts[worst(&parts)], p.mcts_nodes, rng);
        Self {
            parts,
            parent,
            children: Vec::new(),
            moves: available,
            visits: 0,
            quality: f32::INFINITY,
            depth,
            cumulative,
        }
    }
}

fn replace(parts: &[Arc<Piece>], index: usize, children: [Arc<Piece>; 2]) -> Vec<Arc<Piece>> {
    let mut result = parts.to_vec();
    result.remove(index);
    result.extend(children);
    result
}

// CoACD default_policy: greedily cut the current worst part using coarse midpoint proposals.
fn rollout(
    mut parts: Vec<Arc<Piece>>,
    mut depth: u32,
    mut cost: f32,
    p: &Params,
    rng: &mut FuzzRng,
    stats: &mut Stats,
) -> f32 {
    while depth < p.mcts_depth {
        let index = worst(&parts);
        let mut best = None;
        let mut best_cost = f32::INFINITY;
        for plane in moves(&parts[index], 1, rng).into_iter().take(6) {
            if let Some(children) = split(&parts[index], plane, stats) {
                let value = children[0].radius.max(children[1].radius);
                if value < best_cost {
                    best_cost = value;
                    best = Some(children);
                }
            }
        }
        if let Some(children) = best {
            parts = replace(&parts, index, children);
        }
        cost += parts[worst(&parts)].radius;
        depth += 1;
    }
    cost / p.mcts_depth as f32
}

fn search(piece: Arc<Piece>, p: &Params, rng: &mut FuzzRng, stats: &mut Stats) -> Option<[Arc<Piece>; 2]> {
    let exploration = piece.radius / (p.mcts_depth as f32 * 2.0_f32.sqrt());
    let mut tree = vec![Node::new(vec![piece], None, 0, 0.0, p, rng)];
    for _ in 0..p.mcts_iterations {
        let mut at = 0;
        loop {
            if tree[at].depth >= p.mcts_depth {
                break;
            }
            let index = worst(&tree[at].parts);
            let mut expanded = false;
            while let Some(plane) = tree[at].moves.pop() {
                if let Some(children) = split(&tree[at].parts[index], plane, stats) {
                    let parts = replace(&tree[at].parts, index, children);
                    let cumulative = tree[at].cumulative + parts[worst(&parts)].radius;
                    let child = tree.len();
                    let node = Node::new(parts, Some(at), tree[at].depth + 1, cumulative, p, rng);
                    tree.push(node);
                    tree[at].children.push(child);
                    at = child;
                    expanded = true;
                    break;
                }
            }
            if expanded || tree[at].children.is_empty() {
                break;
            }
            let score = |i: usize| {
                tree[i].quality
                    - exploration
                        * (2.0 * (tree[at].visits.max(1) as f32).ln() / tree[i].visits.max(1) as f32).sqrt()
            };
            at = *tree[at]
                .children
                .iter()
                .min_by(|&&a, &&b| score(a).total_cmp(&score(b)).then(a.cmp(&b)))?;
        }
        let reward = rollout(
            tree[at].parts.clone(),
            tree[at].depth,
            tree[at].cumulative,
            p,
            rng,
            stats,
        );
        stats.rollouts += 1;
        let mut ancestor = Some(at);
        while let Some(i) = ancestor {
            tree[i].visits += 1;
            tree[i].quality = tree[i].quality.min(reward);
            ancestor = tree[i].parent;
        }
    }
    let best = *tree[0]
        .children
        .iter()
        .min_by(|&&a, &&b| tree[a].quality.total_cmp(&tree[b].quality).then(a.cmp(&b)))?;
    Some([tree[best].parts[0].clone(), tree[best].parts[1].clone()])
}

struct Leaf {
    tri: TriMesh,
    bvh: TriBvh,
    min: DVec3,
    max: DVec3,
    volume: f64,
    points: Vec<Vec3>,
}

impl Leaf {
    fn from_piece(piece: &Piece) -> Result<Self, Error> {
        let tri_mesh = tri(&piece.mesh)?;
        let bounds = tri_mesh.bounds();
        let bvh = TriBvh::build(tri_mesh.clone()).map_err(|_| Error::BadMesh)?;
        let points = piece
            .mesh
            .positions
            .iter()
            .copied()
            .map(Vec3::from_array)
            .collect();
        Ok(Self {
            tri: tri_mesh,
            bvh,
            min: bounds.min.as_dvec3(),
            max: bounds.max.as_dvec3(),
            volume: volume(&piece.mesh),
            points,
        })
    }
}

struct MergeGroup {
    leaves: Vec<Arc<Leaf>>,
    hull: ConvexHull,
    volume: f64,
    cost: f32,
}

// Generalized winding number (Van Oosterom & Strackee 1983; Jacobson et al. 2013)
// classifies interior probes on closed outward leaf solids without ray-edge fragility.
fn leaf_contains(leaf: &Leaf, p: DVec3) -> bool {
    const PAD: f64 = 1e-5;
    if p.x < leaf.min.x - PAD
        || p.y < leaf.min.y - PAD
        || p.z < leaf.min.z - PAD
        || p.x > leaf.max.x + PAD
        || p.y > leaf.max.y + PAD
        || p.z > leaf.max.z + PAD
    {
        return false;
    }
    let positions = leaf.tri.positions();
    let mut total = 0.0_f64;
    for &[i0, i1, i2] in leaf.tri.triangles() {
        let a = positions[i0 as usize].as_dvec3() - p;
        let b = positions[i1 as usize].as_dvec3() - p;
        let c = positions[i2 as usize].as_dvec3() - p;
        let la = a.length();
        let lb = b.length();
        let lc = c.length();
        let den = la * lb * lc + a.dot(b) * lc + a.dot(c) * lb + b.dot(c) * la;
        total += 2.0 * a.dot(b.cross(c)).atan2(den);
    }
    total > 2.0 * std::f64::consts::PI
}

// Evaluate bidirectional surface distance between the exterior boundary of a merged leaf
// group and its convex hull. Every hull point lies on or outside the solid union, so its
// nearest union point always lies on the exterior boundary; leaf samples discard internal
// cut interfaces whose outward probe enters a sibling leaf.
fn merged_surface_distance(
    leaves: &[Arc<Leaf>],
    hull: &ConvexHull,
    resolution: u32,
    seed: u64,
) -> Result<f32, Error> {
    const INSET_MAX: f64 = 1e-5;
    const PROBE_EPS: f64 = 2e-6;

    let hull_tri = hull_mesh(hull)?;
    let hull_bvh = TriBvh::build(hull_tri.clone()).map_err(|_| Error::BadMesh)?;
    let mut distance = 0.0_f32;

    for q in samples(&hull_tri, resolution, seed) {
        let mut nearest = f32::MAX;
        for leaf in leaves {
            if let Some(hit) = leaf.bvh.closest_point(q, nearest) {
                nearest = nearest.min(hit.distance);
            }
        }
        if nearest == f32::MAX {
            return Err(Error::BadMesh);
        }
        distance = distance.max(nearest);
    }

    let is_exterior = |leaf_idx: usize, pt: DVec3, centroid: DVec3, normal: DVec3| -> bool {
        let dir = centroid - pt;
        let len = dir.length();
        let inset = if len > 0.0 {
            dir * (len.min(INSET_MAX) / len)
        } else {
            DVec3::ZERO
        };
        let probe = pt + inset + normal * PROBE_EPS;
        leaves
            .iter()
            .enumerate()
            .all(|(other_idx, other)| other_idx == leaf_idx || !leaf_contains(other, probe))
    };

    let mut areas = Vec::new();
    let mut tris = Vec::new();
    let mut total = 0.0_f64;
    for (leaf_idx, leaf) in leaves.iter().enumerate() {
        for tri_idx in 0..leaf.tri.triangle_count() as u32 {
            let [a, b, c] = leaf.tri.triangle(tri_idx).map(|p| p.as_dvec3());
            let cross = (b - a).cross(c - a);
            let area2 = cross.length();
            if area2 <= 1e-18 {
                continue;
            }
            let normal = cross / area2;
            let centroid = (a + b + c) / 3.0;
            for pt in [a, b, c, centroid] {
                if is_exterior(leaf_idx, pt, centroid, normal) {
                    let hit = hull_bvh
                        .closest_point(pt.as_vec3(), f32::MAX)
                        .ok_or(Error::BadMesh)?;
                    distance = distance.max(hit.distance);
                }
            }
            total += area2;
            areas.push(total);
            tris.push((leaf_idx, tri_idx, normal, centroid));
        }
    }
    if areas.is_empty() || total <= 0.0 {
        return Err(Error::BadMesh);
    }
    let mut rng = FuzzRng::new(seed);
    for _ in 0..resolution {
        let target = random_unit(&mut rng) * total;
        let idx = areas.partition_point(|&area| area <= target).min(areas.len() - 1);
        let (leaf_idx, tri_idx, normal, centroid) = tris[idx];
        let [a, b, c] = leaves[leaf_idx].tri.triangle(tri_idx).map(|p| p.as_dvec3());
        let u = random_unit(&mut rng).sqrt();
        let v = random_unit(&mut rng);
        let pt = a * (1.0 - u) + b * (u * (1.0 - v)) + c * (u * v);
        if is_exterior(leaf_idx, pt, centroid, normal) {
            let hit = hull_bvh
                .closest_point(pt.as_vec3(), f32::MAX)
                .ok_or(Error::BadMesh)?;
            distance = distance.max(hit.distance);
        }
    }
    Ok(distance)
}

/// Decomposes a closed mesh with sampled collision-aware concavity, bounded MCTS
/// cut search and an optional merge pass. Check `stats.threshold_met` before using
/// a hull-limited result as a quality-approved collider.
///
/// # Errors
/// Rejects invalid parameters, empty/flat meshes and nonclosed/inconsistent input.
pub fn decompose(mesh: &TriMesh, params: &Params) -> Result<Output, Error> {
    let _span = tracing::info_span!("collision_aware_decompose", triangles = mesh.triangle_count()).entered();
    params.validate()?;
    let mut source = checked_mesh(mesh)?;
    let (center, scale) = normalization(&tri(&source)?)?;
    for p in &mut source.positions {
        *p = ((Vec3::from_array(*p).as_dvec3() - center.as_dvec3()) / scale as f64)
            .as_vec3()
            .to_array();
    }
    let initial = Piece::new(source, 0).ok_or(Error::FlatMesh)?;
    let cost = initial.cost(params)?;
    let mut parts = vec![(Arc::new(initial), cost, false)];
    let mut stats = Stats::default();
    let mut rng = FuzzRng::new(params.seed);
    while parts.len() < params.max_hulls as usize {
        let next = parts
            .iter()
            .enumerate()
            .filter(|(_, v)| !v.2 && v.1 > params.threshold && v.0.depth < params.max_depth)
            .max_by(|(a, x), (b, y)| x.1.total_cmp(&y.1).then_with(|| b.cmp(a)))
            .map(|(i, _)| i);
        let Some(index) = next else {
            break;
        };
        let Some(children) = search(parts[index].0.clone(), params, &mut rng, &mut stats) else {
            parts[index].2 = true;
            continue;
        };
        let costs = [children[0].cost(params)?, children[1].cost(params)?];
        parts.remove(index);
        parts.extend(
            children
                .into_iter()
                .zip(costs)
                .map(|(part, cost)| (part, cost, false)),
        );
        stats.cuts += 1;
    }
    let mut hulls: Vec<ConvexHull> = if params.merge && parts.len() > 1 {
        let mut groups = Vec::with_capacity(parts.len());
        for (piece, cost, _) in parts {
            let leaf = Arc::new(Leaf::from_piece(&piece)?);
            let vol = leaf.volume;
            groups.push(MergeGroup {
                leaves: vec![leaf],
                hull: piece.hull.clone(),
                volume: vol,
                cost,
            });
        }
        loop {
            let mut best: Option<(usize, usize, MergeGroup)> = None;
            let mut best_cost = params.threshold;
            for a in 0..groups.len() {
                for b in a + 1..groups.len() {
                    // Retain original leaf patches so accumulated error is never lost across merges.
                    let points: Vec<Vec3> = groups[a]
                        .leaves
                        .iter()
                        .chain(&groups[b].leaves)
                        .flat_map(|leaf| leaf.points.iter().copied())
                        .collect();
                    let Some(hull) = convex_hull_of_points(&points, 0) else {
                        continue;
                    };
                    let merged_volume = groups[a].volume + groups[b].volume;
                    let radius = radius_error(merged_volume, hull.volume() as f64);
                    if radius > best_cost {
                        continue;
                    }
                    let mut leaves = Vec::with_capacity(groups[a].leaves.len() + groups[b].leaves.len());
                    leaves.extend(groups[a].leaves.iter().cloned());
                    leaves.extend(groups[b].leaves.iter().cloned());
                    let surface = merged_surface_distance(&leaves, &hull, params.resolution, params.seed)?;
                    let cost = radius.max(surface);
                    if cost < best_cost || (best.is_none() && cost <= best_cost) {
                        best_cost = cost;
                        best = Some((
                            a,
                            b,
                            MergeGroup {
                                leaves,
                                hull,
                                volume: merged_volume,
                                cost,
                            },
                        ));
                    }
                }
            }
            let Some((a, b, merged)) = best else {
                break;
            };
            groups.remove(b);
            groups.remove(a);
            groups.push(merged);
            stats.merges += 1;
        }
        stats.max_concavity = groups.iter().map(|g| g.cost).fold(0.0, f32::max);
        groups.into_iter().map(|g| g.hull).collect()
    } else {
        stats.max_concavity = parts.iter().map(|v| v.1).fold(0.0, f32::max);
        parts.into_iter().map(|(p, _, _)| p.hull.clone()).collect()
    };
    stats.threshold_met = stats.max_concavity <= params.threshold;
    for hull in &mut hulls {
        for v in &mut hull.vertices {
            *v = (v.as_dvec3() * scale as f64 + center.as_dvec3()).as_vec3();
        }
    }
    if hulls.iter().any(|h| !h.volume().is_finite() || h.volume() <= 0.0) {
        return Err(Error::BadMesh);
    }
    hulls.sort_by(|a, b| b.volume().total_cmp(&a.volume()));
    stats.hull_count = hulls.len();
    Ok(Output { hulls, stats })
}

struct HullPlanes {
    min: DVec3,
    max: DVec3,
    planes: Vec<(DVec3, f64)>,
}

fn push_unique_point(out: &mut Vec<DVec3>, p: DVec3) {
    if out.last().is_none_or(|&last| (p - last).length_squared() > 1e-24) {
        out.push(p);
    }
}

fn clip_polygon(poly: &[DVec3], normal: DVec3, offset: f64) -> Vec<DVec3> {
    if poly.len() < 3 {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(poly.len() + 1);
    let mut prev = poly[poly.len() - 1];
    let mut d_prev = normal.dot(prev) - offset;
    for &cur in poly {
        let d_cur = normal.dot(cur) - offset;
        let in_prev = d_prev <= 0.0;
        let in_cur = d_cur <= 0.0;
        if in_prev != in_cur {
            let denom = d_prev - d_cur;
            if denom.abs() > 0.0 {
                let t = (d_prev / denom).clamp(0.0, 1.0);
                push_unique_point(&mut out, prev + (cur - prev) * t);
            }
        }
        if in_cur {
            push_unique_point(&mut out, cur);
        }
        prev = cur;
        d_prev = d_cur;
    }
    while out.len() > 1 && (out[0] - out[out.len() - 1]).length_squared() <= 1e-24 {
        out.pop();
    }
    if out.len() < 3 {
        out.clear();
    }
    out
}

// Subtract other hull solids from each oriented hull face in f64. An outward probe
// (PROBE_EPS) combined with a smaller halfspace closure margin (SIDE_EPS < PROBE_EPS)
// removes opposing internal cut interfaces and closes rounding seams at multi-hull
// T-junctions, while duplicate exterior faces still probe outside and remain valid.
fn boundary_mesh(hulls: &[ConvexHull]) -> Result<TriMesh, Error> {
    const PROBE_EPS: f64 = 2e-6;
    const SIDE_EPS: f64 = 5e-7;
    const AABB_PAD: f64 = 1e-4;

    let hull_planes: Vec<HullPlanes> = hulls
        .iter()
        .map(|h| {
            let mut min = DVec3::splat(f64::INFINITY);
            let mut max = DVec3::splat(f64::NEG_INFINITY);
            for &v in &h.vertices {
                let p = v.as_dvec3();
                min = min.min(p);
                max = max.max(p);
            }
            let center = h.centroid().as_dvec3();
            let mut planes: Vec<(DVec3, f64)> = Vec::new();
            for t in &h.triangles {
                let [a, b, c] = t.map(|i| h.vertices[i as usize].as_dvec3());
                let cross = (b - a).cross(c - a);
                let len = cross.length();
                if len <= 1e-12 {
                    continue;
                }
                let n = cross / len;
                let d = h
                    .vertices
                    .iter()
                    .map(|v| n.dot(v.as_dvec3()))
                    .fold(f64::NEG_INFINITY, f64::max);
                if d <= n.dot(center) {
                    continue;
                }
                if planes
                    .iter()
                    .any(|&(pn, pd)| pn.dot(n) > 1.0 - 1e-10 && (pd - d).abs() <= 1e-7)
                {
                    continue;
                }
                planes.push((n, d));
            }
            HullPlanes { min, max, planes }
        })
        .collect();

    let mut positions: Vec<Vec3> = Vec::new();
    let mut triangles: Vec<[u32; 3]> = Vec::new();
    for (index, hull) in hulls.iter().enumerate() {
        for t in &hull.triangles {
            let pts = t.map(|i| hull.vertices[i as usize].as_dvec3());
            let cross = (pts[1] - pts[0]).cross(pts[2] - pts[0]);
            let len = cross.length();
            if len <= 1e-12 {
                continue;
            }
            let normal = cross / len;
            let fmin = pts[0].min(pts[1]).min(pts[2]);
            let fmax = pts[0].max(pts[1]).max(pts[2]);
            let mut fragments = vec![pts.to_vec()];
            for (other_idx, other) in hull_planes.iter().enumerate() {
                if other_idx == index {
                    continue;
                }
                if fmax.x < other.min.x - AABB_PAD
                    || fmax.y < other.min.y - AABB_PAD
                    || fmax.z < other.min.z - AABB_PAD
                    || fmin.x > other.max.x + AABB_PAD
                    || fmin.y > other.max.y + AABB_PAD
                    || fmin.z > other.max.z + AABB_PAD
                {
                    continue;
                }
                let mut outside = Vec::new();
                for mut remaining in fragments {
                    for &(pn, pd) in &other.planes {
                        if remaining.len() < 3 {
                            break;
                        }
                        let shifted = pd + SIDE_EPS - PROBE_EPS * pn.dot(normal);
                        let exterior = clip_polygon(&remaining, -pn, -shifted);
                        if exterior.len() >= 3 {
                            outside.push(exterior);
                        }
                        remaining = clip_polygon(&remaining, pn, shifted);
                    }
                }
                fragments = outside;
                if fragments.is_empty() {
                    break;
                }
            }
            for poly in fragments {
                for k in 1..poly.len() - 1 {
                    let (v0, v1, v2) = (poly[0], poly[k], poly[k + 1]);
                    let e0 = v1 - v0;
                    let e1 = v2 - v1;
                    let e2 = v0 - v2;
                    let area2 = e0.cross(v2 - v0).length();
                    let longest = e0.length().max(e1.length()).max(e2.length());
                    if area2 <= 1e-12 || longest <= 0.0 || area2 / longest <= 1e-6 {
                        continue;
                    }
                    let centroid = (v0 + v1 + v2) / 3.0;
                    let probe = centroid + normal * PROBE_EPS;
                    let inside_other = hull_planes.iter().enumerate().any(|(oi, hp)| {
                        oi != index
                            && probe.x >= hp.min.x - SIDE_EPS
                            && probe.y >= hp.min.y - SIDE_EPS
                            && probe.z >= hp.min.z - SIDE_EPS
                            && probe.x <= hp.max.x + SIDE_EPS
                            && probe.y <= hp.max.y + SIDE_EPS
                            && probe.z <= hp.max.z + SIDE_EPS
                            && hp.planes.iter().all(|&(pn, pd)| pn.dot(probe) <= pd + SIDE_EPS)
                    });
                    if inside_other {
                        continue;
                    }
                    let base = positions.len() as u32;
                    positions.extend([v0.as_vec3(), v1.as_vec3(), v2.as_vec3()]);
                    triangles.push([base, base + 1, base + 2]);
                }
            }
        }
    }
    TriMesh::new(positions, triangles).map_err(|_| Error::BadMesh)
}

/// Measures bidirectional sampled surface distance between a source and the
/// exterior boundary of the output hull union, normalized by the source's largest
/// referenced extent. Internal cut faces are removed by `f64` halfspace subtraction
/// with a `2e-6` outward probe and `5e-7` seam closure margin. This common A/B
/// evaluator does not certify continuous distance or measure the volume term.
///
/// # Errors
/// Rejects invalid/empty geometry, more than 64 hulls, or sample counts outside
/// 32 through 16384. Input hulls must be convex with outward triangles.
pub fn measure_concavity(
    mesh: &TriMesh,
    hulls: &[ConvexHull],
    resolution: u32,
    seed: u64,
) -> Result<f32, Error> {
    let _span = tracing::info_span!("collision_boundary_quality", hulls = hulls.len()).entered();
    if !(32..=16384).contains(&resolution) {
        return Err(Error::BadParams("resolution"));
    }
    if hulls.is_empty() || hulls.len() > 64 {
        return Err(Error::BadParams("max_hulls"));
    }
    let mut source = cpu(mesh);
    compact_positions(&mut source);
    let source = tri(&source)?;
    let (center, scale) = normalization(&source)?;
    let normalize = |p: Vec3| ((p.as_dvec3() - center.as_dvec3()) / scale as f64).as_vec3();
    let a = TriMesh::new(
        source.positions().iter().copied().map(normalize).collect(),
        source.triangles().to_vec(),
    )
    .map_err(|_| Error::BadMesh)?;
    let mut normalized = Vec::new();
    for h in hulls {
        hull_mesh(h)?;
        if !h.volume().is_finite() || h.volume() <= 0.0 {
            return Err(Error::BadMesh);
        }
        normalized.push(ConvexHull {
            vertices: h.vertices.iter().copied().map(normalize).collect(),
            triangles: h.triangles.clone(),
        });
    }
    surface_distance(&a, &boundary_mesh(&normalized)?, resolution, seed)
}
