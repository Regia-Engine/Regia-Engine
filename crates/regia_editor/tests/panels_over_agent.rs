// SPDX-License-Identifier: MPL-2.0
//! The Layers, Tests and asset panels over the agent protocol (rule 8): every call goes through the
//! real dispatcher (registration, parameter schema, permissions), fed from an in-process inbox so
//! each one is answered within one frame. The unit tests in the panel modules call the handlers
//! directly; this file proves the methods reach them from a client and that errors keep their codes.

use crossbeam_channel::Sender;
use regia_agent::protocol::{Request, RpcError};
use regia_agent::server::Inbound;
use regia_app::prelude::*;
use regia_core::id::Guid;
use regia_editor::command::UndoStack;
use regia_editor::level_io::{self, OpenLevel};
use regia_editor::selection::{SelectMode, Selection};
use regia_scene::layers::{LayerDefs, LayerDefsLibrary, LayerParked};
use regia_scene::level::{Level, LevelId, LevelLibrary, LoadMode, open_level};
use serde_json::{Value, json};

const DEFS_ID: Guid = Guid::from_u128(0xd0);
const LEVEL: LevelId = LevelId(Guid::from_u128(0x1e));
const MEMBER: Guid = Guid::from_u128(0x20);

struct Client {
    app: App,
    inbox: Sender<Inbound>,
    next_id: u64,
}

impl Client {
    /// The editor's edit world with the agent plugin and a level with one member of layer `night`.
    fn new(project: &std::path::Path) -> Self {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        app.add_plugins(regia_scene::ScenePlugin);
        app.insert_resource(regia_agent::AgentSettings {
            project_dir: Some(project.to_path_buf()),
        });
        app.add_plugins(regia_agent::AgentPlugin);
        app.init_resource::<UndoStack>()
            .init_resource::<Selection>()
            .init_resource::<regia_editor::viewport::EditorCamera>()
            .init_resource::<regia_editor::viewport::GizmoState>()
            .init_resource::<regia_editor::viewport::ViewportSettings>();
        let defs = LayerDefs::from_ron_str(
            r#"LayerDefs(format_version: 1, layers: [
                (name: "night", kind: Runtime, debug_color: (0.0, 0.0, 0.0), parent: None),
            ])"#,
        )
        .expect("defs");
        app.world_mut()
            .resource_mut::<LayerDefsLibrary>()
            .insert(DEFS_ID, defs);
        let text = format!(
            r#"SceneFile(format_version: {v}, entities: [
                (guid: "{MEMBER}", components: {{
                    "regia_scene::transform::Transform": (translation: (0.0, 0.0, 0.0), rotation: (0.0, 0.0, 0.0, 1.0), scale: (1.0, 1.0, 1.0)),
                    "regia_scene::layers::LayerMembership": (layers: ["night"]),
                }}),
            ], resources: {{
                "regia_scene::layers::LevelLayers": (defs: ["asset:{DEFS_ID}"], entries: []),
            }})"#,
            v = regia_scene::format::SCENE_FORMAT_VERSION,
        );
        let level = Level::from_ron_str(LEVEL, &text).expect("level");
        app.world_mut().resource_mut::<LevelLibrary>().insert(level);
        open_level(app.world_mut(), LEVEL, LoadMode::Replace).expect("open");
        app.world_mut().insert_resource(OpenLevel {
            id: LEVEL,
            path: None,
        });
        level_io::reset_edit_state(app.world_mut());
        regia_editor::agent_ext::install(app.world_mut());
        app.finish_plugins();
        app.update();
        let (inbox, requests) = crossbeam_channel::unbounded::<Inbound>();
        app.world_mut().insert_resource(regia_agent::AgentInbox(requests));
        let mut permissions = regia_agent::AgentPermissions::default();
        permissions.config.rate_limit_per_second = 10_000;
        app.world_mut().insert_resource(permissions);
        Self {
            app,
            inbox,
            next_id: 0,
        }
    }

    fn try_call(&mut self, method: &str, params: Value) -> Result<Value, RpcError> {
        self.next_id += 1;
        let (reply, answer) = crossbeam_channel::bounded(1);
        let request = Request {
            jsonrpc: "2.0".into(),
            id: Some(json!(self.next_id)),
            method: method.into(),
            params,
        };
        self.inbox.send(Inbound { request, reply }).expect("inbox open");
        self.app.update();
        let response = answer
            .try_recv()
            .expect("the dispatcher answers within the frame");
        match (response.result, response.error) {
            (_, Some(error)) => Err(error),
            (Some(value), None) => Ok(value),
            (None, None) => panic!("{method}: empty response"),
        }
    }

    fn call(&mut self, method: &str, params: Value) -> Value {
        match self.try_call(method, params.clone()) {
            Ok(value) => value,
            Err(err) => panic!("{method} {params}: {err:?}"),
        }
    }

    fn parked(&mut self) -> usize {
        let world = self.app.world_mut();
        world.query::<&LayerParked>().iter(world).count()
    }
}

