// SPDX-License-Identifier: MPL-2.0
//! Relay capacity (spec 120 § 10.6, ADR-16175): how many matches and relayed clients one relay
//! process carries, and the correctness of its forward path under load.
//!
//! Traffic follows the busiest seat of the 40-client soak, rounded up: the host sends each client
//! two 1,100-byte datagrams per 30 Hz tick (528 kbit/s down) and each client sends 400 bytes at
//! 60 Hz (192 kbit/s up), under the 1 Mbit/s and 256 kbit/s per-seat budgets.
//!
//! The fast tests run on every build: they drive a `RelayCore` with a step clock and count heap
//! allocations on the test thread (a thread-local counter, so parallel tests do not disturb each
//! other). The two capacity benches are `#[ignore]` and print markdown tables:
//!
//! ```text
//! cargo test -p regia_net --test relay_capacity -- --ignored --nocapture --test-threads 1
//! ```
//!
//! `relay_capacity_core_bench` measures the sans-IO forward path (CPU per datagram, allocations
//! per datagram, memory per allocation). `relay_capacity_udp_bench` (Linux) runs a real
//! `RelayServer` on loopback on its own thread pinned to one CPU (`RELAY_BENCH_CPU`, default 2),
//! with paced generator threads on the other CPUs, and reports delivered datagrams per second,
//! relay CPU per datagram and end-to-end latency percentiles.

// The Linux UDP bench calls `sched_setaffinity`, `clock_gettime(CLOCK_THREAD_CPUTIME_ID)` and
// `setrlimit` through `libc`; each block carries its `SAFETY:` note.
#![allow(unsafe_code)]

use std::net::SocketAddr;
use std::time::Instant;

use regia_net::relay::{
    RelayConfig, RelayCore, RelayReply, RelayRoute, encode_allocate, encode_bind, encode_lookup,
    encode_register, encode_register_with_cookie,
};
use regia_test_utils::alloc_counter::{self, CountingAlloc};

// The shared counting allocator (ADR-3291): each thread counts its own requests.
#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc::new();

/// Runs `f`; returns its value, the heap allocations it made on this thread and the change in this
/// thread's live bytes.
fn counted<T>(f: impl FnOnce() -> T) -> (T, u64, i64) {
    let live = alloc_counter::thread_live_bytes();
    let (value, stats) = alloc_counter::measure(f);
    (value, stats.allocs, alloc_counter::thread_live_bytes() - live)
}

/// Datagrams the host sends each client per tick.
const DOWN_PER_TICK: u64 = 2;
/// Bytes of one host-to-client datagram.
const DOWN_BYTES: usize = 1100;
/// Host tick, Hz.
const DOWN_HZ: u64 = 30;
/// Bytes of one client-to-host datagram.
const UP_BYTES: usize = 400;
/// Client send rate, Hz.
const UP_HZ: u64 = 60;
/// First allocation port of the sans-IO relays.
const PORT_BASE: u16 = 40_000;

/// One match on a sans-IO relay: its host and each client with the allocation port it holds.
#[derive(Debug, Clone)]
struct Match {
    host: SocketAddr,
    clients: Vec<(SocketAddr, u16)>,
}

fn reply(out: &[(Vec<u8>, SocketAddr)], to: SocketAddr) -> RelayReply {
    out.iter()
        .filter(|(_, dest)| *dest == to)
        .find_map(|(bytes, _)| RelayReply::decode(bytes).ok().flatten())
        .expect("a relay reply")
}

fn host_addr(m: usize) -> SocketAddr {
    SocketAddr::from(([10, m as u8, 0, 1], 7000))
}

fn client_addr(m: usize, c: usize) -> SocketAddr {
    SocketAddr::from((
        [10, m as u8, 1 + (c / 200) as u8, 1 + (c % 200) as u8],
        9000 + c as u16,
    ))
}

