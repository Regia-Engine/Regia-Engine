// SPDX-License-Identifier: MPL-2.0
//! One known splat set written as PLY, glTF and SPZ, for tests and import fuzzing.
//!
//! The three encoders share no code with the readers. The SPZ encoder follows the byte layout the
//! reader documents and stores its Zstandard frames as raw blocks, so it needs no compressor.
use regia_asset::gaussian_splats::GaussianSplat;
use serde_json::{Value, json};
use std::io::Write as _;

/// The glTF extension's name, which also prefixes its attributes.
const EXTENSION: &str = "KHR_gaussian_splatting";

/// Seven splats with distinct places, axes, opacities and coefficients up to `degree`.
#[must_use]
pub fn splats(degree: u32) -> Vec<GaussianSplat> {
    let coefficients = ((degree + 1) * (degree + 1)) as usize;
    (0..7_u8)
        .map(|index| {
            let i = f32::from(index);
            let raw = [0.3 * i - 0.8, 0.5 - 0.1 * i, 0.2 * i, 0.9 - 0.25 * i];
            let length = raw.iter().map(|v| v * v).sum::<f32>().sqrt();
            let mut splat = GaussianSplat {
                position: [1.5 * i - 3.0, 0.25 * i, -2.0 - 0.5 * i],
                scale: [0.02 + 0.03 * i, 0.4 / (1.0 + i), 0.1],
                rotation: raw.map(|v| v / length),
                opacity: 0.1 + 0.12 * i,
                ..Default::default()
            };
            for (k, value) in splat.sh.iter_mut().take(coefficients).enumerate() {
                let phase = i + 1.7 * k as f32;
                *value = [0.8 * phase.sin(), 0.7 * phase.cos(), 0.5 * (2.0 * phase).sin()];
            }
            splat
        })
        .collect()
}

/// A binary little-endian 3DGS PLY: log scales, logit opacity, WXYZ rotation, channel-major bands.
#[must_use]
pub fn ply(splats: &[GaussianSplat], degree: u32) -> Vec<u8> {
    let rest = ((degree + 1) * (degree + 1) - 1) as usize;
    let mut names: Vec<String> = [
        "x", "y", "z", "scale_0", "scale_1", "scale_2", "rot_0", "rot_1", "rot_2", "rot_3", "opacity",
        "f_dc_0", "f_dc_1", "f_dc_2",
    ]
    .map(String::from)
    .to_vec();
    names.extend((0..rest * 3).map(|i| format!("f_rest_{i}")));
    let mut out = format!(
        "ply\nformat binary_little_endian 1.0\nelement vertex {}\n",
        splats.len()
    );
    for name in &names {
        out.push_str(&format!("property float {name}\n"));
    }
    out.push_str("end_header\n");
    let mut out = out.into_bytes();
    for s in splats {
        let [x, y, z, w] = s.rotation;
        let mut row = s.position.to_vec();
        row.extend(s.scale.map(f32::ln));
        row.extend([w, x, y, z, (s.opacity / (1.0 - s.opacity)).ln()]);
        row.extend(s.sh[0]);
        for channel in 0..3 {
            row.extend(s.sh[1..=rest].iter().map(|c| c[channel]));
        }
        out.extend(row.iter().flat_map(|v| v.to_le_bytes()));
    }
    out
}

/// A glTF document and its one buffer.
#[derive(Clone, Debug)]
pub struct GltfFixture {
    /// The document. Its buffer has no `uri`, as a `.glb` needs.
    pub json: Value,
    /// The buffer's bytes.
    pub bin: Vec<u8>,
}

impl GltfFixture {
    /// The document and its buffer as a binary glTF.
    #[must_use]
    pub fn glb(&self) -> Vec<u8> {
        let mut json = self.json.to_string().into_bytes();
        json.resize(json.len().next_multiple_of(4), b' ');
        let mut bin = self.bin.clone();
        bin.resize(bin.len().next_multiple_of(4), 0);
        let mut out = b"glTF".to_vec();
        out.extend(2_u32.to_le_bytes());
        out.extend((28 + json.len() as u32 + bin.len() as u32).to_le_bytes());
        for (kind, chunk) in [(b"JSON", &json), (b"BIN\0", &bin)] {
            out.extend((chunk.len() as u32).to_le_bytes());
            out.extend(kind);
            out.extend(chunk);
        }
        out
    }

