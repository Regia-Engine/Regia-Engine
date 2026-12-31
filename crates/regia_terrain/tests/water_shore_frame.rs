// SPDX-License-Identifier: MPL-2.0
//! The shore bake on a real GPU (spec 87, ADR-1828; lavapipe in CI): the vertex shader shoals
//! the swell by the same baked depth the CPU query uses, vertices over dry texels do not move,
//! the tier gate binds the field on High and Ultra only, and frames stay hash-stable per tick.
//!
//! No golden image: every check compares the GPU with the CPU, or frames of the same run.
//! `REGIA_WATER_FRAME_DUMP=<dir>` writes the frames as PNGs (evidence; not compared).

mod water_scene;

use std::sync::Arc;

use regia_render::{FrameRenderer, LayerCamera, RenderDevice};
use regia_terrain::water_body::gpu::{RingFrame, ring_vertex_snapped};
use regia_terrain::water_body::{ShoreBakeDesc, ShoreField, WaterFrameStats};
use regia_terrain::{Swell, WaterBody, WaterClock, WaterLook, WaterRenderer, WaterTier};
use water_scene::{Camera, STUDIO_SKY, StreamScene, frame, post, stream_scene};

const W: u32 = 256;
const H: u32 = 144;
const SUN: [f32; 3] = [0.35, -0.65, -0.55];
const LEVEL: f32 = -0.1;
/// Where the beach meets the level (x, m).
const SHORELINE_X: f32 = 6.0;

static SERIAL_GPU: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn device() -> RenderDevice {
    match RenderDevice::headless() {
        Ok(device) => device,
        Err(err) => panic!("no headless GPU (lavapipe?): {err}"),
    }
}

fn sea() -> WaterBody {
    let mut sea = WaterBody::plane([0.0, LEVEL, 0.0], [60.0, 60.0], WaterLook::ocean());
    sea.swell = Some(Swell::open_sea([1.0, 0.35], 0.35, 6.0, 20));
    sea
}

/// A beach rising 1:8 toward +x: 8 m deep 64 m out, dry beyond x = 6.
fn beach() -> Arc<ShoreField> {
    let field = ShoreField::bake(
        &ShoreBakeDesc {
            level: LEVEL,
            min: [-60.0, -60.0],
            max: [60.0, 60.0],
            cell: 0.5,
            period: 8.0,
        },
        |x, _| LEVEL + (x - SHORELINE_X) / 8.0,
    )
    .expect("bake");
    Arc::new(field)
}

const VIEW: Camera = Camera {
    eye: [-6.0, 3.0, 4.0],
    target: [8.0, LEVEL, -1.0],
    fov_y: 0.9,
};

fn layer_camera(camera: Camera) -> LayerCamera {
    LayerCamera {
        eye: camera.eye,
        target: camera.target,
        up: [0.0, 1.0, 0.0],
        fov_y: camera.fov_y,
        near: 0.1,
        far: 2000.0,
        width: W,
        height: H,
        exposure: 1.0,
        display_exposure: 1.0,
        hdr: true,
        sun_direction: [-SUN[0], -SUN[1], -SUN[2]],
        sun_color: [1.0, 1.0, 1.0],
        sun_illuminance: 80_000.0,
        sky_ambient: None,
    }
}

