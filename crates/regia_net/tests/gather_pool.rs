// SPDX-License-Identifier: MPL-2.0
//! The gather's per-connection stages on the compute pool (the walks, the shared update records,
//! the encodes and commits): every connection receives the same bytes on the same steps whether
//! the gather runs on the calling thread or is split for 1, 2, 4 or 8 workers. The connections
//! differ on purpose: one loses most of its acknowledgments (its baselines lag), one loses some
//! state frames (its records are sent again), one owns entities, one joins late, and the rest are
//! clean (they share records). Own test binary: the gather switches are process-wide.

use glam::Vec3;
use regia_ecs::prelude::*;
use regia_net::replication::{ConnWire, ServerReplication, register_replicated};
use regia_net::runtime::Datagram;
use regia_net::testing::{FrameFate, LoopbackHub, set_claim_gather, set_gather_workers, set_serial_gather};
use regia_net::*;
use regia_scene::transform::Transform;

const TAG_ACK: u8 = 4;
const TAG_STATE: u8 = 7;

#[derive(Component, Clone, Debug, PartialEq, Default, Replicate)]
struct Hp {
    hp: u32,
}

/// Clamps above 100: every encode counts the quantizer's clamp counter, so the counters show
/// whether a shared record's codec notes are counted once per connection that sent it.
#[derive(Component, Clone, Debug, PartialEq, Default, Replicate)]
struct Hot {
    #[replicate(quantize(min = 0.0, max = 100.0, bits = 8))]
    temp: f32,
}

/// Six fields, one written per tick: a delta against an older baseline carries more of them, so
/// the record of a lagging connection differs from the record of a current one.
#[derive(Component, Clone, Debug, PartialEq, Default, Replicate)]
struct Stats {
    a: u32,
    b: u32,
    c: u32,
    d: u32,
    e: u32,
    f: u32,
}

#[derive(Component, Clone, Debug, PartialEq, Default, Replicate)]
struct Secret(u32);

#[derive(Component, Clone, Debug, PartialEq, Default, Replicate)]
struct Group(u32);

fn setup(world: &mut World) {
    register_replicated::<Hp>(world, ReplicateOptions::default());
    register_replicated::<Hot>(world, ReplicateOptions::default());
    register_replicated::<Stats>(world, ReplicateOptions::default());
    register_replicated::<Secret>(
        world,
        ReplicateOptions {
            audience: Audience::OwnerOnly,
            ..ReplicateOptions::default()
        },
    );
    register_replicated::<Group>(
        world,
        ReplicateOptions {
            audience: Audience::SharedGroup,
            ..ReplicateOptions::default()
        },
    );
    world.resource_mut::<NetSettings>().replication.state_channel = StateChannel::Unreliable;
}

fn tag(d: &Datagram) -> u8 {
    d.bytes.first().copied().unwrap_or(0)
}

/// Every frame each client received, with its step, and the server's codec counters.
type Capture = (Vec<Vec<(u64, Vec<u8>)>>, u64);

/// Clean connections besides the five that differ: enough connections that the worker counts
/// split them differently.
const CLEAN: usize = 11;

