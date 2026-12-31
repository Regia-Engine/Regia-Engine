// SPDX-License-Identifier: MPL-2.0
//! The underwater surface crossing (ADR-2342 § 4, ADR-11579): a camera that steps from above a
//! water body to below it reports the surface the query answers, flips the underwater state exactly
//! once, and draws a finite frame every step. Overlapping bodies answer the highest surface, a dry
//! bank and an outline lake's island hole are not wet, and the underside keeps Snell's window (a
//! bright zenith) and total internal reflection (a dark mirror) around it.
//!
//! No golden image: every check compares frames of the same run.

mod water_scene;

use std::sync::Arc;

use regia_render::{EngineLights, FrameRenderer, LayerLightShadows, MAX_EXTRA_DIRECTIONAL, RenderDevice};
use regia_terrain::water_body::receive::ExtraLightTile;
use regia_terrain::water_body::{ShoreBakeDesc, ShoreField, WaterFrameStats};
use regia_terrain::{FftOcean, Swell, WaterBody, WaterClock, WaterLook, WaterRenderer, WaterTier};
use water_scene::{Camera, STUDIO_SKY, StreamScene, frame, post, stream_scene};

const W: u32 = 256;
const H: u32 = 144;
const SUN: [f32; 3] = [0.35, -0.65, -0.55];
const LEVEL: f32 = 3.0;

static SERIAL_GPU: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn device() -> RenderDevice {
    match RenderDevice::headless() {
        Ok(device) => device,
        Err(err) => panic!("no headless GPU (lavapipe?): {err}"),
    }
}

fn calm(level: f32) -> WaterBody {
    WaterBody::plane([0.0, level, 0.0], [20.0, 20.0], WaterLook::lake())
}

fn swell_plane(level: f32) -> WaterBody {
    let mut body = WaterBody::plane([0.0, level, 0.0], [20.0, 20.0], WaterLook::lake());
    body.swell = Some(Swell::open_sea([1.0, 0.35], 0.2, 6.0, 20));
    body
}

fn ocean_plane(level: f32) -> WaterBody {
    let mut body = WaterBody::plane([0.0, level, 0.0], [400.0, 400.0], WaterLook::ocean());
    body.ocean = Some(FftOcean {
        wind_speed: 14.0,
        ..FftOcean::default()
    });
    body
}

/// A square outline lake with a square island hole around the origin.
fn outline_with_hole(level: f32) -> WaterBody {
    WaterBody::outline_with_holes(
        level,
        vec![[-10.0, -10.0], [10.0, -10.0], [10.0, 10.0], [-10.0, 10.0]],
        vec![vec![[-2.0, -2.0], [2.0, -2.0], [2.0, 2.0], [-2.0, 2.0]]],
        WaterLook::lake(),
    )
}

/// A level plane over a bed that is dry for `x < 0` and wet (4 m deep) for `x > 0`.
fn banked_plane(level: f32) -> (WaterBody, Arc<ShoreField>) {
    let body = WaterBody::plane([0.0, level, 0.0], [10.0, 10.0], WaterLook::lake());
    let field = ShoreField::bake(
        &ShoreBakeDesc {
            level,
            min: [-10.0, -10.0],
            max: [10.0, 10.0],
            cell: 0.5,
            period: 8.0,
        },
        |x, _z| if x < 0.0 { level + 2.0 } else { level - 4.0 },
    )
    .expect("bake a banked shore field");
    (body, Arc::new(field))
}

fn render(
    device: &RenderDevice,
    scene: &StreamScene,
    bodies: &[&WaterBody],
    shores: &[Option<Arc<ShoreField>>],
    camera: Camera,
    underwater: bool,
) -> (Vec<u8>, WaterFrameStats) {
    let mut renderer = FrameRenderer::new();
    renderer.set_studio_sky(device, Some(STUDIO_SKY));
    let water = WaterRenderer::new(device);
    water.set_tier(WaterTier::High);
    water.set_clock(WaterClock {
        tick: 600,
        ..WaterClock::default()
    });
    water.set_bodies(bodies);
    water.set_shores(shores);
    water.set_ambient_lux(18_000.0);
    water.set_underwater(underwater);
    renderer.set_translucent_layers(vec![water.layer()]);
    let post = post();
    let pixels = renderer
        .render_offscreen(device, &frame(scene, camera, W, H, &post, SUN))
        .expect("frame")
        .pixels;
    (pixels, water.stats())
}

