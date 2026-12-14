// SPDX-License-Identifier: MPL-2.0
//! The Rig Graph panel through `editor.capture_panel { panel: "rig_graph" }` (spec 104 § 12.4,
//! ADR-10769, `book/agents/rig-graph.md`): the panel renders offscreen at the asked size, and a
//! moved effector shows in the next capture. Not a golden: the captures must decode to the asked
//! size and differ where the pose differs. With `REGIA_RIG_GRAPH_SHOTS=<dir>` the PNGs are written
//! there (atomically). Without a Vulkan adapter (`F0011`) the test says so and stops.

use regia_agent::extension::AgentExtension;
use regia_app::prelude::*;
use regia_core::math::Vec3;
use regia_editor::command::UndoStack;
use regia_editor::rig_graph_panel::{RigGraphEditor, move_control, new_document};
use serde_json::{Value, json};

fn app() -> App {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins);
    app.init_resource::<UndoStack>();
    regia_editor::agent_ext::install(app.world_mut());
    app.update();
    app
}

/// Calls an editor agent method by name; an error answers its `data.reason` (else `data.code`,
/// else the message).
fn call(world: &mut World, method: &str, params: Value) -> Result<Value, (String, Value)> {
    let extension = world.resource::<AgentExtension>().clone();
    let (_, handler) = extension
        .method(method)
        .unwrap_or_else(|| panic!("{method} is not registered"));
    handler(world, &params).map_err(|e| {
        let data = e.data.clone().unwrap_or(Value::Null);
        let code = data
            .get("reason")
            .or_else(|| data.get("code"))
            .and_then(Value::as_str)
            .map_or_else(|| e.message.clone(), str::to_owned);
        (code, data)
    })
}

fn capture(world: &mut World) -> Option<Value> {
    match call(
        world,
        "editor.capture_panel",
        json!({ "panel": "rig_graph", "width": 900, "height": 700 }),
    ) {
        Ok(shot) => Some(shot),
        Err((code, data)) if code == "F0011" || code == "editor_headless" => {
            eprintln!("no Vulkan adapter, screenshots not taken: {data}");
            None
        }
        Err((code, data)) => panic!("capture rig_graph: {code} {data}"),
    }
}

#[test]
fn rig_graph_panel_captures_offscreen_and_shows_a_moved_effector() {
    let mut app = app();
    let world = app.world_mut();
    // An unknown panel's refusal lists the Rig Graph panel among the names.
    let extension = world.resource::<AgentExtension>().clone();
    let (_, handler) = extension.method("editor.capture_panel").expect("registered");
    let refusal = handler(world, &json!({ "panel": "nope" })).expect_err("an unknown panel");
    let text = format!("{} {:?}", refusal.message, refusal.data);
    assert!(text.contains("rig_graph"), "{text}");

    new_document(world, None);
    let Some(before) = capture(world) else {
        return;
    };
    let hand = world
        .resource::<RigGraphEditor>()
        .control_index("hand_l_ik")
        .expect("the starter rig has a left hand effector");
    let at = world
        .resource::<RigGraphEditor>()
        .widget_position(hand)
        .expect("widget");
    move_control(world, hand, at + Vec3::new(0.1, 0.15, 0.05)).expect("move the hand");
    let after = capture(world).expect("a second capture");
    for shot in [&before, &after] {
        assert_eq!(shot["mime"], "image/png");
        assert_eq!(shot["width"], 900);
        assert_eq!(shot["height"], 700);
    }
    assert_ne!(
        before["png_base64"], after["png_base64"],
        "the capture shows the moved effector and the new pose"
    );
    if let Some(dir) = std::env::var_os("REGIA_RIG_GRAPH_SHOTS") {
        let dir = std::path::PathBuf::from(dir);
        std::fs::create_dir_all(&dir).expect("shot dir");
        for (name, shot) in [("rig-graph-bind.png", &before), ("rig-graph-moved.png", &after)] {
            let bytes = regia_editor::reference::base64_decode(shot["png_base64"].as_str().expect("png"))
                .expect("base64");
            let pending = dir.join(format!("{name}.tmp"));
            std::fs::write(&pending, bytes).expect("write");
            std::fs::rename(&pending, dir.join(name)).expect("publish");
            eprintln!("RIG_GRAPH_SHOT={}", dir.join(name).display());
        }
    }
}

/// The trail is visible inside the viewport, beyond the Motion trail checkbox's pixels.
#[test]
fn animation_motion_trail_is_drawn_in_the_captured_viewport() {
    use regia_editor::anim::viewport_tools::{AnimViewportTools, panel_trail};

    let mut app = app();
    let world = app.world_mut();
    call(world, "editor.anim_rig", json!({ "source": "demo" })).expect("preview rig");
    call(world, "riggraph.open", json!({ "create": true })).expect("new rig graph");
    call(
        world,
        "riggraph.pose",
        json!({ "op": "clip", "clip": "Walk", "time": 0.2 }),
    )
    .expect("seed clip");
    call(
        world,
        "editor.anim_selection_set",
        json!({
            "action": "create", "name": "left hand", "controls": ["hand_l_ik"]
        }),
    )
    .expect("create selection set");
    call(
        world,
        "editor.anim_selection_set",
        json!({ "action": "select", "name": "left hand" }),
    )
    .expect("select hand");
    assert!(panel_trail(world).len() > 1, "the selected hand has a trail");
    let Some(with_trail) = capture(world) else {
        assert_ne!(
            std::env::var("REGIA_GPU_STRICT").as_deref(),
            Ok("1"),
            "Vulkan is required for this run"
        );
        return;
    };
    let view = world
        .resource::<RigGraphEditor>()
        .ui
        .view
        .expect("viewport was drawn");
    world.resource_mut::<AnimViewportTools>().show_trails = false;
    let without_trail = capture(world).expect("capture without trail");
    let decode = |shot: &Value| {
        let bytes = regia_editor::reference::base64_decode(shot["png_base64"].as_str().expect("png"))
            .expect("base64");
        image::load_from_memory(&bytes).expect("decode png").to_rgba8()
    };
    let on = decode(&with_trail);
    let off = decode(&without_trail);
    assert_eq!(on.dimensions(), (900, 700));
    assert_eq!(off.dimensions(), on.dimensions());
    let changed = on
        .enumerate_pixels()
        .filter(|(x, y, pixel)| {
            view.rect.contains(egui::pos2(*x as f32, *y as f32)) && **pixel != *off.get_pixel(*x, *y)
        })
        .count();
    assert!(changed > 0, "the trail changes pixels inside the posing viewport");
    if let Some(dir) = std::env::var_os("REGIA_RIG_GRAPH_SHOTS") {
        let dir = std::path::PathBuf::from(dir);
        std::fs::create_dir_all(&dir).expect("shot dir");
        for (name, shot) in [
            ("anim-trail-on.png", &with_trail),
            ("anim-trail-off.png", &without_trail),
        ] {
            let bytes = regia_editor::reference::base64_decode(shot["png_base64"].as_str().expect("png"))
                .expect("base64");
            let pending = dir.join(format!("{name}.tmp"));
            std::fs::write(&pending, bytes).expect("write screenshot");
            std::fs::rename(&pending, dir.join(name)).expect("publish screenshot");
        }
    }
}
