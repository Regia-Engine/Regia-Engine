// SPDX-License-Identifier: MPL-2.0
//! Terrain splines through the registered agent surface: a road re-deforms the terrain as its
//! points move, and every edit is one step of the editor's undo history.

use regia_app::prelude::*;
use regia_editor::agent_ext;
use regia_editor::command::UndoStack;
use regia_terrain::Terrain;
use serde_json::{Value, json};

/// Full agent dispatch, including permissions and the editor's normal undo surface.
struct Agent {
    app: App,
    inbox: crossbeam_channel::Sender<regia_agent::server::Inbound>,
    serial: u64,
}

impl Agent {
    fn new(root: &std::path::Path) -> Self {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        app.add_plugins(regia_scene::ScenePlugin);
        app.insert_resource(regia_agent::AgentSettings {
            project_dir: Some(root.to_path_buf()),
        });
        app.add_plugins(regia_agent::AgentPlugin);
        app.init_resource::<UndoStack>();
        app.init_resource::<regia_editor::selection::Selection>();
        let open = regia_editor::level_io::new_level(app.world_mut());
        app.world_mut().insert_resource(open);
        app.world_mut().insert_resource(agent_ext::EditorProject {
            root: Some(root.to_path_buf()),
        });
        agent_ext::install(app.world_mut());
        app.finish_plugins();
        app.update();
        let (inbox, requests) = crossbeam_channel::unbounded();
        app.world_mut().insert_resource(regia_agent::AgentInbox(requests));
        let mut permissions = regia_agent::AgentPermissions::default();
        permissions.config.rate_limit_per_second = 10_000;
        permissions.config.heavy_rate_limit_per_second = 10_000;
        app.world_mut().insert_resource(permissions);
        Self {
            app,
            inbox,
            serial: 0,
        }
    }

    fn dispatch(&mut self, method: &str, params: Value) -> regia_agent::protocol::Response {
        self.serial += 1;
        let (reply, answer) = crossbeam_channel::bounded(1);
        self.inbox
            .send(regia_agent::server::Inbound {
                request: regia_agent::protocol::Request {
                    jsonrpc: "2.0".into(),
                    id: Some(json!(self.serial)),
                    method: method.into(),
                    params,
                },
                reply,
            })
            .expect("inbox");
        self.app.update();
        answer.try_recv().expect("dispatch answers in one frame")
    }

    fn call(&mut self, method: &str, params: Value) -> Value {
        let response = self.dispatch(method, params);
        assert!(response.error.is_none(), "{method}: {:?}", response.error);
        response.result.expect("result")
    }

    fn heights(&self, terrain: Entity) -> Vec<f32> {
        self.app
            .world()
            .get::<Terrain>(terrain)
            .expect("terrain")
            .map
            .heights()
            .to_vec()
    }

    fn height_at(&self, terrain: Entity, x: f32, z: f32) -> f32 {
        let map = &self.app.world().get::<Terrain>(terrain).expect("terrain").map;
        let [c, r] = map.world_to_grid(x, z);
        map.height_at_sample(c.round() as i64, r.round() as i64)
    }

    fn index(&self, terrain: Entity, x: f32, z: f32) -> usize {
        let map = &self.app.world().get::<Terrain>(terrain).expect("terrain").map;
        let [c, r] = map.world_to_grid(x, z);
        r.round() as usize * map.width() as usize + c.round() as usize
    }

    fn undo_depth(&self) -> usize {
        self.app.world().resource::<UndoStack>().undo_depth()
    }
}

#[test]
fn terrain_spline_is_registered() {
    assert!(
        agent_ext::all_methods()
            .iter()
            .any(|(s, _)| s.name == "editor.terrain_spline")
    );
}

