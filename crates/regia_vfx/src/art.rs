// SPDX-License-Identifier: MPL-2.0
//! Host art for particles (`.vfx.ron` v10, ADR-16083): textures and texture arrays an emitter
//! draws in place of the procedural sprite, and the per-emitter record the render shaders read.
//!
//! A host registers a [`VfxTexture`] (one image, or several as a texture array) with
//! [`crate::scene::VfxLibrary::add_texture`]. On first use the GPU resamples every layer to
//! [`ART_SIZE`]² and builds its mip chain on the CPU, then copies it into one shared
//! `Rgba8UnormSrgb` 2D array of [`ART_MAX_LAYERS`] layers (`VfxGpu::art_texture_slot`). One array
//! keeps the particle bind group fixed, so a textured emitter draws in the same pipelines and
//! the same instanced draws as a procedural one. A flipbook sheet keeps its grid: its cells are
//! resampled with the image, and the shader addresses them by UV.

use crate::format::{BlendMode, ParticleShading, RenderModule, TextureAddress, TextureFilter};

/// Side in texels of every layer of the shared particle art array.
pub const ART_SIZE: u32 = 256;

/// Mip levels of the shared particle art array (`ART_SIZE` down to 1 texel).
pub const ART_MIP_LEVELS: u32 = ART_SIZE.ilog2() + 1;

/// Layers of the shared particle art array: every registered texture layer (colour and normal
/// maps) takes one, for the life of the `VfxGpu`.
pub const ART_MAX_LAYERS: u32 = 64;

/// Explicit UV rectangles the GPU holds across every emitter (`.vfx.ron` v10 `render.uv_rects`,
/// one run per distinct list).
pub const ART_MAX_RECTS: usize = 256;

/// Largest side of a source image [`ArtImage::from_rgba8`] accepts.
pub const ART_MAX_SOURCE_SIZE: u32 = 8192;

/// Bits of the `x` word of the emitter art record ([`art_record`]), shared with the shaders.
pub mod flags {
    /// The emitter draws a host texture.
    pub const TEXTURED: u32 = 1;
    /// The texture is premultiplied ([`crate::format::BlendMode::Premultiplied`]).
    pub const PREMULTIPLIED: u32 = 1 << 1;
    /// Shift of the 2-bit address mode (0 clamp, 1 repeat, 2 mirror).
    pub const ADDRESS_SHIFT: u32 = 2;
    /// Nearest-texel filtering.
    pub const NEAREST: u32 = 1 << 4;
    /// Always sample the full-resolution level.
    pub const NO_MIPS: u32 = 1 << 5;
    /// Lit particle material.
    pub const LIT: u32 = 1 << 6;
    /// A normal map is bound (its first layer in the `y` word's high half).
    pub const NORMAL_MAP: u32 = 1 << 7;
    /// Frames come from the explicit UV rect run in the `z` word.
    pub const RECTS: u32 = 1 << 8;
    /// A particle material replaces the built-in shading.
    pub const MATERIAL: u32 = 1 << 9;
    /// The refraction card bends the background along the outward radial direction of a shock
    /// front instead of by turbulent noise. Independent of the other bits.
    pub const SHOCK_FRONT: u32 = 1 << 10;
    /// A motion-vector texture is bound ([`super::with_motion_vectors`]).
    pub const MOTION: u32 = 1 << 11;
    /// Shift of the motion-vector strength, a 16-bit fraction of 1, in the top half of the word.
    pub const MOTION_STRENGTH_SHIFT: u32 = 16;
}

/// Errors from registering or resolving particle art.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum VfxArtError {
    /// No texture was registered under the emitter's name.
    #[error("texture '{0}' is not registered with the vfx library")]
    Missing(String),
    /// The pixel data does not match the size, or a side is 0 or over [`ART_MAX_SOURCE_SIZE`].
    #[error("bad texture image: {0}")]
    BadImage(String),
    /// A texture array with no layers, or more than [`ART_MAX_LAYERS`].
    #[error("a texture needs 1..={max} layers, got {layers}", max = ART_MAX_LAYERS)]
    BadLayers {
        /// Layers given.
        layers: usize,
    },
    /// The shared art array (or the UV rect table) has no room left.
    #[error("particle art is full: {0}")]
    Full(String),
}

