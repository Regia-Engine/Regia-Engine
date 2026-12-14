// SPDX-License-Identifier: MPL-2.0
//! Box select modes, invert selection and select descendants (`book/agents/box-select-modes.md`,
//! ADR-13223). Everything runs on editor state with no display and no GPU: the box and lasso
//! select take the projected-bounds path (`cpu`), which is the include-occluded rule.

use std::sync::Arc;

use regia_agent::extension::AgentExtension;
use regia_app::prelude::*;
use regia_core::math::{Vec2, Vec3};
use regia_editor::command::UndoStack;
use regia_editor::editor_prefs::{EditorPreferences, PrefValue};
use regia_editor::level_io;
use regia_editor::selection::{SelectMode, Selection};
use regia_editor::viewport::EditorCamera;
use regia_editor::views::{ViewCamera, ViewKind};
use regia_render::{CpuMesh, LabMaterial, MeshRenderer};
use regia_scene::GlobalTransform;
use regia_scene::prelude::Transform;
use serde_json::{Value, json};

const W: f32 = 320.0;
const H: f32 = 240.0;

fn edit_app() -> App {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins);
    app.add_plugins(regia_scene::ScenePlugin);
    app.init_resource::<UndoStack>()
        .init_resource::<Selection>()
        .init_resource::<EditorPreferences>()
        .init_resource::<regia_editor::viewport::GizmoState>()
        .init_resource::<regia_editor::viewport::ViewportSettings>();
    // Looking down -Z at the origin from 10 m.
    app.world_mut().insert_resource(EditorCamera {
        target: Vec3::ZERO,
        distance: 10.0,
        yaw: 0.0,
        pitch: 0.0,
        ..EditorCamera::default()
    });
    let open = level_io::new_level(app.world_mut());
    app.world_mut().insert_resource(open);
    regia_editor::agent_ext::install(app.world_mut());
    app.update();
    app
}

/// Calls an editor agent method by name; the error's reason (or code) on failure.
fn call(world: &mut World, method: &str, params: Value) -> Result<Value, String> {
    let extension = world.resource::<AgentExtension>().clone();
    let (_, handler) = extension
        .method(method)
        .unwrap_or_else(|| panic!("{method} is not registered"));
    handler(world, &params).map_err(|e| {
        e.data
            .as_ref()
            .and_then(|d| d.get("reason").or_else(|| d.get("code")))
            .and_then(Value::as_str)
            .map_or_else(|| e.message.clone(), str::to_owned)
    })
}

/// A unit cube (the bounds the selection rules read) at `at`.
fn cube(world: &mut World, at: Vec3) -> Entity {
    let (vertices, indices) = regia_render::box_mesh([0.5; 3]);
    let transform = Transform::from_translation(at);
    world
        .spawn((
            transform,
            GlobalTransform(transform.compute_affine()),
            MeshRenderer::new(
                Arc::new(CpuMesh { vertices, indices }),
                Arc::new(LabMaterial::default()),
            ),
        ))
        .id()
}

/// The pixel rectangle `[min, max]` an entity's bounds cover in the 320x240 perspective pane.
fn screen_box(world: &World, entity: Entity) -> ([f32; 2], [f32; 2]) {
    let view = ViewCamera::of(ViewKind::Perspective, world.resource::<EditorCamera>());
    let corners = regia_editor::overlays::world_bounds_corners(world, entity).expect("bounds");
    let mut min = [f32::MAX; 2];
    let mut max = [f32::MIN; 2];
    for corner in corners {
        let p = view
            .project(corner, Vec2::new(W, H))
            .expect("in front of the eye");
        min = [min[0].min(p.x), min[1].min(p.y)];
        max = [max[0].max(p.x), max[1].max(p.y)];
    }
    (min, max)
}

fn selected(world: &World) -> Vec<Entity> {
    let mut out = world.resource::<Selection>().entities().to_vec();
    out.sort_by_key(|e| e.to_bits());
    out
}

fn sorted(mut entities: Vec<Entity>) -> Vec<Entity> {
    entities.sort_by_key(|e| e.to_bits());
    entities
}

fn set_pref(world: &mut World, key: &str, value: PrefValue) {
    world
        .resource_mut::<EditorPreferences>()
        .set(key, &value)
        .unwrap_or_else(|e| panic!("{key}: {e:?}"));
}

