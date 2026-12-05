// SPDX-License-Identifier: MPL-2.0
//! Many players behind one address (ADR-10900): the lobby hub process with the shipped `hub.toml`
//! lets 40 players behind one carrier-grade NAT address join a lobby and play, while one flooding
//! client behind that same address, with or without a player key, is still held to its own limit.
//!
//! In-process loopback through `HubProcess` (the `regia-lobby-hub` process's core) and the real
//! `HubLobbyBackend` clients; time is the test clock (10 ms steps); nothing sleeps.

use std::net::{IpAddr, SocketAddr};

use regia_net::crypto::{PlayerIdentity, ServerIdentity, ServerKey};
use regia_net::lobby::hub::{
    DEFAULT_HUB_TOML, HubClientConfig, HubClock, HubEvent, HubFile, HubLimits, HubLinkState, HubLobbyBackend,
    HubMessage, HubProcess, HubRequest, HubWire,
};
use regia_net::lobby::{LobbyBackend, LobbyEvent, LobbyId, LobbyQuery, LobbySpec, LobbyVisibility};
use regia_net::{
    Channel, ClientConfig, ClientEvent, CryptoMode, LinkConfig, LoopbackNet, LoopbackSocket, NetClient,
    RateConfig,
};

const STEP_MS: u64 = 10;
const HUB_ADDR: ([u8; 4], u16) = ([10, 9, 0, 1], 7810);
/// One carrier-grade NAT address (RFC 6598 shared space) every player sits behind.
const NAT_IP: [u8; 4] = [100, 64, 12, 34];
/// Players behind [`NAT_IP`] (a LAN party).
const PLAYERS: usize = 40;

struct Rig {
    net: LoopbackNet,
    process: HubProcess<LoopbackSocket>,
    key: ServerKey,
    clock: HubClock,
    now: u64,
    next_port: u16,
}

struct Player {
    backend: HubLobbyBackend<LoopbackSocket>,
    events: Vec<LobbyEvent>,
    lists_sent: usize,
    joining: bool,
}

impl Player {
    fn connected(&self) -> bool {
        self.backend.link_state() == HubLinkState::Connected
    }

    fn lists_ok(&self) -> usize {
        self.events
            .iter()
            .filter(|e| matches!(e, LobbyEvent::List { result: Ok(_), .. }))
            .count()
    }

    fn entered(&self) -> Option<LobbyId> {
        self.events.iter().find_map(|e| match e {
            LobbyEvent::Created { result: Ok(id), .. } | LobbyEvent::Entered { result: Ok(id), .. } => {
                Some(*id)
            }
            _ => None,
        })
    }
}

/// A raw hub endpoint: the requests a hostile client sends, and what it was sent.
struct RawPeer {
    link: NetClient<HubWire, LoopbackSocket>,
    events: Vec<HubEvent>,
    sent: u64,
    /// Events before this index are from before the flood (not counted).
    mark: usize,
}

impl RawPeer {
    fn pump(&mut self, now: u64) {
        self.link.update(now);
        while let Some(e) = self.link.poll_event() {
            if let ClientEvent::Message {
                message: HubMessage::Event(ev),
                ..
            } = e
            {
                self.events.push(ev);
            }
        }
    }

    fn send(&mut self, rq: HubRequest) {
        // A full reliable queue is the flooder's own problem: what it could not send is not counted.
        if self
            .link
            .send(Channel::GAME_RPC, &HubMessage::Request(rq))
            .is_ok()
        {
            self.sent += 1;
        }
    }

    fn welcomed(&self) -> bool {
        self.events.iter().any(|e| matches!(e, HubEvent::Welcome { .. }))
    }

    /// Starts counting: what was sent and received so far is not part of the flood.
    fn start_count(&mut self) {
        self.sent = 0;
        self.mark = self.events.len();
    }

    fn lists_answered(&self) -> u64 {
        self.events[self.mark..]
            .iter()
            .filter(|e| matches!(e, HubEvent::ListDone { .. }))
            .count() as u64
    }

    fn refused(&self, code: &str) -> u64 {
        self.events[self.mark..]
            .iter()
            .filter(|e| matches!(e, HubEvent::Refused { code: c } if c == code))
            .count() as u64
    }
}

