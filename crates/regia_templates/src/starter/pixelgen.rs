// SPDX-License-Identifier: MPL-2.0
//! Pixel-art drawing for the 2D starter pack and the template images: an RGBA canvas with
//! integer rectangles, discs, ellipses, thick lines, an automatic one-pixel outline and an
//! ordered dither, and a PNG encoder for any width, height and channel count.
//!
//! Every shape is decided by integer or plain `f32` arithmetic (`+ - * /`, `floor`, `sqrt`), so
//! the same calls give the same pixels on every platform.

/// An RGBA colour.
pub(crate) type Rgba = [u8; 4];

/// Fully transparent.
pub(crate) const CLEAR: Rgba = [0, 0, 0, 0];

/// The shared palette: a cool dark ink for outlines and warm, saturated mid-tones, each with a
/// shade and (where shapes need one) a highlight.
pub(crate) mod pal {
    use super::Rgba;
    pub(crate) const INK: Rgba = [0x1d, 0x1b, 0x2c, 255];
    pub(crate) const WHITE: Rgba = [0xf4, 0xf1, 0xe8, 255];
    pub(crate) const SKIN: Rgba = [0xf2, 0xc0, 0x96, 255];
    pub(crate) const SKIN_SHADE: Rgba = [0xc9, 0x8b, 0x6a, 255];
    pub(crate) const TEAL: Rgba = [0x2f, 0x9e, 0x9a, 255];
    pub(crate) const TEAL_SHADE: Rgba = [0x1f, 0x6b, 0x73, 255];
    pub(crate) const TEAL_LIGHT: Rgba = [0x6f, 0xd3, 0xc0, 255];
    pub(crate) const HAIR: Rgba = [0xe8, 0x6a, 0x3a, 255];
    pub(crate) const HAIR_SHADE: Rgba = [0xa8, 0x42, 0x2a, 255];
    pub(crate) const BOOT: Rgba = [0x5b, 0x3a, 0x2e, 255];
    pub(crate) const GOLD: Rgba = [0xf7, 0xc9, 0x4a, 255];
    pub(crate) const GOLD_SHADE: Rgba = [0xc4, 0x8a, 0x2a, 255];
    pub(crate) const GOLD_LIGHT: Rgba = [0xff, 0xee, 0x9a, 255];
    pub(crate) const RED: Rgba = [0xd9, 0x3f, 0x4b, 255];
    pub(crate) const RED_SHADE: Rgba = [0x8f, 0x26, 0x3a, 255];
    pub(crate) const RED_LIGHT: Rgba = [0xff, 0x8a, 0x8a, 255];
    pub(crate) const GRASS: Rgba = [0x6c, 0xc0, 0x4a, 255];
    pub(crate) const GRASS_LIGHT: Rgba = [0xa8, 0xe0, 0x6a, 255];
    pub(crate) const GRASS_SHADE: Rgba = [0x3d, 0x84, 0x3b, 255];
    pub(crate) const LEAF_DARK: Rgba = [0x25, 0x56, 0x34, 255];
    pub(crate) const DIRT: Rgba = [0x9a, 0x63, 0x3f, 255];
    pub(crate) const DIRT_SHADE: Rgba = [0x6e, 0x42, 0x2e, 255];
    pub(crate) const DIRT_DARK: Rgba = [0x47, 0x2b, 0x24, 255];
    pub(crate) const STONE: Rgba = [0x8a, 0x8f, 0x9e, 255];
    pub(crate) const STONE_LIGHT: Rgba = [0xb8, 0xbd, 0xc9, 255];
    pub(crate) const STONE_SHADE: Rgba = [0x5c, 0x60, 0x73, 255];
    pub(crate) const STONE_DARK: Rgba = [0x3a, 0x3d, 0x50, 255];
    pub(crate) const PURPLE: Rgba = [0x8e, 0x5a, 0xc8, 255];
    pub(crate) const PURPLE_SHADE: Rgba = [0x55, 0x33, 0x86, 255];
    pub(crate) const PURPLE_LIGHT: Rgba = [0xc6, 0x9c, 0xf0, 255];
    pub(crate) const WOOD: Rgba = [0xb5, 0x7a, 0x48, 255];
    pub(crate) const WOOD_SHADE: Rgba = [0x7a, 0x4b, 0x30, 255];
    pub(crate) const WOOD_LIGHT: Rgba = [0xd9, 0xa0, 0x66, 255];
    pub(crate) const LAVA: Rgba = [0xff, 0x7a, 0x2a, 255];
    pub(crate) const LAVA_LIGHT: Rgba = [0xff, 0xd0, 0x5a, 255];
    pub(crate) const LAVA_SHADE: Rgba = [0xc2, 0x34, 0x22, 255];
    pub(crate) const WATER: Rgba = [0x3a, 0x8c, 0xd8, 255];
    pub(crate) const WATER_LIGHT: Rgba = [0x8a, 0xd0, 0xf4, 255];
    pub(crate) const WATER_SHADE: Rgba = [0x24, 0x5a, 0xa0, 255];
    pub(crate) const BLUE: Rgba = [0x4a, 0x6c, 0xd0, 255];
    pub(crate) const BLUE_SHADE: Rgba = [0x2c, 0x3e, 0x8a, 255];
    pub(crate) const BLUE_LIGHT: Rgba = [0x8c, 0xa8, 0xf0, 255];
}

