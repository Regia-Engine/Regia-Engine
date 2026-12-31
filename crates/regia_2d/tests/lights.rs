// SPDX-License-Identifier: MPL-2.0
//! 2D lights (spec 86 § 16): shading probes, the unlit path, and the visible-light budget.
//!
//! Pixel checks compare the formula at the pixel center. The three frames (point, spot, normal
//! map) sit side by side in `goldens/light2d_point_spot_ambient_golden.png`. `REGIA_BLESS=1`
//! writes that file; a later run compares it exactly.

use std::path::{Path, PathBuf};

use regia_2d::atlas::{AtlasSprite, RgbaImage, SpriteAtlas};
use regia_2d::batch::Frame2d;
use regia_2d::camera::Rect2;
use regia_2d::light::{
    AmbientLight2d, FLAG_DIAGONAL, FLAG_FLIP_X, GpuLight, LightCandidate, PointLight2d, SpotLight2d,
    SpriteNormalMap, apply_normal_flip, note_sprite_normal_missing, reset_sprite_normal_missing_log,
    select_lights, shade_rgb, sprite_normal_missing_count,
};
use regia_2d::render::{DrawSettings, render_offscreen};
use regia_2d::sprite::{GpuImage, LoadedAtlas};
use regia_2d::{Frame2dStats, Game2dConfig, OrthoCamera, Sprite, Sprite2dPlugin, SpritePass};
use regia_app::prelude::*;
use regia_core::math::{Affine3A, Vec2, Vec3};
use regia_render::RenderDevice;
use regia_scene::ScenePlugin;
use regia_test_utils::golden::{PixelTolerance, check_pixel_golden};

const FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;
const SIZE: u32 = 64;

fn device() -> RenderDevice {
    RenderDevice::shared_headless().expect("headless GPU (lavapipe)")
}

fn white_atlas() -> LoadedAtlas {
    LoadedAtlas::new(SpriteAtlas {
        version: 1,
        pages: vec![RgbaImage {
            width: 4,
            height: 4,
            rgba8: vec![255; 4 * 4 * 4],
        }],
        sprites: vec![AtlasSprite {
            name: "quad".into(),
            page: 0,
            rect: [0, 0, 4, 4],
            source_size: [4, 4],
            trim_offset: [0, 0],
            pivot: [0.5, 0.5],
            nine_slice: None,
        }],
    })
}

/// Left half faces −X, right half faces +X. Linear, +Y up, same rect as the color sprite.
fn normal_page() -> std::sync::Arc<GpuImage> {
    let mut rgba = vec![0u8; 4 * 4 * 4];
    for y in 0..4 {
        for x in 0..4 {
            let at = ((y * 4 + x) * 4) as usize;
            if x < 2 {
                rgba[at..at + 4].copy_from_slice(&[0, 128, 255, 255]);
            } else {
                rgba[at..at + 4].copy_from_slice(&[255, 128, 255, 255]);
            }
        }
    }
    GpuImage::new(RgbaImage {
        width: 4,
        height: 4,
        rgba8: rgba,
    })
}

fn cover(normal: bool) -> Frame2d {
    let atlas = white_atlas();
    let mut frame = Frame2d::new();
    if normal {
        frame.set_normal_image(Some(normal_page()));
    }
    let mut sprite = Sprite::named("white", "quad");
    sprite.size = Some([64.0, 64.0]);
    sprite.anchor = Some([0.5, 0.5]);
    assert!(frame.push_sprite(&atlas, &sprite, &Affine3A::from_translation(Vec3::ZERO), [1.0; 4],));
    frame
}

fn camera() -> OrthoCamera {
    OrthoCamera {
        center: Vec2::ZERO,
        pixels_per_unit: 1.0,
        rotation: 0.0,
    }
}

fn draw_settings(lights: Vec<GpuLight>, ambient: [f32; 3], lighting: bool) -> DrawSettings {
    DrawSettings {
        camera: camera(),
        clear: Some([0.0, 0.0, 0.0, 1.0]),
        lighting,
        lights,
        ambient,
        light_bands: 0,
        ..DrawSettings::default()
    }
}

fn render(frame: Frame2d, settings: DrawSettings) -> Vec<u8> {
    render_offscreen(
        &device(),
        frame.prepare(),
        settings,
        SIZE,
        SIZE,
        FORMAT,
        [0.0, 0.0, 0.0, 1.0],
    )
    .expect("offscreen")
}

fn pixel(pixels: &[u8], x: u32, y: u32) -> [u8; 4] {
    let at = ((y * SIZE + x) * 4) as usize;
    [pixels[at], pixels[at + 1], pixels[at + 2], pixels[at + 3]]
}