/// With a shore field the GPU vertex equals the CPU mirror within 1 mm, near the camera it lies
/// on the shoaled CPU surface within 1 mm, over dry texels the vertex sits at its rest point, and
/// the shoaled grid differs from the unshoaled one near the shore.
#[test]
fn shoaled_ring_vertices_match_the_cpu_on_the_gpu() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    for snap in [false, true] {
        let device = device();
        let water = WaterRenderer::new(&device);
        let sea = sea();
        let field = beach();
        let clock = WaterClock {
            tick: 4_321,
            ..WaterClock::default()
        };
        water.set_tier(WaterTier::Ultra);
        water.set_clock(clock);
        water.set_bodies(&[&sea]);
        water.set_shores(&[Some(Arc::clone(&field))]);
        water.set_ring_snap(snap);
        let camera = layer_camera(VIEW);
        let first = water
            .probe_ring_vertices(&camera, &[(0, [0.0, 0.0])])
            .expect("probe");
        let cell = first.grid.cell();
        let mut points: Vec<(u32, [f32; 2])> = Vec::new();
        for j in -6i32..=6 {
            for i in -6i32..=12 {
                points.push((0, [i as f32 * cell * 1.5, j as f32 * cell * 2.5]));
            }
        }
        for k in 1..=8 {
            points.push((0, [k as f32 * 7.3, -(k as f32) * 3.1]));
        }
        let probe = water.probe_ring_vertices(&camera, &points).expect("probe");
        assert_eq!(water.stats().shore_fields, 1);
        let seconds = clock.seconds();
        let mut worst_mirror = 0.0f32;
        let mut worst_query = 0.0f32;
        let mut dry = 0;
        let mut shoaled = 0;
        let ring = RingFrame {
            grid: &probe.grid,
            shifts: &probe.shifts,
            origin: probe.origin,
        };
        for ((_, local), gpu) in points.iter().zip(&probe.positions) {
            let cpu =
                ring_vertex_snapped(&sea, Some(&field), &ring, seconds, 32, *local, false).expect("swell");
            for (c, g) in cpu.iter().zip(gpu) {
                worst_mirror = worst_mirror.max((c - g).abs());
            }
            let shift = probe.grid.ring_shift(&probe.shifts, *local);
            let rest = [
                probe.origin[0] as f32 + local[0] + shift[0],
                probe.origin[1] as f32 + local[1] + shift[1],
            ];
            let bed = field.sample(rest[0], rest[1]).expect("inside the field");
            if bed.depth <= 0.0 {
                dry += 1;
                // The waves are scaled to zero on land (up to rounding at the shoreline itself).
                assert!((gpu[1] - LEVEL).abs() < 1.0e-4, "a dry vertex moved: {gpu:?}");
                continue;
            }
            let flat = ring_vertex_snapped(&sea, None, &ring, seconds, 32, *local, false).expect("swell");
            if (flat[1] - cpu[1]).abs() > 1.0e-3 {
                shoaled += 1;
            }
            if probe.grid.fade_cell(*local) <= cell {
                let q = sea.surface_on(gpu[0], gpu[2], &clock, Some(&field)).expect("wet");
                worst_query = worst_query.max((q.height - gpu[1]).abs());
            }
        }
        assert!(worst_mirror < 1.0e-3, "GPU vs CPU vertex: {worst_mirror} m");
        assert!(
            worst_query < 1.0e-3,
            "GPU vertex vs CPU shoaled query: {worst_query} m"
        );
        assert!(dry > 0, "no probe point over the beach");
        assert!(shoaled > 0, "the field changed no vertex");
    }
}

fn render(
    device: &RenderDevice,
    scene: &StreamScene,
    shore: Option<Arc<ShoreField>>,
    tier: WaterTier,
    tick: u64,
    label: &str,
) -> (Vec<u8>, WaterFrameStats) {
    let sea = sea();
    let mut renderer = FrameRenderer::new();
    renderer.set_studio_sky(device, Some(STUDIO_SKY));
    let water = WaterRenderer::new(device);
    water.set_tier(tier);
    water.set_clock(WaterClock {
        tick,
        ..WaterClock::default()
    });
    water.set_bodies(&[&sea]);
    water.set_shores(&[shore]);
    water.set_ambient_lux(18_000.0);
    renderer.set_translucent_layers(vec![water.layer()]);
    let post = post();
    let pixels = renderer
        .render_offscreen(device, &frame(scene, VIEW, W, H, &post, SUN))
        .expect("frame")
        .pixels;
    dump(label, &pixels);
    (pixels, water.stats())
}

fn dump(label: &str, pixels: &[u8]) {
    let Ok(dir) = regia_core::brand::env_var("REGIA_WATER_FRAME_DUMP") else {
        return;
    };
    let _ = std::fs::create_dir_all(&dir);
    let path = std::path::Path::new(&dir).join(format!("shore_{label}.png"));
    let Ok(file) = std::fs::File::create(&path) else {
        return;
    };
    let mut encoder = png::Encoder::new(std::io::BufWriter::new(file), W, H);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    if let Ok(mut writer) = encoder.write_header() {
        let _ = writer.write_image_data(pixels);
    }
}

fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, b| {
        (h ^ u64::from(*b)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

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

/// High binds the field and its frame is hash-stable and differs from the unshoaled sea; Low
/// binds none and draws what it drew without a field.
#[test]
fn shore_frame_is_tiered_and_hash_stable() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = device();
    let scene = stream_scene();
    let field = beach();
    let (a, stats) = render(
        &device,
        &scene,
        Some(Arc::clone(&field)),
        WaterTier::High,
        600,
        "high",
    );
    let (b, _) = render(
        &device,
        &scene,
        Some(Arc::clone(&field)),
        WaterTier::High,
        600,
        "high_again",
    );
    assert_eq!(fnv1a(&a), fnv1a(&b), "two renders of tick 600 differ");
    assert_eq!(stats.shore_fields, 1, "{stats:?}");
    assert_eq!(stats.shore_fields_dropped, 0);
    assert!(stats.shore_texels >= 241 * 241, "{stats:?}");
    let (open, open_stats) = render(&device, &scene, None, WaterTier::High, 600, "high_no_shore");
    assert_eq!(open_stats.shore_fields, 0);
    let diff = changed_fraction(&a, &open);
    assert!(diff > 0.005, "the shore changed nothing on screen ({diff})");
    let (low, low_stats) = render(
        &device,
        &scene,
        Some(Arc::clone(&field)),
        WaterTier::Low,
        600,
        "low",
    );
    assert_eq!(low_stats.shore_fields, 0, "Low binds no field: {low_stats:?}");
    let (low_open, _) = render(&device, &scene, None, WaterTier::Low, 600, "low_no_shore");
    assert_eq!(fnv1a(&low), fnv1a(&low_open), "Low must not draw the field");
}

/// A small beach field around a plane centered at `x` (40 × 40 texels).
fn small_beach(x: f32) -> Arc<ShoreField> {
    let field = ShoreField::bake(
        &ShoreBakeDesc {
            level: LEVEL,
            min: [x - 10.0, -10.0],
            max: [x + 10.0, 10.0],
            cell: 0.5,
            period: 8.0,
        },
        move |px, _| LEVEL + (px - x - 4.0) / 8.0,
    )
    .expect("bake");
    Arc::new(field)
}

/// Spec 87 § 9: a frame binds at most `MAX_SHORE_FIELDS` (4) distinct fields. A fifth distinct
/// field is left out and counted in `shore_fields_dropped`; a field shared by two planes takes one
/// layer and is not dropped; freeing a layer lets the dropped field in on the next frame.
#[test]
fn a_fifth_distinct_shore_field_is_dropped_and_counted() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = device();
    let water = WaterRenderer::new(&device);
    // Six planes 100 m apart; the first carries the swell the probe needs.
    let planes: Vec<WaterBody> = (0..6)
        .map(|i| {
            if i == 0 {
                sea()
            } else {
                WaterBody::plane([i as f32 * 100.0, LEVEL, 0.0], [20.0, 20.0], WaterLook::ocean())
            }
        })
        .collect();
    let refs: Vec<&WaterBody> = planes.iter().collect();
    let fields: Vec<Arc<ShoreField>> = (0..5).map(|i| small_beach(i as f32 * 100.0)).collect();
    water.set_tier(WaterTier::High);
    water.set_clock(WaterClock {
        tick: 600,
        ..WaterClock::default()
    });
    water.set_bodies(&refs);
    // Planes 0-3 own fields 0-3, plane 4 shares field 0, plane 5 brings a fifth distinct field.
    let mut shores: Vec<Option<Arc<ShoreField>>> = fields[..4].iter().map(|f| Some(Arc::clone(f))).collect();
    shores.push(Some(Arc::clone(&fields[0])));
    shores.push(Some(Arc::clone(&fields[4])));
    water.set_shores(&shores);
    let camera = layer_camera(VIEW);
    water
        .probe_ring_vertices(&camera, &[(0, [0.0, 0.0])])
        .expect("probe");
    let stats = water.stats();
    assert_eq!(stats.shore_fields, 4, "{stats:?}");
    assert_eq!(
        stats.shore_fields_dropped, 1,
        "only the fifth distinct field drops: {stats:?}"
    );
    // Plane 3 loses its field: the fifth one now fits and nothing is dropped.
    shores[3] = None;
    water.set_shores(&shores);
    water
        .probe_ring_vertices(&camera, &[(0, [0.0, 0.0])])
        .expect("probe");
    let stats = water.stats();
    assert_eq!(stats.shore_fields, 4, "{stats:?}");
    assert_eq!(stats.shore_fields_dropped, 0, "{stats:?}");
}

fn shore_wave() -> WaterBody {
    let mut body = sea();
    body.swell = Some(Swell {
        waves: vec![regia_terrain::water_body::SwellWave {
            wavelength: 24.0,
            height: 1.0,
            direction: [0.8, 0.6],
            steepness: 0.25,
            phase: 1.3,
        }],
        ..Swell::default()
    });
    body
}

