// SPDX-License-Identifier: MPL-2.0
//! Fit-audit proof and concrete gap tests for ECS-free hosting and migration.
//!
//! Runs with both default features and `--no-default-features` (`regia_net` core only).

#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "../examples/net_core_listen.rs"]
#[allow(dead_code)]
mod net_core_listen;

use std::net::SocketAddr;

use glam::Vec3;
use regia_net::external_replication::{
    ExternalConfig, ExternalInterpolator, ExternalReplication, ExternalSource, InterpolatorConfig,
};
use regia_net::handoff::{
    HandoffAction, HandoffClient, HandoffConfig, HandoffHost, HostLink, SuccessorRoute,
};
use regia_net::{FieldDef, FieldKind, FieldValue, NetTick, PeerId, ServerIdentity, SnapshotSchema};

struct SingleEntity(i32);

impl ExternalSource<u32> for SingleEntity {
    fn record(&self, _key: u32, out: &mut Vec<FieldValue>) {
        out.push(FieldValue::I32(self.0));
    }
}

fn i32_schema() -> SnapshotSchema {
    SnapshotSchema::new(vec![FieldDef::new("x", FieldKind::I32)]).expect("schema")
}

/// Proves the shared ECS-free simulation runs as both a listen server (zero-latency host player,
/// single simulation step per tick) and a dedicated headless server without the `ecs` feature.
#[test]
fn shared_sim_runs_in_listen_and_dedicated_modes_without_ecs() {
    let listen = net_core_listen::run(net_core_listen::HostMode::Listen, 2, 60).expect("listen");
    assert_eq!(
        listen.sim_steps, 60,
        "listen server runs one simulation, never two"
    );
    assert_eq!(
        listen.local_host_pos,
        Some(120),
        "host player advances +2/tick with zero latency"
    );
    assert_eq!(listen.positions.get(&PeerId::SERVER), Some(&120));
    for view in &listen.remote_views {
        assert_eq!(
            view.get(&PeerId::SERVER),
            Some(&120),
            "remote clients replicate the in-process host player"
        );
    }

    let dedicated = net_core_listen::run(net_core_listen::HostMode::Dedicated, 2, 60).expect("dedicated");
    assert_eq!(dedicated.sim_steps, 60);
    assert_eq!(dedicated.local_host_pos, None);
    assert!(
        !dedicated.positions.contains_key(&PeerId::SERVER),
        "dedicated server has no in-process host player"
    );
    assert_eq!(dedicated.positions.len(), 2);
}

/// Area 1, gap 1.2 (fixed, ADR-16149): after a host migration the promoted successor's fresh
/// `ExternalReplication` numbers its packets from `Seq(1)` again. `ExternalInterpolator::reset_stream`
/// restarts the acknowledged sequence with the stream, so the new host's acks name `Seq(1)` for
/// both the baseline and the applied packet.
#[test]
fn gap_external_interpolator_sticks_applied_seq_after_host_migration() {
    let peer = PeerId(1);
    let mut old_host =
        ExternalReplication::<u32>::new(i32_schema(), ExternalConfig::default()).expect("old host");
    old_host.add_client(peer).expect("add");
    old_host.set_viewpoints(peer, &[Vec3::ZERO]).expect("vp");
    old_host.upsert(1, Vec3::ZERO, 0).expect("upsert");

    let mut interp = ExternalInterpolator::<u32>::new(i32_schema(), InterpolatorConfig::default());
    let mut packets = Vec::new();
    // Run past DEFAULT_BASELINE_CAPACITY (64) so SnapshotDecoder detects a stream restart.
    for tick in 1..=70u32 {
        let src = SingleEntity(tick as i32);
        packets.clear();
        old_host
            .send_tick(NetTick(tick), &src, &mut packets)
            .expect("old send");
        for pkt in &packets {
            interp.receive(&pkt.bytes).expect("old recv");
            if let Some(ack) = interp.ack() {
                old_host.ack(peer, ack).expect("old ack");
            }
        }
    }
    assert_eq!(interp.ack().expect("ack").applied.0, 70);

    // Host migrates: the promoted successor creates a fresh ExternalReplication starting at Seq(1).
    let mut new_host =
        ExternalReplication::<u32>::new(i32_schema(), ExternalConfig::default()).expect("new host");
    new_host.add_client(peer).expect("add");
    new_host.set_viewpoints(peer, &[Vec3::ZERO]).expect("vp");
    new_host.upsert(1, Vec3::ZERO, 0).expect("upsert");

    // The client resumed to the new host: it drops the old connection and restarts the stream.
    interp.reset_stream();
    assert!(
        interp.ack().is_none(),
        "nothing acknowledged on the new stream yet"
    );

    packets.clear();
    new_host
        .send_tick(NetTick(71), &SingleEntity(71), &mut packets)
        .expect("new send");
    let recv = interp.receive(&packets[0].bytes).expect("new recv");
    assert_eq!(recv.seq.0, 1);

    let ack = interp.ack().expect("ack after migration");
    assert_eq!(
        ack.baseline.0, 1,
        "SnapshotDecoder restarted its baseline to Seq(1)"
    );
    // Before the reset existed, `applied` stayed at Seq(70) because `seq_newer(1, 70)` is false.
    assert_eq!(
        ack.applied.0, 1,
        "ExternalInterpolator::ack().applied should restart to Seq(1) after host migration, got {}",
        ack.applied.0
    );
}

