// SPDX-License-Identifier: MPL-2.0
//! Viewport handles for vector fields marked `@VectorHandle` (GIZ-19, ADR-14914).
//!
//! A reflected `Vec3` field marked with the attribute draws a draggable point in the viewport at
//! the field's value, read in the entity's local space. A drag writes the field through
//! `SetProperty`, and each drag is one undo step.

use regia_app::prelude::*;
use regia_core::math::Vec3;
use regia_ecs::attrs::VectorHandle;
use regia_editor::command::{UndoStack, redo_world, undo_world};
use regia_editor::handles::vector_field;
use regia_editor::selection::Selection;
use regia_editor::viewport::EditorCamera;
use regia_scene::GlobalTransform;
use regia_scene::prelude::{FeedOwned, Transform};
use serde_json::{Value, json};

#[derive(Component, Reflect, Default)]
#[reflect(Component, Default)]
struct SpawnRig {
    #[reflect(@VectorHandle)]
    spawn_point: Vec3,
    aim: Vec3,
    #[reflect(@VectorHandle)]
    target: Vec3,
    #[reflect(@VectorHandle)]
    tag: f32,
}

fn edit_app() -> App {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins);
    app.add_plugins(regia_scene::ScenePlugin);
    app.register_type::<SpawnRig>();
    app.init_resource::<UndoStack>()
        .init_resource::<Selection>()
        .init_resource::<regia_editor::viewport::GizmoState>()
        .init_resource::<regia_editor::viewport::ViewportSettings>()
        .init_resource::<EditorCamera>();
    regia_editor::agent_ext::install(app.world_mut());
    app.update();
    app
}

fn call(world: &mut World, method: &str, params: Value) -> Result<Value, String> {
    let (_, handler) = world
        .resource::<regia_agent::extension::AgentExtension>()
        .method(method)
        .ok_or_else(|| format!("method `{method}` is not registered"))?;
    handler(world, &params).map_err(|err| {
        err.data
            .as_ref()
            .and_then(|d| d.get("code").or_else(|| d.get("reason")))
            .and_then(Value::as_str)
            .map(str::to_owned)
            .unwrap_or(err.message)
    })
}

fn vec3_of(v: &Value) -> Vec3 {
    let a = v.as_array().expect("vec3 array");
    Vec3::new(
        a[0].as_f64().expect("x") as f32,
        a[1].as_f64().expect("y") as f32,
        a[2].as_f64().expect("z") as f32,
    )
}

fn close(a: Vec3, b: Vec3) -> bool {
    (a - b).length() < 1.0e-4
}

fn spawn_rig(world: &mut World) -> Entity {
    let pose = Transform::from_translation(Vec3::new(2.0, 0.0, 0.0));
    world
        .spawn((
            pose,
            GlobalTransform(pose.compute_affine()),
            SpawnRig {
                spawn_point: Vec3::new(0.0, 1.0, 0.0),
                aim: Vec3::new(9.0, 9.0, 9.0),
                target: Vec3::new(0.0, 0.0, 4.0),
                tag: 1.0,
            },
        ))
        .id()
}

