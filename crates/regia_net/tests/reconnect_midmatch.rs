// SPDX-License-Identifier: MPL-2.0
//! Mid-match reconnect for client-server replication games over `NetLink` (spec 120 § 10.3,
//! ADR-16171): a player whose connection drops gets back into the same match, the same seat and
//! team, with correct state, and the other players see nothing but the dropped player's pawns
//! frozen.
//!
//! Three apps on the in-memory network with manual clocks (no wall clock, no sleeps): a server,
//! the player who drops (A) and an observer (B). The server gives every joining peer a team and
//! pawns, and keeps changing the match while A is away, so only a correct catch-up puts A's world
//! back in line. "Correct" is a hash over every replicated entity's id and values, compared
//! between the server and each client.
//!
//! Rows of the matrix:
//! - a blip shorter than the timeout: the link resumes on its own socket, no rejoin;
//! - a drop past the timeout: the link reconnects by itself with the resume ticket;
//! - a drop of 90 s on a server whose grace covers it;
//! - a client process restart: a fresh process presents the ticket the old one saved, before and
//!   after the server's timeout;
//! - a spent, replayed or garbage ticket is refused cleanly: a fresh join, the seat holder keeps
//!   its seat;
//! - a drop while the server replicates 200 changing entities (the heavy variant is `#[ignore]`).

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use regia_app::App;
use regia_ecs::prelude::{Component, bevy_ecs};
use regia_ecs::prelude::{Entity, With, World};
use regia_net::bridge::NetFrame;
use regia_net::link::{LinkClock, LinkEvent, LinkOptions, NetLink, NetLinkPlugin};
use regia_net::reconnect::ReconnectPolicy;
use regia_net::replication::register_replicated;
use regia_net::runtime::NetNode;
use regia_net::socket::{DatagramSocket, LoopbackNet, LoopbackSocket};
use regia_net::{
    NetGame, NetId, NetInterrupted, NetMode, NetOwner, NetPlugin, PeerId, Replicate, ReplicateOptions,
    Replicated, TransformReplication,
};

/// Health the server keeps changing while a player is away.
#[derive(Component, Clone, Debug, PartialEq, Replicate)]
struct Hp(u32);

/// The seat's team, set once at the join.
#[derive(Component, Clone, Debug, PartialEq, Replicate)]
struct Team(u8);

#[derive(Debug)]
struct MidmatchGame;

impl NetGame for MidmatchGame {
    type Message = NetFrame;
    type Input = u8;
    type JoinData = ();
    const GAME_ID: &'static str = "regia.test.reconnect_midmatch";
    const PROTOCOL_VERSION: u32 = 1;
}

/// A socket whose path can be cut both ways (100 % two-way loss).
struct GateSocket {
    socket: LoopbackSocket,
    down: Arc<AtomicBool>,
}

impl DatagramSocket for GateSocket {
    fn send_to(&mut self, bytes: &[u8], dest: SocketAddr) -> io::Result<()> {
        if self.down.load(Ordering::Relaxed) {
            return Ok(());
        }
        self.socket.send_to(bytes, dest)
    }

    fn recv_from(&mut self, buf: &mut [u8]) -> io::Result<Option<(usize, SocketAddr)>> {
        loop {
            let got = self.socket.recv_from(buf)?;
            if got.is_none() || !self.down.load(Ordering::Relaxed) {
                return Ok(got);
            }
        }
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.socket.local_addr()
    }
}

const STEP_US: u64 = 16_667;
const FRAMES_PER_S: u64 = 60;
/// Pawns per joining peer.
const PAWNS: usize = 3;
/// Simulated time a rejoined client may take to match the server's state, in frames (2 s).
const PLAYABLE_WITHIN_FRAMES: u64 = 2 * FRAMES_PER_S;

fn addr(port: u16) -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], port))
}

fn options() -> LinkOptions {
    LinkOptions {
        clock: LinkClock::Manual {
            start_ms: 0,
            step_us: STEP_US,
        },
        ..LinkOptions::default()
    }
}

