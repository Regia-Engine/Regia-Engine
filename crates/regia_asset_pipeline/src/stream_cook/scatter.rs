// SPDX-License-Identifier: MPL-2.0
//! Terrain scatter in the HLOD cook (ADR-3253, spec 78 § 11.6): the cook places a level's scatter
//! exactly as the runtime does (`regia_terrain::place_set_with_origin` under the set's
//! [`StreamScatter::placement_origin`], the deterministic per-cell placement),
//! poses each instance as the runtime's field poses it, gathers the instanced triangles per
//! streaming cell and voxelizes them per HLOD node with `voxel_far_cook`. A node's voxel proxy
//! stands in for the forest under it where the cut draws the node, with no instance data resident.
//!
//! The scatter runtime is not touched: this reads the cooked `.scatter.ron` set
//! ([`StreamScatter::from_cooked`]) and the terrain it stands on, as the host supplies them
//! ([`super::StreamAssets::scatter`]).

use std::collections::BTreeMap;
use std::sync::Arc;

use regia_core::glam::{Mat4, Quat, Vec3};
use regia_scene::stream_grid::{CellCoord, StreamGrid};
use regia_terrain::scatter::ScatterSet;
use regia_terrain::scatter::placement::{
    DensityMaps, PlacedInstance, PlacementInputs, PlacementOrigin, place_set_with_origin,
};
use regia_terrain::{HolesMask, TerrainLayers, TerrainMap};

use crate::hlod_cook::MeshSoup;
use crate::voxel_far_cook::{VoxelCoverage, VoxelFarCookSettings, VoxelizeInput};

/// Default voxels along the longest axis of a node's scatter
/// ([`super::StreamAssets::scatter_voxel_resolution`]): 32 over a 128 m cell is 4 m voxels.
pub const HLOD_SCATTER_VOXEL_RESOLUTION: u32 = 32;

/// A terrain's scatter as the cook sees it: the set, the terrain it stands on and where that
/// terrain sits in the cook's world space.
#[derive(Clone, Debug)]
pub struct StreamScatter {
    /// The scatter set (the cooked `.scatter.ron`).
    pub set: ScatterSet,
    /// The heightfield the set is placed over (the terrain's source of truth).
    pub map: TerrainMap,
    /// Holes the classes avoid.
    pub holes: Option<HolesMask>,
    /// The layer stack for layer masks.
    pub layers: Option<TerrainLayers>,
    /// The density maps the set names, by path.
    pub density_maps: DensityMaps,
    /// World position of the terrain's local origin (the map's center), meters.
    pub origin: [f64; 3],
    /// The leaf material's alpha test, for alpha-tested leaf cards (ADR-3108, ADR-3227): the whole
    /// set is voxelized through it. `None`: opaque, unless another set of the level has one. A
    /// level has one alpha test for all its scatter (ADR-3253 known limit): the first set's that
    /// has one is applied to every set's triangles, opaque sets included.
    pub coverage: Option<ScatterCoverage>,
    /// Where the set's placement cell grids are anchored, in the map's local frame (Q-08,
    /// ADR-8496): the [`PlacementOrigin`] the runtime field draws the set with
    /// (`ScatterField::set_placement_origin`), so the voxel proxies stand where the drawn
    /// instances stand. [`PlacementOrigin::MapEdge`] (the default) is every earlier release's
    /// placement.
    pub placement_origin: PlacementOrigin,
}

impl StreamScatter {
    /// A scatter over `map` from a cooked `.scatter.ron` (`ScatterSet::to_cooked`), at the world
    /// origin, with no holes, layers, density maps or alpha test, placed under the set's stored
    /// placement origin (`.scatter.ron` v3, ADR-10530; `MapEdge` for a set cooked before it).
    ///
    /// # Errors
    ///
    /// The cooked set does not read or validate.
    pub fn from_cooked(bytes: &[u8], map: TerrainMap) -> Result<Self, regia_terrain::scatter::ScatterError> {
        let set = ScatterSet::from_cooked(bytes, None)?;
        let placement_origin = PlacementOrigin::from(set.placement_origin);
        Ok(Self {
            set,
            map,
            holes: None,
            layers: None,
            density_maps: DensityMaps::new(),
            origin: [0.0; 3],
            coverage: None,
            placement_origin,
        })
    }
}

