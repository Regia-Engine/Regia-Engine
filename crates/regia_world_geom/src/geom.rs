// SPDX-License-Identifier: MPL-2.0
//! `WorldGeom`: the cooked, immutable world geometry of one map, loaded from the canonical section
//! of a cooked `<map>.meshlayers` file (spec 121 § 5.1, § 5.2).
//!
//! This module is the load half: the decode, the checks, the `content_hash` the match
//! handshake compares, the settings, and the canonical triangles converted once to `f32` metres
//! with the pinned `mm_to_m`. The query index and the queries (`support`, `surface_at`, the wall
//! push, segments) are in `query`, on this same type.

use crate::cooked::{
    CookedTriangle, CountBodyCheck, GeomLoadError, TriKind, WorldGeomCooked, check_header_copies,
    check_section_version, decode_section, split_file_ref,
};
use crate::settings::GeomSettings;
use crate::units::mm_to_m;

/// A triangle reference: the layer and the triangle's index in that layer's canonical (source)
/// order. Total order = candidate order. The cooked tile is not part of it, so no answer depends on
/// the tiling (partner sign-off E3).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TriRef {
    /// The layer.
    pub layer: u16,
    /// The triangle's index in the layer's canonical order.
    pub triangle: u32,
}

/// One canonical triangle at run time: `f32` world metres, converted once at load.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GeomTriangle {
    /// The vertices `[x, y, z]`, metres.
    pub v: [[f32; 3]; 3],
    /// Its reference.
    pub tri: TriRef,
    /// Floor, roof, wall or blocker.
    pub kind: TriKind,
    /// `cooked::TRI_FLAG_*` bits.
    pub flags: u8,
    /// Its section.
    pub section: Option<u16>,
    /// Footstep material slot.
    pub material: u16,
}

impl GeomTriangle {
    fn from_cooked(origin: [i32; 2], t: &CookedTriangle) -> Self {
        let v = t.v.map(|p| {
            [
                mm_to_m(origin[0], p[0]),
                mm_to_m(0, p[1]),
                mm_to_m(origin[1], p[2]),
            ]
        });
        Self {
            v,
            tri: TriRef {
                layer: t.layer,
                triangle: t.index,
            },
            kind: t.kind,
            flags: t.flags,
            section: t.section,
            material: t.material,
        }
    }
}

/// The cooked, immutable world geometry of one map. Built by [`WorldGeom::from_cooked`]; shared
/// between threads (`Send + Sync`); never mutated after load.
#[derive(Clone, Debug)]
pub struct WorldGeom {
    cooked: WorldGeomCooked,
    content_hash: [u8; 32],
    /// Packed support pages (ADR-10407). A version 3 load copies them. A version 1 or 2 load
    /// builds them with the cook's builder, then hashes the migrated version 3 section.
    pub(crate) pages: crate::pages::PackedPages,
    #[cfg(feature = "stage_b")]
    pub(crate) query_index: crate::query_index::QueryIndex,
    #[cfg(feature = "stage_b")]
    pub(crate) height_pyramid: crate::query_pyramid::HeightPyramid,
    /// The segment and disc-push tables (plan row W-11, ADR-8815).
    #[cfg(feature = "stage_b")]
    pub(crate) seg_index: crate::query_seg_index::SegIndex,
}

impl WorldGeom {
    /// Decodes the canonical section of a cooked `<map>.meshlayers` file. The header is read only to
    /// refuse a newer file and to check its copies; the presentation section is never decoded and
    /// no section is copied. A version 1 (v0.6.0) file loads through the migration step
    /// (`cooked::migrate_canonical`; slower, same answers and the same `content_hash` as the map
    /// cooked at the current version). Allocates; load time only.
    ///
    /// # Errors
    ///
    /// [`GeomLoadError`]: `geom_newer_version` for a newer file or canonical section,
    /// `geom_corrupt`, `geom_extent_too_large`.
    pub fn from_cooked(bytes: &[u8]) -> Result<WorldGeom, GeomLoadError> {
        Self::from_cooked_with(bytes, CountBodyCheck::AtLoad)
    }

