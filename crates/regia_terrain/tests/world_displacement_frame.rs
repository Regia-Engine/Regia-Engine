// SPDX-License-Identifier: MPL-2.0
//! The world displacement scene (ADR-16462) on a real GPU (lavapipe in CI): CDLOD terrain sloping
//! into a lake, and one ring that leaves a point on the dry bank and crosses the shoreline. Terrain
//! and water read the same field, so the ring lifts both.
//!
//! - With no waves, the field bound to the terrain and the water draws the same bytes as a frame
//!   that never saw a field.
//! - The ring moves the frame at each of four ticks, and the frames differ from one another.
//! - `world_displacement_gpu_ms_bench` (ignored) times 0, 1, 12 and 32 waves.
//!
//! `REGIA_WORLDDISP_DUMP=<dir>` writes the frames as PNGs (evidence; not compared), and
//! `REGIA_WORLDDISP_SIZE=<w>x<h>` sets the frame size (default 192x108).

use std::sync::{Arc, Mutex, OnceLock};

use regia_render::{
    DirectionalLightUniform, FrameQuality, FrameRenderer, LabScene, PostSettings, RenderDevice,
    RenderProfile, RenderProfilePreset, SharedPassDraw, TextureViewSettings,
};
use regia_terrain::{
    CdlodConfig, DisplacementWave, LayerDesc, RadialProfile, TerrainDrawStats, TerrainLayers, TerrainMap,
    TerrainRelief, TerrainSharedDraw, WaterBody, WaterLook, WaterRenderer, WorldDisplacement,
};

/// 2 m between samples: the terrain's vertices must be at most about half the bell's half width
/// apart to draw it (an 8 m grid facets a 5 m bell and the facets shadow each other).
const SAMPLES: u32 = 1025;
const WORLD: f32 = 2048.0;
/// The shoreline runs along `x = SITE[0]`; the lake is at `x < SITE[0]`.
const SITE: [f32; 2] = [700.0, 500.0];
/// Lake level, meters.
const LEVEL: f32 = 0.0;
/// Where the ring leaves from: 20 m inland of the shoreline.
const CENTER: [f32; 2] = [SITE[0] + 20.0, SITE[1]];
const TICK_HZ: f32 = 60.0;
/// Ticks the plates are drawn at: crest radius 8, 16, 20 (the shoreline) and 24 m.
const PLATE_TICKS: [u64; 4] = [40, 80, 100, 120];

static SERIAL_GPU: Mutex<()> = Mutex::new(());

fn device() -> &'static RenderDevice {
    static DEVICE: OnceLock<RenderDevice> = OnceLock::new();
    DEVICE.get_or_init(|| match RenderDevice::headless() {
        Ok(device) => device,
        Err(err) => panic!("no headless GPU device (lavapipe?): {err}"),
    })
}

fn size() -> (u32, u32) {
    regia_core::brand::env_var("REGIA_WORLDDISP_SIZE")
        .ok()
        .and_then(|s| {
            let (w, h) = s.split_once('x')?;
            Some((w.trim().parse().ok()?, h.trim().parse().ok()?))
        })
        .unwrap_or((192, 108))
}

/// A bank rising 1:8 out of the lake toward +x, with a low ripple so the light shows the slope.
fn height(x: f32, z: f32) -> f32 {
    (x - SITE[0]) / 8.0 + 0.3 * (z / 7.0).sin() * (x / 11.0).cos()
}

