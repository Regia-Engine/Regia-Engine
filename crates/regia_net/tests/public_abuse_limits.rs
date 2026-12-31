// SPDX-License-Identifier: MPL-2.0
//! A public server next to hostile clients (ADR-16173), in process: a seeded good-wifi
//! conditioner on every honest endpoint, the in-memory network and a 1 ms step clock. Nothing
//! sleeps and nothing reads the wall clock.
//!
//! - repeat offender: a client that floods, is removed, and joins again from the same address is
//!   banned on its third removal ([`ServerEvent::AbuseBanned`]); its next join is refused with
//!   `banned`, and with the policy off it is not.
//! - clock games and input floods: a client that sends inputs as if its tick ran forty times
//!   faster, plus far-future and far-past ticks, moves neither the server's tick nor any player's.
//! - spoofed join flood: copies of a join request from 256 forged addresses get no more bytes
//!   back than they sent, and the players notice nothing.
//! - mixed: 32 good-wifi players next to 4 hostile clients (a 100,000 datagram/s flooder, a
//!   malformed stream, an input speeder and a rejoining flooder) plus the spoofed join flood. The
//!   players' missed input ticks, RTT p95 and update age p95 stay within stated bars of a control
//!   run with 36 players.

use std::collections::BTreeMap;
use std::net::SocketAddr;

use regia_net::abuse::AbusePolicy;
use regia_net::prelude::*;
use regia_net::{DatagramSocket, LoopbackSocket};

/// One clock step, milliseconds.
const STEP_MS: u64 = 1;
/// Clients act every this many steps (100 Hz).
const CLIENT_EVERY_MS: u64 = 10;
/// The flood rate: datagrams per second.
const FLOOD_PER_S: u64 = 100_000;
/// Input lead over the client's estimate of the server tick.
const LEAD_TICKS: u64 = 3;
/// The tick rate of every server here.
const TICK_HZ: u32 = 30;
/// Forged join requests per millisecond in the spoofed flood (20,000 a second).
const SPOOF_PER_MS: usize = 20;
/// Forged source addresses of the spoofed flood.
const SPOOF_SOURCES: usize = 256;

#[derive(Debug)]
struct Game;

#[derive(Debug, Clone, PartialEq)]
enum Msg {
    /// A valid message.
    Ping(u8),
    /// Encodes an unknown tag: undecodable at the server.
    Bad,
    /// An unknown tag followed by `n` bytes: a large undecodable reliable message.
    BadBlob(usize),
}

impl NetCodec for Msg {
    fn encode(&self, w: &mut WireWriter) {
        match self {
            Msg::Ping(v) => {
                w.u8(0);
                w.u8(*v);
            }
            Msg::Bad => w.u8(9),
            Msg::BadBlob(n) => {
                w.u8(9);
                w.raw(&vec![0x5A; *n]);
            }
        }
    }