/// Linear blend of two colours, `t` in `[0, 1]`, alpha taken from `a`.
pub(crate) fn blend(a: Rgba, b: Rgba, t: f32) -> Rgba {
    let t = t.clamp(0.0, 1.0);
    let mix = |x: u8, y: u8| (f32::from(x) + (f32::from(y) - f32::from(x)) * t + 0.5).floor() as u8;
    [mix(a[0], b[0]), mix(a[1], b[1]), mix(a[2], b[2]), a[3]]
}

/// The 4x4 Bayer threshold at a pixel, in `(0, 1)`.
pub(crate) fn bayer(x: i32, y: i32) -> f32 {
    const M: [[u8; 4]; 4] = [[0, 8, 2, 10], [12, 4, 14, 6], [3, 11, 1, 9], [15, 7, 13, 5]];
    (f32::from(M[(y & 3) as usize][(x & 3) as usize]) + 0.5) / 16.0
}

/// An RGBA image with a top-left origin.
#[derive(Clone)]
pub(crate) struct Canvas {
    pub(crate) w: i32,
    pub(crate) h: i32,
    pub(crate) px: Vec<Rgba>,
}

impl Canvas {
    /// A transparent canvas.
    pub(crate) fn new(w: i32, h: i32) -> Self {
        Self {
            w,
            h,
            px: vec![CLEAR; (w.max(0) * h.max(0)) as usize],
        }
    }

    fn index(&self, x: i32, y: i32) -> Option<usize> {
        (x >= 0 && y >= 0 && x < self.w && y < self.h).then(|| (y * self.w + x) as usize)
    }

    /// The pixel at `(x, y)`, transparent outside the canvas.
    pub(crate) fn get(&self, x: i32, y: i32) -> Rgba {
        self.index(x, y).map_or(CLEAR, |i| self.px[i])
    }

    /// Sets one pixel; outside the canvas does nothing.
    pub(crate) fn set(&mut self, x: i32, y: i32, c: Rgba) {
        if let Some(i) = self.index(x, y) {
            self.px[i] = c;
        }
    }

    /// Fills a `w` x `h` rectangle at `(x, y)`.
    pub(crate) fn rect(&mut self, x: i32, y: i32, w: i32, h: i32, c: Rgba) {
        for yy in y..y + h {
            for xx in x..x + w {
                self.set(xx, yy, c);
            }
        }
    }

