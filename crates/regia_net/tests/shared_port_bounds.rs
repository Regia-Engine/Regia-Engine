// SPDX-License-Identifier: MPL-2.0
//! Spec 120 § 11.5 / adversarial row 14 (ADR-7981): the shared game port (`--shared-port`) never queues a datagram
//! longer than `MAX_DATAGRAM_BYTES` (no endpoint reads past it), and one half holds at most 4 MiB of datagrams. Counted
//! through the public `DatagramSocket` halves only, so the test runs unchanged against the code before the bound.

use std::net::SocketAddr;

use regia_net::client::{ClientConfig, NetClient};
use regia_net::handshake::{PacketKind, connected_header};
use regia_net::payload::protocol_id;
use regia_net::server::{NetServer, ServerConfig};
use regia_net::server_host::SharedPort;
use regia_net::socket::{DatagramSocket, LoopbackNet, LoopbackSocket, MAX_DATAGRAM_BYTES};
use regia_net::{CryptoMode, NetGame};

fn addr(text: &str) -> SocketAddr {
    text.parse().expect("address")
}

/// A connected payload from an address no handshake claimed: it goes to the session half.
fn payload(len: usize) -> Vec<u8> {
    let mut d = connected_header(PacketKind::Payload, 7).to_vec();
    d.resize(len, 0);
    d
}

/// Every datagram the session half delivers, read with a buffer as large as UDP allows.
fn drain(half: &mut dyn DatagramSocket) -> Vec<(usize, SocketAddr)> {
    let mut buf = vec![0u8; 65_536];
    std::iter::from_fn(|| half.recv_from(&mut buf).expect("recv")).collect()
}

#[test]
fn an_oversize_datagram_is_never_queued() {
    let net = LoopbackNet::new();
    let server = addr("10.20.0.1:7000");
    let (_port, mut session, _link) = SharedPort::split(Box::new(net.bind(server).expect("bind")), 42);
    let mut peer = net.bind(addr("10.20.0.2:1")).expect("bind");
    peer.send_to(&payload(100), server).expect("send");
    for _ in 0..10 {
        peer.send_to(&payload(65_000), server).expect("send");
    }
    peer.send_to(&payload(MAX_DATAGRAM_BYTES), server).expect("send");
    let got: Vec<usize> = drain(&mut session).into_iter().map(|(n, _)| n).collect();
    assert_eq!(
        got,
        vec![100, MAX_DATAGRAM_BYTES],
        "the 65,000-byte datagrams are dropped"
    );
}

#[test]
fn a_half_holds_at_most_4_mib() {
    let net = LoopbackNet::new();
    let server = addr("10.20.1.1:7000");
    let (_port, mut session, mut link) = SharedPort::split(Box::new(net.bind(server).expect("bind")), 42);
    let mut flood = net.bind(addr("10.20.1.2:1")).expect("bind");
    for _ in 0..4096 {
        flood.send_to(&payload(MAX_DATAGRAM_BYTES), server).expect("send");
    }
    // Reading the link half pumps the socket into both queues; the session half then holds what was kept.
    assert!(drain(&mut link).is_empty());
    let held: usize = drain(&mut session).into_iter().map(|(n, _)| n).sum();
    assert!(held > 0);
    assert!(held <= 4 * 1024 * 1024, "the session half held {held} B");
}

/// Which datagrams a [`Hop`] loses, and from when it uses its second port.
#[derive(Default)]
struct Path {
    lose_key_replies: usize,
    rebind_before_key_init: bool,
}

/// A client's path: it can lose `KeyReply`s, and its NAT can give the client another port between
/// the challenge and the first `KeyInit`.
struct Hop {
    before: LoopbackSocket,
    after: LoopbackSocket,
    moved: bool,
    path: Path,
}

impl DatagramSocket for Hop {
    fn send_to(&mut self, bytes: &[u8], dest: SocketAddr) -> std::io::Result<()> {
        if self.path.rebind_before_key_init && bytes.get(4) == Some(&(PacketKind::KeyInit as u8)) {
            self.moved = true;
        }
        if self.moved {
            self.after.send_to(bytes, dest)
        } else {
            self.before.send_to(bytes, dest)
        }
    }