impl Rig {
    /// The hub process with `file`, as `regia-lobby-hub` builds it.
    fn new(file: &HubFile) -> Self {
        let net = LoopbackNet::new();
        let identity = ServerIdentity::generate().expect("random");
        let key = identity.public();
        let process = HubProcess::new(
            net.bind(SocketAddr::from(HUB_ADDR)).expect("bind"),
            identity,
            file,
        );
        Self {
            net,
            process,
            key,
            clock: HubClock::manual(0),
            now: 0,
            next_port: 20_000,
        }
    }

    /// A player behind `ip` (a new NAT port each).
    fn player(&mut self, ip: [u8; 4], handle: &str) -> Player {
        self.next_port += 1;
        let socket = self
            .net
            .bind(SocketAddr::from((ip, self.next_port)))
            .expect("bind");
        let backend = HubLobbyBackend::connect(
            socket,
            SocketAddr::from(HUB_ADDR),
            HubClientConfig {
                handle: handle.into(),
                server_key: Some(self.key),
                clock: self.clock.clone(),
                ..HubClientConfig::default()
            },
        )
        .expect("pinned");
        Player {
            backend,
            events: Vec::new(),
            lists_sent: 0,
            joining: false,
        }
    }

    /// A raw endpoint behind `ip` with the transport's own pacing off (a scripted flooder).
    fn raw(&mut self, ip: [u8; 4]) -> RawPeer {
        self.next_port += 1;
        let link = NetClient::connect(
            self.net
                .bind(SocketAddr::from((ip, self.next_port)))
                .expect("bind"),
            SocketAddr::from(HUB_ADDR),
            ClientConfig {
                crypto: CryptoMode::Required,
                server_key: Some(self.key),
                link: LinkConfig {
                    rate: RateConfig {
                        enabled: false,
                        ..RateConfig::default()
                    },
                    message_caps: false,
                    ..LinkConfig::default()
                },
                ..ClientConfig::default()
            },
            &(),
        )
        .expect("fits");
        RawPeer {
            link,
            events: Vec::new(),
            sent: 0,
            mark: 0,
        }
    }

    fn step(&mut self, players: &mut [Player], raws: &mut [&mut RawPeer]) {
        self.now += STEP_MS;
        self.clock.set_ms(self.now);
        for p in players.iter_mut() {
            let events = p.backend.poll();
            p.events.extend(events);
        }
        for r in raws.iter_mut() {
            r.pump(self.now);
        }
        self.process.update(self.now);
        for p in players.iter_mut() {
            let events = p.backend.poll();
            p.events.extend(events);
        }
        for r in raws.iter_mut() {
            r.pump(self.now);
        }
    }
}

/// What one LAN party left behind.
struct Party {
    rig: Rig,
    players: Vec<Player>,
}

impl Party {
    fn connected(&self) -> usize {
        self.players.iter().filter(|p| p.connected()).count()
    }

    fn in_lobby(&self) -> usize {
        let Some(lobby) = self.players[0].entered() else {
            return 0;
        };
        self.players[0]
            .backend
            .lobby(lobby)
            .map_or(0, |info| info.members.len())
    }

    fn refused(&self, code: &str) -> u64 {
        self.rig.process.report().refused.get(code).copied().unwrap_or(0)
    }
}

/// [`PLAYERS`] players behind [`NAT_IP`] connect at the same moment, the first creates a public
/// lobby, every other lists until it sees it and joins, then everyone plays for `play_ms`: a
/// directory list every 250 ms, a ready flag every second and a chat line every 2 s (about 200
/// requests a second from the one address, besides heartbeats). `limits` replaces the shipped
/// `hub.toml` limits when given. `raws` run alongside (flooders behind the same address).
fn lan_party(limits: Option<HubLimits>, play_ms: u64) -> Party {
    let file = HubFile::from_toml(DEFAULT_HUB_TOML).expect("the shipped hub.toml");
    let mut rig = Rig::new(&file);
    if let Some(limits) = limits {
        rig.process.host_mut().set_limits(limits);
    }
    lan_party_on(rig, play_ms, &mut [], false)
}

