// SPDX-License-Identifier: MPL-2.0
//! Spline water bodies through the registered agent surface (WLD-13, ADR-14915): Create makes a
//! river, lake or ocean edge; width, depth and flow handles edit it; carving lowers the terrain
//! under it and gives every sample back on removal; each edit is one undo step.

use regia_app::prelude::*;
use regia_editor::agent_ext;
use regia_editor::command::UndoStack;
use regia_editor::water_spline::{self, WaterKind};
use regia_scene::spline::Spline;
use regia_terrain::Terrain;
use regia_terrain::water_body::{WaterBody, WaterShape};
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
        // The project allows terrain edits unless a test turns the policy off.
        app.world_mut()
            .insert_resource(regia_procgen::world::ProcGenSettings {
                terrain_edits: true,
                ..Default::default()
            });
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

    fn water(&mut self, params: Value) -> Value {
        self.call("editor.water_spline", params)
    }

    /// One editor frame of water upkeep, as the shell runs it.
    fn frame(&mut self) {
        water_spline::frame_effects(self.app.world_mut());
    }

    fn create(&mut self, kind: &str, at: [f32; 3]) -> u64 {
        let out = self.call("editor.create_entity", json!({ "kind": kind, "translation": at }));
        out["entity"].as_u64().expect("entity")
    }

    fn entity(&self, bits: u64) -> Entity {
        Entity::try_from_bits(bits).expect("entity bits")
    }

    fn body(&self, bits: u64) -> Option<WaterBody> {
        self.app.world().get::<WaterBody>(self.entity(bits)).cloned()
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

    fn undo_depth(&self) -> usize {
        self.app.world().resource::<UndoStack>().undo_depth()
    }

    fn undo(&mut self) {
        self.call("editor.undo", json!({}));
    }
}

/// FNV-1a over the bits of every height: equal hashes mean bit-identical terrain.
fn hash(heights: &[f32]) -> u64 {
    heights.iter().fold(0xcbf2_9ce4_8422_2325_u64, |h, v| {
        v.to_bits()
            .to_le_bytes()
            .iter()
            .fold(h, |h, b| (h ^ u64::from(*b)).wrapping_mul(0x0000_0100_0000_01b3))
    })
}

/// 161 x 161 samples over 80 m (one per 0.5 m, from -40 to 40), flat at height 0.
fn flat_terrain(agent: &mut Agent) -> Entity {
    let hf = regia_asset::Heightfield {
        width: 161,
        height: 161,
        samples: vec![0; 161 * 161],
    };
    let terrain = Terrain::new(
        &hf,
        80.0,
        100.0,
        0.0,
        regia_terrain::CdlodConfig::default(),
        2,
        regia_terrain::TerrainLayers::default(),
    )
    .expect("terrain");
    agent.app.world_mut().spawn(terrain).id()
}

fn handle(got: &Value, name: &str, index: u64) -> [f32; 3] {
    let h = got["handles"]
        .as_array()
        .expect("handles")
        .iter()
        .find(|h| h["name"] == name && h["index"] == index)
        .unwrap_or_else(|| panic!("no {name} handle on point {index}: {got}"));
    let p = h["position"].as_array().expect("position");
    [0, 1, 2].map(|i| p[i].as_f64().expect("coordinate") as f32)
}

#[test]
fn water_spline_method_is_registered_and_create_menu_has_the_three_kinds() {
    assert!(
        agent_ext::all_methods()
            .iter()
            .any(|(s, _)| s.name == "editor.water_spline")
    );
    for kind in ["river", "lake", "ocean_edge"] {
        assert!(regia_editor::shapes::create_kinds().contains(&kind), "{kind}");
    }
}

