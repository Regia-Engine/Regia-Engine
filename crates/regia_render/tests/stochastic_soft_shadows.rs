// SPDX-License-Identifier: MPL-2.0
//! Stochastic PCSS, shadow filter mode 5 (ADR-10976, `book/agents/stochastic-soft-shadows.md`).
//!
//! The spec 27 sun wall (`ao_contact_band.rs`: a 30 m wall on the x = 0 plane under a 45° sun,
//! seen top-down from 4 m) with temporal AA on, so the shadow kernels' noise index turns every
//! frame:
//!
//! - **Penumbra rows** (`stochastic_pcss_penumbra_rows`): the sun visibility (the lit frame over
//!   the frame without sun shadows, the linear HDR before the temporal resolve) averaged over 32
//!   frames, which is what the history converges to. The 10-90 % width at 5 m and 20 m from
//!   contact must be within 20 % of the sun disc's analytic width (the path tracer's: it samples
//!   the same disc), and the 1 m row (texel-bound) no wider than mode 4's under the same
//!   accumulation.
//! - **Convergence** (`stochastic_pcss_converges`): the temporal AA's output under a fixed camera,
//!   frames 25 to 32: each pixel's spread over those 8 frames stays under a bound, and the still's
//!   high-frequency energy in the penumbra is no more than mode 4's (no visible noise).
//! - **Flicker** (`stochastic_pcss_flicker`): the slowly moving sun of `ao_contact_band.rs`, the
//!   same flicker counter, read on the temporal AA's output: mode 5 counts no more events than
//!   mode 4.
//! - **Stills** (`stochastic_pcss_non_taa_falls_back`): with temporal AA off, a mode 5 profile
//!   renders the bytes of mode 4.
//!
//! No golden: every reference is analytic or another mode on the same frame.

use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};

use regia_core::glam::Vec3;
use regia_render::{
    AtmosphereParameters, AtmospherePreset, DeepTarget, DirectionalLightUniform, FrameQuality, FrameRenderer,
    GiMode, LabMaterial, LabMesh, LabScene, LabVertex, OutdoorParams, PostSettings, RenderDevice,
    RenderProfile, RenderProfilePreset, StochasticShadows,
};
use regia_test_utils::spec27::{edge_width, srgb_decode};

/// `regia_render::shadow::SUN_PCSS_ANGULAR_RADIUS_TAN`.
const SUN_RADIUS: f32 = 0.004_675;
/// Frames the history accumulates over (the noise index cycles every 16).
const FRAMES: usize = 32;

static GPU: Mutex<()> = Mutex::new(());

fn gpu() -> (MutexGuard<'static, ()>, &'static RenderDevice) {
    static D: OnceLock<RenderDevice> = OnceLock::new();
    let guard = GPU.lock().unwrap_or_else(PoisonError::into_inner);
    (
        guard,
        D.get_or_init(|| RenderDevice::headless().expect("headless GPU (lavapipe in CI)")),
    )
}

/// The filter under test.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Mode {
    /// PCSS-lite with the angular sun penumbra (ADR-3202).
    Four,
    /// Stochastic PCSS (ADR-10976) at the desktop taps.
    Five,
}

/// Desktop High as the spec 27 suite runs it (`ao_contact_band.rs` `desktop_high`), with temporal
/// AA `taa` and the filter `mode`.
fn desktop_high(mode: Mode, taa: bool) -> FrameQuality {
    let mut q = FrameQuality::from_profile(&RenderProfile::from_preset(RenderProfilePreset::DesktopHigh));
    q.taau = taa;
    q.msaa_samples = 1;
    q.render_scale_permille = 1000;
    q.horizontal_plus = false;
    q.volumetric_fog = false;
    q.volumetric_clouds = false;
    q.physical_atmosphere = false;
    q.ssr = false;
    q.reflection_probes = false;
    q.gi = GiMode::Ambient;
    q.screen_space_gi = false;
    q.gi_probes = false;
    q.baked_gi = false;
    q.contact_shadows = false;
    match mode {
        Mode::Four => q.angular_sun_penumbra = true,
        Mode::Five => q.stochastic_shadows = StochasticShadows::for_preset(RenderProfilePreset::DesktopHigh),
    }
    q
}

