// SPDX-License-Identifier: MPL-2.0
//! Cost and visual proof for the shallow-water swash shoreline solver and surf pass (ADR-16505).
//!
//! - `--cost` (default when `--shots` is omitted): times the standalone `256 m` shore strip
//!   compute pass (`SwashGpu::measure_cost`: GPU compute ms, copy ms, submit ms, memory) and
//!   measures the `2560x1440` offscreen frame cost with swash off vs on.
//! - `--shots <dir>`: writes `before.png` (swash off), `after.png` (swash on with active wave
//!   run-up, breaking bore foam, and wet-sand rim), `montage.png` (side-by-side), and
//!   `wetness_mask.png` (exported `Rg32Float` wetness / last-wet-time visualization) of a sloped
//!   coral-sand beach viewed from 50 m.
//!
//! ```text
//! cargo run --release -p regia_terrain --example water_swash_cost -- --size 2560x1440 --frames 32
//! cargo run --release -p regia_terrain --example water_swash_cost -- --shots <dir> --size 1920x1080
//! ```

use std::error::Error;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use glam::{Mat4, Vec3};
use regia_render::{
    DirectionalLightUniform, FogSettings, FrameMesh, FrameQuality, FrameRenderer, FrameScene, LabMaterial,
    LabVertex, PostSettings, RenderDevice, ShadowCast,
};
use regia_terrain::water_body::{
    AnalyticBed, RIM_EDGE_NEG_Z, ShoreBakeDesc, ShoreField, SwashConfig, SwashGpu,
};
use regia_terrain::{Swell, WaterBody, WaterClock, WaterLook, WaterRenderer, WaterTier};

const LEVEL: f32 = 0.0;
const SUN: [f32; 3] = [0.42, -0.52, -0.74];

/// Gentle 9% coral-sand beach slope with mild along-shore cusp undulations; shoreline sits near z = 0.
fn beach_bed(x: f32, z: f32) -> f32 {
    let cusp = 0.16 * (x * 0.09).sin() + 0.08 * (x * 0.21 + 0.7).cos();
    let slope = 0.09 * z;
    let shelf = if z < -18.0 {
        -1.62 + 0.03 * (z + 18.0)
    } else {
        slope
    };
    shelf + cusp * (1.0 - (z.abs() / 22.0).clamp(0.0, 1.0))
}

/// Strongly curved cove-and-headland beach where the shoreline sweeps by ~10 m in Z across the
/// strip (ADR-16528 curved-shore visual plate).
fn curved_beach_bed(x: f32, z: f32) -> f32 {
    // Sweeping bay + headland curve with natural secondary cusps.
    let shore_z = 7.5 * (x * 0.042 + 0.4).sin() + 2.4 * (x * 0.115 - 0.5).cos();
    let local_z = z - shore_z;
    if local_z < -18.0 {
        -1.62 + 0.03 * (local_z + 18.0)
    } else {
        0.09 * local_z
    }
}

fn beach_config(strip_len: f32, strip_width: f32, cell: f32) -> SwashConfig {
    SwashConfig {
        origin: [0.0, 0.0],
        strip_size: [strip_len, strip_width],
        cell_size: cell,
        edge_margin: [22.0, 8.0],
        sea_level: LEVEL,
        rim_width: 6.0,
        rim_edges: RIM_EDGE_NEG_Z,
        wave_amplitude: 0.42,
        wave_period: 6.0,
        wave_dir: [0.0, 1.0],
        wave_variation: 0.55,
        wave_seed: 3,
        foam_gain: 1.35,
        foam_life: 6.0,
        wet_dry_seconds: 240.0,
        ..SwashConfig::default()
    }
}

fn beach_sea() -> WaterBody {
    let mut look = WaterLook::ocean();
    // Clear tropical turquoise over pale coral sand.
    look.absorption = [0.38, 0.06, 0.035];
    look.scattering = 0.10;
    look.scatter_color = [0.08, 0.34, 0.40];
    look.wet_darkening = 0.55;
    let mut sea = WaterBody::plane([0.0, LEVEL, -80.0], [220.0, 120.0], look);
    sea.swell = Some(Swell::open_sea([0.0, 1.0], 0.25, 6.0, 12));
    sea
}

