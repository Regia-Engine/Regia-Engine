// SPDX-License-Identifier: MPL-2.0
//! Mesh-surface and skinned-mesh init shapes (`.vfx.ron` v7, [`crate::format::ShapeDef::MeshSurface`]
//! and [`crate::format::ShapeDef::SkinnedMesh`]).
//!
//! A [`VfxMesh`] is built once when the host registers a mesh asset
//! ([`crate::scene::VfxLibrary::add_mesh`]): its triangles, their bind-pose areas in an alias
//! table (Vose, "A Linear Algorithm for Generating Random Numbers with a Given Distribution",
//! IEEE TSE 17(9), 1991) and, for a skinned mesh, the four strongest joint influences per vertex.
//! A spawn then costs O(1): one alias draw picks a triangle with probability proportional to its
//! area, and the square-root barycentric map (Osada, Funkhouser, Chazelle and Dobkin, "Shape
//! Distributions", ACM TOG 21(4), 2002, § 4.2) picks a uniform point on it. A skinned sample
//! blends the triangle's three corners with the current joint palette (linear blend skinning)
//! before the barycentric mix, so the point lies on the deformed triangle.

use regia_core::math::{Mat4, Rng, Vec3};

/// Why a mesh cannot be a spawn shape. The agent protocol reports these as `missing_mesh` and
/// `bad_mesh`.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum VfxMeshError {
    /// No mesh was registered under the shape's name.
    #[error("mesh '{0}' is not registered with the vfx library")]
    Missing(String),
    /// The mesh has no triangles.
    #[error("mesh has no triangles")]
    Empty,
    /// Every triangle has zero area (or the positions are not finite).
    #[error("mesh has zero surface area")]
    ZeroArea,
    /// An index points past the vertex list, or the index count is not a multiple of 3.
    #[error(
        "mesh index {index} is out of range for {vertices} vertices (or the index count is not a multiple of 3)"
    )]
    BadIndex {
        /// The offending index (0 for a bad count).
        index: u32,
        /// Vertex count.
        vertices: usize,
    },
    /// A skinned shape names a mesh without joint influences.
    #[error("mesh has no skin")]
    NoSkin,
    /// The per-vertex normals ([`VfxMesh::with_normals`]) do not match the vertex count.
    #[error("mesh has {normals} normals for {vertices} vertices")]
    BadNormals {
        /// Normals given.
        normals: usize,
        /// Vertex count.
        vertices: usize,
    },
    /// Per-vertex UVs, colours or tangents ([`VfxMesh::with_uvs`], [`VfxMesh::with_colors`],
    /// [`VfxMesh::with_tangents`]) do not match the vertex count, or hold a non-finite value.
    #[error("mesh has {count} {attribute} for {vertices} vertices (or a non-finite value)")]
    BadAttribute {
        /// `"uvs"`, `"colors"` or `"tangents"`.
        attribute: &'static str,
        /// Values given.
        count: usize,
        /// Vertex count.
        vertices: usize,
    },
}

impl VfxMeshError {
    /// The agent-protocol error code: `missing_mesh` for [`Self::Missing`], `bad_mesh` otherwise.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::Missing(_) => "missing_mesh",
            _ => "bad_mesh",
        }
    }
}

/// Vose's alias table: O(n) to build, O(1) per draw.
#[derive(Debug, Clone, PartialEq)]
pub struct AliasTable {
    /// Chance to keep column `i` (else take `alias[i]`).
    prob: Vec<f32>,
    alias: Vec<u32>,
}

impl AliasTable {
    /// Builds the table for `weights` (non-negative). `None` when there is no weight or a weight
    /// is not finite.
    #[must_use]
    pub fn new(weights: &[f64]) -> Option<Self> {
        let n = weights.len();
        let total: f64 = weights.iter().sum();
        if n == 0 || !total.is_finite() || total <= 0.0 || weights.iter().any(|w| !w.is_finite() || *w < 0.0)
        {
            return None;
        }
        let mut scaled: Vec<f64> = weights.iter().map(|w| w * n as f64 / total).collect();
        let mut prob = vec![1.0f32; n];
        let mut alias: Vec<u32> = (0..n as u32).collect();
        let mut small: Vec<usize> = Vec::new();
        let mut large: Vec<usize> = Vec::new();
        for (i, &p) in scaled.iter().enumerate() {
            if p < 1.0 { small.push(i) } else { large.push(i) }
        }
        while let (Some(&s), Some(&l)) = (small.last(), large.last()) {
            small.pop();
            prob[s] = scaled[s] as f32;
            alias[s] = l as u32;
            scaled[l] = (scaled[l] + scaled[s]) - 1.0;
            if scaled[l] < 1.0 {
                large.pop();
                small.push(l);
            }
        }
        // What is left is 1 up to rounding (Vose § III): keep those columns whole.
        for i in large.into_iter().chain(small) {
            prob[i] = 1.0;
        }
        Some(Self { prob, alias })
    }

