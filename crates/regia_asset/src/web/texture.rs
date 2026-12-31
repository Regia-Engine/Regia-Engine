// SPDX-License-Identifier: MPL-2.0
//! Web texture variant selection (`docs/specs/141-web-games.md` § 5, ADR-11329).
//!
//! KTX2 is the container, not a GPU format. A web cook ships one or more variants of a texture
//! (Basis Universal ETC1S/UASTC payloads, pre-cooked BC/ETC2/ASTC, RGBA8). [`plan_web_texture`]
//! picks the variant and GPU target from the formats the device **advertises** (wgpu features,
//! never a user-agent string), keeps the variant's sRGB/linear encoding, normal-map channel
//! convention and mip chain, charges RGBA expansion and staging against the budget, drops top
//! mips when that fits, and refuses before anything is allocated when nothing fits.
//!
//! Basis Universal: this build has no licensed Rust transcoder ([`BASIS_TRANSCODER_AVAILABLE`]
//! is false; ADR-11329 records the search). ETC1S/UASTC variants are recognized and skipped with
//! `web_basis_unavailable`, so a package must also carry a pre-cooked or RGBA8 variant.

use super::WebAssetError;
use super::loader::VerifiedAsset;
use crate::astc_decode::decode_astc;
use crate::bcn_decode::{BcnKind, decode_bcn};
use crate::etc2_decode::{Etc2Format, decode_etc2};

/// Whether this build can transcode Basis Universal payloads. False until a permissive Rust
/// transcoder passes review (rule 2; ADR-1593 covers media codecs, not texture codecs).
pub const BASIS_TRANSCODER_AVAILABLE: bool = false;

/// ASTC 2D footprints in VkFormat order (`ASTC_4x4` = 157/158 … `ASTC_12x12` = 183/184).
const ASTC_FOOTPRINTS: [(u8, u8); 14] = [
    (4, 4),
    (5, 4),
    (5, 5),
    (6, 5),
    (6, 6),
    (8, 5),
    (8, 6),
    (8, 8),
    (10, 5),
    (10, 6),
    (10, 8),
    (10, 10),
    (12, 10),
    (12, 12),
];

/// How a texture variant's texels are encoded.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum WebTextureEncoding {
    /// Basis Universal ETC1S (BasisLZ supercompression); needs a transcoder.
    Etc1s,
    /// Basis Universal UASTC; needs a transcoder.
    Uastc,
    /// BC1/3/4/5/7.
    Bc(BcnKind),
    /// ETC2 / EAC.
    Etc2(Etc2Format),
    /// ASTC LDR 2D with this block footprint.
    Astc {
        /// Block width.
        block_w: u8,
        /// Block height.
        block_h: u8,
    },
    /// Uncompressed RGBA8.
    Rgba8,
    /// Uncompressed RG8 (two-channel normal maps).
    Rg8,
}

impl WebTextureEncoding {
    /// `(block width, block height, bytes per block)`; uncompressed formats are 1×1 blocks.
    #[must_use]
    pub const fn block(self) -> (u32, u32, u64) {
        match self {
            Self::Etc1s | Self::Uastc => (4, 4, 16),
            Self::Bc(k) => (4, 4, k.block_bytes() as u64),
            Self::Etc2(f) => (4, 4, f.block_bytes() as u64),
            Self::Astc { block_w, block_h } => (block_w as u32, block_h as u32, 16),
            Self::Rgba8 => (1, 1, 4),
            Self::Rg8 => (1, 1, 2),
        }
    }

    /// True for two-channel encodings (BC5, EAC RG11, RG8): a normal map stored as X/Y with Z
    /// reconstructed in the shader.
    #[must_use]
    pub const fn two_channel(self) -> bool {
        matches!(
            self,
            Self::Bc(BcnKind::Bc5) | Self::Etc2(Etc2Format::Rg11) | Self::Rg8
        )
    }

    fn cpu_decodable(self) -> bool {
        matches!(self, Self::Bc(_) | Self::Etc2(_) | Self::Astc { .. })
    }
}

/// What a texture is sampled as.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WebTextureUsage {
    /// Color (albedo, emissive): keeps the variant's sRGB flag.
    Color,
    /// Tangent-space normal map: must be linear; channel convention unchanged.
    Normal,
    /// Masks, roughness/metal, data: must be linear.
    Data,
}