    /// [`WorldGeom::from_cooked`] with the count-body check at the caller's choice (ADR-8816).
    /// With [`CountBodyCheck::Deferred`] the load leaves out the hashes of the count body (about a
    /// third of a 2.56 km map's load); the caller then owes `cooked::check_count_body` on the
    /// file's canonical section (`cooked::split_file_ref`) before the map joins a match.
    ///
    /// # Errors
    ///
    /// As [`WorldGeom::from_cooked`].
    pub fn from_cooked_with(bytes: &[u8], check: CountBodyCheck) -> Result<WorldGeom, GeomLoadError> {
        let parts = split_file_ref(bytes)?;
        check_section_version(&parts.header, parts.canonical)?;
        let geom = Self::from_canonical_bytes_with(parts.canonical, check)?;
        check_header_copies(&parts.header, &geom.cooked)?;
        Ok(geom)
    }

    /// Builds from the canonical section's bytes alone (what a headless server reads).
    ///
    /// # Errors
    ///
    /// As [`WorldGeom::from_cooked`].
    pub fn from_canonical_bytes(bytes: &[u8]) -> Result<WorldGeom, GeomLoadError> {
        Self::from_canonical_bytes_with(bytes, CountBodyCheck::AtLoad)
    }

    /// [`WorldGeom::from_canonical_bytes`] with the count-body check at the caller's choice
    /// (ADR-8816): see [`WorldGeom::from_cooked_with`]. The geometry, the answers and
    /// `content_hash` are the same either way.
    ///
    /// # Errors
    ///
    /// As [`WorldGeom::from_cooked`].
    pub fn from_canonical_bytes_with(
        bytes: &[u8],
        check: CountBodyCheck,
    ) -> Result<WorldGeom, GeomLoadError> {
        let _span = tracing::info_span!("world_geom_load", bytes = bytes.len()).entered();
        // One pass over the count body: each block is checked against its hash and copied, already
        // without the borders the run time does not keep (ADR-8246 R7, ADR-8816). The section is
        // checked once, inside the decode.
        let (cooked, content_hash, folds, pages) = decode_section(bytes, true, check)?;
        // One triangle store: the canonical millimetre tiles. The query index names each triangle
        // as `tile << 16 | local` in `(layer, index)` order (ADR-8246 R7). The f32 form is built
        // per candidate, not kept beside the cooked copy.
        #[cfg(feature = "stage_b")]
        let (query_index, seg_index) = {
            let (triangles, ids) = query_triangles(&cooked)?;
            let query_index = crate::query_index::QueryIndex::build(&triangles, &ids, &cooked.settings)?;
            let seg_index = crate::query_seg_index::SegIndex::build(&triangles, &ids, &cooked)?;
            (query_index, seg_index)
        };
        #[cfg(feature = "stage_b")]
        let height_pyramid = crate::query_pyramid::HeightPyramid::build(&cooked, folds.as_deref());
        #[cfg(not(feature = "stage_b"))]
        drop(folds);
        Ok(WorldGeom {
            cooked,
            content_hash,
            pages,
            #[cfg(feature = "stage_b")]
            query_index,
            #[cfg(feature = "stage_b")]
            height_pyramid,
            #[cfg(feature = "stage_b")]
            seg_index,
        })
    }

    /// The BLAKE3 hash of the canonical section's hashed prefix exactly as stored, its version
    /// field first: what the match handshake compares. The prefix holds the hashes of the count
    /// body, which the load checked (or the caller owes, after a [`CountBodyCheck::Deferred`]
    /// load), so it covers every byte a query, an edit, a blocker flip or a fresh state reads (E6;
    /// ADR-8084, ADR-8816).
    #[must_use]
    pub fn content_hash(&self) -> [u8; 32] {
        self.content_hash
    }

    /// The settings cooked into the file.
    #[must_use]
    pub fn settings(&self) -> &GeomSettings {
        &self.cooked.settings
    }

