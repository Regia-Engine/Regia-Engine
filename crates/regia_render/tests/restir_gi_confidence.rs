// SPDX-License-Identifier: MPL-2.0
//! History confidence on live ReSTIR GI frames (ADR-16976): the retrace of the previous frame's
//! samples, read through the sampler's asynchronous work counters.
//!
//! - `unchanged_sample_retraces_equal`: a held view of a still scene whose probe field has
//!   stopped updating; a retraced sample's luminance stays within 1 % of the stored one for at
//!   least 99 % of the samples.
//! - `retrace_budget_holds`: no frame, with the sun on or off, traces more retrace rays than the
//!   frame has confidence cells. The sampler and its cells work at the frame's size; the lookup
//!   that reads them is smaller.
//! - `retrace_is_off_by_default`: the default settings trace no retrace ray and keep no cell
//!   buffer.
//! - `no_profile_turns_the_retrace_on`: a renderer nobody set ReSTIR GI settings on stays off under
//!   every preset.
//! - `full_confidence_leaves_every_frame_unchanged`: with a sensitivity near 0 the passes run and every
//!   pixel equals the frame without them, through a light switch.
//! - `confidence_cost_table` (needs a card): the frame's GPU time with the switch off and
//!   on at 1080p and 1440p, frames interleaved. In-pass timestamps separate the retrace, cell
//!   initialization and filters from the temporal blend shared by the two states.
//! - `confidence_light_switch_plates`: the frames around a light switch with partial
//!   cells at the screen edges. Set `REGIA_CONFIDENCE_PLATES` to an output directory for the
//!   captures, and `REGIA_CONFIDENCE_COMPARE` to the earlier run's directory to check SSIM.
//!
//! Every test needs ray queries and shader f16 and prints why it skips without them.

use regia_render::gi_denoise::confidence::{MAX_CONFIDENCE_PASSES, retrace_budget};
use regia_render::restir_gi::{RestirGiSettings, RestirGiWork};
use regia_render::{FrameQuality, FrameRenderer, GiMode, RenderDevice, RenderProfile, RenderProfilePreset};
use regia_test_utils::gi_scenes::{GiScene, color_room, trench};

#[path = "support/confidence_plates.rs"]
mod confidence_plates;

/// Frames before a measurement: the probe field and the reservoirs fill.
const WARM_FRAMES: u32 = 96;
/// Frames after which the probe field of an unchanged scene stops updating (ADR-5001). Until then a
/// probe takes new random rays on every update, which moves the light at a stored hit by itself.
const PROBE_FREEZE_FRAMES: u32 = 600;
/// Frames in which the reservoirs replace the samples shaded before the field stopped.
const TURNOVER_FRAMES: u32 = 192;
/// Frames measured after the warm-up.
const MEASURED_FRAMES: u32 = 32;

fn ray_device_or_skip(test: &str) -> Option<RenderDevice> {
    let device = RenderDevice::headless_with_ray_queries().expect("a device");
    let features = device.device.features();
    if features.contains(wgpu::Features::EXPERIMENTAL_RAY_QUERY)
        && features.contains(wgpu::Features::SHADER_F16)
    {
        Some(device)
    } else {
        eprintln!(
            "{test}: skipped: {} lacks ray queries or shader f16",
            device.capabilities.adapter_name
        );
        None
    }
}

fn small(mut scene: GiScene) -> GiScene {
    scene.lab.width = 80;
    scene.lab.height = 48;
    scene.ddgi.screen_max = [40, 24];
    scene
}

fn quality() -> FrameQuality {
    quality_of(RenderProfilePreset::DesktopHigh)
}

/// The preset's quality with ReSTIR GI on and the passes it does not need off.
fn quality_of(preset: RenderProfilePreset) -> FrameQuality {
    let mut q = FrameQuality::from_profile(&RenderProfile::from_preset(preset));
    q.taau = false;
    q.msaa_samples = 1;
    q.render_scale_permille = 1000;
    q.horizontal_plus = false;
    q.volumetric_fog = false;
    q.volumetric_clouds = false;
    q.ssr = false;
    q.reflection_probes = false;
    q.screen_space_gi = false;
    q.baked_gi = false;
    q.paged_sun_shadows = false;
    q.many_light_sampling = false;
    q.gi = GiMode::Probes;
    q.gi_probes = true;
    q.restir_gi = true;
    q
}

fn renderer(scene: &GiScene, confidence: bool, divisor: u32) -> FrameRenderer {
    let mut renderer = FrameRenderer::new();
    renderer.set_ddgi_settings(scene.ddgi.clone());
    renderer.set_ddgi_enabled(Some(true));
    let mut settings = RestirGiSettings::default();
    settings.denoise.confidence = confidence;
    settings.denoise.confidence_divisor = divisor;
    renderer.set_restir_gi_settings(settings).expect("valid settings");
    renderer
}

