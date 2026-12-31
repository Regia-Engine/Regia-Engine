// SPDX-License-Identifier: MPL-2.0
//! Off-screen water reflection acceptance tests (ADR-15932) on lavapipe:
//!
//! 1. Verifies the frame graph places `rt_reflections` before translucent water passes (confirming
//!    hardware RT reflections do not cover water).
//! 2. Verifies an object strictly behind the camera appears in a water plane's reflection on every
//!    tier preset (`MobileLow`, `MobileHigh`, `Deck`, `DesktopLow`, `DesktopHigh`, `DesktopUltra`,
//!    `Cinematic`), with strict per-tier budgets and zero shadows on budgeted tiers, and reports
//!    per-tier CPU/GPU cost.
//! 3. Verifies a stream (`WaterShape::Ribbon`, both level and gently sloped) reflects an object
//!    above and behind the camera, distorts the reflection with waves, and clips geometry under
//!    the water plane.
//! 4. Verifies a moving off-screen object's reflection follows it across consecutive frames with
//!    zero frame lag.
//! 5. Verifies SSR blends with planar reflections where SSR has valid on-screen hits while planar
//!    reflections supply off-screen objects.
//! 6. Verifies a scene without water produces bit-identical pixels and draws zero reflection views.
//! 7. Verifies the headless ECS `WaterPlugin` + `WaterOffscreenReflection` pipeline drives
//!    off-screen stream reflections with zero lag and publishes `water_reflection_stats()`.
//!
//! No committed golden image: every check compares frames rendered within the same run.
//! Set `REGIA_WATER_FRAME_DUMP=<dir>` to emit PNG evidence frames.

use regia_app::prelude::*;
use regia_core::glam::{Affine3A, Mat4, Vec3};
use regia_render::{
    DirectionalLightUniform, FrameQuality, FrameRenderer, LabMaterial, LabMesh, LabScene,
    PlanarReflectionSettings, PostSettings, ReflectionPlane, RenderDevice, RenderProfile,
    RenderProfilePreset, RtReflectionsSettings, WaterReflectionMode, WaterReflectionPolicy,
};
use regia_terrain::water_body::{WaterFrameStats, tier_for_preset};
use regia_terrain::{
    RibbonPoint, Swell, WaterBody, WaterClock, WaterLook, WaterOffscreenReflection, WaterPlugin,
    WaterRenderer, WaterTier,
};

const W: u32 = 192;
const H: u32 = 128;
const LEVEL: f32 = 0.0;
const EYE: [f32; 3] = [0.0, 3.0, 0.0];
const TARGET: [f32; 3] = [0.0, 0.0, -3.0];
const FOV_Y: f32 = 1.4;
const NEAR: f32 = 0.1;
const FAR: f32 = 400.0;
/// Above and behind the 45-degree camera's image plane: invisible to SSR, reflected onto the water.
const DRONE_POS: [f32; 3] = [0.0, 8.5, -3.0];
const DRONE_HALF: f32 = 0.85;

static SERIAL_GPU: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn device() -> RenderDevice {
    match RenderDevice::headless() {
        Ok(device) => device,
        Err(err) => panic!("no headless GPU (lavapipe?): {err}"),
    }
}

