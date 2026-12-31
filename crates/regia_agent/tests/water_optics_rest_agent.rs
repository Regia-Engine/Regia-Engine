// SPDX-License-Identifier: MPL-2.0
//! Agent-protocol checks for ADR-15783:
//! 1. Water surface reflection, glint and surface terms receive the same height fog / aerial
//!    perspective / linear fog as an opaque surface at matching depth and height.
//! 2. Submerged VFX particles depth-test against the water surface (and opaque lava) and are
//!    tinted by the water column across above-water, underwater and split waterline screenshots,
//!    while particles above the water surface stay unchanged.
//!
//! No golden image: every check compares screenshots or symmetric regions within the same run.

use std::sync::Arc;

use regia::prelude::*;
use regia_agent::{LocalReply, call_local};
use regia_core::math::{Mat3, Quat, Vec3};
use regia_render::{
    AntiAliasing, Camera, CpuMaterial, CpuMesh, DirectionalLight, Environment, LabVertex, MeshRenderer,
    PostSettings, RenderDevice, RenderPlugin, RenderProfilePreset, RenderSettings, RuntimeRenderer,
};
use regia_scene::{GlobalTransform, Transform};
use regia_terrain::{WaterBody, WaterLook, WaterPlugin, WaterTier};
use regia_vfx::format::{
    BlendMode, ColorKey, EmitterDef, FloatKey, InitModule, RangeDef, RenderMode, RenderModule, ShapeDef,
    SpawnMode, SpawnModule, SpriteId, SystemModule, UpdateModule, VelocityDef,
};
use regia_vfx::{VFX_FORMAT_VERSION, VfxPlugin, VfxRuntimePlugin, VfxScene, VfxSystemDef};
use serde_json::{Value, json};

const W: u32 = 128;
const H: u32 = 96;

static SERIAL_GPU: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn call(app: &mut App, method: &str, params: Value) -> Value {
    let reply = call_local(app.world_mut(), method, params, Some("water-optics-rest-test"));
    let pending = match reply {
        LocalReply::Done(value) => return value.expect("dispatcher response"),
        LocalReply::Pending(pending) => pending,
    };
    for _ in 0..=4 {
        if let Ok(response) = pending.try_recv() {
            assert!(response.error.is_none(), "{method}: {:?}", response.error);
            return response.result.expect("result");
        }
        app.update();
    }
    panic!("{method} did not answer within fixed app steps");
}

fn base64_decode(s: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let mut acc = 0u32;
    let mut bits = 0u32;
    for b in s.bytes() {
        let v = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' | b'\n' | b'\r' | b' ' => continue,
            _ => panic!("invalid base64 byte {b}"),
        };
        acc = (acc << 6) | u32::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((acc >> bits) & 0xff) as u8);
        }
    }
    out
}

fn screenshot_rgba(app: &mut App) -> Vec<u8> {
    let shot = call(
        app,
        "seeing.screenshot",
        json!({ "target": "offscreen", "width": W, "height": H }),
    );
    assert_eq!(shot["width"], W);
    assert_eq!(shot["height"], H);
    let png_bytes = base64_decode(shot["png_base64"].as_str().expect("png_base64"));
    let decoder = png::Decoder::new(std::io::Cursor::new(png_bytes));
    let mut reader = decoder.read_info().expect("png header");
    let mut buf = vec![0u8; reader.output_buffer_size().expect("png size")];
    let info = reader.next_frame(&mut buf).expect("png frame");
    assert_eq!((info.width, info.height), (W, H));
    match info.color_type {
        png::ColorType::Rgba => buf[..info.buffer_size()].to_vec(),
        png::ColorType::Rgb => buf[..info.buffer_size()]
            .as_chunks::<3>()
            .0
            .iter()
            .flat_map(|c| [c[0], c[1], c[2], 255])
            .collect(),
        other => panic!("unexpected PNG colour type {other:?}"),
    }
}

fn mean_rgb(pixels: &[u8], x0: u32, y0: u32, x1: u32, y1: u32) -> [f32; 3] {
    let mut sum = [0.0f64; 3];
    let mut n = 0u64;
    for y in y0..y1 {
        for x in x0..x1 {
            let i = ((y * W + x) * 4) as usize;
            for c in 0..3 {
                sum[c] += f64::from(pixels[i + c]);
            }
            n += 1;
        }
    }
    if n == 0 {
        return [0.0; 3];
    }
    let n = n as f64;
    [(sum[0] / n) as f32, (sum[1] / n) as f32, (sum[2] / n) as f32]
}

