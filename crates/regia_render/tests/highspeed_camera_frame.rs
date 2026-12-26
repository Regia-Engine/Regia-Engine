// SPDX-License-Identifier: MPL-2.0
//! GPU metric tests for high-speed camera rendering capabilities (ADR-15937):
//! - Camera roll / full orientation (`CameraFullOrientation`)
//! - High-speed motion blur (150 m/s equivalent velocity past near foreground geometry):
//!   no tile seams across 16-px tile boundaries, foreground silhouette dilation over static
//!   background, and isotropic velocity clamping (`MotionBlur::max_blur_fraction`)
//! - Flash lens effects: standalone optical veiling glare (`LensGlare`), falloff breadth,
//!   combined flare + starburst + glare + dirt on a bright flash, finiteness at extreme
//!   radiance, and zero-work parity when disabled.

use std::sync::Arc;

use regia_app::prelude::*;
use regia_core::math::{Quat, Vec3};
use regia_render::{
    Camera, CameraFullOrientation, ClearMode, CpuMesh, DirectionalLightUniform, Environment, ExtractedFrame,
    FrameQuality, FrameRenderer, FrameScene, FrameTarget, LabMaterial, LabMesh, LabScene, LabVertex,
    LensEffects, LensGlare, MeshRenderer, MotionBlur, MotionBlurSettings, PhysicalCamera, PostSettings,
    RenderDevice, RenderProfile, RenderProfilePreset, RenderSettings, TonemapOperator, extract_frame,
    lens_effects::lens_effects_counters, render_extracted_into,
};
use regia_scene::{GlobalTransform, Transform};

static SERIAL_GPU: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn device() -> Option<RenderDevice> {
    RenderDevice::headless().ok()
}

fn quad_mesh(half_w: f32, half_h: f32) -> CpuMesh {
    CpuMesh {
        vertices: vec![
            LabVertex::from_pos_normal_uv([-half_w, -half_h, 0.0], [0.0, 0.0, 1.0], [0.0, 1.0]),
            LabVertex::from_pos_normal_uv([half_w, -half_h, 0.0], [0.0, 0.0, 1.0], [1.0, 1.0]),
            LabVertex::from_pos_normal_uv([half_w, half_h, 0.0], [0.0, 0.0, 1.0], [1.0, 0.0]),
            LabVertex::from_pos_normal_uv([-half_w, half_h, 0.0], [0.0, 0.0, 1.0], [0.0, 0.0]),
        ],
        indices: vec![0, 1, 2, 0, 2, 3],
    }
}

fn make_box(center: [f32; 3], half: [f32; 3], material: usize) -> LabMesh {
    let [cx, cy, cz] = center;
    let [hx, hy, hz] = half;
    let vertices = vec![
        LabVertex::from_pos_normal_uv([cx - hx, cy - hy, cz + hz], [0.0, 0.0, 1.0], [0.0, 1.0]),
        LabVertex::from_pos_normal_uv([cx + hx, cy - hy, cz + hz], [0.0, 0.0, 1.0], [1.0, 1.0]),
        LabVertex::from_pos_normal_uv([cx + hx, cy + hy, cz + hz], [0.0, 0.0, 1.0], [1.0, 0.0]),
        LabVertex::from_pos_normal_uv([cx - hx, cy + hy, cz + hz], [0.0, 0.0, 1.0], [0.0, 0.0]),
    ];
    LabMesh {
        vertices,
        indices: vec![0, 1, 2, 0, 2, 3],
        material,
        ..LabMesh::unskinned()
    }
}

fn make_lab_scene(
    size: (u32, u32),
    eye: [f32; 3],
    target: [f32; 3],
    fov_y: f32,
    clip: (f32, f32),
    meshes: Vec<LabMesh>,
    materials: Vec<LabMaterial>,
) -> LabScene {
    LabScene {
        width: size.0,
        height: size.1,
        eye,
        target,
        fov_y,
        near: clip.0,
        far: clip.1,
        depth_prepass: true,
        directional_shadows: false,
        ibl: false,
        exposure_ev: 0.0,
        ambient_lux: 0.5,
        double_sided: true,
        post: None,
        directional: DirectionalLightUniform::new([0.0, -1.0, 0.0], [1.0; 3], 0.0),
        local_lights: Vec::new(),
        materials,
        meshes,
    }
}

