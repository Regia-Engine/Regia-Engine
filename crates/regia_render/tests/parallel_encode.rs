// SPDX-License-Identifier: MPL-2.0
//! Parallel shadow-kind recording (`FrameQuality::parallel_encode`, ADR-16074) against serial
//! recording.
//!
//! Each frame is rendered by two renderers, one recording every shadow kind on the frame thread and
//! one recording each kind on its own command encoder on the compute pool, and read back byte by
//! byte. The parallel renderer must have recorded at least two kinds on tasks, so the comparison
//! really covers the parallel path. Frames 0 to 2 are compared: frame 0 redraws every sun page,
//! frames 1 and 2 move every unit, so the cascades they cover redraw.
//!
//! The compute pool's size is fixed per process at its first use, so
//! [`serial_and_parallel_frames_match_at_every_pool_size`] runs this test binary again once per pool
//! size (1, 2, 4 and 8 threads) with `REGIA_PARENC_POOL` set; each child compares at 0 and 2 finish
//! workers, the default pool at 0, 1, 2, 4 and 8.
//!
//! `parallel_encode_bench` (ignored) prints the per-pass CPU time at 200, 400 and 800 instances,
//! serial against parallel, with the units still and with every unit moving each frame, and the
//! inclusive CPU time of every tracing span the frame entered. Medians of 7 warm frames per row:
//!
//! ```text
//! cargo test -p regia_render --release --test parallel_encode -- --ignored --nocapture
//! ```

use regia_render::{
    DirectionalLightUniform, FrameQuality, FrameRenderer, LabMaterial, LabMesh, LabScene,
    PARALLEL_ENCODE_MIN_CASTERS, RenderDevice, RenderProfile, RenderProfilePreset,
};

const POOL_ENV: &str = "REGIA_PARENC_POOL";

/// Summed inclusive wall time per span name, filled by [`SpanTimes`] and drained once per frame by
/// the bench.
static SPAN_MS: std::sync::Mutex<std::collections::BTreeMap<&'static str, f32>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());

/// A tracing layer that adds each span entry's duration to [`SPAN_MS`] under the span's name, on
/// whichever thread entered it.
struct SpanTimes;

impl<S> tracing_subscriber::Layer<S> for SpanTimes
where
    S: tracing::Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a>,
{
    fn on_enter(&self, id: &tracing::span::Id, ctx: tracing_subscriber::layer::Context<'_, S>) {
        if let Some(span) = ctx.span(id) {
            span.extensions_mut().replace(std::time::Instant::now());
        }
    }

    fn on_exit(&self, id: &tracing::span::Id, ctx: tracing_subscriber::layer::Context<'_, S>) {
        let Some(span) = ctx.span(id) else { return };
        let Some(start) = span.extensions_mut().remove::<std::time::Instant>() else {
            return;
        };
        let ms = start.elapsed().as_secs_f32() * 1000.0;
        if let Ok(mut map) = SPAN_MS.lock() {
            *map.entry(span.name()).or_insert(0.0) += ms;
        }
    }
}

/// Takes the span times summed since the last call.
fn drain_span_ms() -> std::collections::BTreeMap<&'static str, f32> {
    SPAN_MS
        .lock()
        .map(|mut map| std::mem::take(&mut *map))
        .unwrap_or_default()
}

fn init_pool() -> usize {
    let threads = std::env::var(POOL_ENV)
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(4);
    regia_core::tasks::init(regia_core::tasks::TaskPoolOptions {
        compute_threads: Some(threads),
        ..regia_core::tasks::TaskPoolOptions::default()
    })
    .compute
}

/// A ground plate and `units` boxes on a grid ([`march`] step 0), spread far enough that the sun's
/// cascades split them.
fn scene(units: usize, width: u32, height: u32) -> LabScene {
    let (box_vertices, box_indices) = regia_render::box_mesh([0.6, 1.0, 0.6]);
    let (ground_vertices, ground_indices) = regia_render::box_mesh([120.0, 0.1, 120.0]);
    let mut meshes = vec![LabMesh {
        vertices: ground_vertices,
        indices: ground_indices,
        material: 1,
        model: translation([0.0, -0.1, 0.0]),
        ..LabMesh::unskinned()
    }];
    for _ in 0..units {
        meshes.push(LabMesh {
            vertices: box_vertices.clone(),
            indices: box_indices.clone(),
            material: 0,
            ..LabMesh::unskinned()
        });
    }
    let mut lab = LabScene {
        width,
        height,
        eye: [0.0, 12.0, 14.0],
        target: [0.0, 0.0, -20.0],
        fov_y: 0.9,
        near: 0.1,
        far: 300.0,
        depth_prepass: true,
        directional_shadows: true,
        ibl: true,
        exposure_ev: 14.0,
        ambient_lux: 0.0,
        double_sided: false,
        post: None,
        directional: DirectionalLightUniform::new([0.35, -0.8, 0.3], [1.0; 3], 90_000.0),
        local_lights: Vec::new(),
        materials: vec![
            LabMaterial {
                base_color: [0.7, 0.3, 0.2, 1.0],
                ..LabMaterial::default()
            },
            LabMaterial {
                base_color: [0.5, 0.5, 0.45, 1.0],
                roughness: 0.9,
                ..LabMaterial::default()
            },
        ],
        meshes,
    };
    march(&mut lab, 0);
    lab
}

