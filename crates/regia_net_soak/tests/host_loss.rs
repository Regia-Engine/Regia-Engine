// SPDX-License-Identifier: MPL-2.0
//! The transport, journal and command ledger on four separate client clocks. The stopped
//! server's states are retained only by the test oracle. No simulation runs on the followers.

use std::net::SocketAddr;

use regia_net::handoff::pump::{ClientMigrationPump, Routed};
use regia_net::handoff::reliable::{DeliveryShadow, ReliableClient, ReliableHost, is_reliable_payload};
use regia_net::handoff::{
    ConfirmedTicks, HandoffAction, HandoffClient, HandoffHost, HandoffStandby, HostLink, is_handoff_payload,
};
use regia_net::migration::{JournalHost, JournalSuccessor, ShadowWorld, WorldDigest, is_journal_payload};
use regia_net::{
    Channel, ClientConfig, ClientEvent, DatagramSocket, LoopbackNet, NetClient, NetGame, NetServer, PeerId,
    ServerConfig, ServerEvent,
};
use regia_net_soak::impair::{ImpairedNet, LinkSpec};
use regia_net_soak::profiles::Profile;

const HOST: ([u8; 4], u16) = ([10, 0, 0, 1], 7000);
const FRAME: u64 = 20;
const STOP: u64 = 66_000;
const STATE: u8 = 1;
const CONFIRM: u8 = 2;

struct Game;

impl NetGame for Game {
    type Input = u8;
    type JoinData = u64;
    type Message = Vec<u8>;
    const GAME_ID: &'static str = "test.listen-continuity";
    const PROTOCOL_VERSION: u32 = 1;
}

type Server<S> = NetServer<Game, S>;
type Connection<S> = NetClient<Game, S>;
type Shadow = JournalSuccessor<DeliveryShadow<Units>>;

/// One unit per player including the original host. A press changes its owner's motion.
/// The canonical state fits in a digest, so the comparison checks every byte.
#[derive(Debug, Default, PartialEq, Eq, Clone)]
struct Units {
    tick: u64,
    position: [u32; 5],
    presses: [u8; 4],
}

impl ShadowWorld for Units {
    fn digest(&self) -> WorldDigest {
        let mut state = [0; 32];
        state[..8].copy_from_slice(&self.tick.to_le_bytes());
        for (dest, p) in state[8..28].as_chunks_mut::<4>().0.iter_mut().zip(self.position) {
            *dest = p.to_le_bytes();
        }
        state[28..].copy_from_slice(&self.presses);
        state
    }

    fn load_full(&mut self, tick: u64, bytes: &[u8]) -> Result<(), String> {
        self.tick = tick;
        for (dest, p) in self.position.iter_mut().zip(bytes[8..28].as_chunks::<4>().0) {
            *dest = u32::from_le_bytes(*p);
        }
        self.presses.copy_from_slice(&bytes[28..]);
        assert_eq!(self.digest(), bytes);
        Ok(())
    }

    fn apply(&mut self, tick: u64, inputs: &[u8], _: &[u8]) -> Result<(), String> {
        assert_eq!(tick, self.tick + 1, "no skipped or repeated tick");
        self.tick = tick;
        let (actions, tail) = inputs.as_chunks::<2>();
        assert!(tail.is_empty());
        for &[peer, number] in actions {
            let count = &mut self.presses[usize::from(peer) - 1];
            assert_eq!(number, *count + 1, "skipped or duplicate press for {peer}");
            *count = number;
        }
        self.position[0] += 7;
        for (p, n) in self.position[1..].iter_mut().zip(self.presses) {
            *p += 1 + u32::from(n);
        }
        Ok(())
    }
}

fn step<S: DatagramSocket>(server: &mut Server<S>, game: &mut Units, commands: &mut ReliableHost) -> Vec<u8> {
    let mut inputs = Vec::new();
    while let Some((peer, press)) = commands.poll_message() {
        inputs.extend_from_slice(&[peer.0 as u8, press[0]]);
    }
    server.advance_tick(|tick, _| game.apply(tick, &inputs, &[]).expect("game step"));
    let state = [vec![STATE], game.digest().to_vec()].concat();
    assert_eq!(
        server.broadcast(Channel::Unreliable, &state).expect("broadcast"),
        0
    );
    inputs
}

