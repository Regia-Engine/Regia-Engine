// SPDX-License-Identifier: MPL-2.0
//! Seeded, tileable procedural textures for the starter pack (`docs/specs/61` § 4.1, § 9).
//!
//! Every function here is deterministic on every platform: integer hashing for the random
//! values, and only `+ - * /`, `floor` and `sqrt` on `f32` (IEEE-exact operations; Rust never
//! fuses a multiply-add on its own), evaluated in a fixed texel order. Every pattern repeats over
//! the unit square, so the maps tile.
//!
//! Noise: lattice value noise and gradient noise (Perlin 1985) with the quintic fade of Perlin's
//! 2002 revision, summed in octaves; cellular noise (Worley 1996) with one jittered feature point
//! per cell. The hash is the 32-bit finalizer of MurmurHash3 over the lattice coordinates.

/// One evaluated texel of a material's surface.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Texel {
    /// Relative height, 0 (deepest) to 1 (highest).
    pub height: f32,
    /// Base color, sRGB-encoded, each channel 0-1.
    pub albedo: [f32; 3],
    /// Perceptual roughness, 0-1.
    pub roughness: f32,
    /// Metalness, 0-1.
    pub metallic: f32,
    /// Extra occlusion multiplied into the cavity term, 0-1 (1 = none).
    pub occlusion: f32,
}

/// The four maps of one texture set, as 8-bit pixel rows.
pub(crate) struct TextureSet {
    /// RGB albedo, `size` x `size`.
    pub albedo: Vec<u8>,
    /// RGB tangent-space normal (OpenGL +Y up), `size` x `size`.
    pub normal: Vec<u8>,
    /// RGB occlusion / roughness / metallic, `small` x `small`.
    pub orm: Vec<u8>,
    /// Grey height, `small` x `small`.
    pub height: Vec<u8>,
    /// Side of the albedo and normal maps.
    pub size: usize,
    /// Side of the ORM and height maps (`size / 2`).
    pub small: usize,
}

/// MurmurHash3's 32-bit finalizer over two lattice coordinates and a seed.
#[must_use]
pub(crate) fn hash2(x: i32, y: i32, seed: u32) -> u32 {
    let mut h =
        seed ^ (x as u32).wrapping_mul(0x8da6_b343) ^ (y as u32).wrapping_mul(0xd816_3841).rotate_left(13);
    h ^= h >> 16;
    h = h.wrapping_mul(0x85eb_ca6b);
    h ^= h >> 13;
    h = h.wrapping_mul(0xc2b2_ae35);
    h ^= h >> 16;
    h
}

/// The top 24 bits of a hash as a float in `[0, 1)`.
#[must_use]
pub(crate) fn unit(h: u32) -> f32 {
    (h >> 8) as f32 * (1.0 / 16_777_216.0)
}

/// A second, decorrelated hash of the same coordinates.
#[must_use]
pub(crate) fn rehash(h: u32) -> u32 {
    hash2(h as i32, 0x5bd1_e995_u32 as i32, 0x27d4_eb2f)
}

/// `t` clamped to `[0, 1]`.
#[must_use]
pub(crate) fn clamp01(t: f32) -> f32 {
    t.clamp(0.0, 1.0)
}

/// Linear blend from `a` to `b`.
#[must_use]
pub(crate) fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

/// Per-channel linear blend of two colors.
#[must_use]
pub(crate) fn mix3(a: [f32; 3], b: [f32; 3], t: f32) -> [f32; 3] {
    [lerp(a[0], b[0], t), lerp(a[1], b[1], t), lerp(a[2], b[2], t)]
}

/// A color scaled by `k`.
#[must_use]
pub(crate) fn scale3(a: [f32; 3], k: f32) -> [f32; 3] {
    [a[0] * k, a[1] * k, a[2] * k]
}

/// Hermite smoothstep of `x` between the edges `a` and `b`.
#[must_use]
pub(crate) fn smoothstep(a: f32, b: f32, x: f32) -> f32 {
    let t = clamp01((x - a) / (b - a));
    t * t * (3.0 - 2.0 * t)
}

/// The fractional part, `x - floor(x)`.
#[must_use]
pub(crate) fn fract(x: f32) -> f32 {
    x - x.floor()
}

/// A triangle wave of period 1: 0 at integers, 1 at half-integers.
#[must_use]
pub(crate) fn tri(x: f32) -> f32 {
    1.0 - (fract(x) * 2.0 - 1.0).abs()
}

