// SPDX-License-Identifier: MPL-2.0
//! PNG, JPEG and base64 encoding of captured images, and the area-average downscale of
//! screenshot replies.

use regia_render::CapturedImage;

/// Encodes `image` as PNG and returns it base64-encoded (standard alphabet, padded; RFC 4648 § 4).
///
/// The PNG is streamed into a buffer of [`regia_render::screenshot::ENCODE_BUFFERS`] (given back
/// here) and the text is built in one of [`regia_render::screenshot::REPLY_BUFFERS`], which the
/// server takes back once the reply is sent (ADR-8848): same-size screenshots after the first
/// allocate nothing image-sized.
pub fn png_base64(image: &CapturedImage) -> Result<String, String> {
    use regia_render::screenshot::{ENCODE_BUFFERS, REPLY_BUFFERS};
    let _span = tracing::debug_span!("png_base64").entered();
    let mut png = ENCODE_BUFFERS.take(0);
    if let Err(error) = png_stream_into(image, &mut png) {
        ENCODE_BUFFERS.give(png);
        return Err(error);
    }
    let mut text = REPLY_BUFFERS.take(png.len().div_ceil(3) * 4);
    base64_into(&png, &mut text);
    ENCODE_BUFFERS.give(png);
    // The alphabet and padding are ASCII.
    String::from_utf8(text).map_err(|e| e.to_string())
}

/// The IDAT chunk size of streamed PNGs: the encoder's one buffer, independent of the image.
const PNG_STREAM_CHUNK: usize = 64 * 1024;

/// Appends `image` to `out` as an RGBA8 PNG, streaming the compressed rows in
/// [`PNG_STREAM_CHUNK`]-byte IDAT chunks (no image-sized intermediate).
fn png_stream_into(image: &CapturedImage, out: &mut Vec<u8>) -> Result<(), String> {
    let mut encoder = png::Encoder::new(&mut *out, image.width, image.height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header().map_err(|e| e.to_string())?;
    let mut stream = writer
        .stream_writer_with_size(PNG_STREAM_CHUNK)
        .map_err(|e| e.to_string())?;
    std::io::Write::write_all(&mut stream, &image.rgba).map_err(|e| e.to_string())?;
    stream.finish().map_err(|e| e.to_string())?;
    writer.finish().map_err(|e| e.to_string())
}

/// Encodes `image` as an RGBA8 PNG.
pub fn png_bytes(image: &CapturedImage) -> Result<Vec<u8>, String> {
    let mut png_bytes = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut png_bytes, image.width, image.height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().map_err(|e| e.to_string())?;
        writer.write_image_data(&image.rgba).map_err(|e| e.to_string())?;
    }
    Ok(png_bytes)
}

const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Standard base64 with padding.
pub fn base64(data: &[u8]) -> String {
    let mut out = Vec::new();
    base64_into(data, &mut out);
    // The alphabet and padding are ASCII, so the bytes are UTF-8.
    String::from_utf8(out).unwrap_or_default()
}

/// Appends standard padded base64 of `data` to `out` (ASCII bytes).
fn base64_into(data: &[u8], out: &mut Vec<u8>) {
    out.reserve(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b = [
            chunk[0],
            chunk.get(1).copied().unwrap_or(0),
            chunk.get(2).copied().unwrap_or(0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(ALPHABET[((n >> (18 - 6 * i)) & 63) as usize]);
            } else {
                out.push(b'=');
            }
        }
    }
}

