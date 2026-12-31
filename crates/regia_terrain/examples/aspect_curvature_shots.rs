// SPDX-License-Identifier: MPL-2.0
//! Writes albedo and layer-mask PNGs for a `.terrain.layers.ron` file on a synthetic ridge.
//!
//! The ridge runs along X, peaks at 100 m and falls at 0.7 m per metre of |Z|. +Z is north.
//! That slope sits inside the sample snow and grass `slope_max` of 0.9 rad, and the crest's
//! 4 m curvature stays above the rock layer's 0.3 threshold.
//! The albedo path is the reference bake (`weights_full`, per-layer curvature radius). The mask
//! path paints the winning layers in saturated colours so a filter's placement is obvious.
//! A second pair clears `aspect` and `curvature` (the v5 look).

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use regia_terrain::{TerrainLayers, TerrainMap};

const RES: u32 = 256;

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    let Some(layers_path) = args.next() else {
        eprintln!("usage: aspect_curvature_shots <layers.ron> <out-dir>");
        return ExitCode::from(2);
    };
    let Some(out_dir) = args.next() else {
        eprintln!("usage: aspect_curvature_shots <layers.ron> <out-dir>");
        return ExitCode::from(2);
    };
    if let Err(err) = run(Path::new(&layers_path), Path::new(&out_dir)) {
        eprintln!("aspect_curvature_shots: {err}");
        return ExitCode::from(1);
    }
    ExitCode::SUCCESS
}

fn run(layers_path: &Path, out_dir: &Path) -> Result<(), String> {
    let text = std::fs::read_to_string(layers_path)
        .map_err(|err| format!("read {}: {err}", layers_path.display()))?;
    let on = TerrainLayers::from_ron(&text).map_err(|err| err.to_string())?;
    let mut off = on.clone();
    for layer in &mut off.layers {
        layer.aspect = None;
        layer.curvature = None;
    }
    let map = ridge().map_err(|err| err.to_string())?;
    std::fs::create_dir_all(out_dir).map_err(|err| format!("create {}: {err}", out_dir.display()))?;
    write_pair(&map, &on, &out_dir.join("filters-on"))?;
    write_pair(&map, &off, &out_dir.join("filters-off"))?;
    Ok(())
}

fn ridge() -> Result<TerrainMap, regia_terrain::sampler::TerrainMapError> {
    let n = 129u32;
    let world = 128.0f32;
    let heights: Vec<f32> = (0..n * n)
        .map(|i| {
            let row = i / n;
            let z = (row as f32 / (n - 1) as f32 - 0.5) * world;
            100.0 - 0.7 * z.abs()
        })
        .collect();
    TerrainMap::from_heights(n, n, heights, world, 1.0, 0.0)
}

fn write_pair(map: &TerrainMap, layers: &TerrainLayers, stem: &Path) -> Result<(), String> {
    let (albedo, mask) = bake(map, layers);
    write_png(&png_path(stem, "albedo"), RES, RES, &albedo)?;
    write_png(&png_path(stem, "mask"), RES, RES, &mask)?;
    println!("{}", stem.display());
    report(map, layers);
    Ok(())
}

fn png_path(stem: &Path, kind: &str) -> PathBuf {
    let mut name = stem.file_name().map(|s| s.to_os_string()).unwrap_or_default();
    name.push(format!("-{kind}.png"));
    stem.with_file_name(name)
}

