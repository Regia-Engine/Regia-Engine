// SPDX-License-Identifier: MPL-2.0
//! X-04: exercise the existing hub join refusal vocabulary against its agent guide.

use std::net::SocketAddr;

use regia_net::crypto::{PlayerIdentity, ServerIdentity};
use regia_net::lobby::hub::{
    HubClientConfig, HubClock, HubError, HubEvent, HubHost, HubLinkState, HubLobbyBackend, HubMessage,
    HubRequest, HubServer, HubSettings, HubWire,
};
use regia_net::lobby::{LobbyBackend, LobbyError, LobbyEvent, LobbyId, LobbySpec, LobbyVisibility, MemberId};
use regia_net::{
    Channel, ClientConfig, ClientEvent, CryptoMode, LoopbackNet, LoopbackSocket, NetClient, NetServer,
    ServerConfig, ServerEvent,
};

const STEP_MS: u64 = 10;

#[test]
fn lobby_join_error_codes_are_documented() {
    let mut hub = HubServer::with_secret(HubSettings::default(), [3; 32]);
    let owner = hub.connect("owner", 0).expect("fixture owner");
    let guest = hub.connect("guest", 0).expect("fixture guest");
    let private_owner = hub.connect("private", 0).expect("fixture private owner");
    let friends_owner = hub.connect("friends", 0).expect("fixture friends owner");
    let public = hub.create(owner, &LobbySpec::default(), 0).expect("public");
    let mut hidden = Vec::new();
    for (owner, visibility) in [
        (private_owner, LobbyVisibility::Private),
        (friends_owner, LobbyVisibility::FriendsOnly),
    ] {
        hidden.push((
            owner,
            hub.create(
                owner,
                &LobbySpec {
                    visibility,
                    ..LobbySpec::default()
                },
                0,
            )
            .expect("hidden fixture"),
        ));
    }
    let code = |result: Result<(), HubError>| result.expect_err("fixture refusal").code();
    let mut observed = vec![
        code(hub.join(MemberId(u64::MAX), public, None, 0)),
        code(hub.join(owner, LobbyId(u64::MAX), None, 0)),
        code(hub.join(guest, LobbyId(u64::MAX), None, 0)),
    ];
    for (owner, lobby) in hidden {
        observed.push(code(hub.join(guest, lobby, None, 0)));
        // Visibility is checked before capacity: closing the hidden room must not reveal it.
        hub.set_joinable(owner, lobby, false, 0).expect("close hidden");
        observed.push(code(hub.join(guest, lobby, None, 0)));
    }
    hub.set_joinable(owner, public, false, 0).expect("close public");
    observed.push(code(hub.join(guest, public, None, 0)));
    assert_eq!(
        observed,
        [
            "hub_no_session",
            "already_in_lobby",
            "lobby_not_found",
            "lobby_not_found",
            "lobby_not_found",
            "lobby_not_found",
            "lobby_not_found",
            "lobby_full",
        ]
    );
    hub.set_joinable(owner, public, true, 0).expect("reopen public");
    hub.join(guest, public, None, 0).expect("join");
    hub.join(guest, public, None, 0).expect("idempotent retry");
    let guide = include_str!("../../../book/agents/net-lobby-hub.md");
    let section = guide
        .split("## Join refusal contract")
        .nth(1)
        .expect("agent guide needs the join-specific refusal contract");
    let section = section.split("\n## ").next().expect("section");
    for code in observed {
        assert!(
            section.contains(&format!("| `{code}` |")),
            "undocumented join code: {code}"
        );
        assert!(
            code.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        );
    }
    // Pin the exact session/host/backend contract for `hub_no_session` so the guide matches
    // `HubServer::join`, `HubHost::on_message`, and `HubLobbyBackend`.
    assert!(
        section.contains("No session row exists for this member id"),
        "hub_no_session row must narrow to missing session rows"
    );
    assert!(
        !section.contains("including a disconnected or expired session"),
        "hub_no_session row must not claim every disconnected/idle session fails join"
    );
    assert!(
        !section.contains("HubRequest::Join` reply carries these codes"),
        "guide must not claim HubRequest::Join Reply carries hub_no_session"
    );
    for required in [
        "HubServer::expire",
        "idle_ms",
        "resume_grace_ms",
        "HubEvent::Refused",
        "lobby_unavailable",
        "HubLobbyBackend::last_error",
    ] {
        assert!(
            section.contains(required),
            "join refusal contract must document `{required}`"
        );
    }
    for internal in ["hub_invite_only", "hub_friends_only"] {
        assert_eq!(hub.report().refused.get(internal), Some(&2));
    }
}

