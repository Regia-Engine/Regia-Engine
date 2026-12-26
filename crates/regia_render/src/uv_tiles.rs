// SPDX-License-Identifier: MPL-2.0
//! Runtime 1001-based multi-tile (UDIM) texture sets and atlas sampling (ADR-16593).
//!
//! Each tile is addressed by its 1001-based UDIM id (`1001 + u_tile + 10 * v_tile`, `0 <= u_tile < 10`,
//! `0 <= v_tile < 10`), matching [`UvTileGrid`] in the forward, mobile and shadow shaders and the
//! UV editor's 1001-based tile layout.
//!
//! [`UvTileSet::apply_to_material`] packs each populated slot (`Albedo`, `Normal`, `Occlusion`,
//! `Emissive`) into a uniform `cols × rows` multi-tile atlas on [`crate::LabMaterial`] (filling
//! absent tiles inside the grid with the slot's neutral fallback and using power-of-two cell
//! extents so mip levels up to each cell's resolution stay strictly within their tile). In the
//! shaders, multi-tile slots remap `(u, v)` to `(tile + clamp(local, inset, 1 - inset)) / grid`
//! and scale screen-space gradients by `1 / grid` through `textureSampleGrad`, preventing
//! bilinear seam bleeding and mip discontinuity spikes across tile borders.
//!
//! [`sample_atlas_linear`] and [`sample_atlas_srgb_u8`] evaluate the exact same tile lookup,
//! half-texel inset clamp, bilinear filter and sRGB/Unorm decode on the CPU so editor preview
//! sampling and runtime GPU rendering match on every tile.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use thiserror::Error;

use crate::{LabMaterial, LabTexture};

/// First UDIM tile identifier (`u_tile = 0, v_tile = 0`, covering `[0, 1) × [0, 1)`).
pub const FIRST_UV_TILE_ID: u32 = 1001;

/// Maximum horizontal tiles per UDIM row (`u_tile in 0..10`).
pub const MAX_UV_TILE_COLS: u32 = 10;

/// Maximum vertical tile rows supported by runtime multi-tile atlases (`v_tile in 0..10`).
pub const MAX_UV_TILE_ROWS: u32 = 10;

/// Highest UDIM tile identifier accepted (`1001 + 9 + 10 * 9 = 1100`).
pub const MAX_UV_TILE_ID: u32 = FIRST_UV_TILE_ID + (MAX_UV_TILE_COLS - 1) + 10 * (MAX_UV_TILE_ROWS - 1);

/// Maximum packed atlas dimension in pixels on either axis (safe across Vulkan, DX12, Metal and
/// Android).
pub const MAX_UV_TILE_ATLAS_DIM: u32 = 8192;

/// Material texture slot participating in 1001-based multi-tile UV sampling.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum UvTileSlot {
    /// Base colour (sRGB RGBA8).
    Albedo = 0,
    /// Tangent-space normal map (linear RGBA8).
    Normal = 1,
    /// Occlusion / packed ORM map (linear RGBA8).
    Occlusion = 2,
    /// Emissive map (sRGB RGBA8).
    Emissive = 3,
}

impl UvTileSlot {
    /// All four multi-tile material slots in shader bit order.
    pub const ALL: [Self; 4] = [Self::Albedo, Self::Normal, Self::Occlusion, Self::Emissive];

    /// Bit flag of this slot in [`UvTileGrid::slot_mask`].
    #[must_use]
    pub const fn bit(self) -> u8 {
        1u8 << (self as u8)
    }

    /// True when the GPU texture view decodes bytes as sRGB (`Albedo`, `Emissive`).
    #[must_use]
    pub const fn is_srgb(self) -> bool {
        matches!(self, Self::Albedo | Self::Emissive)
    }

    /// Neutral RGBA8 texel used to fill absent tiles inside a packed grid.
    #[must_use]
    pub const fn neutral_pixel(self) -> [u8; 4] {
        match self {
            Self::Normal => [128, 128, 255, 255],
            Self::Albedo | Self::Occlusion | Self::Emissive => [255, 255, 255, 255],
        }
    }

    /// Neutral linear RGBA sample returned when a UV falls outside the populated grid.
    #[must_use]
    pub const fn neutral_linear(self) -> [f32; 4] {
        match self {
            Self::Normal => [0.5, 0.5, 1.0, 1.0],
            Self::Albedo | Self::Occlusion | Self::Emissive => [1.0, 1.0, 1.0, 1.0],
        }
    }
}

