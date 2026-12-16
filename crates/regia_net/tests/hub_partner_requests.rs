// SPDX-License-Identifier: MPL-2.0
//! Engine requests R60, R61 and R75 on the self-hosted lobby hub (ADR-11065), end to end over
//! an in-process loopback hub. Time is the test clock (a manual clock stepped by 10 ms); nothing
//! sleeps and nothing reads the wall clock, except the one blocking `list_once` test, which only
//! checks the answer.
//!
//! - R60: `HubLobbyBackend::close`, the goodbye on drop, `HubLobbyBackend::goodbye`, and the
//!   session-free `ListOnce` (`HubListOnce`, `HubLobbyBackend::list_once`).
//! - R61: presence rows only to watchers (`PresencePolicy::OnRequest`), the flush interval
//!   (`HubSettings::flush_ms`): counted with 500+ browsing sessions.
//! - R75: `HubHost::set_request_policy`: refusals before any mutation or publication, including
//!   hostile sequences.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use regia_net::crypto::{ServerIdentity, ServerKey};
use regia_net::lobby::hub::{
    GameProtocolPolicy, HubClientConfig, HubClock, HubError, HubEvent, HubHost, HubLimits, HubLinkState,
    HubListOnce, HubLobbyBackend, HubMessage, HubPolicyError, HubRequest, HubRequestContext, HubRequestView,
    HubServer, HubSettings, HubWire, LIST_ONCE_LINGER_MS, PresencePolicy,
};
use regia_net::lobby::{
    Compare, LobbyBackend, LobbyError, LobbyEvent, LobbyId, LobbyQuery, LobbySpec, LobbyVisibility, MemberId,
    StringFilter,
};
use regia_net::{Channel, ClientConfig, ClientEvent, CryptoMode, LoopbackNet, LoopbackSocket, NetClient};

const STEP_MS: u64 = 10;
const HUB_ADDR: ([u8; 4], u16) = ([10, 9, 0, 1], 7810);

struct Rig {
    net: LoopbackNet,
    host: HubHost<LoopbackSocket>,
    key: ServerKey,
    clock: HubClock,
    now: u64,
    next_port: u16,
}

struct Peer {
    backend: HubLobbyBackend<LoopbackSocket>,
    events: Vec<LobbyEvent>,
}

impl Rig {
    fn new(settings: HubSettings) -> Self {
        let net = LoopbackNet::new();
        let identity = ServerIdentity::from_private([0x42; 32]).expect("curve");
        let key = identity.public();
        let host = HubHost::new(
            net.bind(SocketAddr::from(HUB_ADDR)).expect("bind"),
            identity,
            settings,
        );
        Self {
            net,
            host,
            key,
            clock: HubClock::manual(0),
            now: 0,
            next_port: 5000,
        }
    }

    fn socket(&mut self) -> LoopbackSocket {
        self.next_port += 1;
        // Different addresses so the per-address gate and peer cap are not the subject.
        let [hi, lo] = self.next_port.to_be_bytes();
        self.net
            .bind(SocketAddr::from(([10, 9, hi, lo], 4000)))
            .expect("bind")
    }

    fn config(&self, handle: &str) -> HubClientConfig {
        HubClientConfig {
            handle: handle.into(),
            server_key: Some(self.key),
            clock: self.clock.clone(),
            ..HubClientConfig::default()
        }
    }

    fn client_with(&mut self, config: HubClientConfig) -> Peer {
        let socket = self.socket();
        let backend = HubLobbyBackend::connect(socket, SocketAddr::from(HUB_ADDR), config).expect("pinned");
        let mut peer = Peer {
            backend,
            events: Vec::new(),
        };
        self.run(&mut [&mut peer], |p| p[0].backend.local_member().is_some());
        peer
    }

    fn client(&mut self, handle: &str) -> Peer {
        let config = self.config(handle);
        self.client_with(config)
    }

    fn step(&mut self, peers: &mut [&mut Peer]) {
        self.now += STEP_MS;
        self.clock.set_ms(self.now);
        for p in peers.iter_mut() {
            let events = p.backend.poll();
            p.events.extend(events);
        }
        self.host.update(self.now);
        for p in peers.iter_mut() {
            let events = p.backend.poll();
            p.events.extend(events);
        }
    }

    fn steps(&mut self, peers: &mut [&mut Peer], n: u32) {
        for _ in 0..n {
            self.step(peers);
        }
    }

    /// Steps until `done` holds; fails after 500 steps (5 s of test clock).
    fn run(&mut self, peers: &mut [&mut Peer], mut done: impl FnMut(&mut [&mut Peer]) -> bool) {
        for _ in 0..500 {
            if done(peers) {
                return;
            }
            self.step(peers);
        }
        panic!("the condition did not hold within 500 steps");
    }

    /// Drives a `HubListOnce` against the hub until it answers.
    fn list_once(
        &mut self,
        query: &LobbyQuery,
        peers: &mut [&mut Peer],
    ) -> Result<Vec<regia_net::lobby::hub::HubLobbyCard>, HubError> {
        let socket = self.socket();
        let config = self.config("");
        let mut once =
            HubListOnce::start(socket, SocketAddr::from(HUB_ADDR), &config, query, 5_000).expect("start");
        for _ in 0..600 {
            once.pump(self.now);
            if let Some(result) = once.take_result() {
                // Let the goodbye arrive.
                self.steps(peers, 3);
                return result;
            }
            self.step(peers);
        }
        panic!("list_once did not finish");
    }

    fn peers(&self) -> usize {
        self.host.server().session().peers().count()
    }
}

fn created(p: &Peer) -> Option<Result<LobbyId, LobbyError>> {
    p.events.iter().find_map(|e| match e {
        LobbyEvent::Created { result, .. } => Some(result.clone()),
        _ => None,
    })
}

fn spec(pairs: &[(&str, &str)]) -> LobbySpec {
    LobbySpec {
        visibility: LobbyVisibility::Public,
        max_members: 8,
        joinable: true,
        data: pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect(),
    }
}

fn create(rig: &mut Rig, owner: &mut Peer, pairs: &[(&str, &str)]) -> Result<LobbyId, LobbyError> {
    owner.events.clear();
    owner.backend.create(&spec(pairs)).expect("sent");
    rig.run(&mut [&mut *owner], |p| created(p[0]).is_some());
    created(owner).expect("answered")
}

fn partner_policy() -> GameProtocolPolicy {
    GameProtocolPolicy {
        game_key: "regia.game".into(),
        game: "partner-game".into(),
        protocol_key: "regia.protocol".into(),
        allowed: vec!["17".into()],
        other_games: false,
        text: Some(|v| {
            !v.chars()
                .any(|c| c.is_control() || matches!(c, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))
        }),
    }
}

const GOOD: &[(&str, &str)] = &[
    ("regia.game", "partner-game"),
    ("regia.protocol", "17"),
    ("name", "Ice Station"),
];

// ---- R60 --------------------------------------------------------------------------------------

/// `close` sends the goodbye: the hub drops the session, its presence row and its lobby seat at
/// once, not after the 30 s idle timeout. Dropping a backend does the same.
#[test]
fn close_and_drop_end_the_hub_session_at_once() {
    let mut rig = Rig::new(HubSettings::default());
    let mut owner = rig.client("owner");
    let browser = rig.client("browser");
    let dropped = rig.client("dropped");
    assert_eq!(rig.host.core().players().len(), 3);
    let lobby = create(&mut rig, &mut owner, GOOD).expect("lobby");
    browser.backend.close();
    drop(dropped);
    // 100 ms of test clock: far under the idle timeout.
    rig.steps(&mut [&mut owner], 10);
    let players = rig.host.core().players();
    assert_eq!(players.len(), 1, "{players:?}");
    assert_eq!(rig.host.report().load.goodbyes, 2);
    assert_eq!(rig.peers(), 1, "the endpoint dropped both links");
    assert!(rig.host.core().lobby_info(lobby).is_some());
}

