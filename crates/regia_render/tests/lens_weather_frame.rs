// SPDX-License-Identifier: MPL-2.0
//! Rain and grit on the lens (`PostSettings::lens_weather`) on a real frame: `None` (and all-zero
//! strengths) leave the frame byte-identical, rain droplets refract the frame locally, droplets
//! move along `wipe_dir` from frame to frame, and grit only darkens and stays put.
//!
//! Runs on any headless adapter (lavapipe is the reference). No golden image: every check compares
//! frames of this test with each other.

use std::sync::Mutex;

use regia_render::lens_weather::{LENS_WEATHER_PASS_NAME, lens_weather_counters};
use regia_render::{
    DirectionalLightUniform, FrameRenderer, GraphSlot, LabMaterial, LabMesh, LabScene, LabVertex,
    LensWeather, PostSettings, RenderDevice,
};

static SERIAL_GPU: Mutex<()> = Mutex::new(());

const W: u32 = 256;
const H: u32 = 144;
const FOV_Y: f32 = 0.9;
/// Distance of the quads from the eye.
const DEPTH: f32 = 5.0;
/// Side of one checker square, pixels.
const CHECKER: u32 = 4;

fn device() -> RenderDevice {
    match RenderDevice::headless() {
        Ok(device) => device,
        Err(err) => panic!("no headless GPU (lavapipe?): {err}"),
    }
}

/// World-space rectangle at `DEPTH` covering centred frame coordinates `c0..c1` (x right, y down,
/// both -1..1), drawn with `material`.
fn rect(c0: [f32; 2], c1: [f32; 2], material: usize) -> LabMesh {
    let half_h = DEPTH * (FOV_Y * 0.5).tan();
    let half_w = half_h * W as f32 / H as f32;
    let (x0, x1) = (c0[0] * half_w, c1[0] * half_w);
    let (y0, y1) = (-c0[1] * half_h, -c1[1] * half_h);
    let z = -DEPTH;
    LabMesh {
        vertices: vec![
            LabVertex::from_pos_normal_uv([x0, y1, z], [0.0, 0.0, 1.0], [0.0, 1.0]),
            LabVertex::from_pos_normal_uv([x1, y1, z], [0.0, 0.0, 1.0], [1.0, 1.0]),
            LabVertex::from_pos_normal_uv([x1, y0, z], [0.0, 0.0, 1.0], [1.0, 0.0]),
            LabVertex::from_pos_normal_uv([x0, y0, z], [0.0, 0.0, 1.0], [0.0, 0.0]),
        ],
        indices: vec![0, 1, 2, 0, 2, 3, 0, 2, 1, 0, 3, 2],
        material,
        ..LabMesh::unskinned()
    }
}

/// A fine emissive checkerboard over a dark frame: every droplet bends some light into a dark
/// square, so a droplet shows wherever it sits.
fn checkerboard() -> Vec<LabMesh> {
    let mut meshes = Vec::new();
    for y in 0..H / CHECKER {
        for x in 0..W / CHECKER {
            if (x + y).is_multiple_of(2) {
                let c0 = [
                    (x * CHECKER) as f32 / W as f32 * 2.0 - 1.0,
                    (y * CHECKER) as f32 / H as f32 * 2.0 - 1.0,
                ];
                let c1 = [
                    ((x + 1) * CHECKER) as f32 / W as f32 * 2.0 - 1.0,
                    ((y + 1) * CHECKER) as f32 / H as f32 * 2.0 - 1.0,
                ];
                meshes.push(rect(c0, c1, 0));
            }
        }
    }
    meshes
}

/// One emissive quad over the whole frame.
fn uniform() -> Vec<LabMesh> {
    vec![rect([-1.2, -1.2], [1.2, 1.2], 0)]
}

fn scene(meshes: Vec<LabMesh>, weather: Option<LensWeather>) -> LabScene {
    let mut post = PostSettings::golden_deterministic();
    post.lens_weather = weather;
    LabScene {
        width: W,
        height: H,
        eye: [0.0, 0.0, 0.0],
        target: [0.0, 0.0, -1.0],
        fov_y: FOV_Y,
        near: 0.1,
        far: 50.0,
        depth_prepass: true,
        directional_shadows: false,
        ibl: false,
        exposure_ev: 0.0,
        ambient_lux: 0.0,
        double_sided: true,
        post: Some(post),
        directional: DirectionalLightUniform::new([0.0, -1.0, 0.0], [1.0; 3], 0.0),
        local_lights: Vec::new(),
        materials: vec![LabMaterial {
            base_color: [0.0, 0.0, 0.0, 1.0],
            emissive: [1.0, 1.0, 1.0],
            emissive_intensity: 1.0,
            ..LabMaterial::default()
        }],
        meshes,
    }
}

fn display(renderer: &mut FrameRenderer, device: &RenderDevice, lab: &LabScene) -> Vec<u8> {
    renderer
        .render_offscreen(device, &lab.as_frame_scene())
        .expect("offscreen frame")
        .pixels
}

