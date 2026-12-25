// SPDX-License-Identifier: MPL-2.0
//! What a `HybridSocket` adds to a remote datagram's receive, against the bare UDP transport it
//! wraps, with its in-process side idle (ADR-16182; recorded, not asserted). Also the cost of one
//! in-process datagram each way. Run: `cargo bench -p regia_net --bench hybrid_socket`.

use std::net::{SocketAddr, UdpSocket};

use criterion::{Criterion, criterion_group, criterion_main};
use regia_net::{DatagramSocket, HybridSocket, UdpTransport};

const PAYLOAD: usize = 200;
const BATCH: usize = 32;

fn any_port() -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], 0))
}

/// Sends `count` datagrams to `to` from `from`, then reads them all back through `sock`, one
/// `recv_from` or one `recv_batch` at a time.
fn round<S: DatagramSocket>(sock: &mut S, from: &UdpSocket, to: SocketAddr, count: usize, batched: bool) {
    let payload = [7u8; PAYLOAD];
    for _ in 0..count {
        from.send_to(&payload, to).expect("loopback send");
    }
    let mut got = 0;
    let mut buf = vec![0u8; 1500 * BATCH];
    let mut out = [(0usize, any_port()); BATCH];
    // Loopback delivery is synchronous on Linux; the spin bound only guards other kernels.
    for _ in 0..1_000_000 {
        if got >= count {
            break;
        }
        if batched {
            got += sock.recv_batch(&mut buf, 1500, &mut out).expect("recv_batch");
        } else if sock.recv_from(&mut buf).expect("recv_from").is_some() {
            got += 1;
        }
    }
    assert_eq!(got, count, "every datagram read back");
}

fn bench_hybrid(c: &mut Criterion) {
    let mut group = c.benchmark_group("net_hybrid_socket");
    let from = UdpSocket::bind(any_port()).expect("sender");

    let mut bare = UdpTransport::bind(any_port()).expect("bare");
    let bare_addr = bare.local_addr().expect("bare addr");
    let mut hybrid = HybridSocket::new(UdpTransport::bind(any_port()).expect("wrapped")).expect("hybrid");
    let hybrid_addr = hybrid.local_addr().expect("hybrid addr");

    group.bench_function("remote_recv_from/bare_udp", |b| {
        b.iter(|| round(&mut bare, &from, bare_addr, 1, false));
    });
    group.bench_function("remote_recv_from/hybrid", |b| {
        b.iter(|| round(&mut hybrid, &from, hybrid_addr, 1, false));
    });
    group.bench_function("remote_recv_batch32/bare_udp", |b| {
        b.iter(|| round(&mut bare, &from, bare_addr, BATCH, true));
    });
    group.bench_function("remote_recv_batch32/hybrid", |b| {
        b.iter(|| round(&mut hybrid, &from, hybrid_addr, BATCH, true));
    });

    let local = hybrid.local_endpoint();
    let mut bot = hybrid.bind_local_client().expect("bot");
    let payload = [7u8; PAYLOAD];
    let mut buf = [0u8; 1500];
    group.bench_function("local_round_trip", |b| {
        b.iter(|| {
            bot.send_to(&payload, local).expect("bot send");
            let (n, from) = hybrid.recv_from(&mut buf).expect("recv").expect("local datagram");
            hybrid.send_to(&buf[..n], from).expect("reply");
            bot.recv_from(&mut buf)
                .expect("bot recv")
                .expect("reply datagram");
        });
    });
    group.finish();
}

criterion_group!(benches, bench_hybrid);
criterion_main!(benches);
