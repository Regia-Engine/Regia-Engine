// SPDX-License-Identifier: MPL-2.0
//! Terrain ▸ Erosion over the agent protocol (spec 82 § 16, ADR-16079): `editor.terrain_erode`
//! through the real dispatcher, `play.wait_until` on the job's agent events, and the maps.
//!
//! What each test proves:
//!
//! - a run changes the open terrain, leaves its maps, and is one undo step that takes both back;
//! - a canceled job and a job whose terrain changed under it leave every height as it was;
//! - a region run writes only its rectangle and a masked run only masked samples;
//! - saved masks read back through the mask image loader mask rules use;
//! - a terrain with edit layers takes the run in its active layer, and a locked one refuses it.
//!
//! The worker is held by a channel gate and joined (`terrain_erosion_job::wait_worker`), never by
//! sleeps or wall-clock budgets.

use std::path::PathBuf;
use std::sync::Mutex;

use crossbeam_channel::Sender;
use regia_agent::protocol::{Request, Response, RpcError};
use regia_agent::server::Inbound;
use regia_app::prelude::*;
use regia_asset::Heightfield;
use regia_editor::command::UndoStack;
use regia_editor::selection::Selection;
use regia_editor::terrain_erosion_job as job;
use regia_terrain::brush::{RegionMask, TerrainRegionMask};
use regia_terrain::{
    CdlodConfig, EditLayerBlend, EditLayerPatch, Terrain, TerrainEditLayers, TerrainErosionMap, TerrainLayers,
};
use serde_json::{Value, json};

struct Client {
    app: App,
    inbox: Sender<Inbound>,
    next_id: u64,
    root: PathBuf,
}

impl Client {
    fn new(name: &str) -> Self {
        let root = regia_test_utils::unique_temp_dir(name);
        std::fs::create_dir_all(root.join("assets")).expect("assets");
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        app.add_plugins(regia_scene::ScenePlugin);
        app.insert_resource(regia_agent::AgentSettings {
            project_dir: Some(root.clone()),
        });
        app.insert_resource(
            regia_asset::AssetServer::open(regia_asset::AssetServerSettings {
                project_root: root.clone(),
                platform: "linux".into(),
                content_dir: None,
            })
            .expect("asset server"),
        );
        app.add_plugins(regia_agent::AgentPlugin);
        app.init_resource::<UndoStack>()
            .init_resource::<Selection>()
            .init_resource::<regia_agent::AgentEventLog>()
            .init_resource::<regia_editor::viewport::EditorCamera>()
            .init_resource::<regia_editor::viewport::GizmoState>()
            .init_resource::<regia_editor::viewport::ViewportSettings>();
        app.add_systems(Last, regia_editor::editor_jobs::tick_system);
        app.world_mut()
            .insert_resource(regia_editor::agent_ext::EditorProject {
                root: Some(root.clone()),
            });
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
            root,
        }
    }

    fn world(&mut self) -> &mut World {
        self.app.world_mut()
    }

    fn send(&mut self, method: &str, params: Value) -> crossbeam_channel::Receiver<Response> {
        self.next_id += 1;
        let (reply, answer) = crossbeam_channel::bounded(1);
        let request = Request {
            jsonrpc: "2.0".into(),
            id: Some(json!(self.next_id)),
            method: method.into(),
            params,
        };
        self.inbox.send(Inbound { request, reply }).expect("inbox open");
        answer
    }

    fn try_call(&mut self, method: &str, params: Value) -> Result<Value, RpcError> {
        let answer = self.send(method, params);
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

    /// `play.wait_until` on the job event `<job> <state>`: the request is sent, the worker is joined,
    /// then a bounded number of frames ends the job and answers the wait.
    fn wait_for(&mut self, job: &str, state: &str) {
        let answer = self.send(
            "play.wait_until",
            json!({
                "condition": { "events_contain": { "kind": job::EVENT_KIND, "contains": format!("{job} {state}") } },
                "timeout_ms": 60_000
            }),
        );
        job::wait_worker(self.world());
        for _ in 0..8 {
            self.app.update();
            if let Ok(response) = answer.try_recv() {
                assert!(
                    response.error.is_none(),
                    "wait for {job} {state}: {:?}",
                    response.error
                );
                return;
            }
        }
        panic!("{job} never reached {state} within 8 frames after its worker returned");
    }

    /// `play.expect` on the job event: the assertion holds.
    fn expect_event(&mut self, job: &str, state: &str) {
        let report = self.call(
            "play.expect",
            json!({ "assertions": [{ "name": format!("{job} {state}"),
                "condition": { "events_contain": { "kind": job::EVENT_KIND, "contains": format!("{job} {state}") } } }] }),
        );
        assert_eq!(report["pass"], true, "{report}");
    }
}