/// Compact GPU-side descriptor of a material's 1001-based multi-tile UV grid.
///
/// [`UvTileGrid::OFF`] (`cols == 0, rows == 0, slot_mask == 0`) leaves every shader path
/// identical to single-tile materials.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct UvTileGrid {
    /// Number of horizontal tiles (`1..=10`), or `0` when multi-tile is off.
    pub cols: u8,
    /// Number of vertical tiles (`1..=10`), or `0` when multi-tile is off.
    pub rows: u8,
    /// Bitmask of [`UvTileSlot::bit`] slots whose bound texture is a multi-tile atlas.
    pub slot_mask: u8,
}

impl UvTileGrid {
    /// Disabled multi-tile grid (single-tile standard material).
    pub const OFF: Self = Self {
        cols: 0,
        rows: 0,
        slot_mask: 0,
    };

    /// True when at least one material slot samples a multi-tile atlas.
    #[must_use]
    pub const fn is_active(self) -> bool {
        self.cols > 0 && self.rows > 0 && self.slot_mask != 0
    }

    /// True when `slot` uses the multi-tile atlas mapping.
    #[must_use]
    pub const fn slot_is_multi_tile(self, slot: UvTileSlot) -> bool {
        self.is_active() && (self.slot_mask & slot.bit()) != 0
    }

    /// Packs the grid into `LabMaterial.uv_tile` (`[cols, rows, slot_mask, 0.0]`).
    #[must_use]
    pub const fn to_gpu(self) -> [f32; 4] {
        if self.is_active() {
            [self.cols as f32, self.rows as f32, self.slot_mask as f32, 0.0]
        } else {
            [0.0; 4]
        }
    }
}

/// Failure building, packing or discovering a multi-tile UV texture set.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum UvTileError {
    /// Tile id is outside `1001..=1100`.
    #[error("UV tile id {id} is out of range ({FIRST_UV_TILE_ID}..={MAX_UV_TILE_ID})")]
    InvalidTileId {
        /// The rejected tile id.
        id: u32,
    },
    /// Tile texture has zero dimensions or mismatched RGBA byte count.
    #[error("UV tile {tile_id} texture is invalid: {message}")]
    InvalidTexture {
        /// Tile id whose texture failed validation.
        tile_id: u32,
        /// Human-readable reason.
        message: String,
    },
    /// Packed multi-tile atlas exceeds [`MAX_UV_TILE_ATLAS_DIM`].
    #[error("packed multi-tile atlas {width}x{height} exceeds {max}px cap")]
    AtlasTooLarge {
        /// Required atlas width in pixels.
        width: u32,
        /// Required atlas height in pixels.
        height: u32,
        /// Maximum allowed pixels per axis.
        max: u32,
    },
    /// Pattern or tile path matched no 1001-based tile files on disk.
    #[error("no 1001-based UV tile files matched `{pattern}`")]
    NoTilesFound {
        /// Input path or `<UDIM>` pattern.
        pattern: String,
    },
    /// Reading a directory or tile file failed.
    #[error("UV tile I/O failed for `{path}`: {message}")]
    Io {
        /// Failing path.
        path: String,
        /// Underlying error string.
        message: String,
    },
}

/// Converts `(u_tile, v_tile)` grid coordinates into a 1001-based UDIM tile id.
///
/// Returns `None` when `u_tile >= MAX_UV_TILE_COLS` or `v_tile >= MAX_UV_TILE_ROWS`.
#[must_use]
pub const fn tile_id_from_coords(u_tile: u32, v_tile: u32) -> Option<u32> {
    if u_tile >= MAX_UV_TILE_COLS || v_tile >= MAX_UV_TILE_ROWS {
        return None;
    }
    Some(FIRST_UV_TILE_ID + u_tile + v_tile * 10)
}

/// Converts a 1001-based UDIM tile id into `(u_tile, v_tile)` grid coordinates.
///
/// Returns `None` when `tile_id` is outside `1001..=1100`.
#[must_use]
pub const fn tile_coords_from_id(tile_id: u32) -> Option<(u32, u32)> {
    if tile_id < FIRST_UV_TILE_ID || tile_id > MAX_UV_TILE_ID {
        return None;
    }
    let offset = tile_id - FIRST_UV_TILE_ID;
    let u = offset % 10;
    let v = offset / 10;
    if u >= MAX_UV_TILE_COLS || v >= MAX_UV_TILE_ROWS {
        return None;
    }
    Some((u, v))
}

