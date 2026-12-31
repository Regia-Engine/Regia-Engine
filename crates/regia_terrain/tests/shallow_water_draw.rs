// SPDX-License-Identifier: MPL-2.0
//! The picture of the shallow-water window (spec 148 § 13): it looks like the water beside it, its waterline
//! moves smoothly, its foam rides the flow, and it costs nothing while it is off.

use std::sync::Arc;

use glam::{Mat4, Vec3, Vec4Swizzles};
use regia_render::compare::{DEFAULT_PPD, flip};
use regia_render::view_math::look_at_view;
use regia_render::{
    DirectionalLightUniform, FogSettings, FrameMesh, FrameQuality, FrameRenderer, FrameScene, LabMaterial,
    LabVertex, LayerCamera, PostSettings, RenderDevice, ShadowCast,
};
use regia_terrain::shallow_water::{
    SeaPoint, ShallowBorder, ShallowCoupling, ShallowDrawFeed, ShallowMaps, ShallowSea, ShallowWaterConfig,
    ShallowWaterGpu,
};
use regia_terrain::slope_mips::f16_value;
use regia_terrain::water_body::{ShoreBakeDesc, ShoreField};
use regia_terrain::{AnalyticBed, Swell, WaterBody, WaterClock, WaterLook, WaterRenderer, WaterTier};

const W: u32 = 320;
const H: u32 = 180;
const FOV_Y: f32 = 0.8;
const NEAR: f32 = 0.2;
const FAR: f32 = 200.0;
const NOON: [f32; 3] = [0.4, -0.55, -0.72];

/// A beach that rises toward +Z; its ground is at 0 where Z is 0.
fn beach(_x: f32, z: f32) -> f32 {
    0.09 * z
}

/// A sea bed four meters down that never dries.
fn deep(_x: f32, _z: f32) -> f32 {
    -4.0
}

type Ground = fn(f32, f32) -> f32;

fn ground_mesh(ground: Ground) -> (Vec<LabVertex>, Vec<u32>) {
    let cells = 64u32;
    let mut vertices = Vec::new();
    for j in 0..=cells {
        for i in 0..=cells {
            let x = -64.0 + 128.0 * i as f32 / cells as f32;
            let z = -64.0 + 128.0 * j as f32 / cells as f32;
            let rise = Vec3::new(
                ground(x - 0.5, z) - ground(x + 0.5, z),
                1.0,
                ground(x, z - 0.5) - ground(x, z + 0.5),
            );
            vertices.push(LabVertex::from_pos_normal_uv(
                [x, ground(x, z), z],
                rise.normalize().to_array(),
                [x, z],
            ));
        }
    }
    let row = cells + 1;
    let mut indices = Vec::new();
    for j in 0..cells {
        for i in 0..cells {
            let a = j * row + i;
            indices.extend_from_slice(&[a, a + row, a + 1, a + 1, a + row, a + row + 1]);
        }
    }
    (vertices, indices)
}

/// A view and its sun.
#[derive(Clone, Copy)]
struct View {
    eye: [f32; 3],
    target: [f32; 3],
    sun: [f32; 3],
    size: [u32; 2],
}

impl View {
    fn new(eye: [f32; 3], target: [f32; 3]) -> Self {
        Self {
            eye,
            target,
            sun: NOON,
            size: [W, H],
        }
    }

    fn view_proj(&self) -> Mat4 {
        let aspect = self.size[0] as f32 / self.size[1] as f32;
        let (eye, target) = (Vec3::from(self.eye), Vec3::from(self.target));
        glam::camera::rh::proj::directx::perspective(FOV_Y, aspect, NEAR, FAR)
            * look_at_view(eye, target, Vec3::Y)
    }

    fn uv(&self, world: Vec3) -> [f32; 2] {
        let clip = self.view_proj() * world.extend(1.0);
        [0.5 + 0.5 * clip.x / clip.w, 0.5 - 0.5 * clip.y / clip.w]
    }

    /// Where the ray through a pixel's center meets the height `y`.
    fn at_height(&self, x: u32, row: u32, y: f32) -> Vec3 {
        let ndc = [
            2.0 * (x as f32 + 0.5) / self.size[0] as f32 - 1.0,
            1.0 - 2.0 * (row as f32 + 0.5) / self.size[1] as f32,
        ];
        let inverse = self.view_proj().inverse();
        let far = inverse * glam::Vec4::new(ndc[0], ndc[1], 1.0, 1.0);
        let eye = Vec3::from(self.eye);
        let along = far.xyz() / far.w - eye;
        eye + along * ((y - eye.y) / along.y)
    }

