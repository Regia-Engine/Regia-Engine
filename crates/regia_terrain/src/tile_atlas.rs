// SPDX-License-Identifier: MPL-2.0
//! A map's own per-tile surface for the terrain pass (ADR-11442).
//!
//! A tiled map (one atlas rectangle per heightfield tile, in one of eight orientations; hundreds of
//! distinct tiles per map, so not a splat layer stack) gives its albedo, and optionally a
//! tangent-space normal map and material parameters in the same atlas layout. The terrain pass
//! replaces the layer stack's albedo (and roughness, AO and shading normal when given) with the
//! tile's texel, on every LOD level, on the shared and offscreen passes and on both material paths.
//!
//! The atlas is never sampled as one image. [`TileAtlas::pack`] resamples each distinct rectangle
//! into its own layer of a texture array with its own mip chain, so a tile's mips hold only its own
//! texels: nothing bleeds across a tile border however far the mips go. Far away, where a tile
//! covers about a pixel, the shader blends the means of the four tiles around the point (their last
//! mip) by its position between their centres, which is what a mip of the whole map would hold:
//! filtering stays continuous across tile borders without an atlas-wide mip.
//!
//! The array also carries a small header and the per-tile index (rectangle and orientation per
//! tile, row-major from the map's −X/−Z corner) in its first layers, so the pass needs one texture
//! binding and no extra uniform (the min-spec Mobile floor of 32 sampled textures and 12 uniform
//! buffers per stage).
//!
//! Layout of the packed array (`side` × `side` texels per layer, RGBA8 unorm):
//! - texel 0 of layer 0: `[cols lo, cols hi, rows lo, rows hi]`;
//! - texel 1: `[samples_per_tile, flags, index layers lo, index layers hi]`, flags bit 0 on, bit 1
//!   normal maps, bit 2 parameter maps;
//! - texels 2 and 3: `[log2 side, mip levels, 0, 0]` and zero;
//! - texel `TILE_ATLAS_HEADER_TEXELS + row * cols + col`, counted across the index layers in
//!   row-major texel order: `[slot lo, slot hi, orientation, 255]`;
//! - then per slot (distinct rectangle, in first-use order) its albedo layer (sRGB bytes), its
//!   normal layer when the atlas has normal maps, its parameter layer when it has parameter maps.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use regia_app::prelude::{Resource, bevy_ecs};

use crate::material::Rgba8Image;

/// Header texels at the start of the packed array ([`TileAtlas::pack`]).
pub const TILE_ATLAS_HEADER_TEXELS: u32 = 4;

/// The largest layer side [`TileAtlas::pack`] resamples a tile to (texels).
pub const TILE_ATLAS_MAX_SIDE: u32 = 256;

/// The smallest layer side (texels).
pub const TILE_ATLAS_MIN_SIDE: u32 = 4;

/// Largest `samples_per_tile` (it is stored in one byte of the header).
pub const TILE_ATLAS_MAX_SAMPLES_PER_TILE: u32 = 255;

/// Most distinct rectangles a map may use (the slot is 16 bits).
pub const TILE_ATLAS_MAX_SLOTS: usize = 65_535;

/// Header flag: the atlas is on.
pub const TILE_FLAG_ON: u8 = 1;
/// Header flag: the slots carry normal maps.
pub const TILE_FLAG_NORMAL: u8 = 2;
/// Header flag: the slots carry parameter maps.
pub const TILE_FLAG_PARAMS: u8 = 4;

/// One tile's place in the atlas: the rectangle `[u0, v0, w, h]` in normalised atlas UV (v down the
/// image) and its orientation code `0..8` ([`orient`]).
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct TileRect {
    /// `[u0, v0, w, h]`, normalised to the atlas.
    pub rect: [f32; 4],
    /// Orientation code `0..8`: bits 0-1 quarter turns, bit 2 mirror ([`orient`]).
    pub orientation: u8,
}

/// Where in its image a point of a drawn tile reads, for orientation `code`.
///
/// `(a, b)` is the point in the drawn tile, `a` along +X and `b` along +Z, both `0..=1`. The image
/// point is returned in the same unit square, `u` along the image's width and `v` down its height.
/// Bit 2 of `code` mirrors first (`a → 1 − a`); then bits 0-1 give the quarter turns, each
/// `(a, b) → (b, 1 − a)`. Code 0 is the identity. All eight distinct mirror and turn combinations
/// are codes 0 to 7; a game whose format uses another numbering finds its code by comparing its own
/// mapping with this one at a few points. The shader runs the same mapping.
#[must_use]
pub fn orient(code: u8, (a, b): (f32, f32)) -> (f32, f32) {
    let (mut a, mut b) = if code & 4 != 0 { (1.0 - a, b) } else { (a, b) };
    for _ in 0..(code & 3) {
        (a, b) = (b, 1.0 - a);
    }
    (a, b)
}

