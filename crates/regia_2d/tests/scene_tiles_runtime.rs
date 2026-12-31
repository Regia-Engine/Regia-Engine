// SPDX-License-Identifier: MPL-2.0
//! Runtime scene-tile spawning tests for WLD-17 (P-248): painted cells whose `TileDef::scene`
//! names a registered prefab spawn oriented children under the `TileMap` entity and update when
//! the map changes.

use std::collections::BTreeMap;

use regia_2d::atlas::RgbaImage;
use regia_2d::scene_tiles::{SceneTileInstance, SceneTilePrefabs};
use regia_2d::tilemap::{
    COOKED_TILEMAP_VERSION, CookedTileMap, FLIP_DIAGONAL_BIT, FLIP_X_BIT, FLIP_Y_BIT, MapLayer, Orientation,
    TILEMAP_FORMAT_VERSION, TileDef, TileLayer, TileMapAsset, TilesetDef,
};
use regia_2d::{Sprite2dPlugin, SpriteAssets, TileMap};
use regia_app::prelude::*;
use regia_asset::{
    AssetId, AssetManifest, AssetServer, AssetServerSettings, ManifestEntry, cooked_cache_dir,
};
use regia_core::id::Guid;
use regia_core::math::Vec3;
use regia_ecs::reflect::AppTypeRegistry;
use regia_scene::components::Name;
use regia_scene::format::{PrefabInstanceData, SceneAssetRef, SceneEntity, SceneFile};
use regia_scene::prefab::{PrefabLibrary, PrefabTemplate};
use regia_scene::{ScenePlugin, Transform};

fn cooked_map_with_scene_tile(raw_gid: u32, scene: &str) -> CookedTileMap {
    let map = TileMapAsset {
        version: TILEMAP_FORMAT_VERSION,
        orientation: Orientation::Orthogonal,
        width: 2,
        height: 2,
        tile_width: 16,
        tile_height: 16,
        background: None,
        tilesets: vec![TilesetDef {
            name: "props".into(),
            first_gid: 1,
            image: "props.png".into(),
            image_width: 16,
            image_height: 16,
            tile_width: 16,
            tile_height: 16,
            columns: 1,
            tile_count: 1,
            spacing: 0,
            margin: 0,
            tiles: vec![TileDef {
                id: 0,
                scene: Some(scene.into()),
                ..TileDef::default()
            }],
            properties: BTreeMap::new(),
        }],
        layers: vec![MapLayer::Tiles(TileLayer {
            name: "ground".into(),
            visible: true,
            opacity: 1.0,
            offset: [0.0, 0.0],
            data: vec![raw_gid, 0, 0, 0],
            properties: BTreeMap::new(),
        })],
        properties: BTreeMap::new(),
    };
    CookedTileMap {
        version: COOKED_TILEMAP_VERSION,
        map,
        images: vec![RgbaImage {
            width: 16,
            height: 16,
            rgba8: vec![255; 16 * 16 * 4],
        }],
    }
}

fn door_prefab(asset_id: Guid, registry: &regia_ecs::reflect::TypeRegistry) -> PrefabTemplate {
    let mut file = SceneFile::new();
    file.entities.push(SceneEntity {
        guid: Guid::from_u128(0x1001),
        name: Some("DoorTile".into()),
        parent: None,
        components: BTreeMap::new(),
        prefab_instance: None,
    });
    PrefabTemplate::from_scene_file(asset_id, &file, registry).expect("bake door prefab")
}

