// SPDX-License-Identifier: MPL-2.0
//! Headless sun-glitter look captures for one large FFT ocean (ADR-16318).
//!
//! The strength written on [`WaterLook::glitter`] is the value
//! `water.set { look: { glitter } }` stores. Ocean and lake start at 0.25 (ADR-16468);
//! this example sets the strength on each frame, including 0. High tier, sun 7° above
//! the horizon, camera
//! looking toward the sun. Each distance places that range on the same screen row so the
//! four strengths can be compared. No temporal AA, so sparkle is the shader's own.
//!
//! ```text
//! water_glitter_look <out-dir> [--size WxH] [--probe | --bench | --no-seq]
//!     [--exposure EV] [--sun-lux N] [--ambient N]
//!     [--sun-rgb r,g,b] [--sky-above r,g,b] [--sky-below r,g,b]
//! ```

use std::error::Error;
use std::path::{Path, PathBuf};

use regia_core::glam::Vec3;
use regia_render::view_math::look_target;
use regia_render::{
    DirectionalLightUniform, FogSettings, FrameMesh, FrameQuality, FrameRenderer, FrameScene, JointMatrix,
    LabMaterial, LabVertex, PostSettings, RenderDevice, ShadowCast,
};
use regia_terrain::{FftOcean, WaterBody, WaterClock, WaterLook, WaterRenderer, WaterTier};

const SUN_ELEV_DEG: f32 = 7.0;
const FOV_Y_DEG: f32 = 46.0;
/// Horizon row, fraction from the top of the frame.
const HORIZON_ROW: f32 = 0.40;
/// Screen row (from the top) where the named distance sits on the water.
const SUBJECT_ROW: f32 = 0.62;
const STILL_TICK: u64 = 240;
const STRENGTHS: [f32; 4] = [0.0, 0.25, 0.5, 1.0];
const DISTS_M: [f32; 3] = [50.0, 500.0, 5_000.0];
const WINDS: [f32; 2] = [6.0, 12.0];
/// Sequence length and step. 120 ticks at 1/60 s is 2 s; every 5th tick is 24 frames.
const SEQ_TICKS: u64 = 120;
const SEQ_STEP: u64 = 5;
const BENCH_WARM: u32 = 8;
const BENCH_FRAMES: u32 = 24;
const BENCH_RUNS: u32 = 3;

struct Args {
    out: PathBuf,
    size: (u32, u32),
    probe: bool,
    bench: bool,
    no_seq: bool,
    exposure_ev: f32,
    sun_lux: f32,
    ambient_lux: f32,
    sun_rgb: [f32; 3],
    sky_above: [f32; 3],
    sky_below: [f32; 3],
}

struct Still {
    wind: f32,
    strength: f32,
    dist: f32,
    pixels: Vec<u8>,
}

fn main() -> Result<(), Box<dyn Error>> {
    let args = parse_args()?;
    std::fs::create_dir_all(&args.out)?;
    let device = RenderDevice::headless()?;
    let info = device.adapter.get_info();
    println!(
        "adapter: {} ({:?}, driver {} {})",
        info.name, info.backend, info.driver, info.driver_info
    );
    if !device.capabilities.timestamp_query {
        return Err("this GPU has no timestamp queries".into());
    }
    write_settings(&args)?;
    if args.bench {
        return bench(&device, &args);
    }
    if args.probe {
        return probe(&device, &args);
    }
    let mut stills = Vec::new();
    capture_stills(&device, &args, &mut stills)?;
    write_montages(&args, &stills)?;
    if !args.no_seq {
        capture_sequences(&device, &args)?;
    }
    Ok(())
}

