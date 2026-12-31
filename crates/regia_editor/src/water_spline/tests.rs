// SPDX-License-Identifier: MPL-2.0
//! Carve ownership across a save and a reload: each session below is its own `App` over the same
//! project folder, saved and opened through the calls the shell makes.

use super::*;
use crate::level_io::OpenLevel;
use regia_app::prelude::*;
use std::path::{Path, PathBuf};

struct Session {
    app: App,
    level: PathBuf,
}

impl Session {
    fn app(root: &Path) -> App {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        app.add_plugins(regia_scene::ScenePlugin);
        app.insert_resource(regia_agent::AgentSettings {
            project_dir: Some(root.to_path_buf()),
        });
        app.add_plugins(regia_agent::AgentPlugin);
        app.init_resource::<crate::command::UndoStack>();
        app.init_resource::<Selection>();
        app.insert_resource(crate::agent_ext::EditorProject {
            root: Some(root.to_path_buf()),
        });
        // The river, lake and body components a level file may hold.
        app.register_type::<Spline>();
        app.register_type::<WaterBody>();
        app
    }

    /// A new level `arena` with a flat 129 x 129 terrain over 128 m, not saved yet.
    fn create(root: &Path) -> Self {
        std::fs::create_dir_all(root.join("assets/maps")).expect("assets");
        let level = root.join("assets/maps/arena.level.ron");
        let mut app = Self::app(root);
        let mut open = crate::level_io::new_level(app.world_mut());
        open.path = Some(level.clone());
        app.world_mut().insert_resource(open);
        app.finish_plugins();
        app.update();
        let spec = crate::terrain_create::TerrainCreateSpec {
            name: "hills".into(),
            size: Some(129),
            height_range: [-10.0, 90.0],
            ..Default::default()
        };
        crate::terrain_create::start(app.world_mut(), &spec).expect("start");
        match crate::terrain_create::finish_now(app.world_mut()).expect("ended") {
            crate::terrain_create::CreateEnd::Created(_) => {}
            other => panic!("no terrain: {other:?}"),
        }
        let mut out = Self { app, level };
        out.frame();
        out
    }

    /// Opens the saved level in a new session.
    fn open(root: &Path) -> Self {
        Self::open_path(root, root.join("assets/maps/arena.level.ron"))
    }

    fn open_path(root: &Path, level: PathBuf) -> Self {
        let mut app = Self::app(root);
        app.finish_plugins();
        app.update();
        let open = crate::level_io::open_level_file(app.world_mut(), &level).expect("open");
        app.world_mut().insert_resource(open);
        let mut out = Self { app, level };
        // A loaded spline settles for a frame before its carve is looked at.
        for _ in 0..3 {
            out.frame();
        }
        out
    }

    fn world(&mut self) -> &mut World {
        self.app.world_mut()
    }

    /// The part of a shell frame that keeps identities, terrain files and water up to date.
    fn frame(&mut self) {
        crate::visibility::ensure_scene_identity(self.world());
        crate::terrain_tool::frame_effects(self.world());
        frame_effects(self.world());
    }

    fn save(&mut self) {
        let level = self.level.clone();
        let mut open = self.app.world().resource::<OpenLevel>().clone();
        crate::level_io::save_level_and_terrain(self.world(), &open, &level).expect("save");
        open.path = Some(level);
        self.world().insert_resource(open);
        crate::terrain_tool::commit_terrain_save(self.world());
    }

    fn water(&mut self, kind: &str, at: [f32; 3]) -> Entity {
        crate::shapes::create_actor(self.world(), kind, Some(Vec3::from_array(at))).expect("water")
    }

    /// The one water spline of `kind` in the level.
    fn find(&mut self, kind: WaterKind) -> Entity {
        let mut query = self.app.world_mut().query::<(Entity, &Spline)>();
        let found: Vec<Entity> = query
            .iter(self.app.world())
            .filter(|(_, s)| water_kind(s) == Some(kind))
            .map(|(e, _)| e)
            .collect();
        assert_eq!(found.len(), 1, "one {} in the level", kind.name());
        found[0]
    }

    fn edit(&mut self, entity: Entity, mut params: Value) -> Value {
        params["entity"] = json!(entity.to_bits());
        water_spline_method(self.world(), &params).expect("water edit")
    }

    fn delete(&mut self, kind: WaterKind) {
        let entity = self.find(kind);
        let out = self.edit(entity, json!({ "op": "remove" }));
        assert_eq!(out["removed"], true);
        self.frame();
    }

    /// Undo or redo, then enough frames for a restored spline to settle.
    fn step(&mut self, step: fn(&mut World) -> bool) {
        assert!(step(self.world()), "a history step");
        for _ in 0..3 {
            self.frame();
        }
    }

    fn terrain(&mut self) -> Entity {
        let mut query = self.app.world_mut().query_filtered::<Entity, With<Terrain>>();
        query.single(self.app.world()).expect("one terrain")
    }

    /// The heights as the cooked terrain stores them.
    fn heights(&mut self) -> Vec<u16> {
        let terrain = self.terrain();
        self.app
            .world()
            .get::<Terrain>(terrain)
            .expect("terrain")
            .map
            .to_heightfield()
            .samples
    }

