// SPDX-License-Identifier: MPL-2.0
//! The polygon-modeling kernel (spec 127 § 4, § 5, § 7; ADR-10749): an editable triangle-mesh
//! document ([`EditMesh`]), its directed-edge connectivity view ([`connectivity`]) and the
//! modeling operations — face and boundary-edge extrude, edge bevel, loop cut, delete, selection
//! transform, plane cut, convex intersection and selection-restricted UV projection.
//!
//! Every operation is a pure function `(&EditMesh, …) -> Result<EditMesh, GenError>`: it never
//! mutates its input and allocates a fresh document, so on error the caller's document is the
//! one it passed in. The crate's determinism rules hold: `+ − × ÷`, `sqrt`, comparisons and
//! [`regia_core::math::det`] only, fixed iteration orders, no hash-map iteration on an output
//! path. Equal inputs give equal bits on every platform.
//!
//! Methods (public sources, `docs/provenance.md`): directed-edge connectivity after Campagna,
//! Kobbelt and Seidel, "Directed Edges — A Scalable Representation for Triangle Meshes" (1999),
//! over positions welded by their bits; the plane cut and convex intersection are
//! [`crate::clip`] and [`crate::intersect_convex`] (Sutherland–Hodgman, 1974), reused; the bevel
//! uses the quarter-circle and miter-join offsets of the crate's extrude bevel; the operations'
//! user-visible behavior (a lifted face region with side strips, an edge replaced by a strip of
//! `segments`, a ring of edge loops across a quad ring) follows public DCC user documentation,
//! with Regia's own construction (spec 127 § 17).
//!
//! **Welded semantics.** Vertex and edge inputs name *positions*: an edge `(a, b)` is the pair of
//! welded positions of vertices `a` and `b`, and a selected vertex moves or deletes every vertex
//! index at the same position bits (a UV seam never tears). Face inputs are triangle indices.
//!
//! **Faces.** [`connectivity`] pairs two triangles into one quad face when they share their
//! longest edge, lie in one plane and carry one material slot; every other triangle is a face of
//! its own. Loop cut walks these quads and bevel rebuilds them.
//!
//! ```
//! use regia_gen::edit::{EditMesh, extrude_faces};
//!
//! // A unit square in the XY plane, two triangles, extruded 1 m up into an open box.
//! let square = EditMesh {
//!     positions: vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [1.0, 1.0, 0.0], [0.0, 1.0, 0.0]],
//!     uvs: Vec::new(),
//!     triangles: vec![[0, 1, 2], [0, 2, 3]],
//!     materials: vec![0, 0],
//! };
//! let lifted = extrude_faces(&square, &[0, 1], [0.0, 0.0, 1.0], None)?;
//! assert_eq!(lifted.positions.len(), 8);
//! assert_eq!(lifted.triangles.len(), 10);
//! # Ok::<(), regia_gen::GenError>(())
//! ```

use std::collections::{BTreeMap, BTreeSet, HashMap};

use regia_core::math::det;

use crate::build::{cross, dot, face_normal, normalize, sub};
use crate::clip::{CAP_SOURCE, clip_tagged, intersect_convex_tagged};
use crate::triangulate::{signed_area2, triangulate_modeling_face};
use crate::uv::{box_axis, map as uv_map};
use crate::{
    Axis, CpuMesh, GenError, MAX_VERTICES, Plane, check_vertices, finite, mesh_hash, uv_box, uv_planar,
    weld_key,
};

/// The highest material slot a triangle may carry (slots are `0..=255`, like the blockout brushes).
pub const MAX_MATERIAL: u32 = 255;

/// The most quarter-circle segments [`bevel_edges`] accepts.
pub const MAX_BEVEL_SEGMENTS: u32 = 64;

/// The most edge loops one [`loop_cut`] inserts.
pub const MAX_LOOP_CUTS: u32 = 8;

/// The most faces one [`loop_cut`] ring walk may cross.
pub const MAX_RING_FACES: usize = 16_384;

/// "No half-edge": the opposite of a boundary or non-manifold half-edge, and the fan start of a
/// vertex no triangle uses.
pub const NO_EDGE: u32 = u32::MAX;

/// Two unit face normals whose dot product is at least this lie in one plane.
const COPLANAR_DOT: f32 = 1.0 - 1e-5;

/// A triangle-mesh document for polygon modeling (spec 127 § 4). Pure data; every operation is a
/// free function of this module.
///
/// Rules ([`EditMesh::validate`]): at most [`MAX_VERTICES`] positions and twice that many
/// triangles, `uvs` empty or one per position, `materials` one per triangle and each at most
/// [`MAX_MATERIAL`], every index in range, every value finite. Normals are derived, never stored.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct EditMesh {
    /// Vertex positions in object space, metres. `u32` indices refer to these.
    pub positions: Vec<[f32; 3]>,
    /// Per-vertex UV0. Empty means "no UVs yet"; [`uv_project`] fills them.
    pub uvs: Vec<[f32; 2]>,
    /// Triangles as index triples, counter-clockwise seen from outside.
    pub triangles: Vec<[u32; 3]>,
    /// Material slot per triangle (`0..=255`).
    pub materials: Vec<u32>,
}

impl EditMesh {
    /// Checks the document rules of spec 127 § 4.
    ///
    /// # Errors
    ///
    /// [`GenError::TooLarge`] above the vertex or triangle limit; [`GenError::InvalidInput`] for a
    /// length mismatch, an index out of range, a material slot above [`MAX_MATERIAL`] or a
    /// non-finite position or UV.
    pub fn validate(&self) -> Result<(), GenError> {
        check_vertices(self.positions.len())?;
        let max_triangles = 2 * MAX_VERTICES;
        if self.triangles.len() > max_triangles {
            return Err(GenError::TooLarge {
                what: "triangle count",
                value: self.triangles.len(),
                limit: max_triangles,
            });
        }
        if !self.uvs.is_empty() && self.uvs.len() != self.positions.len() {
            return Err(GenError::InvalidInput(format!(
                "uvs has {} entries for {} positions (empty or one per position)",
                self.uvs.len(),
                self.positions.len()
            )));
        }
        if self.materials.len() != self.triangles.len() {
            return Err(GenError::InvalidInput(format!(
                "materials has {} entries for {} triangles",
                self.materials.len(),
                self.triangles.len()
            )));
        }
        let n = self.positions.len() as u64;
        if let Some((t, _)) = self
            .triangles
            .iter()
            .enumerate()
            .find(|(_, tri)| tri.iter().any(|&i| u64::from(i) >= n))
        {
            return Err(GenError::InvalidInput(format!(
                "triangle {t} has an index out of range"
            )));
        }
        if let Some(&m) = self.materials.iter().find(|&&m| m > MAX_MATERIAL) {
            return Err(GenError::InvalidInput(format!(
                "material slot {m} is above {MAX_MATERIAL}"
            )));
        }
        finite("positions", self.positions.as_flattened())?;
        finite("uvs", self.uvs.as_flattened())
    }

    /// A document from an engine mesh: positions, UV0 when it has one per position, its triangles,
    /// and `material` on every triangle. Normals, tangents, colors, skin and morph targets are
    /// dropped.
    ///
    /// # Errors
    ///
    /// [`GenError::InvalidInput`] when the index count is not a multiple of 3, or as
    /// [`EditMesh::validate`].
    pub fn from_cpu_mesh(mesh: &CpuMesh, material: u32) -> Result<Self, GenError> {
        if !mesh.indices.len().is_multiple_of(3) {
            return Err(GenError::InvalidInput(
                "the index count is not a multiple of 3".into(),
            ));
        }
        let triangles: Vec<[u32; 3]> = mesh.indices.as_chunks::<3>().0.to_vec();
        let out = Self {
            positions: mesh.positions.clone(),
            uvs: if mesh.uvs.len() == mesh.positions.len() {
                mesh.uvs.clone()
            } else {
                Vec::new()
            },
            materials: vec![material; triangles.len()],
            triangles,
        };
        out.validate()?;
        Ok(out)
    }

    /// The document as an engine mesh: positions, UVs (empty when the document has none) and
    /// indices; no normals (call [`crate::flat_normals`] for a preview).
    pub fn to_cpu_mesh(&self) -> CpuMesh {
        CpuMesh {
            positions: self.positions.clone(),
            uvs: self.uvs.clone(),
            indices: self.triangles.as_flattened().to_vec(),
            ..CpuMesh::default()
        }
    }

    /// A BLAKE3 hash (hex) of the whole document by bits: [`mesh_hash`] of
    /// [`EditMesh::to_cpu_mesh`] plus the material slots.
    pub fn hash(&self) -> String {
        let mut h = blake3::Hasher::new();
        h.update(b"regia_gen.edit_mesh.v1");
        h.update(mesh_hash(&self.to_cpu_mesh()).as_bytes());
        h.update(&(self.materials.len() as u64).to_le_bytes());
        for m in &self.materials {
            h.update(&m.to_le_bytes());
        }
        h.finalize().to_hex().to_string()
    }

    fn has_uvs(&self) -> bool {
        !self.uvs.is_empty()
    }

    fn uv(&self, i: u32) -> [f32; 2] {
        self.uvs.get(i as usize).copied().unwrap_or([0.0; 2])
    }

    /// Appends a vertex (a UV only when the document has UVs) and returns its index.
    fn push_vertex(&mut self, p: [f32; 3], uv: [f32; 2]) -> u32 {
        self.positions.push(p);
        if !self.uvs.is_empty() {
            self.uvs.push(uv);
        }
        (self.positions.len() - 1) as u32
    }

    fn corners(&self, t: usize) -> [[f32; 3]; 3] {
        self.triangles[t].map(|i| self.positions[i as usize])
    }
}