/// Server and client options whose grace and reconnect window cover a 90 s drop.
fn long_grace_options() -> LinkOptions {
    LinkOptions {
        resume_grace_ms: 120_000,
        reconnect: ReconnectPolicy {
            window_ms: 120_000,
            ..ReconnectPolicy::default()
        },
        ..options()
    }
}

fn app(mode: NetMode) -> App {
    let mut app = App::new();
    regia_app::enable_fixed_step(&mut app, 60.0);
    app.add_plugins((NetPlugin { mode }, NetLinkPlugin));
    NetPlugin::replicate_interrupted_marker(&mut app);
    register_replicated::<Hp>(app.world_mut(), ReplicateOptions::default());
    register_replicated::<Team>(app.world_mut(), ReplicateOptions::default());
    app
}

fn rep() -> Replicated {
    Replicated {
        transform: TransformReplication::None,
        ..Replicated::default()
    }
}

fn owned(world: &mut World, peer: PeerId) -> Vec<Entity> {
    let mut q = world.query::<(Entity, &NetOwner)>();
    let mut v: Vec<Entity> = q
        .iter(world)
        .filter(|(_, o)| o.0 == peer)
        .map(|(e, _)| e)
        .collect();
    v.sort();
    v
}

fn net_ids(world: &mut World, entities: &[Entity]) -> Vec<NetId> {
    entities
        .iter()
        .filter_map(|e| world.get::<NetId>(*e).copied())
        .collect()
}

/// A hash over every replicated entity's id, health and team, in id order: equal on the server
/// and a client exactly when the client's world matches the server's.
fn state_hash(world: &mut World) -> (u64, usize) {
    let mut q = world.query::<(&NetId, &Hp, Option<&Team>)>();
    let mut rows: Vec<(String, u32, Option<u8>)> = q
        .iter(world)
        .map(|(id, hp, team)| (format!("{id:?}"), hp.0, team.map(|t| t.0)))
        .collect();
    rows.sort();
    let mut h = DefaultHasher::new();
    rows.hash(&mut h);
    (h.finish(), rows.len())
}

fn interrupted_copies(world: &mut World, ids: &[NetId]) -> usize {
    let mut q = world.query::<(&NetId, Option<&NetInterrupted>)>();
    q.iter(world)
        .filter(|(id, i)| ids.contains(id) && i.is_some())
        .count()
}

fn marked_interrupted(world: &mut World) -> usize {
    world
        .query_filtered::<(), With<NetInterrupted>>()
        .iter(world)
        .count()
}

fn team_of(world: &mut World, ids: &[NetId]) -> Vec<u8> {
    let mut q = world.query::<(&NetId, &Team)>();
    let mut v: Vec<(String, u8)> = q
        .iter(world)
        .filter(|(id, _)| ids.contains(id))
        .map(|(id, t)| (format!("{id:?}"), t.0))
        .collect();
    v.sort();
    v.into_iter().map(|(_, t)| t).collect()
}

struct Rig {
    net: LoopbackNet,
    port: u16,
    server: App,
    a: App,
    b: App,
    down: Arc<AtomicBool>,
    server_events: Vec<LinkEvent>,
    a_events: Vec<LinkEvent>,
    b_events: Vec<LinkEvent>,
    /// Extra replicated entities the server changes every frame (the replication load).
    load: Vec<Entity>,
    /// Whether the load entities change this frame.
    churn: bool,
    next_team: u8,
    frame: u64,
}

