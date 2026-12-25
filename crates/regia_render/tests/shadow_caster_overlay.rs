// SPDX-License-Identifier: MPL-2.0
//! The sun cascades' dynamic caster overlay (ADR-10118, KI-RN-002) on the headless device
//! (lavapipe in CI).
//!
//! A box moves across a field of 64 static boxes on a ground slab, under the sun, with no
//! ambient light (so the shadows decide the picture). Two renderers draw the same frames: one with
//! the overlay (the default) and one with it switched off, which redraws every caster over the
//! moved pages as before. After the frame the box starts to move, the overlay renderer draws no
//! static caster into any sun page while the box keeps moving (the draw counters), and every
//! frame its live cascades equal the other renderer's texel for texel and its pictures are the
//! same bytes. A renderer that draws the final frame from scratch agrees too. When the box holds
//! still for the rest period it rejoins the static pages, and the maps still agree.
//!
//! A crowd of movers large enough to put each cascade's overlay pages on its own task draws the
//! same maps and pictures with the parallel shadow plan (ADR-2074) as without it.

use regia_core::math::{Mat4, Vec3};
use regia_render::{
    DirectionalLightUniform, FogSettings, FrameMesh, FramePipelining, FrameQuality, FrameRenderer,
    FrameScene, LabMaterial, LabVertex, RenderDevice, RenderProfile, RenderProfilePreset, ShadowCacheReport,
    ShadowCast, box_mesh,
};

/// One GPU test of this binary at a time: each test opens its own headless device, and concurrent
/// device create-and-drop in one process live-locks the NVIDIA driver (ADR-1438, ADR-1439). Held for
/// the whole test body, declared before the device so the device drops first (ADR-11276).
static SERIAL_GPU: std::sync::Mutex<()> = std::sync::Mutex::new(());

const WIDTH: u32 = 128;
const HEIGHT: u32 = 96;
/// Sun cascades drawn.
const CASCADES: usize = 2;
/// Boxes per side of the static field.
const FIELD: usize = 8;
/// Frames the moving box must hold still to rejoin the static pages (`OVERLAY_REST_FRAMES`).
const REST_FRAMES: usize = 60;
/// Movers in the crowd: past the 256 casters at which the overlay's cascades run one task each.
const CROWD: usize = 300;

struct Geometry {
    ground: (Vec<LabVertex>, Vec<u32>),
    cube: (Vec<LabVertex>, Vec<u32>),
    mover: (Vec<LabVertex>, Vec<u32>),
    material: LabMaterial,
}

impl Geometry {
    fn new() -> Self {
        Self {
            ground: box_mesh([6.0, 0.05, 6.0]),
            cube: box_mesh([0.12, 0.12, 0.12]),
            mover: box_mesh([0.3, 0.3, 0.3]),
            material: LabMaterial {
                base_color: [0.6, 0.55, 0.5, 1.0],
                roughness: 0.7,
                ..LabMaterial::default()
            },
        }
    }

    fn mesh<'g>(
        &'g self,
        key: u64,
        mesh_key: u64,
        geometry: &'g (Vec<LabVertex>, Vec<u32>),
        at: Vec3,
    ) -> FrameMesh<'g> {
        FrameMesh {
            is_static: false,
            mesh_key,
            material_key: 1,
            object_key: key,
            vertices: geometry.0.as_slice(),
            indices: geometry.1.as_slice(),
            material: &self.material,
            model: Mat4::from_translation(at).to_cols_array_2d(),
            joints: &[],
            receiver_layer: 0,
            shadow: ShadowCast::All,
            uv1: &[],
            lod_dither: 0.0,
        }
    }

    /// The ground, the static field, and a crowd of small boxes `step` strides along their paths.
    fn crowd(&self, step: usize) -> Vec<FrameMesh<'_>> {
        let mut out = self.meshes(-1.5);
        for i in 0..CROWD {
            let (col, row) = ((i % 20) as f32, (i / 20) as f32);
            let stride = 0.03 + (i % 7) as f32 * 0.01;
            let x = -2.8 + col * 0.28 + stride * step as f32;
            let at = Vec3::new(x, 0.5 + (i % 5) as f32 * 0.15, -2.6 + row * 0.35);
            out.push(self.mesh(1000 + i as u64, 4, &self.cube, at));
        }
        out
    }

    /// The ground, the static field, and the moving box at `mover_x`.
    fn meshes(&self, mover_x: f32) -> Vec<FrameMesh<'_>> {
        let mut out = vec![self.mesh(1, 1, &self.ground, Vec3::new(0.0, -0.05, 0.0))];
        for i in 0..FIELD * FIELD {
            let (col, row) = ((i % FIELD) as f32, (i / FIELD) as f32);
            let at = Vec3::new(-2.4 + col * 0.6, 0.12 + (i % 3) as f32 * 0.3, -2.4 + row * 0.6);
            out.push(self.mesh(i as u64 + 10, 2, &self.cube, at));
        }
        out.push(self.mesh(5, 3, &self.mover, Vec3::new(mover_x, 0.9, 0.3)));
        out
    }
}

