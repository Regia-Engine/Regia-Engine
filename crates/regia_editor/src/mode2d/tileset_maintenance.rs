// SPDX-License-Identifier: MPL-2.0
//! Tileset maintenance in the 2D tab (`docs/specs/86-2d-toolkit.md` § 6, WLD-16, ADR-14153):
//!
//! - **Merge atlases** ([`plan_atlas_merge`], [`execute_atlas_merge`], `editor.tileset_merge`):
//!   packs tiles from two or more tilesets of the open map into one PNG atlas, preserves per-tile
//!   metadata (class, collision, shapes, alternatives, properties, scene/prefab path, and remapped
//!   animation frames), remaps every tile layer cell and tile object (preserving flip bits), and
//!   pushes one [`TileMergeCommand`] onto the editor's global undo stack.
//! - **Tile ID remap table** ([`apply_remap_to_map`], [`execute_tile_remap`],
//!   `editor.tileset_remap`): redirects old tile IDs (by GID or by tileset name + local ID) to new
//!   ones (or erases them) simultaneously across the open map and any selected `.tilemap.ron` files
//!   in the project, as one [`TileRemapCommand`] on the global undo stack.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use image::ImageEncoder;
use regia_2d::atlas::RgbaImage;
use regia_2d::stamp::Stamp;
use regia_2d::tilemap::{
    GID_MASK, MapLayer, ObjectShape, PropertyValue, TileDef, TileFrame, TileMapAsset, TilesetDef,
};
use regia_agent::protocol::RpcError;
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ecs::prelude::*;
use serde_json::{Value, json};

use super::tilemap_new::relative_path;
use super::tileset_edit::{MAX_SOURCE_IMAGE_SIDE, load_rgba};
use super::{
    Brush2d, Mode2d, Mode2dError, bad, is_tilemap_ron, mode2d_error, param, read_limited, resolve_path,
};
use crate::command::{EditorCommand, StepFailure, UndoStack};
use crate::theme::{self, Tone};
use crate::viewport_agent::{Handler, str_param};

/// Most tilesets combined in a single merge operation.
pub const MAX_MERGE_TILESETS: usize = 64;
/// Most tiles packed into one merged atlas.
pub const MAX_MERGE_TILES: usize = 65_536;
/// Most rules in one remap table call.
pub const MAX_REMAP_ENTRIES: usize = 4_096;
/// Most map files edited in one cross-map remap call.
pub const MAX_REMAP_MAPS: usize = 256;
/// Most directory entries visited when scanning project maps on demand.
const MAX_MAP_SCAN_ENTRIES: usize = 20_000;
/// Deepest directory depth for on-demand project map scanning.
const MAX_MAP_SCAN_DEPTH: usize = 8;

static ATOMIC_PNG_SEQ: AtomicU64 = AtomicU64::new(1);

// ---- Atlas merging --------------------------------------------------------------------------

/// Inputs for [`plan_atlas_merge`] and [`execute_atlas_merge`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeOptions {
    /// Two or more distinct tileset indices in the open map, in merge order.
    pub tilesets: Vec<usize>,
    /// Name of the merged tileset (empty auto-generates a unique name).
    pub name: String,
    /// Destination `.png` file path on disk.
    pub output_image: PathBuf,
    /// Columns in the merged atlas (`None` chooses a compact near-square grid).
    pub columns: Option<u32>,
    /// When `true`, skips tiles with no visible pixels, no `TileDef` metadata, and no map usage.
    pub skip_empty: bool,
    /// When `true`, removes the merged source tilesets and remaps layers and tile objects.
    pub remove_sources: bool,
    /// When `true`, allows replacing an existing `output_image` file on disk.
    pub overwrite: bool,
}

/// One source tile's placement in the merged atlas.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeTileMapping {
    /// Source tileset name.
    pub from_tileset: String,
    /// Source local tile id.
    pub from_tile: u32,
    /// Source base GID before the merge.
    pub from_gid: u32,
    /// Destination local tile id in the merged tileset.
    pub to_tile: u32,
    /// Destination base GID after the merge.
    pub to_gid: u32,
}

/// The validated result of [`plan_atlas_merge`], ready to preview or apply.
#[derive(Debug, Clone)]
pub struct MergePlan {
    /// The newly constructed merged tileset (with its assigned `first_gid`).
    pub merged_tileset: TilesetDef,
    /// The updated map after the merge.
    pub after_map: TileMapAsset,
    /// The combined RGBA8 atlas image.
    pub image: RgbaImage,
    /// Exact source-to-destination mapping for every packed tile.
    pub mappings: Vec<MergeTileMapping>,
    /// Old base GID -> new base GID map (for remapping the brush and stamp on apply).
    pub gid_forward: HashMap<u32, u32>,
    /// New base GID -> old base GID map (for remapping the brush and stamp on undo).
    pub gid_backward: HashMap<u32, u32>,
    /// Tile layer cells whose raw GID changed.
    pub remapped_cells: usize,
    /// Tile objects whose raw GID changed.
    pub remapped_objects: usize,
    /// Names of the merged source tilesets, in merge order.
    pub source_names: Vec<String>,
}

fn map_dir(map_path: &Path) -> PathBuf {
    map_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map_or_else(|| PathBuf::from("."), Path::to_path_buf)
}

fn isqrt_ceil(n: u32) -> u32 {
    if n <= 1 {
        return n.max(1);
    }
    let root = (f64::from(n)).sqrt().ceil() as u32;
    root.max(1)
}

fn used_base_gids(map: &TileMapAsset) -> HashSet<u32> {
    let mut used = HashSet::new();
    for layer in &map.layers {
        match layer {
            MapLayer::Tiles(tiles) => {
                for &raw in &tiles.data {
                    let gid = raw & GID_MASK;
                    if gid != 0 {
                        used.insert(gid);
                    }
                }
            }
            MapLayer::Objects(objects) => {
                for obj in &objects.objects {
                    if let ObjectShape::Tile(raw) = obj.shape {
                        let gid = raw & GID_MASK;
                        if gid != 0 {
                            used.insert(gid);
                        }
                    }
                }
            }
        }
    }
    used
}

fn rect_has_visible_pixel(image: &RgbaImage, rect: [u32; 4]) -> bool {
    let [x0, y0, w, h] = rect;
    let x1 = x0.saturating_add(w).min(image.width);
    let y1 = y0.saturating_add(h).min(image.height);
    for y in y0..y1 {
        for x in x0..x1 {
            let idx = (y as usize * image.width as usize + x as usize) * 4 + 3;
            if image.rgba8.get(idx).copied().unwrap_or(0) > 0 {
                return true;
            }
        }
    }
    false
}

fn blit_rect(src: &RgbaImage, src_rect: [u32; 4], dst: &mut RgbaImage, dst_x: u32, dst_y: u32) {
    let [sx0, sy0, sw, sh] = src_rect;
    let copy_w = sw
        .min(src.width.saturating_sub(sx0))
        .min(dst.width.saturating_sub(dst_x));
    let copy_h = sh
        .min(src.height.saturating_sub(sy0))
        .min(dst.height.saturating_sub(dst_y));
    let row_bytes = copy_w as usize * 4;
    for row in 0..copy_h {
        let s_off = ((sy0 + row) as usize * src.width as usize + sx0 as usize) * 4;
        let d_off = ((dst_y + row) as usize * dst.width as usize + dst_x as usize) * 4;
        dst.rgba8[d_off..d_off + row_bytes].copy_from_slice(&src.rgba8[s_off..s_off + row_bytes]);
    }
}

/// Tileset properties of a merged set: the ones every source holds with the same value, so none is
/// applied to tiles that did not have it. `regia.normal_image` names an image laid out on its own
/// source's grid, which the merged atlas repacks, so it is never carried.
fn merged_properties(map: &TileMapAsset, sources: &[usize]) -> BTreeMap<String, PropertyValue> {
    let Some((&first, rest)) = sources.split_first() else {
        return BTreeMap::new();
    };
    map.tilesets[first]
        .properties
        .iter()
        .filter(|(key, value)| {
            key.as_str() != "regia.normal_image"
                && rest
                    .iter()
                    .all(|&idx| map.tilesets[idx].properties.get(*key) == Some(*value))
        })
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}

fn unique_merged_name(desired: &str, kept_names: &HashSet<String>, fallback_base: &str) -> String {
    let trimmed = desired.trim();
    if !trimmed.is_empty() {
        return trimmed.to_string();
    }
    let base = format!("{fallback_base}_merged");
    if !kept_names.contains(&base) {
        return base;
    }
    for suffix in 2u32.. {
        let candidate = format!("{base}_{suffix}");
        if !kept_names.contains(&candidate) {
            return candidate;
        }
    }
    base
}

