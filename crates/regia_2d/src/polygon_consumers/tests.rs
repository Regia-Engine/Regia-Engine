// SPDX-License-Identifier: MPL-2.0
//! Regression and contract tests for KIF-1904 (`regia_2d::polygon_consumers`):
//! runtime physics, navigation, and occlusion consumers for authored 2D polygons,
//! holes and canonical winding, edit lifecycle, duplicate registration refusal,
//! and rollback on invalid polygon data.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

use regia_app::prelude::*;
use regia_core::math::Vec3;
use regia_scene::{ScenePlugin, Transform};

use crate::atlas::RgbaImage;
use crate::polygon_consumers::{
    AuthoredWorldPolygon, CASTS_SHADOWS_KEY, NAVIGATION_ADAPTER_ID, NormalizedPolygon, OCCLUSION_ADAPTER_ID,
    PHYSICS_ADAPTER_ID, POLYGON_CHUNK_SIZE, PolygonConsumerAdapter, PolygonConsumerError,
    TilePolygonConsumers, signed_area_2d,
};
use crate::tile_data::{COLLISION_POLYGONS_KEY, TilePolygon, TileShapeKind, set_tile_polygons};
use crate::tilemap::{
    COOKED_TILEMAP_VERSION, CookedTileMap, FLIP_DIAGONAL_BIT, FLIP_X_BIT, FLIP_Y_BIT, MapLayer, Orientation,
    PropertyValue, StaggerAxis, StaggerIndex, TILEMAP_FORMAT_VERSION, TileCollision, TileDef, TileLayer,
    TileMapAsset, TilesetDef,
};
use crate::{Sprite2dPlugin, SpriteAssets, TileMap};

fn cooked_map(
    width: u32,
    height: u32,
    tile_w: u32,
    tile_h: u32,
    orientation: Orientation,
    tiles: Vec<TileDef>,
    data: Vec<u32>,
) -> CookedTileMap {
    let tile_count = tiles.iter().map(|t| t.id + 1).max().unwrap_or(1).max(1);
    let map = TileMapAsset {
        version: TILEMAP_FORMAT_VERSION,
        orientation,
        width,
        height,
        tile_width: tile_w,
        tile_height: tile_h,
        background: None,
        tilesets: vec![TilesetDef {
            name: "main".into(),
            first_gid: 1,
            image: "main.png".into(),
            image_width: tile_w * tile_count,
            image_height: tile_h,
            tile_width: tile_w,
            tile_height: tile_h,
            columns: tile_count,
            tile_count,
            spacing: 0,
            margin: 0,
            tiles,
            properties: BTreeMap::new(),
        }],
        layers: vec![MapLayer::Tiles(TileLayer {
            name: "ground".into(),
            visible: true,
            opacity: 1.0,
            offset: [0.0, 0.0],
            data,
            properties: BTreeMap::new(),
        })],
        properties: BTreeMap::new(),
    };
    CookedTileMap {
        version: COOKED_TILEMAP_VERSION,
        map,
        images: vec![RgbaImage {
            width: tile_w * tile_count,
            height: tile_h,
            rgba8: vec![255; (tile_w * tile_count * tile_h * 4) as usize],
        }],
    }
}

/// L-shaped polygon in a 16x16 tile (+Y down, tile pixels):
/// covers left strip x in [0, 8], y in [0, 16] and bottom strip x in [0, 16], y in [8, 16].
/// Empty cutout is top-right quadrant: tile pixels x in (8, 16), y in (0, 8),
/// which in +Y-up world space for a 1x1 16px map at origin is x in (8, 16), y in (8, 16).
fn l_shape_tile_pixels() -> TilePolygon {
    vec![
        [0.0, 0.0],
        [8.0, 0.0],
        [8.0, 8.0],
        [16.0, 8.0],
        [16.0, 16.0],
        [0.0, 16.0],
    ]
}

fn rect_tile_pixels(x0: f32, y0: f32, x1: f32, y1: f32) -> TilePolygon {
    vec![[x0, y0], [x1, y0], [x1, y1], [x0, y1]]
}

#[derive(Default)]
struct RecordingAdapterState {
    sync_calls: usize,
    remove_calls: usize,
    fail_on_sync: bool,
    last_counts: HashMap<(Entity, TileShapeKind), usize>,
    removed: Vec<Entity>,
}

struct RecordingAdapter {
    id: String,
    kinds: Vec<TileShapeKind>,
    state: Arc<Mutex<RecordingAdapterState>>,
}

impl PolygonConsumerAdapter for RecordingAdapter {
    fn id(&self) -> &str {
        &self.id
    }

    fn kinds(&self) -> &[TileShapeKind] {
        &self.kinds
    }

    fn sync_map(
        &mut self,
        entity: Entity,
        kind: TileShapeKind,
        entries: &[AuthoredWorldPolygon],
    ) -> Result<(), PolygonConsumerError> {
        let mut guard = self.state.lock().expect("lock");
        if guard.fail_on_sync {
            return Err(PolygonConsumerError::TriangulationFailed);
        }
        guard.sync_calls += 1;
        guard.last_counts.insert((entity, kind), entries.len());
        Ok(())
    }

    fn remove_map(&mut self, entity: Entity) {
        let mut guard = self.state.lock().expect("lock");
        guard.remove_calls += 1;
        guard.removed.push(entity);
        guard.last_counts.retain(|(e, _), _| *e != entity);
    }
}