/// The error's data code.
fn code(err: &RpcError) -> &str {
    err.data
        .as_ref()
        .and_then(|data| data.get("code"))
        .and_then(Value::as_str)
        .unwrap_or_default()
}

#[test]
fn the_layers_panel_parks_a_member_from_a_client() {
    let project = regia_test_utils::unique_temp_dir("panels_over_agent_layers");
    let mut client = Client::new(&project);
    let state = client.call("editor.layers_panel_state", json!({}));
    assert_eq!(state["layers"][0]["name"], "night");
    assert_eq!(state["layers"][0]["members"], 1);
    assert_eq!(client.parked(), 0);

    client.call(
        "editor.layers_panel_set",
        json!({ "layer": "night", "visible": false }),
    );
    client.app.update();
    assert_eq!(client.parked(), 1, "hiding parks the member");

    client.call(
        "editor.layers_panel_set",
        json!({ "layer": "night", "visible": true }),
    );
    client.app.update();
    assert_eq!(client.parked(), 0, "showing brings it back");

    let err = client
        .try_call(
            "editor.layers_panel_set",
            json!({ "layer": "ghost", "visible": true }),
        )
        .expect_err("unknown layer");
    assert_eq!(code(&err), "layer_unknown", "{err:?}");
    let _ = std::fs::remove_dir_all(&project);
}

#[test]
fn the_placed_edit_method_checks_its_action_before_acting() {
    let project = regia_test_utils::unique_temp_dir("panels_over_agent_placed");
    let mut client = Client::new(&project);
    let err = client
        .try_call("editor.placed_edit", json!({ "action": "melt" }))
        .expect_err("bad action");
    assert!(err.message.contains("begin, commit or discard"), "{err:?}");
    let err = client
        .try_call("editor.placed_edit", json!({ "action": "begin" }))
        .expect_err("no entity");
    assert!(err.message.contains("`entity`"), "{err:?}");
    let _ = std::fs::remove_dir_all(&project);
}

#[test]
fn the_asset_panels_answer_a_client_before_any_run() {
    let project = regia_test_utils::unique_temp_dir("panels_over_agent_assets");
    let mut client = Client::new(&project);
    let state = client.call("editor.asset_panels_state", json!({ "limit": 10 }));
    assert_eq!(state["source"], "none");
    assert_eq!(state["problems"]["ran"], false);
    assert_eq!(state["graph"]["can_back"], false);
    let err = client
        .try_call("editor.problems_panel", json!({ "run": true }))
        .expect_err("no project set to validate");
    assert_eq!(code(&err), "registry_not_loaded", "{err:?}");
    let _ = std::fs::remove_dir_all(&project);
}

#[test]
fn the_tests_panel_lists_nothing_and_refuses_an_unknown_test() {
    let project = regia_test_utils::unique_temp_dir("panels_over_agent_tests");
    let mut client = Client::new(&project);
    let state = client.call("editor.tests_panel_state", json!({}));
    assert_eq!(state["tests"], json!([]));
    let err = client
        .try_call("editor.tests_panel_open", json!({ "test": "ghost" }))
        .expect_err("unknown test");
    assert_eq!(code(&err), "test_not_found", "{err:?}");
    let err = client
        .try_call("editor.tests_panel_open", json!({}))
        .expect_err("`test` is a required parameter");
    assert!(err.message.contains("test"), "{err:?}");
    let _ = std::fs::remove_dir_all(&project);
}

/// ADR-3285: a read-only client cannot open a test row, and the selection stays.
#[test]
fn a_read_only_client_cannot_open_a_test_row() {
    let project = regia_test_utils::unique_temp_dir("panels_over_agent_tests_read_only");
    let mut client = Client::new(&project);
    let entity = client.app.world_mut().spawn_empty().id();
    client
        .app
        .world_mut()
        .resource_mut::<Selection>()
        .select(entity, SelectMode::Replace);
    client
        .app
        .world_mut()
        .insert_resource(regia_agent::AgentPermissions {
            config: regia_agent::AgentConfig::fail_closed(),
            source: None,
        });
    let err = client
        .try_call("editor.tests_panel_open", json!({ "test": "ghost" }))
        .expect_err("read-only");
    assert_eq!(code(&err), "F0012", "{err:?}");
    let selection = client.app.world().resource::<Selection>();
    assert_eq!(selection.entities(), &[entity]);
    assert_eq!(selection.primary(), Some(entity));
    let _ = std::fs::remove_dir_all(&project);
}

