// SPDX-License-Identifier: MPL-2.0
//! Wire 7 (spec 124 § 17, ADR-10449): the replication runtime reads the reserved pause frame
//! (`TAG_PAUSE`) at both ends. A well-formed one is read and dropped (the pause work items act on its
//! records); it is never a malformed frame that kicks a peer or closes a link. A malformed one
//! still is. In-process loopback hub, fixed ticks, no wall clock.

use regia_ecs::prelude::*;
use regia_net::message::Channel;
use regia_net::model::NetMode;
use regia_net::pause_wire::{PauseFrame, PauseRecord, PauseRecordKind, TAG_PAUSE};
use regia_net::runtime::{Datagram, NetNode};
use regia_net::testing::LoopbackHub;
use regia_net::{DisconnectReason, PeerId};

fn setup(_: &mut World) {}

/// One record of every kind, as the pause work items will send them.
fn every_record() -> Vec<u8> {
    PauseFrame {
        records: [
            PauseRecordKind::State,
            PauseRecordKind::Ctl,
            PauseRecordKind::Refused,
            PauseRecordKind::Policy,
            PauseRecordKind::Roles,
            PauseRecordKind::Reserved(0x0F),
        ]
        .into_iter()
        .map(|kind| PauseRecord {
            kind,
            body: vec![kind.to_u8(); 12],
        })
        .collect(),
    }
    .encode()
    .expect("a pause frame within its caps")
}

/// A pause frame whose count says one record and whose kind is 0: malformed.
fn malformed() -> Vec<u8> {
    vec![TAG_PAUSE, 1, 0x00, 0]
}

#[test]
fn a_server_reads_a_pause_frame_and_keeps_the_peer() {
    let mut hub = LoopbackHub::new(NetMode::DedicatedServer, 7, setup);
    let c = hub.add_client();
    let peer = hub.clients[c].peer;
    for _ in 0..3 {
        hub.server.tick();
    }
    let send = |hub: &mut LoopbackHub, bytes: Vec<u8>| {
        hub.server.world.resource_mut::<NetNode>().inbox.push(Datagram {
            peer,
            channel: Channel::ReliableUnordered,
            bytes,
        });
        hub.server.tick();
    };
    send(&mut hub, every_record());
    send(&mut hub, every_record());
    let node = hub.server.world.resource::<NetNode>();
    assert!(
        node.disconnects.iter().all(|d| d.peer != peer),
        "a well-formed pause frame kicked the peer: {:?}",
        node.disconnects.iter().map(|d| d.reason).collect::<Vec<_>>()
    );
    assert!(node.has_peer(peer));
    // A malformed pause frame is a malformed frame like any other.
    send(&mut hub, malformed());
    let node = hub.server.world.resource::<NetNode>();
    assert!(
        node.disconnects
            .iter()
            .any(|d| d.peer == peer && d.reason == DisconnectReason::MalformedPacket),
        "a malformed pause frame was not refused"
    );
}

#[test]
fn a_client_reads_a_pause_frame_and_keeps_the_link() {
    let mut hub = LoopbackHub::new(NetMode::DedicatedServer, 7, setup);
    let c = hub.add_client();
    let send = |hub: &mut LoopbackHub, bytes: Vec<u8>| {
        let client = &mut hub.clients[c];
        client.world.resource_mut::<NetNode>().inbox.push(Datagram {
            peer: PeerId::SERVER,
            channel: Channel::ReliableUnordered,
            bytes,
        });
        client.tick();
    };
    send(&mut hub, every_record());
    send(&mut hub, every_record());
    assert_eq!(hub.clients[c].world.resource::<NetNode>().closed, None);
    send(&mut hub, malformed());
    assert_eq!(
        hub.clients[c].world.resource::<NetNode>().closed,
        Some(DisconnectReason::ProtocolError)
    );
}
