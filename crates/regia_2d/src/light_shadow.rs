// SPDX-License-Identifier: MPL-2.0
//! 2D hard shadows via polar shadow rows and 16×16-cell tile occlusion chunks
//! (spec 86 § 16.3, § 16.6).
//!
//! Occluder sources:
//! - [`Occluder2d`] components (transformed into world space, closed or open, `self_lit` and
//!   `layers` respected).
//! - Tiles whose per-tile data holds `regia.occlusion_polygons` on visible tile layers whose
//!   `regia.casts_shadows` property is not `false`. Tile segments are cached per 16×16-cell chunk
//!   keyed by `(map, chunk)`, merged across adjacent tiles, and rebuilt only on load or edit
//!   (span `sprite2d.occluders_rebuild`).
//!
//! Each shadowed light receives one row (`SHADOW_RES = 512` columns over 2π) in a polar shadow
//! texture (`R16Float`, or `R32Float` when 16-bit float render targets are unavailable).

use std::collections::{BTreeMap, BTreeSet};
use std::f32::consts::{PI, TAU};

use bytemuck::{Pod, Zeroable};
use regia_app::prelude::*;
use regia_core::math::{Affine3A, Vec2, Vec3};
use regia_scene::{GlobalTransform, Transform};

use crate::camera::Rect2;
use crate::light::{GpuLight, Occluder2d};
use crate::sprite::LoadedTileMap;
use crate::tile_data::{layer_casts_shadows, tile_occlusion_polygons};
use crate::tilemap::{MapLayer, TileFlags, TileMapAsset, split_gid};

/// Angular columns per shadowed light row over `[-pi, pi]` (spec 86 § 16.3).
pub const SHADOW_RES: u32 = 512;

/// Tile cells per side of one cached tile-occluder chunk (spec 86 § 16.3).
pub const OCCLUDER_CHUNK_SIZE: u32 = 16;

/// Normalized distance bias added to stored shadow distances (`d_norm <= stored + bias`).
/// Stays above `R16Float` quantization across `[0, 1]` while keeping shadow edges crisp on art
/// pixels.
pub const SHADOW_BIAS: f32 = 0.002;

/// Minimum vertices required in an [`Occluder2d`] polygon (spec 86 § 16.1, § 16.6).
pub const MIN_OCCLUDER_POINTS: usize = 2;

/// Maximum vertices allowed in an [`Occluder2d`] polygon (spec 86 § 16.6).
pub const MAX_OCCLUDER_POINTS: usize = 4_096;

/// Quantization scale (1/1024 world unit) for matching shared and collinear chunk edges.
const EDGE_QUANT: f64 = 1024.0;

/// Why an [`Occluder2d`] polygon was rejected (`occluder_bad_polygon`).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum OccluderPolygonError {
    /// Fewer than [`MIN_OCCLUDER_POINTS`] vertices.
    #[error("occluder polygon needs at least {MIN_OCCLUDER_POINTS} points, found {0}")]
    TooFewPoints(usize),
    /// More than [`MAX_OCCLUDER_POINTS`] vertices.
    #[error("occluder polygon holds at most {MAX_OCCLUDER_POINTS} points, found {0}")]
    TooManyPoints(usize),
    /// A vertex holds a NaN or infinite coordinate.
    #[error("occluder polygon vertex {index} has a non-finite coordinate")]
    NonFinite {
        /// Zero-based vertex index.
        index: usize,
    },
}

/// Validates an [`Occluder2d`] polygon against the spec 86 § 16.6 limits.
///
/// # Errors
/// Returns [`OccluderPolygonError`] when the polygon has fewer than 2 points, more than 4 096
/// points, or any non-finite coordinate.
pub fn validate_occluder_polygon(polygon: &[[f32; 2]]) -> Result<(), OccluderPolygonError> {
    if polygon.len() < MIN_OCCLUDER_POINTS {
        return Err(OccluderPolygonError::TooFewPoints(polygon.len()));
    }
    if polygon.len() > MAX_OCCLUDER_POINTS {
        return Err(OccluderPolygonError::TooManyPoints(polygon.len()));
    }
    for (index, [x, y]) in polygon.iter().enumerate() {
        if !x.is_finite() || !y.is_finite() {
            return Err(OccluderPolygonError::NonFinite { index });
        }
    }
    Ok(())
}

/// Picks the polar shadow texture format from `R16Float`'s reported feature flags.
///
/// Selects `R16Float` when it supports both `RENDER_ATTACHMENT` and `TEXTURE_BINDING`, and falls
/// back to `R32Float` otherwise (spec 86 § 16.3).
#[must_use]
pub fn choose_shadow_format(r16f_features: wgpu::TextureFormatFeatures) -> wgpu::TextureFormat {
    let need = wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING;
    if r16f_features.allowed_usages.contains(need) {
        wgpu::TextureFormat::R16Float
    } else {
        wgpu::TextureFormat::R32Float
    }
}

/// Queries `adapter` for the polar shadow texture format ([`choose_shadow_format`]).
#[must_use]
pub fn shadow_format_for_adapter(adapter: &wgpu::Adapter) -> wgpu::TextureFormat {
    choose_shadow_format(adapter.get_texture_format_features(wgpu::TextureFormat::R16Float))
}

/// One 2D occluder segment in world or map-local space.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OccluderSegment {
    /// Segment start `[x, y]`.
    pub a: [f32; 2],
    /// Segment end `[x, y]`.
    pub b: [f32; 2],
    /// When true, only back-facing edges (relative to a light) cast shadows so pixels inside a
    /// closed `self_lit` polygon remain lit. Expects CCW polygon winding (outward normal right of
    /// `a -> b`).
    pub back_face_only: bool,
    /// Sort-layer mask (`u32::MAX` blocks every layer).
    pub layers: u32,
}

impl OccluderSegment {
    /// Transforms this segment by `affine`. Reverses endpoint order when the 2D transform mirrors
    /// handedness and `back_face_only` is set so CCW winding is preserved.
    #[must_use]
    pub fn transformed(&self, affine: &Affine3A) -> Self {
        let a = transform_xy(affine, self.a);
        let b = transform_xy(affine, self.b);
        let mirrored = affine_mirrors_xy(affine);
        if mirrored && self.back_face_only {
            Self {
                a: b,
                b: a,
                back_face_only: self.back_face_only,
                layers: self.layers,
            }
        } else {
            Self {
                a,
                b,
                back_face_only: self.back_face_only,
                layers: self.layers,
            }
        }
    }
}

