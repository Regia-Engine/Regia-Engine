// SPDX-License-Identifier: MPL-2.0
//! `net.shared_base_stats` through the dispatcher (`dispatch::call_in_process`), after a few sends of a
//! real shared base.

#![cfg(test)]

use regia_app::prelude::*;
use regia_net::range_delta::RangeKey;
use regia_net::shared_base::{SharedBase, SharedBaseConfig, SharedPrediction, SharedTarget};
use regia_net::{NetSharedBaseStats, NetTick, PeerId};
use serde_json::{Value, json};

use crate::protocol::RpcError;

fn call(world: &mut World, params: Value) -> Result<Value, RpcError> {
    crate::dispatch::call_in_process(world, "net.shared_base_stats", params).expect("answers at once")
}

fn code(err: &RpcError) -> String {
    err.data
        .as_ref()
        .and_then(|d| d.get("code"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

/// Four sends, three ticks apart, to one seat of each team. The world never moves, so the prediction is
/// the base itself; the last send defers the first team's range for its seat.
fn run() -> SharedBase {
    let config = SharedBaseConfig::new(10);
    let mut base = SharedBase::new(config);
    let seats = [PeerId(1), PeerId(2)];
    base.add_seat(seats[0], 1);
    base.add_seat(seats[1], 2);
    let mut target = SharedTarget::new(&config);
    for send in 1..=4u32 {
        let tick = NetTick(send * 3);
        let own = RangeKey::new(10, 1);
        target.clear();
        target.push_public(RangeKey::new(1, 1), b"unit").expect("public");
        target
            .push_private(own, 1, &send.to_le_bytes())
            .expect("team one");
        target
            .push_private(RangeKey::new(10, 2), 2, b"team two")
            .expect("team two");
        if send == 4 {
            assert!(base.defer(seats[0], own));
        }
        let public = base.begin(tick).expect("begin").map(|s| s.public.clone());
        let prediction = public
            .as_ref()
            .map(|public| SharedPrediction { public, steps: 3 });
        base.send(prediction, &target).expect("send");
        for seat in seats {
            assert!(base.ack(seat, tick));
        }
    }
    base
}

/// The method answers `SharedBase::stats()` key for key, with the label, tick and publish count; a label
/// picks one entry; no resource is an empty list; the errors are typed.
#[test]
fn net_shared_base_stats_answers_what_the_game_published() {
    let mut world = World::new();
    let empty = call(&mut world, json!({})).expect("no resource");
    assert_eq!(empty, json!({ "bases": [] }));

    let base = run();
    let want = base.stats();
    let mut published = NetSharedBaseStats::default();
    assert!(base.publish_stats(&mut published, "state"));
    assert!(base.publish_stats(&mut published, "ambient"));
    world.insert_resource(published);

    let all = call(&mut world, json!({})).expect("all");
    let labels: Vec<&Value> = all["bases"]
        .as_array()
        .expect("list")
        .iter()
        .map(|b| &b["label"])
        .collect();
    assert_eq!(labels, ["ambient", "state"]);

    let one = call(&mut world, json!({ "label": "state" })).expect("one");
    assert_eq!(one["bases"].as_array().map(Vec::len), Some(1));
    let row = one["bases"][0].as_object().expect("object");
    let Value::Object(stats) = serde_json::to_value(&want).expect("serde") else {
        panic!("SharedBaseStats serializes as an object");
    };
    for (key, value) in &stats {
        assert_eq!(&row[key], value, "`{key}` differs from stats()");
    }
    assert_eq!(row.len(), stats.len() + 2, "only label and publishes are added");
    assert_eq!((&row["tick"], &row["publishes"]), (&json!(12), &json!(1)));

    // One world step per tick for two seats: three sends predicted, three ticks each, over nine ticks.
    assert_eq!(row["steps_last"], 3);
    assert_eq!(row["world_steps"], 9);
    assert_eq!(row["steps_per_tick"], 1.0);
    let seats = row["seats"].as_array().expect("seats");
    assert_eq!(seats.len(), 2);
    assert_eq!(
        (&seats[0]["peer"], &seats[0]["view_mask"]),
        (&json!(1), &json!(1))
    );
    assert_eq!(
        (&seats[0]["overlay_ranges"], &seats[0]["overlay_bytes"]),
        (&json!(1), &json!(4))
    );
    assert_eq!(
        (&seats[0]["deferred"], &seats[1]["deferred"]),
        (&json!(1), &json!(0))
    );
    assert!(seats.iter().all(|s| s["delta_bytes"].as_u64() > Some(0)));

    let err = call(&mut world, json!({ "label": "nope" })).expect_err("unknown");
    assert_eq!(code(&err), "shared_base_unknown");
    for bad in [
        json!({ "label": "" }),
        json!({ "label": 3 }),
        json!({ "base": "state" }),
    ] {
        let err = call(&mut world, bad.clone()).expect_err("bad params");
        assert_eq!(code(&err), "shared_base_bad_params", "{bad}");
    }
}
