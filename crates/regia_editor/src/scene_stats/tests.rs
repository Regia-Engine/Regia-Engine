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
    assert_eq!(stats.textures[0].format, "Rgba8UnormSrgb");
    assert_eq!(stats.textures[0].mips, 6);
    assert_eq!(stats.textures[0].bytes, 5460);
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
    assert_eq!((t.textures, t.texture_bytes), (2, 5460 + 1364));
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
    assert_eq!(all["textures"][0]["format"], "Rgba8UnormSrgb");
    assert_eq!(all["textures"][0]["mips"], 6);
    assert_eq!(all["textures"][0]["bytes"], 5460);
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

// ---- KIF-2052: resolved material formats/mips & scene-assigned materials -----------------------

fn dummy_mesh() -> std::sync::Arc<regia_render::CpuMesh> {
    std::sync::Arc::new(regia_render::CpuMesh {
        vertices: Vec::new(),
        indices: Vec::new(),
    })
}

fn compressed_tex(
    format: wgpu::TextureFormat,
    width: u32,
    height: u32,
    mips: u32,
) -> regia_render::CompressedTexture {
    let (bw, bh) = format.block_dimensions();
    let block = format.block_copy_size(None).unwrap_or(16);
    let levels = (0..mips)
        .map(|l| {
            let w = width.checked_shr(l).unwrap_or(0).max(1);
            let h = height.checked_shr(l).unwrap_or(0).max(1);
            let len = (w.div_ceil(bw) * h.div_ceil(bh) * block) as usize;
            regia_asset::PakPayload::from(vec![0u8; len])
        })
        .collect();
    regia_render::CompressedTexture {
        format,
        width,
        height,
        levels,
        normal_layout: regia_render::NormalLayout::Xyz,
        mip_stream: None,
    }
}

fn rgba_tex(width: u32, height: u32) -> regia_render::LabTexture {
    regia_render::LabTexture {
        width,
        height,
        rgba: vec![128u8; (width * height * 4) as usize],
    }
}

fn bc5_dds_bytes(width: u32, height: u32, mips: u32) -> Vec<u8> {
    let mut header = [0u8; 124];
    let put = |buf: &mut [u8], at: usize, val: u32| buf[at..at + 4].copy_from_slice(&val.to_le_bytes());
    put(&mut header, 0, 124);
    put(&mut header, 4, 0x1007 | if mips > 1 { 0x2_0000 } else { 0 });
    put(&mut header, 8, height);
    put(&mut header, 12, width);
    put(&mut header, 24, mips);
    put(&mut header, 72, 32);
    put(&mut header, 76, 0x4); // DDPF_FOURCC
    header[80..84].copy_from_slice(b"DX10");
    put(&mut header, 104, 0x1000);
    let mut out = b"DDS ".to_vec();
    out.extend_from_slice(&header);
    // DXGI_FORMAT_BC5_UNORM = 83, TEXTURE2D = 3, misc = 0, arraySize = 1, misc2 = 0
    for v in [83u32, 3, 0, 1, 0] {
        out.extend_from_slice(&v.to_le_bytes());
    }
    for l in 0..mips {
        let w = width.checked_shr(l).unwrap_or(0).max(1);
        let h = height.checked_shr(l).unwrap_or(0).max(1);
        let len = (w.div_ceil(4) * h.div_ceil(4) * 16) as usize;
        out.extend(std::iter::repeat_n(0u8, len));
    }
    out
}

fn bc7_ktx2_bytes(width: u32, height: u32, mips: u32) -> Vec<u8> {
    let levels: Vec<Vec<u8>> = (0..mips)
        .map(|l| {
            let w = width.checked_shr(l).unwrap_or(0).max(1);
            let h = height.checked_shr(l).unwrap_or(0).max(1);
            vec![0u8; (w.div_ceil(4) * h.div_ceil(4) * 16) as usize]
        })
        .collect();
    regia_asset_pipeline::write_ktx2_bcn(width, height, regia_asset_pipeline::BcnFormat::Bc7Srgb, &levels)
        .expect("write ktx2")
}

fn astc6x6_ktx2_bytes(width: u32, height: u32, mips: u32) -> Vec<u8> {
    let levels: Vec<Vec<u8>> = (0..mips)
        .map(|l| {
            let w = width.checked_shr(l).unwrap_or(0).max(1);
            let h = height.checked_shr(l).unwrap_or(0).max(1);
            vec![0u8; (w.div_ceil(6) * h.div_ceil(6) * 16) as usize]
        })
        .collect();
    regia_asset_pipeline::write_ktx2_astc(
        width,
        height,
        regia_asset_pipeline::AstcBlock::Block6x6,
        true,
        &levels,
    )
    .expect("write astc ktx2")
}