/// Acceptance 1: Create ▸ River places a valid river with the defaults in one undo step, and
/// undoing it leaves the terrain bit-identical.
#[test]
fn create_river_is_one_undo_step_and_undo_restores_the_terrain() {
    let root = regia_test_utils::unique_temp_dir("spline_water_create");
    let mut agent = Agent::new(&root);
    let terrain = flat_terrain(&mut agent);
    let before = hash(&agent.heights(terrain));
    let depth = agent.undo_depth();
    let river = agent.create("river", [0.0, 0.0, 0.0]);
    assert_eq!(agent.undo_depth(), depth + 1, "one undo step");
    let got = agent.water(json!({ "op": "get", "entity": river }));
    assert_eq!(got["kind"], "river");
    assert_eq!(got["valid"], true, "{got}");
    assert_eq!(got["points"].as_array().map(Vec::len), Some(3));
    assert_eq!(got["points"][0]["width"], 4.0);
    assert_eq!(got["points"][0]["depth"], 1.5);
    assert_eq!(got["points"][0]["speed"], 1.0);
    let body = agent.body(river).expect("water body");
    let WaterShape::Ribbon { points } = &body.shape else {
        panic!("a river is a ribbon: {:?}", body.shape);
    };
    // About 20 m at a step of 0.5 m or less: at least 41 samples from x = -10 to 10.
    assert!(points.len() >= 41, "{} samples", points.len());
    assert!(
        got["step_m"].as_f64().is_some_and(|s| s > 0.0 && s <= 0.5),
        "{got}"
    );
    assert!((points[0].position[0] + 10.0).abs() < 1.0e-3, "{:?}", points[0]);
    let probe = body.probe(0.0, 0.0).expect("water at the middle");
    assert!(
        (probe.depth.expect("ribbon depth") - 1.5).abs() < 0.01,
        "{probe:?}"
    );
    assert!((probe.half_width - 2.0).abs() < 0.01, "{probe:?}");
    assert_eq!(got["carve"]["state"], "applied", "{got}");
    assert!(agent.height_at(terrain, 0.0, 0.0) < -1.0, "carved");
    agent.undo();
    agent.frame();
    assert!(
        agent.app.world().get_entity(agent.entity(river)).is_err(),
        "the river is gone"
    );
    assert_eq!(hash(&agent.heights(terrain)), before, "terrain bit-identical");
    std::fs::remove_dir_all(&root).ok();
}

/// Acceptance 2: dragging a width handle from 4 m to 6 m moves each bank 1 m when symmetric; an
/// asymmetric drag keeps the far bank within 1 mm.
#[test]
fn width_drag_moves_banks_and_asymmetric_keeps_the_far_bank() {
    let root = regia_test_utils::unique_temp_dir("spline_water_width");
    let mut agent = Agent::new(&root);
    let river = agent.create("river", [0.0, 0.0, 0.0]);
    let got = agent.water(json!({ "op": "get", "entity": river }));
    let left = handle(&got, "width_left", 1);
    let right = handle(&got, "width_right", 1);
    // Flowing along +X, the right bank is +Z.
    assert!(
        (right[2] - 2.0).abs() < 1.0e-4 && (left[2] + 2.0).abs() < 1.0e-4,
        "{left:?} {right:?}"
    );

    let depth = agent.undo_depth();
    let out = agent.water(json!({ "op": "drag", "entity": river, "handle": "width_right",
        "index": 1, "to": [0.0, 0.0, 3.0], "symmetric": true }));
    assert_eq!(agent.undo_depth(), depth + 1, "one undo step per drag");
    assert_eq!(out["points"][1]["width"], 6.0);
    assert!((handle(&out, "width_right", 1)[2] - 3.0).abs() < 1.0e-4);
    assert!((handle(&out, "width_left", 1)[2] + 3.0).abs() < 1.0e-4);
    agent.undo();

    let out = agent.water(json!({ "op": "drag", "entity": river, "handle": "width_right",
        "index": 1, "to": [0.0, 0.0, 4.0] }));
    assert_eq!(out["points"][1]["width"], 6.0, "{out}");
    let far = handle(&out, "width_left", 1);
    assert!(
        (far[2] - left[2]).abs() < 1.0e-3,
        "far bank kept: {far:?} vs {left:?}"
    );
    assert!((handle(&out, "width_right", 1)[2] - 4.0).abs() < 1.0e-3);
    std::fs::remove_dir_all(&root).ok();
}

