// SPDX-License-Identifier: MPL-2.0
//! 30-bit Morton codes, 10 bits per axis (Morton, IBM 1966).
//!
//! Quantization matches the compute shader: span is at least `SPAN_EPS`, the unit coordinate
//! is clamped, then `floor(t * 1023)` clamped to `0..=1023`.

/// Smallest span used when the domain is flat, so every point still gets a code.
pub(crate) const SPAN_EPS: f32 = 1.0e-6;

/// Largest quantized coordinate (10 bits).
pub(crate) const AXIS_MAX: u32 = 1023;

/// Quantize `p` into `0..=1023` across `[lo, hi]`.
///
/// Operation order: `span = max(hi - lo, SPAN_EPS)`, `t = clamp((p - lo) / span, 0, 1)`,
/// `q = floor(t * 1023)`, then clamp to `1023`. A non-finite input quantizes to 0.
#[must_use]
pub fn quantize_axis(p: f32, lo: f32, hi: f32) -> u32 {
    let span = (hi - lo).max(SPAN_EPS);
    let t = ((p - lo) / span).clamp(0.0, 1.0);
    let scaled = (t * AXIS_MAX as f32).floor();
    if !scaled.is_finite() || scaled <= 0.0 {
        return 0;
    }
    let q = scaled as u32;
    q.min(AXIS_MAX)
}

/// Spread 10 low bits of `v` so bit `i` lands at position `3i`.
pub(crate) fn expand10(v: u32) -> u32 {
    let mut out = 0u32;
    let mut bit = 0u32;
    while bit < 10 {
        let piece = (v >> bit) & 1;
        out |= piece << (bit * 3);
        bit += 1;
    }
    out
}

/// 30-bit Morton code of `p` inside the domain `[lo, hi]`.
///
/// Bit `i` of x, y, and z lands at `3i`, `3i + 1`, and `3i + 2`.
#[must_use]
pub fn morton_code(p: [f32; 3], lo: [f32; 3], hi: [f32; 3]) -> u32 {
    let x = expand10(quantize_axis(p[0], lo[0], hi[0]));
    let y = expand10(quantize_axis(p[1], lo[1], hi[1]));
    let z = expand10(quantize_axis(p[2], lo[2], hi[2]));
    x | (y << 1) | (z << 2)
}

#[cfg(test)]
mod tests {
    use super::{expand10, morton_code, quantize_axis};

    #[test]
    fn quantize_endpoints_and_midpoint() {
        assert_eq!(quantize_axis(0.0, 0.0, 1.0), 0);
        assert_eq!(quantize_axis(1.0, 0.0, 1.0), 1023);
        assert_eq!(quantize_axis(0.5, 0.0, 1.0), 511);
        assert_eq!(quantize_axis(-4.0, 0.0, 1.0), 0);
        assert_eq!(quantize_axis(4.0, 0.0, 1.0), 1023);
        assert_eq!(quantize_axis(3.0, 3.0, 3.0), 0);
    }

    #[test]
    fn expand_places_bits_on_threes() {
        assert_eq!(expand10(0), 0);
        assert_eq!(expand10(1), 1);
        assert_eq!(expand10(2), 1 << 3);
        assert_eq!(morton_code([1.0, 0.0, 0.0], [0.0; 3], [1.0; 3]) & 1, 1);
    }
}