/// [`lan_party`] on `rig`, with `raws` stepped alongside; with `flood`, each raw peer that holds a
/// session sends four lists every step (400 a second).
fn lan_party_on(mut rig: Rig, play_ms: u64, raws: &mut [&mut RawPeer], flood: bool) -> Party {
    let mut players: Vec<Player> = (0..PLAYERS)
        .map(|i| rig.player(NAT_IP, &format!("p{i:02}")))
        .collect();
    // Connect phase: 2 s of test clock (the handshakes, then each hello).
    for _ in 0..200 {
        rig.step(&mut players, raws);
    }
    if players[0].connected() {
        players[0]
            .backend
            .create(&LobbySpec {
                visibility: LobbyVisibility::Public,
                max_members: PLAYERS as u32,
                joinable: true,
                ..LobbySpec::default()
            })
            .expect("create");
    }
    let steps = play_ms / STEP_MS;
    for step in 0..steps {
        let t = step * STEP_MS;
        for (i, p) in players.iter_mut().enumerate() {
            if !p.connected() {
                continue;
            }
            // Spread the players over the period, as real clients are.
            let phase = (i as u64 * 7) % 25;
            if (step + phase).is_multiple_of(25) {
                p.backend.request_list(&LobbyQuery::default()).expect("list");
                p.lists_sent += 1;
            }
            match p.entered() {
                Some(lobby) => {
                    if (step + phase).is_multiple_of(100) {
                        let _ = p.backend.set_member_data(
                            lobby,
                            "ready",
                            Some(if (t / 1_000).is_multiple_of(2) { "1" } else { "0" }),
                        );
                    }
                    if (step + phase * 3).is_multiple_of(200) {
                        let _ = p.backend.send_chat(lobby, "gg");
                    }
                }
                None if i > 0 => {
                    let open = p.events.iter().rev().find_map(|e| match e {
                        LobbyEvent::List { result: Ok(list), .. } => list.first().map(|l| l.id),
                        _ => None,
                    });
                    if let Some(lobby) = open
                        && !p.joining
                    {
                        p.joining = p.backend.join(lobby).is_ok();
                    }
                }
                None => {}
            }
        }
        if flood {
            for r in raws.iter_mut() {
                if !r.welcomed() {
                    continue;
                }
                for _ in 0..4 {
                    r.send(HubRequest::List {
                        request: 0,
                        dir_gen: 0,
                        presence_gen: 0,
                    });
                }
            }
        }
        rig.step(&mut players, raws);
    }
    // Let the last answers arrive.
    for _ in 0..100 {
        rig.step(&mut players, raws);
    }
    Party { rig, players }
}

/// The shipped defaults (ADR-10900): 40 players behind one address connect at once, all 40 enter
/// one lobby, every directory list each of them sent is answered, and the gate refuses nothing.
///
/// The control run puts v1's flat limits back (30 requests a second per address, and the game
/// server's 8 connections per address on the hub endpoint) and shows the failure: most players
/// cannot even connect, and the gate refuses the ones that do.
#[test]
fn forty_players_behind_one_address_join_and_play() {
    let party = lan_party(None, 10_000);
    assert_eq!(party.connected(), PLAYERS, "every player holds a session");
    assert_eq!(party.in_lobby(), PLAYERS, "every player entered the one lobby");
    for (i, p) in party.players.iter().enumerate() {
        assert!(p.lists_sent >= 30, "player {i} played: {} lists", p.lists_sent);
        assert_eq!(p.lists_ok(), p.lists_sent, "player {i}: every list answered");
        assert_eq!(p.backend.last_error(), None, "player {i} was refused nothing");
    }
    assert_eq!(party.refused("hub_address_rate_limited"), 0);
    assert_eq!(party.refused("hub_identity_rate_limited"), 0);
    let nat = IpAddr::from(NAT_IP);
    let gate = party.rig.process.host().gate();
    assert_eq!(gate.keys_behind(nat), PLAYERS, "every player's key counts");
    assert_eq!(gate.address_allowance(nat), 30 + 20 * PLAYERS as u32);

    let v1_flat = HubLimits {
        per_address_per_sec: 30,
        per_identity_per_sec: 20,
        per_address_ceiling_per_sec: 30,
        peers_per_address: 8,
        ..HubLimits::default()
    };
    let control = lan_party(Some(v1_flat), 10_000);
    assert!(
        control.connected() <= 8,
        "v1 limits: only 8 connections per address ({} connected)",
        control.connected()
    );
    assert!(
        control.refused("hub_address_rate_limited") > 0,
        "v1 limits: the 8 that connect are throttled ({:?})",
        control.rig.process.report().refused
    );
}