    /// Fills the ellipse centred on `(cx, cy)` with radii `rx`, `ry` (pixel centres inside).
    pub(crate) fn ellipse(&mut self, cx: f32, cy: f32, rx: f32, ry: f32, c: Rgba) {
        if rx <= 0.0 || ry <= 0.0 {
            return;
        }
        let (x0, x1) = ((cx - rx).floor() as i32, (cx + rx).floor() as i32 + 1);
        let (y0, y1) = ((cy - ry).floor() as i32, (cy + ry).floor() as i32 + 1);
        for y in y0..=y1 {
            for x in x0..=x1 {
                let dx = (x as f32 + 0.5 - cx) / rx;
                let dy = (y as f32 + 0.5 - cy) / ry;
                if dx * dx + dy * dy <= 1.0 {
                    self.set(x, y, c);
                }
            }
        }
    }

    /// Fills the disc centred on `(cx, cy)` with radius `r`.
    pub(crate) fn disc(&mut self, cx: f32, cy: f32, r: f32, c: Rgba) {
        self.ellipse(cx, cy, r, r, c);
    }

    /// A line `size` pixels thick from `(x0, y0)` to `(x1, y1)` (square brush, Bresenham steps).
    pub(crate) fn line(&mut self, x0: i32, y0: i32, x1: i32, y1: i32, size: i32, c: Rgba) {
        let (dx, dy) = ((x1 - x0).abs(), -(y1 - y0).abs());
        let (sx, sy) = (if x0 < x1 { 1 } else { -1 }, if y0 < y1 { 1 } else { -1 });
        let (mut x, mut y, mut err) = (x0, y0, dx + dy);
        let lo = -(size - 1) / 2;
        loop {
            self.rect(x + lo, y + lo, size, size, c);
            if x == x1 && y == y1 {
                break;
            }
            let e2 = 2 * err;
            if e2 >= dy {
                err += dy;
                x += sx;
            }
            if e2 <= dx {
                err += dx;
                y += sy;
            }
        }
    }

    /// Fills the triangle `a`, `b`, `c` (pixel centres inside or on an edge).
    pub(crate) fn triangle(&mut self, a: (f32, f32), b: (f32, f32), c: (f32, f32), col: Rgba) {
        let edge =
            |p: (f32, f32), q: (f32, f32), x: f32, y: f32| (q.0 - p.0) * (y - p.1) - (q.1 - p.1) * (x - p.0);
        let area = edge(a, b, c.0, c.1);
        if area == 0.0 {
            return;
        }
        let x0 = a.0.min(b.0).min(c.0).floor() as i32;
        let x1 = a.0.max(b.0).max(c.0).floor() as i32;
        let y0 = a.1.min(b.1).min(c.1).floor() as i32;
        let y1 = a.1.max(b.1).max(c.1).floor() as i32;
        for y in y0..=y1 {
            for x in x0..=x1 {
                let (px, py) = (x as f32 + 0.5, y as f32 + 0.5);
                let w0 = edge(b, c, px, py) * area.signum();
                let w1 = edge(c, a, px, py) * area.signum();
                let w2 = edge(a, b, px, py) * area.signum();
                if w0 >= 0.0 && w1 >= 0.0 && w2 >= 0.0 {
                    self.set(x, y, col);
                }
            }
        }
    }

    /// Draws a one-pixel `c` border around every opaque shape: each transparent pixel with an
    /// opaque 4-neighbour becomes `c`. Pixels outside `(x, y, w, h)` are left alone, so cells of
    /// a sheet outline independently.
    pub(crate) fn outline_region(&mut self, x: i32, y: i32, w: i32, h: i32, c: Rgba) {
        let src = self.clone();
        let inside = |xx: i32, yy: i32| xx >= x && yy >= y && xx < x + w && yy < y + h;
        for yy in y..y + h {
            for xx in x..x + w {
                if src.get(xx, yy)[3] != 0 {
                    continue;
                }
                let touches = [(1, 0), (-1, 0), (0, 1), (0, -1)]
                    .iter()
                    .any(|(dx, dy)| inside(xx + dx, yy + dy) && src.get(xx + dx, yy + dy)[3] != 0);
                if touches {
                    self.set(xx, yy, c);
                }
            }
        }
    }