/// `goodbye` on a shared backend ends the link with `hub_closed`; held lobbies report `Left` and the
/// owner's lobby is handed over (or deleted) on the hub at once.
#[test]
fn goodbye_ends_a_shared_backend_and_leaves_its_lobby() {
    let mut rig = Rig::new(HubSettings::default());
    let mut owner = rig.client("owner");
    let mut other = rig.client("other");
    let lobby = create(&mut rig, &mut owner, GOOD).expect("lobby");
    other.backend.join(lobby).expect("sent");
    rig.run(&mut [&mut other], |p| p[0].backend.still_in(lobby));
    owner.backend.goodbye();
    assert_eq!(
        owner.backend.link_state(),
        HubLinkState::Ended("hub_closed".into())
    );
    assert!(
        owner
            .backend
            .poll()
            .iter()
            .any(|e| matches!(e, LobbyEvent::Left { lobby: l, .. } if *l == lobby))
    );
    assert_eq!(owner.backend.create(&spec(GOOD)), Err(LobbyError::Unavailable));
    rig.steps(&mut [&mut other], 10);
    let info = rig.host.core().lobby_info(lobby).expect("still there");
    assert_eq!(info.members.len(), 1);
    assert_eq!(
        Some(info.owner),
        other.backend.local_member(),
        "the remaining member owns it"
    );
    owner.backend.goodbye();
}

/// The session-free list: the cards matching the query, no session, no presence row, and the link
/// is gone right after (the client's goodbye).
#[test]
fn list_once_answers_without_a_session_or_presence_row() {
    let mut rig = Rig::new(HubSettings::default());
    let mut owner = rig.client("owner");
    let mut owner2 = rig.client("owner2");
    let duel = create(&mut rig, &mut owner, &[("mode", "duel")]).expect("lobby");
    create(&mut rig, &mut owner2, &[("mode", "raid")]).expect("lobby");
    let generation_before = rig.host.core().generations();
    let query = LobbyQuery {
        strings: vec![StringFilter {
            key: "mode".into(),
            value: "duel".into(),
            op: Compare::Eq,
        }],
        ..LobbyQuery::default()
    };
    let cards = rig
        .list_once(&query, &mut [&mut owner, &mut owner2])
        .expect("cards");
    assert_eq!(cards.iter().map(|c| c.id).collect::<Vec<_>>(), vec![duel]);
    assert_eq!(cards[0].data.get("mode").map(String::as_str), Some("duel"));
    assert_eq!(rig.host.core().players().len(), 2, "no session for the list");
    assert_eq!(
        rig.host.core().generations(),
        generation_before,
        "no presence change"
    );
    assert_eq!(rig.peers(), 2, "the list's link is gone");
    assert_eq!(rig.host.report().load.list_once, 1);
    // Every listed card, with no query.
    let all = rig
        .list_once(&LobbyQuery::default(), &mut [&mut owner, &mut owner2])
        .expect("cards");
    assert_eq!(all.len(), 2);
}

fn raw_link_from(rig: &mut Rig, addr: SocketAddr) -> NetClient<HubWire, LoopbackSocket> {
    let socket = rig.net.bind(addr).expect("bind");
    let mut raw = NetClient::connect(
        socket,
        SocketAddr::from(HUB_ADDR),
        ClientConfig {
            crypto: CryptoMode::Required,
            server_key: Some(rig.key),
            ..ClientConfig::default()
        },
        &(),
    )
    .expect("connect");
    for _ in 0..500 {
        if raw.is_connected() {
            return raw;
        }
        rig.now += STEP_MS;
        raw.update(rig.now);
        rig.host.update(rig.now);
    }
    panic!("the handshake did not finish");
}

fn raw_link(rig: &mut Rig) -> NetClient<HubWire, LoopbackSocket> {
    rig.next_port += 1;
    let [hi, lo] = rig.next_port.to_be_bytes();
    raw_link_from(rig, SocketAddr::from(([10, 9, hi, lo], 4000)))
}

fn pump_raw(rig: &mut Rig, raw: &mut NetClient<HubWire, LoopbackSocket>, steps: u32) -> Vec<HubEvent> {
    let mut out = Vec::new();
    for _ in 0..steps {
        rig.now += STEP_MS;
        raw.update(rig.now);
        rig.host.update(rig.now);
        while let Some(e) = raw.poll_event() {
            if let ClientEvent::Message {
                message: HubMessage::Event(ev),
                ..
            } = e
            {
                out.push(ev);
            }
        }
    }
    out
}

/// One `ListOnce` per link; a client that never says goodbye is dropped after the linger, long
/// before the idle timeout; it never gets a session.
#[test]
fn list_once_is_once_per_link_and_a_silent_link_is_dropped_after_the_linger() {
    let mut rig = Rig::new(HubSettings::default());
    let mut raw = raw_link(&mut rig);
    let once = HubMessage::Request(HubRequest::ListOnce { request: 5 });
    raw.send(Channel::GAME_RPC, &once).expect("send");
    raw.send(
        Channel::GAME_RPC,
        &HubMessage::Request(HubRequest::ListOnce { request: 6 }),
    )
    .expect("send");
    let events = pump_raw(&mut rig, &mut raw, 5);
    assert!(
        events
            .iter()
            .any(|e| matches!(e, HubEvent::ListDone { request: 5 })),
        "{events:?}"
    );
    assert!(
        events.iter().any(
            |e| matches!(e, HubEvent::Reply { request: 6, result: Err(code) } if code == "hub_list_once_used")
        ),
        "{events:?}"
    );
    assert!(rig.host.core().players().is_empty());
    let steps = u32::try_from(LIST_ONCE_LINGER_MS / STEP_MS).expect("fits") + 5;
    let _ = pump_raw(&mut rig, &mut raw, steps);
    assert!(!raw.is_connected(), "dropped after the linger");
    assert!(
        LIST_ONCE_LINGER_MS + 50 < HubSettings::default().idle_ms,
        "the linger is far under the idle timeout"
    );
}

/// A `ListOnce` refused by `AdmitGate::admit` does not consume the link's one-shot slot: once the
/// address rate window clears, a retry on the same link is answered, and only a subsequent
/// `ListOnce` after that answer returns `hub_list_once_used` (ADR-11608).
#[test]
fn list_once_admit_refusal_does_not_consume_slot() {
    let mut rig = Rig::new(HubSettings::default());
    let mut owner = rig.client("owner");
    let lobby = create(&mut rig, &mut owner, &[("mode", "duel")]).expect("lobby");
    rig.host.set_limits(HubLimits {
        per_address_per_sec: 1,
        per_address_ceiling_per_sec: 1,
        ..HubLimits::default()
    });
    // Two links from the same IP so the first spends the 1 req/s anonymous budget for that address.
    let mut blocker = raw_link_from(&mut rig, SocketAddr::from(([10, 9, 77, 1], 4001)));
    let mut retrier = raw_link_from(&mut rig, SocketAddr::from(([10, 9, 77, 1], 4002)));
    blocker
        .send(
            Channel::GAME_RPC,
            &HubMessage::Request(HubRequest::ListOnce { request: 1 }),
        )
        .expect("send blocker");
    let blocker_events = pump_raw(&mut rig, &mut blocker, 5);
    assert!(
        blocker_events
            .iter()
            .any(|e| matches!(e, HubEvent::ListDone { request: 1 })),
        "{blocker_events:?}"
    );
    assert_eq!(rig.host.report().load.list_once, 1);

    // Same IP within the 1 s window: refused by AdmitGate::admit.
    retrier
        .send(
            Channel::GAME_RPC,
            &HubMessage::Request(HubRequest::ListOnce { request: 2 }),
        )
        .expect("send rate-limited");
    let refused = pump_raw(&mut rig, &mut retrier, 5);
    assert!(
        refused.iter().any(
            |e| matches!(e, HubEvent::Reply { request: 2, result: Err(code) } if code == "hub_address_rate_limited")
        ),
        "{refused:?}"
    );
    assert_eq!(rig.host.report().load.list_once, 1);

    // Wait past the 1,000 ms rate window on the same link; the refusal did not start linger or spend the slot.
    let _ = pump_raw(&mut rig, &mut retrier, 110);
    assert!(retrier.is_connected(), "refused link stays up until idle timeout");

    retrier
        .send(
            Channel::GAME_RPC,
            &HubMessage::Request(HubRequest::ListOnce { request: 3 }),
        )
        .expect("send retry");
    let answered = pump_raw(&mut rig, &mut retrier, 5);
    assert!(
        answered
            .iter()
            .any(|e| matches!(e, HubEvent::Directory(page) if page.lobbies.iter().any(|c| c.id == lobby))),
        "retry should return the listed lobby card: {answered:?}"
    );
    assert!(
        answered
            .iter()
            .any(|e| matches!(e, HubEvent::ListDone { request: 3 })),
        "retry should finish with ListDone: {answered:?}"
    );
    assert_eq!(rig.host.report().load.list_once, 2);

    // Once the rate window opens again (still before the 2,000 ms linger), a second ListOnce is refused as used.
    let _ = pump_raw(&mut rig, &mut retrier, 110);
    assert!(retrier.is_connected(), "still inside linger window");
    retrier
        .send(
            Channel::GAME_RPC,
            &HubMessage::Request(HubRequest::ListOnce { request: 4 }),
        )
        .expect("send second");
    let second = pump_raw(&mut rig, &mut retrier, 5);
    assert!(
        second.iter().any(
            |e| matches!(e, HubEvent::Reply { request: 4, result: Err(code) } if code == "hub_list_once_used")
        ),
        "second ListOnce after an answer must return hub_list_once_used: {second:?}"
    );

    // After the remaining linger elapses, the answered link is dropped.
    let _ = pump_raw(&mut rig, &mut retrier, 100);
    assert!(!retrier.is_connected(), "dropped after linger");
    drop(owner);
}

