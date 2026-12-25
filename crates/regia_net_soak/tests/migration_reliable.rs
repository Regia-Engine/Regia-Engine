// SPDX-License-Identifier: MPL-2.0
//! Reliable messages across a hand-off on the real transport (spec 120 § 10.5, ADR-16169,
//! ADR-16229): a listen host and eight clients (`NetServer` / `NetClient`, sealed links) on the
//! harness's seeded `good-wifi` and `bad-wifi` links, in virtual time. Every client streams
//! numbered messages to the host and the host streams numbered messages to every client; the
//! hosting machine stops mid-stream.
//!
//! `regia_net`'s `net_migration_reliable` test proves the layer on modelled links. This one runs
//! it over what a game runs it over: the armed server that takes resumes before the hand-off
//! commits, the transport's own retransmission and backpressure, the journal on its bulk stream
//! beside the messages, and a second hand-off after the first.

use std::collections::{BTreeMap, BTreeSet};
use std::net::SocketAddr;

use regia_net::handoff::pump::{ClientMigrationPump, PumpConfig, Routed};
use regia_net::handoff::reliable::{
    DeliveryLedger, DeliveryShadow, Direction, ReliableClient, ReliableConfig, ReliableEvent, ReliableHost,
    is_reliable_payload,
};
use regia_net::handoff::{
    HandoffAction, HandoffClient, HandoffConfig, HandoffEvent, HandoffHost, HostLink, PromotionPlan,
    is_handoff_payload,
};
use regia_net::migration::{
    DIGEST_BYTES, JournalConfig, JournalHost, JournalStatus, JournalSuccessor, ShadowWorld, WorldDigest,
    is_journal_payload,
};
use regia_net::{
    Channel, ClientConfig, ClientEvent, NetClient, NetGame, NetServer, PeerId, ServerConfig, ServerEvent,
    WireReader, WireWriter,
};
use regia_net_soak::impair::{EndpointId, ImpairedNet, ImpairedSocket, LinkSpec, SoakRng};
use regia_net_soak::profiles::Profile;

/// One server tick at 60 Hz, microseconds.
const TICK_US: u64 = 16_667;
const HOST: ([u8; 4], u16) = ([10, 0, 0, 1], 7777);
/// The first host and eight clients.
const MACHINES: u32 = 9;
/// Bytes of the world that only give the full state a size.
const BALLAST: usize = 2 * 1024;
/// How long before the end of a run the streams stop, so that what is in flight drains.
const DRAIN_MS: u64 = 12_000;

struct ReliableGame;

impl NetGame for ReliableGame {
    type Message = Vec<u8>;
    type Input = u8;
    type JoinData = u32;
    const GAME_ID: &'static str = "regia.test.migration_reliable";
    const PROTOCOL_VERSION: u32 = 1;
}

type Server = NetServer<ReliableGame, ImpairedSocket>;
type Connection = NetClient<ReliableGame, ImpairedSocket>;
type Shadow = JournalSuccessor<DeliveryShadow<Log>>;

/// The sample world: the newest message number applied per client. A message that is not the next
/// one of its client (applied twice, or after a gap) counts as an anomaly.
#[derive(Debug, Clone, Default)]
struct Log {
    tick: u64,
    newest: BTreeMap<u32, u32>,
    anomalies: u32,
    ballast: Vec<u8>,
}

impl Log {
    /// One tick; `inputs` is `(peer u32, message number u32)*`.
    fn step(&mut self, tick: u64, inputs: &[u8]) -> Result<(), String> {
        if !inputs.len().is_multiple_of(8) {
            return Err("journal record of the wrong shape".into());
        }
        self.tick = tick;
        for i in inputs.as_chunks::<8>().0 {
            let peer = u32::from_le_bytes([i[0], i[1], i[2], i[3]]);
            let id = u32::from_le_bytes([i[4], i[5], i[6], i[7]]);
            let newest = self.newest.entry(peer).or_insert(0);
            if id != *newest + 1 {
                self.anomalies += 1;
            }
            *newest = (*newest).max(id);
        }
        Ok(())
    }

