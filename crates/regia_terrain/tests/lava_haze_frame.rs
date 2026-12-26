// SPDX-License-Identifier: MPL-2.0
//! Heat haze, the lava underside and the lava depth write (ADR-16606).
//!
//! No golden image. An idle frame (no lava, or strength 0) matches a frame that never runs the
//! pass. A hot pool changes pixels seen through the air above it and leaves the crust, and a
//! nearer unlit card, byte-identical. A camera between the ground and the surface sees the
//! underside. `REGIA_LAVA_HAZE_PLATES=1` writes the 1080p and 4K plates to
//! `REGIA_LAVA_HAZE_PLATE_DIR` and prints the pass time. The 0.25 ms budget is not asserted.

mod water_scene;

use std::sync::{Mutex, OnceLock};

use regia_core::glam::Mat4;
use regia_render::{
    DirectionalLightUniform, FrameRenderer, LabMaterial, LabVertex, PostSettings, RenderDevice,
    ZERO_OFFSET_FIELD_FNV, fnv1a64,
};
use regia_terrain::{LavaLook, WaterBody, WaterClock, WaterLook, WaterRenderer, WaterTier};
use water_scene::{Camera, Object, StreamScene, frame, project};

const W: u32 = 160;
const H: u32 = 90;
const LEVEL: f32 = 0.2;

static SERIAL_GPU: Mutex<()> = Mutex::new(());

const DAY: Camera = Camera {
    eye: [0.0, 2.5, 10.0],
    target: [0.0, 1.6, 0.0],
    fov_y: 0.8,
};

const BELOW: Camera = Camera {
    eye: [0.0, 0.05, 4.0],
    target: [0.0, LEVEL, 0.0],
    fov_y: 0.9,
};

fn device() -> &'static RenderDevice {
    static DEVICE: OnceLock<RenderDevice> = OnceLock::new();
    DEVICE.get_or_init(|| match RenderDevice::headless() {
        Ok(device) => device,
        Err(err) => panic!("no headless GPU (lavapipe?): {err}"),
    })
}

fn lock_gpu() -> std::sync::MutexGuard<'static, ()> {
    SERIAL_GPU.lock().unwrap_or_else(|err| err.into_inner())
}

fn unlit(color: [f32; 4]) -> LabMaterial {
    LabMaterial {
        base_color: color,
        unlit: true,
        roughness: 1.0,
        ..LabMaterial::EMPTY
    }
}

fn quad(x0: f32, x1: f32, y0: f32, y1: f32, z: f32, color: [f32; 4], key: u64) -> Object {
    let n = [0.0, 0.0, 1.0];
    Object {
        vertices: vec![
            LabVertex::from_pos_normal_uv([x0, y0, z], n, [0.0, 0.0]),
            LabVertex::from_pos_normal_uv([x1, y0, z], n, [1.0, 0.0]),
            LabVertex::from_pos_normal_uv([x1, y1, z], n, [1.0, 1.0]),
            LabVertex::from_pos_normal_uv([x0, y1, z], n, [0.0, 1.0]),
        ],
        indices: vec![0, 1, 2, 0, 2, 3],
        material: unlit(color),
        mesh_key: key,
        material_key: key,
        model: Mat4::IDENTITY.to_cols_array_2d(),
    }
}

/// Ground quad in the XZ plane at y = 0, normal +Y.
fn ground_xz() -> Object {
    let y = 0.0;
    let n = [0.0, 1.0, 0.0];
    let (x0, x1, z0, z1) = (-20.0, 20.0, -20.0, 20.0);
    Object {
        vertices: vec![
            LabVertex::from_pos_normal_uv([x0, y, z0], n, [0.0, 0.0]),
            LabVertex::from_pos_normal_uv([x1, y, z0], n, [1.0, 0.0]),
            LabVertex::from_pos_normal_uv([x1, y, z1], n, [1.0, 1.0]),
            LabVertex::from_pos_normal_uv([x0, y, z1], n, [0.0, 1.0]),
        ],
        indices: vec![0, 2, 1, 0, 3, 2],
        material: unlit([0.35, 0.33, 0.3, 1.0]),
        mesh_key: 1,
        material_key: 1,
        model: Mat4::IDENTITY.to_cols_array_2d(),
    }
}