/// `workers`: `None` = the serial gather.
fn capture(workers: Option<usize>) -> Capture {
    set_serial_gather(workers.is_none());
    set_gather_workers(workers.unwrap_or(0));
    let mut hub = LoopbackHub::new(NetMode::DedicatedServer, 91, setup);
    let clean_a = hub.add_client();
    let slow_acks = hub.add_client();
    let lossy = hub.add_client();
    let clean_b = hub.add_client();
    let owner = hub.add_client();
    let clean: Vec<usize> = (0..CLEAN).map(|_| hub.add_client()).collect();
    let slow_peer = hub.clients[slow_acks].peer;
    let lossy_peer = hub.clients[lossy].peer;
    let owner_peer = hub.clients[owner].peer;
    hub.up_drop = Some(Box::new(move |step, peer, d| {
        peer == slow_peer && tag(d) == TAG_ACK && !step.is_multiple_of(5)
    }));
    hub.down_filter = Some(Box::new(move |d, step| {
        if d.peer == lossy_peer && tag(d) == TAG_STATE && step % 4 == 1 {
            FrameFate::Drop
        } else {
            FrameFate::Deliver
        }
    }));
    let rep = || Replicated {
        transform: TransformReplication::None,
        ..Replicated::default()
    };
    let hps: Vec<Entity> = (0..40u32)
        .map(|i| hub.server.world.spawn((rep(), Hp { hp: i })).id())
        .collect();
    let hots: Vec<Entity> = (0..8u32)
        .map(|_| hub.server.world.spawn((rep(), Hot { temp: 1000.0 })).id())
        .collect();
    let owned: Vec<Entity> = (0..6u32)
        .map(|i| {
            hub.server
                .world
                .spawn((rep(), NetOwner(owner_peer), Hp { hp: i }, Secret(i)))
                .id()
        })
        .collect();
    let groups: Vec<Entity> = (0..4u32)
        .map(|i| hub.server.world.spawn((rep(), Group(i), Hp { hp: i })).id())
        .collect();
    let stats: Vec<Entity> = (0..24u32)
        .map(|_| hub.server.world.spawn((rep(), Stats::default())).id())
        .collect();
    // Replicated transforms: on the state channel a moving transform is a delta against the
    // baseline's transform and tick.
    let movers: Vec<Entity> = (0..16u32)
        .map(|i| {
            hub.server
                .world
                .spawn((
                    Replicated::default(),
                    Transform::from_translation(Vec3::new(i as f32, 0.0, 0.0)),
                ))
                .id()
        })
        .collect();
    let mut late = None;
    for t in 0..150u32 {
        if t == 60 {
            late = Some(hub.add_client());
        }
        for (i, e) in stats.iter().enumerate() {
            let mut s = hub.server.world.get_mut::<Stats>(*e).expect("stats");
            let v = t * 13 + i as u32;
            match (t as usize + i) % 6 {
                0 => s.a = v,
                1 => s.b = v,
                2 => s.c = v,
                3 => s.d = v,
                4 => s.e = v,
                _ => s.f = v,
            }
        }
        for (i, e) in movers.iter().enumerate() {
            let mut tr = hub.server.world.get_mut::<Transform>(*e).expect("transform");
            tr.translation.x += 0.37 * (i as f32 + 1.0);
            tr.translation.z -= 0.11 * (i as f32 + 1.0);
        }
        for (i, e) in hps.iter().enumerate() {
            if (i as u32 + t).is_multiple_of(3) {
                hub.server.world.get_mut::<Hp>(*e).expect("hp").hp = t * 7 + i as u32;
            }
        }
        for e in &hots {
            hub.server.world.get_mut::<Hot>(*e).expect("hot").temp = 1000.0 + t as f32;
        }
        for (i, e) in owned.iter().enumerate() {
            if (i as u32 + t).is_multiple_of(2) {
                hub.server.world.get_mut::<Secret>(*e).expect("secret").0 = t;
                hub.server.world.get_mut::<Hp>(*e).expect("hp").hp = t + 1;
            }
        }
        for e in &groups {
            hub.server.world.get_mut::<Group>(*e).expect("group").0 = t;
        }
        hub.step();
    }
    set_serial_gather(false);
    set_gather_workers(0);
    let replication = hub.server.world.resource::<ServerReplication>();
    for c in [clean_a, slow_acks, lossy, clean_b, owner]
        .into_iter()
        .chain(clean)
        .chain(late)
    {
        let wire = replication.state_link(hub.clients[c].peer).map(|l| l.wire);
        assert_eq!(wire, Some(ConnWire::Acked), "client {c} is on the state channel");
    }
    let clamped = replication.counters.quantize_clamped;
    let logs = hub
        .client_logs
        .iter()
        .map(|log| log.iter().map(|(s, d)| (*s, d.bytes.clone())).collect())
        .collect();
    (logs, clamped)
}

#[test]
fn pooled_gather_sends_the_serial_bytes_at_every_worker_count() {
    let (serial, serial_clamped) = capture(None);
    assert_eq!(serial.len(), 6 + CLEAN);
    for (c, log) in serial.iter().enumerate() {
        assert!(
            log.iter().filter(|(_, d)| tag_of(d) == TAG_STATE).count() > 60,
            "client {c} received state frames"
        );
    }
    assert!(serial_clamped > 0, "the fixture clamps on every encode");
    for workers in [1, 2, 4, 8] {
        let (pooled, pooled_clamped) = capture(Some(workers));
        assert_eq!(pooled.len(), serial.len(), "{workers} workers: clients");
        for (c, (a, b)) in serial.iter().zip(&pooled).enumerate() {
            let first = a.iter().zip(b).position(|(x, y)| x != y);
            assert_eq!(
                first, None,
                "{workers} workers, client {c}: first different frame"
            );
            assert_eq!(a.len(), b.len(), "{workers} workers, client {c}: frame count");
        }
        assert_eq!(
            serial_clamped, pooled_clamped,
            "{workers} workers: codec notes count once per use"
        );
    }
}

/// The default split with no worker count set: the calling thread and the pool's helpers claim
/// connections one at a time, so which thread builds which connection varies from run to run.
#[test]
fn claimed_gather_sends_the_serial_bytes() {
    let (serial, serial_clamped) = capture(None);
    for round in 0..3 {
        set_claim_gather(true);
        let (claimed, claimed_clamped) = capture(Some(0));
        assert_eq!(claimed.len(), serial.len(), "round {round}: clients");
        for (c, (a, b)) in serial.iter().zip(&claimed).enumerate() {
            let first = a.iter().zip(b).position(|(x, y)| x != y);
            assert_eq!(first, None, "round {round}, client {c}: first different frame");
            assert_eq!(a.len(), b.len(), "round {round}, client {c}: frame count");
        }
        assert_eq!(
            serial_clamped, claimed_clamped,
            "round {round}: codec notes count once per use"
        );
    }
}

fn tag_of(bytes: &[u8]) -> u8 {
    bytes.first().copied().unwrap_or(0)
}