/// One occluder segment projected into a shadowed light's polar row (32 bytes, one GPU instance).
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Pod, Zeroable)]
pub struct GpuShadowSegment {
    /// Segment start relative to the light (`a - light_pos`).
    pub p0: [f32; 2],
    /// Segment end relative to the light (`b - light_pos`).
    pub p1: [f32; 2],
    /// Normalized angular span `[u_min, u_max]` in `[0, 1]` over `[-pi, pi]`.
    pub u_range: [f32; 2],
    /// Light radius (strictly positive).
    pub radius: f32,
    /// Target row index in the polar shadow texture (`0..row_count`).
    pub row: u32,
}

/// Converts an [`Occluder2d`] component into world-space [`OccluderSegment`]s.
///
/// # Errors
/// Returns [`OccluderPolygonError`] when `occluder.polygon` fails [`validate_occluder_polygon`].
pub fn occluder_segments(
    occluder: &Occluder2d,
    global: Option<&GlobalTransform>,
    local: Option<&Transform>,
) -> Result<Vec<OccluderSegment>, OccluderPolygonError> {
    validate_occluder_polygon(&occluder.polygon)?;
    let affine = entity_affine(global, local);
    let mut world_pts: Vec<[f32; 2]> = occluder
        .polygon
        .iter()
        .map(|&pt| transform_xy(&affine, pt))
        .collect();
    for (index, [x, y]) in world_pts.iter().enumerate() {
        if !x.is_finite() || !y.is_finite() {
            return Err(OccluderPolygonError::NonFinite { index });
        }
    }
    Ok(polygon_to_segments(
        &mut world_pts,
        occluder.closed,
        occluder.self_lit,
        occluder.layers,
    ))
}

/// Converts world- or map-local-space polygon vertices into [`OccluderSegment`]s.
fn polygon_to_segments(
    pts: &mut [[f32; 2]],
    closed: bool,
    self_lit: bool,
    layers: u32,
) -> Vec<OccluderSegment> {
    if pts.len() < 2 {
        return Vec::new();
    }
    let is_closed_area = closed && pts.len() >= 3;
    let back_face_only = if is_closed_area {
        let area2 = signed_area_2(pts);
        if area2 < 0.0 {
            pts.reverse();
        }
        self_lit && area2.abs() > 1.0e-6
    } else {
        false
    };
    let edge_count = if is_closed_area { pts.len() } else { pts.len() - 1 };
    let mut out = Vec::with_capacity(edge_count);
    for i in 0..edge_count {
        let a = pts[i];
        let b = pts[(i + 1) % pts.len()];
        let dx = b[0] - a[0];
        let dy = b[1] - a[1];
        if dx * dx + dy * dy <= 1.0e-10 {
            continue;
        }
        out.push(OccluderSegment {
            a,
            b,
            back_face_only,
            layers,
        });
    }
    out
}

/// Transforms a tile-pixel occlusion polygon vertex (origin top-left, +Y down) into map-local
/// world coordinates (origin bottom-left, +Y up), applying the cell's Tiled flip bits.
#[must_use]
pub fn transform_tile_point(
    point: [f32; 2],
    tile_size: [f32; 2],
    flags: TileFlags,
    cell_origin: [f64; 2],
) -> [f32; 2] {
    let tw = f64::from(tile_size[0]);
    let th = f64::from(tile_size[1]);
    if tw <= 0.0 || th <= 0.0 {
        return [cell_origin[0] as f32, cell_origin[1] as f32];
    }
    let mut u = f64::from(point[0]) / tw;
    let mut v = f64::from(point[1]) / th;
    if flags.diagonal {
        std::mem::swap(&mut u, &mut v);
    }
    if flags.flip_x {
        u = 1.0 - u;
    }
    if flags.flip_y {
        v = 1.0 - v;
    }
    let wx = cell_origin[0] + u * tw;
    let wy = cell_origin[1] + (1.0 - v) * th;
    [wx as f32, wy as f32]
}

type PtKey = (i64, i64);

fn pt_key(p: [f32; 2]) -> PtKey {
    (
        (f64::from(p[0]) * EDGE_QUANT).round() as i64,
        (f64::from(p[1]) * EDGE_QUANT).round() as i64,
    )
}

/// Cancels opposite shared edges between adjacent polygons and merges consecutive collinear edges
/// into longer segments, in deterministic order.
#[must_use]
pub fn merge_segments(segments: Vec<OccluderSegment>) -> Vec<OccluderSegment> {
    // Step 1: cancel exact opposite shared edges `(a -> b)` and `(b -> a)` that share flags/layers.
    let mut directed: BTreeMap<(PtKey, PtKey, bool, u32), Vec<OccluderSegment>> = BTreeMap::new();
    for seg in segments {
        let ka = pt_key(seg.a);
        let kb = pt_key(seg.b);
        if ka == kb {
            continue;
        }
        let rev_key = (kb, ka, seg.back_face_only, seg.layers);
        if let Some(list) = directed.get_mut(&rev_key)
            && !list.is_empty()
        {
            list.pop();
            if list.is_empty() {
                directed.remove(&rev_key);
            }
            continue;
        }
        directed
            .entry((ka, kb, seg.back_face_only, seg.layers))
            .or_default()
            .push(seg);
    }
    let mut remaining: Vec<OccluderSegment> = directed.into_values().flatten().collect();
    if remaining.len() < 2 {
        sort_segments(&mut remaining);
        return remaining;
    }

    // Step 2: merge collinear chains at degree-1-in / degree-1-out vertices per `(back_face_only, layers)`.
    let mut groups: BTreeMap<(bool, u32), Vec<OccluderSegment>> = BTreeMap::new();
    for seg in remaining {
        groups
            .entry((seg.back_face_only, seg.layers))
            .or_default()
            .push(seg);
    }
    let mut merged = Vec::new();
    for ((back_face_only, layers), group) in groups {
        merge_collinear_group(group, back_face_only, layers, &mut merged);
    }
    sort_segments(&mut merged);
    merged
}