fn shore_world(body: WaterBody, field: Arc<ShoreField>) -> regia_ecs::prelude::World {
    let mut world = regia_ecs::prelude::World::new();
    world.insert_resource(regia_terrain::WaterSettings {
        shore_refraction: true,
        ..regia_terrain::WaterSettings::default()
    });
    world.spawn((body, regia_terrain::water_body::WaterShore { field, period: 8.0 }));
    world
}

#[test]
fn shore_swell_beach_wets_and_drains_but_a_cliff_stays_dry() {
    use regia_ecs::ecs::system::SystemState;
    use regia_terrain::water_body::WaterQuery;
    let mut world = shore_world(shore_wave(), beach());
    let mut state: SystemState<WaterQuery> = SystemState::new(&mut world);
    let x = SHORELINE_X + 0.25;
    let mut wet = 0;
    for tick in 0..300 {
        world.insert_resource(WaterClock {
            tick,
            ..WaterClock::default()
        });
        let query = state.get(&world).expect("query");
        if let Some((_, s)) = query.surface(x, 0.0, None) {
            assert!(s.height > LEVEL + 0.25 / 8.0);
            assert!(s.depth.is_some_and(|d| d > 0.0));
            let (_, hit) = query
                .raycast([x, 4.0, 0.0], [0.0, -1.0, 0.0], 8.0, None)
                .expect("sheet");
            assert!((hit.point[1] - s.height).abs() < 1.0e-4);
            wet += 1;
        }
    }
    assert!((20..280).contains(&wet), "wet ticks: {wet}");
    let cliff = ShoreField::bake(
        &ShoreBakeDesc {
            level: LEVEL,
            min: [-10.0; 2],
            max: [10.0; 2],
            cell: 0.25,
            period: 8.0,
        },
        |x, _| LEVEL + 2.0 * (x - SHORELINE_X),
    )
    .expect("cliff");
    let mut world = shore_world(shore_wave(), Arc::new(cliff));
    let mut state: SystemState<WaterQuery> = SystemState::new(&mut world);
    for tick in 0..300 {
        world.insert_resource(WaterClock {
            tick,
            ..WaterClock::default()
        });
        assert!(
            state
                .get(&world)
                .expect("query")
                .surface(SHORELINE_X + 0.02, 0.0, None)
                .is_none()
        );
    }
}

#[test]
fn shore_swell_outline_waves_stay_inside_the_wet_polygon() {
    let mut lake = WaterBody::outline_with_holes(
        LEVEL,
        vec![[0., 0.], [40., 0.], [40., 20.], [20., 20.], [20., 40.], [0., 40.]],
        vec![vec![[5., 5.], [10., 5.], [10., 10.], [5., 10.]]],
        WaterLook::lake(),
    );
    for fft in [false, true] {
        lake.swell = if fft { None } else { shore_wave().swell };
        lake.ocean = fft.then(regia_terrain::FftOcean::default);
        let mut heights = Vec::new();
        for tick in [0, 30, 60, 90] {
            let clock = WaterClock {
                tick,
                ..WaterClock::default()
            };
            let s = lake.surface(30.0, 10.0, &clock).expect("wet arm");
            assert_eq!(s.rest, [30., 10.]);
            heights.push(s.height);
            assert!(lake.surface(30., 30., &clock).is_none());
            assert!(lake.surface(7., 7., &clock).is_none());
            let hit = lake
                .raycast([30., 10., 10.], [0., -1., 0.], 20., &clock)
                .expect("wave");
            assert!((hit.point[1] - s.height).abs() < 1.0e-4);
        }
        assert!(
            heights.iter().any(|h| (*h - LEVEL).abs() > 0.01),
            "fft={fft}: {heights:?}"
        );
    }
}

const SHORE_TICKS: [u64; 3] = [0, 57, 86_400 * 60 + 13];
const SHORE_EYES: [[f32; 3]; 2] = [[-6.0, 3.0, 4.0], [2.0, 3.0, -2.0]];

fn shore_points(origin: [f64; 2]) -> Vec<(u32, [f32; 2])> {
    (-4..=4)
        .flat_map(|j| {
            (-8..=13).map(move |i| {
                (
                    0,
                    [
                        0.5 * i as f32 - origin[0] as f32,
                        0.5 * j as f32 - origin[1] as f32,
                    ],
                )
            })
        })
        .collect()
}

