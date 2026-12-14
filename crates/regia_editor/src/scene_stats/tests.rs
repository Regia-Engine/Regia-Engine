// SPDX-License-Identifier: MPL-2.0
use std::path::Path;

use regia_core::id::Guid;
use regia_scene::level::{Level, LevelId};
use regia_scene::prelude::Transform;

use super::*;
use crate::visibility::EditorHidden;

fn png_bytes(side: u32) -> Vec<u8> {
    let mut out = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut out, side, side);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().expect("png header");
        writer
            .write_image_data(&vec![120u8; (side * side * 4) as usize])
            .expect("png data");
    }
    out
}

/// A GLB of one node drawing `triangles` triangles with material `Paint`, whose base color is a
/// `side`×`side` PNG embedded in BIN.
fn glb(triangles: usize, side: u32) -> Vec<u8> {
    let floats: Vec<f32> = (0..triangles)
        .flat_map(|i| {
            let z = i as f32;
            [0.0, 0.0, z, 1.0, 0.0, z, 0.0, 1.0, z]
        })
        .collect();
    let mut bin: Vec<u8> = floats.iter().flat_map(|v| v.to_le_bytes()).collect();
    let positions = bin.len();
    let image = png_bytes(side);
    let image_offset = bin.len();
    bin.extend(&image);
    while !bin.len().is_multiple_of(4) {
        bin.push(0);
    }
    let doc = json!({
        "asset": { "version": "2.0" },
        "scene": 0,
        "scenes": [{ "nodes": [0] }],
        "nodes": [{ "name": "rock", "mesh": 0 }],
        "meshes": [{ "primitives": [{ "attributes": { "POSITION": 0 }, "material": 0 }] }],
        "materials": [{ "name": "Paint", "pbrMetallicRoughness": { "baseColorTexture": { "index": 0 } } }],
        "textures": [{ "source": 0 }],
        "images": [{ "bufferView": 1, "mimeType": "image/png" }],
        "accessors": [{ "bufferView": 0, "componentType": 5126, "count": triangles * 3, "type": "VEC3",
                        "min": [0.0, 0.0, 0.0], "max": [1.0, 1.0, triangles.saturating_sub(1) as f32] }],
        "bufferViews": [
            { "buffer": 0, "byteOffset": 0, "byteLength": positions },
            { "buffer": 0, "byteOffset": image_offset, "byteLength": image.len() }
        ],
        "buffers": [{ "byteLength": bin.len() }]
    });
    let mut text = serde_json::to_vec(&doc).expect("json");
    while !text.len().is_multiple_of(4) {
        text.push(b' ');
    }
    let total = 12 + 8 + text.len() + 8 + bin.len();
    let mut out = Vec::new();
    out.extend_from_slice(b"glTF");
    out.extend_from_slice(&2u32.to_le_bytes());
    out.extend_from_slice(&(total as u32).to_le_bytes());
    out.extend_from_slice(&(text.len() as u32).to_le_bytes());
    out.extend_from_slice(b"JSON");
    out.extend_from_slice(&text);
    out.extend_from_slice(&(bin.len() as u32).to_le_bytes());
    out.extend_from_slice(b"BIN\0");
    out.extend_from_slice(&bin);
    out
}

/// The scene the tests measure.
struct Scene {
    world: World,
    rocks: Vec<Entity>,
    sun: Entity,
    lamp: Entity,
    spot: Entity,
    tree: Entity,
}

/// Three rocks (12 triangles, a 32×32 texture), a tree (5 triangles, 16×16), a shadowed sun, an
/// unshadowed point lamp, a shadowed spot and one editor-internal entity that never counts.
fn scene(dir: &Path) -> Scene {
    let rock = dir.join("assets/rock.glb");
    let tree = dir.join("assets/tree.glb");
    std::fs::create_dir_all(dir.join("assets")).expect("dirs");
    regia_test_utils::write_atomic(&rock, &glb(12, 32)).expect("rock");
    regia_test_utils::write_atomic(&tree, &glb(5, 16)).expect("tree");
    let rock = rock.to_string_lossy().into_owned();
    let tree = tree.to_string_lossy().into_owned();
    let mut world = World::new();
    let rocks = (0..3)
        .map(|_| {
            world
                .spawn((Transform::default(), MeshSource::new(&rock, "")))
                .id()
        })
        .collect();
    let tree = world
        .spawn((Transform::default(), MeshSource::new(&tree, "")))
        .id();
    let sun = world
        .spawn(DirectionalLight {
            cast_shadows: true,
            ..DirectionalLight::default()
        })
        .id();
    let lamp = world
        .spawn(PointLight {
            cast_shadows: false,
            ..PointLight::default()
        })
        .id();
    let spot = world
        .spawn(SpotLight {
            cast_shadows: true,
            ..SpotLight::default()
        })
        .id();
    world.spawn((EditorHidden, PointLight::default()));
    Scene {
        world,
        rocks,
        sun,
        lamp,
        spot,
        tree,
    }
}