/// KIF-2052: resolved material formats and partial mip chains (BC1/BC5/BC7/ASTC/DynamicTexture),
/// plus slot precedence (`images` > `compressed` > RGBA8 fallback).
#[test]
fn kib_model_texture_estimate_compressed_and_partial_mip_resolved_material() {
    use std::sync::Arc;
    let mut world = World::new();
    let mesh = dummy_mesh();

    // Entity 1: BC1 64x64 with 2 mips (2048 + 512 = 2560 B), BC5 32x32 with 1 mip (1024 B),
    // and DynamicTexture 16x16 (1 mip RGBA8 = 1024 B). Also carries an RGBA8 albedo fallback
    // that must NOT be double-counted when `compressed.albedo` wins.
    let dynamic_emissive = regia_render::DynamicTexture::new(16, 16, true);
    let mat1 = regia_render::LabMaterial {
        albedo: Some(rgba_tex(64, 64)),
        compressed: Some(Arc::new(regia_render::CompressedMaps {
            albedo: Some(compressed_tex(wgpu::TextureFormat::Bc1RgbaUnormSrgb, 64, 64, 2)),
            normal: Some(compressed_tex(wgpu::TextureFormat::Bc5RgUnorm, 32, 32, 1)),
            ..Default::default()
        })),
        images: regia_render::MaterialImages {
            emissive: Some(regia_render::MaterialImage::Dynamic(dynamic_emissive)),
            ..Default::default()
        },
        ..Default::default()
    };
    let e1 = world
        .spawn(regia_render::MeshRenderer::new(Arc::clone(&mesh), Arc::new(mat1)))
        .id();

    // Entity 2: `MaterialImages::albedo` (SharedImage with 2-mip ASTC 6x6 48x48 = 1024 + 256 = 1280 B)
    // must win over BOTH `compressed.albedo` (64x64 BC7) and `albedo` (64x64 RGBA8).
    let astc_ct = Arc::new(compressed_tex(
        wgpu::TextureFormat::Astc {
            block: wgpu::AstcBlock::B6x6,
            channel: wgpu::AstcChannel::UnormSrgb,
        },
        48,
        48,
        2,
    ));
    let shared_astc =
        regia_render::SharedImage::new(48, 48, Vec::new(), Some(astc_ct), true).expect("shared astc");
    let mat2 = regia_render::LabMaterial {
        albedo: Some(rgba_tex(64, 64)),
        compressed: Some(Arc::new(regia_render::CompressedMaps {
            albedo: Some(compressed_tex(wgpu::TextureFormat::Bc7RgbaUnormSrgb, 64, 64, 3)),
            ..Default::default()
        })),
        images: regia_render::MaterialImages {
            albedo: Some(regia_render::MaterialImage::Shared(shared_astc)),
            ..Default::default()
        },
        ..Default::default()
    };
    let e2 = world
        .spawn(regia_render::MeshRenderer::new(mesh, Arc::new(mat2)))
        .id();

    let mut cache = ReportCache::default();
    let stats = measure(&world, StatsScope::All, None, &mut cache);

    assert_eq!(
        stats.totals.textures, 4,
        "4 active resolved textures: {:#?}",
        stats.textures
    );
    assert_eq!(
        stats.totals.texture_bytes,
        2560 + 1024 + 1024 + 1280,
        "exact compressed/partial-mip GPU bytes, no RGBA8 fallback double count"
    );
    assert_eq!(stats.textures[0].format, "Bc1RgbaUnormSrgb");
    assert_eq!(stats.textures[0].mips, 2);
    assert_eq!(stats.textures[0].bytes, 2560);
    assert_eq!(stats.textures[0].entities, vec![e1]);
    assert_eq!(stats.textures[1].mips, 2);
    assert_eq!(stats.textures[1].bytes, 1280);
    assert_eq!(stats.textures[1].entities, vec![e2]);
    assert!(
        stats
            .textures
            .iter()
            .any(|r| r.format == "Bc5RgUnorm" && r.mips == 1 && r.bytes == 1024),
        "1-mip BC5 normal map"
    );
    assert!(
        stats
            .textures
            .iter()
            .any(|r| r.format == "Rgba8UnormSrgb" && r.mips == 1 && r.bytes == 1024),
        "1-mip dynamic emissive texture"
    );
}

/// KIF-2052: shared images, dynamic textures, shared compressed chains and shared material Arcs
/// are counted once across multiple entities, materials and slots, while retaining every user
/// entity for row selection.
#[test]
fn kib_model_texture_estimate_shared_images_and_materials_counted_once() {
    use std::sync::Arc;
    let mut world = World::new();
    let mesh = dummy_mesh();

    // SharedImage: 64x64 BC7 3-mip chain = 4096 + 1024 + 256 = 5376 B.
    let bc7_ct = Arc::new(compressed_tex(wgpu::TextureFormat::Bc7RgbaUnormSrgb, 64, 64, 3));
    let shared = regia_render::SharedImage::new(64, 64, Vec::new(), Some(bc7_ct), true).expect("shared bc7");
    // DynamicTexture: 32x32 1-mip RGBA8 = 4096 B.
    let dynamic = regia_render::DynamicTexture::new(32, 32, false);
    // Shared Arc<CompressedTexture> in CompressedMaps::aux: 32x32 BC5 2-mip = 1024 + 256 = 1280 B.
    let aux_arc = Arc::new(compressed_tex(wgpu::TextureFormat::Bc5RgUnorm, 32, 32, 2));

    let mut mat_a = regia_render::LabMaterial::default();
    mat_a.images.albedo = Some(regia_render::MaterialImage::Shared(shared.clone()));
    mat_a.images.emissive = Some(regia_render::MaterialImage::Shared(shared.clone()));
    mat_a.images.normal = Some(regia_render::MaterialImage::Dynamic(dynamic.clone()));
    mat_a.compressed = Some(Arc::new(regia_render::CompressedMaps {
        aux: Some(Arc::clone(&aux_arc)),
        ..Default::default()
    }));

    let mut mat_b = regia_render::LabMaterial::default();
    mat_b.images.albedo = Some(regia_render::MaterialImage::Shared(shared));
    mat_b.images.normal = Some(regia_render::MaterialImage::Dynamic(dynamic));
    mat_b.compressed = Some(Arc::new(regia_render::CompressedMaps {
        aux: Some(aux_arc),
        ..Default::default()
    }));

    let e_a = world
        .spawn(regia_render::MeshRenderer::new(
            Arc::clone(&mesh),
            Arc::new(mat_a),
        ))
        .id();
    let e_b = world
        .spawn(regia_render::MeshRenderer::new(
            Arc::clone(&mesh),
            Arc::new(mat_b),
        ))
        .id();

    // One shared Arc<CpuMaterial> with a 16x16 RGBA8 full mip chain (1024+256+64+16+4 = 1364 B)
    // drawn by 3 entities: must count once with all 3 entities listed.
    let shared_mat = Arc::new(regia_render::LabMaterial {
        albedo: Some(rgba_tex(16, 16)),
        ..Default::default()
    });
    let e_c1 = world
        .spawn(regia_render::MeshRenderer::new(
            Arc::clone(&mesh),
            Arc::clone(&shared_mat),
        ))
        .id();
    let e_c2 = world
        .spawn(regia_render::MeshRenderer::new(
            Arc::clone(&mesh),
            Arc::clone(&shared_mat),
        ))
        .id();
    let e_c3 = world
        .spawn(regia_render::MeshRenderer::new(mesh, shared_mat))
        .id();

    let mut cache = ReportCache::default();
    let stats = measure(&world, StatsScope::All, None, &mut cache);

    assert_eq!(
        stats.totals.textures, 4,
        "4 distinct shared textures: {:#?}",
        stats.textures
    );
    assert_eq!(stats.totals.texture_bytes, 5376 + 4096 + 1280 + 1364);
    assert_eq!(stats.textures[0].bytes, 5376);
    assert_eq!(stats.textures[0].entities, vec![e_a, e_b]);
    assert_eq!(stats.textures[1].bytes, 4096);
    assert_eq!(stats.textures[1].entities, vec![e_a, e_b]);
    assert_eq!(stats.textures[2].bytes, 1364);
    assert_eq!(stats.textures[2].entities, vec![e_c1, e_c2, e_c3]);
    assert_eq!(stats.textures[3].bytes, 1280);
    assert_eq!(stats.textures[3].entities, vec![e_a, e_b]);
}