impl Rig {
    fn new(port: u16, opts: &LinkOptions, load: usize) -> Self {
        let net = LoopbackNet::new();
        let mut server = app(NetMode::DedicatedServer);
        server
            .world_mut()
            .resource_mut::<NetLink>()
            .host::<MidmatchGame>(Box::new(net.bind(addr(port)).expect("bind")), opts)
            .expect("host");
        let load = (0..load)
            .map(|i| server.world_mut().spawn((rep(), Hp(i as u32))).id())
            .collect();
        let down = Arc::new(AtomicBool::new(false));
        let mut a = app(NetMode::Client);
        a.world_mut()
            .resource_mut::<NetLink>()
            .connect::<MidmatchGame>(
                Box::new(GateSocket {
                    socket: net.bind(addr(0)).expect("bind"),
                    down: down.clone(),
                }),
                addr(port),
                opts,
            )
            .expect("connect a");
        let mut rig = Self {
            net,
            port,
            server,
            a,
            b: app(NetMode::Client),
            down,
            server_events: Vec::new(),
            a_events: Vec::new(),
            b_events: Vec::new(),
            load,
            churn: true,
            next_team: 0,
            frame: 0,
        };
        // A joins first, so it gets team 0 and B team 1.
        rig.run(FRAMES_PER_S);
        let socket = rig.net.bind(addr(0)).expect("bind");
        rig.b
            .world_mut()
            .resource_mut::<NetLink>()
            .connect::<MidmatchGame>(Box::new(socket), addr(port), opts)
            .expect("connect b");
        rig.run(3 * FRAMES_PER_S);
        assert!(rig.a.world().resource::<NetLink>().is_connected());
        assert!(rig.b.world().resource::<NetLink>().is_connected());
        rig
    }

    /// The game's server side: a join gets the next team and pawns, a leave despawns them, and
    /// the load entities change every frame.
    fn server_step(&mut self) {
        self.frame += 1;
        let frame = self.frame as u32;
        let churn = if self.churn { self.load.clone() } else { Vec::new() };
        for e in churn {
            if let Some(mut hp) = self.server.world_mut().get_mut::<Hp>(e) {
                hp.0 = hp.0.wrapping_add(frame);
            }
        }
        self.server.update();
        let events = self.server.world_mut().resource_mut::<NetLink>().take_events();
        for e in &events {
            match e {
                LinkEvent::Joined { peer, .. } => {
                    let team = self.next_team;
                    self.next_team = self.next_team.wrapping_add(1);
                    for _ in 0..PAWNS {
                        self.server
                            .world_mut()
                            .spawn((rep(), NetOwner(*peer), Hp(100), Team(team)));
                    }
                }
                LinkEvent::Left { peer, .. } => {
                    for e in owned(self.server.world_mut(), *peer) {
                        self.server.world_mut().despawn(e);
                    }
                }
                _ => {}
            }
        }
        self.server_events.extend(events);
    }

    fn step(&mut self) {
        self.server_step();
        self.a.update();
        let a = self.a.world_mut().resource_mut::<NetLink>().take_events();
        self.a_events.extend(a);
        self.b.update();
        let b = self.b.world_mut().resource_mut::<NetLink>().take_events();
        self.b_events.extend(b);
    }

    fn run(&mut self, frames: u64) {
        for _ in 0..frames {
            self.step();
        }
    }

    /// Runs until A's world matches the server's (and B's does too); returns the frames it took.
    fn run_until_a_matches(&mut self, limit: u64) -> Option<u64> {
        for frame in 1..=limit {
            self.step();
            let server = state_hash(self.server.world_mut());
            // The interrupted marker is not in the hash: playable also means the server has
            // cleared it and B's proxies of A's pawns show it gone.
            if self.a.world().resource::<NetLink>().is_connected()
                && state_hash(self.a.world_mut()) == server
                && state_hash(self.b.world_mut()) == server
                && marked_interrupted(self.server.world_mut()) == 0
                && marked_interrupted(self.b.world_mut()) == 0
            {
                return Some(frame);
            }
        }
        None
    }

    fn peer_of(app: &App) -> Option<PeerId> {
        app.world().resource::<regia_net::LocalPeer>().0
    }

    fn a_peer(&self) -> PeerId {
        Self::peer_of(&self.a).expect("a has a peer id")
    }

    /// The server changes the match while A is away: A's pawns are hurt and one more load entity
    /// appears (a catch-up must carry both).
    fn change_match_for(&mut self, peer: PeerId) {
        for e in owned(self.server.world_mut(), peer) {
            if let Some(mut hp) = self.server.world_mut().get_mut::<Hp>(e) {
                hp.0 = 41;
            }
        }
        let e = self.server.world_mut().spawn((rep(), Hp(9_999))).id();
        self.load.push(e);
    }