/// A `ListOnce` refused by `HubServer::check_list` (the request policy) does not consume the link's
/// one-shot slot — for both session-free and session-backed links: a later valid `ListOnce` on the
/// same link is answered, and only a subsequent `ListOnce` returns `hub_list_once_used` (ADR-11608).
#[test]
fn list_once_policy_refusal_does_not_consume_slot() {
    let mut rig = Rig::new(HubSettings::default());
    let mut owner = rig.client("owner");
    let lobby = create(&mut rig, &mut owner, &[("mode", "duel")]).expect("lobby");
    let allow = Arc::new(AtomicBool::new(false));
    let allow_policy = Arc::clone(&allow);
    rig.host
        .set_request_policy(move |_: &HubRequestContext<'_>, request: &HubRequestView<'_>| {
            if matches!(request, HubRequestView::List) && !allow_policy.load(Ordering::Relaxed) {
                Err(HubPolicyError::new("list_paused"))
            } else {
                Ok(())
            }
        });

    // Session-free link: refused by check_list, then retried once allowed.
    let mut raw = raw_link(&mut rig);
    raw.send(
        Channel::GAME_RPC,
        &HubMessage::Request(HubRequest::ListOnce { request: 20 }),
    )
    .expect("send refused");
    let refused = pump_raw(&mut rig, &mut raw, 5);
    assert!(
        refused.iter().any(
            |e| matches!(e, HubEvent::Reply { request: 20, result: Err(code) } if code == "list_paused")
        ),
        "{refused:?}"
    );
    assert_eq!(rig.host.report().load.list_once, 0);
    assert_eq!(rig.host.report().load.policy_refused.get("list_paused"), Some(&1));
    // Refusal must not arm the linger timeout.
    let linger_steps = u32::try_from(LIST_ONCE_LINGER_MS / STEP_MS).expect("fits") + 5;
    let _ = pump_raw(&mut rig, &mut raw, linger_steps);
    assert!(raw.is_connected(), "policy refusal must not start linger");

    allow.store(true, Ordering::Relaxed);
    raw.send(
        Channel::GAME_RPC,
        &HubMessage::Request(HubRequest::ListOnce { request: 21 }),
    )
    .expect("send retry");
    let answered = pump_raw(&mut rig, &mut raw, 5);
    assert!(
        answered
            .iter()
            .any(|e| matches!(e, HubEvent::Directory(page) if page.lobbies.iter().any(|c| c.id == lobby))),
        "retry should return the listed lobby card: {answered:?}"
    );
    assert!(
        answered
            .iter()
            .any(|e| matches!(e, HubEvent::ListDone { request: 21 })),
        "retry should finish with ListDone: {answered:?}"
    );
    assert_eq!(rig.host.report().load.list_once, 1);

    raw.send(
        Channel::GAME_RPC,
        &HubMessage::Request(HubRequest::ListOnce { request: 22 }),
    )
    .expect("send after answer");
    let after = pump_raw(&mut rig, &mut raw, 5);
    assert!(
        after.iter().any(
            |e| matches!(e, HubEvent::Reply { request: 22, result: Err(code) } if code == "hub_list_once_used")
        ),
        "{after:?}"
    );

    // Session-backed link: refused by check_list, then retried once allowed.
    allow.store(false, Ordering::Relaxed);
    let mut authed = raw_link(&mut rig);
    authed
        .send(
            Channel::GAME_RPC,
            &HubMessage::Request(HubRequest::Hello {
                handle: "authed".into(),
                proof: Vec::new(),
            }),
        )
        .expect("send hello");
    let _ = pump_raw(&mut rig, &mut authed, 10);
    assert!(rig.host.core().member_by_handle("authed").is_some());

    authed
        .send(
            Channel::GAME_RPC,
            &HubMessage::Request(HubRequest::ListOnce { request: 30 }),
        )
        .expect("send session refused");
    let s_refused = pump_raw(&mut rig, &mut authed, 5);
    assert!(
        s_refused.iter().any(
            |e| matches!(e, HubEvent::Reply { request: 30, result: Err(code) } if code == "list_paused")
        ),
        "{s_refused:?}"
    );

    allow.store(true, Ordering::Relaxed);
    authed
        .send(
            Channel::GAME_RPC,
            &HubMessage::Request(HubRequest::ListOnce { request: 31 }),
        )
        .expect("send session retry");
    let s_answered = pump_raw(&mut rig, &mut authed, 5);
    assert!(
        s_answered
            .iter()
            .any(|e| matches!(e, HubEvent::Directory(page) if page.lobbies.iter().any(|c| c.id == lobby))),
        "session retry should return the listed lobby card: {s_answered:?}"
    );
    assert!(
        s_answered
            .iter()
            .any(|e| matches!(e, HubEvent::ListDone { request: 31 })),
        "session retry should finish with ListDone: {s_answered:?}"
    );
    assert_eq!(rig.host.report().load.list_once, 2);

    authed
        .send(
            Channel::GAME_RPC,
            &HubMessage::Request(HubRequest::ListOnce { request: 32 }),
        )
        .expect("send session second");
    let s_second = pump_raw(&mut rig, &mut authed, 5);
    assert!(
        s_second.iter().any(
            |e| matches!(e, HubEvent::Reply { request: 32, result: Err(code) } if code == "hub_list_once_used")
        ),
        "{s_second:?}"
    );
    drop(owner);
}

/// A directory mirror kept by the rules of the hub client's page apply: a reset page clears the
/// lobby cards and the presence rows, then rows and cards are added and removed.
#[derive(Default)]
struct Mirror {
    players: BTreeMap<MemberId, String>,
    lobbies: BTreeMap<LobbyId, u32>,
}

impl Mirror {
    fn apply(&mut self, events: &[HubEvent]) {
        for event in events {
            let HubEvent::Directory(page) = event else {
                continue;
            };
            if page.reset {
                self.players.clear();
                self.lobbies.clear();
            }
            for row in &page.players {
                self.players.insert(row.member, row.handle.clone());
            }
            for id in &page.removed_players {
                self.players.remove(id);
            }
            for card in &page.lobbies {
                self.lobbies.insert(card.id, card.member_count);
            }
            for id in &page.removed_lobbies {
                self.lobbies.remove(id);
            }
        }
    }
}

fn hello(
    rig: &mut Rig,
    raw: &mut NetClient<HubWire, LoopbackSocket>,
    handle: &str,
) -> (MemberId, Vec<HubEvent>) {
    raw.send(
        Channel::GAME_RPC,
        &HubMessage::Request(HubRequest::Hello {
            handle: handle.into(),
            proof: Vec::new(),
        }),
    )
    .expect("send hello");
    let events = pump_raw(rig, raw, 10);
    let member = rig.host.core().member_by_handle(handle).expect("session");
    (member, events)
}

fn linger_steps() -> u32 {
    u32::try_from(LIST_ONCE_LINGER_MS / STEP_MS).expect("fits") + 5
}