/// KIF-2052: scene-assigned material overrides (`.material.ron`, `.matgraph.ron`, `.matinst.ron`,
/// `embedded:`) are counted once across shared files and instances, use compressed/partial-mip
/// container formats when referenced, work on built-in meshes, and suppress overridden model maps.
#[test]
fn kib_model_texture_estimate_scene_material_override_counted_once_and_replaces_model_textures() {
    let dir = regia_test_utils::unique_temp_dir("kib_tex_override");
    std::fs::create_dir_all(dir.join("assets")).expect("assets");
    regia_test_utils::write_atomic(&dir.join("assets/rock.glb"), &glb(12, 32)).expect("rock");
    regia_test_utils::write_atomic(&dir.join("assets/tree.glb"), &glb(5, 16)).expect("tree");

    // 64x64 BC7 partial 2-mip KTX2: 4096 + 1024 = 5120 B.
    regia_test_utils::write_atomic(
        &dir.join("assets/override_albedo.ktx2"),
        &bc7_ktx2_bytes(64, 64, 2),
    )
    .expect("ktx2");
    // 32x32 BC5 1-mip DDS: 1024 B.
    regia_test_utils::write_atomic(&dir.join("assets/override_normal.dds"), &bc5_dds_bytes(32, 32, 1))
        .expect("dds");
    // 48x48 ASTC 6x6 1-mip KTX2: 8*8*16 = 1024 B (for embedded override).
    regia_test_utils::write_atomic(
        &dir.join("assets/embedded_albedo.ktx2"),
        &astc6x6_ktx2_bytes(48, 48, 1),
    )
    .expect("astc");

    let mut bark = regia_asset::MaterialAssetRon::default_standard();
    bark.name = Some("Bark".into());
    bark.base.base_color_map = Some(regia_asset::TextureSlot::Path(
        "assets/override_albedo.ktx2".into(),
    ));
    bark.base.normal_map = Some(regia_asset::TextureSlot::Path(
        "assets/override_normal.dds".into(),
    ));
    regia_test_utils::write_atomic(
        &dir.join("assets/bark.material.ron"),
        bark.to_ron_string().expect("bark").as_bytes(),
    )
    .expect("write bark");

    // Second material sharing the exact same `override_albedo.ktx2`.
    let mut moss = regia_asset::MaterialAssetRon::default_standard();
    moss.name = Some("Moss".into());
    moss.base.base_color_map = Some(regia_asset::TextureSlot::Path(
        "assets/override_albedo.ktx2".into(),
    ));
    regia_test_utils::write_atomic(
        &dir.join("assets/moss.material.ron"),
        moss.to_ron_string().expect("moss").as_bytes(),
    )
    .expect("write moss");

    // Embedded material override on a built-in plane.
    let mut emb = regia_asset::MaterialAssetRon::default_standard();
    emb.name = Some("Decal".into());
    emb.base.base_color_map = Some(regia_asset::TextureSlot::Path(
        "assets/embedded_albedo.ktx2".into(),
    ));
    let emb_text = emb.to_ron_string().expect("emb");

    let mut world = World::new();
    let rock_a = world
        .spawn(MeshSource::new("assets/rock.glb", "assets/bark.material.ron"))
        .id();
    let rock_b = world
        .spawn(MeshSource::new("assets/rock.glb", "assets/bark.material.ron"))
        .id();
    let cube_c = world
        .spawn(MeshSource::new(
            MeshSource::BUILTIN_CUBE,
            "assets/moss.material.ron",
        ))
        .id();
    let plane_emb = world
        .spawn((
            MeshSource::new(MeshSource::BUILTIN_PLANE, "embedded:decal.material.ron"),
            regia_scene::entity_data::EmbeddedAssets {
                assets: vec![regia_scene::entity_data::EmbeddedAsset {
                    name: "decal.material.ron".into(),
                    text: emb_text,
                }],
            },
        ))
        .id();
    let tree_own = world.spawn(MeshSource::new("assets/tree.glb", "")).id();

    let mut cache = ReportCache::default();
    let stats = measure(&world, StatsScope::All, Some(&dir), &mut cache);

    // rock.glb's own 32x32 PNG is NOT counted because both rock instances override it.
    // Distinct textures:
    // 1. override_albedo.ktx2 = 5120 B (entities: rock_a, rock_b, cube_c)
    // 2. tree.glb image 0 (16x16 RGBA8 full mips) = 1364 B (entities: tree_own)
    // 3. override_normal.dds = 1024 B (entities: rock_a, rock_b)
    // 4. embedded_albedo.ktx2 = 1024 B (entities: plane_emb)
    assert_eq!(stats.totals.textures, 4, "textures: {:#?}", stats.textures);
    assert_eq!(stats.totals.texture_bytes, 5120 + 1364 + 1024 + 1024);
    assert_eq!(stats.textures[0].bytes, 5120);
    assert_eq!(stats.textures[0].entities, vec![rock_a, rock_b, cube_c]);
    assert_eq!(stats.textures[1].bytes, 1364);
    assert_eq!(stats.textures[1].entities, vec![tree_own]);
    assert!(
        stats
            .textures
            .iter()
            .any(|r| r.bytes == 1024 && r.entities == vec![plane_emb]),
        "embedded override ASTC texture must list plane_emb"
    );
    assert!(
        stats
            .textures
            .iter()
            .all(|r| !(r.model.ends_with("rock.glb") && r.width == 32 && r.height == 32)),
        "fully overridden model textures must not be counted"
    );

    // Now spawn one non-overridden instance of rock.glb: rock's own 32x32 texture (5460 B)
    // appears once and lists ONLY `rock_own`, not the overridden instances.
    let rock_own = world.spawn(MeshSource::new("assets/rock.glb", "")).id();
    let mixed = measure(&world, StatsScope::All, Some(&dir), &mut cache);
    assert_eq!(mixed.totals.textures, 5);
    assert_eq!(mixed.totals.texture_bytes, 5460 + 5120 + 1364 + 1024 + 1024);
    assert_eq!(mixed.textures[0].bytes, 5460);
    assert_eq!(mixed.textures[0].entities, vec![rock_own]);
    let _ = std::fs::remove_dir_all(&dir);
}