fn build_beach_mesh_from(bed: impl Fn(f32, f32) -> f32) -> (Vec<LabVertex>, Vec<u32>) {
    let (nx, nz) = (256u32, 96u32);
    let (x0, x1) = (-160.0f32, 160.0f32);
    let (z0, z1) = (-48.0f32, 48.0f32);
    let mut vertices = Vec::with_capacity(((nx + 1) * (nz + 1)) as usize);
    for j in 0..=nz {
        for i in 0..=nx {
            let x = x0 + (x1 - x0) * i as f32 / nx as f32;
            let z = z0 + (z1 - z0) * j as f32 / nz as f32;
            let e = 0.05;
            let dx = (bed(x + e, z) - bed(x - e, z)) / (2.0 * e);
            let dz = (bed(x, z + e) - bed(x, z - e)) / (2.0 * e);
            let n = Vec3::new(-dx, 1.0, -dz).normalize();
            vertices.push(LabVertex::from_pos_normal_uv(
                [x, bed(x, z), z],
                n.to_array(),
                [x * 0.1, z * 0.1],
            ));
        }
    }
    let mut indices = Vec::with_capacity((nx * nz * 6) as usize);
    let row = nx + 1;
    for j in 0..nz {
        for i in 0..nx {
            let a = j * row + i;
            indices.extend_from_slice(&[a, a + row, a + 1, a + 1, a + row, a + row + 1]);
        }
    }
    (vertices, indices)
}

struct BeachScene {
    vertices: Vec<LabVertex>,
    indices: Vec<u32>,
    material: LabMaterial,
    model: [[f32; 4]; 4],
}

impl BeachScene {
    fn new() -> Self {
        Self::from_bed(beach_bed)
    }

    fn from_bed(bed: impl Fn(f32, f32) -> f32) -> Self {
        let (vertices, indices) = build_beach_mesh_from(bed);
        // Pale cream coral sand.
        let material = LabMaterial {
            base_color: [0.76, 0.70, 0.58, 1.0],
            roughness: 0.88,
            ..LabMaterial::EMPTY
        };
        Self {
            vertices,
            indices,
            material,
            model: Mat4::IDENTITY.to_cols_array_2d(),
        }
    }

    fn frame<'a>(&'a self, width: u32, height: u32, post: &'a PostSettings) -> FrameScene<'a> {
        // Camera 50 m from the shoreline focus [0, 0, 1]: eye = [-35, 11.5, -34], dist = 50.1 m.
        self.frame_pose(width, height, post, [-35.0, 11.5, -34.0], [0.0, 0.2, 1.0], 0.72)
    }

    fn frame_pose<'a>(
        &'a self,
        width: u32,
        height: u32,
        post: &'a PostSettings,
        eye: [f32; 3],
        target: [f32; 3],
        fov_y: f32,
    ) -> FrameScene<'a> {
        FrameScene {
            width,
            height,
            eye,
            target,
            fov_y,
            near: 0.2,
            far: 600.0,
            depth_prepass: true,
            directional_shadows: true,
            ibl: true,
            exposure_ev: 14.0,
            ambient_lux: 22_000.0,
            double_sided: false,
            post: Some(post),
            fog: FogSettings::default(),
            directional: DirectionalLightUniform::new(SUN, [1.0, 0.94, 0.84], 88_000.0),
            local_lights: &[],
            quality: FrameQuality::LAB,
            meshes: vec![FrameMesh {
                is_static: false,
                mesh_key: 1,
                material_key: 1,
                object_key: 1,
                vertices: &self.vertices,
                indices: &self.indices,
                material: &self.material,
                model: self.model,
                joints: &[],
                receiver_layer: 0,
                shadow: ShadowCast::All,
                uv1: &[],
                lod_dither: 0.0,
            }],
        }
    }
}