    /// Columns (the number of weights).
    #[must_use]
    pub fn len(&self) -> usize {
        self.prob.len()
    }

    /// Whether the table is empty (never, for a built table).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.prob.is_empty()
    }

    /// One draw: a column, then a coin.
    pub fn sample(&self, rng: &mut Rng) -> usize {
        let n = self.prob.len();
        let column = (rng.next_u32() as usize % n.max(1)).min(n.saturating_sub(1));
        if rng.f32() < self.prob[column] {
            column
        } else {
            self.alias[column] as usize
        }
    }
}

/// The crease angle of computed vertex normals ([`MeshNormals::Smooth`]), degrees: faces that
/// meet at a vertex at more than this angle keep separate normals there (a hard edge), smaller
/// angles blend (a curved surface). 60° smooths a sphere of 8 or more segments around and keeps
/// a cube's, a tetrahedron's and an octahedron's edges hard (90°, 109.5°, 70.5° between faces).
pub const SMOOTH_CREASE_DEG: f32 = 60.0;

/// The normals a lit mesh particle shades a registered mesh with (ADR-7285).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MeshNormals {
    /// The mesh's own per-vertex normals (a mesh asset with normals, [`VfxMesh::with_normals`]).
    Source,
    /// Area-weighted vertex normals computed from the triangles, kept apart across creases
    /// sharper than [`SMOOTH_CREASE_DEG`] (a mesh registered with positions only).
    #[default]
    Smooth,
    /// One normal per triangle: flat shading ([`VfxMesh::faceted`]).
    Faceted,
}

impl MeshNormals {
    /// The agent-protocol name: `source`, `smooth` or `faceted`.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Source => "source",
            Self::Smooth => "smooth",
            Self::Faceted => "faceted",
        }
    }
}

/// The four strongest joint influences of one vertex.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Influence {
    joints: [u32; 4],
    weights: [f32; 4],
}

/// A registered spawn mesh: triangles, an area alias table and (optionally) a skin.
#[derive(Debug, Clone, PartialEq)]
pub struct VfxMesh {
    positions: Vec<Vec3>,
    triangles: Vec<[u32; 3]>,
    table: AliasTable,
    area: f32,
    skin: Option<Vec<Influence>>,
    /// Per-vertex unit normals from the source (`Vec3::ZERO` where a normal was unusable).
    normals: Option<Vec<Vec3>>,
    /// Registered as faceted ([`VfxMesh::faceted`]).
    faceted: bool,
    /// Per-vertex texture coordinates ([`VfxMesh::with_uvs`]).
    uvs: Option<Vec<[f32; 2]>>,
    /// Per-vertex linear RGBA colours ([`VfxMesh::with_colors`]).
    colors: Option<Vec<[f32; 4]>>,
    /// Per-vertex tangents, `w` the bitangent sign ([`VfxMesh::with_tangents`]).
    tangents: Option<Vec<[f32; 4]>>,
}

/// One surface sample: a point and the surface normal there (object space, or the skinned pose).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SurfaceSample {
    /// The point.
    pub position: Vec3,
    /// Unit face normal (`Vec3::Z` for a triangle that skinned flat).
    pub normal: Vec3,
    /// Index of the triangle it lies on.
    pub triangle: u32,
}