fn bake(map: &TerrainMap, layers: &TerrainLayers) -> (Vec<u8>, Vec<u8>) {
    let (lo, hi) = map.min_max_height();
    let range = Some([lo, hi]);
    let origin = map.sample_to_world(0, 0);
    let far = map.sample_to_world(map.width() - 1, map.height() - 1);
    let tints: Vec<[f32; 3]> = layers.layers.iter().map(|layer| layer.albedo).collect();
    let mut albedo = Vec::with_capacity((RES * RES * 4) as usize);
    let mut mask = Vec::with_capacity((RES * RES * 4) as usize);
    for j in 0..RES {
        for i in 0..RES {
            let x = origin[0] + (far[0] - origin[0]) * (i as f32 + 0.5) / RES as f32;
            let z = origin[1] + (far[1] - origin[1]) * (j as f32 + 0.5) / RES as f32;
            let normal = map.normal_at(x, z);
            let slope = normal[1].clamp(-1.0, 1.0).acos();
            let weights = layers.weights_full(
                slope,
                map.sample_bilinear(x, z),
                map.aspect_at(x, z),
                |radius_m| map.curvature_at(x, z, radius_m),
                range,
            );
            push_albedo(&mut albedo, &weights, &tints);
            push_mask(&mut mask, &weights);
        }
    }
    (albedo, mask)
}

fn push_albedo(out: &mut Vec<u8>, weights: &[f32], tints: &[[f32; 3]]) {
    let mut rgb = [0.0f32; 3];
    for (weight, tint) in weights.iter().zip(tints) {
        for channel in 0..3 {
            rgb[channel] += weight * tint[channel];
        }
    }
    for value in rgb {
        out.push((linear_to_srgb(value) * 255.0 + 0.5) as u8);
    }
    out.push(255);
}

/// Saturated stand-ins: grass green, rock orange, snow white. Index 0, 1, 2 of the sample stack.
fn push_mask(out: &mut Vec<u8>, weights: &[f32]) {
    const DEBUG: [[u8; 3]; 3] = [[40, 150, 45], [170, 100, 55], [245, 245, 255]];
    let mut rgb = [0.0f32; 3];
    for (index, weight) in weights.iter().enumerate() {
        let tint = DEBUG.get(index).copied().unwrap_or([180, 180, 180]);
        for channel in 0..3 {
            rgb[channel] += weight * f32::from(tint[channel]);
        }
    }
    for value in rgb {
        out.push(value.round().clamp(0.0, 255.0) as u8);
    }
    out.push(255);
}

fn report(map: &TerrainMap, layers: &TerrainLayers) {
    let (lo, hi) = map.min_max_height();
    let range = Some([lo, hi]);
    // A few metres off the crest on each flank, and on the crest itself.
    let probes = [("north-flank", 16.0f32), ("south-flank", -16.0), ("crest", 0.0)];
    for (name, z) in probes {
        let normal = map.normal_at(0.0, z);
        let slope = normal[1].clamp(-1.0, 1.0).acos();
        let weights = layers.weights_full(
            slope,
            map.sample_bilinear(0.0, z),
            map.aspect_at(0.0, z),
            |radius_m| map.curvature_at(0.0, z, radius_m),
            range,
        );
        let snow = weights.get(2).copied().unwrap_or(0.0);
        let rock = weights.get(1).copied().unwrap_or(0.0);
        println!(
            "  {name} z={z}: slope={slope:.3} aspect={:.1} snow={snow:.3} rock={rock:.3} h={:.1}",
            map.aspect_at(0.0, z),
            map.sample_bilinear(0.0, z)
        );
    }
}

fn linear_to_srgb(value: f32) -> f32 {
    let value = value.clamp(0.0, 1.0);
    if value <= 0.003_130_8 {
        value * 12.92
    } else {
        1.055 * value.powf(1.0 / 2.4) - 0.055
    }
}

fn write_png(path: &Path, width: u32, height: u32, rgba: &[u8]) -> Result<(), String> {
    let tmp = path.with_extension("png.tmp");
    let file = std::fs::File::create(&tmp).map_err(|err| format!("create {}: {err}", tmp.display()))?;
    let mut encoder = png::Encoder::new(std::io::BufWriter::new(file), width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder
        .write_header()
        .map_err(|err| format!("png header {}: {err}", path.display()))?;
    writer
        .write_image_data(rgba)
        .map_err(|err| format!("png data {}: {err}", path.display()))?;
    drop(writer);
    std::fs::rename(&tmp, path).map_err(|err| format!("rename {}: {err}", path.display()))
}
