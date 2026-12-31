// SPDX-License-Identifier: MPL-2.0
//! Pixel-art draw order, sprite snapping and sampler choice (spec 86 § 19). CPU only: the
//! instance list is the draw order. No golden images.

use regia_2d::atlas::{RgbaImage, SpriteAtlas};
use regia_2d::batch::{DrawHint, Frame2d, SpriteInstance};
use regia_2d::render::DrawSettings;
use regia_2d::sprite::LoadedTileMap;
use regia_2d::tilemap::{
    CookedTileMap, MapLayer, Orientation, PropertyValue, TileLayer, TileMapAsset, TilesetDef,
};
use regia_2d::{
    Filter2d, FractionalLetterbox, OrthoCamera, PixelPerfect, Sprite, Sprite2dPlugin, SpriteAssets,
    SpriteFilter, SpriteFilterMode, SpritePass, TileMap, largest_free_rect, pack_report, positive_fract,
    smooth_scroll_blit_offset, smooth_scroll_viewport_shift, sort_layer_index, sort_layer_unknown_count,
    sort_layer_unknown_logged,
};
use regia_app::prelude::*;
use regia_core::math::{Affine3A, Quat, UVec2, Vec2, Vec3};
use regia_scene::Transform;

fn image(w: u32, h: u32) -> RgbaImage {
    RgbaImage {
        width: w,
        height: h,
        rgba8: vec![255; (w * h * 4) as usize],
    }
}

fn atlas() -> regia_2d::sprite::LoadedAtlas {
    regia_2d::sprite::LoadedAtlas::new(SpriteAtlas::single("full", image(8, 8)))
}

fn at(x: f32, y: f32, z: f32) -> Affine3A {
    Affine3A::from_translation(Vec3::new(x, y, z))
}

fn sprite(tint: f32) -> Sprite {
    Sprite {
        color: [tint, 1.0, 1.0, 1.0],
        ..Sprite::rect("sheet", [0, 0, 2, 2])
    }
}

fn origins(instances: &[SpriteInstance]) -> Vec<[f32; 2]> {
    instances.iter().map(|quad| quad.origin).collect()
}

fn close(a: f32, b: f32) -> bool {
    (a - b).abs() < 1.0e-4
}

/// A 2×2 sprite's default pivot is the centre, so the drawn origin is the translation minus one.
fn push(frame: &mut Frame2d, atlas: &regia_2d::sprite::LoadedAtlas, x: f32, y: f32, z: f32, tint: f32) {
    let transform = at(x, y, z);
    assert!(frame.push_sprite(atlas, &sprite(tint), &transform, sprite(tint).color));
}

