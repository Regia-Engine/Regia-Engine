// SPDX-License-Identifier: MPL-2.0
//! Attaching logic to a scene entity (spec 143 § 4.3): `editor.logic_attach { entity }` and the
//! Inspector's **+ Rule** button.
//!
//! A component that raises entity events (a trigger volume's `trigger_enter`, a pickup's
//! `picked_up`) declares them in [`LogicEventSources`]. The Inspector draws **+ Rule** in the tool
//! row of each such component. A click (or the agent method) makes sure the entity runs a logic
//! graph: when it has no [`LogicGraphRef`] a new, empty `.logic.ron` is written under
//! `assets/logic/` (named after the entity, `door.logic.ron`, then `door_2.logic.ron`, ... while the
//! name is taken) and a reference to it is added as one undo step (undo takes the component off;
//! the file stays). Then the graph opens in the Logic Graph panel and, given an `event`, a rule
//! on that event is added there (a second undo step).

use std::path::{Path, PathBuf};

use regia_agent::protocol::RpcError;
use regia_ai::logic::{LogicEvent, LogicGraphDef, LogicGraphRef};
use regia_ai::logic_edit::LogicOp;
use regia_ecs::prelude::*;
use serde_json::{Value, json};

use crate::command::{AddComponent, EditorCommand, UndoStack};
use crate::data_panels::PanelError;

use super::LogicEditor;

/// Where new graphs go, project-relative.
pub const LOGIC_DIR: &str = "assets/logic";

/// One component that raises entity events a rule can start on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogicEventSource {
    /// The component's full type path (what the Inspector lists).
    pub component: String,
    /// The `EntityEvent` names it raises, the first being what **+ Rule** starts on.
    pub events: Vec<String>,
}

/// The components that declare entity events (the registry **+ Rule** reads). Engine and game
/// plugins add theirs with [`LogicEventSources::register`].
#[derive(Resource, Debug, Clone, Default)]
pub struct LogicEventSources {
    sources: Vec<LogicEventSource>,
}

impl LogicEventSources {
    /// Declares that `component` (a full type path) raises `events`; a second call for the same
    /// component replaces its list.
    pub fn register(&mut self, component: impl Into<String>, events: &[&str]) {
        let component = component.into();
        let events = events.iter().map(|e| (*e).to_string()).collect();
        match self.sources.iter_mut().find(|s| s.component == component) {
            Some(source) => source.events = events,
            None => self.sources.push(LogicEventSource { component, events }),
        }
    }

    /// The events `component` declares, if it declares any.
    #[must_use]
    pub fn events_of(&self, component: &str) -> Option<&[String]> {
        self.sources
            .iter()
            .find(|s| s.component == component)
            .map(|s| s.events.as_slice())
            .filter(|e| !e.is_empty())
    }

    /// Every declared source, in registration order.
    #[must_use]
    pub fn sources(&self) -> &[LogicEventSource] {
        &self.sources
    }
}

/// Declares `component`'s events in the world's [`LogicEventSources`].
pub fn register_event_source(world: &mut World, component: impl Into<String>, events: &[&str]) {
    world
        .get_resource_or_insert_with(LogicEventSources::default)
        .register(component, events);
}

/// What an attach did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogicAttach {
    /// The entity (bits).
    pub entity: u64,
    /// The graph, project-relative (what the component holds).
    pub path: String,
    /// The graph file on disk.
    pub file: PathBuf,
    /// A new file was written and the reference added.
    pub created: bool,
    /// The rule added for the event (its unique name), if an event was given.
    pub rule: Option<String>,
    /// The panel's unsaved work that this replaced (`discard: true`).
    pub discarded_unsaved: bool,
}

/// A file name from an entity name: lowercase ASCII letters and digits, other runs as `_`.
fn stem(name: &str) -> String {
    let mut out = String::new();
    for c in name.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.ends_with('_') && !out.is_empty() {
            out.push('_');
        }
    }
    let out = out.trim_end_matches('_').to_string();
    if out.is_empty() { "entity".into() } else { out }
}

/// `assets/logic/<stem>.logic.ron`, then `<stem>_2.logic.ron`, ... while `taken`.
fn new_graph_path(stem: &str, taken: impl Fn(&str) -> bool) -> String {
    let mut n = 1u32;
    loop {
        let candidate = if n == 1 {
            format!("{LOGIC_DIR}/{stem}.logic.ron")
        } else {
            format!("{LOGIC_DIR}/{stem}_{n}.logic.ron")
        };
        if !taken(&candidate) || n == u32::MAX {
            return candidate;
        }
        n += 1;
    }
}