/// Perlin's quintic fade, `6t^5 - 15t^4 + 10t^3`.
fn fade(t: f32) -> f32 {
    t * t * t * (t * (t * 6.0 - 15.0) + 10.0)
}

/// Splits a texture coordinate into a wrapped lattice index pair and the fraction.
fn lattice(u: f32, cells: i32) -> (i32, i32, f32) {
    let x = u * cells as f32;
    let x0 = x.floor();
    let i = x0 as i32;
    (i.rem_euclid(cells), (i + 1).rem_euclid(cells), x - x0)
}

/// Value noise in `[0, 1]`, repeating over the unit square with `cx` by `cy` cells.
#[must_use]
pub(crate) fn value(u: f32, v: f32, cx: i32, cy: i32, seed: u32) -> f32 {
    let (x0, x1, fx) = lattice(u, cx);
    let (y0, y1, fy) = lattice(v, cy);
    let a = unit(hash2(x0, y0, seed));
    let b = unit(hash2(x1, y0, seed));
    let c = unit(hash2(x0, y1, seed));
    let d = unit(hash2(x1, y1, seed));
    let sx = fade(fx);
    let sy = fade(fy);
    lerp(lerp(a, b, sx), lerp(c, d, sx), sy)
}

/// The eight lattice gradient directions of the gradient noise: the axes and the diagonals at
/// unit length.
const GRADIENTS: [(f32, f32); 8] = [
    (1.0, 0.0),
    (-1.0, 0.0),
    (0.0, 1.0),
    (0.0, -1.0),
    (0.707_106_77, 0.707_106_77),
    (-0.707_106_77, 0.707_106_77),
    (0.707_106_77, -0.707_106_77),
    (-0.707_106_77, -0.707_106_77),
];

/// Gradient noise mapped to roughly `[0, 1]` (0.5 at lattice points), repeating with `cx` by `cy`
/// cells.
#[must_use]
pub(crate) fn gradient(u: f32, v: f32, cx: i32, cy: i32, seed: u32) -> f32 {
    let (x0, x1, fx) = lattice(u, cx);
    let (y0, y1, fy) = lattice(v, cy);
    let dot = |ix: i32, iy: i32, dx: f32, dy: f32| {
        let (gx, gy) = GRADIENTS[(hash2(ix, iy, seed) >> 29) as usize];
        gx * dx + gy * dy
    };
    let a = dot(x0, y0, fx, fy);
    let b = dot(x1, y0, fx - 1.0, fy);
    let c = dot(x0, y1, fx, fy - 1.0);
    let d = dot(x1, y1, fx - 1.0, fy - 1.0);
    let sx = fade(fx);
    let sy = fade(fy);
    clamp01(lerp(lerp(a, b, sx), lerp(c, d, sx), sy) * 0.9 + 0.5)
}

/// Fractal sum of `octaves` noise octaves (lacunarity 2, amplitude `gain` per octave), normalized
/// to `[0, 1]`. `gradient_noise` picks gradient over value noise.
#[must_use]
pub(crate) fn fbm(
    u: f32,
    v: f32,
    cells: (i32, i32),
    octaves: u32,
    gain: f32,
    seed: u32,
    gradient_noise: bool,
) -> f32 {
    let mut sum = 0.0;
    let mut norm = 0.0;
    let mut amp = 1.0;
    let (mut cx, mut cy) = cells;
    for octave in 0..octaves {
        let s = seed.wrapping_add(octave.wrapping_mul(0x9e37_79b9));
        let n = if gradient_noise {
            gradient(u, v, cx, cy, s)
        } else {
            value(u, v, cx, cy, s)
        };
        sum += n * amp;
        norm += amp;
        amp *= gain;
        cx *= 2;
        cy *= 2;
    }
    sum / norm
}

/// Ridged fractal: each octave folded around its middle, so the creases are sharp ridges.
#[must_use]
pub(crate) fn ridged(u: f32, v: f32, cells: (i32, i32), octaves: u32, gain: f32, seed: u32) -> f32 {
    let mut sum = 0.0;
    let mut norm = 0.0;
    let mut amp = 1.0;
    let (mut cx, mut cy) = cells;
    for octave in 0..octaves {
        let n = gradient(u, v, cx, cy, seed.wrapping_add(octave.wrapping_mul(0x85eb_ca6b)));
        let r = 1.0 - (n * 2.0 - 1.0).abs();
        sum += r * r * amp;
        norm += amp;
        amp *= gain;
        cx *= 2;
        cy *= 2;
    }
    sum / norm
}

