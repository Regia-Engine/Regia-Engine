// SPDX-License-Identifier: MPL-2.0
//! Terrain rule previews and atomic bakes through editor tools and the real agent dispatcher.
use regia_app::prelude::*;
use regia_editor::command::UndoStack;
use regia_editor::terrain_rules::{self, operate_layers, operate_scatter};
use regia_terrain::{
    LayerDesc, Terrain, TerrainEditLayers, TerrainLayers, TerrainMap, TerrainPaint, TerrainScatterPaint,
};
use serde_json::{Value, json};
fn terrain() -> Terrain {
    let map = TerrainMap::from_heights(9, 9, vec![0.0; 81], 8.0, 8.0, 0.0).expect("map");
    Terrain::new(
        &map.to_heightfield(),
        8.0,
        8.0,
        0.0,
        Default::default(),
        1,
        TerrainLayers {
            layers: vec![
                LayerDesc::ground(),
                LayerDesc {
                    name: "rock".into(),
                    albedo: [0.5; 3],
                    ..LayerDesc::ground()
                },
            ],
            ..Default::default()
        },
    )
    .expect("terrain")
}
fn rules() -> Value {
    json!({"version":1,"seed":123,"fallback_layer":0,"layers":[{"name":"rock","target_layer":1}],"scatter":[{"name":"stones","class":"stones","min_spacing":1.0}]})
}
fn fixture() -> (World, Entity) {
    let mut world = World::new();
    world.insert_resource(UndoStack::new());
    let e = world.spawn(terrain()).id();
    operate_layers(
        &mut world,
        &json!({"entity":e.to_bits(),"op":"configure","rules":rules()}),
    )
    .expect("configure");
    (world, e)
}
fn finish(world: &mut World) -> Value {
    terrain_rules::wait_job(world);
    terrain_rules::tick_job(world);
    operate_layers(world, &json!({"op":"status"})).expect("status")
}
#[test]
fn layer_preview_is_read_only_and_apply_undo_redo_restore_exact_paint() {
    let (mut world, e) = fixture();
    operate_layers(&mut world, &json!({"entity":e.to_bits(),"op":"preview","rule":0})).expect("preview");
    let status = finish(&mut world);
    assert_eq!(status["state"], "done");
    assert_eq!(status["result"]["sum_units"], 255);
    assert_eq!(status["result"]["mask"].as_array().expect("mask").len(), 81);
    assert!(world.get::<TerrainPaint>(e).is_none());
    operate_layers(&mut world, &json!({"entity":e.to_bits(),"op":"apply"})).expect("apply");
    assert_eq!(finish(&mut world)["state"], "done");
    let after = world.get::<TerrainPaint>(e).expect("paint").clone();
    assert!(after.0.plane(1).expect("plane").iter().all(|v| *v == 255));
    let mut undo = world.remove_resource::<UndoStack>().expect("undo");
    undo.undo(&mut world);
    assert!(world.get::<TerrainPaint>(e).is_none());
    undo.redo(&mut world);
    assert_eq!(world.get::<TerrainPaint>(e), Some(&after));
}
#[test]
fn invalid_configuration_does_not_replace_recipe_panel_state_or_undo() {
    let (mut world, e) = fixture();
    let before = operate_layers(&mut world, &json!({"entity":e.to_bits(),"op":"state"})).expect("state");
    let mut changed = rules();
    changed["seed"] = json!(999);
    assert!(
        operate_layers(
            &mut world,
            &json!({"entity":e.to_bits(),"op":"configure","rules":changed,"rule":80,"live_preview":false})
        )
        .is_err()
    );
    assert_eq!(
        operate_layers(&mut world, &json!({"entity":e.to_bits(),"op":"state"})).expect("unchanged"),
        before
    );
    changed["version"] = json!(2);
    assert!(
        operate_layers(
            &mut world,
            &json!({"entity":e.to_bits(),"op":"configure","rules":changed,"live_preview":false})
        )
        .is_err()
    );
    assert_eq!(
        operate_layers(&mut world, &json!({"entity":e.to_bits(),"op":"state"})).expect("unchanged"),
        before
    );
    let mut undo = world.remove_resource::<UndoStack>().expect("undo");
    undo.undo(&mut world);
    assert!(
        world.get::<terrain_rules::TerrainRules>(e).is_none(),
        "only the original configuration was recorded"
    );
}
#[test]
fn edit_layer_compensation_and_lock_guards_share_the_existing_undo_path() {
    let (mut world, e) = fixture();
    let mut stack = TerrainEditLayers::new(&world.get::<Terrain>(e).expect("terrain").map);
    let id = stack
        .create("rules", regia_terrain::EditLayerBlend::Add)
        .expect("layer");
    stack.set_active(Some(id)).expect("active");
    stack
        .set(
            id,
            &regia_terrain::EditLayerPatch {
                opacity: Some(0.5),
                ..Default::default()
            },
        )
        .expect("opacity");
    let before = stack.to_bytes().expect("bytes");
    world.entity_mut(e).insert(stack);
    operate_layers(&mut world, &json!({"entity":e.to_bits(),"op":"apply"})).expect("apply");
    let status = finish(&mut world);
    assert_eq!(status["state"], "done", "{status}");
    let after = world.get::<TerrainPaint>(e).expect("paint").clone();
    let mut undo = world.remove_resource::<UndoStack>().expect("undo");
    undo.undo(&mut world);
    assert_eq!(
        world
            .get::<TerrainEditLayers>(e)
            .expect("stack")
            .to_bytes()
            .expect("bytes"),
        before
    );
    assert!(world.get::<TerrainPaint>(e).is_none());
    undo.redo(&mut world);
    assert_eq!(world.get::<TerrainPaint>(e), Some(&after));
    world.insert_resource(undo);
    world
        .get_mut::<TerrainEditLayers>(e)
        .expect("stack")
        .set(
            id,
            &regia_terrain::EditLayerPatch {
                locked: Some(true),
                ..Default::default()
            },
        )
        .expect("lock");
    assert!(operate_layers(&mut world, &json!({"entity":e.to_bits(),"op":"apply"})).is_err());
}
#[test]
fn cancel_and_stale_sources_never_publish_partial_weights() {
    let (mut world, e) = fixture();
    operate_layers(&mut world, &json!({"entity":e.to_bits(),"op":"preview"})).expect("start");
    operate_layers(&mut world, &json!({"op":"cancel"})).expect("cancel");
    assert_eq!(finish(&mut world)["state"], "cancelled");
    assert!(world.get::<TerrainPaint>(e).is_none());
    operate_layers(&mut world, &json!({"entity":e.to_bits(),"op":"apply"})).expect("start");
    world.get_mut::<Terrain>(e).expect("terrain").map =
        TerrainMap::from_heights(9, 9, vec![1.0; 81], 8.0, 8.0, 0.0).expect("changed map");
    assert_eq!(finish(&mut world)["state"], "failed");
    assert!(world.get::<TerrainPaint>(e).is_none());
}
#[test]
fn changing_only_the_active_edit_target_invalidates_a_pending_bake() {
    let (mut world, e) = fixture();
    let mut stack = TerrainEditLayers::new(&world.get::<Terrain>(e).expect("terrain").map);
    let first = stack
        .create("first", regia_terrain::EditLayerBlend::Add)
        .expect("first");
    let second = stack
        .create("second", regia_terrain::EditLayerBlend::Add)
        .expect("second");
    stack.set_active(Some(first)).expect("active");
    world.entity_mut(e).insert(stack);
    operate_layers(&mut world, &json!({"entity":e.to_bits(),"op":"apply"})).expect("start");
    world
        .get_mut::<TerrainEditLayers>(e)
        .expect("stack")
        .set_active(Some(second))
        .expect("retarget");
    assert_eq!(finish(&mut world)["state"], "failed");
    assert!(world.get::<TerrainPaint>(e).is_none());
}
#[test]
fn scatter_applies_existing_instance_data_and_rebakes_without_duplicates() {
    let (mut world, e) = fixture();
    let set = regia_terrain::ScatterSet::from_ron(
        r#"(version:3,seed:5,classes:[(name:"stones",density:0.0,meshes:[(mesh:"stone.glb")])])"#,
        None,
    )
    .expect("set");
    world.insert_resource(regia_terrain::ScatterPaintSet(std::sync::Arc::new(set)));
    operate_scatter(&mut world, &json!({"entity":e.to_bits(),"op":"apply"})).expect("apply");
    let status = finish(&mut world);
    assert_eq!(status["state"], "done", "{status}");
    assert!(status["result"]["count"].as_u64().expect("count") > 20);
    let after = world.get::<TerrainScatterPaint>(e).expect("instances").clone();
    operate_scatter(&mut world, &json!({"entity":e.to_bits(),"op":"apply"})).expect("repeat");
    assert_eq!(finish(&mut world)["state"], "done");
    assert_eq!(world.get::<TerrainScatterPaint>(e), Some(&after));
    let decoded =
        regia_terrain::PaintedScatter::from_bytes(&after.0.to_bytes().expect("save")).expect("load");
    assert_eq!(decoded, after.0);
    let mut undo = world.remove_resource::<UndoStack>().expect("undo");
    undo.undo(&mut world);
    assert!(world.get::<TerrainScatterPaint>(e).is_none());
    undo.redo(&mut world);
    assert_eq!(world.get::<TerrainScatterPaint>(e), Some(&after));
}
#[test]
fn recipes_save_load_and_missing_map_diagnostics_are_explicit() {
    let (mut world, e) = fixture();
    let root = regia_test_utils::unique_temp_dir("terrain-rules");
    std::fs::create_dir_all(&root).expect("root");
    world.insert_resource(regia_editor::agent_ext::EditorProject {
        root: Some(root.clone()),
    });
    operate_layers(
        &mut world,
        &json!({"entity":e.to_bits(),"op":"save","path":"assets/test.layerrules.ron"}),
    )
    .expect("save");
    operate_layers(
        &mut world,
        &json!({"entity":e.to_bits(),"op":"load","path":"assets/test.layerrules.ron"}),
    )
    .expect("load");
    assert!(
        operate_layers(
            &mut world,
            &json!({"entity":e.to_bits(),"op":"save","path":"../escape.layerrules.ron"})
        )
        .is_err()
    );
    operate_layers(&mut world,&json!({"entity":e.to_bits(),"op":"configure","rules":{"layers":[{"name":"snow","target_layer":1,"ranges":[{"input":"SnowCoverage","min":0.0,"max":1.0,"falloff":0.0}]}]}})).expect("configure snow");
    operate_layers(&mut world, &json!({"entity":e.to_bits(),"op":"preview","rule":0})).expect("preview");
    let status = finish(&mut world);
    assert_eq!(status["state"], "done");
    assert_eq!(status["result"]["missing"][0]["inputs"], json!(["snow_coverage"]));
    assert!(
        operate_layers(
            &mut world,
            &json!({"entity":e.to_bits(),"op":"preview","inputs":{"snow_coverage":[0.0]}})
        )
        .is_err()
    );
    std::fs::remove_dir_all(root).expect("cleanup");
}
#[test]
fn agent_dispatch_wait_expect_and_permissions_cover_the_rule_operations() {
    use regia_agent::protocol::{Request, Response};
    use regia_agent::server::Inbound;
    let root = regia_test_utils::unique_temp_dir("terrain-rules-dispatch");
    std::fs::create_dir_all(&root).expect("project");
    let mut app = App::new();
    app.insert_resource(regia_agent::AgentSettings {
        project_dir: Some(root.clone()),
    });
    app.insert_resource(regia_editor::agent_ext::EditorProject {
        root: Some(root.clone()),
    });
    app.add_plugins(MinimalPlugins);
    app.add_plugins(regia_scene::ScenePlugin);
    app.add_plugins(regia_agent::AgentPlugin);
    app.init_resource::<UndoStack>()
        .init_resource::<regia_agent::AgentEventLog>();
    regia_editor::agent_ext::install(app.world_mut());
    app.add_systems(Last, regia_editor::editor_jobs::tick_system);
    app.finish_plugins();
    app.update();
    let (inbox, requests) = crossbeam_channel::unbounded::<Inbound>();
    app.world_mut().insert_resource(regia_agent::AgentInbox(requests));
    let mut permissions = regia_agent::AgentPermissions::default();
    permissions.config.rate_limit_per_second = 10_000;
    app.world_mut().insert_resource(permissions);
    let e = app.world_mut().spawn(terrain()).id();
    let send = |method: &str, params: Value| {
        let (reply, rx) = crossbeam_channel::bounded::<Response>(1);
        inbox
            .send(Inbound {
                request: Request {
                    jsonrpc: "2.0".into(),
                    id: Some(json!(1)),
                    method: method.into(),
                    params,
                },
                reply,
            })
            .expect("request");
        rx
    };
    let response = send(
        "editor.terrain_rules",
        json!({"entity":e.to_bits(),"op":"configure","rules":rules()}),
    );
    app.update();
    assert!(response.try_recv().expect("reply").error.is_none());
    let response = send(
        "editor.terrain_rules",
        json!({"entity":e.to_bits(),"op":"preview"}),
    );
    app.update();
    let response = response.try_recv().expect("reply");
    assert!(response.error.is_none(), "{response:?}");
    let job = response.result.expect("result")["job"]
        .as_str()
        .expect("job")
        .to_owned();
    let wait = send(
        "play.wait_until",
        json!({"condition":{"events_contain":{"kind":"terrain_rules","contains":format!("{job} done")}},"timeout_ms":60_000}),
    );
    terrain_rules::wait_job(app.world_mut());
    let mut ended = None;
    for _ in 0..8 {
        app.update();
        if let Ok(result) = wait.try_recv() {
            ended = Some(result);
            break;
        }
    }
    assert!(ended.expect("bounded frames after joined worker").error.is_none());
    let response = send(
        "play.expect",
        json!({"assertions":[{"name":"rules preview done","condition":{"events_contain":{"kind":"terrain_rules","contains":format!("{job} done")}}}]}),
    );
    app.update();
    let response = response.try_recv().expect("expect");
    assert!(response.error.is_none(), "{response:?}");
    assert_eq!(response.result.expect("assertion results")["pass"], true);
    let set = regia_terrain::ScatterSet::from_ron(
        r#"(version:3,seed:5,classes:[(name:"stones",density:0.0,meshes:[(mesh:"stone.glb")])])"#,
        None,
    )
    .expect("set");
    app.world_mut()
        .insert_resource(regia_terrain::ScatterPaintSet(std::sync::Arc::new(set)));
    for (method, op) in [
        ("editor.terrain_rules", "apply"),
        ("editor.terrain_scatter_rules", "preview"),
        ("editor.terrain_scatter_rules", "apply"),
    ] {
        let response = send(
            method,
            json!({"entity":e.to_bits(),"op":op,"external":[{"position":[0.0,0.0],"radius":2.0}]}),
        );
        app.update();
        assert!(response.try_recv().expect("start reply").error.is_none());
        terrain_rules::wait_job(app.world_mut());
        app.update();
        let response = send(method, json!({"op":"status"}));
        app.update();
        let response = response.try_recv().expect("status reply");
        assert!(response.error.is_none(), "{response:?}");
        let status = response.result.expect("status");
        assert_eq!(status["state"], "done", "{status}");
        if method == "editor.terrain_scatter_rules" {
            assert!(status["result"]["count"].as_u64().expect("count") > 20);
            for instance in status["result"]["instances"]
                .as_array()
                .expect("instance samples")
            {
                let x = instance["position"][0].as_f64().expect("x");
                let z = instance["position"][2].as_f64().expect("z");
                assert!(x * x + z * z >= 4.0, "explicit other-set exclusion");
            }
            assert_eq!(app.world().get::<TerrainScatterPaint>(e).is_some(), op == "apply");
        }
    }
    assert!(app.world().get::<TerrainPaint>(e).is_some());
    app.world_mut()
        .resource_mut::<regia_agent::AgentPermissions>()
        .config
        .read_only = true;
    let response = send(
        "editor.terrain_scatter_rules",
        json!({"entity":e.to_bits(),"op":"apply"}),
    );
    app.update();
    assert!(response.try_recv().expect("denied").error.is_some());
    drop(app);
    std::fs::remove_dir_all(root).expect("cleanup");
}