fn readback_offscreen(
    device: &RenderDevice,
    renderer: &mut FrameRenderer,
    extracted: &ExtractedFrame,
    width: u32,
    height: u32,
) -> Vec<u8> {
    let target = renderer.offscreen_target(device, width, height, false);
    let frame_target = FrameTarget::full(&target.view, wgpu::TextureFormat::Rgba8Unorm, width, height)
        .with_color(Some(&target.texture));
    render_extracted_into(renderer, device, extracted, frame_target).expect("render_extracted_into");
    renderer
        .read_offscreen(device, target)
        .expect("read_offscreen")
        .pixels
}

fn luma_u8(px: &[u8], w: u32, x: u32, y: u32) -> f32 {
    let i = ((y * w + x) * 4) as usize;
    0.2126 * f32::from(px[i]) + 0.7152 * f32::from(px[i + 1]) + 0.0722 * f32::from(px[i + 2])
}

#[test]
fn camera_full_orientation_renders_roll_and_leaves_default_camera_unchanged() {
    let _guard = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(device) = device() else { return };
    let (w, h) = (160u32, 160u32);

    let render_with = |roll_rad: f32, full_orientation: bool| -> Vec<u8> {
        let mut app = App::new();
        app.insert_resource(ExtractedFrame::default());
        let mut env = Environment::default();
        env.ambient_lux = 2.0;
        app.insert_resource(env);
        let mut settings = RenderSettings::from_profile(RenderProfilePreset::DesktopHigh);
        settings.profile.bloom = false;
        settings.post.bloom = false;
        app.insert_resource(settings);

        // Bright horizontal bar across the middle of the view: rolling the camera 90° turns it
        // vertical on screen.
        let bar_mesh = Arc::new(quad_mesh(4.0, 0.35));
        let bar_mat = Arc::new(LabMaterial {
            base_color: [0.0, 0.0, 0.0, 1.0],
            emissive: [4.0, 4.0, 4.0],
            ..LabMaterial::default()
        });
        let bar_tf = Transform::from_translation(Vec3::new(0.0, 0.0, -5.0));
        app.world_mut().spawn((
            bar_tf,
            GlobalTransform(bar_tf.compute_affine()),
            MeshRenderer::new(bar_mesh, bar_mat),
        ));

        let cam_tf = Transform {
            translation: Vec3::ZERO,
            rotation: Quat::from_rotation_z(roll_rad),
            scale: Vec3::ONE,
        };
        let mut cam = app.world_mut().spawn((
            cam_tf,
            GlobalTransform(cam_tf.compute_affine()),
            Camera {
                fov_y: std::f32::consts::FRAC_PI_3,
                clear: ClearMode::Color([0.0, 0.0, 0.0, 1.0]),
                exposure_ev: Some(0.0),
                ..Camera::default()
            },
        ));
        if full_orientation {
            cam.insert(CameraFullOrientation);
        }
        app.add_systems(Update, extract_frame);
        app.update();

        let extracted = app.world().resource::<ExtractedFrame>();
        let mut renderer = FrameRenderer::new();
        readback_offscreen(&device, &mut renderer, extracted, w, h)
    };

    let unrolled = render_with(0.0, true);
    let legacy_rolled = render_with(std::f32::consts::FRAC_PI_2, false);
    let rolled = render_with(std::f32::consts::FRAC_PI_2, true);

    // Without CameraFullOrientation, a 90° roll is ignored and matches the level frame.
    let legacy_diff: u64 = unrolled
        .iter()
        .zip(&legacy_rolled)
        .map(|(&a, &b)| u64::from(a.abs_diff(b)))
        .sum();
    assert_eq!(
        legacy_diff, 0,
        "camera without CameraFullOrientation must keep world +Y up"
    );

    // Unrolled bar is bright at (left/right mid-row) and dark at (top/bottom mid-column).
    let unrolled_horiz = luma_u8(&unrolled, w, 25, h / 2) + luma_u8(&unrolled, w, w - 25, h / 2);
    let unrolled_vert = luma_u8(&unrolled, w, w / 2, 25) + luma_u8(&unrolled, w, w / 2, h - 25);
    assert!(
        unrolled_horiz > 150.0 && unrolled_vert < 20.0,
        "unrolled bar should be horizontal: horiz={unrolled_horiz}, vert={unrolled_vert}"
    );

    // With CameraFullOrientation and 90° roll, the bar rotates to vertical!
    let rolled_horiz = luma_u8(&rolled, w, 25, h / 2) + luma_u8(&rolled, w, w - 25, h / 2);
    let rolled_vert = luma_u8(&rolled, w, w / 2, 25) + luma_u8(&rolled, w, w / 2, h - 25);
    assert!(
        rolled_vert > 150.0 && rolled_horiz < 20.0,
        "90° rolled bar should be vertical: horiz={rolled_horiz}, vert={rolled_vert}"
    );
}