/// The image directions of the tile's +X and +Z axes for orientation `code`: `[du/da, dv/da]` and
/// `[du/db, dv/db]` of [`orient`] (each a unit axis, signed). The shader turns the tile normal map's
/// tangent frame with them.
#[must_use]
pub fn orient_axes(code: u8) -> ([f32; 2], [f32; 2]) {
    let (u0, v0) = orient(code, (0.0, 0.0));
    let (ua, va) = orient(code, (1.0, 0.0));
    let (ub, vb) = orient(code, (0.0, 1.0));
    ([ua - u0, va - v0], [ub - u0, vb - v0])
}

/// Why a [`TileAtlas`] was refused. Each has a stable protocol code ([`Self::code`]).
#[derive(Clone, Debug, PartialEq, thiserror::Error)]
pub enum TileAtlasError {
    /// An image has no texels or its bytes do not match its size.
    #[error("tile atlas {which} image {width}x{height} holds {bytes} bytes")]
    BadImage {
        /// `albedo`, `normal` or `params`.
        which: &'static str,
        /// Width in texels.
        width: u32,
        /// Height in texels.
        height: u32,
        /// Bytes held.
        bytes: usize,
    },
    /// The normal or parameter atlas differs in size from the albedo atlas.
    #[error("tile atlas {which} image is {found:?}, the albedo atlas {expected:?}: the layouts must match")]
    SizeMismatch {
        /// `normal` or `params`.
        which: &'static str,
        /// Its size.
        found: [u32; 2],
        /// The albedo atlas size.
        expected: [u32; 2],
    },
    /// `samples_per_tile` is 0 or above [`TILE_ATLAS_MAX_SAMPLES_PER_TILE`].
    #[error("samples_per_tile {0} is outside 1..=255")]
    BadSamplesPerTile(u32),
    /// The tile list does not cover the heightfield's tile grid.
    #[error("{found} tiles given; the {cols}x{rows} tile grid of the heightfield needs {expected}")]
    TileCount {
        /// Tiles given.
        found: usize,
        /// Tiles needed (`cols * rows`).
        expected: usize,
        /// Tile columns (along +X).
        cols: u32,
        /// Tile rows (along +Z).
        rows: u32,
    },
    /// A rectangle is not finite, empty, or outside the unit square, or an orientation is 8 or more.
    #[error("tile {index} is invalid: rect {rect:?}, orientation {orientation}")]
    BadTile {
        /// Index in the tile list.
        index: usize,
        /// Its rectangle.
        rect: [f32; 4],
        /// Its orientation.
        orientation: u8,
    },
    /// More distinct rectangles, or array layers, than the device (or the slot field) allows.
    #[error("the tile atlas needs {needed} array layers ({slots} distinct rectangles); the limit is {limit}")]
    TooManyLayers {
        /// Layers needed.
        needed: u32,
        /// Distinct rectangles.
        slots: usize,
        /// The limit.
        limit: u32,
    },
}

impl TileAtlasError {
    /// The protocol error code (lowercase, stable): `tile_atlas_bad_image`,
    /// `tile_atlas_size_mismatch`, `tile_atlas_bad_samples_per_tile`, `tile_atlas_tile_count`,
    /// `tile_atlas_bad_tile` or `tile_atlas_too_many_layers`.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::BadImage { .. } => "tile_atlas_bad_image",
            Self::SizeMismatch { .. } => "tile_atlas_size_mismatch",
            Self::BadSamplesPerTile(_) => "tile_atlas_bad_samples_per_tile",
            Self::TileCount { .. } => "tile_atlas_tile_count",
            Self::BadTile { .. } => "tile_atlas_bad_tile",
            Self::TooManyLayers { .. } => "tile_atlas_too_many_layers",
        }
    }
}

/// A map's own per-tile surface: the atlas images and one [`TileRect`] per heightfield
/// tile. Install it with `TerrainGpu::set_tile_atlas` / `TerrainSharedDraw::set_tile_atlas`.
#[derive(Clone, Debug)]
pub struct TileAtlas {
    /// The albedo atlas, sRGB RGBA8 (alpha unused).
    pub albedo: Rgba8Image,
    /// Optional tangent-space normal maps in the same layout as [`Self::albedo`]: red along the
    /// image's +u (right), green along its −v (up the image, the glTF convention), blue out of the
    /// surface. Without them the pass keeps its own shading normal.
    pub normal: Option<Rgba8Image>,
    /// Optional material parameters in the same layout, linear: red ambient occlusion (indirect
    /// light only, as glTF's occlusion), green perceptual roughness, blue height (stored for
    /// height-aware blending, not shaded yet), alpha unused. Without them the pass keeps the layer
    /// stack's roughness and no AO.
    pub params: Option<Rgba8Image>,
    /// Height samples on a tile's side (a tile spans `samples_per_tile` sample intervals). The tile
    /// grid has `ceil((width − 1) / samples_per_tile)` columns and as many rows over the depth.
    pub samples_per_tile: u32,
    /// One entry per tile, row-major from the map's −X/−Z corner (row 0 along −Z, column 0 at −X).
    pub tiles: Vec<TileRect>,
    /// The layer side the rectangles are resampled to (a power of two up to
    /// [`TILE_ATLAS_MAX_SIDE`]); 0 picks the largest rectangle's texel size rounded up. The tier's
    /// cap ([`tile_atlas_side_cap`]) applies on top.
    pub max_texels: u32,
}

