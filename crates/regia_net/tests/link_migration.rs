// SPDX-License-Identifier: MPL-2.0
//! SP-47: actual encrypted NetLinks, fixed-step loopback, no sleeps or goldens.
#![cfg(feature = "ecs")]

use regia_ecs::prelude::*;
use regia_net::bridge::NetFrame;
use regia_net::link::migration::{MigrationConfig, NetLinkMigration};
use regia_net::link::{LinkClock, LinkOptions, NetLink, net_link_flush, net_link_receive};
use regia_net::replication::{ReplicateOptions, Replicated, register_replicated};
use regia_net::runtime::{NetEntities, ensure_resources, run_net_tick};
use regia_net::{
    CryptoMode, DatagramSocket, LocalPeer, LoopbackNet, LoopbackSocket, NetGame, NetId, NetMode, NetOwner,
    NetRole, PeerId, Replicate,
};
use std::net::SocketAddr;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

struct Game;
impl NetGame for Game {
    type Message = NetFrame;
    type Input = u8;
    type JoinData = ();
    const GAME_ID: &'static str = "test.ecs-migration";
    const PROTOCOL_VERSION: u32 = 1;
}
#[derive(Component, Clone, Debug, PartialEq, Default, Replicate)]
struct Health(u32);
#[derive(Component, Clone, Debug, PartialEq, Default, Replicate)]
struct Blob {
    #[replicate(max_len = 100000)]
    bytes: Vec<u8>,
}