/// A relay core with `matches` registered hosts of `clients` allocations each, built through the
/// public protocol (register, lookup, allocate, each with its cookie round trip) at time `now`.
fn build_core(matches: usize, clients: usize, now: u64) -> (RelayCore, Vec<Match>) {
    let config = RelayConfig {
        allocation_ports: (matches * clients) as u16,
        max_clients_per_host: clients as u32,
        ..RelayConfig::default()
    };
    let mut core = RelayCore::with_config(7, [3; 32], config);
    core.set_source_rate(0);
    core.add_allocation_ports(PORT_BASE..PORT_BASE + (matches * clients) as u16);
    let looker = SocketAddr::from(([192, 0, 2, 1], 5000));
    let mut out = Vec::with_capacity(matches);
    for m in 0..matches {
        let host = host_addr(m);
        let RelayReply::RegisterChallenge(cookie) = reply(
            &core.handle(host, &encode_register(3600, b"").expect("fits"), now),
            host,
        ) else {
            panic!("expected a register challenge");
        };
        let again = encode_register_with_cookie(3600, b"", &cookie).expect("fits");
        let RelayReply::JoinCode(code) = reply(&core.handle(host, &again, now), host) else {
            panic!("expected a join code");
        };
        let lookup = encode_lookup(&code).expect("code");
        let RelayReply::HostInfo { bind_key, .. } = reply(&core.handle(looker, &lookup, now), looker) else {
            panic!("expected host info");
        };
        let mut list = Vec::with_capacity(clients);
        for c in 0..clients {
            let client = client_addr(m, c);
            let mut key = [0u8; 16];
            key[..8].copy_from_slice(&((m * 1000 + c) as u64).to_le_bytes());
            let first = encode_allocate(host, &bind_key, &key, None);
            let RelayReply::Challenge(cookie) = reply(&core.handle(client, &first, now), client) else {
                panic!("expected an allocate challenge");
            };
            let again = encode_allocate(host, &bind_key, &key, Some(&cookie));
            let RelayReply::Allocated { port, .. } = reply(&core.handle(client, &again, now), client) else {
                panic!("expected an allocation for client {c} of match {m}");
            };
            list.push((client, port));
        }
        out.push(Match { host, clients: list });
    }
    (core, out)
}

/// Game bytes that no relay control message begins with: a tag, then a sequence number.
fn game_bytes(len: usize, seq: u64) -> Vec<u8> {
    let mut bytes = vec![0x5Au8; len];
    bytes[..4].copy_from_slice(b"BNCH");
    bytes[4..12].copy_from_slice(&seq.to_le_bytes());
    bytes
}

/// What one run of the sans-IO forward path measured.
#[derive(Debug, Clone, Copy)]
struct CoreRun {
    datagrams: u64,
    bytes: u64,
    nanos: u128,
    allocations: u64,
}

/// One virtual second per `seconds` of every match's traffic through `route_allocation` (the
/// server's forward path), at 1 ms steps from `start`.
fn drive_core(core: &mut RelayCore, matches: &[Match], start: u64, seconds: u64) -> CoreRun {
    let down = game_bytes(DOWN_BYTES, 1);
    let up = game_bytes(UP_BYTES, 2);
    let mut run = CoreRun {
        datagrams: 0,
        bytes: 0,
        nanos: 0,
        allocations: 0,
    };
    let began = Instant::now();
    let ((), allocations, _) = counted(|| {
        for step in 0..seconds * 1000 {
            let now = start + step;
            for (m, game) in matches.iter().enumerate() {
                for (c, &(client, port)) in game.clients.iter().enumerate() {
                    // Phases spread clients over the tick, as real joins do.
                    let phase = (m * 7 + c * 13) as u64;
                    if (now + phase).is_multiple_of(1000 / UP_HZ)
                        && let RelayRoute::Forward(_) = core.route_allocation(port, client, &up, now)
                    {
                        run.datagrams += 1;
                        run.bytes += up.len() as u64;
                    }
                    if (now + phase).is_multiple_of(1000 / DOWN_HZ) {
                        for _ in 0..DOWN_PER_TICK {
                            if let RelayRoute::Forward(_) = core.route_allocation(port, game.host, &down, now)
                            {
                                run.datagrams += 1;
                                run.bytes += down.len() as u64;
                            }
                        }
                    }
                }
            }
        }
    });
    run.nanos = began.elapsed().as_nanos();
    run.allocations = allocations;
    run
}

