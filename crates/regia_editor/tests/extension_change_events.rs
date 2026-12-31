// SPDX-License-Identifier: MPL-2.0
//! Change events of the editor extension API (ADR-16856): a drag is one event after it settles,
//! and an edit an extension makes goes to everyone but that extension. Two linked test extensions
//! in a headless editor; no window, no GPU.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};
use std::sync::Arc;

use regia_agent::extension::AgentExtension;
use regia_app::prelude::*;
use regia_core::math::Vec3;
use regia_editor::command::{self, SetTransform, UndoStack};
use regia_editor::extension::events::{EditorEventRecord, EventHandlerDesc};
use regia_editor::extension::ui_kit::{self, ConfirmRequest};
use regia_editor::extension::{ActionDesc, EditorExtensionPlugin, ToolExtensionContext};
use regia_framework::extension::discover::MANIFEST_FILE;
use regia_framework::extension::{
    ExtensionContext, ExtensionError, ExtensionRegistry, ExtensionState, RegiaExtension,
};
use regia_scene::prelude::Transform;
use serde_json::{Value, json};

const CHANGED: &str = "properties_changed";
/// Its actions edit the level.
const MOVER: &str = "mover";
/// Only listens, and answers an edit of the mover with one of its own when [`Answering`] exists.
const WATCHER: &str = "watcher";