fn parse_args() -> Result<Args, Box<dyn Error>> {
    let mut out = None;
    let mut size = (1920, 1080);
    let mut probe = false;
    let mut bench = false;
    let mut no_seq = false;
    let mut exposure_ev = 11.0;
    let mut sun_lux = 24_000.0;
    let mut ambient_lux = 1_800.0;
    let mut sun_rgb = [1.0, 0.58, 0.28];
    let mut sky_above = [220.0, 280.0, 520.0];
    let mut sky_below = [1_100.0, 380.0, 140.0];
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        let mut value = || it.next().ok_or_else(|| format!("{arg} needs a value"));
        match arg.as_str() {
            "--probe" => probe = true,
            "--bench" => bench = true,
            "--no-seq" => no_seq = true,
            "--size" => size = parse_size(&value()?)?,
            "--exposure" => exposure_ev = parse_f32(&value()?, "--exposure")?,
            "--sun-lux" => sun_lux = parse_f32(&value()?, "--sun-lux")?,
            "--ambient" => ambient_lux = parse_f32(&value()?, "--ambient")?,
            "--sun-rgb" => sun_rgb = parse_triple(&value()?, "--sun-rgb")?,
            "--sky-above" => sky_above = parse_triple(&value()?, "--sky-above")?,
            "--sky-below" => sky_below = parse_triple(&value()?, "--sky-below")?,
            other if other.starts_with('-') => return Err(format!("unknown argument {other}").into()),
            other => out = Some(PathBuf::from(other)),
        }
    }
    if probe && bench {
        return Err("pass --probe or --bench, not both".into());
    }
    Ok(Args {
        out: out.ok_or("usage: water_glitter_look <out-dir> [--probe|--bench|--no-seq]")?,
        size,
        probe,
        bench,
        no_seq,
        exposure_ev,
        sun_lux,
        ambient_lux,
        sun_rgb,
        sky_above,
        sky_below,
    })
}

fn parse_f32(text: &str, flag: &str) -> Result<f32, Box<dyn Error>> {
    match text.parse::<f32>() {
        Ok(v) if v.is_finite() => Ok(v),
        _ => Err(format!("{flag} needs a finite number").into()),
    }
}

fn parse_size(text: &str) -> Result<(u32, u32), Box<dyn Error>> {
    let (w, h) = text.split_once('x').ok_or("--size needs WxH")?;
    let width: u32 = w.parse().map_err(|_| "--size needs WxH")?;
    let height: u32 = h.parse().map_err(|_| "--size needs WxH")?;
    if width == 0 || height == 0 || width > 3840 || height > 2160 {
        return Err("--size must be inside 1..3840 x 1..2160".into());
    }
    Ok((width, height))
}

fn parse_triple(text: &str, flag: &str) -> Result<[f32; 3], Box<dyn Error>> {
    let mut out = [0.0; 3];
    let mut n = 0;
    for part in text.split(',') {
        if n == 3 {
            return Err(format!("{flag} needs three numbers").into());
        }
        out[n] = parse_f32(part.trim(), flag)?;
        n += 1;
    }
    if n != 3 {
        return Err(format!("{flag} needs three numbers").into());
    }
    Ok(out)
}

fn write_settings(args: &Args) -> Result<(), Box<dyn Error>> {
    let mut lines = vec![
        format!("sun_elev_deg {SUN_ELEV_DEG}"),
        format!("fov_y_deg {FOV_Y_DEG}"),
        format!("exposure_ev {}", args.exposure_ev),
        format!("sun_lux {}", args.sun_lux),
        format!("ambient_lux {}", args.ambient_lux),
        format!("sun_rgb {:?}", args.sun_rgb),
        format!("sky_above_cd {:?}", args.sky_above),
        format!("sky_below_cd {:?}", args.sky_below),
        "tier High".to_string(),
        "taa off".to_string(),
        format!("still_tick {STILL_TICK}"),
        "glitter field WaterLook.glitter (water.set look.glitter)".to_string(),
    ];
    for dist in DISTS_M {
        lines.push(format!(
            "camera dist_m {dist} eye_h_m {:.2} subject_row {SUBJECT_ROW}",
            eye_height(dist)
        ));
    }
    std::fs::write(args.out.join("capture-settings.txt"), lines.join("\n") + "\n")?;
    for line in &lines {
        println!("SETTING {line}");
    }
    Ok(())
}

fn fov_y() -> f32 {
    FOV_Y_DEG.to_radians()
}

/// Pitch below the horizon that puts the horizon on [`HORIZON_ROW`].
fn pitch_down() -> f32 {
    (0.5 - HORIZON_ROW) * fov_y()
}