fn merge_collinear_group(
    mut segs: Vec<OccluderSegment>,
    back_face_only: bool,
    layers: u32,
    out: &mut Vec<OccluderSegment>,
) {
    let n = segs.len();
    let mut out_edges: BTreeMap<PtKey, Vec<usize>> = BTreeMap::new();
    let mut in_edges: BTreeMap<PtKey, Vec<usize>> = BTreeMap::new();
    for (idx, seg) in segs.iter().enumerate() {
        out_edges.entry(pt_key(seg.a)).or_default().push(idx);
        in_edges.entry(pt_key(seg.b)).or_default().push(idx);
    }
    let mut alive = vec![true; n];
    // Repeatedly extend each alive segment forward while its end vertex has degree (1 in, 1 out)
    // and the next segment continues in the same direction.
    for i in 0..n {
        if !alive[i] {
            continue;
        }
        loop {
            let end_key = pt_key(segs[i].b);
            let Some(outs) = out_edges.get(&end_key) else {
                break;
            };
            let Some(ins) = in_edges.get(&end_key) else {
                break;
            };
            if outs.len() != 1 || ins.len() != 1 {
                break;
            }
            let next = outs[0];
            if next == i || !alive[next] {
                break;
            }
            if !collinear_same_dir(segs[i].a, segs[i].b, segs[next].b) {
                break;
            }
            segs[i].b = segs[next].b;
            alive[next] = false;
            let new_end = pt_key(segs[i].b);
            if let Some(in_list) = in_edges.get_mut(&new_end) {
                for slot in in_list.iter_mut() {
                    if *slot == next {
                        *slot = i;
                    }
                }
            }
        }
    }
    for (i, seg) in segs.into_iter().enumerate() {
        if alive[i] {
            out.push(OccluderSegment {
                a: seg.a,
                b: seg.b,
                back_face_only,
                layers,
            });
        }
    }
}

fn collinear_same_dir(a: [f32; 2], b: [f32; 2], c: [f32; 2]) -> bool {
    let d1x = f64::from(b[0]) - f64::from(a[0]);
    let d1y = f64::from(b[1]) - f64::from(a[1]);
    let d2x = f64::from(c[0]) - f64::from(b[0]);
    let d2y = f64::from(c[1]) - f64::from(b[1]);
    let l1 = (d1x * d1x + d1y * d1y).sqrt();
    let l2 = (d2x * d2x + d2y * d2y).sqrt();
    if l1 <= 1.0e-7 || l2 <= 1.0e-7 {
        return false;
    }
    let cross = (d1x * d2y - d1y * d2x).abs();
    let dot = d1x * d2x + d1y * d2y;
    dot > 0.0 && cross <= 1.0e-4 * l1 * l2
}

fn sort_segments(segments: &mut [OccluderSegment]) {
    segments.sort_by(|lhs, rhs| {
        lhs.a[0]
            .total_cmp(&rhs.a[0])
            .then_with(|| lhs.a[1].total_cmp(&rhs.a[1]))
            .then_with(|| lhs.b[0].total_cmp(&rhs.b[0]))
            .then_with(|| lhs.b[1].total_cmp(&rhs.b[1]))
            .then_with(|| lhs.back_face_only.cmp(&rhs.back_face_only))
            .then_with(|| lhs.layers.cmp(&rhs.layers))
    });
}

/// Cached map-local occluder segments for one 16×16-cell tilemap chunk.
#[derive(Clone, Debug, PartialEq)]
pub struct TileOccluderChunk {
    /// Chunk coordinate `[cx, cy]`, covering cells `cx*16..(cx+1)*16` and `cy*16..(cy+1)*16`.
    pub chunk: [u32; 2],
    /// Map-local bounding box of all segments in this chunk (`None` when empty).
    pub bounds: Option<Rect2>,
    /// Merged occluder segments in map-local world space (+Y up).
    pub segments: Vec<OccluderSegment>,
    fingerprint: u64,
}

#[derive(Debug)]
struct CachedMapOccluders {
    asset_revision: u64,
    map_ptr: usize,
    width: u32,
    height: u32,
    tileset_fingerprint: u64,
    chunks: BTreeMap<[u32; 2], TileOccluderChunk>,
}

/// Resource caching 16×16-cell tile occlusion chunks per loaded tilemap (spec 86 § 16.3).
///
/// Chunks are built once on load and rebuilt incrementally on tile edits, never per frame.
#[derive(Resource, Default, Debug)]
pub struct OccluderCache {
    maps: BTreeMap<String, CachedMapOccluders>,
    dirty_chunks: BTreeMap<String, BTreeSet<[u32; 2]>>,
    dirty_maps: BTreeSet<String>,
    rebuilds: u64,
    last_frame_rebuilds: u64,
}

impl OccluderCache {
    /// Marks the 16×16 chunk holding cell `(x, y)` of `map` for rebuild on the next sync.
    pub fn mark_tile_dirty(&mut self, map: &str, x: u32, y: u32) {
        self.dirty_chunks
            .entry(map.to_owned())
            .or_default()
            .insert([x / OCCLUDER_CHUNK_SIZE, y / OCCLUDER_CHUNK_SIZE]);
    }

    /// Marks the 16×16 chunks holding `cells` of `map` for rebuild on the next sync.
    pub fn mark_cells_dirty(&mut self, map: &str, cells: impl IntoIterator<Item = (u32, u32)>) {
        let set = self.dirty_chunks.entry(map.to_owned()).or_default();
        for (x, y) in cells {
            set.insert([x / OCCLUDER_CHUNK_SIZE, y / OCCLUDER_CHUNK_SIZE]);
        }
    }

    /// Marks every chunk of `map` for rebuild on the next sync.
    pub fn mark_map_dirty(&mut self, map: &str) {
        self.dirty_maps.insert(map.to_owned());
    }

    /// Total number of 16×16 chunks rebuilt over this cache's lifetime.
    #[must_use]
    pub fn rebuild_count(&self) -> u64 {
        self.rebuilds
    }

    /// Number of 16×16 chunks rebuilt during the most recent frame.
    #[must_use]
    pub fn last_frame_rebuilds(&self) -> u64 {
        self.last_frame_rebuilds
    }

    /// Resets the per-frame rebuild counter at the start of extraction.
    pub fn begin_frame(&mut self) {
        self.last_frame_rebuilds = 0;
    }

