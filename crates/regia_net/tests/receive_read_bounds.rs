// SPDX-License-Identifier: MPL-2.0
//! The bounds of one server receive under hostile floods (ADR-10562).
//!
//! KI-NT-020: a socket that reads in batches (`recvmmsg`) lets one receive read up to
//! `MAX_DATAGRAMS_READ_PER_BATCHED_RECEIVE` datagrams, so cheap floods past the old single-read cap
//! no longer hold other peers back. KI-NT-018 (d): a forger with a copied session token who spoofs a
//! sealed peer's validated address makes the server do one AEAD open per forged datagram; the
//! batched read must not raise that work above the single-read bound, so a receive stops reading
//! once `MAX_DATAGRAMS_READ_PER_RECEIVE` datagrams cost a peer-record open.

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, PoisonError};

use regia_net::LoopbackSocket;
use regia_net::handshake::{PacketKind, split_datagram};
use regia_net::prelude::*;
use regia_net::server::{MAX_DATAGRAMS_READ_PER_BATCHED_RECEIVE, MAX_DATAGRAMS_READ_PER_RECEIVE};

#[derive(Debug)]
struct Game;

#[derive(Debug, Clone, PartialEq)]
struct Ping(u8);

impl NetCodec for Ping {
    fn encode(&self, w: &mut WireWriter) {
        w.u8(self.0);
    }

    fn decode(r: &mut WireReader<'_>) -> Result<Self, WireError> {
        Ok(Ping(r.u8()?))
    }
}

impl NetGame for Game {
    type Message = Ping;
    type Input = Ping;
    type JoinData = ();
    const GAME_ID: &'static str = "regia.test.receive_read_bounds";
    const PROTOCOL_VERSION: u32 = 1;
}

#[derive(Debug, Default)]
struct Wire {
    /// Datagrams queued ahead of the in-memory network's (a flood in the kernel queue).
    injected: VecDeque<(Vec<u8>, SocketAddr)>,
    /// The newest sealed datagram the server received from `tap_from`.
    tapped: Option<Vec<u8>>,
    tap_from: Option<SocketAddr>,
}

/// The server's socket: injected datagrams first, then the in-memory network; it reads in batches
/// like `recvmmsg` (the trait's default batch over `recv_from`).
#[derive(Debug)]
struct FloodSocket {
    inner: LoopbackSocket,
    wire: Arc<Mutex<Wire>>,
}

impl DatagramSocket for FloodSocket {
    fn send_to(&mut self, bytes: &[u8], dest: SocketAddr) -> std::io::Result<()> {
        self.inner.send_to(bytes, dest)
    }

    fn recv_from(&mut self, buf: &mut [u8]) -> std::io::Result<Option<(usize, SocketAddr)>> {
        let mut wire = self.wire.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((bytes, from)) = wire.injected.pop_front() {
            let n = bytes.len().min(buf.len());
            buf[..n].copy_from_slice(&bytes[..n]);
            return Ok(Some((n, from)));
        }
        let got = self.inner.recv_from(buf)?;
        if let Some((n, from)) = got
            && wire.tap_from == Some(from)
            && split_datagram(&buf[..n]).is_some_and(|(kind, _)| kind == PacketKind::Sealed)
        {
            wire.tapped = Some(buf[..n].to_vec());
        }
        Ok(got)
    }

    fn batches_receive(&self) -> bool {
        true
    }

    fn local_addr(&self) -> std::io::Result<SocketAddr> {
        self.inner.local_addr()
    }
}

fn server_addr() -> SocketAddr {
    SocketAddr::from(([10, 0, 0, 1], 7000))
}

/// A non-loopback client address: `CryptoMode::Auto` seals the link.
fn client_addr() -> SocketAddr {
    SocketAddr::from(([10, 0, 7, 2], 5000))
}

struct Rig {
    _net: LoopbackNet,
    wire: Arc<Mutex<Wire>>,
    server: NetServer<Game, FloodSocket>,
    client: NetClient<Game, LoopbackSocket>,
    now: u64,
}