/// Eye height that puts `dist_m` of water on [`SUBJECT_ROW`].
fn eye_height(dist_m: f32) -> f32 {
    let depression = pitch_down() + (SUBJECT_ROW - 0.5) * fov_y();
    dist_m * depression.tan()
}

fn sun_dir() -> [f32; 3] {
    let elev = SUN_ELEV_DEG.to_radians();
    [0.0, -elev.sin(), -elev.cos()]
}

/// Eye `dist_m` back from the origin, looking toward the sun (+Z).
fn camera(dist_m: f32) -> (Vec3, Vec3) {
    let pitch = pitch_down();
    let eye = Vec3::new(0.0, eye_height(dist_m), -dist_m);
    let forward = Vec3::new(0.0, -pitch.sin(), pitch.cos());
    (eye, look_target(eye, forward))
}

fn sea(wind: f32, glitter: f32) -> Result<WaterBody, Box<dyn Error>> {
    let mut look = WaterLook::ocean();
    look.glitter = glitter;
    let mut body = WaterBody::plane([0.0, 0.0, 0.0], [40_000.0, 40_000.0], look);
    body.ocean = Some(FftOcean {
        wind_speed: wind,
        wind_direction: [0.0, 1.0],
        seed: 7,
        ..FftOcean::default()
    });
    body.validate()?;
    Ok(body)
}

struct Floor {
    vertices: Vec<LabVertex>,
    indices: Vec<u32>,
    material: LabMaterial,
}

fn floor() -> Floor {
    let y = -12.0;
    let s = 30_000.0;
    let n = [0.0, 1.0, 0.0];
    let corners = [[-s, y, -s], [s, y, -s], [s, y, s], [-s, y, s]];
    let uvs = [[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]];
    let vertices = corners
        .into_iter()
        .zip(uvs)
        .map(|(p, uv)| LabVertex::from_pos_normal_uv(p, n, uv))
        .collect();
    Floor {
        vertices,
        indices: vec![0, 1, 2, 0, 2, 3],
        material: LabMaterial {
            base_color: [0.02, 0.045, 0.05, 1.0],
            roughness: 0.9,
            ..LabMaterial::EMPTY
        },
    }
}

fn post(exposure_ev: f32) -> PostSettings {
    PostSettings {
        enabled: true,
        bloom: false,
        auto_exposure: false,
        exposure_ev,
        fxaa: false,
        taa: false,
        ..PostSettings::default()
    }
}

fn frame<'a>(
    floor: &'a Floor,
    args: &Args,
    eye: Vec3,
    target: Vec3,
    post: &'a PostSettings,
) -> FrameScene<'a> {
    let model = regia_core::glam::Mat4::IDENTITY.to_cols_array_2d();
    FrameScene {
        width: args.size.0,
        height: args.size.1,
        eye: eye.to_array(),
        target: target.to_array(),
        fov_y: fov_y(),
        near: 0.5,
        far: 120_000.0,
        depth_prepass: true,
        directional_shadows: false,
        ibl: true,
        exposure_ev: args.exposure_ev,
        ambient_lux: args.ambient_lux,
        double_sided: false,
        post: Some(post),
        fog: FogSettings::default(),
        directional: DirectionalLightUniform::new(sun_dir(), args.sun_rgb, args.sun_lux),
        local_lights: &[],
        quality: FrameQuality::LAB,
        meshes: vec![FrameMesh {
            mesh_key: 1,
            material_key: 1,
            object_key: 1,
            vertices: &floor.vertices,
            indices: &floor.indices,
            material: &floor.material,
            model,
            joints: &[] as &[JointMatrix],
            receiver_layer: 0,
            shadow: ShadowCast::Off,
            uv1: &[],
            lod_dither: 0.0,
            is_static: true,
        }],
    }
}

struct Rig {
    renderer: FrameRenderer,
    water: WaterRenderer,
    floor: Floor,
    post: PostSettings,
}