/// One authored polygon drives physics, navigation, and occlusion runtime consumers simultaneously,
/// both through `Sprite2dPlugin` (`TileMap` tile data) and through `sync_authored_polygon`.
#[test]
fn kib_polygon_runtime_consumers_physics_nav_occlusion_on_one_polygon() {
    let mut app = App::new();
    app.add_plugins((MinimalPlugins, ScenePlugin, Sprite2dPlugin));

    let poly = l_shape_tile_pixels();
    let mut def = TileDef {
        id: 0,
        collision: TileCollision::Solid,
        ..TileDef::default()
    };
    for kind in TileShapeKind::ALL {
        set_tile_polygons(&mut def, kind, std::slice::from_ref(&poly)).expect("set polygon");
    }

    // 2x1 map of 16x16 tiles: cell (0,0) has the L-shape; cell (1,0) also has a full square
    // on Navigation so we prove cross-tile navigation connectivity too.
    let mut nav_only = TileDef {
        id: 1,
        ..TileDef::default()
    };
    set_tile_polygons(
        &mut nav_only,
        TileShapeKind::Navigation,
        &[rect_tile_pixels(0.0, 8.0, 16.0, 16.0)],
    )
    .expect("nav polygon");

    app.world_mut().resource_mut::<SpriteAssets>().insert_tilemap(
        "maps/one_poly.tilemap.ron",
        cooked_map(
            2,
            1,
            16,
            16,
            Orientation::Orthogonal,
            vec![def, nav_only],
            vec![1, 2],
        ),
    );
    let map_entity = app
        .world_mut()
        .spawn((TileMap::new("maps/one_poly.tilemap.ron"), Transform::default()))
        .id();

    app.update();

    let consumers = app
        .world()
        .get_resource::<TilePolygonConsumers>()
        .expect("Sprite2dPlugin initializes TilePolygonConsumers");

    assert!(consumers.has_adapter(PHYSICS_ADAPTER_ID));
    assert!(consumers.has_adapter(NAVIGATION_ADAPTER_ID));
    assert!(consumers.has_adapter(OCCLUSION_ADAPTER_ID));
    assert!(consumers.diagnostics().is_empty());

    // Physics consumer: L-shape covers area 16*16 - 8*8 = 192.
    let physics = consumers.physics();
    assert_eq!(physics.entry_count(), 1);
    let entry = physics.entries_for_map(map_entity)[0];
    assert!(
        (entry.polygon.area() - 192.0).abs() < 1e-2,
        "area={}",
        entry.polygon.area()
    );
    assert!(
        entry.convex_pieces.len() >= 2,
        "concave L-shape splits into >= 2 convex pieces"
    );
    for piece in &entry.convex_pieces {
        assert!(signed_area_2d(&piece.vertices) > 0.0, "convex piece must be CCW");
    }
    // Inside lower-left leg (4, 4) and upper-left leg (4, 12); outside cutout (12, 12).
    assert!(physics.contains_point([4.0, 4.0]).is_some());
    assert!(physics.contains_point([4.0, 12.0]).is_some());
    assert!(physics.contains_point([12.0, 12.0]).is_none());
    assert_eq!(physics.overlap_aabb([10.0, 10.0], [14.0, 14.0]).len(), 0);
    assert_eq!(physics.overlap_aabb([2.0, 2.0], [6.0, 6.0]).len(), 1);
    // Ray from cutout (12, 12) going left (-1, 0) hits vertical inner wall at x = 8, normal (+1, 0).
    let hit = physics
        .raycast([12.0, 12.0], [-1.0, 0.0], 20.0)
        .expect("ray hits inner vertical wall of L-shape");
    assert!((hit.distance - 4.0).abs() < 1e-3, "dist={}", hit.distance);
    assert!(
        (hit.normal[0] - 1.0).abs() < 1e-3 && hit.normal[1].abs() < 1e-3,
        "normal={:?}",
        hit.normal
    );

    // Navigation consumer: L-shape in cell (0,0) + bottom strip in cell (1,0) connect across x = 16.
    let nav = consumers.navigation();
    assert_eq!(nav.entry_count(), 2);
    assert!(nav.triangle_count() >= 4);
    assert!(nav.is_walkable([4.0, 12.0]));
    assert!(nav.is_walkable([24.0, 4.0]));
    assert!(!nav.is_walkable([12.0, 12.0]));
    let path = nav
        .find_path([4.0, 14.0], [28.0, 4.0])
        .expect("walkable path routes through L-shape into adjacent tile");
    assert!(path.len() >= 2);
    assert!((path[0][0] - 4.0).abs() < 1e-3 && (path[0][1] - 14.0).abs() < 1e-3);
    let last = *path.last().expect("path endpoint");
    assert!((last[0] - 28.0).abs() < 1e-3 && (last[1] - 4.0).abs() < 1e-3);
    assert!(nav.find_path([12.0, 12.0], [4.0, 4.0]).is_none());

    // Occlusion consumer: L-shape casts shadows across its boundary segments.
    let occ = consumers.occlusion();
    assert_eq!(occ.entry_count(), 1);
    assert_eq!(occ.segment_count(), 6);
    assert!(
        occ.is_occluded([12.0, 12.0], [-4.0, 12.0]),
        "vertical leg blocks light"
    );
    assert!(
        !occ.is_occluded([12.0, 12.0], [20.0, 12.0]),
        "open side is unoccluded"
    );
    let sh = occ
        .cast_shadow_ray([12.0, 12.0], [0.0, -1.0], 20.0)
        .expect("ray down from cutout hits horizontal shelf at y = 8");
    assert!((sh.distance - 4.0).abs() < 1e-3, "dist={}", sh.distance);
    assert!(
        sh.normal[0].abs() < 1e-3 && (sh.normal[1] - 1.0).abs() < 1e-3,
        "normal={:?}",
        sh.normal
    );
    assert!(!occ.segments_in_rect([0.0, 0.0], [16.0, 16.0]).is_empty());

    // Standalone single-polygon dispatch to physics + nav + occlusion on a separate entity.
    let solo_entity = app.world_mut().spawn_empty().id();
    let solo_poly = NormalizedPolygon::new(
        vec![[100.0, 0.0], [116.0, 0.0], [116.0, 16.0], [100.0, 16.0]],
        vec![],
    )
    .expect("normalized square");
    app.world_mut()
        .resource_mut::<TilePolygonConsumers>()
        .sync_authored_polygon(solo_entity, solo_poly, TileCollision::Solid, &TileShapeKind::ALL)
        .expect("sync solo polygon");
    let consumers = app.world().resource::<TilePolygonConsumers>();
    assert!(consumers.physics().contains_point([108.0, 8.0]).is_some());
    assert!(consumers.navigation().is_walkable([108.0, 8.0]));
    assert!(consumers.occlusion().is_occluded([90.0, 8.0], [120.0, 8.0]));
}

