// SPDX-License-Identifier: MPL-2.0
//! Moment-based order-independent transparency (ADR-10993): the GPU passes
//! (`regia_render::oit_moments::gpu`) against the CPU sorted reference
//! ([`regia_render::oit_moments::composite_sorted`]), in every draw order, with additive light,
//! colored panes and the early-out; and the frame of every preset unchanged by the new mode.
//!
//! The quads are screen-space rectangles with integer pixel edges, so the fragments of a pixel are
//! exactly the quads whose rectangle holds its center, and every expected value is arithmetic on
//! them. Mean ΔE is taken over the pixels at least one quad covers.

use regia_render::oit_moments::gpu::{MomentQuad, MomentQuadImage, MomentQuadRenderer, MomentQuadScene};
use regia_render::oit_moments::{
    DepthWarp, MomentFragment, composite_moments, composite_sorted, delta_e_linear,
};
use regia_render::{
    ALPHA_BLEND, DirectionalLightUniform, FrameQuality, FrameRenderer, LabMaterial, LabMesh, LabScene,
    LabVertex, OitMode, PostSettings, RenderDevice, RenderProfile, RenderProfilePreset,
};

const WARP: DepthWarp = DepthWarp { near: 0.5, far: 50.0 };

/// Every image of one fixture, whatever the draw order, is within this of every other, per channel.
/// The passes sum in draw order: 32-bit floats in the moments pass and half floats (11-bit
/// mantissa) in the shading pass, so two orders round differently. Half an 8-bit step.
const ORDER_EPSILON: f32 = 0.5 / 255.0;

fn device() -> RenderDevice {
    RenderDevice::shared_headless().expect("headless device")
}

fn renderer(device: &RenderDevice) -> MomentQuadRenderer {
    MomentQuadRenderer::new(device).expect("this device runs the moments passes (FLOAT32_BLENDABLE)")
}

fn quad(rect: [u32; 4], fragment: MomentFragment) -> MomentQuad {
    MomentQuad {
        rect: rect.map(|v| v as f32),
        fragment,
    }
}

fn scene(
    width: u32,
    height: u32,
    background: [f32; 3],
    quads: Vec<MomentQuad>,
    early_out: bool,
) -> MomentQuadScene {
    MomentQuadScene {
        width,
        height,
        background,
        warp: WARP,
        quads,
        early_out,
    }
}

/// The fragments of pixel `(x, y)`: the quads whose rectangle holds its center.
fn fragments_at(quads: &[MomentQuad], x: u32, y: u32) -> Vec<MomentFragment> {
    let (cx, cy) = (x as f32 + 0.5, y as f32 + 0.5);
    quads
        .iter()
        .filter(|q| cx >= q.rect[0] && cx < q.rect[2] && cy >= q.rect[1] && cy < q.rect[3])
        .map(|q| q.fragment)
        .collect()
}

/// Every permutation of `0..n` (Heap's algorithm).
fn permutations(n: usize) -> Vec<Vec<usize>> {
    let mut items: Vec<usize> = (0..n).collect();
    let mut out = vec![items.clone()];
    let mut c = vec![0usize; n];
    let mut i = 0;
    while i < n {
        if c[i] < i {
            if i.is_multiple_of(2) {
                items.swap(0, i);
            } else {
                items.swap(c[i], i);
            }
            out.push(items.clone());
            c[i] += 1;
            i = 0;
        } else {
            c[i] = 0;
            i += 1;
        }
    }
    out
}

fn reorder(quads: &[MomentQuad], order: &[usize]) -> Vec<MomentQuad> {
    order.iter().map(|&i| quads[i]).collect()
}

const W6: u32 = 48;
const H6: u32 = 32;
const BACKGROUND: [f32; 3] = [0.2, 0.2, 0.2];