    /// Synchronizes cached chunks for `path` against `loaded` and `asset_revision`.
    ///
    /// Returns how many 16×16 chunks were rebuilt (0 on a steady frame).
    pub fn sync_map(&mut self, path: &str, loaded: &LoadedTileMap, asset_revision: u64) -> u64 {
        let map_ptr = std::ptr::from_ref(loaded) as usize;
        let dirty = self.dirty_chunks.remove(path).unwrap_or_default();
        let whole_dirty = self.dirty_maps.remove(path);

        if !whole_dirty
            && dirty.is_empty()
            && let Some(entry) = self.maps.get(path)
            && entry.asset_revision == asset_revision
            && entry.map_ptr == map_ptr
        {
            return 0;
        }

        let map = &loaded.map;
        let tileset_fp = tileset_occlusion_fingerprint(map);
        let chunks_x = map.width.div_ceil(OCCLUDER_CHUNK_SIZE);
        let chunks_y = map.height.div_ceil(OCCLUDER_CHUNK_SIZE);
        let has_occlusion = map_has_occlusion_polygons(map);

        // Incremental path: same map dimensions and tileset occlusion definitions.
        let can_incremental = !whole_dirty
            && self.maps.get(path).is_some_and(|entry| {
                entry.width == map.width
                    && entry.height == map.height
                    && entry.tileset_fingerprint == tileset_fp
            });

        if can_incremental {
            if !has_occlusion {
                if let Some(entry) = self.maps.get_mut(path) {
                    entry.asset_revision = asset_revision;
                    entry.map_ptr = map_ptr;
                }
                return 0;
            }
            let to_rebuild: Vec<[u32; 2]> = if !dirty.is_empty() {
                dirty
                    .into_iter()
                    .filter(|&[cx, cy]| cx < chunks_x && cy < chunks_y)
                    .collect()
            } else {
                let mut changed = Vec::new();
                if let Some(entry) = self.maps.get(path) {
                    for cy in 0..chunks_y {
                        for cx in 0..chunks_x {
                            let fp = chunk_cells_fingerprint(map, cx, cy);
                            let old = entry.chunks.get(&[cx, cy]).map(|chunk| chunk.fingerprint);
                            if old != Some(fp) {
                                changed.push([cx, cy]);
                            }
                        }
                    }
                }
                changed
            };
            let rebuilt = if to_rebuild.is_empty() {
                0
            } else {
                let _span = tracing::info_span!("sprite2d.occluders_rebuild").entered();
                let mut count = 0u64;
                if let Some(entry) = self.maps.get_mut(path) {
                    for [cx, cy] in to_rebuild {
                        let chunk = build_tile_chunk(map, cx, cy);
                        entry.chunks.insert([cx, cy], chunk);
                        count += 1;
                    }
                }
                count
            };
            if let Some(entry) = self.maps.get_mut(path) {
                entry.asset_revision = asset_revision;
                entry.map_ptr = map_ptr;
            }
            self.rebuilds = self.rebuilds.saturating_add(rebuilt);
            self.last_frame_rebuilds = self.last_frame_rebuilds.saturating_add(rebuilt);
            return rebuilt;
        }

        // Full map build (first load, hot reload, or tileset occlusion / layer flag edit).
        let (chunks, rebuilt) = if has_occlusion {
            let _span = tracing::info_span!("sprite2d.occluders_rebuild").entered();
            let mut built = BTreeMap::new();
            let mut count = 0u64;
            for cy in 0..chunks_y {
                for cx in 0..chunks_x {
                    built.insert([cx, cy], build_tile_chunk(map, cx, cy));
                    count += 1;
                }
            }
            (built, count)
        } else {
            (BTreeMap::new(), 0)
        };
        self.maps.insert(
            path.to_owned(),
            CachedMapOccluders {
                asset_revision,
                map_ptr,
                width: map.width,
                height: map.height,
                tileset_fingerprint: tileset_fp,
                chunks,
            },
        );
        self.rebuilds = self.rebuilds.saturating_add(rebuilt);
        self.last_frame_rebuilds = self.last_frame_rebuilds.saturating_add(rebuilt);
        rebuilt
    }

    /// Cached chunks for `path`, if synced.
    #[must_use]
    pub fn map_chunks(&self, path: &str) -> Option<&BTreeMap<[u32; 2], TileOccluderChunk>> {
        self.maps.get(path).map(|entry| &entry.chunks)
    }

    /// Drops cached entries for maps no longer in `keep`.
    pub fn retain_maps(&mut self, keep: &BTreeSet<&str>) {
        self.maps.retain(|path, _| keep.contains(path.as_str()));
        self.dirty_chunks.retain(|path, _| keep.contains(path.as_str()));
        self.dirty_maps.retain(|path| keep.contains(path.as_str()));
    }
}

/// Builds the merged occluder segments for chunk `(cx, cy)` of `map` (16×16 cells).
#[must_use]
pub fn build_tile_chunk(map: &TileMapAsset, cx: u32, cy: u32) -> TileOccluderChunk {
    let x0 = cx.saturating_mul(OCCLUDER_CHUNK_SIZE);
    let y0 = cy.saturating_mul(OCCLUDER_CHUNK_SIZE);
    let x1 = x0.saturating_add(OCCLUDER_CHUNK_SIZE).min(map.width);
    let y1 = y0.saturating_add(OCCLUDER_CHUNK_SIZE).min(map.height);
    let fingerprint = chunk_cells_fingerprint(map, cx, cy);

    let mut raw_segments = Vec::new();
    for layer in &map.layers {
        let MapLayer::Tiles(tile_layer) = layer else {
            continue;
        };
        if !tile_layer.visible || !layer_casts_shadows(&tile_layer.properties) {
            continue;
        }
        let offset = [f64::from(tile_layer.offset[0]), -f64::from(tile_layer.offset[1])];
        let data_len = tile_layer.data.len() as u64;
        for y in y0..y1 {
            let row = u64::from(y) * u64::from(map.width);
            if row >= data_len {
                break;
            }
            for x in x0..x1 {
                let idx = row + u64::from(x);
                let Some(&raw_gid) = usize::try_from(idx).ok().and_then(|i| tile_layer.data.get(i)) else {
                    continue;
                };
                if raw_gid == 0 {
                    continue;
                }
                let (gid, flags) = split_gid(raw_gid);
                let Some((set_idx, local_id)) = map.tileset_for(gid) else {
                    continue;
                };
                let set = &map.tilesets[set_idx];
                let Some(def) = set.tile(local_id) else {
                    continue;
                };
                let polygons = tile_occlusion_polygons(def);
                if polygons.is_empty() {
                    continue;
                }
                let ([left, bottom], _) = map.tile_world_rect(x, y);
                let origin = [left + offset[0], bottom + offset[1]];
                let tile_size = [set.tile_width as f32, set.tile_height as f32];
                for polygon in polygons {
                    let mut world_pts: Vec<[f32; 2]> = polygon
                        .into_iter()
                        .map(|pt| transform_tile_point(pt, tile_size, flags, origin))
                        .collect();
                    let segs = polygon_to_segments(&mut world_pts, true, true, u32::MAX);
                    raw_segments.extend(segs);
                }
            }
        }
    }

    let segments = merge_segments(raw_segments);
    let bounds = segments_bounds(&segments);
    TileOccluderChunk {
        chunk: [cx, cy],
        bounds,
        segments,
        fingerprint,
    }
}

