// SPDX-License-Identifier: MPL-2.0
//! Live inspection and disposable preview through the runtime dispatcher.

use regia_agent::protocol::RpcError;
use regia_agent::{LocalReply, call_local};
use regia_ecs::prelude::World;
use regia_physics::presentation::{PresentationBudget, PresentationWorld};
use serde_json::{Value, json};

fn call(world: &mut World, method: &str, params: Value) -> Result<Value, RpcError> {
    match call_local(world, method, params, None) {
        LocalReply::Done(result) => result,
        LocalReply::Pending(_) => panic!("expected immediate reply"),
    }
}

#[test]
fn preview_moves_both_effects_and_leaves_the_live_scene_alone() {
    let mut host = World::new();
    let absent = call(&mut host, "physics.presentation_state", json!({})).expect("absent");
    assert_eq!(absent, json!({"present":false, "stats":null, "budget":null}));
    let limits = PresentationBudget {
        max_bodies: 0,
        ..PresentationBudget::default()
    };
    host.insert_resource(PresentationWorld::new(limits, 0.0).expect("floor"));
    let live = call(&mut host, "physics.presentation_state", json!({})).expect("live");
    assert_eq!(live["budget"]["max_bodies"], 0);
    assert_eq!(live["stats"]["steps"], 0);
    let start = call(&mut host, "physics.presentation_preview", json!({"steps":0})).expect("initial poses");
    assert_eq!(start["chunk_position"], json!([0.0, 3.0, 0.0]));
    let stepped = call(
        &mut host,
        "physics.presentation_preview",
        json!({"steps":12,"impulse":[2.0,0.0,0.0]}),
    )
    .expect("preview");
    let neutral = call(
        &mut host,
        "physics.presentation_preview",
        json!({"steps":12,"impulse":[0,0,0]}),
    )
    .expect("gravity only");
    for path in ["/chunk_position/0", "/part_positions/0/0"] {
        let x = |v: &Value| v.pointer(path).and_then(Value::as_f64).expect("draw x");
        assert!(x(&stepped) > x(&neutral), "the impulse moves {path} along X");
    }
    assert_ne!(stepped["chunk_position"], start["chunk_position"]);
    assert_ne!(stepped["part_positions"], start["part_positions"]);
    assert_eq!(stepped["stats"]["chunks"], 1);
    assert_eq!(stepped["stats"]["parts"], 14);
    assert_eq!(stepped["stats"]["steps"], 12);
    assert_eq!(stepped["part_positions"].as_array().expect("positions").len(), 14);
    assert_eq!(
        call(&mut host, "physics.presentation_state", json!({})).expect("still live"),
        live
    );
}

#[test]
fn preview_rejects_invalid_input_before_stepping() {
    let mut host = World::new();
    for bad in [
        json!({"steps": 1.5}),
        json!({"impulse":[0.0,1.0]}),
        json!({"position":[0,1e30,0]}),
    ] {
        let error = call(&mut host, "physics.presentation_preview", bad).expect_err("invalid preview");
        assert_eq!(
            error.data.expect("error data")["code"],
            "presentation_preview_invalid"
        );
    }
}

#[test]
fn preview_contract_identifies_each_exceeded_limit() {
    let mut host = World::new();
    for (bad, param) in [
        (json!({"steps":121}), "steps"),
        (json!({"steps":-1}), "steps"),
        (json!({"position":[0, 1, 2, 3]}), "position"),
        (json!({"impulse":[0, 1, 2, 3]}), "impulse"),
    ] {
        let err = call(&mut host, "physics.presentation_preview", bad).expect_err("limit exceeded");
        let data = err.data.expect("documented protocol limit");
        assert_eq!(data["code"], "F0002");
        assert_eq!(data["limit"]["param"], param);
    }
}
