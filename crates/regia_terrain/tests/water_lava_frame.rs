// SPDX-License-Identifier: MPL-2.0
//! Lava bodies in the runtime frame (ADR-14606), through the real `FrameRenderer` and its
//! translucent-layer seam: a lava plane over dark ground at night (no sun, no sky, no ambient).
//!
//! No golden image: the checks compare frames of the same run (lava against the same body drawn
//! as water, two ticks of the same body). `REGIA_WATER_FRAME_DUMP=<dir>` writes the frames as PNGs
//! (evidence; not compared).

mod water_scene;

use std::sync::OnceLock;

use regia_core::glam::Mat4;
use regia_render::{
    DirectionalLightUniform, FrameRenderer, LabMaterial, LabVertex, PostSettings, RenderDevice,
};
use regia_terrain::{
    LAVA_CYCLE_SECS, LavaLook, WaterBody, WaterClock, WaterLook, WaterRenderer, WaterShape, WaterTier,
};
use water_scene::{Camera, Object, StreamScene, frame, project};

const W: u32 = 256;
const H: u32 = 144;
/// The lava's surface height (m) over the ground at 0.
const LEVEL: f32 = 0.2;
/// Display luma at or under this is black (8-bit noise floor of the tonemapped frame).
const BLACK: f32 = 0.02;

const CAMERA: Camera = Camera {
    eye: [0.0, 9.0, 7.0],
    target: [0.0, 0.0, 0.0],
    fov_y: 0.9,
};

fn device() -> &'static RenderDevice {
    static DEVICE: OnceLock<RenderDevice> = OnceLock::new();
    DEVICE.get_or_init(|| match RenderDevice::headless() {
        Ok(device) => device,
        Err(err) => panic!("no headless GPU (lavapipe?): {err}"),
    })
}

/// Dark rock ground, 60 x 60 m at y = 0.
fn ground() -> Object {
    let (n, half) = (30u32, 30.0f32);
    let mut vertices = Vec::new();
    for j in 0..=n {
        for i in 0..=n {
            let x = -half + 2.0 * half * i as f32 / n as f32;
            let z = -half + 2.0 * half * j as f32 / n as f32;
            vertices.push(LabVertex::from_pos_normal_uv(
                [x, 0.0, z],
                [0.0, 1.0, 0.0],
                [x, z],
            ));
        }
    }
    let mut indices = Vec::new();
    for j in 0..n {
        for i in 0..n {
            let a = j * (n + 1) + i;
            indices.extend_from_slice(&[a, a + n + 1, a + 1, a + 1, a + n + 1, a + n + 2]);
        }
    }
    Object {
        vertices,
        indices,
        material: LabMaterial {
            base_color: [0.2, 0.19, 0.18, 1.0],
            roughness: 0.9,
            ..LabMaterial::EMPTY
        },
        mesh_key: 1,
        material_key: 1,
        model: Mat4::IDENTITY.to_cols_array_2d(),
    }
}

/// A plane body over the ground drifting at `flow` (m/s): lava with `lava`, else water.
fn body(flow: [f32; 2], lava: Option<LavaLook>) -> WaterBody {
    let look = match lava {
        Some(lava) => WaterLook::lava(lava),
        None => WaterLook::lake(),
    };
    let mut body = WaterBody::plane([0.0, LEVEL, 0.0], [12.0, 12.0], look);
    if let WaterShape::Plane { flow: f, .. } = &mut body.shape {
        *f = flow;
    }
    body
}

/// Night post settings: fixed exposure for a scene lit by the lava alone.
fn night_post() -> PostSettings {
    PostSettings {
        enabled: true,
        bloom: false,
        auto_exposure: false,
        exposure_ev: 11.0,
        fxaa: false,
        taa: false,
        ..PostSettings::default()
    }
}