struct MaterialOverrideEdit {
    entity: Entity,
    before: String,
    after: String,
}

impl crate::command::EditorCommand for MaterialOverrideEdit {
    fn apply(&mut self, world: &mut World) {
        world.get_mut::<MeshSource>(self.entity).expect("mesh").material = self.after.clone();
    }

    fn revert(&mut self, world: &mut World) {
        world.get_mut::<MeshSource>(self.entity).expect("mesh").material = self.before.clone();
    }

    fn merge(&mut self, _next: &dyn crate::command::EditorCommand) -> bool {
        false
    }

    fn description(&self) -> String {
        "Set MeshSource.material".into()
    }
}

/// KIF-2052: refusal of missing/corrupt overrides and truncated containers (no panic, no leak of
/// overridden model maps), plus undo rollback and `editor.scene_stats` / `editor.scene_stats_select`
/// producer-to-consumer behavior.
#[test]
fn kib_model_texture_estimate_refusal_rollback_and_agent_consumer() {
    use crate::command::{EditorCommand, UndoStack};
    let dir = regia_test_utils::unique_temp_dir("kib_tex_refusal_rollback");
    std::fs::create_dir_all(dir.join("assets")).expect("assets");
    regia_test_utils::write_atomic(&dir.join("assets/rock.glb"), &glb(12, 32)).expect("rock");
    regia_test_utils::write_atomic(&dir.join("assets/override.ktx2"), &bc7_ktx2_bytes(64, 64, 2))
        .expect("ktx2");
    regia_test_utils::write_atomic(&dir.join("assets/corrupt.material.ron"), b"((not valid ron")
        .expect("corrupt ron");
    regia_test_utils::write_atomic(
        &dir.join("assets/truncated.ktx2"),
        b"\xABKTX 20\xBB\r\n\x1A\nshort",
    )
    .expect("trunc ktx2");

    let mut valid = regia_asset::MaterialAssetRon::default_standard();
    valid.name = Some("Hull".into());
    valid.base.base_color_map = Some(regia_asset::TextureSlot::Path("assets/override.ktx2".into()));
    regia_test_utils::write_atomic(
        &dir.join("assets/hull.material.ron"),
        valid.to_ron_string().expect("hull").as_bytes(),
    )
    .expect("write hull");

    let mut bad_tex = regia_asset::MaterialAssetRon::default_standard();
    bad_tex.name = Some("BrokenTex".into());
    bad_tex.base.base_color_map = Some(regia_asset::TextureSlot::Path("assets/truncated.ktx2".into()));
    bad_tex.base.normal_map = Some(regia_asset::TextureSlot::Path("assets/missing.png".into()));
    regia_test_utils::write_atomic(
        &dir.join("assets/bad_tex.material.ron"),
        bad_tex.to_ron_string().expect("bad_tex").as_bytes(),
    )
    .expect("write bad_tex");

    let mut world = World::new();
    world.insert_resource(crate::agent_ext::EditorProject {
        root: Some(dir.clone()),
    });
    // Broken overrides must fall back cleanly to 0 texture bytes and not leak rock.glb's map.
    let _missing = world
        .spawn(MeshSource::new("assets/rock.glb", "assets/nope.material.ron"))
        .id();
    let _corrupt = world
        .spawn(MeshSource::new("assets/rock.glb", "assets/corrupt.material.ron"))
        .id();
    let _bad = world
        .spawn(MeshSource::new(
            MeshSource::BUILTIN_CUBE,
            "assets/bad_tex.material.ron",
        ))
        .id();

    let broken = call(&mut world, "editor.scene_stats", json!({ "table": "textures" }))
        .expect("stats with broken overrides");
    assert_eq!(
        broken["totals"]["textures"], 0,
        "broken overrides contribute 0: {broken}"
    );
    assert_eq!(broken["totals"]["texture_bytes"], 0);

    // Live entity: start with model's own 32x32 PNG (5460 B), edit to hull.material.ron (5120 B),
    // verify agent consumer & selection, then undo (rollback) back to 5460 B.
    let rock = world.spawn(MeshSource::new("assets/rock.glb", "")).id();
    let before = call(&mut world, "editor.scene_stats", json!({ "table": "textures" })).expect("before");
    assert_eq!(before["totals"]["textures"], 1);
    assert_eq!(before["totals"]["texture_bytes"], 5460);

    let mut edit = MaterialOverrideEdit {
        entity: rock,
        before: String::new(),
        after: "assets/hull.material.ron".into(),
    };
    edit.apply(&mut world);
    world
        .get_resource_or_insert_with(UndoStack::default)
        .push(Box::new(edit));

    let after = call(&mut world, "editor.scene_stats", json!({ "table": "textures" })).expect("after");
    assert_eq!(after["totals"]["textures"], 1);
    assert_eq!(after["totals"]["texture_bytes"], 5120);
    assert_eq!(after["textures"][0]["format"], "Bc7RgbaUnormSrgb");
    assert_eq!(after["textures"][0]["mips"], 2);
    let picked = call(
        &mut world,
        "editor.scene_stats_select",
        json!({ "table": "textures", "row": 0 }),
    )
    .expect("select override row");
    assert_eq!(picked["selected"], 1);
    assert_eq!(world.resource::<Selection>().entities(), &[rock]);

    let mut stack = world.remove_resource::<UndoStack>().expect("stack");
    assert!(stack.undo(&mut world));
    world.insert_resource(stack);

    let rolled_back =
        call(&mut world, "editor.scene_stats", json!({ "table": "textures" })).expect("rolled back");
    assert_eq!(rolled_back["totals"]["textures"], 1);
    assert_eq!(rolled_back["totals"]["texture_bytes"], 5460);
    let _ = std::fs::remove_dir_all(&dir);
}

