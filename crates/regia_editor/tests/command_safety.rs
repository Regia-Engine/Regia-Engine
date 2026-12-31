// SPDX-License-Identifier: MPL-2.0
//! The editor's command safety rules (ADR-16776, `book/agents/command-safety.md`), driven through
//! the real agent dispatcher and the command palette: a panic changes nothing, a read-only
//! project refuses writes before any change, a multi-object write is all or nothing, pasting by
//! category touches only that category, undo goes to the focused document, and typing that is
//! still pending becomes its own undo step before the next command.

use std::path::Path;

use crossbeam_channel::Sender;
use regia_agent::protocol::{Request, RpcError};
use regia_agent::schema::{MethodSchema, Permission};
use regia_agent::server::Inbound;
use regia_app::prelude::*;
use regia_editor::command::{CommandGroup, EditorCommand, UndoStack};
use regia_editor::editor_keymap::FocusedPanel;
use regia_editor::level_io;
use regia_editor::selection::Selection;
use regia_editor::shell::Panel;
use regia_scene::prelude::{Name, Transform, snapshot_scene};
use regia_scene::spawn::SnapshotFilter;
use serde_json::{Value, json};

/// A project component: pasted with the gameplay category.
#[derive(Component, Reflect, Clone, Debug, Default, PartialEq)]
#[reflect(Component, Default)]
struct SafetyTag {
    value: f32,
}

/// A component with a list, so that a path into it can exist on one entity and not on another.
#[derive(Component, Reflect, Clone, Debug, Default, PartialEq)]
#[reflect(Component, Default)]
struct SafetyList {
    items: Vec<f32>,
}

struct Agent {
    app: App,
    inbox: Sender<Inbound>,
    next_id: u64,
}