/// Six overlapping colored quads at six depths: their rectangles overlap in many combinations,
/// up to all six in one pixel.
fn six_quads() -> Vec<MomentQuad> {
    vec![
        quad([0, 0, 32, 20], MomentFragment::over([0.9, 0.1, 0.1], 0.5, 2.0)),
        quad([8, 4, 40, 24], MomentFragment::over([0.1, 0.8, 0.2], 0.45, 3.0)),
        quad([16, 8, 48, 28], MomentFragment::over([0.15, 0.2, 0.9], 0.6, 4.0)),
        quad([4, 12, 28, 32], MomentFragment::over([0.9, 0.8, 0.1], 0.35, 5.0)),
        quad([20, 0, 44, 16], MomentFragment::over([0.8, 0.2, 0.8], 0.55, 6.5)),
        quad([12, 6, 36, 30], MomentFragment::over([0.1, 0.8, 0.8], 0.4, 8.0)),
    ]
}

/// `(mean, max)` ΔE of `image` against the sorted reference, over the covered pixels.
fn delta_e_against_sorted(image: &MomentQuadImage, quads: &[MomentQuad], background: [f32; 3]) -> (f64, f64) {
    let (mut sum, mut max, mut count) = (0.0, 0.0f64, 0u32);
    for y in 0..image.height {
        for x in 0..image.width {
            let fragments = fragments_at(quads, x, y);
            if fragments.is_empty() {
                continue;
            }
            let de = delta_e_linear(image.at(x, y), composite_sorted(background, &fragments));
            sum += de;
            max = max.max(de);
            count += 1;
        }
    }
    (sum / f64::from(count.max(1)), max)
}

/// The six quads in every one of the 720 draw orders: mean ΔE (CIEDE2000) against the CPU sorted
/// reference at most 2.0 and max at most 6.0 in each. Weighted blended over the same fragments is
/// recorded for comparison (its CPU model, `regia_render::oit::composite`, which its frame matches).
#[test]
fn oit_moments_close_to_sorted() {
    let device = device();
    let passes = renderer(&device);
    let quads = six_quads();
    let (mut worst_mean, mut worst_max) = (0.0f64, 0.0f64);
    for order in permutations(quads.len()) {
        let drawn = reorder(&quads, &order);
        let image = passes
            .render(&device, &scene(W6, H6, BACKGROUND, drawn, false))
            .expect("render");
        let (mean, max) = delta_e_against_sorted(&image, &quads, BACKGROUND);
        assert!(mean <= 2.0, "order {order:?}: mean ΔE {mean}");
        assert!(max <= 6.0, "order {order:?}: max ΔE {max}");
        worst_mean = worst_mean.max(mean);
        worst_max = worst_max.max(max);
    }
    // Weighted blended, for the record.
    let (mut sum, mut weighted_max, mut count) = (0.0, 0.0f64, 0u32);
    for y in 0..H6 {
        for x in 0..W6 {
            let fragments = fragments_at(&quads, x, y);
            if fragments.is_empty() {
                continue;
            }
            let layers: Vec<regia_render::oit::OitFragment> = fragments
                .iter()
                .map(|f| regia_render::oit::OitFragment {
                    color: f.color,
                    alpha: f.alpha,
                    premultiplied: false,
                    distance: f.distance,
                })
                .collect();
            let de = delta_e_linear(
                regia_render::oit::composite(BACKGROUND, &layers),
                composite_sorted(BACKGROUND, &fragments),
            );
            sum += de;
            weighted_max = weighted_max.max(de);
            count += 1;
        }
    }
    let weighted_mean = sum / f64::from(count.max(1));
    eprintln!(
        "oit_moments_close_to_sorted: moments worst mean ΔE {worst_mean:.3}, worst max {worst_max:.3} over 720 \
         orders; weighted blended mean {weighted_mean:.3}, max {weighted_max:.3}"
    );
    assert!(
        worst_mean < weighted_mean,
        "moments {worst_mean} against weighted {weighted_mean}"
    );
}