struct Args {
    size: (u32, u32),
    frames: u32,
    strip: (f32, f32),
    cell: f32,
    shots: Option<PathBuf>,
    plates: Option<PathBuf>,
    also_cost: bool,
}

fn parse_args() -> Result<Args, Box<dyn Error>> {
    let mut out = Args {
        size: (2560, 1440),
        frames: 32,
        strip: (256.0, 48.0),
        cell: 0.25,
        shots: None,
        plates: None,
        also_cost: false,
    };
    let mut it = std::env::args().skip(1);
    while let Some(a) = it.next() {
        match a.as_str() {
            "--size" => {
                let v = it.next().ok_or("--size needs WxH")?;
                let (w, h) = v.split_once('x').ok_or("--size needs WxH")?;
                out.size = (w.parse()?, h.parse()?);
            }
            "--strip" => {
                let v = it.next().ok_or("--strip needs LxW")?;
                let (l, w) = v.split_once('x').ok_or("--strip needs LxW")?;
                out.strip = (l.parse()?, w.parse()?);
            }
            "--cell" => out.cell = it.next().ok_or("--cell needs meters")?.parse()?,
            "--frames" => out.frames = it.next().ok_or("--frames needs count")?.parse()?,
            "--shots" => out.shots = Some(PathBuf::from(it.next().ok_or("--shots needs dir")?)),
            "--plates" => out.plates = Some(PathBuf::from(it.next().ok_or("--plates needs dir")?)),
            "--cost" => out.also_cost = true,
            other => return Err(format!("unknown argument {other}").into()),
        }
    }
    Ok(out)
}

fn write_png(path: &Path, width: u32, height: u32, pixels: &[u8]) -> Result<(), Box<dyn Error>> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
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

fn side_by_side(width: u32, height: u32, left: &[u8], right: &[u8]) -> Vec<u8> {
    let row = (width * 4) as usize;
    let mut out = vec![0u8; row * 2 * height as usize];
    for y in 0..height as usize {
        let src = y * row;
        let dst = y * row * 2;
        out[dst..dst + row].copy_from_slice(&left[src..src + row]);
        out[dst + row..dst + 2 * row].copy_from_slice(&right[src..src + row]);
    }
    out
}

const STUDIO_SKY: ([f32; 3], [f32; 3]) = ([4200.0, 5600.0, 7400.0], [1100.0, 980.0, 780.0]);

fn post_settings() -> PostSettings {
    PostSettings {
        enabled: true,
        bloom: false,
        auto_exposure: false,
        exposure_ev: 14.0,
        fxaa: false,
        taa: false,
        ..PostSettings::default()
    }
}