/// Renders `frames` frames of the held view and returns each completed work readback. A readback
/// arrives a frame or more after its frame; the same one is returned once.
fn run(
    device: &RenderDevice,
    renderer: &mut FrameRenderer,
    scene: &GiScene,
    frames: u32,
) -> Vec<RestirGiWork> {
    let frame = scene.lab.as_frame_scene_with_quality(quality());
    let mut seen = renderer.restir_gi_report().total_work;
    let mut out = Vec::new();
    for _ in 0..frames {
        renderer.render_offscreen(device, &frame).expect("frame");
        let report = renderer.restir_gi_report();
        assert!(
            report.active,
            "{}: ReSTIR GI fell back: {:?} {:?}",
            scene.name, report.fallback, report.last_error
        );
        if report.total_work != seen {
            seen = report.total_work;
            out.extend(report.work);
        }
    }
    out
}

#[test]
fn unchanged_sample_retraces_equal() {
    let Some(device) = ray_device_or_skip("unchanged_sample_retraces_equal") else {
        return;
    };
    for scene in [small(color_room()), small(trench())] {
        let mut renderer = renderer(&scene, true, 5);
        run(
            &device,
            &mut renderer,
            &scene,
            PROBE_FREEZE_FRAMES + TURNOVER_FRAMES,
        );
        assert!(
            renderer.ddgi_settled_frames() >= PROBE_FREEZE_FRAMES,
            "{}: the probes still update",
            scene.name
        );
        let measured = run(&device, &mut renderer, &scene, MEASURED_FRAMES);
        assert!(!measured.is_empty(), "{}: no work readback completed", scene.name);
        let samples: u64 = measured.iter().map(|work| work.retrace_samples).sum();
        let changed: u64 = measured.iter().map(|work| work.retrace_changed).sum();
        eprintln!(
            "unchanged_sample_retraces_equal {}: {changed} of {samples} retraced samples changed by more than 1 % \
             over {} readbacks",
            scene.name,
            measured.len()
        );
        assert!(samples > 0, "{}: the retrace traced no sample", scene.name);
        assert!(
            changed * 100 <= samples,
            "{}: {changed} of {samples} retraced samples of a still scene changed by more than 1 %",
            scene.name
        );
    }
}

#[test]
fn retrace_budget_holds() {
    let Some(device) = ray_device_or_skip("retrace_budget_holds") else {
        return;
    };
    let mut no_sun = small(color_room());
    no_sun.lab.directional.illuminance = 0.0;
    no_sun.name = "color room without the sun";
    for (scene, divisor) in [
        (small(color_room()), 5),
        (small(trench()), 5),
        (small(color_room()), 3),
        // The 5×3 grid leaves a single cell unpaired on both checkerboard phases.
        (small(color_room()), 16),
        (no_sun, 5),
    ] {
        let mut renderer = renderer(&scene, true, divisor);
        let measured = run(&device, &mut renderer, &scene, WARM_FRAMES / 2);
        assert!(!measured.is_empty(), "{}: no work readback completed", scene.name);
        let size = (scene.lab.width, scene.lab.height);
        let budget = u64::from(retrace_budget(size.0, size.1, divisor));
        let mut most = 0;
        for work in &measured {
            assert!(
                work.retrace_rays <= budget,
                "{} divisor {divisor}: {} retrace rays in one frame, budget {budget} at {size:?}",
                scene.name,
                work.retrace_rays
            );
            assert!(
                work.retrace_samples <= work.retrace_rays,
                "{}: a sample without a ray",
                scene.name
            );
            if scene.lab.directional.illuminance > 0.0 {
                assert!(
                    work.retrace_samples <= budget / 2,
                    "sunlight reserves a second ray per sample, {work:?} in {budget} cells"
                );
            }
            most = most.max(work.retrace_rays);
        }
        eprintln!(
            "retrace_budget_holds {} divisor {divisor}: at most {most} retrace rays per frame",
            scene.name
        );
        assert!(
            most > 0,
            "{} divisor {divisor}: the retrace never ran",
            scene.name
        );
    }
}

#[test]
fn retrace_is_off_by_default() {
    let Some(device) = ray_device_or_skip("retrace_is_off_by_default") else {
        return;
    };
    let scene = small(color_room());
    assert!(!RestirGiSettings::default().denoise.confidence);
    let mut off = renderer(&scene, false, 5);
    let measured = run(&device, &mut off, &scene, 12);
    assert!(!measured.is_empty(), "no work readback completed");
    for work in &measured {
        assert_eq!(
            (work.retrace_rays, work.retrace_samples, work.retrace_changed),
            (0, 0, 0)
        );
    }
    let off_buffers = off.restir_gi_memory().buffers();
    let mut on = renderer(&scene, true, 5);
    run(&device, &mut on, &scene, 2);
    assert_eq!(
        on.restir_gi_memory().buffers(),
        off_buffers + 2,
        "the cells and their parameter block exist only with the switch on"
    );
}

