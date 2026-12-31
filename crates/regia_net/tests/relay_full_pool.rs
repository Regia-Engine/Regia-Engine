// SPDX-License-Identifier: MPL-2.0
//! The whole default relay pool over real UDP: `RelayServer::bind` with `RelayConfig::default()`
//! (4,096 allocation ports), 4,096 allocations from 4,096 client addresses to 64 hosts at the
//! default caps (64 per host, 64 per IP), then `RelayServer::update` with traffic on every
//! allocation both ways. Counts only: simulated time, no wall clock.
//!
//! Ignored because it holds about 8,300 sockets (the relay's 4,096 ports plus the 4,096 clients
//! and 64 hosts in the same process). Run it in release:
//!
//! ```sh
//! cargo test --release -p regia_net --test relay_full_pool -- --ignored --nocapture
//! ```
//!
//! It raises its own soft `RLIMIT_NOFILE` and prints a reason and returns when the hard limit is
//! lower than it needs. Linux only: each client needs its own loopback address (127.1.x.y), and
//! only Linux routes all of 127.0.0.0/8 to the loopback device by default.
#![cfg(target_os = "linux")]

use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Instant;

use regia_net::prelude::*;
use regia_net::relay::{
    RELAY_MAX_ALLOCATIONS, RELAY_MAX_CLIENTS_PER_HOST, RelayConfig, RelayReply, RelayServer, encode_allocate,
    encode_lookup, encode_register, encode_register_with_cookie,
};

/// Simulated steps of traffic: 819,200 datagrams each way at 4,096 allocations.
const STEPS: u64 = 200;
/// Relay control + probe ports, 4,096 allocation ports, 4,096 clients, 64 hosts, one looker at a
/// time, plus the test harness's own descriptors.
const NOFILE_NEEDED: libc::rlim_t = 8_704;
/// `update` calls one request may take before its answer must be there. Loopback UDP delivers in
/// the sending call, so the first is enough; the rest only bound the loop.
const ASK_UPDATES: usize = 50;
/// Rounds of `update` after the last step that may still forward datagrams.
const DRAIN_ROUNDS: usize = 8;

fn ip(a: u8, b: u8, c: u8) -> IpAddr {
    IpAddr::V4(Ipv4Addr::new(127, a, b, c))
}

/// The `n`th address of the loopback block `127.<block>.x.y`, `y` never 0.
fn nth_ip(block: u8, n: usize) -> IpAddr {
    let hi = u8::try_from(n / 250).expect("fewer than 64,000 addresses");
    let lo = u8::try_from(n % 250 + 1).expect("below 251");
    ip(block, hi, lo)
}

/// Raises the soft `RLIMIT_NOFILE` to `want`. `Err` names why it cannot.
#[expect(
    unsafe_code,
    reason = "test support: getrlimit/setrlimit on a struct the test owns (docs/06-testing-and-ci.md § 14, regia_net test-code row)"
)]
fn raise_nofile(want: libc::rlim_t) -> Result<libc::rlim_t, String> {
    let mut lim = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: getrlimit writes one `rlimit` into the struct this frame owns.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut lim) } != 0 {
        return Err(format!("getrlimit failed: {}", std::io::Error::last_os_error()));
    }
    if lim.rlim_cur >= want {
        return Ok(lim.rlim_cur);
    }
    if lim.rlim_max < want {
        return Err(format!(
            "the hard RLIMIT_NOFILE is {} and this test needs {want} descriptors",
            lim.rlim_max
        ));
    }
    let raised = libc::rlimit {
        rlim_cur: want,
        rlim_max: lim.rlim_max,
    };
    // SAFETY: setrlimit reads one `rlimit` from the struct this frame owns.
    if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &raised) } != 0 {
        return Err(format!("setrlimit failed: {}", std::io::Error::last_os_error()));
    }
    Ok(want)
}

/// Sends `req` to the relay from `s` and steps the relay until the answer is there.
fn ask(
    relay: &mut RelayServer<UdpTransport>,
    s: &mut UdpTransport,
    to: SocketAddr,
    req: &[u8],
    now: u64,
) -> Option<RelayReply> {
    s.send_to(req, to).ok()?;
    let mut buf = [0u8; 2048];
    for _ in 0..ASK_UPDATES {
        relay.update(now);
        while let Ok(Some((n, from))) = s.recv_from(&mut buf) {
            if from == to
                && let Ok(Some(reply)) = RelayReply::decode(&buf[..n])
            {
                return Some(reply);
            }
        }
    }
    None
}

struct Host {
    socket: UdpTransport,
    addr: SocketAddr,
    bind_key: [u8; 16],
}