/// Every forwarded datagram leaves for the other side of its allocation, byte for byte, and
/// nothing crosses into another match. Arrival order at the relay is kept, whatever order the
/// network delivered in, and a lost datagram is simply absent: the relay neither waits for it
/// nor reorders around it.
#[test]
fn forwarding_is_exact_under_reordering_and_loss() {
    let (mut core, matches) = build_core(3, 5, 0);
    // A deterministic network: datagrams of every seat, shuffled and thinned by a xorshift.
    let mut sent = Vec::new();
    for (m, game) in matches.iter().enumerate() {
        for (c, &(client, port)) in game.clients.iter().enumerate() {
            for k in 0..40u64 {
                let seq = (((m * 100 + c) as u64) << 16) | k;
                sent.push((
                    port,
                    client,
                    game.host,
                    game_bytes(64 + (k as usize * 31) % 900, seq),
                ));
                sent.push((
                    port,
                    game.host,
                    client,
                    game_bytes(64 + (k as usize * 17) % 1100, seq | (1 << 40)),
                ));
            }
        }
    }
    let mut state = 0x9E37_79B9_7F4A_7C15u64;
    let mut next = move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    for i in (1..sent.len()).rev() {
        let j = (next() % (i as u64 + 1)) as usize;
        sent.swap(i, j);
    }
    let arrived: Vec<_> = sent.into_iter().filter(|_| next() % 10 != 0).collect();
    let mut delivered = Vec::new();
    for (i, (port, from, _, bytes)) in arrived.iter().enumerate() {
        let out = core.handle_allocation(*port, *from, bytes, 1 + i as u64 / 64);
        assert_eq!(out.len(), 1, "datagram {i} was not forwarded");
        delivered.push(out.into_iter().next().expect("one"));
    }
    assert_eq!(delivered.len(), arrived.len());
    for ((bytes, dest), (_, _, to, sent)) in delivered.iter().zip(&arrived) {
        assert_eq!(dest, to, "a datagram left for the wrong address");
        assert_eq!(bytes, sent, "a datagram changed in the relay");
    }
    let status = core.status();
    assert_eq!(status.forwarded, arrived.len() as u64);
    assert_eq!(status.permission_dropped, 0);
}

/// Idle allocations expire and free every port, host share and source count; the clients that
/// kept playing keep their allocations; a freed port is handed out again.
#[test]
fn idle_sessions_expire_and_release_everything() {
    let (mut core, matches) = build_core(2, 6, 0);
    assert_eq!(core.status().allocations, 12);
    let up = game_bytes(UP_BYTES, 9);
    // Match 1 keeps playing; match 0 goes quiet.
    let mut now = 0;
    while now < 61_000 {
        now += 500;
        for &(client, port) in &matches[1].clients {
            assert_eq!(core.handle_allocation(port, client, &up, now).len(), 1);
        }
    }
    core.expire(now);
    let status = core.status();
    assert_eq!(status.allocations, 6, "{status:?}");
    assert_eq!(status.hosts, 1);
    assert_eq!(status.ports_free, 6);
    assert_eq!(core.clients_of(matches[0].host), 0);
    // A datagram to an expired port is a permission drop, not a forward.
    let (client, port) = matches[0].clients[0];
    assert!(core.handle_allocation(port, client, &up, now).is_empty());
    assert_eq!(core.status().permission_dropped, 1);
    // The second match then goes quiet too: nothing is left.
    core.expire(now + 60_000);
    let status = core.status();
    assert_eq!(
        (status.allocations, status.hosts, status.ports_free),
        (0, 0, 12),
        "{status:?}"
    );
    assert!(core.live_allocation_ports().is_empty());
}

/// The forward paths allocate nothing: `route_allocation` for a protocol 2 allocation each way
/// and `route` for a protocol 1 flow each way, after the tables are warm.
#[test]
fn route_forward_paths_allocate_nothing() {
    let (mut core, matches) = build_core(2, 4, 0);
    let up = game_bytes(UP_BYTES, 3);
    let down = game_bytes(DOWN_BYTES, 4);
    let drive = |core: &mut RelayCore, now: u64| {
        let mut forwarded = 0;
        for game in &matches {
            for &(client, port) in &game.clients {
                forwarded += u32::from(
                    matches!(core.route_allocation(port, client, &up, now), RelayRoute::Forward(d) if d == game.host),
                );
                forwarded += u32::from(
                    matches!(core.route_allocation(port, game.host, &down, now), RelayRoute::Forward(d) if d == client),
                );
            }
        }
        forwarded
    };
    drive(&mut core, 1);
    let (forwarded, allocs, _) = counted(|| (2..200).map(|now| drive(&mut core, now)).sum::<u32>());
    assert_eq!(forwarded, 198 * 16);
    assert_eq!(allocs, 0, "the allocation forward path allocated");

    // A protocol 1 flow: a client binds to a registered host with the host's bind key.
    let mut core = RelayCore::with_config(9, [5; 32], RelayConfig::default());
    core.set_source_rate(0);
    let host = host_addr(1);
    let client = client_addr(1, 0);
    let RelayReply::RegisterChallenge(cookie) = reply(
        &core.handle(host, &encode_register(3600, b"").expect("fits"), 0),
        host,
    ) else {
        panic!("expected a register challenge");
    };
    let again = encode_register_with_cookie(3600, b"", &cookie).expect("fits");
    let RelayReply::JoinCode(code) = reply(&core.handle(host, &again, 0), host) else {
        panic!("expected a join code");
    };
    let RelayReply::HostInfo { bind_key, .. } = reply(
        &core.handle(client, &encode_lookup(&code).expect("code"), 0),
        client,
    ) else {
        panic!("expected host info");
    };
    core.handle(client, &encode_bind(host, &bind_key), 0);
    assert_eq!(
        core.route(client, &up, 1),
        RelayRoute::Forward(host),
        "the flow is bound"
    );
    assert_eq!(core.route(host, &down, 1), RelayRoute::Forward(client));
    let (forwarded, allocs, _) = counted(|| {
        (2..2000u64)
            .map(|now| {
                u32::from(core.route(client, &up, now) == RelayRoute::Forward(host))
                    + u32::from(core.route(host, &down, now) == RelayRoute::Forward(client))
            })
            .sum::<u32>()
    });
    assert_eq!(forwarded, 2 * 1998);
    assert_eq!(allocs, 0, "the flow forward path allocated");
}