struct Player<S: DatagramSocket> {
    peer: Option<PeerId>,
    conn: Connection<S>,
    spare: Option<HandoffStandby<Game, S>>,
    handoff: HandoffClient,
    commands: ReliableClient,
    pump: ClientMigrationPump,
    shadow: Option<Shadow>,
    seen: Units,
    resumed: bool,
    received_new_state: bool,
}

impl<S: DatagramSocket> Player<S> {
    fn new(socket: &mut impl FnMut(u8, u16) -> S, index: u8, policy: ServerConfig) -> Self {
        let link = socket(index, 8000);
        let config = ClientConfig {
            name: format!("p{index}"),
            ..Default::default()
        };
        Self {
            peer: None,
            conn: Connection::connect(link, HOST.into(), config, &0).expect("connect"),
            spare: Some(HandoffStandby::new(
                socket(index, 8001),
                policy,
                ClientConfig::default(),
                0,
            )),
            handoff: HandoffClient::new(Default::default()).with_port(8001),
            commands: ReliableClient::new(Default::default()),
            pump: ClientMigrationPump::new(Default::default()),
            shadow: Some(JournalSuccessor::new(DeliveryShadow::new(Units::default())).with_previous_base()),
            seen: Units::default(),
            resumed: false,
            received_new_state: false,
        }
    }

    fn receive(&mut self, now: u64, applying: bool) {
        self.conn.receive(now);
        while let Some(event) = self.conn.poll_event() {
            match event {
                ClientEvent::Connected { peer, .. } => {
                    if let Some(old) = self.peer {
                        assert_eq!(peer, old, "same seat");
                        assert!(self.conn.is_sealed());
                        self.pump
                            .resumed(now, peer, &mut self.handoff, &mut self.commands);
                        self.resumed = true;
                        self.seen = Units::default();
                    }
                    self.peer = Some(peer);
                    self.handoff.set_peer(peer);
                }
                ClientEvent::Message { message, .. } if message[0] == STATE => {
                    let tick = u64::from_le_bytes(message[1..9].try_into().expect("tick"));
                    if applying && tick > self.seen.tick {
                        self.seen.load_full(tick, &message[1..]).expect("state");
                        self.received_new_state |= self.resumed;
                        if !self.resumed {
                            self.conn
                                .send(Channel::Unreliable, &self.report())
                                .expect("state ack");
                        }
                    }
                }
                ClientEvent::Message { message, .. } => {
                    let route = self
                        .pump
                        .route(&message, &mut self.handoff, &mut self.commands)
                        .expect("route");
                    if let Routed::Journal(bytes) = route {
                        let shadow = self.shadow.as_mut().expect("standby");
                        shadow.on_payload(bytes).expect("journal");
                        self.handoff.set_appointed(shadow.promotable());
                        if let Some(ack) = shadow.poll_ack() {
                            self.conn.send(Channel::Unreliable, &ack).expect("journal ack");
                        }
                    }
                }
                ClientEvent::Ended(end) => panic!("unexpected disconnect {end:?}"),
                _ => {}
            }
        }
    }

    fn report(&self) -> Vec<u8> {
        [vec![CONFIRM], self.seen.tick.to_le_bytes().to_vec()].concat()
    }

    fn flush(&mut self, now: u64) {
        self.pump.flush(&mut self.handoff, &mut self.commands, |data| {
            self.conn.send(Channel::GAME_RPC, &data.to_vec())
        });
        self.conn.flush(now);
    }
}

fn confirm(acks: &mut ConfirmedTicks, peer: PeerId, message: &[u8]) {
    assert_eq!(message[0], CONFIRM);
    assert!(acks.confirm(peer, u64::from_le_bytes(message[1..].try_into().expect("tick"))));
}