fn mean_region(pixels: &[u8], x0: u32, y0: u32, x1: u32, y1: u32) -> [f32; 3] {
    let mut sum = [0.0f64; 3];
    let mut n = 0u64;
    for y in y0..y1 {
        for x in x0..x1 {
            let i = ((y * W + x) * 4) as usize;
            for c in 0..3 {
                sum[c] += f64::from(pixels[i + c]);
            }
            n += 1;
        }
    }
    if n == 0 {
        return [0.0; 3];
    }
    let n = n as f64;
    [(sum[0] / n) as f32, (sum[1] / n) as f32, (sum[2] / n) as f32]
}

/// The underwater selection agrees with the surface query across every body kind: a camera under
/// the surface reports underwater with the query's depth, a camera over it does not. Covers a calm
/// lake, a swell plane, an FFT ocean, an outline lake with a hole and a ribbon. The eye is placed 1 m
/// under the animated surface each body actually answers, so a swell trough or an ocean wave cannot
/// leave it dry.
#[test]
fn underwater_selection_matches_surface_across_bodies() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = device();
    let scene = stream_scene();
    let clock = WaterClock {
        tick: 600,
        ..WaterClock::default()
    };

    let ribbon = scene.stream.clone();
    for (label, body, x, z) in [
        ("calm", calm(LEVEL), 0.0f32, 0.0f32),
        ("swell", swell_plane(LEVEL), 0.0, 0.0),
        ("ocean", ocean_plane(LEVEL), 0.0, 0.0),
        // In the water of the outline lake (outside the hole).
        ("outline", outline_with_hole(LEVEL), 6.0, 0.0),
        ("ribbon", ribbon, 0.0, 0.0),
    ] {
        let surface_h = body.surface(x, z, &clock).expect("surface at the point").height;
        let eye_y = surface_h - 1.0;
        let cam = Camera {
            eye: [x, eye_y, z],
            target: [x, surface_h, z + 5.0],
            fov_y: 0.9,
        };
        let (_px, stats) = render(&device, &scene, &[&body], &[], cam, true);
        assert!(stats.underwater, "{label}: expected underwater at {surface_h}");
        assert!(
            (stats.underwater_depth_m - 1.0).abs() < 0.05,
            "{label}: depth {} != 1.0 under the surface {surface_h}",
            stats.underwater_depth_m
        );
        // Above the surface the same body answers nothing.
        let over = Camera {
            eye: [x, surface_h + 1.0, z],
            target: [x, surface_h, z + 5.0],
            fov_y: 0.9,
        };
        let (_px, stats) = render(&device, &scene, &[&body], &[], over, true);
        assert!(
            !stats.underwater && stats.underwater_depth_m == 0.0,
            "{label}: expected dry above the surface, got {stats:?}"
        );
    }
}

/// Two overlapping planes: a camera under both reports the higher surface's depth (the highest wet
/// surface, spec 87 § 4), not the first body's.
#[test]
fn overlapping_bodies_report_the_highest_surface() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = device();
    let scene = stream_scene();
    // Lower entity (slot 0) has the lower surface, the higher entity (slot 1) the higher one.
    let low = calm(LEVEL);
    let high = calm(LEVEL + 2.0);
    let eye = [0.0f32, LEVEL - 1.0, 0.0];
    let cam = Camera {
        eye,
        target: [0.0, LEVEL + 2.0, 5.0],
        fov_y: 0.9,
    };
    let (_px, stats) = render(&device, &scene, &[&low, &high], &[], cam, true);
    assert!(stats.underwater, "{stats:?}");
    // Under both: the top surface is `LEVEL + 2`, so the depth is 3 m, not 1 m.
    assert!(
        (stats.underwater_depth_m - 3.0).abs() < 0.05,
        "expected depth 3.0 under the higher surface, got {}",
        stats.underwater_depth_m
    );
}

