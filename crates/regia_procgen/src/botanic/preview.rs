// SPDX-License-Identifier: MPL-2.0
//! Deterministic CPU pictures of a palm-like crown and a shrub-like crown, front-lit and back-lit,
//! with crown light off and on. The raster is a stored-block PNG so the preview needs no image
//! crate. Nothing here is a golden: tests check shade statistics, and the bytes are written only
//! for a person to look at.

#[cfg(test)]
use std::path::Path;

use crate::plant::{PlantMesh, PlantMeshSlot, SlotKind};

use super::cards::{CardParams, CardShape, build_card};
use super::crown::{CROWN_AO_STRENGTH, CROWN_NORMAL_BLEND, bake_crown_light};
use super::light::{foliage_light, puff, through_face};

/// Mean reflected and transmitted light of the pixels a plant covered, and the sky range of its
/// leaf vertices.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ShadeStats {
    /// Mean reflected term of the covered pixels.
    pub reflected: f32,
    /// Mean transmitted term of the covered pixels.
    pub through: f32,
    /// Lowest leaf-vertex sky visibility (1 when crown light is off).
    pub sky_min: f32,
    /// Highest leaf-vertex sky visibility.
    pub sky_max: f32,
    /// Pixels the plant covered.
    pub coverage: u32,
}

/// One named preview image and the shade statistics of that view.
#[derive(Clone, Debug, PartialEq)]
pub struct LookPreview {
    /// File stem, such as `palm-front-on`.
    pub name: &'static str,
    /// RGBA PNG bytes.
    pub png: Vec<u8>,
    /// Shade statistics of the same view.
    pub stats: ShadeStats,
}

struct Tri {
    p: [[f32; 3]; 3],
    n: [f32; 3],
    color: [f32; 4],
}

fn add(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}

fn mul(a: [f32; 3], s: f32) -> [f32; 3] {
    [a[0] * s, a[1] * s, a[2] * s]
}

fn norm(v: [f32; 3]) -> [f32; 3] {
    let len = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
    if len > 1.0e-8 {
        mul(v, 1.0 / len)
    } else {
        [0.0, 0.0, 1.0]
    }
}

fn place(
    slot: &mut PlantMeshSlot,
    params: &CardParams,
    origin: [f32; 3],
    length: [f32; 3],
    face: [f32; 3],
    size: f32,
) {
    let card = build_card(params);
    let side = norm([
        face[1] * length[2] - face[2] * length[1],
        face[2] * length[0] - face[0] * length[2],
        face[0] * length[1] - face[1] * length[0],
    ]);
    let length = norm(length);
    let face = norm(face);
    let base = slot.positions.len() as u32;
    for (i, p) in card.positions.iter().enumerate() {
        let world = add(
            origin,
            add(
                add(mul(side, p[0] * size), mul(length, p[1] * size)),
                mul(face, p[2] * size),
            ),
        );
        slot.positions.push(world);
        let n = card.normals[i];
        slot.normals.push(norm(add(
            add(mul(side, n[0]), mul(length, n[1])),
            mul(face, n[2]),
        )));
        slot.uvs.push(card.uvs[i]);
    }
    slot.indices.extend(card.indices.iter().map(|i| base + i));
    slot.leaf_groups.push(card.indices.len() as u32);
}

/// A fan of long cards on a short stem, the shape of a palm crown.
#[must_use]
pub fn palm_like() -> PlantMesh {
    let mut mesh = PlantMesh::default();
    let mut slot = PlantMeshSlot::new("leaf", SlotKind::Leaf);
    let params = CardParams {
        shape: CardShape::Bough,
        segments: 3,
        ..CardParams::default()
    };
    for i in 0..8 {
        let yaw = std::f32::consts::TAU * i as f32 / 8.0;
        let (ys, yc) = yaw.sin_cos();
        let length = norm([yc * 0.35, 0.85, ys * 0.35]);
        let face = norm([-ys, 0.15, yc]);
        place(&mut slot, &params, [0.0, 0.6, 0.0], length, face, 1.4);
    }
    mesh.slots.push(slot);
    mesh
}

/// A ball of short cards, the shape of a broad-leaf shrub.
#[must_use]
pub fn shrub_like() -> PlantMesh {
    let mut mesh = PlantMesh::default();
    let mut slot = PlantMeshSlot::new("leaf", SlotKind::Leaf);
    let params = CardParams {
        shape: CardShape::Bough,
        fold: 0.35,
        segments: 2,
        ..CardParams::default()
    };
    for y in 0..4 {
        for a in 0..6 {
            let yaw = std::f32::consts::TAU * a as f32 / 6.0 + y as f32 * 0.4;
            let (ys, yc) = yaw.sin_cos();
            let py = 0.25 + y as f32 * 0.28;
            let radius = if y == 0 || y == 3 { 0.15 } else { 0.42 };
            let origin = [yc * radius, py, ys * radius];
            let face = norm([yc, 0.2, ys]);
            place(&mut slot, &params, origin, [0.0, 1.0, 0.0], face, 0.55);
        }
    }
    mesh.slots.push(slot);
    mesh
}