impl VfxMesh {
    /// A rigid mesh from positions and a triangle list.
    pub fn from_triangles(positions: &[[f32; 3]], indices: &[u32]) -> Result<Self, VfxMeshError> {
        if indices.is_empty() {
            return Err(VfxMeshError::Empty);
        }
        if !indices.len().is_multiple_of(3) {
            return Err(VfxMeshError::BadIndex {
                index: 0,
                vertices: positions.len(),
            });
        }
        if let Some(&index) = indices.iter().find(|&&i| i as usize >= positions.len()) {
            return Err(VfxMeshError::BadIndex {
                index,
                vertices: positions.len(),
            });
        }
        let positions: Vec<Vec3> = positions.iter().map(|p| Vec3::from_array(*p)).collect();
        let (triangles, areas): (Vec<[u32; 3]>, Vec<f64>) = indices
            .as_chunks::<3>()
            .0
            .iter()
            .map(|t| {
                let [a, b, c] = t.map(|i| positions[i as usize]);
                let area = 0.5 * f64::from((b - a).cross(c - a).length());
                (*t, if area.is_finite() { area } else { 0.0 })
            })
            .unzip();
        let table = AliasTable::new(&areas).ok_or(VfxMeshError::ZeroArea)?;
        let area = areas.iter().sum::<f64>() as f32;
        Ok(Self {
            positions,
            triangles,
            table,
            area,
            skin: None,
            normals: None,
            faceted: false,
            uvs: None,
            colors: None,
            tangents: None,
        })
    }

    /// A mesh from a loaded mesh asset, with its skin when it has one, and its per-vertex normals
    /// when it has a usable one for every vertex (otherwise lit particles use computed normals,
    /// [`MeshNormals::Smooth`]). UVs, colours and tangents are carried when the asset has one per
    /// vertex (`.vfx.ron` v10 textured mesh particles).
    pub fn from_cpu_mesh(mesh: &regia_asset::CpuMesh) -> Result<Self, VfxMeshError> {
        let mut out = Self::from_triangles(&mesh.positions, &mesh.indices)?;
        let n = mesh.positions.len();
        if mesh.uvs.len() == n {
            out = out.with_uvs(&mesh.uvs)?;
        }
        if mesh.colors.len() == n {
            out = out.with_colors(&mesh.colors)?;
        }
        if mesh.tangents.len() == n {
            out = out.with_tangents(&mesh.tangents)?;
        }
        if mesh.normals.len() == mesh.positions.len()
            && mesh
                .normals
                .iter()
                .any(|n| Vec3::from_array(*n).length_squared() > 1e-12)
        {
            out = out.with_normals(&mesh.normals)?;
        }
        if let Some(skin) = &mesh.skin {
            let influences = (0..mesh.positions.len())
                .map(|v| {
                    // A vertex with no weight follows the root joint.
                    let (joints, weights) = skin.top4(v).unwrap_or(([0; 4], [1.0, 0.0, 0.0, 0.0]));
                    Influence { joints, weights }
                })
                .collect();
            out.skin = Some(influences);
        }
        Ok(out)
    }

    /// Adds joint influences (`joints[v]`, `weights[v]` per vertex; weights are normalised) to a
    /// mesh built by [`Self::from_triangles`].
    pub fn with_skin(mut self, joints: &[[u32; 4]], weights: &[[f32; 4]]) -> Result<Self, VfxMeshError> {
        if joints.len() != self.positions.len() || weights.len() != self.positions.len() {
            return Err(VfxMeshError::NoSkin);
        }
        let influences = joints
            .iter()
            .zip(weights)
            .map(|(&joints, &w)| {
                let sum: f32 = w.iter().map(|x| x.max(0.0)).sum();
                let weights = if sum > 0.0 && sum.is_finite() {
                    w.map(|x| x.max(0.0) / sum)
                } else {
                    [1.0, 0.0, 0.0, 0.0]
                };
                Influence { joints, weights }
            })
            .collect();
        self.skin = Some(influences);
        Ok(self)
    }

    /// Gives the mesh per-vertex texture coordinates (`uvs[v]` for vertex `v`, `v` down from the
    /// image top), read by a textured mesh particle (`.vfx.ron` v10 `render.texture`). Refused
    /// when the count is not the vertex count or a value is not finite.
    pub fn with_uvs(mut self, uvs: &[[f32; 2]]) -> Result<Self, VfxMeshError> {
        self.check_attribute("uvs", uvs.len(), uvs.iter().flatten())?;
        self.uvs = Some(uvs.to_vec());
        Ok(self)
    }

