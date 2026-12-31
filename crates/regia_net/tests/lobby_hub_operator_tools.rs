// SPDX-License-Identifier: MPL-2.0
//! Operator moderation on a running `HubHost` (ADR-16453): address bans through the host, a
//! member's transport address, removing any lobby, operator key bans at `Hello` and `Create`, and
//! the bounded refusal log (`HubHost::take_refusals`).
//!
//! In-process loopback; time is the test clock (10 ms steps); nothing sleeps.

use std::net::{IpAddr, SocketAddr};

use regia_net::crypto::{PlayerIdentity, ServerIdentity, ServerKey};
use regia_net::lobby::hub::{
    HubClientConfig, HubClock, HubEvent, HubHost, HubLobbyBackend, HubMessage, HubRequest, HubSettings,
    HubWire,
};
use regia_net::lobby::{
    LeaveReason, LobbyBackend, LobbyEvent, LobbyId, LobbySpec, LobbyVisibility, MemberId,
};
use regia_net::{
    Channel, ClientConfig, ClientEvent, CryptoMode, LinkConfig, LoopbackNet, LoopbackSocket, NetClient,
    RateConfig, ServerConfig,
};

const STEP_MS: u64 = 10;
const HUB_ADDR: ([u8; 4], u16) = ([10, 8, 0, 1], 7830);

type Raw = NetClient<HubWire, LoopbackSocket>;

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

/// A raw hub endpoint: the requests a scripted client sends, and what it was sent.
struct RawPeer {
    link: Raw,
    events: Vec<HubEvent>,
}

impl Rig {
    fn new() -> Self {
        let net = LoopbackNet::new();
        let identity = ServerIdentity::from_private([0x44; 32]).expect("curve");
        let key = identity.public();
        let host = HubHost::with_config(
            net.bind(SocketAddr::from(HUB_ADDR)).expect("bind"),
            identity,
            HubSettings::default(),
            ServerConfig::default(),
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
            .bind(SocketAddr::from(([10, 8, 1, 2], self.next_port)))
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
        };
        self.run(&mut [&mut peer], &mut [], |p, _| {
            p[0].backend.local_member().is_some()
        });
        peer
    }

    /// A raw endpoint from `ip`, connected (the handshake done, no `Hello` yet).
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
        let mut raw = RawPeer {
            link,
            events: Vec::new(),
        };
        self.run(&mut [], &mut [&mut raw], |_, r| r[0].link.is_connected());
        raw
    }

    /// A raw endpoint from `ip` that says hello as `identity` under `handle` (a proof bound to
    /// its link), and waits for the answer.
    fn keyed(&mut self, ip: [u8; 4], identity: &PlayerIdentity, handle: &str) -> RawPeer {
        let mut raw = self.raw(ip);
        let binding = raw.link.handshake_hash().expect("sealed");
        let proof = identity.prove(&self.key, &binding).expect("proof");
        raw.send(HubRequest::Hello {
            handle: handle.into(),
            proof,
        });
        self.run(&mut [], &mut [&mut raw], |_, r| {
            r[0].welcome().is_some() || r[0].refused().is_some()
        });
        raw
    }

    fn step(&mut self, peers: &mut [&mut Peer], raws: &mut [&mut RawPeer]) {
        self.now += STEP_MS;
        self.clock.set_ms(self.now);
        for p in peers.iter_mut() {
            let events = p.backend.poll();
            p.events.extend(events);
        }
        for r in raws.iter_mut() {
            r.pump(self.now);
        }
        self.host.update(self.now);
        for p in peers.iter_mut() {
            let events = p.backend.poll();
            p.events.extend(events);
        }
        for r in raws.iter_mut() {
            r.pump(self.now);
        }
    }

    fn idle(&mut self, ms: u64, peers: &mut [&mut Peer], raws: &mut [&mut RawPeer]) {
        for _ in 0..ms / STEP_MS {
            self.step(peers, raws);
        }
    }

    /// Steps until `done` holds; fails after 2000 steps (20 s of test clock).
    fn run(
        &mut self,
        peers: &mut [&mut Peer],
        raws: &mut [&mut RawPeer],
        mut done: impl FnMut(&mut [&mut Peer], &mut [&mut RawPeer]) -> bool,
    ) {
        for _ in 0..2000 {
            if done(peers, raws) {
                return;
            }
            self.step(peers, raws);
        }
        panic!("the condition did not hold within 2000 steps");
    }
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
        self.link
            .send(Channel::GAME_RPC, &HubMessage::Request(rq))
            .expect("the raw link takes the request");
    }

    fn welcome(&self) -> Option<MemberId> {
        self.events.iter().find_map(|e| match e {
            HubEvent::Welcome { member, .. } => Some(*member),
            _ => None,
        })
    }

    fn reply(&self, request: u64) -> Option<Result<LobbyId, String>> {
        self.events.iter().find_map(|e| match e {
            HubEvent::Reply { request: r, result } if *r == request => Some(result.clone()),
            _ => None,
        })
    }

    fn refused(&self) -> Option<String> {
        self.events.iter().find_map(|e| match e {
            HubEvent::Refused { code } => Some(code.clone()),
            _ => None,
        })
    }

    fn refusals(&self) -> usize {
        self.events
            .iter()
            .filter(|e| matches!(e, HubEvent::Refused { .. }))
            .count()
    }
}

