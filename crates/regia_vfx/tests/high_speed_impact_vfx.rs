// SPDX-License-Identifier: MPL-2.0
//! Acceptance tests for high-speed velocity-inheriting VFX, far flash bloom/exposure,
//! attached heat haze, expanding shock-front ring with distortion edge, impact effect sets,
//! and long-running distance-LOD persistent fire/smoke (ADR-15935).

use std::sync::{Arc, Mutex};
use std::time::Instant;

use regia_app::prelude::*;
use regia_core::math::Vec3;
use regia_render::{
    DirectionalLightUniform, FogSettings, FrameMesh, FrameQuality, FrameRenderer, FrameScene, LabMaterial,
    LabVertex, PostSettings, RenderDevice,
};
use regia_scene::Transform;
use regia_vfx::debris_mesh::{DebrisBursts, DebrisClock, DebrisPlugin};
use regia_vfx::fire_light::{FIRE_LIGHT_PERSISTENT, FireLights};
use regia_vfx::format::{
    BlendMode, ColorKey, EmitterDef, InitModule, RangeDef, RenderMode, RenderModule, ShapeDef, SpawnMode,
    SpawnModule, SpriteId, SystemModule, UpdateModule, VFX_FORMAT_VERSION, VelocityDef, VelocityMode,
    VfxSystemDef,
};
use regia_vfx::impact_fx::{
    AttachedEmitter, AttachedHeatHaze, FarFlashExposure, FarFlashSpec, FarFlashes, HighSpeedTrailSpec,
    ImpactDebrisSpec, ImpactEffectSetSpec, ImpactEjectaSpec, PersistentFireLod, PersistentFireSiteSpec,
    PersistentFireSites, ShockFrontRingSpec, ShockFrontRings, attached_heat_haze_def, high_speed_trail_def,
    spawn_impact_effect_set,
};
use regia_vfx::sim::{DistortionMode, LodInput, SpawnJob, VfxInstance};
use regia_vfx::{
    VfxCamera, VfxGpu, VfxPlugin, VfxProfile, VfxScene, VfxView, project_pixel, translucent_layer,
};

const W: u32 = 160;
const H: u32 = 120;

fn headless_device() -> RenderDevice {
    match RenderDevice::shared_headless() {
        Ok(device) => device,
        Err(err) => panic!("no headless GPU (lavapipe?): {err}"),
    }
}

fn test_profile() -> VfxProfile {
    VfxProfile {
        particle_capacity: 4096,
        decal_capacity: 16,
        sort: true,
        light_budget: 16,
        screen_floor_px: 0.0,
        smoke_budget: 2048,
        soft_particle_res: regia_vfx::gpu::SoftParticleRes::Full,
        event_capacity: 64,
        child_capacity: 64,
    }
}

fn ground_mesh(half: f32) -> Vec<LabVertex> {
    [[-half, -half], [half, -half], [half, half], [-half, half]]
        .into_iter()
        .map(|[x, z]| LabVertex {
            position: [x, 0.0, z],
            normal: [0.0, 1.0, 0.0],
            uv: [0.0, 0.0],
            tangent: [1.0, 0.0, 0.0, 1.0],
            color: [1.0; 4],
            joints: [0; 4],
            weights: [0.0; 4],
        })
        .collect()
}

fn stripe_wall_mesh(z: f32, half_w: f32, top_y: f32) -> (Vec<LabVertex>, Vec<u32>) {
    // High-frequency alternating bright and dark vertical stripes (optical Ronchi grating)
    // behind distortion cards so even 2–4 px screen-space refraction bends pixels unambiguously.
    let strips = 48usize;
    let mut verts = Vec::with_capacity(strips * 4);
    let mut indices = Vec::with_capacity(strips * 6);
    let step = (2.0 * half_w) / strips as f32;
    for s in 0..strips {
        let x0 = -half_w + s as f32 * step;
        let x1 = x0 + step;
        let c = if s.is_multiple_of(2) { 0.95 } else { 0.05 };
        let base = verts.len() as u32;
        for (x, y) in [(x0, 0.0), (x1, 0.0), (x1, top_y), (x0, top_y)] {
            verts.push(LabVertex {
                position: [x, y, z],
                normal: [0.0, 0.0, 1.0],
                uv: [0.0, 0.0],
                tangent: [1.0, 0.0, 0.0, 1.0],
                color: [c, c, c, 1.0],
                joints: [0; 4],
                weights: [0.0; 4],
            });
        }
        indices.extend_from_slice(&[base, base + 1, base + 2, base, base + 2, base + 3]);
    }
    (verts, indices)
}

const QUAD_INDICES: [u32; 6] = [0, 2, 1, 0, 3, 2];

fn simple_rate_trail(rate: f32, inherit: f32) -> VfxSystemDef {
    VfxSystemDef {
        version: VFX_FORMAT_VERSION,
        name: "trail_rate".into(),
        system: SystemModule {
            bounds: None,
            budget: 4096,
            lod: None,
            parameters: Vec::new(),
            param_bindings: Vec::new(),
        },
        emitters: vec![EmitterDef {
            name: "smoke".into(),
            delay: 0.0,
            duration: None,
            spawn: SpawnModule {
                mode: SpawnMode::Rate(rate),
                lifetime: RangeDef::from(2.0),
                count_scale: 1.0,
            },
            init: InitModule {
                shape: ShapeDef::Point,
                velocity: VelocityDef {
                    mode: VelocityMode::Directional {
                        dir: (0.0, 0.0, 1.0),
                        spread: 0.0,
                        speed: RangeDef::from(0.0),
                    },
                    inherit,
                },
                size: RangeDef::from(0.8),
                rotation: RangeDef::from(0.0),
                spin: RangeDef::from(0.0),
                color: vec![ColorKey {
                    t: 0.0,
                    color: "#d0ccc6".into(),
                }],
            },
            update: UpdateModule::default(),
            render: RenderModule {
                mode: RenderMode::Billboard,
                sprite: SpriteId::SoftDisc,
                blend: BlendMode::Alpha,
                ..RenderModule::default()
            },
        }],
    }
}

fn simple_distance_trail(every: f32, inherit: f32) -> VfxSystemDef {
    let mut def = simple_rate_trail(0.0, inherit);
    def.name = "trail_dist".into();
    def.emitters[0].spawn.mode = SpawnMode::PerDistance { every };
    def
}

fn mean_luma_region(pixels: &[u8], w: u32, h: u32, x0: u32, y0: u32, x1: u32, y1: u32) -> f32 {
    let mut sum = 0.0f32;
    let mut count = 0u32;
    for y in y0.min(h)..y1.min(h) {
        for x in x0.min(w)..x1.min(w) {
            let i = ((y * w + x) * 4) as usize;
            let r = f32::from(pixels[i]) / 255.0;
            let g = f32::from(pixels[i + 1]) / 255.0;
            let b = f32::from(pixels[i + 2]) / 255.0;
            sum += 0.2126 * r + 0.7152 * g + 0.0722 * b;
            count += 1;
        }
    }
    if count == 0 { 0.0 } else { sum / count as f32 }
}

