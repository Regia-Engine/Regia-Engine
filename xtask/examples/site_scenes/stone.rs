// SPDX-License-Identifier: MPL-2.0
//! A tileable weathered-limestone surface generated from noise: crevices, pits, mineral grain and
//! lichen. The boulders, the wall and the cliff layer share it.

use std::sync::OnceLock;

use anyhow::{Context, Result};
use regia_render::{LabMaterial, LabTexture};
use regia_terrain::Rgba8Image;
use regia_terrain::noise::hash2;

use crate::land::smooth;

/// Edge of the generated maps, texels.
pub const TEXELS: u32 = 1024;

/// RGBA8 maps of the stone, all `TEXELS` square.
pub struct StoneMaps {
    /// sRGB albedo.
    pub albedo: Vec<u8>,
    /// Tangent-space normal, green toward −V.
    pub normal: Vec<u8>,
    /// Occlusion, roughness and metalness.
    pub orm: Vec<u8>,
    /// Height as grey.
    pub height: Vec<u8>,
}

/// Value noise in −1..1 that repeats every `period` lattice cells.
fn tiled(u: f32, v: f32, period: i32, seed: u32) -> f32 {
    let (x, y) = (u * period as f32, v * period as f32);
    let (xi, yi) = (x.floor() as i32, y.floor() as i32);
    let ease = |t: f32| t * t * t * (t * (t * 6.0 - 15.0) + 10.0);
    let (fx, fy) = (ease(x - x.floor()), ease(y - y.floor()));
    let at = |i: i32, j: i32| hash2((xi + i).rem_euclid(period), (yi + j).rem_euclid(period), seed);
    let top = at(0, 0) + (at(1, 0) - at(0, 0)) * fx;
    let bottom = at(0, 1) + (at(1, 1) - at(0, 1)) * fx;
    (top + (bottom - top) * fy) * 2.0 - 1.0
}

/// Octaves of [`tiled`], the first with `period` cells across the tile.
fn octaves(u: f32, v: f32, period: i32, count: u32, seed: u32) -> f32 {
    let (mut sum, mut weight, mut total) = (0.0, 1.0, 0.0);
    for octave in 0..count {
        // Shifting each octave keeps the lattice points of the octaves apart.
        let shift = 0.137 * octave as f32;
        sum += weight * tiled(u + shift, v + shift * 1.7, period << octave, seed + octave * 57);
        total += weight;
        weight *= 0.55;
    }
    sum / total
}