fn quality() -> FrameQuality {
    quality_with(FramePipelining::OFF)
}

fn quality_with(frame_pipelining: FramePipelining) -> FrameQuality {
    let base = FrameQuality::from_profile(&RenderProfile::from_preset(RenderProfilePreset::DesktopHigh));
    FrameQuality {
        frame_pipelining,
        csm_cascade_count: CASCADES as u32,
        csm_resolution: 512,
        local_shadow_atlas_size: 512,
        paged_sun_shadows: true,
        taau: false,
        ..base
    }
}

fn scene(meshes: Vec<FrameMesh<'_>>) -> FrameScene<'_> {
    FrameScene {
        width: WIDTH,
        height: HEIGHT,
        eye: [0.0, 3.0, 7.0],
        target: [0.0, 0.3, 0.0],
        fov_y: 1.0,
        near: 0.1,
        far: 40.0,
        depth_prepass: true,
        directional_shadows: true,
        ibl: false,
        exposure_ev: 0.0,
        // No ambient: the sun alone lights the ground, so a shadow is black.
        ambient_lux: 0.0,
        double_sided: false,
        post: None,
        fog: FogSettings::default(),
        directional: DirectionalLightUniform::new([-0.3, -1.0, -0.2], [1.0, 1.0, 1.0], 3.0),
        local_lights: &[],
        quality: quality(),
        meshes,
    }
}

fn device() -> RenderDevice {
    RenderDevice::headless().expect("headless device (lavapipe is present where this runs)")
}

/// Each live sun cascade of `a`, bit patterns.
fn maps(device: &RenderDevice, renderer: &FrameRenderer) -> Vec<Vec<f32>> {
    (0..CASCADES)
        .map(|kind| {
            renderer
                .shadow_map_depth(device, kind)
                .expect("readback")
                .expect("cascade")
        })
        .collect()
}

fn texels_apart(a: &[Vec<f32>], b: &[Vec<f32>]) -> usize {
    a.iter()
        .zip(b)
        .map(|(x, y)| {
            assert_eq!(x.len(), y.len());
            x.iter()
                .zip(y)
                .filter(|(p, q)| p.to_bits() != q.to_bits())
                .count()
        })
        .sum()
}

fn bytes_apart(a: &[u8], b: &[u8]) -> usize {
    a.chunks(4).zip(b.chunks(4)).filter(|(x, y)| x != y).count()
}

/// Both renderers draw `x`; the overlay renderer's maps and picture must equal the other's.
fn lockstep(
    device: &RenderDevice,
    geometry: &Geometry,
    overlay: &mut FrameRenderer,
    full: &mut FrameRenderer,
    x: f32,
    label: &str,
) -> (ShadowCacheReport, ShadowCacheReport, Vec<u8>) {
    let a = overlay
        .render_offscreen(device, &scene(geometry.meshes(x)))
        .expect("overlay frame");
    let b = full
        .render_offscreen(device, &scene(geometry.meshes(x)))
        .expect("full frame");
    let apart = texels_apart(&maps(device, overlay), &maps(device, full));
    assert_eq!(
        apart, 0,
        "{label}: {apart} cascade texels differ from the full redraw"
    );
    let pixels = bytes_apart(&a.pixels, &b.pixels);
    assert_eq!(pixels, 0, "{label}: {pixels} pixels differ from the full redraw");
    (
        overlay.shadow_cache_report().clone(),
        full.shadow_cache_report().clone(),
        a.pixels,
    )
}

#[test]
fn moving_caster_redraws_only_dynamic_draws() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = device();
    let geometry = Geometry::new();
    let mut overlay = FrameRenderer::new();
    let mut full = FrameRenderer::new();
    full.set_shadow_caster_overlay(false);
    assert!(overlay.shadow_caster_overlay() && !full.shadow_caster_overlay());

    let (first, _, before) = lockstep(&device, &geometry, &mut overlay, &mut full, -1.5, "first");
    assert!(!first.caster_overlay, "nothing moved yet: {first:?}");
    let (held, _, _) = lockstep(&device, &geometry, &mut overlay, &mut full, -1.5, "held");
    assert!(!held.caster_overlay && held.dirty_pages.is_empty(), "{held:?}");
    assert_eq!(
        held.overlay_static_bytes, 0,
        "no static layer before a caster moves"
    );

    // The box starts to move: it leaves the static pages, which redraw once without it.
    let (start, start_full, _) = lockstep(&device, &geometry, &mut overlay, &mut full, -1.2, "start");
    eprintln!(
        "start: overlay demoted {} static pages {} overlay pages {} static draws {:?} overlay draws {:?}; full static draws {:?}",
        start.overlay_demoted,
        start.static_dirty_pages.len(),
        start.overlay_pages.len(),
        start.sun_static_caster_draws,
        start.sun_overlay_caster_draws,
        start_full.sun_static_caster_draws,
    );
    assert!(start.caster_overlay, "{start:?}");
    assert_eq!(start.overlay_demoted, 1, "{start:?}");
    assert_eq!(start.overlay_casters, 1, "{start:?}");
    assert!(start.overlay_static_bytes > 0, "{start:?}");

    // Every later frame of the move draws no static caster in any sun page.
    let mut static_draws_off = 0u32;
    let mut overlay_draws = 0u32;
    let mut last = Vec::new();
    for step in 1..=10 {
        let x = -1.2 + 0.25 * step as f32;
        let (report, off, pixels) = lockstep(
            &device,
            &geometry,
            &mut overlay,
            &mut full,
            x,
            &format!("move {step}"),
        );
        assert!(report.caster_overlay, "move {step}: {report:?}");
        assert_eq!(
            report.sun_static_caster_draws, [0; 4],
            "move {step}: the static casters under the mover were drawn again: {report:?}"
        );
        assert!(
            report.static_dirty_pages.is_empty(),
            "move {step}: static pages redrawn {:?}",
            report.static_dirty_pages
        );
        assert!(
            !report.overlay_pages.is_empty() && report.sun_overlay_caster_draws.iter().sum::<u32>() > 0,
            "move {step}: the mover's pages must be rebuilt: {report:?}"
        );
        assert!(
            report.dirty_pages.len() >= report.overlay_pages.len(),
            "move {step}: dirty_pages lists the live pages that changed: {report:?}"
        );
        assert_eq!(
            (report.overlay_demoted, report.overlay_released),
            (0, 0),
            "move {step}"
        );
        static_draws_off += off.sun_static_caster_draws.iter().sum::<u32>();
        overlay_draws += report.sun_overlay_caster_draws.iter().sum::<u32>();
        last = pixels;
    }
    eprintln!(
        "ten moving frames: static caster draws with the overlay 0, without it {static_draws_off}; overlay draws {overlay_draws}"
    );
    // The control: without the overlay the same frames draw the static casters under the mover.
    assert!(
        static_draws_off > overlay_draws,
        "the scene must put static casters under the mover ({static_draws_off} static draws without the overlay)"
    );
    assert!(
        bytes_apart(&before, &last) > 20,
        "the mover's shadow must change the picture (control)"
    );

    // A renderer that draws the final position from scratch agrees.
    let mut fresh = FrameRenderer::new();
    let x_end = -1.2 + 0.25 * 10.0;
    let fresh_frame = fresh
        .render_offscreen(&device, &scene(geometry.meshes(x_end)))
        .expect("fresh frame");
    let apart = texels_apart(&maps(&device, &overlay), &maps(&device, &fresh));
    assert_eq!(apart, 0, "{apart} texels differ from a fresh full draw");
    assert_eq!(bytes_apart(&last, &fresh_frame.pixels), 0);
}