    /// The cooked sections, in id order (spec 121 § 5.6).
    #[must_use]
    pub fn sections(&self) -> &[crate::cooked::CookedSection] {
        &self.cooked.sections
    }

    /// The cooked portals, in id order (spec 121 § 5.6).
    #[must_use]
    pub fn portals(&self) -> &[crate::cooked::CookedPortal] {
        &self.cooked.portals
    }

    /// The section zones, one per section in section order (spec 121 § 5.6).
    #[must_use]
    pub fn zones(&self) -> &[crate::cooked::CookedZone] {
        &self.cooked.zones
    }

    /// The cooked blocker plugs, in id order (spec 121 § 5.7).
    #[must_use]
    pub fn blockers(&self) -> &[crate::cooked::CookedPlug] {
        &self.cooked.plugs
    }

    /// The canonical section as decoded.
    #[must_use]
    pub fn cooked(&self) -> &WorldGeomCooked {
        &self.cooked
    }

    /// Every canonical triangle in `TriRef` order, in `f32` metres.
    ///
    /// This builds a fresh vec for tools and tests. The sim path uses [`WorldGeom::tri`] and does
    /// not allocate.
    #[must_use]
    pub fn triangles(&self) -> Vec<GeomTriangle> {
        self.cooked
            .triangles_sorted()
            .iter()
            .map(|(origin, tri)| GeomTriangle::from_cooked(*origin, tri))
            .collect()
    }

    /// The triangle named by a query-index id (`tile << 16 | local`), in `f32` metres.
    #[must_use]
    pub fn tri(&self, id: u32) -> GeomTriangle {
        let tile = &self.cooked.tiles[(id >> 16) as usize];
        GeomTriangle::from_cooked(tile.origin_mm, &tile.triangles[(id & 0xffff) as usize])
    }

    /// Checked lookup for [`WorldGeom::tri`], returning `None` if `id` is out of range.
    #[must_use]
    pub fn tri_checked(&self, id: u32) -> Option<GeomTriangle> {
        let tile = self.cooked.tiles.get((id >> 16) as usize)?;
        let raw = tile.triangles.get((id & 0xffff) as usize)?;
        Some(GeomTriangle::from_cooked(tile.origin_mm, raw))
    }

    /// Pieces of [`WorldGeom::resident_bytes`], in order: lattice counts, cooked triangles,
    /// runtime triangle mirror (always zero; f32 triangles are rebuilt per candidate), query
    /// index (with the segment tables of ADR-8815; the column directory included), height pyramid,
    /// ground axis (always zero; ADR-10448 reads the lattice instead of `GroundCoordinates`).
    #[must_use]
    pub fn resident_parts(&self) -> [u64; 6] {
        use std::mem::size_of;
        let c = &self.cooked;
        let counts = c
            .ground_counts
            .iter()
            .map(|b| b.capacity() * size_of::<u16>())
            .sum::<usize>() as u64;
        let cooked_tris = c
            .tiles
            .iter()
            .map(|t| t.triangles.capacity() * size_of::<CookedTriangle>())
            .sum::<usize>() as u64;
        let runtime = 0u64;
        #[cfg(feature = "stage_b")]
        let (index, pyramid, axis) = {
            let q = self.query_table_bytes();
            (
                q.query_index + q.column_directory + q.segment_tables,
                q.height_pyramid,
                0u64,
            )
        };
        #[cfg(not(feature = "stage_b"))]
        let (index, pyramid, axis) = (0, 0, 0);
        [counts, cooked_tris, runtime, index, pyramid, axis]
    }

    /// Diagnostics: the segment tables' sizes (boxes, directory, cells, entries, skew walls, axis,
    /// plain bits, tile starts; bytes) and the largest wall reach factors.
    #[cfg(all(feature = "stage_b", any(test, feature = "stats")))]
    #[must_use]
    pub fn segment_table_parts(&self) -> ([usize; 8], [f32; 2]) {
        (self.seg_index.part_bytes(), self.seg_index.wall_reach())
    }

