// SPDX-License-Identifier: MPL-2.0
//! The bandwidth profiler per entity and component (spec 22 T2.3 tools, ADR-3258) over the
//! in-memory `LoopbackHub` at fixed steps: exact attribution, byte-identical packets with the
//! profiler off and on, and starvation under a tight `client_rate_bytes`.

use std::cell::Cell;
use std::sync::{Arc, Mutex};

use glam::Vec3;
use regia_ecs::prelude::*;
use regia_net::bits::{BitReader, BitWriter, DecodeError};
use regia_net::codec::CodecContext;
use regia_net::replication::register_replicated;
use regia_net::settings::StateChannel;
use regia_net::testing::{FrameFate, LoopbackHub, every_test_on_state_channel};
use regia_net::wire::fnv1a_64;
use regia_net::*;
use regia_scene::transform::Transform;

thread_local! {
    /// Encoder calls of [`Fixed`] on this thread (full and delta: the delta is the full value).
    #[cfg_attr(
        target_os = "android",
        expect(
            clippy::missing_const_for_thread_local,
            reason = "ADR-12692: Clippy #13422 misreads Android's const TLS expansion"
        )
    )]
    static FIXED_ENCODES: Cell<u64> = const { Cell::new(0) };
}

/// A component whose encoding is exactly 32 bits.
#[derive(Component, Clone, Debug, PartialEq, Default)]
struct Fixed(u32);

impl ReplicateCodec for Fixed {
    fn encode(&self, w: &mut BitWriter, _cx: &CodecContext) {
        FIXED_ENCODES.with(|c| c.set(c.get() + 1));
        w.write_bits(u64::from(self.0), 32);
    }
    fn decode(r: &mut BitReader, _cx: &CodecContext) -> Result<Self, DecodeError> {
        Ok(Self(r.read_bits(32)? as u32))
    }
    fn wire_eq(&self, other: &Self, _cx: &CodecContext) -> bool {
        self == other
    }
}

#[derive(Component, Clone, Debug, PartialEq, Default, Replicate)]
struct Hp {
    hp: u32,
}

fn register(world: &mut World) {
    register_replicated::<Fixed>(world, ReplicateOptions::default());
    register_replicated::<Hp>(world, ReplicateOptions::default());
}

fn setup_stream(world: &mut World) {
    register(world);
    world.resource_mut::<NetSettings>().replication.state_channel = StateChannel::Reliable;
}

fn setup_acked(world: &mut World) {
    register(world);
    world.resource_mut::<NetSettings>().replication.state_channel = StateChannel::Unreliable;
}

fn setup_budget(world: &mut World) {
    setup_stream(world);
    if world.resource::<NetMode>().is_server() {
        install_net_interest(world);
        let mut ps = world.resource_mut::<NetProfiles>();
        ps.insert(
            "everywhere",
            NetProfile {
                relevance: RelevanceShape::World,
                linger_ticks: 0,
                ..NetProfile::default()
            },
        )
        .expect("valid test profile");
        ps.set_default("everywhere");
    }
}

fn rep(with_transform: bool) -> Replicated {
    if with_transform {
        Replicated::default()
    } else {
        Replicated {
            transform: TransformReplication::None,
            ..Replicated::default()
        }
    }
}

fn at(x: f32) -> Transform {
    Transform {
        translation: Vec3::new(x, 0.0, 0.0),
        ..Transform::default()
    }
}

/// Every server → client datagram: `(peer, tag, bytes)`.
type Down = Arc<Mutex<Vec<(u32, u8, Vec<u8>)>>>;

fn capture(hub: &mut LoopbackHub) -> Down {
    let down: Down = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&down);
    hub.down_filter = Some(Box::new(move |d, _| {
        if let Ok(mut v) = sink.lock() {
            v.push((d.peer.0, d.bytes.first().copied().unwrap_or(0), d.bytes.clone()));
        }
        FrameFate::Deliver
    }));
    down
}

fn hash(down: &Down) -> u64 {
    let v = down.lock().expect("capture lock");
    let mut all = Vec::new();
    for (peer, _, bytes) in v.iter() {
        all.extend_from_slice(&peer.to_le_bytes());
        all.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
        all.extend_from_slice(bytes);
    }
    fnv1a_64(&all)
}