/// Cellular noise result: the nearest and second-nearest feature distances (in cell units) and
/// the nearest cell's hash.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Cell {
    /// Distance to the nearest feature point.
    pub f1: f32,
    /// Distance to the second-nearest feature point.
    pub f2: f32,
    /// Hash of the nearest feature point's cell.
    pub id: u32,
}

/// Cellular noise repeating over the unit square with `cells` by `cells` cells, each holding one
/// feature point jittered by up to `jitter` of the cell.
#[must_use]
pub(crate) fn cellular(u: f32, v: f32, cells: i32, jitter: f32, seed: u32) -> Cell {
    let x = u * cells as f32;
    let y = v * cells as f32;
    let ix = x.floor() as i32;
    let iy = y.floor() as i32;
    let mut f1 = f32::MAX;
    let mut f2 = f32::MAX;
    let mut id = 0;
    for dy in -1..=1 {
        for dx in -1..=1 {
            let cx = ix + dx;
            let cy = iy + dy;
            let h = hash2(cx.rem_euclid(cells), cy.rem_euclid(cells), seed);
            let px = cx as f32 + 0.5 + (unit(h) - 0.5) * jitter;
            let py = cy as f32 + 0.5 + (unit(rehash(h)) - 0.5) * jitter;
            let ddx = px - x;
            let ddy = py - y;
            let d = (ddx * ddx + ddy * ddy).sqrt();
            if d < f1 {
                f2 = f1;
                f1 = d;
                id = h;
            } else if d < f2 {
                f2 = d;
            }
        }
    }
    Cell { f1, f2, id }
}

/// A running-bond brick or tile layout.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Bond {
    /// Distance to the nearest joint, in texture units.
    pub edge: f32,
    /// Hash of the brick.
    pub id: u32,
    /// Position inside the brick, each axis 0-1.
    pub local: (f32, f32),
}

/// A running-bond layout of `cols` by `rows` bricks (`rows` even, so odd rows' half offset
/// tiles), each row shifted by `stagger` of a brick per row parity.
#[must_use]
pub(crate) fn bond(u: f32, v: f32, cols: i32, rows: i32, stagger: f32, seed: u32) -> Bond {
    let y = v * rows as f32;
    let row = y.floor() as i32;
    let offset = if row.rem_euclid(2) == 1 { stagger } else { 0.0 };
    let x = u * cols as f32 + offset;
    let col = (x.floor() as i32).rem_euclid(cols);
    let fx = fract(x);
    let fy = fract(y);
    let ex = fx.min(1.0 - fx) / cols as f32;
    let ey = fy.min(1.0 - fy) / rows as f32;
    Bond {
        edge: ex.min(ey),
        id: hash2(col, row.rem_euclid(rows), seed),
        local: (fx, fy),
    }
}

fn quantize(v: f32) -> u8 {
    (clamp01(v) * 255.0 + 0.5).floor() as u8
}

/// Wrapped box blur of a square `n` x `n` field with radius `r`, separable.
fn box_blur(field: &[f32], n: usize, r: usize) -> Vec<f32> {
    let width = (2 * r + 1) as f32;
    let mut tmp = vec![0.0; n * n];
    for y in 0..n {
        for x in 0..n {
            let mut s = 0.0;
            for k in 0..=2 * r {
                let xx = (x + n + k - r) % n;
                s += field[y * n + xx];
            }
            tmp[y * n + x] = s / width;
        }
    }
    let mut out = vec![0.0; n * n];
    for y in 0..n {
        for x in 0..n {
            let mut s = 0.0;
            for k in 0..=2 * r {
                let yy = (y + n + k - r) % n;
                s += tmp[yy * n + x];
            }
            out[y * n + x] = s / width;
        }
    }
    out
}

/// Halves a square field by 2x2 box averages.
fn half(field: &[f32], n: usize) -> Vec<f32> {
    let m = n / 2;
    let mut out = vec![0.0; m * m];
    for y in 0..m {
        for x in 0..m {
            let s = field[(2 * y) * n + 2 * x]
                + field[(2 * y) * n + 2 * x + 1]
                + field[(2 * y + 1) * n + 2 * x]
                + field[(2 * y + 1) * n + 2 * x + 1];
            out[y * m + x] = s * 0.25;
        }
    }
    out
}

