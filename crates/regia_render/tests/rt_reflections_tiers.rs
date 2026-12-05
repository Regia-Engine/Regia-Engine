// SPDX-License-Identifier: MPL-2.0
//! Ray-traced reflections, part 3: cost, tiers and look plates (ADR-10233,
//! `book/agents/rt-reflections.md`).
//!
//! A row of coloured boxes stands on a floor of four metal strips (perceptual roughness 0.05,
//! 0.2, 0.35 and 0.5) and one glossy dielectric strip, so the cutoffs 0.3, 0.4 and 0.6 trace
//! two, four and all five strips. A magenta box floats above the top of the frame: only the trace
//! reflects it. The fallback test runs on every adapter: a device without
//! hardware ray queries (a GTX 1080, or lavapipe without `VK_KHR_ray_query`) draws the off
//! frame byte for byte with the profile's request on. The cost table and the plates are
//! measurements for a real card (`--include-ignored --nocapture`), printed, never asserted.

use regia_render::{
    DirectionalLightUniform, FrameQuality, FrameRenderer, LabMaterial, LabMesh, LabScene, PostSettings,
    RenderDevice, RenderProfile, RenderProfilePreset, RtReflectionsPlacement, RtReflectionsReason,
    RtReflectionsSettings, box_mesh, translate_mesh,
};

/// The floor strips: (perceptual roughness, metallic), front to back across the view.
const STRIPS: [(f32, f32); 5] = [(0.05, 1.0), (0.2, 1.0), (0.35, 1.0), (0.5, 1.0), (0.1, 0.0)];
/// Width of one strip along x, metres.
const STRIP_W: f32 = 3.0;

/// The plate scene at `width` x `height`.
fn scene(width: u32, height: u32) -> LabScene {
    let mut materials = Vec::new();
    let mut meshes = Vec::new();
    let x0 = -STRIP_W * (STRIPS.len() as f32 - 1.0) * 0.5;
    for (i, &(roughness, metallic)) in STRIPS.iter().enumerate() {
        materials.push(LabMaterial {
            base_color: if metallic > 0.5 {
                [0.75, 0.75, 0.75, 1.0]
            } else {
                [0.08, 0.08, 0.1, 1.0]
            },
            metallic,
            roughness,
            ..LabMaterial::default()
        });
        let (v, idx) = box_mesh([STRIP_W * 0.5, 0.05, 20.0]);
        meshes.push(LabMesh {
            vertices: translate_mesh(&v, [x0 + STRIP_W * i as f32, -0.05, 0.0]),
            indices: idx,
            material: i,
            ..LabMesh::unskinned()
        });
    }
    let mut add = |color: [f32; 3], emissive: f32, half: [f32; 3], at: [f32; 3]| {
        let material = materials.len();
        materials.push(LabMaterial {
            base_color: [color[0], color[1], color[2], 1.0],
            roughness: 0.8,
            emissive: if emissive > 0.0 { color } else { [0.0; 3] },
            emissive_intensity: emissive,
            ..LabMaterial::default()
        });
        let (v, idx) = box_mesh(half);
        meshes.push(LabMesh {
            vertices: translate_mesh(&v, at),
            indices: idx,
            material,
            ..LabMesh::unskinned()
        });
    };
    add([0.9, 0.05, 0.05], 0.0, [0.8, 0.8, 0.8], [-6.0, 0.8, -3.0]);
    add([0.05, 0.8, 0.1], 0.0, [0.6, 1.4, 0.6], [-3.0, 1.4, -4.0]);
    add([0.1, 0.2, 0.9], 0.0, [0.9, 0.5, 0.9], [0.0, 0.5, -2.5]);
    add([0.9, 0.9, 0.85], 0.0, [0.3, 2.5, 0.3], [3.0, 2.5, -5.0]);
    add([1.0, 0.75, 0.2], 4.0, [0.5, 0.5, 0.5], [6.0, 1.5, -3.5]);
    // Above the top of the frame (its lowest face sits about 1.5 degrees over the top edge), so
    // screen-space reflections cannot see it; its mirror image lands on the 0.2 strip near the
    // bottom left, which only the trace fills.
    add([0.85, 0.1, 0.8], 0.0, [2.0, 0.9, 1.5], [-10.0, 10.1, -9.0]);
    LabScene {
        width,
        height,
        eye: [0.0, 3.0, 11.0],
        target: [0.0, 0.6, -2.0],
        fov_y: 0.9,
        near: 0.1,
        far: 200.0,
        depth_prepass: true,
        directional_shadows: true,
        ibl: false,
        exposure_ev: 12.0,
        ambient_lux: 2_000.0,
        double_sided: false,
        post: None,
        directional: DirectionalLightUniform::new([0.4, -1.0, -0.3], [1.0; 3], 20_000.0),
        local_lights: Vec::new(),
        materials,
        meshes,
    }
}