/// The directed-edge view of an [`EditMesh`] (spec 127 § 4): built on demand from positions
/// welded by their bits, never stored in the document.
///
/// Half-edge `h = 3 t + k` runs from corner `k` of triangle `t` to corner `(k + 1) % 3`.
#[derive(Clone, Debug, PartialEq)]
pub struct Connectivity {
    /// The welded vertex id of each vertex index (equal position bits share an id, `-0.0` welds
    /// with `0.0`; ids in first-seen order).
    pub welded: Vec<u32>,
    /// The number of welded vertices.
    pub welded_count: usize,
    /// The opposite half-edge of each half-edge, or [`NO_EDGE`] on a boundary, on a non-manifold
    /// edge (a welded directed edge used more than once) and on a degenerate triangle.
    pub opposite: Vec<u32>,
    /// Per welded vertex, the lowest outgoing boundary half-edge when the vertex is on a boundary,
    /// else its lowest outgoing half-edge; [`NO_EDGE`] for a vertex no triangle uses.
    pub fan_start: Vec<u32>,
    /// Boundary loops as half-edge lists, each chained head to tail; the lowest unused boundary
    /// half-edge starts the next loop, the lowest candidate wins at a fork.
    pub boundary_loops: Vec<Vec<u32>>,
    /// Welded directed edges used by more than one half-edge.
    pub non_manifold_edges: usize,
    /// Triangles whose welded corners repeat.
    pub degenerate_triangles: usize,
    /// The face id of each triangle.
    pub face_of: Vec<u32>,
    /// Each face's boundary loop as half-edges, counter-clockwise: three for a single triangle,
    /// four for a quad pair. Faces are numbered by their lowest triangle.
    pub faces: Vec<Vec<u32>>,
    edges: HashMap<(u32, u32), u32>,
    origin: Vec<u32>,
}

impl Connectivity {
    /// The next half-edge around the same triangle.
    pub fn next(h: u32) -> u32 {
        h - h % 3 + (h % 3 + 1) % 3
    }

    /// The previous half-edge around the same triangle.
    pub fn prev(h: u32) -> u32 {
        h - h % 3 + (h % 3 + 2) % 3
    }

    /// The triangle a half-edge belongs to.
    pub fn triangle(h: u32) -> u32 {
        h / 3
    }

    /// The welded vertex a half-edge starts at.
    pub fn origin(&self, h: u32) -> u32 {
        self.origin[h as usize]
    }

    /// The welded vertex a half-edge ends at.
    pub fn target(&self, h: u32) -> u32 {
        self.origin[Self::next(h) as usize]
    }

    /// The next outgoing half-edge around this half-edge's origin (`opposite(prev(h))`), or
    /// [`NO_EDGE`] at a boundary.
    pub fn swing(&self, h: u32) -> u32 {
        self.opposite[Self::prev(h) as usize]
    }

    /// The lowest half-edge from welded vertex `a` to welded vertex `b`, if any.
    pub fn find_edge(&self, a: u32, b: u32) -> Option<u32> {
        self.edges.get(&(a, b)).copied()
    }

    /// Whether `face` is a quad pair.
    pub fn is_quad(&self, face: u32) -> bool {
        self.faces.get(face as usize).is_some_and(|l| l.len() == 4)
    }
}

/// Builds the [`Connectivity`] of `mesh`: O(t) apart from the face pairing's constant work.
///
/// # Errors
///
/// As [`EditMesh::validate`].
pub fn connectivity(mesh: &EditMesh) -> Result<Connectivity, GenError> {
    let _span = tracing::trace_span!("regia_gen::edit::connectivity").entered();
    mesh.validate()?;
    let mut ids: HashMap<[u32; 3], u32> = HashMap::new();
    let welded: Vec<u32> = mesh
        .positions
        .iter()
        .map(|p| {
            let next = ids.len() as u32;
            *ids.entry(weld_key(*p)).or_insert(next)
        })
        .collect();
    let welded_count = ids.len();
    let nh = mesh.triangles.len() * 3;
    let origin: Vec<u32> = mesh
        .triangles
        .iter()
        .flat_map(|t| t.map(|i| welded[i as usize]))
        .collect();
    let mut degenerate_triangles = 0;
    let mut is_degenerate = vec![false; mesh.triangles.len()];
    for (t, flag) in is_degenerate.iter_mut().enumerate() {
        let w = [origin[3 * t], origin[3 * t + 1], origin[3 * t + 2]];
        if w[0] == w[1] || w[1] == w[2] || w[0] == w[2] {
            *flag = true;
            degenerate_triangles += 1;
        }
    }
    let mut edges: HashMap<(u32, u32), u32> = HashMap::new();
    let mut uses: HashMap<(u32, u32), u32> = HashMap::new();
    for h in 0..nh as u32 {
        if is_degenerate[(h / 3) as usize] {
            continue;
        }
        let key = (origin[h as usize], origin[Connectivity::next(h) as usize]);
        edges.entry(key).or_insert(h);
        *uses.entry(key).or_insert(0) += 1;
    }
    let non_manifold_edges = uses.values().filter(|&&n| n > 1).count();
    let mut opposite = vec![NO_EDGE; nh];
    for (h, slot) in opposite.iter_mut().enumerate() {
        let h = h as u32;
        if is_degenerate[(h / 3) as usize] {
            continue;
        }
        let (a, b) = (origin[h as usize], origin[Connectivity::next(h) as usize]);
        if uses.get(&(a, b)) == Some(&1)
            && uses.get(&(b, a)) == Some(&1)
            && let Some(&o) = edges.get(&(b, a))
        {
            *slot = o;
        }
    }
    // Fan starts: boundary half-edges first, then any outgoing half-edge; lowest wins.
    let mut fan_start = vec![NO_EDGE; welded_count];
    let mut fan_boundary = vec![false; welded_count];
    for h in 0..nh as u32 {
        if is_degenerate[(h / 3) as usize] {
            continue;
        }
        let v = origin[h as usize] as usize;
        let boundary = opposite[h as usize] == NO_EDGE;
        if fan_start[v] == NO_EDGE || (boundary && !fan_boundary[v]) {
            fan_start[v] = h;
            fan_boundary[v] = boundary;
        }
    }
    // Boundary loops.
    let mut starting: BTreeMap<u32, Vec<u32>> = BTreeMap::new();
    for h in 0..nh as u32 {
        if !is_degenerate[(h / 3) as usize] && opposite[h as usize] == NO_EDGE {
            starting.entry(origin[h as usize]).or_default().push(h);
        }
    }
    for list in starting.values_mut() {
        list.reverse(); // pop() yields the lowest
    }
    let mut boundary_loops = Vec::new();
    let mut unused: BTreeSet<u32> = starting.values().flatten().copied().collect();
    while let Some(&first) = unused.iter().next() {
        let start_v = origin[first as usize];
        if let Some(list) = starting.get_mut(&start_v) {
            list.retain(|&h| h != first);
        }
        unused.remove(&first);
        let mut ring = vec![first];
        let mut cur = first;
        loop {
            let v = origin[Connectivity::next(cur) as usize];
            if v == start_v {
                break;
            }
            let Some(next) = starting.get_mut(&v).and_then(Vec::pop) else {
                break;
            };
            unused.remove(&next);
            ring.push(next);
            cur = next;
        }
        boundary_loops.push(ring);
    }
    // Quad pairing: mutual longest edges, coplanar, one material.
    let longest: Vec<u32> = (0..mesh.triangles.len())
        .map(|t| {
            let p = mesh.corners(t);
            let mut best = 0;
            let mut best_len = -1.0f32;
            for k in 0..3 {
                let d = sub(p[(k + 1) % 3], p[k]);
                let len = dot(d, d);
                if len > best_len {
                    best_len = len;
                    best = k;
                }
            }
            (3 * t + best) as u32
        })
        .collect();
    let normals: Vec<[f32; 3]> = (0..mesh.triangles.len())
        .map(|t| {
            let p = mesh.corners(t);
            face_normal(p[0], p[1], p[2])
        })
        .collect();
    let mut face_of = vec![NO_EDGE; mesh.triangles.len()];
    let mut faces: Vec<Vec<u32>> = Vec::new();
    for t in 0..mesh.triangles.len() {
        if face_of[t] != NO_EDGE {
            continue;
        }
        let id = faces.len() as u32;
        face_of[t] = id;
        let d = longest[t];
        let o = opposite[d as usize];
        let pair = (o != NO_EDGE).then_some(o).filter(|&o| {
            let u = (o / 3) as usize;
            u != t
                && face_of[u] == NO_EDGE
                && longest[u] == o
                && mesh.materials[u] == mesh.materials[t]
                && !is_degenerate[t]
                && !is_degenerate[u]
                && dot(normals[t], normals[u]) >= COPLANAR_DOT
        });
        match pair {
            Some(o) => {
                face_of[(o / 3) as usize] = id;
                faces.push(vec![
                    Connectivity::next(o),
                    Connectivity::prev(o),
                    Connectivity::next(d),
                    Connectivity::prev(d),
                ]);
            }
            None => {
                let b = 3 * t as u32;
                faces.push(vec![b, b + 1, b + 2]);
            }
        }
    }
    Ok(Connectivity {
        welded,
        welded_count,
        opposite,
        fan_start,
        boundary_loops,
        non_manifold_edges,
        degenerate_triangles,
        face_of,
        faces,
        edges,
        origin,
    })
}

// --- shared helpers ---------------------------------------------------------------------------

fn add(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}

fn scaled(a: [f32; 3], s: f32) -> [f32; 3] {
    [a[0] * s, a[1] * s, a[2] * s]
}

fn len2(a: [f32; 3]) -> f32 {
    dot(a, a)
}