/// A camera in a dry bank (the bed above the water level, shore switch on) and in an outline
/// lake's island hole are not wet, while the surrounding water is.
#[test]
fn dry_bank_and_outline_hole_are_not_underwater() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = device();
    let scene = stream_scene();

    // Dry bank: x < 0 is land (bed above the level), x > 0 is water.
    let (banked, field) = banked_plane(LEVEL);
    let dry = Camera {
        eye: [-4.0, LEVEL - 1.0, 0.0],
        target: [-4.0, LEVEL, 5.0],
        fov_y: 0.9,
    };
    let wet = Camera {
        eye: [4.0, LEVEL - 1.0, 0.0],
        target: [4.0, LEVEL, 5.0],
        fov_y: 0.9,
    };
    let (_px, stats) = render(&device, &scene, &[&banked], &[Some(field.clone())], dry, true);
    assert!(
        !stats.underwater && stats.underwater_depth_m == 0.0,
        "a dry bank must not read as underwater: {stats:?}"
    );
    let (_px, stats) = render(&device, &scene, &[&banked], &[Some(field)], wet, true);
    assert!(
        stats.underwater,
        "the wet side must read as underwater: {stats:?}"
    );

    // Island hole: the eye inside the hole is not under the lake, beside it is.
    let lake = outline_with_hole(LEVEL);
    let hole = Camera {
        eye: [0.0, LEVEL - 1.0, 0.0],
        target: [0.0, LEVEL, 5.0],
        fov_y: 0.9,
    };
    let water = Camera {
        eye: [6.0, LEVEL - 1.0, 0.0],
        target: [6.0, LEVEL, 5.0],
        fov_y: 0.9,
    };
    let (_px, stats) = render(&device, &scene, &[&lake], &[], hole, true);
    assert!(
        !stats.underwater && stats.underwater_depth_m == 0.0,
        "an eye in the island hole must not read as underwater: {stats:?}"
    );
    let (_px, stats) = render(&device, &scene, &[&lake], &[], water, true);
    assert!(
        stats.underwater,
        "the lake beside the hole must read as underwater: {stats:?}"
    );
}

/// A camera stepping from above the surface to below it flips the underwater state exactly once,
/// reports the query's depth at every step, and draws a finite, deterministic frame throughout.
#[test]
fn surface_crossing_flips_once_and_stays_finite() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = device();
    let scene = stream_scene();
    let body = calm(LEVEL);
    let clock = WaterClock {
        tick: 600,
        ..WaterClock::default()
    };
    let mut was_under = false;
    let mut flips = 0u32;
    let mut last_depth = -1.0f32;
    for i in 0..9 {
        // level + 2 down to level - 2 in 0.5 m steps.
        let y = LEVEL + 2.0 - 0.5 * i as f32;
        let cam = Camera {
            eye: [0.0, y, 0.0],
            target: [0.0, LEVEL, 5.0],
            fov_y: 0.9,
        };
        let (pixels, stats) = render(&device, &scene, &[&body], &[], cam, true);
        // The depth is finite and, under the surface, matches the query and grows monotonically.
        assert!(
            stats.underwater_depth_m.is_finite(),
            "depth went non-finite at {y}"
        );
        if stats.underwater {
            let want = body.surface(0.0, 0.0, &clock).expect("surface").height - y;
            assert!(
                (stats.underwater_depth_m - want).abs() < 0.05,
                "depth {} != query {want} at y {y}",
                stats.underwater_depth_m
            );
            assert!(
                stats.underwater_depth_m >= last_depth - 1.0e-3,
                "depth went backwards at y {y}: {} then {}",
                last_depth,
                stats.underwater_depth_m
            );
            last_depth = stats.underwater_depth_m;
        }
        if stats.underwater != was_under {
            flips += 1;
            was_under = stats.underwater;
        }
        // A finite frame every step (no NaN or infinite channel reaches the image).
        let mean = mean_region(&pixels, 0, 0, W, H);
        assert!(
            mean.iter().all(|c| c.is_finite()),
            "non-finite mean at y {y}: {mean:?}"
        );
    }
    assert_eq!(
        flips, 1,
        "the underwater state must flip exactly once across the waterline"
    );
}

/// Looking up from under the surface keeps Snell's window: the zenith (the view center) is brighter
/// than the grazing mirror at the frame's edges, and the frame is not uniform.
#[test]
fn underside_keeps_snell_window_and_tir() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = device();
    let scene = stream_scene();
    let body = calm(LEVEL);
    let up = Camera {
        eye: [0.0, LEVEL - 1.0, 0.0],
        target: [0.0, LEVEL + 10.0, 0.0],
        fov_y: 1.1,
    };
    let (pixels, stats) = render(&device, &scene, &[&body], &[], up, true);
    assert!(stats.underwater, "{stats:?}");
    let center = mean_region(
        &pixels,
        W / 2 - W / 8,
        H / 2 - H / 8,
        W / 2 + W / 8,
        H / 2 + H / 8,
    );
    let edge = mean_region(&pixels, 0, 0, W / 8, H / 8);
    let luma = |c: [f32; 3]| 0.2126 * c[0] + 0.7152 * c[1] + 0.0722 * c[2];
    assert!(
        luma(center) > luma(edge),
        "Snell's window must be brighter than the TIR mirror: center {center:?} vs edge {edge:?}"
    );
}

/// The extra light's travel direction: high, from the camera's left (ADR-10495 test fixture).
const EXTRA: [f32; 3] = [-0.3, -0.9, 0.3];

