// SPDX-License-Identifier: MPL-2.0
//! Exercise the complete wreck lifecycle through the local protocol dispatcher.

use regia_agent::{LocalReply, call_local};
use regia_ecs::prelude::World;
use serde_json::{Value, json};

fn probe(params: Value) -> Result<Value, regia_agent::protocol::RpcError> {
    match call_local(&mut World::new(), "physics.wreck_simulate", params, None) {
        LocalReply::Done(result) => result,
        LocalReply::Pending(_) => panic!("headless wreck simulation unexpectedly deferred"),
    }
}

#[test]
fn wreck_protocol_reports_bounce_contact_and_the_exact_pickup_boundary() {
    let base = json!({"steps":90, "pickup_tick":40, "collector":[6,9,0], "radius_m":10});
    let result = probe(base.clone()).expect("valid probe");
    assert_eq!(result["phase"], "collected");
    assert_eq!(result["disc_contacts"], 1);
    assert_eq!(result["chunk_bounced"], true);
    assert_eq!(result, probe(base.clone()).expect("valid probe"));
    let mut outside = base;
    outside["radius_m"] = json!(9.99);
    let pickup = probe(outside).expect("valid probe");
    assert_eq!(pickup["phase"], "pickup");
    assert_ne!(result["wreck_hash"], pickup["wreck_hash"]);
    assert_eq!(result["world_hash"], pickup["world_hash"]);
    let replay = probe(json!({"steps":40,"replay_chunks":true})).expect("ballistic body");
    assert_eq!(replay["chunk_bounced"], true);
    assert_ne!(replay["chunk_position"], result["chunk_position"]);
}

#[test]
fn wreck_protocol_rejects_invalid_parameters() {
    for invalid in [
        json!({"steps":-1}),
        json!({"collector":[1,2]}),
        json!({"pickup_tick":1.5}),
        json!({"radius_m":-0.1}),
        json!({"unknown":true}),
    ] {
        let error = probe(invalid).expect_err("invalid parameters");
        assert_eq!(error.data.expect("error data")["code"], "F0002");
    }
}