/// How a surface function's height becomes the normal and cavity terms.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Relief {
    /// Surface depth of the full height range, as a fraction of the texture's width: the normal
    /// map's slope scale.
    pub depth: f32,
    /// Cavity occlusion strength: how much a texel below its neighborhood darkens.
    pub cavity: f32,
}

/// Evaluates `surface` at every texel center of a `size` x `size` grid and builds the four maps:
/// albedo and normal at `size`, ORM and height at `size / 2`.
pub(crate) fn render_set(size: usize, relief: Relief, surface: &dyn Fn(f32, f32) -> Texel) -> TextureSet {
    let n = size;
    let mut height = vec![0.0; n * n];
    let mut albedo = Vec::with_capacity(n * n * 3);
    let mut rough = vec![0.0; n * n];
    let mut metal = vec![0.0; n * n];
    let mut occl = vec![0.0; n * n];
    let inv = 1.0 / n as f32;
    for y in 0..n {
        for x in 0..n {
            let t = surface((x as f32 + 0.5) * inv, (y as f32 + 0.5) * inv);
            let i = y * n + x;
            height[i] = clamp01(t.height);
            albedo.extend_from_slice(&[
                quantize(t.albedo[0]),
                quantize(t.albedo[1]),
                quantize(t.albedo[2]),
            ]);
            rough[i] = clamp01(t.roughness);
            metal[i] = clamp01(t.metallic);
            occl[i] = clamp01(t.occlusion);
        }
    }
    // Slope per texel: the height range spans `depth` texture widths, so a one-texel step of
    // `dh` rises `dh * depth * n` texels.
    let k = relief.depth * n as f32 * 0.5;
    let mut normal = Vec::with_capacity(n * n * 3);
    for y in 0..n {
        for x in 0..n {
            let l = height[y * n + (x + n - 1) % n];
            let r = height[y * n + (x + 1) % n];
            let u = height[((y + n - 1) % n) * n + x];
            let d = height[((y + 1) % n) * n + x];
            let nx = -(r - l) * k;
            let ny = (d - u) * k;
            let len = (nx * nx + ny * ny + 1.0).sqrt();
            normal.extend_from_slice(&[
                quantize(nx / len * 0.5 + 0.5),
                quantize(ny / len * 0.5 + 0.5),
                quantize(1.0 / len * 0.5 + 0.5),
            ]);
        }
    }
    let blur = box_blur(&height, n, (n / 64).max(2));
    let ao: Vec<f32> = (0..n * n)
        .map(|i| clamp01(1.0 - relief.cavity * (blur[i] - height[i]).max(0.0) * 4.0) * occl[i])
        .collect();
    let m = n / 2;
    let (ao, rough, metal, h2) = (half(&ao, n), half(&rough, n), half(&metal, n), half(&height, n));
    let mut orm = Vec::with_capacity(m * m * 3);
    for i in 0..m * m {
        orm.extend_from_slice(&[quantize(ao[i]), quantize(rough[i]), quantize(metal[i])]);
    }
    TextureSet {
        albedo,
        normal,
        orm,
        height: h2.iter().map(|&h| quantize(h)).collect(),
        size: n,
        small: m,
    }
}

/// Encodes 8-bit rows as a PNG (`channels` 1 = grey, 3 = RGB).
///
/// The row filter is [`png::Filter::Adaptive`]. The DEFLATE stream is zlib level 9 from
/// `miniz_oxide`, not from `flate2` (ADR-15217). `flate2` picks its backend from crate features,
/// so the same pixels encode to different bytes when another crate in the build enables a
/// different backend. The starter pack is checked in, so the file bytes have to match in every
/// build.
///
/// # Errors
///
/// Returns the encoder's error text when `channels` is not 1 or 3, the buffer length does not
/// match `side`, or a PNG chunk cannot be built.
pub fn encode_png(pixels: &[u8], side: usize, channels: u8) -> Result<Vec<u8>, String> {
    if channels != 1 && channels != 3 {
        return Err(format!("png channels must be 1 or 3, got {channels}"));
    }
    encode_png_rows(pixels, side, side, channels)
}