/// Acceptance 3: a depth drag changes the carved bed after release, and the surface query
/// reports the new depth within 1 cm.
#[test]
fn depth_drag_recarves_on_release_and_probe_reports_it() {
    let root = regia_test_utils::unique_temp_dir("spline_water_depth");
    let mut agent = Agent::new(&root);
    let terrain = flat_terrain(&mut agent);
    let river = agent.create("river", [0.0, 0.0, 0.0]);
    let bed = agent.height_at(terrain, 0.0, 0.0);
    assert!((bed + 1.5).abs() < 0.01, "the default bed: {bed}");
    // Mid-drag the carve waits; the release carves.
    let world = agent.app.world_mut();
    let entity = Entity::try_from_bits(river).expect("entity");
    assert!(water_spline::begin_drag(
        world,
        entity,
        water_spline::HandleKind::Depth,
        1
    ));
    water_spline::update_drag(world, regia_core::math::Vec3::new(0.0, -3.0, 0.0), false);
    water_spline::frame_effects(world);
    water_spline::frame_effects(world);
    assert_eq!(
        agent.height_at(terrain, 0.0, 0.0).to_bits(),
        bed.to_bits(),
        "no carve during the drag"
    );
    assert!(water_spline::end_drag(agent.app.world_mut()));
    let bed = agent.height_at(terrain, 0.0, 0.0);
    assert!((bed + 3.0).abs() < 0.01, "carved to 3 m after release: {bed}");
    let probe = agent.body(river).and_then(|b| b.probe(0.0, 0.0)).expect("water");
    assert!(
        (probe.depth.expect("ribbon depth") - 3.0).abs() < 0.01,
        "{probe:?}"
    );
    std::fs::remove_dir_all(&root).ok();
}

/// Acceptance 4: reverse flow swaps the point order and the flow at the midpoint changes sign.
#[test]
fn reverse_swaps_point_order_and_flips_the_flow() {
    let root = regia_test_utils::unique_temp_dir("spline_water_reverse");
    let mut agent = Agent::new(&root);
    let river = agent.create("river", [0.0, 0.0, 0.0]);
    let got = agent.water(json!({ "op": "get", "entity": river }));
    let flow = got["flow_mid"].clone();
    let first = got["points"][0]["position"].clone();
    let last = got["points"][2]["position"].clone();
    assert!(flow[0].as_f64().expect("flow x") > 0.5, "{flow}");
    let out = agent.water(json!({ "op": "reverse", "entity": river }));
    assert_eq!(out["points"][0]["position"], last);
    assert_eq!(out["points"][2]["position"], first);
    let flipped = &out["flow_mid"];
    assert!(
        (flipped[0].as_f64().expect("x") + flow[0].as_f64().expect("x")).abs() < 1.0e-4,
        "{flow} vs {flipped}"
    );
    assert!(flipped[0].as_f64().expect("x") < -0.5);
    std::fs::remove_dir_all(&root).ok();
}

/// Acceptance 5: a self-intersecting lake reports a named error and builds no water; fixing it
/// builds the water again.
#[test]
fn self_intersecting_lake_has_a_named_error_and_no_water_until_fixed() {
    let root = regia_test_utils::unique_temp_dir("spline_water_bowtie");
    let mut agent = Agent::new(&root);
    let lake = agent.create("lake", [0.0, 0.0, 0.0]);
    assert!(agent.body(lake).is_some());
    for (index, at) in [
        (0, [10.0, 0.0, 10.0]),
        (1, [-10.0, 0.0, -10.0]),
        (2, [10.0, 0.0, -10.0]),
        (3, [-10.0, 0.0, 10.0]),
    ] {
        agent.water(json!({ "op": "move_point", "entity": lake, "index": index, "position": at }));
    }
    let got = agent.water(json!({ "op": "get", "entity": lake }));
    assert_eq!(got["valid"], false, "{got}");
    assert_eq!(got["error"]["code"], "water_spline_self_intersects", "{got}");
    assert!(agent.body(lake).is_none(), "no water");
    agent.water(json!({ "op": "move_point", "entity": lake, "index": 1, "position": [10.0, 0.0, -10.0] }));
    let got = agent
        .water(json!({ "op": "move_point", "entity": lake, "index": 2, "position": [-10.0, 0.0, -10.0] }));
    assert_eq!(got["valid"], true, "{got}");
    assert!(got["error"].is_null());
    assert!(
        agent.body(lake).and_then(|b| b.probe(0.0, 0.0)).is_some(),
        "water again"
    );
    std::fs::remove_dir_all(&root).ok();
}

