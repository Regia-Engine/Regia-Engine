// SPDX-License-Identifier: MIT
// Ported from nianticlabs/spz @ 467602e5fb483717f1b83a7cc3b63a11d1f1b6ab (MIT),
// src/cc/{load-spz,splat-types}.cc and extensions/cc/{splat-extensions,coordinate-system-adobe}.cc.
// Source: https://github.com/nianticlabs/spz
// Copyright (c) 2024 Niantic Labs
// Copyright (c) 2025 Niantic Labs, Copyright (c) 2025 Adobe Inc., Copyright (c) 2026 Adobe Inc.
//
// Permission is hereby granted, free of charge, to any person obtaining a copy of this software and
// associated documentation files (the "Software"), to deal in the Software without restriction,
// including without limitation the rights to use, copy, modify, merge, publish, distribute,
// sublicense, and/or sell copies of the Software, and to permit persons to whom the Software is
// furnished to do so, subject to the following conditions: The above copyright notice and this
// permission notice shall be included in all copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT
// NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND
// NONINFRINGEMENT. IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES
// OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN
// CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.
//
// Modified: a reader only, over bounded byte slices with an error for every malformed input, writing
// the engine's splat records.
//! SPZ versions 1 to 4.
//!
//! Versions 1 to 3 are one gzip stream: a 16-byte header, the quantized arrays, extension records.
//! Version 4 is a 32-byte header, extension records, a table of contents and one Zstandard frame per
//! array. The arrays are positions, opacities, base colors, scales, rotations and the bands above zero.
use super::transform::{Mat3, SplatTransform, normalize_quat};
use super::{
    MAX_FILE_BYTES, SplatImport, SplatSourceError, SplatSourceFormat, SplatSourceInfo, too_large, warn,
};
use regia_asset::gaussian_splats::{GaussianSplat, MAX_SPLATS, SplatAsset};
use std::io::Read;

const MAGIC: &[u8; 4] = b"NGSP";
const GZIP_MAGIC: [u8; 2] = [0x1f, 0x8b];
const LEGACY_HEADER_BYTES: usize = 16;
const HEADER_BYTES: usize = 32;
const TOC_ENTRY_BYTES: usize = 16;

const FLAG_ANTIALIASED: u8 = 0x1;
const FLAG_EXTENSIONS: u8 = 0x2;

/// The first version whose quaternions name their largest component.
const SMALLEST_THREE_VERSION: u32 = 3;

/// Extension record: the axes the positions are stored in.
const EXT_COORDINATE_SYSTEM: u32 = 0xADBE_0003;

/// Coefficient units per stored color step.
const COLOR_SCALE: f32 = 0.15;

/// Most bytes read after the arrays of a gzip file, for its extension records.
const MAX_TAIL_BYTES: usize = 1024 * 1024;

/// Largest Zstandard window a frame may ask for: what the format's own encoder can write.
const MAX_WINDOW_BYTES: u64 = 128 * 1024 * 1024;

fn invalid(message: impl std::fmt::Display) -> SplatSourceError {
    SplatSourceError::new("splat_spz_invalid", format!("SPZ: {message}"))
}

fn unsupported(message: impl std::fmt::Display) -> SplatSourceError {
    SplatSourceError::new("splat_spz_unsupported", format!("SPZ: {message}"))
}

/// The fields both header layouts share.
#[derive(Clone, Copy, Debug)]
struct Header {
    version: u32,
    count: usize,
    degree: u32,
    fractional_bits: u8,
    flags: u8,
}

fn u32_at(bytes: &[u8], at: usize) -> Option<u32> {
    let (value, _) = bytes.get(at..)?.split_first_chunk()?;
    Some(u32::from_le_bytes(*value))
}

fn u64_at(bytes: &[u8], at: usize) -> Option<u64> {
    let (value, _) = bytes.get(at..)?.split_first_chunk()?;
    Some(u64::from_le_bytes(*value))
}

