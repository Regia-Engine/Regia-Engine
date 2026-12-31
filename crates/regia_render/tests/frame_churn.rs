// SPDX-License-Identifier: MPL-2.0
//! Render work under fixed-rate mesh churn. The timing run is opt-in and has no time threshold.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Instant;

use regia_app::prelude::*;
use regia_core::math::Vec3;
use regia_render::{
    Camera, CpuMesh, ExtractedFrame, ExtractedRenderOverrides, FrameQuality, FrameRenderer, FrameTarget,
    MeshRenderer, RenderDevice, RenderOverride, ViewVisibilityStats, extract_frame, extract_render_overrides,
    frame_path_counters, update_view_visibility,
};
use regia_scene::Transform;
use regia_scene::components::Visibility;
use regia_scene::propagate::{PropagationMode, propagate_transforms};
use regia_test_utils::alloc_counter::{self, CountingAlloc};

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc::new();

/// One GPU user at a time in this binary: each test opens its own device (ADR-1439).
static SERIAL_GPU: std::sync::Mutex<()> = std::sync::Mutex::new(());

const PER_FRAME: usize = 2;
const LIFE: usize = 600;
const LIVE: usize = PER_FRAME * LIFE;

struct Effects {
    world: World,
    mesh: MeshRenderer,
    active: VecDeque<Entity>,
    tick: usize,
    hidden: usize,
}

impl Effects {
    fn new() -> Self {
        let mut world = World::new();
        world.init_resource::<ExtractedFrame>();
        world.init_resource::<ExtractedRenderOverrides>();
        world.init_resource::<ViewVisibilityStats>();
        world.spawn((Camera::default(), Transform::IDENTITY));
        let (vertices, indices) = regia_render::box_mesh([0.012; 3]);
        Self {
            world,
            mesh: MeshRenderer::new(Arc::new(CpuMesh { vertices, indices }), Arc::default()),
            active: VecDeque::with_capacity(LIVE),
            tick: 0,
            hidden: 0,
        }
    }

    fn step(&mut self, retain: bool) {
        for i in 0..PER_FRAME {
            if self.active.len() == LIVE {
                let old = self.active.pop_front().expect("full cohort");
                if retain && i == 0 {
                    self.world.entity_mut(old).insert(Visibility::Hidden);
                    self.hidden += 1;
                } else {
                    self.world.despawn(old);
                }
            }
            let n = self.tick * PER_FRAME + i;
            let pos = Vec3::new(
                (n % 40) as f32 * 0.04 - 0.8,
                (n / 40 % 30) as f32 * 0.04 - 0.6,
                -4.0 - (n % 17) as f32 * 0.1,
            );
            let entity = self
                .world
                .spawn((
                    self.mesh.clone(),
                    Transform::from_translation(pos),
                    RenderOverride::ghost(0.5),
                ))
                .id();
            self.active.push_back(entity);
        }
        self.tick += 1;
    }

    fn extract(&mut self) {
        propagate_transforms(&mut self.world);
        self.world.run_system_cached(extract_frame).expect("extract");
        self.world
            .run_system_cached(extract_render_overrides)
            .expect("overrides");
        self.world
            .run_system_cached(update_view_visibility)
            .expect("visibility");
    }

    fn check(&self) {
        let stats = self.world.resource::<ViewVisibilityStats>();
        assert_eq!(stats.visible, LIVE);
        assert_eq!(stats.entities, LIVE + self.hidden);
        assert_eq!(self.world.resource::<ExtractedFrame>().meshes.len(), LIVE);
        assert_eq!(self.world.resource::<ExtractedRenderOverrides>().keys.len(), LIVE);
    }
}

#[test]
fn hidden_overrides_do_not_allocate_frame_sized_scratch() {
    let mut effects = Effects::new();
    for _ in 0..LIFE * 10 {
        effects.step(true);
    }
    effects.extract();
    effects.check();
    let world = &mut effects.world;
    let mut system = IntoSystem::into_system(extract_render_overrides);
    let _ = system.initialize(world);
    system.run((), world).expect("warm override table");
    let ((), cost) = alloc_counter::measure(|| system.run((), world).expect("steady frame"));
    assert_eq!(cost.bytes, 0, "steady override extraction: {cost:?}");
    let meshes = &world.resource::<ExtractedFrame>().meshes;
    let (keys, cost) = alloc_counter::measure(|| ExtractedRenderOverrides::from_world(world, meshes));
    assert_eq!(keys.keys.len(), LIVE);
    assert!(
        cost.bytes <= (LIVE * size_of::<(u64, RenderOverride)>() * 2) as u64,
        "shared world: {cost:?}"
    );
}

