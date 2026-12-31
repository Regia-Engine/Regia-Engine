// SPDX-License-Identifier: MIT-0
//! One offscreen shot of the beach lab from the 50 m pose.
//!
//! ```text
//! cargo run --release -p beach_lab -- --out beach_lab_50m.png
//! ```
//!
//! With `--tide` it draws the dig-and-tide strip instead: a hole at the shore through one tide. With `--shallow` it
//! draws a creek that runs into the sea, from three fixed cameras side by side. Use `--sediment` to
//! see the same creek carry sand from the pool to the shore.

use std::error::Error;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use beach_lab::shallow::{PLATES, RUN_SECONDS, creek_bed, creek_config, creek_pieces};
use beach_lab::tide::{dig_and_tide, draw_strip};
use beach_lab::{
    CAMERA_EYE, CAMERA_TARGET, LabPiece, WARMUP_STEPS, beach_bed, beach_bed_source, beach_sea, beach_swash,
    lab_pieces,
};
use regia_render::{
    DirectionalLightUniform, FogSettings, FrameMesh, FrameQuality, FrameRenderer, FrameScene, PostSettings,
    RenderDevice, ShadowCast,
};
use regia_terrain::shallow_water::{SeaPoint, ShallowDrawFeed, ShallowSea, ShallowWaterGpu};
use regia_terrain::water_body::{ShoreBakeDesc, ShoreField};
use regia_terrain::{AnalyticBed, WaterBody, WaterClock, WaterRenderer, WaterTier};

const SUN: [f32; 3] = [0.42, -0.52, -0.74];
const STUDIO_SKY: ([f32; 3], [f32; 3]) = ([4200.0, 5600.0, 7400.0], [1100.0, 980.0, 780.0]);

fn main() -> Result<(), Box<dyn Error>> {
    let (out, picture) = parse_out()?;
    match picture {
        Picture::Tide => tide_strip(&out),
        Picture::Beach => render_shot(&RenderDevice::headless()?, &out),
        Picture::Creek | Picture::Sediment => creek_strip(
            &RenderDevice::headless()?,
            &out,
            matches!(picture, Picture::Sediment),
        ),
    }
}

/// What to draw.
#[derive(Clone, Copy)]
enum Picture {
    Beach,
    Tide,
    Creek,
    Sediment,
}

/// The picture's path and what it shows.
fn parse_out() -> Result<(PathBuf, Picture), Box<dyn Error>> {
    let mut args = std::env::args().skip(1);
    let mut out = None;
    let mut picture = Picture::Beach;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--out" => {
                out = Some(PathBuf::from(args.next().ok_or("--out needs a path")?));
            }
            "--tide" => picture = Picture::Tide,
            "--shallow" if !matches!(picture, Picture::Sediment) => picture = Picture::Creek,
            "--shallow" | "--sediment" => picture = Picture::Sediment,
            // The lab never opens a window.
            "--headless" => {}
            "--help" | "-h" => {
                println!(
                    "cargo run --release -p beach_lab -- --headless [--tide | --shallow | --sediment] --out <png>"
                );
                std::process::exit(0);
            }
            other => return Err(format!("unknown argument {other}").into()),
        }
    }
    let default = match picture {
        Picture::Beach => "beach_lab_50m.png",
        Picture::Tide => "beach_lab_tide.png",
        Picture::Creek => "beach_lab_shallow.png",
        Picture::Sediment => "beach_lab_sediment.png",
    };
    Ok((out.unwrap_or_else(|| default.into()), picture))
}

fn tide_strip(out: &Path) -> Result<(), Box<dyn Error>> {
    let panels = dig_and_tide()?;
    for panel in &panels {
        println!(
            "{:<24} sea {:+.2} m, hole {:.3} m deep, water {:.1} m³, soaked {:+.2} m³, unexplained {:+.4} m³",
            panel.name,
            panel.sea_level,
            panel.hole_depth,
            panel.budget.stored,
            panel.budget.soaked,
            panel.budget.error(),
        );
    }
    let (width, height, pixels) = draw_strip(&panels, 4);
    write_png(out, width, height, &pixels)?;
    println!("beach-lab tide strip {width}x{height} wrote {}", out.display());
    Ok(())
}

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