/// Computes a merged atlas image, tileset definition, and updated map without touching disk or
/// mutating `map`.
///
/// # Errors
///
/// [`Mode2dError::BadParams`] for fewer than 2 tilesets, duplicate/out-of-range tilesets,
/// non-`.png` output path, an output path that is the image of a tileset in `map` (whatever
/// `overwrite` says: the merge reads its sources from those files and undo restores the map, not
/// files), an existing file without `overwrite`, name collisions, empty result, or size overflow;
/// [`Mode2dError::Load`] when a source tileset image cannot be loaded.
pub fn plan_atlas_merge(
    map: &TileMapAsset,
    map_path: &Path,
    options: &MergeOptions,
) -> Result<MergePlan, Mode2dError> {
    let fail = |msg: String| Err(Mode2dError::BadParams(msg));
    if options.tilesets.len() < 2 {
        return fail("select at least two tilesets to merge".into());
    }
    if options.tilesets.len() > MAX_MERGE_TILESETS {
        return fail(format!(
            "cannot merge more than {MAX_MERGE_TILESETS} tilesets at once"
        ));
    }
    let mut seen_sets = HashSet::new();
    for &idx in &options.tilesets {
        if idx >= map.tilesets.len() {
            return fail(format!(
                "tileset {idx} does not exist ({} in the map)",
                map.tilesets.len()
            ));
        }
        if !seen_sets.insert(idx) {
            return fail(format!(
                "tileset `{}` is listed more than once",
                map.tilesets[idx].name
            ));
        }
    }
    let ext_ok = options
        .output_image
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("png"));
    if !ext_ok {
        return fail("`output_image` must end with `.png`".into());
    }
    let dir = map_dir(map_path);
    if let Some(set) = map
        .tilesets
        .iter()
        .find(|set| same_path(&dir.join(&set.image), &options.output_image))
    {
        return fail(format!(
            "`output_image` is the image of tileset `{}` in the open map; merge into another file",
            set.name
        ));
    }
    if !options.overwrite && options.output_image.exists() {
        return fail(format!(
            "{} already exists (pass overwrite: true to replace it)",
            options.output_image.display()
        ));
    }
    if let Some(cols) = options.columns
        && cols == 0
    {
        return fail("`columns` must be at least 1".into());
    }

    let kept_names: HashSet<String> = map
        .tilesets
        .iter()
        .enumerate()
        .filter(|(i, _)| !options.remove_sources || !seen_sets.contains(i))
        .map(|(_, s)| s.name.clone())
        .collect();
    let merged_name = unique_merged_name(
        &options.name,
        &kept_names,
        &map.tilesets[options.tilesets[0]].name,
    );
    if kept_names.contains(&merged_name) {
        return fail(format!("the map already keeps a tileset named `{merged_name}`"));
    }

    let mut source_images = Vec::with_capacity(options.tilesets.len());
    let mut cell_w = 0u32;
    let mut cell_h = 0u32;
    let mut source_names = Vec::with_capacity(options.tilesets.len());
    for &idx in &options.tilesets {
        let set = &map.tilesets[idx];
        source_names.push(set.name.clone());
        cell_w = cell_w.max(set.tile_width);
        cell_h = cell_h.max(set.tile_height);
        let img_path = dir.join(&set.image);
        source_images.push(load_rgba(&img_path)?);
    }
    if cell_w == 0 || cell_h == 0 {
        return fail("merged tilesets must have positive tile dimensions".into());
    }

    let used_gids = if options.skip_empty {
        used_base_gids(map)
    } else {
        HashSet::new()
    };

    // Pack tiles in merge order: (slot_in_options, map_tileset_idx, local_id, src_rect).
    let mut packed: Vec<(usize, usize, u32, [u32; 4])> = Vec::new();
    let mut local_map: HashMap<(usize, u32), u32> = HashMap::new();
    for (slot, &set_idx) in options.tilesets.iter().enumerate() {
        let set = &map.tilesets[set_idx];
        let img = &source_images[slot];
        // A bare cell an animation steps through stays: skipping it would drop that frame and
        // its duration from the merged animation.
        let animation_frames: HashSet<u32> = set
            .tiles
            .iter()
            .flat_map(|def| def.animation.iter().map(|frame| frame.tile))
            .collect();
        for local in 0..set.tile_count {
            let rect = set.tile_rect(local).ok_or_else(|| {
                Mode2dError::BadParams(format!(
                    "tileset `{}` tile {local} has no atlas rectangle",
                    set.name
                ))
            })?;
            let gid = set.first_gid.saturating_add(local);
            if options.skip_empty
                && set.tile(local).is_none()
                && !animation_frames.contains(&local)
                && !used_gids.contains(&gid)
                && !rect_has_visible_pixel(img, rect)
            {
                continue;
            }
            if packed.len() >= MAX_MERGE_TILES {
                return fail(format!("merged atlas exceeds the {MAX_MERGE_TILES}-tile limit"));
            }
            let dst_local = packed.len() as u32;
            local_map.insert((set_idx, local), dst_local);
            packed.push((slot, set_idx, local, rect));
        }
    }
    if packed.is_empty() {
        return fail("no tiles remain after skipping empty cells".into());
    }

    let tile_count = packed.len() as u32;
    let out_cols = options
        .columns
        .map_or_else(|| isqrt_ceil(tile_count), |c| c.min(tile_count))
        .max(1);
    let out_rows = tile_count.div_ceil(out_cols);
    let out_w = u64::from(out_cols) * u64::from(cell_w);
    let out_h = u64::from(out_rows) * u64::from(cell_h);
    if out_w > u64::from(MAX_SOURCE_IMAGE_SIDE) || out_h > u64::from(MAX_SOURCE_IMAGE_SIDE) {
        return fail(format!(
            "merged atlas image ({out_w}x{out_h}) exceeds {MAX_SOURCE_IMAGE_SIDE} pixels per side"
        ));
    }
    let (out_w, out_h) = (out_w as u32, out_h as u32);
    let mut merged_image = RgbaImage {
        width: out_w,
        height: out_h,
        rgba8: vec![0u8; out_w as usize * out_h as usize * 4],
    };

    // Blit pixels and copy/remap per-tile metadata.
    let mut merged_defs: Vec<TileDef> = Vec::new();
    for (dst_local, &(slot, set_idx, src_local, src_rect)) in packed.iter().enumerate() {
        let dst_local = dst_local as u32;
        let col = dst_local % out_cols;
        let row = dst_local / out_cols;
        blit_rect(
            &source_images[slot],
            src_rect,
            &mut merged_image,
            col * cell_w,
            row * cell_h,
        );
        if let Some(def) = map.tilesets[set_idx].tile(src_local) {
            let mut copy = def.clone();
            copy.id = dst_local;
            copy.animation = def
                .animation
                .iter()
                .filter_map(|frame| {
                    local_map
                        .get(&(set_idx, frame.tile))
                        .copied()
                        .map(|mapped| TileFrame {
                            tile: mapped,
                            duration_ms: frame.duration_ms,
                        })
                })
                .collect();
            merged_defs.push(copy);
        }
    }

    let mut merged_set = TilesetDef {
        name: merged_name,
        first_gid: 1,
        image: relative_path(&dir, &options.output_image),
        image_width: out_w,
        image_height: out_h,
        tile_width: cell_w,
        tile_height: cell_h,
        columns: out_cols,
        tile_count,
        spacing: 0,
        margin: 0,
        tiles: merged_defs,
        properties: merged_properties(map, &options.tilesets),
    };

    // Build the new tileset list and compute exact GID remapping.
    let mut after_map = map.clone();
    let mut gid_forward: HashMap<u32, u32> = HashMap::new();
    let mut gid_backward: HashMap<u32, u32> = HashMap::new();
    let mut merged_first_gid = 1u32;

    if options.remove_sources {
        let insert_at = options.tilesets.iter().copied().min().unwrap_or(0);
        let mut new_sets: Vec<(Option<usize>, TilesetDef)> = Vec::new();
        let mut inserted = false;
        for (i, set) in map.tilesets.iter().enumerate() {
            if i == insert_at && !inserted {
                new_sets.push((None, merged_set.clone()));
                inserted = true;
            }
            if !seen_sets.contains(&i) {
                new_sets.push((Some(i), set.clone()));
            }
        }
        if !inserted {
            new_sets.push((None, merged_set.clone()));
        }

        let mut next_gid = 1u32;
        for (old_idx, set) in &mut new_sets {
            set.first_gid = next_gid;
            if let Some(old_i) = *old_idx {
                let old_set = &map.tilesets[old_i];
                for local in 0..old_set.tile_count {
                    let old_g = old_set.first_gid + local;
                    let new_g = set.first_gid + local;
                    gid_forward.insert(old_g, new_g);
                    gid_backward.insert(new_g, old_g);
                }
            } else {
                merged_first_gid = set.first_gid;
                merged_set.first_gid = set.first_gid;
            }
            next_gid = next_gid
                .checked_add(set.tile_count)
                .filter(|n| n & !GID_MASK == 0)
                .ok_or_else(|| Mode2dError::BadParams("tilesets exceed the maximum GID range".into()))?;
        }
        for (&(set_idx, src_local), &dst_local) in &local_map {
            let old_g = map.tilesets[set_idx].first_gid + src_local;
            let new_g = merged_first_gid + dst_local;
            gid_forward.insert(old_g, new_g);
            gid_backward.insert(new_g, old_g);
        }
        after_map.tilesets = new_sets.into_iter().map(|(_, s)| s).collect();
    } else {
        // Keep all existing tilesets intact and append the merged tileset at the end.
        let mut next_gid = 1u32;
        for set in &map.tilesets {
            next_gid = next_gid.max(set.first_gid.saturating_add(set.tile_count));
            for local in 0..set.tile_count {
                let g = set.first_gid + local;
                gid_forward.insert(g, g);
                gid_backward.insert(g, g);
            }
        }
        if next_gid
            .checked_add(merged_set.tile_count)
            .is_none_or(|n| n & !GID_MASK != 0)
        {
            return fail("tilesets exceed the maximum GID range".into());
        }
        merged_first_gid = next_gid;
        merged_set.first_gid = merged_first_gid;
        after_map.tilesets.push(merged_set.clone());
    }

    let mut remapped_cells = 0usize;
    let mut remapped_objects = 0usize;
    if options.remove_sources {
        let remap_raw = |raw: u32| -> u32 {
            let base = raw & GID_MASK;
            if base == 0 {
                return 0;
            }
            match gid_forward.get(&base).copied() {
                Some(new_base) if new_base != 0 => new_base | (raw & !GID_MASK),
                _ => 0,
            }
        };
        for layer in &mut after_map.layers {
            match layer {
                MapLayer::Tiles(tiles) => {
                    for cell in &mut tiles.data {
                        if *cell != 0 {
                            let next = remap_raw(*cell);
                            if next != *cell {
                                *cell = next;
                                remapped_cells += 1;
                            }
                        }
                    }
                }
                MapLayer::Objects(objects) => {
                    for obj in &mut objects.objects {
                        if let ObjectShape::Tile(raw) = &mut obj.shape
                            && *raw != 0
                        {
                            let next = remap_raw(*raw);
                            if next != *raw {
                                *raw = next;
                                remapped_objects += 1;
                            }
                        }
                    }
                }
            }
        }
    }

    after_map
        .validate()
        .map_err(|e| Mode2dError::BadParams(e.to_string()))?;

    let mappings: Vec<MergeTileMapping> = packed
        .iter()
        .enumerate()
        .map(|(dst_local, &(_, set_idx, src_local, _))| {
            let dst_local = dst_local as u32;
            let src_set = &map.tilesets[set_idx];
            MergeTileMapping {
                from_tileset: src_set.name.clone(),
                from_tile: src_local,
                from_gid: src_set.first_gid + src_local,
                to_tile: dst_local,
                to_gid: merged_first_gid + dst_local,
            }
        })
        .collect();

    Ok(MergePlan {
        merged_tileset: merged_set,
        after_map,
        image: merged_image,
        mappings,
        gid_forward,
        gid_backward,
        remapped_cells,
        remapped_objects,
        source_names,
    })
}

/// Writes `image` as a PNG atomically (temporary file in the same directory, then rename). The
/// encoder reads `rgba8` in place: no second copy of the buffer is made.
///
/// # Errors
///
/// [`Mode2dError::Save`] when `rgba8` does not hold `width * height * 4` bytes (a product that
/// overflows `u64` never does), when the directory cannot be created, or when the PNG cannot be
/// encoded/renamed.
pub fn write_png_atomic(path: &Path, image: &RgbaImage) -> Result<(), Mode2dError> {
    crate::atomic_write::guard_direct_write(path).map_err(Mode2dError::Save)?;
    ensure_parent_dir(path)?;
    // Checked: a malformed image whose pixel count overflows `u64` is a size mismatch, not a panic.
    let expected = u64::from(image.width)
        .checked_mul(u64::from(image.height))
        .and_then(|pixels| pixels.checked_mul(4));
    if expected != Some(image.rgba8.len() as u64) {
        return Err(Mode2dError::Save("merged RGBA buffer size mismatch".into()));
    }
    let seq = ATOMIC_PNG_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("atlas");
    let tmp = path.with_file_name(format!(".{stem}.tmp-{pid}-{seq}.png"));
    let encode = || {
        let file = regia_agent::confined_fs::create(&tmp)?;
        image::codecs::png::PngEncoder::new(file).write_image(
            &image.rgba8,
            image.width,
            image.height,
            image::ExtendedColorType::Rgba8,
        )
    };
    encode().map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        Mode2dError::Save(format!("{}: {e}", tmp.display()))
    })?;
    regia_agent::confined_fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        Mode2dError::Save(format!("{}: {e}", path.display()))
    })?;
    Ok(())
}

/// The same-directory temporary file that replaces `path` once complete.
fn temp_path(path: &Path) -> PathBuf {
    let seq = ATOMIC_PNG_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("tilemap.ron");
    path.with_file_name(format!(".{name}.tmp-{pid}-{seq}"))
}

fn ensure_parent_dir(path: &Path) -> Result<(), Mode2dError> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .map_err(|e| Mode2dError::Save(format!("{}: {e}", parent.display())))?;
    }
    Ok(())
}

/// The raw GID after `table`: flip bits stay on a non-zero target, a target of 0 clears the cell,
/// and a GID the table does not mention is unchanged.
fn remapped_raw(raw: u32, table: &HashMap<u32, u32>) -> u32 {
    let base = raw & GID_MASK;
    if base == 0 {
        return 0;
    }
    match table.get(&base).copied() {
        Some(next) if next != 0 => next | (raw & !GID_MASK),
        Some(_) => 0,
        None => raw,
    }
}

/// The tile brush after `table`; the other brushes do not name a tile.
fn remapped_brush(brush: &Brush2d, table: &HashMap<u32, u32>) -> Brush2d {
    match brush {
        Brush2d::Tile(raw) => Brush2d::Tile(remapped_raw(*raw, table)),
        other => other.clone(),
    }
}

