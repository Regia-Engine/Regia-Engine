// SPDX-License-Identifier: MPL-2.0
//! Editor gizmos and inspectors over the agent protocol (rule 8, ADR-7235): the SpaceMouse panes
//! and fly mode (spec 29 § 2.3), the camera Frame node's dead/soft zones in `camera.inspect`
//! (spec 35 § 9), the Smart Objects panel's slot spawn (spec 31 § 3), and the Motion Matching
//! panel's gizmo toggle plus the Motion database inspector (spec 52 § 6). Every call goes through
//! the real dispatcher. Nothing here needs a window or a GPU, and no golden is involved.

use std::path::{Path, PathBuf};
use std::time::Duration;

use crossbeam_channel::Sender;
use regia_agent::protocol::{Request, RpcError};
use regia_agent::server::Inbound;
use regia_ai::smart_object::{SmartObject, SmartObjectSlot};
use regia_app::prelude::*;
use regia_core::id::Guid;
use regia_editor::selection::Selection;
use regia_editor::{mm_panel, smart_object_panel};
use regia_framework::camera::CameraPlugin;
use regia_framework::camera::director::CameraHooks;
use regia_framework::camera::driver::{CameraAssets, CameraDriver};
#[cfg(not(target_os = "android"))]
use regia_input::spacemouse::{FakeSpaceMouse, SpaceMousePlugin};
use regia_scene::prelude::{EntityGuid, Name, Transform};
use serde_json::{Value, json};

struct Client {
    app: App,
    inbox: Sender<Inbound>,
    next_id: u64,
}

impl Client {
    fn new(project: &Path) -> Self {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins)
            .insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_millis(16)));
        app.add_plugins(regia_scene::ScenePlugin);
        app.insert_resource(regia_agent::AgentSettings {
            project_dir: Some(project.to_path_buf()),
        });
        app.add_plugins(regia_agent::AgentPlugin);
        app.add_plugins(CameraPlugin);
        #[cfg(not(target_os = "android"))]
        app.add_plugins(SpaceMousePlugin::with_backend(
            FakeSpaceMouse::default().backend(),
        ));
        app.register_type::<SmartObjectSlot>();
        app.init_resource::<regia_editor::command::UndoStack>()
            .init_resource::<Selection>()
            .init_resource::<regia_editor::viewport::EditorCamera>()
            .init_resource::<regia_editor::viewport::GizmoState>()
            .init_resource::<regia_editor::viewport::ViewportSettings>()
            .init_resource::<regia_editor::pie::PieRequests>()
            .init_resource::<regia_editor::pie::PieStatus>()
            .init_resource::<smart_object_panel::SmartObjectPanel>()
            .init_resource::<mm_panel::MotionMatchPanel>()
            .insert_resource(regia_editor::agent_ext::EditorProject {
                root: Some(project.to_path_buf()),
            });
        let open = regia_editor::level_io::new_level(app.world_mut());
        app.world_mut().insert_resource(open);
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

    fn reason(&mut self, method: &str, params: Value) -> String {
        let err = self.try_call(method, params).expect_err("refused");
        err.data
            .as_ref()
            .and_then(|data| data["reason"].as_str())
            .unwrap_or_default()
            .to_owned()
    }
}

fn project(tag: &str) -> PathBuf {
    let dir = regia_test_utils::unique_temp_dir(tag);
    std::fs::create_dir_all(dir.join("assets")).expect("assets");
    dir
}

