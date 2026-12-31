// SPDX-License-Identifier: MPL-2.0
//! `HubSettings::owner_timeout_ms` through `HubHost`: a listen lobby whose owner stops polling is
//! closed after the owner timeout and every listed member gets `Left` (`LeaveReason::Lost`); an
//! owner that keeps polling on the default heartbeat keeps its lobby; and with the setting unset a
//! silent owner's lobby stays open, as before. In-process loopback; time is the test clock
//! (10 ms steps); nothing sleeps.

use std::net::SocketAddr;

use regia_net::crypto::{ServerIdentity, ServerKey};
use regia_net::lobby::hub::{HubClientConfig, HubClock, HubHost, HubLobbyBackend, HubSettings};
use regia_net::lobby::{LeaveReason, LobbyBackend, LobbyEvent, LobbyId, LobbySpec};
use regia_net::{LoopbackNet, LoopbackSocket};

const STEP_MS: u64 = 10;
const HUB_ADDR: ([u8; 4], u16) = ([10, 7, 4, 1], 7830);
const OWNER_TIMEOUT_MS: u32 = 2_000;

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
    /// A silent peer is not polled: it sends nothing, heartbeats included.
    silent: bool,
}

impl Rig {
    fn new(settings: HubSettings) -> Self {
        let net = LoopbackNet::new();
        let identity = ServerIdentity::generate().expect("random");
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
            next_port: 6000,
        }
    }

    fn client(&mut self, handle: &str) -> Peer {
        self.next_port += 1;
        let socket = self
            .net
            .bind(SocketAddr::from(([10, 7, 5, 2], self.next_port)))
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
        let mut peer = Peer {
            backend,
            events: Vec::new(),
            silent: false,
        };
        self.run(&mut [&mut peer], |p| p[0].backend.local_member().is_some());
        peer
    }

    fn step(&mut self, peers: &mut [&mut Peer]) {
        self.now += STEP_MS;
        self.clock.set_ms(self.now);
        for p in peers.iter_mut().filter(|p| !p.silent) {
            let events = p.backend.poll();
            p.events.extend(events);
        }
        self.host.update(self.now);
        for p in peers.iter_mut().filter(|p| !p.silent) {
            let events = p.backend.poll();
            p.events.extend(events);
        }
    }

    /// Steps `ms` of test clock.
    fn idle(&mut self, ms: u64, peers: &mut [&mut Peer]) {
        for _ in 0..ms / STEP_MS {
            self.step(peers);
        }
    }

    /// Steps until `done` holds; fails after 2000 steps (20 s of test clock).
    fn run(&mut self, peers: &mut [&mut Peer], mut done: impl FnMut(&mut [&mut Peer]) -> bool) {
        for _ in 0..2000 {
            if done(peers) {
                return;
            }
            self.step(peers);
        }
        panic!("the condition did not hold within 2000 steps");
    }

    /// An owner with a listen lobby and one member in it.
    fn lobby_with_member(&mut self) -> (Peer, Peer, LobbyId) {
        let mut owner = self.client("owner");
        owner.backend.create(&LobbySpec::default()).expect("create");
        self.run(&mut [&mut owner], |p| created(p[0]).is_some());
        let lobby = created(&owner).expect("created");
        let mut member = self.client("member");
        member.backend.join(lobby).expect("join");
        self.run(&mut [&mut owner, &mut member], |p| {
            p[1].backend.lobby(lobby).is_some_and(|l| l.members.len() == 2)
                && p[0].backend.lobby(lobby).is_some_and(|l| l.members.len() == 2)
        });
        (owner, member, lobby)
    }
}

fn created(p: &Peer) -> Option<LobbyId> {
    p.events.iter().find_map(|e| match e {
        LobbyEvent::Created { result: Ok(id), .. } => Some(*id),
        _ => None,
    })
}

fn lost(p: &Peer, lobby: LobbyId) -> bool {
    p.events.contains(&LobbyEvent::Left {
        lobby,
        reason: LeaveReason::Lost,
    })
}