    /// The live heights, bit for bit.
    fn exact(&mut self) -> Vec<u32> {
        let terrain = self.terrain();
        let map = &self.app.world().get::<Terrain>(terrain).expect("terrain").map;
        map.heights().iter().map(|h| h.to_bits()).collect()
    }

    /// Writes a 2 x 2 sample patch of height `to` at world `(x, z)`, as a host edit would.
    fn patch(&mut self, x: f32, z: f32, to: f32) -> Vec<usize> {
        let terrain = self.terrain();
        let map = &self.app.world().get::<Terrain>(terrain).expect("terrain").map;
        let [c, r] = map.world_to_grid(x, z);
        let (col, row, width) = (c.round() as u32, r.round() as u32, map.width());
        let rect = DirtyRect {
            col_start: col,
            col_end: col + 2,
            row_start: row,
            row_end: row + 2,
        };
        write_heights(self.world(), terrain, rect, &[to; 4]).expect("patch");
        [(0, 0), (1, 0), (0, 1), (1, 1)]
            .map(|(dc, dr)| ((row + dr) * width + col + dc) as usize)
            .to_vec()
    }

    fn sculpt(&mut self) {
        let terrain = self.terrain();
        assert!(crate::terrain_tool::begin_stroke(
            self.world(),
            terrain,
            Vec2::ZERO,
            false
        ));
        crate::terrain_tool::end_stroke(self.world());
        crate::terrain_tool::pump(self.world(), true);
    }
}

fn changed(a: &[u16], b: &[u16]) -> usize {
    a.iter().zip(b).filter(|(a, b)| a != b).count()
}

/// The heights a level has with only `kind` in it, from the same flat ground.
fn alone(kind: &str, at: [f32; 3]) -> Vec<u16> {
    let root = regia_test_utils::unique_temp_dir("water_carves_alone");
    let mut session = Session::create(&root);
    session.water(kind, at);
    let heights = session.heights();
    std::fs::remove_dir_all(&root).ok();
    heights
}

const LAKE_AT: [f32; 3] = [0.0, 0.0, 0.0];
/// Crosses the lake's shore, so the two carves share samples in both falloff bands.
const RIVER_AT: [f32; 3] = [6.0, 0.0, 2.0];

/// A saved level with a lake and a lower-only river over part of it: `(flat, stacked)` heights.
fn stacked_level(root: &Path) -> (Vec<u16>, Vec<u16>) {
    let mut session = Session::create(root);
    let flat = session.heights();
    session.water("lake", LAKE_AT);
    let lake = session.heights();
    session.water("river", RIVER_AT);
    let stacked = session.heights();
    assert!(changed(&flat, &lake) > 50, "the lake carved");
    assert!(changed(&lake, &stacked) > 20, "the river carved past the lake");
    session.save();
    (flat, stacked)
}

