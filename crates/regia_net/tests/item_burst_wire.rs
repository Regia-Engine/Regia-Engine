// SPDX-License-Identifier: MPL-2.0
//! Spawn bursts on the state channel (ADR-16196): a frame's spawn records after the first go as
//! references to the frame's spawn template on connections whose client speaks protocol 5 once the
//! host offers them (the template's head, the transform as a delta against the template's, one bit
//! for the template's component entries; the offer is on by default, ADR-16214); without the offer
//! every spawn record goes in full. Frames without spawns keep their bytes; every client ends with
//! the server's exact items and transforms under loss, duplication and reordering; a late joiner
//! gets the exact set. Loopback hub, fixed steps, seeded conditions, no wall clock.

use std::collections::BTreeMap;

use glam::Vec3;
use regia_ecs::prelude::*;
use regia_net::bits::{BitReader, BitWriter, DecodeError};
use regia_net::codec::CodecContext;
use regia_net::replication::{SPAWN_TEMPLATE_PROTOCOL, ServerReplication, StateLink, register_replicated};
use regia_net::runtime::{Datagram, NetEntities};
use regia_net::settings::StateChannel;
use regia_net::testing::{LinkConditions, LoopbackHub};
use regia_net::*;
use regia_scene::transform::Transform;

/// The state frame tags (plain and range-coded).
const TAG_STATE: u8 = 7;
const TAG_STATE_ENTROPY: u8 = 8;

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
        transform: TransformReplication::Movement,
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

fn is_state(d: &Datagram) -> bool {
    matches!(d.bytes.first().copied(), Some(TAG_STATE | TAG_STATE_ENTROPY))
}