/// Winding normalization and holes (single hole, two holes, island inside a hole, and CW-authored
/// outer shells) behave consistently across physics, navigation, and occlusion.
#[test]
fn kib_polygon_runtime_consumers_holes_and_winding_normalization() {
    // 1. Standalone CW outer ring normalizes to CCW.
    let cw_outer = vec![[0.0, 0.0], [0.0, 16.0], [16.0, 16.0], [16.0, 0.0]];
    assert!(signed_area_2d(&cw_outer) < 0.0);
    let norm = NormalizedPolygon::new(cw_outer, vec![]).expect("normalizes CW outer");
    assert!(signed_area_2d(norm.outer()) > 0.0, "outer must be normalized CCW");
    assert!((norm.area() - 256.0).abs() < 1e-3);

    // 2. Outer ring [0..20]x[0..20] with TWO disjoint holes + an island inside the first hole,
    // all fed as raw rings with mixed winding through `from_rings` (matching tile_data storage).
    let outer = vec![[0.0, 0.0], [20.0, 0.0], [20.0, 20.0], [0.0, 20.0]]; // CCW, area 400
    let hole1_ccw = vec![[2.0, 2.0], [10.0, 2.0], [10.0, 18.0], [2.0, 18.0]]; // wrong winding (CCW), area 128
    let hole2_cw = vec![[12.0, 4.0], [12.0, 16.0], [18.0, 16.0], [18.0, 4.0]]; // CW, area 72
    let island_cw = vec![[4.0, 6.0], [4.0, 14.0], [8.0, 14.0], [8.0, 6.0]]; // depth 2 island, area 32

    let shells = NormalizedPolygon::from_rings(&[outer, hole1_ccw, hole2_cw, island_cw])
        .expect("classify nested rings");
    assert_eq!(shells.len(), 2, "outer shell with 2 holes + 1 depth-2 island");

    let main_shell = shells
        .iter()
        .find(|p| p.holes().len() == 2)
        .expect("outer shell carries both holes");
    assert!(signed_area_2d(main_shell.outer()) > 0.0, "outer CCW");
    for h in main_shell.holes() {
        assert!(signed_area_2d(h) < 0.0, "each hole must be CW");
    }
    assert!((main_shell.area() - 200.0).abs() < 1e-2, "400 - 128 - 72 = 200");
    let tris = main_shell.triangulate().expect("triangulate with 2 holes");
    let tri_area: f64 = tris.iter().map(|t| signed_area_2d(t)).sum();
    assert!((tri_area - 200.0).abs() < 1e-2, "tri area {tri_area} != 200");
    for t in &tris {
        assert!(signed_area_2d(t) > 0.0, "every triangle must be CCW");
    }

    // 3. End-to-end runtime tilemap test with an outer square + inner hole on all three consumers.
    let mut app = App::new();
    app.add_plugins((MinimalPlugins, ScenePlugin, Sprite2dPlugin));
    let mut def = TileDef {
        id: 0,
        collision: TileCollision::Solid,
        ..TileDef::default()
    };
    let tile_rings = vec![
        rect_tile_pixels(0.0, 0.0, 16.0, 16.0),
        rect_tile_pixels(4.0, 4.0, 12.0, 12.0),
    ];
    for kind in TileShapeKind::ALL {
        set_tile_polygons(&mut def, kind, &tile_rings).expect("set ring + hole");
    }
    app.world_mut().resource_mut::<SpriteAssets>().insert_tilemap(
        "maps/hole.tilemap.ron",
        cooked_map(1, 1, 16, 16, Orientation::Orthogonal, vec![def], vec![1]),
    );
    app.world_mut()
        .spawn((TileMap::new("maps/hole.tilemap.ron"), Transform::default()));
    app.update();

    let consumers = app.world().resource::<TilePolygonConsumers>();
    // Physics: wall ring at (2, 8) is solid; center hole (8, 8) is NOT solid.
    let phys = consumers.physics();
    assert!(phys.contains_point([2.0, 8.0]).is_some());
    assert!(
        phys.contains_point([8.0, 8.0]).is_none(),
        "hole interior must not be solid"
    );
    assert_eq!(
        phys.overlap_aabb([6.0, 6.0], [10.0, 10.0]).len(),
        0,
        "box strictly inside hole does not overlap"
    );
    // Ray starting inside hole (8, 8) going +X hits hole's right wall at x = 12 with normal (-1, 0).
    let hole_hit = phys
        .raycast([8.0, 8.0], [1.0, 0.0], 10.0)
        .expect("ray from hole hits inner wall");
    assert!(
        (hole_hit.distance - 4.0).abs() < 1e-3,
        "dist={}",
        hole_hit.distance
    );
    assert!(
        (hole_hit.normal[0] + 1.0).abs() < 1e-3 && hole_hit.normal[1].abs() < 1e-3,
        "hole wall normal points into hole (-1, 0), got {:?}",
        hole_hit.normal
    );

    // Navigation: walkable in the border ring, NOT walkable inside hole, path routes around hole!
    let nav = consumers.navigation();
    assert!(nav.is_walkable([2.0, 8.0]));
    assert!(nav.is_walkable([14.0, 8.0]));
    assert!(!nav.is_walkable([8.0, 8.0]), "hole is not walkable");
    let path = nav
        .find_path([2.0, 8.0], [14.0, 8.0])
        .expect("path routes around inner hole");
    assert!(path.len() >= 3, "path must detour around the hole: {path:?}");
    for pt in &path {
        let in_hole = pt[0] > 4.05 && pt[0] < 11.95 && pt[1] > 4.05 && pt[1] < 11.95;
        assert!(!in_hole, "path waypoint {pt:?} entered hole");
    }

    // Occlusion: light inside the hole is occluded from points outside the hole wall.
    let occ = consumers.occlusion();
    assert_eq!(occ.segment_count(), 8, "4 outer edges + 4 hole edges");
    assert!(occ.is_occluded([8.0, 8.0], [14.0, 8.0]));
    assert!(
        !occ.is_occluded([6.0, 8.0], [10.0, 8.0]),
        "both inside hole, clear line of sight"
    );
}

