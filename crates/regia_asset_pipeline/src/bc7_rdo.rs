// SPDX-License-Identifier: MPL-2.0
//! Rate-distortion optimization (RDO) for packed BC7 blocks.
//!
//! BC7 blocks are written to disk as a stream of 16-byte blocks, then further compressed by the
//! cook's lz4 (paks) or zstd (release chunks) pass. A plain BC7 encoder fits each block to its own
//! texels and pays no attention to how well the block stream compresses afterwards, so the
//! compressed size is often far above what the content needs. This module is a block-level RDO
//! post-pass: it rewrites bytes of already-encoded blocks to *match bytes it has already written*
//! (a look-back window), accepting a rewrite only when the decoded error it adds is small enough
//! relative to the compressibility it buys.
//!
//! # Method
//!
//! Blocks are walked once, in row-major order, keeping a window of the most recently written
//! blocks. For each byte of each block, the pass tries the value of the same byte in each of the
//! blocks inside the window (most recent first) as a replacement. It re-decodes the block with the
//! crate's reference BC7 decoder ([`regia_asset::bcn_decode`]) and accepts the rewrite when the
//! added error, measured as mean squared error per texel-channel against the source texels, is at
//! most [`Bc7RdoOptions::lambda`]. A byte that now matches a recent byte is one fewer literal for
//! an LZ-family compressor (lz4, zstd) to emit, so matching more bytes shrinks the compressed
//! stream; `lambda` is the rate-distortion trade-off between that saving and the quality it costs.
//!
//! The pass is deterministic: a pure function of its input with fixed iteration order and no
//! shared state, so it can run on any number of threads (each level is independent) and always
//! produces the same bytes. A `lambda <= 0.0`, a window smaller than one block, or fewer than two
//! blocks disables it (there is nothing to match against).
//!
//! The technique is the standard rate-distortion idea applied to block-compressed textures, as
//! described publicly for the `bc7enc_rdo` post-processor (Rich Geldreich's "Entropy Reduction
//! Transform", MIT) and in the rate-distortion optimization literature; see the module's
//! `docs/provenance.md` row. This is an independent re-derivation on top of Regia's own decoder:
//! it copies no encoder or RDO source.

use std::cell::Cell;

use regia_asset::bcn_decode::{BcnKind, decode_block};

/// Bytes of one BC7 block.
const BLOCK_BYTES: usize = 16;
/// Texels in one 4×4 block.
const TEXELS: usize = 16;

/// The `lambda` the opt-in cook setting applies (see `TextureImporterSettings::bc7_rdo`); a
/// conservative starting point that keeps the loss under roughly a decibel on smooth content.
/// Tune per project once real-content measurements land.
pub const BC7_RDO_DEFAULT_LAMBDA: f32 = 1.0;

/// Parameters for the BC7 rate-distortion post-pass.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Bc7RdoOptions {
    /// Allowed growth in mean squared error per texel-channel for one rewritten byte, in the
    /// range `0..=65025` (one texel-channel can move at most `255` levels). A value `<= 0.0`
    /// disables the pass; larger values trade more quality for more compression.
    pub lambda: f32,
    /// Look-back window in bytes, rounded up to whole blocks. A block may copy a byte from any
    /// block whose start is within this many bytes behind it. The default (32) keeps the two
    /// immediately preceding blocks, which captures most of a larger window's saving at a fraction
    /// of the work.
    pub window_bytes: usize,
}

impl Default for Bc7RdoOptions {
    fn default() -> Self {
        Self {
            lambda: 1.0,
            window_bytes: 32,
        }
    }
}

impl Bc7RdoOptions {
    /// Whether the pass will change anything under these options.
    #[must_use]
    pub fn is_enabled(&self) -> bool {
        self.lambda > 0.0 && self.lambda.is_finite() && self.window_bytes >= BLOCK_BYTES
    }
}

/// The source texels of one block, with the same edge replication the block encoders use: texels
/// past the right or bottom edge repeat the last row or column.
fn source_block(rgba: &[u8], width: u32, height: u32, bx: u32, by: u32) -> [[u8; 4]; TEXELS] {
    std::array::from_fn(|i| {
        let (x, y) = (bx * 4 + (i % 4) as u32, by * 4 + (i / 4) as u32);
        let px = x.min(width - 1);
        let py = y.min(height - 1);
        let o = ((py * width + px) * 4) as usize;
        [rgba[o], rgba[o + 1], rgba[o + 2], rgba[o + 3]]
    })
}