/// Every draw order of the six quads gives the same image within [`ORDER_EPSILON`] per channel,
/// and the GPU passes agree with the CPU model of the same arithmetic.
#[test]
fn oit_moments_order_independent() {
    let device = device();
    let passes = renderer(&device);
    let quads = six_quads();
    let first = passes
        .render(&device, &scene(W6, H6, BACKGROUND, quads.clone(), false))
        .expect("render");
    let mut cpu_gap = 0.0f32;
    for y in 0..H6 {
        for x in 0..W6 {
            let cpu = composite_moments(BACKGROUND, &fragments_at(&quads, x, y), WARP, false).color;
            for (a, b) in first.at(x, y).iter().zip(cpu) {
                cpu_gap = cpu_gap.max((a - b).abs());
            }
        }
    }
    assert!(cpu_gap <= 2.0e-3, "GPU against the CPU model: {cpu_gap}");
    let mut worst = 0.0f32;
    for order in permutations(quads.len()) {
        let image = passes
            .render(
                &device,
                &scene(W6, H6, BACKGROUND, reorder(&quads, &order), false),
            )
            .expect("render");
        for (a, b) in image.pixels.iter().zip(&first.pixels) {
            for (p, q) in a.iter().zip(b) {
                worst = worst.max((p - q).abs());
            }
        }
    }
    eprintln!(
        "oit_moments_order_independent: largest per-channel difference {worst:e} (epsilon {ORDER_EPSILON:e})"
    );
    assert!(worst <= ORDER_EPSILON, "{worst}");
}

/// An additive particle behind a 50 % grey pane shows at 50 % (± 3 %) of its unoccluded value,
/// in either draw order. (Weighted blended draws additive light after its composite, so there it
/// shows at about 100 %: `book/agents/oit.md` Limits.)
#[test]
fn oit_particles_dimmed_behind_glass() {
    let device = device();
    let passes = renderer(&device);
    let glow = [0.6, 0.3, 0.1];
    let pane = quad([0, 0, 16, 16], MomentFragment::over([0.5; 3], 0.5, 3.0));
    let particle = quad([0, 0, 32, 16], MomentFragment::additive(glow, 6.0));
    let pane_only = passes
        .render(&device, &scene(32, 16, [0.0; 3], vec![pane], false))
        .expect("pane");
    for quads in [vec![pane, particle], vec![particle, pane]] {
        let image = passes
            .render(&device, &scene(32, 16, [0.0; 3], quads, false))
            .expect("render");
        let behind = image.at(8, 8);
        let base = pane_only.at(8, 8);
        let clear = image.at(24, 8);
        for (c, (((unoccluded, glow_c), behind_c), base_c)) in
            clear.iter().zip(glow).zip(behind).zip(base).enumerate()
        {
            assert!((unoccluded - glow_c).abs() < 1.0e-3, "{clear:?}");
            let share = (behind_c - base_c) / unoccluded;
            assert!(
                (share - 0.5).abs() <= 0.03,
                "channel {c}: {share} ({behind:?} over {base:?})"
            );
        }
    }
}

/// White light through a red pane and then a blue pane is the product of their tints, per
/// channel, in either draw order.
#[test]
fn oit_colored_tint() {
    let device = device();
    let passes = renderer(&device);
    let red = [1.0, 0.2, 0.2];
    let blue = [0.2, 0.2, 1.0];
    let near = quad([0, 0, 16, 16], MomentFragment::filter(red, 3.0));
    let far = quad([0, 0, 16, 16], MomentFragment::filter(blue, 5.0));
    let expected = [red[0] * blue[0], red[1] * blue[1], red[2] * blue[2]];
    for quads in [vec![near, far], vec![far, near]] {
        let image = passes
            .render(&device, &scene(16, 16, [1.0; 3], quads, false))
            .expect("render");
        let got = image.at(8, 8);
        for (g, e) in got.iter().zip(expected) {
            assert!((g - e).abs() <= 5.0e-4, "{got:?} against {expected:?}");
        }
    }
}