impl VfxArtError {
    /// The agent-protocol error code: `missing_texture`, `art_full`, or `bad_texture`.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::Missing(_) => "missing_texture",
            Self::Full(_) => "art_full",
            Self::BadImage(_) | Self::BadLayers { .. } => "bad_texture",
        }
    }
}

/// One RGBA8 image (sRGB colour, straight or premultiplied alpha as the emitter's blend says).
#[derive(Debug, Clone, PartialEq)]
pub struct ArtImage {
    width: u32,
    height: u32,
    rgba: Vec<u8>,
}

impl ArtImage {
    /// An image of `width × height` texels, rows top to bottom, 4 bytes per texel.
    pub fn from_rgba8(width: u32, height: u32, rgba: Vec<u8>) -> Result<Self, VfxArtError> {
        if width == 0 || height == 0 || width > ART_MAX_SOURCE_SIZE || height > ART_MAX_SOURCE_SIZE {
            return Err(VfxArtError::BadImage(format!(
                "{width}x{height} is outside 1..={ART_MAX_SOURCE_SIZE} per side"
            )));
        }
        let want = width as usize * height as usize * 4;
        if rgba.len() != want {
            return Err(VfxArtError::BadImage(format!(
                "{width}x{height} needs {want} bytes, got {}",
                rgba.len()
            )));
        }
        Ok(Self { width, height, rgba })
    }

    /// A one-texel image of `rgba`.
    #[must_use]
    pub fn solid(rgba: [u8; 4]) -> Self {
        Self {
            width: 1,
            height: 1,
            rgba: rgba.to_vec(),
        }
    }

    /// Width in texels.
    #[must_use]
    pub fn width(&self) -> u32 {
        self.width
    }

    /// Height in texels.
    #[must_use]
    pub fn height(&self) -> u32 {
        self.height
    }

    /// The texels, rows top to bottom.
    #[must_use]
    pub fn rgba(&self) -> &[u8] {
        &self.rgba
    }
}

/// A particle texture: one image, or several layers of a texture array (a flipbook whose frames
/// run past one sheet continues on the next layer).
#[derive(Debug, Clone, PartialEq)]
pub struct VfxTexture {
    layers: Vec<ArtImage>,
    filter: TextureFilter,
}

impl VfxTexture {
    /// A single-layer texture.
    #[must_use]
    pub fn single(image: ArtImage) -> Self {
        Self {
            layers: vec![image],
            filter: TextureFilter::Linear,
        }
    }

    /// A texture array of `layers` (1..=[`ART_MAX_LAYERS`]).
    pub fn array(layers: Vec<ArtImage>) -> Result<Self, VfxArtError> {
        if layers.is_empty() || layers.len() > ART_MAX_LAYERS as usize {
            return Err(VfxArtError::BadLayers { layers: layers.len() });
        }
        Ok(Self {
            layers,
            filter: TextureFilter::Linear,
        })
    }

    /// Resamples to [`ART_SIZE`] with `filter` when the image is enlarged: `Nearest` keeps pixel
    /// art's hard texel edges, `Linear` (the default) interpolates. Shrinking always averages
    /// the covered texels.
    #[must_use]
    pub fn with_resample(mut self, filter: TextureFilter) -> Self {
        self.filter = filter;
        self
    }

    /// The layers.
    #[must_use]
    pub fn layers(&self) -> &[ArtImage] {
        &self.layers
    }

    /// Layer count.
    #[must_use]
    pub fn layer_count(&self) -> u32 {
        self.layers.len() as u32
    }

