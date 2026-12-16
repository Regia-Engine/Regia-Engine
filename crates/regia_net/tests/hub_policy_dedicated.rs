// SPDX-License-Identifier: MPL-2.0
//! The hub request policy (ADR-11065) on the dedicated-server hub: the request policy runs on
//! every lobby creation path (a dedicated server's own ownerless `Create` and a player's
//! `CreateDelegated`, not only a listen `Create`), on a dedicated lobby's offer, on a listen confirm,
//! and the per-change flush still sends a session the snapshot it is owed when it moves to wire 2.
//! The two new requests do not reuse an existing wire tag. Core only: no socket, the test clock is a
//! plain number, nothing sleeps.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use regia_net::crypto::binding::{prove_binding, prove_server_presence};
use regia_net::crypto::{PlayerIdentity, ServerIdentity, ServerKey};
use regia_net::lobby::hub::{
    BindingClaims, HubEvent, HubMessage, HubPolicyError, HubRequest, HubRequestContext, HubRequestView,
    HubServer, HubSettings, LobbyKind, PresencePolicy, ReachOffer, ServerPresence, encode_binding_payload,
    request_is_v2_only,
};
use regia_net::lobby::{LobbyServer, LobbySpec, MemberId};

const LINK_HASH: [u8; 32] = [0x5A; 32];
const REFUSED: &str = "game_not_allowed";

fn hub_identity() -> ServerIdentity {
    ServerIdentity::from_private([0x41; 32]).expect("curve")
}

fn game_identity() -> ServerIdentity {
    ServerIdentity::from_private([0x71; 32]).expect("curve")
}

fn player(secret: u8) -> PlayerIdentity {
    PlayerIdentity::from_private([secret; 32]).expect("curve")
}

fn open_hub(settings: HubSettings) -> (ServerKey, HubServer) {
    let identity = hub_identity();
    let key = identity.public();
    let mut hub = HubServer::with_secret(settings, [1; 32]);
    hub.set_hub_identity(identity);
    (key, hub)
}

fn presence(game: &ServerIdentity, hub: &ServerKey, proofs: Vec<Vec<u8>>) -> ServerPresence {
    ServerPresence {
        server_proof: prove_server_presence(game, hub, &LINK_HASH).expect("presence"),
        proofs,
        capacity: 8,
        load: 0,
        protocol: 1,
        game_version: "2".into(),
        relay_only: false,
        grace_ms: 0,
        bans: Vec::new(),
    }
}

fn binding(owner: &PlayerIdentity, hub: &ServerKey, server: ServerKey) -> Vec<u8> {
    let claims = BindingClaims {
        version: 1,
        server_key: server,
        expiry_ms: 0,
        serial: 1,
    };
    let payload = encode_binding_payload(&claims).expect("payload");
    prove_binding(owner, hub, &payload).expect("binding")
}

/// A server session on wire 2 that registered `game` with `proofs` (none: ownerless).
fn server(hub: &mut HubServer, hub_key: &ServerKey, proofs: Vec<Vec<u8>>) -> MemberId {
    let member = hub.connect("srv", 0).expect("server session");
    hub.note_link_hash(member, LINK_HASH);
    hub.set_wire(member, 2);
    let body = presence(&game_identity(), hub_key, proofs);
    hub.register_server(member, &body, 0).expect("register");
    member
}

fn spec(game: Option<&str>) -> LobbySpec {
    let mut s = LobbySpec::default();
    if let Some(game) = game {
        s.data.insert("game".into(), game.into());
    }
    s
}

/// Refuses a creation (any path) whose `game` data is not the test's game tag, and records every
/// view kind.
fn install_partner_only(hub: &mut HubServer) -> Arc<Mutex<Vec<&'static str>>> {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&seen);
    hub.set_request_policy(
        move |_: &HubRequestContext<'_>, view: &HubRequestView<'_>| -> Result<(), HubPolicyError> {
            if let Ok(mut log) = log.lock() {
                log.push(view.kind());
            }
            match view {
                HubRequestView::Create { data, .. }
                    if data.get("game").map(String::as_str) != Some("partner-game") =>
                {
                    Err(HubPolicyError::new(REFUSED))
                }
                _ => Ok(()),
            }
        },
    );
    seen
}

