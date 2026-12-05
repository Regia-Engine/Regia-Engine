// SPDX-License-Identifier: MPL-2.0
//! The resident texture budget holds while sets are pending (PO-175), on lavapipe or a card.
//!
//! `stream_oom_survives` step 1 failed on lavapipe only, with 21,495,296 bytes resident under a
//! 20 MiB budget. Lavapipe's measured upload rate is low, so the frame's upload budget runs out in
//! the middle of a set and the set stays pending into the next frame. A pending set is counted
//! whole next to the resident set it replaces (both are allocated until the swap), but the stream
//! pass reserved only the difference between the two for a growth step. The overshoot was the
//! resident sets of the pending ones.
//!
//! This test makes the same state on any device: the smallest frame upload budget (64 KiB, which
//! does not depend on the measured rate) leaves sets pending at the end of most frames. It counts
//! frames and bytes, not time. Its own test binary, one `#[test]`: `stream_oom_survives` keeps the
//! process-wide memory-pressure counters, and this test asserts they stay at zero.

use regia_render::gpu_health;
use regia_render::{
    DirectionalLightUniform, FogSettings, FrameMesh, FrameQuality, FrameRenderer, FrameScene, LabMaterial,
    LabTexture, LabVertex, RenderDevice, TextureStreaming,
};

const MATERIALS: usize = 200;
const EDGE: u32 = 256;
const MIB: u64 = 1024 * 1024;
/// The budget of `stream_oom_survives` step 1.
const BUDGET_MIB: u32 = 20;
/// Frames rendered. At 64 KiB a frame the sets reach the 20 MiB budget in about 320 frames (from
/// about 1 MiB of 32 px floor sets); the rest hold at the budget with growth still wanted.
const FRAMES: u32 = 480;

/// A 1 m quad at grid cell `i` (20 × 10 cells on the ground), UV 0..1.
fn quad(i: usize) -> Vec<LabVertex> {
    let (x, z) = ((i % 20) as f32 * 1.1 - 11.0, (i / 20) as f32 * 1.1 - 5.5);
    [[0.0f32, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]]
        .into_iter()
        .map(|[u, v]| LabVertex {
            position: [x + u, 0.0, z + v],
            normal: [0.0, 1.0, 0.0],
            uv: [u, v],
            tangent: [1.0, 0.0, 0.0, 1.0],
            color: [1.0; 4],
            joints: [0; 4],
            weights: [0.0; 4],
        })
        .collect()
}

const INDICES: [u32; 6] = [0, 2, 1, 0, 3, 2];

fn material(seed: u32) -> LabMaterial {
    let mut rgba = Vec::with_capacity((EDGE * EDGE * 4) as usize);
    for y in 0..EDGE {
        for x in 0..EDGE {
            let h =
                (x.wrapping_mul(73_856_093) ^ y.wrapping_mul(19_349_663) ^ seed).wrapping_mul(2_654_435_761);
            rgba.extend_from_slice(&[(h >> 24) as u8, (seed * 37) as u8, ((x * 255) / EDGE) as u8, 255]);
        }
    }
    LabMaterial {
        albedo: Some(LabTexture {
            width: EDGE,
            height: EDGE,
            rgba,
        }),
        roughness: 0.6,
        ..LabMaterial::default()
    }
}

/// `stream_oom_survives`'s policy with the smallest frame upload budget: 64 KiB whatever the
/// measured rate (`upload_kib_per_frame` is floored at 64 and caps the time-derived budget).
fn policy() -> TextureStreaming {
    TextureStreaming {
        enabled: true,
        initial_max_px: 32,
        max_px: 0,
        upload_kib_per_frame: 64,
        upload_us_per_frame: 1_000_000,
        fade_frames: 0,
        need_margin_percent: 200,
        resident_all: true,
        budget_mib: BUDGET_MIB,
        eager: false,
    }
}