/// Biome authoring through the real dispatcher: `editor.create_asset { kind:
/// "biome" }` (Content ▸ New ▸ Biome) writes a biome, the Biome editor opens it, edits it by field
/// path, refuses a value with its code, undoes, saves, and the runtime loader reads the file.
#[test]
fn the_biome_editor_creates_edits_and_saves_from_a_client() {
    let project = regia_test_utils::unique_temp_dir("panels_over_agent_biome");
    let mut client = Client::new(&project);
    client
        .app
        .world_mut()
        .insert_resource(regia_editor::agent_ext::EditorProject {
            root: Some(project.clone()),
        });
    let made = client.call(
        "editor.create_asset",
        json!({ "kind": "biome", "path": "assets/biomes/fen.biome.ron" }),
    );
    assert_eq!(made["path"], json!("assets/biomes/fen.biome.ron"));
    let state = client.call(
        "editor.biome_panel_open",
        json!({ "path": "assets/biomes/fen.biome.ron" }),
    );
    assert_eq!(state["def"]["name"], json!("fen"));
    assert_eq!(state["dirty"], json!(false));
    // Making the file is a step of the shared history too; the edits below come on top of it.
    let steps_before = state["undo_depth"].as_u64().expect("undo_depth");
    client.call(
        "editor.biome_panel_edit",
        json!({ "op": "add", "path": "layers", "value": { "name": "reeds" } }),
    );
    client.call(
        "editor.biome_panel_edit",
        json!({ "op": "add", "path": "layers/reeds/entries", "value": { "name": "reed", "spawn": { "Mesh": "meshes/reed.glb" } } }),
    );
    client.call(
        "editor.biome_panel_edit",
        json!({ "op": "set", "path": "layers/reeds/entries/reed/filters", "value": [{ "WaterDistance": { "max_m": 4.0, "feather": 1.0 } }] }),
    );
    let refused = client
        .try_call(
            "editor.biome_panel_edit",
            json!({ "op": "set", "path": "layers/reeds/max_child_depth", "value": -1 }),
        )
        .expect_err("a u32 refuses -1");
    let reason = refused
        .data
        .as_ref()
        .and_then(|d| d["reason"].as_str())
        .unwrap_or_default()
        .to_owned();
    assert_eq!(reason, "biome_panel_bad_value", "{refused:?}");
    let state = client.call("editor.biome_panel_get", json!({}));
    assert_eq!(state["undo_depth"], json!(steps_before + 3), "{state}");
    assert_eq!(state["dirty"], json!(true));
    let saved = client.call("editor.biome_panel_save", json!({}));
    assert_eq!(saved["written"], json!("assets/biomes/fen.biome.ron"));
    let text = std::fs::read_to_string(project.join("assets/biomes/fen.biome.ron")).expect("file");
    let def = regia_procgen::biome::def::BiomeDef::from_ron(&text).expect("the runtime loader reads it");
    assert_eq!(def.layers[0].entries[0].filters.len(), 1);
    assert_eq!(text, def.to_ron());
    let _ = std::fs::remove_dir_all(&project);
}