/// An alpha test the voxelizer applies (`voxel_far_cook::VoxelCoverage`), owned.
#[derive(Clone, Debug, PartialEq)]
pub struct ScatterCoverage {
    /// Texture width in texels.
    pub width: u32,
    /// Texture height in texels.
    pub height: u32,
    /// Row-major alpha, `width * height` bytes.
    pub alpha: Vec<u8>,
    /// The base color factor's alpha.
    pub factor: f32,
    /// The alpha cutoff.
    pub cutoff: f32,
}

impl ScatterCoverage {
    pub(crate) fn view(&self) -> VoxelCoverage<'_> {
        VoxelCoverage {
            width: self.width,
            height: self.height,
            alpha: &self.alpha,
            factor: self.factor,
            cutoff: self.cutoff,
            vertex_alpha: false,
            uv_transform: crate::gltf_extensions::TextureTransform::IDENTITY,
        }
    }
}

/// Triangles in world space (`f64`, so a far cell keeps its precision until it is anchored).
#[derive(Clone, Debug, Default)]
pub(crate) struct WorldSoup {
    pub(crate) positions: Vec<[f64; 3]>,
    pub(crate) normals: Vec<[f32; 3]>,
    pub(crate) uvs: Vec<[f32; 2]>,
    pub(crate) colors: Vec<[f32; 4]>,
    pub(crate) indices: Vec<u32>,
}

impl WorldSoup {
    fn append(&mut self, other: &WorldSoup) {
        let base = self.positions.len() as u32;
        self.positions.extend_from_slice(&other.positions);
        self.normals.extend_from_slice(&other.normals);
        self.uvs.extend_from_slice(&other.uvs);
        self.colors.extend_from_slice(&other.colors);
        self.indices.extend(other.indices.iter().map(|i| i + base));
    }
}

/// One placed bound as an ellipsoid in world meters (ADR-16415). Radii contain the vertices of one
/// part of the mesh (the crown, or the trunk below the crown cut) after the instance scale. `axes`
/// are the instance's local axes in world space (unit length), so a local point is
/// `dot(world - center, axis)`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct CrownEllipsoid {
    /// World center, meters.
    pub center: [f64; 3],
    /// Half-extents along `axes`, meters. Each is at least `1e-3`.
    pub radii: [f32; 3],
    /// Local X, Y, Z in world space.
    pub axes: [[f32; 3]; 3],
}

/// One posed instance: which mesh stands where (ADR-16649).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ScatterTree {
    /// Index into [`ScatterCells::meshes`].
    pub mesh: usize,
    /// World position of the mesh's origin, meters.
    pub position: [f64; 3],
    pub rotation: Quat,
    /// Uniform scale.
    pub scale: f32,
    /// Linear color factor.
    pub tint: [f32; 3],
}

/// One cell's scatter: its instanced triangles, their vertical range, the crown and trunk ellipsoids
/// of each instance that posed, and that instance's ground point.
#[derive(Clone, Debug, Default)]
pub(crate) struct ScatterCell {
    pub(crate) soup: WorldSoup,
    pub(crate) instances: u32,
    pub(crate) min_y: f64,
    pub(crate) max_y: f64,
    /// Crown and trunk ellipsoids of the instances gathered into this cell, in placement order.
    pub(crate) crowns: Vec<CrownEllipsoid>,
    /// Ground XZ of those instances, world meters (the placement point, not the crown center).
    pub(crate) grounds: Vec<[f64; 2]>,
    /// The instances themselves, in placement order.
    pub(crate) trees: Vec<ScatterTree>,
}