#[test]
fn kib_editor_terrain_authoring_water_delete_after_reload_restores_the_ground() {
    let root = regia_test_utils::unique_temp_dir("water_carves_delete");
    let (flat, carved) = {
        let mut first = Session::create(&root);
        let flat = first.heights();
        first.water("river", [0.0; 3]);
        let carved = first.heights();
        assert!(changed(&flat, &carved) > 50, "the river carved");
        first.save();
        (flat, carved)
    };
    let mut second = Session::open(&root);
    assert_eq!(changed(&second.heights(), &carved), 0, "a reload keeps the carve");
    second.delete(WaterKind::River);
    assert_eq!(changed(&second.heights(), &flat), 0, "the ground is back");
    second.save();
    let mut third = Session::open(&root);
    assert_eq!(changed(&third.heights(), &flat), 0, "and stays back after a save");
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn kib_editor_terrain_authoring_water_carve_survives_repeated_reloads() {
    let root = regia_test_utils::unique_temp_dir("water_carves_repeat");
    let (flat, stacked) = stacked_level(&root);
    for round in 0..3 {
        let mut session = Session::open(&root);
        assert_eq!(
            changed(&session.heights(), &stacked),
            0,
            "round {round} carved again"
        );
        let river = session.find(WaterKind::River);
        assert_eq!(
            session.edit(river, json!({ "op": "get" }))["carve"]["state"],
            "applied"
        );
        session.save();
    }
    // An edit after the reload starts from the ground under the first carve, not from the carve.
    let mut session = Session::open(&root);
    session.delete(WaterKind::Lake);
    let river = session.find(WaterKind::River);
    session.edit(river, json!({ "op": "carve", "blend": "off" }));
    assert_eq!(changed(&session.heights(), &flat), 0);
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn kib_editor_terrain_authoring_overlapping_waters_restore_only_their_own_ground() {
    let river_alone = alone("river", RIVER_AT);
    let lake_alone = alone("lake", LAKE_AT);
    for (first, left, last) in [
        (WaterKind::Lake, &river_alone, WaterKind::River),
        (WaterKind::River, &lake_alone, WaterKind::Lake),
    ] {
        let root = regia_test_utils::unique_temp_dir("water_carves_overlap");
        let (flat, _) = stacked_level(&root);
        let mut session = Session::open(&root);
        session.delete(first);
        assert_eq!(
            changed(&session.heights(), left),
            0,
            "deleting the {} leaves the other carve alone",
            first.name()
        );
        session.save();
        // The remaining record still owns the ground below it after another reload.
        let mut session = Session::open(&root);
        assert_eq!(changed(&session.heights(), left), 0);
        session.delete(last);
        assert_eq!(
            changed(&session.heights(), &flat),
            0,
            "both gone after {}",
            first.name()
        );
        std::fs::remove_dir_all(&root).ok();
    }
}

#[test]
fn kib_editor_terrain_authoring_water_delete_after_reload_keeps_foreign_edits() {
    let root = regia_test_utils::unique_temp_dir("water_carves_foreign");
    let flat = {
        let mut first = Session::create(&root);
        let flat = first.heights();
        first.water("lake", LAKE_AT);
        first.water("river", RIVER_AT);
        // One edit between the save and the carve, on samples both waters lowered.
        first.patch(6.0, 2.0, 4.0);
        first.save();
        flat
    };
    let mut second = Session::open(&root);
    let mut kept = second.patch(-2.0, -1.0, 7.0);
    let edited = second.heights();
    let terrain = second.terrain();
    {
        let map = &second.app.world().get::<Terrain>(terrain).expect("terrain").map;
        let [c, r] = map.world_to_grid(6.0, 2.0);
        let at = (r.round() as u32 * map.width() + c.round() as u32) as usize;
        kept.extend([
            at,
            at + 1,
            at + map.width() as usize,
            at + map.width() as usize + 1,
        ]);
    }
    second.delete(WaterKind::Lake);
    second.delete(WaterKind::River);
    let after = second.heights();
    for i in 0..after.len() {
        let want = if kept.contains(&i) { edited[i] } else { flat[i] };
        assert_eq!(after[i], want, "sample {i} (edited: {})", kept.contains(&i));
    }
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn kib_editor_terrain_authoring_water_delete_after_reload_undoes_exactly() {
    let root = regia_test_utils::unique_temp_dir("water_carves_undo");
    let (flat, stacked) = stacked_level(&root);
    let river_alone = alone("river", RIVER_AT);
    let mut session = Session::open(&root);
    let before = session.exact();
    // A stroke raises ground the lake owns; the delete must leave it and the undo must bring back
    // the carve below it.
    session.sculpt();
    let sculpted = session.exact();
    assert_ne!(sculpted, before, "the stroke landed");
    session.delete(WaterKind::Lake);
    let deleted = session.exact();
    assert_ne!(deleted, sculpted);
    session.step(crate::command::undo_world);
    assert!(session.exact() == sculpted, "undoing the delete");
    session.step(crate::command::redo_world);
    assert!(session.exact() == deleted, "redoing the delete");
    session.step(crate::command::undo_world);
    session.step(crate::command::undo_world);
    assert!(session.exact() == before, "undoing the stroke");
    // The undone delete left ownership whole: the same delete, saved, still works next session.
    session.save();
    let mut session = Session::open(&root);
    assert_eq!(changed(&session.heights(), &stacked), 0);
    session.delete(WaterKind::Lake);
    assert_eq!(changed(&session.heights(), &river_alone), 0);
    session.delete(WaterKind::River);
    assert_eq!(changed(&session.heights(), &flat), 0);
    std::fs::remove_dir_all(&root).ok();
}

/// A carve file the build cannot trust is kept as it is, the ground is not touched, and the water
/// says why.
fn refused_file(tag: &str, bytes: &[u8], code: &str) {
    let root = regia_test_utils::unique_temp_dir(tag);
    let (_, stacked) = stacked_level(&root);
    let file = root.join("assets/maps/hills/hills.terrain.watercarves");
    std::fs::write(&file, bytes).expect("damage the file");
    let mut session = Session::open(&root);
    let lake = session.find(WaterKind::Lake);
    let out = session.edit(lake, json!({ "op": "get" }));
    assert_eq!(out["carve"]["state"], "refused", "{out}");
    assert_eq!(out["carve"]["code"], code, "{out}");
    assert!(
        out["carve"]["message"]
            .as_str()
            .is_some_and(|m| m.contains("hills.terrain.watercarves")),
        "{out}"
    );
    assert_eq!(
        changed(&session.heights(), &stacked),
        0,
        "nothing is carved again"
    );
    session.delete(WaterKind::Lake);
    assert_eq!(changed(&session.heights(), &stacked), 0, "nothing is guessed");
    session.save();
    assert_eq!(std::fs::read(&file).expect("kept"), bytes, "the file is kept");
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn kib_editor_terrain_authoring_unreadable_water_carves_are_kept() {
    refused_file(
        "water_carves_damaged",
        &[1, 2, 3, 0xff, 0xff],
        "water_carve_file_invalid",
    );
}

#[test]
fn kib_editor_terrain_authoring_newer_water_carves_are_kept() {
    refused_file("water_carves_newer", &[99, 0, 0], "water_carve_file_version");
}