fn quad(c: Vec3, u: Vec3, v: Vec3, material: usize) -> LabMesh {
    let n = u.cross(v).normalize_or(Vec3::Y).to_array();
    let corners = [c - u - v, c + u - v, c + u + v, c - u + v];
    let uvs = [[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]];
    LabMesh {
        vertices: corners
            .iter()
            .zip(uvs)
            .map(|(p, uv)| LabVertex::from_pos_normal_uv(p.to_array(), n, uv))
            .collect(),
        indices: vec![0, 1, 2, 0, 2, 3],
        material,
        ..LabMesh::unskinned()
    }
}

fn grey(albedo: f32) -> LabMaterial {
    LabMaterial {
        base_color: [albedo, albedo, albedo, 1.0],
        roughness: 1.0,
        metallic: 0.0,
        ..LabMaterial::default()
    }
}

/// The spec 27 sun wall (`ao_contact_band.rs` `sun_wall`).
fn sun_wall(n: u32, x: f32, elevation_deg: f32, azimuth_deg: f32) -> LabScene {
    let mut materials = vec![grey(0.5), grey(0.5)];
    materials[1].double_sided = true;
    let (e, a) = (elevation_deg.to_radians(), azimuth_deg.to_radians());
    LabScene {
        width: n,
        height: n,
        eye: [x, 4.0, 0.08],
        target: [x, 0.0, 0.0],
        fov_y: 20f32.to_radians(),
        near: 0.05,
        far: 400.0,
        depth_prepass: true,
        directional_shadows: true,
        ibl: false,
        exposure_ev: 14.4,
        ambient_lux: 0.0,
        double_sided: false,
        post: Some(PostSettings {
            exposure_ev: 14.4,
            use_physical_camera: false,
            exposure_compensation: 0.0,
            ..PostSettings::golden_deterministic()
        }),
        directional: DirectionalLightUniform::new(
            [e.cos() * a.cos(), -e.sin(), e.cos() * a.sin()],
            [1.0; 3],
            100_000.0,
        ),
        local_lights: Vec::new(),
        materials,
        meshes: vec![
            quad(Vec3::ZERO, Vec3::X * 60.0, -Vec3::Z * 60.0, 0),
            quad(Vec3::new(0.0, 15.0, -6.0), Vec3::Z * 6.0, Vec3::Y * 15.0, 1),
        ],
    }
}

fn luminance(c: [f32; 3]) -> f32 {
    0.2126 * c[0] + 0.7152 * c[1] + 0.0722 * c[2]
}

fn renderer() -> FrameRenderer {
    let mut renderer = FrameRenderer::new();
    renderer.set_ddgi_enabled(Some(false));
    renderer.set_outdoor(OutdoorParams {
        planet: AtmosphereParameters::from_preset(AtmospherePreset::Airless),
        ..OutdoorParams::default()
    });
    renderer
}

/// The linear HDR (before the temporal resolve) of `frames` frames after a camera cut.
fn hdr_frames(
    renderer: &mut FrameRenderer,
    device: &RenderDevice,
    scene: &LabScene,
    quality: FrameQuality,
    frames: usize,
) -> Vec<Vec<f32>> {
    renderer.camera_cut();
    let frame = scene.as_frame_scene_with_quality(quality);
    (0..frames)
        .map(|_| {
            renderer.request_hdr_capture();
            renderer.render_offscreen(device, &frame).expect("frame");
            renderer
                .take_hdr_capture(device)
                .expect("read back")
                .expect("the HDR copy exists")
                .rgb
                .iter()
                .map(|c| luminance(*c))
                .collect()
        })
        .collect()
}

/// The sun visibility averaged over `FRAMES` temporal frames: each frame's lit luminance over the
/// same frame index's unshadowed luminance (`open`, the same jitter), then the mean.
fn accumulated_visibility(lit: &[Vec<f32>], open: &[Vec<f32>]) -> Vec<f32> {
    let n = lit[0].len();
    let mut sum = vec![0.0f32; n];
    for (l, o) in lit.iter().zip(open) {
        for (i, s) in sum.iter_mut().enumerate() {
            *s += if o[i] > 1e-4 {
                (l[i] / o[i]).clamp(0.0, 1.5)
            } else {
                1.0
            };
        }
    }
    sum.iter().map(|s| s / lit.len() as f32).collect()
}

