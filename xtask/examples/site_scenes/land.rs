// SPDX-License-Identifier: MPL-2.0
//! The headland both stills share: a generated coast (heights, layer stack, grass classes) with
//! the sea toward −Z and the land rising toward +Z.

use anyhow::{Context, Result, anyhow};
use regia_terrain::noise::value_noise2;
use regia_terrain::{
    GrassClass, GrassLayerRule, GrassSet, LayerDesc, LayerTextures, MacroBake, MaterialParams, Rgba8Image,
    TerrainLayers, TerrainMap, TerrainMaterial,
};

use crate::stone;

/// Edge of the generated map, metres.
pub const WORLD_M: f32 = 1536.0;
/// Heightfield samples per side (0.75 m apart).
const SAMPLES: u32 = 2049;
/// Heights the map stays within, metres.
pub const HEIGHT_RANGE: [f32; 2] = [-24.0, 232.0];
/// Center of the level pad the masonry stands on, world XZ.
pub const PAD: [f32; 2] = [52.0, 96.0];
/// Radius of the pad that is exactly level, metres.
pub const PAD_FLAT_M: f32 = 15.0;
/// Radius at which the pad has blended back into the land, metres.
const PAD_BLEND_M: f32 = 34.0;
/// Height of the pad, metres above the sea.
pub const PAD_Y: f32 = 15.0;

