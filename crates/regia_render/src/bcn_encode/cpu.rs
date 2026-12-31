// SPDX-License-Identifier: MPL-2.0
//! CPU reference encoders for BC1, BC3, BC4, BC5 and BC6H.
//!
//! BC1–BC5 quantize each 4×4 to the endpoint pair the Khronos decoder expands, then pick
//! the index of least squared error. BC1 always emits the opaque 4-colour mode
//! (`color0 > color1` as `u16`). BC6H calls `regia_asset::hdr_blocks::encode_bc6h_block`,
//! which already writes the one-region modes that `decode_bc6h_block` reads. Output is
//! tightly packed blocks (no 256-byte row pad); `row_stride_bytes` is the pad the GPU copy uses.

#[cfg(test)]
use regia_asset::bcn_decode::BcnKind;
#[cfg(test)]
use regia_asset::hdr_blocks::decode_bc6h_block;
use regia_asset::hdr_blocks::encode_bc6h_block;

/// A block format this module encodes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BcnFormat {
    /// BC1 (DXT1), 8 bytes, opaque 4-colour. Alpha is ignored.
    Bc1,
    /// BC3 (DXT5), 16 bytes: BC4 alpha and a BC1 colour block.
    Bc3,
    /// BC4 unsigned, 8 bytes, the red channel.
    Bc4,
    /// BC5 unsigned, 16 bytes, red and green.
    Bc5,
    /// BC6H unsigned float, 16 bytes, RGB. Alpha is ignored.
    Bc6h,
}

impl BcnFormat {
    /// Bytes of one 4×4 block.
    #[must_use]
    pub const fn block_bytes(self) -> u32 {
        match self {
            Self::Bc1 | Self::Bc4 => 8,
            Self::Bc3 | Self::Bc5 | Self::Bc6h => 16,
        }
    }

    /// Shader uniform code (`1`, `3`, `4`, `5`, `6`).
    #[must_use]
    pub const fn code(self) -> u32 {
        match self {
            Self::Bc1 => 1,
            Self::Bc3 => 3,
            Self::Bc4 => 4,
            Self::Bc5 => 5,
            Self::Bc6h => 6,
        }
    }

    /// The matching sampled wgpu format, when the device enables BC.
    #[must_use]
    pub const fn texture_format(self) -> wgpu::TextureFormat {
        match self {
            Self::Bc1 => wgpu::TextureFormat::Bc1RgbaUnorm,
            Self::Bc3 => wgpu::TextureFormat::Bc3RgbaUnorm,
            Self::Bc4 => wgpu::TextureFormat::Bc4RUnorm,
            Self::Bc5 => wgpu::TextureFormat::Bc5RgUnorm,
            Self::Bc6h => wgpu::TextureFormat::Bc6hRgbUfloat,
        }
    }

    #[cfg(test)]
    fn kind(self) -> Option<BcnKind> {
        match self {
            Self::Bc1 => Some(BcnKind::Bc1),
            Self::Bc3 => Some(BcnKind::Bc3),
            Self::Bc4 => Some(BcnKind::Bc4),
            Self::Bc5 => Some(BcnKind::Bc5),
            Self::Bc6h => None,
        }
    }
}

/// Why an encode refused its input.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EncodeError {
    /// `width` or `height` is 0.
    Empty,
    /// The texel slice is shorter than `width * height`.
    Truncated {
        /// Texels required.
        need: usize,
        /// Texels given.
        got: usize,
    },
}

impl std::fmt::Display for EncodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Empty => write!(f, "bcn encode needs a non-zero extent"),
            Self::Truncated { need, got } => {
                write!(f, "bcn encode needs {need} texels, got {got}")
            }
        }
    }
}

impl std::error::Error for EncodeError {}

