// SPDX-License-Identifier: MPL-2.0
//! The Low tier's one-tap refraction and the per-body tier pin (ADR-14609), through the real
//! `FrameRenderer` on the stream scene of `water_body_frame.rs`.
//!
//! No golden image: every check compares frames of the same run. `REGIA_WATER_FRAME_DUMP=<dir>`
//! writes the frames as PNGs (evidence; not compared).

mod water_scene;

use regia_core::glam::Mat4;
use regia_render::{FrameRenderer, LabMaterial, LabVertex, RenderDevice};
use regia_terrain::water_body::WaterFrameStats;
use regia_terrain::{RibbonPoint, WaterBody, WaterClock, WaterRenderer, WaterTier};
use water_scene::{
    Camera, DEPTH, NEAR, Object, STUDIO_SKY, StreamScene, TOP, WIDTH, frame, ground, post, project,
    stream_scene, surface,
};

const W: u32 = 256;
const H: u32 = 144;
/// The sun's travel direction: about 40° up, from behind the camera's right.
const SUN: [f32; 3] = [0.35, -0.65, -0.55];

fn device() -> RenderDevice {
    match RenderDevice::headless() {
        Ok(device) => device,
        Err(err) => panic!("no headless GPU (lavapipe?): {err}"),
    }
}

/// Serialises device creation and teardown across this binary's test threads (ADR-1438).
static SERIAL_GPU: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn render(
    device: &RenderDevice,
    scene: &StreamScene,
    tier: WaterTier,
    bodies: &[&WaterBody],
    camera: Camera,
    label: &str,
) -> (Vec<u8>, WaterFrameStats) {
    let mut renderer = FrameRenderer::new();
    renderer.set_studio_sky(device, Some(STUDIO_SKY));
    let water = WaterRenderer::new(device);
    water.set_tier(tier);
    water.set_clock(WaterClock {
        tick: 60,
        ..WaterClock::default()
    });
    water.set_bodies(bodies);
    water.set_ambient_lux(18_000.0);
    renderer.set_translucent_layers(vec![water.layer()]);
    let post = post();
    let pixels = renderer
        .render_offscreen(device, &frame(scene, camera, W, H, &post, SUN))
        .expect("frame")
        .pixels;
    dump(label, &pixels);
    (pixels, water.stats())
}

fn dump(label: &str, pixels: &[u8]) {
    let Ok(dir) = regia_core::brand::env_var("REGIA_WATER_FRAME_DUMP") else {
        return;
    };
    let _ = std::fs::create_dir_all(&dir);
    let path = std::path::Path::new(&dir).join(format!("{label}.png"));
    let Ok(file) = std::fs::File::create(&path) else {
        return;
    };
    let mut encoder = png::Encoder::new(std::io::BufWriter::new(file), W, H);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    if let Ok(mut writer) = encoder.write_header() {
        let _ = writer.write_image_data(pixels);
    }
}

fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, b| {
        (h ^ u64::from(*b)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

fn luma_at(pixels: &[u8], x: u32, y: u32) -> f32 {
    let i = ((y.min(H - 1) * W + x.min(W - 1)) * 4) as usize;
    (0.2126 * f32::from(pixels[i]) + 0.7152 * f32::from(pixels[i + 1]) + 0.0722 * f32::from(pixels[i + 2]))
        / 255.0
}

/// Mean absolute luma difference (0..1) over the pixels of `points`.
fn mean_diff(a: &[u8], b: &[u8], camera: Camera, points: &[[f32; 3]]) -> f32 {
    let hits: Vec<f32> = points
        .iter()
        .filter_map(|p| project(camera, W, H, *p))
        .map(|(x, y)| (luma_at(a, x, y) - luma_at(b, x, y)).abs())
        .collect();
    assert!(!hits.is_empty(), "no point on screen");
    hits.iter().sum::<f32>() / hits.len() as f32
}

/// Mean signed luma difference `a - b` (-1..1) over the pixels of `points`.
fn mean_signed_diff(a: &[u8], b: &[u8], camera: Camera, points: &[[f32; 3]]) -> f32 {
    let hits: Vec<f32> = points
        .iter()
        .filter_map(|p| project(camera, W, H, *p))
        .map(|(x, y)| luma_at(a, x, y) - luma_at(b, x, y))
        .collect();
    assert!(!hits.is_empty(), "no point on screen");
    hits.iter().sum::<f32>() / hits.len() as f32
}

/// Points on the water surface across the stream between `x0` and `x1`, every `step` m.
fn water_points(x0: f32, x1: f32, step: f32) -> Vec<[f32; 3]> {
    let mut points = Vec::new();
    let mut x = x0;
    while x <= x1 {
        let mut z = -1.0f32;
        while z <= 1.0 + 1.0e-4 {
            points.push([x, surface(x), z]);
            z += step;
        }
        x += step;
    }
    points
}

/// Ground points on the bank beside the stream, clear of the water (which spans |z| < 1.8): the
/// strip the top camera sees at the edge of its frame.
fn dry_points() -> Vec<[f32; 3]> {
    let mut points = Vec::new();
    let mut x = 3.0f32;
    while x <= 6.0 {
        for z in [-2.2f32, -2.4, -2.6, -2.8] {
            points.push([x, ground(x, z), z]);
        }
        x += 0.1;
    }
    points
}

/// White stripes across the channel bed, 0.12 m wide every 0.3 m from x = 2.5 to 7.
fn add_stripes(scene: &mut StreamScene) {
    let mut vertices = Vec::new();
    let mut indices = Vec::new();
    let mut x = 2.5f32;
    while x < 7.0 {
        let base = vertices.len() as u32;
        for (dx, z) in [(0.0, -1.0f32), (0.12, -1.0), (0.0, 1.0), (0.12, 1.0)] {
            let px = x + dx;
            vertices.push(LabVertex::from_pos_normal_uv(
                [px, ground(px, z) + 0.01, z],
                [0.0, 1.0, 0.0],
                [px, z],
            ));
        }
        indices.extend_from_slice(&[base, base + 2, base + 1, base + 1, base + 2, base + 3]);
        x += 0.3;
    }
    scene.objects.push(Object {
        vertices,
        indices,
        material: LabMaterial {
            base_color: [0.9, 0.9, 0.88, 1.0],
            roughness: 0.7,
            ..LabMaterial::EMPTY
        },
        mesh_key: 90,
        material_key: 90,
        model: Mat4::IDENTITY.to_cols_array_2d(),
    });
}

/// Low tier, one-tap refraction on: a stripe under the surface is displaced by the surface normal,
/// so the readback differs from the same frame with no refraction; a mirror-flat surface (no
/// normal to offset by) reads back byte-identical with and without it, and the dry bank never
/// changes.
#[test]
fn low_tier_refraction_displaces_a_stripe_under_the_surface() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = device();
    let mut scene = stream_scene();
    add_stripes(&mut scene);
    let with = |strength: f32, calm: bool| {
        let mut body = scene.stream.clone();
        body.look.low_refraction = true;
        body.look.refraction = strength;
        // A choppy surface (3x the clear stream's ripple slope) gives the normal a visible bend;
        // a calm one has no normal to offset by.
        if calm {
            body.look.normal_strength = 0.0;
            body.obstacles.clear();
        } else {
            body.look.normal_strength = 3.0;
        }
        body
    };
    let (on, stats) = render(
        &device,
        &scene,
        WaterTier::Low,
        &[&with(1.0, false)],
        TOP,
        "low_refraction_on",
    );
    let (off, off_stats) = render(
        &device,
        &scene,
        WaterTier::Low,
        &[&with(0.0, false)],
        TOP,
        "low_refraction_off",
    );
    assert_eq!(stats.low_refraction_bodies, 1, "{stats:?}");
    assert!(stats.composite, "the one tap reads the scene copy: {stats:?}");
    assert_eq!(stats.obstacles, 0, "Low evaluates no obstacles: {stats:?}");
    assert_eq!(off_stats.low_refraction_bodies, 0, "{off_stats:?}");
    let stripes = water_points(3.4, 5.6, 0.05);
    let moved = mean_diff(&on, &off, TOP, &stripes);
    assert!(
        moved > 0.01,
        "the stripes under the Low surface are not displaced by the normal ({moved})"
    );
    // Refraction moves which part of the bed a pixel shows, so over many stripes it darkens about
    // as much as it brightens: a clamped darkening shows as a bright bias.
    let bias = mean_signed_diff(&on, &off, TOP, &stripes);
    eprintln!("low refraction: moved {moved}, signed {bias}");
    assert!(
        bias.abs() < 0.25 * moved,
        "the one tap brightens or darkens the stripes on the whole ({bias} vs moved {moved})"
    );
    let dry = mean_diff(&on, &off, TOP, &dry_points());
    assert!(dry < 0.002, "refraction changed the dry bank ({dry})");
    let (calm_on, _) = render(
        &device,
        &scene,
        WaterTier::Low,
        &[&with(1.0, true)],
        TOP,
        "low_refraction_calm_on",
    );
    let (calm_off, _) = render(
        &device,
        &scene,
        WaterTier::Low,
        &[&with(0.0, true)],
        TOP,
        "low_refraction_calm_off",
    );
    assert_eq!(
        fnv1a(&calm_on),
        fnv1a(&calm_off),
        "a flat surface moved the stripes: the offset is not the normal's"
    );
    // Without the opt-in the Low tier still blends without a scene copy.
    let mut plain = scene.stream.clone();
    plain.look.refraction = 1.0;
    let (_, plain_stats) = render(&device, &scene, WaterTier::Low, &[&plain], TOP, "low_plain");
    assert!(!plain_stats.composite, "{plain_stats:?}");
    assert_eq!(plain_stats.low_refraction_bodies, 0, "{plain_stats:?}");
}

/// The stream split in two at x = 5: the upstream part from x = -8 to 4, the downstream part from
/// x = 6 on (with the boulders).
fn split_stream(scene: &StreamScene) -> (WaterBody, WaterBody) {
    let point = |i: i32| {
        let x = -8.0 + 2.0 * i as f32;
        RibbonPoint {
            position: [x, surface(x), 0.0],
            width: WIDTH,
            depth: DEPTH,
            speed: None,
        }
    };
    let mut up = scene.stream.clone();
    let mut down = scene.stream.clone();
    if let regia_terrain::WaterShape::Ribbon { points } = &mut up.shape {
        *points = (0..=6).map(point).collect();
    }
    if let regia_terrain::WaterShape::Ribbon { points } = &mut down.shape {
        *points = (7..27).map(point).collect();
    }
    up.obstacles.clear();
    // A choppy surface (3x the clear stream's ripple slope), where High's reflection march and
    // refraction part clearly from Low's blend.
    up.look.normal_strength = 3.0;
    down.look.normal_strength = 3.0;
    (up, down)
}

/// A body pinned High in a Low plugin draws the High look while the other body draws Low: each
/// half of the stream in the mixed frame reads back like the same half in the all-High or the
/// all-Low frame, far closer than High and Low are to each other.
#[test]
fn body_pinned_high_draws_high_beside_a_low_body() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = device();
    let scene = stream_scene();
    let (up, down) = split_stream(&scene);
    let mut pinned = up.clone();
    pinned.tier = Some(WaterTier::High);
    let (high, high_stats) = render(
        &device,
        &scene,
        WaterTier::High,
        &[&up, &down],
        NEAR,
        "pin_all_high",
    );
    let (low, low_stats) = render(
        &device,
        &scene,
        WaterTier::Low,
        &[&up, &down],
        NEAR,
        "pin_all_low",
    );
    let (mixed, stats) = render(
        &device,
        &scene,
        WaterTier::Low,
        &[&pinned, &down],
        NEAR,
        "pin_up_high_in_low",
    );
    assert!(high_stats.composite && !low_stats.composite);
    assert!(stats.composite, "the pinned body composites: {stats:?}");
    assert_eq!(stats.tier, WaterTier::Low, "{stats:?}");
    assert_eq!(stats.drawn_tier, WaterTier::High, "{stats:?}");
    assert_eq!(stats.pinned_bodies, 1, "{stats:?}");
    let up_points = water_points(0.5, 3.0, 0.25);
    let down_points = water_points(7.0, 9.5, 0.25);
    let up_gap = mean_diff(&high, &low, NEAR, &up_points);
    let down_gap = mean_diff(&high, &low, NEAR, &down_points);
    assert!(
        up_gap > 0.01 && down_gap > 0.01,
        "High and Low look alike here ({up_gap}, {down_gap})"
    );
    let up_vs_high = mean_diff(&mixed, &high, NEAR, &up_points);
    let down_vs_low = mean_diff(&mixed, &low, NEAR, &down_points);
    assert!(
        up_vs_high < 0.25 * up_gap,
        "the body pinned High does not draw the High look ({up_vs_high} vs gap {up_gap})"
    );
    assert!(
        down_vs_low < 0.25 * down_gap,
        "the unpinned body does not draw the Low look ({down_vs_low} vs gap {down_gap})"
    );
}
