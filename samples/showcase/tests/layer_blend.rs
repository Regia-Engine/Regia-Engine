// SPDX-License-Identifier: MIT-0
//! Grass-to-rock slope blending on the GPU: no hard line across the authored transition.
//!
//! A synthetic hillside whose slope grows linearly along +X (0.45 rad at x = 0, 0.004 rad a metre) and is
//! constant along Z, with two layers whose slope bands overlap exactly like the example scene's grass and rock
//! (grass 0–0.55 rad, rock 0.35–1.6 rad). Every slope iso-line is a line of constant X, so a hard transition
//! is a straight column edge in a top-down frame; a continuous one is a smooth column profile. Each frame is
//! reduced to its column-mean profile over the middle rows, box-filtered over `BOX` columns (the noise
//! height maps tile along the rows, so the column means keep their pattern until it is filtered), and the
//! largest second difference of that profile (`|P[c] − (P[c−S] + P[c+S]) / 2|`, S = `STRIDE`) is compared
//! with the profile's range. A step narrower than the box reads about half the range; a ramp `W` columns
//! wide reads about `range · STRIDE / (2W)`, so the 0.3 bar passes ramps wider than about 27 columns.
//!
//! Checked: the layer-weight, albedo, shading-normal and lit views, near (60 m) and far (120 m) above the
//! slope, for the plain blend, a triplanar rock layer and height-blended layers with noise height maps. A
//! negative control leaves a slope gap between the bands (grass 0–0.40, rock 0.50–1.6): ground no layer
//! covers falls back to layer 0 at full weight, so the frame must show the hard line the metric detects.
//!
//! Lavapipe (or whatever adapter the machine has); without any GPU adapter the tests print a note and pass,
//! like the other render tests. No golden image: each check is a statistic of the frame. With
//! `REGIA_DUMP_DIR` set, every frame is also written there as a PNG.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::path::Path;

use common::{JobSpec, run};
use regia_render::RenderDevice;
use regia_test_utils::unique_temp_dir;
use serde_json::json;
use showcase::scene::{LayerMaterial, MANIFEST_NAME, Manifest, MaterialSet, ReliefSpec};

/// Heightfield side, samples.
const SIDE: u32 = 129;
/// Map width, metres (2 m a sample).
const WIDTH: f32 = 256.0;
/// Slope at x = 0, radians: the middle of the example's grass/rock overlap.
const SLOPE_MID: f32 = 0.45;
/// Slope growth along +X, radians a metre: the 0.35–0.55 rad overlap spans x = −25..25 m.
const SLOPE_RATE: f32 = 0.004;
/// Height of the brightest heightfield sample, metres.
const HEIGHT_SCALE: f32 = 160.0;
/// Box filter width of the column profile, pixels.
const BOX: usize = 16;
/// Second-difference stride of the filtered profile, pixels.
const STRIDE: usize = 16;
/// Largest second difference of a continuous transition, as a fraction of the profile range.
const CONTINUOUS_MAX: f32 = 0.3;
/// Smallest second difference of the negative control's hard line, as a fraction of the range.
const HARD_LINE_MIN: f32 = 0.4;
/// Fixed EV100 for the debug views. The terrain scales a debug view by the sun's radiance (a white
/// Lambertian surface under the sun), so the views read at a sunlit exposure; the lit frame's auto
/// exposure or a low EV saturates them to a flat white frame.
const DEBUG_VIEW_EV: f32 = showcase::app::PLAIN_EXPOSURE_EV;
/// Smallest profile range a capture must show to be measured at all (8-bit levels).
const MIN_RANGE: f32 = 8.0;

/// One blend case of the slope scene.
#[derive(Clone, Copy)]
struct Case {
    name: &'static str,
    /// Grass slope band, radians.
    grass: (f32, f32),
    /// Rock slope band, radians.
    rock: (f32, f32),
    /// Rock projected triplanar.
    triplanar: bool,
    /// Grass and rock `height_blend`; non-zero cases get noise height maps.
    height_blend: (f32, f32),
}

