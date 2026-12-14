// SPDX-License-Identifier: MPL-2.0
//! Ray-traced reflections, part 2: denoise and composite (ADR-10185, `book/agents/rt-reflections.md`).
//!
//! The bars are the ones ADR-10185 wrote down before anything was measured. Every scene is a
//! 192x144 frame at half resolution with a static camera, so texel positions are known
//! analytically. The tests need a device with hardware ray queries: elsewhere they print
//! `skipped: no ray queries on <adapter>` and return.

use regia_render::{
    DirectionalLightUniform, FrameQuality, FrameRenderer, LabMaterial, LabMesh, LabScene, PostSettings,
    RenderDevice, RtReflectionsImage, RtReflectionsSettings, RtReflectionsStage, box_mesh, translate_mesh,
};

const W: u32 = 192;
const H: u32 = 144;
const BOX_HALF: f32 = 1.0;
const BOX_Y: f32 = 3.0;
const EYE: [f32; 3] = [0.0, 4.0, 12.0];
const TARGET: [f32; 3] = [0.0, 0.0, 0.0];
const FOV_Y: f32 = 0.9;
const DENOISED_MEAN_LUMA_FLOOR: f64 = 0.5;

fn floor_material(roughness: f32) -> LabMaterial {
    LabMaterial {
        base_color: [0.6, 0.6, 0.6, 1.0],
        metallic: 1.0,
        roughness,
        ..LabMaterial::default()
    }
}

fn box_material(roughness: f32) -> LabMaterial {
    LabMaterial {
        base_color: [0.9, 0.02, 0.02, 1.0],
        roughness,
        ..LabMaterial::default()
    }
}

fn base_scene(materials: Vec<LabMaterial>, meshes: Vec<LabMesh>) -> LabScene {
    LabScene {
        width: W,
        height: H,
        eye: EYE,
        target: TARGET,
        fov_y: FOV_Y,
        near: 0.1,
        far: 200.0,
        depth_prepass: true,
        directional_shadows: true,
        ibl: false,
        exposure_ev: 12.0,
        ambient_lux: 2_000.0,
        double_sided: false,
        post: None,
        directional: DirectionalLightUniform::new([0.3, -1.0, -0.2], [1.0; 3], 20_000.0),
        local_lights: Vec::new(),
        materials,
        meshes,
    }
}

/// A floor slab `[x0, x1]` wide (metres), 40 m deep, top at y = 0.
fn floor_mesh(x0: f32, x1: f32, material: usize) -> LabMesh {
    let half = 0.5 * (x1 - x0);
    let (v, i) = box_mesh([half, 0.05, 40.0]);
    LabMesh {
        vertices: translate_mesh(&v, [x0 + half, -0.05, 0.0]),
        indices: i,
        material,
        ..LabMesh::unskinned()
    }
}

fn box_at(x: f32, material: usize) -> LabMesh {
    let (v, i) = box_mesh([BOX_HALF, BOX_HALF, BOX_HALF]);
    LabMesh {
        vertices: translate_mesh(&v, [x, BOX_Y, 0.0]),
        indices: i,
        material,
        ..LabMesh::unskinned()
    }
}

/// One floor of `floor_roughness` and a red box of `box_roughness` at `box_x`.
fn scene(floor_roughness: f32, box_roughness: f32, box_x: f32) -> LabScene {
    base_scene(
        vec![floor_material(floor_roughness), box_material(box_roughness)],
        vec![floor_mesh(-40.0, 40.0, 0), box_at(box_x, 1)],
    )
}

fn draw(device: &RenderDevice, renderer: &mut FrameRenderer, lab: &LabScene) -> Vec<u8> {
    let post = PostSettings::default();
    let mut frame = lab.as_frame_scene_with_quality(FrameQuality::LAB);
    frame.post = Some(&post);
    renderer.render_offscreen(device, &frame).expect("frame").pixels
}

fn on(cutoff: f32) -> RtReflectionsSettings {
    RtReflectionsSettings {
        on: true,
        roughness_cutoff: cutoff,
        ..RtReflectionsSettings::default()
    }
}