/// Spawns, field changes on a pattern, a late spawn burst, a despawn and (with `two_clients`) a
/// second client.
fn scenario(hub: &mut LoopbackHub, two_clients: bool) {
    let mut ents = Vec::new();
    for i in 0..8u32 {
        let e = hub
            .server
            .world
            .spawn((rep(i.is_multiple_of(2)), Fixed(i), Hp { hp: 100 }, at(i as f32)))
            .id();
        ents.push(e);
    }
    hub.add_client();
    hub.run(3);
    for t in 0..40u32 {
        for (i, e) in ents.iter().enumerate() {
            let i = i as u32;
            if (t + i).is_multiple_of(3)
                && let Some(mut f) = hub.server.world.get_mut::<Fixed>(*e)
            {
                f.0 = f.0.wrapping_add(t + 1);
            }
            if (t + i).is_multiple_of(5)
                && let Some(mut h) = hub.server.world.get_mut::<Hp>(*e)
            {
                h.hp = 100 - t;
            }
            if i.is_multiple_of(2)
                && (t + i).is_multiple_of(4)
                && let Some(mut tr) = hub.server.world.get_mut::<Transform>(*e)
            {
                tr.translation.y = t as f32 * 0.25;
            }
        }
        if t == 10 {
            for i in 0..3u32 {
                let e = hub
                    .server
                    .world
                    .spawn((rep(false), Fixed(100 + i), Hp { hp: 7 }, at(-(i as f32))))
                    .id();
                ents.push(e);
            }
        }
        if t == 15 && two_clients {
            hub.add_client();
        }
        if t == 20
            && let Some(e) = ents.get(1).copied()
        {
            hub.server.world.despawn(e);
        }
        hub.step();
    }
    hub.run(5);
}

/// The packet bytes of the scenario. Profiling off and on must both reproduce them byte for byte.
/// First pinned on the tree before the profiler existed; the wire format changes after that
/// (quantized transforms and protocol 4, ADR-8467; far record revision 4, ADR-10124; the state
/// ring, ADR-10051; wire-byte pacing; the extrapolation gate, ADR-8522) move both pins with the
/// profiler on and off alike, so they are re-taken on the current wire. The acked pin moved again
/// with the spawn template references of protocol 5 (ADR-16196, offered by default under
/// ADR-16214): the scenario's three spawns of one tick go as one full record and two references.
const BASE_HASH_STREAM: u64 = 0xf4ae_a4fa_899b_18c6;
const BASE_HASH_ACKED: u64 = 0x0203_5aa1_aa85_8a38;

#[test]
fn packets_match_the_tree_without_the_profiler() {
    if every_test_on_state_channel() {
        // The variable moves every hub connection onto the state channel: other bytes.
        return;
    }
    for (setup, pinned, name) in [
        (setup_stream as fn(&mut World), BASE_HASH_STREAM, "stream"),
        (setup_acked as fn(&mut World), BASE_HASH_ACKED, "acked"),
    ] {
        let mut hub = LoopbackHub::new(NetMode::DedicatedServer, 7, setup);
        let down = capture(&mut hub);
        scenario(&mut hub, true);
        let h = hash(&down);
        eprintln!("{name}: packets hash {h:#018x}");
        assert_eq!(h, pinned, "{name}: packets differ from the base tree");
    }
}

// ---- with the profiler -------------------------------------------------------------------------

use regia_net::bits::varint_bits;
use regia_net::replication::byte_profile::{
    ByteKind, COMPONENT_HEADER, COMPONENT_TRANSFORM, ConnByteProfile, MAX_WINDOW_TICKS, NetByteProfile,
    StarveReason,
};
use regia_net::replication::{ReplicationRegistry, ServerReplication};
use regia_net::session::meter::LinkMeter;

fn profiled(setup: fn(&mut World)) -> LoopbackHub {
    let mut hub = LoopbackHub::new(NetMode::DedicatedServer, 7, setup);
    hub.server
        .world
        .insert_resource(NetByteProfile::on(MAX_WINDOW_TICKS, 1 << 20));
    hub
}

fn conn(hub: &LoopbackHub, client: usize) -> &ConnByteProfile {
    let peer = hub.clients[client].peer;
    hub.server
        .world
        .resource::<NetByteProfile>()
        .conn(peer)
        .expect("a profiled connection")
}

