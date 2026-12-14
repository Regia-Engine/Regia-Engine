// SPDX-License-Identifier: MPL-2.0
//! Outliner sibling order and hover-open end to end (`specs/19` § 2, ADR-13586): the real panel
//! driven by synthetic egui input (Alt+Up / Alt+Down, a drop between rows, a drag resting on a
//! closed row or folder) and the agent methods that make the same edits
//! (`editor.outliner_reorder`, `editor.outliner_move_siblings`, `editor.outliner_drag_hover`).

use egui::{Event, Key, Modifiers, PointerButton, Pos2, Rect, vec2};
use regia_app::prelude::*;
use regia_core::math::Vec3;
use regia_editor::command::{UndoStack, redo_world, undo_world};
use regia_editor::outliner::{OutlinerRows, OutlinerView, outliner_panel};
use regia_editor::outliner_reorder::{HOVER_OPEN_SECONDS, children_of};
use regia_scene::prelude::{EntityGuid, Name, Transform};
use serde_json::{Value, json};

/// Seconds between synthetic frames.
const FRAME: f64 = 0.05;

const ALT: Modifiers = Modifiers {
    alt: true,
    ctrl: false,
    shift: false,
    mac_cmd: false,
    command: false,
};

fn app() -> App {
    let mut app = App::new();
    app.add_plugins(regia_scene::ScenePlugin);
    app.init_resource::<UndoStack>();
    app
}

fn spawn(world: &mut World, name: &str, parent: Option<Entity>) -> Entity {
    let entity = world
        .spawn((
            Name::new(name.to_string()),
            Transform::from_translation(Vec3::ZERO),
            EntityGuid::new_random(),
        ))
        .id();
    if let Some(parent) = parent {
        world.entity_mut(entity).insert(ChildOf(parent));
    }
    entity
}

fn depth(world: &World) -> usize {
    world.resource::<UndoStack>().undo_depth()
}

fn call(world: &mut World, method: &str, params: Value) -> Result<Value, regia_agent::protocol::RpcError> {
    let (_, handler) = regia_editor::agent_ext::all_methods()
        .into_iter()
        .find(|(schema, _)| schema.name == method)
        .unwrap_or_else(|| panic!("{method} is registered"));
    regia_editor::visibility::mark_internal_entities(world);
    handler(world, &params)
}

fn ok(world: &mut World, method: &str, params: Value) -> Value {
    call(world, method, params).unwrap_or_else(|err| panic!("{method}: {err:?}"))
}