fn rig(device: &RenderDevice, args: &Args) -> Result<Rig, Box<dyn Error>> {
    let mut renderer = FrameRenderer::new();
    renderer.set_studio_sky(device, Some((args.sky_above, args.sky_below)));
    renderer.set_gpu_timing(device, true);
    let water = WaterRenderer::new(device);
    water.set_tier(WaterTier::High);
    water.set_ocean_draw(true);
    water.set_ambient_lux(args.ambient_lux);
    renderer
        .register_pass(water.ocean_pass())
        .map_err(|e| e.to_string())?;
    renderer.set_translucent_layers(vec![water.layer()]);
    Ok(Rig {
        renderer,
        water,
        floor: floor(),
        post: post(args.exposure_ev),
    })
}

fn render_at(
    rig: &mut Rig,
    device: &RenderDevice,
    args: &Args,
    body: &WaterBody,
    dist: f32,
    tick: u64,
) -> Result<Vec<u8>, Box<dyn Error>> {
    let (eye, target) = camera(dist);
    rig.water.set_bodies(&[body]);
    rig.water.set_clock(WaterClock {
        tick,
        ..WaterClock::default()
    });
    let scene = frame(&rig.floor, args, eye, target, &rig.post);
    Ok(rig.renderer.render_offscreen(device, &scene)?.pixels)
}

fn write_png(path: &Path, width: u32, height: u32, pixels: &[u8]) -> Result<(), Box<dyn Error>> {
    let tmp = path.with_extension("png.tmp");
    {
        let file = std::fs::File::create(&tmp)?;
        let mut encoder = png::Encoder::new(std::io::BufWriter::new(file), width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.write_header()?.write_image_data(pixels)?;
    }
    std::fs::rename(&tmp, path)?;
    Ok(())
}

fn strength_tag(v: f32) -> &'static str {
    if v == 0.0 {
        "0"
    } else if (v - 0.25).abs() < 0.001 {
        "0.25"
    } else if (v - 0.5).abs() < 0.001 {
        "0.5"
    } else {
        "1.0"
    }
}

fn dist_tag(m: f32) -> &'static str {
    if m < 100.0 {
        "50m"
    } else if m < 1_000.0 {
        "500m"
    } else {
        "5km"
    }
}

fn wind_tag(wind: f32) -> u32 {
    if wind < 9.0 { 6 } else { 12 }
}

fn shot_name(strength: f32, dist: f32, wind: f32) -> String {
    format!(
        "glitter-{}-{}-w{}.png",
        strength_tag(strength),
        dist_tag(dist),
        wind_tag(wind)
    )
}

fn luma_line(pixels: &[u8]) -> String {
    let mut sum = 0.0f64;
    let mut hot = 0u64;
    let n = pixels.len() / 4;
    for px in pixels.as_chunks::<4>().0 {
        let y = 0.2126 * f64::from(px[0]) + 0.7152 * f64::from(px[1]) + 0.0722 * f64::from(px[2]);
        sum += y;
        if y > 250.0 {
            hot += 1;
        }
    }
    let mean = if n == 0 { 0.0 } else { sum / n as f64 };
    format!("mean_luma {mean:.1} hot_px {hot}")
}

/// Mean absolute luma change over the water rows (below the horizon).
fn water_mad(a: &[u8], b: &[u8], height: u32) -> f64 {
    let row0 = (HORIZON_ROW * height as f32) as u32;
    let width = u32::try_from((a.len() / 4).checked_div(height as usize).unwrap_or(0)).unwrap_or(0);
    let mut sum = 0.0f64;
    let mut n = 0u64;
    for y in row0..height {
        for x in 0..width {
            let i = ((y * width + x) * 4) as usize;
            if i + 2 >= a.len() || i + 2 >= b.len() {
                continue;
            }
            let la = 0.2126 * f64::from(a[i]) + 0.7152 * f64::from(a[i + 1]) + 0.0722 * f64::from(a[i + 2]);
            let lb = 0.2126 * f64::from(b[i]) + 0.7152 * f64::from(b[i + 1]) + 0.0722 * f64::from(b[i + 2]);
            sum += (la - lb).abs();
            n += 1;
        }
    }
    if n == 0 { 0.0 } else { sum / n as f64 }
}