#[test]
fn giz_19_vector_handle_field_drags_through_set_property_in_one_undo_step() {
    let mut app = edit_app();
    let world = app.world_mut();
    let entity = spawn_rig(world);

    // Only the marked `Vec3` fields get handles, placed in the entity's local space.
    let fields = vector_field::vector_handle_fields(world, entity);
    let names: Vec<&str> = fields.iter().map(|f| f.field.as_str()).collect();
    assert_eq!(names, ["spawn_point", "target"], "{names:?}");
    assert!(
        close(fields[0].position, Vec3::new(2.0, 1.0, 0.0)),
        "{:?}",
        fields[0]
    );
    assert!(
        close(fields[1].position, Vec3::new(2.0, 0.0, 4.0)),
        "{:?}",
        fields[1]
    );

    let listed = call(
        world,
        "editor.vector_handles",
        json!({ "entity": entity.to_bits() }),
    )
    .expect("vector_handles");
    let handles = listed["handles"].as_array().expect("handles");
    assert_eq!(handles.len(), 2, "{listed}");
    assert!(
        handles[0]["component"]
            .as_str()
            .is_some_and(|c| c.ends_with("SpawnRig"))
    );
    assert_eq!(handles[0]["field"], "spawn_point");
    assert!(close(vec3_of(&handles[0]["position"]), Vec3::new(2.0, 1.0, 0.0)));
    assert!(close(vec3_of(&handles[0]["value"]), Vec3::new(0.0, 1.0, 0.0)));

    // A multi-step drag lands as one undo step: the world point goes back to local space.
    let depth = world.resource::<UndoStack>().undo_depth();
    let dragged = call(
        world,
        "editor.vector_handle_drag",
        json!({
            "entity": entity.to_bits(),
            "component": "SpawnRig",
            "field": "target",
            "to": [5.0, 5.0, 5.0],
            "steps": 6,
        }),
    )
    .expect("vector_handle_drag");
    assert_eq!(dragged["changed"], true);
    assert!(
        close(vec3_of(&dragged["value"]), Vec3::new(3.0, 5.0, 5.0)),
        "{dragged}"
    );
    assert!(close(
        world.get::<SpawnRig>(entity).expect("rig").target,
        Vec3::new(3.0, 5.0, 5.0)
    ));
    assert_eq!(
        world.resource::<UndoStack>().undo_depth(),
        depth + 1,
        "one undo step"
    );
    assert_eq!(
        world.get::<SpawnRig>(entity).expect("rig").aim,
        Vec3::new(9.0, 9.0, 9.0),
        "unmarked fields are untouched"
    );

    // A second drag of the same field is its own step.
    call(
        world,
        "editor.vector_handle_drag",
        json!({ "entity": entity.to_bits(), "component": "SpawnRig", "field": "target", "to": [2.0, 0.0, 0.0] }),
    )
    .expect("second drag");
    assert_eq!(world.resource::<UndoStack>().undo_depth(), depth + 2);
    assert!(close(
        world.get::<SpawnRig>(entity).expect("rig").target,
        Vec3::ZERO
    ));

    assert!(undo_world(world));
    assert!(close(
        world.get::<SpawnRig>(entity).expect("rig").target,
        Vec3::new(3.0, 5.0, 5.0)
    ));
    assert!(undo_world(world));
    assert!(close(
        world.get::<SpawnRig>(entity).expect("rig").target,
        Vec3::new(0.0, 0.0, 4.0)
    ));
    assert!(redo_world(world));
    assert!(close(
        world.get::<SpawnRig>(entity).expect("rig").target,
        Vec3::new(3.0, 5.0, 5.0)
    ));

    // Refusals: an unmarked field, a field that is not a vector, and a feed-owned entity.
    let to = json!([0.0, 0.0, 0.0]);
    for field in ["aim", "tag", "missing"] {
        let err = call(
            world,
            "editor.vector_handle_drag",
            json!({ "entity": entity.to_bits(), "component": "SpawnRig", "field": field, "to": to }),
        )
        .expect_err("unmarked field refused");
        assert_eq!(err, "vector_handle_missing", "{field}");
    }
    world.entity_mut(entity).insert(FeedOwned { key: "rig".into() });
    let err = call(
        world,
        "editor.vector_handle_drag",
        json!({ "entity": entity.to_bits(), "component": "SpawnRig", "field": "target", "to": to }),
    )
    .expect_err("feed-owned refused");
    assert_eq!(err, "vector_handle_feed_owned");
}

#[test]
fn giz_19_drag_api_previews_live_and_pushes_once_on_release() {
    let mut app = edit_app();
    let world = app.world_mut();
    let entity = spawn_rig(world);
    let depth = world.resource::<UndoStack>().undo_depth();

    assert!(vector_field::begin_drag(world, entity, "SpawnRig", "spawn_point"));
    assert!(vector_field::update_drag(world, Vec3::new(2.0, 3.0, 0.0)));
    assert!(close(
        world.get::<SpawnRig>(entity).expect("rig").spawn_point,
        Vec3::new(0.0, 3.0, 0.0)
    ));
    assert_eq!(
        world.resource::<UndoStack>().undo_depth(),
        depth,
        "no entry mid-drag"
    );
    assert!(vector_field::update_drag(world, Vec3::new(2.0, 4.0, 1.0)));
    assert!(vector_field::end_drag(world));
    assert_eq!(world.resource::<UndoStack>().undo_depth(), depth + 1);
    assert!(undo_world(world));
    assert!(close(
        world.get::<SpawnRig>(entity).expect("rig").spawn_point,
        Vec3::new(0.0, 1.0, 0.0)
    ));

    // A drag that ends where it started leaves no undo entry.
    assert!(vector_field::begin_drag(world, entity, "SpawnRig", "spawn_point"));
    assert!(!vector_field::end_drag(world));
    assert!(!vector_field::begin_drag(world, entity, "SpawnRig", "aim"));
}

#[test]
fn giz_19_a_new_drag_commits_the_live_drag_of_another_field() {
    let mut app = edit_app();
    let world = app.world_mut();
    let entity = spawn_rig(world);
    let depth = world.resource::<UndoStack>().undo_depth();

    // A viewport drag of one field is live when an agent drag of another field arrives.
    assert!(vector_field::begin_drag(world, entity, "SpawnRig", "spawn_point"));
    assert!(vector_field::update_drag(world, Vec3::new(2.0, 3.0, 0.0)));
    call(
        world,
        "editor.vector_handle_drag",
        json!({ "entity": entity.to_bits(), "component": "SpawnRig", "field": "target", "to": [2.0, 0.0, 6.0] }),
    )
    .expect("agent drag");
    assert!(
        !world.resource::<vector_field::VectorHandleDrag>().dragging(),
        "no drag is left open"
    );

    // Both edits are undo steps: the interrupted drag's preview is not left untracked.
    assert_eq!(world.resource::<UndoStack>().undo_depth(), depth + 2);
    assert!(undo_world(world));
    assert!(undo_world(world));
    let rig = world.get::<SpawnRig>(entity).expect("rig");
    assert!(
        close(rig.spawn_point, Vec3::new(0.0, 1.0, 0.0)),
        "{:?}",
        rig.spawn_point
    );
    assert!(close(rig.target, Vec3::new(0.0, 0.0, 4.0)), "{:?}", rig.target);
}