fn check_material(what: &str, m: u32) -> Result<(), GenError> {
    if m > MAX_MATERIAL {
        Err(GenError::InvalidInput(format!(
            "{what}: material slot {m} is above {MAX_MATERIAL}"
        )))
    } else {
        Ok(())
    }
}

fn check_offset(what: &str, offset: [f32; 3]) -> Result<(), GenError> {
    finite(&format!("{what}: offset"), &offset)?;
    if offset == [0.0; 3] {
        return Err(GenError::InvalidInput(format!("{what}: offset is zero")));
    }
    Ok(())
}

/// A per-triangle mask of `faces`, refusing an empty selection or an index out of range.
fn face_mask(what: &str, mesh: &EditMesh, faces: &[u32]) -> Result<Vec<bool>, GenError> {
    if faces.is_empty() {
        return Err(GenError::InvalidInput(format!("{what}: empty face selection")));
    }
    let mut mask = vec![false; mesh.triangles.len()];
    for &f in faces {
        match mask.get_mut(f as usize) {
            Some(m) => *m = true,
            None => {
                return Err(GenError::InvalidInput(format!(
                    "{what}: face {f} is out of range"
                )));
            }
        }
    }
    Ok(mask)
}

/// Welded pairs of an edge selection, refusing an empty selection, an index out of range and an
/// edge whose ends weld together.
fn welded_edges(
    what: &str,
    mesh: &EditMesh,
    conn: &Connectivity,
    edges: &[(u32, u32)],
) -> Result<Vec<(u32, u32)>, GenError> {
    if edges.is_empty() {
        return Err(GenError::InvalidInput(format!("{what}: empty edge selection")));
    }
    let n = mesh.positions.len();
    edges
        .iter()
        .map(|&(a, b)| {
            if a as usize >= n || b as usize >= n {
                return Err(GenError::InvalidInput(format!(
                    "{what}: edge ({a}, {b}) is out of range"
                )));
            }
            let (wa, wb) = (conn.welded[a as usize], conn.welded[b as usize]);
            if wa == wb {
                return Err(GenError::InvalidInput(format!(
                    "{what}: edge ({a}, {b}) has zero length"
                )));
            }
            Ok((wa, wb))
        })
        .collect()
}

fn vertex_index(mesh: &EditMesh, h: u32) -> u32 {
    mesh.triangles[(h / 3) as usize][(h % 3) as usize]
}

/// Appends quad `q` (counter-clockwise) as two triangles split along its longer diagonal (the
/// first diagonal on a tie), so the quad pairing of [`connectivity`] finds it again.
fn push_quad(out: &mut EditMesh, q: [u32; 4], material: u32) {
    for t in quad_tris(&out.positions, q) {
        out.triangles.push(t);
        out.materials.push(material);
    }
}

/// The two triangles of quad `q` split along its longer diagonal (the first on a tie).
fn quad_tris(positions: &[[f32; 3]], q: [u32; 4]) -> [[u32; 3]; 2] {
    let p = q.map(|i| positions[i as usize]);
    if len2(sub(p[2], p[0])) >= len2(sub(p[3], p[1])) {
        [[q[0], q[1], q[2]], [q[0], q[2], q[3]]]
    } else {
        [[q[0], q[1], q[3]], [q[1], q[2], q[3]]]
    }
}

/// Drops every vertex no triangle references, keeping the order of the rest.
fn compact(mesh: EditMesh) -> EditMesh {
    let mut used = vec![false; mesh.positions.len()];
    for t in &mesh.triangles {
        for &i in t {
            used[i as usize] = true;
        }
    }
    if used.iter().all(|&u| u) {
        return mesh;
    }
    let mut remap = vec![u32::MAX; mesh.positions.len()];
    let mut out = EditMesh {
        materials: mesh.materials,
        ..EditMesh::default()
    };
    for (i, &u) in used.iter().enumerate() {
        if u {
            remap[i] = out.positions.len() as u32;
            out.positions.push(mesh.positions[i]);
            if let Some(uv) = mesh.uvs.get(i) {
                out.uvs.push(*uv);
            }
        }
    }
    out.triangles = mesh
        .triangles
        .iter()
        .map(|t| t.map(|i| remap[i as usize]))
        .collect();
    out
}

fn finish(mesh: EditMesh) -> Result<EditMesh, GenError> {
    mesh.validate()?;
    Ok(mesh)
}

/// The UV of point `p` from triangle `tri` with corner UVs `uv`, by barycentric coordinates in the
/// triangle's plane (affine, so points outside the triangle extrapolate).
fn barycentric_uv(p: [f32; 3], tri: [[f32; 3]; 3], uv: [[f32; 2]; 3]) -> [f32; 2] {
    let v0 = sub(tri[1], tri[0]);
    let v1 = sub(tri[2], tri[0]);
    let v2 = sub(p, tri[0]);
    let (d00, d01, d11) = (dot(v0, v0), dot(v0, v1), dot(v1, v1));
    let (d20, d21) = (dot(v2, v0), dot(v2, v1));
    let denom = d00 * d11 - d01 * d01;
    if denom == 0.0 || !denom.is_finite() {
        return uv[0];
    }
    let b = (d11 * d20 - d01 * d21) / denom;
    let c = (d00 * d21 - d01 * d20) / denom;
    let a = 1.0 - b - c;
    [
        a * uv[0][0] + b * uv[1][0] + c * uv[2][0],
        a * uv[0][1] + b * uv[1][1] + c * uv[2][1],
    ]
}

fn lerp2(a: [f32; 2], b: [f32; 2], t: f32) -> [f32; 2] {
    [a[0] + (b[0] - a[0]) * t, a[1] + (b[1] - a[1]) * t]
}

/// Refuses coincident side-wall edges before constructing any output geometry (ADR-11278).
/// A simple boundary has at most one incoming and one outgoing edge at each welded position.
/// For edge extrusion the two edges must also belong to the same triangle fan, so a run cannot
/// jump between sheets that happen to share a position.
fn check_extrusion_boundary(
    what: &str,
    conn: &Connectivity,
    boundary: &[u32],
    follow_mesh_fans: bool,
) -> Result<(), GenError> {
    let mut incoming = vec![NO_EDGE; conn.welded_count];
    let mut outgoing = vec![NO_EDGE; conn.welded_count];
    for &h in boundary {
        let a = conn.origin(h) as usize;
        let b = conn.target(h) as usize;
        if outgoing[a] != NO_EDGE || incoming[b] != NO_EDGE {
            return Err(GenError::InvalidInput(format!(
                "{what}: pinched boundary cannot extrude with position-welded topology"
            )));
        }
        outgoing[a] = h;
        incoming[b] = h;
    }
    if follow_mesh_fans {
        for &h in boundary {
            let next_selected = outgoing[conn.target(h) as usize];
            if next_selected == NO_EDGE {
                continue;
            }
            let mut next = Connectivity::next(h);
            // Walk across the target vertex's incident triangles to its outgoing boundary.
            for _ in 0..conn.opposite.len() {
                let opposite = conn.opposite[next as usize];
                if opposite == NO_EDGE {
                    break;
                }
                next = Connectivity::next(opposite);
            }
            if next != next_selected {
                return Err(GenError::InvalidInput(format!(
                    "{what}: pinched boundary runs meet on different triangle fans"
                )));
            }
        }
    }
    Ok(())
}

// --- § 5.1 extrude faces ----------------------------------------------------------------------

/// Extrudes the face region `faces` by `offset` (spec 127 § 5.1).
///
/// Vertices on the region's boundary are duplicated and the duplicates move by `offset`; vertices
/// inside the region move in place; each boundary edge gets a side quad (two triangles) bridging
/// the old and new positions, with slot `material` (default: the source triangle's slot).
/// Disjoint regions are extruded independently. For a document whose vertices are shared, the
/// vertex count grows by the boundary loop length `L` and the triangle count by `2 L`.
///
/// # Errors
///
/// [`GenError::InvalidInput`] for a non-finite or zero offset, an empty or out-of-range selection
/// or a material slot above [`MAX_MATERIAL`], or a pinched region boundary (ADR-11278);
/// [`GenError::TooLarge`] above the document limits.
pub fn extrude_faces(
    mesh: &EditMesh,
    faces: &[u32],
    offset: [f32; 3],
    material: Option<u32>,
) -> Result<EditMesh, GenError> {
    let _span = tracing::trace_span!("regia_gen::edit::extrude_faces").entered();
    const WHAT: &str = "extrude_faces";
    check_offset(WHAT, offset)?;
    if let Some(m) = material {
        check_material(WHAT, m)?;
    }
    let conn = connectivity(mesh)?;
    let sel = face_mask(WHAT, mesh, faces)?;
    let mut boundary_w = vec![false; conn.welded_count];
    let mut boundary = Vec::new();
    for t in (0..mesh.triangles.len()).filter(|&t| sel[t]) {
        for k in 0..3 {
            let h = (3 * t + k) as u32;
            let o = conn.opposite[h as usize];
            if o == NO_EDGE || !sel[(o / 3) as usize] {
                boundary.push(h);
                boundary_w[conn.origin(h) as usize] = true;
                boundary_w[conn.target(h) as usize] = true;
            }
        }
    }
    check_extrusion_boundary(WHAT, &conn, &boundary, false)?;
    let mut used_unselected = vec![false; mesh.positions.len()];
    for (t, tri) in mesh.triangles.iter().enumerate() {
        if !sel[t] {
            for &i in tri {
                used_unselected[i as usize] = true;
            }
        }
    }
    check_vertices(mesh.positions.len().saturating_add(3 * boundary.len()))?;
    let mut out = mesh.clone();
    let mut moved = vec![u32::MAX; mesh.positions.len()];
    for t in (0..mesh.triangles.len()).filter(|&t| sel[t]) {
        for &i in &mesh.triangles[t] {
            if moved[i as usize] != u32::MAX {
                continue;
            }
            let p = add(mesh.positions[i as usize], offset);
            moved[i as usize] = if boundary_w[conn.welded[i as usize] as usize] || used_unselected[i as usize]
            {
                out.push_vertex(p, mesh.uv(i))
            } else {
                out.positions[i as usize] = p;
                i
            };
        }
        out.triangles[t] = mesh.triangles[t].map(|i| moved[i as usize]);
    }
    for &h in &boundary {
        let (a, b) = (vertex_index(mesh, h), vertex_index(mesh, Connectivity::next(h)));
        let (na, nb) = (moved[a as usize], moved[b as usize]);
        let slot = material.unwrap_or(mesh.materials[(h / 3) as usize]);
        push_quad(&mut out, [a, b, nb, na], slot);
    }
    finish(out)
}