    /// A's process dies without a goodbye (the path is cut first, so nothing it sends while it is
    /// torn down arrives), and a fresh process connects from a new address with `ticket`.
    fn restart_a_with(&mut self, ticket: [u8; 16], opts: &LinkOptions) {
        self.down.store(true, Ordering::Relaxed);
        let mut fresh = app(NetMode::Client);
        let socket = self.net.bind(addr(0)).expect("bind");
        fresh
            .world_mut()
            .resource_mut::<NetLink>()
            .connect_resuming::<MidmatchGame>(Box::new(socket), addr(self.port), opts, ticket)
            .expect("connect with the saved ticket");
        let old = std::mem::replace(&mut self.a, fresh);
        drop(old);
        self.a_events.clear();
    }

    fn count(events: &[LinkEvent], f: impl Fn(&LinkEvent) -> bool) -> usize {
        events.iter().filter(|e| f(e)).count()
    }

    /// B was never disturbed: connected throughout, no outage of its own and no end.
    fn assert_b_unaffected(&mut self, from: usize) {
        let events = &self.b_events[from..];
        assert!(
            self.b.world().resource::<NetLink>().is_connected(),
            "b stays connected"
        );
        assert_eq!(
            Self::count(events, |e| matches!(
                e,
                LinkEvent::PeerInterrupted { .. }
                    | LinkEvent::Reconnecting { .. }
                    | LinkEvent::ReconnectFailed { .. }
                    | LinkEvent::Ended { .. }
            )),
            0,
            "b saw no outage of its own: {events:?}"
        );
        let b_peer = Self::peer_of(&self.b).expect("b peer");
        assert_eq!(
            owned(self.server.world_mut(), b_peer).len(),
            PAWNS,
            "b keeps its pawns"
        );
    }
}

/// What every successful rejoin must show: the same `PeerId`, every pawn still A's with its team,
/// no leave or second join for A, B undisturbed, and A's world equal to the server's within
/// [`PLAYABLE_WITHIN_FRAMES`]. Returns the frames to playable.
fn assert_rejoined(rig: &mut Rig, peer: PeerId, pawns: &[Entity], team: &[u8], b_from: usize) -> u64 {
    assert_rejoined_within(rig, peer, pawns, team, b_from, PLAYABLE_WITHIN_FRAMES)
}

fn assert_rejoined_within(
    rig: &mut Rig,
    peer: PeerId,
    pawns: &[Entity],
    team: &[u8],
    b_from: usize,
    limit: u64,
) -> u64 {
    let frames = rig.run_until_a_matches(limit).unwrap_or_else(|| {
        panic!(
            "a's world never matched the server's; a events {:?}",
            rig.a_events
        )
    });
    assert_eq!(rig.a_peer(), peer, "a keeps its PeerId");
    assert_eq!(
        owned(rig.server.world_mut(), peer),
        pawns,
        "every pawn is still a's"
    );
    let ids = net_ids(rig.server.world_mut(), pawns);
    assert_eq!(
        team_of(rig.a.world_mut(), &ids),
        team,
        "a's pawns keep their team on a"
    );
    assert_eq!(team_of(rig.server.world_mut(), &ids), team);
    assert_eq!(
        interrupted_copies(rig.b.world_mut(), &ids),
        0,
        "b sees a's pawns live again"
    );
    assert_eq!(
        Rig::count(
            &rig.server_events,
            |e| matches!(e, LinkEvent::Left { peer: p, .. } if *p == peer)
        ),
        0,
        "a never left: {:?}",
        rig.server_events
    );
    assert_eq!(
        Rig::count(&rig.server_events, |e| matches!(e, LinkEvent::Joined { .. })),
        2,
        "a and b joined once each: {:?}",
        rig.server_events
    );
    let peers = rig.server.world().resource::<NetNode>().peers();
    assert_eq!(peers.len(), 2, "no second id for a: {peers:?}");
    rig.assert_b_unaffected(b_from);
    frames
}