    /// Every mip level of layer `layer` at [`ART_SIZE`], largest first (`ART_MIP_LEVELS` of them).
    #[must_use]
    pub fn layer_mips(&self, layer: usize) -> Vec<Vec<u8>> {
        let Some(image) = self.layers.get(layer) else {
            return Vec::new();
        };
        let base = resample(image, ART_SIZE, self.filter);
        let mut mips = vec![base];
        let mut size = ART_SIZE;
        while size > 1 {
            let next = mips.last().map(|m| downsample_half(m, size)).unwrap_or_default();
            size /= 2;
            mips.push(next);
        }
        mips
    }
}

/// Where a registered texture sits in the shared art array.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArtSlot {
    /// First layer.
    pub first_layer: u32,
    /// Layer count.
    pub layers: u32,
}

/// A run of explicit UV rects in the GPU table: `(first, count)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RectRun {
    /// First rect.
    pub first: u32,
    /// Rect count.
    pub count: u32,
}

/// The emitter's art record (`EmitterGpu::art`) for `render`, given where its textures and rects
/// were placed. `color` is `None` when the emitter has no texture or it did not resolve: the
/// record then only carries the material bits (a mesh particle's lit material) and the procedural
/// sprite draws.
///
/// - `x`: [`flags`].
/// - `y`: first colour layer | first normal-map layer << 8 | normal-map layers << 16 (8 bits
///   each; the array has [`ART_MAX_LAYERS`] layers).
/// - `z`: first rect | rect count << 16.
/// - `w`: sheet columns | rows << 8 | colour layers << 16 (8 bits each).
///
/// [`with_motion_vectors`] fills the top bytes of `y` and `w` and the top half of `x`.
#[must_use]
pub fn art_record(
    render: &RenderModule,
    color: Option<ArtSlot>,
    normal: Option<ArtSlot>,
    rects: Option<RectRun>,
) -> [u32; 4] {
    let mut x = 0;
    let mut y = 0;
    let mut z = 0;
    let mut w = 0;
    if let Some(material) = &render.material {
        x |= flags::MATERIAL;
        if material.shading == ParticleShading::Lit {
            x |= flags::LIT;
            if let Some(n) = normal {
                x |= flags::NORMAL_MAP;
                y |= ((n.first_layer & 0xff) << 8) | ((n.layers & 0xff) << 16);
            }
        }
    }
    if let (Some(tex), Some(slot)) = (&render.texture, color) {
        x |= flags::TEXTURED;
        if render.blend == BlendMode::Premultiplied {
            x |= flags::PREMULTIPLIED;
        }
        let address = match tex.address {
            TextureAddress::Clamp => 0,
            TextureAddress::Repeat => 1,
            TextureAddress::Mirror => 2,
        };
        x |= address << flags::ADDRESS_SHIFT;
        if tex.filter == TextureFilter::Nearest {
            x |= flags::NEAREST;
        }
        if !tex.mipmaps {
            x |= flags::NO_MIPS;
        }
        // `lit: true` on a textured sprite without a material shades it as the lit material: the
        // built-in puff lighting reads the procedural atlas, not the host texture.
        if render.material.is_none() && render.lit {
            x |= flags::MATERIAL | flags::LIT;
        }
        y |= slot.first_layer & 0xff;
        if let Some(run) = rects {
            x |= flags::RECTS;
            z = (run.first & 0xffff) | ((run.count & 0xffff) << 16);
        }
        let (cols, rows) = render
            .flipbook
            .map(|f| (f.cols.clamp(1, 255), f.rows.clamp(1, 255)))
            .unwrap_or((1, 1));
        w = cols | (rows << 8) | ((slot.layers & 0xff) << 16);
    }
    [x, y, z, w]
}

