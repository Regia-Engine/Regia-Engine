// SPDX-License-Identifier: MPL-2.0
//! The Inspector header's agent surface through the dispatcher (ADR-12781):
//! `editor.inspector_rename`, `editor.inspector_sections`, `editor.inspector_reveal`, and the
//! `field` key of `editor.config_warnings` feeding `editor.inspector_reveal`.

use regia_agent::protocol::{Request, RpcError};
use regia_agent::server::Inbound;
use regia_app::prelude::*;
use regia_editor::agent_ext;
use regia_editor::command::UndoStack;
use regia_editor::editor_prefs::EditorConfigPaths;
use regia_editor::inspector::reveal::InspectorReveal;
use regia_editor::inspector::sections::SECTIONS_FILE;
use regia_editor::selection::{SelectMode, Selection};
use regia_render::PointLight;
use regia_scene::prelude::{Name, Transform};
use serde_json::{Value, json};

struct Rig {
    app: App,
    inbox: crossbeam_channel::Sender<Inbound>,
    next: u64,
}

impl Rig {
    fn new(config: &std::path::Path) -> Self {
        let project = regia_test_utils::unique_temp_dir("inspector-header-agent");
        std::fs::create_dir_all(&project).expect("project");
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        app.add_plugins(regia_scene::ScenePlugin);
        app.register_type::<PointLight>();
        app.init_resource::<UndoStack>();
        app.insert_resource(EditorConfigPaths::at(config));
        app.insert_resource(regia_agent::AgentSettings {
            project_dir: Some(project),
        });
        app.add_plugins(regia_agent::AgentPlugin);
        agent_ext::install(app.world_mut());
        app.finish_plugins();
        app.update();
        let (inbox, requests) = crossbeam_channel::unbounded::<Inbound>();
        app.world_mut().insert_resource(regia_agent::AgentInbox(requests));
        let mut permissions = regia_agent::AgentPermissions::default();
        permissions.config.rate_limit_per_second = 10_000;
        app.world_mut().insert_resource(permissions);
        Self { app, inbox, next: 0 }
    }

    fn send(&mut self, method: &str, params: Value) -> Result<Value, RpcError> {
        self.next += 1;
        let (reply, answer) = crossbeam_channel::bounded(1);
        self.inbox
            .send(Inbound {
                request: Request {
                    jsonrpc: "2.0".into(),
                    id: Some(json!(self.next)),
                    method: method.into(),
                    params,
                },
                reply,
            })
            .expect("inbox");
        self.app.update();
        let response = answer.try_recv().expect("response within one frame");
        match response.error {
            Some(error) => Err(error),
            None => Ok(response.result.expect("result")),
        }
    }

    fn call(&mut self, method: &str, params: Value) -> Value {
        self.send(method, params)
            .unwrap_or_else(|err| panic!("{method}: {err:?}"))
    }

    /// The `reason` of a refused call.
    fn refused(&mut self, method: &str, params: Value) -> String {
        let err = self
            .send(method, params)
            .err()
            .unwrap_or_else(|| panic!("{method} should be refused"));
        err.data
            .as_ref()
            .and_then(|d| d.get("reason"))
            .and_then(Value::as_str)
            .unwrap_or_else(|| panic!("{method}: no reason in {err:?}"))
            .to_owned()
    }
}

fn lamp(world: &mut World, name: &str, intensity: f32) -> Entity {
    world
        .spawn((
            Name::new(name),
            Transform::default(),
            PointLight {
                intensity,
                ..PointLight::default()
            },
        ))
        .id()
}

fn select(world: &mut World, entity: Entity) {
    let mut selection = Selection::default();
    selection.select(entity, SelectMode::Replace);
    world.insert_resource(selection);
}

fn undo_depth(rig: &Rig) -> usize {
    rig.app.world().resource::<UndoStack>().undo_depth()
}

#[test]
fn inspector_rename_dispatch_renames_with_undo_and_refuses_with_reasons() {
    let config = regia_test_utils::unique_temp_dir("inspector-header-agent-rename");
    let mut rig = Rig::new(&config);
    let lamp_a = lamp(rig.app.world_mut(), "Lamp", 10.0);
    let other = lamp(rig.app.world_mut(), "Other", 10.0);

    assert_eq!(
        rig.refused("editor.inspector_rename", json!({ "name": "X" })),
        "nothing_selected"
    );
    select(rig.app.world_mut(), lamp_a);
    let depth = undo_depth(&rig);
    let reply = rig.call("editor.inspector_rename", json!({ "name": "Porch" }));
    assert_eq!(reply["entity"], lamp_a.to_bits());
    assert_eq!(reply["name"], "Porch");
    assert_eq!(reply["changed"], true);
    assert_eq!(undo_depth(&rig), depth + 1, "one undo step");
    let same = rig.call("editor.inspector_rename", json!({ "name": "Porch" }));
    assert_eq!(same["changed"], false);
    assert_eq!(undo_depth(&rig), depth + 1, "an unchanged name pushes nothing");

    assert_eq!(
        rig.refused("editor.inspector_rename", json!({ "name": "  " })),
        "rename_empty"
    );
    assert_eq!(rig.refused("editor.inspector_rename", json!({})), "name_required");
    // The rule holds among marked entities: both carry the marker.
    for entity in [lamp_a, other] {
        rig.app
            .world_mut()
            .entity_mut(entity)
            .insert(regia_scene::unique_name::UniqueName);
    }
    assert_eq!(
        rig.refused("editor.inspector_rename", json!({ "name": "Other" })),
        "unique_name_taken"
    );
    assert_eq!(
        rig.refused(
            "editor.inspector_rename",
            json!({ "name": "X", "entity": 999_999_u64 })
        ),
        "entity_gone"
    );
    assert_eq!(
        rig.refused("editor.inspector_rename", json!({ "name": "X", "entity": "one" })),
        "entity_required"
    );
    assert_eq!(undo_depth(&rig), depth + 1, "refusals push nothing");
    rig.app
        .world_mut()
        .resource_scope(|world, mut stack: Mut<UndoStack>| assert!(stack.undo(world)));
    assert_eq!(
        rig.app.world().get::<Name>(lamp_a).map(|n| n.as_str().to_owned()),
        Some("Lamp".to_owned())
    );
    let _ = std::fs::remove_dir_all(&config);
}