/// Every cell's scatter, plus the alpha test (the first scatter's that has one).
#[derive(Clone, Debug, Default)]
pub(crate) struct ScatterCells {
    pub(crate) cells: BTreeMap<CellCoord, ScatterCell>,
    pub(crate) coverage: Option<ScatterCoverage>,
    pub(crate) resolution: u32,
    /// The meshes the instances draw, in the order they were first placed.
    pub(crate) meshes: Vec<Arc<MeshSoup>>,
    pub(crate) warnings: Vec<super::StreamWarning>,
}

impl ScatterCells {
    /// The cells' triangles merged, in cell order.
    pub(crate) fn merged<'a>(&self, cells: impl IntoIterator<Item = &'a CellCoord>) -> (WorldSoup, u32) {
        let mut out = WorldSoup::default();
        let mut instances = 0;
        for cell in cells {
            if let Some(c) = self.cells.get(cell) {
                out.append(&c.soup);
                instances += c.instances;
            }
        }
        (out, instances)
    }

    /// Crowns and ground points of `cells`, in cell order then instance order.
    pub(crate) fn field_of<'a>(
        &self,
        cells: impl IntoIterator<Item = &'a CellCoord>,
    ) -> (Vec<CrownEllipsoid>, Vec<[f64; 2]>) {
        let mut crowns = Vec::new();
        let mut grounds = Vec::new();
        for cell in cells {
            if let Some(c) = self.cells.get(cell) {
                crowns.extend_from_slice(&c.crowns);
                grounds.extend_from_slice(&c.grounds);
            }
        }
        (crowns, grounds)
    }

    /// The instances of `cells`, in cell order then placement order.
    pub(crate) fn trees_of<'a>(&self, cells: impl IntoIterator<Item = &'a CellCoord>) -> Vec<ScatterTree> {
        cells
            .into_iter()
            .filter_map(|cell| self.cells.get(cell))
            .flat_map(|c| c.trees.iter().copied())
            .collect()
    }
}

/// The pose shape of a scatter mesh, as the runtime field measures it: height, the pivot-centered
/// footprint radius of its lowest fifth, and its bounding radius.
#[derive(Clone, Copy, Debug)]
struct Shape {
    height: f32,
    footprint: f32,
}

fn shape_of(mesh: &MeshSoup) -> Shape {
    let (mut min_y, mut max_y) = (f32::INFINITY, f32::NEG_INFINITY);
    for p in &mesh.positions {
        min_y = min_y.min(p[1]);
        max_y = max_y.max(p[1]);
    }
    let height = (max_y - min_y).max(1e-3);
    let centre_y = (min_y + max_y) * 0.5;
    let (mut radius, mut footprint) = (0.0f32, 0.0f32);
    for p in &mesh.positions {
        radius = radius.max((p[0] * p[0] + (p[1] - centre_y).powi(2) + p[2] * p[2]).sqrt());
        if p[1] <= min_y + 0.2 * height {
            footprint = footprint.max((p[0] * p[0] + p[2] * p[2]).sqrt());
        }
    }
    Shape {
        height,
        footprint: footprint.max(0.05 * radius.max(1e-3)),
    }
}

/// The model matrix the runtime field draws `p` with (`regia_terrain` scatter field: up-axis tilt,
/// yaw about it, uniform scale, and the pivot sunk by `sink` of the height plus the downhill gap a
/// tilted base leaves, capped at 0.6 of the height).
fn instance_model(p: &PlacedInstance, sink_share: f32, shape: Shape) -> Mat4 {
    let up = Vec3::from_array(p.up).normalize_or(Vec3::Y);
    let normal = Vec3::from_array(p.normal).normalize_or(Vec3::Y);
    let rotation = Quat::from_rotation_arc(Vec3::Y, up) * Quat::from_rotation_y(p.yaw);
    let cos = up.dot(normal).clamp(0.2, 1.0);
    let residual_tan = (1.0 - cos * cos).sqrt() / cos;
    let height = shape.height * p.scale;
    let sink = (sink_share * height + shape.footprint * p.scale * residual_tan).min(0.6 * height);
    let pivot = Vec3::from_array(p.position) - up * sink;
    Mat4::from_scale_rotation_translation(Vec3::splat(p.scale), rotation, pivot)
}