/// One shipped texture variant.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WebTextureInfo {
    /// Encoding.
    pub encoding: WebTextureEncoding,
    /// Width of level 0.
    pub width: u32,
    /// Height of level 0.
    pub height: u32,
    /// Stored mip levels (at least 1).
    pub levels: u32,
    /// Texels are sRGB-encoded.
    pub srgb: bool,
    /// Array layers (at least 1).
    pub layers: u32,
    /// Faces (6 for cube maps, else 1).
    pub faces: u32,
}

impl WebTextureInfo {
    /// Stored bytes of level `level` in this encoding; `u64::MAX` when the size overflows `u64`
    /// (so no budget ever accepts it).
    #[must_use]
    pub fn level_bytes(&self, level: u32) -> u64 {
        level_bytes(self.encoding, self, level)
    }
}

fn level_dims(info: &WebTextureInfo, level: u32) -> (u32, u32) {
    (
        info.width.checked_shr(level).unwrap_or(0).max(1),
        info.height.checked_shr(level).unwrap_or(0).max(1),
    )
}

/// Bytes of level `level` in `encoding`, or `None` when the product overflows `u64`.
fn checked_level_bytes(encoding: WebTextureEncoding, info: &WebTextureInfo, level: u32) -> Option<u64> {
    let (w, h) = level_dims(info, level);
    let (bw, bh, bb) = encoding.block();
    u64::from(w.div_ceil(bw))
        .checked_mul(u64::from(h.div_ceil(bh)))?
        .checked_mul(bb)?
        .checked_mul(u64::from(info.layers.max(1)))?
        .checked_mul(u64::from(info.faces.max(1)))
}

/// `checked_level_bytes` saturated: an overflowing size is `u64::MAX`, which no budget
/// accepts (a wrapped product could be 0 and look free).
fn level_bytes(encoding: WebTextureEncoding, info: &WebTextureInfo, level: u32) -> u64 {
    checked_level_bytes(encoding, info, level).unwrap_or(u64::MAX)
}

/// What the device can sample, from wgpu features (`TEXTURE_COMPRESSION_BC`, `_ETC2`,
/// `_ASTC`) and the material's format support. Never derived from a user-agent string.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WebGpuTextureCaps {
    /// BC1–7 sampling.
    pub bc: bool,
    /// ETC2/EAC sampling.
    pub etc2: bool,
    /// ASTC LDR sampling.
    pub astc: bool,
    /// RG8 sampling for two-channel normal maps.
    pub rg8: bool,
}

impl WebGpuTextureCaps {
    fn samples(self, e: WebTextureEncoding) -> bool {
        match e {
            WebTextureEncoding::Bc(_) => self.bc,
            WebTextureEncoding::Etc2(_) => self.etc2,
            WebTextureEncoding::Astc { .. } => self.astc,
            WebTextureEncoding::Rgba8 => true,
            WebTextureEncoding::Rg8 => self.rg8,
            WebTextureEncoding::Etc1s | WebTextureEncoding::Uastc => false,
        }
    }
}

/// The GPU texture a plan creates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WebTextureTarget {
    /// Upload the variant's encoding as is.
    Native(WebTextureEncoding),
    /// RGBA8 (`Rgba8UnormSrgb` when `srgb`).
    Rgba8 {
        /// sRGB view.
        srgb: bool,
    },
    /// RG8 (linear) for a two-channel normal map.
    Rg8,
}

/// How the variant's bytes become the target.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WebTextureDecode {
    /// Stored blocks are uploaded directly.
    Upload,
    /// CPU block decode to RGBA8 ([`decode_level_to_rgba8`]), one level at a time.
    CpuDecode,
    /// Basis Universal transcode (needs [`BASIS_TRANSCODER_AVAILABLE`]).
    BasisTranscode,
}

/// The chosen variant and target.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WebTexturePlan {
    /// Index of the chosen variant.
    pub variant: usize,
    /// GPU texture.
    pub target: WebTextureTarget,
    /// Decode path.
    pub decode: WebTextureDecode,
    /// The view is sRGB (always the variant's own encoding; false for normal/data maps).
    pub srgb: bool,
    /// First stored level kept (top mips dropped for the budget).
    pub first_level: u32,
    /// Levels kept: `first_level..first_level + levels`, the rest of the chain intact.
    pub levels: u32,
    /// Width of the first kept level.
    pub width: u32,
    /// Height of the first kept level.
    pub height: u32,
    /// GPU bytes of the kept levels in the target format.
    pub gpu_bytes: u64,
    /// Peak staging bytes (the largest kept level's stored bytes plus, for a CPU decode, its
    /// decoded RGBA).
    pub staging_bytes: u64,
}