/// Acceptance 6: carve then delete gives back every carved sample bit for bit, except one sculpted
/// after the carve, which keeps the sculpt.
#[test]
fn remove_restores_carved_samples_and_keeps_later_sculpts() {
    let root = regia_test_utils::unique_temp_dir("spline_water_remove");
    let mut agent = Agent::new(&root);
    let terrain = flat_terrain(&mut agent);
    let original = agent.heights(terrain);
    let river = agent.create("river", [0.0, 0.0, 0.0]);
    let carved = agent.heights(terrain);
    assert_ne!(hash(&carved), hash(&original), "the river carved");
    // Sculpt one carved sample.
    let (col, row) = {
        let map = &agent.app.world().get::<Terrain>(terrain).expect("terrain").map;
        let [c, r] = map.world_to_grid(5.0, 0.0);
        (c.round() as u32, r.round() as u32)
    };
    {
        let world = agent.app.world_mut();
        world
            .entity_mut(terrain)
            .insert(regia_terrain::TerrainEdits::default());
        let mut q = world.query::<(&mut Terrain, &mut regia_terrain::TerrainEdits)>();
        let (mut t, mut edits) = q.get_mut(world, terrain).expect("terrain");
        let rect = regia_terrain::DirtyRect {
            col_start: col,
            col_end: col + 1,
            row_start: row,
            row_end: row + 1,
        };
        regia_terrain::apply_height_patch(&mut t, &mut edits, rect, &[-7.25]).expect("sculpt");
    }
    let out = agent.water(json!({ "op": "remove", "entity": river }));
    assert_eq!(out["removed"], true);
    agent.frame();
    let after = agent.heights(terrain);
    let width = 161usize;
    let sculpted = row as usize * width + col as usize;
    assert_eq!(after[sculpted], -7.25, "the sculpt stays");
    for (i, (a, o)) in after.iter().zip(&original).enumerate() {
        if i != sculpted {
            assert_eq!(a.to_bits(), o.to_bits(), "sample {i} restored");
        }
    }
    // Undoing the removal brings the river and its carve back. The restored entity is respawned
    // from the despawn snapshot, so it carries a new id: find it by kind. A spline seen for the
    // first time carves once it has held still for a frame, so the shell needs two frames.
    agent.undo();
    agent.frame();
    agent.frame();
    let restored = {
        let world = agent.app.world_mut();
        let mut q = world.query::<(&Spline, &WaterBody)>();
        q.iter(world)
            .filter(|(s, _)| water_spline::water_kind(s) == Some(WaterKind::River))
            .count()
    };
    assert_eq!(restored, 1, "undo restores the river and its water body");
    assert!(agent.height_at(terrain, 0.0, 0.0) < -1.0);
    std::fs::remove_dir_all(&root).ok();
}

/// Acceptance 7: a lower-only river across a carved lake never raises a lake-bed sample; a set
/// carve over the same samples is refused with a named reason.
#[test]
fn lower_only_stacking_never_raises_and_set_overlap_is_refused() {
    let root = regia_test_utils::unique_temp_dir("spline_water_stack");
    let mut agent = Agent::new(&root);
    let terrain = flat_terrain(&mut agent);
    let _lake = agent.create("lake", [0.0, 0.0, 0.0]);
    let lake_bed = agent.heights(terrain);
    let river = agent.create("river", [0.0, 0.0, 0.0]);
    agent.water(json!({ "op": "set_point", "entity": river, "depth": 0.5 }));
    let stacked = agent.heights(terrain);
    let mut lowered = 0;
    for (s, l) in stacked.iter().zip(&lake_bed) {
        assert!(s <= l, "a lake-bed sample rose: {l} -> {s}");
        if s < l {
            lowered += 1;
        }
    }
    assert!(lowered > 0, "the river carved past the lake's shore");
    let out = agent.water(json!({ "op": "carve", "entity": river, "blend": "set" }));
    assert_eq!(out["carve"]["state"], "refused", "{out}");
    assert_eq!(out["carve"]["code"], "water_carve_overlap", "{out}");
    std::fs::remove_dir_all(&root).ok();
}

/// Acceptance 8: with the project's terrain-edit policy off the carve is refused with a named
/// diagnostic, the terrain is untouched and the water is still built.
#[test]
fn terrain_edit_policy_off_refuses_the_carve_but_builds_the_water() {
    let root = regia_test_utils::unique_temp_dir("spline_water_policy");
    let mut agent = Agent::new(&root);
    agent
        .app
        .world_mut()
        .resource_mut::<regia_procgen::world::ProcGenSettings>()
        .terrain_edits = false;
    let terrain = flat_terrain(&mut agent);
    let before = hash(&agent.heights(terrain));
    let river = agent.create("river", [0.0, 0.0, 0.0]);
    let got = agent.water(json!({ "op": "get", "entity": river }));
    assert_eq!(got["carve"]["state"], "refused", "{got}");
    assert_eq!(got["carve"]["code"], "water_carve_not_allowed", "{got}");
    assert_eq!(got["valid"], true);
    assert!(agent.body(river).is_some());
    assert_eq!(hash(&agent.heights(terrain)), before);
    std::fs::remove_dir_all(&root).ok();
}