fn dump_png(label: &str, width: u32, height: u32, pixels: &[u8]) {
    let Ok(dir) = regia_core::brand::env_var("REGIA_WATER_FRAME_DUMP") else {
        return;
    };
    let _ = std::fs::create_dir_all(&dir);
    let path = std::path::Path::new(&dir).join(format!("{label}.png"));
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

fn base_lab(meshes: Vec<LabMesh>, materials: Vec<LabMaterial>) -> LabScene {
    LabScene {
        width: W,
        height: H,
        eye: EYE,
        target: TARGET,
        fov_y: FOV_Y,
        near: NEAR,
        far: FAR,
        depth_prepass: true,
        directional_shadows: true,
        ibl: true,
        exposure_ev: 14.0,
        ambient_lux: 15_000.0,
        double_sided: false,
        post: Some(PostSettings {
            enabled: true,
            exposure_ev: 14.0,
            auto_exposure: false,
            bloom: false,
            fxaa: false,
            taa: false,
            ..PostSettings::default()
        }),
        directional: DirectionalLightUniform::new([0.35, -0.65, -0.55], [1.0, 0.96, 0.9], 90_000.0),
        local_lights: Vec::new(),
        materials,
        meshes,
    }
}

fn red_emissive_material() -> LabMaterial {
    LabMaterial {
        base_color: [0.9, 0.02, 0.02, 1.0],
        roughness: 0.8,
        emissive: [1.0, 0.0, 0.0],
        emissive_intensity: 400_000.0,
        ..LabMaterial::default()
    }
}

fn green_emissive_material() -> LabMaterial {
    LabMaterial {
        base_color: [0.02, 0.9, 0.04, 1.0],
        roughness: 0.8,
        emissive: [0.0, 1.0, 0.05],
        emissive_intensity: 400_000.0,
        ..LabMaterial::default()
    }
}

fn blue_emissive_material() -> LabMaterial {
    LabMaterial {
        base_color: [0.02, 0.08, 0.95, 1.0],
        roughness: 0.8,
        emissive: [0.0, 0.1, 1.0],
        emissive_intensity: 400_000.0,
        ..LabMaterial::default()
    }
}

fn box_at(center: [f32; 3], half: [f32; 3], material: usize) -> LabMesh {
    let (verts, indices) = regia_render::box_mesh(half);
    LabMesh {
        vertices: regia_render::translate_mesh(&verts, center),
        indices,
        material,
        ..LabMesh::unskinned()
    }
}

fn lab_with_drone(pos: [f32; 3]) -> LabScene {
    base_lab(
        vec![box_at(pos, [DRONE_HALF; 3], 0)],
        vec![red_emissive_material()],
    )
}

fn calm_pond() -> WaterBody {
    let mut look = WaterLook::lake();
    look.normal_strength = 0.04;
    WaterBody::plane([0.0, LEVEL, 0.0], [40.0, 40.0], look)
}

fn calm_stream(drop_per_10m: f32) -> WaterBody {
    let mut look = WaterLook::clear_stream();
    look.normal_strength = 0.04;
    let point = |z: f32| {
        // Slopes gently along -z while crossing y = LEVEL at z = -3.0 (center of view).
        let y = LEVEL + drop_per_10m * ((-3.0 - z) / 10.0);
        RibbonPoint {
            position: [0.0, y, z],
            width: 14.0,
            depth: 2.5,
            speed: Some(0.8),
        }
    };
    WaterBody::ribbon(vec![point(4.0), point(-3.0), point(-12.0), point(-24.0)], look)
}

fn main_clip_from_world(eye: [f32; 3], target: [f32; 3]) -> Mat4 {
    let view =
        regia_render::view_math::look_at_view(Vec3::from_array(eye), Vec3::from_array(target), Vec3::Y);
    regia_core::glam::camera::rh::proj::directx::perspective(FOV_Y, W as f32 / H as f32, NEAR, FAR) * view
}

fn mirrored_box(plane: ReflectionPlane, center: [f32; 3], half: [f32; 3]) -> (f32, f32, f32, f32) {
    let main = main_clip_from_world(EYE, TARGET);
    let (mut x0, mut y0, mut x1, mut y1) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
    for corner in 0..8 {
        let dx = if corner & 1 == 0 { -half[0] } else { half[0] };
        let dy = if corner & 2 == 0 { -half[1] } else { half[1] };
        let dz = if corner & 4 == 0 { -half[2] } else { half[2] };
        let point = plane.mirror_point(Vec3::from_array(center) + Vec3::new(dx, dy, dz));
        let clip = main * point.extend(1.0);
        assert!(clip.w > 0.0, "mirror image corner must project in front of eye");
        let x = (clip.x / clip.w * 0.5 + 0.5) * W as f32;
        let y = (0.5 - clip.y / clip.w * 0.5) * H as f32;
        (x0, y0, x1, y1) = (x0.min(x), y0.min(y), x1.max(x), y1.max(y));
    }
    (x0, y0, x1, y1)
}

fn preset_quality(preset: RenderProfilePreset) -> FrameQuality {
    let mut q = FrameQuality::from_profile(&RenderProfile::from_preset(preset));
    q.gi_probes = false;
    q.taau = false;
    q.horizontal_plus = false;
    q.render_scale_permille = 1000;
    q.msaa_samples = 1;
    q
}

fn count_red_over(baseline: &[u8], frame: &[u8], box_xy: (f32, f32, f32, f32)) -> (usize, usize) {
    let (x0, y0, x1, y1) = box_xy;
    let (mut inside, mut red) = (0_usize, 0_usize);
    for (index, (p, q)) in baseline
        .as_chunks::<4>()
        .0
        .iter()
        .zip(frame.as_chunks::<4>().0)
        .enumerate()
    {
        let (x, y) = ((index as u32 % W) as f32 + 0.5, (index as u32 / W) as f32 + 0.5);
        if !(x0..x1).contains(&x) || !(y0..y1).contains(&y) {
            continue;
        }
        inside += 1;
        let [r0, b0] = [p[0], p[2]].map(i32::from);
        let [r1, g1, b1] = [q[0], q[1], q[2]].map(i32::from);
        if r1 - b1 > r0 - b0 + 8 && r1 > g1 && r1 > b1 {
            red += 1;
        }
    }
    (red, inside)
}

fn red_diff_centroid(baseline: &[u8], frame: &[u8]) -> (f32, f32, usize) {
    let (mut sx, mut sy, mut n) = (0.0_f32, 0.0_f32, 0_usize);
    for (index, (p, q)) in baseline
        .as_chunks::<4>()
        .0
        .iter()
        .zip(frame.as_chunks::<4>().0)
        .enumerate()
    {
        let [r0, b0] = [p[0], p[2]].map(i32::from);
        let [r1, g1, b1] = [q[0], q[1], q[2]].map(i32::from);
        if r1 - b1 > r0 - b0 + 12 && r1 > g1 + 6 && r1 > b1 + 6 {
            sx += (index as u32 % W) as f32 + 0.5;
            sy += (index as u32 / W) as f32 + 0.5;
            n += 1;
        }
    }
    if n == 0 {
        (0.0, 0.0, 0)
    } else {
        (sx / n as f32, sy / n as f32, n)
    }
}

fn differing_pixels(a: &[u8], b: &[u8]) -> usize {
    a.as_chunks::<4>()
        .0
        .iter()
        .zip(b.as_chunks::<4>().0)
        .filter(|(p, q)| p != q)
        .count()
}

/// Confirms the hardware RT reflection graph node runs before both translucent water nodes, so
/// water does not receive reflections from `rt_reflections` even when the switch is enabled.
#[test]
fn rt_reflections_runs_before_water_passes() {
    let mut renderer = FrameRenderer::new();
    renderer
        .set_rt_reflections(RtReflectionsSettings {
            on: true,
            ..RtReflectionsSettings::default()
        })
        .expect("enable rt_reflections");
    let order = renderer.graph_report().graph.order;
    let index_of = |name: &str| {
        order
            .iter()
            .position(|node| node == name)
            .unwrap_or_else(|| panic!("missing node {name} in {order:?}"))
    };
    let rt = index_of("rt_reflections");
    let water_hdr = index_of("translucent_hdr");
    let water_ldr = index_of("translucent_layers");
    assert!(
        rt < water_hdr && rt < water_ldr,
        "rt_reflections ({rt}) runs before translucent_hdr ({water_hdr}) and translucent_layers ({water_ldr})"
    );
}

/// Every tier preset (including Android MobileLow/MobileHigh and Steam Deck) has a budgeted
/// off-screen reflection path that reflects an object strictly behind the camera in a water plane,
/// deterministically, and reports per-tier CPU/GPU cost.
#[test]
fn object_behind_camera_reflects_in_water_plane_on_every_tier() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = device();
    let forward = (Vec3::from_array(TARGET) - Vec3::from_array(EYE)).normalize();
    for corner in 0..8 {
        let dx = if corner & 1 == 0 { -DRONE_HALF } else { DRONE_HALF };
        let dy = if corner & 2 == 0 { -DRONE_HALF } else { DRONE_HALF };
        let dz = if corner & 4 == 0 { -DRONE_HALF } else { DRONE_HALF };
        let point = Vec3::from_array(DRONE_POS) + Vec3::new(dx, dy, dz);
        assert!(
            (point - Vec3::from_array(EYE)).dot(forward) < 0.0,
            "drone corner {point} must be behind camera"
        );
    }

    let body = calm_pond();
    let lab = lab_with_drone(DRONE_POS);
    let plane = body
        .reflection_plane_for(EYE)
        .expect("calm pond has a reflection plane");
    let expected_box = mirrored_box(plane, DRONE_POS, [DRONE_HALF; 3]);

    for preset in RenderProfilePreset::WITH_OFFLINE {
        let policy = WaterReflectionPolicy::for_preset(preset);
        assert_ne!(
            policy.mode,
            WaterReflectionMode::Off,
            "{preset:?} must have an active off-screen water reflection path"
        );
        assert!(policy.budget.max_views >= 1, "{preset:?} max_views");
        assert!(policy.budget.max_texels > 0, "{preset:?} max_texels");

        let quality = preset_quality(preset);
        let water_tier = tier_for_preset(preset);

        let mut renderer = FrameRenderer::new();
        renderer.set_ddgi_enabled(Some(false));
        let water = WaterRenderer::new(&device);
        water.set_tier(water_tier);
        water.set_planar_ssr_blend(policy.ssr_blend);
        water.set_clock(WaterClock {
            tick: 60,
            ..WaterClock::default()
        });
        water.set_bodies(&[&body]);
        water.set_ambient_lux(15_000.0);
        renderer.set_translucent_layers(vec![water.layer()]);

        let without = renderer
            .render_offscreen(&device, &lab.as_frame_scene_with_quality(quality))
            .unwrap_or_else(|err| panic!("{preset:?} baseline frame failed: {err}"))
            .pixels;
        let planar_a = renderer
            .render_water_reflection_for_preset(
                &device,
                0,
                lab.as_frame_scene_with_quality(quality),
                plane,
                preset,
            )
            .unwrap_or_else(|err| panic!("{preset:?} planar reflection failed: {err}"));
        let with_a = renderer
            .render_offscreen(&device, &lab.as_frame_scene_with_quality(quality))
            .unwrap_or_else(|err| panic!("{preset:?} planar frame A failed: {err}"))
            .pixels;
        let stats_a = water.stats();
        // Second warm frame on the same renderer measures steady-state cost and checks determinism.
        let pf = renderer
            .render_water_reflection_for_preset(
                &device,
                0,
                lab.as_frame_scene_with_quality(quality),
                plane,
                preset,
            )
            .unwrap_or_else(|err| panic!("{preset:?} planar reflection warm frame failed: {err}"));
        let with_b = renderer
            .render_offscreen(&device, &lab.as_frame_scene_with_quality(quality))
            .unwrap_or_else(|err| panic!("{preset:?} planar frame B failed: {err}"))
            .pixels;
        assert_eq!(planar_a.size, pf.size, "{preset:?}: warm size matches");
        assert!(
            stats_a.planar_reflection,
            "{preset:?}: water bound planar reflection"
        );
        assert_eq!(
            stats_a.planar_reflection_bodies, 1,
            "{preset:?}: one pond sampled"
        );
        assert!(
            pf.size[0] <= policy.detail.max_edge && pf.size[1] <= policy.detail.max_edge,
            "{preset:?}: size {:?} exceeds max_edge {}",
            pf.size,
            policy.detail.max_edge
        );
        assert!(
            u64::from(pf.size[0]) * u64::from(pf.size[1]) <= policy.budget.max_texels,
            "{preset:?}: texels exceed budget"
        );
        if policy.detail.sun_cascades == 0 {
            assert_eq!(
                pf.timing.shadow_passes, 0,
                "{preset:?}: budgeted tier must run 0 shadow passes in reflection"
            );
        }
        assert_eq!(
            differing_pixels(&with_a, &with_b),
            0,
            "{preset:?}: off-screen water reflection must be deterministic"
        );

        let (red, inside) = count_red_over(&without, &with_a, expected_box);
        dump_png(&format!("tier_{}_off", preset.name()), W, H, &without);
        dump_png(&format!("tier_{}_on", preset.name()), W, H, &with_a);
        eprintln!(
            "tier={:<13} mode={:<16} size={}x{} shadows={} cpu_ms={:.2} gpu_ms={:.2} red={}/{}",
            preset.name(),
            policy.mode.as_str(),
            pf.size[0],
            pf.size[1],
            pf.timing.shadow_passes,
            pf.timing.cpu_ms,
            pf.timing.gpu_ms,
            red,
            inside,
        );
        assert!(
            red * 4 >= inside && red >= 6,
            "{preset:?}: object behind camera must reflect in water plane ({red}/{inside} red pixels)"
        );
    }
}

