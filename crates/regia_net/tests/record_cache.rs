// SPDX-License-Identifier: MPL-2.0
//! Shared update records on the acknowledged state channel without the relevance pipeline: every
//! connection receives the same bytes on the same steps whether its update records are encoded for
//! it alone or shared with the connections that hold the same copy. The connections differ on
//! purpose: one loses most of its acknowledgments (its baselines lag), one loses some state frames
//! (it is sent other deltas), one owns entities (owner-only values and the ownership bit), one joins
//! late, and two are clean (they share records). The same holds whether each commit reads a shared
//! record in place or copies it, and when the commits are split over workers. Own test binary: the
//! record cache, commit share and worker switches are process-wide.

use glam::Vec3;
use regia_ecs::prelude::*;
use regia_net::replication::{ConnWire, ServerReplication, register_replicated};
use regia_net::runtime::Datagram;
use regia_net::testing::{FrameFate, LoopbackHub, set_commit_share, set_gather_workers, set_record_cache};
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

/// How a capture's update records are made: shared between connections, read in place by each
/// commit (else copied per connection), and the commits split as if over this many workers (0 =
/// one chunk on the calling thread).
#[derive(Clone, Copy, Debug)]
struct Variant {
    shared: bool,
    in_place: bool,
    workers: usize,
}

fn capture(v: Variant) -> Capture {
    set_record_cache(v.shared);
    set_commit_share(v.in_place);
    set_gather_workers(v.workers);
    let mut hub = LoopbackHub::new(NetMode::DedicatedServer, 91, setup);
    let clean_a = hub.add_client();
    let slow_acks = hub.add_client();
    let lossy = hub.add_client();
    let clean_b = hub.add_client();
    let owner = hub.add_client();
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
    set_record_cache(true);
    set_commit_share(true);
    set_gather_workers(0);
    let replication = hub.server.world.resource::<ServerReplication>();
    for c in [clean_a, slow_acks, lossy, clean_b, owner]
        .into_iter()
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
fn shared_update_records_send_the_same_bytes_to_connections_that_differ() {
    let own_variant = Variant {
        shared: false,
        in_place: true,
        workers: 0,
    };
    let (own, own_clamped) = capture(own_variant);
    assert_eq!(own.len(), 6);
    assert!(own_clamped > 0, "the fixture clamps on every encode");
    for v in [
        Variant {
            shared: true,
            in_place: false,
            workers: 0,
        },
        Variant {
            shared: true,
            in_place: true,
            workers: 0,
        },
        Variant {
            shared: true,
            in_place: true,
            workers: 4,
        },
    ] {
        let (shared, shared_clamped) = capture(v);
        for (c, (a, b)) in own.iter().zip(&shared).enumerate() {
            assert!(
                a.iter().filter(|(_, d)| tag_of(d) == TAG_STATE).count() > 60,
                "client {c} received state frames"
            );
            let first = a.iter().zip(b).position(|(x, y)| x != y);
            assert_eq!(first, None, "{v:?} client {c}: first different frame");
            assert_eq!(a.len(), b.len(), "{v:?} client {c}: frame count");
        }
        assert_eq!(
            own_clamped, shared_clamped,
            "{v:?}: codec notes count once per use"
        );
    }
}

fn tag_of(bytes: &[u8]) -> u8 {
    bytes.first().copied().unwrap_or(0)
}
