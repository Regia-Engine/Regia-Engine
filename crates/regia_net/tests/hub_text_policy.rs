// SPDX-License-Identifier: MPL-2.0
//! The hub request policy on handles and chat (ADR-14494): a `Hello`'s handle is a
//! `HubRequestView::Handle` (allow or refuse), a chat line a `HubRequestView::Chat` (allow, refuse
//! or rewrite through `HubRequestPolicy::check_chat`). Core tests use a plain number for the
//! clock; the host tests run over the in-process loopback with a manual clock. Nothing sleeps.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex, PoisonError};

use regia_net::crypto::{PlayerKey, ServerIdentity, ServerKey};
use regia_net::lobby::hub::{
    ChatScope, GameProtocolPolicy, HubClientConfig, HubClock, HubError, HubEvent, HubHost, HubLinkState,
    HubLobbyBackend, HubPolicyError, HubRequestContext, HubRequestPolicy, HubRequestView, HubServer,
    HubSettings,
};
use regia_net::lobby::{LobbyBackend, LobbyEvent, LobbyId, LobbySpec, MemberId};
use regia_net::{LoopbackNet, LoopbackSocket};

const HANDLE_REFUSED: &str = "handle_not_allowed";
const CHAT_REFUSED: &str = "chat_not_allowed";

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Refuses handles that contain `admin` in any case; allows everything else.
fn no_admin_handles(_: &HubRequestContext<'_>, view: &HubRequestView<'_>) -> Result<(), HubPolicyError> {
    match view {
        HubRequestView::Handle { handle } if handle.to_lowercase().contains("admin") => {
            Err(HubPolicyError::new(HANDLE_REFUSED))
        }
        _ => Ok(()),
    }
}

/// One `Handle` check as a policy saw it: the context's member and key, and the handle.
type SeenHandle = (Option<MemberId>, Option<PlayerKey>, String);

/// Masks `darn` in chat, refuses lines with `spam`, refuses `admin` handles, and logs what it saw.
#[derive(Default)]
struct Filter {
    chat_rooms: Mutex<Vec<Option<LobbyId>>>,
    handles: Mutex<Vec<SeenHandle>>,
}

impl HubRequestPolicy for Filter {
    fn check(
        &self,
        context: &HubRequestContext<'_>,
        request: &HubRequestView<'_>,
    ) -> Result<(), HubPolicyError> {
        if let HubRequestView::Handle { handle } = request {
            lock(&self.handles).push((context.member, context.identity, (*handle).to_owned()));
        }
        no_admin_handles(context, request)
    }

    fn check_chat(
        &self,
        _: &HubRequestContext<'_>,
        request: &HubRequestView<'_>,
    ) -> Result<Option<String>, HubPolicyError> {
        let HubRequestView::Chat { room, text } = request else {
            return Ok(None);
        };
        lock(&self.chat_rooms).push(room.map(|r| r.lobby));
        if text.contains("spam") {
            return Err(HubPolicyError::new(CHAT_REFUSED));
        }
        if text.contains("blank") {
            return Ok(Some("   ".into()));
        }
        Ok(text.contains("darn").then(|| text.replace("darn", "****")))
    }

    fn name(&self) -> &str {
        "text_filter"
    }
}

fn hub() -> HubServer {
    HubServer::with_secret(HubSettings::default(), [1; 32])
}

/// `owner` creates a lobby, `guest` joins it; both event queues are drained.
fn lobby_of_two(hub: &mut HubServer) -> (MemberId, MemberId, LobbyId) {
    let owner = hub.connect("owner", 0).expect("owner");
    let guest = hub.connect("guest", 0).expect("guest");
    let lobby = hub.create(owner, &LobbySpec::default(), 0).expect("lobby");
    hub.join(guest, lobby, None, 0).expect("join");
    hub.take_events(owner);
    hub.take_events(guest);
    (owner, guest, lobby)
}