/// Twenty layers behind an almost opaque smoke wall: the early-out skips fragments (counted) and
/// the image matches the run without it within ΔE 1.
#[test]
fn oit_early_out_counts() {
    let device = device();
    let passes = renderer(&device);
    let (w, h) = (16, 16);
    let mut quads = vec![quad(
        [0, 0, w, h],
        MomentFragment::over([0.4, 0.4, 0.45], 0.999, 2.0),
    )];
    for i in 0..20u32 {
        let t = i as f32 / 19.0;
        quads.push(quad(
            [0, 0, w, h],
            MomentFragment::over([0.9 * t, 0.5, 0.9 * (1.0 - t)], 0.3, 3.0 + i as f32),
        ));
    }
    // Shuffled so the wall does not draw first.
    quads.swap(0, 11);
    let full = passes
        .render(&device, &scene(w, h, [0.1, 0.6, 0.2], quads.clone(), false))
        .expect("render");
    let skipping = passes
        .render(&device, &scene(w, h, [0.1, 0.6, 0.2], quads, true))
        .expect("render");
    let fragments = 21 * w * h;
    assert_eq!(full.skipped, 0);
    assert_eq!(full.shaded, fragments);
    assert!(skipping.skipped > 0, "{} skipped", skipping.skipped);
    assert_eq!(skipping.skipped + skipping.shaded, fragments);
    let mut worst = 0.0f64;
    for (a, b) in full.pixels.iter().zip(&skipping.pixels) {
        worst = worst.max(delta_e_linear(*a, *b));
    }
    eprintln!(
        "oit_early_out_counts: {} of {fragments} fragments skipped, worst ΔE {worst:.4}",
        skipping.skipped
    );
    assert!(worst <= 1.0, "{worst}");
}

// ---- The frame: the new mode changes nothing on any preset (`oit_default_identical`).

const FW: u32 = 96;
const FH: u32 = 64;

fn unlit(color: [f32; 3], alpha: f32, mode: u32) -> LabMaterial {
    LabMaterial {
        base_color: [color[0], color[1], color[2], alpha],
        alpha_mode: mode,
        unlit: true,
        double_sided: true,
        ..LabMaterial::default()
    }
}

fn plate(x: [f32; 2], y: [f32; 2], z: f32, material: usize) -> LabMesh {
    let n = [0.0, 0.0, 1.0];
    LabMesh {
        vertices: vec![
            LabVertex::from_pos_normal_uv([x[0], y[0], z], n, [0.0, 0.0]),
            LabVertex::from_pos_normal_uv([x[1], y[0], z], n, [1.0, 0.0]),
            LabVertex::from_pos_normal_uv([x[1], y[1], z], n, [1.0, 1.0]),
            LabVertex::from_pos_normal_uv([x[0], y[1], z], n, [0.0, 1.0]),
        ],
        indices: vec![0, 1, 2, 0, 2, 3],
        material,
        ..LabMesh::unskinned()
    }
}

fn frame_scene() -> LabScene {
    LabScene {
        width: FW,
        height: FH,
        eye: [0.0, 0.0, 4.0],
        target: [0.0, 0.0, 0.0],
        fov_y: 0.6,
        near: 0.1,
        far: 100.0,
        depth_prepass: false,
        directional_shadows: false,
        ibl: false,
        exposure_ev: 13.0,
        ambient_lux: 0.0,
        double_sided: false,
        post: Some(PostSettings {
            enabled: true,
            bloom: false,
            auto_exposure: false,
            taa: false,
            ..PostSettings::default()
        }),
        directional: DirectionalLightUniform::new([0.0, 0.0, -1.0], [1.0; 3], 20_000.0),
        local_lights: Vec::new(),
        materials: vec![
            unlit([0.2, 0.4, 0.6], 1.0, regia_render::ALPHA_OPAQUE),
            unlit([0.9, 0.3, 0.1], 0.5, ALPHA_BLEND),
            unlit([0.1, 0.8, 0.3], 0.4, ALPHA_BLEND),
        ],
        meshes: vec![
            plate([-20.0, 20.0], [-20.0, 20.0], -2.0, 0),
            plate([-0.8, 0.4], [-0.6, 0.6], 0.0, 1),
            plate([-0.3, 0.9], [-0.4, 0.5], -0.5, 2),
        ],
    }
}