    /// Adds an accessor over new bytes of the buffer and returns its index.
    pub fn accessor(
        &mut self,
        component: u32,
        kind: &str,
        normalized: bool,
        count: usize,
        bytes: &[u8],
    ) -> usize {
        self.bin.resize(self.bin.len().next_multiple_of(4), 0);
        let offset = self.bin.len();
        self.bin.extend(bytes);
        self.json["buffers"][0]["byteLength"] = json!(self.bin.len());
        let view = push(
            &mut self.json["bufferViews"],
            json!({"buffer": 0, "byteOffset": offset, "byteLength": bytes.len()}),
        );
        push(
            &mut self.json["accessors"],
            json!({"bufferView": view, "componentType": component, "type": kind,
                   "count": count, "normalized": normalized}),
        )
    }

    /// Adds a `FLOAT` accessor and returns its index.
    pub fn floats(&mut self, kind: &str, count: usize, values: &[f32]) -> usize {
        let bytes: Vec<u8> = values.iter().flat_map(|v| v.to_le_bytes()).collect();
        self.accessor(5126, kind, false, count, &bytes)
    }
}

fn push(list: &mut Value, item: Value) -> usize {
    match list.as_array_mut() {
        Some(items) => {
            items.push(item);
            items.len() - 1
        }
        None => {
            *list = json!([item]);
            0
        }
    }
}

/// A glTF scene with one node and one splat primitive.
#[must_use]
pub fn gltf(splats: &[GaussianSplat], degree: u32) -> GltfFixture {
    let mut file = GltfFixture {
        json: json!({
            "asset": {"version": "2.0"},
            "extensionsUsed": [EXTENSION],
            "extensionsRequired": [EXTENSION],
            "scene": 0,
            "scenes": [{"nodes": [0]}],
            "nodes": [{"mesh": 0}],
            "buffers": [{"byteLength": 0}],
        }),
        bin: Vec::new(),
    };
    let n = splats.len();
    let flat = |read: &dyn Fn(&GaussianSplat) -> Vec<f32>| splats.iter().flat_map(read).collect::<Vec<_>>();
    let mut attributes = serde_json::Map::new();
    let position = file.floats("VEC3", n, &flat(&|s| s.position.to_vec()));
    let low: [f32; 3] =
        std::array::from_fn(|c| splats.iter().map(|s| s.position[c]).fold(f32::INFINITY, f32::min));
    let high: [f32; 3] = std::array::from_fn(|c| {
        splats
            .iter()
            .map(|s| s.position[c])
            .fold(f32::NEG_INFINITY, f32::max)
    });
    file.json["accessors"][position]["min"] = json!(low);
    file.json["accessors"][position]["max"] = json!(high);
    attributes.insert("POSITION".into(), json!(position));
    let mut add = |name: String, index: usize| attributes.insert(format!("{EXTENSION}:{name}"), json!(index));
    add(
        "ROTATION".into(),
        file.floats("VEC4", n, &flat(&|s| s.rotation.to_vec())),
    );
    add(
        "SCALE".into(),
        file.floats("VEC3", n, &flat(&|s| s.scale.to_vec())),
    );
    add(
        "OPACITY".into(),
        file.floats("SCALAR", n, &flat(&|s| vec![s.opacity])),
    );
    for l in 0..=degree as usize {
        for m in 0..=2 * l {
            add(
                format!("SH_DEGREE_{l}_COEF_{m}"),
                file.floats("VEC3", n, &flat(&|s| s.sh[l * l + m].to_vec())),
            );
        }
    }
    file.json["meshes"] = json!([{"primitives": [{
        "mode": 0,
        "attributes": attributes,
        "extensions": {EXTENSION: {"kernel": "ellipse", "colorSpace": "srgb_rec709_display"}},
    }]}]);
    file
}

