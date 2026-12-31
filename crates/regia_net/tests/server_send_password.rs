// SPDX-License-Identifier: MPL-2.0
//! Server encode refusal and live password replacement (ADR-10915).
mod common;

use common::{Duel, DuelMsg, Team};
use regia_net::prelude::*;
use regia_net::{CryptoMode, LoopbackSocket};

type Server = NetServer<Duel, LoopbackSocket>;
type Client = NetClient<Duel, LoopbackSocket>;

fn server(net: &LoopbackNet, password: Option<&str>) -> Server {
    NetServer::with_secret(
        net.bind(([127, 0, 0, 1], 7777).into()).expect("server"),
        ServerConfig {
            password: password.map(str::to_owned),
            ..Default::default()
        },
        [7; 32],
    )
}

fn client(net: &LoopbackNet, password: Option<&str>) -> Client {
    NetClient::connect(
        net.bind(([127, 0, 0, 1], 0).into()).expect("client"),
        ([127, 0, 0, 1], 7777).into(),
        ClientConfig {
            password: password.map(str::to_owned),
            ..Default::default()
        },
        &Team(0),
    )
    .expect("join")
}

fn pump(server: &mut Server, clients: &mut [&mut Client], now: &mut u64) {
    for _ in 0..30 {
        *now += 10;
        for client in clients.iter_mut() {
            client.update(*now);
        }
        server.update(*now);
    }
}

#[test]
fn failed_send_never_disconnects_the_recipient() {
    let net = LoopbackNet::new();
    let mut server = server(&net, None);
    let mut client = client(&net, None);
    let mut now = 0;
    pump(&mut server, &mut [&mut client], &mut now);
    let peer = client.peer_id().expect("connected");
    let result = server.send(peer, Channel::GAME_RPC, &DuelMsg::Chat("x".repeat(4097)));
    assert_eq!(
        result,
        Err(regia_net::SendError::Encode(WireError::TooLong {
            len: 4097,
            max: 4096
        }))
    );
    pump(&mut server, &mut [&mut client], &mut now);
    assert!(
        client.is_connected(),
        "no partial reliable frame reaches the client"
    );
    server
        .send(peer, Channel::GAME_RPC, &DuelMsg::Winner(7))
        .expect("good encode after failure");
    pump(&mut server, &mut [&mut client], &mut now);
    assert!(std::iter::from_fn(|| client.poll_event()).any(|e| matches!(
        e,
        ClientEvent::Message {
            message: DuelMsg::Winner(7),
            ..
        }
    )));
}

#[test]
fn failed_broadcast_is_atomic_and_counted_once() {
    let net = LoopbackNet::new();
    let mut server = server(&net, None);
    let mut a = client(&net, None);
    let mut b = client(&net, None);
    let mut now = 0;
    pump(&mut server, &mut [&mut a, &mut b], &mut now);
    assert!(a.is_connected() && b.is_connected());
    let bad = DuelMsg::Chat("x".repeat(4097));
    assert_eq!(
        server.broadcast(Channel::GAME_RPC, &bad),
        Err(regia_net::SendError::Encode(WireError::TooLong {
            len: 4097,
            max: 4096
        }))
    );
    assert_eq!(server.totals().encode_errors, 1);
    pump(&mut server, &mut [&mut a, &mut b], &mut now);
    assert!(a.is_connected() && b.is_connected());
    for c in [&mut a, &mut b] {
        assert!(!std::iter::from_fn(|| c.poll_event()).any(|e| matches!(e, ClientEvent::Message { .. })));
    }
    assert_eq!(server.broadcast(Channel::GAME_RPC, &DuelMsg::Winner(8)), Ok(0));
    pump(&mut server, &mut [&mut a, &mut b], &mut now);
    for c in [&mut a, &mut b] {
        assert!(std::iter::from_fn(|| c.poll_event()).any(|e| matches!(
            e,
            ClientEvent::Message {
                message: DuelMsg::Winner(8),
                ..
            }
        )));
    }
}

