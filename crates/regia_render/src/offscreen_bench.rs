// SPDX-License-Identifier: MPL-2.0
//! A windowless benchmark of a game's own app in one call (ADR-10923, a game team's R38): the app is
//! updated and its window views and overlay are drawn offscreen
//! ([`RuntimeRenderer::render_window_views_offscreen`]) for a warm-up and a measured run, with at
//! most two frames in flight, and the frame times come back as percentiles.
//!
//! The game builds its app as it always does, with a headless device inserted
//! (`RenderDevice::headless`), and never calls `App::run`; [`run_offscreen_bench`] drives it.

use std::collections::VecDeque;
use std::time::Instant;

use regia_app::prelude::*;

use crate::runtime::{ExtractedFrame, RuntimeRenderer, ViewTables, sync_view_tables};
use crate::{RenderDevice, WindowOverlay};

/// Frames submitted and not yet finished on the GPU when the next one starts (as a window's
/// swapchain allows).
pub const OFFSCREEN_BENCH_FRAMES_IN_FLIGHT: usize = 2;

/// The largest [`OffscreenBench::frames`] plus [`OffscreenBench::warmup`] one run takes.
pub const MAX_OFFSCREEN_BENCH_FRAMES: u32 = 1_000_000;

/// The largest offscreen side, pixels.
pub const MAX_OFFSCREEN_BENCH_SIDE: u32 = 16_384;

/// What [`run_offscreen_bench`] runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OffscreenBench {
    /// Offscreen width, pixels.
    pub width: u32,
    /// Offscreen height, pixels.
    pub height: u32,
    /// Frames run first and not measured (pipelines, streaming, the GPU's clocks).
    pub warmup: u32,
    /// Frames measured.
    pub frames: u32,
    /// Draw the app's [`WindowOverlay`] (the HUD, runtime UI, fades) after the views.
    pub overlay: bool,
}

impl Default for OffscreenBench {
    fn default() -> Self {
        Self {
            width: 1920,
            height: 1080,
            warmup: 120,
            frames: 600,
            overlay: true,
        }
    }
}

/// Percentiles of one measured quantity, milliseconds (nearest rank).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct BenchPercentiles {
    /// The median.
    pub p50: f32,
    /// The 95th percentile.
    pub p95: f32,
    /// The 99th percentile.
    pub p99: f32,
    /// The slowest frame.
    pub max: f32,
    /// The mean.
    pub mean: f32,
}

impl BenchPercentiles {
    /// The percentiles of `samples_ms` (nearest rank; all zero for no samples).
    #[must_use]
    pub fn of(samples_ms: &[f32]) -> Self {
        if samples_ms.is_empty() {
            return Self::default();
        }
        let mut sorted = samples_ms.to_vec();
        sorted.sort_by(f32::total_cmp);
        // Nearest rank in whole numbers: the ceil(p / 100 * n)-th sample.
        let rank = |percent: usize| sorted[(percent * sorted.len()).div_ceil(100).clamp(1, sorted.len()) - 1];
        Self {
            p50: rank(50),
            p95: rank(95),
            p99: rank(99),
            max: sorted[sorted.len() - 1],
            mean: sorted.iter().sum::<f32>() / sorted.len() as f32,
        }
    }
}

/// What [`run_offscreen_bench`] measured over [`OffscreenBench::frames`].
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct OffscreenBenchReport {
    /// Frames measured.
    pub frames: u32,
    /// Offscreen size, pixels.
    pub width: u32,
    /// Offscreen size, pixels.
    pub height: u32,
    /// Whole frames: update, render and the wait for a frame in flight, ms.
    pub frame_ms: BenchPercentiles,
    /// `App::update`, ms.
    pub update_ms: BenchPercentiles,
    /// The views and overlay encoded and submitted, ms (CPU).
    pub render_ms: BenchPercentiles,
    /// Blocked waiting for the GPU to finish an older frame, ms: near zero when the CPU is the
    /// bottleneck, most of the frame when the GPU is.
    pub gpu_wait_ms: BenchPercentiles,
}

