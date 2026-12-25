// SPDX-License-Identifier: MPL-2.0
//! Scripted migration to reserved successor sockets through ICE punch and relay fallback.

use std::collections::BTreeMap;
use std::io;
use std::net::{Ipv4Addr, SocketAddr};

use regia_net::client::{ClientConfig, ClientEvent, NetClient};
use regia_net::crypto::ServerIdentity;
use regia_net::handoff::{
    HandoffAction, HandoffClient, HandoffConfig, HandoffError, HandoffHost, HostLink, ResumePath,
    ResumeRouteError, ResumeTarget, SuccessorRoute,
};
use regia_net::payload::NetGame;
use regia_net::relay::{NatFiltering, NatMapping, RelayConfig, RelayCore, RelayServer, SimNat};
use regia_net::server::{NetServer, ServerConfig, ServerEvent};
use regia_net::server_host::{JoinRoute, JoinTicket, RelayRegistrar, relay_split};
use regia_net::socket::{DatagramSocket, LoopbackNet, LoopbackSocket};
use regia_net::{CryptoMode, PeerId};

struct Mini;
impl NetGame for Mini {
    type Message = Vec<u8>;
    type Input = u8;
    type JoinData = ();
    const GAME_ID: &'static str = "successor-route-test";
    const PROTOCOL_VERSION: u32 = 1;
}

fn addr(ip: [u8; 4], port: u16) -> SocketAddr {
    (ip, port).into()
}
fn relay_addr() -> SocketAddr {
    addr([192, 0, 2, 1], 7800)
}
fn identity(seed: u8) -> ServerIdentity {
    ServerIdentity::derived(&[seed; 32]).expect("identity")
}

/// A private game socket with a public socket per NAT mapping. Receive filtering follows the
/// same NAT model used by the existing relay and ICE integration tests.
struct NatSocket {
    net: LoopbackNet,
    nat: SimNat,
    private: SocketAddr,
    ports: BTreeMap<u16, LoopbackSocket>,
}
impl NatSocket {
    fn new(net: &LoopbackNet, symmetric: bool, last: u8) -> Self {
        Self {
            net: net.clone(),
            nat: SimNat::new(
                if symmetric {
                    NatMapping::AddressAndPortDependent
                } else {
                    NatMapping::EndpointIndependent
                },
                NatFiltering::AddressAndPortDependent,
                Ipv4Addr::new(198, 51, 100, last),
            ),
            private: addr([10, 0, 0, last], 7780),
            ports: BTreeMap::new(),
        }
    }
}
impl DatagramSocket for NatSocket {
    fn send_to(&mut self, bytes: &[u8], dest: SocketAddr) -> io::Result<()> {
        let public = self.nat.outbound(dest);
        if let std::collections::btree_map::Entry::Vacant(entry) = self.ports.entry(public.port()) {
            entry.insert(self.net.bind(public)?);
        }
        if let Some(socket) = self.ports.get_mut(&public.port()) {
            socket.send_to(bytes, dest)?;
        }
        Ok(())
    }
    fn recv_from(&mut self, buf: &mut [u8]) -> io::Result<Option<(usize, SocketAddr)>> {
        for (port, socket) in &mut self.ports {
            while let Some((n, from)) = socket.recv_from(buf)? {
                if self.nat.inbound(from, *port) {
                    return Ok(Some((n, from)));
                }
            }
        }
        Ok(None)
    }
    fn local_addr(&self) -> io::Result<SocketAddr> {
        Ok(self.private)
    }
}

fn relay(net: &LoopbackNet) -> RelayServer<LoopbackSocket> {
    RelayServer::from_core(
        net.bind(relay_addr()).expect("relay"),
        (0..8)
            .map(|i| net.bind(addr([192, 0, 2, 1], 40_000 + i)).expect("allocation"))
            .collect(),
        RelayCore::with_config(31, [55; 32], RelayConfig::default()),
    )
}