struct GateSocket {
    socket: LoopbackSocket,
    open: Arc<AtomicBool>,
}
impl DatagramSocket for GateSocket {
    fn local_addr(&self) -> std::io::Result<SocketAddr> {
        self.socket.local_addr()
    }
    fn send_to(&mut self, bytes: &[u8], to: SocketAddr) -> std::io::Result<()> {
        if self.open.load(Ordering::Relaxed) {
            self.socket.send_to(bytes, to)
        } else {
            Ok(())
        }
    }
    fn recv_from(&mut self, buffer: &mut [u8]) -> std::io::Result<Option<(usize, SocketAddr)>> {
        if self.open.load(Ordering::Relaxed) {
            self.socket.recv_from(buffer)
        } else {
            while self.socket.recv_from(buffer)?.is_some() {}
            Ok(None)
        }
    }
}
fn addr(port: u16) -> SocketAddr {
    ([127, 0, 0, 1], port).into()
}
fn options() -> LinkOptions {
    LinkOptions {
        crypto: CryptoMode::Required,
        clock: LinkClock::Manual {
            start_ms: 0,
            step_us: 16_667,
        },
        ..Default::default()
    }
}
fn world(net: &LoopbackNet, mode: NetMode, listen_addr: SocketAddr, open: Arc<AtomicBool>) -> World {
    let mut world = World::new();
    world.insert_resource(mode);
    ensure_resources(&mut world);
    register_replicated::<Health>(&mut world, ReplicateOptions::default());
    register_replicated::<Blob>(&mut world, ReplicateOptions::default());
    let network = net.clone();
    world.insert_resource(NetLinkMigration::with_binder(
        MigrationConfig {
            listen_addr,
            ..Default::default()
        },
        Arc::new(move |bind| {
            Ok(Box::new(GateSocket {
                socket: network.bind(bind)?,
                open: open.clone(),
            }))
        }),
    ));
    world.insert_resource(NetLink::default());
    world
}
fn step(world: &mut World) {
    net_link_receive(world);
    run_net_tick(world, &mut Schedule::default());
    net_link_flush(world);
}
struct Rig {
    net: LoopbackNet,
    host: World,
    clients: Vec<World>,
    gates: Vec<Arc<AtomicBool>>,
    host_gate: Arc<AtomicBool>,
    peers: Vec<PeerId>,
    ids: Vec<NetId>,
    old_host: NetId,
    dead: Option<usize>,
    host_running: bool,
}
impl Rig {
    fn new(count: usize) -> Self {
        Self::with_host_port(count, 7100)
    }
    fn with_host_port(count: usize, host_port: u16) -> Self {
        Self::with_link_options(count, host_port, options())
    }
    fn with_link_options(count: usize, host_port: u16, link_options: LinkOptions) -> Self {
        let net = LoopbackNet::new();
        let host_gate = Arc::new(AtomicBool::new(true));
        let mut host = world(&net, NetMode::ListenServer, addr(host_port), host_gate.clone());
        host.resource_mut::<NetLink>()
            .host::<Game>(
                Box::new(GateSocket {
                    socket: net.bind(addr(7000)).expect("bind"),
                    open: host_gate.clone(),
                }),
                &link_options,
            )
            .expect("host");
        let gates: Vec<_> = (0..count).map(|_| Arc::new(AtomicBool::new(true))).collect();
        let clients = gates
            .iter()
            .enumerate()
            .map(|(i, gate)| {
                let mut client_options = link_options.clone();
                client_options.conditioner.seed = client_options.conditioner.seed.wrapping_add(i as u64 + 1);
                let listen_addr = SocketAddr::from(([127, 0, 0, (i + 2) as u8], 7200 + i as u16));
                let mut world = world(&net, NetMode::Client, listen_addr, gate.clone());
                world
                    .resource_mut::<NetLink>()
                    .connect::<Game>(
                        Box::new(GateSocket {
                            socket: net.bind(SocketAddr::new(listen_addr.ip(), 0)).expect("bind"),
                            open: gate.clone(),
                        }),
                        addr(7000),
                        &client_options,
                    )
                    .expect("connect");
                world
            })
            .collect();
        let mut rig = Self {
            net,
            host,
            clients,
            gates,
            host_gate,
            peers: Vec::new(),
            ids: Vec::new(),
            old_host: NetId(0),
            dead: None,
            host_running: true,
        };
        rig.run(30);
        if link_options.conditioner.enabled {
            // Conditioning is active during the initial handshake and journal seeding too.
            // This setup time precedes host loss; the handoff bars below stay unchanged.
            rig.run(300);
        }
        rig.peers = rig
            .clients
            .iter()
            .map(|w| w.resource::<LocalPeer>().0.expect("accepted"))
            .collect();
        let old_host = rig
            .host
            .spawn((Replicated::default(), Health(999), NetOwner(PeerId::SERVER)))
            .id();
        for (i, peer) in rig.peers.iter().enumerate() {
            rig.host
                .spawn((Replicated::default(), Health(i as u32 + 10), NetOwner(*peer)));
        }
        rig.run(300);
        rig.old_host = *rig.host.get::<NetId>(old_host).expect("assigned");
        rig.ids = rig
            .host
            .resource::<NetEntities>()
            .iter()
            .map(|(id, _)| id)
            .collect();
        assert_eq!(rig.ids.len(), count + 1);
        assert_eq!(
            rig.host.resource::<NetLinkMigration>().journal_status().refused,
            0
        );
        assert!(
            rig.clients
                .iter()
                .any(|w| w.resource::<NetLinkMigration>().journal_status().promotable),
            "complete shadow warm"
        );
        rig
    }
    fn run(&mut self, ticks: usize) {
        for _ in 0..ticks {
            if self.host_running {
                step(&mut self.host);
            }
            for (i, client) in self.clients.iter_mut().enumerate() {
                if self.dead != Some(i) {
                    step(client);
                }
            }
        }
    }
    fn successor(&self, rank: usize) -> usize {
        let peer = self
            .host
            .resource::<NetLinkMigration>()
            .journal_status()
            .successors[rank]
            .peer;
        self.peers
            .iter()
            .position(|p| p.0 == peer)
            .expect("successor is a client")
    }
    fn stop_host(&mut self) {
        self.host.resource_mut::<NetLink>().stop();
        self.host_running = false;
    }
    fn winner(&self) -> Option<usize> {
        self.clients
            .iter()
            .enumerate()
            .position(|(i, w)| self.dead != Some(i) && w.resource::<NetLink>().role() == "server")
    }
    fn assert_promoted(&self) -> usize {
        let winner = self.winner().expect("successor became a server");
        let world = &self.clients[winner];
        assert_eq!(*world.resource::<NetMode>(), NetMode::ListenServer);
        assert_eq!(world.resource::<LocalPeer>().0, Some(self.peers[winner]));
        assert_eq!(
            world
                .resource::<NetEntities>()
                .iter()
                .map(|(id, _)| id)
                .collect::<Vec<_>>(),
            self.ids
        );
        let kept = world
            .resource::<NetEntities>()
            .entity(self.old_host)
            .expect("host entity kept");
        assert_eq!(world.get::<Health>(kept), Some(&Health(999)));
        assert_ne!(world.get::<NetOwner>(kept).expect("host seat").0, PeerId::SERVER);
        for (i, peer) in self.peers.iter().enumerate() {
            let (id, entity) = world
                .resource::<NetEntities>()
                .iter()
                .find(|(_, e)| world.get::<Health>(*e) == Some(&Health(i as u32 + 10)))
                .expect("each player's original entity survives");
            assert_eq!(world.get::<NetOwner>(entity).map(|o| o.0), Some(*peer));
            if i != winner && self.dead != Some(i) {
                assert!(
                    self.clients[i].resource::<NetLink>().is_connected(),
                    "player {i} resumed: {:?}",
                    self.clients[i].resource::<NetLinkMigration>()
                );
                assert_eq!(self.clients[i].resource::<LocalPeer>().0, Some(*peer));
                let entity = self.clients[i]
                    .resource::<NetEntities>()
                    .entity(id)
                    .expect("player entity replicated after resume");
                // NetOwner is authority-side intent; the client receives the local-ownership bit.
                assert!(
                    self.clients[i]
                        .get::<regia_net::NetOwnedLocally>(entity)
                        .is_some(),
                    "player {i} still controls its original entity"
                );
                assert_eq!(
                    self.clients[i]
                        .resource::<NetLink>()
                        .status()
                        .and_then(|s| s.remote_addr),
                    world.resource::<NetLink>().local_addr().map(|a| a.to_string()),
                    "player {i} must be connected to the successor, not the retained old host"
                );
                assert_eq!(
                    self.clients[i]
                        .resource::<NetEntities>()
                        .iter()
                        .map(|(id, _)| id)
                        .collect::<Vec<_>>(),
                    self.ids,
                    "player {i} has the promoted entity set"
                );
            }
        }
        assert!(
            world
                .resource::<NetEntities>()
                .iter()
                .all(|(_, e)| world.get::<NetRole>(e) == Some(&NetRole::Authority))
        );
        assert!(world.resource::<NetLinkMigration>().handoff_status().quorum);
        winner
    }
}

