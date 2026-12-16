// SPDX-License-Identifier: MPL-2.0
//! Emissive fits keyed by mesh content, new fits off the frame thread (ADR-225).
//!
//! A game logged 60–598 ms frames while shooting hulls, all inside
//! `emissive_lights` > `emissive_probes`: each damage step landed the same intact mesh again as
//! a new `Arc<CpuMesh>`, and the renderer fitted and traced its emissive strips again on the
//! frame thread. A synthetic scene on lavapipe (no partner content): a ground, an emissive lamp
//! (so the first frame is the load frame), and
//!
//! * a hull strip landed under 100 fresh `Arc`s on one object, as the runtime keys meshes (the
//!   generation id [`regia_render::runtime::mesh_key`] gives each `Arc`, ADR-4783) and lends them
//!   ([`FrameRenderer::hold_mesh_identities`]): one fit and one probe trace in total, and the same
//!   lights every frame;
//! * a large new emissive mesh past the load frame: zero fits, probe traces or gathered
//!   triangles on the live frame thread, including its landing frame. A synchronous control
//!   must do all three. Deterministic worker completion and equal lights are checked by
//!   `emissive_lights::tests::a_large_new_emissive_mesh_lands_within_the_frame_budget` and
//!   `a_background_probe_batch_gathers_its_triangles_on_the_worker` (channel waits, no sleeps).
//!   CPU milliseconds are diagnostic; the product's 1 ms admission cutoff is unchanged.

use std::sync::Arc;

use regia_core::glam::{Mat4, Vec3};
use regia_render::{
    CpuMesh, DirectionalLightUniform, FrameMesh, FrameQuality, FrameRenderer, FrameTarget, LOD_DITHER_NONE,
    LabMaterial, LabMesh, LabScene, RenderDevice, ShadowCast,
};

const W: u32 = 96;
const H: u32 = 64;
/// Object key of the hull whose emissive strip lands again and again.
const HULL: u64 = 0x4855_4c4c;
/// Material key of the extra meshes' emissive material.
const STRIP_MATERIAL: u64 = 0x5354_5249;

fn device() -> RenderDevice {
    match RenderDevice::headless() {
        Ok(device) => device,
        Err(err) => panic!("no headless GPU (lavapipe?): {err}"),
    }
}

fn emissive() -> LabMaterial {
    LabMaterial {
        base_color: [0.05, 0.05, 0.05, 1.0],
        emissive: [1.0, 0.6, 0.3],
        emissive_intensity: 2000.0,
        roughness: 0.8,
        ..LabMaterial::default()
    }
}

fn boxed(center: [f32; 3], half: [f32; 3], material: usize) -> LabMesh {
    let (vertices, indices) = regia_render::box_mesh(half);
    LabMesh {
        vertices,
        indices,
        material,
        model: Mat4::from_translation(Vec3::from_array(center)).to_cols_array_2d(),
        ..LabMesh::unskinned()
    }
}

/// A ground and an emissive lamp under a low sun.
fn scene() -> LabScene {
    let ground = LabMaterial {
        base_color: [0.35, 0.33, 0.3, 1.0],
        roughness: 0.8,
        ..LabMaterial::default()
    };
    LabScene {
        width: W,
        height: H,
        eye: [0.0, 2.0, 6.0],
        target: [0.0, 0.6, 0.0],
        fov_y: 1.0,
        near: 0.05,
        far: 200.0,
        depth_prepass: true,
        directional_shadows: false,
        ibl: true,
        exposure_ev: 10.0,
        ambient_lux: 0.0,
        double_sided: false,
        post: None,
        directional: DirectionalLightUniform::new([-0.3, -0.6, -0.75], [1.0, 0.97, 0.92], 2_000.0),
        local_lights: Vec::new(),
        materials: vec![ground, emissive()],
        meshes: vec![
            boxed([0.0, -0.05, 0.0], [20.0, 0.05, 20.0], 0),
            boxed([-2.0, 0.6, -1.0], [0.4, 0.04, 0.04], 1),
        ],
    }
}

fn quality() -> FrameQuality {
    let mut q = FrameQuality::LAB;
    q.emissive_lights = 64;
    q
}

/// One frame of `lab` plus `extra` meshes (mesh, object key, position) keyed by their `Arc`'s
/// generation id and lent to the renderer, as the runtime does (the lent mesh's pin attaches only
/// under that key, ADR-4783).
///
/// The frame goes through the live path ([`FrameRenderer::render_into`] into the persistent
/// offscreen target), as a game frame does. `render_offscreen` is a capture: it runs
/// emissive fits complete on the frame thread (goldens must not depend on
/// the wall clock), so it cannot show what a live frame pays.
fn render(
    renderer: &mut FrameRenderer,
    device: &RenderDevice,
    lab: &LabScene,
    material: &LabMaterial,
    extra: &[(&Arc<CpuMesh>, u64, Vec3)],
) {
    let mut frame = lab.as_frame_scene_with_quality(quality());
    for &(mesh, object, at) in extra {
        frame.meshes.push(FrameMesh {
            is_static: false,
            mesh_key: regia_render::runtime::mesh_key(mesh),
            material_key: STRIP_MATERIAL,
            object_key: object,
            vertices: &mesh.vertices,
            indices: &mesh.indices,
            material,
            model: Mat4::from_translation(at).to_cols_array_2d(),
            joints: &[],
            receiver_layer: 0,
            shadow: ShadowCast::All,
            uv1: &[],
            lod_dither: LOD_DITHER_NONE,
        });
    }
    renderer.hold_mesh_identities(extra.iter().map(|e| e.0));
    let target = renderer.offscreen_target(device, W, H, false);
    renderer
        .render_into(
            device,
            &frame,
            FrameTarget::full(&target.view, wgpu::TextureFormat::Rgba8Unorm, W, H),
        )
        .expect("frame");
    let _ = device.device.poll(wgpu::PollType::wait_indefinitely());
}