fn code(result: Result<Value, RpcError>) -> String {
    result
        .expect_err("refused")
        .data
        .and_then(|d| d["code"].as_str().map(str::to_owned))
        .unwrap_or_default()
}

fn call(world: &mut World, name: &str, params: Value) -> Result<Value, RpcError> {
    let (_, handler) = methods()
        .into_iter()
        .find(|(s, _)| s.name == name)
        .unwrap_or_else(|| panic!("{name}"));
    handler(world, &params)
}

/// PRF-12: the four tables cost each row, sort heaviest first and total in the header; editor
/// entities never count.
#[test]
fn scene_stats_tables_cost_rows_and_totals() {
    let dir = regia_test_utils::unique_temp_dir("scene_stats_tables");
    let s = scene(&dir);
    let mut cache = ReportCache::default();
    let stats = measure(&s.world, StatsScope::All, None, &mut cache);

    assert_eq!(stats.meshes.len(), 2);
    let rock = &stats.meshes[0];
    assert!(rock.mesh.ends_with("rock.glb"), "heaviest first: {rock:?}");
    assert_eq!(
        (rock.instances, rock.triangles, rock.triangles_total),
        (3, 12, 36)
    );
    assert_eq!(rock.error, None);
    assert_eq!(rock.entities, s.rocks);
    assert_eq!(
        (stats.meshes[1].triangles_total, stats.meshes[1].entities.clone()),
        (5, vec![s.tree])
    );

    assert_eq!(
        stats.textures.len(),
        2,
        "one image per model file, not per instance"
    );
    assert_eq!((stats.textures[0].width, stats.textures[0].height), (32, 32));
    assert_eq!(stats.textures[0].bytes, 32 * 32 * 4 * 4 / 3);
    assert_eq!(stats.textures[0].slots, vec!["Paint/base_color".to_owned()]);
    assert_eq!(stats.textures[0].entities, s.rocks);

    let lights: Vec<(Entity, &str, u32)> = stats
        .lights
        .iter()
        .map(|l| (l.entity, l.kind, l.shadow_views))
        .collect();
    assert_eq!(
        lights,
        vec![
            (s.sun, "directional", DIRECTIONAL_SHADOW_VIEWS),
            (s.spot, "spot", 1),
            (s.lamp, "point", 0),
        ]
    );
    assert_eq!(stats.lights[0].reach, None);

    assert_eq!(stats.entities.len(), 7, "the editor-internal light is left out");
    assert_eq!(stats.entities[0].triangles, 12);
    assert!(
        stats
            .entities
            .iter()
            .any(|e| e.entity == s.sun && e.light && e.components > 0)
    );

    let t = stats.totals;
    assert_eq!((t.meshes, t.instances, t.triangles), (2, 4, 41));
    assert_eq!(
        (t.textures, t.texture_bytes),
        (2, (32 * 32 + 16 * 16) * 4 * 4 / 3)
    );
    assert_eq!(
        (t.lights, t.shadowed_lights, t.shadow_views),
        (3, 2, u64::from(DIRECTIONAL_SHADOW_VIEWS) + 1)
    );
    assert_eq!(t.entities, 7);
    assert_eq!(
        t.components,
        stats.entities.iter().map(|e| e.components as u64).sum::<u64>()
    );

    // A file the editor cannot read is a row that says why, costing nothing.
    let mut world = World::new();
    world.spawn(MeshSource::new(
        dir.join("assets/gone.glb").to_string_lossy().into_owned(),
        "",
    ));
    let broken = measure(&world, StatsScope::All, None, &mut cache);
    assert_eq!(broken.meshes.len(), 1);
    assert!(broken.meshes[0].error.is_some());
    assert_eq!(broken.totals.triangles, 0);
}