/// Why [`run_offscreen_bench`] refused or stopped. [`Self::code`] is a stable lowercase code.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum OffscreenBenchError {
    /// No frames to measure, a zero or oversized side, or more than
    /// [`MAX_OFFSCREEN_BENCH_FRAMES`] frames.
    #[error("offscreen bench: {0}")]
    BadRequest(String),
    /// The app has no `RenderDevice`, `RuntimeRenderer` or `ExtractedFrame` resource.
    #[error(
        "offscreen bench: the app has no {0} resource (insert RenderDevice::headless() and add the renderer)"
    )]
    MissingResource(&'static str),
    /// A view failed to render.
    #[error("offscreen bench: frame {frame}: {message}")]
    Render {
        /// The frame (warm-up included, from 0).
        frame: u32,
        /// The renderer's error text.
        message: String,
    },
    /// The GPU wait failed (device lost).
    #[error("offscreen bench: GPU wait failed: {0}")]
    Gpu(String),
}

impl OffscreenBenchError {
    /// The stable code: `bench_bad_request`, `bench_missing_resource`, `bench_render_failed`,
    /// `bench_gpu_lost`.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::BadRequest(_) => "bench_bad_request",
            Self::MissingResource(_) => "bench_missing_resource",
            Self::Render { .. } => "bench_render_failed",
            Self::Gpu(_) => "bench_gpu_lost",
        }
    }
}

/// Runs `bench` on `app` (ADR-10923): [`OffscreenBench::warmup`] frames and then
/// [`OffscreenBench::frames`] measured ones, each an `App::update` followed by
/// [`RuntimeRenderer::render_window_views_offscreen`] at the asked size (with the app's
/// [`WindowOverlay`] when [`OffscreenBench::overlay`] is on), at most
/// [`OFFSCREEN_BENCH_FRAMES_IN_FLIGHT`] frames in flight. The app needs a `RenderDevice`
/// (headless), a `RuntimeRenderer` and an `ExtractedFrame` resource, as `DefaultPlugins` with a
/// headless device inserted gives it. It waits for the GPU before returning. It does not run the
/// app's exit (`finish_exit`); the caller does. After validating the request's fixed bounds,
/// it finalizes plugins once before inspecting resources. Sizes must also fit the logical
/// device's `max_texture_dimension_2d`; an unsupported size returns `BadRequest` before updating
/// the app. Each draw applies the app's extracted render side tables, including skinning.
///
/// # Errors
/// [`OffscreenBenchError`]: a bad request or missing resource before any frame runs, or the
/// first frame that fails.
pub fn run_offscreen_bench(
    app: &mut App,
    bench: &OffscreenBench,
) -> Result<OffscreenBenchReport, OffscreenBenchError> {
    check(bench)?;
    app.finish_plugins();
    let device = app
        .world()
        .get_resource::<RenderDevice>()
        .cloned()
        .ok_or(OffscreenBenchError::MissingResource("RenderDevice"))?;
    for (present, name) in [
        (
            app.world().contains_resource::<RuntimeRenderer>(),
            "RuntimeRenderer",
        ),
        (
            app.world().contains_resource::<ExtractedFrame>(),
            "ExtractedFrame",
        ),
    ] {
        if !present {
            return Err(OffscreenBenchError::MissingResource(name));
        }
    }
    let limit = device.device.limits().max_texture_dimension_2d;
    if bench.width > limit || bench.height > limit {
        return Err(OffscreenBenchError::BadRequest(format!(
            "{}x{} exceeds the device side limit of {limit}",
            bench.width, bench.height
        )));
    }
    let measured = bench.frames as usize;
    let mut frame_ms = Vec::with_capacity(measured);
    let mut update_ms = Vec::with_capacity(measured);
    let mut render_ms = Vec::with_capacity(measured);
    let mut gpu_wait_ms = Vec::with_capacity(measured);
    let mut in_flight = VecDeque::with_capacity(OFFSCREEN_BENCH_FRAMES_IN_FLIGHT + 1);
    let ms = |from: Instant, to: Instant| to.duration_since(from).as_secs_f32() * 1000.0;
    for frame in 0..bench.warmup + bench.frames {
        let _span = tracing::info_span!("offscreen_bench_frame", frame).entered();
        let start = Instant::now();
        app.update();
        let updated = Instant::now();
        render_frame(app, &device, bench, frame)?;
        // The frame's end on the queue: an empty submission after its work.
        in_flight.push_back(device.queue.submit(std::iter::empty::<wgpu::CommandBuffer>()));
        let rendered = Instant::now();
        while in_flight.len() > OFFSCREEN_BENCH_FRAMES_IN_FLIGHT {
            if let Some(oldest) = in_flight.pop_front() {
                device
                    .device
                    .poll(wgpu::PollType::Wait {
                        submission_index: Some(oldest),
                        timeout: None,
                    })
                    .map_err(|error| OffscreenBenchError::Gpu(error.to_string()))?;
            }
        }
        let end = Instant::now();
        if frame >= bench.warmup {
            frame_ms.push(ms(start, end));
            update_ms.push(ms(start, updated));
            render_ms.push(ms(updated, rendered));
            gpu_wait_ms.push(ms(rendered, end));
        }
    }
    device
        .wait_idle()
        .map_err(|error| OffscreenBenchError::Gpu(error.to_string()))?;
    Ok(OffscreenBenchReport {
        frames: bench.frames,
        width: bench.width,
        height: bench.height,
        frame_ms: BenchPercentiles::of(&frame_ms),
        update_ms: BenchPercentiles::of(&update_ms),
        render_ms: BenchPercentiles::of(&render_ms),
        gpu_wait_ms: BenchPercentiles::of(&gpu_wait_ms),
    })
}

