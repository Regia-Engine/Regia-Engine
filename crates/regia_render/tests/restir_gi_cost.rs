// SPDX-License-Identifier: MPL-2.0
//! ReSTIR GI cost and the numbers behind its two open questions (ADR-10164).
//!
//! Three explicit measurements (`--ignored --nocapture --test-threads=1`), none with a
//! wall-clock assertion:
//!
//! - `restir_gi_cost_table`: GPU timestamps of interleaved frames with the switch off and on, on
//!   one device, per preset tier and output size, with the rays per frame and the exact bytes
//!   held ([`regia_render::FrameRenderer::restir_gi_memory`]). A software adapter prints why it
//!   skips. A device without ray queries measures the fallback: the same frame and no ReSTIR GI
//!   allocation.
//! - `restir_gi_hit_albedo_error_is_measured`: the indirect light of a room whose surfaces carry
//!   an albedo texture, against the same room with that albedo as the per-draw factor.
//! - `restir_gi_spatial_reuse_energy_is_measured`: mean indirect light with 0, 4 and 8 spatial
//!   taps on a held view.
//!
//! `restir_gi_memory_matches_a_live_frame` is not ignored: on any ray-query device (lavapipe
//! included) the memory report of real frames equals the device wrapper's own creation events.

use regia_render::restir_gi::{RestirGiFallback, RestirGiGpu, RestirGiSettings};
use regia_render::{
    FramePathKind, FrameQuality, FrameRenderer, GiMode, LabTexture, RenderDevice, RenderProfile,
    RenderProfilePreset, take_frame_path_events, trace_frame_path,
};
use regia_test_utils::gi_scenes::{GiScene, color_room, trench};

const WARM_FRAMES: u32 = 24;
const MEASURED_FRAMES: u32 = 48;

fn ray_queries(device: &RenderDevice) -> bool {
    let features = device.device.features();
    features.contains(wgpu::Features::EXPERIMENTAL_RAY_QUERY) && features.contains(wgpu::Features::SHADER_F16)
}

fn software(device: &RenderDevice) -> bool {
    let info = device.adapter.get_info();
    info.device_type == wgpu::DeviceType::Cpu || info.name.to_ascii_lowercase().contains("llvmpipe")
}

fn describe(device: &RenderDevice) -> String {
    let info = device.adapter.get_info();
    format!(
        "{} ({:?}, {:?}, driver {} {})",
        info.name, info.backend, info.device_type, info.driver, info.driver_info
    )
}

fn renderer(scene: &GiScene) -> FrameRenderer {
    let mut renderer = FrameRenderer::new();
    renderer.set_ddgi_settings(scene.ddgi.clone());
    renderer.set_ddgi_enabled(Some(true));
    renderer
}

/// A preset's own frame quality with what ReSTIR GI needs forced on: one depth sample and the
/// probe field (its hit radiance). Returns the quality and what was forced.
fn tier_quality(preset: RenderProfilePreset, restir: bool) -> (FrameQuality, String) {
    let mut q = FrameQuality::from_profile(&RenderProfile::from_preset(preset));
    let mut forced = Vec::new();
    if q.msaa_samples != 1 {
        forced.push(format!("msaa {}->1", q.msaa_samples));
        q.msaa_samples = 1;
    }
    if q.gi != GiMode::Probes || !q.gi_probes {
        forced.push("probes on".to_owned());
        q.gi = GiMode::Probes;
        q.gi_probes = true;
    }
    q.baked_gi = false;
    q.restir_gi = restir;
    (
        q,
        if forced.is_empty() {
            "-".to_owned()
        } else {
            forced.join(", ")
        },
    )
}

fn median(values: &mut [f32]) -> f32 {
    if values.is_empty() {
        return f32::NAN;
    }
    values.sort_by(f32::total_cmp);
    values[values.len() / 2]
}

#[derive(Default)]
struct Samples {
    last_id: u64,
    frame: Vec<f32>,
    forward: Vec<f32>,
}