/// A `ListOnce` on a link that holds a session never arms the linger: the session stays connected
/// past `LIST_ONCE_LINGER_MS`, stays in `players()` and keeps its lobby seat (ADR-11881).
#[test]
fn session_list_once_keeps_the_session_and_its_seat_past_the_linger() {
    let mut rig = Rig::new(HubSettings::default());
    let mut owner = rig.client("owner");
    let lobby = create(&mut rig, &mut owner, GOOD).expect("lobby");
    let mut raw = raw_link(&mut rig);
    let (member, _) = hello(&mut rig, &mut raw, "lister");
    raw.send(
        Channel::GAME_RPC,
        &HubMessage::Request(HubRequest::Join {
            request: 40,
            lobby,
            token: None,
        }),
    )
    .expect("send join");
    let _ = pump_raw(&mut rig, &mut raw, 10);
    let seated = |rig: &Rig| {
        rig.host
            .core()
            .lobby_info(lobby)
            .is_some_and(|info| info.members.iter().any(|m| m.id == member))
    };
    assert!(seated(&rig), "joined");

    raw.send(
        Channel::GAME_RPC,
        &HubMessage::Request(HubRequest::ListOnce { request: 41 }),
    )
    .expect("send list once");
    let answered = pump_raw(&mut rig, &mut raw, 5);
    assert!(
        answered
            .iter()
            .any(|e| matches!(e, HubEvent::ListDone { request: 41 })),
        "{answered:?}"
    );
    assert_eq!(rig.host.report().load.list_once, 1);

    let _ = pump_raw(&mut rig, &mut raw, linger_steps());
    assert!(
        raw.is_connected(),
        "a session's ListOnce must not start the linger"
    );
    assert_eq!(rig.host.core().member_by_handle("lister"), Some(member));
    assert!(
        rig.host.core().players().iter().any(|row| row.member == member),
        "still a player"
    );
    assert!(seated(&rig), "still seated");
    assert_eq!(rig.host.report().load.goodbyes, 0);
    drop(owner);
}

/// A session-backed `ListOnce` is answered on the session's own directory stream: a client that
/// mirrors that stream keeps its presence rows and lobby cards, and later deltas still apply
/// (ADR-11881).
#[test]
fn session_list_once_keeps_a_mirroring_clients_presence_rows() {
    let mut rig = Rig::new(HubSettings::default());
    let mut owner = rig.client("owner");
    let owner_id = owner.backend.local_member().expect("owner session");
    let lobby = create(&mut rig, &mut owner, GOOD).expect("lobby");
    let mut raw = raw_link(&mut rig);
    let mut mirror = Mirror::default();
    let (me, events) = hello(&mut rig, &mut raw, "mirror");
    mirror.apply(&events);
    assert!(mirror.players.contains_key(&owner_id), "{events:?}");
    assert!(mirror.players.contains_key(&me), "{events:?}");
    assert!(mirror.lobbies.contains_key(&lobby), "{events:?}");

    raw.send(
        Channel::GAME_RPC,
        &HubMessage::Request(HubRequest::ListOnce { request: 50 }),
    )
    .expect("send list once");
    let answered = pump_raw(&mut rig, &mut raw, 5);
    mirror.apply(&answered);
    assert!(
        answered
            .iter()
            .any(|e| matches!(e, HubEvent::ListDone { request: 50 })),
        "{answered:?}"
    );
    assert!(
        answered
            .iter()
            .any(|e| matches!(e, HubEvent::Directory(page) if page.lobbies.iter().any(|c| c.id == lobby))),
        "the answer carries the listed card: {answered:?}"
    );
    assert!(
        mirror.players.contains_key(&owner_id),
        "the owner's row survived: {answered:?}"
    );
    assert!(mirror.players.contains_key(&me), "own row survived: {answered:?}");
    assert_eq!(mirror.lobbies.get(&lobby), Some(&1), "{answered:?}");

    // A later change reaches the mirror as a delta on the same stream.
    raw.send(
        Channel::GAME_RPC,
        &HubMessage::Request(HubRequest::Join {
            request: 51,
            lobby,
            token: None,
        }),
    )
    .expect("send join");
    let joined = pump_raw(&mut rig, &mut raw, 10);
    mirror.apply(&joined);
    assert_eq!(mirror.lobbies.get(&lobby), Some(&2), "{joined:?}");
    assert!(mirror.players.contains_key(&owner_id), "{joined:?}");
    assert!(mirror.players.contains_key(&me), "{joined:?}");
    drop(owner);
}

/// A link that lists once and then says hello holds a session: the linger the answer armed no
/// longer applies, and the session is not dropped at `LIST_ONCE_LINGER_MS` (ADR-11881).
#[test]
fn hello_after_a_session_free_list_once_cancels_the_linger() {
    let mut rig = Rig::new(HubSettings::default());
    let mut raw = raw_link(&mut rig);
    raw.send(
        Channel::GAME_RPC,
        &HubMessage::Request(HubRequest::ListOnce { request: 60 }),
    )
    .expect("send list once");
    let answered = pump_raw(&mut rig, &mut raw, 5);
    assert!(
        answered
            .iter()
            .any(|e| matches!(e, HubEvent::ListDone { request: 60 })),
        "{answered:?}"
    );
    let (member, _) = hello(&mut rig, &mut raw, "late");
    let _ = pump_raw(&mut rig, &mut raw, linger_steps());
    assert!(raw.is_connected(), "the session outlives the linger");
    assert_eq!(rig.host.core().member_by_handle("late"), Some(member));
}

/// An unpinned key is refused before any datagram; a hub that never answers times out on the
/// list's own clock.
#[test]
fn list_once_refuses_an_unpinned_key_and_times_out_on_silence() {
    let net = LoopbackNet::new();
    let socket = net.bind(SocketAddr::from(([10, 9, 3, 3], 4000))).expect("bind");
    let config = HubClientConfig {
        server_key: None,
        ..HubClientConfig::default()
    };
    assert_eq!(
        HubListOnce::start(
            socket,
            SocketAddr::from(HUB_ADDR),
            &config,
            &LobbyQuery::default(),
            100
        )
        .err(),
        Some(HubError::KeyUnpinned)
    );
    let identity = ServerIdentity::from_private([3; 32]).expect("curve");
    let config = HubClientConfig {
        server_key: Some(identity.public()),
        ..HubClientConfig::default()
    };
    let socket = net.bind(SocketAddr::from(([10, 9, 3, 4], 4000))).expect("bind");
    let mut once = HubListOnce::start(
        socket,
        SocketAddr::from(([10, 9, 9, 9], 7810)),
        &config,
        &LobbyQuery::default(),
        300,
    )
    .expect("start");
    let mut result = None;
    for t in 0..100u64 {
        once.pump(t * 10);
        if let Some(r) = once.take_result() {
            result = Some((t * 10, r));
            break;
        }
    }
    let (at, result) = result.expect("finished");
    assert_eq!(result, Err(HubError::Timeout));
    assert!(
        (300..=310).contains(&at),
        "timed out at {at} ms of the list's clock"
    );
}

/// Consuming a one-shot result must not let later pumps produce another result.
#[test]
fn list_once_stays_finished_after_its_result_is_taken() {
    let mut rig = Rig::new(HubSettings::default());
    let config = rig.config("");
    let mut once = HubListOnce::start(
        rig.socket(),
        SocketAddr::from(HUB_ADDR),
        &config,
        &LobbyQuery::default(),
        5_000,
    )
    .expect("start");
    for _ in 0..500 {
        once.pump(rig.now);
        if once.is_done() {
            break;
        }
        rig.step(&mut []);
    }
    assert_eq!(once.take_result(), Some(Ok(Vec::new())));
    assert!(!once.is_done(), "the result was consumed");
    for now in [rig.now + 10, rig.now + 10_000, u64::MAX] {
        once.pump(now);
        assert!(once.take_result().is_none(), "a consumed answer stays consumed");
    }

    let mut silent = HubListOnce::start(
        rig.socket(),
        SocketAddr::from(([10, 9, 9, 9], 7810)),
        &config,
        &LobbyQuery::default(),
        100,
    )
    .expect("start");
    silent.pump(0);
    silent.pump(100);
    assert_eq!(silent.take_result(), Some(Err(HubError::Timeout)));
    for now in [101, 1_000, u64::MAX] {
        silent.pump(now);
        assert!(
            silent.take_result().is_none(),
            "a consumed timeout stays consumed"
        );
    }
}