fn create_request(request: u64) -> HubRequest {
    let spec = LobbySpec::default();
    HubRequest::Create {
        request,
        visibility: spec.visibility,
        max_members: spec.max_members,
        joinable: spec.joinable,
        data: spec.data,
    }
}

fn player(secret: u8) -> PlayerIdentity {
    PlayerIdentity::from_private([secret; 32]).expect("curve")
}

/// A player key on the operator's ban list gets no session from `Hello`, and a session that was
/// open before the ban cannot create a lobby. Both answers are `hub_banned`; a key that is not
/// banned still opens a session and creates.
#[test]
fn an_operator_key_ban_refuses_hello_and_create() {
    let mut rig = Rig::new();
    let ann = player(0x11);
    let eve = player(0x12);
    let sam = player(0x13);
    let mut ann_link = rig.keyed([10, 8, 2, 1], &ann, "ann");
    assert!(ann_link.welcome().is_some(), "ann has a session before the ban");

    rig.host
        .core_mut()
        .set_operator_bans(&[ann.public(), eve.public()])
        .expect("ban list fits");

    let mut eve_link = rig.keyed([10, 8, 2, 2], &eve, "eve");
    assert_eq!(
        eve_link.refused(),
        Some("hub_banned".into()),
        "{:?}",
        eve_link.events
    );
    assert!(eve_link.welcome().is_none());
    assert!(rig.host.core().member_by_handle("eve").is_none());

    ann_link.send(create_request(1));
    rig.run(&mut [], &mut [&mut ann_link, &mut eve_link], |_, r| {
        r[0].reply(1).is_some()
    });
    assert_eq!(ann_link.reply(1), Some(Err("hub_banned".into())));
    assert_eq!(rig.host.report().lobbies, 0, "the banned key created nothing");

    let mut sam_link = rig.keyed([10, 8, 2, 3], &sam, "sam");
    assert!(sam_link.welcome().is_some(), "{:?}", sam_link.events);
    sam_link.send(create_request(2));
    rig.run(&mut [], &mut [&mut sam_link], |_, r| r[0].reply(2).is_some());
    assert!(matches!(sam_link.reply(2), Some(Ok(_))), "{:?}", sam_link.events);
    assert_eq!(rig.host.report().refused.get("hub_banned"), Some(&2));
}