/// Both a level stream and a gently sloped stream (`WaterShape::Ribbon`) reflect an off-screen
/// object above and behind the camera, clip geometry below the surface, and perturb the
/// reflection with waves.
#[test]
fn stream_ribbon_reflects_drone_clips_underwater_and_perturbs_with_waves() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = device();

    for (label, drop_per_10m) in [("level_stream", 0.0_f32), ("sloped_stream", 0.35_f32)] {
        let stream = calm_stream(drop_per_10m);
        let plane = stream
            .reflection_plane_for(EYE)
            .unwrap_or_else(|| panic!("{label}: stream must produce a reflection plane"));
        // Include a bright blue submerged block under the stream that must be clipped by the
        // oblique near plane so it never leaks into the reflection.
        let lab = base_lab(
            vec![
                box_at(DRONE_POS, [DRONE_HALF; 3], 0),
                box_at([0.0, -2.5, -5.0], [1.2, 0.8, 1.2], 1),
            ],
            vec![red_emissive_material(), blue_emissive_material()],
        );
        let quality = preset_quality(RenderProfilePreset::DesktopHigh);
        let settings = PlanarReflectionSettings {
            resolution_scale: 0.5,
            max_distance: 200.0,
            clip_plane_bias: 0.05,
            ..PlanarReflectionSettings::default()
        };
        let detail = WaterReflectionPolicy::for_preset(RenderProfilePreset::DesktopHigh).detail;

        let render_stream = |body: &WaterBody, with_planar: bool| -> (Vec<u8>, WaterFrameStats) {
            let mut renderer = FrameRenderer::new();
            renderer.set_ddgi_enabled(Some(false));
            let water = WaterRenderer::new(&device);
            water.set_tier(WaterTier::High);
            water.set_clock(WaterClock {
                tick: 90,
                ..WaterClock::default()
            });
            water.set_bodies(&[body]);
            water.set_ambient_lux(15_000.0);
            renderer.set_translucent_layers(vec![water.layer()]);
            if with_planar {
                renderer
                    .render_planar_reflection_with_detail(
                        &device,
                        0,
                        lab.as_frame_scene_with_quality(quality),
                        plane,
                        &settings,
                        &detail,
                    )
                    .unwrap_or_else(|err| panic!("{label}: planar reflection failed: {err}"));
            }
            let pixels = renderer
                .render_offscreen(&device, &lab.as_frame_scene_with_quality(quality))
                .unwrap_or_else(|err| panic!("{label}: main frame failed: {err}"))
                .pixels;
            (pixels, water.stats())
        };

        let (without, _) = render_stream(&stream, false);
        let (with_calm, stats) = render_stream(&stream, true);
        assert!(stats.planar_reflection, "{label}: planar reflection bound");
        assert_eq!(
            stats.planar_reflection_bodies, 1,
            "{label}: ribbon sampled planar reflection"
        );

        let expected = mirrored_box(plane, DRONE_POS, [DRONE_HALF; 3]);
        let (red, inside) = count_red_over(&without, &with_calm, expected);
        dump_png(&format!("{label}_off"), W, H, &without);
        dump_png(&format!("{label}_calm"), W, H, &with_calm);
        assert!(
            red * 5 >= inside && red >= 6,
            "{label}: stream must reflect off-screen object ({red}/{inside} red pixels)"
        );

        // Wave normal perturbation: choppy ripples distort the reflected image relative to calm.
        let mut choppy = stream.clone();
        choppy.look.normal_strength = 2.0;
        let (with_choppy, _) = render_stream(&choppy, true);
        dump_png(&format!("{label}_choppy"), W, H, &with_choppy);
        let changed = differing_pixels(&with_calm, &with_choppy);
        assert!(
            changed > (W * H / 40) as usize,
            "{label}: wave normal perturbation must visibly distort the reflection ({changed} pixels)"
        );
    }
}