/// PRF-12: the selection scope measures the selected entities; the level scope the current
/// level's members.
#[test]
fn scene_stats_scopes_selection_and_level() {
    let dir = regia_test_utils::unique_temp_dir("scene_stats_scopes");
    let mut s = scene(&dir);
    let mut cache = ReportCache::default();
    assert!(
        measure(&s.world, StatsScope::Selection, None, &mut cache)
            .entities
            .is_empty()
    );
    assert!(
        measure(&s.world, StatsScope::Level, None, &mut cache)
            .entities
            .is_empty(),
        "no current level"
    );

    s.world
        .get_resource_or_insert_with(Selection::default)
        .select_only(&[s.rocks[0], s.sun]);
    let selected = measure(&s.world, StatsScope::Selection, None, &mut cache);
    assert_eq!(selected.totals.entities, 2);
    assert_eq!((selected.totals.instances, selected.totals.triangles), (1, 12));
    assert_eq!(selected.lights.len(), 1);

    let level = LevelId(Guid::from_u128(0x5ce7_e57a));
    let mut manager = LevelManager::default();
    manager.record_spawned(&Level::from_scene_file(
        level,
        regia_scene::format::SceneFile::default(),
    ));
    s.world.insert_resource(manager);
    for e in [s.tree, s.lamp, s.spot] {
        s.world.entity_mut(e).insert(LevelMember::from_level(level));
    }
    s.world
        .entity_mut(s.rocks[1])
        .insert(LevelMember::from_level(LevelId(Guid::from_u128(7))));
    let in_level = measure(&s.world, StatsScope::Level, None, &mut cache);
    let mut got: Vec<Entity> = in_level.entities.iter().map(|r| r.entity).collect();
    got.sort();
    let mut want = vec![s.tree, s.lamp, s.spot];
    want.sort();
    assert_eq!(got, want);
    assert_eq!(in_level.totals.shadow_views, 1);
}

/// PRF-12: a row click selects its entities (every instance for a mesh or texture row, the one
/// entity for a light or entity row), and the window measures again only when the scene changes.
#[test]
fn scene_stats_row_click_selects_and_cache_follows_changes() {
    let dir = regia_test_utils::unique_temp_dir("scene_stats_click");
    let mut s = scene(&dir);
    let stats = refresh(&mut s.world, StatsScope::All, false);
    assert_eq!(s.world.resource::<SceneStatsPanel>().measured, 1);
    let _ = refresh(&mut s.world, StatsScope::All, false);
    assert_eq!(
        s.world.resource::<SceneStatsPanel>().measured,
        1,
        "unchanged scene: cached"
    );

    assert_eq!(
        select_row(&mut s.world, &stats, StatsTable::Meshes, 0),
        Some(s.rocks.clone())
    );
    assert_eq!(s.world.resource::<Selection>().entities(), s.rocks.as_slice());
    assert_eq!(
        select_row(&mut s.world, &stats, StatsTable::Lights, 0),
        Some(vec![s.sun])
    );
    assert_eq!(s.world.resource::<Selection>().entities(), &[s.sun]);
    assert_eq!(
        select_row(&mut s.world, &stats, StatsTable::Textures, 1),
        Some(vec![s.tree])
    );
    assert_eq!(select_row(&mut s.world, &stats, StatsTable::Entities, 99), None);
    assert!(
        s.world.get_resource::<crate::command::UndoStack>().is_none(),
        "selection is view state"
    );

    // The selection scope follows the selection; a new entity re-measures every scope.
    let _ = refresh(&mut s.world, StatsScope::Selection, false);
    assert_eq!(s.world.resource::<SceneStatsPanel>().measured, 2);
    s.world.spawn(PointLight::default());
    let after = refresh(&mut s.world, StatsScope::All, false);
    assert_eq!(s.world.resource::<SceneStatsPanel>().measured, 3);
    assert_eq!(after.totals.lights, 4);
    let _ = refresh(&mut s.world, StatsScope::All, true);
    assert_eq!(
        s.world.resource::<SceneStatsPanel>().measured,
        4,
        "refresh forces a measurement"
    );
}