/// Projects one occluder segment into polar row `row` for a light at `light_pos` with `radius`.
///
/// Appends 0, 1, or 2 [`GpuShadowSegment`] instances (2 when the segment crosses the `±pi` seam).
pub fn project_segment_for_light(
    seg: &OccluderSegment,
    light_pos: [f32; 2],
    radius: f32,
    row: u32,
    out: &mut Vec<GpuShadowSegment>,
) {
    if !radius.is_finite() || radius <= 0.0 {
        return;
    }
    let p0 = [seg.a[0] - light_pos[0], seg.a[1] - light_pos[1]];
    let p1 = [seg.b[0] - light_pos[0], seg.b[1] - light_pos[1]];
    if !p0[0].is_finite() || !p0[1].is_finite() || !p1[0].is_finite() || !p1[1].is_finite() {
        return;
    }
    let e = [p1[0] - p0[0], p1[1] - p0[1]];
    let cross_p0_e = p0[0] * e[1] - p0[1] * e[0];
    // Segment collinear with the light has zero angular width.
    if cross_p0_e.abs() <= 1.0e-6 {
        return;
    }
    // For `self_lit` closed polygons (CCW), outward normal is `(e.y, -e.x)` and
    // `dot(outward, p0) == cross(p0, e)`. Positive means back-facing (away from the light).
    if seg.back_face_only && cross_p0_e <= 0.0 {
        return;
    }
    if point_segment_dist_sq([0.0, 0.0], p0, p1) >= radius * radius {
        return;
    }
    let a0 = p0[1].atan2(p0[0]);
    let a1 = p1[1].atan2(p1[0]);
    let mut da = a1 - a0;
    if da > PI {
        da -= TAU;
    } else if da < -PI {
        da += TAU;
    }
    let (lo, hi) = if da >= 0.0 { (a0, a0 + da) } else { (a0 + da, a0) };
    if lo < -PI {
        out.push(GpuShadowSegment {
            p0,
            p1,
            u_range: [((lo + 3.0 * PI) / TAU).clamp(0.0, 1.0), 1.0],
            radius,
            row,
        });
        out.push(GpuShadowSegment {
            p0,
            p1,
            u_range: [0.0, ((hi + PI) / TAU).clamp(0.0, 1.0)],
            radius,
            row,
        });
    } else if hi > PI {
        out.push(GpuShadowSegment {
            p0,
            p1,
            u_range: [((lo + PI) / TAU).clamp(0.0, 1.0), 1.0],
            radius,
            row,
        });
        out.push(GpuShadowSegment {
            p0,
            p1,
            u_range: [0.0, ((hi - PI) / TAU).clamp(0.0, 1.0)],
            radius,
            row,
        });
    } else {
        out.push(GpuShadowSegment {
            p0,
            p1,
            u_range: [
                ((lo + PI) / TAU).clamp(0.0, 1.0),
                ((hi + PI) / TAU).clamp(0.0, 1.0),
            ],
            radius,
            row,
        });
    }
}

/// Assigns shadow rows (up to `shadowed_cap`) to shadowed lights and packs projected segments.
///
/// `lights` and `shadows_requested` are parallel slices, already ordered by priority. Returns
/// `(segments, row_count)`.
pub fn pack_shadow_segments(
    lights: &mut [GpuLight],
    shadows_requested: &[bool],
    component_segments: &[OccluderSegment],
    tile_sources: &[(&Affine3A, &BTreeMap<[u32; 2], TileOccluderChunk>)],
    shadowed_cap: usize,
) -> (Vec<GpuShadowSegment>, u32) {
    let mut out = Vec::new();
    let mut row_count = 0u32;
    for (light, &wants_shadows) in lights.iter_mut().zip(shadows_requested.iter()) {
        light.shadow_row = 0;
        if !wants_shadows || (row_count as usize) >= shadowed_cap {
            continue;
        }
        if !light.radius.is_finite() || light.radius <= 0.0 || light.layers == 0 {
            continue;
        }
        let row = row_count;
        row_count += 1;
        light.shadow_row = row + 1;

        for seg in component_segments {
            if seg.layers & light.layers == 0 {
                continue;
            }
            project_segment_for_light(seg, light.position, light.radius, row, &mut out);
        }

        for &(affine, chunks) in tile_sources {
            let is_identity = *affine == Affine3A::IDENTITY;
            for chunk in chunks.values() {
                if chunk.segments.is_empty() {
                    continue;
                }
                if let Some(bounds) = chunk.bounds {
                    let world_bounds = if is_identity {
                        bounds
                    } else {
                        transform_rect(affine, bounds)
                    };
                    if !circle_intersects_rect(light.position, light.radius, &world_bounds) {
                        continue;
                    }
                }
                for seg in &chunk.segments {
                    if seg.layers & light.layers == 0 {
                        continue;
                    }
                    if is_identity {
                        project_segment_for_light(seg, light.position, light.radius, row, &mut out);
                    } else {
                        let world_seg = seg.transformed(affine);
                        project_segment_for_light(&world_seg, light.position, light.radius, row, &mut out);
                    }
                }
            }
        }
    }
    (out, row_count)
}

/// CPU reference rasterizer for one polar shadow row, matching `sprite2d_shadow.wgsl`.
#[must_use]
pub fn rasterize_shadow_row_cpu(segments: &[GpuShadowSegment], row: u32) -> [f32; SHADOW_RES as usize] {
    let mut out = [2.0_f32; SHADOW_RES as usize];
    for seg in segments {
        if seg.row != row || !seg.radius.is_finite() || seg.radius <= 0.0 {
            continue;
        }
        let pad = 0.75 / SHADOW_RES as f32;
        let u0 = (seg.u_range[0] - pad).clamp(0.0, 1.0);
        let u1 = (seg.u_range[1] + pad).clamp(0.0, 1.0);
        let c0 = ((u0 * SHADOW_RES as f32).floor() as i32).clamp(0, SHADOW_RES as i32 - 1) as usize;
        let c1 = ((u1 * SHADOW_RES as f32).ceil() as i32).clamp(0, SHADOW_RES as i32 - 1) as usize;
        let edge = [seg.p1[0] - seg.p0[0], seg.p1[1] - seg.p0[1]];
        for (col, slot) in out.iter_mut().enumerate().take(c1 + 1).skip(c0) {
            let u = (col as f32 + 0.5) / SHADOW_RES as f32;
            let angle = u * TAU - PI;
            let dir = [angle.cos(), angle.sin()];
            let denom = dir[0] * edge[1] - dir[1] * edge[0];
            if denom.abs() < 1.0e-6 {
                continue;
            }
            let s = (seg.p0[0] * dir[1] - seg.p0[1] * dir[0]) / denom;
            if !(-1.0e-4..=1.0 + 1.0e-4).contains(&s) {
                continue;
            }
            let t = (seg.p0[0] * edge[1] - seg.p0[1] * edge[0]) / denom;
            if t <= 0.0 {
                continue;
            }
            let d_norm = t / seg.radius;
            if d_norm < 1.0 && d_norm < *slot {
                *slot = d_norm;
            }
        }
    }
    out
}