/// The lowercase code of a refused call (`data.outliner_error` or `data.hierarchy_error`).
fn code(world: &mut World, method: &str, params: Value) -> String {
    let err = call(world, method, params).expect_err("refused");
    let data = err.data.unwrap_or_default();
    data.get("outliner_error")
        .or_else(|| data.get("hierarchy_error"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

fn hierarchy_order(world: &mut World) {
    ok(world, "editor.outliner_columns", json!({ "sort": "hierarchy" }));
}

fn is_open(world: &World, entity: Entity) -> bool {
    world
        .get_resource::<OutlinerView>()
        .is_none_or(|view| view.is_open(entity))
}

fn folder_open(world: &World, path: &str) -> bool {
    world
        .get_resource::<OutlinerView>()
        .is_none_or(|view| view.is_folder_open(path))
}

/// Feeds frames of synthetic input to the Outliner panel.
struct Harness {
    ctx: egui::Context,
    time: f64,
}

impl Harness {
    fn new() -> Self {
        Self {
            ctx: egui::Context::default(),
            time: 0.0,
        }
    }

    fn frame_with(&mut self, world: &mut World, events: Vec<Event>, modifiers: Modifiers) {
        regia_editor::visibility::mark_internal_entities(world);
        self.time += FRAME;
        let mut all = vec![Event::ModifiersChanged(modifiers)];
        all.extend(events);
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(360.0, 480.0))),
            events: all,
            time: Some(self.time),
            ..Default::default()
        };
        let mut output = self.ctx.run_ui(raw, |ui| {
            egui::CentralPanel::default().show(ui, |ui| outliner_panel(ui, world));
        });
        output.textures_delta.clear();
    }

    fn frame(&mut self, world: &mut World, events: Vec<Event>) {
        self.frame_with(world, events, Modifiers::NONE);
    }

    fn settle(&mut self, world: &mut World) {
        self.frame(world, vec![]);
        self.frame(world, vec![]);
    }

    fn click(&mut self, world: &mut World, at: Pos2) {
        self.frame(world, vec![Event::PointerMoved(at)]);
        self.frame(world, vec![button(at, true)]);
        self.frame(world, vec![button(at, false)]);
        self.frame(world, vec![]);
    }

    fn key(&mut self, world: &mut World, at: Pos2, key: Key, modifiers: Modifiers) {
        self.frame_with(world, vec![Event::PointerMoved(at)], modifiers);
        self.frame_with(
            world,
            vec![Event::Key {
                key,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers,
            }],
            modifiers,
        );
        self.frame_with(world, vec![], Modifiers::NONE);
        self.settle(world);
    }

    /// Presses at `from` and moves to `to` in steps, past egui's drag threshold, without
    /// releasing.
    fn press_and_move(&mut self, world: &mut World, from: Pos2, to: Pos2) {
        self.frame(world, vec![Event::PointerMoved(from)]);
        self.frame(world, vec![button(from, true)]);
        self.move_to(world, from, to);
    }

    fn move_to(&mut self, world: &mut World, from: Pos2, to: Pos2) {
        for step in 1..=6 {
            let t = step as f32 / 6.0;
            self.frame(world, vec![Event::PointerMoved(from + (to - from) * t)]);
        }
    }

    /// Frames with the pointer at rest for at least `seconds`.
    fn rest(&mut self, world: &mut World, seconds: f64) {
        let frames = (seconds / FRAME).ceil() as usize + 1;
        for _ in 0..frames {
            self.frame(world, vec![]);
        }
    }

    fn release(&mut self, world: &mut World, at: Pos2) {
        self.frame(world, vec![button(at, false)]);
        self.settle(world);
    }

    fn drag(&mut self, world: &mut World, from: Pos2, to: Pos2) {
        self.press_and_move(world, from, to);
        self.release(world, to);
    }
}

fn button(pos: Pos2, pressed: bool) -> Event {
    Event::PointerButton {
        pos,
        button: PointerButton::Primary,
        pressed,
        modifiers: Modifiers::NONE,
    }
}

fn row_rect(world: &World, entity: Entity) -> Rect {
    world
        .resource::<OutlinerRows>()
        .row(entity)
        .unwrap_or_else(|| panic!("row of {entity:?} drawn"))
        .rect
}

fn folder_rect(world: &World, path: &str) -> Rect {
    world
        .resource::<OutlinerRows>()
        .folders
        .iter()
        .find(|(p, _)| p == path)
        .map(|(_, rect)| *rect)
        .unwrap_or_else(|| panic!("folder row {path:?} drawn"))
}

/// A point in the root drop zone under the rows (inside the panel, outside the tree).
fn below_rows(world: &World) -> Pos2 {
    let zone = world
        .resource::<OutlinerRows>()
        .root_drop
        .expect("root drop zone drawn");
    zone.center()
}

