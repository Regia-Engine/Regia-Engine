// SPDX-License-Identifier: MPL-2.0
//! Headless steady-play resource-churn repro and 1080p min-spec GPU pass timing harness.

use std::sync::Arc;

use regia_core::glam::{Mat4, Vec3};
use regia_render::{
    ALPHA_BLEND, ALPHA_OPAQUE, DirectionalLightUniform, FogLook, FogOverlayHandle, FogSettings, FrameMesh,
    FrameQuality, FrameRenderer, FrameScene, FrameTarget, GraphCode, LabLocalLight, LabMaterial,
    LabPointLight, LabVertex, PipelineWarmQueue, PostSettings, QualityTier, RenderDevice, RenderProfile,
    RenderProfilePreset, RenderSettings, ShadowCast, SurfaceGraph, frame_path_counters,
};

/// Custom alpha-blended fog-like material graph used in the steady-play churn repro.
const FOG_GRAPH_WGSL: &str = r#"
fn material_surface(in: regia::pbr::surface::SurfaceInput) -> regia::pbr::surface::Surface {
    let fade = clamp(1.0 - length(in.uv - vec2<f32>(0.5, 0.5)) * 1.4, 0.0, 1.0);
    return regia::pbr::surface::Surface(
        vec3<f32>(0.65, 0.72, 0.80),
        0.45 * fade,
        0.0,
        0.95,
        in.world_normal,
        1.0,
        vec3<f32>(0.0),
        0.0,
    );
}
"#;