/// Returns the 1001-based UDIM tile id containing `uv`, or `None` when `uv` is non-finite or
/// lies outside the supported `10 × 10` non-negative tile range.
#[must_use]
pub fn uv_to_tile_id(uv: [f32; 2]) -> Option<u32> {
    if !uv[0].is_finite() || !uv[1].is_finite() {
        return None;
    }
    let tu = uv[0].floor();
    let tv = uv[1].floor();
    if tu < 0.0 || tv < 0.0 {
        return None;
    }
    tile_id_from_coords(tu as u32, tv as u32)
}

/// Maps `uv` in multi-tile space into packed atlas `[0, 1]^2` coordinates for a `cols × rows`
/// grid of `cell_w × cell_h` tiles, with half-texel inset clamping inside the tile cell.
///
/// Returns `None` when `uv` falls outside `0..cols` or `0..rows` (in which case both CPU and
/// GPU sampling return [`UvTileSlot::neutral_linear`]).
#[must_use]
pub fn map_uv_to_atlas(uv: [f32; 2], cols: u32, rows: u32, cell_w: u32, cell_h: u32) -> Option<[f32; 2]> {
    if cols == 0 || rows == 0 || cell_w == 0 || cell_h == 0 {
        return None;
    }
    if !uv[0].is_finite() || !uv[1].is_finite() {
        return None;
    }
    let tu = uv[0].floor();
    let tv = uv[1].floor();
    if tu < 0.0 || tu >= cols as f32 || tv < 0.0 || tv >= rows as f32 {
        return None;
    }
    let local_u = uv[0] - tu;
    let local_v = uv[1] - tv;
    let inset_u = 0.5 / cell_w as f32;
    let inset_v = 0.5 / cell_h as f32;
    let clamped_u = local_u.clamp(inset_u, 1.0 - inset_u);
    let clamped_v = local_v.clamp(inset_v, 1.0 - inset_v);
    Some([(tu + clamped_u) / cols as f32, (tv + clamped_v) / rows as f32])
}

/// IEC 61966-2-1 sRGB byte to linear float conversion, matching GPU `Rgba8UnormSrgb` sampling.
#[must_use]
pub fn srgb_u8_to_linear(c: u8) -> f32 {
    let s = f32::from(c) / 255.0;
    if s <= 0.04045 {
        s / 12.92
    } else {
        ((s + 0.055) / 1.055).powf(2.4)
    }
}

/// Linear float in `[0, 1]` to IEC 61966-2-1 sRGB byte.
#[must_use]
pub fn linear_to_srgb_u8(c: f32) -> u8 {
    let l = c.clamp(0.0, 1.0);
    let s = if l <= 0.003_130_8 {
        l * 12.92
    } else {
        1.055 * l.powf(1.0 / 2.4) - 0.055
    };
    (s * 255.0).round().clamp(0.0, 255.0) as u8
}

/// A collection of 1001-based UV tiles for one runtime material's standard slots.
#[derive(Clone, Debug, Default)]
pub struct UvTileSet {
    albedo: BTreeMap<u32, LabTexture>,
    normal_map: BTreeMap<u32, LabTexture>,
    occlusion_map: BTreeMap<u32, LabTexture>,
    emissive_map: BTreeMap<u32, LabTexture>,
}