/// `handle_allocation` and `route_allocation` give the same answers and leave the same state, on
/// forwards, drops, unknown ports and strangers alike: `handle_allocation` is `route_allocation`
/// with the forwarded bytes copied out.
#[test]
fn route_and_handle_agree() {
    let (mut a, matches) = build_core(2, 3, 0);
    let (mut b, _) = build_core(2, 3, 0);
    let stranger = SocketAddr::from(([203, 0, 113, 9], 4000));
    let mut cases = Vec::new();
    for game in &matches {
        for &(client, port) in &game.clients {
            cases.push((port, client, game_bytes(UP_BYTES, 1)));
            cases.push((port, game.host, game_bytes(DOWN_BYTES, 2)));
            cases.push((port, stranger, game_bytes(UP_BYTES, 3)));
            cases.push((port.wrapping_add(500), client, game_bytes(UP_BYTES, 4)));
        }
    }
    for (i, (port, from, bytes)) in cases.iter().enumerate() {
        let now = 1 + i as u64;
        let handled = a.handle_allocation(*port, *from, bytes, now);
        let routed = b.route_allocation(*port, *from, bytes, now);
        assert_eq!(
            handled,
            routed.clone().into_datagrams(bytes),
            "case {i}: {routed:?}"
        );
    }
    assert_eq!(a.status(), b.status());
    assert_eq!(a.allocations(), b.allocations());
}

/// Sans-IO capacity: CPU and heap allocations per forwarded datagram, and memory per allocation,
/// for 4, 8 and 16 matches of 8 to 40 clients.
#[test]
#[ignore = "capacity bench: prints a table; run with --ignored --nocapture"]
fn relay_capacity_core_bench() {
    println!(
        "| matches | clients each | allocations | datagrams/s offered | Mbit/s offered | ns/datagram | datagrams/s per core | allocations/datagram | bytes/allocation |"
    );
    println!("|---|---|---|---|---|---|---|---|---|");
    for &matches in &[4usize, 8, 16] {
        for &clients in &[8usize, 16, 32, 40] {
            let ((mut core, list), _, bytes) = counted(|| build_core(matches, clients, 0));
            // Warm the tables, then measure two virtual seconds.
            drive_core(&mut core, &list, 1, 1);
            let run = drive_core(&mut core, &list, 1001, 2);
            let sessions = (matches * clients) as u64;
            let ns = run.nanos as f64 / run.datagrams.max(1) as f64;
            println!(
                "| {matches} | {clients} | {sessions} | {} | {:.1} | {ns:.0} | {:.0} | {:.2} | {} |",
                run.datagrams / 2,
                run.bytes as f64 * 8.0 / 2.0 / 1e6,
                1e9 / ns.max(1.0),
                run.allocations as f64 / run.datagrams.max(1) as f64,
                bytes / sessions as i64,
            );
        }
    }
}

#[cfg(target_os = "linux")]
mod udp {
    //! The real-socket capacity bench: Linux only (it binds clients across 127.0.0.0/8 so each
    //! has its own source address, and pins threads with `sched_setaffinity`).

