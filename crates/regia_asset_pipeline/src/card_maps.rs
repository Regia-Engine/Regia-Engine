// SPDX-License-Identifier: MPL-2.0
//! Baked card-map import and cook (ADR-15545). Reuses the texture encoders, mip generator and
//! coverage-preservation implementation. No material or texture file format is changed.

use std::path::{Path, PathBuf};

use regia_asset::{CookedTexture, TextureCookUsage};
use regia_render::hair::cards::{ALL, CardMaps, pack_channels};
use regia_render::{GraphTexture, LabTexture};

use crate::{TextureCookError, TextureCookQuality};

/// Files exported for a card. Separate maps override the corresponding packed channel.
/// Every scalar map is read from R without gamma conversion; dimensions must match T2.
#[derive(Clone, Debug)]
pub struct CardMapSources {
    /// Preferred packed linear RGBA strand map.
    pub strand: Option<PathBuf>,
    /// Root-to-tip single-channel map.
    pub root_to_tip: Option<PathBuf>,
    /// Optical depth single-channel map.
    pub depth: Option<PathBuf>,
    /// Normalized strand identity single-channel map.
    pub strand_id: Option<PathBuf>,
    /// Perceptual lobe roughness single-channel map.
    pub roughness: Option<PathBuf>,
    /// Linear XY direction map; may have its own resolution.
    pub flow: Option<PathBuf>,
    /// Active packed channels when `strand` is provided; defaults to all four.
    pub channels: u8,
}

impl Default for CardMapSources {
    fn default() -> Self {
        Self {
            strand: None,
            root_to_tip: None,
            depth: None,
            strand_id: None,
            roughness: None,
            flow: None,
            channels: ALL,
        }
    }
}