/// A spot on the ground in a 16 m square (inside a 12 m disc), from a fixed sequence. Only
/// integer bits and correctly rounded `f32` multiply and divide, never `sin`/`cos`: those come
/// from the platform's math library and differ in the last bit between hosts, which moves the
/// quantized positions and so the pinned wire bytes.
fn spot(i: u32) -> Vec3 {
    let h = (u64::from(i) + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    let x = ((h >> 40) & 0xFFFF) as f32 / 65_536.0 * 16.0 - 8.0;
    let z = ((h >> 8) & 0xFFFF) as f32 / 65_536.0 * 16.0 - 8.0;
    Vec3::new(x, 0.0, z)
}

/// Every item a world holds, by id: its value and its position in millimeters.
fn items(world: &mut World) -> BTreeMap<u32, (u32, [i64; 3])> {
    let pairs: Vec<(Entity, u32, Vec3)> = world
        .query::<(Entity, &Val, &Transform)>()
        .iter(world)
        .map(|(e, v, t)| (e, v.0, t.translation))
        .collect();
    let ents = world.resource::<NetEntities>();
    pairs
        .into_iter()
        .filter_map(|(e, v, p)| {
            let mm = [p.x, p.y, p.z].map(|c| (f64::from(c) * 1000.0).round() as i64);
            ents.net_id(e).map(|id| (id.0, (v, mm)))
        })
        .collect()
}

fn spawn_items(hub: &mut LoopbackHub, n: u32, first: u32) -> Vec<Entity> {
    (0..n)
        .map(|i| {
            let k = first + i;
            hub.server
                .world
                .spawn((rep(), Transform::from_translation(spot(k)), Val(1 + k % 5)))
                .id()
        })
        .collect()
}

/// A server that offers spawn template references.
fn offering(seed: u64) -> LoopbackHub {
    let mut hub = LoopbackHub::new(NetMode::DedicatedServer, seed, setup);
    hub.server
        .world
        .resource_mut::<ServerReplication>()
        .set_offer_spawn_templates(true);
    hub
}

/// A hub with one client, offering templates; `fixed_full` keeps that client's spawn records in
/// full.
fn hub(seed: u64, fixed_full: bool) -> LoopbackHub {
    let mut hub = offering(seed);
    let c = hub.add_client();
    if fixed_full {
        let peer = hub.clients[c].peer;
        hub.server
            .world
            .resource_mut::<ServerReplication>()
            .set_spawn_templates(peer, false);
    }
    hub.run(10);
    hub
}

/// State frame bytes the client received from step `from` on.
fn state_bytes(hub: &LoopbackHub, from: u64) -> usize {
    hub.client_logs[0]
        .iter()
        .filter(|(step, d)| *step >= from && is_state(d))
        .map(|(_, d)| d.bytes.len())
        .sum()
}

/// A burst's items: scattered with five values, or one kind of scrap in a 2 m heap.
#[derive(Clone, Copy)]
enum Burst {
    Varied,
    Scrap,
}

/// One kind of scrap: the same value, spread over a 2 m heap around `center`.
fn spawn_scrap(hub: &mut LoopbackHub, n: u32, center: Vec3) -> Vec<Entity> {
    (0..n)
        .map(|i| {
            let p = center + spot(i) / 6.0;
            hub.server
                .world
                .spawn((rep(), Transform::from_translation(p), Val(4)))
                .id()
        })
        .collect()
}

/// Spawns a 1,000-item burst in one tick; returns the state bytes that followed.
fn burst(hub: &mut LoopbackHub, form: Burst) -> usize {
    let from = hub.step_count() + 1;
    match form {
        Burst::Varied => spawn_items(hub, 1000, 0),
        Burst::Scrap => spawn_scrap(hub, 1000, Vec3::new(30.0, 0.0, -12.0)),
    };
    hub.run(4);
    let bytes = state_bytes(hub, from);
    hub.run(20);
    let want = items(&mut hub.server.world);
    assert_eq!(want.len(), 1000);
    assert_eq!(
        items(&mut hub.clients[0].world),
        want,
        "the client holds the burst"
    );
    bytes
}

/// The burst's state bytes with templates negotiated and with full records fixed; checks the
/// counters on both sides.
fn burst_pair(form: Burst) -> (usize, usize) {
    let mut on = hub(3, false);
    let peer = on.clients[0].peer;
    assert!(
        link(&on, peer).spawn_templates(),
        "a client of protocol {SPAWN_TEMPLATE_PROTOCOL} negotiates the templates"
    );
    let with = burst(&mut on, form);
    let mut off = hub(3, true);
    assert!(!link(&off, off.clients[0].peer).spawn_templates());
    let without = burst(&mut off, form);
    let counters = &link(&on, peer).counters;
    assert!(
        counters.template_spawns >= 900,
        "references: {}",
        counters.template_spawns
    );
    assert!(counters.template_bits_saved > 0);
    assert_eq!(link(&off, off.clients[0].peer).counters.template_spawns, 0);
    let client = on.clients[0]
        .world
        .resource::<regia_net::replication::ClientReplication>()
        .state
        .counters;
    assert_eq!(
        client.template_spawns, counters.template_spawns,
        "the client read every reference"
    );
    assert_eq!(client.record_errors, 0);
    (with, without)
}

#[test]
fn templates_wait_for_the_host_offer() {
    // A protocol 5 client of a host that does not offer templates gets every spawn record in
    // full: the same bytes as a connection fixed to full records. Each form runs on fresh hubs,
    // since `burst` checks the server holds exactly that burst.
    for form in [Burst::Varied, Burst::Scrap] {
        let mut plain = LoopbackHub::new(NetMode::DedicatedServer, 3, setup);
        // The offer is on by default; it is withdrawn before the client's first acknowledgment.
        plain
            .server
            .world
            .resource_mut::<ServerReplication>()
            .set_offer_spawn_templates(false);
        plain.add_client();
        plain.run(10);
        let peer = plain.clients[0].peer;
        assert!(!link(&plain, peer).spawn_templates(), "no offer, no references");
        let mut fixed = hub(3, true);
        let without = burst(&mut plain, form);
        assert_eq!(without, burst(&mut fixed, form), "the same bytes as full records");
        assert_eq!(link(&plain, peer).counters.template_spawns, 0);
        assert!(
            plain.client_logs[0] == fixed.client_logs[0],
            "the client received the same datagrams"
        );
    }
}

#[test]
fn a_burst_goes_as_template_references_in_fewer_bytes() {
    // Scattered items of five values: the head and the transform delta save, the entries mostly
    // go in full (one item in five has the template's value).
    let (with, without) = burst_pair(Burst::Varied);
    assert!(
        with * 10 < without * 9,
        "varied burst state bytes {with} with templates, {without} without"
    );
    // One kind of scrap in a heap: the entries bit and a short delta replace most of each record.
    let (with, without) = burst_pair(Burst::Scrap);
    assert!(
        with * 10 < without * 7,
        "scrap burst state bytes {with} with templates, {without} without"
    );
}

/// The client's datagram bytes over a varied and a scrap burst with templates negotiated, FNV-1a
/// over each step number, length and byte.
const BURST_WIRE_HASH: u64 = 0xb19b_daa9_87fa_4839;

#[test]
fn the_burst_wire_bytes_are_pinned() {
    // Pins the kind-3 encoding byte for byte: a change in how references are packed shows here
    // even when the sizes in the other tests still hold.
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mut eat = |b: u8| {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    };
    for form in [Burst::Varied, Burst::Scrap] {
        let mut hub = hub(3, false);
        burst(&mut hub, form);
        for (step, d) in &hub.client_logs[0] {
            step.to_le_bytes().into_iter().for_each(&mut eat);
            (d.bytes.len() as u64)
                .to_le_bytes()
                .into_iter()
                .for_each(&mut eat);
            d.bytes.iter().copied().for_each(&mut eat);
        }
    }
    assert_eq!(h, BURST_WIRE_HASH, "burst wire hash {h:#018x}");
}

#[test]
fn frames_without_spawns_keep_their_bytes() {
    // Same session with the templates negotiated and with full records fixed: frames differ
    // only where spawn records went as references, and those are smaller.
    let run = |fixed_full: bool| {
        let mut hub = hub(9, fixed_full);
        let mut ents = spawn_items(&mut hub, 300, 0);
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
    // A burst that fits fewer datagrams shifts the frame sequence numbers after it, so the
    // frames compare step by step: the same datagrams that are not state frames, never more
    // state bytes, and equal state bytes in equal frame sizes.
    type Step = (Vec<Vec<u8>>, Vec<usize>);
    let by_step = |log: &[(u64, Datagram)]| {
        let mut steps: BTreeMap<u64, Step> = BTreeMap::new();
        for (step, d) in log {
            let s = steps.entry(*step).or_default();
            if is_state(d) {
                s.1.push(d.bytes.len());
            } else {
                s.0.push(d.bytes.clone());
            }
        }
        steps
    };
    let refs = by_step(&run(false));
    let full = by_step(&run(true));
    assert_eq!(
        refs.keys().collect::<Vec<_>>(),
        full.keys().collect::<Vec<_>>(),
        "the same steps"
    );
    let mut smaller = 0;
    for ((step, a), b) in refs.iter().zip(full.values()) {
        assert_eq!(a.0, b.0, "step {step}: the same datagrams besides state frames");
        let (sa, sb) = (a.1.iter().sum::<usize>(), b.1.iter().sum::<usize>());
        assert!(
            sa <= sb,
            "step {step}: state bytes {sa} with references, {sb} in full"
        );
        if sa < sb {
            smaller += 1;
        } else {
            assert_eq!(a.1, b.1, "step {step}: equal bytes in the same frames");
        }
    }
    assert!(smaller >= 6, "the spawn ticks went as references ({smaller})");
}

/// Steady churn with a burst, under the given conditions both ways; returns the hub settled.
fn churn_session(seed: u64, link: LinkConditions) -> LoopbackHub {
    let mut hub = offering(seed);
    hub.add_client();
    hub.add_client();
    hub.down = link;
    hub.up = link;
    let mut live: Vec<Entity> = Vec::new();
    let mut burst: Vec<Entity> = Vec::new();
    let mut next = 0u32;
    for t in 0..200u32 {
        if t >= 20 {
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
fn every_client_ends_with_the_server_items_under_loss_duplication_and_reordering() {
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
        assert!(state.spawn_templates());
        assert!(
            state.counters.template_spawns >= 5000,
            "spawns went as references"
        );
    }
}

#[test]
fn a_late_joiner_gets_the_exact_items() {
    let mut hub = churn_session(5, LinkConditions::default());
    let late = hub.add_client();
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
    let peer = hub.clients[late].peer;
    assert!(
        link(&hub, peer).counters.template_spawns > 0,
        "the late joiner's spawns referenced"
    );
}