/// `record` (an [`art_record`]) with the flipbook's motion-vector texture in `motion`
/// (`render.motion_vectors`): [`flags::MOTION`] and the strength in the top half of `x`, the first
/// layer in the top byte of `y` and the layer count in the top byte of `w`. A record without a
/// texture, or a render module without motion vectors, is returned as it was.
#[must_use]
pub fn with_motion_vectors(record: [u32; 4], render: &RenderModule, motion: ArtSlot) -> [u32; 4] {
    let Some(def) = &render.motion_vectors else {
        return record;
    };
    let [x, y, z, w] = record;
    if x & flags::TEXTURED == 0 {
        return record;
    }
    let strength = (def.strength.clamp(0.0, 1.0) * 65535.0).round() as u32;
    [
        x | flags::MOTION | (strength << flags::MOTION_STRENGTH_SHIFT),
        y | ((motion.first_layer & 0xff) << 24),
        z,
        w | ((motion.layers & 0xff) << 24),
    ]
}

/// Resamples `image` to `size × size` (separable: box average when shrinking an axis, linear or
/// nearest when enlarging it).
fn resample(image: &ArtImage, size: u32, filter: TextureFilter) -> Vec<u8> {
    let (w, h) = (image.width as usize, image.height as usize);
    let s = size as usize;
    let src: Vec<f32> = image.rgba.iter().map(|&b| f32::from(b)).collect();
    // Rows first: w → s along x, for each of the h rows.
    let mut rows = vec![0.0f32; s * h * 4];
    let mut line_in = vec![0.0f32; w];
    let mut line_out = vec![0.0f32; s];
    for y in 0..h {
        for c in 0..4 {
            for (x, v) in line_in.iter_mut().enumerate() {
                *v = src[(y * w + x) * 4 + c];
            }
            resample_line(&line_in, &mut line_out, filter);
            for (x, v) in line_out.iter().enumerate() {
                rows[(y * s + x) * 4 + c] = *v;
            }
        }
    }
    // Then columns: h → s along y.
    let mut out = vec![0u8; s * s * 4];
    let mut col_in = vec![0.0f32; h];
    for x in 0..s {
        for c in 0..4 {
            for (y, v) in col_in.iter_mut().enumerate() {
                *v = rows[(y * s + x) * 4 + c];
            }
            resample_line(&col_in, &mut line_out, filter);
            for (y, v) in line_out.iter().enumerate() {
                out[(y * s + x) * 4 + c] = v.round().clamp(0.0, 255.0) as u8;
            }
        }
    }
    out
}

/// Resamples one line of samples to `dst.len()` with texel-centre alignment.
fn resample_line(src: &[f32], dst: &mut [f32], filter: TextureFilter) {
    let n = src.len();
    let m = dst.len();
    if n == m {
        dst.copy_from_slice(src);
        return;
    }
    let scale = n as f32 / m as f32;
    if n > m {
        // Shrink: the mean over the source span of each destination texel, partial texels weighted.
        for (i, d) in dst.iter_mut().enumerate() {
            let a = i as f32 * scale;
            let b = a + scale;
            let mut sum = 0.0;
            let mut j = a.floor() as usize;
            while (j as f32) < b && j < n {
                let lo = a.max(j as f32);
                let hi = b.min(j as f32 + 1.0);
                sum += src[j] * (hi - lo).max(0.0);
                j += 1;
            }
            *d = sum / scale;
        }
        return;
    }
    for (i, d) in dst.iter_mut().enumerate() {
        let x = (i as f32 + 0.5) * scale - 0.5;
        *d = match filter {
            TextureFilter::Nearest => {
                src[((i as f32 + 0.5) * scale).floor().clamp(0.0, (n - 1) as f32) as usize]
            }
            TextureFilter::Linear => {
                let x0 = x.floor().clamp(0.0, (n - 1) as f32);
                let x1 = (x0 + 1.0).min((n - 1) as f32);
                let t = (x - x0).clamp(0.0, 1.0);
                src[x0 as usize] * (1.0 - t) + src[x1 as usize] * t
            }
        };
    }
}

