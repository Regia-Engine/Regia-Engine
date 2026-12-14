// SPDX-License-Identifier: MPL-2.0
//! Characterization of ADR-8666 residuals. A passing check records the remaining
//! behavior; it does not claim the residual is fixed.

use super::*;

/// Residual (a'): a message that would fail reassembly at the validated address
/// must remain unapplied at an unvalidated plain address (ADR-10077).
#[test]
fn an_unvalidated_plain_message_over_the_reassembly_limit_cannot_fail_the_peer() {
    let mut r = rig(ServerConfig {
        link: LinkConfig {
            max_reliable_message_bytes: 32,
            ..LinkConfig::default()
        },
        ..ServerConfig::default()
    });
    let _ = events(&mut r.server);
    let fragments = reliable_fragments(0, &[7; 64], 1_000);
    assert_eq!(fragments.len(), 1);
    let before = r.server.totals();
    forge_from(&mut r.server, r.token, addr(2, 6000), 1, &fragments[0]);
    assert!(r.server.conns.contains_key(&r.peer));
    assert_eq!(r.server.session.peer(r.peer).map(|p| p.addr), Some(r.client_addr));
    assert_eq!(
        r.server
            .peer_inbound(r.peer)
            .expect("peer stays")
            .malformed_points,
        0
    );
    assert_eq!(r.server.totals().malformed, before.malformed);
    assert_eq!(
        r.server.reassembly_budget().used(),
        0,
        "held bytes never enter reassembly"
    );
    assert!(
        events(&mut r.server).is_empty(),
        "no message or refusal before validation"
    );

    // Positive control: the identical message really exceeds the link's limit.
    forge_from(&mut r.server, r.token, r.client_addr, 1, &fragments[0]);
    let evs = events(&mut r.server);
    assert!(
        evs.iter().any(|e| matches!(
            e,
            ServerEvent::Rejected {
                kind: RejectKind::ReliableTooLong,
                ..
            }
        )),
        "{evs:?}"
    );
    assert!(!r.server.conns.contains_key(&r.peer));
}

/// KI61-4: an authenticated undecodable pending join counts malformed, has no
/// admitted peer to score, and cannot extend its original pending lifetime.
#[test]
fn pending_malformed_joins_are_counted_without_admission_and_expire() {
    let net = LoopbackNet::new();
    let server_addr = addr(1, 7000);
    let client_addr = addr(2, 5000);
    let mut server: NetServer<Mini, _> = NetServer::with_secret(
        net.bind(server_addr).expect("bind server"),
        ServerConfig {
            crypto: CryptoMode::Required,
            ..ServerConfig::default()
        },
        [9; 32],
    );
    let mut client = NetClient::<Mini, _>::connect(
        net.bind(client_addr).expect("bind client"),
        server_addr,
        ClientConfig {
            crypto: CryptoMode::Required,
            ..ClientConfig::default()
        },
        &(),
    )
    .expect("join fits");
    for now in 0..10 {
        if !server.pending.is_empty() {
            break;
        }
        client.update(now);
        server.receive(now);
        server.flush(now);
    }
    let created = server.pending.get(client_addr).expect("pending row").created_ms;
    // Read KeyReply, then discard the honest Join without delivering it.
    client.update(10);
    let mut buf = [0; MAX_DATAGRAM_BYTES];
    while server.socket.recv_from(&mut buf).expect("in-memory IO").is_some() {}
    let before = server.totals();
    let expiry = created + crypto::PENDING_TTL_MS;
    for now in [10, expiry - 1] {
        server.receive(now);
        for _ in 0..80 {
            let datagram = client
                .testing_seal_kind(SealedKind::Join as u8, &[])
                .expect("seal");
            server.handle_datagram(&datagram, client_addr);
        }
        assert_eq!(
            server.pending.get(client_addr).expect("row survives").created_ms,
            created
        );
        assert!(server.conns.is_empty(), "no peer exists to score");
        assert!(server.session().is_empty(), "no session admitted");
    }
    let after = server.totals();
    assert_eq!(after.malformed - before.malformed, 160);
    assert_eq!(after.opened_in - before.opened_in, 160);
    assert_eq!(after.auth_failed, before.auth_failed);
    assert_eq!(after.sealed_out, before.sealed_out, "no accept or deny sent");
    server.receive(expiry);
    assert!(server.pending.is_empty(), "malformed joins never refresh the TTL");
}

/// Residual (a''): knowledge of a plain token and spoofing its validated address
/// is enough to score the victim. This remains inherent to the unsealed mode.
#[test]
fn a_spoofed_validated_plain_address_still_scores_and_removes_the_victim() {
    let mut r = rig(ServerConfig::default());
    let before = r.server.totals().malformed;
    let count = MALFORMED_SCORE_LIMIT / MALFORMED_WEIGHT;
    // `forge` sets the clock after delivery. Set it before the first packet too,
    // so the entire burst uses one instant and no score leaks between packets.
    let now = r.server.now_ms;
    for seq in 0..count {
        r.forge(seq as u16, &[0x7F, 0, 0], now);
        if seq + 1 < count {
            assert_eq!(
                r.server
                    .peer_inbound(r.peer)
                    .expect("below limit")
                    .malformed_points,
                u64::from((seq + 1) * MALFORMED_WEIGHT)
            );
        }
    }
    assert_eq!(r.server.totals().malformed - before, u64::from(count));
    assert!(!r.server.conns.contains_key(&r.peer));
    assert!(left_with(
        &events(&mut r.server),
        DisconnectReason::MalformedPacket
    ));
}

/// Residual (d), X-03: copied-token forgeries at the validated address still
/// reach AEAD, up to the read cap, while leaving the peer's score and rate alone.
#[test]
fn copied_token_forgeries_still_cost_one_failed_open_per_datagram_up_to_the_read_cap() {
    let mut pair = sealed_pair();
    let mut forged = pair
        .client
        .testing_seal_kind(SealedKind::Payload as u8, &[])
        .expect("seal");
    *forged.last_mut().expect("tag") ^= 1;
    let mut sender = pair.client.into_socket();
    let server_addr = pair.server.socket.local_addr().expect("in-memory address");
    let count = MAX_DATAGRAMS_READ_PER_RECEIVE + 17;
    for _ in 0..count {
        sender.send_to(&forged, server_addr).expect("in-memory send");
    }
    let before = pair.server.totals();
    let now = pair.server.now_ms + 1;
    pair.server.receive(now);
    let after = pair.server.totals();
    assert_eq!(
        after.datagrams_in - before.datagrams_in,
        MAX_DATAGRAMS_READ_PER_RECEIVE as u64
    );
    assert_eq!(
        after.auth_failed - before.auth_failed,
        MAX_DATAGRAMS_READ_PER_RECEIVE as u64
    );
    assert_eq!(after.malformed, before.malformed);
    let status = pair.server.peer_inbound(pair.peer).expect("victim stayed");
    assert_eq!(status.malformed_points, 0);
    assert_eq!(status.flood_ms, 0);
    assert_eq!(status.over_rate_drops, 0);
    pair.server.receive(now + 1);
    let end = pair.server.totals();
    assert_eq!(end.auth_failed - before.auth_failed, count as u64);
    assert_eq!(end.datagrams_in - before.datagrams_in, count as u64);
    assert!(pair.server.conns.contains_key(&pair.peer));
}