fn striped_wall() -> Vec<Object> {
    let mut objects = Vec::new();
    let mut x = -3.0f32;
    let mut i = 0u64;
    while x < 3.0 {
        let color = if i.is_multiple_of(2) {
            [0.95, 0.95, 0.95, 1.0]
        } else {
            [0.02, 0.02, 0.02, 1.0]
        };
        objects.push(quad(x, x + 0.15, 0.0, 5.0, -4.0, color, 10 + i));
        x += 0.15;
        i += 1;
    }
    objects
}

fn near_card() -> Object {
    quad(1.2, 2.0, 2.2, 2.8, 7.5, [1.0, 0.05, 0.05, 1.0], 2)
}

fn lava_body(half: f32) -> WaterBody {
    WaterBody::plane(
        [0.0, LEVEL, 0.0],
        [half, half],
        WaterLook::lava(LavaLook::default()),
    )
}

fn water_body() -> WaterBody {
    WaterBody::plane([0.0, LEVEL, 0.0], [2.5, 2.5], WaterLook::lake())
}

fn render(
    device: &RenderDevice,
    objects: Vec<Object>,
    body: &WaterBody,
    camera: Camera,
    size: (u32, u32),
    night: bool,
    strength: Option<f32>,
) -> Vec<u8> {
    let (width, height) = size;
    let scene = StreamScene {
        objects,
        stream: body.clone(),
        pebbles: Vec::new(),
    };
    let mut renderer = FrameRenderer::new();
    if night {
        renderer.set_studio_sky(device, Some(([0.0; 3], [0.0; 3])));
    } else {
        renderer.set_studio_sky(device, Some(water_scene::STUDIO_SKY));
    }
    let water = WaterRenderer::new(device);
    water.set_tier(WaterTier::High);
    water.set_clock(WaterClock {
        tick: 60,
        ..WaterClock::default()
    });
    water.set_bodies(&[body]);
    water.set_ambient_lux(if night { 0.0 } else { 18_000.0 });
    match strength {
        Some(strength) => {
            water.publish_lava_haze(strength);
            renderer.enable_lava_haze();
        }
        None => regia_render::publish(&[], 0.0, 0.0),
    }
    renderer.set_translucent_layers(vec![water.layer()]);
    let post = if night {
        PostSettings {
            enabled: true,
            bloom: false,
            auto_exposure: false,
            exposure_ev: 11.0,
            fxaa: false,
            taa: false,
            ..PostSettings::default()
        }
    } else {
        water_scene::post()
    };
    let mut desc = frame(&scene, camera, width, height, &post, [0.3, 0.8, 0.4]);
    desc.double_sided = true;
    if night {
        desc.exposure_ev = post.exposure_ev;
        desc.ambient_lux = 0.0;
        desc.ibl = false;
        desc.directional = DirectionalLightUniform::new([0.3, -0.7, -0.5], [1.0, 1.0, 1.0], 0.0);
    }
    renderer.render_offscreen(device, &desc).expect("frame").pixels
}

fn pixel(pixels: &[u8], width: u32, x: u32, y: u32) -> [u8; 4] {
    let i = ((y * width + x) * 4) as usize;
    [pixels[i], pixels[i + 1], pixels[i + 2], pixels[i + 3]]
}

fn at(pixels: &[u8], camera: Camera, width: u32, height: u32, world: [f32; 3]) -> [u8; 4] {
    let (x, y) = project(camera, width, height, world).unwrap_or_else(|| panic!("off screen: {world:?}"));
    pixel(pixels, width, x, y)
}

#[test]
fn idle_frame_matches_a_frame_without_the_pass() {
    let _gpu = lock_gpu();
    let device = device();
    assert_eq!(fnv1a64(&[0u8; 64]), ZERO_OFFSET_FIELD_FNV);
    let objects = || {
        let mut objects = vec![ground_xz(), near_card()];
        objects.extend(striped_wall());
        objects
    };
    let off = render(device, objects(), &water_body(), DAY, (W, H), false, None);
    let on = render(device, objects(), &water_body(), DAY, (W, H), false, Some(1.0));
    assert_eq!(off, on, "no lava in view must be byte-identical");
    let quiet = render(device, objects(), &lava_body(2.5), DAY, (W, H), false, Some(0.0));
    let absent = render(device, objects(), &lava_body(2.5), DAY, (W, H), false, None);
    assert_eq!(
        quiet, absent,
        "strength 0 must match a frame with the pass absent"
    );
}

