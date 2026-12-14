// SPDX-License-Identifier: MPL-2.0
//! Pick and the free camera in a separate-process Game tab, against a fake running game.

use std::sync::{Arc, Mutex};

use regia_app::prelude::App;

use super::*;
use crate::canvas_keys::test_input::frame;
use crate::pie_process_view::{GameViews, game_tab};
use crate::remote_world::RemoteWorld;

/// The game camera of the fake game.
const GAME_CAMERA: u64 = 50;

/// The entity the fake game answers for `scene.spawn`.
const SPAWNED: u64 = 900;

/// A running game: `rows` its tree, `under` what the camera ray meets nearest first, `top` what
/// the picking buffer holds (none: the game has no buffer).
struct GameRuntime {
    rows: Vec<(u64, &'static str, Option<u64>)>,
    under: Vec<u64>,
    top: Option<u64>,
    calls: Vec<(String, Value)>,
}

impl GameRuntime {
    fn name(&self, entity: u64) -> Option<&'static str> {
        self.rows.iter().find(|r| r.0 == entity).map(|r| r.1)
    }
}

impl RemoteTransport for Arc<Mutex<GameRuntime>> {
    fn call(&mut self, method: &str, params: Value) -> Result<Value, RemoteError> {
        let mut rt = self
            .lock()
            .map_err(|_| RemoteError::Connection("poisoned".into()))?;
        rt.calls.push((method.to_owned(), params.clone()));
        match method {
            "scene.query_entities" => Ok(json!({ "entities": rt.rows.iter().map(|(e, n, p)| json!({
                "entity": e, "name": n, "kind": null, "parent": p })).collect::<Vec<_>>() })),
            "seeing.pick_entity" => match rt.top {
                Some(entity) => Ok(json!({ "entity": entity })),
                None => Err(RemoteError::Refused("no picking buffer".into())),
            },
            "camera.raycast" => {
                let mut answer = json!({ "camera": GAME_CAMERA, "origin": [0.0, 2.0, 10.0], "direction": [0.0, 0.0, -1.0] });
                if params.get("ray_only").and_then(Value::as_bool) == Some(true) {
                    return Ok(answer);
                }
                let skip: Vec<u64> = params
                    .get("skip")
                    .and_then(Value::as_array)
                    .map(|l| l.iter().filter_map(Value::as_u64).collect())
                    .unwrap_or_default();
                let hit = rt
                    .under
                    .iter()
                    .enumerate()
                    .find(|(_, e)| !skip.contains(e))
                    .map(|(i, e)| {
                        json!({ "entity": e, "name": rt.name(*e), "distance": i as f64 + 1.0, "point": [0.0, 0.0, 0.0] })
                    });
                answer["hit"] = hit.unwrap_or(Value::Null);
                Ok(answer)
            }
            "scene.get_entity" => {
                let id = params["entity"].as_u64().unwrap_or(0);
                let components = if id == GAME_CAMERA {
                    json!({ "Camera": { "type": "regia_render::camera::Camera",
                        "value": { "fov_y": 1.0, "order": 2, "near": 0.1, "far": 500.0 } } })
                } else {
                    json!({})
                };
                Ok(json!({ "entity": id, "components": components }))
            }
            "scene.spawn" => Ok(json!({ "entity": SPAWNED })),
            "scene.apply_edits" => Ok(json!({ "applied": 1 })),
            "scene.despawn" => Ok(json!({ "despawned": params["entity"] })),
            other => Err(RemoteError::Refused(format!("unknown {other}"))),
        }
    }
}

/// The tree every test shows: a level holding a barrel, a floor, a crate and a sprite.
fn rows() -> Vec<(u64, &'static str, Option<u64>)> {
    vec![
        (1, "Level", None),
        (10, "Barrel", Some(1)),
        (11, "Floor", Some(1)),
        (12, "Crate", None),
        (13, "Sprite", Some(1)),
    ]
}

