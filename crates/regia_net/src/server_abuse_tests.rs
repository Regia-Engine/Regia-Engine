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