impl Agent {
    fn new(project: &Path) -> Self {
        std::fs::create_dir_all(project.join("assets")).expect("assets dir");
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
        app.register_type::<SafetyTag>().register_type::<SafetyList>();
        let open = level_io::new_level(app.world_mut());
        app.world_mut().insert_resource(open);
        regia_editor::agent_ext::install(app.world_mut());
        {
            let world = app.world_mut();
            let mut extension = world.resource_mut::<regia_agent::extension::AgentExtension>();
            for (name, handler) in [
                ("editor.test_edit_then_panic", edit_then_panic as Handler),
                ("editor.test_edit_then_fail", edit_then_fail as Handler),
                ("editor.test_push_bad_undo", push_bad_undo as Handler),
            ] {
                extension.register(
                    MethodSchema {
                        name,
                        tool: "",
                        description: "A test edit.",
                        params: &[],
                        result: "{}",
                        mutating: true,
                        permission: Permission::EditScene,
                    },
                    handler,
                );
            }
        }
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

    fn world(&mut self) -> &mut World {
        self.app.world_mut()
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

    fn spawn(&mut self, name: &str) -> u64 {
        self.call("editor.spawn", json!({ "name": name }))["entity"]
            .as_u64()
            .expect("an entity id")
    }

    fn scene(&mut self) -> String {
        let filter = SnapshotFilter {
            level: None,
            resources: vec!["regia_scene::level::LevelSettings".to_string()],
        };
        let mut file = snapshot_scene(self.world(), &filter).expect("snapshot");
        file.entities.sort_by_key(|entity| entity.guid);
        file.to_ron_string().expect("ron")
    }

    /// The undo side, next to undo first.
    fn steps(&mut self) -> Vec<String> {
        self.world().resource::<UndoStack>().undo_descriptions()
    }

    fn redo_steps(&mut self) -> Vec<String> {
        self.world().resource::<UndoStack>().redo_descriptions()
    }

    fn palette(&mut self, id: &str) -> String {
        regia_editor::command_palette::run(self.world(), id).expect("a palette command")
    }

    fn focus(&mut self, panel: Panel) {
        self.world().insert_resource(FocusedPanel(Some(panel)));
    }

    fn tree_nodes(&mut self) -> usize {
        self.world()
            .resource::<regia_editor::bt_editor::BtEditor>()
            .doc
            .nodes
            .len()
    }

    fn add_tree_node(&mut self) {
        self.call("editor.bt_open", json!({ "create": true }));
        self.call(
            "editor.bt_edit",
            json!({ "label": "add node", "ops": [{ "op": "add_node", "kind": "selector" }] }),
        );
    }
}

type Handler = fn(&mut World, &Value) -> Result<Value, RpcError>;

fn reason(err: &RpcError) -> String {
    err.data
        .as_ref()
        .and_then(|data| data.get("reason"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

fn entity(bits: u64) -> regia_ecs::ecs::entity::Entity {
    regia_ecs::ecs::entity::Entity::from_bits(bits)
}

/// Renames the entities called `before`.
struct Rename {
    before: String,
    after: String,
    panic_on_revert: bool,
}

impl Rename {
    fn set(world: &mut World, from: &str, to: &str) {
        let mut names = world.query::<&mut Name>();
        for mut name in names.iter_mut(world) {
            if name.as_str() == from {
                *name = Name::new(to.to_owned());
            }
        }
    }
}

impl EditorCommand for Rename {
    fn apply(&mut self, world: &mut World) {
        Self::set(world, &self.before, &self.after);
    }
    fn revert(&mut self, world: &mut World) {
        assert!(!self.panic_on_revert, "revert failed on purpose");
        Self::set(world, &self.after, &self.before);
    }
    fn merge(&mut self, _next: &dyn EditorCommand) -> bool {
        false
    }
    fn description(&self) -> String {
        format!("Rename {}", self.before)
    }
}

fn push_rename(world: &mut World, panic_on_revert: bool) {
    let mut group = CommandGroup::new("Test edit");
    group.push(Box::new(Rename {
        before: "Crate".into(),
        after: "Changed".into(),
        panic_on_revert,
    }));
    group.apply(world);
    world.resource_mut::<UndoStack>().push(Box::new(group));
}

fn edit_then_panic(world: &mut World, _params: &Value) -> Result<Value, RpcError> {
    push_rename(world, false);
    panic!("the bookkeeping failed on purpose");
}

fn edit_then_fail(world: &mut World, _params: &Value) -> Result<Value, RpcError> {
    push_rename(world, false);
    Err(RpcError::new(
        regia_agent::protocol::INVALID_PARAMS,
        "F0002",
        "the check after the edit failed",
        "nothing",
    ))
}

fn push_bad_undo(world: &mut World, _params: &Value) -> Result<Value, RpcError> {
    push_rename(world, true);
    Ok(json!({}))
}

fn open_read_only(agent: &mut Agent, project: &Path) -> regia_editor::guarded_save::ProjectSession {
    std::fs::write(project.join("Regia.toml"), "[project]\nname = \"Safety\"\n").expect("manifest");
    let writer = regia_editor::guarded_save::ProjectSession::open(project).expect("writer");
    assert!(!writer.read_only());
    let reader = regia_editor::guarded_save::ProjectSession::open(project).expect("reader");
    assert!(reader.read_only(), "the second session only reads");
    agent.world().insert_resource(reader);
    writer
}

#[test]
fn a_panic_after_an_edit_is_an_error_and_leaves_the_document_as_it_was() {
    let project = regia_test_utils::unique_temp_dir("command-safety-panic");
    let mut agent = Agent::new(&project);
    agent.spawn("Crate");
    agent.spawn("Barrel");
    agent.call("editor.undo", json!({}));
    let before = (agent.scene(), agent.steps(), agent.redo_steps());
    let err = agent
        .try_call("editor.test_edit_then_panic", json!({}))
        .expect_err("the panic is an error reply");
    assert_eq!(reason(&err), "command_panicked", "{err:?}");
    assert_eq!(
        (agent.scene(), agent.steps(), agent.redo_steps()),
        before,
        "the document and its history, the redo branch included, are as before"
    );
    agent.call("editor.redo", json!({}));
    assert_eq!(agent.steps().len(), 2, "the history still works");
}

#[test]
fn an_edit_whose_later_check_fails_leaves_the_document_as_it_was() {
    let project = regia_test_utils::unique_temp_dir("command-safety-check");
    let mut agent = Agent::new(&project);
    agent.spawn("Crate");
    let before = (agent.scene(), agent.steps());
    agent
        .try_call("editor.test_edit_then_fail", json!({}))
        .expect_err("refused");
    assert_eq!((agent.scene(), agent.steps()), before);
}

#[test]
fn a_panicking_undo_keeps_its_entry_and_the_document() {
    let project = regia_test_utils::unique_temp_dir("command-safety-undo");
    let mut agent = Agent::new(&project);
    agent.spawn("Crate");
    agent.call("editor.test_push_bad_undo", json!({}));
    let before = (agent.scene(), agent.steps());
    let reply = agent.call("editor.undo", json!({}));
    assert_eq!(reply["undone"], false, "{reply}");
    assert_eq!(reply["refused"], "step_failed", "{reply}");
    assert!(
        reply["error"]
            .as_str()
            .is_some_and(|error| error.contains("revert failed on purpose")),
        "{reply}"
    );
    assert_eq!((agent.scene(), agent.steps()), before);
    let line = agent.palette("edit.undo");
    assert!(!line.starts_with("Undid"), "{line}");
    assert_eq!((agent.scene(), agent.steps()), before);
}

#[test]
fn a_read_only_project_refuses_write_commands_before_any_change() {
    let project = regia_test_utils::unique_temp_dir("command-safety-read-only");
    let mut agent = Agent::new(&project);
    let bits = agent.spawn("Crate");
    agent
        .world()
        .resource_mut::<Selection>()
        .select_only(&[entity(bits)]);
    let before = (agent.scene(), agent.steps());
    let _writer = open_read_only(&mut agent, &project);
    for id in [
        "outliner.duplicate",
        "outliner.delete",
        "outliner.group",
        "edit.undo",
        "transform.reset_position",
    ] {
        let line = agent.palette(id);
        assert_eq!((agent.scene(), agent.steps()), before, "{id}: {line}");
        assert!(line.contains("read-only"), "{id}: {line}");
    }
    let err = agent
        .try_call("editor.spawn", json!({ "name": "Refused" }))
        .expect_err("refused");
    assert_eq!(reason(&err), "project_read_only", "{err:?}");
    assert_eq!((agent.scene(), agent.steps()), before);
    // Reading and view commands still run.
    let line = agent.palette("view.frame_selection");
    assert!(!line.contains("read-only"), "{line}");
}

#[test]
fn a_multi_object_paste_that_one_object_refuses_changes_none() {
    use regia_editor::inspector::clipboard::{FieldRequest, copy_property, run_multi_requests};
    let project = regia_test_utils::unique_temp_dir("command-safety-multi");
    let mut agent = Agent::new(&project);
    let ids: Vec<u64> = ["A", "B", "C"].iter().map(|name| agent.spawn(name)).collect();
    for (&id, items) in ids.iter().zip([json!([5.0]), json!([1.0]), json!([])]) {
        agent.call(
            "editor.add_component",
            json!({ "entity": id, "component": "SafetyList", "value": { "items": items } }),
        );
    }
    let entities: Vec<_> = ids.iter().map(|&bits| entity(bits)).collect();
    copy_property(agent.world(), entities[0], "SafetyList", "items[0]").expect("copied");
    let before = (agent.scene(), agent.steps());
    run_multi_requests(
        &egui::Context::default(),
        agent.world(),
        &entities[1..],
        "SafetyList",
        vec![FieldRequest::Paste("items[0]".into())],
    );
    assert_eq!(
        (agent.scene(), agent.steps()),
        before,
        "C has no items[0], so B keeps its value"
    );
}

#[test]
fn paste_by_category_changes_only_that_category_in_one_step() {
    let project = regia_test_utils::unique_temp_dir("command-safety-paste");
    let mut agent = Agent::new(&project);
    let source = agent.spawn("Source");
    let targets = [agent.spawn("One"), agent.spawn("Two")];
    agent.call(
        "editor.set_transform",
        json!({ "entity": source, "translation": [4.0, 5.0, 6.0] }),
    );
    for (id, value) in [(source, 1.0), (targets[0], 2.0), (targets[1], 3.0)] {
        agent.call(
            "editor.add_component",
            json!({ "entity": id, "component": "SafetyTag", "value": { "value": value } }),
        );
    }
    let before = agent.scene();
    let depth = agent.steps().len();
    agent.call("editor.copy_attributes", json!({ "entity": source }));
    assert_eq!(agent.scene(), before, "copying changes nothing");
    let out = agent.call(
        "editor.paste_attributes",
        json!({ "entities": targets, "categories": ["transform"] }),
    );
    assert_eq!(out["entities"], 2, "{out}");
    for (bits, tag) in targets.iter().zip([2.0, 3.0]) {
        let target = entity(*bits);
        let world = agent.world();
        let at = world.get::<Transform>(target).expect("transform").translation;
        assert_eq!(at.to_array(), [4.0, 5.0, 6.0]);
        assert_eq!(world.get::<SafetyTag>(target).expect("tag").value, tag);
        assert_ne!(world.get::<Name>(target).expect("name").as_str(), "Source");
    }
    assert_eq!(agent.steps().len(), depth + 1, "one undo step");
    agent.call("editor.undo", json!({}));
    assert_eq!(agent.scene(), before);
}

#[test]
fn undo_with_a_graph_editor_focused_steps_the_graph_not_the_scene() {
    let project = regia_test_utils::unique_temp_dir("command-safety-scope");
    let mut agent = Agent::new(&project);
    agent.add_tree_node();
    agent.spawn("Crate");
    let scene = agent.scene();
    assert_eq!(agent.tree_nodes(), 1);

    agent.focus(Panel::BehaviorTree);
    let line = agent.palette("edit.undo");
    assert_eq!(agent.tree_nodes(), 0, "the tree edit is undone: {line}");
    assert_eq!(agent.scene(), scene, "the newer scene edit stays");
    // The tree has nothing left: the scene is not touched instead.
    let line = agent.palette("edit.undo");
    assert_eq!(agent.scene(), scene, "{line}");
    let line = agent.palette("edit.redo");
    assert_eq!(agent.tree_nodes(), 1, "{line}");
    assert_eq!(agent.scene(), scene);

    // Everywhere else the whole history is stepped, newest first.
    agent.focus(Panel::Viewport);
    agent.palette("edit.undo");
    agent.palette("edit.undo");
    assert_eq!(agent.tree_nodes(), 0);
    assert_ne!(agent.scene(), scene);
}

#[test]
fn typing_then_a_command_gives_two_steps_in_order() {
    use regia_editor::inspector::rename::{InspectorRenameFocus, name_field};
    let project = regia_test_utils::unique_temp_dir("command-safety-typing");
    let mut agent = Agent::new(&project);
    let bits = agent.spawn("Crate");
    let target = entity(bits);
    agent.world().resource_mut::<Selection>().select_only(&[target]);
    let depth = agent.steps().len();
    let ctx = egui::Context::default();
    let frame = |agent: &mut Agent, events: Vec<egui::Event>| {
        let raw = egui::RawInput {
            events,
            ..Default::default()
        };
        let mut output = ctx.run_ui(raw, |ui| name_field(ui, agent.world(), target, false));
        output.textures_delta.clear();
    };
    agent.world().insert_resource(InspectorRenameFocus);
    frame(&mut agent, vec![]);
    frame(&mut agent, vec![egui::Event::Text("Typed".into())]);
    assert_eq!(agent.steps().len(), depth, "the text is still pending");

    agent.palette("outliner.duplicate");
    let steps = agent.steps();
    assert_eq!(steps.len(), depth + 2, "two steps: {steps:?}");
    assert!(
        steps[0].contains("Duplicate"),
        "the command is the newest: {steps:?}"
    );
    assert_eq!(agent.world().get::<Name>(target).expect("name").as_str(), "Typed");
    // Leaving the field does not commit the same text again.
    frame(&mut agent, vec![]);
    ctx.memory_mut(|m| m.stop_text_input());
    frame(&mut agent, vec![]);
    frame(&mut agent, vec![]);
    assert_eq!(agent.steps().len(), depth + 2);

    agent.call("editor.undo", json!({}));
    assert_eq!(
        agent.world().get::<Name>(target).expect("name").as_str(),
        "Typed",
        "the first undo removes the copy only"
    );
    agent.call("editor.undo", json!({}));
    assert_eq!(agent.world().get::<Name>(target).expect("name").as_str(), "Crate");
}