fn max_channel_diff(a: [f32; 3], b: [f32; 3]) -> f32 {
    (a[0] - b[0])
        .abs()
        .max((a[1] - b[1]).abs())
        .max((a[2] - b[2]).abs())
}

fn luma(c: [f32; 3]) -> f32 {
    0.2126 * c[0] + 0.7152 * c[1] + 0.0722 * c[2]
}

fn horizontal_quad(x0: f32, x1: f32, z0: f32, z1: f32, y: f32) -> Arc<CpuMesh> {
    Arc::new(CpuMesh {
        vertices: [
            ([x0, y, z0], [0.0, 0.0]),
            ([x1, y, z0], [1.0, 0.0]),
            ([x1, y, z1], [1.0, 1.0]),
            ([x0, y, z1], [0.0, 1.0]),
        ]
        .map(|(p, uv)| LabVertex::from_pos_normal_uv(p, [0.0, 1.0, 0.0], uv))
        .to_vec(),
        indices: vec![0, 2, 1, 0, 3, 2],
    })
}

fn camera_transform(eye: Vec3, target: Vec3) -> (Transform, GlobalTransform) {
    let forward = (target - eye).normalize();
    let right = forward.cross(Vec3::Y).normalize();
    let up = right.cross(forward);
    let rotation = Quat::from_mat3(&Mat3::from_cols(right, up, -forward));
    let transform = Transform {
        translation: eye,
        rotation,
        scale: Vec3::ONE,
    };
    (transform, GlobalTransform(transform.compute_affine()))
}

fn base_app(project: &std::path::Path, device: &RenderDevice) -> App {
    let mut app = App::new();
    app.add_plugins((
        MinimalPlugins,
        RenderPlugin { headless: true },
        WaterPlugin,
        VfxPlugin,
        VfxRuntimePlugin,
        regia_agent::AgentPlugin,
    ))
    .insert_resource(device.clone())
    .insert_resource(RuntimeRenderer::default())
    .insert_resource(regia_agent::AgentSettings {
        project_dir: Some(project.to_owned()),
    });
    let mut settings = RenderSettings::from_profile(RenderProfilePreset::DesktopHigh);
    settings.post = PostSettings {
        enabled: true,
        bloom: false,
        auto_exposure: false,
        exposure_ev: 14.0,
        fxaa: false,
        taa: false,
        ..PostSettings::default()
    };
    settings.profile.anti_aliasing = AntiAliasing::None;
    settings.profile.auto_exposure = false;
    settings.profile.bloom = false;
    settings.profile.ssao = regia_render::SsaoMode::Off;
    settings.profile.ssr = false;
    settings.profile.screen_space_gi = false;
    settings.profile.gi = regia_render::GiMode::Ambient;
    settings.profile.physical_atmosphere = false;
    settings.profile.volumetric_clouds = false;
    settings.profile.volumetric_fog = false;
    app.insert_resource(settings)
        .insert_resource(Environment::new(true, 18_000.0).with_double_sided(true));
    app
}

fn spawn_sun(app: &mut App, travel: Vec3, illuminance: f32) {
    let dir = travel.normalize();
    app.world_mut().spawn((
        Transform::default(),
        GlobalTransform::IDENTITY,
        DirectionalLight {
            direction: dir.to_array(),
            color: [1.0, 0.96, 0.9],
            illuminance,
            cast_shadows: false,
            static_shadow: false,
        },
    ));
}

fn settle_water_and_vfx(app: &mut App) {
    app.finish_plugins();
    for _ in 0..4 {
        app.update();
    }
    let state = call(app, "water.state", json!({}));
    assert_eq!(state["renderer"], true, "water renderer ready: {state}");
}