#[test]
fn hub_server_join_checks_session_row_not_idle_time() {
    let settings = HubSettings::default();
    let idle_ms = settings.idle_ms;
    let mut hub = HubServer::with_secret(settings, [7; 32]);
    let owner = hub.connect("owner", 0).expect("owner");
    let public = hub.create(owner, &LobbySpec::default(), 0).expect("public");
    let closed_owner = hub.connect("closed_owner", 0).expect("closed owner");
    let closed = hub
        .create(
            closed_owner,
            &LobbySpec {
                joinable: false,
                ..LobbySpec::default()
            },
            0,
        )
        .expect("closed");

    let guest_key = PlayerIdentity::generate().expect("key").public();
    let guest = hub.connect_player(guest_key, "guest", 0).expect("guest");

    // Past idle_ms without calling expire(): join touches the session row instead of reading idle time.
    let late = idle_ms + 5_000;
    hub.join(guest, public, None, late)
        .expect("idle session before expire still has a session row");
    hub.leave(guest, public, late);

    // Reconnect under the same player key reuses the session; join returns the normal lobby result.
    let reconnected = hub
        .connect_player(guest_key, "guest", late)
        .expect("reconnect keeps session");
    assert_eq!(reconnected, guest);
    assert_eq!(
        hub.join(reconnected, closed, None, late)
            .expect_err("closed lobby")
            .code(),
        "lobby_full"
    );

    // Only after expire() removes the idle session row does join return hub_no_session.
    let expired = hub.expire(late + idle_ms);
    assert!(expired.contains(&guest), "expected guest in {expired:?}");
    assert_eq!(
        hub.join(guest, public, None, late + idle_ms)
            .expect_err("expired session removed")
            .code(),
        "hub_no_session"
    );

    // Explicit disconnect() also removes the session row immediately.
    let dropped = hub.connect("dropped", late + idle_ms).expect("dropped");
    hub.disconnect(dropped);
    assert_eq!(
        hub.join(dropped, public, None, late + idle_ms)
            .expect_err("disconnected session removed")
            .code(),
        "hub_no_session"
    );
}