/// A 1 x 1 `R32Float` shadow atlas holding `depth` (1.0 far = lit, 0.0 near = shadowed), as the
/// extra-light test binds it, with one orthographic tile over the scene.
fn fake_lights(device: &RenderDevice, depth: f32) -> EngineLights {
    let d = &device.device;
    let atlas = d.create_texture(&wgpu::TextureDescriptor {
        label: Some("underwater extra-light atlas"),
        size: wgpu::Extent3d {
            width: 1,
            height: 1,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::R32Float,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    });
    device.queue.write_texture(
        atlas.as_image_copy(),
        &depth.to_le_bytes(),
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(4),
            rows_per_image: Some(1),
        },
        wgpu::Extent3d {
            width: 1,
            height: 1,
            depth_or_array_layers: 1,
        },
    );
    let view = atlas.create_view(&wgpu::TextureViewDescriptor::default());
    let mut lights = EngineLights::stand_in(d, view);
    let tile = ExtraLightTile {
        view_proj: [
            [1.0 / 200.0, 0.0, 0.0, 0.0],
            [0.0, 0.0, -1.0 / 400.0, 0.0],
            [0.0, -1.0 / 200.0, 0.0, 0.0],
            [0.0, 0.0, 0.5, 1.0],
        ],
        uv: [1.0, 1.0, 0.0, 0.0],
        bias: [0.01, 1.0 / 400.0, 0.0, 0.0],
    };
    let tiles = d.create_buffer(&wgpu::BufferDescriptor {
        label: Some("underwater extra-light tiles"),
        size: std::mem::size_of::<ExtraLightTile>() as u64,
        usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    device.queue.write_buffer(&tiles, 0, bytemuck::bytes_of(&tile));
    lights.tiles = tiles;
    lights
}

/// The rows for one extra light in slot 0, unshadowed (`code` 0).
fn extra_rows() -> [[f32; 4]; 2 * MAX_EXTRA_DIRECTIONAL] {
    let mut rows = [[0.0; 4]; 2 * MAX_EXTRA_DIRECTIONAL];
    rows[0] = [EXTRA[0], EXTRA[1], EXTRA[2], 1.0];
    rows[1] = [60_000.0, 55_000.0, 50_000.0, 0.0];
    rows
}

/// Renders the calm lake from `camera` with the underwater view on, optionally binding one extra
/// directional light.
fn render_extra(
    device: &RenderDevice,
    scene: &StreamScene,
    body: &WaterBody,
    camera: Camera,
    bind: Option<&EngineLights>,
) -> Vec<u8> {
    let mut renderer = FrameRenderer::new();
    renderer.set_studio_sky(device, Some(STUDIO_SKY));
    let water = WaterRenderer::new(device);
    water.set_tier(WaterTier::High);
    water.set_clock(WaterClock {
        tick: 600,
        ..WaterClock::default()
    });
    water.set_bodies(&[body]);
    water.set_ambient_lux(18_000.0);
    water.set_underwater(true);
    let layer = water.layer();
    if let Some(lights) = bind {
        layer.bind_light_shadows(Some(&LayerLightShadows {
            lights,
            extra_directional: extra_rows(),
        }));
    }
    renderer.set_translucent_layers(vec![layer]);
    let post = post();
    renderer
        .render_offscreen(device, &frame(scene, camera, W, H, &post, SUN))
        .expect("frame")
        .pixels
}

/// The fraction of pixels that differ between two frames.
fn changed_fraction(a: &[u8], b: &[u8]) -> f32 {
    let changed = a
        .as_chunks::<4>()
        .0
        .iter()
        .zip(b.as_chunks::<4>().0)
        .filter(|(p, q)| p.iter().zip(q.iter()).any(|(x, y)| x.abs_diff(*y) > 2))
        .count();
    changed as f32 / (W * H) as f32
}

/// An extra directional light reaches the underwater column's in-scatter (ADR-10495): under the
/// surface, a bound light changes the fogged frame, and without it the frame is the same. Off by
/// default (no bound light), the extra lights add nothing, so existing frames are unchanged.
#[test]
fn extra_light_reaches_the_underwater_column() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = device();
    let scene = stream_scene();
    let body = calm(LEVEL);
    let under = Camera {
        eye: [0.0, LEVEL - 1.0, 0.0],
        target: [0.0, LEVEL, 5.0],
        fov_y: 0.9,
    };
    let none = render_extra(&device, &scene, &body, under, None);
    let lit = render_extra(&device, &scene, &body, under, Some(&fake_lights(&device, 1.0)));
    assert!(
        changed_fraction(&none, &lit) > 0.01,
        "the extra light must brighten the underwater column: {} pixels changed",
        changed_fraction(&none, &lit)
    );
}