/// All 8 GID flip/rotation combinations transform tile polygons to the exact world location while
/// maintaining canonical CCW outer / CW hole winding.
#[test]
fn kib_polygon_runtime_consumers_all_tile_flips_preserve_winding_and_position() {
    // Asymmetric triangle in top-left corner of a 16x16 tile (+Y down): (1,1), (5,1), (1,3).
    let tri = vec![[1.0, 1.0], [5.0, 1.0], [1.0, 3.0]];
    let all_flags = [
        0,
        FLIP_X_BIT,
        FLIP_Y_BIT,
        FLIP_X_BIT | FLIP_Y_BIT,
        FLIP_DIAGONAL_BIT,
        FLIP_DIAGONAL_BIT | FLIP_X_BIT,
        FLIP_DIAGONAL_BIT | FLIP_Y_BIT,
        FLIP_DIAGONAL_BIT | FLIP_X_BIT | FLIP_Y_BIT,
    ];

    for raw_bits in all_flags {
        let mut app = App::new();
        app.add_plugins((MinimalPlugins, ScenePlugin, Sprite2dPlugin));
        let mut def = TileDef {
            id: 0,
            collision: TileCollision::Solid,
            ..TileDef::default()
        };
        set_tile_polygons(&mut def, TileShapeKind::Collision, std::slice::from_ref(&tri)).expect("set");
        app.world_mut().resource_mut::<SpriteAssets>().insert_tilemap(
            "maps/flip.tilemap.ron",
            cooked_map(
                1,
                1,
                16,
                16,
                Orientation::Orthogonal,
                vec![def],
                vec![1 | raw_bits],
            ),
        );
        let map_entity = app
            .world_mut()
            .spawn((TileMap::new("maps/flip.tilemap.ron"), Transform::default()))
            .id();
        app.update();

        let consumers = app.world().resource::<TilePolygonConsumers>();
        let entries = consumers.physics().entries_for_map(map_entity);
        assert_eq!(entries.len(), 1, "flags={raw_bits:#x}");
        let area = signed_area_2d(entries[0].polygon.outer());
        assert!(
            area > 0.0 && (area - 4.0).abs() < 1e-3,
            "flags={raw_bits:#x}: canonical CCW area expected 4.0, got {area}"
        );
        // Check flip_x specifically moves centroid from x ~ 2.33 to x ~ 13.67.
        if raw_bits == FLIP_X_BIT {
            assert!(
                entries[0].polygon.aabb().min[0] > 10.0,
                "flip_x must mirror to right half: {:?}",
                entries[0].polygon.aabb()
            );
        }
    }
}

/// Edit lifecycle (steady state, cell edits, polygon edits, transform move, visibility toggle,
/// despawn) keeps registrations exact with zero duplicates and zero per-frame re-sync churn.
#[test]
fn kib_polygon_runtime_consumers_edit_lifecycle_and_no_duplicate_registration() {
    let mut app = App::new();
    app.add_plugins((MinimalPlugins, ScenePlugin, Sprite2dPlugin));

    let mut def = TileDef {
        id: 0,
        collision: TileCollision::Solid,
        ..TileDef::default()
    };
    let sq = rect_tile_pixels(0.0, 0.0, 16.0, 16.0);
    for kind in TileShapeKind::ALL {
        set_tile_polygons(&mut def, kind, std::slice::from_ref(&sq)).expect("set");
    }

    app.world_mut().resource_mut::<SpriteAssets>().insert_tilemap(
        "maps/life.tilemap.ron",
        cooked_map(2, 1, 16, 16, Orientation::Orthogonal, vec![def], vec![1, 0]),
    );
    let map_entity = app
        .world_mut()
        .spawn((TileMap::new("maps/life.tilemap.ron"), Transform::default()))
        .id();

    app.update();
    let gen_after_load = {
        let c = app.world().resource::<TilePolygonConsumers>();
        assert_eq!(c.physics().entry_count(), 1);
        assert_eq!(c.navigation().entry_count(), 1);
        assert_eq!(c.occlusion().entry_count(), 1);
        c.sync_generation()
    };
    assert!(gen_after_load >= 1);

    // Steady-state frames: no duplicate registrations, no generation churn.
    for _ in 0..5 {
        app.update();
    }
    {
        let c = app.world().resource::<TilePolygonConsumers>();
        assert_eq!(
            c.sync_generation(),
            gen_after_load,
            "steady frames must not re-sync"
        );
        assert_eq!(c.physics().entry_count(), 1);
        assert_eq!(c.navigation().entry_count(), 1);
        assert_eq!(c.occlusion().entry_count(), 1);
    }

    // Paint second cell (1, 0): count goes from 1 -> 2, no duplicates.
    {
        let mut assets = app.world_mut().resource_mut::<SpriteAssets>();
        let map = assets.tilemap_mut("maps/life.tilemap.ron").expect("map mut");
        assert!(map.set_tile(0, 1, 0, 1));
    }
    app.update();
    {
        let c = app.world().resource::<TilePolygonConsumers>();
        assert_eq!(c.physics().entry_count(), 2);
        assert_eq!(c.navigation().entry_count(), 2);
        assert_eq!(c.occlusion().entry_count(), 2);
        assert!(c.physics().contains_point([24.0, 8.0]).is_some());
    }

    // Move the TileMap entity by (+100, +50): old coordinates empty, new coordinates populated.
    if let Some(mut tf) = app.world_mut().get_mut::<Transform>(map_entity) {
        tf.translation = Vec3::new(100.0, 50.0, 0.0);
    }
    app.update();
    {
        let c = app.world().resource::<TilePolygonConsumers>();
        assert_eq!(c.physics().entry_count(), 2, "move must replace, never duplicate");
        assert!(c.physics().contains_point([8.0, 8.0]).is_none());
        assert!(c.physics().contains_point([108.0, 58.0]).is_some());
        assert!(c.navigation().is_walkable([124.0, 58.0]));
        assert!(c.occlusion().is_occluded([95.0, 58.0], [140.0, 58.0]));
    }

    // Hide the TileMap: all entries cleared.
    if let Some(mut tm) = app.world_mut().get_mut::<TileMap>(map_entity) {
        tm.visible = false;
    }
    app.update();
    {
        let c = app.world().resource::<TilePolygonConsumers>();
        assert_eq!(c.physics().entry_count(), 0);
        assert_eq!(c.navigation().entry_count(), 0);
        assert_eq!(c.occlusion().entry_count(), 0);
    }

    // Show again: restored with exact count 2.
    if let Some(mut tm) = app.world_mut().get_mut::<TileMap>(map_entity) {
        tm.visible = true;
    }
    app.update();
    {
        let c = app.world().resource::<TilePolygonConsumers>();
        assert_eq!(c.physics().entry_count(), 2);
        assert_eq!(c.navigation().entry_count(), 2);
        assert_eq!(c.occlusion().entry_count(), 2);
    }

    // Edit polygons in-place to clear Collision while keeping Navigation & Occlusion.
    {
        let mut assets = app.world_mut().resource_mut::<SpriteAssets>();
        let map = assets.tilemap_mut("maps/life.tilemap.ron").expect("map mut");
        let def_mut = &mut map.tilesets[0].tiles[0];
        set_tile_polygons(def_mut, TileShapeKind::Collision, &[]).expect("clear collision");
    }
    app.update();
    {
        let c = app.world().resource::<TilePolygonConsumers>();
        assert_eq!(c.physics().entry_count(), 0);
        assert_eq!(c.navigation().entry_count(), 2);
        assert_eq!(c.occlusion().entry_count(), 2);
    }

    // Despawn entity: zero leaked entries anywhere.
    app.world_mut().despawn(map_entity);
    app.update();
    {
        let c = app.world().resource::<TilePolygonConsumers>();
        assert_eq!(c.physics().entry_count(), 0);
        assert_eq!(c.navigation().entry_count(), 0);
        assert_eq!(c.occlusion().entry_count(), 0);
    }
}