/// Acceptance 9: an ocean edge has water 5 m out on its water side and none 5 m in on its land
/// side.
#[test]
fn ocean_edge_has_water_on_the_water_side_only() {
    let root = regia_test_utils::unique_temp_dir("spline_water_ocean");
    let mut agent = Agent::new(&root);
    let ocean = agent.create("ocean_edge", [0.0, 0.0, 0.0]);
    let body = agent.body(ocean).expect("ocean body");
    // The shore runs along +X; the sea is on its right, +Z.
    assert!(body.probe(0.0, 5.0).is_some(), "water on the water side");
    assert!(body.probe(0.0, -5.0).is_none(), "dry on the land side");
    assert!(
        body.probe(-15.0, 5.0).is_some(),
        "the sea runs past the shore's ends"
    );
    std::fs::remove_dir_all(&root).ok();
}

/// Acceptance 10: the derived shape and the carve are byte-identical across runs.
#[test]
fn shape_and_carve_are_byte_identical_across_runs() {
    let run = || {
        let root = regia_test_utils::unique_temp_dir("spline_water_determinism");
        let mut agent = Agent::new(&root);
        let terrain = flat_terrain(&mut agent);
        let river = agent.create("river", [0.5, 0.0, 0.25]);
        agent.water(json!({ "op": "move_point", "entity": river, "index": 1, "position": [0.7, -0.2, 3.1] }));
        agent.water(json!({ "op": "set_point", "entity": river, "index": 2, "width": 7.3, "depth": 2.2 }));
        let lake = agent.create("lake", [-20.0, 0.0, -20.0]);
        let body = ron::to_string(&agent.body(river).expect("river")).expect("ron")
            + &ron::to_string(&agent.body(lake).expect("lake")).expect("ron");
        let heights: Vec<u32> = agent.heights(terrain).iter().map(|h| h.to_bits()).collect();
        std::fs::remove_dir_all(&root).ok();
        (body, heights)
    };
    let a = run();
    let b = run();
    assert_eq!(a.0, b.0, "the shapes");
    assert!(a.1 == b.1, "the carves");
}

/// Acceptance 11 (the saved half): a water spline's spline and body saved and reloaded are kept
/// as they are; the upkeep does not rewrite a body that already matches.
#[test]
fn reload_keeps_the_saved_body_without_regenerating() {
    let root = regia_test_utils::unique_temp_dir("spline_water_reload");
    let mut agent = Agent::new(&root);
    let river = agent.create("river", [2.0, 0.0, 1.0]);
    agent.water(json!({ "op": "set_point", "entity": river, "index": 0, "width": 9.0 }));
    let spline = agent
        .app
        .world()
        .get::<Spline>(agent.entity(river))
        .cloned()
        .expect("spline");
    let body = agent.body(river).expect("body");
    let transform = *agent
        .app
        .world()
        .get::<regia_scene::Transform>(agent.entity(river))
        .expect("transform");
    // A second session: the same components loaded onto a fresh entity.
    let root2 = regia_test_utils::unique_temp_dir("spline_water_reload_b");
    let mut other = Agent::new(&root2);
    let loaded = other
        .app
        .world_mut()
        .spawn((transform, spline.clone(), body.clone()))
        .id();
    other.app.update();
    other.frame();
    other.frame();
    assert_eq!(other.app.world().get::<WaterBody>(loaded), Some(&body));
    assert_eq!(other.app.world().get::<Spline>(loaded), Some(&spline));
    assert_eq!(water_spline::water_kind(&spline), Some(WaterKind::River));
    std::fs::remove_dir_all(&root).ok();
    std::fs::remove_dir_all(&root2).ok();
}