/// One GPU test at a time: concurrent headless device creation can live-lock a driver (ADR-1439).
fn gpu_lock() -> std::sync::MutexGuard<'static, ()> {
    static SERIAL_GPU: std::sync::Mutex<()> = std::sync::Mutex::new(());
    SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn make_target(device: &RenderDevice, width: u32, height: u32) -> wgpu::TextureView {
    device
        .device
        .create_texture(&wgpu::TextureDescriptor {
            label: Some("igpu churn target"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8UnormSrgb,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            view_formats: &[],
        })
        .create_view(&wgpu::TextureViewDescriptor::default())
}

fn fog_material(graph: Arc<SurfaceGraph>, double_sided: bool) -> LabMaterial {
    LabMaterial {
        base_color: [0.65, 0.72, 0.80, 0.45],
        alpha_mode: ALPHA_BLEND,
        double_sided,
        surface_graph: Some(graph),
        ..LabMaterial::default()
    }
}

struct BenchAssets {
    mesh_geos: Vec<(Vec<LabVertex>, Vec<u32>)>,
    ground_geo: (Vec<LabVertex>, Vec<u32>),
    fog_geo: (Vec<LabVertex>, Vec<u32>),
    materials: Vec<LabMaterial>,
    ground_mat: LabMaterial,
    fog_single: LabMaterial,
    fog_double: LabMaterial,
    lights: Vec<LabLocalLight>,
}

impl BenchAssets {
    fn new(unique_meshes: usize) -> Self {
        let mesh_geos: Vec<_> = (0..unique_meshes)
            .map(|i| {
                let s = 0.45 + (i % 5) as f32 * 0.12;
                regia_render::box_mesh([s, s * 1.4, s])
            })
            .collect();
        let ground_geo = regia_render::box_mesh([60.0, 0.25, 60.0]);
        let fog_geo = regia_render::box_mesh([2.4, 1.6, 0.05]);
        let materials: Vec<_> = (0..unique_meshes)
            .map(|i| LabMaterial {
                base_color: [
                    0.25 + (i % 4) as f32 * 0.18,
                    0.30 + ((i / 4) % 4) as f32 * 0.15,
                    0.35 + ((i / 16) % 4) as f32 * 0.15,
                    1.0,
                ],
                roughness: 0.35 + (i % 5) as f32 * 0.12,
                metallic: if i.is_multiple_of(4) { 0.7 } else { 0.05 },
                alpha_mode: ALPHA_OPAQUE,
                ..LabMaterial::default()
            })
            .collect();
        let ground_mat = LabMaterial {
            base_color: [0.32, 0.34, 0.30, 1.0],
            roughness: 0.85,
            ..LabMaterial::default()
        };
        let mut graph = SurfaceGraph::from_code(&GraphCode {
            surface: FOG_GRAPH_WGSL.into(),
            vertex: None,
            uv1: false,
        });
        graph.params[0][0] = 0.85;
        let graph = Arc::new(graph);
        let fog_single = fog_material(Arc::clone(&graph), false);
        let fog_double = fog_material(graph, true);
        let lights: Vec<_> = (0..8)
            .map(|i| {
                let a = i as f32 * std::f32::consts::TAU / 8.0;
                LabLocalLight::Point(LabPointLight {
                    position: [a.cos() * 14.0, 4.5, a.sin() * 14.0],
                    color: [1.0, 0.82 - (i % 3) as f32 * 0.12, 0.58 + (i % 2) as f32 * 0.2],
                    intensity: 4000.0,
                    radius: 18.0,
                    cast_shadows: true,
                    source_radius: None,
                })
            })
            .collect();
        Self {
            mesh_geos,
            ground_geo,
            fog_geo,
            materials,
            ground_mat,
            fog_single,
            fog_double,
            lights,
        }
    }

    fn build_scene<'a>(
        &'a self,
        width: u32,
        height: u32,
        frame_idx: u64,
        instances_per_mesh: usize,
        profile: &RenderProfile,
        post: Option<&'a PostSettings>,
    ) -> FrameScene<'a> {
        let angle = frame_idx as f32 * 0.04;
        let radius = 28.0;
        let eye = [angle.cos() * radius, 12.0, angle.sin() * radius];
        let mut meshes = Vec::with_capacity(self.mesh_geos.len() * instances_per_mesh + 18);
        meshes.push(FrameMesh {
            mesh_key: 0x1000,
            material_key: 0x2000,
            object_key: 0x3000,
            vertices: &self.ground_geo.0,
            indices: &self.ground_geo.1,
            material: &self.ground_mat,
            model: Mat4::from_translation(Vec3::new(0.0, -0.25, 0.0)).to_cols_array_2d(),
            joints: &[],
            receiver_layer: 0,
            shadow: ShadowCast::All,
            uv1: &[],
            is_static: true,
            lod_dither: 0.0,
        });
        for (m_idx, (verts, inds)) in self.mesh_geos.iter().enumerate() {
            for inst in 0..instances_per_mesh {
                let id = m_idx * instances_per_mesh + inst;
                let gx = (id % 28) as f32 * 1.4 - 19.0;
                let gz = (id / 28) as f32 * 1.4 - 19.0;
                // Rotate a small cohort of moving/spawn-despawned object keys each frame.
                let transient = inst == 0;
                let obj_key = if transient {
                    0x9000_0000 + frame_idx * 64 + m_idx as u64
                } else {
                    0x4000_0000 + id as u64
                };
                let y = if transient {
                    1.2 + ((frame_idx as f32 * 0.2 + m_idx as f32).sin()) * 0.35
                } else {
                    0.7
                };
                meshes.push(FrameMesh {
                    mesh_key: 0x1001 + m_idx as u64,
                    material_key: 0x2001 + m_idx as u64,
                    object_key: obj_key,
                    vertices: verts,
                    indices: inds,
                    material: &self.materials[m_idx],
                    model: Mat4::from_translation(Vec3::new(gx, y, gz)).to_cols_array_2d(),
                    joints: &[],
                    receiver_layer: 0,
                    shadow: ShadowCast::All,
                    uv1: &[],
                    is_static: !transient,
                    lod_dither: 0.0,
                });
            }
        }
        // Sixteen alpha-blended fog-like material graph volumes (single- and double-sided).
        for f in 0..16usize {
            let a = f as f32 * std::f32::consts::TAU / 16.0;
            let ds = f >= 8;
            meshes.push(FrameMesh {
                mesh_key: 0x1F00,
                material_key: if ds { 0x2F02 } else { 0x2F01 },
                object_key: 0x5000_0000 + f as u64,
                vertices: &self.fog_geo.0,
                indices: &self.fog_geo.1,
                material: if ds { &self.fog_double } else { &self.fog_single },
                model: (Mat4::from_translation(Vec3::new(a.cos() * 9.0, 2.0, a.sin() * 9.0))
                    * Mat4::from_rotation_y(-a))
                .to_cols_array_2d(),
                joints: &[],
                receiver_layer: 0,
                shadow: ShadowCast::Off,
                uv1: &[],
                is_static: false,
                lod_dither: 0.0,
            });
        }
        FrameScene {
            width,
            height,
            eye,
            target: [0.0, 1.5, 0.0],
            fov_y: 60.0_f32.to_radians(),
            near: 0.2,
            far: 200.0,
            depth_prepass: profile.depth_prepass,
            directional_shadows: true,
            ibl: true,
            exposure_ev: 0.0,
            ambient_lux: 250.0,
            double_sided: false,
            post,
            fog: FogSettings::default(),
            directional: DirectionalLightUniform {
                direction: Vec3::new(-0.4, -0.85, -0.35).normalize().to_array(),
                _pad_dir: 0,
                color: [1.0, 0.96, 0.88],
                illuminance: 80_000.0,
            },
            local_lights: &self.lights,
            quality: FrameQuality::from_profile(profile),
            meshes,
        }
    }
}

