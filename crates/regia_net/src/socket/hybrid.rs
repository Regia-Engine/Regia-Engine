// SPDX-License-Identifier: MPL-2.0
//! A socket with two sides: a remote one (UDP, a relay, any [`DatagramSocket`]) and an
//! in-process [`LoopbackNet`] for clients in the same process, such as a listen server's bots or
//! split-screen players (ADR-16182).
//!
//! In-process endpoints live in the RFC 6666 discard prefix `100::/64`, which no network
//! delivers, so a destination address alone says which side a datagram takes, and a datagram
//! that claims such a source on the remote side is forged and dropped. The remote side is read
//! first, so remote peers see no added latency; when remote traffic filled a whole read, the next
//! read starts with the in-process side, so local clients are delayed by at most one read and
//! never starved. The in-process queues are bounded ([`HYBRID_LOCAL_QUEUE_DATAGRAMS`]), and a
//! full queue drops like a full UDP receive buffer.

use std::io;
use std::net::{IpAddr, Ipv6Addr, SocketAddr};

use super::{DatagramSocket, LoopbackNet, LoopbackSocket, MAX_DATAGRAM_BYTES, SocketReport};

/// The first four groups of the in-process addresses: `100::/64`, the IPv6 discard-only prefix
/// (RFC 6666).
pub const HYBRID_LOCAL_PREFIX: [u16; 4] = [0x0100, 0, 0, 0];

/// Unread datagrams one in-process address holds before more are dropped: a few hundred
/// milliseconds of a busy client's traffic.
pub const HYBRID_LOCAL_QUEUE_DATAGRAMS: usize = 1024;

/// True when `ip` is an in-process address of a [`HybridSocket`] (`100::/64`).
pub fn is_hybrid_local(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V6(v6) => v6.segments()[..4] == HYBRID_LOCAL_PREFIX,
        IpAddr::V4(_) => false,
    }
}

fn local_ip(host: u16) -> IpAddr {
    let [a, b, c, d] = HYBRID_LOCAL_PREFIX;
    IpAddr::V6(Ipv6Addr::new(a, b, c, d, 0, 0, 0, host))
}

/// Datagrams each side of a [`HybridSocket`] carried.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HybridCounters {
    /// Datagrams received on the remote side.
    pub remote_in: u64,
    /// Datagrams sent on the remote side.
    pub remote_out: u64,
    /// Datagrams received from in-process clients.
    pub local_in: u64,
    /// Datagrams sent to in-process clients.
    pub local_out: u64,
    /// Datagrams on the remote side with an in-process source address: forged, dropped.
    pub forged_dropped: u64,
    /// Datagrams dropped at a full in-process queue, both directions.
    pub local_overflowed: u64,
}

/// A [`DatagramSocket`] over a remote socket and an in-process loopback network (ADR-16182).
///
/// The server binds this instead of its plain socket; each in-process client binds
/// [`Self::bind_local_client`] and connects to [`Self::local_endpoint`]. Everything above the
/// socket is the same for both kinds of client: the handshake, encryption, channels and the
/// connection's own congestion and loss handling.
#[derive(Debug)]
pub struct HybridSocket<R> {
    remote: R,
    net: LoopbackNet,
    local: LoopbackSocket,
    /// The remote side filled the last read: the next one starts with the in-process side.
    local_owed: bool,
    counters: HybridCounters,
}

impl<R: DatagramSocket> HybridSocket<R> {
    /// Puts `remote` and a new in-process side, with [`HYBRID_LOCAL_QUEUE_DATAGRAMS`] per address,
    /// behind one socket.
    pub fn new(remote: R) -> io::Result<Self> {
        Self::with_queue_limit(remote, HYBRID_LOCAL_QUEUE_DATAGRAMS)
    }

    /// [`Self::new`] with `datagrams` unread datagrams per in-process address (at least 1).
    pub fn with_queue_limit(remote: R, datagrams: usize) -> io::Result<Self> {
        let net = LoopbackNet::with_queue_limit(datagrams);
        let local = net.bind(SocketAddr::new(local_ip(1), 0))?;
        Ok(Self {
            remote,
            net,
            local,
            local_owed: false,
            counters: HybridCounters::default(),
        })
    }

    /// The address in-process clients connect to.
    pub fn local_endpoint(&self) -> SocketAddr {
        self.local.addr
    }

    /// A socket for one in-process client, on its own in-process address. Dropping it unbinds the
    /// address.
    pub fn bind_local_client(&self) -> io::Result<LoopbackSocket> {
        self.net.bind(SocketAddr::new(local_ip(2), 0))
    }

    /// The remote side.
    pub fn remote(&self) -> &R {
        &self.remote
    }

    /// The remote side, mutable.
    pub fn remote_mut(&mut self) -> &mut R {
        &mut self.remote
    }

    /// What each side carried.
    pub fn counters(&self) -> HybridCounters {
        HybridCounters {
            local_overflowed: self.net.overflowed(),
            ..self.counters
        }
    }