fn triangles(mesh: &PlantMesh) -> Vec<Tri> {
    let mut out = Vec::new();
    for slot in &mesh.slots {
        let mut t = 0usize;
        while t + 2 < slot.indices.len() {
            let ids = [slot.indices[t], slot.indices[t + 1], slot.indices[t + 2]];
            t += 3;
            if ids.iter().any(|i| *i as usize >= slot.positions.len()) {
                continue;
            }
            let p = ids.map(|i| slot.positions[i as usize]);
            let n = norm(
                slot.normals
                    .get(ids[0] as usize)
                    .copied()
                    .unwrap_or([0.0, 0.0, 1.0]),
            );
            let color = slot
                .colors
                .get(ids[0] as usize)
                .copied()
                .unwrap_or([1.0, 1.0, 1.0, 1.0]);
            out.push(Tri { p, n, color });
        }
    }
    out
}

/// Raster statistics and RGBA pixels of `mesh` seen along -Z.
///
/// `light` points toward the sun. `puff_amount` shears each vertex on the CPU before the raster,
/// which is the preview of the card puff. The draw itself does not move shadow geometry.
#[must_use]
pub fn shade_plant(
    mesh: &PlantMesh,
    light: [f32; 3],
    view: [f32; 3],
    puff_amount: f32,
    width: u32,
    height: u32,
) -> (ShadeStats, Vec<u8>) {
    let light = norm(light);
    let view = norm(view);
    let tris = triangles(mesh);
    let mut lo = [f32::INFINITY; 2];
    let mut hi = [f32::NEG_INFINITY; 2];
    for tri in &tris {
        for p in &tri.p {
            lo[0] = lo[0].min(p[0]);
            lo[1] = lo[1].min(p[1]);
            hi[0] = hi[0].max(p[0]);
            hi[1] = hi[1].max(p[1]);
        }
    }
    if !lo[0].is_finite() {
        lo = [-1.0, -1.0];
        hi = [1.0, 1.0];
    }
    let pad = 0.08;
    lo = [lo[0] - pad, lo[1] - pad];
    hi = [hi[0] + pad, hi[1] + pad];
    let w = width.max(1);
    let h = height.max(1);
    let mut depth = vec![f32::NEG_INFINITY; (w * h) as usize];
    let mut rgba = vec![0_u8; (w * h * 4) as usize];
    let mut reflected_sum = 0.0_f32;
    let mut through_sum = 0.0_f32;
    let mut coverage = 0_u32;
    for tri in &tris {
        let project = |p: [f32; 3]| {
            let u = (p[0] - lo[0]) / (hi[0] - lo[0]).max(1.0e-4);
            let v = (p[1] - lo[1]) / (hi[1] - lo[1]).max(1.0e-4);
            ((u * (w - 1) as f32), ((1.0 - v) * (h - 1) as f32), p[2])
        };
        let sheared = tri.p.map(|p| {
            let center = mul(add(add(tri.p[0], tri.p[1]), tri.p[2]), 1.0 / 3.0);
            let dp = [p[0] - center[0], p[1] - center[1], p[2] - center[2]];
            let moved = puff(dp, tri.n, view, puff_amount);
            add(center, moved)
        });
        let s = sheared.map(project);
        let min_x = s.iter().map(|p| p.0).fold(f32::MAX, f32::min).floor().max(0.0) as i32;
        let max_x = s
            .iter()
            .map(|p| p.0)
            .fold(f32::MIN, f32::max)
            .ceil()
            .min((w - 1) as f32) as i32;
        let min_y = s.iter().map(|p| p.1).fold(f32::MAX, f32::min).floor().max(0.0) as i32;
        let max_y = s
            .iter()
            .map(|p| p.1)
            .fold(f32::MIN, f32::max)
            .ceil()
            .min((h - 1) as f32) as i32;
        for py in min_y..=max_y {
            for px in min_x..=max_x {
                let (b0, b1, b2, inside) = bary(s[0], s[1], s[2], px as f32 + 0.5, py as f32 + 0.5);
                if !inside {
                    continue;
                }
                let z = s[0].2 * b0 + s[1].2 * b1 + s[2].2 * b2;
                let i = (py as u32 * w + px as u32) as usize;
                if z <= depth[i] {
                    continue;
                }
                depth[i] = z;
                let nol = tri.n[0] * light[0] + tri.n[1] * light[1] + tri.n[2] * light[2];
                let vol = view[0] * light[0] + view[1] * light[1] + view[2] * light[2];
                let through = through_face(tri.n, light);
                let parts = foliage_light(nol, through, vol);
                let albedo = [0.18 * tri.color[0], 0.42 * tri.color[1], 0.12 * tri.color[2]];
                let tint_r = (1.0 + (albedo[0].max(0.0).sqrt() - 1.0) * 0.8) * 2.4;
                let tint_g = (1.0 + (albedo[1].max(0.0).sqrt() - 1.0) * 0.8) * 2.4;
                let tint_b = (1.0 + (albedo[2].max(0.0).sqrt() - 1.0) * 0.8) * 2.4;
                let rgb = [
                    (albedo[0] * parts[0] + tint_r * parts[1] * 0.35).clamp(0.0, 1.0),
                    (albedo[1] * parts[0] + tint_g * parts[1] * 0.35).clamp(0.0, 1.0),
                    (albedo[2] * parts[0] + tint_b * parts[1] * 0.35).clamp(0.0, 1.0),
                ];
                let o = i * 4;
                rgba[o] = (rgb[0] * 255.0) as u8;
                rgba[o + 1] = (rgb[1] * 255.0) as u8;
                rgba[o + 2] = (rgb[2] * 255.0) as u8;
                rgba[o + 3] = 255;
                reflected_sum += parts[0];
                through_sum += parts[1];
                coverage += 1;
            }
        }
    }
    let sky = mesh
        .slots
        .iter()
        .filter(|s| s.kind == SlotKind::Leaf)
        .flat_map(|s| s.colors.iter().map(|c| c[3]))
        .filter(|s| s.is_finite())
        .collect::<Vec<_>>();
    let (sky_min, sky_max) = if sky.is_empty() {
        (1.0, 1.0)
    } else {
        (
            sky.iter().copied().fold(f32::MAX, f32::min),
            sky.iter().copied().fold(f32::MIN, f32::max),
        )
    };
    let stats = ShadeStats {
        reflected: if coverage == 0 {
            0.0
        } else {
            reflected_sum / coverage as f32
        },
        through: if coverage == 0 {
            0.0
        } else {
            through_sum / coverage as f32
        },
        sky_min,
        sky_max,
        coverage,
    };
    (stats, rgba)
}