impl Samples {
    fn take(&mut self, renderer: &FrameRenderer) {
        let gpu = renderer.gpu_timings();
        if gpu.sample_id != 0 && gpu.sample_id != self.last_id {
            self.last_id = gpu.sample_id;
            self.frame.push(gpu.frame_ms);
            self.forward.push(gpu.forward_ms);
        }
    }
}

fn sizes() -> Vec<(u32, u32)> {
    let text = std::env::var("REGIA_RESTIR_GI_COST_SIZES")
        .unwrap_or_else(|_| "1920x1080,2560x1440,3840x2160".to_owned());
    text.split(',')
        .filter_map(|s| {
            let (w, h) = s.trim().split_once('x')?;
            Some((w.parse().ok()?, h.parse().ok()?))
        })
        .collect()
}

/// Bytes of one reservoir buffer at `size`: the largest single buffer the feature binds.
fn reservoir_bytes(size: (u32, u32)) -> u64 {
    60 * u64::from(size.0) * u64::from(size.1)
}

/// Acceptance (bounded cost, ADR-10164): reservoirs pack to 60 bytes (omitting fields dead across
/// pass boundaries), denoiser history packs to 24 bytes, `frame_input` is eliminated, and Phase-2
/// denoiser scratch aliases onto the dead temporal reservoir buffer (204 B/px in `RestirGiGpu`,
/// 232 B/px including `DepthGBuffer`, down from 480 B/px). This test pins the bytes-per-pixel at
/// the three cost-table resolutions so a later widening fails here before it ships.
#[test]
fn restir_gi_reservoir_packing_reduces_bytes_per_pixel() {
    const OLD_SAMPLER_BYTES_PER_PX: u64 = 3 * 96 + 160;
    const PACKED_RESERVOIR_BYTES: u64 = 60;
    const DENOISE_HISTORY_BYTES: u64 = 24;
    const RESERVOIR_BUFFERS: u64 = 3;
    const GBUFFER_BYTES_PER_PX: u64 = 28;
    const SAMPLER_BYTES_PER_PX: u64 = RESERVOIR_BUFFERS * PACKED_RESERVOIR_BYTES + DENOISE_HISTORY_BYTES;
    const _: () = assert!(SAMPLER_BYTES_PER_PX + GBUFFER_BYTES_PER_PX <= 240);
    for (width, height) in [(1920u32, 1080u32), (2560u32, 1440u32), (3840u32, 2160u32)] {
        let pixels = u64::from(width) * u64::from(height);
        let old_block = u64::from(width.div_ceil(2)) * u64::from(height.div_ceil(2)) * 16;
        let packed = RestirGiGpu::bytes_at(width, height);
        let expected = pixels * SAMPLER_BYTES_PER_PX;
        let unpacked = pixels * OLD_SAMPLER_BYTES_PER_PX + old_block;
        assert_eq!(
            packed, expected,
            "{width}x{height}: held bytes must use the 204 B/px compact layout"
        );
        assert!(
            packed < unpacked,
            "{width}x{height}: packing must reduce the held bytes"
        );
        assert!(
            packed + pixels * GBUFFER_BYTES_PER_PX <= pixels * 240,
            "{width}x{height}: total per-pixel bytes must stay within ADR-10164's 240 B/px target"
        );
        let saved = unpacked - packed;
        eprintln!(
            "{width}x{height}: reservoir {PACKED_RESERVOIR_BYTES} B/px, history {DENOISE_HISTORY_BYTES} B/px, \
             sampler {packed} B total ({saved} B saved vs 480 B/px baseline)"
        );
    }
}