/// Two frames of `quality` on a fresh renderer: the second frame's output bytes and the report.
fn frame(device: &RenderDevice, lab: &LabScene, quality: FrameQuality) -> (Vec<u8>, regia_render::OitStats) {
    let scene = lab.as_frame_scene_with_quality(quality);
    let mut renderer = FrameRenderer::new();
    renderer.render_offscreen(device, &scene).expect("frame");
    let image = renderer.render_offscreen(device, &scene).expect("frame").pixels;
    (image, renderer.oit_stats())
}

/// Every preset renders byte for byte as before with the mode set to moments and the switch as the
/// preset has it (off): the mode alone changes nothing.
#[test]
fn oit_default_identical() {
    let device = device();
    for preset in RenderProfilePreset::ALL {
        let profile = RenderProfile::from_preset(preset);
        assert_eq!(profile.oit_mode, OitMode::Weighted, "{preset:?}");
        assert!(!profile.order_independent_transparency, "{preset:?}");
        let base = FrameQuality::from_profile(&profile);
        let moments = FrameQuality {
            oit_mode: OitMode::Moments,
            ..base
        };
        let (a, _) = frame(&device, &frame_scene(), base);
        let (b, stats) = frame(&device, &frame_scene(), moments);
        assert!(a == b, "{preset:?}: the mode alone moved the frame");
        assert_eq!(stats.reason, Some("profile_off"), "{preset:?}");
        assert_eq!(stats.mode_requested, OitMode::Moments, "{preset:?}");
        // With the switch off the report still names the mode the frame is set up for, the same
        // way a frame with the switch on reports it.
        let (expected_mode, expected_fallback) = if stats.moments_capable {
            (OitMode::Moments, None)
        } else {
            (OitMode::Weighted, Some("moments_unsupported"))
        };
        assert_eq!(stats.mode, expected_mode, "{preset:?}: {stats:?}");
        assert_eq!(stats.mode_fallback, expected_fallback, "{preset:?}: {stats:?}");
    }
}

fn lab_quality(oit: bool, mode: OitMode) -> FrameQuality {
    FrameQuality {
        order_independent_transparency: oit,
        oit_mode: mode,
        specular_aa: false,
        ..FrameQuality::LAB
    }
}

/// The HDR image of the second of two frames.
fn hdr(
    device: &RenderDevice,
    lab: &LabScene,
    quality: FrameQuality,
) -> (Vec<[f32; 3]>, regia_render::OitStats) {
    let scene = lab.as_frame_scene_with_quality(quality);
    let mut renderer = FrameRenderer::new();
    renderer.render_offscreen(device, &scene).expect("frame");
    renderer.request_hdr_capture();
    renderer.render_offscreen(device, &scene).expect("frame");
    let image = renderer
        .take_hdr_capture(device)
        .expect("hdr readback")
        .expect("the post stack ran, so the HDR copy exists")
        .rgb;
    (image, renderer.oit_stats())
}