/// One client behind the shared address floods lists at 400 a second while the 40 players play,
/// once with a proven player key and once with none. The keyed flooder is held to its key's 20 a
/// second, the anonymous one to the address base of 30 a second (within one window of slack per
/// started second, as the sliding window allows), and none of the 40 honest players is refused.
#[test]
fn a_flooder_behind_the_shared_address_is_still_throttled() {
    let file = HubFile::from_toml(DEFAULT_HUB_TOML).expect("the shipped hub.toml");
    let limits = file.limits;
    let (party, keyed, anonymous, span_ms) = lan_party_with_flooders(8_000);
    assert_eq!(party.connected(), PLAYERS, "every honest player holds a session");
    for (i, p) in party.players.iter().enumerate() {
        assert_eq!(
            p.backend.last_error(),
            None,
            "honest player {i} was refused nothing"
        );
        assert_eq!(p.lists_ok(), p.lists_sent, "player {i}: every list answered");
    }
    let windows = span_ms / 1_000 + 1;
    assert!(keyed.sent > 2_000, "the keyed flooder flooded: {}", keyed.sent);
    assert!(
        anonymous.sent > 2_000,
        "the anonymous flooder flooded: {}",
        anonymous.sent
    );
    let keyed_bound = u64::from(limits.per_identity_per_sec) * windows;
    assert!(
        keyed.lists_answered() <= keyed_bound,
        "keyed flooder: {} lists answered in {span_ms} ms (bound {keyed_bound})",
        keyed.lists_answered()
    );
    assert!(keyed.refused("hub_identity_rate_limited") > 0);
    let anon_bound = u64::from(limits.per_address_per_sec) * windows;
    assert!(
        anonymous.lists_answered() <= anon_bound,
        "anonymous flooder: {} lists answered in {span_ms} ms (bound {anon_bound})",
        anonymous.lists_answered()
    );
    assert!(anonymous.refused("hub_address_rate_limited") > 0);
}

/// [`lan_party`] with a keyed and an anonymous raw flooder behind [`NAT_IP`], both holding a
/// session before the play phase. Returns the party, the two flooders and the flood's span in ms.
fn lan_party_with_flooders(play_ms: u64) -> (Party, RawPeer, RawPeer, u64) {
    let file = HubFile::from_toml(DEFAULT_HUB_TOML).expect("the shipped hub.toml");
    let mut rig = Rig::new(&file);
    let mut keyed = rig.raw(NAT_IP);
    let mut anonymous = rig.raw(NAT_IP);
    let player_key = PlayerIdentity::generate().expect("random");
    let mut hello_keyed = false;
    let mut hello_anon = false;
    for _ in 0..300 {
        if !hello_keyed
            && keyed.link.is_connected()
            && let Some(hash) = keyed.link.handshake_hash()
        {
            let proof = player_key.prove(&rig.key, &hash).expect("proof");
            keyed.send(HubRequest::Hello {
                handle: "flood-k".into(),
                proof,
            });
            hello_keyed = true;
        }
        if !hello_anon && anonymous.link.is_connected() {
            anonymous.send(HubRequest::Hello {
                handle: "flood-a".into(),
                proof: Vec::new(),
            });
            hello_anon = true;
        }
        rig.step(&mut [], &mut [&mut keyed, &mut anonymous]);
        if keyed.welcomed() && anonymous.welcomed() {
            break;
        }
    }
    assert!(
        keyed.welcomed() && anonymous.welcomed(),
        "both flooders hold a session"
    );
    keyed.start_count();
    anonymous.start_count();
    let start = rig.now;
    let party = lan_party_on(rig, play_ms, &mut [&mut keyed, &mut anonymous], true);
    let span = party.rig.now - start;
    (party, keyed, anonymous, span)
}