fn check(bench: &OffscreenBench) -> Result<(), OffscreenBenchError> {
    let bad = |text: String| Err(OffscreenBenchError::BadRequest(text));
    if bench.frames == 0 {
        return bad("frames must be at least 1".to_owned());
    }
    if bench.warmup.saturating_add(bench.frames) > MAX_OFFSCREEN_BENCH_FRAMES {
        return bad(format!("warmup + frames is above {MAX_OFFSCREEN_BENCH_FRAMES}"));
    }
    for side in [bench.width, bench.height] {
        if side == 0 || side > MAX_OFFSCREEN_BENCH_SIDE {
            return bad(format!(
                "{}x{} is outside 1..={MAX_OFFSCREEN_BENCH_SIDE}",
                bench.width, bench.height
            ));
        }
    }
    Ok(())
}

fn render_frame(
    app: &mut App,
    device: &RenderDevice,
    bench: &OffscreenBench,
    frame: u32,
) -> Result<(), OffscreenBenchError> {
    let world = app.world_mut();
    let result = world.resource_scope(|world, mut runtime: Mut<RuntimeRenderer>| {
        let extracted = world.resource::<ExtractedFrame>();
        // A headless app need not run render_windows or have texture-target cameras.
        // Apply the same extracted side tables before drawing its window views.
        sync_view_tables(
            &mut runtime.0,
            extracted,
            ViewTables {
                overrides: world.get_resource::<crate::ExtractedRenderOverrides>(),
                scalar_overlays: world.get_resource::<crate::ExtractedScalarOverlays>(),
                shading: world.get_resource::<crate::ExtractedMaterialShading>(),
                skinning: world.get_resource::<crate::ExtractedSkinning>(),
            },
        );
        let overlay = if bench.overlay {
            world.get_resource::<WindowOverlay>()
        } else {
            None
        };
        runtime
            .render_window_views_offscreen(device, extracted, (bench.width, bench.height), overlay)
            .map(|_| ())
    });
    result.map_err(|message| OffscreenBenchError::Render { frame, message })
}

#[cfg(test)]
mod tests {
    use super::*;

    // Review ADR-10923: the one-call runner must perform the same plugin finalization as
    // App::run before running Startup, even when every documented render resource exists.
    #[test]
    fn review_bench_finishes_game_plugins_before_the_first_frame() {
        #[derive(Resource, Default)]
        struct Hooks {
            finished: u32,
            cleaned: u32,
        }
        struct GamePlugin;
        impl Plugin for GamePlugin {
            fn build(&self, app: &mut App) {
                app.init_resource::<Hooks>()
                    .init_resource::<RuntimeRenderer>()
                    .init_resource::<ExtractedFrame>();
            }
            fn finish(&self, app: &mut App) {
                app.world_mut().resource_mut::<Hooks>().finished += 1;
            }
            fn cleanup(&self, app: &mut App) {
                app.world_mut().resource_mut::<Hooks>().cleaned += 1;
            }
        }
        let mut app = App::new();
        app.insert_resource(crate::test_device()).add_plugins(GamePlugin);
        app.add_systems(Startup, |hooks: Res<Hooks>| {
            assert_eq!((hooks.finished, hooks.cleaned), (1, 1));
        });
        let bench = OffscreenBench {
            width: 16,
            height: 16,
            warmup: 0,
            frames: 1,
            overlay: false,
        };
        for _ in 0..2 {
            let result = run_offscreen_bench(&mut app, &bench);
            assert!(
                result.is_ok(),
                "a fully configured game app benchmarks successfully: {result:?}"
            );
            let hooks = app.world().resource::<Hooks>();
            assert_eq!((hooks.finished, hooks.cleaned), (1, 1));
        }
    }