/// Places the boxes on their grid, `step` quarter meters along +x: a step moves every unit, so
/// every cascade they cover redraws (the paged sun cache keeps a still scene's pages).
fn march(lab: &mut LabScene, step: u32) {
    let units = lab.meshes.len() - 1;
    let side = (units as f32).sqrt().ceil().max(1.0) as usize;
    let offset = step as f32 * 0.25;
    for (index, mesh) in lab.meshes.iter_mut().skip(1).enumerate() {
        let column = (index % side) as f32;
        let row = (index / side) as f32;
        mesh.model = translation([(column - side as f32 * 0.5) * 2.5 + offset, 1.0, -row * 2.5]);
    }
}

fn translation(at: [f32; 3]) -> [[f32; 4]; 4] {
    [
        [1.0, 0.0, 0.0, 0.0],
        [0.0, 1.0, 0.0, 0.0],
        [0.0, 0.0, 1.0, 0.0],
        [at[0], at[1], at[2], 1.0],
    ]
}

/// Desktop High with small shadow maps, so a lavapipe run stays short; the kinds and their order
/// are the shipped ones.
fn quality(parallel: bool) -> FrameQuality {
    let mut quality =
        FrameQuality::from_profile(&RenderProfile::from_preset(RenderProfilePreset::DesktopHigh));
    quality.csm_resolution = quality.csm_resolution.min(512);
    quality.parallel_encode = parallel;
    quality
}

/// The process's one headless device: the tests run on parallel threads, and opening a device per
/// test can livelock a driver shared by several test processes.
fn device() -> RenderDevice {
    match RenderDevice::shared_headless() {
        Ok(device) => device,
        Err(err) => panic!("no GPU adapter for the parallel encode test: {err}"),
    }
}

#[test]
fn serial_and_parallel_frames_match_in_this_pool() {
    let pool = init_pool();
    let device = device();
    let units = PARALLEL_ENCODE_MIN_CASTERS + 64;
    let mut lab = scene(units, 96, 64);
    // A child run of the every-pool test checks no workers and two; the default pool checks all.
    let workers: &[usize] = if std::env::var_os(POOL_ENV).is_some() {
        &[0, 2]
    } else {
        &[0, 1, 2, 4, 8]
    };
    for &threads in workers {
        let mut serial = FrameRenderer::new();
        let mut parallel = FrameRenderer::new();
        serial.set_encode_threads(threads);
        parallel.set_encode_threads(threads);
        for frame in 0..3 {
            march(&mut lab, frame);
            let serial_scene = lab.as_frame_scene_with_quality(quality(false));
            let parallel_scene = lab.as_frame_scene_with_quality(quality(true));
            let a = match serial.render_offscreen(&device, &serial_scene) {
                Ok(image) => image,
                Err(err) => panic!("serial frame {frame}: {err}"),
            };
            let b = match parallel.render_offscreen(&device, &parallel_scene) {
                Ok(image) => image,
                Err(err) => panic!("parallel frame {frame}: {err}"),
            };
            assert_eq!(
                serial.parallel_encode_kinds(),
                0,
                "the serial renderer records on the frame thread"
            );
            let report = parallel.shadow_cache_report();
            assert!(
                parallel.parallel_encode_kinds() >= 2,
                "pool {pool}, {threads} workers, frame {frame}: the parallel renderer recorded {} \
                 kinds on tasks (jobs per kind {:?}, shadow passes {}, shadow draws {:?})",
                parallel.parallel_encode_kinds(),
                report.jobs_per_kind,
                report.shadow_passes,
                parallel.draw_counts().shadow
            );
            assert_eq!(
                serial.draw_counts(),
                parallel.draw_counts(),
                "pool {pool}, {threads} workers, frame {frame}: draws and binds"
            );
            assert!(
                a.pixels == b.pixels,
                "pool {pool}, {threads} workers, frame {frame}: the parallel frame differs from \
                 the serial one"
            );
        }
    }
}

