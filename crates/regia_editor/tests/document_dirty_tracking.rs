// SPDX-License-Identifier: MPL-2.0
//! SP-13 regression checks against the existing document model and registered agent surface.

use regia_agent::extension::AgentExtension;
use regia_ecs::prelude::*;
use serde_json::{Value, json};

struct Session {
    root: std::path::PathBuf,
    world: World,
}

impl Session {
    fn new() -> Self {
        let root = regia_test_utils::unique_temp_dir("document-dirty-tracking");
        let mut world = World::new();
        world.insert_resource(regia_editor::command::UndoStack::new());
        world.insert_resource(regia_editor::agent_ext::EditorProject {
            root: Some(root.clone()),
        });
        regia_editor::agent_ext::install(&mut world);
        Self { root, world }
    }

    fn call(&mut self, method: &str, params: Value) -> Value {
        let extension = self.world.resource::<AgentExtension>().clone();
        let Some((_, handler)) = extension.method(method) else {
            panic!("missing registered method {method}");
        };
        handler(&mut self.world, &params).unwrap_or_else(|error| panic!("{method}: {error:?}"))
    }

    fn two_saved_documents(&mut self) {
        self.call(
            "editor.matgraph_open",
            json!({ "create": true, "path": "assets/a.matgraph.ron" }),
        );
        self.call("editor.matgraph_save", json!({}));
        self.call(
            "editor.matgraph_function_open",
            json!({ "create": true, "path": "assets/b.matfunc.ron" }),
        );
        self.call("editor.matgraph_save", json!({}));
        self.assert_flags(false, false);
    }

    fn select(&mut self, index: usize) {
        self.call("editor.matgraph_tabs", json!({ "select": index }));
    }

    fn edit(&mut self, name: &str) {
        self.call(
            "editor.matgraph_edit",
            json!({ "op": "add", "name": name, "node": "Float(0.5)" }),
        );
    }