// --- § 5.2 extrude edges ----------------------------------------------------------------------

/// Extrudes boundary edges by `offset` into quads (spec 127 § 5.2): each selected boundary edge is
/// swept into a quad, chained at shared boundary vertices (a lip or flange). New faces take slot
/// `material` (default: the edge's triangle's slot). The triangle count grows by twice the number
/// of distinct selected edges.
///
/// # Errors
///
/// [`GenError::InvalidInput`] for an interior edge (named in the message), a closed mesh
/// (`closed mesh`), an edge not in the mesh, a non-finite or zero offset, an empty or
/// out-of-range selection, a bad material slot, or pinched boundary runs (ADR-11278);
/// [`GenError::TooLarge`] above the limits.
pub fn extrude_edges(
    mesh: &EditMesh,
    edges: &[(u32, u32)],
    offset: [f32; 3],
    material: Option<u32>,
) -> Result<EditMesh, GenError> {
    let _span = tracing::trace_span!("regia_gen::edit::extrude_edges").entered();
    const WHAT: &str = "extrude_edges";
    check_offset(WHAT, offset)?;
    if let Some(m) = material {
        check_material(WHAT, m)?;
    }
    let conn = connectivity(mesh)?;
    let pairs = welded_edges(WHAT, mesh, &conn, edges)?;
    if conn.boundary_loops.is_empty() {
        return Err(GenError::InvalidInput(format!(
            "{WHAT}: closed mesh has no boundary edge"
        )));
    }
    let mut chosen: BTreeSet<u32> = BTreeSet::new();
    for (&(a, b), &(wa, wb)) in edges.iter().zip(&pairs) {
        let ab = conn.find_edge(wa, wb);
        let ba = conn.find_edge(wb, wa);
        let h = match (ab, ba) {
            (Some(_), Some(_)) => {
                return Err(GenError::InvalidInput(format!(
                    "{WHAT}: edge ({a}, {b}) is interior; only boundary edges extrude"
                )));
            }
            (Some(h), None) | (None, Some(h)) => h,
            (None, None) => {
                return Err(GenError::InvalidInput(format!(
                    "{WHAT}: edge ({a}, {b}) is not in the mesh"
                )));
            }
        };
        if conn.opposite[h as usize] != NO_EDGE {
            return Err(GenError::InvalidInput(format!(
                "{WHAT}: edge ({a}, {b}) is interior; only boundary edges extrude"
            )));
        }
        chosen.insert(h);
    }
    let boundary: Vec<u32> = chosen.iter().copied().collect();
    check_extrusion_boundary(WHAT, &conn, &boundary, true)?;
    check_vertices(mesh.positions.len().saturating_add(2 * chosen.len()))?;
    let mut out = mesh.clone();
    let mut dup: BTreeMap<u32, u32> = BTreeMap::new();
    for &h in &chosen {
        for v in [vertex_index(mesh, h), vertex_index(mesh, Connectivity::next(h))] {
            let w = conn.welded[v as usize];
            if let std::collections::btree_map::Entry::Vacant(e) = dup.entry(w) {
                let p = add(mesh.positions[v as usize], offset);
                e.insert(out.push_vertex(p, mesh.uv(v)));
            }
        }
    }
    for &h in &chosen {
        let (a, b) = (vertex_index(mesh, h), vertex_index(mesh, Connectivity::next(h)));
        let (na, nb) = (dup[&conn.welded[a as usize]], dup[&conn.welded[b as usize]]);
        let slot = material.unwrap_or(mesh.materials[(h / 3) as usize]);
        push_quad(&mut out, [b, a, na, nb], slot);
    }
    finish(out)
}

// --- § 5.3 bevel edges ------------------------------------------------------------------------

/// The plan of one bevel endpoint: per triangle around it, the new vertex its corner moves to,
/// per selected outgoing half-edge the arc, and an optional corner patch.
#[derive(Default)]
struct Corner {
    /// Triangle → the vertex replacing this corner (a chain of one).
    moved: BTreeMap<u32, u32>,
    /// A face whose corner is replaced by a chain (the end vertex's middle face, or a face that
    /// keeps the corner, `KEEP_CORNER`, with a slide point inserted beside it).
    chains: Vec<(u32, Vec<u32>)>,
    /// Ring of the corner patch (k ≥ 2, or an end vertex with several middle faces),
    /// counter-clockwise from outside, fan-triangulated from its first vertex.
    ring: Vec<u32>,
    /// Material of the patch's first face.
    ring_material: u32,
}