/// GIZ-04: the Preference picks touching (default), enclosed or by direction, and both the box
/// and the lasso honour it.
#[test]
fn box_select_mode_preference_drives_box_and_lasso() {
    let mut app = edit_app();
    let world = app.world_mut();
    let a = cube(world, Vec3::new(-2.0, 0.0, 0.0));
    let b = cube(world, Vec3::new(2.0, 0.0, 0.0));
    let (a_min, a_max) = screen_box(world, a);
    let (b_min, b_max) = screen_box(world, b);
    // All of a and the left half of b.
    let (x0, x1) = (a_min[0] - 6.0, (b_min[0] + b_max[0]) * 0.5);
    let (y0, y1) = (a_min[1].min(b_min[1]) - 6.0, a_max[1].max(b_max[1]) + 6.0);
    let rect = |left_to_right: bool| {
        let (from, to) = if left_to_right { (x0, x1) } else { (x1, x0) };
        json!({ "x0": from, "y0": y0, "x1": to, "y1": y1, "width": W, "height": H, "cpu": true })
    };
    // The same rectangle outline; a lasso's direction is its first horizontal move of 4 px or
    // more, so the leftward outline starts at the right edge and moves left first.
    let lasso = |left_to_right: bool| {
        let points = if left_to_right {
            vec![[x0, y0], [x1, y0], [x1, y1], [x0, y1]]
        } else {
            vec![[x1, y0], [x0, y0], [x0, y1], [x1, y1]]
        };
        json!({ "points": points, "width": W, "height": H, "cpu": true })
    };
    let both = sorted(vec![a, b]);

    // The default is touching: b is half inside and counts.
    let out = call(world, "editor.box_select", rect(true)).expect("box");
    assert_eq!(out["select_mode"], "touching", "{out}");
    assert_eq!(out["method"], "cpu", "{out}");
    assert_eq!(selected(world), both);
    call(world, "editor.lasso_select", lasso(true)).expect("lasso");
    assert_eq!(selected(world), both);

    set_pref(
        world,
        "viewport.box_select_mode",
        PrefValue::Text("enclosed".into()),
    );
    let out = call(world, "editor.box_select", rect(false)).expect("box");
    assert_eq!(
        (out["select_mode"].as_str(), out["enclose"].as_bool()),
        (Some("enclosed"), Some(true))
    );
    assert_eq!(selected(world), vec![a], "enclosed: b sticks out");
    call(world, "editor.lasso_select", lasso(false)).expect("lasso");
    assert_eq!(selected(world), vec![a]);

    set_pref(
        world,
        "viewport.box_select_mode",
        PrefValue::Text("direction".into()),
    );
    call(world, "editor.box_select", rect(true)).expect("box");
    assert_eq!(selected(world), vec![a], "left to right encloses");
    call(world, "editor.box_select", rect(false)).expect("box");
    assert_eq!(selected(world), both, "right to left touches");
    call(world, "editor.lasso_select", lasso(true)).expect("lasso");
    assert_eq!(selected(world), vec![a], "a lasso drawn rightwards encloses");
    call(world, "editor.lasso_select", lasso(false)).expect("lasso");
    assert_eq!(selected(world), both, "a lasso drawn leftwards touches");

    // The call's select_mode overrides the Preference; an unknown one is refused.
    let mut params = rect(true);
    params["select_mode"] = json!("touching");
    call(world, "editor.box_select", params.clone()).expect("box");
    assert_eq!(selected(world), both);
    params["select_mode"] = json!("sideways");
    assert_eq!(
        call(world, "editor.box_select", params).err().as_deref(),
        Some("F0002")
    );
    assert!(
        world
            .resource_mut::<EditorPreferences>()
            .set("viewport.box_select_mode", &PrefValue::Text("sideways".into()))
            .is_err(),
        "the Preference only takes its choices"
    );

    // Locked entities stay out of the box, as out of a click.
    world
        .entity_mut(a)
        .insert(regia_editor::viewport_ops::EditorLocked);
    let mut params = rect(false);
    params["select_mode"] = json!("touching");
    call(world, "editor.box_select", params).expect("box");
    assert_eq!(selected(world), vec![b]);
}

/// GIZ-04: include occluded selects an object hidden behind another; without it a box over the
/// pane's pixels selects only what it sees, and a viewport drag with no id buffer selects
/// nothing.
#[test]
fn include_occluded_selects_objects_behind_others() {
    let mut app = edit_app();
    let world = app.world_mut();
    let front = cube(world, Vec3::new(0.0, 0.0, 2.0));
    let back = cube(world, Vec3::new(0.0, 0.0, -2.0));
    let (min, max) = screen_box(world, front);
    let params = json!({
        "x0": min[0] - 4.0, "y0": min[1] - 4.0, "x1": max[0] + 4.0, "y1": max[1] + 4.0,
        "width": W, "height": H, "cpu": true,
    });
    // The CPU path has no visibility: hidden-behind objects always count, and it says so.
    let out = call(world, "editor.box_select", params).expect("box");
    assert_eq!(out["occluded"], true, "{out}");
    assert_eq!(selected(world), sorted(vec![front, back]));
    assert!(
        !world
            .resource::<EditorPreferences>()
            .bool("viewport.box_select_occluded")
    );
    set_pref(world, "viewport.box_select_occluded", PrefValue::Bool(true));
    assert!(
        world
            .resource::<EditorPreferences>()
            .bool("viewport.box_select_occluded")
    );
    assert_eq!(
        world
            .resource::<EditorPreferences>()
            .text("viewport.box_select_mode"),
        "touching",
        "touching is the default mode"
    );
}