const SIDE: u32 = 65;

/// A 65 x 65 terrain, 1 m apart, with a steep cone in the middle of a gentle slope.
fn spawn_terrain(client: &mut Client) -> Entity {
    let samples = (0..SIDE * SIDE)
        .map(|i| {
            let (x, z) = ((i % SIDE) as f32 - 32.0, (i / SIDE) as f32 - 32.0);
            let cone = (24.0 - 1.6 * (x * x + z * z).sqrt()).max(0.0);
            ((cone + 4.0 + 0.05 * x) / 100.0 * 65_535.0) as u16
        })
        .collect();
    let field = Heightfield {
        width: SIDE,
        height: SIDE,
        samples,
    };
    let terrain = Terrain::new(
        &field,
        (SIDE - 1) as f32,
        100.0,
        0.0,
        CdlodConfig::default(),
        2,
        TerrainLayers::default(),
    )
    .expect("a valid test terrain");
    client.world().spawn(terrain).id()
}

fn heights(client: &mut Client, entity: Entity) -> Vec<u32> {
    let terrain = client.world().get::<Terrain>(entity).expect("terrain");
    terrain.map.heights().iter().map(|h| h.to_bits()).collect()
}

fn erode(client: &mut Client, params: Value) -> Value {
    let started = client.call("editor.terrain_erode", params);
    let id = started["job"].as_str().expect("job").to_owned();
    assert!(id.starts_with("terrain_erosion:"), "{id}");
    client.wait_for(&id, "done");
    client.expect_event(&id, "done");
    let status = client.call("editor.terrain_erosion_status", json!({ "job": id }));
    assert_eq!(status["state"], "done", "{status}");
    status["result"].clone()
}

fn undo(client: &mut Client) {
    let mut stack = client.world().remove_resource::<UndoStack>().expect("undo stack");
    assert!(stack.undo(client.world()));
    client.world().insert_resource(stack);
}

#[test]
fn a_run_changes_the_terrain_and_one_undo_takes_heights_and_maps_back() {
    let mut client = Client::new("terrain-erode-undo");
    let entity = spawn_terrain(&mut client);
    let before = heights(&mut client, entity);
    let none = client
        .try_call("editor.terrain_erosion_maps", json!({}))
        .expect_err("no maps yet");
    assert_eq!(
        none.data.as_ref().expect("data")["code"],
        "terrain_erosion_no_maps"
    );

    let result = erode(&mut client, json!({ "preset": "river_carving" }));
    assert_eq!(result["rect"], json!([0, 0, SIDE, SIDE]));
    let after = heights(&mut client, entity);
    let changed = before.iter().zip(&after).filter(|(a, b)| a != b).count();
    assert!(changed > 0);
    assert_eq!(result["changed"], json!(changed));

    let maps = client.call("editor.terrain_erosion_maps", json!({}));
    let rows = maps["maps"].as_array().expect("maps");
    let ids: Vec<&str> = rows.iter().filter_map(|m| m["id"].as_str()).collect();
    assert_eq!(ids, TerrainErosionMap::ALL.map(TerrainErosionMap::id));
    for id in ["flow", "wear", "talus"] {
        let row = rows.iter().find(|m| m["id"] == id).expect("row");
        assert!(row["max"].as_f64().expect("max") > 0.0, "{row}");
    }

    undo(&mut client);
    assert_eq!(heights(&mut client, entity), before);
    assert!(client.try_call("editor.terrain_erosion_maps", json!({})).is_err());
}