/// The linear HDR image the post stack reads (after the lens weather pass).
fn hdr(renderer: &mut FrameRenderer, device: &RenderDevice, lab: &LabScene) -> Vec<[f32; 3]> {
    renderer.request_hdr_capture();
    let _ = display(renderer, device, lab);
    match renderer.take_hdr_capture(device) {
        Ok(Some(capture)) => {
            assert_eq!((capture.width, capture.height), (W, H));
            capture.rgb
        }
        Ok(None) => panic!("no HDR capture (the post stack did not run)"),
        Err(err) => panic!("HDR capture: {err}"),
    }
}

/// Renders `frames` frames of `lab` and returns the last one's HDR image.
fn hdr_after(
    renderer: &mut FrameRenderer,
    device: &RenderDevice,
    lab: &LabScene,
    frames: u32,
) -> Vec<[f32; 3]> {
    for _ in 1..frames.max(1) {
        let _ = display(renderer, device, lab);
    }
    hdr(renderer, device, lab)
}

fn lum(c: [f32; 3]) -> f32 {
    0.2126 * c[0] + 0.7152 * c[1] + 0.0722 * c[2]
}

/// Pixels whose colour moved by more than `eps` in any channel.
fn changed(a: &[[f32; 3]], b: &[[f32; 3]], eps: f32) -> Vec<bool> {
    a.iter()
        .zip(b)
        .map(|(a, b)| (0..3).any(|ch| (a[ch] - b[ch]).abs() > eps))
        .collect()
}

/// The image shift `(dx, dy)` (pixels, y down) that best lays `from` over `to`: the most pixels
/// set in both, over shifts up to `reach` on each axis.
fn best_shift(from: &[bool], to: &[bool], reach: i32) -> ((i32, i32), u32) {
    let mut best = ((0, 0), 0u32);
    for dy in -reach..=reach {
        for dx in -reach..=reach {
            let mut hits = 0u32;
            for y in 0..H as i32 {
                let ty = y + dy;
                if !(0..H as i32).contains(&ty) {
                    continue;
                }
                for x in 0..W as i32 {
                    let tx = x + dx;
                    if (0..W as i32).contains(&tx)
                        && from[(y as u32 * W + x as u32) as usize]
                        && to[(ty as u32 * W + tx as u32) as usize]
                    {
                        hits += 1;
                    }
                }
            }
            if hits > best.1 {
                best = ((dx, dy), hits);
            }
        }
    }
    best
}

const RAIN: LensWeather = LensWeather {
    rain: 0.6,
    grit: 0.0,
    wipe_dir: [0.0, -1.0],
};

#[test]
fn none_or_zero_strengths_leave_the_frame_byte_identical() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = device();
    let off = scene(checkerboard(), None);
    let zero = scene(
        checkerboard(),
        Some(LensWeather {
            rain: 0.0,
            grit: 0.0,
            wipe_dir: [0.0, -1.0],
        }),
    );
    let asked = scene(checkerboard(), Some(RAIN));
    let mut plain = FrameRenderer::new();
    let mut with_pass = FrameRenderer::new();
    assert!(with_pass.enable_lens_weather());
    assert!(!with_pass.enable_lens_weather(), "registered once");
    let idle_before = lens_weather_counters()
        .views_idle
        .load(std::sync::atomic::Ordering::Relaxed);
    for frame in 0..2 {
        let a = display(&mut plain, &device, &off);
        let b = display(&mut with_pass, &device, &off);
        assert!(a == b, "frame {frame}: the idle pass changed the frame (None)");
        let c = display(&mut with_pass, &device, &zero);
        assert!(a == c, "frame {frame}: zero strengths changed the frame");
        // Strengths without the pass change nothing either.
        let d = display(&mut plain, &device, &asked);
        assert!(a == d, "frame {frame}: settings alone changed the frame");
    }
    let idle_after = lens_weather_counters()
        .views_idle
        .load(std::sync::atomic::Ordering::Relaxed);
    assert!(idle_after >= idle_before + 4, "the pass saw four idle views");
    let report = with_pass.graph_report();
    let info = report
        .extensions
        .iter()
        .find(|p| p.name == LENS_WEATHER_PASS_NAME)
        .expect("listed in the graph");
    assert_eq!(info.slot, GraphSlot::BeforePost);
    assert_eq!(info.failures, 0);
}