/// CPU reference shadow comparison for `pixel` against a rasterized polar shadow row (`1.0` lit,
/// `0.0` shadowed).
#[must_use]
pub fn sample_shadow_cpu(
    row_data: &[f32; SHADOW_RES as usize],
    light_pos: [f32; 2],
    radius: f32,
    pixel: [f32; 2],
) -> f32 {
    if !radius.is_finite() || radius <= 0.0 {
        return 1.0;
    }
    let dx = pixel[0] - light_pos[0];
    let dy = pixel[1] - light_pos[1];
    let dist = (dx * dx + dy * dy).sqrt();
    if dist <= 1.0e-4 {
        return 1.0;
    }
    if dist > radius {
        return 0.0;
    }
    let angle = dy.atan2(dx);
    let u = (angle + PI) / TAU;
    let col = ((u * SHADOW_RES as f32).floor() as i32).rem_euclid(SHADOW_RES as i32) as usize;
    let stored = row_data[col];
    if dist / radius <= stored + SHADOW_BIAS {
        1.0
    } else {
        0.0
    }
}

/// True when segment `(a, b)` intersects axis-aligned rectangle `[min_x, min_y, max_x, max_y]`.
#[must_use]
pub fn segment_intersects_rect(a: [f32; 2], b: [f32; 2], rect: [f32; 4]) -> bool {
    let [min_x, min_y, max_x, max_y] = rect;
    let dx = b[0] - a[0];
    let dy = b[1] - a[1];
    let mut t0 = 0.0_f32;
    let mut t1 = 1.0_f32;
    let edges = [
        (-dx, a[0] - min_x),
        (dx, max_x - a[0]),
        (-dy, a[1] - min_y),
        (dy, max_y - a[1]),
    ];
    for (p, q) in edges {
        if p == 0.0 {
            if q < 0.0 {
                return false;
            }
        } else {
            let r = q / p;
            if p < 0.0 {
                if r > t1 {
                    return false;
                }
                if r > t0 {
                    t0 = r;
                }
            } else {
                if r < t0 {
                    return false;
                }
                if r < t1 {
                    t1 = r;
                }
            }
        }
    }
    t0 <= t1
}

/// World-space affine for an entity with optional propagated and local transforms.
#[must_use]
pub fn entity_affine(global: Option<&GlobalTransform>, local: Option<&Transform>) -> Affine3A {
    if let Some(global) = global {
        global.0
    } else if let Some(local) = local {
        local.compute_affine()
    } else {
        Affine3A::IDENTITY
    }
}

fn transform_xy(affine: &Affine3A, pt: [f32; 2]) -> [f32; 2] {
    let p = affine.transform_point3(Vec3::new(pt[0], pt[1], 0.0));
    [p.x, p.y]
}

fn affine_mirrors_xy(affine: &Affine3A) -> bool {
    let x = affine.matrix3.x_axis;
    let y = affine.matrix3.y_axis;
    (x.x * y.y - x.y * y.x) < 0.0
}

fn signed_area_2(pts: &[[f32; 2]]) -> f64 {
    let mut sum = 0.0_f64;
    for i in 0..pts.len() {
        let a = pts[i];
        let b = pts[(i + 1) % pts.len()];
        sum += f64::from(a[0]) * f64::from(b[1]) - f64::from(b[0]) * f64::from(a[1]);
    }
    sum
}

fn point_segment_dist_sq(p: [f32; 2], a: [f32; 2], b: [f32; 2]) -> f32 {
    let abx = b[0] - a[0];
    let aby = b[1] - a[1];
    let apx = p[0] - a[0];
    let apy = p[1] - a[1];
    let len_sq = abx * abx + aby * aby;
    let t = if len_sq > 1.0e-12 {
        ((apx * abx + apy * aby) / len_sq).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let cx = a[0] + t * abx - p[0];
    let cy = a[1] + t * aby - p[1];
    cx * cx + cy * cy
}

fn segments_bounds(segments: &[OccluderSegment]) -> Option<Rect2> {
    if segments.is_empty() {
        return None;
    }
    let mut min_x = f32::INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    for seg in segments {
        for [x, y] in [seg.a, seg.b] {
            min_x = min_x.min(x);
            min_y = min_y.min(y);
            max_x = max_x.max(x);
            max_y = max_y.max(y);
        }
    }
    Some(Rect2::new(min_x, min_y, max_x - min_x, max_y - min_y))
}

fn transform_rect(affine: &Affine3A, rect: Rect2) -> Rect2 {
    let corners = [
        [rect.min.x, rect.min.y],
        [rect.min.x + rect.size.x, rect.min.y],
        [rect.min.x, rect.min.y + rect.size.y],
        [rect.min.x + rect.size.x, rect.min.y + rect.size.y],
    ]
    .map(|pt| transform_xy(affine, pt));
    let mut min = Vec2::splat(f32::INFINITY);
    let mut max = Vec2::splat(f32::NEG_INFINITY);
    for [x, y] in corners {
        min = min.min(Vec2::new(x, y));
        max = max.max(Vec2::new(x, y));
    }
    Rect2::new(min.x, min.y, max.x - min.x, max.y - min.y)
}

fn circle_intersects_rect(center: [f32; 2], radius: f32, rect: &Rect2) -> bool {
    let cx = center[0].clamp(rect.min.x, rect.min.x + rect.size.x);
    let cy = center[1].clamp(rect.min.y, rect.min.y + rect.size.y);
    let dx = cx - center[0];
    let dy = cy - center[1];
    dx * dx + dy * dy < radius * radius
}

fn map_has_occlusion_polygons(map: &TileMapAsset) -> bool {
    let any_casting_layer = map.layers.iter().any(|layer| match layer {
        MapLayer::Tiles(tiles) => tiles.visible && layer_casts_shadows(&tiles.properties),
        MapLayer::Objects(_) => false,
    });
    if !any_casting_layer {
        return false;
    }
    map.tilesets.iter().any(|set| {
        set.tiles.iter().any(|def| {
            def.properties
                .contains_key(crate::tile_data::OCCLUSION_POLYGONS_KEY)
        })
    })
}

fn fnv1a_update(mut hash: u64, bytes: &[u8]) -> u64 {
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0000_0100_0000_01B3);
    }
    hash
}

fn fnv1a_u32(hash: u64, value: u32) -> u64 {
    fnv1a_update(hash, &value.to_le_bytes())
}

