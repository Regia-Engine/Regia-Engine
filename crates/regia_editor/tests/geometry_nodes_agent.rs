// SPDX-License-Identifier: MPL-2.0
//! Geometry authoring through the registered agent dispatcher and global undo.
use regia_agent::{AgentConfig, AgentPermissions, LocalReply, call_local};
use regia_ecs::prelude::*;
use serde_json::{Value, json};
fn call(world: &mut World, method: &str, params: Value) -> Value {
    match call_local(world, method, params, Some("geonodes-test")) {
        LocalReply::Done(Ok(value)) => value,
        other => panic!("{method}: {other:?}"),
    }
}
fn error_code(world: &mut World, method: &str, params: Value) -> Value {
    match call_local(world, method, params, Some("geonodes-test")) {
        LocalReply::Done(Err(error)) => {
            assert_eq!(error.code, regia_agent::protocol::INVALID_PARAMS);
            error.data.expect("structured error")["code"].clone()
        }
        other => panic!("{method}: expected an error, got {other:?}"),
    }
}
#[test]
fn geometry_sample_through_protocol_cache_and_global_undo() {
    let mut world = World::new();
    world.insert_resource(regia_app::prelude::Time::default());
    regia_editor::agent_ext::install(&mut world);
    world.insert_resource(AgentPermissions {
        config: AgentConfig {
            rate_limit_per_second: 10000,
            heavy_rate_limit_per_second: 10000,
            ..Default::default()
        },
        source: None,
    });
    call(&mut world, "geonodes.create", json!({"sample":true}));
    let first = call(&mut world, "geonodes.evaluate", json!({}));
    assert_eq!(first["executed"].as_array().expect("executed").len(), 12);
    let second = call(&mut world, "geonodes.evaluate", json!({}));
    assert_eq!(first["hash"], second["hash"]);
    assert_eq!(second["executed"], json!([]));
    call(
        &mut world,
        "geonodes.set_params",
        json!({"node":7,"params":{"scale":[0.4,0.5,0.6]}}),
    );
    let changed = call(&mut world, "geonodes.evaluate", json!({}));
    assert_eq!(changed["executed"], json!([7, 8, 9, 10, 11, 12]));
    assert_ne!(first["hash"], changed["hash"]);
    assert!(regia_editor::command::undo_world(&mut world));
    let restored = call(&mut world, "geonodes.evaluate", json!({}));
    assert_eq!(first["hash"], restored["hash"]);
    let stats = call(&mut world, "geonodes.stats", json!({}));
    assert_eq!(stats["hash"], restored["hash"]);
    let same = call(
        &mut world,
        "geonodes.set_params",
        json!({"node":7,"params":{"scale":[0.3,0.25,0.4]}}),
    );
    assert_eq!(same["changed"], false);
    assert_eq!(
        call(&mut world, "geonodes.stats", json!({}))["hash"],
        first["hash"]
    );
}
#[test]
fn agent_builds_typed_graph_and_rejects_type_errors_without_mutating() {
    let mut world = World::new();
    world.insert_resource(regia_app::prelude::Time::default());
    regia_editor::agent_ext::install(&mut world);
    world.insert_resource(AgentPermissions {
        config: AgentConfig {
            rate_limit_per_second: 10000,
            heavy_rate_limit_per_second: 10000,
            ..Default::default()
        },
        source: None,
    });
    call(&mut world, "geonodes.create", json!({}));
    call(
        &mut world,
        "geonodes.add_node",
        json!({"op":{"kind":"cube","size":[1,1,1]}}),
    );
    call(&mut world, "geonodes.add_node", json!({"op":{"kind":"output"}}));
    call(
        &mut world,
        "geonodes.connect",
        json!({"from":1,"to":2,"input":"mesh"}),
    );
    let result = call(&mut world, "geonodes.evaluate", json!({}));
    assert_eq!(result["triangles"], 12);
    call(
        &mut world,
        "geonodes.add_node",
        json!({"op":{"kind":"float","value":2}}),
    );
    let before = call(&mut world, "geonodes.document", json!({}));
    let code = error_code(
        &mut world,
        "geonodes.connect",
        json!({"from":3,"to":2,"input":"mesh"}),
    );
    assert_eq!(code, "geonodes_connection");
    assert_eq!(call(&mut world, "geonodes.document", json!({})), before);
}

#[test]
fn protocol_errors_keep_document_edits_transactional_and_codes_stable() {
    let mut world = World::new();
    world.insert_resource(regia_app::prelude::Time::default());
    regia_editor::agent_ext::install(&mut world);
    world.insert_resource(AgentPermissions {
        config: AgentConfig {
            rate_limit_per_second: 10000,
            heavy_rate_limit_per_second: 10000,
            ..Default::default()
        },
        source: None,
    });
    assert_eq!(
        error_code(&mut world, "geonodes.document", json!({})),
        "geonodes_no_graph"
    );
    assert_eq!(
        error_code(&mut world, "geonodes.stats", json!({})),
        "geonodes_not_evaluated"
    );
    assert_eq!(
        error_code(&mut world, "geonodes.create", json!({"sample":"yes"})),
        "geonodes_invalid"
    );
    call(&mut world, "geonodes.create", json!({"sample":true}));
    let before = call(&mut world, "geonodes.document", json!({}));
    assert_eq!(
        error_code(
            &mut world,
            "geonodes.connect",
            json!({"from":12,"to":2,"input":"mesh"}),
        ),
        "geonodes_cycle"
    );
    assert_eq!(call(&mut world, "geonodes.document", json!({})), before);
    call(
        &mut world,
        "geonodes.set_params",
        json!({"node":5,"params":{"count":u32::MAX}}),
    );
    assert_eq!(
        error_code(&mut world, "geonodes.evaluate", json!({})),
        "geonodes_limit"
    );
}