/// Hermite step from `a` to `b`.
pub fn smooth(a: f32, b: f32, v: f32) -> f32 {
    let t = ((v - a) / (b - a)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// `octaves` of value noise in −1..1, the first at `wavelength` metres.
pub fn fbm(x: f32, z: f32, wavelength: f32, octaves: u32, seed: u32) -> f32 {
    let (mut sum, mut weight, mut total) = (0.0, 1.0, 0.0);
    let mut frequency = 1.0 / wavelength;
    for octave in 0..octaves {
        // Each octave is turned so the lattice axes of the octaves never line up.
        let (s, c) = (octave as f32 * 1.1).sin_cos();
        let (u, v) = ((x * c - z * s) * frequency, (x * s + z * c) * frequency);
        sum += weight * (value_noise2(u, v, seed.wrapping_add(octave * 131)) * 2.0 - 1.0);
        total += weight;
        weight *= 0.5;
        frequency *= 2.03;
    }
    sum / total
}

fn bump(x: f32, center: f32, half_width: f32) -> f32 {
    let t = (x - center) / half_width;
    (-t * t).exp()
}

/// How much of the coast at `x` is cliff (0 beach, 1 headland).
fn cliff_share(x: f32) -> f32 {
    (bump(x, -262.0, 78.0) * 1.25 + bump(x, -640.0, 150.0) * 1.3 + bump(x, 330.0, 110.0) * 1.2).min(1.0)
}

/// Shoreline position along Z at `x`: headlands reach out to sea, the bays between them recede.
fn shore_z(x: f32) -> f32 {
    -165.0 * bump(x, -262.0, 72.0) - 330.0 * bump(x, -640.0, 150.0) - 150.0 * bump(x, 330.0, 100.0)
        + 26.0 * bump(x, -110.0, 60.0)
        + 3.0 * (x * 0.045).sin()
        + 1.4 * (x * 0.13 + 0.6).sin()
}

/// Generated height at `(x, z)` before erosion, metres above the sea.
fn raw_height(x: f32, z: f32) -> f32 {
    let cliff = cliff_share(x);
    let ragged = fbm(x, z, 70.0, 4, 11) * 30.0 + fbm(x, z, 14.0, 3, 12) * 5.0;
    let inland = z - shore_z(x) + ragged * cliff;
    let beach = if inland < 0.0 {
        (inland * 0.055).max(-18.0)
    } else {
        let face = inland.min(30.0) * 0.062;
        let dune = smooth(26.0, 62.0, inland) * (9.5 + 3.5 * fbm(x, z, 36.0, 3, 21));
        face + dune
    };
    let rock = if inland < 0.0 {
        (inland * 0.35).max(-18.0)
    } else {
        // Two ledges break the face, as harder beds do.
        let top = 40.0 + 16.0 * fbm(x, z, 110.0, 3, 31);
        let t = 0.5 * smooth(0.0, 13.0, inland)
            + 0.28 * smooth(17.0, 31.0, inland)
            + 0.22 * smooth(38.0, 80.0, inland);
        top * t + fbm(x, z, 9.0, 3, 33) * 2.4 * smooth(2.0, 12.0, inland)
    };
    let coast = beach + (rock - beach) * smooth(0.18, 0.72, cliff);
    let ridge = 1.0 - fbm(x, z, 260.0, 5, 41).abs() * 1.7;
    let hills = smooth(110.0, 620.0, inland) * (70.0 + 120.0 * ridge.max(0.0).powi(2));
    let knolls = smooth(60.0, 160.0, inland) * fbm(x, z, 58.0, 4, 51) * 5.0;
    // Stacks: what is left of the headland's old tip.
    let mut stacks = -20.0_f32;
    for (cx, cz, radius, top) in [
        (-236.0, -196.0, 13.0, 27.0),
        (-262.0, -228.0, 9.0, 17.0),
        (-205.0, -176.0, 7.0, 9.0),
    ] {
        let warp = 1.0 + 0.35 * fbm(x, z, 9.0, 3, 61);
        let reach = (x - cx).hypot(z - cz) / (radius * warp);
        let cap = top * (1.0 + 0.16 * fbm(x, z, 6.0, 3, 62));
        stacks = stacks.max(-20.0 + (cap + 20.0) * (1.0 - smooth(0.62, 1.22, reach)));
    }
    let land = coast + hills + knolls;
    let pad = 1.0 - smooth(PAD_FLAT_M, PAD_BLEND_M, (x - PAD[0]).hypot(z - PAD[1]));
    let land = land + (PAD_Y - land) * pad;
    land.max(stacks)
}

/// Builds the heightfield: the analytic coast, then droplet erosion over the hills.
///
/// # Errors
///
/// The terrain crate's own map error.
pub fn build_map() -> Result<TerrainMap> {
    let spacing = WORLD_M / (SAMPLES - 1) as f32;
    let at = |i: u32| i as f32 * spacing - WORLD_M * 0.5;
    let raw: Vec<f32> = (0..SAMPLES * SAMPLES)
        .map(|i| raw_height(at(i % SAMPLES), at(i / SAMPLES)))
        .collect();
    let mut eroded = raw.clone();
    lookdev::erosion::hydraulic_erode(&mut eroded, SAMPLES, SAMPLES, 420_000, 90, 1.1, 77);
    lookdev::erosion::thermal_erode(&mut eroded, SAMPLES, SAMPLES, 1.25 * spacing, 0.3, 3);
    // Erosion belongs to the land above the beach: the bed under the surf and the level pad
    // keep their generated heights, so the shore profile and the masonry's footing stay exact.
    let heights: Vec<f32> = raw
        .iter()
        .zip(&eroded)
        .enumerate()
        .map(|(i, (&before, &after))| {
            let (x, z) = (at(i as u32 % SAMPLES), at(i as u32 / SAMPLES));
            let off_pad = smooth(PAD_FLAT_M, PAD_BLEND_M, (x - PAD[0]).hypot(z - PAD[1]));
            before + (after - before) * smooth(3.0, 9.0, before) * off_pad
        })
        .collect();
    // The heights are metres already; the range only normalizes them for the macro tint.
    let [low, high] = HEIGHT_RANGE;
    TerrainMap::from_heights(SAMPLES, SAMPLES, heights, WORLD_M, high - low, low)
        .map_err(|e| anyhow!("coast heightfield: {e}"))
}

/// Layer index of the grass layer in [`layers`].
const GRASS_LAYER: u8 = 1;

/// Beach sand, turf, scree and cliff rock.
pub fn layers() -> TerrainLayers {
    let layer = |name: &str, albedo: [f32; 3], tiling: f32, slope: [f32; 2], altitude: [f32; 2]| LayerDesc {
        name: name.to_string(),
        albedo,
        roughness: 0.92,
        tiling,
        slope_min: slope[0],
        slope_max: slope[1],
        altitude_min: altitude[0],
        altitude_max: altitude[1],
        blend_sharpness: 0.22,
        triplanar: true,
        height_blend: 0.75,
        detail_normal_strength: 1.0,
        ..LayerDesc::ground()
    };
    TerrainLayers {
        layers: vec![
            layer("sand", [0.80, 0.77, 0.72], 0.42, [0.0, 0.62], [-60.0, 4.4]),
            layer("turf", [1.0, 0.84, 0.88], 0.38, [0.0, 0.60], [3.6, 400.0]),
            layer("scree", [0.86, 0.80, 0.72], 0.40, [0.46, 0.80], [1.5, 400.0]),
            layer("cliff", [1.0, 0.96, 0.90], 0.16, [0.70, 1.60], [-60.0, 400.0]),
        ],
        ..TerrainLayers::default()
    }
}

fn texture_path(name: &str) -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../starter-content/core/textures")
        .join(format!("{name}.png"))
}

fn open_texture(name: &str) -> Result<image::RgbaImage> {
    let path = texture_path(name);
    Ok(image::open(&path)
        .with_context(|| format!("reading {}", path.display()))?
        .to_rgba8())
}

/// Edge of every terrain layer texture, texels: the layers share one texture array.
pub const LAYER_TEXELS: u32 = stone::TEXELS;

/// Texture set of each layer of [`layers`]: a starter-content name, or `stone` for the generated one.
const SETS: [&str; 4] = ["sand", "grass", "gravel", "stone"];

/// The textures of layer `index` of [`layers`], all of one size.
///
/// # Errors
///
/// A missing starter-content texture.
pub fn layer_set(index: usize) -> Result<LayerTextures> {
    let name = SETS[index];
    if name == "stone" {
        let maps = stone::maps();
        return Ok(LayerTextures {
            albedo: stone::image(&maps.albedo),
            normal: stone::image(&maps.normal),
            height: stone::image(&maps.height),
            orm: stone::image(&maps.orm),
            use_orm: true,
        });
    }
    let load = |kind: &str| -> Result<Rgba8Image> {
        let mut image = open_texture(&format!("terrain_{name}_{kind}"))?;
        if image.dimensions() != (LAYER_TEXELS, LAYER_TEXELS) {
            let filter = image::imageops::FilterType::CatmullRom;
            image = image::imageops::resize(&image, LAYER_TEXELS, LAYER_TEXELS, filter);
        }
        Ok(Rgba8Image {
            width: LAYER_TEXELS,
            height: LAYER_TEXELS,
            data: image.into_raw(),
        })
    };
    Ok(LayerTextures {
        albedo: load("albedo")?,
        normal: load("normal")?,
        height: load("height")?,
        orm: load("orm")?,
        use_orm: true,
    })
}

/// The terrain material over [`layers`].
///
/// # Errors
///
/// A missing texture.
pub fn material(map: &TerrainMap) -> Result<TerrainMaterial> {
    Ok(TerrainMaterial {
        layers: (0..SETS.len())
            .map(|index| layer_set(index).map(Some))
            .collect::<Result<Vec<_>>>()?,
        macro_set: MacroBake::from_heightfield(map, 4, 512, 909).ok(),
        params: MaterialParams {
            macro_world_size: WORLD_M,
            anti_tiling_cell: 4.0,
            ..MaterialParams::default()
        },
    })
}

/// Coastal turf: a short meadow everywhere on the turf layer and taller tussocks on the dunes.
pub fn grass() -> GrassSet {
    let turf = |density: f32, height: f32| {
        vec![GrassLayerRule {
            layer: GRASS_LAYER,
            density,
            green: 0.25,
            height,
        }]
    };
    GrassSet {
        seed: 5,
        classes: vec![
            GrassClass {
                name: "turf".into(),
                layers: turf(1.0, 1.0),
                density: 26.0,
                blades: 12,
                blade_height: [0.07, 0.20],
                blade_width: 0.006,
                clump_radius: 0.13,
                noise_scale: 9.0,
                noise_amount: 0.35,
                height_min: 4.2,
                base_color: [0.055, 0.062, 0.026],
                tip_color: [0.23, 0.215, 0.10],
                range: 160.0,
                ..GrassClass::summer()
            },
            GrassClass {
                name: "tussock".into(),
                layers: turf(1.0, 1.0),
                density: 3.2,
                blades: 16,
                blade_height: [0.35, 0.85],
                blade_width: 0.007,
                clump_radius: 0.16,
                lean: 0.55,
                bend: 0.6,
                noise_scale: 14.0,
                noise_amount: 0.9,
                height_min: 3.2,
                base_color: [0.07, 0.085, 0.03],
                tip_color: [0.36, 0.31, 0.15],
                green_fraction: 0.35,
                range: 220.0,
                exclusions: vec![regia_terrain::ScatterExclusion {
                    points: vec![PAD],
                    radius: 11.0,
                }],
                ..GrassClass::summer()
            },
        ],
        ..GrassSet::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_pad_is_level_and_the_sea_lies_toward_negative_z() {
        for (dx, dz) in [(0.0, 0.0), (10.0, 0.0), (0.0, -14.0), (-9.0, 9.0)] {
            assert!((raw_height(PAD[0] + dx, PAD[1] + dz) - PAD_Y).abs() < 1e-3);
        }
        assert!(raw_height(20.0, -60.0) < -1.0);
        assert!(raw_height(20.0, 70.0) > 5.0);
    }
}