fn chat_texts(events: &[HubEvent]) -> Vec<String> {
    events
        .iter()
        .filter_map(|e| match e {
            HubEvent::Chat { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect()
}

fn policy_refused(hub: &HubServer, code: &str) -> u64 {
    hub.load().policy_refused.get(code).copied().unwrap_or(0)
}

// ---- core: handles ---------------------------------------------------------------------------

#[test]
fn a_policy_that_refuses_a_handle_fails_the_hello_with_its_code() {
    let mut hub = hub();
    hub.set_request_policy(no_admin_handles);
    assert_eq!(
        hub.connect("  The Admin ", 0),
        Err(HubError::Policy(HANDLE_REFUSED))
    );
    assert_eq!(hub.member_by_handle("The Admin"), None, "no session was opened");
    assert_eq!(policy_refused(&hub, HANDLE_REFUSED), 1);
    assert!(hub.connect("rook", 0).is_ok());
    assert_eq!(
        HubRequestView::Handle { handle: "x" }.kind(),
        "handle",
        "the stable kind name"
    );
}

#[test]
fn the_handle_view_is_the_cleaned_handle_with_the_proved_key_and_no_session() {
    let mut hub = hub();
    let filter = Arc::new(Filter::default());
    hub.set_request_policy(SharedFilter(Arc::clone(&filter)));
    let key = PlayerKey([9; 32]);
    let member = hub.connect_player(key, "  rook  ", 0).expect("rook");
    let seen = lock(&filter.handles).clone();
    assert_eq!(seen, [(None, Some(key), "rook".to_owned())]);
    // A reconnect under the same key is checked again: a policy installed since then applies.
    hub.set_request_policy(
        |_: &HubRequestContext<'_>, view: &HubRequestView<'_>| match view {
            HubRequestView::Handle { .. } => Err(HubPolicyError::new(HANDLE_REFUSED)),
            _ => Ok(()),
        },
    );
    assert_eq!(
        hub.connect_player(key, "rook", 10),
        Err(HubError::Policy(HANDLE_REFUSED))
    );
    assert_eq!(
        hub.member_by_handle("rook"),
        Some(member),
        "the session itself stays"
    );
}

/// Shares one `Filter` between the hub and the test.
struct SharedFilter(Arc<Filter>);

impl HubRequestPolicy for SharedFilter {
    fn check(
        &self,
        context: &HubRequestContext<'_>,
        request: &HubRequestView<'_>,
    ) -> Result<(), HubPolicyError> {
        self.0.check(context, request)
    }

    fn check_chat(
        &self,
        context: &HubRequestContext<'_>,
        request: &HubRequestView<'_>,
    ) -> Result<Option<String>, HubPolicyError> {
        self.0.check_chat(context, request)
    }

    fn name(&self) -> &str {
        self.0.name()
    }
}

// ---- core: chat ------------------------------------------------------------------------------

#[test]
fn a_policy_that_rewrites_chat_delivers_the_rewritten_text_to_the_other_members() {
    let mut hub = hub();
    let (owner, guest, lobby) = lobby_of_two(&mut hub);
    let filter = Arc::new(Filter::default());
    hub.set_request_policy(SharedFilter(Arc::clone(&filter)));
    hub.chat(guest, ChatScope::Lobby(lobby), "  darn it  ", 10)
        .expect("chat");
    assert_eq!(chat_texts(&hub.take_events(owner)), ["**** it"]);
    assert_eq!(
        chat_texts(&hub.take_events(guest)),
        ["**** it"],
        "the sender sees the rewrite"
    );
    assert_eq!(hub.chat_history(lobby), [(guest, "**** it".to_owned())]);
    // A line the policy leaves alone goes out as written.
    hub.chat(owner, ChatScope::Lobby(lobby), "hello", 20)
        .expect("chat");
    assert_eq!(chat_texts(&hub.take_events(guest)), ["hello"]);
    // Global chat: the room is `None`, and the rewrite reaches every session.
    hub.chat(owner, ChatScope::Global, "darn", 30).expect("global");
    assert_eq!(chat_texts(&hub.take_events(guest)), ["****"]);
    assert_eq!(lock(&filter.chat_rooms).clone(), [Some(lobby), Some(lobby), None]);
}

#[test]
fn a_refused_chat_line_changes_nothing_and_costs_no_rate() {
    let mut hub = HubServer::with_secret(
        HubSettings {
            chat_per_sec: 1,
            ..HubSettings::default()
        },
        [1; 32],
    );
    let (owner, guest, lobby) = lobby_of_two(&mut hub);
    hub.set_request_policy(Filter::default());
    assert_eq!(
        hub.chat(guest, ChatScope::Lobby(lobby), "buy spam", 10),
        Err(HubError::Policy(CHAT_REFUSED))
    );
    assert_eq!(
        hub.chat(guest, ChatScope::Global, "more spam", 10),
        Err(HubError::Policy(CHAT_REFUSED))
    );
    assert!(chat_texts(&hub.take_events(owner)).is_empty());
    assert!(hub.chat_history(lobby).is_empty());
    assert_eq!(policy_refused(&hub, CHAT_REFUSED), 2);
    // One line per second: the refused lines did not use this second's allowance.
    hub.chat(guest, ChatScope::Lobby(lobby), "hi", 10)
        .expect("allowed");
    hub.chat(guest, ChatScope::Global, "hi all", 10).expect("allowed");
    assert_eq!(chat_texts(&hub.take_events(owner)), ["hi", "hi all"]);
}

#[test]
fn a_rewrite_that_fails_the_hub_checks_is_refused_as_invalid_chat() {
    let mut hub = hub();
    let (owner, guest, lobby) = lobby_of_two(&mut hub);
    hub.set_request_policy(Filter::default());
    assert_eq!(
        hub.chat(guest, ChatScope::Lobby(lobby), "blank me", 10),
        Err(HubError::ChatInvalid)
    );
    assert!(chat_texts(&hub.take_events(owner)).is_empty());
    assert!(hub.chat_history(lobby).is_empty());
}

#[test]
fn a_closure_policy_allows_or_refuses_chat_and_sees_the_room() {
    let mut hub = hub();
    let (owner, guest, lobby) = lobby_of_two(&mut hub);
    hub.set_request_policy(
        |context: &HubRequestContext<'_>, view: &HubRequestView<'_>| match view {
            HubRequestView::Chat { room: Some(room), .. }
                if context.handle == Some("guest") && room.member_count == 2 =>
            {
                Err(HubPolicyError::new(CHAT_REFUSED))
            }
            _ => Ok(()),
        },
    );
    assert_eq!(
        hub.chat(guest, ChatScope::Lobby(lobby), "hi", 10),
        Err(HubError::Policy(CHAT_REFUSED))
    );
    hub.chat(guest, ChatScope::Global, "hi", 10)
        .expect("global is allowed");
    hub.chat(owner, ChatScope::Lobby(lobby), "hi", 10)
        .expect("the owner is allowed");
    assert_eq!(chat_texts(&hub.take_events(guest)), ["hi", "hi"]);
}

#[test]
fn the_game_protocol_policy_allows_every_handle_and_chat_line() {
    let mut hub = hub();
    hub.set_request_policy(GameProtocolPolicy {
        game_key: "regia.game".into(),
        game: "partner-game".into(),
        protocol_key: "regia.protocol".into(),
        allowed: vec!["1".into()],
        other_games: true,
        text: Some(|v| !v.contains('z')),
    });
    let a = hub.connect("zed", 0).expect("handles are not lobby text");
    hub.chat(a, ChatScope::Global, "zzz", 0)
        .expect("chat is not lobby text");
}

// ---- host: over the loopback -----------------------------------------------------------------

const STEP_MS: u64 = 10;
const HUB_ADDR: ([u8; 4], u16) = ([10, 9, 0, 1], 7811);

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
    fn new() -> Self {
        let net = LoopbackNet::new();
        let identity = ServerIdentity::from_private([0x42; 32]).expect("curve");
        let key = identity.public();
        let host = HubHost::new(
            net.bind(SocketAddr::from(HUB_ADDR)).expect("bind"),
            identity,
            HubSettings::default(),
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

    fn peer(&mut self, handle: &str) -> Peer {
        self.next_port += 1;
        let [hi, lo] = self.next_port.to_be_bytes();
        let socket = self
            .net
            .bind(SocketAddr::from(([10, 9, hi, lo], 4000)))
            .expect("bind");
        let config = HubClientConfig {
            handle: handle.into(),
            server_key: Some(self.key),
            clock: self.clock.clone(),
            ..HubClientConfig::default()
        };
        let backend = HubLobbyBackend::connect(socket, SocketAddr::from(HUB_ADDR), config).expect("pinned");
        Peer {
            backend,
            events: Vec::new(),
        }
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
}

#[test]
fn the_hub_host_answers_a_refused_handle_with_the_policy_code() {
    let mut rig = Rig::new();
    rig.host.set_request_policy(no_admin_handles);
    let mut refused = rig.peer("Admin");
    rig.run(&mut [&mut refused], |p| {
        matches!(p[0].backend.link_state(), HubLinkState::Ended(_))
    });
    assert_eq!(
        refused.backend.link_state(),
        HubLinkState::Ended(HANDLE_REFUSED.to_owned())
    );
    assert_eq!(refused.backend.local_member(), None);
    let mut admitted = rig.peer("rook");
    rig.run(&mut [&mut admitted], |p| p[0].backend.local_member().is_some());
    assert_eq!(
        rig.host.core().load().policy_refused.get(HANDLE_REFUSED),
        Some(&1)
    );
}

#[test]
fn the_hub_host_delivers_a_rewritten_chat_line_to_the_other_members() {
    let mut rig = Rig::new();
    rig.host.set_request_policy(Filter::default());
    let mut owner = rig.peer("owner");
    let mut guest = rig.peer("guest");
    rig.run(&mut [&mut owner, &mut guest], |p| {
        p.iter().all(|p| p.backend.local_member().is_some())
    });
    owner.backend.create(&LobbySpec::default()).expect("sent");
    rig.run(&mut [&mut owner, &mut guest], |p| {
        p[0].events
            .iter()
            .any(|e| matches!(e, LobbyEvent::Created { result: Ok(_), .. }))
    });
    let lobby = owner
        .events
        .iter()
        .find_map(|e| match e {
            LobbyEvent::Created { result: Ok(id), .. } => Some(*id),
            _ => None,
        })
        .expect("created");
    guest.backend.join(lobby).expect("sent");
    rig.run(&mut [&mut owner, &mut guest], |p| {
        p[1].events
            .iter()
            .any(|e| matches!(e, LobbyEvent::Entered { result: Ok(_), .. }))
    });
    guest.backend.send_chat(lobby, "darn it").expect("sent");
    let said = |p: &Peer| {
        p.events
            .iter()
            .filter_map(|e| match e {
                LobbyEvent::Chat { text, .. } => Some(text.clone()),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    rig.run(&mut [&mut owner, &mut guest], |p| !said(p[0]).is_empty());
    assert_eq!(said(&owner), ["**** it"]);
}