impl UvTileSet {
    /// Creates an empty multi-tile set.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn slot_map(&self, slot: UvTileSlot) -> &BTreeMap<u32, LabTexture> {
        match slot {
            UvTileSlot::Albedo => &self.albedo,
            UvTileSlot::Normal => &self.normal_map,
            UvTileSlot::Occlusion => &self.occlusion_map,
            UvTileSlot::Emissive => &self.emissive_map,
        }
    }

    fn slot_map_mut(&mut self, slot: UvTileSlot) -> &mut BTreeMap<u32, LabTexture> {
        match slot {
            UvTileSlot::Albedo => &mut self.albedo,
            UvTileSlot::Normal => &mut self.normal_map,
            UvTileSlot::Occlusion => &mut self.occlusion_map,
            UvTileSlot::Emissive => &mut self.emissive_map,
        }
    }

    /// Inserts `texture` at `tile_id` (`1001..=1100`) in `slot`.
    ///
    /// # Errors
    ///
    /// [`UvTileError::InvalidTileId`] when `tile_id` is outside `1001..=1100`, or
    /// [`UvTileError::InvalidTexture`] when `texture` has zero dimensions or wrong byte length.
    pub fn insert(&mut self, slot: UvTileSlot, tile_id: u32, texture: LabTexture) -> Result<(), UvTileError> {
        if tile_coords_from_id(tile_id).is_none() {
            return Err(UvTileError::InvalidTileId { id: tile_id });
        }
        validate_texture(tile_id, &texture)?;
        self.slot_map_mut(slot).insert(tile_id, texture);
        Ok(())
    }

    /// Convenience helper inserting an albedo tile at `tile_id`.
    ///
    /// # Errors
    ///
    /// As [`Self::insert`].
    pub fn insert_albedo(&mut self, tile_id: u32, texture: LabTexture) -> Result<(), UvTileError> {
        self.insert(UvTileSlot::Albedo, tile_id, texture)
    }

    /// Returns the texture registered for `(slot, tile_id)`.
    #[must_use]
    pub fn tile(&self, slot: UvTileSlot, tile_id: u32) -> Option<&LabTexture> {
        self.slot_map(slot).get(&tile_id)
    }

    /// Returns all tiles registered for `slot`, sorted ascending by 1001-based id.
    #[must_use]
    pub fn tiles(&self, slot: UvTileSlot) -> &BTreeMap<u32, LabTexture> {
        self.slot_map(slot)
    }

    /// Sorted list of 1001-based tile ids populated in `slot`.
    #[must_use]
    pub fn tile_ids(&self, slot: UvTileSlot) -> Vec<u32> {
        self.slot_map(slot).keys().copied().collect()
    }

    /// True when no tiles are present in any slot.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        UvTileSlot::ALL.iter().all(|&s| self.slot_map(s).is_empty())
    }

    /// Unified bounding [`UvTileGrid`] across all populated slots.
    #[must_use]
    pub fn grid(&self) -> UvTileGrid {
        let mut max_col = 0u32;
        let mut max_row = 0u32;
        let mut slot_mask = 0u8;
        for slot in UvTileSlot::ALL {
            let map = self.slot_map(slot);
            if map.is_empty() {
                continue;
            }
            slot_mask |= slot.bit();
            for &id in map.keys() {
                if let Some((u, v)) = tile_coords_from_id(id) {
                    max_col = max_col.max(u + 1);
                    max_row = max_row.max(v + 1);
                }
            }
        }
        if slot_mask == 0 {
            UvTileGrid::OFF
        } else {
            UvTileGrid {
                cols: max_col as u8,
                rows: max_row as u8,
                slot_mask,
            }
        }
    }

    /// Packs all tiles of `slot` into a single `(cols * cell_w) × (rows * cell_h)` atlas
    /// [`LabTexture`], filling absent cells inside the grid with [`UvTileSlot::neutral_pixel`].
    ///
    /// Returns `Ok(None)` when `slot` has no tiles.
    ///
    /// # Errors
    ///
    /// [`UvTileError::AtlasTooLarge`] if the packed dimensions exceed [`MAX_UV_TILE_ATLAS_DIM`].
    pub fn pack_slot(&self, slot: UvTileSlot) -> Result<Option<LabTexture>, UvTileError> {
        let map = self.slot_map(slot);
        if map.is_empty() {
            return Ok(None);
        }
        let grid = self.grid();
        let cols = u32::from(grid.cols);
        let rows = u32::from(grid.rows);
        let max_w = map.values().map(|t| t.width).max().unwrap_or(1);
        let max_h = map.values().map(|t| t.height).max().unwrap_or(1);
        let cell_w = next_pow2_clamped(max_w);
        let cell_h = next_pow2_clamped(max_h);
        let atlas_w = cols.saturating_mul(cell_w);
        let atlas_h = rows.saturating_mul(cell_h);
        if atlas_w > MAX_UV_TILE_ATLAS_DIM || atlas_h > MAX_UV_TILE_ATLAS_DIM {
            return Err(UvTileError::AtlasTooLarge {
                width: atlas_w,
                height: atlas_h,
                max: MAX_UV_TILE_ATLAS_DIM,
            });
        }

        let neutral = slot.neutral_pixel();
        let pixel_count = (atlas_w as usize).saturating_mul(atlas_h as usize);
        let mut rgba = vec![0u8; pixel_count.saturating_mul(4)];
        let (pixels, _) = rgba.as_chunks_mut::<4>();
        for px in pixels {
            *px = neutral;
        }

        for (&tile_id, src) in map {
            let Some((tu, tv)) = tile_coords_from_id(tile_id) else {
                continue;
            };
            let dst_x0 = tu * cell_w;
            let dst_y0 = tv * cell_h;
            if src.width == cell_w && src.height == cell_h {
                for y in 0..cell_h {
                    let src_row = (y * src.width * 4) as usize;
                    let dst_row = (((dst_y0 + y) * atlas_w + dst_x0) * 4) as usize;
                    let len = (cell_w * 4) as usize;
                    rgba[dst_row..dst_row + len].copy_from_slice(&src.rgba[src_row..src_row + len]);
                }
            } else {
                for y in 0..cell_h {
                    let v = (y as f32 + 0.5) / cell_h as f32;
                    for x in 0..cell_w {
                        let u = (x as f32 + 0.5) / cell_w as f32;
                        let sampled = sample_texture_bilinear_u8(src, [u, v], slot.is_srgb());
                        let dst = (((dst_y0 + y) * atlas_w + (dst_x0 + x)) * 4) as usize;
                        rgba[dst..dst + 4].copy_from_slice(&sampled);
                    }
                }
            }
        }

        Ok(Some(LabTexture {
            width: atlas_w,
            height: atlas_h,
            rgba,
        }))
    }

    /// Packs every populated slot onto `material` and sets [`LabMaterial::uv_tile_grid`].
    ///
    /// Unpopulated slots keep whatever single-tile map `material` already carries.
    ///
    /// # Errors
    ///
    /// [`UvTileError::AtlasTooLarge`] when any slot exceeds [`MAX_UV_TILE_ATLAS_DIM`].
    pub fn apply_to_material(&self, material: &mut LabMaterial) -> Result<UvTileGrid, UvTileError> {
        let grid = self.grid();
        if let Some(tex) = self.pack_slot(UvTileSlot::Albedo)? {
            material.albedo = Some(tex);
        }
        if let Some(tex) = self.pack_slot(UvTileSlot::Normal)? {
            material.normal_map = Some(tex);
        }
        if let Some(tex) = self.pack_slot(UvTileSlot::Occlusion)? {
            material.occlusion_map = Some(tex);
        }
        if let Some(tex) = self.pack_slot(UvTileSlot::Emissive)? {
            material.emissive_map = Some(tex);
        }
        material.uv_tile_grid = grid;
        Ok(grid)
    }

    /// Evaluates the linear RGBA sample of `slot` at multi-tile `uv`, matching GPU sampling.
    #[must_use]
    pub fn sample_slot_linear(&self, slot: UvTileSlot, uv: [f32; 2]) -> [f32; 4] {
        let Some(tile_id) = uv_to_tile_id(uv) else {
            return slot.neutral_linear();
        };
        let Some(tex) = self.tile(slot, tile_id) else {
            return slot.neutral_linear();
        };
        let local = [uv[0] - uv[0].floor(), uv[1] - uv[1].floor()];
        let inset_u = 0.5 / tex.width as f32;
        let inset_v = 0.5 / tex.height as f32;
        sample_texture_bilinear_linear(
            tex,
            [
                local[0].clamp(inset_u, 1.0 - inset_u),
                local[1].clamp(inset_v, 1.0 - inset_v),
            ],
            slot.is_srgb(),
        )
    }

    /// Evaluates the RGBA8 sample of `slot` at multi-tile `uv` (sRGB-encoded for color slots,
    /// linear for data slots).
    #[must_use]
    pub fn sample_slot_srgb_u8(&self, slot: UvTileSlot, uv: [f32; 2]) -> [u8; 4] {
        let lin = self.sample_slot_linear(slot, uv);
        encode_linear_to_slot_u8(lin, slot.is_srgb())
    }
}