#[test]
fn high_speed_motion_blur_150ms_has_no_tile_seams_and_clamps_correctly() {
    let _guard = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(device) = device() else { return };
    // Render a 3D fly-by at 150 m/s (2.5 m per 60 Hz frame) past a near foreground tree trunk
    // (at 6 m depth) against a distant static backdrop (at 60 m depth), plus a ground strip whose
    // perspective velocity ramps smoothly across multiple 16-px tile boundaries.
    let (w, h) = (320u32, 180u32);
    let dt = 1.0 / 60.0;
    let speed_m_s = 150.0;
    let step_m = speed_m_s * dt; // 2.5 m/frame

    let build_scene = |frame_idx: u32, max_blur_fraction: f32| -> (LabScene, PostSettings, FrameQuality) {
        let z_cam = -(frame_idx as f32) * step_m;
        let materials = vec![
            // 0: distant backdrop (mid-grey matte)
            LabMaterial {
                base_color: [0.0, 0.0, 0.0, 1.0],
                emissive: [0.35, 0.35, 0.35],
                ..LabMaterial::default()
            },
            // 1: bright foreground trunk passing close to the camera
            LabMaterial {
                base_color: [0.0, 0.0, 0.0, 1.0],
                emissive: [3.2, 2.8, 2.0],
                ..LabMaterial::default()
            },
            // 2: striped ground plane below camera for radial 150 m/s perspective motion
            LabMaterial {
                base_color: [0.0, 0.0, 0.0, 1.0],
                emissive: [0.9, 1.1, 0.7],
                ..LabMaterial::default()
            },
        ];
        // Camera flies along +X at 150 m/s past a near trunk at z = -6 m while looking along -Z,
        // so the trunk crosses the frame laterally at ~180 px/frame (above the clamp at 180p).
        let cam_x = (frame_idx as f32) * step_m;
        let trunk_x = 3.0 * step_m; // centered at frame 3
        let meshes = vec![
            // Far backdrop wall at z = -80 m
            make_box([cam_x, 0.0, -80.0], [120.0, 60.0, 0.2], 0),
            // Near tree trunk at z = -5.0 m, width 0.5 m
            make_box([trunk_x, 0.2, -5.0], [0.25, 4.0, 0.25], 1),
            // Mid-ground second strip for radial/perspective velocity ramp across tiles
            make_box([trunk_x - 3.5, -1.6, -12.0 + z_cam * 0.0], [4.0, 0.6, 0.2], 2),
        ];
        let scene = make_lab_scene(
            (w, h),
            [cam_x, 0.0, 0.0],
            [cam_x, 0.0, -10.0],
            0.9,
            (0.1, 200.0),
            meshes,
            materials,
        );
        let post = PostSettings {
            auto_exposure: false,
            exposure_ev: 0.0,
            bloom: false,
            bloom_mips: 0,
            taa: true,
            fxaa: false,
            tonemap: TonemapOperator::AgX,
            motion_blur: Some(
                MotionBlur::from_shutter_degrees(180.0, 4).with_max_blur_fraction(max_blur_fraction),
            ),
            ..PostSettings::golden_deterministic()
        };
        let quality = FrameQuality {
            taau: true,
            ..FrameQuality::LAB
        };
        (scene, post, quality)
    };

    let render_blur = |max_blur_fraction: f32| -> Vec<u8> {
        let mut renderer = FrameRenderer::new();
        let mut last = Vec::new();
        // Run 4 frames so TAA/velocity history is warm; at frame 3 the trunk is centered while
        // sweeping laterally at 150 m/s.
        for f in 0..4u32 {
            let (scene, post, quality) = build_scene(f, max_blur_fraction);
            let mut frame: FrameScene<'_> = scene.as_frame_scene_with_quality(quality);
            frame.post = Some(&post);
            last = renderer.render_offscreen(&device, &frame).expect("frame").pixels;
        }
        last
    };

    // Unblurred baseline (shutter 0) at frame 3.
    let unblurred = {
        let mut renderer = FrameRenderer::new();
        let mut last = Vec::new();
        for f in 0..4u32 {
            let (scene, mut post, quality) = build_scene(f, MotionBlur::MAX_BLUR_FRACTION);
            post.motion_blur = None;
            let mut frame = scene.as_frame_scene_with_quality(quality);
            frame.post = Some(&post);
            last = renderer.render_offscreen(&device, &frame).expect("frame").pixels;
        }
        last
    };

    let blurred_default = render_blur(MotionBlur::MAX_BLUR_FRACTION);
    let blurred_tight = render_blur(0.04);

    // Measure the foreground trunk's blurred horizontal extent along the center row (y = h / 2).
    let y = h / 2;
    let bg_luma = luma_u8(&unblurred, w, 10, y);
    let lit_cols = |px: &[u8]| -> (u32, u32) {
        let mut first = w;
        let mut last = 0;
        for x in 0..w {
            if luma_u8(px, w, x, y) > bg_luma + 8.0 {
                first = first.min(x);
                last = last.max(x);
            }
        }
        (first, last)
    };
    let (u0, u1) = lit_cols(&unblurred);
    let (d0, d1) = lit_cols(&blurred_default);
    let (t0, t1) = lit_cols(&blurred_tight);
    let unblurred_width = u1.saturating_sub(u0);
    let default_width = d1.saturating_sub(d0);
    let tight_width = t1.saturating_sub(t0);

    // 1. Foreground silhouette dilates smoothly outward over the static backdrop at 150 m/s.
    assert!(
        default_width >= unblurred_width + 10,
        "150 m/s foreground trunk should blur outward over backdrop: unblurred={unblurred_width} px, blurred={default_width} px"
    );

    // 2. Velocity clamp bounds the trail length and honors custom `max_blur_fraction`.
    let max_default_px = MotionBlur::MAX_BLUR_FRACTION * h as f32; // 22.5 px
    let max_tight_px = 0.04 * h as f32; // 7.2 px
    assert!(
        (default_width as f32) <= (unblurred_width as f32) + max_default_px + 8.0,
        "default clamp exceeded: blurred={default_width}, unblurred={unblurred_width}, cap={max_default_px}"
    );
    assert!(
        default_width > tight_width + 4,
        "tighter max_blur_fraction ({max_tight_px:.1} px) should shrink the trail vs default ({max_default_px:.1} px): tight={tight_width}, default={default_width}"
    );

    // 3. No tile seams at 16-px tile boundaries across the blurred foreground trail and mid-ground:
    //    compare mean absolute horizontal gradient at x = 16*k - 1 -> 16*k against adjacent
    //    interior pixel pairs within the blurred region.
    let mut seam_sum = 0.0f32;
    let mut seam_n = 0u32;
    let mut interior_sum = 0.0f32;
    let mut interior_n = 0u32;
    for row_y in (h / 2 - 20)..(h / 2 + 20) {
        for x in (d0.max(2))..(d1.min(w - 2)) {
            let diff =
                (luma_u8(&blurred_default, w, x, row_y) - luma_u8(&blurred_default, w, x - 1, row_y)).abs();
            if x.is_multiple_of(16) {
                seam_sum += diff;
                seam_n += 1;
            } else {
                interior_sum += diff;
                interior_n += 1;
            }
        }
    }
    if seam_n > 0 && interior_n > 0 {
        let seam_mean = seam_sum / seam_n as f32;
        let interior_mean = (interior_sum / interior_n as f32).max(1.0);
        assert!(
            seam_mean <= interior_mean * 1.8 + 4.0,
            "tile seam detected at 16-px boundaries: seam_mean={seam_mean:.2}, interior_mean={interior_mean:.2}"
        );
    }

    // Also confirm MotionBlurSettings extracts cleanly onto view_post.motion_blur.
    let mut app = App::new();
    app.insert_resource(ExtractedFrame::default());
    app.insert_resource(RenderSettings::from_profile(RenderProfilePreset::DesktopHigh));
    let cam_tf = Transform::IDENTITY;
    app.world_mut().spawn((
        cam_tf,
        GlobalTransform(cam_tf.compute_affine()),
        Camera::default(),
        PhysicalCamera::default(),
        MotionBlurSettings {
            max_blur_fraction: 0.2,
        },
    ));
    app.add_systems(Update, extract_frame);
    app.update();
    let extracted = app.world().resource::<ExtractedFrame>();
    let mb = extracted.views[0]
        .post
        .motion_blur
        .expect("DesktopHigh enables motion blur");
    assert!((mb.max_blur_fraction - 0.2).abs() < 1e-6);
}

