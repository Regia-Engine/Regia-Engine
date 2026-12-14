// SPDX-License-Identifier: MPL-2.0
//! Branch actions of the remote world: Copy path, Save branch as prefab, the row menu and the
//! lost-on-stop notice.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use regia_app::prelude::App;
use regia_core::math::Vec3;
use regia_ecs::reflect::serde::TypedReflectSerializer;
use regia_scene::prefab::PrefabLibrary;

use super::*;

/// A running game for the branch actions: entities `(id, name, parent, components)` where
/// `components` is the `scene.get_entity` map the runtime answers.
struct BranchRuntime {
    entities: Vec<(u64, String, Option<u64>, Value)>,
    calls: Vec<String>,
}

impl RemoteTransport for Arc<Mutex<BranchRuntime>> {
    fn call(&mut self, method: &str, params: Value) -> Result<Value, RemoteError> {
        let mut rt = self
            .lock()
            .map_err(|_| RemoteError::Connection("poisoned".into()))?;
        rt.calls.push(method.to_owned());
        match method {
            "scene.query_entities" => Ok(json!({ "entities": rt.entities.iter().map(|(e, n, p, _)| json!({
                "entity": e, "name": n, "kind": null, "parent": p })).collect::<Vec<_>>() })),
            "scene.get_entity" => {
                let id = params["entity"].as_u64().unwrap_or(0);
                rt.entities
                    .iter()
                    .find(|(e, ..)| *e == id)
                    .map(|(_, _, _, c)| json!({ "entity": id, "components": c }))
                    .ok_or_else(|| RemoteError::Refused("no such entity".into()))
            }
            other => Err(RemoteError::Refused(format!("unknown {other}"))),
        }
    }
}

/// The JSON a runtime writes for `transform` (`scene.get_entity`'s plain reflect serializer).
fn transform_json(world: &World, transform: &Transform) -> Value {
    let registry = world.resource::<AppTypeRegistry>().read();
    serde_json::to_value(TypedReflectSerializer::new(
        transform.as_partial_reflect(),
        &registry,
    ))
    .unwrap_or_else(|e| panic!("serialize: {e}"))
}

/// An edit world with a project, showing a fake runtime of `entities`.
fn world_with_runtime(
    label: &str,
    entities: impl FnOnce(&World) -> Vec<(u64, String, Option<u64>, Value)>,
) -> (App, PathBuf, Arc<Mutex<BranchRuntime>>) {
    let dir = regia_test_utils::unique_temp_dir(label);
    std::fs::create_dir_all(dir.join("assets")).unwrap_or_else(|e| panic!("dir: {e}"));
    let mut app = App::new();
    app.add_plugins(regia_scene::ScenePlugin);
    app.world_mut().insert_resource(crate::agent_ext::EditorProject {
        root: Some(dir.clone()),
    });
    let runtime = Arc::new(Mutex::new(BranchRuntime {
        entities: entities(app.world()),
        calls: Vec::new(),
    }));
    let world = app.world_mut();
    let id = remote_world::attach(world, "Fake game", dir.join("agent-never-read"));
    remote_world::select_source(world, &id).unwrap_or_else(|e| panic!("listed: {}", e.message));
    world
        .resource_mut::<RemoteWorld>()
        .set_transport(&id, Box::new(runtime.clone()));
    remote_world::refresh(world, true);
    (app, dir, runtime)
}

/// A small tree: Level / Cart / Wheel, with Cart named with a `/`.
fn tree(_: &World) -> Vec<(u64, String, Option<u64>, Value)> {
    vec![
        (1, "Level".into(), None, json!({})),
        (2, "Cart/A".into(), Some(1), json!({})),
        (3, "Wheel".into(), Some(2), json!({})),
        (4, String::new(), Some(2), json!({})),
    ]
}