#[test]
#[ignore = "measurement: run explicitly on a card with --ignored --nocapture --test-threads=1"]
fn restir_gi_cost_table() {
    let device = RenderDevice::headless_with_ray_queries().expect("a device");
    eprintln!("restir_gi_cost_table: adapter {}", describe(&device));
    if software(&device) {
        eprintln!(
            "restir_gi_cost_table: skipped: {} is a software adapter; its timestamps are CPU time, \
             not a GPU cost. Run on a card.",
            device.capabilities.adapter_name
        );
        return;
    }
    let rq = ray_queries(&device);
    if !device.capabilities.timestamp_query {
        eprintln!("restir_gi_cost_table: no timestamp queries on this backend: the ms columns read NaN");
    }
    let limits = device.device.limits();
    eprintln!(
        "ray queries + hit-vertex return: {rq}; timestamp queries: {}; max_buffer_size {} MiB; \
         max_storage_buffer_binding_size {} MiB",
        device.capabilities.timestamp_query,
        limits.max_buffer_size >> 20,
        limits.max_storage_buffer_binding_size >> 20
    );
    let mut rows = vec![
        "| tier | output | internal lookup | forced | off frame ms | on frame ms | delta frame ms | delta forward-span ms \
         | rays/frame | held MiB | path |"
            .to_owned(),
        "|---|---|---|---|---|---|---|---|---|---|---|".to_owned(),
    ];
    let spatial: Vec<u32> = std::env::var("REGIA_RESTIR_GI_COST_TAPS")
        .ok()
        .map(|t| t.split(',').filter_map(|v| v.trim().parse().ok()).collect())
        .unwrap_or_else(|| vec![4]);
    for size in sizes() {
        if rq
            && (reservoir_bytes(size) > limits.max_buffer_size
                || reservoir_bytes(size) > limits.max_storage_buffer_binding_size)
        {
            eprintln!(
                "{}x{}: skipped: one reservoir buffer is {} MiB, above this device's buffer limits",
                size.0,
                size.1,
                reservoir_bytes(size) >> 20
            );
            rows.push(format!(
                "| all | {}x{} | - | - | - | - | - | - | - | - | skipped: reservoir buffer {} MiB exceeds device limits |",
                size.0,
                size.1,
                reservoir_bytes(size) >> 20
            ));
            continue;
        }
        for preset in [
            RenderProfilePreset::DesktopLow,
            RenderProfilePreset::DesktopHigh,
            RenderProfilePreset::DesktopUltra,
        ] {
            for &taps in &spatial {
                let mut scene = color_room();
                scene.lab.width = size.0;
                scene.lab.height = size.1;
                let (q_off, forced) = tier_quality(preset, false);
                let (q_on, _) = tier_quality(preset, true);
                let mut off = renderer(&scene);
                let mut on = renderer(&scene);
                on.set_restir_gi_settings(RestirGiSettings {
                    spatial_taps: taps,
                    ..RestirGiSettings::default()
                })
                .expect("settings");
                off.set_gpu_timing(&device, true);
                on.set_gpu_timing(&device, true);
                let (mut s_off, mut s_on) = (Samples::default(), Samples::default());
                let eye = scene.lab.eye;
                for index in 0..WARM_FRAMES + MEASURED_FRAMES {
                    // A slow sideways drift: reprojection and validation do real work each frame.
                    let mut lab = scene.lab.clone();
                    lab.eye[0] = eye[0] + 0.002 * index as f32;
                    let frame_off = lab.as_frame_scene_with_quality(q_off);
                    let frame_on = lab.as_frame_scene_with_quality(q_on);
                    off.render_offscreen(&device, &frame_off).expect("off frame");
                    on.render_offscreen(&device, &frame_on).expect("on frame");
                    if index >= WARM_FRAMES {
                        s_off.take(&off);
                        s_on.take(&on);
                    }
                }
                let report = on.restir_gi_report();
                let memory = on.restir_gi_memory();
                let (off_ms, on_ms) = (median(&mut s_off.frame), median(&mut s_on.frame));
                let (off_fw, on_fw) = (median(&mut s_off.forward), median(&mut s_on.forward));
                let rays = report.work.map_or(0, |w| w.rays);
                let path = if report.active {
                    format!("restir_gi, {taps} taps")
                } else {
                    format!(
                        "fallback: {}",
                        report.fallback.map_or("none", RestirGiFallback::as_str)
                    )
                };
                rows.push(format!(
                    "| {} | {}x{} | {}x{} | {forced} | {off_ms:.3} | {on_ms:.3} | {:.3} | {:.3} | {rays} | {:.1} | {path} |",
                    preset.name(),
                    size.0,
                    size.1,
                    report.size.0,
                    report.size.1,
                    on_ms - off_ms,
                    on_fw - off_fw,
                    memory.total_bytes() as f64 / (1024.0 * 1024.0),
                ));
                eprintln!("{}", rows.last().expect("row"));
                if rq {
                    assert!(
                        report.active,
                        "{preset:?} {size:?}: ReSTIR GI did not run: {report:?}"
                    );
                    assert!(
                        report.total_work.rays > 0,
                        "no ray counters completed: {report:?}"
                    );
                    assert_eq!(memory.buffers(), 10, "{memory:#?}");
                    assert_eq!(memory.textures(), 4, "{memory:#?}");
                } else {
                    assert!(!report.active);
                    assert!(
                        matches!(
                            report.fallback,
                            Some(RestirGiFallback::NoRayQuery | RestirGiFallback::NoVertexReturn)
                        ),
                        "{report:?}"
                    );
                    assert_eq!(
                        memory.total_bytes(),
                        0,
                        "the fallback allocates nothing: {memory:#?}"
                    );
                    assert_eq!(off.restir_gi_memory().total_bytes(), 0);
                }
            }
        }
    }
    eprintln!(
        "\nReSTIR GI cost on {} ({} measured frames per row, interleaved off/on):\n{}",
        describe(&device),
        MEASURED_FRAMES,
        rows.join("\n")
    );
}