/// The seat A holds before an outage: its id, pawns and their team.
fn seat(rig: &mut Rig) -> (PeerId, Vec<Entity>, Vec<u8>) {
    let peer = rig.a_peer();
    let pawns = owned(rig.server.world_mut(), peer);
    assert_eq!(pawns.len(), PAWNS);
    let ids = net_ids(rig.server.world_mut(), &pawns);
    let team = team_of(rig.server.world_mut(), &ids);
    assert_eq!(team, vec![0; PAWNS], "a joined first and plays for team 0");
    assert_eq!(team_of(rig.a.world_mut(), &ids), team);
    (peer, pawns, team)
}

/// Row 1: a 5 s blip (shorter than the 20 s timeout) on A's own socket. The link carries on: no
/// reconnect, no resume, no full-state rejoin; the server's changes during the blip arrive.
#[test]
fn a_blip_under_the_timeout_resumes_the_link_without_a_rejoin() {
    let mut rig = Rig::new(7301, &options(), 0);
    let (peer, pawns, team) = seat(&mut rig);
    let b_from = rig.b_events.len();
    rig.down.store(true, Ordering::Relaxed);
    rig.run(5 * FRAMES_PER_S / 2);
    rig.change_match_for(peer);
    rig.run(5 * FRAMES_PER_S - 5 * FRAMES_PER_S / 2);
    rig.down.store(false, Ordering::Relaxed);
    let frames = assert_rejoined(&mut rig, peer, &pawns, &team, b_from);
    assert_eq!(
        Rig::count(&rig.a_events, |e| matches!(
            e,
            LinkEvent::Reconnecting { .. } | LinkEvent::Ended { .. } | LinkEvent::Connected { .. }
        )) - 1,
        0,
        "only the first connect; no reconnect: {:?}",
        rig.a_events
    );
    assert_eq!(
        Rig::count(&rig.server_events, |e| matches!(
            e,
            LinkEvent::Resumed { .. } | LinkEvent::Dormant { .. }
        )),
        0,
        "the server never saw a resume: {:?}",
        rig.server_events
    );
    println!("blip 5 s: playable {frames} frames after the path came back");
}

/// Row 2: a 45 s drop (past the timeout): the server holds A dormant, A's link reconnects by
/// itself with the resume ticket once the path is back, and the server's changes arrive.
#[test]
fn a_drop_past_the_timeout_rejoins_with_the_ticket() {
    drop_then_back(7302, 45, &options());
}

/// Row 2, long end: a 90 s drop on a server whose grace (and a client whose reconnect window)
/// covers it. With the defaults (20 s timeout + 60 s grace) the seat is held 80 s.
#[test]
fn a_ninety_second_drop_rejoins_when_the_grace_covers_it() {
    drop_then_back(7303, 90, &long_grace_options());
}

fn drop_then_back(port: u16, outage_s: u64, opts: &LinkOptions) {
    let mut rig = Rig::new(port, opts, 0);
    let (peer, pawns, team) = seat(&mut rig);
    let b_from = rig.b_events.len();
    let ids = net_ids(rig.server.world_mut(), &pawns);
    rig.down.store(true, Ordering::Relaxed);
    rig.run(outage_s * FRAMES_PER_S / 2);
    assert_eq!(
        interrupted_copies(rig.b.world_mut(), &ids),
        PAWNS,
        "b sees a's pawns frozen"
    );
    rig.change_match_for(peer);
    rig.run(outage_s * FRAMES_PER_S - outage_s * FRAMES_PER_S / 2);
    assert!(
        rig.a.world().resource::<NetLink>().is_reconnecting(),
        "a keeps trying"
    );
    rig.down.store(false, Ordering::Relaxed);
    // The next attempt is at most 8 s away (the backoff's cap); then the catch-up.
    let mut waited = 0;
    while !rig.a.world().resource::<NetLink>().is_connected() && waited < 10 * FRAMES_PER_S {
        rig.step();
        waited += 1;
    }
    let frames = assert_rejoined(&mut rig, peer, &pawns, &team, b_from);
    assert_eq!(
        Rig::count(&rig.a_events, |e| matches!(e, LinkEvent::PeerRestored { .. })),
        1,
        "{:?}",
        rig.a_events
    );
    assert_eq!(
        Rig::count(
            &rig.server_events,
            |e| matches!(e, LinkEvent::Resumed { peer: p, .. } if *p == peer)
        ),
        1,
        "{:?}",
        rig.server_events
    );
    println!(
        "drop {outage_s} s: reconnected {waited} frames after the path came back, playable {frames} frames later"
    );
}