    /// Reads remote datagrams into `out`, dropping any with an in-process source and compacting
    /// the rest to the front.
    fn recv_remote_batch(
        &mut self,
        buf: &mut [u8],
        stride: usize,
        out: &mut [(usize, SocketAddr)],
    ) -> io::Result<usize> {
        let n = self.remote.recv_batch(buf, stride, out)?;
        let mut kept = 0;
        let mut i = 0;
        while i < n {
            let (len, from) = out[i];
            if is_hybrid_local(from.ip()) {
                self.counters.forged_dropped += 1;
            } else {
                if kept != i {
                    buf.copy_within(i * stride..i * stride + len, kept * stride);
                    out[kept] = (len, from);
                }
                kept += 1;
            }
            i += 1;
        }
        self.counters.remote_in += kept as u64;
        Ok(kept)
    }

    fn recv_local_batch(&mut self, buf: &mut [u8], stride: usize, out: &mut [(usize, SocketAddr)]) -> usize {
        // The in-memory side has no error to report.
        let n = self.local.recv_batch(buf, stride, out).unwrap_or(0);
        self.counters.local_in += n as u64;
        n
    }

    fn recv_remote_one(&mut self, buf: &mut [u8]) -> io::Result<Option<(usize, SocketAddr)>> {
        loop {
            match self.remote.recv_from(buf)? {
                Some((_, from)) if is_hybrid_local(from.ip()) => self.counters.forged_dropped += 1,
                Some(got) => {
                    self.counters.remote_in += 1;
                    return Ok(Some(got));
                }
                None => return Ok(None),
            }
        }
    }

    fn recv_local_one(&mut self, buf: &mut [u8]) -> Option<(usize, SocketAddr)> {
        let got = self.local.recv_from(buf).ok().flatten()?;
        self.counters.local_in += 1;
        Some(got)
    }
}

impl<R: DatagramSocket> DatagramSocket for HybridSocket<R> {
    fn send_to(&mut self, bytes: &[u8], dest: SocketAddr) -> io::Result<()> {
        if is_hybrid_local(dest.ip()) {
            self.counters.local_out += 1;
            return self.local.send_to(bytes, dest);
        }
        self.remote.send_to(bytes, dest)?;
        self.counters.remote_out += 1;
        Ok(())
    }

    fn recv_from(&mut self, buf: &mut [u8]) -> io::Result<Option<(usize, SocketAddr)>> {
        if std::mem::take(&mut self.local_owed)
            && let Some(got) = self.recv_local_one(buf)
        {
            return Ok(Some(got));
        }
        match self.recv_remote_one(buf) {
            Ok(Some(got)) => {
                // One datagram per call: the remote side served this one, so the next call
                // starts with the in-process side, which bounds a local client's wait under a
                // remote flood to one read.
                self.local_owed = true;
                Ok(Some(got))
            }
            Ok(None) => Ok(self.recv_local_one(buf)),
            Err(e) => match self.recv_local_one(buf) {
                Some(got) => Ok(Some(got)),
                None => Err(e),
            },
        }
    }

    /// The remote side's answer, so a server reads as many remote datagrams per receive as it
    /// would on the remote socket alone.
    fn batches_receive(&self) -> bool {
        self.remote.batches_receive()
    }

    fn recv_batch(
        &mut self,
        buf: &mut [u8],
        stride: usize,
        out: &mut [(usize, SocketAddr)],
    ) -> io::Result<usize> {
        let stride = stride.max(1);
        let slots = out.len().min(buf.len() / stride);
        if slots == 0 {
            return Ok(0);
        }
        let mut n = 0;
        if std::mem::take(&mut self.local_owed) {
            n = self.recv_local_batch(buf, stride, &mut out[..slots]);
        }
        let remote = match self.recv_remote_batch(&mut buf[n * stride..], stride, &mut out[n..slots]) {
            Ok(got) => got,
            Err(e) => {
                let local = self.recv_local_batch(&mut buf[n * stride..], stride, &mut out[n..slots]);
                return if n + local == 0 { Err(e) } else { Ok(n + local) };
            }
        };
        n += remote;
        if n == slots {
            // The read is full: whatever waits on the in-process side goes first next time.
            self.local_owed = remote > 0;
            return Ok(n);
        }
        n += self.recv_local_batch(&mut buf[n * stride..], stride, &mut out[n..slots]);
        Ok(n)
    }

    fn max_datagram_size(&self, dest: SocketAddr) -> usize {
        if is_hybrid_local(dest.ip()) {
            MAX_DATAGRAM_BYTES
        } else {
            self.remote.max_datagram_size(dest)
        }
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.remote.local_addr()
    }

    fn raise_send_buffer(&mut self, bytes: usize) -> Option<SocketReport> {
        self.remote.raise_send_buffer(bytes)
    }

    fn socket_report(&self) -> Option<SocketReport> {
        self.remote.socket_report()
    }

