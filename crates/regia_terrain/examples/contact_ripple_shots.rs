// SPDX-License-Identifier: MPL-2.0
//! Contact-ripple evidence (ADR-16548).
//!
//! Draws a calm lake from above with three sprite sets (a dropped rock, a wading line, driftwood
//! along a path) and writes a PNG of each, plus a slope preview. An empty field is drawn twice
//! and the hashes are compared. `--cost` prints the CPU raster time and the frame `post_ms`
//! with and without sprites.
//!
//! ```text
//! cargo run --release -p regia_terrain --example contact_ripple_shots -- <out dir> [--cost]
//! ```

use std::error::Error;
use std::path::{Path, PathBuf};
use std::time::Instant;

use regia_render::{
    DirectionalLightUniform, FogSettings, FrameQuality, FrameRenderer, FrameScene, PostSettings, RenderDevice,
};
use regia_terrain::water_body::{
    CONTACT_HALF_M, CONTACT_MAP_SIZE, ContactRippleField, WaterBody, WaterClock, WaterLook, WaterRenderer,
};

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

fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, b| {
        (h ^ u64::from(*b)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

fn lake() -> WaterBody {
    let mut look = WaterLook::lake();
    look.normal_strength = 0.08;
    WaterBody::plane([0.0, 0.0, 0.0], [40.0, 40.0], look)
}

fn scene<'a>(width: u32, height: u32, post: &'a PostSettings) -> FrameScene<'a> {
    FrameScene {
        width,
        height,
        eye: [0.0, 14.0, 10.0],
        target: [0.0, 0.0, 0.0],
        fov_y: 0.7,
        near: 0.1,
        far: 200.0,
        depth_prepass: true,
        directional_shadows: false,
        ibl: false,
        exposure_ev: 14.0,
        ambient_lux: 18_000.0,
        double_sided: false,
        post: Some(post),
        fog: FogSettings::default(),
        directional: DirectionalLightUniform::new([0.35, -0.65, -0.55], [1.0, 0.96, 0.9], 90_000.0),
        local_lights: &[],
        quality: FrameQuality::LAB,
        meshes: Vec::new(),
    }
}

fn rock() -> ContactRippleField {
    let mut field = ContactRippleField::default();
    field.put([0.0, 0.0, 0.0], 1.4, 1.2).expect("rock");
    field.tick(0.15);
    field
}

fn wading() -> ContactRippleField {
    let mut field = ContactRippleField::default();
    for step in 0..6 {
        let z = -3.0 + step as f32 * 1.2;
        field.put([0.4, 0.0, z], 0.7, 0.45).expect("step");
        field.tick(0.08);
    }
    field
}

fn driftwood() -> ContactRippleField {
    let mut field = ContactRippleField::default();
    for step in 0..5 {
        let t = step as f32;
        field
            .put([-2.0 + t * 0.9, 0.0, (t * 0.7).sin()], 0.9, 0.55)
            .expect("bob");
        field.tick(0.12);
    }
    field
}

fn slope_rgba(field: &ContactRippleField) -> Vec<u8> {
    let n = CONTACT_MAP_SIZE;
    let slopes = field.raster([0.0, 0.0], CONTACT_HALF_M, n);
    let mut rgba = vec![0u8; (n * n * 4) as usize];
    let pairs = slopes.as_chunks::<2>().0;
    for (i, pair) in pairs.iter().enumerate() {
        let mag = ((pair[0] * pair[0] + pair[1] * pair[1]).sqrt() * 90.0).clamp(0.0, 255.0) as u8;
        let o = i * 4;
        rgba[o] = mag;
        rgba[o + 1] = mag;
        rgba[o + 2] = 32u8.saturating_add(mag / 3);
        rgba[o + 3] = 255;
    }
    rgba
}

fn draw(
    device: &RenderDevice,
    post: &PostSettings,
    field: &ContactRippleField,
    width: u32,
    height: u32,
) -> Result<Vec<u8>, Box<dyn Error>> {
    let mut renderer = FrameRenderer::new();
    let water = WaterRenderer::new(device);
    water.set_bodies(&[&lake()]);
    water.set_ambient_lux(18_000.0);
    water.set_clock(WaterClock::default());
    water.set_contact_ripples(field);
    renderer.set_translucent_layers(vec![water.layer()]);
    Ok(renderer
        .render_offscreen(device, &scene(width, height, post))?
        .pixels)
}