#[test]
fn wld17_runtime_spawns_and_orients_prefab_tiles_under_tilemap() {
    let mut app = App::new();
    app.add_plugins((MinimalPlugins, ScenePlugin, Sprite2dPlugin));

    let prefab_id = Guid::from_u128(0xD002);
    let root = regia_test_utils::unique_temp_dir("wld17-scene-tiles-runtime");
    let cache = cooked_cache_dir(&root, "linux");
    std::fs::create_dir_all(&cache).expect("cache dir");
    let manifest = AssetManifest {
        entries: vec![ManifestEntry {
            id: AssetId(prefab_id),
            path: "maps/props/door.prefab.ron".into(),
            type_path: "regia_scene::Prefab".into(),
        }],
    };
    manifest.write_to_cache(&cache).expect("write manifest");
    let server = AssetServer::open(AssetServerSettings {
        project_root: root.clone(),
        platform: "linux".into(),
        content_dir: None,
    })
    .expect("open asset server");
    app.world_mut().insert_resource(server);
    {
        let registry = app.world().resource::<AppTypeRegistry>().clone();
        let template = door_prefab(prefab_id, &registry.read());
        app.world_mut().resource_mut::<PrefabLibrary>().insert(template);
    }
    // Cell (0, 0) rotated 90° CW + mirrored = diagonal + X + Y bits.
    let raw_gid = 1 | FLIP_DIAGONAL_BIT | FLIP_X_BIT | FLIP_Y_BIT;
    app.world_mut().resource_mut::<SpriteAssets>().insert_tilemap(
        "maps/level.tilemap.ron",
        cooked_map_with_scene_tile(raw_gid, "props/door.prefab.ron"),
    );

    let map_entity = app
        .world_mut()
        .spawn((
            TileMap::new("maps/level.tilemap.ron"),
            Transform::from_translation(Vec3::new(10.0, 20.0, 0.0)),
        ))
        .id();

    app.update();

    let children: Vec<Entity> = app
        .world()
        .get::<Children>(map_entity)
        .map(|c| c.iter().collect())
        .unwrap_or_default();
    assert_eq!(
        children.len(),
        1,
        "one prefab instance should spawn as a child of the TileMap"
    );
    let spawned = children[0];
    let prefab_children: Vec<Entity> = app
        .world()
        .get::<Children>(spawned)
        .map(|c| c.iter().collect())
        .unwrap_or_default();
    assert_eq!(
        prefab_children.len(),
        1,
        "prefab root should spawn under scene-tile instance"
    );
    assert_eq!(
        app.world().get::<Name>(prefab_children[0]).map(Name::as_str),
        Some("DoorTile")
    );
    let tf = app.world().get::<Transform>(spawned).expect("spawned Transform");
    // Cell (0, 0) in a 2x2 16px map sits at center (8, 24) in map-local +Y-up space.
    assert!((tf.translation.x - 8.0).abs() < 1e-3, "x = {}", tf.translation.x);
    assert!((tf.translation.y - 24.0).abs() < 1e-3, "y = {}", tf.translation.y);
    assert!(
        (tf.scale.x + 1.0).abs() < 1e-3,
        "mirrored scene tile should flip X scale: {:?}",
        tf.scale
    );

    // Erasing the tile removes the spawned child on the next update.
    {
        let mut assets = app.world_mut().resource_mut::<SpriteAssets>();
        let map = assets.tilemap_mut("maps/level.tilemap.ron").expect("map mut");
        if let MapLayer::Tiles(layer) = &mut map.layers[0] {
            layer.data[0] = 0;
        }
    }
    app.update();

    let remaining = app
        .world()
        .get::<Children>(map_entity)
        .map(|c| c.len())
        .unwrap_or(0);
    assert_eq!(remaining, 0, "erasing the scene tile despawns its instance");
}

/// Scene-tile instance roots the observer below saw spawned, including ones despawned again.
#[derive(Resource, Default)]
struct SceneTileSpawns(u32);

/// Bakes a prefab whose root nests the prefab itself: every template it needs is registered, yet
/// instantiating it fails because the nesting is too deep.
fn self_nesting_prefab(asset_id: Guid, registry: &regia_ecs::reflect::TypeRegistry) -> PrefabTemplate {
    let mut file = SceneFile::new();
    file.entities.push(SceneEntity {
        guid: Guid::from_u128(0x2001),
        name: Some("LoopTile".into()),
        parent: None,
        components: BTreeMap::new(),
        prefab_instance: Some(PrefabInstanceData::plain(SceneAssetRef::new(asset_id))),
    });
    PrefabTemplate::from_scene_file(asset_id, &file, registry).expect("bake self-nesting prefab")
}