/// The link meter of one client: every datagram the server sent it, by frame tag.
fn meter(down: &Down, peer: PeerId) -> LinkMeter {
    let mut m = LinkMeter::default();
    for (p, tag, bytes) in down.lock().expect("capture lock").iter() {
        if *p != peer.0 {
            continue;
        }
        let kind = match tag {
            1 => "tick",
            7 => "state",
            _ => "other",
        };
        m.down.record(kind, bytes.len(), 0, Some(0.0));
    }
    m
}

fn index_of(hub: &LoopbackHub, suffix: &str) -> u16 {
    hub.server
        .world
        .resource::<ReplicationRegistry>()
        .components()
        .iter()
        .position(|c| c.name.ends_with(suffix))
        .expect("registered") as u16
}

/// Bits of one `Fixed` entry: index, entry kind, length and the 32-bit payload.
fn fixed_entry_bits(ci: u16) -> u64 {
    (varint_bits(u64::from(ci)) + 2 + varint_bits(32) + 32) as u64
}

/// On both wires, with two clients: every tick's entity bits plus frame bits are eight times the
/// replication bytes the link carried to that client, and the totals equal the link meter's
/// bytes exactly; `Fixed` costs whole entries; the kinds that happened are there.
#[test]
fn attribution_sums_to_the_link_meter_exactly() {
    if every_test_on_state_channel() {
        return;
    }
    for setup in [setup_stream as fn(&mut World), setup_acked] {
        let mut hub = profiled(setup);
        let down = capture(&mut hub);
        scenario(&mut hub, true);
        let fixed = index_of(&hub, "Fixed");
        for client in 0..2 {
            let m = meter(&down, hub.clients[client].peer);
            assert_eq!(m.down.by_kind.get("other"), None, "only replication frames");
            let c = conn(&hub, client);
            assert_eq!(
                c.wire_bytes_total, m.down.bytes,
                "client {client}: profile vs link meter"
            );
            let (mut wire, mut bits) = (0u64, 0u64);
            for row in c.tick_rows() {
                assert_eq!(
                    u64::from(row.entity_bits) + u64::from(row.frame_bits),
                    8 * u64::from(row.wire_bytes),
                    "tick {:?}",
                    row.tick
                );
                wire += u64::from(row.wire_bytes);
                bits += u64::from(row.entity_bits) + u64::from(row.frame_bits);
            }
            assert_eq!(wire, m.down.bytes);
            assert_eq!(bits, 8 * m.down.bytes);
            let s = c.summary(MAX_WINDOW_TICKS);
            assert!(!s.truncated);
            assert_eq!(s.wire_bytes, m.down.bytes);
            let comps = c.components(MAX_WINDOW_TICKS);
            let comp_sum: u64 = comps.iter().map(|r| r.bits()).sum();
            assert_eq!(comp_sum, s.entity_bits, "components cover every entity bit");
            let ents = c.entities(MAX_WINDOW_TICKS, usize::MAX);
            assert_eq!(ents.iter().map(|e| e.bits()).sum::<u64>(), s.entity_bits);
            let fixed_bits = c.component_bits(MAX_WINDOW_TICKS, fixed);
            assert!(fixed_bits > 0);
            assert_eq!(fixed_bits % fixed_entry_bits(fixed), 0, "whole Fixed entries");
            assert!(c.component_bits(MAX_WINDOW_TICKS, COMPONENT_HEADER) > 0);
            assert!(c.component_bits(MAX_WINDOW_TICKS, COMPONENT_TRANSFORM) > 0);
            assert!(s.bits_by_kind[0] > 0, "spawn");
            assert!(s.bits_by_kind[2] > 0, "delta");
            assert!(s.bits_by_kind[3] > 0, "despawn");
            assert!(s.full_ratio() > 0.0 && s.full_ratio() < 1.0);
        }
    }
}