fn with_owner_timeout() -> HubSettings {
    HubSettings {
        owner_timeout_ms: Some(OWNER_TIMEOUT_MS),
        ..HubSettings::default()
    }
}

/// Acceptance: the owner stops polling; after `owner_timeout_ms` the lobby is gone from the hub
/// and the member is told `Left` with `Lost`. The owner's session outlives its lobby (the idle
/// timeout is longer); when it polls again it is told the same.
#[test]
fn a_lobby_whose_owner_stops_polling_is_closed_and_its_members_are_told() {
    let mut rig = Rig::new(with_owner_timeout());
    let (mut owner, mut member, lobby) = rig.lobby_with_member();
    assert_eq!(rig.host.report().lobbies, 1);

    owner.silent = true;
    rig.idle(u64::from(OWNER_TIMEOUT_MS) + 500, &mut [&mut owner, &mut member]);

    assert_eq!(rig.host.report().lobbies, 0, "the lobby was closed");
    assert!(
        rig.host.core().lobbies().iter().all(|c| c.id != lobby),
        "and unlisted"
    );
    assert_eq!(rig.host.core().owner_timeouts(), 1);
    assert!(
        lost(&member, lobby),
        "the member got the closed event: {:?}",
        member.events
    );
    assert!(member.backend.lobby(lobby).is_none());
    assert!(
        !member
            .events
            .iter()
            .any(|e| matches!(e, LobbyEvent::OwnerChanged { .. })),
        "the lobby was not handed to the member"
    );
    assert_eq!(
        rig.host.core().players().len(),
        2,
        "the owner's session is still held"
    );

    owner.silent = false;
    rig.run(&mut [&mut owner, &mut member], |p| lost(p[0], lobby));
    assert!(owner.backend.lobby(lobby).is_none());
}

/// An owner on the default heartbeat keeps its lobby well past the owner timeout: `Welcome`
/// advertises the owner timeout as the idle timeout, so the heartbeat comes every third of it.
#[test]
fn a_polling_owner_keeps_its_lobby_past_the_owner_timeout() {
    let mut rig = Rig::new(with_owner_timeout());
    let (mut owner, mut member, lobby) = rig.lobby_with_member();
    rig.idle(5 * u64::from(OWNER_TIMEOUT_MS), &mut [&mut owner, &mut member]);
    assert_eq!(rig.host.report().lobbies, 1);
    assert_eq!(rig.host.core().owner_timeouts(), 0);
    assert!(!lost(&member, lobby));
    assert!(member.backend.lobby(lobby).is_some());
}

/// Unset (the default), a silent owner's lobby stays open as before: the member stays in it.
#[test]
fn without_an_owner_timeout_a_silent_owner_keeps_its_lobby() {
    let mut rig = Rig::new(HubSettings::default());
    assert_eq!(HubSettings::default().owner_timeout_ms, None);
    let (mut owner, mut member, lobby) = rig.lobby_with_member();
    owner.silent = true;
    rig.idle(u64::from(OWNER_TIMEOUT_MS) + 500, &mut [&mut owner, &mut member]);
    assert_eq!(rig.host.report().lobbies, 1);
    assert!(!lost(&member, lobby));
    assert!(member.backend.lobby(lobby).is_some_and(|l| l.members.len() == 2));
}

/// The setting is clamped into `1..=idle_ms`, and the advertised idle timeout follows it.
#[test]
fn the_owner_timeout_is_clamped_to_the_idle_timeout() {
    let long = HubSettings {
        owner_timeout_ms: Some(90_000),
        ..HubSettings::default()
    }
    .sanitized();
    assert_eq!(long.owner_timeout_ms, Some(30_000));
    assert_eq!(long.advertised_idle_ms(), 30_000);
    let zero = HubSettings {
        owner_timeout_ms: Some(0),
        ..HubSettings::default()
    }
    .sanitized();
    assert_eq!(zero.owner_timeout_ms, Some(1));
    assert_eq!(
        with_owner_timeout().advertised_idle_ms(),
        u64::from(OWNER_TIMEOUT_MS)
    );
    assert_eq!(HubSettings::default().advertised_idle_ms(), 30_000);
}