fn tileset_occlusion_fingerprint(map: &TileMapAsset) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    h = fnv1a_u32(h, map.tile_width);
    h = fnv1a_u32(h, map.tile_height);
    h = fnv1a_update(h, format!("{:?}", map.orientation).as_bytes());
    h = fnv1a_u32(h, map.tilesets.len() as u32);
    for set in &map.tilesets {
        h = fnv1a_u32(h, set.first_gid);
        h = fnv1a_u32(h, set.tile_width);
        h = fnv1a_u32(h, set.tile_height);
        h = fnv1a_u32(h, set.tile_count);
        for def in &set.tiles {
            if let Some(val) = def.properties.get(crate::tile_data::OCCLUSION_POLYGONS_KEY) {
                h = fnv1a_u32(h, def.id);
                h = fnv1a_update(h, format!("{val:?}").as_bytes());
            }
        }
    }
    h = fnv1a_u32(h, map.layers.len() as u32);
    for layer in &map.layers {
        if let MapLayer::Tiles(tiles) = layer {
            h = fnv1a_update(
                h,
                &[
                    u8::from(tiles.visible),
                    u8::from(layer_casts_shadows(&tiles.properties)),
                ],
            );
            h = fnv1a_update(h, &tiles.offset[0].to_bits().to_le_bytes());
            h = fnv1a_update(h, &tiles.offset[1].to_bits().to_le_bytes());
        } else {
            h = fnv1a_update(h, &[2]);
        }
    }
    h
}

