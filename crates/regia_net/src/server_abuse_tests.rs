// SPDX-License-Identifier: MPL-2.0
//! Server tests for the automatic bans of the abuse policy next to the host's own bans, relay
//! addresses and platform peers (ADR-16231).

use super::*;
use crate::session::MAX_BANS;
use crate::socket::{LoopbackNet, LoopbackSocket};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

#[derive(Debug, Clone, Copy)]
struct Mini;

impl NetGame for Mini {
    const GAME_ID: &'static str = "regia.test.server_abuse";
    const PROTOCOL_VERSION: u32 = 1;
    type JoinData = ();
    type Input = u8;
    type Message = Vec<u8>;
}

type Server = NetServer<Mini, LoopbackSocket>;

fn server() -> Server {
    let net = LoopbackNet::new();
    let addr = SocketAddr::from(([10, 0, 0, 1], 7000));
    NetServer::with_secret(net.bind(addr).expect("bind"), ServerConfig::default(), [9; 32])
}

fn ip(s: &str) -> IpAddr {
    s.parse().expect("ip")
}

/// `n` removals for flooding of a sealed peer at `ip`, as `drop_peer_with` reports them.
fn strikes(server: &mut Server, ip: IpAddr, n: u32) {
    for _ in 0..n {
        let ban = server.strike_for_abuse(SocketAddr::new(ip, 5000), DisconnectReason::Flood);
        server.apply_abuse_ban(ban);
    }
}

#[test]
fn an_automatic_ban_keeps_the_hosts_longer_ban_in_the_same_block() {
    let mut s = server();
    let (barred, neighbor) = (ip("2001:db8:1:2::bad"), ip("2001:db8:1:2::1"));
    s.ban_ip_exact(barred, "cheating", 0);
    strikes(&mut s, neighbor, 3);
    assert!(s.is_ip_banned(neighbor), "the block is banned");
    s.update(301_000);
    assert!(!s.is_ip_banned(neighbor), "the automatic ban ended");
    assert!(s.is_ip_banned(barred), "the host's permanent ban still holds");
}

#[test]
fn automatic_bans_never_push_a_ban_out_of_the_hosts_list() {
    let mut s = server();
    let barred = ip("203.0.113.7");
    s.ban_ip(barred, "cheating", 0);
    for i in 0..=MAX_BANS as u128 {
        let block = (0x2001_0db8_u128 << 96) | (i << 64) | 1;
        strikes(&mut s, IpAddr::V6(Ipv6Addr::from(block)), 3);
    }
    assert!(s.is_ip_banned(barred), "the host's oldest ban still holds");
    assert_eq!(s.session().bans().len(), 1);
    assert!(s.abuse_blocks() <= crate::abuse::ABUSE_TRACKED_BLOCKS);
}

#[test]
fn a_step_of_the_unix_clock_moves_no_automatic_ban() {
    let mut s = server();
    let hostile = ip("203.0.113.9");
    s.set_unix_now_s(1_000_000);
    strikes(&mut s, hostile, 3);
    s.set_unix_now_s(2_000_000);
    assert!(s.is_ip_banned(hostile), "a step forward ends no ban");
    s.set_unix_now_s(1_000);
    s.update(299_999);
    assert!(s.is_ip_banned(hostile));
    assert_eq!(s.abuse_bans(), [(AddrBlock::of(hostile), 1)]);
    s.update(300_000);
    assert!(!s.is_ip_banned(hostile), "a step back extends no ban");
    assert!(s.abuse_bans().is_empty());
}

#[test]
fn unban_lifts_an_automatic_ban_once() {
    let mut s = server();
    let hostile = ip("2001:db8:5:6::1");
    strikes(&mut s, hostile, 3);
    assert!(
        s.unban_ip(ip("2001:db8:5:6::2")),
        "any address of the block lifts it"
    );
    assert!(!s.is_ip_banned(hostile));
    assert!(!s.unban_ip(hostile));
}

/// A dual-stack socket reports an IPv4 relay as `::ffff:a.b.c.d`.
#[test]
fn a_relay_is_exempt_in_both_spellings() {
    let v4 = Ipv4Addr::new(198, 51, 100, 4);
    let mapped = IpAddr::V6(v4.to_ipv6_mapped());
    for (marked, seen) in [(IpAddr::V4(v4), mapped), (mapped, IpAddr::V4(v4))] {
        let mut s = server();
        s.add_relay_ip(marked);
        assert!(s.is_relay_ip(seen), "{marked} marked, {seen} seen");
        strikes(&mut s, seen, 3);
        assert!(!s.is_ip_banned(seen));
        assert_eq!(s.totals().abuse_strikes, 0);
    }
}

/// Peers of a platform transport differ only in the low 64 bits of their made-up addresses.
#[test]
fn one_platform_peers_ban_leaves_the_others_in() {
    let mut s = server();
    let peer = |id: u16| {
        let [a, b, c] = crate::addr_block::SYNTHETIC_PEER_PREFIX;
        IpAddr::V6(Ipv6Addr::new(a, b, c, 0, 0x110, 1, 0, id))
    };
    strikes(&mut s, peer(1), 3);
    assert!(s.is_ip_banned(peer(1)));
    assert!(!s.is_ip_banned(peer(2)));
}

fn mapped_relay() -> (Ipv4Addr, IpAddr) {
    let v4 = Ipv4Addr::new(198, 51, 100, 1);
    (v4, IpAddr::V6(v4.to_ipv6_mapped()))
}