fn scene<'a>(meshes: &[FrameMesh<'a>]) -> FrameScene<'a> {
    FrameScene {
        width: 96,
        height: 64,
        eye: [0.0, 14.0, 6.0],
        target: [0.0, 0.0, 0.0],
        fov_y: 1.2,
        near: 0.1,
        far: 60.0,
        depth_prepass: false,
        directional_shadows: false,
        ibl: false,
        exposure_ev: 0.0,
        ambient_lux: 0.0,
        double_sided: true,
        post: None,
        fog: FogSettings::default(),
        directional: DirectionalLightUniform::new([0.3, -1.0, 0.2], [1.0, 1.0, 1.0], 1.0),
        local_lights: &[],
        quality: FrameQuality {
            texture_streaming: policy(),
            ..FrameQuality::LAB
        },
        meshes: meshes.to_vec(),
    }
}

#[test]
fn stream_oom_survives_under_the_20_mib_cap() {
    let device = match RenderDevice::headless() {
        Ok(device) => device,
        Err(err) => panic!("no headless GPU (lavapipe?): {err}"),
    };
    gpu_health::install_device_hooks(&device.device);
    let vertices: Vec<Vec<LabVertex>> = (0..MATERIALS).map(quad).collect();
    let materials: Vec<LabMaterial> = (0..MATERIALS).map(|i| material(i as u32 + 1)).collect();
    let meshes: Vec<FrameMesh<'_>> = (0..MATERIALS)
        .map(|i| FrameMesh {
            is_static: false,
            mesh_key: 1 + i as u64,
            material_key: 1 + i as u64,
            object_key: 1 + i as u64,
            vertices: &vertices[i],
            indices: &INDICES,
            material: &materials[i],
            model: regia_core::glam::Mat4::IDENTITY.to_cols_array_2d(),
            joints: &[],
            receiver_layer: 0,
            shadow: regia_render::ShadowCast::All,
            uv1: &[],
            lod_dither: 0.0,
        })
        .collect();
    let frame = scene(&meshes);
    let mut renderer = FrameRenderer::new();
    // A discrete card scales a small budget up to a quarter of its VRAM (by design); this test is
    // about the small budget, on lavapipe and on a card alike.
    renderer.set_vram_scaled_budgets(false);
    let cap = u64::from(BUDGET_MIB) * MIB;
    let (mut most, mut most_pending, mut pending_frames, mut pending_near_cap) = (0u64, 0u32, 0u32, 0u32);
    for n in 1..=FRAMES {
        renderer.render_offscreen(&device, &frame).expect("frame");
        let report = renderer.stream_report();
        assert_eq!(report.materials, MATERIALS as u32);
        assert!(
            report.resident_bytes <= cap,
            "frame {n}: {} bytes over {BUDGET_MIB} MiB ({} sets pending)",
            report.resident_bytes,
            report.pending
        );
        most = most.max(report.resident_bytes);
        most_pending = most_pending.max(report.pending);
        if report.pending > 0 {
            pending_frames += 1;
            // Within one full 256 px set of the cap: where a growth step must leave room for the
            // resident set it replaces.
            if report.resident_bytes + 349_524 > cap {
                pending_near_cap += 1;
            }
        }
    }
    // The state the test is about happened: sets stayed pending across frames, also next to the cap.
    assert!(
        pending_frames > FRAMES / 2,
        "sets stayed pending at the end of {pending_frames} of {FRAMES} frames"
    );
    assert!(
        pending_near_cap > 0,
        "a set was pending within one set of the cap (most resident {most} bytes)"
    );
    // And the budget is used, not just respected by streaming nothing.
    assert!(
        most > cap - 2 * 349_524,
        "the sets grew to the cap: at most {most} of {cap} bytes (at most {most_pending} pending)"
    );
    assert_eq!(gpu_health::captured_oom_count(), 0, "no allocation failed");
    assert_eq!(gpu_health::gpu_error_count(), 0);
    assert!(!gpu_health::device_lost());
}