#[test]
fn a_canceled_job_changes_nothing() {
    let mut client = Client::new("terrain-erode-cancel");
    let entity = spawn_terrain(&mut client);
    let before = heights(&mut client, entity);
    let (open, gate) = std::sync::mpsc::channel();
    client
        .world()
        .insert_resource(job::TerrainErosionStartGate(Mutex::new(Some(gate))));
    let started = client.call("editor.terrain_erode", json!({}));
    let id = started["job"].as_str().expect("job").to_owned();
    let busy = client
        .try_call("editor.terrain_erode", json!({}))
        .expect_err("one job at a time");
    assert_eq!(busy.data.as_ref().expect("data")["code"], "terrain_erosion_busy");
    client.call("editor.cancel_job", json!({ "id": id }));
    open.send(()).expect("worker waits");
    client.wait_for(&id, "cancelled");
    assert_eq!(heights(&mut client, entity), before);
    assert_eq!(client.world().resource::<UndoStack>().undo_depth(), 0);
    assert!(client.try_call("editor.terrain_erosion_maps", json!({})).is_err());
}

#[test]
fn a_terrain_edited_during_the_run_keeps_the_edit() {
    let mut client = Client::new("terrain-erode-changed");
    let entity = spawn_terrain(&mut client);
    let (open, gate) = std::sync::mpsc::channel();
    client
        .world()
        .insert_resource(job::TerrainErosionStartGate(Mutex::new(Some(gate))));
    let started = client.call("editor.terrain_erode", json!({}));
    let id = started["job"].as_str().expect("job").to_owned();
    {
        let mut terrain = client.world().get_mut::<Terrain>(entity).expect("terrain");
        let rect = regia_terrain::DirtyRect {
            col_start: 3,
            col_end: 4,
            row_start: 3,
            row_end: 4,
        };
        regia_terrain::edit::write_height_samples(&mut terrain.map, rect, &[50.0]);
    }
    let edited = heights(&mut client, entity);
    open.send(()).expect("worker waits");
    client.wait_for(&id, "failed");
    let status = client.call("editor.terrain_erosion_status", json!({ "job": id }));
    assert_eq!(status["error"]["code"], "terrain_erosion_changed", "{status}");
    assert_eq!(heights(&mut client, entity), edited);
}

#[test]
fn a_region_run_and_a_masked_run_stay_inside() {
    let mut client = Client::new("terrain-erode-region");
    let entity = spawn_terrain(&mut client);
    let before = heights(&mut client, entity);
    let [col, row, w, h] = [10u32, 12, 30, 28];
    erode(
        &mut client,
        json!({ "preset": "sand_settle", "rect": [col, row, w, h] }),
    );
    let after = heights(&mut client, entity);
    let mut inside = 0;
    for (i, (a, b)) in before.iter().zip(&after).enumerate() {
        let (x, z) = (i as u32 % SIDE, i as u32 / SIDE);
        if (col..col + w).contains(&x) && (row..row + h).contains(&z) {
            inside += usize::from(a != b);
        } else {
            assert_eq!(a, b, "sample {x}, {z} is outside the rectangle");
        }
    }
    assert!(inside > 0);
    undo(&mut client);

    let bytes = (0..SIDE * SIDE)
        .map(|i| if i % SIDE < 32 { 255 } else { 0 })
        .collect();
    let mask = RegionMask::from_bytes(SIDE, SIDE, bytes).expect("mask");
    client.world().entity_mut(entity).insert(TerrainRegionMask(mask));
    let result = erode(&mut client, json!({ "preset": "sand_settle" }));
    assert_eq!(result["masked"], true);
    assert_eq!(result["rect"], json!([0, 0, 32, SIDE]));
    let masked = heights(&mut client, entity);
    assert_ne!(masked, before);
    for (i, (a, b)) in before.iter().zip(&masked).enumerate() {
        assert!(i as u32 % SIDE < 32 || a == b, "sample {i} is outside the mask");
    }
}