    /// Resident bytes of the geometry and the lattice (for the memory budget and
    /// `terrain.bake_report`).
    #[must_use]
    pub fn resident_bytes(&self) -> u64 {
        use std::mem::size_of;
        let c = &self.cooked;
        let tris = c
            .tiles
            .iter()
            .map(|t| t.triangles.capacity() * size_of::<CookedTriangle>())
            .sum::<usize>();
        let counts: usize = c
            .ground_counts
            .iter()
            .map(|b| b.capacity() * size_of::<u16>())
            .sum();
        let overrides = (c.hanging_overrides.capacity() + c.ring_pins.capacity())
            * size_of::<crate::cooked::VertexHeightMm>();
        let cuts: usize = c
            .cut_bitmaps
            .iter()
            .map(|b| b.bits.capacity() * size_of::<u64>())
            .sum();
        let bytes = (size_of::<Self>() + tris + counts + overrides + cuts + c.tile_levels.capacity()) as u64
            + self.pages.heap_bytes();
        #[cfg(feature = "stage_b")]
        let bytes = bytes + self.query_table_bytes().total();
        bytes
    }
}

fn geom_tri_aabb(v: [[f32; 3]; 3]) -> ([f32; 3], [f32; 3]) {
    use regia_detsim::float::{det_max, det_min};
    let lo = [
        det_min(det_min(v[0][0], v[1][0]), v[2][0]),
        det_min(det_min(v[0][1], v[1][1]), v[2][1]),
        det_min(det_min(v[0][2], v[1][2]), v[2][2]),
    ];
    let hi = [
        det_max(det_max(v[0][0], v[1][0]), v[2][0]),
        det_max(det_max(v[0][1], v[1][1]), v[2][1]),
        det_max(det_max(v[0][2], v[1][2]), v[2][2]),
    ];
    (lo, hi)
}

fn geom_tri_to_source(id: u32, t: &GeomTriangle) -> regia_phys_core::geom::tri_source::SourceTriangle {
    use regia_phys_core::geom::tri_source::SourceTriangle;
    use regia_phys_core::linalg::Vec3;
    SourceTriangle {
        id,
        vertices: [
            Vec3::new(t.v[0][0], t.v[0][1], t.v[0][2]),
            Vec3::new(t.v[1][0], t.v[1][1], t.v[1][2]),
            Vec3::new(t.v[2][0], t.v[2][1], t.v[2][2]),
        ],
        edge_flags: 0,
        material: (t.material & 0xff) as u8,
    }
}

impl regia_phys_core::geom::tri_index::TriIndex for WorldGeom {
    /// Candidate packed triangle ids (`tile << 16 | local`, as consumed by [`WorldGeom::tri`])
    /// whose AABB overlaps `[lo, hi]`, in pinned ascending packed-id order.
    fn query_box(&self, lo: [f32; 3], hi: [f32; 3], out: &mut Vec<u32>) {
        use regia_phys_core::geom::tri_index::aabb_overlaps;

        out.clear();
        if lo[0] > hi[0]
            || lo[1] > hi[1]
            || lo[2] > hi[2]
            || lo.iter().any(|v| v.is_nan())
            || hi.iter().any(|v| v.is_nan())
        {
            return;
        }
        #[cfg(feature = "stage_b")]
        {
            let cell = self.query_index.columns.cell;
            if cell > 0.0 && lo[0].is_finite() && hi[0].is_finite() && lo[2].is_finite() && hi[2].is_finite()
            {
                let x0 = (lo[0] / cell).floor() as i32;
                let x1 = (hi[0] / cell).floor() as i32;
                let z0 = (lo[2] / cell).floor() as i32;
                let z1 = (hi[2] / cell).floor() as i32;
                let span_x = i64::from(x1) - i64::from(x0) + 1;
                let span_z = i64::from(z1) - i64::from(z0) + 1;
                if span_x > 0 && span_z > 0 && span_x * span_z <= 4096 {
                    for grid in [&self.query_index.columns, &self.query_index.walls] {
                        for cz in z0..=z1 {
                            for cx in x0..=x1 {
                                for &id in grid.cell_at([cx, cz]) {
                                    let tri = self.tri(id);
                                    let (t_lo, t_hi) = geom_tri_aabb(tri.v);
                                    if aabb_overlaps(t_lo, t_hi, lo, hi) {
                                        out.push(id);
                                    }
                                }
                            }
                        }
                    }
                    out.sort_unstable();
                    out.dedup();
                    return;
                }
            }
        }
        for (tile_i, tile) in self.cooked.tiles.iter().enumerate() {
            for (local, raw) in tile.triangles.iter().enumerate() {
                let tri = GeomTriangle::from_cooked(tile.origin_mm, raw);
                let (t_lo, t_hi) = geom_tri_aabb(tri.v);
                if aabb_overlaps(t_lo, t_hi, lo, hi) {
                    out.push(((tile_i as u32) << 16) | (local as u32));
                }
            }
        }
    }
}