/// KIF-2052: resolved `SurfaceGraph` materials count only their graph texture slots (not unused
/// standard slots), and `HairFactors` with active `CardMaps` count `card_strand` and `card_flow`
/// in place of detail slots.
#[test]
fn kib_model_texture_estimate_surface_graph_and_card_maps() {
    use std::sync::Arc;
    let mut world = World::new();
    let mesh = dummy_mesh();

    // SurfaceGraph material: standard `albedo` (64x64 RGBA8) is ignored by the renderer when
    // `surface_graph` is present; only graph slot 0 (32x32 BC7 2-mip = 1024 + 256 = 1280 B) counts.
    let mut graph = regia_render::SurfaceGraph::new("fn material_surface() {}");
    graph.textures[0] = Some(regia_render::GraphTexture {
        compressed: Some(Arc::new(compressed_tex(
            wgpu::TextureFormat::Bc7RgbaUnormSrgb,
            32,
            32,
            2,
        ))),
        srgb: true,
        ..Default::default()
    });
    let graph_mat = regia_render::LabMaterial {
        albedo: Some(rgba_tex(64, 64)),
        surface_graph: Some(Arc::new(graph)),
        ..Default::default()
    };
    let e_graph = world
        .spawn(regia_render::MeshRenderer::new(
            Arc::clone(&mesh),
            Arc::new(graph_mat),
        ))
        .id();

    // Hair material with active card_maps: detail_albedo (64x64) is replaced on slot 4 by
    // card_strand (16x16 BC7 1-mip = 256 B) and slot 5 by card_flow (16x16 BC5 1-mip = 256 B).
    let hair_mat = regia_render::LabMaterial {
        detail_albedo: Some(rgba_tex(64, 64)),
        detail_normal: Some(rgba_tex(64, 64)),
        hair: regia_render::HairFactors {
            enabled: true,
            ..Default::default()
        },
        card_maps: regia_render::hair::cards::CardMaps {
            strand: Some(regia_render::GraphTexture {
                compressed: Some(Arc::new(compressed_tex(
                    wgpu::TextureFormat::Bc7RgbaUnorm,
                    16,
                    16,
                    1,
                ))),
                ..Default::default()
            }),
            flow: Some(regia_render::GraphTexture {
                compressed: Some(Arc::new(compressed_tex(
                    wgpu::TextureFormat::Bc5RgUnorm,
                    16,
                    16,
                    1,
                ))),
                ..Default::default()
            }),
            channels: regia_render::hair::cards::ALL,
            ..Default::default()
        },
        ..Default::default()
    };
    let e_hair = world
        .spawn(regia_render::MeshRenderer::new(mesh, Arc::new(hair_mat)))
        .id();

    let mut cache = ReportCache::default();
    let stats = measure(&world, StatsScope::All, None, &mut cache);

    assert_eq!(
        stats.totals.textures, 3,
        "graph0 + card_strand + card_flow: {:#?}",
        stats.textures
    );
    assert_eq!(stats.totals.texture_bytes, 1280 + 256 + 256);
    assert_eq!(stats.textures[0].format, "Bc7RgbaUnormSrgb");
    assert_eq!(stats.textures[0].mips, 2);
    assert_eq!(stats.textures[0].bytes, 1280);
    assert_eq!(stats.textures[0].entities, vec![e_graph]);
    assert!(
        stats.textures[1..]
            .iter()
            .all(|r| r.entities == vec![e_hair] && r.mips == 1),
        "card maps belong to hair entity"
    );
}