/// The blocking call, against a hub on another thread.
#[test]
fn blocking_list_once_returns_the_cards() {
    let mut rig = Rig::new(HubSettings::default());
    let mut owner = rig.client("owner");
    let lobby = create(&mut rig, &mut owner, &[("mode", "duel")]).expect("lobby");
    let config = rig.config("");
    let socket = rig.socket();
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let worker_stop = Arc::clone(&stop);
    let mut host = rig.host;
    let base = rig.now;
    let hub = std::thread::spawn(move || {
        // The hub's clock follows real time here: the blocking call pumps on its own monotonic
        // clock. Nothing below asserts on time.
        let start = std::time::Instant::now();
        while !worker_stop.load(std::sync::atomic::Ordering::Relaxed) {
            let now = base + u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
            host.update(now);
            std::thread::yield_now();
        }
        host
    });
    let result = HubLobbyBackend::list_once(
        socket,
        SocketAddr::from(HUB_ADDR),
        &config,
        &LobbyQuery::default(),
        20_000,
    );
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    let host = hub.join().expect("hub thread");
    let cards = result.expect("cards");
    assert_eq!(cards.iter().map(|c| c.id).collect::<Vec<_>>(), vec![lobby]);
    assert_eq!(host.core().players().len(), 1);
    drop(owner);
}

// ---- R61 --------------------------------------------------------------------------------------

/// Under `OnRequest`, presence-only churn (a session connecting or disconnecting without touching
/// a listed lobby) costs one presence delta per watcher, whatever the number of browsing sessions;
/// under `All` it costs one per session. Counted on the core's own counters with 520 core sessions
/// (500 browsers, 20 watchers).
#[test]
fn presence_on_request_does_not_grow_with_browsing_sessions() {
    let churn_cost = |presence: PresencePolicy| {
        let mut core = HubServer::with_secret(
            HubSettings {
                presence,
                session_cap: 2048,
                ..HubSettings::default()
            },
            [7; 32],
        );
        let mut watchers = Vec::new();
        for i in 0..520u32 {
            let m = core.connect(&format!("p{i}"), 0).expect("session");
            if i < 20 {
                core.set_watch_presence(m, true, 0).expect("watch");
                watchers.push(m);
            }
        }
        core.flush();
        for m in watchers.iter().copied().chain((1..=520).map(MemberId)) {
            drop(core.take_events(m));
        }
        let before = core.load().session_updates;
        // 10 connects and disconnects of one more visitor (presence-only churn).
        for round in 0..10u64 {
            let m = core.connect("visitor", round * 100).expect("visitor");
            core.flush();
            core.disconnect(m);
            core.flush();
        }
        let after = core.load();
        (after.session_updates - before, after.presence_watchers)
    };
    let (on_request, watchers) = churn_cost(PresencePolicy::OnRequest);
    let (all, all_watchers) = churn_cost(PresencePolicy::All);
    assert_eq!(watchers, 20);
    assert_eq!(all_watchers, 520);
    // Per round: the visitor's own snapshot, then one delta per watcher on connect and on disconnect.
    assert!(
        on_request <= 10 * (1 + 2 * 20),
        "OnRequest cost {on_request} updates"
    );
    assert!(all >= 10 * 2 * 520, "All cost {all} updates");
}

/// Under `OnRequest`, joining or leaving an unlisted (private) lobby is presence-only and sends
/// zero updates to non-watching browsers; joining or leaving a listed (public) lobby updates its
/// card's `member_count`, so every browser receives a cards-only directory delta (no presence rows,
/// and batched when `flush_ms` > 0) (ADR-11608).
#[test]
fn on_request_keeps_unlisted_joins_watcher_only_and_updates_listed_cards() {
    let mut core = HubServer::with_secret(
        HubSettings {
            presence: PresencePolicy::OnRequest,
            session_cap: 256,
            ..HubSettings::default()
        },
        [0x11; 32],
    );
    let owner = core.connect("owner", 0).expect("owner");
    let guest = core.connect("guest", 0).expect("guest");
    let mut browsers = Vec::new();
    let mut watchers = Vec::new();
    for i in 0..100u32 {
        let m = core.connect(&format!("b{i}"), 0).expect("browser");
        browsers.push(m);
    }
    for i in 0..5u32 {
        let m = core.connect(&format!("w{i}"), 0).expect("watcher");
        core.set_watch_presence(m, true, 0).expect("watch");
        watchers.push(m);
    }
    let private_lobby = core
        .create(
            owner,
            &LobbySpec {
                visibility: LobbyVisibility::Private,
                ..spec(&[("mode", "secret")])
            },
            0,
        )
        .expect("private lobby");
    let invite = core.invite(owner, private_lobby, "guest", 0).expect("invite");
    core.flush();
    for m in browsers.iter().chain(watchers.iter()).chain([&owner, &guest]) {
        drop(core.take_events(*m));
    }

    // Joining and leaving an unlisted lobby moves only presence_generation: browsers get nothing.
    let dir_gen_before = core.generations().0;
    let updates_before = core.load().session_updates;
    core.join(guest, private_lobby, Some(invite.token), 10)
        .expect("join private");
    core.flush();
    core.leave(guest, private_lobby, 20);
    core.flush();
    assert_eq!(
        core.generations().0,
        dir_gen_before,
        "unlisted lobby does not move dir_generation"
    );
    assert_eq!(
        core.load().session_updates - updates_before,
        2 * watchers.len() as u64,
        "only watchers receive presence deltas for unlisted lobby join/leave"
    );
    for b in &browsers {
        assert!(
            core.take_events(*b).is_empty(),
            "non-watching browser should get no update for unlisted lobby join/leave"
        );
    }
    for w in &watchers {
        let pages: Vec<_> = core
            .take_events(*w)
            .into_iter()
            .filter_map(|e| match e {
                HubEvent::Directory(p) => Some(p),
                _ => None,
            })
            .collect();
        assert_eq!(pages.len(), 2, "watcher gets join and leave presence deltas");
        assert!(
            pages
                .iter()
                .all(|p| !p.reset && !p.players.is_empty() && p.lobbies.is_empty())
        );
    }

    // Joining and leaving a listed lobby updates member_count: browsers get cards-only deltas.
    core.leave(owner, private_lobby, 30);
    let public_lobby = core
        .create(owner, &spec(&[("mode", "duel")]), 40)
        .expect("public lobby");
    core.flush();
    for m in browsers.iter().chain(watchers.iter()).chain([&owner, &guest]) {
        drop(core.take_events(*m));
    }
    let dir_gen_public = core.generations().0;
    core.join(guest, public_lobby, None, 50).expect("join public");
    core.flush();
    assert!(
        core.generations().0 > dir_gen_public,
        "listed join bumps dir_generation"
    );
    for b in &browsers {
        let pages: Vec<_> = core
            .take_events(*b)
            .into_iter()
            .filter_map(|e| match e {
                HubEvent::Directory(p) => Some(p),
                _ => None,
            })
            .collect();
        assert_eq!(pages.len(), 1);
        let page = &pages[0];
        assert!(
            !page.reset,
            "up-to-date browser receives a delta, not a full snapshot"
        );
        assert!(
            page.players.is_empty() && page.removed_players.is_empty(),
            "cards-only delta"
        );
        let card = page
            .lobbies
            .iter()
            .find(|c| c.id == public_lobby)
            .expect("updated lobby card");
        assert_eq!(card.member_count, 2);
    }
    core.leave(guest, public_lobby, 60);
    core.flush();
    for b in &browsers {
        let pages: Vec<_> = core
            .take_events(*b)
            .into_iter()
            .filter_map(|e| match e {
                HubEvent::Directory(p) => Some(p),
                _ => None,
            })
            .collect();
        assert_eq!(pages.len(), 1);
        let page = &pages[0];
        assert!(!page.reset);
        assert!(page.players.is_empty() && page.removed_players.is_empty());
        let card = page
            .lobbies
            .iter()
            .find(|c| c.id == public_lobby)
            .expect("updated lobby card");
        assert_eq!(card.member_count, 1);
    }
}

