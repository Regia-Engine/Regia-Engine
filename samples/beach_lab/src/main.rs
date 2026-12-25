// SPDX-License-Identifier: MIT-0
//! One offscreen shot of the beach lab from the 50 m pose.
//!
//! ```text
//! cargo run --release -p beach_lab -- --out beach_lab_50m.png
//! ```

use std::error::Error;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use beach_lab::{
    CAMERA_EYE, CAMERA_TARGET, WARMUP_STEPS, beach_bed, beach_bed_source, beach_sea, beach_swash, lab_pieces,
};
use regia_render::{
    DirectionalLightUniform, FogSettings, FrameMesh, FrameQuality, FrameRenderer, FrameScene, PostSettings,
    RenderDevice, ShadowCast,
};
use regia_terrain::water_body::{ShoreBakeDesc, ShoreField};
use regia_terrain::{WaterClock, WaterRenderer, WaterTier};

const SUN: [f32; 3] = [0.42, -0.52, -0.74];
const STUDIO_SKY: ([f32; 3], [f32; 3]) = ([4200.0, 5600.0, 7400.0], [1100.0, 980.0, 780.0]);

fn main() -> Result<(), Box<dyn Error>> {
    let out = parse_out()?;
    let device = RenderDevice::headless()?;
    render_shot(&device, &out)
}

fn parse_out() -> Result<PathBuf, Box<dyn Error>> {
    let mut args = std::env::args().skip(1);
    let mut out = PathBuf::from("beach_lab_50m.png");
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--out" => {
                out = PathBuf::from(args.next().ok_or("--out needs a path")?);
            }
            "--help" | "-h" => {
                println!("cargo run --release -p beach_lab -- --out <png>");
                std::process::exit(0);
            }
            other => return Err(format!("unknown argument {other}").into()),
        }
    }
    Ok(out)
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
    let field = Arc::new(ShoreField::bake(
        &ShoreBakeDesc {
            level: beach_lab::SEA_LEVEL,
            min: [-200.0, -200.0],
            max: [200.0, 200.0],
            cell: 1.0,
            period: 6.0,
        },
        beach_bed,
    )?);
    let pieces = lab_pieces();
    let body = beach_sea();
    let post = post_settings();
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
    water.enable_swash(cfg, &bed)?;
    for _ in 0..WARMUP_STEPS {
        water.step_swash_once(1.0 / 60.0);
    }
    water.set_swash_paused(true);
    renderer.set_translucent_layers(vec![water.layer()]);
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
    let scene = FrameScene {
        width,
        height,
        eye: CAMERA_EYE,
        target: CAMERA_TARGET,
        fov_y: 0.72,
        near: 0.2,
        far: 600.0,
        depth_prepass: true,
        directional_shadows: true,
        ibl: true,
        exposure_ev: 14.0,
        ambient_lux: 22_000.0,
        double_sided: true,
        post: Some(&post),
        fog: FogSettings::default(),
        directional: DirectionalLightUniform::new(SUN, [1.0, 0.94, 0.84], 88_000.0),
        local_lights: &[],
        quality: FrameQuality::LAB,
        meshes,
    };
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