/// Review B3 through the real dispatcher: `editor.biome_panel_open` (and `new: true`) over unsaved
/// edits is refused with `biome_panel_unsaved` and the edits survive; `discard: true` drops them.
#[test]
fn the_biome_editor_refuses_to_drop_unsaved_edits_from_a_client() {
    let project = regia_test_utils::unique_temp_dir("panels_over_agent_biome_unsaved");
    let mut client = Client::new(&project);
    client
        .app
        .world_mut()
        .insert_resource(regia_editor::agent_ext::EditorProject {
            root: Some(project.clone()),
        });
    for path in ["assets/biomes/a.biome.ron", "assets/biomes/b.biome.ron"] {
        client.call("editor.create_asset", json!({ "kind": "biome", "path": path }));
    }
    client.call(
        "editor.biome_panel_open",
        json!({ "path": "assets/biomes/a.biome.ron" }),
    );
    client.call(
        "editor.biome_panel_edit",
        json!({ "op": "set", "path": "priority", "value": 42 }),
    );
    for params in [
        json!({ "path": "assets/biomes/b.biome.ron" }),
        json!({ "path": "assets/biomes/c.biome.ron", "new": true }),
    ] {
        let refused = client
            .try_call("editor.biome_panel_open", params.clone())
            .expect_err("unsaved edits");
        let reason = refused
            .data
            .as_ref()
            .and_then(|d| d["reason"].as_str())
            .unwrap_or_default()
            .to_owned();
        assert_eq!(reason, "biome_panel_unsaved", "{params}: {refused:?}");
        let state = client.call("editor.biome_panel_get", json!({}));
        assert_eq!(state["path"], json!("assets/biomes/a.biome.ron"), "{params}");
        assert_eq!(state["def"]["priority"], json!(42), "{params}: the edit survives");
        assert_eq!(state["dirty"], json!(true));
    }
    let state = client.call(
        "editor.biome_panel_open",
        json!({ "path": "assets/biomes/b.biome.ron", "discard": true }),
    );
    assert_eq!(state["path"], json!("assets/biomes/b.biome.ron"));
    assert_eq!(state["dirty"], json!(false));
    let _ = std::fs::remove_dir_all(&project);
}

/// The graph menu actions reach the registered handlers through the agent dispatcher.
#[test]
fn graph_node_actions_from_a_client() {
    let project = regia_test_utils::unique_temp_dir("graph_node_client");
    let mut client = Client::new(&project);
    client
        .app
        .world_mut()
        .insert_resource(regia_editor::agent_ext::EditorProject {
            root: Some(project.clone()),
        });
    let set = r#"(format_version: 2, assets: [
        (path: "meshes/a.mesh", kind: mesh, references: ["textures/shared.png"]),
        (path: "meshes/b.mesh", kind: mesh, references: ["textures/shared.png"]),
        (path: "textures/shared.png", kind: texture),
    ])"#;
    client.call(
        "editor.reference_graph_panel",
        json!({ "action": "open", "asset": "meshes/a.mesh", "set": set }),
    );
    let picked = client.call(
        "editor.reference_graph_panel",
        json!({ "action": "pick", "asset": "meshes/b.mesh" }),
    );
    assert_eq!(picked["picked"], json!(["meshes/b.mesh"]));
    let shared = client.call(
        "editor.reference_graph_panel",
        json!({ "action": "shared", "assets": ["meshes/a.mesh", "meshes/b.mesh"], "set": set }),
    );
    assert_eq!(shared["query"]["combine"], "intersect");
    let copied = client.call(
        "editor.reference_graph_panel",
        json!({ "action": "copy", "side": "dependencies" }),
    );
    assert_eq!(copied["copied"], "textures/shared.png\n");
    let collection = client.call(
        "editor.reference_graph_collection",
        json!({ "side": "dependencies", "name": "Shared textures" }),
    );
    assert_eq!(collection["added"], 1);
    client.call(
        "editor.reference_graph_panel",
        json!({ "action": "kind", "kind": "mesh", "set": set }),
    );
    let dimmed = client.call(
        "editor.reference_graph_panel",
        json!({ "action": "dim", "on": true, "set": set }),
    );
    assert_eq!(dimmed["dimmed"], json!(["textures/shared.png"]));
    let _ = std::fs::remove_dir_all(&project);
}