/// KIF-2052: `.matgraph.ron` and `.matinst.ron` overrides deduplicate shared texture files and
/// count overridden slot textures with their container format/mip counts; `resolve_mesh_sources`
/// invalidates the cached `SceneStatsPanel`.
#[test]
fn kib_model_texture_estimate_matgraph_instance_and_resolved_mesh_cache_invalidation() {
    let dir = regia_test_utils::unique_temp_dir("kib_tex_matgraph_inst");
    std::fs::create_dir_all(dir.join("assets")).expect("assets");
    regia_test_utils::write_atomic(&dir.join("assets/rock.glb"), &glb(12, 32)).expect("rock");
    // Shared BC7 64x64 2-mip KTX2 (5120 B) and instance override BC5 32x32 1-mip DDS (1024 B).
    regia_test_utils::write_atomic(&dir.join("assets/graph_albedo.ktx2"), &bc7_ktx2_bytes(64, 64, 2))
        .expect("ktx2");
    regia_test_utils::write_atomic(&dir.join("assets/inst_albedo.dds"), &bc5_dds_bytes(32, 32, 1))
        .expect("dds");
    regia_test_utils::write_atomic(&dir.join("assets/shared_detail.png"), &png_bytes(16)).expect("png");

    let mut graph = regia_matgraph::MaterialGraph::new("RockGraph");
    graph.textures.push(regia_matgraph::TextureDecl {
        name: "albedo".into(),
        path: "assets/graph_albedo.ktx2".into(),
        color_space: regia_matgraph::ColorSpace::Srgb,
    });
    graph.textures.push(regia_matgraph::TextureDecl {
        name: "detail".into(),
        path: "assets/shared_detail.png".into(),
        color_space: regia_matgraph::ColorSpace::Linear,
    });
    regia_test_utils::write_atomic(
        &dir.join("assets/rock.matgraph.ron"),
        graph.to_ron().expect("graph ron").as_bytes(),
    )
    .expect("write graph");

    let mut inst = regia_matgraph::MaterialInstance::new("assets/rock.matgraph.ron");
    inst.textures
        .insert("albedo".into(), "assets/inst_albedo.dds".into());
    regia_test_utils::write_atomic(
        &dir.join("assets/rock.matinst.ron"),
        inst.to_ron().expect("inst ron").as_bytes(),
    )
    .expect("write inst");

    let mut world = World::new();
    world.insert_resource(crate::agent_ext::EditorProject {
        root: Some(dir.clone()),
    });
    let e_graph = world
        .spawn(MeshSource::new("assets/rock.glb", "assets/rock.matgraph.ron"))
        .id();
    let e_inst = world
        .spawn(MeshSource::new("assets/rock.glb", "assets/rock.matinst.ron"))
        .id();

    let stats = refresh(&mut world, StatsScope::All, false);
    // Distinct textures:
    // 1. graph_albedo.ktx2 (5120 B, BC7 sRGB 2 mips, e_graph)
    // 2. shared_detail.png (1364 B, Rgba8Unorm 5 mips, shared by e_graph & e_inst -> counted once!)
    // 3. inst_albedo.dds (1024 B, BC5 1 mip, e_inst)
    assert_eq!(stats.totals.textures, 3, "textures: {:#?}", stats.textures);
    assert_eq!(stats.totals.texture_bytes, 5120 + 1364 + 1024);
    assert_eq!(stats.textures[0].bytes, 5120);
    assert_eq!(stats.textures[0].entities, vec![e_graph]);
    assert_eq!(stats.textures[1].bytes, 1364);
    assert_eq!(stats.textures[1].format, "Rgba8Unorm");
    assert_eq!(stats.textures[1].mips, 5);
    assert_eq!(stats.textures[1].entities, vec![e_graph, e_inst]);
    assert_eq!(stats.textures[2].bytes, 1024);
    assert_eq!(stats.textures[2].format, "Bc5RgUnorm");
    assert_eq!(stats.textures[2].mips, 1);
    assert_eq!(stats.textures[2].entities, vec![e_inst]);

    // Resolving a live entity's material or swapping MeshRenderer must invalidate the cache.
    let before_measured = world.resource::<SceneStatsPanel>().measured;
    let custom = regia_render::LabMaterial {
        compressed: Some(std::sync::Arc::new(regia_render::CompressedMaps {
            albedo: Some(compressed_tex(wgpu::TextureFormat::Bc1RgbaUnormSrgb, 32, 32, 1)),
            ..Default::default()
        })),
        ..Default::default()
    };
    let live = world
        .spawn(regia_render::MeshRenderer::new(
            dummy_mesh(),
            std::sync::Arc::new(custom),
        ))
        .id();
    let after_spawn = refresh(&mut world, StatsScope::All, false);
    assert_eq!(world.resource::<SceneStatsPanel>().measured, before_measured + 1);
    assert_eq!(after_spawn.totals.texture_bytes, 5120 + 1364 + 1024 + 512);

    // Swap material Arc in-place (same entity count, no UndoStack): cache must still invalidate.
    let swapped = regia_render::LabMaterial {
        compressed: Some(std::sync::Arc::new(regia_render::CompressedMaps {
            albedo: Some(compressed_tex(wgpu::TextureFormat::Bc7RgbaUnormSrgb, 32, 32, 1)),
            ..Default::default()
        })),
        ..Default::default()
    };
    world
        .get_mut::<regia_render::MeshRenderer>(live)
        .expect("renderer")
        .material = std::sync::Arc::new(swapped);
    let after_swap = refresh(&mut world, StatsScope::All, false);
    assert_eq!(world.resource::<SceneStatsPanel>().measured, before_measured + 2);
    assert_eq!(after_swap.totals.texture_bytes, 5120 + 1364 + 1024 + 1024);
    let _ = std::fs::remove_dir_all(&dir);
}