/// Check the entire wet mask, including vertices for which the inverse must give no
/// answer. With just a height comparison, a dropped stretch of shore could go unnoticed.
#[test]
fn shore_swell_inverse_tracks_the_displaced_wet_mask() {
    use regia_ecs::ecs::system::SystemState;
    use regia_terrain::water_body::{WaterQuery, swell::RingGrid};
    let body = shore_wave();
    let field = beach();
    let mut world = shore_world(body.clone(), Arc::clone(&field));
    let mut state: SystemState<WaterQuery> = SystemState::new(&mut world);
    let mut wet = 0;
    let mut dry = 0;
    let mut worst = 0.0_f32;
    for tick in SHORE_TICKS {
        let clock = WaterClock {
            tick,
            ..WaterClock::default()
        };
        world.insert_resource(clock);
        let query = state.get(&world).expect("query");
        for [x, y, z] in SHORE_EYES {
            let grid = RingGrid::for_view(VIEW.fov_y, H, y - LEVEL, WaterTier::Ultra.ring_cells(), 80.0);
            let origin = [f64::from(x), f64::from(z)];
            let ring = RingFrame {
                grid: &grid,
                shifts: &[],
                origin,
            };
            for (_, local) in shore_points(origin) {
                let [px, py, pz] =
                    ring_vertex_snapped(&body, Some(&field), &ring, clock.seconds(), 32, local, true)
                        .expect("wave");
                let depth = py - (LEVEL + (px - SHORELINE_X) / 8.0);
                let surface = query.surface(px, pz, None);
                assert_eq!(
                    surface.is_some(),
                    depth > 0.0,
                    "tick {tick}, {px} {pz}, depth {depth}"
                );
                if let Some((_, s)) = surface {
                    wet += 1;
                    let column = s.depth.expect("baked beach");
                    assert!(s.height.is_finite() && column.is_finite());
                    worst = worst.max((s.height - py).abs()).max((column - depth).abs());
                } else {
                    dry += 1;
                }
            }
        }
    }
    eprintln!("CPU wet mask: {wet} wet, {dry} dry, peak height or depth error {worst} m");
    assert_eq!(wet + dry, 1188);
    assert!(wet > 800 && dry > 0 && worst < 0.001);
}

/// Read the same production vertex function the draw uses, then invert at the displaced
/// coordinates through the ECS query used by the buoyancy bridge.
#[test]
fn shore_swell_refracted_vertices_match_the_live_query_across_grid_snaps() {
    use regia_ecs::ecs::system::SystemState;
    use regia_terrain::water_body::WaterQuery;
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = device();
    let water = WaterRenderer::new(&device);
    let body = shore_wave();
    let field = beach();
    water.set_tier(WaterTier::Ultra);
    water.set_bodies(&[&body]);
    water.set_shores(&[Some(Arc::clone(&field))]);
    water.set_shore_refraction(true);
    let mut world = shore_world(body.clone(), Arc::clone(&field));
    let mut state: SystemState<WaterQuery> = SystemState::new(&mut world);
    let mut worst = [0.0_f32; 2];
    let mut samples = 0;
    let mut changed = 0;
    for tick in SHORE_TICKS {
        let clock = WaterClock {
            tick,
            ..WaterClock::default()
        };
        world.insert_resource(clock);
        water.set_clock(clock);
        let query = state.get(&world).expect("query");
        for eye in SHORE_EYES {
            let camera = layer_camera(Camera { eye, ..VIEW });
            let first = water.probe_ring_vertices(&camera, &[(0, [0.; 2])]).expect("grid");
            let points = shore_points(first.origin);
            let probe = water.probe_ring_vertices(&camera, &points).expect("probe");
            assert_eq!(probe.positions.len(), points.len());
            let ring = RingFrame {
                grid: &probe.grid,
                shifts: &probe.shifts,
                origin: probe.origin,
            };
            for ((_, local), gpu) in points.iter().zip(&probe.positions) {
                let cpu = ring_vertex_snapped(&body, Some(&field), &ring, clock.seconds(), 32, *local, true)
                    .expect("wave");
                for (c, g) in cpu.iter().zip(gpu) {
                    worst[0] = worst[0].max((c - g).abs());
                }
                assert!(gpu.iter().all(|v| v.is_finite()));
                let surface = query.surface(gpu[0], gpu[2], None);
                // Test both sides of the moving waterline. Within ten micrometers
                // of the bed, rounding alone can change the sign of the depth.
                let column = gpu[1] - (LEVEL + (gpu[0] - SHORELINE_X) / 8.0);
                if column.abs() > 1.0e-5 {
                    assert_eq!(surface.is_some(), column > 0.0, "tick {tick}, {gpu:?}");
                }
                if let Some((_, s)) = surface {
                    assert!((s.depth.expect("beach") - column).abs() < 0.001);
                    worst[1] = worst[1].max((s.height - gpu[1]).abs());
                    samples += 1;
                    if body
                        .surface_on(gpu[0], gpu[2], &clock, Some(&field))
                        .is_none_or(|off| (s.height - off.height).abs() > 0.01)
                    {
                        changed += 1;
                    }
                }
            }
        }
    }
    eprintln!("{samples} wet, {changed} changed, peak vertex and query errors (m) = {worst:?}");
    assert!(samples > 800 && changed > 400);
    assert!(worst[0] < 0.001 && worst[1] < 0.001, "{worst:?}");
}