fn capture_stills(device: &RenderDevice, args: &Args, stills: &mut Vec<Still>) -> Result<(), Box<dyn Error>> {
    let mut rig = rig(device, args)?;
    for wind in WINDS {
        for strength in STRENGTHS {
            let body = sea(wind, strength)?;
            for dist in DISTS_M {
                // Two warm frames settle the ocean maps and the pipeline; the third is saved.
                for _ in 0..2 {
                    render_at(&mut rig, device, args, &body, dist, STILL_TICK)?;
                }
                let pixels = render_at(&mut rig, device, args, &body, dist, STILL_TICK)?;
                let name = shot_name(strength, dist, wind);
                write_png(&args.out.join(&name), args.size.0, args.size.1, &pixels)?;
                let stats = rig.water.stats();
                println!(
                    "SHOT {name} wind {wind} glitter {strength} dist {dist} ocean_grid {} {}",
                    stats.ocean_size,
                    luma_line(&pixels)
                );
                stills.push(Still {
                    wind,
                    strength,
                    dist,
                    pixels,
                });
            }
        }
    }
    Ok(())
}

fn probe(device: &RenderDevice, args: &Args) -> Result<(), Box<dyn Error>> {
    let mut rig = rig(device, args)?;
    for strength in [0.0, 0.5] {
        let body = sea(12.0, strength)?;
        for _ in 0..2 {
            render_at(&mut rig, device, args, &body, 500.0, STILL_TICK)?;
        }
        let pixels = render_at(&mut rig, device, args, &body, 500.0, STILL_TICK)?;
        let name = format!("probe-{}.png", strength_tag(strength));
        write_png(&args.out.join(&name), args.size.0, args.size.1, &pixels)?;
        println!(
            "PROBE {name} ocean_grid {} {}",
            rig.water.stats().ocean_size,
            luma_line(&pixels)
        );
    }
    Ok(())
}

fn capture_sequences(device: &RenderDevice, args: &Args) -> Result<(), Box<dyn Error>> {
    let seq_dir = args.out.join("seq");
    std::fs::create_dir_all(&seq_dir)?;
    let mut rig = rig(device, args)?;
    for wind in WINDS {
        for strength in [0.5_f32, 1.0] {
            let body = sea(wind, strength)?;
            let mut prev: Option<Vec<u8>> = None;
            let mut mad_sum = 0.0f64;
            let mut mad_n = 0u32;
            let mut index = 0u32;
            let mut tick = STILL_TICK;
            while tick <= STILL_TICK + SEQ_TICKS {
                let pixels = render_at(&mut rig, device, args, &body, 500.0, tick)?;
                if let Some(earlier) = &prev {
                    mad_sum += water_mad(earlier, &pixels, args.size.1);
                    mad_n += 1;
                }
                let name = format!(
                    "seq-{}-500m-w{}-f{index:02}.png",
                    strength_tag(strength),
                    wind_tag(wind)
                );
                write_png(&seq_dir.join(&name), args.size.0, args.size.1, &pixels)?;
                prev = Some(pixels);
                index += 1;
                tick += SEQ_STEP;
            }
            let mad = if mad_n == 0 {
                0.0
            } else {
                mad_sum / f64::from(mad_n)
            };
            println!(
                "SHIMMER strength {strength} wind {wind} frames {index} seconds {:.2} water_luma_mad {mad:.2}",
                (SEQ_TICKS as f64) / 60.0
            );
        }
    }
    Ok(())
}

fn write_montages(args: &Args, stills: &[Still]) -> Result<(), Box<dyn Error>> {
    for wind in WINDS {
        let name = format!("montage-w{}.png", wind_tag(wind));
        let png = montage(stills, wind, args.size)?;
        write_png(&args.out.join(&name), png.0, png.1, &png.2)?;
        println!("MONTAGE {name}");
    }
    Ok(())
}

