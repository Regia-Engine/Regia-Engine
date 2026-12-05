// SPDX-License-Identifier: MPL-2.0
//! The Logic Graph panel through `editor.capture_panel { panel: "logic_graph" }` with a condition
//! node selected (its field editor, KI-ED-077) and then with its Nodes-list row focused as well (the
//! canvas focus ring, KI-ED-078; `editor.logic_goto_node { focus: true }`, ADR-10939,
//! `book/agents/logic-graph.md`). Not a golden: both captures must decode to the asked size, the
//! canvas must report the ring on the condition node only in the second, and the two pictures must
//! differ (the ring is the only change between them). With `REGIA_LOGIC_GRAPH_SHOTS=<dir>` the PNGs
//! are written there (atomically) with the changed pixels' box printed. Without a Vulkan adapter
//! (`F0011`) the test says so and stops.

use regia_agent::extension::AgentExtension;
use regia_app::prelude::*;
use regia_editor::command::UndoStack;
use regia_editor::logic_graph_editor::LogicEditor;
use serde_json::{Value, json};

const WIDTH: u32 = 1280;
const HEIGHT: u32 = 800;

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

fn ok(world: &mut World, method: &str, params: Value) -> Value {
    call(world, method, params.clone())
        .unwrap_or_else(|(code, data)| panic!("{method} {params}: {code} {data}"))
}

fn capture(world: &mut World) -> Option<Value> {
    match call(
        world,
        "editor.capture_panel",
        json!({ "panel": "logic_graph", "width": WIDTH, "height": HEIGHT }),
    ) {
        Ok(shot) => Some(shot),
        Err((code, data)) if code == "F0011" || code == "editor_headless" => {
            eprintln!("no Vulkan adapter, screenshots not taken: {data}");
            None
        }
        Err((code, data)) => panic!("capture logic_graph: {code} {data}"),
    }
}

fn decode(shot: &Value) -> image::RgbaImage {
    let bytes =
        regia_editor::reference::base64_decode(shot["png_base64"].as_str().expect("png")).expect("base64");
    image::load_from_memory(&bytes).expect("a PNG").to_rgba8()
}

/// The pixels that differ between `a` and `b` (same size): their count and bounding box
/// `[x0, y0, x1, y1]` (inclusive).
fn changed(a: &image::RgbaImage, b: &image::RgbaImage) -> (usize, Option<[u32; 4]>) {
    let mut count = 0;
    let mut bounds: Option<[u32; 4]> = None;
    for (x, y, pa) in a.enumerate_pixels() {
        if pa != b.get_pixel(x, y) {
            count += 1;
            bounds = Some(match bounds {
                None => [x, y, x, y],
                Some([x0, y0, x1, y1]) => [x0.min(x), y0.min(y), x1.max(x), y1.max(y)],
            });
        }
    }
    (count, bounds)
}

#[test]
fn a_selected_condition_node_and_its_focused_nodes_row_show_in_the_capture() {
    let mut app = app();
    let world = app.world_mut();
    ok(world, "editor.logic_open", json!({ "create": true }));
    // One rule: an event wired through a compare condition into an action.
    let edit = ok(
        world,
        "editor.logic_edit",
        json!({ "ops": [
            { "op": "add_event", "rule": "open", "event": { "EntityEvent": "use" }, "priority": 0, "cooldown_ticks": 0, "id": 1, "at": [0, 0] },
            { "op": "add_condition", "condition": { "Compare": { "key": "local/n", "op": "Gt", "value": 2.0 } }, "id": 2, "at": [260, 0] },
            { "op": "add_action", "task": "logic::EmitEvent", "set": { "event": { "Literal": { "String": "opened" } } }, "id": 3, "at": [520, 0] },
            { "op": "connect", "from": 1, "to": 2 },
            { "op": "connect", "from": 2, "to": 3 }
        ] }),
    );
    assert!(
        edit["created"]
            .as_array()
            .is_some_and(|ids| ids.contains(&json!(2))),
        "{edit}"
    );

    // The condition node selected and framed, no Nodes-list row focused.
    let went = ok(world, "editor.logic_goto_node", json!({ "node": 2 }));
    assert_eq!(went["selected"], 2, "{went}");
    let Some(selected) = capture(world) else {
        return;
    };
    assert_eq!(
        world.resource::<LogicEditor>().ui.focus_ring_node(),
        None,
        "no Nodes-list row has the focus: no ring"
    );

    // The same, with the condition's Nodes-list row focused (Tab to the row).
    let went = ok(
        world,
        "editor.logic_goto_node",
        json!({ "node": 2, "focus": true }),
    );
    assert_eq!(went["focused"], true, "{went}");
    let focused = capture(world).expect("a second capture");
    assert_eq!(
        world.resource::<LogicEditor>().ui.focus_ring_node(),
        Some(2),
        "the canvas drew the focus ring around the focused row's node"
    );
    assert_eq!(world.resource::<LogicEditor>().selected, Some(2));

    for shot in [&selected, &focused] {
        assert_eq!(shot["mime"], "image/png");
        assert_eq!(shot["width"], WIDTH);
        assert_eq!(shot["height"], HEIGHT);
    }
    let (a, b) = (decode(&selected), decode(&focused));
    assert_eq!((a.width(), a.height()), (WIDTH, HEIGHT));
    let (count, bounds) = changed(&a, &b);
    eprintln!("LOGIC_GRAPH_RING_DIFF pixels={count} box={bounds:?}");
    assert!(
        count > 0,
        "the focus ring changes the picture (the two captures are pixel-identical)"
    );

    if let Some(dir) = std::env::var_os("REGIA_LOGIC_GRAPH_SHOTS") {
        let dir = std::path::PathBuf::from(dir);
        std::fs::create_dir_all(&dir).expect("shot dir");
        for (name, shot) in [
            ("logic-graph-condition-selected.png", &selected),
            ("logic-graph-condition-focused.png", &focused),
        ] {
            let bytes = regia_editor::reference::base64_decode(shot["png_base64"].as_str().expect("png"))
                .expect("base64");
            let pending = dir.join(format!("{name}.tmp"));
            std::fs::write(&pending, bytes).expect("write");
            std::fs::rename(&pending, dir.join(name)).expect("publish");
            eprintln!("LOGIC_GRAPH_SHOT={}", dir.join(name).display());
        }
    }
}