/// Invalid polygons (self-intersecting, degenerate, non-finite, hole outside outer, overlapping
/// holes, corrupt tile property) are refused cleanly and roll back to the last valid consumer state.
#[test]
fn kib_polygon_runtime_consumers_refusal_and_rollback_on_invalid_polygons() {
    // Direct geometry refusals.
    assert_eq!(
        NormalizedPolygon::new(vec![[0.0, 0.0], [16.0, 16.0], [16.0, 0.0], [0.0, 16.0]], vec![]),
        Err(PolygonConsumerError::SelfIntersectingPolygon)
    );
    assert_eq!(
        NormalizedPolygon::new(vec![[0.0, 0.0], [8.0, 0.0], [16.0, 0.0]], vec![]),
        Err(PolygonConsumerError::DegeneratePolygon)
    );
    assert_eq!(
        NormalizedPolygon::new(vec![[f32::NAN, 0.0], [1.0, 0.0], [1.0, 1.0]], vec![]),
        Err(PolygonConsumerError::BadCoordinate)
    );
    assert_eq!(
        NormalizedPolygon::new(
            vec![[0.0, 0.0], [10.0, 0.0], [10.0, 10.0], [0.0, 10.0]],
            vec![vec![[8.0, 2.0], [14.0, 2.0], [14.0, 8.0], [8.0, 8.0]]],
        ),
        Err(PolygonConsumerError::HoleOutsideOuter)
    );
    assert_eq!(
        NormalizedPolygon::new(
            vec![[0.0, 0.0], [20.0, 0.0], [20.0, 20.0], [0.0, 20.0]],
            vec![
                vec![[2.0, 2.0], [12.0, 2.0], [12.0, 12.0], [2.0, 12.0]],
                vec![[8.0, 8.0], [18.0, 8.0], [18.0, 18.0], [8.0, 18.0]],
            ],
        ),
        Err(PolygonConsumerError::IntersectingHoles)
    );

    // Producer-to-consumer rollback in ECS: valid tilemap synced first, then corrupt edit refused.
    let mut app = App::new();
    app.add_plugins((MinimalPlugins, ScenePlugin, Sprite2dPlugin));
    let mut def = TileDef {
        id: 0,
        collision: TileCollision::Solid,
        ..TileDef::default()
    };
    let sq = rect_tile_pixels(0.0, 0.0, 16.0, 16.0);
    for kind in TileShapeKind::ALL {
        set_tile_polygons(&mut def, kind, std::slice::from_ref(&sq)).expect("set");
    }
    app.world_mut().resource_mut::<SpriteAssets>().insert_tilemap(
        "maps/rollback.tilemap.ron",
        cooked_map(1, 1, 16, 16, Orientation::Orthogonal, vec![def], vec![1]),
    );
    app.world_mut()
        .spawn((TileMap::new("maps/rollback.tilemap.ron"), Transform::default()));
    app.update();
    assert_eq!(
        app.world()
            .resource::<TilePolygonConsumers>()
            .physics()
            .entry_count(),
        1
    );

    // Inject corrupt collision polygon property; physics must roll back (keep previous valid entry)
    // and record a diagnostic, while nav and occlusion remain valid.
    {
        let mut assets = app.world_mut().resource_mut::<SpriteAssets>();
        let map = assets.tilemap_mut("maps/rollback.tilemap.ron").expect("map mut");
        map.tilesets[0].tiles[0].properties.insert(
            COLLISION_POLYGONS_KEY.into(),
            PropertyValue::String("0,0 1,0".into()),
        );
    }
    app.update();
    {
        let c = app.world().resource::<TilePolygonConsumers>();
        assert_eq!(
            c.diagnostics().len(),
            1,
            "corrupt collision polygon must produce a diagnostic"
        );
        assert_eq!(c.diagnostics()[0].kind, TileShapeKind::Collision);
        assert_eq!(
            c.physics().entry_count(),
            1,
            "invalid edit must roll back and retain prior valid physics registration"
        );
        assert!(c.physics().contains_point([8.0, 8.0]).is_some());
        assert_eq!(c.navigation().entry_count(), 1);
        assert_eq!(c.occlusion().entry_count(), 1);
    }

    // Repair collision polygon to a smaller 8x8 square: diagnostic clears and new shape commits.
    {
        let mut assets = app.world_mut().resource_mut::<SpriteAssets>();
        let map = assets.tilemap_mut("maps/rollback.tilemap.ron").expect("map mut");
        set_tile_polygons(
            &mut map.tilesets[0].tiles[0],
            TileShapeKind::Collision,
            &[rect_tile_pixels(0.0, 0.0, 8.0, 8.0)],
        )
        .expect("valid repair");
    }
    app.update();
    {
        let c = app.world().resource::<TilePolygonConsumers>();
        assert!(c.diagnostics().is_empty(), "diagnostic clears after valid edit");
        assert_eq!(c.physics().entry_count(), 1);
        assert!(c.physics().contains_point([4.0, 12.0]).is_some());
        assert!(c.physics().contains_point([12.0, 4.0]).is_none());
    }
}