/// GIZ-16: invert selection takes every selectable entity of the level that is not selected,
/// leaving out hidden, locked and editor-internal ones; it is a command and an agent method.
#[test]
fn invert_selection_honours_hidden_and_locked() {
    let mut app = edit_app();
    let world = app.world_mut();
    let a = cube(world, Vec3::new(-2.0, 0.0, 0.0));
    let b = cube(world, Vec3::new(0.0, 0.0, 0.0));
    let c = cube(world, Vec3::new(2.0, 0.0, 0.0));
    let hidden = cube(world, Vec3::new(0.0, 2.0, 0.0));
    world
        .entity_mut(hidden)
        .insert(regia_scene::prelude::Visibility::Hidden);
    let locked = cube(world, Vec3::new(0.0, -2.0, 0.0));
    world
        .entity_mut(locked)
        .insert(regia_editor::viewport_ops::EditorLocked);
    let internal = world.spawn(regia_editor::visibility::EditorHidden).id();
    let level: Vec<Entity> = world
        .iter_entities()
        .map(|e| e.id())
        .filter(|e| ![a, b, c, hidden, locked, internal].contains(e))
        .collect();
    world.resource_mut::<Selection>().select(a, SelectMode::Replace);

    let status = regia_editor::command_palette::run(world, "selection.invert");
    assert!(status.is_some(), "selection.invert is a command");
    let now = selected(world);
    assert!(now.contains(&b) && now.contains(&c), "{now:?}");
    for out in [a, hidden, locked, internal] {
        assert!(!now.contains(&out), "{out:?} stays out: {now:?}");
    }
    assert!(
        now.iter().all(|e| *e == b || *e == c || level.contains(e)),
        "only level entities: {now:?}"
    );
    // Inverting again gives back a (and nothing hidden or locked).
    let out = call(world, "editor.select_invert", json!({})).expect("invert");
    assert_eq!(selected(world), vec![a], "{out}");
    assert_eq!(out["selection"], json!([a.to_bits()]));
}

/// GIZ-16: select descendants adds every selectable descendant of the selection; it is a
/// command and an agent method, and refuses an empty selection.
#[test]
fn select_descendants_adds_the_subtree() {
    let mut app = edit_app();
    let world = app.world_mut();
    let root = cube(world, Vec3::ZERO);
    let child = cube(world, Vec3::X);
    let grandchild = cube(world, Vec3::Y);
    let locked_child = cube(world, Vec3::Z);
    let other = cube(world, Vec3::NEG_X);
    world.entity_mut(child).insert(ChildOf(root));
    world.entity_mut(grandchild).insert(ChildOf(child));
    world
        .entity_mut(locked_child)
        .insert((ChildOf(root), regia_editor::viewport_ops::EditorLocked));

    assert_eq!(
        call(world, "editor.select_descendants", json!({}))
            .err()
            .as_deref(),
        Some("nothing_selected")
    );
    world
        .resource_mut::<Selection>()
        .select(root, SelectMode::Replace);
    let status = regia_editor::command_palette::run(world, "selection.descendants");
    assert!(status.is_some(), "selection.descendants is a command");
    assert_eq!(selected(world), sorted(vec![root, child, grandchild]));
    assert_eq!(
        world.resource::<Selection>().primary(),
        Some(root),
        "the seed stays primary"
    );
    assert!(!selected(world).contains(&other) && !selected(world).contains(&locked_child));

    world
        .resource_mut::<Selection>()
        .select(child, SelectMode::Replace);
    let out = call(world, "editor.select_descendants", json!({})).expect("descendants");
    assert_eq!(out["added"].as_array().map(Vec::len), Some(1), "{out}");
    assert_eq!(selected(world), sorted(vec![child, grandchild]));
}

/// GIZ-16 and GIZ-05: the commands are in the Command Palette and the Edit ▸ Select menu (the
/// registered actions), and the keyboard box select is armed from its command.
#[test]
fn select_menu_and_palette_list_invert_descendants_and_keyboard_box() {
    for (command, action) in [
        ("selection.invert", "edit.select_invert"),
        ("selection.descendants", "edit.select_descendants"),
        ("selection.keyboard_box", "edit.select_keyboard_box"),
    ] {
        let def = regia_editor::command_palette::find(command).unwrap_or_else(|| panic!("{command}"));
        assert_eq!(def.category, "Selection");
        let action = regia_editor::agent_parity::find(action).unwrap_or_else(|| panic!("{action}"));
        assert_eq!(action.panel, "shell.edit");
        assert_eq!(action.path.via(), Some(command));
    }
    let mut app = edit_app();
    let world = app.world_mut();
    let out = call(world, "editor.keyboard_box", json!({ "action": "start" })).expect("start");
    assert_eq!(
        (out["active"].as_bool(), out["claimed"].as_bool()),
        (Some(true), Some(false))
    );
    let out = call(world, "editor.keyboard_box", json!({ "action": "cancel" })).expect("cancel");
    assert_eq!(out["active"], false);
    assert!(regia_editor::command_palette::run(world, "selection.keyboard_box").is_some());
    assert_eq!(
        call(world, "editor.keyboard_box", json!({})).expect("state")["active"],
        true
    );
    assert_eq!(
        call(world, "editor.keyboard_box", json!({ "action": "jump" }))
            .err()
            .as_deref(),
        Some("F0002")
    );
}