/// A rule name for `event` the open graph does not use yet (`trigger_enter`, `trigger_enter_2`).
fn free_rule_name(world: &World, event: &str) -> String {
    let base = stem(event);
    let doc = world.get_resource::<LogicEditor>().map(|e| &e.doc);
    let used = |name: &str| doc.is_some_and(|d| d.find_rule(name).is_some());
    let mut n = 1u32;
    loop {
        let name = if n == 1 {
            base.clone()
        } else {
            format!("{base}_{n}")
        };
        if !used(&name) || n == u32::MAX {
            return name;
        }
        n += 1;
    }
}

fn root(world: &World) -> PathBuf {
    crate::agent_ext::agent_root(world)
}

fn unsaved(world: &World) -> bool {
    world
        .get_resource::<LogicEditor>()
        .is_some_and(LogicEditor::has_unsaved_work)
}

/// Makes sure `entity` runs a logic graph, opens it in the panel and, given `event`, adds a rule
/// on it (see the module docs).
///
/// # Errors
///
/// `logic_attach_no_entity`, `logic_attach_unsaved` (the panel has unsaved work and `discard` is
/// false), `logic_attach_io` or `logic_attach_open_failed`.
pub fn logic_attach(
    world: &mut World,
    entity: Entity,
    event: Option<&str>,
    discard: bool,
) -> Result<LogicAttach, PanelError> {
    if world.get_entity(entity).is_err() {
        return Err(PanelError::new(
            "logic_attach_no_entity",
            format!("no entity {:x} in the edited scene", entity.to_bits()),
        ));
    }
    let root = root(world);
    let existing = world.get::<LogicGraphRef>(entity).map(|r| r.graph.clone());
    // An unchanged graph that is already open needs no reopen, so its unsaved work is safe.
    let already_open = |world: &World, file: &Path| {
        world
            .get_resource::<LogicEditor>()
            .and_then(|e| e.path.as_deref())
            .is_some_and(|p| p == file)
    };
    let (path, file, created) = match existing {
        Some(path) => {
            let file = LogicGraphRef::new(path.clone())
                .file(&root)
                .map_err(|e| PanelError::new("logic_attach_open_failed", e.to_string()))?;
            (path, file, false)
        }
        None => {
            let name = crate::outliner::display_name(world, entity);
            let path = new_graph_path(&stem(&name), |candidate| root.join(candidate).exists());
            (path.clone(), root.join(&path), true)
        }
    };
    let reopen = !already_open(world, &file);
    let discarded_unsaved = reopen && unsaved(world);
    if discarded_unsaved && !discard {
        return Err(PanelError::new(
            "logic_attach_unsaved",
            "the Logic Graph panel has unsaved changes: save them first (or pass discard: true)",
        ));
    }
    if created {
        let text = LogicGraphDef::new()
            .to_ron()
            .map_err(|e| PanelError::new("logic_attach_io", e.to_string()))?;
        crate::atomic_write::write_atomic(&file, text.as_bytes())
            .map_err(|e| PanelError::new("logic_attach_io", e))?;
        crate::prefab_logic::ensure_registered(world);
        let mut command = AddComponent::capture(
            world,
            entity,
            "LogicGraphRef",
            Box::new(LogicGraphRef::new(path.clone())),
        )
        .map_err(|e| {
            let _ = std::fs::remove_file(&file);
            PanelError::new("logic_attach_io", e.to_string())
        })?;
        command.apply(world);
        world
            .get_resource_or_insert_with(UndoStack::new)
            .push(Box::new(command));
        crate::content_index::note_changed(world, std::slice::from_ref(&file));
    }
    if reopen {
        super::open_in_panel(world, &file).map_err(|e| PanelError::new("logic_attach_open_failed", e))?;
    }
    let rule = match event {
        Some(event) => {
            let name = free_rule_name(world, event);
            super::edit(
                world,
                "add rule",
                None,
                &[LogicOp::AddEvent {
                    rule: name.clone(),
                    event: LogicEvent::EntityEvent(event.to_string()),
                    priority: 0,
                    cooldown_ticks: 0,
                    id: None,
                    at: None,
                }],
            )
            .map_err(|e| PanelError::new("logic_attach_io", e.error.message))?;
            Some(name)
        }
        None => None,
    };
    Ok(LogicAttach {
        entity: entity.to_bits(),
        path,
        file,
        created,
        rule,
        discarded_unsaved,
    })
}