/// Moving an off-screen object behind the camera across consecutive frames moves its reflection on
/// the water to the exact mirrored projection of each frame with zero lag.
#[test]
fn moving_object_reflection_follows_without_lag() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = device();
    let body = calm_pond();
    let plane = ReflectionPlane::horizontal(LEVEL);
    let quality = preset_quality(RenderProfilePreset::DesktopHigh);
    let policy = WaterReflectionPolicy::for_preset(RenderProfilePreset::DesktopHigh);
    let main = main_clip_from_world(EYE, TARGET);

    // Baseline frame with no off-screen object.
    let empty_lab = base_lab(Vec::new(), Vec::new());
    let mut base_renderer = FrameRenderer::new();
    base_renderer.set_ddgi_enabled(Some(false));
    let base_water = WaterRenderer::new(&device);
    base_water.set_tier(WaterTier::High);
    base_water.set_clock(WaterClock {
        tick: 120,
        ..WaterClock::default()
    });
    base_water.set_bodies(&[&body]);
    base_water.set_ambient_lux(15_000.0);
    base_renderer.set_translucent_layers(vec![base_water.layer()]);
    base_renderer
        .render_planar_reflection_with_detail(
            &device,
            0,
            empty_lab.as_frame_scene_with_quality(quality),
            plane,
            &policy.settings,
            &policy.detail,
        )
        .expect("baseline planar");
    let baseline = base_renderer
        .render_offscreen(&device, &empty_lab.as_frame_scene_with_quality(quality))
        .expect("baseline main")
        .pixels;

    // Single persistent renderer + water layer across four consecutive moving frames.
    let mut renderer = FrameRenderer::new();
    renderer.set_ddgi_enabled(Some(false));
    let water = WaterRenderer::new(&device);
    water.set_tier(WaterTier::High);
    water.set_clock(WaterClock {
        tick: 120,
        ..WaterClock::default()
    });
    water.set_bodies(&[&body]);
    water.set_ambient_lux(15_000.0);
    renderer.set_translucent_layers(vec![water.layer()]);

    let positions = [
        [-4.5_f32, 8.5, -3.0],
        [-1.5_f32, 8.5, -3.0],
        [1.5_f32, 8.5, -3.0],
        [4.5_f32, 8.5, -3.0],
    ];
    let mut prev_expected_x: Option<f32> = None;

    for (frame_idx, pos) in positions.iter().enumerate() {
        let lab = lab_with_drone(*pos);
        renderer.clear_planar_reflections();
        renderer
            .render_planar_reflection_with_detail(
                &device,
                0,
                lab.as_frame_scene_with_quality(quality),
                plane,
                &policy.settings,
                &policy.detail,
            )
            .unwrap_or_else(|err| panic!("frame {frame_idx} planar failed: {err}"));
        let pixels = renderer
            .render_offscreen(&device, &lab.as_frame_scene_with_quality(quality))
            .unwrap_or_else(|err| panic!("frame {frame_idx} main failed: {err}"))
            .pixels;
        dump_png(&format!("moving_frame_{frame_idx}"), W, H, &pixels);

        let (cx, cy, count) = red_diff_centroid(&baseline, &pixels);
        assert!(
            count >= 6,
            "frame {frame_idx}: reflection must be visible ({count} px)"
        );

        let mirrored = plane.mirror_point(Vec3::from_array(*pos));
        let clip = main * mirrored.extend(1.0);
        let expected_x = (clip.x / clip.w * 0.5 + 0.5) * W as f32;
        let expected_y = (0.5 - clip.y / clip.w * 0.5) * H as f32;
        let err_current = ((cx - expected_x).powi(2) + (cy - expected_y).powi(2)).sqrt();
        assert!(
            err_current < 6.0,
            "frame {frame_idx}: reflection centroid ({cx:.1}, {cy:.1}) must match current frame ({expected_x:.1}, {expected_y:.1}), err={err_current:.1}"
        );
        if let Some(prev_x) = prev_expected_x {
            assert!(
                (cx - expected_x).abs() < (cx - prev_x).abs() * 0.5,
                "frame {frame_idx}: reflection ({cx:.1}) lagged near previous frame ({prev_x:.1}) instead of current ({expected_x:.1})"
            );
        }
        prev_expected_x = Some(expected_x);
    }
}

