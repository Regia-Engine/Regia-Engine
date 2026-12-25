// SPDX-License-Identifier: MPL-2.0
//! Writes six horizon captures (three sun elevations, off and on) and, when
//! `HORIZON_GPU=1`, a three-run cost sample.
//!
//! `HORIZON_OUT` overrides the output directory. The default is
//! `reports/horizon-backdrop` beside the workspace.

use std::path::{Path, PathBuf};

use regia_terrain::{
    HorizonGround, HorizonImpostor, HorizonLight, HorizonProxy, HorizonScene, HorizonSettings, HorizonStrip,
    linear_to_srgb8, trace_index,
};

const WIDTH: u32 = 320;
const HEIGHT: u32 = 180;
const ELEVATIONS: [f32; 3] = [20.0, 45.0, 70.0];

fn main() -> Result<(), String> {
    let dir = out_dir();
    std::fs::create_dir_all(&dir).map_err(|err| err.to_string())?;
    let scene = scene();
    let settings = capture_settings();
    let center = [0.0, 12.0, 0.0];
    let strip = bake(&scene, &settings, center);
    let sky = [0.45, 0.58, 0.78];
    let mut previous_on: Option<Vec<u8>> = None;
    for degrees in ELEVATIONS {
        // The seam is centered on the bake radius. The default light radius
        // would fade this whole capture back to the sky.
        let light = sun_light(degrees, sky, &settings);
        let off = flat(sky);
        let on = composite(&strip, &light, sky, settings.elev_min, settings.elev_max);
        if on == off {
            return Err(format!("sun {degrees} on matches off"));
        }
        if previous_on.as_ref() == Some(&on) {
            return Err(format!("sun {degrees} matches the previous elevation"));
        }
        previous_on = Some(on.clone());
        let tag = degrees as i32;
        write_png(&dir.join(format!("sun-{tag}-off.png")), WIDTH, HEIGHT, &off)?;
        write_png(&dir.join(format!("sun-{tag}-on.png")), WIDTH, HEIGHT, &on)?;
    }
    if std::env::var_os("HORIZON_GPU").is_some() {
        write_cost(&dir)?;
    }
    Ok(())
}

fn out_dir() -> PathBuf {
    std::env::var_os("HORIZON_OUT").map_or_else(
        || PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../reports/horizon-backdrop"),
        PathBuf::from,
    )
}

fn scene() -> HorizonScene {
    HorizonScene {
        ground: HorizonGround::Plane {
            height: 0.0,
            albedo: [0.34, 0.36, 0.26],
        },
        proxies: vec![HorizonProxy {
            center: [0.0, 28.0, 420.0],
            radius: 46.0,
            albedo: [0.55, 0.28, 0.16],
        }],
        impostors: vec![HorizonImpostor {
            position: [36.0, 18.0, 360.0],
            half_w: 14.0,
            half_h: 22.0,
            albedo: [0.16, 0.38, 0.18],
        }],
    }
}

fn capture_settings() -> HorizonSettings {
    HorizonSettings {
        columns: 96,
        rows: 24,
        radius_m: 180.0,
        seam_band_m: 48.0,
        ..HorizonSettings::default()
    }
}

fn sun_light(degrees: f32, sky: [f32; 3], settings: &HorizonSettings) -> HorizonLight {
    let theta = degrees.to_radians();
    HorizonLight {
        sun_dir: [-theta.cos(), -theta.sin(), 0.0],
        sun_color: [1.0, 0.94, 0.82],
        sky,
        ground: [0.1, 0.09, 0.07],
        radius_m: settings.radius_m,
        seam_band_m: settings.seam_band_m,
        ..HorizonLight::default()
    }
}

fn bake(scene: &HorizonScene, settings: &HorizonSettings, center: [f32; 3]) -> HorizonStrip {
    let count = settings.texel_count();
    let mut texels = Vec::with_capacity(count as usize);
    for index in 0..count {
        texels.push(trace_index(scene, settings, center, index));
    }
    HorizonStrip {
        columns: settings.columns,
        rows: settings.rows,
        center,
        texels,
    }
}

fn flat(sky: [f32; 3]) -> Vec<u8> {
    let pixel = [
        linear_to_srgb8(sky[0]),
        linear_to_srgb8(sky[1]),
        linear_to_srgb8(sky[2]),
        255,
    ];
    pixel.repeat((WIDTH as usize) * (HEIGHT as usize))
}

fn composite(
    strip: &HorizonStrip,
    light: &HorizonLight,
    sky: [f32; 3],
    elev_min: f32,
    elev_max: f32,
) -> Vec<u8> {
    let (right, up, forward) = camera_basis();
    let tan_half = (60.0_f32.to_radians() * 0.5).tan();
    let aspect = WIDTH as f32 / HEIGHT as f32;
    let mut pixels = Vec::with_capacity((WIDTH as usize) * (HEIGHT as usize) * 4);
    for y in 0..HEIGHT {
        for x in 0..WIDTH {
            let ndc_x = (x as f32 + 0.5) / WIDTH as f32 * 2.0 - 1.0;
            let ndc_y = 1.0 - (y as f32 + 0.5) / HEIGHT as f32 * 2.0;
            let cam = normalize([ndc_x * tan_half * aspect, ndc_y * tan_half, 1.0]);
            let dir = add3(
                scale(right, cam[0]),
                add3(scale(up, cam[1]), scale(forward, cam[2])),
            );
            let shaded = sample_dir(strip, light, dir, elev_min, elev_max);
            let alpha = shaded[3].clamp(0.0, 1.0);
            let rgb = [
                sky[0] * (1.0 - alpha) + shaded[0] * alpha,
                sky[1] * (1.0 - alpha) + shaded[1] * alpha,
                sky[2] * (1.0 - alpha) + shaded[2] * alpha,
            ];
            pixels.push(linear_to_srgb8(rgb[0]));
            pixels.push(linear_to_srgb8(rgb[1]));
            pixels.push(linear_to_srgb8(rgb[2]));
            pixels.push(255);
        }
    }
    pixels
}