#[test]
fn hub_host_pre_hello_join_sends_refused_and_dormant_keeps_session() {
    let net = LoopbackNet::new();
    let hub_addr = SocketAddr::from(([10, 11, 0, 1], 7830));
    let identity = ServerIdentity::generate().expect("server identity");
    let server_key = identity.public();
    let mut host = HubHost::with_config(
        net.bind(hub_addr).expect("bind hub"),
        identity,
        HubSettings::default(),
        ServerConfig {
            resume_grace_ms: 60_000,
            ..ServerConfig::default()
        },
    );
    let clock = HubClock::manual(0);
    let mut now = 0u64;

    let connect_backend = |port: u16, handle: &str, player: Option<PlayerIdentity>| {
        HubLobbyBackend::connect(
            net.bind(SocketAddr::from(([10, 11, 1, 2], port))).expect("bind"),
            hub_addr,
            HubClientConfig {
                handle: handle.into(),
                server_key: Some(server_key),
                clock: clock.clone(),
                identity: player,
                ..HubClientConfig::default()
            },
        )
        .expect("pinned backend")
    };

    let mut owner_events = Vec::new();
    let owner = connect_backend(5101, "owner", None);
    let closed_owner = connect_backend(5102, "closed_owner", None);
    let mut closed_owner_events = Vec::new();
    for _ in 0..500 {
        if owner.local_member().is_some() && closed_owner.local_member().is_some() {
            break;
        }
        now += STEP_MS;
        clock.set_ms(now);
        owner_events.extend(owner.poll());
        closed_owner_events.extend(closed_owner.poll());
        host.update(now);
        owner_events.extend(owner.poll());
        closed_owner_events.extend(closed_owner.poll());
    }
    assert!(owner.local_member().is_some());
    assert!(closed_owner.local_member().is_some());

    owner.create(&LobbySpec::default()).expect("create public");
    closed_owner
        .create(&LobbySpec {
            joinable: false,
            ..LobbySpec::default()
        })
        .expect("create closed");
    let mut public = None;
    let mut closed = None;
    for _ in 0..500 {
        public = owner_events.iter().find_map(|e| match e {
            LobbyEvent::Created { result: Ok(id), .. } => Some(*id),
            _ => None,
        });
        closed = closed_owner_events.iter().find_map(|e| match e {
            LobbyEvent::Created { result: Ok(id), .. } => Some(*id),
            _ => None,
        });
        if public.is_some() && closed.is_some() {
            break;
        }
        now += STEP_MS;
        clock.set_ms(now);
        owner_events.extend(owner.poll());
        closed_owner_events.extend(closed_owner.poll());
        host.update(now);
        owner_events.extend(owner.poll());
        closed_owner_events.extend(closed_owner.poll());
    }
    let public = public.expect("public lobby");
    let closed = closed.expect("closed lobby");

    // 1. Pre-hello HubRequest::Join on HubHost returns HubEvent::Refused("hub_no_session"),
    //    never HubEvent::Reply.
    let mut raw: NetClient<HubWire, LoopbackSocket> = NetClient::connect(
        net.bind(SocketAddr::from(([10, 11, 2, 1], 5103)))
            .expect("bind raw"),
        hub_addr,
        ClientConfig {
            crypto: CryptoMode::Required,
            server_key: Some(server_key),
            ..ClientConfig::default()
        },
        &(),
    )
    .expect("raw connect");
    let mut raw_events = Vec::new();
    for _ in 0..500 {
        if raw.is_connected() {
            break;
        }
        now += STEP_MS;
        clock.set_ms(now);
        let _ = owner.poll();
        let _ = closed_owner.poll();
        raw.update(now);
        host.update(now);
        raw.update(now);
        while let Some(ev) = raw.poll_event() {
            if let ClientEvent::Message {
                message: HubMessage::Event(e),
                ..
            } = ev
            {
                raw_events.push(e);
            }
        }
    }
    assert!(raw.is_connected());
    raw.send(
        Channel::GAME_RPC,
        &HubMessage::Request(HubRequest::Join {
            request: 7,
            lobby: public,
            token: None,
        }),
    )
    .expect("send pre-hello join");
    for _ in 0..500 {
        if !raw_events.is_empty() {
            break;
        }
        now += STEP_MS;
        clock.set_ms(now);
        let _ = owner.poll();
        let _ = closed_owner.poll();
        raw.update(now);
        host.update(now);
        raw.update(now);
        while let Some(ev) = raw.poll_event() {
            if let ClientEvent::Message {
                message: HubMessage::Event(e),
                ..
            } = ev
            {
                raw_events.push(e);
            }
        }
    }
    assert_eq!(
        raw_events,
        vec![HubEvent::Refused {
            code: "hub_no_session".into(),
        }],
        "pre-hello Join must send HubEvent::Refused and never HubEvent::Reply"
    );
    assert_eq!(host.report().refused.get("hub_no_session"), Some(&1));
    // A clean goodbye (`DisconnectReason::Left`) removes the peer at once and takes no dormant
    // slot, so the dormant count below measures alice alone.
    let peers_before = host.server().peer_rows().len();
    raw.disconnect();
    now += STEP_MS;
    clock.set_ms(now);
    host.update(now);
    drop(raw);
    assert_eq!(host.server().peer_rows().len(), peers_before - 1);
    assert_eq!(host.server().dormant_peers().count(), 0);

    // 2. A link that drops inside resume_grace_ms keeps its session; reconnecting under the same
    //    player key gets that session back and Join returns normal HubEvent::Reply results.
    let alice_id = PlayerIdentity::generate().expect("alice identity");
    let alice_first = connect_backend(5104, "alice", Some(alice_id.clone()));
    for _ in 0..500 {
        if alice_first.local_member().is_some() {
            break;
        }
        now += STEP_MS;
        clock.set_ms(now);
        let _ = owner.poll();
        let _ = closed_owner.poll();
        let _ = alice_first.poll();
        host.update(now);
    }
    let alice_member = alice_first.local_member().expect("alice connected");
    // Keep alice_first unpolled without dropping it (Drop sends a clean goodbye) so the link
    // goes silent and times out into a dormant slot inside resume_grace_ms.
    let _alice_first_silent = alice_first;
    for _ in 0..(HubSettings::default().idle_ms + 1_000) / STEP_MS {
        now += STEP_MS;
        clock.set_ms(now);
        let _ = owner.poll();
        let _ = closed_owner.poll();
        host.update(now);
    }
    assert_eq!(host.server().dormant_peers().count(), 1);
    assert_eq!(host.core().member_by_handle("alice"), Some(alice_member));

    let alice_back = connect_backend(5105, "alice", Some(alice_id));
    let mut alice_events = Vec::new();
    for _ in 0..500 {
        if alice_back.local_member().is_some() {
            break;
        }
        now += STEP_MS;
        clock.set_ms(now);
        let _ = owner.poll();
        let _ = closed_owner.poll();
        alice_events.extend(alice_back.poll());
        host.update(now);
        alice_events.extend(alice_back.poll());
    }
    assert_eq!(alice_back.local_member(), Some(alice_member));

    let closed_req = alice_back.join(closed).expect("queue join closed");
    for _ in 0..500 {
        if alice_events
            .iter()
            .any(|e| matches!(e, LobbyEvent::Entered { request, .. } if *request == closed_req))
        {
            break;
        }
        now += STEP_MS;
        clock.set_ms(now);
        let _ = owner.poll();
        let _ = closed_owner.poll();
        alice_events.extend(alice_back.poll());
        host.update(now);
        alice_events.extend(alice_back.poll());
    }
    assert!(
        alice_events.contains(&LobbyEvent::Entered {
            request: closed_req,
            result: Err(LobbyError::Full),
        }),
        "expected lobby_full Reply on reconnected session: {alice_events:?}"
    );
    assert_eq!(alice_back.last_error().as_deref(), Some("lobby_full"));

    let ok_req = alice_back.join(public).expect("queue join public");
    for _ in 0..500 {
        if alice_events
            .iter()
            .any(|e| matches!(e, LobbyEvent::Entered { request, .. } if *request == ok_req))
        {
            break;
        }
        now += STEP_MS;
        clock.set_ms(now);
        let _ = owner.poll();
        let _ = closed_owner.poll();
        alice_events.extend(alice_back.poll());
        host.update(now);
        alice_events.extend(alice_back.poll());
    }
    assert!(alice_events.contains(&LobbyEvent::Entered {
        request: ok_req,
        result: Ok(public),
    }));

    let already_req = alice_back
        .join(LobbyId(u64::MAX))
        .expect("queue join while in lobby");
    for _ in 0..500 {
        if alice_events
            .iter()
            .any(|e| matches!(e, LobbyEvent::Entered { request, .. } if *request == already_req))
        {
            break;
        }
        now += STEP_MS;
        clock.set_ms(now);
        let _ = owner.poll();
        let _ = closed_owner.poll();
        alice_events.extend(alice_back.poll());
        host.update(now);
        alice_events.extend(alice_back.poll());
    }
    assert!(alice_events.contains(&LobbyEvent::Entered {
        request: already_req,
        result: Err(LobbyError::AlreadyInLobby),
    }));
    assert_eq!(alice_back.last_error().as_deref(), Some("already_in_lobby"));
}