/// The agent error code of `err`.
fn code_of(err: &RpcError) -> String {
    err.data
        .as_ref()
        .and_then(|d| d.get("code"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

fn row(entity: u64, name: &str, parent: Option<u64>) -> RemoteRow {
    RemoteRow {
        entity,
        name: Some(name.to_owned()),
        kind: None,
        parent,
    }
}

/// PIE-10: Copy path names the entity from its root down; the agent route answers the same path
/// from the running game's tree.
#[test]
fn copy_path_names_the_branch_from_the_root() {
    let rows = vec![
        row(1, "Level", None),
        row(2, "Cart/A", Some(1)),
        row(3, "Wheel", Some(2)),
        row(4, "", Some(2)),
    ];
    assert_eq!(remote_path(&rows, 1).as_deref(), Some("Level"));
    assert_eq!(remote_path(&rows, 3).as_deref(), Some("Level/Cart\\/A/Wheel"));
    assert_eq!(remote_path(&rows, 4).as_deref(), Some("Level/Cart\\/A/Entity 4"));
    assert_eq!(remote_path(&rows, 99), None);
    let (ids, truncated) = branch(&rows, 2);
    assert_eq!(ids, vec![2, 3, 4], "parents first");
    assert!(!truncated);

    let (mut app, _dir, _rt) = world_with_runtime("remote-branch-copy", tree);
    let world = app.world_mut();
    let answer = editor_remote_copy_path(world, &json!({ "entity": 3 }))
        .unwrap_or_else(|e| panic!("copy path: {}", e.message));
    assert_eq!(answer, json!({ "entity": 3, "path": "Level/Cart\\/A/Wheel" }));
    let missing = editor_remote_copy_path(world, &json!({ "entity": 77 })).map(|_| ());
    assert_eq!(
        missing.map_err(|e| code_of(&e)),
        Err(codes::NOT_LISTED.to_owned())
    );
}

/// PIE-10: Save branch as prefab reads the live branch and writes it through the prefab writer:
/// the file and its `.meta` exist, the library holds the template, parents are mapped, the
/// root's `Transform` is the identity, a child keeps its own, and what the editor cannot rebuild
/// is reported.
#[test]
fn saving_a_remote_branch_writes_a_prefab_through_the_prefab_writer() {
    let child_pose = Transform {
        translation: Vec3::new(7.5, 0.25, -2.0),
        ..Default::default()
    };
    let root_pose = Transform {
        translation: Vec3::new(40.0, 0.0, 12.0),
        ..Default::default()
    };
    let (mut app, dir, rt) = world_with_runtime("remote-branch-save", |world| {
        vec![
            (1, "Level".into(), None, json!({})),
            (
                2,
                "Cart".into(),
                Some(1),
                json!({
                    "Transform": { "type": TRANSFORM_KEY, "value": transform_json(world, &root_pose) },
                    "GlobalTransform": { "type": "regia_scene::transform::GlobalTransform", "value": {} },
                    "Gear": { "type": "game::Gear", "value": { "teeth": 12 } },
                    "Secret": { "type": "game::Secret", "reflected": false },
                }),
            ),
            (
                3,
                "Wheel".into(),
                Some(2),
                json!({
                    "Transform": { "type": TRANSFORM_KEY, "value": transform_json(world, &child_pose) },
                }),
            ),
        ]
    });
    let world = app.world_mut();
    let answer = editor_remote_save_prefab(world, &json!({ "entity": 2 }))
        .unwrap_or_else(|e| panic!("save: {} ({})", e.message, code_of(&e)));
    assert_eq!(answer["path"], json!("assets/prefabs/cart.prefab.ron"));
    assert_eq!(answer["entities"], json!(2));
    assert_eq!(answer["truncated"], json!(false));
    let skipped: Vec<&str> = answer["skipped"]
        .as_array()
        .map(|a| a.iter().filter_map(|s| s["component"].as_str()).collect())
        .unwrap_or_default();
    assert_eq!(skipped, vec!["Gear", "Secret"], "{answer}");

    let path = dir.join("assets/prefabs/cart.prefab.ron");
    assert!(path.exists(), "the prefab file");
    assert!(regia_asset::meta_path_for(&path).exists(), "its .meta");
    let asset: Guid = answer["asset"]
        .as_str()
        .and_then(|s| s.parse().ok())
        .unwrap_or_else(|| panic!("asset id in {answer}"));
    assert!(world.resource::<PrefabLibrary>().contains(asset), "registered");

    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read: {e}"));
    let file = SceneFile::from_ron_str(&text).unwrap_or_else(|e| panic!("parse: {e}"));
    assert_eq!(file.entities.len(), 2);
    let (root, wheel) = (&file.entities[0], &file.entities[1]);
    assert_eq!(root.name.as_deref(), Some("Cart"));
    assert_eq!(root.parent, None, "the branch root has no parent in the prefab");
    assert_eq!(wheel.parent, Some(root.guid));
    let registry = world.resource::<AppTypeRegistry>().clone();
    let identity = regia_ecs::serialize::ReflectCodec::new(&registry.read())
        .to_ron_typed(Transform::default().as_partial_reflect())
        .unwrap_or_else(|e| panic!("identity: {e}"));
    assert_eq!(
        root.components[TRANSFORM_KEY].get_ron().trim(),
        identity.trim(),
        "the root places at its instance"
    );
    let kept = wheel.components[TRANSFORM_KEY].get_ron();
    assert!(kept.contains("7.5") && kept.contains("-2.0"), "{kept}");
    assert_eq!(root.components.len(), 1, "derived components are never copied");

    let calls = rt.lock().map(|r| r.calls.clone()).unwrap_or_default();
    assert!(
        calls.iter().filter(|c| *c == "scene.get_entity").count() >= 2,
        "{calls:?}"
    );
    let again = editor_remote_save_prefab(
        world,
        &json!({ "entity": 2, "path": "assets/prefabs/cart.prefab.ron" }),
    );
    let reason = again.err().and_then(|e| {
        e.data
            .as_ref()
            .and_then(|d| d.get("reason"))
            .and_then(Value::as_str)
            .map(str::to_owned)
    });
    assert_eq!(
        reason.as_deref(),
        Some("prefab_create_exists"),
        "a save never overwrites"
    );
}

/// PIE-10: the remote Outliner's row menu offers Save branch as prefab and Copy path, Copy path
/// from the menu reports the copied path, and the panel shows the lost-on-stop notice.
#[test]
fn the_remote_outliner_row_menu_offers_branch_actions_and_the_notice() {
    use crate::canvas_keys::test_input::frame;
    let (mut app, _dir, _rt) = world_with_runtime("remote-branch-menu", tree);
    let world = app.world_mut();
    world.insert_resource(crate::theme::ThemeTokens::regia_default());
    let ctx = egui::Context::default();
    ctx.all_styles_mut(|style| style.animation_time = 0.0);
    let size = [600.0, 900.0];
    let mut draw = |ui: &mut egui::Ui| {
        egui::CentralPanel::default().show(ui, |ui| {
            let shown = remote_world::source_switch(ui, world, remote_world::Pane::Outliner);
            assert_eq!(shown, remote_world::Shown::Remote);
        });
    };
    frame(&ctx, size, vec![], &mut draw);
    let update = frame(&ctx, size, vec![], &mut draw);
    let labels = crate::a11y_audit::label_names(&update);
    assert!(
        labels.iter().any(|l| *l == lost_on_stop_notice()),
        "the notice: {labels:?}"
    );
    let center_of = |update: &egui::accesskit::TreeUpdate, name: &str| {
        update
            .nodes
            .iter()
            .filter(|(_, n)| n.label().is_some_and(|l| l.ends_with(name)))
            .filter_map(|(_, n)| n.bounds())
            .next()
            .map(|b| egui::pos2(((b.x0 + b.x1) / 2.0) as f32, ((b.y0 + b.y1) / 2.0) as f32))
    };
    let at = center_of(&update, "Wheel")
        .unwrap_or_else(|| panic!("a Wheel row: {:?}", crate::a11y_audit::widget_names(&update)));
    let button = |pos, button, pressed| egui::Event::PointerButton {
        pos,
        button,
        pressed,
        modifiers: egui::Modifiers::default(),
    };
    frame(&ctx, size, vec![egui::Event::PointerMoved(at)], &mut draw);
    frame(
        &ctx,
        size,
        vec![button(at, egui::PointerButton::Secondary, true)],
        &mut draw,
    );
    frame(
        &ctx,
        size,
        vec![button(at, egui::PointerButton::Secondary, false)],
        &mut draw,
    );
    let update = frame(&ctx, size, vec![], &mut draw);
    let names: Vec<String> = crate::a11y_audit::widget_names(&update)
        .into_iter()
        .map(|(_, name)| name)
        .collect();
    let save = crate::agent_parity::REMOTE_SAVE_PREFAB.label_text();
    let copy = crate::agent_parity::REMOTE_COPY_PATH.label_text();
    assert!(
        names.iter().filter(|n| **n == save).count() >= 2,
        "the row menu and the panel both offer {save}: {names:?}"
    );
    assert!(
        names.iter().filter(|n| **n == copy).count() >= 2,
        "the row menu and the panel both offer {copy}: {names:?}"
    );
    // The panel's button is disabled (no row is selected); pick the enabled item in the row menu.
    let item = update
        .nodes
        .iter()
        .filter(|(_, n)| n.label() == Some(copy.as_str()) && !n.is_disabled())
        .filter_map(|(_, n)| n.bounds())
        .next()
        .map(|b| egui::pos2(((b.x0 + b.x1) / 2.0) as f32, ((b.y0 + b.y1) / 2.0) as f32))
        .unwrap_or_else(|| panic!("the menu's Copy path"));
    frame(&ctx, size, vec![egui::Event::PointerMoved(item)], &mut draw);
    frame(
        &ctx,
        size,
        vec![button(item, egui::PointerButton::Primary, true)],
        &mut draw,
    );
    frame(
        &ctx,
        size,
        vec![button(item, egui::PointerButton::Primary, false)],
        &mut draw,
    );
    frame(&ctx, size, vec![], &mut draw);
    drop(draw);
    let status = world
        .get_resource::<BranchActions>()
        .and_then(|a| a.status.clone());
    assert_eq!(
        status,
        Some(Ok(tr!(
            "ed-remote-branch-copied",
            "Copied { $path }",
            path = "Level/Cart\\/A/Wheel"
        )))
    );
}

/// The branch actions' error codes are lowercase ASCII and each is documented on the book page.
#[test]
fn branch_codes_are_documented() {
    let page = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../book/agents/live-edit.md"
    ))
    .unwrap_or_else(|e| panic!("book page: {e}"));
    for code in codes::ALL {
        assert!(
            code.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'),
            "{code}"
        );
        assert!(page.contains(code), "book/agents/live-edit.md documents {code}");
    }
}