/// PRF-12: the agent twin answers the tables and totals, opens the window, selects a row like a
/// click, and refuses bad names and rows by code.
#[test]
fn scene_stats_agent_twin_lists_opens_and_selects() {
    let dir = regia_test_utils::unique_temp_dir("scene_stats_agent");
    let mut s = scene(&dir);
    let all = call(&mut s.world, "editor.scene_stats", json!({})).expect("stats");
    assert_eq!(all["scope"], "all");
    assert_eq!(all["open"], false);
    assert_eq!(all["totals"]["triangles"], 41);
    assert_eq!(
        all["totals"]["shadow_views"],
        u64::from(DIRECTIONAL_SHADOW_VIEWS) + 1
    );
    assert_eq!(all["meshes"][0]["triangles_total"], 36);
    assert_eq!(all["meshes"][0]["entities"].as_array().map(Vec::len), Some(3));
    assert_eq!(all["textures"][0]["bytes"], 32 * 32 * 4 * 4 / 3);
    assert_eq!(all["lights"][0]["kind"], "directional");
    assert_eq!(all["entities"].as_array().map(Vec::len), Some(7));

    let lights = call(
        &mut s.world,
        "editor.scene_stats",
        json!({ "table": "lights", "limit": 1, "open": true }),
    )
    .expect("lights");
    assert_eq!(lights["lights"].as_array().map(Vec::len), Some(1));
    assert!(lights.get("meshes").is_none(), "only the asked table");
    assert_eq!(lights["totals"]["lights"], 3, "totals cover every row");
    assert_eq!(lights["open"], true);
    let panel = s.world.resource::<SceneStatsPanel>();
    assert!(panel.open);
    assert_eq!(panel.table, StatsTable::Lights);

    let picked = call(
        &mut s.world,
        "editor.scene_stats_select",
        json!({ "table": "meshes", "row": 0 }),
    )
    .expect("select");
    assert_eq!(picked["selected"], 3);
    assert_eq!(s.world.resource::<Selection>().entities(), s.rocks.as_slice());
    let mine = call(
        &mut s.world,
        "editor.scene_stats",
        json!({ "scope": "selection" }),
    )
    .expect("mine");
    assert_eq!(mine["totals"]["entities"], 3);

    assert_eq!(
        code(call(
            &mut s.world,
            "editor.scene_stats",
            json!({ "scope": "galaxy" })
        )),
        "scene_stats_unknown_name"
    );
    assert_eq!(
        code(call(
            &mut s.world,
            "editor.scene_stats",
            json!({ "table": "sounds" })
        )),
        "scene_stats_unknown_name"
    );
    assert_eq!(
        code(call(
            &mut s.world,
            "editor.scene_stats_select",
            json!({ "table": "lights", "row": 3 })
        )),
        "scene_stats_row_out_of_range"
    );
    assert!(call(&mut s.world, "editor.scene_stats_select", json!({ "row": 0 })).is_err());
    assert!(
        call(
            &mut s.world,
            "editor.scene_stats_select",
            json!({ "table": "lights" })
        )
        .is_err()
    );
    assert!(call(&mut s.world, "editor.scene_stats", json!({ "limit": "x" })).is_err());
    assert!(call(&mut s.world, "editor.scene_stats", json!({ "refresh": 1 })).is_err());
}

/// PRF-12: the window draws every table of a measured scene and an empty scope without a click.
#[test]
fn scene_stats_window_draws_every_table() {
    let dir = regia_test_utils::unique_temp_dir("scene_stats_window");
    let mut s = scene(&dir);
    s.world.insert_resource(SceneStatsPanel {
        open: true,
        ..SceneStatsPanel::default()
    });
    let ctx = egui::Context::default();
    let mut output = ctx.run_ui(egui::RawInput::default(), |ui| show(ui.ctx(), &mut s.world));
    output.textures_delta.clear();
    assert!(s.world.resource::<SceneStatsPanel>().open);
    let stats = refresh(&mut s.world, StatsScope::All, false);
    for table in StatsTable::ALL {
        for i in 0..stats.len(table) {
            assert!(
                row_text(&stats, table, i).is_some_and(|t| !t.is_empty()),
                "{table:?} {i}"
            );
        }
        assert!(row_text(&stats, table, stats.len(table)).is_none());
        assert!(!header(&stats, table).is_empty());
        let (mut scope, mut shown) = (StatsScope::All, table);
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            let (force, pick) = draw(ui, &stats, &mut scope, &mut shown);
            assert!(!force && pick.is_none());
        });
        output.textures_delta.clear();
        assert_eq!((scope, shown), (StatsScope::All, table));
    }
    let empty = SceneStats {
        scope: StatsScope::Selection,
        ..SceneStats::default()
    };
    let (mut scope, mut shown) = (StatsScope::Selection, StatsTable::Meshes);
    let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
        let _ = draw(ui, &empty, &mut scope, &mut shown);
    });
    output.textures_delta.clear();
    assert!(human_bytes(3 * 1024 * 1024).contains("3.0"));
    assert_eq!(StatsScope::parse("level"), Some(StatsScope::Level));
    assert_eq!(StatsTable::parse("textures"), Some(StatsTable::Textures));
}