impl regia_phys_core::geom::tri_source::TriangleSource for WorldGeom {
    /// Visits canonical cave/tunnel triangles overlapping `aabb` in ascending packed-id order.
    fn visit_overlaps(
        &self,
        aabb: regia_phys_core::linalg::Aabb,
        visit: &mut dyn FnMut(regia_phys_core::geom::tri_source::SourceTriangle) -> bool,
    ) {
        use regia_phys_core::geom::tri_index::TriIndex;
        use regia_phys_core::geom::tri_source::aabb_overlaps_triangle;

        let mut ids = Vec::new();
        self.query_box(
            [aabb.lower.x, aabb.lower.y, aabb.lower.z],
            [aabb.upper.x, aabb.upper.y, aabb.upper.z],
            &mut ids,
        );
        for id in ids {
            let tri = self.tri(id);
            let src = geom_tri_to_source(id, &tri);
            if aabb_overlaps_triangle(aabb, src.vertices) && !visit(src) {
                return;
            }
        }
    }

    fn triangle_by_id(&self, id: u32) -> Option<regia_phys_core::geom::tri_source::SourceTriangle> {
        let tri = self.tri_checked(id)?;
        Some(geom_tri_to_source(id, &tri))
    }

    fn bounds(&self) -> regia_phys_core::linalg::Aabb {
        use regia_detsim::float::{det_max, det_min};
        use regia_phys_core::linalg::{Aabb, Vec3};

        let mut lo = [f32::MAX; 3];
        let mut hi = [f32::MIN; 3];
        let mut any = false;
        for tile in &self.cooked.tiles {
            for raw in &tile.triangles {
                let tri = GeomTriangle::from_cooked(tile.origin_mm, raw);
                let (t_lo, t_hi) = geom_tri_aabb(tri.v);
                for k in 0..3 {
                    lo[k] = det_min(lo[k], t_lo[k]);
                    hi[k] = det_max(hi[k], t_hi[k]);
                }
                any = true;
            }
        }
        if !any {
            return Aabb {
                lower: Vec3::ZERO,
                upper: Vec3::ZERO,
            };
        }
        Aabb {
            lower: Vec3::new(lo[0], lo[1], lo[2]),
            upper: Vec3::new(hi[0], hi[1], hi[2]),
        }
    }
}