#[test]
fn shore_swell_wake_reaches_the_vertex_and_the_switch_clears_it() {
    use regia_terrain::water_body::{WakeField, WaterState, plugin::sync_water};
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = device();
    let water = WaterRenderer::new(&device);
    let mut world = shore_world(shore_wave(), beach());
    let clock = WaterClock {
        tick: 30,
        ..WaterClock::default()
    };
    world.insert_resource(clock);
    world.insert_resource(WaterState {
        renderer: water.clone(),
        tier: WaterTier::Ultra,
    });
    let sync = world.register_system(sync_water);
    world.run_system(sync).expect("sync");
    let at = || {
        water
            .probe_ring_vertices(&layer_camera(VIEW), &[(0, [0.; 2])])
            .expect("probe")
            .positions[0]
    };
    let calm = at();
    let mut field = WakeField::default();
    for i in 0..40 {
        field.inject([calm[0] + 0.25 * i as f32, calm[2]], [1., 0.], 1.5, 0.2, i % 30);
    }
    field.inject([calm[0], calm[2]], [1., 0.], 4., 1., clock.tick);
    let expected = field.sample(calm[0], calm[2], &clock).height;
    assert!(expected.abs() > 0.01);
    world.insert_resource(field);
    world.run_system(sync).expect("add wake");
    let wake = at();
    eprintln!(
        "41 rings: expected {expected} m, vertex lift {} m",
        wake[1] - calm[1]
    );
    assert!(
        (wake[1] - calm[1] - expected).abs() < 0.0001,
        "{wake:?} vs {calm:?}, {expected}"
    );
    world.resource_mut::<regia_terrain::WaterSettings>().wake = false;
    world.run_system(sync).expect("disable wake");
    assert_eq!(calm, at());
}

/// A kilometer-scale lake cannot meet the target spacing within the vertex budget.
/// Every interior edge must still belong to exactly two faces, including the original
/// triangulation diagonal. A partially split last level would leave a crack.
#[test]
fn shore_swell_outline_refinement_keeps_shared_edges_at_the_budget() {
    use std::collections::BTreeMap;

    const SIDE: f32 = 1024.0;
    let mut lake = WaterBody::outline_with_holes(
        LEVEL,
        vec![[0., 0.], [SIDE, 0.], [SIDE, SIDE], [0., SIDE]],
        Vec::new(),
        WaterLook::lake(),
    );
    lake.swell = shore_wave().swell;
    let (mesh, slots) = regia_terrain::water_body::build_mesh(&[&lake]);
    assert_eq!(slots, [Some(0)]);
    assert!((5..=8192).contains(&mesh.vertices.len()));
    let mut edges = BTreeMap::new();
    let mut area = 0.0;
    for &[a, b, c] in mesh.indices.as_chunks::<3>().0 {
        let [p, q, r] = [a, b, c].map(|i| mesh.vertices[i as usize].position);
        let cross = (q[2] - p[2]) * (r[0] - p[0]) - (q[0] - p[0]) * (r[2] - p[2]);
        assert!(cross > 0.0);
        area += 0.5 * cross;
        for (u, v) in [(a, b), (b, c), (c, a)] {
            *edges.entry((u.min(v), u.max(v))).or_insert(0) += 1;
        }
    }
    assert_eq!(area, SIDE * SIDE);
    for ((a, b), count) in edges {
        let [p, q] = [a, b].map(|i| mesh.vertices[i as usize].position);
        let boundary = [0, 2]
            .into_iter()
            .any(|i| p[i] == q[i] && [0.0, SIDE].contains(&p[i]));
        assert_eq!(count, if boundary { 1 } else { 2 }, "edge {p:?} to {q:?}");
    }
}