fn project(world: [f32; 3]) -> (f32, f32) {
    let view = regia_core::glam::camera::rh::view::look_at_mat4(
        EYE.into(),
        TARGET.into(),
        regia_core::glam::Vec3::Y,
    );
    let proj =
        regia_core::glam::camera::rh::proj::directx::perspective(FOV_Y, W as f32 / H as f32, 0.1, 200.0);
    let clip = proj * view * regia_core::glam::Vec3::from(world).extend(1.0);
    let ndc = clip.truncate() / clip.w;
    ((ndc.x * 0.5 + 0.5) * W as f32, (0.5 - ndc.y * 0.5) * H as f32)
}

/// The full-resolution pixel of the box centre's mirror image in the floor.
fn mirrored_box(box_x: f32) -> (u32, u32) {
    let (x, y) = project([box_x, -BOX_Y, 0.0]);
    (x as u32, y as u32)
}

fn read(device: &RenderDevice, renderer: &FrameRenderer, stage: RtReflectionsStage) -> RtReflectionsImage {
    renderer
        .read_rt_reflections_stage(device, stage)
        .expect("readback")
        .unwrap_or_else(|| panic!("no {stage:?} image"))
}

fn luma(t: [f32; 4]) -> f32 {
    0.2126 * t[0] + 0.7152 * t[1] + 0.0722 * t[2]
}

/// The traced texels of the window around `center` (half-resolution texel coordinates).
fn window(image: &RtReflectionsImage, center: (u32, u32), rx: u32, ry: u32) -> Vec<(u32, u32)> {
    let mut texels = Vec::new();
    for y in center.1.saturating_sub(ry)..(center.1 + ry).min(image.height) {
        for x in center.0.saturating_sub(rx)..(center.0 + rx).min(image.width) {
            if image.texel(x, y).is_some_and(|t| t[3] > 0.5) {
                texels.push((x, y));
            }
        }
    }
    texels
}

/// T = mean of (L_now - L_before)^2 over `texels`, relative to mean(L_now)^2 (ADR-10185).
fn frame_to_frame(now: &RtReflectionsImage, before: &RtReflectionsImage, texels: &[(u32, u32)]) -> f64 {
    let mut diff = 0.0f64;
    let mut sum = 0.0f64;
    for &(x, y) in texels {
        let a = f64::from(luma(now.texel(x, y).unwrap_or_default()));
        let b = f64::from(luma(before.texel(x, y).unwrap_or_default()));
        diff += (a - b) * (a - b);
        sum += a;
    }
    let n = texels.len().max(1) as f64;
    let mean = sum / n;
    diff / n / (mean * mean).max(1e-12)
}

/// Mean display-linear luminance over `texels`.
fn mean_luminance(image: &RtReflectionsImage, texels: &[(u32, u32)]) -> f64 {
    let mut sum = 0.0f64;
    for &(x, y) in texels {
        sum += f64::from(luma(image.texel(x, y).unwrap_or_default()));
    }
    sum / texels.len().max(1) as f64
}