fn region_abs_diff(a: &[u8], b: &[u8], w: u32, h: u32, rect: [u32; 4]) -> (f32, u32) {
    let [x0, y0, x1, y1] = rect;
    let mut sum = 0.0f32;
    let mut changed = 0u32;
    let mut total = 0u32;
    for y in y0.min(h)..y1.min(h) {
        for x in x0.min(w)..x1.min(w) {
            let i = ((y * w + x) * 4) as usize;
            let d = (i16::from(a[i]) - i16::from(b[i])).abs()
                + (i16::from(a[i + 1]) - i16::from(b[i + 1])).abs()
                + (i16::from(a[i + 2]) - i16::from(b[i + 2])).abs();
            let norm = f32::from(d) / (3.0 * 255.0);
            sum += norm;
            if d >= 12 {
                changed += 1;
            }
            total += 1;
        }
    }
    (if total == 0 { 0.0 } else { sum / total as f32 }, changed)
}

/// Acceptance: a trail behind a 150 m/s emitter has no gaps at 30 and 60 fps, inherits the
/// moving body's velocity, and stays continuous across frame boundaries for both Rate and
/// PerDistance emitters as well as ECS `AttachedEmitter`.
#[test]
fn high_speed_150mps_trail_has_no_gaps_at_30_and_60_fps() {
    const SPEED_MPS: f32 = 150.0;
    const RATE_HZ: f32 = 240.0;
    const INHERIT: f32 = 0.5;
    // Relative separation speed between body (150 m/s) and inherited particles (75 m/s) is
    // 75 m/s; at 240 Hz consecutive particles must sit 75 / 240 = 0.3125 m apart.
    // Without sub-frame spawning, 30 fps produces 2.5 m–5.0 m gaps between frame clumps.
    let expected_spacing = (SPEED_MPS * (1.0 - INHERIT)) / RATE_HZ;

    let def = simple_rate_trail(RATE_HZ, INHERIT);
    let lod = LodInput {
        camera_pos: Vec3::ZERO,
    };

    for (fps, frames) in [(30u32, 15u32), (60u32, 30u32)] {
        let dt = 1.0 / fps as f32;
        let mut inst = VfxInstance::new(0, 42, Vec3::ZERO, Vec3::X);
        inst.set_subframe_spawning(true);

        let mut live: Vec<(Vec3, Vec3, f32)> = Vec::new();
        for f in 1..=frames {
            // Advance existing live particles by one frame (zero gravity/drag).
            for (pos, vel, age) in &mut live {
                *pos += *vel * dt;
                *age += dt;
            }
            let origin = Vec3::new(SPEED_MPS * dt * f as f32, 0.0, 0.0);
            inst.set_transform(origin, Vec3::X, dt);
            let spawned = inst.schedule(&def, dt, &lod, u32::MAX);
            assert!(spawned > 0, "{fps} fps frame {f} spawned nothing");
            let mut batch = Vec::<SpawnJob>::new();
            inst.drain_jobs(&mut batch);
            for job in batch {
                // Verify inherited velocity matches body velocity * inherit.
                let v = Vec3::from_array(job.velocity);
                assert!(
                    (v.x - SPEED_MPS * INHERIT).abs() < 1e-2,
                    "{fps} fps inherited vx {} != {}",
                    v.x,
                    SPEED_MPS * INHERIT
                );
                // Simulate the GPU update step that runs immediately after emit on this frame.
                let p = Vec3::from_array(job.position) + v * dt;
                let a = job.initial_age + dt;
                live.push((p, v, a));
            }
        }

        live.sort_by(|a, b| a.0.x.total_cmp(&b.0.x));
        assert!(
            live.len() >= 100,
            "{fps} fps expected >= 100 trail particles, got {}",
            live.len()
        );
        let max_gap = live
            .windows(2)
            .map(|w| (w[1].0 - w[0].0).length())
            .fold(0.0f32, f32::max);
        let min_gap = live
            .windows(2)
            .map(|w| (w[1].0 - w[0].0).length())
            .fold(f32::INFINITY, f32::min);
        assert!(
            max_gap <= expected_spacing + 0.02,
            "{fps} fps trail has gap {max_gap:.4} m (expected <= {:.4} m; frame travel is {:.2} m)",
            expected_spacing + 0.02,
            SPEED_MPS * dt
        );
        assert!(
            min_gap >= expected_spacing - 0.02,
            "{fps} fps particles clumped at {min_gap:.4} m (expected ~{expected_spacing:.4} m)"
        );
    }

    // PerDistance trail at 150 m/s with inherit = 0 (stationary smoke column left behind body).
    let dist_def = simple_distance_trail(0.5, 0.0);
    for (fps, frames) in [(30u32, 10u32), (60u32, 20u32)] {
        let dt = 1.0 / fps as f32;
        let mut inst = VfxInstance::new(0, 7, Vec3::ZERO, Vec3::X);
        inst.set_subframe_spawning(true);
        let mut positions = Vec::new();
        for f in 1..=frames {
            let origin = Vec3::new(SPEED_MPS * dt * f as f32, 0.0, 0.0);
            inst.set_transform(origin, Vec3::X, dt);
            inst.schedule(&dist_def, dt, &lod, u32::MAX);
            let mut batch = Vec::new();
            inst.drain_jobs(&mut batch);
            for job in batch {
                positions.push(Vec3::from_array(job.position));
            }
        }
        positions.sort_by(|a, b| a.x.total_cmp(&b.x));
        let max_gap = positions
            .windows(2)
            .map(|w| (w[1] - w[0]).length())
            .fold(0.0f32, f32::max);
        assert!(
            max_gap <= 0.52,
            "{fps} fps PerDistance(0.5 m) trail gap {max_gap:.4} m exceeds 0.5 m"
        );
    }

    // High-speed ECS AttachedEmitter + companion AttachedHeatHaze at 150 m/s.
    let mut app = App::new();
    app.add_plugins(VfxPlugin);
    app.insert_resource(VfxView {
        camera: VfxCamera::looking_at(Vec3::new(0.0, 20.0, 60.0), Vec3::new(20.0, 0.0, 0.0)),
        width: W,
        height: H,
    });
    app.update();
    let trail_def = high_speed_trail_def("falling_pod_trail", &HighSpeedTrailSpec::default());
    app.world_mut()
        .resource_mut::<VfxScene>()
        .library_mut()
        .add(trail_def)
        .expect("register high_speed_trail_def");

    let body = app
        .world_mut()
        .spawn((
            Transform::from_translation(Vec3::ZERO),
            AttachedEmitter {
                effect: "falling_pod_trail".into(),
                heat_haze: Some(AttachedHeatHaze::default()),
                subframe_spawning: true,
                velocity_override: Some(Vec3::new(150.0, -30.0, 0.0)),
                ..AttachedEmitter::default()
            },
        ))
        .id();

    let dt = 1.0 / 30.0;
    app.world_mut()
        .resource_mut::<Time>()
        .set_step_override(Some(std::time::Duration::from_secs_f32(dt)));
    for step in 1..=10 {
        if let Some(mut tf) = app.world_mut().get_mut::<Transform>(body) {
            tf.translation = Vec3::new(150.0 * dt * step as f32, -30.0 * dt * step as f32, 0.0);
        }
        app.update();
    }

    let scene = app.world().resource::<VfxScene>();
    assert!(
        scene.live_instances() >= 2,
        "expected both trail and attached heat haze instances alive, got {}",
        scene.live_instances()
    );
    assert!(
        scene.estimated_live() > 20,
        "high-speed attached emitter should have spawned continuous particles, got {}",
        scene.estimated_live()
    );
}