/// The Inspector's **+ Rule** button for a component that declares entity events (nothing for any
/// other component). A click is handled once per frame (egui may run the Inspector twice); the
/// result is the notice to show and whether it is an error.
pub fn rule_button(
    ui: &mut egui::Ui,
    world: &mut World,
    entity: Entity,
    component: &str,
) -> Option<(String, bool)> {
    let event = world
        .get_resource::<LogicEventSources>()
        .and_then(|s| s.events_of(component))
        .and_then(|e| e.first().cloned())?;
    let clicked = crate::agent_parity::action_button(ui, &crate::agent_parity::INSPECTOR_ADD_RULE)
        .on_hover_text(tr!(
            "ed-logic-graph-editor-add-a-rule-on",
            "Add a rule on { $event } to this entity's logic graph (creating the graph if it has none)",
            event = event.as_str()
        ))
        .clicked();
    if !clicked {
        return None;
    }
    let frame = ui.ctx().cumulative_frame_nr();
    {
        let mut guard = world.get_resource_or_insert_with(AttachUi::default);
        if guard.handled_frame == Some(frame) {
            return None;
        }
        guard.handled_frame = Some(frame);
    }
    Some(match logic_attach(world, entity, Some(&event), false) {
        Ok(done) => (
            format!("rule {} added to {}", done.rule.unwrap_or_default(), done.path),
            false,
        ),
        Err(e) => (e.message, true),
    })
}

/// The frame a **+ Rule** click was last handled in.
#[derive(Resource, Default)]
struct AttachUi {
    handled_frame: Option<u64>,
}

/// `editor.logic_attach { entity, event?, discard? }`.
pub(super) fn logic_attach_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let bits = params.get("entity").and_then(Value::as_u64).ok_or_else(|| {
        super::agent::refused(
            "missing_param",
            "`entity` must be entity bits",
            "see editor.scene_tree or the Outliner",
        )
    })?;
    let entity = Entity::try_from_bits(bits).ok_or_else(|| {
        super::agent::refused(
            "logic_attach_no_entity",
            format!("{bits} is not an entity id"),
            "see editor.scene_tree",
        )
    })?;
    let event = params.get("event").and_then(Value::as_str);
    if event.is_some_and(str::is_empty) {
        return Err(super::agent::refused(
            "bad_value",
            "`event` must not be empty",
            "pass an entity event name such as trigger_enter",
        ));
    }
    let discard = params.get("discard").and_then(Value::as_bool).unwrap_or(false);
    let done = logic_attach(world, entity, event, discard)
        .map_err(|e| super::agent::refused(&e.code, e.message, "see book/agents/logic-graph.md"))?;
    Ok(json!({
        "entity": done.entity,
        "path": done.path,
        "file": done.file.display().to_string(),
        "created": done.created,
        "rule": done.rule,
        "discarded_unsaved": done.discarded_unsaved,
    }))
}

#[cfg(test)]
mod tests {
    use regia_app::prelude::App;

    use super::*;

    /// A component that raises entity events, standing in for a game's trigger volume.
    #[derive(Component)]
    struct FixtureTrigger;

    const FIXTURE: &str = "fixture::FixtureTrigger";

    /// An edit world over an empty project with one entity named `Front Door`.
    fn scene(tag: &str) -> (App, PathBuf, Entity) {
        let dir = regia_test_utils::unique_temp_dir(tag);
        let mut app = App::new();
        app.add_plugins(regia_scene::ScenePlugin);
        app.world_mut().insert_resource(crate::agent_ext::EditorProject {
            root: Some(dir.clone()),
        });
        app.insert_resource(UndoStack::new());
        register_event_source(app.world_mut(), FIXTURE, &["trigger_enter", "trigger_exit"]);
        let entity = app
            .world_mut()
            .spawn((FixtureTrigger, regia_ecs::ecs::name::Name::new("Front Door")))
            .id();
        (app, dir, entity)
    }

    fn call(world: &mut World, params: Value) -> Result<Value, RpcError> {
        let (_, handler) = super::super::agent::methods()
            .into_iter()
            .find(|(s, _)| s.name == "editor.logic_attach")
            .expect("editor.logic_attach is registered");
        handler(world, &params)
    }

    fn reason(err: &RpcError) -> String {
        err.data
            .as_ref()
            .and_then(|d| d["reason"].as_str())
            .unwrap_or("")
            .to_string()
    }