fn generate() -> StoneMaps {
    let count = (TEXELS * TEXELS) as usize;
    let (mut height, mut crevice, mut pitted) = (vec![0.0_f32; count], vec![0.0; count], vec![0.0; count]);
    let coordinates = |i: usize| {
        let i = i as u32;
        (
            (i % TEXELS) as f32 / TEXELS as f32,
            (i / TEXELS) as f32 / TEXELS as f32,
        )
    };
    for i in 0..count {
        let (u, v) = coordinates(i);
        let (wu, wv) = (
            u + 0.045 * octaves(u, v, 5, 3, 901),
            v + 0.045 * octaves(u, v, 5, 3, 902),
        );
        let line = |period, width, seed| 1.0 - smooth(0.0, width, octaves(wu, wv, period, 4, seed).abs());
        let patchy = smooth(-0.15, 0.35, octaves(u, v, 4, 2, 903));
        crevice[i] = (line(3, 0.030, 904) * patchy).max(0.55 * line(7, 0.045, 905) * (1.0 - patchy));
        pitted[i] =
            smooth(0.38, 0.75, octaves(u, v, 40, 2, 906)) * smooth(-0.2, 0.4, octaves(u, v, 6, 2, 907));
        height[i] = 0.55 + 0.30 * octaves(wu, wv, 4, 4, 908) + 0.13 * octaves(wu, wv, 22, 4, 909)
            - 0.20 * crevice[i]
            - 0.09 * pitted[i]
            + 0.035 * octaves(u, v, 128, 2, 910);
    }
    let mut maps = StoneMaps {
        albedo: Vec::with_capacity(count * 4),
        normal: Vec::with_capacity(count * 4),
        orm: Vec::with_capacity(count * 4),
        height: Vec::with_capacity(count * 4),
    };
    let byte = |value: f32| (value.clamp(0.0, 1.0) * 255.0).round() as u8;
    let size = TEXELS as usize;
    for i in 0..count {
        let (u, v) = coordinates(i);
        let (x, y) = (i % size, i / size);
        let dx = height[y * size + (x + 1) % size] - height[y * size + (x + size - 1) % size];
        let dy = height[((y + 1) % size) * size + x] - height[((y + size - 1) % size) * size + x];
        let slope = 11.0;
        let (nx, ny) = (-dx * slope, dy * slope);
        let length = (nx * nx + ny * ny + 1.0).sqrt();
        maps.normal.extend([
            byte(0.5 + 0.5 * nx / length),
            byte(0.5 + 0.5 * ny / length),
            byte(0.5 + 0.5 / length),
            255,
        ]);

        let raised = smooth(0.30, 0.80, height[i]);
        let mineral = tiled(u, v, 300, 911);
        let tone = (0.80 + 0.26 * raised + 0.10 * octaves(u, v, 3, 3, 912) + 0.07 * mineral)
            * (1.0 - 0.50 * crevice[i])
            * (1.0 - 0.28 * pitted[i]);
        let rust = smooth(0.05, 0.60, octaves(u, v, 5, 4, 913)) * 0.45;
        let lichen =
            smooth(0.16, 0.34, octaves(u, v, 9, 5, 914)) * smooth(0.0, 0.3, octaves(u, v, 3, 2, 915)) * 0.55;
        let mix = |a: [f32; 3], b: [f32; 3], t: f32| {
            [
                a[0] + (b[0] - a[0]) * t,
                a[1] + (b[1] - a[1]) * t,
                a[2] + (b[2] - a[2]) * t,
            ]
        };
        let base = mix([0.545, 0.530, 0.500], [0.560, 0.480, 0.385], rust);
        let color = mix(base.map(|c| c * tone), [0.640, 0.635, 0.545], lichen);
        maps.albedo
            .extend([byte(color[0]), byte(color[1]), byte(color[2]), 255]);
        maps.orm.extend([
            byte(1.0 - 0.55 * crevice[i] - 0.30 * pitted[i] - 0.18 * (1.0 - raised)),
            byte(0.86 + 0.08 * mineral + 0.06 * lichen),
            0,
            255,
        ]);
        let grey = byte(height[i]);
        maps.height.extend([grey, grey, grey, 255]);
    }
    maps
}

/// The maps, generated once.
pub fn maps() -> &'static StoneMaps {
    static MAPS: OnceLock<StoneMaps> = OnceLock::new();
    MAPS.get_or_init(generate)
}

/// `data` as a terrain layer image.
pub fn image(data: &[u8]) -> Rgba8Image {
    Rgba8Image {
        width: TEXELS,
        height: TEXELS,
        data: data.to_vec(),
    }
}

/// `image` encoded as a PNG file.
///
/// # Errors
///
/// The encoder's own error.
pub fn png(image: &Rgba8Image) -> Result<Vec<u8>> {
    let mut out = std::io::Cursor::new(Vec::new());
    image::write_buffer_with_format(
        &mut out,
        &image.data,
        image.width,
        image.height,
        image::ColorType::Rgba8,
        image::ImageFormat::Png,
    )
    .context("encoding a PNG")?;
    Ok(out.into_inner())
}

/// The stone as a mesh material.
pub fn material(tint: [f32; 3], roughness: f32) -> LabMaterial {
    let texture = |data: &[u8]| {
        Some(LabTexture {
            width: TEXELS,
            height: TEXELS,
            rgba: data.to_vec(),
        })
    };
    LabMaterial {
        base_color: [tint[0], tint[1], tint[2], 1.0],
        roughness,
        normal_scale: 1.0,
        albedo: texture(&maps().albedo),
        normal_map: texture(&maps().normal),
        occlusion_map: texture(&maps().orm),
        orm_packed: true,
        ..LabMaterial::EMPTY
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_noise_repeats_across_the_tile_edge() {
        for i in 0..20 {
            let v = i as f32 / 20.0;
            assert!((octaves(0.0, v, 5, 4, 3) - octaves(1.0, v, 5, 4, 3)).abs() < 1e-3);
            assert!((octaves(v, 0.0, 7, 4, 3) - octaves(v, 1.0, 7, 4, 3)).abs() < 1e-3);
        }
    }
}