/// Acceptance: a very bright far flash (kilometres away, past camera.far) renders without f16
/// overflow/blackout, produces measurable bloom halo pixels, and drives both GPU auto-exposure
/// response and fast-attack / slow-recovery camera exposure stop-down.
#[test]
fn far_flash_renders_with_bloom_and_exposure_response() {
    let device = headless_device();
    let eye = Vec3::new(0.0, 2.0, 10.0);
    let look = Vec3::new(0.0, 2.5, -10.0);
    let far_plane = 120.0;
    let flash_world = Vec3::new(0.0, 1_800.0, -10_000.0); // > 10 km away, far past far_plane!

    struct FlashRun {
        baseline: Vec<u8>,
        peak: Vec<u8>,
        recovered: Vec<u8>,
        metered: Vec<Option<f32>>,
        stop_downs: Vec<f32>,
    }

    let run_sequence = |bloom_on: bool, flash_on: bool| -> FlashRun {
        let gpu = Arc::new(Mutex::new(VfxGpu::new(&device, test_profile()).expect("vfx gpu")));
        let mut renderer = FrameRenderer::new();
        renderer.set_wait_for_exposure_readback(true);
        renderer.set_translucent_layers(vec![translucent_layer(Arc::clone(&gpu))]);

        let mut scene = VfxScene::new(regia_vfx::scene::VfxLibrary::new());
        let mut flashes = FarFlashes::default();
        let mut exposure_state = FarFlashExposure::default();

        let post = PostSettings {
            enabled: true,
            bloom: bloom_on,
            bloom_mips: 5,
            bloom_intensity: 0.08,
            auto_exposure: true,
            auto_exposure_min_ev100: -2.0,
            auto_exposure_max_ev100: 18.0,
            fxaa: false,
            taa: false,
            ..PostSettings::default()
        };

        let ground = ground_mesh(40.0);
        let mat = LabMaterial {
            base_color: [0.22, 0.25, 0.20, 1.0],
            roughness: 0.9,
            ..LabMaterial::EMPTY
        };
        let cam = VfxCamera {
            eye,
            target: look,
            up: Vec3::Y,
            fov_y: 0.9,
            near: 0.1,
            far: far_plane,
        };
        let dt = 1.0 / 60.0;

        let mut baseline_px = Vec::new();
        let mut peak_px = Vec::new();
        let mut recovered_px = Vec::new();
        let mut metered_history = Vec::new();
        let mut stop_down_history = Vec::new();

        for frame in 0..60u32 {
            if flash_on && frame == 10 {
                flashes.trigger(FarFlashSpec {
                    position: flash_world,
                    physical_radius_m: 260.0,
                    peak_radiance: 3200.0,
                    angular_veil_deg: 24.0,
                    veil_strength: 0.0002,
                    rise_s: 0.02,
                    hold_s: 0.08,
                    decay_s: 0.18,
                    color: [1.0, 0.97, 0.90],
                    max_stop_down_ev: 3.5,
                    attack_s: 0.03,
                    release_s: 0.35,
                    seed: 19,
                });
            }

            {
                let mut locked = gpu.lock().expect("vfx gpu");
                flashes.step(&mut scene, &mut exposure_state, &cam, dt);
                scene.update(dt, &LodInput { camera_pos: eye }, 4096);
                scene.upload(&mut locked);
            }

            let frame_scene = FrameScene {
                width: W,
                height: H,
                eye: eye.to_array(),
                target: look.to_array(),
                fov_y: cam.fov_y,
                near: cam.near,
                far: cam.far,
                depth_prepass: true,
                directional_shadows: false,
                ibl: false,
                exposure_ev: 10.0,
                ambient_lux: 1500.0,
                double_sided: false,
                post: Some(&post),
                fog: FogSettings::default(),
                directional: DirectionalLightUniform::new([0.3, -1.0, 0.2], [1.0, 0.98, 0.95], 8_000.0),
                local_lights: &[],
                quality: FrameQuality::LAB,
                meshes: vec![FrameMesh {
                    is_static: false,
                    mesh_key: 1,
                    material_key: 1,
                    object_key: 1,
                    vertices: &ground,
                    indices: &QUAD_INDICES,
                    material: &mat,
                    model: regia_core::glam::Mat4::IDENTITY.to_cols_array_2d(),
                    joints: &[],
                    receiver_layer: 0,
                    shadow: regia_render::ShadowCast::All,
                    uv1: &[],
                    lod_dither: 0.0,
                }],
            };

            let out = renderer
                .render_offscreen(&device, &frame_scene)
                .expect("render far flash frame");
            metered_history.push(renderer.metered_luminance());
            stop_down_history.push(exposure_state.stop_down_ev());

            if frame == 9 {
                baseline_px = out.pixels;
            } else if frame == 14 {
                peak_px = out.pixels;
            } else if frame == 59 {
                recovered_px = out.pixels;
            }
        }
        FlashRun {
            baseline: baseline_px,
            peak: peak_px,
            recovered: recovered_px,
            metered: metered_history,
            stop_downs: stop_down_history,
        }
    };

    let FlashRun {
        baseline: base_bloom,
        peak: peak_bloom,
        recovered: recov_bloom,
        metered,
        stop_downs,
    } = run_sequence(true, true);
    let FlashRun {
        peak: peak_nobloom, ..
    } = run_sequence(false, true);

    // Project the range-fitted proxy position to locate the flash center on screen.
    let cam = VfxCamera {
        eye,
        target: look,
        up: Vec3::Y,
        fov_y: 0.9,
        near: 0.1,
        far: far_plane,
    };
    let dir = (flash_world - eye).normalize();
    let proxy = eye + dir * (far_plane * 0.85);
    let (fx, fy) = project_pixel(&cam, W, H, proxy).expect("far flash must project on screen");

    // 1. Core must be bright (NOT black from f16 overflow or far-plane clip).
    let base_core = mean_luma_region(
        &base_bloom,
        W,
        H,
        fx.saturating_sub(2),
        fy.saturating_sub(2),
        fx + 3,
        fy + 3,
    );
    let peak_core = mean_luma_region(
        &peak_bloom,
        W,
        H,
        fx.saturating_sub(2),
        fy.saturating_sub(2),
        fx + 3,
        fy + 3,
    );
    assert!(
        peak_core > 0.85 && peak_core > base_core + 0.35,
        "far flash core should be intensely bright (not clipped/f16-black): base={base_core:.3}, peak={peak_core:.3} at ({fx},{fy})"
    );

    // 2. Bloom halo around the flash must be brighter with bloom enabled than disabled.
    let halo_x0 = fx.saturating_add(12).min(W - 8);
    let halo_x1 = (halo_x0 + 8).min(W);
    let halo_y0 = fy.saturating_sub(4);
    let halo_y1 = (fy + 4).min(H);
    let halo_with_bloom = mean_luma_region(&peak_bloom, W, H, halo_x0, halo_y0, halo_x1, halo_y1);
    let halo_without_bloom = mean_luma_region(&peak_nobloom, W, H, halo_x0, halo_y0, halo_x1, halo_y1);
    assert!(
        halo_with_bloom > halo_without_bloom + 0.04,
        "bloom halo outside flash core should glow brighter with bloom on: with={halo_with_bloom:.4}, without={halo_without_bloom:.4}"
    );

    // 3. GPU auto-exposure metered luminance must rise sharply during the flash and recover after.
    let pre_lum = metered[9].expect("baseline metered luminance");
    let peak_lum = metered[12..=24].iter().flatten().copied().fold(0.0f32, f32::max);
    let post_lum = metered[59].expect("recovered metered luminance");
    assert!(
        peak_lum > pre_lum * 1.35,
        "GPU auto-exposure should react to the far flash: pre={pre_lum:.2}, peak={peak_lum:.2}"
    );
    assert!(
        post_lum < peak_lum * 0.85,
        "GPU auto-exposure should recover after the flash decays: peak={peak_lum:.2}, post={post_lum:.2}"
    );

    // 4. Camera exposure stop-down curve rises fast and recovers smoothly.
    let peak_stop_down = stop_downs[10..=20].iter().copied().fold(0.0f32, f32::max);
    let final_stop_down = *stop_downs.last().expect("final stop down");
    assert!(
        peak_stop_down > 1.0 && peak_stop_down <= 3.5 + 1e-3,
        "expected fast bounded stop-down EV in (1.0..=3.5], got {peak_stop_down:.3}"
    );
    assert!(
        final_stop_down < peak_stop_down * 0.45,
        "expected smooth exposure recovery, peak={peak_stop_down:.3}, final={final_stop_down:.3}"
    );

    // 5. After decay the flash core returns near baseline.
    let recov_core = mean_luma_region(
        &recov_bloom,
        W,
        H,
        fx.saturating_sub(2),
        fy.saturating_sub(2),
        fx + 3,
        fy + 3,
    );
    assert!(
        (recov_core - base_core).abs() < 0.25,
        "flash core should fade back after decay: base={base_core:.3}, recov={recov_core:.3}"
    );
}