#[test]
fn a_netlink_successor_promotes_every_entity_with_the_same_ids_and_owners() {
    let mut rig = Rig::new(15);
    rig.stop_host();
    rig.run(280); // < 5 s, fixed virtual time: 16-player acceptance bar.
    rig.assert_promoted();
}
#[test]
fn the_second_netlink_successor_takes_over_with_the_first_dead() {
    let mut rig = Rig::new(7);
    let first = rig.successor(0);
    let second = rig.successor(1);
    rig.dead = Some(first);
    rig.clients[first].resource_mut::<NetLink>().stop();
    rig.stop_host();
    rig.run(470); // < 8 s in fixed virtual time.
    assert_eq!(rig.assert_promoted(), second);
}

#[test]
fn conditioned_sixteen_player_links_keep_the_five_second_handoff_bar() {
    for profile in ["home", "bad"] {
        for seed in [1, 17, 71] {
            eprintln!("16-player handoff: profile={profile}, seed={seed}");
            let mut conditioner = regia_net::ConditionerConfig::from_profile(profile).expect("known profile");
            conditioner.seed = seed;
            let mut rig = Rig::with_link_options(
                15,
                7100,
                LinkOptions {
                    conditioner,
                    ..options()
                },
            );
            rig.stop_host();
            rig.run(280);
            rig.assert_promoted();
        }
    }
}