fn sample_dir(
    strip: &HorizonStrip,
    light: &HorizonLight,
    dir: [f32; 3],
    elev_min: f32,
    elev_max: f32,
) -> [f32; 4] {
    let Some(row) = elevation_row(dir[1], elev_min, elev_max, strip.rows) else {
        return [0.0; 4];
    };
    let mut yaw = dir[0].atan2(dir[2]);
    if yaw < 0.0 {
        yaw += std::f32::consts::TAU;
    }
    let column = yaw / std::f32::consts::TAU * strip.columns as f32 - 0.5;
    bilinear(strip, light, column, row)
}

fn elevation_row(dir_y: f32, elev_min: f32, elev_max: f32, rows: u32) -> Option<f32> {
    let span = elev_max - elev_min;
    if span <= 0.0 {
        return None;
    }
    let row = (dir_y.clamp(-1.0, 1.0).asin() - elev_min) / span * rows as f32 - 0.5;
    if !row.is_finite() || row < -0.5 || row > rows as f32 - 0.5 {
        None
    } else {
        Some(row)
    }
}

fn bilinear(strip: &HorizonStrip, light: &HorizonLight, column: f32, row: f32) -> [f32; 4] {
    let columns = strip.columns.max(1);
    let rows = strip.rows.max(1);
    let col = wrap(column, columns);
    let row = row.clamp(0.0, rows as f32 - 1.001);
    let c0 = col.floor() as u32 % columns;
    let r0 = row.floor() as u32;
    let c1 = (c0 + 1) % columns;
    let r1 = (r0 + 1).min(rows - 1);
    let tx = col - col.floor();
    let ty = row - row.floor();
    let s00 = shade_at(strip, light, c0, r0);
    let s10 = shade_at(strip, light, c1, r0);
    let s01 = shade_at(strip, light, c0, r1);
    let s11 = shade_at(strip, light, c1, r1);
    mix(mix(s00, s10, tx), mix(s01, s11, tx), ty)
}

fn shade_at(strip: &HorizonStrip, light: &HorizonLight, column: u32, row: u32) -> [f32; 4] {
    strip
        .texel(column, row)
        .map(|texel| regia_terrain::shade_texel(texel, light))
        .unwrap_or([0.0; 4])
}

fn wrap(value: f32, count: u32) -> f32 {
    let n = count as f32;
    let mut wrapped = value % n;
    if wrapped < 0.0 {
        wrapped += n;
    }
    wrapped
}

fn mix(a: [f32; 4], b: [f32; 4], t: f32) -> [f32; 4] {
    [
        a[0] + (b[0] - a[0]) * t,
        a[1] + (b[1] - a[1]) * t,
        a[2] + (b[2] - a[2]) * t,
        a[3] + (b[3] - a[3]) * t,
    ]
}

fn camera_basis() -> ([f32; 3], [f32; 3], [f32; 3]) {
    let forward = normalize([0.0, -0.12, 1.0]);
    let right = normalize(cross(forward, [0.0, 1.0, 0.0]));
    let up = cross(right, forward);
    (right, up, forward)
}

fn cross(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

fn scale(v: [f32; 3], s: f32) -> [f32; 3] {
    [v[0] * s, v[1] * s, v[2] * s]
}

fn add3(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}

fn normalize(v: [f32; 3]) -> [f32; 3] {
    let len = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
    if len <= 1.0e-8 {
        [0.0, 0.0, 1.0]
    } else {
        scale(v, 1.0 / len)
    }
}

fn write_png(path: &Path, width: u32, height: u32, rgba: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|err| err.to_string())?;
    }
    let tmp = path.with_extension("png.tmp");
    {
        let file = std::fs::File::create(&tmp).map_err(|err| format!("create {}: {err}", tmp.display()))?;
        let mut encoder = png::Encoder::new(std::io::BufWriter::new(file), width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder
            .write_header()
            .map_err(|err| format!("png header: {err}"))?;
        writer
            .write_image_data(rgba)
            .map_err(|err| format!("png data: {err}"))?;
    }
    std::fs::rename(&tmp, path).map_err(|err| format!("rename {}: {err}", path.display()))
}

fn write_cost(dir: &Path) -> Result<(), String> {
    let device = regia_render::RenderDevice::headless().map_err(|err| err.to_string())?;
    let samples = regia_terrain::gpu::horizon::sample_cost(&device, 3)?;
    let runs: Vec<_> = samples
        .iter()
        .map(|sample| {
            serde_json::json!({
                "bake_ms": sample.bake_ms,
                "draw_ms": sample.draw_ms,
            })
        })
        .collect();
    let body =
        serde_json::to_vec_pretty(&serde_json::json!({ "runs": runs })).map_err(|err| err.to_string())?;
    let path = dir.join("gpu-cost.json");
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, body).map_err(|err| err.to_string())?;
    std::fs::rename(&tmp, &path).map_err(|err| err.to_string())?;
    Ok(())
}