#[test]
fn inspector_sections_dispatch_sets_reads_and_saves_the_state() {
    let config = regia_test_utils::unique_temp_dir("inspector-header-agent-sections");
    let mut rig = Rig::new(&config);
    let bright = lamp(
        rig.app.world_mut(),
        "Bright",
        PointLight::default().intensity + 50.0,
    );
    select(rig.app.world_mut(), bright);

    let read = rig.call("editor.inspector_sections", json!({}));
    assert_eq!(read["mode"], "read");
    assert_eq!(read["changed"], 0);
    assert_eq!(read["saved"], false);
    let light = read["sections"]
        .as_array()
        .expect("sections")
        .iter()
        .find(|s| s["type"].as_str().is_some_and(|t| t.ends_with("PointLight")) && s["category"].is_null())
        .cloned()
        .unwrap_or_else(|| panic!("{read}"));
    assert_eq!(light["modified"], true, "{read}");
    assert_eq!(light["open"], false);

    let expand = rig.call("editor.inspector_sections", json!({ "mode": "expand" }));
    assert!(expand["changed"].as_u64().unwrap_or(0) > 0, "{expand}");
    assert_eq!(expand["saved"], true);
    assert!(
        expand["sections"]
            .as_array()
            .expect("sections")
            .iter()
            .all(|s| s["open"] == true),
        "{expand}"
    );
    let collapse = rig.call(
        "editor.inspector_sections",
        json!({ "mode": "collapse", "entity": bright.to_bits() }),
    );
    assert!(
        collapse["sections"]
            .as_array()
            .expect("sections")
            .iter()
            .all(|s| s["open"] == false),
        "{collapse}"
    );
    let modified = rig.call("editor.inspector_sections", json!({ "mode": "modified" }));
    for section in modified["sections"].as_array().expect("sections") {
        assert_eq!(section["open"], section["modified"], "{modified}");
    }
    let again = rig.call("editor.inspector_sections", json!({ "mode": "modified" }));
    assert_eq!(again["changed"], 0, "idempotent");
    assert_eq!(again["saved"], false);
    assert!(
        config.join(SECTIONS_FILE).is_file(),
        "kept in the user config directory"
    );
    assert_eq!(undo_depth(&rig), 0, "view state stays off the undo stack");

    assert_eq!(
        rig.refused("editor.inspector_sections", json!({ "mode": "sideways" })),
        "mode_unknown"
    );
    assert_eq!(
        rig.refused("editor.inspector_sections", json!({ "entity": 999_999_u64 })),
        "entity_gone"
    );
    let _ = std::fs::remove_dir_all(&config);
}

#[test]
fn config_warning_field_feeds_inspector_reveal() {
    let config = regia_test_utils::unique_temp_dir("inspector-header-agent-reveal");
    let mut rig = Rig::new(&config);
    let dark = lamp(rig.app.world_mut(), "Dark", 0.0);
    let bright = lamp(rig.app.world_mut(), "Bright", 10.0);
    select(rig.app.world_mut(), bright);

    let warnings = rig.call("editor.config_warnings", json!({ "entity": dark.to_bits() }));
    let warning = &warnings["entities"][0]["warnings"][0];
    assert_eq!(warning["code"], "light_zero_intensity", "{warnings}");
    let field = &warning["field"];
    assert_eq!(field["path"], "intensity", "{warnings}");
    assert!(field["type"].as_str().is_some_and(|t| t.ends_with("PointLight")));

    let revealed = rig.call(
        "editor.inspector_reveal",
        json!({ "entity": dark.to_bits(), "type": field["type"], "path": field["path"] }),
    );
    assert_eq!(revealed["entity"], dark.to_bits());
    assert_eq!(revealed["path"], "intensity");
    assert_eq!(revealed["type"], field["type"]);
    let world = rig.app.world();
    assert_eq!(
        world.resource::<Selection>().primary(),
        Some(dark),
        "the entity is selected"
    );
    let reveal = world.resource::<InspectorReveal>();
    assert_eq!(reveal.entity, dark);
    assert_eq!(reveal.path, "intensity");
    assert_eq!(undo_depth(&rig), 0, "view state stays off the undo stack");

    // Default entity: the one the Inspector shows (now `dark`).
    let short = rig.call(
        "editor.inspector_reveal",
        json!({ "type": "PointLight", "path": "radius" }),
    );
    assert_eq!(short["entity"], dark.to_bits());

    for (params, reason) in [
        (json!({ "path": "intensity" }), "type_required"),
        (json!({ "type": "PointLight" }), "path_required"),
        (json!({ "type": "PointLight", "path": "" }), "path_required"),
        (json!({ "type": "NoSuchType", "path": "x" }), "type_unknown"),
        (json!({ "type": "PointLight", "path": "nope" }), "path_unknown"),
        (
            json!({ "type": "PointLight", "path": "intensity", "entity": 999_999_u64 }),
            "entity_gone",
        ),
    ] {
        assert_eq!(
            rig.refused("editor.inspector_reveal", params.clone()),
            reason,
            "{params}"
        );
    }
    let _ = std::fs::remove_dir_all(&config);
}