/// OUT-02: with the Outliner in hierarchy order, Alt+Down and Alt+Up move the selected row one
/// place among its siblings, one undo entry each.
#[test]
fn out_02_alt_keys_move_the_selection_among_siblings() {
    let mut app = app();
    let world = app.world_mut();
    let parent = spawn(world, "Parent", None);
    let a = spawn(world, "A", Some(parent));
    let b = spawn(world, "B", Some(parent));
    let c = spawn(world, "C", Some(parent));
    hierarchy_order(world);
    let mut ui = Harness::new();
    ui.settle(world);
    let at = row_rect(world, a).center();
    ui.click(world, at);
    let before = depth(world);
    ui.key(world, at, Key::ArrowDown, ALT);
    assert_eq!(children_of(world, parent), vec![b, a, c], "Alt+Down");
    assert_eq!(depth(world), before + 1, "one undo entry");
    let at = row_rect(world, a).center();
    ui.key(world, at, Key::ArrowUp, ALT);
    ui.key(world, at, Key::ArrowUp, ALT);
    assert_eq!(
        children_of(world, parent),
        vec![a, b, c],
        "Alt+Up, then at the edge"
    );
    assert_eq!(depth(world), before + 2, "the edge pushes nothing");
    undo_world(world);
    assert_eq!(children_of(world, parent), vec![b, a, c]);
    // Rows follow the order: B is drawn above A.
    ui.settle(world);
    assert!(row_rect(world, b).top() < row_rect(world, a).top());
}

/// OUT-02: dropping in a row's top quarter inserts before it, in its bottom quarter after it
/// (from another parent too); each drop is one undo entry and undo restores both parents.
#[test]
fn out_02_drop_between_rows_inserts_there_with_one_undo() {
    let mut app = app();
    let world = app.world_mut();
    let parent = spawn(world, "Parent", None);
    let a = spawn(world, "A", Some(parent));
    let b = spawn(world, "B", Some(parent));
    let c = spawn(world, "C", Some(parent));
    let other = spawn(world, "Other", None);
    let x = spawn(world, "X", Some(other));
    let y = spawn(world, "Y", Some(other));
    hierarchy_order(world);
    let mut ui = Harness::new();
    ui.settle(world);
    let before = depth(world);
    // C onto the top edge of A: first.
    let from = row_rect(world, c).center();
    let to = row_rect(world, a).center_top() + vec2(0.0, 1.5);
    ui.drag(world, from, to);
    assert_eq!(children_of(world, parent), vec![c, a, b]);
    assert_eq!(depth(world), before + 1);
    // X onto the bottom edge of A: between A and B, leaving its old parent.
    let from = row_rect(world, x).center();
    let to = row_rect(world, a).center_bottom() - vec2(0.0, 1.5);
    ui.drag(world, from, to);
    assert_eq!(children_of(world, parent), vec![c, a, x, b]);
    assert_eq!(children_of(world, other), vec![y]);
    assert_eq!(depth(world), before + 2, "one undo entry per drop");
    undo_world(world);
    assert_eq!(children_of(world, parent), vec![c, a, b]);
    assert_eq!(children_of(world, other), vec![x, y]);
    redo_world(world);
    assert_eq!(children_of(world, parent), vec![c, a, x, b]);
    // The middle of a row still reparents onto it.
    ui.settle(world);
    let from = row_rect(world, y).center();
    let to = row_rect(world, b).center();
    ui.drag(world, from, to);
    assert_eq!(world.get::<ChildOf>(y).map(ChildOf::parent), Some(b));
}