fn montage(stills: &[Still], wind: f32, size: (u32, u32)) -> Result<(u32, u32, Vec<u8>), Box<dyn Error>> {
    let cell_w = 480u32;
    let cell_h = 270u32;
    let label_h = 22u32;
    let cols = STRENGTHS.len() as u32;
    let rows = DISTS_M.len() as u32;
    let width = cols * cell_w;
    let height = rows * (cell_h + label_h) + label_h;
    let mut image = vec![18u8; (width * height * 4) as usize];
    for (col, strength) in STRENGTHS.iter().enumerate() {
        let label = format!("glitter {}", strength_tag(*strength));
        paint_text(
            &mut image,
            width,
            height,
            col as u32 * cell_w + 8,
            4,
            &label,
            [230, 230, 220],
        );
    }
    for (row, dist) in DISTS_M.iter().enumerate() {
        for (col, strength) in STRENGTHS.iter().enumerate() {
            let still = stills.iter().find(|s| {
                s.wind == wind && (s.strength - strength).abs() < 0.001 && (s.dist - dist).abs() < 0.1
            });
            let Some(still) = still else {
                return Err(format!("missing still wind {wind} {strength} {dist}").into());
            };
            let thumb = box_down(&still.pixels, size.0, size.1, cell_w, cell_h);
            let x0 = col as u32 * cell_w;
            let y0 = label_h + row as u32 * (cell_h + label_h);
            blit(
                &mut image,
                &thumb,
                BlitAt {
                    dst_w: width,
                    src_w: cell_w,
                    x: x0,
                    y: y0,
                    w: cell_w,
                    h: cell_h,
                },
            );
            let caption = format!("{}  eye {:.0} m", dist_tag(*dist), eye_height(*dist));
            paint_text(
                &mut image,
                width,
                height,
                x0 + 8,
                y0 + cell_h + 4,
                &caption,
                [230, 230, 220],
            );
        }
    }
    Ok((width, height, image))
}

fn box_down(src: &[u8], sw: u32, sh: u32, dw: u32, dh: u32) -> Vec<u8> {
    let mut out = vec![0u8; (dw * dh * 4) as usize];
    for y in 0..dh {
        let y0 = y * sh / dh;
        let y1 = ((y + 1) * sh / dh).max(y0 + 1).min(sh);
        for x in 0..dw {
            let x0 = x * sw / dw;
            let x1 = ((x + 1) * sw / dw).max(x0 + 1).min(sw);
            let mut acc = [0u32; 4];
            let mut n = 0u32;
            for yy in y0..y1 {
                for xx in x0..x1 {
                    let i = (yy as usize * sw as usize + xx as usize) * 4;
                    for (c, channel) in acc.iter_mut().enumerate() {
                        *channel += u32::from(src[i + c]);
                    }
                    n += 1;
                }
            }
            let o = (y as usize * dw as usize + x as usize) * 4;
            let scale = n.max(1);
            for (c, channel) in acc.iter().enumerate() {
                out[o + c] = u8::try_from(channel / scale).unwrap_or(255);
            }
        }
    }
    out
}

struct BlitAt {
    dst_w: u32,
    src_w: u32,
    x: u32,
    y: u32,
    w: u32,
    h: u32,
}

fn blit(dst: &mut [u8], src: &[u8], at: BlitAt) {
    for y in 0..at.h {
        for x in 0..at.w {
            let s = (y as usize * at.src_w as usize + x as usize) * 4;
            let d = ((at.y + y) as usize * at.dst_w as usize + (at.x + x) as usize) * 4;
            dst[d..d + 4].copy_from_slice(&src[s..s + 4]);
        }
    }
}

fn paint_text(image: &mut [u8], width: u32, height: u32, x: u32, y: u32, text: &str, rgb: [u8; 3]) {
    let mut pen = x;
    for ch in text.chars() {
        let glyph = glyph(ch);
        for (row, bits) in glyph.iter().enumerate() {
            for col in 0..5 {
                if bits & (1u8 << (4 - col)) == 0 {
                    continue;
                }
                let px = pen + col;
                let py = y + row as u32;
                if px >= width || py >= height {
                    continue;
                }
                let i = (py as usize * width as usize + px as usize) * 4;
                image[i] = rgb[0];
                image[i + 1] = rgb[1];
                image[i + 2] = rgb[2];
                image[i + 3] = 255;
            }
        }
        pen += 6;
    }
}