/// Samples a packed multi-tile `atlas` [`LabTexture`] on the CPU using the exact same
/// `cols × rows` tile lookup and half-texel inset clamp as the WGSL shaders.
#[must_use]
pub fn sample_atlas_linear(atlas: &LabTexture, grid: UvTileGrid, slot: UvTileSlot, uv: [f32; 2]) -> [f32; 4] {
    if !grid.slot_is_multi_tile(slot) {
        let wrapped = [uv[0].rem_euclid(1.0), uv[1].rem_euclid(1.0)];
        return sample_texture_bilinear_linear(atlas, wrapped, slot.is_srgb());
    }
    let cols = u32::from(grid.cols);
    let rows = u32::from(grid.rows);
    let cell_w = (atlas.width / cols).max(1);
    let cell_h = (atlas.height / rows).max(1);
    let Some(atlas_uv) = map_uv_to_atlas(uv, cols, rows, cell_w, cell_h) else {
        return slot.neutral_linear();
    };
    sample_texture_bilinear_linear(atlas, atlas_uv, slot.is_srgb())
}

/// Samples a packed multi-tile `atlas` [`LabTexture`] as RGBA8 (sRGB-encoded for color slots,
/// linear for data slots).
#[must_use]
pub fn sample_atlas_srgb_u8(atlas: &LabTexture, grid: UvTileGrid, slot: UvTileSlot, uv: [f32; 2]) -> [u8; 4] {
    let lin = sample_atlas_linear(atlas, grid, slot, uv);
    encode_linear_to_slot_u8(lin, slot.is_srgb())
}

