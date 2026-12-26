// SPDX-License-Identifier: MPL-2.0
//! Agent-protocol checks for `light2d.occluders`, `occluder_bad_polygon`, and `tilemap.set_tile`
//! chunk rebuilds (spec 86 § 16.3, § 16.6, § 21 item 5).

use regia_2d::atlas::RgbaImage;
use regia_2d::camera::Rect2;
use regia_2d::light::{AmbientLight2d, Occluder2d, PointLight2d};
use regia_2d::light_shadow::{MAX_OCCLUDER_POINTS, OccluderCache};
use regia_2d::render::render_offscreen;
use regia_2d::tile_data::{TileShapeKind, set_tile_polygons};
use regia_2d::tilemap::{
    COOKED_TILEMAP_VERSION, CookedTileMap, MapLayer, Orientation, TILEMAP_FORMAT_VERSION, TileDef, TileLayer,
    TileMapAsset, TilesetDef,
};
use regia_2d::{Game2dConfig, OrthoCamera, Sprite2dPlugin, SpriteAssets, SpritePass, TileMap, View2d};
use regia_agent::{LocalReply, call_local};
use regia_app::prelude::*;
use regia_core::math::{Vec2, Vec3};
use regia_render::RenderDevice;
use regia_scene::{ScenePlugin, Transform};
use serde_json::{Value, json};

fn call(app: &mut App, method: &str, params: Value) -> Result<Value, regia_agent::protocol::RpcError> {
    match call_local(app.world_mut(), method, params, Some("light2d-occluders-test")) {
        LocalReply::Done(res) => res,
        LocalReply::Pending(_) => panic!("{method} should finish immediately"),
    }
}

fn error_code(err: &regia_agent::protocol::RpcError) -> Option<&str> {
    err.data.as_ref().and_then(|d| d["code"].as_str())
}