/// 5×7 glyphs, the low five bits of each row.
fn glyph(ch: char) -> [u8; 7] {
    match ch {
        '0' => [0b01110, 0b10001, 0b10011, 0b10101, 0b11001, 0b10001, 0b01110],
        '1' => [0b00100, 0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110],
        '2' => [0b01110, 0b10001, 0b00001, 0b00010, 0b00100, 0b01000, 0b11111],
        '3' => [0b01110, 0b10001, 0b00001, 0b00110, 0b00001, 0b10001, 0b01110],
        '4' => [0b00010, 0b00110, 0b01010, 0b10010, 0b11111, 0b00010, 0b00010],
        '5' => [0b11111, 0b10000, 0b11110, 0b00001, 0b00001, 0b10001, 0b01110],
        '6' => [0b00110, 0b01000, 0b10000, 0b11110, 0b10001, 0b10001, 0b01110],
        '7' => [0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b01000, 0b01000],
        '8' => [0b01110, 0b10001, 0b10001, 0b01110, 0b10001, 0b10001, 0b01110],
        '9' => [0b01110, 0b10001, 0b10001, 0b01111, 0b00001, 0b00010, 0b01100],
        'm' => [0b00000, 0b00000, 0b11010, 0b10101, 0b10101, 0b10101, 0b10101],
        'k' => [0b10001, 0b10010, 0b10100, 0b11000, 0b10100, 0b10010, 0b10001],
        'e' => [0b00000, 0b00000, 0b01110, 0b10001, 0b11111, 0b10000, 0b01110],
        'y' => [0b00000, 0b00000, 0b10001, 0b10001, 0b01111, 0b00001, 0b01110],
        'g' => [0b00000, 0b00000, 0b01111, 0b10001, 0b01111, 0b00001, 0b01110],
        'l' => [0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110],
        'i' => [0b00100, 0b00000, 0b01100, 0b00100, 0b00100, 0b00100, 0b01110],
        't' => [0b00100, 0b00100, 0b11111, 0b00100, 0b00100, 0b00100, 0b00011],
        'r' => [0b00000, 0b00000, 0b10110, 0b11001, 0b10000, 0b10000, 0b10000],
        ' ' => [0, 0, 0, 0, 0, 0, 0],
        '.' => [0, 0, 0, 0, 0, 0b00110, 0b00110],
        _ => [0b11111, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b11111],
    }
}

fn bench(device: &RenderDevice, args: &Args) -> Result<(), Box<dyn Error>> {
    let mut rig = rig(device, args)?;
    let dist = 500.0;
    let wind = 12.0;
    println!(
        "BENCH view 500m wind {wind} size {}x{} warm {BENCH_WARM} frames {BENCH_FRAMES} runs {BENCH_RUNS}",
        args.size.0, args.size.1
    );
    for run in 1..=BENCH_RUNS {
        for strength in [0.0_f32, 0.5] {
            let body = sea(wind, strength)?;
            for i in 0..BENCH_WARM {
                render_at(&mut rig, device, args, &body, dist, STILL_TICK + u64::from(i))?;
            }
            let mut samples = Vec::with_capacity(BENCH_FRAMES as usize);
            for i in 0..BENCH_FRAMES {
                render_at(
                    &mut rig,
                    device,
                    args,
                    &body,
                    dist,
                    STILL_TICK + u64::from(BENCH_WARM + i),
                )?;
                let t = rig.renderer.gpu_timings();
                samples.push((t.water_ms, t.post_ms, t.frame_ms));
            }
            let mean = |pick: fn(&(f32, f32, f32)) -> f32| {
                samples.iter().map(pick).sum::<f32>() / samples.len() as f32
            };
            let water_mean = mean(|s| s.0);
            let mut lo = f32::MAX;
            let mut hi = 0.0f32;
            for s in &samples {
                lo = lo.min(s.0);
                hi = hi.max(s.0);
            }
            let load = regia_test_utils::regia::platform::procfs::load_average()
                .unwrap_or_else(|_| "n/a\n".to_string());
            println!(
                "BENCH run {run} glitter {strength} water_ms_mean {water_mean:.4} water_ms_min {lo:.4} water_ms_max {hi:.4} post_ms_mean {:.4} frame_ms_mean {:.4} loadavg {}",
                mean(|s| s.1),
                mean(|s| s.2),
                load.trim()
            );
        }
    }
    Ok(())
}