/// A browser under `OnRequest` mirrors the lobby cards and no presence rows; a watcher (the
/// config's `watch_presence`) mirrors every row.
#[test]
fn browsers_get_cards_and_watchers_get_rows() {
    let mut rig = Rig::new(HubSettings {
        presence: PresencePolicy::OnRequest,
        ..HubSettings::default()
    });
    let mut owner = rig.client("owner");
    let mut browser = rig.client("browser");
    let watcher_config = HubClientConfig {
        watch_presence: true,
        ..rig.config("watcher")
    };
    let mut watcher = rig.client_with(watcher_config);
    let lobby = create(&mut rig, &mut owner, GOOD).expect("lobby");
    rig.run(&mut [&mut owner, &mut browser, &mut watcher], |p| {
        p[1].backend.directory().iter().any(|c| c.id == lobby) && p[2].backend.players().len() == 3
    });
    assert!(
        browser.backend.players().is_empty(),
        "{:?}",
        browser.backend.players()
    );
    browser.backend.watch_presence(true).expect("sent");
    rig.run(&mut [&mut owner, &mut browser, &mut watcher], |p| {
        p[1].backend.players().len() == 3
    });
    assert_eq!(rig.host.report().load.presence_watchers, 2);
}

/// With `flush_ms` 100, ten directory changes 10 ms apart reach a browser as at most two updates;
/// with 0 every change is one. Core sessions, 500 browsers.
#[test]
fn the_flush_interval_batches_directory_changes() {
    let updates_per_browser = |flush_ms: u64| {
        let mut core = HubServer::with_secret(
            HubSettings {
                flush_ms,
                presence: PresencePolicy::OnRequest,
                session_cap: 1024,
                data_per_sec: 100,
                ..HubSettings::default()
            },
            [8; 32],
        );
        let owner = core.connect("owner", 0).expect("owner");
        let browsers: Vec<MemberId> = (0..500)
            .map(|i| core.connect(&format!("b{i}"), 0).expect("browser"))
            .collect();
        let lobby = core.create(owner, &spec(&[("round", "0")]), 0).expect("lobby");
        assert!(core.flush_at(0));
        for m in browsers.iter().chain([&owner]) {
            drop(core.take_events(*m));
        }
        let before = core.load().session_updates;
        for i in 1..=10u64 {
            let now = i * 10;
            core.set_data(owner, lobby, "round", Some(&i.to_string()), now)
                .expect("write");
            core.flush_at(now);
        }
        let directory_events = browsers
            .iter()
            .map(|m| {
                core.take_events(*m)
                    .iter()
                    .filter(|e| matches!(e, HubEvent::Directory(_)))
                    .count()
            })
            .max()
            .unwrap_or(0);
        (directory_events, core.load().session_updates - before)
    };
    let (batched, batched_updates) = updates_per_browser(100);
    let (every, every_updates) = updates_per_browser(0);
    assert!(
        batched <= 1,
        "a browser got {batched} directory pages in 100 ms with flush_ms 100"
    );
    assert_eq!(every, 10, "with flush_ms 0 every change is one page");
    assert!(
        batched_updates * 5 <= every_updates,
        "{batched_updates} vs {every_updates}"
    );
}

/// Scale measurement: 500+ browsing sessions and 20 watchers on one core with
/// presence churn; the outbox memory and the work per churn stay bounded by the watchers, not the
/// browsers. Prints the numbers; run on one CPU with
/// `taskset -c 0 cargo test -p regia_net --test hub_partner_requests -- --ignored --nocapture`.
#[test]
#[ignore = "a measurement: prints timings, asserts nothing about time"]
fn measure_fanout_with_500_browsers() {
    for (presence, flush_ms) in [
        (PresencePolicy::All, 0),
        (PresencePolicy::OnRequest, 0),
        (PresencePolicy::OnRequest, 100),
    ] {
        for browsers in [500u32, 1000, 2000] {
            let mut core = HubServer::with_secret(
                HubSettings {
                    presence,
                    flush_ms,
                    session_cap: 4096,
                    ..HubSettings::default()
                },
                [9; 32],
            );
            let mut all = Vec::new();
            for i in 0..browsers {
                let m = core.connect(&format!("p{i}"), 0).expect("session");
                if i < 20 {
                    core.set_watch_presence(m, true, 0).expect("watch");
                }
                all.push(m);
            }
            core.flush_at(0);
            for m in &all {
                drop(core.take_events(*m));
            }
            let start = std::time::Instant::now();
            let mut peak_bytes = 0;
            // 10 s of hub clock: one connect or disconnect every 10 ms, drained every 10 ms.
            let mut visitors = Vec::new();
            for step in 1..=1000u64 {
                let now = step * 10;
                if step % 2 == 1 {
                    visitors.push(core.connect(&format!("v{step}"), now).expect("visitor"));
                } else if let Some(v) = visitors.pop() {
                    core.disconnect(v);
                }
                core.flush_at(now);
                peak_bytes = peak_bytes.max(core.state_bytes());
                for m in &all {
                    drop(core.take_events(*m));
                }
            }
            let elapsed = start.elapsed();
            let load = core.load();
            println!(
                "presence={} flush_ms={flush_ms} browsers={browsers}: {:.3} ms per churn step, {} session updates, peak state {} KiB",
                presence.name(),
                elapsed.as_secs_f64() * 1000.0 / 1000.0,
                load.session_updates,
                peak_bytes / 1024
            );
        }
    }
}

// ---- R75 --------------------------------------------------------------------------------------

/// A protocol 16 listing is refused at `Create` with the policy's code, before anything exists: no
/// room, no directory generation, nothing in a browser's mirror.
#[test]
fn an_old_protocol_listing_is_refused_before_publication() {
    let mut rig = Rig::new(HubSettings::default());
    assert!(rig.host.set_request_policy(partner_policy()).is_empty());
    let mut owner = rig.client("owner");
    let mut browser = rig.client("browser");
    rig.steps(&mut [&mut owner, &mut browser], 5);
    let generations = rig.host.core().generations().0;
    let old = create(
        &mut rig,
        &mut owner,
        &[("regia.game", "partner-game"), ("regia.protocol", "16")],
    );
    assert_eq!(old, Err(LobbyError::Platform("protocol_mismatch".into())));
    assert_eq!(owner.backend.last_error().as_deref(), Some("protocol_mismatch"));
    let missing = create(&mut rig, &mut owner, &[("regia.game", "partner-game")]);
    assert_eq!(missing, Err(LobbyError::Platform("protocol_mismatch".into())));
    let other = create(&mut rig, &mut owner, &[("regia.game", "chess")]);
    assert_eq!(other, Err(LobbyError::Platform("game_not_allowed".into())));
    let text = create(
        &mut rig,
        &mut owner,
        &[
            ("regia.game", "partner-game"),
            ("regia.protocol", "17"),
            ("name", "a\u{202e}b"),
        ],
    );
    assert_eq!(text, Err(LobbyError::Platform("listing_text_invalid".into())));
    rig.steps(&mut [&mut owner, &mut browser], 10);
    assert_eq!(
        rig.host.core().generations().0,
        generations,
        "the directory never moved"
    );
    assert!(rig.host.core().lobbies().is_empty());
    assert!(browser.backend.directory().is_empty());
    let load = rig.host.report().load;
    assert_eq!(load.request_policy.as_deref(), Some("game_protocol"));
    assert_eq!(load.policy_refused.get("protocol_mismatch"), Some(&2));
    assert_eq!(rig.host.report().refused.get("listing_text_invalid"), Some(&1));
    // The release listing goes through.
    let lobby = create(&mut rig, &mut owner, GOOD).expect("protocol 17");
    rig.run(&mut [&mut owner, &mut browser], |p| {
        p[1].backend.directory().iter().any(|c| c.id == lobby)
    });
}

/// A later downgrade or deletion of the protocol, and bad text, are refused and leave the room as
/// it was: the browser's card and the members' room keep protocol 17 and the directory does not
/// move.
#[test]
fn a_downgrade_or_deletion_is_refused_and_the_room_is_intact() {
    let mut rig = Rig::new(HubSettings::default());
    rig.host.set_request_policy(partner_policy());
    let mut owner = rig.client("owner");
    let mut browser = rig.client("browser");
    let lobby = create(&mut rig, &mut owner, GOOD).expect("lobby");
    rig.run(&mut [&mut owner, &mut browser], |p| {
        p[1].backend.directory().iter().any(|c| c.id == lobby)
    });
    let generation = rig.host.core().generations().0;
    owner
        .backend
        .set_data(lobby, "regia.protocol", Some("16"))
        .expect("sent");
    owner
        .backend
        .set_data(lobby, "regia.protocol", None)
        .expect("sent");
    owner
        .backend
        .set_data(lobby, "name", Some("x\u{2066}y"))
        .expect("sent");
    owner
        .backend
        .set_data(lobby, "regia.game", Some("chess"))
        .expect("sent");
    rig.steps(&mut [&mut owner, &mut browser], 20);
    assert_eq!(rig.host.core().generations().0, generation);
    let info = rig.host.core().lobby_info(lobby).expect("room");
    assert_eq!(info.data.get("regia.protocol").map(String::as_str), Some("17"));
    assert_eq!(info.data.get("name").map(String::as_str), Some("Ice Station"));
    let card = browser
        .backend
        .directory()
        .into_iter()
        .find(|c| c.id == lobby)
        .expect("card");
    assert_eq!(card.data.get("regia.protocol").map(String::as_str), Some("17"));
    assert_eq!(
        owner
            .backend
            .lobby(lobby)
            .and_then(|l| l.data.get("regia.protocol").cloned())
            .as_deref(),
        Some("17"),
        "no Data event reached the members"
    );
    let refused = rig.host.report().load.policy_refused;
    assert_eq!(refused.get("protocol_mismatch"), Some(&2));
    assert_eq!(refused.get("listing_text_invalid"), Some(&1));
    assert_eq!(refused.get("game_not_allowed"), Some(&1));
}