#[test]
fn override_extraction_releases_a_burst_when_the_scene_empties() {
    let mut effects = Effects::new();
    for _ in 0..LIFE {
        effects.step(false);
    }
    effects.extract();
    effects.check();
    for entity in effects.active.drain(..) {
        effects.world.despawn(entity);
    }
    effects.extract();
    let world = &mut effects.world;
    // The empty fast path still needs to release large output and scratch tables.
    for _ in 0..256 {
        world
            .run_system_cached(extract_render_overrides)
            .expect("idle extraction");
    }
    let keys = &world.resource::<ExtractedRenderOverrides>().keys;
    assert!(keys.is_empty());
    assert!(keys.capacity() <= 256, "retained {} entries", keys.capacity());
    effects.step(false);
    effects.extract();
    assert_eq!(
        effects.world.resource::<ExtractedRenderOverrides>().keys.len(),
        PER_FRAME
    );
}

fn target(device: &RenderDevice) -> wgpu::TextureView {
    device
        .device
        .create_texture(&wgpu::TextureDescriptor {
            label: Some("mesh churn"),
            size: wgpu::Extent3d {
                width: 64,
                height: 64,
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

fn scene<'a>(world: &'a World, renderer: &mut FrameRenderer) -> regia_render::FrameScene<'a> {
    let mut scene = world.resource::<ExtractedFrame>().frame_scene(0, 64, 64);
    scene.quality = FrameQuality::LAB;
    scene.post = None;
    scene.directional_shadows = false;
    renderer.set_render_overrides(world.resource::<ExtractedRenderOverrides>().keys.iter().copied());
    scene
}

fn draw(world: &World, renderer: &mut FrameRenderer, device: &RenderDevice, view: &wgpu::TextureView) {
    let scene = scene(world, renderer);
    let target = FrameTarget::full(view, wgpu::TextureFormat::Rgba8UnormSrgb, 64, 64);
    renderer
        .render_into(device, &scene, target)
        .expect("offscreen draw");
}

#[test]
fn replacing_the_whole_blended_cohort_reuses_object_storage() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = RenderDevice::headless().expect("headless device");
    let target = target(&device);
    let mut effects = Effects::new();
    let mut renderer = FrameRenderer::new();
    let mut fresh_bytes = None;
    for frame in 0..20 {
        for _ in 0..16 {
            effects.step(false);
        }
        while effects.active.len() > 32 {
            effects
                .world
                .despawn(effects.active.pop_front().expect("old object"));
        }
        effects.extract();
        regia_render::trace_frame_path(true);
        draw(&effects.world, &mut renderer, &device, &target);
        let events = regia_render::take_frame_path_events();
        regia_render::trace_frame_path(false);
        assert_eq!(renderer.draw_stats().drawn, 32);
        assert_eq!(renderer.draw_integrity().objects_rebuilt, 0);
        assert_eq!(renderer.draw_integrity().skipped_draws, 0);
        let bytes = renderer.upload_cpu_counters().uniform_bytes;
        assert!(bytes > 0, "new keys need an upload");
        assert_eq!(bytes, *fresh_bytes.get_or_insert(bytes));
        if frame >= 8 {
            let creates = events
                .iter()
                .filter(|event| matches!(event.label.as_str(), "object uniform" | "object bg"))
                .count();
            assert_eq!(creates, 0, "frame {frame} made fresh object storage");
            assert!(
                renderer.cache_sizes().2 <= 32 * 4,
                "stale object keys on frame {frame}"
            );
        }
        device.wait_idle().expect("complete frame");
    }
    draw(&effects.world, &mut renderer, &device, &target);
    assert_eq!(renderer.upload_cpu_counters().uniform_bytes, 0);
    for entity in effects.active.drain(..) {
        effects.world.despawn(entity);
    }
    for _ in 0..3 {
        effects.extract();
        draw(&effects.world, &mut renderer, &device, &target);
    }
    assert_eq!(renderer.cache_sizes().2, 0, "idle pool must empty");
}

#[test]
fn texture_only_churn_reclaims_objects_without_a_main_frame_clock() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = RenderDevice::headless().expect("headless device");
    let mut effects = Effects::new();
    let mut renderer = FrameRenderer::new();
    let settings = regia_render::TextureViewSettings::default();
    for pass in 0..33 {
        for entity in effects.active.drain(..) {
            effects.world.despawn(entity);
        }
        if pass < 24 {
            effects.step(false);
        }
        effects.extract();
        let scene = scene(&effects.world, &mut renderer);
        renderer
            .render_texture_view(&device, 7, scene, &settings)
            .expect("texture view");
        if pass < 24 {
            let slots = renderer.cache_sizes().2;
            // Current and eight preceding views plus at most one cohort of spares.
            assert!(
                (PER_FRAME..=10 * PER_FRAME).contains(&slots),
                "pass {pass}: {slots}"
            );
        }
    }
    assert_eq!(renderer.cache_sizes().2, 0);
    device.wait_idle().expect("complete views");
}

