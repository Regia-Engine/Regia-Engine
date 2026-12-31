// SPDX-License-Identifier: MPL-2.0
//! CPU mesh the cooked and live terrain draws share, and the pick query published at that
//! revision.
//!
//! The node grid follows the frame's lod height ([`crate::gpu::shared_grid_for_render_height`]).
//! A tier change rebuilds the mesh. The CPU query answers only while its revision, grid, root
//! and height generation are the drawn ones; a stale query refuses instead of walking the
//! previous frame.

use crate::cdlod::{CdlodConfig, MinMaxPyramid, QuadNode, QuadtreeFrame};
use crate::gpu::{full_detail_root_level, shared_grid_for_render_height};
use crate::sampler::TerrainMap;
use crate::{Terrain, TerrainError};

/// What a CPU terrain query says about a world point on the XZ plane.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum TerrainQueryAnswer {
    /// The point lies on the mesh published for this query.
    Hit {
        /// World position on the displayed surface, `[x, height, z]`.
        position: [f32; 3],
    },
    /// The point is outside the drawn quadtree frame.
    Miss,
    /// The query is not the drawn revision (grid, root, revision or height generation).
    Refused,
}

/// Grid, root, vertex positions and heights of the mesh a lod height draws.
#[derive(Clone, Debug)]
pub struct TerrainTierMesh {
    lod_height: u32,
    grid_size: u32,
    root_level: u32,
    revision: u64,
    heights_generation: u64,
    span: f32,
    origin: [f32; 2],
    positions: Vec<[f32; 2]>,
    heights: Vec<f32>,
    pyramid: MinMaxPyramid,
}

/// CPU pick state published from a [`TerrainTierMesh`].
///
/// [`Self::answer`] hits the displayed surface only when `drawn` is still that publication.
/// A newer grid, root, revision or height generation refuses.
#[derive(Clone, Debug)]
pub struct TerrainCpuQuery {
    revision: u64,
    grid_size: u32,
    root_level: u32,
    heights_generation: u64,
    span: f32,
    origin: [f32; 2],
    positions: Vec<[f32; 2]>,
    heights: Vec<f32>,
}

impl TerrainTierMesh {
    /// Mesh for `lod_height`, raising `root_floor` until a leaf cell is one heightfield texel.
    ///
    /// # Errors
    ///
    /// Returns [`TerrainError`] when the grid or the root is not a valid CDLOD configuration.
    pub fn plan(
        map: &TerrainMap,
        root_floor: u32,
        lod_height: u32,
        revision: u64,
        heights_generation: u64,
    ) -> Result<Self, TerrainError> {
        Self::plan_with_grid(
            map,
            root_floor,
            tier_grid(lod_height),
            revision,
            heights_generation,
        )
        .map(|mut mesh| {
            mesh.lod_height = lod_height;
            mesh
        })
    }

    /// Mesh whose node edge is exactly `grid_size` cells (already a power of two, 4..=256).
    ///
    /// # Errors
    ///
    /// Returns [`TerrainError`] when `grid_size` or the raised root fails [`CdlodConfig::validate`].
    pub fn plan_with_grid(
        map: &TerrainMap,
        root_floor: u32,
        grid_size: u32,
        revision: u64,
        heights_generation: u64,
    ) -> Result<Self, TerrainError> {
        let config = CdlodConfig::with_grid_size(grid_size);
        config.validate()?;
        let root_level = root_floor.max(full_detail_root_level(map, &config));
        let frame = QuadtreeFrame::draw(map, root_level, grid_size);
        let (min_x, min_z, size) = frame.node_rect(QuadNode::root(root_level));
        let step = size / (grid_size.max(1) as f32);
        let edge = grid_size + 1;
        let mut positions = Vec::with_capacity((edge * edge) as usize);
        let mut heights = Vec::with_capacity((edge * edge) as usize);
        for gz in 0..edge {
            for gx in 0..edge {
                let x = min_x + (gx as f32) * step;
                let z = min_z + (gz as f32) * step;
                positions.push([x, z]);
                heights.push(map.sample_bilinear(x, z));
            }
        }
        let pyramid = MinMaxPyramid::build_with_grid(map, root_level, grid_size)?;
        Ok(Self {
            lod_height: 0,
            grid_size,
            root_level,
            revision,
            heights_generation,
            span: frame.span(),
            origin: frame.origin(),
            positions,
            heights,
            pyramid,
        })
    }