/// KIF-2052: `resolve_mesh_sources` with two distinct `.material.ron` overrides sharing both a
/// PNG and a KTX2 deduplicates both textures once; chained `.matinst.ron` parents resolve while
/// cyclic instances refuse cleanly; non-power-of-two block textures round up to whole blocks.
#[test]
fn kib_model_texture_estimate_resolved_mesh_overrides_chained_inst_and_odd_blocks() {
    let dir = regia_test_utils::unique_temp_dir("kib_tex_resolved_edge");
    std::fs::create_dir_all(dir.join("assets")).expect("assets");
    regia_test_utils::write_atomic(&dir.join("assets/rock.glb"), &glb(12, 32)).expect("rock");
    regia_test_utils::write_atomic(&dir.join("assets/shared.png"), &png_bytes(16)).expect("png");
    regia_test_utils::write_atomic(&dir.join("assets/shared_bc7.ktx2"), &bc7_ktx2_bytes(32, 32, 2))
        .expect("ktx2");
    // Odd 5x3 BC5 2-mip DDS: level 0 = ceil(5/4)*ceil(3/4)*16 = 32 B; level 1 (2x1) = 16 B -> 48 B.
    regia_test_utils::write_atomic(&dir.join("assets/odd.dds"), &bc5_dds_bytes(5, 3, 2)).expect("dds");

    let mut mat_a = regia_asset::MaterialAssetRon::default_standard();
    mat_a.name = Some("MatA".into());
    mat_a.base.base_color_map = Some(regia_asset::TextureSlot::Path("assets/shared.png".into()));
    mat_a.base.normal_map = Some(regia_asset::TextureSlot::Path("assets/shared_bc7.ktx2".into()));
    regia_test_utils::write_atomic(
        &dir.join("assets/mat_a.material.ron"),
        mat_a.to_ron_string().expect("mat_a").as_bytes(),
    )
    .expect("write mat_a");

    let mut mat_b = regia_asset::MaterialAssetRon::default_standard();
    mat_b.name = Some("MatB".into());
    mat_b.base.base_color_map = Some(regia_asset::TextureSlot::Path("assets/shared.png".into()));
    mat_b.base.normal_map = Some(regia_asset::TextureSlot::Path("assets/shared_bc7.ktx2".into()));
    regia_test_utils::write_atomic(
        &dir.join("assets/mat_b.material.ron"),
        mat_b.to_ron_string().expect("mat_b").as_bytes(),
    )
    .expect("write mat_b");

    // Chained instance: child -> parent -> graph, plus a cyclic instance pair that must refuse cleanly.
    let mut graph = regia_matgraph::MaterialGraph::new("ChainGraph");
    graph.textures.push(regia_matgraph::TextureDecl {
        name: "bump".into(),
        path: "assets/odd.dds".into(),
        color_space: regia_matgraph::ColorSpace::Linear,
    });
    regia_test_utils::write_atomic(
        &dir.join("assets/chain.matgraph.ron"),
        graph.to_ron().expect("graph").as_bytes(),
    )
    .expect("write graph");
    let parent_inst = regia_matgraph::MaterialInstance::new("assets/chain.matgraph.ron");
    regia_test_utils::write_atomic(
        &dir.join("assets/parent.matinst.ron"),
        parent_inst.to_ron().expect("parent").as_bytes(),
    )
    .expect("write parent");
    let child_inst = regia_matgraph::MaterialInstance::new("assets/parent.matinst.ron");
    regia_test_utils::write_atomic(
        &dir.join("assets/child.matinst.ron"),
        child_inst.to_ron().expect("child").as_bytes(),
    )
    .expect("write child");
    let cyc_a = regia_matgraph::MaterialInstance::new("assets/cyc_b.matinst.ron");
    let cyc_b = regia_matgraph::MaterialInstance::new("assets/cyc_a.matinst.ron");
    regia_test_utils::write_atomic(
        &dir.join("assets/cyc_a.matinst.ron"),
        cyc_a.to_ron().expect("cyc_a").as_bytes(),
    )
    .expect("write cyc_a");
    regia_test_utils::write_atomic(
        &dir.join("assets/cyc_b.matinst.ron"),
        cyc_b.to_ron().expect("cyc_b").as_bytes(),
    )
    .expect("write cyc_b");

    let mut world = World::new();
    world.insert_resource(crate::agent_ext::EditorProject {
        root: Some(dir.clone()),
    });
    let e_a = world
        .spawn((
            Transform::default(),
            MeshSource::new("assets/rock.glb", "assets/mat_a.material.ron"),
        ))
        .id();
    let e_b = world
        .spawn((
            Transform::default(),
            MeshSource::new("assets/rock.glb", "assets/mat_b.material.ron"),
        ))
        .id();
    // Run the real editor mesh resolver so `ResolvedMesh` attaches to `e_a` and `e_b`.
    assert!(crate::mesh_source::resolve_mesh_sources(&mut world) >= 2);

    let e_chain = world
        .spawn(MeshSource::new(
            MeshSource::BUILTIN_CUBE,
            "assets/child.matinst.ron",
        ))
        .id();
    let _e_cycle = world
        .spawn(MeshSource::new(
            MeshSource::BUILTIN_CUBE,
            "assets/cyc_a.matinst.ron",
        ))
        .id();

    let stats = refresh(&mut world, StatsScope::All, false);
    // Expected distinct textures:
    // 1. shared.png: 16x16 Rgba8UnormSrgb 5 mips = 1364 B (e_a, e_b — counted ONCE despite two ResolvedMesh materials!)
    // 2. shared_bc7.ktx2: 32x32 Bc7RgbaUnormSrgb 2 mips = 1024 + 256 = 1280 B (e_a, e_b — counted ONCE!)
    // 3. odd.dds: 5x3 Bc5RgUnorm 2 mips = 32 + 16 = 48 B (e_chain)
    // Cyclic instance contributes 0 bytes and does not hang.
    assert_eq!(stats.totals.textures, 3, "textures: {:#?}", stats.textures);
    assert_eq!(stats.totals.texture_bytes, 1364 + 1280 + 48);
    assert_eq!(stats.textures[0].bytes, 1364);
    assert_eq!(stats.textures[0].entities, vec![e_a, e_b]);
    assert_eq!(stats.textures[1].bytes, 1280);
    assert_eq!(stats.textures[1].format, "Bc7RgbaUnormSrgb");
    assert_eq!(stats.textures[1].mips, 2);
    assert_eq!(stats.textures[1].entities, vec![e_a, e_b]);
    assert_eq!(stats.textures[2].bytes, 48);
    assert_eq!(stats.textures[2].format, "Bc5RgUnorm");
    assert_eq!(stats.textures[2].mips, 2);
    assert_eq!(stats.textures[2].entities, vec![e_chain]);
    let _ = std::fs::remove_dir_all(&dir);
}