/// The operator removes a lobby another member owns: the owner and every member get `Left` with
/// the operator's reason, and the lobby is gone from the core and the directory.
#[test]
fn an_operator_remove_lobby_closes_a_lobby_another_member_owns() {
    let mut rig = Rig::new();
    let mut owner = rig.client("owner");
    let mut pal = rig.client("pal");
    owner
        .backend
        .create(&LobbySpec {
            visibility: LobbyVisibility::Public,
            ..LobbySpec::default()
        })
        .expect("create");
    rig.run(&mut [&mut owner, &mut pal], &mut [], |p, _| {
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
    pal.backend.join(lobby).expect("join");
    rig.run(&mut [&mut owner, &mut pal], &mut [], |p, _| {
        p[1].events
            .iter()
            .any(|e| matches!(e, LobbyEvent::Entered { result: Ok(_), .. }))
    });
    let owner_id = owner.backend.local_member().expect("owner id");
    assert_eq!(rig.host.core().lobby_info(lobby).map(|i| i.owner), Some(owner_id));

    assert!(
        rig.host.remove_lobby(lobby, LeaveReason::Kicked),
        "the lobby existed"
    );
    let left = |p: &Peer| {
        p.events
            .iter()
            .any(|e| matches!(e, LobbyEvent::Left { lobby: l, reason: LeaveReason::Kicked } if *l == lobby))
    };
    rig.run(&mut [&mut owner, &mut pal], &mut [], |p, _| {
        left(p[0]) && left(p[1])
    });
    assert!(rig.host.core().lobby_info(lobby).is_none());
    assert!(rig.host.core().lobbies().iter().all(|card| card.id != lobby));
    assert_eq!(rig.host.report().lobbies, 0);
    assert!(!rig.host.remove_lobby(lobby, LeaveReason::Kicked), "already gone");

    // The members keep their sessions and may create again.
    owner.backend.create(&LobbySpec::default()).expect("create again");
    rig.run(&mut [&mut owner, &mut pal], &mut [], |p, _| {
        p[0].events
            .iter()
            .filter(|e| matches!(e, LobbyEvent::Created { result: Ok(_), .. }))
            .count()
            == 2
    });
}

/// `HubHost::ban_ip` drops the sessions on that address and refuses a new connection from it;
/// `unban_ip` admits it again. `member_addr` gives the operator the transport address to ban.
#[test]
fn an_address_ban_through_the_host_refuses_then_unban_admits() {
    let mut rig = Rig::new();
    let ip = [10, 8, 3, 1];
    let mut abuser = rig.raw(ip);
    abuser.send(HubRequest::Hello {
        handle: "abuser".into(),
        proof: Vec::new(),
    });
    rig.run(&mut [], &mut [&mut abuser], |_, r| r[0].welcome().is_some());
    let member = abuser.welcome().expect("session");
    let addr = rig
        .host
        .member_addr(member)
        .expect("a live member has an address");
    assert_eq!(addr.ip(), IpAddr::from(ip));
    assert_eq!(rig.host.member_addr(MemberId(u64::MAX)), None);

    rig.host.ban_ip(addr.ip(), 600);
    rig.idle(200, &mut [], &mut [&mut abuser]);
    assert!(
        rig.host.core().member_by_handle("abuser").is_none(),
        "the ban drops the session"
    );
    assert_eq!(rig.host.member_addr(member), None);

    // A new link from the banned address never completes its handshake.
    rig.next_port += 1;
    let mut again = RawPeer {
        link: NetClient::connect(
            rig.net.bind(SocketAddr::from((ip, rig.next_port))).expect("bind"),
            SocketAddr::from(HUB_ADDR),
            ClientConfig {
                crypto: CryptoMode::Required,
                server_key: Some(rig.key),
                ..ClientConfig::default()
            },
            &(),
        )
        .expect("fits"),
        events: Vec::new(),
    };
    rig.idle(2_000, &mut [], &mut [&mut again]);
    assert!(!again.link.is_connected(), "a banned address is refused");

    // Another address is not affected by the ban.
    let mut other = rig.raw([10, 8, 3, 2]);
    other.send(HubRequest::Hello {
        handle: "other".into(),
        proof: Vec::new(),
    });
    rig.run(&mut [], &mut [&mut other], |_, r| r[0].welcome().is_some());

    assert!(rig.host.unban_ip(addr.ip()), "the ban existed");
    assert!(!rig.host.unban_ip(addr.ip()), "and is gone");
    let mut back = rig.raw(ip);
    back.send(HubRequest::Hello {
        handle: "back".into(),
        proof: Vec::new(),
    });
    rig.run(&mut [], &mut [&mut back, &mut other], |_, r| {
        r[0].welcome().is_some()
    });
}

/// N refused requests give N entries from `take_refusals` (code, member, address), then none.
/// The log keeps the newest entries up to its capacity and counts what it dropped.
#[test]
fn take_refusals_returns_each_refusal_once_and_stays_bounded() {
    let mut rig = Rig::new();
    let ip = [10, 8, 4, 1];
    let mut stray = rig.raw(ip);
    assert!(rig.host.take_refusals().is_empty(), "nothing refused yet");

    // A request before `Hello` is refused `hub_no_session`; the entry has the link's address.
    const N: usize = 5;
    for _ in 0..N {
        stray.send(HubRequest::Heartbeat);
    }
    rig.run(&mut [], &mut [&mut stray], |_, r| r[0].refusals() == N);
    let taken = rig.host.take_refusals();
    assert_eq!(taken.len(), N, "{taken:?}");
    for refusal in &taken {
        assert_eq!(refusal.code, "hub_no_session");
        assert_eq!(refusal.member, None);
        assert_eq!(refusal.addr, Some(IpAddr::from(ip)));
    }
    assert!(rig.host.take_refusals().is_empty(), "each refusal is taken once");

    // A session's refusal names its member.
    let ann = player(0x21);
    let mut ann_link = rig.keyed([10, 8, 4, 2], &ann, "ann");
    let ann_member = ann_link.welcome().expect("session");
    ann_link.send(HubRequest::Join {
        request: 7,
        lobby: LobbyId(9_999),
        token: None,
    });
    rig.run(&mut [], &mut [&mut ann_link], |_, r| r[0].reply(7).is_some());
    let taken = rig.host.take_refusals();
    assert_eq!(taken.len(), 1, "{taken:?}");
    assert_eq!(taken[0].code, "lobby_not_found");
    assert_eq!(taken[0].member, Some(ann_member));
    assert_eq!(taken[0].addr, Some(IpAddr::from([10, 8, 4, 2])));

    // The log is bounded: past the capacity the oldest entries go and are counted.
    const CAP: usize = 8;
    const MORE: usize = 20;
    rig.host.set_refusal_capacity(CAP);
    let before = rig.host.report();
    for _ in 0..MORE {
        stray.send(HubRequest::Heartbeat);
    }
    rig.run(&mut [], &mut [&mut stray], |_, r| r[0].refusals() == N + MORE);
    let report = rig.host.report();
    assert!(report.recent_refusals.len() <= CAP);
    assert!(
        report.recent_refusals.iter().all(|r| r.addr.is_none()),
        "a report carries no session address"
    );
    assert_eq!(
        report.refusals_dropped - before.refusals_dropped,
        u64::try_from(MORE - CAP).expect("small")
    );
    let taken = rig.host.take_refusals();
    assert_eq!(taken.len(), CAP);
    assert!(taken.iter().all(|r| r.code == "hub_no_session"));
    assert!(rig.host.take_refusals().is_empty());
}