    #[test]
    fn bench_finalization_can_install_render_resources() {
        struct DeferredRenderer;
        impl Plugin for DeferredRenderer {
            fn build(&self, _app: &mut App) {}
            fn finish(&self, app: &mut App) {
                app.insert_resource(crate::test_device())
                    .init_resource::<RuntimeRenderer>()
                    .init_resource::<ExtractedFrame>();
            }
        }
        let mut app = App::new();
        app.add_plugins(DeferredRenderer);
        let bench = OffscreenBench {
            width: 16,
            height: 16,
            warmup: 0,
            frames: 1,
            overlay: false,
        };
        let invalid = OffscreenBench { frames: 0, ..bench };
        assert!(matches!(
            run_offscreen_bench(&mut app, &invalid),
            Err(OffscreenBenchError::BadRequest(_))
        ));
        assert!(!app.world().contains_resource::<RenderDevice>());
        assert!(run_offscreen_bench(&mut app, &bench).is_ok());
    }

    #[test]
    fn bench_refreshes_all_extracted_side_tables_on_each_call() {
        let mut app = App::new();
        app.insert_resource(crate::test_device())
            .init_resource::<RuntimeRenderer>()
            .init_resource::<ExtractedFrame>()
            .insert_resource(crate::ExtractedRenderOverrides {
                keys: vec![(1, crate::RenderOverride::ghost(0.5))],
            })
            .insert_resource(crate::ExtractedScalarOverlays {
                entries: vec![(1, crate::ScalarOverlay::new(vec![0.5]))],
            })
            .insert_resource(crate::ExtractedMaterialShading {
                entries: vec![(1, crate::MaterialShading::skin(Default::default()))],
                ..Default::default()
            })
            .insert_resource(crate::ExtractedSkinning {
                compute_all: true,
                keys: Vec::new(),
            });
        let bench = OffscreenBench {
            width: 16,
            height: 16,
            warmup: 0,
            frames: 1,
            overlay: false,
        };
        assert!(run_offscreen_bench(&mut app, &bench).is_ok());
        let renderer = &app.world().resource::<RuntimeRenderer>().0;
        assert_eq!(renderer.render_override_count(), 1);
        assert_eq!(renderer.scalar_overlay_count(), 1);
        assert_eq!(renderer.material_shading_count(), 1);
        assert!(renderer.compute_skinning());

        app.world_mut()
            .remove_resource::<crate::ExtractedRenderOverrides>();
        app.world_mut()
            .remove_resource::<crate::ExtractedScalarOverlays>();
        app.world_mut()
            .remove_resource::<crate::ExtractedMaterialShading>();
        app.insert_resource(crate::ExtractedSkinning::default());
        assert!(run_offscreen_bench(&mut app, &bench).is_ok());
        let renderer = &app.world().resource::<RuntimeRenderer>().0;
        assert_eq!(renderer.render_override_count(), 0);
        assert_eq!(renderer.scalar_overlay_count(), 0);
        assert_eq!(renderer.material_shading_count(), 0);
        assert!(!renderer.compute_skinning());
    }

    // Review ADR-10907/10923: render_windows applies this extracted setting before drawing;
    // a benchmark must measure the game's chosen compute path too.
    #[test]
    fn review_bench_applies_the_extracted_skinning_path() {
        let mut frame = crate::pipeline_warm::canonical_frame();
        let mesh = &mut frame.meshes[0];
        mesh.joints = vec![crate::JointMatrix::identity()];
        for vertex in &mut std::sync::Arc::get_mut(&mut mesh.mesh)
            .expect("the canonical frame owns its mesh")
            .vertices
        {
            vertex.weights = [1.0, 0.0, 0.0, 0.0];
        }
        frame.directional_shadows = false;
        assert!(frame.is_renderable(), "a window view with a skinned draw");
        let mut app = App::new();
        app.insert_resource(crate::test_device())
            .init_resource::<RuntimeRenderer>()
            .insert_resource(frame)
            .insert_resource(crate::ExtractedSkinning {
                compute_all: true,
                keys: Vec::new(),
            });
        let result = run_offscreen_bench(
            &mut app,
            &OffscreenBench {
                width: 64,
                height: 48,
                warmup: 0,
                frames: 1,
                overlay: false,
            },
        );
        assert!(result.is_ok(), "benchmark renders: {result:?}");
        assert!(
            app.world().resource::<RuntimeRenderer>().0.compute_skinning(),
            "the window renderer applies ExtractedSkinning::compute_all before drawing"
        );
    }