    fn carries_in_process(&self, ip: IpAddr) -> bool {
        is_hybrid_local(ip) || self.remote.carries_in_process(ip)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn remote_pair() -> (LoopbackNet, LoopbackSocket, SocketAddr, LoopbackSocket) {
        let net = LoopbackNet::new();
        let server_addr = SocketAddr::from(([127, 0, 0, 1], 9000));
        let server = net.bind(server_addr).expect("bind");
        let peer = net.bind(SocketAddr::from(([127, 0, 0, 1], 0))).expect("bind");
        (net, server, server_addr, peer)
    }

    #[test]
    fn routes_by_destination_and_tags_sources() {
        let (_net, remote, server_addr, mut far) = remote_pair();
        let mut hybrid = HybridSocket::new(remote).expect("hybrid");
        let mut bot = hybrid.bind_local_client().expect("bot");
        assert!(is_hybrid_local(bot.local_addr().expect("addr").ip()));
        assert!(is_hybrid_local(hybrid.local_endpoint().ip()));
        assert_eq!(hybrid.local_addr().expect("addr"), server_addr);

        far.send_to(b"far", server_addr).expect("send");
        bot.send_to(b"bot", hybrid.local_endpoint()).expect("send");
        let mut buf = [0u8; 64];
        let (n, from) = hybrid.recv_from(&mut buf).expect("io").expect("remote first");
        assert_eq!((&buf[..n], from), (&b"far"[..], far.local_addr().expect("addr")));
        let (n, from) = hybrid.recv_from(&mut buf).expect("io").expect("local next");
        assert_eq!((&buf[..n], from), (&b"bot"[..], bot.local_addr().expect("addr")));
        assert!(hybrid.recv_from(&mut buf).expect("io").is_none());

        hybrid.send_to(b"to-bot", from).expect("send");
        hybrid
            .send_to(b"to-far", far.local_addr().expect("addr"))
            .expect("send");
        let (n, _) = bot.recv_from(&mut buf).expect("io").expect("bot got it");
        assert_eq!(&buf[..n], b"to-bot");
        let (n, _) = far.recv_from(&mut buf).expect("io").expect("far got it");
        assert_eq!(&buf[..n], b"to-far");
        let c = hybrid.counters();
        assert_eq!((c.remote_in, c.remote_out, c.local_in, c.local_out), (1, 1, 1, 1));
        assert!(hybrid.carries_in_process(from.ip()));
        assert!(!hybrid.carries_in_process(far.local_addr().expect("addr").ip()));
    }

    #[test]
    fn remote_datagrams_with_an_in_process_source_are_dropped() {
        let net = LoopbackNet::new();
        let server_addr = SocketAddr::from(([127, 0, 0, 1], 9001));
        let remote = net.bind(server_addr).expect("bind");
        let mut forger = net.bind(SocketAddr::new(local_ip(7), 5)).expect("bind");
        let mut honest = net.bind(SocketAddr::from(([127, 0, 0, 1], 0))).expect("bind");
        let mut hybrid = HybridSocket::new(remote).expect("hybrid");
        forger.send_to(b"forged", server_addr).expect("send");
        honest.send_to(b"real", server_addr).expect("send");
        let mut buf = vec![0u8; 4 * 64];
        let mut out = [(0usize, SocketAddr::from(([0, 0, 0, 0], 0))); 4];
        let n = hybrid.recv_batch(&mut buf, 64, &mut out).expect("io");
        assert_eq!(n, 1);
        assert_eq!(&buf[..out[0].0], b"real");
        assert_eq!(hybrid.counters().forged_dropped, 1);
    }

    #[test]
    fn a_full_remote_read_never_starves_the_local_side() {
        let (_net, remote, server_addr, mut far) = remote_pair();
        let mut hybrid = HybridSocket::new(remote).expect("hybrid");
        let mut bot = hybrid.bind_local_client().expect("bot");
        for i in 0..8u8 {
            far.send_to(&[i], server_addr).expect("send");
        }
        bot.send_to(b"L", hybrid.local_endpoint()).expect("send");
        let mut buf = vec![0u8; 4 * 16];
        let mut out = [(0usize, SocketAddr::from(([0, 0, 0, 0], 0))); 4];
        // First read: four remote datagrams, the remote side ahead of the waiting local one.
        assert_eq!(hybrid.recv_batch(&mut buf, 16, &mut out).expect("io"), 4);
        assert!(out.iter().all(|(_, from)| !is_hybrid_local(from.ip())));
        // Second read: the local datagram first, then remote again.
        assert_eq!(hybrid.recv_batch(&mut buf, 16, &mut out).expect("io"), 4);
        assert!(is_hybrid_local(out[0].1.ip()));
        assert_eq!(&buf[..out[0].0], b"L");
        assert_eq!(&buf[16..16 + out[1].0], &[4]);
    }

    #[test]
    fn in_process_queues_are_bounded() {
        let (_net, remote, _, _far) = remote_pair();
        let mut hybrid = HybridSocket::with_queue_limit(remote, 2).expect("hybrid");
        let mut bot = hybrid.bind_local_client().expect("bot");
        for _ in 0..5 {
            bot.send_to(b"x", hybrid.local_endpoint()).expect("send");
        }
        let mut buf = [0u8; 8];
        let mut got = 0;
        while hybrid.recv_from(&mut buf).expect("io").is_some() {
            got += 1;
        }
        assert_eq!(got, 2);
        assert_eq!(hybrid.counters().local_overflowed, 3);
    }
}