/// Reads a KTX2 variant's encoding, size, mips, layers and sRGB flag. Basis Universal payloads
/// are recognized by their `VK_FORMAT_UNDEFINED` + DFD color model (ETC1S, UASTC).
///
/// # Errors
///
/// [`WebAssetError::TextureUnsupported`] for a malformed KTX2 or an encoding with no web path
/// (BC2, BC6H, signed or float formats, 3D ASTC, PVRTC).
pub fn inspect_ktx2(bytes: &[u8]) -> Result<WebTextureInfo, WebAssetError> {
    if let Some(reason) = crate::cooked::hostile_ktx2_dfd(bytes) {
        return Err(WebAssetError::TextureUnsupported(format!("ktx2: {reason}")));
    }
    let reader =
        ktx2::Reader::new(bytes).map_err(|e| WebAssetError::TextureUnsupported(format!("ktx2: {e}")))?;
    let h = reader.header();
    let dfd = reader.basic_dfd();
    let (encoding, srgb) = match h.format {
        None => {
            let model = dfd.and_then(|d| d.color_model);
            let srgb = dfd.and_then(|d| d.transfer_function) == Some(ktx2::TransferFunction::SRGB);
            match model {
                Some(ktx2::ColorModel::ETC1S) => (WebTextureEncoding::Etc1s, srgb),
                Some(ktx2::ColorModel::UASTC) => (WebTextureEncoding::Uastc, srgb),
                other => {
                    return Err(WebAssetError::TextureUnsupported(format!(
                        "ktx2 with undefined format and color model {other:?}"
                    )));
                }
            }
        }
        Some(f) => {
            if let Some(scheme) = h.supercompression_scheme {
                return Err(WebAssetError::TextureUnsupported(format!(
                    "ktx2 supercompression {scheme:?} on VkFormat {} has no web path",
                    f.value()
                )));
            }
            map_vk_format(f.value()).ok_or_else(|| {
                WebAssetError::TextureUnsupported(format!("VkFormat {} has no web path", f.value()))
            })?
        }
    };
    if h.pixel_depth > 1 {
        return Err(WebAssetError::TextureUnsupported(
            "3D textures have no web path".to_owned(),
        ));
    }
    if h.face_count != 1 && h.face_count != 6 {
        return Err(WebAssetError::TextureUnsupported(format!(
            "ktx2 face_count {} is not 1 or 6",
            h.face_count
        )));
    }
    if h.level_count > 32 {
        return Err(WebAssetError::TextureUnsupported(format!(
            "ktx2 level_count {} exceeds 32",
            h.level_count
        )));
    }
    let info = WebTextureInfo {
        encoding,
        width: h.pixel_width.max(1),
        height: h.pixel_height.max(1),
        levels: h.level_count.max(1),
        srgb,
        layers: h.layer_count.max(1),
        faces: h.face_count.max(1),
    };
    // The whole chain in its stored encoding and as decoded RGBA8 must have a size: a header whose
    // byte count overflows `u64` describes no real texture.
    let mut total = Some(0u64);
    for level in 0..info.levels {
        for enc in [info.encoding, WebTextureEncoding::Rgba8] {
            total = total.and_then(|t| t.checked_add(checked_level_bytes(enc, &info, level)?));
        }
    }
    if total.is_none() {
        return Err(WebAssetError::TextureUnsupported(format!(
            "ktx2 {}x{} with {} layers and {} faces has no representable byte size",
            info.width, info.height, info.layers, info.faces
        )));
    }
    Ok(info)
}