/// Decodes standard base64 with optional padding (RFC 4648 § 4). Whitespace is ignored.
pub fn base64_decode(text: &str) -> Result<Vec<u8>, String> {
    let value = |c: u8| -> Option<u32> {
        Some(match c {
            b'A'..=b'Z' => u32::from(c - b'A'),
            b'a'..=b'z' => u32::from(c - b'a') + 26,
            b'0'..=b'9' => u32::from(c - b'0') + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        })
    };
    let bytes: Vec<u8> = text
        .as_bytes()
        .iter()
        .copied()
        .filter(|b| !b.is_ascii_whitespace() && *b != b'=')
        .collect();
    let mut out = Vec::with_capacity(bytes.len() * 3 / 4);
    for chunk in bytes.chunks(4) {
        if chunk.len() == 1 {
            return Err("truncated base64".into());
        }
        let mut n: u32 = 0;
        for (i, c) in chunk.iter().enumerate() {
            let v = value(*c).ok_or_else(|| format!("invalid base64 character {}", *c as char))?;
            n |= v << (18 - 6 * i);
        }
        out.push((n >> 16) as u8);
        if chunk.len() > 2 {
            out.push((n >> 8) as u8);
        }
        if chunk.len() > 3 {
            out.push(n as u8);
        }
    }
    Ok(out)
}

/// Largest image side the agent accepts from a caller (the same bound as offscreen screenshots).
pub const MAX_INPUT_SIDE: u32 = 4096;

/// Decodes a PNG into RGBA8 (palettes expanded, 16-bit reduced to 8-bit, gray and RGB converted with an opaque alpha),
/// but refuses an image whose header width or height is outside `1..=max_side` before any pixel buffer is allocated.
/// The returned buffer is always exactly `width * height * 4` bytes.
pub fn decode_png_rgba_within(bytes: &[u8], max_side: u32) -> Result<regia_render::CapturedImage, String> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().map_err(|e| e.to_string())?;
    let (w, h) = (reader.info().width, reader.info().height);
    if w == 0 || h == 0 || w > max_side || h > max_side {
        return Err(format!("png is {w}x{h}; each side must be 1..={max_side}"));
    }
    let size = reader.output_buffer_size().ok_or("png: no output buffer")?;
    let mut buf = vec![0; size];
    let info = reader.next_frame(&mut buf).map_err(|e| e.to_string())?;
    if info.bit_depth != png::BitDepth::Eight {
        return Err(format!("png: unsupported bit depth {:?}", info.bit_depth));
    }
    let samples = info.color_type.samples();
    let pixels = info.width as usize * info.height as usize;
    let src = buf
        .get(..info.buffer_size())
        .filter(|s| s.len() == pixels * samples)
        .ok_or("png: decoded buffer has an unexpected size")?;
    let mut rgba = Vec::with_capacity(pixels * 4);
    match info.color_type {
        png::ColorType::Rgba => rgba.extend_from_slice(src),
        png::ColorType::Rgb => {
            for p in src.as_chunks::<3>().0 {
                rgba.extend_from_slice(&[p[0], p[1], p[2], 255]);
            }
        }
        png::ColorType::Grayscale => {
            for &g in src {
                rgba.extend_from_slice(&[g, g, g, 255]);
            }
        }
        png::ColorType::GrayscaleAlpha => {
            for p in src.as_chunks::<2>().0 {
                rgba.extend_from_slice(&[p[0], p[0], p[0], p[1]]);
            }
        }
        png::ColorType::Indexed => return Err("png: palette was not expanded".into()),
    }
    Ok(regia_render::CapturedImage {
        width: info.width,
        height: info.height,
        rgba,
    })
}

/// Lays images side by side (top-aligned) into one strip, padding with opaque black.
pub fn compose_strip(images: &[regia_render::CapturedImage]) -> Result<regia_render::CapturedImage, String> {
    if images.is_empty() {
        return Err("no images".into());
    }
    let width = images
        .iter()
        .try_fold(0u32, |sum, i| sum.checked_add(i.width))
        .ok_or("the strip is too wide")?;
    let height = images.iter().map(|i| i.height).max().unwrap_or(0);
    let len = (width as usize)
        .checked_mul(height as usize)
        .and_then(|n| n.checked_mul(4))
        .ok_or("the strip is too large")?;
    if images.iter().any(|i| {
        i.rgba.len()
            < (i.width as usize)
                .saturating_mul(i.height as usize)
                .saturating_mul(4)
    }) {
        return Err("an image has fewer bytes than its size".into());
    }
    let mut rgba = vec![0u8; len];
    // Opaque black background.
    for px in rgba.as_chunks_mut::<4>().0 {
        px[3] = 255;
    }
    let mut x = 0usize;
    for image in images {
        for y in 0..image.height as usize {
            let src = y * image.width as usize * 4;
            let dst = y * width as usize * 4 + x * 4;
            rgba[dst..dst + image.width as usize * 4]
                .copy_from_slice(&image.rgba[src..src + image.width as usize * 4]);
        }
        x += image.width as usize;
    }
    Ok(regia_render::CapturedImage { width, height, rgba })
}