const PLAIN: Case = Case {
    name: "plain",
    grass: (0.0, 0.55),
    rock: (0.35, 1.6),
    triplanar: false,
    height_blend: (0.0, 0.0),
};
const TRIPLANAR: Case = Case {
    name: "triplanar",
    triplanar: true,
    ..PLAIN
};
const HEIGHT_BLEND: Case = Case {
    name: "height_blend",
    triplanar: true,
    height_blend: (0.7, 1.0),
    ..PLAIN
};
const GAP: Case = Case {
    name: "gap",
    grass: (0.0, 0.40),
    rock: (0.50, 1.6),
    ..PLAIN
};

/// Slope at world `x`, radians.
fn slope_at(x: f32) -> f32 {
    (SLOPE_MID + SLOPE_RATE * x).clamp(0.0, 1.2)
}

/// Ground heights along X (one per sample column), metres, rising from 0 at x = −WIDTH/2.
fn heights() -> Vec<f32> {
    let cell = WIDTH / (SIDE - 1) as f32;
    let mut out = Vec::with_capacity(SIDE as usize);
    let mut h = 0.0f32;
    for col in 0..SIDE {
        let x = col as f32 * cell - WIDTH * 0.5;
        if col > 0 {
            // Midpoint rule over the cell so the drawn slope at x matches `slope_at`.
            h += slope_at(x - cell * 0.5).tan() * cell;
        }
        out.push(h);
    }
    out
}

/// Ground height at x = 0, metres.
fn ground_mid() -> f32 {
    heights()[(SIDE / 2) as usize]
}

fn write_png(path: &Path, width: u32, height: u32, color: png::ColorType, depth: png::BitDepth, data: &[u8]) {
    let file = std::fs::File::create(path).expect("png file");
    let mut encoder = png::Encoder::new(std::io::BufWriter::new(file), width, height);
    encoder.set_color(color);
    encoder.set_depth(depth);
    let mut writer = encoder.write_header().expect("png header");
    writer.write_image_data(data).expect("png data");
}

/// A solid RGB layer texture of grey `v`.
fn solid(path: &Path, v: u8) {
    let n = 64u32;
    let data: Vec<u8> = (0..n * n).flat_map(|_| [v, v, v]).collect();
    write_png(path, n, n, png::ColorType::Rgb, png::BitDepth::Eight, &data);
}

/// A tiling value-noise height map (R = G = B), seeded.
fn noise(path: &Path, seed: u32) {
    let n = 64u32;
    let cells = 8u32;
    let lattice = |x: u32, y: u32| -> f32 {
        let mut v = (x % cells).wrapping_mul(0x9E37_79B1) ^ (y % cells).wrapping_mul(0x85EB_CA77) ^ seed;
        v ^= v >> 15;
        v = v.wrapping_mul(0x2C1B_3C6D);
        v ^= v >> 12;
        (v & 0xFFFF) as f32 / 65535.0
    };
    let step = n / cells;
    let data: Vec<u8> = (0..n * n)
        .flat_map(|i| {
            let (x, y) = (i % n, i / n);
            let (cx, cy) = (x / step, y / step);
            let fx = (x % step) as f32 / step as f32;
            let fy = (y % step) as f32 / step as f32;
            let (sx, sy) = (fx * fx * (3.0 - 2.0 * fx), fy * fy * (3.0 - 2.0 * fy));
            let top = lattice(cx, cy) + (lattice(cx + 1, cy) - lattice(cx, cy)) * sx;
            let bottom = lattice(cx, cy + 1) + (lattice(cx + 1, cy + 1) - lattice(cx, cy + 1)) * sx;
            let v = ((top + (bottom - top) * sy) * 255.0).round() as u8;
            [v, v, v]
        })
        .collect();
    write_png(path, n, n, png::ColorType::Rgb, png::BitDepth::Eight, &data);
}