/// Non-orthogonal maps (isometric, staggered, hexagonal) and multi-chunk maps (cells spanning
/// different 16x16 chunks) project polygons to accurate world coordinates and chunk keys.
#[test]
fn kib_polygon_runtime_consumers_non_orthogonal_orientations_and_chunks() {
    // 1. Multi-chunk orthogonal map (32x32): tiles at (0,0) -> chunk [0,0] and (20,18) -> chunk [1,1].
    let mut app = App::new();
    app.add_plugins((MinimalPlugins, ScenePlugin, Sprite2dPlugin));
    let mut def = TileDef {
        id: 0,
        collision: TileCollision::Solid,
        ..TileDef::default()
    };
    set_tile_polygons(
        &mut def,
        TileShapeKind::Collision,
        &[rect_tile_pixels(0.0, 0.0, 16.0, 16.0)],
    )
    .expect("set");
    let mut data = vec![0u32; 32 * 32];
    data[0] = 1;
    data[(18 * 32 + 20) as usize] = 1;
    app.world_mut().resource_mut::<SpriteAssets>().insert_tilemap(
        "maps/chunks.tilemap.ron",
        cooked_map(32, 32, 16, 16, Orientation::Orthogonal, vec![def.clone()], data),
    );
    let entity = app
        .world_mut()
        .spawn((TileMap::new("maps/chunks.tilemap.ron"), Transform::default()))
        .id();
    app.update();

    let phys = app.world().resource::<TilePolygonConsumers>().physics();
    assert_eq!(phys.entry_count(), 2);
    assert_eq!(phys.chunk_count(), 2);
    assert_eq!(
        phys.chunks_for_map(entity),
        vec![
            [0, 0],
            [(20 / POLYGON_CHUNK_SIZE) as i32, (18 / POLYGON_CHUNK_SIZE) as i32]
        ]
    );

    // 2. Isometric + Hexagonal orientations place polygons inside each cell's world rect.
    for orientation in [
        Orientation::Isometric,
        Orientation::Staggered {
            axis: StaggerAxis::Y,
            index: StaggerIndex::Odd,
        },
        Orientation::Hexagonal {
            axis: StaggerAxis::Y,
            index: StaggerIndex::Odd,
            side_length: 8,
        },
    ] {
        let mut iso_app = App::new();
        iso_app.add_plugins((MinimalPlugins, ScenePlugin, Sprite2dPlugin));
        let cooked = cooked_map(2, 2, 32, 16, orientation, vec![def.clone()], vec![0, 0, 1, 0]);
        let (rect_min, _) = cooked.map.tile_world_rect(0, 1);
        iso_app
            .world_mut()
            .resource_mut::<SpriteAssets>()
            .insert_tilemap("maps/oriented.tilemap.ron", cooked);
        iso_app
            .world_mut()
            .spawn((TileMap::new("maps/oriented.tilemap.ron"), Transform::default()));
        iso_app.update();
        let p = iso_app.world().resource::<TilePolygonConsumers>().physics();
        assert_eq!(p.entry_count(), 1, "{orientation:?}");
        // Tile pixel rect [0..16]x[0..16] inside 32x16 tile maps to [rect_min.x..+16] x [rect_min.y..+16].
        let probe = [rect_min[0] as f32 + 8.0, rect_min[1] as f32 + 8.0];
        assert!(
            p.contains_point(probe).is_some(),
            "{orientation:?} probe {probe:?}"
        );
    }
}

/// Custom adapter registration refuses duplicates (both built-in and custom IDs), receives initial
/// and edit syncs, rolls back atomically on adapter error, and cleans up on despawn/unregister.
#[test]
fn kib_polygon_runtime_consumers_custom_adapter_lifecycle_and_duplicate_refusal() {
    let mut app = App::new();
    app.add_plugins((MinimalPlugins, ScenePlugin, Sprite2dPlugin));

    let state = Arc::new(Mutex::new(RecordingAdapterState::default()));
    {
        let mut consumers = app.world_mut().resource_mut::<TilePolygonConsumers>();
        // Built-in IDs cannot be duplicated.
        for builtin in [PHYSICS_ADAPTER_ID, NAVIGATION_ADAPTER_ID, OCCLUSION_ADAPTER_ID] {
            let dup = RecordingAdapter {
                id: builtin.into(),
                kinds: vec![TileShapeKind::Collision],
                state: Arc::clone(&state),
            };
            assert_eq!(
                consumers.register_adapter(Box::new(dup)),
                Err(PolygonConsumerError::DuplicateAdapter(builtin.into()))
            );
        }

        // Register custom adapter once -> succeeds; second time -> DuplicateAdapter error.
        let adapter = RecordingAdapter {
            id: "game.custom_polygon_hook".into(),
            kinds: vec![TileShapeKind::Collision, TileShapeKind::Occlusion],
            state: Arc::clone(&state),
        };
        consumers
            .register_adapter(Box::new(adapter))
            .expect("first register");
        let dup_custom = RecordingAdapter {
            id: "game.custom_polygon_hook".into(),
            kinds: vec![TileShapeKind::Collision],
            state: Arc::clone(&state),
        };
        assert_eq!(
            consumers.register_adapter(Box::new(dup_custom)),
            Err(PolygonConsumerError::DuplicateAdapter(
                "game.custom_polygon_hook".into()
            ))
        );
    }

    let mut def = TileDef {
        id: 0,
        collision: TileCollision::Solid,
        ..TileDef::default()
    };
    let sq = rect_tile_pixels(0.0, 0.0, 16.0, 16.0);
    set_tile_polygons(&mut def, TileShapeKind::Collision, std::slice::from_ref(&sq)).expect("col");
    set_tile_polygons(&mut def, TileShapeKind::Occlusion, std::slice::from_ref(&sq)).expect("occ");

    app.world_mut().resource_mut::<SpriteAssets>().insert_tilemap(
        "maps/custom.tilemap.ron",
        cooked_map(1, 1, 16, 16, Orientation::Orthogonal, vec![def], vec![1]),
    );
    let map_entity = app
        .world_mut()
        .spawn((TileMap::new("maps/custom.tilemap.ron"), Transform::default()))
        .id();
    app.update();

    {
        let guard = state.lock().expect("lock");
        assert_eq!(
            guard.sync_calls, 2,
            "called once for Collision and once for Occlusion"
        );
        assert_eq!(
            guard.last_counts.get(&(map_entity, TileShapeKind::Collision)),
            Some(&1)
        );
        assert_eq!(
            guard.last_counts.get(&(map_entity, TileShapeKind::Occlusion)),
            Some(&1)
        );
    }

    // Adapter refusal rolls back the built-in consumer too when `sync_map_entries` fails.
    state.lock().expect("lock").fail_on_sync = true;
    {
        let mut consumers = app.world_mut().resource_mut::<TilePolygonConsumers>();
        let err = consumers.sync_map_entries(map_entity, TileShapeKind::Collision, &[]);
        assert_eq!(err, Err(PolygonConsumerError::TriangulationFailed));
        assert_eq!(
            consumers.physics().entry_count(),
            1,
            "failed custom adapter must roll back built-in physics consumer"
        );
    }
    state.lock().expect("lock").fail_on_sync = false;

    // Despawn notifies custom adapter.
    app.world_mut().despawn(map_entity);
    app.update();
    assert_eq!(state.lock().expect("lock").remove_calls, 1);

    // Unregister custom adapter and refuse unknown unregister.
    {
        let mut consumers = app.world_mut().resource_mut::<TilePolygonConsumers>();
        consumers
            .unregister_adapter("game.custom_polygon_hook")
            .expect("unregister");
        assert_eq!(
            consumers.unregister_adapter("game.custom_polygon_hook"),
            Err(PolygonConsumerError::UnknownAdapter(
                "game.custom_polygon_hook".into()
            ))
        );
    }
}

