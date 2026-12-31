// SPDX-License-Identifier: MPL-2.0
//! FFT ocean evidence (ADR-1969).
//!
//! Renders a 4 km sea beside the stream scene through `FrameRenderer` on the default GPU and writes
//! PNGs of the same views with the swell alone (the stand-in, what Low draws) and with the ocean,
//! on High and Ultra, at the 512 and 1024 grids (ADR-2126), plus the `normal` and `masks` debug views
//! (foam in red). Prints each frame's
//! hash. Then it times the CPU mirror, the surface query and, with `--frames`, the frame, per tier.
//! Evidence for a look by eye and for the cost table: nothing here is compared.
//!
//! `--beach` writes a separate set (50 m, 500 m, 5 km, winds 6 and 12 m/s, flags off then on)
//! and does not change the shots above. It prints the mean Rec.709 luma of the left and right
//! 64 columns of the far water.
//!
//! ```text
//! cargo run --release -p regia_terrain --example water_ocean_shots -- <out dir> [--size 1280x720] [--frames 16]
//! cargo run --release -p regia_terrain --example water_ocean_shots -- <out dir> --beach --size 2560x1440
//! ```

#[path = "../tests/water_scene/mod.rs"]
mod water_scene;

use std::error::Error;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use regia_core::glam::Mat4;
use regia_render::{FrameRenderer, LabMaterial, LabVertex, RenderDevice};
use regia_terrain::water_body::ocean::{OCEAN_QUERY_SIZE, OceanFrame, loop_fraction, tables_for};
use regia_terrain::water_body::ocean_filter::edge_column_luma;
use regia_terrain::water_body::{ShoreBakeDesc, ShoreField, WaterDebug};
use regia_terrain::{FftOcean, Swell, WaterBody, WaterClock, WaterLook, WaterRenderer, WaterTier};
use water_scene::{Camera, Object, STUDIO_SKY, StreamScene, frame, frame_far, post, stream_scene};

const SUN: [f32; 3] = [0.35, -0.65, -0.55];
const LEVEL: f32 = -0.1;

const BOAT: Camera = Camera {
    eye: [-20.0, 4.0, 0.0],
    target: [-120.0, LEVEL, -10.0],
    fov_y: 0.9,
};
const CLIFF: Camera = Camera {
    eye: [-10.0, 40.0, 30.0],
    target: [-200.0, LEVEL, -60.0],
    fov_y: 0.9,
};

fn ocean() -> FftOcean {
    FftOcean {
        wind_speed: 14.0,
        wind_direction: [-1.0, -0.25],
        seed: 11,
        ..FftOcean::default()
    }
}

fn sea() -> WaterBody {
    sea_on_grid(0)
}

fn sea_on_grid(grid: u32) -> WaterBody {
    let mut sea = WaterBody::plane([0.0, LEVEL, 0.0], [2000.0, 2000.0], WaterLook::ocean());
    sea.ocean = Some(FftOcean { grid, ..ocean() });
    sea
}

struct Args {
    out: PathBuf,
    size: (u32, u32),
    frames: u32,
    beach: bool,
}

fn parse_args() -> Result<Args, Box<dyn Error>> {
    let mut it = std::env::args().skip(1);
    let mut out = None;
    let mut size = (1280, 720);
    let mut frames = 0;
    let mut beach = false;
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--beach" => beach = true,
            "--size" => {
                let v = it.next().ok_or("--size needs WxH")?;
                let (w, h) = v.split_once('x').ok_or("--size needs WxH")?;
                size = (w.parse()?, h.parse()?);
            }
            "--frames" => frames = it.next().ok_or("--frames needs a number")?.parse()?,
            _ => out = Some(PathBuf::from(arg)),
        }
    }
    Ok(Args {
        out: out.ok_or("usage: water_ocean_shots <out dir> [--size WxH] [--frames N] [--beach]")?,
        size,
        frames,
        beach,
    })
}

fn write_png(path: &Path, size: (u32, u32), pixels: &[u8]) -> Result<(), Box<dyn Error>> {
    let file = std::fs::File::create(path)?;
    let mut encoder = png::Encoder::new(std::io::BufWriter::new(file), size.0, size.1);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.write_header()?.write_image_data(pixels)?;
    Ok(())
}

fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, b| {
        (h ^ u64::from(*b)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

struct Shot {
    camera: Camera,
    tier: WaterTier,
    ocean: bool,
    debug: WaterDebug,
    tick: u64,
    grid: u32,
}

fn shot(
    device: &RenderDevice,
    scene: &StreamScene,
    shot: &Shot,
    size: (u32, u32),
) -> Result<Vec<u8>, Box<dyn Error>> {
    let mut renderer = FrameRenderer::new();
    renderer.set_studio_sky(device, Some(STUDIO_SKY));
    let water = WaterRenderer::new(device);
    let sea = sea_on_grid(shot.grid);
    water.set_tier(shot.tier);
    water.set_clock(WaterClock {
        tick: shot.tick,
        ..WaterClock::default()
    });
    water.set_bodies(&[&sea]);
    water.set_ocean_draw(shot.ocean);
    water.set_debug(shot.debug);
    water.set_ambient_lux(18_000.0);
    renderer.set_translucent_layers(vec![water.layer()]);
    let post = post();
    let out = renderer.render_offscreen(device, &frame(scene, shot.camera, size.0, size.1, &post, SUN))?;
    Ok(out.pixels)
}

/// The mean wall time of `f` over `n` runs (ms).
fn timed(n: u32, mut f: impl FnMut(u32)) -> f64 {
    let start = Instant::now();
    for i in 0..n {
        f(i);
    }
    start.elapsed().as_secs_f64() * 1000.0 / f64::from(n)
}

/// Sun ahead of a camera looking +Z, 7° above the horizon. The vector is the direction light travels.
const BEACH_SUN: [f32; 3] = [0.0, -0.12186934, -0.99254615];
const BEACH_FAR: f32 = 20_000.0;
const BEACH_HALF: f32 = 8_000.0;

fn smoothstep01(t: f32) -> f32 {
    let x = t.clamp(0.0, 1.0);
    x * x * (3.0 - 2.0 * x)
}

/// Coastal profile relative to `eye_z`: dry beach near the camera (`dz <= 2.5 m`), wet shoreline
/// crossing `LEVEL` at `dz = 6 m`, centimetre-deep wade-in (`dz = 6..16 m`), shallow `0.45 m`
/// sand flats (`dz = 16..40 m`), then a smooth reef drop-off (`dz = 40..64 m`) to `26 m` deep.
fn bed_y(z: f32, eye_z: f32) -> f32 {
    let dz = z - eye_z;
    let dry = LEVEL + 0.40;
    let shallow = LEVEL - 0.45;
    let deep = LEVEL - 26.0;
    if dz <= 2.5 {
        dry
    } else if dz < 6.0 {
        dry + (LEVEL - dry) * smoothstep01((dz - 2.5) / 3.5)
    } else if dz < 16.0 {
        let t = (dz - 6.0) / 10.0;
        LEVEL + (shallow - LEVEL) * (0.3 * t + 0.7 * t * t)
    } else if dz < 40.0 {
        shallow
    } else if dz < 64.0 {
        shallow + (deep - shallow) * smoothstep01((dz - 40.0) / 24.0)
    } else {
        deep
    }
}

/// Non-uniform Z samples across `[-BEACH_HALF, BEACH_HALF]`: `1 m` resolution over the beach,
/// shallow flats and reef drop-off around `eye_z`, coarse beyond.
fn beach_z_coords(eye_z: f32) -> Vec<f32> {
    let mut zs = Vec::new();
    let fine_lo = (eye_z - 16.0).max(-BEACH_HALF);
    let fine_hi = (eye_z + 100.0).min(BEACH_HALF);
    let coarse_before = 12u32;
    for k in 0..coarse_before {
        let t = k as f32 / coarse_before as f32;
        zs.push(-BEACH_HALF + (fine_lo + BEACH_HALF) * t);
    }
    let fine_steps = ((fine_hi - fine_lo).round().max(1.0)) as u32;
    for k in 0..=fine_steps {
        let t = k as f32 / fine_steps as f32;
        zs.push(fine_lo + (fine_hi - fine_lo) * t);
    }
    let coarse_after = 24u32;
    for k in 1..=coarse_after {
        let t = k as f32 / coarse_after as f32;
        zs.push(fine_hi + (BEACH_HALF - fine_hi) * t * t);
    }
    zs
}

/// A sand beach: dry sand flat, shallow wade-in and reef drop-off in front of `eye_z`.
fn sand_scene(eye_z: f32) -> StreamScene {
    let nx = 8u32;
    let zs = beach_z_coords(eye_z);
    let nz = (zs.len() - 1) as u32;
    let mut vertices = Vec::new();
    for &z in &zs {
        let y = bed_y(z, eye_z);
        let dz = (bed_y(z + 0.1, eye_z) - bed_y(z - 0.1, eye_z)) / 0.2;
        let len = (1.0 + dz * dz).sqrt();
        let n = [0.0, 1.0 / len, -dz / len];
        for i in 0..=nx {
            let x = -BEACH_HALF + 2.0 * BEACH_HALF * i as f32 / nx as f32;
            vertices.push(LabVertex::from_pos_normal_uv([x, y, z], n, [x * 0.01, z * 0.01]));
        }
    }
    let mut indices = Vec::new();
    for j in 0..nz {
        for i in 0..nx {
            let a = j * (nx + 1) + i;
            let b = a + 1;
            let c = a + nx + 1;
            indices.extend([a, c, b, b, c, c + 1]);
        }
    }
    StreamScene {
        objects: vec![Object {
            vertices,
            indices,
            material: LabMaterial {
                base_color: [0.76, 0.71, 0.52, 1.0],
                roughness: 0.92,
                ..LabMaterial::EMPTY
            },
            mesh_key: 1,
            material_key: 1,
            model: Mat4::IDENTITY.to_cols_array_2d(),
        }],
        stream: WaterBody::plane([0.0, LEVEL, 0.0], [1.0, 1.0], WaterLook::ocean()),
        pebbles: Vec::new(),
    }
}

/// Baked shore field over the visible beach and reef around `eye_z` so waves shoal inside the
/// reef, dry flats stay dry, and the full FFT ocean runs past the reef.
fn beach_shore(eye_z: f32) -> Result<Arc<ShoreField>, Box<dyn Error>> {
    let field = ShoreField::bake(
        &ShoreBakeDesc {
            level: LEVEL,
            min: [-240.0, eye_z - 32.0],
            max: [240.0, eye_z + 128.0],
            cell: 0.5,
            period: 8.0,
        },
        |_x, z| bed_y(z, eye_z),
    )?;
    Ok(Arc::new(field))
}

fn beach_camera(dist: f32) -> Camera {
    // Pitch puts the horizon near 40% of the frame at fov 0.9 (tan θ = 0.2 * tan(fov/2)).
    let eye_h = 1.7;
    let drop = 80.0 * 0.09661;
    Camera {
        eye: [0.0, eye_h, -dist],
        target: [0.0, eye_h - drop, -dist + 80.0],
        fov_y: 0.9,
    }
}

fn beach_sea(wind: f32, look: WaterLook, foam_look: bool, tile_blend: bool) -> WaterBody {
    let mut sea = WaterBody::plane([0.0, LEVEL, 0.0], [BEACH_HALF, BEACH_HALF], look);
    // Sheltered ripples inside the reef; the full FFT ocean takes over past shore_start (24 m).
    sea.swell = Some(Swell::open_sea([0.2, 1.0], 0.08, 8.0, 6));
    sea.ocean = Some(FftOcean {
        wind_speed: wind,
        wind_direction: [0.2, 1.0],
        seed: 11,
        foam_look,
        tile_blend,
        ..FftOcean::default()
    });
    sea
}

fn beach_shot(
    device: &RenderDevice,
    scene: &StreamScene,
    sea: &WaterBody,
    shore: &Arc<ShoreField>,
    camera: Camera,
    size: (u32, u32),
) -> Result<Vec<u8>, Box<dyn Error>> {
    let mut renderer = FrameRenderer::new();
    renderer.set_studio_sky(device, Some(STUDIO_SKY));
    let water = WaterRenderer::new(device);
    water.set_tier(WaterTier::High);
    water.set_clock(WaterClock {
        tick: 3600,
        ..WaterClock::default()
    });
    water.set_bodies(&[sea]);
    water.set_shores(&[Some(Arc::clone(shore))]);
    water.set_ocean_draw(true);
    water.set_ambient_lux(18_000.0);
    renderer.set_translucent_layers(vec![water.layer()]);
    let post = post();
    let out = renderer.render_offscreen(
        device,
        &frame_far(scene, camera, size.0, size.1, &post, BEACH_SUN, BEACH_FAR),
    )?;
    Ok(out.pixels)
}

fn beach(device: &RenderDevice, args: &Args) -> Result<(), Box<dyn Error>> {
    let y0 = (args.size.1 as f32 * 0.46) as u32;
    let y1 = (args.size.1 as f32 * 0.92) as u32;
    for dist in [50.0f32, 500.0, 5000.0] {
        let camera = beach_camera(dist);
        let scene = sand_scene(-dist);
        let shore = beach_shore(-dist)?;
        for wind in [6.0f32, 12.0] {
            for (tag, foam_look, tile_blend, look) in [
                ("before", false, false, WaterLook::ocean()),
                ("after", true, true, WaterLook::cove()),
            ] {
                let sea = beach_sea(wind, look, foam_look, tile_blend);
                let pixels = beach_shot(device, &scene, &sea, &shore, camera, args.size)?;
                let name = format!("beach_{tag}_d{dist:.0}_w{wind:.0}.png");
                write_png(&args.out.join(&name), args.size, &pixels)?;
                let (left, right) = edge_column_luma(&pixels, args.size.0, args.size.1, y0, y1, 64)
                    .ok_or("edge luma rectangle does not fit")?;
                let delta = left - right;
                println!(
                    "{name}: left64 {left:.2} right64 {right:.2} delta {delta:.2} hash {:016x}",
                    fnv1a(&pixels)
                );
            }
        }
    }
    // Wall time of the water frame at this size. Foam and the tile filter are extra taps in the
    // existing water pass, not extra passes. Eight frames after four warm-up frames.
    let dist = 500.0;
    let camera = beach_camera(dist);
    let scene = sand_scene(-dist);
    let shore = beach_shore(-dist)?;
    let reps = args.frames.max(8);
    for (tag, foam_look, tile_blend, look) in [
        ("before", false, false, WaterLook::ocean()),
        ("after", true, true, WaterLook::cove()),
    ] {
        let sea = beach_sea(12.0, look, foam_look, tile_blend);
        let mut renderer = FrameRenderer::new();
        renderer.set_studio_sky(device, Some(STUDIO_SKY));
        let water = WaterRenderer::new(device);
        water.set_tier(WaterTier::High);
        water.set_bodies(&[&sea]);
        water.set_shores(&[Some(Arc::clone(&shore))]);
        water.set_ocean_draw(true);
        water.set_ambient_lux(18_000.0);
        renderer.set_translucent_layers(vec![water.layer()]);
        let post = post();
        let mut wall = 0.0;
        for i in 0..(reps + 4) {
            water.set_clock(WaterClock {
                tick: 3600 + u64::from(i),
                ..WaterClock::default()
            });
            let start = Instant::now();
            renderer.render_offscreen(
                device,
                &frame_far(
                    &scene,
                    camera,
                    args.size.0,
                    args.size.1,
                    &post,
                    BEACH_SUN,
                    BEACH_FAR,
                ),
            )?;
            if i >= 4 {
                wall += start.elapsed().as_secs_f64() * 1000.0;
            }
        }
        println!(
            "beach frame {tag} {}x{} wind 12, {} frames: {:.2} ms",
            args.size.0,
            args.size.1,
            reps,
            wall / f64::from(reps)
        );
    }
    Ok(())
}

fn main() -> Result<(), Box<dyn Error>> {
    let args = parse_args()?;
    std::fs::create_dir_all(&args.out)?;
    let device = RenderDevice::headless()?;
    if args.beach {
        return beach(&device, &args);
    }
    let scene = stream_scene();
    println!(
        "ocean: Hs {:.2} m, peak {:.0} m",
        ocean().expected_height(),
        ocean().peak_wavelength()
    );
    for (view, camera) in [("boat", BOAT), ("cliff", CLIFF)] {
        let modes = [
            ("swell_high", WaterTier::High, false, WaterDebug::Off, 0),
            ("ocean_high", WaterTier::High, true, WaterDebug::Off, 0),
            ("ocean_ultra", WaterTier::Ultra, true, WaterDebug::Off, 0),
            ("ocean_grid512", WaterTier::High, true, WaterDebug::Off, 512),
            ("ocean_grid1024", WaterTier::High, true, WaterDebug::Off, 1024),
            ("ocean_normal", WaterTier::High, true, WaterDebug::Normal, 0),
            ("ocean_masks", WaterTier::High, true, WaterDebug::Masks, 0),
            (
                "ocean_masks_grid1024",
                WaterTier::High,
                true,
                WaterDebug::Masks,
                1024,
            ),
        ];
        for (name, tier, ocean, debug, grid) in modes {
            let pixels = shot(
                &device,
                &scene,
                &Shot {
                    camera,
                    tier,
                    ocean,
                    debug,
                    tick: 3600,
                    grid,
                },
                args.size,
            )?;
            write_png(&args.out.join(format!("{view}_{name}.png")), args.size, &pixels)?;
            println!("{view}_{name}: {:016x}", fnv1a(&pixels));
        }
    }

    // The CPU side.
    let o = ocean();
    let start = Instant::now();
    let tables128 = Arc::new(regia_terrain::water_body::OceanTables::new(&o, OCEAN_QUERY_SIZE));
    let tables_ms = start.elapsed().as_secs_f64() * 1000.0;
    let modes: usize = tables128.bands.iter().map(|b| b.modes.len()).sum();
    println!("tables 128: {tables_ms:.1} ms, {modes} modes");
    let mirror = timed(32, |i| {
        let f = OceanFrame::at(&tables128, loop_fraction(f64::from(i) / 60.0));
        std::hint::black_box(f.rise);
    });
    println!("mirror 128, fresh buffers: {mirror:.2} ms per frame");
    let maps = OceanFrame::at(&tables_for(&o, OCEAN_QUERY_SIZE), loop_fraction(1.0));
    let sample_us = timed(100_000, |i| {
        std::hint::black_box(maps.sample(i as f32 * 0.37, i as f32 * -0.21));
    }) * 1000.0;
    println!("sample: {sample_us:.3} us");
    println!(
        "foamed (J under 1 - onset): {:.2} % of the longest tile",
        100.0 * maps.compressed_share(1.0 - o.foam_onset, 256)
    );
    let sea = sea();
    let clock = WaterClock {
        tick: 60,
        ..WaterClock::default()
    };
    let _ = sea.surface(0.0, 0.0, &clock);
    let surface_us = timed(10_000, |i| {
        std::hint::black_box(sea.surface(i as f32 * 0.09, i as f32 * -0.05, &clock));
    }) * 1000.0;
    println!("surface query, frame cached: {surface_us:.3} us");
    let ticks = timed(32, |i| {
        let c = WaterClock {
            tick: 1000 + u64::from(i),
            ..WaterClock::default()
        };
        for j in 0..800 {
            std::hint::black_box(sea.surface(j as f32 * 0.5, 3.0, &c));
        }
    });
    println!("one tick of 800 queries, mirror included: {ticks:.2} ms");

    // The frame, per tier.
    if args.frames > 0 {
        println!(
            "frame ({}x{}, {} frames), ms wall:",
            args.size.0, args.size.1, args.frames
        );
        for tier in [WaterTier::Low, WaterTier::High, WaterTier::Ultra] {
            for draw in [false, true] {
                let mut renderer = FrameRenderer::new();
                renderer.set_studio_sky(&device, Some(STUDIO_SKY));
                let water = WaterRenderer::new(&device);
                water.set_tier(tier);
                water.set_bodies(&[&sea]);
                water.set_ocean_draw(draw);
                water.set_ambient_lux(18_000.0);
                renderer.set_translucent_layers(vec![water.layer()]);
                renderer
                    .register_pass(water.ocean_pass())
                    .map_err(|e| e.to_string())?;
                let post = post();
                let mut wall = 0.0;
                for i in 0..(args.frames + 4) {
                    water.set_clock(WaterClock {
                        tick: 600 + u64::from(i),
                        ..WaterClock::default()
                    });
                    let start = Instant::now();
                    renderer.render_offscreen(
                        &device,
                        &frame(&scene, BOAT, args.size.0, args.size.1, &post, SUN),
                    )?;
                    if i >= 4 {
                        wall += start.elapsed().as_secs_f64() * 1000.0;
                    }
                }
                println!(
                    "  {:6} ocean_draw {draw:5}: {:.1}",
                    tier.name(),
                    wall / f64::from(args.frames)
                );
            }
        }
    }
    Ok(())
}