#[test]
fn serial_and_parallel_frames_match_at_every_pool_size() {
    if std::env::var_os(POOL_ENV).is_some() {
        // Already a child run: the other test covers this pool.
        return;
    }
    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(err) => panic!("test binary path: {err}"),
    };
    for pool in [1, 2, 4, 8] {
        let output = std::process::Command::new(&exe)
            .args([
                "--exact",
                "serial_and_parallel_frames_match_in_this_pool",
                "--test-threads=1",
                "--nocapture",
            ])
            .env(POOL_ENV, pool.to_string())
            .output();
        let output = match output {
            Ok(output) => output,
            Err(err) => panic!("run the pool-{pool} child: {err}"),
        };
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "pool {pool}: child failed\n{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[test]
fn few_casters_record_serially() {
    init_pool();
    let device = device();
    let lab = scene(8, 64, 48);
    let mut renderer = FrameRenderer::new();
    renderer.set_encode_threads(2);
    let frame = lab.as_frame_scene_with_quality(quality(true));
    if let Err(err) = renderer.render_offscreen(&device, &frame) {
        panic!("frame: {err}");
    }
    assert_eq!(
        renderer.parallel_encode_kinds(),
        0,
        "below PARALLEL_ENCODE_MIN_CASTERS the kinds stay on the frame thread"
    );
}

fn median(values: &mut [f32]) -> f32 {
    values.sort_by(f32::total_cmp);
    values.get(values.len() / 2).copied().unwrap_or(0.0)
}

#[test]
#[ignore = "bench: prints per-pass CPU time, serial against parallel"]
fn parallel_encode_bench() {
    use tracing_subscriber::layer::SubscriberExt;
    let timed =
        tracing::subscriber::set_global_default(tracing_subscriber::registry().with(SpanTimes)).is_ok();
    let pool = init_pool();
    let device = device();
    println!(
        "{} ({:?}), compute pool {pool}, span times {timed}",
        device.capabilities.adapter_name, device.capabilities.backend
    );
    println!("units scene  mode     encode  submit  enc+sub  kinds_sum  k0    k1    k2    k3    k4    tasks");
    for (units, moving, parallel) in [200, 400, 800]
        .into_iter()
        .flat_map(|units| [(units, false), (units, true)])
        .flat_map(|(units, moving)| [(units, moving, false), (units, moving, true)])
    {
        let mut lab = scene(units, 1280, 720);
        {
            let mut full =
                FrameQuality::from_profile(&RenderProfile::from_preset(RenderProfilePreset::DesktopHigh));
            full.parallel_encode = parallel;
            let mut renderer = FrameRenderer::new();
            renderer.set_encode_threads(2);
            let (mut encode, mut submit, mut both, mut kinds) = (vec![], vec![], vec![], vec![]);
            let mut per_kind: [Vec<f32>; 5] = Default::default();
            let mut spans: std::collections::BTreeMap<&'static str, Vec<f32>> = Default::default();
            for warm in 0..10 {
                if moving {
                    march(&mut lab, warm);
                }
                let frame = lab.as_frame_scene_with_quality(full);
                if let Err(err) = renderer.render_offscreen(&device, &frame) {
                    panic!("frame: {err}");
                }
                let frame_spans = drain_span_ms();
                if warm < 3 {
                    continue;
                }
                for (name, ms) in frame_spans {
                    spans.entry(name).or_default().push(ms);
                }
                let cpu = renderer.cpu_timings();
                let shadow = renderer.shadow_cpu_timings();
                encode.push(cpu.encode_ms);
                submit.push(cpu.submit_ms);
                both.push(cpu.encode_ms + cpu.submit_ms);
                kinds.push(shadow.encode_ms.iter().sum());
                for (slot, ms) in per_kind.iter_mut().zip(shadow.encode_ms) {
                    slot.push(ms);
                }
            }
            let k: Vec<f32> = per_kind.iter_mut().map(|v| median(v)).collect();
            println!(
                "{units:>5} {:<6} {:<8} {:>6.2} {:>7.2} {:>8.2} {:>10.2}  {:>4.2}  {:>4.2}  {:>4.2}  {:>4.2}  {:>4.2}  {}",
                if moving { "moving" } else { "still" },
                if parallel { "parallel" } else { "serial" },
                median(&mut encode),
                median(&mut submit),
                median(&mut both),
                median(&mut kinds),
                k[0],
                k[1],
                k[2],
                k[3],
                k[4],
                renderer.parallel_encode_kinds()
            );
            let report = renderer.shadow_cache_report();
            println!(
                "      jobs per kind {:?}, shadow passes {}, shadow draws {:?}",
                report.jobs_per_kind,
                report.shadow_passes,
                renderer.draw_counts().shadow
            );
            let mut by_span: Vec<(&str, f32)> = spans
                .iter_mut()
                .map(|(name, values)| (*name, median(values)))
                .collect();
            by_span.sort_by(|a, b| b.1.total_cmp(&a.1));
            let top: Vec<String> = by_span
                .iter()
                .take(24)
                .map(|(name, ms)| format!("{name} {ms:.3}"))
                .collect();
            println!("      spans (inclusive ms): {}", top.join(", "));
        }
    }
}