/// Acceptance: on a static rough plane the frame-to-frame variance of the denoised reflection
/// falls below the ADR-10185 bars at exactly 16 frames, while the raw trace stays noisy.
#[test]
fn rt_reflections_noise_falls_over_frames() {
    let Some(device) = regia_test_utils::hwrt::ray_query_device() else {
        return;
    };
    let lab = scene(0.3, 0.9, 0.0);
    let mut renderer = FrameRenderer::new();
    renderer.set_rt_reflections(on(0.6)).expect("valid settings");
    let mut raw = Vec::new();
    let mut denoised = Vec::new();
    for _ in 0..16 {
        draw(&device, &mut renderer, &lab);
        raw.push(read(&device, &renderer, RtReflectionsStage::Trace));
        denoised.push(read(&device, &renderer, RtReflectionsStage::Denoised));
    }
    let report = renderer.rt_reflections_report();
    assert!(report.active, "{report:?}");
    assert_eq!(report.dispatches, 16);
    assert_eq!(report.history_frames, 15, "{report:?}");
    assert_eq!(report.denoise_dispatches, 16 * 5);

    let mirror = mirrored_box(0.0);
    let center = (mirror.0 / 2, mirror.1 / 2);
    let texels = window(&raw[0], center, 16, 10);
    assert!(
        texels.len() > 100,
        "the window holds traced floor: {}",
        texels.len()
    );
    let t_raw = frame_to_frame(&raw[15], &raw[14], &texels);
    let t_den2 = frame_to_frame(&denoised[1], &denoised[0], &texels);
    let t_den16 = frame_to_frame(&denoised[15], &denoised[14], &texels);
    let raw_mean = mean_luminance(&raw[15], &texels);
    let den_mean = mean_luminance(&denoised[15], &texels);
    let den_ratio = den_mean / raw_mean.max(1e-12);
    println!(
        "noise: T_raw(16) {t_raw:.6}, T_denoised(2) {t_den2:.6}, T_denoised(16) {t_den16:.6}, \
         mean raw {raw_mean:.6}, mean denoised {den_mean:.6}, den/raw {den_ratio:.6} over {} texels",
        texels.len(),
    );
    assert!(
        t_raw >= 1e-3,
        "the stimulus must be noisy: a rough floor's raw trace changes every frame (T_raw {t_raw})"
    );
    assert!(
        den_ratio >= DENOISED_MEAN_LUMA_FLOOR,
        "the denoised reflection must stay non-trivial: den/raw mean luminance {den_ratio} < \
         {DENOISED_MEAN_LUMA_FLOOR} (raw {raw_mean}, denoised {den_mean})"
    );
    assert!(
        t_den16 <= 0.25 * t_den2,
        "the denoised reflection must settle: T(16) {t_den16} > 0.25 x T(2) {t_den2}"
    );
    assert!(
        t_den16 <= 0.05 * t_raw,
        "the denoised reflection must be far quieter than the trace: T(16) {t_den16} > 0.05 x T_raw {t_raw}"
    );
}

/// The full-resolution rectangle (x0, y0, x1, y1) the box's front face (z = +half) covers at `box_x`:
/// the inner bounds of its four projected corners.
fn front_face(box_x: f32) -> (f32, f32, f32, f32) {
    let h = BOX_HALF;
    let corners = [
        project([box_x - h, BOX_Y - h, h]),
        project([box_x + h, BOX_Y - h, h]),
        project([box_x - h, BOX_Y + h, h]),
        project([box_x + h, BOX_Y + h, h]),
    ];
    let x0 = corners[0].0.max(corners[2].0);
    let x1 = corners[1].0.min(corners[3].0);
    let y0 = corners[2].1.max(corners[3].1);
    let y1 = corners[0].1.min(corners[1].1);
    (x0, y0, x1, y1)
}

/// The full-resolution bounds of the whole box at `box_x` (all eight corners).
fn box_bounds(box_x: f32) -> (f32, f32, f32, f32) {
    let h = BOX_HALF;
    let mut b = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
    for dx in [-h, h] {
        for dy in [-h, h] {
            for dz in [-h, h] {
                let (x, y) = project([box_x + dx, BOX_Y + dy, dz]);
                b = (b.0.min(x), b.1.min(y), b.2.max(x), b.3.max(y));
            }
        }
    }
    b
}