/// Acceptance: heat haze attached to an emitter visibly distorts the background scene on the HDR
/// path and stops when toggled off or past its LOD distance.
#[test]
fn attached_heat_haze_bends_scene_and_respects_lod() {
    let device = headless_device();
    let eye = Vec3::new(0.0, 2.0, 10.0);
    let look = Vec3::new(0.0, 2.0, 0.0);
    let (wall_verts, wall_indices) = stripe_wall_mesh(-2.0, 10.0, 8.0);
    let mat = LabMaterial {
        base_color: [1.0, 1.0, 1.0, 1.0],
        roughness: 0.9,
        ..LabMaterial::EMPTY
    };

    let render_haze = |enable_haze: bool, haze_look_on: bool, cam_z: f32| -> Vec<u8> {
        let gpu = Arc::new(Mutex::new(VfxGpu::new(&device, test_profile()).expect("vfx gpu")));
        let mut renderer = FrameRenderer::new();
        renderer.set_translucent_layers(vec![translucent_layer(Arc::clone(&gpu))]);

        let haze_cfg = AttachedHeatHaze {
            strength_px: 14.0,
            radius_m: 3.0,
            trail_lifetime_s: 0.6,
            spawn_rate: 30.0,
            velocity_inherit: 0.2,
            subframe_spawning: true,
            rise_speed_mps: 1.5,
            max_distance_m: 25.0,
            seed: 13,
        };
        let mut lib = regia_vfx::scene::VfxLibrary::new();
        lib.add(attached_heat_haze_def("attached_haze", &haze_cfg))
            .expect("haze def");
        let mut scene = VfxScene::new(lib);
        if enable_haze {
            let id = scene
                .spawn("attached_haze", Vec3::new(0.0, 2.0, 2.0), Vec3::Y, 13)
                .expect("spawn haze");
            if let Some(inst) = scene.instance_mut(id) {
                inst.set_subframe_spawning(true);
            }
        }
        let post = PostSettings {
            enabled: true,
            bloom: false,
            auto_exposure: false,
            exposure_ev: 14.0,
            fxaa: false,
            taa: false,
            ..PostSettings::default()
        };
        let mut pixels = Vec::new();
        let cam_eye = Vec3::new(0.0, 2.0, cam_z);
        for _ in 0..18 {
            {
                let mut locked = gpu.lock().expect("vfx gpu");
                scene.update(1.0 / 60.0, &LodInput { camera_pos: cam_eye }, 4096);
                scene.upload(&mut locked);
                locked.set_haze_look(haze_look_on, 1.0);
            }
            let frame = FrameScene {
                width: W,
                height: H,
                eye: cam_eye.to_array(),
                target: look.to_array(),
                fov_y: 0.9,
                near: 0.1,
                far: 100.0,
                depth_prepass: true,
                directional_shadows: false,
                ibl: false,
                exposure_ev: 14.0,
                ambient_lux: 10_000.0,
                double_sided: false,
                post: Some(&post),
                fog: FogSettings::default(),
                directional: DirectionalLightUniform::new([0.0, -0.3, -1.0], [1.0, 1.0, 1.0], 60_000.0),
                local_lights: &[],
                quality: FrameQuality::LAB,
                meshes: vec![FrameMesh {
                    is_static: false,
                    mesh_key: 1,
                    material_key: 1,
                    object_key: 1,
                    vertices: &wall_verts,
                    indices: &wall_indices,
                    material: &mat,
                    model: regia_core::glam::Mat4::IDENTITY.to_cols_array_2d(),
                    joints: &[],
                    receiver_layer: 0,
                    shadow: regia_render::ShadowCast::All,
                    uv1: &[],
                    lod_dither: 0.0,
                }],
            };
            pixels = renderer
                .render_offscreen(&device, &frame)
                .expect("haze frame")
                .pixels;
        }
        pixels
    };

    let without_haze = render_haze(false, true, eye.z);
    let with_haze = render_haze(true, true, eye.z);
    let haze_disabled = render_haze(true, false, eye.z);
    let far_no_haze = render_haze(false, true, 40.0);
    let far_with_haze = render_haze(true, true, 40.0);

    let (diff_on, changed_on) = region_abs_diff(&without_haze, &with_haze, W, H, [60, 25, 100, 75]);
    let (diff_off, _) = region_abs_diff(&without_haze, &haze_disabled, W, H, [60, 25, 100, 75]);
    let (diff_far, changed_far) = region_abs_diff(&far_no_haze, &far_with_haze, W, H, [60, 25, 100, 75]);

    assert!(
        diff_on > 0.015 && changed_on >= 80,
        "attached heat haze must visibly bend the striped wall: diff={diff_on:.4}, changed={changed_on}"
    );
    assert!(
        diff_off < 0.002,
        "disabling VfxLook::heat_haze must leave pixels unchanged: diff={diff_off:.5}"
    );
    assert!(
        diff_far < 0.002 && changed_far == 0,
        "attached heat haze past max_distance_m (40 m > 25 m) must LOD out: diff={diff_far:.5}, changed={changed_far}"
    );
}