fn relayed(
    net: &LoopbackNet,
    server: SocketAddr,
    ip: IpAddr,
    port: u16,
) -> crate::client::NetClient<Mini, LoopbackSocket> {
    crate::client::NetClient::connect(
        net.bind(SocketAddr::new(ip, port)).expect("bind client"),
        server,
        crate::client::ClientConfig::default(),
        &(),
    )
    .expect("join fits")
}

/// An IPv4 relay marked by its address, whose clients a dual-stack socket reports in the mapped form, is exempt from
/// the per-address peer cap.
#[test]
fn a_relay_seen_in_its_mapped_form_is_exempt_from_the_peer_cap() {
    let (v4, mapped) = mapped_relay();
    let net = LoopbackNet::new();
    let at = SocketAddr::from(([10, 0, 0, 1], 7000));
    let config = ServerConfig {
        max_peers: 16,
        max_peers_per_ip: 2,
        ..ServerConfig::default()
    };
    let mut s: Server = NetServer::with_secret(net.bind(at).expect("bind"), config, [9; 32]);
    s.add_relay_ip(IpAddr::V4(v4));
    let mut clients: Vec<_> = (0..4).map(|i| relayed(&net, at, mapped, 5000 + i)).collect();
    for now in 0..200 {
        for c in &mut clients {
            c.update(now * 5);
        }
        s.update(now * 5);
    }
    let joined = clients.iter().filter(|c| c.is_connected()).count();
    assert_eq!(joined, 4, "the relay's address counted as one player's");
}

/// Handshakes left half open through a relay do not lock the relay's other clients out: the per-address share of
/// half-open handshakes does not bind a shared address, and in a table one relay fills, its next client takes the
/// relay's oldest row.
#[test]
fn half_open_handshakes_through_a_relay_do_not_lock_its_other_clients_out() {
    for stalled in [crate::crypto::MAX_PENDING_PER_IP as u16, 64] {
        let relay = IpAddr::V4(Ipv4Addr::new(198, 51, 100, 1));
        let net = LoopbackNet::new();
        let at = SocketAddr::from(([10, 0, 0, 1], 7000));
        let config = ServerConfig {
            max_peers: 32,
            ..ServerConfig::default()
        };
        let mut s: Server = NetServer::with_secret(net.bind(at).expect("bind"), config, [9; 32]);
        s.add_relay_ip(relay);
        let mut now = 0;
        let mut half_open = Vec::new();
        for i in 0..stalled {
            // One client at a time, so the table holds every one of them half open: it never reads
            // the `KeyReply`, so it never sends its join.
            let mut c = relayed(&net, at, relay, 5000 + i);
            let before = s.pending.len();
            for _ in 0..20 {
                now += 1;
                if s.pending.len() > before {
                    break;
                }
                c.update(now);
                s.update(now);
            }
            half_open.push(c);
        }
        assert_eq!(
            s.pending.len(),
            usize::from(stalled),
            "every handshake is half open"
        );
        let mut honest = relayed(&net, at, relay, 9000);
        for _ in 0..100 {
            now += 5;
            honest.update(now);
            s.update(now);
        }
        assert!(
            honest.is_connected(),
            "{stalled} stalled handshakes: {:?}",
            honest.state()
        );
        assert!(s.pending.len() <= 64, "the table keeps its bound");
    }
}

/// Every in-process client of a [`crate::socket::HybridSocket`] has the same made-up address, so
/// one that keeps being removed must not get the others banned, and a wave of them may wait for
/// their key exchange together.
#[test]
fn in_process_clients_are_never_struck_as_one_address() {
    let net = LoopbackNet::new();
    let remote = net.bind(SocketAddr::from(([10, 0, 0, 1], 7000))).expect("bind");
    let socket = crate::socket::HybridSocket::new(remote).expect("hybrid");
    let endpoint = socket.local_endpoint();
    let locals = [(); 2].map(|()| socket.bind_local_client().expect("local"));
    let config = ServerConfig {
        handshakes_per_ip_per_s: 2,
        ..ServerConfig::default()
    };
    let mut server = NetServer::<Mini, _>::with_secret(socket, config, [9; 32]);
    let mut clients = locals.map(|socket| {
        crate::client::NetClient::<Mini, _>::connect(
            socket,
            endpoint,
            crate::client::ClientConfig::default(),
            &(),
        )
        .expect("join fits")
    });
    for now in 0..60 {
        for client in &mut clients {
            client.update(now);
        }
        server.update(now);
    }
    let [first, second] = clients.each_ref().map(|c| c.peer_id().expect("joined"));
    let shared = server.session.peer(first).expect("in").addr;
    assert!(server.peer_sealed(first), "a sealed link can be struck");
    for _ in 0..3 {
        let ban = server.strike_for_abuse(shared, DisconnectReason::MalformedPacket);
        server.apply_abuse_ban(ban);
    }
    server.drop_peer(first, DisconnectReason::MalformedPacket, true);
    assert!(server.session.peer(second).is_some(), "the other client stays");
    assert!(server.abuse_bans().is_empty());
    assert_eq!(server.totals().abuse_strikes, 0);
    // Six joins at once over a share of two: all wait.
    for port in 1..=6 {
        server.defer_key_init(&[0; 8], SocketAddr::new(shared.ip(), port));
    }
    assert_eq!(server.deferred_key_inits.len(), 6);
}