#[test]
fn shore_swell_lake_keeps_its_island_and_never_draws_an_extra_ring() {
    let mut lake = WaterBody::outline_with_holes(
        LEVEL,
        vec![[0., 0.], [32., 0.], [32., 32.], [0., 32.]],
        vec![vec![[8., 8.], [16., 8.], [16., 16.], [8., 16.]]],
        WaterLook::lake(),
    );
    lake.swell = shore_wave().swell;
    let (mesh, slots) = regia_terrain::water_body::build_mesh(&[&lake]);
    assert_eq!(slots, [Some(0)]);
    assert!((9..=8192).contains(&mesh.vertices.len()));
    let mut area = 0.0;
    for &[a, b, c] in mesh.indices.as_chunks::<3>().0 {
        let [p, q, r] = [a, b, c].map(|i| mesh.vertices[i as usize].position);
        let cross = (q[2] - p[2]) * (r[0] - p[0]) - (q[0] - p[0]) * (r[2] - p[2]);
        assert!(cross > 0.0);
        area += 0.5 * cross;
        let x = (p[0] + q[0] + r[0]) / 3.0;
        let z = (p[2] + q[2] + r[2]) / 3.0;
        assert!(lake.probe(x, z).is_some());
    }
    assert_eq!(area, 960.0);

    let _guard = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = device();
    let water = WaterRenderer::new(&device);
    let camera = layer_camera(VIEW);
    let clock = WaterClock::default();
    water.set_tier(WaterTier::Ultra);
    water.set_clock(clock);
    water.set_bodies(&[&lake]);
    let frame = water
        .probe_ring_vertices(&camera, &[(0, [0.; 2])])
        .expect("outline grid");
    assert_eq!(water.stats().ring_triangles, 0);
    let rest = [[2., 4.], [7., 9.], [20., 5.]];
    let points = rest.map(|[x, z]| (0, [x - frame.origin[0] as f32, z - frame.origin[1] as f32]));
    let probe = water
        .probe_ring_vertices(&camera, &points)
        .expect("outline positions");
    for ([x, z], gpu) in rest.into_iter().zip(probe.positions) {
        let cpu = lake.surface(x, z, &clock).expect("wet");
        assert_eq!([gpu[0], gpu[2]], [x, z]);
        assert!((gpu[1] - cpu.height).abs() < 0.001);
    }
    // High evolves the same 128² bands as the query. An ocean without an authored
    // swell also exercises the stand-in path that prepares a lake's wave rows.
    let mut spectral = lake.clone();
    spectral.swell = None;
    spectral.ocean = Some(regia_terrain::FftOcean::default());
    water.set_tier(WaterTier::High);
    water.set_bodies(&[&spectral]);
    let first = water
        .probe_ring_vertices(&camera, &[(0, [0.; 2])])
        .expect("spectral grid");
    assert!(water.read_ocean_maps().expect("ocean maps").is_some());
    let points = rest.map(|[x, z]| (0, [x - first.origin[0] as f32, z - first.origin[1] as f32]));
    let probe = water
        .probe_ring_vertices(&camera, &points)
        .expect("spectral vertices");
    assert_eq!(probe.positions.len(), rest.len());
    let mut worst = 0.0_f32;
    for ([x, z], gpu) in rest.into_iter().zip(probe.positions) {
        let cpu = spectral.surface(x, z, &clock).expect("wet spectral lake");
        assert_eq!([gpu[0], gpu[2]], [x, z]);
        assert!(gpu[1].is_finite() && cpu.height.is_finite());
        worst = worst.max((gpu[1] - cpu.height).abs());
    }
    eprintln!(
        "spectral lake peak height error over {} points (m) = {worst}",
        rest.len()
    );
    assert!(worst < 0.001, "{worst}");
    assert_eq!(water.stats().ring_triangles, 0);
    water.set_tier(WaterTier::Ultra);
    water.set_bodies(&[&lake, &shore_wave()]);
    water.probe_ring_vertices(&camera, &[(1, [0.; 2])]).expect("both");
    let mixed = water.stats().ring_triangles;
    water.set_bodies(&[&shore_wave()]);
    water.probe_ring_vertices(&camera, &[(0, [0.; 2])]).expect("sea");
    assert!(mixed > 0);
    assert_eq!(mixed, water.stats().ring_triangles);
}