/// Out-of-range values are clamped with a hint; a reversed speed asks for reverse.
#[test]
fn out_of_range_values_are_clamped_with_hints() {
    let root = regia_test_utils::unique_temp_dir("spline_water_clamp");
    let mut agent = Agent::new(&root);
    let river = agent.create("river", [0.0, 0.0, 0.0]);
    let out = agent
        .water(json!({ "op": "set_point", "entity": river, "width": 900.0, "depth": -1.0, "speed": -2.0 }));
    assert_eq!(out["points"][0]["width"], 500.0);
    assert_eq!(out["points"][1]["depth"], 0.0);
    assert_eq!(out["points"][2]["speed"], 0.0);
    let hints = out["hints"].to_string();
    assert!(hints.contains("clamped"), "{hints}");
    assert!(hints.contains("reverse"), "{hints}");
    let err = agent.dispatch(
        "editor.water_spline",
        json!({ "op": "drag", "entity": river, "handle": "bank", "index": 0, "to": [0.0, 0.0, 0.0] }),
    );
    let err = err.error.expect("refused");
    assert_eq!(err.data.expect("data")["code"], "water_spline_handle_unknown");
    std::fs::remove_dir_all(&root).ok();
}

/// A very long river raises its sample step to stay within the point limit and says so.
#[test]
fn long_river_raises_the_step_and_reports_it() {
    let mut spline = water_spline::new_water_spline(WaterKind::River);
    for (p, x) in spline.points.iter_mut().zip([-1500.0, 0.0, 1500.0]) {
        p.position.x = x;
    }
    let built = water_spline::build_shape(&spline, &regia_core::math::Affine3A::IDENTITY).expect("built");
    assert!(built.resampled.step_raised);
    assert!(built.resampled.samples.len() <= water_spline::MAX_SHAPE_POINTS);
    assert!(
        built
            .warnings
            .iter()
            .any(|w| w.starts_with("water_spline_step_raised"))
    );
    // A short one stays at or under the 0.5 m step.
    let short = water_spline::build_shape(
        &water_spline::new_water_spline(WaterKind::River),
        &regia_core::math::Affine3A::IDENTITY,
    )
    .expect("built");
    assert!(!short.resampled.step_raised && short.resampled.step_m <= water_spline::MAX_SEGMENT_M);
}

/// Drives one egui frame of the windowed `water_spline::viewport_input` over a 400×300 pane with
/// the given pointer events, returning whether the handles owned the pointer. `ctx` is the same
/// context for the whole stroke: the handle widget keeps its drag in egui memory.
fn view_input_frame(
    ctx: &egui::Context,
    app: &mut regia_app::App,
    view: &regia_editor::views::ViewCamera,
    pane: usize,
    events: Vec<egui::Event>,
) -> bool {
    let input = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(400.0, 300.0),
        )),
        events,
        ..Default::default()
    };
    let mut owned = false;
    let mut out = ctx.run_ui(input, |ui| {
        let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(400.0, 300.0));
        owned = water_spline::viewport_input(ui, app.world_mut(), view, rect, pane);
    });
    out.textures_delta.clear();
    owned
}

