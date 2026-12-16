// SPDX-License-Identifier: MPL-2.0
//! Graph arrangement and nested annotation acceptance through the agent dispatcher.

use crossbeam_channel::Sender;
use regia_agent::protocol::{Request, RpcError};
use regia_agent::server::Inbound;
use regia_app::prelude::*;
use regia_editor::command::UndoStack;
use regia_editor::selection::Selection;
use serde_json::{Value, json};

struct Client {
    app: App,
    inbox: Sender<Inbound>,
    next_id: u64,
}

impl Client {
    /// The editor's world with the agent plugin, the editor's extension methods and the AI runtime.
    fn new(project: &std::path::Path) -> Self {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        app.add_plugins(regia_scene::ScenePlugin);
        app.insert_resource(regia_agent::AgentSettings {
            project_dir: Some(project.to_path_buf()),
        });
        app.add_plugins(regia_agent::AgentPlugin);
        app.add_plugins(regia_ai::AiPlugin);
        app.init_resource::<UndoStack>()
            .init_resource::<Selection>()
            .init_resource::<regia_editor::viewport::EditorCamera>()
            .init_resource::<regia_editor::viewport::GizmoState>()
            .init_resource::<regia_editor::viewport::ViewportSettings>();
        regia_editor::agent_ext::install(app.world_mut());
        app.finish_plugins();
        app.update();
        let (inbox, requests) = crossbeam_channel::unbounded::<Inbound>();
        app.world_mut().insert_resource(regia_agent::AgentInbox(requests));
        let mut permissions = regia_agent::AgentPermissions::default();
        permissions.config.rate_limit_per_second = 10_000;
        app.world_mut().insert_resource(permissions);
        Self {
            app,
            inbox,
            next_id: 0,
        }
    }

    fn try_call(&mut self, method: &str, params: Value) -> Result<Value, RpcError> {
        self.next_id += 1;
        let (reply, answer) = crossbeam_channel::bounded(1);
        let request = Request {
            jsonrpc: "2.0".into(),
            id: Some(json!(self.next_id)),
            method: method.into(),
            params,
        };
        self.inbox.send(Inbound { request, reply }).expect("inbox open");
        self.app.update();
        let response = answer
            .try_recv()
            .expect("the dispatcher answers within the frame");
        match (response.result, response.error) {
            (_, Some(error)) => Err(error),
            (Some(value), None) => Ok(value),
            (None, None) => panic!("{method}: empty response"),
        }
    }

    fn call(&mut self, method: &str, params: Value) -> Value {
        match self.try_call(method, params.clone()) {
            Ok(value) => value,
            Err(err) => panic!("{method} {params}: {err:?}"),
        }
    }
}

