// SPDX-License-Identifier: MPL-2.0
//! RFC 5389 one-shot candidate source validation and game-socket exchange (ADR-11296).
use regia_net::nat::{CandidateKind, CandidateSource, stun::StunCandidates};

#[test]
fn one_request_accepts_only_the_matching_server_transaction_and_socket() {
    let server = "203.0.113.1:3478".parse().expect("test operation");
    let base = "0.0.0.0:7777".parse().expect("test operation");
    let mut source = StunCandidates::new(server, base, [7; 12], 100, 1000);
    let request = source.request(100).expect("test operation");
    assert_eq!(request.len(), 20);
    assert_eq!(&request[..8], &[0, 1, 0, 0, 0x21, 0x12, 0xa4, 0x42]);
    assert!(source.request(101).is_none());
    let mut response = request.to_vec();
    response[..4].copy_from_slice(&[1, 1, 0, 12]);
    response.extend_from_slice(&[0, 0x20, 0, 8, 0, 1, 0x3f, 0x73, 0xea, 0x12, 0xd5, 0x4b]);
    assert!(!source.on_response(base, &response, 110));
    assert!(source.candidates(base, 110).is_empty());
    assert!(source.on_response(server, &response, 110));
    let candidates = source.candidates(base, 111);
    assert_eq!(
        candidates[0].addr,
        "203.0.113.9:7777".parse().expect("test operation")
    );
    assert_eq!(candidates[0].kind, CandidateKind::ServerReflexive);
    assert!(
        source
            .candidates("0.0.0.0:8888".parse().expect("test operation"), 111)
            .is_empty()
    );
    assert!(source.candidates(base, 1100).is_empty());
}

#[test]
fn malformed_truncated_and_expired_replies_do_not_publish() {
    let server = "203.0.113.1:3478".parse().expect("test operation");
    let base = "0.0.0.0:7777".parse().expect("test operation");
    let mut source = StunCandidates::new(server, base, [1; 12], 0, 10);
    let request = source.request(0).expect("test operation");
    for n in 0..=request.len() {
        assert!(!source.on_response(server, &request[..n], 1));
    }
    assert!(source.request(10).is_none());
}

#[test]
fn ipv6_xor_address_uses_cookie_and_transaction_and_rejects_ambiguity() {
    let server = "[2001:db8::1]:3478".parse().expect("test operation");
    let base = "[::]:7777".parse().expect("test operation");
    let transaction = [0xab; 12];
    let mapped: std::net::Ipv6Addr = "2001:db8:1:2::12".parse().expect("test operation");
    let mut source = StunCandidates::new(server, base, transaction, 0, 1000);
    let mut response = source.request(0).expect("test operation").to_vec();
    response[..4].copy_from_slice(&[1, 1, 0, 24]);
    response.extend_from_slice(&[0, 0x20, 0, 20, 0, 2, 0x3f, 0x73]);
    let mut mask = [0xab; 16];
    mask[..4].copy_from_slice(&[0x21, 0x12, 0xa4, 0x42]);
    response.extend(mapped.octets().iter().zip(mask).map(|(a, b)| a ^ b));
    for n in 0..response.len() {
        assert!(!source.on_response(server, &response[..n], 1));
    }
    let mut wrong_transaction = response.clone();
    wrong_transaction[8] ^= 1;
    assert!(!source.on_response(server, &wrong_transaction, 1));
    let mut duplicate = response.clone();
    duplicate[2..4].copy_from_slice(&48_u16.to_be_bytes());
    duplicate.extend_from_slice(&response[20..]);
    assert!(!source.on_response(server, &duplicate, 1));
    let mut bad_attr = response.clone();
    bad_attr[22..24].copy_from_slice(&21_u16.to_be_bytes());
    assert!(!source.on_response(server, &bad_attr, 1));
    assert!(source.on_response(server, &response, 1));
    assert_eq!(
        source.candidates(base, 2)[0].addr.ip(),
        std::net::IpAddr::V6(mapped)
    );
}

#[test]
fn udp_exchange_uses_the_game_socket_and_gathers_the_observed_port() {
    use regia_net::nat::gather;
    use std::net::UdpSocket;
    let server = UdpSocket::bind("127.0.0.1:0").expect("test operation");
    let game = UdpSocket::bind("127.0.0.1:0").expect("test operation");
    let base = game.local_addr().expect("test operation");
    let destination = server.local_addr().expect("test operation");
    // Timeouts are deadlock guards, not test performance budgets.
    for socket in [&server, &game] {
        socket
            .set_read_timeout(Some(std::time::Duration::from_secs(5)))
            .expect("test operation");
    }
    let mut source = StunCandidates::new(destination, base, [3; 12], 0, 1000);
    game.send_to(&source.request(0).expect("test operation"), destination)
        .expect("test operation");
    let mut buffer = [0; 128];
    let (len, sender) = server.recv_from(&mut buffer).expect("test operation");
    assert_eq!(sender, base);
    assert_eq!(len, 20);
    let mut reply = buffer[..len].to_vec();
    reply[..4].copy_from_slice(&[1, 1, 0, 12]);
    reply.extend_from_slice(&[0, 0x20, 0, 8, 0, 1]);
    reply.extend_from_slice(&(sender.port() ^ 0x2112).to_be_bytes());
    reply.extend_from_slice(&[0xea, 0x12, 0xd5, 0x4b]);
    server.send_to(&reply, sender).expect("test operation");
    let (len, sender) = game.recv_from(&mut buffer).expect("test operation");
    assert!(source.on_response(sender, &buffer[..len], 1));
    let mut sources: Vec<Box<dyn CandidateSource>> = vec![Box::new(source)];
    let candidates = gather(&mut sources, base, 2);
    assert_eq!(candidates.len(), 1);
    assert_eq!(candidates[0].addr.port(), base.port());
    assert_eq!(candidates[0].kind, CandidateKind::ServerReflexive);
}

#[test]
fn a_dual_stack_game_socket_can_publish_an_ipv4_mapping() {
    let server = "203.0.113.1:3478".parse().expect("test operation");
    let base = "[::]:7777".parse().expect("test operation");
    let mut source = StunCandidates::new(server, base, [7; 12], 0, 1000);
    let mut response = source.request(0).expect("test operation").to_vec();
    response[..4].copy_from_slice(&[1, 1, 0, 12]);
    response.extend_from_slice(&[0, 0x20, 0, 8, 0, 1, 0x3f, 0x73, 0xea, 0x12, 0xd5, 0x4b]);
    assert!(source.on_response(server, &response, 1));
    assert_eq!(
        source.candidates(base, 2)[0].addr,
        "203.0.113.9:7777".parse().expect("test operation")
    );
    assert!(
        source
            .candidates("[::]:8888".parse().expect("test operation"), 2)
            .is_empty()
    );
}
