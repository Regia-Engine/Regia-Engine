// SPDX-License-Identifier: MPL-2.0
//! Regressions for pending-reach expiry (ADR-11098).

use std::net::SocketAddr;

use regia_net::crypto::ServerIdentity;
use regia_net::lobby::hub::{
    ChatScope, HubEvent, HubHost, HubLimits, HubMessage, HubRequest, HubServer, HubSettings, HubWire,
    ReachOffer,
};
use regia_net::lobby::{LobbyId, LobbySpec, LobbyVisibility};
use regia_net::nat::{Candidate, CandidateKind};
use regia_net::{
    Channel, ClientConfig, ClientEnd, ClientEvent, CryptoMode, DisconnectReason, LinkConfig, LoopbackNet,
    LoopbackSocket, NetClient, RateConfig, ServerConfig,
};

/// Expiry is terminal information that a room snapshot cannot reconstruct after the join row
/// is deleted. A reader that drains a full outbox must still learn why its pending ask ended.
#[test]
fn review_expiry_denial_survives_a_full_but_draining_outbox() {
    let mut hub = HubServer::with_secret(
        HubSettings {
            outbox_cap: 16,
            chat_per_sec: 16,
            global_chat_per_sec: 16,
            ..HubSettings::default()
        },
        [81; 32],
    );
    // The denial-delivery cases run on a 5 s ask lifetime.
    hub.set_admission_limits(HubLimits {
        ask_timeout_ms: 5_000,
        ..HubLimits::default()
    });
    let owner = hub.connect("owner", 0).expect("owner");
    let asker = hub.connect("asker", 0).expect("asker");
    let lobby = hub.create(owner, &LobbySpec::default(), 0).expect("room");
    hub.offer_reach(
        owner,
        lobby,
        {
            // `ReachOffer` is `non_exhaustive` (ADR-10378): another crate assigns its fields.
            let mut offer = ReachOffer::default();
            offer.candidates = vec![Candidate::new(
                CandidateKind::Mapped,
                "203.0.113.1:7777".parse().expect("address"),
            )];
            offer
        },
        0,
    )
    .expect("offer");
    hub.join(asker, lobby, None, 0).expect("membership");
    hub.ask_reach(asker, lobby, ReachOffer::default(), 0)
        .expect("pending ask");
    drop(hub.take_events(owner));
    drop(hub.take_events(asker));

    // A legal chat burst fills the queue without overflowing it. The very next event is expiry.
    for line in 0..16 {
        hub.chat(owner, ChatScope::Global, &format!("line {line}"), 4_999)
            .expect("admitted chat");
    }
    hub.expire_reach(5_000);
    assert_eq!(hub.load().pending_asks, 0);
    assert_eq!(hub.load().expired_asks, 1);
    let events = hub.take_events(asker);
    assert!(hub.expire(5_000).is_empty(), "a reader that drains survives");
    assert!(
        events
            .iter()
            .any(|event| matches!(event, HubEvent::ReachDenied { lobby: denied } if *denied == lobby)),
        "expiry silently lost its ReachDenied at the outbox cap; resync cannot restore a deleted ask"
    );
}

struct RawHubClient {
    link: NetClient<HubWire, LoopbackSocket>,
    events: Vec<HubEvent>,
    ended: Option<ClientEnd>,
}

impl RawHubClient {
    fn pump(&mut self, now: u64) {
        self.link.update(now);
        while let Some(event) = self.link.poll_event() {
            match event {
                ClientEvent::Message {
                    message: HubMessage::Event(ev),
                    ..
                } => self.events.push(ev),
                ClientEvent::Ended(end) => self.ended = Some(end),
                _ => {}
            }
        }
    }

    fn send(&mut self, request: HubRequest) {
        self.link
            .send(Channel::GAME_RPC, &HubMessage::Request(request))
            .expect("queue hub request");
    }
}

struct HostFixture {
    host: HubHost<LoopbackSocket>,
    owner: RawHubClient,
    asker: RawHubClient,
    lobby: LobbyId,
    ask_ms: u64,
    now: u64,
}