/// Share of the mesh height below which vertices are trunk, not crown. A trunk-and-crown mesh
/// (the cook's oak) keeps the sphere and drops the box.
const CROWN_CUT: f32 = 0.38;

/// Crown and trunk ellipsoids of one posed instance. The crown is the vertices at or above the trunk
/// cut; the trunk is the vertices below it. Radii are the AABB half-extents (the inscribed ellipsoid).
/// Growing them out to the box corners covers the same pixels and pushes the dense skin past the
/// triangle budget.
fn instance_ellipsoids(mesh: &MeshSoup, model: Mat4, origin: [f64; 3]) -> Vec<CrownEllipsoid> {
    let (mut min_y, mut max_y) = (f32::INFINITY, f32::NEG_INFINITY);
    for p in &mesh.positions {
        min_y = min_y.min(p[1]);
        max_y = max_y.max(p[1]);
    }
    if !min_y.is_finite() {
        return Vec::new();
    }
    let height = (max_y - min_y).max(1e-3);
    let cut = min_y + CROWN_CUT * height;
    let mut crown = Vec::new();
    let mut trunk = Vec::new();
    for p in &mesh.positions {
        if p[1] < cut {
            trunk.push(*p);
        } else {
            crown.push(*p);
        }
    }
    let mut out = Vec::with_capacity(2);
    if let Some(bound) = ellipsoid_containing(&crown, model, origin) {
        out.push(bound);
    }
    if let Some(bound) = ellipsoid_containing(&trunk, model, origin) {
        out.push(bound);
    }
    out
}

/// An ellipsoid in world meters whose radii are the AABB half-extents of `points` (local mesh space).
///
/// That ellipsoid is inscribed in the box: face centers lie on it and box corners lie outside.
/// Scaling the radii out to those corners (at most √3) covered the dense readback and put the skin
/// over the triangle budget, so the radii stay the half-extents.
fn ellipsoid_containing(points: &[[f32; 3]], model: Mat4, origin: [f64; 3]) -> Option<CrownEllipsoid> {
    if points.is_empty() {
        return None;
    }
    let mut lo = [f32::INFINITY; 3];
    let mut hi = [f32::NEG_INFINITY; 3];
    for p in points {
        for axis in 0..3 {
            lo[axis] = lo[axis].min(p[axis]);
            hi[axis] = hi[axis].max(p[axis]);
        }
    }
    let local = [
        (lo[0] + hi[0]) * 0.5,
        (lo[1] + hi[1]) * 0.5,
        (lo[2] + hi[2]) * 0.5,
    ];
    let basis = regia_core::glam::Mat3::from_mat4(model);
    let scale = basis.x_axis.length().max(1.0e-3);
    let radii = [
        ((hi[0] - lo[0]) * 0.5 * scale).max(1.0e-3),
        ((hi[1] - lo[1]) * 0.5 * scale).max(1.0e-3),
        ((hi[2] - lo[2]) * 0.5 * scale).max(1.0e-3),
    ];
    let world = model.transform_point3(Vec3::from_array(local));
    Some(CrownEllipsoid {
        center: [
            origin[0] + f64::from(world.x),
            origin[1] + f64::from(world.y),
            origin[2] + f64::from(world.z),
        ],
        radii,
        axes: [
            basis.x_axis.normalize_or(Vec3::X).to_array(),
            basis.y_axis.normalize_or(Vec3::Y).to_array(),
            basis.z_axis.normalize_or(Vec3::Z).to_array(),
        ],
    })
}