fn setup<S: DatagramSocket>(
    players: &mut [Player<S>],
    mut server: Server<S>,
    advance: &impl Fn(u64),
) -> Vec<Units> {
    let mut host = HandoffHost::new(Default::default());
    let mut journal = JournalHost::new(Default::default());
    let mut commands = ReliableHost::new(Default::default());
    let mut acks = ConfirmedTicks::new((1..=4).map(PeerId));
    let mut world = Units::default();
    let mut states = vec![world.clone()];
    assert!(server.start_at_tick(1));
    server
        .enable_local_seat(PeerId::SERVER, "host", 0)
        .expect("listen server");
    for now in (0..STOP).step_by(FRAME as usize) {
        advance(now);
        server.receive(now);
        while let Some(event) = server.poll_event() {
            match event {
                ServerEvent::PeerJoined { peer, .. } if peer != PeerId::SERVER => {
                    commands.add_peer(peer).expect("joined");
                }
                ServerEvent::Message { peer, message, .. } => {
                    if is_journal_payload(&message) {
                        journal.on_payload(peer, &message).expect("shadow report");
                    } else if is_handoff_payload(&message) {
                        host.on_payload(peer, &message).expect("announce");
                    } else if is_reliable_payload(&message) {
                        commands.on_payload(peer, &message).expect("input");
                    } else {
                        confirm(&mut acks, peer, &message);
                    }
                }
                ServerEvent::PeerLeft { peer, reason } => panic!("{peer}: {reason:?}"),
                _ => {}
            }
        }
        let inputs = step(&mut server, &mut world, &mut commands);
        server.poll_local_message().expect("local state");
        states.push(world.clone());
        let tick = world.tick;
        let events = commands.journal_events(tick, &[]).expect("ledger delta");
        let full = journal.full_wanted(now);
        journal
            .record_tick(tick, &inputs, &events, full.then(|| world.digest()))
            .expect("record");
        if full {
            let bytes = commands.journal_full(&world.digest()).expect("state and ledger");
            journal
                .record_full(now, tick, bytes, world.digest())
                .expect("seed");
        }
        journal.pump_server(now, &mut server, |b| b);
        host.pump_server(&mut server, &journal, |b| b);
        commands.set_durable(acks.durable(&journal));
        commands.flush(|peer, b| server.send(peer, Channel::GAME_RPC, &b.to_vec()));
        server.flush(now);
        for (i, player) in players.iter_mut().enumerate() {
            // One player is behind the head at the crash. The journal keeps running ahead.
            player.receive(now, i != 3 || now < STOP - 2_000);
            if now == STOP - 6_000 || now == STOP - 1_000 {
                player
                    .commands
                    .send(&[if now == STOP - 6_000 { 1 } else { 2 }])
                    .expect("press");
            }
            player.flush(now);
        }
    }
    assert_eq!(world.presses, [2; 4]);
    assert!(!host.ready_successors().is_empty());
    // No goodbye. Only the oracle leaves this scope.
    states
}

struct Takeover<S: DatagramSocket> {
    server: Server<S>,
    owner: usize,
    acks: ConfirmedTicks,
    pending: Vec<(PeerId, Vec<u8>)>,
    game: Option<(Units, ReliableHost)>,
}