/// Encodes 8-bit rows of any size as a PNG (`channels` 1 = grey, 3 = RGB, 4 = RGBA), with the row
/// filter and the DEFLATE stream of [`encode_png`].
///
/// # Errors
///
/// Returns the encoder's error text when `channels` is not 1, 3 or 4, the buffer length does not
/// match the size, or a PNG chunk cannot be built.
pub(crate) fn encode_png_rows(
    pixels: &[u8],
    width: usize,
    height: usize,
    channels: u8,
) -> Result<Vec<u8>, String> {
    let color = match channels {
        1 => png::ColorType::Grayscale,
        3 => png::ColorType::Rgb,
        4 => png::ColorType::Rgba,
        _ => return Err(format!("png channels must be 1, 3 or 4, got {channels}")),
    };
    let row = width
        .checked_mul(usize::from(channels))
        .ok_or("png row length overflows")?;
    let total = row.checked_mul(height).ok_or("png image length overflows")?;
    if pixels.len() != total {
        return Err(format!(
            "png pixel buffer is {} bytes, expected {total}",
            pixels.len()
        ));
    }

    // `Compression::Fast` deflates with fdeflate, never flate2. Setting the filter after it
    // keeps Adaptive: `set_compression` also writes the filter that the level implies.
    let mut fast = Vec::new();
    {
        let columns = u32::try_from(width).map_err(|e| e.to_string())?;
        let lines = u32::try_from(height).map_err(|e| e.to_string())?;
        let mut encoder = png::Encoder::new(&mut fast, columns, lines);
        encoder.set_color(color);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_compression(png::Compression::Fast);
        encoder.set_filter(png::Filter::Adaptive);
        let mut writer = encoder.write_header().map_err(|e| e.to_string())?;
        writer.write_image_data(pixels).map_err(|e| e.to_string())?;
        writer.finish().map_err(|e| e.to_string())?;
    }

    let (ihdr, idat) = png_ihdr_and_idat(&fast)?;
    let inflated = miniz_oxide::inflate::decompress_to_vec_zlib(&idat)
        .map_err(|err| format!("png idat inflate: {err}"))?;
    // fdeflate's fast path stores the rows with filter type 0 when that is smaller than its
    // compressed output. Those bytes are not the adaptive scanlines. Recompute them. The spec
    // filters and the minimum-sum choice are in `adaptive_scanlines`.
    let filtered = if adaptive_filter_bytes(&inflated, row) {
        inflated
    } else {
        adaptive_scanlines(pixels, width, usize::from(channels))
    };
    let zlib = compress_filtered_zlib9(&filtered, row)?;

    let mut out = Vec::with_capacity(8 + ihdr.len() + zlib.len() + 24);
    out.extend_from_slice(&PNG_SIGNATURE);
    out.extend_from_slice(&ihdr);
    out.extend_from_slice(&png_chunk(b"IDAT", &zlib)?);
    out.extend_from_slice(&png_chunk(b"IEND", &[])?);
    Ok(out)
}

/// PNG signature (W3C PNG, Third Edition, § 5.2).
const PNG_SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];

/// Output slice passed to miniz_oxide on each call. flate2's zlib writer starts at this
/// capacity and drains it before the next call, so a scanline-sized write splits blocks the
/// same way that writer did at level 9.
const DEFLATE_OUT: usize = 32 * 1024;

/// True when every scanline starts with a PNG filter type other than None.
///
/// `png`'s adaptive choice tries Up, Sub, Average and Paeth only, so a leading 0 means the fast
/// encoder stored the row unfiltered.
fn adaptive_filter_bytes(filtered: &[u8], row: usize) -> bool {
    let stride = row.saturating_add(1);
    !filtered.is_empty()
        && row > 0
        && filtered.len().is_multiple_of(stride)
        && filtered.chunks(stride).all(|line| (1..=4).contains(&line[0]))
}

/// Filtered scanlines, each `row + 1` bytes: the filter type, then the filtered row.
///
/// The five filters are the PNG specification. The choice is the minimum sum of absolute values
/// of the filtered bytes, reading each byte as a signed 8-bit value (PNG book, chapter 9). The
/// try order is Up, Sub, Average, Paeth, and a tie keeps the later filter, which is `png`'s
/// adaptive rule. Bytes above the first row are 0.
fn adaptive_scanlines(pixels: &[u8], width: usize, channels: usize) -> Vec<u8> {
    let row = (width * channels).max(1);
    let mut out = vec![0u8; pixels.len() / row * (row + 1)];
    let mut previous = vec![0u8; row];
    for (current, dest) in pixels.chunks_exact(row).zip(out.chunks_exact_mut(row + 1)) {
        dest[0] = choose_filter(channels, &previous, current, &mut dest[1..]);
        previous.copy_from_slice(current);
    }
    out
}