/// Delivers the sealed-link control payloads at the sans-IO seam, with a deliberately unusable
/// source-specific relay allocation as the old host's observed successor address.
fn roster(route: SuccessorRoute, chained: bool) -> (HandoffHost, HandoffClient, HandoffClient) {
    let id = if chained { 2 } else { 1 };
    let mut host = HandoffHost::with_secret(HandoffConfig::default(), [33; 32]);
    host.set_peers(&[
        (PeerId(1), addr([192, 0, 2, 1], 45_001)),
        (PeerId(2), addr([192, 0, 2, 1], 45_002)),
        (PeerId(3), addr([203, 0, 113, 3], 5000)),
    ]);
    host.set_successors(if chained {
        &[PeerId(1), PeerId(2)]
    } else {
        &[PeerId(1)]
    });
    let mut successor = HandoffClient::new(HandoffConfig::default())
        .with_identity(identity(id))
        .with_port(7780);
    successor.set_peer(PeerId(u32::from(id)));
    successor.set_route(route).expect("route");
    successor.set_appointed(true);
    host.on_payload(
        PeerId(u32::from(id)),
        &successor.poll_out().expect("announcement"),
    )
    .expect("announce");
    if chained {
        let mut first = HandoffClient::new(HandoffConfig::default())
            .with_identity(identity(1))
            .with_port(7781);
        first.set_appointed(true);
        host.on_payload(PeerId(1), &first.poll_out().expect("first"))
            .expect("first");
    }
    let mut client = HandoffClient::new(HandoffConfig::default());
    client.set_peer(PeerId(3));
    for out in host.poll() {
        if out.peer == PeerId(3) {
            client.on_payload(&out.bytes).expect("client roster");
        } else if out.peer == PeerId(u32::from(id)) {
            successor.on_payload(&out.bytes).expect("successor grant/roster");
        }
    }
    (host, successor, client)
}

#[derive(Clone, Copy)]
enum Sequence {
    First,
    MissingFirst,
    NextEpoch,
}

fn next_epoch(
    host: &mut HandoffHost,
    successor: &mut HandoffClient,
    observer: &mut HandoffClient,
    loss: u64,
) {
    let old_ticket = observer.roster().expect("original roster").successors[1].ticket;
    let mut first = HandoffClient::new(HandoffConfig::default())
        .with_identity(identity(1))
        .with_port(7781);
    first.set_peer(PeerId(1));
    first.set_appointed(true);
    host.resend(PeerId(1));
    host.resend(PeerId(3));
    let mut old_roster = None;
    for out in host.poll() {
        if out.peer == PeerId(1) {
            first.on_payload(&out.bytes).expect("first grant/roster");
        } else if out.peer == PeerId(3) {
            old_roster = Some(out.bytes);
        }
    }
    let Some(HandoffAction::Arm(first_plan)) = first.poll(loss, HostLink::gone(), true) else {
        panic!("first successor arms");
    };
    for client in [&mut *successor, &mut *observer] {
        let Some(HandoffAction::Resume(target)) = client.poll(loss, HostLink::gone(), true) else {
            panic!("resume first successor");
        };
        assert_eq!(target.peer, PeerId(1));
    }
    first.peer_resumed(loss + 10, PeerId(2));
    assert!(matches!(
        first.poll(loss + 10, HostLink::gone(), true),
        Some(HandoffAction::Commit)
    ));
    assert!(first.is_host());
    successor.resumed(loss + 10, PeerId(2));
    observer.resumed(loss + 10, PeerId(3));
    let retained = first_plan.epoch;
    let mut promoted = HandoffHost::with_secret(HandoffConfig::default(), [91; 32]).with_epoch(retained);
    promoted.set_peers(&[
        (PeerId(2), addr([192, 0, 2, 1], 45_012)),
        (PeerId(3), addr([203, 0, 113, 3], 5000)),
    ]);
    promoted.set_successors(&[PeerId(2)]);
    successor.set_appointed(true);
    promoted
        .on_payload(
            PeerId(2),
            &successor.poll_out().expect("reannounce retained route"),
        )
        .expect("announce");
    for out in promoted.poll() {
        if out.peer == PeerId(2) {
            successor
                .on_payload(&out.bytes)
                .expect("second successor grant/roster");
        } else {
            observer.on_payload(&out.bytes).expect("new epoch roster");
        }
    }
    assert_eq!(observer.roster().expect("new roster").epoch, 2);
    assert_ne!(
        observer.roster().expect("new roster").successors[0].ticket,
        old_ticket
    );
    assert_eq!(
        observer.on_payload(&old_roster.expect("old roster")),
        Err(HandoffError::Stale)
    );
}