fn ground() -> TerrainSharedDraw {
    let spacing = WORLD / (SAMPLES - 1) as f32;
    let half = WORLD * 0.5;
    let heights: Vec<f32> = (0..SAMPLES)
        .flat_map(|j| (0..SAMPLES).map(move |i| (i, j)))
        .map(|(i, j)| height(i as f32 * spacing - half, j as f32 * spacing - half).clamp(-8.0, 30.0))
        .collect();
    let map = TerrainMap::from_heights(SAMPLES, SAMPLES, heights, WORLD, 120.0, -60.0).expect("map");
    let stack = TerrainLayers {
        layers: vec![LayerDesc {
            name: "ground".into(),
            albedo: [0.42, 0.38, 0.3],
            roughness: 1.0,
            tiling: 1.0,
            slope_min: 0.0,
            slope_max: 1.6,
            altitude_min: -100.0,
            altitude_max: 100.0,
            blend_sharpness: 0.15,
            triplanar: false,
            ..LayerDesc::ground()
        }],
        ..Default::default()
    };
    let mut draw = TerrainSharedDraw::new(device(), map, &stack, CdlodConfig::default(), 4).expect("terrain");
    draw.set_relief(TerrainRelief::off());
    draw
}

/// The ring a ground strike sends out: 12 m/s, a 5 m bell, 1.5 m high, a quarter second up and
/// four seconds down.
fn thumper(center: [f32; 2], start_tick: u64) -> DisplacementWave {
    DisplacementWave {
        center,
        start_tick,
        tick_hz: TICK_HZ,
        speed: 12.0,
        front_start: 0.0,
        profile: RadialProfile::Bell { half_width: 5.0 },
        max_height: 1.5,
        ramp_up: 0.25,
        ramp_down: 4.0,
    }
}

/// The scene's renderer and water; with `field`, both read it.
struct Scene {
    stats: Arc<TerrainDrawStats>,
    renderer: FrameRenderer,
    water: WaterRenderer,
    field: Option<WorldDisplacement>,
}

impl Scene {
    fn new(field: Option<WorldDisplacement>) -> Self {
        let lake = WaterBody::plane([SITE[0] - 30.0, LEVEL, SITE[1]], [80.0, 80.0], WaterLook::lake());
        let water = WaterRenderer::new(device());
        water.set_bodies(&[&lake]);
        let mut draw = ground();
        if let Some(field) = &field {
            draw.set_world_displacement_handle(field.clone());
        }
        let stats = draw.stats();
        let mut renderer = FrameRenderer::new();
        renderer.set_shared_draw(Some(Box::new(draw) as Box<dyn SharedPassDraw + Send + Sync>));
        renderer.set_translucent_layers(vec![water.layer()]);
        Self {
            stats,
            renderer,
            water,
            field,
        }
    }

    fn frame(&mut self, tick: u64) -> Vec<u8> {
        self.draw(tick, None)
    }

    /// The main camera's frame at `tick`, or with `view` that texture view's from the same eye.
    fn draw(&mut self, tick: u64, view: Option<u64>) -> Vec<u8> {
        if let Some(field) = &self.field {
            field.set_tick(tick, 0.0);
            self.water.set_world_displacement(&field.field());
        }
        let (w, h) = size();
        let post = PostSettings {
            exposure_ev: 14.5,
            ..PostSettings::golden_deterministic()
        };
        let scene = LabScene {
            width: w,
            height: h,
            eye: [SITE[0] - 14.0, 12.0, SITE[1] - 26.0],
            target: [SITE[0] + 4.0, LEVEL, SITE[1]],
            fov_y: 0.9,
            near: 0.1,
            far: 2000.0,
            depth_prepass: true,
            directional_shadows: true,
            ibl: true,
            exposure_ev: 14.5,
            ambient_lux: 0.0,
            double_sided: false,
            post: Some(post.clone()),
            directional: DirectionalLightUniform::new([-0.5, -0.6, 0.3], [1.0, 1.0, 1.0], 100_000.0),
            local_lights: Vec::new(),
            materials: Vec::new(),
            meshes: Vec::new(),
        };
        let mut quality =
            FrameQuality::from_profile(&RenderProfile::from_preset(RenderProfilePreset::DesktopHigh));
        quality.taau = false;
        let mut frame = scene.as_frame_scene_with_quality(quality);
        frame.post = Some(&post);
        if let Some(id) = view {
            self.renderer
                .render_texture_view(device(), id, frame, &TextureViewSettings::default())
                .expect("view frame");
            return Vec::new();
        }
        self.renderer
            .render_offscreen(device(), &frame)
            .expect("frame")
            .pixels
    }
}