/// The stamp after `table`, cell by cell.
fn remapped_stamp(stamp: &Stamp, table: &HashMap<u32, u32>) -> Stamp {
    Stamp {
        width: stamp.width,
        height: stamp.height,
        cells: stamp
            .cells
            .iter()
            .map(|&cell| remapped_raw(cell, table))
            .collect(),
    }
}

fn remap_mode_brush_and_stamp(mode: &mut Mode2d, table: &HashMap<u32, u32>) {
    mode.brush = remapped_brush(&mode.brush, table);
    mode.stamp = mode.stamp.as_ref().map(|stamp| remapped_stamp(stamp, table));
}
/// One atlas-merge edit on the global undo stack.
#[derive(Debug, Clone)]
pub struct TileMergeCommand {
    /// The open map document's path.
    pub path: PathBuf,
    /// Map state before the merge.
    pub before: Box<TileMapAsset>,
    /// Map state after the merge.
    pub after: Box<TileMapAsset>,
    /// Forward GID map (for brush and stamp).
    pub gid_forward: HashMap<u32, u32>,
    /// Backward GID map (for brush and stamp on undo).
    pub gid_backward: HashMap<u32, u32>,
    /// Human-readable command description.
    pub what: String,
}

impl TileMergeCommand {
    fn write(&self, world: &mut World, undo: bool) {
        let Some(mut mode) = world.get_resource_mut::<Mode2d>() else {
            return;
        };
        let mode = &mut *mode;
        let Some(doc) = mode.doc.as_mut().filter(|d| d.path == self.path) else {
            tracing::warn!(
                target: "regia_editor::mode2d",
                "atlas merge on {} skipped: another map is loaded",
                self.path.display()
            );
            return;
        };
        let (target_map, gid_table) = if undo {
            (&self.before, &self.gid_backward)
        } else {
            (&self.after, &self.gid_forward)
        };
        doc.map = (**target_map).clone();
        doc.dirty = true;
        doc.images = super::tiles::load_images(&doc.map, &doc.path);
        mode.image_generation += 1;
        remap_mode_brush_and_stamp(mode, gid_table);
    }
}

impl EditorCommand for TileMergeCommand {
    fn apply(&mut self, world: &mut World) {
        self.write(world, false);
    }

    fn revert(&mut self, world: &mut World) {
        self.write(world, true);
    }

    fn merge(&mut self, _next: &dyn EditorCommand) -> bool {
        false
    }

    fn description(&self) -> String {
        self.what.clone()
    }
}

/// Plans an atlas merge on the open 2D map, and when `preview` is `false`, writes the combined PNG
/// atomically and pushes one [`TileMergeCommand`] onto the global [`UndoStack`].
///
/// # Errors
///
/// [`Mode2dError::NoMap`], [`Mode2dError::BadParams`], [`Mode2dError::Load`], or
/// [`Mode2dError::Save`].
pub fn execute_atlas_merge(
    world: &mut World,
    options: &MergeOptions,
    preview: bool,
) -> Result<(MergePlan, Option<String>), Mode2dError> {
    let (map, map_path) = {
        let mode = world.get_resource::<Mode2d>().ok_or(Mode2dError::NoMap)?;
        let doc = mode.doc.as_ref().ok_or(Mode2dError::NoMap)?;
        (doc.map.clone(), doc.path.clone())
    };
    let plan = plan_atlas_merge(&map, &map_path, options)?;
    if preview {
        return Ok((plan, None));
    }
    write_png_atomic(&options.output_image, &plan.image)?;
    let what = format!(
        "Merge {} tilesets into {}",
        plan.source_names.len(),
        plan.merged_tileset.name
    );
    let command = TileMergeCommand {
        path: map_path,
        before: Box::new(map),
        after: Box::new(plan.after_map.clone()),
        gid_forward: plan.gid_forward.clone(),
        gid_backward: plan.gid_backward.clone(),
        what: what.clone(),
    };
    let mut boxed: Box<dyn EditorCommand> = Box::new(command);
    boxed.apply_or_unwind(world);
    let mut stack = world.get_resource_or_insert_with::<UndoStack>(UndoStack::new);
    stack.push(boxed);
    stack.seal();
    Ok((plan, Some(what)))
}

// ---- Tile ID remap table --------------------------------------------------------------------

/// Which tile a remap rule matches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemapSource {
    /// Base global tile ID (flag bits stripped, >= 1).
    Gid(u32),
    /// A tileset name and local tile ID inside that tileset.
    TilesetTile {
        /// Tileset name.
        tileset: String,
        /// Local tile ID.
        tile: u32,
    },
}

/// What a remap rule rewrites a matched tile into.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemapTarget {
    /// Clears the tile (sets the cell or tile object to GID 0).
    Erase,
    /// Replaces the base GID (preserving existing cell flip bits).
    Gid(u32),
    /// Replaces with a tileset name and local tile ID (preserving existing cell flip bits).
    TilesetTile {
        /// Tileset name.
        tileset: String,
        /// Local tile ID.
        tile: u32,
    },
}

/// One entry in a tile ID remap table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemapRule {
    /// Source tile to redirect.
    pub from: RemapSource,
    /// Destination tile (or erase).
    pub to: RemapTarget,
}

/// Per-map summary produced by [`execute_tile_remap`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MapRemapSummary {
    /// Map path on disk.
    pub path: PathBuf,
    /// Whether this entry was the open 2D mode document.
    pub is_open: bool,
    /// Number of tile layer cells rewritten.
    pub cells_changed: usize,
    /// Number of tile objects rewritten.
    pub objects_changed: usize,
}

/// Result of applying a remap table to one [`TileMapAsset`].
#[derive(Debug, Clone)]
pub struct SingleMapRemap {
    /// Updated map after applying every rule simultaneously.
    pub after: TileMapAsset,
    /// Tile layer cells changed.
    pub cells_changed: usize,
    /// Tile objects changed.
    pub objects_changed: usize,
    /// Forward base-GID map for this map.
    pub gid_forward: HashMap<u32, u32>,
    /// Backward base-GID map: the first source of every non-zero target. It is a best-effort
    /// inverse, and not one when a target already existed, two sources share a target or a rule
    /// erases; the remap command keeps the brush and the stamp as they were instead.
    pub gid_backward: HashMap<u32, u32>,
}

fn resolve_source_in_map(map: &TileMapAsset, source: &RemapSource) -> Result<Option<u32>, Mode2dError> {
    match source {
        RemapSource::Gid(gid) => {
            if *gid == 0 || *gid & !GID_MASK != 0 {
                return Err(Mode2dError::BadParams(format!(
                    "source GID {gid} must be a non-zero tile id without flip bits"
                )));
            }
            Ok(Some(*gid))
        }
        RemapSource::TilesetTile { tileset, tile } => {
            let Some(set) = map.tilesets.iter().find(|s| s.name == *tileset) else {
                return Ok(None);
            };
            if *tile >= set.tile_count {
                return Ok(None);
            }
            Ok(Some(set.first_gid + *tile))
        }
    }
}

fn resolve_target_in_map(map: &TileMapAsset, target: &RemapTarget) -> Result<u32, Mode2dError> {
    match target {
        RemapTarget::Erase => Ok(0),
        RemapTarget::Gid(0) => Ok(0),
        RemapTarget::Gid(gid) => {
            if *gid & !GID_MASK != 0 || map.tileset_for(*gid).is_none() {
                return Err(Mode2dError::BadParams(format!(
                    "target GID {gid} does not exist in the map"
                )));
            }
            Ok(*gid)
        }
        RemapTarget::TilesetTile { tileset, tile } => {
            let Some(set) = map.tilesets.iter().find(|s| s.name == *tileset) else {
                return Err(Mode2dError::BadParams(format!(
                    "target tileset `{tileset}` does not exist in the map"
                )));
            };
            if *tile >= set.tile_count {
                return Err(Mode2dError::BadParams(format!(
                    "target tile {tile} is past tileset `{tileset}`'s {} tiles",
                    set.tile_count
                )));
            }
            Ok(set.first_gid + *tile)
        }
    }
}

/// Applies `rules` simultaneously (single pass, non-chaining) to every tile layer cell and tile
/// object of `map`, preserving cell flip bits for non-zero targets.
///
/// # Errors
///
/// [`Mode2dError::BadParams`] for an empty rule list, duplicate source IDs, invalid GIDs, or a
/// matched source whose target does not exist in `map`.
pub fn apply_remap_to_map(map: &TileMapAsset, rules: &[RemapRule]) -> Result<SingleMapRemap, Mode2dError> {
    if rules.is_empty() {
        return Err(Mode2dError::BadParams("add at least one remap rule first".into()));
    }
    if rules.len() > MAX_REMAP_ENTRIES {
        return Err(Mode2dError::BadParams(format!(
            "at most {MAX_REMAP_ENTRIES} remap rules are allowed per call"
        )));
    }

    // First collect resolved sources to catch duplicate sources before rewriting anything.
    let mut resolved_rules: Vec<(u32, &RemapTarget)> = Vec::new();
    let mut seen_from: HashSet<u32> = HashSet::new();
    for rule in rules {
        if let Some(from_gid) = resolve_source_in_map(map, &rule.from)? {
            if !seen_from.insert(from_gid) {
                return Err(Mode2dError::BadParams(format!(
                    "duplicate remap source for GID {from_gid}"
                )));
            }
            resolved_rules.push((from_gid, &rule.to));
        }
    }

    let used = used_base_gids(map);
    let mut gid_forward: HashMap<u32, u32> = HashMap::new();
    let mut gid_backward: HashMap<u32, u32> = HashMap::new();
    for (from_gid, target) in resolved_rules {
        // Validate every target that is either matched by a cell in this map, or where `from_gid`
        // exists in the map's tilesets.
        let exists_in_map = used.contains(&from_gid) || map.tileset_for(from_gid).is_some();
        if !exists_in_map {
            continue;
        }
        let to_gid = resolve_target_in_map(map, target)?;
        gid_forward.insert(from_gid, to_gid);
        if to_gid != 0 {
            gid_backward.entry(to_gid).or_insert(from_gid);
        }
    }

    let mut after = map.clone();
    let mut cells_changed = 0usize;
    let mut objects_changed = 0usize;
    let remap_raw = |raw: u32| -> u32 {
        let base = raw & GID_MASK;
        if base == 0 {
            return 0;
        }
        match gid_forward.get(&base).copied() {
            Some(0) => 0,
            Some(next) => next | (raw & !GID_MASK),
            None => raw,
        }
    };

    for layer in &mut after.layers {
        match layer {
            MapLayer::Tiles(tiles) => {
                for cell in &mut tiles.data {
                    if *cell != 0 {
                        let next = remap_raw(*cell);
                        if next != *cell {
                            *cell = next;
                            cells_changed += 1;
                        }
                    }
                }
            }
            MapLayer::Objects(objects) => {
                for obj in &mut objects.objects {
                    if let ObjectShape::Tile(raw) = &mut obj.shape
                        && *raw != 0
                    {
                        let next = remap_raw(*raw);
                        if next != *raw {
                            *raw = next;
                            objects_changed += 1;
                        }
                    }
                }
            }
        }
    }

    after
        .validate()
        .map_err(|e| Mode2dError::BadParams(e.to_string()))?;

    Ok(SingleMapRemap {
        after,
        cells_changed,
        objects_changed,
        gid_forward,
        gid_backward,
    })
}

#[derive(Debug, Clone)]
struct OpenMapRemapDelta {
    path: PathBuf,
    before: Box<TileMapAsset>,
    after: Box<TileMapAsset>,
    /// The 2D mode's brush before the remap, and as the remap left it.
    brush_before: Brush2d,
    /// The brush as the remap left it.
    brush_after: Brush2d,
    /// The 2D mode's stamp before the remap, and as the remap left it.
    stamp_before: Option<Stamp>,
    /// The stamp as the remap left it.
    stamp_after: Option<Stamp>,
}

#[derive(Debug, Clone)]
struct DiskMapRemapDelta {
    path: PathBuf,
    before_ron: String,
    after_ron: String,
}