/// KIF-2052: once `resolve_mesh_sources` has loaded a `.matgraph.ron` / `.matinst.ron` override, a
/// graph texture is one row, not one for the bound graph slot plus one for the authored file, and
/// a file the graph and its instance both bind stays shared.
#[test]
fn kib_model_texture_estimate_resolved_graph_override_counted_once() {
    let dir = regia_test_utils::unique_temp_dir("kib_tex_resolved_graph");
    std::fs::create_dir_all(dir.join("assets")).expect("assets");
    regia_test_utils::write_atomic(&dir.join("assets/rock.glb"), &glb(12, 32)).expect("rock");
    for (name, side) in [("albedo.png", 32), ("inst_albedo.png", 64), ("detail.png", 16)] {
        regia_test_utils::write_atomic(&dir.join("assets").join(name), &png_bytes(side)).expect("png");
    }
    let mut graph = regia_matgraph::MaterialGraph::new("RockGraph");
    for (name, path, color_space) in [
        ("albedo", "assets/albedo.png", regia_matgraph::ColorSpace::Srgb),
        ("detail", "assets/detail.png", regia_matgraph::ColorSpace::Linear),
    ] {
        graph.textures.push(regia_matgraph::TextureDecl {
            name: name.into(),
            path: path.into(),
            color_space,
        });
    }
    regia_test_utils::write_atomic(
        &dir.join("assets/rock.matgraph.ron"),
        graph.to_ron().expect("graph ron").as_bytes(),
    )
    .expect("write graph");
    let mut inst = regia_matgraph::MaterialInstance::new("assets/rock.matgraph.ron");
    inst.textures
        .insert("albedo".into(), "assets/inst_albedo.png".into());
    regia_test_utils::write_atomic(
        &dir.join("assets/rock.matinst.ron"),
        inst.to_ron().expect("inst ron").as_bytes(),
    )
    .expect("write inst");

    let mut world = World::new();
    world.insert_resource(crate::agent_ext::EditorProject {
        root: Some(dir.clone()),
    });
    let [e_graph, e_inst] = ["assets/rock.matgraph.ron", "assets/rock.matinst.ron"].map(|material| {
        world
            .spawn((Transform::default(), MeshSource::new("assets/rock.glb", material)))
            .id()
    });
    let unresolved = refresh(&mut world, StatsScope::All, true);
    assert_eq!(crate::mesh_source::resolve_mesh_sources(&mut world), 2);
    for entity in [e_graph, e_inst] {
        let resolved = world
            .get::<crate::mesh_source::ResolvedMesh>(entity)
            .expect("resolved");
        assert!(
            resolved
                .material
                .as_ref()
                .is_some_and(|m| m.surface_graph.is_some()),
            "the graph material must load: {:?}",
            resolved.error
        );
    }

    let stats = refresh(&mut world, StatsScope::All, false);
    // 64x64 full chain 21844 B, 32x32 5460 B, 16x16 1364 B.
    let rows: Vec<_> = stats
        .textures
        .iter()
        .map(|r| (r.bytes, r.slots.clone(), r.entities.clone()))
        .collect();
    assert_eq!(rows.len(), 3, "{:#?}", stats.textures);
    assert_eq!(rows[0].0, 21844);
    assert_eq!(rows[0].2, vec![e_inst]);
    assert_eq!(
        rows[1],
        (5460, vec!["RockGraph/albedo".to_owned()], vec![e_graph])
    );
    assert_eq!(rows[2].0, 1364);
    assert_eq!(rows[2].2, vec![e_graph, e_inst]);
    assert_eq!(stats.totals.texture_bytes, 21844 + 5460 + 1364);
    assert_eq!(
        stats.totals.texture_bytes, unresolved.totals.texture_bytes,
        "loading the material does not change what it costs"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// KIF-2052: the thin-film coverage and thickness files are packed into one bound texture, so a
/// resolved thin-film override is one row, not the packed map plus both source files.
#[test]
fn kib_model_texture_estimate_resolved_thin_film_counted_once() {
    let dir = regia_test_utils::unique_temp_dir("kib_tex_resolved_film");
    std::fs::create_dir_all(dir.join("assets")).expect("assets");
    regia_test_utils::write_atomic(&dir.join("assets/coverage.png"), &png_bytes(32)).expect("coverage");
    regia_test_utils::write_atomic(&dir.join("assets/thickness.png"), &png_bytes(32)).expect("thickness");
    let mut mat = regia_asset::MaterialAssetRon::default_standard();
    mat.name = Some("Film".into());
    mat.thin_film = Some(regia_asset::ThinFilmParams {
        factor: 1.0,
        factor_map: Some(regia_asset::TextureSlot::Path("assets/coverage.png".into())),
        thickness_map: Some(regia_asset::TextureSlot::Path("assets/thickness.png".into())),
        ..Default::default()
    });
    regia_test_utils::write_atomic(
        &dir.join("assets/film.material.ron"),
        mat.to_ron_string().expect("film").as_bytes(),
    )
    .expect("write film");

    let mut world = World::new();
    world.insert_resource(crate::agent_ext::EditorProject {
        root: Some(dir.clone()),
    });
    let entity = world
        .spawn((
            Transform::default(),
            MeshSource::new(MeshSource::BUILTIN_CUBE, "assets/film.material.ron"),
        ))
        .id();
    assert_eq!(crate::mesh_source::resolve_mesh_sources(&mut world), 1);
    let film = world
        .get::<crate::mesh_source::ResolvedMesh>(entity)
        .and_then(|resolved| resolved.material.clone())
        .and_then(|material| material.thin_film_map.clone())
        .expect("the packed thin-film map must load");
    assert_eq!((film.width, film.height), (32, 32));

    let stats = refresh(&mut world, StatsScope::All, false);
    assert_eq!(stats.textures.len(), 1, "{:#?}", stats.textures);
    assert_eq!(stats.textures[0].slots, vec!["Film/thin_film".to_owned()]);
    assert_eq!(stats.textures[0].entities, vec![entity]);
    assert_eq!(stats.totals.texture_bytes, 5460);
    let _ = std::fs::remove_dir_all(&dir);
}