    fn recv_from(&mut self, buf: &mut [u8]) -> std::io::Result<Option<(usize, SocketAddr)>> {
        loop {
            let got = if self.moved {
                self.after.recv_from(buf)?
            } else {
                self.before.recv_from(buf)?
            };
            if let Some((n, _)) = got
                && n > 4
                && buf[4] == PacketKind::KeyReply as u8
                && self.path.lose_key_replies > 0
            {
                self.path.lose_key_replies -= 1;
                continue;
            }
            return Ok(got);
        }
    }

    fn local_addr(&self) -> std::io::Result<SocketAddr> {
        self.before.local_addr()
    }
}

struct SessionGame;
impl NetGame for SessionGame {
    type Message = u32;
    type Input = u32;
    type JoinData = ();
    const GAME_ID: &'static str = "regia.test.shared_port.session";
    const PROTOCOL_VERSION: u32 = 1;
}

struct LinkGame;
impl NetGame for LinkGame {
    type Message = u32;
    type Input = u32;
    type JoinData = ();
    const GAME_ID: &'static str = "regia.test.shared_port.link";
    const PROTOCOL_VERSION: u32 = 1;
}

/// Joins a sealed session client over `path` through a port that also carries a link server.
/// Returns the time it connected at, if it did inside `limit_ms`, and the challenges the link
/// server answered with.
fn join_over(path: Path, limit_ms: u64) -> (Option<u64>, u64) {
    let net = LoopbackNet::new();
    let server = addr("10.20.2.1:7000");
    let config = || ServerConfig {
        crypto: CryptoMode::Required,
        ..ServerConfig::default()
    };
    let (_port, session, link) = SharedPort::split(
        Box::new(net.bind(server).expect("bind")),
        protocol_id::<LinkGame>(),
    );
    let mut session = NetServer::<SessionGame, _>::with_secret(session, config(), [3; 32]);
    let mut link = NetServer::<LinkGame, _>::with_secret(link, config(), [4; 32]);
    let hop = Hop {
        before: net.bind(addr("10.20.2.2:1")).expect("bind"),
        after: net.bind(addr("10.20.2.2:2")).expect("bind"),
        moved: false,
        path,
    };
    let mut client = NetClient::<SessionGame, _>::connect(
        hop,
        server,
        ClientConfig {
            crypto: CryptoMode::Required,
            ..ClientConfig::default()
        },
        &(),
    )
    .expect("join fits");
    for now in (0..limit_ms).step_by(5) {
        client.update(now);
        session.update(now);
        link.update(now);
        if client.is_connected() {
            return (Some(now), link.totals().datagrams_out);
        }
    }
    (None, link.totals().datagrams_out)
}

/// One lost `KeyReply` is ordinary loss: the client's resent `KeyInit` still belongs to the half that sent the
/// challenge, so the other half never sees it and cannot answer it with a challenge of its own.
#[test]
fn a_lost_key_reply_does_not_hand_the_handshake_to_the_other_layer() {
    let (joined, link_sent) = join_over(
        Path {
            lose_key_replies: 1,
            ..Path::default()
        },
        2_000,
    );
    assert_eq!(link_sent, 0, "the link answered a session client's handshake");
    assert!(joined.is_some(), "the session client never joined");
}

/// A `KeyInit` from an address with no challenge row reaches both halves. Neither minted a cookie for that address,
/// so neither may answer: a challenge of the wrong layer would take the client's handshake over. The client starts
/// over by itself.
#[test]
fn a_key_init_with_no_row_gets_no_challenge_from_the_wrong_layer() {
    let (joined, link_sent) = join_over(
        Path {
            rebind_before_key_init: true,
            ..Path::default()
        },
        9_500,
    );
    assert_eq!(link_sent, 0, "the link answered a session client's handshake");
    assert!(joined.is_some(), "the session client never joined");
}