#[test]
fn zero_coverage_retires_only_ordinary_straight_alpha_draws() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = RenderDevice::headless().expect("headless device");
    let target = target(&device);
    let mut effects = Effects::new();
    let mut renderer = FrameRenderer::new();
    for _ in 0..16 {
        effects.step(false);
    }
    for &entity in &effects.active {
        effects
            .world
            .entity_mut(entity)
            .insert(RenderOverride::ghost(0.0));
    }
    effects.extract();
    draw(&effects.world, &mut renderer, &device, &target);
    assert_eq!(renderer.draw_stats().drawn, 0);
    assert_eq!(renderer.cache_sizes().2, 0);
    // Purely additive light and transmission can survive zero coverage.
    for (i, alpha_mode) in [
        regia_render::ALPHA_ADDITIVE,
        regia_render::ALPHA_PREMULTIPLIED,
        regia_render::ALPHA_BLEND,
    ]
    .into_iter()
    .enumerate()
    {
        let mut mesh = effects.mesh.clone();
        mesh.material = Arc::new(regia_render::CpuMaterial {
            alpha_mode,
            transmission: if i == 2 { 0.5 } else { 0.0 },
            ..Default::default()
        });
        effects.world.entity_mut(effects.active[i]).insert(mesh);
    }
    effects
        .world
        .entity_mut(effects.active[3])
        .insert(RenderOverride::ghost(0.25));
    effects.extract();
    draw(&effects.world, &mut renderer, &device, &target);
    assert_eq!(renderer.draw_stats().drawn, 4);
    assert_eq!(renderer.draw_integrity().skipped_draws, 0);
}

#[test]
fn dead_registered_materials_release_at_sweep_while_pins_and_live_owners_survive() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = RenderDevice::headless().expect("headless device");
    let target = target(&device);
    let mut effects = Effects::new();
    let mut renderer = FrameRenderer::new();
    effects.step(false);
    let pinned = Arc::new(regia_render::CpuMaterial::default());
    let pin_key = regia_render::shading_model::material_key(&pinned);
    renderer.pin_keys([pin_key]);
    effects
        .world
        .get_mut::<MeshRenderer>(effects.active[0])
        .expect("pinned")
        .material = pinned;
    for _ in 0..8 {
        effects.mesh.material = Arc::default();
        effects.step(false);
    }
    effects.extract();
    draw(&effects.world, &mut renderer, &device, &target);
    assert_eq!(renderer.cache_sizes().1, 10);
    for entity in effects.active.drain(..) {
        effects.world.despawn(entity);
    }
    effects.step(false);
    effects.extract();
    renderer.trim_memory();
    draw(&effects.world, &mut renderer, &device, &target);
    assert_eq!(renderer.cache_sizes().1, 2);
    renderer.unpin_keys([pin_key]);
    renderer.trim_memory();
    draw(&effects.world, &mut renderer, &device, &target);
    assert_eq!(renderer.cache_sizes().1, 1);
    assert_eq!(renderer.cache_stats().material_uploads, 10);
}

// Listen only to the four stage markers. Retain no events or per-object history.
const STAGES: [&str; 4] = [
    "prepare_draws",
    "allocate_object_binding",
    "upload_object_uniforms",
    "queue_sort_draws",
];
#[derive(Default)]
struct Timers {
    starts: [Option<Instant>; 4],
    ms: [f64; 4],
    seen: [bool; 4],
}

#[derive(Default, Clone)]
struct Stages(Arc<std::sync::Mutex<Timers>>);

impl tracing::Subscriber for Stages {
    fn enabled(&self, meta: &tracing::Metadata<'_>) -> bool {
        STAGES.contains(&meta.name())
    }

    fn new_span(&self, span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        let stage = STAGES
            .iter()
            .position(|&name| name == span.metadata().name())
            .expect("enabled span");
        tracing::span::Id::from_u64(1 + stage as u64)
    }

    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, _: &tracing::Event<'_>) {}

    fn enter(&self, id: &tracing::span::Id) {
        self.0.lock().expect("timers").starts[id.into_u64() as usize - 1] = Some(Instant::now());
    }