#[test]
fn mat_04_auto_arrange_selection_is_one_global_undo() {
    let project = regia_test_utils::unique_temp_dir("graph_arrange_selection");
    let mut client = Client::new(&project);
    client.call("editor.matgraph_open", json!({"create": true}));
    for (name, ron, at) in [
        ("source", "Float(0.5)", [600, 500]),
        ("sink", r#"Add("source", "source")"#, [0, 0]),
        ("outside", "Float(0.2)", [900, 900]),
    ] {
        client.call(
            "editor.matgraph_edit",
            json!({"op":"add", "name":name, "node":ron, "pos":at}),
        );
    }
    client.call(
        "editor.graph_clipboard",
        json!({"kind":"material", "action":"select", "nodes":["source", "sink"]}),
    );
    client
        .app
        .world_mut()
        .resource_mut::<regia_editor::matgraph_editor::MatGraphEditor>()
        .ui
        .selected = Some("source".into());
    let before = client
        .app
        .world()
        .resource::<regia_editor::matgraph_editor::MatGraphEditor>()
        .doc
        .clone();
    client.call(
        "editor.graph_clipboard",
        json!({"kind":"material", "action":"auto_arrange"}),
    );
    let after = client
        .app
        .world()
        .resource::<regia_editor::matgraph_editor::MatGraphEditor>()
        .doc
        .clone();
    assert_eq!(
        client
            .app
            .world()
            .resource::<regia_editor::matgraph_editor::MatGraphEditor>()
            .ui
            .selected
            .as_deref(),
        Some("source")
    );
    assert!(after.positions()["source"][0] < after.positions()["sink"][0]);
    assert_eq!(after.positions()["outside"], before.positions()["outside"]);
    client.call("editor.undo", json!({}));
    assert_eq!(
        client
            .app
            .world()
            .resource::<regia_editor::matgraph_editor::MatGraphEditor>()
            .doc,
        before
    );
    client.call("editor.redo", json!({}));
    assert_eq!(
        client
            .app
            .world()
            .resource::<regia_editor::matgraph_editor::MatGraphEditor>()
            .doc,
        after
    );
    std::fs::remove_dir_all(project).expect("cleanup");
}

#[test]
fn mat_12_nested_frames_move_once_and_tint_round_trips() {
    let project = regia_test_utils::unique_temp_dir("graph_nested_tint");
    let mut client = Client::new(&project);
    client.call("editor.matgraph_open", json!({"create": true}));
    client.call(
        "editor.matgraph_edit",
        json!({"op":"add", "name":"inside", "node":"Float(0.5)", "pos":[80,80]}),
    );
    client.call(
        "editor.matgraph_annotate",
        json!({"op":"comment_add", "text":"Parent", "min":[0,0], "max":[400,400]}),
    );
    client.call(
        "editor.matgraph_annotate",
        json!({"op":"comment_add", "text":"Child", "min":[50,50], "max":[200,200]}),
    );
    client.call(
        "editor.matgraph_annotate",
        json!({"op":"comment_set", "index":0, "color":[30,120,190]}),
    );
    let before = client
        .app
        .world()
        .resource::<regia_editor::matgraph_editor::MatGraphEditor>()
        .doc
        .clone();
    client.call(
        "editor.matgraph_annotate",
        json!({"op":"comment_set", "index":0, "rect":[[100,200],[500,600]], "move_nodes":true}),
    );
    let after = client
        .app
        .world()
        .resource::<regia_editor::matgraph_editor::MatGraphEditor>()
        .doc
        .clone();
    assert_eq!(after.notes.comments[1].min, [150.0, 250.0]);
    assert_eq!(after.notes.comments[1].max, [300.0, 400.0]);
    assert_eq!(after.positions()["inside"], [180.0, 280.0]);
    assert_eq!(after.notes.comments[0].color, [30, 120, 190]);
    let layout = regia_editor::matgraph_editor::layout_file_of(&after);
    let encoded = ron::to_string(&layout).expect("serialize");
    let decoded: regia_editor::matgraph_editor::GraphLayoutFile =
        ron::from_str(&encoded).expect("deserialize");
    assert_eq!(decoded, layout);
    capture_material_if_requested(&mut client);
    client.call("editor.undo", json!({}));
    assert_eq!(
        client
            .app
            .world()
            .resource::<regia_editor::matgraph_editor::MatGraphEditor>()
            .doc,
        before
    );
    client.call("editor.redo", json!({}));
    client.call("editor.matgraph_save", json!({"path":"frames.matgraph.ron"}));
    client.call("editor.matgraph_open", json!({"path":"frames.matgraph.ron"}));
    assert_eq!(
        client
            .app
            .world()
            .resource::<regia_editor::matgraph_editor::MatGraphEditor>()
            .doc
            .notes,
        after.notes
    );
    std::fs::remove_dir_all(project).expect("cleanup");
}

#[test]
fn mat_04_whole_graph_preserves_pinned_frames_and_their_contents() {
    let project = regia_test_utils::unique_temp_dir("graph_arrange_pinned");
    let mut client = Client::new(&project);
    client.call("editor.matgraph_open", json!({"create":true}));
    for (name, at) in [("held", [80, 80]), ("left", [900, 900]), ("right", [600, 600])] {
        client.call(
            "editor.matgraph_edit",
            json!({"op":"add","name":name,"node":"Float(0.5)","pos":at}),
        );
    }
    client.call(
        "editor.matgraph_edit",
        json!({"op":"set","name":"right","node":"Add(\"left\",\"left\")"}),
    );
    client.call(
        "editor.matgraph_annotate",
        json!({"op":"comment_add","text":"Held","min":[0,0],"max":[200,200]}),
    );
    client.call(
        "editor.graph_clipboard",
        json!({"kind":"material","action":"select","nodes":[]}),
    );
    let depth = client.app.world().resource::<UndoStack>().undo_depth();
    client.call(
        "editor.matgraph_annotate",
        json!({"op":"comment_pin","index":0,"pinned":true}),
    );
    assert_eq!(client.app.world().resource::<UndoStack>().undo_depth(), depth);
    let before = client
        .app
        .world()
        .resource::<regia_editor::matgraph_editor::MatGraphEditor>()
        .doc
        .clone();
    client.call(
        "editor.graph_clipboard",
        json!({"kind":"material","action":"auto_arrange"}),
    );
    let after = client
        .app
        .world()
        .resource::<regia_editor::matgraph_editor::MatGraphEditor>()
        .doc
        .clone();
    assert_eq!(before.positions()["held"], after.positions()["held"]);
    assert_eq!(before.notes, after.notes);
    assert!(after.positions()["left"][0] < after.positions()["right"][0]);
    assert_eq!(client.app.world().resource::<UndoStack>().undo_depth(), depth + 1);
    client.call(
        "editor.graph_clipboard",
        json!({"kind":"material","action":"auto_arrange"}),
    );
    assert_eq!(
        client.app.world().resource::<UndoStack>().undo_depth(),
        depth + 1,
        "unchanged layout adds no undo entry"
    );
    client.call("editor.undo", json!({}));
    assert_eq!(
        client
            .app
            .world()
            .resource::<regia_editor::matgraph_editor::MatGraphEditor>()
            .doc,
        before
    );
    std::fs::remove_dir_all(project).expect("cleanup");
}

#[test]
fn mat_12_invalid_tint_is_atomic_and_resizing_does_not_carry_children() {
    let project = regia_test_utils::unique_temp_dir("graph_frame_rejections");
    let mut client = Client::new(&project);
    client.call("editor.matgraph_open", json!({"create":true}));
    client.call(
        "editor.matgraph_annotate",
        json!({"op":"comment_add","text":"Parent","min":[0,0],"max":[400,400]}),
    );
    client.call(
        "editor.matgraph_annotate",
        json!({"op":"comment_add","text":"Child","min":[40,40],"max":[120,120]}),
    );
    let before = client
        .app
        .world()
        .resource::<regia_editor::matgraph_editor::MatGraphEditor>()
        .doc
        .clone();
    let depth = client.app.world().resource::<UndoStack>().undo_depth();
    for color in [
        json!([256, 0, 0]),
        json!([-1, 0, 0]),
        json!([1, 2]),
        json!([1.5, 2, 3]),
    ] {
        client
            .try_call(
                "editor.matgraph_annotate",
                json!({"op":"comment_set","index":0,"text":"Changed","color":color}),
            )
            .expect_err("invalid tint");
        assert_eq!(
            client
                .app
                .world()
                .resource::<regia_editor::matgraph_editor::MatGraphEditor>()
                .doc,
            before
        );
        assert_eq!(client.app.world().resource::<UndoStack>().undo_depth(), depth);
    }
    client.call(
        "editor.matgraph_annotate",
        json!({"op":"comment_set","index":0,"rect":[[10,10],[500,500]]}),
    );
    let resized = &client
        .app
        .world()
        .resource::<regia_editor::matgraph_editor::MatGraphEditor>()
        .doc;
    assert_eq!(resized.notes.comments[1], before.notes.comments[1]);
    std::fs::remove_dir_all(project).expect("cleanup");
}

#[test]
fn mat_12_unknown_annotate_op_lists_comment_pin() {
    let project = regia_test_utils::unique_temp_dir("graph_annotate_unknown_op");
    let mut client = Client::new(&project);
    client.call("editor.matgraph_open", json!({"create":true}));
    let err = client
        .try_call("editor.matgraph_annotate", json!({"op":"comment_lock","index":0}))
        .expect_err("unknown op");
    assert!(err.message.contains("comment_pin"), "{}", err.message);
    std::fs::remove_dir_all(project).expect("cleanup");
}

fn position(out: &Value, id: Value) -> [f64; 2] {
    let pairs = out["positions"].as_array().expect("positions");
    let pair = pairs.iter().find(|pair| pair[0] == id).expect("node position");
    [pair[1][0].as_f64().expect("x"), pair[1][1].as_f64().expect("y")]
}

fn arrange_round_trip(client: &mut Client, kind: &str, edges: &[(Value, Value)]) {
    client.call(
        "editor.graph_clipboard",
        json!({"kind":kind,"action":"select_all"}),
    );
    let before = client.call(
        "editor.graph_clipboard",
        json!({"kind":kind,"action":"selection"}),
    );
    let depth = client.app.world().resource::<UndoStack>().undo_depth();
    let after = client.call(
        "editor.graph_clipboard",
        json!({"kind":kind,"action":"auto_arrange"}),
    );
    assert_eq!(
        client.call(
            "editor.graph_clipboard",
            json!({"kind":kind,"action":"selection"})
        )["selected"],
        before["selected"],
        "{kind} keeps its selected group"
    );
    for (from, to) in edges {
        assert!(
            position(&after, from.clone())[0] < position(&after, to.clone())[0],
            "{kind}: {after}"
        );
    }
    assert_eq!(
        client.app.world().resource::<UndoStack>().undo_depth(),
        depth + 1,
        "{kind}"
    );
    client.call("editor.undo", json!({}));
    assert_eq!(
        client.call(
            "editor.graph_clipboard",
            json!({"kind":kind,"action":"selection"})
        )["positions"],
        before["positions"],
        "{kind} undo"
    );
    client.call("editor.redo", json!({}));
    assert_eq!(
        client.call(
            "editor.graph_clipboard",
            json!({"kind":kind,"action":"selection"})
        )["positions"],
        after["positions"],
        "{kind} redo"
    );
}

#[test]
fn mat_04_logic_and_animation_use_the_shared_one_command_layout() {
    let project = regia_test_utils::unique_temp_dir("graph_arrange_logic_anim");
    let mut client = Client::new(&project);
    client.call("editor.logic_open", json!({"create":true}));
    client.call(
        "editor.logic_edit",
        json!({"ops":[
            {"op":"add_event","rule":"source","event":"Start","id":1,"at":[900,900]},
            {"op":"add_condition","id":2,"at":[0,0]},
            {"op":"connect","from":1,"to":2}
        ]}),
    );
    arrange_round_trip(&mut client, "logic", &[(json!(1), json!(2))]);
    client.call("editor.anim_open", json!({"create":true}));
    client.call("editor.anim_add_node", json!({"kind":"clip","pos":[900,900]}));
    client.call("editor.anim_add_node", json!({"kind":"blend","pos":[0,0]}));
    client.call("editor.anim_connect", json!({"child":1,"parent":2,"slot":"a"}));
    arrange_round_trip(&mut client, "anim", &[(json!(1), json!(2))]);
    std::fs::remove_dir_all(project).expect("cleanup");
}

#[test]
fn mat_04_hierarchy_canvases_use_the_shared_one_command_layout() {
    let project = regia_test_utils::unique_temp_dir("graph_arrange_hierarchies");
    let mut client = Client::new(&project);
    client.call("editor.bt_open", json!({"create":true}));
    client.call(
        "editor.bt_edit",
        json!({"ops":[
            {"op":"add_node","kind":"sequence","name":"root"},
            {"op":"add_node","kind":"selector","name":"child","parent":0}
        ]}),
    );
    arrange_round_trip(&mut client, "behavior_tree", &[(json!(0), json!(1))]);
    client.call("editor.statetree_open", json!({"create":true}));
    client.call(
        "editor.statetree_edit",
        json!({"ops":[
            {"op":"add_state","name":"Child","parent":"Root"}
        ]}),
    );
    arrange_round_trip(&mut client, "state_tree", &[(json!("Root"), json!("Child"))]);
    std::fs::remove_dir_all(project).expect("cleanup");
}

#[test]
fn mat_04_procedural_notes_stay_fixed_while_nodes_arrange() {
    use regia_editor::procgen::doc::{ProcGraphDoc, blank_graph};
    let project = regia_test_utils::unique_temp_dir("graph_arrange_procedural");
    let mut client = Client::new(&project);
    client.call("editor.procgen_state", json!({}));
    {
        let mut doc = client.app.world_mut().resource_mut::<ProcGraphDoc>();
        doc.path = Some("arrange.pgraph.ron".into());
        doc.graph = blank_graph();
        regia_editor::procgen::doc::add_note(&mut doc.graph, "Fixed frame", (900.0, 900.0));
    }
    let before = client.app.world().resource::<ProcGraphDoc>().graph.clone();
    arrange_round_trip(
        &mut client,
        "procedural",
        &[(json!(1), json!(2)), (json!(2), json!(3))],
    );
    let after = &client.app.world().resource::<ProcGraphDoc>().graph;
    for (id, note) in before.nodes.iter().filter(|(_, node)| node.ty == "note") {
        assert_eq!(after.nodes[id], *note);
    }
    std::fs::remove_dir_all(project).expect("cleanup");
}

fn capture_material_if_requested(client: &mut Client) {
    if std::env::var_os("REGIA_GRAPH_FRAME_CAPTURE").is_none() {
        return;
    }
    let device = regia_render::RenderDevice::headless().expect("capture device");
    client
        .app
        .world_mut()
        .init_resource::<regia_render::ScreenshotRequests>();
    client.next_id += 1;
    let (reply, answer) = crossbeam_channel::bounded(1);
    client
        .inbox
        .send(Inbound {
            request: Request {
                jsonrpc: "2.0".into(),
                id: Some(json!(client.next_id)),
                method: "seeing.screenshot".into(),
                params: json!({"target":"window"}),
            },
            reply,
        })
        .expect("inbox open");
    client.app.update();
    let image = regia_editor::ui_capture::render_ui_offscreen(&device, [1600, 1000], 1.0, 3, |ui| {
        regia_editor::matgraph_editor::panel::matgraph_editor_panel(ui, client.app.world_mut(), None);
    })
    .expect("offscreen material panel");
    let captured = regia_editor::window_capture::captured_image(&image);
    assert!(
        captured
            .rgba
            .as_chunks::<4>()
            .0
            .iter()
            .any(|pixel| pixel != &captured.rgba[..4]),
        "capture has visible content"
    );
    let callbacks = client
        .app
        .world_mut()
        .resource_mut::<regia_render::ScreenshotRequests>()
        .take_for(Entity::PLACEHOLDER);
    assert_eq!(
        callbacks.len(),
        1,
        "agent screenshot waits for the rendered panel"
    );
    for callback in callbacks {
        callback(Ok(captured.clone()));
    }
    let response = answer.try_recv().expect("screenshot callback reply");
    assert!(response.error.is_none(), "{:?}", response.error);
    let result = response.result.expect("PNG result");
    assert_eq!(result["mime"], "image/png");
    assert_eq!(result["width"], 1600);
    let dir = regia_test_utils::unique_temp_dir("graph-frame-capture");
    let temporary = dir.join("frames.png.tmp");
    let path = dir.join("frames.png");
    image::save_buffer_with_format(
        &temporary,
        &captured.rgba,
        captured.width,
        captured.height,
        image::ColorType::Rgba8,
        image::ImageFormat::Png,
    )
    .expect("encode capture");
    std::fs::rename(&temporary, &path).expect("publish capture");
    println!("GRAPH_FRAME_CAPTURE={}", path.display());
}