fn small(mut scene: GiScene) -> GiScene {
    scene.lab.width = 80;
    scene.lab.height = 48;
    scene.ddgi.screen_max = [40, 24];
    scene
}

fn base_quality(restir: bool) -> FrameQuality {
    let mut q = FrameQuality::from_profile(&RenderProfile::from_preset(RenderProfilePreset::DesktopHigh));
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
    // The many-light sampler owns a depth G-buffer with the same labels.
    q.many_light_sampling = false;
    q.gi = GiMode::Probes;
    q.gi_probes = true;
    q.restir_gi = restir;
    q
}

fn luminance(rgb: [f32; 3]) -> f64 {
    0.2126 * f64::from(rgb[0]) + 0.7152 * f64::from(rgb[1]) + 0.0722 * f64::from(rgb[2])
}

/// Mean HDR luminance of the last `averaged` of `frames` frames.
fn mean_luminance(
    device: &RenderDevice,
    renderer: &mut FrameRenderer,
    lab: &regia_render::LabScene,
    quality: FrameQuality,
    frames: u32,
    averaged: u32,
) -> f64 {
    let frame = lab.as_frame_scene_with_quality(quality);
    let (mut sum, mut count) = (0.0, 0u64);
    for index in 0..frames {
        let capture = index + averaged >= frames;
        if capture {
            renderer.request_hdr_capture();
        }
        renderer.render_offscreen(device, &frame).expect("frame");
        if capture {
            let hdr = renderer
                .take_hdr_capture(device)
                .expect("read back")
                .expect("HDR capture");
            sum += hdr.rgb.iter().map(|p| luminance(*p)).sum::<f64>();
            count += hdr.rgb.len() as u64;
        }
    }
    sum / count.max(1) as f64
}

fn ray_device_or_skip(test: &str) -> Option<RenderDevice> {
    let device = RenderDevice::headless_with_ray_queries().expect("a device");
    if ray_queries(&device) {
        Some(device)
    } else {
        eprintln!(
            "{test}: skipped: {} has no ray queries with hit-vertex return",
            device.capabilities.adapter_name
        );
        None
    }
}