#[test]
fn saved_masks_read_back_as_mask_images() {
    let mut client = Client::new("terrain-erode-save");
    spawn_terrain(&mut client);
    erode(&mut client, json!({ "settings": { "water_level": 6.0 } }));
    let saved = client.call(
        "editor.terrain_erosion_save",
        json!({ "dir": "assets/masks", "maps": ["wetness", "talus"] }),
    );
    assert_eq!(saved["files"].as_array().map(Vec::len), Some(2), "{saved}");
    assert_eq!(saved["files"][0]["path"], "assets/masks/wetness.png");
    let bytes = std::fs::read(client.root.join("assets/masks/wetness.png")).expect("mask");
    let image = regia_procgen::exec::MaskImage::from_png(&bytes).expect("mask image");
    assert_eq!([image.width, image.height], [SIDE, SIDE]);
    // The low edge of the slope lies under the 6 m water level.
    assert!(image.rgba[0][0] > 0.99, "{}", image.rgba[0][0]);
    let outside = client
        .try_call("editor.terrain_erosion_save", json!({ "dir": "../out" }))
        .expect_err("outside the project");
    assert_eq!(outside.code, regia_agent::protocol::INVALID_PARAMS);
}

#[test]
fn bad_requests_are_refused() {
    let mut client = Client::new("terrain-erode-bad");
    let none = client
        .try_call("editor.terrain_erode", json!({}))
        .expect_err("no terrain");
    assert_eq!(
        none.data.as_ref().expect("data")["code"],
        "terrain_erosion_no_terrain"
    );
    spawn_terrain(&mut client);
    for params in [
        json!({ "preset": "volcano" }),
        json!({ "settings": { "talus_deg": 89.0 } }),
        json!({ "settings": { "sand": 1 } }),
        json!({ "settings": { "rain_scale_m": 10.0 } }),
        json!({ "rect": [60, 60, 10, 10] }),
        json!({ "padding": 5000 }),
    ] {
        let err = client
            .try_call("editor.terrain_erode", params.clone())
            .expect_err("refused");
        assert_eq!(
            err.code,
            regia_agent::protocol::INVALID_PARAMS,
            "{params}: {err:?}"
        );
    }
}

#[test]
fn a_run_lands_in_the_active_edit_layer_and_a_locked_layer_refuses_it() {
    let mut client = Client::new("terrain-erode-layers");
    let entity = spawn_terrain(&mut client);
    let before = heights(&mut client, entity);
    let terrain = client.world().get::<Terrain>(entity).expect("terrain");
    let mut stack = TerrainEditLayers::new(&terrain.map);
    let layer = stack.create("Erosion", EditLayerBlend::Add).expect("layer");
    stack.set_active(Some(layer)).expect("active");
    let base = stack.base().to_vec();
    client.world().entity_mut(entity).insert(stack);

    erode(&mut client, json!({ "preset": "sand_settle" }));
    assert_ne!(heights(&mut client, entity), before);
    let stack = client.world().get::<TerrainEditLayers>(entity).expect("stack");
    assert_eq!(stack.base(), base, "the base under the layer is kept");
    assert!(stack.layer(layer).expect("layer").allocated_tiles() > 0);
    undo(&mut client);
    assert_eq!(heights(&mut client, entity), before);

    let patch = EditLayerPatch {
        locked: Some(true),
        ..Default::default()
    };
    client
        .world()
        .get_mut::<TerrainEditLayers>(entity)
        .expect("stack")
        .set(layer, &patch)
        .expect("lock");
    let refused = client
        .try_call("editor.terrain_erode", json!({}))
        .expect_err("locked");
    assert_eq!(
        refused.data.as_ref().expect("data")["code"],
        "terrain_erosion_refused"
    );
}