/// The same burst goes to one client as full records and to the other as one full record
/// and three references. Only one reference shares its component entry with the template.
#[test]
fn template_references_charge_only_the_bits_sent() {
    for with_transform in [false, true] {
        let mut hub = profiled(setup_acked);
        let compact = hub.add_client();
        let full = hub.add_client();
        hub.run(5);
        hub.server
            .world
            .resource_mut::<ServerReplication>()
            .set_spawn_templates(hub.clients[full].peer, false);
        let fixed = index_of(&hub, "Fixed");
        let entities: Vec<_> = (0..4)
            .map(|i| {
                hub.server
                    .world
                    .spawn((rep(with_transform), Fixed(i / 2), at(i as f32)))
                    .id()
            })
            .collect();

        // Change every copy before the spawn acknowledgment reaches the server.
        let mut saved = 0;
        for (kind, references) in [(ByteKind::Spawn, 3), (ByteKind::Full, 6)] {
            if kind == ByteKind::Full {
                touch_all(&mut hub, &entities, 1);
            }
            hub.step();
            let counters = hub
                .server
                .world
                .resource::<ServerReplication>()
                .state_link(hub.clients[compact].peer)
                .expect("state channel")
                .counters;
            assert_eq!(counters.template_spawns, references);
            let refs = conn(&hub, compact);
            let plain = conn(&hub, full);
            let summary = refs.summary(1);
            let savings = counters.template_bits_saved - saved;
            saved = counters.template_bits_saved;
            assert!(savings > 0);
            assert_eq!(
                summary.entity_bits + savings,
                plain.summary(1).entity_bits,
                "the profile accounts for the exact savings on this tick"
            );
            assert_eq!(summary.bits_by_kind[kind as usize], summary.entity_bits);
            assert_eq!(refs.component_bits(1, fixed), 3 * fixed_entry_bits(fixed));
            assert_eq!(plain.component_bits(1, fixed), 4 * fixed_entry_bits(fixed));
            let transform = refs.component_bits(1, COMPONENT_TRANSFORM);
            if with_transform {
                let full_bits = plain.component_bits(1, COMPONENT_TRANSFORM);
                assert!(transform > full_bits / 4 && transform < full_bits);
            } else {
                assert_eq!(transform, 0);
            }
        }
    }
}

/// One client on the reliable tick stream sends every record it encodes once, so the profile's
/// `Fixed` bits are exactly the encoder's calls times one entry.
#[test]
fn component_totals_equal_what_the_encoder_wrote() {
    if every_test_on_state_channel() {
        return;
    }
    let mut hub = profiled(setup_stream);
    FIXED_ENCODES.with(|c| c.set(0));
    scenario(&mut hub, false);
    let calls = FIXED_ENCODES.with(Cell::get);
    let fixed = index_of(&hub, "Fixed");
    assert!(calls > 11, "every Fixed spawns and changes: {calls}");
    assert_eq!(
        conn(&hub, 0).component_bits(MAX_WINDOW_TICKS, fixed),
        calls * fixed_entry_bits(fixed)
    );
}

/// The profiler only reads what the writer wrote: on, the packets are the base tree's.
#[test]
fn packets_are_identical_with_the_profiler_on() {
    if every_test_on_state_channel() {
        return;
    }
    for (setup, pinned) in [
        (setup_stream as fn(&mut World), BASE_HASH_STREAM),
        (setup_acked as fn(&mut World), BASE_HASH_ACKED),
    ] {
        let mut hub = profiled(setup);
        let down = capture(&mut hub);
        scenario(&mut hub, true);
        assert_eq!(hash(&down), pinned);
        // Off again after a profiled run: still the same bytes.
        let mut hub = profiled(setup);
        hub.server
            .world
            .resource_mut::<NetByteProfile>()
            .set_enabled(false);
        let down = capture(&mut hub);
        scenario(&mut hub, true);
        assert_eq!(hash(&down), pinned);
        assert_eq!(hub.server.world.resource::<NetByteProfile>().peers().count(), 0);
    }
}

fn budget_hub(entities: u32) -> (LoopbackHub, Vec<Entity>) {
    let mut hub = profiled(setup_budget);
    let ents = (0..entities)
        .map(|i| hub.server.world.spawn((rep(false), Fixed(i))).id())
        .collect();
    hub.add_client();
    (hub, ents)
}

fn touch_all(hub: &mut LoopbackHub, ents: &[Entity], t: u32) {
    for e in ents {
        if let Some(mut f) = hub.server.world.get_mut::<Fixed>(*e) {
            f.0 = f.0.wrapping_add(t + 1);
        }
    }
}