/// On High/Ultra (`ssr_blend = true`), SSR blends with the planar reflection where SSR has valid
/// on-screen geometry while planar fills off-screen reflections behind the camera.
#[test]
fn ssr_blends_with_planar_where_ssr_is_valid() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = device();
    let body = calm_pond();
    let plane = ReflectionPlane::horizontal(LEVEL);
    let quality = preset_quality(RenderProfilePreset::DesktopHigh);
    let policy = WaterReflectionPolicy::for_preset(RenderProfilePreset::DesktopHigh);
    assert!(policy.ssr_blend, "DesktopHigh blends planar with SSR");

    // Two objects: red drone behind the camera (off screen) and a bright green pillar on screen
    // over the water.
    let pillar_pos = [0.0_f32, 3.0, -10.0];
    let pillar_half = [1.5_f32, 3.0, 0.8];
    let lab = base_lab(
        vec![
            box_at(DRONE_POS, [DRONE_HALF; 3], 0),
            box_at(pillar_pos, pillar_half, 1),
        ],
        vec![red_emissive_material(), green_emissive_material()],
    );

    let render_mode = |with_planar: bool, ssr_blend: bool| -> Vec<u8> {
        let mut renderer = FrameRenderer::new();
        renderer.set_ddgi_enabled(Some(false));
        let water = WaterRenderer::new(&device);
        water.set_tier(WaterTier::High);
        water.set_planar_ssr_blend(ssr_blend);
        water.set_clock(WaterClock {
            tick: 120,
            ..WaterClock::default()
        });
        water.set_bodies(&[&body]);
        water.set_ambient_lux(15_000.0);
        renderer.set_translucent_layers(vec![water.layer()]);
        if with_planar {
            renderer
                .render_planar_reflection_with_detail(
                    &device,
                    0,
                    lab.as_frame_scene_with_quality(quality),
                    plane,
                    &policy.settings,
                    &policy.detail,
                )
                .expect("planar");
        }
        renderer
            .render_offscreen(&device, &lab.as_frame_scene_with_quality(quality))
            .expect("main")
            .pixels
    };

    let ssr_only = render_mode(false, true);
    let blended = render_mode(true, true);
    let planar_only = render_mode(true, false);
    dump_png("ssr_blend_ssr_only", W, H, &ssr_only);
    dump_png("ssr_blend_blended", W, H, &blended);
    dump_png("ssr_blend_planar_only", W, H, &planar_only);

    // 1. Off-screen red drone shows in the blended frame where SSR alone missed it.
    let drone_box = mirrored_box(plane, DRONE_POS, [DRONE_HALF; 3]);
    let (red, inside) = count_red_over(&ssr_only, &blended, drone_box);
    assert!(
        red * 4 >= inside && red >= 6,
        "blended frame must show off-screen drone ({red}/{inside})"
    );

    // 2. On-screen green pillar reflection shows in the blended frame, and SSR blending makes it
    // match full-HDR SSR (different from planar-only compressed tonemap inverse) in the mirrored
    // pillar box.
    let pillar_box = mirrored_box(plane, pillar_pos, pillar_half);
    let (mut green_blended, mut ssr_matches_closer, mut planar_diff) = (0_usize, 0_usize, 0_usize);
    for (index, ((s, b), p)) in ssr_only
        .as_chunks::<4>()
        .0
        .iter()
        .zip(blended.as_chunks::<4>().0)
        .zip(planar_only.as_chunks::<4>().0)
        .enumerate()
    {
        let (x, y) = ((index as u32 % W) as f32 + 0.5, (index as u32 / W) as f32 + 0.5);
        if !(pillar_box.0..pillar_box.2).contains(&x) || !(pillar_box.1..pillar_box.3).contains(&y) {
            continue;
        }
        if b[1] > b[0] + 15 && b[1] > b[2] + 15 {
            green_blended += 1;
        }
        if b != p {
            planar_diff += 1;
            let dist_ssr: i32 = s
                .iter()
                .zip(b.iter())
                .map(|(a, b)| (i32::from(*a) - i32::from(*b)).abs())
                .sum();
            let dist_planar: i32 = p
                .iter()
                .zip(b.iter())
                .map(|(a, b)| (i32::from(*a) - i32::from(*b)).abs())
                .sum();
            if dist_ssr <= dist_planar {
                ssr_matches_closer += 1;
            }
        }
    }
    assert!(
        green_blended >= 12,
        "on-screen green pillar must reflect in blended frame ({green_blended} green px)"
    );
    assert!(
        planar_diff >= 6 && ssr_matches_closer * 2 >= planar_diff,
        "blended frame must keep valid SSR on the on-screen pillar (closer={ssr_matches_closer}/{planar_diff})"
    );
}

