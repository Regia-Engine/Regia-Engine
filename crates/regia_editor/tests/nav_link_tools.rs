// SPDX-License-Identifier: MPL-2.0
//! Navigation placement tools (ADR-11424, `book/agents/navigation-editor-tools.md`): the editor
//! methods write a link into the level's `.navlinks.ron` and an anchor into the level, both read
//! back after a save, undo restores both, and a collider triangle takes an area paint. CPU only.

use regia_app::prelude::*;
use regia_core::math::Vec3;
use regia_editor::command::UndoStack;
use regia_editor::level_io::OpenLevel;
use regia_editor::selection::Selection;
use regia_nav::{NavLinkAnchor, NavLinkKind, NavLinkSet};
use serde_json::{Value, json};

fn edit_app() -> App {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins);
    app.add_plugins(regia_scene::ScenePlugin);
    app.init_resource::<UndoStack>()
        .init_resource::<Selection>()
        .init_resource::<regia_editor::viewport::GizmoState>()
        .init_resource::<regia_editor::viewport::ViewportSettings>();
    app.world_mut()
        .insert_resource(regia_editor::viewport::EditorCamera::default());
    let open = regia_editor::level_io::new_level(app.world_mut());
    app.world_mut().insert_resource(open);
    regia_editor::agent_ext::install(app.world_mut());
    app.update();
    app
}

fn call(app: &mut App, method: &str, params: Value) -> Result<Value, regia_agent::protocol::RpcError> {
    let (_, handler) = app
        .world()
        .resource::<regia_agent::extension::AgentExtension>()
        .method(method)
        .unwrap_or_else(|| panic!("{method} is registered"));
    handler(app.world_mut(), &params)
}

fn code(err: &regia_agent::protocol::RpcError) -> Option<&str> {
    err.data
        .as_ref()
        .and_then(|d| d.get("code"))
        .and_then(Value::as_str)
}