#[test]
fn flash_lens_effects_produce_glare_flare_and_dirt_and_stay_finite() {
    let _guard = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(device) = device() else { return };
    let (w, h) = (320u32, 180u32);

    let render_flash = |radiance: f32, effects: LensEffects, glare: LensGlare| -> (Vec<u8>, u64) {
        let materials = vec![
            // 0: dark matte backdrop
            LabMaterial {
                base_color: [0.02, 0.02, 0.02, 1.0],
                emissive: [0.0, 0.0, 0.0],
                ..LabMaterial::default()
            },
            // 1: high-altitude intense point flash in upper-right quadrant
            LabMaterial {
                base_color: [0.0, 0.0, 0.0, 1.0],
                emissive: [radiance, radiance * 0.95, radiance * 0.85],
                ..LabMaterial::default()
            },
        ];
        let meshes = vec![
            make_box([0.0, 0.0, -20.0], [30.0, 20.0, 0.1], 0),
            make_box([2.8, 1.5, -10.0], [0.22, 0.22, 0.05], 1),
        ];
        let mut scene = make_lab_scene(
            (w, h),
            [0.0, 0.0, 0.0],
            [0.0, 0.0, -10.0],
            0.9,
            (0.1, 100.0),
            meshes,
            materials,
        );
        scene.ambient_lux = 0.0;
        let post = PostSettings {
            auto_exposure: false,
            exposure_ev: 0.0,
            bloom: false,
            bloom_mips: 0,
            taa: false,
            fxaa: false,
            tonemap: TonemapOperator::AgX,
            lens_effects: effects,
            lens_glare: glare,
            ..PostSettings::golden_deterministic()
        };
        let mut renderer = FrameRenderer::new();
        renderer.enable_lens_effects();
        let before = lens_effects_counters()
            .views_recorded
            .load(std::sync::atomic::Ordering::Relaxed);
        let mut frame = scene.as_frame_scene_with_quality(FrameQuality::LAB);
        frame.post = Some(&post);
        let pixels = renderer
            .render_offscreen(&device, &frame)
            .expect("flash frame")
            .pixels;
        let after = lens_effects_counters()
            .views_recorded
            .load(std::sync::atomic::Ordering::Relaxed);
        (pixels, after - before)
    };

    // 1. Both off -> pass is completely idle.
    let (base, recorded_off) = render_flash(1500.0, LensEffects::OFF, LensGlare::OFF);
    assert_eq!(recorded_off, 0, "OFF lens effects and glare must record 0 views");

    // 2. Standalone optical veiling glare (LensEffects::OFF + LensGlare::FLASH) adds wide halo
    //    around the flash without requiring dirt or flare.
    let (glare_only, recorded_glare) = render_flash(1500.0, LensEffects::OFF, LensGlare::FLASH);
    assert_eq!(recorded_glare, 1);

    // Measure luminance in a ring 25..75 px away from the upper-right flash (far outside the
    // small 8-px flash quad itself).
    let (fx, fy) = (210i32, 62i32);
    let ring_mean = |px: &[u8]| -> f32 {
        let mut sum = 0.0f32;
        let mut n = 0u32;
        for y in 0..h as i32 {
            for x in 0..w as i32 {
                let d = ((x - fx) as f32).hypot((y - fy) as f32);
                if (28.0..=72.0).contains(&d) {
                    sum += luma_u8(px, w, x as u32, y as u32);
                    n += 1;
                }
            }
        }
        sum / n.max(1) as f32
    };
    let base_ring = ring_mean(&base);
    let glare_ring = ring_mean(&glare_only);
    assert!(
        glare_ring > base_ring + 4.0,
        "standalone LensGlare should cast a wide veiling halo: base={base_ring:.2}, glare={glare_ring:.2}"
    );

    // Higher falloff pushes more energy into the wide outer ring (55..95 px).
    let (glare_tight, _) = render_flash(
        1500.0,
        LensEffects::OFF,
        LensGlare {
            intensity: 0.8,
            falloff: 0.05,
        },
    );
    let (glare_wide, _) = render_flash(
        1500.0,
        LensEffects::OFF,
        LensGlare {
            intensity: 0.8,
            falloff: 0.95,
        },
    );
    let outer_mean = |px: &[u8]| -> f32 {
        let mut sum = 0.0f32;
        let mut n = 0u32;
        for y in 0..h as i32 {
            for x in 0..w as i32 {
                let d = ((x - fx) as f32).hypot((y - fy) as f32);
                if (60.0..=110.0).contains(&d) {
                    sum += luma_u8(px, w, x as u32, y as u32);
                    n += 1;
                }
            }
        }
        sum / n.max(1) as f32
    };
    assert!(
        outer_mean(&glare_wide) > outer_mean(&glare_tight) + 0.5,
        "higher falloff should widen outer glare tail: wide={:.2}, tight={:.2}",
        outer_mean(&glare_wide),
        outer_mean(&glare_tight)
    );

    // 3. Full flash preset (flare + starburst + dirt + veiling glare) illuminates opposite-quadrant
    //    ghosts AND front-element dirt, and stays finite at 100_000 radiance.
    let (full_flash, _) = render_flash(100_000.0, LensEffects::FLASH, LensGlare::FLASH);
    let opp_luma = |px: &[u8]| -> f32 {
        let mut sum = 0.0f32;
        let mut n = 0u32;
        for y in (h / 2)..h {
            for x in 0..(w / 2) {
                sum += luma_u8(px, w, x, y);
                n += 1;
            }
        }
        sum / n.max(1) as f32
    };
    let base_opp = opp_luma(&base);
    let flash_opp = opp_luma(&full_flash);
    assert!(
        flash_opp > base_opp + 2.0,
        "full flash preset should illuminate opposite quadrant (ghosts + dirt): base={base_opp:.2}, flash={flash_opp:.2}"
    );
    // Extreme radiance must not wrap or poison pixels to black at the flash center.
    let mut center_peak = 0.0f32;
    for y in 50..74 {
        for x in 196..224 {
            center_peak = center_peak.max(luma_u8(&full_flash, w, x, y));
        }
    }
    assert!(
        center_peak > 200.0,
        "100k flash must stay bright and finite after MAX_LENS_LIGHT cap: peak={center_peak:.1}"
    );

    // 4. Profile gating turns off both LensEffects and LensGlare on MobileLow.
    let mut gated = PostSettings {
        lens_effects: LensEffects::FLASH,
        lens_glare: LensGlare::FLASH,
        ..PostSettings::default()
    };
    regia_render::gate_lens_effects(
        &mut gated,
        &RenderProfile::from_preset(RenderProfilePreset::MobileLow),
    );
    assert!(!gated.lens_effects.is_active());
    assert!(!gated.lens_glare.is_active());
}