/// Registers host `h` (challenge, then the cookie) and reads its bind key from a looker on its own
/// address, as a joining client would.
fn register_host(relay: &mut RelayServer<UdpTransport>, relay_addr: SocketAddr, h: usize, now: u64) -> Host {
    let mut socket = UdpTransport::bind(SocketAddr::new(nth_ip(2, h), 0)).expect("bind a host socket");
    let addr = socket.local_addr().expect("host address");
    let register = encode_register(3600, b"t").expect("a short token fits");
    let Some(RelayReply::RegisterChallenge(cookie)) = ask(relay, &mut socket, relay_addr, &register, now)
    else {
        panic!("host {h}: no register challenge");
    };
    let with_cookie = encode_register_with_cookie(3600, b"t", &cookie).expect("a short token fits");
    let Some(RelayReply::JoinCode(code)) = ask(relay, &mut socket, relay_addr, &with_cookie, now) else {
        panic!("host {h}: no join code");
    };
    let mut looker = UdpTransport::bind(SocketAddr::new(nth_ip(3, h), 0)).expect("bind a looker socket");
    let lookup = encode_lookup(&code).expect("a join code the relay issued");
    let Some(RelayReply::HostInfo { bind_key, .. }) = ask(relay, &mut looker, relay_addr, &lookup, now)
    else {
        panic!("host {h}: no host info for {code}");
    };
    Host {
        socket,
        addr,
        bind_key,
    }
}

#[derive(Default)]
struct Traffic {
    sent_up: u64,
    got_up: u64,
    sent_down: u64,
    got_down: u64,
}

impl Traffic {
    /// Hosts read what reached them and answer each datagram once. Returns how many they read.
    fn hosts_answer(&mut self, hosts: &mut [Host], relay_addr: SocketAddr, payload: &[u8]) -> u64 {
        let mut buf = [0u8; 2048];
        let mut read = 0;
        for host in hosts.iter_mut() {
            while let Ok(Some((n, from))) = host.socket.recv_from(&mut buf) {
                if from == relay_addr {
                    continue; // `ClientJoined` notices on the control port.
                }
                if n == payload.len() {
                    read += 1;
                    if host.socket.send_to(payload, from).is_ok() {
                        self.sent_down += 1;
                    }
                }
            }
        }
        self.got_up += read;
        read
    }

    /// Clients read their answers. Returns how many they read.
    fn clients_read(&mut self, clients: &mut [(UdpTransport, SocketAddr)], payload: &[u8]) -> u64 {
        let mut buf = [0u8; 2048];
        let mut read = 0;
        for (socket, _) in clients.iter_mut() {
            while let Ok(Some((n, _))) = socket.recv_from(&mut buf) {
                if n == payload.len() {
                    read += 1;
                }
            }
        }
        self.got_down += read;
        read
    }
}