impl Header {
    /// Reads and checks the 16 bytes both layouts start with.
    fn read(bytes: &[u8]) -> Result<Self, SplatSourceError> {
        let (Some(head), Some(version), Some(count)) = (
            bytes.first_chunk::<LEGACY_HEADER_BYTES>(),
            u32_at(bytes, 4),
            u32_at(bytes, 8),
        ) else {
            return Err(invalid("the header is truncated"));
        };
        if !head.starts_with(MAGIC) {
            return Err(invalid("the header does not start with NGSP"));
        }
        let [.., degree, fractional_bits, flags, _] = *head;
        if count == 0 {
            return Err(invalid("the file has no splats"));
        }
        if count as usize > MAX_SPLATS {
            return Err(SplatSourceError::new(
                "splat_limit",
                format!("SPZ: {count} splats, at most {MAX_SPLATS} import"),
            ));
        }
        if degree > 3 {
            return Err(unsupported(format!(
                "spherical harmonics of degree {degree}; the engine holds degree 3 at most"
            )));
        }
        if fractional_bits > 30 {
            return Err(invalid(format!("{fractional_bits} fractional position bits")));
        }
        Ok(Self {
            version,
            count: count as usize,
            degree: u32::from(degree),
            fractional_bits,
            flags,
        })
    }

    fn higher_coefficients(&self) -> usize {
        ((self.degree + 1) * (self.degree + 1) - 1) as usize
    }