/// Quality of JPEG screenshot replies on the IJG 1..=100 scale. At 85 the 4:2:0 baseline encoder
/// keeps UI text and hard edges legible to a vision model while a lit frame shrinks to a fraction of
/// its PNG size (ADR-16282).
pub const JPEG_QUALITY: u8 = 85;

/// Smallest `max_width` a screenshot accepts: below it UI text is no longer readable.
pub const MAX_WIDTH_MIN: u32 = 64;

/// Largest `max_width` a screenshot accepts (the largest capture side).
pub const MAX_WIDTH_MAX: u32 = MAX_INPUT_SIDE;

/// The encoding of an image in a reply.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ImageFormat {
    /// Lossless RGBA8 PNG (the default).
    #[default]
    Png,
    /// Baseline JPEG at [`JPEG_QUALITY`], RGB only (alpha dropped).
    Jpeg,
}

impl ImageFormat {
    /// Parses the `format` parameter value (`"png"` or `"jpeg"`; `"jpg"` is accepted for `"jpeg"`).
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "png" => Some(Self::Png),
            "jpeg" | "jpg" => Some(Self::Jpeg),
            _ => None,
        }
    }

    /// The MIME type of the encoded bytes.
    pub fn mime(self) -> &'static str {
        match self {
            Self::Png => "image/png",
            Self::Jpeg => "image/jpeg",
        }
    }

    /// The reply key that carries the base64 bytes (`png_base64` or `jpeg_base64`).
    pub fn base64_key(self) -> &'static str {
        match self {
            Self::Png => "png_base64",
            Self::Jpeg => "jpeg_base64",
        }
    }
}

/// How a capture is encoded into a reply: the format and an optional largest width.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ReplyEncoding {
    /// The output format.
    pub format: ImageFormat,
    /// Images wider than this are downscaled to it (aspect kept); narrower ones are left alone.
    pub max_width: Option<u32>,
}

/// An image encoded for a reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedImage {
    /// Width of the encoded image.
    pub width: u32,
    /// Height of the encoded image.
    pub height: u32,
    /// The encoded bytes, base64 (standard alphabet, padded).
    pub base64: String,
    /// The captured size when the image was downscaled.
    pub scaled_from: Option<(u32, u32)>,
}

impl ReplyEncoding {
    /// Encodes `image`, downscaling it first when it is wider than `max_width`.
    ///
    /// # Errors
    /// An RGBA buffer that does not match its size, or an encoder failure.
    pub fn encode(&self, image: &CapturedImage) -> Result<EncodedImage, String> {
        let _span = tracing::debug_span!("reply_encode").entered();
        let scaled = match self.max_width {
            Some(max) if image.width > max => Some(downscale_to_width(image, max)?),
            _ => None,
        };
        let shown = scaled.as_ref().unwrap_or(image);
        let base64 = match self.format {
            ImageFormat::Png => png_base64(shown)?,
            ImageFormat::Jpeg => base64(&jpeg_bytes(shown, JPEG_QUALITY)?),
        };
        Ok(EncodedImage {
            width: shown.width,
            height: shown.height,
            base64,
            scaled_from: scaled.as_ref().map(|_| (image.width, image.height)),
        })
    }
}

/// The byte length an RGBA8 image of `image`'s size must have, or an error when it differs.
fn checked_rgba_len(image: &CapturedImage) -> Result<usize, String> {
    let len = (image.width as usize)
        .checked_mul(image.height as usize)
        .and_then(|n| n.checked_mul(4))
        .ok_or("the image is too large")?;
    if image.width == 0 || image.height == 0 || image.rgba.len() != len {
        return Err(format!(
            "a {}x{} image needs {len} RGBA bytes, has {}",
            image.width,
            image.height,
            image.rgba.len()
        ));
    }
    Ok(len)
}