/// Layer property `regia.casts_shadows = false` suppresses occlusion polygons on that layer while
/// keeping collision and navigation polygons active (spec 86 § 16.3).
#[test]
fn kib_polygon_runtime_consumers_layer_casts_shadows_false_skips_occlusion_only() {
    let mut app = App::new();
    app.add_plugins((MinimalPlugins, ScenePlugin, Sprite2dPlugin));

    let mut def = TileDef {
        id: 0,
        collision: TileCollision::Solid,
        ..TileDef::default()
    };
    let sq = rect_tile_pixels(0.0, 0.0, 16.0, 16.0);
    for kind in TileShapeKind::ALL {
        set_tile_polygons(&mut def, kind, std::slice::from_ref(&sq)).expect("set");
    }

    let mut cooked = cooked_map(1, 1, 16, 16, Orientation::Orthogonal, vec![def], vec![1]);
    if let MapLayer::Tiles(layer) = &mut cooked.map.layers[0] {
        layer
            .properties
            .insert(CASTS_SHADOWS_KEY.into(), PropertyValue::Bool(false));
    }
    app.world_mut()
        .resource_mut::<SpriteAssets>()
        .insert_tilemap("maps/noshadow.tilemap.ron", cooked);
    app.world_mut()
        .spawn((TileMap::new("maps/noshadow.tilemap.ron"), Transform::default()));
    app.update();

    let consumers = app.world().resource::<TilePolygonConsumers>();
    assert_eq!(consumers.physics().entry_count(), 1);
    assert_eq!(consumers.navigation().entry_count(), 1);
    assert_eq!(consumers.occlusion().entry_count(), 0);
}

/// Duplicate rings collapse cleanly without duplicate registration, negative entity scale keeps
/// canonical CCW/CW winding, OneWay tiles keep their collision kind, `nearest_walkable` projects
/// points from inside a hole to the hole wall, and multi-kind `sync_authored_polygon` rolls back
/// all kinds if any consumer adapter fails.
#[test]
fn kib_polygon_runtime_consumers_duplicate_rings_negative_scale_and_one_way() {
    // 1. Duplicate identical ring (and its reversed-winding twin) collapses to 1 polygon.
    let sq_ccw = vec![[0.0, 0.0], [16.0, 0.0], [16.0, 16.0], [0.0, 16.0]];
    let sq_cw = vec![[0.0, 0.0], [0.0, 16.0], [16.0, 16.0], [16.0, 0.0]];
    let hole = vec![[4.0, 4.0], [12.0, 4.0], [12.0, 12.0], [4.0, 12.0]];
    let deduped = NormalizedPolygon::from_rings(&[sq_ccw.clone(), sq_cw, hole.clone(), hole])
        .expect("deduplicates rings");
    assert_eq!(
        deduped.len(),
        1,
        "duplicate outer and hole rings must not create duplicates"
    );
    assert_eq!(deduped[0].holes().len(), 1);
    assert!((deduped[0].area() - 192.0).abs() < 1e-2);

    // 2. Negative X scale on TileMap flips world coordinates while preserving CCW outer / CW hole
    // winding and OneWay collision kind.
    let mut app = App::new();
    app.add_plugins((MinimalPlugins, ScenePlugin, Sprite2dPlugin));
    let mut def = TileDef {
        id: 0,
        collision: TileCollision::OneWay,
        ..TileDef::default()
    };
    let tile_rings = vec![
        rect_tile_pixels(0.0, 0.0, 16.0, 16.0),
        rect_tile_pixels(4.0, 4.0, 12.0, 12.0),
    ];
    for kind in TileShapeKind::ALL {
        set_tile_polygons(&mut def, kind, &tile_rings).expect("set");
    }
    app.world_mut().resource_mut::<SpriteAssets>().insert_tilemap(
        "maps/mirrored_tf.tilemap.ron",
        cooked_map(1, 1, 16, 16, Orientation::Orthogonal, vec![def], vec![1]),
    );
    let map_entity = app
        .world_mut()
        .spawn((
            TileMap::new("maps/mirrored_tf.tilemap.ron"),
            Transform {
                scale: Vec3::new(-1.0, 1.0, 1.0),
                ..Transform::default()
            },
        ))
        .id();
    app.update();

    let consumers = app.world().resource::<TilePolygonConsumers>();
    let entries = consumers.physics().entries_for_map(map_entity);
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].collision, TileCollision::OneWay);
    assert!(
        signed_area_2d(entries[0].polygon.outer()) > 0.0,
        "mirrored outer stays CCW"
    );
    assert!(
        signed_area_2d(&entries[0].polygon.holes()[0]) < 0.0,
        "mirrored hole stays CW"
    );
    // Mirrored X moves [0..16] to [-16..0]; hole is [-12..-4] x [4..12].
    assert!(consumers.physics().contains_point([-2.0, 8.0]).is_some());
    assert!(consumers.physics().contains_point([-8.0, 8.0]).is_none());
    let hit = consumers
        .physics()
        .raycast([-8.0, 8.0], [1.0, 0.0], 10.0)
        .expect("ray from mirrored hole hits inner wall");
    assert_eq!(hit.collision, TileCollision::OneWay);
    assert!((hit.distance - 4.0).abs() < 1e-3);

    // `nearest_walkable` projects (-8, 8) (center of hole) onto the hole boundary at distance 4.
    let nearest = consumers
        .navigation()
        .nearest_walkable([-8.0, 8.0])
        .expect("nearest walkable point");
    let d = ((nearest[0] + 8.0).powi(2) + (nearest[1] - 8.0).powi(2)).sqrt();
    assert!(
        (d - 4.0).abs() < 1e-2,
        "expected distance 4 to hole edge, got {d} at {nearest:?}"
    );

    // 3. `sync_authored_polygon` deduplicates repeated kinds and rolls back earlier kinds on error.
    let solo = app.world_mut().spawn_empty().id();
    let state = Arc::new(Mutex::new(RecordingAdapterState {
        fail_on_sync: true,
        ..RecordingAdapterState::default()
    }));
    {
        let mut c = app.world_mut().resource_mut::<TilePolygonConsumers>();
        c.register_adapter(Box::new(RecordingAdapter {
            id: "game.fail_nav".into(),
            kinds: vec![TileShapeKind::Navigation],
            state: Arc::clone(&state),
        }))
        .expect("register");
        assert_eq!(
            c.adapter_ids(),
            vec![
                "game.fail_nav",
                NAVIGATION_ADAPTER_ID,
                OCCLUSION_ADAPTER_ID,
                PHYSICS_ADAPTER_ID,
            ]
        );
        let poly = NormalizedPolygon::new(sq_ccw, vec![]).expect("square");
        let err = c.sync_authored_polygon(
            solo,
            poly,
            TileCollision::Solid,
            &[
                TileShapeKind::Collision,
                TileShapeKind::Collision,
                TileShapeKind::Navigation,
            ],
        );
        assert_eq!(err, Err(PolygonConsumerError::TriangulationFailed));
        // Collision must have been rolled back when Navigation failed.
        assert!(
            c.physics().entries_for_map(solo).is_empty(),
            "Collision must roll back when Navigation fails in sync_authored_polygon"
        );
        assert!(c.navigation().entries_for_map(solo).is_empty());
    }
}