/// Unweighted squared error over all four channels between a source block and a decoded block.
fn sse(a: &[[u8; 4]; TEXELS], b: &[[u8; 4]; TEXELS]) -> f64 {
    a.iter()
        .zip(b)
        .flat_map(|(x, y)| x.iter().zip(y))
        .map(|(&xc, &yc)| {
            let d = f64::from(xc) - f64::from(yc);
            d * d
        })
        .sum()
}

/// Runs the RDO pass over one mip level's packed BC7 blocks (row-major, `bw * bh` blocks of 16
/// bytes) against the level's source RGBA8 texels, rewriting `blocks` in place.
///
/// `blocks.len()` must be at least `ceil(width/4) * ceil(height/4) * 16`; a longer buffer's tail
/// is left alone. The source texels past the image edge are replicated, matching the encoders.
/// A degenerate request (a non-positive `lambda`, a window under one block, or a zero dimension)
/// leaves `blocks` unchanged and never panics.
pub fn rdo_bc7_level(blocks: &mut [u8], rgba: &[u8], width: u32, height: u32, opts: &Bc7RdoOptions) {
    if !opts.is_enabled() || width == 0 || height == 0 {
        return;
    }
    let bw = width.div_ceil(4);
    let bh = height.div_ceil(4);
    let window_blocks = (opts.window_bytes / BLOCK_BYTES).max(1);
    // Blocks written so far, most recent last; capped at `window_blocks`.
    let mut prev: Vec<[u8; BLOCK_BYTES]> = Vec::with_capacity(window_blocks);
    let lambda = f64::from(opts.lambda);
    for by in 0..bh {
        for bx in 0..bw {
            let at = (by * bw + bx) as usize * BLOCK_BYTES;
            if at + BLOCK_BYTES > blocks.len() {
                return;
            }
            let src = source_block(rgba, width, height, bx, by);
            let mut best = [0u8; BLOCK_BYTES];
            best.copy_from_slice(&blocks[at..at + BLOCK_BYTES]);
            let mut best_sse = sse(&src, &decode_block(BcnKind::Bc7, &best));
            // Rewrite byte by byte; each acceptance is kept and feeds the next byte's baseline.
            for p in 0..BLOCK_BYTES {
                for pb in prev.iter().rev() {
                    let candidate = pb[p];
                    if best[p] == candidate {
                        continue;
                    }
                    let mut trial = best;
                    trial[p] = candidate;
                    let trial_sse = sse(&src, &decode_block(BcnKind::Bc7, &trial));
                    let added = (trial_sse - best_sse) / (TEXELS * 4) as f64;
                    if added <= lambda {
                        best = trial;
                        best_sse = trial_sse;
                        break;
                    }
                }
            }
            blocks[at..at + BLOCK_BYTES].copy_from_slice(&best);
            prev.push(best);
            if prev.len() > window_blocks {
                prev.remove(0);
            }
        }
    }
}

thread_local! {
    /// The RDO `lambda` the cook applies on this thread (`<= 0.0`: the pass is off). Set by
    /// [`with_bc7_rdo`] around a cook; the default leaves cooked textures byte-for-byte unchanged.
    #[cfg_attr(
        target_os = "android",
        expect(
            clippy::missing_const_for_thread_local,
            reason = "ADR-12692: Clippy #13422 misreads Android's const TLS expansion"
        )
    )]
    static ACTIVE_LAMBDA: Cell<f32> = const { Cell::new(0.0) };
}

/// Runs `f` with the BC7 RDO post-pass enabled at `lambda` for every BC7 level the cook writes on
/// this thread, then restores the previous value (also when `f` panics). `lambda <= 0.0` disables
/// the pass. See [`active_bc7_rdo_lambda`].
pub fn with_bc7_rdo<R>(lambda: f32, f: impl FnOnce() -> R) -> R {
    struct Restore(f32);
    impl Drop for Restore {
        fn drop(&mut self) {
            ACTIVE_LAMBDA.with(|c| c.set(self.0));
        }
    }
    let _restore = Restore(ACTIVE_LAMBDA.with(|c| c.replace(lambda)));
    f()
}