/// ADR-15783 acceptance item 2: surface reflection and sun glint receive the same height fog,
/// linear fog and analytic aerial perspective as an opaque surface at matching depth and height.
///
/// The scene puts a dark matte opaque slab on the left (`x in [-80, 0]`, `y = 0`) and a mirror-calm
/// deep water plane on the right (`x in [0, 80]`, `y = 0`, deep bed at `y = -20`), viewed
/// symmetrically from `(0, 6, 70)` toward `(0, 0, -30)` with the sun straight ahead so bright sky
/// reflection and sun glint hit the water at the exact same distance and height as the left slab.
/// Without fog the two halves diverge sharply; under dense height fog, linear fog and analytic
/// aerial perspective the fogged water pixels converge to the fogged opaque pixels at matching depth.
#[test]
fn agent_water_surface_fog_and_aerial_match_opaque_at_equal_depth() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = RenderDevice::headless().expect("headless GPU");
    let project = regia_test_utils::TempDir::new("agent-water-fog");
    let mut app = base_app(project.path(), &device);

    // Sun centered in x ahead of the camera so `dot(view_dir, to_sun)` (and therefore the analytic
    // aerial perspective Henyey-Greenstein sun aureole) is symmetric across `opaque_box` and
    // `water_box`, while broad sky reflection and sun glint still illuminate `water_box`.
    spawn_sun(&mut app, Vec3::new(0.0, -0.22, 0.97), 110_000.0);

    let (cam_tf, cam_gtf) = camera_transform(Vec3::new(0.0, 6.0, 70.0), Vec3::new(0.0, 0.0, -30.0));
    app.world_mut().spawn((
        cam_tf,
        cam_gtf,
        Camera {
            fov_y: 0.7,
            near: 0.1,
            far: 2000.0,
            exposure_ev: Some(14.0),
            ..Camera::default()
        },
    ));

    // Left half: dark matte opaque slab at y = 0 (specular disabled so grazing Fresnel does not
    // wash out the baseline contrast against the reflective water half).
    let dark = Arc::new(CpuMaterial {
        base_color: [0.02, 0.02, 0.02, 1.0],
        roughness: 0.98,
        specular: regia_render::SpecularFactors {
            factor: 0.0,
            ..regia_render::SpecularFactors::DEFAULT
        },
        ..CpuMaterial::default()
    });
    app.world_mut().spawn((
        Transform::default(),
        GlobalTransform::IDENTITY,
        MeshRenderer::new(horizontal_quad(-120.0, 0.0, -200.0, 80.0, 0.0), Arc::clone(&dark)),
    ));
    // Deep bed under the right water half at y = -20 so water transmittance is negligible.
    app.world_mut().spawn((
        Transform::default(),
        GlobalTransform::IDENTITY,
        MeshRenderer::new(horizontal_quad(-120.0, 120.0, -200.0, 80.0, -20.0), dark),
    ));

    // Right half: calm deep water at y = 0 with bright sky reflection and broad sun glint.
    let mut look = WaterLook::lake();
    look.normal_strength = 0.0;
    look.roughness = 0.16;
    look.glint = 2.5;
    look.absorption = [4.0, 4.0, 4.0];
    look.scattering = 0.02;
    let mut water = WaterBody::plane([60.0, 0.0, -60.0], [60.0, 140.0], look);
    water.tier = Some(WaterTier::High);
    app.world_mut().spawn(water);

    settle_water_and_vfx(&mut app);
    call(
        &mut app,
        "water.set",
        json!({ "tier": "high", "running": false, "tick": 120 }),
    );
    app.update();

    // Symmetric sampling windows at the exact same screen row (matching view distance > 45 m and
    // world y = 0, squarely inside both quads and past the linear-fog end of 45 m).
    let y0 = H * 52 / 100;
    let y1 = H * 58 / 100;
    let opaque_box = (W * 18 / 100, y0, W * 38 / 100, y1);
    let water_box = (W * 62 / 100, y0, W * 82 / 100, y1);

    // 1. Fog OFF baseline: water reflection + sun glint must be much brighter than the dark slab.
    call(&mut app, "render.set_fog", json!({ "enabled": false }));
    app.update();
    let clear_px = screenshot_rgba(&mut app);
    let clear_opaque = mean_rgb(&clear_px, opaque_box.0, opaque_box.1, opaque_box.2, opaque_box.3);
    let clear_water = mean_rgb(&clear_px, water_box.0, water_box.1, water_box.2, water_box.3);
    let clear_diff = max_channel_diff(clear_water, clear_opaque);
    assert!(
        luma(clear_water) > luma(clear_opaque) + 20.0,
        "baseline without fog: water reflection/glint ({clear_water:?}) must stand out over dark opaque slab ({clear_opaque:?})"
    );

    // 2a. Moderate exponential height fog (`density = 0.055`, `sky_inscatter: false`): water
    // reflection & glint must shift strongly toward the warm fog color and narrow the gap.
    call(
        &mut app,
        "render.set_fog",
        json!({
            "enabled": true,
            "mode": "exponential",
            "density": 0.055,
            "height_falloff": 0.01,
            "base_height": 0.0,
            "color": [0.55, 0.42, 0.35],
            "sky_inscatter": false
        }),
    );
    app.update();
    let mod_px = screenshot_rgba(&mut app);
    let mod_opaque = mean_rgb(&mod_px, opaque_box.0, opaque_box.1, opaque_box.2, opaque_box.3);
    let mod_water = mean_rgb(&mod_px, water_box.0, water_box.1, water_box.2, water_box.3);
    let mod_diff = max_channel_diff(mod_water, mod_opaque);
    assert!(
        mod_water[0] > mod_water[2] + 10.0 && mod_diff < clear_diff * 0.5,
        "moderate height fog must warm-tint water reflection/glint and converge toward opaque: water {mod_water:?} vs opaque {mod_opaque:?} (diff {mod_diff} vs clear {clear_diff})"
    );

    // 2b. Dense exponential height fog (`density = 0.14`, optical depth >= 6.4 across the band,
    // T < 0.002): fogged water must match the fogged opaque pixel at matching depth.
    call(
        &mut app,
        "render.set_fog",
        json!({
            "enabled": true,
            "mode": "exponential",
            "density": 0.14,
            "height_falloff": 0.01,
            "base_height": 0.0,
            "color": [0.55, 0.42, 0.35],
            "sky_inscatter": false
        }),
    );
    app.update();
    let height_px = screenshot_rgba(&mut app);
    let height_opaque = mean_rgb(&height_px, opaque_box.0, opaque_box.1, opaque_box.2, opaque_box.3);
    let height_water = mean_rgb(&height_px, water_box.0, water_box.1, water_box.2, water_box.3);
    let height_diff = max_channel_diff(height_water, height_opaque);
    assert!(
        height_diff <= 6.0,
        "dense height fog: fogged water ({height_water:?}) must match fogged opaque ({height_opaque:?}) at equal depth (diff {height_diff})"
    );

    // 3. Linear distance fog past `end` (T = 0 across the whole band): exact convergence.
    call(
        &mut app,
        "render.set_fog",
        json!({
            "enabled": true,
            "mode": "linear",
            "start": 10.0,
            "end": 45.0,
            "color": [0.28, 0.46, 0.62],
            "sky_inscatter": false
        }),
    );
    app.update();
    let linear_px = screenshot_rgba(&mut app);
    let linear_opaque = mean_rgb(&linear_px, opaque_box.0, opaque_box.1, opaque_box.2, opaque_box.3);
    let linear_water = mean_rgb(&linear_px, water_box.0, water_box.1, water_box.2, water_box.3);
    let linear_diff = max_channel_diff(linear_water, linear_opaque);
    assert!(
        linear_diff <= 1.0,
        "linear fog past end: fogged water ({linear_water:?}) must match fogged opaque ({linear_opaque:?}) (diff {linear_diff})"
    );

    // 4. Analytic aerial perspective (`sky_inscatter: true`, dense optical depth): fogged water
    // matches fogged opaque at equal depth and view angle.
    call(
        &mut app,
        "render.set_fog",
        json!({
            "enabled": true,
            "mode": "exponential",
            "density": 0.14,
            "height_falloff": 0.005,
            "base_height": 0.0,
            "color": [0.70, 0.72, 0.75],
            "sky_inscatter": true
        }),
    );
    app.update();
    let aerial_px = screenshot_rgba(&mut app);
    let aerial_opaque = mean_rgb(&aerial_px, opaque_box.0, opaque_box.1, opaque_box.2, opaque_box.3);
    let aerial_water = mean_rgb(&aerial_px, water_box.0, water_box.1, water_box.2, water_box.3);
    let aerial_diff = max_channel_diff(aerial_water, aerial_opaque);
    assert!(
        aerial_diff <= 6.0,
        "aerial perspective: fogged water ({aerial_water:?}) must match fogged opaque ({aerial_opaque:?}) at equal depth (diff {aerial_diff})"
    );
}