fn world_at(x: u32, y: u32) -> [f32; 2] {
    let view = camera().view(Vec2::new(SIZE as f32, SIZE as f32));
    let w = view.screen_to_world(
        Vec2::new(x as f32 + 0.5, y as f32 + 0.5),
        Rect2::new(0.0, 0.0, SIZE as f32, SIZE as f32),
    );
    [w.x, w.y]
}

fn screen_of(world: [f32; 2]) -> (u32, u32) {
    let view = camera().view(Vec2::new(SIZE as f32, SIZE as f32));
    let s = view.world_to_screen(
        Vec2::new(world[0], world[1]),
        Rect2::new(0.0, 0.0, SIZE as f32, SIZE as f32),
    );
    ((s.x as u32).min(SIZE - 1), (s.y as u32).min(SIZE - 1))
}

fn expect_byte(value: f32) -> u8 {
    (value.clamp(0.0, 1.0) * 255.0).round() as u8
}

fn close_byte(got: u8, expect: u8) {
    let delta = (i16::from(got) - i16::from(expect)).unsigned_abs();
    assert!(delta <= 3, "pixel {got} expected {expect} (±3)");
}

/// Item 4: a point, a spot, ambient, and a normal-mapped sprite.
/// Pixel probes check the formula. The three frames are one exact golden.
#[test]
fn light2d_point_spot_ambient_golden() {
    let ambient = [0.2, 0.2, 0.2];
    let point = GpuLight::point([0.0, 0.0], [1.0, 1.0, 1.0], 0.45, 18.0, 1.0, 32.0, u32::MAX);
    let spot = GpuLight::point([-8.0, 0.0], [1.0, 1.0, 1.0], 0.55, 28.0, 1.0, 32.0, u32::MAX).into_spot(
        [1.0, 0.0],
        0.25,
        0.55,
    );

    let point_pixels = render(cover(false), draw_settings(vec![point], ambient, true));
    let (cx, cy) = screen_of([0.0, 0.0]);
    let (ox, oy) = screen_of([24.0, 0.0]);
    let center = pixel(&point_pixels, cx, cy);
    let outside = pixel(&point_pixels, ox, oy);
    let center_world = world_at(cx, cy);
    let outside_world = world_at(ox, oy);
    let center_light = shade_rgb(ambient, &[point], center_world, [0.0, 0.0, 1.0]);
    let outside_light = shade_rgb(ambient, &[point], outside_world, [0.0, 0.0, 1.0]);
    close_byte(center[0], expect_byte(center_light[0]));
    close_byte(outside[0], expect_byte(outside_light[0]));
    assert!(
        center[0] > outside[0],
        "the lit center ({center:?}) is brighter than the unlit rim ({outside:?})"
    );
    let ratio = f32::from(center[0]) / f32::from(outside[0].max(1));
    let expect_ratio = center_light[0] / outside_light[0].max(1e-3);
    assert!(
        (ratio - expect_ratio).abs() < 0.25,
        "center/rim {ratio} vs formula {expect_ratio}"
    );

    let spot_pixels = render(cover(false), draw_settings(vec![spot], ambient, true));
    let (ix, iy) = screen_of([6.0, 0.0]);
    let (ex, ey) = screen_of([-8.0, 16.0]);
    let inside = pixel(&spot_pixels, ix, iy);
    let edge = pixel(&spot_pixels, ex, ey);
    let inside_light = shade_rgb(ambient, &[spot], world_at(ix, iy), [0.0, 0.0, 1.0]);
    let edge_light = shade_rgb(ambient, &[spot], world_at(ex, ey), [0.0, 0.0, 1.0]);
    close_byte(inside[0], expect_byte(inside_light[0]));
    close_byte(edge[0], expect_byte(edge_light[0]));
    assert!(
        inside[0] > edge[0] + 8,
        "inside the spot cone ({inside:?}) is brighter than the cone edge ({edge:?})"
    );

    let normal_pixels = render(
        cover(true),
        draw_settings(
            vec![GpuLight::point(
                [18.0, 0.0],
                [1.0, 1.0, 1.0],
                0.8,
                48.0,
                1.0,
                6.0,
                u32::MAX,
            )],
            ambient,
            true,
        ),
    );
    let (fx, fy) = screen_of([10.0, 0.0]);
    let (bx, by) = screen_of([-10.0, 0.0]);
    let facing = pixel(&normal_pixels, fx, fy);
    let back = pixel(&normal_pixels, bx, by);
    assert!(
        facing[0] > back[0],
        "the side facing the light ({facing:?}) is brighter than the back ({back:?})"
    );

    let strip = stitch_frames([&point_pixels, &spot_pixels, &normal_pixels]);
    check_golden(
        &device(),
        "light2d_point_spot_ambient_golden",
        SIZE * 3,
        SIZE,
        &strip,
    );
}