/// No sort components: z, then submission. Origins are the 2×2 centre-pivot corners.
#[test]
fn sort_layers_order_then_y_then_z() {
    let atlas = atlas();
    let mut frame = Frame2d::new();
    // Submission A (z 0), B (z 1), C (z 0). Draw order is A, C, B.
    push(&mut frame, &atlas, 0.0, 0.0, 0.0, 0.1);
    push(&mut frame, &atlas, 4.0, 0.0, 1.0, 0.2);
    push(&mut frame, &atlas, 8.0, 0.0, 0.0, 0.3);
    let prepared = frame.prepare();
    let tints: Vec<f32> = prepared.instances.iter().map(|quad| quad.color[0]).collect();
    assert_eq!(tints, vec![0.1, 0.3, 0.2]);
    assert_eq!(
        origins(&prepared.instances),
        vec![[-1.0, -1.0], [7.0, -1.0], [3.0, -1.0]]
    );

    let mut frame = Frame2d::new();
    frame.set_sort_layers(&["back".into(), "front".into()]);
    let submit = |frame: &mut Frame2d,
                  layer: u32,
                  order: i32,
                  y: Option<f32>,
                  x: f32,
                  y_pos: f32,
                  z: f32,
                  tint: f32| {
        frame.set_draw_hint(DrawHint {
            layer,
            order,
            y_key: y,
            ..DrawHint::default()
        });
        push(frame, &atlas, x, y_pos, z, tint);
    };
    // A back/0 z=5, B front/1 z=0, C front/0 y=10, D front/0 y=2, E front/0 no y z=3.
    // Lower world Y is in front. Draw order A, C, D, E, B.
    submit(&mut frame, 0, 0, None, 0.0, 0.0, 5.0, 0.1);
    submit(&mut frame, 1, 1, None, 2.0, 0.0, 0.0, 0.2);
    submit(&mut frame, 1, 0, Some(10.0), 4.0, 10.0, 0.0, 0.3);
    submit(&mut frame, 1, 0, Some(2.0), 6.0, 2.0, 0.0, 0.4);
    submit(&mut frame, 1, 0, None, 8.0, 0.0, 3.0, 0.5);
    let prepared = frame.prepare();
    let tints: Vec<f32> = prepared.instances.iter().map(|quad| quad.color[0]).collect();
    assert_eq!(tints, vec![0.1, 0.3, 0.4, 0.5, 0.2]);
    assert_eq!(
        origins(&prepared.instances),
        vec![[-1.0, -1.0], [3.0, 9.0], [5.0, 1.0], [7.0, -1.0], [1.0, -1.0]]
    );

    // The same order through extraction, so a missing component stays on the base key.
    let mut app = App::new();
    app.add_plugins((MinimalPlugins, regia_scene::ScenePlugin, Sprite2dPlugin));
    app.world_mut()
        .resource_mut::<SpriteAssets>()
        .insert_atlas("sheet", SpriteAtlas::single("full", image(8, 8)));
    app.insert_resource(regia_2d::Game2dConfig {
        present: true,
        sort_layers: vec!["back".into(), "front".into()],
        filter: Some(Filter2d::Nearest),
        snap_sprites: Some(false),
        ..regia_2d::Game2dConfig::default()
    });
    let world = app.world_mut();
    world.spawn((
        sprite(0.1),
        Transform::from_translation(Vec3::new(0.0, 0.0, 5.0)),
        regia_2d::SortLayer2d {
            layer: "back".into(),
            order: 0,
        },
    ));
    world.spawn((
        sprite(0.2),
        Transform::from_translation(Vec3::new(2.0, 0.0, 0.0)),
        regia_2d::SortLayer2d {
            layer: "front".into(),
            order: 1,
        },
    ));
    world.spawn((
        sprite(0.3),
        Transform::from_translation(Vec3::new(4.0, 10.0, 0.0)),
        regia_2d::SortLayer2d {
            layer: "front".into(),
            order: 0,
        },
        regia_2d::YSort2d { offset: 0.0 },
    ));
    world.spawn((
        sprite(0.4),
        Transform::from_translation(Vec3::new(6.0, 2.0, 0.0)),
        regia_2d::SortLayer2d {
            layer: "front".into(),
            order: 0,
        },
        regia_2d::YSort2d { offset: 0.0 },
    ));
    world.spawn((
        sprite(0.5),
        Transform::from_translation(Vec3::new(8.0, 0.0, 3.0)),
        regia_2d::SortLayer2d {
            layer: "front".into(),
            order: 0,
        },
    ));
    let pass = world.resource::<SpritePass>().clone();
    app.update();
    let state = pass.0.lock().expect("pass lock");
    let tints: Vec<f32> = state
        .prepared
        .instances
        .iter()
        .map(|quad| quad.color[0])
        .collect();
    assert_eq!(tints, vec![0.1, 0.3, 0.4, 0.5, 0.2]);
    assert_eq!(
        origins(&state.prepared.instances),
        vec![[-1.0, -1.0], [3.0, 9.0], [5.0, 1.0], [7.0, -1.0], [1.0, -1.0]]
    );
}

