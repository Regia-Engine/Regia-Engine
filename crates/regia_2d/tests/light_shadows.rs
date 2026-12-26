// SPDX-License-Identifier: MPL-2.0
//! 2D light shadows (spec 86 § 16.3, § 21 item 5): tile occlusion chunks, `Occluder2d` polygons,
//! `self_lit`, `layers`, static-scene zero rebuilds, and `R32Float` format fallback.

use regia_2d::atlas::{AtlasSprite, RgbaImage, SpriteAtlas};
use regia_2d::camera::{PixelPerfect, Rect2};
use regia_2d::light::{AmbientLight2d, GpuLight, Occluder2d, PointLight2d, SpotLight2d, shade_rgb};
use regia_2d::light_shadow::{MAX_OCCLUDER_POINTS, OccluderCache, choose_shadow_format};
use regia_2d::render::render_offscreen;
use regia_2d::tile_data::{CASTS_SHADOWS_KEY, TileShapeKind, set_tile_polygons};
use regia_2d::tilemap::{
    COOKED_TILEMAP_VERSION, CookedTileMap, MapLayer, Orientation, PropertyValue, TILEMAP_FORMAT_VERSION,
    TileDef, TileLayer, TileMapAsset, TilesetDef,
};
use regia_2d::{
    Game2dConfig, OrthoCamera, SortLayer2d, Sprite, Sprite2dPlugin, SpriteAssets, SpritePass, TileMap, View2d,
};
use regia_app::prelude::*;
use regia_core::math::{Vec2, Vec3};
use regia_render::RenderDevice;
use regia_scene::{ScenePlugin, Transform};

const FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;
const SIZE: u32 = 128;

fn device() -> RenderDevice {
    RenderDevice::shared_headless().expect("headless GPU (lavapipe)")
}

fn white_atlas() -> SpriteAtlas {
    SpriteAtlas {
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
    }
}

/// 32x32 map (2x2 chunks of 16x16 cells), 4x4 px per tile => 128x128 world units.
/// Tile local 0 (gid 1): white floor, no occlusion.
/// Tile local 1 (gid 2): white wall with full-cell `regia.occlusion_polygons`.
fn walled_map(wall_cells: &[(u32, u32)], casts_shadows: bool) -> CookedTileMap {
    let mut wall_def = TileDef {
        id: 1,
        ..Default::default()
    };
    set_tile_polygons(
        &mut wall_def,
        TileShapeKind::Occlusion,
        &[vec![[0.0, 0.0], [4.0, 0.0], [4.0, 4.0], [0.0, 4.0]]],
    )
    .expect("valid occlusion polygon");

    let width = 32u32;
    let height = 32u32;
    let floor_data = vec![1u32; (width * height) as usize];
    let mut wall_data = vec![0u32; (width * height) as usize];
    for &(x, y) in wall_cells {
        wall_data[(y * width + x) as usize] = 2;
    }
    let mut wall_props = std::collections::BTreeMap::new();
    if !casts_shadows {
        wall_props.insert(CASTS_SHADOWS_KEY.into(), PropertyValue::Bool(false));
    }

    CookedTileMap {
        version: COOKED_TILEMAP_VERSION,
        map: TileMapAsset {
            version: TILEMAP_FORMAT_VERSION,
            orientation: Orientation::Orthogonal,
            width,
            height,
            tile_width: 4,
            tile_height: 4,
            background: None,
            tilesets: vec![TilesetDef {
                name: "tiles".into(),
                first_gid: 1,
                image: "tiles.png".into(),
                image_width: 8,
                image_height: 4,
                tile_width: 4,
                tile_height: 4,
                columns: 2,
                tile_count: 2,
                spacing: 0,
                margin: 0,
                tiles: vec![wall_def],
                properties: Default::default(),
            }],
            layers: vec![
                MapLayer::Tiles(TileLayer {
                    name: "floor".into(),
                    visible: true,
                    opacity: 1.0,
                    offset: [0.0, 0.0],
                    data: floor_data,
                    properties: Default::default(),
                }),
                MapLayer::Tiles(TileLayer {
                    name: "walls".into(),
                    visible: true,
                    opacity: 1.0,
                    offset: [0.0, 0.0],
                    data: wall_data,
                    properties: wall_props,
                }),
            ],
            properties: Default::default(),
        },
        images: vec![RgbaImage {
            width: 8,
            height: 4,
            rgba8: vec![255; 8 * 4 * 4],
        }],
    }
}