fn render_shots(device: &RenderDevice, args: &Args, dir: &Path) -> Result<(), Box<dyn Error>> {
    let cfg = beach_config(args.strip.0, args.strip.1, args.cell);
    let bed = AnalyticBed::new(beach_bed);
    let field = Arc::new(ShoreField::bake(
        &ShoreBakeDesc {
            level: LEVEL,
            min: [-200.0, -200.0],
            max: [200.0, 200.0],
            cell: 1.0,
            period: 6.0,
        },
        beach_bed,
    )?);
    let scene = BeachScene::new();
    let body = beach_sea();
    let post = post_settings();
    let mut pair = Vec::with_capacity(2);

    for (name, swash_on) in [("before", false), ("after", true)] {
        let mut renderer = FrameRenderer::new();
        renderer.set_studio_sky(device, Some(STUDIO_SKY));
        let water = WaterRenderer::new(device);
        water.set_tier(WaterTier::Ultra);
        water.set_bodies(&[&body]);
        water.set_shores(&[Some(Arc::clone(&field))]);
        water.set_shore_refraction(true);
        water.set_ambient_lux(22_000.0);
        water.set_clock(WaterClock {
            tick: 600,
            ..WaterClock::default()
        });
        if swash_on {
            water.enable_swash(cfg, &bed)?;
            // Warm up 10 seconds of waves so a breaking bore climbs the coral-sand slope and
            // establishes a clear wet-sand recession band.
            for _ in 0..600 {
                water.step_swash_once(1.0 / 60.0);
            }
            let st = water.swash_stats_readback()?;
            println!(
                "after swash warmup: grid {:?}, sim_time {:.2} s, wet_cells {}, damp_cells {}, max_depth {:.3} m, max_foam {:.3}, bore_cells {}",
                st.grid_size,
                st.sim_time_s,
                st.wet_cells,
                st.damp_cells,
                st.max_depth_m,
                st.max_foam,
                st.bore_cells
            );
            // Pause during capture so the captured frame matches the warmed-up instant.
            water.set_swash_paused(true);
        }
        renderer.set_translucent_layers(vec![water.layer()]);
        let pixels = renderer
            .render_offscreen(device, &scene.frame(args.size.0, args.size.1, &post))?
            .pixels;
        write_png(
            &dir.join(format!("{name}.png")),
            args.size.0,
            args.size.1,
            &pixels,
        )?;
        pair.push(pixels);
    }

    let montage = side_by_side(args.size.0, args.size.1, &pair[0], &pair[1]);
    write_png(&dir.join("montage.png"), args.size.0 * 2, args.size.1, &montage)?;

    // Also render a false-color PNG of the exported wetness / last-wet-time mask from SwashGpu.
    let mut standalone = SwashGpu::new(device.device.clone(), device.queue.clone(), cfg, &bed, false)?;
    for _ in 0..600 {
        let mut enc = device
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("swash mask warmup"),
            });
        standalone.step(&mut enc, 1.0 / 60.0);
        device.queue.submit([enc.finish()]);
    }
    let rb = standalone.readback()?;
    let [nx, nz] = rb.grid_size;
    let mut mask_rgba = vec![0u8; (nx * nz * 4) as usize];
    for idx in 0..(nx * nz) as usize {
        let [wet, last_t] = rb.wetness[idx];
        let depth = rb.state[idx][0];
        let foam = rb.foam[idx][0];
        let recency = if last_t >= 0.0 {
            (1.0 - (standalone.sim_time() - last_t) / 10.0).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let r = ((foam * 0.8 + (1.0 - wet) * 0.72).clamp(0.0, 1.0) * 255.0) as u8;
        let g = ((foam * 0.8 + wet * 0.45 + recency * 0.35).clamp(0.0, 1.0) * 255.0) as u8;
        let b = ((depth * 1.4 + wet * 0.55).clamp(0.0, 1.0) * 255.0) as u8;
        mask_rgba[idx * 4] = r;
        mask_rgba[idx * 4 + 1] = g;
        mask_rgba[idx * 4 + 2] = b;
        mask_rgba[idx * 4 + 3] = 255;
    }
    write_png(&dir.join("wetness_mask.png"), nx, nz, &mask_rgba)?;
    println!("wrote shots to {}", dir.display());
    Ok(())
}