/// Three colored plates in front of each other, in two mesh orders: with the moments mode the
/// frame's center pixel is within ΔE 2 of the sorted result in both, and nearer to it than the
/// weighted frame.
#[test]
fn oit_moments_frame_close_to_sorted() {
    let device = device();
    let layers = [
        ([0.9, 0.1, 0.1], 0.5, 0.0),
        ([0.1, 0.8, 0.2], 0.45, -0.5),
        ([0.15, 0.2, 0.9], 0.6, -1.0),
    ];
    let background = [0.2, 0.4, 0.6];
    let fragments: Vec<MomentFragment> = layers
        .iter()
        .map(|&(color, alpha, z)| MomentFragment::over(color, alpha, 4.0 - z))
        .collect();
    let sorted = composite_sorted(background, &fragments);
    for reversed in [false, true] {
        let mut lab = frame_scene();
        lab.materials.truncate(1);
        lab.meshes.truncate(1);
        let mut order: Vec<usize> = (0..layers.len()).collect();
        if reversed {
            order.reverse();
        }
        for i in order {
            let (color, alpha, z) = layers[i];
            lab.materials.push(unlit(color, alpha, ALPHA_BLEND));
            let material = lab.materials.len() - 1;
            lab.meshes.push(plate([-0.6, 0.6], [-0.4, 0.4], z, material));
        }
        let (moments, stats) = hdr(&device, &lab, lab_quality(true, OitMode::Moments));
        assert_eq!(stats.reason, None, "{stats:?}");
        assert_eq!(stats.mode, OitMode::Moments, "{stats:?}");
        assert_eq!(stats.drawn, 3, "{stats:?}");
        let (weighted, _) = hdr(&device, &lab, lab_quality(true, OitMode::Weighted));
        let center = ((FH / 2) * FW + FW / 2) as usize;
        let de_moments = delta_e_linear(moments[center], sorted);
        let de_weighted = delta_e_linear(weighted[center], sorted);
        eprintln!(
            "oit_moments_frame_close_to_sorted (reversed {reversed}): moments {:?} ΔE {de_moments:.3}, weighted {:?} ΔE {de_weighted:.3}, sorted {sorted:?}",
            moments[center], weighted[center]
        );
        assert!(de_moments <= 2.0, "{de_moments}");
        assert!(de_moments < de_weighted, "{de_moments} against {de_weighted}");
    }
}

/// An additive material behind a 50 % grey pane in the frame: with the moments mode it shows at
/// 50 % (± 3 %) of its value; the weighted mode draws it after the composite, undimmed.
#[test]
fn oit_moments_frame_additive_dimmed() {
    let device = device();
    let glow = [0.6, 0.3, 0.1];
    let with = |additive: bool| {
        let mut lab = frame_scene();
        lab.materials.truncate(1);
        lab.meshes.truncate(1);
        lab.materials[0] = unlit([0.0; 3], 1.0, regia_render::ALPHA_OPAQUE);
        lab.materials.push(unlit([0.5; 3], 0.5, ALPHA_BLEND));
        lab.meshes.push(plate([-0.6, 0.6], [-0.4, 0.4], 0.0, 1));
        if additive {
            lab.materials.push(unlit(glow, 1.0, regia_render::ALPHA_ADDITIVE));
            lab.meshes.push(plate([-0.6, 0.6], [-0.4, 0.4], -1.0, 2));
        }
        lab
    };
    let center = ((FH / 2) * FW + FW / 2) as usize;
    for (mode, expected, tolerance) in [(OitMode::Moments, 0.5, 0.03), (OitMode::Weighted, 1.0, 0.03)] {
        let (pane, _) = hdr(&device, &with(false), lab_quality(true, mode));
        let (both, stats) = hdr(&device, &with(true), lab_quality(true, mode));
        assert_eq!(stats.reason, None, "{mode:?}: {stats:?}");
        for (c, glow_c) in glow.iter().enumerate() {
            let share = (both[center][c] - pane[center][c]) / glow_c;
            eprintln!("oit_moments_frame_additive_dimmed {mode:?}: channel {c} at {share:.4}");
            assert!(
                (share - expected).abs() <= tolerance,
                "{mode:?} channel {c}: {share}"
            );
        }
    }
}