/// No preset turns history confidence on: only [`FrameRenderer::set_restir_gi_settings`] does.
#[test]
fn no_profile_turns_the_retrace_on() {
    let Some(device) = ray_device_or_skip("no_profile_turns_the_retrace_on") else {
        return;
    };
    let scene = small(color_room());
    let mut active = 0;
    for preset in RenderProfilePreset::ALL {
        let mut renderer = FrameRenderer::new();
        renderer.set_ddgi_settings(scene.ddgi.clone());
        renderer.set_ddgi_enabled(Some(true));
        let frame = scene.lab.as_frame_scene_with_quality(quality_of(preset));
        for _ in 0..4 {
            renderer.render_offscreen(&device, &frame).expect("frame");
        }
        assert!(!renderer.restir_gi_settings().denoise.confidence, "{preset:?}");
        assert_eq!(
            renderer.restir_gi_report().total_work.retrace_rays,
            0,
            "{preset:?}"
        );
        // A preset without the HDR target falls back before it creates anything.
        if renderer.restir_gi_report().active {
            active += 1;
            assert_eq!(renderer.restir_gi_memory().buffers(), 10, "{preset:?}");
        }
    }
    assert!(active > 0, "no preset ran ReSTIR GI");
}

/// The retrace, the cells and the shortened-history path run, and a confidence of 1 everywhere
/// leaves the image as it is without them, bit for bit.
#[test]
fn full_confidence_leaves_every_frame_unchanged() {
    let Some(device) = ray_device_or_skip("full_confidence_leaves_every_frame_unchanged") else {
        return;
    };
    let mut scene = small(color_room());
    let mut off = renderer(&scene, false, 5);
    let mut full = renderer(&scene, true, 5);
    let mut on = renderer(&scene, true, 5);
    let mut settings = full.restir_gi_settings();
    settings.denoise.confidence_sensitivity = 1e-30;
    full.set_restir_gi_settings(settings).expect("valid settings");
    let mut shortened = 0;
    for index in 0..32 {
        scene.lab.eye[0] += 0.002;
        if index == 20 {
            scene.lab.directional.illuminance = 0.0;
        }
        let frame = scene.lab.as_frame_scene_with_quality(quality());
        let a = off.render_offscreen(&device, &frame).expect("frame");
        let b = full.render_offscreen(&device, &frame).expect("frame");
        let c = on.render_offscreen(&device, &frame).expect("frame");
        assert!(
            a.pixels == b.pixels,
            "frame {index}: full confidence changed the image"
        );
        shortened += u32::from(a.pixels != c.pixels);
    }
    assert!(full.restir_gi_report().total_work.retrace_samples > 0);
    assert!(shortened > 0, "a light switch never lowered the confidence");
}

/// On a reused query set, only the stages written for this history can contribute.
#[test]
fn confidence_timestamps_follow_pass_count_and_history_resets() {
    let Some(device) = ray_device_or_skip("confidence_timestamps_follow_pass_count_and_history_resets")
    else {
        return;
    };
    let scene = small(color_room());
    let mut renderer = renderer(&scene, true, 5);
    renderer.set_gpu_timing(&device, true);
    let timed = renderer.gpu_timestamp_mode().is_timed()
        && device
            .device
            .features()
            .contains(wgpu::Features::TIMESTAMP_QUERY_INSIDE_PASSES);
    for passes in [MAX_CONFIDENCE_PASSES, 0, 1] {
        let mut settings = renderer.restir_gi_settings();
        settings.denoise.confidence_passes = passes;
        renderer
            .set_restir_gi_settings(settings)
            .expect("valid pass count");
        renderer.reset_restir_gi_history();
        run(&device, &mut renderer, &scene, 1);
        let first = renderer.gpu_timings();
        assert_eq!(first.gi_confidence_ms(), None);
        assert_eq!(first.gi_confidence_stages_ms, [0.0; 8]);
        run(&device, &mut renderer, &scene, 2);
        let gpu = renderer.gpu_timings();
        assert_eq!(gpu.gi_confidence_ms().is_some(), timed);
        assert!(
            gpu.gi_confidence_stages_ms[2 + passes as usize..]
                .iter()
                .all(|&ms| ms == 0.0)
        );
        let stamps = gpu.stamps();
        assert!(stamps.iter().all(|stamp| stamp.in_owner));
        if timed {
            // Two retrace stamps, then one boundary on each side of init and one per filter.
            let initial = first.stamps();
            let extra = stamps
                .iter()
                .filter(|s| !initial.iter().any(|f| f.query == s.query))
                .count();
            assert_eq!(extra, 4 + passes as usize);
        }
    }
}