/// Bevels the selected edges (spec 127 § 5.3): each edge is replaced by a strip of `segments`
/// quads along a quarter circle of radius `width` (`segments = 1` is a plain chamfer). Strips and
/// corner patches take slot `material` (default: the adjacent face's slot).
///
/// At an end vertex (one selected edge), the planar groups of faces on the two sides of the edge
/// slide their corner `width` along the next sharp edge; when one face lies between them it takes
/// the arc in place of the vertex, and when several do they keep the vertex, take the slide points
/// on their outer edges, and a fan from the vertex closes the hole. Where the edge runs straight
/// on into an unbeveled one (two planar groups), the two faces beside it slide along their next
/// edge and the strip ends in such a fan. Where `k ≥ 2` selected edges meet, each sector of faces between two selected edges
/// moves its corner to one point (the in-plane miter point for a flat sector, a slide along the
/// sector's one sharp edge for a two-face sector) and a corner patch of `k × segments` vertices
/// closes the hole. On a document with shared vertices, beveling one cube edge adds `2 × segments`
/// vertices; beveling the four top edges of a cube adds `8 × segments − 4`.
///
/// # Errors
///
/// [`GenError::InvalidInput`] for a non-finite or non-positive width, an empty,
/// out-of-range, boundary, non-manifold or flat (coplanar faces) edge, or a vertex configuration
/// outside the two above (`unsupported corner`); [`GenError::TooLarge`] for `segments` outside
/// `1..=MAX_BEVEL_SEGMENTS` or above the document limits; [`GenError::BevelTooWide`] (ring 0, edge =
/// the selection index) when a slide reaches the far end of its edge or a rebuilt face flips.
pub fn bevel_edges(
    mesh: &EditMesh,
    edges: &[(u32, u32)],
    width: f32,
    segments: u32,
    material: Option<u32>,
) -> Result<EditMesh, GenError> {
    let _span = tracing::trace_span!("regia_gen::edit::bevel_edges").entered();
    const WHAT: &str = "bevel_edges";
    finite(&format!("{WHAT}: width"), &[width])?;
    if width <= 0.0 {
        return Err(GenError::InvalidInput(format!("{WHAT}: width must be > 0")));
    }
    if !(1..=MAX_BEVEL_SEGMENTS).contains(&segments) {
        return Err(GenError::TooLarge {
            what: "bevel segments",
            value: segments as usize,
            limit: MAX_BEVEL_SEGMENTS as usize,
        });
    }
    if let Some(m) = material {
        check_material(WHAT, m)?;
    }
    let conn = connectivity(mesh)?;
    let closed_in = is_closed(&conn);
    let pairs = welded_edges(WHAT, mesh, &conn, edges)?;
    // Unit face normals; zero for a sliver (zero-area) triangle, which joins any planar group.
    let normals: Vec<[f32; 3]> = (0..mesh.triangles.len())
        .map(|t| sliver_normal(mesh.corners(t)))
        .collect();
    let tri_normal = |h: u32| normals[(h / 3) as usize];
    let sharp_between = |a: u32, b: u32| {
        let (na, nb) = (tri_normal(a), tri_normal(b));
        na != [0.0; 3] && nb != [0.0; 3] && dot(na, nb) < COPLANAR_DOT
    };
    // Selected undirected edges → (canonical half-edge, selection index).
    let mut selected: BTreeMap<(u32, u32), (u32, usize)> = BTreeMap::new();
    for (index, (&(a, b), &(wa, wb))) in edges.iter().zip(&pairs).enumerate() {
        let key = (wa.min(wb), wa.max(wb));
        if selected.contains_key(&key) {
            continue;
        }
        let h = match conn.find_edge(wa, wb).or_else(|| conn.find_edge(wb, wa)) {
            Some(h) => h,
            None => {
                return Err(GenError::InvalidInput(format!(
                    "{WHAT}: edge ({a}, {b}) is not in the mesh"
                )));
            }
        };
        let o = conn.opposite[h as usize];
        if o == NO_EDGE {
            return Err(GenError::InvalidInput(format!(
                "{WHAT}: edge ({a}, {b}) is a boundary or non-manifold edge"
            )));
        }
        if tri_normal(h) == [0.0; 3] || tri_normal(o) == [0.0; 3] {
            return Err(GenError::InvalidInput(format!(
                "{WHAT}: edge ({a}, {b}) borders a zero-area triangle"
            )));
        }
        if !sharp_between(h, o) {
            return Err(GenError::InvalidInput(format!(
                "{WHAT}: edge ({a}, {b}) is flat (its faces are coplanar)"
            )));
        }
        selected.insert(key, (h.min(o), index));
    }
    let is_selected = |h: u32| {
        let (a, b) = (conn.origin(h), conn.target(h));
        selected.get(&(a.min(b), a.max(b))).map(|&(_, i)| i)
    };
    let s = segments as usize;
    let mut out = mesh.clone();
    // Arcs per outgoing selected half-edge at its origin: s + 1 vertices, from the side of the
    // half-edge's own triangle to the side of its opposite's triangle.
    let mut arcs: BTreeMap<u32, Vec<u32>> = BTreeMap::new();
    let mut corners: BTreeMap<u32, Corner> = BTreeMap::new();
    // Slides per undirected edge: summed length (both ends may slide along one edge).
    let mut slides: BTreeMap<(u32, u32), (f32, f32, usize)> = BTreeMap::new();
    let mut endpoints: BTreeSet<u32> = BTreeSet::new();
    for &(a, b) in selected.keys() {
        endpoints.insert(a);
        endpoints.insert(b);
    }
    // One representative vertex index per welded id.
    let mut rep = vec![u32::MAX; conn.welded_count];
    for (i, &w) in conn.welded.iter().enumerate().rev() {
        rep[w as usize] = i as u32;
    }
    for &v in &endpoints {
        let vp = mesh.positions[rep[v as usize] as usize];
        // The lowest selected outgoing half-edge at v starts the fan walk.
        let mut fan: Vec<u32> = Vec::new();
        let start = selected
            .values()
            .flat_map(|&(h, _)| [h, conn.opposite[h as usize]])
            .filter(|&h| conn.origin(h) == v)
            .min()
            .unwrap_or(NO_EDGE);
        let mut h = start;
        loop {
            fan.push(h);
            let next = conn.swing(h);
            if next == NO_EDGE {
                return Err(GenError::InvalidInput(format!(
                    "{WHAT}: vertex {} has an open fan (a boundary touches the bevel)",
                    rep[v as usize]
                )));
            }
            if next == start {
                break;
            }
            if fan.len() > mesh.triangles.len() {
                return Err(GenError::InvalidInput(format!(
                    "{WHAT}: vertex {} has a non-manifold fan",
                    rep[v as usize]
                )));
            }
            h = next;
        }
        let n = fan.len();
        let sel_at: Vec<Option<usize>> = fan.iter().map(|&h| is_selected(h)).collect();
        let k = sel_at.iter().filter(|x| x.is_some()).count();
        let edge_index = sel_at[0].unwrap_or(0);
        let starts: Vec<usize> = (0..n).filter(|&i| sel_at[i].is_some()).collect();
        let mut corner = Corner {
            ring_material: material.unwrap_or(mesh.materials[(fan[0] / 3) as usize]),
            ..Corner::default()
        };
        // Sector points, in fan order.
        let mut sector_points: Vec<(usize, usize, u32)> = Vec::new(); // (first, last, vertex)
        let unsupported = || {
            GenError::InvalidInput(format!(
                "{WHAT}: unsupported corner at vertex {} ({k} selected edges)",
                rep[v as usize]
            ))
        };
        for (si, &first) in starts.iter().enumerate() {
            let last = if si + 1 < starts.len() {
                starts[si + 1] - 1
            } else {
                starts[0] + n - 1
            };
            let idx: Vec<usize> = (first..=last).map(|i| i % n).collect();
            // Sharp inner edges: edge of fan[m] for m in idx[1..] where faces differ in plane.
            let sharp: Vec<usize> = (1..idx.len())
                .filter(|&j| sharp_between(fan[idx[j - 1]], fan[idx[j]]))
                .collect();
            let source = fan[idx[0]] / 3;
            let src_uv = mesh.triangles[source as usize].map(|i| mesh.uv(i));
            let src_p = mesh.corners(source as usize);
            let new_point =
                |out: &mut EditMesh, p: [f32; 3]| out.push_vertex(p, barycentric_uv(p, src_p, src_uv));
            let mut slide = |j: usize, out: &mut EditMesh| -> Result<u32, GenError> {
                let h = fan[idx[j]];
                let from = vertex_index(mesh, h);
                let to = vertex_index(mesh, Connectivity::next(h));
                let x = mesh.positions[to as usize];
                let d = sub(x, vp);
                let len = dot(d, d).sqrt();
                if width >= len {
                    return Err(GenError::BevelTooWide {
                        width,
                        ring: 0,
                        edge: edge_index,
                    });
                }
                let (a, b) = (conn.origin(h), conn.target(h));
                let entry = slides
                    .entry((a.min(b), a.max(b)))
                    .or_insert((0.0, len, edge_index));
                entry.0 += width;
                let t = width / len;
                // The sector's first triangle need not contain this edge. Interpolate its
                // own endpoints, retaining the half-edge's UV indices across welded seams.
                Ok(out.push_vertex(add(vp, scaled(d, t)), lerp2(mesh.uv(from), mesh.uv(to), t)))
            };
            if k == 1 {
                // One sector around the whole fan: the edge's two side groups slide, the faces
                // between them take the arc.
                let (j1, j2) = if sharp.len() >= 2 {
                    (sharp[0], sharp[sharp.len() - 1])
                } else {
                    // Two planar groups: the edge runs straight on into an unbeveled sharp edge.
                    // The two faces beside the edge slide along the first fan edge that leaves
                    // them (flat ones too) and every face between keeps the vertex, so the strip
                    // ends in a fan.
                    let face = |j: usize| conn.face_of[(fan[idx[j]] / 3) as usize];
                    let j1 = (1..n).find(|&j| face(j) != face(0)).unwrap_or(n);
                    let j2 = (1..n).rev().find(|&j| face(j - 1) != face(n - 1)).unwrap_or(0);
                    if j1 >= j2 {
                        return Err(unsupported());
                    }
                    (j1, j2)
                };
                let middle_faces: BTreeSet<u32> = (j1..j2)
                    .map(|j| conn.face_of[(fan[idx[j]] / 3) as usize])
                    .collect();
                let s1 = slide(j1, &mut out)?;
                let s2 = slide(j2, &mut out)?;
                for &j in &idx[..j1] {
                    corner.moved.insert(fan[j] / 3, s1);
                }
                for &j in &idx[j2..] {
                    corner.moved.insert(fan[j] / 3, s2);
                }
                let dir = mesh.positions[vertex_index(mesh, Connectivity::next(fan[first])) as usize];
                let arc = build_arc(&mut out, vp, dir, s1, s2, s);
                if middle_faces.len() == 1 {
                    // One middle face: the arc replaces the vertex in it.
                    let mut chain = arc.clone();
                    chain.reverse();
                    let face = middle_faces.iter().next().copied().unwrap_or(0);
                    corner.chains.push((face, chain));
                } else {
                    // Several middle faces keep the vertex; the slide points go onto their outer
                    // edges and a fan from the vertex closes the hole.
                    let fa = conn.face_of[(fan[idx[j1]] / 3) as usize];
                    let fb = conn.face_of[(fan[idx[j2 - 1]] / 3) as usize];
                    corner.chains.push((fa, vec![KEEP_CORNER, s1]));
                    corner.chains.push((fb, vec![s2, KEEP_CORNER]));
                    corner.ring.push(rep[v as usize]);
                    corner.ring.push(s2);
                    corner.ring.extend(arc[1..s].iter().rev());
                    corner.ring.push(s1);
                }
                arcs.insert(fan[first], arc);
                sector_points.push((first, last, s1));
                continue;
            }
            let point = match sharp.len() {
                0 => {
                    // Flat sector: the in-plane miter point of its two bounding edges.
                    let Some(nrm) = idx.iter().map(|&j| tri_normal(fan[j])).find(|n| *n != [0.0; 3]) else {
                        return Err(unsupported());
                    };
                    let b = mesh.positions[vertex_index(mesh, Connectivity::next(fan[idx[0]])) as usize];
                    let end = fan[(last + 1) % n];
                    let y = mesh.positions[vertex_index(mesh, Connectivity::next(end)) as usize];
                    let d1 = normalize(sub(b, vp));
                    let d2 = normalize(sub(y, vp));
                    let p1 = normalize(cross(nrm, d1));
                    let p2 = normalize(cross(d2, nrm));
                    let denom = 1.0 + dot(p1, p2);
                    if denom <= 1e-4 {
                        return Err(GenError::BevelTooWide {
                            width,
                            ring: 0,
                            edge: edge_index,
                        });
                    }
                    let m = add(vp, scaled(add(p1, p2), width / denom));
                    new_point(&mut out, m)
                }
                1 => slide(sharp[0], &mut out)?,
                _ => return Err(unsupported()),
            };
            for &j in &idx {
                corner.moved.insert(fan[j] / 3, point);
            }
            sector_points.push((first, last, point));
        }
        if k >= 2 {
            // Arcs per selected half-edge, then the ring.
            let count = sector_points.len();
            for si in 0..count {
                let (first, _, p_own) = sector_points[si];
                // The sector before this one ends at the face holding the opposite half-edge.
                let (_, _, p_other) = sector_points[(si + count - 1) % count];
                let dir = mesh.positions[vertex_index(mesh, Connectivity::next(fan[first])) as usize];
                let arc = build_arc(&mut out, vp, dir, p_own, p_other, s);
                arcs.insert(fan[first], arc);
            }
            for si in 0..count {
                let (_, _, p) = sector_points[si];
                corner.ring.push(p);
                let (next_first, _, _) = sector_points[(si + 1) % count];
                let arc = &arcs[&fan[next_first]];
                corner.ring.extend(arc[1..s].iter().rev());
            }
        }
        corners.insert(v, corner);
    }
    for &(sum, len, edge) in slides.values() {
        if sum >= len {
            return Err(GenError::BevelTooWide { width, ring: 0, edge });
        }
    }
    check_vertices(out.positions.len())?;
    // Rebuild every face with a moved corner.
    let mut face_chains: BTreeMap<u32, BTreeMap<u32, Vec<u32>>> = BTreeMap::new();
    for (&v, corner) in &corners {
        for (&t, &p) in &corner.moved {
            face_chains
                .entry(conn.face_of[t as usize])
                .or_default()
                .insert(v, vec![p]);
        }
        for (face, chain) in &corner.chains {
            face_chains.entry(*face).or_default().insert(v, chain.clone());
        }
    }
    let mut rebuilt: BTreeMap<u32, Vec<[u32; 3]>> = BTreeMap::new();
    for (&face, chains) in &face_chains {
        let lp = &conn.faces[face as usize];
        let mut poly: Vec<u32> = Vec::new();
        for &h in lp {
            match chains.get(&conn.origin(h)) {
                Some(chain) => poly.extend(chain.iter().map(|&c| match c {
                    KEEP_CORNER => vertex_index(mesh, h),
                    c => c,
                })),
                None => poly.push(vertex_index(mesh, h)),
            }
        }
        let nrm = lp
            .iter()
            .map(|&h| tri_normal(h))
            .find(|n| *n != [0.0; 3])
            .unwrap_or([0.0; 3]);
        let edge = face_edge_index(&selected, &conn, lp);
        let tris = fill_polygon(&out, &poly, nrm).ok_or(GenError::BevelTooWide { width, ring: 0, edge })?;
        rebuilt.insert(face, tris);
    }
    // Emit: untouched triangles in order, rebuilt faces at their first triangle.
    let mut result = EditMesh {
        positions: out.positions,
        uvs: out.uvs,
        ..EditMesh::default()
    };
    for (t, tri) in mesh.triangles.iter().enumerate() {
        let face = conn.face_of[t];
        match rebuilt.get(&face) {
            Some(tris) => {
                if first_triangle(&conn, face) == t as u32 {
                    for &nt in tris {
                        result.triangles.push(nt);
                        result.materials.push(mesh.materials[t]);
                    }
                }
            }
            None => {
                result.triangles.push(*tri);
                result.materials.push(mesh.materials[t]);
            }
        }
    }
    // Strips.
    for &(h, _) in selected.values() {
        let o = conn.opposite[h as usize];
        let (Some(arc_a), Some(arc_b)) = (arcs.get(&h), arcs.get(&o)) else {
            continue;
        };
        let slot = material.unwrap_or(mesh.materials[(h / 3) as usize]);
        for j in 0..s {
            let q = [arc_a[j], arc_a[j + 1], arc_b[s - j - 1], arc_b[s - j]];
            push_quad(&mut result, q, slot);
        }
    }
    // Corner patches.
    for corner in corners.values() {
        let ring = &corner.ring;
        for i in 1..ring.len().saturating_sub(1) {
            result.triangles.push([ring[0], ring[i], ring[i + 1]]);
            result.materials.push(corner.ring_material);
        }
    }
    let result = compact(result);
    // Safety net: a closed document stays closed or the bevel is refused (spec 127 § 5.3).
    if closed_in && !is_closed(&connectivity(&result)?) {
        return Err(GenError::InvalidInput(format!(
            "{WHAT}: unsupported corner (the result would not be closed)"
        )));
    }
    finish(result)
}