/// Discovers 1001-based UDIM tile files on disk from a `<UDIM>` pattern (e.g. `crate.<UDIM>.png`)
/// or an explicit 4-digit tile path (e.g. `crate.1001.png` or `crate_1001.png`).
///
/// # Errors
///
/// [`UvTileError::NoTilesFound`] when the pattern matches no tile files, or [`UvTileError::Io`]
/// when the parent directory cannot be read.
pub fn discover_tile_paths(pattern_or_tile_path: &Path) -> Result<BTreeMap<u32, PathBuf>, UvTileError> {
    let file_name = pattern_or_tile_path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| UvTileError::NoTilesFound {
            pattern: pattern_or_tile_path.display().to_string(),
        })?;
    let parent = pattern_or_tile_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));

    let (prefix, suffix) = split_udim_pattern(file_name).ok_or_else(|| UvTileError::NoTilesFound {
        pattern: pattern_or_tile_path.display().to_string(),
    })?;

    let entries = std::fs::read_dir(parent).map_err(|e| UvTileError::Io {
        path: parent.display().to_string(),
        message: e.to_string(),
    })?;

    let mut found = BTreeMap::new();
    for entry in entries {
        let entry = entry.map_err(|e| UvTileError::Io {
            path: parent.display().to_string(),
            message: e.to_string(),
        })?;
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        let Some(rest) = name_str.strip_prefix(prefix) else {
            continue;
        };
        let Some(mid) = rest.strip_suffix(suffix) else {
            continue;
        };
        if mid.len() == 4
            && mid.bytes().all(|b| b.is_ascii_digit())
            && let Ok(id) = mid.parse::<u32>()
            && tile_coords_from_id(id).is_some()
        {
            found.insert(id, entry.path());
        }
    }

    if found.is_empty() {
        return Err(UvTileError::NoTilesFound {
            pattern: pattern_or_tile_path.display().to_string(),
        });
    }
    Ok(found)
}

fn split_udim_pattern(file_name: &str) -> Option<(&str, &str)> {
    if let Some((pre, suf)) = file_name.split_once("<UDIM>") {
        return Some((pre, suf));
    }
    if let Some((pre, suf)) = file_name.split_once("<udim>") {
        return Some((pre, suf));
    }
    let bytes = file_name.as_bytes();
    if bytes.len() < 4 {
        return None;
    }
    // Look for a 4-digit 1001..=1100 token bounded by non-digits (e.g. `.1001.` or `_1001.`).
    for start in (0..=bytes.len() - 4).rev() {
        let slice = &bytes[start..start + 4];
        if !slice.iter().all(u8::is_ascii_digit) {
            continue;
        }
        let left_ok = start == 0 || !bytes[start - 1].is_ascii_digit();
        let right_ok = start + 4 == bytes.len() || !bytes[start + 4].is_ascii_digit();
        if !left_ok || !right_ok {
            continue;
        }
        if let Ok(text) = std::str::from_utf8(slice)
            && let Ok(id) = text.parse::<u32>()
            && tile_coords_from_id(id).is_some()
        {
            return Some((&file_name[..start], &file_name[start + 4..]));
        }
    }
    None
}

fn validate_texture(tile_id: u32, tex: &LabTexture) -> Result<(), UvTileError> {
    if tex.width == 0 || tex.height == 0 {
        return Err(UvTileError::InvalidTexture {
            tile_id,
            message: "dimensions must be non-zero".to_owned(),
        });
    }
    let expected = (tex.width as usize)
        .checked_mul(tex.height as usize)
        .and_then(|n| n.checked_mul(4))
        .ok_or_else(|| UvTileError::InvalidTexture {
            tile_id,
            message: "pixel byte count overflow".to_owned(),
        })?;
    if tex.rgba.len() != expected {
        return Err(UvTileError::InvalidTexture {
            tile_id,
            message: format!(
                "expected {expected} RGBA bytes for {}x{}, got {}",
                tex.width,
                tex.height,
                tex.rgba.len()
            ),
        });
    }
    Ok(())
}