impl DiskMapRemapDelta {
    /// The bytes the file must hold for this command to replace it: what this command last
    /// wrote (`before_ron` before an apply or a redo, `after_ron` before an undo).
    fn expected(&self, undo: bool) -> &str {
        if undo { &self.after_ron } else { &self.before_ron }
    }

    /// The bytes the replacement writes.
    fn replacement(&self, undo: bool) -> &str {
        if undo { &self.before_ron } else { &self.after_ron }
    }
}

/// What a replace does with a file whose bytes are not the ones the command last wrote.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ChangedFile {
    /// Leave the file alone and report it (undo and redo: a later save must survive).
    Skip,
    /// Fail before anything is written (the first apply: the map changed since it was read).
    Refuse,
}

/// Why the transaction left a file alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SkipReason {
    /// The file no longer holds the bytes this command last wrote.
    ChangedOnDisk,
    /// The file is the open document, which has unsaved edits.
    OpenWithUnsavedEdits,
    /// The file is the open document, which no longer shows what the file holds.
    OpenDocumentDiffers,
}

impl SkipReason {
    /// The end of "… left <file> untouched: …".
    fn text(self) -> &'static str {
        match self {
            Self::ChangedOnDisk => "it changed on disk since the remap wrote it",
            Self::OpenWithUnsavedEdits => "it is open with unsaved edits",
            Self::OpenDocumentDiffers => "it is open and no longer shows what its file holds",
        }
    }
}

/// A file the transaction left alone, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SkippedFile {
    /// The file.
    path: PathBuf,
    /// Why it was left alone.
    reason: SkipReason,
}

/// What a committed disk transaction hands back to its callers.
#[derive(Debug, Default)]
struct TransactionReport {
    /// The files left alone under [`ChangedFile::Skip`].
    skipped: Vec<SkippedFile>,
    /// Replaced files that are the open 2D document, each with the map its file holds now: the
    /// document shows that map, so that saving it writes what is on disk.
    open_updates: Vec<(PathBuf, TileMapAsset)>,
}

/// The open 2D document, as a disk transaction needs to see it to keep it consistent with a
/// file it replaces.
struct OpenDocument<'a> {
    /// The document's `.tilemap.ron`.
    path: &'a Path,
    /// The map the document shows.
    map: &'a TileMapAsset,
    /// Whether the document has unsaved edits.
    dirty: bool,
}

/// The file-system operations of a disk transaction. Production code passes [`DiskOps::REAL`];
/// tests pass a table that fails at one chosen step, so every failure path runs deterministically.
#[derive(Debug, Clone, Copy)]
struct DiskOps {
    read: fn(&Path) -> std::io::Result<Vec<u8>>,
    write: fn(&Path, &[u8]) -> std::io::Result<()>,
    rename: fn(&Path, &Path) -> std::io::Result<()>,
    remove: fn(&Path) -> std::io::Result<()>,
}

impl DiskOps {
    /// The platform file system.
    const REAL: Self = Self {
        read: fs_read,
        write: fs_write,
        rename: fs_rename,
        remove: fs_remove,
    };
}

fn fs_read(path: &Path) -> std::io::Result<Vec<u8>> {
    regia_agent::confined_fs::read(path)
}

fn fs_write(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    regia_agent::confined_fs::write(path, bytes)
}

fn fs_rename(from: &Path, to: &Path) -> std::io::Result<()> {
    regia_agent::confined_fs::rename(from, to)
}

fn fs_remove(path: &Path) -> std::io::Result<()> {
    std::fs::remove_file(path)
}

/// One file of a disk transaction from its staging to the end of the transaction.
#[derive(Debug)]
struct StagedFile {
    /// Index of the delta this file belongs to: files left aside at the read are not staged, so
    /// the position in the staged list is not the position in the deltas.
    delta: usize,
    /// The file the transaction replaces.
    target: PathBuf,
    /// Temporary sibling holding the replacement; gone once it is renamed onto the target.
    replacement: PathBuf,
    /// Temporary sibling holding the bytes the target held when the transaction read it.
    backup: PathBuf,
    /// The replacement was renamed onto the target: its previous bytes live on in `backup` only.
    replaced: bool,
    /// A rollback could not rename `backup` back: it stays on disk as the only copy of those
    /// bytes.
    unrecovered: bool,
}

/// The temporary files of a disk transaction.
///
/// `Drop` removes every temporary file it still tracks, on every exit path (a failed read, a
/// refused replace, a failed write or rename, a rollback). A backup that a rollback could not
/// rename back is kept instead: it is the only copy of the file's previous bytes, and the error
/// names it.
#[derive(Debug)]
struct StagedFiles {
    ops: DiskOps,
    files: Vec<StagedFile>,
}

impl StagedFiles {
    /// Removes a temporary file; one that is already gone (renamed onto its target) is fine.
    fn remove_temp(&self, path: &Path) {
        if let Err(err) = (self.ops.remove)(path)
            && err.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(
                target: "regia_editor::mode2d",
                path = %path.display(),
                error = %err,
                "could not remove a staged temporary file"
            );
        }
    }

    /// Removes the temporary file of a write that failed with `write_err`. A removal that fails
    /// the same way never had a file to remove (a name or directory the file system rejects).
    fn remove_unwritten(&self, path: &Path, write_err: &std::io::Error) {
        if let Err(err) = (self.ops.remove)(path)
            && err.kind() != write_err.kind()
            && err.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(
                target: "regia_editor::mode2d",
                path = %path.display(),
                error = %err,
                "could not remove a staged temporary file"
            );
        }
    }

    /// Puts back every file the transaction replaced, newest first, by renaming its staged copy
    /// of the previous bytes onto it. Returns the files it could not put back, each with the
    /// staged copy that holds its previous bytes; those copies are kept.
    fn rollback(&mut self) -> Vec<(PathBuf, PathBuf)> {
        let mut unrecovered = Vec::new();
        for file in self.files.iter_mut().rev() {
            if !file.replaced {
                continue;
            }
            match (self.ops.rename)(&file.backup, &file.target) {
                Ok(()) => file.replaced = false,
                Err(err) => {
                    file.unrecovered = true;
                    tracing::warn!(
                        target: "regia_editor::mode2d",
                        path = %file.target.display(),
                        backup = %file.backup.display(),
                        error = %err,
                        "could not put back a tilemap file after a failed replace: its previous bytes stay in the staged copy"
                    );
                    unrecovered.push((file.target.clone(), file.backup.clone()));
                }
            }
        }
        unrecovered
    }

    /// The error for a replace that failed on `failed` (its own error is `err`), naming every
    /// file the rollback could not put back and where its previous bytes survive.
    fn replace_error(failed: &Path, err: std::io::Error, unrecovered: &[(PathBuf, PathBuf)]) -> Mode2dError {
        let mut message = format!("{}: {err}", failed.display());
        if unrecovered.is_empty() {
            message.push_str(" (the files replaced before it were put back)");
        }
        for (path, backup) in unrecovered {
            message.push_str(&format!(
                "; could not put back {} (its previous bytes are in {})",
                path.display(),
                backup.display()
            ));
        }
        Mode2dError::Save(message)
    }
}

impl Drop for StagedFiles {
    fn drop(&mut self) {
        for file in &self.files {
            if file.unrecovered {
                continue;
            }
            self.remove_temp(&file.replacement);
            self.remove_temp(&file.backup);
        }
    }
}

/// Replaces the external map files of a remap as one step. The previous bytes of every replaced
/// file stay staged until the returned [`StagedFiles`] is dropped or rolls them back.
///
/// Every file is read and checked before any is staged, so a failed read or a refused change
/// leaves nothing behind. Every replacement, and a copy of the bytes it replaces, is written
/// before the first rename, so a failed write replaces nothing. Each file is read once more
/// right before the renames; a file that changed meanwhile is refused or skipped like at the
/// read. A rename that fails midway puts the files replaced before it back from their staged
/// copies, by renames alone; a file it cannot put back keeps its staged copy, and the error
/// names the file and that copy.
///
/// Concurrent writers: the editor's own saves and remaps run one after the other and never
/// overlap this step. A file that another process changed is left alone (or the transaction
/// refused) when the change is visible at the read or at the check before the renames. A change
/// that lands after that check still races the rename that follows: the later rename wins.
///
/// A file that is the open 2D document (`open`) is left alone, and reported, when the document
/// has unsaved edits or no longer shows what the file holds. Otherwise the report carries the
/// map the file holds after the replace, for the document to show.
///
/// # Errors
///
/// [`Mode2dError::Load`] when a file cannot be read or changed under [`ChangedFile::Refuse`];
/// [`Mode2dError::Save`] when a temporary file cannot be written or renamed into place, a
/// replaced file could not be put back after that, or someone else holds the lock of a file.
fn run_disk_transaction(
    deltas: &[DiskMapRemapDelta],
    undo: bool,
    changed: ChangedFile,
    open: Option<&OpenDocument<'_>>,
    ops: &DiskOps,
) -> Result<(TransactionReport, StagedFiles), Mode2dError> {
    let mut staged = StagedFiles {
        ops: *ops,
        files: Vec::new(),
    };
    let mut report = TransactionReport::default();

    // Read every file before staging any.
    let mut read: Vec<(usize, Vec<u8>)> = Vec::with_capacity(deltas.len());
    for (index, delta) in deltas.iter().enumerate() {
        let current = (ops.read)(&delta.path)
            .map_err(|e| Mode2dError::Load(format!("{}: {e}", delta.path.display())))?;
        let skip = if current != delta.expected(undo).as_bytes() {
            Some(SkipReason::ChangedOnDisk)
        } else if let Some(open) = open
            && same_path(&delta.path, open.path)
        {
            if open.dirty {
                Some(SkipReason::OpenWithUnsavedEdits)
            } else if !open_shows(open, delta.expected(undo)) {
                Some(SkipReason::OpenDocumentDiffers)
            } else {
                None
            }
        } else {
            None
        };
        match skip {
            None => read.push((index, current)),
            Some(_) if changed == ChangedFile::Refuse => {
                return Err(Mode2dError::Load(format!(
                    "{}: changed on disk since it was read",
                    delta.path.display()
                )));
            }
            Some(reason) => report.skipped.push(SkippedFile {
                path: delta.path.clone(),
                reason,
            }),
        }
    }

    // A file locked by someone else refuses the whole transaction before anything is staged.
    for (index, _) in &read {
        crate::atomic_write::guard_direct_write(&deltas[*index].path).map_err(Mode2dError::Save)?;
    }

    // Stage every replacement and a copy of the bytes it replaces before the first rename. The
    // staged files keep the order of `deltas` (the files left aside are not staged).
    for (index, current) in read {
        let delta = &deltas[index];
        let replacement = temp_path(&delta.path);
        let backup = temp_path(&delta.path);
        if let Err(err) = (ops.write)(&replacement, delta.replacement(undo).as_bytes()) {
            staged.remove_unwritten(&replacement, &err);
            return Err(Mode2dError::Save(format!("{}: {err}", replacement.display())));
        }
        if let Err(err) = (ops.write)(&backup, &current) {
            staged.remove_unwritten(&backup, &err);
            staged.remove_temp(&replacement);
            return Err(Mode2dError::Save(format!("{}: {err}", backup.display())));
        }
        staged.files.push(StagedFile {
            delta: index,
            target: delta.path.clone(),
            replacement,
            backup,
            replaced: false,
            unrecovered: false,
        });
    }

    // Each file is checked once more right before the renames.
    let mut changed_since = Vec::new();
    for (index, file) in staged.files.iter().enumerate() {
        let expected = deltas[file.delta].expected(undo).as_bytes();
        let current = (ops.read)(&file.target)
            .map_err(|e| Mode2dError::Load(format!("{}: {e}", file.target.display())))?;
        if current != expected {
            if changed == ChangedFile::Refuse {
                return Err(Mode2dError::Load(format!(
                    "{}: changed on disk since it was read",
                    file.target.display()
                )));
            }
            changed_since.push(index);
        }
    }
    for index in changed_since.into_iter().rev() {
        let file = staged.files.remove(index);
        staged.remove_temp(&file.replacement);
        staged.remove_temp(&file.backup);
        report.skipped.push(SkippedFile {
            path: file.target,
            reason: SkipReason::ChangedOnDisk,
        });
    }

    // Replace, in order; a failure rolls back the files replaced before it.
    for position in 0..staged.files.len() {
        let (replacement, target) = {
            let file = &staged.files[position];
            (file.replacement.clone(), file.target.clone())
        };
        if let Err(err) = (ops.rename)(&replacement, &target) {
            let unrecovered = staged.rollback();
            return Err(StagedFiles::replace_error(&target, err, &unrecovered));
        }
        staged.files[position].replaced = true;
    }

    if let Some(open) = open {
        for file in &staged.files {
            if same_path(&file.target, open.path) {
                let map = TileMapAsset::from_ron(deltas[file.delta].replacement(undo))
                    .map_err(|e| Mode2dError::Load(format!("{}: {e}", file.target.display())))?;
                report.open_updates.push((file.target.clone(), map));
            }
        }
    }
    Ok((report, staged))
}