/// Draw positions land on the virtual grid. The transform value is not written.
#[test]
fn snap_sprites_rounds_draw_positions() {
    let atlas = atlas();
    let mut frame = Frame2d::new();
    frame.set_snap_ppu(Some(2.0));
    let tie_pos = at(1.25, 0.0, 0.0);
    let before = tie_pos;
    assert!(frame.push_sprite(&atlas, &sprite(1.0), &tie_pos, sprite(1.0).color));
    assert_eq!(tie_pos, before);
    // Origin 0.25 snaps to 0.5 (0.5 * ppu is a tie, away from zero).
    assert_eq!(frame.prepare().instances[0].origin, [0.5, -1.0]);

    let mut frame = Frame2d::new();
    frame.set_snap_ppu(Some(2.0));
    assert!(frame.push_sprite(&atlas, &sprite(1.0), &at(0.75, 0.0, 0.0), sprite(1.0).color));
    // Origin −0.25 snaps to −0.5.
    assert_eq!(frame.prepare().instances[0].origin, [-0.5, -1.0]);

    // Scale 1.5 is not axis-aligned unit scale, so only the pivot moves.
    let scaled = Affine3A::from_scale_rotation_translation(
        Vec3::new(1.5, 1.5, 1.0),
        Quat::IDENTITY,
        Vec3::new(1.25, 0.0, 0.0),
    );
    let mut plain = Frame2d::new();
    assert!(plain.push_sprite(&atlas, &sprite(1.0), &scaled, sprite(1.0).color));
    let unsnapped = plain.prepare().instances[0];
    assert_eq!(unsnapped.origin, [-0.25, -1.5]);
    let mut frame = Frame2d::new();
    frame.set_snap_ppu(Some(2.0));
    let before = scaled;
    assert!(frame.push_sprite(&atlas, &sprite(1.0), &scaled, sprite(1.0).color));
    assert_eq!(scaled, before);
    let snapped = frame.prepare().instances[0];
    assert_eq!(snapped.origin, [0.0, -1.5]);
    assert_eq!(snapped.axis_x, unsnapped.axis_x);
    assert_eq!(snapped.axis_y, unsnapped.axis_y);
    // Snapping the origin itself would land on −0.5, not 0.0.
    let origin_snap = (unsnapped.origin[0] * 2.0).round() / 2.0;
    assert!(close(origin_snap, -0.5));
    assert_ne!(snapped.origin[0], origin_snap);

    let rotated = Affine3A::from_scale_rotation_translation(
        Vec3::ONE,
        Quat::from_rotation_z(0.4),
        Vec3::new(1.25, 0.0, 0.0),
    );
    let mut plain = Frame2d::new();
    assert!(plain.push_sprite(&atlas, &sprite(1.0), &rotated, sprite(1.0).color));
    let unsnapped = plain.prepare().instances[0];
    assert!(close(unsnapped.origin[0], 0.718_357));
    assert!(close(unsnapped.origin[1], -1.310_479));
    let mut frame = Frame2d::new();
    frame.set_snap_ppu(Some(2.0));
    assert!(frame.push_sprite(&atlas, &sprite(1.0), &rotated, sprite(1.0).color));
    let snapped = frame.prepare().instances[0];
    assert!(close(snapped.origin[0], unsnapped.origin[0] + 0.25));
    assert!(close(snapped.origin[1], unsnapped.origin[1]));
    assert_eq!(snapped.axis_x, unsnapped.axis_x);
    assert_eq!(snapped.axis_y, unsnapped.axis_y);
    let origin_snap_x = (unsnapped.origin[0] * 2.0).round() / 2.0;
    assert!(close(origin_snap_x, 0.5));
    assert!((snapped.origin[0] - origin_snap_x).abs() > 0.2);

    assert!(close(positive_fract(-3.5), 0.5));
    assert_eq!(
        smooth_scroll_blit_offset(Vec2::new(1.25, -0.5), 2.0, 3.0),
        Vec2::new(1.5, 0.0)
    );
    assert_eq!(
        smooth_scroll_viewport_shift(Vec2::new(1.25, -0.5), 2.0, 3.0),
        Vec2::new(1.5, 0.0)
    );
    assert_eq!(
        smooth_scroll_blit_offset(Vec2::new(10.25, -3.5), 1.0, 2.0),
        Vec2::new(0.5, 1.0)
    );
    assert_eq!(
        smooth_scroll_viewport_shift(Vec2::new(10.25, -3.5), 1.0, 2.0),
        Vec2::new(0.5, -1.0)
    );

    let settings = DrawSettings {
        camera: OrthoCamera {
            center: Vec2::new(1.25, -0.5),
            pixels_per_unit: 2.0,
            rotation: 0.0,
        },
        pixel_perfect: Some(PixelPerfect::new(320, 180)),
        smooth_scroll: true,
        ..DrawSettings::default()
    };
    assert_eq!(settings.render_size(UVec2::new(800, 600)), UVec2::new(321, 181));
    assert_eq!(
        settings.sprite_render_camera(UVec2::new(800, 600)).center,
        Vec2::new(1.0, -0.5)
    );

    let pp = PixelPerfect::new(320, 180);
    let lb = pp.fractional_letterbox(UVec2::new(800, 600));
    assert_eq!(
        lb,
        FractionalLetterbox {
            scale: 2.5,
            x: 0.0,
            y: 75.0,
            width: 800.0,
            height: 450.0,
        }
    );
    assert_eq!(pp.scale_for(UVec2::new(800, 600)), 2);
}