#[test]
fn road_spline_redeforms_live_as_points_move_and_is_undoable() {
    let root = regia_test_utils::unique_temp_dir("terrain_splines_agent");
    let mut agent = Agent::new(&root);
    let schema = agent.call("agent.schema", json!({"method": "editor.terrain_spline"}));
    let entry = &schema["methods"][0];
    assert_eq!(entry["cost"], "heavy");
    assert_eq!(entry["errors"], json!(["terrain_spline_invalid"]));
    assert!(entry["example"].is_object());

    // 9 x 9 samples over 8 m: one sample per meter from -4 to 4, a slope of distinct heights.
    let hf = regia_asset::Heightfield {
        width: 9,
        height: 9,
        samples: (0..81).map(|i| i * 123).collect(),
    };
    let terrain = Terrain::new(
        &hf,
        8.0,
        100.0,
        0.0,
        regia_terrain::CdlodConfig::default(),
        2,
        regia_terrain::TerrainLayers::default(),
    )
    .expect("terrain");
    let terrain = agent.app.world_mut().spawn(terrain).id();
    let road = agent.app.world_mut().spawn_empty().id();
    let original = agent.heights(terrain);

    let attach = agent.call(
        "editor.terrain_spline",
        json!({"op": "attach", "entity": road.to_bits(), "terrain": terrain.to_bits(),
               "points": [[-4.0, 10.0, 0.0], [0.0, 10.0, 0.0], [4.0, 10.0, 0.0]],
               "width": 2.0, "falloff": 1.0}),
    );
    assert_eq!(attach["undoable"], true);
    assert!(attach["changed"].as_u64().is_some_and(|c| c > 0), "{attach}");
    assert_eq!(agent.height_at(terrain, 0.0, 0.0), 10.0);
    // A sample 3 m off a straight road is past its 2 m reach (half width 1 m plus falloff 1 m).
    assert_eq!(
        agent.height_at(terrain, 0.0, 3.0).to_bits(),
        original[agent.index(terrain, 0.0, 3.0)].to_bits()
    );
    let attached = agent.heights(terrain);

    let moved = agent.call(
        "editor.terrain_spline",
        json!({"op": "move_point", "entity": road.to_bits(), "index": 1, "position": [0.0, 10.0, 3.0]}),
    );
    assert!(moved["changed"].as_u64().is_some_and(|c| c > 0), "{moved}");
    assert_eq!(agent.height_at(terrain, 0.0, 3.0), 10.0);
    let center = agent.index(terrain, 0.0, 0.0);
    assert_eq!(
        agent.height_at(terrain, 0.0, 0.0).to_bits(),
        original[center].to_bits(),
        "the area the road left is back to its own heights"
    );
    let after_move = agent.heights(terrain);

    let got = agent.call(
        "editor.terrain_spline",
        json!({"op": "get", "entity": road.to_bits()}),
    );
    assert_eq!(got["attached"], true);
    assert_eq!(got["points"][1]["position"], json!([0.0, 10.0, 3.0]));
    assert_eq!(got["points"][0]["width"], 2.0);

    let depth = agent.undo_depth();
    let error = agent
        .dispatch(
            "editor.terrain_spline",
            json!({"op": "set", "entity": road.to_bits(), "index": 99, "width": 2.0}),
        )
        .error
        .expect("point index past the end");
    assert_eq!(error.data.expect("code")["code"], "terrain_spline_invalid");
    assert!(
        agent
            .dispatch(
                "editor.terrain_spline",
                json!({"op": "set", "entity": road.to_bits(), "width": -2.0}),
            )
            .error
            .is_some(),
        "the contract refuses a negative width before the handler"
    );
    assert_eq!(agent.undo_depth(), depth);
    assert_eq!(agent.heights(terrain), after_move);

    agent.call("editor.undo", json!({}));
    assert_eq!(agent.heights(terrain), attached);
    agent.call("editor.undo", json!({}));
    assert_eq!(agent.heights(terrain), original);
    assert!(
        agent
            .app
            .world()
            .get::<regia_scene::spline::Spline>(road)
            .is_none()
    );
    agent.call("editor.redo", json!({}));
    agent.call("editor.redo", json!({}));
    assert_eq!(agent.heights(terrain), after_move);
    let _ = std::fs::remove_dir_all(&root);
}

/// The 9 x 9 sloped test terrain (one sample per meter from -4 to 4).
fn slope_terrain() -> Terrain {
    let hf = regia_asset::Heightfield {
        width: 9,
        height: 9,
        samples: (0..81).map(|i| i * 123).collect(),
    };
    Terrain::new(
        &hf,
        8.0,
        100.0,
        0.0,
        regia_terrain::CdlodConfig::default(),
        2,
        regia_terrain::TerrainLayers::default(),
    )
    .expect("terrain")
}

fn point_count(agent: &mut Agent, entity: u64) -> usize {
    let got = agent.call("editor.terrain_spline", json!({"op": "get", "entity": entity}));
    got["points"].as_array().map_or(0, Vec::len)
}

