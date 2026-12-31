// SPDX-License-Identifier: MPL-2.0
//! Conservative per-triangle cutout classification (ADR-16294).
//!
//! Cutout (alpha-tested) foliage and similar geometry is ray-traced through a per-instance
//! coverage proxy ([`super::casters::MASKED_COVERAGE`]) on a device without a texture binding
//! array. A device that has one binds the albedo and samples it (ADR-16426). This module
//! classifies each triangle from that texture into three conservative classes, so a BLAS
//! build can:
//!
//! - put [`CutoutClass::Opaque`] triangles in an opaque structure (their hits commit at once, no
//!   any-hit work),
//! - drop [`CutoutClass::Transparent`] triangles from the structure entirely, and
//! - keep only [`CutoutClass::Mixed`] triangles for the alpha test.
//!
//! The classification reads a min/max mip pyramid rather than the image itself, so the range over
//! a triangle's texel footprint costs a handful of reads at any triangle size. It is conservative
//! in both directions: [`CutoutClass::Opaque`] is returned only when every texel a bilinear sample
//! on the triangle can touch is at or above the cutout threshold, and [`CutoutClass::Transparent`]
//! only when every such texel is below it. Everything else is [`CutoutClass::Mixed`], which the
//! shader's alpha test still decides per ray, so a classed mesh shades identically to an
//! unclassed one.

/// How a triangle's alpha compares with the cutout threshold, conservatively.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CutoutClass {
    /// Every texel a bilinear sample on the triangle can touch is at or above the threshold.
    Opaque,
    /// Every texel a bilinear sample on the triangle can touch is below the threshold.
    Transparent,
    /// Some touched texels are at or above and some below; an alpha test decides per ray.
    Mixed,
}

/// A min/max mip pyramid over an alpha texture, for conservative range queries.
///
/// Level 0 is the image itself (`lo == hi == alpha`). Each coarser level halves both dimensions
/// (rounding up) and stores the minimum and maximum alpha of each 2×2 block, clamping at the
/// edges. The range over any texel rectangle therefore reads from the coarsest level where the
/// rectangle still spans a small number of blocks, and the bounds it returns are conservative:
/// the pyramid's minimum is at most the rectangle's exact minimum, and its maximum at least the
/// exact maximum, so a classification can never be wrong, only more cautious.
pub struct AlphaPyramid {
    width: u32,
    height: u32,
    levels: Vec<Level>,
}

/// One level of the pyramid: a block's minimum and maximum alpha.
struct Level {
    width: u32,
    height: u32,
    lo: Vec<u8>,
    hi: Vec<u8>,
}

impl AlphaPyramid {
    /// Builds the pyramid from an alpha image. `alpha` is row-major, one byte per texel (the
    /// alpha channel, 0 fully transparent to 255 fully opaque). A missing or short slice is
    /// treated as transparent; an empty (`0` width or height) image collapses to a single texel.
    pub fn build(width: u32, height: u32, alpha: &[u8]) -> Self {
        let width = width.max(1);
        let height = height.max(1);
        let cells = (width as usize) * (height as usize);
        let mut lo = alpha.to_vec();
        let mut hi = lo.clone();
        lo.resize(cells, 0);
        hi.resize(cells, 0);
        let mut levels = vec![Level {
            width,
            height,
            lo,
            hi,
        }];
        loop {
            let (below_width, below_height) = {
                let below = &levels[levels.len() - 1];
                (below.width, below.height)
            };
            if below_width == 1 && below_height == 1 {
                break;
            }
            let up_width = below_width.div_ceil(2);
            let up_height = below_height.div_ceil(2);
            let mut lo = vec![0u8; (up_width as usize) * (up_height as usize)];
            let mut hi = vec![0u8; (up_width as usize) * (up_height as usize)];
            for y in 0..up_height {
                for x in 0..up_width {
                    let below = &levels[levels.len() - 1];
                    let mut l = u8::MAX;
                    let mut h = 0u8;
                    for dy in 0..2 {
                        for dx in 0..2 {
                            let sx = (x * 2 + dx).min(below_width - 1) as usize;
                            let sy = (y * 2 + dy).min(below_height - 1) as usize;
                            let index = sy * (below_width as usize) + sx;
                            l = l.min(below.lo[index]);
                            h = h.max(below.hi[index]);
                        }
                    }
                    let index = (y as usize) * (up_width as usize) + (x as usize);
                    lo[index] = l;
                    hi[index] = h;
                }
            }
            levels.push(Level {
                width: up_width,
                height: up_height,
                lo,
                hi,
            });
        }
        Self {
            width,
            height,
            levels,
        }
    }