/// The layer side cap for a render profile preset: 256 on desktop presets (and without one), 128 on
/// the Deck and Mobile High, 64 on Mobile Low (each step a quarter of the memory).
#[must_use]
pub fn tile_atlas_side_cap(preset: Option<regia_render::RenderProfilePreset>) -> u32 {
    use regia_render::RenderProfilePreset as P;
    match preset {
        Some(P::MobileLow) => 64,
        Some(P::Deck | P::MobileHigh) => 128,
        _ => TILE_ATLAS_MAX_SIDE,
    }
}

/// The packed array of a [`TileAtlas`] ([`TileAtlas::pack`]): every layer `side` × `side`.
#[derive(Clone, Debug)]
pub struct PackedTileAtlas {
    /// Layer side in texels.
    pub side: u32,
    /// Tile columns (+X).
    pub cols: u32,
    /// Tile rows (+Z).
    pub rows: u32,
    /// Height samples per tile side.
    pub samples_per_tile: u32,
    /// Layers holding the header and the index.
    pub index_layers: u32,
    /// Distinct rectangles.
    pub slots: u32,
    /// Layers per slot (1 albedo, + normal, + parameters).
    pub stride: u32,
    /// Header flags (`TILE_FLAG_*`).
    pub flags: u8,
    /// The layers, index layers first.
    pub layers: Vec<Rgba8Image>,
}

impl PackedTileAtlas {
    /// The `(slot, orientation)` of tile `(col, row)`, read back from the index layers.
    #[must_use]
    pub fn entry(&self, col: u32, row: u32) -> Option<(u32, u8)> {
        if col >= self.cols || row >= self.rows {
            return None;
        }
        let texel = TILE_ATLAS_HEADER_TEXELS + row * self.cols + col;
        let px = self.texel(texel);
        (px[3] == 255).then(|| (u32::from(px[0]) | (u32::from(px[1]) << 8), px[2]))
    }

    fn texel(&self, index: u32) -> [u8; 4] {
        let per = self.side * self.side;
        let layer = &self.layers[(index / per) as usize];
        let at = ((index % per) * 4) as usize;
        [
            layer.data[at],
            layer.data[at + 1],
            layer.data[at + 2],
            layer.data[at + 3],
        ]
    }

    /// The albedo texel (sRGB bytes, mip 0, nearest) the pass reads at heightfield sample
    /// coordinate `s` (`[0, width − 1] × [0, depth − 1]`). The CPU mirror of the shader's lookup.
    #[must_use]
    pub fn albedo_at(&self, s: [f32; 2]) -> Option<[u8; 4]> {
        let (slot, u, v) = self.locate(s)?;
        Some(self.layer_texel(self.index_layers + slot * self.stride, u, v))
    }

    /// The tile under `s`, its slot and the image point `(u, v)` it reads.
    fn locate(&self, s: [f32; 2]) -> Option<(u32, f32, f32)> {
        let t = [
            s[0] / self.samples_per_tile as f32,
            s[1] / self.samples_per_tile as f32,
        ];
        let col = (t[0].floor().max(0.0) as u32).min(self.cols - 1);
        let row = (t[1].floor().max(0.0) as u32).min(self.rows - 1);
        let (slot, code) = self.entry(col, row)?;
        let a = (t[0] - col as f32).clamp(0.0, 1.0);
        let b = (t[1] - row as f32).clamp(0.0, 1.0);
        let (u, v) = orient(code, (a, b));
        Some((slot, u, v))
    }

    fn layer_texel(&self, layer: u32, u: f32, v: f32) -> [u8; 4] {
        let img = &self.layers[layer as usize];
        let x = ((u * self.side as f32).floor() as u32).min(self.side - 1);
        let y = ((v * self.side as f32).floor() as u32).min(self.side - 1);
        let at = ((y * self.side + x) * 4) as usize;
        [img.data[at], img.data[at + 1], img.data[at + 2], img.data[at + 3]]
    }

    /// Bytes of the array with full mip chains (4/3 of the top levels).
    #[must_use]
    pub fn bytes(&self) -> u64 {
        u64::from(self.side) * u64::from(self.side) * 4 * self.layers.len() as u64 * 4 / 3
    }
}

impl TileAtlas {
    /// The tile grid `(cols, rows)` of a heightfield of `width` × `depth` samples.
    #[must_use]
    pub fn grid(&self, width: u32, depth: u32) -> (u32, u32) {
        let spt = self.samples_per_tile.max(1);
        (
            width.saturating_sub(1).div_ceil(spt).max(1),
            depth.saturating_sub(1).div_ceil(spt).max(1),
        )
    }