    fn layer(&self) -> LayerCamera {
        LayerCamera {
            eye: self.eye,
            target: self.target,
            up: [0.0, 1.0, 0.0],
            fov_y: FOV_Y,
            near: NEAR,
            far: FAR,
            width: self.size[0],
            height: self.size[1],
            exposure: 1.0,
            display_exposure: 1.0,
            hdr: true,
            sun_direction: [-self.sun[0], -self.sun[1], -self.sun[2]],
            sun_color: [1.0, 0.95, 0.85],
            sun_illuminance: 80_000.0,
            sky_ambient: None,
        }
    }
}

/// A ground, a frame renderer and a water renderer.
struct Scene {
    device: RenderDevice,
    ground: (Vec<LabVertex>, Vec<u32>),
    frames: FrameRenderer,
    water: WaterRenderer,
    tick: u64,
}

impl Scene {
    fn new(ground: Ground, bodies: &[&WaterBody]) -> Self {
        let device = RenderDevice::shared_headless().expect("headless GPU device");
        let mut frames = FrameRenderer::new();
        frames.set_studio_sky(&device, Some(([4200.0, 5200.0, 6900.0], [900.0, 850.0, 700.0])));
        let water = WaterRenderer::new(&device);
        water.set_tier(WaterTier::High);
        water.set_bodies(bodies);
        frames.set_translucent_layers(vec![water.layer()]);
        let mut scene = Self {
            device,
            ground: ground_mesh(ground),
            frames,
            water,
            tick: 0,
        };
        scene.set_tick(120);
        scene
    }

    fn set_tick(&mut self, tick: u64) {
        self.tick = tick;
        self.water.set_clock(self.clock());
    }

    fn clock(&self) -> WaterClock {
        WaterClock {
            tick: self.tick,
            ..WaterClock::default()
        }
    }

    fn feed(&self, solver: &ShallowWaterGpu) {
        self.water.set_shallow(Some(ShallowDrawFeed::new(solver)));
    }

    /// The picture, RGBA8.
    fn shoot(&mut self, view: &View) -> Vec<u8> {
        let sand = LabMaterial {
            base_color: [0.76, 0.70, 0.58, 1.0],
            roughness: 0.88,
            ..LabMaterial::EMPTY
        };
        let post = PostSettings {
            enabled: true,
            bloom: false,
            auto_exposure: false,
            exposure_ev: 14.0,
            fxaa: false,
            taa: false,
            ..PostSettings::default()
        };
        let frame = FrameScene {
            width: view.size[0],
            height: view.size[1],
            eye: view.eye,
            target: view.target,
            fov_y: FOV_Y,
            near: NEAR,
            far: FAR,
            depth_prepass: true,
            directional_shadows: false,
            ibl: true,
            exposure_ev: 14.0,
            ambient_lux: 20_000.0,
            double_sided: false,
            post: Some(&post),
            fog: FogSettings::default(),
            directional: DirectionalLightUniform::new(view.sun, [1.0, 0.95, 0.85], 80_000.0),
            local_lights: &[],
            quality: FrameQuality::LAB,
            meshes: vec![FrameMesh {
                is_static: false,
                mesh_key: 1,
                material_key: 1,
                object_key: 1,
                vertices: &self.ground.0,
                indices: &self.ground.1,
                material: &sand,
                model: Mat4::IDENTITY.to_cols_array_2d(),
                joints: &[],
                receiver_layer: 0,
                shadow: ShadowCast::Off,
                uv1: &[],
                lod_dither: 0.0,
            }],
        };
        self.frames
            .render_offscreen(&self.device, &frame)
            .expect("frame")
            .pixels
    }

    fn maps(&self) -> ShallowMaps {
        self.water
            .read_shallow_maps()
            .expect("readback")
            .expect("a frame drew the window")
    }