/// Whether the open document shows exactly the state `expected` (the bytes its file holds).
fn open_shows(open: &OpenDocument<'_>, expected: &str) -> bool {
    TileMapAsset::from_ron(expected).is_ok_and(|map| map == *open.map)
}

/// One tile-ID remap operation across the open map and any external `.tilemap.ron` files on the
/// global undo stack.
///
/// A history step runs in two phases: the external files are replaced first, and the step fails
/// with nothing changed when that is not possible; only then does the open map change in memory.
#[derive(Debug)]
pub struct TileRemapCommand {
    open_map: Option<OpenMapRemapDelta>,
    disk_maps: Vec<DiskMapRemapDelta>,
    what: String,
    /// The files phase of a prepared step, waiting for its memory phase or its cancel.
    prepared: Option<PreparedStep>,
}

/// The files phase of a prepared history step of a [`TileRemapCommand`].
#[derive(Debug)]
struct PreparedStep {
    /// Whether the step is an undo.
    undo: bool,
    /// What the files phase did and owes.
    report: TransactionReport,
    /// The previous bytes of every replaced file, until the step commits or is cancelled.
    staged: StagedFiles,
}

/// The name of a history step in reports: `"undo"` or `"redo"`.
fn step_name(undo: bool) -> &'static str {
    if undo { "undo" } else { "redo" }
}

/// Reports a files phase that failed, so the step changed nothing: a log line, the Tileset
/// maintenance section's error line, and the failure the history step answers with.
fn report_failed_files(world: &mut World, undo: bool, err: &Mode2dError) -> StepFailure {
    let step = step_name(undo);
    tracing::warn!(
        target: "regia_editor::mode2d",
        error = %err,
        "tile remap {step} did not run: its map files could not be replaced"
    );
    world.get_resource_or_insert_with(MaintenanceState::default).error =
        Some(format!("Remap {step} did not run: {err}"));
    StepFailure::new(format!("Remap {step} did not run: {err}"))
}

impl TileRemapCommand {
    /// The files phase of an undo (`undo`) or a redo: replaces the external files as one step.
    /// Fails with no file replaced.
    fn replace_files(&self, world: &World, undo: bool) -> Result<PreparedStep, Mode2dError> {
        let open = world
            .get_resource::<Mode2d>()
            .and_then(|mode| mode.doc.as_ref())
            .map(|doc| OpenDocument {
                path: &doc.path,
                map: &doc.map,
                dirty: doc.dirty,
            });
        let (report, staged) = run_disk_transaction(
            &self.disk_maps,
            undo,
            ChangedFile::Skip,
            open.as_ref(),
            &DiskOps::REAL,
        )?;
        Ok(PreparedStep { undo, report, staged })
    }

    /// Prepares an undo or a redo: runs its files phase. A failure is reported here and leaves
    /// everything as it was.
    fn prepare(&mut self, world: &mut World, undo: bool) -> Result<(), StepFailure> {
        self.cancel_prepared();
        match self.replace_files(world, undo) {
            Ok(prepared) => {
                self.prepared = Some(prepared);
                Ok(())
            }
            Err(err) => Err(report_failed_files(world, undo, &err)),
        }
    }

    /// Cancels a prepared step: puts the files it replaced back. A file that cannot be put
    /// back keeps its staged copy, and both are reported.
    fn cancel_prepared(&mut self) {
        let Some(mut prepared) = self.prepared.take() else {
            return;
        };
        for (path, backup) in prepared.staged.rollback() {
            tracing::error!(
                target: "regia_editor::mode2d",
                path = %path.display(),
                backup = %backup.display(),
                "a cancelled tile remap step could not put a file back: its previous bytes are in the staged copy"
            );
        }
    }

    /// The memory phase after the files phase: the open map of the remap (when it is still the
    /// open document), the documents whose files the step replaced, and the report of the files
    /// left alone.
    fn commit(&mut self, world: &mut World, prepared: PreparedStep) {
        let undo = prepared.undo;
        if let Some(open) = &self.open_map {
            Self::write_open_map(world, open, undo);
        }
        for (path, map) in prepared.report.open_updates {
            Self::show_replaced_file(world, &path, map);
        }
        let step = step_name(undo);
        for skipped in &prepared.report.skipped {
            tracing::warn!(
                target: "regia_editor::mode2d",
                path = %skipped.path.display(),
                "tile remap {step} left the file untouched: {}",
                skipped.reason.text()
            );
        }
        if let Some(skipped) = prepared.report.skipped.first() {
            let note = format!(
                "Remap {step} left {} untouched: {}.",
                skipped.path.display(),
                skipped.reason.text()
            );
            world.get_resource_or_insert_with(MaintenanceState::default).error = Some(note);
        }
    }

    /// Undoes or reapplies the remap. After a prepared step of the same direction this is the
    /// memory phase only. Without one (the first application, a group abort) the files phase runs
    /// here; when it fails the open map is left as it is too, so memory and files stay on the
    /// same side of the remap.
    fn step(&mut self, world: &mut World, undo: bool) {
        let prepared = match self.prepared.take() {
            Some(prepared) if prepared.undo == undo => prepared,
            other => {
                if let Some(mut other) = other {
                    other.staged.rollback();
                }
                match self.replace_files(world, undo) {
                    Ok(prepared) => prepared,
                    Err(err) => {
                        report_failed_files(world, undo, &err);
                        return;
                    }
                }
            }
        };
        self.commit(world, prepared);
    }

    /// Replaces the open map in memory with its state after (`undo` is `false`) or before the
    /// remap. Skipped when the remapped map is no longer the open document.
    fn write_open_map(world: &mut World, open: &OpenMapRemapDelta, undo: bool) {
        let Some(mut mode) = world.get_resource_mut::<Mode2d>() else {
            return;
        };
        let mode = &mut *mode;
        let Some(doc) = mode.doc.as_mut().filter(|d| same_path(&d.path, &open.path)) else {
            tracing::warn!(
                target: "regia_editor::mode2d",
                "tile remap on {} skipped: another map is loaded",
                open.path.display()
            );
            return;
        };
        doc.map = (**if undo { &open.before } else { &open.after }).clone();
        doc.dirty = true;
        // The brush and the stamp go back to what they were before the remap, or forward to
        // what the remap made of them, only while the mode still shows the side this step
        // leaves: a remap is not invertible (a target may already exist, two sources may share
        // one target, a rule may erase), so the earlier state is kept, not recomputed from the
        // rules.
        let (brush_was, brush_now, stamp_was, stamp_now) = if undo {
            (
                &open.brush_after,
                &open.brush_before,
                &open.stamp_after,
                &open.stamp_before,
            )
        } else {
            (
                &open.brush_before,
                &open.brush_after,
                &open.stamp_before,
                &open.stamp_after,
            )
        };
        if mode.brush == *brush_was {
            mode.brush.clone_from(brush_now);
        }
        if mode.stamp == *stamp_was {
            mode.stamp.clone_from(stamp_now);
        }
    }

    /// Makes the open document show `map`, the content its file was just replaced with. The
    /// document is clean afterwards, as after a load: a save would write what is on disk.
    fn show_replaced_file(world: &mut World, path: &Path, map: TileMapAsset) {
        let Some(mut mode) = world.get_resource_mut::<Mode2d>() else {
            return;
        };
        let mode = &mut *mode;
        if let Some(doc) = mode.doc.as_mut().filter(|d| same_path(&d.path, path)) {
            doc.map = map;
            doc.dirty = false;
            mode.disk = crate::atomic_write::DiskBase::read(&doc.path).ok();
            mode.disk_conflict = false;
        }
    }
}

impl EditorCommand for TileRemapCommand {
    fn prepare_apply(&mut self, world: &mut World) -> Result<(), StepFailure> {
        self.prepare(world, false)
    }

    fn prepare_revert(&mut self, world: &mut World) -> Result<(), StepFailure> {
        self.prepare(world, true)
    }

    fn unprepare(&mut self) {
        self.cancel_prepared();
    }

    fn apply(&mut self, world: &mut World) {
        self.step(world, false);
    }

    fn revert(&mut self, world: &mut World) {
        self.step(world, true);
    }

    fn merge(&mut self, _next: &dyn EditorCommand) -> bool {
        false
    }

    fn description(&self) -> String {
        self.what.clone()
    }
}

fn same_path(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => false,
    }
}