/// A changed source is reviewed before writing; cancel preserves the cook and settings, and
/// confirming writes the pending settings and clears their marker through the dispatcher.
#[test]
fn reimport_structure_review_from_a_client() {
    let project = regia_test_utils::unique_temp_dir("reimport_review_client");
    let incoming = regia_test_utils::unique_temp_dir("reimport_review_incoming");
    std::fs::create_dir_all(project.join("assets")).expect("assets");
    std::fs::create_dir_all(&incoming).expect("incoming");
    std::fs::write(incoming.join("robot.glb"), review_model_glb(false)).expect("source");
    let mut client = Client::new(&project);
    client
        .app
        .world_mut()
        .insert_resource(regia_editor::agent_ext::EditorProject {
            root: Some(project.clone()),
        });
    client.call(
        "editor.import_with",
        json!({ "paths": [incoming.join("robot.glb")] }),
    );
    let source = project.join("assets/robot.glb");
    let meta_path = regia_asset::meta_path_for(&source);
    let before = std::fs::read(&meta_path).expect("meta before");
    std::fs::write(&source, review_model_glb(true)).expect("remove material");
    let state = client.call(
        "editor.import_dialog_open",
        json!({ "reimport": "assets/robot.glb" }),
    );
    assert_eq!(
        state["files"][0]["structure"]["materials"]["removed"],
        json!(["trim"])
    );
    let refused = client
        .try_call("editor.import_with", json!({}))
        .expect_err("review required");
    assert_eq!(code(&refused), "F0002");
    let data = refused.data.as_ref().expect("refusal data");
    assert_eq!(data["reason"], "reimport_structure_changed", "{refused:?}");
    assert_eq!(
        data["structure"][0]["changes"]["materials"]["removed"],
        json!(["trim"])
    );
    let closed = client.call("editor.import_dialog_open", json!({ "close": true }));
    assert_eq!(closed["open"], false);
    assert_eq!(closed["confirming"], false);
    assert_eq!(std::fs::read(&meta_path).expect("meta after cancel"), before);
    client.call(
        "editor.import_settings_open",
        json!({ "path": "assets/robot.glb" }),
    );
    let edited = client.call(
        "editor.import_settings_edit",
        json!({ "field": "scale", "value": 2.0 }),
    );
    assert_eq!(edited["pending_reimport"], json!(["assets/robot.glb"]));
    client.call(
        "editor.import_with",
        json!({ "reimport": "assets/robot.glb", "confirm": true }),
    );
    let state = client.call("editor.import_settings_state", json!({}));
    assert_eq!(state["pending_reimport"], json!([]));
    assert_eq!(state["dirty"], false);
    let meta = regia_asset::MetaSidecar::from_ron(&std::fs::read(meta_path).expect("meta after apply"))
        .expect("parse meta");
    assert!(meta.settings.unwrap_or_default().contains("scale: 2.0"));
    assert!(!meta.sub_assets.iter().any(|part| part.path == "material/trim"));
    let _ = std::fs::remove_dir_all(&project);
    let _ = std::fs::remove_dir_all(&incoming);
}

fn review_model_glb(remove_material: bool) -> Vec<u8> {
    let mut bin: Vec<u8> = [0.0f32, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0]
        .iter()
        .flat_map(|v| v.to_le_bytes())
        .collect();
    for i in [0u32, 1, 2] {
        bin.extend_from_slice(&i.to_le_bytes());
    }
    let json = r#"{"asset":{"version":"2.0"},"scene":0,"scenes":[{"nodes":[0,1]}],
        "nodes":[{"name":"body","mesh":0},{"name":"hat","mesh":1,"translation":[0.0,2.0,0.0]}],
        "meshes":[{"name":"m0","primitives":[{"attributes":{"POSITION":0},"indices":1,"material":0}]},
            {"name":"m1","primitives":[{"attributes":{"POSITION":0},"indices":1,"material":1}]}],
        "materials":[{"name":"paint","pbrMetallicRoughness":{"baseColorFactor":[1.0,0.0,0.0,1.0]}},{"name":"trim"}],
        "accessors":[
            {"bufferView":0,"componentType":5126,"count":3,"type":"VEC3","min":[0.0,0.0,0.0],"max":[1.0,1.0,0.0]},
            {"bufferView":1,"componentType":5125,"count":3,"type":"SCALAR"}],
        "bufferViews":[{"buffer":0,"byteOffset":0,"byteLength":36},{"buffer":0,"byteOffset":36,"byteLength":12}],
        "buffers":[{"byteLength":48}]}"#;
    let mut json: Value = serde_json::from_str(json).expect("fixture JSON");
    if remove_material {
        json["materials"].as_array_mut().expect("materials").pop();
        json["meshes"][1]["primitives"][0]["material"] = json!(0);
    }
    pack_review_glb(&json.to_string(), &bin)
}

fn pack_review_glb(json: &str, bin: &[u8]) -> Vec<u8> {
    let mut json = json.as_bytes().to_vec();
    while !json.len().is_multiple_of(4) {
        json.push(b' ');
    }
    let mut glb = Vec::new();
    glb.extend_from_slice(b"glTF");
    glb.extend_from_slice(&2u32.to_le_bytes());
    glb.extend_from_slice(&((12 + 8 + json.len() + 8 + bin.len()) as u32).to_le_bytes());
    glb.extend_from_slice(&(json.len() as u32).to_le_bytes());
    glb.extend_from_slice(b"JSON");
    glb.extend_from_slice(&json);
    glb.extend_from_slice(&(bin.len() as u32).to_le_bytes());
    glb.extend_from_slice(b"BIN\0");
    glb.extend_from_slice(bin);
    glb
}