/// Mean absolute difference per channel, 8-bit levels.
fn difference(a: &[u8], b: &[u8]) -> f64 {
    assert_eq!(a.len(), b.len());
    let sum: u64 = a
        .as_chunks::<4>()
        .0
        .iter()
        .zip(b.as_chunks::<4>().0)
        .map(|(pa, pb)| (0..3).map(|c| u64::from(pa[c].abs_diff(pb[c]))).sum::<u64>())
        .sum();
    sum as f64 / ((a.len() / 4) as f64 * 3.0)
}

fn dump(label: &str, pixels: &[u8]) {
    let Ok(dir) = regia_core::brand::env_var("REGIA_WORLDDISP_DUMP") else {
        return;
    };
    let _ = std::fs::create_dir_all(&dir);
    let path = std::path::Path::new(&dir).join(format!("worlddisp_{label}.png"));
    let Ok(file) = std::fs::File::create(&path) else {
        return;
    };
    let (w, h) = size();
    let mut encoder = png::Encoder::new(std::io::BufWriter::new(file), w, h);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    if let Ok(mut writer) = encoder.write_header() {
        let _ = writer.write_image_data(pixels);
    }
}

/// Frames to warm the renderer's history before the frame that is kept.
const WARM: usize = 3;

#[test]
fn zero_waves_draw_the_same_frame_as_no_field() {
    let _guard = SERIAL_GPU.lock().unwrap_or_else(|e| e.into_inner());
    let mut plain = Scene::new(None);
    let mut bound = Scene::new(Some(WorldDisplacement::default()));
    let (mut a, mut b) = (Vec::new(), Vec::new());
    for tick in 0..WARM as u64 + 1 {
        a = plain.frame(tick);
        b = bound.frame(tick);
    }
    assert!(
        a == b,
        "an empty field changed the frame: {} levels",
        difference(&a, &b)
    );

    // A finished wave is not drawn either.
    let field = WorldDisplacement::default();
    field.set_waves(&[thumper(CENTER, 0)]).expect("waves");
    let mut done = Scene::new(Some(field));
    let mut c = Vec::new();
    for tick in 0..WARM as u64 + 1 {
        c = done.frame(100_000 + tick);
    }
    assert!(
        a == c,
        "a finished wave changed the frame: {} levels",
        difference(&a, &c)
    );
}

#[test]
fn a_ring_lifts_terrain_and_water_across_the_shoreline() {
    let _guard = SERIAL_GPU.lock().unwrap_or_else(|e| e.into_inner());
    let field = WorldDisplacement::default();
    field.set_waves(&[thumper(CENTER, 0)]).expect("waves");
    let mut rest = Scene::new(None);
    let mut moving = Scene::new(Some(field.clone()));
    let mut still = Vec::new();
    for tick in 0..WARM as u64 + 1 {
        still = rest.frame(tick);
    }
    dump("rest", &still);

    let mut plates = Vec::new();
    for tick in PLATE_TICKS {
        // The ring's tick history: the previous tick is the motion vectors' previous frame.
        let mut pixels = Vec::new();
        for t in tick - WARM as u64..=tick {
            pixels = moving.frame(t);
        }
        dump(&format!("tick{tick:04}"), &pixels);
        let status = field.status();
        assert_eq!(status.drawn, 1, "tick {tick}: {status:?}");
        let moved = difference(&still, &pixels);
        eprintln!(
            "tick {tick}: {moved:.3} levels from rest, crest radius {:.1} m",
            12.0 * tick as f32 / TICK_HZ
        );
        assert!(moved > 0.05, "tick {tick}: the ring must show ({moved} levels)");
        plates.push(pixels);
    }
    for pair in plates.windows(2) {
        let step = difference(&pair[0], &pair[1]);
        assert!(step > 0.05, "consecutive plates must differ ({step} levels)");
    }

    // The CPU mirror puts the crest where the plates show it: on the shoreline at tick 100, at
    // the height the down ramp has left it.
    let crest = field.field().sample_at(SITE[0], SITE[1], 100, 0.0)[0];
    let wave = thumper(CENTER, 0);
    let expected = wave.max_height * wave.envelope(100.0 / TICK_HZ);
    assert!(expected > 0.5, "{expected}");
    assert!(
        (crest - expected).abs() < 1.0e-3,
        "crest {crest}, expected {expected}"
    );
}