/// A scene tile whose registered prefab cannot be instantiated is tried on the first pass only:
/// the failure does not put its path back into the per-frame retry set, so later frames spawn
/// nothing for it until the prefab table changes and starts a new pass.
#[test]
fn a_scene_tile_whose_prefab_cannot_instantiate_is_not_retried_every_frame() {
    let mut app = App::new();
    app.add_plugins((MinimalPlugins, ScenePlugin, Sprite2dPlugin));
    app.init_resource::<SceneTileSpawns>();
    app.world_mut()
        .add_observer(|_: On<Add<SceneTileInstance>>, mut spawns: ResMut<SceneTileSpawns>| spawns.0 += 1);

    let loop_id = Guid::from_u128(0xD00B);
    {
        let registry = app.world().resource::<AppTypeRegistry>().clone();
        let template = self_nesting_prefab(loop_id, &registry.read());
        app.world_mut().resource_mut::<PrefabLibrary>().insert(template);
    }
    let scene = "maps/props/loop.prefab.ron";
    app.world_mut()
        .resource_mut::<SceneTilePrefabs>()
        .insert(scene, loop_id);
    app.world_mut().resource_mut::<SpriteAssets>().insert_tilemap(
        "maps/level.tilemap.ron",
        cooked_map_with_scene_tile(1, "props/loop.prefab.ron"),
    );
    let map_entity = app.world_mut().spawn(TileMap::new("maps/level.tilemap.ron")).id();

    let spawns = |world: &World| world.resource::<SceneTileSpawns>().0;
    let instance_children = |world: &World| world.get::<Children>(map_entity).map(|c| c.len()).unwrap_or(0);
    app.update();
    assert_eq!(spawns(app.world()), 1, "the registered template is tried once");
    assert_eq!(
        instance_children(app.world()),
        0,
        "the failed instance is despawned"
    );

    app.update();
    app.update();
    assert_eq!(
        spawns(app.world()),
        1,
        "a failed template waits for the next pass instead of failing every frame"
    );

    // A change of the prefab table starts a new pass, which tries the tile again.
    app.world_mut()
        .resource_mut::<SceneTilePrefabs>()
        .insert(scene, loop_id);
    app.update();
    assert_eq!(spawns(app.world()), 2, "an edit starts a new pass");
    assert_eq!(instance_children(app.world()), 0);
}

/// Bakes a one-entity prefab whose root nests `nested` (nothing when `None`).
fn nesting_prefab(
    asset_id: Guid,
    nested: Option<Guid>,
    registry: &regia_ecs::reflect::TypeRegistry,
) -> PrefabTemplate {
    let mut file = SceneFile::new();
    file.entities.push(SceneEntity {
        guid: Guid::from_u128(asset_id.as_u128() + 1),
        name: Some("NestedTile".into()),
        parent: None,
        components: BTreeMap::new(),
        prefab_instance: nested.map(|id| PrefabInstanceData::plain(SceneAssetRef::new(id))),
    });
    PrefabTemplate::from_scene_file(asset_id, &file, registry).expect("bake nesting prefab")
}

/// A scene tile whose prefab is listed under the map-relative path the tileset names (and under
/// no other key) waits while the prefab it nests is missing, and spawns exactly once when that
/// prefab is registered: the map, its assets and the table do not change in between, so only the
/// per-frame readiness check can pick it up.
#[test]
fn a_scene_tile_listed_by_its_map_relative_path_spawns_once_its_nesting_is_registered() {
    let mut app = App::new();
    app.add_plugins((MinimalPlugins, ScenePlugin, Sprite2dPlugin));
    app.init_resource::<SceneTileSpawns>();
    app.world_mut()
        .add_observer(|_: On<Add<SceneTileInstance>>, mut spawns: ResMut<SceneTileSpawns>| spawns.0 += 1);

    let (root, inner) = (Guid::from_u128(0x7101), Guid::from_u128(0x7102));
    {
        let registry = app.world().resource::<AppTypeRegistry>().clone();
        let template = nesting_prefab(root, Some(inner), &registry.read());
        app.world_mut().resource_mut::<PrefabLibrary>().insert(template);
    }
    app.world_mut()
        .resource_mut::<SceneTilePrefabs>()
        .insert("props/nest.prefab.ron", root);
    app.world_mut().resource_mut::<SpriteAssets>().insert_tilemap(
        "maps/level.tilemap.ron",
        cooked_map_with_scene_tile(1, "props/nest.prefab.ron"),
    );
    let map_entity = app.world_mut().spawn(TileMap::new("maps/level.tilemap.ron")).id();

    let spawns = |world: &World| world.resource::<SceneTileSpawns>().0;
    let instance_children = |world: &World| world.get::<Children>(map_entity).map(|c| c.len()).unwrap_or(0);
    app.update();
    assert_eq!(
        instance_children(app.world()),
        0,
        "the prefab the root nests is not registered yet"
    );
    app.update();
    app.update();
    assert_eq!(
        spawns(app.world()),
        0,
        "nothing is spawned while the nesting is incomplete"
    );

    // Register the missing nested prefab: the map, its assets and the table stay as they are.
    {
        let registry = app.world().resource::<AppTypeRegistry>().clone();
        let template = nesting_prefab(inner, None, &registry.read());
        app.world_mut().resource_mut::<PrefabLibrary>().insert(template);
    }
    app.update();
    assert_eq!(
        instance_children(app.world()),
        1,
        "the readiness check finds the prefab through its map-relative key and spawns the instance"
    );
    app.update();
    app.update();
    assert_eq!(
        spawns(app.world()),
        1,
        "the instance is spawned once, not once per frame"
    );
    assert_eq!(instance_children(app.world()), 1);
}