/// OUT-08: an entity drag resting on a closed row opens it after the hover delay, not before;
/// the row closes again when the drag moves to a row outside it, and a drop inside an opened row
/// keeps it open.
#[test]
fn out_08_entity_drag_opens_a_closed_row_and_closes_it_on_leave() {
    let mut app = app();
    let world = app.world_mut();
    let target = spawn(world, "Target", None);
    let child = spawn(world, "Child", Some(target));
    let mover = spawn(world, "Mover", None);
    let other = spawn(world, "Other", None);
    ok(
        world,
        "editor.outliner_expand",
        json!({ "entity": target.to_bits(), "open": false }),
    );
    let mut ui = Harness::new();
    ui.settle(world);
    assert!(!is_open(world, target));
    // Rest on the closed row: nothing before the delay, open after it.
    let from = row_rect(world, mover).center();
    let over = row_rect(world, target).center();
    ui.press_and_move(world, from, over);
    ui.rest(world, HOVER_OPEN_SECONDS * 0.5);
    assert!(!is_open(world, target), "opened before the hover delay");
    ui.rest(world, HOVER_OPEN_SECONDS);
    assert!(is_open(world, target), "the resting drag opens the row");
    // On to an unrelated row: the row the drag opened closes again.
    let away = row_rect(world, other).center();
    ui.move_to(world, over, away);
    ui.frame(world, vec![]);
    assert!(!is_open(world, target), "leaving the row closes it again");
    let out = below_rows(world);
    ui.move_to(world, away, out);
    ui.release(world, out);
    assert!(!is_open(world, target));
    assert_eq!(
        world.get::<ChildOf>(mover).map(ChildOf::parent),
        None,
        "no reparent onto a passed row"
    );
    // Again, this time dropping onto the revealed child: the opened row stays open.
    let from = row_rect(world, mover).center();
    let over = row_rect(world, target).center();
    ui.press_and_move(world, from, over);
    ui.rest(world, HOVER_OPEN_SECONDS + FRAME);
    assert!(is_open(world, target));
    let onto = row_rect(world, child).center();
    ui.move_to(world, over, onto);
    ui.release(world, onto);
    assert_eq!(world.get::<ChildOf>(mover).map(ChildOf::parent), Some(child));
    assert!(
        is_open(world, target),
        "a drop inside the opened row keeps it open"
    );
}

/// OUT-08: an asset drag resting on a closed folder opens it; the folder closes again when the
/// drag moves to a row outside it.
#[test]
fn out_08_asset_drag_opens_a_closed_folder() {
    let mut app = app();
    let world = app.world_mut();
    let inside = spawn(world, "Inside", None);
    let outside = spawn(world, "Outside", None);
    ok(world, "editor.folder_create", json!({ "path": "Props" }));
    ok(
        world,
        "editor.folder_move",
        json!({ "entities": [inside.to_bits()], "path": "Props" }),
    );
    ok(
        world,
        "editor.outliner_expand",
        json!({ "folder": "Props", "open": false }),
    );
    let mut ui = Harness::new();
    ui.settle(world);
    assert!(!folder_open(world, "Props"));
    let over = folder_rect(world, "Props").center();
    hold_asset(&mut ui, world, "assets/rock.material.ron", over);
    ui.rest(world, HOVER_OPEN_SECONDS * 0.5);
    assert!(!folder_open(world, "Props"), "opened before the hover delay");
    ui.rest(world, HOVER_OPEN_SECONDS);
    assert!(
        folder_open(world, "Props"),
        "the resting asset drag opens the folder"
    );
    assert!(
        world.resource::<OutlinerRows>().row(inside).is_some(),
        "its rows show"
    );
    let away = row_rect(world, outside).center();
    ui.move_to(world, over, away);
    ui.frame(world, vec![]);
    assert!(!folder_open(world, "Props"), "leaving the folder closes it again");
    let out = below_rows(world);
    ui.move_to(world, away, out);
    ui.release(world, out);
    assert!(!folder_open(world, "Props"));
}

fn hold_asset(ui: &mut Harness, world: &mut World, path: &str, at: Pos2) {
    use regia_editor::dnd::{ContentDrag, kind_of_path};
    let from = Pos2::new(355.0, 470.0);
    ui.frame(world, vec![Event::PointerMoved(from), button(from, true)]);
    egui::DragAndDrop::set_payload(
        &ui.ctx,
        ContentDrag {
            path: path.to_owned(),
            kind: kind_of_path(path),
        },
    );
    ui.move_to(world, from, at);
}