fn next_pow2_clamped(n: u32) -> u32 {
    n.max(1)
        .checked_next_power_of_two()
        .unwrap_or(MAX_UV_TILE_ATLAS_DIM)
}

fn decode_texel(tex: &LabTexture, x: u32, y: u32, srgb: bool) -> [f32; 4] {
    let cx = x.min(tex.width.saturating_sub(1));
    let cy = y.min(tex.height.saturating_sub(1));
    let idx = ((cy * tex.width + cx) * 4) as usize;
    let px = &tex.rgba[idx..idx + 4];
    if srgb {
        [
            srgb_u8_to_linear(px[0]),
            srgb_u8_to_linear(px[1]),
            srgb_u8_to_linear(px[2]),
            f32::from(px[3]) / 255.0,
        ]
    } else {
        [
            f32::from(px[0]) / 255.0,
            f32::from(px[1]) / 255.0,
            f32::from(px[2]) / 255.0,
            f32::from(px[3]) / 255.0,
        ]
    }
}

fn sample_texture_bilinear_linear(tex: &LabTexture, uv: [f32; 2], srgb: bool) -> [f32; 4] {
    let w = tex.width.max(1) as f32;
    let h = tex.height.max(1) as f32;
    let fx = uv[0] * w - 0.5;
    let fy = uv[1] * h - 0.5;
    let x0 = fx.floor();
    let y0 = fy.floor();
    let tx = fx - x0;
    let ty = fy - y0;
    let ix0 = x0.clamp(0.0, w - 1.0) as u32;
    let iy0 = y0.clamp(0.0, h - 1.0) as u32;
    let ix1 = (x0 + 1.0).clamp(0.0, w - 1.0) as u32;
    let iy1 = (y0 + 1.0).clamp(0.0, h - 1.0) as u32;
    let c00 = decode_texel(tex, ix0, iy0, srgb);
    let c10 = decode_texel(tex, ix1, iy0, srgb);
    let c01 = decode_texel(tex, ix0, iy1, srgb);
    let c11 = decode_texel(tex, ix1, iy1, srgb);
    let mut out = [0.0f32; 4];
    for ch in 0..4 {
        let top = c00[ch] + (c10[ch] - c00[ch]) * tx;
        let bot = c01[ch] + (c11[ch] - c01[ch]) * tx;
        out[ch] = top + (bot - top) * ty;
    }
    out
}

fn sample_texture_bilinear_u8(tex: &LabTexture, uv: [f32; 2], srgb: bool) -> [u8; 4] {
    let lin = sample_texture_bilinear_linear(tex, uv, srgb);
    encode_linear_to_slot_u8(lin, srgb)
}