/// The quantized SPZ arrays of `version` (2 to 4), in file order: positions, alphas, colors, scales,
/// rotations and, above degree 0, the higher bands. Positions keep 12 fractional bits.
#[must_use]
pub fn spz_streams(splats: &[GaussianSplat], degree: u32, version: u32) -> Vec<Vec<u8>> {
    let byte = |v: f32| v.round().clamp(0.0, 255.0) as u8;
    let mut streams = vec![Vec::new(); if degree == 0 { 5 } else { 6 }];
    for s in splats {
        for p in s.position {
            streams[0].extend(&((p * 4096.0).round() as i32).to_le_bytes()[..3]);
        }
        streams[1].push(byte(s.opacity * 255.0));
        streams[2].extend(s.sh[0].map(|c| byte(c * 0.15 * 255.0 + 127.5)));
        streams[3].extend(s.scale.map(|v| byte((v.ln() + 10.0) * 16.0)));
        if version == 2 {
            let sign = if s.rotation[3] < 0.0 { -127.5 } else { 127.5 };
            streams[4].extend([0, 1, 2].map(|i| byte(s.rotation[i] * sign + 127.5)));
        } else {
            streams[4].extend(smallest_three(s.rotation).to_le_bytes());
        }
        for (k, c) in
            s.sh.iter()
                .enumerate()
                .take(((degree + 1) * (degree + 1)) as usize)
                .skip(1)
        {
            let bucket = if k < 4 { 8 } else { 16 };
            let quantize = |v: f32| {
                let q = (v * 128.0).round() as i32 + 128;
                ((q + bucket / 2) / bucket * bucket).clamp(0, 255) as u8
            };
            streams[5].extend(c.map(quantize));
        }
    }
    streams
}

/// Two bits name the largest component; the others follow with a sign bit and nine magnitude bits.
fn smallest_three(q: [f32; 4]) -> u32 {
    let largest = (0..4).fold(0, |best, i| if q[i].abs() > q[best].abs() { i } else { best });
    let mut packed = largest as u32;
    for (_, value) in q.into_iter().enumerate().filter(|(i, _)| *i != largest) {
        let negative = (value < 0.0) != (q[largest] < 0.0);
        let magnitude = (511.0 * value.abs() * std::f32::consts::SQRT_2 + 0.5) as u32;
        packed = (packed << 10) | (u32::from(negative) << 9) | magnitude.min(511);
    }
    packed
}

/// A version 4 file: header, extension records, table of contents, one Zstandard frame per stream.
#[must_use]
pub fn spz_v4(streams: &[Vec<u8>], count: u32, degree: u8, flags: u8, extensions: &[u8]) -> Vec<u8> {
    let frames: Vec<Vec<u8>> = streams.iter().map(|s| zstd_raw_frame(s)).collect();
    let mut out = b"NGSP".to_vec();
    out.extend(4_u32.to_le_bytes());
    out.extend(count.to_le_bytes());
    out.extend([degree, 12, flags, streams.len() as u8]);
    out.extend((32 + extensions.len() as u32).to_le_bytes());
    out.extend([0; 12]);
    out.extend(extensions);
    for (frame, stream) in frames.iter().zip(streams) {
        out.extend((frame.len() as u64).to_le_bytes());
        out.extend((stream.len() as u64).to_le_bytes());
    }
    out.extend(frames.iter().flatten());
    out
}

/// A Zstandard frame of raw blocks (RFC 8878, § 3.1.1): single segment, 4-byte content size.
#[must_use]
pub fn zstd_raw_frame(data: &[u8]) -> Vec<u8> {
    let mut out = vec![0x28, 0xB5, 0x2F, 0xFD, 0xA0];
    out.extend((data.len() as u32).to_le_bytes());
    let mut blocks = data.chunks(65_536).peekable();
    if blocks.peek().is_none() {
        out.extend([1, 0, 0]);
    }
    while let Some(block) = blocks.next() {
        let header = ((block.len() as u32) << 3) | u32::from(blocks.peek().is_none());
        out.extend(&header.to_le_bytes()[..3]);
        out.extend(block);
    }
    out
}

/// A version 1 to 3 file: a gzip stream of a 16-byte header, the arrays and `tail`.
#[must_use]
pub fn spz_gzip(
    streams: &[Vec<u8>],
    count: u32,
    degree: u8,
    version: u32,
    flags: u8,
    tail: &[u8],
) -> Vec<u8> {
    let mut body = b"NGSP".to_vec();
    body.extend(version.to_le_bytes());
    body.extend(count.to_le_bytes());
    body.extend([degree, 12, flags, 0]);
    body.extend(streams.iter().flatten());
    body.extend(tail);
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    // Writing into a `Vec` cannot fail.
    let _ = encoder.write_all(&body);
    encoder.finish().unwrap_or_default()
}