#[test]
fn hub_backend_pre_welcome_refused_ends_pending_join_as_unavailable() {
    let net = LoopbackNet::new();
    let hub_addr = SocketAddr::from(([10, 12, 0, 1], 7831));
    let identity = ServerIdentity::generate().expect("server identity");
    let server_key = identity.public();
    let mut server: NetServer<HubWire, LoopbackSocket> = NetServer::new(
        net.bind(hub_addr).expect("bind server"),
        ServerConfig {
            identity: Some(identity),
            crypto: CryptoMode::Required,
            ..ServerConfig::default()
        },
    );

    let clock = HubClock::manual(0);
    let backend = HubLobbyBackend::connect(
        net.bind(SocketAddr::from(([10, 12, 1, 2], 5201))).expect("bind"),
        hub_addr,
        HubClientConfig {
            handle: "guest".into(),
            server_key: Some(server_key),
            clock: clock.clone(),
            ..HubClientConfig::default()
        },
    )
    .expect("pinned backend");

    // Queue a Join before Welcome arrives.
    let pending_req = backend.join(LobbyId(1)).expect("queued join");
    let mut events = Vec::new();
    let mut now = 0u64;
    let mut refused_sent = false;
    for _ in 0..500 {
        if matches!(backend.link_state(), HubLinkState::Ended(_)) && !events.is_empty() {
            break;
        }
        now += STEP_MS;
        clock.set_ms(now);
        events.extend(backend.poll());
        server.receive(now);
        while let Some(ev) = server.poll_event() {
            if let ServerEvent::Message {
                peer,
                message: HubMessage::Request(HubRequest::Hello { .. }),
                ..
            } = ev
                && !refused_sent
            {
                server
                    .send(
                        peer,
                        Channel::GAME_RPC,
                        &HubMessage::Event(HubEvent::Refused {
                            code: "hub_no_session".into(),
                        }),
                    )
                    .expect("send pre-welcome refused");
                refused_sent = true;
            }
        }
        server.flush(now);
        events.extend(backend.poll());
    }

    assert!(refused_sent, "server never received Hello");
    assert_eq!(backend.link_state(), HubLinkState::Ended("hub_no_session".into()));
    assert_eq!(backend.last_error().as_deref(), Some("hub_no_session"));
    let entered = events.iter().find_map(|e| match e {
        LobbyEvent::Entered { request, result } if *request == pending_req => Some(result.clone()),
        _ => None,
    });
    assert_eq!(
        entered.expect("pending join completed").map_err(|e| e.code()),
        Err("lobby_unavailable")
    );
}