#[test]
#[ignore = "measurement: run explicitly on a card with --ignored --nocapture --test-threads=1"]
fn confidence_cost_table() {
    const WARM: usize = 24;
    const MEASURED: usize = 96;
    let Some(device) = ray_device_or_skip("confidence_cost_table") else {
        return;
    };
    eprintln!("adapter: {}", device.capabilities.adapter_name);
    let median = |values: &mut Vec<f32>| {
        assert!(!values.is_empty(), "the frame has no GPU timing");
        values.sort_by(f32::total_cmp);
        values[values.len() / 2]
    };
    for (width, height) in [(1920, 1080), (2560, 1440)] {
        let mut scene = color_room();
        (scene.lab.width, scene.lab.height) = (width, height);
        let mut pair = [renderer(&scene, false, 5), renderer(&scene, true, 5)];
        let mut last = [0u64; 2];
        let mut times = [Vec::new(), Vec::new()];
        let mut stages = [const { Vec::new() }; 8];
        let mut temporal = [Vec::new(), Vec::new()];
        let mut confidence = Vec::new();
        for renderer in &mut pair {
            renderer.set_gpu_timing(&device, true);
        }
        let eye_x = scene.lab.eye[0];
        for index in 0..WARM + MEASURED {
            // A slow drift: the reprojection and the retrace meet new cells on every frame.
            scene.lab.eye[0] = eye_x + 0.002 * index as f32;
            let frame = scene.lab.as_frame_scene_with_quality(quality());
            for (i, renderer) in pair.iter_mut().enumerate() {
                let output = renderer.render_offscreen(&device, &frame).expect("frame");
                if index + 1 == WARM + MEASURED && i == 1 {
                    confidence_plates::capture(
                        &format!("gi-{width}x{height}"),
                        width,
                        height,
                        &output.pixels,
                    );
                }
                let report = renderer.restir_gi_report();
                assert!(report.active, "ReSTIR GI fell back: {:?}", report.fallback);
                let gpu = renderer.gpu_timings();
                if index >= WARM && gpu.sample_id != 0 && gpu.sample_id != last[i] {
                    last[i] = gpu.sample_id;
                    times[i].push(gpu.frame_ms);
                    temporal[i].push(gpu.gi_temporal_ms);
                    if i == 1 {
                        if device
                            .device
                            .features()
                            .contains(wgpu::Features::TIMESTAMP_QUERY_INSIDE_PASSES)
                        {
                            assert!(gpu.gi_confidence_ms().is_some(), "no retrace stamps");
                        }
                        confidence.extend(gpu.gi_confidence_ms());
                        for (values, ms) in stages.iter_mut().zip(gpu.gi_confidence_stages_ms) {
                            values.push(ms);
                        }
                    } else {
                        assert_eq!(gpu.gi_confidence_ms(), None, "off frame reported a retrace");
                    }
                }
            }
        }
        let (off, on) = (median(&mut times[0]), median(&mut times[1]));
        eprintln!(
            "confidence_cost_table {width}x{height}: frame p50 {off:.3} ms off, {on:.3} ms on, added {:.3} ms",
            on - off
        );
        if !confidence.is_empty() {
            let split = stages.each_mut().map(median);
            assert!(
                split[4..].iter().all(|&ms| ms == 0.0),
                "timed a filter that did not run"
            );
            assert!(pair[1].gpu_timings().stamps().iter().all(|stamp| stamp.in_owner));
            let [before, after] = temporal.each_mut().map(median);
            eprintln!(
                "confidence dispatch p50 (ms) {width}x{height}: retrace {:.4}, init {:.4}, filters {:.4?}, \
                 total {:.4}, temporal {before:.4} off / {after:.4} on (delta {:.4}), {} samples",
                split[0],
                split[1],
                &split[2..],
                median(&mut confidence),
                after - before,
                confidence.len()
            );
        }
    }
}

/// Light switch while moving across the incomplete cells at the right and bottom edges.
#[test]
fn confidence_light_switch_plates() {
    let Some(device) = ray_device_or_skip("confidence_light_switch_plates") else {
        return;
    };
    let mut scene = color_room();
    (scene.lab.width, scene.lab.height) = (643, 367);
    let mut renderer = renderer(&scene, true, 5);
    for index in 0..40 {
        scene.lab.eye[0] += 0.002;
        if index == 32 {
            scene.lab.directional.illuminance = 0.0;
        }
        let frame = scene.lab.as_frame_scene_with_quality(quality());
        let output = renderer.render_offscreen(&device, &frame).expect("frame");
        assert!(renderer.restir_gi_report().active);
        if matches!(index, 31 | 32 | 33 | 39) {
            confidence_plates::capture(
                &format!("switch-{index}"),
                output.width,
                output.height,
                &output.pixels,
            );
        }
    }
}