    /// Texture width in texels.
    #[must_use]
    pub fn width(&self) -> u32 {
        self.width
    }

    /// Texture height in texels.
    #[must_use]
    pub fn height(&self) -> u32 {
        self.height
    }

    /// Classifies one triangle by its three texture coordinates and the cutout threshold.
    ///
    /// The triangle's texture coordinates use the same convention as a bilinear sample at the
    /// full texture: a sample at `(u, v)` reads the four texels around `(u * width - 0.5,
    /// v * height - 0.5)`. The classifier therefore expands the triangle's texel-space bounding
    /// box by one texel on each side, so it covers every texel any such read can touch. Texture
    /// coordinates may wrap (any value, including outside `0..1`): the texture repeats. A
    /// coordinate that is not a finite texel position is [`CutoutClass::Mixed`].
    pub fn classify_triangle(&self, uv: [[f32; 2]; 3], alpha_clip: f32) -> CutoutClass {
        let mut min_x = f32::INFINITY;
        let mut max_x = f32::NEG_INFINITY;
        let mut min_y = f32::INFINITY;
        let mut max_y = f32::NEG_INFINITY;
        for [u, v] in uv {
            let px = u * self.width as f32 - 0.5;
            let py = v * self.height as f32 - 0.5;
            // `min` and `max` drop a NaN, so the box would not cover the triangle.
            if !(px.is_finite() && py.is_finite()) {
                return CutoutClass::Mixed;
            }
            min_x = min_x.min(px);
            max_x = max_x.max(px);
            min_y = min_y.min(py);
            max_y = max_y.max(py);
        }
        // The texels a bilinear sample can touch, as an inclusive integer rectangle.
        let (lo, hi) = self.range_wrapped(
            min_x.floor() as i64,
            (max_x.floor() as i64).saturating_add(1),
            min_y.floor() as i64,
            (max_y.floor() as i64).saturating_add(1),
        );
        if f32::from(lo) / 255.0 >= alpha_clip {
            CutoutClass::Opaque
        } else if f32::from(hi) / 255.0 < alpha_clip {
            CutoutClass::Transparent
        } else {
            CutoutClass::Mixed
        }
    }

    /// The minimum and maximum alpha over the inclusive texel rectangle `[x0, x1] × [y0, y1]`,
    /// with the texture repeating in both axes, so the bounds may lie anywhere (including
    /// outside `0..width`). An empty rectangle returns `(255, 0)`, the identity for min/max.
    pub fn range_wrapped(&self, x0: i64, x1: i64, y0: i64, y1: i64) -> (u8, u8) {
        let mut lo = u8::MAX;
        let mut hi = 0u8;
        for [sx0, sx1] in split_wrapped(x0, x1, i64::from(self.width)) {
            if sx0 > sx1 {
                continue;
            }
            for [sy0, sy1] in split_wrapped(y0, y1, i64::from(self.height)) {
                if sy0 > sy1 {
                    continue;
                }
                let (l, h) = self.range_inside(sx0 as u32, sx1 as u32, sy0 as u32, sy1 as u32);
                lo = lo.min(l);
                hi = hi.max(h);
            }
        }
        (lo, hi)
    }

    /// The minimum and maximum alpha over `[x0, x1] × [y0, y1]`, both inside the image, read
    /// from the coarsest pyramid level where the rectangle spans at most eight blocks a side.
    /// Conservative: the returned minimum is at most, and the maximum at least, the exact value.
    fn range_inside(&self, x0: u32, x1: u32, y0: u32, y1: u32) -> (u8, u8) {
        let x1 = x1.min(self.width - 1);
        let y1 = y1.min(self.height - 1);
        if x0 > x1 || y0 > y1 {
            return (u8::MAX, 0);
        }
        let mut k = 0usize;
        while k + 1 < self.levels.len() && ((x1 >> k) - (x0 >> k) > 7 || (y1 >> k) - (y0 >> k) > 7) {
            k += 1;
        }
        let level = &self.levels[k];
        let mut lo = u8::MAX;
        let mut hi = 0u8;
        for cy in (y0 >> k)..=(y1 >> k).min(level.height - 1) {
            for cx in (x0 >> k)..=(x1 >> k).min(level.width - 1) {
                let index = (cy as usize) * (level.width as usize) + (cx as usize);
                lo = lo.min(level.lo[index]);
                hi = hi.max(level.hi[index]);
            }
        }
        (lo, hi)
    }
}