/// Places every scatter of `scatter`, poses the instances, and gathers their triangles by the
/// streaming cell their ground point falls in. A mesh the cook cannot read is skipped with a
/// `stream_hlod_scatter_mesh` warning; a set that does not place, or whose instances stand outside
/// the addressable cell range, with `stream_hlod_scatter_failed`.
pub(crate) fn gather(
    scatter: &[StreamScatter],
    resolution: u32,
    grid: &StreamGrid,
    mesh_of: &dyn Fn(&str) -> Option<MeshSoup>,
) -> ScatterCells {
    let _span = tracing::info_span!("hlod_scatter_gather", sets = scatter.len()).entered();
    let mut out = ScatterCells {
        resolution,
        ..ScatterCells::default()
    };
    // Meshes by path, read once; `None` when the cook cannot read one.
    let mut meshes: BTreeMap<String, Option<(Arc<MeshSoup>, Shape, usize)>> = BTreeMap::new();
    for source in scatter {
        if out.coverage.is_none() {
            out.coverage.clone_from(&source.coverage);
        }
        let inputs = PlacementInputs {
            map: &source.map,
            holes: source.holes.as_ref(),
            layers: source.layers.as_ref(),
            density_maps: Some(&source.density_maps),
        };
        let placed = match place_set_with_origin(&source.set, inputs, &source.placement_origin) {
            Ok(placed) => placed,
            Err(error) => {
                out.warnings.push(super::StreamWarning {
                    code: "stream_hlod_scatter_failed",
                    message: format!("scatter set {}: {error}; it has no voxel proxy", source.set.seed),
                });
                continue;
            }
        };
        // Instances whose ground point no cell can hold (a mis-authored origin): reported below.
        let mut out_of_range = 0usize;
        for p in &placed {
            let Some(class) = source.set.classes.get(usize::from(p.class)) else {
                continue;
            };
            let Some(mesh_ref) = class.meshes.get(usize::from(p.mesh)) else {
                continue;
            };
            let entry = meshes.entry(mesh_ref.mesh.clone()).or_insert_with(|| {
                let soup = mesh_of(&mesh_ref.mesh).filter(|m| !m.is_empty())?;
                let shape = shape_of(&soup);
                let soup = Arc::new(soup);
                out.meshes.push(Arc::clone(&soup));
                Some((soup, shape, out.meshes.len() - 1))
            });
            let Some((soup, shape, mesh_index)) = entry.clone() else {
                continue;
            };
            let model = instance_model(p, class.sink, shape);
            let ground = [
                source.origin[0] + f64::from(p.position[0]),
                source.origin[2] + f64::from(p.position[2]),
            ];
            let Ok(cell) = grid.cell_of(ground[0], ground[1]) else {
                out_of_range += 1;
                continue;
            };
            let target = out.cells.entry(cell).or_insert_with(|| ScatterCell {
                min_y: f64::INFINITY,
                max_y: f64::NEG_INFINITY,
                ..ScatterCell::default()
            });
            target.instances += 1;
            target
                .crowns
                .extend(instance_ellipsoids(&soup, model, source.origin));
            target.grounds.push(ground);
            let tint: [f32; 3] = std::array::from_fn(|k| class.tint[k] * p.shade);
            let (scale, rotation, pivot) = model.to_scale_rotation_translation();
            target.trees.push(ScatterTree {
                mesh: mesh_index,
                position: std::array::from_fn(|a| source.origin[a] + f64::from(pivot[a])),
                rotation,
                scale: scale.x,
                tint,
            });
            let normal_matrix = regia_core::glam::Mat3::from_mat4(model).inverse().transpose();
            let base = target.soup.positions.len() as u32;
            for (i, position) in soup.positions.iter().enumerate() {
                let w = model.transform_point3(Vec3::from_array(*position));
                let world = [
                    source.origin[0] + f64::from(w.x),
                    source.origin[1] + f64::from(w.y),
                    source.origin[2] + f64::from(w.z),
                ];
                target.min_y = target.min_y.min(world[1]);
                target.max_y = target.max_y.max(world[1]);
                target.soup.positions.push(world);
                let n = soup.normals.get(i).copied().unwrap_or([0.0, 1.0, 0.0]);
                target.soup.normals.push(
                    (normal_matrix * Vec3::from_array(n))
                        .normalize_or(Vec3::Y)
                        .to_array(),
                );
                target.soup.uvs.push(soup.uvs.get(i).copied().unwrap_or([0.0; 2]));
                let c = soup.colors.get(i).copied().unwrap_or([1.0; 4]);
                target
                    .soup
                    .colors
                    .push([c[0] * tint[0], c[1] * tint[1], c[2] * tint[2], c[3]]);
            }
            target.soup.indices.extend(soup.indices.iter().map(|i| i + base));
        }
        if out_of_range > 0 {
            out.warnings.push(super::StreamWarning {
                code: "stream_hlod_scatter_failed",
                message: format!(
                    "scatter set {}: {out_of_range} instances stand outside the cell range (origin {:?}); they \
                     have no voxel proxy",
                    source.set.seed, source.origin
                ),
            });
        }
    }
    for (path, mesh) in &meshes {
        if mesh.is_none() {
            out.warnings.push(super::StreamWarning {
                code: "stream_hlod_scatter_mesh",
                message: format!(
                    "scatter mesh `{path}` has no cooked triangles; its instances have no voxel proxy"
                ),
            });
        }
    }
    out
}