#[test]
fn editor_places_a_link_and_an_anchor() {
    let dir = regia_test_utils::unique_temp_dir("nav_link_tools_place");
    let links_path = dir.join("level.navlinks.ron");
    let level_path = dir.join("level.level.ron");
    let mut app = edit_app();
    let depth = app.world().resource::<UndoStack>().undo_depth();

    // A link: into the nav document's .navlinks.ron (a missing file starts empty).
    let reply = call(
        &mut app,
        "editor.nav_place_link",
        json!({
            "path": links_path.display().to_string(),
            "from": [-1.5, 0.0, 0.0], "to": [1.5, -2.0, 3.0],
            "kind": "drop", "bidirectional": false, "user_id": 7, "radius": 0.75,
        }),
    )
    .expect("link placed");
    assert_eq!(
        (reply["index"].as_u64(), reply["count"].as_u64()),
        (Some(0), Some(1))
    );
    assert_eq!(reply["undo_depth"], depth + 1, "one undo step");

    // An anchor: an entity in the level at the take-off point, landing relative to it.
    let reply = call(
        &mut app,
        "editor.nav_place_anchor",
        json!({ "from": [4.0, 0.0, 0.0], "to": [4.0, 3.0, 0.0], "kind": "climb", "user_id": 11, "flags": 2 }),
    )
    .expect("anchor placed");
    assert_eq!(reply["undo_depth"], depth + 2, "one more undo step");
    assert_eq!(reply["name"], "Nav link");
    let entity = Entity::try_from_bits(reply["entity"].as_u64().expect("entity")).expect("entity");
    assert_eq!(
        app.world().resource::<Selection>().primary(),
        Some(entity),
        "selected"
    );

    // Round trip 1: the file reads back as the link that was placed.
    let text = std::fs::read_to_string(&links_path).expect("the links file");
    let links = NavLinkSet::from_ron_str(&text).expect("a valid .navlinks.ron");
    assert_eq!(links.len(), 1);
    let link = links[0];
    assert_eq!(link.from, Vec3::new(-1.5, 0.0, 0.0));
    assert_eq!(link.to, Vec3::new(1.5, -2.0, 3.0));
    assert_eq!(link.kind, NavLinkKind::Drop);
    assert!(!link.bidirectional);
    assert_eq!((link.user_id, link.radius), (7, 0.75));

    // Round trip 2: save the level, open it in a fresh editor, read the anchor back.
    let open = app.world().resource::<OpenLevel>().clone();
    regia_editor::level_io::save_level_file(app.world_mut(), &open, &level_path).expect("saved");
    let mut fresh = edit_app();
    fresh
        .world()
        .resource::<AppTypeRegistry>()
        .write()
        .register::<NavLinkAnchor>();
    let reopened = regia_editor::level_io::open_level_file(fresh.world_mut(), &level_path).expect("opens");
    fresh.world_mut().insert_resource(reopened);
    let anchors = regia_editor::nav_link_tools::anchors(fresh.world_mut());
    assert_eq!(anchors.len(), 1, "{anchors:?}");
    let (_, from, to, anchor) = anchors[0];
    assert_eq!(from, Vec3::new(4.0, 0.0, 0.0));
    assert_eq!(to, Vec3::new(4.0, 3.0, 0.0));
    assert_eq!(
        anchor.to,
        Vec3::new(0.0, 3.0, 0.0),
        "stored relative to the entity"
    );
    assert_eq!(anchor.kind, NavLinkKind::Climb);
    assert_eq!((anchor.user_id, anchor.flags), (11, 2));

    // The read-back method sees both halves.
    let both = call(
        &mut fresh,
        "editor.nav_links",
        json!({ "path": links_path.display().to_string() }),
    )
    .expect("read back");
    assert_eq!(both["links"].as_array().map(Vec::len), Some(1));
    assert_eq!(both["links"][0]["kind"], "drop");
    assert_eq!(both["anchors"].as_array().map(Vec::len), Some(1));
    assert_eq!(both["anchors"][0]["kind"], "climb");
    assert_eq!(both["anchors"][0]["to"], json!([4.0, 3.0, 0.0]));

    // A second link appends; undo takes the anchor away, then restores the file's earlier text,
    // then removes the file the first placement created.
    call(
        &mut app,
        "editor.nav_place_link",
        json!({ "path": links_path.display().to_string(), "from": [0.0, 0.0, 0.0], "to": [0.0, 0.0, 2.0] }),
    )
    .expect("second link");
    let two = NavLinkSet::from_ron_str(&std::fs::read_to_string(&links_path).expect("file")).expect("valid");
    assert_eq!(two.len(), 2);
    assert!(regia_editor::command::undo_world(app.world_mut()));
    let one = NavLinkSet::from_ron_str(&std::fs::read_to_string(&links_path).expect("file")).expect("valid");
    assert_eq!(one, links, "undo restores the earlier text");
    assert!(regia_editor::command::undo_world(app.world_mut()));
    assert!(app.world().get_entity(entity).is_err(), "undo removes the anchor");
    assert!(regia_editor::command::undo_world(app.world_mut()));
    assert!(
        !links_path.exists(),
        "undo removes the file the first placement made"
    );

    // Refusals.
    let err = call(
        &mut app,
        "editor.nav_place_link",
        json!({ "path": dir.join("links.ron").display().to_string(), "from": [0, 0, 0], "to": [1, 0, 0] }),
    )
    .expect_err("not a .navlinks.ron path");
    assert_eq!(code(&err), Some("nav_tool_path"));
    let err = call(
        &mut app,
        "editor.nav_place_link",
        json!({ "path": links_path.display().to_string(), "from": [0, 0, 0], "to": [1, 0, 0], "radius": 0.0 }),
    )
    .expect_err("invalid link");
    assert_eq!(code(&err), Some("nav_invalid_link"));
    std::fs::write(&links_path, "(format_version: 9, links: [])").expect("write");
    let err = call(
        &mut app,
        "editor.nav_place_link",
        json!({ "path": links_path.display().to_string(), "from": [0, 0, 0], "to": [1, 0, 0] }),
    )
    .expect_err("a newer file");
    assert_eq!(code(&err), Some("nav_link_version"));
    let err = call(
        &mut app,
        "editor.nav_place_link",
        json!({ "path": "level.navlinks.ron", "from": [0, 0, 0], "to": [1, 0, 0] }),
    )
    .expect_err("relative with no project");
    assert_eq!(code(&err), Some("nav_tool_path"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_collider_triangle_takes_an_area_paint() {
    use regia_framework::nav_world::{NavPaintedTriangle, NavTrianglePaint};
    let mut app = edit_app();
    let floor = app
        .world_mut()
        .spawn((
            regia_scene::prelude::Transform::default(),
            regia_physics::RigidBody::static_body(),
            regia_physics::Collider {
                shape: regia_physics::ColliderShape::Box {
                    half_extents: Vec3::new(4.0, 0.5, 4.0),
                },
                ..regia_physics::Collider::default()
            },
        ))
        .id();
    let bare = app
        .world_mut()
        .spawn(regia_scene::prelude::Transform::default())
        .id();
    let no_body = app
        .world_mut()
        .spawn((
            regia_scene::prelude::Transform::default(),
            regia_physics::Collider {
                shape: regia_physics::ColliderShape::Box {
                    half_extents: Vec3::new(4.0, 0.5, 4.0),
                },
                ..regia_physics::Collider::default()
            },
        ))
        .id();
    let dynamic_body = app
        .world_mut()
        .spawn((
            regia_scene::prelude::Transform::default(),
            regia_physics::RigidBody::default(),
            regia_physics::Collider {
                shape: regia_physics::ColliderShape::Box {
                    half_extents: Vec3::new(4.0, 0.5, 4.0),
                },
                ..regia_physics::Collider::default()
            },
        ))
        .id();
    let sensor = app
        .world_mut()
        .spawn((
            regia_scene::prelude::Transform::default(),
            regia_physics::RigidBody::static_body(),
            regia_physics::Collider {
                shape: regia_physics::ColliderShape::Box {
                    half_extents: Vec3::new(4.0, 0.5, 4.0),
                },
                sensor: true,
                ..regia_physics::Collider::default()
            },
        ))
        .id();
    let depth = app.world().resource::<UndoStack>().undo_depth();
    let reply = call(
        &mut app,
        "editor.nav_paint_triangle",
        json!({ "entity": floor.to_bits(), "triangle": 3, "area": 9 }),
    )
    .expect("painted");
    assert_eq!(reply["painted"], 1);
    assert_eq!(reply["undo_depth"], depth + 1);
    // Painting the same triangle again replaces its row; another triangle adds one.
    call(
        &mut app,
        "editor.nav_paint_triangle",
        json!({ "entity": floor.to_bits(), "triangle": 3, "area": 4 }),
    )
    .expect("repainted");
    call(
        &mut app,
        "editor.nav_paint_triangle",
        json!({ "entity": floor.to_bits(), "triangle": 11, "area": 1 }),
    )
    .expect("painted");
    assert_eq!(
        app.world()
            .get::<NavTrianglePaint>(floor)
            .map(|p| p.triangles.clone()),
        Some(vec![
            NavPaintedTriangle { triangle: 3, area: 4 },
            NavPaintedTriangle {
                triangle: 11,
                area: 1
            },
        ])
    );
    assert!(regia_editor::command::undo_world(app.world_mut()));
    assert_eq!(
        app.world()
            .get::<NavTrianglePaint>(floor)
            .map(|p| p.triangles.len()),
        Some(1),
        "undo takes the last row back"
    );
    for (params, want) in [
        (
            json!({ "entity": floor.to_bits(), "triangle": 12, "area": 1 }),
            "nav_tool_triangle",
        ),
        (
            json!({ "entity": floor.to_bits(), "triangle": 0, "area": 64 }),
            "nav_tool_area",
        ),
        (
            json!({ "entity": bare.to_bits(), "triangle": 0, "area": 1 }),
            "nav_tool_no_collider",
        ),
        (
            json!({ "entity": no_body.to_bits(), "triangle": 0, "area": 1 }),
            "nav_tool_no_collider",
        ),
        (
            json!({ "entity": dynamic_body.to_bits(), "triangle": 0, "area": 1 }),
            "nav_tool_no_collider",
        ),
        (
            json!({ "entity": sensor.to_bits(), "triangle": 0, "area": 1 }),
            "nav_tool_no_collider",
        ),
    ] {
        let err = call(&mut app, "editor.nav_paint_triangle", params).expect_err("refused");
        assert_eq!(code(&err), Some(want));
    }
    let no_body_err = call(
        &mut app,
        "editor.nav_paint_triangle",
        json!({ "entity": no_body.to_bits(), "triangle": 0, "area": 1 }),
    )
    .expect_err("collider without static body refused");
    assert!(
        no_body_err.message.to_ascii_lowercase().contains("static"),
        "expected message mentioning static body, got: {}",
        no_body_err.message
    );
    assert!(app.world().get::<NavTrianglePaint>(no_body).is_none());
    assert!(app.world().get::<NavTrianglePaint>(dynamic_body).is_none());
    assert!(app.world().get::<NavTrianglePaint>(sensor).is_none());
}