/// Serialises device creation and teardown across this binary's test threads: concurrent
/// Vulkan device churn can live-lock the NVIDIA driver (615.71; ADR-1438). Each test holds it
/// for its whole body (declared first, so the device drops while it is held).
static SERIAL_GPU: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[test]
fn the_same_hull_strip_landed_under_100_fresh_arcs_fits_and_traces_once() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = device();
    let lab = scene();
    let material = emissive();
    let (vertices, indices) = regia_render::box_mesh([0.6, 0.03, 0.03]);
    let mut renderer = FrameRenderer::new();
    let mut traced = Vec::new();
    let mut uploaded = Vec::new();
    for _ in 0..100 {
        // A damage step lands the intact strip again as a new `Arc`; the previous one is dropped
        // (its address may come back for a later mesh).
        let strip = Arc::new(CpuMesh {
            vertices: vertices.clone(),
            indices: indices.clone(),
        });
        render(
            &mut renderer,
            &device,
            &lab,
            &material,
            &[(&strip, HULL, Vec3::new(0.5, 0.8, 0.0))],
        );
        let report = renderer.emissive_lights();
        assert_eq!(report.meshes, 2, "{report:?}");
        traced.push(report.probes_traced);
        uploaded.push(report.uploaded);
    }
    let stats = renderer.emissive_fit_stats();
    eprintln!("probes traced per frame {traced:?}\nuploaded {uploaded:?}\n{stats:?}");
    // The lamp and the strip: two fits, ever; their probes traced in the first frame only.
    assert_eq!(stats.fits_done, 2, "{stats:?}");
    assert!(
        traced[0] >= 2 && traced[1..].iter().all(|&n| n == 0),
        "{traced:?}"
    );
    // A cache hit counts a mesh key that took already-fitted content. Every landing's `Arc` gets a
    // new generation id, so each of the 99 later landings is a new key; the check stays a lower
    // bound, as it was while the key was the `Arc` address (which the allocator reuses). What must
    // hold is that every hit
    // reused the lights and the probe trace (equal counts), that no landing re-fitted (two fits
    // above, one trace frame above), and that content hashing ran for each landing.
    assert!(stats.cache_hits > 0, "{stats:?}");
    assert_eq!(stats.cache_hits, stats.probe_hits, "{stats:?}");
    assert!(stats.hashes >= 100, "{stats:?}");
    // The strip's lights in every frame.
    assert!(
        uploaded.iter().all(|&n| n == uploaded[0] && n >= 2),
        "{uploaded:?}"
    );
}

/// The same dense landing on the live and complete paths. Fixed frames check that the live
/// path does none of the synchronous control's fit/trace/gather work (ADR-10647). Completion
/// of the asynchronous result is verified separately using the worker's channel, so this
/// check has no scheduling-dependent frame deadline for a worker to finish.
#[test]
fn a_large_new_emissive_mesh_keeps_fit_trace_and_gather_off_the_frame_thread() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = device();
    let lab = scene();
    let mut material = emissive();
    // Preserve the 1 MiB map regression fixture. The signature's word-wise hashing and
    // tracked steady-state zero-byte checks live in emissive_lights' counted unit tests.
    material.emissive_map = Some(regia_render::LabTexture {
        width: 512,
        height: 512,
        rgba: vec![255; 512 * 512 * 4],
    });
    let (vertices, indices) = regia_render::uv_sphere(0.5, 128, 64);
    let lamp = Arc::new(CpuMesh { vertices, indices });
    let extra = [(&lamp, 77, Vec3::new(1.0, 1.0, 0.0))];
    let mut live = FrameRenderer::new();
    let mut complete = FrameRenderer::new();
    complete.set_complete_frames(true);
    for renderer in [&mut live, &mut complete] {
        for _ in 0..2 {
            render(renderer, &device, &lab, &material, &[]);
        }
    }
    let sync_before = complete.emissive_fit_stats();
    render(&mut complete, &device, &lab, &material, &extra);
    let sync = complete.emissive_fit_stats().since(&sync_before);
    assert_eq!(sync.frame_thread_fits, 1, "control: {sync:?}");
    assert!(sync.frame_thread_probes >= 8, "control: {sync:?}");
    assert!(sync.frame_thread_gathered >= 16_384, "control: {sync:?}");
    assert!(
        complete.emissive_lights().uploaded > 1,
        "control must draw the new lights"
    );

    let before = live.emissive_fit_stats();
    for frame in 0..16 {
        render(&mut live, &device, &lab, &material, &extra);
        let work = live.emissive_fit_stats().since(&before);
        let report = live.emissive_lights();
        eprintln!("live frame {frame}: collection {:.3} ms; {work:?}", report.cpu_ms);
        assert!(work.background, "frame {frame}: {work:?}");
        assert_eq!(work.fits_deferred, 1, "frame {frame}: {work:?}");
        assert_eq!(work.frame_thread_fits, 0, "frame {frame}: {work:?}");
        assert_eq!(work.frame_thread_probes, 0, "frame {frame}: {work:?}");
        assert_eq!(work.frame_thread_gathered, 0, "frame {frame}: {work:?}");
    }
}