    /// Rebuilds this mesh for `lod_height` and advances the revision.
    ///
    /// The node grid is [`shared_grid_for_render_height`]`(lod_height)`. Vertex positions are
    /// those of a fresh [`Self::plan`] at that height, so returning to a previous height
    /// restores the cell count and the world positions. Height generation is kept: a query
    /// published before the rebuild is stale because the revision moved.
    ///
    /// # Errors
    ///
    /// Returns [`TerrainError`] when the rebuilt grid or root is not a valid CDLOD configuration.
    /// The mesh is left unchanged.
    pub fn rebuild(
        &mut self,
        map: &TerrainMap,
        root_floor: u32,
        lod_height: u32,
    ) -> Result<(), TerrainError> {
        let next = Self::plan(
            map,
            root_floor,
            lod_height,
            self.revision.wrapping_add(1),
            self.heights_generation,
        )?;
        *self = next;
        Ok(())
    }

    /// Re-reads vertex heights and node height ranges from `map` after an edit and bumps the height
    /// generation and the revision. A query published before this call is stale.
    pub fn note_height_edit(&mut self, map: &TerrainMap) {
        self.heights_generation = self.heights_generation.wrapping_add(1);
        self.revision = self.revision.wrapping_add(1);
        for (position, height) in self.positions.iter().zip(self.heights.iter_mut()) {
            *height = map.sample_bilinear(position[0], position[1]);
        }
        self.pyramid.update_region(
            map,
            &crate::deform::DirtyRect {
                col_start: 0,
                col_end: map.width(),
                row_start: 0,
                row_end: map.height(),
            },
        );
    }

    /// Lod height this mesh was planned for, pixels. `0` for [`Self::plan_with_grid`].
    #[must_use]
    pub fn lod_height(&self) -> u32 {
        self.lod_height
    }

    /// Cells per node edge.
    #[must_use]
    pub fn grid_size(&self) -> u32 {
        self.grid_size
    }

    /// Quadtree root in use.
    #[must_use]
    pub fn root_level(&self) -> u32 {
        self.root_level
    }

    /// Publication counter. [`Self::rebuild`] and [`Self::note_height_edit`] advance it.
    #[must_use]
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// Heightfield generation the vertex heights were read from.
    #[must_use]
    pub fn heights_generation(&self) -> u64 {
        self.heights_generation
    }

    /// Side of the drawn quadtree frame, metres.
    #[must_use]
    pub fn span(&self) -> f32 {
        self.span
    }

    /// World XZ of every grid vertex on the root node, row-major in `z` then `x`.
    #[must_use]
    pub fn positions(&self) -> &[[f32; 2]] {
        &self.positions
    }

    /// Displayed height at each [`Self::positions`] vertex, metres.
    #[must_use]
    pub fn heights(&self) -> &[f32] {
        &self.heights
    }

    /// Min/max pyramid of this grid and root.
    #[must_use]
    pub fn pyramid(&self) -> &MinMaxPyramid {
        &self.pyramid
    }
}

impl TerrainCpuQuery {
    /// Copies `mesh` as the query the CPU pick may use.
    #[must_use]
    pub fn publish(mesh: &TerrainTierMesh) -> Self {
        Self {
            revision: mesh.revision,
            grid_size: mesh.grid_size,
            root_level: mesh.root_level,
            heights_generation: mesh.heights_generation,
            span: mesh.span,
            origin: mesh.origin,
            positions: mesh.positions.clone(),
            heights: mesh.heights.clone(),
        }
    }

    /// Cells per node edge of the published mesh.
    #[must_use]
    pub fn grid_size(&self) -> u32 {
        self.grid_size
    }

    /// World XZ of the published vertices.
    #[must_use]
    pub fn positions(&self) -> &[[f32; 2]] {
        &self.positions
    }

    /// Displayed height at each published vertex.
    #[must_use]
    pub fn heights(&self) -> &[f32] {
        &self.heights
    }

    /// Publication revision.
    #[must_use]
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// Samples `(x, z)` on `drawn` when this query is still that publication.
    ///
    /// A mismatch of revision, grid, root, height generation, span or origin is
    /// [`TerrainQueryAnswer::Refused`], distinct from a point that misses the drawn frame.
    /// A hit's position is world `[x, height, z]`.
    #[must_use]
    pub fn answer(&self, drawn: &TerrainTierMesh, x: f32, z: f32) -> TerrainQueryAnswer {
        if self.revision != drawn.revision
            || self.grid_size != drawn.grid_size
            || self.root_level != drawn.root_level
            || self.heights_generation != drawn.heights_generation
            || self.span.to_bits() != drawn.span.to_bits()
            || self.origin[0].to_bits() != drawn.origin[0].to_bits()
            || self.origin[1].to_bits() != drawn.origin[1].to_bits()
        {
            return TerrainQueryAnswer::Refused;
        }
        if !contains(self.origin, self.span, x, z) {
            return TerrainQueryAnswer::Miss;
        }
        TerrainQueryAnswer::Hit {
            position: [
                x,
                height_on_grid(self.grid_size, &self.positions, &self.heights, x, z),
                z,
            ],
        }
    }
}