/// Writes the winning filter into `output` and returns its type byte.
fn choose_filter(bpp: usize, previous: &[u8], current: &[u8], output: &mut [u8]) -> u8 {
    let mut scratch = vec![0u8; current.len()];
    let mut best = 2u8;
    let mut best_cost = u64::MAX;
    for kind in [2u8, 1, 3, 4] {
        apply_filter(kind, bpp, previous, current, &mut scratch);
        let cost = sum_abs(&scratch);
        if cost <= best_cost {
            best_cost = cost;
            best = kind;
            output.copy_from_slice(&scratch);
            if cost == 0 {
                return best;
            }
        }
    }
    best
}

fn sum_abs(buf: &[u8]) -> u64 {
    buf.iter().fold(0u64, |sum, &byte| {
        sum.saturating_add(u64::from((byte as i8).unsigned_abs()))
    })
}

fn apply_filter(kind: u8, bpp: usize, previous: &[u8], current: &[u8], output: &mut [u8]) {
    match kind {
        1 => {
            output[..bpp].copy_from_slice(&current[..bpp]);
            for (out, (&cur, &left)) in output[bpp..]
                .iter_mut()
                .zip(current[bpp..].iter().zip(current[..current.len() - bpp].iter()))
            {
                *out = cur.wrapping_sub(left);
            }
        }
        2 => {
            for (out, (&cur, &above)) in output.iter_mut().zip(current.iter().zip(previous.iter())) {
                *out = cur.wrapping_sub(above);
            }
        }
        3 => {
            for ((out, &cur), &above) in output[..bpp]
                .iter_mut()
                .zip(current[..bpp].iter())
                .zip(previous[..bpp].iter())
            {
                *out = cur.wrapping_sub(above / 2);
            }
            for i in bpp..current.len() {
                let avg = (u16::from(current[i - bpp]) + u16::from(previous[i])) / 2;
                // `avg` is at most 255: it is the floor-average of two bytes.
                output[i] = current[i].wrapping_sub(avg as u8);
            }
        }
        _ => {
            for ((out, &cur), &above) in output[..bpp]
                .iter_mut()
                .zip(current[..bpp].iter())
                .zip(previous[..bpp].iter())
            {
                *out = cur.wrapping_sub(paeth(0, above, 0));
            }
            for i in bpp..current.len() {
                let predicted = paeth(current[i - bpp], previous[i], previous[i - bpp]);
                output[i] = current[i].wrapping_sub(predicted);
            }
        }
    }
}

/// Paeth predictor (W3C PNG, Third Edition, § 9.4). `a` is left, `b` is above, `c` is above-left.
fn paeth(a: u8, b: u8, c: u8) -> u8 {
    let (a, b, c) = (i16::from(a), i16::from(b), i16::from(c));
    let p = a + b - c;
    let pa = (p - a).abs();
    let pb = (p - b).abs();
    let pc = (p - c).abs();
    if pa <= pb && pa <= pc {
        a as u8
    } else if pb <= pc {
        b as u8
    } else {
        c as u8
    }
}

/// One IDAT payload: the filtered scanlines, compressed as a zlib stream at level 9.
///
/// Each scanline is fed as the filter-type byte and then the filtered row, with no flush until
/// the end. That is the write pattern `png` uses for `DeflateCompression::Level`.
fn compress_filtered_zlib9(filtered: &[u8], row: usize) -> Result<Vec<u8>, String> {
    let stride = row.checked_add(1).ok_or("png scanline length overflows")?;
    if row == 0 || !filtered.len().is_multiple_of(stride) {
        return Err("png filtered scanlines have a bad length".into());
    }
    let mut compressor = Box::<miniz_oxide::deflate::core::CompressorOxide>::default();
    compressor.set_format_and_level(miniz_oxide::DataFormat::Zlib, 9);
    let mut output = Vec::new();
    for line in filtered.chunks(stride) {
        deflate_into(
            &mut compressor,
            &line[..1],
            miniz_oxide::MZFlush::None,
            &mut output,
        )?;
        deflate_into(
            &mut compressor,
            &line[1..],
            miniz_oxide::MZFlush::None,
            &mut output,
        )?;
    }
    deflate_into(&mut compressor, &[], miniz_oxide::MZFlush::Finish, &mut output)?;
    Ok(output)
}