fn refused(hub: &HubServer) -> u64 {
    hub.report()
        .load
        .policy_refused
        .get(REFUSED)
        .copied()
        .unwrap_or(0)
}

#[test]
fn an_ownerless_server_create_runs_the_request_policy_before_publication() {
    let (hub_key, mut hub) = open_hub(HubSettings::default());
    let srv = server(&mut hub, &hub_key, Vec::new());
    let seen = install_partner_only(&mut hub);
    let gens = hub.generations();

    let err = hub.create(srv, &spec(None), 0).expect_err("no game key");
    assert_eq!(err.code(), REFUSED);
    let err = hub
        .create(srv, &spec(Some("other")), 0)
        .expect_err("another game");
    assert_eq!(err.code(), REFUSED);
    assert!(
        hub.lobbies().is_empty(),
        "a refused dedicated lobby is never listed"
    );
    assert_eq!(hub.generations(), gens, "the directory never moved");
    assert_eq!(refused(&hub), 2);

    let lobby = hub.create(srv, &spec(Some("partner-game")), 0).expect("allowed");
    let card = hub.lobbies().into_iter().find(|c| c.id == lobby).expect("listed");
    assert_eq!(card.kind, LobbyKind::Dedicated);
    assert_eq!(
        seen.lock().expect("log").as_slice(),
        ["create", "create", "create"]
    );
}

#[test]
fn a_delegated_create_runs_the_request_policy_and_assigns_nothing_when_refused() {
    let (hub_key, mut hub) = open_hub(HubSettings::default());
    let ann = player(0xA1);
    let game = game_identity();
    let srv = server(&mut hub, &hub_key, vec![binding(&ann, &hub_key, game.public())]);
    let owner = hub.connect_player(ann.public(), "ann", 0).expect("ann");
    hub.set_wire(owner, 2);
    let _ = hub.take_events(srv);
    install_partner_only(&mut hub);
    let gens = hub.generations();

    let err = hub
        .create_delegated(owner, &spec(Some("other")), game.public(), 0)
        .expect_err("refused before the lobby exists");
    assert_eq!(err.code(), REFUSED);
    assert!(hub.lobbies().is_empty());
    assert_eq!(hub.generations(), gens);
    assert!(
        !hub.take_events(srv)
            .iter()
            .any(|e| matches!(e, HubEvent::LobbyAssigned { .. })),
        "the server is not told about a refused lobby"
    );
    assert_eq!(refused(&hub), 1);

    let lobby = hub
        .create_delegated(owner, &spec(Some("partner-game")), game.public(), 0)
        .expect("allowed");
    assert!(hub.lobbies().iter().any(|c| c.id == lobby));
    assert!(
        hub.take_events(srv)
            .iter()
            .any(|e| matches!(e, HubEvent::LobbyAssigned { lobby: l, .. } if *l == lobby))
    );
}