/// Renders `body` at `tick` and `tier` with no light in the scene: no sun, a black sky (so no
/// image-based light) and no ambient.
fn render_night(device: &RenderDevice, body: &WaterBody, tier: WaterTier, tick: u64, label: &str) -> Vec<u8> {
    let scene = StreamScene {
        objects: vec![ground()],
        stream: body.clone(),
        pebbles: Vec::new(),
    };
    let mut renderer = FrameRenderer::new();
    renderer.set_studio_sky(device, Some(([0.0; 3], [0.0; 3])));
    let water = WaterRenderer::new(device);
    water.set_tier(tier);
    water.set_clock(WaterClock {
        tick,
        ..WaterClock::default()
    });
    water.set_bodies(&[body]);
    water.set_ambient_lux(0.0);
    renderer.set_translucent_layers(vec![water.layer()]);
    let post = night_post();
    let mut night = frame(&scene, CAMERA, W, H, &post, [0.3, -0.7, -0.5]);
    night.exposure_ev = post.exposure_ev;
    night.ambient_lux = 0.0;
    night.ibl = false;
    night.directional = DirectionalLightUniform::new([0.3, -0.7, -0.5], [1.0, 1.0, 1.0], 0.0);
    let pixels = renderer.render_offscreen(device, &night).expect("frame").pixels;
    dump(label, &pixels);
    pixels
}