    /// The window's screen motion since `before`, for the view of the last picture.
    fn motion(&self, view: &View, before: &View) -> Vec<[f32; 4]> {
        let [width, height] = view.size;
        let row = (width * 8).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
        let size = wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        };
        let gpu = &self.device.device;
        let target = gpu.create_texture(&wgpu::TextureDescriptor {
            label: Some("motion under test"),
            size,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba16Float,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let staging = gpu.create_buffer(&wgpu::BufferDescriptor {
            label: Some("motion readback"),
            size: u64::from(row * height),
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let mut encoder = gpu.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        let texture = target.create_view(&wgpu::TextureViewDescriptor::default());
        assert!(
            self.water
                .record_shallow_motion(&mut encoder, &texture, &before.layer()),
            "the window was drawn, so it has motion"
        );
        encoder.copy_texture_to_buffer(
            target.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &staging,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(row),
                    rows_per_image: Some(height),
                },
            },
            size,
        );
        self.device.queue.submit([encoder.finish()]);
        staging.slice(..).map_async(wgpu::MapMode::Read, |result| {
            result.expect("map the motion");
        });
        gpu.poll(wgpu::PollType::wait_indefinitely()).expect("wait");
        let data = staging.slice(..).get_mapped_range().expect("mapped motion");
        let bytes: &[u8] = &data;
        bytes
            .chunks_exact(row as usize)
            .flat_map(|line| line[..width as usize * 8].as_chunks::<8>().0)
            .map(|texel| {
                std::array::from_fn(|c| f16_value(u16::from_le_bytes([texel[2 * c], texel[2 * c + 1]])))
            })
            .collect()
    }
}

/// A closed 32 m window around the origin that holds water at level 0 over `ground` and touches a still sea.
fn window(scene: &Scene, ground: Ground) -> ShallowWaterGpu {
    window_of(scene, ground, 64)
}

fn window_of(scene: &Scene, ground: Ground, size: u32) -> ShallowWaterGpu {
    let config = ShallowWaterConfig {
        size,
        cell_size: 0.5,
        borders: [ShallowBorder::Closed; 4],
        rest_level: Some(0.0),
        coupling: ShallowCoupling {
            sea: true,
            own_shore: true,
            soak: false,
            strip_cells: 4,
            ..ShallowCoupling::default()
        },
        ..ShallowWaterConfig::default()
    };
    let mut solver =
        ShallowWaterGpu::new(&scene.device, config, [0.0, 0.0], &AnalyticBed::new(ground)).expect("solver");
    solver.set_sea(Some(ShallowSea::still(0.0)));
    solver
}

fn lake() -> WaterBody {
    WaterBody::plane([0.0, 0.0, 0.0], [60.0, 60.0], WaterLook::lake())
}

fn sea() -> WaterBody {
    let mut body = WaterBody::plane([0.0, 0.0, 0.0], [60.0, 60.0], WaterLook::ocean());
    body.swell = Some(Swell::open_sea([0.0, 1.0], 0.2, 6.0, 6));
    body
}

fn encoded(pixels: &[u8]) -> Vec<[f32; 3]> {
    pixels
        .as_chunks::<4>()
        .0
        .iter()
        .map(|p| std::array::from_fn(|c| f32::from(p[c]) / 255.0))
        .collect()
}

fn luma(p: &[u8; 4]) -> f32 {
    (0.2126 * f32::from(p[0]) + 0.7152 * f32::from(p[1]) + 0.0722 * f32::from(p[2])) / 255.0
}

/// Pixels that differ by more than `limit` of 255 in a channel.
fn changed(a: &[u8], b: &[u8], limit: u8) -> Vec<bool> {
    a.as_chunks::<4>()
        .0
        .iter()
        .zip(b.as_chunks::<4>().0)
        .map(|(a, b)| (0..3).any(|c| a[c].abs_diff(b[c]) > limit))
        .collect()
}

fn count(mask: &[bool]) -> usize {
    mask.iter().filter(|on| **on).count()
}

#[test]
fn switch_off_frame_is_bit_equal() {
    let view = View::new([-14.0, 6.0, -14.0], [0.0, 0.0, 1.0]);
    let body = sea();
    let never = Scene::new(beach, &[&body]).shoot(&view);

    let mut scene = Scene::new(beach, &[&body]);
    assert!(scene.water.shallow_draw_stats().is_none(), "off holds nothing");
    let mut solver = window(&scene, beach);
    // A hill of water, so that the switched-on picture cannot be the sea's.
    solver.set_depths(|x, z| {
        if (24..40).contains(&x) && (24..40).contains(&z) {
            1.5
        } else {
            0.0
        }
    });
    solver.step_fixed(0.02, 5);
    scene.feed(&solver);
    let on = scene.shoot(&view);
    assert!(
        count(&changed(&never, &on, 4)) > 500,
        "switched on, the window shows"
    );
    let stats = scene.water.shallow_draw_stats().expect("drawn");
    assert!(stats.drawn_cells > 0 && stats.gpu_bytes > 0);

    scene.water.set_shallow(None);
    assert!(scene.water.shallow_draw_stats().is_none(), "off frees everything");
    // A new frame renderer: the history of the switched-on picture is not under test.
    let mut after = Scene::new(beach, &[&body]);
    std::mem::swap(&mut after.water, &mut scene.water);
    after.frames.set_translucent_layers(vec![after.water.layer()]);
    after.set_tick(120);
    assert!(
        never == after.shoot(&view),
        "the picture after the switch went off is the picture without it"
    );
}

#[test]
fn flat_shallow_patch_matches_a_flat_water_body() {
    for view in [
        View::new([-12.0, 5.0, -10.0], [0.0, 0.0, 0.0]),
        View::new([3.0, 12.0, -9.0], [0.0, 0.0, -3.0]),
    ] {
        let body = lake();
        let ground = Scene::new(beach, &[]).shoot(&view);
        let mut scene = Scene::new(beach, &[&body]);
        let flat = scene.shoot(&view);
        let mut solver = window(&scene, beach);
        solver.step_fixed(0.02, 10);
        scene.feed(&solver);
        let patch = scene.shoot(&view);
        assert!(scene.water.shallow_draw_stats().expect("drawn").drawn_cells > 0);

        let water = changed(&ground, &flat, 2);
        assert!(count(&water) > 5_000, "the view shows water");
        let map = flip(&encoded(&flat), &encoded(&patch), W, H, DEFAULT_PPD).map;
        let sum: f32 = map
            .iter()
            .zip(&water)
            .filter(|(_, on)| **on)
            .map(|(v, _)| *v)
            .sum();
        let mean = sum / count(&water) as f32;
        println!("FLIP against the flat body: {mean:.4}");
        assert!(mean < 0.02, "the patch differs from the flat body: FLIP {mean}");

        // The optics take their depth from the same surface over the same ground.
        let maps = scene.maps();
        for (i, texel) in maps.surface.iter().enumerate() {
            let (x, z) = (i as u32 % maps.window.size, i as u32 / maps.window.size);
            let [wx, wz] = maps.window.cell_center(x, z);
            if beach(wx, wz) < -0.05 {
                let level = maps.window.datum + texel[0];
                assert!(level.abs() < 2e-3, "surface at {level} m in cell {x} {z}");
                assert!((texel[1] + beach(wx, wz)).abs() < 2e-3, "depth {} m", texel[1]);
            }
            // The waterline of this beach is z = 0. A straight slope gives its exact distance.
            let away = maps.detail[i][3];
            let want = (wz / maps.window.cell_size).clamp(0.0, 3.0);
            assert!(
                (away - want).abs() < 0.25,
                "{away} cells from the water at z = {wz}, want {want}"
            );
        }
    }
}

/// Mean brightness of each picture row.
fn rows(pixels: &[u8]) -> Vec<f32> {
    pixels
        .as_chunks::<4>()
        .0
        .as_chunks::<{ W as usize }>()
        .0
        .iter()
        .map(|row| row.iter().map(luma).sum::<f32>() / W as f32)
        .collect()
}

#[test]
fn ocean_seam_is_not_visible() {
    // The window's near side lies across the picture, two meters of strip and open water on both sides.
    let mut view = View::new([0.0, 7.0, -30.0], [0.0, 0.0, -13.0]);
    let body = sea();
    for sun in [NOON, [0.1, -0.95, 0.2], [-0.8, -0.25, 0.5]] {
        view.sun = sun;
        let mut scene = Scene::new(deep, &[&body]);
        let alone = scene.shoot(&view);
        let mut solver = window(&scene, deep);
        let clock = scene.clock();
        let around = ShallowSea::sampled(0.0, &solver.window(), &solver.config().coupling, |x, z| {
            body.surface(x, z, &clock).map(|surface| SeaPoint {
                height: surface.height,
                velocity: [surface.velocity[0], surface.velocity[2]],
            })
        });
        solver.set_sea(Some(around));
        solver.step_fixed(0.02, 20);
        scene.feed(&solver);
        let joined = scene.shoot(&view);

        // The strip's rows, with a margin: a seam is an edge along the window's side.
        let near = view.uv(Vec3::new(0.0, 0.0, -16.5))[1] * H as f32;
        let far = view.uv(Vec3::new(0.0, 0.0, -13.0))[1] * H as f32;
        let strip = far as usize..near as usize + 1;
        assert!(strip.len() > 12, "the strip fills rows {strip:?}");
        let (alone, joined) = (rows(&alone), rows(&joined));
        let steepest = |rows: &[f32]| {
            strip
                .clone()
                .map(|y| (rows[y + 1] - rows[y]).abs())
                .fold(0.0, f32::max)
        };
        let (sea_step, seam_step) = (steepest(&alone), steepest(&joined));
        println!("sun {sun:?}: steepest row step {sea_step:.4} without, {seam_step:.4} with the window");
        assert!(
            seam_step <= 1.5 * sea_step + 2.0 / 255.0,
            "an edge along the seam: {seam_step} against {sea_step} of the sea alone"
        );
        // Outside the window nothing changed at all.
        let outside = near as usize + 2;
        for y in outside..H as usize {
            assert!(
                (alone[y] - joined[y]).abs() < 1.0 / 255.0,
                "row {y} changed outside the window"
            );
        }
    }
}

/// Meters of water across the picture's columns: water pixels of each column times the ground a pixel covers.
fn waterline(dry: &[u8], wet: &[u8], view: &View) -> Vec<f32> {
    let water = changed(dry, wet, 3);
    (W / 4..3 * W / 4)
        .map(|x| {
            // Up the picture is up the beach: the waterline is the highest water pixel.
            let row = (0..H).find(|row| water[(row * W + x) as usize]).unwrap_or(H - 1);
            view.at_height(x, row, 0.0).z
        })
        .collect()
}

#[test]
fn waterline_moves_less_than_a_cell_per_step() {
    let view = View::new([0.0, 9.0, -3.0], [0.0, 0.0, 0.0]);
    let dry = Scene::new(beach, &[]).shoot(&view);
    let body = lake();
    let mut scene = Scene::new(beach, &[&body]);
    let mut solver = window(&scene, beach);
    solver.step_fixed(0.02, 10);

    // A tide of one centimeter per step moves the waterline 11 cm, a quarter of a cell.
    let mut lines = Vec::new();
    for step in 0..12 {
        let level = 0.01 * step as f32;
        solver.set_sea(Some(ShallowSea::still(level)));
        solver.set_depths(|x, z| {
            let [wx, wz] = solver_center(x, z);
            (level - beach(wx, wz)).max(0.0)
        });
        solver.step_fixed(0.02, 5);
        scene.feed(&solver);
        let picture = scene.shoot(&view);
        lines.push(waterline(&dry, &picture, &view));
    }
    let mut total = 0.0;
    for (step, pair) in lines.windows(2).enumerate() {
        let moves: Vec<f32> = pair[1].iter().zip(&pair[0]).map(|(b, a)| b - a).collect();
        let most = moves.iter().fold(0.0f32, |most, step| most.max(step.abs()));
        let mean = moves.iter().sum::<f32>() / moves.len() as f32;
        total += mean;
        assert!(most < 0.45, "step {step}: the waterline jumped {most} m");
        assert!(
            mean > -0.06,
            "step {step}: the waterline went back {mean} m on a rising tide"
        );
        assert!(mean < 0.3, "step {step}: the waterline jumped {mean} m at once");
    }
    assert!(
        (0.8..1.6).contains(&total),
        "11 cm of tide move it 1.2 m, not {total} m"
    );

    // A held view of water at rest does not flicker.
    solver.step_fixed(0.02, 400);
    scene.feed(&solver);
    scene.shoot(&view);
    solver.step_fixed(0.02, 1);
    scene.feed(&solver);
    let first = scene.shoot(&view);
    for _ in 0..4 {
        solver.step_fixed(0.02, 1);
        scene.feed(&solver);
        let next = scene.shoot(&view);
        let unsteady = count(&changed(&first, &next, 3));
        assert!(unsteady < 20, "{unsteady} pixels flicker on a held view");
    }
}

/// Cell centers of [`window`].
fn solver_center(x: u32, z: u32) -> [f32; 2] {
    [-16.0 + 0.5 * (x as f32 + 0.5), -16.0 + 0.5 * (z as f32 + 0.5)]
}

/// Bilinear foam of `maps` at cell position `at`.
fn foam_at(maps: &ShallowMaps, at: [f32; 2]) -> f32 {
    let last = maps.window.size - 1;
    let base = at.map(|v| (v.max(0.0) as u32).min(last - 1));
    let f = [at[0] - base[0] as f32, at[1] - base[1] as f32];
    let tap = |x: u32, z: u32| maps.detail[((base[1] + z) * maps.window.size + base[0] + x) as usize][2];
    let near = tap(0, 0) * (1.0 - f[0]) + tap(1, 0) * f[0];
    let far = tap(0, 1) * (1.0 - f[0]) + tap(1, 1) * f[0];
    near * (1.0 - f[1]) + far * f[1]
}

#[test]
fn foam_follows_the_flow_direction() {
    let view = View::new([0.0, 14.0, -14.0], [0.0, 0.0, 0.0]);
    let body = lake();
    for toward in [1.0f32, -1.0] {
        let mut scene = Scene::new(shelf, &[&body]);
        let mut solver = window(&scene, shelf);
        solver.set_sea(None);
        // A dam breaks in the middle; the water runs toward +X, then toward -X.
        solver.set_depths(|x, _| {
            if (x as f32 - 31.5) * toward < 0.0 {
                1.4
            } else {
                0.05
            }
        });
        let mut centers = Vec::new();
        let mut last: Option<ShallowMaps> = None;
        let (mut with, mut against) = (0.0, 0.0);
        for step in 0..30u64 {
            solver.step_fixed(0.025, 2);
            scene.set_tick(120 + 3 * step);
            scene.feed(&solver);
            scene.shoot(&view);
            let maps = scene.maps();
            let size = maps.window.size;
            let (mut sum, mut moment) = (0.0, 0.0);
            for (i, texel) in maps.detail.iter().enumerate() {
                sum += texel[2];
                moment += texel[2] * (i as u32 % size) as f32;
            }
            assert!(
                maps.detail
                    .iter()
                    .all(|t| t[2].is_finite() && (0.0..=1.25).contains(&t[2]))
            );
            if step >= 8 {
                assert!(sum > 0.5, "the bore carries foam, not {sum}");
                centers.push(moment / sum);
            }
            // Where the water is too calm to make foam, all of it came from upstream.
            if let Some(before) = &last {
                let cells = 0.05 / maps.window.cell_size;
                for z in 8..size - 8 {
                    for x in 8..size - 8 {
                        let i = (z * size + x) as usize;
                        let [_, depth, u, v] = maps.surface[i];
                        let speed = u.hypot(v);
                        if depth < 0.2 || !(0.8..0.6 * (9.81 * depth).sqrt()).contains(&speed) {
                            continue;
                        }
                        let from = |sign: f32| [x as f32 - sign * u * cells, z as f32 - sign * v * cells];
                        let kept = (-0.05f32 / 2.5).exp();
                        with += (maps.detail[i][2] - kept * foam_at(before, from(1.0))).abs();
                        against += (maps.detail[i][2] - kept * foam_at(before, from(-1.0))).abs();
                    }
                }
            }
            last = Some(maps);
        }
        let moved = (centers[centers.len() - 1] - centers[0]) * 0.5 * toward;
        println!(
            "toward {toward}: foam moved {moved:.2} m; error with the flow {with:.3}, against {against:.3}"
        );
        assert!(moved > 0.5, "the foam moved {moved} m along the flow");
        assert!(
            with < 0.5 * against,
            "the foam rides the water: {with} against {against}"
        );
    }
}

/// A map of `size` cells a side at a position in cells.
fn bilinear(cells: &[[f32; 4]], size: usize, x: f32, z: f32) -> [f32; 4] {
    let last = (size - 1) as f32;
    let (x, z) = (x.clamp(0.0, last), z.clamp(0.0, last));
    let (i, j) = ((x as usize).min(size - 2), (z as usize).min(size - 2));
    let (fx, fz) = (x - i as f32, z - j as f32);
    std::array::from_fn(|c| {
        let at = |i: usize, j: usize| cells[j * size + i][c];
        let near = at(i, j) * (1.0 - fx) + at(i + 1, j) * fx;
        let far = at(i, j + 1) * (1.0 - fx) + at(i + 1, j + 1) * fx;
        near * (1.0 - fz) + far * fz
    })
}

/// A level bed one meter under the lake.
fn shelf(_x: f32, _z: f32) -> f32 {
    -1.0
}

#[test]
fn motion_vectors_match_moving_surface() {
    let body = lake();
    let view = View::new([-3.0, 6.0, -12.0], [0.0, 0.0, 0.0]);
    let pixel = |motion: [f32; 2]| [motion[0] * W as f32, motion[1] * H as f32];

    // Still water under a moving camera moves as its surface points do.
    let mut before = view;
    before.eye[0] -= 0.4;
    before.target[2] += 0.2;
    let mut scene = Scene::new(shelf, &[&body]);
    let mut solver = window(&scene, shelf);
    solver.step_fixed(0.02, 5);
    scene.feed(&solver);
    scene.shoot(&before);
    scene.set_tick(121);
    scene.feed(&solver);
    scene.shoot(&view);
    let motion = scene.motion(&view, &before);
    let mut checked = 0;
    for row in (4..H).step_by(8) {
        for x in (4..W).step_by(8) {
            let got = motion[(row * W + x) as usize];
            if got[3] < 0.5 {
                continue;
            }
            let (now, old) = (
                [(x as f32 + 0.5) / W as f32, (row as f32 + 0.5) / H as f32],
                before.uv(view.at_height(x, row, 0.0)),
            );
            let want = pixel([old[0] - now[0], old[1] - now[1]]);
            let got = pixel([got[0], got[1]]);
            let off = (got[0] - want[0]).hypot(got[1] - want[1]);
            assert!(off < 0.25, "pixel {x} {row}: motion {got:?}, want {want:?}");
            checked += 1;
        }
    }
    assert!(checked > 200, "only {checked} pixels have motion");

    // Flowing water under a held camera moves with its velocity. The step is the longest one that counts.
    let mut scene = Scene::new(shelf, &[&body]);
    let mut solver = window(&scene, shelf);
    solver.set_sea(None);
    solver.set_depths(|x, _| if x < 32 { 1.6 } else { 0.8 });
    solver.step_fixed(0.02, 40);
    scene.feed(&solver);
    scene.shoot(&view);
    let seconds = 6.0 * scene.clock().step_seconds as f32;
    solver.step_fixed(0.02, 5);
    scene.set_tick(126);
    scene.feed(&solver);
    scene.shoot(&view);
    let motion = scene.motion(&view, &view);
    let maps = scene.maps();
    let (mut checked, mut worst, mut at_worst) = (0, 0.0f32, String::new());
    for row in (4..H).step_by(8) {
        for x in (4..W).step_by(8) {
            let got = motion[(row * W + x) as usize];
            if got[3] < 0.5 {
                continue;
            }
            // The surface is up to half a meter off the level 0: two steps down the ray find it.
            let cell_of = |at: Vec3| bilinear(&maps.surface, 64, (at.x + 15.75) / 0.5, (at.z + 15.75) / 0.5);
            let mut at = view.at_height(x, row, 0.0);
            for _ in 0..3 {
                at = view.at_height(x, row, maps.window.datum + cell_of(at)[0]);
            }
            let [_, _, u, v] = cell_of(at);
            // Inside the strip the still sea shares the surface.
            if at.x.abs().max(at.z.abs()) > 12.0 || u.abs() < 0.3 {
                continue;
            }
            let old = view.uv(at - Vec3::new(u, 0.0, v) * seconds);
            let now = view.uv(at);
            let want = (old[0] - now[0]) * W as f32;
            let got = got[0] * W as f32;
            assert!(got * want > 0.0, "pixel {x} {row}: motion {got}, want {want}");
            let off = (got - want).abs() / want.abs().max(1.0);
            if off > worst {
                worst = off;
                at_worst = format!("pixel {x} {row} at {at}: motion {got}, want {want}, velocity {u} {v}");
            }
            checked += 1;
        }
    }
    println!("moving water: {checked} pixels, largest error {worst:.3}, {at_worst}");
    assert!(checked > 40, "only {checked} pixels flow");
    assert!(worst < 0.35, "motion along X is off by {worst}");
}

#[test]
fn drawing_creates_no_pipeline_during_play() {
    let body = sea();
    let mut scene = Scene::new(beach, &[&body]);
    // The renderer has drawn into its formats once, as after a loading screen.
    let mut view = View::new([-14.0, 6.0, -14.0], [0.0, 0.0, 1.0]);
    scene.shoot(&view);
    let mut solver = window(&scene, beach);
    scene.feed(&solver);
    let built = scene.water.shallow_draw_stats().expect("switched on").pipelines;
    assert!(built > 0, "switching on builds the pipelines");
    for step in 0..8u64 {
        solver.step_fixed(0.02, 1);
        scene.set_tick(121 + step);
        view.eye[0] += 2.0;
        let tier = [WaterTier::High, WaterTier::Low][(step % 2) as usize];
        scene.water.set_tier(tier);
        // A layer that reads the published surface may join at any time.
        scene.water.layer().set_publish_water_surface(step >= 4);
        scene.feed(&solver);
        scene.shoot(&view);
        let stats = scene.water.shallow_draw_stats().expect("drawn");
        assert!(stats.drawn_cells > 0);
        assert_eq!(stats.pipelines, built, "frame {step} built a pipeline");
    }
}

/// The two pictures differ where water stands on ground that the sea does not reach.
#[test]
fn a_pool_above_the_sea_is_drawn_and_dry_ground_is_not() {
    let body = lake();
    let view = View::new([0.0, 10.0, -2.0], [0.0, 0.5, 7.0]);
    let ground = Scene::new(beach, &[]).shoot(&view);
    let mut scene = Scene::new(beach, &[&body]);
    let mut solver = window(&scene, beach);
    solver.set_depths(|x, z| {
        if (24..40).contains(&x) && (44..52).contains(&z) {
            0.4
        } else {
            0.0
        }
    });
    scene.feed(&solver);
    let picture = scene.shoot(&view);
    let water = changed(&ground, &picture, 3);
    let seen = |x: f32, z: f32| {
        let [u, v] = view.uv(Vec3::new(x, beach(x, z), z));
        water[(v * H as f32) as usize * W as usize + (u * W as f32) as usize]
    };
    assert!(seen(0.0, 8.0) && seen(2.5, 7.5), "the pool shows");
    assert!(!seen(0.0, 3.5) && !seen(-7.0, 8.0), "dry sand stays dry");
}

/// With travel-time waves on, the shore field cuts the sea where the bed stands above the moving surface. A pool on
/// that ground has a waterline of its own.
#[test]
fn a_pool_shows_where_the_shore_field_is_dry() {
    let body = sea();
    let desc = ShoreBakeDesc {
        level: 0.0,
        min: [-32.0, -32.0],
        max: [32.0, 32.0],
        cell: 0.5,
        period: 6.0,
    };
    let field = Arc::new(ShoreField::bake(&desc, beach).expect("bake"));
    let view = View::new([0.0, 10.0, -2.0], [0.0, 0.5, 7.0]);
    let shoot = |depth: f32| {
        let mut scene = Scene::new(beach, &[&body]);
        scene.water.set_shores(&[Some(Arc::clone(&field))]);
        scene.water.set_shore_refraction(true);
        let mut solver = window(&scene, beach);
        solver.set_depths(|x, z| {
            if (24..40).contains(&x) && (44..52).contains(&z) {
                depth
            } else {
                0.0
            }
        });
        scene.feed(&solver);
        scene.shoot(&view)
    };
    let water = changed(&shoot(0.0), &shoot(0.4), 3);
    for (x, z) in [(0.0, 8.0), (2.5, 7.5)] {
        let [u, v] = view.uv(Vec3::new(x, beach(x, z), z));
        let pixel = (v * H as f32) as usize * W as usize + (u * W as f32) as usize;
        assert!(water[pixel], "the pool shows at ({x}, {z})");
    }
}

/// Prints the GPU time of a view that is all shore. It needs a real card; the times are not judged.
#[test]
#[ignore = "a measurement for a real card"]
fn full_screen_shore_gpu_time() {
    let body = sea();
    for size in [[1920u32, 1080u32], [2560, 1440]] {
        let mut view = View::new([0.0, 5.0, -14.0], [0.0, -1.0, 0.0]);
        view.size = size;
        let mut scene = Scene::new(beach, &[&body]);
        let mut solver = window_of(&scene, beach, 256);
        scene.shoot(&view);
        scene.water.set_gpu_timing(1);
        let (mut window_ms, mut water_ms) = (Vec::new(), Vec::new());
        for step in 0..40u64 {
            solver.step_fixed(0.016, 1);
            scene.set_tick(121 + step);
            scene.feed(&solver);
            scene.shoot(&view);
            let stats = scene.water.shallow_draw_stats().expect("drawn");
            window_ms.extend(stats.gpu_ms);
            water_ms.push(scene.water.stats().gpu_ms);
            if step == 39 {
                println!("{size:?}: {stats:?}");
            }
        }
        window_ms.sort_by(f32::total_cmp);
        println!(
            "{size:?}: maps and draw, median {:?} ms; all water {:?}",
            window_ms.get(window_ms.len() / 2),
            water_ms.last()
        );
    }
}

#[test]
fn clear_water_frame_is_bit_equal() {
    let view = View::new([0.0, 5.0, -6.0], [0.0, 0.0, 0.0]);
    let body = lake();
    let render = |enabled: bool, stir: bool, view: &View| {
        let mut scene = Scene::new(deep, &[&body]);
        let mut config = window(&scene, deep).config().clone();
        config.sediment.enabled = enabled;
        config.coupling.bodies = true;
        let mut solver = ShallowWaterGpu::new(&scene.device, config, [0.0; 2], &AnalyticBed::new(deep))
            .expect("shallow water");
        if stir {
            solver.set_discs(&[regia_terrain::shallow_water::ShallowDisc {
                center: [0.0; 2],
                radius: 6.0,
                bottom: -4.0,
                velocity: [1.5, 0.0],
            }]);
        }
        solver.step_fixed(0.02, 20);
        scene.feed(&solver);
        scene.water.set_underwater(true);
        let picture = scene.shoot(view);
        if enabled && stir {
            let maps = scene.maps();
            let water = solver.readback().expect("water");
            let sediment = solver.read_sediment().expect("read").expect("layer");
            let center = 32 * 64 + 32;
            let cell = sediment.cells()[center];
            let depth = water.cells[center][1];
            assert!(cell.offset < 0.0 && cell.suspended > 0.0);
            assert!((maps.surface[center][1] - (depth - cell.offset)).abs() < 1.0e-5);
            let load = solver.config().sediment.optical_load(cell.suspended, depth);
            assert!(
                (maps.detail[center][3] + load).abs() < 0.003,
                "half-float optical load"
            );
        }
        picture
    };
    assert!(
        render(false, false, &view) == render(true, false, &view),
        "clear water changed"
    );
    assert!(
        count(&changed(
            &render(false, true, &view),
            &render(true, true, &view),
            1
        )) > 100,
        "stirred sand must change the drawn water"
    );
    let below = View::new([0.0, -1.0, -2.0], [0.0, -4.0, 2.0]);
    assert!(
        render(false, false, &below) == render(true, false, &below),
        "clear fog changed"
    );
    assert!(
        count(&changed(
            &render(false, true, &below),
            &render(true, true, &below),
            1
        )) > 100,
        "the underwater column must respond to stirred sand"
    );
}

#[test]
fn enabling_sediment_warms_fog_before_the_camera_dives() {
    let body = lake();
    let mut scene = Scene::new(deep, &[&body]);
    scene.water.set_underwater(true);
    let mut solver = window(&scene, deep);
    scene.feed(&solver);
    scene.shoot(&View::new([0.0, 5.0, -6.0], [0.0; 3]));
    let mut config = solver.config().clone();
    config.sediment.enabled = true;
    assert!(solver.retune(&config).expect("enable over running water"));
    scene.feed(&solver);
    let built = scene.water.shallow_draw_stats().expect("window").pipelines;

    let below = View::new([0.0, -1.0, -2.0], [0.0, -4.0, 2.0]);
    scene.shoot(&below);
    assert!(scene.water.stats().underwater);
    assert_eq!(
        scene.water.shallow_draw_stats().expect("underwater").pipelines,
        built,
        "diving compiled a pipeline after enabling sediment"
    );
}