/// Voxelizes `soup` moved by `-offset` (ADR-3253): the alpha test when given, else opaque.
pub(crate) fn voxelize(
    path: &str,
    soup: &WorldSoup,
    offset: [f64; 3],
    coverage: Option<&ScatterCoverage>,
    resolution: u32,
) -> Result<regia_render::visbuffer::VoxelFarProxy, crate::voxel_far_cook::VoxelFarCookError> {
    let positions: Vec<[f32; 3]> = soup
        .positions
        .iter()
        .map(|p| std::array::from_fn(|a| (p[a] - offset[a]) as f32))
        .collect();
    let input = VoxelizeInput {
        positions: &positions,
        normals: &soup.normals,
        uvs: &soup.uvs,
        colors: &soup.colors,
        indices: &soup.indices,
    };
    let settings = VoxelFarCookSettings { resolution };
    let view = coverage.map(ScatterCoverage::view);
    crate::voxel_far_cook::voxelize_with_coverage(path, &input, view.as_ref(), &settings)
}

/// The cooked file of a node's voxel proxy: the standard cooked header with the `voxel-far` type
/// tag, then the proxy blob (`VoxelFarProxy::to_bytes`), as `regia cook` writes a mesh's.
pub(crate) fn cooked_voxel_file(
    id: regia_asset::AssetId,
    proxy: &regia_render::visbuffer::VoxelFarProxy,
) -> Result<Vec<u8>, String> {
    cooked_proxy_file(
        id,
        regia_render::visbuffer::VOXEL_FAR_TYPE_PATH,
        &proxy.to_bytes(),
    )
}

/// `payload` behind the standard cooked header with the type tag of `type_path`.
pub(crate) fn cooked_proxy_file(
    id: regia_asset::AssetId,
    type_path: &str,
    payload: &[u8],
) -> Result<Vec<u8>, String> {
    let header = regia_asset::CookedHeader {
        format_version: regia_asset::COOKED_FORMAT_VERSION,
        type_tag: regia_core::id::TypePathHash::of(type_path),
        asset_id: id,
        importer_version: regia_asset::pack_importer_version(1, 0, 0),
        dependencies: Vec::new(),
        payload_len: payload.len() as u64,
    };
    regia_asset::encode_cooked_file(&header, payload).map_err(|e| e.to_string())
}