    // Review ADR-10923: the fixed request ceiling is not the logical device's limit.
    // A mobile-profile device must reject an unsupported size before updating the game or
    // asking wgpu to create an invalid texture (which invokes its uncaptured-error panic).
    #[test]
    fn review_bench_refuses_sizes_above_the_mobile_device_limit() {
        #[derive(Resource, Default)]
        struct Updates(u32);
        let device = RenderDevice::headless_with_profile(crate::minspec::MinspecProfile::Mobile)
            .expect("mobile-profile test device");
        let limit = device.device.limits().max_texture_dimension_2d;
        assert!(limit < MAX_OFFSCREEN_BENCH_SIDE);
        let mut app = App::new();
        app.insert_resource(device)
            .init_resource::<RuntimeRenderer>()
            .init_resource::<ExtractedFrame>()
            .init_resource::<Updates>()
            .add_systems(Update, |mut updates: ResMut<Updates>| updates.0 += 1);
        for (width, height) in [(limit + 1, 1), (1, limit + 1)] {
            let result = run_offscreen_bench(
                &mut app,
                &OffscreenBench {
                    width,
                    height,
                    warmup: 0,
                    frames: 1,
                    overlay: false,
                },
            );
            assert!(
                matches!(result, Err(OffscreenBenchError::BadRequest(_))),
                "unsupported device dimensions must be refused: {result:?}"
            );
            assert_eq!(app.world().resource::<Updates>().0, 0);
        }
    }

    #[test]
    fn percentiles_are_nearest_rank_and_ordered() {
        let samples: Vec<f32> = (1..=100).map(|i| i as f32).collect();
        let p = BenchPercentiles::of(&samples);
        assert_eq!((p.p50, p.p95, p.p99, p.max), (50.0, 95.0, 99.0, 100.0));
        assert!((p.mean - 50.5).abs() < 1e-4);
        let one = BenchPercentiles::of(&[7.0]);
        assert_eq!((one.p50, one.p99, one.max), (7.0, 7.0, 7.0));
        assert_eq!(BenchPercentiles::of(&[]), BenchPercentiles::default());
    }

    #[test]
    fn bad_requests_and_missing_resources_are_refused_before_a_frame() {
        let mut app = App::new();
        for bench in [
            OffscreenBench {
                frames: 0,
                ..OffscreenBench::default()
            },
            OffscreenBench {
                width: 0,
                ..OffscreenBench::default()
            },
            OffscreenBench {
                height: MAX_OFFSCREEN_BENCH_SIDE + 1,
                ..OffscreenBench::default()
            },
            OffscreenBench {
                warmup: MAX_OFFSCREEN_BENCH_FRAMES,
                ..OffscreenBench::default()
            },
        ] {
            let error = run_offscreen_bench(&mut app, &bench).expect_err("refused");
            assert_eq!(error.code(), "bench_bad_request", "{bench:?}");
        }
        let error = run_offscreen_bench(&mut app, &OffscreenBench::default()).expect_err("no device");
        assert_eq!(error, OffscreenBenchError::MissingResource("RenderDevice"));
        assert_eq!(error.code(), "bench_missing_resource");
    }

    #[test]
    fn the_error_codes_are_lowercase_and_distinct() {
        let all = [
            OffscreenBenchError::BadRequest(String::new()),
            OffscreenBenchError::MissingResource("x"),
            OffscreenBenchError::Render {
                frame: 0,
                message: String::new(),
            },
            OffscreenBenchError::Gpu(String::new()),
        ];
        let codes: std::collections::BTreeSet<_> = all.iter().map(OffscreenBenchError::code).collect();
        assert_eq!(codes.len(), all.len());
        for code in codes {
            assert!(
                code.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'),
                "{code}"
            );
        }
    }
}