fn deflate_into(
    compressor: &mut miniz_oxide::deflate::core::CompressorOxide,
    mut input: &[u8],
    flush: miniz_oxide::MZFlush,
    output: &mut Vec<u8>,
) -> Result<(), String> {
    let mut buf = [0u8; DEFLATE_OUT];
    for _ in 0..1_000_000 {
        let res = miniz_oxide::deflate::stream::deflate(compressor, input, &mut buf, flush);
        match res.status.map_err(|err| format!("png deflate: {err:?}"))? {
            miniz_oxide::MZStatus::Ok | miniz_oxide::MZStatus::StreamEnd => {}
            miniz_oxide::MZStatus::NeedDict => {
                return Err("png deflate asked for a dictionary".into());
            }
        }
        if res.bytes_consumed > input.len() {
            return Err("png deflate consumed past the input".into());
        }
        output.extend_from_slice(&buf[..res.bytes_written]);
        input = &input[res.bytes_consumed..];
        let finished = input.is_empty() && (flush != miniz_oxide::MZFlush::Finish || res.bytes_written == 0);
        if finished {
            return Ok(());
        }
        if res.bytes_consumed == 0 && res.bytes_written == 0 {
            return Err("png deflate made no progress".into());
        }
    }
    Err("png deflate did not finish".into())
}

/// Copies the IHDR chunk and concatenates every IDAT payload.
///
/// The file `png` just wrote has a signature, one IHDR, one or more IDAT chunks and IEND.
/// Any other chunk is an error: rebuilding would drop it.
fn png_ihdr_and_idat(bytes: &[u8]) -> Result<(Vec<u8>, Vec<u8>), String> {
    if bytes.len() < PNG_SIGNATURE.len() || bytes[..PNG_SIGNATURE.len()] != PNG_SIGNATURE {
        return Err("png signature missing".into());
    }
    let mut index = PNG_SIGNATURE.len();
    let mut ihdr = None;
    let mut idat = Vec::new();
    let mut saw_iend = false;
    while index < bytes.len() {
        if bytes.len() - index < 12 {
            return Err("png chunk truncated".into());
        }
        let mut len_bytes = [0u8; 4];
        len_bytes.copy_from_slice(&bytes[index..index + 4]);
        let len = usize::try_from(u32::from_be_bytes(len_bytes)).map_err(|e| e.to_string())?;
        let end = index
            .checked_add(12)
            .and_then(|n| n.checked_add(len))
            .ok_or("png chunk length overflows")?;
        if end > bytes.len() {
            return Err("png chunk truncated".into());
        }
        let kind = &bytes[index + 4..index + 8];
        let data = &bytes[index + 8..index + 8 + len];
        let mut hasher = crc32fast::Hasher::new();
        hasher.update(kind);
        hasher.update(data);
        let mut crc_bytes = [0u8; 4];
        crc_bytes.copy_from_slice(&bytes[index + 8 + len..end]);
        if hasher.finalize() != u32::from_be_bytes(crc_bytes) {
            return Err("png chunk crc mismatch".into());
        }
        match kind {
            b"IHDR" if ihdr.is_none() => ihdr = Some(bytes[index..end].to_vec()),
            b"IHDR" => return Err("png has two IHDR chunks".into()),
            b"IDAT" => idat.extend_from_slice(data),
            b"IEND" => saw_iend = true,
            _ => {
                return Err(format!("unexpected png chunk {}", String::from_utf8_lossy(kind)));
            }
        }
        index = end;
        if saw_iend {
            break;
        }
    }
    if !saw_iend {
        return Err("png missing IEND".into());
    }
    if idat.is_empty() {
        return Err("png missing IDAT".into());
    }
    Ok((ihdr.ok_or("png missing IHDR")?, idat))
}

/// One PNG chunk: length, type, data, CRC-32 of type and data (W3C PNG, Third Edition, § 5.3).
fn png_chunk(kind: &[u8; 4], data: &[u8]) -> Result<Vec<u8>, String> {
    let len = u32::try_from(data.len()).map_err(|_| "png chunk exceeds 4 GiB".to_string())?;
    let mut out = Vec::with_capacity(12 + data.len());
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    let mut hasher = crc32fast::Hasher::new();
    hasher.update(kind);
    hasher.update(data);
    out.extend_from_slice(&hasher.finalize().to_be_bytes());
    Ok(out)
}