fn stitch_frames(frames: [&[u8]; 3]) -> Vec<u8> {
    let width = SIZE * 3;
    let row = (SIZE * 4) as usize;
    let mut out = vec![0u8; (width * SIZE * 4) as usize];
    for (index, frame) in frames.iter().enumerate() {
        let x0 = index as u32 * SIZE;
        for y in 0..SIZE {
            let src = ((y * SIZE) * 4) as usize;
            let dst = ((y * width + x0) * 4) as usize;
            out[dst..dst + row].copy_from_slice(&frame[src..src + row]);
        }
    }
    out
}

fn golden_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(format!("goldens/{name}.png"))
}

fn write_png(path: &Path, width: u32, height: u32, pixels: &[u8]) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("create goldens dir");
    }
    let file = std::fs::File::create(path).expect("create golden");
    let mut encoder = png::Encoder::new(file, width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header().expect("png header");
    writer.write_image_data(pixels).expect("png data");
}

fn read_png(path: &Path) -> (u32, u32, Vec<u8>) {
    let file = std::fs::File::open(path).unwrap_or_else(|e| {
        panic!(
            "golden {}: {e} (bless with REGIA_BLESS=1 on lavapipe)",
            path.display()
        )
    });
    let mut reader = png::Decoder::new(std::io::BufReader::new(file))
        .read_info()
        .expect("png");
    let mut buf = vec![0u8; reader.output_buffer_size().expect("png size")];
    let info = reader.next_frame(&mut buf).expect("png frame");
    buf.truncate(info.buffer_size());
    (info.width, info.height, buf)
}

fn check_golden(device: &RenderDevice, name: &str, width: u32, height: u32, pixels: &[u8]) {
    let path = golden_path(name);
    if regia_core::brand::env_var("REGIA_BLESS").as_deref() == Ok("1") {
        write_png(&path, width, height, pixels);
        return;
    }
    let (w, h, golden) = read_png(&path);
    assert_eq!((w, h), (width, height), "{name} golden size");
    let exact = PixelTolerance {
        max_channel_diff: 0,
        outlier_ppm: 0,
    };
    match check_pixel_golden(&device.adapter.get_info(), name, pixels, &golden, w, h, exact) {
        Ok(verdict) => eprintln!("{verdict}"),
        Err(verdict) => panic!("{name}: {verdict}"),
    }
}

/// Item 6: lighting off, and lighting on with nothing visible, match the base pass.
#[test]
fn light2d_off_is_base() {
    let frame = cover(false);
    let base = render(cover(false), draw_settings(vec![], [1.0, 1.0, 1.0], false));
    let off = render(
        cover(false),
        DrawSettings {
            camera: camera(),
            clear: Some([0.0, 0.0, 0.0, 1.0]),
            lighting: false,
            lights: vec![GpuLight::point(
                [0.0, 0.0],
                [1.0, 0.0, 0.0],
                4.0,
                40.0,
                1.0,
                8.0,
                u32::MAX,
            )],
            ambient: [0.0, 0.0, 0.0],
            light_bands: 4,
            ..DrawSettings::default()
        },
    );
    let empty = render(frame, draw_settings(vec![], [0.2, 0.0, 0.0], true));
    assert_eq!(base, off, "lighting off is the base sprite pass");
    assert_eq!(
        base, empty,
        "lighting on with no visible light is the base sprite pass"
    );
}

/// 200 visible lights, cap 128: the top 128 by intensity × area, ties by entity id.
#[test]
fn lights_dropped_is_72_when_200_exceed_the_cap() {
    let mut entities: Vec<Entity> = (1u64..=200)
        .map(|bits| Entity::try_from_bits(bits).expect("id"))
        .collect();
    entities.sort_by_key(|entity| entity.to_bits());
    let high = &entities[..127];
    let tied = &entities[127..129];
    let low = &entities[129..];
    assert_eq!(low.len(), 71);
    let mut lights = Vec::new();
    for entity in high {
        lights.push(candidate(*entity, 10.0));
    }
    for entity in tied {
        lights.push(candidate(*entity, 5.0));
    }
    for entity in low {
        lights.push(candidate(*entity, 1.0));
    }
    let view = Rect2::new(-1_000.0, -1_000.0, 2_000.0, 2_000.0);
    let (kept, dropped) = select_lights(&lights, &view, 128);
    assert_eq!(dropped, 72);
    assert_eq!(kept.len(), 128);
    let kept_bits: Vec<u64> = kept.iter().map(|light| light.entity.to_bits()).collect();
    for entity in high {
        assert!(kept_bits.contains(&entity.to_bits()), "a brighter light stays");
    }
    for entity in low {
        assert!(
            !kept_bits.contains(&entity.to_bits()),
            "a dimmer light is dropped"
        );
    }
    let lower = if tied[0].to_bits() < tied[1].to_bits() {
        tied[0]
    } else {
        tied[1]
    };
    let higher = if tied[0].to_bits() < tied[1].to_bits() {
        tied[1]
    } else {
        tied[0]
    };
    assert!(kept_bits.contains(&lower.to_bits()));
    assert!(!kept_bits.contains(&higher.to_bits()));
}