/// A sampler change splits a batch the way a texture change does.
#[test]
fn a_filter_change_splits_the_batch() {
    let atlas = atlas();
    let mut frame = Frame2d::new();
    push(&mut frame, &atlas, 0.0, 0.0, 0.0, 0.1);
    frame.set_draw_hint(DrawHint {
        filter: Filter2d::Linear,
        ..DrawHint::default()
    });
    push(&mut frame, &atlas, 4.0, 0.0, 0.0, 0.2);
    let prepared = frame.prepare();
    assert_eq!(prepared.batches.len(), 2);
    assert_eq!(prepared.batches[0].2, Filter2d::Nearest);
    assert_eq!(prepared.batches[1].2, Filter2d::Linear);
    assert_eq!(prepared.batches[0].0.key, prepared.batches[1].0.key);
}

/// `SpriteFilter` on one sprite selects that sprite's sampler at extraction.
#[test]
fn sprite_filter_override_splits_the_batch() {
    let mut app = App::new();
    app.add_plugins((MinimalPlugins, regia_scene::ScenePlugin, Sprite2dPlugin));
    app.world_mut()
        .resource_mut::<SpriteAssets>()
        .insert_atlas("sheet", SpriteAtlas::single("full", image(8, 8)));
    let world = app.world_mut();
    world.spawn((sprite(0.1), Transform::from_translation(Vec3::ZERO)));
    world.spawn((
        sprite(0.2),
        Transform::from_translation(Vec3::new(4.0, 0.0, 0.0)),
        SpriteFilter {
            mode: SpriteFilterMode::Linear,
        },
    ));
    let pass = world.resource::<SpritePass>().clone();
    app.update();
    let state = pass.0.lock().expect("pass lock");
    assert_eq!(state.prepared.batches.len(), 2);
    assert_eq!(state.prepared.batches[0].2, Filter2d::Nearest);
    assert_eq!(state.prepared.batches[1].2, Filter2d::Linear);
}

fn tileset(filter: Option<&str>) -> TilesetDef {
    let mut properties = std::collections::BTreeMap::new();
    if let Some(filter) = filter {
        properties.insert("regia.filter".into(), PropertyValue::String(filter.into()));
    }
    TilesetDef {
        name: "t".into(),
        first_gid: 1,
        image: "t.png".into(),
        image_width: 8,
        image_height: 8,
        tile_width: 8,
        tile_height: 8,
        columns: 1,
        tile_count: 1,
        spacing: 0,
        margin: 0,
        tiles: Vec::new(),
        properties,
    }
}