fn dump(label: &str, pixels: &[u8]) {
    let Ok(dir) = regia_core::brand::env_var("REGIA_WATER_FRAME_DUMP") else {
        return;
    };
    let _ = std::fs::create_dir_all(&dir);
    let path = std::path::Path::new(&dir).join(format!("lava_{label}.png"));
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

fn luma_at(pixels: &[u8], x: u32, y: u32) -> f32 {
    let i = ((y.min(H - 1) * W + x.min(W - 1)) * 4) as usize;
    (0.2126 * f32::from(pixels[i]) + 0.7152 * f32::from(pixels[i + 1]) + 0.0722 * f32::from(pixels[i + 2]))
        / 255.0
}

/// Luma at the surface point `(x, z)` (on screen; the sample rows stay well inside the view).
fn surface_luma(pixels: &[u8], x: f32, z: f32) -> f32 {
    let (px, py) = project(CAMERA, W, H, [x, LEVEL, z]).expect("sample point on screen");
    luma_at(pixels, px, py)
}

/// Surface points across the body's middle (a 9 x 9 grid, 1 m apart).
fn grid_points() -> Vec<(f32, f32)> {
    (-4..=4)
        .flat_map(|j| (-4..=4).map(move |i| (i as f32, j as f32)))
        .collect()
}

/// The night frame: lava reads its emission (above the black level) with nothing lighting the
/// scene, where the same body drawn as water is black. On Low (blend, no scene copy) and High
/// (composite).
#[test]
fn lava_glows_at_night_with_no_light() {
    let device = device();
    for tier in [WaterTier::Low, WaterTier::High] {
        let lava = render_night(
            device,
            &body([0.2, 0.0], Some(LavaLook::default())),
            tier,
            60,
            &format!("night_{}", tier.name()),
        );
        let water = render_night(
            device,
            &body([0.2, 0.0], None),
            tier,
            60,
            &format!("night_water_{}", tier.name()),
        );
        let points = grid_points();
        let mean = |pixels: &[u8]| {
            points
                .iter()
                .map(|&(x, z)| surface_luma(pixels, x, z))
                .sum::<f32>()
                / points.len() as f32
        };
        let (lava_mean, water_mean) = (mean(&lava), mean(&water));
        assert!(
            water_mean <= BLACK,
            "{}: the scene has light in it (water reads {water_mean})",
            tier.name()
        );
        assert!(
            lava_mean > 5.0 * BLACK,
            "{}: lava reads {lava_mean} at night (black is {BLACK})",
            tier.name()
        );
        // Its colour is the melt's: red above green above blue.
        let (mut r, mut g, mut b) = (0.0f32, 0.0f32, 0.0f32);
        for &(x, z) in &points {
            let (px, py) = project(CAMERA, W, H, [x, LEVEL, z]).expect("on screen");
            let i = ((py * W + px) * 4) as usize;
            r += f32::from(lava[i]);
            g += f32::from(lava[i + 1]);
            b += f32::from(lava[i + 2]);
        }
        assert!(r > g && g > b, "{}: lava colour {r} {g} {b}", tier.name());
    }
}

/// Sum of squared luma differences between `before` at `x` and `after` at `x + shift`, along
/// three rows across the body.
fn row_error(before: &[u8], after: &[u8], shift: f32) -> f32 {
    let mut sum = 0.0;
    for z in [-1.5f32, 0.0, 1.5] {
        for k in 0..160 {
            let x = -4.0 + 0.05 * k as f32;
            let d = surface_luma(before, x, z) - surface_luma(after, x + shift, z);
            sum += d * d;
        }
    }
    sum
}

/// The crust drifts with the flow: one second later the night frame matches the earlier one
/// moved downstream by `flow × 1 s`, and matches it much worse unmoved or moved upstream. With
/// the flow reversed the match moves upstream.
#[test]
fn lava_crust_moves_with_the_flow() {
    let device = device();
    // Mid-cycle, where layer A carries most of the weight on both frames.
    let t0 = (0.44 * LAVA_CYCLE_SECS * 60.0).round() as u64;
    let (dt_ticks, speed) = (60u64, 0.5f32);
    let step = speed * dt_ticks as f32 / 60.0;
    for (tier, sign) in [
        (WaterTier::Low, 1.0f32),
        (WaterTier::High, 1.0),
        (WaterTier::Low, -1.0),
    ] {
        let lava = body([sign * speed, 0.0], Some(LavaLook::default()));
        let label = format!("{}_{}", tier.name(), if sign > 0.0 { "east" } else { "west" });
        let before = render_night(device, &lava, tier, t0, &format!("flow_{label}_0"));
        let after = render_night(device, &lava, tier, t0 + dt_ticks, &format!("flow_{label}_1"));
        let downstream = row_error(&before, &after, sign * step);
        let still = row_error(&before, &after, 0.0);
        let upstream = row_error(&before, &after, -sign * step);
        assert!(
            still > 0.0,
            "{label}: the crust did not change between the frames"
        );
        assert!(
            downstream < 0.5 * still && downstream < 0.5 * upstream,
            "{label}: downstream {downstream}, unmoved {still}, upstream {upstream}"
        );
    }
}

/// Mean display colour (0..1 per channel) of the surface points of a 0.1 m grid over the body's
/// middle 8 x 8 m.
fn mean_colour(pixels: &[u8]) -> [f32; 3] {
    let mut sum = [0.0f32; 3];
    let mut count = 0.0f32;
    for j in 0..=80 {
        for i in 0..=80 {
            let (x, z) = (-4.0 + 0.1 * i as f32, -4.0 + 0.1 * j as f32);
            let (px, py) = project(CAMERA, W, H, [x, LEVEL, z]).expect("on screen");
            let k = ((py * W + px) * 4) as usize;
            for (c, s) in sum.iter_mut().enumerate() {
                *s += f32::from(pixels[k + c]) / 255.0;
            }
            count += 1.0;
        }
    }
    sum.map(|s| s / count)
}

/// Far away the crust pattern is finer than a pixel and the surface draws its mean: that mean
/// keeps the near surface's brightness and colour. Plates of 1 m are resolved in this view; plates
/// of 5 cm are all far field. The far surface must not read darker or redder than the near one's
/// average (the display curve is concave, so the uniform far colour reads at or a little over the
/// average of the resolved pattern's pixels).
#[test]
fn distant_lava_keeps_the_near_brightness_and_colour() {
    let device = device();
    for tier in [WaterTier::Low, WaterTier::High] {
        let near_look = LavaLook {
            crust_scale: 1.0,
            ..LavaLook::default()
        };
        let far_look = LavaLook {
            crust_scale: 0.05,
            ..LavaLook::default()
        };
        let near = mean_colour(&render_night(
            device,
            &body([0.0, 0.0], Some(near_look)),
            tier,
            60,
            &format!("near_{}", tier.name()),
        ));
        let far = mean_colour(&render_night(
            device,
            &body([0.0, 0.0], Some(far_look)),
            tier,
            60,
            &format!("far_{}", tier.name()),
        ));
        eprintln!("{}: near {near:?} far {far:?}", tier.name());
        for c in 0..2 {
            assert!(
                far[c] > 0.9 * near[c] && far[c] < 1.4 * near[c],
                "{}: channel {c}: far {far:?}, near {near:?}",
                tier.name()
            );
        }
        // The far colour is no redder than the near one's.
        assert!(
            far[1] / far[0] > 0.9 * near[1] / near[0],
            "{}: far {far:?} is redder than near {near:?}",
            tier.name()
        );
    }
}