/// Fixed-step card measurement, with no timing assertion: twenty smoke layers, an additive
/// emitter and a refracting pane at 1280×720. Glass keeps its sorted pass in every mode. The
/// camera moves every frame so the static-screen cache cannot replace the measured work.
#[test]
#[ignore = "GPU timestamp measurement; run on an exclusively locked card"]
fn oit_smoke_and_glass_gpu_cost() {
    let device = device();
    assert!(
        device.capabilities.timestamp_mode.is_timed(),
        "timestamps required"
    );
    let mut lab = frame_scene();
    lab.width = 1280;
    lab.height = 720;
    lab.materials.truncate(1);
    lab.meshes.truncate(1);
    for layer in 0usize..20 {
        let color = if layer.is_multiple_of(2) {
            [0.3, 0.35, 0.4]
        } else {
            [0.5, 0.3, 0.2]
        };
        lab.materials.push(unlit(color, 0.12, ALPHA_BLEND));
        lab.meshes.push(plate(
            [-1.7, 1.7],
            [-1.0, 1.0],
            -1.5 + layer as f32 * 0.08,
            lab.materials.len() - 1,
        ));
    }
    lab.materials
        .push(unlit([0.6, 0.3, 0.1], 1.0, regia_render::ALPHA_ADDITIVE));
    lab.meshes
        .push(plate([-0.5, 0.5], [-0.5, 0.5], -1.7, lab.materials.len() - 1));
    lab.materials.push(LabMaterial {
        base_color: [0.8, 0.9, 1.0, 0.2],
        transmission: 1.0,
        transmission_thickness: 0.05,
        roughness: 0.05,
        double_sided: true,
        ..LabMaterial::default()
    });
    lab.meshes
        .push(plate([-1.0, 1.0], [-0.8, 0.8], 0.3, lab.materials.len() - 1));
    let modes = [
        ("sorted", false, OitMode::Weighted),
        ("weighted", true, OitMode::Weighted),
        ("moments", true, OitMode::Moments),
    ];
    let mut renderers = modes.map(|_| {
        let mut renderer = FrameRenderer::new();
        renderer.set_gpu_timing(&device, true);
        renderer
    });
    let mut samples: [Vec<[f32; 3]>; 3] = std::array::from_fn(|_| Vec::new());
    let mut last_sample = [0; 3];
    const WARM: usize = 12;
    const STEPS: usize = 48;
    for step in 0..STEPS {
        for (index, (name, enabled, mode)) in modes.iter().enumerate() {
            let mut quality = lab_quality(*enabled, *mode);
            quality.screen_space_refraction = true;
            let mut scene = lab.as_frame_scene_with_quality(quality);
            scene.eye[0] += step as f32 * 0.001;
            let renderer = &mut renderers[index];
            renderer
                .render_offscreen(&device, &scene)
                .expect("measured frame");
            if step >= WARM {
                let stats = renderer.oit_stats();
                if *enabled {
                    assert_eq!(stats.reason, None, "{name}: {stats:?}");
                    assert_eq!(stats.mode, *mode, "{name}: {stats:?}");
                    assert_eq!(stats.drawn, if *mode == OitMode::Moments { 21 } else { 20 });
                } else {
                    assert_eq!(stats.reason, Some("profile_off"), "{stats:?}");
                }
                let gpu = renderer.gpu_timings();
                if gpu.sample_id != last_sample[index] {
                    samples[index].push([gpu.frame_ms, gpu.forward_ms, gpu.forward_glass_ms]);
                    last_sample[index] = gpu.sample_id;
                }
            }
        }
    }
    eprintln!(
        "oit_smoke_and_glass_gpu_cost adapter={:?} backend={:?} 1280x720; 20 smoke + additive + refracting pane; {WARM} warm, {} measured; interleaved modes; GPU timestamps (readback excluded)",
        device.capabilities.adapter_name,
        device.capabilities.backend,
        STEPS - WARM,
    );
    for (((name, _, _), samples), renderer) in modes.iter().zip(samples).zip(&renderers) {
        assert!(!samples.is_empty(), "{name}: no GPU timestamp samples published");
        let means: [f32; 3] = std::array::from_fn(|column| {
            samples.iter().map(|row| row[column]).sum::<f32>() / samples.len() as f32
        });
        eprintln!(
            "{name}: frame {:.4} ms, forward {:.4} ms, forward_glass {:.4} ms; {} samples; {:?}",
            means[0],
            means[1],
            means[2],
            samples.len(),
            renderer.oit_stats(),
        );
    }
}