/// The 10-90 % width (pixels) of the edge across the image center (`ao_contact_band.rs`).
fn penumbra_px(vis: &[f32], n: usize) -> Option<f32> {
    let strip = (n / 20).max(2);
    let profile = |along_x: bool| -> Vec<f32> {
        (0..n)
            .map(|i| {
                let s: f32 = (n / 2 - strip..n / 2 + strip)
                    .map(|j| if along_x { vis[j * n + i] } else { vis[i * n + j] })
                    .sum();
                s / (2 * strip) as f32
            })
            .collect()
    };
    let range =
        |p: &[f32]| p.iter().copied().fold(f32::MIN, f32::max) - p.iter().copied().fold(f32::MAX, f32::min);
    let (px, py) = (profile(true), profile(false));
    edge_width(if range(&px) > range(&py) { &px } else { &py }, 0.1, 0.9)
}

/// The 10-90 % width of a uniform disc of radius `r` (`ao_contact_band.rs` `disc_width`).
fn disc_width(r: f32) -> f32 {
    let n = 4000;
    let cdf: Vec<f32> = (0..=n)
        .scan(0.0f64, |acc, i| {
            let x = -1.0 + 2.0 * f64::from(i) / f64::from(n);
            *acc += (1.0 - x * x).max(0.0).sqrt() * 2.0 / f64::from(n) * 2.0 / std::f64::consts::PI;
            Some(*acc as f32)
        })
        .collect();
    edge_width(&cdf, 0.1, 0.9).expect("disc") * 2.0 / n as f32 * r
}

/// The spec 27 penumbra rows with 32 accumulated temporal frames: 5 m and 20 m within 20 % of the
/// sun disc's width in mode 5 (mode 4 recorded), 1 m no wider than mode 4.
#[test]
fn stochastic_pcss_penumbra_rows() {
    let (_guard, device) = gpu();
    let (mut lit_r, mut open_r) = (renderer(), renderer());
    let n = 512u32;
    let pitch_mm = 2.0 * 4.0 * (10f32.to_radians()).tan() / n as f32 * 1000.0;
    let e = 45f32.to_radians();
    for d in [1.0f32, 5.0, 20.0] {
        let scene = sun_wall(n, d * e.cos(), 45.0, 0.0);
        let mut open_scene = scene.clone();
        open_scene.directional_shadows = false;
        // The control renders as many frames as the lit one, so both take the same jitter.
        let mut width = |mode: Mode| {
            let quality = desktop_high(mode, true);
            let open = hdr_frames(&mut open_r, device, &open_scene, quality, FRAMES);
            let lit = hdr_frames(&mut lit_r, device, &scene, quality, FRAMES);
            penumbra_px(&accumulated_visibility(&lit, &open), n as usize).expect("edge") * pitch_mm
        };
        let (w4, w5) = (width(Mode::Four), width(Mode::Five));
        let disc_mm = disc_width(SUN_RADIUS * d * 1000.0);
        println!(
            "{d} m, {FRAMES} TAA frames: sun disc {disc_mm:.1} mm; mode 4 {w4:.1} mm ({:.2}×), mode 5 {w5:.1} mm ({:.2}×)",
            w4 / disc_mm,
            w5 / disc_mm
        );
        if d < 2.0 {
            assert!(
                w5 <= w4 * 1.02 + 0.1 * pitch_mm,
                "1 m: mode 5 {w5:.1} mm is wider than mode 4's {w4:.1} mm"
            );
        } else {
            assert!(
                (0.8..=1.2).contains(&(w5 / disc_mm)),
                "{d} m: mode 5 {w5:.1} mm vs the disc's {disc_mm:.1} mm"
            );
        }
    }
}