/// Triangles in `TriRef` order and their packed ids, the lists [`QueryIndex`] and [`SegIndex`] share.
#[cfg(feature = "stage_b")]
pub(crate) fn query_triangles(
    cooked: &WorldGeomCooked,
) -> Result<(Vec<GeomTriangle>, Vec<u32>), GeomLoadError> {
    let mut order = Vec::new();
    for (tile_i, tile) in cooked.tiles.iter().enumerate() {
        for (local, tri) in tile.triangles.iter().enumerate() {
            if tile_i > u16::MAX as usize || local > u16::MAX as usize {
                return Err(GeomLoadError::Corrupt(
                    "a cooked tile has more triangles than the query locator holds".into(),
                ));
            }
            let id = ((tile_i as u32) << 16) | (local as u32);
            if id == u32::MAX {
                return Err(GeomLoadError::Corrupt(
                    "a packed triangle id collides with the ground sentinel".into(),
                ));
            }
            order.push((tri.layer, tri.index, id));
        }
    }
    order.sort_by_key(|row| (row.0, row.1));
    let ids: Vec<u32> = order.iter().map(|row| row.2).collect();
    let triangles: Vec<GeomTriangle> = order
        .iter()
        .map(|row| {
            let tile_i = (row.2 >> 16) as usize;
            let local = (row.2 & 0xffff) as usize;
            let tile = &cooked.tiles[tile_i];
            GeomTriangle::from_cooked(tile.origin_mm, &tile.triangles[local])
        })
        .collect();
    Ok((triangles, ids))
}

/// Resident bytes of the query tables a load builds beside the cooked section (feature `stage_b`,
/// spec 121 § 11, ADR-16111). The loaded [`WorldGeom::query_table_bytes`] and the cook's
/// [`QueryTableBytes::of_cooked`] read the same table sizes through one function, so the sim-ground
/// estimate counts each table as the run time holds it. The ground-coordinate axis is not a table
/// here: the load does not keep it (ADR-10448).
#[cfg(feature = "stage_b")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct QueryTableBytes {
    /// The query index: column lists, wall lists and the canonical-rank table.
    pub query_index: u64,
    /// The fine column directory and its box table (ADR-8817), held by the query index.
    pub column_directory: u64,
    /// The segment and disc-push tables (ADR-8815).
    pub segment_tables: u64,
    /// The per-tile height pyramid.
    pub height_pyramid: u64,
}

#[cfg(feature = "stage_b")]
impl QueryTableBytes {
    /// The sum of the four tables.
    #[must_use]
    pub fn total(&self) -> u64 {
        self.query_index + self.column_directory + self.segment_tables + self.height_pyramid
    }

    /// The table sizes a load of `cooked` would hold: the same builders on the same triangle
    /// list, run at cook time. The pyramid is built without the decoder's per-tile folds, which
    /// change the build's speed but not the tables (`decoder_folds_build_the_same_pyramid`).
    ///
    /// # Errors
    ///
    /// The error the load returns for the same section when a table does not build.
    pub fn of_cooked(cooked: &WorldGeomCooked) -> Result<Self, GeomLoadError> {
        let (triangles, ids) = query_triangles(cooked)?;
        let index = crate::query_index::QueryIndex::build(&triangles, &ids, &cooked.settings)?;
        let seg = crate::query_seg_index::SegIndex::build(&triangles, &ids, cooked)?;
        let pyramid = crate::query_pyramid::HeightPyramid::build(cooked, None);
        Ok(Self::of_tables(&index, &seg, &pyramid))
    }

    /// The one size function both sides use.
    pub(crate) fn of_tables(
        index: &crate::query_index::QueryIndex,
        seg: &crate::query_seg_index::SegIndex,
        pyramid: &crate::query_pyramid::HeightPyramid,
    ) -> Self {
        let directory = index.fine.resident_bytes();
        Self {
            query_index: (index.resident_bytes() - directory) as u64,
            column_directory: directory as u64,
            segment_tables: seg.resident_bytes() as u64,
            height_pyramid: pyramid.resident_bytes() as u64,
        }
    }
}

#[cfg(feature = "stage_b")]
impl WorldGeom {
    /// Resident bytes of the query tables this load holds, table by table. Their
    /// [`QueryTableBytes::total`] is the query part of [`WorldGeom::resident_bytes`].
    #[must_use]
    pub fn query_table_bytes(&self) -> QueryTableBytes {
        QueryTableBytes::of_tables(&self.query_index, &self.seg_index, &self.height_pyramid)
    }
}