    /// Checks the atlas against a heightfield of `width` × `depth` samples.
    ///
    /// # Errors
    ///
    /// See [`TileAtlasError`].
    pub fn validate(&self, width: u32, depth: u32) -> Result<(u32, u32), TileAtlasError> {
        let check = |which: &'static str, img: &Rgba8Image| {
            if img.width == 0
                || img.height == 0
                || img.data.len() != (img.width as usize * img.height as usize * 4)
            {
                return Err(TileAtlasError::BadImage {
                    which,
                    width: img.width,
                    height: img.height,
                    bytes: img.data.len(),
                });
            }
            Ok(())
        };
        check("albedo", &self.albedo)?;
        for (which, img) in [("normal", &self.normal), ("params", &self.params)] {
            if let Some(img) = img {
                check(which, img)?;
                if (img.width, img.height) != (self.albedo.width, self.albedo.height) {
                    return Err(TileAtlasError::SizeMismatch {
                        which,
                        found: [img.width, img.height],
                        expected: [self.albedo.width, self.albedo.height],
                    });
                }
            }
        }
        if self.samples_per_tile == 0 || self.samples_per_tile > TILE_ATLAS_MAX_SAMPLES_PER_TILE {
            return Err(TileAtlasError::BadSamplesPerTile(self.samples_per_tile));
        }
        let (cols, rows) = self.grid(width, depth);
        let expected = cols as usize * rows as usize;
        if self.tiles.len() != expected {
            return Err(TileAtlasError::TileCount {
                found: self.tiles.len(),
                expected,
                cols,
                rows,
            });
        }
        const SLACK: f32 = 1.0e-4;
        for (index, tile) in self.tiles.iter().enumerate() {
            let [u0, v0, w, h] = tile.rect;
            let ok = tile.rect.iter().all(|x| x.is_finite())
                && w > 0.0
                && h > 0.0
                && u0 >= -SLACK
                && v0 >= -SLACK
                && u0 + w <= 1.0 + SLACK
                && v0 + h <= 1.0 + SLACK
                && tile.orientation < 8;
            if !ok {
                return Err(TileAtlasError::BadTile {
                    index,
                    rect: tile.rect,
                    orientation: tile.orientation,
                });
            }
        }
        Ok((cols, rows))
    }

    /// Packs the atlas for a heightfield of `width` × `depth` samples: layer side at most
    /// `side_cap` ([`tile_atlas_side_cap`]), at most `max_layers` array layers (the device's
    /// `max_texture_array_layers`).
    ///
    /// # Errors
    ///
    /// See [`TileAtlasError`].
    pub fn pack(
        &self,
        width: u32,
        depth: u32,
        side_cap: u32,
        max_layers: u32,
    ) -> Result<PackedTileAtlas, TileAtlasError> {
        let (cols, rows) = self.validate(width, depth)?;
        let mut slot_of: HashMap<[u32; 4], u32> = HashMap::new();
        let mut rects: Vec<[f32; 4]> = Vec::new();
        let mut entries = Vec::with_capacity(self.tiles.len());
        for tile in &self.tiles {
            let key = tile.rect.map(f32::to_bits);
            let slot = *slot_of.entry(key).or_insert_with(|| {
                rects.push(tile.rect);
                (rects.len() - 1) as u32
            });
            entries.push((slot, tile.orientation));
        }
        let stride = 1 + u32::from(self.normal.is_some()) + u32::from(self.params.is_some());
        let side = self.side(&rects, side_cap);
        let per = side * side;
        let index_texels = TILE_ATLAS_HEADER_TEXELS + cols * rows;
        let index_layers = index_texels.div_ceil(per);
        let needed = u64::from(index_layers) + rects.len() as u64 * u64::from(stride);
        if rects.len() > TILE_ATLAS_MAX_SLOTS
            || needed > u64::from(max_layers)
            || index_layers > u32::from(u16::MAX)
        {
            return Err(TileAtlasError::TooManyLayers {
                needed: u32::try_from(needed).unwrap_or(u32::MAX),
                slots: rects.len(),
                limit: max_layers,
            });
        }
        let flags = TILE_FLAG_ON
            | if self.normal.is_some() {
                TILE_FLAG_NORMAL
            } else {
                0
            }
            | if self.params.is_some() {
                TILE_FLAG_PARAMS
            } else {
                0
            };
        let mips = side.ilog2() + 1;
        let mut index = vec![0u8; (index_layers * per * 4) as usize];
        let mut put = |texel: u32, px: [u8; 4]| {
            let at = (texel * 4) as usize;
            index[at..at + 4].copy_from_slice(&px);
        };
        let [cl, ch] = (cols as u16).to_le_bytes();
        let [rl, rh] = (rows as u16).to_le_bytes();
        let [il, ih] = (index_layers as u16).to_le_bytes();
        put(0, [cl, ch, rl, rh]);
        put(1, [self.samples_per_tile as u8, flags, il, ih]);
        put(2, [side.ilog2() as u8, mips as u8, 0, 0]);
        for (k, &(slot, code)) in entries.iter().enumerate() {
            let [sl, sh] = (slot as u16).to_le_bytes();
            put(TILE_ATLAS_HEADER_TEXELS + k as u32, [sl, sh, code, 255]);
        }
        let mut layers: Vec<Rgba8Image> = index
            .chunks_exact((per * 4) as usize)
            .map(|data| Rgba8Image {
                width: side,
                height: side,
                data: data.to_vec(),
            })
            .collect();
        for rect in &rects {
            layers.push(resample(&self.albedo, *rect, side));
            if let Some(normal) = &self.normal {
                layers.push(resample(normal, *rect, side));
            }
            if let Some(params) = &self.params {
                layers.push(resample(params, *rect, side));
            }
        }
        Ok(PackedTileAtlas {
            side,
            cols,
            rows,
            samples_per_tile: self.samples_per_tile,
            index_layers,
            slots: rects.len() as u32,
            stride,
            flags,
            layers,
        })
    }

    /// The layer side: the largest rectangle's texel extent rounded up to a power of two (or
    /// [`Self::max_texels`]), within [`TILE_ATLAS_MIN_SIDE`] and `cap`.
    fn side(&self, rects: &[[f32; 4]], cap: u32) -> u32 {
        let largest = rects
            .iter()
            .map(|r| {
                (r[2] * self.albedo.width as f32)
                    .max(r[3] * self.albedo.height as f32)
                    .ceil() as u32
            })
            .max()
            .unwrap_or(1);
        let mut side = largest.max(1).next_power_of_two();
        if self.max_texels > 0 {
            // Above 2^31 there is no larger power of two in `u32`: such a cap leaves the side as is.
            side = side.min(self.max_texels.checked_next_power_of_two().unwrap_or(u32::MAX));
        }
        let cap = cap.clamp(TILE_ATLAS_MIN_SIDE, TILE_ATLAS_MAX_SIDE);
        // A cap that is not a power of two rounds down to one.
        let cap = 1 << cap.ilog2();
        side.clamp(TILE_ATLAS_MIN_SIDE, cap)
    }
}