/// Acceptance: a traced box moves; on the next frame every texel it uncovered starts its history
/// over (length 1 on floor, 0 on untraced sky: nothing stale), while the floor that stayed in view
/// keeps its history.
#[test]
fn rt_reflections_history_rejects_disocclusion() {
    let Some(device) = regia_test_utils::hwrt::ray_query_device() else {
        return;
    };
    let (first, second) = (-3.0, 3.0);
    let mut renderer = FrameRenderer::new();
    renderer.set_rt_reflections(on(0.6)).expect("valid settings");
    for _ in 0..4 {
        draw(&device, &mut renderer, &scene(0.3, 0.2, first));
    }
    let before = read(&device, &renderer, RtReflectionsStage::History);
    draw(&device, &mut renderer, &scene(0.3, 0.2, second));
    let after = read(&device, &renderer, RtReflectionsStage::History);
    assert_eq!(renderer.rt_reflections_report().history_frames, 4);

    // Half-resolution texel t covers full pixel 2t (the trace's top-left pixel of each block).
    let margin = 2.0;
    let face = front_face(first);
    let gone = box_bounds(second);
    let mut mask = Vec::new();
    for y in 0..after.height {
        for x in 0..after.width {
            let (fx, fy) = (2.0 * x as f32, 2.0 * y as f32);
            let inside = fx >= face.0 + 2.0 * margin
                && fx <= face.2 - 2.0 * margin
                && fy >= face.1 + 2.0 * margin
                && fy <= face.3 - 2.0 * margin;
            let near_second = fx >= gone.0 - 2.0 * margin
                && fx <= gone.2 + 2.0 * margin
                && fy >= gone.1 - 2.0 * margin
                && fy <= gone.3 + 2.0 * margin;
            if inside && !near_second {
                mask.push((x, y));
            }
        }
    }
    assert!(mask.len() >= 20, "the uncovered mask is {} texels", mask.len());
    let length = |image: &RtReflectionsImage, (x, y): (u32, u32)| image.texel(x, y).unwrap_or_default()[3];
    let held: Vec<_> = mask.iter().filter(|&&t| length(&before, t) < 2.0).collect();
    assert!(
        held.is_empty(),
        "the box was traced and accumulating there before it moved: {:?}",
        &held[..held.len().min(8)]
    );
    // Uncovered floor starts over at length 1; uncovered sky is not traced (length 0). Anything
    // longer carries the box's history: stale.
    let stale: Vec<_> = mask
        .iter()
        .map(|&t| (t, length(&after, t)))
        .filter(|&(_, len)| len > 1.0)
        .collect();
    assert!(
        stale.is_empty(),
        "texels uncovered by the box must start over (history 1): {:?}",
        &stale[..stale.len().min(8)]
    );
    let fresh = mask.iter().filter(|&&t| length(&after, t) == 1.0).count();
    assert!(
        fresh >= 10,
        "the box uncovered traced floor: {fresh} of {} mask texels",
        mask.len()
    );
    // The floor away from both places kept its history.
    let open = project([-9.0, 0.0, 6.0]);
    let open = ((open.0 / 2.0) as u32, (open.1 / 2.0) as u32);
    assert!(
        length(&after, open) >= 2.0,
        "the open floor keeps its history: {}",
        length(&after, open)
    );
}