/// Spec 29 § 2.3: the editor lists the panes that read the SpaceMouse and their modes; `fly`
/// switches the perspective panes to Fly; an injected deflection shows as `deflected`.
#[cfg(not(target_os = "android"))]
#[test]
fn spacemouse_panes_list_their_modes_and_fly_switches() {
    let dir = project("gizmos-inspectors-spacemouse");
    let mut client = Client::new(&dir);
    let state = client.call("editor.spacemouse_panes", json!({}));
    assert_eq!(state["fly"], false, "{state}");
    assert_eq!(state["plugin"], true);
    let modes: Vec<&str> = state["panes"]
        .as_array()
        .expect("panes")
        .iter()
        .filter_map(|p| p["mode"].as_str())
        .collect();
    for mode in ["orbit", "timeline", "view2d"] {
        assert!(modes.contains(&mode), "{mode} in {modes:?}");
    }
    let state = client.call("editor.spacemouse_panes", json!({ "fly": true }));
    assert_eq!(state["fly"], true);
    assert_eq!(state["panes"][0]["mode"], "fly");
    client.call(
        "input.spacemouse_inject",
        json!({ "translation": [0.0, 0.0, -1.0], "rotation": [0.0, 0.0, 0.0], "frames": 5 }),
    );
    let state = client.call("editor.spacemouse_panes", json!({}));
    assert_eq!(state["deflected"], true, "{state}");
    assert_eq!(
        client.reason("editor.spacemouse_panes", json!({ "fly": "yes" })),
        "spacemouse_bad_fly"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Spec 35 § 9: `camera.inspect` reports each Frame node's dead and soft zones, the data the
/// overlay's zone gizmo draws.
#[test]
fn camera_inspect_reports_the_frame_dead_and_soft_zones() {
    let dir = project("gizmos-inspectors-camera");
    let mut client = Client::new(&dir);
    let world = client.app.world_mut();
    world
        .resource_mut::<CameraAssets>()
        .load_ron(
            r#"(format_version: 1, name: "framed",
                rigs: [(name: "main", root: [Frame(target: Point((1.0, 0.0, -10.0)),
                    dead_zone_deg: (2.0, 3.0), soft_zone_deg: (20.0, 10.0), speed: 4.0)])],
                director: Fixed("main"))"#,
            Some("camera/framed.camera.ron".to_owned()),
            &CameraHooks::default(),
        )
        .expect("parses");
    let camera = world
        .spawn((Transform::default(), CameraDriver::new("framed")))
        .id();
    client.app.update();
    client.app.update();
    let state = client.call("camera.inspect", json!({ "entity": camera.to_bits() }));
    let frame = &state["rigs"][0]["frames"][0];
    assert_eq!(frame["dead_zone_deg"], json!([2.0, 3.0]), "{state}");
    assert_eq!(frame["soft_zone_deg"], json!([20.0, 10.0]));
    assert!(frame["zone"].is_string(), "{frame}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Spec 31 § 3: `add_slot` spawns a slot under the object as one undo step and selects it for the
/// move gizmo; undo removes it.
#[test]
fn smart_object_panel_spawns_a_slot_as_one_undo_step() {
    let dir = project("gizmos-inspectors-slot");
    let mut client = Client::new(&dir);
    let chair = client
        .app
        .world_mut()
        .spawn((
            Name::new("Chair"),
            Transform::default(),
            EntityGuid(Guid::new_random()),
            SmartObject::default(),
        ))
        .id();
    let answer = client.call(
        "editor.smart_object_panel_control",
        json!({ "op": "add_slot", "entity": chair.to_bits(), "role": "sit", "position": [0.0, 0.0, 0.8] }),
    );
    assert_eq!(answer["answer"]["role"], "sit", "{answer}");
    let slot = answer["answer"]["slot"].as_u64().expect("slot id");
    let state = client.call("editor.smart_object_panel_get", json!({}));
    let slots = state["objects"][0]["slots"].as_array().expect("slots");
    assert_eq!(slots.len(), 1, "{state}");
    assert_eq!(slots[0]["role"], "sit");
    assert_eq!(state["selected"], slot);
    let selection = client.call("editor.get_selection", json!({}));
    assert_eq!(selection["primary"], slot, "{selection}");
    client.call("editor.undo", json!({}));
    let state = client.call("editor.smart_object_panel_get", json!({}));
    assert!(
        state["objects"][0]["slots"].as_array().is_none_or(Vec::is_empty),
        "undo removes the slot: {state}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

const MOTIONDB: &str = r#"(
    format_version: 2,
    skeleton: "characters/hero.skeleton",
    schema: (root_joint: "hips", feet: ["left_foot", "right_foot"]),
    tags: ["walk", "run"],
    entries: [
        (clip: "anim/walk.clip", looping: true, tags: ["walk"]),
        (clip: "anim/run.clip", tags: ["run"]),
    ],
)"#;

/// Spec 52 § 6: the Motion Matching panel has a gizmo toggle, and the Motion database inspector
/// opens a `.motiondb.ron`, adds a span on an entry's timeline and saves it.
#[test]
fn motion_matching_gizmo_toggle_and_database_inspector() {
    let dir = project("gizmos-inspectors-motiondb");
    let file = dir.join("assets/anim/hero.motiondb.ron");
    std::fs::create_dir_all(file.parent().expect("parent")).expect("dirs");
    regia_test_utils::write_atomic(&file, MOTIONDB.as_bytes()).expect("write");
    let mut client = Client::new(&dir);
    let state = client.call("editor.mm_panel_select", json!({ "gizmo": true }));
    assert_eq!(state["gizmo"], true, "{state}");
    let state = client.call("editor.mm_panel_get", json!({}));
    assert_eq!(state["gizmo"], true);
    let view = client.call(
        "editor.motiondb_inspect",
        json!({ "path": "anim/hero.motiondb.ron" }),
    );
    assert_eq!(view["entries"][0]["tags"], json!(["walk"]), "{view}");
    let view = client.call(
        "editor.motiondb_edit",
        json!({ "op": "add_span", "entry": 1, "kind": "pass_through", "range": [0.2, 0.4] }),
    );
    assert_eq!(view["entries"][1]["spans"][0]["kind"], "pass_through");
    assert_eq!(view["dirty"], true);
    client.call("editor.motiondb_edit", json!({ "op": "save" }));
    let saved = std::fs::read_to_string(&file).expect("saved");
    assert!(saved.contains("pass_through"), "{saved}");
    assert_eq!(
        client.reason(
            "editor.motiondb_edit",
            json!({ "op": "add_span", "entry": 9, "kind": "unindexed", "range": [0.0, 1.0] })
        ),
        "motiondb_bad_entry"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