/// Applies `rules` across the open map (when `include_open_map` is `true` or its path appears in
/// `map_paths`) and every `.tilemap.ron` listed in `map_paths`.
///
/// Validates every target map before writing anything. When `preview` is `false` and at least one
/// cell or tile object changed, replaces every modified external map file as one step: every
/// temporary file is written before the first file is replaced, and a failed write returns here
/// with every file untouched. It then updates the open map in memory and pushes one
/// [`TileRemapCommand`] onto the global [`UndoStack`]. An undo or a redo replaces the files
/// first, and changes nothing (the history does not move) when a file cannot be read or
/// replaced; it leaves a file alone when its bytes are no longer what the remap wrote or when it
/// is the open document with unsaved edits. A file it rewrites that is the clean open document
/// is what the document shows afterwards.
///
/// The second value of the pair is the pushed command's description, or `None` for a preview or
/// when no cell or tile object matched (nothing is pushed then).
///
/// # Errors
///
/// [`Mode2dError::NoMap`] when no target maps are provided and no map is open,
/// [`Mode2dError::NotTilemapRon`], [`Mode2dError::Load`], [`Mode2dError::BadParams`], or
/// [`Mode2dError::Save`].
pub fn execute_tile_remap(
    world: &mut World,
    rules: &[RemapRule],
    map_paths: &[PathBuf],
    include_open_map: bool,
    preview: bool,
) -> Result<(Vec<MapRemapSummary>, Option<String>), Mode2dError> {
    if rules.is_empty() {
        return Err(Mode2dError::BadParams("add at least one remap rule first".into()));
    }
    if map_paths.len() > MAX_REMAP_MAPS {
        return Err(Mode2dError::BadParams(format!(
            "cannot remap more than {MAX_REMAP_MAPS} maps in one call"
        )));
    }
    let open_doc = world
        .get_resource::<Mode2d>()
        .and_then(|m| m.doc.as_ref())
        .map(|d| (d.path.clone(), d.map.clone()));

    if map_paths.is_empty() && (!include_open_map || open_doc.is_none()) {
        return Err(Mode2dError::NoMap);
    }

    let mut open_requested = include_open_map && open_doc.is_some();
    let mut external_paths: Vec<PathBuf> = Vec::new();
    for path in map_paths {
        if !is_tilemap_ron(path) {
            return Err(Mode2dError::NotTilemapRon(path.display().to_string()));
        }
        if let Some((open_path, _)) = &open_doc
            && same_path(path, open_path)
        {
            open_requested = true;
            continue;
        }
        if !external_paths.iter().any(|existing| same_path(existing, path)) {
            external_paths.push(path.clone());
        }
    }

    let mut summaries = Vec::new();
    let mut open_delta: Option<OpenMapRemapDelta> = None;
    let mut disk_deltas: Vec<DiskMapRemapDelta> = Vec::new();

    if open_requested && let Some((open_path, open_map)) = open_doc {
        let remapped = apply_remap_to_map(&open_map, rules)?;
        summaries.push(MapRemapSummary {
            path: open_path.clone(),
            is_open: true,
            cells_changed: remapped.cells_changed,
            objects_changed: remapped.objects_changed,
        });
        if remapped.cells_changed > 0 || remapped.objects_changed > 0 {
            let (brush_before, stamp_before) = world.get_resource::<Mode2d>().map_or_else(
                || (Brush2d::Tile(1), None),
                |mode| (mode.brush.clone(), mode.stamp.clone()),
            );
            let brush_after = remapped_brush(&brush_before, &remapped.gid_forward);
            let stamp_after = stamp_before
                .as_ref()
                .map(|stamp| remapped_stamp(stamp, &remapped.gid_forward));
            open_delta = Some(OpenMapRemapDelta {
                path: open_path,
                before: Box::new(open_map),
                after: Box::new(remapped.after),
                brush_before,
                brush_after,
                stamp_before,
                stamp_after,
            });
        }
    }

    for path in external_paths {
        let before_ron = read_limited(&path).map_err(Mode2dError::Load)?;
        let before_map = TileMapAsset::from_ron(&before_ron)
            .map_err(|e| Mode2dError::Load(format!("{}: {e}", path.display())))?;
        let remapped = apply_remap_to_map(&before_map, rules)?;
        summaries.push(MapRemapSummary {
            path: path.clone(),
            is_open: false,
            cells_changed: remapped.cells_changed,
            objects_changed: remapped.objects_changed,
        });
        if remapped.cells_changed > 0 || remapped.objects_changed > 0 {
            let after_ron = remapped
                .after
                .to_ron()
                .map_err(|e| Mode2dError::Save(format!("{}: {e}", path.display())))?;
            disk_deltas.push(DiskMapRemapDelta {
                path,
                before_ron,
                after_ron,
            });
        }
    }

    if preview {
        return Ok((summaries, None));
    }

    let total_changed: usize = summaries
        .iter()
        .map(|s| s.cells_changed + s.objects_changed)
        .sum();
    if total_changed == 0 {
        return Ok((summaries, None));
    }

    let touched_maps = usize::from(open_delta.is_some()) + disk_deltas.len();
    let what = format!("Remap {total_changed} tiles across {touched_maps} map(s)");
    let mut command = TileRemapCommand {
        open_map: open_delta,
        disk_maps: disk_deltas,
        what: what.clone(),
        prepared: None,
    };
    // The files go first: a failed write returns the error here, with every file untouched, the
    // open map not yet edited and nothing on the undo stack.
    let (report, staged) = run_disk_transaction(
        &command.disk_maps,
        false,
        ChangedFile::Refuse,
        None,
        &DiskOps::REAL,
    )?;
    command.commit(
        world,
        PreparedStep {
            undo: false,
            report,
            staged,
        },
    );
    let boxed: Box<dyn EditorCommand> = Box::new(command);
    let mut stack = world.get_resource_or_insert_with::<UndoStack>(UndoStack::new);
    stack.push(boxed);
    stack.seal();
    Ok((summaries, Some(what)))
}

/// Scans `root/assets` (or `root`) for `.tilemap.ron` files on demand, bounded in depth and entry
/// count so UI interactions stay responsive. Never called per frame.
#[must_use]
pub fn discover_project_maps(root: &Path) -> Vec<String> {
    let base = if root.join("assets").is_dir() {
        root.join("assets")
    } else {
        root.to_path_buf()
    };
    let mut out = Vec::new();
    let mut stack = vec![(base, 0usize)];
    let mut visited = 0usize;
    while let Some((dir, depth)) = stack.pop() {
        if visited >= MAX_MAP_SCAN_ENTRIES || out.len() >= MAX_REMAP_MAPS {
            break;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            visited += 1;
            if visited >= MAX_MAP_SCAN_ENTRIES || out.len() >= MAX_REMAP_MAPS {
                break;
            }
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
            if name.starts_with('.') {
                continue;
            }
            match entry.file_type() {
                Ok(t) if t.is_dir() && depth < MAX_MAP_SCAN_DEPTH => stack.push((path, depth + 1)),
                Ok(t) if t.is_file() && name.ends_with(".tilemap.ron") => {
                    out.push(relative_path(root, &path));
                }
                _ => {}
            }
        }
    }
    out.sort();
    out
}

// ---- 2D tab UI (view state off the undo stack) ----------------------------------------------

/// Editable row in the 2D tab's **Tile ID remap table** form.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemapRowDraft {
    /// When `true`, addresses tiles by tileset name + local tile ID instead of base GID.
    pub by_tileset: bool,
    /// Source base GID (when `!by_tileset`).
    pub from_gid: u32,
    /// Destination base GID (0 = erase, when `!by_tileset`).
    pub to_gid: u32,
    /// Source tileset name (when `by_tileset`).
    pub from_tileset: String,
    /// Source local tile ID (when `by_tileset`).
    pub from_tile: u32,
    /// Clear matched tiles instead of writing a target tile (when `by_tileset`).
    pub erase: bool,
    /// Destination tileset name (when `by_tileset && !erase`).
    pub to_tileset: String,
    /// Destination local tile ID (when `by_tileset && !erase`).
    pub to_tile: u32,
}

impl Default for RemapRowDraft {
    fn default() -> Self {
        Self {
            by_tileset: false,
            from_gid: 1,
            to_gid: 1,
            from_tileset: String::new(),
            from_tile: 0,
            erase: false,
            to_tileset: String::new(),
            to_tile: 0,
        }
    }
}

impl RemapRowDraft {
    /// Converts this UI draft row into a [`RemapRule`].
    #[must_use]
    pub fn to_rule(&self) -> RemapRule {
        if self.by_tileset {
            let from = RemapSource::TilesetTile {
                tileset: self.from_tileset.trim().to_string(),
                tile: self.from_tile,
            };
            let to = if self.erase {
                RemapTarget::Erase
            } else {
                RemapTarget::TilesetTile {
                    tileset: self.to_tileset.trim().to_string(),
                    tile: self.to_tile,
                }
            };
            RemapRule { from, to }
        } else {
            RemapRule {
                from: RemapSource::Gid(self.from_gid),
                to: if self.to_gid == 0 {
                    RemapTarget::Erase
                } else {
                    RemapTarget::Gid(self.to_gid)
                },
            }
        }
    }
}

/// View state of the **Tileset maintenance** section (never on the undo stack).
#[derive(Resource, Debug)]
pub struct MaintenanceState {
    /// Selected tileset indices for **Merge atlases**.
    pub selected_sets: BTreeSet<usize>,
    /// Output tileset name.
    pub merge_name: String,
    /// Output PNG path (project-relative or absolute).
    pub output_image: String,
    /// Output columns (0 = automatic near-square grid).
    pub merge_columns: u32,
    /// Skip empty unused tiles during merge.
    pub skip_empty: bool,
    /// Remove source tilesets and remap map layers on merge.
    pub remove_sources: bool,
    /// Allow overwriting an existing output PNG file.
    pub overwrite_image: bool,
    /// Summary of the last merge preview or apply.
    pub merge_summary: Option<String>,
    /// Rules generated by the last merge (can be loaded into the remap table).
    pub last_merge_rules: Vec<RemapRowDraft>,
    /// Editable remap table rules.
    pub remap_rows: Vec<RemapRowDraft>,
    /// Apply remap table to the currently open map.
    pub include_open_map: bool,
    /// Project `.tilemap.ron` paths discovered by the last **Scan project maps** click.
    pub project_maps: Vec<String>,
    /// Selected external project maps for cross-map remapping.
    pub selected_maps: BTreeSet<String>,
    /// Summary of the last remap preview or apply.
    pub remap_summary: Option<String>,
    /// Last error reported by the maintenance section.
    pub error: Option<String>,
}

impl Default for MaintenanceState {
    fn default() -> Self {
        Self {
            selected_sets: BTreeSet::new(),
            merge_name: String::new(),
            output_image: "assets/tiles/merged.png".into(),
            merge_columns: 0,
            skip_empty: false,
            remove_sources: true,
            overwrite_image: false,
            merge_summary: None,
            last_merge_rules: Vec::new(),
            remap_rows: Vec::new(),
            include_open_map: true,
            project_maps: Vec::new(),
            selected_maps: BTreeSet::new(),
            remap_summary: None,
            error: None,
        }
    }
}

pub(crate) enum MaintAction {
    PreviewMerge,
    ApplyMerge,
    LoadMergeIntoRemap,
    ScanMaps,
    PreviewRemap,
    ApplyRemap,
}

fn project_root(world: &World) -> PathBuf {
    crate::mesh_source::project_root(world).unwrap_or_else(|| crate::agent_ext::agent_root(world))
}

fn resolve_ui_path(root: &Path, text: &str) -> PathBuf {
    let p = Path::new(text.trim());
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        root.join(p)
    }
}

fn apply_action(world: &mut World, state: &mut MaintenanceState, action: MaintAction) {
    let root = project_root(world);
    match action {
        MaintAction::PreviewMerge | MaintAction::ApplyMerge => {
            let preview = matches!(action, MaintAction::PreviewMerge);
            let options = MergeOptions {
                tilesets: state.selected_sets.iter().copied().collect(),
                name: state.merge_name.clone(),
                output_image: resolve_ui_path(&root, &state.output_image),
                columns: (state.merge_columns > 0).then_some(state.merge_columns),
                skip_empty: state.skip_empty,
                remove_sources: state.remove_sources,
                overwrite: state.overwrite_image,
            };
            match execute_atlas_merge(world, &options, preview) {
                Ok((plan, _)) => {
                    state.error = None;
                    state.last_merge_rules = plan
                        .mappings
                        .iter()
                        .map(|m| RemapRowDraft {
                            by_tileset: false,
                            from_gid: m.from_gid,
                            to_gid: m.to_gid,
                            from_tileset: m.from_tileset.clone(),
                            from_tile: m.from_tile,
                            erase: false,
                            to_tileset: plan.merged_tileset.name.clone(),
                            to_tile: m.to_tile,
                        })
                        .collect();
                    state.merge_summary = Some(if preview {
                        tr!(
                            "ed-mode2d-maintenance-merge-preview-summary",
                            "Preview: { $tiles } tiles ({ $w }x{ $h } px, { $cols } cols), { $cells } cells / { $objects } objects remapped",
                            tiles = plan.merged_tileset.tile_count,
                            w = plan.image.width,
                            h = plan.image.height,
                            cols = plan.merged_tileset.columns,
                            cells = plan.remapped_cells,
                            objects = plan.remapped_objects
                        )
                    } else {
                        tr!(
                            "ed-mode2d-maintenance-merge-applied-summary",
                            "Merged: { $tiles } tiles ({ $w }x{ $h } px, { $cols } cols), { $cells } cells / { $objects } objects remapped",
                            tiles = plan.merged_tileset.tile_count,
                            w = plan.image.width,
                            h = plan.image.height,
                            cols = plan.merged_tileset.columns,
                            cells = plan.remapped_cells,
                            objects = plan.remapped_objects
                        )
                    });
                    if !preview {
                        state.selected_sets.clear();
                    }
                }
                Err(err) => state.error = Some(err.to_string()),
            }
        }
        MaintAction::LoadMergeIntoRemap => {
            state.remap_rows.clone_from(&state.last_merge_rules);
            state.error = None;
        }
        MaintAction::ScanMaps => {
            state.project_maps = discover_project_maps(&root);
            state
                .selected_maps
                .retain(|p| state.project_maps.binary_search(p).is_ok());
            state.error = None;
        }
        MaintAction::PreviewRemap | MaintAction::ApplyRemap => {
            let preview = matches!(action, MaintAction::PreviewRemap);
            let rules: Vec<RemapRule> = state.remap_rows.iter().map(RemapRowDraft::to_rule).collect();
            let paths: Vec<PathBuf> = state.selected_maps.iter().map(|rel| root.join(rel)).collect();
            match execute_tile_remap(world, &rules, &paths, state.include_open_map, preview) {
                Ok((summaries, _)) => {
                    state.error = None;
                    let cells: usize = summaries.iter().map(|s| s.cells_changed).sum();
                    let objects: usize = summaries.iter().map(|s| s.objects_changed).sum();
                    state.remap_summary = Some(if preview {
                        tr!(
                            "ed-mode2d-maintenance-remap-preview-summary",
                            "Preview: { $cells } cells, { $objects } objects across { $maps ->\n    [one] { $maps } map\n   *[other] { $maps } maps\n}",
                            cells = cells,
                            objects = objects,
                            maps = summaries.len()
                        )
                    } else {
                        tr!(
                            "ed-mode2d-maintenance-remap-applied-summary",
                            "Remapped: { $cells } cells, { $objects } objects across { $maps ->\n    [one] { $maps } map\n   *[other] { $maps } maps\n}",
                            cells = cells,
                            objects = objects,
                            maps = summaries.len()
                        )
                    });
                }
                Err(err) => state.error = Some(err.to_string()),
            }
        }
    }
}