/// A lobby created before the policy is reported by `set_request_policy` and joins to it are
/// refused with the policy's code; a private lobby the joiner was not invited to still answers
/// `lobby_not_found` (the policy does not reveal it exists).
#[test]
fn joins_to_a_noncompliant_lobby_are_refused_without_revealing_private_ones() {
    let mut rig = Rig::new(HubSettings::default());
    let mut owner = rig.client("owner");
    let mut hidden_owner = rig.client("hidden");
    let mut joiner = rig.client("joiner");
    let old = create(
        &mut rig,
        &mut owner,
        &[("regia.game", "partner-game"), ("regia.protocol", "16")],
    )
    .expect("before the policy");
    hidden_owner.events.clear();
    hidden_owner
        .backend
        .create(&LobbySpec {
            visibility: LobbyVisibility::Private,
            ..spec(&[("regia.game", "partner-game"), ("regia.protocol", "16")])
        })
        .expect("sent");
    rig.run(&mut [&mut hidden_owner], |p| created(p[0]).is_some());
    let private = created(&hidden_owner).expect("answered").expect("private");
    let flagged = rig.host.set_request_policy(partner_policy());
    assert_eq!(flagged, vec![old, private]);
    let join = |rig: &mut Rig, joiner: &mut Peer, lobby| {
        joiner.events.clear();
        joiner.backend.join(lobby).expect("sent");
        rig.run(&mut [&mut *joiner], |p| {
            p[0].events
                .iter()
                .any(|e| matches!(e, LobbyEvent::Entered { .. }))
        });
        joiner.events.iter().find_map(|e| match e {
            LobbyEvent::Entered { result, .. } => Some(result.clone()),
            _ => None,
        })
    };
    assert_eq!(
        join(&mut rig, &mut joiner, old),
        Some(Err(LobbyError::Platform("protocol_mismatch".into())))
    );
    assert_eq!(
        join(&mut rig, &mut joiner, private),
        Some(Err(LobbyError::NotFound))
    );
    assert_eq!(rig.host.core().lobby_info(old).map(|l| l.members.len()), Some(1));
    drop((owner, hidden_owner));
}

/// A refused list answers the request with the code: `List` ends in a `LobbyEvent::List` error and
/// `ListOnce` in the policy's code (`HubError::sent_code`).
#[test]
fn a_refused_list_answers_with_the_code() {
    let mut rig = Rig::new(HubSettings::default());
    rig.host
        .set_request_policy(|context: &HubRequestContext<'_>, request: &HubRequestView<'_>| {
            if matches!(request, HubRequestView::List)
                && context.handle.is_none_or(|h| h.starts_with("banned"))
            {
                Err(HubPolicyError::new("list_refused"))
            } else {
                Ok(())
            }
        });
    let mut banned = rig.client("banned1");
    let id = banned.backend.request_list(&LobbyQuery::default()).expect("sent");
    rig.run(&mut [&mut banned], |p| {
        p[0].events.iter().any(|e| matches!(e, LobbyEvent::List { .. }))
    });
    let result = banned.events.iter().find_map(|e| match e {
        LobbyEvent::List { request, result } if *request == id => Some(result.clone()),
        _ => None,
    });
    assert_eq!(result, Some(Err(LobbyError::Platform("list_refused".into()))));
    let once = rig.list_once(&LobbyQuery::default(), &mut [&mut banned]);
    let error = once.expect_err("refused");
    assert_eq!(error.sent_code(), "list_refused");
    assert_eq!(rig.host.core().players().len(), 1);
}

/// A policy code that is not a code (a hub code, uppercase, spaces) goes out as
/// `hub_policy_refused`; a policy that panics refuses with `hub_policy_failed` and the hub keeps
/// serving.
#[test]
fn bad_policy_codes_fall_back_and_a_panicking_policy_refuses() {
    let mut rig = Rig::new(HubSettings::default());
    rig.host
        .set_request_policy(|_: &HubRequestContext<'_>, request: &HubRequestView<'_>| {
            match request
                .lobby_data()
                .and_then(|d| d.get("mode"))
                .map(String::as_str)
            {
                Some("hub") => Err(HubPolicyError::new("hub_handle_taken")),
                Some("upper") => Err(HubPolicyError::new("Protocol")),
                Some("panic") => panic!("a policy bug"),
                _ => Ok(()),
            }
        });
    let mut owner = rig.client("owner");
    for (mode, code) in [
        ("hub", "hub_policy_refused"),
        ("upper", "hub_policy_refused"),
        ("panic", "hub_policy_failed"),
    ] {
        let result = create(&mut rig, &mut owner, &[("mode", mode)]);
        let expected = HubError::from_code(code).to_lobby();
        assert_eq!(result, Err(expected), "{mode}");
    }
    assert!(rig.host.core().lobbies().is_empty());
    create(&mut rig, &mut owner, &[("mode", "duel")]).expect("the hub still serves");
}

/// The policy never sees a private value: no invite token, reach ticket, join code or candidate
/// address appears in any view it was shown.
#[test]
fn the_policy_never_sees_tickets_tokens_or_addresses() {
    use regia_net::lobby::hub::ReachOffer;
    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let record = Arc::clone(&seen);
    let mut core = HubServer::with_secret(HubSettings::default(), [5; 32]);
    core.set_request_policy(
        move |context: &HubRequestContext<'_>, request: &HubRequestView<'_>| {
            if let Ok(mut v) = record.lock() {
                v.push(format!("{context:?} {request:?}"));
            }
            Ok(())
        },
    );
    let owner = core.connect("owner", 0).expect("owner");
    let guest = core.connect("guest", 0).expect("guest");
    let lobby = core
        .create(
            owner,
            &LobbySpec {
                visibility: LobbyVisibility::Private,
                ..spec(GOOD)
            },
            0,
        )
        .expect("lobby");
    let card = core.invite(owner, lobby, "guest", 0).expect("invite");
    core.join(guest, lobby, Some(card.token), 0).expect("join");
    // `ReachOffer` is `non_exhaustive`: built field by field.
    let mut offer = ReachOffer::default();
    offer.candidates = vec![regia_net::nat::Candidate::new(
        regia_net::nat::CandidateKind::Host,
        SocketAddr::from(([198, 51, 100, 77], 47_777)),
    )];
    offer.relay = Some(SocketAddr::from(([198, 51, 100, 78], 47_800)));
    offer.join_code = Some("QWERTY".into());
    offer.ticket = b"SECRET-TICKET".to_vec();
    core.offer_reach(owner, lobby, offer.clone(), 0).expect("offer");
    core.ask_reach(guest, lobby, offer, 0).expect("ask");
    core.set_member_data(guest, lobby, "platform", Some("deck"), 0)
        .expect("member data");
    let seen = seen.lock().expect("lock").join("\n");
    assert!(
        seen.contains("Offer") && seen.contains("AskReach") && seen.contains("Join"),
        "{seen}"
    );
    let token: String = card.token.0.iter().map(|b| format!("{b:02x}")).collect();
    for secret in [
        "SECRET",
        "QWERTY",
        "198.51.100.77",
        "47777",
        "198.51.100.78",
        token.as_str(),
        &format!("{:?}", card.token.0),
    ] {
        assert!(!seen.contains(secret), "the policy saw {secret}");
    }
}