#[test]
fn protocol_signed_zero_edit_changes_content_and_invalidates_the_preview() {
    let mut world = World::new();
    world.insert_resource(regia_app::prelude::Time::default());
    regia_editor::agent_ext::install(&mut world);
    world.insert_resource(AgentPermissions {
        config: AgentConfig {
            rate_limit_per_second: 10000,
            heavy_rate_limit_per_second: 10000,
            ..Default::default()
        },
        source: None,
    });
    call(&mut world, "geonodes.create", json!({}));
    call(
        &mut world,
        "geonodes.add_node",
        json!({"op":{"kind":"float","value":0.0}}),
    );
    let first = call(&mut world, "geonodes.evaluate", json!({}));
    let edit = call(
        &mut world,
        "geonodes.set_params",
        json!({"node":1,"params":{"value":-0.0}}),
    );
    assert_eq!(edit["changed"], true);
    assert_eq!(
        error_code(&mut world, "geonodes.stats", json!({})),
        "geonodes_not_evaluated"
    );
    let changed = call(&mut world, "geonodes.evaluate", json!({}));
    assert_eq!(changed["executed"], json!([1]));
    assert_ne!(first["hash"], changed["hash"]);
    assert!(regia_editor::command::undo_world(&mut world));
    assert_eq!(
        call(&mut world, "geonodes.evaluate", json!({}))["hash"],
        first["hash"]
    );
}

#[test]
fn protocol_round_trip_migration_disconnect_and_removal() {
    let dir = regia_test_utils::unique_temp_dir("geometry-nodes-agent");
    let mut world = World::new();
    world.insert_resource(regia_app::prelude::Time::default());
    regia_editor::agent_ext::install(&mut world);
    world.insert_resource(regia_agent::AgentSettings {
        project_dir: Some(dir.clone()),
    });
    world.insert_resource(AgentPermissions {
        config: AgentConfig {
            rate_limit_per_second: 10000,
            heavy_rate_limit_per_second: 10000,
            ..Default::default()
        },
        source: None,
    });
    let catalog = call(&mut world, "geonodes.catalog", json!({}));
    assert_eq!(catalog["nodes"].as_array().expect("catalog").len(), 32);
    call(&mut world, "geonodes.create", json!({"sample":true}));
    let original = call(&mut world, "geonodes.document", json!({}));
    call(&mut world, "geonodes.save", json!({"path":"rocks.geonodes.json"}));
    call(&mut world, "geonodes.create", json!({}));
    call(&mut world, "geonodes.load", json!({"path":"rocks.geonodes.json"}));
    assert_eq!(call(&mut world, "geonodes.document", json!({})), original);
    let mut legacy = original.clone();
    legacy["version"] = json!(0);
    regia_procgen::pgout::write_atomic(&dir.join("legacy.geonodes.json"), legacy.to_string().as_bytes())
        .expect("legacy");
    call(
        &mut world,
        "geonodes.load",
        json!({"path":"legacy.geonodes.json"}),
    );
    assert_eq!(call(&mut world, "geonodes.document", json!({})), original);
    for path in ["../outside.geonodes.json", "wrong.txt"] {
        assert!(matches!(
            call_local(&mut world, "geonodes.save", json!({"path":path}), None),
            LocalReply::Done(Err(_))
        ));
    }
    call(
        &mut world,
        "geonodes.disconnect",
        json!({"node":12,"input":"mesh"}),
    );
    assert!(matches!(
        call_local(&mut world, "geonodes.evaluate", json!({}), None),
        LocalReply::Done(Err(_))
    ));
    call(&mut world, "geonodes.remove_node", json!({"node":12}));
    call(&mut world, "geonodes.set_output", json!({"node":11}));
    let output = call(&mut world, "geonodes.evaluate", json!({}));
    assert_eq!(output["executed"].as_array().expect("executed").len(), 11);
    std::fs::remove_dir_all(dir).expect("cleanup");
}

#[test]
fn authoring_panel_creates_and_evaluates_sample_through_visible_controls() {
    use egui_kittest::{Harness, kittest::Queryable};
    let mut harness = Harness::builder()
        .with_size(egui::vec2(1100.0, 950.0))
        .build_ui_state(
            |ui, world: &mut World| regia_editor::geometry_nodes::panel(ui, world),
            World::new(),
        );
    harness.run();
    harness.get_by_label("Scattered rocks sample").click();
    harness.run();
    assert_eq!(
        harness
            .state()
            .resource::<regia_editor::geometry_nodes::GeometryNodesEditor>()
            .document
            .as_ref()
            .expect("graph")
            .nodes
            .len(),
        12
    );
    harness.get_by_label("Evaluate").click();
    harness.run();
    let state = harness
        .state()
        .resource::<regia_editor::geometry_nodes::GeometryNodesEditor>();
    assert_eq!(state.result.as_ref().expect("result").executed.len(), 12);
}

#[test]
fn moving_a_node_keeps_the_evaluated_preview_and_cached_geometry() {
    use regia_editor::geometry_nodes::{GeometryNodesEditor, evaluate, replace};
    let mut world = World::new();
    world.insert_resource(regia_app::prelude::Time::default());
    let mut graph = regia_gen::geometry_graph::Graph::scattered_rocks();
    replace(&mut world, graph.clone()).expect("open");
    let first = evaluate(&mut world).expect("evaluate");
    graph.nodes.get_mut(&7).expect("node").position = [123.0, 456.0];
    replace(&mut world, graph).expect("move");
    assert_eq!(
        world
            .resource::<GeometryNodesEditor>()
            .result
            .as_ref()
            .expect("preview retained")
            .hash,
        first.hash
    );
    assert!(evaluate(&mut world).expect("cached").executed.is_empty());
}