/// A wave grows every camera's node boxes. A texture view drawn first in the frame the wave starts
/// must not leave the held main camera culling with the boxes it had at rest.
#[test]
fn a_view_drawn_first_does_not_keep_the_main_cameras_boxes_at_rest() {
    let _guard = SERIAL_GPU.lock().unwrap_or_else(|e| e.into_inner());
    let bounds = |view: bool, wave: bool| {
        let field = WorldDisplacement::default();
        let mut scene = Scene::new(Some(field.clone()));
        scene.stats.set_record_camera_nodes(true);
        for tick in [0, 60] {
            if tick > 0 && wave {
                field.set_waves(&[thumper(CENTER, 0)]).expect("waves");
            }
            if view {
                scene.draw(tick, Some(7));
            }
            scene.frame(tick);
        }
        scene.stats.camera_node_bounds()
    };
    let alone = bounds(false, true);
    assert!(!alone.is_empty());
    assert_ne!(bounds(false, false), alone, "the wave grows the boxes");
    assert_eq!(
        bounds(true, true),
        alone,
        "the main camera kept its boxes at rest"
    );
}

/// Hardware benchmark (run on the RTX 5080 with the clocks logged beside it):
/// `REGIA_WORLDDISP_SIZE=2560x1440 cargo test -p regia_terrain --test world_displacement_frame -- --ignored --nocapture world_displacement_gpu_ms_bench`
#[test]
#[ignore]
fn world_displacement_gpu_ms_bench() {
    let _guard = SERIAL_GPU.lock().unwrap_or_else(|e| e.into_inner());
    let dev = device();
    assert!(
        dev.capabilities.timestamp_mode.is_timed(),
        "adapter {} has no TIMESTAMP_QUERY",
        dev.capabilities.adapter_name
    );
    let (w, h) = size();
    for count in [0usize, 1, 12, 32] {
        let field = WorldDisplacement::default();
        // Rings spread around the site, started together so all are running for the whole run.
        let waves: Vec<DisplacementWave> = (0..count)
            .map(|i| {
                let a = i as f32 * 0.7;
                thumper([CENTER[0] + 15.0 * a.cos(), CENTER[1] + 15.0 * a.sin()], 0)
            })
            .collect();
        field.set_waves(&waves).expect("waves");
        let mut scene = Scene::new(Some(field));
        scene.renderer.set_gpu_timing(dev, true);
        for tick in 0..8u64 {
            scene.frame(30 + tick);
        }
        let (mut frame_ms, mut forward_ms, mut prepass_ms, mut shadows_ms, mut water_ms) =
            (Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new());
        for tick in 8..72u64 {
            scene.frame(30 + tick);
            let gpu = scene.renderer.gpu_timings();
            frame_ms.push(gpu.frame_ms);
            forward_ms.push(gpu.forward_ms);
            prepass_ms.push(gpu.prepass_ms);
            shadows_ms.push(gpu.shadows_ms);
            water_ms.push(gpu.water_ms);
        }
        let median = |mut v: Vec<f32>| {
            v.sort_by(f32::total_cmp);
            v[v.len() / 2]
        };
        println!(
            "world_displacement_gpu_ms_bench adapter=\"{}\" backend={:?} res={w}x{h} waves={count} frames=64 \
             frame_ms_median={:.4} forward_ms_median={:.4} prepass_ms_median={:.4} \
             shadows_ms_median={:.4} water_ms_median={:.4}",
            dev.capabilities.adapter_name,
            dev.capabilities.backend,
            median(frame_ms),
            median(forward_ms),
            median(prepass_ms),
            median(shadows_ms),
            median(water_ms),
        );
    }
}