/// `frames` frames of `lab` with `preset`'s frame quality and the post stack (linear HDR); the
/// last frame's pixels. `moving` moves the eye a little every frame (a held view would reuse its
/// screen passes); `on_frame` sees each frame's renderer after it was drawn.
fn draw_frames(
    device: &RenderDevice,
    renderer: &mut FrameRenderer,
    lab: &LabScene,
    preset: RenderProfilePreset,
    frames: usize,
    moving: Option<usize>,
    mut on_frame: impl FnMut(usize, &FrameRenderer),
) -> Vec<u8> {
    let post = PostSettings::default();
    let quality = FrameQuality::from_profile(&RenderProfile::from_preset(preset));
    let mut pixels = Vec::new();
    for i in 0..frames {
        let mut moved = lab.clone();
        if let Some(base) = moving {
            moved.eye[0] += 0.01 * (base + i + 1) as f32;
        }
        let mut frame = moved.as_frame_scene_with_quality(quality);
        frame.post = Some(&post);
        pixels = renderer.render_offscreen(device, &frame).expect("frame").pixels;
        on_frame(i, renderer);
    }
    pixels
}

fn has_ray_queries(device: &RenderDevice) -> bool {
    device
        .device
        .features()
        .contains(wgpu::Features::EXPERIMENTAL_RAY_QUERY)
}

/// ADR-10233's "ray queries required": a profile that asks for the pass on a device without
/// hardware ray queries draws the off frame byte for byte, dispatches and makes nothing, and
/// says `rt_unsupported`. On an adapter without ray queries (the GTX 1080 row) the device that
/// asked for them is used; where the adapter has them, the plain device (which never asks).
#[test]
fn rt_reflections_profile_on_without_ray_queries_is_the_off_frame() {
    let asked = RenderDevice::headless_with_ray_queries().expect("device");
    let adapter = asked.adapter.get_info().name;
    let device = if has_ray_queries(&asked) {
        println!("adapter: {adapter} has ray queries: the fallback runs on the plain device");
        RenderDevice::shared_headless().expect("plain device")
    } else {
        println!("adapter: {adapter} has no ray queries: the device that asked for them draws");
        asked
    };
    assert!(!has_ray_queries(&device));
    let lab = scene(320, 180);
    let preset = RenderProfilePreset::DesktopUltra;
    let mut profile = RenderProfile::from_preset(preset);
    profile.rt_reflections = true;
    let mut off = FrameRenderer::new();
    let mut on = FrameRenderer::new();
    assert!(on.sync_profile_rt_reflections(profile.rt_reflections));
    let off_pixels = draw_frames(&device, &mut off, &lab, preset, 4, None, |_, _| {});
    let on_pixels = draw_frames(&device, &mut on, &lab, preset, 4, None, |_, _| {});
    let report = on.rt_reflections_report();
    assert!(report.settings.on, "the switch stays on");
    assert!(!report.active);
    assert_eq!(report.reason, Some(RtReflectionsReason::Unsupported));
    assert_eq!(report.dispatches, 0);
    assert_eq!(report.composites, 0);
    assert_eq!(report.denoise_dispatches, 0);
    assert_eq!(report.resource_builds, 0);
    let graph = on.graph_report();
    assert!(
        graph.dispatch.inactive.contains(&"rt_reflections"),
        "{:?}",
        graph.dispatch
    );
    assert!(!graph.dispatch.recorded.contains(&"rt_reflections"));
    assert_eq!(graph.dispatch.violations, 0, "{:?}", graph.dispatch);
    let differing = off_pixels.iter().zip(&on_pixels).filter(|(a, b)| a != b).count();
    assert_eq!(off_pixels.len(), on_pixels.len());
    assert_eq!(differing, 0, "the fallback frame is the off frame");
    println!("fallback: rt_unsupported, 0 dispatches, 0 resources, frame identical to off");
}

/// Median of `values` (0 for none).
fn median(values: &mut [f64]) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    values.sort_by(f64::total_cmp);
    values[values.len() / 2]
}