#[test]
fn conditioned_sixteen_player_links_keep_the_eight_second_fallback_bar() {
    for profile in ["home", "bad"] {
        for seed in [1, 17, 71] {
            eprintln!("16-player fallback: profile={profile}, seed={seed}");
            let mut conditioner = regia_net::ConditionerConfig::from_profile(profile).expect("known profile");
            conditioner.seed = seed;
            let mut rig = Rig::with_link_options(
                15,
                7100,
                LinkOptions {
                    conditioner,
                    ..options()
                },
            );
            let first = rig.successor(0);
            let second = rig.successor(1);
            rig.dead = Some(first);
            rig.clients[first].resource_mut::<NetLink>().stop();
            rig.stop_host();
            rig.run(470);
            assert_eq!(rig.assert_promoted(), second);
        }
    }
}
#[test]
fn an_isolated_successor_disarms_when_its_healthy_host_returns() {
    let mut rig = Rig::new(5);
    let first = rig.successor(0);
    rig.gates[first].store(false, Ordering::Relaxed);
    rig.run(150); // 2.5 s; long enough to arm, short of the next successor.
    assert!(rig.winner().is_none());
    assert_eq!(
        rig.clients[first]
            .resource::<NetLinkMigration>()
            .handoff_status()
            .state,
        "armed"
    );
    rig.gates[first].store(true, Ordering::Relaxed);
    rig.run(60);
    assert!(rig.winner().is_none());
    assert_eq!(rig.host.resource::<NetLink>().role(), "server");
    assert_eq!(
        rig.clients[first]
            .resource::<NetLinkMigration>()
            .handoff_status()
            .state,
        "watching"
    );
    assert_eq!(
        rig.clients[first].resource::<LocalPeer>().0,
        Some(rig.peers[first])
    );
}
#[test]
fn an_isolated_original_host_returns_as_the_kept_player_seat() {
    let mut rig = Rig::with_host_port(5, 0);
    rig.host_gate.store(false, Ordering::Relaxed);
    rig.run(240);
    rig.assert_promoted();
    assert_eq!(*rig.host.resource::<NetMode>(), NetMode::Client);
    rig.host_gate.store(true, Ordering::Relaxed);
    rig.run(100);
    assert_eq!(rig.host.resource::<NetLink>().role(), "client");
    assert!(rig.host.resource::<NetLink>().is_connected());
    let winner = rig.winner().expect("winner");
    let e = rig.clients[winner]
        .resource::<NetEntities>()
        .entity(rig.old_host)
        .expect("old host entity");
    assert_eq!(
        rig.host.resource::<LocalPeer>().0,
        rig.clients[winner].get::<NetOwner>(e).map(|o| o.0)
    );
}
#[test]
fn large_ecs_changes_reseed_through_the_existing_full_state_path() {
    let mut rig = Rig::new(3);
    let e = rig
        .host
        .spawn((
            Replicated::default(),
            Health(7),
            Blob {
                bytes: vec![5; 32000],
            },
        ))
        .id();
    rig.run(300);
    let id = *rig.host.get::<NetId>(e).expect("id");
    rig.ids.push(id);
    assert!(
        rig.clients
            .iter()
            .any(|w| w.resource::<NetLinkMigration>().journal_status().promotable)
    );
    assert_eq!(
        rig.host.resource::<NetLinkMigration>().journal_status().refused,
        0
    );
    rig.stop_host();
    rig.run(280);
    let winner = rig.assert_promoted();
    let world = &rig.clients[winner];
    let e = world
        .resource::<NetEntities>()
        .entity(id)
        .expect("large entity promoted");
    assert_eq!(
        world.get::<Blob>(e).map(|b| b.bytes.as_slice()),
        Some(vec![5; 32000].as_slice())
    );
}

#[test]
fn follower_copies_ahead_of_the_promoted_tick_are_removed_and_new_state_replicates() {
    let mut rig = Rig::new(5);
    // A client may have received a spawn which the successor's journal has not received yet.
    for client in &mut rig.clients {
        let ghost = client.spawn((NetId(900000), NetRole::Proxy, Health(666))).id();
        client.resource_mut::<NetEntities>().insert(NetId(900000), ghost);
    }
    rig.stop_host();
    rig.run(280);
    let winner = rig.assert_promoted();
    for client in &rig.clients {
        assert!(
            client.resource::<NetEntities>().entity(NetId(900000)).is_none(),
            "a rolled-back spawn must not remain as a ghost"
        );
    }
    let e = rig.clients[winner]
        .resource::<NetEntities>()
        .entity(rig.old_host)
        .expect("entity");
    rig.clients[winner].entity_mut(e).insert(Health(888));
    rig.run(60);
    for client in &rig.clients {
        let e = client
            .resource::<NetEntities>()
            .entity(rig.old_host)
            .expect("entity");
        assert_eq!(
            client.get::<Health>(e),
            Some(&Health(888)),
            "the new authority replicates live updates"
        );
    }
}

#[test]
fn a_busy_successor_listen_port_falls_back_without_losing_its_player() {
    let mut rig = Rig::new(5);
    let first = rig.successor(0);
    let second = rig.successor(1);
    let _occupied = rig
        .net
        .bind(SocketAddr::from((
            [127, 0, 0, (first + 2) as u8],
            7200 + first as u16,
        )))
        .expect("reserve the first successor port");
    rig.stop_host();
    rig.run(470);
    assert_eq!(rig.assert_promoted(), second);
}