    fn encode(&self) -> Vec<u8> {
        let mut w = WireWriter::new();
        w.u64(self.tick);
        w.u32(self.anomalies);
        w.u32(self.newest.len() as u32);
        for (peer, id) in &self.newest {
            w.u32(*peer);
            w.u32(*id);
        }
        w.u32(self.ballast.len() as u32);
        w.raw(&self.ballast);
        w.finish()
    }

    fn decode(bytes: &[u8]) -> Result<Self, regia_net::WireError> {
        let mut r = WireReader::new(bytes);
        let mut world = Log {
            tick: r.u64()?,
            anomalies: r.u32()?,
            ..Log::default()
        };
        for _ in 0..r.u32()? {
            let peer = r.u32()?;
            world.newest.insert(peer, r.u32()?);
        }
        let len = r.u32()? as usize;
        world.ballast = r.take(len)?.to_vec();
        r.finish()?;
        Ok(world)
    }

    /// Four FNV-1a lanes over the canonical encoding: enough to tell two worlds apart in a test.
    fn world_digest(&self) -> WorldDigest {
        let bytes = self.encode();
        let mut out = [0u8; DIGEST_BYTES];
        for (lane, chunk) in out.as_chunks_mut::<8>().0.iter_mut().enumerate() {
            let mut h = 0xcbf2_9ce4_8422_2325_u64 ^ (lane as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
            for b in &bytes {
                h = (h ^ u64::from(*b)).wrapping_mul(0x0000_0100_0000_01b3);
            }
            chunk.copy_from_slice(&h.to_le_bytes());
        }
        out
    }
}

impl ShadowWorld for Log {
    fn load_full(&mut self, _tick: u64, bytes: &[u8]) -> Result<(), String> {
        *self = Log::decode(bytes).map_err(|e| e.to_string())?;
        Ok(())
    }

    fn apply(&mut self, tick: u64, inputs: &[u8], _events: &[u8]) -> Result<(), String> {
        self.step(tick, inputs)
    }

    fn digest(&self) -> WorldDigest {
        self.world_digest()
    }
}

/// A message range a side reported, and how many hand-offs the client had behind it by then.
#[derive(Debug, Clone, Copy)]
struct Report {
    hand_offs: u32,
    first: u64,
    last: u64,
}

fn reported(reports: &[Report], seq: u64) -> bool {
    reports.iter().any(|r| r.first <= seq && seq <= r.last)
}

/// One participant's streams and hand-off state; it stays with the machine when the machine goes
/// from client to host.
struct Player {
    peer: Option<PeerId>,
    reliable: ReliableClient,
    pump: ClientMigrationPump,
    handoff: HandoffClient,
    rng: SoakRng,
    /// Messages sent to the hosts so far; the number in the newest one.
    sent: u32,
    /// Messages from the hosts in arrival order: (the host's epoch, its number).
    got: Vec<(u8, u32)>,
    lost: Vec<Report>,
    rewound: Vec<Report>,
    hand_offs: u32,
    /// When this client had caught up after each hand-off.
    caught_up_ms: Vec<u64>,
    gave_up: bool,
    events: Vec<(u64, HandoffEvent)>,
    refusals: Vec<&'static str>,
}

impl Player {
    /// Now and then a message for the host: `[number u32][padding]`.
    fn produce(&mut self, streaming: bool) {
        if !streaming || !self.rng.chance(0.2) {
            return;
        }
        let mut body = (self.sent + 1).to_le_bytes().to_vec();
        body.resize(4 + self.rng.up_to(40) as usize, 0xC3);
        if self.reliable.send(&body).is_ok() {
            self.sent += 1;
        }
    }

    fn switched(&mut self) {
        self.hand_offs += 1;
    }