/// Splits an inclusive integer range `[a, b]` (which may straddle several repeats of a `size`
/// texel axis) into at most two ranges inside `[0, size - 1]`. The second entry is `[0, -1]`
/// (empty) when one range is enough, and both are when `a > b`. `size` is positive.
fn split_wrapped(a: i64, b: i64, size: i64) -> [[i64; 2]; 2] {
    debug_assert!(size > 0);
    if a > b {
        return [[0, -1], [0, -1]];
    }
    // The bounds may be any `i64`, so their distance needs the unsigned range.
    let steps = b.abs_diff(a);
    if steps >= size as u64 - 1 {
        return [[0, size - 1], [0, -1]];
    }
    let start = a.rem_euclid(size);
    let end = start + steps as i64;
    if end < size {
        [[start, end], [0, -1]]
    } else {
        [[start, size - 1], [0, end - size]]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A small deterministic xorshift64 PRNG, so the property tests need no external dependency
    /// and are reproducible.
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.0 = x;
            x
        }

        /// A `f32` in `[0, 1)`.
        fn unit(&mut self) -> f32 {
            ((self.next() >> 40) as f32) / ((1u64 << 24) as f32)
        }
    }

    /// A solid/empty image: alpha 255 on the left half, 0 on the right.
    fn half_half_image() -> AlphaPyramid {
        let w = 64u32;
        let mut alpha = vec![0u8; (w * w) as usize];
        for y in 0..w {
            for x in 0..w {
                alpha[(y * w + x) as usize] = if x < 32 { 255 } else { 0 };
            }
        }
        AlphaPyramid::build(w, w, &alpha)
    }

    /// The exact minimum and maximum alpha over the texels a bilinear sample on `uv` can touch,
    /// computed from the base image by brute force (not the pyramid). Returns the range over the
    /// wrapped footprint rectangle.
    fn exact_footprint(pyramid: &AlphaPyramid, base: &[u8], uv: [[f32; 2]; 3]) -> (u8, u8) {
        let w = pyramid.width() as f32;
        let h = pyramid.height() as f32;
        let mut min_x = f32::INFINITY;
        let mut max_x = f32::NEG_INFINITY;
        let mut min_y = f32::INFINITY;
        let mut max_y = f32::NEG_INFINITY;
        for [u, v] in uv {
            min_x = min_x.min(u * w - 0.5);
            max_x = max_x.max(u * w - 0.5);
            min_y = min_y.min(v * h - 0.5);
            max_y = max_y.max(v * h - 0.5);
        }
        let x0 = min_x.floor() as i64;
        let x1 = max_x.floor() as i64 + 1;
        let y0 = min_y.floor() as i64;
        let y1 = max_y.floor() as i64 + 1;
        let iw = i64::from(pyramid.width());
        let ih = i64::from(pyramid.height());
        let mut lo = u8::MAX;
        let mut hi = 0u8;
        for y in y0..=y1 {
            for x in x0..=x1 {
                let tx = x.rem_euclid(iw) as usize;
                let ty = y.rem_euclid(ih) as usize;
                let a = base[ty * pyramid.width() as usize + tx];
                lo = lo.min(a);
                hi = hi.max(a);
            }
        }
        (lo, hi)
    }

    /// Texture coordinates so large that the texel bounds leave the `i64` range, or that are not
    /// numbers, never give a decisive class the texture does not support.
    #[test]
    fn huge_and_non_finite_texture_coordinates_classify_conservatively() {
        let clear = AlphaPyramid::build(64, 64, &[0u8; 64 * 64]);
        let solid = AlphaPyramid::build(64, 64, &[255u8; 64 * 64]);
        let huge = [
            [[0.0, 0.0], [1.0e20, 0.0], [0.0, 1.0]],
            [[-1.0e17, 0.0], [1.0e17, 0.0], [0.0, 1.0]],
            [[0.0, -1.0e30], [1.0, 1.0e30], [0.0, 1.0]],
            [[1.0e20, 0.0], [1.0e20, 0.0], [1.0e20, 1.0]],
        ];
        for uv in huge {
            assert_eq!(
                clear.classify_triangle(uv, 0.5),
                CutoutClass::Transparent,
                "{uv:?}"
            );
            assert_eq!(solid.classify_triangle(uv, 0.5), CutoutClass::Opaque, "{uv:?}");
        }
        // No texel is known for these: the ray query keeps testing the alpha.
        for bad in [f32::NAN, f32::INFINITY, f32::MAX] {
            for uv in [[[bad, 0.0], [0.1, 0.1], [0.2, 0.2]], [[bad; 2]; 3]] {
                assert_eq!(clear.classify_triangle(uv, 0.5), CutoutClass::Mixed, "{uv:?}");
                assert_eq!(solid.classify_triangle(uv, 0.5), CutoutClass::Mixed, "{uv:?}");
            }
        }
        assert_eq!(clear.range_wrapped(i64::MIN, i64::MAX, 0, 0), (0, 0));
        assert_eq!(clear.range_wrapped(5, 4, 0, 0), (u8::MAX, 0), "an empty range");
    }

    #[test]
    fn solid_empty_and_mixed_triangles_classify() {
        let pyramid = half_half_image();
        let clip = 0.5;
        // Entirely on the solid half.
        assert_eq!(
            pyramid.classify_triangle([[0.05, 0.1], [0.4, 0.1], [0.05, 0.9]], clip),
            CutoutClass::Opaque
        );
        // Entirely on the empty half.
        assert_eq!(
            pyramid.classify_triangle([[0.6, 0.1], [0.95, 0.1], [0.6, 0.9]], clip),
            CutoutClass::Transparent
        );
        // Across the solid/empty edge.
        assert_eq!(
            pyramid.classify_triangle([[0.1, 0.1], [0.9, 0.1], [0.1, 0.9]], clip),
            CutoutClass::Mixed
        );
    }

    #[test]
    fn repeat_wraps_and_classifies_like_the_unwrapped_triangle() {
        let pyramid = half_half_image();
        let clip = 0.5;
        // A triangle on the solid half, and the same triangle one texture over: identical.
        let here = [[0.05, 0.1], [0.4, 0.1], [0.05, 0.9]];
        let over = [[1.05, 0.1], [1.4, 0.1], [1.05, 0.9]];
        assert_eq!(pyramid.classify_triangle(here, clip), CutoutClass::Opaque);
        assert_eq!(pyramid.classify_triangle(over, clip), CutoutClass::Opaque);
        // A triangle straddling the wrap seam (right edge back to the solid left edge) is mixed.
        assert_eq!(
            pyramid.classify_triangle([[0.95, 0.1], [1.05, 0.1], [0.95, 0.9]], clip),
            CutoutClass::Mixed
        );
        // Negative coordinates wrap too.
        assert_eq!(
            pyramid.classify_triangle([[-0.4, 0.1], [-0.05, 0.1], [-0.4, 0.9]], clip),
            CutoutClass::Transparent
        );
    }

    #[test]
    fn never_wrong_on_noisy_alpha() {
        // Blotchy alpha and triangles of many sizes and places: wherever the classifier decides
        // Opaque or Transparent, the exact footprint range agrees.
        let mut rng = Rng(0x7);
        let w = 97u32;
        let h = 61u32;
        let mut alpha = vec![0u8; (w * h) as usize];
        for y in 0..h {
            for x in 0..w {
                let xf = x as f32;
                let yf = y as f32;
                let blob =
                    (xf * 0.31).sin() * (yf * 0.23).cos() + 0.3 * (xf + 2.0 * yf).mul_add(0.15, 0.0).sin();
                alpha[(y * w + x) as usize] = if blob > 0.1 {
                    230
                } else if blob > -0.2 {
                    128
                } else {
                    10
                };
            }
        }
        let pyramid = AlphaPyramid::build(w, h, &alpha);
        let clip = 0.5;
        let mut opaque = 0usize;
        let mut transparent = 0usize;
        for t in 0..400usize {
            let base = [rng.unit() * 3.0 - 1.0, rng.unit() * 3.0 - 1.0];
            // Small triangles (a few texels) sit inside one blotch and decide; the occasional
            // large one crosses the edges and stays Mixed.
            let size = 0.002 + rng.unit() * (if t % 3 == 0 { 0.5 } else { 0.08 });
            let uv = [
                [base[0] + rng.unit() * size, base[1] + rng.unit() * size],
                [base[0] + rng.unit() * size, base[1] + rng.unit() * size],
                [base[0] + rng.unit() * size, base[1] + rng.unit() * size],
            ];
            let (lo, hi) = exact_footprint(&pyramid, &alpha, uv);
            match pyramid.classify_triangle(uv, clip) {
                CutoutClass::Opaque => {
                    assert!(
                        f32::from(lo) / 255.0 >= clip,
                        "opaque but a texel is below the cutoff"
                    );
                    opaque += 1;
                }
                CutoutClass::Transparent => {
                    assert!(
                        f32::from(hi) / 255.0 < clip,
                        "transparent but a texel is at or above the cutoff"
                    );
                    transparent += 1;
                }
                CutoutClass::Mixed => {}
            }
        }
        // Both decision branches must be exercised, each correct wherever it decided.
        // Triangles stay on the blotch scale: a UV span of about one texture repeat crosses
        // several blotches, so its exact footprint is mixed and a correct classifier must
        // leave it Mixed. The decisive count below is only reachable for footprints that
        // really sit on one side of the cutoff.
        assert!(opaque > 0, "no triangle classified Opaque");
        assert!(transparent > 0, "no triangle classified Transparent");
        assert!(
            opaque + transparent > 400 / 4,
            "too few triangles decided: {}",
            opaque + transparent
        );
    }

    /// Exact minimum and maximum over the inclusive wrapped rectangle the classifier queries.
    fn exact_rect(base: &[u8], width: i64, height: i64, x0: i64, x1: i64, y0: i64, y1: i64) -> (u8, u8) {
        let mut lo = u8::MAX;
        let mut hi = 0u8;
        for y in y0..=y1 {
            for x in x0..=x1 {
                let a = base[y.rem_euclid(height) as usize * width as usize + x.rem_euclid(width) as usize];
                lo = lo.min(a);
                hi = hi.max(a);
            }
        }
        (lo, hi)
    }

    /// The inclusive texel rectangle `classify_triangle` covers, derived the same way a
    /// bilinear sample addresses texels: `floor(u * width - 0.5)` through `floor(max) + 1`.
    fn bilinear_rect(width: u32, height: u32, uv: [[f32; 2]; 3]) -> (i64, i64, i64, i64) {
        let mut min_x = f32::INFINITY;
        let mut max_x = f32::NEG_INFINITY;
        let mut min_y = f32::INFINITY;
        let mut max_y = f32::NEG_INFINITY;
        for [u, v] in uv {
            let px = u * width as f32 - 0.5;
            let py = v * height as f32 - 0.5;
            min_x = min_x.min(px);
            max_x = max_x.max(px);
            min_y = min_y.min(py);
            max_y = max_y.max(py);
        }
        (
            min_x.floor() as i64,
            max_x.floor() as i64 + 1,
            min_y.floor() as i64,
            max_y.floor() as i64 + 1,
        )
    }

    /// Points on the triangle: the vertices, the edge midpoints, the centroid and a few
    /// interior barycentric combinations. A bilinear read at each one must agree with a
    /// decisive class, so a footprint box that misses the triangle fails the property.
    fn triangle_samples(uv: [[f32; 2]; 3]) -> [[f32; 2]; 10] {
        let mid = |i: usize, j: usize| [(uv[i][0] + uv[j][0]) * 0.5, (uv[i][1] + uv[j][1]) * 0.5];
        let mix = |b0: f32, b1: f32, b2: f32| {
            [
                b0 * uv[0][0] + b1 * uv[1][0] + b2 * uv[2][0],
                b0 * uv[0][1] + b1 * uv[1][1] + b2 * uv[2][1],
            ]
        };
        [
            uv[0],
            uv[1],
            uv[2],
            mid(0, 1),
            mid(1, 2),
            mid(2, 0),
            mix(1.0 / 3.0, 1.0 / 3.0, 1.0 / 3.0),
            mix(0.5, 0.25, 0.25),
            mix(0.25, 0.5, 0.25),
            mix(0.25, 0.25, 0.5),
        ]
    }

    /// A texel is on the wrong side of `clip` for this decisive class.
    fn crosses_cutoff(class: CutoutClass, texel: u8, clip: f32) -> bool {
        let alpha = f32::from(texel) / 255.0;
        match class {
            CutoutClass::Opaque => alpha < clip,
            CutoutClass::Transparent => alpha >= clip,
            CutoutClass::Mixed => false,
        }
    }

    /// The footprint rectangle and every bilinear sample on `uv` agree with `class`.
    fn assert_triangle_conservative(
        pyramid: &AlphaPyramid,
        alpha: &[u8],
        uv: [[f32; 2]; 3],
        clip: f32,
    ) -> CutoutClass {
        let width = pyramid.width();
        let height = pyramid.height();
        let (x0, x1, y0, y1) = bilinear_rect(width, height, uv);
        let (exact_lo, exact_hi) = exact_rect(alpha, i64::from(width), i64::from(height), x0, x1, y0, y1);
        let (pyramid_lo, pyramid_hi) = pyramid.range_wrapped(x0, x1, y0, y1);
        assert!(
            pyramid_lo <= exact_lo && pyramid_hi >= exact_hi,
            "pyramid range {pyramid_lo}..={pyramid_hi} does not enclose {exact_lo}..={exact_hi}"
        );
        let class = pyramid.classify_triangle(uv, clip);
        match class {
            CutoutClass::Opaque => assert!(
                f32::from(exact_lo) / 255.0 >= clip,
                "opaque triangle contains texel {exact_lo} below cutoff {clip}"
            ),
            CutoutClass::Transparent => assert!(
                f32::from(exact_hi) / 255.0 < clip,
                "transparent triangle contains texel {exact_hi} at or above cutoff {clip}"
            ),
            CutoutClass::Mixed => {}
        }
        let w = width as f32;
        let h = height as f32;
        for [u, v] in triangle_samples(uv) {
            let sx = (u * w - 0.5).floor() as i64;
            let sy = (v * h - 0.5).floor() as i64;
            for dy in [0i64, 1] {
                for dx in [0i64, 1] {
                    let texel = alpha[(sy + dy).rem_euclid(i64::from(height)) as usize * width as usize
                        + (sx + dx).rem_euclid(i64::from(width)) as usize];
                    assert!(
                        !crosses_cutoff(class, texel, clip),
                        "class {class:?} at uv ({u}, {v}) touches texel {texel} across cutoff {clip}"
                    );
                }
            }
        }
        class
    }

    #[test]
    fn decisive_class_never_contains_a_texel_across_the_cutoff() {
        // Property over random alpha images and triangles, including wraps and spans larger
        // than the texture: Opaque means every texel a bilinear sample on the triangle can
        // touch is at or above the cutoff, Transparent means every such texel is below it.
        // Constant images force both decisive classes, so the asserts are not vacuous.
        let mut rng = Rng(0xC0_7A_17);
        let shapes: [(u32, u32); 8] = [
            (1, 1),
            (1, 13),
            (8, 1),
            (3, 5),
            (7, 9),
            (16, 16),
            (31, 17),
            (64, 48),
        ];
        let mut opaque = 0usize;
        let mut transparent = 0usize;
        for (image_index, (width, height)) in shapes.into_iter().enumerate() {
            let cells = (width * height) as usize;
            let alpha: Vec<u8> = match image_index {
                0 => vec![255; cells],
                1 => vec![0; cells],
                _ => (0..cells)
                    .map(|_| {
                        let n = rng.next();
                        if n & 7 == 0 {
                            [0, 10, 127, 128, 200, 255][(n >> 3) as usize % 6]
                        } else {
                            (n >> 56) as u8
                        }
                    })
                    .collect(),
            };
            let pyramid = AlphaPyramid::build(width, height, &alpha);
            let clips = [0.5, f32::from((rng.next() % 256) as u8) / 255.0];
            for clip in clips {
                for t in 0..24usize {
                    let base_u = rng.unit() * 4.0 - 1.5;
                    let base_v = rng.unit() * 4.0 - 1.5;
                    // Every fourth triangle spans more than one repeat; the rest stay small
                    // enough that a constant region can still be decided.
                    let size = 0.001 + rng.unit() * if t.is_multiple_of(4) { 2.0 } else { 0.35 };
                    let uv = [
                        [base_u + rng.unit() * size, base_v + rng.unit() * size],
                        [base_u + rng.unit() * size, base_v + rng.unit() * size],
                        [base_u + rng.unit() * size, base_v + rng.unit() * size],
                    ];
                    match assert_triangle_conservative(&pyramid, &alpha, uv, clip) {
                        CutoutClass::Opaque => opaque += 1,
                        CutoutClass::Transparent => transparent += 1,
                        CutoutClass::Mixed => {}
                    }
                }
            }
        }
        assert!(opaque > 0, "no triangle classified Opaque");
        assert!(transparent > 0, "no triangle classified Transparent");
    }

    #[test]
    fn the_pyramid_bounds_are_conservative() {
        // For random rectangles, the pyramid's min/max enclose the exact base-image min/max.
        let mut rng = Rng(0x51);
        let w = 96u32;
        let h = 48u32;
        let mut alpha = vec![0u8; (w * h) as usize];
        for a in &mut alpha {
            *a = (rng.next() >> 56) as u8;
        }
        let pyramid = AlphaPyramid::build(w, h, &alpha);
        for _ in 0..500 {
            let x0 = (rng.next() % u64::from(w)) as i64;
            let y0 = (rng.next() % u64::from(h)) as i64;
            let x1 = x0 + (rng.next() % 40) as i64;
            let y1 = y0 + (rng.next() % 40) as i64;
            let (plo, phi) = pyramid.range_wrapped(x0, x1, y0, y1);
            // Exact range by brute force over the wrapped rectangle.
            let mut elo = u8::MAX;
            let mut ehi = 0u8;
            for y in y0..=y1 {
                for x in x0..=x1 {
                    let tx = x.rem_euclid(i64::from(w)) as usize;
                    let ty = y.rem_euclid(i64::from(h)) as usize;
                    let a = alpha[ty * w as usize + tx];
                    elo = elo.min(a);
                    ehi = ehi.max(a);
                }
            }
            assert!(plo <= elo, "pyramid minimum {plo} exceeds exact {elo}");
            assert!(phi >= ehi, "pyramid maximum {phi} below exact {ehi}");
        }
    }

    #[test]
    fn the_cutoff_boundary_is_exact() {
        // A uniform image at the cutoff boundary: 128/255 rounds just above 0.5, 127/255 just
        // below. The classification must agree with the shader's `>= cutoff` test texel for texel.
        let above = AlphaPyramid::build(4, 4, &[128; 16]);
        let below = AlphaPyramid::build(4, 4, &[127; 16]);
        let uv = [[0.0, 0.0], [1.0, 0.0], [0.0, 1.0]];
        assert_eq!(above.classify_triangle(uv, 0.5), CutoutClass::Opaque);
        assert_eq!(below.classify_triangle(uv, 0.5), CutoutClass::Transparent);
        // A single texel at the cutoff mixed with one below it is Mixed, not Opaque.
        let mut alpha = [127u8; 16];
        alpha[0] = 255;
        let mixed = AlphaPyramid::build(4, 4, &alpha);
        assert_eq!(mixed.classify_triangle(uv, 0.5), CutoutClass::Mixed);
    }

    #[test]
    fn empty_and_small_images_still_classify() {
        // A 1×1 image (and a degenerate empty one) collapse to a single texel and never panic.
        let one = AlphaPyramid::build(1, 1, &[255]);
        assert_eq!(
            one.classify_triangle([[0.0, 0.0], [1.0, 0.0], [0.0, 1.0]], 0.5),
            CutoutClass::Opaque
        );
        let empty = AlphaPyramid::build(0, 0, &[]);
        assert_eq!(
            empty.classify_triangle([[0.0, 0.0], [1.0, 0.0], [0.0, 1.0]], 0.5),
            CutoutClass::Transparent
        );
        // A short alpha slice is padded transparent (0), so at clip 0 every texel is at or above
        // the threshold and the triangle is Opaque; either way it must not panic.
        let short = AlphaPyramid::build(8, 8, &[128]);
        assert_eq!(
            short.classify_triangle([[0.0, 0.0], [1.0, 0.0], [0.0, 1.0]], 0.0),
            CutoutClass::Opaque
        );
    }
}