fn setup_host_with_pending_ask(in_flight_cap: usize) -> HostFixture {
    let net = LoopbackNet::new();
    let hub_addr = SocketAddr::from(([198, 51, 100, 10], 7830));
    let identity = ServerIdentity::generate().expect("identity");
    let key = identity.public();
    let settings = HubSettings {
        outbox_cap: 16,
        chat_per_sec: 128,
        global_chat_per_sec: 128,
        reliable_msgs_per_s: 256,
        ..HubSettings::default()
    };
    let server_config = ServerConfig {
        link: LinkConfig {
            max_reliable_in_flight: in_flight_cap,
            rate: RateConfig {
                enabled: false,
                ..RateConfig::default()
            },
            message_caps: false,
            ..LinkConfig::default()
        },
        ..ServerConfig::default()
    };
    let mut host = HubHost::with_config(
        net.bind(hub_addr).expect("hub socket"),
        identity,
        settings,
        server_config,
    );
    host.set_limits(HubLimits {
        per_address_per_sec: 512,
        per_identity_per_sec: 512,
        per_address_ceiling_per_sec: 512,
        ask_timeout_ms: 5_000,
        ..HubLimits::default()
    });
    let mk_client = |ip: [u8; 4], port: u16| -> RawHubClient {
        let link = NetClient::connect(
            net.bind(SocketAddr::from((ip, port))).expect("client socket"),
            hub_addr,
            ClientConfig {
                crypto: CryptoMode::Required,
                server_key: Some(key),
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
        .expect("connect");
        RawHubClient {
            link,
            events: Vec::new(),
            ended: None,
        }
    };
    let mut owner = mk_client([198, 51, 100, 11], 6001);
    let mut asker = mk_client([198, 51, 100, 12], 6002);
    let mut now = 0u64;
    let step = |host: &mut HubHost<LoopbackSocket>,
                owner: &mut RawHubClient,
                asker: &mut RawHubClient,
                now: &mut u64| {
        *now += 10;
        owner.pump(*now);
        asker.pump(*now);
        host.update(*now);
        owner.pump(*now);
        asker.pump(*now);
    };
    for _ in 0..100 {
        step(&mut host, &mut owner, &mut asker, &mut now);
        if owner.link.is_connected() && asker.link.is_connected() {
            break;
        }
    }
    assert!(owner.link.is_connected() && asker.link.is_connected());
    owner.send(HubRequest::Hello {
        handle: "owner".into(),
        proof: Vec::new(),
    });
    asker.send(HubRequest::Hello {
        handle: "asker".into(),
        proof: Vec::new(),
    });
    owner.send(HubRequest::Create {
        request: 1,
        visibility: LobbyVisibility::Public,
        max_members: 4,
        joinable: true,
        data: Default::default(),
    });
    let mut lobby = None;
    for _ in 0..100 {
        step(&mut host, &mut owner, &mut asker, &mut now);
        lobby = owner.events.iter().find_map(|event| match event {
            HubEvent::Reply {
                request: 1,
                result: Ok(id),
            } => Some(*id),
            _ => None,
        });
        if lobby.is_some() && asker.events.iter().any(|e| matches!(e, HubEvent::Welcome { .. })) {
            break;
        }
    }
    let lobby = lobby.expect("created lobby");
    owner.send(HubRequest::Offer {
        lobby,
        offer: {
            // `ReachOffer` is `non_exhaustive` (ADR-10378): another crate assigns its fields.
            let mut offer = ReachOffer::default();
            offer.candidates = vec![Candidate::new(
                CandidateKind::Mapped,
                "203.0.113.10:7777".parse().expect("addr"),
            )];
            offer
        },
    });
    asker.send(HubRequest::Join {
        request: 2,
        lobby,
        token: None,
    });
    for _ in 0..100 {
        step(&mut host, &mut owner, &mut asker, &mut now);
        if asker
            .events
            .iter()
            .any(|e| matches!(e, HubEvent::Reply { request: 2, result: Ok(id) } if *id == lobby))
        {
            break;
        }
    }
    let ask_ms = now + 10;
    asker.send(HubRequest::AskReach {
        lobby,
        offer: ReachOffer::default(),
    });
    for _ in 0..100 {
        step(&mut host, &mut owner, &mut asker, &mut now);
        if owner
            .events
            .iter()
            .any(|e| matches!(e, HubEvent::ReachAsk { lobby: l, .. } if *l == lobby))
        {
            break;
        }
    }
    assert_eq!(host.core().load().pending_asks, 1);
    owner.events.clear();
    asker.events.clear();
    HostFixture {
        host,
        owner,
        asker,
        lobby,
        ask_ms,
        now,
    }
}

/// Pending-reach expiry through `HubHost::update` with `SendError::Backpressure` on the first event:
/// (1) when backpressure fills the asker's outbox to `outbox_cap`, expiry overflows and then the
///     next update's ACK clears backpressure, the asker stays connected and receives `ReachDenied`;
/// (2) when backpressure still blocks the first event during the overflowed drain, the host drops
///     the slow reader rather than leaving it connected without `ReachDenied`;
/// (3) when 15 chats + `ReachDenied` fit inside `outbox_cap` and backpressure hits event #0,
///     `requeue` preserves all 16 events and the asker receives `ReachDenied` once it ACKs.
#[test]
fn review_expiry_denial_through_hub_host_with_backpressure_on_first_event() {
    const IN_FLIGHT: usize = 24;

    // Helper: fill the asker's server-side reliable window to `IN_FLIGHT` in two batches of 12
    // (< `outbox_cap = 16`), pumping only the owner so the owner never overflows or hits
    // backpressure while the asker's next send returns `SendError::Backpressure(24)` on event #0.
    let fill_asker_wire = |f: &mut HostFixture| {
        for batch in 0..2 {
            for i in 0..12 {
                f.owner.send(HubRequest::Chat {
                    scope: ChatScope::Global,
                    text: format!("fill-wire-{batch}-{i}"),
                });
            }
            for _ in 0..4 {
                f.now += 10;
                f.owner.pump(f.now);
                f.host.update(f.now);
            }
        }
    };

    // (1) Backpressure holds 16 chats in the outbox; expiry fires at the cap before the ACK lands
    //     in `HubHost::update`, and the drain delivers the resync with `ReachDenied`.
    {
        let mut f = setup_host_with_pending_ask(IN_FLIGHT);
        fill_asker_wire(&mut f);
        // Now fill the asker's outbox to exactly `outbox_cap` (16); `drain` hits Backpressure on
        // the very first event and `requeue`s all 16 without overflowing.
        for i in 0..16 {
            f.owner.send(HubRequest::Chat {
                scope: ChatScope::Global,
                text: format!("fill-outbox {i}"),
            });
        }
        f.now = f.ask_ms + 4_900;
        f.owner.pump(f.now);
        f.host.update(f.now);
        assert!(
            f.host.core().member_by_handle("asker").is_some(),
            "non-overflowed backpressure keeps asker alive"
        );
        // Asker now wakes, reads the 24 in-flight messages, and queues its ACK to the hub socket.
        f.now = f.ask_ms + 5_000;
        f.asker.pump(f.now);
        // Inside `HubHost::update`: `expire_reach` runs FIRST against the full 16-event outbox,
        // then `server.receive` processes the ACK, then `drain_all` delivers the resync.
        f.host.update(f.now);
        assert_eq!(f.host.core().load().expired_asks, 1);
        assert!(
            f.host.core().member_by_handle("asker").is_some(),
            "draining asker survives the overflow resync"
        );
        for _ in 0..50 {
            f.now += 10;
            f.asker.pump(f.now);
            f.host.update(f.now);
            f.asker.pump(f.now);
            if f.asker
                .events
                .iter()
                .any(|e| matches!(e, HubEvent::ReachDenied { lobby } if *lobby == f.lobby))
            {
                break;
            }
        }
        assert!(f.asker.link.is_connected(), "asker stayed connected");
        assert!(
            f.asker
                .events
                .iter()
                .any(|e| matches!(e, HubEvent::ReachDenied { lobby } if *lobby == f.lobby)),
            "HubHost::update lost ReachDenied after backpressure-filled outbox overflow: {:?}",
            f.asker.events
        );
    }

    // (2) Backpressure still holds on event #0 when the overflowed outbox drains: the host must
    //     disconnect the slow reader (`Timeout`) rather than leave it connected without denial.
    {
        let mut f = setup_host_with_pending_ask(IN_FLIGHT);
        fill_asker_wire(&mut f);
        for i in 0..16 {
            f.owner.send(HubRequest::Chat {
                scope: ChatScope::Global,
                text: format!("fill-outbox {i}"),
            });
        }
        f.now = f.ask_ms + 4_900;
        f.owner.pump(f.now);
        f.host.update(f.now);
        // Do NOT pump asker: Backpressure still blocks event #0 when `expire_reach` overflows.
        f.now = f.ask_ms + 5_000;
        f.host.update(f.now);
        assert_eq!(f.host.core().load().expired_asks, 1);
        assert!(
            f.host.core().member_by_handle("asker").is_none(),
            "a link that cannot take the overflowed resync must be dropped, not left silent"
        );
        for _ in 0..20 {
            f.now += 10;
            f.asker.pump(f.now);
            f.host.update(f.now);
            if f.asker.ended.is_some() {
                break;
            }
        }
        assert_eq!(
            f.asker.ended,
            Some(ClientEnd::Disconnected(DisconnectReason::Timeout))
        );
    }

    // (3) 15 chats + `ReachDenied` = 16 (`outbox_cap`): Backpressure on event #0 defers without
    //     truncation or disconnect, and `ReachDenied` arrives once the asker ACKs.
    {
        let mut f = setup_host_with_pending_ask(IN_FLIGHT);
        fill_asker_wire(&mut f);
        for i in 0..15 {
            f.owner.send(HubRequest::Chat {
                scope: ChatScope::Global,
                text: format!("fill-15 {i}"),
            });
        }
        f.now = f.ask_ms + 4_900;
        f.owner.pump(f.now);
        f.host.update(f.now);
        // At expiry, asker still has Backpressure on event #0, so all 16 events are requeued.
        f.now = f.ask_ms + 5_000;
        f.host.update(f.now);
        assert_eq!(f.host.core().load().expired_asks, 1);
        assert!(
            f.host.core().member_by_handle("asker").is_some(),
            "16 events at the cap under backpressure must not overflow or drop asker"
        );
        for _ in 0..50 {
            f.now += 10;
            f.asker.pump(f.now);
            f.host.update(f.now);
            f.asker.pump(f.now);
            if f.asker
                .events
                .iter()
                .any(|e| matches!(e, HubEvent::ReachDenied { lobby } if *lobby == f.lobby))
            {
                break;
            }
        }
        assert!(f.asker.link.is_connected());
        assert!(
            f.asker
                .events
                .iter()
                .any(|e| matches!(e, HubEvent::ReachDenied { lobby } if *lobby == f.lobby)),
            "deferred ReachDenied inside outbox_cap was lost: {:?}",
            f.asker.events
        );
    }
}