/// Decodes a PNG to its 8-bit pixel bytes, width and height.
///
/// # Errors
///
/// Returns the decoder's error text.
pub fn decode_png(bytes: &[u8]) -> Result<(Vec<u8>, u32, u32), String> {
    let decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    let mut reader = decoder.read_info().map_err(|e| e.to_string())?;
    let size = reader.output_buffer_size().ok_or("png output size overflows")?;
    let mut buf = vec![0; size];
    let info = reader.next_frame(&mut buf).map_err(|e| e.to_string())?;
    buf.truncate(info.buffer_size());
    Ok((buf, info.width, info.height))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn noise_tiles_across_the_unit_square() {
        for i in 0..16 {
            let v = i as f32 / 16.0;
            assert!((value(0.0, v, 4, 4, 7) - value(1.0, v, 4, 4, 7)).abs() < 1e-6);
            assert!((gradient(0.0, v, 4, 4, 7) - gradient(1.0, v, 4, 4, 7)).abs() < 1e-6);
            let a = cellular(0.0, v, 6, 0.9, 3);
            let b = cellular(1.0, v, 6, 0.9, 3);
            assert!((a.f1 - b.f1).abs() < 1e-4);
        }
    }

    #[test]
    fn noise_stays_in_range() {
        for i in 0..64 {
            for j in 0..64 {
                let (u, v) = (i as f32 / 64.0, j as f32 / 64.0);
                let f = fbm(u, v, (3, 3), 5, 0.5, 11, true);
                assert!((0.0..=1.0).contains(&f));
                let r = ridged(u, v, (2, 2), 4, 0.5, 5);
                assert!((0.0..=1.0).contains(&r));
            }
        }
    }

    #[test]
    fn png_round_trips() {
        let pixels: Vec<u8> = (0..16 * 16 * 3).map(|i| (i % 251) as u8).collect();
        let bytes = encode_png(&pixels, 16, 3).expect("encode");
        let again = encode_png(&pixels, 16, 3).expect("encode again");
        assert_eq!(bytes, again);
        let (back, w, h) = decode_png(&bytes).expect("decode");
        assert_eq!((w, h), (16, 16));
        assert_eq!(back, pixels);
    }

    #[test]
    fn adaptive_filter_matches_png() {
        // `Compression::High` always writes adaptive scanlines. Inflating the IDAT drops the
        // deflate backend, so this is only the row filter. The fast path stores filter type 0
        // when that is smaller, and `encode_png` recomputes these scanlines in that case.
        let side = 24usize;
        let pixels: Vec<u8> = (0..side * side * 3).map(|i| ((i * 13 + 7) % 251) as u8).collect();
        let mut encoded = Vec::new();
        let mut encoder = png::Encoder::new(&mut encoded, side as u32, side as u32);
        encoder.set_color(png::ColorType::Rgb);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_compression(png::Compression::High);
        encoder.set_filter(png::Filter::Adaptive);
        let mut writer = encoder.write_header().expect("header");
        writer.write_image_data(&pixels).expect("pixels");
        writer.finish().expect("finish");
        let (_, idat) = png_ihdr_and_idat(&encoded).expect("chunks");
        let inflated = miniz_oxide::inflate::decompress_to_vec_zlib(&idat).expect("inflate");
        let mine = adaptive_scanlines(&pixels, side, 3);
        assert_eq!(inflated.len(), mine.len(), "scanline length");
        if let Some((i, (png_b, our_b))) = inflated
            .iter()
            .zip(mine.iter())
            .enumerate()
            .find(|(_, (a, b))| a != b)
        {
            let stride = side * 3 + 1;
            panic!(
                "scanline mismatch at {i} (row {}): png {png_b:#04x} ours {our_b:#04x}",
                i / stride
            );
        }
    }

    #[test]
    fn grey_png_round_trips() {
        let pixels: Vec<u8> = (0..8 * 8).map(|i| (i * 3) as u8).collect();
        let bytes = encode_png(&pixels, 8, 1).expect("encode");
        let (back, w, h) = decode_png(&bytes).expect("decode");
        assert_eq!((w, h), (8, 8));
        assert_eq!(back, pixels);
    }
}