/// An edit world showing the fake game as the remote world's source, the server's Game tab open
/// and its tools talking to the same game.
fn world_with_game(label: &str, under: Vec<u64>, top: Option<u64>) -> (App, Arc<Mutex<GameRuntime>>) {
    let dir = regia_test_utils::unique_temp_dir(label);
    std::fs::create_dir_all(&dir).unwrap_or_else(|e| panic!("dir: {e}"));
    let mut app = App::new();
    app.add_plugins(regia_scene::ScenePlugin);
    let runtime = Arc::new(Mutex::new(GameRuntime {
        rows: rows(),
        under,
        top,
        calls: Vec::new(),
    }));
    let world = app.world_mut();
    world.insert_resource(crate::theme::ThemeTokens::regia_default());
    let id = remote_world::attach(world, "Fake game", dir.join("agent-never-read"));
    remote_world::select_source(world, &id).unwrap_or_else(|e| panic!("listed: {}", e.message));
    world
        .resource_mut::<RemoteWorld>()
        .set_transport(&id, Box::new(runtime.clone()));
    remote_world::refresh(world, true);
    let mut views = GameViews::default();
    views.read_os_pads = false;
    views.insert_for_test(ProcessRole::Server);
    world.insert_resource(views);
    let mut tools = GameTools::default();
    tools.set_transport(ProcessRole::Server, &id, Box::new(runtime.clone()));
    world.insert_resource(tools);
    (app, runtime)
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

fn center_of(update: &egui::accesskit::TreeUpdate, matches: impl Fn(&str) -> bool) -> Option<egui::Pos2> {
    update
        .nodes
        .iter()
        .filter(|(_, n)| n.label().is_some_and(&matches))
        .filter_map(|(_, n)| n.bounds())
        .next()
        .map(|b| egui::pos2(((b.x0 + b.x1) / 2.0) as f32, ((b.y0 + b.y1) / 2.0) as f32))
}

/// Clicks `at` with the primary button over three frames (move, press, release).
fn click(ctx: &egui::Context, size: [f32; 2], at: egui::Pos2, draw: &mut dyn FnMut(&mut egui::Ui)) {
    let button = |pressed| egui::Event::PointerButton {
        pos: at,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: egui::Modifiers::default(),
    };
    frame(ctx, size, vec![egui::Event::PointerMoved(at)], &mut *draw);
    frame(ctx, size, vec![button(true)], &mut *draw);
    frame(ctx, size, vec![button(false)], &mut *draw);
}

fn is_picture(label: &str) -> bool {
    label.contains("picture; focus it")
}

/// Waits for the server tools' job in flight (the connection's thread answers it).
fn settle(world: &mut World) {
    world
        .resource_mut::<GameTools>()
        .settle(ProcessRole::Server)
        .unwrap_or_else(|e| panic!("settle: {e}"));
}

fn tools(world: &World) -> &ProcessTools {
    world
        .resource::<GameTools>()
        .get(ProcessRole::Server)
        .unwrap_or_else(|| panic!("server tools"))
}

/// PIE-04: with Pick on, a click on the Game tab's picture asks the game what lies under the
/// cursor and selects that row in the remote world; the click does not reach the game.
#[test]
fn a_click_in_the_game_view_selects_the_remote_row() {
    let (mut app, rt) = world_with_game("game-pick-click", vec![10, 11], None);
    let world = app.world_mut();
    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    ctx.all_styles_mut(|style| style.animation_time = 0.0);
    let size = [800.0, 600.0];
    let mut draw = |ui: &mut egui::Ui| {
        egui::CentralPanel::default().show(ui, |ui| game_tab(ui, world, ProcessRole::Server));
    };
    let update = frame(&ctx, size, vec![], &mut draw);
    assert!(
        crate::a11y_audit::unnamed_widgets(&update).is_empty(),
        "{:?}",
        crate::a11y_audit::unnamed_widgets(&update)
    );
    let pick_label = crate::agent_parity::GAME_PICK.label_text();
    let pick = center_of(&update, |l| l == pick_label)
        .unwrap_or_else(|| panic!("a Pick toggle: {:?}", crate::a11y_audit::widget_names(&update)));
    let picture = center_of(&update, is_picture).unwrap_or_else(|| panic!("the picture"));
    click(&ctx, size, pick, &mut draw);
    click(&ctx, size, picture, &mut draw);
    drop(draw);
    settle(world);
    assert_eq!(
        tools(world).last_pick.as_ref().map(|p| p.hits.len()),
        Some(2),
        "the ray met the barrel, then the floor behind it"
    );
    // Two hits overlap: the list is open; after its area settles, choosing the first (nearest)
    // selects it.
    let mut draw = |ui: &mut egui::Ui| {
        egui::CentralPanel::default().show(ui, |ui| game_tab(ui, world, ProcessRole::Server));
    };
    frame(&ctx, size, vec![], &mut draw);
    let update = frame(&ctx, size, vec![], &mut draw);
    let barrel = center_of(&update, |l| l.starts_with("Barrel"))
        .unwrap_or_else(|| panic!("the overlap list: {:?}", crate::a11y_audit::widget_names(&update)));
    click(&ctx, size, barrel, &mut draw);
    frame(&ctx, size, vec![], &mut draw);
    drop(draw);
    assert_eq!(world.resource::<RemoteWorld>().selection, vec![10]);
    assert!(tools(world).choices.is_none(), "choosing closes the list");
    assert!(
        !world
            .resource::<GameViews>()
            .get(ProcessRole::Server)
            .is_some_and(|v| v.input_focus),
        "Pick keeps pad focus off the game too"
    );
    let calls = rt.lock().unwrap_or_else(|e| panic!("{e}")).calls.clone();
    let cast = calls
        .iter()
        .find(|(m, _)| m == "camera.raycast")
        .map(|(_, p)| p.clone())
        .unwrap_or_else(|| panic!("a raycast: {calls:?}"));
    let u = cast["u"].as_f64().unwrap_or(-1.0);
    let v = cast["v"].as_f64().unwrap_or(-1.0);
    assert!(
        (u - 0.5).abs() < 0.02 && (v - 0.5).abs() < 0.02,
        "the picture's center: {cast}"
    );
    // Pressing Escape closes an open overlap list without changing the remote selection.
    let mut draw = |ui: &mut egui::Ui| {
        egui::CentralPanel::default().show(ui, |ui| game_tab(ui, world, ProcessRole::Server));
    };
    click(&ctx, size, picture, &mut draw);
    drop(draw);
    settle(world);
    assert!(tools(world).choices.is_some(), "second click reopens the list");
    let mut draw = |ui: &mut egui::Ui| {
        egui::CentralPanel::default().show(ui, |ui| game_tab(ui, world, ProcessRole::Server));
    };
    frame(&ctx, size, vec![], &mut draw);
    frame(
        &ctx,
        size,
        vec![crate::canvas_keys::test_input::key(
            egui::Key::Escape,
            egui::Modifiers::default(),
        )],
        &mut draw,
    );
    drop(draw);
    assert!(tools(world).choices.is_none(), "Escape closes the overlap list");
    assert_eq!(world.resource::<RemoteWorld>().selection, vec![10]);

    let forwarded = world
        .resource::<GameViews>()
        .get(ProcessRole::Server)
        .map_or(0, |v| v.forwarded);
    assert_eq!(forwarded, 0, "Pick keeps the clicks from the game");
}

/// PIE-04: a single hit is selected at once; entities locked in the edit world are skipped and
/// counted; the picking buffer's answer (a flat sprite) comes first; the agent route chooses
/// among overlapping hits and refuses bad input with documented codes.
#[test]
fn overlapping_hits_open_a_list_and_locked_entities_are_skipped() {
    let (mut app, rt) = world_with_game("game-pick-locked", vec![12, 11], None);
    let world = app.world_mut();
    world.spawn((Name::new("Crate"), crate::viewport_ops::EditorLocked));
    assert_eq!(locked_paths(world), HashSet::from(["Crate".to_owned()]));

    // The UI: the crate in front is locked, so the floor is the one hit and is selected at once.
    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    ctx.all_styles_mut(|style| style.animation_time = 0.0);
    let size = [800.0, 600.0];
    let mut draw = |ui: &mut egui::Ui| {
        egui::CentralPanel::default().show(ui, |ui| game_tab(ui, world, ProcessRole::Server));
    };
    let update = frame(&ctx, size, vec![], &mut draw);
    let pick_label = crate::agent_parity::GAME_PICK.label_text();
    let pick = center_of(&update, |l| l == pick_label).unwrap_or_else(|| panic!("a Pick toggle"));
    let picture = center_of(&update, is_picture).unwrap_or_else(|| panic!("the picture"));
    click(&ctx, size, pick, &mut draw);
    click(&ctx, size, picture, &mut draw);
    drop(draw);
    settle(world);
    let outcome = tools(world).last_pick.clone().unwrap_or_default();
    assert_eq!(
        outcome.hits.iter().map(|h| h.entity).collect::<Vec<_>>(),
        vec![11]
    );
    assert_eq!(outcome.skipped_locked, 1);
    assert!(tools(world).choices.is_none(), "one hit opens no list");
    let mut draw = |ui: &mut egui::Ui| {
        egui::CentralPanel::default().show(ui, |ui| game_tab(ui, world, ProcessRole::Server));
    };
    frame(&ctx, size, vec![], &mut draw);
    drop(draw);
    assert_eq!(world.resource::<RemoteWorld>().selection, vec![11]);

    // The agent route, with the picking buffer holding a sprite drawn over everything.
    {
        let mut rt = rt.lock().unwrap_or_else(|e| panic!("{e}"));
        rt.under = vec![12, 10, 11];
        rt.top = Some(13);
        rt.calls.clear();
    }
    let answer = editor_game_pick(
        world,
        &json!({ "process": "server", "u": 0.5, "v": 0.25, "width": 640, "height": 360 }),
    )
    .unwrap_or_else(|e| panic!("game_pick: {}", e.message));
    let hits: Vec<u64> = answer["hits"]
        .as_array()
        .map(|l| l.iter().filter_map(|h| h["entity"].as_u64()).collect())
        .unwrap_or_default();
    assert_eq!(hits, vec![13, 10, 11], "{answer}");
    assert_eq!(answer["hits"][0]["via"], "buffer");
    assert_eq!(answer["hits"][1]["via"], "ray");
    assert_eq!(answer["skipped_locked"], 1);
    assert_eq!(answer["selected"], json!([13]));
    assert_eq!(world.resource::<RemoteWorld>().selection, vec![13]);
    let buffer_read = rt
        .lock()
        .unwrap_or_else(|e| panic!("{e}"))
        .calls
        .iter()
        .find(|(m, _)| m == "seeing.pick_entity")
        .map(|(_, p)| p.clone());
    assert_eq!(buffer_read, Some(json!({ "x": 320.0, "y": 90.0 })));
    let chosen = editor_game_pick(
        world,
        &json!({ "process": "server", "u": 0.5, "v": 0.25, "width": 640, "height": 360, "choose": 2 }),
    )
    .unwrap_or_else(|e| panic!("game_pick choose: {}", e.message));
    assert_eq!(chosen["selected"], json!([11]));
    assert_eq!(world.resource::<RemoteWorld>().selection, vec![11]);

    let mut code = |params: Value| {
        editor_game_pick(world, &params)
            .map(|_| ())
            .map_err(|e| code_of(&e))
    };
    assert_eq!(
        code(json!({ "process": "nobody", "u": 0.5, "v": 0.5 })),
        Err(codes::BAD_PROCESS.to_owned())
    );
    assert_eq!(
        code(json!({ "process": "server", "u": 1.5, "v": 0.5 })),
        Err(codes::BAD_POINT.to_owned())
    );
    assert_eq!(
        code(json!({ "process": "client 3", "u": 0.5, "v": 0.5 })),
        Err(codes::NO_PROCESS.to_owned())
    );
    assert_eq!(
        code(json!({ "process": "server", "u": 0.5, "v": 0.5, "choose": 9 })),
        Err(codes::BAD_CHOICE.to_owned())
    );
}

/// PIE-04: the Free camera toggle spawns an editor camera over the game camera (its `Camera`
/// copied with a higher order, placed at the game camera's eye), moves it, and despawns it when
/// toggled off; the agent route does the same.
#[test]
fn the_free_camera_spawns_over_the_game_camera_and_toggles_off() {
    let (mut app, rt) = world_with_game("game-free-camera", vec![], None);
    let world = app.world_mut();
    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    ctx.all_styles_mut(|style| style.animation_time = 0.0);
    let size = [800.0, 600.0];
    let mut draw = |ui: &mut egui::Ui| {
        egui::CentralPanel::default().show(ui, |ui| game_tab(ui, world, ProcessRole::Server));
    };
    let update = frame(&ctx, size, vec![], &mut draw);
    let label = crate::agent_parity::GAME_FREE_CAMERA.label_text();
    let toggle = center_of(&update, |l| l == label).unwrap_or_else(|| {
        panic!(
            "a Free camera toggle: {:?}",
            crate::a11y_audit::widget_names(&update)
        )
    });
    click(&ctx, size, toggle, &mut draw);
    drop(draw);
    settle(world);
    let free = tools(world)
        .free
        .unwrap_or_else(|| panic!("the free camera is on: {:?}", tools(world).status));
    assert_eq!((free.entity, free.game_camera), (SPAWNED, GAME_CAMERA));
    assert!(
        tools(world).holds_input(),
        "the game gets no input while it flies"
    );
    let spawn = rt
        .lock()
        .unwrap_or_else(|e| panic!("{e}"))
        .calls
        .iter()
        .find(|(m, _)| m == "scene.spawn")
        .map(|(_, p)| p.clone())
        .unwrap_or_else(|| panic!("a spawn"));
    assert_eq!(spawn["name"], FREE_CAMERA_NAME);
    assert_eq!(
        spawn["components"]["regia_render::camera::Camera"]["order"],
        json!(2 + FREE_CAMERA_ORDER_OFFSET)
    );
    assert_eq!(
        spawn["components"]["regia_render::camera::Camera"]["far"],
        json!(500.0)
    );
    let registry = world.resource::<AppTypeRegistry>().clone();
    let at_eye = FlyPose::looking(Vec3::new(0.0, 2.0, 10.0), Vec3::NEG_Z);
    assert_eq!(
        spawn["components"][TRANSFORM_KEY],
        transform_json(&registry.read(), &at_eye.transform()).unwrap_or_else(|e| panic!("{e}"))
    );

    // Toggle off from the toolbar: the camera is despawned.
    let mut draw = |ui: &mut egui::Ui| {
        egui::CentralPanel::default().show(ui, |ui| game_tab(ui, world, ProcessRole::Server));
    };
    click(&ctx, size, toggle, &mut draw);
    drop(draw);
    settle(world);
    assert!(tools(world).free.is_none(), "toggled off");
    assert!(
        rt.lock()
            .unwrap_or_else(|e| panic!("{e}"))
            .calls
            .iter()
            .any(|(m, p)| m == "scene.despawn" && p["entity"] == SPAWNED),
        "the camera is despawned"
    );

    // The agent route: on, fly forward 2 s at 5 m/s, off.
    let on = editor_game_free_camera(world, &json!({ "process": "server", "on": true }))
        .unwrap_or_else(|e| panic!("on: {}", e.message));
    assert_eq!(on["on"], true);
    assert_eq!(on["entity"], SPAWNED);
    rt.lock().unwrap_or_else(|e| panic!("{e}")).calls.clear();
    let moved = editor_game_free_camera(
        world,
        &json!({ "process": "server", "move": { "forward": 1.0, "dt": 2.0 } }),
    )
    .unwrap_or_else(|e| panic!("move: {}", e.message));
    let eye: Vec<f64> = moved["eye"]
        .as_array()
        .map(|l| l.iter().filter_map(Value::as_f64).collect())
        .unwrap_or_default();
    assert_eq!(eye.len(), 3);
    assert!(
        (eye[0]).abs() < 1e-4 && (eye[1] - 2.0).abs() < 1e-4 && eye[2].abs() < 1e-4,
        "{moved}"
    );
    let edits: Vec<Value> = rt
        .lock()
        .unwrap_or_else(|e| panic!("{e}"))
        .calls
        .iter()
        .filter(|(m, _)| m == "scene.apply_edits")
        .map(|(_, p)| p.clone())
        .collect();
    assert_eq!(edits.len(), 1, "one pose update: {edits:?}");
    assert_eq!(edits[0]["edits"][0]["entity"], SPAWNED);
    assert_eq!(edits[0]["edits"][0]["component"], TRANSFORM_KEY);
    let off = editor_game_free_camera(world, &json!({ "process": "server", "on": false }))
        .unwrap_or_else(|e| panic!("off: {}", e.message));
    assert_eq!(off["on"], false);
    let mut code = |params: Value| {
        editor_game_free_camera(world, &params)
            .map(|_| ())
            .map_err(|e| code_of(&e))
    };
    assert_eq!(
        code(json!({ "process": "server", "move": { "forward": 1.0 } })),
        Err(codes::CAMERA_OFF.to_owned())
    );
    assert_eq!(
        code(json!({ "process": "server", "move": { "forward": 3.0 } })),
        Err(codes::BAD_MOVE.to_owned())
    );
}

/// PIE-04: a game with no camera refuses the free camera with a documented code.
#[test]
fn the_free_camera_needs_a_game_camera() {
    struct NoCamera;
    impl RemoteTransport for NoCamera {
        fn call(&mut self, method: &str, _: Value) -> Result<Value, RemoteError> {
            match method {
                "camera.raycast" => Err(RemoteError::Refused("no camera".into())),
                _ => Ok(json!({ "entities": [] })),
            }
        }
    }
    let mut app = App::new();
    app.add_plugins(regia_scene::ScenePlugin);
    let world = app.world_mut();
    let mut tools = GameTools::default();
    tools.set_transport(ProcessRole::Client(1), "attached-0", Box::new(NoCamera));
    world.insert_resource(tools);
    let err = editor_game_free_camera(world, &json!({ "process": "client 1", "on": true }))
        .map(|_| ())
        .map_err(|e| code_of(&e));
    assert_eq!(err, Err(codes::NO_CAMERA.to_owned()));
}

/// The free camera's motion: turns first, moves along the turned view, does not speed up on
/// diagonals, stops short of straight up, and `looking` inverts `forward`.
#[test]
fn the_free_camera_flies_along_its_view() {
    let start = FlyPose {
        eye: Vec3::ZERO,
        yaw: 0.0,
        pitch: 0.0,
    };
    let ahead = fly(
        start,
        FlyInput {
            forward: 1.0,
            ..Default::default()
        },
        2.0,
        0.5,
    );
    assert!(
        (ahead.eye - Vec3::new(0.0, 0.0, -1.0)).length() < 1e-5,
        "{ahead:?}"
    );
    let left_turn = fly(
        start,
        FlyInput {
            forward: 1.0,
            yaw: std::f32::consts::FRAC_PI_2,
            ..Default::default()
        },
        1.0,
        1.0,
    );
    assert!(
        (left_turn.eye - Vec3::new(-1.0, 0.0, 0.0)).length() < 1e-5,
        "{left_turn:?}"
    );
    let diagonal = fly(
        start,
        FlyInput {
            forward: 1.0,
            right: 1.0,
            up: 1.0,
            ..Default::default()
        },
        1.0,
        1.0,
    );
    assert!((diagonal.eye.length() - 1.0).abs() < 1e-5, "{diagonal:?}");
    let up = fly(
        start,
        FlyInput {
            pitch: 10.0,
            ..Default::default()
        },
        1.0,
        1.0,
    );
    assert!(up.pitch < std::f32::consts::FRAC_PI_2, "{up:?}");
    assert_eq!(fly(start, FlyInput::default(), 5.0, 1.0), start);
    for direction in [Vec3::new(1.0, 0.5, -2.0), Vec3::new(-3.0, -1.0, 0.5), Vec3::NEG_Z] {
        let pose = FlyPose::looking(Vec3::ONE, direction);
        assert!(
            (pose.forward() - direction.normalize()).length() < 1e-4,
            "{direction:?} → {:?}",
            pose.forward()
        );
    }
}

/// The tools' error codes are lowercase ASCII and each is documented on the book page.
#[test]
fn game_tool_codes_are_documented() {
    let page = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../book/agents/live-edit.md"
    ))
    .unwrap_or_else(|e| panic!("the book page: {e}"));
    for code in codes::ALL {
        assert!(
            code.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'),
            "{code}"
        );
        assert!(page.contains(code), "book/agents/live-edit.md documents {code}");
    }
}