/// Despawning several tilemaps in one frame notifies adapters in `Entity` order.
/// `TilePolygonSyncState` stores maps in a `HashMap`, whose iteration order is not stable.
#[test]
fn kib_polygon_runtime_consumers_despawn_order_follows_entity() {
    let mut app = App::new();
    app.add_plugins((MinimalPlugins, ScenePlugin, Sprite2dPlugin));
    let state = Arc::new(Mutex::new(RecordingAdapterState::default()));
    app.world_mut()
        .resource_mut::<TilePolygonConsumers>()
        .register_adapter(Box::new(RecordingAdapter {
            id: "game.despawn_order".into(),
            kinds: vec![TileShapeKind::Collision],
            state: Arc::clone(&state),
        }))
        .expect("register");

    let mut def = TileDef {
        id: 0,
        collision: TileCollision::Solid,
        ..TileDef::default()
    };
    set_tile_polygons(
        &mut def,
        TileShapeKind::Collision,
        &[rect_tile_pixels(0.0, 0.0, 16.0, 16.0)],
    )
    .expect("set");
    app.world_mut().resource_mut::<SpriteAssets>().insert_tilemap(
        "maps/order.tilemap.ron",
        cooked_map(1, 1, 16, 16, Orientation::Orthogonal, vec![def], vec![1]),
    );

    let mut ids = Vec::new();
    for _ in 0..8 {
        ids.push(
            app.world_mut()
                .spawn((TileMap::new("maps/order.tilemap.ron"), Transform::default()))
                .id(),
        );
    }
    app.update();
    assert_eq!(
        app.world()
            .resource::<TilePolygonConsumers>()
            .physics()
            .entry_count(),
        8
    );

    for id in &ids {
        app.world_mut().despawn(*id);
    }
    app.update();
    ids.sort_unstable();
    let removed = state.lock().expect("lock").removed.clone();
    assert_eq!(removed, ids, "despawn notifications must follow Entity order");
    assert_eq!(
        app.world()
            .resource::<TilePolygonConsumers>()
            .physics()
            .entry_count(),
        0
    );
}

/// A transform change in the same frame as a rejected collision edit keeps the last
/// committed physics snapshot, and a later valid edit republishes at the new pose.
#[test]
fn kib_polygon_runtime_consumers_invalid_edit_then_repair_follows_transform() {
    let mut app = App::new();
    app.add_plugins((MinimalPlugins, ScenePlugin, Sprite2dPlugin));
    let mut def = TileDef {
        id: 0,
        collision: TileCollision::Solid,
        ..TileDef::default()
    };
    set_tile_polygons(
        &mut def,
        TileShapeKind::Collision,
        &[rect_tile_pixels(0.0, 0.0, 16.0, 16.0)],
    )
    .expect("set");
    app.world_mut().resource_mut::<SpriteAssets>().insert_tilemap(
        "maps/repair-move.tilemap.ron",
        cooked_map(1, 1, 16, 16, Orientation::Orthogonal, vec![def], vec![1]),
    );
    let map_entity = app
        .world_mut()
        .spawn((TileMap::new("maps/repair-move.tilemap.ron"), Transform::default()))
        .id();
    app.update();
    assert!(
        app.world()
            .resource::<TilePolygonConsumers>()
            .physics()
            .contains_point([8.0, 8.0])
            .is_some()
    );

    if let Some(mut tf) = app.world_mut().get_mut::<Transform>(map_entity) {
        tf.translation = Vec3::new(100.0, 0.0, 0.0);
    }
    {
        let mut assets = app.world_mut().resource_mut::<SpriteAssets>();
        let map = assets
            .tilemap_mut("maps/repair-move.tilemap.ron")
            .expect("map mut");
        map.tilesets[0].tiles[0].properties.insert(
            COLLISION_POLYGONS_KEY.into(),
            PropertyValue::String("0,0 1,0".into()),
        );
    }
    app.update();
    {
        let c = app.world().resource::<TilePolygonConsumers>();
        assert_eq!(c.diagnostics().len(), 1);
        assert!(
            c.physics().contains_point([8.0, 8.0]).is_some(),
            "rejected edit keeps the last committed physics snapshot"
        );
        assert!(c.physics().contains_point([108.0, 8.0]).is_none());
    }

    {
        let mut assets = app.world_mut().resource_mut::<SpriteAssets>();
        let map = assets
            .tilemap_mut("maps/repair-move.tilemap.ron")
            .expect("map mut");
        set_tile_polygons(
            &mut map.tilesets[0].tiles[0],
            TileShapeKind::Collision,
            &[rect_tile_pixels(0.0, 0.0, 16.0, 16.0)],
        )
        .expect("repair");
    }
    app.update();
    {
        let c = app.world().resource::<TilePolygonConsumers>();
        assert!(c.diagnostics().is_empty(), "repair clears the diagnostic");
        assert!(
            c.physics().contains_point([108.0, 8.0]).is_some(),
            "repaired polygons follow the transform that landed with the rejected edit"
        );
        assert!(c.physics().contains_point([8.0, 8.0]).is_none());
    }
}
