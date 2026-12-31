// SPDX-License-Identifier: MPL-2.0
//! Mass item churn on the state channel (ADR-16163): many small replicated items spawned and
//! removed in one tick. A removal burst goes as runs of consecutive ids in a `TICK_RUNS` frame on
//! connections whose client speaks protocol 5; every other frame keeps its bytes; every client
//! ends with the server's exact item set under loss, duplication and reordering; a late joiner
//! gets the exact set. Loopback hub, fixed steps, seeded conditions, no wall clock.

use std::collections::BTreeMap;

use regia_ecs::prelude::*;
use regia_net::bits::{BitReader, BitWriter, DecodeError};
use regia_net::codec::CodecContext;
use regia_net::replication::{REMOVAL_RUNS_PROTOCOL, ServerReplication, StateLink, register_replicated};
use regia_net::runtime::{Datagram, NetEntities};
use regia_net::settings::StateChannel;
use regia_net::testing::{LinkConditions, LoopbackHub};
use regia_net::*;

/// The tick frame tag.
const TAG_TICK: u8 = 1;
/// The tick frame whose removals are id runs.
const TAG_TICK_RUNS: u8 = 11;
/// The removal record budget for a 1,000-item burst on one connection.
const BURST_BUDGET_BYTES: usize = 2048;

/// A small item's replicated state.
#[derive(Component, Clone, Copy, Debug, PartialEq, Default)]
struct Val(u32);

impl ReplicateCodec for Val {
    fn encode(&self, w: &mut BitWriter, _cx: &CodecContext) {
        w.write_varint(u64::from(self.0));
    }
    fn decode(r: &mut BitReader, _cx: &CodecContext) -> Result<Self, DecodeError> {
        u32::try_from(r.read_varint()?)
            .map(Self)
            .map_err(|_| DecodeError::Invalid("val"))
    }
    fn wire_eq(&self, other: &Self, _cx: &CodecContext) -> bool {
        self == other
    }
}

fn setup(world: &mut World) {
    register_replicated::<Val>(world, ReplicateOptions::default());
    let s = &mut world.resource_mut::<NetSettings>().replication;
    s.state_channel = StateChannel::Unreliable;
    s.client_rate_bytes = 10_000_000;
}

fn rep() -> Replicated {
    Replicated {
        transform: TransformReplication::None,
        ..Replicated::default()
    }
}

fn link(hub: &LoopbackHub, peer: PeerId) -> &StateLink {
    hub.server
        .world
        .resource::<ServerReplication>()
        .state_link(peer)
        .expect("a state channel connection")
}

fn tag(d: &Datagram) -> u8 {
    d.bytes.first().copied().unwrap_or(0)
}

/// Every item a world holds, by id.
fn items(world: &mut World) -> BTreeMap<u32, u32> {
    let pairs: Vec<(Entity, u32)> = world
        .query::<(Entity, &Val)>()
        .iter(world)
        .map(|(e, v)| (e, v.0))
        .collect();
    let ents = world.resource::<NetEntities>();
    pairs
        .into_iter()
        .filter_map(|(e, v)| ents.net_id(e).map(|id| (id.0, v)))
        .collect()
}

fn spawn_items(hub: &mut LoopbackHub, n: u32, first: u32) -> Vec<Entity> {
    (0..n)
        .map(|i| hub.server.world.spawn((rep(), Val(first + i))).id())
        .collect()
}

/// A hub with one client and `n` items both sides hold; `fixed_list` keeps the client on the
/// per-id removal list.
fn hub_with_items(seed: u64, n: u32, fixed_list: bool) -> (LoopbackHub, Vec<Entity>) {
    let mut hub = LoopbackHub::new(NetMode::DedicatedServer, seed, setup);
    let c = hub.add_client();
    if fixed_list {
        let peer = hub.clients[c].peer;
        hub.server
            .world
            .resource_mut::<ServerReplication>()
            .set_removal_runs(peer, false);
    }
    hub.run(10);
    let ents = spawn_items(&mut hub, n, 0);
    hub.run(20);
    assert_eq!(
        items(&mut hub.clients[c].world).len(),
        n as usize,
        "every item arrived"
    );
    (hub, ents)
}

/// The tick frames the client received from step `from` on, with the bytes of each.
fn tick_frames(hub: &LoopbackHub, from: u64) -> Vec<(u8, usize)> {
    hub.client_logs[0]
        .iter()
        .filter(|(step, d)| *step >= from && matches!(tag(d), TAG_TICK | TAG_TICK_RUNS))
        .map(|(_, d)| (tag(d), d.bytes.len()))
        .collect()
}

/// Removes every item in one tick; returns the largest tick frame that followed and its tag.
fn burst_remove(hub: &mut LoopbackHub, ents: &[Entity]) -> (u8, usize) {
    let from = hub.step_count() + 1;
    for e in ents {
        hub.server.world.despawn(*e);
    }
    hub.run(6);
    assert!(
        items(&mut hub.clients[0].world).is_empty(),
        "every item left the client"
    );
    tick_frames(hub, from)
        .into_iter()
        .max_by_key(|(_, n)| *n)
        .expect("a tick frame carried the removals")
}