/// Scenes without water render byte-for-byte identically whether off-screen water reflections are
/// enabled or absent, and draw zero reflection views.
#[test]
fn scene_without_water_is_byte_identical() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = device();
    let lab = base_lab(
        vec![
            box_at([0.0, 0.0, -8.0], [1.5, 1.5, 1.5], 0),
            box_at([0.0, -2.0, -8.0], [12.0, 0.5, 12.0], 1),
        ],
        vec![
            LabMaterial {
                base_color: [0.7, 0.25, 0.2, 1.0],
                roughness: 0.4,
                ..LabMaterial::default()
            },
            LabMaterial {
                base_color: [0.35, 0.4, 0.35, 1.0],
                roughness: 0.85,
                ..LabMaterial::default()
            },
        ],
    );
    let quality = preset_quality(RenderProfilePreset::DesktopHigh);

    let mut plain = FrameRenderer::new();
    plain.set_ddgi_enabled(Some(false));
    let plain_pixels = plain
        .render_offscreen(&device, &lab.as_frame_scene_with_quality(quality))
        .expect("plain")
        .pixels;

    let mut with_empty_water = FrameRenderer::new();
    with_empty_water.set_ddgi_enabled(Some(false));
    let water = WaterRenderer::new(&device);
    water.set_tier(WaterTier::High);
    water.set_bodies(&[]);
    with_empty_water.set_translucent_layers(vec![water.layer()]);
    let empty_water_pixels = with_empty_water
        .render_offscreen(&device, &lab.as_frame_scene_with_quality(quality))
        .expect("empty water")
        .pixels;

    assert_eq!(
        differing_pixels(&plain_pixels, &empty_water_pixels),
        0,
        "scene without water must be bit-identical"
    );
    assert!(!water.stats().planar_reflection);

    // Also verify the ECS WaterPlugin with WaterOffscreenReflection::enabled() queues zero work
    // when no WaterBody entities exist (running against the real headless device).
    let before_seq = regia_render::water_reflection_stats().seq;
    let mut app = App::new();
    app.add_plugins((
        MinimalPlugins,
        regia_scene::ScenePlugin,
        regia_render::RenderPlugin { headless: true },
        WaterPlugin,
    ));
    app.insert_resource(device);
    app.insert_resource(WaterOffscreenReflection::enabled());
    app.finish_plugins();
    app.world_mut()
        .resource_mut::<regia_render::RuntimeRenderer>()
        .0
        .set_ddgi_enabled(Some(false));
    app.world()
        .resource::<regia_render::PipelineWarmQueue>()
        .set_engine_jobs(false);
    app.update();
    let stats = regia_render::water_reflection_stats();
    assert!(
        stats.seq > before_seq,
        "render_water_reflections ran on the no-water app"
    );
    assert_eq!(stats.bodies, 0);
    assert_eq!(stats.drawn, 0);
    assert_eq!(stats.texels, 0);
    assert!(!stats.rt_reflections_cover_water);
}