fn write_png(path: &Path, width: u32, height: u32, pixels: &[u8]) -> Result<(), Box<dyn Error>> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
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

fn render_shot(device: &RenderDevice, out: &Path) -> Result<(), Box<dyn Error>> {
    let width = 1600u32;
    let height = 900u32;
    let cfg = beach_swash();
    let bed = beach_bed_source();
    let pieces = lab_pieces();
    let body = beach_sea();
    let post = post_settings();
    let mut renderer = FrameRenderer::new();
    renderer.set_studio_sky(device, Some(STUDIO_SKY));
    let water = lab_water(device, &body, beach_bed)?;
    water.set_clock(WaterClock {
        tick: 600,
        ..WaterClock::default()
    });
    water.enable_swash(cfg, &bed)?;
    for _ in 0..WARMUP_STEPS {
        water.step_swash_once(1.0 / 60.0);
    }
    water.set_swash_paused(true);
    renderer.set_translucent_layers(vec![water.layer()]);
    let scene = lab_scene([width, height], CAMERA_EYE, CAMERA_TARGET, &post, &pieces);
    let pixels = renderer.render_offscreen(device, &scene)?.pixels;
    write_png(out, width, height, &pixels)?;
    println!(
        "beach-lab shot {}x{} eye {:?} target {:?} distance {:.2} m wrote {}",
        width,
        height,
        CAMERA_EYE,
        CAMERA_TARGET,
        beach_lab::camera_distance_m(),
        out.display()
    );
    Ok(())
}

/// The water renderer of the shots, with `body` as the sea over `bed`.
fn lab_water(
    device: &RenderDevice,
    body: &WaterBody,
    bed: fn(f32, f32) -> f32,
) -> Result<WaterRenderer, Box<dyn Error>> {
    let field = ShoreField::bake(
        &ShoreBakeDesc {
            level: beach_lab::SEA_LEVEL,
            min: [-200.0, -200.0],
            max: [200.0, 200.0],
            cell: 1.0,
            period: 6.0,
        },
        bed,
    )?;
    let water = WaterRenderer::new(device);
    water.set_tier(WaterTier::Ultra);
    water.set_bodies(&[body]);
    water.set_shores(&[Some(Arc::new(field))]);
    water.set_shore_refraction(true);
    water.set_ambient_lux(22_000.0);
    Ok(water)
}

/// `pieces` in the light of the shots, seen from `eye`.
fn lab_scene<'a>(
    [width, height]: [u32; 2],
    eye: [f32; 3],
    target: [f32; 3],
    post: &'a PostSettings,
    pieces: &'a [LabPiece],
) -> FrameScene<'a> {
    let meshes: Vec<FrameMesh<'_>> = pieces
        .iter()
        .enumerate()
        .map(|(index, piece)| FrameMesh {
            is_static: false,
            mesh_key: (index + 1) as u64,
            material_key: (index + 1) as u64,
            object_key: (index + 1) as u64,
            vertices: &piece.vertices,
            indices: &piece.indices,
            material: &piece.material,
            model: piece.model,
            joints: &[],
            receiver_layer: 0,
            shadow: ShadowCast::All,
            uv1: &[],
            lod_dither: 0.0,
        })
        .collect();
    FrameScene {
        width,
        height,
        eye,
        target,
        fov_y: 0.72,
        near: 0.2,
        far: 600.0,
        depth_prepass: true,
        directional_shadows: true,
        ibl: true,
        exposure_ev: 14.0,
        ambient_lux: 22_000.0,
        double_sided: true,
        post: Some(post),
        fog: FogSettings::default(),
        directional: DirectionalLightUniform::new(SUN, [1.0, 0.94, 0.84], 88_000.0),
        local_lights: &[],
        quality: FrameQuality::LAB,
        meshes,
    }
}