impl Terrain {
    /// Copies the published mesh's grid, root and pyramid onto this component so a CPU walk of
    /// the component sees the drawn frame.
    ///
    /// # Errors
    ///
    /// Returns [`TerrainError`] when the mesh grid is not a valid [`CdlodConfig`].
    pub fn apply_published_mesh(&mut self, mesh: &TerrainTierMesh) -> Result<(), TerrainError> {
        let mut config = self.cdlod.clone();
        config.grid_size = mesh.grid_size;
        config.validate()?;
        self.cdlod = config;
        self.root_level = mesh.root_level;
        self.minmax = mesh.pyramid.clone();
        Ok(())
    }
}

/// Cells per node edge for `lod_height` ([`shared_grid_for_render_height`]).
fn tier_grid(lod_height: u32) -> u32 {
    shared_grid_for_render_height(lod_height)
}

fn contains(origin: [f32; 2], span: f32, x: f32, z: f32) -> bool {
    let half = span * 0.5;
    x >= origin[0] - half && x <= origin[0] + half && z >= origin[1] - half && z <= origin[1] + half
}

/// Height of the displayed grid at `(x, z)`, bilinear in the root node's cells. Outside the
/// vertex rectangle the edge vertex is repeated.
fn height_on_grid(grid: u32, positions: &[[f32; 2]], heights: &[f32], x: f32, z: f32) -> f32 {
    let edge = grid.max(1);
    let n = edge + 1;
    if positions.len() != (n * n) as usize || heights.len() != positions.len() || positions.is_empty() {
        return 0.0;
    }
    let origin = positions[0];
    let far = positions[positions.len() - 1];
    let step_x = (far[0] - origin[0]) / (edge as f32);
    let step_z = (far[1] - origin[1]) / (edge as f32);
    if step_x.abs() < 1.0e-8 || step_z.abs() < 1.0e-8 {
        return heights[0];
    }
    let fx = ((x - origin[0]) / step_x).clamp(0.0, edge as f32);
    let fz = ((z - origin[1]) / step_z).clamp(0.0, edge as f32);
    let gx = (fx.floor() as u32).min(edge - 1);
    let gz = (fz.floor() as u32).min(edge - 1);
    let (u, v) = (fx - (gx as f32), fz - (gz as f32));
    let at = |ix: u32, iz: u32| heights[(iz * n + ix) as usize];
    let h00 = at(gx, gz);
    let h10 = at(gx + 1, gz);
    let h01 = at(gx, gz + 1);
    let h11 = at(gx + 1, gz + 1);
    let h0 = h00 + (h10 - h00) * u;
    let h1 = h01 + (h11 - h01) * u;
    h0 + (h1 - h0) * v
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flat_map() -> TerrainMap {
        TerrainMap::from_heights(5, 5, vec![2.0; 25], 40.0, 1.0, 0.0).expect("map")
    }

    fn terrain_of(map: &TerrainMap, grid: u32) -> Terrain {
        let heightfield = map.to_heightfield();
        Terrain::new(
            &heightfield,
            map.world_width(),
            map.height_scale(),
            map.height_offset(),
            CdlodConfig::with_grid_size(grid),
            0,
            crate::TerrainLayers::default(),
        )
        .expect("terrain")
    }

    #[test]
    fn kib_terrain_live_revisions_desktop_verylow_back_matches_cpu_query() {
        let map = flat_map();
        let mut cooked = TerrainTierMesh::plan(&map, 0, 1080, 1, 0).expect("desktop cooked");
        let live = TerrainTierMesh::plan(&map, 0, 1080, 1, 0).expect("desktop live");
        assert_eq!(cooked.grid_size(), live.grid_size());
        assert_eq!(cooked.positions(), live.positions());
        assert_eq!(cooked.grid_size(), 32, "desktop 1080 is 32 cells");
        let desktop_positions = cooked.positions().to_vec();
        let published = TerrainCpuQuery::publish(&cooked);
        assert_eq!(published.grid_size(), cooked.grid_size());
        assert_eq!(published.positions(), cooked.positions());

        cooked.rebuild(&map, 0, 240).expect("very low");
        let very_low = crate::gpu::shared_grid_for_render_height(240);
        assert_eq!(very_low, 8);
        assert_eq!(cooked.grid_size(), very_low, "VeryLow rebuilds the cooked mesh");
        let live_low = TerrainTierMesh::plan(&map, 0, 240, 2, 0).expect("very low live");
        assert_eq!(cooked.grid_size(), live_low.grid_size());
        assert_eq!(cooked.positions(), live_low.positions());
        let low_query = TerrainCpuQuery::publish(&cooked);
        assert_eq!(low_query.grid_size(), cooked.grid_size());
        assert_eq!(low_query.positions(), cooked.positions());

        cooked.rebuild(&map, 0, 1080).expect("back to desktop");
        assert_eq!(cooked.grid_size(), 32, "desktop again");
        assert_eq!(cooked.positions(), desktop_positions.as_slice());
        let restored = TerrainCpuQuery::publish(&cooked);
        assert_eq!(restored.positions(), cooked.positions());
    }

    #[test]
    fn kib_terrain_live_revisions_raised_grid_hits_displayed_surface_stale_refuses() {
        let map = flat_map();
        let mut mesh = TerrainTierMesh::plan_with_grid(&map, 0, 4, 1, 0).expect("component grid");
        assert_eq!(mesh.grid_size(), 4);
        assert!(
            (mesh.span() - 40.0).abs() < 1.0e-3,
            "unraised span {}",
            mesh.span()
        );
        let stale = TerrainCpuQuery::publish(&mesh);
        assert!(
            matches!(stale.answer(&mesh, 25.0, 0.0), TerrainQueryAnswer::Miss),
            "x=25 is outside the unraised frame"
        );

        mesh.rebuild(&map, 0, 240).expect("raise to VeryLow grid");
        assert_eq!(mesh.grid_size(), 8, "raised grid");
        assert!(mesh.span() > 40.0, "raised frame stretches past the map");
        assert!(
            matches!(stale.answer(&mesh, 25.0, 0.0), TerrainQueryAnswer::Refused),
            "a query from before the raise refuses"
        );
        let live = TerrainCpuQuery::publish(&mesh);
        assert!(
            matches!(live.answer(&mesh, 25.0, 0.0), TerrainQueryAnswer::Hit { .. }),
            "the published query hits the displayed frame at x=25"
        );
        assert_eq!(live.grid_size(), mesh.grid_size());
        assert_eq!(live.positions(), mesh.positions());

        let mut terrain = terrain_of(&map, 4);
        let before = QuadtreeFrame::draw(&terrain.map, terrain.root_level, terrain.cdlod.grid_size);
        assert!((before.span() - 40.0).abs() < 1.0e-3);
        terrain
            .apply_published_mesh(&mesh)
            .expect("publish onto the component");
        let after = QuadtreeFrame::draw(&terrain.map, terrain.root_level, terrain.cdlod.grid_size);
        assert_eq!(after.span(), mesh.span());
        assert_eq!(terrain.cdlod.grid_size, mesh.grid_size());
        assert_eq!(terrain.root_level, mesh.root_level());
    }

    #[test]
    fn kib_terrain_live_revisions_height_edit_hits_new_surface_stale_refuses() {
        let mut map = flat_map();
        let mut mesh = TerrainTierMesh::plan_with_grid(&map, 0, 4, 1, 1).expect("mesh");
        let corner = mesh.positions()[12];
        assert!(corner[0].abs() < 1.0e-3 && corner[1].abs() < 1.0e-3, "{corner:?}");
        assert!((mesh.heights()[12] - 2.0).abs() < 1.0e-3);
        let stale = TerrainCpuQuery::publish(&mesh);
        map.set_height(12, 9.0);
        mesh.note_height_edit(&map);
        assert!(
            matches!(stale.answer(&mesh, 0.0, 0.0), TerrainQueryAnswer::Refused),
            "the query from before the edit refuses"
        );
        let live = TerrainCpuQuery::publish(&mesh);
        match live.answer(&mesh, 0.0, 0.0) {
            TerrainQueryAnswer::Hit { position } => {
                assert!(
                    (position[1] - 9.0).abs() < 1.0e-3,
                    "displayed height {position:?}"
                );
            }
            other => panic!("the republished query hits the edited surface: {other:?}"),
        }
    }

    /// The height ranges culling and selection read follow an edit with the vertices.
    #[test]
    fn a_height_edit_refreshes_the_node_ranges() {
        let mut map = flat_map();
        let mut mesh = TerrainTierMesh::plan_with_grid(&map, 0, 4, 1, 1).expect("mesh");
        map.set_height(12, 9.0);
        mesh.note_height_edit(&map);
        let fresh = TerrainTierMesh::plan_with_grid(&map, 0, 4, 1, 1).expect("mesh");
        let root = QuadNode::root(mesh.root_level());
        assert_eq!(
            mesh.pyramid().node_min_max(root),
            fresh.pyramid().node_min_max(root)
        );
        assert!(mesh.pyramid().node_min_max(root)[1] >= 9.0);
    }
}