/// Row 3: the client process dies and a fresh process comes back with the ticket the old one
/// saved, both before the server's timeout (the old connection is still live: a takeover) and
/// after it (the peer is dormant).
#[test]
fn a_restarted_process_rejoins_with_the_saved_ticket() {
    for (port, away_s) in [(7304u16, 4u64), (7305, 35)] {
        let mut rig = Rig::new(port, &options(), 0);
        let (peer, pawns, team) = seat(&mut rig);
        let b_from = rig.b_events.len();
        let saved = rig
            .a
            .world()
            .resource::<NetLink>()
            .resume_ticket()
            .expect("a holds a ticket");
        // The process is gone for `away_s` (the path stays cut), then a new one starts.
        rig.down.store(true, Ordering::Relaxed);
        rig.run(away_s * FRAMES_PER_S);
        rig.change_match_for(peer);
        rig.restart_a_with(saved, &options());
        let frames = assert_rejoined(&mut rig, peer, &pawns, &team, b_from);
        assert_eq!(
            Rig::count(
                &rig.a_events,
                |e| matches!(e, LinkEvent::Connected { peer: p, .. } if *p == peer)
            ),
            1,
            "the fresh process is told it holds the old seat: {:?}",
            rig.a_events
        );
        // The accept rotated the ticket: the game saves the new one.
        let rotated = rig
            .a
            .world()
            .resource::<NetLink>()
            .resume_ticket()
            .expect("a new ticket");
        assert_ne!(rotated, saved, "every accept rotates the ticket");
        println!("restart after {away_s} s: playable {frames} frames after the new process started");
    }
}

/// Row 3, security: a ticket is single-use and bound to its seat. After the seat's holder came
/// back with it, a replay of the same ticket, and a garbage ticket, each join as a new peer; the
/// holder keeps its `PeerId`, pawns and connection.
#[test]
fn a_spent_or_garbage_ticket_is_refused_cleanly() {
    let mut rig = Rig::new(7306, &options(), 0);
    let (peer, pawns, team) = seat(&mut rig);
    let b_from = rig.b_events.len();
    let saved = rig
        .a
        .world()
        .resource::<NetLink>()
        .resume_ticket()
        .expect("a ticket");
    rig.run(FRAMES_PER_S);
    rig.restart_a_with(saved, &options());
    assert_rejoined(&mut rig, peer, &pawns, &team, b_from);
    // Long enough for the confirmation that spends the presented ticket.
    rig.run(2 * FRAMES_PER_S);

    for (i, ticket) in [saved, [0u8; 16], [0xA5; 16]].into_iter().enumerate() {
        let mut thief = app(NetMode::Client);
        let socket = rig.net.bind(addr(0)).expect("bind");
        thief
            .world_mut()
            .resource_mut::<NetLink>()
            .connect_resuming::<MidmatchGame>(Box::new(socket), addr(rig.port), &options(), ticket)
            .expect("connect");
        for _ in 0..3 * FRAMES_PER_S {
            rig.step();
            thief.update();
        }
        let got = Rig::peer_of(&thief).expect("the join itself succeeds");
        assert_ne!(got, peer, "ticket {i}: the seat is not taken");
        assert!(
            thief.world().resource::<NetLink>().is_connected(),
            "ticket {i}: a fresh join"
        );
        assert!(
            rig.a.world().resource::<NetLink>().is_connected(),
            "ticket {i}: the holder stays"
        );
        assert_eq!(rig.a_peer(), peer);
        assert_eq!(
            owned(rig.server.world_mut(), peer),
            pawns,
            "ticket {i}: the holder keeps its pawns"
        );
        assert_eq!(
            Rig::count(
                &rig.server_events,
                |e| matches!(e, LinkEvent::Resumed { peer: p, .. } if *p == peer)
            ),
            1,
            "ticket {i}: only the holder's own resume: {:?}",
            rig.server_events
        );
        let left = Rig::count(
            &rig.server_events,
            |e| matches!(e, LinkEvent::Left { peer: p, .. } if *p == peer),
        );
        assert_eq!(left, 0, "ticket {i}");
        drop(thief);
    }
}

