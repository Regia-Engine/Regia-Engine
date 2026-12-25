// SPDX-License-Identifier: MPL-2.0
//! Hub operator controls applied while the hub runs (ADR-16453): `HubHost::set_settings` changes
//! caps without dropping live sessions or lobbies, and `HubHost::set_notice` reaches clients that
//! speak hub wire 3 while older clients connect and receive nothing. An in-process loopback hub and
//! `HubLobbyBackend` clients on a manual clock stepped by 10 ms; nothing sleeps.

use std::net::SocketAddr;

use regia_net::crypto::{ServerIdentity, ServerKey};
use regia_net::lobby::hub::{
    HUB_WIRE_VERSION_V3, HubClientConfig, HubClock, HubHost, HubLinkState, HubLobbyBackend, HubNotice,
    HubSettings,
};
use regia_net::lobby::{LobbyBackend, LobbyError, LobbyEvent, LobbySpec, LobbyVisibility};
use regia_net::{LoopbackNet, LoopbackSocket};

const STEP_MS: u64 = 10;
const HUB_ADDR: ([u8; 4], u16) = ([10, 9, 4, 1], 7810);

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
    notices: Vec<HubNotice>,
}

impl Rig {
    fn new() -> Self {
        let net = LoopbackNet::new();
        let identity = ServerIdentity::generate().expect("random");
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

    /// A client that has not finished connecting. `wire2` tells it the hub speaks wire 2 before
    /// the hello, as a client that probed the hub's version does.
    ///
    /// Each client binds its own IPv4 address: the hub caps lobbies per source address
    /// (`lobbies_per_address`, default 2), and the lobby-cap test opens three.
    fn dial(&mut self, handle: &str, wire2: bool) -> Peer {
        self.next_port += 1;
        let host = u8::try_from(self.next_port - 5000).expect("fewer than 256 clients");
        let socket = self
            .net
            .bind(SocketAddr::from(([10, 9, 5, host], self.next_port)))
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
        .expect("connect");
        if wire2 {
            backend.note_hub_game_version("2");
        }
        Peer {
            backend,
            events: Vec::new(),
            notices: Vec::new(),
        }
    }

    fn client(&mut self, handle: &str, wire2: bool) -> Peer {
        let mut peer = self.dial(handle, wire2);
        self.run(&mut [&mut peer], |p| p[0].backend.local_member().is_some());
        peer
    }

    fn step(&mut self, peers: &mut [&mut Peer]) {
        self.now += STEP_MS;
        self.clock.set_ms(self.now);
        for p in peers.iter_mut() {
            p.events.extend(p.backend.poll());
            p.notices.extend(p.backend.take_notices());
        }
        self.host.update(self.now);
        for p in peers.iter_mut() {
            p.events.extend(p.backend.poll());
            p.notices.extend(p.backend.take_notices());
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

    fn settle(&mut self, peers: &mut [&mut Peer], steps: u32) {
        for _ in 0..steps {
            self.step(peers);
        }
    }
}

fn spec() -> LobbySpec {
    LobbySpec {
        visibility: LobbyVisibility::Public,
        max_members: 4,
        data: Default::default(),
        joinable: true,
    }
}

fn created(p: &Peer) -> Option<Result<regia_net::lobby::LobbyId, LobbyError>> {
    p.events.iter().rev().find_map(|e| match e {
        LobbyEvent::Created { result, .. } => Some(result.clone()),
        _ => None,
    })
}

fn operator_notices(p: &Peer) -> Vec<Option<String>> {
    p.notices
        .iter()
        .filter_map(|n| match n {
            HubNotice::Operator(text) => Some(text.clone()),
            _ => None,
        })
        .collect()
}

#[test]
fn lowering_lobby_cap_live_refuses_the_next_create_and_keeps_live_lobbies() {
    let mut rig = Rig::new();
    let mut ann = rig.client("ann", false);
    let mut bob = rig.client("bob", false);
    let mut cat = rig.client("cat", false);
    ann.backend.create(&spec()).expect("create");
    bob.backend.create(&spec()).expect("create");
    rig.run(&mut [&mut ann, &mut bob], |p| {
        created(p[0]).is_some() && created(p[1]).is_some()
    });
    let first = created(&ann).expect("ann's answer").expect("ann's lobby");
    let second = created(&bob).expect("bob's answer").expect("bob's lobby");
    assert_eq!(rig.host.core().lobbies().len(), 2);

    let mut settings = rig.host.core().settings().clone();
    settings.lobby_cap = 2;
    rig.host.set_settings(settings);
    assert_eq!(rig.host.core().settings().lobby_cap, 2);

    cat.backend.create(&spec()).expect("the request is sent");
    rig.run(&mut [&mut ann, &mut bob, &mut cat], |p| created(p[2]).is_some());
    assert_eq!(
        created(&cat),
        Some(Err(LobbyError::Platform("hub_lobby_cap".into()))),
        "a create over the lowered cap is refused"
    );
    let live: Vec<_> = rig.host.core().lobbies().iter().map(|c| c.id).collect();
    assert_eq!(live, vec![first, second], "the lobbies already open stay");
    assert!(ann.backend.local_member().is_some() && bob.backend.local_member().is_some());

    // Raising the cap again admits the next create.
    let mut settings = rig.host.core().settings().clone();
    settings.lobby_cap = 3;
    rig.host.set_settings(settings);
    cat.events.clear();
    cat.backend.create(&spec()).expect("the request is sent");
    rig.run(&mut [&mut ann, &mut bob, &mut cat], |p| created(p[2]).is_some());
    assert!(matches!(created(&cat), Some(Ok(_))), "got {:?}", created(&cat));
}

#[test]
fn lowering_session_cap_live_refuses_new_sessions_and_keeps_live_ones() {
    let mut rig = Rig::new();
    let mut ann = rig.client("ann", false);
    let mut bob = rig.client("bob", false);
    let mut settings = rig.host.core().settings().clone();
    settings.session_cap = 2;
    rig.host.set_settings(settings);
    assert_eq!(
        rig.host.server().config().max_peers,
        2,
        "the endpoint's peer cap follows the session cap"
    );

    let mut cat = rig.dial("cat", false);
    rig.run(&mut [&mut ann, &mut bob, &mut cat], |p| {
        matches!(p[2].backend.link_state(), HubLinkState::Ended(_))
    });
    assert!(
        cat.backend.local_member().is_none(),
        "the third session is refused"
    );
    rig.settle(&mut [&mut ann, &mut bob], 50);
    assert_eq!(
        rig.host.core().players().len(),
        2,
        "live sessions are never dropped"
    );
    assert_eq!(ann.backend.link_state(), HubLinkState::Connected);
    assert_eq!(bob.backend.link_state(), HubLinkState::Connected);
}

#[test]
fn a_notice_reaches_a_wire_3_client_within_one_flush() {
    let mut rig = Rig::new();
    let mut ann = rig.client("ann", true);
    let member = ann.backend.local_member().expect("a session");
    let mut ready = false;
    for _ in 0..100 {
        if rig.host.core().wire(member) == HUB_WIRE_VERSION_V3 {
            ready = true;
            break;
        }
        rig.step(&mut [&mut ann]);
    }
    assert!(ready, "the client announces wire 3 after its hello");
    rig.settle(&mut [&mut ann], 5);
    assert!(operator_notices(&ann).is_empty(), "no notice is set yet");

    rig.host
        .set_notice(Some("Maintenance at the top of the hour.".into()))
        .expect("a valid notice");
    rig.step(&mut [&mut ann]);
    assert_eq!(
        operator_notices(&ann),
        vec![Some("Maintenance at the top of the hour.".to_owned())],
        "one host update carries the notice to the client"
    );
    assert_eq!(
        ann.backend.notice().as_deref(),
        Some("Maintenance at the top of the hour.")
    );

    // A client that connects later gets the notice with its hello.
    let mut bob = rig.client("bob", true);
    rig.run(&mut [&mut ann, &mut bob], |p| !operator_notices(p[1]).is_empty());
    assert_eq!(
        bob.backend.notice().as_deref(),
        Some("Maintenance at the top of the hour.")
    );

    // Clearing it reaches both.
    rig.host.set_notice(None).expect("clear");
    rig.step(&mut [&mut ann, &mut bob]);
    assert_eq!(ann.backend.notice(), None);
    assert_eq!(bob.backend.notice(), None);
    assert_eq!(operator_notices(&ann).last(), Some(&None));
    assert!(
        ann.backend.last_error().is_none(),
        "got {:?}",
        ann.backend.last_error()
    );
}

#[test]
fn an_old_wire_client_connects_and_receives_no_notice() {
    let mut rig = Rig::new();
    rig.host
        .set_notice(Some("Servers restart soon.".into()))
        .expect("a valid notice");
    // A client that never learned the hub speaks wire 2 stays on wire 1 and announces nothing.
    let mut old = rig.client("old", false);
    let member = old.backend.local_member().expect("a session");
    rig.settle(&mut [&mut old], 50);
    rig.host
        .set_notice(Some("Servers restart now.".into()))
        .expect("a valid notice");
    rig.settle(&mut [&mut old], 50);
    assert_eq!(rig.host.core().wire(member), 1);
    assert!(operator_notices(&old).is_empty());
    assert_eq!(old.backend.notice(), None);
    assert_eq!(old.backend.link_state(), HubLinkState::Connected);
    assert!(
        old.backend.last_error().is_none(),
        "got {:?}",
        old.backend.last_error()
    );
}

#[test]
fn an_overlong_or_control_character_notice_is_refused() {
    let mut rig = Rig::new();
    let long = "x".repeat(regia_net::lobby::hub::MAX_NOTICE_BYTES + 1);
    assert!(rig.host.set_notice(Some(long)).is_err());
    assert!(rig.host.set_notice(Some("bell\u{7}".into())).is_err());
    assert_eq!(rig.host.notice(), None, "a refused notice changes nothing");
    rig.host
        .set_notice(Some("x".repeat(regia_net::lobby::hub::MAX_NOTICE_BYTES)))
        .expect("the longest notice fits");
}