fn migration(symmetric: bool, sequence: Sequence) {
    let chained = !matches!(sequence, Sequence::First);

    let net = LoopbackNet::new();
    let mut relay = relay(&net);
    let id = if chained { 2 } else { 1 };
    let (game, control) = relay_split(NatSocket::new(&net, symmetric, id), relay_addr());
    let ticket = JoinTicket::from_game_socket(Some(identity(id).public()));
    let mut registrar = RelayRegistrar::new(Box::new(control), relay_addr(), &ticket).expect("registrar");
    for step in 0..100 {
        registrar.update(step * 10);
        relay.update(step * 10);
        if registrar.join_code().is_some() {
            break;
        }
    }
    let route = SuccessorRoute::from_registrar(&registrar, identity(id).public()).expect("reservation ready");
    assert_eq!(
        SuccessorRoute::from_registrar(&registrar, identity(90).public()),
        Err(HandoffError::RouteIdentity)
    );
    let (mut old_host, mut successor, mut handoff) = roster(route, chained);
    let loss = 2_000;
    let target_at = if chained { loss + 3_000 } else { loss };
    if matches!(sequence, Sequence::NextEpoch) {
        next_epoch(&mut old_host, &mut successor, &mut handoff, loss);
    } else if chained {
        let Some(HandoffAction::Resume(first)) = handoff.poll(loss, HostLink::gone(), false) else {
            panic!("first attempt");
        };
        assert_eq!(first.peer, PeerId(1));
        assert!(matches!(first.route, SuccessorRoute::Direct(_)));
        assert!(successor.poll(loss, HostLink::gone(), true).is_some());
    }
    let Some(HandoffAction::Arm(plan)) = successor.poll(target_at, HostLink::gone(), true) else {
        panic!("successor arms");
    };
    assert_eq!(plan.route, route);
    assert_eq!(
        plan.epoch,
        if matches!(sequence, Sequence::NextEpoch) {
            3
        } else {
            2
        }
    );
    let mut server = NetServer::<Mini, _>::with_secret(
        game,
        plan.server_config(ServerConfig {
            crypto: CryptoMode::Required,
            ..ServerConfig::default()
        }),
        [77; 32],
    );
    server.add_relay_ip(relay_addr().ip());
    plan.apply(&mut server).expect("adopt peers");
    let Some(HandoffAction::Resume(target)) = handoff.poll(target_at, HostLink::gone(), false) else {
        panic!("resume successor");
    };
    assert_eq!(target.peer, PeerId(u32::from(id)));
    assert_eq!(target.route, route);
    let mut path =
        ResumePath::new(NatSocket::new(&net, symmetric, 3), &target, [89; 16]).expect("resume path");
    let mut client = None;
    let mut resumed = Vec::new();
    let mut connected = None;
    let mut server_received = false;
    let mut client_received = false;
    for step in 0..280 {
        let now = target_at + step * 10;
        path.update(now).expect("route update");
        if client.is_none()
            && let Some((socket, to)) = path.take_socket()
        {
            client = Some(
                NetClient::<Mini, _>::connect(
                    socket,
                    to,
                    target.client_config(ClientConfig {
                        crypto: CryptoMode::Required,
                        ..ClientConfig::default()
                    }),
                    &(),
                )
                .expect("connect"),
            );
        }
        relay.update(now);
        registrar.update(now);
        server.receive(now);
        while let Some(event) = server.poll_event() {
            match event {
                ServerEvent::PeerResumed { peer, .. } => {
                    successor.peer_resumed(now, peer);
                    resumed.push(peer);
                }
                ServerEvent::PeerJoined { peer, .. } => panic!("resumed as a new peer {peer:?}"),
                ServerEvent::Message { peer, message, .. } => {
                    assert_eq!(peer, PeerId(3));
                    assert_eq!(message, vec![17, 23]);
                    server_received = true;
                    server
                        .send(peer, regia_net::Channel::GAME_RPC, &vec![29, 31])
                        .expect("reply");
                }
                _ => {}
            }
        }
        server.advance_tick(|_, _| {});
        server.flush(now);
        if let Some(client) = &mut client {
            client.update(now);
            while let Some(event) = client.poll_event() {
                match event {
                    ClientEvent::Connected { peer, .. } => {
                        connected = Some(peer);
                        handoff.resumed(now, peer);
                        client
                            .send(regia_net::Channel::GAME_RPC, &vec![17, 23])
                            .expect("game message");
                    }
                    ClientEvent::Message { message, .. } => {
                        assert_eq!(message, vec![29, 31]);
                        client_received = true;
                    }
                    _ => {}
                }
            }
        }
        relay.update(now);
    }
    assert_eq!(connected, Some(PeerId(3)));
    assert!(
        server_received && client_received,
        "reliable game traffic survives the route"
    );
    assert!(matches!(
        successor.poll(target_at + 2_800, HostLink::gone(), true),
        Some(HandoffAction::Commit)
    ));
    assert!(successor.is_host());
    assert_eq!(resumed, vec![PeerId(3)]);
    assert!(client.as_ref().is_some_and(NetClient::is_sealed));
    if symmetric {
        assert!(matches!(path.route(), Some(JoinRoute::Relayed(_))));
        assert_eq!(registrar.confirmed_allocations(), 1);
    } else {
        assert_eq!(path.route(), Some(JoinRoute::DirectChosen));
        assert!(path.checks().is_some_and(|checks| checks.nominated().is_some()));
    }
    let mut state = regia_net::status::NetAgentState::default();
    successor.publish("promoted", &mut state);
    assert_eq!(
        successor.status().successors[usize::from(matches!(sequence, Sequence::MissingFirst))].route,
        "relay"
    );
}