    /// Takes the host's messages and the reports off the reliable layer.
    fn collect(&mut self, now: u64) {
        while let Some(body) = self.reliable.poll_message() {
            self.got
                .push((body[0], u32::from_le_bytes([body[1], body[2], body[3], body[4]])));
        }
        while let Some(e) = self.reliable.poll_event() {
            let hand_offs = self.hand_offs;
            match e {
                ReliableEvent::Lost {
                    direction: Direction::ToClient,
                    first,
                    last,
                    ..
                } => self.lost.push(Report {
                    hand_offs,
                    first,
                    last,
                }),
                ReliableEvent::Lost { .. } => panic!("a client's message was lost: {e:?}"),
                ReliableEvent::Rewound { first, last, .. } => self.rewound.push(Report {
                    hand_offs,
                    first,
                    last,
                }),
                ReliableEvent::Resumed { .. } => {}
            }
        }
        if self.caught_up_ms.len() < self.hand_offs as usize && !self.pump.catching_up() {
            self.caught_up_ms.push(now);
        }
    }
}

struct Hosting {
    server: Server,
    world: Log,
    reliable: ReliableHost,
    journal: JournalHost,
    handoff: HandoffHost,
    /// This host's own player on its own server (none on the first host).
    own: Option<PeerId>,
    epoch: u8,
    next_tick_us: u64,
    /// Messages sent per client by this host.
    sent: BTreeMap<u32, u32>,
    left: Vec<(u64, u32, String)>,
    refusals: Vec<&'static str>,
}

impl Hosting {
    fn take(&mut self, peer: PeerId, bytes: &[u8]) {
        let refused = if is_journal_payload(bytes) {
            self.journal.on_payload(peer, bytes).err().map(|e| e.code())
        } else if is_handoff_payload(bytes) {
            self.handoff.on_payload(peer, bytes).err().map(|e| e.code())
        } else {
            assert!(is_reliable_payload(bytes));
            self.reliable.on_payload(peer, bytes).err().map(|e| e.code())
        };
        self.refusals.extend(refused);
    }
}

/// A successor's server before the hand-off commits.
struct Armed {
    server: Server,
    plan: PromotionPlan,
    next_tick_us: u64,
    /// What the resumed clients sent already: the resume note and kept messages. The promoted
    /// host takes them when it exists.
    messages: Vec<(PeerId, Vec<u8>)>,
}

struct Playing {
    net: Connection,
    shadow: Shadow,
    ended: bool,
    /// A resume attempt on the machine's second socket, while the connection above is kept.
    attempt: Option<Connection>,
    armed: Option<Box<Armed>>,
}

enum Role {
    Host(Box<Hosting>),
    Client(Box<Playing>),
    Dead,
}

struct Machine {
    index: u32,
    eps: [EndpointId; 3],
    spare: Option<ImpairedSocket>,
    role: Role,
    player: Player,
    next_frame_us: u64,
}

/// What a run knew about one hand-off.
struct HandOff {
    lost_ms: u64,
    /// The newest message number the lost host had given each client.
    sent: BTreeMap<u32, u64>,
    /// The lost host's journal when it stopped.
    journal: JournalStatus,
    /// The ledger the promoted successor started from.
    promoted: Option<DeliveryLedger>,
}

struct Outcome {
    machines: Vec<Machine>,
    hand_offs: Vec<HandOff>,
}

fn client_config(index: u32) -> ClientConfig {
    ClientConfig {
        name: format!("player{index}"),
        ..ClientConfig::default()
    }
}

fn server_config() -> ServerConfig {
    ServerConfig {
        max_peers: MACHINES as usize + 4,
        tick_rate_hz: 60,
        ..ServerConfig::default()
    }
}

fn connect(socket: ImpairedSocket, to: SocketAddr, config: ClientConfig, index: u32) -> Connection {
    Connection::connect(socket, to, config, &index).expect("connect")
}

fn empty_shadow() -> Shadow {
    JournalSuccessor::new(DeliveryShadow::new(Log::default()))
}

fn host_tick(now: u64, h: &mut Hosting, me: &mut Player, streaming: bool) {
    h.next_tick_us += TICK_US;
    h.server.receive(now);
    while let Some(ev) = h.server.poll_event() {
        match ev {
            ServerEvent::PeerJoined { peer, .. } => h.reliable.add_peer(peer).expect("room for the player"),
            ServerEvent::PeerResumed { peer, .. } => me.handoff.peer_resumed(now, peer),
            ServerEvent::PeerLeft { peer, reason } => {
                h.left.push((now, peer.0, format!("{reason:?}")));
                h.reliable.remove_peer(peer);
            }
            ServerEvent::Message { peer, message, .. } => h.take(peer, &message),
            _ => {}
        }
    }
    h.server.advance_tick(|_, _| {});
    let tick = h.server.driver().tick();
    // This machine's own player is a client of its own server, over a loopback.
    if let Some(own) = h.own {
        me.produce(streaming);
        let mut up = Vec::new();
        me.pump.flush(&mut me.handoff, &mut me.reliable, |bytes| {
            up.push(bytes.to_vec());
            Ok(())
        });
        for bytes in up {
            h.take(own, &bytes);
        }
    }
    let mut inputs = Vec::new();
    while let Some((peer, body)) = h.reliable.poll_message() {
        inputs.extend_from_slice(&peer.0.to_le_bytes());
        inputs.extend_from_slice(&body[..4]);
    }
    h.world.step(tick, &inputs).expect("host step");
    let events = h
        .reliable
        .journal_events(tick, &[])
        .expect("the ledger delta fits");
    if h.journal.full_wanted(now) {
        let digest = h.world.world_digest();
        h.journal
            .record_tick(tick, &inputs, &events, Some(digest))
            .expect("record_tick");
        let full = h
            .reliable
            .journal_full(&h.world.encode())
            .expect("the ledger fits");
        h.journal
            .record_full(now, tick, full, digest)
            .expect("record_full");
    } else {
        h.journal
            .record_tick(tick, &inputs, &events, None)
            .expect("record_tick");
    }
    h.journal.pump_server(now, &mut h.server, |bytes| bytes);
    while h.journal.poll_event().is_some() {}
    h.handoff.pump_server(&mut h.server, &h.journal, |bytes| bytes);
    h.reliable.set_durable(h.journal.durable());
    let peers: Vec<PeerId> = h.reliable.ledger().peers().map(|(p, _)| p).collect();
    for peer in peers {
        if !streaming || !me.rng.chance(0.1) {
            continue;
        }
        let id = h.sent.get(&peer.0).copied().unwrap_or(0) + 1;
        let mut body = vec![h.epoch];
        body.extend_from_slice(&id.to_le_bytes());
        body.resize(5 + me.rng.up_to(40) as usize, 0xA5);
        if h.reliable.send(peer, &body).is_ok() {
            h.sent.insert(peer.0, id);
        }
    }
    let mut down = Vec::new();
    let (server, own) = (&mut h.server, h.own);
    h.reliable.flush(|peer, bytes| {
        if Some(peer) == own {
            down.push(bytes.to_vec());
            return Ok(());
        }
        server.send(peer, Channel::GAME_RPC, &bytes.to_vec())
    });
    while h.reliable.poll_event().is_some() {}
    for bytes in down {
        me.reliable.on_payload(&bytes).expect("the loopback takes it");
    }
    if own.is_some() {
        me.collect(now);
    }
    h.server.flush(now);
    let _ = me.handoff.poll(now, HostLink::gone(), false);
    while let Some(e) = me.handoff.poll_event() {
        me.events.push((now, e));
    }
}

/// One frame of a client machine. Returns the ledger a promotion started from.
fn client_frame(now: u64, m: &mut Machine, net: &ImpairedNet, streaming: bool) -> Option<DeliveryLedger> {
    let Machine {
        index,
        eps,
        spare,
        role,
        player: me,
        ..
    } = m;
    let index = *index;
    let Role::Client(p) = &mut *role else {
        return None;
    };
    if let Some(a) = p.armed.as_mut()
        && now * 1_000 >= a.next_tick_us
    {
        a.next_tick_us += TICK_US;
        a.server.receive(now);
        while let Some(ev) = a.server.poll_event() {
            match ev {
                ServerEvent::PeerResumed { peer, .. } => me.handoff.peer_resumed(now, peer),
                ServerEvent::Message { peer, message, .. } => a.messages.push((peer, message)),
                _ => {}
            }
        }
        a.server.advance_tick(|_, _| {});
        a.server.flush(now);
    }
    // The resume attempt first: when the successor accepts, it becomes the connection.
    let mut messages = Vec::new();
    if let Some(mut attempt) = p.attempt.take() {
        attempt.receive(now);
        let mut accepted = None;
        let mut failed = false;
        while let Some(ev) = attempt.poll_event() {
            match ev {
                ClientEvent::Connected { peer, .. } => accepted = Some(peer),
                ClientEvent::Ended(_) => failed = true,
                ClientEvent::Message { message, .. } => messages.push(message),
                _ => {}
            }
        }
        if let Some(peer) = accepted {
            let old = std::mem::replace(&mut p.net, attempt);
            *spare = Some(old.into_socket());
            p.shadow = empty_shadow();
            p.ended = false;
            assert_eq!(me.peer, Some(peer), "client {index} keeps its PeerId");
            me.pump.resumed(now, peer, &mut me.handoff, &mut me.reliable);
            me.handoff.set_peer(peer);
            me.switched();
        } else if failed {
            *spare = Some(attempt.into_socket());
            me.handoff.resume_failed(now);
        } else {
            p.attempt = Some(attempt);
        }
    }
    p.net.receive(now);
    while let Some(ev) = p.net.poll_event() {
        match ev {
            ClientEvent::Connected { peer, .. } => {
                me.handoff.set_peer(peer);
                me.peer = Some(peer);
            }
            ClientEvent::Ended(_) => p.ended = true,
            ClientEvent::Message { message, .. } => messages.push(message),
            _ => {}
        }
    }
    for message in &messages {
        match me.pump.route(message, &mut me.handoff, &mut me.reliable) {
            Ok(Routed::Journal(bytes)) => {
                if let Err(e) = p.shadow.on_payload(bytes) {
                    me.refusals.push(e.code());
                }
            }
            Ok(Routed::Handoff | Routed::Reliable) => {}
            Ok(Routed::Game(_)) => panic!("the sample game sends nothing else"),
            Err(e) => me.refusals.push(e.code()),
        }
    }
    me.handoff.set_appointed(p.shadow.is_successor());
    me.produce(streaming && me.peer.is_some());
    if p.net.is_connected() {
        let connection = &mut p.net;
        me.pump.flush(&mut me.handoff, &mut me.reliable, |bytes| {
            connection.send(Channel::GAME_RPC, &bytes.to_vec())
        });
        for tick in p.net.due_input_ticks(now) {
            let _ = p.net.send_input(tick, 0);
        }
        if let Some(ack) = p.shadow.poll_ack() {
            let _ = p.net.send(Channel::Unreliable, &ack);
        }
    }
    me.collect(now);
    let link = HostLink {
        last_heard_ms: p.net.last_heard_ms(),
        ended: p.ended,
    };
    let action = me.handoff.poll(now, link, p.shadow.promotable());
    while let Some(e) = me.handoff.poll_event() {
        me.events.push((now, e));
    }
    match action {
        Some(HandoffAction::Arm(plan)) => {
            let mut server = Server::new(net.socket(eps[2]), plan.server_config(server_config()));
            plan.apply(&mut server).expect("every player held");
            assert!(server.start_at_tick(p.shadow.applied_tick().expect("a promotable shadow has a tick")));
            p.armed = Some(Box::new(Armed {
                server,
                plan: *plan,
                next_tick_us: now * 1_000,
                messages: Vec::new(),
            }));
        }
        Some(HandoffAction::Disarm) => panic!("client {index} disarmed: no link has an outage"),
        Some(HandoffAction::Commit) => {
            let Role::Client(p) = std::mem::replace(role, Role::Dead) else {
                unreachable!()
            };
            let Playing {
                shadow,
                attempt,
                armed,
                ..
            } = *p;
            if let Some(attempt) = attempt {
                *spare = Some(attempt.into_socket());
            }
            let Armed {
                server,
                plan,
                next_tick_us,
                messages,
            } = *armed.expect("an armed server");
            let promotion = shadow.promote().expect("a promotable shadow");
            let (world, ledger) = promotion.world.into_parts();
            let mut h = Hosting {
                server,
                world,
                reliable: ReliableHost::promoted(ReliableConfig::default(), ledger.clone()),
                journal: JournalHost::new(JournalConfig::default()),
                handoff: HandoffHost::new(HandoffConfig::default()).with_epoch(plan.epoch),
                own: Some(plan.own_peer),
                epoch: plan.epoch as u8,
                next_tick_us,
                sent: BTreeMap::new(),
                left: Vec::new(),
                refusals: Vec::new(),
            };
            for (peer, bytes) in messages {
                h.take(peer, &bytes);
            }
            me.pump.promoted(&mut me.reliable);
            me.switched();
            *role = Role::Host(Box::new(h));
            return Some(ledger);
        }
        Some(HandoffAction::Promote(_)) => panic!("every machine announces a port and arms first"),
        Some(HandoffAction::Resume(target)) => {
            let socket = match p.attempt.take() {
                Some(earlier) => earlier.into_socket(),
                None => spare.take().expect("a spare socket"),
            };
            let config = target.client_config(client_config(index));
            p.attempt = Some(connect(socket, target.addr, config, index));
        }
        Some(HandoffAction::StayWithHost) => {
            if let Some(attempt) = p.attempt.take() {
                *spare = Some(attempt.into_socket());
            }
        }
        Some(HandoffAction::ReturnToHost) => me.gave_up = true,
        None => {}
    }
    if let Some(attempt) = p.attempt.as_mut() {
        attempt.flush(now);
    }
    p.net.flush(now);
    None
}

/// Runs a match of `seconds`; the machine that hosts at each time of `stops_ms` stops then.
fn run(profile: &str, seed: u64, seconds: u64, stops_ms: &[u64]) -> Outcome {
    let net = ImpairedNet::new(seed);
    let profile = Profile::named(profile).expect("known profile");
    let end_ms = seconds * 1_000;
    let mut machines: Vec<Machine> = (0..MACHINES)
        .map(|i| {
            let (addr, spec) = if i == 0 {
                (SocketAddr::from(HOST), LinkSpec::default())
            } else {
                (
                    SocketAddr::from(([10, 1, 0, i as u8], 40_000)),
                    profile.client_link(i as usize - 1, end_ms),
                )
            };
            let eps = [0, 1, 2].map(|n| {
                net.add_endpoint(SocketAddr::new(addr.ip(), addr.port() + n), spec.clone())
                    .expect("endpoint")
            });
            let role = if i == 0 {
                Role::Host(Box::new(Hosting {
                    server: Server::new(net.socket(eps[0]), server_config()),
                    world: Log {
                        ballast: (0..BALLAST).map(|b| (b * 131 % 251) as u8).collect(),
                        ..Log::default()
                    },
                    reliable: ReliableHost::new(ReliableConfig::default()),
                    journal: JournalHost::new(JournalConfig::default()),
                    handoff: HandoffHost::new(HandoffConfig::default()),
                    own: None,
                    epoch: 0,
                    next_tick_us: 0,
                    sent: BTreeMap::new(),
                    left: Vec::new(),
                    refusals: Vec::new(),
                }))
            } else {
                Role::Client(Box::new(Playing {
                    net: connect(net.socket(eps[0]), SocketAddr::from(HOST), client_config(i), i),
                    shadow: empty_shadow(),
                    ended: false,
                    attempt: None,
                    armed: None,
                }))
            };
            let mut rng = SoakRng::derive(seed, 500 + u64::from(i));
            Machine {
                index: i,
                eps,
                spare: Some(net.socket(eps[1])),
                role,
                // Every machine frames at its own phase inside the tick.
                next_frame_us: rng.up_to(TICK_US),
                player: Player {
                    peer: None,
                    reliable: ReliableClient::new(ReliableConfig::default()),
                    pump: ClientMigrationPump::new(PumpConfig::default()),
                    // A successor serves on the machine's third socket.
                    handoff: HandoffClient::new(HandoffConfig::default()).with_port(addr.port() + 2),
                    rng,
                    sent: 0,
                    got: Vec::new(),
                    lost: Vec::new(),
                    rewound: Vec::new(),
                    hand_offs: 0,
                    caught_up_ms: Vec::new(),
                    gave_up: false,
                    events: Vec::new(),
                    refusals: Vec::new(),
                },
            }
        })
        .collect();
    let mut hand_offs: Vec<HandOff> = Vec::new();
    for now in 0..=end_ms {
        net.advance_to_ms(now);
        let streaming = now + DRAIN_MS < end_ms;
        if stops_ms.contains(&now) {
            let m = machines
                .iter_mut()
                .find(|m| matches!(m.role, Role::Host(_)))
                .expect("a machine hosts");
            let Role::Host(h) = std::mem::replace(&mut m.role, Role::Dead) else {
                unreachable!()
            };
            assert_eq!(
                h.handoff.ready_successors().len(),
                2,
                "two successors at {now} ms"
            );
            assert!(h.refusals.is_empty(), "the host refused {:?}", h.refusals);
            assert!(h.left.is_empty(), "left: {:?}", h.left);
            hand_offs.push(HandOff {
                lost_ms: now,
                sent: h.reliable.ledger().peers().map(|(p, l)| (p.0, l.sent)).collect(),
                journal: h.journal.status(),
                promoted: None,
            });
        }
        for m in &mut machines {
            match &mut m.role {
                Role::Dead => {}
                Role::Host(h) => {
                    if now * 1_000 >= h.next_tick_us {
                        host_tick(now, h, &mut m.player, streaming);
                    }
                }
                Role::Client(_) => {
                    if now * 1_000 >= m.next_frame_us {
                        m.next_frame_us += TICK_US;
                        if let Some(ledger) = client_frame(now, m, &net, streaming) {
                            let last = hand_offs.last_mut().expect("a host was lost");
                            assert!(last.promoted.is_none(), "one machine takes the match over");
                            last.promoted = Some(ledger);
                        }
                    }
                }
            }
        }
    }
    Outcome { machines, hand_offs }
}

impl Outcome {
    /// Every message exactly once, or reported. Returns the measured numbers as a line.
    fn check(&self, label: &str) -> String {
        let hosts: Vec<(&Machine, &Hosting)> = self
            .machines
            .iter()
            .filter_map(|m| match &m.role {
                Role::Host(h) => Some((m, h.as_ref())),
                _ => None,
            })
            .collect();
        assert_eq!(hosts.len(), 1, "{label}: exactly one machine hosts");
        let (_, h) = hosts[0];
        assert_eq!(h.world.anomalies, 0, "{label}: {:?}", h.world.newest);
        assert!(h.refusals.is_empty(), "{label}: {:?}", h.refusals);
        let first = &self.hand_offs[0];
        for (n, o) in self.hand_offs.iter().enumerate() {
            for s in &o.journal.successors {
                println!("{label}: hand-off {n}: {s:?}");
            }
        }
        let ledger = first.promoted.as_ref().expect("a successor was promoted");
        let (mut lost, mut rewound, mut worst) = (0, 0, 0);
        let (mut up, mut down) = (0, 0);
        for m in &self.machines {
            if matches!(m.role, Role::Dead) {
                continue;
            }
            let me = &m.player;
            let who = format!("{label}: client {}", m.index);
            let id = me.peer.expect("joined").0;
            assert!(
                !me.gave_up,
                "{who} gave up: {:?}; the journals at the stop: {:?}",
                me.events,
                self.hand_offs.iter().map(|o| &o.journal).collect::<Vec<_>>()
            );
            assert!(me.refusals.is_empty(), "{who} refused {:?}", me.refusals);
            assert_eq!(
                me.hand_offs as usize,
                self.hand_offs.len(),
                "{who}: {:?}",
                me.events
            );
            assert_eq!(
                me.caught_up_ms.len(),
                self.hand_offs.len(),
                "{who} never caught up: {:?}",
                me.events
            );
            for (at, hand_off) in me.caught_up_ms.iter().zip(&self.hand_offs) {
                worst = worst.max(at - hand_off.lost_ms);
            }
            // Client to host: every message is in the surviving world, once (no anomaly), and
            // acknowledged.
            assert!(me.sent > 100, "{who} streamed {} messages", me.sent);
            assert_eq!(h.world.newest.get(&id), Some(&me.sent), "{who}");
            assert_eq!(
                me.reliable.kept(),
                0,
                "{who} has unacknowledged messages: the world is at tick {}, {:?}, applied {:?}, {} payloads queued, {:?}; events {:?}",
                h.world.tick,
                h.journal.durable(),
                h.reliable.ledger().peer(PeerId(id)).map(|l| l.applied),
                h.reliable.queued(),
                h.journal.status(),
                me.events
            );
            up += me.sent;
            // Host to client: nothing twice, each host's messages in order, the last host's all.
            let unique: BTreeSet<(u8, u32)> = me.got.iter().copied().collect();
            assert_eq!(unique.len(), me.got.len(), "{who} got a message twice");
            assert!(me.got.is_sorted(), "{who} got messages out of order");
            let of = |epoch: u8| me.got.iter().filter(move |(e, _)| *e == epoch).map(|(_, n)| *n);
            let newest = h.sent.get(&id).copied().unwrap_or(0);
            assert!(newest > 0, "{who} got nothing from the last host");
            assert!(of(h.epoch).eq(1..=newest), "{who}: the last host's messages");
            down += me.got.len();
            // The first host numbered its messages as the reliable layer did, so each can be
            // held against the reports: one the successor knew of was delivered or reported
            // lost, one past the successor's world was dropped with it or reported rewound.
            let known = ledger.peer(PeerId(id)).map_or(0, |l| l.sent);
            let got: BTreeSet<u64> = of(0).map(u64::from).collect();
            let first_rewound: Vec<Report> =
                me.rewound.iter().filter(|r| r.hand_offs == 1).copied().collect();
            for seq in 1..=first.sent.get(&id).copied().unwrap_or(0) {
                let arrived = got.contains(&seq);
                if seq <= known {
                    assert_ne!(
                        arrived,
                        reported(&me.lost, seq),
                        "{who}: message {seq} of {known}"
                    );
                } else {
                    assert_eq!(
                        arrived,
                        reported(&first_rewound, seq),
                        "{who}: message {seq} past {known}"
                    );
                }
            }
            lost += me.lost.iter().map(|r| r.last - r.first + 1).sum::<u64>();
            rewound += me.rewound.iter().map(|r| r.last - r.first + 1).sum::<u64>();
        }
        format!(
            "{label}: {} hand-off(s), {up} messages up and {down} down, {lost} reported lost, {rewound} rewound, the last client caught up {worst} ms after a loss",
            self.hand_offs.len()
        )
    }
}

/// The host stops mid-stream: on good-wifi and bad-wifi, three seeds each, every client message
/// is in the successor's world exactly once, and every host message arrived once, was reported
/// lost, or belongs to the part of the match the hand-off rolled back.
#[test]
fn every_message_survives_a_hand_off_once_or_is_reported_on_the_real_transport() {
    for profile in ["good-wifi", "bad-wifi"] {
        for seed in 1..=3 {
            let out = run(profile, seed, 44, &[20_000]);
            println!("{}", out.check(&format!("{profile} seed {seed}")));
        }
    }
}

/// The promoted successor stops too, 20 s later: the streams go on across both hand-offs.
#[test]
fn the_streams_go_on_across_a_second_hand_off_on_the_real_transport() {
    for seed in 1..=2 {
        let out = run("good-wifi", seed, 64, &[20_000, 40_000]);
        println!("{}", out.check(&format!("good-wifi seed {seed}, two hand-offs")));
    }
}