/// A fixed travel-time tap is anchored at the shore. Changing the incident phase origin
/// cannot slide it, and the finite-depth orbit must shrink for an oblique wave.
#[test]
fn shore_swell_oblique_phase_and_ray_spacing_are_grid_independent() {
    use regia_terrain::water_body::ShoreRefraction;
    let swell = shore_wave().swell.expect("one wave");
    let shore = ShoreRefraction {
        weight: 1.0,
        time: 0.75,
        dir: [1.0, 0.0],
    };
    let point = [6.0, -3.0];
    let sample = |origin| {
        swell
            .instant(9876.5, origin, 1)
            .sample_on(point, Some(2.0), Some(shore))
            .0
    };
    let first = sample([0.0, 0.0]);
    let second = sample([-72.5, 60.0]);
    assert_eq!(first, second);
    let incident = swell
        .instant(9876.5, [0.0, 0.0], 1)
        .sample_on(point, Some(2.0), None)
        .0;
    let omega = swell.waves[0].angular_frequency();
    let orbit = |s: &regia_terrain::water_body::swell::SwellSample| {
        (s.offset[0].powi(2)
            + s.offset[2].powi(2)
            + (s.velocity[0].powi(2) + s.velocity[2].powi(2)) / omega.powi(2))
        .sqrt()
    };
    assert!(orbit(&first) > 0.0 && orbit(&first) < orbit(&incident));
    assert_eq!(first.offset[2], 0.0);
    let height = |s: &regia_terrain::water_body::swell::SwellSample| {
        (s.offset[1].powi(2) + (s.velocity[1] / omega).powi(2)).sqrt()
    };
    let wave = &swell.waves[0];
    let speed = wave.wave_number() / regia_terrain::water_body::shore::wave_number(omega, 2.0);
    let transmitted = (1.0 - 0.36 * speed * speed).sqrt();
    let focus = (0.8 / transmitted).sqrt();
    assert!((height(&first) / height(&incident) - focus).abs() < 1.0e-5);
    assert!((orbit(&first) / orbit(&incident) - focus * speed).abs() < 1.0e-5);
}

/// Gameplay keeps the authored field. Following the draw opts into Low's unshoaled
/// water, even while a different body in the same frame can still use its field.
#[test]
fn shore_swell_query_follows_the_body_tier_with_and_without_a_cache() {
    use regia_ecs::ecs::system::SystemState;
    use regia_terrain::water_body::{WaterQuery, cache_drawn_water};
    for pinned in [None, Some(WaterTier::High)] {
        let mut body = shore_wave();
        body.tier = pinned;
        let mut world = shore_world(body, beach());
        world.resource_mut::<regia_terrain::WaterSettings>().tier = Some(WaterTier::Low);
        let mut state: SystemState<WaterQuery> = SystemState::new(&mut world);
        let x = SHORELINE_X + 4.0;
        assert!(state.get(&world).expect("query").surface(x, 0.0, None).is_none());
        world
            .resource_mut::<regia_terrain::WaterSettings>()
            .queries_follow_tier = true;
        let cache = world.register_system(cache_drawn_water);
        for cached in [false, true] {
            if cached {
                world.run_system(cache).expect("cache");
                world.flush();
            }
            let query = state.get(&world).expect("query");
            let wet = query.surface(x, 0.0, None).is_some();
            assert_eq!(wet, pinned.is_none(), "pin={pinned:?}, cached={cached}");
            let hit = query.raycast([x, 6.0, 0.0], [0.0, -1.0, 0.0], 12.0, None);
            assert_eq!(hit.is_some(), wet);
        }
    }
}

/// At the center of a symmetric basin the travel-time gradient vanishes. A zero
/// heading there must not be decoded as an easterly wave.
#[test]
fn shore_swell_no_heading_preserves_the_incident_wave() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = device();
    let water = WaterRenderer::new(&device);
    let field = ShoreField::bake(
        &ShoreBakeDesc {
            level: LEVEL,
            min: [-8.0; 2],
            max: [8.0; 2],
            cell: 1.0,
            period: 8.0,
        },
        |x, _| LEVEL + (x.abs() - 5.0).max(-2.0),
    )
    .expect("basin");
    assert_eq!(field.travel(0.0, 0.0).expect("center").dir, [0.0; 2]);
    let body = shore_wave();
    water.set_tier(WaterTier::High);
    water.set_bodies(&[&body]);
    water.set_shores(&[Some(Arc::new(field))]);
    let camera = layer_camera(Camera {
        eye: [0.0, 3.0, 0.0],
        ..VIEW
    });
    let center = || {
        water
            .probe_ring_vertices(&camera, &[(0, [0.0; 2])])
            .expect("probe")
            .positions[0]
    };
    let incident = center();
    water.set_shore_refraction(true);
    let turned = center();
    for (a, b) in incident.into_iter().zip(turned) {
        assert!((a - b).abs() < 1.0e-5, "{incident:?} vs {turned:?}");
    }
}