/// `rect` of `image` resampled to `side` × `side` (bilinear in byte space, clamped to the
/// rectangle's own texels so nothing outside it is read).
fn resample(image: &Rgba8Image, rect: [f32; 4], side: u32) -> Rgba8Image {
    let (w, h) = (image.width as f32, image.height as f32);
    // `validate` lets a rectangle start on the far edge (inside its slack): clamp the start to the
    // last texel so the reads stay inside the image.
    let x0 = (rect[0] * w).floor().clamp(0.0, w - 1.0);
    let y0 = (rect[1] * h).floor().clamp(0.0, h - 1.0);
    let x1 = ((rect[0] + rect[2]) * w).ceil().min(w).max(x0 + 1.0) - 1.0;
    let y1 = ((rect[1] + rect[3]) * h).ceil().min(h).max(y0 + 1.0) - 1.0;
    let at = |x: usize, y: usize, c: usize| f32::from(image.data[(y * image.width as usize + x) * 4 + c]);
    let mut data = Vec::with_capacity((side * side * 4) as usize);
    for j in 0..side {
        for i in 0..side {
            let fx = ((rect[0] + (i as f32 + 0.5) / side as f32 * rect[2]) * w - 0.5).clamp(x0, x1);
            let fy = ((rect[1] + (j as f32 + 0.5) / side as f32 * rect[3]) * h - 0.5).clamp(y0, y1);
            let (ix, iy) = (fx.floor(), fy.floor());
            let (tx, ty) = (fx - ix, fy - iy);
            let (xa, ya) = (ix as usize, iy as usize);
            let xb = (ix + 1.0).min(x1) as usize;
            let yb = (iy + 1.0).min(y1) as usize;
            for c in 0..4 {
                let top = at(xa, ya, c) * (1.0 - tx) + at(xb, ya, c) * tx;
                let bottom = at(xa, yb, c) * (1.0 - tx) + at(xb, yb, c) * tx;
                data.push((top * (1.0 - ty) + bottom * ty).round().clamp(0.0, 255.0) as u8);
            }
        }
    }
    Rgba8Image {
        width: side,
        height: side,
        data,
    }
}

/// What the terrain draw installed ([`TerrainTileAtlasHandle::report`]): the packed array and the
/// map geometry the pass addresses tiles with, plus the tile list for point queries.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct TileAtlasReport {
    /// Tile columns (+X).
    pub cols: u32,
    /// Tile rows (+Z).
    pub rows: u32,
    /// Height samples per tile side.
    pub samples_per_tile: u32,
    /// Distinct atlas rectangles (array slots).
    pub slots: u32,
    /// Layer side in texels (after the tier cap).
    pub side: u32,
    /// Array layers, index layers included.
    pub layers: u32,
    /// The slots carry normal maps.
    pub normal: bool,
    /// The slots carry parameter maps.
    pub params: bool,
    /// GPU bytes of the array with its mips.
    pub bytes: u64,
    /// The pass's map extent: `x + half_extent[0]` over `size[0]` is the map U (the terrain
    /// uniform's `half_width` / half depth lanes, grid origin folded in).
    pub half_extent: [f32; 2],
    /// World width and depth of the map (metres).
    pub size: [f32; 2],
    /// Height samples minus one along X and Z.
    pub sample_max: [f32; 2],
    /// The tiles as installed, row-major from the −X/−Z corner.
    #[serde(skip)]
    pub tiles: Vec<TileRect>,
}