/// The slope scene of `case` in `dir`.
fn slope_scene(dir: &Path, case: Case) {
    let example = Path::new(env!("CARGO_MANIFEST_DIR")).join("example_scene");
    std::fs::create_dir_all(dir).expect("scene dir");
    std::fs::copy(example.join("sky.ron"), dir.join("sky.ron")).expect("sky");

    let row = heights();
    let hf: Vec<u8> = (0..SIDE * SIDE)
        .flat_map(|i| {
            let h = row[(i % SIDE) as usize];
            let v = ((h / HEIGHT_SCALE).clamp(0.0, 1.0) * 65535.0).round() as u16;
            v.to_be_bytes()
        })
        .collect();
    write_png(
        &dir.join("heightfield.png"),
        SIDE,
        SIDE,
        png::ColorType::Grayscale,
        png::BitDepth::Sixteen,
        &hf,
    );

    solid(&dir.join("grass.png"), 40);
    solid(&dir.join("rock.png"), 200);
    let blended = case.height_blend.0 > 0.0 || case.height_blend.1 > 0.0;
    if blended {
        noise(&dir.join("grass_h.png"), 0x51_7CC1);
        noise(&dir.join("rock_h.png"), 0x2F_A3B9);
    }
    let desc = |name: &str, band: (f32, f32), triplanar: bool, height_blend: f32| {
        format!(
            "(name: \"{name}\", albedo: (1.0, 1.0, 1.0), roughness: 0.9, tiling: 0.4, slope_min: {:?}, \
             slope_max: {:?}, altitude_min: -1000.0, altitude_max: 1000.0, blend_sharpness: 0.15, \
             triplanar: {triplanar}, albedo_texture: None, normal_texture: None, height_texture: None, \
             orm_texture: None, detail_normal_strength: 0.0, height_blend: {height_blend:?})",
            band.0, band.1
        )
    };
    let text = format!(
        "(version: 3, wetness_default: 0.0, layers: [{}, {}])",
        desc("grass", case.grass, false, case.height_blend.0),
        desc("rock", case.rock, case.triplanar, case.height_blend.1)
    );
    std::fs::write(dir.join("terrain.layers.ron"), text).expect("layers");
    let material = |albedo: &str, height: &str| LayerMaterial::Files {
        albedo: albedo.into(),
        normal: None,
        height: blended.then(|| height.into()),
        orm: None,
    };

    let text = std::fs::read_to_string(example.join(MANIFEST_NAME)).expect("example manifest");
    let mut manifest: Manifest = ron::from_str(&text).expect("example manifest parses");
    manifest.name = format!("layer_blend_{}", case.name);
    manifest.heightfield = "heightfield.png".into();
    manifest.world_width = WIDTH;
    manifest.height_scale = HEIGHT_SCALE;
    manifest.height_offset = 0.0;
    manifest.layers = "terrain.layers.ron".into();
    manifest.material = Some(MaterialSet {
        layers: vec![
            material("grass.png", "grass_h.png"),
            material("rock.png", "rock_h.png"),
        ],
        macro_world_size: 0.0,
        anti_tiling_cell: 0.0,
        relief: ReliefSpec::photo(),
    });
    manifest.splat = None;
    manifest.scatter = None;
    manifest.stand_ins = Vec::new();
    manifest.track = None;
    manifest.spawns = None;
    manifest.vfx_dir = None;
    manifest.lead_in_frames = 0;
    let text = ron::ser::to_string_pretty(&manifest, regia_core::ron_pretty()).expect("manifest");
    std::fs::write(dir.join(MANIFEST_NAME), text).expect("manifest");
}

/// Renders `case` with terrain debug view `view` (a `terrain.set_debug_view` name) from `above` metres
/// over the slope's middle, looking straight down (image columns run along X).
fn render(dir: &Path, case: Case, view: &str, above: f32) -> (u32, u32, Vec<u8>) {
    let ground = ground_mid();
    let outcome = run(
        11,
        &JobSpec {
            width: 640,
            height: 360,
            frames: 1,
            warmup_frames: 2,
            scene: Some(dir.to_path_buf()),
            camera: Some(([0.0, ground + above, 0.0], [0.0, ground, 0.05])),
            exposure_ev: (view != "off").then_some(DEBUG_VIEW_EV),
            calls: vec![("terrain.set_debug_view".into(), json!({ "view": view }))],
            ..JobSpec::default()
        },
    );
    let frame = outcome.first_frame;
    if let Some(out) = std::env::var_os("REGIA_DUMP_DIR") {
        let out = Path::new(&out).join("layer_blend");
        if std::fs::create_dir_all(&out).is_ok() {
            write_png(
                &out.join(format!("{}_{view}_{above:.0}m.png", case.name)),
                frame.0,
                frame.1,
                png::ColorType::Rgba,
                png::BitDepth::Eight,
                &frame.2,
            );
        }
    }
    frame
}