#[test]
fn an_empty_broadcast_still_reports_a_failed_encode() {
    let net = LoopbackNet::new();
    let mut server = server(&net, None);
    assert!(
        server
            .broadcast(Channel::GAME_RPC, &DuelMsg::Chat("x".repeat(4097)))
            .is_err()
    );
    assert_eq!(server.totals().encode_errors, 1);
    assert_eq!(server.totals().datagrams_out, 0);
}

#[test]
fn replacing_and_removing_passwords_preserves_live_peers_and_match() {
    let net = LoopbackNet::new();
    let mut server = server(&net, Some("old"));
    let mut admitted = client(&net, Some("old"));
    let mut now = 0;
    pump(&mut server, &mut [&mut admitted], &mut now);
    let peer = admitted.peer_id().expect("admitted");
    server.advance_tick(|_, _| {});
    let tick = server.status().tick;
    server.set_password(Some("new".into()));
    assert_eq!(server.status().tick, tick);
    assert_eq!(server.config().password.as_deref(), Some("new"));
    assert_eq!(server.status().peer_count, 1);
    assert_eq!(server.status().password_required, Some(true));
    let mut stale = client(&net, Some("old"));
    let mut fresh = client(&net, Some("new"));
    pump(
        &mut server,
        &mut [&mut admitted, &mut stale, &mut fresh],
        &mut now,
    );
    assert!(!stale.is_connected());
    assert!(fresh.is_connected());
    assert_eq!(server.totals().denied, 1);
    assert_eq!(admitted.peer_id(), Some(peer));
    assert!(admitted.is_connected());
    server.set_password(None);
    let mut open = client(&net, None);
    pump(&mut server, &mut [&mut admitted, &mut fresh, &mut open], &mut now);
    assert!(open.is_connected() && admitted.is_connected() && fresh.is_connected());
    assert_eq!(server.status().password_required, Some(false));
    server.set_password(Some("locked".into()));
    let mut missing = client(&net, None);
    pump(
        &mut server,
        &mut [&mut admitted, &mut fresh, &mut open, &mut missing],
        &mut now,
    );
    assert!(!missing.is_connected());
    assert!(open.is_connected() && admitted.is_connected() && fresh.is_connected());
}

#[test]
fn client_encode_failure_is_also_refused_before_queuing() {
    let net = LoopbackNet::new();
    let mut server = server(&net, None);
    let mut client = client(&net, None);
    let mut now = 0;
    pump(&mut server, &mut [&mut client], &mut now);
    assert!(
        client
            .send(Channel::GAME_RPC, &DuelMsg::Chat("x".repeat(4097)))
            .is_err()
    );
    assert_eq!(client.totals().encode_errors, 1);
    pump(&mut server, &mut [&mut client], &mut now);
    assert!(client.is_connected());
    assert_eq!(server.totals().malformed, 0);
}

#[test]
fn a_failed_encode_spends_no_reliable_send_token() {
    let net = LoopbackNet::new();
    let mut server: Server = NetServer::with_secret(
        net.bind(([127, 0, 0, 1], 7777).into()).expect("server"),
        ServerConfig {
            reliable_msgs_per_s: 1,
            ..Default::default()
        },
        [7; 32],
    );
    let mut c = client(&net, None);
    let mut now = 0;
    pump(&mut server, &mut [&mut c], &mut now);
    let peer = c.peer_id().expect("connected");
    let bad = DuelMsg::Chat("x".repeat(4097));
    assert!(server.send(peer, Channel::GAME_RPC, &bad).is_err());
    assert!(server.broadcast(Channel::GAME_RPC, &bad).is_err());
    assert_eq!(server.totals().encode_errors, 2);
    assert_eq!(server.send(peer, Channel::GAME_RPC, &DuelMsg::Winner(1)), Ok(()));
    assert_eq!(server.broadcast(Channel::GAME_RPC, &DuelMsg::Winner(2)), Ok(1));
    assert_eq!(server.totals().rate_limited, 1);
}