/// The tile under world point `(x, z)`, as the pass finds it.
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize)]
pub struct TileAtlasHit {
    /// Tile column.
    pub col: u32,
    /// Tile row.
    pub row: u32,
    /// The tile's atlas rectangle and orientation.
    pub tile: TileRect,
    /// The point inside the drawn tile, `a` along +X and `b` along +Z (0..1).
    pub local: [f32; 2],
    /// The image point it reads ([`orient`]), `u` across, `v` down (0..1 of the rectangle).
    pub image: [f32; 2],
    /// That point in normalised atlas UV.
    pub atlas_uv: [f32; 2],
}

impl TileAtlasReport {
    /// The tile the pass reads at world `(x, z)` (the shader's `tile_surface` addressing), or
    /// `None` outside the map.
    #[must_use]
    pub fn tile_at(&self, x: f32, z: f32) -> Option<TileAtlasHit> {
        let s = [
            (x + self.half_extent[0]) / self.size[0] * self.sample_max[0],
            (z + self.half_extent[1]) / self.size[1] * self.sample_max[1],
        ];
        if !(s[0].is_finite() && s[1].is_finite())
            || s[0] < 0.0
            || s[1] < 0.0
            || s[0] > self.sample_max[0]
            || s[1] > self.sample_max[1]
        {
            return None;
        }
        let spt = self.samples_per_tile.max(1) as f32;
        let t = [s[0] / spt, s[1] / spt];
        let col = (t[0].floor() as u32).min(self.cols.saturating_sub(1));
        let row = (t[1].floor() as u32).min(self.rows.saturating_sub(1));
        let tile = *self.tiles.get((row * self.cols + col) as usize)?;
        let local = [
            (t[0] - col as f32).clamp(0.0, 1.0),
            (t[1] - row as f32).clamp(0.0, 1.0),
        ];
        let (u, v) = orient(tile.orientation, (local[0], local[1]));
        let [u0, v0, w, h] = tile.rect;
        Some(TileAtlasHit {
            col,
            row,
            tile,
            local,
            image: [u, v],
            atlas_uv: [u0 + u * w, v0 + v * h],
        })
    }
}

#[derive(Debug, Default)]
struct TileHandleState {
    linked: bool,
    report: Option<TileAtlasReport>,
    installs: u64,
}

/// A handle on a terrain draw's tile atlas state for the agent surface (`terrain.tile_atlas`):
/// insert `TerrainSharedDraw::tile_atlas_handle()` as a resource. The draw updates it on every
/// `set_tile_atlas`.
#[derive(Resource, Clone, Debug, Default)]
pub struct TerrainTileAtlasHandle {
    inner: Arc<Mutex<TileHandleState>>,
}