#[test]
fn split_makes_two_attached_roads_and_join_puts_them_back_each_one_undo_step() {
    let root = regia_test_utils::unique_temp_dir("terrain_splines_split_join");
    let mut agent = Agent::new(&root);
    let terrain = agent.app.world_mut().spawn(slope_terrain()).id();
    let road = agent.app.world_mut().spawn_empty().id();
    let original = agent.heights(terrain);
    agent.call(
        "editor.terrain_spline",
        json!({"op": "attach", "entity": road.to_bits(), "terrain": terrain.to_bits(),
               "points": [[-4.0, 10.0, 0.0], [-1.0, 10.0, 0.0], [1.0, 10.0, 0.0], [4.0, 10.0, 0.0]],
               "width": 2.0, "falloff": 1.0}),
    );
    let road_heights = agent.heights(terrain);
    let depth = agent.undo_depth();

    for index in [0, 3, 9] {
        let error = agent
            .dispatch(
                "editor.terrain_spline",
                json!({"op": "split", "entity": road.to_bits(), "index": index}),
            )
            .error
            .expect("split needs an inner point");
        assert_eq!(error.data.expect("code")["code"], "terrain_spline_invalid");
    }
    assert_eq!(agent.undo_depth(), depth);

    let split = agent.call(
        "editor.terrain_spline",
        json!({"op": "split", "entity": road.to_bits(), "index": 1}),
    );
    assert_eq!(split["undoable"], true);
    assert_eq!(agent.undo_depth(), depth + 1, "a split is one undo step");
    let tail = split["new_entity"].as_u64().expect("new_entity");
    assert_eq!(point_count(&mut agent, road.to_bits()), 2);
    assert_eq!(point_count(&mut agent, tail), 3);
    let got = agent.call("editor.terrain_spline", json!({"op": "get", "entity": tail}));
    assert_eq!(got["attached"], true, "{got}");
    assert_eq!(got["points"][0]["position"], json!([-1.0, 10.0, 0.0]));
    assert_eq!(
        agent.heights(terrain),
        road_heights,
        "the two halves cover the same road"
    );

    // The tail moves on its own: the head's ground stays a road.
    agent.call(
        "editor.terrain_spline",
        json!({"op": "move_point", "entity": tail, "index": 2, "position": [4.0, 10.0, 3.0]}),
    );
    assert_eq!(agent.height_at(terrain, -3.0, 0.0), 10.0);
    assert_eq!(agent.height_at(terrain, 4.0, 3.0), 10.0);
    agent.call("editor.undo", json!({}));
    assert_eq!(agent.heights(terrain), road_heights);

    let join = agent.call(
        "editor.terrain_spline",
        json!({"op": "join", "entity": road.to_bits(), "other": tail}),
    );
    assert_eq!(join["removed"], tail);
    assert_eq!(agent.undo_depth(), depth + 2, "a join is one undo step");
    assert_eq!(
        point_count(&mut agent, road.to_bits()),
        4,
        "the shared end point welds into one"
    );
    assert!(
        agent.app.world().get_entity(Entity::from_bits(tail)).is_err(),
        "the joined spline's entity is deleted"
    );
    assert_eq!(agent.heights(terrain), road_heights);

    // Undo the join: the tail comes back attached and still edits its own road.
    agent.call("editor.undo", json!({}));
    let restored = agent
        .app
        .world()
        .resource::<regia_editor::terrain_spline::TerrainSplines>()
        .entities()
        .find(|bits| *bits != road.to_bits())
        .expect("the tail is attached again");
    assert_eq!(point_count(&mut agent, road.to_bits()), 2);
    assert_eq!(point_count(&mut agent, restored), 3);
    assert_eq!(agent.heights(terrain), road_heights);
    agent.call(
        "editor.terrain_spline",
        json!({"op": "move_point", "entity": restored, "index": 2, "position": [4.0, 10.0, 3.0]}),
    );
    assert_eq!(agent.height_at(terrain, 4.0, 3.0), 10.0);
    agent.call("editor.undo", json!({}));
    // That move was a new command, so the join is no longer on the redo stack.
    assert_eq!(agent.undo_depth(), depth + 1);

    // Undo the split: one road again.
    agent.call("editor.undo", json!({}));
    assert_eq!(point_count(&mut agent, road.to_bits()), 4);
    let splines = |agent: &Agent| {
        agent
            .app
            .world()
            .resource::<regia_editor::terrain_spline::TerrainSplines>()
            .len()
    };
    assert_eq!(splines(&agent), 1);
    assert_eq!(agent.heights(terrain), road_heights);

    // Redo the split: the tail comes back attached beside the head.
    agent.call("editor.redo", json!({}));
    assert_eq!(point_count(&mut agent, road.to_bits()), 2);
    assert_eq!(splines(&agent), 2);
    let tail = agent
        .app
        .world()
        .resource::<regia_editor::terrain_spline::TerrainSplines>()
        .entities()
        .find(|bits| *bits != road.to_bits())
        .expect("the redone split attaches the tail");
    assert_eq!(point_count(&mut agent, tail), 3);
    assert_eq!(agent.heights(terrain), road_heights);

    // Join again, then undo and redo the join.
    agent.call(
        "editor.terrain_spline",
        json!({"op": "join", "entity": road.to_bits(), "other": tail}),
    );
    assert_eq!(point_count(&mut agent, road.to_bits()), 4);
    agent.call("editor.undo", json!({}));
    assert_eq!(point_count(&mut agent, road.to_bits()), 2);
    agent.call("editor.redo", json!({}));
    assert_eq!(point_count(&mut agent, road.to_bits()), 4);
    assert_eq!(splines(&agent), 1);
    assert_eq!(agent.heights(terrain), road_heights);

    agent.call("editor.undo", json!({}));
    agent.call("editor.undo", json!({}));
    agent.call("editor.undo", json!({}));
    assert_eq!(agent.heights(terrain), original);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn join_refuses_itself_a_detached_spline_and_another_terrain() {
    let root = regia_test_utils::unique_temp_dir("terrain_splines_join_refusals");
    let mut agent = Agent::new(&root);
    let first = agent.app.world_mut().spawn(slope_terrain()).id();
    let second = agent.app.world_mut().spawn(slope_terrain()).id();
    let a = agent.app.world_mut().spawn_empty().id();
    let b = agent.app.world_mut().spawn_empty().id();
    let loose = agent.app.world_mut().spawn_empty().id();
    for (road, terrain) in [(a, first), (b, second)] {
        agent.call(
            "editor.terrain_spline",
            json!({"op": "attach", "entity": road.to_bits(), "terrain": terrain.to_bits(),
                   "points": [[-4.0, 10.0, 0.0], [4.0, 10.0, 0.0]], "width": 2.0, "falloff": 1.0}),
        );
    }
    let depth = agent.undo_depth();
    for other in [a, b, loose] {
        let error = agent
            .dispatch(
                "editor.terrain_spline",
                json!({"op": "join", "entity": a.to_bits(), "other": other.to_bits()}),
            )
            .error
            .expect("join refused");
        assert_eq!(error.data.expect("code")["code"], "terrain_spline_invalid");
    }
    assert_eq!(agent.undo_depth(), depth);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn paint_and_mesh_through_agent_round_trip_and_undo() {
    let root = regia_test_utils::unique_temp_dir("terrain_splines_paint_mesh_agent");
    let mut agent = Agent::new(&root);
    let layers = regia_terrain::LayerWeightMap::new(9, 9, 2).expect("layers");
    let terrain = agent
        .app
        .world_mut()
        .spawn((slope_terrain(), regia_terrain::TerrainPaint(layers)))
        .id();
    let road = agent.app.world_mut().spawn_empty().id();
    agent.call(
        "editor.terrain_spline",
        json!({"op": "attach", "entity": road.to_bits(), "terrain": terrain.to_bits(),
               "points": [[-4.0, 10.0, 0.0], [4.0, 10.0, 0.0]], "width": 2.0, "falloff": 1.0}),
    );

    let paint = agent.call(
        "editor.terrain_spline",
        json!({"op": "paint", "entity": road.to_bits(), "layer": 1, "strength": 0.8}),
    );
    assert_eq!(paint["undoable"], true);
    assert!(paint["painted"].as_u64().is_some_and(|n| n > 0), "{paint}");

    let prefab = "01234567-89ab-cdef-0123-456789abcdef";
    let mesh = agent.call(
        "editor.terrain_spline",
        json!({"op": "mesh", "entity": road.to_bits(), "prefab": prefab, "spacing": 2.0, "offset": 1.0}),
    );
    assert_eq!(mesh["undoable"], true);
    regia_editor::terrain_spline::frame_effects(agent.app.world_mut());

    let got = agent.call(
        "editor.terrain_spline",
        json!({"op": "get", "entity": road.to_bits()}),
    );
    assert_eq!(got["paint"]["layer"], 1);
    assert!(
        (got["paint"]["strength"].as_f64().expect("strength") - 0.8).abs() < 1e-4,
        "{got}"
    );
    assert_eq!(got["mesh"]["prefab"], prefab);
    assert_eq!(got["mesh"]["spacing"], 2.0);
    assert_eq!(got["mesh"]["offset"], 1.0);
    assert!(
        got["mesh"]["instances"].as_u64().is_some_and(|n| n >= 4),
        "expected placed meshes along an 8 m road at 2 m spacing: {got}"
    );

    // Clear paint and meshes, then undo both and confirm they return.
    agent.call(
        "editor.terrain_spline",
        json!({"op": "paint", "entity": road.to_bits(), "layer": -1}),
    );
    agent.call(
        "editor.terrain_spline",
        json!({"op": "mesh", "entity": road.to_bits(), "prefab": ""}),
    );
    regia_editor::terrain_spline::frame_effects(agent.app.world_mut());
    let cleared = agent.call(
        "editor.terrain_spline",
        json!({"op": "get", "entity": road.to_bits()}),
    );
    assert!(cleared["paint"].is_null(), "{cleared}");
    assert!(cleared["mesh"].is_null(), "{cleared}");

    agent.call("editor.undo", json!({}));
    agent.call("editor.undo", json!({}));
    regia_editor::terrain_spline::frame_effects(agent.app.world_mut());
    let restored = agent.call(
        "editor.terrain_spline",
        json!({"op": "get", "entity": road.to_bits()}),
    );
    assert_eq!(restored["paint"]["layer"], 1);
    assert_eq!(restored["mesh"]["prefab"], prefab);
    assert!(
        restored["mesh"]["instances"].as_u64().is_some_and(|n| n >= 4),
        "{restored}"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn join_reverses_opposite_direction_and_welds_close_ends() {
    let root = regia_test_utils::unique_temp_dir("terrain_splines_join_reverse");
    let mut agent = Agent::new(&root);
    let terrain = agent.app.world_mut().spawn(slope_terrain()).id();
    let a = agent.app.world_mut().spawn_empty().id();
    let b = agent.app.world_mut().spawn_empty().id();
    // `a` runs from -4 to 0; `b` runs from 4 to 0 (opposite direction, meeting at x = 0).
    agent.call(
        "editor.terrain_spline",
        json!({"op": "attach", "entity": a.to_bits(), "terrain": terrain.to_bits(),
               "points": [[-4.0, 10.0, 0.0], [0.0, 10.0, 0.0]], "width": 2.0, "falloff": 1.0}),
    );
    agent.call(
        "editor.terrain_spline",
        json!({"op": "attach", "entity": b.to_bits(), "terrain": terrain.to_bits(),
               "points": [[4.0, 10.0, 0.0], [0.0, 10.0, 0.0]], "width": 2.0, "falloff": 1.0}),
    );
    let depth = agent.undo_depth();
    agent.call(
        "editor.terrain_spline",
        json!({"op": "join", "entity": a.to_bits(), "other": b.to_bits()}),
    );
    assert_eq!(agent.undo_depth(), depth + 1);
    let got = agent.call(
        "editor.terrain_spline",
        json!({"op": "get", "entity": a.to_bits()}),
    );
    let pts = got["points"].as_array().expect("points");
    assert_eq!(pts.len(), 3, "meeting ends weld into one point: {got}");
    assert_eq!(pts[0]["position"], json!([-4.0, 10.0, 0.0]));
    assert_eq!(pts[1]["position"], json!([0.0, 10.0, 0.0]));
    assert_eq!(pts[2]["position"], json!([4.0, 10.0, 0.0]));
    assert_eq!(agent.height_at(terrain, 2.0, 0.0), 10.0);

    agent.call("editor.undo", json!({}));
    assert_eq!(point_count(&mut agent, a.to_bits()), 2);
    agent.call("editor.redo", json!({}));
    assert_eq!(point_count(&mut agent, a.to_bits()), 3);
    let _ = std::fs::remove_dir_all(&root);
}