impl<S: DatagramSocket> Takeover<S> {
    fn service(&mut self, me: &mut Player<S>, now: u64, oracle: &[Units], expected: u64) {
        self.server.receive(now);
        while let Some(event) = self.server.poll_event() {
            match event {
                ServerEvent::PeerResumed { peer, join, .. } => {
                    assert!(self.server.peer_sealed(peer));
                    assert!(self.acks.confirm(peer, join));
                    println!("+{} ms: {peer} resumed with tick {join}", now - STOP);
                    me.handoff.peer_resumed(now, peer);
                }
                ServerEvent::Message { peer, message, .. } => self.pending.push((peer, message)),
                ServerEvent::PeerLeft { peer, reason } => panic!("adopted {peer} lost: {reason:?}"),
                ServerEvent::PeerJoined { peer, .. } => panic!("{peer} joined instead of resuming"),
                _ => {}
            }
        }
        let own = me.peer.expect("old seat");
        if self.game.is_none()
            && me.handoff.is_host()
            && let Some(tick) = self.acks.through()
        {
            assert_eq!(tick, expected);
            println!("+{} ms: all reports, restoring {tick}", now - STOP);
            let shadow = me.shadow.take().expect("one promotion");
            assert!(shadow.applied_tick().expect("warm") > tick);
            let promotion = shadow.promote_at(tick).expect("common tick in history");
            let (world, ledger) = promotion.world.into_parts();
            assert_eq!(
                world, oracle[tick as usize],
                "every unit and field at the common tick"
            );
            assert_eq!(world.presses, [1; 4]);
            assert!(self.server.start_at_tick(tick + 1));
            self.server.skip_ticks(0);
            me.pump.promoted(&mut me.commands);
            self.game = Some((world, ReliableHost::promoted(Default::default(), ledger)));
        }
        if let Some((world, commands)) = &mut self.game {
            me.pump.flush(&mut me.handoff, &mut me.commands, |data| {
                self.pending.push((own, data.to_vec()));
                Ok(())
            });
            for (peer, message) in self.pending.drain(..) {
                commands.on_payload(peer, &message).expect("ordered replay");
            }
            step(&mut self.server, world, commands);
            commands.journal_events(world.tick, &[]).expect("new ledger");
            commands.set_durable(regia_net::handoff::reliable::Durable::NoSuccessor);
            commands.flush(|peer, data| {
                if peer == own {
                    me.commands.on_payload(data).expect("local verdict");
                    Ok(())
                } else {
                    self.server.send(peer, Channel::GAME_RPC, &data.to_vec())
                }
            });
        }
        self.server.flush(now);
    }
}