#[test]
#[ignore = "holds ~8,300 UDP sockets; run in release: cargo test --release -p regia_net --test relay_full_pool -- --ignored"]
fn the_default_relay_pool_carries_4096_allocations_both_ways() {
    match raise_nofile(NOFILE_NEEDED) {
        Ok(limit) => println!("relay_full_pool: RLIMIT_NOFILE soft limit {limit}"),
        Err(reason) => {
            println!("relay_full_pool: skipped: {reason}");
            return;
        }
    }
    let config = RelayConfig::default();
    assert_eq!(usize::from(config.allocation_ports), RELAY_MAX_ALLOCATIONS);
    let per_host_cap = config.max_clients_per_host;
    let per_host = usize::try_from(per_host_cap).expect("a small cap");
    assert_eq!(per_host_cap, RELAY_MAX_CLIENTS_PER_HOST);

    let mut relay = RelayServer::bind(SocketAddr::new(ip(0, 0, 1), 0), config, 7).expect("bind the relay");
    let relay_addr = relay.local_addr().expect("relay address");
    let bound = relay.status();
    assert_eq!(
        bound.ports, RELAY_MAX_ALLOCATIONS,
        "every default allocation port is bound (a short pool means the descriptor limit did not take)"
    );
    assert_eq!(bound.ports_free, RELAY_MAX_ALLOCATIONS);

    let want = RELAY_MAX_ALLOCATIONS;
    let host_count = want.div_ceil(per_host);
    assert_eq!(host_count, 64);
    let mut now = 1u64;
    let mut hosts = Vec::with_capacity(host_count);
    for h in 0..host_count {
        hosts.push(register_host(&mut relay, relay_addr, h, now));
        now += 1;
    }

    // One client per address: Allocate, its cookie challenge, Allocate with the cookie.
    let mut clients: Vec<(UdpTransport, SocketAddr)> = Vec::with_capacity(want);
    let mut refused = BTreeMap::<String, usize>::new();
    for i in 0..want {
        let host = &hosts[i / per_host];
        let mut socket = UdpTransport::bind(SocketAddr::new(nth_ip(1, i), 0)).expect("bind a client socket");
        let mut key = [0u8; 16];
        key[..8].copy_from_slice(&(i as u64).to_le_bytes());
        key[15] = 0xC1;
        let first = encode_allocate(host.addr, &host.bind_key, &key, None);
        let reply = match ask(&mut relay, &mut socket, relay_addr, &first, now) {
            Some(RelayReply::Challenge(cookie)) => {
                let again = encode_allocate(host.addr, &host.bind_key, &key, Some(&cookie));
                ask(&mut relay, &mut socket, relay_addr, &again, now)
            }
            other => other,
        };
        match reply {
            Some(RelayReply::Allocated { port, peer }) if peer == host.addr => {
                clients.push((socket, SocketAddr::new(relay_addr.ip(), port)));
            }
            other => {
                let label: String = format!("{other:?}").chars().take(40).collect();
                *refused.entry(label).or_default() += 1;
            }
        }
        now += 1;
    }
    let held = relay.status();
    println!(
        "relay_full_pool: allocations={} hosts={} most_of_one_host={} ports_free={} refused={refused:?}",
        held.allocations, held.hosts, held.most_clients_of_one_host, held.ports_free
    );
    assert!(
        refused.is_empty(),
        "no allocation is refused below the caps: {refused:?}"
    );
    assert_eq!(clients.len(), want);
    assert_eq!(held.allocations, want);
    assert_eq!(held.ports_free, 0, "the pool is exactly full");
    assert_eq!(held.hosts, host_count);
    assert_eq!(held.most_clients_of_one_host, per_host_cap);
    assert_eq!(held.full_refused, 0);
    assert_eq!(held.rate_limited, 0);

    // Every client sends one 96-byte datagram a step; every host answers each one it got.
    // Collect informational per-call `RelayServer::update` durations (never asserted; printed for
    // operator / KI-NT-042 measurement records).
    let payload = [0x5Au8; 96];
    let mut traffic = Traffic::default();
    let mut update_us: Vec<u64> = Vec::with_capacity((STEPS as usize) * 2);
    for _ in 0..STEPS {
        now += 10;
        for (socket, via) in clients.iter_mut() {
            if socket.send_to(&payload, *via).is_ok() {
                traffic.sent_up += 1;
            }
        }
        let t0 = Instant::now();
        relay.update(now);
        update_us.push(t0.elapsed().as_micros() as u64);
        traffic.hosts_answer(&mut hosts, relay_addr, &payload);
        let t1 = Instant::now();
        relay.update(now);
        update_us.push(t1.elapsed().as_micros() as u64);
        traffic.clients_read(&mut clients, &payload);
    }
    update_us.sort_unstable();
    let mean_us = if update_us.is_empty() {
        0.0
    } else {
        update_us.iter().sum::<u64>() as f64 / update_us.len() as f64
    };
    let p50_us = update_us.get(update_us.len() / 2).copied().unwrap_or(0);
    let p95_us = update_us.get((update_us.len() * 95) / 100).copied().unwrap_or(0);
    let max_us = update_us.last().copied().unwrap_or(0);
    println!(
        "relay_full_pool: update_calls={} mean_us={mean_us:.1} p50_us={p50_us} p95_us={p95_us} max_us={max_us}",
        update_us.len()
    );
    // Anything still in a socket after the last step: bounded rounds until a round moves nothing.
    for _ in 0..DRAIN_ROUNDS {
        relay.update(now);
        let up = traffic.hosts_answer(&mut hosts, relay_addr, &payload);
        relay.update(now);
        let down = traffic.clients_read(&mut clients, &payload);
        if up == 0 && down == 0 {
            break;
        }
    }
    let end = relay.status();
    println!(
        "relay_full_pool: steps={STEPS} sent_up={} got_up={} sent_down={} got_down={} forwarded={} \
         forward_dropped={} host_rate_dropped={} relay_rate_dropped={} permission_dropped={}",
        traffic.sent_up,
        traffic.got_up,
        traffic.sent_down,
        traffic.got_down,
        end.forwarded,
        end.forward_dropped,
        end.host_rate_dropped,
        end.relay_rate_dropped,
        end.permission_dropped
    );
    let each_way = STEPS * want as u64;
    assert_eq!(traffic.sent_up, each_way, "every client datagram left its socket");
    assert_eq!(
        traffic.got_up, traffic.sent_up,
        "every client datagram reached its host"
    );
    assert_eq!(traffic.sent_down, traffic.got_up, "every host answered");
    assert_eq!(
        traffic.got_down, traffic.sent_down,
        "every answer reached its client"
    );
    assert_eq!(
        end.forwarded,
        2 * each_way,
        "the relay forwarded each datagram once"
    );
    assert_eq!(end.forward_dropped, 0);
    assert_eq!(end.host_rate_dropped, 0);
    assert_eq!(end.relay_rate_dropped, 0);
    assert_eq!(end.permission_dropped, 0);
    assert_eq!(end.allocations, want, "no allocation expired during the traffic");
}