    /// Gives the mesh per-vertex linear RGBA colours, multiplied into the particle colour by a mesh
    /// particle. Refused like [`Self::with_uvs`].
    pub fn with_colors(mut self, colors: &[[f32; 4]]) -> Result<Self, VfxMeshError> {
        self.check_attribute("colors", colors.len(), colors.iter().flatten())?;
        self.colors = Some(colors.to_vec());
        Ok(self)
    }

    /// Gives the mesh per-vertex tangents (`xyz` the tangent along `+u`, `w` the bitangent sign),
    /// used by a lit mesh particle's normal map. Without them a normal-mapped mesh derives a
    /// tangent per triangle from its UVs. Refused like [`Self::with_uvs`].
    pub fn with_tangents(mut self, tangents: &[[f32; 4]]) -> Result<Self, VfxMeshError> {
        self.check_attribute("tangents", tangents.len(), tangents.iter().flatten())?;
        self.tangents = Some(tangents.to_vec());
        Ok(self)
    }

    fn check_attribute<'a>(
        &self,
        attribute: &'static str,
        count: usize,
        mut values: impl Iterator<Item = &'a f32>,
    ) -> Result<(), VfxMeshError> {
        if count != self.positions.len() || !values.all(|v| v.is_finite()) {
            return Err(VfxMeshError::BadAttribute {
                attribute,
                count,
                vertices: self.positions.len(),
            });
        }
        Ok(())
    }

    /// Per-vertex texture coordinates, when the mesh has them.
    #[must_use]
    pub fn uvs(&self) -> Option<&[[f32; 2]]> {
        self.uvs.as_deref()
    }

    /// Per-vertex linear RGBA colours, when the mesh has them.
    #[must_use]
    pub fn colors(&self) -> Option<&[[f32; 4]]> {
        self.colors.as_deref()
    }

    /// Per-vertex tangents, when the mesh has them.
    #[must_use]
    pub fn tangents(&self) -> Option<&[[f32; 4]]> {
        self.tangents.as_deref()
    }

    /// Marks the mesh faceted: a lit mesh particle drawing it shades each triangle with its face
    /// normal (flat shading, for shards and rocks), whatever normals it has.
    #[must_use]
    pub fn faceted(mut self) -> Self {
        self.faceted = true;
        self
    }

    /// Gives the mesh its own per-vertex normals (`normals[v]` for vertex `v`; normalised here). A
    /// zero or non-finite normal falls back to the computed one at that vertex. Refused when the
    /// count is not the vertex count.
    pub fn with_normals(mut self, normals: &[[f32; 3]]) -> Result<Self, VfxMeshError> {
        if normals.len() != self.positions.len() {
            return Err(VfxMeshError::BadNormals {
                normals: normals.len(),
                vertices: self.positions.len(),
            });
        }
        self.normals = Some(
            normals
                .iter()
                .map(|n| Vec3::from_array(*n).normalize_or_zero())
                .collect(),
        );
        Ok(self)
    }

    /// The normals a lit mesh particle shades this mesh with: [`MeshNormals::Faceted`] when
    /// registered so, else [`MeshNormals::Source`] with its own normals, else
    /// [`MeshNormals::Smooth`].
    #[must_use]
    pub fn normal_mode(&self) -> MeshNormals {
        if self.faceted {
            MeshNormals::Faceted
        } else if self.normals.is_some() {
            MeshNormals::Source
        } else {
            MeshNormals::Smooth
        }
    }

    /// The unit normal at each corner of each triangle (`[t][k]` for corner `k` of triangle `t`),
    /// by [`Self::normal_mode`]. A corner without a usable normal (a degenerate triangle with no
    /// smooth neighbour) gets `Vec3::Z`.
    ///
    /// Smooth normals sum, at each corner, the area-weighted face normals (the unnormalised
    /// cross products) of the triangles around that vertex position whose face normal is within
    /// [`SMOOTH_CREASE_DEG`] of the corner's own triangle. Vertices are matched by position, so a
    /// mesh split at UV seams still shades smoothly across them.
    #[must_use]
    pub fn corner_normals(&self) -> Vec<[Vec3; 3]> {
        let raw: Vec<Vec3> = self
            .triangles
            .iter()
            .map(|t| {
                let [a, b, c] = t.map(|i| self.positions[i as usize]);
                let n = (b - a).cross(c - a);
                if n.is_finite() { n } else { Vec3::ZERO }
            })
            .collect();
        let unit: Vec<Vec3> = raw.iter().map(|n| n.normalize_or_zero()).collect();
        let or_z = |n: Vec3| if n == Vec3::ZERO { Vec3::Z } else { n };
        match self.normal_mode() {
            MeshNormals::Faceted => unit.iter().map(|&n| [or_z(n); 3]).collect(),
            MeshNormals::Smooth => self.creased(&raw, &unit),
            MeshNormals::Source => {
                let source = self.normals.as_deref().unwrap_or_default();
                let needs_fallback = source.contains(&Vec3::ZERO);
                let fallback = if needs_fallback {
                    self.creased(&raw, &unit)
                } else {
                    Vec::new()
                };
                self.triangles
                    .iter()
                    .enumerate()
                    .map(|(t, tri)| {
                        std::array::from_fn(|k| {
                            match source.get(tri[k] as usize).copied().unwrap_or(Vec3::ZERO) {
                                n if n != Vec3::ZERO => n,
                                _ => fallback.get(t).map_or(or_z(unit[t]), |c| c[k]),
                            }
                        })
                    })
                    .collect()
            }
        }
    }

    /// Area-weighted vertex normals split at creases ([`Self::corner_normals`]'s smooth mode).
    fn creased(&self, raw: &[Vec3], unit: &[Vec3]) -> Vec<[Vec3; 3]> {
        // Weld vertices by exact position (`-0.0` and `0.0` are one key).
        let key = |p: Vec3| p.to_array().map(|v| if v == 0.0 { 0u32 } else { v.to_bits() });
        let mut groups: std::collections::HashMap<[u32; 3], u32> = std::collections::HashMap::new();
        let group_of: Vec<u32> = self
            .positions
            .iter()
            .map(|&p| {
                let next = groups.len() as u32;
                *groups.entry(key(p)).or_insert(next)
            })
            .collect();
        let mut around: Vec<Vec<u32>> = vec![Vec::new(); groups.len()];
        for (t, tri) in self.triangles.iter().enumerate() {
            for &v in tri {
                let list = &mut around[group_of[v as usize] as usize];
                if list.last() != Some(&(t as u32)) {
                    list.push(t as u32);
                }
            }
        }
        let cos_crease = SMOOTH_CREASE_DEG.to_radians().cos();
        self.triangles
            .iter()
            .enumerate()
            .map(|(t, tri)| {
                std::array::from_fn(|k| {
                    let own = unit[t];
                    let sum: Vec3 = around[group_of[tri[k] as usize] as usize]
                        .iter()
                        .filter(|&&o| unit[o as usize].dot(own) >= cos_crease)
                        .map(|&o| raw[o as usize])
                        .sum();
                    let n = sum.normalize_or_zero();
                    if n != Vec3::ZERO {
                        n
                    } else if own != Vec3::ZERO {
                        own
                    } else {
                        Vec3::Z
                    }
                })
            })
            .collect()
    }

    /// Triangle count.
    #[must_use]
    pub fn triangle_count(&self) -> usize {
        self.triangles.len()
    }

    /// Total bind-pose surface area, square metres.
    #[must_use]
    pub fn area(&self) -> f32 {
        self.area
    }

    /// Whether the mesh carries joint influences.
    #[must_use]
    pub fn is_skinned(&self) -> bool {
        self.skin.is_some()
    }

    /// The largest distance of a bind-pose vertex from the object origin, metres (0 for non-finite
    /// positions only). A mesh-asset particle of size `s` reaches `s ×` this far from its centre
    /// at any rotation (the drawn vertex is `position × s`), so the effect bounds grow by it
    /// instead of the built-in cube's corner ([`crate::bounds::mesh_extent`], KI-WD-045).
    #[must_use]
    pub fn radius(&self) -> f32 {
        self.positions
            .iter()
            .map(|p| p.length())
            .filter(|r| r.is_finite())
            .fold(0.0, f32::max)
    }

    /// Bind-pose vertex positions (object space).
    #[must_use]
    pub fn positions(&self) -> &[Vec3] {
        &self.positions
    }

    /// The triangle list (vertex indices).
    #[must_use]
    pub fn triangles(&self) -> &[[u32; 3]] {
        &self.triangles
    }

    /// A triangle's corners in the bind pose.
    #[must_use]
    pub fn triangle(&self, index: usize) -> Option<[Vec3; 3]> {
        let t = self.triangles.get(index)?;
        Some(t.map(|i| self.positions[i as usize]))
    }

    /// A uniform point on the bind-pose surface.
    pub fn sample(&self, rng: &mut Rng) -> SurfaceSample {
        let triangle = self.table.sample(rng);
        let corners = self.triangles[triangle].map(|i| self.positions[i as usize]);
        barycentric(corners, triangle as u32, rng)
    }

    /// A point on the surface deformed by `palette` (one matrix per joint, bind pose to the
    /// instance frame). A joint past the palette's end, or a mesh without a skin, is the bind
    /// pose. The triangle is picked by bind-pose area.
    pub fn sample_skinned(&self, rng: &mut Rng, palette: &[Mat4]) -> SurfaceSample {
        let triangle = self.table.sample(rng);
        let ids = self.triangles[triangle];
        let corners = ids.map(|i| {
            let p = self.positions[i as usize];
            match &self.skin {
                Some(skin) => skin_point(p, skin[i as usize], palette),
                None => p,
            }
        });
        barycentric(corners, triangle as u32, rng)
    }
}