/// Draws the **Tileset maintenance** collapsible subsection (nested inside **Tileset editor** in
/// the 2D tab, so the height above the tile palette stays unchanged).
pub(crate) fn draw_section(
    ui: &mut egui::Ui,
    tilesets: &[(String, u32, u32, u32)],
    state: &mut MaintenanceState,
    actions: &mut Vec<MaintAction>,
) {
    let _span = tracing::trace_span!("mode2d.tileset_maintenance").entered();
    state.selected_sets.retain(|&i| i < tilesets.len());

    egui::CollapsingHeader::new(tr!("ed-mode2d-maintenance-title", "Tileset maintenance"))
        .id_salt("mode2d-tileset-maintenance")
        .show(ui, |ui| {
            egui::CollapsingHeader::new(tr!("ed-mode2d-maintenance-merge", "Merge atlases"))
                .id_salt("mode2d-maintenance-merge")
                .show(ui, |ui| {
                    if tilesets.len() < 2 {
                        ui.weak(tr!(
                            "ed-mode2d-maintenance-merge-need-two",
                            "Add at least two tilesets to the map to merge them into one atlas."
                        ));
                    } else {
                        for (i, (name, count, tw, th)) in tilesets.iter().enumerate() {
                            let mut picked = state.selected_sets.contains(&i);
                            let label = tr!(
                                "ed-mode2d-maintenance-merge-set",
                                "{ $name } ({ $count } tiles, { $w }x{ $h })",
                                name = name,
                                count = count,
                                w = tw,
                                h = th
                            );
                            if ui.checkbox(&mut picked, label).changed() {
                                if picked {
                                    state.selected_sets.insert(i);
                                } else {
                                    state.selected_sets.remove(&i);
                                }
                            }
                        }
                        ui.horizontal(|ui| {
                            let label = ui.label(tr!("ed-mode2d-maintenance-merge-name", "Merged name"));
                            ui.add(
                                crate::controls::floor_singleline(ui, &mut state.merge_name)
                                    .desired_width(140.0),
                            )
                            .labelled_by(label.id);
                        });
                        ui.horizontal(|ui| {
                            let label = ui.label(tr!("ed-mode2d-maintenance-output-png", "Output PNG"));
                            ui.add(
                                crate::controls::floor_singleline(ui, &mut state.output_image)
                                    .desired_width(180.0),
                            )
                            .labelled_by(label.id);
                        });
                        ui.horizontal(|ui| {
                            let label = ui.label(tr!("ed-mode2d-maintenance-columns", "Columns (0 = auto)"));
                            ui.add(
                                egui::DragValue::new(&mut state.merge_columns)
                                    .range(0..=1024)
                                    .speed(1.0),
                            )
                            .labelled_by(label.id);
                        });
                        ui.horizontal_wrapped(|ui| {
                            ui.checkbox(
                                &mut state.skip_empty,
                                tr!("ed-mode2d-maintenance-skip-empty", "Skip empty tiles"),
                            );
                            ui.checkbox(
                                &mut state.remove_sources,
                                tr!("ed-mode2d-maintenance-remove-sources", "Replace source tilesets"),
                            );
                            ui.checkbox(
                                &mut state.overwrite_image,
                                tr!("ed-mode2d-maintenance-overwrite", "Overwrite PNG"),
                            );
                        });
                        let enough = state.selected_sets.len() >= 2;
                        ui.horizontal(|ui| {
                            if ui
                                .add_enabled(
                                    enough,
                                    egui::Button::new(tr!(
                                        "ed-mode2d-maintenance-preview-merge",
                                        "Preview merge"
                                    )),
                                )
                                .clicked()
                            {
                                actions.push(MaintAction::PreviewMerge);
                            }
                            if ui
                                .add_enabled(
                                    enough,
                                    egui::Button::new(tr!(
                                        "ed-mode2d-maintenance-apply-merge",
                                        "Merge atlases"
                                    )),
                                )
                                .clicked()
                            {
                                actions.push(MaintAction::ApplyMerge);
                            }
                        });
                        if let Some(summary) = &state.merge_summary {
                            ui.weak(summary);
                        }
                    }
                });

            egui::CollapsingHeader::new(tr!("ed-mode2d-maintenance-remap", "Tile ID remap table"))
                .id_salt("mode2d-maintenance-remap")
                .show(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        if ui
                            .add(crate::controls::floor_button(
                                ui,
                                tr!("ed-mode2d-maintenance-add-rule", "Add rule"),
                            ))
                            .clicked()
                        {
                            state.remap_rows.push(RemapRowDraft::default());
                        }
                        if !state.last_merge_rules.is_empty()
                            && ui
                                .add(crate::controls::floor_button(
                                    ui,
                                    tr!("ed-mode2d-maintenance-from-merge", "Load from last merge"),
                                ))
                                .clicked()
                        {
                            actions.push(MaintAction::LoadMergeIntoRemap);
                        }
                        if !state.remap_rows.is_empty()
                            && ui
                                .add(crate::controls::floor_button(
                                    ui,
                                    tr!("ed-mode2d-maintenance-clear-rules", "Clear rules"),
                                ))
                                .clicked()
                        {
                            state.remap_rows.clear();
                        }
                    });
                    let mut remove_idx = None;
                    let row_height = ui.spacing().interact_size.y + 4.0;
                    if !state.remap_rows.is_empty() {
                        egui::ScrollArea::vertical()
                            .id_salt("mode2d-maintenance-remap-rows")
                            .max_height(160.0)
                            .show_rows(ui, row_height, state.remap_rows.len(), |ui, range| {
                                for (idx, row) in state
                                    .remap_rows
                                    .iter_mut()
                                    .enumerate()
                                    .skip(range.start)
                                    .take(range.len())
                                {
                                    ui.push_id(idx, |ui| {
                                        ui.horizontal(|ui| {
                                            ui.checkbox(
                                                &mut row.by_tileset,
                                                tr!("ed-mode2d-maintenance-by-tileset", "By tileset"),
                                            );
                                            if row.by_tileset {
                                                let from_lbl =
                                                    ui.label(tr!("ed-mode2d-maintenance-from", "From"));
                                                ui.add(
                                                    crate::controls::floor_singleline(
                                                        ui,
                                                        &mut row.from_tileset,
                                                    )
                                                    .desired_width(64.0),
                                                )
                                                .labelled_by(from_lbl.id);
                                                ui.add(egui::DragValue::new(&mut row.from_tile).speed(1.0))
                                                    .labelled_by(from_lbl.id);
                                                ui.checkbox(
                                                    &mut row.erase,
                                                    tr!("ed-mode2d-maintenance-erase", "Erase"),
                                                );
                                                if !row.erase {
                                                    let to_lbl =
                                                        ui.label(tr!("ed-mode2d-maintenance-to", "To"));
                                                    ui.add(
                                                        crate::controls::floor_singleline(
                                                            ui,
                                                            &mut row.to_tileset,
                                                        )
                                                        .desired_width(64.0),
                                                    )
                                                    .labelled_by(to_lbl.id);
                                                    ui.add(egui::DragValue::new(&mut row.to_tile).speed(1.0))
                                                        .labelled_by(to_lbl.id);
                                                }
                                            } else {
                                                let from_lbl = ui
                                                    .label(tr!("ed-mode2d-maintenance-from-gid", "From GID"));
                                                ui.add(
                                                    egui::DragValue::new(&mut row.from_gid)
                                                        .range(1..=GID_MASK)
                                                        .speed(1.0),
                                                )
                                                .labelled_by(from_lbl.id);
                                                let to_lbl = ui.label(tr!(
                                                    "ed-mode2d-maintenance-to-gid",
                                                    "To GID (0=erase)"
                                                ));
                                                ui.add(
                                                    egui::DragValue::new(&mut row.to_gid)
                                                        .range(0..=GID_MASK)
                                                        .speed(1.0),
                                                )
                                                .labelled_by(to_lbl.id);
                                            }
                                            if ui
                                                .add(crate::controls::floor_button(
                                                    ui,
                                                    tr!("ed-mode2d-maintenance-remove-rule", "Remove"),
                                                ))
                                                .clicked()
                                            {
                                                remove_idx = Some(idx);
                                            }
                                        });
                                    });
                                }
                            });
                    }
                    if let Some(idx) = remove_idx {
                        state.remap_rows.remove(idx);
                    }
                    ui.horizontal(|ui| {
                        ui.checkbox(
                            &mut state.include_open_map,
                            tr!("ed-mode2d-maintenance-open-map", "Current open map"),
                        );
                        if ui
                            .add(crate::controls::floor_button(
                                ui,
                                tr!("ed-mode2d-maintenance-scan-maps", "Scan project maps"),
                            ))
                            .clicked()
                        {
                            actions.push(MaintAction::ScanMaps);
                        }
                    });
                    if !state.project_maps.is_empty() {
                        egui::ScrollArea::vertical()
                            .id_salt("mode2d-maintenance-project-maps")
                            .max_height(120.0)
                            .show_rows(ui, row_height, state.project_maps.len(), |ui, range| {
                                for path in &state.project_maps[range] {
                                    let mut checked = state.selected_maps.contains(path);
                                    if ui.checkbox(&mut checked, path).changed() {
                                        if checked {
                                            state.selected_maps.insert(path.clone());
                                        } else {
                                            state.selected_maps.remove(path);
                                        }
                                    }
                                }
                            });
                    }
                    let can_run = !state.remap_rows.is_empty()
                        && (state.include_open_map || !state.selected_maps.is_empty());
                    ui.horizontal(|ui| {
                        if ui
                            .add_enabled(
                                can_run,
                                egui::Button::new(tr!(
                                    "ed-mode2d-maintenance-preview-remap",
                                    "Preview remap"
                                )),
                            )
                            .clicked()
                        {
                            actions.push(MaintAction::PreviewRemap);
                        }
                        if ui
                            .add_enabled(
                                can_run,
                                egui::Button::new(tr!("ed-mode2d-maintenance-apply-remap", "Apply remap")),
                            )
                            .clicked()
                        {
                            actions.push(MaintAction::ApplyRemap);
                        }
                    });
                    if let Some(summary) = &state.remap_summary {
                        ui.weak(summary);
                    }
                });

            if let Some(error) = &state.error {
                let kib_status_color_1 = theme::tone(ui.ctx(), Tone::Error, ui.visuals().error_fg_color);
                ui.colored_label(
                    kib_status_color_1,
                    crate::controls::status_line(crate::theme::Tone::Error, error),
                );
            }
        });
}