/// The frame's column-mean profile over its middle half of rows, per RGB channel, for the middle 80 % of
/// columns, box-filtered over `BOX` columns; then (largest second difference over all channels, largest
/// channel range of the unfiltered profile).
fn column_step(frame: &(u32, u32, Vec<u8>)) -> (f32, f32) {
    let (w, h, pixels) = frame;
    let (w, h) = (*w as usize, *h as usize);
    let (c0, c1) = (w / 10, w - w / 10);
    let (r0, r1) = (h / 4, h - h / 4);
    let mut worst = 0.0f32;
    let mut range = 0.0f32;
    for channel in 0..3 {
        let profile: Vec<f32> = (c0..c1)
            .map(|c| {
                let sum: f32 = (r0..r1)
                    .map(|r| f32::from(pixels[(r * w + c) * 4 + channel]))
                    .sum();
                sum / (r1 - r0) as f32
            })
            .collect();
        let lo = profile.iter().copied().fold(f32::MAX, f32::min);
        let hi = profile.iter().copied().fold(f32::MIN, f32::max);
        range = range.max(hi - lo);
        let smooth: Vec<f32> = profile
            .windows(BOX)
            .map(|w| w.iter().sum::<f32>() / BOX as f32)
            .collect();
        for c in STRIDE..smooth.len() - STRIDE {
            let d = (smooth[c] - 0.5 * (smooth[c - STRIDE] + smooth[c + STRIDE])).abs();
            worst = worst.max(d);
        }
    }
    (worst, range)
}

/// Renders `case` in every listed view at both distances and asserts no column edge.
fn assert_continuous(case: Case, views: &[&str]) {
    let dir = unique_temp_dir(&format!("showcase-layer-blend-{}", case.name));
    slope_scene(&dir, case);
    let mut failures = Vec::new();
    for above in [60.0, 120.0] {
        for view in views {
            let (step, range) = column_step(&render(&dir, case, view, above));
            eprintln!(
                "layer blend {} {view} {above} m: step {step:.2} range {range:.2}",
                case.name
            );
            if range < MIN_RANGE {
                failures.push(format!("{view} at {above} m: flat frame (range {range:.2})"));
            } else if step > (CONTINUOUS_MAX * range).max(4.0) {
                failures.push(format!("{view} at {above} m: step {step:.2} of range {range:.2}"));
            }
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        failures.is_empty(),
        "{}: a hard line crosses the grass-to-rock transition: {failures:?}",
        case.name
    );
}

fn gpu() -> bool {
    match RenderDevice::shared_headless() {
        Ok(_) => true,
        Err(err) => {
            eprintln!("skip showcase layer-blend test: {err}");
            false
        }
    }
}

#[test]
fn overlapping_slope_bands_blend_without_a_line() {
    if gpu() {
        assert_continuous(PLAIN, &["layer_weights", "albedo", "normal", "off"]);
    }
}

#[test]
fn a_triplanar_rock_layer_blends_without_a_line() {
    if gpu() {
        assert_continuous(TRIPLANAR, &["layer_weights", "albedo", "normal"]);
    }
}

#[test]
fn height_blended_layers_blend_without_a_line() {
    if gpu() {
        assert_continuous(HEIGHT_BLEND, &["layer_weights", "albedo", "normal", "off"]);
    }
}

#[test]
fn a_slope_gap_between_the_bands_draws_the_line_the_metric_finds() {
    if !gpu() {
        return;
    }
    let dir = unique_temp_dir("showcase-layer-blend-gap");
    slope_scene(&dir, GAP);
    let mut found = Vec::new();
    for view in ["layer_weights", "albedo", "off"] {
        let (step, range) = column_step(&render(&dir, GAP, view, 60.0));
        eprintln!("layer blend gap {view} 60 m: step {step:.2} range {range:.2}");
        found.push((view, step, range));
    }
    let _ = std::fs::remove_dir_all(&dir);
    for (view, step, range) in found {
        assert!(
            range > 20.0 && step > HARD_LINE_MIN * range,
            "the fallback edge at rock's 0.50 rad band start is a hard line in {view}: step {step:.2} of range {range:.2}"
        );
    }
}