/// Row 5: a 30 s drop while the server replicates 200 entities that change every frame (the
/// replication load of a large army). A catches up to the same hash within the playable bound and
/// B stays in line the whole time.
#[test]
fn a_drop_under_replication_load_rejoins_with_correct_state() {
    load_row(7307, 200, 30);
}

/// Row 5, heavy: 2000 changing entities and a 45 s drop; prints the server's worst update time
/// around the rejoin (wall clock, reported, not asserted).
///
/// `cargo test -p regia_net --release --test reconnect_midmatch -- --ignored --nocapture`
#[test]
#[ignore = "heavy: 2000 replicated entities; run by hand, see the doc comment"]
fn heavy_a_drop_under_army_scale_load_rejoins_with_correct_state() {
    load_row(7308, 2000, 45);
}

fn load_row(port: u16, entities: usize, outage_s: u64) {
    let mut rig = Rig::new(port, &options(), entities);
    let (peer, pawns, team) = seat(&mut rig);
    let b_from = rig.b_events.len();
    rig.churn = false;
    rig.run(FRAMES_PER_S);
    assert_eq!(
        state_hash(rig.b.world_mut()),
        state_hash(rig.server.world_mut()),
        "b is in line before the drop"
    );
    rig.churn = true;
    rig.down.store(true, Ordering::Relaxed);
    rig.run(outage_s * FRAMES_PER_S / 2);
    rig.change_match_for(peer);
    rig.run(outage_s * FRAMES_PER_S - outage_s * FRAMES_PER_S / 2);
    rig.down.store(false, Ordering::Relaxed);
    let mut worst = std::time::Duration::ZERO;
    let mut waited = 0;
    while !rig.a.world().resource::<NetLink>().is_connected() && waited < 10 * FRAMES_PER_S {
        let t = std::time::Instant::now();
        rig.server_step();
        worst = worst.max(t.elapsed());
        rig.a.update();
        let a = rig.a.world_mut().resource_mut::<NetLink>().take_events();
        rig.a_events.extend(a);
        rig.b.update();
        let b = rig.b.world_mut().resource_mut::<NetLink>().take_events();
        rig.b_events.extend(b);
        waited += 1;
    }
    // The load keeps changing through the accept and the first second of the catch-up; a hash
    // compare needs a still world, so it stops after that and the frames to playable count on.
    let mut under_load = 0;
    while under_load < FRAMES_PER_S {
        let t = std::time::Instant::now();
        rig.server_step();
        worst = worst.max(t.elapsed());
        rig.a.update();
        let a = rig.a.world_mut().resource_mut::<NetLink>().take_events();
        rig.a_events.extend(a);
        rig.b.update();
        let b = rig.b.world_mut().resource_mut::<NetLink>().take_events();
        rig.b_events.extend(b);
        under_load += 1;
    }
    rig.churn = false;
    // The full state of every entity is one burst; at army scale it spans several frames of the
    // server's send budget.
    let limit = PLAYABLE_WITHIN_FRAMES * (1 + entities as u64 / 500);
    let frames = under_load + assert_rejoined_within(&mut rig, peer, &pawns, &team, b_from, limit);
    let (_, rows) = state_hash(rig.server.world_mut());
    assert!(rows > entities, "the load replicates: {rows} rows");
    println!(
        "load {entities} entities, drop {outage_s} s: reconnected after {waited} frames, playable {frames} frames later, \
         worst server update while reconnecting {worst:?} (wall clock, informational)"
    );
}