/// Question 1 (constant per-draw hit base color). Every surface of the color room gets a flat
/// albedo texture of `TEXEL` under a white factor; the control has no texture and that same
/// albedo as its factor. The eye sees the same surfaces either way, so the frames differ only
/// where a ray's hit reads the per-draw factor instead of the texture.
#[test]
#[ignore = "measurement: run explicitly on a ray-query device with --ignored --nocapture"]
fn restir_gi_hit_albedo_error_is_measured() {
    let Some(device) = ray_device_or_skip("restir_gi_hit_albedo_error_is_measured") else {
        return;
    };
    eprintln!("adapter {}", describe(&device));
    // sRGB 128 decodes to linear 0.2158.
    const TEXEL: u8 = 128;
    let linear = {
        let c = f32::from(TEXEL) / 255.0;
        ((c + 0.055) / 1.055).powf(2.4)
    };
    for mut scene in [small(color_room()), small(trench())] {
        let name = scene.name;
        let mut factor = scene.lab.clone();
        for material in &mut factor.materials {
            material.base_color = [linear, linear, linear, 1.0];
            material.albedo = None;
        }
        for material in &mut scene.lab.materials {
            material.base_color = [1.0, 1.0, 1.0, 1.0];
            material.albedo = Some(LabTexture {
                width: 2,
                height: 2,
                rgba: [TEXEL, TEXEL, TEXEL, 255].repeat(4),
            });
        }
        let textured = &scene.lab;
        let mut rows = Vec::new();
        for (label, restir) in [("probes", false), ("restir_gi", true)] {
            let with_factor = mean_luminance(
                &device,
                &mut renderer(&scene),
                &factor,
                base_quality(restir),
                72,
                8,
            );
            let with_texture = mean_luminance(
                &device,
                &mut renderer(&scene),
                textured,
                base_quality(restir),
                72,
                8,
            );
            rows.push((label, with_factor, with_texture));
        }
        // The direct light is the same in all four frames: subtract it to compare indirect light.
        let mut direct_lab = factor.clone();
        direct_lab.ambient_lux = 0.0;
        let mut direct_quality = base_quality(false);
        direct_quality.gi = GiMode::Ambient;
        direct_quality.gi_probes = false;
        let mut plain = FrameRenderer::new();
        plain.set_ddgi_enabled(Some(false));
        let direct = mean_luminance(&device, &mut plain, &direct_lab, direct_quality, 8, 4);
        for (label, with_factor, with_texture) in rows {
            let (truth, test) = (with_factor - direct, with_texture - direct);
            let ratio = test / truth;
            eprintln!(
                "hit albedo, {name}, {label}: albedo {linear:.4} as texture under a white factor: mean frame \
                 luminance {with_texture:.4} vs {with_factor:.4} with the albedo as the factor (direct {direct:.4}); \
                 indirect {test:.4} vs {truth:.4} = x{ratio:.3}",
            );
            assert!(with_factor.is_finite() && with_texture.is_finite() && with_factor > 0.0);
            if label == "restir_gi" {
                // A dark albedo texture under a white base factor must read the same indirect
                // response as the albedo carried in the factor: the hit has to sample the
                // material response, not the white base factor. Until the hit samples the
                // texture this ratio sits far from 1 (the base factor is read instead).
                assert!(
                    (ratio - 1.0).abs() < 0.05,
                    "{name}: ReSTIR GI indirect ratio {ratio:.3} is outside the 5% bound"
                );
            }
        }
    }
}