#[test]
fn an_old_challenge_cannot_admit_after_the_password_changes() {
    let net = LoopbackNet::new();
    let mut server = server(&net, Some("old"));
    let mut old = client(&net, Some("old"));
    // Request -> challenge -> response are separate deterministic steps. Rotate while the
    // response is on the wire, before the server admits it.
    old.update(10);
    server.update(10);
    old.update(20);
    server.set_password(Some("new".into()));
    server.update(20);
    let mut now = 20;
    pump(&mut server, &mut [&mut old], &mut now);
    assert!(!old.is_connected());
    assert_eq!(old.status().state, "disconnected:bad_password");
    assert_eq!(server.totals().accepted, 0);
    let mut fresh = client(&net, Some("new"));
    pump(&mut server, &mut [&mut fresh], &mut now);
    assert!(fresh.is_connected());
}

#[test]
fn unreliable_sends_also_refuse_partial_encodes() {
    let net = LoopbackNet::new();
    let mut server = server(&net, None);
    let mut c = client(&net, None);
    let mut now = 0;
    pump(&mut server, &mut [&mut c], &mut now);
    let bad = DuelMsg::Chat("x".repeat(4097));
    assert!(
        server
            .send(c.peer_id().expect("connected"), Channel::Unreliable, &bad)
            .is_err()
    );
    assert!(server.broadcast(Channel::Unreliable, &bad).is_err());
    assert_eq!(server.totals().encode_errors, 2);
    pump(&mut server, &mut [&mut c], &mut now);
    assert_eq!(
        c.totals().malformed,
        0,
        "no partial unreliable frame reached the decoder"
    );
    assert!(!std::iter::from_fn(|| c.poll_event()).any(|e| matches!(e, ClientEvent::Message { .. })));
    assert!(c.is_connected());
}

#[test]
fn an_empty_password_still_requires_the_empty_password_proof() {
    let net = LoopbackNet::new();
    let mut server = server(&net, None);
    server.set_password(Some(String::new()));
    let mut empty = client(&net, Some(""));
    let mut missing = client(&net, None);
    let mut now = 0;
    pump(&mut server, &mut [&mut empty, &mut missing], &mut now);
    assert!(empty.is_connected());
    assert_eq!(missing.status().state, "disconnected:bad_password");
    assert_eq!(server.status().password_required, Some(true));
}

/// A player held over from a lost host was admitted there: its ticket brings it back whatever
/// password it knows, because the lost host may have changed it during the match. Only that ticket
/// does, and only on a sealed link.
#[test]
fn a_ticket_adopted_from_a_lost_host_needs_no_new_password_proof() {
    let net = LoopbackNet::new();
    let mut server: Server = NetServer::with_secret(
        net.bind(([127, 0, 0, 1], 7777).into()).expect("server"),
        ServerConfig {
            password: Some("current".into()),
            resume_grace_ms: 60_000,
            ..Default::default()
        },
        [7; 32],
    );
    let held = [PeerId(3), PeerId(4), PeerId(5)];
    for (i, peer) in held.into_iter().enumerate() {
        server.adopt_dormant(peer, [i as u8 + 1; 16]).expect("adopted");
    }
    let returning = |ticket: [u8; 16], crypto: CryptoMode| -> Client {
        NetClient::connect(
            net.bind(([127, 0, 0, 1], 0).into()).expect("client"),
            ([127, 0, 0, 1], 7777).into(),
            ClientConfig {
                password: Some("earlier".into()),
                resume: Some(ticket),
                crypto,
                ..Default::default()
            },
            &Team(0),
        )
        .expect("join")
    };
    let mut back = returning([1; 16], CryptoMode::Required);
    let mut unknown = returning([9; 16], CryptoMode::Required);
    let mut plain = returning([2; 16], CryptoMode::Off);
    let mut now = 0;
    pump(&mut server, &mut [&mut back, &mut unknown, &mut plain], &mut now);
    assert_eq!(back.peer_id(), Some(held[0]), "{:?}", back.state());
    assert_eq!(unknown.status().state, "disconnected:bad_password");
    assert!(!plain.is_connected());
    // Once it has left for good, its ticket is a stranger's.
    back.disconnect();
    pump(&mut server, &mut [&mut back], &mut now);
    let mut again = returning([1; 16], CryptoMode::Required);
    pump(&mut server, &mut [&mut again], &mut now);
    assert_eq!(again.status().state, "disconnected:bad_password");
}