    use std::io;
    use std::net::{SocketAddr, UdpSocket};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    use regia_net::prelude::*;
    use regia_net::relay::{
        RelayConfig, RelayReply, RelayServer, encode_allocate, encode_lookup, encode_register,
        encode_register_with_cookie,
    };

    use super::{DOWN_BYTES, DOWN_HZ, DOWN_PER_TICK, UP_BYTES, UP_HZ, counted};

    /// Latency histogram resolution and range: 10 µs buckets up to 200 ms.
    const BUCKET_US: u64 = 10;
    const BUCKETS: usize = 20_000;

    fn pin(cpus: &[usize]) {
        // SAFETY: `cpu_set_t` is plain bits; zeroed is the empty set, and the call reads `set`
        // for its stated size on the calling thread (pid 0).
        unsafe {
            let mut set: libc::cpu_set_t = std::mem::zeroed();
            for &cpu in cpus {
                libc::CPU_SET(cpu, &mut set);
            }
            libc::sched_setaffinity(0, size_of::<libc::cpu_set_t>(), &set);
        }
    }

    fn thread_cpu_ns() -> u64 {
        let mut ts = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: `ts` is a valid out pointer for the call.
        unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut ts) };
        ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64
    }

    fn raise_fd_limit() {
        // SAFETY: plain struct out pointer, then the same struct in.
        unsafe {
            let mut lim = libc::rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            if libc::getrlimit(libc::RLIMIT_NOFILE, &mut lim) == 0 {
                lim.rlim_cur = lim.rlim_max;
                libc::setrlimit(libc::RLIMIT_NOFILE, &lim);
            }
        }
    }

    fn host_ip(m: usize) -> [u8; 4] {
        [127, 1 + m as u8, 0, 1]
    }

    fn client_ip(m: usize, c: usize) -> [u8; 4] {
        [127, 1 + m as u8, 1 + (c / 200) as u8, 1 + (c % 200) as u8]
    }

    fn socket(ip: [u8; 4]) -> UdpSocket {
        let s = UdpSocket::bind(SocketAddr::from((ip, 0))).expect("bind");
        s.set_nonblocking(true).expect("nonblocking");
        s
    }

    fn ask(relay: &mut RelayServer<UdpTransport>, s: &UdpSocket, to: SocketAddr, req: &[u8]) -> RelayReply {
        s.send_to(req, to).expect("send");
        let mut buf = [0u8; 2048];
        for _ in 0..200 {
            relay.update(0);
            match s.recv_from(&mut buf) {
                Ok((n, from)) if from == to => {
                    if let Ok(Some(reply)) = RelayReply::decode(&buf[..n]) {
                        return reply;
                    }
                }
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(e) => panic!("{e}"),
            }
        }
        panic!("the relay did not answer");
    }

    /// One generator endpoint: a socket, where it sends, how often, and how big.
    struct Endpoint {
        socket: UdpSocket,
        targets: Vec<SocketAddr>,
        every_ns: u64,
        burst: u64,
        bytes: usize,
        next_ns: u64,
    }

    /// What one generator thread saw.
    #[derive(Default)]
    struct Seen {
        sent: u64,
        received: u64,
        bytes: u64,
        histogram: Vec<u64>,
    }

    fn generate(endpoints: &mut [Endpoint], start: Instant, measure_from: u64, stop: &AtomicBool) -> Seen {
        let mut seen = Seen {
            histogram: vec![0; BUCKETS],
            ..Seen::default()
        };
        let mut payload = vec![0x5Au8; 2048];
        payload[..4].copy_from_slice(b"BNCH");
        let mut buf = [0u8; 2048];
        while !stop.load(Ordering::Relaxed) {
            let now = start.elapsed().as_nanos() as u64;
            for e in endpoints.iter_mut() {
                while e.next_ns <= now {
                    let stamp = start.elapsed().as_nanos() as u64;
                    payload[4..12].copy_from_slice(&stamp.to_le_bytes());
                    for target in &e.targets {
                        for _ in 0..e.burst {
                            if e.socket.send_to(&payload[..e.bytes], *target).is_ok() && stamp >= measure_from
                            {
                                seen.sent += 1;
                            }
                        }
                    }
                    e.next_ns += e.every_ns;
                }
                loop {
                    match e.socket.recv_from(&mut buf) {
                        Ok((n, _)) if n >= 12 && &buf[..4] == b"BNCH" => {
                            let mut stamp = [0u8; 8];
                            stamp.copy_from_slice(&buf[4..12]);
                            let stamp = u64::from_le_bytes(stamp);
                            if stamp >= measure_from {
                                let at = start.elapsed().as_nanos() as u64;
                                let us = at.saturating_sub(stamp) / 1000;
                                seen.histogram[((us / BUCKET_US) as usize).min(BUCKETS - 1)] += 1;
                                seen.received += 1;
                                seen.bytes += n as u64;
                            }
                        }
                        Ok(_) => {}
                        Err(_) => break,
                    }
                }
            }
        }
        seen
    }

    fn percentile(histogram: &[u64], p: f64) -> u64 {
        let total: u64 = histogram.iter().sum();
        let want = (total as f64 * p).ceil() as u64;
        let mut acc = 0;
        for (i, n) in histogram.iter().enumerate() {
            acc += n;
            if acc >= want.max(1) {
                return (i as u64 + 1) * BUCKET_US;
            }
        }
        BUCKETS as u64 * BUCKET_US
    }

    /// How the relay thread runs: a fixed-sleep loop (update, then sleep 2 ms), the lobby hub's
    /// loop (update, then `RelayServer::wait` up to 2 ms), or flat out.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Loop {
        Hub,
        Wait,
        Spin,
    }

    struct Run {
        offered: u64,
        delivered: u64,
        bytes: u64,
        relay_cpu_ns: u64,
        wall_ns: u64,
        histogram: Vec<u64>,
        forwarded: u64,
    }

    fn run(matches: usize, clients: usize, scale: u64, mode: Loop, seconds: u64, relay_cpu: usize) -> Run {
        let config = RelayConfig {
            allocation_ports: (matches * clients + 8) as u16,
            max_clients_per_host: clients as u32,
            ..RelayConfig::default()
        };
        let mut relay =
            RelayServer::bind(SocketAddr::from(([127, 0, 0, 1], 0)), config, 5).expect("bind relay");
        relay.set_source_rate(0);
        let relay_addr = relay.local_addr().expect("relay address");
        let looker = socket([127, 0, 0, 1]);
        let mut groups: Vec<Vec<Endpoint>> = Vec::new();
        let tick_ns = 1_000_000_000 / DOWN_HZ;
        let up_ns = 1_000_000_000 / UP_HZ;
        for m in 0..matches {
            let host = socket(host_ip(m));
            let RelayReply::RegisterChallenge(cookie) = ask(
                &mut relay,
                &host,
                relay_addr,
                &encode_register(3600, b"").expect("fits"),
            ) else {
                panic!("expected a register challenge");
            };
            let again = encode_register_with_cookie(3600, b"", &cookie).expect("fits");
            let RelayReply::JoinCode(code) = ask(&mut relay, &host, relay_addr, &again) else {
                panic!("expected a join code");
            };
            let RelayReply::HostInfo { bind_key, .. } = ask(
                &mut relay,
                &looker,
                relay_addr,
                &encode_lookup(&code).expect("code"),
            ) else {
                panic!("expected host info");
            };
            let host_addr = host.local_addr().expect("host address");
            let mut endpoints = Vec::new();
            let mut ports = Vec::new();
            for c in 0..clients {
                let s = socket(client_ip(m, c));
                let mut key = [0u8; 16];
                key[..8].copy_from_slice(&((m * 1000 + c) as u64).to_le_bytes());
                let RelayReply::Challenge(cookie) = ask(
                    &mut relay,
                    &s,
                    relay_addr,
                    &encode_allocate(host_addr, &bind_key, &key, None),
                ) else {
                    panic!("expected an allocate challenge");
                };
                let req = encode_allocate(host_addr, &bind_key, &key, Some(&cookie));
                let RelayReply::Allocated { port, .. } = ask(&mut relay, &s, relay_addr, &req) else {
                    panic!("expected an allocation");
                };
                let via = SocketAddr::new(relay_addr.ip(), port);
                ports.push(via);
                endpoints.push(Endpoint {
                    socket: s,
                    targets: vec![via],
                    every_ns: up_ns / scale,
                    burst: 1,
                    bytes: UP_BYTES,
                    next_ns: (c as u64 * 977_000) % up_ns,
                });
            }
            endpoints.push(Endpoint {
                socket: host,
                targets: ports,
                every_ns: tick_ns / scale,
                burst: DOWN_PER_TICK,
                bytes: DOWN_BYTES,
                next_ns: (m as u64 * 3_100_000) % tick_ns,
            });
            groups.push(endpoints);
        }
        let stop = Arc::new(AtomicBool::new(false));
        let start = Instant::now();
        let warm_ns = 500_000_000;
        let measure_ns = seconds * 1_000_000_000;
        let relay_thread = {
            let stop = stop.clone();
            std::thread::spawn(move || {
                pin(&[relay_cpu]);
                let mut cpu_at = None;
                let mut wall_at = 0;
                while !stop.load(Ordering::Relaxed) {
                    let now_ns = start.elapsed().as_nanos() as u64;
                    if cpu_at.is_none() && now_ns >= warm_ns {
                        cpu_at = Some((thread_cpu_ns(), relay.status().forwarded));
                        wall_at = now_ns;
                    }
                    relay.update(1 + now_ns / 1_000_000);
                    match mode {
                        Loop::Hub => std::thread::sleep(Duration::from_millis(2)),
                        Loop::Wait => relay.wait(2),
                        Loop::Spin => {}
                    }
                }
                let (cpu0, fwd0) = cpu_at.unwrap_or((0, 0));
                let wall = (start.elapsed().as_nanos() as u64).saturating_sub(wall_at);
                (thread_cpu_ns() - cpu0, wall, relay.status().forwarded - fwd0)
            })
        };
        let others: Vec<usize> = (0..std::thread::available_parallelism().map_or(4, |n| n.get()))
            .filter(|&c| c != relay_cpu)
            .collect();
        let threads: Vec<_> = (0..4usize)
            .map(|g| {
                let mine: Vec<Vec<Endpoint>> = groups
                    .iter_mut()
                    .enumerate()
                    .filter(|(m, _)| m % 4 == g)
                    .map(|(_, e)| std::mem::take(e))
                    .collect();
                let stop = stop.clone();
                let others = others.clone();
                std::thread::spawn(move || {
                    pin(&others);
                    let mut flat: Vec<Endpoint> = mine.into_iter().flatten().collect();
                    generate(&mut flat, start, warm_ns, &stop)
                })
            })
            .collect();
        std::thread::sleep(Duration::from_nanos(warm_ns + measure_ns));
        stop.store(true, Ordering::Relaxed);
        let mut total = Seen {
            histogram: vec![0; BUCKETS],
            ..Seen::default()
        };
        for t in threads {
            let seen = t.join().expect("generator");
            total.sent += seen.sent;
            total.received += seen.received;
            total.bytes += seen.bytes;
            for (a, b) in total.histogram.iter_mut().zip(&seen.histogram) {
                *a += b;
            }
        }
        let (relay_cpu_ns, wall_ns, forwarded) = relay_thread.join().expect("relay");
        Run {
            offered: total.sent,
            delivered: total.received,
            bytes: total.bytes,
            relay_cpu_ns,
            wall_ns,
            histogram: total.histogram,
            forwarded,
        }
    }

    /// A relay on real sockets forwards a steady stream without allocating: after warm-up, every
    /// `RelayServer::update` that reads, routes and sends datagrams makes no heap allocation, and
    /// every datagram arrives.
    #[test]
    fn relay_server_update_forwards_without_allocating() {
        let config = RelayConfig {
            allocation_ports: 8,
            max_clients_per_host: 4,
            ..RelayConfig::default()
        };
        let mut relay =
            RelayServer::bind(SocketAddr::from(([127, 0, 0, 1], 0)), config, 11).expect("bind relay");
        relay.set_source_rate(0);
        let relay_addr = relay.local_addr().expect("relay address");
        let host = socket([127, 0, 0, 1]);
        let RelayReply::RegisterChallenge(cookie) = ask(
            &mut relay,
            &host,
            relay_addr,
            &encode_register(3600, b"").expect("fits"),
        ) else {
            panic!("expected a register challenge");
        };
        let again = encode_register_with_cookie(3600, b"", &cookie).expect("fits");
        let RelayReply::JoinCode(code) = ask(&mut relay, &host, relay_addr, &again) else {
            panic!("expected a join code");
        };
        let looker = socket([127, 0, 0, 1]);
        let RelayReply::HostInfo { bind_key, .. } = ask(
            &mut relay,
            &looker,
            relay_addr,
            &encode_lookup(&code).expect("code"),
        ) else {
            panic!("expected host info");
        };
        let host_addr = host.local_addr().expect("host address");
        let mut clients = Vec::new();
        for c in 0..2u8 {
            let s = socket([127, 0, 0, 1]);
            let key = [c + 1; 16];
            let RelayReply::Challenge(cookie) = ask(
                &mut relay,
                &s,
                relay_addr,
                &encode_allocate(host_addr, &bind_key, &key, None),
            ) else {
                panic!("expected an allocate challenge");
            };
            let req = encode_allocate(host_addr, &bind_key, &key, Some(&cookie));
            let RelayReply::Allocated { port, .. } = ask(&mut relay, &s, relay_addr, &req) else {
                panic!("expected an allocation");
            };
            clients.push((s, SocketAddr::new(relay_addr.ip(), port)));
        }
        let mut payload = vec![0x5Au8; 600];
        payload[..4].copy_from_slice(b"BNCH");
        let mut buf = [0u8; 2048];
        let mut received = 0u64;
        let mut drain = |s: &UdpSocket, received: &mut u64| {
            while let Ok((n, _)) = s.recv_from(&mut buf) {
                *received += u64::from(n >= 4 && &buf[..4] == b"BNCH");
            }
        };
        let mut round = |relay: &mut RelayServer<UdpTransport>, now: u64, received: &mut u64| {
            for (s, via) in &clients {
                s.send_to(&payload, *via).expect("client send");
                host.send_to(&payload, *via).expect("host send");
                host.send_to(&payload, *via).expect("host send");
            }
            // Loopback delivery is synchronous on Linux: everything sent is queued at the relay.
            let ((), allocs, _) = counted(|| relay.update(now));
            drain(&host, received);
            for (s, _) in &clients {
                drain(s, received);
            }
            allocs
        };
        for now in 1..20 {
            round(&mut relay, now, &mut received);
        }
        received = 0;
        let allocs: u64 = (20..220).map(|now| round(&mut relay, now, &mut received)).sum();
        assert_eq!(received, 200 * 6, "every datagram was forwarded and arrived");
        assert_eq!(allocs, 0, "the relay update allocated");
    }

    /// Real-socket capacity on loopback: the relay on one pinned CPU, 4 to 16 matches of 8 to 40
    /// clients at the soak's rates (`scale` 1), then 16 x 40 at 2x to 16x the rates to find the
    /// knee (delivery under 99 % or the relay CPU saturated).
    #[test]
    #[ignore = "capacity bench (Linux, real sockets, about two minutes): run with --ignored --nocapture"]
    fn relay_capacity_udp_bench() {
        raise_fd_limit();
        let relay_cpu = std::env::var("RELAY_BENCH_CPU")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(2);
        let seconds = std::env::var("RELAY_BENCH_SECS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(3);
        let only_spin = std::env::var("RELAY_BENCH_SPIN_ONLY").is_ok();
        println!("relay pinned to CPU {relay_cpu}, {seconds} s per row after 0.5 s warm-up");
        println!(
            "| loop | matches | clients each | rate | offered/s | delivered/s | delivered % | Mbit/s | relay CPU % | relay ns/datagram | p50 µs | p99 µs | p99.9 µs |"
        );
        println!("|---|---|---|---|---|---|---|---|---|---|---|---|---|");
        let mut rows: Vec<(Loop, usize, usize, u64)> = Vec::new();
        for mode in [Loop::Hub, Loop::Wait, Loop::Spin] {
            if only_spin && mode != Loop::Spin {
                continue;
            }
            for (m, c) in [(4, 8), (4, 40), (8, 40), (16, 8), (16, 40)] {
                rows.push((mode, m, c, 1));
            }
        }
        for scale in [2, 4, 8, 16] {
            rows.push((Loop::Spin, 16, 40, scale));
        }
        for (mode, m, c, scale) in rows {
            let r = run(m, c, scale, mode, seconds, relay_cpu);
            let secs = seconds as f64;
            println!(
                "| {mode:?} | {m} | {c} | {scale}x | {:.0} | {:.0} | {:.2} | {:.1} | {:.1} | {:.0} | {} | {} | {} |",
                r.offered as f64 / secs,
                r.delivered as f64 / secs,
                100.0 * r.delivered as f64 / r.offered.max(1) as f64,
                r.bytes as f64 * 8.0 / secs / 1e6,
                100.0 * r.relay_cpu_ns as f64 / r.wall_ns.max(1) as f64,
                r.relay_cpu_ns as f64 / r.forwarded.max(1) as f64,
                percentile(&r.histogram, 0.5),
                percentile(&r.histogram, 0.99),
                percentile(&r.histogram, 0.999),
            );
        }
    }
}