    /// Name and byte length of every array, in file order. The last is empty at degree 0.
    fn arrays(&self) -> [(&'static str, usize); 6] {
        let position = if self.version == 1 { 6 } else { 9 };
        let rotation = if self.version >= SMALLEST_THREE_VERSION {
            4
        } else {
            3
        };
        [
            ("positions", position),
            ("opacities", 1),
            ("colors", 3),
            ("scales", 3),
            ("rotations", rotation),
            ("coefficients", self.higher_coefficients() * 3),
        ]
        .map(|(name, bytes)| (name, bytes * self.count))
    }
}

/// Imports an SPZ capture of version 1 to 4 and degree 0 to 3.
///
/// SPZ stores right-handed axes with X right, Y up and Z back, which are the engine's; a file that
/// names other axes in its coordinate-system record is turned into them.
///
/// # Errors
/// `splat_spz_invalid` for a malformed or truncated file, `splat_spz_unsupported` for another version
/// or a higher degree, `splat_limit` past the splat or file size limit.
#[tracing::instrument(skip_all)]
pub fn import_spz(bytes: &[u8]) -> Result<SplatImport, SplatSourceError> {
    if bytes.len() > MAX_FILE_BYTES {
        return Err(too_large());
    }
    let mut warnings = Vec::new();
    let (header, arrays, extensions) = if bytes.starts_with(&GZIP_MAGIC) {
        read_gzip(bytes, &mut warnings)?
    } else if bytes.starts_with(MAGIC) {
        read_streams(bytes)?
    } else {
        return Err(invalid("the file starts with neither NGSP nor a gzip header"));
    };
    let axes = read_extensions(&extensions, &mut warnings)?;
    let mut splats = decode(&header, &arrays)?;
    if let Some(axes) = axes {
        let transform = SplatTransform::from_axes(axes);
        if !transform.is_identity() {
            for splat in &mut splats {
                transform.apply(splat, header.degree);
            }
        }
    }
    let asset = SplatAsset::new(header.degree, splats).map_err(invalid)?;
    Ok(SplatImport {
        asset,
        info: SplatSourceInfo {
            version: Some(header.version),
            antialiased: header.flags & FLAG_ANTIALIASED != 0,
            warnings,
            ..SplatSourceInfo::new(SplatSourceFormat::Spz)
        },
    })
}

type Arrays = [Vec<u8>; 6];

/// Versions 1 to 3: everything in one gzip stream.
fn read_gzip(
    bytes: &[u8],
    warnings: &mut Vec<String>,
) -> Result<(Header, Arrays, Vec<u8>), SplatSourceError> {
    let mut stream = flate2::read::GzDecoder::new(bytes);
    let mut head = [0; LEGACY_HEADER_BYTES];
    stream
        .read_exact(&mut head)
        .map_err(|e| invalid(format!("the gzip header does not decompress ({e})")))?;
    let header = Header::read(&head)?;
    if !(1..=4).contains(&header.version) {
        return Err(unsupported(format!(
            "version {}; versions 1 to 4 import",
            header.version
        )));
    }
    let mut arrays = Arrays::default();
    for (out, (name, expected)) in arrays.iter_mut().zip(header.arrays()) {
        read_exactly(&mut stream, expected, out).map_err(|e| invalid(format!("{name}: {e}")))?;
    }
    let mut tail = Vec::new();
    stream
        .take(MAX_TAIL_BYTES as u64 + 1)
        .read_to_end(&mut tail)
        .map_err(|e| invalid(format!("the end of the gzip stream does not decompress ({e})")))?;
    if tail.len() > MAX_TAIL_BYTES {
        return Err(invalid("more than 1 MiB follows the splat arrays"));
    }
    if header.flags & FLAG_EXTENSIONS == 0 && !tail.is_empty() {
        warn(
            warnings,
            format!("{} bytes after the splat arrays are ignored", tail.len()),
        );
        tail.clear();
    }
    Ok((header, arrays, tail))
}

/// Appends exactly `expected` bytes of `stream` to `out`, growing it only as data arrives.
fn read_exactly(stream: &mut impl Read, expected: usize, out: &mut Vec<u8>) -> Result<(), String> {
    let read = stream
        .take(expected as u64)
        .read_to_end(out)
        .map_err(|e| format!("the data does not decompress ({e})"))?;
    if read == expected {
        Ok(())
    } else {
        Err(format!("{read} bytes, {expected} expected"))
    }
}

/// Version 4: a table of contents and one Zstandard frame per array.
fn read_streams(bytes: &[u8]) -> Result<(Header, Arrays, Vec<u8>), SplatSourceError> {
    let version = u32_at(bytes, 4).ok_or_else(|| invalid("the header is truncated"))?;
    if version != 4 {
        return Err(unsupported(format!(
            "version {version} outside a gzip stream; only version 4 is stored that way"
        )));
    }
    if bytes.len() < HEADER_BYTES {
        return Err(invalid("the header is truncated"));
    }
    let header = Header::read(bytes)?;
    let expected = header.arrays();
    let present = expected.iter().filter(|(_, size)| *size > 0).count();
    let streams = usize::from(bytes[15]);
    if streams != present {
        return Err(invalid(format!("{streams} streams, {present} expected")));
    }
    let toc = u32_at(bytes, 16)
        .and_then(|at| usize::try_from(at).ok())
        .filter(|at| *at >= HEADER_BYTES)
        .ok_or_else(|| invalid("the table of contents overlaps the header"))?;
    let mut at = toc
        .checked_add(streams * TOC_ENTRY_BYTES)
        .filter(|end| *end <= bytes.len())
        .ok_or_else(|| invalid("the table of contents is truncated"))?;
    let mut arrays = Arrays::default();
    for (index, (out, (name, expected))) in arrays.iter_mut().zip(expected).take(streams).enumerate() {
        let entry = toc + index * TOC_ENTRY_BYTES;
        let (Some(stored), Some(size)) = (u64_at(bytes, entry), u64_at(bytes, entry + 8)) else {
            return Err(invalid("the table of contents is truncated"));
        };
        if size != expected as u64 {
            return Err(invalid(format!(
                "{name}: {size} bytes declared, {expected} expected"
            )));
        }
        let end = usize::try_from(stored)
            .ok()
            .and_then(|stored| at.checked_add(stored))
            .filter(|end| *end <= bytes.len())
            .ok_or_else(|| invalid(format!("{name}: the stream passes the end of the file")))?;
        *out = unpack_stream(&bytes[at..end], expected, index + 1 == streams)
            .map_err(|e| invalid(format!("{name}: {e}")))?;
        at = end;
    }
    if at != bytes.len() {
        return Err(invalid(format!(
            "{} bytes follow the last stream",
            bytes.len() - at
        )));
    }
    let extensions = if header.flags & FLAG_EXTENSIONS != 0 {
        bytes[HEADER_BYTES..toc].to_vec()
    } else {
        Vec::new()
    };
    Ok((header, arrays, extensions))
}

/// Decompresses one Zstandard frame of exactly `expected` bytes. The last stream may carry extension
/// data after its frame, in skippable frames.
fn unpack_stream(bytes: &[u8], expected: usize, last: bool) -> Result<Vec<u8>, String> {
    let mut rest = bytes;
    let mut stream =
        ruzstd::decoding::StreamingDecoder::new_with_max_window_size(&mut rest, MAX_WINDOW_BYTES)
            .map_err(|e| format!("not a Zstandard frame ({e})"))?;
    let mut out = Vec::new();
    // One byte past the expected size runs the decoder to the end of a well-formed frame.
    stream
        .by_ref()
        .take(expected as u64 + 1)
        .read_to_end(&mut out)
        .map_err(|e| format!("the Zstandard frame does not decompress ({e})"))?;
    if out.len() != expected {
        return Err(if out.len() > expected {
            format!("the Zstandard frame holds more than {expected} bytes")
        } else {
            format!(
                "the Zstandard frame holds {} bytes, {expected} expected",
                out.len()
            )
        });
    }
    let frame = stream.into_frame_decoder();
    if frame
        .get_checksum_from_data()
        .is_some_and(|stored| frame.get_calculated_checksum() != Some(stored))
    {
        return Err("the Zstandard checksum does not match".into());
    }
    while !rest.is_empty() {
        let magic = u32_at(rest, 0).filter(|magic| last && magic & 0xFFFF_FFF0 == 0x184D_2A50);
        rest = magic
            .and_then(|_| rest.get(usize::try_from(u32_at(rest, 4)?).ok()?.checked_add(8)?..))
            .ok_or("data follows the Zstandard frame")?;
    }
    Ok(out)
}

/// Walks `[type][length][payload]` records and returns the map from the stored axes to the engine's.
fn read_extensions(mut rest: &[u8], warnings: &mut Vec<String>) -> Result<Option<Mat3>, SplatSourceError> {
    let mut axes = None;
    while let (Some(kind), Some(length)) = (u32_at(rest, 0), u32_at(rest, 4)) {
        let end = usize::try_from(length)
            .ok()
            .and_then(|length| length.checked_add(8));
        let Some((record, next)) = end.and_then(|end| rest.split_at_checked(end)) else {
            return Err(invalid(format!("extension record {kind:#010x} is truncated")));
        };
        if kind == EXT_COORDINATE_SYSTEM {
            let system =
                u32_at(record, 8).ok_or_else(|| invalid("the coordinate-system record has no value"))?;
            if axes.is_none() {
                axes = Some(coordinate_axes(system)?);
            }
        } else {
            warn(warnings, format!("extension record {kind:#010x} is ignored"));
        }
        rest = next;
    }
    if !rest.is_empty() {
        warn(
            warnings,
            format!("{} bytes after the extension records are ignored", rest.len()),
        );
    }
    Ok(axes)
}

/// Columns: where the stored X, Y and Z axes point in engine axes (X right, Y up, Z back).
fn coordinate_axes(system: u32) -> Result<Mat3, SplatSourceError> {
    // Zero leaves the axes unspecified, which means the format's default.
    let index = match system {
        0 => return Ok(super::transform::IDENTITY),
        1..=16 => system - 1,
        _ => return Err(invalid(format!("coordinate system {system} does not exist"))),
    };
    let sign = |bit: u32| if index & bit != 0 { 1.0 } else { -1.0 };
    let x = [sign(1), 0.0, 0.0];
    Ok(if index < 8 {
        // Y is vertical; bit 4 sends Z forward.
        [x, [0.0, sign(2), 0.0], [0.0, 0.0, -sign(4)]]
    } else {
        // Z is vertical; bit 4 sends Y back.
        [x, [0.0, 0.0, sign(4)], [0.0, sign(2), 0.0]]
    })
}

fn decode(header: &Header, arrays: &Arrays) -> Result<Vec<GaussianSplat>, SplatSourceError> {
    let [positions, opacities, colors, scales, rotations, coefficients] = arrays;
    let position_bytes = if header.version == 1 { 6 } else { 9 };
    let rotation_bytes = if header.version >= SMALLEST_THREE_VERSION {
        4
    } else {
        3
    };
    let coefficient_bytes = header.higher_coefficients() * 3;
    let step = 1.0 / (1_u32 << header.fractional_bits) as f32;
    (0..header.count)
        .map(|i| {
            let row = |array: &'_ [u8], width: usize| -> Option<std::ops::Range<usize>> {
                let start = i * width;
                (start + width <= array.len()).then_some(start..start + width)
            };
            let missing = || invalid("an array is shorter than the splat count");
            let position = &positions[row(positions, position_bytes).ok_or_else(missing)?];
            let color = &colors[row(colors, 3).ok_or_else(missing)?];
            let scale = &scales[row(scales, 3).ok_or_else(missing)?];
            let rotation = &rotations[row(rotations, rotation_bytes).ok_or_else(missing)?];
            let bands = &coefficients[row(coefficients, coefficient_bytes).ok_or_else(missing)?];
            let opacity = *opacities.get(i).ok_or_else(missing)?;
            let mut splat = GaussianSplat {
                position: std::array::from_fn(|axis| {
                    if header.version == 1 {
                        half_to_f32(u16::from_le_bytes([position[axis * 2], position[axis * 2 + 1]]))
                    } else {
                        fixed_24([position[axis * 3], position[axis * 3 + 1], position[axis * 3 + 2]]) * step
                    }
                }),
                scale: std::array::from_fn(|axis| (f32::from(scale[axis]) / 16.0 - 10.0).exp()),
                rotation: match *rotation {
                    [a, b, c, d] => smallest_three(u32::from_le_bytes([a, b, c, d])),
                    [x, y, z] => first_three([x, y, z]),
                    _ => return Err(missing()),
                }
                .ok_or_else(|| invalid(format!("splat {i} has no rotation")))?,
                opacity: f32::from(opacity) / 255.0,
                ..Default::default()
            };
            splat.sh[0] =
                std::array::from_fn(|channel| (f32::from(color[channel]) / 255.0 - 0.5) / COLOR_SCALE);
            for (value, stored) in splat.sh[1..].iter_mut().zip(bands.as_chunks::<3>().0) {
                *value = stored.map(|b| (f32::from(b) - 128.0) / 128.0);
            }
            Ok(splat)
        })
        .collect()
}