/// Area 1, gap 1.3 (fixed, ADR-16149): in a 2-player replication listen-server match (host + 1
/// client using `HandoffClient::with_port(nonzero)`), the lone survivor arms with nobody to wait
/// for and commits without waiting for the transport's 20 s `link.ended`.
#[test]
fn gap_handoff_armed_lone_survivor_stalls_without_link_ended() {
    let mut host = HandoffHost::with_secret(HandoffConfig::default(), [11; 32]);
    let client_addr: SocketAddr = "10.0.0.2:5000".parse().expect("addr");
    host.set_peers(&[(PeerId(1), client_addr)]);
    host.set_successors(&[PeerId(1)]);

    let mut client = HandoffClient::new(HandoffConfig::default())
        .with_identity(ServerIdentity::derived(&[1; 32]).expect("id"))
        .with_port(7779);
    client.set_peer(PeerId(1));
    assert!(client.set_appointed(true));
    host.on_payload(PeerId(1), &client.poll_out().expect("announce"))
        .expect("accept announce");
    for out in host.poll() {
        client.on_payload(&out.bytes).expect("roster/grant");
    }

    // Host goes silent at t = 0; at t = 1500 the lone survivor arms.
    let link = HostLink {
        last_heard_ms: 0,
        ended: false,
    };
    let arm = client.poll(1_500, link, true);
    assert!(matches!(arm, Some(HandoffAction::Arm(_))), "got {arm:?}");

    // Past takeover_ms (3_000) and quorum_wait_ms (10_000), a lone survivor still has not committed.
    let commit = client.poll(12_000, link, true);
    assert!(
        matches!(commit, Some(HandoffAction::Commit)),
        "lone survivor with expected=0 should commit without waiting 20 s for link.ended, got {commit:?}"
    );
}

/// Concrete gap (Area 1): `HandoffHost` builds successor addresses from the source `SocketAddr`
/// the host sees (`p.addr`) plus the successor's announced port. When a successor joined through a
/// relay allocation (`relay_ip:alloc_port`), `HandoffHost` advertises `relay_ip:announced_port`
/// instead of a relay join code or ICE candidates.
///
/// A reserved route must replace the source-specific address, retaining the pinned key.
#[test]
fn gap_handoff_roster_breaks_for_relayed_successor() {
    let relay_alloc_addr: SocketAddr = "198.51.100.10:41002".parse().expect("relay alloc addr");
    let client_b_addr: SocketAddr = "203.0.113.5:5000".parse().expect("client b");
    let mut host = HandoffHost::with_secret(HandoffConfig::default(), [22; 32]);
    host.set_peers(&[(PeerId(1), relay_alloc_addr), (PeerId(2), client_b_addr)]);
    host.set_successors(&[PeerId(1)]);

    let mut succ = HandoffClient::new(HandoffConfig::default())
        .with_identity(ServerIdentity::derived(&[2; 32]).expect("id"))
        .with_port(7780);
    succ.set_peer(PeerId(1));
    let route = SuccessorRoute::Relay {
        relay: "198.51.100.10:7800".parse().expect("relay"),
        direct_hint: None,
        join_code: *b"ABC234",
    };
    succ.set_route(route).expect("reserved route");
    assert!(succ.set_appointed(true));
    host.on_payload(PeerId(1), &succ.poll_out().expect("announce"))
        .expect("announce");

    let mut peer_b = HandoffClient::new(HandoffConfig::default());
    peer_b.set_peer(PeerId(2));
    for out in host.poll() {
        if out.peer == PeerId(2) {
            peer_b.on_payload(&out.bytes).expect("roster");
        }
    }
    let row = &peer_b.roster().expect("roster").successors[0];
    assert_eq!(row.route, route);
    assert_eq!(row.key, ServerIdentity::derived(&[2; 32]).expect("id").public());
    let advertised = row.addr;
    // Advertised is 198.51.100.10:7780 — a port on the relay server, not a valid path to Peer 1.
    assert_ne!(
        advertised,
        SocketAddr::new(relay_alloc_addr.ip(), 7780),
        "roster advertised an invalid port on the relay's IP ({advertised}); relay/ICE path is missing"
    );
}
