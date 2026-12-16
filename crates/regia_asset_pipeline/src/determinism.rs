// SPDX-License-Identifier: MPL-2.0
//! The cook's C++ code-generation canary (ADR-14773).
//!
//! The mesh simplifier (meshoptimizer) and the ASTC encoder (astcenc) are C++ built by `cc`, which
//! reads the per-target `CXXFLAGS_<triple>` variables of the `[env]` table in `.cargo/config.toml`.
//! The engine sets `-ffp-contract=off -UASTCENC_NO_INVARIANCE` there (ADR-7878) so the same source
//! cooks to the same bytes on every host. A game workspace that builds the cook without those
//! flags can cook other bytes on another host: the pinned cook hashes, the shared cook cache and
//! the pak diff all assume one answer.
//!
//! [`cxx_canary`] runs one fixed tiny input through both libraries and hashes the results. A cook
//! compares it with [`CXX_CANARY_PINNED`]: `regia cook --ship` and `regia package` refuse with
//! [`CXX_CODEGEN_DIFFERS`] when it differs, a plain cook warns.
//!
//! The canary is best effort:
//!
//! - x86_64 code built without `-mfma` has no fused multiply-add instruction to contract into, so a
//!   missing `-ffp-contract=off` changes nothing there and the canary matches. The flag is caught
//!   mainly on aarch64 hosts (Apple Silicon, aarch64 Linux), where the compiler contracts by default.
//! - A missing `-UASTCENC_NO_INVARIANCE` is caught where astcenc then picks another code path for
//!   this input, which depends on the ISA the library was built for.
//! - A difference the fixed input does not reach goes unseen.
//!
//! The primary guard is `regia doctor`'s `cxxflags_env` check, which reads the configuration itself.

use crate::astc_compress::{AstcCompressError, AstcContent, compress_astc_rgba8};
use meshopt::{SimplifyOptions, simplify_decoder};

/// The stable error id a ship cook refuses with when [`cxx_canary`] differs from
/// [`CXX_CANARY_PINNED`].
pub const CXX_CODEGEN_DIFFERS: &str = "cxx_codegen_differs";

/// The value [`cxx_canary`] answers when the cook's C++ is built with the engine's `CXXFLAGS`.
pub const CXX_CANARY_PINNED: u64 = 0x3113_3517_1f5a_5d93;

/// Vertices per side of the canary's height-field grid.
const GRID: u32 = 9;

/// Side of the canary's RGBA8 image in texels (two by two ASTC 4x4 blocks).
const IMAGE: u32 = 8;

/// The canary's grid: `GRID`² vertices whose heights come from integer arithmetic, so the input is
/// the same bits on every host.
fn grid_positions() -> Vec<[f32; 3]> {
    let mut positions = Vec::with_capacity((GRID * GRID) as usize);
    for y in 0..GRID {
        for x in 0..GRID {
            let bump = ((x * 7 + y * 13 + x * y) % 11) as f32 / 16.0;
            positions.push([x as f32 * 0.25, y as f32 * 0.25, bump]);
        }
    }
    positions
}

/// Two triangles per grid cell.
fn grid_indices() -> Vec<u32> {
    let mut indices = Vec::with_capacity(((GRID - 1) * (GRID - 1) * 6) as usize);
    for y in 0..GRID - 1 {
        for x in 0..GRID - 1 {
            let a = y * GRID + x;
            let b = a + 1;
            let c = a + GRID;
            let d = c + 1;
            indices.extend_from_slice(&[a, c, b, b, c, d]);
        }
    }
    indices
}

/// The canary's image: a gradient with integer-hashed texel noise.
fn canary_image() -> Vec<u8> {
    let mut rgba = Vec::with_capacity((IMAGE * IMAGE * 4) as usize);
    for y in 0..IMAGE {
        for x in 0..IMAGE {
            let noise = (x.wrapping_mul(2_654_435_761) ^ y.wrapping_mul(40_503)) >> 27;
            rgba.push((x * 31 + noise) as u8);
            rgba.push((y * 29 + noise * 3) as u8);
            rgba.push(((x + y) * 15) as u8);
            rgba.push((255 - x * y * 3) as u8);
        }
    }
    rgba
}

/// Hashes what the cook's C++ makes of one fixed input: the simplified index list and its error
/// from meshoptimizer, and the ASTC 4x4 blocks of an 8x8 image from astcenc. The first eight bytes
/// of the BLAKE3 digest, little-endian.
///
/// # Errors
///
/// The ASTC encoder's error (only when astcenc itself fails to start).
pub fn cxx_canary() -> Result<u64, AstcCompressError> {
    let positions = grid_positions();
    let indices = grid_indices();
    let mut error = 0.0f32;
    let simplified = simplify_decoder(
        &indices,
        &positions,
        indices.len() / 4,
        0.05,
        SimplifyOptions::None,
        Some(&mut error),
    );
    let blocks = compress_astc_rgba8(IMAGE, IMAGE, &canary_image(), (4, 4), false, AstcContent::Rgba)?;
    let mut hasher = blake3::Hasher::new();
    for index in &simplified {
        hasher.update(&index.to_le_bytes());
    }
    hasher.update(&error.to_bits().to_le_bytes());
    hasher.update(&blocks);
    let digest = hasher.finalize();
    let mut first = [0u8; 8];
    first.copy_from_slice(&digest.as_bytes()[..8]);
    Ok(u64::from_le_bytes(first))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The engine workspace builds the cook's C++ with the engine `CXXFLAGS`, so the canary answers
    /// the pinned value on every host this test runs on (x86_64 Linux and aarch64 macOS among them).
    #[test]
    fn the_canary_answers_the_pinned_value_in_the_engine_workspace() {
        let value = cxx_canary().expect("canary");
        assert_eq!(
            value,
            CXX_CANARY_PINNED,
            "cxx_canary() = {value:#018x} on {}",
            std::env::consts::ARCH
        );
    }

    /// The input reaches both libraries: the simplifier removes triangles and the encoder writes
    /// four blocks.
    #[test]
    fn the_canary_input_exercises_both_libraries() {
        let indices = grid_indices();
        let simplified = simplify_decoder(
            &indices,
            &grid_positions(),
            indices.len() / 4,
            0.05,
            SimplifyOptions::None,
            None,
        );
        assert!(!simplified.is_empty() && simplified.len() < indices.len());
        let blocks = compress_astc_rgba8(IMAGE, IMAGE, &canary_image(), (4, 4), false, AstcContent::Rgba)
            .expect("astc");
        assert_eq!(blocks.len(), 4 * 16);
    }

    #[test]
    fn the_canary_is_the_same_on_every_call() {
        assert_eq!(cxx_canary().expect("canary"), cxx_canary().expect("canary"));
    }
}