impl TerrainTileAtlasHandle {
    /// A handle a draw owns (linked).
    #[must_use]
    pub fn linked() -> Self {
        let handle = Self::default();
        handle.lock().linked = true;
        handle
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, TileHandleState> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether a terrain draw owns this handle.
    #[must_use]
    pub fn is_linked(&self) -> bool {
        self.lock().linked
    }

    /// The installed atlas, `None` when off.
    #[must_use]
    pub fn report(&self) -> Option<TileAtlasReport> {
        self.lock().report.clone()
    }

    /// How many atlases the draw has installed (removals not counted).
    #[must_use]
    pub fn installs(&self) -> u64 {
        self.lock().installs
    }

    /// Records what the draw installed (`None`: removed). Called by the draw.
    pub fn publish(&self, report: Option<TileAtlasReport>) {
        let mut state = self.lock();
        if report.is_some() {
            state.installs += 1;
        }
        state.report = report;
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    /// A 2 x 1 atlas of two 8 x 8 tiles: red on the left, green on the right.
    fn two_tile_atlas(tiles: Vec<TileRect>) -> TileAtlas {
        let mut data = Vec::new();
        for _y in 0..8 {
            for x in 0..16 {
                data.extend_from_slice(if x < 8 {
                    &[255, 0, 0, 255]
                } else {
                    &[0, 255, 0, 255]
                });
            }
        }
        TileAtlas {
            albedo: Rgba8Image {
                width: 16,
                height: 8,
                data,
            },
            normal: None,
            params: None,
            samples_per_tile: 4,
            tiles,
            max_texels: 0,
        }
    }

    const RED: [f32; 4] = [0.0, 0.0, 0.5, 1.0];
    const GREEN: [f32; 4] = [0.5, 0.0, 0.5, 1.0];

    #[test]
    fn orientation_codes_are_the_eight_symmetries_of_the_square() {
        let probe = (0.2, 0.7);
        let mut seen = Vec::new();
        for code in 0..8u8 {
            let (u, v) = orient(code, probe);
            assert!((0.0..=1.0).contains(&u) && (0.0..=1.0).contains(&v));
            let key = ((u * 10.0).round() as i32, (v * 10.0).round() as i32);
            assert!(!seen.contains(&key), "code {code} repeats another code");
            seen.push(key);
            // Corners go to corners.
            for corner in [(0.0, 0.0), (1.0, 0.0), (0.0, 1.0), (1.0, 1.0)] {
                let (u, v) = orient(code, corner);
                assert!(u == 0.0 || u == 1.0);
                assert!(v == 0.0 || v == 1.0);
            }
        }
        assert_eq!(orient(0, probe), probe, "code 0 is the identity");
        assert_eq!(
            orient(1, (0.0, 0.0)),
            (0.0, 1.0),
            "one quarter turn: (a, b) -> (b, 1 - a)"
        );
        assert_eq!(orient(4, probe), (0.8, 0.7), "bit 2 mirrors a");
        let (ax, az) = orient_axes(1);
        assert_eq!((ax, az), ([0.0, -1.0], [1.0, 0.0]));
    }

    #[test]
    fn pack_dedupes_rectangles_and_round_trips_the_index() {
        // A 9 x 5 heightfield with 4 samples per tile: a 2 x 1 tile grid.
        let atlas = two_tile_atlas(vec![
            TileRect {
                rect: RED,
                orientation: 0,
            },
            TileRect {
                rect: GREEN,
                orientation: 5,
            },
        ]);
        let packed = atlas.pack(9, 5, 256, 2048).unwrap();
        assert_eq!((packed.cols, packed.rows), (2, 1));
        assert_eq!(packed.side, 8, "the 8-texel rectangles keep their size");
        assert_eq!(packed.slots, 2);
        assert_eq!(packed.stride, 1);
        assert_eq!(packed.index_layers, 1);
        assert_eq!(packed.layers.len(), 3);
        assert_eq!(packed.entry(0, 0), Some((0, 0)));
        assert_eq!(packed.entry(1, 0), Some((1, 5)));
        assert_eq!(packed.entry(2, 0), None);
        // The header.
        assert_eq!(&packed.layers[0].data[0..8], &[2, 0, 1, 0, 4, TILE_FLAG_ON, 1, 0]);
        // Repeated rectangles share one slot.
        let atlas = two_tile_atlas(vec![
            TileRect {
                rect: RED,
                orientation: 0
            };
            4
        ]);
        let packed = atlas.pack(9, 9, 256, 2048).unwrap();
        assert_eq!(packed.slots, 1);
    }

    #[test]
    fn a_layer_holds_only_its_own_rectangle() {
        // Downsampling the red rectangle to 4 texels must not pull in the green neighbour.
        let mut atlas = two_tile_atlas(vec![
            TileRect {
                rect: RED,
                orientation: 0,
            },
            TileRect {
                rect: GREEN,
                orientation: 0,
            },
        ]);
        atlas.max_texels = 4;
        let packed = atlas.pack(9, 5, 256, 2048).unwrap();
        let red = &packed.layers[packed.index_layers as usize];
        assert!(
            red.data.as_chunks::<4>().0.iter().all(|p| *p == [255, 0, 0, 255]),
            "no green in the red tile"
        );
        assert_eq!(packed.albedo_at([1.0, 1.0]), Some([255, 0, 0, 255]));
        assert_eq!(packed.albedo_at([5.0, 1.0]), Some([0, 255, 0, 255]));
    }

    #[test]
    fn the_cpu_lookup_follows_the_orientation() {
        // One tile of a left-red / right-green image over a 5 x 5 heightfield.
        let atlas = two_tile_atlas(vec![TileRect {
            rect: [0.0, 0.0, 1.0, 1.0],
            orientation: 0,
        }]);
        let at = |code: u8, s: [f32; 2]| {
            let mut a = atlas.clone();
            a.tiles[0].orientation = code;
            a.pack(5, 5, 256, 2048).unwrap().albedo_at(s).unwrap()
        };
        // Identity: low X (a small) reads the image's left (red).
        assert_eq!(at(0, [0.5, 2.0]), [255, 0, 0, 255]);
        assert_eq!(at(0, [3.5, 2.0]), [0, 255, 0, 255]);
        // Mirror: low X reads the right (green).
        assert_eq!(at(4, [0.5, 2.0]), [0, 255, 0, 255]);
        // A quarter turn: u = b, so low Z reads red and high Z green, whatever X.
        assert_eq!(at(1, [2.0, 0.5]), [255, 0, 0, 255]);
        assert_eq!(at(1, [2.0, 3.5]), [0, 255, 0, 255]);
    }

    #[test]
    fn bad_atlases_are_refused_with_stable_codes() {
        let good = two_tile_atlas(vec![
            TileRect {
                rect: RED,
                orientation: 0,
            },
            TileRect {
                rect: GREEN,
                orientation: 0,
            },
        ]);
        assert!(good.validate(9, 5).is_ok());
        let count = good.validate(17, 5).unwrap_err();
        assert_eq!(count.code(), "tile_atlas_tile_count");
        let mut bad = good.clone();
        bad.tiles[1].orientation = 8;
        assert_eq!(bad.validate(9, 5).unwrap_err().code(), "tile_atlas_bad_tile");
        let mut bad = good.clone();
        bad.tiles[0].rect = [0.9, 0.0, 0.5, 1.0];
        assert_eq!(bad.validate(9, 5).unwrap_err().code(), "tile_atlas_bad_tile");
        let mut bad = good.clone();
        bad.normal = Some(Rgba8Image::solid(8, 8, [128, 128, 255, 255]));
        assert_eq!(bad.validate(9, 5).unwrap_err().code(), "tile_atlas_size_mismatch");
        let mut bad = good.clone();
        bad.albedo.data.pop();
        assert_eq!(bad.validate(9, 5).unwrap_err().code(), "tile_atlas_bad_image");
        let mut bad = good.clone();
        bad.samples_per_tile = 0;
        assert_eq!(
            bad.validate(9, 5).unwrap_err().code(),
            "tile_atlas_bad_samples_per_tile"
        );
        let too_many = good.pack(9, 5, 256, 2).unwrap_err();
        assert_eq!(too_many.code(), "tile_atlas_too_many_layers");
    }

    #[test]
    fn tier_caps_shrink_the_layers_and_stride_counts_the_maps() {
        let mut atlas = TileAtlas {
            albedo: Rgba8Image::solid(512, 512, [9, 9, 9, 255]),
            normal: Some(Rgba8Image::solid(512, 512, [128, 128, 255, 255])),
            params: Some(Rgba8Image::solid(512, 512, [255, 200, 0, 255])),
            samples_per_tile: 4,
            tiles: vec![
                TileRect {
                    rect: [0.0, 0.0, 1.0, 1.0],
                    orientation: 0,
                };
                1
            ],
            max_texels: 0,
        };
        let desktop = atlas.pack(5, 5, tile_atlas_side_cap(None), 2048).unwrap();
        assert_eq!(desktop.side, 256);
        assert_eq!(desktop.stride, 3);
        assert_eq!(desktop.flags, TILE_FLAG_ON | TILE_FLAG_NORMAL | TILE_FLAG_PARAMS);
        let deck = atlas
            .pack(
                5,
                5,
                tile_atlas_side_cap(Some(regia_render::RenderProfilePreset::Deck)),
                2048,
            )
            .unwrap();
        assert_eq!(deck.side, 128);
        let mobile = atlas
            .pack(
                5,
                5,
                tile_atlas_side_cap(Some(regia_render::RenderProfilePreset::MobileLow)),
                2048,
            )
            .unwrap();
        assert_eq!(mobile.side, 64);
        atlas.max_texels = 32;
        assert_eq!(atlas.pack(5, 5, 256, 2048).unwrap().side, 32);
        assert!(mobile.bytes() < deck.bytes() && deck.bytes() < desktop.bytes());
    }

    #[test]
    fn the_report_finds_the_tile_under_a_world_point() {
        let report = TileAtlasReport {
            cols: 2,
            rows: 1,
            samples_per_tile: 4,
            slots: 2,
            side: 8,
            layers: 3,
            normal: false,
            params: false,
            bytes: 0,
            half_extent: [4.0, 2.0],
            size: [8.0, 4.0],
            sample_max: [8.0, 4.0],
            tiles: vec![
                TileRect {
                    rect: RED,
                    orientation: 0,
                },
                TileRect {
                    rect: GREEN,
                    orientation: 1,
                },
            ],
        };
        let left = report.tile_at(-3.0, 0.0).unwrap();
        assert_eq!((left.col, left.row, left.tile.rect), (0, 0, RED));
        assert_eq!(left.local, [0.25, 0.5]);
        assert_eq!(left.atlas_uv, [0.125, 0.5]);
        let right = report.tile_at(1.0, -1.0).unwrap();
        assert_eq!((right.col, right.tile.orientation), (1, 1));
        // A quarter turn: (a, b) -> (b, 1 - a).
        assert_eq!(right.image, [0.25, 0.75]);
        assert!(report.tile_at(9.0, 0.0).is_none(), "outside the map");
        let handle = TerrainTileAtlasHandle::linked();
        assert!(handle.is_linked() && handle.report().is_none());
        handle.publish(Some(report.clone()));
        assert_eq!(handle.installs(), 1);
        assert_eq!(handle.report().map(|r| r.cols), Some(2));
        handle.publish(None);
        assert!(handle.report().is_none());
        assert!(!TerrainTileAtlasHandle::default().is_linked());
    }
}