/// The temporal AA's output (16-bit display codes decoded to linear) of `frames` frames after a
/// camera cut, as luminance; the frame index advances every call.
fn resolved_frames(
    renderer: &mut FrameRenderer,
    device: &RenderDevice,
    scenes: &[LabScene],
    quality: FrameQuality,
) -> Vec<Vec<f32>> {
    renderer.camera_cut();
    let (w, h) = (scenes[0].width, scenes[0].height);
    let target = DeepTarget::new(device, w, h);
    scenes
        .iter()
        .map(|scene| {
            let frame = scene.as_frame_scene_with_quality(quality);
            let deep = renderer
                .render_offscreen_deep(device, &frame, &target)
                .expect("deep frame");
            deep.rgba16
                .as_chunks::<4>()
                .0
                .iter()
                .map(|p| {
                    let c = |v: u16| srgb_decode(f64::from(v) / 65535.0) as f32;
                    luminance([c(p[0]), c(p[1]), c(p[2])])
                })
                .collect()
        })
        .collect()
}

/// Per-pixel standard deviation over `frames`.
fn per_pixel_std(frames: &[Vec<f32>]) -> Vec<f32> {
    let n = frames.len() as f32;
    (0..frames[0].len())
        .map(|i| {
            let mean = frames.iter().map(|f| f[i]).sum::<f32>() / n;
            (frames.iter().map(|f| (f[i] - mean).powi(2)).sum::<f32>() / n).sqrt()
        })
        .collect()
}

/// Mean absolute difference between each pixel and its 3×3 neighbourhood mean, over the pixels
/// `mask` keeps: the still's high-frequency energy.
fn grain(img: &[f32], n: usize, mask: &[bool]) -> f32 {
    let (mut sum, mut count) = (0.0f32, 0usize);
    for y in 1..n - 1 {
        for x in 1..n - 1 {
            let i = y * n + x;
            if !mask[i] {
                continue;
            }
            let mut box_sum = 0.0;
            for dy in 0..3 {
                for dx in 0..3 {
                    box_sum += img[(y + dy - 1) * n + x + dx - 1];
                }
            }
            sum += (img[i] - box_sum / 9.0).abs();
            count += 1;
        }
    }
    sum / count.max(1) as f32
}

/// Largest per-pixel standard deviation over frames 25-32 of the temporal AA's output allowed in
/// mode 5, as a share of the lit ground's level (the 95th percentile of the last frame), at the
/// 99.9th percentile pixel.
const CONVERGED_STD_P999: f32 = 0.015;

/// Under a fixed camera the history settles: frames 25-32's per-pixel spread stays under
/// [`CONVERGED_STD_P999`], and the still's grain in the penumbra is no more than mode 4's.
#[test]
fn stochastic_pcss_converges() {
    let (_guard, device) = gpu();
    let mut r = renderer();
    let n = 256usize;
    let e = 45f32.to_radians();
    let scenes = vec![sun_wall(n as u32, 5.0 * e.cos(), 45.0, 0.0); FRAMES];
    let run =
        |mode: Mode, r: &mut FrameRenderer| resolved_frames(r, device, &scenes, desktop_high(mode, true));
    let (f4, f5) = (run(Mode::Four, &mut r), run(Mode::Five, &mut r));
    let tail = FRAMES - 8;
    let (s4, s5) = (per_pixel_std(&f4[tail..]), per_pixel_std(&f5[tail..]));
    let p999 = |s: &[f32]| regia_test_utils::spec27::quantile(s, 0.999);
    let lit = regia_test_utils::spec27::quantile(&f5[FRAMES - 1], 0.95);
    // The penumbra: pixels between 10 % and 90 % of the lit level on mode 4's last frame.
    let mask: Vec<bool> = f4[FRAMES - 1]
        .iter()
        .map(|v| *v > 0.1 * lit && *v < 0.9 * lit)
        .collect();
    let (g4, g5) = (grain(&f4[FRAMES - 1], n, &mask), grain(&f5[FRAMES - 1], n, &mask));
    println!(
        "frames 25-32 per-pixel std (99.9th pct, share of the lit level {lit:.4}): mode 4 {:.5}, mode 5 {:.5} \
         (bound {CONVERGED_STD_P999}); penumbra grain on frame 32: mode 4 {g4:.5}, mode 5 {g5:.5} over {} px",
        p999(&s4) / lit,
        p999(&s5) / lit,
        mask.iter().filter(|m| **m).count()
    );
    assert!(
        mask.iter().filter(|m| **m).count() > 100,
        "the 5 m penumbra is in view"
    );
    assert!(
        p999(&s5) / lit <= CONVERGED_STD_P999,
        "mode 5 has not settled: {:.5} > {CONVERGED_STD_P999}",
        p999(&s5) / lit
    );
    assert!(
        g5 <= g4 * 1.25 + 2e-4,
        "visible grain on the still: mode 5 {g5:.5} vs mode 4 {g4:.5}"
    );
}