    fn exit(&self, id: &tracing::span::Id) {
        let mut timers = self.0.lock().expect("timers");
        let index = id.into_u64() as usize - 1;
        let start = timers.starts[index].take().expect("entered");
        timers.seen[index] = true;
        timers.ms[index] += start.elapsed().as_secs_f64() * 1000.0;
    }
}

/// Every 60 Hz step changes the world. Only the last window of each minute is rendered,
/// so a 15-minute sample does not require 54,000 GPU submissions. The first five frames
/// in a window replace the entire previous cohort and warm the device before measuring.
/// Each measured frame still retires two effects and spawns two new ones.
#[test]
#[ignore = "headless stage timing, run separately with --ignored --nocapture"]
fn frame_churn_minutes() {
    const MINUTE: usize = 60 * 60;
    const SAMPLES: usize = 11;
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = RenderDevice::headless().expect("headless device");
    let view = target(&device);
    let timers = Stages::default();
    eprintln!("adapter: {:?}", device.adapter.get_info().name);
    eprintln!(
        "mode,retain,minute,hidden,propagate,mesh,overrides,visibility,prepare,bindings,uniforms,queue_sort,other_encode,submit,frame,override_bytes,buffers,groups,objects"
    );
    tracing::subscriber::with_default(timers.clone(), || {
        for (mode, retain) in [
            (PropagationMode::Snapshot, false),
            (PropagationMode::Snapshot, true),
            (PropagationMode::ChangeTicks, true),
        ] {
            let mut effects = Effects::new();
            effects.world.insert_resource(mode);
            let mut renderer = FrameRenderer::new();
            for minute in 1..=15 {
                let end = minute * MINUTE;
                while effects.tick < end - SAMPLES - 5 {
                    effects.step(retain);
                }
                let mut samples = [[0.0_f64; SAMPLES]; 15];
                for i in 0..SAMPLES + 5 {
                    let start = Instant::now();
                    effects.step(retain);
                    let world = &mut effects.world;
                    propagate_transforms(world);
                    let propagated = Instant::now();
                    world.run_system_cached(extract_frame).expect("mesh extraction");
                    let meshes = Instant::now();
                    let before = alloc_counter::thread_stats();
                    world
                        .run_system_cached(extract_render_overrides)
                        .expect("overrides");
                    let allocated = alloc_counter::thread_stats().since(before).bytes;
                    let overrides = Instant::now();
                    world
                        .run_system_cached(update_view_visibility)
                        .expect("visibility");
                    let visible = Instant::now();
                    let before = frame_path_counters();
                    *timers.0.lock().expect("timers") = Timers::default();
                    draw(world, &mut renderer, &device, &view);
                    let drawn = Instant::now();
                    let counters = frame_path_counters().since(before);
                    let cpu = renderer.cpu_timings();
                    let (ms, seen) = {
                        let times = timers.0.lock().expect("timers");
                        (times.ms, times.seen)
                    };
                    let [prep, bindings, uniform, queue] = ms;
                    let total = (drawn - start).as_secs_f64() * 1000.0;
                    let scene = (drawn - visible).as_secs_f64() * 1000.0 - f64::from(cpu.total_ms);
                    effects.check();
                    assert_eq!(renderer.draw_stats().drawn, LIVE);
                    assert!(seen[0] && seen[2] && seen[3], "stage spans unavailable");
                    effects.world.clear_trackers();
                    device.wait_idle().expect("pace outside CPU frame");
                    if i >= 5 {
                        let row = [
                            (propagated - start).as_secs_f64() * 1000.0,
                            (meshes - propagated).as_secs_f64() * 1000.0,
                            (overrides - meshes).as_secs_f64() * 1000.0,
                            (visible - overrides).as_secs_f64() * 1000.0,
                            scene + prep - bindings,
                            bindings,
                            uniform,
                            queue,
                            f64::from(cpu.total_ms - cpu.submit_ms) - prep - uniform - queue,
                            f64::from(cpu.submit_ms),
                            total,
                            allocated as f64,
                            counters.buffers as f64,
                            counters.bind_groups as f64,
                            renderer.cache_sizes().2 as f64,
                        ];
                        for (column, value) in samples.iter_mut().zip(row) {
                            column[i - 5] = value;
                        }
                    }
                }
                eprint!("{mode:?},{retain},{minute},{}", effects.hidden);
                for mut column in samples {
                    column.sort_unstable_by(f64::total_cmp);
                    eprint!(",{:.4}", column[SAMPLES / 2]);
                }
                eprintln!();
            }
        }
    });
}