/// OUT-02 agent parity: `editor.outliner_reorder` and `editor.outliner_move_siblings` make the
/// panel's edits, one undo entry each, with their documented refusals.
#[test]
fn out_02_agent_methods_reorder_and_move_siblings() {
    let mut app = app();
    let world = app.world_mut();
    let parent = spawn(world, "Parent", None);
    let a = spawn(world, "A", Some(parent));
    let b = spawn(world, "B", Some(parent));
    let c = spawn(world, "C", Some(parent));
    let before = depth(world);
    let reply = ok(
        world,
        "editor.outliner_reorder",
        json!({ "entities": [c.to_bits()], "parent": parent.to_bits(), "index": 0 }),
    );
    assert_eq!(reply["order"], json!([c.to_bits(), a.to_bits(), b.to_bits()]));
    assert_eq!(reply["moved"], json!([c.to_bits()]));
    let reply = ok(
        world,
        "editor.outliner_move_siblings",
        json!({ "entities": [c.to_bits()], "direction": "down" }),
    );
    assert_eq!(reply["moved"], json!([c.to_bits()]));
    assert_eq!(children_of(world, parent), vec![a, c, b]);
    let reply = ok(
        world,
        "editor.outliner_move_siblings",
        json!({ "entities": [parent.to_bits()], "direction": "up" }),
    );
    assert_eq!(reply["skipped"], json!([parent.to_bits()]));
    assert_eq!(depth(world), before + 2);
    assert_eq!(
        code(
            world,
            "editor.outliner_reorder",
            json!({ "entities": [a.to_bits()], "parent": null, "index": 0 })
        ),
        "reorder_needs_parent"
    );
    assert_eq!(
        code(
            world,
            "editor.outliner_reorder",
            json!({ "entities": [parent.to_bits()], "parent": a.to_bits(), "index": 0 })
        ),
        "hierarchy_cycle"
    );
    assert_eq!(
        code(
            world,
            "editor.outliner_move_siblings",
            json!({ "entities": [a.to_bits()], "direction": "left" })
        ),
        "reorder_bad_direction"
    );
    assert_eq!(depth(world), before + 2, "refusals push nothing");
}

/// OUT-08 agent parity: `editor.outliner_drag_hover` replays a drag path through the same rules
/// and leaves the open state where the panel would.
#[test]
fn out_08_drag_hover_method_replays_the_rules() {
    let mut app = app();
    let world = app.world_mut();
    let target = spawn(world, "Target", None);
    let child = spawn(world, "Child", Some(target));
    let _grandchild = spawn(world, "Grandchild", Some(child));
    let other = spawn(world, "Other", None);
    ok(
        world,
        "editor.outliner_expand",
        json!({ "entity": target.to_bits(), "open": false }),
    );
    ok(
        world,
        "editor.outliner_expand",
        json!({ "entity": child.to_bits(), "open": false }),
    );
    // Too short a rest opens nothing.
    let reply = ok(
        world,
        "editor.outliner_drag_hover",
        json!({ "path": [{ "entity": target.to_bits(), "seconds": 0.2 }] }),
    );
    assert_eq!(reply["opened"], json!([]));
    // Rest on the target, then on its child, then drop on the child: both stay open.
    let reply = ok(
        world,
        "editor.outliner_drag_hover",
        json!({ "path": [
            { "entity": target.to_bits(), "seconds": 1.0 },
            { "entity": child.to_bits(), "seconds": 1.0 }
        ], "drop": true }),
    );
    assert_eq!(
        reply["opened"],
        json!([{ "entity": target.to_bits() }, { "entity": child.to_bits() }])
    );
    assert_eq!(reply["closed"], json!([]));
    assert!(is_open(world, target) && is_open(world, child));
    // Close them again; a rest then a move to another row closes the opened one.
    ok(
        world,
        "editor.outliner_expand",
        json!({ "entity": target.to_bits(), "open": false }),
    );
    let reply = ok(
        world,
        "editor.outliner_drag_hover",
        json!({ "path": [
            { "entity": target.to_bits(), "seconds": 1.0 },
            { "entity": other.to_bits() }
        ] }),
    );
    assert_eq!(reply["closed"], json!([{ "entity": target.to_bits() }]));
    assert!(!is_open(world, target));
    assert_eq!(
        code(
            world,
            "editor.outliner_drag_hover",
            json!({ "path": [{ "folder": "Nope" }] })
        ),
        "hover_row_missing"
    );
    assert_eq!(
        code(
            world,
            "editor.outliner_drag_hover",
            json!({ "path": [{ "seconds": 1.0 }] })
        ),
        "hover_bad_step"
    );
}