fn render_app(app: &mut App) -> Vec<u8> {
    app.update();
    let pass = app.world().resource::<SpritePass>().clone();
    let (frame, settings) = {
        let state = pass.0.lock().expect("pass");
        (state.prepared.clone(), state.settings.clone())
    };
    render_offscreen(
        &device(),
        frame,
        settings,
        SIZE,
        SIZE,
        FORMAT,
        [0.0, 0.0, 0.0, 1.0],
    )
    .expect("offscreen")
}

fn probe_world(pixels: &[u8], camera: OrthoCamera, world: [f32; 2]) -> [u8; 4] {
    let view = camera.view(Vec2::new(SIZE as f32, SIZE as f32));
    let s = view.world_to_screen(
        Vec2::new(world[0], world[1]),
        Rect2::new(0.0, 0.0, SIZE as f32, SIZE as f32),
    );
    let x = (s.x as u32).min(SIZE - 1);
    let y = (s.y as u32).min(SIZE - 1);
    let at = ((y * SIZE + x) * 4) as usize;
    [pixels[at], pixels[at + 1], pixels[at + 2], pixels[at + 3]]
}

fn lit_sprite_app(sort_layers: Vec<String>) -> (App, OrthoCamera) {
    let mut app = App::new();
    app.add_plugins((MinimalPlugins, ScenePlugin, Sprite2dPlugin));
    app.insert_resource(Game2dConfig {
        present: true,
        lighting: true,
        sort_layers,
        ..Default::default()
    });
    let camera = OrthoCamera {
        center: Vec2::ZERO,
        pixels_per_unit: 1.0,
        rotation: 0.0,
    };
    app.insert_resource(View2d {
        camera,
        pixel_perfect: None,
        snap: false,
        clear: Some([0.0, 0.0, 0.0, 1.0]),
    });
    app.insert_resource(AmbientLight2d {
        color: [0.1, 0.1, 0.1],
        intensity: 1.0,
    });
    app.world_mut()
        .resource_mut::<SpriteAssets>()
        .insert_atlas("white", white_atlas());
    (app, camera)
}

/// Spec 86 § 21 item 5: a map with `regia.occlusion_polygons` shadows pixels behind a wall;
/// removing the wall tile rebuilds exactly one chunk and moves the shadow so the probe is lit.
#[test]
fn light2d_tile_occlusion_shadows() {
    let mut app = App::new();
    app.add_plugins((MinimalPlugins, ScenePlugin, Sprite2dPlugin));
    app.insert_resource(Game2dConfig {
        present: true,
        lighting: true,
        ..Default::default()
    });
    let camera = OrthoCamera {
        center: Vec2::new(64.0, 64.0),
        pixels_per_unit: 1.0,
        rotation: 0.0,
    };
    app.insert_resource(View2d {
        camera,
        pixel_perfect: None,
        snap: false,
        clear: Some([0.0, 0.0, 0.0, 1.0]),
    });
    app.insert_resource(AmbientLight2d {
        color: [0.1, 0.1, 0.1],
        intensity: 1.0,
    });

    // Vertical wall inside chunk [1, 0] only: x = 18 (world x in [72, 76]),
    // rows y = 12..=15 (all < 16, world y in [64, 80]).
    let wall_cells = vec![(18, 12), (18, 13), (18, 14), (18, 15)];
    app.world_mut()
        .resource_mut::<SpriteAssets>()
        .insert_tilemap("dungeon", walled_map(&wall_cells, true));
    app.world_mut()
        .spawn((TileMap::new("dungeon"), Transform::from_translation(Vec3::ZERO)));
    app.world_mut().spawn((
        PointLight2d {
            color: [1.0, 1.0, 1.0],
            intensity: 1.0,
            radius: 60.0,
            falloff: 0.5,
            height: 16.0,
            shadows: true,
            layers: u32::MAX,
        },
        Transform::from_translation(Vec3::new(56.0, 72.0, 0.0)),
    ));

    let pixels = render_app(&mut app);
    let front = probe_world(&pixels, camera, [66.0, 72.0]);
    let behind = probe_world(&pixels, camera, [86.0, 72.0]);

    assert!(
        front[0] > 120,
        "pixel in front of wall should be brightly lit, got {front:?}"
    );
    assert!(
        behind[0] <= 35,
        "pixel behind wall should be shadowed to ambient (~26), got {behind:?}"
    );

    let rebuilds_before = app.world().resource::<OccluderCache>().rebuild_count();
    assert_eq!(rebuilds_before, 4, "32x32 map has 4 initial 16x16 chunks");

    // Remove the center wall cells inside chunk [1, 0]: exactly one chunk rebuilds.
    {
        let mut assets = app.world_mut().resource_mut::<SpriteAssets>();
        let map = assets.tilemap_mut("dungeon").expect("map");
        assert!(map.set_tile(1, 18, 13, 0));
        assert!(map.set_tile(1, 18, 14, 0));
    }
    app.world_mut()
        .resource_mut::<OccluderCache>()
        .mark_cells_dirty("dungeon", [(18, 13), (18, 14)]);

    let after = render_app(&mut app);
    let cache = app.world().resource::<OccluderCache>();
    assert_eq!(
        cache.rebuild_count() - rebuilds_before,
        1,
        "editing cells in one 16x16 chunk rebuilds exactly one chunk"
    );
    assert_eq!(cache.last_frame_rebuilds(), 1);

    let behind_after = probe_world(&after, camera, [86.0, 72.0]);
    assert!(
        behind_after[0] > 80,
        "pixel behind removed wall should now be lit, got {behind_after:?}"
    );
}