/// The pass's cost per tier row on this adapter: 1080p and 1440p, half resolution, cutoffs
/// 0.3 / 0.4 / 0.6, denoised (the shipped knobs), Desktop Ultra's and Desktop High's frame
/// quality, against the same frame with the switch off. Modes interleave per round on one card;
/// the GPU column is the median of `gpu_timings().frame_ms` over the counted frames.
#[test]
#[ignore = "a measurement for a real adapter (ADR-10233, docs/perf-log.md)"]
fn rt_reflections_cost_per_tier() {
    let device = RenderDevice::headless_with_ray_queries().expect("device");
    let has_rq = has_ray_queries(&device);
    let info = device.adapter.get_info();
    println!(
        "adapter: {} ({:?}, driver {} {}), ray queries: {has_rq}",
        info.name, info.backend, info.driver, info.driver_info
    );
    let cutoffs: &[f32] = if has_rq { &[0.3, 0.4, 0.6] } else { &[] };
    let (rounds, frames) = (6usize, 16usize);
    println!(
        "| tier | size | cutoff | gpu frame off | gpu frame on | pass (on - off) | traced dispatches | denoise dispatches |"
    );
    println!("|---|---|---|---|---|---|---|---|");
    for preset in [
        RenderProfilePreset::DesktopUltra,
        RenderProfilePreset::DesktopHigh,
    ] {
        for (width, height) in [(1920u32, 1080u32), (2560, 1440)] {
            let lab = scene(width, height);
            let mut modes: Vec<Option<f32>> = vec![None];
            modes.extend(cutoffs.iter().copied().map(Some));
            let mut renderers: Vec<FrameRenderer> = modes
                .iter()
                .map(|mode| {
                    let mut renderer = FrameRenderer::new();
                    renderer.set_gpu_timing(&device, true);
                    if let Some(cutoff) = mode {
                        renderer
                            .set_rt_reflections(RtReflectionsSettings {
                                on: true,
                                roughness_cutoff: *cutoff,
                                ..RtReflectionsSettings::default()
                            })
                            .expect("valid settings");
                    }
                    renderer
                })
                .collect();
            let mut samples: Vec<Vec<f64>> = vec![Vec::new(); modes.len()];
            for round in 0..rounds {
                for (m, renderer) in renderers.iter_mut().enumerate() {
                    let counted = &mut samples[m];
                    draw_frames(
                        &device,
                        renderer,
                        &lab,
                        preset,
                        frames,
                        Some(round * frames),
                        |i, r| {
                            // The first round and the first half of every run warm up.
                            if round > 0 && i >= frames / 2 {
                                counted.push(f64::from(r.gpu_timings().frame_ms));
                            }
                        },
                    );
                }
            }
            let off = median(&mut samples[0]);
            for (m, mode) in modes.iter().enumerate() {
                let gpu = median(&mut samples[m]);
                let report = renderers[m].rt_reflections_report();
                match mode {
                    None => println!(
                        "| {} | {width}x{height} | off | {off:.3} ms | - | - | 0 | 0 |",
                        preset.name()
                    ),
                    Some(cutoff) => {
                        assert!(
                            report.reason.is_none() || report.active,
                            "{} {cutoff}: {:?}",
                            preset.name(),
                            report.reason
                        );
                        println!(
                            "| {} | {width}x{height} | {cutoff} | {off:.3} ms | {gpu:.3} ms | {:+.3} ms | {} | {} |",
                            preset.name(),
                            gpu - off,
                            report.dispatches,
                            report.denoise_dispatches
                        );
                    }
                }
            }
        }
    }
    if !has_rq {
        println!("no ray queries: only the off rows; the pass falls back (rt_unsupported)");
    }
}

/// The off/on plate pairs for a by-eye look comparison:
/// `$REGIA_PLATES_DIR/rt_reflections_{ultra_off,ultra_on,high_off,high_on}.png` at 1920x1080,
/// the profile's request through `FrameRenderer::sync_profile_rt_reflections` (as the runtime
/// applies it), 48 frames still so the denoiser's history settles.
#[test]
#[ignore = "writes look plates for a real adapter (ADR-10233)"]
fn rt_reflections_look_plates() {
    let Some(dir) = std::env::var_os("REGIA_PLATES_DIR") else {
        println!("skipped: REGIA_PLATES_DIR is not set");
        return;
    };
    let device = RenderDevice::headless_with_ray_queries().expect("device");
    let has_rq = has_ray_queries(&device);
    println!(
        "adapter: {}, ray queries {has_rq}",
        device.adapter.get_info().name
    );
    let lab = scene(1920, 1080);
    for preset in [
        RenderProfilePreset::DesktopUltra,
        RenderProfilePreset::DesktopHigh,
    ] {
        assert!(RtReflectionsPlacement::for_preset(preset).offered());
        for request in [false, true] {
            let mut profile = RenderProfile::from_preset(preset);
            profile.rt_reflections = request;
            let mut renderer = FrameRenderer::new();
            renderer.sync_profile_rt_reflections(profile.rt_reflections);
            // Still for the plate, but moving by a hair until the last frames so a held static
            // screen does not stop the trace before the history is long.
            draw_frames(&device, &mut renderer, &lab, preset, 40, Some(0), |_, _| {});
            let mut still = lab.clone();
            still.eye[0] += 0.01 * 41.0;
            let pixels = draw_frames(&device, &mut renderer, &still, preset, 8, None, |_, _| {});
            let report = renderer.rt_reflections_report();
            let tier = if preset == RenderProfilePreset::DesktopHigh {
                "high"
            } else {
                "ultra"
            };
            let name = format!("rt_reflections_{tier}_{}.png", if request { "on" } else { "off" });
            let path = std::path::Path::new(&dir).join(&name);
            let file = std::fs::File::create(&path).unwrap_or_else(|err| panic!("{}: {err}", path.display()));
            let mut encoder = png::Encoder::new(std::io::BufWriter::new(file), lab.width, lab.height);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder.write_header().expect("png header");
            writer.write_image_data(&pixels).expect("png data");
            println!(
                "{name}: on {}, active {}, reason {:?}, dispatches {}, history {}",
                report.settings.on,
                report.active,
                report.reason.map(RtReflectionsReason::code),
                report.dispatches,
                report.history_frames
            );
        }
    }
}