fn measure_costs(device: &RenderDevice, args: &Args) -> Result<(), Box<dyn Error>> {
    let cfg = beach_config(args.strip.0, args.strip.1, args.cell);
    let bed = AnalyticBed::new(beach_bed);
    let cost = SwashGpu::measure_cost(device, cfg, &bed, args.frames)?;
    println!(
        "adapter: {}, viewport {}x{}, strip {}x{} m, cell {} m, grid {}x{}",
        device.adapter.get_info().name,
        args.size.0,
        args.size.1,
        cfg.strip_size[0],
        cfg.strip_size[1],
        cfg.cell_size,
        cost.grid_size[0],
        cost.grid_size[1]
    );
    println!(
        "swash compute ({} frames, {} substeps/frame, {:.2} MiB GPU): compute_ms={:?}, copy_ms={:?}, submit_ms={:.3}",
        cost.frames,
        cost.substeps_per_frame,
        cost.gpu_bytes as f64 / (1024.0 * 1024.0),
        cost.compute_ms.map(|v| (v * 1000.0).round() / 1000.0),
        cost.copy_ms.map(|v| (v * 1000.0).round() / 1000.0),
        cost.submit_ms
    );

    let field = Arc::new(ShoreField::bake(
        &ShoreBakeDesc {
            level: LEVEL,
            min: [-200.0, -200.0],
            max: [200.0, 200.0],
            cell: 1.0,
            period: 6.0,
        },
        beach_bed,
    )?);
    let scene = BeachScene::new();
    let body = beach_sea();
    let post = post_settings();
    let timed = device.capabilities.timestamp_query;

    println!("| swash | wall ms | post ms | water ms |");
    println!("|---|---|---|---|");
    for (label, swash_on) in [("off", false), ("on", true)] {
        let mut renderer = FrameRenderer::new();
        renderer.set_studio_sky(device, Some(STUDIO_SKY));
        if timed {
            renderer.set_gpu_timing(device, true);
        }
        let water = WaterRenderer::new(device);
        water.set_tier(WaterTier::Ultra);
        water.set_bodies(&[&body]);
        water.set_shores(&[Some(Arc::clone(&field))]);
        water.set_ambient_lux(22_000.0);
        if swash_on {
            water.enable_swash(cfg, &bed)?;
        }
        renderer.set_translucent_layers(vec![water.layer()]);
        let mut wall = 0.0f64;
        let mut post_ms = 0.0f32;
        let mut water_ms = 0.0f32;
        let n = args.frames.max(1);
        for i in 0..(n + 4) {
            water.set_clock(WaterClock {
                tick: 600 + u64::from(i),
                ..WaterClock::default()
            });
            let t0 = Instant::now();
            renderer.render_offscreen(device, &scene.frame(args.size.0, args.size.1, &post))?;
            if i >= 4 {
                wall += t0.elapsed().as_secs_f64() * 1000.0;
                if timed {
                    let g = renderer.gpu_timings();
                    post_ms += g.post_ms;
                    water_ms += g.water_ms;
                }
            }
        }
        println!(
            "| {label} | {:.2} | {:.3} | {:.3} |",
            wall / f64::from(n),
            post_ms / n as f32,
            water_ms / n as f32
        );
    }
    Ok(())
}

struct PoseSpec<'a> {
    prefix: &'a str,
    bed_fn: fn(f32, f32) -> f32,
    cfg: SwashConfig,
    eye: [f32; 3],
    target: [f32; 3],
    fov_y: f32,
}

fn render_pose_pair(
    device: &RenderDevice,
    args: &Args,
    dir: &Path,
    pose: &PoseSpec<'_>,
) -> Result<(), Box<dyn Error>> {
    let bed = AnalyticBed::new(pose.bed_fn);
    let field = Arc::new(ShoreField::bake(
        &ShoreBakeDesc {
            level: LEVEL,
            min: [-200.0, -200.0],
            max: [200.0, 200.0],
            cell: 1.0,
            period: 6.0,
        },
        pose.bed_fn,
    )?);
    let scene = BeachScene::from_bed(pose.bed_fn);
    let body = beach_sea();
    let post = post_settings();
    let mut pair = Vec::with_capacity(2);

    for (suffix, swash_on) in [("before", false), ("after", true)] {
        let mut renderer = FrameRenderer::new();
        renderer.set_studio_sky(device, Some(STUDIO_SKY));
        let water = WaterRenderer::new(device);
        water.set_tier(WaterTier::Ultra);
        water.set_bodies(&[&body]);
        water.set_shores(&[Some(Arc::clone(&field))]);
        water.set_shore_refraction(true);
        water.set_ambient_lux(22_000.0);
        water.set_clock(WaterClock {
            tick: 600,
            ..WaterClock::default()
        });
        if swash_on {
            water.enable_swash(pose.cfg, &bed)?;
            for _ in 0..600 {
                water.step_swash_once(1.0 / 60.0);
            }
            let st = water.swash_stats_readback()?;
            println!(
                "{} warmup: grid {:?}, sim_time {:.2} s, wet_cells {}, damp_cells {}, max_depth {:.3} m, max_foam {:.3}, bore_cells {}",
                pose.prefix,
                st.grid_size,
                st.sim_time_s,
                st.wet_cells,
                st.damp_cells,
                st.max_depth_m,
                st.max_foam,
                st.bore_cells
            );
            water.set_swash_paused(true);
        }
        renderer.set_translucent_layers(vec![water.layer()]);
        let pixels = renderer
            .render_offscreen(
                device,
                &scene.frame_pose(args.size.0, args.size.1, &post, pose.eye, pose.target, pose.fov_y),
            )?
            .pixels;
        write_png(
            &dir.join(format!("{}_{suffix}.png", pose.prefix)),
            args.size.0,
            args.size.1,
            &pixels,
        )?;
        pair.push(pixels);
    }

    let montage = side_by_side(args.size.0, args.size.1, &pair[0], &pair[1]);
    write_png(
        &dir.join(format!("{}_montage.png", pose.prefix)),
        args.size.0 * 2,
        args.size.1,
        &montage,
    )?;
    Ok(())
}