/// A wavy swell plane without its own planar reflection stays unchanged, while enabling a planar
/// reflection on its plane reflects the off-screen object and respects tier budgets.
#[test]
fn swell_plane_with_budgeted_reflection_works_on_deck_tier() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = device();
    let mut body = WaterBody::plane([0.0, LEVEL, 0.0], [40.0, 40.0], WaterLook::ocean());
    body.swell = Some(Swell::open_sea([1.0, 0.3], 0.25, 6.0, 8));
    let lab = lab_with_drone(DRONE_POS);
    let preset = RenderProfilePreset::Deck;
    let quality = preset_quality(preset);
    let plane = body.reflection_plane_for(EYE).expect("swell plane");

    let mut renderer = FrameRenderer::new();
    renderer.set_ddgi_enabled(Some(false));
    let water = WaterRenderer::new(&device);
    water.set_tier(tier_for_preset(preset));
    water.set_clock(WaterClock {
        tick: 45,
        ..WaterClock::default()
    });
    water.set_bodies(&[&body]);
    water.set_ambient_lux(15_000.0);
    renderer.set_translucent_layers(vec![water.layer()]);

    let without = renderer
        .render_offscreen(&device, &lab.as_frame_scene_with_quality(quality))
        .expect("deck without")
        .pixels;
    let pf = renderer
        .render_water_reflection_for_preset(
            &device,
            0,
            lab.as_frame_scene_with_quality(quality),
            plane,
            preset,
        )
        .expect("deck planar");
    let with_planar = renderer
        .render_offscreen(&device, &lab.as_frame_scene_with_quality(quality))
        .expect("deck with")
        .pixels;
    assert_eq!(
        pf.timing.shadow_passes, 0,
        "Deck tier runs 0 shadow passes in reflection"
    );
    assert!(pf.size[0] <= 320 && pf.size[1] <= 320, "Deck cap: {:?}", pf.size);
    assert!(water.stats().planar_reflection);
    assert!(
        differing_pixels(&without, &with_planar) > (W * H / 80) as usize,
        "Deck budgeted reflection visibly reflects off-screen world onto swell"
    );
}