/// `ao_contact_band.rs`'s flicker counter on the temporal AA's output: a pixel flickers when its
/// value changes by more than 0.02 of the lit level one way and then the other between
/// consecutive frames.
fn flicker_events(frames: &[Vec<f32>], lit: f32) -> usize {
    let mut events = 0;
    for p in 0..frames[0].len() {
        let mut last_sign = 0i32;
        for w in frames.windows(2) {
            let delta = (w[1][p] - w[0][p]) / lit;
            if delta.abs() <= 0.02 {
                continue;
            }
            let sign = if delta > 0.0 { 1 } else { -1 };
            if last_sign != 0 && sign != last_sign {
                events += 1;
            }
            last_sign = sign;
        }
    }
    events
}

/// The moving-sun flicker count (the 1 m row, the sun turning 0.05° a frame in azimuth over 16
/// frames, after 16 settling frames at the first angle): mode 5 counts no more events than mode 4.
#[test]
fn stochastic_pcss_flicker() {
    let (_guard, device) = gpu();
    let mut r = renderer();
    let n = 256u32;
    let x = 45f32.to_radians().cos();
    let scenes: Vec<LabScene> = (0..32)
        .map(|i| sun_wall(n, x, 45.0, 0.05 * (i as f32 - 16.0).max(0.0)))
        .collect();
    let mut count = |mode: Mode| -> usize {
        let frames = resolved_frames(&mut r, device, &scenes, desktop_high(mode, true));
        let lit = regia_test_utils::spec27::quantile(&frames[31], 0.95);
        flicker_events(&frames[16..], lit)
    };
    let (four, five) = (count(Mode::Four), count(Mode::Five));
    println!("flicker events over 16 moving TAA frames: mode 4 {four}, mode 5 {five}");
    assert!(five <= four, "mode 5 flickers more: {five} vs {four}");
}

/// With temporal AA off a mode 5 profile draws mode 4's bytes (and on a temporal frame it does
/// not, so the check is live).
#[test]
fn stochastic_pcss_non_taa_falls_back() {
    let (_guard, device) = gpu();
    let scene = sun_wall(192, 45f32.to_radians().cos(), 45.0, 0.0);
    let render = |q: FrameQuality| -> Vec<u8> {
        let mut r = renderer();
        let frame = scene.as_frame_scene_with_quality(q);
        let mut last = Vec::new();
        for _ in 0..3 {
            last = r.render_offscreen(device, &frame).expect("frame").pixels;
        }
        last
    };
    assert_eq!(desktop_high(Mode::Five, false).shadow_filter_mode(), 4);
    assert_eq!(desktop_high(Mode::Five, true).shadow_filter_mode(), 5);
    let (four, five) = (
        render(desktop_high(Mode::Four, false)),
        render(desktop_high(Mode::Five, false)),
    );
    assert!(!four.is_empty());
    assert!(four == five, "a still with mode 5 requested is not mode 4's");
    let (four_taa, five_taa) = (
        render(desktop_high(Mode::Four, true)),
        render(desktop_high(Mode::Five, true)),
    );
    assert!(four_taa != five_taa, "mode 5 runs on a temporal frame");
}