#[test]
fn a_thousand_removals_go_as_one_record_within_two_kilobytes() {
    let (mut hub, ents) = hub_with_items(3, 1000, false);
    let peer = hub.clients[0].peer;
    assert!(
        link(&hub, peer).removal_runs(),
        "a client of protocol {REMOVAL_RUNS_PROTOCOL} negotiates the runs"
    );
    let (tag, bytes) = burst_remove(&mut hub, &ents);
    assert_eq!(tag, TAG_TICK_RUNS);
    assert!(bytes <= BURST_BUDGET_BYTES, "burst tick frame {bytes} B");
    // The ids are consecutive: one run is a handful of bytes, with the frame header.
    assert!(bytes <= 32, "burst tick frame {bytes} B for one run");
    let counters = &link(&hub, peer).counters;
    assert_eq!(counters.removal_ids, 1000);
    assert_eq!(counters.removal_frames, 1);
}

#[test]
fn the_per_id_list_costs_about_two_bytes_an_id_the_runs_a_few_bytes() {
    // The protocol 4 record for the same burst: a varint and a flag per id. These ids are below
    // 16384 (two-byte varints), so the list is about 2 KB; past 16383 each id takes three bytes
    // and the list is about 3 KB, over the budget.
    let (mut hub, ents) = hub_with_items(3, 1000, true);
    let (tag, bytes) = burst_remove(&mut hub, &ents);
    assert_eq!(tag, TAG_TICK);
    assert!(bytes > 1900, "per-id list {bytes} B");
}

#[test]
fn frames_without_removals_keep_their_bytes() {
    // Same session with the runs negotiated and with the list fixed: every frame is identical
    // except the tick frames that carry removals, which differ in tag and record only.
    let run = |fixed_list: bool| {
        let (mut hub, mut ents) = hub_with_items(9, 300, fixed_list);
        for t in 0..60u32 {
            if t % 10 == 3 {
                for e in ents.drain(..40) {
                    hub.server.world.despawn(e);
                }
            }
            if t % 10 == 5 {
                ents.extend(spawn_items(&mut hub, 40, 10_000 + t * 40));
            }
            for (i, e) in ents.iter().enumerate() {
                if (t as usize + i).is_multiple_of(7)
                    && let Some(mut v) = hub.server.world.get_mut::<Val>(*e)
                {
                    v.0 = v.0.wrapping_add(1);
                }
            }
            hub.step();
        }
        hub.client_logs[0].clone()
    };
    let runs = run(false);
    let list = run(true);
    assert_eq!(runs.len(), list.len(), "the same frames");
    let mut differ = 0;
    for ((sa, a), (sb, b)) in runs.iter().zip(&list) {
        assert_eq!(sa, sb);
        if a.bytes == b.bytes {
            continue;
        }
        differ += 1;
        assert_eq!(
            (tag(a), tag(b)),
            (TAG_TICK_RUNS, TAG_TICK),
            "only removal frames differ"
        );
        assert!(a.bytes.len() < b.bytes.len(), "the runs are smaller");
        assert_eq!(a.bytes.get(1..4), b.bytes.get(1..4), "the same tick");
    }
    assert!(differ >= 6, "the removal ticks went as runs ({differ})");
}

/// Steady churn with a burst, under the given conditions both ways; returns the hub settled.
fn churn_session(seed: u64, link: LinkConditions) -> LoopbackHub {
    let mut hub = LoopbackHub::new(NetMode::DedicatedServer, seed, setup);
    hub.add_client();
    hub.add_client();
    hub.down = link;
    hub.up = link;
    let mut live: Vec<Entity> = Vec::new();
    let mut burst: Vec<Entity> = Vec::new();
    let mut next = 0u32;
    for t in 0..200u32 {
        if t >= 20 {
            // The oldest leave first, so the removed ids form runs with gaps.
            let n = live.len().min(50);
            for e in live.drain(..n) {
                hub.server.world.despawn(e);
            }
        }
        live.extend(spawn_items(&mut hub, 50, next));
        next += 50;
        if t == 60 {
            burst = spawn_items(&mut hub, 1000, 1_000_000);
        }
        if t == 100 {
            for e in burst.drain(..) {
                hub.server.world.despawn(e);
            }
        }
        if t % 3 == 0
            && let Some(mut v) = live.first().and_then(|e| hub.server.world.get_mut::<Val>(*e))
        {
            v.0 = v.0.wrapping_add(7);
        }
        hub.step();
    }
    hub.run(150);
    hub
}

#[test]
fn every_client_ends_with_the_server_item_set_under_loss_duplication_and_reordering() {
    let conditions = LinkConditions {
        loss: 0.1,
        duplicate: 0.1,
        reorder: 0.1,
        resend_ticks: 3,
        ..LinkConditions::default()
    };
    let mut hub = churn_session(21, conditions);
    let want = items(&mut hub.server.world);
    assert_eq!(want.len(), 1000, "the live items after the churn");
    for c in 0..hub.clients.len() {
        assert_eq!(items(&mut hub.clients[c].world), want, "client {c}");
    }
    for c in &hub.clients {
        let state = link(&hub, c.peer);
        assert!(state.removal_runs());
        assert!(state.counters.removal_ids >= 9000, "removals went as runs");
        assert!(state.counters.removal_runs < state.counters.removal_ids / 10);
    }
}

#[test]
fn a_late_joiner_gets_the_exact_item_set() {
    let mut hub = churn_session(5, LinkConditions::default());
    let late = hub.add_client();
    // Churn on while it joins.
    let mut live = spawn_items(&mut hub, 200, 5_000_000);
    for t in 0..40usize {
        if t % 4 == 0 {
            for e in live.drain(..20) {
                hub.server.world.despawn(e);
            }
        }
        hub.step();
    }
    hub.run(60);
    let want = items(&mut hub.server.world);
    assert_eq!(items(&mut hub.clients[late].world), want);
    assert_eq!(items(&mut hub.clients[0].world), want);
}