struct ShadowEdit {
    entity: Entity,
    before: bool,
    after: bool,
    coalesce: bool,
}

impl crate::command::EditorCommand for ShadowEdit {
    fn apply(&mut self, world: &mut World) {
        world
            .get_mut::<PointLight>(self.entity)
            .expect("light")
            .cast_shadows = self.after;
    }

    fn revert(&mut self, world: &mut World) {
        world
            .get_mut::<PointLight>(self.entity)
            .expect("light")
            .cast_shadows = self.before;
    }

    fn merge(&mut self, next: &dyn crate::command::EditorCommand) -> bool {
        let Some(next) = (next as &dyn std::any::Any).downcast_ref::<Self>() else {
            return false;
        };
        if !self.coalesce || !next.coalesce || self.entity != next.entity {
            return false;
        }
        self.after = next.after;
        true
    }

    fn description(&self) -> String {
        "Set PointLight.cast_shadows".into()
    }
}

fn edit_shadows(world: &mut World, entity: Entity, after: bool, coalesce: bool) {
    use crate::command::{EditorCommand, UndoStack};
    let before = world.get::<PointLight>(entity).expect("light").cast_shadows;
    let mut edit = ShadowEdit {
        entity,
        before,
        after,
        coalesce,
    };
    edit.apply(world);
    world
        .get_resource_or_insert_with(UndoStack::default)
        .push(Box::new(edit));
}

#[test]
fn scene_stats_cache_follows_coalesced_edits() {
    let mut world = World::new();
    let light = world
        .spawn(PointLight {
            cast_shadows: false,
            ..PointLight::default()
        })
        .id();
    edit_shadows(&mut world, light, true, true);
    assert_eq!(refresh(&mut world, StatsScope::All, false).totals.shadow_views, 6);
    edit_shadows(&mut world, light, false, true);
    assert_eq!(world.resource::<crate::command::UndoStack>().undo_depth(), 1);
    assert_eq!(refresh(&mut world, StatsScope::All, false).totals.shadow_views, 0);
}

#[test]
fn scene_stats_cache_follows_edits_at_history_cap() {
    let mut world = World::new();
    let light = world
        .spawn(PointLight {
            cast_shadows: false,
            ..PointLight::default()
        })
        .id();
    for _ in 0..crate::command::UNDO_CAP {
        edit_shadows(&mut world, light, true, false);
    }
    assert_eq!(refresh(&mut world, StatsScope::All, false).totals.shadow_views, 6);
    edit_shadows(&mut world, light, false, false);
    assert_eq!(
        world.resource::<crate::command::UndoStack>().undo_depth(),
        crate::command::UNDO_CAP
    );
    assert_eq!(refresh(&mut world, StatsScope::All, false).totals.shadow_views, 0);
}

#[test]
fn scene_stats_cache_follows_pending_transaction_edits() {
    use crate::command::UndoStack;
    let mut world = World::new();
    let light = world
        .spawn(PointLight {
            cast_shadows: false,
            ..PointLight::default()
        })
        .id();
    assert_eq!(refresh(&mut world, StatsScope::All, false).totals.shadow_views, 0);
    world
        .get_resource_or_insert_with(UndoStack::default)
        .transaction_begin("Lights")
        .expect("transaction");
    edit_shadows(&mut world, light, true, false);
    assert_eq!(world.resource::<UndoStack>().undo_depth(), 0);
    assert_eq!(refresh(&mut world, StatsScope::All, false).totals.shadow_views, 6);
}
