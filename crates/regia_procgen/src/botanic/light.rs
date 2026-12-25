// SPDX-License-Identifier: ISC
// Portions ported from botanic-gen (https://github.com/Zicore/botanic-gen, commit edf3a8b90a440ac90e0e0e849b318ccdc5a0167d).
// Copyright (c) Zicore
//
// Permission to use, copy, modify, and/or distribute this software for any
// purpose with or without fee is hereby granted, provided that the above
// copyright notice and this permission notice appear in all copies.
//
// THE SOFTWARE IS PROVIDED "AS IS" AND THE AUTHOR DISCLAIMS ALL WARRANTIES
// WITH REGARD TO THIS SOFTWARE INCLUDING ALL IMPLIED WARRANTIES OF
// MERCHANTABILITY AND FITNESS. IN NO EVENT SHALL THE AUTHOR BE LIABLE FOR
// ANY SPECIAL, DIRECT, INDIRECT, OR CONSEQUENTIAL DAMAGES OR ANY DAMAGES
// WHATSOEVER RESULTING FROM LOSS OF USE, DATA OR PROFITS, WHETHER IN AN
// ACTION OF CONTRACT, NEGLIGENCE OR OTHER TORTIOUS ACTION, ARISING OUT OF
// OR IN CONNECTION WITH THE USE OR PERFORMANCE OF THIS SOFTWARE.
//! CPU mirror of the foliage light used by the leaf shader and the preview.
//!
//! `foliage_light` returns `(reflected, transmitted)` relative to a Lambert term. `through_face`
//! is 0 when the geometric normal faces the light and 1 when it faces away. `puff` shears a
//! vertex about the card so the face turns a little toward the viewer; a puff of 0 is the
//! identity. The same expressions are inlined in `shaders/foliage_leaf_light.wgsl`. The render
//! crate keeps its own copy of these functions so it does not depend on this crate.

fn clampf(v: f32, lo: f32, hi: f32) -> f32 {
    if v < lo {
        lo
    } else if v > hi {
        hi
    } else {
        v
    }
}

fn mix(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

fn smoothstep(edge0: f32, edge1: f32, x: f32) -> f32 {
    let span = edge1 - edge0;
    let t = if span.abs() < 1.0e-8 {
        if x >= edge1 { 1.0 } else { 0.0 }
    } else {
        clampf((x - edge0) / span, 0.0, 1.0)
    };
    t * t * (3.0 - 2.0 * t)
}

fn dot3(a: [f32; 3], b: [f32; 3]) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

/// Sun on a leaf relative to Lambert.
///
/// `x` is light reflected by the face toward the viewer. `y` is light that shines through from
/// the far face, stronger when the view looks toward the light. `nol` is the shading normal
/// dotted with the direction toward the light. `through` is 0 on the lit face and 1 on the far
/// face. `vol` is the view direction dotted with the direction toward the light.
#[must_use]
pub fn foliage_light(nol: f32, through: f32, vol: f32) -> [f32; 2] {
    let sun = mix(0.25, 1.0, clampf((nol + 0.35) / 1.35, 0.0, 1.0));
    let sun_through = mix(0.45, 1.0, clampf((nol + 0.7) / 1.7, 0.0, 1.0));
    let toward = clampf(-vol, 0.0, 1.0);
    [
        sun * (1.0 - through),
        sun_through * through * (0.6 + 1.4 * toward * toward),
    ]
}

/// 0 when `face` points at `light`, 1 when it points away. Both vectors should be unit length.
#[must_use]
pub fn through_face(face: [f32; 3], light: [f32; 3]) -> f32 {
    1.0 - smoothstep(-0.15, 0.15, dot3(face, light))
}

/// Shears `dp` (the offset from the card pivot) so the face turns toward `view`.
///
/// `n0` is the flat card normal. A `puff` of 0, or a card seen face-on or exactly edge-on,
/// returns `dp`.
#[must_use]
pub fn puff(dp: [f32; 3], n0: [f32; 3], view: [f32; 3], puff: f32) -> [f32; 3] {
    let c = dot3(n0, view);
    let k = puff * 0.8 * (1.0 - c.abs()) * clampf(c * 5.0, -1.0, 1.0);
    let along = dot3(dp, view) * k;
    let sheared = [
        dp[0] - n0[0] * along,
        dp[1] - n0[1] * along,
        dp[2] - n0[2] * along,
    ];
    let scale = 1.0 / (1.0 + 0.5 * k * k * (1.0 - c * c)).sqrt();
    [sheared[0] * scale, sheared[1] * scale, sheared[2] * scale]
}

/// Colour of light that has passed through a leaf, relative to its albedo `pigment`.
#[must_use]
pub fn transmission_tint(pigment: [f32; 3]) -> [f32; 3] {
    let mut out = [0.0; 3];
    for i in 0..3 {
        let s = pigment[i].max(0.0).sqrt();
        out[i] = (1.0 + (s - 1.0) * 0.8) * 2.4;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn front_and_back_light_match_the_wrapped_terms() {
        let front = foliage_light(1.0, 0.0, 1.0);
        assert!((front[0] - 1.0).abs() < 1.0e-5, "{front:?}");
        assert!(front[1].abs() < 1.0e-5, "{front:?}");
        let back = foliage_light(-1.0, 1.0, -1.0);
        assert!(back[0].abs() < 1.0e-5, "{back:?}");
        assert!((back[1] - 0.9).abs() < 1.0e-5, "{back:?}");
        assert!(through_face([0.0, 0.0, 1.0], [0.0, 0.0, 1.0]) < 0.05);
        assert!(through_face([0.0, 0.0, 1.0], [0.0, 0.0, -1.0]) > 0.95);
    }

    #[test]
    fn puff_is_the_identity_at_zero_and_shears_otherwise() {
        let dp = [1.0, 0.0, 0.0];
        let n0 = [0.0, 0.0, 1.0];
        let view = [0.6, 0.0, 0.8];
        let same = puff(dp, n0, view, 0.0);
        for k in 0..3 {
            assert!((same[k] - dp[k]).abs() < 1.0e-6, "{same:?}");
        }
        let sheared = puff(dp, n0, view, 0.45);
        assert!(
            sheared[2] < 0.0,
            "puff should push the near side back: {sheared:?}"
        );
        assert!(sheared[0] > 0.9, "{sheared:?}");
    }
}