/// What the handlers were told of edits, `(handler's extension, event data)`.
#[derive(Resource, Debug, Clone, Default)]
struct Told(Vec<(&'static str, Value)>);

/// The entity the extensions edit.
#[derive(Resource, Clone, Copy)]
struct Target(Entity);

#[derive(Resource)]
struct Answering;

struct Kit(&'static str);

/// One edit of the target as the gizmo makes it: written, then recorded.
fn move_target(world: &mut World, x: f32) {
    let entity = world.resource::<Target>().0;
    let mut edit = SetTransform::capture(world, entity, Transform::from_translation(Vec3::new(x, 0.0, 0.0)));
    command::EditorCommand::apply(&mut edit, world);
    world.resource_mut::<UndoStack>().push(Box::new(edit));
}

impl RegiaExtension for Kit {
    fn id(&self) -> &str {
        self.0
    }

    fn build(&self, cx: &mut ExtensionContext<'_>) -> Result<(), ExtensionError> {
        let id = self.0;
        let mut editor = ToolExtensionContext::new(cx)?;
        editor.register_event_handler(EventHandlerDesc::new(
            format!("{id}.log"),
            Arc::new(
                move |world: &mut World, record: &EditorEventRecord| -> Result<(), String> {
                    if record.event.kind().name() != CHANGED {
                        return Ok(());
                    }
                    let data = record.event.data();
                    let answer =
                        id == WATCHER && data["extension"] == MOVER && world.contains_resource::<Answering>();
                    world.get_resource_or_init::<Told>().0.push((id, data));
                    if answer {
                        move_target(world, 100.0);
                    }
                    Ok(())
                },
            ),
        ))?;
        editor.register_editor_action(ActionDesc::new(
            format!("{id}.move"),
            "Move",
            Arc::new(|world: &mut World| -> Result<String, String> {
                move_target(world, 7.0);
                Ok("moved".into())
            }),
        ))?;
        editor.register_editor_action(ActionDesc::new(
            format!("{id}.ask"),
            "Ask, then move",
            Arc::new(move |world: &mut World| -> Result<String, String> {
                ui_kit::confirm(
                    world,
                    ConfirmRequest::yes_no(format!("{id}.sure"), "Move", "Move it?", true),
                    |world: &mut World, _: &str| move_target(world, 9.0),
                )
                .map_err(|error| error.to_string())?;
                Ok("asked".into())
            }),
        ))?;
        Ok(())
    }
}

struct Project(PathBuf);

impl Drop for Project {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().expect("parent")).expect("dirs");
    std::fs::write(path, text).expect("write");
}

fn project(tag: &str) -> Project {
    let dir = regia_test_utils::unique_temp_dir(tag);
    write(
        &dir.join("Regia.toml"),
        "[project]\nname = \"kit\"\n\n[extensions]\nenabled = [\"mover\", \"watcher\"]\n\n[extensions.grants]\nmover = [\"editor_panel\"]\nwatcher = [\"editor_panel\"]\n",
    );
    for id in [MOVER, WATCHER] {
        write(
            &dir.join("extensions").join(id).join(MANIFEST_FILE),
            &format!(
                "format_version = 1\nid = \"{id}\"\nname = \"{id}\"\nversion = \"0.1.0\"\ncapabilities = [\"editor_panel\"]\n\n[[code]]\ncrate = \"regia_ext_{id}\"\naudience = [\"editor\"]\n"
            ),
        );
    }
    Project(dir)
}

/// A headless edit world with both extensions active, a target entity and no event waiting.
fn editor(project: &Project) -> App {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins);
    app.add_plugins(EditorExtensionPlugin {
        project: Some(project.0.clone()),
        target_dir: Some(project.0.join("no-target")),
        engine_dir: None,
        linked: vec![Arc::new(Kit(MOVER)), Arc::new(Kit(WATCHER))],
    });
    let world = app.world_mut();
    world.init_resource::<regia_editor::anim::AnimEditor>();
    world.init_resource::<UndoStack>();
    world.init_resource::<regia_editor::selection::Selection>();
    world.init_resource::<Told>();
    regia_editor::agent_ext::install(world);
    world.insert_resource(regia_editor::agent_ext::EditorProject {
        root: Some(project.0.clone()),
    });
    let target = world.spawn(Transform::IDENTITY).id();
    world.insert_resource(Target(target));
    app.update();
    for id in [MOVER, WATCHER] {
        assert_eq!(
            app.world().resource::<ExtensionRegistry>().state(id),
            Some(ExtensionState::Active),
            "{}",
            app.world().resource::<ExtensionRegistry>().list_json(None)
        );
    }
    app
}

fn call(app: &mut App, method: &str, params: Value) -> Value {
    let extension = app.world().resource::<AgentExtension>().clone();
    let (_, handler) = extension
        .method(method)
        .unwrap_or_else(|| panic!("{method} is not registered"));
    handler(app.world_mut(), &params).unwrap_or_else(|error| panic!("{method}: {error:?}"))
}

/// Takes what the handlers were told since the last call.
fn told(app: &mut App) -> Vec<(&'static str, Value)> {
    std::mem::take(&mut app.world_mut().resource_mut::<Told>().0)
}

/// Which extensions were told, and of whose edit.
fn who(told: &[(&'static str, Value)]) -> Vec<(&'static str, Option<String>)> {
    told.iter()
        .map(|(id, data)| (*id, data["extension"].as_str().map(str::to_owned)))
        .collect()
}

/// The change events an agent subscription holds.
fn polled(app: &mut App, subscription: &Value) -> Vec<Value> {
    call(app, "editor.events_poll", json!({ "subscription": subscription }))["events"]
        .as_array()
        .expect("events")
        .iter()
        .filter(|event| event["kind"] == CHANGED)
        .map(|event| event["data"].clone())
        .collect()
}

#[test]
fn a_60_frame_drag_sends_one_change_event_at_the_end() {
    let p = project("change-events-drag");
    let mut app = editor(&p);
    let subscription = call(&mut app, "editor.events_subscribe", json!({}))["subscription"].clone();
    let target = app.world().resource::<Target>().0;

    command::set_pointer_held(app.world_mut(), true);
    for frame in 1..=60_u8 {
        move_target(app.world_mut(), f32::from(frame));
        app.update();
        assert!(
            told(&mut app).is_empty(),
            "frame {frame}: the drag has not settled"
        );
    }
    assert!(
        polled(&mut app, &subscription).is_empty(),
        "nor is an agent told during it"
    );
    command::set_pointer_held(app.world_mut(), false);
    app.update();

    let events = told(&mut app);
    assert_eq!(
        who(&events),
        [(MOVER, None), (WATCHER, None)],
        "one event for each handler: {events:?}"
    );
    assert_eq!(
        events[0].1,
        json!({
            "extension": null,
            "edits": [{
                "document": "level",
                "entity": target.to_bits(),
                "guid": null,
                "asset": null,
                "property": "Transform",
            }],
            "truncated": false,
        })
    );
    assert_eq!(polled(&mut app, &subscription), [events[0].1.clone()]);
    for _ in 0..3 {
        app.update();
    }
    assert!(told(&mut app).is_empty(), "nothing changed since");
    assert!(polled(&mut app, &subscription).is_empty());
}

#[test]
fn an_edit_made_by_an_extension_is_not_delivered_back_to_it() {
    let p = project("change-events-own");
    let mut app = editor(&p);
    let subscription = call(&mut app, "editor.events_subscribe", json!({}))["subscription"].clone();

    // An action of the mover.
    call(&mut app, "editor.extension_action", json!({ "id": "mover.move" }));
    app.update();
    let events = told(&mut app);
    assert_eq!(who(&events), [(WATCHER, Some(MOVER.to_owned()))], "{events:?}");
    let agent = polled(&mut app, &subscription);
    assert_eq!(agent.len(), 1, "an agent subscription gets every edit: {agent:?}");
    assert_eq!(agent[0]["extension"], MOVER);

    // The user undoes it: that is the user's edit, and the mover has to know.
    assert!(command::undo_world(app.world_mut()));
    app.update();
    assert_eq!(who(&told(&mut app)), [(MOVER, None), (WATCHER, None)]);

    // The answer to a dialog the mover opened is the mover's code too.
    app.world_mut()
        .insert_resource(regia_editor::headless::HeadlessEditor::default());
    call(&mut app, "editor.extension_action", json!({ "id": "mover.ask" }));
    for _ in 0..3 {
        app.update();
    }
    let x = app
        .world()
        .get::<Transform>(app.world().resource::<Target>().0)
        .expect("target")
        .translation
        .x;
    assert_eq!(x, 9.0, "a headless editor answers the box with its default");
    assert_eq!(who(&told(&mut app)), [(WATCHER, Some(MOVER.to_owned()))]);
}

#[test]
fn an_edit_made_by_a_handler_reaches_the_others_and_not_its_own_extension() {
    let p = project("change-events-answer");
    let mut app = editor(&p);
    app.world_mut().insert_resource(Answering);
    call(&mut app, "editor.extension_action", json!({ "id": "mover.move" }));
    for _ in 0..4 {
        app.update();
    }
    // The watcher hears of the mover's edit and answers; the mover hears of the answer, and the
    // watcher does not hear of its own.
    assert_eq!(
        who(&told(&mut app)),
        [
            (WATCHER, Some(MOVER.to_owned())),
            (MOVER, Some(WATCHER.to_owned())),
        ]
    );
}

#[test]
fn edits_of_several_origins_in_one_frame_are_one_event_each() {
    let p = project("change-events-origins");
    let mut app = editor(&p);
    move_target(app.world_mut(), 1.0);
    call(&mut app, "editor.extension_action", json!({ "id": "mover.move" }));
    move_target(app.world_mut(), 2.0);
    app.update();
    assert_eq!(
        who(&told(&mut app)),
        [(MOVER, None), (WATCHER, None), (WATCHER, Some(MOVER.to_owned())),]
    );
}