    /// Replaces every opaque pixel in `(x, y, w, h)` with `f(pixel)`.
    pub(crate) fn map_region(&mut self, x: i32, y: i32, w: i32, h: i32, f: &dyn Fn(Rgba) -> Rgba) {
        for yy in y..y + h {
            for xx in x..x + w {
                let p = self.get(xx, yy);
                if p[3] != 0 {
                    self.set(xx, yy, f(p));
                }
            }
        }
    }

    /// Copies `src` mirrored left to right onto this canvas at `(x, y)`.
    pub(crate) fn blit_mirrored(&mut self, src: &Canvas, x: i32, y: i32) {
        for yy in 0..src.h {
            for xx in 0..src.w {
                let p = src.get(src.w - 1 - xx, yy);
                if p[3] != 0 {
                    self.set(x + xx, y + yy, p);
                }
            }
        }
    }

    /// The image as a PNG: RGBA, or RGB when `opaque` (every alpha is ignored).
    pub(crate) fn png(&self, opaque: bool) -> Result<Vec<u8>, String> {
        let channels = if opaque { 3 } else { 4 };
        let mut bytes = Vec::with_capacity(self.px.len() * channels);
        for p in &self.px {
            bytes.extend_from_slice(&p[..channels]);
        }
        encode_png(&bytes, self.w as u32, self.h as u32, channels as u8)
    }
}

/// Encodes 8-bit pixels (`channels` 1 grey, 3 RGB or 4 RGBA) as a PNG of any size.
///
/// The images are checked in, so the bytes come from the texture pack's encoder
/// ([`encode_png_rows`](super::texgen::encode_png_rows)), whose DEFLATE stream is the same in every build (ADR-15217).
///
/// # Errors
///
/// Returns the encoder's error text.
pub(crate) fn encode_png(pixels: &[u8], width: u32, height: u32, channels: u8) -> Result<Vec<u8>, String> {
    super::texgen::encode_png_rows(pixels, width as usize, height as usize, channels)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outline_rings_a_shape_and_stays_in_its_cell() {
        let mut c = Canvas::new(8, 4);
        c.rect(1, 1, 2, 2, pal::GOLD);
        c.rect(5, 1, 2, 2, pal::GOLD);
        c.outline_region(0, 0, 4, 4, pal::INK);
        assert_eq!(c.get(0, 1), pal::INK);
        assert_eq!(c.get(1, 0), pal::INK);
        assert_eq!(c.get(0, 0), CLEAR, "corners stay clear (4-neighbour rule)");
        assert_eq!(c.get(4, 1), CLEAR, "the second cell is not outlined");
    }

    #[test]
    fn png_bytes_do_not_depend_on_the_builds_deflate_backend() {
        // `flate2` changes its backend with the crates in the build, and its bytes with it. The
        // texture pack's encoder never uses `flate2`, so equal bytes show this one does not either.
        let pixels: Vec<u8> = (0..32 * 32 * 3).map(|i| ((i / 7 * 13) % 251) as u8).collect();
        let square = super::super::texgen::encode_png(&pixels, 32, 3).expect("texture pack");
        assert_eq!(encode_png(&pixels, 32, 32, 3).expect("pixel art"), square);
    }

    #[test]
    fn png_round_trips_any_size_and_alpha() {
        let mut c = Canvas::new(5, 3);
        c.set(4, 2, [10, 20, 30, 40]);
        let bytes = c.png(false).expect("encode");
        let (px, w, h) = super::super::texgen::decode_png(&bytes).expect("decode");
        assert_eq!((w, h), (5, 3));
        assert_eq!(&px[(2 * 5 + 4) * 4..][..4], &[10, 20, 30, 40]);
    }

    #[test]
    fn line_and_triangle_cover_their_ends() {
        let mut c = Canvas::new(10, 10);
        c.line(1, 1, 8, 5, 1, pal::RED);
        assert_eq!(c.get(1, 1), pal::RED);
        assert_eq!(c.get(8, 5), pal::RED);
        c.triangle((0.0, 9.0), (9.0, 9.0), (4.5, 6.0), pal::GOLD);
        assert_eq!(c.get(4, 8), pal::GOLD);
    }
}