fn one_tile_map(filter: Option<&str>, y_sort: bool) -> LoadedTileMap {
    let mut layer_props = std::collections::BTreeMap::new();
    if y_sort {
        layer_props.insert("regia.y_sort".into(), PropertyValue::Bool(true));
    }
    LoadedTileMap::new(CookedTileMap {
        version: 1,
        map: TileMapAsset {
            version: 1,
            orientation: Orientation::Orthogonal,
            width: 1,
            height: if y_sort { 2 } else { 1 },
            tile_width: 8,
            tile_height: 8,
            background: None,
            tilesets: vec![tileset(filter)],
            layers: vec![MapLayer::Tiles(TileLayer {
                name: "ground".into(),
                visible: true,
                opacity: 1.0,
                offset: [0.0, 0.0],
                data: if y_sort { vec![1, 1] } else { vec![1] },
                properties: layer_props,
            })],
            properties: Default::default(),
        },
        images: vec![image(8, 8)],
    })
}

/// A tileset property `regia.filter` overrides the frame's sampler.
#[test]
fn tileset_regia_filter_overrides_the_sampler() {
    let map = one_tile_map(Some("linear"), false);
    let mut frame = Frame2d::new();
    frame.set_draw_hint(DrawHint {
        filter: Filter2d::Nearest,
        ..DrawHint::default()
    });
    assert_eq!(
        frame.push_tilemap(&map, &TileMap::new("m"), &Affine3A::IDENTITY, [1.0; 4]),
        1
    );
    let prepared = frame.prepare();
    assert_eq!(prepared.batches.len(), 1);
    assert_eq!(prepared.batches[0].2, Filter2d::Linear);
}

/// A y-sorted tile layer emits each cell's world Y, so a sprite between the rows sits between them.
#[test]
fn a_y_sorted_tile_layer_interleaves_with_sprites() {
    let map = one_tile_map(None, true);
    let atlas = atlas();
    let mut frame = Frame2d::new();
    assert_eq!(
        frame.push_tilemap(&map, &TileMap::new("m"), &Affine3A::IDENTITY, [1.0; 4]),
        2
    );
    frame.set_draw_hint(DrawHint {
        y_key: Some(4.0),
        ..DrawHint::default()
    });
    assert!(frame.push_sprite(&atlas, &sprite(0.5), &at(0.0, 4.0, 0.0), sprite(0.5).color));
    let prepared = frame.prepare();
    // Tile row 0 at y 8, sprite origin y 3 (key 4), tile row 1 at y 0. Lower Y is later.
    assert_eq!(
        prepared
            .instances
            .iter()
            .map(|quad| quad.origin[1])
            .collect::<Vec<_>>(),
        vec![8.0, 3.0, 0.0]
    );
}

/// An unknown sort-layer name is logged once and sorts as layer 0.
#[test]
fn sort_layer_unknown_is_logged_once() {
    let name = format!("missing-layer-{}", std::process::id());
    assert!(!sort_layer_unknown_logged(&name));
    let before = sort_layer_unknown_count();
    assert_eq!(sort_layer_index(&["back".into(), "front".into()], &name), 0);
    assert!(sort_layer_unknown_logged(&name));
    let after = sort_layer_unknown_count();
    assert_eq!(after, before + 1);
    assert_eq!(sort_layer_index(&["back".into(), "front".into()], &name), 0);
    assert_eq!(sort_layer_unknown_count(), after);
    assert_eq!(sort_layer_index(&[], "default"), 0);
    assert!(!sort_layer_unknown_logged("default"));
}

/// Pack report: one sprite on an 8×4 page, an empty page, and a full page.
#[test]
fn pack_report_names_pages_occupancy_and_the_largest_gap() {
    let report = pack_report(&[[8, 4]], &[(0, [0, 0, 3, 4])]);
    assert_eq!(report.pages, 1);
    assert!((report.occupancy - 0.375).abs() < 1.0e-6);
    assert_eq!(report.largest_free_rect, [3, 0, 5, 4]);
    let empty = pack_report(&[[8, 4]], &[]);
    assert_eq!(empty.largest_free_rect, [0, 0, 8, 4]);
    assert_eq!(empty.occupancy, 0.0);
    let full = pack_report(&[[8, 4]], &[(0, [0, 0, 8, 4])]);
    assert_eq!(full.largest_free_rect, [0, 0, 0, 0]);
    assert_eq!(full.occupancy, 1.0);
    assert_eq!(largest_free_rect(8, 4, &[[0, 0, 3, 4]]), [3, 0, 5, 4]);
}
