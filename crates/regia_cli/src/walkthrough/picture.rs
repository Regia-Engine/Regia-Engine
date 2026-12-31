// SPDX-License-Identifier: MPL-2.0
//! The pictures of the agent protocol: base64 text to bytes, and whether a PNG shows anything.

/// The bytes of padded base64 `s`. `None` when it is not valid base64.
#[must_use]
pub fn base64_decode(s: &str) -> Option<Vec<u8>> {
    let val = |c: u8| -> Option<u8> {
        Some(match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        })
    };
    let (chunks, remainder) = s.as_bytes().as_chunks::<4>();
    if !remainder.is_empty() {
        return None;
    }
    let mut out = Vec::with_capacity(chunks.len() * 3);
    for (index, chunk) in chunks.iter().enumerate() {
        let a = val(chunk[0])?;
        let b = val(chunk[1])?;
        out.push(a << 2 | b >> 4);
        if chunk[2] == b'=' {
            if chunk[3] != b'=' || index + 1 != chunks.len() || b & 15 != 0 {
                return None;
            }
        } else {
            let c = val(chunk[2])?;
            out.push(b << 4 | c >> 2);
            if chunk[3] == b'=' {
                if index + 1 != chunks.len() || c & 3 != 0 {
                    return None;
                }
            } else {
                out.push(c << 6 | val(chunk[3])?);
            }
        }
    }
    Some(out)
}

/// Whether the PNG in `bytes` holds pixels of more than one color. False for bytes that are no PNG.
#[must_use]
pub fn png_nonflat(bytes: &[u8]) -> bool {
    let Ok(image) = image::load_from_memory_with_format(bytes, image::ImageFormat::Png) else {
        return false;
    };
    let image = image.to_rgb8();
    let mut pixels = image.pixels();
    let Some(first) = pixels.next() else {
        return false;
    };
    pixels.any(|pixel| pixel != first)
}