fn test_map(wall_cells: &[(u32, u32)]) -> CookedTileMap {
    let mut wall_def = TileDef {
        id: 1,
        ..Default::default()
    };
    set_tile_polygons(
        &mut wall_def,
        TileShapeKind::Occlusion,
        &[vec![[0.0, 0.0], [4.0, 0.0], [4.0, 4.0], [0.0, 4.0]]],
    )
    .expect("occlusion polygon");
    let floor_data = vec![1u32; 32 * 32];
    let mut wall_data = vec![0u32; 32 * 32];
    for &(x, y) in wall_cells {
        wall_data[(y * 32 + x) as usize] = 2;
    }
    CookedTileMap {
        version: COOKED_TILEMAP_VERSION,
        map: TileMapAsset {
            version: TILEMAP_FORMAT_VERSION,
            orientation: Orientation::Orthogonal,
            width: 32,
            height: 32,
            tile_width: 4,
            tile_height: 4,
            background: None,
            tilesets: vec![TilesetDef {
                name: "walls".into(),
                first_gid: 1,
                image: "walls.png".into(),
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
                    properties: Default::default(),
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

fn probe(pixels: &[u8], camera: OrthoCamera, world: [f32; 2]) -> [u8; 4] {
    let size = 128u32;
    let view = camera.view(Vec2::new(size as f32, size as f32));
    let s = view.world_to_screen(
        Vec2::new(world[0], world[1]),
        Rect2::new(0.0, 0.0, size as f32, size as f32),
    );
    let x = (s.x as u32).min(size - 1);
    let y = (s.y as u32).min(size - 1);
    let at = ((y * size + x) * 4) as usize;
    [pixels[at], pixels[at + 1], pixels[at + 2], pixels[at + 3]]
}

#[test]
fn light2d_occluders_lists_tile_chunks_and_set_tile_rebuilds_one_chunk_and_moves_shadow() {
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

    // Wall tile at (18, 13) in chunk [1, 0] and another wall tile at (20, 20) in chunk [1, 1].
    app.world_mut()
        .resource_mut::<SpriteAssets>()
        .insert_tilemap("map", test_map(&[(18, 13), (20, 20)]));
    let map_entity = app
        .world_mut()
        .spawn((TileMap::new("map"), Transform::from_translation(Vec3::ZERO)))
        .id();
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
        Transform::from_translation(Vec3::new(56.0, 74.0, 0.0)),
    ));
    app.update();

    let res = call(
        &mut app,
        "light2d.occluders",
        json!({ "entity": map_entity.to_bits() }),
    )
    .expect("light2d.occluders should succeed");
    let chunks = res["chunks"].as_array().expect("chunks array");
    assert_eq!(chunks.len(), 2, "two chunks have occlusion tiles: {res}");
    assert_eq!(chunks[0]["map"], "map");
    assert_eq!(chunks[0]["chunk"], json!([1, 0]));
    assert_eq!(chunks[1]["chunk"], json!([1, 1]));

    // Render before removing the wall at (18, 13): world cell is x in [72, 76], y in [72, 76].
    let device = RenderDevice::shared_headless().expect("headless GPU");
    let render_now = |app: &mut App| {
        let pass = app.world().resource::<SpritePass>().clone();
        let (frame, settings) = {
            let state = pass.0.lock().expect("pass");
            (state.prepared.clone(), state.settings.clone())
        };
        render_offscreen(
            &device,
            frame,
            settings,
            128,
            128,
            wgpu::TextureFormat::Rgba8Unorm,
            [0.0, 0.0, 0.0, 1.0],
        )
        .expect("offscreen")
    };
    let before_px = render_now(&mut app);
    assert!(probe(&before_px, camera, [66.0, 74.0])[0] > 120);
    assert!(probe(&before_px, camera, [86.0, 74.0])[0] <= 35);

    let rebuilds_before = app.world().resource::<OccluderCache>().rebuild_count();
    call(
        &mut app,
        "tilemap.set_tile",
        json!({ "entity": map_entity.to_bits(), "layer": "walls", "x": 18, "y": 13, "gid": 0 }),
    )
    .expect("set_tile");
    app.update();

    let cache = app.world().resource::<OccluderCache>();
    assert_eq!(
        cache.rebuild_count() - rebuilds_before,
        1,
        "tilemap.set_tile must rebuild exactly one chunk"
    );

    let after_px = render_now(&mut app);
    assert!(
        probe(&after_px, camera, [86.0, 74.0])[0] > 80,
        "shadow moves after tilemap.set_tile removes the wall"
    );

    let after = call(
        &mut app,
        "light2d.occluders",
        json!({ "entity": map_entity.to_bits() }),
    )
    .expect("light2d.occluders after set_tile");
    let after_chunks = after["chunks"].as_array().expect("chunks array");
    assert_eq!(after_chunks.len(), 1);
    assert_eq!(after_chunks[0]["chunk"], json!([1, 1]));
}

#[test]
fn light2d_occluders_filters_by_entity_and_rect_and_rejects_bad_polygons() {
    let mut app = App::new();
    app.add_plugins((MinimalPlugins, ScenePlugin, Sprite2dPlugin));

    let good = app
        .world_mut()
        .spawn((
            Occluder2d {
                polygon: vec![[0.0, 0.0], [10.0, 0.0], [10.0, 10.0], [0.0, 10.0]],
                closed: true,
                self_lit: true,
                layers: 0b11,
            },
            Transform::from_translation(Vec3::new(100.0, 50.0, 0.0)),
        ))
        .id();
    app.update();

    let all = call(&mut app, "light2d.occluders", json!({})).expect("all occluders");
    assert_eq!(all["segments"].as_array().expect("segs").len(), 4);
    assert_eq!(all["chunks"].as_array().expect("chunks").len(), 0);

    let hit_rect = call(
        &mut app,
        "light2d.occluders",
        json!({ "entity": good.to_bits(), "rect": [95.0, 45.0, 115.0, 65.0] }),
    )
    .expect("hit rect");
    assert_eq!(hit_rect["segments"].as_array().expect("segs").len(), 4);

    let miss_rect = call(
        &mut app,
        "light2d.occluders",
        json!({ "entity": good.to_bits(), "rect": [0.0, 0.0, 10.0, 10.0] }),
    )
    .expect("miss rect");
    assert_eq!(miss_rect["segments"].as_array().expect("segs").len(), 0);

    // Parameter errors
    let bad_rect = call(
        &mut app,
        "light2d.occluders",
        json!({ "rect": [10.0, 0.0, 5.0, 10.0] }),
    )
    .expect_err("inverted rect");
    assert_eq!(error_code(&bad_rect), Some("light2d_bad_params"));

    let bad_entity_type =
        call(&mut app, "light2d.occluders", json!({ "entity": "nope" })).expect_err("non-integer entity");
    assert_eq!(error_code(&bad_entity_type), Some("light2d_bad_params"));

    let bare_entity = app.world_mut().spawn(Transform::default()).id();
    let not_found = call(
        &mut app,
        "light2d.occluders",
        json!({ "entity": bare_entity.to_bits() }),
    )
    .expect_err("not an occluder or tilemap");
    assert_eq!(error_code(&not_found), Some("F0003"));

    // occluder_bad_polygon: fewer than 2 points, non-finite, and more than 4096 points.
    let too_few = app
        .world_mut()
        .spawn((
            Occluder2d {
                polygon: vec![[0.0, 0.0]],
                ..Default::default()
            },
            Transform::default(),
        ))
        .id();
    let err_few = call(
        &mut app,
        "light2d.occluders",
        json!({ "entity": too_few.to_bits() }),
    )
    .expect_err("too few points");
    assert_eq!(error_code(&err_few), Some("occluder_bad_polygon"));

    let non_finite = app
        .world_mut()
        .spawn((
            Occluder2d {
                polygon: vec![[0.0, 0.0], [f32::NAN, 1.0]],
                ..Default::default()
            },
            Transform::default(),
        ))
        .id();
    let err_nan = call(
        &mut app,
        "light2d.occluders",
        json!({ "entity": non_finite.to_bits() }),
    )
    .expect_err("non-finite coordinate");
    assert_eq!(error_code(&err_nan), Some("occluder_bad_polygon"));

    let too_many = app
        .world_mut()
        .spawn((
            Occluder2d {
                polygon: vec![[0.0, 0.0]; MAX_OCCLUDER_POINTS + 1],
                ..Default::default()
            },
            Transform::default(),
        ))
        .id();
    let err_many = call(
        &mut app,
        "light2d.occluders",
        json!({ "entity": too_many.to_bits() }),
    )
    .expect_err("too many points");
    assert_eq!(error_code(&err_many), Some("occluder_bad_polygon"));
}