/// Hostile sequences: random creates, writes, deletes, joins, leaves, offers and asks from eight
/// sessions (a fixed seed), under a policy that refuses about half of them. After every request
/// every lobby on the hub passes the policy as it stands, every card a flush ever sent passes it,
/// and a refused request changed no generation and no room.
#[test]
fn hostile_sequences_never_publish_a_refused_state() {
    let policy = partner_policy();
    let mut core = HubServer::with_secret(
        HubSettings {
            data_per_sec: 1_000,
            lobby_data_per_sec: 1_000,
            ..HubSettings::default()
        },
        [6; 32],
    );
    core.set_request_policy(partner_policy());
    let members: Vec<MemberId> = (0..8)
        .map(|i| core.connect(&format!("s{i}"), 0).expect("session"))
        .collect();
    let mut rng = 0x9E37_79B9_7F4A_7C15u64;
    let mut next = move || {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        rng
    };
    let values = [
        "17",
        "16",
        "",
        "a\u{202e}b",
        "partner-game",
        "chess",
        "Ice Station",
        "\u{0}",
    ];
    let keys = ["regia.game", "regia.protocol", "name", "mode", "regia.server"];
    let mut refusals = 0u32;
    for step in 0..4_000u64 {
        let now = step;
        let m = members[(next() % 8) as usize];
        let lobbies: Vec<LobbyId> = core.lobbies().iter().map(|c| c.id).collect();
        let lobby = lobbies
            .get((next() % 4) as usize)
            .copied()
            .unwrap_or(LobbyId(next() % 20));
        let before = (core.generations().0, core.lobby_info(lobby).map(|l| l.data));
        let result = match next() % 6 {
            0 => {
                let mut data = BTreeMap::new();
                for _ in 0..(next() % 4) {
                    data.insert(
                        keys[(next() % 4) as usize].to_owned(),
                        values[(next() % values.len() as u64) as usize].to_owned(),
                    );
                }
                core.create(
                    m,
                    &LobbySpec {
                        visibility: LobbyVisibility::Public,
                        max_members: 8,
                        joinable: true,
                        data,
                    },
                    now,
                )
                .map(|_| ())
            }
            1 | 2 => {
                let value = (next() % 5 != 0).then(|| values[(next() % values.len() as u64) as usize]);
                core.set_data(m, lobby, keys[(next() % keys.len() as u64) as usize], value, now)
            }
            3 => core.join(m, lobby, None, now),
            4 => {
                core.leave(m, lobby, now);
                Ok(())
            }
            _ => core.set_member_data(
                m,
                lobby,
                "name",
                Some(values[(next() % values.len() as u64) as usize]),
                now,
            ),
        };
        if let Err(HubError::Policy(_)) = result {
            refusals += 1;
            let after = (core.generations().0, core.lobby_info(lobby).map(|l| l.data));
            assert_eq!(before, after, "a refused request changed the hub at step {step}");
        }
        for info in core.lobbies() {
            assert_eq!(
                policy.check_data(&info.data),
                Ok(()),
                "a card fails the policy at step {step}: {info:?}"
            );
        }
        core.flush();
        for member in &members {
            for event in core.take_events(*member) {
                if let HubEvent::Directory(page) = event {
                    for card in page.lobbies {
                        assert_eq!(
                            policy.check_data(&card.data),
                            Ok(()),
                            "a flushed card fails the policy: {card:?}"
                        );
                    }
                }
            }
        }
    }
    assert!(
        refusals > 100,
        "the sequence exercised the policy ({refusals} refusals)"
    );
}

/// The view's kind names are stable (the report and the book use them).
#[test]
fn view_kinds_are_stable() {
    let data = BTreeMap::new();
    let create = HubRequestView::Create {
        visibility: LobbyVisibility::Public,
        max_members: 2,
        joinable: true,
        data: &data,
    };
    assert_eq!(create.kind(), "create");
    assert_eq!(HubRequestView::List.kind(), "list");
    assert_eq!(create.lobby_data(), Some(&data));
}

/// R60 re-measure: an eight-peer address can repeatedly quit and reopen its browser.
/// One hub receive step frees every dropped browser; no peer-timeout wait or collateral kick.
#[test]
fn r60_eight_browsers_at_one_address_release_all_slots_on_goodbye() {
    use regia_net::lobby::hub::HubLimits;
    let mut rig = Rig::new(HubSettings::default());
    rig.host.set_limits(HubLimits {
        peers_per_address: 8,
        per_address_per_sec: 1_000,
        per_address_ceiling_per_sec: 1_000,
        ..HubLimits::default()
    });
    let config = |rig: &Rig, n| rig.config(&format!("browser{n}"));
    for wave in 0..4 {
        let mut peers = Vec::new();
        for n in 0..8 {
            let socket = rig
                .net
                .bind(SocketAddr::from(([198, 51, 100, 1], 6000 + wave * 8 + n)))
                .expect("socket");
            let backend =
                HubLobbyBackend::connect(socket, SocketAddr::from(HUB_ADDR), config(&rig, wave * 8 + n))
                    .expect("connect");
            let mut peer = Peer {
                backend,
                events: Vec::new(),
            };
            rig.run(&mut [&mut peer], |p| p[0].backend.local_member().is_some());
            peers.push(peer);
        }
        assert_eq!(rig.peers(), 8, "all address slots held");
        // Drop one browser and verify the other seven survive its authenticated goodbye.
        drop(peers.pop());
        rig.now += STEP_MS;
        rig.host.update(rig.now);
        assert_eq!(rig.peers(), 7);
        assert_eq!(rig.host.core().players().len(), 7);
        for peer in peers.drain(..) {
            drop(peer);
        }
        rig.now += STEP_MS;
        rig.host.update(rig.now);
        assert_eq!(rig.peers(), 0, "goodbye frees slots in one hub update");
        assert!(rig.host.core().players().is_empty());
    }
    assert_eq!(rig.host.report().load.goodbyes, 32);
    println!(
        "R60: 4 waves x 8 same-address browsers; all 32 peers freed after one hub receive step (10 ms simulated), no timeout wait"
    );
}

/// R87: admission uses the sealed transport's source, including a host that has no player proof.
#[test]
fn r87_transport_source_limits_lobbies_before_publication() {
    let mut rig = Rig::new(HubSettings::default());
    let mut peers = Vec::new();
    for n in 0..3 {
        let socket = rig
            .net
            .bind(SocketAddr::from(([198, 51, 100, 2], 7000 + n)))
            .expect("socket");
        let backend = HubLobbyBackend::connect(
            socket,
            SocketAddr::from(HUB_ADDR),
            rig.config(&format!("host{n}")),
        )
        .expect("connect");
        let mut peer = Peer {
            backend,
            events: Vec::new(),
        };
        rig.run(&mut [&mut peer], |p| p[0].backend.local_member().is_some());
        let result = create(&mut rig, &mut peer, &[]);
        if n < 2 {
            result.expect("address allowance");
        } else {
            assert_eq!(result, Err(LobbyError::Platform("hub_address_lobby_cap".into())));
        }
        peers.push(peer);
    }
    assert_eq!(rig.host.core().lobbies().len(), 2);
    assert_eq!(rig.host.report().refused.get("hub_address_lobby_cap"), Some(&1));
}

/// R87: requests queued before a goodbye cannot allocate with a missing source address.
#[test]
fn r87_ended_link_cannot_publish_queued_requests_without_a_source() {
    let mut rig = Rig::new(HubSettings::default());
    let mut raw = raw_link(&mut rig);
    let directory_generation = rig.host.core().generations().0;
    for request in [
        HubRequest::Hello {
            handle: "departed".into(),
            proof: Vec::new(),
        },
        HubRequest::Create {
            request: 1,
            visibility: LobbyVisibility::Public,
            max_members: 2,
            joinable: true,
            data: BTreeMap::new(),
        },
    ] {
        raw.send(Channel::GAME_RPC, &HubMessage::Request(request))
            .expect("queue");
    }
    rig.now += STEP_MS;
    raw.flush(rig.now);
    raw.disconnect();
    // The receive drains both the requests and the authenticated goodbye before dispatch.
    rig.host.update(rig.now);
    assert_eq!(rig.peers(), 0);
    assert!(rig.host.core().players().is_empty());
    assert_eq!(
        rig.host.core().generations().0,
        directory_generation,
        "requests from an ended link mutated the directory without a trusted source"
    );
}