/// The engine's own counters of the tick: deltas deferred plus spawns pending.
fn engine_left_out(hub: &LoopbackHub) -> u32 {
    let peer = hub.clients[0].peer;
    let c = hub.server.world.resource::<NetInterest>().peers[&peer]
        .send
        .counters;
    c.deferred + c.spawns_pending
}

/// A tight `client_rate_bytes`: every relevant entity the budget leaves out is one starvation
/// event, the per-tick count equals the engine's deferred count, each entity waits a bounded
/// number of ticks, and a generous rate starves nothing.
#[test]
fn a_tight_client_rate_starves_the_expected_entities() {
    let (mut hub, ents) = budget_hub(20);
    for t in 0..10 {
        touch_all(&mut hub, &ents, t);
        hub.step();
    }
    let peer = hub.clients[0].peer;
    let calm = conn(&hub, 0).summary(10);
    assert_eq!(calm.starved, 0, "the default rate carries 20 small deltas");
    hub.server
        .world
        .resource_mut::<NetSettings>()
        .replication
        .client_rate_bytes = 600;
    let mut left_out = 0u64;
    for t in 10..70 {
        touch_all(&mut hub, &ents, t);
        hub.step();
        let row = *conn(&hub, 0).tick_rows().last().expect("a row");
        assert_eq!(row.starved, engine_left_out(&hub), "tick {:?}", row.tick);
        left_out += u64::from(row.starved);
    }
    let c = conn(&hub, 0);
    let s = c.summary(60);
    assert_eq!(s.starved, left_out);
    // 600 B/s is 10 bytes per tick; a Fixed delta is 8 bytes: one or two of 20 go per tick.
    assert!((60 * 17..=60 * 19).contains(&left_out), "{left_out}");
    let starved = c.starved(60);
    assert_eq!(starved.len(), 20, "every entity waits its turn");
    assert_eq!(
        starved.iter().map(|r| u64::from(r.starved_ticks)).sum::<u64>(),
        left_out
    );
    let interest = hub.server.world.resource::<NetInterest>();
    for r in &starved {
        assert_eq!(r.reason, StarveReason::ClientRate);
        let since = r.ticks_since_sent.expect("sent before the rate dropped");
        assert!((1..=40).contains(&since), "{r:?}");
        let last = interest
            .peers
            .get(&peer)
            .and_then(|pi| pi.send_state(r.net_id))
            .and_then(|st| st.last_sent);
        if let Some(last) = last
            && last.0 < r.last_starved.0
        {
            assert_eq!(since, r.last_starved.0 - last.0, "{r:?}");
        }
    }
    // The server's total cap scales the budget: the reason says so.
    {
        let mut settings = hub.server.world.resource_mut::<NetSettings>();
        settings.replication.client_rate_bytes = 1200;
        settings.replication.server_rate_bytes = 600;
    }
    for t in 70..80 {
        touch_all(&mut hub, &ents, t);
        hub.step();
    }
    let recent = conn(&hub, 0).starved(5);
    assert!(!recent.is_empty());
    assert!(
        recent.iter().all(|r| r.reason == StarveReason::ServerRate),
        "{recent:?}"
    );
}

/// More spawns than `spawns_per_send` (24): the rest wait one tick on the spawn budget, never
/// sent before.
#[test]
fn a_spawn_burst_starves_on_the_spawn_budget() {
    let (mut hub, _) = budget_hub(0);
    hub.run(3);
    for i in 0..50u32 {
        hub.server.world.spawn((rep(false), Fixed(i)));
    }
    hub.step();
    let c = conn(&hub, 0);
    let row = *c.tick_rows().last().expect("a row");
    assert_eq!(row.starved, 26);
    let starved = c.starved(1);
    assert_eq!(starved.len(), 26);
    assert!(
        starved
            .iter()
            .all(|r| r.reason == StarveReason::SpawnBudget && r.ticks_since_sent.is_none())
    );
    hub.step();
    assert_eq!(conn(&hub, 0).tick_rows().last().map(|r| r.starved), Some(2));
    hub.step();
    assert_eq!(conn(&hub, 0).tick_rows().last().map(|r| r.starved), Some(0));
}