/// sRGB-encoded byte to linear.
fn linear(byte: u8) -> f64 {
    let c = f64::from(byte) / 255.0;
    if c <= 0.04045 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

fn strip_luma(pixels: &[u8], xs: std::ops::Range<u32>, ys: std::ops::Range<u32>) -> f64 {
    let (mut sum, mut n) = (0.0, 0.0);
    for y in ys {
        for x in xs.clone() {
            let i = ((y * W + x) * 4) as usize;
            sum +=
                0.2126 * linear(pixels[i]) + 0.7152 * linear(pixels[i + 1]) + 0.0722 * linear(pixels[i + 2]);
            n += 1.0;
        }
    }
    sum / f64::max(n, 1.0)
}

/// Acceptance: where the floor's roughness crosses the cutoff (0.38 | 0.42 under 0.4), the
/// composite adds no luminance step beyond the one the forward pass already has.
#[test]
fn rt_reflections_cutoff_has_no_seam() {
    let Some(device) = regia_test_utils::hwrt::ray_query_device() else {
        return;
    };
    let lab = base_scene(
        vec![floor_material(0.38), floor_material(0.42), box_material(0.9)],
        vec![
            floor_mesh(-40.0, 0.0, 0),
            floor_mesh(0.0, 40.0, 1),
            box_at(0.0, 2),
        ],
    );
    let mirror = mirrored_box(0.0);
    let seam = (project([0.0, 0.0, 0.0]).0).round() as u32;
    let rows = mirror.1.saturating_sub(8)..(mirror.1 + 8).min(H);
    let step = |pixels: &[u8]| {
        let left = strip_luma(pixels, seam - 7..seam - 3, rows.clone());
        let right = strip_luma(pixels, seam + 3..seam + 7, rows.clone());
        (left - right).abs() / (0.5 * (left + right)).max(1e-9)
    };
    let mut off = FrameRenderer::new();
    let plain = draw(&device, &mut off, &lab);
    let mut renderer = FrameRenderer::new();
    renderer.set_rt_reflections(on(0.4)).expect("valid settings");
    let mut traced = Vec::new();
    for _ in 0..8 {
        traced = draw(&device, &mut renderer, &lab);
    }
    let report = renderer.rt_reflections_report();
    assert!(report.active, "{report:?}");
    // The smoother tile is traced next to the seam (non-zero weight), the rougher one is not.
    let trace = read(&device, &renderer, RtReflectionsStage::Trace);
    let left_texel = trace.texel((seam - 6) / 2, mirror.1 / 2).unwrap_or_default();
    let right_texel = trace.texel((seam + 6) / 2, mirror.1 / 2).unwrap_or_default();
    assert!(left_texel[3] > 0.0, "the 0.38 tile is traced: {left_texel:?}");
    assert_eq!(right_texel[3], 0.0, "the 0.42 tile is not: {right_texel:?}");
    let (step_off, step_on) = (step(&plain), step(&traced));
    println!("seam: luminance step off {step_off:.4}, on {step_on:.4} (seam column {seam}, rows {rows:?})");
    assert!(
        step_on <= step_off + 0.02,
        "the composite adds a seam at the cutoff: step {step_on:.4} on vs {step_off:.4} off"
    );
}

/// Regression (ADR-13955): a bright reflection whose pre-exposed luma exceeds 256 (so `lum1^2`
/// exceeds f16 max 65504) must keep finite luminance moments and finite denoised radiance once
/// history length reaches 4 or more.
#[test]
fn rt_reflections_bright_highlight_history_moments_stay_finite() {
    let Some(device) = regia_test_utils::hwrt::ray_query_device() else {
        return;
    };
    let bright_box = LabMaterial {
        base_color: [0.9, 0.9, 0.9, 1.0],
        roughness: 0.9,
        emissive: [1.0, 1.0, 1.0],
        emissive_intensity: 4_000_000.0,
        ..LabMaterial::default()
    };
    // Roughness 0.08 keeps `dn_max_history` above 10 (>= 4) while keeping GGX rays concentrated
    // on the bright box so its reflection stays above luma 256 across frames.
    let lab = base_scene(
        vec![floor_material(0.08), bright_box],
        vec![floor_mesh(-40.0, 40.0, 0), box_at(0.0, 1)],
    );
    let mut renderer = FrameRenderer::new();
    renderer.set_rt_reflections(on(0.6)).expect("valid settings");
    for _ in 0..6 {
        draw(&device, &mut renderer, &lab);
    }
    let report = renderer.rt_reflections_report();
    assert!(report.active, "{report:?}");
    assert_eq!(report.history_frames, 5, "{report:?}");

    let history = read(&device, &renderer, RtReflectionsStage::History);
    let denoised = read(&device, &renderer, RtReflectionsStage::Denoised);
    let mirror = mirrored_box(0.0);
    let center = (mirror.0 / 2, mirror.1 / 2);

    let mut bright_count = 0usize;
    let mut non_finite_moments = Vec::new();
    for y in center.1.saturating_sub(6)..(center.1 + 6).min(history.height) {
        for x in center.0.saturating_sub(8)..(center.0 + 8).min(history.width) {
            let h = history.texel(x, y).unwrap_or_default();
            let d = denoised.texel(x, y).unwrap_or_default();
            assert!(
                d.iter().all(|c| c.is_finite()),
                "denoised texel ({x}, {y}) must be finite: {d:?}"
            );
            // h = [dist, lum1, lum2, len]
            if h[1] > 256.0 && h[3] >= 4.0 {
                bright_count += 1;
                if !h[2].is_finite() || h[2] <= 65_504.0 || h[2] < h[1] * h[1] * 0.99 {
                    non_finite_moments.push(((x, y), h));
                }
            }
        }
    }
    assert!(
        bright_count >= 10,
        "expected at least 10 bright reflection texels with lum1 > 256 and len >= 4, found {bright_count}"
    );
    assert!(
        non_finite_moments.is_empty(),
        "bright highlight second moment lum2 must stay finite and above 65504 in Rgba32Float \
         history_meta: {:?}",
        &non_finite_moments[..non_finite_moments.len().min(8)]
    );
}