fn render_plates(device: &RenderDevice, args: &Args, dir: &Path) -> Result<(), Box<dyn Error>> {
    // Pose 1: Exact 50 m beach-slope pose matching SWASHRUNUP.
    render_pose_pair(
        device,
        args,
        dir,
        &PoseSpec {
            prefix: "pose1_50m",
            bed_fn: beach_bed,
            cfg: beach_config(args.strip.0, args.strip.1, args.cell),
            eye: [-35.0, 11.5, -34.0],
            target: [0.0, 0.2, 1.0],
            fov_y: 0.72,
        },
    )?;

    // Pose 2: Strongly curved cove-and-headland shore showing single curved shoreline and
    // uneven broken surf along the curve.
    let cfg_curved = SwashConfig {
        strip_size: [256.0, 64.0],
        edge_margin: [24.0, 9.0],
        wave_variation: 0.60,
        wave_seed: 11,
        ..beach_config(256.0, 64.0, args.cell)
    };
    render_pose_pair(
        device,
        args,
        dir,
        &PoseSpec {
            prefix: "pose2_curved",
            bed_fn: curved_beach_bed,
            cfg: cfg_curved,
            eye: [-42.0, 16.5, -44.0],
            target: [12.0, 0.2, 2.0],
            fov_y: 0.72,
        },
    )?;

    // Pose 3: Low oblique pose looking along the shoreline and right across the -X strip side
    // edge (strip placed on x in [-40, +120] so x = -40 cuts straight across the foreground).
    let cfg_oblique = SwashConfig {
        origin: [40.0, 0.0],
        strip_size: [160.0, 48.0],
        edge_margin: [20.0, 8.0],
        ..beach_config(160.0, 48.0, args.cell)
    };
    render_pose_pair(
        device,
        args,
        dir,
        &PoseSpec {
            prefix: "pose3_oblique",
            bed_fn: beach_bed,
            cfg: cfg_oblique,
            eye: [-64.0, 3.4, -14.0],
            target: [6.0, 0.1, 0.5],
            fov_y: 0.68,
        },
    )?;

    println!("wrote all swashedge plates to {}", dir.display());
    Ok(())
}

fn main() -> Result<(), Box<dyn Error>> {
    let args = parse_args()?;
    let device = RenderDevice::headless()?;
    if let Some(dir) = &args.plates {
        render_plates(&device, &args, dir)?;
        if args.also_cost {
            measure_costs(&device, &args)?;
        }
        return Ok(());
    }
    if let Some(dir) = &args.shots {
        render_shots(&device, &args, dir)?;
        if args.also_cost {
            measure_costs(&device, &args)?;
        }
        return Ok(());
    }
    measure_costs(&device, &args)
}