/// In a corner chain, the face's own vertex at that corner (it stays, with points inserted
/// beside it).
const KEEP_CORNER: u32 = u32::MAX;

/// Whether the connectivity is closed: every half-edge has an opposite, no edge is
/// non-manifold and no triangle is degenerate.
fn is_closed(c: &Connectivity) -> bool {
    c.degenerate_triangles == 0 && c.non_manifold_edges == 0 && c.opposite.iter().all(|&o| o != NO_EDGE)
}

/// The unit normal of triangle `p`, or zero when it is a sliver: twice its area is at most
/// `1e-6` of its longest edge squared (collinear corners, as an ear clipper may leave).
fn sliver_normal(p: [[f32; 3]; 3]) -> [f32; 3] {
    let n = cross(sub(p[1], p[0]), sub(p[2], p[0]));
    let longest = len2(sub(p[1], p[0]))
        .max(len2(sub(p[2], p[1])))
        .max(len2(sub(p[0], p[2])));
    if len2(n) <= 1e-12 * longest * longest {
        [0.0; 3]
    } else {
        normalize(n)
    }
}

fn first_triangle(conn: &Connectivity, face: u32) -> u32 {
    conn.faces[face as usize]
        .iter()
        .map(|&h| h / 3)
        .min()
        .unwrap_or(0)
}

/// The selection index to report for a face that fails to rebuild: the lowest selection index of
/// a selected edge on the face, else 0 (spec 127 § 5.3 keeps `ring` 0 for mesh edges).
fn face_edge_index(selected: &BTreeMap<(u32, u32), (u32, usize)>, conn: &Connectivity, lp: &[u32]) -> usize {
    lp.iter()
        .filter_map(|&h| {
            let (a, b) = (conn.origin(h), conn.target(h));
            selected.get(&(a.min(b), a.max(b))).map(|&(_, i)| i)
        })
        .min()
        .unwrap_or(0)
}

/// The quarter-circle arc of the strip along the edge from `v` toward `far`, from vertex `from` to
/// vertex `to` (spec 127 § 5.3): point `c + u (1 − sin θ) + w (1 − cos θ)` with `u = from − c`,
/// `w = to − c`, `θ = (π/2) j / s`, exact at both ends. The corner `c` is the point of the edge
/// halfway between the two ends' projections onto it (the vertex itself when both ends slid
/// perpendicular to the edge), so two strips meeting at one corner get different arcs. Returns
/// `s + 1` vertex indices.
fn build_arc(out: &mut EditMesh, v: [f32; 3], far: [f32; 3], from: u32, to: u32, s: usize) -> Vec<u32> {
    let pa = out.positions[from as usize];
    let pb = out.positions[to as usize];
    let (ua, ub) = (out.uv(from), out.uv(to));
    let d = normalize(sub(far, v));
    let along = (dot(sub(pa, v), d) + dot(sub(pb, v), d)) * 0.5;
    let c = add(v, scaled(d, along));
    let u = sub(pa, c);
    let w = sub(pb, c);
    let mut arc = Vec::with_capacity(s + 1);
    arc.push(from);
    for j in 1..s {
        let f = j as f32 / s as f32;
        let (sin, cos) = det::sin_cos(std::f32::consts::FRAC_PI_2 * f);
        let p = add(add(c, scaled(u, 1.0 - sin)), scaled(w, 1.0 - cos));
        arc.push(out.push_vertex(p, lerp2(ua, ub, f)));
    }
    arc.push(to);
    arc
}

/// Triangulates the planar polygon `poly` (vertex indices, counter-clockwise about `normal`) by
/// ear clipping in the plane. `None` when it is degenerate or turned around (a flipped face).
fn fill_polygon(mesh: &EditMesh, poly: &[u32], normal: [f32; 3]) -> Option<Vec<[u32; 3]>> {
    if poly.len() < 3 {
        return None;
    }
    // A face made only of slivers takes the polygon's own Newell normal (no turn-around check).
    let normal = if normal == [0.0; 3] {
        let mut n = [0.0f32; 3];
        for (k, &i) in poly.iter().enumerate() {
            let a = mesh.positions[i as usize];
            let b = mesh.positions[poly[(k + 1) % poly.len()] as usize];
            n[0] += (a[1] - b[1]) * (a[2] + b[2]);
            n[1] += (a[2] - b[2]) * (a[0] + b[0]);
            n[2] += (a[0] - b[0]) * (a[1] + b[1]);
        }
        let n = normalize(n);
        if n == [0.0; 3] {
            return None;
        }
        n
    } else {
        normal
    };
    let helper = if normal[0].abs() < 0.9 {
        [1.0, 0.0, 0.0]
    } else {
        [0.0, 1.0, 0.0]
    };
    let u = normalize(cross(helper, normal));
    let v = cross(normal, u);
    let flat: Vec<[f32; 2]> = poly
        .iter()
        .map(|&i| {
            let p = mesh.positions[i as usize];
            [dot(p, u), dot(p, v)]
        })
        .collect();
    if signed_area2(&flat) <= 0.0 {
        return None;
    }
    let tris = triangulate_modeling_face(&flat).ok()?;
    Some(tris.into_iter().map(|t| t.map(|k| poly[k as usize])).collect())
}

// --- § 5.4 loop cut ---------------------------------------------------------------------------

/// What a [`loop_cut`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct LoopCutReport {
    /// Ring edges that received new vertices.
    pub cut_edges: u32,
    /// The ring walk ended at a boundary or a triangle face instead of returning to the hint
    /// edge (not an error; the cut covers the traversed part).
    pub stopped: bool,
}

/// One crossed face of the ring: the loop half-edge it was entered by.
struct Crossing {
    face: u32,
    entry: u32,
}