/// Encodes `image` as a baseline JPEG at `quality` (1..=100). Alpha is dropped: captures are
/// opaque, and JPEG has no alpha channel. The encoder is [`crate::jpeg`], a self-contained
/// baseline encoder, so the runtime tree stays free of the pipeline-only `image` crate.
///
/// # Errors
/// An RGBA buffer that does not match its size, or an encoder failure.
pub fn jpeg_bytes(image: &CapturedImage, quality: u8) -> Result<Vec<u8>, String> {
    let len = checked_rgba_len(image)?;
    let mut rgb = Vec::with_capacity(len / 4 * 3);
    for px in image.rgba.as_chunks::<4>().0 {
        rgb.extend_from_slice(&px[..3]);
    }
    crate::jpeg::encode_rgb(&rgb, image.width, image.height, quality)
}

/// The size `width x height` takes when scaled to `new_width` with its aspect kept: the height is
/// rounded to the nearest pixel and is at least 1.
pub fn scaled_size(width: u32, height: u32, new_width: u32) -> (u32, u32) {
    let h = (u64::from(height) * u64::from(new_width) + u64::from(width) / 2) / u64::from(width.max(1));
    (new_width, u32::try_from(h).unwrap_or(u32::MAX).max(1))
}

/// For each of `dst` output samples over `src` input samples, the first input index and the
/// normalized weights of the inputs it covers: an area-average (box) filter, so each output is the
/// mean of the input span `[i * src / dst, (i + 1) * src / dst)` with partial edge samples weighted
/// by their covered fraction.
fn box_taps(src: u32, dst: u32) -> Vec<(usize, Vec<f32>)> {
    let scale = f64::from(src) / f64::from(dst);
    (0..dst)
        .map(|i| {
            let a = f64::from(i) * scale;
            let b = (f64::from(i) + 1.0) * scale;
            let first = a.floor() as usize;
            let last = (b.ceil() as usize).min(src as usize).max(first + 1);
            let weights = (first..last)
                .map(|j| {
                    let covered = (b.min(j as f64 + 1.0) - a.max(j as f64)).max(0.0);
                    (covered / scale) as f32
                })
                .collect();
            (first, weights)
        })
        .collect()
}