fn encode_linear_to_slot_u8(lin: [f32; 4], srgb: bool) -> [u8; 4] {
    if srgb {
        [
            linear_to_srgb_u8(lin[0]),
            linear_to_srgb_u8(lin[1]),
            linear_to_srgb_u8(lin[2]),
            (lin[3].clamp(0.0, 1.0) * 255.0).round() as u8,
        ]
    } else {
        [
            (lin[0].clamp(0.0, 1.0) * 255.0).round() as u8,
            (lin[1].clamp(0.0, 1.0) * 255.0).round() as u8,
            (lin[2].clamp(0.0, 1.0) * 255.0).round() as u8,
            (lin[3].clamp(0.0, 1.0) * 255.0).round() as u8,
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid_tex(size: u32, rgba: [u8; 4]) -> LabTexture {
        let mut out = Vec::with_capacity((size * size * 4) as usize);
        for _ in 0..(size * size) {
            out.extend_from_slice(&rgba);
        }
        LabTexture {
            width: size,
            height: size,
            rgba: out,
        }
    }

    #[test]
    fn kib_editor_model_uv_tile_coords_and_validation() {
        assert_eq!(tile_id_from_coords(0, 0), Some(1001));
        assert_eq!(tile_id_from_coords(1, 0), Some(1002));
        assert_eq!(tile_id_from_coords(0, 1), Some(1011));
        assert_eq!(tile_id_from_coords(9, 9), Some(1100));
        assert_eq!(tile_id_from_coords(10, 0), None);
        assert_eq!(tile_coords_from_id(1000), None);
        assert_eq!(tile_coords_from_id(1001), Some((0, 0)));
        assert_eq!(tile_coords_from_id(1002), Some((1, 0)));
        assert_eq!(tile_coords_from_id(1011), Some((0, 1)));
        assert_eq!(tile_coords_from_id(1101), None);

        assert_eq!(uv_to_tile_id([0.25, 0.5]), Some(1001));
        assert_eq!(uv_to_tile_id([1.25, 0.5]), Some(1002));
        assert_eq!(uv_to_tile_id([0.5, 1.5]), Some(1011));
        assert_eq!(uv_to_tile_id([-0.1, 0.5]), None);
    }

    #[test]
    fn kib_editor_model_uv_pack_and_sample_tiles_1001_1002_no_bleed() {
        let mut set = UvTileSet::new();
        set.insert_albedo(1001, solid_tex(4, [240, 20, 20, 255]))
            .expect("1001");
        set.insert_albedo(1002, solid_tex(4, [20, 40, 240, 255]))
            .expect("1002");

        let mut mat = LabMaterial::default();
        let grid = set.apply_to_material(&mut mat).expect("apply");
        assert_eq!(grid.cols, 2);
        assert_eq!(grid.rows, 1);
        assert!(grid.slot_is_multi_tile(UvTileSlot::Albedo));
        assert!(!grid.slot_is_multi_tile(UvTileSlot::Normal));

        let atlas = mat.albedo.as_ref().expect("packed atlas");
        assert_eq!((atlas.width, atlas.height), (8, 4));

        // Tile 1001 center and right border stay strictly red (no bleed from 1002).
        assert_eq!(
            sample_atlas_srgb_u8(atlas, grid, UvTileSlot::Albedo, [0.5, 0.5]),
            [240, 20, 20, 255]
        );
        assert_eq!(
            sample_atlas_srgb_u8(atlas, grid, UvTileSlot::Albedo, [0.9999, 0.5]),
            [240, 20, 20, 255]
        );
        // Tile 1002 left border and center stay strictly blue (no bleed from 1001).
        assert_eq!(
            sample_atlas_srgb_u8(atlas, grid, UvTileSlot::Albedo, [1.0001, 0.5]),
            [20, 40, 240, 255]
        );
        assert_eq!(
            sample_atlas_srgb_u8(atlas, grid, UvTileSlot::Albedo, [1.5, 0.5]),
            [20, 40, 240, 255]
        );
        // Out-of-range tile 1003 returns neutral white fallback.
        assert_eq!(
            sample_atlas_srgb_u8(atlas, grid, UvTileSlot::Albedo, [2.5, 0.5]),
            [255, 255, 255, 255]
        );
        // Direct set sampling matches packed atlas sampling on both tiles.
        assert_eq!(
            set.sample_slot_srgb_u8(UvTileSlot::Albedo, [0.5, 0.5]),
            sample_atlas_srgb_u8(atlas, grid, UvTileSlot::Albedo, [0.5, 0.5])
        );
        assert_eq!(
            set.sample_slot_srgb_u8(UvTileSlot::Albedo, [1.5, 0.5]),
            sample_atlas_srgb_u8(atlas, grid, UvTileSlot::Albedo, [1.5, 0.5])
        );
    }

    #[test]
    fn kib_editor_model_uv_discover_udim_pattern_and_refusals() {
        static NEXT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let dir = std::env::temp_dir().join(format!(
            "regia_uv_tiles_disc_{}_{}",
            std::process::id(),
            NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        std::fs::write(dir.join("crate.1001.png"), b"a").expect("1001");
        std::fs::write(dir.join("crate.1002.png"), b"b").expect("1002");
        std::fs::write(dir.join("crate.1011.png"), b"c").expect("1011");

        let by_pat = discover_tile_paths(&dir.join("crate.<UDIM>.png")).expect("discover pattern");
        assert_eq!(by_pat.keys().copied().collect::<Vec<_>>(), vec![1001, 1002, 1011]);

        let by_tile = discover_tile_paths(&dir.join("crate.1001.png")).expect("discover sibling");
        assert_eq!(
            by_tile.keys().copied().collect::<Vec<_>>(),
            vec![1001, 1002, 1011]
        );

        let missing = discover_tile_paths(&dir.join("missing.<UDIM>.png"));
        assert!(matches!(missing, Err(UvTileError::NoTilesFound { .. })));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