/// Applies queued maintenance actions once per egui frame.
pub(crate) fn apply_actions(
    ctx: &egui::Context,
    world: &mut World,
    state: &mut MaintenanceState,
    actions: Vec<MaintAction>,
) {
    if !actions.is_empty()
        && super::first_apply_this_frame(ctx, egui::Id::new("mode2d-tileset-maint-applied"))
    {
        for action in actions {
            apply_action(world, state, action);
        }
    }
}

// ---- Agent surface --------------------------------------------------------------------------

fn parse_tileset_ref(map: &TileMapAsset, value: &Value) -> Result<usize, RpcError> {
    let idx = match value {
        Value::String(name) => map.tilesets.iter().position(|s| s.name == *name),
        other => other.as_u64().and_then(|i| usize::try_from(i).ok()),
    };
    idx.filter(|&i| i < map.tilesets.len())
        .ok_or_else(|| bad(format!("unknown tileset {value}")))
}

fn parse_u32_field(obj: &serde_json::Map<String, Value>, key: &str) -> Result<Option<u32>, RpcError> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .map(Some)
            .ok_or_else(|| bad(format!("`{key}` must be a non-negative integer"))),
    }
}

fn parse_remap_rule(value: &Value) -> Result<RemapRule, RpcError> {
    let Some(obj) = value.as_object() else {
        return Err(bad("each remap entry must be an object"));
    };
    let from = if let Some(gid) = parse_u32_field(obj, "from_gid")? {
        RemapSource::Gid(gid)
    } else if let Some(tileset) = obj.get("from_tileset").and_then(Value::as_str) {
        let tile = parse_u32_field(obj, "from_tile")?
            .ok_or_else(|| bad("`from_tile` is required with `from_tileset`"))?;
        RemapSource::TilesetTile {
            tileset: tileset.to_string(),
            tile,
        }
    } else {
        return Err(bad(
            "each remap entry requires `from_gid` or (`from_tileset`, `from_tile`)",
        ));
    };

    let to = if obj.get("erase").and_then(Value::as_bool).unwrap_or(false) {
        RemapTarget::Erase
    } else if let Some(gid) = parse_u32_field(obj, "to_gid")? {
        if gid == 0 {
            RemapTarget::Erase
        } else {
            RemapTarget::Gid(gid)
        }
    } else if let Some(tileset) = obj.get("to_tileset").and_then(Value::as_str) {
        let tile =
            parse_u32_field(obj, "to_tile")?.ok_or_else(|| bad("`to_tile` is required with `to_tileset`"))?;
        RemapTarget::TilesetTile {
            tileset: tileset.to_string(),
            tile,
        }
    } else if obj.get("to_gid").is_some_and(Value::is_null) || obj.get("to_tile").is_some_and(Value::is_null)
    {
        RemapTarget::Erase
    } else {
        return Err(bad(
            "each remap entry requires `to_gid` (0/null to erase), (`to_tileset`, `to_tile`), or `erase: true`",
        ));
    };

    Ok(RemapRule { from, to })
}

/// `editor.tileset_merge`.
fn agent_tileset_merge(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let map = world
        .get_resource::<Mode2d>()
        .and_then(|m| m.doc.as_ref())
        .map(|d| d.map.clone())
        .ok_or_else(|| mode2d_error(&Mode2dError::NoMap))?;
    let raw_sets = params
        .get("tilesets")
        .and_then(Value::as_array)
        .ok_or_else(|| bad("`tilesets` is a list of two or more tileset names or indices"))?;
    let mut tilesets = Vec::with_capacity(raw_sets.len());
    for entry in raw_sets {
        tilesets.push(parse_tileset_ref(&map, entry)?);
    }
    let output_str = str_param(params, "output_image").ok_or_else(|| bad("`output_image` is required"))?;
    let output_image = resolve_path(world, "output_image", output_str)?;
    let columns = match params.get("columns") {
        None | Some(Value::Null) => None,
        Some(v) => Some(
            v.as_u64()
                .and_then(|n| u32::try_from(n).ok())
                .ok_or_else(|| bad("`columns` must be a positive integer"))?,
        ),
    };
    let options = MergeOptions {
        tilesets,
        name: str_param(params, "name").unwrap_or("").to_string(),
        output_image,
        columns,
        skip_empty: params.get("skip_empty").and_then(Value::as_bool).unwrap_or(false),
        remove_sources: params
            .get("remove_sources")
            .and_then(Value::as_bool)
            .unwrap_or(true),
        overwrite: params.get("overwrite").and_then(Value::as_bool).unwrap_or(false),
    };
    let preview = params.get("preview").and_then(Value::as_bool).unwrap_or(false);
    let (plan, done) = execute_atlas_merge(world, &options, preview).map_err(|e| mode2d_error(&e))?;
    let undo_depth = world.get_resource::<UndoStack>().map_or(0, UndoStack::undo_depth);
    let set = &plan.merged_tileset;
    Ok(json!({
        "done": done,
        "preview": preview,
        "tileset": {
            "name": set.name,
            "image": set.image,
            "tile_size": [set.tile_width, set.tile_height],
            "columns": set.columns,
            "tile_count": set.tile_count,
            "first_gid": set.first_gid,
        },
        "image_size": [plan.image.width, plan.image.height],
        "sources": plan.source_names,
        "remapped_cells": plan.remapped_cells,
        "remapped_objects": plan.remapped_objects,
        "mappings": plan.mappings.iter().map(|m| json!({
            "from_tileset": m.from_tileset,
            "from_tile": m.from_tile,
            "from_gid": m.from_gid,
            "to_tile": m.to_tile,
            "to_gid": m.to_gid,
        })).collect::<Vec<_>>(),
        "undo_depth": undo_depth,
    }))
}

/// `editor.tileset_remap`.
fn agent_tileset_remap(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let raw_entries = params
        .get("entries")
        .and_then(Value::as_array)
        .ok_or_else(|| bad("`entries` is a non-empty list of remap rules"))?;
    let mut rules = Vec::with_capacity(raw_entries.len());
    for entry in raw_entries {
        rules.push(parse_remap_rule(entry)?);
    }
    let has_maps_param = params.get("maps").is_some_and(|v| !v.is_null());
    let mut map_paths = Vec::new();
    if let Some(arr) = params.get("maps").and_then(Value::as_array) {
        for item in arr {
            let s = item
                .as_str()
                .ok_or_else(|| bad("each entry in `maps` must be a path string"))?;
            map_paths.push(resolve_path(world, "maps", s)?);
        }
    } else if has_maps_param {
        return Err(bad("`maps` must be an array of `.tilemap.ron` paths"));
    }
    let include_open_map = params
        .get("include_open_map")
        .and_then(Value::as_bool)
        .unwrap_or(!has_maps_param);
    let preview = params.get("preview").and_then(Value::as_bool).unwrap_or(false);
    let (summaries, done) = execute_tile_remap(world, &rules, &map_paths, include_open_map, preview)
        .map_err(|e| mode2d_error(&e))?;
    let root = project_root(world);
    let total_cells: usize = summaries.iter().map(|s| s.cells_changed).sum();
    let total_objects: usize = summaries.iter().map(|s| s.objects_changed).sum();
    let undo_depth = world.get_resource::<UndoStack>().map_or(0, UndoStack::undo_depth);
    Ok(json!({
        "done": done,
        "preview": preview,
        "total_cells": total_cells,
        "total_objects": total_objects,
        "maps": summaries.iter().map(|s| json!({
            "path": relative_path(&root, &s.path),
            "open": s.is_open,
            "cells_changed": s.cells_changed,
            "objects_changed": s.objects_changed,
        })).collect::<Vec<_>>(),
        "undo_depth": undo_depth,
    }))
}

const MERGE_PARAMS: &[ParamSchema] = &[
    param(
        "tilesets",
        "array",
        true,
        "Two or more tileset names or indices of the open 2D map, in merge order.",
    ),
    param(
        "output_image",
        "string",
        true,
        "Destination `.png` path (project-relative) for the combined atlas image.",
    ),
    param(
        "name",
        "string",
        false,
        "Name of the merged tileset (default: `<first>_merged`).",
    ),
    param(
        "columns",
        "integer",
        false,
        "Columns in the merged atlas (default: near-square compact grid).",
    ),
    param(
        "skip_empty",
        "boolean",
        false,
        "Skip source cells with no visible pixels, no tile metadata and no usage in the map.",
    ),
    param(
        "remove_sources",
        "boolean",
        false,
        "Remove merged source tilesets and remap map cells/objects (default true).",
    ),
    param(
        "overwrite",
        "boolean",
        false,
        "Allow overwriting an existing `output_image` file (default false).",
    ),
    param(
        "preview",
        "boolean",
        false,
        "Compute the layout and mapping without writing the PNG or editing the map.",
    ),
];

const REMAP_PARAMS: &[ParamSchema] = &[
    param(
        "entries",
        "array",
        true,
        "Remap rules: `{from_gid, to_gid}` or `{from_tileset, from_tile, to_tileset?, to_tile?, erase?}`. \
         Rules apply simultaneously in a single pass, preserving flip bits. Numeric GIDs are checked per \
         map by number only: in a map with another tileset layout the same numbers can name other tiles.",
    ),
    param(
        "maps",
        "array",
        false,
        "Project-relative `.tilemap.ron` paths to remap (omitted: current open map only).",
    ),
    param(
        "include_open_map",
        "boolean",
        false,
        "Also remap the currently open 2D map (default true when `maps` is omitted, false otherwise unless listed).",
    ),
    param(
        "preview",
        "boolean",
        false,
        "Count affected cells and objects per map without editing any map or file.",
    ),
];

/// Agent methods for tileset maintenance (`editor.tileset_merge`, `editor.tileset_remap`).
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![
        (
            MethodSchema {
                name: "editor.tileset_merge",
                tool: "tileset_merge",
                description: "Merges two or more tilesets of the open 2D map into one atlas PNG, preserves tile \
                    metadata (shapes, properties, animations, alternatives, scene path), remaps cells and tile \
                    objects with flip bits preserved, and pushes one undo entry. output_image must not be the image \
                    of a tileset of the open map (whatever overwrite says). preview computes the plan without \
                    writing. Errors in data.mode2d_error: mode2d_no_map, mode2d_bad_params, mode2d_load_failed, \
                    mode2d_save_failed.",
                params: MERGE_PARAMS,
                result: "{ done, preview, tileset: { name, image, tile_size, columns, tile_count, first_gid }, \
                    image_size, sources, remapped_cells, remapped_objects, mappings, undo_depth }",
                mutating: true,
                permission: Permission::EditScene,
            },
            agent_tileset_merge as Handler,
        ),
        (
            MethodSchema {
                name: "editor.tileset_remap",
                tool: "tileset_remap",
                description: "Applies a tile ID remap table simultaneously across the open 2D map and any listed \
                    project .tilemap.ron files as one undo entry. Every modified file is replaced only after all \
                    temporary files are written (a failed write changes nothing and pushes nothing); undo and \
                    redo replace the files before the open map changes, do not run when a file cannot be read or \
                    replaced (editor.undo and editor.redo then answer refused step_failed), and leave a file \
                    alone when its bytes are no longer what the remap wrote. Flip bits are preserved \
                    for non-zero targets; target 0 or erase clears cells. done is null for a preview or when no cell \
                    matched. Errors in data.mode2d_error: mode2d_no_map, mode2d_bad_params, \
                    mode2d_not_tilemap_ron, mode2d_load_failed, mode2d_save_failed.",
                params: REMAP_PARAMS,
                result: "{ done, preview, total_cells, total_objects, maps: [{ path, open, cells_changed, \
                    objects_changed }], undo_depth }",
                mutating: true,
                permission: Permission::EditScene,
            },
            agent_tileset_remap as Handler,
        ),
    ]
}

#[cfg(test)]
#[path = "tileset_maintenance_tests.rs"]
mod tests;