/// Acceptance: the shock-front ring expands at a set speed (`r(t) = r0 + speed * t`), emits
/// dust/condensation ring particles along the front, and distorts background pixels along its
/// radial distortion edge.
#[test]
fn shock_front_ring_expands_at_set_speed_and_distorts() {
    // 1. Exact kinematic expansion speed verification for two different set speeds.
    for speed in [120.0f32, 343.0f32] {
        let mut scene = VfxScene::new(regia_vfx::scene::VfxLibrary::new());
        let mut rings = ShockFrontRings::default();
        let id = rings.spawn(ShockFrontRingSpec {
            center: Vec3::ZERO,
            normal: Vec3::Y,
            initial_radius_m: 4.0,
            speed_mps: speed,
            charge_kg: 0.0,
            max_radius_m: 4.0 + speed * 0.5,
            ring_thickness_m: 3.0,
            distortion_px: 14.0,
            condensation: 0.7,
            dust: 0.8,
            ring_segments: 24,
            seed: 55,
        });
        let dt = 1.0 / 60.0;
        let lod = LodInput {
            camera_pos: Vec3::new(0.0, 20.0, 80.0),
        };
        for step in 1..=15 {
            rings.step(&mut scene, dt);
            scene.update(dt, &lod, 4096);
            let state = rings.get(id).expect("ring active at midpoint");
            let want_r = 4.0 + speed * (step as f32 * dt);
            assert!(
                (state.radius_m() - want_r).abs() < 1e-3,
                "speed {speed}: step {step} radius {} != {want_r}",
                state.radius_m()
            );
            assert_eq!(state.spec().speed_mps, speed);
        }
        // Verify distortion-edge emitter uses DistortionMode::ShockRing.
        let has_shock_mode = scene
            .instances()
            .any(|inst| (0..4).any(|e| inst.distortion_mode(e) == DistortionMode::ShockRing));
        assert!(
            has_shock_mode,
            "shock ring must tag its distortion emitter with DistortionMode::ShockRing"
        );
    }

    // 2. Lavapipe GPU test: radial distortion edge bends background pixels on the HDR path.
    let device = headless_device();
    let eye = Vec3::new(0.0, 3.0, 18.0);
    let look = Vec3::new(0.0, 2.5, 0.0);
    let (wall_verts, wall_indices) = stripe_wall_mesh(-6.0, 18.0, 12.0);
    let mat = LabMaterial {
        base_color: [1.0, 1.0, 1.0, 1.0],
        roughness: 0.9,
        ..LabMaterial::EMPTY
    };

    let render_shock = |spawn_ring: bool, haze_on: bool| -> Vec<u8> {
        let gpu = Arc::new(Mutex::new(VfxGpu::new(&device, test_profile()).expect("vfx gpu")));
        let mut renderer = FrameRenderer::new();
        renderer.set_translucent_layers(vec![translucent_layer(Arc::clone(&gpu))]);

        let mut scene = VfxScene::new(regia_vfx::scene::VfxLibrary::new());
        let mut rings = ShockFrontRings::default();
        if spawn_ring {
            // Distortion-only ring (dust=0, condensation=0) so pixel difference proves distortion itself!
            rings.spawn(ShockFrontRingSpec {
                center: Vec3::new(0.0, 2.5, 4.0),
                normal: Vec3::Z,
                initial_radius_m: 1.5,
                speed_mps: 25.0,
                charge_kg: 0.0,
                max_radius_m: 12.0,
                ring_thickness_m: 2.2,
                distortion_px: 18.0,
                condensation: 0.0,
                dust: 0.0,
                ring_segments: 24,
                seed: 88,
            });
        }
        let post = PostSettings {
            enabled: true,
            bloom: false,
            auto_exposure: false,
            exposure_ev: 14.0,
            fxaa: false,
            taa: false,
            ..PostSettings::default()
        };
        let dt = 1.0 / 60.0;
        let mut pixels = Vec::new();
        for _ in 0..8 {
            {
                let mut locked = gpu.lock().expect("vfx gpu");
                rings.step(&mut scene, dt);
                scene.update(dt, &LodInput { camera_pos: eye }, 4096);
                scene.upload(&mut locked);
                locked.set_haze_look(haze_on, 1.0);
            }
            let frame = FrameScene {
                width: W,
                height: H,
                eye: eye.to_array(),
                target: look.to_array(),
                fov_y: 0.9,
                near: 0.1,
                far: 100.0,
                depth_prepass: true,
                directional_shadows: false,
                ibl: false,
                exposure_ev: 14.0,
                ambient_lux: 10_000.0,
                double_sided: false,
                post: Some(&post),
                fog: FogSettings::default(),
                directional: DirectionalLightUniform::new([0.0, -0.3, -1.0], [1.0, 1.0, 1.0], 60_000.0),
                local_lights: &[],
                quality: FrameQuality::LAB,
                meshes: vec![FrameMesh {
                    is_static: false,
                    mesh_key: 1,
                    material_key: 1,
                    object_key: 1,
                    vertices: &wall_verts,
                    indices: &wall_indices,
                    material: &mat,
                    model: regia_core::glam::Mat4::IDENTITY.to_cols_array_2d(),
                    joints: &[],
                    receiver_layer: 0,
                    shadow: regia_render::ShadowCast::All,
                    uv1: &[],
                    lod_dither: 0.0,
                }],
            };
            pixels = renderer
                .render_offscreen(&device, &frame)
                .expect("shock frame")
                .pixels;
        }
        pixels
    };

    let baseline = render_shock(false, true);
    let distorted = render_shock(true, true);
    let haze_off = render_shock(true, false);

    let (diff_distort, changed_distort) =
        region_abs_diff(&baseline, &distorted, W, H, [16, 12, W - 16, H - 12]);
    let (diff_off, _) = region_abs_diff(&baseline, &haze_off, W, H, [16, 12, W - 16, H - 12]);

    assert!(
        diff_distort > 0.012 && changed_distort >= 80,
        "shock-front ring distortion edge must bend background pixels: diff={diff_distort:.4}, changed={changed_distort}"
    );
    assert!(
        diff_off < 0.002,
        "shock distortion must respect VfxLook::heat_haze=false: diff={diff_off:.5}"
    );
}