    fn decode(r: &mut WireReader<'_>) -> Result<Self, WireError> {
        match r.u8()? {
            0 => Ok(Msg::Ping(r.u8()?)),
            _ => Err(WireError::Invalid("msg tag")),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Move(i8);

impl NetCodec for Move {
    fn encode(&self, w: &mut WireWriter) {
        w.u8(self.0 as u8);
    }
    fn decode(r: &mut WireReader<'_>) -> Result<Self, WireError> {
        let v = r.u8()? as i8;
        if !(-1..=1).contains(&v) {
            return Err(WireError::Invalid("move"));
        }
        Ok(Move(v))
    }
}

impl NetGame for Game {
    type Message = Msg;
    type Input = Move;
    type JoinData = ();
    const GAME_ID: &'static str = "regia.test.public_abuse_limits";
    const PROTOCOL_VERSION: u32 = 1;
}

type Server = NetServer<Game, LoopbackSocket>;
type Client = NetClient<Game, LoopbackSocket>;

fn server_addr() -> SocketAddr {
    SocketAddr::from(([10, 0, 0, 1], 7777))
}

/// Each client on its own address (non-loopback, so `CryptoMode::Auto` seals every link).
fn client_addr(k: usize, port: u16) -> SocketAddr {
    SocketAddr::from(([10, 0, 1 + (k / 200) as u8, (k % 200) as u8 + 1], port))
}

/// The good-wifi profile of the soak harness, one direction.
fn good_wifi(seed: u64) -> ConditionerConfig {
    ConditionerConfig {
        enabled: true,
        seed,
        loss: 0.002,
        duplicate: 0.0005,
        reorder: 0.001,
        reorder_max_ms: 10,
        delay_ms: 4,
        jitter_ms: 4,
        ..ConditionerConfig::default()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Role {
    /// A good-wifi player sending one input per tick.
    Player,
    /// Sends [`FLOOD_PER_S`] sealed datagrams a second while hostile.
    Flooder,
    /// One undecodable message per packet plus a 60 KiB undecodable reliable message a second.
    MalformedStream,
    /// Sends inputs as if its tick ran forty times faster, plus far-future and far-past ticks.
    Speeder,
    /// Floods while connected; when removed, joins again from the same address (a new port).
    Rejoiner,
}

impl Role {
    fn honest(self) -> bool {
        self == Role::Player
    }
}

struct Peer {
    client: Client,
    role: Role,
    last_input: Option<u64>,
    /// Joins made (the first included).
    joins: u16,
    /// How each of its clients ended.
    ends: Vec<ClientEnd>,
    /// When its last game message from the server arrived.
    last_update: Option<u64>,
    /// The speeder's next input tick.
    speeder_next: u64,
}

struct Spoof {
    hello: Vec<u8>,
    sockets: Vec<LoopbackSocket>,
    sent_bytes: u64,
    back_bytes: u64,
    sent: u64,
}

struct Rig {
    net: LoopbackNet,
    server: Server,
    peers: Vec<Peer>,
    clock: TickClock,
    now: u64,
    left: BTreeMap<usize, Vec<(u64, DisconnectReason)>>,
    joined: BTreeMap<usize, u16>,
    ids: BTreeMap<PeerId, usize>,
    bans: Vec<(SocketAddr, DisconnectReason, u64)>,
    hostile_from: Option<u64>,
    rtt: Vec<f64>,
    update_age: Vec<u64>,
    spoof: Option<Spoof>,
}

fn client_config(k: usize, role: Role) -> ClientConfig {
    let mut config = ClientConfig {
        name: format!("p{k}"),
        conditioner: if role.honest() {
            good_wifi(100 + k as u64)
        } else {
            ConditionerConfig::default()
        },
        ..ClientConfig::default()
    };
    // A hostile peer does not run the engine's pacer: its sends leave as fast as it makes them,
    // so the server's inbound policy is what stops it.
    config.link.rate.enabled = role.honest();
    config
}

fn rig(roles: &[Role], abuse: AbusePolicy, hostile_from: Option<u64>, spoof: bool) -> Rig {
    let net = LoopbackNet::new();
    let config = ServerConfig {
        tick_rate_hz: TICK_HZ,
        max_peers: 40,
        conditioner: good_wifi(1),
        abuse,
        ..ServerConfig::default()
    };
    let server = NetServer::with_secret(net.bind(server_addr()).expect("bind server"), config, [7; 32]);
    let peers = roles
        .iter()
        .enumerate()
        .map(|(k, &role)| {
            let socket = net.bind(client_addr(k, 5000)).expect("bind client");
            Peer {
                client: NetClient::connect(socket, server_addr(), client_config(k, role), &())
                    .expect("join fits"),
                role,
                last_input: None,
                joins: 1,
                ends: Vec::new(),
                last_update: None,
                speeder_next: 0,
            }
        })
        .collect();
    let spoof = spoof.then(|| spoof_setup(&net));
    Rig {
        net,
        server,
        peers,
        clock: TickClock::new(TICK_HZ, 4),
        now: 0,
        left: BTreeMap::new(),
        joined: BTreeMap::new(),
        ids: BTreeMap::new(),
        bans: Vec::new(),
        hostile_from,
        rtt: Vec::new(),
        update_age: Vec::new(),
        spoof,
    }
}

/// A real client's first datagram, caught on a stand-in server address, and the forged sources
/// that will replay it.
fn spoof_setup(net: &LoopbackNet) -> Spoof {
    let stand_in = SocketAddr::from(([10, 9, 9, 9], 7777));
    let mut catcher = net.bind(stand_in).expect("bind stand-in");
    let socket = net.bind(SocketAddr::from(([10, 9, 9, 8], 5000))).expect("bind");
    let mut client: Client =
        NetClient::connect(socket, stand_in, ClientConfig::default(), &()).expect("join fits");
    client.flush(0);
    let mut buf = vec![0u8; 2048];
    let (n, _) = catcher
        .recv_from(&mut buf)
        .expect("recv")
        .expect("the client sent its join request");
    buf.truncate(n);
    let sockets = (0..SPOOF_SOURCES)
        .map(|i| {
            let addr = SocketAddr::from(([10, 66, (i / 4) as u8, (i % 4) as u8 + 1], 40_000));
            net.bind(addr).expect("bind spoofed source")
        })
        .collect();
    Spoof {
        hello: buf,
        sockets,
        sent_bytes: 0,
        back_bytes: 0,
        sent: 0,
    }
}

impl Rig {
    fn hostile(&self) -> bool {
        self.hostile_from.is_some_and(|t| self.now >= t)
    }

    fn step(&mut self) {
        self.now += STEP_MS;
        let now = self.now;
        let hostile = self.hostile();
        let tick_ms = 1_000 / u64::from(TICK_HZ);
        if hostile && let Some(spoof) = self.spoof.as_mut() {
            let mut buf = [0u8; 2048];
            for i in 0..SPOOF_PER_MS {
                let k = (spoof.sent as usize + i) % spoof.sockets.len();
                if spoof.sockets[k].send_to(&spoof.hello, server_addr()).is_ok() {
                    spoof.sent_bytes += spoof.hello.len() as u64;
                }
            }
            spoof.sent += SPOOF_PER_MS as u64;
            if now.is_multiple_of(CLIENT_EVERY_MS) {
                for s in &mut spoof.sockets {
                    while let Ok(Some((n, _))) = s.recv_from(&mut buf) {
                        spoof.back_bytes += n as u64;
                    }
                }
            }
        }
        for k in 0..self.peers.len() {
            let peer = &mut self.peers[k];
            if !peer.client.is_connected() {
                if now.is_multiple_of(CLIENT_EVERY_MS) {
                    peer.client.receive(now);
                    peer.client.flush(now);
                    while let Some(event) = peer.client.poll_event() {
                        if let ClientEvent::Ended(end) = event {
                            peer.ends.push(end);
                        }
                    }
                    // A removed rejoiner comes back from the same address on a new port.
                    let ended = peer.ends.len() == usize::from(peer.joins);
                    if peer.role == Role::Rejoiner && ended && peer.joins < 8 {
                        let port = 5000 + peer.joins;
                        let socket = self.net.bind(client_addr(k, port)).expect("bind rejoin");
                        peer.client =
                            NetClient::connect(socket, server_addr(), client_config(k, peer.role), &())
                                .expect("join fits");
                        peer.joins += 1;
                    }
                }
                continue;
            }
            let flooding = hostile && matches!(peer.role, Role::Flooder | Role::Rejoiner);
            if flooding {
                for _ in 0..FLOOD_PER_S / 1_000 {
                    let _ = peer.client.send(Channel::Unreliable, &Msg::Ping(1));
                    peer.client.flush(now);
                }
            }
            if !now.is_multiple_of(CLIENT_EVERY_MS) {
                continue;
            }
            peer.client.receive(now);
            if !peer.client.is_connected() {
                continue;
            }
            let target = peer.client.estimated_server_tick(now) + LEAD_TICKS;
            match peer.role {
                Role::Player => {
                    let from = peer.last_input.map_or(target, |t| t + 1);
                    for tick in from..=target {
                        let _ = peer.client.send_input(tick, Move(1));
                    }
                    if from <= target {
                        peer.last_input = Some(target);
                    }
                }
                Role::Speeder if hostile => {
                    // Forty times the tick rate: twelve ticks every 10 ms where a 30 Hz client
                    // makes 0.3; plus one far-future and one far-past tick.
                    let start = peer.speeder_next.max(target);
                    for tick in start..start + 12 {
                        let _ = peer.client.send_input(tick, Move(1));
                    }
                    peer.speeder_next = start + 12;
                    let _ = peer.client.send_input(target + 1_000_000, Move(-1));
                    let _ = peer.client.send_input(target.saturating_sub(10_000), Move(-1));
                }
                Role::MalformedStream if hostile => {
                    let _ = peer.client.send(Channel::Unreliable, &Msg::Bad);
                    if now.is_multiple_of(1_000) {
                        let _ = peer.client.send(Channel::GAME_RPC, &Msg::BadBlob(60 * 1024));
                    }
                }
                _ => {}
            }
            peer.client.flush(now);
            while let Some(event) = peer.client.poll_event() {
                match event {
                    ClientEvent::Message { .. } => peer.last_update = Some(now),
                    ClientEvent::Ended(end) => peer.ends.push(end),
                    _ => {}
                }
            }
            if peer.role == Role::Player
                && self.hostile_from.is_some_and(|t| now >= t)
                && let Some(at) = peer.last_update
            {
                self.update_age.push(now - at);
            }
        }
        if now.is_multiple_of(tick_ms) {
            self.server_tick();
        }
    }

    fn server_tick(&mut self) {
        let now = self.now;
        self.server.receive(now);
        while let Some(event) = self.server.poll_event() {
            match event {
                ServerEvent::PeerJoined { peer, name, .. } => {
                    let k: usize = name[1..].parse().expect("name");
                    self.ids.insert(peer, k);
                    *self.joined.entry(k).or_insert(0) += 1;
                }
                ServerEvent::PeerLeft { peer, reason } => {
                    if let Some(&k) = self.ids.get(&peer) {
                        self.left.entry(k).or_default().push((now, reason));
                    }
                }
                ServerEvent::AbuseBanned {
                    addr, reason, ban_s, ..
                } => self.bans.push((addr, reason, ban_s)),
                _ => {}
            }
        }
        for _ in 0..self.clock.advance(1_000 / u64::from(TICK_HZ)) {
            self.server.advance_tick(|_, _| {});
        }
        // One update a tick to every peer: what the players' update age measures.
        let _ = self.server.broadcast(Channel::Unreliable, &Msg::Ping(9));
        self.server.flush(now);
        if self.hostile_from.is_some_and(|t| now >= t) {
            for row in self.server.peer_rows() {
                if self.is_player(PeerId(row.id)) {
                    self.rtt.push(row.rtt_ms);
                }
            }
        }
    }

    fn is_player(&self, id: PeerId) -> bool {
        self.ids
            .get(&id)
            .is_some_and(|&k| self.peers[k].role == Role::Player)
    }

    fn run_until(&mut self, until_ms: u64) {
        while self.now < until_ms {
            self.step();
        }
    }

    fn players_connected(&self) -> bool {
        self.peers
            .iter()
            .filter(|p| p.role == Role::Player)
            .all(|p| p.client.is_connected())
    }

    fn players_missed(&self) -> u64 {
        self.server
            .peer_rows()
            .iter()
            .filter(|r| self.is_player(PeerId(r.id)))
            .map(|r| r.missed_input_ticks)
            .sum()
    }

    fn players_left(&self) -> Vec<(usize, Vec<(u64, DisconnectReason)>)> {
        self.left
            .iter()
            .filter(|(k, _)| self.peers[**k].role == Role::Player)
            .map(|(k, v)| (*k, v.clone()))
            .collect()
    }

    fn players(&self) -> usize {
        self.peers.iter().filter(|p| p.role == Role::Player).count()
    }
}

fn p95<T: Copy + PartialOrd>(v: &[T]) -> T {
    assert!(!v.is_empty(), "no samples");
    let mut v = v.to_vec();
    v.sort_by(|a, b| a.partial_cmp(b).expect("ordered"));
    v[(v.len() * 95 / 100).min(v.len() - 1)]
}

/// A flooder that keeps rejoining from one address, next to one player, under `abuse`.
fn rejoin_run(abuse: AbusePolicy) -> Rig {
    let mut r = rig(&[Role::Player, Role::Rejoiner], abuse, Some(2_000), false);
    r.run_until(1_500);
    assert!(r.peers.iter().all(|p| p.client.is_connected()), "both joined");
    r.run_until(16_000);
    r
}

#[test]
fn a_flooder_that_keeps_rejoining_is_banned_on_its_third_removal() {
    let r = rejoin_run(AbusePolicy::default());
    let removals = r.left.get(&1).cloned().unwrap_or_default();
    println!(
        "rejoiner: joins {}, removals {removals:?}, bans {:?}, ends {:?}, totals {:?}",
        r.joined.get(&1).copied().unwrap_or(0),
        r.bans,
        r.peers[1].ends,
        r.server.totals()
    );
    assert_eq!(r.bans.len(), 1, "one ban: {:?}", r.bans);
    let (addr, reason, ban_s) = r.bans[0];
    assert_eq!(addr.ip(), client_addr(1, 0).ip());
    assert_eq!(reason, DisconnectReason::Flood);
    assert_eq!(ban_s, AbusePolicy::default().ban_s);
    assert_eq!(
        r.joined.get(&1).copied(),
        Some(3),
        "joined three times, then refused"
    );
    assert!(
        r.peers[1].ends.iter().any(|e| matches!(
            e,
            ClientEnd::Denied {
                reason: DenyReason::Banned,
                ..
            }
        )),
        "the join after the ban was refused with banned: {:?}",
        r.peers[1].ends
    );
    let totals = r.server.totals();
    assert_eq!((totals.abuse_strikes, totals.abuse_bans), (3, 1));
    assert!(r.server.is_ip_banned(client_addr(1, 0).ip()));
    assert_eq!(r.server.abuse_bans().len(), 1);
    assert!(
        r.server.session().bans().is_empty(),
        "the host's ban list is the host's"
    );
    assert!(
        r.players_left().is_empty(),
        "the player stayed: {:?}",
        r.players_left()
    );
}

#[test]
fn with_the_policy_off_the_rejoining_flooder_is_never_refused() {
    // The behavior before the policy existed: every removal is followed by a new seat.
    let r = rejoin_run(AbusePolicy::off());
    let joins = r.joined.get(&1).copied().unwrap_or(0);
    println!("policy off: joins {joins}, totals {:?}", r.server.totals());
    assert!(r.bans.is_empty());
    assert!(joins >= 4, "joined again after every removal: {joins}");
    assert_eq!(r.server.totals().abuse_bans, 0);
    assert!(r.server.totals().abuse_strikes >= 3, "removals are still counted");
}

#[test]
fn an_input_speeder_moves_neither_the_server_tick_nor_the_player() {
    let run = |speeder: bool| {
        let roles = [Role::Player, if speeder { Role::Speeder } else { Role::Player }];
        let mut r = rig(&roles, AbusePolicy::default(), Some(2_000), false);
        r.run_until(1_500);
        assert!(r.peers.iter().all(|p| p.client.is_connected()), "both joined");
        r.run_until(2_000);
        let (missed0, tick0) = (r.players_missed(), r.server.driver().tick());
        r.run_until(10_000);
        (r.players_missed() - missed0, r.server.driver().tick() - tick0, r)
    };
    let (control_missed, control_ticks, _) = run(false);
    let (missed, ticks, r) = run(true);
    let totals = r.server.totals();
    println!(
        "speeder: ticks {ticks} vs {control_ticks}; missed {missed} vs {control_missed}; totals {totals:?}"
    );
    assert_eq!(ticks, control_ticks, "the server tick runs at its own rate");
    assert!(
        missed <= control_missed + control_ticks / 100,
        "the player's missed input ticks: {missed} vs control {control_missed}"
    );
    assert!(totals.inputs_too_far_ahead > 0, "the far inputs were refused");
    assert!(
        r.players_left().is_empty(),
        "the player stayed: {:?}",
        r.players_left()
    );
}

#[test]
fn a_spoofed_join_flood_is_no_amplifier_and_no_one_notices() {
    let mut r = rig(&[Role::Player; 4], AbusePolicy::default(), Some(2_000), true);
    r.run_until(1_500);
    assert!(r.players_connected(), "players joined");
    r.run_until(2_000);
    let missed0 = r.players_missed();
    r.run_until(7_000);
    let missed = r.players_missed() - missed0;
    let spoof = r.spoof.as_ref().expect("spoofing");
    let totals = r.server.totals();
    println!(
        "spoof: {} forged requests, {} bytes in, {} bytes back; players missed {missed}; totals {totals:?}",
        spoof.sent, spoof.sent_bytes, spoof.back_bytes
    );
    assert!(spoof.sent >= 100_000, "the flood ran");
    assert!(
        spoof.back_bytes <= spoof.sent_bytes,
        "the server sent forged sources {} bytes for {} they sent",
        spoof.back_bytes,
        spoof.sent_bytes
    );
    // 150 ticks x 4 players: at most one missed input tick in a hundred.
    assert!(missed <= 6, "players missed {missed} input ticks");
    assert!(
        r.players_left().is_empty(),
        "no player left: {:?}",
        r.players_left()
    );
    assert_eq!(totals.abuse_strikes, 0, "unattributed traffic strikes no one");
}

/// The mixed run: 32 players plus 4 more players (control) or 4 hostile clients and a spoofed join
/// flood. Returns missed input ticks over the window, ticks in it, and the rig.
fn mixed_run(hostile: bool) -> (u64, u64, Rig) {
    const HOSTILE_AT: u64 = 4_000;
    const END: u64 = 16_000;
    let mut roles = vec![Role::Player; 32];
    if hostile {
        roles.extend([
            Role::Flooder,
            Role::MalformedStream,
            Role::Speeder,
            Role::Rejoiner,
        ]);
    } else {
        roles.extend([Role::Player; 4]);
    }
    let mut r = rig(&roles, AbusePolicy::default(), Some(HOSTILE_AT), hostile);
    r.run_until(3_500);
    assert!(r.peers.iter().all(|p| p.client.is_connected()), "everyone joined");
    r.run_until(HOSTILE_AT);
    let (missed0, tick0) = (r.players_missed(), r.server.driver().tick());
    r.run_until(END);
    (r.players_missed() - missed0, r.server.driver().tick() - tick0, r)
}

#[test]
fn thirty_two_players_next_to_four_hostile_clients_notice_nothing() {
    let (control_missed, control_ticks, control) = mixed_run(false);
    let (missed, ticks, mixed) = mixed_run(true);
    assert!(
        control.players_left().is_empty(),
        "control: {:?}",
        control.players_left()
    );
    assert!(
        mixed.players_left().is_empty(),
        "mixed: no player left: {:?}",
        mixed.players_left()
    );
    let control_rate = control_missed as f64 / (control_ticks as f64 * control.players() as f64);
    let rate = missed as f64 / (ticks as f64 * mixed.players() as f64);
    let (control_rtt, rtt) = (p95(&control.rtt), p95(&mixed.rtt));
    let (control_age, age) = (p95(&control.update_age), p95(&mixed.update_age));
    println!(
        "mixed: missed {rate:.4} vs {control_rate:.4}; RTT p95 {rtt:.1} vs {control_rtt:.1} ms; update age p95 {age} vs {control_age} ms; bans {:?}; totals {:?}",
        mixed.bans,
        mixed.server.totals()
    );
    // Bars: missed input ticks within one in a hundred of the control, RTT p95 within 20 ms
    // (the flood bar of spec 120 § 11.3), update age p95 within one 30 Hz tick plus one client
    // step.
    assert!(
        rate <= control_rate + 0.01,
        "missed input ticks {rate:.4} vs {control_rate:.4}"
    );
    assert!(
        rtt <= control_rtt + 20.0,
        "RTT p95 {rtt:.1} vs {control_rtt:.1} ms"
    );
    assert!(
        age <= control_age + 34 + CLIENT_EVERY_MS,
        "update age p95 {age} vs {control_age} ms"
    );
    // The hostile clients were dealt with: the flooder, the malformed stream and the rejoiner
    // removed; the rejoiner's address banned.
    for (k, why) in [
        (32, DisconnectReason::Flood),
        (33, DisconnectReason::MalformedPacket),
    ] {
        let left = mixed.left.get(&k).cloned().unwrap_or_default();
        assert!(
            left.iter().any(|&(_, r)| r == why),
            "hostile {k} removed with {why:?}: {left:?}"
        );
    }
    assert!(
        mixed
            .bans
            .iter()
            .any(|(a, _, _)| a.ip() == client_addr(35, 0).ip()),
        "the rejoiner was banned: {:?}",
        mixed.bans
    );
    let spoof = mixed.spoof.as_ref().expect("spoofing");
    assert!(spoof.back_bytes <= spoof.sent_bytes, "no amplification");
    assert_eq!(ticks, control_ticks, "the server kept its tick rate");
}