#[test]
fn hot_pool_distorts_the_air_and_not_the_crust_or_a_nearer_card() {
    let _gpu = lock_gpu();
    let device = device();
    let objects = || {
        let mut objects = vec![ground_xz(), near_card()];
        objects.extend(striped_wall());
        objects
    };
    let body = lava_body(2.5);
    let off = render(device, objects(), &body, DAY, (W, H), false, Some(0.0));
    let on = render(device, objects(), &body, DAY, (W, H), false, Some(1.0));
    for x in [-1.0_f32, 0.0, 1.0] {
        for z in [-1.0_f32, 0.0, 1.0] {
            let world = [x, LEVEL, z];
            assert_eq!(
                at(&off, DAY, W, H, world),
                at(&on, DAY, W, H, world),
                "crust moved at {world:?}"
            );
        }
    }
    assert_eq!(
        at(&off, DAY, W, H, [1.6, 2.5, 7.5]),
        at(&on, DAY, W, H, [1.6, 2.5, 7.5]),
        "the nearer card was smeared"
    );
    let mut changed = 0u32;
    let mut x = -1.5f32;
    while x <= 1.5 {
        let world = [x, 3.2, -4.0];
        if project(DAY, W, H, world).is_some() && at(&off, DAY, W, H, world) != at(&on, DAY, W, H, world) {
            changed += 1;
        }
        x += 0.05;
    }
    assert!(changed > 0, "the striped wall behind the hot air did not move");
}

#[test]
fn camera_below_the_surface_sees_the_lava() {
    let _gpu = lock_gpu();
    let device = device();
    let lava = render(
        device,
        vec![ground_xz()],
        &lava_body(6.0),
        BELOW,
        (W, H),
        true,
        Some(0.0),
    );
    let water = render(
        device,
        vec![ground_xz()],
        &water_body(),
        BELOW,
        (W, H),
        true,
        Some(0.0),
    );
    let lava_px = at(&lava, BELOW, W, H, [0.0, LEVEL, 1.0]);
    let water_px = at(&water, BELOW, W, H, [0.0, LEVEL, 1.0]);
    let luma =
        |px: [u8; 4]| 0.2126 * f32::from(px[0]) + 0.7152 * f32::from(px[1]) + 0.0722 * f32::from(px[2]);
    assert!(
        luma(lava_px) > luma(water_px) + 8.0,
        "underside lava {lava_px:?} is not brighter than water {water_px:?}"
    );
    assert!(
        lava_px[0] > lava_px[2],
        "underside is not the melt colour {lava_px:?}"
    );
}

fn write_png(dir: &std::path::Path, name: &str, width: u32, height: u32, pixels: &[u8]) {
    let _ = std::fs::create_dir_all(dir);
    let path = dir.join(name);
    let Ok(file) = std::fs::File::create(&path) else {
        return;
    };
    let mut encoder = png::Encoder::new(std::io::BufWriter::new(file), width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    if let Ok(mut writer) = encoder.write_header() {
        let _ = writer.write_image_data(pixels);
    }
}

#[test]
fn plates_when_requested() {
    let Ok(flag) = regia_core::brand::env_var("REGIA_LAVA_HAZE_PLATES") else {
        return;
    };
    if flag != "1" {
        return;
    }
    let Ok(dir) = regia_core::brand::env_var("REGIA_LAVA_HAZE_PLATE_DIR") else {
        eprintln!("REGIA_LAVA_HAZE_PLATES=1 needs REGIA_LAVA_HAZE_PLATE_DIR");
        return;
    };
    let _gpu = lock_gpu();
    let device = device();
    let dir = std::path::PathBuf::from(dir);
    let objects = || {
        let mut objects = vec![ground_xz(), near_card()];
        objects.extend(striped_wall());
        objects
    };
    for (width, height, tag) in [(1920, 1080, "1080"), (3840, 2160, "4k")] {
        let off = render(
            device,
            objects(),
            &lava_body(2.5),
            DAY,
            (width, height),
            false,
            Some(0.0),
        );
        let on = render(
            device,
            objects(),
            &lava_body(2.5),
            DAY,
            (width, height),
            false,
            Some(1.0),
        );
        let ms = regia_render::read_last_pass_ms(&device.device, &device.queue);
        eprintln!("lava_heat_haze {width}x{height} pass_ms={ms:?}");
        write_png(&dir, &format!("haze-off-{tag}.png"), width, height, &off);
        write_png(&dir, &format!("haze-on-{tag}.png"), width, height, &on);
    }
    let below = render(
        device,
        vec![ground_xz()],
        &lava_body(6.0),
        BELOW,
        (1920, 1080),
        true,
        Some(0.0),
    );
    write_png(&dir, "below-surface-1080.png", 1920, 1080, &below);
}