/// A synthetic forest: crossed 3 × 6 m cards ("trees") scattered over a 60 m square of ground by
/// a fixed hash, under the 45° sun and four shadowed 0.1 m spot lights, seen from eye height.
fn forest(width: u32, height: u32) -> LabScene {
    let mut scene = sun_wall(width, 0.0, 45.0, 30.0);
    scene.width = width;
    scene.height = height;
    scene.eye = [0.0, 1.7, 25.0];
    scene.target = [0.0, 2.0, 0.0];
    scene.fov_y = 60f32.to_radians();
    scene.meshes.truncate(1);
    let mut h = 0x9e37_79b9u32;
    let mut next = || {
        h ^= h << 13;
        h ^= h >> 17;
        h ^= h << 5;
        h as f32 / u32::MAX as f32
    };
    for _ in 0..200 {
        let (x, z, turn) = (
            next() * 60.0 - 30.0,
            next() * 60.0 - 30.0,
            next() * std::f32::consts::PI,
        );
        let c = Vec3::new(x, 3.0, z);
        let (a, b) = (
            Vec3::new(turn.cos(), 0.0, turn.sin()) * 1.5,
            Vec3::new(-turn.sin(), 0.0, turn.cos()) * 1.5,
        );
        scene.meshes.push(quad(c, a, Vec3::Y * 3.0, 1));
        scene.meshes.push(quad(c, b, Vec3::Y * 3.0, 1));
    }
    scene.local_lights = (0..4)
        .map(|i| {
            let x = -9.0 + 6.0 * i as f32;
            regia_render::LabLocalLight::Spot(regia_render::LabSpotLight {
                position: [x, 4.0, 12.0],
                direction: Vec3::new(0.0, -0.6, -1.0).normalize().to_array(),
                color: [1.0; 3],
                intensity: 2.0e5,
                range: 40.0,
                inner_angle: 0.6,
                outer_angle: 0.8,
                cast_shadows: true,
                source_radius: Some(0.1),
            })
        })
        .collect();
    scene
}

/// Hand-run card timing (no assert on time): the forward pass's GPU ms (where every shadow filter
/// runs) on the synthetic forest at 1920×1080, Desktop High with temporal AA, the median of 48
/// timed frames after 16 warm-up frames, with the sun shadows off, mode 3, mode 4 and mode 5.
/// The differences to "off" are the sun filter's cost (mode 5 also moves the four spots from mode 3
/// to mode 5). Run on a card:
/// `cargo test -p regia_render --test stochastic_soft_shadows stochastic_pcss_forest_gpu_ms -- --ignored --nocapture`.
#[test]
#[ignore = "hand-run card timing"]
fn stochastic_pcss_forest_gpu_ms() {
    let (_guard, device) = gpu();
    let scene = forest(1920, 1080);
    let median = |shadows: bool, quality: FrameQuality| -> f32 {
        let mut s = scene.clone();
        s.directional_shadows = shadows;
        let mut r = renderer();
        r.set_gpu_timing(device, true);
        let frame = s.as_frame_scene_with_quality(quality);
        let mut ms = Vec::new();
        for i in 0..64 {
            r.render_offscreen(device, &frame).expect("frame");
            let t = r.gpu_timings();
            if i >= 16 && t.forward_ms > 0.0 {
                ms.push(t.forward_ms);
            }
        }
        regia_test_utils::spec27::quantile(&ms, 0.5)
    };
    let four_q = desktop_high(Mode::Four, true);
    let three_q = FrameQuality {
        angular_sun_penumbra: false,
        ..four_q
    };
    let off = median(false, three_q);
    let three = median(true, three_q);
    let four = median(true, four_q);
    let five = median(true, desktop_high(Mode::Five, true));
    println!(
        "forest 1920x1080 forward GPU ms (median of 48): sun shadows off {off:.3}; mode 3 {three:.3} (+{:.3}); \
         mode 4 {four:.3} (+{:.3}); mode 5 {five:.3} (+{:.3}); adapter {}",
        three - off,
        four - off,
        five - off,
        device.adapter.get_info().name
    );
}

/// A held mode-5 frame must keep resolving newly sampled shadows, including after a host
/// changes its tap budget. The static-screen key does not contain that budget.
#[test]
fn stochastic_shadow_tap_edits_do_not_reuse_the_static_screen() {
    let q = FrameQuality::from_profile(&RenderProfile::from_preset(RenderProfilePreset::DesktopHigh));
    assert!(
        q.reuse_static_screen(),
        "the ordinary preset still caches a held view"
    );
    for (sun_taps, local_taps) in [(1, 16), (8, 8), (16, 1)] {
        let active = FrameQuality {
            taau: true,
            stochastic_shadows: StochasticShadows {
                enabled: true,
                sun_taps,
                local_taps,
            },
            ..q
        };
        assert!(
            !active.reuse_static_screen(),
            "an active mode-5 frame must not freeze"
        );
        assert!(
            FrameQuality {
                taau: false,
                ..active
            }
            .reuse_static_screen(),
            "the mode-4 fallback has no stochastic tap budget"
        );
    }
}
