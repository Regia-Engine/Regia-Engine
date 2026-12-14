// SPDX-License-Identifier: MPL-2.0
//! Solver scheduling through the agent dispatcher, including rejection before mutation.

use regia_agent::protocol::RpcError;
use regia_agent::{LocalReply, call_local};
use regia_ecs::prelude::World;
use serde_json::{Value, json};

fn call(world: &mut World, method: &str, params: Value) -> Result<Value, RpcError> {
    match call_local(world, method, params, None) {
        LocalReply::Done(result) => result,
        LocalReply::Pending(_) => panic!("{method} unexpectedly deferred"),
    }
}

#[test]
fn scheduling_dispatch_round_trip_and_rejected_edits_are_atomic() {
    let mut world = World::new();
    let spawned = call(&mut world, "ragdoll.spawn_from_skeleton", json!({})).expect("spawn");
    let id = spawned["id"].as_u64().expect("ragdoll id");
    let before = call(&mut world, "ragdoll.part_poses", json!({"id": id})).expect("poses");
    for solver in [
        json!({"substep_multiplier": 3}),
        json!({"substep_multiplier": "4"}),
        json!({"priorities": 1}),
        json!({"priority": true}),
    ] {
        let error = call(
            &mut world,
            "ragdoll.set_strength",
            json!({"id": id, "strength": 0.5, "steps": 2, "solver": solver}),
        )
        .expect_err("invalid solver");
        assert_eq!(
            error.data.as_ref().and_then(|data| data["error_code"].as_str()),
            Some("ragdoll_v2_bad_solver")
        );
        assert_eq!(
            before,
            call(&mut world, "ragdoll.part_poses", json!({"id": id})).expect("unchanged")
        );
    }
    let updated = call(
        &mut world,
        "ragdoll.set_strength",
        json!({"id": id, "solver": {"substep_multiplier": 4, "priorities": true}, "steps": 2}),
    )
    .expect("update through dispatcher");
    assert_eq!(updated["solver"]["substep_multiplier"], 4);
    assert_eq!(updated["solver"]["effective_multiplier"], 4);
    let read = call(&mut world, "ragdoll.part_poses", json!({"id": id})).expect("readback");
    assert_eq!(read["solver"], updated["solver"]);
    assert_eq!(read["state_hash"], updated["state_hash"]);
    assert_ne!(read["state_hash"], before["state_hash"]);
    let retained = call(
        &mut world,
        "ragdoll.set_strength",
        json!({"id": id, "solver": {"priorities": false}}),
    )
    .expect("preserve omitted multiplier");
    assert_eq!(retained["solver"]["substep_multiplier"], 4);
    assert!(
        retained["solver"]["joint_priorities"]
            .as_array()
            .expect("priorities")
            .iter()
            .all(|priority| priority == 0)
    );
}