/// Maps a VkFormat value to an encoding and its sRGB flag.
fn map_vk_format(v: u32) -> Option<(WebTextureEncoding, bool)> {
    use WebTextureEncoding as E;
    Some(match v {
        16 => (E::Rg8, false),
        37 => (E::Rgba8, false),
        43 => (E::Rgba8, true),
        131 | 133 => (E::Bc(BcnKind::Bc1), false),
        132 | 134 => (E::Bc(BcnKind::Bc1), true),
        135 => (E::Bc(BcnKind::Bc2), false),
        136 => (E::Bc(BcnKind::Bc2), true),
        137 => (E::Bc(BcnKind::Bc3), false),
        138 => (E::Bc(BcnKind::Bc3), true),
        139 => (E::Bc(BcnKind::Bc4), false),
        141 => (E::Bc(BcnKind::Bc5), false),
        145 => (E::Bc(BcnKind::Bc7), false),
        146 => (E::Bc(BcnKind::Bc7), true),
        147 => (E::Etc2(Etc2Format::Rgb8), false),
        148 => (E::Etc2(Etc2Format::Rgb8), true),
        149 => (E::Etc2(Etc2Format::Rgb8A1), false),
        150 => (E::Etc2(Etc2Format::Rgb8A1), true),
        151 => (E::Etc2(Etc2Format::Rgba8), false),
        152 => (E::Etc2(Etc2Format::Rgba8), true),
        153 => (E::Etc2(Etc2Format::R11), false),
        155 => (E::Etc2(Etc2Format::Rg11), false),
        157..=184 => {
            let i = (v - 157) as usize;
            let (block_w, block_h) = ASTC_FOOTPRINTS[i / 2];
            (E::Astc { block_w, block_h }, i % 2 == 1)
        }
        _ => return None,
    })
}

struct Candidate {
    variant: usize,
    target: WebTextureTarget,
    decode: WebTextureDecode,
}

/// Picks the variant and GPU target for `usage` on a device with `caps`, within `budget` GPU +
/// staging bytes. Order of preference: a variant the device samples natively (in the cook's
/// variant order), then a Basis transcode (when available), then a CPU decode to RGBA8 (or RG8
/// for a two-channel normal map when the device has RG8). Top mips are dropped while the rest of
/// the chain still fits; nothing is allocated before the plan is returned.
///
/// # Errors
///
/// [`WebAssetError::BasisUnavailable`] when only Basis variants exist;
/// [`WebAssetError::TextureOverBudget`] when usable variants exist but none fits even at its
/// smallest mip; [`WebAssetError::TextureUnsupported`] otherwise (including an sRGB variant for
/// a normal or data map, which would change its meaning).
pub fn plan_web_texture(
    variants: &[WebTextureInfo],
    usage: WebTextureUsage,
    caps: WebGpuTextureCaps,
    budget: u64,
) -> Result<WebTexturePlan, WebAssetError> {
    let mut native = Vec::new();
    let mut basis = Vec::new();
    let mut cpu = Vec::new();
    let mut reasons = Vec::new();
    for (i, v) in variants.iter().enumerate() {
        if usage != WebTextureUsage::Color && v.srgb {
            reasons.push(format!("variant {i}: sRGB encoding for a linear {usage:?} map"));
            continue;
        }
        let rgba = WebTextureTarget::Rgba8 { srgb: v.srgb };
        let e = v.encoding;
        if caps.samples(e) {
            native.push(Candidate {
                variant: i,
                target: WebTextureTarget::Native(e),
                decode: WebTextureDecode::Upload,
            });
        } else if matches!(e, WebTextureEncoding::Etc1s | WebTextureEncoding::Uastc) {
            if BASIS_TRANSCODER_AVAILABLE {
                basis.push(Candidate {
                    variant: i,
                    target: rgba,
                    decode: WebTextureDecode::BasisTranscode,
                });
            } else {
                reasons.push(format!("variant {i}: {e:?} needs a Basis transcoder"));
            }
        } else if e.cpu_decodable() {
            let target = if usage == WebTextureUsage::Normal && e.two_channel() && caps.rg8 {
                WebTextureTarget::Rg8
            } else {
                rgba
            };
            cpu.push(Candidate {
                variant: i,
                target,
                decode: WebTextureDecode::CpuDecode,
            });
        } else {
            reasons.push(format!("variant {i}: {e:?} is not sampled on this device"));
        }
    }
    let mut smallest_need = None::<u64>;
    for c in native.iter().chain(&basis).chain(&cpu) {
        let v = &variants[c.variant];
        let levels = v.levels.max(1);
        for first in 0..levels {
            let (gpu, staging) = cost(v, c, first);
            let need = gpu.saturating_add(staging);
            if need <= budget {
                let (width, height) = level_dims(v, first);
                return Ok(WebTexturePlan {
                    variant: c.variant,
                    target: c.target,
                    decode: c.decode,
                    srgb: v.srgb,
                    first_level: first,
                    levels: levels - first,
                    width,
                    height,
                    gpu_bytes: gpu,
                    staging_bytes: staging,
                });
            }
            if first == levels - 1 {
                smallest_need = Some(smallest_need.map_or(need, |s| s.min(need)));
            }
        }
    }
    if let Some(need) = smallest_need {
        return Err(WebAssetError::TextureOverBudget { need, budget });
    }
    let all_basis = !variants.is_empty()
        && variants
            .iter()
            .all(|v| matches!(v.encoding, WebTextureEncoding::Etc1s | WebTextureEncoding::Uastc));
    let msg = if reasons.is_empty() {
        "no variants".to_owned()
    } else {
        reasons.join("; ")
    };
    if all_basis {
        Err(WebAssetError::BasisUnavailable(msg))
    } else {
        Err(WebAssetError::TextureUnsupported(msg))
    }
}