/// Steady-play churn repro: instanced scene (800 instances across 20 unique meshes), custom
/// alpha-blended fog material graph (single- and double-sided), active fog-of-war overlay with
/// dirty-row updates, moving camera, and per-frame spawn/despawn.
#[test]
fn steady_play_repro_bounds_pipeline_and_resource_churn() {
    let _gpu = gpu_lock();
    let device = RenderDevice::headless().expect("headless device");
    let queue = PipelineWarmQueue::new(1);
    queue.start(&device);

    let assets = BenchAssets::new(20);
    let settings = RenderSettings::from_profile(RenderProfilePreset::DesktopLow);
    let profile = &settings.profile;
    let post = Some(&settings.post);
    let target_view = make_target(&device, 640, 360);

    let mut renderer = FrameRenderer::new();
    let fog_overlay = FogOverlayHandle::default();
    fog_overlay.set_grid(64, 64, [-30.0, -30.0], [60.0, 60.0]);
    fog_overlay.set_look(FogLook::on());
    assert!(renderer.enable_fog_overlay(&fog_overlay));

    // Warm frames without the fog material graph to prime standard pipelines.
    let base_scene = {
        let mut s = assets.build_scene(640, 360, 0, 40, profile, post);
        s.meshes.retain(|m| m.material.surface_graph.is_none());
        s
    };
    for _ in 0..3u64 {
        let target = FrameTarget::full(&target_view, wgpu::TextureFormat::Rgba8UnormSrgb, 640, 360);
        renderer
            .render_into(&device, &base_scene, target)
            .expect("base warm frame");
        device.wait_idle().expect("wait idle");
    }

    // First appearance of the alpha-blended fog graph (single- and double-sided targets):
    // must compile only its needed blend pipeline (1 per target = 2 total), not 10+ per target.
    regia_render::trace_frame_path(true);
    let _ = regia_render::take_frame_path_events();
    let before_fog = frame_path_counters();
    let fog_scene = assets.build_scene(640, 360, 1, 40, profile, post);
    let target = FrameTarget::full(&target_view, wgpu::TextureFormat::Rgba8UnormSrgb, 640, 360);
    renderer
        .render_into(&device, &fog_scene, target)
        .expect("fog first frame");
    let fog_delta = frame_path_counters().since(before_fog);
    let fog_events = regia_render::take_frame_path_events();
    regia_render::trace_frame_path(false);
    let graph_pipe_labels: Vec<_> = fog_events
        .iter()
        .filter(|e| e.kind == regia_render::FramePathKind::Pipeline && e.label.starts_with("graph "))
        .map(|e| e.label.as_str())
        .collect();
    let gstats = renderer.material_graph_stats();
    eprintln!(
        "Q1 fog-graph first resolve: total_pipelines={} graph_pipelines={} ready={} failed={} labels={:?}",
        fog_delta.pipelines,
        graph_pipe_labels.len(),
        gstats.ready,
        gstats.failed,
        graph_pipe_labels
    );
    assert_eq!(gstats.failed, 0, "fog surface graph failed to compile");
    assert!(
        gstats.ready >= 2,
        "expected single- and double-sided fog graph sets ready"
    );

    // Let a few frames settle (staging ring + object pool + fog overlay initial texture).
    let row_data = vec![200u8; 64];
    for f in 2..12u64 {
        fog_overlay.write_rows((f as u32) % 64, 1, &row_data);
        let scene = assets.build_scene(640, 360, f, 40, profile, post);
        let target = FrameTarget::full(&target_view, wgpu::TextureFormat::Rgba8UnormSrgb, 640, 360);
        renderer
            .render_into(&device, &scene, target)
            .expect("settle frame");
        device.wait_idle().expect("wait idle");
    }

    // Measure 60 frames of steady play (moving camera, spawn/despawn, fog row updates).
    const STEADY_FRAMES: u64 = 60;
    let cache_before = renderer.cache_stats();
    regia_render::trace_frame_path(true);
    let _ = regia_render::take_frame_path_events();
    let before_steady = frame_path_counters();
    for f in 12..(12 + STEADY_FRAMES) {
        fog_overlay.write_rows((f as u32) % 64, 1, &row_data);
        let scene = assets.build_scene(640, 360, f, 40, profile, post);
        let target = FrameTarget::full(&target_view, wgpu::TextureFormat::Rgba8UnormSrgb, 640, 360);
        renderer
            .render_into(&device, &scene, target)
            .expect("steady frame");
        device.wait_idle().expect("wait idle");
    }
    let steady = frame_path_counters().since(before_steady);
    let steady_events = regia_render::take_frame_path_events();
    regia_render::trace_frame_path(false);
    let cache_after = renderer.cache_stats();
    queue.shutdown();

    let mut by_label = std::collections::BTreeMap::<String, usize>::new();
    for e in &steady_events {
        *by_label.entry(format!("{:?}:{}", e.kind, e.label)).or_insert(0) += 1;
    }
    eprintln!(
        "Q1 steady {STEADY_FRAMES} frames: pipelines={} bind_groups={} buffers={} textures={} mesh_uploads={} material_uploads={}",
        steady.pipelines,
        steady.bind_groups,
        steady.buffers,
        steady.textures,
        cache_after.mesh_uploads - cache_before.mesh_uploads,
        cache_after.material_uploads - cache_before.material_uploads,
    );
    if !by_label.is_empty() {
        eprintln!("Q1 steady events by label: {by_label:?}");
    }

    assert!(
        graph_pipe_labels.len() <= 2,
        "alpha-blended fog graph compiled {} pipelines across 2 targets (expected <= 2): {:?}",
        graph_pipe_labels.len(),
        graph_pipe_labels
    );
    assert_eq!(steady.pipelines, 0, "steady play created pipelines: {by_label:?}");
    assert_eq!(
        steady.bind_groups, 0,
        "steady play created bind groups: {by_label:?}"
    );
    assert_eq!(steady.buffers, 0, "steady play created buffers: {by_label:?}");
    assert_eq!(steady.textures, 0, "steady play created textures: {by_label:?}");
    assert_eq!(
        cache_after.mesh_uploads - cache_before.mesh_uploads,
        0,
        "steady play re-uploaded meshes"
    );
    assert_eq!(
        cache_after.material_uploads - cache_before.material_uploads,
        0,
        "steady play re-uploaded materials"
    );
}