#[test]
fn a_promoted_host_returns_on_its_existing_peer_after_another_handoff() {
    let mut rig = Rig::new(5);
    rig.stop_host();
    rig.run(280);
    let first = rig.assert_promoted();
    rig.gates[first].store(false, Ordering::Relaxed);
    rig.run(240);
    assert_eq!(*rig.clients[first].resource::<NetMode>(), NetMode::Client);
    rig.gates[first].store(true, Ordering::Relaxed);
    rig.run(160);
    let second = rig.assert_promoted();
    assert_ne!(first, second);
    assert_eq!(
        rig.clients[first].resource::<LocalPeer>().0,
        Some(rig.peers[first])
    );
}

#[test]
fn an_ended_host_with_no_reachable_successor_ends_the_client_node() {
    let mut rig = Rig::new(5);
    let first = rig.successor(0);
    let second = rig.successor(1);
    let follower = (0..rig.clients.len())
        .find(|i| *i != first && *i != second)
        .expect("ordinary follower");
    rig.gates[first].store(false, Ordering::Relaxed);
    rig.gates[second].store(false, Ordering::Relaxed);
    rig.host.resource_mut::<NetLink>().close();
    rig.host_running = false;
    rig.run(430);
    let client = &mut rig.clients[follower];
    assert!(
        client.resource::<regia_net::runtime::NetNode>().closed.is_some(),
        "a terminal handoff failure closes the runtime node"
    );
    assert!(client.resource_mut::<NetLink>().take_events().iter().any(
        |e| matches!(e, regia_net::link::LinkEvent::Ended { reason } if reason == "host_migration_failed")
    ));
}

#[test]
fn netlink_migration_reserves_relay_routes_and_reuses_the_promoted_game_socket() {
    use regia_net::relay::{RelayConfig, RelayCore, RelayServer};
    let mut rig = Rig::new(5);
    let relay_addr: SocketAddr = ([192, 0, 2, 1], 7800).into();
    let mut relay = RelayServer::from_core(
        rig.net.bind(relay_addr).expect("relay"),
        (0..8)
            .map(|i| rig.net.bind(([192, 0, 2, 1], 40_000 + i).into()).expect("port"))
            .collect(),
        RelayCore::with_config(39, [45; 32], RelayConfig::default()),
    );
    for client in &mut rig.clients {
        let adapter = client.remove_resource::<NetLinkMigration>().expect("adapter");
        client.insert_resource(adapter.with_relay(relay_addr));
    }
    for step in 0..300 {
        relay.update(6_000 + step * 17);
        rig.run(1);
    }
    let ready = rig.host.resource::<NetLinkMigration>().handoff_status();
    assert_eq!(ready.successors.len(), 2);
    assert!(ready.successors.iter().all(|row| row.route == "relay"));
    let winner = rig.successor(0);
    let listening = rig.clients[winner]
        .resource::<NetLinkMigration>()
        .handoff_status();
    assert!(listening.granted);
    rig.stop_host();
    for step in 0..280 {
        relay.update(12_000 + step * 17);
        rig.run(1);
    }
    assert_eq!(rig.assert_promoted(), winner);
}

/// A follower whose own connection drops just as the host dies (a Wi-Fi blip across the host loss) reaches the
/// promoted successor once its connection returns: same `PeerId`, its original entity, the promoted entity set, and
/// the other players' handoff is not held up by it.
fn a_follower_dark_across_the_host_loss_rejoins_the_successor(dark_ticks: usize) {
    let mut rig = Rig::new(5);
    let first = rig.successor(0);
    let second = rig.successor(1);
    let follower = (0..rig.clients.len())
        .find(|i| *i != first && *i != second)
        .expect("ordinary follower");
    rig.gates[follower].store(false, Ordering::Relaxed);
    rig.stop_host();
    rig.run(dark_ticks);
    let winner = rig
        .winner()
        .expect("the others finish the handoff while the follower is dark");
    for (i, client) in rig.clients.iter().enumerate() {
        if i != follower && i != winner {
            assert!(
                client.resource::<NetLink>().is_connected(),
                "player {i} reached the successor without waiting for the dark follower"
            );
        }
    }
    rig.gates[follower].store(true, Ordering::Relaxed);
    // The follower's retained link to the stopped host still reads as connected until its timeout:
    // only a link whose remote is the successor's listen address counts as back.
    let successor = rig.clients[winner]
        .resource::<NetLink>()
        .local_addr()
        .map(|a| a.to_string());
    let mut back = None;
    for tick in 0..600 {
        rig.run(1);
        let client = &rig.clients[follower];
        let link = client.resource::<NetLink>();
        if link.is_connected()
            && link.status().and_then(|s| s.remote_addr) == successor
            && client.resource::<NetEntities>().iter().count() == rig.ids.len()
        {
            back = Some(tick);
            break;
        }
    }
    let back =
        back.expect("the dark follower reconnects to the successor within 10 s of its connection returning");
    eprintln!(
        "follower dark {dark_ticks} ticks across the host loss: back {back} ticks after its connection returned"
    );
    rig.run(60);
    assert_eq!(rig.assert_promoted(), winner);
}