/// Static scene rebuilds 0 chunks over 100 frames.
#[test]
fn static_scene_rebuilds_zero_chunks_over_100_frames() {
    let mut app = App::new();
    app.add_plugins((MinimalPlugins, ScenePlugin, Sprite2dPlugin));
    app.insert_resource(Game2dConfig {
        present: true,
        lighting: true,
        ..Default::default()
    });
    app.world_mut()
        .resource_mut::<SpriteAssets>()
        .insert_tilemap("static_map", walled_map(&[(2, 2), (20, 20)], true));
    app.world_mut().spawn((
        TileMap::new("static_map"),
        Transform::from_translation(Vec3::ZERO),
    ));
    app.world_mut().spawn((
        PointLight2d {
            shadows: true,
            ..PointLight2d::default()
        },
        Transform::from_translation(Vec3::new(32.0, 32.0, 0.0)),
    ));

    // Warm-up frame builds initial chunks.
    app.update();
    let after_load = app.world().resource::<OccluderCache>().rebuild_count();
    assert_eq!(after_load, 4);

    for frame in 0..100 {
        app.update();
        let cache = app.world().resource::<OccluderCache>();
        assert_eq!(
            cache.last_frame_rebuilds(),
            0,
            "frame {frame} unexpectedly rebuilt chunks"
        );
    }
    assert_eq!(
        app.world().resource::<OccluderCache>().rebuild_count(),
        after_load,
        "static scene must rebuild 0 chunks across 100 frames"
    );
}

/// `self_lit` pixels inside a closed `Occluder2d` polygon remain lit while pixels behind it are
/// shadowed; with `self_lit = false` pixels inside the polygon are shadowed too.
#[test]
fn occluder_self_lit_keeps_interior_lit_and_shadows_behind() {
    let run = |self_lit: bool| {
        let (mut app, camera) = lit_sprite_app(Vec::new());
        let mut sprite = Sprite::named("white", "quad");
        sprite.size = Some([128.0, 128.0]);
        sprite.anchor = Some([0.5, 0.5]);
        app.world_mut()
            .spawn((sprite, Transform::from_translation(Vec3::ZERO)));
        app.world_mut().spawn((
            PointLight2d {
                color: [1.0, 1.0, 1.0],
                intensity: 1.0,
                radius: 60.0,
                falloff: 0.5,
                height: 12.0,
                shadows: true,
                layers: u32::MAX,
            },
            Transform::from_translation(Vec3::new(-20.0, 0.0, 0.0)),
        ));
        // Square occluder in x in [0, 16], y in [-12, 12].
        app.world_mut().spawn((
            Occluder2d {
                polygon: vec![[0.0, -12.0], [16.0, -12.0], [16.0, 12.0], [0.0, 12.0]],
                closed: true,
                self_lit,
                layers: u32::MAX,
            },
            Transform::from_translation(Vec3::ZERO),
        ));
        let pixels = render_app(&mut app);
        (
            probe_world(&pixels, camera, [-8.0, 0.0]),
            probe_world(&pixels, camera, [8.0, 0.0]),
            probe_world(&pixels, camera, [28.0, 0.0]),
        )
    };

    let (front_lit, inside_lit, behind_lit) = run(true);
    assert!(front_lit[0] > 120, "in front of self_lit wall: {front_lit:?}");
    assert!(
        inside_lit[0] > 80,
        "inside self_lit=true polygon must stay lit: {inside_lit:?}"
    );
    assert!(
        behind_lit[0] <= 35,
        "behind self_lit=true polygon must be shadowed: {behind_lit:?}"
    );

    let (front_dark, inside_dark, behind_dark) = run(false);
    assert!(
        front_dark[0] > 120,
        "in front of self_lit=false wall: {front_dark:?}"
    );
    assert!(
        inside_dark[0] <= 35,
        "inside self_lit=false polygon must be shadowed: {inside_dark:?}"
    );
    assert!(
        behind_dark[0] <= 35,
        "behind self_lit=false polygon must be shadowed: {behind_dark:?}"
    );
}