#[test]
fn nated_successor_resumes_over_a_nominated_punch_pair() {
    migration(false, Sequence::First);
}
#[test]
fn symmetric_nat_falls_back_to_relay_and_keeps_peer_identity() {
    migration(true, Sequence::First);
}
#[test]
fn failed_first_successor_then_relayed_second_successor() {
    migration(true, Sequence::MissingFirst);
}

#[test]
fn second_host_loss_reuses_reserved_relay_route_with_fresh_epoch_tickets() {
    migration(true, Sequence::NextEpoch);
}

#[test]
fn forged_lookup_key_is_rejected_before_a_resume_socket_is_exposed() {
    let net = LoopbackNet::new();
    let mut relay = relay(&net);
    let (game, control) = relay_split(
        net.bind(addr([203, 0, 113, 90], 7780)).expect("impostor"),
        relay_addr(),
    );
    let mut registrar = RelayRegistrar::new(
        Box::new(control),
        relay_addr(),
        &JoinTicket::from_game_socket(Some(identity(90).public())),
    )
    .expect("registrar");
    for step in 0..100 {
        registrar.update(step * 10);
        relay.update(step * 10);
    }
    let route = SuccessorRoute::from_registrar(&registrar, identity(90).public()).expect("forged route");
    let target = ResumeTarget {
        rank: 0,
        peer: PeerId(1),
        addr: relay_addr(),
        route,
        server_key: identity(1).public(),
        ticket: [34; 16],
        takeover_ms: 3_000,
    };
    let mut path = ResumePath::new(
        net.bind(addr([203, 0, 113, 3], 5000)).expect("client"),
        &target,
        [65; 16],
    )
    .expect("path");
    let mut refused = false;
    for step in 0..100 {
        let now = 2_000 + step * 10;
        relay.update(now);
        registrar.update(now);
        if let Err(error) = path.update(now) {
            assert_eq!(error, ResumeRouteError::Identity);
            assert_eq!(error.code(), "handoff_route_identity");
            refused = true;
            break;
        }
        assert!(path.take_socket().is_none());
    }
    assert!(refused);
    assert!(path.take_socket().is_none());
    assert_eq!(path.update(4_000), Err(ResumeRouteError::Identity));
    drop(game);
}

#[test]
fn registration_claiming_the_roster_key_cannot_replace_the_private_key_proof() {
    use regia_net::client::ClientEnd;
    let net = LoopbackNet::new();
    let mut relay = relay(&net);
    let (game, control) = relay_split(
        net.bind(addr([203, 0, 113, 90], 7780)).expect("impostor"),
        relay_addr(),
    );
    let pinned = identity(1).public();
    let mut registrar = RelayRegistrar::new(
        Box::new(control),
        relay_addr(),
        &JoinTicket::from_game_socket(Some(pinned)),
    )
    .expect("registration with copied public metadata");
    let mut server = NetServer::<Mini, _>::with_secret(
        game,
        ServerConfig {
            crypto: CryptoMode::Required,
            identity: Some(identity(90)),
            ..ServerConfig::default()
        },
        [56; 32],
    );
    for step in 0..100 {
        registrar.update(step * 10);
        relay.update(step * 10);
    }
    let route = SuccessorRoute::from_registrar(&registrar, pinned).expect("route metadata");
    let target = ResumeTarget {
        rank: 0,
        peer: PeerId(1),
        addr: relay_addr(),
        route,
        server_key: pinned,
        ticket: [35; 16],
        takeover_ms: 3_000,
    };
    let mut path = ResumePath::new(
        net.bind(addr([203, 0, 113, 3], 5000)).expect("client"),
        &target,
        [66; 16],
    )
    .expect("path");
    let mut client = None;
    let mut ended = None;
    for step in 0..280 {
        let now = 2_000 + step * 10;
        relay.update(now);
        registrar.update(now);
        path.update(now).expect("public metadata matches");
        if client.is_none()
            && let Some((socket, addr)) = path.take_socket()
        {
            client = Some(
                NetClient::<Mini, _>::connect(
                    socket,
                    addr,
                    target.client_config(ClientConfig::default()),
                    &(),
                )
                .expect("connect"),
            );
        }
        server.update(now);
        while let Some(event) = server.poll_event() {
            assert!(!matches!(
                event,
                ServerEvent::PeerJoined { .. } | ServerEvent::PeerResumed { .. }
            ));
        }
        if let Some(client) = &mut client {
            client.update(now);
            while let Some(event) = client.poll_event() {
                match event {
                    ClientEvent::Connected { .. } => panic!("impostor authenticated"),
                    ClientEvent::Ended(reason) => ended = Some(reason),
                    _ => {}
                }
            }
        }
    }
    assert_eq!(ended, Some(ClientEnd::ServerKeyMismatch));
}