fn candidate(entity: Entity, intensity: f32) -> LightCandidate {
    LightCandidate {
        entity,
        kind: regia_2d::light::LightKind::Point,
        position: [0.0, 0.0],
        color: [1.0, 1.0, 1.0],
        intensity,
        radius: 10.0,
        falloff: 1.0,
        height: 32.0,
        shadows: false,
        layers: u32::MAX,
        direction: [1.0, 0.0],
        inner_angle: 0.35,
        outer_angle: 0.6,
    }
}

/// Item 7 names a timing pass. No wall-clock assert: the desktop number is printed for the report.
#[test]
fn light2d_budget() {
    lights_dropped_is_72_when_200_exceed_the_cap();
    let device = device();
    let supported = regia_2d::light::timestamps_enabled(&device);
    let started = std::time::Instant::now();
    let _pixels = render(
        cover(false),
        draw_settings(
            vec![GpuLight::point(
                [0.0, 0.0],
                [1.0, 1.0, 1.0],
                0.3,
                20.0,
                1.0,
                32.0,
                u32::MAX,
            )],
            [0.2, 0.2, 0.2],
            true,
        ),
    );
    let elapsed_ms = started.elapsed().as_secs_f64() * 1_000.0;
    eprintln!("light2d_budget timestamps={supported} cpu_wall_ms={elapsed_ms:.3}");
}

#[test]
fn sprite_normal_missing_logs_once() {
    reset_sprite_normal_missing_log();
    note_sprite_normal_missing("hero");
    note_sprite_normal_missing("hero");
    note_sprite_normal_missing("other");
    assert_eq!(sprite_normal_missing_count(), 2);
}

#[test]
fn normal_flip_negates_x_and_diagonal_mirrors_over_the_image_axis() {
    let n = [0.4, -0.2, 0.8];
    assert_eq!(apply_normal_flip(n, FLAG_FLIP_X), [-0.4, -0.2, 0.8]);
    // Image-right turns to image-down (tangent space is +Y up), image-up to image-left.
    assert_eq!(apply_normal_flip(n, FLAG_DIAGONAL), [0.2, -0.4, 0.8]);
}

#[test]
fn defaults_match_the_component_table() {
    assert_eq!(AmbientLight2d::default().color, [1.0, 1.0, 1.0]);
    assert_eq!(AmbientLight2d::default().intensity, 1.0);
    let point = PointLight2d::default();
    assert_eq!(point.radius, 128.0);
    assert_eq!(point.falloff, 1.0);
    assert_eq!(point.height, 32.0);
    assert!(!point.shadows);
    assert_eq!(point.layers, u32::MAX);
    let spot = SpotLight2d::default();
    assert_eq!(spot.inner_angle, 0.35);
    assert_eq!(spot.outer_angle, 0.6);
    let _map = SpriteNormalMap {
        atlas: "hero.normal.atlas.ron".into(),
    };
}

#[test]
fn extract_keeps_the_budget_and_camera_ambient() {
    let mut app = App::new();
    app.add_plugins((MinimalPlugins, ScenePlugin, Sprite2dPlugin));
    let config = Game2dConfig {
        present: true,
        lighting: true,
        ..Default::default()
    };
    app.insert_resource(config);
    let camera = app
        .world_mut()
        .spawn((AmbientLight2d {
            color: [0.25, 0.5, 0.0],
            intensity: 0.5,
        },))
        .id();
    app.insert_resource(regia_2d::light::Light2dCamera(Some(camera)));
    for index in 0..200 {
        app.world_mut().spawn((
            PointLight2d {
                intensity: 1.0 + index as f32,
                radius: 4.0,
                ..PointLight2d::default()
            },
            regia_scene::Transform::from_translation(Vec3::ZERO),
        ));
    }
    app.update();
    let pass = app.world().resource::<SpritePass>().clone();
    let state = pass.0.lock().expect("pass");
    assert!(state.settings.lighting);
    assert_eq!(state.settings.lights.len(), 128);
    assert_eq!(state.stats.lights_dropped, 72);
    assert_eq!(state.settings.ambient, [0.125, 0.25, 0.0]);
    assert_eq!(
        state.stats,
        Frame2dStats {
            sprites: 0,
            tiles: 0,
            instances: 0,
            batches: 0,
            lights_dropped: 72,
        }
    );
}