    #[test]
    fn logic_attach_creates_the_graph_reference_and_rule() {
        let (mut app, dir, entity) = scene("logic-attach-new");
        let world = app.world_mut();
        let event = world
            .resource::<LogicEventSources>()
            .events_of(FIXTURE)
            .and_then(|e| e.first().cloned())
            .expect("the fixture declares events");
        let before = world.resource::<UndoStack>().undo_depth();
        let done = call(world, json!({ "entity": entity.to_bits(), "event": event })).expect("attach");
        assert_eq!(done["created"], json!(true));
        assert_eq!(done["path"], json!("assets/logic/front_door.logic.ron"));
        assert_eq!(done["rule"], json!("trigger_enter"));
        // An empty, valid graph on disk.
        let text = std::fs::read_to_string(dir.join("assets/logic/front_door.logic.ron")).expect("file");
        LogicGraphDef::from_ron(&text).expect("a .logic.ron");
        // The entity references it.
        assert_eq!(
            world.get::<LogicGraphRef>(entity).map(|r| r.graph.as_str()),
            Some("assets/logic/front_door.logic.ron")
        );
        // The panel holds the graph with a rule on the fixture's event.
        let editor = world.resource::<LogicEditor>();
        assert_eq!(
            editor.path.as_deref(),
            Some(dir.join("assets/logic/front_door.logic.ron").as_path())
        );
        let rule = editor.doc.find_rule("trigger_enter").expect("the rule");
        assert!(matches!(
            &editor.doc.nodes[&rule].kind,
            regia_ai::logic_edit::LogicNodeKind::Event { event: LogicEvent::EntityEvent(name), .. }
                if name == "trigger_enter"
        ));
        // Adding the reference and adding the rule are two undo steps.
        assert_eq!(world.resource::<UndoStack>().undo_depth(), before + 2);
    }

    #[test]
    fn logic_attach_on_an_entity_with_a_graph_opens_it() {
        let (mut app, dir, entity) = scene("logic-attach-existing");
        let world = app.world_mut();
        call(world, json!({ "entity": entity.to_bits() })).expect("first attach");
        let depth = world.resource::<UndoStack>().undo_depth();
        // A second attach keeps the reference and the file, writes nothing new.
        let again = call(
            world,
            json!({ "entity": entity.to_bits(), "event": "trigger_exit" }),
        )
        .expect("again");
        assert_eq!(again["created"], json!(false));
        assert_eq!(again["path"], json!("assets/logic/front_door.logic.ron"));
        assert_eq!(again["rule"], json!("trigger_exit"));
        assert!(!dir.join("assets/logic/front_door_2.logic.ron").exists());
        assert_eq!(
            world.resource::<UndoStack>().undo_depth(),
            depth + 1,
            "only the rule"
        );
        // Unsaved panel work on another graph is kept unless discarded.
        let other = world
            .spawn((FixtureTrigger, regia_ecs::ecs::name::Name::new("Front Door")))
            .id();
        let err = call(world, json!({ "entity": other.to_bits() })).expect_err("unsaved work");
        assert_eq!(reason(&err), "logic_attach_unsaved");
        let done = call(world, json!({ "entity": other.to_bits(), "discard": true })).expect("discard");
        assert_eq!(done["path"], json!("assets/logic/front_door_2.logic.ron"));
        assert_eq!(done["discarded_unsaved"], json!(true));
        // A stale entity id is refused.
        world.despawn(other);
        let err = call(world, json!({ "entity": other.to_bits() })).expect_err("gone");
        assert_eq!(reason(&err), "logic_attach_no_entity");
    }

    #[test]
    fn stems_and_paths_are_file_safe_and_unique() {
        assert_eq!(stem("Gate House 2"), "gate_house_2");
        assert_eq!(stem("  !!"), "entity");
        let taken = ["assets/logic/door.logic.ron", "assets/logic/door_2.logic.ron"];
        assert_eq!(
            new_graph_path("door", |c| taken.contains(&c)),
            "assets/logic/door_3.logic.ron"
        );
    }

    #[test]
    fn sources_register_and_replace() {
        let mut sources = LogicEventSources::default();
        sources.register("game::Trigger", &["trigger_enter", "trigger_exit"]);
        sources.register("game::Trigger", &["trigger_enter"]);
        sources.register("game::Silent", &[]);
        assert_eq!(sources.sources().len(), 2);
        assert_eq!(sources.events_of("game::Trigger").map(<[String]>::len), Some(1));
        assert_eq!(sources.events_of("game::Silent"), None);
    }
}