/// Acceptance: impact effect set coordinates shock-front ring, ejecta, budgeted ballistic debris,
/// optional far flash, and persistent aftermath fire.
#[test]
fn impact_effect_set_coordinates_shock_ring_ejecta_and_debris() {
    let mut app = App::new();
    app.add_plugins((VfxPlugin, DebrisPlugin));
    app.insert_resource(VfxView {
        camera: VfxCamera::looking_at(Vec3::new(0.0, 40.0, 120.0), Vec3::ZERO),
        width: W,
        height: H,
    });
    app.update();

    let spec = ImpactEffectSetSpec {
        center: Vec3::ZERO,
        normal: Vec3::Y,
        shock_ring: Some(ShockFrontRingSpec {
            center: Vec3::ZERO,
            normal: Vec3::Y,
            initial_radius_m: 5.0,
            speed_mps: 343.0,
            charge_kg: 0.0,
            max_radius_m: 180.0,
            ring_thickness_m: 6.0,
            distortion_px: 12.0,
            condensation: 0.75,
            dust: 0.9,
            ring_segments: 24,
            seed: 101,
        }),
        ejecta: Some(ImpactEjectaSpec {
            count: 96,
            speed_min_mps: 25.0,
            speed_max_mps: 80.0,
            cone_angle_deg: 55.0,
            lifetime_s: 4.5,
            scale: 2.0,
            seed: 102,
        }),
        debris: Some(ImpactDebrisSpec {
            count: 48,
            fragment_budget: 32,
            speed_min_mps: 18.0,
            speed_max_mps: 65.0,
            scale_min: 0.25,
            scale_max: 0.9,
            lifetime_s: 6.0,
            seed: 103,
        }),
        flash: Some(FarFlashSpec {
            position: Vec3::new(0.0, 4.0, 0.0),
            physical_radius_m: 18.0,
            peak_radiance: 2400.0,
            ..FarFlashSpec::default()
        }),
        persistent_fire: Some(PersistentFireSiteSpec {
            center: Vec3::ZERO,
            scatter_radius_m: 25.0,
            fire_count: 4,
            particle_budget: 384,
            light_budget: 3,
            ..PersistentFireSiteSpec::default()
        }),
    };

    let handle = spawn_impact_effect_set(app.world_mut(), &spec);
    assert!(handle.shock_ring_id.is_some());
    assert!(handle.ejecta_instance_id.is_some());
    assert!(handle.debris_burst_id.is_some());
    assert!(handle.flash_id.is_some());
    assert!(handle.fire_site_id.is_some());

    // Step 10 frames and verify all coordinated layers are active and within budget.
    let dt = 1.0 / 60.0;
    app.world_mut()
        .resource_mut::<Time>()
        .set_step_override(Some(std::time::Duration::from_secs_f32(dt)));
    for _ in 0..10 {
        app.update();
    }

    let rings = app.world().resource::<ShockFrontRings>();
    let ring = rings
        .get(handle.shock_ring_id.expect("shock ring id"))
        .expect("shock ring active");
    assert!(
        ring.radius_m() > 5.0 + 343.0 * (9.0 * dt),
        "shock ring expanded at 343 m/s"
    );

    let debris = app.world().resource::<DebrisBursts>();
    let clock = app.world().resource::<DebrisClock>();
    let burst_info = debris.info(clock.frame);
    let total_fragments: u32 = burst_info.iter().map(|b| b.fragments).sum();
    assert!(
        total_fragments > 0 && total_fragments <= 32,
        "debris fragments {total_fragments} must be active and capped at fragment_budget 32"
    );

    let scene = app.world().resource::<VfxScene>();
    assert!(
        scene.estimated_live() > 50,
        "ejecta + shock ring + fire should have live particles"
    );
    let sites = app.world().resource::<PersistentFireSites>();
    assert_eq!(sites.len(), 1);
}