#[test]
fn a_mover_that_holds_still_rejoins_the_static_pages() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = device();
    let geometry = Geometry::new();
    let mut overlay = FrameRenderer::new();
    let mut full = FrameRenderer::new();
    full.set_shadow_caster_overlay(false);
    for (i, x) in [-1.5f32, -1.5, -1.0, -0.5].into_iter().enumerate() {
        lockstep(
            &device,
            &geometry,
            &mut overlay,
            &mut full,
            x,
            &format!("lead-in {i}"),
        );
    }
    assert_eq!(overlay.shadow_cache_report().overlay_casters, 1);
    let mut rejoined = None;
    for frame in 0..=REST_FRAMES {
        let (report, _, _) = lockstep(
            &device,
            &geometry,
            &mut overlay,
            &mut full,
            0.0,
            &format!("rest {frame}"),
        );
        if report.overlay_released == 1 {
            assert!(
                !report.static_dirty_pages.is_empty(),
                "it rejoins the static pages: {report:?}"
            );
            rejoined = Some(frame);
        }
    }
    assert_eq!(rejoined, Some(REST_FRAMES), "it rejoins after the rest period");
    let (report, _, _) = lockstep(&device, &geometry, &mut overlay, &mut full, 0.0, "after");
    assert!(
        !report.caster_overlay && report.dirty_pages.is_empty(),
        "idle again: {report:?}"
    );
    // It moves again: the overlay engages again from the live map.
    let (report, _, _) = lockstep(&device, &geometry, &mut overlay, &mut full, 0.4, "again");
    assert!(report.caster_overlay && report.overlay_demoted == 1, "{report:?}");
    lockstep(&device, &geometry, &mut overlay, &mut full, 0.8, "again 2");
    // Switching it off redraws the cascades once; the maps still agree.
    overlay.set_shadow_caster_overlay(false);
    let (report, _, _) = lockstep(&device, &geometry, &mut overlay, &mut full, 1.2, "off");
    assert!(
        !report.caster_overlay && report.overlay_static_bytes == 0,
        "{report:?}"
    );
}