/// Long-run spawn/despawn drift check: ephemeral `Arc<CpuMaterial>` instances whose owning entities
/// despawn must be reaped well before the 256-frame full eviction sweep, keeping resident
/// materials bounded instead of growing monotonically over time.
#[test]
fn ephemeral_materials_stay_bounded_over_long_spawn_despawn_run() {
    use regia_app::prelude::*;
    use regia_render::{Camera, CpuMaterial, CpuMesh, ExtractedFrame, MeshRenderer, extract_frame};
    use regia_scene::Transform;
    use regia_scene::propagate::propagate_transforms;

    let _gpu = gpu_lock();
    let device = RenderDevice::headless().expect("headless device");
    let target_view = make_target(&device, 128, 128);
    let mut world = World::new();
    world.init_resource::<ExtractedFrame>();
    world.spawn((Camera::default(), Transform::IDENTITY));

    let (vertices, indices) = regia_render::box_mesh([0.2; 3]);
    let shared_mesh = Arc::new(CpuMesh { vertices, indices });
    let mut renderer = FrameRenderer::new();

    // 128 frames (< EVICT_SWEEP_EVERY = 256), spawning and despawning 2 fresh CpuMaterials/frame.
    let mut peak_resident = 0usize;
    for frame in 0..128u32 {
        let mut spawned = Vec::with_capacity(2);
        for slot in 0..2u32 {
            let mat = Arc::new(CpuMaterial {
                base_color: [((frame + slot) % 17) as f32 / 17.0, 0.4, 0.6, 1.0],
                ..CpuMaterial::default()
            });
            let entity = world
                .spawn((
                    MeshRenderer::new(Arc::clone(&shared_mesh), mat),
                    Transform::from_translation(Vec3::new(slot as f32 * 0.5 - 0.25, 0.0, -3.0)),
                ))
                .id();
            spawned.push(entity);
        }
        propagate_transforms(&mut world);
        world.run_system_cached(extract_frame).expect("extract");
        let mut scene = world.resource::<ExtractedFrame>().frame_scene(0, 128, 128);
        scene.quality = FrameQuality::LAB;
        scene.post = None;
        scene.directional_shadows = false;
        let target = FrameTarget::full(&target_view, wgpu::TextureFormat::Rgba8UnormSrgb, 128, 128);
        renderer
            .render_into(&device, &scene, target)
            .expect("spawn/despawn frame");
        peak_resident = peak_resident.max(renderer.cache_sizes().1);
        for entity in spawned {
            world.despawn(entity);
        }
    }
    let final_resident = renderer.cache_sizes().1;
    eprintln!(
        "Q2 128-frame ephemeral material churn: peak_resident={peak_resident} final_resident={final_resident} evicted={}",
        renderer.cache_stats().materials_evicted
    );
    // Without mid-sweep reaping, all 256 ephemeral materials remain resident until frame 256.
    assert!(
        peak_resident <= 80,
        "ephemeral materials accumulated unboundedly between sweeps: peak={peak_resident}"
    );
    assert!(
        final_resident <= 2,
        "dead materials were not reaped on frame 128: final={final_resident}"
    );
}