/// A signed 24-bit little-endian integer.
fn fixed_24([a, b, c]: [u8; 3]) -> f32 {
    (i32::from_le_bytes([0, a, b, c]) >> 8) as f32
}

/// IEEE 754 binary16.
fn half_to_f32(half: u16) -> f32 {
    let sign = if half & 0x8000 != 0 { -1.0 } else { 1.0 };
    let exponent = i32::from((half >> 10) & 0x1f);
    let mantissa = f32::from(half & 0x3ff) / 1024.0;
    sign * match exponent {
        0 => mantissa * 2.0_f32.powi(-14),
        31 if mantissa == 0.0 => f32::INFINITY,
        31 => f32::NAN,
        _ => (1.0 + mantissa) * 2.0_f32.powi(exponent - 15),
    }
}

/// Three 8-bit components of a quaternion whose W is not negative.
fn first_three(stored: [u8; 3]) -> Option<[f32; 4]> {
    let [x, y, z] = stored.map(|b| f64::from(b) / 127.5 - 1.0);
    let w = (1.0 - x * x - y * y - z * z).max(0.0).sqrt();
    unit([x, y, z, w])
}

/// Two bits name the largest component, which is positive; ten bits (sign, magnitude) hold each other
/// one, the last component in the lowest bits.
fn smallest_three(mut packed: u32) -> Option<[f32; 4]> {
    let largest = (packed >> 30) as usize;
    let mut rotation = [0.0; 4];
    let mut squares = 0.0;
    for (i, value) in rotation.iter_mut().enumerate().rev() {
        if i == largest {
            continue;
        }
        let magnitude = std::f64::consts::FRAC_1_SQRT_2 * f64::from(packed & 511) / 511.0;
        *value = if packed & 512 != 0 { -magnitude } else { magnitude };
        squares += magnitude * magnitude;
        packed >>= 10;
    }
    rotation[largest] = (1.0 - squares).max(0.0).sqrt();
    unit(rotation)
}

fn unit(rotation: [f64; 4]) -> Option<[f32; 4]> {
    normalize_quat(rotation).map(|q| q.map(|v| v as f32))
}