/// Inserts `cuts` edge loops across the quad ring through `edge` (spec 127 § 5.4).
///
/// The ring walks from the hint edge to the opposite edge of each quad face ([`connectivity`]'s
/// quad pairs) in both directions until it returns to the hint edge or reaches a boundary or a
/// triangle face (which is split as a fan so the result stays watertight). With `cuts = 1` the loop sits at `t` along each ring edge, measured from the side of
/// the hint's first vertex (default 0.5, computed as the exact `f32` midpoint); with more cuts
/// they are evenly spaced and `t` must be `None`. New vertices interpolate position and UV
/// linearly. Split faces keep their slot (a loop cut makes no bridge face, so it takes no slot
/// parameter). A shared-vertex cube cut once around a ring goes from 8 to 12 vertices and 12 to
/// 20 triangles.
///
/// # Errors
///
/// [`GenError::InvalidInput`] for a hint edge not in the mesh or inside a quad, `t` outside the
/// open interval `(0, 1)` or non-finite, `Some(t)` with `cuts > 1`, `cuts = 0`, or a ring that
/// crosses itself; [`GenError::TooLarge`] for `cuts` above [`MAX_LOOP_CUTS`], a ring of more
/// than [`MAX_RING_FACES`] faces, or the document limits.
pub fn loop_cut(
    mesh: &EditMesh,
    edge: (u32, u32),
    t: Option<f32>,
    cuts: u32,
) -> Result<(EditMesh, LoopCutReport), GenError> {
    let _span = tracing::trace_span!("regia_gen::edit::loop_cut").entered();
    const WHAT: &str = "loop_cut";
    if cuts == 0 {
        return Err(GenError::InvalidInput(format!("{WHAT}: cuts must be at least 1")));
    }
    if cuts > MAX_LOOP_CUTS {
        return Err(GenError::TooLarge {
            what: "loop cuts",
            value: cuts as usize,
            limit: MAX_LOOP_CUTS as usize,
        });
    }
    if let Some(t) = t {
        if cuts > 1 {
            return Err(GenError::InvalidInput(format!(
                "{WHAT}: t is only allowed with cuts = 1"
            )));
        }
        if !t.is_finite() || t <= 0.0 || t >= 1.0 {
            return Err(GenError::InvalidInput(format!("{WHAT}: t must be in (0, 1)")));
        }
    }
    let params: Vec<f32> = if cuts == 1 {
        vec![t.unwrap_or(0.5)]
    } else {
        (1..=cuts).map(|i| i as f32 / (cuts + 1) as f32).collect()
    };
    let conn = connectivity(mesh)?;
    let pairs = welded_edges(WHAT, mesh, &conn, &[edge])?;
    let (wa, wb) = pairs[0];
    let h0 = match conn.find_edge(wa, wb).or_else(|| conn.find_edge(wb, wa)) {
        Some(h) => h,
        None => {
            return Err(GenError::InvalidInput(format!(
                "{WHAT}: edge ({}, {}) is not in the mesh",
                edge.0, edge.1
            )));
        }
    };
    let o0 = conn.opposite[h0 as usize];
    if o0 != NO_EDGE && conn.face_of[(h0 / 3) as usize] == conn.face_of[(o0 / 3) as usize] {
        return Err(GenError::InvalidInput(format!(
            "{WHAT}: edge ({}, {}) is inside a face",
            edge.0, edge.1
        )));
    }
    let key = |h: u32| {
        let (a, b) = (conn.origin(h), conn.target(h));
        (a.min(b), a.max(b))
    };
    let start_key = key(h0);
    let mut visited: BTreeSet<u32> = BTreeSet::new();
    let mut crossings: Vec<Crossing> = Vec::new();
    let mut terminals: Vec<Crossing> = Vec::new();
    // Ring edges: undirected key → the welded vertex the ring parameter is measured from.
    let mut ring_start: BTreeMap<(u32, u32), u32> = BTreeMap::new();
    ring_start.insert(start_key, wa);
    let mut stopped = false;
    let mut closed = false;
    // `along`: whether the ring parameter runs along the entry half-edge. It is the same for every
    // entry of one walk (opposite sides of a quad run antiparallel, and so does the hop).
    let mut walk = |start: u32, along: bool, stopped: &mut bool, closed: &mut bool| -> Result<(), GenError> {
        let mut cur = start;
        loop {
            let face = conn.face_of[(cur / 3) as usize];
            if !visited.insert(face) {
                return Err(GenError::InvalidInput(format!("{WHAT}: the ring crosses itself")));
            }
            if !conn.is_quad(face) {
                terminals.push(Crossing { face, entry: cur });
                *stopped = true;
                return Ok(());
            }
            if visited.len() > MAX_RING_FACES {
                return Err(GenError::TooLarge {
                    what: "loop cut ring faces",
                    value: visited.len(),
                    limit: MAX_RING_FACES,
                });
            }
            let lp = &conn.faces[face as usize];
            let pos = lp.iter().position(|&h| h == cur).unwrap_or(0);
            let exit = lp[(pos + 2) % 4];
            crossings.push(Crossing { face, entry: cur });
            if key(exit) == start_key {
                *closed = true;
                return Ok(());
            }
            // The exit runs against the ring when the entry runs along it.
            let from = if along {
                conn.target(exit)
            } else {
                conn.origin(exit)
            };
            ring_start.entry(key(exit)).or_insert(from);
            let o = conn.opposite[exit as usize];
            if o == NO_EDGE {
                *stopped = true;
                return Ok(());
            }
            cur = o;
        }
    };
    let along0 = conn.origin(h0) == wa;
    walk(h0, along0, &mut stopped, &mut closed)?;
    if !closed {
        if o0 == NO_EDGE {
            stopped = true;
        } else {
            walk(o0, !along0, &mut stopped, &mut closed)?;
        }
    }
    check_vertices(
        mesh.positions
            .len()
            .saturating_add(2 * params.len() * ring_start.len()),
    )?;
    let mut out = mesh.clone();
    // New vertices per ring edge and (start index, end index) pair, in ring order.
    let mut cut_vertices: BTreeMap<(u32, u32), Vec<u32>> = BTreeMap::new();
    // The new vertices on half-edge `h`, ordered from its origin to its target.
    let mut points_on = |out: &mut EditMesh, h: u32| -> Vec<u32> {
        let (a, b) = (vertex_index(mesh, h), vertex_index(mesh, Connectivity::next(h)));
        let forward = ring_start.get(&key(h)).is_none_or(|&s| s == conn.origin(h));
        let (si, ei) = if forward { (a, b) } else { (b, a) };
        let mut ids = cut_vertices
            .entry((si, ei))
            .or_insert_with(|| {
                let (ps, pe) = (mesh.positions[si as usize], mesh.positions[ei as usize]);
                let (us, ue) = (mesh.uv(si), mesh.uv(ei));
                params
                    .iter()
                    .map(|&t| {
                        let p: [f32; 3] = if t == 0.5 {
                            std::array::from_fn(|k| (ps[k] + pe[k]) * 0.5)
                        } else {
                            std::array::from_fn(|k| ps[k] + (pe[k] - ps[k]) * t)
                        };
                        out.push_vertex(p, lerp2(us, ue, t))
                    })
                    .collect()
            })
            .clone();
        if !forward {
            ids.reverse();
        }
        ids
    };
    let mut rebuilt: BTreeMap<u32, Vec<[u32; 3]>> = BTreeMap::new();
    for c in &crossings {
        let lp = &conn.faces[c.face as usize];
        let pos = lp.iter().position(|&h| h == c.entry).unwrap_or(0);
        let e = [0, 1, 2, 3].map(|k| lp[(pos + k) % 4]);
        let p = e.map(|h| vertex_index(mesh, h));
        let mut a_side = vec![p[0]];
        a_side.extend(points_on(&mut out, e[0]));
        a_side.push(p[1]);
        let mut d_side = vec![p[3]];
        d_side.extend(points_on(&mut out, e[2]).into_iter().rev());
        d_side.push(p[2]);
        let mut tris = Vec::with_capacity(2 * (a_side.len() - 1));
        for m in 0..a_side.len() - 1 {
            tris.extend(quad_tris(
                &out.positions,
                [a_side[m], a_side[m + 1], d_side[m + 1], d_side[m]],
            ));
        }
        rebuilt.insert(c.face, tris);
    }
    for c in &terminals {
        let apex = vertex_index(mesh, Connectivity::prev(c.entry));
        let mut side = vec![vertex_index(mesh, c.entry)];
        side.extend(points_on(&mut out, c.entry));
        side.push(vertex_index(mesh, Connectivity::next(c.entry)));
        let tris: Vec<[u32; 3]> = side.windows(2).map(|w| [w[0], w[1], apex]).collect();
        rebuilt.insert(c.face, tris);
    }
    let mut result = EditMesh {
        positions: out.positions,
        uvs: out.uvs,
        ..EditMesh::default()
    };
    for (t, tri) in mesh.triangles.iter().enumerate() {
        let face = conn.face_of[t];
        match rebuilt.get(&face) {
            Some(tris) => {
                if first_triangle(&conn, face) == t as u32 {
                    for &nt in tris {
                        result.triangles.push(nt);
                        result.materials.push(mesh.materials[t]);
                    }
                }
            }
            None => {
                result.triangles.push(*tri);
                result.materials.push(mesh.materials[t]);
            }
        }
    }
    let report = LoopCutReport {
        cut_edges: ring_start.len() as u32,
        stopped: stopped && !closed,
    };
    Ok((finish(result)?, report))
}

// --- § 5.5 delete -----------------------------------------------------------------------------

/// What [`delete`] removes.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeleteSelection {
    /// These triangles; vertices no remaining triangle uses are dropped.
    Faces(Vec<u32>),
    /// These vertices (and every vertex at the same position) with their incident triangles.
    Vertices(Vec<u32>),
}