/// Regression for post-warmup / match-start pipeline compilation hitches:
/// 1. Adopting a boot-warmed renderer must transfer GPU-driven cull/shadow/depth/color pipelines
///    so the first instanced match draw compiles zero pipelines on the frame thread.
/// 2. Pre-warming a match scene via `ExtractedFrame::pipeline_warm_proxy` (as integrated GPUs do
///    without bulk mesh uploads) and pre-warming `FogOverlayPass` must leave zero pipelines to
///    compile when the match begins and fog-of-war turns on.
#[test]
fn match_start_after_loading_warm_creates_zero_pipelines() {
    use regia_app::prelude::*;
    use regia_core::glam::{EulerRot, Quat};
    use regia_render::{
        ALPHA_MASK, Camera, CpuMaterial, CpuMesh, DirectionalLight, ExtractedFrame, FramePathKind,
        MeshRenderer, PointLight, extract_frame, take_frame_path_events, trace_frame_path,
    };
    use regia_scene::Transform;
    use regia_scene::propagate::propagate_transforms;

    let _gpu = gpu_lock();
    let device = RenderDevice::headless().expect("headless device");
    let format = wgpu::TextureFormat::Rgba8UnormSrgb;
    let mut low = RenderSettings::default();
    QualityTier::Low.apply(&mut low);

    // Part A: boot warm -> adopt into fresh runtime renderer -> adopting transfers GPU-driven
    // cull/shadow/depth/color pipelines so the first match draw compiles zero pipelines.
    let boot_frame = regia_render::pipeline_warm::boot_warm_frame(&low, None);
    let mut boot_warmed = FrameRenderer::new();
    boot_warmed
        .warm_extracted(&device, &boot_frame, format, false)
        .expect("boot warm");
    let mut adopted = FrameRenderer::new();
    assert!(
        adopted.adopt_warm_pipelines(&mut boot_warmed),
        "adopt_warm_pipelines must transfer warmed state"
    );

    let target_view = make_target(&device, 320, 180);
    // First draw after adopting the boot warm must compile zero pipelines (culler compute,
    // shadow, depth and forward pipelines all transferred).
    let before_boot_draw = frame_path_counters();
    trace_frame_path(true);
    let _ = take_frame_path_events();
    let boot_scene = boot_frame.frame_scene(0, 320, 180);
    adopted
        .render_into(
            &device,
            &boot_scene,
            FrameTarget::full(&target_view, format, 320, 180),
        )
        .expect("first draw after boot-warm adoption");
    let boot_events = take_frame_path_events();
    trace_frame_path(false);
    let boot_delta = frame_path_counters().since(before_boot_draw);
    let boot_pipe_labels: Vec<String> = boot_events
        .into_iter()
        .filter(|e| e.kind == FramePathKind::Pipeline)
        .map(|e| e.label)
        .collect();
    eprintln!(
        "First draw after adopt_warm_pipelines: pipelines={} labels={boot_pipe_labels:?}",
        boot_delta.pipelines
    );
    assert_eq!(
        boot_delta.pipelines, 0,
        "adopt_warm_pipelines left pipelines uncompiled on first draw: {boot_pipe_labels:?}"
    );
    let mut world = World::new();
    let (vertices, indices) = regia_render::box_mesh([0.5; 3]);
    let mesh = Arc::new(CpuMesh { vertices, indices });
    let opaque_mat = Arc::new(CpuMaterial {
        base_color: [0.65, 0.55, 0.42, 1.0],
        roughness: 0.85,
        ..CpuMaterial::default()
    });
    let masked_mat = Arc::new(CpuMaterial {
        base_color: [0.35, 0.55, 0.25, 1.0],
        alpha_mode: ALPHA_MASK,
        alpha_cutoff: 0.5,
        double_sided: true,
        ..CpuMaterial::default()
    });
    let blended_mat = Arc::new(CpuMaterial {
        base_color: [0.25, 0.4, 0.7, 0.45],
        alpha_mode: ALPHA_BLEND,
        ..CpuMaterial::default()
    });
    let fog_graph = Arc::new(SurfaceGraph::from_code(&GraphCode {
        surface: FOG_GRAPH_WGSL.into(),
        vertex: None,
        uv1: false,
    }));
    let fog_mat = Arc::new(CpuMaterial {
        base_color: [0.2, 0.25, 0.35, 0.55],
        alpha_mode: ALPHA_BLEND,
        double_sided: true,
        surface_graph: Some(fog_graph),
        ..CpuMaterial::default()
    });

    world.spawn((
        Camera::default(),
        Transform::from_translation(Vec3::new(0.0, 2.0, 10.0)),
    ));
    world.spawn((
        DirectionalLight {
            illuminance: 80_000.0,
            cast_shadows: true,
            ..DirectionalLight::default()
        },
        Transform::from_rotation(Quat::from_euler(EulerRot::YXZ, 0.6, -0.7, 0.0)),
    ));
    world.spawn((
        PointLight {
            intensity: 1500.0,
            radius: 20.0,
            ..PointLight::default()
        },
        Transform::from_translation(Vec3::new(2.0, 3.0, 1.0)),
    ));
    world.insert_resource(low.clone());
    world.insert_resource(ExtractedFrame::default());
    for i in 0..16u32 {
        let mat = match i % 4 {
            0 => Arc::clone(&opaque_mat),
            1 => Arc::clone(&masked_mat),
            2 => Arc::clone(&blended_mat),
            _ => Arc::clone(&fog_mat),
        };
        world.spawn((
            MeshRenderer::new(Arc::clone(&mesh), mat),
            Transform::from_translation(Vec3::new(
                (i % 4) as f32 * 2.0 - 3.0,
                0.5,
                -((i / 4) as f32) * 2.0,
            )),
        ));
    }
    propagate_transforms(&mut world);
    world
        .run_system_cached(extract_frame)
        .expect("extract match frame");
    let match_frame = world.resource::<ExtractedFrame>().clone();

    // Register FogOverlayPass disabled during loading (typical startup order), then run
    // the integrated-GPU pipeline-only proxy warm during loading.
    let fog_overlay = FogOverlayHandle::default();
    fog_overlay.set_look(FogLook {
        enabled: false,
        ..FogLook::on()
    });
    adopted.enable_fog_overlay(&fog_overlay);
    let proxy = match_frame.pipeline_warm_proxy();
    assert!(
        proxy.meshes.len() <= 4,
        "proxy must collapse 16 instances to unique signatures (got {})",
        proxy.meshes.len()
    );
    adopted
        .warm_extracted_at(&device, &proxy, format, false, Some((320, 180)))
        .expect("loading pipeline-only warm");
    adopted.settle_material_graphs();

    // Match starts: enable fog-of-war overlay and render full match frames on the frame thread.
    fog_overlay.set_grid(32, 32, [-16.0, -16.0], [32.0, 32.0]);
    fog_overlay.set_look(FogLook::on());

    let before = frame_path_counters();
    trace_frame_path(true);
    let _ = take_frame_path_events();
    for frame in 0..5u32 {
        let mut row = [128u8; 32];
        row[(frame as usize) % 32] = 255;
        fog_overlay.write_rows(frame % 32, 1, &row);
        let scene = match_frame.frame_scene(0, 320, 180);
        let target = FrameTarget::full(&target_view, format, 320, 180);
        adopted.render_into(&device, &scene, target).expect("match frame");
    }
    let events = take_frame_path_events();
    trace_frame_path(false);
    let delta = frame_path_counters().since(before);
    let pipe_labels: Vec<String> = events
        .into_iter()
        .filter(|e| e.kind == FramePathKind::Pipeline)
        .map(|e| e.label)
        .collect();
    eprintln!(
        "Match start after loading warm: pipelines={} labels={pipe_labels:?}",
        delta.pipelines
    );
    assert_eq!(
        delta.pipelines, 0,
        "pipelines compiled on frame thread after loading warm: {pipe_labels:?}"
    );
}