fn run<S: DatagramSocket>(label: &str, mut socket: impl FnMut(u8, u16) -> S, advance: impl Fn(u64)) {
    let config = ServerConfig {
        tick_rate_hz: 50,
        ..Default::default()
    };
    let server = Server::new(socket(0, HOST.1), config.clone());
    let mut players = [1, 2, 3, 4].map(|i| Player::new(&mut socket, i, config.clone()));
    let oracle = setup(&mut players, server, &advance);
    let expected = players.iter().map(|p| p.seen.tick).min().expect("clients");
    let first = players[0].handoff.roster().expect("ready").successors[0].peer;
    for p in &players {
        assert_eq!(p.handoff.roster().expect("roster").successors[0].peer, first);
        assert!(p.commands.kept() >= 1, "input past the common tick must survive");
        assert_eq!(p.seen, oracle[p.seen.tick as usize]);
    }
    let mut host: Option<Takeover<S>> = None;
    let mut continued = None;
    for elapsed in (0..6_000).step_by(FRAME as usize) {
        let now = STOP + elapsed;
        advance(now);
        if let Some(h) = &mut host {
            h.service(&mut players[h.owner], now, &oracle, expected);
        }
        for (i, p) in players.iter_mut().enumerate() {
            if elapsed == 500 || elapsed == 1_560 {
                p.commands
                    .send(&[if elapsed == 500 { 3 } else { 4 }])
                    .expect("gap press");
            }
            if host.as_ref().is_some_and(|h| h.owner == i && h.game.is_some()) {
                continue;
            }
            // After replacing the client, a challenge from the successor is never
            // evidence that the original host recovered. Keep the old report frozen.
            let attempting =
                p.handoff.migrating() && p.spare.is_none() && !host.as_ref().is_some_and(|h| h.owner == i);
            p.receive(now, p.resumed || attempting);
            let link = if attempting && !p.resumed {
                HostLink::gone()
            } else {
                HostLink {
                    last_heard_ms: p.conn.last_heard_ms(),
                    ended: false,
                }
            };
            let ready = p.shadow.as_ref().is_some_and(JournalSuccessor::promotable);
            match p.handoff.poll(now, link, ready) {
                Some(HandoffAction::Arm(plan)) => {
                    assert!(host.is_none(), "one election winner");
                    println!("+{elapsed} ms: {} armed", plan.own_peer);
                    assert_eq!(plan.own_peer, first);
                    let mut server = p.spare.take().expect("listen port").arm(&plan);
                    assert_eq!(plan.apply(&mut server), Ok(4));
                    let mut acks = ConfirmedTicks::from_plan(&plan);
                    assert!(acks.confirm(plan.own_peer, p.seen.tick));
                    host = Some(Takeover {
                        server,
                        owner: i,
                        acks,
                        pending: Vec::new(),
                        game: None,
                    });
                }
                Some(HandoffAction::Commit) => assert_eq!(p.peer, Some(first)),
                Some(HandoffAction::Resume(target)) => {
                    assert_eq!(target.peer, first);
                    p.conn = p
                        .spare
                        .take()
                        .expect("resume socket")
                        .resume_with(&target, p.seen.tick)
                        .expect("resume");
                    println!(
                        "+{elapsed} ms: {:?} resume, sealed={}",
                        p.peer,
                        p.conn.is_sealed()
                    );
                }
                None => {
                    if let Some(spare) = p.spare.take() {
                        p.spare = Some(
                            spare
                                .prepare(&p.handoff, now, link, ready)
                                .expect("prepare spare"),
                        );
                    }
                }
                action => panic!("unexpected hand-off action {action:?}"),
            }
            p.flush(now);
        }
        if let Some(h) = &host
            && let Some((world, _)) = &h.game
        {
            for p in &players {
                if p.received_new_state {
                    assert!(p.seen.tick <= world.tick && p.seen.tick > expected);
                }
            }
            if world.presses == [4; 4]
                && players
                    .iter()
                    .enumerate()
                    .all(|(i, p)| i == h.owner || p.received_new_state)
            {
                continued.get_or_insert(elapsed);
            }
        }
    }
    let h = host.expect("winner");
    let (world, _) = h.game.expect("committed");
    assert_eq!(h.server.totals().resumes, 3);
    assert_eq!(h.server.totals().dormant_expired, 0);
    assert_eq!(world.presses, [4; 4]);
    assert!(players[h.owner].handoff.status().quorum);
    assert!(players.iter().all(|p| p.commands.kept() == 0));
    for p in players.iter().filter(|p| p.resumed) {
        assert_eq!(p.seen.presses, world.presses);
        assert!(p.seen.tick > expected + 100, "replication still moving");
    }
    let ms = continued.expect("each client received a new state and all gap presses were applied");
    println!(
        "{label}: common tick {expected}, resumed in {ms} ms, final tick {}",
        world.tick
    );
    assert!(ms < 2_000, "{label}: {ms} simulated milliseconds");
}

fn address(index: u8, port: u16) -> SocketAddr {
    SocketAddr::from(([10, 0, 0, index + 1], port))
}

#[test]
fn four_clients_silent_loss_on_loopback() {
    let net = LoopbackNet::new();
    run(
        "loopback",
        |index, port| net.bind(address(index, port)).expect("bind"),
        |_| {},
    );
}

#[test]
fn four_clients_silent_loss_with_jitter_loss_and_bursts() {
    for name in ["good-wifi", "bad-wifi"] {
        let profile = Profile::named(name).expect("profile");
        for seed in 1..=3 {
            let net = ImpairedNet::new(seed);
            run(
                &format!("{name} seed {seed}"),
                |index, port| {
                    let link = if index == 0 {
                        LinkSpec::default()
                    } else {
                        profile.client_link(usize::from(index - 1), STOP + 6_000)
                    };
                    let ep = net.add_endpoint(address(index, port), link).expect("endpoint");
                    net.socket(ep)
                },
                |now| net.advance_to_ms(now),
            );
        }
    }
}