fn main() -> Result<(), Box<dyn Error>> {
    let mut args = std::env::args().skip(1);
    let mut out = None;
    let mut cost = false;
    for arg in args.by_ref() {
        if arg == "--cost" {
            cost = true;
        } else {
            out = Some(PathBuf::from(arg));
        }
    }
    let out = out.ok_or("usage: contact_ripple_shots <out dir> [--cost]")?;
    std::fs::create_dir_all(&out)?;
    let device = RenderDevice::headless()?;
    let post = PostSettings {
        exposure_ev: 14.0,
        ..PostSettings::default()
    };
    let width = 960u32;
    let height = 540u32;
    let shots = [
        ("dropped_rock", rock()),
        ("wading_capsule", wading()),
        ("driftwood_bobbing", driftwood()),
    ];
    for (name, field) in &shots {
        let pixels = draw(&device, &post, field, width, height)?;
        write_png(&out.join(format!("{name}.png")), width, height, &pixels)?;
        let slope = slope_rgba(field);
        write_png(
            &out.join(format!("{name}_slope.png")),
            CONTACT_MAP_SIZE,
            CONTACT_MAP_SIZE,
            &slope,
        )?;
        let nonzero = slope.chunks(4).any(|px| px[0] != 0);
        println!("{name} slope_nonzero {nonzero}");
        if !nonzero {
            return Err(format!("{name} raster is empty").into());
        }
    }
    let empty = ContactRippleField::default();
    let a = draw(&device, &post, &empty, width, height)?;
    let b = draw(&device, &post, &empty, width, height)?;
    let (ha, hb) = (fnv1a(&a), fnv1a(&b));
    println!("no_contact {ha:016x} again {hb:016x}");
    if ha != hb {
        return Err("no-contact frames differ".into());
    }
    write_png(&out.join("no_contact.png"), width, height, &a)?;
    if cost {
        let field = rock();
        let started = Instant::now();
        let _ = field.raster([0.0, 0.0], CONTACT_HALF_M, CONTACT_MAP_SIZE);
        let cpu_ms = started.elapsed().as_secs_f64() * 1_000.0;
        println!("cpu_raster_ms {cpu_ms:.3}");
        println!("adapter {}", device.adapter.get_info().name);
        match gpu_post_ms(&device, &post, &field, width, height) {
            Ok((off, on)) => println!("post_ms_off {off:.3} post_ms_on {on:.3}"),
            Err(err) => println!("post_ms unavailable: {err}"),
        }
    }
    Ok(())
}

/// Mean `post_ms` over three frames after a short warm-up, first with no sprites, then with `field`.
fn gpu_post_ms(
    device: &RenderDevice,
    post: &PostSettings,
    field: &ContactRippleField,
    width: u32,
    height: u32,
) -> Result<(f32, f32), Box<dyn Error>> {
    if !device.capabilities.timestamp_query {
        return Err("this GPU has no timestamp queries".into());
    }
    let mut renderer = FrameRenderer::new();
    renderer.set_gpu_timing(device, true);
    let water = WaterRenderer::new(device);
    water.set_bodies(&[&lake()]);
    water.set_ambient_lux(18_000.0);
    water.set_clock(WaterClock::default());
    renderer.set_translucent_layers(vec![water.layer()]);
    let mean = |renderer: &mut FrameRenderer, frames: u32| -> Result<f32, Box<dyn Error>> {
        let mut sum = 0.0f32;
        for i in 0..(frames + 3) {
            renderer.render_offscreen(device, &scene(width, height, post))?;
            if i >= 3 {
                sum += renderer.gpu_timings().post_ms;
            }
        }
        Ok(sum / frames as f32)
    };
    let off = mean(&mut renderer, 3)?;
    water.set_contact_ripples(field);
    let on = mean(&mut renderer, 3)?;
    Ok((off, on))
}