/// Acceptance: persistent crash-site fire and smoke run for one full simulated hour (216,000
/// frames at 60 fps) without expiring or growing memory, and apply distance LOD cleanly.
#[test]
fn persistent_fire_runs_one_simulated_hour_without_memory_growth_and_applies_distance_lod() {
    let mut scene = VfxScene::new(regia_vfx::scene::VfxLibrary::new());
    let mut sites = PersistentFireSites::default();
    let mut fire_lights = FireLights::default();

    let spec = PersistentFireSiteSpec {
        center: Vec3::ZERO,
        normal: Vec3::Y,
        scatter_radius_m: 30.0,
        fire_count: 5,
        scale: 1.5,
        particle_budget: 480,
        light_budget: 4,
        heat_haze: true,
        haze_strength_px: 8.0,
        haze_cull_distance_m: 100.0,
        light_cull_distance_m: 180.0,
        lod: PersistentFireLod {
            near_m: 60.0,
            mid_m: 200.0,
            far_m: 600.0,
            cull_m: 1200.0,
        },
        seed: 2027,
    };

    let site_id = sites.spawn(&mut scene, &mut fire_lights, spec);
    assert_eq!(sites.len(), 1);
    assert!(
        fire_lights
            .fires()
            .iter()
            .all(|f| f.light.lifetime_frames == FIRE_LIGHT_PERSISTENT),
        "persistent fire lights must use FIRE_LIGHT_PERSISTENT"
    );

    let near_cam = Vec3::new(0.0, 12.0, 30.0);
    let dt = 1.0 / 60.0;
    const ONE_HOUR_FRAMES: u32 = 60 * 60 * 60; // 216,000 frames = 3600 s

    // Warm-up: 1 simulated minute (3,600 frames) so particle pool and death treap hit steady state.
    for _ in 0..3_600 {
        sites.step(&mut scene, &mut fire_lights, near_cam, dt);
        scene.update(dt, &LodInput { camera_pos: near_cam }, 10_000);
        // Simulate GPU drain every frame (as upload does).
        for inst in scene.instances_mut() {
            let mut tmp = Vec::new();
            inst.drain_jobs(&mut tmp);
        }
    }

    let warm_sizes = scene.container_sizes();
    let warm_lights = fire_lights.fires().len();
    let warm_live = scene.estimated_live();
    assert!(
        warm_live > 40,
        "persistent fire should be actively burning at 1 min, live={warm_live}"
    );
    assert!(
        warm_live <= spec.particle_budget,
        "live particles {warm_live} exceeded site budget {}",
        spec.particle_budget
    );

    // Run the remaining 59 simulated minutes to reach 1 full simulated hour (216,000 frames).
    let mut peak_live = warm_live;
    let mut drain_buf = Vec::new();
    for frame in 3_600..ONE_HOUR_FRAMES {
        sites.step(&mut scene, &mut fire_lights, near_cam, dt);
        scene.update(dt, &LodInput { camera_pos: near_cam }, 10_000);
        for inst in scene.instances_mut() {
            drain_buf.clear();
            inst.drain_jobs(&mut drain_buf);
        }
        let live = scene.estimated_live();
        peak_live = peak_live.max(live);

        // Checkpoint every 15 simulated minutes.
        if (frame + 1).is_multiple_of(54_000) {
            let sizes = scene.container_sizes();
            assert_eq!(
                sizes.instance_slots, warm_sizes.instance_slots,
                "instance_slots grew at frame {frame}"
            );
            assert_eq!(
                sizes.free_slots, warm_sizes.free_slots,
                "free_slots drifted at frame {frame}"
            );
            assert_eq!(
                sizes.death_nodes_capacity, warm_sizes.death_nodes_capacity,
                "death treap capacity grew at frame {frame}: {} vs {}",
                sizes.death_nodes_capacity, warm_sizes.death_nodes_capacity
            );
            assert!(
                sizes.death_records <= warm_sizes.death_records.saturating_add(64),
                "death_records grew at frame {frame}: {} vs {}",
                sizes.death_records,
                warm_sizes.death_records
            );
            assert_eq!(sizes.pending_jobs, 0, "pending jobs leaked at frame {frame}");
            assert_eq!(
                fire_lights.fires().len(),
                warm_lights,
                "fire lights count changed at frame {frame}"
            );
            assert!(
                live > 40,
                "persistent fire died out by frame {frame}: live={live}"
            );
            assert!(
                live <= spec.particle_budget,
                "live {live} exceeded budget {} at frame {frame}",
                spec.particle_budget
            );
        }
    }

    let final_sizes = scene.container_sizes();
    assert_eq!(final_sizes.instance_slots, warm_sizes.instance_slots);
    assert_eq!(final_sizes.death_nodes_capacity, warm_sizes.death_nodes_capacity);
    assert!(peak_live <= spec.particle_budget);
    // Fire lights still actively emit nonzero flickering intensity after 1 hour.
    let active_lights = sites.active_light_candidates(site_id, &fire_lights, near_cam);
    assert!(
        !active_lights.is_empty() && active_lights.len() <= spec.light_budget as usize,
        "after 1 hour expected 1..={} active lights, got {}",
        spec.light_budget,
        active_lights.len()
    );

    // Distance LOD sweep: Near (30 m) -> Mid (150 m) -> Far (450 m) -> Culled (1500 m) -> Near (30 m).
    let settle_at =
        |scene: &mut VfxScene, sites: &mut PersistentFireSites, lights: &mut FireLights, cam: Vec3| {
            let mut tmp = Vec::new();
            for _ in 0..420 {
                sites.step(scene, lights, cam, dt);
                scene.update(dt, &LodInput { camera_pos: cam }, 10_000);
                for inst in scene.instances_mut() {
                    tmp.clear();
                    inst.drain_jobs(&mut tmp);
                }
            }
            (
                scene.estimated_live(),
                sites
                    .site_report(site_id, scene, lights, cam)
                    .expect("site report"),
            )
        };

    let (live_near, rep_near) = settle_at(
        &mut scene,
        &mut sites,
        &mut fire_lights,
        Vec3::new(0.0, 12.0, 30.0),
    );
    let (live_mid, rep_mid) = settle_at(
        &mut scene,
        &mut sites,
        &mut fire_lights,
        Vec3::new(0.0, 12.0, 150.0),
    );
    let (live_far, rep_far) = settle_at(
        &mut scene,
        &mut sites,
        &mut fire_lights,
        Vec3::new(0.0, 12.0, 450.0),
    );
    let (live_cull, rep_cull) = settle_at(
        &mut scene,
        &mut sites,
        &mut fire_lights,
        Vec3::new(0.0, 12.0, 1500.0),
    );
    let (live_return, rep_return) = settle_at(
        &mut scene,
        &mut sites,
        &mut fire_lights,
        Vec3::new(0.0, 12.0, 30.0),
    );

    assert!(rep_near.haze_active, "haze should be active at 30 m");
    assert!(!rep_mid.haze_active, "haze should LOD off at 150 m (> 100 m)");
    assert!(rep_near.active_lights > 0, "fire lights active at 30 m");
    assert_eq!(rep_far.active_lights, 0, "fire lights culled at 450 m (> 180 m)");
    assert!(
        live_near > live_mid && live_mid > live_far && live_far > live_cull,
        "distance LOD must reduce live particles: near={live_near}, mid={live_mid}, far={live_far}, cull={live_cull}"
    );
    assert_eq!(
        live_cull, 0,
        "culled site at 1500 m must drop to 0 live particles"
    );
    assert_eq!(rep_cull.active_lights, 0);
    assert!(
        live_return > 40 && rep_return.haze_active && rep_return.active_lights > 0,
        "returning to near range must smoothly restore fire/smoke/haze/lights: live={live_return}"
    );
    assert_eq!(
        scene.container_sizes().instance_slots,
        warm_sizes.instance_slots,
        "LOD sweep must not leak instance slots"
    );
}