/// The windowed egui pass: the selected river's width handle is hovered, pressed, dragged and
/// released through `viewport_input`, which starts the drag on press, applies the width change to
/// the spline while dragging and commits one undo step on release. This is the egui path the
/// agent tests cannot reach (they bypass the painter).
#[test]
fn viewport_width_handle_strokes_start_drag_apply_and_commit() {
    let root = regia_test_utils::unique_temp_dir("spline_water_viewport");
    let mut agent = Agent::new(&root);
    let river = agent.create("river", [0.0, 0.0, 0.0]);
    let entity = agent.entity(river);
    let spline = agent.app.world().get::<Spline>(entity).expect("spline").clone();
    // The right bank of point 1, in the identity-affine world the created river sits in.
    let at = water_spline::handle_position(
        &spline,
        &regia_core::math::Affine3A::IDENTITY,
        1,
        water_spline::HandleKind::WidthRight,
    )
    .expect("a width handle");
    // The eye sits off the bank's slide axis as well as above it, so a bank move shifts the
    // view-facing drag plane. A grip rebuilt from the live spline would then miss the pointer.
    let view = regia_editor::views::ViewCamera {
        eye: at + regia_core::math::Vec3::new(3.0, 2.0, 4.0),
        target: at,
        fov_y: 0.8,
        near: 0.05,
        far: 100.0,
        ortho: false,
    };
    let size = regia_core::math::Vec2::new(400.0, 300.0);
    let px = view.project(at, size).expect("the handle is in view");
    let pos = egui::pos2(px.x, px.y);
    let pane = 0;
    let ctx = egui::Context::default();
    agent
        .app
        .world_mut()
        .resource_mut::<regia_editor::selection::Selection>()
        .select_only(&[entity]);

    // No handle owns the pointer before it is over the handle.
    assert!(!view_input_frame(
        &ctx,
        &mut agent.app,
        &view,
        pane,
        vec![egui::Event::PointerMoved(egui::pos2(8.0, 8.0))]
    ));
    // Hovering the projected handle picks it.
    assert!(view_input_frame(
        &ctx,
        &mut agent.app,
        &view,
        pane,
        vec![egui::Event::PointerMoved(pos)]
    ));
    let width0 = agent
        .app
        .world()
        .get::<Spline>(entity)
        .and_then(|s| water_spline::point_value(s, 1, water_spline::ATTR_WIDTH))
        .expect("a width");
    assert_eq!(width0, 4.0, "the default width");

    // Press on the handle begins the drag.
    let down = egui::Event::PointerButton {
        pos,
        button: egui::PointerButton::Primary,
        pressed: true,
        modifiers: egui::Modifiers::NONE,
    };
    assert!(view_input_frame(&ctx, &mut agent.app, &view, pane, vec![down]));
    assert!(
        agent
            .app
            .world()
            .get_resource::<water_spline::WaterSplineDrag>()
            .is_some_and(water_spline::WaterSplineDrag::dragging),
        "a drag is in progress"
    );
    let depth0 = agent.undo_depth();
    // Two samples. The second is the one a moving grip would mis-measure: the expected width is
    // the bank dragged on the plane through the handle where the stroke began.
    let step = egui::pos2(pos.x + 28.0, pos.y - 12.0);
    assert!(view_input_frame(
        &ctx,
        &mut agent.app,
        &view,
        pane,
        vec![egui::Event::PointerMoved(step)]
    ));
    let to = egui::pos2(pos.x + 56.0, pos.y - 24.0);
    assert!(view_input_frame(
        &ctx,
        &mut agent.app,
        &view,
        pane,
        vec![egui::Event::PointerMoved(to)]
    ));
    let (origin, dir) = view.ray(regia_core::math::Vec2::new(to.x, to.y), size);
    let t = regia_editor::handles::ray_plane(origin, dir, at, view.forward()).expect("the drag plane");
    let (expected, _) = water_spline::dragged(
        &spline,
        &regia_core::math::Affine3A::IDENTITY,
        1,
        water_spline::HandleKind::WidthRight,
        origin + dir * t,
        false,
    );
    let want = water_spline::point_value(&expected, 1, water_spline::ATTR_WIDTH).expect("expected width");
    let width1 = agent
        .app
        .world()
        .get::<Spline>(entity)
        .and_then(|s| water_spline::point_value(s, 1, water_spline::ATTR_WIDTH))
        .expect("a width");
    assert_ne!(want, width0, "the stroke asks for a different width");
    assert!(
        (width1 - want).abs() < 1.0e-3,
        "width {width1} landed off the start-plane stroke {want}"
    );
    assert_eq!(agent.undo_depth(), depth0, "no undo step mid-drag");

    // Release commits the drag as one undo step and ends it.
    let up = egui::Event::PointerButton {
        pos: to,
        button: egui::PointerButton::Primary,
        pressed: false,
        modifiers: egui::Modifiers::NONE,
    };
    view_input_frame(&ctx, &mut agent.app, &view, pane, vec![up]);
    assert!(
        !agent
            .app
            .world()
            .get_resource::<water_spline::WaterSplineDrag>()
            .is_some_and(water_spline::WaterSplineDrag::dragging),
        "the release ends the drag"
    );
    assert_eq!(agent.undo_depth(), depth0 + 1, "one undo step per stroke");
    std::fs::remove_dir_all(&root).ok();
}

/// A river whose downstream end is higher warns and still builds.
#[test]
fn uphill_river_warns_but_builds() {
    let mut spline = water_spline::new_water_spline(WaterKind::River);
    spline.points[2].position.y = 2.0;
    let built = water_spline::build_shape(&spline, &regia_core::math::Affine3A::IDENTITY).expect("built");
    assert!(
        built
            .warnings
            .iter()
            .any(|w| w.starts_with("water_spline_uphill")),
        "{:?}",
        built.warnings
    );
}