/// Measures per-frame rendering cost of each high-speed camera effect (baseline, 150 m/s motion
/// blur, flash flare+glare+dirt, telephoto DoF, and all combined) on the active Vulkan adapter
/// (lavapipe or hardware GPU). Prints timings without asserting wall-clock budgets.
#[test]
fn report_highspeed_camera_render_costs() {
    let _guard = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(device) = device() else { return };
    let info = device.adapter.get_info();
    let is_sw = matches!(info.device_type, wgpu::DeviceType::Cpu);
    let (w, h) = if is_sw {
        (640u32, 360u32)
    } else {
        (1920u32, 1080u32)
    };
    let warmup = 3u32;
    let iters = if is_sw { 5u32 } else { 20u32 };

    let materials = vec![
        LabMaterial {
            base_color: [0.15, 0.22, 0.14, 1.0],
            emissive: [0.05, 0.07, 0.05],
            ..LabMaterial::default()
        },
        LabMaterial {
            base_color: [0.35, 0.25, 0.18, 1.0],
            emissive: [0.4, 0.3, 0.2],
            ..LabMaterial::default()
        },
        LabMaterial {
            base_color: [0.0, 0.0, 0.0, 1.0],
            emissive: [8000.0, 7500.0, 6800.0],
            ..LabMaterial::default()
        },
    ];

    let measure = |label: &str, post: PostSettings| -> f64 {
        let mut renderer = FrameRenderer::new();
        renderer.enable_lens_effects();
        let quality = FrameQuality {
            taau: true,
            ..FrameQuality::LAB
        };
        let mut total_ms = 0.0f64;
        for f in 0..(warmup + iters) {
            let x = f as f32 * 2.5; // 150 m/s at 60 Hz
            let mut scene = make_lab_scene(
                (w, h),
                [x, 0.0, 0.0],
                [x, 0.0, -10.0],
                0.75,
                (0.1, 200.0),
                vec![
                    make_box([x, 0.0, -80.0], [120.0, 60.0, 0.2], 0),
                    make_box([x + 1.0, 0.0, -6.0], [0.35, 4.0, 0.35], 1),
                    make_box([x + 3.0, 1.8, -12.0], [0.25, 0.25, 0.05], 2),
                ],
                materials.clone(),
            );
            scene.ambient_lux = 1.0;
            let mut frame = scene.as_frame_scene_with_quality(quality);
            frame.post = Some(&post);
            let t0 = std::time::Instant::now();
            let out = renderer.render_offscreen(&device, &frame).expect("cost frame");
            let dt_ms = t0.elapsed().as_secs_f64() * 1000.0;
            assert_eq!(out.pixels.len(), (w * h * 4) as usize);
            if f >= warmup {
                total_ms += dt_ms;
            }
        }
        let mean_ms = total_ms / f64::from(iters);
        eprintln!(
            "COST [{:?} {} {}x{}] {label}: {mean_ms:.3} ms/frame (mean of {iters})",
            info.device_type, info.name, w, h
        );
        mean_ms
    };

    let base_post = PostSettings {
        auto_exposure: false,
        exposure_ev: 0.0,
        bloom: false,
        bloom_mips: 0,
        taa: true,
        fxaa: false,
        tonemap: TonemapOperator::AgX,
        ..PostSettings::golden_deterministic()
    };
    let mb_post = PostSettings {
        motion_blur: Some(MotionBlur::from_shutter_degrees(180.0, 4)),
        ..base_post.clone()
    };
    let flash_post = PostSettings {
        lens_effects: LensEffects::FLASH,
        lens_glare: LensGlare::FLASH,
        ..base_post.clone()
    };
    let dof_post = PostSettings {
        depth_of_field: Some(regia_render::DepthOfField {
            mode: regia_render::DepthOfFieldMode::Bokeh,
            focal_distance: 10.0,
            aperture_f_stops: 2.8,
            ..regia_render::DepthOfField::default()
        }),
        ..base_post.clone()
    };
    let all_post = PostSettings {
        motion_blur: mb_post.motion_blur,
        lens_effects: LensEffects::FLASH,
        lens_glare: LensGlare::FLASH,
        depth_of_field: dof_post.depth_of_field,
        ..base_post.clone()
    };

    let base_ms = measure("baseline", base_post);
    let mb_ms = measure("motion_blur_150ms", mb_post);
    let flash_ms = measure("flash_flare_glare_dirt", flash_post);
    let dof_ms = measure("telephoto_bokeh_dof", dof_post);
    let all_ms = measure("all_combined", all_post);
    eprintln!(
        "COST_DELTA [{:?} {}x{}] motion_blur={:+.3} ms, flash_lens={:+.3} ms, dof={:+.3} ms, combined={:+.3} ms",
        info.device_type,
        w,
        h,
        mb_ms - base_ms,
        flash_ms - base_ms,
        dof_ms - base_ms,
        all_ms - base_ms,
    );
}