/// Reports per-frame CPU and GPU render cost for the full combined impact & high-speed VFX suite.
/// No wall-clock pass/fail assertion (per repo test rules); prints measured ms/frame for reports.
#[test]
fn impact_vfx_combined_frame_cost_report() {
    let device = headless_device();
    let gpu = Arc::new(Mutex::new(VfxGpu::new(&device, test_profile()).expect("vfx gpu")));
    let mut renderer = FrameRenderer::new();
    renderer.set_translucent_layers(vec![translucent_layer(Arc::clone(&gpu))]);

    let mut scene = VfxScene::new(regia_vfx::scene::VfxLibrary::new());
    scene
        .library_mut()
        .add(high_speed_trail_def("pod_trail", &HighSpeedTrailSpec::default()))
        .expect("pod trail");
    scene
        .library_mut()
        .add(attached_heat_haze_def("pod_haze", &AttachedHeatHaze::default()))
        .expect("pod haze");

    let trail_id = scene
        .spawn("pod_trail", Vec3::new(-40.0, 25.0, -10.0), Vec3::X, 1)
        .expect("trail");
    let haze_id = scene
        .spawn("pod_haze", Vec3::new(-40.0, 25.0, -10.0), Vec3::X, 2)
        .expect("haze");
    if let Some(inst) = scene.instance_mut(trail_id) {
        inst.set_subframe_spawning(true);
    }
    if let Some(inst) = scene.instance_mut(haze_id) {
        inst.set_subframe_spawning(true);
    }

    let mut flashes = FarFlashes::default();
    let mut flash_exp = FarFlashExposure::default();
    flashes.trigger(FarFlashSpec {
        position: Vec3::new(0.0, 1200.0, -8000.0),
        ..FarFlashSpec::default()
    });

    let mut rings = ShockFrontRings::default();
    rings.spawn(ShockFrontRingSpec {
        center: Vec3::new(0.0, 0.5, 0.0),
        normal: Vec3::Y,
        initial_radius_m: 4.0,
        speed_mps: 180.0,
        max_radius_m: 120.0,
        ..ShockFrontRingSpec::default()
    });

    let mut sites = PersistentFireSites::default();
    let mut fire_lights = FireLights::default();
    sites.spawn(
        &mut scene,
        &mut fire_lights,
        PersistentFireSiteSpec {
            center: Vec3::new(6.0, 0.0, -4.0),
            scatter_radius_m: 14.0,
            fire_count: 3,
            particle_budget: 360,
            light_budget: 3,
            ..PersistentFireSiteSpec::default()
        },
    );

    let eye = Vec3::new(0.0, 18.0, 52.0);
    let look = Vec3::new(0.0, 6.0, 0.0);
    let cam = VfxCamera {
        eye,
        target: look,
        up: Vec3::Y,
        fov_y: 0.9,
        near: 0.1,
        far: 250.0,
    };
    let ground = ground_mesh(80.0);
    let mat = LabMaterial {
        base_color: [0.35, 0.35, 0.32, 1.0],
        roughness: 0.9,
        ..LabMaterial::EMPTY
    };
    let post = PostSettings {
        enabled: true,
        bloom: true,
        bloom_mips: 5,
        auto_exposure: true,
        fxaa: false,
        taa: false,
        ..PostSettings::default()
    };

    let dt = 1.0 / 60.0;
    let mut cpu_ms_sum = 0.0f64;
    let mut render_ms_sum = 0.0f64;
    const WARMUP: u32 = 4;
    const MEASURED: u32 = 20;

    for f in 0..(WARMUP + MEASURED) {
        let pos = Vec3::new(-40.0 + 150.0 * dt * f as f32, 25.0 - 15.0 * dt * f as f32, -10.0);
        let t_cpu = Instant::now();
        if let Some(inst) = scene.instance_mut(trail_id) {
            inst.set_transform(pos, Vec3::new(150.0, -15.0, 0.0), dt);
        }
        if let Some(inst) = scene.instance_mut(haze_id) {
            inst.set_transform(pos, Vec3::new(150.0, -15.0, 0.0), dt);
        }
        flashes.step(&mut scene, &mut flash_exp, &cam, dt);
        rings.step(&mut scene, dt);
        sites.step(&mut scene, &mut fire_lights, eye, dt);
        scene.update(dt, &LodInput { camera_pos: eye }, 4096);
        {
            let mut locked = gpu.lock().expect("vfx gpu");
            scene.upload(&mut locked);
        }
        let cpu_ms = t_cpu.elapsed().as_secs_f64() * 1000.0;

        let t_render = Instant::now();
        let frame_scene = FrameScene {
            width: 320,
            height: 180,
            eye: eye.to_array(),
            target: look.to_array(),
            fov_y: cam.fov_y,
            near: cam.near,
            far: cam.far,
            depth_prepass: true,
            directional_shadows: false,
            ibl: false,
            exposure_ev: 13.0,
            ambient_lux: 10_000.0,
            double_sided: false,
            post: Some(&post),
            fog: FogSettings::default(),
            directional: DirectionalLightUniform::new([0.3, -1.0, 0.2], [1.0, 0.98, 0.94], 60_000.0),
            local_lights: &[],
            quality: FrameQuality::LAB,
            meshes: vec![FrameMesh {
                is_static: false,
                mesh_key: 1,
                material_key: 1,
                object_key: 1,
                vertices: &ground,
                indices: &QUAD_INDICES,
                material: &mat,
                model: regia_core::glam::Mat4::IDENTITY.to_cols_array_2d(),
                joints: &[],
                receiver_layer: 0,
                shadow: regia_render::ShadowCast::All,
                uv1: &[],
                lod_dither: 0.0,
            }],
        };
        let out = renderer
            .render_offscreen(&device, &frame_scene)
            .expect("combined frame");
        assert_eq!(out.pixels.len(), (320 * 180 * 4) as usize);
        let render_ms = t_render.elapsed().as_secs_f64() * 1000.0;

        if f >= WARMUP {
            cpu_ms_sum += cpu_ms;
            render_ms_sum += render_ms;
        }
    }

    let avg_cpu = cpu_ms_sum / f64::from(MEASURED);
    let avg_render = render_ms_sum / f64::from(MEASURED);
    let live = scene.estimated_live();
    eprintln!(
        "IMPACT_VFX_COST adapter={} res=320x180 live_particles={live} cpu_ms={avg_cpu:.3} render_ms={avg_render:.3} total_ms={:.3}",
        device.adapter.get_info().name,
        avg_cpu + avg_render
    );
}

/// Effects that come and go all session (impacts, fire sites, haze on short-lived entities) share one definition per
/// distinct setup, so the library and the curve tables stay the size of the setups in use.
#[test]
fn repeated_impact_effects_do_not_grow_the_library() {
    let mut app = App::new();
    app.add_plugins((regia_vfx::VfxPlugin, DebrisPlugin));
    app.insert_resource(VfxScene::new(regia_vfx::scene::VfxLibrary::new()));
    app.update();
    let defs = |app: &App| app.world().resource::<VfxScene>().library().defs().len();
    let round = |app: &mut App, seed: u64| {
        let handle = spawn_impact_effect_set(
            app.world_mut(),
            &ImpactEffectSetSpec {
                ejecta: Some(ImpactEjectaSpec {
                    seed,
                    ..ImpactEjectaSpec::default()
                }),
                persistent_fire: Some(PersistentFireSiteSpec {
                    seed,
                    ..PersistentFireSiteSpec::default()
                }),
                ..ImpactEffectSetSpec::default()
            },
        );
        assert!(handle.ejecta_instance_id.is_some());
        let world = app.world_mut();
        let haze = AttachedHeatHaze::default();
        let alone = world.spawn((Transform::default(), haze.clone())).id();
        let carried = world
            .spawn((
                Transform::default(),
                AttachedEmitter {
                    heat_haze: Some(haze),
                    ..AttachedEmitter::default()
                },
            ))
            .id();
        app.update();
        let world = app.world_mut();
        world.despawn(alone);
        world.despawn(carried);
        world.resource_scope(|world, mut sites: Mut<PersistentFireSites>| {
            let mut scene = world.resource_mut::<VfxScene>();
            assert!(sites.remove(&mut scene, handle.fire_site_id.expect("a site")));
        });
        app.update();
    };
    round(&mut app, 1);
    let first = defs(&app);
    for seed in 2..12 {
        round(&mut app, seed);
    }
    assert_eq!(defs(&app), first);
    // A different setup is its own definition.
    let mut scene = VfxScene::new(regia_vfx::scene::VfxLibrary::new());
    let (mut sites, mut lights) = (PersistentFireSites::default(), FireLights::default());
    for budget in [240, 480, 240] {
        let spec = PersistentFireSiteSpec {
            particle_budget: budget,
            ..PersistentFireSiteSpec::default()
        };
        sites.spawn(&mut scene, &mut lights, spec);
    }
    assert_eq!(scene.library().defs().len(), 2);
}
