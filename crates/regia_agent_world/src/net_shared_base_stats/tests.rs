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
    crate::contract::assert_result_named("net.shared_base_stats", &one);
    assert_eq!(one["bases"].as_array().map(Vec::len), Some(1));
    let row = one["bases"][0].as_object().expect("object");
    let Value::Object(stats) = serde_json::to_value(&want).expect("serde") else {
        panic!("SharedBaseStats serializes as an object");
    };
    for (key, value) in &stats {
        assert_eq!(&row[key], value, "`{key}` differs from stats()");
    }
    let counters = base.counters();
    assert_eq!(row["distinct_bases"], counters.distinct_bases);
    assert_eq!(row["distinct_bases_max"], counters.distinct_bases_max);
    assert_eq!(row["max_bases"], counters.max_bases);
    assert_eq!(row["fallbacks_last"], counters.fallbacks_last);
    assert_eq!(row["fallbacks_total"], counters.fallbacks_total);
    assert_eq!(row["encode_bytes_total"], counters.encode_bytes_total);
    assert_eq!(row["chain_reuses_last"], counters.chain_reuses_last);
    assert_eq!(row["chain_reuses_total"], counters.chain_reuses_total);
    assert_eq!(
        row.len(),
        stats.len() + 10,
        "label, publishes, and the 8 per-tick counter fields are added"
    );
    // A reader that ignores the new counters must see the complete original shape.
    let mut row = row.clone();
    for key in [
        "distinct_bases",
        "distinct_bases_max",
        "max_bases",
        "fallbacks_last",
        "fallbacks_total",
        "encode_bytes_total",
        "chain_reuses_last",
        "chain_reuses_total",
    ] {
        assert!(row.remove(key).is_some());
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

#[test]
fn per_tick_counters_do_not_relabel_an_older_seat_snapshot() {
    let mut world = World::new();
    let mut base = run();
    let mut published = NetSharedBaseStats::default();
    assert!(base.publish_stats(&mut published, "state"));
    world.insert_resource(published);
    let full = call(&mut world, json!({})).expect("full snapshot");
    assert_eq!(full["bases"][0]["tick"], 12);

    // The next send has no usable anchor. Its two full snapshots belong to
    // the live summary until the game publishes another set of seat rows.
    let target = SharedTarget::new(base.config());
    assert!(base.begin(NetTick(60)).expect("begin").is_none());
    base.send(None, &target).expect("full send");
    assert!(base.publish_counters(&mut world.resource_mut::<NetSharedBaseStats>(), "state"));
    let feel = crate::dispatch::call_in_process(&mut world, "net.play_feel", json!({}))
        .expect("immediate")
        .expect("updated summary");
    assert_eq!(feel["shared_base"]["tick"], 60);
    assert_eq!(feel["shared_base"]["fallbacks"], 2);
    assert_eq!(call(&mut world, json!({})).expect("retained snapshot"), full);

    assert!(base.publish_stats(&mut world.resource_mut::<NetSharedBaseStats>(), "state"));
    let refreshed = call(&mut world, json!({})).expect("refreshed snapshot");
    assert_eq!(refreshed["bases"][0]["tick"], 60);
    assert_eq!(refreshed["bases"][0]["fallbacks_last"], 2);
    assert_eq!(
        refreshed["bases"][0]["encode_bytes_total"],
        base.counters().encode_bytes_total
    );
}

#[test]
fn shared_base_counters_surface_in_net_play_feel_and_net_stats() {
    let mut world = World::new();
    let idle_feel = crate::dispatch::call_in_process(&mut world, "net.play_feel", json!({}))
        .expect("immediate")
        .expect("idle play_feel");
    assert_eq!(idle_feel.get("shared_base"), Some(&Value::Null));

    let base = run();
    let counters = base.counters();
    let mut published = NetSharedBaseStats::default();
    assert!(base.publish_counters(&mut published, "world"));
    world.insert_resource(published);

    let feel = crate::dispatch::call_in_process(&mut world, "net.play_feel", json!({}))
        .expect("immediate")
        .expect("published play_feel");
    crate::contract::assert_result_named("net.play_feel", &feel);
    assert!(feel.get("rules_transfer").is_some());
    assert!(feel.get("soak_report").is_some());
    assert_eq!(feel["shared_base"]["labels"], json!(["world"]));
    assert_eq!(feel["shared_base"]["steps"], counters.steps_last);
    assert_eq!(feel["shared_base"]["steps_total"], counters.steps_total);
    assert_eq!(feel["shared_base"]["distinct_bases"], counters.distinct_bases);
    assert_eq!(feel["shared_base"]["fallbacks"], counters.fallbacks_last);
    assert_eq!(feel["shared_base"]["fallbacks_total"], counters.fallbacks_total);
    assert_eq!(feel["shared_base"]["encode_bytes"], counters.encode_bytes_last);
    assert_eq!(
        feel["shared_base"]["encode_bytes_total"],
        counters.encode_bytes_total
    );

    // Confirm net.stats exposes the same summary alongside session stats.
    let session = regia_net::NetSession::default();
    world.insert_resource(session);
    let net_stats = crate::dispatch::call_in_process(&mut world, "net.stats", json!({}))
        .expect("immediate")
        .expect("net.stats");
    crate::contract::assert_result_named("net.stats", &net_stats);
    assert!(net_stats.get("join_wave").is_some());
    assert_eq!(net_stats["shared_base"], feel["shared_base"]);
}