/// Bytes between block-rows of a `width`-texel image, padded to
/// [`wgpu::COPY_BYTES_PER_ROW_ALIGNMENT`] so `copy_buffer_to_texture` accepts it.
#[must_use]
pub fn row_stride_bytes(format: BcnFormat, width: u32) -> u32 {
    let blocks_x = width.max(1).div_ceil(4);
    let tight = blocks_x * format.block_bytes();
    tight.div_ceil(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT) * wgpu::COPY_BYTES_PER_ROW_ALIGNMENT
}

/// Encodes tightly packed RGBA8 (`width * height * 4` bytes) to blocks.
///
/// # Errors
///
/// [`EncodeError::Empty`] or [`EncodeError::Truncated`].
pub fn encode_rgba8(format: BcnFormat, width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>, EncodeError> {
    if width == 0 || height == 0 {
        return Err(EncodeError::Empty);
    }
    let need = (width as usize)
        .checked_mul(height as usize)
        .and_then(|n| n.checked_mul(4))
        .ok_or(EncodeError::Empty)?;
    if rgba.len() < need {
        return Err(EncodeError::Truncated {
            need: need / 4,
            got: rgba.len() / 4,
        });
    }
    let (texels_u8, _) = rgba.as_chunks::<4>();
    let texels: Vec<[f32; 4]> = texels_u8
        .iter()
        .take((width as usize) * (height as usize))
        .map(|&px| px.map(|c| f32::from(c) / 255.0))
        .collect();
    encode_rgba_f32(format, width, height, &texels)
}

/// Encodes tightly packed linear RGBA (`width * height` texels). Unorm formats round each
/// channel to 0..=255. BC6H clamps RGB to `0..=65504` and ignores alpha.
///
/// # Errors
///
/// [`EncodeError::Empty`] or [`EncodeError::Truncated`].
pub fn encode_rgba_f32(
    format: BcnFormat,
    width: u32,
    height: u32,
    rgba: &[[f32; 4]],
) -> Result<Vec<u8>, EncodeError> {
    if width == 0 || height == 0 {
        return Err(EncodeError::Empty);
    }
    let (w, h) = (width as usize, height as usize);
    let need = w.checked_mul(h).ok_or(EncodeError::Empty)?;
    if rgba.len() < need {
        return Err(EncodeError::Truncated {
            need,
            got: rgba.len(),
        });
    }
    let bw = width.div_ceil(4) as usize;
    let bh = height.div_ceil(4) as usize;
    let bb = format.block_bytes() as usize;
    let mut out = vec![0u8; bw * bh * bb];
    for by in 0..bh {
        for bx in 0..bw {
            let mut block_px = [[0.0f32; 4]; 16];
            for py in 0..4 {
                for px in 0..4 {
                    let x = (bx * 4 + px).min(w - 1);
                    let y = (by * 4 + py).min(h - 1);
                    block_px[py * 4 + px] = rgba[y * w + x];
                }
            }
            let encoded = encode_one(format, &block_px);
            let at = (by * bw + bx) * bb;
            out[at..at + bb].copy_from_slice(&encoded[..bb]);
        }
    }
    Ok(out)
}

fn encode_one(format: BcnFormat, px: &[[f32; 4]; 16]) -> [u8; 16] {
    match format {
        BcnFormat::Bc1 => {
            let mut b = [0u8; 16];
            b[..8].copy_from_slice(&encode_bc1(&px.map(quant_u8)));
            b
        }
        BcnFormat::Bc3 => {
            let bytes = px.map(quant_u8);
            let alpha = encode_bc4(&bytes.map(|p| p[3]));
            let color = encode_bc1(&bytes);
            let mut b = [0u8; 16];
            b[..8].copy_from_slice(&alpha);
            b[8..16].copy_from_slice(&color);
            b
        }
        BcnFormat::Bc4 => {
            let mut b = [0u8; 16];
            let bytes = px.map(quant_u8);
            b[..8].copy_from_slice(&encode_bc4(&bytes.map(|p| p[0])));
            b
        }
        BcnFormat::Bc5 => {
            let bytes = px.map(quant_u8);
            let r = encode_bc4(&bytes.map(|p| p[0]));
            let g = encode_bc4(&bytes.map(|p| p[1]));
            let mut b = [0u8; 16];
            b[..8].copy_from_slice(&r);
            b[8..16].copy_from_slice(&g);
            b
        }
        BcnFormat::Bc6h => {
            let rgb = px.map(|p| [clamp_hdr(p[0]), clamp_hdr(p[1]), clamp_hdr(p[2])]);
            encode_bc6h_block(&rgb, &[true; 16])
        }
    }
}

fn clamp_hdr(v: f32) -> f32 {
    if v.is_finite() { v.clamp(0.0, 65504.0) } else { 0.0 }
}

fn quant_u8(p: [f32; 4]) -> [u8; 4] {
    p.map(|c| {
        if c.is_finite() {
            (c.clamp(0.0, 1.0) * 255.0).round() as u8
        } else {
            0
        }
    })
}

/// RGB565 bit replication the decoder uses (`(q << (8-bits)) | (q >> (bits-(8-bits)))`).
fn expand5(q: u32) -> u32 {
    (q << 3) | (q >> 2)
}

fn expand6(q: u32) -> u32 {
    (q << 2) | (q >> 4)
}

fn nearest_bits(c: u8, bits: u32, expand: fn(u32) -> u32) -> u32 {
    let max = (1u32 << bits) - 1;
    let mut best = 0u32;
    let mut best_d = u32::MAX;
    for q in 0..=max {
        let d = expand(q).abs_diff(u32::from(c));
        if d < best_d {
            best_d = d;
            best = q;
        }
    }
    best
}

fn pack565(rgb: [u8; 3]) -> u16 {
    let r = nearest_bits(rgb[0], 5, expand5);
    let g = nearest_bits(rgb[1], 6, expand6);
    let b = nearest_bits(rgb[2], 5, expand5);
    ((r << 11) | (g << 5) | b) as u16
}

/// Four-colour BC1 palette. Weights match `bcn_decode`'s 4-colour mode: `(2*e0+e1)/3` and
/// `(e0+2*e1)/3` in integer arithmetic on the expanded 8-bit channels.
fn palette4(c0: u16, c1: u16) -> [[u8; 3]; 4] {
    let (e0, e1) = (rgb565(c0), rgb565(c1));
    let mix = |w0: u32, w1: u32, d: u32| -> [u8; 3] {
        std::array::from_fn(|i| ((w0 * e0[i] + w1 * e1[i]) / d) as u8)
    };
    [mix(1, 0, 1), mix(0, 1, 1), mix(2, 1, 3), mix(1, 2, 3)]
}

fn rgb565(c: u16) -> [u32; 3] {
    let (r, g, b) = (u32::from(c >> 11), u32::from((c >> 5) & 63), u32::from(c & 31));
    [expand5(r), expand6(g), expand5(b)]
}

fn order_opaque(mut c0: u16, mut c1: u16) -> (u16, u16) {
    if c0 < c1 {
        std::mem::swap(&mut c0, &mut c1);
    }
    if c0 == c1 {
        if c0 < u16::MAX {
            c0 += 1;
        } else {
            c1 -= 1;
        }
    }
    (c0, c1)
}

fn sse_bc1(px: &[[u8; 4]; 16], c0: u16, c1: u16) -> (u64, u32) {
    let pal = palette4(c0, c1);
    let mut bits = 0u32;
    let mut err = 0u64;
    for (i, p) in px.iter().enumerate() {
        let mut best = 0u32;
        let mut best_e = u32::MAX;
        for (k, col) in pal.iter().enumerate() {
            let e: u32 = (0..3)
                .map(|c| {
                    let d = i32::from(p[c]) - i32::from(col[c]);
                    (d * d) as u32
                })
                .sum();
            if e < best_e {
                best_e = e;
                best = k as u32;
            }
        }
        bits |= best << (2 * i);
        err += u64::from(best_e);
    }
    (err, bits)
}

/// Which colour channels fall while the block's widest channel rises.
///
/// The bounding box of a block has four diagonals. The sign of each channel's covariance with the
/// widest channel says which one the texels follow; the widest channel itself is never opposed.
fn opposed_channels(px: &[[u8; 4]; 16], lo: [u8; 3], hi: [u8; 3]) -> [bool; 3] {
    let range: [u8; 3] = std::array::from_fn(|c| hi[c] - lo[c]);
    let widest = if range[0] >= range[1] && range[0] >= range[2] {
        0
    } else if range[1] >= range[2] {
        1
    } else {
        2
    };
    let sum = |c: usize| px.iter().map(|p| i32::from(p[c])).sum::<i32>();
    std::array::from_fn(|c| {
        let product: i32 = px.iter().map(|p| i32::from(p[c]) * i32::from(p[widest])).sum();
        16 * product - sum(c) * sum(widest) < 0
    })
}

fn encode_bc1(px: &[[u8; 4]; 16]) -> [u8; 8] {
    let mut lo = [255u8; 3];
    let mut hi = [0u8; 3];
    for p in px {
        lo = std::array::from_fn(|c| lo[c].min(p[c]));
        hi = std::array::from_fn(|c| hi[c].max(p[c]));
    }
    // A sixteenth of the range is at most half of it, so the inset ends never cross.
    let step: [u8; 3] = std::array::from_fn(|c| (hi[c] - lo[c]) / 16);
    let inset: ([u8; 3], [u8; 3]) = (
        std::array::from_fn(|c| lo[c] + step[c]),
        std::array::from_fn(|c| hi[c] - step[c]),
    );
    let opposed = opposed_channels(px, lo, hi);
    let turn = |(a, b): ([u8; 3], [u8; 3])| -> ([u8; 3], [u8; 3]) {
        (
            std::array::from_fn(|c| if opposed[c] { b[c] } else { a[c] }),
            std::array::from_fn(|c| if opposed[c] { a[c] } else { b[c] }),
        )
    };
    // Without an opposed channel the last two repeat the first two.
    let ends = [(lo, hi), inset, turn((lo, hi)), turn(inset)];
    let attempts = if opposed.contains(&true) { 4 } else { 2 };
    let mut best_err = u64::MAX;
    let mut best_c0 = 1u16;
    let mut best_c1 = 0u16;
    let mut best_bits = 0u32;
    for &(a, b) in &ends[..attempts] {
        let (c0, c1) = order_opaque(pack565(a), pack565(b));
        let (err, bits) = sse_bc1(px, c0, c1);
        if err < best_err {
            best_err = err;
            best_c0 = c0;
            best_c1 = c1;
            best_bits = bits;
        }
    }
    let (c0, c1, bits) = (best_c0, best_c1, best_bits);
    let mut out = [0u8; 8];
    out[..2].copy_from_slice(&c0.to_le_bytes());
    out[2..4].copy_from_slice(&c1.to_le_bytes());
    out[4..8].copy_from_slice(&bits.to_le_bytes());
    out
}

fn bc4_palette(a0: u32, a1: u32) -> [u32; 8] {
    let mut pal = [0u32; 8];
    pal[0] = a0;
    pal[1] = a1;
    if a0 > a1 {
        for k in 2..8 {
            let k = k as u32;
            pal[k as usize] = ((8 - k) * a0 + (k - 1) * a1) / 7;
        }
    } else {
        for k in 2..6 {
            let k = k as u32;
            pal[k as usize] = ((6 - k) * a0 + (k - 1) * a1) / 5;
        }
        pal[6] = 0;
        pal[7] = 255;
    }
    pal
}

fn encode_bc4(ch: &[u8; 16]) -> [u8; 8] {
    let mut lo = 255u8;
    let mut hi = 0u8;
    for &v in ch {
        lo = lo.min(v);
        hi = hi.max(v);
    }
    // 8-value mode needs `a0 > a1`. A constant block stores the value twice and index 0,
    // which the 6-value palette still reproduces (`palette[0] == value`).
    let (a0, a1) = if hi > lo {
        (u32::from(hi), u32::from(lo))
    } else {
        (u32::from(lo), u32::from(lo))
    };
    let pal = bc4_palette(a0, a1);
    let mut bits = 0u64;
    for (i, &v) in ch.iter().enumerate() {
        let mut best = 0u32;
        let mut best_e = u32::MAX;
        for (k, &p) in pal.iter().enumerate() {
            let e = p.abs_diff(u32::from(v));
            if e < best_e {
                best_e = e;
                best = k as u32;
            }
        }
        bits |= u64::from(best & 7) << (3 * i);
    }
    let mut out = [0u8; 8];
    out[0] = a0 as u8;
    out[1] = a1 as u8;
    out[2..8].copy_from_slice(&bits.to_le_bytes()[..6]);
    out
}

/// PSNR in dB of one RGBA8 channel (peak 255). Equal images return 100.
#[must_use]
pub fn channel_psnr(reference: &[u8], decoded: &[u8], channel: usize) -> f32 {
    let n = reference.len().min(decoded.len()) / 4;
    if n == 0 || channel >= 4 {
        return 0.0;
    }
    let mut mse = 0.0f64;
    for i in 0..n {
        let d = f64::from(reference[i * 4 + channel]) - f64::from(decoded[i * 4 + channel]);
        mse += d * d;
    }
    mse /= n as f64;
    if mse <= f64::EPSILON {
        100.0
    } else {
        (10.0 * (255.0 * 255.0 / mse).log10()) as f32
    }
}

/// PSNR in dB of the RGB channels (peak 255). Equal images return 100.
#[must_use]
pub fn psnr_rgb8(reference: &[u8], decoded: &[u8]) -> f32 {
    let n = reference.len().min(decoded.len()) / 4;
    if n == 0 {
        return 100.0;
    }
    let mut mse = 0.0f64;
    for i in 0..n {
        for c in 0..3 {
            let d = f64::from(reference[i * 4 + c]) - f64::from(decoded[i * 4 + c]);
            mse += d * d;
        }
    }
    mse /= (n * 3) as f64;
    if mse <= f64::EPSILON {
        100.0
    } else {
        (10.0 * (255.0 * 255.0 / mse).log10()) as f32
    }
}

/// Largest per-texel relative RGB error, relative to that texel's brightest channel.
/// `decoded` comes from [`regia_asset::hdr_blocks::decode_bc6h_block`] over the encoded blocks.
#[must_use]
pub fn relative_error_rgb(reference: &[[f32; 3]], decoded: &[[f32; 3]]) -> f32 {
    let mut worst = 0.0f32;
    for (want, got) in reference.iter().zip(decoded) {
        let scale = want.iter().fold(1e-6f32, |m, v| m.max(v.abs()));
        for (a, b) in want.iter().zip(got) {
            worst = worst.max((a - b).abs() / scale);
        }
    }
    worst
}

/// Decodes tightly packed blocks with the asset-crate decoders. BC6H alpha is 1.
///
/// # Errors
///
/// The same truncation the asset decoder reports, as [`EncodeError::Truncated`].
#[cfg(test)]
pub(super) fn decode_to_rgba8(
    format: BcnFormat,
    width: u32,
    height: u32,
    blocks: &[u8],
) -> Result<Vec<u8>, EncodeError> {
    if format == BcnFormat::Bc6h {
        return Err(EncodeError::Empty);
    }
    let kind = format.kind().ok_or(EncodeError::Empty)?;
    regia_asset::bcn_decode::decode_bcn(kind, width, height, blocks).map_err(|_| EncodeError::Truncated {
        need: 0,
        got: blocks.len(),
    })
}

/// Decodes tightly packed BC6H to linear RGB.
#[cfg(test)]
pub(super) fn decode_bc6h_image(width: u32, height: u32, blocks: &[u8]) -> Vec<[f32; 3]> {
    let bw = width.max(1).div_ceil(4) as usize;
    let bh = height.max(1).div_ceil(4) as usize;
    let (w, h) = (width.max(1) as usize, height.max(1) as usize);
    let mut out = vec![[0.0f32; 3]; w * h];
    for by in 0..bh {
        for bx in 0..bw {
            let at = (by * bw + bx) * 16;
            if at + 16 > blocks.len() {
                break;
            }
            let mut block = [0u8; 16];
            block.copy_from_slice(&blocks[at..at + 16]);
            let Some(texels) = decode_bc6h_block(&block) else {
                continue;
            };
            for (i, texel) in texels.iter().enumerate() {
                let (x, y) = (bx * 4 + i % 4, by * 4 + i / 4);
                if x < w && y < h {
                    out[y * w + x] = *texel;
                }
            }
        }
    }
    out
}

/// Root mean square error of the listed RGBA8 channels, in 8-bit steps.
#[cfg(test)]
pub(super) fn rmse_channels(reference: &[u8], decoded: &[u8], channels: &[usize]) -> f64 {
    let (reference, decoded) = (reference.as_chunks::<4>().0, decoded.as_chunks::<4>().0);
    let sum: f64 = reference
        .iter()
        .zip(decoded)
        .flat_map(|(a, b)| channels.iter().map(|&c| f64::from(a[c]) - f64::from(b[c])))
        .map(|d| d * d)
        .sum();
    (sum / (reference.len().min(decoded.len()) * channels.len()).max(1) as f64).sqrt()
}

/// Root mean square of the per-channel error over the texel's brightest channel.
#[cfg(test)]
pub(super) fn relative_rmse_rgb(reference: &[[f32; 3]], decoded: &[[f32; 3]]) -> f32 {
    let mut sum = 0.0f64;
    for (want, got) in reference.iter().zip(decoded) {
        let scale = want.iter().fold(1e-6f32, |m, v| m.max(v.abs()));
        for (a, b) in want.iter().zip(got) {
            sum += f64::from((a - b) / scale).powi(2);
        }
    }
    (sum / (reference.len().min(decoded.len()) * 3).max(1) as f64).sqrt() as f32
}

/// Blocks whose channels run against each other: two flat colours, or a four-step ramp that BC1's
/// four palette entries can hold. The colours shift a little from block to block.
#[cfg(test)]
pub(super) fn opposed_image(w: u32, h: u32) -> Vec<u8> {
    const ENDS: [[[u32; 3]; 2]; 4] = [
        [[200, 40, 40], [40, 200, 40]],
        [[120, 80, 40], [80, 120, 40]],
        [[30, 60, 210], [190, 60, 20]],
        // A biased normal that tilts from one side to the other.
        [[40, 210, 200], [220, 30, 200]],
    ];
    let mut px = Vec::with_capacity((w * h * 4) as usize);
    for y in 0..h {
        for x in 0..w {
            let row = (y / 4 % 4) as usize;
            let step = if row == 3 { x % 4 } else { x % 4 / 2 * 3 };
            let shift = x / 4 % 16;
            let [from, to] = ENDS[row];
            for (a, b) in from.into_iter().zip(to) {
                px.push(((a * (3 - step) + b * step) / 3 + shift) as u8);
            }
            px.push((255 - x * 200 / (w - 1)) as u8);
        }
    }
    px
}

/// An HDR image whose red rises while its green falls, each block within a factor of two.
#[cfg(test)]
pub(super) fn opposed_hdr(w: u32, h: u32) -> Vec<[f32; 3]> {
    (0..w * h)
        .map(|i| {
            let t = (i % w % 4) as f32 / 3.0;
            [1.0 + t, 2.0 - t, 1.0]
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gradient(w: u32, h: u32) -> Vec<u8> {
        let mut px = Vec::with_capacity((w * h * 4) as usize);
        for y in 0..h {
            for x in 0..w {
                let r = (x * 255 / (w - 1)) as u8;
                let g = (y * 255 / (h - 1)) as u8;
                let b = ((x + y) * 255 / (w + h - 2)) as u8;
                let a = (255 - x * 200 / (w - 1)) as u8;
                px.extend_from_slice(&[r, g, b, a]);
            }
        }
        px
    }

    fn roundtrip(format: BcnFormat, src: &[u8], w: u32, h: u32) -> Vec<u8> {
        let blocks = encode_rgba8(format, w, h, src).expect("encode");
        decode_to_rgba8(format, w, h, &blocks).expect("decode")
    }

    #[test]
    fn solid_white_and_black_are_exact_in_bc1() {
        for (byte, name) in [(255u8, "white"), (0u8, "black")] {
            // BC1 ignores alpha and decodes opaque.
            let src = [byte, byte, byte, 255].repeat(16);
            let got = roundtrip(BcnFormat::Bc1, &src, 4, 4);
            assert_eq!(got, src, "{name}");
        }
    }

    #[test]
    fn bc1_gradient_clears_35_db() {
        let (w, h) = (64, 64);
        let src = gradient(w, h);
        let got = roundtrip(BcnFormat::Bc1, &src, w, h);
        let db = psnr_rgb8(&src, &got);
        assert!(db >= 35.0, "BC1 gradient PSNR {db} dB");
    }

    #[test]
    fn bc3_gradient_clears_35_db_on_rgb_and_alpha() {
        let (w, h) = (64, 64);
        let src = gradient(w, h);
        let got = roundtrip(BcnFormat::Bc3, &src, w, h);
        let db = psnr_rgb8(&src, &got);
        assert!(db >= 35.0, "BC3 colour PSNR {db} dB");
        let mut mse = 0.0f64;
        let n = (w * h) as usize;
        for i in 0..n {
            let d = f64::from(src[i * 4 + 3]) - f64::from(got[i * 4 + 3]);
            mse += d * d;
        }
        mse /= n as f64;
        let db_a = if mse <= f64::EPSILON {
            100.0
        } else {
            10.0 * (255.0 * 255.0 / mse).log10()
        };
        assert!(db_a >= 35.0, "BC3 alpha PSNR {db_a} dB");
    }

    #[test]
    fn bc4_and_bc5_gradients_clear_40_db() {
        let (w, h) = (64, 64);
        let src = gradient(w, h);
        // The decoder expands BC4 to `(r, 0, 0, 255)` and BC5 to `(r, g, 0, 255)`, so the
        // floor is on the channels the format stores.
        let got4 = roundtrip(BcnFormat::Bc4, &src, w, h);
        let db4 = channel_psnr(&src, &got4, 0);
        assert!(db4 >= 40.0, "BC4 red PSNR {db4} dB");
        let got5 = roundtrip(BcnFormat::Bc5, &src, w, h);
        let db_r = channel_psnr(&src, &got5, 0);
        let db_g = channel_psnr(&src, &got5, 1);
        assert!(db_r >= 40.0 && db_g >= 40.0, "BC5 PSNR R {db_r} G {db_g} dB");
    }

    #[test]
    fn bc6h_smooth_ramp_stays_within_the_relative_bound() {
        // Each 4×4 stays inside a factor of two, which is the content the 0.05 bound
        // in `regia_asset::hdr_blocks` is written for (ADR-16665).
        let (w, h) = (32u32, 32u32);
        let mut rgba = Vec::with_capacity((w * h) as usize);
        let mut rgb = Vec::with_capacity((w * h) as usize);
        for y in 0..h {
            for x in 0..w {
                let t = (x + y) as f32 / (w + h - 2) as f32;
                let value = (0.5f32.ln() + t * (4.0f32.ln() - 0.5f32.ln())).exp();
                let texel = [value, value * 0.8, value * 0.6];
                rgb.push(texel);
                rgba.push([texel[0], texel[1], texel[2], 1.0]);
            }
        }
        let blocks = encode_rgba_f32(BcnFormat::Bc6h, w, h, &rgba).expect("encode");
        let decoded = decode_bc6h_image(w, h, &blocks);
        let err = relative_error_rgb(&rgb, &decoded);
        assert!(
            err <= regia_asset::hdr_blocks::BC6H_MAX_REL_ERROR,
            "BC6H max relative error {err}"
        );
    }

    #[test]
    fn opposed_channels_keep_their_colours() {
        let (w, h) = (64, 64);
        let src = opposed_image(w, h);
        for format in [BcnFormat::Bc1, BcnFormat::Bc3] {
            let got = roundtrip(format, &src, w, h);
            let db = psnr_rgb8(&src, &got);
            assert!(db >= 35.0, "{format:?} opposed PSNR {db} dB");
        }
    }

    #[test]
    fn a_red_and_green_block_does_not_turn_grey() {
        let src: Vec<u8> = (0..16)
            .flat_map(|i| {
                if i % 4 < 2 {
                    [200, 40, 40, 255]
                } else {
                    [40, 200, 40, 255]
                }
            })
            .collect();
        let got = roundtrip(BcnFormat::Bc1, &src, 4, 4);
        for (want, got) in src.iter().zip(&got) {
            // Half a 5-bit step.
            assert!(want.abs_diff(*got) <= 4, "{want} came back as {got}");
        }
    }

    #[test]
    fn bc6h_opposed_channels_stay_within_the_relative_bound() {
        let (w, h) = (16u32, 16u32);
        let rgb = opposed_hdr(w, h);
        let rgba: Vec<[f32; 4]> = rgb.iter().map(|c| [c[0], c[1], c[2], 1.0]).collect();
        let blocks = encode_rgba_f32(BcnFormat::Bc6h, w, h, &rgba).expect("encode");
        let err = relative_error_rgb(&rgb, &decode_bc6h_image(w, h, &blocks));
        assert!(
            err <= regia_asset::hdr_blocks::BC6H_MAX_REL_ERROR,
            "BC6H max relative error {err}"
        );
    }

    #[test]
    fn row_stride_is_256_aligned_and_holds_the_blocks() {
        assert_eq!(row_stride_bytes(BcnFormat::Bc3, 128), 512);
        assert_eq!(row_stride_bytes(BcnFormat::Bc3, 32), 256);
        assert!(row_stride_bytes(BcnFormat::Bc1, 4).is_multiple_of(256));
    }

    #[test]
    fn empty_and_short_inputs_are_errors() {
        assert_eq!(encode_rgba8(BcnFormat::Bc1, 0, 4, &[]), Err(EncodeError::Empty));
        assert!(matches!(
            encode_rgba8(BcnFormat::Bc1, 4, 4, &[0, 1, 2]),
            Err(EncodeError::Truncated { .. })
        ));
    }

    #[test]
    fn vt_block_compress_does_not_change_the_preset_or_is_off() {
        use crate::profile::RenderProfilePreset;
        use crate::{RenderSettings, TerrainBudget};
        let mut settings = RenderSettings::from_profile(RenderProfilePreset::DesktopHigh);
        let before = settings.preset();
        settings.profile.terrain_budget.vt_block_compress = true;
        assert_eq!(settings.preset(), before);
        assert!(
            TerrainBudget {
                vt_block_compress: true,
                ..TerrainBudget::OFF
            }
            .is_off()
        );
    }
}