#[test]
fn a_crowd_draws_the_same_maps_with_the_parallel_shadow_plan() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = device();
    let geometry = Geometry::new();
    let mut serial = FrameRenderer::new();
    let mut parallel = FrameRenderer::new();
    let mut most_casters = 0;
    let mut overlay_pages = 0;
    for step in 0..8 {
        let frame = |renderer: &mut FrameRenderer, pipelining| {
            let mut scene = scene(geometry.crowd(step));
            scene.quality = quality_with(pipelining);
            renderer.render_offscreen(&device, &scene).expect("frame")
        };
        let a = frame(&mut serial, FramePipelining::OFF);
        let b = frame(&mut parallel, FramePipelining::ON);
        let apart = texels_apart(&maps(&device, &serial), &maps(&device, &parallel));
        assert_eq!(apart, 0, "step {step}: {apart} cascade texels differ");
        let pixels = bytes_apart(&a.pixels, &b.pixels);
        assert_eq!(pixels, 0, "step {step}: {pixels} pixels differ");
        let (one, other) = (serial.shadow_cache_report(), parallel.shadow_cache_report());
        assert_eq!(one.overlay_pages, other.overlay_pages, "step {step}");
        assert_eq!(one.dirty_pages, other.dirty_pages, "step {step}");
        most_casters = most_casters.max(other.overlay_casters);
        overlay_pages += other.overlay_pages.len();
    }
    assert!(parallel.frame_pipelining().parallel_shadow_plan);
    assert!(
        most_casters as usize >= 256,
        "the crowd must reach the parallel overlay rounds ({most_casters} overlay casters)"
    );
    assert!(overlay_pages > 0, "the crowd must rebuild overlay pages");
}