fn connected() -> Rig {
    let net = LoopbackNet::new();
    let wire = Arc::new(Mutex::new(Wire {
        tap_from: Some(client_addr()),
        ..Wire::default()
    }));
    let socket = FloodSocket {
        inner: net.bind(server_addr()).expect("bind server"),
        wire: wire.clone(),
    };
    let server = NetServer::with_secret(socket, ServerConfig::default(), [3; 32]);
    let client = NetClient::connect(
        net.bind(client_addr()).expect("bind client"),
        server_addr(),
        ClientConfig::default(),
        &(),
    )
    .expect("join fits");
    let mut r = Rig {
        _net: net,
        wire,
        server,
        client,
        now: 0,
    };
    for _ in 0..400 {
        r.step();
        if r.client.is_connected() && r.tapped().is_some() {
            break;
        }
    }
    assert!(r.client.is_connected(), "the sealed client joined");
    r
}

impl Rig {
    fn step(&mut self) {
        self.now += 5;
        self.client.update(self.now);
        self.server.update(self.now);
    }

    fn tapped(&self) -> Option<Vec<u8>> {
        self.wire
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .tapped
            .clone()
    }

    fn inject(&self, datagrams: impl IntoIterator<Item = Vec<u8>>, from: SocketAddr) {
        let mut wire = self.wire.lock().unwrap_or_else(PoisonError::into_inner);
        wire.injected.extend(datagrams.into_iter().map(|d| (d, from)));
    }
}

/// A forgery an observer of the peer's traffic can make: the peer's header (token, a counter just
/// ahead of the tapped record, so the replay window lets it through to the tag) and a damaged
/// ciphertext, so every copy costs the server a failed AEAD open.
fn forgery(tapped: &[u8]) -> Vec<u8> {
    let (_, body) = split_datagram(tapped).expect("a sealed datagram");
    let header = tapped.len() - body.len();
    let mut d = tapped.to_vec();
    let counter_at = header + 4;
    let counter = u64::from_le_bytes(d[counter_at..counter_at + 8].try_into().expect("8 bytes"));
    d[counter_at..counter_at + 8].copy_from_slice(&(counter + 50).to_le_bytes());
    let last = d.len() - 1;
    d[last] ^= 0x5A;
    d
}

/// KI-NT-018 (d) with the KI-NT-020 batched read: 20,000 forged records under the peer's token
/// from its own validated address cost at most `MAX_DATAGRAMS_READ_PER_RECEIVE` (plus one batch)
/// opens in one receive, as with single reads, and the rest waits for the next receive. The peer
/// stays.
#[test]
fn forged_records_at_a_validated_address_cost_no_more_opens_per_receive_than_before() {
    let mut r = connected();
    let tapped = r.tapped().expect("tapped a sealed record");
    let forged = forgery(&tapped);
    r.inject(std::iter::repeat_n(forged, 20_000), client_addr());
    let before = r.server.totals();
    r.server.receive(r.now + 1);
    let after = r.server.totals();
    let failed = after.auth_failed - before.auth_failed;
    let read = after.datagrams_in - before.datagrams_in;
    assert!(failed > 1_000, "the forgeries reached the tag check: {failed}");
    assert!(
        failed <= (MAX_DATAGRAMS_READ_PER_RECEIVE + 64) as u64,
        "{failed} opens in one receive"
    );
    assert!(read < 20_000, "the read stopped at the open bound: {read}");
    for _ in 0..200 {
        r.step();
    }
    assert!(r.client.is_connected(), "the forgeries did not remove the peer");
    assert_eq!(r.server.session().peers().count(), 1);
}

/// KI-NT-020: a cheap flood (an unknown packet kind, dropped after one byte) larger than the old
/// single-read cap is read in one receive, up to the batched cap.
#[test]
fn a_cheap_flood_is_read_past_the_single_read_cap_in_one_receive() {
    let mut r = connected();
    let flood = SocketAddr::from(([30, 1, 2, 3], 999));
    let n = MAX_DATAGRAMS_READ_PER_RECEIVE + 3_000;
    r.inject(std::iter::repeat_n(vec![0xEE; 40], n), flood);
    let before = r.server.totals().datagrams_in;
    r.server.receive(r.now + 1);
    let read = r.server.totals().datagrams_in - before;
    assert!(read >= n as u64, "read {read} of {n}");
    assert!(read <= MAX_DATAGRAMS_READ_PER_BATCHED_RECEIVE as u64);
}