/// Deletes faces or vertices (spec 127 § 5.5). No dissolve, no collapse: remaining triangles keep
/// their slots and every unreferenced vertex is dropped (indices renumbered in order).
///
/// # Errors
///
/// [`GenError::InvalidInput`] for an empty or out-of-range selection, or a deletion that would
/// empty the document (`empty document`).
pub fn delete(mesh: &EditMesh, what: &DeleteSelection) -> Result<EditMesh, GenError> {
    let _span = tracing::trace_span!("regia_gen::edit::delete").entered();
    const WHAT: &str = "delete";
    mesh.validate()?;
    let drop: Vec<bool> = match what {
        DeleteSelection::Faces(faces) => face_mask(WHAT, mesh, faces)?,
        DeleteSelection::Vertices(vertices) => {
            if vertices.is_empty() {
                return Err(GenError::InvalidInput(format!("{WHAT}: empty vertex selection")));
            }
            let mut keys: BTreeSet<[u32; 3]> = BTreeSet::new();
            for &v in vertices {
                let Some(p) = mesh.positions.get(v as usize) else {
                    return Err(GenError::InvalidInput(format!(
                        "{WHAT}: vertex {v} is out of range"
                    )));
                };
                keys.insert(weld_key(*p));
            }
            mesh.triangles
                .iter()
                .map(|t| {
                    t.iter()
                        .any(|&i| keys.contains(&weld_key(mesh.positions[i as usize])))
                })
                .collect()
        }
    };
    let mut out = EditMesh {
        positions: mesh.positions.clone(),
        uvs: mesh.uvs.clone(),
        ..EditMesh::default()
    };
    for (t, tri) in mesh.triangles.iter().enumerate() {
        if !drop[t] {
            out.triangles.push(*tri);
            out.materials.push(mesh.materials[t]);
        }
    }
    if out.triangles.is_empty() {
        return Err(GenError::InvalidInput(format!("{WHAT}: empty document")));
    }
    finish(compact(out))
}

// --- § 5.6 transform selection ----------------------------------------------------------------

/// Applies the row-major 4×4 matrix `m` to the selected vertices (spec 127 § 5.6) and to every
/// vertex at the same position, so a UV seam never tears. A projective bottom row divides by `w`.
/// Every other position is bit-identical afterwards.
///
/// # Errors
///
/// [`GenError::InvalidInput`] for a non-finite matrix, an empty or out-of-range selection, a zero
/// `w`, or a non-finite result.
pub fn transform_selection(mesh: &EditMesh, vertices: &[u32], m: [f32; 16]) -> Result<EditMesh, GenError> {
    let _span = tracing::trace_span!("regia_gen::edit::transform_selection").entered();
    const WHAT: &str = "transform_selection";
    mesh.validate()?;
    finite(&format!("{WHAT}: matrix"), &m)?;
    if vertices.is_empty() {
        return Err(GenError::InvalidInput(format!("{WHAT}: empty vertex selection")));
    }
    let mut keys: BTreeSet<[u32; 3]> = BTreeSet::new();
    for &v in vertices {
        let Some(p) = mesh.positions.get(v as usize) else {
            return Err(GenError::InvalidInput(format!(
                "{WHAT}: vertex {v} is out of range"
            )));
        };
        keys.insert(weld_key(*p));
    }
    let projective = m[12] != 0.0 || m[13] != 0.0 || m[14] != 0.0 || m[15] != 1.0;
    let mut out = mesh.clone();
    for p in &mut out.positions {
        if !keys.contains(&weld_key(*p)) {
            continue;
        }
        let [x, y, z] = *p;
        let mut r = [
            m[0] * x + m[1] * y + m[2] * z + m[3],
            m[4] * x + m[5] * y + m[6] * z + m[7],
            m[8] * x + m[9] * y + m[10] * z + m[11],
        ];
        if projective {
            let w = m[12] * x + m[13] * y + m[14] * z + m[15];
            if w == 0.0 {
                return Err(GenError::InvalidInput(format!("{WHAT}: w is zero")));
            }
            r = r.map(|c| c / w);
        }
        *p = r;
    }
    finish(out).map_err(|e| match e {
        GenError::InvalidInput(_) => GenError::InvalidInput(format!("{WHAT}: the result is not finite")),
        other => other,
    })
}

// --- § 5.7 / § 5.8 plane cut and convex intersection -----------------------------------------

fn from_clip(
    mesh: &EditMesh,
    out: CpuMesh,
    sources: &[u32],
    cap_material: u32,
    what: &str,
) -> Result<EditMesh, GenError> {
    let triangles: Vec<[u32; 3]> = out.indices.as_chunks::<3>().0.to_vec();
    if triangles.is_empty() {
        return Err(GenError::InvalidInput(format!("{what}: empty document")));
    }
    let materials = sources
        .iter()
        .map(|&s| match s {
            CAP_SOURCE => cap_material,
            s => mesh.materials[s as usize],
        })
        .collect();
    finish(EditMesh {
        uvs: if mesh.has_uvs() { out.uvs } else { Vec::new() },
        positions: out.positions,
        triangles,
        materials,
    })
}

/// Keeps the part of the document behind `plane` and caps the cut (spec 127 § 5.7): exactly
/// [`crate::clip`] with a cap, re-indexed, the cap triangles in slot `cap_material` and every
/// other triangle in its source triangle's slot. A document without UVs stays without.
///
/// # Errors
///
/// [`crate::clip`]'s: [`GenError::InvalidInput`] for a zero or non-finite plane,
/// [`GenError::CapNotClosed`] when the cut does not close (the document is open along the plane);
/// also [`GenError::InvalidInput`] for a bad slot or a cut that keeps nothing (`empty document`).
pub fn plane_cut(mesh: &EditMesh, plane: Plane, cap_material: u32) -> Result<EditMesh, GenError> {
    let _span = tracing::trace_span!("regia_gen::edit::plane_cut").entered();
    check_material("plane_cut", cap_material)?;
    mesh.validate()?;
    let (out, sources) = clip_tagged(&mesh.to_cpu_mesh(), plane, true)?;
    from_clip(mesh, out, &sources, cap_material, "plane_cut")
}

/// Intersects the document with the convex solid `⋂ normal·p ≤ offset` (spec 127 § 5.8): exactly
/// [`crate::intersect_convex`], re-indexed, every cap face in slot `material`.
///
/// # Errors
///
/// As [`plane_cut`].
pub fn convex_intersect(mesh: &EditMesh, planes: &[Plane], material: u32) -> Result<EditMesh, GenError> {
    let _span = tracing::trace_span!("regia_gen::edit::convex_intersect").entered();
    check_material("convex_intersect", material)?;
    mesh.validate()?;
    let (out, sources) = intersect_convex_tagged(&mesh.to_cpu_mesh(), planes)?;
    from_clip(mesh, out, &sources, material, "convex_intersect")
}

// --- § 7 UV projection ------------------------------------------------------------------------

/// The projection of [`uv_project`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UvProjection {
    /// Along one axis ([`crate::uv_planar`]).
    Planar(Axis),
    /// Per triangle along its dominant normal axis, ties X < Y < Z ([`crate::uv_box`]).
    Box,
}

/// Projects UV0 (spec 127 § 7). With `faces = None` it is exactly [`crate::uv_planar`] or
/// [`crate::uv_box`] over the whole document (box projection may split vertices). With a face
/// selection only the selected triangles' corners are rewritten: a vertex also used by an
/// unselected triangle, or by a selected one projected along another axis, is split (position
/// copied) so the neighbor keeps its UV. A document without UVs gets zero UVs first.
///
/// # Errors
///
/// [`GenError::InvalidInput`] for a scale that is not finite and `> 0`, a non-finite offset, or an
/// empty or out-of-range selection; [`GenError::TooLarge`] above the limits.
pub fn uv_project(
    mesh: &EditMesh,
    faces: Option<&[u32]>,
    mode: UvProjection,
    scale: f32,
    offset: [f32; 2],
) -> Result<EditMesh, GenError> {
    let _span = tracing::trace_span!("regia_gen::edit::uv_project").entered();
    const WHAT: &str = "uv_project";
    finite(
        &format!("{WHAT}: scale and offset"),
        &[scale, offset[0], offset[1]],
    )?;
    if scale <= 0.0 {
        return Err(GenError::InvalidInput(format!("{WHAT}: scale must be > 0")));
    }
    mesh.validate()?;
    let Some(faces) = faces else {
        let cpu = mesh.to_cpu_mesh();
        let projected = match mode {
            UvProjection::Planar(axis) => uv_planar(&cpu, axis, scale, offset)?,
            UvProjection::Box => uv_box(&cpu, scale, offset)?,
        };
        return finish(EditMesh {
            positions: projected.positions,
            uvs: projected.uvs,
            triangles: projected.indices.as_chunks::<3>().0.to_vec(),
            materials: mesh.materials.clone(),
        });
    };
    let sel = face_mask(WHAT, mesh, faces)?;
    let mut out = mesh.clone();
    if out.uvs.is_empty() {
        out.uvs = vec![[0.0; 2]; out.positions.len()];
    }
    let mut used_unselected = vec![false; mesh.positions.len()];
    for (t, tri) in mesh.triangles.iter().enumerate() {
        if !sel[t] {
            for &i in tri {
                used_unselected[i as usize] = true;
            }
        }
    }
    let mut claimed = vec![false; mesh.positions.len()];
    let mut ids: BTreeMap<(u32, u8), u32> = BTreeMap::new();
    for t in (0..mesh.triangles.len()).filter(|&t| sel[t]) {
        let axis = match mode {
            UvProjection::Planar(axis) => axis,
            UvProjection::Box => box_axis(mesh.corners(t)),
        };
        let mut tri = mesh.triangles[t];
        for i in &mut tri {
            let pos = mesh.positions[*i as usize];
            let uv = uv_map(axis.project(pos), scale, offset);
            let id = *ids.entry((*i, axis as u8)).or_insert_with(|| {
                if !used_unselected[*i as usize] && !claimed[*i as usize] {
                    claimed[*i as usize] = true;
                    out.uvs[*i as usize] = uv;
                    *i
                } else {
                    out.push_vertex(pos, uv)
                }
            });
            *i = id;
        }
        out.triangles[t] = tri;
    }
    finish(out)
}

/// Deterministic remeshing, fairing, hole filling, curvature, geodesics and decimation.
pub mod processing;