/// Downscales `image` to `new_width` with its aspect kept ([`scaled_size`]), area-averaging every
/// channel ([`box_taps`] in both directions). Never upscales: an image no wider than `new_width`
/// comes back unchanged.
///
/// Rows are reduced one output row at a time into a single source-width accumulator, so the
/// working memory is one row, not a second image.
///
/// # Errors
/// An RGBA buffer that does not match its size, or `new_width` of 0.
pub fn downscale_to_width(image: &CapturedImage, new_width: u32) -> Result<CapturedImage, String> {
    checked_rgba_len(image)?;
    if new_width == 0 {
        return Err("the target width must be at least 1".into());
    }
    if image.width <= new_width {
        return Ok(image.clone());
    }
    let _span = tracing::debug_span!("downscale_to_width").entered();
    let (w, h) = scaled_size(image.width, image.height, new_width);
    let columns = box_taps(image.width, w);
    let rows = box_taps(image.height, h);
    let src_w = image.width as usize;
    let mut row = vec![0f32; src_w * 4];
    let mut rgba = Vec::with_capacity(w as usize * h as usize * 4);
    for (first_row, row_weights) in &rows {
        row.fill(0.0);
        for (k, weight) in row_weights.iter().enumerate() {
            let start = (first_row + k) * src_w * 4;
            let src = &image.rgba[start..start + src_w * 4];
            for (acc, &v) in row.iter_mut().zip(src) {
                *acc += weight * f32::from(v);
            }
        }
        for (first_col, col_weights) in &columns {
            let mut px = [0f32; 4];
            for (k, weight) in col_weights.iter().enumerate() {
                let at = (first_col + k) * 4;
                for (c, value) in px.iter_mut().enumerate() {
                    *value += weight * row[at + c];
                }
            }
            rgba.extend(px.map(|v| (v + 0.5).clamp(0.0, 255.0) as u8));
        }
    }
    Ok(CapturedImage {
        width: w,
        height: h,
        rgba,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oversized_png_is_refused_before_allocation() {
        // The header check refuses a side over the bound before any pixel buffer exists.
        let ok = regia_render::CapturedImage {
            width: 2,
            height: 2,
            rgba: vec![255; 16],
        };
        let bytes = base64_decode(&png_base64(&ok).expect("encodes")).expect("decodes");
        assert!(decode_png_rgba_within(&bytes, MAX_INPUT_SIDE).is_ok());
        let err = decode_png_rgba_within(&bytes, 1).expect_err("2 > 1");
        assert!(err.contains("1..=1"), "{err}");
    }

    /// Encodes a PNG of the given color type and depth from raw sample bytes.
    fn encode(color: png::ColorType, depth: png::BitDepth, w: u32, h: u32, data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut out, w, h);
            enc.set_color(color);
            enc.set_depth(depth);
            let mut writer = enc.write_header().expect("header");
            writer.write_image_data(data).expect("data");
        }
        out
    }

    #[test]
    fn non_rgba_pngs_decode_to_a_full_rgba_buffer() {
        use png::{BitDepth, ColorType};
        let gray = encode(ColorType::Grayscale, BitDepth::Eight, 2, 1, &[10, 200]);
        let img = decode_png_rgba_within(&gray, MAX_INPUT_SIDE).expect("gray");
        assert_eq!(img.rgba, vec![10, 10, 10, 255, 200, 200, 200, 255]);
        let one = encode(ColorType::Grayscale, BitDepth::Eight, 1, 1, &[7]);
        assert_eq!(
            decode_png_rgba_within(&one, MAX_INPUT_SIDE)
                .expect("1x1")
                .rgba
                .len(),
            4
        );
        let rgb = encode(ColorType::Rgb, BitDepth::Eight, 2, 1, &[1, 2, 3, 4, 5, 6]);
        let img = decode_png_rgba_within(&rgb, MAX_INPUT_SIDE).expect("rgb");
        assert_eq!(img.rgba, vec![1, 2, 3, 255, 4, 5, 6, 255]);
        let ga = encode(ColorType::GrayscaleAlpha, BitDepth::Eight, 1, 1, &[9, 128]);
        let img = decode_png_rgba_within(&ga, MAX_INPUT_SIDE).expect("ga");
        assert_eq!(img.rgba, vec![9, 9, 9, 128]);
        let sixteen = encode(
            ColorType::Rgba,
            BitDepth::Sixteen,
            1,
            1,
            &[255, 0, 0, 0, 0, 0, 255, 255],
        );
        let img = decode_png_rgba_within(&sixteen, MAX_INPUT_SIDE).expect("16-bit");
        assert_eq!(img.rgba.len(), 4);
        let one_bit = encode(ColorType::Grayscale, BitDepth::One, 8, 1, &[0b1010_0000]);
        let img = decode_png_rgba_within(&one_bit, MAX_INPUT_SIDE).expect("1-bit");
        assert_eq!(img.rgba.len(), 32);
    }

    #[test]
    fn non_rgba_pngs_decode_to_full_rgba() {
        let rgb: Vec<u8> = (0..12).collect();
        let bytes = encode(png::ColorType::Rgb, png::BitDepth::Eight, 2, 2, &rgb);
        let img = decode_png_rgba_within(&bytes, MAX_INPUT_SIDE).expect("rgb decodes");
        assert_eq!(img.rgba.len(), 16);
        assert_eq!(&img.rgba[..8], &[0, 1, 2, 255, 3, 4, 5, 255]);

        let gray = [10u8, 20, 30, 40];
        let bytes = encode(png::ColorType::Grayscale, png::BitDepth::Eight, 2, 2, &gray);
        let img = decode_png_rgba_within(&bytes, MAX_INPUT_SIDE).expect("gray decodes");
        assert_eq!(&img.rgba[4..8], &[20, 20, 20, 255]);

        let bytes = encode(
            png::ColorType::GrayscaleAlpha,
            png::BitDepth::Eight,
            1,
            1,
            &[7, 9],
        );
        let img = decode_png_rgba_within(&bytes, MAX_INPUT_SIDE).expect("gray-alpha decodes");
        assert_eq!(img.rgba, vec![7, 7, 7, 9]);

        // 16-bit RGBA: 8 bytes per pixel in, 4 out.
        let wide = [0x12u8, 0x34, 0x56, 0x78, 0x9a, 0xbc, 0xde, 0xf0];
        let bytes = encode(png::ColorType::Rgba, png::BitDepth::Sixteen, 1, 1, &wide);
        let img = decode_png_rgba_within(&bytes, MAX_INPUT_SIDE).expect("16-bit decodes");
        assert_eq!(img.rgba, vec![0x12, 0x56, 0x9a, 0xde]);
    }

    #[test]
    fn rfc4648_vectors() {
        for (input, expected) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(base64(input.as_bytes()), expected);
        }
    }

    #[test]
    fn base64_round_trips() {
        for size in [0usize, 1, 2, 3, 7, 31, 255] {
            let data: Vec<u8> = (0..size).map(|i| (i * 37 % 251) as u8).collect();
            let encoded = base64(&data);
            assert_eq!(base64_decode(&encoded).expect("decodes"), data, "size {size}");
        }
        // Whitespace and no padding decode too.
        assert_eq!(base64_decode("Zm9v\nYmFy").expect("decodes"), b"foobar");
        assert!(base64_decode("Zm9vY").is_err(), "truncated");
        assert!(base64_decode("!!!!").is_err(), "invalid characters");
    }

    #[test]
    fn png_has_signature() {
        let img = CapturedImage {
            width: 2,
            height: 1,
            rgba: vec![255, 0, 0, 255, 0, 255, 0, 255],
        };
        let b64 = png_base64(&img).expect("encodes");
        assert!(b64.starts_with("iVBORw0KGgo"), "PNG signature in base64: {b64}");
    }

    #[test]
    fn png_round_trips_through_base64() {
        let img = CapturedImage {
            width: 3,
            height: 2,
            rgba: vec![
                10, 20, 30, 255, 40, 50, 60, 255, 70, 80, 90, 255, 100, 110, 120, 255, 130, 140, 150, 255,
                160, 170, 180, 255,
            ],
        };
        let b64 = png_base64(&img).expect("encodes");
        let decoded =
            decode_png_rgba_within(&base64_decode(&b64).expect("decodes"), MAX_INPUT_SIDE).expect("decodes");
        assert_eq!(decoded, img);
    }

    #[test]
    fn strips_are_laid_out_horizontally() {
        let a = CapturedImage {
            width: 2,
            height: 2,
            rgba: [255, 0, 0, 255].repeat(4),
        };
        let b = CapturedImage {
            width: 1,
            height: 1,
            rgba: vec![0, 255, 0, 255],
        };
        let strip = compose_strip(&[a.clone(), b.clone()]).expect("composes");
        assert_eq!(strip.width, 3);
        assert_eq!(strip.height, 2);
        // (0,0) red, (2,0) green, (2,1) black padding.
        let at = |x: usize, y: usize| -> [u8; 4] {
            let i = (y * 3 + x) * 4;
            [
                strip.rgba[i],
                strip.rgba[i + 1],
                strip.rgba[i + 2],
                strip.rgba[i + 3],
            ]
        };
        assert_eq!(at(0, 0), [255, 0, 0, 255]);
        assert_eq!(at(2, 0), [0, 255, 0, 255]);
        assert_eq!(at(2, 1), [0, 0, 0, 255], "padded with opaque black");
        assert!(compose_strip(&[]).is_err());
    }

    #[test]
    fn rgb_and_gray_pngs_decode_to_rgba() {
        // A caller's PNG need not be RGBA; the result always is (callers index 4 bytes a pixel).
        for (color, samples, expected) in [
            (png::ColorType::Rgb, vec![10u8, 20, 30], [10u8, 20, 30, 255]),
            (png::ColorType::Grayscale, vec![77], [77, 77, 77, 255]),
            (png::ColorType::GrayscaleAlpha, vec![5, 9], [5, 5, 5, 9]),
        ] {
            let mut bytes = Vec::new();
            {
                let mut encoder = png::Encoder::new(&mut bytes, 1, 1);
                encoder.set_color(color);
                encoder.set_depth(png::BitDepth::Eight);
                let mut writer = encoder.write_header().expect("header");
                writer.write_image_data(&samples).expect("pixels");
            }
            let decoded = decode_png_rgba_within(&bytes, MAX_INPUT_SIDE).expect("decodes");
            assert_eq!(decoded.rgba, expected, "{color:?}");
        }
    }

    /// A `w x h` gradient with structure in both directions (opaque).
    fn gradient(w: u32, h: u32) -> CapturedImage {
        let mut rgba = Vec::with_capacity(w as usize * h as usize * 4);
        for y in 0..h {
            for x in 0..w {
                rgba.extend_from_slice(&[
                    (x * 255 / w.max(1)) as u8,
                    (y * 255 / h.max(1)) as u8,
                    ((x + y) * 255 / (w + h)) as u8,
                    255,
                ]);
            }
        }
        CapturedImage {
            width: w,
            height: h,
            rgba,
        }
    }

    #[test]
    fn downscale_keeps_the_aspect_and_never_upscales() {
        for ((w, h), max, expected) in [
            ((1920, 1080), 1024, (1024, 576)),
            ((1280, 720), 64, (64, 36)),
            ((1000, 333), 64, (64, 21)),
            ((4096, 1), 64, (64, 1)),
            ((333, 1000), 100, (100, 300)),
        ] {
            let out = downscale_to_width(&gradient(w, h), max).expect("scales");
            assert_eq!((out.width, out.height), expected, "{w}x{h} -> {max}");
            assert_eq!(out.rgba.len(), expected.0 as usize * expected.1 as usize * 4);
        }
        let small = gradient(50, 20);
        assert_eq!(
            downscale_to_width(&small, 64).expect("no-op"),
            small,
            "narrower images are left alone"
        );
        assert_eq!(
            downscale_to_width(&small, 50).expect("no-op"),
            small,
            "equal width is left alone"
        );
    }

    #[test]
    fn box_filter_averages_areas() {
        // Exact 2:1: each output is the mean of a 2x2 block.
        let img = CapturedImage {
            width: 4,
            height: 2,
            rgba: [
                0u8, 100, 200, 255, 50, 150, 250, 255, 10, 10, 10, 255, 30, 30, 30, 255,
            ]
            .repeat(2),
        };
        let out = downscale_to_width(&img, 2).expect("scales");
        assert_eq!((out.width, out.height), (2, 1));
        assert_eq!(out.rgba, vec![25, 125, 225, 255, 20, 20, 20, 255]);
        // A flat image stays flat at a non-integer ratio (weights sum to one).
        let flat = CapturedImage {
            width: 7,
            height: 5,
            rgba: [90u8, 40, 220, 255].repeat(35),
        };
        let out = downscale_to_width(&flat, 3).expect("scales");
        assert!(
            out.rgba
                .as_chunks::<4>()
                .0
                .iter()
                .all(|p| *p == [90, 40, 220, 255]),
            "{:?}",
            out.rgba
        );
    }

    #[test]
    fn mismatched_buffers_are_refused_not_indexed() {
        let bad = CapturedImage {
            width: 4,
            height: 4,
            rgba: vec![0; 10],
        };
        assert!(downscale_to_width(&bad, 2).is_err());
        assert!(jpeg_bytes(&bad, JPEG_QUALITY).is_err());
        assert!(
            ReplyEncoding {
                format: ImageFormat::Jpeg,
                max_width: None
            }
            .encode(&bad)
            .is_err()
        );
        assert!(downscale_to_width(&gradient(8, 8), 0).is_err());
    }

    #[test]
    fn jpeg_replies_decode_at_their_reported_size() {
        let img = gradient(300, 200);
        let encoding = ReplyEncoding {
            format: ImageFormat::Jpeg,
            max_width: Some(128),
        };
        let out = encoding.encode(&img).expect("encodes");
        assert_eq!((out.width, out.height), (128, 85));
        assert_eq!(out.scaled_from, Some((300, 200)));
        let bytes = base64_decode(&out.base64).expect("base64");
        assert_eq!(&bytes[..3], &[0xFF, 0xD8, 0xFF], "JPEG SOI marker");
        let decoded = image::load_from_memory_with_format(&bytes, image::ImageFormat::Jpeg).expect("decodes");
        assert_eq!((decoded.width(), decoded.height()), (128, 85));
        // Lossy, but close: a smooth gradient stays within a small mean error.
        let scaled = downscale_to_width(&img, 128).expect("scales");
        let rgb = decoded.to_rgb8();
        let error: u64 = rgb
            .as_raw()
            .as_chunks::<3>()
            .0
            .iter()
            .zip(scaled.rgba.as_chunks::<4>().0)
            .map(|(a, b)| (0..3).map(|c| u64::from(a[c].abs_diff(b[c]))).sum::<u64>())
            .sum();
        let mean = error as f64 / (128.0 * 85.0 * 3.0);
        assert!(mean < 6.0, "mean abs error {mean}");
    }

    #[test]
    fn default_encoding_is_the_plain_png() {
        let img = gradient(40, 30);
        let encoding = ReplyEncoding::default();
        let out = encoding.encode(&img).expect("encodes");
        assert_eq!(out.base64, png_base64(&img).expect("png"));
        assert_eq!((out.width, out.height, out.scaled_from), (40, 30, None));
        // max_width wider than the image: still full size, no `scaled_from`.
        let wide = ReplyEncoding {
            format: ImageFormat::Png,
            max_width: Some(4096),
        }
        .encode(&img)
        .expect("encodes");
        assert_eq!((wide.width, wide.scaled_from), (40, None));
        assert_eq!(ImageFormat::parse("jpg"), Some(ImageFormat::Jpeg));
        assert_eq!(ImageFormat::parse("webp"), None);
        assert_eq!(ImageFormat::Jpeg.mime(), "image/jpeg");
        assert_eq!(ImageFormat::Jpeg.base64_key(), "jpeg_base64");
    }

    /// Reads a committed capture, encodes it both ways at `max_width` 1024 and returns
    /// `(width, height, png_bytes, jpeg_bytes)` of the replies.
    fn reply_sizes(relative: &str) -> (u32, u32, usize, usize) {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join(relative);
        let file = std::fs::read(&path).unwrap_or_else(|err| panic!("{}: {err}", path.display()));
        let img = decode_png_rgba_within(&file, MAX_INPUT_SIDE).expect("committed capture decodes");
        let size = |format| {
            let out = ReplyEncoding {
                format,
                max_width: Some(1024),
            }
            .encode(&img)
            .expect("encodes");
            (
                out.width,
                out.height,
                base64_decode(&out.base64).expect("base64").len(),
            )
        };
        let (w, h, png) = size(ImageFormat::Png);
        let (jw, jh, jpeg) = size(ImageFormat::Jpeg);
        assert_eq!((w, h), (jw, jh), "both formats answer the same size");
        eprintln!("{relative}: {w}x{h} png {png} B, jpeg q{JPEG_QUALITY} {jpeg} B");
        (w, h, png, jpeg)
    }

    #[test]
    fn jpeg_shrinks_real_captures_at_1024() {
        // A lit 1920x1200 frame captured through the agent, and the 800x600 editor shell
        // (narrower than 1024, so only the format changes).
        let (w, h, png, jpeg) = reply_sizes("docs/evidence/jw/look-still-v1-rerender.png");
        assert_eq!((w, h), (1024, 640));
        assert!(
            jpeg * 3 < png,
            "lit frame: jpeg {jpeg} B is not under a third of png {png} B"
        );
        let (w, h, png, jpeg) = reply_sizes("docs/evidence/m10-editor-shell.png");
        assert_eq!((w, h), (800, 600));
        assert!(jpeg < png, "editor shell: jpeg {jpeg} B is not under png {png} B");
    }
}