/// GPU bytes of levels `first..` in the target and the peak staging bytes.
fn cost(v: &WebTextureInfo, c: &Candidate, first: u32) -> (u64, u64) {
    let target_encoding = match c.target {
        WebTextureTarget::Native(e) => e,
        WebTextureTarget::Rgba8 { .. } => WebTextureEncoding::Rgba8,
        WebTextureTarget::Rg8 => WebTextureEncoding::Rg8,
    };
    let mut gpu = 0u64;
    let mut staging = 0u64;
    for level in first..v.levels.max(1) {
        let target_bytes = level_bytes(target_encoding, v, level);
        gpu = gpu.saturating_add(target_bytes);
        let stored = level_bytes(v.encoding, v, level);
        let peak = match c.decode {
            WebTextureDecode::Upload => stored,
            WebTextureDecode::CpuDecode | WebTextureDecode::BasisTranscode => {
                // The decoder writes RGBA8; an RG8 target is packed from it.
                stored.saturating_add(level_bytes(WebTextureEncoding::Rgba8, v, level))
            }
        };
        staging = staging.max(peak);
    }
    (gpu, staging)
}

/// CPU-decodes one level of a BC/ETC2/ASTC variant to row-major RGBA8 (texels keep their sRGB or
/// linear encoding; a two-channel normal map keeps X/Y in R/G). One 2D image (layer/face) per
/// call.
///
/// # Errors
///
/// [`WebAssetError::TextureUnsupported`] for an encoding with no CPU decoder or truncated blocks.
pub fn decode_level_to_rgba8(
    encoding: WebTextureEncoding,
    srgb: bool,
    width: u32,
    height: u32,
    data: &[u8],
) -> Result<Vec<u8>, WebAssetError> {
    let err = |e: String| WebAssetError::TextureUnsupported(e);
    match encoding {
        WebTextureEncoding::Bc(k) => decode_bcn(k, width, height, data).map_err(|e| err(e.to_string())),
        WebTextureEncoding::Etc2(f) => decode_etc2(f, width, height, data).map_err(|e| err(e.to_string())),
        WebTextureEncoding::Astc { block_w, block_h } => decode_astc(
            width,
            height,
            (u32::from(block_w), u32::from(block_h)),
            srgb,
            data,
        )
        .map_err(|e| err(e.to_string())),
        other => Err(err(format!("{other:?} has no CPU decoder"))),
    }
}

/// Packs row-major RGBA8 bytes into tightly packed RG8 (`[r, g]` per texel) for two-channel
/// normal maps uploaded to a [`WebTextureTarget::Rg8`] GPU texture.
///
/// # Errors
///
/// [`WebAssetError::TextureUnsupported`] when `rgba.len()` is not a multiple of 4.
pub fn pack_rgba8_to_rg8(rgba: &[u8]) -> Result<Vec<u8>, WebAssetError> {
    if !rgba.len().is_multiple_of(4) {
        return Err(WebAssetError::TextureUnsupported(format!(
            "RGBA8 buffer length {} is not a multiple of 4",
            rgba.len()
        )));
    }
    let (pixels, _) = rgba.as_chunks::<4>();
    let mut out = Vec::with_capacity(pixels.len() * 2);
    for &[r, g, _, _] in pixels {
        out.push(r);
        out.push(g);
    }
    Ok(out)
}