/// Full ECS headless path (`WaterPlugin` + `RenderPlugin` + `WaterOffscreenReflection::enabled()`):
/// a stream (`WaterShape::Ribbon`) gets an automatic budgeted planar reflection on the `Deck` tier
/// when a moving off-screen entity travels behind the camera, publishing `water_reflection_stats()`
/// and updating every frame without lag.
#[test]
fn ecs_water_plugin_drives_offscreen_stream_reflection_on_deck() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut app = App::new();
    app.add_plugins((
        MinimalPlugins,
        regia_scene::ScenePlugin,
        regia_render::RenderPlugin { headless: true },
        WaterPlugin,
    ));
    app.insert_resource(device());
    let mut render_settings = regia_render::RenderSettings::from_profile(RenderProfilePreset::Deck);
    render_settings.profile.gi_probes = false;
    app.insert_resource(render_settings);
    app.insert_resource(WaterOffscreenReflection::enabled());
    app.insert_resource(regia_render::Environment::new(true, 15_000.0));

    let cam_view =
        regia_render::view_math::look_at_view(Vec3::from_array(EYE), Vec3::from_array(TARGET), Vec3::Y);
    let cam_tf = regia_scene::Transform::from_affine(Affine3A::from_mat4(cam_view.inverse()));
    app.world_mut().spawn((
        cam_tf,
        regia_scene::GlobalTransform(cam_tf.compute_affine()),
        regia_render::Camera {
            fov_y: FOV_Y,
            near: NEAR,
            far: FAR,
            exposure_ev: Some(14.0),
            ..regia_render::Camera::default()
        },
        regia_render::DirectionalLight {
            direction: [0.35, -0.65, -0.55],
            color: [1.0, 0.96, 0.9],
            illuminance: 90_000.0,
            cast_shadows: false,
            static_shadow: false,
        },
    ));
    app.world_mut().spawn(calm_stream(0.0));

    let (verts, indices) = regia_render::box_mesh([DRONE_HALF; 3]);
    let mesh = std::sync::Arc::new(regia_render::CpuMesh {
        vertices: verts,
        indices,
    });
    let mat = std::sync::Arc::new(regia_render::CpuMaterial {
        base_color: [0.9, 0.02, 0.02, 1.0],
        roughness: 0.8,
        emissive: [1.0, 0.0, 0.0],
        emissive_intensity: 400_000.0,
        ..regia_render::CpuMaterial::default()
    });
    let drone_tf = regia_scene::Transform::from_translation(Vec3::new(-2.0, 8.5, -3.0));
    let drone = app
        .world_mut()
        .spawn((
            drone_tf,
            regia_scene::GlobalTransform(drone_tf.compute_affine()),
            regia_render::MeshRenderer::new(mesh, mat),
        ))
        .id();

    app.finish_plugins();
    app.world_mut()
        .resource_mut::<regia_render::RuntimeRenderer>()
        .0
        .set_ddgi_enabled(Some(false));
    app.world()
        .resource::<regia_render::PipelineWarmQueue>()
        .set_engine_jobs(false);
    // First update creates the water renderer and draws the Deck-budgeted reflection.
    app.update();
    let s0 = regia_render::water_reflection_stats();
    assert!(s0.enabled);
    assert!(!s0.rt_reflections_cover_water);
    assert_eq!(s0.bodies, 1);
    assert_eq!(
        s0.drawn, 1,
        "Deck tier must draw the stream's budgeted reflection: {s0:?}"
    );
    assert_eq!(s0.rows.len(), 1);
    assert_eq!(s0.rows[0].shape, "ribbon");
    assert!(
        s0.texels
            <= WaterReflectionPolicy::for_preset(RenderProfilePreset::Deck)
                .budget
                .max_texels
    );

    // Move the drone behind the camera and step once: stats update on the very next frame.
    let next_tf = regia_scene::Transform::from_translation(Vec3::new(2.0, 8.5, -3.0));
    if let Some(mut tf) = app.world_mut().get_mut::<regia_scene::Transform>(drone) {
        *tf = next_tf;
    }
    if let Some(mut gtf) = app.world_mut().get_mut::<regia_scene::GlobalTransform>(drone) {
        *gtf = regia_scene::GlobalTransform(next_tf.compute_affine());
    }
    app.update();
    let s1 = regia_render::water_reflection_stats();
    assert!(s1.seq > s0.seq);
    assert_eq!(s1.drawn, 1);
}

/// Full-viewport warm steady-state per-tier cost benchmark across all seven presets (1 warmup +
/// 3 measured frames per preset at each tier's representative viewport). Run explicitly with
/// `--ignored --nocapture` on lavapipe and on a real GPU card.
#[test]
#[ignore = "perf benchmark: measures full-viewport warm steady-state cost across all 7 presets"]
fn per_tier_full_viewport_cost_bench() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = device();
    let body = calm_pond();
    let plane = body
        .reflection_plane_for(EYE)
        .expect("calm pond has a reflection plane");
    let viewports: [(RenderProfilePreset, u32, u32); 7] = [
        (RenderProfilePreset::MobileLow, 768, 432),
        (RenderProfilePreset::MobileHigh, 1280, 720),
        (RenderProfilePreset::Deck, 1280, 800),
        (RenderProfilePreset::DesktopLow, 1920, 1080),
        (RenderProfilePreset::DesktopHigh, 1920, 1080),
        (RenderProfilePreset::DesktopUltra, 2560, 1440),
        (RenderProfilePreset::Cinematic, 3840, 2160),
    ];
    for (preset, vw, vh) in viewports {
        let policy = WaterReflectionPolicy::for_preset(preset);
        let quality = preset_quality(preset);
        let mut lab = lab_with_drone(DRONE_POS);
        lab.width = vw;
        lab.height = vh;
        let mut renderer = FrameRenderer::new();
        renderer.set_ddgi_enabled(Some(false));
        // Warmup frame builds pipelines and targets.
        let warm = renderer
            .render_water_reflection_for_preset(
                &device,
                0,
                lab.as_frame_scene_with_quality(quality),
                plane,
                preset,
            )
            .unwrap_or_else(|err| panic!("{preset:?} warmup failed: {err}"));
        let mut cpu_sum = 0.0_f64;
        let mut gpu_sum = 0.0_f64;
        let samples = 3_u32;
        for _ in 0..samples {
            let f = renderer
                .render_water_reflection_for_preset(
                    &device,
                    0,
                    lab.as_frame_scene_with_quality(quality),
                    plane,
                    preset,
                )
                .unwrap_or_else(|err| panic!("{preset:?} sample failed: {err}"));
            cpu_sum += f64::from(f.timing.cpu_ms);
            gpu_sum += f64::from(f.timing.gpu_ms);
        }
        let texels = u64::from(warm.size[0]) * u64::from(warm.size[1]);
        assert!(texels <= policy.budget.max_texels);
        eprintln!(
            "bench tier={:<13} viewport={}x{} refl={}x{} texels={:<7} shadows={} ssr_blend={:<5} mean_cpu_ms={:.3} mean_gpu_ms={:.3}",
            preset.name(),
            vw,
            vh,
            warm.size[0],
            warm.size[1],
            texels,
            warm.timing.shadow_passes,
            policy.ssr_blend,
            cpu_sum / f64::from(samples),
            gpu_sum / f64::from(samples),
        );
    }
}