/// Question 2 (biased spatial normalization). A held view converges, then the mean frame
/// luminance of 0, 4 and 8 spatial taps is compared: an unbiased combination keeps the mean.
#[test]
#[ignore = "measurement: run explicitly on a ray-query device with --ignored --nocapture"]
fn restir_gi_spatial_reuse_energy_is_measured() {
    let Some(device) = ray_device_or_skip("restir_gi_spatial_reuse_energy_is_measured") else {
        return;
    };
    eprintln!("adapter {}", describe(&device));
    for scene in [small(color_room()), small(trench())] {
        let mut direct_lab = scene.lab.clone();
        direct_lab.ambient_lux = 0.0;
        let mut direct_quality = base_quality(false);
        direct_quality.gi = GiMode::Ambient;
        direct_quality.gi_probes = false;
        let mut plain = FrameRenderer::new();
        plain.set_ddgi_enabled(Some(false));
        let direct = mean_luminance(&device, &mut plain, &direct_lab, direct_quality, 8, 4);
        let probes = mean_luminance(
            &device,
            &mut renderer(&scene),
            &scene.lab,
            base_quality(false),
            96,
            32,
        );
        let mut base = None;
        for taps in [0u32, 4, 8] {
            let mut r = renderer(&scene);
            r.set_restir_gi_settings(RestirGiSettings {
                spatial_taps: taps,
                ..RestirGiSettings::default()
            })
            .expect("settings");
            let mean = mean_luminance(&device, &mut r, &scene.lab, base_quality(true), 96, 32);
            assert!(r.restir_gi_report().active, "{:?}", r.restir_gi_report());
            let indirect = mean - direct;
            let reference = *base.get_or_insert(indirect);
            eprintln!(
                "spatial reuse, {}, {taps} taps: mean frame luminance {mean:.4} (direct {direct:.4}, probe path \
                 {probes:.4}); indirect {indirect:.4} = x{:.4} of 0 taps, x{:.4} of the probe path",
                scene.name,
                indirect / reference,
                indirect / (probes - direct)
            );
            assert!(mean.is_finite() && mean > 0.0);
        }
    }
}

/// ADR-10164 on the production path: after real frames, the memory report's rows are exactly
/// the buffers and textures the device wrapper saw created under ReSTIR GI's labels, and a
/// frame that falls back afterwards still reports them (they are still held).
#[test]
fn restir_gi_memory_matches_a_live_frame() {
    let Some(device) = ray_device_or_skip("restir_gi_memory_matches_a_live_frame") else {
        return;
    };
    check_live_memory(&device, false);
    check_live_memory(&device, true);
}

fn check_live_memory(device: &RenderDevice, confidence: bool) {
    let scene = small(color_room());
    let mut renderer = renderer(&scene);
    let mut settings = RestirGiSettings::default();
    settings.denoise.confidence = confidence;
    renderer
        .set_restir_gi_settings(settings)
        .expect("memory settings");
    assert_eq!(renderer.restir_gi_memory().total_bytes(), 0);
    trace_frame_path(true);
    let on = scene.lab.as_frame_scene_with_quality(base_quality(true));
    for _ in 0..3 {
        renderer.render_offscreen(device, &on).expect("frame");
    }
    let events = take_frame_path_events();
    trace_frame_path(false);
    let report = renderer.restir_gi_report();
    assert!(report.active, "{report:?}");
    let memory = renderer.restir_gi_memory();
    let created = |kind: FramePathKind| -> (u64, u64) {
        let rows: Vec<_> = events
            .iter()
            .filter(|e| {
                e.kind == kind && (e.label.starts_with("restir gi") || e.label.starts_with("restir di"))
            })
            .collect();
        (rows.len() as u64, rows.iter().map(|e| e.bytes).sum())
    };
    assert_eq!(
        (memory.buffers(), memory.buffer_bytes()),
        created(FramePathKind::Buffer),
        "{memory:#?}"
    );
    assert_eq!(
        (memory.textures(), memory.texture_bytes()),
        created(FramePathKind::Texture),
        "{memory:#?}"
    );
    // History confidence adds its cells and their parameter block.
    let buffers = if confidence { 12 } else { 10 };
    assert_eq!((memory.buffers(), memory.textures()), (buffers, 4));
    // Each row is one created object of that label and size.
    for row in &memory.allocations {
        assert!(
            events
                .iter()
                .any(|e| e.label == row.label && e.bytes == row.bytes),
            "no creation event for {row:?}"
        );
    }
    // Switching the feature off keeps the objects, and the report keeps saying so.
    let off = scene.lab.as_frame_scene_with_quality(base_quality(false));
    renderer.render_offscreen(device, &off).expect("fallback frame");
    assert!(!renderer.restir_gi_report().active);
    assert_eq!(renderer.restir_gi_memory(), memory);
}