fn bary(a: (f32, f32, f32), b: (f32, f32, f32), c: (f32, f32, f32), x: f32, y: f32) -> (f32, f32, f32, bool) {
    let denom = (b.1 - c.1) * (a.0 - c.0) + (c.0 - b.0) * (a.1 - c.1);
    if denom.abs() < 1.0e-8 {
        return (0.0, 0.0, 0.0, false);
    }
    let w0 = ((b.1 - c.1) * (x - c.0) + (c.0 - b.0) * (y - c.1)) / denom;
    let w1 = ((c.1 - a.1) * (x - c.0) + (a.0 - c.0) * (y - c.1)) / denom;
    let w2 = 1.0 - w0 - w1;
    (w0, w1, w2, w0 >= -0.01 && w1 >= -0.01 && w2 >= -0.01)
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xffff_ffff_u32;
    for &b in data {
        crc ^= u32::from(b);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

fn adler32(data: &[u8]) -> u32 {
    let mut a = 1_u32;
    let mut b = 0_u32;
    for &byte in data {
        a = (a + u32::from(byte)) % 65521;
        b = (b + a) % 65521;
    }
    (b << 16) | a
}

fn chunk(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(12 + data.len());
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    let mut crc_src = Vec::with_capacity(4 + data.len());
    crc_src.extend_from_slice(kind);
    crc_src.extend_from_slice(data);
    out.extend_from_slice(&crc32(&crc_src).to_be_bytes());
    out
}

/// An 8-bit RGBA PNG. The image data is stored uncompressed.
#[must_use]
pub fn encode_png(width: u32, height: u32, rgba: &[u8]) -> Vec<u8> {
    let w = width.max(1);
    let h = height.max(1);
    let stride = w as usize * 4;
    let mut raw = Vec::with_capacity((stride + 1) * h as usize);
    for y in 0..h as usize {
        raw.push(0);
        let start = y * stride;
        let end = (start + stride).min(rgba.len());
        if start < rgba.len() {
            raw.extend_from_slice(&rgba[start..end]);
        }
        if end - start < stride {
            raw.resize(raw.len() + stride - (end.saturating_sub(start)), 0);
        }
    }
    let mut zlib = Vec::with_capacity(raw.len() + 16);
    zlib.extend_from_slice(&[0x78, 0x01]);
    let mut offset = 0usize;
    while offset < raw.len() {
        let n = (raw.len() - offset).min(65535);
        let last = offset + n == raw.len();
        zlib.push(if last { 1 } else { 0 });
        zlib.extend_from_slice(&(n as u16).to_le_bytes());
        zlib.extend_from_slice(&(!n as u16).to_le_bytes());
        zlib.extend_from_slice(&raw[offset..offset + n]);
        offset += n;
    }
    zlib.extend_from_slice(&adler32(&raw).to_be_bytes());
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&w.to_be_bytes());
    ihdr.extend_from_slice(&h.to_be_bytes());
    ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
    let mut png = Vec::new();
    png.extend_from_slice(&[137, 80, 78, 71, 13, 10, 26, 10]);
    png.extend(chunk(b"IHDR", &ihdr));
    png.extend(chunk(b"IDAT", &zlib));
    png.extend(chunk(b"IEND", &[]));
    png
}

fn one(name: &'static str, mesh: &PlantMesh, light: [f32; 3], crown: bool) -> LookPreview {
    let mut mesh = mesh.clone();
    if crown {
        bake_crown_light(&mut mesh, CROWN_AO_STRENGTH, CROWN_NORMAL_BLEND);
    }
    let view = [0.0, 0.15, 1.0];
    let (stats, rgba) = shade_plant(&mesh, light, view, if crown { 0.45 } else { 0.0 }, 64, 64);
    LookPreview {
        name,
        png: encode_png(64, 64, &rgba),
        stats,
    }
}

/// Eight previews: palm and shrub, front-lit and back-lit, crown light off and on.
#[must_use]
pub fn preview_pngs() -> Vec<LookPreview> {
    let palm = palm_like();
    let shrub = shrub_like();
    let front = [0.0, 0.2, 1.0];
    let back = [0.0, 0.2, -1.0];
    vec![
        one("palm-front-off", &palm, front, false),
        one("palm-front-on", &palm, front, true),
        one("palm-back-off", &palm, back, false),
        one("palm-back-on", &palm, back, true),
        one("shrub-front-off", &shrub, front, false),
        one("shrub-front-on", &shrub, front, true),
        one("shrub-back-off", &shrub, back, false),
        one("shrub-back-on", &shrub, back, true),
    ]
}

/// Writes each preview as `<name>.png` under `dir`, atomically (a temporary file plus rename).
///
/// # Errors
///
/// Returns the I/O message when a directory or a file cannot be written.
#[cfg(test)]
fn write_previews(dir: &Path, frames: &[LookPreview]) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    for frame in frames {
        let path = dir.join(format!("{}.png", frame.name));
        let tmp = dir.join(format!("{}.png.tmp", frame.name));
        std::fs::write(&tmp, &frame.png).map_err(|e| e.to_string())?;
        std::fs::rename(&tmp, &path).map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    #[test]
    fn front_light_reflects_and_back_light_transmits() {
        let started = std::time::Instant::now();
        let frames = preview_pngs();
        let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
        eprintln!("botanic preview bake+raster {elapsed_ms:.2} ms");
        let front = frames.iter().find(|f| f.name == "shrub-front-on").expect("front");
        let back = frames.iter().find(|f| f.name == "shrub-back-on").expect("back");
        assert!(
            front.stats.coverage > 8,
            "front coverage {}",
            front.stats.coverage
        );
        assert!(back.stats.coverage > 8, "back coverage {}", back.stats.coverage);
        assert!(
            front.stats.reflected > front.stats.through,
            "front reflected {} through {}",
            front.stats.reflected,
            front.stats.through
        );
        assert!(
            back.stats.through > back.stats.reflected,
            "back through {} reflected {}",
            back.stats.through,
            back.stats.reflected
        );
        assert!(front.stats.sky_min < front.stats.sky_max, "{:?}", front.stats);
        assert!(
            front.stats.sky_min < 0.9,
            "dense shrub sky min {}",
            front.stats.sky_min
        );
        assert!(front.png.starts_with(&[137, 80, 78, 71, 13, 10, 26, 10]));
        let dir = regia_test_utils::unique_temp_dir("botanic-preview");
        write_previews(&dir, &frames).expect("write preview");
        let saved = std::fs::read(dir.join("palm-front-on.png")).expect("read png");
        assert!(saved.starts_with(&[137, 80, 78, 71]));
        if let Some(extra) = std::env::var_os("REGIA_BOTANIC_PREVIEW") {
            write_previews(Path::new(&extra), &frames).expect("write REGIA_BOTANIC_PREVIEW");
        }
    }

    #[test]
    fn puff_zero_matches_the_unpuffed_card() {
        let dp = [1.0, 0.0, 0.0];
        let moved = puff(dp, [0.0, 0.0, 1.0], [0.6, 0.0, 0.8], 0.0);
        for k in 0..3 {
            assert!((moved[k] - dp[k]).abs() < 1.0e-6);
        }
    }
}