/// Lets the creek run, then draws it from every fixed camera, left to right.
fn creek_strip(device: &RenderDevice, out: &Path, sediment: bool) -> Result<(), Box<dyn Error>> {
    const SIZE: [u32; 2] = [960, 540];
    /// Pictures before the plates, for the foam to build up: it grows from one drawn frame to the next.
    const FOAM_FRAMES: u64 = 60;
    /// Clock ticks from one of those pictures to the next, a twentieth of a second.
    const TICKS: u64 = 3;

    let pieces = creek_pieces();
    let body = beach_sea();
    let post = post_settings();
    let mut renderer = FrameRenderer::new();
    renderer.set_studio_sky(device, Some(STUDIO_SKY));
    let water = lab_water(device, &body, creek_bed)?;
    renderer.set_translucent_layers(vec![water.layer()]);
    let mut config = creek_config();
    config.sediment.enabled = sediment;
    let mut solver = ShallowWaterGpu::new(device, config, [0.0, 0.0], &AnalyticBed::new(creek_bed))?;

    let mut clock = WaterClock::default();
    let seconds = TICKS as f32 * clock.step_seconds as f32;
    let frames = (RUN_SECONDS / seconds) as u64;
    for frame in 0..frames {
        clock.tick += TICKS;
        solver.set_sea(Some(ShallowSea::sampled(
            beach_lab::SEA_LEVEL,
            &solver.window(),
            &solver.config().coupling,
            |x, z| {
                body.surface(x, z, &clock).map(|sea| SeaPoint {
                    height: sea.height,
                    velocity: [sea.velocity[0], sea.velocity[2]],
                })
            },
        )));
        solver.advance(seconds);
        if frame + FOAM_FRAMES >= frames {
            water.set_clock(clock);
            water.set_shallow(Some(ShallowDrawFeed::new(&solver)));
            let small = SIZE.map(|side| side / 6);
            let scene = lab_scene(small, PLATES[0].eye, PLATES[0].target, &post, &pieces);
            renderer.render_offscreen(device, &scene)?;
        }
    }

    if let Some(layer) = solver.read_sediment()? {
        let budget = layer.budget();
        println!(
            "Creek after {RUN_SECONDS} s in cubic meters: {:.6} suspended, {:.6} dropped, {:.6} removed, error {:.3e}",
            budget.suspended,
            budget.dropped,
            budget.removed,
            budget.error()
        );
    }
    let row = SIZE[0] as usize * 4;
    let mut strip = vec![0u8; row * PLATES.len() * SIZE[1] as usize];
    for (index, plate) in PLATES.iter().enumerate() {
        // Each plate has its own frame renderer: no camera sees another one's history.
        let mut renderer = FrameRenderer::new();
        renderer.set_studio_sky(device, Some(STUDIO_SKY));
        renderer.set_translucent_layers(vec![water.layer()]);
        let scene = lab_scene(SIZE, plate.eye, plate.target, &post, &pieces);
        let pixels = renderer.render_offscreen(device, &scene)?.pixels;
        for (to, from) in strip
            .chunks_exact_mut(row * PLATES.len())
            .zip(pixels.chunks_exact(row))
        {
            to[index * row..(index + 1) * row].copy_from_slice(from);
        }
        let cells = water.shallow_draw_stats().map_or(0, |stats| stats.drawn_cells);
        println!(
            "{:<8} eye {:?} target {:?}: {cells} cells drawn",
            plate.name, plate.eye, plate.target
        );
    }
    let width = SIZE[0] * PLATES.len() as u32;
    write_png(out, width, SIZE[1], &strip)?;
    println!(
        "beach-lab creek strip {width}x{} wrote {}",
        SIZE[1],
        out.display()
    );
    Ok(())
}