/// Linear blend skinning of one point.
fn skin_point(p: Vec3, influence: Influence, palette: &[Mat4]) -> Vec3 {
    let mut out = Vec3::ZERO;
    let mut weight = 0.0;
    for (joint, w) in influence.joints.iter().zip(influence.weights) {
        if w <= 0.0 {
            continue;
        }
        let m = palette.get(*joint as usize).copied().unwrap_or(Mat4::IDENTITY);
        out += m.transform_point3(p) * w;
        weight += w;
    }
    if weight > 0.0 { out / weight } else { p }
}

/// A uniform point on a triangle: `(1 - √r1) A + √r1 (1 - r2) B + √r1 r2 C` (Osada et al. 2002).
fn barycentric(corners: [Vec3; 3], triangle: u32, rng: &mut Rng) -> SurfaceSample {
    let [a, b, c] = corners;
    let s = rng.f32().sqrt();
    let r2 = rng.f32();
    let position = a * (1.0 - s) + b * (s * (1.0 - r2)) + c * (s * r2);
    let normal = (b - a).cross(c - a).normalize_or_zero();
    SurfaceSample {
        position,
        normal: if normal == Vec3::ZERO { Vec3::Z } else { normal },
        triangle,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alias_table_reproduces_its_weights() {
        let table = AliasTable::new(&[1.0, 2.0, 0.0, 5.0]).expect("table");
        let mut rng = Rng::new(3);
        let mut counts = [0u32; 4];
        let n = 200_000;
        for _ in 0..n {
            counts[table.sample(&mut rng)] += 1;
        }
        assert_eq!(counts[2], 0, "a zero weight is never drawn");
        for (i, w) in [(0, 1.0), (1, 2.0), (3, 5.0)] {
            let share = counts[i] as f64 / n as f64;
            assert!((share - w / 8.0).abs() < 0.01, "column {i}: {share}");
        }
    }

    #[test]
    fn alias_table_rejects_nothing_to_draw() {
        assert!(AliasTable::new(&[]).is_none());
        assert!(AliasTable::new(&[0.0, 0.0]).is_none());
        assert!(AliasTable::new(&[1.0, f64::NAN]).is_none());
        assert!(AliasTable::new(&[1.0, -1.0]).is_none());
    }

    #[test]
    fn bad_meshes_are_errors_not_panics() {
        assert_eq!(VfxMesh::from_triangles(&[], &[]), Err(VfxMeshError::Empty));
        let flat = [[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [2.0, 0.0, 0.0]];
        assert_eq!(
            VfxMesh::from_triangles(&flat, &[0, 1, 2]),
            Err(VfxMeshError::ZeroArea)
        );
        assert!(matches!(
            VfxMesh::from_triangles(&flat, &[0, 1, 7]),
            Err(VfxMeshError::BadIndex { index: 7, .. })
        ));
        assert!(matches!(
            VfxMesh::from_triangles(&flat, &[0, 1]),
            Err(VfxMeshError::BadIndex { .. })
        ));
        assert_eq!(VfxMeshError::Missing("x".into()).code(), "missing_mesh");
        assert_eq!(VfxMeshError::ZeroArea.code(), "bad_mesh");
    }

    /// A unit cube with 8 shared corners (12 triangles, wound outward).
    fn shared_cube() -> VfxMesh {
        let p: Vec<[f32; 3]> = (0..8)
            .map(|i| {
                [
                    (i & 1) as f32 - 0.5,
                    ((i >> 1) & 1) as f32 - 0.5,
                    ((i >> 2) & 1) as f32 - 0.5,
                ]
            })
            .collect();
        let quads = [
            [0, 2, 3, 1],
            [4, 5, 7, 6],
            [0, 1, 5, 4],
            [2, 6, 7, 3],
            [0, 4, 6, 2],
            [1, 3, 7, 5],
        ];
        let mut indices = Vec::new();
        for [a, b, c, d] in quads {
            indices.extend_from_slice(&[a, b, c, a, c, d]);
        }
        let mesh = VfxMesh::from_triangles(&p, &indices).expect("cube");
        for (t, n) in mesh.corner_normals().iter().enumerate() {
            let [a, b, c] = mesh.triangle(t).expect("triangle");
            assert!(n[0].dot(a + b + c) > 0.0, "triangle {t} wound outward");
        }
        mesh
    }

    #[test]
    fn a_positions_only_mesh_keeps_hard_edges_across_creases() {
        // 90° between a cube's faces is over the crease: every corner keeps its face normal,
        // although the 8 corners are shared by 3 faces each.
        let cube = shared_cube();
        assert_eq!(cube.normal_mode(), MeshNormals::Smooth);
        for (t, corners) in cube.corner_normals().iter().enumerate() {
            let [a, b, c] = cube.triangle(t).expect("triangle");
            let face = (b - a).cross(c - a).normalize();
            for n in corners {
                assert!(n.distance(face) < 1e-6, "triangle {t}: {n} vs face {face}");
            }
        }
    }

    /// A UV sphere of radius 1 (`lon` around, `lat` rings); with `seam` the first meridian's
    /// vertices are duplicated (a UV seam), the last column of triangles using the copies.
    fn sphere(lon: u32, lat: u32, seam: bool) -> VfxMesh {
        let mut p = vec![[0.0, 1.0, 0.0], [0.0, -1.0, 0.0]];
        let cols = lon + u32::from(seam);
        for i in 1..lat {
            let th = std::f32::consts::PI * i as f32 / lat as f32;
            for j in 0..cols {
                let ph = std::f32::consts::TAU * (j % lon) as f32 / lon as f32;
                p.push([th.sin() * ph.cos(), th.cos(), th.sin() * ph.sin()]);
            }
        }
        let ring = |i: u32, j: u32| 2 + (i - 1) * cols + if seam { j } else { j % lon };
        let mut indices = Vec::new();
        let mut push = |t: [u32; 3]| {
            let [a, b, c] = t.map(|k| Vec3::from_array(p[k as usize]));
            let out = (b - a).cross(c - a).dot(a + b + c) > 0.0;
            indices.extend_from_slice(&if out { t } else { [t[0], t[2], t[1]] });
        };
        for j in 0..lon {
            push([0, ring(1, j), ring(1, j + 1)]);
            push([1, ring(lat - 1, j), ring(lat - 1, j + 1)]);
            for i in 1..lat - 1 {
                push([ring(i, j), ring(i, j + 1), ring(i + 1, j)]);
                push([ring(i, j + 1), ring(i + 1, j + 1), ring(i + 1, j)]);
            }
        }
        VfxMesh::from_triangles(&p, &indices).expect("sphere")
    }

    #[test]
    fn a_positions_only_sphere_gets_smooth_radial_normals_even_across_a_uv_seam() {
        for seam in [false, true] {
            let ball = sphere(12, 8, seam);
            for (t, corners) in ball.corner_normals().iter().enumerate() {
                let ids = ball.triangles()[t];
                for (k, n) in corners.iter().enumerate() {
                    let radial = ball.positions()[ids[k] as usize].normalize();
                    // Area-weighted normals of this UV sphere lean up to 4.5° off the radius
                    // (the rings' areas differ above and below a vertex); a face normal leans
                    // up to 18.5°.
                    assert!(
                        n.dot(radial) > 6f32.to_radians().cos(),
                        "seam {seam}, triangle {t} corner {k}: {n} vs radial {radial}"
                    );
                }
            }
            // One vertex position, one normal: the seam's copies agree.
            let normals = ball.corner_normals();
            let mut at_seam = Vec::new();
            for (t, ids) in ball.triangles().iter().enumerate() {
                for (k, &v) in ids.iter().enumerate() {
                    // The seam meridian (longitude 0): z = 0, x > 0.
                    let q = ball.positions()[v as usize];
                    if q.z.abs() < 1e-6 && q.x > 1e-3 {
                        at_seam.push((q, normals[t][k]));
                    }
                }
            }
            assert!(at_seam.len() > 20, "seam corners found: {}", at_seam.len());
            for (q, n) in &at_seam {
                for (r, m) in &at_seam {
                    if q.distance(*r) < 1e-6 {
                        assert!(n.distance(*m) < 1e-5, "seam {seam}: {q} has {n} and {m}");
                    }
                }
            }
        }
    }

    #[test]
    fn faceted_keeps_face_normals_and_source_normals_are_carried() {
        let ball = sphere(12, 8, false);
        let flat = ball.clone().faceted();
        assert_eq!(flat.normal_mode(), MeshNormals::Faceted);
        assert_eq!(MeshNormals::Faceted.as_str(), "faceted");
        for (t, corners) in flat.corner_normals().iter().enumerate() {
            let [a, b, c] = flat.triangle(t).expect("triangle");
            let face = (b - a).cross(c - a).normalize();
            assert!(corners.iter().all(|n| n.distance(face) < 1e-6), "triangle {t}");
        }
        // Source normals: carried as given (normalized), one zero normal falls back to the
        // computed one at that vertex.
        let mut given: Vec<[f32; 3]> = ball.positions().iter().map(|p| (*p * 3.0).to_array()).collect();
        given[0] = [0.0, 0.0, 0.0];
        let own = ball.clone().with_normals(&given).expect("normals");
        assert_eq!(own.normal_mode(), MeshNormals::Source);
        assert_eq!(own.normal_mode().as_str(), "source");
        let smooth = ball.corner_normals();
        for (t, ids) in own.triangles().iter().enumerate() {
            for (k, &v) in ids.iter().enumerate() {
                let n = own.corner_normals()[t][k];
                let want = if v == 0 {
                    smooth[t][k]
                } else {
                    own.positions()[v as usize].normalize()
                };
                assert!(n.distance(want) < 1e-6, "vertex {v}: {n} vs {want}");
            }
        }
        // Faceted wins over source normals.
        assert_eq!(own.clone().faceted().normal_mode(), MeshNormals::Faceted);
        assert_eq!(
            ball.clone().with_normals(&given[1..]),
            Err(VfxMeshError::BadNormals {
                normals: given.len() - 1,
                vertices: given.len()
            })
        );
        assert_eq!(
            VfxMeshError::BadNormals {
                normals: 1,
                vertices: 2
            }
            .code(),
            "bad_mesh"
        );
    }

    #[test]
    fn a_cpu_mesh_brings_its_normals_unless_it_has_none() {
        let positions = vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]];
        let with = regia_asset::CpuMesh {
            positions: positions.clone(),
            normals: vec![[0.0, 0.6, 0.8]; 3],
            indices: vec![0, 1, 2],
            ..Default::default()
        };
        let mesh = VfxMesh::from_cpu_mesh(&with).expect("mesh");
        assert_eq!(mesh.normal_mode(), MeshNormals::Source);
        assert!(
            mesh.corner_normals()[0]
                .iter()
                .all(|n| n.distance(Vec3::new(0.0, 0.6, 0.8)) < 1e-6)
        );
        // All-zero normals ("no normal was computed") or none: computed normals.
        for normals in [vec![[0.0; 3]; 3], Vec::new()] {
            let without = regia_asset::CpuMesh {
                positions: positions.clone(),
                normals,
                indices: vec![0, 1, 2],
                ..Default::default()
            };
            let mesh = VfxMesh::from_cpu_mesh(&without).expect("mesh");
            assert_eq!(mesh.normal_mode(), MeshNormals::Smooth);
            assert_eq!(mesh.corner_normals(), vec![[Vec3::Z; 3]]);
        }
    }
}