/// A bright, stationary, unlit white soft-disc puff system for particle submersion checks.
fn white_puff_system() -> VfxSystemDef {
    VfxSystemDef {
        version: VFX_FORMAT_VERSION,
        name: "white_puff".into(),
        system: SystemModule {
            bounds: None,
            budget: 128,
            lod: None,
            parameters: Vec::new(),
            param_bindings: Vec::new(),
        },
        emitters: vec![EmitterDef {
            name: "puff".into(),
            delay: 0.0,
            duration: None,
            spawn: SpawnModule {
                mode: SpawnMode::Burst(6),
                lifetime: RangeDef { min: 10.0, max: 10.0 },
                count_scale: 1.0,
            },
            init: InitModule {
                shape: ShapeDef::Point,
                velocity: VelocityDef::default(),
                size: RangeDef { min: 2.2, max: 2.2 },
                rotation: RangeDef { min: 0.0, max: 0.0 },
                spin: RangeDef { min: 0.0, max: 0.0 },
                color: vec![ColorKey {
                    t: 0.0,
                    color: "#ffffff".into(),
                }],
            },
            update: UpdateModule {
                alpha_over_life: vec![FloatKey { t: 0.0, v: 0.95 }, FloatKey { t: 1.0, v: 0.95 }],
                ..Default::default()
            },
            render: RenderModule {
                mode: RenderMode::Billboard,
                sprite: SpriteId::SoftDisc,
                blend: BlendMode::Alpha,
                emissive: 1.2,
                lit: false,
                softness: 0.0,
                ..Default::default()
            },
        }],
    }
}