/// A malformed card export or a source image that could not be opened.
#[derive(Debug, thiserror::Error)]
pub enum CardMapError {
    /// The image decoder or file read failed.
    #[error("card_map_image: {0}")]
    Image(#[from] image::ImageError),
    /// A scalar channel's dimensions differ from the packed texture's, or a size is invalid.
    #[error("card_map_dimensions: all strand channels must have identical nonzero dimensions")]
    Dimensions,
    /// Cooked/shared/dynamic images must be decoded by the caller before a source re-cook.
    #[error("card_map_source: cooking requires valid RGBA8 source pixels in linear color space")]
    Source,
    /// A texture encoder rejected the image.
    #[error("card_map_cook: {0}")]
    Cook(#[from] TextureCookError),
}

fn read(path: &Path) -> Result<LabTexture, CardMapError> {
    let image = image::open(path)?.to_rgba8();
    Ok(LabTexture {
        width: image.width(),
        height: image.height(),
        rgba: image.into_raw(),
    })
}

/// Import T2/T3 or separate scalar images and pack T2. With no maps, returns the original hair
/// fallback. Separate channels override the packed channel and enable only their own bit.
///
/// # Errors
/// [`CardMapError`] for a missing/invalid image or differing scalar-map dimensions.
pub fn import_card_maps(sources: &CardMapSources) -> Result<CardMaps, CardMapError> {
    let _span = tracing::info_span!("import_card_maps").entered();
    let packed = sources.strand.as_deref().map(read).transpose()?;
    let paths = [
        &sources.root_to_tip,
        &sources.depth,
        &sources.strand_id,
        &sources.roughness,
    ];
    let separate: Vec<_> = paths
        .iter()
        .map(|p| p.as_deref().map(read).transpose())
        .collect::<Result<_, _>>()?;
    let mut maps = CardMaps::EMPTY;
    if let Some(reference) = packed.as_ref().or_else(|| separate.iter().flatten().next()) {
        let (width, height) = (reference.width, reference.height);
        if separate
            .iter()
            .flatten()
            .any(|tex| (tex.width, tex.height) != (width, height))
        {
            return Err(CardMapError::Dimensions);
        }
        let scalar: Vec<Option<Vec<u8>>> = separate
            .iter()
            .map(|map| {
                map.as_ref()
                    .map(|tex| tex.rgba.as_chunks::<4>().0.iter().map(|p| p[0]).collect())
            })
            .collect();
        let (mut texture, mut channels) =
            pack_channels(width, height, std::array::from_fn(|i| scalar[i].as_deref()))
                .map_err(|_| CardMapError::Dimensions)?;
        if let Some(packed) = &packed {
            for (dst, src) in texture
                .rgba
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .zip(packed.rgba.as_chunks::<4>().0)
            {
                for (i, value) in dst.iter_mut().enumerate() {
                    if separate[i].is_none() {
                        *value = src[i];
                    }
                }
            }
            channels |= sources.channels & ALL;
        }
        maps.strand = Some(GraphTexture::rgba(texture, false));
        maps.channels = channels;
    }
    maps.flow = sources
        .flow
        .as_deref()
        .map(read)
        .transpose()?
        .map(|image| GraphTexture::rgba(image, false));
    Ok(maps)
}

/// Mip interpretation for T0 alpha. Do not coverage-scale temporal probability mips: changing
/// their mean would thicken the stochastic silhouette. Fixed-cutoff frames use Castaño scaling.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum CardMipPolicy {
    /// Box-filtered probability for hashed alpha and sorted blending (TSR/TAA default).
    #[default]
    Temporal,
    /// Preserve level-0 passing coverage at this hard cutoff, in 0..1.
    Cutoff(f32),
}

/// Cook T0 with the chosen alpha stabilizer, through the existing encoder and mip path.
///
/// # Errors
/// [`TextureCookError`] for invalid source dimensions, buffers or encoder failures.
pub fn cook_card_albedo(
    texture: &LabTexture,
    policy: CardMipPolicy,
    platform: &str,
    quality: TextureCookQuality,
) -> Result<CookedTexture, TextureCookError> {
    let cutoff = match policy {
        CardMipPolicy::Temporal => None,
        CardMipPolicy::Cutoff(cutoff) => Some(cutoff),
    };
    crate::cook_texture_rgba8_coverage(
        texture.width,
        texture.height,
        &texture.rgba,
        TextureCookUsage::ColorSrgb,
        platform,
        quality,
        cutoff,
    )
}

/// Cooked T2/T3. These are existing KTX2 texture payloads, not a new container format.
#[derive(Clone, Debug)]
pub struct CookedCardMaps {
    /// Linear packed strand texture (BC7 on desktop; ASTC/ETC2 on mobile).
    pub strand: Option<CookedTexture>,
    /// Linear two-channel flow (BC5 on desktop; RG ASTC/EAC on mobile).
    pub flow: Option<CookedTexture>,
    /// Enabled T2 channels; keep this beside the textures on the runtime material.
    pub channels: u8,
}

/// Cook T2 as linear data and T3 as two independent XY channels, including the mobile RG layout.
/// A flow vector is never decoded as a normal: Z is unused and must not change XY.
///
/// # Errors
/// [`CardMapError`] for invalid source pixels or an encoder failure.
pub fn cook_card_maps(
    maps: &CardMaps,
    platform: &str,
    quality: TextureCookQuality,
) -> Result<CookedCardMaps, CardMapError> {
    let _span = tracing::info_span!("cook_card_maps").entered();
    let cook = |map: &GraphTexture, flow: bool| {
        let image = &map.image;
        if map.srgb
            || image.width == 0
            || image.height == 0
            || image.width > 8192
            || image.height > 8192
            || image.rgba.len() as u64 != u64::from(image.width) * u64::from(image.height) * 4
        {
            return Err(CardMapError::Source);
        }
        Ok(if flow {
            crate::texture_compress::cook_texture_rgba8_content(
                image.width,
                image.height,
                &image.rgba,
                TextureCookUsage::NormalMap,
                platform,
                quality,
                crate::texture_compress::AstcContent::Rg,
            )?
        } else {
            crate::cook_texture_rgba8(
                image.width,
                image.height,
                &image.rgba,
                TextureCookUsage::ColorLinear,
                platform,
                quality,
            )?
        })
    };
    Ok(CookedCardMaps {
        strand: maps.strand.as_ref().map(|m| cook(m, false)).transpose()?,
        flow: maps.flow.as_ref().map(|m| cook(m, true)).transpose()?,
        channels: maps.channels & ALL,
    })
}

impl CookedCardMaps {
    /// Bind the cooked textures through the renderer's existing native-compression / RGBA decode
    /// fallback path. Set the material's `hair` factors separately; this creates only its maps.
    ///
    /// # Errors
    /// A cooked texture has an unsupported or malformed KTX2 payload.
    pub fn runtime_maps(&self) -> Result<CardMaps, regia_render::CompressedTextureError> {
        let texture = |cooked: &CookedTexture| -> Result<GraphTexture, regia_render::CompressedTextureError> {
            // Flow uses raw RG even when its encoder usage requests a two-channel format.
            let compressed = regia_render::CompressedTexture::from_ktx2(&cooked.ktx2)?;
            Ok(GraphTexture {
                image: LabTexture {
                    width: compressed.width,
                    height: compressed.height,
                    rgba: Vec::new(),
                },
                compressed: Some(std::sync::Arc::new(compressed)),
                ..GraphTexture::default()
            })
        };
        Ok(CardMaps {
            strand: self.strand.as_ref().map(texture).transpose()?,
            flow: self.flow.as_ref().map(texture).transpose()?,
            channels: self.channels,
            ..CardMaps::EMPTY
        })
    }
}