fn chunk_cells_fingerprint(map: &TileMapAsset, cx: u32, cy: u32) -> u64 {
    let x0 = cx.saturating_mul(OCCLUDER_CHUNK_SIZE);
    let y0 = cy.saturating_mul(OCCLUDER_CHUNK_SIZE);
    let x1 = x0.saturating_add(OCCLUDER_CHUNK_SIZE).min(map.width);
    let y1 = y0.saturating_add(OCCLUDER_CHUNK_SIZE).min(map.height);
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for layer in &map.layers {
        let MapLayer::Tiles(tiles) = layer else {
            continue;
        };
        if !tiles.visible || !layer_casts_shadows(&tiles.properties) {
            continue;
        }
        let len = tiles.data.len() as u64;
        for y in y0..y1 {
            let row = u64::from(y) * u64::from(map.width);
            if row >= len {
                break;
            }
            for x in x0..x1 {
                let idx = row + u64::from(x);
                let raw = usize::try_from(idx)
                    .ok()
                    .and_then(|i| tiles.data.get(i))
                    .copied()
                    .unwrap_or(0);
                h = fnv1a_u32(h, raw);
            }
        }
    }
    h
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::atlas::RgbaImage;
    use crate::tile_data::{CASTS_SHADOWS_KEY, TileShapeKind, set_tile_polygons};
    use crate::tilemap::{
        COOKED_TILEMAP_VERSION, CookedTileMap, Orientation, PropertyValue, TILEMAP_FORMAT_VERSION, TileDef,
        TileLayer, TilesetDef,
    };

    #[test]
    fn choose_shadow_format_selects_r16f_or_falls_back_to_r32f() {
        let supported = wgpu::TextureFormatFeatures {
            allowed_usages: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
            flags: wgpu::TextureFormatFeatureFlags::empty(),
        };
        assert_eq!(choose_shadow_format(supported), wgpu::TextureFormat::R16Float);

        let no_render = wgpu::TextureFormatFeatures {
            allowed_usages: wgpu::TextureUsages::TEXTURE_BINDING,
            flags: wgpu::TextureFormatFeatureFlags::empty(),
        };
        assert_eq!(choose_shadow_format(no_render), wgpu::TextureFormat::R32Float);

        let empty = wgpu::TextureFormatFeatures {
            allowed_usages: wgpu::TextureUsages::empty(),
            flags: wgpu::TextureFormatFeatureFlags::empty(),
        };
        assert_eq!(choose_shadow_format(empty), wgpu::TextureFormat::R32Float);
    }

    #[test]
    fn validate_occluder_polygon_enforces_limits() {
        assert_eq!(
            validate_occluder_polygon(&[[0.0, 0.0]]),
            Err(OccluderPolygonError::TooFewPoints(1))
        );
        assert_eq!(
            validate_occluder_polygon(&[]),
            Err(OccluderPolygonError::TooFewPoints(0))
        );
        assert_eq!(
            validate_occluder_polygon(&[[0.0, 0.0], [f32::NAN, 1.0]]),
            Err(OccluderPolygonError::NonFinite { index: 1 })
        );
        assert_eq!(
            validate_occluder_polygon(&[[0.0, f32::INFINITY], [1.0, 1.0]]),
            Err(OccluderPolygonError::NonFinite { index: 0 })
        );
        let too_many = vec![[0.0, 0.0]; MAX_OCCLUDER_POINTS + 1];
        assert_eq!(
            validate_occluder_polygon(&too_many),
            Err(OccluderPolygonError::TooManyPoints(MAX_OCCLUDER_POINTS + 1))
        );
        assert!(validate_occluder_polygon(&[[0.0, 0.0], [10.0, 0.0]]).is_ok());
    }

    #[test]
    fn adjacent_wall_tiles_merge_into_four_outer_segments() {
        let mut wall_def = TileDef {
            id: 0,
            ..Default::default()
        };
        set_tile_polygons(
            &mut wall_def,
            TileShapeKind::Occlusion,
            &[vec![[0.0, 0.0], [16.0, 0.0], [16.0, 16.0], [0.0, 16.0]]],
        )
        .expect("polygon");
        // Two adjacent wall tiles at (0, 0) and (1, 0) form one 32x16 rectangle.
        let map = TileMapAsset {
            version: TILEMAP_FORMAT_VERSION,
            orientation: Orientation::Orthogonal,
            width: 4,
            height: 2,
            tile_width: 16,
            tile_height: 16,
            background: None,
            tilesets: vec![TilesetDef {
                name: "t".into(),
                first_gid: 1,
                image: "t.png".into(),
                image_width: 16,
                image_height: 16,
                tile_width: 16,
                tile_height: 16,
                columns: 1,
                tile_count: 1,
                spacing: 0,
                margin: 0,
                tiles: vec![wall_def],
                properties: Default::default(),
            }],
            layers: vec![MapLayer::Tiles(TileLayer {
                name: "walls".into(),
                visible: true,
                opacity: 1.0,
                offset: [0.0, 0.0],
                data: vec![1, 1, 0, 0, 0, 0, 0, 0],
                properties: Default::default(),
            })],
            properties: Default::default(),
        };
        let chunk = build_tile_chunk(&map, 0, 0);
        assert_eq!(
            chunk.segments.len(),
            4,
            "shared edge canceled and collinear top/bottom merged: {:?}",
            chunk.segments
        );
    }

    #[test]
    fn casts_shadows_false_skips_layer() {
        let mut wall_def = TileDef {
            id: 0,
            ..Default::default()
        };
        set_tile_polygons(
            &mut wall_def,
            TileShapeKind::Occlusion,
            &[vec![[0.0, 0.0], [16.0, 0.0], [16.0, 16.0], [0.0, 16.0]]],
        )
        .expect("polygon");
        let mut props = BTreeMap::new();
        props.insert(CASTS_SHADOWS_KEY.into(), PropertyValue::Bool(false));
        let map = TileMapAsset {
            version: TILEMAP_FORMAT_VERSION,
            orientation: Orientation::Orthogonal,
            width: 2,
            height: 2,
            tile_width: 16,
            tile_height: 16,
            background: None,
            tilesets: vec![TilesetDef {
                name: "t".into(),
                first_gid: 1,
                image: "t.png".into(),
                image_width: 16,
                image_height: 16,
                tile_width: 16,
                tile_height: 16,
                columns: 1,
                tile_count: 1,
                spacing: 0,
                margin: 0,
                tiles: vec![wall_def],
                properties: Default::default(),
            }],
            layers: vec![MapLayer::Tiles(TileLayer {
                name: "decor".into(),
                visible: true,
                opacity: 1.0,
                offset: [0.0, 0.0],
                data: vec![1, 0, 0, 0],
                properties: props,
            })],
            properties: Default::default(),
        };
        let chunk = build_tile_chunk(&map, 0, 0);
        assert!(chunk.segments.is_empty());
    }

    #[test]
    fn cpu_shadow_row_respects_self_lit_and_wrap_seam() {
        // Wall square at x in [-20, -10], y in [-6, 6] (straddles the ±pi seam from origin).
        let occluder_self_lit = Occluder2d {
            polygon: vec![[-20.0, -6.0], [-10.0, -6.0], [-10.0, 6.0], [-20.0, 6.0]],
            closed: true,
            self_lit: true,
            layers: u32::MAX,
        };
        let segs_self = occluder_segments(&occluder_self_lit, None, None).expect("valid");
        let mut gpu = Vec::new();
        for seg in &segs_self {
            project_segment_for_light(seg, [0.0, 0.0], 40.0, 0, &mut gpu);
        }
        let row = rasterize_shadow_row_cpu(&gpu, 0);
        assert_eq!(sample_shadow_cpu(&row, [0.0, 0.0], 40.0, [-5.0, 0.0]), 1.0);
        assert_eq!(
            sample_shadow_cpu(&row, [0.0, 0.0], 40.0, [-15.0, 0.0]),
            1.0,
            "inside self_lit polygon is lit"
        );
        assert_eq!(
            sample_shadow_cpu(&row, [0.0, 0.0], 40.0, [-25.0, 0.0]),
            0.0,
            "behind self_lit polygon is shadowed across ±pi seam"
        );

        let occluder_dark = Occluder2d {
            self_lit: false,
            ..occluder_self_lit
        };
        let segs_dark = occluder_segments(&occluder_dark, None, None).expect("valid");
        let mut gpu_dark = Vec::new();
        for seg in &segs_dark {
            project_segment_for_light(seg, [0.0, 0.0], 40.0, 0, &mut gpu_dark);
        }
        let row_dark = rasterize_shadow_row_cpu(&gpu_dark, 0);
        assert_eq!(sample_shadow_cpu(&row_dark, [0.0, 0.0], 40.0, [-5.0, 0.0]), 1.0);
        assert_eq!(
            sample_shadow_cpu(&row_dark, [0.0, 0.0], 40.0, [-15.0, 0.0]),
            0.0,
            "inside self_lit=false polygon is shadowed"
        );
        assert_eq!(sample_shadow_cpu(&row_dark, [0.0, 0.0], 40.0, [-25.0, 0.0]), 0.0);
    }

    #[test]
    fn chunk_cache_static_scene_rebuilds_zero_and_edit_rebuilds_one() {
        let mut wall_def = TileDef {
            id: 0,
            ..Default::default()
        };
        set_tile_polygons(
            &mut wall_def,
            TileShapeKind::Occlusion,
            &[vec![[0.0, 0.0], [8.0, 0.0], [8.0, 8.0], [0.0, 8.0]]],
        )
        .expect("polygon");
        let mut data = vec![0u32; 32 * 32];
        data[0] = 1;
        let cooked = CookedTileMap {
            version: COOKED_TILEMAP_VERSION,
            map: TileMapAsset {
                version: TILEMAP_FORMAT_VERSION,
                orientation: Orientation::Orthogonal,
                width: 32,
                height: 32,
                tile_width: 8,
                tile_height: 8,
                background: None,
                tilesets: vec![TilesetDef {
                    name: "t".into(),
                    first_gid: 1,
                    image: "t.png".into(),
                    image_width: 8,
                    image_height: 8,
                    tile_width: 8,
                    tile_height: 8,
                    columns: 1,
                    tile_count: 1,
                    spacing: 0,
                    margin: 0,
                    tiles: vec![wall_def],
                    properties: Default::default(),
                }],
                layers: vec![MapLayer::Tiles(TileLayer {
                    name: "walls".into(),
                    visible: true,
                    opacity: 1.0,
                    offset: [0.0, 0.0],
                    data,
                    properties: Default::default(),
                })],
                properties: Default::default(),
            },
            images: vec![RgbaImage {
                width: 8,
                height: 8,
                rgba8: vec![255; 8 * 8 * 4],
            }],
        };
        let mut assets = crate::SpriteAssets::default();
        assets.insert_tilemap("m", cooked);
        let mut cache = OccluderCache::default();

        // Initial load builds the 4 chunks of the 32x32 map.
        let loaded = assets.tilemap("m").expect("loaded");
        assert_eq!(cache.sync_map("m", loaded, assets.revision), 4);

        // 100 static frames rebuild 0 chunks.
        let before = cache.rebuild_count();
        for _ in 0..100 {
            cache.begin_frame();
            assert_eq!(cache.sync_map("m", loaded, assets.revision), 0);
            assert_eq!(cache.last_frame_rebuilds(), 0);
        }
        assert_eq!(cache.rebuild_count(), before);

        // Edit one cell in chunk (1, 1): rebuilds exactly 1 chunk.
        {
            let map = assets.tilemap_mut("m").expect("mut");
            assert!(map.set_tile(0, 20, 20, 1));
        }
        cache.mark_tile_dirty("m", 20, 20);
        let loaded2 = assets.tilemap("m").expect("loaded");
        cache.begin_frame();
        assert_eq!(cache.sync_map("m", loaded2, assets.revision), 1);
        assert_eq!(cache.rebuild_count(), before + 1);
    }
}