/// `Occluder2d::layers` restricts which lights an occluder shadows.
#[test]
fn occluder_layers_mask_is_respected() {
    let run = |occluder_layers: u32| {
        let (mut app, camera) = lit_sprite_app(vec!["ground".into(), "walls".into()]);
        let mut sprite = Sprite::named("white", "quad");
        sprite.size = Some([128.0, 128.0]);
        sprite.anchor = Some([0.5, 0.5]);
        app.world_mut().spawn((
            sprite,
            SortLayer2d {
                layer: "ground".into(),
                order: 0,
            },
            Transform::from_translation(Vec3::ZERO),
        ));
        // Light only affects layer 0 ("ground").
        app.world_mut().spawn((
            PointLight2d {
                color: [1.0, 1.0, 1.0],
                intensity: 1.0,
                radius: 60.0,
                falloff: 0.5,
                height: 12.0,
                shadows: true,
                layers: 1 << 0,
            },
            Transform::from_translation(Vec3::new(-20.0, 0.0, 0.0)),
        ));
        app.world_mut().spawn((
            Occluder2d {
                polygon: vec![[0.0, -14.0], [10.0, -14.0], [10.0, 14.0], [0.0, 14.0]],
                closed: true,
                self_lit: true,
                layers: occluder_layers,
            },
            Transform::from_translation(Vec3::ZERO),
        ));
        let pixels = render_app(&mut app);
        probe_world(&pixels, camera, [24.0, 0.0])
    };

    // Occluder only on layer 1 does not block a light affecting layer 0: probe matches unshadowed formula.
    let unblocked = run(1 << 1);
    let expected = shade_rgb(
        [0.1, 0.1, 0.1],
        &[GpuLight::point(
            [-20.0, 0.0],
            [1.0, 1.0, 1.0],
            1.0,
            60.0,
            0.5,
            12.0,
            1 << 0,
        )],
        [24.0, 0.0],
        [0.0, 0.0, 1.0],
    );
    let expected_byte = (expected[0].clamp(0.0, 1.0) * 255.0).round() as u8;
    let delta = (i16::from(unblocked[0]) - i16::from(expected_byte)).unsigned_abs();
    assert!(
        delta <= 3,
        "occluder on layer 1 must not shadow layer-0 light: got {unblocked:?}, expected ~{expected_byte}"
    );
    // Occluder on layer 0 blocks the layer-0 light down to ambient (~26).
    let blocked = run(1 << 0);
    assert!(
        blocked[0] <= 35,
        "occluder on layer 0 must shadow layer-0 light: {blocked:?}"
    );
    assert!(
        unblocked[0] >= blocked[0] + 20,
        "unblocked ({unblocked:?}) must be brighter than blocked ({blocked:?})"
    );
}

/// A tile layer with `regia.casts_shadows = false` casts no shadow.
#[test]
fn tile_layer_casts_shadows_false_does_not_shadow() {
    let mut app = App::new();
    app.add_plugins((MinimalPlugins, ScenePlugin, Sprite2dPlugin));
    app.insert_resource(Game2dConfig {
        present: true,
        lighting: true,
        ..Default::default()
    });
    let camera = OrthoCamera {
        center: Vec2::new(64.0, 64.0),
        pixels_per_unit: 1.0,
        rotation: 0.0,
    };
    app.insert_resource(View2d {
        camera,
        pixel_perfect: None,
        snap: false,
        clear: Some([0.0, 0.0, 0.0, 1.0]),
    });
    app.insert_resource(AmbientLight2d {
        color: [0.1, 0.1, 0.1],
        intensity: 1.0,
    });
    let wall_cells = vec![(18, 12), (18, 13), (18, 14), (18, 15)];
    app.world_mut()
        .resource_mut::<SpriteAssets>()
        .insert_tilemap("decor", walled_map(&wall_cells, false));
    app.world_mut()
        .spawn((TileMap::new("decor"), Transform::from_translation(Vec3::ZERO)));
    app.world_mut().spawn((
        PointLight2d {
            color: [1.0, 1.0, 1.0],
            intensity: 1.0,
            radius: 60.0,
            falloff: 0.5,
            height: 16.0,
            shadows: true,
            layers: u32::MAX,
        },
        Transform::from_translation(Vec3::new(56.0, 72.0, 0.0)),
    ));

    let pixels = render_app(&mut app);
    let behind = probe_world(&pixels, camera, [86.0, 72.0]);
    assert!(
        behind[0] > 80,
        "regia.casts_shadows=false layer must not shadow: {behind:?}"
    );
}

