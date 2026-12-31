// SPDX-License-Identifier: MPL-2.0
//! `editor.agent_focus` through the registered method table (spec 146 § 7.2): the marker it places,
//! the state `editor.collab_follow` reads from it, and the inputs it refuses.

use regia_agent::extension::AgentExtension;
use regia_app::prelude::*;
use serde_json::{Value, json};

fn edit_world() -> World {
    let mut world = World::new();
    regia_editor::agent_ext::install(&mut world);
    regia_editor::headless::install(&mut world);
    world
}

/// Runs the registered handler. An error is returned as its stable code.
fn call(world: &mut World, method: &str, params: Value) -> Result<Value, String> {
    let extension = world.resource::<AgentExtension>().clone();
    let (_, handler) = extension
        .method(method)
        .unwrap_or_else(|| panic!("{method} is not registered"));
    handler(world, &params).map_err(|error| {
        error
            .data
            .as_ref()
            .and_then(|data| data.get("code"))
            .and_then(Value::as_str)
            .map_or(error.message.clone(), str::to_owned)
    })
}

#[test]
fn agent_focus_places_a_marker_on_a_position_and_on_an_entity() {
    let mut world = edit_world();
    let placed = call(
        &mut world,
        "editor.agent_focus",
        json!({"position": [4.0, 2.0, 1.0], "radius": 1.0, "note": "here"}),
    )
    .expect("position focus");
    assert_eq!(placed["applied"], json!(false));
    assert_eq!(placed["entity"], Value::Null);
    assert_eq!(placed["position"], json!([4.0, 2.0, 1.0]));
    assert_eq!(placed["radius"], json!(1.0));
    assert_eq!(placed["note"], json!("here"));
    assert_eq!(placed["visible"], json!(true));

    let entity = world.spawn_empty().id().to_bits();
    let moved = call(&mut world, "editor.agent_focus", json!({"entity": entity})).expect("entity focus");
    assert_eq!(moved["entity"], json!(entity));
    assert_eq!(moved["position"], Value::Null);
    assert_eq!(
        moved["radius"],
        json!(0.5),
        "an omitted radius is the documented default"
    );
    assert_eq!(moved["note"], json!(""));
}

#[test]
fn agent_focus_refuses_bad_targets_and_keeps_the_marker_unset() {
    let mut world = edit_world();
    let despawned = world.spawn_empty().id();
    world.despawn(despawned);
    for params in [
        json!({}),
        json!({"position": [1.0, 2.0]}),
        json!({"entity": despawned.to_bits()}),
        json!({"position": [0.0, 0.0, 0.0], "radius": -1.0}),
        json!({"position": [0.0, 0.0, 0.0], "note": "n".repeat(129)}),
        json!({"position": [0.0, 0.0, 0.0], "note": "two\nlines"}),
    ] {
        let code = call(&mut world, "editor.agent_focus", params.clone()).expect_err("refused");
        assert_eq!(code, "focus_bad_target", "{params}");
    }
    let code =
        call(&mut world, "editor.collab_follow", json!({"agent": true})).expect_err("no focus to follow");
    assert_eq!(code, "follow_bad_params");

    call(
        &mut world,
        "editor.agent_focus",
        json!({"position": [0.0, 1.0, 0.0]}),
    )
    .expect("focus");
    let follow = call(&mut world, "editor.collab_follow", json!({"agent": true})).expect("follow the focus");
    assert_eq!(follow["following"], json!("agent"));
}