/// The denoiser's change detector (`denoise.fast_frames`, ADR-16292) reaches the ReSTIR GI denoiser:
/// after the sun dims to a tenth, the frame with it on drops the bright history, and the frame with
/// it off still shows it. It holds one float per pixel, and only while it is on.
#[test]
fn restir_gi_change_detector_drops_history_when_the_light_changes() {
    let Some(device) = ray_device_or_skip("restir_gi_change_detector_drops_history_when_the_light_changes")
    else {
        return;
    };
    let bright = small(color_room());
    let mut dim = small(color_room());
    dim.lab.directional.illuminance *= 0.1;
    let run = |fast_frames: f32| {
        let mut renderer = renderer(&bright);
        let mut settings = RestirGiSettings::default();
        // The per-square anti-lag pass answers a whole-frame change too: only the detector is under test.
        settings.denoise.antilag_sigma = 0.0;
        // Reservoirs that carry last frame's light would hide the denoiser's own history.
        settings.temporal = false;
        settings.spatial_taps = 0;
        // A long history, and a band below the noise of one sample per pixel.
        settings.denoise.alpha_color = 0.02;
        settings.denoise.alpha_moments = 0.02;
        settings.denoise.fast_band = 0.1;
        settings.denoise.fast_frames = fast_frames;
        renderer.set_restir_gi_settings(settings).expect("valid settings");
        let quality = base_quality(true);
        let before = mean_luminance(&device, &mut renderer, &bright.lab, quality, 16, 1);
        let after = mean_luminance(&device, &mut renderer, &dim.lab, quality, 4, 1);
        assert!(renderer.restir_gi_report().active);
        let short: Vec<u64> = renderer
            .restir_gi_memory()
            .allocations
            .iter()
            .filter(|row| row.label == "restir gi short history")
            .map(|row| row.bytes)
            .collect();
        (before, after, short)
    };
    let (off_before, off_after, off_short) = run(0.0);
    let (on_before, on_after, on_short) = run(3.0);
    eprintln!("off {off_before:.1} -> {off_after:.1}, on {on_before:.1} -> {on_after:.1}");
    assert!(off_short.is_empty(), "{off_short:?}");
    assert_eq!(on_short, [80 * 48 * 4]);
    assert!(
        on_after < 0.95 * off_after,
        "four frames after the sun dimmed: detector on {on_after}, off {off_after}"
    );
}

/// Acceptance (bounded cost): a device without ray queries stays on the probe (SDF) path and
/// creates no ReSTIR GI buffer, texture or work. Unlike the ignored cost table, this runs in the
/// default suite on a software adapter.
#[test]
fn restir_gi_unavailable_device_holds_zero_allocations_and_work() {
    let device = RenderDevice::headless().expect("a device");
    if ray_queries(&device) {
        eprintln!(
            "restir_gi_unavailable_device_holds_zero_allocations_and_work: {} offers ray queries, \
             so the unavailable path cannot be exercised here",
            device.capabilities.adapter_name
        );
        return;
    }
    let scene = small(color_room());
    let mut renderer = renderer(&scene);
    assert_eq!(renderer.restir_gi_memory().total_bytes(), 0);
    let on = scene.lab.as_frame_scene_with_quality(base_quality(true));
    renderer.render_offscreen(&device, &on).expect("frame");
    let report = renderer.restir_gi_report();
    assert!(!report.active, "{report:?}");
    assert!(
        matches!(
            report.fallback,
            Some(RestirGiFallback::NoRayQuery | RestirGiFallback::NoVertexReturn)
        ),
        "{report:?}"
    );
    assert_eq!(
        renderer.restir_gi_memory().total_bytes(),
        0,
        "an unavailable device creates nothing: {:?}",
        renderer.restir_gi_memory()
    );
    assert_eq!(report.total_work, Default::default());
    assert_eq!(report.work, None);
}