#[test]
fn a_follower_dark_for_two_seconds_across_the_host_loss_rejoins_the_successor() {
    a_follower_dark_across_the_host_loss_rejoins_the_successor(120);
}

#[test]
fn a_follower_dark_for_five_seconds_across_the_host_loss_rejoins_the_successor() {
    a_follower_dark_across_the_host_loss_rejoins_the_successor(300);
}

#[test]
fn an_old_listen_match_runs_the_next_real_tick_after_arming() {
    let mut rig = Rig::with_link_options(
        4,
        7000,
        LinkOptions {
            clock: LinkClock::Manual {
                start_ms: 180_000,
                step_us: 16_667,
            },
            ..options()
        },
    );
    let first = rig.successor(0);
    rig.stop_host();
    let mut shadow_tick = None;
    let mut committed = None;
    for frame in 1..=119 {
        if rig.winner().is_none() {
            shadow_tick = rig.clients[first]
                .resource::<NetLinkMigration>()
                .journal_status()
                .tick;
        }
        rig.run(1);
        if committed.is_none()
            && let Some(winner) = rig.winner()
        {
            assert_eq!(winner, first);
            committed = Some(frame);
            let after = rig.clients[first]
                .resource::<NetLinkMigration>()
                .journal_status()
                .tick;
            assert_eq!(
                after,
                shadow_tick.map(|t| t + 1),
                "arming must not simulate empty ticks"
            );
        }
    }
    let frame = committed.expect("committed in less than two simulated seconds");
    assert_eq!(rig.assert_promoted(), first);
    let now = rig.clients[first]
        .resource::<NetLinkMigration>()
        .journal_status()
        .tick;
    assert_eq!(now, shadow_tick.map(|t| t + 120 - frame));
}

/// A match with a password keeps it on its new host: a stranger without the password is refused, and
/// every held player comes back.
#[test]
fn a_promoted_host_keeps_the_password() {
    use regia_net::link::LinkEvent;

    let password = |password: Option<&str>| LinkOptions {
        password: password.map(str::to_owned),
        ..options()
    };
    let mut rig = Rig::with_link_options(5, 7100, password(Some("hunter2")));
    rig.stop_host();
    rig.run(280);
    let winner = rig.assert_promoted();
    let server = rig.clients[winner]
        .resource::<NetLink>()
        .local_addr()
        .expect("serving");
    for (i, (given, admitted)) in [(None, false), (Some("wrong"), false), (Some("hunter2"), true)]
        .into_iter()
        .enumerate()
    {
        let ip = SocketAddr::from(([127, 0, 1, i as u8 + 1], 0));
        let mut late = world(
            &rig.net,
            NetMode::Client,
            SocketAddr::new(ip.ip(), 7300),
            Arc::new(AtomicBool::new(true)),
        );
        late.resource_mut::<NetLink>()
            .connect::<Game>(
                Box::new(rig.net.bind(ip).expect("bind")),
                server,
                &password(given),
            )
            .expect("connect");
        let mut ended = None;
        for _ in 0..120 {
            step(&mut late);
            rig.run(1);
            for event in late.resource_mut::<NetLink>().take_events() {
                if let LinkEvent::Ended { reason } = event {
                    ended = Some(reason);
                }
            }
        }
        assert_eq!(late.resource::<NetLink>().is_connected(), admitted, "{given:?}");
        if !admitted {
            assert_eq!(ended.as_deref(), Some("bad_password"), "{given:?}");
        }
    }
}