    fn assert_flags(&mut self, a: bool, b: bool) {
        let state = self.call("editor.matgraph_tabs", json!({}));
        assert_eq!(state["tabs"].as_array().map(Vec::len), Some(2), "{state}");
        assert_eq!(state["tabs"][0]["dirty"], a, "document A: {state}");
        assert_eq!(state["tabs"][1]["dirty"], b, "document B: {state}");
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[test]
fn two_documents_dirty_independently() {
    let mut session = Session::new();
    session.two_saved_documents();
    session.select(0);
    session.edit("edit_a");
    session.assert_flags(true, false);
    session.select(1);
    session.edit("edit_b");
    session.assert_flags(true, true);
    let before_b = std::fs::read(session.root.join("assets/b.matfunc.ron")).expect("saved B fixture");
    session.select(0);
    session.call("editor.matgraph_save", json!({}));
    session.assert_flags(false, true);
    let saved_a = std::fs::read_to_string(session.root.join("assets/a.matgraph.ron")).expect("saved A");
    let saved_a = regia_matgraph::MaterialGraph::from_ron(&saved_a).expect("parse saved A");
    assert!(saved_a.nodes.contains_key("edit_a"), "A's edit must reach disk");
    assert_eq!(
        std::fs::read(session.root.join("assets/b.matfunc.ron")).expect("B after saving A"),
        before_b,
        "saving A must leave B's file unchanged"
    );
    session.select(1);
    assert_eq!(session.call("editor.matgraph_state", json!({}))["dirty"], true);
}

#[test]
fn panel_flag_does_not_collapse_documents() {
    let mut session = Session::new();
    session.two_saved_documents();
    // Replace the active function with a graph: both open documents now have the same kind.
    session.call(
        "editor.matgraph_open",
        json!({ "create": true, "path": "assets/b.matgraph.ron" }),
    );
    session.call("editor.matgraph_save", json!({}));
    session.assert_flags(false, false);
    let tabs = session.call("editor.matgraph_tabs", json!({}));
    assert_eq!(tabs["tabs"][0]["kind"], "graph");
    assert_eq!(tabs["tabs"][1]["kind"], "graph");
    session.select(0);
    session.edit("edit_a");
    session.assert_flags(true, false);
    session.select(1);
    session.assert_flags(true, false);
    assert_eq!(session.call("editor.matgraph_state", json!({}))["dirty"], false);
    session.edit("edit_b");
    session.assert_flags(true, true);
    // Undo while the other document is active must change the originating document's flag.
    session.select(0);
    session.call("editor.undo", json!({}));
    session.assert_flags(true, false);
    session.call("editor.redo", json!({}));
    session.assert_flags(true, true);
    session.select(1);
    session.call("editor.matgraph_save", json!({}));
    session.assert_flags(true, false);
    session.select(0);
    assert_eq!(session.call("editor.matgraph_state", json!({}))["dirty"], true);
}

#[test]
fn shared_level_history_keeps_document_save_points_independent() {
    use regia_core::{id::Guid, math::Vec3};
    use regia_scene::prelude::EntityGuid;

    let mut session = Session::new();
    let mut app = regia_app::prelude::App::new();
    app.add_plugins(regia_scene::ScenePlugin);
    app.insert_resource(regia_editor::command::UndoStack::new());
    app.insert_resource(regia_editor::agent_ext::EditorProject {
        root: Some(session.root.clone()),
    });
    regia_editor::agent_ext::install(app.world_mut());
    std::mem::swap(&mut session.world, app.world_mut());

    for (name, level, entity) in [("a", 1, 10), ("b", 2, 20)] {
        let file = session.root.join(format!("{name}.level.ron"));
        let text = format!(
            r#"SceneFile(format_version: {}, entities: [
                (guid: "{}", name: "{name}", components: {{
                    "regia_scene::transform::Transform": (),
                }}),
            ], resources: {{}})"#,
            regia_scene::format::SCENE_FORMAT_VERSION,
            Guid::from_u128(entity),
        );
        let temporary = file.with_extension("lane-new");
        std::fs::write(&temporary, text).expect("level fixture");
        std::fs::rename(&temporary, &file).expect("publish level fixture");
        let meta = regia_asset::MetaSidecar::new("level", regia_asset::AssetId(Guid::from_u128(level)));
        let meta_file = regia_asset::meta_path_for(&file);
        let temporary = meta_file.with_extension("lane-new");
        std::fs::write(&temporary, meta.to_ron_string().expect("serialize meta")).expect("meta fixture");
        std::fs::rename(temporary, meta_file).expect("publish meta fixture");
    }
    let open = regia_editor::level_io::open_level_file(&mut session.world, &session.root.join("a.level.ron"))
        .expect("open host A");
    session.world.insert_resource(open);
    session.call(
        "editor.levels_open",
        json!({ "op": "open", "path": "b.level.ron" }),
    );

    let flags = |session: &mut Session, a: bool, b: bool| {
        let state = session.call("editor.levels_open", json!({}));
        let documents = state["documents"].as_array().expect("documents");
        assert_eq!(documents.len(), 2, "{state}");
        for (id, dirty) in [(1, a), (2, b)] {
            let id = Guid::from_u128(id).to_string();
            let document = documents.iter().find(|doc| doc["id"] == id).expect("document id");
            assert_eq!(document["dirty"], dirty, "{state}");
        }
    };
    let edit = |session: &mut Session, guid: u128, x: f32| {
        let world = &mut session.world;
        let entity = world
            .query::<(Entity, &EntityGuid)>()
            .iter(world)
            .find(|(_, id)| id.0 == Guid::from_u128(guid))
            .map(|(entity, _)| entity)
            .expect("document's entity");
        regia_editor::inspector::edit_value(
            world,
            &[entity],
            "Transform",
            "translation",
            Box::new(Vec3::new(x, 0.0, 0.0)),
        )
        .expect("undoable inspector edit");
        regia_editor::level_dirty::feed_documents(world);
    };
    flags(&mut session, false, false);
    edit(&mut session, 10, 5.0);
    flags(&mut session, true, false);
    edit(&mut session, 20, 8.0);
    flags(&mut session, true, true);
    let before_b = std::fs::read(session.root.join("b.level.ron")).expect("saved B level");
    session.call(
        "editor.levels_open",
        json!({ "op": "save", "document": Guid::from_u128(1).to_string() }),
    );
    flags(&mut session, false, true);
    assert_eq!(
        std::fs::read(session.root.join("b.level.ron")).expect("B after saving A"),
        before_b
    );
    session.call("editor.undo", json!({}));
    flags(&mut session, false, false);
    session.call("editor.redo", json!({}));
    flags(&mut session, false, true);
}