/// The RDO `lambda` active on this thread ([`with_bc7_rdo`]; `0.0` outside one, which disables the
/// pass).
#[must_use]
pub fn active_bc7_rdo_lambda() -> f32 {
    ACTIVE_LAMBDA.with(Cell::get)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bc7_encode::{EncodeOptions, encode_image};
    use crate::texture_compress::TextureCookQuality;
    use regia_asset::TextureCookUsage;

    /// Peak signal-to-noise ratio over all channels; an exact match reports 99 dB.
    fn psnr(original: &[u8], decoded: &[u8]) -> f64 {
        assert_eq!(original.len(), decoded.len());
        let sse: f64 = original
            .iter()
            .zip(decoded)
            .map(|(a, b)| {
                let d = f64::from(*a) - f64::from(*b);
                d * d
            })
            .sum();
        if sse == 0.0 {
            return 99.0;
        }
        let mse = sse / original.len() as f64;
        10.0 * (255.0 * 255.0 / mse).log10()
    }

    /// Deterministic xorshift32; no library RNG, no clock.
    fn xorshift(state: &mut u32) -> u32 {
        let mut s = *state;
        s ^= s << 13;
        s ^= s >> 17;
        s ^= s << 5;
        *state = s;
        s
    }

    /// Band-limited (spatially correlated) noise: random knot colours every 16 texels,
    /// bilinearly interpolated, so neighbouring blocks are similar and compressible.
    fn value_noise_image(width: u32, height: u32, seed: u32) -> Vec<u8> {
        let knots_x = (width / 16 + 2) as usize;
        let knots_y = (height / 16 + 2) as usize;
        let mut state = seed.max(1);
        let knots: Vec<[f32; 3]> = (0..knots_x * knots_y)
            .map(|_| {
                [
                    (xorshift(&mut state) >> 24) as f32,
                    (xorshift(&mut state) >> 24) as f32,
                    (xorshift(&mut state) >> 24) as f32,
                ]
            })
            .collect();
        let knot = |kx: usize, ky: usize| knots[ky.min(knots_y - 1) * knots_x + kx.min(knots_x - 1)];
        let mut out = Vec::with_capacity((width * height * 4) as usize);
        for y in 0..height {
            for x in 0..width {
                let (kx, ky) = ((x / 16) as usize, (y / 16) as usize);
                let (fx, fy) = ((x % 16) as f32 / 16.0, (y % 16) as f32 / 16.0);
                for ch in 0..3 {
                    let top = knot(kx, ky)[ch] * (1.0 - fx) + knot(kx + 1, ky)[ch] * fx;
                    let bottom = knot(kx, ky + 1)[ch] * (1.0 - fx) + knot(kx + 1, ky + 1)[ch] * fx;
                    out.push((top * (1.0 - fy) + bottom * fy).round().clamp(0.0, 255.0) as u8);
                }
                out.push(255);
            }
        }
        out
    }

    /// Encodes a source image to BC7 and returns the encoded blocks and a copy decoded back to
    /// RGBA8 via the reference decoder.
    fn encode_and_decode(rgba: &[u8], width: u32, height: u32) -> (Vec<u8>, Vec<u8>) {
        let blocks = encode_image(rgba, width, height, &EncodeOptions::normal());
        let decoded = regia_asset::bcn_decode::decode_bcn(BcnKind::Bc7, width, height, &blocks)
            .expect("reference decode");
        (blocks, decoded)
    }

    /// lz4 block-compressed size of `data` (the same `lz4_flex` the pak writer uses).
    fn lz4_size(data: &[u8]) -> usize {
        lz4_flex::block::compress(data).len()
    }

    #[test]
    fn a_nonpositive_lambda_or_short_window_is_a_noop() {
        let rgba = value_noise_image(32, 32, 1);
        let (blocks, _) = encode_and_decode(&rgba, 32, 32);
        let plain = blocks.clone();
        let disabled = [
            Bc7RdoOptions {
                lambda: 0.0,
                window_bytes: 32,
            },
            Bc7RdoOptions {
                lambda: -1.0,
                window_bytes: 32,
            },
            Bc7RdoOptions {
                lambda: 1.0,
                window_bytes: 8,
            },
            Bc7RdoOptions {
                lambda: f32::NAN,
                window_bytes: 32,
            },
        ];
        for opts in &disabled {
            let mut b = blocks.clone();
            rdo_bc7_level(&mut b, &rgba, 32, 32, opts);
            assert_eq!(b, plain, "{opts:?} must not change the blocks");
        }
        assert!(Bc7RdoOptions::default().is_enabled());
    }

    #[test]
    fn rdo_is_deterministic_across_repeats() {
        let rgba = value_noise_image(32, 32, 7);
        let (blocks, _) = encode_and_decode(&rgba, 32, 32);
        let mut a = blocks.clone();
        let mut b = blocks.clone();
        rdo_bc7_level(&mut a, &rgba, 32, 32, &Bc7RdoOptions::default());
        rdo_bc7_level(&mut b, &rgba, 32, 32, &Bc7RdoOptions::default());
        assert_eq!(a, b);
    }

    #[test]
    fn rdo_is_thread_independent() {
        // The pass keeps no global state, so threads running it on identical copies agree.
        let rgba = value_noise_image(32, 32, 42);
        let (blocks, _) = encode_and_decode(&rgba, 32, 32);
        let opts = Bc7RdoOptions::default();
        let mut reference = blocks.clone();
        rdo_bc7_level(&mut reference, &rgba, 32, 32, &opts);
        let outputs: Vec<Vec<u8>> = (0..4)
            .map(|_| {
                let blocks = blocks.clone();
                let rgba = rgba.clone();
                std::thread::spawn(move || {
                    let mut b = blocks;
                    rdo_bc7_level(&mut b, &rgba, 32, 32, &opts);
                    b
                })
            })
            .map(|h| h.join().expect("join"))
            .collect();
        for out in outputs {
            assert_eq!(out, reference);
        }
    }

    #[test]
    fn rdo_shrinks_the_lz4_stream() {
        // Band-limited noise is the compressible-but-not-trivial case: neighbouring blocks are
        // similar, so an aggressive lambda rewrites bytes to match them and shrinks the stream.
        let rgba = value_noise_image(64, 64, 99);
        let (blocks, _) = encode_and_decode(&rgba, 64, 64);
        let mut blocks_rdo = blocks.clone();
        rdo_bc7_level(
            &mut blocks_rdo,
            &rgba,
            64,
            64,
            &Bc7RdoOptions {
                lambda: 16.0,
                window_bytes: 32,
            },
        );
        assert!(
            lz4_size(&blocks_rdo) < lz4_size(&blocks),
            "lz4 size must shrink under an aggressive lambda"
        );
    }

    #[test]
    fn rdo_quality_loss_is_bounded_by_lambda() {
        // The conservative default lambda barely rewrites anything, so the decoded loss stays
        // small. This pins the mechanism's quality side without constraining the exact savings.
        let rgba = value_noise_image(64, 64, 99);
        let (blocks, decoded_before) = encode_and_decode(&rgba, 64, 64);
        let mut blocks_rdo = blocks.clone();
        rdo_bc7_level(&mut blocks_rdo, &rgba, 64, 64, &Bc7RdoOptions::default());
        let decoded_after =
            regia_asset::bcn_decode::decode_bcn(BcnKind::Bc7, 64, 64, &blocks_rdo).expect("reference decode");
        assert!(
            psnr(&rgba, &decoded_before) - psnr(&rgba, &decoded_after) < 2.0,
            "the default lambda must not degrade quality by more than 2 dB"
        );
    }

    #[test]
    fn a_larger_lambda_trades_more_quality_for_more_size() {
        let rgba = value_noise_image(64, 64, 123);
        let (blocks, _) = encode_and_decode(&rgba, 64, 64);
        let mut modest = blocks.clone();
        let mut aggressive = blocks.clone();
        rdo_bc7_level(
            &mut modest,
            &rgba,
            64,
            64,
            &Bc7RdoOptions {
                lambda: 0.5,
                window_bytes: 32,
            },
        );
        rdo_bc7_level(
            &mut aggressive,
            &rgba,
            64,
            64,
            &Bc7RdoOptions {
                lambda: 16.0,
                window_bytes: 32,
            },
        );
        let (m, a) = (lz4_size(&modest), lz4_size(&aggressive));
        assert!(a <= m, "a larger lambda never saves less: {m} -> {a}");
    }

    #[test]
    fn a_degenerate_image_is_untouched() {
        let mut blocks = vec![0u8; 16];
        let rgba = [0u8; 64];
        rdo_bc7_level(&mut blocks, &rgba, 0, 4, &Bc7RdoOptions::default());
        rdo_bc7_level(&mut blocks, &rgba, 4, 0, &Bc7RdoOptions::default());
        assert_eq!(blocks, vec![0u8; 16]);
        // A buffer shorter than one block is left alone, never indexed past its end.
        let mut short = vec![0u8; 8];
        rdo_bc7_level(&mut short, &rgba, 4, 4, &Bc7RdoOptions::default());
        assert_eq!(short, vec![0u8; 8]);
    }

    #[test]
    fn the_cook_opt_in_changes_only_bc7_bytes() {
        // The default cook (no scope) and an explicit off scope are byte-identical; an aggressive
        // scope changes the BC7 colour bytes. This proves the thread-local reaches the BC7 chain.
        let rgba = value_noise_image(64, 64, 5);
        let plain = crate::texture_compress::cook_texture_rgba8(
            64,
            64,
            &rgba,
            TextureCookUsage::ColorSrgb,
            "linux",
            TextureCookQuality::High,
        )
        .expect("cook");
        let off = with_bc7_rdo(0.0, || {
            crate::texture_compress::cook_texture_rgba8(
                64,
                64,
                &rgba,
                TextureCookUsage::ColorSrgb,
                "linux",
                TextureCookQuality::High,
            )
        })
        .expect("cook");
        assert_eq!(plain.ktx2, off.ktx2, "off and default must agree");
        let on = with_bc7_rdo(16.0, || {
            crate::texture_compress::cook_texture_rgba8(
                64,
                64,
                &rgba,
                TextureCookUsage::ColorSrgb,
                "linux",
                TextureCookQuality::High,
            )
        })
        .expect("cook");
        assert_ne!(
            plain.ktx2, on.ktx2,
            "an aggressive lambda must rewrite some BC7 bytes"
        );
    }

    #[test]
    fn normal_maps_are_byte_identical_with_the_pass_on() {
        // Normal maps cook to BC5, never BC7, so the BC7-only pass leaves them byte-for-byte
        // unchanged however aggressive the lambda.
        let rgba = value_noise_image(32, 32, 5);
        let cook = |rdo: f32| {
            with_bc7_rdo(rdo, || {
                crate::texture_compress::cook_texture_rgba8(
                    32,
                    32,
                    &rgba,
                    TextureCookUsage::NormalMap,
                    "linux",
                    TextureCookQuality::High,
                )
            })
            .expect("cook")
        };
        assert_eq!(cook(0.0).ktx2, cook(16.0).ktx2);
    }

    /// A smooth diagonal gradient — the "game art" class: each block lies near a line, so BC7 fits
    /// it well and neighbouring blocks are strongly correlated.
    fn gradient_image(width: u32, height: u32) -> Vec<u8> {
        let span = (width + height - 2).max(1) as f32;
        let mut out = Vec::with_capacity((width * height * 4) as usize);
        for y in 0..height {
            for x in 0..width {
                let s = (x + y) as f32 / span;
                out.extend_from_slice(&[
                    (20.0 + 200.0 * s).round() as u8,
                    (230.0 - 180.0 * s).round() as u8,
                    (40.0 + 160.0 * s).round() as u8,
                    255,
                ]);
            }
        }
        out
    }

    /// Compresses `data` with the `zstd` program (the release-chunk compressor), returning the
    /// compressed size; `None` when the binary is not installed (the caller then skips zstd).
    fn zstd_size(data: &[u8]) -> Option<usize> {
        use std::io::Write;
        let mut child = std::process::Command::new("zstd")
            .args(["-19", "-q", "-c", "-"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .ok()?;
        child.stdin.take()?.write_all(data).ok()?;
        let out = child.wait_with_output().ok()?;
        out.status.success().then_some(out.stdout.len())
    }

    /// Size-savings report over a couple of content classes, printed to stdout. Ignored
    /// (needs the `zstd` program); run with
    /// `cargo test -p regia_asset_pipeline --lib rdo_size_savings_report -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn rdo_size_savings_report() {
        let opts = Bc7RdoOptions::default();
        for (name, rgba) in [
            ("gradient (game art)", gradient_image(128, 128)),
            ("value noise (noisy photo)", value_noise_image(128, 128, 0x5eed)),
        ] {
            let (blocks, _) = encode_and_decode(&rgba, 128, 128);
            let mut blocks_rdo = blocks.clone();
            rdo_bc7_level(&mut blocks_rdo, &rgba, 128, 128, &opts);
            let (lz4_before, lz4_after) = (lz4_size(&blocks), lz4_size(&blocks_rdo));
            let (zs_before, zs_after) = (zstd_size(&blocks), zstd_size(&blocks_rdo));
            let p_before = psnr(&rgba, &decode_bcn_all(&blocks, 128, 128));
            let p_after = psnr(&rgba, &decode_bcn_all(&blocks_rdo, 128, 128));
            let lz4 = format!("{lz4_before} -> {lz4_after}");
            let zstd = match (zs_before, zs_after) {
                (Some(b), Some(a)) => format!("{b} -> {a}"),
                _ => "n/a".to_string(),
            };
            println!("{name}: lz4 {lz4}, zstd {zstd}, PSNR {p_before:.2} -> {p_after:.2} dB");
        }
    }

    /// Decodes a whole BC7 level back to RGBA8 (helper for the report test).
    fn decode_bcn_all(blocks: &[u8], width: u32, height: u32) -> Vec<u8> {
        regia_asset::bcn_decode::decode_bcn(BcnKind::Bc7, width, height, blocks).expect("decode")
    }
}