#[test]
fn a_dedicated_offer_and_a_listen_confirm_are_checked_by_the_policy() {
    let (hub_key, mut hub) = open_hub(HubSettings::default());
    let srv = server(&mut hub, &hub_key, Vec::new());
    let dedicated = hub
        .create(srv, &spec(Some("partner-game")), 0)
        .expect("dedicated");
    let host = hub
        .connect_player(player(0x11).public(), "host", 0)
        .expect("host");
    let listen = hub.create(host, &spec(Some("partner-game")), 0).expect("listen");
    let views = Arc::new(Mutex::new(Vec::<(&'static str, BTreeMap<String, String>)>::new()));
    let log = Arc::clone(&views);
    hub.set_request_policy(
        move |_: &HubRequestContext<'_>, view: &HubRequestView<'_>| -> Result<(), HubPolicyError> {
            if let Ok(mut log) = log.lock() {
                log.push((view.kind(), view.lobby_data().cloned().unwrap_or_default()));
            }
            match view {
                HubRequestView::Offer { .. } | HubRequestView::SetServer { .. } => {
                    Err(HubPolicyError::new("closed_for_maintenance"))
                }
                _ => Ok(()),
            }
        },
    );

    // Installing it checked the two existing lobbies as `Create` views (both pass); count from here.
    let existing: Vec<&str> = views.lock().expect("log").drain(..).map(|(k, _)| k).collect();
    assert_eq!(existing, ["create", "create"]);
    let err = hub
        .offer_reach(srv, dedicated, ReachOffer::default(), 0)
        .expect_err("the server's offer is checked");
    assert_eq!(err.code(), "closed_for_maintenance");
    let addr = std::net::SocketAddr::from(([198, 51, 100, 9], 4400));
    let err = hub
        .confirm_session(host, listen, Some(LobbyServer::Address(addr)), 0)
        .expect_err("the confirm is checked");
    assert_eq!(err.code(), "closed_for_maintenance");
    let info = hub.lobby_info(listen).expect("room");
    assert!(info.server.is_none(), "a refused confirm changes nothing");

    let log = views.lock().expect("log");
    let kinds: Vec<&str> = log.iter().map(|(k, _)| *k).collect();
    assert_eq!(kinds, ["offer", "set_server"]);
    // The confirm's proposed data never carries the address (v0.7.2 stores a flag only).
    assert!(log[1].1.values().all(|v| !v.contains("198.51.100.9")));
    assert_eq!(
        hub.report().load.policy_refused.get("closed_for_maintenance"),
        Some(&2)
    );
}

#[test]
fn moving_to_wire_2_gets_its_snapshot_from_the_next_flush() {
    for presence in [PresencePolicy::All, PresencePolicy::OnRequest] {
        let settings = HubSettings {
            presence,
            ..HubSettings::default()
        };
        let (hub_key, mut hub) = open_hub(settings);
        let srv = server(&mut hub, &hub_key, Vec::new());
        let dedicated = hub
            .create(srv, &spec(Some("partner-game")), 0)
            .expect("dedicated");
        let browser = hub.connect_player(player(0xB2).public(), "bob", 0).expect("bob");
        hub.flush();
        let first = hub.take_events(browser);
        let cards = |events: &[HubEvent]| -> Vec<_> {
            events
                .iter()
                .filter_map(|e| match e {
                    HubEvent::Directory(page) => Some(page.lobbies.iter().map(|c| c.id).collect::<Vec<_>>()),
                    _ => None,
                })
                .flatten()
                .collect()
        };
        assert!(
            !cards(&first).contains(&dedicated),
            "{presence:?}: a wire-1 session is not sent a dedicated card"
        );
        // No directory or presence change: only the session's own cursor moved.
        let gens = hub.generations();
        hub.set_wire(browser, 2);
        hub.flush();
        assert_eq!(hub.generations(), gens);
        let second = hub.take_events(browser);
        assert!(
            cards(&second).contains(&dedicated),
            "{presence:?}: the wire-2 snapshot carries the dedicated card"
        );
    }
}

#[test]
fn the_new_requests_keep_their_own_tags_and_both_dialects() {
    let requests = [
        HubRequest::ListOnce { request: 7 },
        HubRequest::WatchPresence(true),
        HubRequest::AnnounceWire { version: 2 },
        HubRequest::RegisterServer {
            presence: presence(&game_identity(), &hub_identity().public(), Vec::new()),
        },
    ];
    for request in requests {
        let bytes = request.to_bytes().expect("encode");
        assert_eq!(
            HubMessage::decode_bounded(&bytes).expect("decode"),
            HubMessage::Request(request.clone()),
            "{request:?} round-trips as itself"
        );
    }
    assert!(!request_is_v2_only(&HubRequest::ListOnce { request: 1 }));
    assert!(!request_is_v2_only(&HubRequest::WatchPresence(false)));
    // The first byte is the tag. The new ones follow v0.7.2's last (26, `CloseLobby`).
    let tag = |r: HubRequest| r.to_bytes().expect("encode")[0];
    let close = tag(HubRequest::CloseLobby {
        lobby: regia_net::lobby::LobbyId(1),
    });
    assert_eq!(close, 26);
    assert_eq!(tag(HubRequest::ListOnce { request: 1 }), 27);
    assert_eq!(tag(HubRequest::WatchPresence(true)), 28);
}