fn percentile(sorted: &[f32], p: f32) -> f32 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((sorted.len() - 1) as f32 * p).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

/// Measures per-pass GPU timings at 1920x1080 across High, Low, and VeryLow presets.
/// Run on the build machines GPU with:
/// `cargo test -p regia_render --test igpu_churn minspec_1080p_gpu_pass_timings -- --ignored --nocapture`
#[test]
#[ignore = "GPU benchmark for 1080p per-pass timing measurements"]
fn minspec_1080p_gpu_pass_timings() {
    const WIDTH: u32 = 1920;
    const HEIGHT: u32 = 1080;
    const WARM_FRAMES: u64 = 15;
    const MEASURE_FRAMES: u64 = 60;

    let _gpu = gpu_lock();
    let device = RenderDevice::headless().expect("headless device");
    let info = device.adapter.get_info();
    eprintln!(
        "=== 1080p GPU Pass Benchmark: {} ({:?}, {:?}) at {}x{} ===",
        info.name, info.device_type, info.backend, WIDTH, HEIGHT
    );

    let assets = BenchAssets::new(20);
    let target_view = make_target(&device, WIDTH, HEIGHT);

    for (label, tier) in [
        ("DesktopHigh", QualityTier::High),
        ("DesktopLow", QualityTier::Low),
        ("VeryLow", QualityTier::VeryLow),
    ] {
        let mut settings = RenderSettings::default();
        tier.apply(&mut settings);
        let profile = &settings.profile;
        let post = Some(&settings.post);
        let (iw, ih) = profile.scaled_extent(WIDTH, HEIGHT);

        let mut renderer = FrameRenderer::new();
        renderer.set_gpu_timing(&device, true);

        for f in 0..WARM_FRAMES {
            let scene = assets.build_scene(WIDTH, HEIGHT, f, 40, profile, post);
            let target = FrameTarget::full(&target_view, wgpu::TextureFormat::Rgba8UnormSrgb, WIDTH, HEIGHT);
            renderer.render_into(&device, &scene, target).expect("warm frame");
            device.wait_idle().expect("wait idle");
        }

        let mut frame_ms = Vec::new();
        let mut scene_ms = Vec::new();
        let mut sums = [0.0f64; 14];
        let mut count = 0u64;
        let mut last_sample = 0u64;

        for f in WARM_FRAMES..(WARM_FRAMES + MEASURE_FRAMES) {
            let scene = assets.build_scene(WIDTH, HEIGHT, f, 40, profile, post);
            let target = FrameTarget::full(&target_view, wgpu::TextureFormat::Rgba8UnormSrgb, WIDTH, HEIGHT);
            renderer
                .render_into(&device, &scene, target)
                .expect("measure frame");
            device.wait_idle().expect("wait idle");
            let t = renderer.gpu_timings();
            if t.sample_id != 0 && t.sample_id != last_sample && t.frame_ms > 0.0 {
                last_sample = t.sample_id;
                frame_ms.push(t.frame_ms);
                scene_ms.push(t.scene_ms);
                let vals = [
                    t.shadows_ms,
                    t.clusters_ms,
                    t.prepass_ms,
                    t.cull_ms,
                    t.ssao_ms,
                    t.contact_shadows_ms,
                    t.forward_ms,
                    t.forward_glass_ms,
                    t.ssgi_ms,
                    t.ssr_ms,
                    t.atmosphere_ms,
                    t.fog_ms,
                    t.taau_ms,
                    t.post_ms,
                ];
                for (s, v) in sums.iter_mut().zip(vals) {
                    *s += f64::from(v);
                }
                count += 1;
            }
        }

        frame_ms.sort_by(f32::total_cmp);
        scene_ms.sort_by(f32::total_cmp);
        let mean = |s: f64| if count > 0 { s / count as f64 } else { 0.0 };
        let f_mean = if frame_ms.is_empty() {
            0.0
        } else {
            frame_ms.iter().copied().sum::<f32>() / frame_ms.len() as f32
        };
        let names = [
            "shadows",
            "clusters",
            "prepass",
            "cull",
            "ssao",
            "contact_shadows",
            "forward",
            "forward_glass",
            "ssgi",
            "ssr",
            "atmosphere",
            "fog",
            "taau",
            "post",
        ];
        eprintln!(
            "\n[{label}] output={WIDTH}x{HEIGHT} internal={iw}x{ih} scale={:.3} upscaler={:?} hdr={:?} csm={}x{} local_atlas={}({}) ssao={:?} contact={} bloom={} auto_exp={} fwd_lite={:?}",
            profile.render_scale,
            profile.spatial_upscaler,
            profile.hdr_target,
            profile.csm_cascade_count,
            profile.csm_resolution,
            profile.local_shadow_atlas_size,
            profile.local_shadow_max_lights,
            profile.ssao,
            profile.contact_shadows,
            profile.bloom,
            profile.auto_exposure,
            profile.forward_lite,
        );
        eprintln!(
            "  samples={count} frame_ms: mean={f_mean:.3} p50={:.3} p95={:.3} | scene_ms p50={:.3}",
            percentile(&frame_ms, 0.50),
            percentile(&frame_ms, 0.95),
            percentile(&scene_ms, 0.50),
        );
        let mut ranked: Vec<_> = names
            .iter()
            .zip(sums.iter())
            .map(|(n, s)| (*n, mean(*s)))
            .collect();
        ranked.sort_by(|a, b| b.1.total_cmp(&a.1));
        for (n, ms) in ranked {
            if ms > 0.0005 {
                eprintln!("    {n:<16} {ms:.3} ms");
            }
        }
    }
}