/// Extracts and (when planned) CPU-decodes mip `level` from a [`VerifiedAsset`] KTX2 blob into
/// the exact bytes expected by `plan.target`.
///
/// Taking [`VerifiedAsset`] enforces verify-before-decode at the type level, and checking
/// `plan.first_level..plan.first_level + plan.levels` ensures top mips dropped for memory budget
/// are never decoded or allocated.
///
/// # Errors
///
/// [`WebAssetError::TextureOverBudget`] when `level` is outside `plan`'s kept mip range;
/// [`WebAssetError::BasisUnavailable`] for [`WebTextureDecode::BasisTranscode`];
/// [`WebAssetError::TextureUnsupported`] for a malformed KTX2, mismatched sRGB/encoding or
/// truncated level slice.
pub fn decode_verified_ktx2_level(
    asset: &VerifiedAsset,
    plan: &WebTexturePlan,
    level: u32,
) -> Result<Vec<u8>, WebAssetError> {
    let end_level = plan.first_level.saturating_add(plan.levels);
    if level < plan.first_level || level >= end_level {
        return Err(WebAssetError::TextureOverBudget { need: 1, budget: 0 });
    }
    let info = inspect_ktx2(asset.bytes())?;
    if info.srgb != plan.srgb {
        return Err(WebAssetError::TextureUnsupported(format!(
            "KTX2 sRGB flag {} does not match plan sRGB {}",
            info.srgb, plan.srgb
        )));
    }
    let reader = ktx2::Reader::new(asset.bytes())
        .map_err(|e| WebAssetError::TextureUnsupported(format!("ktx2: {e}")))?;
    let level_data = reader
        .levels()
        .nth(level as usize)
        .ok_or_else(|| WebAssetError::TextureUnsupported(format!("KTX2 has no mip level {level}")))?
        .data;
    let expected = info.level_bytes(level);
    if level_data.len() as u64 != expected {
        return Err(WebAssetError::TextureUnsupported(format!(
            "KTX2 mip level {level} has {} bytes, expected {expected}",
            level_data.len()
        )));
    }
    match (plan.decode, plan.target) {
        (WebTextureDecode::Upload, WebTextureTarget::Native(enc)) if enc == info.encoding => {
            Ok(level_data.to_vec())
        }
        (WebTextureDecode::CpuDecode, WebTextureTarget::Rgba8 { srgb }) if srgb == info.srgb => {
            decode_subresources_rgba8(&info, level, level_data)
        }
        (WebTextureDecode::CpuDecode, WebTextureTarget::Rg8) => {
            let rgba = decode_subresources_rgba8(&info, level, level_data)?;
            pack_rgba8_to_rg8(&rgba)
        }
        (WebTextureDecode::BasisTranscode, _) => Err(WebAssetError::BasisUnavailable(
            "Basis Universal transcoding is not available in this build".to_owned(),
        )),
        (decode, target) => Err(WebAssetError::TextureUnsupported(format!(
            "incompatible decode {decode:?} and target {target:?} for {:?}",
            info.encoding
        ))),
    }
}

fn decode_subresources_rgba8(
    info: &WebTextureInfo,
    level: u32,
    level_data: &[u8],
) -> Result<Vec<u8>, WebAssetError> {
    let (w, h) = level_dims(info, level);
    let slices = (info.layers.max(1) as usize).saturating_mul(info.faces.max(1) as usize);
    if slices <= 1 {
        return decode_level_to_rgba8(info.encoding, info.srgb, w, h, level_data);
    }
    let per_slice = level_data.len() / slices;
    if per_slice == 0 || per_slice.checked_mul(slices) != Some(level_data.len()) {
        return Err(WebAssetError::TextureUnsupported(format!(
            "KTX2 mip level {level} has {} bytes for {slices} layers/faces",
            level_data.len()
        )));
    }
    let mut out = Vec::with_capacity(
        (w as usize)
            .saturating_mul(h as usize)
            .saturating_mul(4)
            .saturating_mul(slices),
    );
    for slice in level_data.chunks(per_slice).take(slices) {
        let decoded = decode_level_to_rgba8(info.encoding, info.srgb, w, h, slice)?;
        out.extend_from_slice(&decoded);
    }
    Ok(out)
}