#[test]
fn rain_refracts_the_frame_locally() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = device();
    let mut renderer = FrameRenderer::new();
    renderer.enable_lens_weather();
    let off = hdr_after(&mut renderer, &device, &scene(checkerboard(), None), 1);
    let recorded_before = lens_weather_counters()
        .views_recorded
        .load(std::sync::atomic::Ordering::Relaxed);
    let on = hdr_after(&mut renderer, &device, &scene(checkerboard(), Some(RAIN)), 60);
    assert!(
        lens_weather_counters()
            .views_recorded
            .load(std::sync::atomic::Ordering::Relaxed)
            > recorded_before,
        "the pass recorded the rainy views"
    );
    for c in &on {
        assert!(c.iter().all(|v| v.is_finite()), "non-finite texel");
    }
    let moved = changed(&off, &on, 0.02);
    let n = moved.iter().filter(|&&m| m).count() as f32;
    let total = (W * H) as f32;
    // Local: droplets cover part of the frame, not all of it.
    assert!(n > 0.02 * total, "rain changed only {n} of {total} pixels");
    assert!(n < 0.7 * total, "rain changed {n} of {total} pixels: not local");
    let untouched = off.iter().zip(&on).filter(|(a, b)| a == b).count() as f32;
    assert!(
        untouched > 0.3 * total,
        "only {untouched} pixels kept their exact value"
    );
    // Refraction: light lands on dark checker squares. A darkening or a tint cannot lift a texel at
    // the frame's black level (the empty background behind the checker, which the HDR image does
    // not hold at exactly 0) by a tenth of the lit level; only a droplet that bends the image of a
    // lit square onto it does.
    let black = off.iter().map(|c| lum(*c)).fold(f32::MAX, f32::min);
    let lit_dark = off
        .iter()
        .zip(&on)
        .filter(|(a, b)| lum(**a) < black + 0.01 && lum(**b) > black + 0.1)
        .count();
    assert!(
        lit_dark > 20,
        "only {lit_dark} dark texels caught refracted light"
    );
    // And it is the scene's own light, bent: never brighter than the brightest scene texel.
    let brightest = off.iter().map(|c| lum(*c)).fold(0.0f32, f32::max);
    for c in &on {
        assert!(lum(*c) <= brightest * 1.01 + 1.0e-4, "rain added light: {c:?}");
    }
}

#[test]
fn droplets_move_along_the_wipe_direction() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = device();
    // Half a second of frames between the two looks.
    const STEP: u32 = 30;
    for (wipe, axis) in [([0.0, -1.0], (0, 1)), ([1.0, 0.0], (1, 0))] {
        let weather = LensWeather {
            wipe_dir: wipe,
            ..RAIN
        };
        let mut renderer = FrameRenderer::new();
        renderer.enable_lens_weather();
        let off = hdr(&mut renderer, &device, &scene(checkerboard(), None));
        let rainy = scene(checkerboard(), Some(weather));
        let first = changed(&off, &hdr_after(&mut renderer, &device, &rainy, 20), 0.02);
        let second = changed(&off, &hdr_after(&mut renderer, &device, &rainy, STEP), 0.02);
        let ((dx, dy), hits) = best_shift(&first, &second, 16);
        assert!(hits > 200, "wipe {wipe:?}: the droplets did not persist ({hits})");
        // Image y points down; wipe_dir's y points up.
        let (along, across) = if axis == (0, 1) { (dy, dx) } else { (dx, dy) };
        assert!(
            (4..=16).contains(&along) && across.abs() <= 2,
            "wipe {wipe:?}: droplets moved ({dx}, {dy}) px in {STEP} frames"
        );
    }
    // No wipe: the droplets bead in place.
    let mut renderer = FrameRenderer::new();
    renderer.enable_lens_weather();
    let off = hdr(&mut renderer, &device, &scene(checkerboard(), None));
    let still = scene(
        checkerboard(),
        Some(LensWeather {
            wipe_dir: [0.0, 0.0],
            ..RAIN
        }),
    );
    let first = changed(&off, &hdr_after(&mut renderer, &device, &still, 20), 0.02);
    let second = changed(&off, &hdr_after(&mut renderer, &device, &still, STEP), 0.02);
    let ((dx, dy), _) = best_shift(&first, &second, 8);
    assert_eq!((dx, dy), (0, 0), "still droplets moved");
}

#[test]
fn grit_only_darkens_and_stays_put() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = device();
    let mut renderer = FrameRenderer::new();
    renderer.enable_lens_weather();
    let off = hdr(&mut renderer, &device, &scene(uniform(), None));
    let gritty = scene(
        uniform(),
        Some(LensWeather {
            rain: 0.0,
            grit: 1.0,
            wipe_dir: [0.0, -1.0],
        }),
    );
    let a = hdr_after(&mut renderer, &device, &gritty, 1);
    let b = hdr_after(&mut renderer, &device, &gritty, 30);
    assert!(a == b, "grit moved between frames");
    let total = (W * H) as f32;
    let mut darker = 0usize;
    let mut kept = 0usize;
    for (o, g) in off.iter().zip(&a) {
        assert!(
            lum(*g) <= lum(*o) * 1.001 + 1.0e-5,
            "grit brightened {o:?} to {g:?}"
        );
        if lum(*g) < 0.8 * lum(*o) {
            darker += 1;
        }
        if (lum(*g) - lum(*o)).abs() <= 0.01 * lum(*o) {
            kept += 1;
        }
    }
    assert!(darker > 50, "only {darker} pixels carry a speck");
    assert!(
        kept as f32 > 0.5 * total,
        "grit dimmed {kept} of {total}: not specks"
    );
}