fn step_vfx_scene(app: &mut App, frames: usize) {
    for _ in 0..frames {
        app.update();
    }
}

fn move_camera(app: &mut App, entity: Entity, eye: Vec3, target: Vec3) {
    let (tf, gtf) = camera_transform(eye, target);
    let mut e = app.world_mut().entity_mut(entity);
    e.insert((tf, gtf));
}

/// ADR-15783 acceptance item 3: particles below the water surface are depth-tested against it
/// (through `regia_vfx`'s water-surface seam) and tinted by the water column, while particles
/// above the surface stay unchanged. Verified across above-water, underwater and split screenshots.
#[test]
fn agent_submerged_particles_above_below_and_split_views() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = RenderDevice::headless().expect("headless GPU");
    let project = regia_test_utils::TempDir::new("agent-water-particles");
    let mut app = base_app(project.path(), &device);

    spawn_sun(&mut app, Vec3::new(0.3, -0.8, -0.5), 90_000.0);

    let (cam_tf, cam_gtf) = camera_transform(Vec3::new(0.0, 5.0, 7.0), Vec3::new(0.0, 0.0, 0.0));
    let cam = app
        .world_mut()
        .spawn((
            cam_tf,
            cam_gtf,
            Camera {
                fov_y: 0.85,
                near: 0.1,
                far: 500.0,
                exposure_ev: Some(14.0),
                ..Camera::default()
            },
        ))
        .id();

    // Dark bed at y = -10 so particles stand out clearly.
    let bed_mat = Arc::new(CpuMaterial {
        base_color: [0.05, 0.06, 0.07, 1.0],
        roughness: 0.95,
        ..CpuMaterial::default()
    });
    app.world_mut().spawn((
        Transform::default(),
        GlobalTransform::IDENTITY,
        MeshRenderer::new(horizontal_quad(-40.0, 40.0, -40.0, 40.0, -10.0), bed_mat),
    ));

    // Strongly red-absorbing clear water at y = 0: red absorbs ~15x faster than blue/green.
    let mut look = WaterLook::lake();
    look.absorption = [1.5, 0.12, 0.08];
    look.scattering = 0.06;
    look.scatter_color = [0.08, 0.35, 0.48];
    look.normal_strength = 0.0;
    look.roughness = 0.04;
    let mut body = WaterBody::plane([0.0, 0.0, 0.0], [35.0, 35.0], look);
    body.tier = Some(WaterTier::High);
    app.world_mut().spawn(body);

    settle_water_and_vfx(&mut app);
    app.world_mut()
        .resource_mut::<VfxScene>()
        .library_mut()
        .upsert(white_puff_system())
        .expect("register white_puff");
    call(
        &mut app,
        "water.set",
        json!({ "tier": "high", "underwater": true, "running": false, "tick": 120 }),
    );
    app.update();

    let center = (W / 2 - 8, H / 2 - 8, W / 2 + 8, H / 2 + 8);

    // ---- VIEW 1A: ABOVE WATER — particle ABOVE the surface stays bright neutral white ----
    call(
        &mut app,
        "vfx.spawn",
        json!({ "system": "white_puff", "origin": [0.0, 2.0, 0.0], "seed": 1 }),
    );
    move_camera(&mut app, cam, Vec3::new(0.0, 4.5, 6.0), Vec3::new(0.0, 2.0, 0.0));
    step_vfx_scene(&mut app, 3);
    let above_with_water = screenshot_rgba(&mut app);
    let above_rgb = mean_rgb(&above_with_water, center.0, center.1, center.2, center.3);

    // Disable water and capture the same above-water particle: it must stay unchanged.
    call(&mut app, "water.set", json!({ "enabled": false }));
    app.update();
    let above_no_water = screenshot_rgba(&mut app);
    let above_dry_rgb = mean_rgb(&above_no_water, center.0, center.1, center.2, center.3);
    call(&mut app, "water.set", json!({ "enabled": true }));
    app.update();

    assert!(
        luma(above_rgb) > 140.0,
        "above-water particle must be bright white: {above_rgb:?}"
    );
    assert!(
        (above_rgb[0] - above_rgb[2]).abs() < 15.0,
        "above-water particle must stay neutral white (un-tinted): {above_rgb:?}"
    );
    assert!(
        max_channel_diff(above_rgb, above_dry_rgb) <= 6.0,
        "above-water particle must stay unchanged with water below it: water {above_rgb:?} vs dry {above_dry_rgb:?}"
    );

    // ---- VIEW 1B: ABOVE WATER — particle BELOW the surface is depth-tested & column-tinted ----
    let project_sub = regia_test_utils::TempDir::new("agent-water-particles-sub");
    let mut app_sub = base_app(project_sub.path(), &device);
    spawn_sun(&mut app_sub, Vec3::new(0.3, -0.8, -0.5), 90_000.0);
    let (cam_tf, cam_gtf) = camera_transform(Vec3::new(0.0, 4.0, 5.0), Vec3::new(0.0, -2.0, 0.0));
    let cam_sub = app_sub
        .world_mut()
        .spawn((
            cam_tf,
            cam_gtf,
            Camera {
                fov_y: 0.85,
                near: 0.1,
                far: 500.0,
                exposure_ev: Some(14.0),
                ..Camera::default()
            },
        ))
        .id();
    let bed_mat2 = Arc::new(CpuMaterial {
        base_color: [0.05, 0.06, 0.07, 1.0],
        roughness: 0.95,
        ..CpuMaterial::default()
    });
    app_sub.world_mut().spawn((
        Transform::default(),
        GlobalTransform::IDENTITY,
        MeshRenderer::new(horizontal_quad(-40.0, 40.0, -40.0, 40.0, -10.0), bed_mat2),
    ));
    let mut body2 = WaterBody::plane([0.0, 0.0, 0.0], [35.0, 35.0], look);
    body2.tier = Some(WaterTier::High);
    app_sub.world_mut().spawn(body2);
    settle_water_and_vfx(&mut app_sub);
    app_sub
        .world_mut()
        .resource_mut::<VfxScene>()
        .library_mut()
        .upsert(white_puff_system())
        .expect("register white_puff");
    call(
        &mut app_sub,
        "water.set",
        json!({ "tier": "high", "underwater": true, "running": false, "tick": 120 }),
    );
    app_sub.update();

    call(
        &mut app_sub,
        "vfx.spawn",
        json!({ "system": "white_puff", "origin": [0.0, -2.0, 0.0], "seed": 2 }),
    );
    step_vfx_scene(&mut app_sub, 3);
    let sub_from_above = screenshot_rgba(&mut app_sub);
    let sub_above_rgb = mean_rgb(&sub_from_above, center.0, center.1, center.2, center.3);

    // Submerged 2 m under strongly red-absorbing water: red must drop strongly relative to blue.
    assert!(
        sub_above_rgb[2] > sub_above_rgb[0] + 25.0,
        "submerged particle seen from above must be tinted by the water column (B > R + 25): got {sub_above_rgb:?}"
    );
    assert!(
        sub_above_rgb[0] < above_rgb[0] - 40.0,
        "submerged particle red channel must be strongly attenuated by water absorption: submerged {sub_above_rgb:?} vs above {above_rgb:?}"
    );

    // ---- VIEW 2: BELOW WATER (camera underwater looking at submerged particle) ----
    move_camera(
        &mut app_sub,
        cam_sub,
        Vec3::new(0.0, -2.0, 5.0),
        Vec3::new(0.0, -2.0, 0.0),
    );
    app_sub.update();
    let underwater_px = screenshot_rgba(&mut app_sub);
    let under_rgb = mean_rgb(&underwater_px, center.0, center.1, center.2, center.3);
    let water_state = call(&mut app_sub, "water.state", json!({}));
    assert_eq!(
        water_state["last_frame"]["underwater"], true,
        "camera at y=-2 must be underwater: {water_state}"
    );
    assert!(
        under_rgb[2] > under_rgb[0] + 25.0,
        "underwater particle seen from underwater must be tinted by the water column (B > R + 25): got {under_rgb:?}"
    );

    // ---- VIEW 3: SPLIT WATERLINE (one screenshot with one puff ABOVE y=+1.8 and one BELOW y=-1.8) ----
    let project_split = regia_test_utils::TempDir::new("agent-water-particles-split");
    let mut app_split = base_app(project_split.path(), &device);
    spawn_sun(&mut app_split, Vec3::new(0.3, -0.8, -0.5), 90_000.0);
    let (cam_tf, cam_gtf) = camera_transform(Vec3::new(0.0, 2.6, 8.0), Vec3::new(0.0, -0.2, 0.0));
    app_split.world_mut().spawn((
        cam_tf,
        cam_gtf,
        Camera {
            fov_y: 0.85,
            near: 0.1,
            far: 500.0,
            exposure_ev: Some(14.0),
            ..Camera::default()
        },
    ));
    let bed_mat3 = Arc::new(CpuMaterial {
        base_color: [0.05, 0.06, 0.07, 1.0],
        roughness: 0.95,
        ..CpuMaterial::default()
    });
    app_split.world_mut().spawn((
        Transform::default(),
        GlobalTransform::IDENTITY,
        MeshRenderer::new(horizontal_quad(-40.0, 40.0, -40.0, 40.0, -10.0), bed_mat3),
    ));
    let mut body3 = WaterBody::plane([0.0, 0.0, 0.0], [35.0, 35.0], look);
    body3.tier = Some(WaterTier::High);
    app_split.world_mut().spawn(body3);
    settle_water_and_vfx(&mut app_split);
    app_split
        .world_mut()
        .resource_mut::<VfxScene>()
        .library_mut()
        .upsert(white_puff_system())
        .expect("register white_puff");
    call(
        &mut app_split,
        "water.set",
        json!({ "tier": "high", "underwater": true, "running": false, "tick": 120 }),
    );
    app_split.update();

    // Upper puff above water (+1.8), lower puff below water (-1.8) in the same frame.
    call(
        &mut app_split,
        "vfx.spawn",
        json!({ "system": "white_puff", "origin": [0.0, 1.8, 0.0], "seed": 3 }),
    );
    call(
        &mut app_split,
        "vfx.spawn",
        json!({ "system": "white_puff", "origin": [0.0, -1.8, 0.0], "seed": 4 }),
    );
    step_vfx_scene(&mut app_split, 3);
    let split_px = screenshot_rgba(&mut app_split);
    // Upper center (above water) vs lower center (submerged below the waterline).
    let upper_rgb = mean_rgb(&split_px, W / 2 - 6, H * 18 / 100, W / 2 + 6, H * 32 / 100);
    let lower_rgb = mean_rgb(&split_px, W / 2 - 6, H * 66 / 100, W / 2 + 6, H * 80 / 100);

    assert!(
        luma(upper_rgb) > 130.0 && (upper_rgb[0] - upper_rgb[2]).abs() < 15.0,
        "split view: upper above-water puff must stay bright neutral white: {upper_rgb:?}"
    );
    assert!(
        lower_rgb[2] > lower_rgb[0] + 20.0 && lower_rgb[0] < upper_rgb[0] - 40.0,
        "split view: lower submerged puff must be depth-tested & column-tinted (B > R + 20, R << upper): lower {lower_rgb:?} vs upper {upper_rgb:?}"
    );
}