/// Spot lights with `shadows: true` cast hard shadows from open polylines, and pixel-perfect mode
/// evaluates lighting at virtual resolution so shadow edges align with art pixels.
#[test]
fn spot_light_open_occluder_and_pixel_perfect_shadows() {
    let (mut app, _) = lit_sprite_app(Vec::new());
    let camera = OrthoCamera {
        center: Vec2::ZERO,
        pixels_per_unit: 1.0,
        rotation: 0.0,
    };
    app.insert_resource(View2d {
        camera,
        pixel_perfect: Some(PixelPerfect::new(64, 64)),
        snap: true,
        clear: Some([0.0, 0.0, 0.0, 1.0]),
    });
    let mut sprite = Sprite::named("white", "quad");
    sprite.size = Some([64.0, 64.0]);
    sprite.anchor = Some([0.5, 0.5]);
    app.world_mut()
        .spawn((sprite, Transform::from_translation(Vec3::ZERO)));
    app.world_mut().spawn((
        SpotLight2d {
            color: [1.0, 1.0, 1.0],
            intensity: 1.0,
            radius: 50.0,
            falloff: 0.5,
            height: 10.0,
            shadows: true,
            layers: u32::MAX,
            inner_angle: 0.6,
            outer_angle: 0.8,
        },
        Transform::from_translation(Vec3::new(-16.0, 0.0, 0.0)),
    ));
    // Open two-point occluder segment at x = 0, y in [-10, 10].
    app.world_mut().spawn((
        Occluder2d {
            polygon: vec![[0.0, -10.0], [0.0, 10.0]],
            closed: false,
            self_lit: true,
            layers: u32::MAX,
        },
        Transform::from_translation(Vec3::ZERO),
    ));

    let pixels = render_app(&mut app);
    // 64x64 virtual scaled 2x into 128x128: every 2x2 block of window pixels is one art pixel.
    let front = probe_world(&pixels, camera, [-4.0, 0.0]);
    let behind = probe_world(&pixels, camera, [12.0, 0.0]);
    assert!(front[0] > 120, "in front of open occluder: {front:?}");
    assert!(behind[0] <= 35, "behind open occluder: {behind:?}");

    // Verify 2x2 art-pixel uniformity across the 128x128 letterboxed image.
    for vy in 0..64u32 {
        for vx in 0..64u32 {
            let p00 = ((vy * 2) * SIZE + vx * 2) as usize * 4;
            let p10 = ((vy * 2) * SIZE + vx * 2 + 1) as usize * 4;
            let p01 = ((vy * 2 + 1) * SIZE + vx * 2) as usize * 4;
            let p11 = ((vy * 2 + 1) * SIZE + vx * 2 + 1) as usize * 4;
            assert_eq!(
                &pixels[p00..p00 + 4],
                &pixels[p10..p10 + 4],
                "art pixel ({vx},{vy}) horizontal split"
            );
            assert_eq!(
                &pixels[p00..p00 + 4],
                &pixels[p01..p01 + 4],
                "art pixel ({vx},{vy}) vertical split"
            );
            assert_eq!(
                &pixels[p00..p00 + 4],
                &pixels[p11..p11 + 4],
                "art pixel ({vx},{vy}) diagonal split"
            );
        }
    }
}

/// Format choice selects `R32Float` when `R16Float` lacks render-target support.
#[test]
fn r32float_fallback_selected_when_r16float_unrenderable() {
    let r16_ok = wgpu::TextureFormatFeatures {
        allowed_usages: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
        flags: wgpu::TextureFormatFeatureFlags::empty(),
    };
    let r16_no_rt = wgpu::TextureFormatFeatures {
        allowed_usages: wgpu::TextureUsages::TEXTURE_BINDING,
        flags: wgpu::TextureFormatFeatureFlags::empty(),
    };
    assert_eq!(choose_shadow_format(r16_ok), wgpu::TextureFormat::R16Float);
    assert_eq!(choose_shadow_format(r16_no_rt), wgpu::TextureFormat::R32Float);
    assert_eq!(MAX_OCCLUDER_POINTS, 4_096);
}