/// The next mip of a `size × size` RGBA8 level: the mean of each 2×2 block.
fn downsample_half(level: &[u8], size: u32) -> Vec<u8> {
    let s = size as usize;
    let h = (s / 2).max(1);
    let mut out = vec![0u8; h * h * 4];
    for y in 0..h {
        for x in 0..h {
            for c in 0..4 {
                let at = |xx: usize, yy: usize| u32::from(level[(yy.min(s - 1) * s + xx.min(s - 1)) * 4 + c]);
                let sum =
                    at(2 * x, 2 * y) + at(2 * x + 1, 2 * y) + at(2 * x, 2 * y + 1) + at(2 * x + 1, 2 * y + 1);
                out[(y * h + x) * 4 + c] = ((sum + 2) / 4) as u8;
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::{
        FlipbookDef, FlipbookMode, MotionVectorsDef, ParticleMaterialDef, ParticleTextureDef,
    };

    fn quadrants(size: u32) -> ArtImage {
        let mut rgba = Vec::new();
        for y in 0..size {
            for x in 0..size {
                let px = match (x < size / 2, y < size / 2) {
                    (true, true) => [255, 0, 0, 255],
                    (false, true) => [0, 255, 0, 255],
                    (true, false) => [0, 0, 255, 255],
                    (false, false) => [255, 255, 255, 0],
                };
                rgba.extend_from_slice(&px);
            }
        }
        ArtImage::from_rgba8(size, size, rgba).expect("image")
    }

    #[test]
    fn images_check_their_size() {
        assert!(ArtImage::from_rgba8(2, 2, vec![0; 16]).is_ok());
        assert_eq!(
            ArtImage::from_rgba8(2, 2, vec![0; 15]).map_err(|e| e.code()),
            Err("bad_texture")
        );
        assert_eq!(
            ArtImage::from_rgba8(0, 2, vec![]).map_err(|e| e.code()),
            Err("bad_texture")
        );
        assert_eq!(
            VfxTexture::array(Vec::new()).map_err(|e| e.code()),
            Err("bad_texture")
        );
    }

    #[test]
    fn resampling_keeps_quadrants_and_mips_reach_one_texel() {
        for source in [16, 256, 1024] {
            let tex = VfxTexture::single(quadrants(source));
            let mips = tex.layer_mips(0);
            assert_eq!(mips.len() as u32, ART_MIP_LEVELS);
            assert_eq!(mips[0].len(), (ART_SIZE * ART_SIZE * 4) as usize);
            assert_eq!(mips.last().map(Vec::len), Some(4));
            let s = ART_SIZE as usize;
            let px = |x: usize, y: usize| &mips[0][(y * s + x) * 4..(y * s + x) * 4 + 4];
            assert_eq!(px(s / 4, s / 4), [255, 0, 0, 255], "source {source}");
            assert_eq!(px(3 * s / 4, s / 4), [0, 255, 0, 255], "source {source}");
            assert_eq!(px(s / 4, 3 * s / 4), [0, 0, 255, 255], "source {source}");
            assert_eq!(px(3 * s / 4, 3 * s / 4)[3], 0, "source {source}");
        }
    }

    #[test]
    fn nearest_enlarging_keeps_hard_texel_edges() {
        let tex = VfxTexture::single(quadrants(2)).with_resample(TextureFilter::Nearest);
        let mips = tex.layer_mips(0);
        let s = ART_SIZE as usize;
        // The texel just left of the centre line is still pure red, the one right of it pure green.
        assert_eq!(&mips[0][(s / 2 - 1) * 4..(s / 2 - 1) * 4 + 4], [255, 0, 0, 255]);
        assert_eq!(&mips[0][(s / 2) * 4..(s / 2) * 4 + 4], [0, 255, 0, 255]);
    }

    #[test]
    fn the_record_packs_the_texture_sheet_and_material() {
        let mut render = RenderModule::default();
        assert_eq!(
            art_record(&render, None, None, None),
            [0; 4],
            "procedural default"
        );
        render.texture = Some(ParticleTextureDef {
            name: "sheet".into(),
            filter: TextureFilter::Nearest,
            address: TextureAddress::Mirror,
            mipmaps: false,
        });
        render.blend = BlendMode::Premultiplied;
        render.flipbook = Some(FlipbookDef {
            cols: 4,
            rows: 3,
            frames: 12,
            mode: FlipbookMode::OverLife,
            random_start: false,
            blend_frames: false,
        });
        render.material = Some(ParticleMaterialDef {
            shading: ParticleShading::Lit,
            normal_map: Some("n".into()),
        });
        let color = ArtSlot {
            first_layer: 5,
            layers: 2,
        };
        let normal = ArtSlot {
            first_layer: 9,
            layers: 1,
        };
        let r = art_record(
            &render,
            Some(color),
            Some(normal),
            Some(RectRun { first: 7, count: 3 }),
        );
        let want = flags::TEXTURED
            | flags::PREMULTIPLIED
            | (2 << flags::ADDRESS_SHIFT)
            | flags::NEAREST
            | flags::NO_MIPS
            | flags::LIT
            | flags::NORMAL_MAP
            | flags::RECTS
            | flags::MATERIAL;
        assert_eq!(
            r,
            [
                want,
                5 | (9 << 8) | (1 << 16),
                7 | (3 << 16),
                4 | (3 << 8) | (2 << 16)
            ]
        );
        // Motion vectors use bits the rest of the record leaves clear.
        let motion = ArtSlot {
            first_layer: 63,
            layers: 1,
        };
        assert_eq!(with_motion_vectors(r, &render, motion), r, "no motion vectors");
        render.motion_vectors = Some(MotionVectorsDef {
            texture: "mv".into(),
            strength: 0.5,
        });
        let m = with_motion_vectors(r, &render, motion);
        assert_eq!(m[0] & 0xffff, want | flags::MOTION);
        assert_eq!(m[0] >> flags::MOTION_STRENGTH_SHIFT, 32768);
        assert_eq!([m[1] & 0xff_ffff, m[2], m[3] & 0xff_ffff], [r[1], r[2], r[3]]);
        assert_eq!((m[1] >> 24, m[3] >> 24), (63, 1));
        assert_eq!(with_motion_vectors([0; 4], &render, motion), [0; 4], "no texture");
        // An unresolved texture keeps the procedural sprite (no textured bit).
        assert_eq!(art_record(&render, None, None, None)[0] & flags::TEXTURED, 0);
    }

    /// Every flag has its own bits below the strength field, and the shader's copies agree.
    #[test]
    fn art_flags_do_not_overlap_and_match_the_shader() {
        let flags = [
            ("TEXTURED", flags::TEXTURED),
            ("PREMULTIPLIED", flags::PREMULTIPLIED),
            ("ADDRESS", 3 << flags::ADDRESS_SHIFT),
            ("NEAREST", flags::NEAREST),
            ("NO_MIPS", flags::NO_MIPS),
            ("LIT", flags::LIT),
            ("NORMAL_MAP", flags::NORMAL_MAP),
            ("RECTS", flags::RECTS),
            ("MATERIAL", flags::MATERIAL),
            ("SHOCK_FRONT", flags::SHOCK_FRONT),
            ("MOTION", flags::MOTION),
            ("strength", 0xffff << flags::MOTION_STRENGTH_SHIFT),
        ];
        let mut used = 0;
        for (name, bits) in flags {
            assert_eq!(used & bits, 0, "{name} shares a bit with an earlier flag");
            used |= bits;
        }
        let src = include_str!("gpu/shaders.rs");
        for (name, bits) in flags {
            // The address mode, the material flag and the strength have no constant in the shader.
            if !matches!(name, "ADDRESS" | "MATERIAL" | "strength") {
                assert!(
                    src.contains(&format!("const ART_{name}: u32 = {bits}u;")),
                    "{name}"
                );
            }
        }
    }
}
